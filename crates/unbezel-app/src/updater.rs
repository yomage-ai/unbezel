//! Pure-Rust in-app self-update engine and cross-platform atomic applier for `unbezel-app`.
//!
//! Responsibilities:
//! - Fetch and validate `latest.json` release manifests from GitHub Releases or a custom mirror.
//! - Stream platform-specific update archives with throttled byte-progress callbacks.
//! - Verify mandatory SHA-256 digests and optional Ed25519 release signatures (`ring`).
//! - Safely extract `.tar.gz` and `.zip` archives with path-traversal protection.
//! - Stage a detached applier copy and atomically swap `.app` bundles (macOS) or binaries
//!   (Windows/Linux) with automatic rollback on failure.

#![expect(
    clippy::disallowed_methods,
    reason = "swapping installed files has its own retries and rollback"
)]

use std::{
    collections::HashMap,
    fs, io,
    path::{Component, Path, PathBuf},
    process::{Command, Stdio},
    time::{Duration, Instant},
};

use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use flate2::read::GzDecoder;
use ring::signature::{ED25519, UnparsedPublicKey};
use semver::Version;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::io::AsyncWriteExt;
use unbezel_proto::{APP_VERSION, Platform};

/// Default GitHub Releases manifest endpoint.
pub(crate) const DEFAULT_MANIFEST_URL: &str =
    "https://github.com/yomage-ai/unbezel/releases/latest/download/latest.json";

/// Optional compile-time Ed25519 release signing public key (32-byte raw key encoded as base64).
const COMPILED_UPDATE_PUBKEY_B64: Option<&str> = option_env!("UNBEZEL_UPDATE_PUBKEY_B64");

const HTTP_CONNECT_TIMEOUT: Duration = Duration::from_secs(12);
const HTTP_MANIFEST_TIMEOUT: Duration = Duration::from_secs(20);
const HTTP_DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(600);
const MAX_ARCHIVE_BYTES: u64 = 512 * 1024 * 1024; // 512 MiB safety ceiling
const MAX_EXTRACTED_BYTES: u64 = 1024 * 1024 * 1024; // 1 GiB decompressed archive ceiling (anti-zip-bomb)
const MAX_ARCHIVE_ENTRIES: usize = 16_384; // anti-inode-exhaustion ceiling

/// Root JSON manifest published alongside release artifacts (`latest.json`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct UpdateManifest {
    pub(crate) version: String,
    #[serde(default)]
    pub(crate) pub_date: Option<String>,
    #[serde(default)]
    pub(crate) notes: String,
    #[serde(default)]
    pub(crate) channel: Option<String>,
    #[serde(default)]
    pub(crate) platforms: HashMap<String, PlatformArtifact>,
}

/// Platform-specific downloadable archive entry inside [`UpdateManifest`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct PlatformArtifact {
    pub(crate) url: String,
    #[serde(default)]
    pub(crate) fallback_urls: Vec<String>,
    /// Lowercase or uppercase 64-character hex SHA-256 digest of the archive file.
    pub(crate) sha256: String,
    /// Optional base64-encoded 64-byte Ed25519 signature over canonical payload:
    /// `unbezel-update-v1:<version>:<platform_key>:<sha256_lower>`.
    #[serde(default)]
    pub(crate) signature: Option<String>,
    #[serde(default)]
    pub(crate) size: u64,
    /// Optional explicit archive kind (`"tar.gz"` or `"zip"`); inferred from URL when omitted.
    #[serde(default)]
    pub(crate) archive: Option<String>,
}

/// Resolved release check result for the current platform.
#[derive(Debug, Clone)]
pub(crate) struct AvailableRelease {
    pub(crate) channel: String,
    pub(crate) version: String,
    pub(crate) notes: String,
    pub(crate) platform_key: String,
    pub(crate) artifact: PlatformArtifact,
}

/// Result of checking the release manifest against the running binary version.
#[derive(Debug, Clone)]
pub(crate) enum CheckOutcome {
    UpToDate {
        channel: String,
        latest_version: String,
    },
    Available(AvailableRelease),
}

/// Detected on-disk installation layout for the running executable.
#[derive(Debug, Clone)]
pub(crate) enum InstallTarget {
    /// macOS `.app` bundle (atomic whole-bundle replacement preserves `_CodeSignature` and TCC).
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    MacAppBundle {
        app_bundle: PathBuf,
    },
    /// Standalone desktop binary (+ optional sibling `unbezel-cli` binary).
    StandaloneBinary {
        exe_path: PathBuf,
        cli_path: Option<PathBuf>,
    },
    /// Windows Inno Setup per-machine installer executed elevated via UAC to upgrade in place.
    #[cfg_attr(not(target_os = "windows"), allow(dead_code))]
    WindowsSetup {
        install_dir: Option<PathBuf>,
    },
}

/// Verified, extracted payload ready to be swapped in by the detached applier helper.
#[derive(Debug, Clone)]
pub(crate) struct StagedPayload {
    pub(crate) target: InstallTarget,
    pub(crate) staged_primary: PathBuf,
    pub(crate) staged_cli: Option<PathBuf>,
    #[cfg_attr(not(target_os = "windows"), allow(dead_code))]
    pub(crate) version: String,
    #[cfg_attr(not(target_os = "windows"), allow(dead_code))]
    pub(crate) platform_key: String,
    #[cfg_attr(not(target_os = "windows"), allow(dead_code))]
    pub(crate) archive_path: Option<PathBuf>,
    #[cfg_attr(not(target_os = "windows"), allow(dead_code))]
    pub(crate) archive_ext: Option<String>,
    #[cfg_attr(not(target_os = "windows"), allow(dead_code))]
    pub(crate) signature_b64: Option<String>,
}

/// Returns the manifest platform key for the current build target.
#[must_use]
pub(crate) const fn current_platform_key() -> &'static str {
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    {
        "darwin-aarch64"
    }
    #[cfg(all(target_os = "macos", target_arch = "x86_64"))]
    {
        "darwin-x86_64"
    }
    #[cfg(all(target_os = "windows", target_arch = "x86_64"))]
    {
        "windows-x86_64"
    }
    #[cfg(all(target_os = "windows", target_arch = "aarch64"))]
    {
        "windows-aarch64"
    }
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    {
        "linux-x86_64"
    }
    #[cfg(all(target_os = "linux", target_arch = "aarch64"))]
    {
        "linux-aarch64"
    }
    #[cfg(not(any(
        all(target_os = "macos", target_arch = "aarch64"),
        all(target_os = "macos", target_arch = "x86_64"),
        all(target_os = "windows", target_arch = "x86_64"),
        all(target_os = "windows", target_arch = "aarch64"),
        all(target_os = "linux", target_arch = "x86_64"),
        all(target_os = "linux", target_arch = "aarch64"),
    )))]
    {
        "unknown"
    }
}

