//! Native file copies advertise only a bounded relative manifest. A native
//! provider asks the owning hub for one private, verified download per copy.
use super::{
    Arc, ControlMessage, DeskHubRuntime, DeviceId, DeviceMode, DropReply, Duration, EngineInput,
    FileEntry, HashSet, HubNotification, MAX_TABLE_DEPTH, MAX_TABLE_FILES, OnceLock, PathBuf,
    PayloadId, PayloadKind, PayloadOffer, PeerWireEvent, SharedTableKind, collect_transfer_files,
};
use unbezel_proto::PeerRelation;
use unbezel_transport::sanitize_relative_path;

pub(super) const PROBE: &str = "__unbezel_cap_clip_files_v1__";
pub(super) use unbezel_proto::payload::FILE_CLIPBOARD_MIME as MIME;
pub(super) const UNAVAILABLE: &str = "application/x-unbezel-files-unavailable";
pub(super) fn unavailable(offer_id: PayloadId) -> ControlMessage {
    ControlMessage::ClipboardFetchRequest {
        offer_id,
        mime_type: UNAVAILABLE.into(),
    }
}

#[derive(Default)]
pub(super) struct State {
    sampling: bool,
    sequence: Option<u64>,
    // A new connection must first observe a baseline. No offline clipboard replay.
    ready: HashSet<u64>,
    local: Option<Local>,
    remote: Option<(DeviceId, u64, PayloadId)>,
}

impl State {
    pub(super) fn has_remote(&self) -> bool {
        self.remote.is_some()
    }
}
struct Local {
    sequence: u64,
    id: PayloadId,
    recipients: HashSet<u64>,
    files: Vec<(String, PathBuf)>,
}

pub(super) enum Event {
    Sample {
        epoch: u64,
        recipients: HashSet<u64>,
        sequence: Option<u64>,
        batch: Result<Option<super::FileBatch>, String>,
    },
    Cancel {
        source: DeviceId,
        generation: u64,
        id: PayloadId,
        meter: Arc<crate::TableMeter>,
    },
    Paste {
        source: DeviceId,
        generation: u64,
        id: PayloadId,
        meter: Arc<crate::TableMeter>,
        reply: DropReply,
    },
}

pub(super) fn validate(entries: &[FileEntry], total: u64) -> Option<Vec<(PathBuf, bool)>> {
    if entries.is_empty() || entries.len() > MAX_TABLE_FILES {
        return None;
    }
    let mut paths = Vec::with_capacity(entries.len());
    let mut seen = HashSet::new();
    let mut dirs = HashSet::new();
    let mut size = 0u64;
    for e in entries {
        let name = &e.relative_path;
        let path = sanitize_relative_path(name).ok()?;
        if path.to_string_lossy().replace('\\', "/") != *name
            || path.components().count() > MAX_TABLE_DEPTH + 1
            || !seen.insert(name.to_lowercase())
            || (e.is_dir && e.size_bytes != 0)
            || name
                .rsplit_once('/')
                .is_some_and(|(parent, _)| !dirs.contains(parent))
        {
            return None;
        }
        if e.is_dir {
            dirs.insert(name.as_str());
        }
        paths.push((path, e.is_dir));
        size = size.checked_add(e.size_bytes)?;
    }
    (size == total).then_some(paths)
}

impl DeskHubRuntime {
    pub(super) fn file_clipboard_allowed(&self, id: &DeviceId) -> bool {
        self.config.file_clipboard
            && self.config.device_mode == DeviceMode::Personal
            && self.config.auto_materialize_clipboard_max_bytes > 0
            && self.peers.get(id).is_some_and(|p| {
                p.supports_file_clipboard
                    && !p.session.table_only()
                    && !p.session.is_closed()
                    && (p.session.personal_link().is_some() || self.peer_policies.contains_key(id))
            })
            && self.effective_peer_policy(id).relation == PeerRelation::Personal
            && self.effective_peer_policy(id).allows_clipboard_auto_sync()
    }

