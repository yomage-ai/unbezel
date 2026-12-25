use serde::{Deserialize, Serialize};

use crate::{
    device::DeviceInfo,
    focus::FocusState,
    input::{KeyCode, MouseButton},
    ops::CapabilityKind,
    payload::PayloadOffer,
};

/// Logical pixel rectangle on a peer display.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScreenRegion {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

/// Encoded image format used for remote screen captures.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum ImageFormat {
    #[default]
    Png,
}

/// Request asking a local or remote peer to capture its display.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScreenCaptureRequest {
    pub request_id: u64,
    pub region: Option<ScreenRegion>,
    pub max_width: Option<u32>,
    pub format: ImageFormat,
}

/// Captured display image and its logical coordinate mapping metadata.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CapturedScreen {
    pub request_id: u64,
    pub width: u32,
    pub height: u32,
    pub logical_width: u32,
    pub logical_height: u32,
    pub scale_factor: f32,
    pub mime_type: String,
    pub bytes: Vec<u8>,
}

/// High-level pointer action executed by an authorized local/remote agent.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum AgentPointerAction {
    Move {
        x_px: f32,
        y_px: f32,
    },
    Click {
        x_px: f32,
        y_px: f32,
        button: MouseButton,
        count: u8,
    },
    Drag {
        from_x_px: f32,
        from_y_px: f32,
        to_x_px: f32,
        to_y_px: f32,
        button: MouseButton,
        steps: u8,
    },
    Scroll {
        x_px: Option<f32>,
        y_px: Option<f32>,
        dx: f32,
        dy: f32,
    },
}

/// High-level keyboard action executed by an authorized local/remote agent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum AgentKeyboardAction {
    TypeText {
        text: String,
    },
    Press {
        code: KeyCode,
    },
    Hotkey {
        modifiers: Vec<KeyCode>,
        key: KeyCode,
    },
    ReleaseAll,
}

/// Unified remote/local automation action dispatched over the control lane.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum AgentAction {
    Pointer(AgentPointerAction),
    Keyboard(AgentKeyboardAction),
    ClipboardRead {
        mime_type: String,
    },
    ClipboardWrite {
        mime_type: String,
        bytes: Vec<u8>,
    },
}

impl AgentAction {
    /// Name used in the activity log.
    pub const fn operation(&self) -> &'static str {
        match self {
            Self::Pointer(_) => "pointer",
            Self::Keyboard(_) => "keyboard",
            Self::ClipboardRead { .. } => "clipboard_read",
            Self::ClipboardWrite { .. } => "clipboard_write",
        }
    }

    /// The permission it takes to run this.
    pub const fn capability(&self) -> CapabilityKind {
        match self {
            Self::Pointer(_) | Self::Keyboard(_) => CapabilityKind::Input,
            Self::ClipboardRead { .. } | Self::ClipboardWrite { .. } => CapabilityKind::Clipboard,
        }
    }
}

/// Completion result for an [`AgentAction`] request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentActionResponse {
    pub request_id: u64,
    pub ok: bool,
    pub error: Option<String>,
    pub clipboard_bytes: Option<Vec<u8>>,
}

/// Point-in-time state snapshot for deterministic assertions and AI observation.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AgentStateSnapshot {
    pub device: DeviceInfo,
    pub focus: FocusState,
    pub cursor_x_px: f32,
    pub cursor_y_px: f32,
    pub held_keys: Vec<KeyCode>,
    pub held_buttons: Vec<MouseButton>,
    pub agent_enabled: bool,
    pub last_clipboard_offer: Option<PayloadOffer>,
    pub shelf_count: usize,
}
