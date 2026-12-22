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

use tempfile::{NamedTempFile, TempPath};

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
    let dir = parent_dir(path);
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

/// Moves the finished file `from` to `to`, copying it when they are on different volumes.
///
/// `to` changes in a single step, so a failure leaves whatever was there. Without `overwrite` an
/// existing `to` is an [`io::ErrorKind::AlreadyExists`] error, even if it appeared during the copy.
/// `from` is gone afterwards, whether or not the move succeeded.
pub fn move_file(from: &Path, to: &Path, overwrite: bool) -> io::Result<()> {
    let from = TempPath::try_from_path(from)?;
    match place(from, to, overwrite) {
        Ok(()) => Ok(()),
        Err((e, _)) if e.kind() == io::ErrorKind::AlreadyExists => Err(e),
        Err((_, from)) => copy_into_place(&from, to, overwrite),
    }
}

/// [`move_file`] for async callers.
pub async fn move_file_async(from: &Path, to: &Path, overwrite: bool) -> io::Result<()> {
    let (from, to) = (from.to_path_buf(), to.to_path_buf());
    tokio::task::spawn_blocking(move || move_file(&from, &to, overwrite))
        .await
        .map_err(io::Error::other)?
}

fn copy_into_place(from: &Path, to: &Path, overwrite: bool) -> io::Result<()> {
    // Only spares a pointless copy. `place` is what protects an existing file.
    if !overwrite && to.symlink_metadata().is_ok() {
        return Err(io::ErrorKind::AlreadyExists.into());
    }
    let tmp = tempfile::Builder::new()
        .prefix(".unbezel-")
        .suffix(".tmp")
        .tempfile_in(parent_dir(to))?
        .into_temp_path();
    std::fs::copy(from, &tmp)?;
    File::options().write(true).open(&tmp)?.sync_all()?;
    place(tmp, to, overwrite).map_err(|(e, _)| e)
}

/// Renames `from` to `to` within one volume, handing `from` back on failure.
#[expect(clippy::disallowed_methods, reason = "this is the retrying wrapper")]
fn place(from: TempPath, to: &Path, overwrite: bool) -> Result<(), (io::Error, TempPath)> {
    let mut pending = Some(from);
    retry_while_locked(|| {
        let from = pending.take().expect("a failed rename returns the file");
        let moved = if overwrite {
            from.persist(to)
        } else {
            from.persist_noclobber(to)
        };
        let Err(failed) = moved else { return Ok(()) };
        let from = pending.insert(failed.path);
        if cfg!(unix) && !overwrite && failed.error.kind() != io::ErrorKind::AlreadyExists {
            return claim_and_replace(from, to);
        }
        Err(failed.error)
    })
    .map_err(|e| (e, pending.expect("a failed rename returns the file")))
}

/// Android shared storage, exFAT and network shares cannot refuse to replace while renaming.
/// Creating the name first still makes sure that only a file of our own is replaced.
#[expect(clippy::disallowed_methods, reason = "part of the retrying wrapper")]
fn claim_and_replace(from: &Path, to: &Path) -> io::Result<()> {
    drop(File::create_new(to)?);
    std::fs::rename(from, to).inspect_err(|_| {
        let _ = std::fs::remove_file(to);
    })
}

/// Moves the finished file `from` to `to` on the same volume, or to `name (2).ext`,
/// `name (3).ext` and so on when that name is taken. Returns where it landed.
/// `from` is gone afterwards, whether or not the move succeeded.
pub fn move_to_free_name(from: &Path, to: &Path) -> io::Result<PathBuf> {
    let mut from = TempPath::try_from_path(from)?;
    let mut dest = to.to_path_buf();
    let mut number = 1u32;
    loop {
        match place(from, &dest, false) {
            Ok(()) => return Ok(dest),
            Err((e, unmoved)) if e.kind() == io::ErrorKind::AlreadyExists => from = unmoved,
            Err((e, _)) => return Err(e),
        }
        number += 1;
        dest = numbered(to, number);
    }
}

/// [`move_to_free_name`] for async callers.
pub async fn move_to_free_name_async(from: &Path, to: &Path) -> io::Result<PathBuf> {
    let (from, to) = (from.to_path_buf(), to.to_path_buf());
    tokio::task::spawn_blocking(move || move_to_free_name(&from, &to))
        .await
        .map_err(io::Error::other)?
}

fn numbered(path: &Path, number: u32) -> PathBuf {
    let mut name = path.file_stem().unwrap_or_default().to_os_string();
    name.push(format!(" ({number})"));
    if let Some(extension) = path.extension() {
        name.push(".");
        name.push(extension);
    }
    path.with_file_name(name)
}

fn parent_dir(path: &Path) -> &Path {
    path.parent()
        .filter(|dir| !dir.as_os_str().is_empty())
        .unwrap_or(Path::new("."))
}