    pub(super) fn revoke_file_clipboard(&mut self, id: Option<&DeviceId>) {
        let state = &mut self.file_clipboard;
        if let Some(id) = id {
            if let Some(peer) = self.peers.get(id) {
                state.ready.remove(&peer.conn_gen);
                if let Some(local) = &mut state.local {
                    local.recipients.remove(&peer.conn_gen);
                }
            }
        } else {
            state.ready.clear();
            state.local = None;
        }
        if state
            .remote
            .as_ref()
            .is_some_and(|(source, _, _)| id.is_none_or(|i| source == i))
            && let Some((source, generation, payload)) = state.remote.take()
            && let Some(peer) = self.peers.get(&source)
            && peer.conn_gen == generation
        {
            peer.table_drops
                .fail(payload, "文件剪贴板授权已失效".into());
        }
    }

    pub(super) fn poll_file_clipboard(&mut self) {
        if self.file_clipboard.sampling {
            return;
        }
        let recipients: HashSet<_> = self
            .peers
            .iter()
            .filter(|(id, _)| self.file_clipboard_allowed(id))
            .map(|(_, p)| p.conn_gen)
            .collect();
        if recipients.is_empty() {
            self.file_clipboard.ready.clear();
            return;
        }
        let previous = self.file_clipboard.sequence;
        let can_publish = !self.file_clipboard.ready.is_disjoint(&recipients);
        self.file_clipboard.sampling = true;
        let epoch = self.clipboard_write_epoch;
        let cb = self.clipboard.clone();
        let tx = self.wire_tx.clone();
        tokio::spawn(async move {
            let result = tokio::task::spawn_blocking(move || {
                let sequence = cb.file_clipboard_sequence()?;
                let paths = if can_publish && previous != Some(sequence) {
                    cb.read_local_files().ok()?
                } else {
                    Vec::new()
                };
                (cb.file_clipboard_sequence() == Some(sequence)).then_some((sequence, paths))
            })
            .await
            .ok()
            .flatten();
            let (sequence, batch) = if let Some((seq, paths)) = result {
                let batch = if paths.is_empty() {
                    Ok(None)
                } else {
                    collect_transfer_files(&paths, true).await.map(Some)
                };
                (Some(seq), batch)
            } else {
                (None, Ok(None))
            };
            let _ = tx.send(PeerWireEvent::FileClipboard(Event::Sample {
                epoch,
                recipients,
                sequence,
                batch,
            }));
        });
    }

    pub(super) fn handle_file_clipboard(&mut self, event: Event) {
        match event {
            Event::Sample {
                epoch,
                mut recipients,
                sequence,
                batch,
            } => {
                self.file_clipboard.sampling = false;
                let Some(sequence) = sequence else {
                    return;
                };
                if epoch != self.clipboard_write_epoch {
                    return;
                }
                recipients.retain(|generation| {
                    self.peers
                        .iter()
                        .any(|(id, p)| p.conn_gen == *generation && self.file_clipboard_allowed(id))
                });
                let previous =
                    std::mem::replace(&mut self.file_clipboard.ready, recipients.clone());
                recipients.retain(|g| previous.contains(g));
                if Some(sequence) == self.file_clipboard.sequence {
                    return;
                }
                self.file_clipboard.sequence = Some(sequence);
                if self.local_clipboard_os_seq_baselined {
                    self.local_clipboard_observed_file_seq = Some(sequence);
                } else if let Some(prev) = self.local_clipboard_observed_file_seq {
                    if prev != sequence {
                        self.local_clipboard_observed_file_seq = Some(sequence);
                        self.local_clipboard_changed_at = Some(std::time::Instant::now());
                    }
                } else {
                    self.local_clipboard_observed_file_seq = Some(sequence);
                }
                self.file_clipboard.local = None;
                let (entries, files) = match batch {
                    Ok(Some(batch)) => batch,
                    Ok(None) => return,
                    Err(error) => {
                        let _ = self.notify_tx.send(HubNotification::Warning(error));
                        return;
                    }
                };
                if self.clipboard.file_clipboard_sequence() != Some(sequence) {
                    return;
                }
                let targets: Vec<_> = self
                    .peers
                    .iter()
                    .filter(|(id, p)| {
                        recipients.contains(&p.conn_gen) && self.file_clipboard_allowed(id)
                    })
                    .map(|(id, _)| id.clone())
                    .collect();
                if targets.is_empty() {
                    return;
                }
                let offer = self
                    .engine
                    .clipboard_mut()
                    .publish_files(self.local_device.id.clone(), entries);
                self.pending_inline_clipboard = None;
                self.last_clipboard_offer = None;
                self.file_clipboard.remote = None;
                self.file_clipboard.local = Some(Local {
                    sequence,
                    id: offer.id,
                    recipients,
                    files,
                });
                for id in targets {
                    let _ =
                        self.enqueue_control(&id, ControlMessage::ClipboardOffer(offer.clone()));
                }
            }
            Event::Cancel {
                source,
                generation,
                id,
                meter,
            } => {
                self.cancel_paste(&source, generation, id, &meter);
            }
            Event::Paste {
                source,
                generation,
                id,
                meter,
                reply,
            } => {
                if let Err(error) =
                    self.request_files(&source, generation, id, &meter, reply.clone())
                {
                    let _ = reply.send(Err(error));
                }
            }
        }
    }

