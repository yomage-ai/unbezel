use serde::{Deserialize, Serialize};

use crate::{
    agent::{
        AgentAction, AgentActionResponse, AgentStateSnapshot, ScreenCaptureRequest,
    },
    circle::{CircleInviteOffer, CircleInviteReply, ControlLeaseInfo, SharedTableItem},
    device::{DeviceId, DeviceInfo, DisplaySpec},
    diag::RemoteDiagnosticsResponse,
    ops::{
        DeviceCapabilityReport, FileOpResponse, FileReadRequest, FileWritePrepareRequest,
        RemoteCommandRequest, RemoteCommandResult,
    },
    payload::{InlineClipboard, PayloadId, PayloadOffer, ShelfItem},
    stream::StreamRoute,
    update::{DeviceUpdateStatus, UpdateTriggerRequest},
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

    /// Returns the canonical 8-bit modifier bit for `Shift/Control/Alt/Meta` (left/right),
    /// or `None` for non-modifier keys.
    #[must_use]
    pub const fn modifier_bit(self) -> Option<u8> {
        match self {
            Self::ShiftLeft => Some(MODIFIER_SHIFT_LEFT),
            Self::ShiftRight => Some(MODIFIER_SHIFT_RIGHT),
            Self::ControlLeft => Some(MODIFIER_CONTROL_LEFT),
            Self::ControlRight => Some(MODIFIER_CONTROL_RIGHT),
            Self::AltLeft => Some(MODIFIER_ALT_LEFT),
            Self::AltRight => Some(MODIFIER_ALT_RIGHT),
            Self::MetaLeft => Some(MODIFIER_META_LEFT),
            Self::MetaRight => Some(MODIFIER_META_RIGHT),
            _ => None,
        }
    }
}

/// Canonical 8-bit modifier bitmask flags for [`ControlMessage::ModifierSync`].
pub const MODIFIER_SHIFT_LEFT: u8 = 1 << 0;
pub const MODIFIER_SHIFT_RIGHT: u8 = 1 << 1;
pub const MODIFIER_CONTROL_LEFT: u8 = 1 << 2;
pub const MODIFIER_CONTROL_RIGHT: u8 = 1 << 3;
pub const MODIFIER_ALT_LEFT: u8 = 1 << 4;
pub const MODIFIER_ALT_RIGHT: u8 = 1 << 5;
pub const MODIFIER_META_LEFT: u8 = 1 << 6;
pub const MODIFIER_META_RIGHT: u8 = 1 << 7;

/// All eight canonical modifier keys in bit-index order (`0..8`).
pub const ALL_MODIFIER_KEYS: [KeyCode; 8] = [
    KeyCode::ShiftLeft,
    KeyCode::ShiftRight,
    KeyCode::ControlLeft,
    KeyCode::ControlRight,
    KeyCode::AltLeft,
    KeyCode::AltRight,
    KeyCode::MetaLeft,
    KeyCode::MetaRight,
];

/// Computes the 8-bit modifier mask from any slice of held keys without allocating.
#[must_use]
pub fn modifier_mask_from_keys(keys: &[KeyCode]) -> u8 {
    let mut mask = 0u8;
    for &code in keys {
        if let Some(bit) = code.modifier_bit() {
            mask |= bit;
        }
    }
    mask
}