/// Returns the protocol [`Platform`] enum for the current OS.
#[must_use]
pub(crate) const fn current_platform_enum() -> Platform {
    #[cfg(target_os = "macos")]
    {
        Platform::MacOs
    }
    #[cfg(target_os = "windows")]
    {
        Platform::Windows
    }
    #[cfg(target_os = "linux")]
    {
        Platform::Linux
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows", target_os = "linux")))]
    {
        Platform::Unknown
    }
}

/// Returns whether this desktop build can perform automated self-update.
#[must_use]
pub(crate) fn self_update_supported() -> bool {
    current_platform_key() != "unknown" && detect_install_target().is_ok()
}

/// Resolves the active manifest URL according to priority:
/// 1. `UNBEZEL_UPDATE_MANIFEST_URL` environment variable
/// 2. Local `AppConfig::update_manifest_url`
/// 3. Optional override from a trusted Personal-space controller (must pass URL safety policy)
/// 4. [`DEFAULT_MANIFEST_URL`]
#[must_use]
pub(crate) fn resolve_manifest_url(
    config_override: Option<&str>,
    remote_override: Option<&str>,
) -> String {
    if let Ok(env_url) = std::env::var("UNBEZEL_UPDATE_MANIFEST_URL") {
        let trimmed = env_url.trim();
        if !trimmed.is_empty() && is_allowed_manifest_url(trimmed) {
            return trimmed.to_owned();
        }
    }
    if let Some(cfg_url) = config_override.map(str::trim).filter(|s| !s.is_empty())
        && is_allowed_manifest_url(cfg_url)
    {
        return cfg_url.to_owned();
    }
    if let Some(rem_url) = remote_override.map(str::trim).filter(|s| !s.is_empty())
        && is_allowed_manifest_url(rem_url)
    {
        return rem_url.to_owned();
    }
    DEFAULT_MANIFEST_URL.to_owned()
}

/// Validates that an update manifest or artifact URL uses public `https://`.
/// During unit tests, loopback `http://127.0.0.1` / `localhost` is also accepted.
#[must_use]
pub(crate) fn is_allowed_manifest_url(raw: &str) -> bool {
    let Ok(parsed) = reqwest::Url::parse(raw.trim()) else {
        return false;
    };
    match parsed.scheme() {
        "https" => parsed.host_str().is_some(),
        #[cfg(test)]
        "http" => matches!(parsed.host_str(), Some("127.0.0.1" | "localhost")),
        _ => false,
    }
}

/// Parses a semver string, tolerating an optional leading `v` or `V`.
pub(crate) fn parse_semver(raw: &str) -> Result<Version, String> {
    let cleaned = raw.trim().trim_start_matches(['v', 'V']);
    Version::parse(cleaned).map_err(|e| format!("无效版本号 `{raw}`: {e}"))
}

/// Returns `true` when `candidate` is strictly newer than `current` according to semver.
#[must_use]
pub(crate) fn is_newer_version(current: &str, candidate: &str) -> bool {
    match (parse_semver(current), parse_semver(candidate)) {
        (Ok(cur), Ok(cand)) => cand > cur,
        _ => false,
    }
}

/// Canonical signing payload verified against `PlatformArtifact::signature`.
#[must_use]
pub(crate) fn canonical_signature_message(
    version: &str,
    platform_key: &str,
    sha256_hex: &str,
) -> String {
    format!(
        "unbezel-update-v1:{}:{}:{}",
        version.trim().trim_start_matches(['v', 'V']),
        platform_key.trim(),
        sha256_hex.trim().to_ascii_lowercase()
    )
}

fn decode_ed25519_pubkey_b64(b64: &str) -> Result<Vec<u8>, String> {
    let bytes = BASE64
        .decode(b64.trim())
        .map_err(|e| format!("解析更新公钥失败: {e}"))?;
    if bytes.len() != 32 {
        return Err(format!(
            "更新公钥长度非法: 期望 32 字节 Ed25519 公钥，实际 {} 字节",
            bytes.len()
        ));
    }
    Ok(bytes)
}

/// Resolves the Ed25519 verification public key with strict security precedence:
/// - A compile-time embedded key (`compiled_b64`) ALWAYS takes precedence and cannot be
///   overridden by environment variables (`UNBEZEL_UPDATE_PUBKEY_B64`).
/// - When `compiled_only` is `true` (used by `LocalSystem` silent self-update), environment
///   variables are never consulted and the caller fails closed if no compile-time key exists.
fn resolve_pubkey_bytes(
    compiled_b64: Option<&str>,
    env_b64: Option<&str>,
    compiled_only: bool,
) -> Result<Option<Vec<u8>>, String> {
    if let Some(b64) = compiled_b64.map(str::trim).filter(|s| !s.is_empty()) {
        return decode_ed25519_pubkey_b64(b64).map(Some);
    }
    if compiled_only {
        return Ok(None);
    }
    if let Some(b64) = env_b64.map(str::trim).filter(|s| !s.is_empty()) {
        return decode_ed25519_pubkey_b64(b64).map(Some);
    }
    Ok(None)
}

fn active_pubkey_bytes() -> Result<Option<Vec<u8>>, String> {
    let env_b64 = std::env::var("UNBEZEL_UPDATE_PUBKEY_B64").ok();
    resolve_pubkey_bytes(COMPILED_UPDATE_PUBKEY_B64, env_b64.as_deref(), false)
}

#[cfg(any(target_os = "windows", test))]
fn compiled_update_pubkey_bytes() -> Result<Option<Vec<u8>>, String> {
    resolve_pubkey_bytes(COMPILED_UPDATE_PUBKEY_B64, None, true)
}

/// Verifies an Ed25519 signature over [`canonical_signature_message`].
pub(crate) fn verify_ed25519_signature(
    pubkey_bytes: &[u8],
    version: &str,
    platform_key: &str,
    sha256_hex: &str,
    sig_b64: &str,
) -> Result<(), String> {
    let sig_bytes = BASE64
        .decode(sig_b64.trim())
        .map_err(|e| format!("更新包签名 Base64 解码失败: {e}"))?;
    let msg = canonical_signature_message(version, platform_key, sha256_hex);
    let key = UnparsedPublicKey::new(&ED25519, pubkey_bytes);
    key.verify(msg.as_bytes(), &sig_bytes)
        .map_err(|_| "更新包 Ed25519 签名校验未通过，已拒绝安装".to_owned())
}

fn updates_root_dir() -> PathBuf {
    unbezel_transport::storage::data_dir().join("updates")
}

fn build_http_client(timeout: Duration) -> Result<reqwest::Client, String> {
    reqwest::Client::builder()
        .use_rustls_tls()
        .min_tls_version(reqwest::tls::Version::TLS_1_2)
        .connect_timeout(HTTP_CONNECT_TIMEOUT)
        .timeout(timeout)
        .user_agent(format!("Unbezel/{APP_VERSION} ({})", current_platform_key()))
        .build()
        .map_err(|e| format!("初始化 HTTP 客户端失败: {e}"))
}

/// Fetches the release manifest and checks whether a newer version exists for this platform.
pub(crate) async fn check_update(
    manifest_url: &str,
    expected: Option<(&str, &str)>,
) -> Result<CheckOutcome, String> {
    if !is_allowed_manifest_url(manifest_url) {
        return Err(format!("不允许的更新清单地址: {manifest_url}"));
    }

    let client = build_http_client(HTTP_MANIFEST_TIMEOUT)?;
    let resp = client
        .get(manifest_url)
        .header(reqwest::header::CACHE_CONTROL, "no-cache")
        .send()
        .await
        .map_err(|e| format!("请求更新清单失败: {e}"))?;

    if !resp.status().is_success() {
        return Err(format!(
            "更新清单返回 HTTP 状态码 {} ({manifest_url})",
            resp.status()
        ));
    }

    let manifest: UpdateManifest = resp
        .json()
        .await
        .map_err(|e| format!("解析更新清单 JSON 失败: {e}"))?;

    let latest_clean = parse_semver(&manifest.version)?.to_string();
    let current_clean = parse_semver(APP_VERSION)?.to_string();

    let channel = manifest.channel.unwrap_or_else(|| "stable".into());
    if channel.is_empty()
        || channel.len() > 48
        || !channel
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_-.".contains(&b))
    {
        return Err("更新渠道无效".into());
    }
    if expected.is_some_and(|(version, source)| version != latest_clean || source != channel) {
        return Err("版本或渠道已变化，请重新确认更新".into());
    }

    if !is_newer_version(&current_clean, &latest_clean) {
        return Ok(CheckOutcome::UpToDate {
            channel,
            latest_version: latest_clean,
        });
    }

    let platform_key = current_platform_key().to_owned();
    let Some(artifact) = manifest.platforms.get(&platform_key).cloned() else {
        return Err(format!(
            "新版本 v{latest_clean} 暂未提供当前平台 ({platform_key}) 的安装包"
        ));
    };

    if !is_valid_sha256_hex(&artifact.sha256) {
        return Err(format!(
            "更新清单中的 SHA-256 格式无效: {}",
            artifact.sha256
        ));
    }
    if !is_allowed_manifest_url(&artifact.url) {
        return Err(format!("更新清单中的下载地址不安全: {}", artifact.url));
    }

    Ok(CheckOutcome::Available(AvailableRelease {
        channel,
        version: latest_clean,
        notes: manifest.notes,
        platform_key,
        artifact,
    }))
}

fn is_valid_sha256_hex(raw: &str) -> bool {
    let s = raw.trim();
    s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Streams the update archive to `~/.unbezel/updates/<version>/`, computes SHA-256 on the fly,
/// verifies the digest and optional Ed25519 signature, and extracts & validates the staged payload.
pub(crate) async fn download_verify_and_stage<F>(
    release: &AvailableRelease,
    on_progress: F,
) -> Result<StagedPayload, String>
where
    F: FnMut(u64, u64) + Send,
{
    download_verify_and_stage_in(&updates_root_dir(), release, on_progress).await
}

#[allow(clippy::too_many_lines)]
async fn download_verify_and_stage_in<F>(
    updates_root: &Path,
    release: &AvailableRelease,
    mut on_progress: F,
) -> Result<StagedPayload, String>
where
    F: FnMut(u64, u64) + Send,
{
    let target = detect_install_target()?;
    let version_dir = updates_root.join(format!("v{}", release.version));
    let _ = fs::remove_dir_all(&version_dir);
    fs::create_dir_all(&version_dir).map_err(|e| format!("创建更新缓存目录失败: {e}"))?;

    let archive_kind = infer_archive_kind(&release.artifact);
    let archive_ext = match archive_kind {
        ArchiveKind::TarGz => "tar.gz",
        ArchiveKind::Zip => "zip",
        ArchiveKind::Dmg => "dmg",
        ArchiveKind::WindowsSetup => "exe",
    };
    let archive_path = version_dir.join(format!("unbezel-{}.{archive_ext}", release.version));

    let mut urls = Vec::with_capacity(1 + release.artifact.fallback_urls.len());
    urls.push(release.artifact.url.clone());
    for fb in &release.artifact.fallback_urls {
        if is_allowed_manifest_url(fb) {
            urls.push(fb.clone());
        }
    }

    let mut last_err = String::from("无可用下载地址");
    let mut computed_sha256 = None;
    for url in &urls {
        match download_single_url(url, &archive_path, release.artifact.size, &mut on_progress).await
        {
            Ok(hex) => {
                computed_sha256 = Some(hex);
                break;
            }
            Err(e) => {
                last_err = e;
                let _ = fs::remove_file(&archive_path);
            }
        }
    }

    let Some(actual_sha) = computed_sha256 else {
        return Err(format!("下载更新包失败: {last_err}"));
    };

    let expected_sha = release.artifact.sha256.trim().to_ascii_lowercase();
    if actual_sha != expected_sha {
        let _ = fs::remove_file(&archive_path);
        return Err(format!(
            "更新包 SHA-256 校验失败（期望 {}…，实际 {}…）",
            &expected_sha[..12],
            &actual_sha[..12]
        ));
    }

    if let Some(pubkey) = active_pubkey_bytes()? {
        let sig = release
            .artifact
            .signature
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .ok_or_else(|| "更新清单缺少 Ed25519 签名，已拒绝安装".to_owned())?;
        verify_ed25519_signature(
            &pubkey,
            &release.version,
            &release.platform_key,
            &actual_sha,
            sig,
        )?;
    }

    let keep_signed_archive = cfg!(target_os = "windows")
        && archive_kind == ArchiveKind::Zip
        && release
            .artifact
            .signature
            .as_deref()
            .is_some_and(|s| !s.trim().is_empty());

    if archive_kind == ArchiveKind::WindowsSetup {
        let install_dir = match &target {
            InstallTarget::StandaloneBinary { exe_path, .. } => exe_path
                .parent()
                .map(Path::to_path_buf)
                .filter(|dir| {
                    // When migrating from a legacy per-user install under `%LOCALAPPDATA%`,
                    // omit `/DIR=` so the per-machine Inno Setup installer moves cleanly into
                    // `C:\Program Files\Unbezel` (where `LocalSystem` can run directly).
                    let lower = dir.to_string_lossy().replace('/', "\\").to_ascii_lowercase();
                    !lower.contains(r"\appdata\local\")
                }),
            InstallTarget::WindowsSetup { install_dir } => install_dir.clone(),
            InstallTarget::MacAppBundle { .. } => None,
        };
        return Ok(StagedPayload {
            target: InstallTarget::WindowsSetup { install_dir },
            staged_primary: archive_path.clone(),
            staged_cli: None,
            version: release.version.clone(),
            platform_key: release.platform_key.clone(),
            archive_path: Some(archive_path),
            archive_ext: Some(archive_ext.to_owned()),
            signature_b64: release.artifact.signature.clone(),
        });
    }

    let extract_dir = version_dir.join("extracted");
    fs::create_dir_all(&extract_dir).map_err(|e| format!("创建解压目录失败: {e}"))?;

    let archive_for_extract = archive_path.clone();
    let extract_for_blocking = extract_dir.clone();
    tokio::task::spawn_blocking(move || match archive_kind {
        ArchiveKind::TarGz => extract_tar_gz(&archive_for_extract, &extract_for_blocking),
        ArchiveKind::Zip => extract_zip(&archive_for_extract, &extract_for_blocking),
        ArchiveKind::Dmg => extract_dmg(&archive_for_extract, &extract_for_blocking),
        ArchiveKind::WindowsSetup => Ok(()),
    })
    .await
    .map_err(|e| format!("解压任务异常退出: {e}"))??;

    if !keep_signed_archive {
        let _ = fs::remove_file(&archive_path);
    }
    let mut staged = prepare_staged_payload(&extract_dir, target)?;
    staged.version.clone_from(&release.version);
    staged.platform_key.clone_from(&release.platform_key);
    if keep_signed_archive {
        staged.archive_path = Some(archive_path);
        staged.archive_ext = Some(archive_ext.to_owned());
        staged.signature_b64.clone_from(&release.artifact.signature);
    }
    Ok(staged)
}

async fn download_single_url<F>(
    url: &str,
    dest_path: &Path,
    expected_size: u64,
    on_progress: &mut F,
) -> Result<String, String>
where
    F: FnMut(u64, u64) + Send,
{
    let client = build_http_client(HTTP_DOWNLOAD_TIMEOUT)?;
    let mut resp = client
        .get(url)
        .send()
        .await
        .map_err(|e| format!("连接下载源失败 ({url}): {e}"))?;

    if !resp.status().is_success() {
        return Err(format!("下载源返回 HTTP {} ({url})", resp.status()));
    }

    let total = resp.content_length().unwrap_or(expected_size);
    if total > MAX_ARCHIVE_BYTES {
        return Err(format!("更新包体积超过安全上限 ({total} 字节)"));
    }

    let mut file = tokio::fs::File::create(dest_path)
        .await
        .map_err(|e| format!("创建临时下载文件失败: {e}"))?;
    let mut hasher = Sha256::new();
    let mut downloaded: u64 = 0;
    let mut last_emit = Instant::now();
    on_progress(0, total);

    while let Some(chunk) = resp
        .chunk()
        .await
        .map_err(|e| format!("读取下载数据流失败: {e}"))?
    {
        downloaded = downloaded.saturating_add(chunk.len() as u64);
        if downloaded > MAX_ARCHIVE_BYTES {
            return Err("下载体积超过安全上限，已中止".to_owned());
        }
        hasher.update(&chunk);
        file.write_all(&chunk)
            .await
            .map_err(|e| format!("写入更新包失败: {e}"))?;
        if last_emit.elapsed() >= Duration::from_millis(120) {
            on_progress(downloaded, total.max(downloaded));
            last_emit = Instant::now();
        }
    }

    file.flush()
        .await
        .map_err(|e| format!("刷新下载文件失败: {e}"))?;
    on_progress(downloaded, total.max(downloaded));

    let digest = hasher.finalize();
    Ok(hex_lower(&digest))
}

fn hex_lower(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ArchiveKind {
    TarGz,
    Zip,
    Dmg,
    WindowsSetup,
}

fn infer_archive_kind(artifact: &PlatformArtifact) -> ArchiveKind {
    if let Some(ref explicit) = artifact.archive {
        let lower = explicit.trim().to_ascii_lowercase();
        if lower == "exe" || lower == "setup.exe" {
            return ArchiveKind::WindowsSetup;
        }
        if lower == "dmg" {
            return ArchiveKind::Dmg;
        }
        if lower == "zip" {
            return ArchiveKind::Zip;
        }
        if lower == "tar.gz" || lower == "tgz" {
            return ArchiveKind::TarGz;
        }
    }
    if let Some(ext) = Path::new(&artifact.url).extension().and_then(|s| s.to_str()) {
        if ext.eq_ignore_ascii_case("exe") {
            return ArchiveKind::WindowsSetup;
        }
        if ext.eq_ignore_ascii_case("dmg") {
            return ArchiveKind::Dmg;
        }
        if ext.eq_ignore_ascii_case("zip") {
            return ArchiveKind::Zip;
        }
    }
    ArchiveKind::TarGz
}

fn is_safe_relative_path(path: &Path) -> bool {
    if path.is_absolute() {
        return false;
    }
    for comp in path.components() {
        match comp {
            Component::Normal(_) | Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => return false,
        }
    }
    true
}

pub(crate) fn extract_tar_gz(archive_path: &Path, dest_dir: &Path) -> Result<(), String> {
    extract_tar_gz_with_limit(archive_path, dest_dir, MAX_EXTRACTED_BYTES, MAX_ARCHIVE_ENTRIES)
}

fn extract_tar_gz_with_limit(
    archive_path: &Path,
    dest_dir: &Path,
    max_extracted_bytes: u64,
    max_entries: usize,
) -> Result<(), String> {
    let file = fs::File::open(archive_path).map_err(|e| format!("打开 tar.gz 失败: {e}"))?;
    let gz = GzDecoder::new(file);
    let mut archive = tar::Archive::new(gz);
    archive.set_preserve_permissions(true);

    let entries = archive
        .entries()
        .map_err(|e| format!("读取 tar.gz 目录失败: {e}"))?;
    let mut entry_count = 0usize;
    let mut total_extracted = 0u64;
    for entry_res in entries {
        entry_count += 1;
        if entry_count > max_entries {
            return Err(format!("更新包条目数超过安全上限 ({max_entries})，已拒绝解压"));
        }
        let mut entry = entry_res.map_err(|e| format!("读取 tar.gz 条目失败: {e}"))?;
        let entry_size = entry.size();
        total_extracted = total_extracted.saturating_add(entry_size);
        if total_extracted > max_extracted_bytes {
            return Err(format!(
                "更新包解压总体积超过安全上限 ({max_extracted_bytes} B)，已拒绝解压"
            ));
        }
        let rel_path = entry
            .path()
            .map_err(|e| format!("解析 tar.gz 路径失败: {e}"))?
            .into_owned();
        if !is_safe_relative_path(&rel_path) {
            return Err(format!(
                "更新包包含不安全路径 `{}`，已拒绝解压",
                rel_path.display()
            ));
        }
        let entry_type = entry.header().entry_type();
        if (entry_type.is_symlink() || entry_type.is_hard_link())
            && let Ok(Some(link)) = entry.link_name()
            && !is_safe_relative_path(&link)
        {
            return Err(format!(
                "更新包包含不安全符号链接 `{}`，已拒绝解压",
                link.display()
            ));
        }
        let target_path = dest_dir.join(&rel_path);
        if let Some(parent) = target_path.parent() {
            fs::create_dir_all(parent).map_err(|e| format!("创建解压子目录失败: {e}"))?;
        }
        entry
            .unpack(&target_path)
            .map_err(|e| format!("解压 `{}` 失败: {e}", rel_path.display()))?;
    }
    Ok(())
}

pub(crate) fn extract_zip(archive_path: &Path, dest_dir: &Path) -> Result<(), String> {
    extract_zip_with_limit(archive_path, dest_dir, MAX_EXTRACTED_BYTES, MAX_ARCHIVE_ENTRIES)
}

fn extract_zip_with_limit(
    archive_path: &Path,
    dest_dir: &Path,
    max_extracted_bytes: u64,
    max_entries: usize,
) -> Result<(), String> {
    use std::io::Read as _;

    let file = fs::File::open(archive_path).map_err(|e| format!("打开 zip 失败: {e}"))?;
    let mut archive =
        zip::ZipArchive::new(file).map_err(|e| format!("解析 zip 归档失败: {e}"))?;
    if archive.len() > max_entries {
        return Err(format!(
            "更新 zip 条目数 ({}) 超过安全上限 ({max_entries})，已拒绝解压",
            archive.len()
        ));
    }

    let mut total_extracted = 0u64;
    for idx in 0..archive.len() {
        let entry = archive
            .by_index(idx)
            .map_err(|e| format!("读取 zip 条目失败: {e}"))?;
        let Some(rel_path) = entry.enclosed_name() else {
            return Err("更新 zip 包含路径穿越条目，已拒绝解压".to_owned());
        };
        let out_path = dest_dir.join(rel_path);
        if entry.is_dir() {
            fs::create_dir_all(&out_path).map_err(|e| format!("创建目录失败: {e}"))?;
        } else {
            let remaining = max_extracted_bytes.saturating_sub(total_extracted);
            if entry.size() > remaining {
                return Err(format!(
                    "更新 zip 解压总体积超过安全上限 ({max_extracted_bytes} B)，已拒绝解压"
                ));
            }
            if let Some(parent) = out_path.parent() {
                fs::create_dir_all(parent).map_err(|e| format!("创建父目录失败: {e}"))?;
            }
            let mut out_file =
                fs::File::create(&out_path).map_err(|e| format!("创建解压文件失败: {e}"))?;
            #[cfg(unix)]
            let unix_mode = entry.unix_mode();
            // Enforce actual decompressed byte limit regardless of forged zip central-directory header.
            let mut limited = entry.take(remaining.saturating_add(1));
            let written = io::copy(&mut limited, &mut out_file)
                .map_err(|e| format!("写出解压文件失败: {e}"))?;
            total_extracted = total_extracted.saturating_add(written);
            if total_extracted > max_extracted_bytes {
                let _ = fs::remove_file(&out_path);
                return Err(format!(
                    "更新 zip 实际解压体积超过安全上限 ({max_extracted_bytes} B)，已拒绝解压"
                ));
            }
            #[cfg(unix)]
            if let Some(mode) = unix_mode {
                use std::os::unix::fs::PermissionsExt;
                let _ = fs::set_permissions(&out_path, fs::Permissions::from_mode(mode));
            }
        }
    }
    Ok(())
}

/// Mounts a macOS `.dmg` disk image read-only with `hdiutil`, copies out the `.app` bundle
/// via `ditto` (preserving code signatures, symlinks, and notarization tickets), and detaches.
pub(crate) fn extract_dmg(dmg_path: &Path, dest_dir: &Path) -> Result<(), String> {
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (dmg_path, dest_dir);
        Err("仅 macOS 支持挂载 .dmg 更新镜像".to_owned())
    }
    #[cfg(target_os = "macos")]
    {
        let mount_point = dest_dir.join(".dmg-mount");
        let _ = fs::remove_dir_all(&mount_point);
        fs::create_dir_all(&mount_point).map_err(|e| format!("创建 DMG 挂载点失败: {e}"))?;

        let attach_out = Command::new("hdiutil")
            .arg("attach")
            .arg(dmg_path)
            .args([
                "-nobrowse",
                "-readonly",
                "-noverify",
                "-noautoopen",
                "-mountpoint",
            ])
            .arg(&mount_point)
            .output()
            .map_err(|e| format!("调用 hdiutil 挂载 DMG 失败: {e}"))?;

        if !attach_out.status.success() {
            let _ = fs::remove_dir_all(&mount_point);
            let stderr = String::from_utf8_lossy(&attach_out.stderr);
            return Err(format!("挂载 DMG 更新镜像失败: {}", stderr.trim()));
        }

        let copy_res = (|| -> Result<(), String> {
            let app_in_dmg = find_mac_app_bundle(&mount_point, 2)
                .ok_or_else(|| "DMG 镜像中未找到 Unbezel.app 应用包".to_owned())?;
            let app_name = app_in_dmg
                .file_name()
                .ok_or_else(|| "无法解析 DMG 中 .app 名称".to_owned())?;
            let out_app = dest_dir.join(app_name);
            let _ = fs::remove_dir_all(&out_app);

            // Use `ditto` on macOS so symlinks, xattrs, and notarization tickets stay intact.
            let ditto_out = Command::new("ditto")
                .arg(&app_in_dmg)
                .arg(&out_app)
                .output()
                .map_err(|e| format!("调用 ditto 复制应用包失败: {e}"))?;
            if !ditto_out.status.success() {
                let stderr = String::from_utf8_lossy(&ditto_out.stderr);
                return Err(format!("从 DMG 复制 Unbezel.app 失败: {}", stderr.trim()));
            }
            Ok(())
        })();

        let _ = Command::new("hdiutil")
            .arg("detach")
            .arg(&mount_point)
            .arg("-force")
            .output();
        let _ = fs::remove_dir_all(&mount_point);

        copy_res
    }
}

/// Detects whether the current executable lives inside a macOS `.app` bundle or as a standalone binary.
pub(crate) fn detect_install_target() -> Result<InstallTarget, String> {
    let exe = std::env::current_exe().map_err(|e| format!("无法获取当前程序路径: {e}"))?;
    let exe = fs::canonicalize(&exe).unwrap_or(exe);

    #[cfg(target_os = "macos")]
    {
        // Typical layout: /Applications/Unbezel.app/Contents/MacOS/Unbezel
        if let Some(macos_dir) = exe.parent()
            && macos_dir.file_name().and_then(|s| s.to_str()) == Some("MacOS")
            && let Some(contents_dir) = macos_dir.parent()
            && contents_dir.file_name().and_then(|s| s.to_str()) == Some("Contents")
            && let Some(bundle_dir) = contents_dir.parent()
            && bundle_dir
                .extension()
                .and_then(|s| s.to_str())
                .is_some_and(|ext| ext.eq_ignore_ascii_case("app"))
        {
            return Ok(InstallTarget::MacAppBundle {
                app_bundle: bundle_dir.to_path_buf(),
            });
        }
    }

    let cli_name = if cfg!(target_os = "windows") {
        "unbezel-cli.exe"
    } else {
        "unbezel-cli"
    };
    let cli_path = exe
        .parent()
        .map(|dir| dir.join(cli_name))
        .filter(|p| p.exists());

    Ok(InstallTarget::StandaloneBinary {
        exe_path: exe,
        cli_path,
    })
}

fn prepare_staged_payload(
    extracted_dir: &Path,
    target: InstallTarget,
) -> Result<StagedPayload, String> {
    match &target {
        InstallTarget::MacAppBundle { .. } => {
            let app_bundle = find_mac_app_bundle(extracted_dir, 4)
                .ok_or_else(|| "解压后的更新包中未找到 Unbezel.app 应用包".to_owned())?;
            let exec_candidate = app_bundle.join("Contents/MacOS/Unbezel");
            if !exec_candidate.exists() {
                return Err("更新包内的 Unbezel.app 缺少 Contents/MacOS/Unbezel 可执行文件".to_owned());
            }
            #[cfg(target_os = "macos")]
            {
                let verify = Command::new("codesign")
                    .args(["--verify", "--deep", "--strict"])
                    .arg(&app_bundle)
                    .output();
                if let Ok(out) = verify
                    && !out.status.success()
                {
                    let stderr = String::from_utf8_lossy(&out.stderr);
                    return Err(format!(
                        "新版 Unbezel.app 代码签名校验失败: {}",
                        stderr.trim()
                    ));
                }
            }
            Ok(StagedPayload {
                target,
                staged_primary: app_bundle,
                staged_cli: None,
                version: String::new(),
                platform_key: String::new(),
                archive_path: None,
                archive_ext: None,
                signature_b64: None,
            })
        }
        InstallTarget::StandaloneBinary { .. } => {
            let primary_names: &[&str] = if cfg!(target_os = "windows") {
                &["unbezel-app.exe", "Unbezel.exe"]
            } else {
                &["unbezel-app", "Unbezel"]
            };
            let staged_primary = find_named_file(extracted_dir, primary_names, 5)
                .ok_or_else(|| "解压后的更新包中未找到 unbezel-app 主程序".to_owned())?;

            let cli_names: &[&str] = if cfg!(target_os = "windows") {
                &["unbezel-cli.exe"]
            } else {
                &["unbezel-cli"]
            };
            let staged_cli = find_named_file(extracted_dir, cli_names, 5);
            Ok(StagedPayload {
                target,
                staged_primary,
                staged_cli,
                version: String::new(),
                platform_key: String::new(),
                archive_path: None,
                archive_ext: None,
                signature_b64: None,
            })
        }
        InstallTarget::WindowsSetup { .. } => {
            Err("Windows 安装程序无需解压暂存目录".to_owned())
        }
    }
}

fn find_mac_app_bundle(dir: &Path, max_depth: usize) -> Option<PathBuf> {
    if max_depth == 0 {
        return None;
    }
    let entries = fs::read_dir(dir).ok()?;
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            if path
                .extension()
                .and_then(|s| s.to_str())
                .is_some_and(|ext| ext.eq_ignore_ascii_case("app"))
                && path.join("Contents/MacOS").is_dir()
            {
                return Some(path);
            }
            if let Some(found) = find_mac_app_bundle(&path, max_depth - 1) {
                return Some(found);
            }
        }
    }
    None
}

fn find_named_file(dir: &Path, names: &[&str], max_depth: usize) -> Option<PathBuf> {
    if max_depth == 0 {
        return None;
    }
    let entries = fs::read_dir(dir).ok()?;
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_file() {
            if let Some(fname) = path.file_name().and_then(|s| s.to_str())
                && names.iter().any(|n| fname.eq_ignore_ascii_case(n))
            {
                return Some(path);
            }
        } else if path.is_dir()
            && let Some(found) = find_named_file(&path, names, max_depth - 1)
        {
            return Some(found);
        }
    }
    None
}

