//! Phones have one authenticated connection. Recheck both ends of every relay against
//! the same active circle. No caller-provided path is ever read from the desktop.
use super::{
    ControlMessage, DeskHubRuntime, DeviceId, Duration, HashMap, HubNotification, Instant,
    LockRank, OrderedMutex, PathBuf, PayloadId, SharedTableItem, SharedTableKind, StagedTableEntry,
    now_epoch_ms,
};
use crate::table_drop::StagedTableFiles;
use std::sync::mpsc::{Receiver, TryRecvError};
use unbezel_proto::{MobileTable as Msg, TableContent};

type Card = (DeviceId, PayloadId, u64);
#[derive(Default)]
pub(super) struct Subscription {
    circles: Option<Vec<(String, String)>>,
    cards: HashMap<String, Vec<(Card, u64, bool)>>,
}
#[derive(Default)]
pub(super) struct Gateway {
    last: Option<Instant>,
    jobs: Vec<Job>,
    hosted: HashMap<PayloadId, StagedTableFiles>,
}
struct Job {
    peer: DeviceId,
    generation: u64,
    transfer: PayloadId,
    item: SharedTableItem,
    preview: Option<TableContent>,
    incoming: OrderedMutex<Receiver<Result<StagedTableFiles, String>>>,
}

impl DeskHubRuntime {
    fn mobile_send(&self, to: &DeviceId, msg: Msg) {
        let _ = self.enqueue_control(to, ControlMessage::MobileTable(Box::new(msg)));
    }
    pub(super) fn poll_mobile(&mut self) {
        if self
            .mobile
            .last
            .is_some_and(|t| t.elapsed() < Duration::from_millis(400))
        {
            return;
        }
        self.mobile.last = Some(Instant::now());
        self.mobile
            .hosted
            .retain(|id, _| self.local_table_items.contains_key(id));
        for mut job in std::mem::take(&mut self.mobile.jobs) {
            let result = job.incoming.get_mut().expect("mobile staging").try_recv();
            if self
                .peers
                .get(&job.peer)
                .is_none_or(|p| p.conn_gen != job.generation)
            {
                continue;
            }
            let error = match result {
                Err(TryRecvError::Empty) => {
                    self.mobile.jobs.push(job);
                    continue;
                }
                Ok(Ok(dir)) => match self.finish_mobile(&job, dir) {
                    Ok(true) => continue,
                    Ok(false) => None,
                    Err(e) => Some(e),
                },
                _ => Some("来源离线或传输失败，请重试".into()),
            };
            self.mobile_send(
                &job.peer,
                Msg::Result {
                    transfer: job.transfer,
                    error,
                },
            );
        }
        self.sync_mobile_catalogs();
    }

    fn sync_mobile_catalogs(&mut self) {
        let subscribers: Vec<_> = self
            .peers
            .iter()
            .filter(|(_, p)| p.mobile.is_some())
            .map(|(id, _)| id.clone())
            .collect();
        for id in subscribers {
            let mut sub = self.peers.get_mut(&id).unwrap().mobile.take().unwrap();
            let circles: Vec<_> = self
                .config
                .circle_ids
                .iter()
                .filter(|c| self.peer_shares_active_circle(&id, c))
                .map(|c| {
                    (
                        c.clone(),
                        self.config.circle_names.get(c).unwrap_or(c).clone(),
                    )
                })
                .collect();
            if sub.circles.as_ref() != Some(&circles) {
                self.mobile_send(&id, Msg::Directory(circles.clone()));
                sub.circles = Some(circles.clone());
                sub.cards.clear();
            }
            for (circle, _) in circles {
                let now = now_epoch_ms();
                let mut rows: Vec<_> = self
                    .local_table_items
                    .values()
                    .map(|e| &e.item)
                    .chain(self.remote_table_items.values().filter(|i| {
                        self.peers.contains_key(&i.source)
                            && self.peer_shares_active_circle(&i.source, &circle)
                    }))
                    .filter(|i| i.circle_id == circle && !i.is_expired(now))
                    .collect();
                rows.sort_by_key(|i| (std::cmp::Reverse(i.created_at_ms), &i.source, i.id));
                rows.truncate(64);
                let mut state = Vec::new();
                let mut changed = Vec::new();
                let old = sub.cards.get(&circle);
                for i in &rows {
                    let key = (i.source.clone(), i.id, i.created_at_ms);
                    let prev = old.and_then(|v| v.iter().find(|x| x.0 == key));
                    let mut stamp = (key, 0, false);
                    for preview in [false, true] {
                        if let Some(data) =
                            self.table_metadata.get(&(i.source.clone(), i.id, preview))
                            && data.created_at_ms == i.created_at_ms
                            && data.circle_id == circle
                        {
                            let dirty = match &data.content {
                                TableContent::Layout(layout) => {
                                    stamp.1 = layout.revision;
                                    prev.is_none_or(|p| p.1 != stamp.1)
                                }
                                TableContent::Preview { .. } => {
                                    stamp.2 = true;
                                    prev.is_none_or(|p| !p.2)
                                }
                            };
                            if dirty {
                                changed.push(data);
                            }
                        }
                    }
                    state.push(stamp);
                }
                if old.is_none_or(|o| o.iter().map(|s| &s.0).ne(state.iter().map(|s| &s.0))) {
                    self.mobile_send(
                        &id,
                        Msg::Snapshot {
                            circle: circle.clone(),
                            items: rows.into_iter().cloned().collect(),
                        },
                    );
                }
                for data in changed {
                    let _ = self.enqueue_control(
                        &id,
                        ControlMessage::TableMetadata(Box::new(data.clone())),
                    );
                }
                sub.cards.insert(circle, state);
            }
            self.peers.get_mut(&id).unwrap().mobile = Some(sub);
        }
    }