    fn cancel_paste(
        &self,
        source: &DeviceId,
        generation: u64,
        id: PayloadId,
        meter: &Arc<crate::TableMeter>,
    ) {
        if let Some(peer) = self.peers.get(source)
            && peer.conn_gen == generation
            && peer
                .table_drops
                .meter(id)
                .is_some_and(|current| Arc::ptr_eq(&current, meter))
        {
            peer.table_drops.fail(id, "已取消粘贴".into());
        }
    }

    fn request_files(
        &self,
        source: &DeviceId,
        generation: u64,
        id: PayloadId,
        meter: &Arc<crate::TableMeter>,
        reply: DropReply,
    ) -> Result<(), String> {
        let stale = "文件剪贴板已失效，请重新复制";
        let peer = self.peers.get(source).ok_or(stale)?;
        if !self.file_clipboard_allowed(source)
            || peer.conn_gen != generation
            || self.file_clipboard.remote.as_ref() != Some(&(source.clone(), generation, id))
        {
            return Err(stale.into());
        }
        let offer = self
            .engine
            .clipboard()
            .active_offer()
            .filter(|o| o.source == *source && o.id == id)
            .ok_or(stale)?;
        let PayloadKind::Files { entries } = &offer.kind else {
            return Err(stale.into());
        };
        peer.table_drops.begin(
            id,
            &SharedTableKind::Files {
                entries: entries.clone(),
            },
            reply,
        )?;
        peer.table_drops.track(id, meter);
        if entries.iter().any(|e| !e.is_dir)
            && let Err(err) = self.enqueue_control(
                source,
                ControlMessage::ClipboardFetchRequest {
                    offer_id: id,
                    mime_type: MIME.to_owned(),
                },
            )
        {
            peer.table_drops.fail(id, err);
        }
        Ok(())
    }

