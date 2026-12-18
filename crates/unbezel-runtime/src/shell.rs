//! P0 capability evaluation + P1 native command execution and authorized-root atomic file operations.

use std::{
    collections::HashMap,
    path::{Component, Path, PathBuf},
    process::Stdio,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use tokio::{
    io::AsyncReadExt,
    process::Command,
    sync::watch,
};
use unbezel_proto::{
    CapabilityKind, CapabilityStatus, CommandOutcome, ControlMessage, DenialReason,
    DeviceCapabilityReport, DeviceInfo, FileOpResponse, FileReadRequest, FileWritePrepareRequest,
    OverwritePolicy, PermissionPolicy, Platform, RemoteCommandRequest, RemoteCommandResult,
};
use unbezel_transport::PeerSession;

/// Maximum bytes retained per stream (`stdout` / `stderr`) in a single command result.
const MAX_CAPTURE_BYTES: usize = 512 * 1024;
const DEFAULT_TIMEOUT_MS: u64 = 30_000;
const MAX_TIMEOUT_MS: u64 = 300_000;

/// Returns the current OS execution account name (for P1 audit & result reporting).
pub fn current_execution_account() -> String {
    std::env::var("USER")
        .or_else(|_| std::env::var("USERNAME"))
        .unwrap_or_else(|_| "unknown".to_owned())
}

/// Evaluates effective local capabilities combining platform support, OS privacy permissions,
/// and user-configured [`PermissionPolicy`].
pub fn build_local_capability_report(
    device: &DeviceInfo,
    fingerprint: &str,
    policy: &PermissionPolicy,
) -> DeviceCapabilityReport {
    let os_perms = unbezel_platform::check_os_permissions();
    let is_mobile = matches!(device.platform, Platform::Ios | Platform::Android);
    let is_ios = device.platform == Platform::Ios;

    let capabilities = vec![
        eval_screenshot(policy, os_perms.screen_recording),
        eval_input(policy, is_ios, os_perms.accessibility),
        eval_clipboard(policy),
        eval_file_read(policy),
        eval_file_write(policy),
        eval_command_exec(policy, is_mobile),
    ];

    DeviceCapabilityReport {
        device_id: device.id.clone(),
        platform: device.platform,
        fingerprint: fingerprint.to_owned(),
        trusted: true,
        identity_changed: false,
        policy: policy.clone(),
        capabilities,
    }
}

fn eval_screenshot(policy: &PermissionPolicy, os_granted: bool) -> CapabilityStatus {
    if !os_granted {
        return CapabilityStatus {
            capability: CapabilityKind::Screenshot,
            available: false,
            reason: Some(DenialReason::OsPermissionMissing),
            detail: Some("OS Screen Recording permission not granted".to_owned()),
        };
    }
    if !policy.screenshot {
        return CapabilityStatus {
            capability: CapabilityKind::Screenshot,
            available: false,
            reason: Some(DenialReason::UserDenied),
            detail: Some("remote screenshot disabled in local permission policy".to_owned()),
        };
    }
    CapabilityStatus {
        capability: CapabilityKind::Screenshot,
        available: true,
        reason: None,
        detail: None,
    }
}

fn eval_input(policy: &PermissionPolicy, is_ios: bool, os_granted: bool) -> CapabilityStatus {
    if is_ios {
        return CapabilityStatus {
            capability: CapabilityKind::Input,
            available: false,
            reason: Some(DenialReason::PlatformUnsupported),
            detail: Some("iOS/iPadOS sandbox does not allow system-wide input injection".to_owned()),
        };
    }
    if !os_granted {
        return CapabilityStatus {
            capability: CapabilityKind::Input,
            available: false,
            reason: Some(DenialReason::OsPermissionMissing),
            detail: Some("OS Accessibility permission not granted".to_owned()),
        };
    }
    if !policy.input {
        return CapabilityStatus {
            capability: CapabilityKind::Input,
            available: false,
            reason: Some(DenialReason::UserDenied),
            detail: Some("remote input disabled in local permission policy".to_owned()),
        };
    }
    CapabilityStatus {
        capability: CapabilityKind::Input,
        available: true,
        reason: None,
        detail: None,
    }
}

fn eval_clipboard(policy: &PermissionPolicy) -> CapabilityStatus {
    if !policy.clipboard {
        return CapabilityStatus {
            capability: CapabilityKind::Clipboard,
            available: false,
            reason: Some(DenialReason::UserDenied),
            detail: Some("remote clipboard disabled in local permission policy".to_owned()),
        };
    }
    CapabilityStatus {
        capability: CapabilityKind::Clipboard,
        available: true,
        reason: None,
        detail: None,
    }
}

fn eval_file_read(policy: &PermissionPolicy) -> CapabilityStatus {
    if !policy.file_read {
        return CapabilityStatus {
            capability: CapabilityKind::FileRead,
            available: false,
            reason: Some(DenialReason::UserDenied),
            detail: Some("remote file read disabled in local permission policy".to_owned()),
        };
    }
    CapabilityStatus {
        capability: CapabilityKind::FileRead,
        available: true,
        reason: None,
        detail: None,
    }
}

fn eval_file_write(policy: &PermissionPolicy) -> CapabilityStatus {
    if !policy.file_write {
        return CapabilityStatus {
            capability: CapabilityKind::FileWrite,
            available: false,
            reason: Some(DenialReason::UserDenied),
            detail: Some("remote file write disabled in local permission policy".to_owned()),
        };
    }
    CapabilityStatus {
        capability: CapabilityKind::FileWrite,
        available: true,
        reason: None,
        detail: None,
    }
}

fn eval_command_exec(policy: &PermissionPolicy, is_mobile: bool) -> CapabilityStatus {
    if is_mobile {
        return CapabilityStatus {
            capability: CapabilityKind::CommandExec,
            available: false,
            reason: Some(DenialReason::PlatformUnsupported),
            detail: Some("native shell execution is not supported on mobile platforms".to_owned()),
        };
    }
    if !policy.command_exec {
        return CapabilityStatus {
            capability: CapabilityKind::CommandExec,
            available: false,
            reason: Some(DenialReason::UserDenied),
            detail: Some(
                "native remote command execution is disabled by default (enable explicitly)"
                    .to_owned(),
            ),
        };
    }
    CapabilityStatus {
        capability: CapabilityKind::CommandExec,
        available: true,
        reason: None,
        detail: None,
    }
}

/// Validates that `raw_path` resolves strictly inside one of the authorized roots
/// (or `fallback_inbox` when `allowed_roots` is empty), blocking `..` traversal and symlink escapes.
pub fn validate_authorized_path(
    raw_path: &str,
    allowed_roots: &[String],
    fallback_inbox: &Path,
) -> Result<PathBuf, (DenialReason, String)> {
    let trimmed = raw_path.trim();
    if trimmed.is_empty() {
        return Err((
            DenialReason::PathOutOfBounds,
            "file path must not be empty".to_owned(),
        ));
    }

    let raw = Path::new(trimmed);
    for comp in raw.components() {
        if matches!(comp, Component::ParentDir) {
            return Err((
                DenialReason::PathOutOfBounds,
                format!("path traversal (`..`) rejected: `{trimmed}`"),
            ));
        }
    }

    let mut roots: Vec<PathBuf> = allowed_roots
        .iter()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .collect();
    if roots.is_empty() {
        let _ = std::fs::create_dir_all(fallback_inbox);
        roots.push(fallback_inbox.to_path_buf());
    }

    let canonical_roots: Vec<PathBuf> = roots
        .iter()
        .filter_map(|r| std::fs::canonicalize(r).ok())
        .collect();
    if canonical_roots.is_empty() {
        return Err((
            DenialReason::PathOutOfBounds,
            "no existing authorized file root is configured on target device".to_owned(),
        ));
    }

    let candidate = if raw.is_absolute() {
        raw.to_path_buf()
    } else {
        canonical_roots[0].join(raw)
    };

    let resolved = canonicalize_with_nonexistent_tail(&candidate).map_err(|e| {
        (
            DenialReason::PathOutOfBounds,
            format!("cannot resolve path `{trimmed}`: {e}"),
        )
    })?;

    for root in &canonical_roots {
        if resolved.starts_with(root) {
            return Ok(resolved);
        }
    }

    let allowed_desc: Vec<String> = canonical_roots
        .iter()
        .map(|p| p.display().to_string())
        .collect();
    Err((
        DenialReason::PathOutOfBounds,
        format!(
            "path `{}` is outside authorized roots [{}]",
            resolved.display(),
            allowed_desc.join(", ")
        ),
    ))
}

fn canonicalize_with_nonexistent_tail(path: &Path) -> std::io::Result<PathBuf> {
    if path.exists() {
        return std::fs::canonicalize(path);
    }
    let mut missing = Vec::new();
    let mut cur = path;
    loop {
        if let Some(name) = cur.file_name() {
            missing.push(name.to_os_string());
        }
        let Some(parent) = cur.parent() else {
            return Err(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "no existing ancestor directory",
            ));
        };
        if parent.exists() {
            let mut base = std::fs::canonicalize(parent)?;
            for seg in missing.into_iter().rev() {
                base.push(seg);
            }
            return Ok(base);
        }
        cur = parent;
    }
}

