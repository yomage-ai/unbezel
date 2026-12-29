//! Bounded in-memory ring buffer and non-blocking, size-capped rotating log file strictly for
//! Unbezel's own diagnostic & operational logs (`~/.unbezel/logs/unbezel.log`).
//!
//! Designed so local/remote AI diagnostics (`unbezel_logs` / `unbezel-cli ctl logs`) can inspect
//! Unbezel's runtime health and input performance without ever touching arbitrary OS or user files,
//! without blocking the hub's event loop on disk I/O, and without following symlink redirection.

use std::{
    collections::VecDeque,
    fs::{self, File, OpenOptions},
    io::{Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    sync::mpsc::{self, SyncSender},
    thread::JoinHandle,
    time::{SystemTime, UNIX_EPOCH},
};

use unbezel_core::{LockRank, OrderedMutex};
use unbezel_proto::UnbezelLogEntry;
use unbezel_transport::storage::data_dir;

/// Maximum entries retained in the in-memory ring buffer.
pub const MAX_RING_LOG_ENTRIES: usize = 512;
/// Rotate `~/.unbezel/logs/unbezel.log` once it exceeds 2 MiB (keeps at most 1 backup file).
const DEFAULT_MAX_LOG_FILE_BYTES: u64 = 2 * 1024 * 1024;
/// Maximum tail bytes read from disk when warming the ring buffer on startup.
const MAX_RELOAD_TAIL_BYTES: u64 = 64 * 1024;
/// Maximum line length for any single recorded or reloaded log message.
const MAX_LOG_MESSAGE_CHARS: usize = 1024;
/// Maximum length for level/subsystem tags.
const MAX_TAG_CHARS: usize = 32;
/// Bounded queue depth for the background persistence writer thread.
const WRITER_QUEUE_CAPACITY: usize = 256;

/// Returns the default path for Unbezel's own rotating diagnostic log file (`~/.unbezel/logs/unbezel.log`).
pub fn default_log_file_path() -> PathBuf {
    data_dir().join("logs").join("unbezel.log")
}

fn now_epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

enum WriterCommand {
    Line(String),
    Flush(mpsc::SyncSender<()>),
}

struct BackgroundLogWriter {
    tx: Option<SyncSender<WriterCommand>>,
    handle: Option<JoinHandle<()>>,
}

impl std::fmt::Debug for BackgroundLogWriter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BackgroundLogWriter").finish_non_exhaustive()
    }
}

