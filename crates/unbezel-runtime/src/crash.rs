//! Privacy-safe global panic hook and atomic crash report persistence.
//!
//! Captures unexpected panics across desktop (`unbezel-app`) and CLI (`unbezel-cli`) binaries
//! instead of exiting silently, writing a redacted JSON report + recent `FlightRecorder`
//! breadcrumbs atomically under `storage::data_dir().join("crashes")`.
//!
//! Privacy invariant: crash reports redact bearer tokens, secrets, passwords, relay URIs, and
//! arbitrary long secret-like tokens; they NEVER persist user keystrokes, clipboard text, or pixels.

use std::{
    backtrace::Backtrace,
    collections::VecDeque,
    fs,
    panic::PanicHookInfo,
    path::{Path, PathBuf},
    sync::{
        OnceLock,
        atomic::{AtomicBool, Ordering},
    },
    time::{SystemTime, UNIX_EPOCH},
};

use serde::{Deserialize, Serialize};
use unbezel_core::{LockRank, OrderedMutex};
use unbezel_proto::APP_VERSION;
use unbezel_transport::storage;

use crate::telemetry::FlightEvent;

/// Maximum number of recent `FlightEvent` breadcrumbs kept for panic attachment.
pub const MAX_CRASH_BREADCRUMBS: usize = 64;
/// Maximum number of crash report files retained on disk (oldest pruned).
pub const MAX_STORED_CRASH_REPORTS: usize = 10;
/// Maximum panic message length stored in a crash report (bytes).
const MAX_PANIC_MESSAGE_BYTES: usize = 1024;
/// Maximum backtrace length stored in a crash report (bytes).
const MAX_BACKTRACE_BYTES: usize = 16 * 1024;
/// Maximum crash report JSON size loaded back from disk (fail-closed ceiling).
const MAX_CRASH_FILE_BYTES: u64 = 256 * 1024;

/// Structured, privacy-safe crash report persisted on unexpected process panics.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct CrashReport {
    pub schema_version: u32,
    pub app_name: String,
    pub app_version: String,
    pub os: String,
    pub arch: String,
    pub pid: u32,
    pub ts_ms: u64,
    pub thread_name: String,
    pub location: Option<String>,
    pub message: String,
    pub backtrace: String,
    pub recent_flight_events: Vec<FlightEvent>,
}

impl Default for CrashReport {
    fn default() -> Self {
        Self {
            schema_version: 1,
            app_name: String::new(),
            app_version: APP_VERSION.to_owned(),
            os: std::env::consts::OS.to_owned(),
            arch: std::env::consts::ARCH.to_owned(),
            pid: std::process::id(),
            ts_ms: 0,
            thread_name: String::new(),
            location: None,
            message: String::new(),
            backtrace: String::new(),
            recent_flight_events: Vec::new(),
        }
    }
}

static HOOK_INSTALLED: AtomicBool = AtomicBool::new(false);
static IN_PANIC_HOOK: AtomicBool = AtomicBool::new(false);
static BREADCRUMBS: OnceLock<OrderedMutex<VecDeque<FlightEvent>>> = OnceLock::new();

fn breadcrumb_ring() -> &'static OrderedMutex<VecDeque<FlightEvent>> {
    BREADCRUMBS.get_or_init(|| {
        OrderedMutex::new(
            VecDeque::with_capacity(MAX_CRASH_BREADCRUMBS),
            LockRank::CRASH_BREADCRUMBS,
            "crash::BREADCRUMBS",
        )
    })
}

/// Default directory under Unbezel's isolated data directory for persisted crash reports.
pub fn default_crash_dir() -> PathBuf {
    storage::data_dir().join("crashes")
}

/// Mirrors a privacy-safe [`FlightEvent`] into the global panic breadcrumb ring without blocking.
pub fn record_crash_breadcrumb(event: &FlightEvent) {
    let Ok(mut ring) = breadcrumb_ring().try_lock() else {
        return;
    };
    while ring.len() >= MAX_CRASH_BREADCRUMBS {
        ring.pop_front();
    }
    ring.push_back(event.clone());
}

/// Returns a non-blocking snapshot of recent panic breadcrumbs (empty if the ring is contended).
pub fn snapshot_crash_breadcrumbs() -> Vec<FlightEvent> {
    let Ok(ring) = breadcrumb_ring().try_lock() else {
        return Vec::new();
    };
    ring.iter().cloned().collect()
}