    pub(super) fn mobile_request(&mut self, peer: &DeviceId, req: Msg) {
        let Some(p) = self.peers.get(peer).filter(|p| p.mobile.is_some()) else {
            return;
        };
        let transfer = match &req {
            Msg::Get { transfer, .. } | Msg::Post { transfer, .. } => *transfer,
            _ => return,
        };
        let generation = p.conn_gen;
        if let Err(error) = self.start_mobile(peer, generation, transfer, req) {
            self.mobile_send(
                peer,
                Msg::Result {
                    transfer,
                    error: Some(error),
                },
            );
        }
    }

    fn start_mobile(
        &mut self,
        peer: &DeviceId,
        generation: u64,
        transfer: PayloadId,
        req: Msg,
    ) -> Result<(), String> {
        if self.mobile.jobs.len() >= 32 {
            return Err("传输繁忙，请稍后重试".into());
        }
        let (item, preview) = match req {
            Msg::Get {
                source,
                id,
                created,
                ..
            } => {
                let item = self
                    .card_for(&source, id)
                    .filter(|i| {
                        i.created_at_ms == created
                            && !i.is_expired(now_epoch_ms())
                            && self.peer_shares_active_circle(peer, &i.circle_id)
                    })
                    .ok_or("文件已撤回或无权限")?;
                if source == self.local_device.id {
                    let entry = &self.local_table_items[&id];
                    return self.send_mobile_files(
                        peer,
                        transfer,
                        entry.files.clone(),
                        self.mobile.hosted.get(&id).cloned(),
                    );
                }
                if &source == peer || !self.peer_shares_active_circle(&source, &item.circle_id) {
                    return Err("来源不可用".into());
                }
                (item.clone(), None)
            }
            Msg::Post {
                circle,
                kind,
                preview,
                ..
            } => {
                if !self.peer_shares_active_circle(peer, &circle) {
                    return Err("共享圈权限已变更".into());
                }
                if self.local_table_items.len() + self.mobile.jobs.len() >= 64 {
                    return Err("茶几已满".into());
                }
                let total = match &kind {
                    SharedTableKind::TextSnippet { text, .. } if text.len() <= 32768 => {
                        self.publish_table_text(&circle, text, None, None)?;
                        self.mobile_send(
                            peer,
                            Msg::Result {
                                transfer,
                                error: None,
                            },
                        );
                        return Ok(());
                    }
                    SharedTableKind::Files { entries }
                        if entries.len() == 1
                            && !entries[0].relative_path.contains(['/', '\\']) =>
                    {
                        entries[0].size_bytes
                    }
                    _ => return Err("文件名或内容无效".into()),
                };
                let item = SharedTableItem {
                    id: transfer,
                    circle_id: circle,
                    source: peer.clone(),
                    source_fingerprint: String::new(),
                    owner_label: self.peers[peer].session.remote_device().name.clone(),
                    note: None,
                    kind,
                    total_bytes: total,
                    created_at_ms: now_epoch_ms(),
                    expires_at_ms: None,
                };
                (
                    item,
                    preview.filter(|p| matches!(p, TableContent::Preview { .. })),
                )
            }
            _ => return Err("不支持的请求".into()),
        };
        self.stage_mobile(peer, generation, transfer, item, preview)
    }

