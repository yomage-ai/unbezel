use super::{BackendState, DeviceId, HubCommand, SharedTableItem, UiPushEvent, now_epoch_ms};
use std::{
    sync::{Arc, atomic::Ordering},
    time::{Duration, Instant},
};
use unbezel_proto::{TableContent, TableLayout, TableMetadata};

pub(super) fn key(item: &SharedTableItem) -> String {
    format!("{}:{}", item.source, item.id.0)
}

pub(super) fn layout_key(item: &SharedTableItem) -> String {
    format!("{}:{}", key(item), item.created_at_ms)
}

impl BackendState {
    pub(super) fn ensure_layout(&mut self, item: &SharedTableItem) {
        if self.config.table_layouts.len() > 256 {
            let active: std::collections::HashSet<_> =
                self.shared_table_items.iter().map(layout_key).collect();
            self.config
                .table_layouts
                .retain(|key, _| active.contains(key));
        }
        let layout_id = layout_key(item);
        if self.config.table_layouts.contains_key(&layout_id) {
            return;
        }
        // Reserve a permanent slot instead of indexing into the filtered list every frame.
        let mut occupied = [false; 256];
        for other in &self.shared_table_items {
            if other.circle_id == item.circle_id
                && let Some(layout) = self.config.table_layouts.get(&layout_key(other))
                && let Some(used) = occupied.get_mut(layout.slot as usize)
            {
                *used = true;
            }
        }
        let slot = occupied.iter().position(|used| !used).unwrap_or(0) as u32;
        let position = self.config.table_item_positions.remove(&key(item));
        // Peers without a published placement use a local fallback until the owner syncs.
        let revision = if item.source == self.local_device.id {
            item.created_at_ms
        } else {
            0
        };
        self.config.table_layouts.insert(
            layout_id,
            TableLayout {
                slot,
                position,
                revision,
                editor: item.source.clone(),
            },
        );
    }

    pub(super) fn edit_layout(
        &mut self,
        item: &SharedTableItem,
        position: Option<[f32; 2]>,
        slot: Option<u32>,
    ) {
        self.ensure_layout(item);
        let next = self
            .config
            .table_layouts
            .values()
            .map(|l| l.revision)
            .max()
            .unwrap_or(0)
            .saturating_add(1);
        if let Some(layout) = self.config.table_layouts.get_mut(&layout_key(item)) {
            layout.revision = now_epoch_ms().max(next);
            layout.editor = self.local_device.id.clone();
            layout.position = position;
            if let Some(slot) = slot {
                layout.slot = slot;
            }
            if let Some(hub) = &self.hub_client {
                let _ = hub.send(HubCommand::TableMetadata(
                    item.metadata(TableContent::Layout(layout.clone())),
                ));
            }
        }
    }

    pub(super) fn apply_metadata(&mut self, data: TableMetadata) {
        let Some(item) = self.shared_table_items.iter().find(|it| {
            it.source == data.source
                && it.id == data.id
                && it.circle_id == data.circle_id
                && it.created_at_ms == data.created_at_ms
        }) else {
            return;
        };
        match data.content {
            TableContent::Preview {
                width,
                height,
                rgba,
            } => {
                let _ = self.proxy.send_event(UiPushEvent::TableThumbnail {
                    key: key(item),
                    index: 0,
                    width,
                    height,
                    rgba,
                });
            }
            TableContent::Layout(layout) => {
                let id = layout_key(item);
                if self
                    .config
                    .table_layouts
                    .get(&id)
                    .is_none_or(|prev| layout.newer_than(prev))
                {
                    self.config.table_layouts.insert(id, layout);
                    let _ = self.persist_config();
                    self.push_state();
                }
            }
        }
    }

    pub(super) fn remove_card(
        &mut self,
        source: &DeviceId,
        circle: &str,
        id: unbezel_proto::PayloadId,
    ) {
        self.shared_table_items.retain(|it| {
            let remove = it.source == *source && it.circle_id == circle && it.id == id;
            if remove {
                self.config.table_layouts.remove(&layout_key(it));
                self.config.table_item_positions.remove(&key(it));
                self.table_saved_paths
                    .remove(&(it.source.clone(), it.id, it.created_at_ms));
            }
            !remove
        });
        if source == &self.local_device.id {
            self.config
                .local_table_items
                .retain(|t| t.item.id != id || t.item.circle_id != circle);
        }
    }
}

impl BackendState {
    // A restart loses the in-memory outbound targets. Rediscovery can restore an
    // existing relationship, but can never enroll a new peer or grant a new circle.
    pub(super) fn restore_circle_connections(&mut self) {
        for card in self.discovered.values() {
            let fp = card.fingerprint.to_ascii_uppercase();
            if self.personal.has_code(&fp)
                || self.reconnect_targets.contains_key(&card.id)
                || self.paused_peers.contains(&card.id)
                || self.peer_fingerprints.contains_key(&card.id)
                || self.config.revoked_fingerprints.contains(&fp)
                || !self.config.trusted_fingerprints.contains_key(&fp)
                || self
                    .config
                    .peer_profiles
                    .get(&fp)
                    .is_none_or(|p| p.device_id != card.id)
                || card.protocol_version != super::PROTOCOL_VERSION
            {
                continue;
            }
            let policy = self.effective_policy_for_fp(&fp);
            if !policy.shared_table || policy.circle_ids.is_empty() {
                continue;
            }
            let Ok(addr) = card.addr.parse() else {
                continue;
            };
            self.reconnect_targets.insert(
                card.id.clone(),
                super::ReconnectTarget {
                    device_id: card.id.clone(),
                    addr,
                    candidate_addrs: card.addrs.iter().filter_map(|a| a.parse().ok()).collect(),
                    expected_fingerprint: Some(fp),
                    remember_trust: false,
                    attempt: 0,
                    next_retry_at: tokio::time::Instant::now(),
                    in_flight: false,
                },
            );
        }
    }
}

