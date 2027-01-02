//! Finder-specific continuation for a deferred paste. Never infer a destination from a
//! clipboard read alone. Never inject a second shortcut or ask for a folder after download.
use std::{
    collections::HashMap,
    ffi::{CString, OsString},
    fs::{self, File},
    io,
    os::{
        fd::AsRawFd,
        unix::{
            ffi::{OsStrExt, OsStringExt},
            fs::MetadataExt,
        },
    },
    path::{Path, PathBuf},
    process::Command,
    sync::{
        OnceLock,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc,
    },
    time::Instant,
};

use crate::traits::{FilePasteControl, FilePasteOutcome};

static FRONT: AtomicBool = AtomicBool::new(false);
static GESTURE: AtomicU64 = AtomicU64::new(0);

pub(super) fn front_changed(finder: bool, space_changed: bool) {
    if FRONT.swap(finder, Ordering::AcqRel) != finder || space_changed {
        observe(false);
    }
}

pub(super) fn now() -> u64 {
    static START: OnceLock<Instant> = OnceLock::new();
    START.get_or_init(Instant::now).elapsed().as_micros() as u64 + 1
}

// Called on the input tap. No I/O, blocking dispatch or AppKit calls here.
pub(super) fn observe(paste: bool) {
    let token = if paste && FRONT.load(Ordering::Acquire) {
        now()
    } else {
        0
    };
    GESTURE.store(token, Ordering::Release);
}

fn eligible(gesture: u64, installed: u64, current: u64) -> bool {
    gesture > installed && current.saturating_sub(gesture) <= 900_000
}

pub(super) type Capture = mpsc::Receiver<Destination>;

pub(super) fn candidate(installed: u64) -> Option<u64> {
    let gesture = GESTURE.load(Ordering::Acquire);
    eligible(gesture, installed, now()).then_some(gesture)
}

pub(super) fn capture(gesture: u64) -> Option<Capture> {
    if GESTURE.load(Ordering::Acquire) != gesture {
        return None;
    }
    let (tx, rx) = mpsc::channel();
    std::thread::Builder::new()
        .name("finder-insertion".into())
        .spawn(move || {
            // A fixed script only queries the insertion point. Remote names and paths
            // are never evaluated as script or passed through a shell.
            let result = Command::new("/usr/bin/osascript")
                .arg("-e")
                .arg(
                    r#"
            with timeout of 2 seconds
                tell application id "com.apple.finder"
                    if not frontmost then return ""
                    return POSIX path of (insertion location as alias)
                end tell
            end timeout"#,
                )
                .output();
            let Ok(output) = result else { return };
            if !output.status.success()
                || !FRONT.load(Ordering::Acquire)
                || GESTURE
                    .compare_exchange(gesture, 0, Ordering::AcqRel, Ordering::Acquire)
                    .is_err()
            {
                return;
            }
            let Some(raw) = output.stdout.strip_suffix(b"\n") else {
                return;
            };
            if let Ok(dest) = Destination::open(Path::new(&OsString::from_vec(raw.to_vec()))) {
                let _ = tx.send(dest);
            }
        })
        .ok()?;
    Some(rx)
}

pub(super) struct Destination {
    path: PathBuf,
    dir: File,
}

