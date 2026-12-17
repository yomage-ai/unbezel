use serde::{Deserialize, Serialize};

use crate::{device::DeviceId, focus::Edge};

/// Monotonic identifier for a spatial payload (clipboard offer or edge-dropped file bundle).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct PayloadId(pub u64);

/// File or directory entry carried inside a spatial payload.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileEntry {
    pub relative_path: String,
    pub size_bytes: u64,
    pub is_dir: bool,
}

/// Semantic kind of a spatial payload.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum PayloadKind {
    Clipboard { mime_types: Vec<String> },
    Files { entries: Vec<FileEntry> },
    TextSnippet { preview: String, byte_len: u64 },
}

/// Lightweight metadata advertisement broadcast before transferring actual bytes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PayloadOffer {
    pub id: PayloadId,
    pub source: DeviceId,
    pub generation: u64,
    pub kind: PayloadKind,
    pub total_bytes: u64,
    /// When true, bytes are pulled on demand (delayed rendering) instead of eagerly pushed.
    pub lazy: bool,
}

/// Item parked on the shared screen-edge Spatial Shelf.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShelfItem {
    pub offer: PayloadOffer,
    pub parked_at_ms: u64,
    pub origin_edge: Edge,
}