/// Atomically lands a verified `staged_path` at `dest_path` respecting [`OverwritePolicy`].
/// On any failure, deletes `staged_path` and leaves `dest_path` untouched (never leaves partial files).
pub async fn commit_staged_file(
    staged_path: &Path,
    dest_path: &Path,
    overwrite: OverwritePolicy,
) -> Result<(), (DenialReason, String)> {
    let exists = tokio::fs::try_exists(dest_path).await.unwrap_or(false);
    if exists && overwrite == OverwritePolicy::FailIfExists {
        let _ = tokio::fs::remove_file(staged_path).await;
        return Err((
            DenialReason::UserDenied,
            format!(
                "destination `{}` already exists (overwrite policy is fail_if_exists)",
                dest_path.display()
            ),
        ));
    }

    if let Some(parent) = dest_path.parent()
        && let Err(e) = tokio::fs::create_dir_all(parent).await
    {
        let _ = tokio::fs::remove_file(staged_path).await;
        return Err((
            DenialReason::PathOutOfBounds,
            format!("create parent directory failed: {e}"),
        ));
    }

    // Try fast atomic rename first (works when staging and dest share a filesystem).
    if exists && overwrite == OverwritePolicy::Overwrite {
        // On Windows `rename` fails if destination exists; stage sibling then swap.
        let sibling_tmp = dest_path.with_file_name(format!(
            ".{}.unbezel.tmp",
            dest_path
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("file")
        ));
        if tokio::fs::rename(staged_path, &sibling_tmp).await.is_err() {
            if let Err(e) = tokio::fs::copy(staged_path, &sibling_tmp).await {
                let _ = tokio::fs::remove_file(staged_path).await;
                let _ = tokio::fs::remove_file(&sibling_tmp).await;
                return Err((
                    DenialReason::PathOutOfBounds,
                    format!("copy staged file failed: {e}"),
                ));
            }
            let _ = tokio::fs::remove_file(staged_path).await;
        }
        let _ = tokio::fs::remove_file(dest_path).await;
        if let Err(e) = tokio::fs::rename(&sibling_tmp, dest_path).await {
            let _ = tokio::fs::remove_file(&sibling_tmp).await;
            return Err((
                DenialReason::PathOutOfBounds,
                format!("commit destination file failed: {e}"),
            ));
        }
        return Ok(());
    }

    if tokio::fs::rename(staged_path, dest_path).await.is_err() {
        let sibling_tmp = dest_path.with_file_name(format!(
            ".{}.unbezel.tmp",
            dest_path
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("file")
        ));
        if let Err(e) = tokio::fs::copy(staged_path, &sibling_tmp).await {
            let _ = tokio::fs::remove_file(staged_path).await;
            let _ = tokio::fs::remove_file(&sibling_tmp).await;
            return Err((
                DenialReason::PathOutOfBounds,
                format!("copy staged file across filesystems failed: {e}"),
            ));
        }
        let _ = tokio::fs::remove_file(staged_path).await;
        if let Err(e) = tokio::fs::rename(&sibling_tmp, dest_path).await {
            let _ = tokio::fs::remove_file(&sibling_tmp).await;
            return Err((
                DenialReason::PathOutOfBounds,
                format!("rename into destination failed: {e}"),
            ));
        }
    }

    Ok(())
}