/// Returns `true` if `code` is a modifier key whose corresponding bit is set in `mask`.
#[must_use]
pub const fn is_modifier_in_mask(code: KeyCode, mask: u8) -> bool {
    match code.modifier_bit() {
        Some(bit) => (mask & bit) != 0,
        None => false,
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

/// Authenticated cross-WAN P2P NAT hole-punching signaling messages exchanged strictly over
/// an already-authenticated mTLS 1.3 `PersonalLink` QUIC control channel (negotiated via
/// capability probe so older peers never receive this variant).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum WanP2pSignal {
    /// Initiator (`local_fp < peer_fp`) proposes a simultaneous UDP hole-punch attempt.
    Offer {
        attempt_id: u64,
        /// Relay UDP socket address used for RFC 5389 STUN reflexive discovery.
        stun_addr: std::net::SocketAddr,
        /// Ranked candidate peer UDP addresses (reflexive first, then same-family local shortcuts).
        candidates: Vec<std::net::SocketAddr>,
        /// Secret 128-bit `UBHP` authentication token (protected in transit by mTLS 1.3).
        punch_token: [u8; 16],
    },
    /// Responder (`local_fp > peer_fp`) replies with its own STUN reflexive & local candidates
    /// and immediately begins simultaneous `UBHP` hole-punching.
    Answer {
        attempt_id: u64,
        candidates: Vec<std::net::SocketAddr>,
    },
    /// Responder declines or aborts the P2P attempt; the existing Relay session stays active.
    Reject {
        attempt_id: u64,
        reason: String,
    },
    /// The first message in each direction on a new connection that is about to replace the
    /// current one: "I am ready to switch" from the side that answered, then "I have switched"
    /// from the side that offered. Gated by [`crate::ControlCapabilities::PATH_HANDOFF`].
    Ready,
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
    /// Wave-2: Idempotent 8-bit modifier bitmask (`Shift/Ctrl/Alt/Meta` L/R) for self-healing stuck modifiers.
    ModifierSync {
        mask: u8,
    },
    /// Wave-2: Live display hot-plug / DPI / resolution update without dropping the session.
    DisplayMetricsUpdated(DisplaySpec),
    /// Shared device rejected an input/focus attempt because another peer holds the control lease.
    ControlBusy {
        holder: DeviceId,
        holder_label: String,
    },
    /// Broadcast by a device whenever its remote input control lease changes holder or becomes free.
    ControlLeaseChanged(ControlLeaseInfo),
    /// Request the current Shared Coffee Table item snapshot for a circle.
    TableSyncRequest {
        circle_id: String,
    },
    /// Snapshot of currently active Shared Coffee Table items published by this peer for a circle.
    TableSyncSnapshot {
        circle_id: String,
        items: Vec<SharedTableItem>,
    },
    /// Incremental broadcast when a new item is placed onto a circle's Shared Coffee Table.
    TableItemPublished(Box<SharedTableItem>),
    /// Incremental broadcast when an item is removed or expired from a circle's Shared Coffee Table.
    TableItemRemoved {
        circle_id: String,
        payload_id: PayloadId,
    },
    /// Request a copy of a Shared Coffee Table file item over Lane-3 Bulk without deleting it.
    TableItemTake {
        circle_id: String,
        payload_id: PayloadId,
    },
    /// Broadcast this device's software version and live self-update progress to connected peers.
    AppUpdateStatus(Box<DeviceUpdateStatus>),
    /// Ask a peer to immediately reply with its current [`ControlMessage::AppUpdateStatus`].
    AppUpdateQuery,
    /// Ask a peer in the same personal space to check or execute an in-app self-update.
    AppUpdateTrigger(Box<UpdateTriggerRequest>),
    /// Direct LAN invitation asking a peer to join one of the sender's Shared Circles.
    CircleInviteOffer(Box<CircleInviteOffer>),
    /// Invitee's acceptance/rejection response to a [`ControlMessage::CircleInviteOffer`].
    CircleInviteReply(CircleInviteReply),
    TableMetadata(Box<crate::TableMetadata>),
    /// Read-only query for a peer's Unbezel-only runtime diagnostics and internal log ring.
    DiagnosticsRequest {
        request_id: u64,
        include_logs: bool,
        log_limit: u32,
    },
    /// Reply to [`ControlMessage::DiagnosticsRequest`] carrying strictly Unbezel-only telemetry/logs.
    DiagnosticsResponse(Box<RemoteDiagnosticsResponse>),
    MobileTable(Box<crate::MobileTable>),
    /// User/space-scoped Shared Circle attestation and Personal-space sync (negotiated via probe).
    SpaceSync(Box<crate::SpaceSyncMessage>),
    /// Synchronized physical screen layout across a user's Personal devices (negotiated via probe).
    DeskLayoutSync(Box<crate::DeskLayoutSync>),
    /// Instant 1-RTT inline text clipboard push (negotiated via probe; used for OTP / short sensitive text).
    ClipboardInline(Box<InlineClipboard>),
    /// Whether this device's screen is on (negotiated via probe). The pointer cannot enter a
    /// screen that is off, while clipboard and file transfers keep working.
    ScreenActive(bool),
    /// Negotiated separately so older decoders never see this variant.
    DesktopMonitors(DisplaySpec, Vec<crate::MonitorRect>),
    /// Initiates a 0-RTT USP live screen stream over encrypted UDP negotiated via the
    /// authenticated QUIC control lane.
    StreamOffer {
        session_id: u64,
        udp_port: u16,
        offer_bytes: Vec<u8>,
    },
    /// Accepts a [`ControlMessage::StreamOffer`] with the responder's bound UDP media port
    /// and negotiated stream parameters.
    StreamAccept {
        session_id: u64,
        udp_port: u16,
        accept_bytes: Vec<u8>,
    },
    /// Cleanly terminates an active or pending USP live stream session.
    StreamStop {
        session_id: u64,
        reason: Option<String>,
    },
    /// Rejects a [`ControlMessage::StreamOffer`] (e.g., permission denied or unsupported mode).
    StreamRejected {
        session_id: u64,
        reason: String,
    },
    /// Query peer's semantic UI accessibility tree (e.g., Android Default / Enhanced mode).
    UiTreeRequest(Box<crate::UiTreeRequest>),
    /// Reply carrying peer's semantic UI accessibility tree snapshot or structured error.
    UiTreeResponse(Box<crate::UiTreeResponse>),
    // Append-only. Never send these messages before the peer's task capability probe.
    TaskRequest {
        request_id: u64,
        caller: String,
        action: Box<crate::ops::TaskAction>,
    },
    TaskResponse {
        request_id: u64,
        result: Result<String, String>,
    },
    /// Cross-WAN P2P NAT hole-punching offer/answer/reject signaling (gated by capability probe).
    WanP2pSignal(Box<WanP2pSignal>),
    /// P1: Request a sleeping peer to wake its display so its lock screen can be streamed
    /// (append-only, gated by capability probe).
    WakeDisplay(Box<crate::WakeDisplay>),
    /// P1: Peer acknowledgement after handling [`ControlMessage::WakeDisplay`].
    WakeDisplayResult(Box<crate::WakeDisplayResult>),
    /// P3: Request adaptive display resolution/DPI negotiation or native-mode restoration
    /// (append-only, gated by capability probe).
    DisplayProfileRequest(Box<crate::DisplayProfileRequest>),
    /// P3: Peer acknowledgement reporting the effective display mode after negotiation.
    DisplayProfileAck(Box<crate::DisplayProfileAck>),
    /// P3: Request controlled-side display privacy curtain and/or lock-on-disconnect
    /// (append-only, gated by capability probe).
    PrivacyCurtainRequest(crate::PrivacyCurtainConfig),
    /// P3: Controlled-side privacy curtain status update.
    PrivacyCurtainState(Box<crate::PrivacyCurtainState>),
    /// P2: Synchronized proportional edge portal slots across Personal devices
    /// (append-only, gated by capability probe).
    PortalLayoutSync(Box<crate::PortalLayoutSync>),
    /// Atomic absolute-position mouse button event for remote-window / slide-viewport clicks
    /// (append-only, gated by capability probe). Keeps button presses anchored to their click
    /// coordinates even if a subsequent Lane-1 `PointerWarp` datagram overtakes Lane-0.
    MouseButtonAt {
        button: MouseButton,
        state: ButtonState,
        x_px: f32,
        y_px: f32,
        generation: u64,
    },
    /// Negotiated desktop drag, scoped to this control connection.
    FileDrag(Box<crate::payload::FileDrag>),
    /// Lightweight, metadata-only cross-device notification between `Personal` peers
    /// (append-only, gated by [`crate::DEVICE_NOTIFY_CAP_PROBE`]).
    DeviceNotification(Box<crate::DeviceNotification>),
    /// Dismisses a prior [`ControlMessage::DeviceNotification`] by ID and/or app between
    /// `Personal` peers (append-only, gated by [`crate::DEVICE_NOTIFY_CAP_PROBE`]).
    DeviceNotificationDismiss(Box<crate::DeviceNotificationDismiss>),
    /// Lease-governed Unicode/IME text commit on the interactive control lane
    /// (append-only tag 73, gated by [`crate::ControlCapabilities::INPUT_TEXT`]).
    /// Subject to `EntryWarpTracker` generation validation and `ControlLease` ownership.
    InputText {
        generation: u64,
        text: String,
    },
    /// Structured feedback emitted by the controlled host when an interactive input action fails
    /// (e.g. Windows `send_sas()` elevation missing; append-only tag 74, gated by
    /// [`crate::ControlCapabilities::INPUT_TEXT`]).
    InputFeedback {
        code: crate::RemoteInputErrorCode,
        message: String,
    },
    /// Request asking a same-Personal-Space LAN peer to proxy-broadcast a Wake-on-LAN packet
    /// (append-only tag 75, gated by [`crate::ControlCapabilities::WAKE_ON_LAN`]).
    WakeOnLanRequest(Box<crate::WakeOnLanRequest>),
    /// Reply reporting whether a proxied [`ControlMessage::WakeOnLanRequest`] succeeded
    /// (append-only tag 76, gated by [`crate::ControlCapabilities::WAKE_ON_LAN`]).
    WakeOnLanResult(Box<crate::WakeOnLanResult>),
}
