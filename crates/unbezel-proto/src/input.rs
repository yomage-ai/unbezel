use serde::{Deserialize, Serialize};

use crate::{
    agent::{
        AgentAction, AgentActionResponse, AgentStateSnapshot, ScreenCaptureRequest,
    },
    device::{DeviceId, DeviceInfo},
    ops::{
        DeviceCapabilityReport, FileOpResponse, FileReadRequest, FileWritePrepareRequest,
        RemoteCommandRequest, RemoteCommandResult,
    },
    payload::{PayloadId, PayloadOffer, ShelfItem},
    stream::StreamRoute,
};

/// Platform-neutral canonical key code (modeled after USB HID / W3C KeyboardEvent.code).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum KeyCode {
    ControlLeft,
    ControlRight,
    MetaLeft,
    MetaRight,
    AltLeft,
    AltRight,
    ShiftLeft,
    ShiftRight,

    KeyA,
    KeyB,
    KeyC,
    KeyD,
    KeyE,
    KeyF,
    KeyG,
    KeyH,
    KeyI,
    KeyJ,
    KeyK,
    KeyL,
    KeyM,
    KeyN,
    KeyO,
    KeyP,
    KeyQ,
    KeyR,
    KeyS,
    KeyT,
    KeyU,
    KeyV,
    KeyW,
    KeyX,
    KeyY,
    KeyZ,

    Digit0,
    Digit1,
    Digit2,
    Digit3,
    Digit4,
    Digit5,
    Digit6,
    Digit7,
    Digit8,
    Digit9,

    Escape,
    Enter,
    Tab,
    Backspace,
    Space,
    Delete,
    Insert,
    Home,
    End,
    PageUp,
    PageDown,
    ArrowUp,
    ArrowDown,
    ArrowLeft,
    ArrowRight,
    CapsLock,
    ScrollLock,

    F1,
    F2,
    F3,
    F4,
    F5,
    F6,
    F7,
    F8,
    F9,
    F10,
    F11,
    F12,

    Unknown(u32),
}

impl KeyCode {
    pub const fn is_control(self) -> bool {
        matches!(self, Self::ControlLeft | Self::ControlRight)
    }

    pub const fn is_meta(self) -> bool {
        matches!(self, Self::MetaLeft | Self::MetaRight)
    }

    pub const fn is_alt(self) -> bool {
        matches!(self, Self::AltLeft | Self::AltRight)
    }

    pub const fn is_shift(self) -> bool {
        matches!(self, Self::ShiftLeft | Self::ShiftRight)
    }

    pub const fn is_modifier(self) -> bool {
        self.is_control() || self.is_meta() || self.is_alt() || self.is_shift()
    }

    /// Swaps `Control` and `Meta` while preserving left/right side.
    #[must_use]
    pub const fn swap_ctrl_meta(self) -> Self {
        match self {
            Self::ControlLeft => Self::MetaLeft,
            Self::ControlRight => Self::MetaRight,
            Self::MetaLeft => Self::ControlLeft,
            Self::MetaRight => Self::ControlRight,
            other => other,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum KeyState {
    Down,
    Up,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum MouseButton {
    Left,
    Right,
    Middle,
    Back,
    Forward,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ButtonState {
    Down,
    Up,
}

/// High-frequency unreliable QUIC datagram payload (kept <= 16 bytes in memory).
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub enum DatagramFrame {
    PointerDelta { seq: u32, dx: f32, dy: f32 },
    PointerWarp { seq: u32, x_px: f32, y_px: f32 },
    Scroll { seq: u32, dx: f32, dy: f32 },
    /// Microsecond RTT probe over unreliable datagram lane (`sent_at_us` wraps every ~71 min).
    Ping { seq: u32, sent_at_us: u32 },
    /// Immediate echo for [`Self::Ping`].
    Pong { seq: u32, sent_at_us: u32 },
}

/// Reliable high-priority control plane message.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum ControlMessage {
    Hello {
        protocol_version: u16,
        device: DeviceInfo,
    },
    Heartbeat {
        sent_at_ms: u64,
    },
    HeartbeatAck {
        sent_at_ms: u64,
    },
    FocusEnter {
        target: DeviceId,
        entry_x_px: f32,
        entry_y_px: f32,
        generation: u64,
    },
    FocusLeave {
        target: DeviceId,
        generation: u64,
    },
    Key {
        code: KeyCode,
        state: KeyState,
    },
    MouseButton {
        button: MouseButton,
        state: ButtonState,
    },
    /// Explicit failsafe ensuring the peer releases all synthetic pressed keys/buttons.
    ReleaseAllInputs,
    ForegroundAppChanged {
        device: DeviceId,
        app_name: Option<String>,
    },
    ClipboardOffer(PayloadOffer),
    ClipboardFetchRequest {
        offer_id: PayloadId,
        mime_type: String,
    },
    ShelfPark(ShelfItem),
    ShelfTake {
        payload_id: PayloadId,
        target: DeviceId,
    },
    ShelfClear,
    StreamRouteUpdate(StreamRoute),
    /// Remote agent screen capture request (image bytes return on Lane-3 Bulk stream).
    AgentCaptureRequest(Box<ScreenCaptureRequest>),
    /// Error reply if a remote screen capture fails or is denied.
    AgentCaptureError {
        request_id: u64,
        error: String,
    },
    /// Remote agent pointer/keyboard/clipboard action request.
    AgentActionRequest {
        request_id: u64,
        action: Box<AgentAction>,
    },
    /// Completion reply for a remote agent action.
    AgentActionResponse(Box<AgentActionResponse>),
    /// Query peer runtime state for deterministic assertions or observation.
    AgentStateRequest {
        request_id: u64,
    },
    /// State snapshot reply.
    AgentStateResponse {
        request_id: u64,
        snapshot: Box<AgentStateSnapshot>,
    },
    /// P0: Query remote peer's effective capabilities, OS permissions, and policy.
    CapabilitiesRequest {
        request_id: u64,
    },
    /// P0: Capability report reply.
    CapabilitiesResponse {
        request_id: u64,
        report: Box<DeviceCapabilityReport>,
    },
    /// P1: Execute a single remote command over native QUIC shell (requires explicit opt-in).
    RemoteCommandExec(Box<RemoteCommandRequest>),
    /// P1: Cancel an in-flight remote command by `request_id`.
    RemoteCommandCancel {
        request_id: u64,
    },
    /// P1: Streaming stdout/stderr chunk for an active remote command.
    RemoteCommandOutput {
        request_id: u64,
        is_stderr: bool,
        chunk: Vec<u8>,
    },
    /// P1: Final command completion/denial/timeout/cancel reply.
    RemoteCommandDone(Box<RemoteCommandResult>),
    /// P1: Pre-flight authorization check before pushing a file over Lane-3 Bulk.
    FileWritePrepare(Box<FileWritePrepareRequest>),
    /// P1: Request remote peer to stream an authorized file over Lane-3 Bulk.
    FileReadReq(Box<FileReadRequest>),
    /// P1: Reply to `FileWritePrepare`, completed `DirectFile` push, or denied `FileReadReq`.
    FileOpResp(Box<FileOpResponse>),
}