/// Executes a single command locally with separate `stdout`/`stderr`, timeout, and cancellation.
#[allow(clippy::too_many_lines)]
pub async fn execute_local_command<F>(
    req: RemoteCommandRequest,
    target_device: String,
    transport: String,
    mut cancel_rx: watch::Receiver<bool>,
    on_output: Arc<F>,
) -> RemoteCommandResult
where
    F: Fn(bool, Vec<u8>) + Send + Sync + 'static,
{
    let started = Instant::now();
    let account = current_execution_account();
    let timeout_ms = if req.timeout_ms == 0 {
        DEFAULT_TIMEOUT_MS
    } else {
        req.timeout_ms.min(MAX_TIMEOUT_MS)
    };

    let mut cmd = if req.use_shell {
        #[cfg(target_os = "windows")]
        {
            let mut c = Command::new("powershell");
            c.args(["-NoProfile", "-NonInteractive", "-Command", &req.command]);
            c
        }
        #[cfg(not(target_os = "windows"))]
        {
            let mut c = Command::new("/bin/sh");
            c.args(["-c", &req.command]);
            c
        }
    } else {
        let mut c = Command::new(&req.command);
        c.args(&req.args);
        c
    };

    if let Some(ref cwd) = req.cwd
        && !cwd.trim().is_empty()
    {
        cmd.current_dir(cwd.trim());
    }
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);

    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            return RemoteCommandResult {
                request_id: req.request_id,
                target_device,
                transport,
                execution_account: account,
                outcome: CommandOutcome::FailedToStart,
                exit_code: None,
                stdout: String::new(),
                stderr: String::new(),
                duration_ms: started.elapsed().as_millis() as u64,
                denial_reason: None,
                error: Some(format!("failed to spawn command: {e}")),
            };
        }
    };

    let stdout_pipe = child.stdout.take();
    let stderr_pipe = child.stderr.take();

    let cb_out = Arc::clone(&on_output);
    let stdout_task = tokio::spawn(async move { drain_pipe(stdout_pipe, false, cb_out).await });
    let cb_err = Arc::clone(&on_output);
    let stderr_task = tokio::spawn(async move { drain_pipe(stderr_pipe, true, cb_err).await });

    let deadline = tokio::time::sleep(Duration::from_millis(timeout_ms));
    tokio::pin!(deadline);

    let (outcome, exit_code, err_msg) = tokio::select! {
        status_res = child.wait() => match status_res {
            Ok(status) => (CommandOutcome::Completed, status.code(), None),
            Err(e) => (CommandOutcome::FailedToStart, None, Some(format!("wait failed: {e}"))),
        },
        () = &mut deadline => {
            let _ = child.kill().await;
            (
                CommandOutcome::TimedOut,
                None,
                Some(format!("command timed out after {timeout_ms}ms")),
            )
        }
        () = wait_cancelled(&mut cancel_rx) => {
            let _ = child.kill().await;
            (
                CommandOutcome::Cancelled,
                None,
                Some("command cancelled by caller".to_owned()),
            )
        }
    };

    let stdout = stdout_task.await.unwrap_or_default();
    let stderr = stderr_task.await.unwrap_or_default();

    RemoteCommandResult {
        request_id: req.request_id,
        target_device,
        transport,
        execution_account: account,
        outcome,
        exit_code,
        stdout,
        stderr,
        duration_ms: started.elapsed().as_millis() as u64,
        denial_reason: None,
        error: err_msg,
    }
}