pub(super) struct Transfer {
    pub(super) meter: Arc<unbezel_runtime::TableMeter>,
    files: usize,
    total: u64,
    sample: (Instant, u64),
    last_activity: Instant,
    finished: Option<Instant>,
    pub(super) label: String,
    pub(super) fraction: f32,
}

impl Transfer {
    fn sample(&mut self, now: Instant) {
        let completed = self.meter.completed.load(Ordering::Acquire);
        let bytes = self.meter.bytes.load(Ordering::Relaxed);
        let delta = bytes.saturating_sub(self.sample.1);
        if delta > 0 {
            self.last_activity = now;
        }
        let rate = |n: u64, elapsed: Duration| {
            let elapsed = elapsed.as_secs_f64();
            if elapsed > 0.0 && n > 0 {
                format!(" · {}/s", super::format_bytes((n as f64 / elapsed) as u64))
            } else {
                String::new()
            }
        };
        if self.meter.failed.load(Ordering::Acquire)
            || now.duration_since(self.last_activity) > Duration::from_secs(60)
        {
            self.label = "接收失败 · 可重试".into();
            self.finished = Some(now);
            self.fraction = 0.0;
        } else if completed >= self.files {
            self.label = format!(
                "已接收{}",
                rate(
                    bytes,
                    Duration::from_micros(self.meter.elapsed_micros.load(Ordering::Relaxed))
                )
            );
            self.finished = Some(now);
            self.fraction = 1.0;
        } else {
            self.fraction = if self.total == 0 {
                0.0
            } else {
                (bytes as f32 / self.total as f32).min(0.99)
            };
            self.label = format!(
                "{:.0}%{}",
                self.fraction * 100.0,
                rate(
                    delta,
                    now.saturating_duration_since(
                        self.sample
                            .0
                            .max(self.meter.started.get().copied().unwrap_or(self.sample.0))
                    )
                )
            );
        }
        self.sample = (now, bytes);
    }
}

impl BackendState {
    pub(super) fn track_table_receive(&mut self, item: &SharedTableItem) -> bool {
        let k = layout_key(item);
        if self
            .table_transfers
            .get(&k)
            .is_some_and(|t| t.finished.is_none())
        {
            return false;
        }
        let meter = Arc::new(unbezel_runtime::TableMeter::default());
        let Some(hub) = &self.hub_client else {
            return false;
        };
        if hub
            .send(HubCommand::TrackTableTransfer {
                from: item.source.clone(),
                id: item.id,
                meter: meter.clone(),
            })
            .is_err()
        {
            return false;
        }
        let now = Instant::now();
        self.table_transfers.insert(
            k,
            Transfer {
                meter,
                files: item.file_count(),
                total: item.total_bytes,
                sample: (now, 0),
                last_activity: now,
                finished: None,
                label: "正在接收…".into(),
                fraction: 0.0,
            },
        );
        self.push_state();
        true
    }

    pub(super) fn sample_table_transfers(&mut self) {
        let now = Instant::now();
        let mut changed = self.tea.clear_transfer_labels(now);
        self.table_transfers.retain(|_, transfer| {
            if let Some(end) = transfer.finished {
                let keep = now.duration_since(end) < Duration::from_secs(6);
                changed |= !keep;
                return keep;
            }
            transfer.sample(now);
            changed = true;
            true
        });
        if changed {
            self.push_state();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transfer_uses_byte_deltas_and_waits_for_integrity_checks() {
        let start = Instant::now();
        let meter = Arc::new(unbezel_runtime::TableMeter::default());
        let mut transfer = Transfer {
            meter: meter.clone(),
            files: 2,
            total: 4096,
            sample: (start, 0),
            last_activity: start,
            finished: None,
            label: String::new(),
            fraction: 0.0,
        };
        meter.bytes.store(1024, Ordering::Relaxed);
        transfer.sample(start + Duration::from_millis(500));
        assert!(
            transfer.label.contains("25%")
                && transfer.label.contains(&super::super::format_bytes(2048))
        );
        meter.bytes.store(4096, Ordering::Relaxed);
        meter.completed.store(1, Ordering::Release);
        transfer.sample(start + Duration::from_secs(1));
        assert!(transfer.fraction < 1.0 && transfer.finished.is_none());
        meter.elapsed_micros.store(1_000_000, Ordering::Relaxed);
        meter.completed.store(2, Ordering::Release);
        transfer.sample(start + Duration::from_secs(2));
        assert!(
            transfer.label.contains("已接收")
                && transfer.label.contains(&super::super::format_bytes(4096))
        );
    }
}