    pub(super) fn receive_file_clipboard(
        &mut self,
        source: &DeviceId,
        generation: u64,
        offer: PayloadOffer,
    ) {
        if !self.file_clipboard_allowed(source) || !offer.id.is_clipboard_files() {
            return;
        }
        let PayloadKind::Files { entries } = &offer.kind else {
            return;
        };
        let Some(paths) = validate(entries, offer.total_bytes) else {
            return;
        };
        let id = offer.id;
        let tx = self.wire_tx.clone();
        let peer = source.clone();
        let progress = Arc::new(crate::FilePasteProgress {
            total: offer.total_bytes,
            meter: Arc::default(),
            outcome: Arc::default(),
        });
        let outcome = progress.outcome.clone();
        let cache = OnceLock::new();
        let notify = self.notify_tx.clone();
        let prepare: unbezel_platform::PrepareDroppedFile = Arc::new(move |path| {
            let result: &Result<crate::table_drop::StagedTableFiles, String> =
                cache.get_or_init(|| {
                    let _ = notify.send(HubNotification::FilePasteStarted(progress.clone()));
                    let (reply, rx) = std::sync::mpsc::channel();
                    tx.send(PeerWireEvent::FileClipboard(Event::Paste {
                        source: peer.clone(),
                        generation,
                        id,
                        meter: progress.meter.clone(),
                        reply,
                    }))
                    .map_err(|_| "来源已断开".to_owned())?;
                    let deadline = std::time::Instant::now() + Duration::from_secs(3600);
                    let result = loop {
                        if progress.outcome.cancelled() || std::time::Instant::now() >= deadline {
                            let _ = tx.send(PeerWireEvent::FileClipboard(Event::Cancel {
                                source: peer.clone(),
                                generation,
                                id,
                                meter: progress.meter.clone(),
                            }));
                            if progress.outcome.cancelled() {
                                return Err("已取消粘贴".into());
                            }
                            break Err("文件接收超时".into());
                        }
                        match rx.recv_timeout(Duration::from_millis(100)) {
                            Ok(result) => break result,
                            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                                break Err("来源已断开".into());
                            }
                        }
                    };
                    if let Err(error) = &result {
                        let _ =
                            notify.send(HubNotification::Warning(format!("无法粘贴文件：{error}")));
                    }
                    result
                });
            result
                .as_ref()
                .map(|dir| dir.path().join(path))
                .map_err(Clone::clone)
        });
        self.begin_local_clipboard_write();
        if let Err(e) = self
            .clipboard
            .clone()
            .install_tracked_file_clipboard(&paths, prepare, outcome)
        {
            let _ = self.notify_tx.send(HubNotification::Warning(e.to_string()));
            return;
        }
        self.pending_inline_clipboard = None;
        self.last_materialized_clipboard = None;
        self.last_clipboard_offer = None;
        self.file_clipboard.local = None;
        self.file_clipboard.remote = Some((source.clone(), generation, id));
        let _ = self
            .notify_tx
            .send(HubNotification::ClipboardOfferReceived(offer.clone()));
        self.dispatch_engine(EngineInput::RemoteClipboardOffer(offer));
    }

    pub(super) fn serve_file_clipboard(&self, peer: &DeviceId, generation: u64, id: PayloadId) {
        if !id.is_clipboard_files() {
            return;
        }
        let Some(local) = &self.file_clipboard.local else {
            let _ = self.enqueue_control(peer, unavailable(id));
            return;
        };
        if local.id != id
            || !local.recipients.contains(&generation)
            || !self.file_clipboard_allowed(peer)
            || self.clipboard.file_clipboard_sequence() != Some(local.sequence)
            || self
                .engine
                .clipboard()
                .active_offer()
                .is_none_or(|o| o.id != id || o.source != self.local_device.id)
        {
            let _ = self.enqueue_control(peer, unavailable(id));
            return;
        }
        self.send_file_batch(peer, id, local.files.clone());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_list_requires_safe_unique_parents_and_consistent_sizes() {
        let dir = FileEntry {
            relative_path: "docs".into(),
            is_dir: true,
            size_bytes: 0,
        };
        let file = FileEntry {
            relative_path: "docs/a".into(),
            is_dir: false,
            size_bytes: 3,
        };
        assert!(validate(&[dir.clone(), file.clone()], 3).is_some());
        assert!(validate(std::slice::from_ref(&file), 3).is_none());
        assert!(validate(&[dir.clone(), file.clone()], 4).is_none());
        for path in [
            "../a",
            "docs/../a",
            "/tmp/f",
            "C:/a",
            "docs\\a",
            "docs/./a",
            "docs/A",
        ] {
            let extra = FileEntry {
                relative_path: path.into(),
                ..file.clone()
            };
            assert!(
                validate(&[dir.clone(), file.clone(), extra], 6).is_none(),
                "{path}"
            );
        }
    }
}