fn retry_while_locked(mut attempt: impl FnMut() -> io::Result<()>) -> io::Result<()> {
    const ACCESS_DENIED: i32 = 5;
    const SHARING_VIOLATION: i32 = 32;
    let mut delay = Duration::from_millis(5);
    loop {
        match attempt() {
            Err(e)
                if cfg!(windows)
                    && delay <= Duration::from_millis(320)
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

    /// Every file in `dir` with its content, to show that nothing was left behind.
    fn files(dir: &Path) -> Vec<(String, String)> {
        let mut files: Vec<_> = std::fs::read_dir(dir)
            .unwrap()
            .map(|entry| {
                let entry = entry.unwrap();
                (
                    entry.file_name().into_string().unwrap(),
                    std::fs::read_to_string(entry.path()).unwrap(),
                )
            })
            .collect();
        files.sort();
        files
    }

    /// `move_file` within a volume, and the fallbacks it uses on volumes that need them.
    const MOVES: [Move; 3] = [
        move_file,
        |from, to, overwrite| {
            let from = TempPath::try_from_path(from)?;
            copy_into_place(&from, to, overwrite)
        },
        |from, to, overwrite| {
            let from = TempPath::try_from_path(from)?;
            if overwrite {
                rename(&from, to)
            } else {
                retry_while_locked(|| claim_and_replace(&from, to))
            }
        },
    ];
    type Move = fn(&Path, &Path, bool) -> io::Result<()>;

    #[test]
    fn a_move_replaces_an_existing_file_only_when_asked() {
        for move_file in MOVES {
            let dir = tempfile::tempdir().unwrap();
            let (from, to) = (dir.path().join("incoming"), dir.path().join("report"));
            let only = |content: &str| vec![("report".to_owned(), content.to_owned())];

            std::fs::write(&from, "first").unwrap();
            move_file(&from, &to, false).unwrap();
            assert_eq!(files(dir.path()), only("first"));

            std::fs::write(&from, "second").unwrap();
            let refused = move_file(&from, &to, false).unwrap_err();
            assert_eq!(refused.kind(), io::ErrorKind::AlreadyExists);
            assert_eq!(files(dir.path()), only("first"));

            std::fs::write(&from, "third").unwrap();
            move_file(&from, &to, true).unwrap();
            assert_eq!(files(dir.path()), only("third"));
        }
    }

    #[test]
    fn moves_racing_for_a_free_name_never_replace_the_winner() {
        for move_file in MOVES {
            for _ in 0..20 {
                let dir = tempfile::tempdir().unwrap();
                let to = dir.path().join("report");
                let start = std::sync::Barrier::new(4);
                let winners: Vec<String> = std::thread::scope(|scope| {
                    let racers: Vec<_> = (0..4)
                        .map(|i| {
                            let from = dir.path().join(format!("incoming-{i}"));
                            std::fs::write(&from, i.to_string()).unwrap();
                            let (to, start) = (&to, &start);
                            scope.spawn(move || {
                                start.wait();
                                move_file(&from, to, false).is_ok().then(|| i.to_string())
                            })
                        })
                        .collect();
                    racers
                        .into_iter()
                        .filter_map(|racer| racer.join().unwrap())
                        .collect()
                });
                assert_eq!(winners.len(), 1);
                assert_eq!(
                    files(dir.path()),
                    [("report".to_owned(), winners[0].clone())]
                );
            }
        }
    }

    #[test]
    fn a_taken_name_gets_the_next_free_number() {
        let dir = tempfile::tempdir().unwrap();
        let from = dir.path().join("incoming");
        let land = |name: &str| {
            std::fs::write(&from, "new").unwrap();
            let landed = move_to_free_name(&from, &dir.path().join(name)).unwrap();
            assert_eq!(std::fs::read(&landed).unwrap(), b"new");
            assert!(!from.exists());
            landed.file_name().unwrap().to_str().unwrap().to_owned()
        };
        std::fs::write(dir.path().join("photo.jpg"), "mine").unwrap();
        std::fs::create_dir(dir.path().join("notes")).unwrap();

        assert_eq!(land("photo.jpg"), "photo (2).jpg");
        assert_eq!(land("photo.jpg"), "photo (3).jpg");
        assert_eq!(land("other.jpg"), "other.jpg");
        assert_eq!(land("notes"), "notes (2)");
        assert_eq!(land(".env"), ".env");
        assert_eq!(land(".env"), ".env (2)");
        assert_eq!(std::fs::read(dir.path().join("photo.jpg")).unwrap(), b"mine");
    }

    #[cfg(windows)]
    #[test]
    fn a_failed_replace_keeps_the_previous_file() {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_SHARE_READ: u32 = 1;
        let dir = tempfile::tempdir().unwrap();
        let (from, to) = (dir.path().join("incoming"), dir.path().join("report"));
        std::fs::write(&from, "new").unwrap();
        std::fs::write(&to, "old").unwrap();
        let in_use = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ)
            .open(&to)
            .unwrap();

        assert!(move_file(&from, &to, true).is_err());

        drop(in_use);
        assert_eq!(files(dir.path()), [("report".to_owned(), "old".to_owned())]);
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