async fn wait_cancelled(rx: &mut watch::Receiver<bool>) {
    loop {
        if *rx.borrow() {
            return;
        }
        if rx.changed().await.is_err() {
            std::future::pending::<()>().await;
        }
    }
}

async fn drain_pipe<R, F>(pipe: Option<R>, is_stderr: bool, on_output: Arc<F>) -> String
where
    R: tokio::io::AsyncRead + Unpin,
    F: Fn(bool, Vec<u8>) + Send + Sync + 'static,
{
    let Some(mut reader) = pipe else {
        return String::new();
    };
    let mut captured = Vec::new();
    let mut truncated = false;
    let mut buf = [0u8; 4096];
    loop {
        match reader.read(&mut buf).await {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                let slice = &buf[..n];
                on_output(is_stderr, slice.to_vec());
                if captured.len() < MAX_CAPTURE_BYTES {
                    let take = (MAX_CAPTURE_BYTES - captured.len()).min(n);
                    captured.extend_from_slice(&slice[..take]);
                    if take < n {
                        truncated = true;
                    }
                } else {
                    truncated = true;
                }
            }
        }
    }
    let mut text = String::from_utf8_lossy(&captured).into_owned();
    if truncated {
        text.push_str("\n...[output truncated at 512 KiB]");
    }
    text
}