/// Redacts credentials, bearer tokens, relay URIs, and secret-like key-value assignments, then
/// truncates cleanly to at most `max_bytes` UTF-8 bytes.
pub fn redact_crash_text(raw: &str, max_bytes: usize) -> String {
    let mut sanitized = String::with_capacity(raw.len().min(max_bytes));
    let mut remaining = raw;
    while !remaining.is_empty() && sanitized.len() < max_bytes {
        let lower = remaining.to_ascii_lowercase();
        let next_match = [
            "bearer ",
            "token=",
            "secret=",
            "password=",
            "unbezel-relay://",
            "authorization:",
        ]
        .iter()
        .filter_map(|needle| lower.find(needle).map(|pos| (pos, needle.len())))
        .min_by_key(|&(pos, _)| pos);

        let Some((pos, needle_len)) = next_match else {
            push_truncated(&mut sanitized, remaining, max_bytes);
            break;
        };

        let prefix_end = pos + needle_len;
        push_truncated(&mut sanitized, &remaining[..prefix_end], max_bytes);
        let after = &remaining[prefix_end..];
        let secret_len = after
            .find(|c: char| c.is_whitespace() || matches!(c, '&' | ',' | '"' | '\'' | ';' | ')'))
            .unwrap_or(after.len());
        push_truncated(&mut sanitized, "[REDACTED]", max_bytes);
        remaining = &after[secret_len..];
    }
    sanitized
}

fn push_truncated(dst: &mut String, src: &str, max_bytes: usize) {
    let avail = max_bytes.saturating_sub(dst.len());
    if avail == 0 {
        return;
    }
    if src.len() <= avail {
        dst.push_str(src);
        return;
    }
    let mut cut = avail;
    while cut > 0 && !src.is_char_boundary(cut) {
        cut -= 1;
    }
    dst.push_str(&src[..cut]);
}

fn now_epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

fn extract_panic_payload(info: &PanicHookInfo<'_>) -> String {
    if let Some(s) = info.payload().downcast_ref::<&str>() {
        (*s).to_owned()
    } else if let Some(s) = info.payload().downcast_ref::<String>() {
        s.clone()
    } else {
        "non-string panic payload".to_owned()
    }
}

/// Builds a redacted [`CrashReport`] from panic metadata and current breadcrumbs.
pub fn build_crash_report(
    app_name: &str,
    thread_name: &str,
    location: Option<String>,
    raw_message: &str,
    raw_backtrace: &str,
    breadcrumbs: Vec<FlightEvent>,
) -> CrashReport {
    CrashReport {
        schema_version: 1,
        app_name: app_name.to_owned(),
        app_version: APP_VERSION.to_owned(),
        os: std::env::consts::OS.to_owned(),
        arch: std::env::consts::ARCH.to_owned(),
        pid: std::process::id(),
        ts_ms: now_epoch_ms(),
        thread_name: thread_name.to_owned(),
        location,
        message: redact_crash_text(raw_message, MAX_PANIC_MESSAGE_BYTES),
        backtrace: redact_crash_text(raw_backtrace, MAX_BACKTRACE_BYTES),
        recent_flight_events: breadcrumbs,
    }
}

/// Persists `report` atomically under `dir` and prunes stale files beyond `max_retained`.
pub fn write_crash_report_to_dir(
    dir: &Path,
    report: &CrashReport,
    max_retained: usize,
) -> Result<PathBuf, String> {
    let filename = format!("crash-{}-pid{}.json", report.ts_ms, report.pid);
    let path = dir.join(filename);
    let bytes = serde_json::to_vec_pretty(report)
        .map_err(|e| format!("serialize crash report failed: {e}"))?;
    storage::write_atomic(&path, &bytes)
        .map_err(|e| format!("write crash report `{}` failed: {e}", path.display()))?;
    prune_old_crash_reports(dir, max_retained);
    Ok(path)
}

fn prune_old_crash_reports(dir: &Path, max_retained: usize) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let mut files: Vec<PathBuf> = entries
        .filter_map(Result::ok)
        .map(|e| e.path())
        .filter(|p| {
            p.is_file()
                && p.file_name().and_then(|n| n.to_str()).is_some_and(|n| {
                    n.starts_with("crash-")
                        && Path::new(n)
                            .extension()
                            .is_some_and(|ext| ext.eq_ignore_ascii_case("json"))
                })
        })
        .collect();
    files.sort();
    let keep = max_retained.max(1);
    if files.len() > keep {
        for old in &files[..files.len() - keep] {
            let _ = fs::remove_file(old);
        }
    }
}

/// Loads up to `max_count` most recent crash reports from `default_crash_dir()`, ignoring
/// unreadable or oversized files fail-closed.
pub fn load_recent_crash_reports(max_count: usize) -> Vec<CrashReport> {
    load_recent_crash_reports_from(&default_crash_dir(), max_count)
}

