use serde::{Deserialize, Serialize};

use crate::{device::DeviceId, focus::Edge};

/// Negotiated file-list request on the existing clipboard control channel.
pub const FILE_CLIPBOARD_MIME: &str = "application/x-unbezel-file-list";

/// Monotonic identifier for a spatial payload (clipboard offer or edge-dropped file bundle).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct PayloadId(pub u64);

impl PayloadId {
    /// Reserved prefix on the existing shelf bulk lane. Late clipboard data
    /// must never fall back to ordinary inbox delivery.
    pub const fn clipboard_files(sequence: u64) -> Self {
        Self(0xc1f1_0000_0000_0000 | (sequence & 0x0000_ffff_ffff_ffff))
    }

    pub const fn drag_files(sequence: u64) -> Self {
        Self(0xd1f1_0000_0000_0000 | (sequence & 0x0000_ffff_ffff_ffff))
    }

    pub const fn is_drag_files(self) -> bool {
        self.0 >> 48 == 0xd1f1
    }

    pub const fn is_private_files(self) -> bool {
        self.is_clipboard_files() || self.is_drag_files()
    }

    pub const fn is_clipboard_files(self) -> bool {
        self.0 >> 48 == 0xc1f1
    }
}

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

/// Compact inline text clipboard payload for instant 1-RTT delivery (e.g. SMS OTP codes).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InlineClipboard {
    pub id: PayloadId,
    pub source: DeviceId,
    pub generation: u64,
    pub text: String,
    /// When true, receivers mark the OS clipboard entry as transient/concealed so history tools skip it.
    pub sensitive: bool,
    /// Optional human-readable origin label (e.g. SMS sender tag such as `"招商银行"`).
    pub label: Option<String>,
}

/// A drag advertises a relative manifest. The source releases the contents
/// only after the user drops, and only to the same connection.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum FileDrag {
    Begin {
        id: PayloadId,
        entries: Vec<FileEntry>,
        target: DragTarget,
    },
    /// The controller is leaving the controlled screen with the button held.
    Pull {
        request: u64,
    },
    Drop {
        id: PayloadId,
        x_px: f32,
        y_px: f32,
    },
    Cancel {
        id: PayloadId,
    },
    Fetch {
        id: PayloadId,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub enum DragTarget {
    /// Follow normal physical input until a matching Drop or Cancel.
    Physical,
    /// The viewer already received the system drop.
    Viewer { x_px: f32, y_px: f32 },
    /// Continue a genuine remote file drag under the controller's local mouse.
    Return { request: u64 },
}