#[cfg(target_os = "macos")]
const MACOS_APPLIER_SCRIPT: &str = r#"
trap '' HUP
set -u
OLD_PID="$1"
KIND="$2"
SRC="$3"
DST="$4"
CLI_SRC="$5"
CLI_DST="$6"
LOG_FILE="$7"

exec >"$LOG_FILE" 2>&1
echo "[unbezel-applier] start pid=$OLD_PID kind=$KIND src=$SRC dst=$DST"

i=0
while [ "$i" -lt 200 ]; do
  if ! kill -0 "$OLD_PID" 2>/dev/null; then
    break
  fi
  sleep 0.1
  i=$((i + 1))
done
sleep 0.3

if [ "$KIND" = "mac-app" ]; then
  BAK="${DST}.unbezel-bak"
  rm -rf "$BAK"
  MOVED_OLD=0
  if [ -e "$DST" ]; then
    if ! mv "$DST" "$BAK"; then
      echo "[unbezel-applier] failed to back up $DST"
      exit 1
    fi
    MOVED_OLD=1
  fi
  if ! mv "$SRC" "$DST"; then
    echo "[unbezel-applier] mv failed, falling back to cp -R"
    if ! cp -R "$SRC" "$DST"; then
      echo "[unbezel-applier] copy failed, rolling back"
      rm -rf "$DST"
      [ "$MOVED_OLD" = "1" ] && mv "$BAK" "$DST"
      exit 1
    fi
    rm -rf "$SRC"
  fi
  rm -rf "$BAK"
  xattr -dr com.apple.quarantine "$DST" 2>/dev/null || true
  touch "$DST" 2>/dev/null || true
  echo "[unbezel-applier] launching app bundle $DST"
  if ! open -n "$DST" --args --cleanup-old; then
    echo "[unbezel-applier] open -n failed, falling back to direct binary launch"
    nohup "$DST/Contents/MacOS/Unbezel" --cleanup-old >/dev/null 2>&1 &
  fi
