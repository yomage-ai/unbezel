use unbezel_proto::{DeviceId, Edge, FileEntry, PayloadId, PayloadKind, PayloadOffer, ShelfItem};

/// Coordinates lazy (delayed-rendering) universal clipboard offers across devices.
#[derive(Debug, Clone)]
pub struct ClipboardCoordinator {
    next_id: u64,
    generation: u64,
    active_offer: Option<PayloadOffer>,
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

    /// Accepts a remote clipboard offer if it supersedes the current generation.
    /// Returns `false` if stale or an echo of the currently active offer.
    pub fn accept_remote(&mut self, offer: PayloadOffer) -> bool {
        if let Some(current) = &self.active_offer
            && (offer.generation < current.generation
                || (offer.generation == current.generation && offer.source == current.source))
        {
            return false;
        }
        self.generation = self.generation.max(offer.generation);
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
