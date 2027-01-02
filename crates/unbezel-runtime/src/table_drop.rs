//! A desktop drop must never land in, or overwrite a similarly named file in, the inbox.
//! Each peer connection owns its own requests. Only files from the advertised manifest
//! can enter a private staging directory, and the consumer sees it only after all arrive.
use std::{
    collections::{HashMap, HashSet},
    sync::{
        Arc, Mutex, Weak,
        atomic::{AtomicBool, AtomicU64, AtomicUsize},
        mpsc::Sender,
    },
    time::{Duration, Instant},
};

use tempfile::TempDir;
use unbezel_proto::{PayloadId, SharedTableKind};
use unbezel_transport::{ReceivedBulkPayload, TransportError, sanitize_relative_path};

pub type StagedTableFiles = Arc<TempDir>;
pub type DropReply = Sender<Result<StagedTableFiles, String>>;

/// One native paste, shared with the desktop without polling the hub or sending per-chunk events.
#[derive(Debug)]
pub struct FilePasteProgress {
    pub total: u64,
    pub meter: Arc<TableMeter>,
    pub outcome: unbezel_platform::traits::FilePasteResult,
}

#[derive(Debug, Default)]
pub struct TableMeter {
    pub started: std::sync::OnceLock<Instant>,
    pub elapsed_micros: AtomicU64,
    pub bytes: Arc<AtomicU64>,
    pub completed: AtomicUsize,
    pub failed: AtomicBool,
}

#[derive(Default, Clone)]
pub(crate) struct TableDrops {
    pending: Arc<Mutex<HashMap<PayloadId, Pending>>>,
    meters: Arc<Mutex<HashMap<PayloadId, Weak<TableMeter>>>>,
}

struct Pending {
    dir: StagedTableFiles,
    remaining: HashSet<String>,
    sizes: HashMap<String, u64>,
    in_flight: usize,
    deadline: Instant,
    reply: DropReply,
    readers: Vec<tokio::sync::oneshot::Sender<()>>,
}

const IDLE_TIMEOUT: Duration = Duration::from_secs(60);

impl TableDrops {
    pub(crate) fn track(&self, id: PayloadId, meter: &Arc<TableMeter>) {
        let mut meters = self.meters.lock().expect("table meters");
        meters.retain(|_, old| old.strong_count() > 0);
        meters.insert(id, Arc::downgrade(meter));
    }

    pub(crate) fn meter(&self, id: PayloadId) -> Option<Arc<TableMeter>> {
        self.meters
            .lock()
            .expect("table meters")
            .get(&id)?
            .upgrade()
    }

    pub(crate) fn begin(
        &self,
        id: PayloadId,
        kind: &SharedTableKind,
        reply: DropReply,
    ) -> Result<(), String> {
        let SharedTableKind::Files { entries } = kind else {
            return Err("便签不能作为文件拖出".into());
        };
        let mut remaining = HashSet::new();
        let mut directories = Vec::new();
        for entry in entries {
            let path = sanitize_relative_path(&entry.relative_path).map_err(|e| e.to_string())?;
            if entry.is_dir && id.is_private_files() {
                directories.push(path);
                continue;
            }
            if entry.is_dir
                // Wire paths always use '/', even when PathBuf joins components with '\'.
                || path.to_string_lossy().replace('\\', "/") != entry.relative_path
                || !remaining.insert(entry.relative_path.clone())
            {
                return Err("文件列表包含重复或无效的路径".into());
            }
        }
        if remaining.is_empty() && directories.is_empty() {
            return Err("没有可拖出的文件".into());
        }
        let dir = Arc::new(
            tempfile::Builder::new()
                .prefix("unbezel-drop-")
                .tempdir()
                .map_err(|e| e.to_string())?,
        );
        for folder in directories {
            std::fs::create_dir_all(dir.path().join(folder)).map_err(|e| e.to_string())?;
        }
        if remaining.is_empty() {
            return reply.send(Ok(dir)).map_err(|_| "粘贴已取消".to_owned());
        }
        let mut pending = self.pending.lock().expect("table drops");
        if pending.contains_key(&id) {
            return Err("该文件正在接收中，请稍后再试".into());
        }
        pending.insert(
            id,
            Pending {
                dir,
                remaining,
                sizes: entries
                    .iter()
                    .map(|e| (e.relative_path.clone(), e.size_bytes))
                    .collect(),
                in_flight: 0,
                deadline: Instant::now() + IDLE_TIMEOUT,
                reply,
                readers: Vec::new(),
            },
        );
        Ok(())
    }

    pub(crate) fn fail_meter(&self, id: PayloadId) {
        if let Some(meter) = self.meter(id) {
            meter
                .failed
                .store(true, std::sync::atomic::Ordering::Release);
        }
    }

    pub(crate) fn fail(&self, id: PayloadId, reason: String) {
        self.fail_meter(id);
        if let Some(drop) = self.pending.lock().expect("table drops").remove(&id) {
            for reader in drop.readers {
                let _ = reader.send(());
            }
            let _ = drop.reply.send(Err(reason));
        }
    }