else
  BAK="${DST}.unbezel-old"
  rm -f "$BAK"
  MOVED_OLD=0
  if [ -e "$DST" ]; then
    if ! mv "$DST" "$BAK"; then
      echo "[unbezel-applier] failed to back up $DST"
      exit 1
    fi
    MOVED_OLD=1
  fi
  if ! mv "$SRC" "$DST"; then
    if ! cp "$SRC" "$DST"; then
      echo "[unbezel-applier] copy failed, rolling back"
      [ "$MOVED_OLD" = "1" ] && mv "$BAK" "$DST"
      exit 1
    fi
    rm -f "$SRC"
  fi
  chmod +x "$DST" 2>/dev/null || true
  rm -f "$BAK"
  if [ -n "$CLI_SRC" ] && [ -n "$CLI_DST" ] && [ -f "$CLI_SRC" ]; then
    mv "$CLI_SRC" "$CLI_DST" 2>/dev/null || cp "$CLI_SRC" "$CLI_DST" 2>/dev/null || true
    chmod +x "$CLI_DST" 2>/dev/null || true
  fi
  echo "[unbezel-applier] launching standalone binary $DST"
  nohup "$DST" --cleanup-old >/dev/null 2>&1 &
fi
echo "[unbezel-applier] done"
"#;

/// Spawns a detached update applier so the running app can exit cleanly while the swap proceeds.
///
/// On macOS, uses the system `/bin/sh` with positional arguments instead of copying our own
/// Mach-O binary out of the `.app` bundle (copying a bundle-signed arm64 binary out of its
/// bundle triggers AMFI `SIGKILL` / exit 137 on Apple Silicon).
#[cfg(target_os = "macos")]
pub(crate) fn spawn_apply_helper(staged: &StagedPayload) -> Result<(), String> {
    let updates_dir = updates_root_dir();
    fs::create_dir_all(&updates_dir).map_err(|e| format!("创建更新目录失败: {e}"))?;
    let log_file = updates_dir.join("last-apply.log");
    let pid = std::process::id().to_string();

    let (kind, dst, cli_src, cli_dst) = match &staged.target {
        InstallTarget::MacAppBundle { app_bundle } => (
            "mac-app",
            app_bundle.as_os_str().to_os_string(),
            std::ffi::OsString::new(),
            std::ffi::OsString::new(),
        ),
        InstallTarget::StandaloneBinary { exe_path, cli_path } => {
            let (c_src, c_dst) = if let Some(ref src) = staged.staged_cli {
                let dst = cli_path.clone().unwrap_or_else(|| {
                    exe_path
                        .parent()
                        .map_or_else(|| PathBuf::from("unbezel-cli"), |d| d.join("unbezel-cli"))
                });
                (src.as_os_str().to_os_string(), dst.as_os_str().to_os_string())
            } else {
                (std::ffi::OsString::new(), std::ffi::OsString::new())
            };
            ("binary", exe_path.as_os_str().to_os_string(), c_src, c_dst)
        }
        InstallTarget::WindowsSetup { .. } => {
            return Err("macOS 不支持执行 Windows .exe 安装程序".to_owned());
        }
    };

    let mut cmd = Command::new("/bin/sh");
    cmd.arg("-c")
        .arg(MACOS_APPLIER_SCRIPT)
        .arg("unbezel-applier")
        .arg(&pid)
        .arg(kind)
        .arg(&staged.staged_primary)
        .arg(&dst)
        .arg(&cli_src)
        .arg(&cli_dst)
        .arg(&log_file)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());

    cmd.spawn()
        .map_err(|e| format!("启动 macOS 更新安装进程失败: {e}"))?;
    Ok(())
}

/// Quotes a single argument according to Windows `CommandLineToArgvW` rules for `ShellExecuteExW`.
#[cfg(any(target_os = "windows", test))]
fn windows_quote_arg(arg: &str) -> String {
    if !arg.is_empty()
        && !arg
            .bytes()
            .any(|b| matches!(b, b' ' | b'\t' | b'\n' | b'\x0b' | b'"'))
    {
        return arg.to_owned();
    }
    let mut out = String::with_capacity(arg.len() + 2);
    out.push('"');
    let mut backslashes = 0usize;
    for ch in arg.chars() {
        match ch {
            '\\' => backslashes += 1,
            '"' => {
                for _ in 0..=(backslashes * 2) {
                    out.push('\\');
                }
                backslashes = 0;
                out.push('"');
            }
            _ => {
                for _ in 0..backslashes {
                    out.push('\\');
                }
                backslashes = 0;
                out.push(ch);
            }
        }
    }
    for _ in 0..(backslashes * 2) {
        out.push('\\');
    }
    out.push('"');
    out
}

/// Checks whether writing into `dir` requires Windows UAC elevation (e.g., `C:\Program Files\Unbezel`).
#[cfg(target_os = "windows")]
fn dir_requires_elevation_windows(dir: &Path) -> bool {
    let probe = dir.join(format!(".unbezel-write-probe-{}", std::process::id()));
    match fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&probe)
    {
        Ok(_) => {
            let _ = fs::remove_file(&probe);
            false
        }
        Err(err) => err.kind() == io::ErrorKind::PermissionDenied,
    }
}

/// Builds a validated `ElevatedUpdateRequest` for the `LocalSystem` zero-UAC service updater
/// when the staged payload retains its signed `.zip` archive file.
#[cfg(any(target_os = "windows", test))]
fn build_signed_service_update_request(
    staged: &StagedPayload,
) -> Option<unbezel_platform::win_elevated::ElevatedUpdateRequest> {
    let archive_path = staged.archive_path.as_ref()?;
    if !archive_path.is_file() {
        return None;
    }
    let archive_ext = staged.archive_ext.as_deref()?;
    if archive_ext != "zip" {
        return None;
    }
    let signature_b64 = staged
        .signature_b64
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())?;
    let version = staged.version.trim();
    if version.is_empty() {
        return None;
    }
    let req = unbezel_platform::win_elevated::ElevatedUpdateRequest {
        archive_path: archive_path.to_string_lossy().into_owned(),
        archive_ext: archive_ext.to_owned(),
        version: version.to_owned(),
        platform_key: staged.platform_key.clone(),
        signature_b64: signature_b64.to_owned(),
    };
    unbezel_platform::win_elevated::validate_elevated_update_request(&req).ok()?;
    Some(req)
}