impl Drop for BackgroundLogWriter {
    fn drop(&mut self) {
        self.tx.take();
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

/// Thread-safe, strictly Unbezel-scoped diagnostic log store shared across runtime, IPC, and GUI.
///
/// Updates the in-memory ring under a minimal lock and offloads all filesystem writes/rotations to
/// a bounded background writer thread so the hot input event loop never stalls on disk I/O.
#[derive(Debug)]
pub struct UnbezelLogStore {
    ring: OrderedMutex<VecDeque<UnbezelLogEntry>>,
    file_path: Option<PathBuf>,
    writer: Option<BackgroundLogWriter>,
}

impl Default for UnbezelLogStore {
    fn default() -> Self {
        Self::in_memory_only()
    }
}

impl UnbezelLogStore {
    /// Creates an in-memory-only log store (ideal for unit tests without touching `~/.unbezel`).
    pub fn in_memory_only() -> Self {
        Self {
            ring: OrderedMutex::new(
                VecDeque::with_capacity(MAX_RING_LOG_ENTRIES),
                LockRank::LOG_STORE_RING,
                "UnbezelLogStore::ring",
            ),
            file_path: None,
            writer: None,
        }
    }

    /// Creates a log store backed by the rotating file at `file_path` (loading a bounded tail of
    /// recent valid entries if a non-symlink regular log file already exists on disk).
    pub fn with_file(file_path: PathBuf) -> Self {
        Self::with_file_and_max_bytes(file_path, DEFAULT_MAX_LOG_FILE_BYTES)
    }

    fn with_file_and_max_bytes(file_path: PathBuf, max_bytes: u64) -> Self {
        let mut ring = VecDeque::with_capacity(MAX_RING_LOG_ENTRIES);
        if let Some(tail) = read_bounded_regular_tail(&file_path, MAX_RELOAD_TAIL_BYTES) {
            let lines: Vec<&str> = tail.lines().collect();
            let start = lines.len().saturating_sub(128);
            for line in &lines[start..] {
                if let Some(entry) = parse_log_line(line) {
                    if ring.len() >= MAX_RING_LOG_ENTRIES {
                        ring.pop_front();
                    }
                    ring.push_back(entry);
                }
            }
        }
        let (tx, rx) = mpsc::sync_channel::<WriterCommand>(WRITER_QUEUE_CAPACITY);
        let path_for_thread = file_path.clone();
        let handle = std::thread::Builder::new()
            .name("unbezel-log-writer".to_owned())
            .spawn(move || {
                for cmd in rx {
                    match cmd {
                        WriterCommand::Line(line) => {
                            append_rotating_line(&path_for_thread, &line, max_bytes);
                        }
                        WriterCommand::Flush(ack) => {
                            let _ = ack.send(());
                        }
                    }
                }
            })
            .ok();
        let writer = handle.map(|h| BackgroundLogWriter {
            tx: Some(tx),
            handle: Some(h),
        });
        Self {
            ring: OrderedMutex::new(ring, LockRank::LOG_STORE_RING, "UnbezelLogStore::ring"),
            file_path: Some(file_path),
            writer,
        }
    }

    /// Returns the configured rotating log file path, if file persistence is enabled.
    pub fn file_path(&self) -> Option<PathBuf> {
        self.file_path.clone()
    }

    /// Appends a single privacy-safe Unbezel diagnostic log entry without blocking on disk I/O.
    pub fn record(&self, level: &str, subsystem: &str, message: impl Into<String>) {
        let entry = UnbezelLogEntry {
            ts_ms: now_epoch_ms(),
            level: sanitize_tag(level),
            subsystem: sanitize_tag(subsystem),
            message: sanitize_message(&message.into()),
        };
        let wire_line = format!(
            "{}\t{}\t{}\t{}",
            entry.ts_ms, entry.level, entry.subsystem, entry.message
        );
        {
            let mut guard = self
                .ring
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            while guard.len() >= MAX_RING_LOG_ENTRIES {
                guard.pop_front();
            }
            guard.push_back(entry);
        }
        if let Some(ref writer) = self.writer
            && let Some(ref tx) = writer.tx
        {
            // Non-blocking send: never stall the hot input/runtime loop if disk is slow.
            let _ = tx.try_send(WriterCommand::Line(wire_line));
        }
    }

    /// Flushes any queued background disk writes (primarily used by tests and clean shutdown).
    pub fn flush(&self) {
        if let Some(ref writer) = self.writer
            && let Some(ref tx) = writer.tx
        {
            let (ack_tx, ack_rx) = mpsc::sync_channel(1);
            if tx.send(WriterCommand::Flush(ack_tx)).is_ok() {
                let _ = ack_rx.recv();
            }
        }
    }

    /// Returns up to `limit` most recent Unbezel-only log entries in chronological order.
    pub fn recent(&self, limit: usize) -> Vec<UnbezelLogEntry> {
        let cap = limit.min(MAX_RING_LOG_ENTRIES);
        if cap == 0 {
            return Vec::new();
        }
        let guard = self
            .ring
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let skip = guard.len().saturating_sub(cap);
        guard.iter().skip(skip).cloned().collect()
    }
}

fn sanitize_tag(raw: &str) -> String {
    raw.trim()
        .replace(['\r', '\n', '\t'], "_")
        .chars()
        .take(MAX_TAG_CHARS)
        .collect()
}

fn sanitize_message(raw: &str) -> String {
    raw.replace(['\r', '\n'], " ")
        .chars()
        .take(MAX_LOG_MESSAGE_CHARS)
        .collect()
}

fn is_symlink_or_reparse(meta: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt as _;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0000_0400;
        if (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
            return true;
        }
    }
    meta.file_type().is_symlink()
}

#[cfg(target_os = "macos")]
fn is_macos_system_root_symlink(path: &Path) -> bool {
    path == Path::new("/var") || path == Path::new("/tmp") || path == Path::new("/etc")
}

#[cfg(not(target_os = "macos"))]
fn is_macos_system_root_symlink(_path: &Path) -> bool {
    false
}

/// Validates every component of `dir` (optionally creating missing directories one component at a
/// time) so no ancestor directory can redirect log reads or writes via symlinks or NTFS reparse
/// points. Fails closed on any unexpected metadata error.
fn validate_directory_hierarchy(dir: &Path, create_missing: bool) -> bool {
    use std::path::Component;
    let mut cur = PathBuf::new();
    for comp in dir.components() {
        match comp {
            Component::Prefix(p) => {
                cur.push(p.as_os_str());
                continue;
            }
            Component::RootDir => {
                cur.push(comp.as_os_str());
                continue;
            }
            Component::CurDir => continue,
            Component::ParentDir => return false,
            Component::Normal(seg) => cur.push(seg),
        }
        match fs::symlink_metadata(&cur) {
            Ok(meta) => {
                if is_symlink_or_reparse(&meta) {
                    if is_macos_system_root_symlink(&cur) {
                        continue;
                    }
                    return false;
                }
                if !meta.is_dir() {
                    return false;
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                if !create_missing {
                    return false;
                }
                if fs::create_dir(&cur).is_err() {
                    // Handle benign concurrent creation by re-checking metadata below.
                    let Ok(meta) = fs::symlink_metadata(&cur) else {
                        return false;
                    };
                    if is_symlink_or_reparse(&meta) || !meta.is_dir() {
                        return false;
                    }
                } else {
                    let Ok(meta) = fs::symlink_metadata(&cur) else {
                        return false;
                    };
                    if is_symlink_or_reparse(&meta) || !meta.is_dir() {
                        return false;
                    }
                }
            }
            Err(_) => return false,
        }
    }
    true
}

/// Validates that `path` either does not exist yet (when `allow_missing`) or is an ordinary regular
/// file (never a symlink, NTFS reparse point, directory, or special file). Fails closed on any
/// unexpected metadata error.
fn validate_leaf_file_path(path: &Path, allow_missing: bool) -> bool {
    match fs::symlink_metadata(path) {
        Ok(meta) => !is_symlink_or_reparse(&meta) && meta.file_type().is_file(),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => allow_missing,
        Err(_) => false,
    }
}

fn configure_no_follow(opts: &mut OpenOptions) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        #[cfg(any(
            target_os = "macos",
            target_os = "ios",
            target_os = "freebsd",
            target_os = "openbsd",
            target_os = "netbsd",
            target_os = "dragonfly",
        ))]
        const O_NOFOLLOW: i32 = 0x0100;
        #[cfg(all(
            target_os = "linux",
            any(target_arch = "aarch64", target_arch = "arm")
        ))]
        const O_NOFOLLOW: i32 = 0o100_000;
        #[cfg(all(
            target_os = "linux",
            not(any(target_arch = "aarch64", target_arch = "arm"))
        ))]
        const O_NOFOLLOW: i32 = 0o400_000;
        #[cfg(not(any(
            target_os = "macos",
            target_os = "ios",
            target_os = "freebsd",
            target_os = "openbsd",
            target_os = "netbsd",
            target_os = "dragonfly",
            target_os = "linux",
        )))]
        const O_NOFOLLOW: i32 = 0;
        if O_NOFOLLOW != 0 {
            opts.custom_flags(O_NOFOLLOW);
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt as _;
        const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
        opts.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    }
}