/// Loads up to `max_count` most recent crash reports from `dir` (newest first).
pub fn load_recent_crash_reports_from(dir: &Path, max_count: usize) -> Vec<CrashReport> {
    if max_count == 0 {
        return Vec::new();
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut files: Vec<PathBuf> = entries
        .filter_map(Result::ok)
        .map(|e| e.path())
        .filter(|p| {
            p.is_file()
                && p.file_name().and_then(|n| n.to_str()).is_some_and(|n| {
                    n.starts_with("crash-")
                        && Path::new(n)
                            .extension()
                            .is_some_and(|ext| ext.eq_ignore_ascii_case("json"))
                })
        })
        .collect();
    files.sort();
    files.reverse();

    let mut reports = Vec::new();
    for path in files.into_iter().take(max_count) {
        let Ok(meta) = fs::metadata(&path) else {
            continue;
        };
        if meta.len() > MAX_CRASH_FILE_BYTES {
            continue;
        }
        let Ok(bytes) = fs::read(&path) else {
            continue;
        };
        if let Ok(report) = serde_json::from_slice::<CrashReport>(&bytes) {
            reports.push(report);
        }
    }
    reports
}

/// Installs the process-wide privacy-safe panic hook (idempotent; chains to previous hook).
pub fn install_panic_hook(app_name: &'static str) {
    if HOOK_INSTALLED
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return;
    }

    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        if IN_PANIC_HOOK
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
        {
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let thread = std::thread::current();
                let thread_name = thread.name().unwrap_or("unnamed");
                let location = info
                    .location()
                    .map(|l| format!("{}:{}:{}", l.file(), l.line(), l.column()));
                let raw_msg = extract_panic_payload(info);
                let bt = Backtrace::force_capture().to_string();
                let report = build_crash_report(
                    app_name,
                    thread_name,
                    location.clone(),
                    &raw_msg,
                    &bt,
                    snapshot_crash_breadcrumbs(),
                );
                let saved = write_crash_report_to_dir(
                    &default_crash_dir(),
                    &report,
                    MAX_STORED_CRASH_REPORTS,
                );
                match saved {
                    Ok(path) => eprintln!(
                        "[{app_name}] unexpected panic on thread `{thread_name}` at {}: {} (crash report saved to {})",
                        location.as_deref().unwrap_or("<unknown>"),
                        report.message,
                        path.display()
                    ),
                    Err(err) => eprintln!(
                        "[{app_name}] unexpected panic on thread `{thread_name}` at {}: {} (failed to save crash report: {err})",
                        location.as_deref().unwrap_or("<unknown>"),
                        report.message
                    ),
                }
            }));
            IN_PANIC_HOOK.store(false, Ordering::Release);
        }
        previous(info);
    }));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::telemetry::FlightEventKind;

    #[test]
    fn redact_crash_text_strips_secrets_and_respects_utf8_bounds() {
        let raw = "panic connecting relay unbezel-relay://1:topsecret@example.com with Authorization: Bearer super-secret-tok&token=abc123&password=pw1 中文尾巴";
        let clean = redact_crash_text(raw, 256);
        assert!(!clean.contains("topsecret"));
        assert!(!clean.contains("super-secret-tok"));
        assert!(!clean.contains("abc123"));
        assert!(!clean.contains("pw1"));
        assert!(clean.contains("[REDACTED]"));

        // Truncation right inside a multibyte UTF-8 sequence never panics.
        let tiny = redact_crash_text("前缀中文内容测试", 5);
        assert!(tiny.len() <= 5);
    }

    #[test]
    fn crash_report_persists_atomically_prunes_oldest_and_reloads_newest() {
        let dir = tempfile::tempdir().expect("tempdir");
        for i in 0..5u64 {
            let mut report = build_crash_report(
                "unbezel-app",
                "main",
                Some(format!("src/main.rs:{i}:1")),
                &format!("boom #{i} Bearer secret-val-{i}"),
                "frame 0: foo\nframe 1: bar",
                vec![FlightEvent {
                    seq: i + 1,
                    ts_ms: 1_700_000_000_000 + i,
                    kind: FlightEventKind::Warning,
                    peer_id: None,
                    detail: format!("event {i}"),
                }],
            );
            report.ts_ms = 1_700_000_000_000 + i;
            write_crash_report_to_dir(dir.path(), &report, 3).expect("write crash report");
        }

        let loaded = load_recent_crash_reports_from(dir.path(), 10);
        assert_eq!(
            loaded.len(),
            3,
            "retention cap must prune oldest crash files"
        );
        assert_eq!(loaded[0].ts_ms, 1_700_000_000_004);
        assert_eq!(loaded[2].ts_ms, 1_700_000_000_002);
        assert!(!loaded[0].message.contains("secret-val"));
        assert_eq!(loaded[0].recent_flight_events.len(), 1);
    }
}