/// Attempts to hand off an Ed25519-signed update to the running `LocalSystem` `UnbezelInputService`
/// so the upgrade completes silently with zero UAC prompts. Returns `false` to fall back cleanly
/// to the standard UAC applier whenever the service is absent, older, or the build lacks a
/// compile-time Ed25519 public key.
#[cfg(target_os = "windows")]
fn try_spawn_signed_service_update(staged: &StagedPayload) -> bool {
    if !unbezel_platform::windows_input_service_installed() {
        return false;
    }
    if compiled_update_pubkey_bytes().ok().flatten().is_none() {
        return false;
    }
    let Some(req) = build_signed_service_update_request(staged) else {
        return false;
    };
    match unbezel_platform::request_windows_signed_service_update(&req, Duration::from_millis(1200))
    {
        Ok(()) => true,
        Err(err) => {
            eprintln!("Unbezel signed service update unavailable, falling back to UAC: {err}");
            false
        }
    }
}

/// Copies the current executable to a temporary applier directory and spawns it detached
/// with `--apply-update` so the running app can exit cleanly while the swap proceeds.
#[cfg(not(target_os = "macos"))]
#[allow(clippy::too_many_lines)]
pub(crate) fn spawn_apply_helper(staged: &StagedPayload) -> Result<(), String> {
    use std::time::{SystemTime, UNIX_EPOCH};

    #[cfg(target_os = "windows")]
    if try_spawn_signed_service_update(staged) {
        return Ok(());
    }

    if let InstallTarget::WindowsSetup { ref install_dir } = staged.target {
        #[cfg(target_os = "windows")]
        {
            let mut args = vec![
                "/VERYSILENT".to_owned(),
                "/SUPPRESSMSGBOXES".to_owned(),
                "/NORESTART".to_owned(),
                "/SP-".to_owned(),
                "/CLOSEAPPLICATIONS".to_owned(),
            ];
            if let Some(dir) = install_dir {
                args.push(format!("/DIR={}", dir.display()));
            }
            let arg_line = args
                .iter()
                .map(|a| windows_quote_arg(a))
                .collect::<Vec<_>>()
                .join(" ");
            return unbezel_platform::run_windows_elevated_detached(
                &staged.staged_primary,
                &arg_line,
            )
            .map_err(|e| format!("启动 Windows 安装程序失败: {e}"));
        }
        #[cfg(not(target_os = "windows"))]
        {
            let _ = install_dir;
            return Err("当前平台不支持执行 Windows 安装程序".to_owned());
        }
    }

    let current_exe =
        std::env::current_exe().map_err(|e| format!("无法获取当前程序路径: {e}"))?;
    let applier_dir = updates_root_dir().join("applier");
    fs::create_dir_all(&applier_dir).map_err(|e| format!("创建更新器目录失败: {e}"))?;

    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis());
    let helper_name = if cfg!(target_os = "windows") {
        format!("unbezel-applier-{ts}.exe")
    } else {
        format!("unbezel-applier-{ts}")
    };
    let helper_path = applier_dir.join(helper_name);
    fs::copy(&current_exe, &helper_path)
        .map_err(|e| format!("复制自更新辅助进程失败: {e}"))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&helper_path, fs::Permissions::from_mode(0o755));
    }

    let pid = std::process::id().to_string();
    let mut raw_args: Vec<String> = vec!["--apply-update".to_owned(), "--pid".to_owned(), pid];

    #[cfg(target_os = "windows")]
    let service_installed = unbezel_platform::windows_input_service_installed();
    #[cfg(target_os = "windows")]
    let mut needs_elevation = service_installed;

    match &staged.target {
        InstallTarget::MacAppBundle { app_bundle } => {
            raw_args.extend([
                "--kind".to_owned(),
                "mac-app".to_owned(),
                "--src".to_owned(),
                staged.staged_primary.to_string_lossy().into_owned(),
                "--dst".to_owned(),
                app_bundle.to_string_lossy().into_owned(),
            ]);
        }
        InstallTarget::StandaloneBinary { exe_path, cli_path } => {
            #[cfg(target_os = "windows")]
            {
                if exe_path
                    .parent()
                    .is_some_and(dir_requires_elevation_windows)
                {
                    needs_elevation = true;
                }
            }
            raw_args.extend([
                "--kind".to_owned(),
                "binary".to_owned(),
                "--src".to_owned(),
                staged.staged_primary.to_string_lossy().into_owned(),
                "--dst".to_owned(),
                exe_path.to_string_lossy().into_owned(),
            ]);
            if let Some(ref cli_src) = staged.staged_cli {
                let cli_dst = cli_path.clone().unwrap_or_else(|| {
                    let cli_name = if cfg!(target_os = "windows") {
                        "unbezel-cli.exe"
                    } else {
                        "unbezel-cli"
                    };
                    exe_path
                        .parent()
                        .map_or_else(|| PathBuf::from(cli_name), |d| d.join(cli_name))
                });
                raw_args.extend([
                    "--cli-src".to_owned(),
                    cli_src.to_string_lossy().into_owned(),
                    "--cli-dst".to_owned(),
                    cli_dst.to_string_lossy().into_owned(),
                ]);
            }
        }
        InstallTarget::WindowsSetup { .. } => unreachable!("handled above"),
    }

    #[cfg(target_os = "windows")]
    {
        if service_installed {
            raw_args.push("--refresh-windows-service".to_owned());
        }
        if needs_elevation {
            let arg_line = raw_args
                .iter()
                .map(|a| windows_quote_arg(a))
                .collect::<Vec<_>>()
                .join(" ");
            return unbezel_platform::run_windows_elevated_detached(&helper_path, &arg_line)
                .map_err(|e| format!("启动管理员更新辅助进程失败: {e}"));
        }
    }

    let mut cmd = Command::new(&helper_path);
    cmd.args(&raw_args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());

    cmd.spawn()
        .map_err(|e| format!("启动更新安装辅助进程失败: {e}"))?;
    Ok(())
}

/// Intercepts `--apply-signed-service-update`, `--apply-update`, and `--cleanup-old` CLI flags
/// before CPUI initialization.
///
/// Returns `Some(exit_code)` if the process handled an applier invocation and should exit
/// immediately; returns `None` to proceed with normal GUI startup.
pub(crate) fn maybe_run_cli_mode() -> Option<i32> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.iter().any(|a| a == "--cleanup-old") {
        cleanup_old_artifacts();
    }
    if args.iter().any(|a| a == "--apply-signed-service-update") {
        return Some(match run_apply_signed_service_update(&args) {
            Ok(()) => 0,
            Err(err) => {
                eprintln!("Unbezel signed service update applier failed: {err}");
                1
            }
        });
    }
    if !args.iter().any(|a| a == "--apply-update") {
        return None;
    }

    match run_apply_update(&args) {
        Ok(()) => Some(0),
        Err(err) => {
            eprintln!("Unbezel update applier failed: {err}");
            let log_path = updates_root_dir().join("last-apply-error.log");
            let _ = fs::write(log_path, format!("{err}\n"));
            Some(1)
        }
    }
}

/// Strictly verifies a staged archive before `LocalSystem` silent installation:
/// 1. `target_platform_key` must match `expected_platform_key`.
/// 2. `target_version` must parse as semver and be strictly greater than `current_version`
///    (anti-downgrade / anti-replay protection).
/// 3. Computes SHA-256 directly from the protected on-disk `payload_path`.
/// 4. Verifies the Ed25519 signature over `unbezel-update-v1:<ver>:<platform>:<sha256>`
///    using the compile-time embedded public key.
#[cfg(any(target_os = "windows", test))]
fn verify_signed_service_update_artifact(
    pubkey_bytes: &[u8],
    current_version: &str,
    expected_platform_key: &str,
    payload_path: &Path,
    target_version: &str,
    target_platform_key: &str,
    signature_b64: &str,
) -> Result<String, String> {
    if target_platform_key.trim() != expected_platform_key.trim() {
        return Err(format!(
            "更新包目标平台不匹配（期望 {expected_platform_key}，实际 {target_platform_key}）"
        ));
    }
    let cur_ver = parse_semver(current_version)?;
    let new_ver = parse_semver(target_version)?;
    if new_ver <= cur_ver {
        return Err(format!(
            "拒绝安装非严格升级版本（当前 v{cur_ver}，目标 v{new_ver}）"
        ));
    }
    let actual_sha =
        sha256_file(payload_path).map_err(|e| format!("计算受保护更新包 SHA-256 失败: {e}"))?;
    let clean_target = new_ver.to_string();
    verify_ed25519_signature(
        pubkey_bytes,
        &clean_target,
        expected_platform_key,
        &actual_sha,
        signature_b64,
    )?;
    Ok(actual_sha)
}

#[cfg(target_os = "windows")]
#[allow(clippy::too_many_lines)]
fn run_apply_signed_service_update(args: &[String]) -> Result<(), String> {
    let job_path = PathBuf::from(
        arg_value(args, "--job").ok_or_else(|| "缺少 --job 参数".to_owned())?,
    );
    // Validate staging containment, non-reparse handles, Admin/SYSTEM ownership, and trusted target
    // BEFORE touching any file or writing any diagnostic log.
    let job = unbezel_platform::verify_windows_protected_update_job(&job_path)
        .map_err(|e| format!("受保护更新任务校验失败: {e}"))?;
    let run_dir = job_path
        .parent()
        .ok_or_else(|| "无法解析受保护更新暂存目录".to_owned())?;

    let result = (|| -> Result<(), String> {
        let pubkey = compiled_update_pubkey_bytes()?
            .ok_or_else(|| "未内置编译期 Ed25519 更新公钥，已拒绝静默更新".to_owned())?;
        let payload_path = Path::new(&job.payload_path);
        verify_signed_service_update_artifact(
            &pubkey,
            APP_VERSION,
            current_platform_key(),
            payload_path,
            &job.version,
            &job.platform_key,
            &job.signature_b64,
        )?;

        if job.client_pid > 0 {
            wait_for_pid_exit(job.client_pid, Duration::from_secs(15));
        }

        let target_exe = PathBuf::from(&job.target_exe_path);
        match job.archive_ext.as_str() {
            "zip" => {
                let extracted_dir = run_dir.join("extracted");
                let _ = fs::remove_dir_all(&extracted_dir);
                fs::create_dir_all(&extracted_dir)
                    .map_err(|e| format!("创建静默更新解压目录失败: {e}"))?;
                extract_zip(payload_path, &extracted_dir)?;
                let staged_primary =
                    find_named_file(&extracted_dir, &["unbezel-app.exe", "Unbezel.exe"], 5)
                        .ok_or_else(|| "解压后的更新包中未找到 unbezel-app.exe 主程序".to_owned())?;
                let staged_cli = find_named_file(&extracted_dir, &["unbezel-cli.exe"], 5);
                let cli_dst = target_exe.parent().map(|d| d.join("unbezel-cli.exe"));
                apply_signed_service_standalone_binary(
                    &staged_primary,
                    &target_exe,
                    staged_cli.as_deref(),
                    cli_dst.as_deref(),
                    &job.version,
                    job.session_id,
                )
            }
            other => Err(format!("系统服务静默更新仅支持 .zip 压缩包，已拒绝: {other}")),
        }
    })();

    if let Err(ref err) = result {
        let _ = fs::write(run_dir.join("apply-error.log"), format!("{err}\n"));
    }
    result
}

#[cfg(not(target_os = "windows"))]
fn run_apply_signed_service_update(_args: &[String]) -> Result<(), String> {
    Err("仅 Windows 支持系统服务静默更新".to_owned())
}

