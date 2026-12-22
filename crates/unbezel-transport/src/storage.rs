//! Where this device keeps its state, and the supported ways to put a finished file in place.
//!
//! Windows denies a rename while a virus scanner or indexer briefly holds either file open.
//! Everything here retries for a moment before reporting that as a failure, which is why
//! `clippy.toml` sends direct renames to this module.

use std::{
    fs::File,
    io::{self, BufWriter, Write},
    path::{Path, PathBuf},
    time::Duration,
};

use tempfile::NamedTempFile;

/// Overrides [`data_dir`], so a second instance can run without touching the user's own state.
pub const DATA_DIR_ENV: &str = "UNBEZEL_HOME";

/// Directory holding identity, membership, preferences, logs and the control file
/// (`~/.unbezel` unless [`DATA_DIR_ENV`] is set).
pub fn data_dir() -> PathBuf {
    data_dir_from(|key| std::env::var_os(key).filter(|value| !value.is_empty()))
}

fn data_dir_from(var: impl Fn(&str) -> Option<std::ffi::OsString>) -> PathBuf {
    if let Some(dir) = var(DATA_DIR_ENV) {
        return PathBuf::from(dir);
    }
    var("HOME")
        .or_else(|| var("USERPROFILE"))
        .map_or_else(std::env::temp_dir, PathBuf::from)
        .join(".unbezel")
}

/// Replaces `path` with `bytes`. Readers see the old file or the new one, never a partial write.
/// On Unix only the owner can read the result.
pub fn write_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    write_atomic_with(path, |out| out.write_all(bytes))
}

/// [`write_atomic`] for content that is cheaper to stream than to build in memory.
pub fn write_atomic_with(
    path: &Path,
    write: impl FnOnce(&mut BufWriter<&File>) -> io::Result<()>,
) -> io::Result<()> {
    let dir = path
        .parent()
        .filter(|dir| !dir.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    std::fs::create_dir_all(dir)?;
    let tmp = NamedTempFile::new_in(dir)?;
    let mut out = BufWriter::new(tmp.as_file());
    write(&mut out)?;
    out.flush()?;
    drop(out);
    tmp.as_file().sync_all()?;
    persist(tmp, path)?;
    #[cfg(unix)]
    File::open(dir)?.sync_all()?;
    Ok(())
}

/// Moves a finished temporary file to `path`, replacing any existing file.
#[expect(clippy::disallowed_methods, reason = "this is the retrying wrapper")]
pub fn persist(tmp: NamedTempFile, path: &Path) -> io::Result<()> {
    let mut pending = Some(tmp);
    retry_while_locked(|| {
        let tmp = pending.take().expect("a failed persist returns the file");
        tmp.persist(path).map(drop).map_err(|e| {
            pending = Some(e.file);
            e.error
        })
    })
}

/// Renames `from` to `to`, replacing any existing file.
#[expect(clippy::disallowed_methods, reason = "this is the retrying wrapper")]
pub fn rename(from: &Path, to: &Path) -> io::Result<()> {
    retry_while_locked(|| std::fs::rename(from, to))
}

/// [`rename`] for async callers.
pub async fn rename_async(from: &Path, to: &Path) -> io::Result<()> {
    let (from, to) = (from.to_path_buf(), to.to_path_buf());
    tokio::task::spawn_blocking(move || rename(&from, &to))
        .await
        .map_err(io::Error::other)?
}

fn retry_while_locked(mut attempt: impl FnMut() -> io::Result<()>) -> io::Result<()> {
    const ACCESS_DENIED: i32 = 5;
    const SHARING_VIOLATION: i32 = 32;
    let mut delay = Duration::from_millis(5);
    loop {
        match attempt() {
            Err(e)
                if cfg!(windows)
                    && delay <= Duration::from_millis(80)
                    && matches!(
                        e.raw_os_error(),
                        Some(ACCESS_DENIED | SHARING_VIOLATION)
                    ) =>
            {
                std::thread::sleep(delay);
                delay *= 2;
            }
            done => return done,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn data_dir_prefers_the_override_over_the_home_directory() {
        let vars = |set: &'static [(&str, &str)]| {
            move |key: &str| {
                set.iter()
                    .find(|(name, _)| *name == key)
                    .map(|(_, value)| std::ffi::OsString::from(value))
            }
        };
        assert_eq!(
            data_dir_from(vars(&[("UNBEZEL_HOME", "isolated"), ("HOME", "me")])),
            Path::new("isolated")
        );
        assert_eq!(
            data_dir_from(vars(&[("USERPROFILE", "me")])),
            Path::new("me").join(".unbezel")
        );
    }

    #[test]
    fn a_failed_write_keeps_the_previous_file_and_leaves_nothing_behind() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nested").join("state.json");
        write_atomic(&path, b"old").unwrap();

        let failed = write_atomic_with(&path, |out| {
            out.write_all(b"half")?;
            Err(io::Error::other("serializer failed"))
        });

        assert!(failed.is_err());
        assert_eq!(std::fs::read(&path).unwrap(), b"old");
        assert_eq!(std::fs::read_dir(path.parent().unwrap()).unwrap().count(), 1);
    }

    /// Holds a file open the way a scanner does: others may read it but not replace it.
    #[cfg(windows)]
    fn lock_briefly(path: &Path) -> std::thread::JoinHandle<()> {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_SHARE_READ: u32 = 1;
        let held = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ)
            .open(path)
            .unwrap();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(40));
            drop(held);
        })
    }

    #[cfg(windows)]
    #[test]
    fn saves_and_renames_outlast_a_brief_lock() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.json");
        write_atomic(&path, b"old").unwrap();

        let scanner = lock_briefly(&path);
        write_atomic(&path, b"new").unwrap();
        scanner.join().unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"new");

        // A received file is scanned right after it is written, so the source can be locked too.
        let part = dir.path().join("photo.part");
        std::fs::write(&part, b"photo").unwrap();
        let scanner = lock_briefly(&part);
        rename(&part, &path).unwrap();
        scanner.join().unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"photo");
    }
}