    pub(crate) fn revoke_drags(&self) {
        self.pending
            .lock()
            .expect("table drops")
            .retain(|id, pending| {
                if !id.is_drag_files() {
                    return true;
                }
                let _ = pending.reply.send(Err("拖放授权已失效".into()));
                false
            });
    }

    pub(crate) fn sweep(&self, now: Instant) {
        self.pending.lock().expect("table drops").retain(|_, drop| {
            if now < drop.deadline {
                return true;
            }
            let _ = drop
                .reply
                .send(Err("接收超时，请确认来源在线后重新拖出".into()));
            false
        });
    }

    pub(crate) fn route(
        &self,
        id: PayloadId,
        name: &str,
    ) -> Result<Option<StagedTableFiles>, TransportError> {
        self.route_reader(id, name, None)
    }

    pub(crate) fn route_reader(
        &self,
        id: PayloadId,
        name: &str,
        cancel: Option<tokio::sync::oneshot::Sender<()>>,
    ) -> Result<Option<StagedTableFiles>, TransportError> {
        let mut pending = self.pending.lock().expect("table drops");
        let Some(drop) = pending.get_mut(&id) else {
            return Ok(None);
        };
        if !drop.remaining.remove(name) {
            return Err(TransportError::Handshake("unexpected table file".into()));
        }
        if let Some(cancel) = cancel {
            drop.readers.retain(|reader| !reader.is_closed());
            drop.readers.push(cancel);
        }
        drop.in_flight += 1;
        drop.deadline = Instant::now() + Duration::from_secs(3600);
        Ok(Some(drop.dir.clone()))
    }

    pub(crate) fn finish(
        &self,
        id: PayloadId,
        dir: StagedTableFiles,
        result: &Result<ReceivedBulkPayload, TransportError>,
    ) {
        let mut pending = self.pending.lock().expect("table drops");
        let Some(drop) = pending.get_mut(&id) else {
            return;
        };
        if !Arc::ptr_eq(&dir, &drop.dir) {
            return;
        }
        let response = match result {
            Ok(ReceivedBulkPayload::ShelfFile {
                relative_path,
                bytes_transferred,
                ..
            }) if id.is_private_files()
                && drop.sizes.get(relative_path) != Some(bytes_transferred) =>
            {
                Err("文件大小已变化，请重新复制".to_owned())
            }
            Ok(ReceivedBulkPayload::ShelfFile { .. }) => {
                drop.in_flight -= 1;
                if drop.in_flight == 0 {
                    drop.deadline = Instant::now() + IDLE_TIMEOUT;
                }
                if drop.in_flight != 0 || !drop.remaining.is_empty() {
                    return;
                }
                Ok(dir)
            }
            Err(e) => Err(e.to_string()),
            Ok(_) => Err("收到的文件类型不符".into()),
        };
        if let Some(request) = pending.remove(&id) {
            let Pending { reply, dir, .. } = request;
            std::mem::drop(dir);
            let _ = reply.send(response);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use unbezel_proto::FileEntry;

    #[test]
    fn cancelling_clipboard_stops_live_bulk_readers_and_rejects_late_files() {
        let drops = TableDrops::default();
        let id = PayloadId::clipboard_files(12);
        let files = SharedTableKind::Files {
            entries: ["a", "b", "c"]
                .into_iter()
                .map(|name| FileEntry {
                    relative_path: name.into(),
                    is_dir: false,
                    size_bytes: 1,
                })
                .collect(),
        };
        let (reply, result) = std::sync::mpsc::channel();
        drops.begin(id, &files, reply).unwrap();
        let (a, mut first) = tokio::sync::oneshot::channel();
        let (b, mut second) = tokio::sync::oneshot::channel();
        let temp = drops.route_reader(id, "a", Some(a)).unwrap().unwrap();
        let path = temp.path().to_owned();
        drops.route_reader(id, "b", Some(b)).unwrap().unwrap();
        drops.fail(id, "cancelled".into());
        first.try_recv().unwrap();
        second.try_recv().unwrap();
        assert!(result.try_recv().unwrap().is_err());
        assert!(drops.route(id, "c").unwrap().is_none());
        drop(temp);
        assert!(!path.exists());
    }

    #[test]
    fn drop_routes_only_expected_files_and_releases_staging_on_timeout() {
        let drops = TableDrops::default();
        let id = PayloadId(42);
        let files = SharedTableKind::Files {
            entries: vec![FileEntry {
                relative_path: "docs/a".into(),
                size_bytes: 1,
                is_dir: false,
            }],
        };
        let (reply, received) = std::sync::mpsc::channel();
        drops.begin(id, &files, reply.clone()).unwrap();
        assert!(drops.begin(id, &files, reply).is_err());
        assert!(drops.route(PayloadId(43), "docs/a").unwrap().is_none());
        assert!(drops.route(id, "unlisted").is_err());
        let dir = drops.route(id, "docs/a").unwrap().unwrap();
        assert!(drops.route(id, "docs/a").is_err());
        let path = dir.path().to_owned();
        drop(dir);
        drops.sweep(Instant::now() + Duration::from_secs(3601));
        assert!(received.try_recv().unwrap().is_err());
        assert!(!path.exists());
    }
}