fn cleanup_old_artifacts() {
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
        && let Ok(entries) = fs::read_dir(dir)
    {
        for entry in entries.flatten() {
            let path = entry.path();
            if path
                .file_name()
                .and_then(|s| s.to_str())
                .is_some_and(|n| n.ends_with(".unbezel-old"))
            {
                let _ = fs::remove_file(&path);
            }
        }
    }
    let applier_dir = updates_root_dir().join("applier");
    if let Ok(entries) = fs::read_dir(&applier_dir) {
        let current = std::env::current_exe().ok();
        for entry in entries.flatten() {
            let path = entry.path();
            if current.as_ref().is_some_and(|c| c == &path) {
                continue;
            }
            let _ = fs::remove_file(&path);
        }
    }
    if let Ok(entries) = fs::read_dir(updates_root_dir()) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir()
                && path
                    .file_name()
                    .and_then(|s| s.to_str())
                    .is_some_and(|n| n.starts_with('v'))
            {
                let _ = fs::remove_dir_all(&path);
            }
        }
    }
}

fn arg_value(args: &[String], flag: &str) -> Option<String> {
    args.windows(2)
        .find(|w| w[0] == flag)
        .map(|w| w[1].clone())
}

fn run_apply_update(args: &[String]) -> Result<(), String> {
    let old_pid: u32 = arg_value(args, "--pid")
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    let kind = arg_value(args, "--kind").ok_or_else(|| "缺少 --kind 参数".to_owned())?;
    let src = PathBuf::from(arg_value(args, "--src").ok_or_else(|| "缺少 --src 参数".to_owned())?);
    let dst = PathBuf::from(arg_value(args, "--dst").ok_or_else(|| "缺少 --dst 参数".to_owned())?);
    let cli_src = arg_value(args, "--cli-src").map(PathBuf::from);
    let cli_dst = arg_value(args, "--cli-dst").map(PathBuf::from);
    let refresh_windows_service = args.iter().any(|a| a == "--refresh-windows-service");

    if old_pid > 0 {
        wait_for_pid_exit(old_pid, Duration::from_secs(15));
    }

    match kind.as_str() {
        "mac-app" => apply_mac_app_bundle(&src, &dst),
        "binary" => apply_standalone_binary(
            &src,
            &dst,
            cli_src.as_deref(),
            cli_dst.as_deref(),
            refresh_windows_service,
        ),
        other => Err(format!("不支持的更新类型: {other}")),
    }
}

fn wait_for_pid_exit(pid: u32, max_wait: Duration) {
    let start = Instant::now();
    while start.elapsed() < max_wait {
        if !is_pid_alive(pid) {
            // Brief settle grace so OS releases file locks and sockets cleanly.
            std::thread::sleep(Duration::from_millis(250));
            return;
        }
        std::thread::sleep(Duration::from_millis(120));
    }
}

fn is_pid_alive(pid: u32) -> bool {
    #[cfg(unix)]
    {
        Command::new("kill")
            .args(["-0", &pid.to_string()])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    }
    #[cfg(target_os = "windows")]
    {
        Command::new("tasklist")
            .args(["/FI", &format!("PID eq {pid}"), "/NH"])
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
            .is_ok_and(|out| {
                let text = String::from_utf8_lossy(&out.stdout);
                text.contains(&pid.to_string())
            })
    }
    #[cfg(not(any(unix, target_os = "windows")))]
    {
        let _ = pid;
        false
    }
}

fn apply_mac_app_bundle(src_app: &Path, dst_app: &Path) -> Result<(), String> {
    if !src_app.is_dir() {
        return Err(format!("暂存应用包不存在: {}", src_app.display()));
    }
    let backup = dst_app.with_extension("app.unbezel-bak");
    if backup.exists() {
        let _ = fs::remove_dir_all(&backup);
    }

    let moved_old = if dst_app.exists() {
        fs::rename(dst_app, &backup).map_err(|e| {
            format!(
                "无法备份旧版应用（请确认 {} 目录具有写入权限）: {e}",
                dst_app.display()
            )
        })?;
        true
    } else {
        false
    };

    let move_new_res = move_dir_with_fallback(src_app, dst_app);
    if let Err(err) = move_new_res {
        if moved_old {
            let _ = fs::rename(&backup, dst_app);
        }
        return Err(format!("替换 Unbezel.app 失败（已自动回滚）: {err}"));
    }

    let _ = fs::remove_dir_all(&backup);

    #[cfg(target_os = "macos")]
    {
        let _ = Command::new("xattr")
            .args(["-dr", "com.apple.quarantine"])
            .arg(dst_app)
            .status();
        let _ = Command::new("open")
            .arg("-n")
            .arg(dst_app)
            .arg("--args")
            .arg("--cleanup-old")
            .spawn();
    }

    Ok(())
}

/// Atomically replaces `dst_bin` (and optional sibling `cli_dst`) by copying from `src_bin`
/// while preserving `src_bin` inside its Admin+SYSTEM-only staging directory so `LocalSystem`
/// can refresh `UnbezelInputService` without ever executing from a user-writable install dir.
#[cfg(any(target_os = "windows", test))]
fn replace_binary_preserve_source(
    src_bin: &Path,
    dst_bin: &Path,
    cli_src: Option<&Path>,
    cli_dst: Option<&Path>,
) -> Result<(), String> {
    if !src_bin.is_file() {
        return Err(format!("暂存主程序不存在: {}", src_bin.display()));
    }
    if fs::symlink_metadata(dst_bin).is_ok_and(|m| m.file_type().is_symlink()) {
        return Err(format!(
            "目标主程序路径为符号链接，已拒绝覆盖: {}",
            dst_bin.display()
        ));
    }

    let backup = old_backup_path(dst_bin);
    let _ = fs::remove_file(&backup);

    let mut moved_old = false;
    if dst_bin.exists() {
        rename_with_retry(dst_bin, &backup, Duration::from_secs(6))
            .map_err(|e| format!("无法备份旧版主程序 `{}`: {e}", dst_bin.display()))?;
        moved_old = true;
    }

    if let Err(err) = fs::copy(src_bin, dst_bin) {
        let _ = fs::remove_file(dst_bin);
        if moved_old {
            let _ = fs::rename(&backup, dst_bin);
        }
        return Err(format!("替换主程序失败（已自动回滚）: {err}"));
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(dst_bin, fs::Permissions::from_mode(0o755));
    }

    if let (Some(c_src), Some(c_dst)) = (cli_src, cli_dst)
        && c_src.is_file()
        && !fs::symlink_metadata(c_dst).is_ok_and(|m| m.file_type().is_symlink())
    {
        let c_bak = old_backup_path(c_dst);
        let _ = fs::remove_file(&c_bak);
        let moved_cli_old = c_dst.exists() && fs::rename(c_dst, &c_bak).is_ok();
        if fs::copy(c_src, c_dst).is_ok() {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = fs::set_permissions(c_dst, fs::Permissions::from_mode(0o755));
            }
            let _ = fs::remove_file(&c_bak);
        } else if moved_cli_old {
            let _ = fs::remove_file(c_dst);
            let _ = fs::rename(&c_bak, c_dst);
        }
    }

    let _ = fs::remove_file(&backup);
    Ok(())
}

#[cfg(target_os = "windows")]
fn apply_signed_service_standalone_binary(
    src_bin: &Path,
    dst_bin: &Path,
    cli_src: Option<&Path>,
    cli_dst: Option<&Path>,
    new_version: &str,
    session_id: u32,
) -> Result<(), String> {
    let _ = unbezel_platform::stop_windows_input_service(Duration::from_secs(6));

    if let Err(err) = replace_binary_preserve_source(src_bin, dst_bin, cli_src, cli_dst) {
        let _ = unbezel_platform::start_windows_input_service(Duration::from_secs(6));
        return Err(err);
    }

    let refresh_res = unbezel_platform::refresh_windows_service_from_verified_binary(
        src_bin,
        dst_bin,
        new_version,
    );
    unbezel_platform::relaunch_windows_in_user_session(dst_bin, Some(session_id));
    refresh_res.map_err(|e| format!("主程序已更新并重启，但刷新 UnbezelInputService 失败: {e}"))
}

fn apply_standalone_binary(
    src_bin: &Path,
    dst_bin: &Path,
    cli_src: Option<&Path>,
    cli_dst: Option<&Path>,
    refresh_windows_service: bool,
) -> Result<(), String> {
    if !src_bin.is_file() {
        return Err(format!("暂存主程序不存在: {}", src_bin.display()));
    }

    #[cfg(target_os = "windows")]
    let should_refresh_service =
        refresh_windows_service || unbezel_platform::windows_input_service_installed();
    #[cfg(not(target_os = "windows"))]
    let _ = refresh_windows_service;

    // Stop `UnbezelInputService` (and its Session-N LocalSystem agent) before renaming so Windows
    // releases file locks on `C:\Program Files\Unbezel\unbezel-app.exe`.
    #[cfg(target_os = "windows")]
    if should_refresh_service {
        let _ = unbezel_platform::stop_windows_input_service(Duration::from_secs(6));
    }

    let backup = old_backup_path(dst_bin);
    let _ = fs::remove_file(&backup);

    let mut moved_old = false;
    if dst_bin.exists() {
        rename_with_retry(dst_bin, &backup, Duration::from_secs(6))
            .map_err(|e| format!("无法备份旧版主程序 `{}`: {e}", dst_bin.display()))?;
        moved_old = true;
    }

    if let Err(err) = move_file_with_fallback(src_bin, dst_bin) {
        if moved_old {
            let _ = fs::rename(&backup, dst_bin);
        }
        return Err(format!("替换主程序失败（已自动回滚）: {err}"));
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(dst_bin, fs::Permissions::from_mode(0o755));
    }

    // Best-effort swap of sibling unbezel-cli binary if present in archive.
    if let (Some(c_src), Some(c_dst)) = (cli_src, cli_dst)
        && c_src.is_file()
    {
        let c_bak = old_backup_path(c_dst);
        let _ = fs::remove_file(&c_bak);
        let moved_cli_old = c_dst.exists() && fs::rename(c_dst, &c_bak).is_ok();
        if move_file_with_fallback(c_src, c_dst).is_ok() {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = fs::set_permissions(c_dst, fs::Permissions::from_mode(0o755));
            }
            let _ = fs::remove_file(&c_bak);
        } else if moved_cli_old {
            let _ = fs::rename(&c_bak, c_dst);
        }
    }

    // Best-effort removal of `.unbezel-old` right away (while elevated on Windows, since a
    // Medium-IL relaunched GUI cannot delete backup files inside `Program Files`).
    let _ = fs::remove_file(&backup);

    #[cfg(target_os = "windows")]
    {
        if should_refresh_service {
            let _ = Command::new(dst_bin)
                .arg("--ensure-windows-service")
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        }
        unbezel_platform::relaunch_windows_deelevated(dst_bin);
    }

    #[cfg(not(target_os = "windows"))]
    {
        let _ = Command::new(dst_bin)
            .arg("--cleanup-old")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn();
    }

    Ok(())
}

fn old_backup_path(path: &Path) -> PathBuf {
    let mut os = path.as_os_str().to_os_string();
    os.push(".unbezel-old");
    PathBuf::from(os)
}

fn rename_with_retry(src: &Path, dst: &Path, max_wait: Duration) -> io::Result<()> {
    let start = Instant::now();
    loop {
        match fs::rename(src, dst) {
            Ok(()) => return Ok(()),
            Err(err) if start.elapsed() < max_wait => {
                let _ = err;
                std::thread::sleep(Duration::from_millis(150));
            }
            Err(err) => return Err(err),
        }
    }
}