fn validate_opened_regular_file(file: &File, path: &Path) -> Option<fs::Metadata> {
    let fmeta = file.metadata().ok()?;
    if is_symlink_or_reparse(&fmeta) || !fmeta.file_type().is_file() {
        return None;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        let pmeta = fs::symlink_metadata(path).ok()?;
        if is_symlink_or_reparse(&pmeta)
            || !pmeta.file_type().is_file()
            || fmeta.dev() != pmeta.dev()
            || fmeta.ino() != pmeta.ino()
        {
            return None;
        }
    }
    #[cfg(not(unix))]
    let _ = path;
    Some(fmeta)
}

fn read_bounded_regular_tail(path: &Path, max_bytes: u64) -> Option<String> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
        && !validate_directory_hierarchy(parent, false)
    {
        return None;
    }
    if !validate_leaf_file_path(path, false) {
        return None;
    }
    let mut opts = OpenOptions::new();
    opts.read(true);
    configure_no_follow(&mut opts);
    let mut file = opts.open(path).ok()?;
    let fmeta = validate_opened_regular_file(&file, path)?;
    let len = fmeta.len();
    let start = len.saturating_sub(max_bytes);
    if start > 0 {
        file.seek(SeekFrom::Start(start)).ok()?;
    }
    let mut raw = Vec::with_capacity((len - start).min(max_bytes) as usize);
    file.take(max_bytes).read_to_end(&mut raw).ok()?;
    let mut text = String::from_utf8_lossy(&raw).into_owned();
    // If we seeked into the middle of a line, drop the truncated partial first line.
    if start > 0 {
        let nl = text.find('\n')?;
        text = text[nl + 1..].to_owned();
    }
    Some(text)
}