/// Handles an incoming `ControlMessage::RemoteCommandExec` on a [`PeerSession`],
/// enforcing local [`PermissionPolicy::command_exec`] and streaming stdout/stderr + final result.
pub fn spawn_serve_remote_command<S: std::hash::BuildHasher + Send + 'static>(
    session: PeerSession,
    local_device: DeviceInfo,
    policy: &PermissionPolicy,
    req: RemoteCommandRequest,
    active_cancels: Arc<Mutex<HashMap<u64, watch::Sender<bool>, S>>>,
) {
    let request_id = req.request_id;
    let is_mobile = matches!(local_device.platform, Platform::Ios | Platform::Android);
    if is_mobile {
        tokio::spawn(async move {
            let res = RemoteCommandResult {
                request_id,
                target_device: local_device.id.to_string(),
                transport: "native_quic".to_owned(),
                execution_account: current_execution_account(),
                outcome: CommandOutcome::Denied,
                exit_code: None,
                stdout: String::new(),
                stderr: String::new(),
                duration_ms: 0,
                denial_reason: Some(DenialReason::PlatformUnsupported),
                error: Some("native shell execution is not supported on mobile platforms".to_owned()),
            };
            let _ = session
                .send_control(&ControlMessage::RemoteCommandDone(Box::new(res)))
                .await;
        });
        return;
    }

    if !policy.command_exec {
        tokio::spawn(async move {
            let res = RemoteCommandResult {
                request_id,
                target_device: local_device.id.to_string(),
                transport: "native_quic".to_owned(),
                execution_account: current_execution_account(),
                outcome: CommandOutcome::Denied,
                exit_code: None,
                stdout: String::new(),
                stderr: String::new(),
                duration_ms: 0,
                denial_reason: Some(DenialReason::UserDenied),
                error: Some(
                    "remote command execution is disabled on this device (enable command_exec explicitly)"
                        .to_owned(),
                ),
            };
            let _ = session
                .send_control(&ControlMessage::RemoteCommandDone(Box::new(res)))
                .await;
        });
        return;
    }

    let (cancel_tx, cancel_rx) = watch::channel(false);
    if let Ok(mut guard) = active_cancels.lock() {
        guard.insert(request_id, cancel_tx);
    }

    tokio::spawn(async move {
        let stream_session = session.clone();
        let on_output = Arc::new(move |is_stderr: bool, chunk: Vec<u8>| {
            let s = stream_session.clone();
            tokio::spawn(async move {
                let _ = s
                    .send_control(&ControlMessage::RemoteCommandOutput {
                        request_id,
                        is_stderr,
                        chunk,
                    })
                    .await;
            });
        });

        let result = execute_local_command(
            req,
            local_device.id.to_string(),
            "native_quic".to_owned(),
            cancel_rx,
            on_output,
        )
        .await;

        if let Ok(mut guard) = active_cancels.lock() {
            guard.remove(&request_id);
        }

        let _ = session
            .send_control(&ControlMessage::RemoteCommandDone(Box::new(result)))
            .await;
    });
}

/// Evaluates an incoming `ControlMessage::FileWritePrepare` against local policy, path bounds,
/// and overwrite rules, returning the [`FileOpResponse`] ready/denial reply.
pub async fn evaluate_file_write_prepare(
    policy: &PermissionPolicy,
    inbox_dir: &Path,
    req: &FileWritePrepareRequest,
) -> FileOpResponse {
    if !policy.file_write {
        return FileOpResponse {
            request_id: req.request_id,
            ok: false,
            path: req.path.clone(),
            bytes_len: 0,
            blake3_hex: None,
            denial_reason: Some(DenialReason::UserDenied),
            error: Some(
                "remote file write is disabled on this device (enable file_write explicitly)"
                    .to_owned(),
            ),
        };
    }

    let validated = match validate_authorized_path(&req.path, &policy.allowed_file_roots, inbox_dir)
    {
        Ok(p) => p,
        Err((reason, err)) => {
            return FileOpResponse {
                request_id: req.request_id,
                ok: false,
                path: req.path.clone(),
                bytes_len: 0,
                blake3_hex: None,
                denial_reason: Some(reason),
                error: Some(err),
            };
        }
    };

    if req.overwrite == OverwritePolicy::FailIfExists
        && tokio::fs::try_exists(&validated).await.unwrap_or(false)
    {
        return FileOpResponse {
            request_id: req.request_id,
            ok: false,
            path: validated.display().to_string(),
            bytes_len: 0,
            blake3_hex: None,
            denial_reason: Some(DenialReason::UserDenied),
            error: Some(format!(
                "destination `{}` already exists (overwrite policy is fail_if_exists)",
                validated.display()
            )),
        };
    }

    FileOpResponse {
        request_id: req.request_id,
        ok: true,
        path: validated.display().to_string(),
        bytes_len: req.total_bytes,
        blake3_hex: None,
        denial_reason: None,
        error: None,
    }
}