fn move_file_with_fallback(src: &Path, dst: &Path) -> io::Result<()> {
    if fs::rename(src, dst).is_ok() {
        return Ok(());
    }
    fs::copy(src, dst)?;
    let _ = fs::remove_file(src);
    Ok(())
}

fn move_dir_with_fallback(src: &Path, dst: &Path) -> io::Result<()> {
    if fs::rename(src, dst).is_ok() {
        return Ok(());
    }
    copy_dir_recursive(src, dst)?;
    let _ = fs::remove_dir_all(src);
    Ok(())
}

fn copy_dir_recursive(src: &Path, dst: &Path) -> io::Result<()> {
    fs::create_dir_all(dst)?;
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let file_type = entry.file_type()?;
        let from = entry.path();
        let to = dst.join(entry.file_name());
        if file_type.is_dir() {
            copy_dir_recursive(&from, &to)?;
        } else if file_type.is_symlink() {
            #[cfg(unix)]
            {
                let target = fs::read_link(&from)?;
                std::os::unix::fs::symlink(target, &to)?;
            }
            #[cfg(not(unix))]
            {
                fs::copy(&from, &to)?;
            }
        } else {
            fs::copy(&from, &to)?;
            #[cfg(unix)]
            if let Ok(meta) = fs::metadata(&from) {
                let _ = fs::set_permissions(&to, meta.permissions());
            }
        }
    }
    Ok(())
}