    fn stage_mobile(
        &mut self,
        peer: &DeviceId,
        generation: u64,
        transfer: PayloadId,
        item: SharedTableItem,
        preview: Option<TableContent>,
    ) -> Result<(), String> {
        let source = self.peers.get(&item.source).ok_or("来源离线")?;
        let (tx, rx) = std::sync::mpsc::channel();
        source.table_drops.begin(item.id, &item.kind, tx)?;
        if let Err(e) = self.enqueue_control(
            &item.source,
            ControlMessage::TableItemTake {
                circle_id: item.circle_id.clone(),
                payload_id: item.id,
            },
        ) {
            source.table_drops.fail(item.id, e.clone());
            return Err(e);
        }
        self.mobile.jobs.push(Job {
            peer: peer.clone(),
            generation,
            transfer,
            item,
            preview,
            incoming: OrderedMutex::new(rx, LockRank::LEAF, "hub::mobile::Job::incoming"),
        });
        Ok(())
    }

    fn finish_mobile(&mut self, job: &Job, dir: StagedTableFiles) -> Result<bool, String> {
        let item = &job.item;
        if !self.peer_shares_active_circle(&job.peer, &item.circle_id)
            || !self.peer_shares_active_circle(&item.source, &item.circle_id)
        {
            return Err("共享圈权限已变更".into());
        }
        let SharedTableKind::Files { entries } = &item.kind else {
            return Err("文件无效".into());
        };
        let files = entries
            .iter()
            .map(|e| (e.relative_path.clone(), dir.path().join(&e.relative_path)))
            .collect();
        if job.peer != item.source {
            if self.card_for(&item.source, item.id) != Some(item) || item.is_expired(now_epoch_ms())
            {
                return Err("文件已失效".into());
            }
            self.send_mobile_files(&job.peer, job.transfer, files, Some(dir))?;
            return Ok(true);
        }
        if self.local_table_items.len() >= 64 {
            return Err("茶几已满".into());
        }
        let mut hosted = item.clone();
        hosted.source = self.local_device.id.clone();
        hosted
            .source_fingerprint
            .clone_from(&self.config.local_fingerprint);
        hosted.id = PayloadId(self.next_table_payload_id);
        self.next_table_payload_id += 1;
        hosted.created_at_ms = now_epoch_ms();
        for entry in entries {
            let path = dir.path().join(&entry.relative_path);
            if std::fs::metadata(&path).map_or(true, |m| m.len() != entry.size_bytes) {
                return Err("实际文件大小不符".into());
            }
        }
        self.mobile.hosted.insert(hosted.id, dir);
        let _ = self.notify_tx.send(HubNotification::MobileFilesHosted {
            item: hosted.clone(),
            files: files.clone(),
        });
        self.local_table_items.insert(
            hosted.id,
            StagedTableEntry {
                item: hosted.clone(),
                files,
            },
        );
        self.broadcast_table_control(
            &hosted.circle_id,
            &ControlMessage::TableItemPublished(Box::new(hosted.clone())),
        );
        let _ = self
            .notify_tx
            .send(HubNotification::TableItemAdded(hosted.clone()));
        if let Some(preview) = &job.preview {
            let meta = hosted.metadata(preview.clone());
            self.apply_table_metadata(None, meta.clone());
            if self
                .table_metadata
                .contains_key(&(hosted.source, hosted.id, true))
            {
                let _ = self.notify_tx.send(HubNotification::TableMetadata(meta));
            }
        }
        Ok(false)
    }

    fn send_mobile_files(
        &self,
        peer: &DeviceId,
        transfer: PayloadId,
        files: Vec<(String, PathBuf)>,
        staging: Option<StagedTableFiles>,
    ) -> Result<(), String> {
        if files.is_empty() {
            return Err("没有可下载的文件".into());
        }
        let p = &self.peers[peer];
        let session = p.session.clone();
        let tx = p.control.clone();
        let bulk_tx = self.flight.bulk_bytes_tx_counter();
        let active = self.active_shelf_sends.clone();
        let key = (peer.clone(), transfer);
        {
            let mut set = active.lock().expect("active sends");
            if set.len() >= 32 || !set.insert(key.clone()) {
                return Err("传输繁忙".into());
            }
        }
        tokio::spawn(async move {
            let _keep = staging;
            for (name, path) in files {
                if let Ok(summary) = session.send_shelf_file_bulk(transfer, name, &path).await {
                    bulk_tx.fetch_add(
                        summary.bytes_transferred,
                        std::sync::atomic::Ordering::Relaxed,
                    );
                } else {
                    let _ = tx.try_send(ControlMessage::MobileTable(Box::new(Msg::Result {
                        transfer,
                        error: Some("传输中断，请重试".into()),
                    })));
                    break;
                }
            }
            active.lock().expect("active sends").remove(&key);
        });
        Ok(())
    }
}