fn append_rotating_line(path: &Path, wire_line: &str, max_bytes: u64) {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
        && !validate_directory_hierarchy(parent, true)
    {
        return;
    }
    if !validate_leaf_file_path(path, true) {
        return;
    }
    match fs::symlink_metadata(path) {
        Ok(meta) if !is_symlink_or_reparse(&meta) && meta.file_type().is_file() => {
            if meta.len() >= max_bytes {
                let rotated = path.with_extension("log.1");
                if !validate_leaf_file_path(&rotated, true) {
                    return;
                }
                if rotated.symlink_metadata().is_ok() && fs::remove_file(&rotated).is_err() {
                    return;
                }
                // Re-verify target right before rename.
                if !validate_leaf_file_path(path, false) {
                    return;
                }
                #[expect(
                    clippy::disallowed_methods,
                    reason = "a skipped rotation is retried on the next write"
                )]
                let _ = fs::rename(path, &rotated);
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        _ => return,
    }
    let mut opts = OpenOptions::new();
    opts.create(true).append(true);
    configure_no_follow(&mut opts);
    if let Ok(mut file) = opts.open(path)
        && validate_opened_regular_file(&file, path).is_some()
    {
        let _ = writeln!(file, "{wire_line}");
    }
}

fn parse_log_line(line: &str) -> Option<UnbezelLogEntry> {
    let mut parts = line.splitn(4, '\t');
    let ts_ms = parts.next()?.trim().parse::<u64>().ok()?;
    let level = sanitize_tag(parts.next()?);
    let subsystem = sanitize_tag(parts.next()?);
    let message = sanitize_message(parts.next()?);
    if level.is_empty() || subsystem.is_empty() {
        return None;
    }
    Some(UnbezelLogEntry {
        ts_ms,
        level,
        subsystem,
        message,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn log_store_persists_evicts_rotates_and_reloads_bounded_tail() {
        let dir = std::env::temp_dir().join(format!(
            "unbezel-log-store-test-{}-{}",
            std::process::id(),
            now_epoch_ms()
        ));
        let path = dir.join("unbezel.log");
        // Small 2 KiB cap to exercise real rotation & backup replacement.
        let store = UnbezelLogStore::with_file_and_max_bytes(path.clone(), 2048);

        for i in 0..(MAX_RING_LOG_ENTRIES + 5) {
            store.record("info", "hub", format!("entry-{i:04}-payload-for-rotation"));
        }
        store.flush();

        // Ring eviction: strictly capped at MAX_RING_LOG_ENTRIES, retaining newest entries.
        let all = store.recent(MAX_RING_LOG_ENTRIES + 100);
        assert_eq!(all.len(), MAX_RING_LOG_ENTRIES);
        assert!(all[0].message.starts_with("entry-0005"));
        assert!(all.last().unwrap().message.starts_with("entry-0516"));

        // Rotation: backup `.log.1` exists and active log stayed bounded.
        let backup = path.with_extension("log.1");
        assert!(backup.is_file(), "rotated backup file must exist");
        assert!(fs::metadata(&path).unwrap().len() <= 2400);

        // Reload enforces message length cap even if disk file had an oversized line.
        let oversized = format!("1700000000000\tinfo\thub\t{}\n", "x".repeat(5000));
        let mut f = OpenOptions::new().append(true).open(&path).unwrap();
        f.write_all(oversized.as_bytes()).unwrap();
        drop(f);

        let reloaded = UnbezelLogStore::with_file(path);
        let tail = reloaded.recent(500);
        assert!(!tail.is_empty());
        assert!(tail.len() <= 128);
        assert_eq!(tail.last().unwrap().message.chars().count(), MAX_LOG_MESSAGE_CHARS);

        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn log_store_refuses_symlink_redirection_for_read_and_write() {
        use std::os::unix::fs::symlink;
        let dir = std::env::temp_dir().join(format!(
            "unbezel-log-symlink-test-{}-{}",
            std::process::id(),
            now_epoch_ms()
        ));
        fs::create_dir_all(&dir).unwrap();
        let secret = dir.join("secret.txt");
        fs::write(&secret, "1700000000000\tinfo\thub\tsuper-secret-file\n").unwrap();
        let link = dir.join("unbezel.log");
        symlink(&secret, &link).unwrap();

        let store = UnbezelLogStore::with_file(link);
        // Must NOT import entries from symlinked target file.
        assert!(store.recent(10).is_empty());

        store.record("info", "hub", "should-not-overwrite-secret");
        store.flush();
        // Must NOT append into symlinked target file.
        let content = fs::read_to_string(&secret).unwrap();
        assert!(!content.contains("should-not-overwrite-secret"));

        // Must ALSO reject symlinked intermediate ancestor directories (`dir/linked_root/logs/unbezel.log`).
        let outside = dir.join("outside");
        fs::create_dir_all(outside.join("logs")).unwrap();
        let outside_secret = outside.join("logs").join("unbezel.log");
        fs::write(&outside_secret, "1700000000000\tinfo\thub\tancestor-secret\n").unwrap();
        let linked_root = dir.join("linked_root");
        symlink(&outside, &linked_root).unwrap();

        let nested_via_symlink = linked_root.join("logs").join("unbezel.log");
        let store2 = UnbezelLogStore::with_file(nested_via_symlink);
        assert!(
            store2.recent(10).is_empty(),
            "must refuse reading through symlinked intermediate ancestor directory"
        );
        store2.record("info", "hub", "should-not-write-through-ancestor");
        store2.flush();
        let outside_after = fs::read_to_string(&outside_secret).unwrap();
        assert!(
            !outside_after.contains("should-not-write-through-ancestor"),
            "must refuse writing through symlinked intermediate ancestor directory"
        );

        // Must refuse rotation when `.log.1` is a symlink.
        let rot_dir = dir.join("rot");
        fs::create_dir_all(&rot_dir).unwrap();
        let rot_secret = dir.join("rot-secret.txt");
        fs::write(&rot_secret, "keep-me").unwrap();
        let rot_log = rot_dir.join("unbezel.log");
        let rot_backup = rot_dir.join("unbezel.log.1");
        symlink(&rot_secret, &rot_backup).unwrap();
        let rot_store = UnbezelLogStore::with_file_and_max_bytes(rot_log, 32);
        rot_store.record("info", "hub", "first-line-longer-than-32-bytes-trigger-rotation");
        rot_store.record("info", "hub", "second-line-attempts-rotation");
        rot_store.flush();
        assert_eq!(fs::read_to_string(&rot_secret).unwrap(), "keep-me");

        let _ = fs::remove_dir_all(&dir);
    }
}