/// Computes lowercase hex SHA-256 of any local file (used by signed service verification & tests).
#[cfg(any(target_os = "windows", test))]
fn sha256_file(path: &Path) -> io::Result<String> {
    use std::io::Read as _;
    let mut file = fs::File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 8192];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hex_lower(&hasher.finalize()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::{Compression, write::GzEncoder};
    use ring::{
        rand::SystemRandom,
        signature::{Ed25519KeyPair, KeyPair},
    };
    use tokio::io::AsyncReadExt;
    use tokio::net::TcpListener;

    #[test]
    fn semver_comparison_handles_v_prefix_and_prerelease() {
        assert!(is_newer_version("0.1.0", "0.2.0"));
        assert!(is_newer_version("v0.1.0", "v0.1.1"));
        assert!(is_newer_version("0.1.0-beta.1", "0.1.0"));
        assert!(!is_newer_version("0.2.0", "0.2.0"));
        assert!(!is_newer_version("0.2.0", "0.1.9"));
        assert!(!is_newer_version("0.1.0", "not-a-version"));
    }

    #[test]
    fn manifest_url_policy_requires_https_in_production() {
        assert!(is_allowed_manifest_url(DEFAULT_MANIFEST_URL));
        assert!(is_allowed_manifest_url("https://releases.unbezel.dev/latest.json"));
        assert!(!is_allowed_manifest_url("http://example.com/latest.json"));
        assert!(!is_allowed_manifest_url("http://192.168.1.20:8080/latest.json"));
        assert!(!is_allowed_manifest_url("file:///etc/passwd"));
        assert!(!is_allowed_manifest_url("javascript:alert(1)"));
    }

    #[test]
    fn ed25519_signature_verification_accepts_valid_and_rejects_tampered() {
        let rng = SystemRandom::new();
        let pkcs8 = Ed25519KeyPair::generate_pkcs8(&rng).expect("keygen");
        let kp = Ed25519KeyPair::from_pkcs8(pkcs8.as_ref()).expect("parse keypair");
        let pubkey = kp.public_key().as_ref();

        let sha = "a".repeat(64);
        let msg = canonical_signature_message("0.2.0", "darwin-aarch64", &sha);
        let sig = kp.sign(msg.as_bytes());
        let sig_b64 = BASE64.encode(sig.as_ref());

        assert!(verify_ed25519_signature(pubkey, "0.2.0", "darwin-aarch64", &sha, &sig_b64).is_ok());
        // Different version or platform or hash must fail.
        assert!(verify_ed25519_signature(pubkey, "0.2.1", "darwin-aarch64", &sha, &sig_b64).is_err());
        assert!(verify_ed25519_signature(pubkey, "0.2.0", "windows-x86_64", &sha, &sig_b64).is_err());
        let bad_sha = "b".repeat(64);
        assert!(verify_ed25519_signature(pubkey, "0.2.0", "darwin-aarch64", &bad_sha, &sig_b64).is_err());
    }

    #[tokio::test]
    async fn local_http_check_and_download_verify_roundtrip() {
        let temp_root = std::env::temp_dir().join(format!(
            "unbezel-updater-test-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&temp_root);
        fs::create_dir_all(&temp_root).expect("create temp root");

        // Build a valid tar.gz containing a fake unbezel-app binary.
        let archive_path = temp_root.join("release.tar.gz");
        {
            let file = fs::File::create(&archive_path).expect("create tar.gz");
            let enc = GzEncoder::new(file, Compression::default());
            let mut tar_builder = tar::Builder::new(enc);
            let payload = b"#!/bin/sh\necho unbezel-test-binary\n";
            let mut header = tar::Header::new_gnu();
            header.set_size(payload.len() as u64);
            header.set_mode(0o755);
            header.set_cksum();
            let bin_name = if cfg!(target_os = "windows") {
                "unbezel-app.exe"
            } else {
                "unbezel-app"
            };
            tar_builder
                .append_data(&mut header, bin_name, &payload[..])
                .expect("append bin");
            tar_builder.finish().expect("finish tar");
        }

        let archive_bytes = fs::read(&archive_path).expect("read archive");
        let sha = sha256_file(&archive_path).expect("sha256");

        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("local addr");
        let archive_url = format!("http://{addr}/release.tar.gz");
        let manifest_url = format!("http://{addr}/latest.json");

        let mut platforms = HashMap::new();
        platforms.insert(
            current_platform_key().to_owned(),
            PlatformArtifact {
                url: archive_url,
                fallback_urls: Vec::new(),
                sha256: sha,
                signature: None,
                size: archive_bytes.len() as u64,
                archive: Some("tar.gz".to_owned()),
            },
        );
        let manifest_json = serde_json::to_vec(&UpdateManifest {
            version: "99.0.0".to_owned(),
            pub_date: Some("2026-12-19T12:00:00Z".to_owned()),
            notes: "Test release notes".to_owned(),
            channel: Some("stable".to_owned()),
            platforms,
        })
        .expect("serialize manifest");

        let server_task = tokio::spawn(async move {
            for _ in 0..4 {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let mut req_buf = [0u8; 1024];
                let n = stream.read(&mut req_buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&req_buf[..n]);
                let (content_type, body): (&str, &[u8]) = if req.starts_with("GET /latest.json") {
                    ("application/json", &manifest_json)
                } else {
                    ("application/gzip", &archive_bytes)
                };
                let header = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = stream.write_all(header.as_bytes()).await;
                let _ = stream.write_all(body).await;
            }
        });

        for expected in [("98.0.0", "stable"), ("99.0.0", "beta")] {
            let error = check_update(&manifest_url, Some(expected))
                .await
                .unwrap_err();
            assert!(error.contains("重新确认"));
        }
        let outcome = check_update(&manifest_url, Some(("99.0.0", "stable")))
            .await
            .expect("check update");
        let CheckOutcome::Available(release) = outcome else {
            panic!("expected Available outcome");
        };
        assert_eq!(release.version, "99.0.0");

        let mut last_received = 0u64;
        let updates_root = temp_root.join("updates");
        let staged = download_verify_and_stage_in(&updates_root, &release, |got, _total| {
            last_received = got;
        })
        .await
        .expect("download and stage");
        assert!(last_received > 0);
        assert!(staged.staged_primary.exists());
        // A test must never write to the data folder of the installed app.
        assert!(staged.staged_primary.starts_with(&updates_root));

        server_task.abort();
        let _ = fs::remove_dir_all(&temp_root);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_shell_applier_replaces_and_relaunches_without_amfi_kill() {
        use std::os::unix::fs::PermissionsExt;

        let temp_root = std::env::temp_dir().join(format!(
            "unbezel-macos-applier-test-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&temp_root);
        fs::create_dir_all(&temp_root).expect("create temp root");

        let marker = temp_root.join("relaunched.txt");
        let old_bin = temp_root.join("Unbezel");
        let new_bin = temp_root.join("staged-Unbezel");
        let log_file = temp_root.join("apply.log");

        fs::write(&old_bin, "#!/bin/sh\necho old\n").expect("write old");
        fs::write(
            &new_bin,
            format!("#!/bin/sh\necho \"restarted:$*\" > \"{}\"\n", marker.display()),
        )
        .expect("write new");
        fs::set_permissions(&old_bin, fs::Permissions::from_mode(0o755)).expect("chmod old");
        fs::set_permissions(&new_bin, fs::Permissions::from_mode(0o755)).expect("chmod new");

        // Spawn a short-lived dummy process whose exit the applier must wait for.
        let mut dummy = Command::new("/bin/sleep")
            .arg("0.2")
            .spawn()
            .expect("spawn dummy");
        let dummy_pid = dummy.id().to_string();

        let status = Command::new("/bin/sh")
            .arg("-c")
            .arg(MACOS_APPLIER_SCRIPT)
            .arg("unbezel-applier")
            .arg(&dummy_pid)
            .arg("binary")
            .arg(&new_bin)
            .arg(&old_bin)
            .arg("")
            .arg("")
            .arg(&log_file)
            .status()
            .expect("run macos applier");
        let _ = dummy.wait();
        assert!(status.success(), "applier failed: {:?}", fs::read_to_string(&log_file));

        // Wait briefly for the detached relaunched process to write the marker file.
        for _ in 0..30 {
            if marker.exists() {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        let content = fs::read_to_string(&marker).expect("marker written by relaunched new binary");
        assert!(content.contains("--cleanup-old"), "unexpected marker: {content}");

        let _ = fs::remove_dir_all(&temp_root);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_dmg_extraction_mounts_copies_app_and_detaches_cleanly() {
        let temp_root = std::env::temp_dir().join(format!(
            "unbezel-macos-dmg-test-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&temp_root);
        let stage = temp_root.join("stage");
        let app = stage.join("Unbezel.app/Contents/MacOS");
        fs::create_dir_all(&app).expect("create fake app");
        fs::write(app.join("Unbezel"), b"fake-macho").expect("write fake bin");

        let dmg_path = temp_root.join("test.dmg");
        let create = Command::new("hdiutil")
            .args(["create", "-volname", "UnbezelTest", "-srcfolder"])
            .arg(&stage)
            .args(["-ov", "-format", "UDZO"])
            .arg(&dmg_path)
            .output()
            .expect("run hdiutil create");
        assert!(
            create.status.success(),
            "hdiutil create failed: {}",
            String::from_utf8_lossy(&create.stderr)
        );

        let extract_dir = temp_root.join("out");
        fs::create_dir_all(&extract_dir).expect("create out");
        extract_dmg(&dmg_path, &extract_dir).expect("extract dmg");

        assert!(extract_dir.join("Unbezel.app/Contents/MacOS/Unbezel").is_file());
        assert!(!extract_dir.join(".dmg-mount").exists());

        let _ = fs::remove_dir_all(&temp_root);
    }

    #[test]
    fn windows_quote_arg_preserves_spaces_quotes_and_trailing_backslashes() {
        assert_eq!(windows_quote_arg("--apply-update"), "--apply-update");
        assert_eq!(windows_quote_arg(""), "\"\"");
        assert_eq!(
            windows_quote_arg(r"C:\Program Files\Unbezel\unbezel-app.exe"),
            r#""C:\Program Files\Unbezel\unbezel-app.exe""#
        );
        assert_eq!(
            windows_quote_arg(r"C:\Program Files\Unbezel\"),
            r#""C:\Program Files\Unbezel\\""#
        );
        assert_eq!(
            windows_quote_arg(r#"say "hello\" world"#),
            r#""say \"hello\\\" world""#
        );
    }

    #[test]
    fn ed25519_manifest_signature_matches_python_generator_and_rejects_tampering() {
        // Canonical deterministic RFC 8410 test vector produced by `scripts/generate-update-manifest.py`
        // for seed `00..=31`, version `0.3.0`, platform `darwin-aarch64`, sha256 `a*64`.
        const PUBKEY_B64: &str = "A6EHv/POEL4dcN0Y50vAmWfk1jCbpQ1fHdyGZBJVMbg=";
        const SIG_B64: &str = "rx3nDni1WZKg2qWxv6ZxzcVdZSHyaZbDku8Mo1vNkE91VnMrQa8ujJe34NF792sYA/I2gD1ctGsfBZmt9rEsDw==";

        let pubkey = BASE64.decode(PUBKEY_B64).expect("decode pubkey");
        assert_eq!(pubkey.len(), 32);
        let sha = "a".repeat(64);

        // Valid signature passes (case-insensitive version/sha normalization included).
        verify_ed25519_signature(&pubkey, "0.3.0", "darwin-aarch64", &sha, SIG_B64)
            .expect("canonical Ed25519 signature must verify");
        verify_ed25519_signature(
            &pubkey,
            "v0.3.0",
            "darwin-aarch64",
            &sha.to_ascii_uppercase(),
            SIG_B64,
        )
        .expect("normalized v-prefix and uppercase sha256 must verify");

        // Any tampering with version, platform key, digest, or signature must fail closed.
        assert!(verify_ed25519_signature(&pubkey, "0.3.1", "darwin-aarch64", &sha, SIG_B64).is_err());
        assert!(verify_ed25519_signature(&pubkey, "0.3.0", "windows-x86_64", &sha, SIG_B64).is_err());
        assert!(verify_ed25519_signature(&pubkey, "0.3.0", "darwin-aarch64", &"b".repeat(64), SIG_B64).is_err());
        assert!(verify_ed25519_signature(&pubkey, "0.3.0", "darwin-aarch64", &sha, "AAAA").is_err());
    }

    #[test]
    fn updater_extractors_reject_corrupt_archives_traversal_and_decompression_bombs() {
        use std::io::Write as _;

        let dir = tempfile::tempdir().expect("tempdir");
        let dest = dir.path().join("out");
        fs::create_dir_all(&dest).unwrap();

        // 1. Corrupt / truncated bytes must never panic.
        for bad in [&[][..], &[0x1f, 0x8b], b"not-an-archive", &[0x50, 0x4b, 0x03, 0x04, 0xff]] {
            let p = dir.path().join("corrupt.bin");
            fs::write(&p, bad).unwrap();
            assert!(extract_tar_gz(&p, &dest).is_err());
            assert!(extract_zip(&p, &dest).is_err());
        }

        // 2. Zip bomb exceeding byte ceiling must be rejected and cleaned up.
        let zip_path = dir.path().join("bomb.zip");
        {
            let file = fs::File::create(&zip_path).unwrap();
            let mut zw = zip::ZipWriter::new(file);
            let opts = zip::write::SimpleFileOptions::default()
                .compression_method(zip::CompressionMethod::Deflated);
            zw.start_file("payload.bin", opts).unwrap();
            zw.write_all(&vec![b'Z'; 65_536]).unwrap();
            zw.finish().unwrap();
        }
        assert!(
            extract_zip_with_limit(&zip_path, &dest, 4096, 64).is_err(),
            "zip exceeding extraction ceiling must fail closed"
        );
        assert!(!dest.join("payload.bin").exists());

        // 3. Zip path traversal must be rejected without escaping dest.
        let evil_zip = dir.path().join("traversal.zip");
        {
            let file = fs::File::create(&evil_zip).unwrap();
            let mut zw = zip::ZipWriter::new(file);
            let opts = zip::write::SimpleFileOptions::default();
            zw.start_file("../escaped.txt", opts).unwrap();
            zw.write_all(b"evil").unwrap();
            zw.finish().unwrap();
        }
        assert!(extract_zip(&evil_zip, &dest).is_err());
        assert!(!dir.path().join("escaped.txt").exists());
    }

    #[test]
    fn pubkey_resolution_enforces_compiled_precedence_and_compiled_only_fail_closed() {
        let compiled_b64 = BASE64.encode([0x11u8; 32]);
        let env_b64 = BASE64.encode([0x22u8; 32]);

        // 1. Compile-time key ALWAYS overrides environment variable.
        let resolved = resolve_pubkey_bytes(Some(&compiled_b64), Some(&env_b64), false)
            .expect("resolve compiled over env")
            .expect("key present");
        assert_eq!(resolved, vec![0x11u8; 32]);

        // 2. Compiled-only mode (used by LocalSystem silent update) ignores env vars and fails closed.
        assert_eq!(
            resolve_pubkey_bytes(None, Some(&env_b64), true).expect("compiled-only without key"),
            None
        );
        let compiled_only_key = resolve_pubkey_bytes(Some(&compiled_b64), Some(&env_b64), true)
            .expect("compiled-only with compiled key")
            .expect("compiled key present");
        assert_eq!(compiled_only_key, vec![0x11u8; 32]);

        // 3. Dev builds without a compiled key still allow env override for non-privileged checks.
        let dev_key = resolve_pubkey_bytes(None, Some(&env_b64), false)
            .expect("dev env key")
            .expect("env key present");
        assert_eq!(dev_key, vec![0x22u8; 32]);

        // 4. Malformed / wrong-length keys fail closed, and compiled_update_pubkey_bytes never panics.
        assert!(resolve_pubkey_bytes(Some("not-base64!!!"), None, true).is_err());
        assert!(resolve_pubkey_bytes(Some(&BASE64.encode([0x33u8; 16])), None, true).is_err());
        assert!(compiled_update_pubkey_bytes().is_ok());
    }

    #[test]
    fn signed_service_update_verifier_enforces_ed25519_semver_monotonicity_and_platform() {
        let rng = SystemRandom::new();
        let pkcs8 = Ed25519KeyPair::generate_pkcs8(&rng).expect("keygen");
        let kp = Ed25519KeyPair::from_pkcs8(pkcs8.as_ref()).expect("parse keypair");
        let pubkey = kp.public_key().as_ref();

        let dir = tempfile::tempdir().expect("tempdir");
        let payload = dir.path().join("payload.zip");
        fs::write(&payload, b"authentic-signed-release-archive").expect("write payload");
        let sha = sha256_file(&payload).expect("sha256");

        let sign_for = |ver: &str, plat: &str, digest: &str| {
            let msg = canonical_signature_message(ver, plat, digest);
            BASE64.encode(kp.sign(msg.as_bytes()).as_ref())
        };

        // 1. Valid strict upgrade succeeds.
        let sig_upgrade = sign_for("0.3.1", "windows-x86_64", &sha);
        let verified_sha = verify_signed_service_update_artifact(
            pubkey,
            "0.3.0",
            "windows-x86_64",
            &payload,
            "0.3.1",
            "windows-x86_64",
            &sig_upgrade,
        )
        .expect("valid signed upgrade must verify");
        assert_eq!(verified_sha, sha);

        // 2. Downgrade and same-version replay must be rejected even with a valid signature.
        let sig_same = sign_for("0.3.0", "windows-x86_64", &sha);
        assert!(
            verify_signed_service_update_artifact(
                pubkey,
                "0.3.0",
                "windows-x86_64",
                &payload,
                "0.3.0",
                "windows-x86_64",
                &sig_same,
            )
            .is_err()
        );
        let sig_downgrade = sign_for("0.2.99", "windows-x86_64", &sha);
        assert!(
            verify_signed_service_update_artifact(
                pubkey,
                "0.3.0",
                "windows-x86_64",
                &payload,
                "0.2.99",
                "windows-x86_64",
                &sig_downgrade,
            )
            .is_err()
        );

        // 3. Cross-platform artifact must be rejected even if signed for another platform.
        let sig_mac = sign_for("0.3.1", "darwin-aarch64", &sha);
        assert!(
            verify_signed_service_update_artifact(
                pubkey,
                "0.3.0",
                "windows-x86_64",
                &payload,
                "0.3.1",
                "darwin-aarch64",
                &sig_mac,
            )
            .is_err()
        );

        // 4. Post-sign payload tampering must be rejected.
        fs::write(&payload, b"tampered-release-archive").expect("tamper payload");
        assert!(
            verify_signed_service_update_artifact(
                pubkey,
                "0.3.0",
                "windows-x86_64",
                &payload,
                "0.3.1",
                "windows-x86_64",
                &sig_upgrade,
            )
            .is_err()
        );

        // 5. build_signed_service_update_request accepts valid staged Windows .zip and rejects unsigned/.exe/non-Windows.
        let staged_ok = StagedPayload {
            target: InstallTarget::StandaloneBinary {
                exe_path: dir.path().join("unbezel-app.exe"),
                cli_path: None,
            },
            staged_primary: dir.path().join("extracted.exe"),
            staged_cli: None,
            version: "0.3.1".to_owned(),
            platform_key: "windows-x86_64".to_owned(),
            archive_path: Some(payload.clone()),
            archive_ext: Some("zip".to_owned()),
            signature_b64: Some(sig_upgrade),
        };
        assert!(build_signed_service_update_request(&staged_ok).is_some());

        let mut staged_exe = staged_ok.clone();
        staged_exe.archive_ext = Some("exe".to_owned());
        assert!(build_signed_service_update_request(&staged_exe).is_none());

        let mut staged_unsigned = staged_ok.clone();
        staged_unsigned.signature_b64 = None;
        assert!(build_signed_service_update_request(&staged_unsigned).is_none());

        let mut staged_mac = staged_ok;
        staged_mac.platform_key = "darwin-aarch64".to_owned();
        assert!(build_signed_service_update_request(&staged_mac).is_none());
    }

    #[test]
    fn replace_binary_preserve_source_swaps_atomically_and_rejects_symlink_targets() {
        let dir = tempfile::tempdir().expect("tempdir");
        let src_app = dir.path().join("staged-app");
        let src_cli = dir.path().join("staged-cli");
        let dst_app = dir.path().join("unbezel-app");
        let dst_cli = dir.path().join("unbezel-cli");

        fs::write(&src_app, b"new-app-bytes").expect("write src app");
        fs::write(&src_cli, b"new-cli-bytes").expect("write src cli");
        fs::write(&dst_app, b"old-app-bytes").expect("write dst app");
        fs::write(&dst_cli, b"old-cli-bytes").expect("write dst cli");

        replace_binary_preserve_source(&src_app, &dst_app, Some(&src_cli), Some(&dst_cli))
            .expect("swap must succeed");
        assert_eq!(fs::read(&dst_app).unwrap(), b"new-app-bytes");
        assert_eq!(fs::read(&dst_cli).unwrap(), b"new-cli-bytes");
        // Source binary must remain intact in protected staging for service refresh.
        assert_eq!(fs::read(&src_app).unwrap(), b"new-app-bytes");
        assert!(!old_backup_path(&dst_app).exists());

        #[cfg(unix)]
        {
            let victim = dir.path().join("victim");
            fs::write(&victim, b"do-not-overwrite").expect("write victim");
            let link_dst = dir.path().join("symlink-app");
            std::os::unix::fs::symlink(&victim, &link_dst).expect("create symlink");
            assert!(replace_binary_preserve_source(&src_app, &link_dst, None, None).is_err());
            assert_eq!(fs::read(&victim).unwrap(), b"do-not-overwrite");
        }
    }
}
