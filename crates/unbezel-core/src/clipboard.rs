use unbezel_proto::{DeviceId, Edge, FileEntry, PayloadId, PayloadKind, PayloadOffer, ShelfItem};

/// Coordinates lazy (delayed-rendering) universal clipboard offers across devices.
#[derive(Debug, Clone)]
pub struct ClipboardCoordinator {
    next_id: u64,
    generation: u64,
    active_offer: Option<PayloadOffer>,
    received: std::collections::HashMap<DeviceId, u64>,
}

impl Default for ClipboardCoordinator {
    fn default() -> Self {
        Self::new()
    }
}

impl ClipboardCoordinator {
    pub fn new() -> Self {
        Self {
            next_id: 1,
            generation: 0,
            active_offer: None,
            received: std::collections::HashMap::new(),
        }
    }

    pub fn active_offer(&self) -> Option<&PayloadOffer> {
        self.active_offer.as_ref()
    }

    /// Publishes a local clipboard change as a lightweight lazy metadata offer.
    pub fn publish_local(
        &mut self,
        source: DeviceId,
        mime_types: Vec<String>,
        total_bytes: u64,
    ) -> PayloadOffer {
        let id = PayloadId(self.next_id);
        self.next_id += 1;
        self.generation += 1;
        let offer = PayloadOffer {
            id,
            source,
            generation: self.generation,
            kind: PayloadKind::Clipboard { mime_types },
            total_bytes,
            lazy: true,
        };
        self.active_offer = Some(offer.clone());
        offer
    }

    /// Keep text and files on a single freshness timeline. File streams use a
    /// separate ID range from ordinary shelf and table items on the bulk lane.
    pub fn publish_files(&mut self, source: DeviceId, entries: Vec<FileEntry>) -> PayloadOffer {
        let mut offer = self.publish_local(
            source,
            Vec::new(),
            entries.iter().map(|e| e.size_bytes).sum(),
        );
        offer.id = PayloadId::clipboard_files(offer.id.0);
        offer.kind = PayloadKind::Files { entries };
        self.active_offer = Some(offer.clone());
        offer
    }

    /// Independent sources can legitimately have very different counters.
    pub fn is_fresh(&self, offer: &PayloadOffer) -> bool {
        self.received
            .get(&offer.source)
            .is_none_or(|last| offer.generation > *last)
    }

    pub fn forget_source(&mut self, source: &DeviceId) {
        self.received.remove(source);
        if self
            .active_offer
            .as_ref()
            .is_some_and(|o| o.source == *source)
        {
            self.active_offer = None;
        }
    }

    pub fn accept_remote(&mut self, offer: PayloadOffer) -> bool {
        if !self.is_fresh(&offer) {
            return false;
        }
        self.received.insert(offer.source.clone(), offer.generation);
        self.active_offer = Some(offer);
        true
    }

    /// Resolves an on-demand paste request into a fetch descriptor if a remote offer matches.
    pub fn resolve_paste<'a>(
        &'a self,
        requester: &DeviceId,
        mime_type: &str,
    ) -> Option<&'a PayloadOffer> {
        let offer = self.active_offer.as_ref()?;
        if offer.source == *requester {
            return None;
        }
        match &offer.kind {
            PayloadKind::Clipboard { mime_types } => {
                if mime_types.iter().any(|m| m == mime_type) {
                    Some(offer)
                } else {
                    None
                }
            }
            _ => None,
        }
    }
}

/// Shared screen-edge staging tray ("Spatial Shelf") for drag-and-drop file relays.
#[derive(Debug, Clone)]
pub struct SpatialShelf {
    next_id: u64,
    max_items: usize,
    items: Vec<ShelfItem>,
}

impl Default for SpatialShelf {
    fn default() -> Self {
        Self::new(32)
    }
}

impl SpatialShelf {
    pub fn new(max_items: usize) -> Self {
        Self {
            next_id: 1_000_000,
            max_items: max_items.max(1),
            items: Vec::new(),
        }
    }

    pub fn items(&self) -> &[ShelfItem] {
        &self.items
    }

    pub fn park_files(
        &mut self,
        source: DeviceId,
        origin_edge: Edge,
        entries: Vec<FileEntry>,
        now_ms: u64,
    ) -> ShelfItem {
        let total_bytes = entries.iter().map(|e| e.size_bytes).sum();
        let id = PayloadId(self.next_id);
        self.next_id += 1;
        let offer = PayloadOffer {
            id,
            source,
            generation: id.0,
            kind: PayloadKind::Files { entries },
            total_bytes,
            lazy: true,
        };
        let item = ShelfItem {
            offer,
            parked_at_ms: now_ms,
            origin_edge,
        };
        if self.items.len() >= self.max_items {
            self.items.remove(0);
        }
        self.items.push(item.clone());
        item
    }

    pub fn take(&mut self, payload_id: PayloadId) -> Option<ShelfItem> {
        let idx = self.items.iter().position(|i| i.offer.id == payload_id)?;
        Some(self.items.remove(idx))
    }

    pub fn clear(&mut self) -> usize {
        let count = self.items.len();
        self.items.clear();
        count
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn independent_source_sequences_reject_replays_and_allow_restarts() {
        let mut receiver = ClipboardCoordinator::new();
        let mut a = ClipboardCoordinator::new();
        let mut b = ClipboardCoordinator::new();
        let publish = |sender: &mut ClipboardCoordinator, name: &str| {
            sender.publish_local(name.into(), vec!["text/plain".to_owned()], 1)
        };
        let old = publish(&mut a, "a");
        let latest = publish(&mut a, "a");
        let first_b = publish(&mut b, "b");
        assert!(receiver.accept_remote(latest.clone()));
        assert!(receiver.accept_remote(first_b));
        assert!(!receiver.accept_remote(old.clone()));
        assert!(!receiver.accept_remote(latest));
        receiver.forget_source(&"a".into());
        assert!(receiver.accept_remote(old));
    }
}