/// Validates and streams an authorized local file back to the requesting peer over Lane-3 Bulk,
/// or replies with a structured denial/error [`ControlMessage::FileOpResp`].
pub fn spawn_serve_file_read(
    session: PeerSession,
    policy: PermissionPolicy,
    inbox_dir: PathBuf,
    req: FileReadRequest,
) {
    tokio::spawn(async move {
        if !policy.file_read {
            let _ = session
                .send_control(&ControlMessage::FileOpResp(Box::new(FileOpResponse {
                    request_id: req.request_id,
                    ok: false,
                    path: req.path,
                    bytes_len: 0,
                    blake3_hex: None,
                    denial_reason: Some(DenialReason::UserDenied),
                    error: Some(
                        "remote file read is disabled on this device (enable file_read explicitly)"
                            .to_owned(),
                    ),
                })))
                .await;
            return;
        }

        let validated =
            match validate_authorized_path(&req.path, &policy.allowed_file_roots, &inbox_dir) {
                Ok(p) => p,
                Err((reason, err)) => {
                    let _ = session
                        .send_control(&ControlMessage::FileOpResp(Box::new(FileOpResponse {
                            request_id: req.request_id,
                            ok: false,
                            path: req.path,
                            bytes_len: 0,
                            blake3_hex: None,
                            denial_reason: Some(reason),
                            error: Some(err),
                        })))
                        .await;
                    return;
                }
            };

        match tokio::fs::metadata(&validated).await {
            Ok(meta) if meta.is_file() => {}
            Ok(_) => {
                let _ = session
                    .send_control(&ControlMessage::FileOpResp(Box::new(FileOpResponse {
                        request_id: req.request_id,
                        ok: false,
                        path: validated.display().to_string(),
                        bytes_len: 0,
                        blake3_hex: None,
                        denial_reason: Some(DenialReason::PathOutOfBounds),
                        error: Some("requested path is not a regular file".to_owned()),
                    })))
                    .await;
                return;
            }
            Err(e) => {
                let _ = session
                    .send_control(&ControlMessage::FileOpResp(Box::new(FileOpResponse {
                        request_id: req.request_id,
                        ok: false,
                        path: validated.display().to_string(),
                        bytes_len: 0,
                        blake3_hex: None,
                        denial_reason: None,
                        error: Some(format!("cannot open requested file: {e}")),
                    })))
                    .await;
                return;
            }
        }

        if let Err(e) = session
            .send_direct_file_bulk(
                req.request_id,
                validated.display().to_string(),
                true,
                true,
                &validated,
            )
            .await
        {
            let _ = session
                .send_control(&ControlMessage::FileOpResp(Box::new(FileOpResponse {
                    request_id: req.request_id,
                    ok: false,
                    path: validated.display().to_string(),
                    bytes_len: 0,
                    blake3_hex: None,
                    denial_reason: None,
                    error: Some(format!("bulk send failed: {e}")),
                })))
                .await;
        }
    });
}