impl Destination {
    pub(super) fn open(path: &Path) -> io::Result<Self> {
        if !path.is_absolute() || !path.is_dir() {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let path = path.canonicalize()?;
        let dir = File::open(&path)?;
        Ok(Self { path, dir })
    }

    fn matches(&self) -> io::Result<bool> {
        let current = fs::symlink_metadata(&self.path)?;
        let original = self.dir.metadata()?;
        Ok(current.is_dir() && current.dev() == original.dev() && current.ino() == original.ino())
    }

    pub(super) fn stage(
        &self,
        paths: &HashMap<PathBuf, PathBuf>,
        control: &FilePasteControl,
    ) -> io::Result<Batch> {
        if !self.matches()? {
            return Err(io::ErrorKind::NotFound.into());
        }
        let temp = tempfile::Builder::new()
            .prefix(".unbezel-paste-")
            .tempdir_in(&self.path)?;
        let mut names = Vec::new();
        for (name, source) in paths {
            if name.file_name() != Some(name.as_os_str()) {
                return Err(io::ErrorKind::InvalidInput.into());
            }
            copy_tree(source, &temp.path().join(name), control)?;
            names.push(name.clone());
        }
        names.sort();
        Ok(Batch { temp, names })
    }

    pub(super) fn publish(&self, batch: &Batch) -> FilePasteOutcome {
        if !self.matches().unwrap_or(false) {
            return FilePasteOutcome::Failed;
        }
        let Ok(stage) = File::open(batch.temp.path()) else {
            return FilePasteOutcome::Failed;
        };
        for (i, name) in batch.names.iter().enumerate() {
            if publish_root(
                &stage,
                &self.dir,
                name,
                batch.temp.path().join(name).is_dir(),
            )
            .is_err()
            {
                return if i == 0 {
                    FilePasteOutcome::Failed
                } else {
                    FilePasteOutcome::Partial
                };
            }
        }
        FilePasteOutcome::Saved
    }
}

pub(super) struct Batch {
    temp: tempfile::TempDir,
    names: Vec<PathBuf>,
}

fn copy_tree(source: &Path, target: &Path, control: &FilePasteControl) -> io::Result<()> {
    if control.cancelled() {
        return Err(io::ErrorKind::Interrupted.into());
    }
    let meta = fs::symlink_metadata(source)?;
    if meta.is_file() {
        // Uses clonefile on APFS when available. Keep the original for repeat pastes.
        fs::copy(source, target)?;
    } else if meta.is_dir() {
        fs::create_dir(target)?;
        for entry in fs::read_dir(source)? {
            let entry = entry?;
            copy_tree(&entry.path(), &target.join(entry.file_name()), control)?;
        }
    } else {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    Ok(())
}

fn publish_root(stage: &File, folder: &File, name: &Path, is_dir: bool) -> io::Result<()> {
    // storage::rename replaces existing targets. Here both files and directories
    // need Darwin's descriptor-relative, atomic no-replace operation.
    unsafe extern "C" {
        fn renameatx_np(
            from: i32,
            src: *const std::ffi::c_char,
            to: i32,
            dst: *const std::ffi::c_char,
            flags: u32,
        ) -> i32;
    }
    const RENAME_EXCL: u32 = 4;
    let source = CString::new(name.as_os_str().as_bytes())?;
    let stem = if is_dir {
        name.as_os_str()
    } else {
        name.file_stem().ok_or(io::ErrorKind::InvalidInput)?
    };
    for n in 1..=10_000 {
        let mut dest = stem.to_os_string();
        if n > 1 {
            dest.push(format!(" ({n})"));
        }
        if !is_dir && let Some(ext) = name.extension() {
            dest.push(".");
            dest.push(ext);
        }
        let dest = CString::new(dest.as_bytes())?;
        // SAFETY: both directory descriptors and NUL-terminated single components
        // remain valid for the call. No replacement, even if another copy races us.
        if unsafe {
            renameatx_np(
                stage.as_raw_fd(),
                source.as_ptr(),
                folder.as_raw_fd(),
                dest.as_ptr(),
                RENAME_EXCL,
            )
        } == 0
        {
            return Ok(());
        }
        let err = io::Error::last_os_error();
        if err.kind() != io::ErrorKind::AlreadyExists {
            return Err(err);
        }
    }
    Err(io::ErrorKind::AlreadyExists.into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_fresh_gesture_after_install_can_start_a_capture() {
        assert!(!eligible(0, 0, 10));
        assert!(!eligible(10, 15, 20));
        assert!(!eligible(20, 15, 1_000_000));
        assert!(eligible(20, 15, 22));
    }

    #[test]
    fn cancel_or_replaced_directory_cannot_publish_a_batch() {
        let source = tempfile::tempdir().unwrap();
        let parent = tempfile::tempdir().unwrap();
        let target = parent.path().join("folder");
        fs::create_dir(&target).unwrap();
        let dest = Destination::open(&target).unwrap();
        let file = source.path().join("item");
        fs::write(&file, b"payload").unwrap();
        let paths = HashMap::from([(PathBuf::from("item"), file)]);
        let control = FilePasteControl::default();
        let batch = dest.stage(&paths, &control).unwrap();
        assert!(control.cancel());
        assert!(control.finish_with(|| dest.publish(&batch)).is_none());
        assert!(!target.join("item").exists());
        drop(batch);
        assert_eq!(target.read_dir().unwrap().count(), 0);
        assert!(dest.stage(&paths, &control).is_err());
        fs::remove_dir(&target).unwrap();
        fs::create_dir(&target).unwrap();
        assert!(dest.stage(&paths, &FilePasteControl::default()).is_err());
        assert_eq!(target.read_dir().unwrap().count(), 0);
    }
}
