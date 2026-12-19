use super::{
    ControlMessage, DeskHubRuntime, DeviceId, HubNotification, PayloadId, SharedTableItem,
    SharedTableKind, now_epoch_ms,
};
use unbezel_proto::{TableContent, TableMetadata};

// A v3 peer ignores sync requests for an unknown circle. Send the probe before
// the actual request on the same ordered stream, never a new enum tag to v3-only peers.
pub(super) const PROBE: &str = crate::META_PROBE;

impl DeskHubRuntime {
    pub(super) fn card_for(&self, source: &DeviceId, id: PayloadId) -> Option<&SharedTableItem> {
        if source == &self.local_device.id {
            self.local_table_items.get(&id).map(|entry| &entry.item)
        } else {
            self.remote_table_items.get(&(source.clone(), id))
        }
    }

    pub(super) fn send_table_metadata(&self, peer: &DeviceId, circle: &str) {
        if !self.peers.get(peer).is_some_and(|p| p.table_metadata)
            || !self.peer_shares_active_circle(peer, circle)
        {
            return;
        }
        for data in self.table_metadata.values() {
            if data.circle_id == circle
                && (data.source == self.local_device.id || data.source == *peer)
                && self.card_for(&data.source, data.id).is_some_and(|card| {
                    card.created_at_ms == data.created_at_ms && !card.is_expired(now_epoch_ms())
                })
            {
                let _ = self
                    .enqueue_control(peer, ControlMessage::TableMetadata(Box::new(data.clone())));
            }
        }
    }

    pub(super) fn apply_table_metadata(&mut self, sender: Option<&DeviceId>, data: TableMetadata) {
        if let Some(peer) = sender
            && (!self.peer_shares_active_circle(peer, &data.circle_id)
                || !self.peers.get(peer).is_some_and(|p| p.table_metadata))
        {
            return;
        }
        let Some(card) = self.card_for(&data.source, data.id) else {
            return;
        };
        if card.circle_id != data.circle_id
            || card.created_at_ms != data.created_at_ms
            || card.is_expired(now_epoch_ms())
        {
            return;
        }
        let local = &self.local_device.id;
        let author = sender.unwrap_or(local);
        let preview = matches!(data.content, TableContent::Preview { .. });
        let key = (data.source.clone(), data.id, preview);
        match &data.content {
            TableContent::Layout(layout) => {
                if layout.slot >= 256
                    || layout.position.is_some_and(|[x, y]| {
                        !(0.0..=1.0).contains(&x) || !(0.0..=256.0).contains(&y)
                    })
                    || (author != &data.source && &layout.editor != author)
                    || layout.revision > now_epoch_ms().saturating_add(86_400_000)
                {
                    return;
                }
                if let Some(prev) = self.table_metadata.get(&key)
                    && prev.created_at_ms == data.created_at_ms
                    && let TableContent::Layout(old) = &prev.content
                    && !layout.newer_than(old)
                {
                    return;
                }
            }
            TableContent::Preview {
                width,
                height,
                rgba,
            } => {
                if author != &data.source
                    || !matches!(card.kind, SharedTableKind::Files { .. })
                    || !(1..=192).contains(width)
                    || !(1..=192).contains(height)
                    || rgba.len() != (*width * *height * 4) as usize
                {
                    return;
                }
            }
        }
        if sender.is_some() {
            let _ = self
                .notify_tx
                .send(HubNotification::TableMetadata(data.clone()));
        }
        // The publisher relays accepted edits to members that cannot see each other.
        if sender.is_none() || data.source == *local {
            for (id, peer) in &self.peers {
                if peer.table_metadata
                    && Some(id) != sender
                    && self.peer_shares_active_circle(id, &data.circle_id)
                {
                    let _ = self
                        .enqueue_control(id, ControlMessage::TableMetadata(Box::new(data.clone())));
                }
            }
        }
        if !preview || sender.is_none() || self.table_metadata.len() < 384 {
            self.table_metadata.insert(key, data);
        }
    }

    pub(super) fn prune_table_metadata(&mut self) {
        let local = &self.local_device.id;
        self.table_metadata.retain(|(source, id, _), data| {
            let item = if source == local {
                self.local_table_items.get(id).map(|entry| &entry.item)
            } else {
                self.remote_table_items.get(&(source.clone(), *id))
            };
            item.is_some_and(|it| {
                it.created_at_ms == data.created_at_ms && it.circle_id == data.circle_id
            })
        });
    }
}