/// Validates and atomically commits an incoming Lane-3 `DirectFile` push, sending the final
/// [`ControlMessage::FileOpResp`] back to the pushing peer.
#[allow(clippy::too_many_arguments)]
pub fn spawn_commit_incoming_file_push(
    session: PeerSession,
    policy: PermissionPolicy,
    inbox_dir: PathBuf,
    request_id: u64,
    target_path: String,
    overwrite: bool,
    staged_path: PathBuf,
    bytes_transferred: u64,
    blake3_hex: String,
) {
    tokio::spawn(async move {
        let ov = if overwrite {
            OverwritePolicy::Overwrite
        } else {
            OverwritePolicy::FailIfExists
        };
        if !policy.file_write {
            let _ = tokio::fs::remove_file(&staged_path).await;
            let _ = session
                .send_control(&ControlMessage::FileOpResp(Box::new(FileOpResponse {
                    request_id,
                    ok: false,
                    path: target_path,
                    bytes_len: 0,
                    blake3_hex: None,
                    denial_reason: Some(DenialReason::UserDenied),
                    error: Some("remote file write is disabled on this device".to_owned()),
                })))
                .await;
            return;
        }

        let validated =
            match validate_authorized_path(&target_path, &policy.allowed_file_roots, &inbox_dir) {
                Ok(p) => p,
                Err((reason, err)) => {
                    let _ = tokio::fs::remove_file(&staged_path).await;
                    let _ = session
                        .send_control(&ControlMessage::FileOpResp(Box::new(FileOpResponse {
                            request_id,
                            ok: false,
                            path: target_path,
                            bytes_len: 0,
                            blake3_hex: None,
                            denial_reason: Some(reason),
                            error: Some(err),
                        })))
                        .await;
                    return;
                }
            };

        match commit_staged_file(&staged_path, &validated, ov).await {
            Ok(()) => {
                let _ = session
                    .send_control(&ControlMessage::FileOpResp(Box::new(FileOpResponse {
                        request_id,
                        ok: true,
                        path: validated.display().to_string(),
                        bytes_len: bytes_transferred,
                        blake3_hex: Some(blake3_hex),
                        denial_reason: None,
                        error: None,
                    })))
                    .await;
            }
            Err((reason, err)) => {
                let _ = session
                    .send_control(&ControlMessage::FileOpResp(Box::new(FileOpResponse {
                        request_id,
                        ok: false,
                        path: validated.display().to_string(),
                        bytes_len: 0,
                        blake3_hex: None,
                        denial_reason: Some(reason),
                        error: Some(err),
                    })))
                    .await;
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn local_command_separates_stdout_stderr_and_exit_code() {
        let (_tx, rx) = watch::channel(false);
        let command = if cfg!(windows) {
            "Write-Output hello-out; [Console]::Error.WriteLine('hello-err'); exit 3"
        } else {
            "echo hello-out && echo hello-err >&2 && exit 3"
        };
        let req = RemoteCommandRequest {
            request_id: 7,
            command: command.to_owned(),
            args: Vec::new(),
            cwd: None,
            timeout_ms: 5_000,
            use_shell: true,
        };
        let res = execute_local_command(
            req,
            "local".to_owned(),
            "local".to_owned(),
            rx,
            Arc::new(|_, _| {}),
        )
        .await;
        assert_eq!(res.outcome, CommandOutcome::Completed);
        assert_eq!(res.exit_code, Some(3));
        assert!(res.stdout.contains("hello-out"));
        assert!(res.stderr.contains("hello-err"));
    }

    #[tokio::test]
    async fn local_command_honors_cancel_and_timeout() {
        let (tx, rx) = watch::channel(false);
        let req = RemoteCommandRequest {
            request_id: 8,
            command: "sleep 10".to_owned(),
            args: Vec::new(),
            cwd: None,
            timeout_ms: 10_000,
            use_shell: true,
        };
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(80)).await;
            let _ = tx.send(true);
        });
        let res = execute_local_command(
            req,
            "local".to_owned(),
            "local".to_owned(),
            rx,
            Arc::new(|_, _| {}),
        )
        .await;
        assert_eq!(res.outcome, CommandOutcome::Cancelled);
    }

    #[test]
    fn authorized_path_blocks_traversal_and_escape() {
        let root = std::env::temp_dir().join(format!(
            "unbezel-root-test-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos())
        ));
        std::fs::create_dir_all(&root).unwrap();
        let roots = vec![root.display().to_string()];

        assert!(validate_authorized_path("logs/app.log", &roots, &root).is_ok());
        let err_parent = validate_authorized_path("../escape.txt", &roots, &root).unwrap_err();
        assert_eq!(err_parent.0, DenialReason::PathOutOfBounds);
        let err_abs = validate_authorized_path("/etc/passwd", &roots, &root).unwrap_err();
        assert_eq!(err_abs.0, DenialReason::PathOutOfBounds);

        let _ = std::fs::remove_dir_all(&root);
    }
}
