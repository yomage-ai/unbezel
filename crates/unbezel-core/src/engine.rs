use std::collections::BTreeMap;

use unbezel_proto::{
    ButtonState, ControlMessage, DatagramFrame, DeviceId, DeviceInfo, DisplaySpec, Edge, FileEntry,
    FocusReason, FocusState, KeyCode, KeyState, MouseButton, PayloadId, PayloadOffer, Platform,
    StreamRoute, WakeDisplay, WakeDisplayResult, modifier_mask_from_keys,
};

use crate::{
    clipboard::{ClipboardCoordinator, SpatialShelf},
    error::CoreError,
    keymap::{KeyTranslator, KeymapConfig},
    layout::{
        Alignment, MonitorEdgeKind, PlacedDevice, SpaceLayout, classify_monitor_edge,
        monitor_edge_has_adjacent, monitor_edge_to_desktop_px, select_entry_monitor_index,
    },
    resistance::{EdgeDecision, EdgeResistanceConfig, EdgeResistanceTracker},
};

/// Corner guard (logical/virtual pixels) along screen edges for `SlideScreen` triggers so clicking
/// top-right close buttons, macOS Control Center / Apple menu, or bottom corners never slides in.
const SLIDE_EDGE_CORNER_GUARD_PX: f32 = 48.0;
const EDGE_PUSH_BAND_PX: f32 = 1.0;
const CLAMPED_ORTHO_PUSH_PX: f32 = 3.0;
const CLAMPED_ORTHO_HOLD_PX: f32 = 12.0;

/// How crossing a seam into a peer behaves on the local display.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CrossingMode {
    /// Physical adjacent screen: pointer crosses seamlessly onto the neighboring device.
    #[default]
    Physical,
    /// Virtual slide-in neighbor: pushing past the seam smoothly slides the remote screen onto
    /// the local display with firmer anti-accidental-crossing resistance and edge approach feedback.
    SlideScreen,
}

/// Host-level spatial operating mode controlling how edge crossings resolve.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum WorkspaceMode {
    /// Standard multi-screen desk mode: each peer follows its configured [`CrossingMode`].
    #[default]
    Desk,
    /// Portable / mobile-host mode: all edge-crossable peers automatically resolve to
    /// [`CrossingMode::SlideScreen`] regardless of LAN/physical config without mutating saved modes.
    Portable,
}

/// Effective reachability and display power status of a peer in the workspace.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PeerAvailability {
    /// Live session established and display is awake.
    Online,
    /// Reachable on demand (e.g. WAN relay/P2P) without an active session yet.
    Dormant,
    /// Connected or reachable, but display is asleep and accepts remote wake requests.
    AsleepWakeable,
    /// Truly offline, blocked, or cannot be woken.
    Offline,
}

/// One mounted `SlideScreen` peer inside a local physical monitor's content stack.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MonitorSlideEntry {
    pub target: DeviceId,
    pub dock_edge: Edge,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EmergencyEscapeAction {
    None,
    GlobalAll,
    ScopedEscape,
}

/// Preallocated small sorted set keeping zero heap allocations on steady-state input paths.
#[derive(Debug, Clone)]
struct SmallSortedSet<T> {
    items: Vec<T>,
}

impl<T: Ord + Copy> SmallSortedSet<T> {
    fn with_capacity(cap: usize) -> Self {
        Self {
            items: Vec::with_capacity(cap),
        }
    }

    fn insert(&mut self, value: T) {
        if let Err(pos) = self.items.binary_search(&value) {
            self.items.insert(pos, value);
        }
    }

    fn remove(&mut self, value: &T) {
        if let Ok(pos) = self.items.binary_search(value) {
            self.items.remove(pos);
        }
    }

    fn contains(&self, value: &T) -> bool {
        self.items.binary_search(value).is_ok()
    }

    fn as_slice(&self) -> &[T] {
        &self.items
    }

    fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    fn len(&self) -> usize {
        self.items.len()
    }

    fn clear(&mut self) {
        self.items.clear();
    }
}

/// Runtime tuning knobs for [`DeskEngine`].
#[derive(Debug, Clone, PartialEq)]
pub struct EngineConfig {
    pub resistance: EdgeResistanceConfig,
    pub keymap: KeymapConfig,
    /// If a connected peer misses heartbeats longer than this threshold, focus is reclaimed
    /// locally and all held virtual keys are released automatically.
    pub heartbeat_timeout_ms: u64,
    /// Window for double-tapping `Escape` to trigger emergency local focus recovery.
    pub escape_double_tap_ms: u64,
}

impl Default for EngineConfig {
    fn default() -> Self {
        Self {
            resistance: EdgeResistanceConfig::default(),
            keymap: KeymapConfig::default(),
            heartbeat_timeout_ms: 300,
            escape_double_tap_ms: 350,
        }
    }
}

/// Dynamic liveness and foreground context tracked per peer device.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PeerState {
    pub connected: bool,
    /// `true` when this peer is reachable on demand (e.g. WAN relay/P2P) even while disconnected.
    pub reachable: bool,
    /// `true` when this peer supports `CrossingMode::Physical` (LAN adjacent screen control).
    pub physical_capable: bool,
    /// `true` when this peer accepts remote display wake requests while its screen is asleep.
    pub wakeable: bool,
    pub last_heartbeat_ms: u64,
    /// Negotiated per connection. Never extends the watchdog on a focused screen.
    pub idle_timeout_ms: Option<u64>,
    /// Optional active-control heartbeat timeout floor for high-RTT/relayed peers.
    pub active_timeout_ms: Option<u64>,
    pub foreground_app: Option<String>,
    pub fullscreen_active: bool,
}

impl Default for PeerState {
    fn default() -> Self {
        Self {
            connected: false,
            reachable: false,
            physical_capable: true,
            wakeable: true,
            last_heartbeat_ms: 0,
            idle_timeout_ms: None,
            active_timeout_ms: None,
            foreground_app: None,
            fullscreen_active: false,
        }
    }
}

/// Input events fed into [`DeskEngine::handle`].
#[derive(Debug, Clone, PartialEq)]
pub enum EngineInput {
    PeerConnected {
        device: DeviceId,
        now_ms: u64,
    },
    PeerDisconnected {
        device: DeviceId,
        now_ms: u64,
    },
    HeartbeatReceived {
        device: DeviceId,
        now_ms: u64,
    },
    Tick {
        now_ms: u64,
    },
    /// Pointer move while focus is on the local host screen.
    LocalPointerMove {
        x_px: f32,
        y_px: f32,
        dx_px: f32,
        dy_px: f32,
        now_ms: u64,
    },
    /// Raw relative pointer movement while local host is capturing hardware for a remote peer.
    RemotePointerDelta {
        dx_px: f32,
        dy_px: f32,
        now_ms: u64,
    },
    LocalKey {
        code: KeyCode,
        state: KeyState,
        now_ms: u64,
    },
    LocalMouseButton {
        button: MouseButton,
        state: ButtonState,
    },
    SetFullscreen {
        device: DeviceId,
        fullscreen: bool,
    },
    SetForegroundApp {
        device: DeviceId,
        app_name: Option<String>,
    },
    FocusDevice {
        target: DeviceId,
        now_ms: u64,
    },
    SetPeerCrossingMode {
        device: DeviceId,
        mode: CrossingMode,
    },
    /// Switches the host-level workspace mode (`Desk` vs `Portable`) without mutating saved
    /// per-peer crossing modes.
    SetWorkspaceMode(WorkspaceMode),
    /// Explicitly toggles the temporary modifier-key `SlideScreen` override state (e.g. driven
    /// from OS pointer modifier flags in addition to `EdgeResistanceConfig::slide_override_modifier`).
    SetSlideOverrideActive {
        active: bool,
    },
    /// Updates whether `device` is reachable on demand (e.g. WAN relay/P2P presence) even before
    /// an active session is established.
    SetPeerReachable {
        device: DeviceId,
        reachable: bool,
    },
    /// Promotes an active `Physical` control session in-place to `SlideScreen` ("拉入画面"),
    /// keeping remote control focus/lease on the peer while unlocking the local cursor.
    PromotePhysicalToSlide {
        edge: Option<Edge>,
        now_ms: u64,
    },
    /// Demotes an active `SlideScreen` or remote viewer session on a physical-capable peer
    /// in-place back to `Physical` ("放回原屏"), keeping focus on the peer and restoring physical
    /// cursor tracking without dropping the remote control lease.
    DemoteSlideToPhysical {
        entry_x_px: Option<f32>,
        entry_y_px: Option<f32>,
        now_ms: u64,
    },
    /// Demotes a specifically named physical-capable peer (e.g. from Standalone Viewer or Slide
    /// Viewport) in-place to `Physical` ("放回原屏") without dropping its remote control lease.
    DemoteTargetToPhysical {
        target: DeviceId,
        entry_x_px: Option<f32>,
        entry_y_px: Option<f32>,
        now_ms: u64,
    },
    /// Synchronizes `monitor_slides[monitor_index]` with an already-open Slide Viewport target
    /// (e.g. after a Standalone Viewer -> Slide Viewport handoff "切为滑入") without breaking an
    /// active `remote_window_target` control lease.
    SyncSlideViewportTarget {
        target: DeviceId,
        monitor_index: usize,
        edge: Option<Edge>,
        now_ms: u64,
    },
    /// Exits the active `SlideScreen` stack on a specific local physical monitor (`monitor_index`)
    /// without disturbing active `SlideScreen` viewports on other local monitors.
    ExitSlideMonitor {
        monitor_index: usize,
        now_ms: u64,
    },
    /// Delivers a peer's acknowledgement to a remote display wake request.
    WakeDisplayResult {
        device: DeviceId,
        result: WakeDisplayResult,
        now_ms: u64,
    },
    EmergencyEscape {
        now_ms: u64,
    },
    LocalClipboardChanged {
        mime_types: Vec<String>,
        total_bytes: u64,
    },
    RemoteClipboardOffer(PayloadOffer),
    RequestClipboardPaste {
        requester: DeviceId,
        mime_type: String,
    },
    EdgeShelfDrop {
        edge: Edge,
        entries: Vec<FileEntry>,
        now_ms: u64,
    },
    ShelfTake {
        payload_id: PayloadId,
        target: DeviceId,
    },
    SetStreamRoute(StreamRoute),
    /// Enables/disables real-time remote viewer window control (keyboard passthrough + release).
    SetRemoteWindowControl {
        target: Option<DeviceId>,
        keyboard_capture: bool,
        now_ms: u64,
    },
    /// Enables/disables relative pointer lock (3D / fullscreen / game mode) for the remote viewer
    /// window, forwarding raw OS pointer deltas as [`DatagramFrame::PointerDelta`].
    SetRemoteWindowRelativeLock {
        target: Option<DeviceId>,
        locked: bool,
        now_ms: u64,
    },
    /// Absolute logical pointer warp from the dedicated remote viewer window canvas.
    RemoteWindowPointerMove {
        target: DeviceId,
        x_px: f32,
        y_px: f32,
    },
    /// Mouse button press/release from the dedicated remote viewer window canvas.
    RemoteWindowMouseButton {
        target: DeviceId,
        x_px: f32,
        y_px: f32,
        button: MouseButton,
        state: ButtonState,
    },
    /// Scroll wheel / trackpad gesture from the dedicated remote viewer window canvas.
    RemoteWindowScroll {
        target: DeviceId,
        x_px: f32,
        y_px: f32,
        dx: f32,
        dy: f32,
    },
    /// Sends an explicit remote shortcut chord (e.g. Win/Cmd+Tab, Task Manager, Lock Screen).
    RemoteWindowHotkey {
        target: DeviceId,
        modifiers: Vec<KeyCode>,
        key: KeyCode,
    },
    /// Relative pointer motion delta from a remote viewer / UU-style mobile mouse emulator
    /// without warping to an absolute coordinate.
    RemoteWindowPointerDelta {
        target: DeviceId,
        dx: f32,
        dy: f32,
    },
    /// Mouse button press/release at the remote host's current cursor position (used with
    /// relative pointer delta mode so clicks do not warp back to a stale coordinate).
    RemoteWindowRelativeMouseButton {
        target: DeviceId,
        button: MouseButton,
        state: ButtonState,
    },
    /// Scroll wheel / trackpad gesture at the remote host's current cursor position.
    RemoteWindowRelativeScroll {
        target: DeviceId,
        dx: f32,
        dy: f32,
    },
    /// Lease-governed Unicode/IME text commit sent on the interactive control lane.
    RemoteWindowInputText {
        target: DeviceId,
        text: String,
    },
    /// Triggered by the active `SlideScreen` viewport on `monitor_index` when the pointer pushes
    /// across an outer edge of the remote peer (normal return when `return_edge` is `OsOuter`,
    /// chained advance into another adjacent `SlideScreen` peer, or occupied-return-edge
    /// same-edge toggle-back).
    SlideCrossOuterEdge {
        monitor_index: usize,
        edge: Edge,
        display_index: u32,
        cursor_frac: f32,
        now_ms: u64,
    },
}

/// Deterministic side effects emitted by [`DeskEngine::handle`] for the transport/OS shell.
#[derive(Debug, Clone, PartialEq)]
pub enum EngineEffect {
    CaptureLocalInput {
        lock_cursor: bool,
    },
    /// Enables or disables keyboard-only OS hook swallowing for the focused remote viewer window.
    SetKeyboardPassthrough {
        enabled: bool,
    },
    ReleaseLocalInput {
        warp_x_px: f32,
        warp_y_px: f32,
    },
    SendDatagram {
        target: DeviceId,
        frame: DatagramFrame,
    },
    SendControl {
        target: DeviceId,
        message: ControlMessage,
    },
    BroadcastControl {
        message: ControlMessage,
    },
    FocusChanged(FocusState),
    /// Emitted while pushing against a `SlideScreen` seam (`0.0..=1.0`), and with `0.0` when
    /// retreating or cleared. Carries normalized perpendicular segment bounds `[start_ratio, end_ratio]`
    /// (`0.0..=1.0`) and `monitor_index` for the UI edge glow band and target-device badge.
    EdgeApproach {
        target: DeviceId,
        edge: Edge,
        progress: f32,
        start_ratio: f32,
        end_ratio: f32,
        monitor_index: usize,
    },
    /// Emitted alongside [`Self::FocusChanged`] when focus enters a `SlideScreen` peer across a seam.
    SlideFocusEntered {
        target: DeviceId,
        /// Docked slide edge relative to the previous host (`return_edge == edge.opposite()`).
        edge: Edge,
        /// Direction of cursor travel into `target` (`== edge` on forward slide-in;
        /// `== edge.opposite()` when stepping back from a deeper chained slide peer).
        travel_edge: Edge,
        /// Zero-based remote monitor index selected to match `travel_edge` & cursor position.
        entry_display_index: u32,
        /// `true` when stepping back via `edge.opposite()` returns to a chained parent peer
        /// instead of returning all the way to the local desktop.
        has_chained_parent: bool,
        /// Zero-based local physical monitor index hosting this `SlideScreen` viewport.
        monitor_index: usize,
        /// `true` when `edge.opposite()` on `monitor_index` touches an adjacent OS monitor
        /// (`OsInternal`), so crossing back across that seam offers a clickable return strip on
        /// the adjacent local monitor.
        return_edge_occupied: bool,
        /// `true` when `target` is currently reachable/dormant (e.g. WAN on-demand) and requires
        /// establishing a live session before streaming frames.
        needs_connect: bool,
    },
    /// Emitted alongside [`Self::FocusChanged`] when focus exits an active `SlideScreen` peer.
    SlideFocusExited {
        target: DeviceId,
        edge: Edge,
        /// Zero-based local physical monitor index whose `SlideScreen` viewport exited.
        monitor_index: usize,
        /// Optional local-union pixel coordinate to warp the OS cursor back to on return-edge
        /// exit (e.g. exiting a left-edge desktop slide via the right return edge warps back near
        /// the local left edge so 3-screen layouts return cleanly to the center host instead of
        /// immediately crossing into a right-side peer).
        warp_px: Option<(f32, f32)>,
    },
    /// Emitted when the local OS cursor crosses from a monitor hosting an active desktop
    /// `SlideScreen` across its `OsInternal` return seam into an adjacent local monitor (e.g.
    /// dual-monitor `[A | B]` with remote `C` projected onto `B`, moving leftward from `B` into
    /// `A`), offering a 3-second clickable cobalt light strip along `exit_monitor_index`'s
    /// `exit_edge` to dismiss `C` and restore `source_monitor_index`.
    SlideReturnStripOffered {
        target: DeviceId,
        source_monitor_index: usize,
        exit_monitor_index: usize,
        exit_edge: Edge,
        anchor_frac: f32,
    },
    /// Emitted when an active control session transitions in-place between `Physical` and
    /// `SlideScreen` without dropping the remote control lease.
    ViewModeHandoff {
        target: DeviceId,
        from: CrossingMode,
        to: CrossingMode,
    },
    /// Emitted when an explicit focus or deliberate slide-in targets an asleep-but-wakeable peer.
    RequestDisplayWake {
        target: DeviceId,
        request_id: u64,
        /// `true` when the trigger intends to open `SlideScreen` to stream the lock screen.
        slide_in: bool,
        /// `true` when `target` is dormant (WAN on-demand) and must connect before waking.
        needs_connect: bool,
    },
    FetchClipboardPayload {
        from: DeviceId,
        to: DeviceId,
        offer_id: PayloadId,
        mime_type: String,
    },
    ShelfUpdated {
        count: usize,
    },
    DiagnosticWarning(String),
}

/// Zero-allocation classification explaining why an active `EdgeApproach` glow/dwell was cleared.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EdgeApproachClearReason {
    /// Cursor left the 1 px outer edge band or moved onto another monitor.
    EdgePushLeftBand,
    /// Cursor remained in the edge band, but the outward axis delta turned inward (e.g. `dx < 0`).
    EdgePushInwardDelta,
    /// Cursor remained clamped at the edge (`delta_out == 0`), but orthogonal drift exceeded 12 px.
    EdgePushOrthoOverflow,
    /// Cursor reached an OS-internal monitor seam.
    EdgePushOsInternal,
    /// Other `detect_edge_push_on_monitor == None` case.
    EdgePushNone,
    /// No eligible target resolved for this edge/portal segment.
    NoCrossingTarget,
    /// Cursor entered the 48 px slide corner guard zone.
    CornerGuard,
    /// Blocked by reentry or asymmetric reverse/same-edge cooldown.
    Cooldown,
    /// Blocked because a fullscreen application is active locally.
    LockedByFullscreen,
    /// Stationary dwell tick cancelled due to staleness or mismatched edge.
    TickStale,
    /// Stationary dwell tick cancelled because the target is no longer eligible.
    TickNotEligible,
    /// Stationary dwell tick found no pending push in `EdgeResistanceTracker`.
    TickNoPendingPush,
    /// Local monitor is already hosting an active slide viewport.
    ActiveSlideOnMonitor,
    /// Local mouse button down cancelled stationary edge dwell.
    LocalMouseButton,
    /// Temporary slide-override modifier was released.
    OverrideReleased,
    /// Switched to a different target, edge, monitor, or portal segment while approaching.
    TargetSwitched,
    /// Remote pointer retreated off the boundary while in remote physical focus.
    RemotePointerRetreat,
    /// Normal completion: entered slide viewport or transferred focus.
    EnteredSlide,
    /// Workspace mode, crossing mode, portal slot, monitor topology, or peer availability changed.
    ModeOrLayoutChanged,
}

impl EdgeApproachClearReason {
    /// Stable privacy-safe `snake_case` tag for logs, flight recorder, and trace samples.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::EdgePushLeftBand => "left_band",
            Self::EdgePushInwardDelta => "inward_delta",
            Self::EdgePushOrthoOverflow => "ortho_overflow",
            Self::EdgePushOsInternal => "os_internal",
            Self::EdgePushNone => "edge_push_none",
            Self::NoCrossingTarget => "no_target",
            Self::CornerGuard => "corner_guard",
            Self::Cooldown => "cooldown",
            Self::LockedByFullscreen => "fullscreen",
            Self::TickStale => "tick_stale",
            Self::TickNotEligible => "tick_not_eligible",
            Self::TickNoPendingPush => "tick_no_push",
            Self::ActiveSlideOnMonitor => "active_slide",
            Self::LocalMouseButton => "mouse_button",
            Self::OverrideReleased => "override_released",
            Self::TargetSwitched => "target_switched",
            Self::RemotePointerRetreat => "remote_retreat",
            Self::EnteredSlide => "entered_slide",
            Self::ModeOrLayoutChanged => "mode_or_layout",
        }
    }

    /// Returns `true` when this clear represents an interrupted/reset approach rather than normal entry.
    #[must_use]
    pub const fn is_interruption(self) -> bool {
        !matches!(self, Self::EnteredSlide | Self::ActiveSlideOnMonitor)
    }
}

/// Zero-allocation snapshot captured whenever an active `EdgeApproach` clears to `0.0`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct EdgeApproachClearDiag {
    pub reason: EdgeApproachClearReason,
    pub edge: Edge,
    pub monitor_index: usize,
    pub prev_progress: f32,
    pub x_px: f32,
    pub y_px: f32,
    pub dx_px: f32,
    pub dy_px: f32,
    pub edge_dist_px: f32,
    pub input_now_ms: u64,
    pub push_started_ms: Option<u64>,
    pub push_accumulated_mm: f32,
    pub from_tick: bool,
}

#[derive(Debug, Clone)]
struct PendingEdgeCrossing {
    crossing: crate::layout::CrossingMatch,
    edge: Edge,
    monitor_index: usize,
    target_is_slide: bool,
    segment: (f32, f32),
    target_is_asleep: bool,
}

/// Pure, deterministic Desk Space engine unifying all four first-class citizens.
#[derive(Debug, Clone)]
pub struct DeskEngine {
    local_device: DeviceId,
    config: EngineConfig,
    workspace_mode: WorkspaceMode,
    slide_override_active: bool,
    layout: SpaceLayout,
    peers: BTreeMap<DeviceId, PeerState>,
    crossing_modes: BTreeMap<DeviceId, CrossingMode>,
    active_approach: Option<(DeviceId, Edge, usize, f32, f32)>,
    active_approach_progress: f32,
    last_edge_approach_clear: Option<EdgeApproachClearDiag>,
    pending_edge_crossing: Option<PendingEdgeCrossing>,
    /// Per-local-monitor slide content stacks. A missing entry represents `LocalNative`.
    /// Invariant: each remote `DeviceId` appears in at most one local monitor's stack.
    monitor_slides: BTreeMap<usize, Vec<MonitorSlideEntry>>,
    last_active_slide_monitor: Option<usize>,
    last_local_monitor_index: usize,
    focus: FocusState,
    cursor_x_px: f32,
    cursor_y_px: f32,
    datagram_seq: u32,
    wake_request_seq: u64,
    resistance: EdgeResistanceTracker,
    keymap: KeyTranslator,
    physical_held_keys: SmallSortedSet<KeyCode>,
    remote_held_keys: SmallSortedSet<KeyCode>,
    remote_held_buttons: SmallSortedSet<MouseButton>,
    remote_window_target: Option<DeviceId>,
    remote_window_last_reliable_warp: Option<(DeviceId, f32, f32)>,
    remote_window_kb_capture: bool,
    remote_window_relative_lock: bool,
    remote_window_held_keys: SmallSortedSet<KeyCode>,
    remote_window_held_buttons: SmallSortedSet<MouseButton>,
    last_escape_down_ms: Option<u64>,
    clipboard: ClipboardCoordinator,
    shelf: SpatialShelf,
    streams: BTreeMap<u64, StreamRoute>,
}

impl DeskEngine {
    pub fn new(
        local_device: DeviceId,
        layout: SpaceLayout,
        config: EngineConfig,
    ) -> Result<Self, CoreError> {
        let local_placed = layout
            .get(&local_device)
            .ok_or_else(|| CoreError::DeviceNotFound(local_device.clone()))?;
        let center_x = local_placed.info.display.pixel_width as f32 * 0.5;
        let center_y = local_placed.info.display.pixel_height as f32 * 0.5;

        let mut peers = BTreeMap::new();
        for placed in layout.devices() {
            let is_local = placed.info.id == local_device;
            peers.insert(
                placed.info.id.clone(),
                PeerState {
                    connected: is_local,
                    reachable: is_local,
                    ..PeerState::default()
                },
            );
        }

        let resistance = EdgeResistanceTracker::new(config.resistance.clone());
        let keymap = KeyTranslator::new(config.keymap.clone());

        Ok(Self {
            focus: FocusState::initial(local_device.clone()),
            local_device,
            config,
            workspace_mode: WorkspaceMode::Desk,
            slide_override_active: false,
            layout,
            peers,
            crossing_modes: BTreeMap::new(),
            active_approach: None,
            active_approach_progress: 0.0,
            last_edge_approach_clear: None,
            pending_edge_crossing: None,
            monitor_slides: BTreeMap::new(),
            last_active_slide_monitor: None,
            last_local_monitor_index: 0,
            cursor_x_px: center_x,
            cursor_y_px: center_y,
            datagram_seq: 0,
            wake_request_seq: 0,
            resistance,
            keymap,
            physical_held_keys: SmallSortedSet::with_capacity(16),
            remote_held_keys: SmallSortedSet::with_capacity(16),
            remote_held_buttons: SmallSortedSet::with_capacity(8),
            remote_window_target: None,
            remote_window_last_reliable_warp: None,
            remote_window_kb_capture: false,
            remote_window_relative_lock: false,
            remote_window_held_keys: SmallSortedSet::with_capacity(16),
            remote_window_held_buttons: SmallSortedSet::with_capacity(8),
            last_escape_down_ms: None,
            clipboard: ClipboardCoordinator::new(),
            shelf: SpatialShelf::default(),
            streams: BTreeMap::new(),
        })
    }

    pub fn local_device(&self) -> &DeviceId {
        &self.local_device
    }

    pub fn set_blocked_screens(&mut self, ids: impl IntoIterator<Item = DeviceId>) {
        self.layout.set_blocked_screens(ids);
    }

    pub fn set_screen_asleep(&mut self, id: &DeviceId, asleep: bool) {
        self.layout.set_screen_asleep(id, asleep);
    }

    pub fn layout(&self) -> &SpaceLayout {
        &self.layout
    }

    pub fn focus(&self) -> &FocusState {
        &self.focus
    }

    pub fn cursor_px(&self) -> (f32, f32) {
        (self.cursor_x_px, self.cursor_y_px)
    }

    /// Takes the most recent zero-allocation edge-approach clear diagnostic, if any.
    pub fn take_last_edge_approach_clear(&mut self) -> Option<EdgeApproachClearDiag> {
        self.last_edge_approach_clear.take()
    }

    pub fn peer_state(&self, id: &DeviceId) -> Option<&PeerState> {
        self.peers.get(id)
    }

    pub const fn workspace_mode(&self) -> WorkspaceMode {
        self.workspace_mode
    }

    /// Switches `WorkspaceMode` (`Desk` vs `Portable`), clearing any stale pending edge dwell.
    pub fn set_workspace_mode(&mut self, mode: WorkspaceMode) -> Vec<EngineEffect> {
        self.handle(EngineInput::SetWorkspaceMode(mode))
    }

    /// Updates the optional modifier key that temporarily forces `SlideScreen` on edge push in `Desk` mode.
    pub fn set_slide_override_modifier(&mut self, modifier: Option<KeyCode>) {
        self.config.resistance.slide_override_modifier = modifier;
        self.resistance.set_slide_override_modifier(modifier);
    }

    /// Returns `true` when the temporary modifier-key `SlideScreen` override is currently held.
    pub fn is_slide_override_active(&self) -> bool {
        self.slide_override_active
            || self
                .resistance
                .config()
                .slide_override_modifier
                .is_some_and(|m| self.physical_held_keys.contains(&m))
    }

    /// Returns the raw saved per-peer [`CrossingMode`] ignoring `WorkspaceMode::Portable` and
    /// transient modifier overrides.
    pub fn configured_peer_crossing_mode(&self, id: &DeviceId) -> CrossingMode {
        if *id == self.local_device {
            return CrossingMode::Physical;
        }
        self.crossing_modes
            .get(id)
            .copied()
            .unwrap_or(CrossingMode::Physical)
    }

    /// Returns the effective [`CrossingMode`] for `id` under the active [`WorkspaceMode`]
    /// (in [`WorkspaceMode::Portable`], every remote peer resolves to [`CrossingMode::SlideScreen`]).
    pub fn peer_crossing_mode(&self, id: &DeviceId) -> CrossingMode {
        if *id == self.local_device {
            return CrossingMode::Physical;
        }
        if self.workspace_mode == WorkspaceMode::Portable {
            return CrossingMode::SlideScreen;
        }
        self.crossing_modes
            .get(id)
            .copied()
            .unwrap_or(CrossingMode::Physical)
    }

    /// Registers or updates a reachable-but-not-yet-connected (e.g. WAN on-demand) peer with its
    /// last-known 2D geometry so edge pushes pre-warm and slide in with `needs_connect: true`.
    pub fn upsert_reachable_peer(&mut self, placed: PlacedDevice) -> Result<(), CoreError> {
        let id = placed.info.id.clone();
        self.layout.upsert_device(placed)?;
        let is_new = !self.peers.contains_key(&id);
        let entry = self.peers.entry(id).or_default();
        entry.reachable = true;
        if is_new {
            entry.connected = false;
            entry.physical_capable = false;
        }
        Ok(())
    }

    /// Registers or updates an offline Personal Space peer in the 2D layout so it keeps its
    /// saved position and physical dimensions without accepting focus or edge crossings.
    pub fn upsert_offline_peer(&mut self, placed: PlacedDevice) -> Result<(), CoreError> {
        let id = placed.info.id.clone();
        if id == self.local_device {
            return Ok(());
        }
        self.layout.upsert_device(placed)?;
        let entry = self.peers.entry(id).or_default();
        if !entry.connected {
            entry.reachable = false;
            entry.physical_capable = false;
        }
        Ok(())
    }

    /// Updates whether `id` is reachable on demand (e.g. WAN relay/P2P presence).
    pub fn set_peer_reachable(&mut self, id: &DeviceId, reachable: bool) -> Vec<EngineEffect> {
        self.handle(EngineInput::SetPeerReachable {
            device: id.clone(),
            reachable,
        })
    }

    /// Configures whether `id` supports in-place `Physical` desk crossing / demotion.
    pub fn set_peer_physical_capable(&mut self, id: &DeviceId, capable: bool) {
        if let Some(peer) = self.peers.get_mut(id) {
            peer.physical_capable = capable;
        }
    }

    /// Configures whether `id` can accept remote display wake requests while asleep.
    pub fn set_peer_wakeable(&mut self, id: &DeviceId, wakeable: bool) {
        if let Some(peer) = self.peers.get_mut(id) {
            peer.wakeable = wakeable;
        }
    }

    /// Returns `true` when `id` is either actively connected or reachable on demand.
    pub fn is_peer_reachable(&self, id: &DeviceId) -> bool {
        *id == self.local_device
            || self
                .peers
                .get(id)
                .is_some_and(|p| p.connected || p.reachable)
    }

    /// Returns `true` when `id` is reachable on demand (e.g. WAN) without an active session yet.
    pub fn is_peer_dormant(&self, id: &DeviceId) -> bool {
        *id != self.local_device
            && self
                .peers
                .get(id)
                .is_some_and(|p| !p.connected && p.reachable)
    }

    /// Classifies `id`'s current availability (online, dormant WAN, asleep-but-wakeable, or offline).
    pub fn peer_availability(&self, id: &DeviceId) -> PeerAvailability {
        if *id == self.local_device {
            return PeerAvailability::Online;
        }
        let Some(placed) = self.layout.get(id) else {
            return PeerAvailability::Offline;
        };
        if !placed.info.role.accepts_edge_crossing() || self.layout.is_blocked(id) {
            return PeerAvailability::Offline;
        }
        let Some(peer) = self.peers.get(id) else {
            return PeerAvailability::Offline;
        };
        if !peer.connected && !peer.reachable {
            return PeerAvailability::Offline;
        }
        if self.layout.is_asleep(id) {
            if peer.wakeable {
                PeerAvailability::AsleepWakeable
            } else {
                PeerAvailability::Offline
            }
        } else if peer.connected {
            PeerAvailability::Online
        } else {
            PeerAvailability::Dormant
        }
    }

    /// Returns `true` when `target` can be demoted in-place from `SlideScreen` back to `Physical`.
    pub fn can_demote_slide_to_physical(&self, target: &DeviceId) -> bool {
        self.workspace_mode == WorkspaceMode::Desk
            && *target != self.local_device
            && self.is_peer_connected(target)
            && self.peers.get(target).is_some_and(|p| p.physical_capable)
            && !self.layout.is_asleep(target)
            && !self.layout.is_blocked(target)
            && !self.layout.is_blocked(&self.local_device)
            && self
                .layout
                .get(target)
                .is_some_and(|p| p.info.role.accepts_edge_crossing())
    }

    /// Promotes an active `Physical` control session in-place to `SlideScreen` ("拉入画面").
    pub fn promote_physical_to_slide(
        &mut self,
        edge: Option<Edge>,
        now_ms: u64,
    ) -> Vec<EngineEffect> {
        self.handle(EngineInput::PromotePhysicalToSlide { edge, now_ms })
    }

    /// Demotes an active `SlideScreen` or remote viewer session on a physical-capable peer
    /// in-place back to `Physical` ("放回原屏").
    pub fn demote_slide_to_physical(&mut self, now_ms: u64) -> Vec<EngineEffect> {
        self.handle(EngineInput::DemoteSlideToPhysical {
            entry_x_px: None,
            entry_y_px: None,
            now_ms,
        })
    }

    /// Demotes an explicit physical-capable peer (from Slide Viewport or Standalone Viewer)
    /// in-place back to `Physical` ("放回原屏").
    pub fn demote_target_to_physical(
        &mut self,
        target: DeviceId,
        now_ms: u64,
    ) -> Vec<EngineEffect> {
        self.handle(EngineInput::DemoteTargetToPhysical {
            target,
            entry_x_px: None,
            entry_y_px: None,
            now_ms,
        })
    }

    /// Synchronizes the engine's slide stack for `monitor_index` with a peer currently presented
    /// in the Slide Viewport (such as after handing off a Standalone Viewer via "切为滑入").
    pub fn sync_slide_viewport_target(
        &mut self,
        target: DeviceId,
        monitor_index: usize,
        edge: Option<Edge>,
        now_ms: u64,
    ) -> Vec<EngineEffect> {
        self.handle(EngineInput::SyncSlideViewportTarget {
            target,
            monitor_index,
            edge,
            now_ms,
        })
    }

    /// Exits the active `SlideScreen` stack on local physical monitor `monitor_index` without
    /// affecting sibling monitors' viewports.
    pub fn exit_slide_monitor(&mut self, monitor_index: usize, now_ms: u64) -> Vec<EngineEffect> {
        self.handle(EngineInput::ExitSlideMonitor {
            monitor_index,
            now_ms,
        })
    }

    /// Read-only probe for local OS file-drag edge approach: checks whether `(x_px, y_px)` moving
    /// by `(dx_px, dy_px)` is pushing against an `OsOuter` edge of the local monitor containing
    /// `(x_px, y_px)` that is occupied by a peer or portal slot, without mutating focus or
    /// triggering physical edge crossing.
    pub fn probe_local_drag_edge_target(
        &self,
        x_px: f32,
        y_px: f32,
        dx_px: f32,
        dy_px: f32,
    ) -> Option<(DeviceId, Edge, (f32, f32), bool)> {
        if self.focus.is_remote() {
            return None;
        }
        let local = self.layout.get(&self.local_device)?;
        let display = local.info.display;
        let union_max_x = (display.pixel_width.saturating_sub(1)) as f32;
        let union_max_y = (display.pixel_height.saturating_sub(1)) as f32;
        let cx = x_px.clamp(0.0, union_max_x);
        let cy = y_px.clamp(0.0, union_max_y);
        let monitor_index = local.monitor_index_at(cx, cy);
        if self.has_active_slide_on(monitor_index) {
            return None;
        }
        let (mx, my, mw, mh) = local.monitor_rect_f32(monitor_index);
        let min_x = mx;
        let min_y = my;
        let max_x = (mx + mw - 1.0).max(mx);
        let max_y = (my + mh - 1.0).max(my);
        let (edge, _) = detect_edge_push_on_monitor(
            local.monitors(),
            monitor_index,
            cx,
            cy,
            dx_px,
            dy_px,
            min_x,
            min_y,
            max_x,
            max_y,
            display.px_per_mm_x(),
            display.px_per_mm_y(),
        )?;
        let (crossing, segment, target_is_asleep) =
            self.resolve_local_edge_crossing_at(edge, cx, cy)?;
        Some((crossing.target_device, edge, segment, target_is_asleep))
    }

    /// Complete a file drag after the UI dwell. Re-resolve the seam so a
    /// layout edit cannot silently redirect the drag to another screen.
    pub fn cross_drag_edge(
        &mut self,
        target: &DeviceId,
        edge: Edge,
        cursor: (f32, f32),
        now_ms: u64,
    ) -> Vec<EngineEffect> {
        let mut effects = Vec::new();
        if !self.focus.is_remote()
            && self.effective_crossing_mode(target, true) == CrossingMode::Physical
            && let Some((crossing, _, false)) =
                self.resolve_local_edge_crossing_at(edge, cursor.0, cursor.1)
            && crossing.target_device == *target
        {
            self.pending_edge_crossing = None;
            self.transition_focus(
                target,
                crossing.entry_x_px,
                crossing.entry_y_px,
                FocusReason::EdgeCross(edge),
                now_ms,
                &mut effects,
            );
        }
        effects
    }

    /// Returns the active top `(target, dock_edge)` on local physical monitor `monitor_index`,
    /// or `None` when that monitor is displaying `LocalNative`.
    pub fn active_slide_on(&self, monitor_index: usize) -> Option<(&DeviceId, Edge)> {
        self.monitor_slides
            .get(&monitor_index)
            .and_then(|s| s.last())
            .map(|e| (&e.target, e.dock_edge))
    }

    /// Returns the full slide stack mounted on local physical monitor `monitor_index`.
    pub fn slide_stack_on(&self, monitor_index: usize) -> &[MonitorSlideEntry] {
        self.monitor_slides
            .get(&monitor_index)
            .map_or(&[], Vec::as_slice)
    }

    /// Returns the number of chained slide peers stacked on local monitor `monitor_index`.
    pub fn slide_stack_depth_on(&self, monitor_index: usize) -> usize {
        self.monitor_slides.get(&monitor_index).map_or(0, Vec::len)
    }

    /// Returns a snapshot of every active monitor's full slide stack (`[parent0, ..., active_top]`)
    /// so UI viewports always stay aligned with authoritative engine state across viewer handoffs
    /// and non-top parent evictions/disconnections.
    pub fn slide_stacks(&self) -> BTreeMap<usize, Vec<DeviceId>> {
        self.monitor_slides
            .iter()
            .filter(|(_, stack)| !stack.is_empty())
            .map(|(&mon_idx, stack)| {
                (
                    mon_idx,
                    stack.iter().map(|entry| entry.target.clone()).collect(),
                )
            })
            .collect()
    }

    /// Compares every active monitor's current slide stack against `published` without allocating,
    /// allowing `DeskHubRuntime` to skip stack snapshot allocations on hot pointer/tick paths.
    pub fn slide_stacks_equal(&self, published: &BTreeMap<usize, Vec<DeviceId>>) -> bool {
        let mut active_count = 0usize;
        for (&mon_idx, stack) in &self.monitor_slides {
            if stack.is_empty() {
                continue;
            }
            active_count += 1;
            let Some(pub_stack) = published.get(&mon_idx) else {
                return false;
            };
            if pub_stack.len() != stack.len()
                || pub_stack
                    .iter()
                    .zip(stack.iter())
                    .any(|(a, b)| *a != b.target)
            {
                return false;
            }
        }
        active_count == published.len()
    }

    /// Iterates over all local monitors currently displaying an active `SlideScreen` peer as
    /// `(monitor_index, target, dock_edge)` in ascending `monitor_index` order.
    pub fn active_slides(&self) -> impl Iterator<Item = (usize, &DeviceId, Edge)> {
        self.monitor_slides
            .iter()
            .filter_map(|(&mon_idx, stack)| {
                stack
                    .last()
                    .map(|entry| (mon_idx, &entry.target, entry.dock_edge))
            })
    }

    /// Returns `true` when any local physical monitor currently hosts an active `SlideScreen`.
    pub fn has_any_active_slide(&self) -> bool {
        self.monitor_slides.values().any(|s| !s.is_empty())
    }

    /// Returns the local physical monitor index currently displaying `target` at the top of its
    /// slide stack, if any.
    pub fn monitor_hosting_slide_peer(&self, target: &DeviceId) -> Option<usize> {
        self.monitor_slides
            .iter()
            .find(|(_, stack)| stack.last().is_some_and(|e| e.target == *target))
            .map(|(&mon_idx, _)| mon_idx)
    }

    /// Returns the zero-based local monitor index currently containing the local cursor.
    pub fn local_monitor_index_at_cursor(&self) -> usize {
        self.layout
            .get(&self.local_device)
            .map_or(0, |local| local.monitor_index_at(self.cursor_x_px, self.cursor_y_px))
    }

    /// Classifies `edge` of local physical monitor `monitor_index` at normalized perpendicular
    /// coordinate `cursor_frac` (`0.0..=1.0`) as [`MonitorEdgeKind::OsInternal`] or
    /// [`MonitorEdgeKind::OsOuter`].
    pub fn local_monitor_edge_kind(
        &self,
        monitor_index: usize,
        edge: Edge,
        cursor_frac: f32,
    ) -> MonitorEdgeKind {
        self.layout
            .get(&self.local_device)
            .map_or(MonitorEdgeKind::OsOuter, |local| {
                classify_monitor_edge(local.monitors(), monitor_index, edge, cursor_frac)
            })
    }

    /// Returns `true` when `return_edge` (i.e. `dock_edge.opposite()`) of local physical monitor
    /// `monitor_index` is occupied by an adjacent OS monitor (`OsInternal`).
    pub fn is_return_edge_occupied(&self, monitor_index: usize, return_edge: Edge) -> bool {
        self.layout
            .get(&self.local_device)
            .is_some_and(|local| monitor_edge_has_adjacent(local.monitors(), monitor_index, return_edge))
    }

    /// Returns `true` when `from_peer` (on remote `display_index`, pushing `push_edge` at
    /// `cursor_frac`) has an eligible chained `SlideScreen` neighbor in [`SpaceLayout`]
    /// (including offline/absent bridge-collapse and excluding peers already in
    /// `active_stack_monitor`'s slide stack).
    pub fn has_chained_slide_neighbor(
        &self,
        from_peer: &DeviceId,
        display_index: u32,
        push_edge: Edge,
        cursor_frac: f32,
        active_stack_monitor: Option<usize>,
    ) -> bool {
        self.resolve_chained_slide_neighbor(
            from_peer,
            display_index,
            push_edge,
            cursor_frac,
            active_stack_monitor,
        )
        .is_some()
    }

    /// Backwards-compatible accessor returning the top `(target, dock_edge)` of the most recently
    /// active slide monitor (or the first active monitor if any).
    pub fn active_slide(&self) -> Option<(&DeviceId, Edge)> {
        self.preferred_slide_monitor()
            .and_then(|mon_idx| self.active_slide_on(mon_idx))
    }

    /// Returns the number of chained slide peers stacked on the preferred active slide monitor
    /// (`0` when no slide is active).
    pub fn slide_stack_depth(&self) -> usize {
        self.preferred_slide_monitor()
            .map_or(0, |mon_idx| self.slide_stack_depth_on(mon_idx))
    }

    pub fn set_idle_timeout(&mut self, id: &DeviceId, timeout_ms: Option<u64>) {
        if let Some(peer) = self.peers.get_mut(id) {
            peer.idle_timeout_ms = timeout_ms;
        }
    }

    pub fn set_active_timeout(&mut self, id: &DeviceId, timeout_ms: Option<u64>) {
        if let Some(peer) = self.peers.get_mut(id) {
            peer.active_timeout_ms = timeout_ms;
        }
    }

    pub fn remote_held_keys(&self) -> &[KeyCode] {
        self.remote_held_keys.as_slice()
    }

    /// Returns the canonical 8-bit bitmask of currently held remote modifier keys.
    pub fn remote_modifier_mask(&self) -> u8 {
        modifier_mask_from_keys(self.remote_held_keys.as_slice())
    }

    /// Returns the canonical 8-bit bitmask of currently held remote-window modifier keys.
    pub fn remote_window_modifier_mask(&self) -> u8 {
        modifier_mask_from_keys(self.remote_window_held_keys.as_slice())
    }

    pub fn remote_held_buttons(&self) -> &[MouseButton] {
        self.remote_held_buttons.as_slice()
    }

    pub fn remote_window_target(&self) -> Option<&DeviceId> {
        self.remote_window_target.as_ref()
    }

    pub const fn remote_window_keyboard_capture(&self) -> bool {
        self.remote_window_kb_capture
    }

    pub const fn remote_window_relative_lock(&self) -> bool {
        self.remote_window_relative_lock
    }

    pub fn remote_window_held_keys(&self) -> &[KeyCode] {
        self.remote_window_held_keys.as_slice()
    }

    pub fn remote_window_held_buttons(&self) -> &[MouseButton] {
        self.remote_window_held_buttons.as_slice()
    }

    pub fn clipboard(&self) -> &ClipboardCoordinator {
        &self.clipboard
    }

    pub fn clipboard_mut(&mut self) -> &mut ClipboardCoordinator {
        &mut self.clipboard
    }

    pub fn shelf(&self) -> &SpatialShelf {
        &self.shelf
    }

    pub fn streams(&self) -> impl Iterator<Item = &StreamRoute> {
        self.streams.values()
    }

    /// Dynamically adds or updates a peer device at exact physical millimeter coordinates.
    pub fn upsert_peer_device(
        &mut self,
        placed: PlacedDevice,
        now_ms: u64,
    ) -> Result<(), CoreError> {
        let id = placed.info.id.clone();
        self.layout.upsert_device(placed)?;
        let entry = self.peers.entry(id).or_default();
        entry.connected = true;
        entry.last_heartbeat_ms = now_ms;
        Ok(())
    }

    /// Dynamically places or moves a peer flush against the local display's `edge`.
    pub fn place_or_move_peer_relative(
        &mut self,
        device: DeviceInfo,
        edge: Edge,
        alignment: Alignment,
        now_ms: u64,
    ) -> Result<PlacedDevice, CoreError> {
        let id = device.id.clone();
        let placed =
            self.layout
                .place_or_move_relative(device, &self.local_device, edge, alignment)?;
        let entry = self.peers.entry(id).or_default();
        entry.connected = true;
        entry.last_heartbeat_ms = now_ms;
        Ok(placed)
    }

    /// Live-updates a device's physical millimeter origin in the Desk Space topology.
    pub fn update_device_position(
        &mut self,
        id: &DeviceId,
        origin_x_mm: f32,
        origin_y_mm: f32,
    ) -> Result<(), CoreError> {
        self.layout.set_device_position(id, origin_x_mm, origin_y_mm)
    }

    /// Live-updates a device's display resolution, DPI scale, and physical dimensions
    /// without dropping the active session or resetting focus.
    pub fn update_device_display(
        &mut self,
        id: &DeviceId,
        display: DisplaySpec,
    ) -> Result<(), CoreError> {
        self.update_desktop(id, display, Vec::new())
    }

    /// Apply the union and panel bounds as one update, including changes
    /// that preserve the total resolution but move the primary monitor.
    pub fn update_desktop(
        &mut self,
        id: &DeviceId,
        display: DisplaySpec,
        monitors: Vec<unbezel_proto::MonitorRect>,
    ) -> Result<(), CoreError> {
        self.layout.update_desktop(id, display, monitors)?;
        self.resistance.reset_push();
        self.pending_edge_crossing = None;
        if self.focus.active_device == *id {
            let max_x = display.pixel_width.saturating_sub(1) as f32;
            let max_y = display.pixel_height.saturating_sub(1) as f32;
            self.cursor_x_px = self.cursor_x_px.clamp(0.0, max_x);
            self.cursor_y_px = self.cursor_y_px.clamp(0.0, max_y);
            if let Some(device) = self.layout.get(id)
                && !device.contains_pixel(self.cursor_x_px, self.cursor_y_px)
            {
                (self.cursor_x_px, self.cursor_y_px) = device.primary_center();
            }
        }
        if *id == self.local_device {
            self.last_local_monitor_index =
                self.normalize_local_monitor_index(self.last_local_monitor_index);
        }
        Ok(())
    }

    /// Removes a peer from the Desk Space topology, safely reclaiming local focus if needed.
    pub fn remove_peer_device(&mut self, id: &DeviceId, now_ms: u64) -> Vec<EngineEffect> {
        let mut effects = Vec::new();
        if *id == self.local_device {
            return effects;
        }
        self.handle_peer_lost(id, FocusReason::PeerDisconnected, now_ms, &mut effects);
        self.peers.remove(id);
        self.layout.remove_device(id);
        effects
    }

    /// Live-updates edge crossing dwell resistance (`0` = instant seamless crossing).
    pub fn set_edge_dwell_ms(&mut self, dwell_ms: u64) {
        self.config.resistance.dwell_ms = dwell_ms;
        self.resistance.set_dwell_ms(dwell_ms);
        self.pending_edge_crossing = None;
    }

    /// Returns the next monotonic millisecond timestamp at which an active stationary edge dwell
    /// should be woken via [`EngineInput::Tick`] (pre-warm milestone for `SlideScreen`, then full
    /// dwell completion) so resting the pointer at a screen edge triggers cleanly without requiring
    /// continued pointer jitter.
    pub fn next_edge_dwell_wakeup_ms(&self) -> Option<u64> {
        if self.focus.is_remote() {
            return None;
        }
        let pending = self.pending_edge_crossing.as_ref()?;
        if self.has_active_slide_on(pending.monitor_index) {
            return None;
        }
        let eligible = if pending.target_is_slide {
            if pending.target_is_asleep {
                self.is_peer_wakeable(&pending.crossing.target_device)
            } else {
                self.is_peer_slide_eligible(&pending.crossing.target_device)
            }
        } else {
            self.is_peer_connected(&pending.crossing.target_device)
                && !self.layout.is_asleep(&pending.crossing.target_device)
        };
        if !eligible {
            return None;
        }
        let (push_edge, started_at_ms) = self.resistance.pending_push()?;
        if push_edge != pending.edge {
            return None;
        }
        let dwell_ms = self.resistance.effective_dwell_ms(pending.target_is_slide);
        if dwell_ms == 0 {
            return Some(started_at_ms);
        }
        if pending.target_is_slide && self.active_approach_progress < 0.25 {
            // Wake once around ~30% dwell to light the edge pre-warm glow & start 0-RTT stream.
            let prewarm_offset = ((dwell_ms * 3) / 10).clamp(20, dwell_ms.saturating_sub(1).max(1));
            return Some(started_at_ms.saturating_add(prewarm_offset));
        }
        Some(started_at_ms.saturating_add(dwell_ms))
    }

    /// Updates local display geometry metadata if needed (e.g., device ID rename while idle).
    pub fn layout_devices(&self) -> Vec<PlacedDevice> {
        self.layout.devices().cloned().collect()
    }

    /// Processes a single event and returns all deterministic side effects to execute.
    pub fn handle(&mut self, input: EngineInput) -> Vec<EngineEffect> {
        let mut effects = Vec::new();
        self.handle_into(input, &mut effects);
        effects
    }

    /// Zero-allocation hot-path variant of [`Self::handle`] that writes emitted effects into
    /// a caller-owned reusable buffer (clearing it first).
    #[allow(clippy::too_many_lines)]
    pub fn handle_into(&mut self, input: EngineInput, effects: &mut Vec<EngineEffect>) {
        effects.clear();
        match input {
            EngineInput::PeerConnected { device, now_ms }
            | EngineInput::HeartbeatReceived { device, now_ms } => {
                if let Some(peer) = self.peers.get_mut(&device) {
                    peer.connected = true;
                    peer.last_heartbeat_ms = now_ms;
                }
            }
            EngineInput::PeerDisconnected { device, now_ms } => {
                self.handle_peer_lost(&device, FocusReason::PeerDisconnected, now_ms, effects);
            }
            EngineInput::Tick { now_ms } => {
                self.prune_unplugged_monitor_slides(effects);
                self.check_heartbeat_timeouts(now_ms, effects);
                self.check_pending_edge_dwell(now_ms, effects);
            }
            EngineInput::LocalPointerMove {
                x_px,
                y_px,
                dx_px,
                dy_px,
                now_ms,
            } => {
                self.handle_local_pointer_move(x_px, y_px, dx_px, dy_px, now_ms, effects);
            }
            EngineInput::RemotePointerDelta {
                dx_px,
                dy_px,
                now_ms,
            } => {
                self.handle_remote_pointer_delta(dx_px, dy_px, now_ms, effects);
            }
            EngineInput::LocalKey {
                code,
                state,
                now_ms,
            } => {
                self.handle_local_key(code, state, now_ms, effects);
            }
            EngineInput::LocalMouseButton { button, state } => {
                self.handle_local_mouse_button(button, state, effects);
            }
            EngineInput::SetFullscreen { device, fullscreen } => {
                if let Some(peer) = self.peers.get_mut(&device) {
                    peer.fullscreen_active = fullscreen;
                }
            }
            EngineInput::SetForegroundApp { device, app_name } => {
                if let Some(peer) = self.peers.get_mut(&device) {
                    peer.foreground_app.clone_from(&app_name);
                }
                if self.focus.active_device == device {
                    self.focus.foreground_app = app_name;
                }
            }
            EngineInput::FocusDevice { target, now_ms } => {
                self.handle_explicit_focus(&target, now_ms, effects);
            }
            EngineInput::SetPeerCrossingMode { device, mode } => {
                self.handle_set_peer_crossing_mode(device, mode, effects);
            }
            EngineInput::SetWorkspaceMode(mode) => {
                self.handle_set_workspace_mode(mode, effects);
            }
            EngineInput::SetSlideOverrideActive { active } => {
                self.handle_set_slide_override_active(active, effects);
            }
            EngineInput::SetPeerReachable { device, reachable } => {
                self.handle_set_peer_reachable(&device, reachable, effects);
            }
            EngineInput::PromotePhysicalToSlide { edge, now_ms } => {
                self.handle_promote_physical_to_slide(edge, now_ms, effects);
            }
            EngineInput::DemoteSlideToPhysical {
                entry_x_px,
                entry_y_px,
                now_ms,
            } => {
                self.handle_demote_slide_to_physical(None, entry_x_px, entry_y_px, now_ms, effects);
            }
            EngineInput::DemoteTargetToPhysical {
                target,
                entry_x_px,
                entry_y_px,
                now_ms,
            } => {
                self.handle_demote_slide_to_physical(
                    Some(target),
                    entry_x_px,
                    entry_y_px,
                    now_ms,
                    effects,
                );
            }
            EngineInput::SyncSlideViewportTarget {
                target,
                monitor_index,
                edge,
                now_ms,
            } => {
                self.handle_sync_slide_viewport_target(
                    target,
                    monitor_index,
                    edge,
                    now_ms,
                    effects,
                );
            }
            EngineInput::ExitSlideMonitor {
                monitor_index,
                now_ms,
            } => {
                self.handle_exit_slide_monitor(monitor_index, now_ms, effects);
            }
            EngineInput::WakeDisplayResult {
                device,
                result,
                now_ms: _,
            } => {
                self.handle_wake_display_result(&device, result, effects);
            }
            EngineInput::EmergencyEscape { now_ms } => {
                if let Some((_, edge)) = self.active_slide() {
                    self.resistance.record_manual_cross_same_edge(edge, now_ms);
                }
                self.exit_all_slides(false, effects);
                self.release_remote_window_control(effects);
                self.reclaim_local_focus(FocusReason::EmergencyEscape, now_ms, effects);
            }
            EngineInput::SetRemoteWindowControl {
                target,
                keyboard_capture,
                now_ms,
            } => {
                self.handle_set_remote_window_control(target, keyboard_capture, now_ms, effects);
            }
            EngineInput::SetRemoteWindowRelativeLock {
                target,
                locked,
                now_ms,
            } => {
                self.handle_set_remote_window_relative_lock(target, locked, now_ms, effects);
            }
            EngineInput::RemoteWindowPointerMove { target, x_px, y_px } => {
                self.handle_remote_window_pointer_move(&target, x_px, y_px, effects);
            }
            EngineInput::RemoteWindowMouseButton {
                target,
                x_px,
                y_px,
                button,
                state,
            } => {
                self.handle_remote_window_mouse_button(target, x_px, y_px, button, state, effects);
            }
            EngineInput::RemoteWindowScroll {
                target,
                x_px,
                y_px,
                dx,
                dy,
            } => {
                self.handle_remote_window_scroll(target, x_px, y_px, dx, dy, effects);
            }
            EngineInput::RemoteWindowHotkey {
                target,
                modifiers,
                key,
            } => {
                self.handle_remote_window_hotkey(target, &modifiers, key, effects);
            }
            EngineInput::RemoteWindowPointerDelta { target, dx, dy } => {
                self.handle_remote_window_pointer_delta(&target, dx, dy, effects);
            }
            EngineInput::RemoteWindowRelativeMouseButton {
                target,
                button,
                state,
            } => {
                self.handle_remote_window_relative_mouse_button(target, button, state, effects);
            }
            EngineInput::RemoteWindowRelativeScroll { target, dx, dy } => {
                self.handle_remote_window_relative_scroll(target, dx, dy, effects);
            }
            EngineInput::RemoteWindowInputText { target, text } => {
                self.handle_remote_window_input_text(target, text, effects);
            }
            EngineInput::SlideCrossOuterEdge {
                monitor_index,
                edge,
                display_index,
                cursor_frac,
                now_ms,
            } => {
                self.handle_slide_cross_outer_edge(
                    monitor_index,
                    edge,
                    display_index,
                    cursor_frac,
                    now_ms,
                    effects,
                );
            }
            payload_or_stream => self.handle_payload_or_stream(payload_or_stream, effects),
        }
    }

    fn handle_payload_or_stream(&mut self, input: EngineInput, effects: &mut Vec<EngineEffect>) {
        match input {
            EngineInput::LocalClipboardChanged {
                mime_types,
                total_bytes,
            } => {
                let offer = self.clipboard.publish_local(
                    self.local_device.clone(),
                    mime_types,
                    total_bytes,
                );
                effects.push(EngineEffect::BroadcastControl {
                    message: ControlMessage::ClipboardOffer(offer),
                });
            }
            EngineInput::RemoteClipboardOffer(offer) => {
                let _ = self.clipboard.accept_remote(offer);
            }
            EngineInput::RequestClipboardPaste {
                requester,
                mime_type,
            } => {
                if let Some(offer) = self.clipboard.resolve_paste(&requester, &mime_type) {
                    effects.push(EngineEffect::FetchClipboardPayload {
                        from: offer.source.clone(),
                        to: requester,
                        offer_id: offer.id,
                        mime_type,
                    });
                }
            }
            EngineInput::EdgeShelfDrop {
                edge,
                entries,
                now_ms,
            } => {
                // The local process owns the staged paths even when input focus is remote.
                let item = self
                    .shelf
                    .park_files(self.local_device.clone(), edge, entries, now_ms);
                effects.push(EngineEffect::BroadcastControl {
                    message: ControlMessage::ShelfPark(item),
                });
                effects.push(EngineEffect::ShelfUpdated {
                    count: self.shelf.items().len(),
                });
            }
            EngineInput::ShelfTake { payload_id, target } => {
                if let Some(item) = self.shelf.take(payload_id) {
                    effects.push(EngineEffect::BroadcastControl {
                        message: ControlMessage::ShelfTake {
                            payload_id: item.offer.id,
                            target,
                        },
                    });
                    effects.push(EngineEffect::ShelfUpdated {
                        count: self.shelf.items().len(),
                    });
                }
            }
            EngineInput::SetStreamRoute(route) => {
                self.streams.insert(route.id, route.clone());
                effects.push(EngineEffect::BroadcastControl {
                    message: ControlMessage::StreamRouteUpdate(route),
                });
            }
            _ => {}
        }
    }

    fn check_heartbeat_timeouts(&mut self, now_ms: u64, effects: &mut Vec<EngineEffect>) {
        let timed_out: Vec<DeviceId> = self
            .peers
            .iter()
            .filter(|(id, peer)| {
                let is_active = **id == self.focus.active_device
                    || self.remote_window_target.as_ref() == Some(*id)
                    || self.is_peer_in_any_slide(id);
                let timeout = if is_active {
                    peer.active_timeout_ms
                        .unwrap_or(self.config.heartbeat_timeout_ms)
                        .max(self.config.heartbeat_timeout_ms)
                } else {
                    peer.idle_timeout_ms.unwrap_or(self.config.heartbeat_timeout_ms)
                };
                **id != self.local_device
                    && peer.connected
                    && now_ms.saturating_sub(peer.last_heartbeat_ms) > timeout
            })
            .map(|(id, _)| id.clone())
            .collect();

        for device in timed_out {
            self.handle_peer_lost(&device, FocusReason::HeartbeatTimeout, now_ms, effects);
        }
    }

    fn check_pending_edge_dwell(&mut self, now_ms: u64, effects: &mut Vec<EngineEffect>) {
        if self.focus.is_remote() {
            self.pending_edge_crossing = None;
            return;
        }
        let Some(pending) = self.pending_edge_crossing.clone() else {
            return;
        };
        if self.has_active_slide_on(pending.monitor_index) {
            let push_state = self.resistance.pending_push_state();
            self.pending_edge_crossing = None;
            self.resistance.reset_push();
            self.clear_edge_approach_with_diag(
                EdgeApproachClearReason::ActiveSlideOnMonitor,
                0.0,
                0.0,
                now_ms,
                push_state,
                true,
                effects,
            );
            return;
        }
        let Some((push_edge, started_at_ms, accumulated_mm)) = self.resistance.pending_push_state()
        else {
            self.pending_edge_crossing = None;
            self.clear_edge_approach_with_diag(
                EdgeApproachClearReason::TickNoPendingPush,
                0.0,
                0.0,
                now_ms,
                None,
                true,
                effects,
            );
            return;
        };
        let target = &pending.crossing.target_device;
        let dwell_ms = self.resistance.effective_dwell_ms(pending.target_is_slide);
        // Cancel stale stationary dwells after a long silence/sleep jump (never past the active
        // heartbeat watchdog) so a delayed Tick cannot surprise-cross into a silent peer.
        let stale_after_ms = dwell_ms
            .saturating_add(500)
            .min(self.config.heartbeat_timeout_ms);
        let effective_is_slide =
            self.effective_crossing_mode(target, true) == CrossingMode::SlideScreen;
        let target_still_valid = if pending.target_is_slide {
            effective_is_slide
                && if pending.target_is_asleep || self.layout.is_asleep(target) {
                    self.is_peer_wakeable(target)
                } else {
                    self.is_peer_slide_eligible(target)
                }
        } else {
            !effective_is_slide
                && self.is_peer_connected(target)
                && !self.layout.is_asleep(target)
        };
        if !target_still_valid
            || push_edge != pending.edge
            || now_ms.saturating_sub(started_at_ms) >= stale_after_ms
        {
            let clear_reason = if target_still_valid {
                EdgeApproachClearReason::TickStale
            } else {
                EdgeApproachClearReason::TickNotEligible
            };
            self.pending_edge_crossing = None;
            self.resistance.reset_push();
            self.clear_edge_approach_with_diag(
                clear_reason,
                0.0,
                0.0,
                now_ms,
                Some((push_edge, started_at_ms, accumulated_mm)),
                true,
                effects,
            );
            return;
        }
        let fullscreen = self
            .peers
            .get(&self.local_device)
            .is_some_and(|p| p.fullscreen_active);
        let target_is_asleep = self.layout.is_asleep(target);
        let _ = self.evaluate_crossing_attempt(
            pending.crossing,
            pending.edge,
            pending.monitor_index,
            0.0,
            0.0,
            0.0,
            now_ms,
            fullscreen,
            false,
            true,
            pending.segment,
            target_is_asleep,
            effects,
        );
    }

    fn handle_peer_lost(
        &mut self,
        device: &DeviceId,
        reason: FocusReason,
        now_ms: u64,
        effects: &mut Vec<EngineEffect>,
    ) {
        if *device == self.local_device {
            return;
        }
        self.clipboard.forget_source(device);
        if let Some(peer) = self.peers.get_mut(device) {
            peer.connected = false;
        }
        if self.remote_window_target.as_ref() == Some(device) {
            self.release_remote_window_control(effects);
        }
        let push_state = self.resistance.pending_push_state();
        if self
            .pending_edge_crossing
            .as_ref()
            .is_some_and(|p| p.crossing.target_device == *device)
        {
            self.pending_edge_crossing = None;
            self.resistance.reset_push();
        }
        if self
            .active_approach
            .as_ref()
            .is_some_and(|(id, _, _, _, _)| id == device)
        {
            self.clear_edge_approach_with_diag(
                EdgeApproachClearReason::ModeOrLayoutChanged,
                0.0,
                0.0,
                now_ms,
                push_state,
                false,
                effects,
            );
        }
        self.evict_peer_from_slides(device, None, true, effects);
        if self.focus.active_device == *device {
            effects.push(EngineEffect::DiagnosticWarning(format!(
                "peer `{device}` lost ({reason:?}); reclaiming local focus and releasing {} held key(s)",
                self.remote_held_keys.len()
            )));
            self.reclaim_local_focus(reason, now_ms, effects);
        }
    }

    #[allow(clippy::too_many_lines)]
    fn handle_local_pointer_move(
        &mut self,
        x_px: f32,
        y_px: f32,
        dx_px: f32,
        dy_px: f32,
        now_ms: u64,
        effects: &mut Vec<EngineEffect>,
    ) {
        if self.focus.is_remote() {
            self.handle_remote_pointer_delta(dx_px, dy_px, now_ms, effects);
            return;
        }
        if self.remote_window_relative_lock
            && let Some(target) = self.remote_window_target.clone()
        {
            if dx_px.is_finite() && dy_px.is_finite() && (dx_px != 0.0 || dy_px != 0.0) {
                self.datagram_seq = self.datagram_seq.wrapping_add(1);
                effects.push(EngineEffect::SendDatagram {
                    target,
                    frame: DatagramFrame::PointerDelta {
                        seq: self.datagram_seq,
                        dx: dx_px,
                        dy: dy_px,
                    },
                });
            }
            return;
        }

        let Some(local) = self.layout.get(&self.local_device) else {
            return;
        };
        let display = local.info.display;
        let union_max_x = (display.pixel_width.saturating_sub(1)) as f32;
        let union_max_y = (display.pixel_height.saturating_sub(1)) as f32;
        self.cursor_x_px = x_px.clamp(0.0, union_max_x);
        self.cursor_y_px = y_px.clamp(0.0, union_max_y);

        let prev_monitor_index = self.last_local_monitor_index;
        let monitor_index = local.monitor_index_at(self.cursor_x_px, self.cursor_y_px);
        self.last_local_monitor_index = monitor_index;

        // When crossing from a monitor hosting an active full-display `SlideScreen` across its
        // `OsInternal` return seam into an adjacent local monitor (e.g. B -> A in `[A | B] - C`),
        // offer a 3-second clickable cobalt exit light strip on the destination monitor's exit edge.
        if prev_monitor_index != monitor_index
            && let Some((slide_target, dock_edge)) = self.active_slide_on(prev_monitor_index)
        {
            let is_phone = self
                .layout
                .get(slide_target)
                .is_some_and(|n| matches!(n.info.platform, Platform::Android | Platform::Ios));
            if !is_phone {
                let return_edge = dock_edge.opposite();
                let exit_edge = return_edge.opposite();
                let (sx, sy, sw, sh) = local.monitor_rect_f32(prev_monitor_index);
                let src_frac = if return_edge.is_horizontal_crossing() {
                    ((self.cursor_y_px - sy) / sh.max(1.0)).clamp(0.0, 1.0)
                } else {
                    ((self.cursor_x_px - sx) / sw.max(1.0)).clamp(0.0, 1.0)
                };
                let (ex, ey, ew, eh) = local.monitor_rect_f32(monitor_index);
                let anchor_frac = if exit_edge.is_horizontal_crossing() {
                    ((self.cursor_y_px - ey) / eh.max(1.0)).clamp(0.0, 1.0)
                } else {
                    ((self.cursor_x_px - ex) / ew.max(1.0)).clamp(0.0, 1.0)
                };
                let src_touches_dst = classify_monitor_edge(
                    local.monitors(),
                    prev_monitor_index,
                    return_edge,
                    src_frac,
                ) == MonitorEdgeKind::OsInternal {
                    neighbor_monitor: monitor_index,
                };
                let dst_touches_src = classify_monitor_edge(
                    local.monitors(),
                    monitor_index,
                    exit_edge,
                    anchor_frac,
                ) == MonitorEdgeKind::OsInternal {
                    neighbor_monitor: prev_monitor_index,
                };
                if src_touches_dst || dst_touches_src {
                    effects.push(EngineEffect::SlideReturnStripOffered {
                        target: slide_target.clone(),
                        source_monitor_index: prev_monitor_index,
                        exit_monitor_index: monitor_index,
                        exit_edge,
                        anchor_frac,
                    });
                }
            }
        }

        // While THIS local monitor hosts an active `SlideScreen` viewport, its unlocked cursor
        // is owned by the viewport (pointer mapping, HUD hover, IME, file drop, internal monitor
        // seams, and outer-edge routing); suppress local edge probes on this monitor ONLY so
        // sibling `LocalNative` monitors remain independently crossable!
        if self.has_active_slide_on(monitor_index) {
            let push_state = self.resistance.pending_push_state();
            self.resistance.reset_push();
            self.pending_edge_crossing = None;
            self.clear_edge_approach_with_diag(
                EdgeApproachClearReason::ActiveSlideOnMonitor,
                dx_px,
                dy_px,
                now_ms,
                push_state,
                false,
                effects,
            );
            return;
        }

        let (mx, my, mw, mh) = local.monitor_rect_f32(monitor_index);
        let min_x = mx;
        let min_y = my;
        let max_x = (mx + mw - 1.0).max(mx);
        let max_y = (my + mh - 1.0).max(my);

        // Detect edge pushes against THIS specific monitor's rect boundaries with P0 OS-Internal
        // priority (if the edge touches an adjacent OS monitor, yield immediately to OS crossing).
        let edge_push = detect_edge_push_on_monitor(
            local.monitors(),
            monitor_index,
            self.cursor_x_px,
            self.cursor_y_px,
            dx_px,
            dy_px,
            min_x,
            min_y,
            max_x,
            max_y,
            display.px_per_mm_x(),
            display.px_per_mm_y(),
        );

        let Some((edge, push_mm)) = edge_push else {
            let clear_reason = self
                .active_approach
                .as_ref()
                .map_or(EdgeApproachClearReason::EdgePushNone, |&(_, active_edge, active_mon, _, _)| {
                    classify_edge_push_miss(
                        local.monitors(),
                        monitor_index,
                        active_mon,
                        active_edge,
                        self.cursor_x_px,
                        self.cursor_y_px,
                        dx_px,
                        dy_px,
                        min_x,
                        min_y,
                        max_x,
                        max_y,
                    )
                });
            let push_state = self.resistance.pending_push_state();
            self.resistance.reset_push();
            self.pending_edge_crossing = None;
            self.clear_edge_approach_with_diag(
                clear_reason,
                dx_px,
                dy_px,
                now_ms,
                push_state,
                false,
                effects,
            );
            return;
        };

        let resolved = self.resolve_local_edge_crossing(edge);
        let Some((crossing, segment, target_is_asleep)) = resolved else {
            let push_state = self.resistance.pending_push_state();
            self.resistance.reset_push();
            self.pending_edge_crossing = None;
            self.clear_edge_approach_with_diag(
                EdgeApproachClearReason::NoCrossingTarget,
                dx_px,
                dy_px,
                now_ms,
                push_state,
                false,
                effects,
            );
            return;
        };

        let target_is_slide =
            self.effective_crossing_mode(&crossing.target_device, true) == CrossingMode::SlideScreen;
        if target_is_slide
            && !self.is_slide_override_active()
            && self.is_in_local_slide_corner_guard(monitor_index, edge)
        {
            let push_state = self.resistance.pending_push_state();
            self.resistance.reset_push();
            self.pending_edge_crossing = None;
            self.clear_edge_approach_with_diag(
                EdgeApproachClearReason::CornerGuard,
                dx_px,
                dy_px,
                now_ms,
                push_state,
                false,
                effects,
            );
            return;
        }

        // Switching between different targets or different local monitors starts a fresh dwell.
        if self.pending_edge_crossing.as_ref().is_some_and(|p| {
            p.crossing.target_device != crossing.target_device
                || p.monitor_index != monitor_index
        }) {
            self.resistance.reset_push();
        }

        let fullscreen = self
            .peers
            .get(&self.local_device)
            .is_some_and(|p| p.fullscreen_active);
        let _ = self.evaluate_crossing_attempt(
            crossing,
            edge,
            monitor_index,
            push_mm,
            dx_px,
            dy_px,
            now_ms,
            fullscreen,
            false,
            false,
            segment,
            target_is_asleep,
            effects,
        );
    }

    fn resolve_local_edge_crossing(
        &self,
        edge: Edge,
    ) -> Option<(crate::layout::CrossingMatch, (f32, f32), bool)> {
        self.resolve_local_edge_crossing_at(edge, self.cursor_x_px, self.cursor_y_px)
    }

    fn resolve_local_edge_crossing_at(
        &self,
        edge: Edge,
        cx: f32,
        cy: f32,
    ) -> Option<(crate::layout::CrossingMatch, (f32, f32), bool)> {
        let local_id = &self.local_device;
        let is_wakeable_slide = |id: &DeviceId| {
            self.layout.is_asleep(id)
                && self.is_peer_wakeable(id)
                && self.effective_crossing_mode(id, true) == CrossingMode::SlideScreen
        };
        let is_any_edge_candidate =
            |id: &DeviceId| self.is_peer_slide_eligible(id) || is_wakeable_slide(id);

        let shared_neighbors =
            self.layout
                .same_edge_neighbor_count(local_id, edge, true, is_any_edge_candidate);
        let strict_perp = shared_neighbors > 1;

        // Pass 1a: Awake exact or chain-bridged neighbors in global 2D coordinates.
        if let Some(crossing) =
            self.layout
                .find_crossing_strict(local_id, edge, cx, cy, false, strict_perp, |id| {
                    self.is_peer_slide_eligible(id)
                })
        {
            let segment = self.layout.edge_approach_segment(
                local_id,
                &crossing.target_device,
                edge,
                cx,
                cy,
                true,
                is_any_edge_candidate,
            );
            return Some((crossing, segment, false));
        }

        // Pass 1b: Exact asleep-but-wakeable `SlideScreen` neighbors BEFORE any full-edge
        // fallback, so an awake neighbor on another part of the same edge can never steal pushes
        // aimed directly at an asleep wakeable neighbor.
        if let Some(crossing) = self.layout.find_crossing_strict(
            local_id,
            edge,
            cx,
            cy,
            true,
            strict_perp,
            is_wakeable_slide,
        ) {
            let segment = self.layout.edge_approach_segment(
                local_id,
                &crossing.target_device,
                edge,
                cx,
                cy,
                true,
                is_any_edge_candidate,
            );
            return Some((crossing, segment, true));
        }

        // Pass 2: Full-edge `SlideScreen` fallback ONLY when at most 1 eligible neighbor shares
        // `edge` (preserving full-edge accessibility for a single smaller phone/laptop while
        // ensuring uncovered gaps between multiple stacked peers stay empty and never trigger
        // misleading full-edge highlights or wrong-neighbor captures).
        if strict_perp {
            return None;
        }

        if let Some(crossing) = self
            .layout
            .find_slide_edge_fallback(local_id, edge, cx, cy, |id| {
                self.is_peer_slide_eligible(id)
                    && self.effective_crossing_mode(id, true) == CrossingMode::SlideScreen
            })
        {
            return Some((crossing, (0.0, 1.0), true));
        }
        None
    }

    #[allow(clippy::too_many_lines)]
    fn handle_remote_pointer_delta(
        &mut self,
        dx_px: f32,
        dy_px: f32,
        now_ms: u64,
        effects: &mut Vec<EngineEffect>,
    ) {
        if !self.focus.is_remote() {
            if self.remote_window_relative_lock
                && let Some(target) = self.remote_window_target.clone()
                && dx_px.is_finite()
                && dy_px.is_finite()
                && (dx_px != 0.0 || dy_px != 0.0)
            {
                self.datagram_seq = self.datagram_seq.wrapping_add(1);
                effects.push(EngineEffect::SendDatagram {
                    target,
                    frame: DatagramFrame::PointerDelta {
                        seq: self.datagram_seq,
                        dx: dx_px,
                        dy: dy_px,
                    },
                });
            }
            return;
        }
        let active_id = self.focus.active_device.clone();
        let Some(active) = self.layout.get(&active_id) else {
            return;
        };
        let display = active.info.display;
        let max_x = (display.pixel_width.saturating_sub(1)) as f32;
        let max_y = (display.pixel_height.saturating_sub(1)) as f32;

        let tentative_x = self.cursor_x_px + dx_px;
        let tentative_y = self.cursor_y_px + dy_px;

        let overshot = if tentative_x < 0.0 && dx_px < 0.0 {
            Some((Edge::Left, (-tentative_x) / display.px_per_mm_x()))
        } else if tentative_x > max_x && dx_px > 0.0 {
            Some((Edge::Right, (tentative_x - max_x) / display.px_per_mm_x()))
        } else if tentative_y < 0.0 && dy_px < 0.0 {
            Some((Edge::Top, (-tentative_y) / display.px_per_mm_y()))
        } else if tentative_y > max_y && dy_px > 0.0 {
            Some((Edge::Bottom, (tentative_y - max_y) / display.px_per_mm_y()))
        } else {
            None
        };

        let from = (self.cursor_x_px, self.cursor_y_px);
        let to = (tentative_x.clamp(0.0, max_x), tentative_y.clamp(0.0, max_y));
        let clipped = active.clip_motion(from, to);
        (self.cursor_x_px, self.cursor_y_px) = clipped;
        let (dx_px, dy_px) = if clipped == to {
            (dx_px, dy_px)
        } else {
            (clipped.0 - from.0, clipped.1 - from.1)
        };

        if clipped == to
            && let Some((edge, push_mm)) = overshot
            && let Some(crossing) = self.layout.find_crossing_with_bridge(
                &active_id,
                edge,
                self.cursor_x_px,
                self.cursor_y_px,
                |id| self.is_peer_slide_eligible(id),
            )
        {
            let fullscreen = self
                .peers
                .get(&active_id)
                .is_some_and(|p| p.fullscreen_active);
            let leaving_slide = self.has_any_active_slide();
            let monitor_index = self.normalize_local_monitor_index(self.last_local_monitor_index);
            if self.evaluate_crossing_attempt(
                crossing,
                edge,
                monitor_index,
                push_mm,
                dx_px,
                dy_px,
                now_ms,
                fullscreen,
                leaving_slide,
                false,
                (0.0, 1.0),
                false,
                effects,
            ) {
                return;
            }
        } else {
            let push_state = self.resistance.pending_push_state();
            self.resistance.reset_push();
            self.clear_edge_approach_with_diag(
                EdgeApproachClearReason::RemotePointerRetreat,
                dx_px,
                dy_px,
                now_ms,
                push_state,
                false,
                effects,
            );
        }

        self.datagram_seq = self.datagram_seq.wrapping_add(1);
        effects.push(EngineEffect::SendDatagram {
            target: active_id,
            frame: DatagramFrame::PointerDelta {
                seq: self.datagram_seq,
                dx: dx_px,
                dy: dy_px,
            },
        });
    }

    #[allow(
        clippy::too_many_arguments,
        clippy::too_many_lines,
        clippy::fn_params_excessive_bools
    )]
    fn evaluate_crossing_attempt(
        &mut self,
        crossing: crate::layout::CrossingMatch,
        edge: Edge,
        monitor_index: usize,
        push_mm: f32,
        dx_px: f32,
        dy_px: f32,
        now_ms: u64,
        fullscreen: bool,
        leaving_slide: bool,
        from_tick: bool,
        segment: (f32, f32),
        target_is_asleep: bool,
        effects: &mut Vec<EngineEffect>,
    ) -> bool {
        let bypass_held = self.is_bypass_modifier_held();
        let target_is_slide =
            self.effective_crossing_mode(&crossing.target_device, true) == CrossingMode::SlideScreen;

        if target_is_slide {
            let prev_push = self.resistance.pending_push_state();
            let (decision, progress) = self.resistance.evaluate_slide_on(
                monitor_index,
                edge,
                push_mm,
                now_ms,
                fullscreen,
                bypass_held,
            );
            match decision {
                EdgeDecision::Cross => {
                    self.pending_edge_crossing = None;
                    let slide_edge = if self.focus.is_remote() {
                        self.seam_edge_between_local(&crossing.target_device)
                            .unwrap_or(edge)
                    } else {
                        edge
                    };
                    let target_id = crossing.target_device;
                    if target_is_asleep || self.layout.is_asleep(&target_id) {
                        let needs_connect = self.is_peer_dormant(&target_id);
                        self.emit_wake_display_request(&target_id, true, needs_connect, effects);
                    }
                    self.enter_slide_screen(target_id, slide_edge, monitor_index, now_ms, effects);
                    true
                }
                EdgeDecision::Holding { .. } => {
                    let target = crossing.target_device.clone();
                    if !self.focus.is_remote() {
                        self.pending_edge_crossing = Some(PendingEdgeCrossing {
                            crossing,
                            edge,
                            monitor_index,
                            target_is_slide: true,
                            segment,
                            target_is_asleep,
                        });
                    }
                    self.update_edge_approach(
                        target,
                        edge,
                        monitor_index,
                        progress,
                        segment,
                        dx_px,
                        dy_px,
                        now_ms,
                        prev_push,
                        from_tick,
                        effects,
                    );
                    false
                }
                EdgeDecision::Cooldown => {
                    self.pending_edge_crossing = None;
                    self.clear_edge_approach_with_diag(
                        EdgeApproachClearReason::Cooldown,
                        dx_px,
                        dy_px,
                        now_ms,
                        prev_push,
                        from_tick,
                        effects,
                    );
                    false
                }
                EdgeDecision::LockedByFullscreen => {
                    self.pending_edge_crossing = None;
                    self.clear_edge_approach_with_diag(
                        EdgeApproachClearReason::LockedByFullscreen,
                        dx_px,
                        dy_px,
                        now_ms,
                        prev_push,
                        from_tick,
                        effects,
                    );
                    false
                }
            }
        } else {
            let prev_push = self.resistance.pending_push_state();
            self.clear_edge_approach_with_diag(
                EdgeApproachClearReason::ModeOrLayoutChanged,
                dx_px,
                dy_px,
                now_ms,
                prev_push,
                from_tick,
                effects,
            );
            let decision = if leaving_slide {
                self.resistance
                    .evaluate_slide(edge, push_mm, now_ms, fullscreen, bypass_held)
                    .0
            } else {
                self.resistance
                    .evaluate(edge, push_mm, now_ms, fullscreen, bypass_held)
            };
            match decision {
                EdgeDecision::Cross => {
                    self.pending_edge_crossing = None;
                    self.transition_focus(
                        &crossing.target_device,
                        crossing.entry_x_px,
                        crossing.entry_y_px,
                        FocusReason::EdgeCross(edge),
                        now_ms,
                        effects,
                    );
                    true
                }
                EdgeDecision::Holding { .. } => {
                    if !self.focus.is_remote() {
                        self.pending_edge_crossing = Some(PendingEdgeCrossing {
                            crossing,
                            edge,
                            monitor_index,
                            target_is_slide: false,
                            segment: (0.0, 1.0),
                            target_is_asleep: false,
                        });
                    }
                    false
                }
                EdgeDecision::Cooldown | EdgeDecision::LockedByFullscreen => {
                    self.pending_edge_crossing = None;
                    false
                }
            }
        }
    }

    fn handle_local_key(
        &mut self,
        code: KeyCode,
        state: KeyState,
        now_ms: u64,
        effects: &mut Vec<EngineEffect>,
    ) {
        match state {
            KeyState::Down => {
                self.physical_held_keys.insert(code);
            }
            KeyState::Up => {
                self.physical_held_keys.remove(&code);
                // If releasing the temporary slide-override modifier while holding an edge dwell,
                // immediately cancel the temporary slide approach so a delayed Tick cannot fire.
                if !self.focus.is_remote()
                    && let Some(ref pending) = self.pending_edge_crossing
                    && pending.target_is_slide
                    && self.effective_crossing_mode(&pending.crossing.target_device, true)
                        != CrossingMode::SlideScreen
                {
                    let push_state = self.resistance.pending_push_state();
                    self.pending_edge_crossing = None;
                    self.resistance.reset_push();
                    self.clear_edge_approach_with_diag(
                        EdgeApproachClearReason::OverrideReleased,
                        0.0,
                        0.0,
                        now_ms,
                        push_state,
                        false,
                        effects,
                    );
                }
            }
        }

        let escape_action = self.check_emergency_escape_key(code, state, now_ms);
        if escape_action != EmergencyEscapeAction::None {
            self.execute_emergency_escape(escape_action, now_ms, effects);
            return;
        }

        let (target_id, is_remote_window) = if self.focus.is_remote() {
            (self.focus.active_device.clone(), false)
        } else if self.remote_window_kb_capture
            && let Some(target) = self.remote_window_target.clone()
        {
            (target, true)
        } else {
            return;
        };

        let source_platform = self
            .layout
            .get(&self.local_device)
            .map(|d| d.info.platform);
        let target_platform = self.layout.get(&target_id).map(|d| d.info.platform);
        let (Some(src_plat), Some(dst_plat)) = (source_platform, target_platform) else {
            return;
        };

        let target_app = self
            .peers
            .get(&target_id)
            .and_then(|p| p.foreground_app.as_deref());

        let translated = self
            .keymap
            .translate(code, state, src_plat, dst_plat, target_app);

        let modifier_mask = if is_remote_window {
            match state {
                KeyState::Down => {
                    self.remote_window_held_keys.insert(translated);
                }
                KeyState::Up => {
                    self.remote_window_held_keys.remove(&translated);
                }
            }
            modifier_mask_from_keys(self.remote_window_held_keys.as_slice())
        } else {
            match state {
                KeyState::Down => {
                    self.remote_held_keys.insert(translated);
                }
                KeyState::Up => {
                    self.remote_held_keys.remove(&translated);
                }
            }
            self.remote_modifier_mask()
        };

        if translated.is_modifier() {
            effects.push(EngineEffect::SendControl {
                target: target_id.clone(),
                message: ControlMessage::Key {
                    code: translated,
                    state,
                },
            });
            effects.push(EngineEffect::SendControl {
                target: target_id,
                message: ControlMessage::ModifierSync {
                    mask: modifier_mask,
                },
            });
        } else {
            effects.push(EngineEffect::SendControl {
                target: target_id,
                message: ControlMessage::Key {
                    code: translated,
                    state,
                },
            });
        }
    }

    fn handle_local_mouse_button(
        &mut self,
        button: MouseButton,
        state: ButtonState,
        effects: &mut Vec<EngineEffect>,
    ) {
        if self.focus.is_remote() {
            match state {
                ButtonState::Down => {
                    self.remote_held_buttons.insert(button);
                }
                ButtonState::Up => {
                    self.remote_held_buttons.remove(&button);
                }
            }
            effects.push(EngineEffect::SendControl {
                target: self.focus.active_device.clone(),
                message: ControlMessage::MouseButton { button, state },
            });
            return;
        }
        if self.remote_window_relative_lock
            && let Some(target) = self.remote_window_target.clone()
        {
            match state {
                ButtonState::Down => {
                    self.remote_window_held_buttons.insert(button);
                }
                ButtonState::Up => {
                    self.remote_window_held_buttons.remove(&button);
                }
            }
            effects.push(EngineEffect::SendControl {
                target,
                message: ControlMessage::MouseButton { button, state },
            });
            return;
        }
        // Clicking locally (e.g. a window close button or scrollbar right against a screen edge)
        // cancels any pending stationary edge dwell so the click never opens a slide drawer.
        if state == ButtonState::Down {
            let push_state = self.resistance.pending_push_state();
            self.resistance.reset_push();
            self.pending_edge_crossing = None;
            self.clear_edge_approach_with_diag(
                EdgeApproachClearReason::LocalMouseButton,
                0.0,
                0.0,
                0,
                push_state,
                false,
                effects,
            );
        }
    }

    fn handle_explicit_focus(
        &mut self,
        target: &DeviceId,
        now_ms: u64,
        effects: &mut Vec<EngineEffect>,
    ) {
        let Some(placed) = self.layout.get(target) else {
            effects.push(EngineEffect::DiagnosticWarning(format!(
                "cannot focus unknown device `{target}`"
            )));
            return;
        };
        let (center_x, center_y) = placed.primary_center();
        let accepts_crossing = placed.info.role.accepts_edge_crossing();
        if *target == self.local_device {
            if let Some((_, edge)) = self.active_slide() {
                self.resistance.record_manual_cross_same_edge(edge, now_ms);
                self.exit_all_slides(true, effects);
            }
            // A standalone viewer owns input while the edge focus is already local.
            if self.remote_window_target.is_some() {
                self.release_remote_window_control(effects);
            }
            if !self.focus.is_remote() {
                return;
            }
            self.resistance.record_manual_cross(now_ms);
            self.transition_focus(
                target,
                center_x,
                center_y,
                FocusReason::ExplicitCommand,
                now_ms,
                effects,
            );
            return;
        }
        if !accepts_crossing
            || self.layout.is_blocked(target)
            || self.layout.is_blocked(&self.local_device)
        {
            effects.push(EngineEffect::DiagnosticWarning(format!(
                "cannot focus device `{target}` (blocked or non-control role)"
            )));
            return;
        }
        let target_monitor = if self.focus.is_remote() {
            self.normalize_local_monitor_index(self.last_local_monitor_index)
        } else {
            self.local_monitor_index_at_cursor()
        };
        // Asleep remote peer: distinguish asleep-but-wakeable vs truly offline.
        if self.layout.is_asleep(target) {
            if !self.is_peer_wakeable(target) {
                effects.push(EngineEffect::DiagnosticWarning(format!(
                    "cannot focus device `{target}` (offline or screen cannot be woken)"
                )));
                return;
            }
            let wants_slide =
                self.effective_crossing_mode(target, true) == CrossingMode::SlideScreen;
            let needs_connect = self.is_peer_dormant(target);
            self.emit_wake_display_request(target, wants_slide, needs_connect, effects);
            if wants_slide {
                let edge = self.slide_edge_for_peer(target);
                self.resistance.record_manual_cross_edge(edge, now_ms);
                self.enter_slide_screen(target.clone(), edge, target_monitor, now_ms, effects);
            }
            return;
        }
        // Reachable-but-not-yet-connected (WAN on-demand) peer: slide in with needs_connect = true.
        if !self.is_peer_connected(target) {
            if self.is_peer_dormant(target) {
                let edge = self.slide_edge_for_peer(target);
                self.resistance.record_manual_cross_edge(edge, now_ms);
                self.enter_slide_screen(target.clone(), edge, target_monitor, now_ms, effects);
                return;
            }
            effects.push(EngineEffect::DiagnosticWarning(format!(
                "cannot focus device `{target}` (offline or non-control role)"
            )));
            return;
        }
        if self.effective_crossing_mode(target, true) == CrossingMode::SlideScreen {
            let edge = self.slide_edge_for_peer(target);
            self.resistance.record_manual_cross_edge(edge, now_ms);
            self.enter_slide_screen(target.clone(), edge, target_monitor, now_ms, effects);
            return;
        }
        self.resistance.record_manual_cross(now_ms);
        self.transition_focus(
            target,
            center_x,
            center_y,
            FocusReason::ExplicitCommand,
            now_ms,
            effects,
        );
    }

    fn reclaim_local_focus(
        &mut self,
        reason: FocusReason,
        now_ms: u64,
        effects: &mut Vec<EngineEffect>,
    ) {
        self.last_escape_down_ms = None;
        if !self.focus.is_remote() {
            return;
        }
        let Some(local) = self.layout.get(&self.local_device) else {
            return;
        };
        let (center_x, center_y) = local.primary_center();
        self.resistance.record_manual_cross(now_ms);
        let local_id = self.local_device.clone();
        self.transition_focus(
            &local_id,
            center_x,
            center_y,
            reason,
            now_ms,
            effects,
        );
    }

    fn transition_focus(
        &mut self,
        next_target: &DeviceId,
        entry_x_px: f32,
        entry_y_px: f32,
        reason: FocusReason,
        now_ms: u64,
        effects: &mut Vec<EngineEffect>,
    ) {
        if self.focus.active_device == *next_target {
            return;
        }

        self.pending_edge_crossing = None;
        self.clear_edge_approach_with_diag(
            EdgeApproachClearReason::EnteredSlide,
            0.0,
            0.0,
            now_ms,
            None,
            false,
            effects,
        );

        // Cross-screen focus transitions always supersede remote viewer window control cleanly.
        if self.remote_window_target.is_some() || self.remote_window_kb_capture {
            self.release_remote_window_control(effects);
        }

        let prev_target = self.focus.active_device.clone();
        let leaving_remote = prev_target != self.local_device;
        let entering_remote = *next_target != self.local_device;
        // The last idle probe can be older than the entire active watchdog.
        // Give the first fast probe a full window, exactly once on entry.
        if entering_remote
            && let Some(peer) = self.peers.get_mut(next_target)
            && peer.idle_timeout_ms.is_some()
        {
            peer.last_heartbeat_ms = now_ms;
        }

        if leaving_remote {
            self.release_remote_inputs(&prev_target, effects);
            effects.push(EngineEffect::SendControl {
                target: prev_target,
                message: ControlMessage::FocusLeave {
                    target: self.focus.active_device.clone(),
                    generation: self.focus.generation,
                },
            });
        }

        self.focus.generation += 1;
        self.focus.active_device = next_target.clone();
        self.focus.reason = reason;
        self.focus.foreground_app = self
            .peers
            .get(next_target)
            .and_then(|p| p.foreground_app.clone());
        self.cursor_x_px = entry_x_px;
        self.cursor_y_px = entry_y_px;

        if entering_remote {
            if !leaving_remote {
                effects.push(EngineEffect::CaptureLocalInput { lock_cursor: true });
            }
            effects.push(EngineEffect::SendControl {
                target: next_target.clone(),
                message: ControlMessage::FocusEnter {
                    target: next_target.clone(),
                    entry_x_px,
                    entry_y_px,
                    generation: self.focus.generation,
                },
            });
            // Send an immediate Lane-1 PointerWarp on the same datagram channel as subsequent
            // PointerDelta frames, tagged with the exact same `focus.generation` as `FocusEnter`
            // and `FocusLeave` so receivers can deduplicate and reject delayed post-leave warps
            // deterministically without time-window heuristics.
            effects.push(EngineEffect::SendDatagram {
                target: next_target.clone(),
                frame: DatagramFrame::PointerWarp {
                    seq: self.focus.generation as u32,
                    x_px: entry_x_px,
                    y_px: entry_y_px,
                },
            });
        } else if leaving_remote {
            effects.push(EngineEffect::ReleaseLocalInput {
                warp_x_px: entry_x_px,
                warp_y_px: entry_y_px,
            });
        }

        effects.push(EngineEffect::FocusChanged(self.focus.clone()));

        self.exit_all_slides(false, effects);
    }

    fn local_monitor_count(&self) -> usize {
        self.layout
            .get(&self.local_device)
            .map_or(1, |local| local.monitors().len().max(1))
    }

    fn normalize_local_monitor_index(&self, monitor_index: usize) -> usize {
        monitor_index.min(self.local_monitor_count() - 1)
    }

    fn prune_unplugged_monitor_slides(&mut self, effects: &mut Vec<EngineEffect>) {
        let max_monitors = self.local_monitor_count();
        if self
            .active_approach
            .as_ref()
            .is_some_and(|(_, _, mon_idx, _, _)| *mon_idx >= max_monitors)
        {
            self.clear_edge_approach(effects);
        }
        let stale_monitors: Vec<usize> = self
            .monitor_slides
            .keys()
            .copied()
            .filter(|&mon_idx| mon_idx >= max_monitors)
            .collect();
        for mon_idx in stale_monitors {
            self.exit_monitor_slides(mon_idx, false, effects);
        }
    }

    fn has_active_slide_on(&self, monitor_index: usize) -> bool {
        self.monitor_slides
            .get(&monitor_index)
            .is_some_and(|s| !s.is_empty())
    }

    fn is_peer_in_any_slide(&self, target: &DeviceId) -> bool {
        self.monitor_slides
            .values()
            .any(|stack| stack.iter().any(|entry| entry.target == *target))
    }

    fn preferred_slide_monitor(&self) -> Option<usize> {
        if let Some(mon_idx) = self.last_active_slide_monitor
            && self.has_active_slide_on(mon_idx)
        {
            return Some(mon_idx);
        }
        self.monitor_slides
            .iter()
            .find(|(_, stack)| !stack.is_empty())
            .map(|(&mon_idx, _)| mon_idx)
    }

    fn refresh_last_active_slide_monitor(&mut self) {
        if self
            .last_active_slide_monitor
            .is_none_or(|m| !self.has_active_slide_on(m))
        {
            self.last_active_slide_monitor = self
                .monitor_slides
                .iter()
                .find(|(_, s)| !s.is_empty())
                .map(|(&m, _)| m);
        }
    }

    fn local_monitor_rect(&self, monitor_index: usize) -> Option<(f32, f32, f32, f32)> {
        let local = self.layout.get(&self.local_device)?;
        Some(local.monitor_rect_f32(monitor_index))
    }

    fn local_cursor_edge_fraction_on(&self, monitor_index: usize, edge: Edge) -> f32 {
        let Some((mx, my, mw, mh)) = self.local_monitor_rect(monitor_index) else {
            return 0.5;
        };
        if edge.is_horizontal_crossing() {
            ((self.cursor_y_px - my) / mh.max(1.0)).clamp(0.0, 1.0)
        } else {
            ((self.cursor_x_px - mx) / mw.max(1.0)).clamp(0.0, 1.0)
        }
    }

    /// Rejects accidental `SlideScreen` triggers right inside the 48 px screen corners (window
    /// close `X`, macOS Apple menu / Control Center, Windows Show Desktop strip) when the monitor
    /// span is large enough (`>= 300 px`).
    fn is_in_local_slide_corner_guard(&self, monitor_index: usize, edge: Edge) -> bool {
        let Some((mx, my, mw, mh)) = self.local_monitor_rect(monitor_index) else {
            return false;
        };
        let (pos, origin, span) = if edge.is_horizontal_crossing() {
            (self.cursor_y_px, my, mh)
        } else {
            (self.cursor_x_px, mx, mw)
        };
        if span < 300.0 {
            return false;
        }
        let guard = SLIDE_EDGE_CORNER_GUARD_PX.min(span * 0.12);
        let offset = pos - origin;
        offset < guard || offset > span - guard
    }

    /// Computes a smooth entry cursor coordinate on local physical monitor `monitor_index`:
    /// - For desktop full-screen slide-in peers (`MacOs` / `Windows`), enters inside
    ///   `travel_edge.opposite()`. When `travel_edge.opposite()` is an `OsInternal` seam touching
    ///   an adjacent local monitor, widens the inset from `8.0 px` to `56.0 px` (clamped to
    ///   `mw * 0.25` / `mh * 0.25`) so the pointer never slips immediately into the sibling monitor.
    /// - For mobile drawer peers (`Android` / `Ios`), stays near `travel_edge` (nudged ~20 px
    ///   inward) so the pointer lands directly inside the edge-docked phone drawer.
    fn compute_slide_entry_cursor(
        &self,
        target: &DeviceId,
        monitor_index: usize,
        travel_edge: Edge,
        cursor_frac_override: Option<f32>,
    ) -> Option<(f32, f32)> {
        let (mx, my, mw, mh) = self.local_monitor_rect(monitor_index)?;
        if mw <= 1.0 || mh <= 1.0 {
            return None;
        }
        let is_phone_drawer = self
            .layout
            .get(target)
            .is_some_and(|n| matches!(n.info.platform, Platform::Android | Platform::Ios));
        let max_x = (mx + mw - 1.0).max(mx);
        let max_y = (my + mh - 1.0).max(my);
        let desired_x = cursor_frac_override
            .filter(|f| f.is_finite())
            .map_or(self.cursor_x_px, |f| mx + f.clamp(0.0, 1.0) * (mw - 1.0));
        let desired_y = cursor_frac_override
            .filter(|f| f.is_finite())
            .map_or(self.cursor_y_px, |f| my + f.clamp(0.0, 1.0) * (mh - 1.0));
        if is_phone_drawer {
            let inset = 20.0_f32.min(mw * 0.25).min(mh * 0.25);
            let clamped_x = desired_x.clamp(mx + inset, (max_x - inset).max(mx));
            let clamped_y = desired_y.clamp(my + inset, (max_y - inset).max(my));
            let pos = match travel_edge {
                Edge::Right => ((max_x - inset).max(mx), clamped_y),
                Edge::Left => ((mx + inset).min(max_x), clamped_y),
                Edge::Bottom => (clamped_x, (max_y - inset).max(my)),
                Edge::Top => (clamped_x, (my + inset).min(max_y)),
            };
            return Some(pos);
        }
        let entry_frac = if travel_edge.is_horizontal_crossing() {
            ((desired_y - my) / (mh - 1.0).max(1.0)).clamp(0.0, 1.0)
        } else {
            ((desired_x - mx) / (mw - 1.0).max(1.0)).clamp(0.0, 1.0)
        };
        let opposite_is_internal = matches!(
            self.local_monitor_edge_kind(monitor_index, travel_edge.opposite(), entry_frac),
            MonitorEdgeKind::OsInternal { .. }
        );
        let base_inset = if opposite_is_internal { 56.0_f32 } else { 8.0_f32 };
        let inset = base_inset.min(mw * 0.25).min(mh * 0.25);
        let clamped_x = desired_x.clamp(mx + inset, (max_x - inset).max(mx));
        let clamped_y = desired_y.clamp(my + inset, (max_y - inset).max(my));
        let pos = match travel_edge {
            Edge::Right => ((mx + inset).min(max_x), clamped_y),
            Edge::Left => ((max_x - inset).max(mx), clamped_y),
            Edge::Bottom => (clamped_x, (my + inset).min(max_y)),
            Edge::Top => (clamped_x, (max_y - inset).max(my)),
        };
        Some(pos)
    }

    /// Computes a safe ~32 px inset position inside `edge` of local monitor `monitor_index`
    /// at normalized perpendicular coordinate `cursor_frac`.
    fn compute_slide_edge_inset_cursor(
        &self,
        monitor_index: usize,
        edge: Edge,
        cursor_frac: f32,
    ) -> Option<(f32, f32)> {
        let (mx, my, mw, mh) = self.local_monitor_rect(monitor_index)?;
        if mw <= 1.0 || mh <= 1.0 {
            return None;
        }
        let frac = if cursor_frac.is_finite() {
            cursor_frac.clamp(0.0, 1.0)
        } else {
            0.5
        };
        let max_x = (mx + mw - 1.0).max(mx);
        let max_y = (my + mh - 1.0).max(my);
        let inset = 32.0_f32.min(mw * 0.25).min(mh * 0.25);
        let clamped_x = (mx + frac * (mw - 1.0)).clamp(mx + inset, (max_x - inset).max(mx));
        let clamped_y = (my + frac * (mh - 1.0)).clamp(my + inset, (max_y - inset).max(my));
        let pos = match edge {
            Edge::Left => ((mx + inset).min(max_x), clamped_y),
            Edge::Right => ((max_x - inset).max(mx), clamped_y),
            Edge::Top => (clamped_x, (my + inset).min(max_y)),
            Edge::Bottom => (clamped_x, (max_y - inset).max(my)),
        };
        Some(pos)
    }

    fn enter_slide_screen(
        &mut self,
        target: DeviceId,
        edge: Edge,
        monitor_index: usize,
        now_ms: u64,
        effects: &mut Vec<EngineEffect>,
    ) {
        let monitor_index = self.normalize_local_monitor_index(monitor_index);
        if self
            .active_slide_on(monitor_index)
            .is_some_and(|(id, e)| *id == target && e == edge)
        {
            self.last_active_slide_monitor = Some(monitor_index);
            self.clear_edge_approach_with_diag(
                EdgeApproachClearReason::EnteredSlide,
                0.0,
                0.0,
                now_ms,
                None,
                false,
                effects,
            );
            return;
        }

        // If coming from a Physical remote peer, release remote focus and local cursor lock first.
        if self.focus.is_remote()
            && let Some((mx, my, mw, mh)) = self.local_monitor_rect(monitor_index)
        {
            let (cx, cy) = (mx + mw * 0.5, my + mh * 0.5);
            let local_id = self.local_device.clone();
            self.transition_focus(
                &local_id,
                cx,
                cy,
                FocusReason::EdgeCross(edge),
                now_ms,
                effects,
            );
        }

        // Same-peer mutual exclusion across local monitors: if `target` is already mounted on
        // another monitor `m_old`, cleanly evict it from `m_old` before mounting here.
        self.evict_peer_from_slides(&target, Some(monitor_index), true, effects);

        // If `monitor_index` itself currently hosts another peer, exit THIS monitor's slot only
        // (leaving sibling local monitors' slide viewports untouched!).
        if self.has_active_slide_on(monitor_index) {
            self.exit_monitor_slides(monitor_index, false, effects);
        }
        if self.remote_window_target.as_ref() != Some(&target)
            && (self.remote_window_target.is_some() || self.remote_window_kb_capture)
        {
            self.release_remote_window_control(effects);
        }

        if let Some(peer) = self.peers.get_mut(&target)
            && peer.idle_timeout_ms.is_some()
        {
            peer.last_heartbeat_ms = now_ms;
        }

        let cursor_frac = self.local_cursor_edge_fraction_on(monitor_index, edge);
        let entry_display_index = self.layout.select_entry_monitor_index_from(
            &self.local_device,
            &target,
            edge,
            (self.cursor_x_px, self.cursor_y_px),
            cursor_frac,
        );

        if let Some((wx, wy)) = self.compute_slide_entry_cursor(&target, monitor_index, edge, None)
        {
            self.cursor_x_px = wx;
            self.cursor_y_px = wy;
        }

        let needs_connect = self.is_peer_dormant(&target);
        let return_edge_occupied = self.is_return_edge_occupied(monitor_index, edge.opposite());
        self.monitor_slides
            .entry(monitor_index)
            .or_default()
            .push(MonitorSlideEntry {
                target: target.clone(),
                dock_edge: edge,
            });
        self.last_active_slide_monitor = Some(monitor_index);
        self.last_local_monitor_index = monitor_index;
        self.pending_edge_crossing = None;
        self.clear_edge_approach_with_diag(
            EdgeApproachClearReason::EnteredSlide,
            0.0,
            0.0,
            now_ms,
            None,
            false,
            effects,
        );
        effects.push(EngineEffect::SlideFocusEntered {
            target,
            edge,
            travel_edge: edge,
            entry_display_index,
            has_chained_parent: false,
            monitor_index,
            return_edge_occupied,
            needs_connect,
        });
    }

    fn resolve_chained_slide_neighbor(
        &self,
        from_peer: &DeviceId,
        display_index: u32,
        push_edge: Edge,
        cursor_frac: f32,
        active_stack_monitor: Option<usize>,
    ) -> Option<crate::layout::CrossingMatch> {
        let cur_placed = self.layout.get(from_peer)?;
        let frac = if cursor_frac.is_finite() {
            cursor_frac.clamp(0.0, 1.0)
        } else {
            0.5
        };
        let (px, py) = monitor_edge_to_desktop_px(
            cur_placed.monitors(),
            cur_placed.info.display,
            display_index as usize,
            push_edge,
            frac,
        );
        let stack_slice =
            active_stack_monitor.map_or(&[][..], |m| self.slide_stack_on(m));
        let eligible = |id: &DeviceId| {
            *id != self.local_device
                && *id != *from_peer
                && self.is_peer_slide_eligible(id)
                && self.effective_crossing_mode(id, false) == CrossingMode::SlideScreen
                && !stack_slice.iter().any(|entry| entry.target == *id)
                && self.layout.monitor_edge_connects_for_chain(
                    from_peer,
                    display_index as usize,
                    push_edge,
                    id,
                )
        };
        self.layout
            .resolve_slide_edge_crossing(from_peer, push_edge, px, py, false, true, eligible)
    }

    #[allow(clippy::too_many_lines)]
    fn handle_slide_cross_outer_edge(
        &mut self,
        monitor_index: usize,
        push_edge: Edge,
        display_index: u32,
        cursor_frac: f32,
        now_ms: u64,
        effects: &mut Vec<EngineEffect>,
    ) {
        let Some((cur_target, cur_dock_edge)) = self
            .active_slide_on(monitor_index)
            .map(|(id, edge)| (id.clone(), edge))
        else {
            return;
        };
        let frac = if cursor_frac.is_finite() {
            cursor_frac.clamp(0.0, 1.0)
        } else {
            0.5
        };

        // P0: OS-Internal priority — if `push_edge` on `monitor_index` touches an adjacent local
        // OS monitor at `frac`, native multi-monitor cursor movement ALWAYS wins.
        if matches!(
            self.local_monitor_edge_kind(monitor_index, push_edge, frac),
            MonitorEdgeKind::OsInternal { .. }
        ) {
            return;
        }

        // P2: Normal return when `push_edge == cur_dock_edge.opposite()` AND `push_edge` is
        // `OsOuter` (already verified by P0 above) AND the active remote monitor (`display_index`)
        // physically connects to the return target (chained parent or local host) in 2D mm space:
        // step back along `monitor_index`'s slide stack (Win2 -> Win1 -> Local).
        // When viewing a disconnected monitor on a wide multi-monitor peer (e.g. Mac above Win
        // Monitor 0 only, user pushing Top on Win Monitor 1), fall through to P3 chained crossing
        // (or no-op if nothing sits beyond Monitor 1).
        let can_return = if push_edge == cur_dock_edge.opposite() {
            let return_target = self
                .monitor_slides
                .get(&monitor_index)
                .and_then(|stack| {
                    stack
                        .len()
                        .checked_sub(2)
                        .and_then(|idx| stack.get(idx))
                        .map(|e| &e.target)
                })
                .unwrap_or(&self.local_device);
            self.layout.monitor_edge_connects_to_target(
                &cur_target,
                display_index as usize,
                push_edge,
                return_target,
            )
        } else {
            false
        };
        if can_return {
            let root_edge = self
                .monitor_slides
                .get(&monitor_index)
                .and_then(|s| s.first())
                .map_or(cur_dock_edge, |e| e.dock_edge);
            if let Some(stack) = self.monitor_slides.get_mut(&monitor_index) {
                let _ = stack.pop();
            }
            if self.remote_window_target.as_ref() == Some(&cur_target) {
                self.release_remote_window_control(effects);
            }
            let parent_entry = self
                .monitor_slides
                .get(&monitor_index)
                .and_then(|s| s.last())
                .cloned();
            if let Some(parent) = parent_entry
                && self.is_peer_connected(&parent.target)
            {
                let has_chained_parent = self.slide_stack_depth_on(monitor_index) > 1;
                effects.push(EngineEffect::SlideFocusExited {
                    target: cur_target.clone(),
                    edge: cur_dock_edge,
                    monitor_index,
                    warp_px: None,
                });
                if let Some(peer) = self.peers.get_mut(&parent.target)
                    && peer.idle_timeout_ms.is_some()
                {
                    peer.last_heartbeat_ms = now_ms;
                }
                let entry_display_index = self.layout.get(&cur_target).map_or_else(
                    || {
                        self.layout.get(&parent.target).map_or(0, |placed| {
                            select_entry_monitor_index(placed.monitors(), push_edge, frac)
                        })
                    },
                    |cur_placed| {
                        let from_px = monitor_edge_to_desktop_px(
                            cur_placed.monitors(),
                            cur_placed.info.display,
                            display_index as usize,
                            push_edge,
                            frac,
                        );
                        self.layout.select_entry_monitor_index_from(
                            &cur_target,
                            &parent.target,
                            push_edge,
                            from_px,
                            frac,
                        )
                    },
                );
                if let Some((wx, wy)) = self.compute_slide_entry_cursor(
                    &parent.target,
                    monitor_index,
                    push_edge,
                    Some(frac),
                ) {
                    self.cursor_x_px = wx;
                    self.cursor_y_px = wy;
                }
                self.last_active_slide_monitor = Some(monitor_index);
                self.resistance
                    .record_manual_cross_edge_on(monitor_index, push_edge, now_ms);
                let return_edge_occupied =
                    self.is_return_edge_occupied(monitor_index, parent.dock_edge.opposite());
                effects.push(EngineEffect::SlideFocusEntered {
                    target: parent.target,
                    edge: parent.dock_edge,
                    travel_edge: push_edge,
                    entry_display_index,
                    has_chained_parent,
                    monitor_index,
                    return_edge_occupied,
                    needs_connect: false,
                });
                return;
            }

            // Stack is empty (or parent disconnected): return cleanly to local monitor `monitor_index`.
            self.monitor_slides.remove(&monitor_index);
            self.refresh_last_active_slide_monitor();
            let is_phone_drawer = self
                .layout
                .get(&cur_target)
                .is_some_and(|n| matches!(n.info.platform, Platform::Android | Platform::Ios));
            let warp_px = if is_phone_drawer {
                None
            } else {
                self.compute_slide_edge_inset_cursor(monitor_index, root_edge, frac)
            };
            if let Some((wx, wy)) = warp_px {
                self.cursor_x_px = wx;
                self.cursor_y_px = wy;
            }
            self.resistance
                .record_manual_cross_edge_on(monitor_index, push_edge, now_ms);
            effects.push(EngineEffect::SlideFocusExited {
                target: cur_target,
                edge: cur_dock_edge,
                monitor_index,
                warp_px,
            });
            return;
        }

        // P3: Chained adjacent `SlideScreen` peer advance in the 2D Desk Space topology
        // (e.g. `[Win2] <-> [Win1] <-> [MacBook]`), checked BEFORE P4 toggle-back!
        if let Some(crossing) = self.resolve_chained_slide_neighbor(
            &cur_target,
            display_index,
            push_edge,
            frac,
            Some(monitor_index),
        ) {
            let next_target = crossing.target_device;
            let next_needs_connect = self.is_peer_dormant(&next_target);
            // Mutual exclusion: if `next_target` is already mounted on a sibling monitor, evict it.
            self.evict_peer_from_slides(&next_target, Some(monitor_index), true, effects);
            if self.remote_window_target.as_ref() == Some(&cur_target) {
                self.release_remote_window_control(effects);
            }
            effects.push(EngineEffect::SlideFocusExited {
                target: cur_target.clone(),
                edge: cur_dock_edge,
                monitor_index,
                warp_px: None,
            });
            if let Some(peer) = self.peers.get_mut(&next_target)
                && peer.idle_timeout_ms.is_some()
            {
                peer.last_heartbeat_ms = now_ms;
            }
            let entry_display_index = self.layout.get(&cur_target).map_or_else(
                || {
                    self.layout.get(&next_target).map_or(0, |placed| {
                        select_entry_monitor_index(placed.monitors(), push_edge, frac)
                    })
                },
                |cur_placed| {
                    let from_px = monitor_edge_to_desktop_px(
                        cur_placed.monitors(),
                        cur_placed.info.display,
                        display_index as usize,
                        push_edge,
                        frac,
                    );
                    self.layout.select_entry_monitor_index_from(
                        &cur_target,
                        &next_target,
                        push_edge,
                        from_px,
                        frac,
                    )
                },
            );
            if let Some((wx, wy)) = self.compute_slide_entry_cursor(
                &next_target,
                monitor_index,
                push_edge,
                Some(frac),
            ) {
                self.cursor_x_px = wx;
                self.cursor_y_px = wy;
            }
            let stack = self.monitor_slides.entry(monitor_index).or_default();
            stack.push(MonitorSlideEntry {
                target: next_target.clone(),
                dock_edge: push_edge,
            });
            let has_chained_parent = stack.len() > 1;
            self.last_active_slide_monitor = Some(monitor_index);
            self.resistance
                .record_manual_cross_edge_on(monitor_index, push_edge, now_ms);
            let return_edge_occupied =
                self.is_return_edge_occupied(monitor_index, push_edge.opposite());
            effects.push(EngineEffect::SlideFocusEntered {
                target: next_target,
                edge: push_edge,
                travel_edge: push_edge,
                entry_display_index,
                has_chained_parent,
                monitor_index,
                return_edge_occupied,
                needs_connect: next_needs_connect,
            });
        }
    }

    fn handle_exit_slide_monitor(
        &mut self,
        monitor_index: usize,
        now_ms: u64,
        effects: &mut Vec<EngineEffect>,
    ) {
        if let Some((_, edge)) = self.active_slide_on(monitor_index) {
            self.resistance
                .record_manual_cross_same_edge_on(monitor_index, edge, now_ms);
            self.exit_monitor_slides(monitor_index, false, effects);
        }
    }

    /// Computes the seamless return coordinate on `monitor_index` when exiting a full-screen
    /// desktop `SlideScreen` via its return edge (`edge.opposite()`):
    /// - Entering a left-side desktop peer warped the local cursor to the right edge (`edge.opposite()`).
    /// - Returning rightward across the remote desktop's right edge corresponds spatially to entering
    ///   the local monitor from `edge` (the left edge), so we warp just inside `edge` (`32 px` inset).
    /// - This keeps cursor motion physically continuous AND prevents immediately crossing into an
    ///   adjacent peer docked on `edge.opposite()` in 3+ device layouts (`Left <-> Local <-> Right`).
    /// - Returns `None` for compact `PhoneDrawer` peers (which never warp to `edge.opposite()`),
    ///   when `edge.opposite()` is an `OsInternal` seam, when the cursor lies on a different local
    ///   monitor, or when exiting away from the return edge (e.g. HUD button or `Esc × 2`).
    fn compute_slide_exit_cursor(
        &self,
        target: &DeviceId,
        monitor_index: usize,
        edge: Edge,
    ) -> Option<(f32, f32)> {
        let is_phone_drawer = self
            .layout
            .get(target)
            .is_some_and(|n| matches!(n.info.platform, Platform::Android | Platform::Ios));
        if is_phone_drawer {
            return None;
        }
        if self.local_monitor_index_at_cursor() != monitor_index
            || self.is_return_edge_occupied(monitor_index, edge.opposite())
        {
            return None;
        }
        let (mx, my, mw, mh) = self.local_monitor_rect(monitor_index)?;
        if mw <= 1.0 || mh <= 1.0 {
            return None;
        }
        let max_x = (mx + mw - 1.0).max(mx);
        let max_y = (my + mh - 1.0).max(my);
        if self.cursor_x_px < mx
            || self.cursor_x_px > max_x
            || self.cursor_y_px < my
            || self.cursor_y_px > max_y
        {
            return None;
        }
        let dist_from_return = match edge.opposite() {
            Edge::Left => (self.cursor_x_px - mx).max(0.0),
            Edge::Right => (max_x - self.cursor_x_px).max(0.0),
            Edge::Top => (self.cursor_y_px - my).max(0.0),
            Edge::Bottom => (max_y - self.cursor_y_px).max(0.0),
        };
        let return_band = 48.0_f32.min(mw * 0.15).min(mh * 0.15);
        if dist_from_return > return_band {
            return None;
        }
        let inset = 32.0_f32.min(mw * 0.25).min(mh * 0.25);
        let clamped_x = self.cursor_x_px.clamp(mx + inset, (max_x - inset).max(mx));
        let clamped_y = self.cursor_y_px.clamp(my + inset, (max_y - inset).max(my));
        let pos = match edge {
            Edge::Left => ((mx + inset).min(max_x), clamped_y),
            Edge::Right => ((max_x - inset).max(mx), clamped_y),
            Edge::Top => (clamped_x, (my + inset).min(max_y)),
            Edge::Bottom => (clamped_x, (max_y - inset).max(my)),
        };
        Some(pos)
    }

    fn exit_monitor_slides(
        &mut self,
        monitor_index: usize,
        warp_from_return_edge: bool,
        effects: &mut Vec<EngineEffect>,
    ) {
        self.exit_monitor_slides_inner(monitor_index, warp_from_return_edge, true, effects);
    }

    fn exit_monitor_slides_inner(
        &mut self,
        monitor_index: usize,
        warp_from_return_edge: bool,
        release_remote_window: bool,
        effects: &mut Vec<EngineEffect>,
    ) {
        let Some(mut stack) = self.monitor_slides.remove(&monitor_index) else {
            return;
        };
        self.refresh_last_active_slide_monitor();
        let Some(top) = stack.pop() else {
            return;
        };
        let root_edge = stack.first().map_or(top.dock_edge, |e| e.dock_edge);
        if release_remote_window && self.remote_window_target.as_ref() == Some(&top.target) {
            self.release_remote_window_control(effects);
        }
        let warp_px = if warp_from_return_edge {
            self.compute_slide_exit_cursor(&top.target, monitor_index, root_edge)
        } else {
            None
        };
        if let Some((wx, wy)) = warp_px {
            self.cursor_x_px = wx;
            self.cursor_y_px = wy;
        }
        effects.push(EngineEffect::SlideFocusExited {
            target: top.target,
            edge: top.dock_edge,
            monitor_index,
            warp_px,
        });
    }

    fn exit_all_slides(
        &mut self,
        warp_from_return_edge: bool,
        effects: &mut Vec<EngineEffect>,
    ) {
        let monitors: Vec<usize> = self.monitor_slides.keys().copied().collect();
        for mon_idx in monitors {
            self.exit_monitor_slides(mon_idx, warp_from_return_edge, effects);
        }
    }

    fn evict_peer_from_slides(
        &mut self,
        device: &DeviceId,
        exclude_monitor: Option<usize>,
        release_remote_window: bool,
        effects: &mut Vec<EngineEffect>,
    ) {
        let monitors: Vec<usize> = self.monitor_slides.keys().copied().collect();
        for mon_idx in monitors {
            if exclude_monitor == Some(mon_idx) {
                continue;
            }
            let is_top = self
                .monitor_slides
                .get(&mon_idx)
                .and_then(|s| s.last())
                .is_some_and(|e| e.target == *device);
            if is_top {
                self.exit_monitor_slides_inner(mon_idx, false, release_remote_window, effects);
            } else if let Some(stack) = self.monitor_slides.get_mut(&mon_idx) {
                stack.retain(|e| e.target != *device);
                if stack.is_empty() {
                    self.monitor_slides.remove(&mon_idx);
                    self.refresh_last_active_slide_monitor();
                }
            }
        }
    }

    fn handle_set_peer_crossing_mode(
        &mut self,
        device: DeviceId,
        mode: CrossingMode,
        effects: &mut Vec<EngineEffect>,
    ) {
        if device == self.local_device {
            return;
        }
        match mode {
            CrossingMode::Physical => {
                self.crossing_modes.remove(&device);
                if self.effective_crossing_mode(&device, true) == CrossingMode::Physical {
                    if self
                        .pending_edge_crossing
                        .as_ref()
                        .is_some_and(|p| p.crossing.target_device == device && p.target_is_slide)
                    {
                        self.pending_edge_crossing = None;
                        self.resistance.reset_push();
                    }
                    if self
                        .active_approach
                        .as_ref()
                        .is_some_and(|(id, _, _, _, _)| *id == device)
                    {
                        self.clear_edge_approach(effects);
                    }
                    self.evict_peer_from_slides(&device, None, true, effects);
                }
            }
            CrossingMode::SlideScreen => {
                self.crossing_modes.insert(device, mode);
            }
        }
    }

    fn handle_set_workspace_mode(
        &mut self,
        mode: WorkspaceMode,
        effects: &mut Vec<EngineEffect>,
    ) {
        if self.workspace_mode == mode {
            return;
        }
        self.workspace_mode = mode;
        self.pending_edge_crossing = None;
        self.resistance.reset_push();
        self.clear_edge_approach(effects);
    }

    fn handle_set_slide_override_active(&mut self, active: bool, effects: &mut Vec<EngineEffect>) {
        if self.slide_override_active == active {
            return;
        }
        self.slide_override_active = active;
        if !active
            && !self.focus.is_remote()
            && let Some(ref pending) = self.pending_edge_crossing
            && pending.target_is_slide
            && self.effective_crossing_mode(&pending.crossing.target_device, true)
                != CrossingMode::SlideScreen
        {
            self.pending_edge_crossing = None;
            self.resistance.reset_push();
            self.clear_edge_approach(effects);
        }
    }

    fn handle_set_peer_reachable(
        &mut self,
        device: &DeviceId,
        reachable: bool,
        effects: &mut Vec<EngineEffect>,
    ) {
        if *device == self.local_device {
            return;
        }
        let Some(peer) = self.peers.get_mut(device) else {
            return;
        };
        peer.reachable = reachable;
        if !reachable && !peer.connected {
            if self
                .pending_edge_crossing
                .as_ref()
                .is_some_and(|p| p.crossing.target_device == *device)
            {
                self.pending_edge_crossing = None;
                self.resistance.reset_push();
            }
            if self
                .active_approach
                .as_ref()
                .is_some_and(|(id, _, _, _, _)| id == device)
            {
                self.clear_edge_approach(effects);
            }
            self.evict_peer_from_slides(device, None, true, effects);
        }
    }

    /// Promotes an active `Physical` control session on peer `X` in-place to `SlideScreen`
    /// ("拉入画面"): releases any physically held remote keys/buttons cleanly, unlocks the local
    /// OS cursor, keeps remote focus/lease continuously on `X` via `remote_window_target`, and
    /// opens the `SlideScreen` viewport on the monitor that currently held the cursor.
    fn handle_promote_physical_to_slide(
        &mut self,
        edge_override: Option<Edge>,
        now_ms: u64,
        effects: &mut Vec<EngineEffect>,
    ) {
        if !self.focus.is_remote() {
            effects.push(EngineEffect::DiagnosticWarning(
                "cannot promote to SlideScreen: no active physical remote session".to_owned(),
            ));
            return;
        }
        let target = self.focus.active_device.clone();
        let (prev_x, prev_y) = (self.cursor_x_px, self.cursor_y_px);

        let target_valid = self.is_peer_connected(&target)
            && !self.layout.is_blocked(&target)
            && !self.layout.is_blocked(&self.local_device)
            && self.layout.get(&target).is_some();
        if !target_valid {
            effects.push(EngineEffect::DiagnosticWarning(format!(
                "cannot promote `{target}` to SlideScreen (peer unavailable); reclaiming local focus"
            )));
            self.reclaim_local_focus(FocusReason::PeerDisconnected, now_ms, effects);
            return;
        }

        let slide_edge = edge_override.unwrap_or_else(|| self.slide_edge_for_peer(&target));
        let entry_display_index = self.layout.get(&target).map_or(0, |placed| {
            placed
                .monitors()
                .iter()
                .position(|m| m.contains(prev_x, prev_y))
                .map_or_else(
                    || select_entry_monitor_index(placed.monitors(), slide_edge, 0.5),
                    |idx| idx as u32,
                )
        });
        let monitor_index = self.normalize_local_monitor_index(self.last_local_monitor_index);
        let (local_x, local_y) = self
            .local_monitor_rect(monitor_index)
            .map_or((0.0, 0.0), |(mx, my, mw, mh)| (mx + mw * 0.5, my + mh * 0.5));

        self.pending_edge_crossing = None;
        self.clear_edge_approach(effects);

        // Guaranteed key/button release before unlocking local cursor and switching to slide input.
        self.release_remote_inputs(&target, effects);

        // Transition edge focus back to local (unlocking OS cursor) WITHOUT sending `FocusLeave`
        // to `target`, preserving its active control lease seamlessly across the handoff.
        self.focus.generation += 1;
        self.focus.active_device = self.local_device.clone();
        self.focus.reason = FocusReason::ExplicitCommand;
        self.focus.foreground_app = self
            .peers
            .get(&self.local_device)
            .and_then(|p| p.foreground_app.clone());
        self.cursor_x_px = local_x;
        self.cursor_y_px = local_y;
        self.last_escape_down_ms = None;

        effects.push(EngineEffect::ReleaseLocalInput {
            warp_x_px: local_x,
            warp_y_px: local_y,
        });
        effects.push(EngineEffect::FocusChanged(self.focus.clone()));

        if let Some(peer) = self.peers.get_mut(&target)
            && peer.idle_timeout_ms.is_some()
        {
            peer.last_heartbeat_ms = now_ms;
        }

        // Bind remote-window control directly onto `target` at `(prev_x, prev_y)` so the remote
        // peer keeps its lease and cursor position with strictly monotonic focus generation.
        self.remote_window_target = Some(target.clone());
        self.emit_remote_window_reliable_warp(&target, prev_x, prev_y, effects);

        self.evict_peer_from_slides(&target, Some(monitor_index), false, effects);
        if self.has_active_slide_on(monitor_index) {
            self.exit_monitor_slides_inner(monitor_index, false, false, effects);
        }
        let return_edge_occupied =
            self.is_return_edge_occupied(monitor_index, slide_edge.opposite());
        self.monitor_slides
            .entry(monitor_index)
            .or_default()
            .push(MonitorSlideEntry {
                target: target.clone(),
                dock_edge: slide_edge,
            });
        self.last_active_slide_monitor = Some(monitor_index);
        self.resistance.record_manual_cross_edge(slide_edge, now_ms);
        effects.push(EngineEffect::SlideFocusEntered {
            target: target.clone(),
            edge: slide_edge,
            travel_edge: slide_edge,
            entry_display_index,
            has_chained_parent: false,
            monitor_index,
            return_edge_occupied,
            needs_connect: false,
        });
        effects.push(EngineEffect::ViewModeHandoff {
            target,
            from: CrossingMode::Physical,
            to: CrossingMode::SlideScreen,
        });
    }

    /// Synchronizes `monitor_slides[monitor_index]` with an already-presented Slide Viewport
    /// target (e.g. after Standalone Viewer -> Slide Viewport handoff "切为滑入") without dropping
    /// an active `remote_window_target` lease or stranding keys.
    fn handle_sync_slide_viewport_target(
        &mut self,
        target: DeviceId,
        monitor_index: usize,
        edge_override: Option<Edge>,
        now_ms: u64,
        effects: &mut Vec<EngineEffect>,
    ) {
        if target == self.local_device
            || !self.is_peer_slide_eligible(&target)
            || self.layout.is_blocked(&target)
            || self.layout.is_blocked(&self.local_device)
            || self.layout.get(&target).is_none()
        {
            effects.push(EngineEffect::DiagnosticWarning(format!(
                "cannot sync SlideScreen viewport target `{target}` (unavailable or blocked)"
            )));
            return;
        }
        let monitor_index = self.normalize_local_monitor_index(monitor_index);
        if self.focus.is_remote() {
            if self.focus.active_device == target {
                self.last_local_monitor_index = monitor_index;
                self.handle_promote_physical_to_slide(edge_override, now_ms, effects);
                return;
            }
            self.reclaim_local_focus(FocusReason::ExplicitCommand, now_ms, effects);
        }
        if self
            .remote_window_target
            .as_ref()
            .is_some_and(|rw| rw != &target)
        {
            self.release_remote_window_control(effects);
        }
        let slide_edge = edge_override.unwrap_or_else(|| self.slide_edge_for_peer(&target));
        self.pending_edge_crossing = None;
        self.clear_edge_approach(effects);
        if let Some(peer) = self.peers.get_mut(&target)
            && peer.idle_timeout_ms.is_some()
        {
            peer.last_heartbeat_ms = now_ms;
        }
        // Same-peer mutual exclusion across sibling monitors without dropping `target`'s lease.
        self.evict_peer_from_slides(&target, Some(monitor_index), false, effects);
        if let Some((prev_target, prev_edge)) = self
            .active_slide_on(monitor_index)
            .map(|(id, e)| (id.clone(), e))
        {
            if prev_target == target && prev_edge == slide_edge {
                self.last_active_slide_monitor = Some(monitor_index);
                return;
            }
            self.monitor_slides.remove(&monitor_index);
            effects.push(EngineEffect::SlideFocusExited {
                target: prev_target,
                edge: prev_edge,
                monitor_index,
                warp_px: None,
            });
        }
        self.monitor_slides
            .entry(monitor_index)
            .or_default()
            .push(MonitorSlideEntry {
                target,
                dock_edge: slide_edge,
            });
        self.last_active_slide_monitor = Some(monitor_index);
    }

    /// Demotes an active `SlideScreen` or Standalone Viewer session on a physical-capable peer `X`
    /// in-place back to `Physical` ("放回原屏"): releases any held slide/remote-window keys/buttons
    /// safely, keeps focus on `X` without dropping its lease, and restores physical cursor
    /// boundary tracking.
    #[allow(clippy::too_many_lines)]
    fn handle_demote_slide_to_physical(
        &mut self,
        target_override: Option<DeviceId>,
        entry_x_px: Option<f32>,
        entry_y_px: Option<f32>,
        now_ms: u64,
        effects: &mut Vec<EngineEffect>,
    ) {
        let resolved = if let Some(explicit) = target_override {
            let hosting_mon = self.monitor_hosting_slide_peer(&explicit);
            Some((explicit, hosting_mon))
        } else if let Some(mon_idx) = self.preferred_slide_monitor()
            && let Some((target, _)) = self.active_slide_on(mon_idx)
        {
            Some((target.clone(), Some(mon_idx)))
        } else {
            self.remote_window_target
                .clone()
                .map(|target| (target, None))
        };

        let Some((target, hosting_monitor)) = resolved else {
            effects.push(EngineEffect::DiagnosticWarning(
                "cannot demote to Physical: no active SlideScreen or remote viewer session"
                    .to_owned(),
            ));
            return;
        };

        self.pending_edge_crossing = None;
        self.clear_edge_approach(effects);

        if !self.can_demote_slide_to_physical(&target) {
            // The viewer may have closed already. End this target's capture
            // even if only its physical capability changed during the handoff.
            if let Some(mon_idx) = hosting_monitor {
                self.exit_monitor_slides(mon_idx, false, effects);
                if self.remote_window_target.as_ref() == Some(&target) {
                    self.release_remote_window_control(effects);
                }
            } else if self.remote_window_target.as_ref() == Some(&target) {
                self.release_remote_window_control(effects);
            }
            effects.push(EngineEffect::DiagnosticWarning(format!(
                "cannot demote `{target}` from SlideScreen to Physical (unavailable or portable mode)"
            )));
            return;
        }

        let Some(placed) = self.layout.get(&target) else {
            if let Some(mon_idx) = hosting_monitor {
                self.exit_monitor_slides(mon_idx, false, effects);
            }
            return;
        };
        let (rx, ry) = match (entry_x_px, entry_y_px) {
            (Some(x), Some(y)) if x.is_finite() && y.is_finite() => {
                let (cx, cy) = self
                    .clamp_remote_coords(&target, x, y)
                    .unwrap_or_else(|| placed.primary_center());
                if placed.contains_pixel(cx, cy) {
                    (cx, cy)
                } else {
                    placed.primary_center()
                }
            }
            _ => match self.remote_window_last_reliable_warp {
                Some((ref prev_id, px, py))
                    if prev_id == &target && placed.contains_pixel(px, py) =>
                {
                    (px, py)
                }
                _ => placed.primary_center(),
            },
        };

        // If a different peer currently held physical focus, release it cleanly first.
        let already_remote_on_target = self.focus.is_remote() && self.focus.active_device == target;
        let was_capturing_physical = self.focus.is_remote();
        if self.focus.is_remote() && !already_remote_on_target {
            let prev_remote = self.focus.active_device.clone();
            self.release_remote_inputs(&prev_remote, effects);
            effects.push(EngineEffect::SendControl {
                target: prev_remote.clone(),
                message: ControlMessage::FocusLeave {
                    target: prev_remote,
                    generation: self.focus.generation,
                },
            });
        }

        // If a different remote window somehow held control, release it cleanly first.
        if self
            .remote_window_target
            .as_ref()
            .is_some_and(|rw| rw != &target)
        {
            self.release_remote_window_control(effects);
        }

        // Release any held keys/buttons on `target` WITHOUT sending `FocusLeave`, keeping the
        // remote control lease continuous across the demotion.
        let was_relative_locked = self.remote_window_relative_lock;
        let had_kb = self.remote_window_kb_capture;
        if self.remote_window_target.as_ref() == Some(&target) {
            self.release_remote_window_inputs(&target, effects);
        }
        self.remote_window_target = None;
        self.remote_window_kb_capture = false;
        self.remote_window_relative_lock = false;
        self.remote_window_last_reliable_warp = None;
        self.last_escape_down_ms = None;
        if had_kb {
            effects.push(EngineEffect::SetKeyboardPassthrough { enabled: false });
        }

        // Entering Physical mode locks the local OS cursor, so exit all active slide viewports
        // cleanly (without sending `FocusLeave` to `target`).
        let slide_monitors: Vec<usize> = self.monitor_slides.keys().copied().collect();
        for mon_idx in slide_monitors {
            if let Some(mut stack) = self.monitor_slides.remove(&mon_idx)
                && let Some(top) = stack.pop()
            {
                effects.push(EngineEffect::SlideFocusExited {
                    target: top.target,
                    edge: top.dock_edge,
                    monitor_index: mon_idx,
                    warp_px: None,
                });
            }
        }
        self.last_active_slide_monitor = None;

        if let Some(peer) = self.peers.get_mut(&target)
            && peer.idle_timeout_ms.is_some()
        {
            peer.last_heartbeat_ms = now_ms;
        }

        if already_remote_on_target {
            return;
        }

        self.focus.generation += 1;
        self.focus.active_device = target.clone();
        self.focus.reason = FocusReason::ExplicitCommand;
        self.focus.foreground_app = self
            .peers
            .get(&target)
            .and_then(|p| p.foreground_app.clone());
        self.cursor_x_px = rx;
        self.cursor_y_px = ry;
        self.resistance.record_manual_cross(now_ms);

        // Reuse the existing cursor lock if relative-lock or physical capture was already active;
        // otherwise acquire it.
        if !was_relative_locked && !was_capturing_physical {
            effects.push(EngineEffect::CaptureLocalInput { lock_cursor: true });
        }
        effects.push(EngineEffect::SendControl {
            target: target.clone(),
            message: ControlMessage::FocusEnter {
                target: target.clone(),
                entry_x_px: rx,
                entry_y_px: ry,
                generation: self.focus.generation,
            },
        });
        effects.push(EngineEffect::SendDatagram {
            target: target.clone(),
            frame: DatagramFrame::PointerWarp {
                seq: self.focus.generation as u32,
                x_px: rx,
                y_px: ry,
            },
        });
        effects.push(EngineEffect::FocusChanged(self.focus.clone()));
        effects.push(EngineEffect::ViewModeHandoff {
            target,
            from: CrossingMode::SlideScreen,
            to: CrossingMode::Physical,
        });
    }

    fn handle_wake_display_result(
        &mut self,
        device: &DeviceId,
        result: WakeDisplayResult,
        effects: &mut Vec<EngineEffect>,
    ) {
        if result.awake {
            self.layout.set_screen_asleep(device, false);
        } else {
            let detail = result
                .error
                .unwrap_or_else(|| "remote display failed to wake".to_owned());
            effects.push(EngineEffect::DiagnosticWarning(format!(
                "wake display failed for `{device}`: {detail}"
            )));
        }
    }

    fn emit_wake_display_request(
        &mut self,
        target: &DeviceId,
        slide_in: bool,
        needs_connect: bool,
        effects: &mut Vec<EngineEffect>,
    ) {
        self.wake_request_seq = self.wake_request_seq.wrapping_add(1);
        let request_id = self.wake_request_seq;
        effects.push(EngineEffect::RequestDisplayWake {
            target: target.clone(),
            request_id,
            slide_in,
            needs_connect,
        });
        if !needs_connect && self.is_peer_connected(target) {
            effects.push(EngineEffect::SendControl {
                target: target.clone(),
                message: ControlMessage::WakeDisplay(Box::new(WakeDisplay {
                    request_id,
                    reason: Some(
                        if slide_in { "slide_in" } else { "explicit_focus" }.to_owned(),
                    ),
                })),
            });
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn update_edge_approach(
        &mut self,
        target: DeviceId,
        edge: Edge,
        monitor_index: usize,
        progress: f32,
        segment: (f32, f32),
        dx_px: f32,
        dy_px: f32,
        input_now_ms: u64,
        push_state: Option<(Edge, u64, f32)>,
        from_tick: bool,
        effects: &mut Vec<EngineEffect>,
    ) {
        let (start_ratio, end_ratio) = segment;
        if let Some((ref prev_target, prev_edge, prev_monitor, prev_start, prev_end)) =
            self.active_approach
            && (prev_target != &target
                || prev_edge != edge
                || prev_monitor != monitor_index
                || (prev_start - start_ratio).abs() > f32::EPSILON
                || (prev_end - end_ratio).abs() > f32::EPSILON)
        {
            let edge_dist_px = self.edge_distance_for_monitor(prev_monitor, prev_edge);
            self.last_edge_approach_clear = Some(EdgeApproachClearDiag {
                reason: EdgeApproachClearReason::TargetSwitched,
                edge: prev_edge,
                monitor_index: prev_monitor,
                prev_progress: self.active_approach_progress,
                x_px: self.cursor_x_px,
                y_px: self.cursor_y_px,
                dx_px,
                dy_px,
                edge_dist_px,
                input_now_ms,
                push_started_ms: push_state.map(|(_, s, _)| s),
                push_accumulated_mm: push_state.map_or(0.0, |(_, _, mm)| mm),
                from_tick,
            });
            let prev_target = prev_target.clone();
            effects.push(EngineEffect::EdgeApproach {
                target: prev_target,
                edge: prev_edge,
                progress: 0.0,
                start_ratio: prev_start,
                end_ratio: prev_end,
                monitor_index: prev_monitor,
            });
        }
        let clamped = progress.clamp(0.0, 1.0);
        self.active_approach = Some((target.clone(), edge, monitor_index, start_ratio, end_ratio));
        self.active_approach_progress = clamped;
        effects.push(EngineEffect::EdgeApproach {
            target,
            edge,
            progress: clamped,
            start_ratio,
            end_ratio,
            monitor_index,
        });
    }

    fn edge_distance_for_monitor(&self, monitor_index: usize, edge: Edge) -> f32 {
        let Some((mx, my, mw, mh)) = self.local_monitor_rect(monitor_index) else {
            return 0.0;
        };
        let max_x = (mx + mw - 1.0).max(mx);
        let max_y = (my + mh - 1.0).max(my);
        match edge {
            Edge::Right => (max_x - self.cursor_x_px).max(0.0),
            Edge::Left => (self.cursor_x_px - mx).max(0.0),
            Edge::Bottom => (max_y - self.cursor_y_px).max(0.0),
            Edge::Top => (self.cursor_y_px - my).max(0.0),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn clear_edge_approach_with_diag(
        &mut self,
        reason: EdgeApproachClearReason,
        dx_px: f32,
        dy_px: f32,
        input_now_ms: u64,
        push_state: Option<(Edge, u64, f32)>,
        from_tick: bool,
        effects: &mut Vec<EngineEffect>,
    ) {
        let prev_progress = self.active_approach_progress;
        self.active_approach_progress = 0.0;
        if let Some((target, edge, monitor_index, start_ratio, end_ratio)) =
            self.active_approach.take()
        {
            let edge_dist_px = self.edge_distance_for_monitor(monitor_index, edge);
            self.last_edge_approach_clear = Some(EdgeApproachClearDiag {
                reason,
                edge,
                monitor_index,
                prev_progress,
                x_px: self.cursor_x_px,
                y_px: self.cursor_y_px,
                dx_px,
                dy_px,
                edge_dist_px,
                input_now_ms,
                push_started_ms: push_state.map(|(_, s, _)| s),
                push_accumulated_mm: push_state.map_or(0.0, |(_, _, mm)| mm),
                from_tick,
            });
            effects.push(EngineEffect::EdgeApproach {
                target,
                edge,
                progress: 0.0,
                start_ratio,
                end_ratio,
                monitor_index,
            });
        }
    }

    fn clear_edge_approach(&mut self, effects: &mut Vec<EngineEffect>) {
        self.clear_edge_approach_with_diag(
            EdgeApproachClearReason::ModeOrLayoutChanged,
            0.0,
            0.0,
            0,
            None,
            false,
            effects,
        );
    }

    /// Returns the local display edge along which `target` is reachable via a portal slot,
    /// direct physical seam, or chain offline bridge-collapse.
    fn seam_edge_between_local(&self, target: &DeviceId) -> Option<Edge> {
        self.layout
            .bridged_seam_edge(&self.local_device, target, |id| {
                self.is_peer_slide_eligible(id)
            })
    }

    /// Infers a sensible slide edge from the relative millimeter centers of `local` and `target`
    /// when `target` is detached (e.g. WAN peer or `Portable` explicit focus).
    fn inferred_edge_from_local(&self, target: &DeviceId) -> Edge {
        let (Some(local), Some(peer)) =
            (self.layout.get(&self.local_device), self.layout.get(target))
        else {
            return Edge::Right;
        };
        let lcx = f32::midpoint(local.left_mm(), local.right_mm());
        let lcy = f32::midpoint(local.top_mm(), local.bottom_mm());
        let pcx = f32::midpoint(peer.left_mm(), peer.right_mm());
        let pcy = f32::midpoint(peer.top_mm(), peer.bottom_mm());
        let dx = pcx - lcx;
        let dy = pcy - lcy;
        if dx.abs() >= dy.abs() {
            if dx < 0.0 { Edge::Left } else { Edge::Right }
        } else if dy < 0.0 {
            Edge::Top
        } else {
            Edge::Bottom
        }
    }

    fn slide_edge_for_peer(&self, target: &DeviceId) -> Edge {
        self.seam_edge_between_local(target)
            .unwrap_or_else(|| self.inferred_edge_from_local(target))
    }

    fn release_remote_inputs(&mut self, target: &DeviceId, effects: &mut Vec<EngineEffect>) {
        let mut extra_keys = SmallSortedSet::with_capacity(16);
        for &k in self.remote_held_keys.as_slice() {
            extra_keys.insert(k);
        }
        self.keymap.drain_active_translated_into(|k| {
            extra_keys.insert(k);
        });
        self.remote_held_keys.clear();

        let had_inputs = !extra_keys.is_empty() || !self.remote_held_buttons.is_empty();

        for &code in extra_keys.as_slice() {
            effects.push(EngineEffect::SendControl {
                target: target.clone(),
                message: ControlMessage::Key {
                    code,
                    state: KeyState::Up,
                },
            });
        }

        for &button in self.remote_held_buttons.as_slice() {
            effects.push(EngineEffect::SendControl {
                target: target.clone(),
                message: ControlMessage::MouseButton {
                    button,
                    state: ButtonState::Up,
                },
            });
        }
        self.remote_held_buttons.clear();

        if had_inputs {
            effects.push(EngineEffect::SendControl {
                target: target.clone(),
                message: ControlMessage::ReleaseAllInputs,
            });
        }
    }

    fn can_remote_window_control(&self, target: &DeviceId) -> bool {
        // Explicit remote-window / mobile screen control is decoupled from 2D physical
        // seam overlap (`layout.is_blocked`), which only guards physical edge crossing & slides.
        *target != self.local_device
            && !self.focus.is_remote()
            && self.is_peer_connected(target)
            && !self.layout.is_asleep(target)
            && self.layout.get(target).is_some()
    }

    pub fn clamp_remote_coords(
        &self,
        target: &DeviceId,
        x_px: f32,
        y_px: f32,
    ) -> Option<(f32, f32)> {
        if !x_px.is_finite() || !y_px.is_finite() {
            return None;
        }
        let placed = self.layout.get(target)?;
        let max_x = placed.info.display.pixel_width.saturating_sub(1) as f32;
        let max_y = placed.info.display.pixel_height.saturating_sub(1) as f32;
        Some((x_px.clamp(0.0, max_x), y_px.clamp(0.0, max_y)))
    }

    fn release_remote_window_keys(&mut self, target: &DeviceId, effects: &mut Vec<EngineEffect>) -> bool {
        let mut extra_keys = SmallSortedSet::with_capacity(16);
        for &k in self.remote_window_held_keys.as_slice() {
            extra_keys.insert(k);
        }
        self.keymap.drain_active_translated_into(|k| {
            extra_keys.insert(k);
        });
        self.remote_window_held_keys.clear();

        let had_keys = !extra_keys.is_empty();
        for &code in extra_keys.as_slice() {
            effects.push(EngineEffect::SendControl {
                target: target.clone(),
                message: ControlMessage::Key {
                    code,
                    state: KeyState::Up,
                },
            });
        }
        if had_keys {
            effects.push(EngineEffect::SendControl {
                target: target.clone(),
                message: ControlMessage::ModifierSync { mask: 0 },
            });
        }
        had_keys
    }

    fn release_remote_window_inputs(&mut self, target: &DeviceId, effects: &mut Vec<EngineEffect>) {
        let had_keys = self.release_remote_window_keys(target, effects);
        let had_buttons = !self.remote_window_held_buttons.is_empty();
        for &button in self.remote_window_held_buttons.as_slice() {
            effects.push(EngineEffect::SendControl {
                target: target.clone(),
                message: ControlMessage::MouseButton {
                    button,
                    state: ButtonState::Up,
                },
            });
        }
        self.remote_window_held_buttons.clear();

        if had_keys || had_buttons {
            effects.push(EngineEffect::SendControl {
                target: target.clone(),
                message: ControlMessage::ReleaseAllInputs,
            });
        }
    }

    fn enter_remote_window_target(
        &mut self,
        target: &DeviceId,
        entry_coords: Option<(f32, f32)>,
        now_ms: Option<u64>,
        effects: &mut Vec<EngineEffect>,
    ) -> bool {
        if self.remote_window_target.as_ref() == Some(target) {
            return false;
        }
        self.release_remote_window_control(effects);
        if let Some(ts) = now_ms
            && let Some(peer) = self.peers.get_mut(target)
            && peer.idle_timeout_ms.is_some()
        {
            peer.last_heartbeat_ms = ts;
        }
        self.remote_window_target = Some(target.clone());
        let coords = entry_coords
            .or_else(|| self.layout.get(target).map(super::layout::PlacedDevice::primary_center));
        if let Some((cx, cy)) = coords {
            self.emit_remote_window_reliable_warp(target, cx, cy, effects);
        }
        true
    }

    fn release_remote_window_control(&mut self, effects: &mut Vec<EngineEffect>) {
        let had_kb = self.remote_window_kb_capture;
        let had_rel = self.remote_window_relative_lock;
        self.remote_window_kb_capture = false;
        self.remote_window_relative_lock = false;
        self.remote_window_last_reliable_warp = None;
        self.last_escape_down_ms = None;
        if let Some(prev) = self.remote_window_target.take() {
            self.release_remote_window_inputs(&prev, effects);
            self.focus.generation += 1;
            effects.push(EngineEffect::SendControl {
                target: prev.clone(),
                message: ControlMessage::FocusLeave {
                    target: prev,
                    generation: self.focus.generation,
                },
            });
        }
        if had_kb {
            effects.push(EngineEffect::SetKeyboardPassthrough { enabled: false });
        }
        if had_rel {
            effects.push(EngineEffect::ReleaseLocalInput {
                warp_x_px: self.cursor_x_px,
                warp_y_px: self.cursor_y_px,
            });
        }
    }

    fn handle_set_remote_window_relative_lock(
        &mut self,
        target: Option<DeviceId>,
        locked: bool,
        now_ms: u64,
        effects: &mut Vec<EngineEffect>,
    ) {
        if !locked {
            if self.remote_window_relative_lock {
                self.remote_window_relative_lock = false;
                self.last_escape_down_ms = None;
                if let Some(prev) = self.remote_window_target.clone() {
                    self.release_remote_window_inputs(&prev, effects);
                }
                if self.remote_window_kb_capture {
                    self.remote_window_kb_capture = false;
                    effects.push(EngineEffect::SetKeyboardPassthrough { enabled: false });
                }
                effects.push(EngineEffect::ReleaseLocalInput {
                    warp_x_px: self.cursor_x_px,
                    warp_y_px: self.cursor_y_px,
                });
            }
            return;
        }
        let Some(next) = target.filter(|t| self.can_remote_window_control(t)) else {
            self.release_remote_window_control(effects);
            return;
        };
        self.enter_remote_window_target(&next, None, Some(now_ms), effects);
        if !self.remote_window_kb_capture {
            self.remote_window_kb_capture = true;
            effects.push(EngineEffect::SetKeyboardPassthrough { enabled: true });
        }
        if !self.remote_window_relative_lock {
            self.remote_window_relative_lock = true;
            effects.push(EngineEffect::CaptureLocalInput { lock_cursor: true });
        }
    }

    fn handle_set_remote_window_control(
        &mut self,
        target: Option<DeviceId>,
        keyboard_capture: bool,
        now_ms: u64,
        effects: &mut Vec<EngineEffect>,
    ) {
        let Some(next) = target.filter(|t| self.can_remote_window_control(t)) else {
            self.release_remote_window_control(effects);
            return;
        };

        self.enter_remote_window_target(&next, None, Some(now_ms), effects);

        if self.remote_window_kb_capture != keyboard_capture {
            if !keyboard_capture {
                // Relative capture ends with the keyboard. An ordinary viewer
                // drag, however, can continue while keyboard passthrough is off.
                if self.remote_window_relative_lock {
                    self.handle_set_remote_window_relative_lock(None, false, now_ms, effects);
                    return;
                }
                let _ = self.release_remote_window_keys(&next, effects);
                self.last_escape_down_ms = None;
            }
            self.remote_window_kb_capture = keyboard_capture;
            effects.push(EngineEffect::SetKeyboardPassthrough {
                enabled: keyboard_capture,
            });
        }
    }

    fn emit_remote_window_warp(
        &mut self,
        target: &DeviceId,
        x_px: f32,
        y_px: f32,
        effects: &mut Vec<EngineEffect>,
    ) {
        self.focus.generation += 1;
        effects.push(EngineEffect::SendDatagram {
            target: target.clone(),
            frame: DatagramFrame::PointerWarp {
                seq: self.focus.generation as u32,
                x_px,
                y_px,
            },
        });
    }

    /// Emits a Lane-0 ordered `FocusEnter` alongside a Lane-1 fast-path `PointerWarp` sharing the
    /// same `generation`, guaranteeing the receiver warps to `(x_px, y_px)` strictly BEFORE any
    /// immediately following Lane-0 `ControlMessage::MouseButton` (deduplicated by `EntryWarpTracker`).
    fn emit_remote_window_reliable_warp(
        &mut self,
        target: &DeviceId,
        x_px: f32,
        y_px: f32,
        effects: &mut Vec<EngineEffect>,
    ) {
        self.focus.generation += 1;
        self.remote_window_last_reliable_warp = Some((target.clone(), x_px, y_px));
        effects.push(EngineEffect::SendControl {
            target: target.clone(),
            message: ControlMessage::FocusEnter {
                target: target.clone(),
                entry_x_px: x_px,
                entry_y_px: y_px,
                generation: self.focus.generation,
            },
        });
        effects.push(EngineEffect::SendDatagram {
            target: target.clone(),
            frame: DatagramFrame::PointerWarp {
                seq: self.focus.generation as u32,
                x_px,
                y_px,
            },
        });
    }

    fn handle_remote_window_pointer_move(
        &mut self,
        target: &DeviceId,
        x_px: f32,
        y_px: f32,
        effects: &mut Vec<EngineEffect>,
    ) {
        if !self.can_remote_window_control(target) {
            return;
        }
        let Some((cx, cy)) = self.clamp_remote_coords(target, x_px, y_px) else {
            return;
        };
        if !self.enter_remote_window_target(target, Some((cx, cy)), None, effects) {
            self.emit_remote_window_warp(target, cx, cy, effects);
        }
    }

    fn handle_remote_window_mouse_button(
        &mut self,
        target: DeviceId,
        x_px: f32,
        y_px: f32,
        button: MouseButton,
        state: ButtonState,
        effects: &mut Vec<EngineEffect>,
    ) {
        if !self.can_remote_window_control(&target) {
            return;
        }
        let coords = self.clamp_remote_coords(&target, x_px, y_px);
        let entered = self.enter_remote_window_target(&target, coords, None, effects);
        if !entered && let Some((cx, cy)) = coords {
            let need_reliable_warp = match state {
                // Always send an ordered Lane-0 warp ahead of ButtonState::Down so UDP Lane-1
                // PointerWarp loss or cross-lane reordering can never land ACTION_DOWN at a stale
                // position (which turns taps into drags on Android).
                ButtonState::Down => true,
                // On release, only emit a Lane-0 warp when coordinates moved since the last Lane-0
                // warp (avoids redundant 0px ACTION_MOVE on stationary taps while keeping drag
                // endpoints 100% accurate).
                ButtonState::Up => self.remote_window_last_reliable_warp.as_ref().is_none_or(
                    |(prev_target, px, py)| {
                        prev_target != &target || (cx - *px).abs() >= 0.5 || (cy - *py).abs() >= 0.5
                    },
                ),
            };
            if need_reliable_warp {
                self.emit_remote_window_reliable_warp(&target, cx, cy, effects);
            }
        }
        match state {
            ButtonState::Down => {
                self.remote_window_held_buttons.insert(button);
            }
            ButtonState::Up => {
                self.remote_window_held_buttons.remove(&button);
            }
        }
        effects.push(EngineEffect::SendControl {
            target,
            message: ControlMessage::MouseButton { button, state },
        });
    }

    fn handle_remote_window_scroll(
        &mut self,
        target: DeviceId,
        x_px: f32,
        y_px: f32,
        dx: f32,
        dy: f32,
        effects: &mut Vec<EngineEffect>,
    ) {
        if !dx.is_finite() || !dy.is_finite() || (dx == 0.0 && dy == 0.0) {
            return;
        }
        if !self.can_remote_window_control(&target) {
            return;
        }
        let coords = self.clamp_remote_coords(&target, x_px, y_px);
        self.enter_remote_window_target(&target, coords, None, effects);
        self.datagram_seq = self.datagram_seq.wrapping_add(1);
        effects.push(EngineEffect::SendDatagram {
            target,
            frame: DatagramFrame::Scroll {
                seq: self.datagram_seq,
                dx,
                dy,
            },
        });
    }

    fn handle_remote_window_hotkey(
        &mut self,
        target: DeviceId,
        modifiers: &[KeyCode],
        key: KeyCode,
        effects: &mut Vec<EngineEffect>,
    ) {
        if !self.can_remote_window_control(&target) {
            return;
        }
        self.enter_remote_window_target(&target, None, None, effects);
        if !self.remote_window_held_keys.is_empty() {
            let _ = self.release_remote_window_keys(&target, effects);
        }
        for &m in modifiers {
            effects.push(EngineEffect::SendControl {
                target: target.clone(),
                message: ControlMessage::Key {
                    code: m,
                    state: KeyState::Down,
                },
            });
        }
        if !modifiers.is_empty() {
            effects.push(EngineEffect::SendControl {
                target: target.clone(),
                message: ControlMessage::ModifierSync {
                    mask: modifier_mask_from_keys(modifiers),
                },
            });
        }
        effects.push(EngineEffect::SendControl {
            target: target.clone(),
            message: ControlMessage::Key {
                code: key,
                state: KeyState::Down,
            },
        });
        effects.push(EngineEffect::SendControl {
            target: target.clone(),
            message: ControlMessage::Key {
                code: key,
                state: KeyState::Up,
            },
        });
        for &m in modifiers.iter().rev() {
            effects.push(EngineEffect::SendControl {
                target: target.clone(),
                message: ControlMessage::Key {
                    code: m,
                    state: KeyState::Up,
                },
            });
        }
        if !modifiers.is_empty() {
            effects.push(EngineEffect::SendControl {
                target,
                message: ControlMessage::ModifierSync { mask: 0 },
            });
        }
    }

    fn handle_remote_window_pointer_delta(
        &mut self,
        target: &DeviceId,
        dx: f32,
        dy: f32,
        effects: &mut Vec<EngineEffect>,
    ) {
        if !dx.is_finite() || !dy.is_finite() || (dx == 0.0 && dy == 0.0) {
            return;
        }
        if !self.can_remote_window_control(target) {
            return;
        }
        self.enter_remote_window_target(target, None, None, effects);
        self.datagram_seq = self.datagram_seq.wrapping_add(1);
        effects.push(EngineEffect::SendDatagram {
            target: target.clone(),
            frame: DatagramFrame::PointerDelta {
                seq: self.datagram_seq,
                dx,
                dy,
            },
        });
    }

    fn handle_remote_window_relative_mouse_button(
        &mut self,
        target: DeviceId,
        button: MouseButton,
        state: ButtonState,
        effects: &mut Vec<EngineEffect>,
    ) {
        if !self.can_remote_window_control(&target) {
            return;
        }
        self.enter_remote_window_target(&target, None, None, effects);
        match state {
            ButtonState::Down => {
                self.remote_window_held_buttons.insert(button);
            }
            ButtonState::Up => {
                self.remote_window_held_buttons.remove(&button);
            }
        }
        effects.push(EngineEffect::SendControl {
            target,
            message: ControlMessage::MouseButton { button, state },
        });
    }

    fn handle_remote_window_relative_scroll(
        &mut self,
        target: DeviceId,
        dx: f32,
        dy: f32,
        effects: &mut Vec<EngineEffect>,
    ) {
        if !dx.is_finite() || !dy.is_finite() || (dx == 0.0 && dy == 0.0) {
            return;
        }
        if !self.can_remote_window_control(&target) {
            return;
        }
        self.enter_remote_window_target(&target, None, None, effects);
        self.datagram_seq = self.datagram_seq.wrapping_add(1);
        effects.push(EngineEffect::SendDatagram {
            target,
            frame: DatagramFrame::Scroll {
                seq: self.datagram_seq,
                dx,
                dy,
            },
        });
    }

    fn handle_remote_window_input_text(
        &mut self,
        target: DeviceId,
        text: String,
        effects: &mut Vec<EngineEffect>,
    ) {
        if text.is_empty() || text.len() > unbezel_proto::MAX_INPUT_TEXT_BYTES {
            return;
        }
        if !self.can_remote_window_control(&target) {
            return;
        }
        self.enter_remote_window_target(&target, None, None, effects);
        effects.push(EngineEffect::SendControl {
            target,
            message: ControlMessage::InputText {
                generation: self.focus.generation,
                text,
            },
        });
    }

    fn execute_emergency_escape(
        &mut self,
        action: EmergencyEscapeAction,
        now_ms: u64,
        effects: &mut Vec<EngineEffect>,
    ) {
        match action {
            EmergencyEscapeAction::None => {}
            EmergencyEscapeAction::GlobalAll => {
                if let Some((_, edge)) = self.active_slide() {
                    self.resistance.record_manual_cross_same_edge(edge, now_ms);
                }
                self.exit_all_slides(false, effects);
                if self.remote_window_kb_capture || self.remote_window_target.is_some() {
                    self.release_remote_window_control(effects);
                }
                self.reclaim_local_focus(FocusReason::EmergencyEscape, now_ms, effects);
            }
            EmergencyEscapeAction::ScopedEscape => {
                if self.focus.is_remote() {
                    self.exit_all_slides(false, effects);
                    if self.remote_window_kb_capture || self.remote_window_target.is_some() {
                        self.release_remote_window_control(effects);
                    }
                    self.reclaim_local_focus(FocusReason::EmergencyEscape, now_ms, effects);
                    return;
                }
                let target_slide_monitor =
                    if self.remote_window_kb_capture || self.remote_window_relative_lock {
                        self.remote_window_target
                            .as_ref()
                            .and_then(|t| self.monitor_hosting_slide_peer(t))
                    } else {
                        let cm = self.local_monitor_index_at_cursor();
                        if self.has_active_slide_on(cm) {
                            Some(cm)
                        } else {
                            self.last_active_slide_monitor
                                .filter(|&m| self.has_active_slide_on(m))
                                .or_else(|| self.monitor_slides.keys().next_back().copied())
                        }
                    };
                if let Some(mon_idx) = target_slide_monitor {
                    if let Some((_, edge)) = self.active_slide_on(mon_idx) {
                        self.resistance
                            .record_manual_cross_same_edge_on(mon_idx, edge, now_ms);
                    }
                    self.exit_monitor_slides(mon_idx, false, effects);
                } else if self.remote_window_kb_capture
                    || self.remote_window_relative_lock
                    || self.remote_window_target.is_some()
                {
                    self.release_remote_window_control(effects);
                }
            }
        }
    }

    fn check_emergency_escape_key(
        &mut self,
        code: KeyCode,
        state: KeyState,
        now_ms: u64,
    ) -> EmergencyEscapeAction {
        if state != KeyState::Down {
            return EmergencyEscapeAction::None;
        }

        let any_active = self.focus.is_remote()
            || self.remote_window_kb_capture
            || self.remote_window_relative_lock
            || self.has_any_active_slide();
        if !any_active {
            self.last_escape_down_ms = None;
            return EmergencyEscapeAction::None;
        }

        // Hard combo: Ctrl + Alt + Shift + Backspace (always global panic recovery).
        if code == KeyCode::Backspace
            && self
                .physical_held_keys
                .as_slice()
                .iter()
                .any(|k| k.is_control())
            && self
                .physical_held_keys
                .as_slice()
                .iter()
                .any(|k| k.is_alt())
            && self
                .physical_held_keys
                .as_slice()
                .iter()
                .any(|k| k.is_shift())
        {
            self.last_escape_down_ms = None;
            return EmergencyEscapeAction::GlobalAll;
        }

        // Quick double-tap Escape (`Esc × 2`): universal shortcut whenever physical remote focus,
        // remote window capture, or any active slide viewport exists. In multi-monitor setups,
        // `ScopedEscape` prioritizes the focused/hovered slide monitor and falls back to the most
        // recently active slide monitor so `Esc × 2` works even after moving the pointer to A.
        if code == KeyCode::Escape {
            if let Some(prev) = self.last_escape_down_ms
                && now_ms.saturating_sub(prev) <= self.config.escape_double_tap_ms
            {
                self.last_escape_down_ms = None;
                return EmergencyEscapeAction::ScopedEscape;
            }
            self.last_escape_down_ms = Some(now_ms);
        } else {
            self.last_escape_down_ms = None;
        }

        EmergencyEscapeAction::None
    }

    fn effective_crossing_mode(
        &self,
        id: &DeviceId,
        allow_modifier_override: bool,
    ) -> CrossingMode {
        if *id == self.local_device {
            return CrossingMode::Physical;
        }
        if self.workspace_mode == WorkspaceMode::Portable
            || (allow_modifier_override && self.is_slide_override_active())
            || self.is_peer_dormant(id)
            || self.peers.get(id).is_some_and(|p| !p.physical_capable)
        {
            return CrossingMode::SlideScreen;
        }
        self.crossing_modes
            .get(id)
            .copied()
            .unwrap_or(CrossingMode::Physical)
    }

    fn is_peer_connected(&self, id: &DeviceId) -> bool {
        *id == self.local_device || self.peers.get(id).is_some_and(|p| p.connected)
    }

    fn is_peer_slide_eligible(&self, id: &DeviceId) -> bool {
        *id == self.local_device || self.is_peer_connected(id) || self.is_peer_dormant(id)
    }

    fn is_peer_wakeable(&self, id: &DeviceId) -> bool {
        *id != self.local_device
            && !self.layout.is_blocked(id)
            && !self.layout.is_blocked(&self.local_device)
            && self
                .layout
                .get(id)
                .is_some_and(|p| p.info.role.accepts_edge_crossing())
            && self
                .peers
                .get(id)
                .is_some_and(|p| (p.connected || p.reachable) && p.wakeable)
    }

    fn is_bypass_modifier_held(&self) -> bool {
        self.resistance
            .config()
            .bypass_modifier
            .is_some_and(|m| self.physical_held_keys.contains(&m))
    }
}

#[allow(clippy::too_many_arguments)]
fn classify_edge_push_miss(
    monitors: &[unbezel_proto::MonitorRect],
    monitor_index: usize,
    active_monitor: usize,
    active_edge: Edge,
    x_px: f32,
    y_px: f32,
    dx_px: f32,
    dy_px: f32,
    min_x: f32,
    min_y: f32,
    max_x: f32,
    max_y: f32,
) -> EdgeApproachClearReason {
    if monitor_index != active_monitor {
        return EdgeApproachClearReason::EdgePushLeftBand;
    }
    let dist_px = match active_edge {
        Edge::Right => (max_x - x_px).max(0.0),
        Edge::Left => (x_px - min_x).max(0.0),
        Edge::Bottom => (max_y - y_px).max(0.0),
        Edge::Top => (y_px - min_y).max(0.0),
    };
    if dist_px > EDGE_PUSH_BAND_PX {
        return EdgeApproachClearReason::EdgePushLeftBand;
    }
    let mw = (max_x - min_x).max(1.0);
    let mh = (max_y - min_y).max(1.0);
    let frac = if active_edge.is_horizontal_crossing() {
        ((y_px - min_y) / mh).clamp(0.0, 1.0)
    } else {
        ((x_px - min_x) / mw).clamp(0.0, 1.0)
    };
    if matches!(
        classify_monitor_edge(monitors, monitor_index, active_edge, frac),
        MonitorEdgeKind::OsInternal { .. }
    ) {
        return EdgeApproachClearReason::EdgePushOsInternal;
    }
    let (outward_delta, ortho_delta) = match active_edge {
        Edge::Right => (dx_px, dy_px.abs()),
        Edge::Left => (-dx_px, dy_px.abs()),
        Edge::Bottom => (dy_px, dx_px.abs()),
        Edge::Top => (-dy_px, dx_px.abs()),
    };
    if outward_delta < 0.0 {
        EdgeApproachClearReason::EdgePushInwardDelta
    } else if outward_delta == 0.0 && ortho_delta > CLAMPED_ORTHO_HOLD_PX {
        EdgeApproachClearReason::EdgePushOrthoOverflow
    } else {
        EdgeApproachClearReason::EdgePushNone
    }
}

#[allow(clippy::too_many_arguments)]
fn detect_edge_push_on_monitor(
    monitors: &[unbezel_proto::MonitorRect],
    monitor_index: usize,
    x_px: f32,
    y_px: f32,
    dx_px: f32,
    dy_px: f32,
    min_x: f32,
    min_y: f32,
    max_x: f32,
    max_y: f32,
    px_per_mm_x: f32,
    px_per_mm_y: f32,
) -> Option<(Edge, f32)> {
    // Windows WH_MOUSE_LL clamps `pt` to outer display boundaries once the cursor hits an outer
    // edge, causing continued outward pushes to report `dx == 0` (or `dy == 0`) while
    // `WM_MOUSEMOVE` keeps firing with minor natural hand drift along the perpendicular axis.
    // - Within `CLAMPED_ORTHO_PUSH_PX` (<= 3px), count a gentle 1px outward push.
    // - Within `CLAMPED_ORTHO_HOLD_PX` (<= 12px), maintain dwell (`0.0` push_mm) instead of
    //   resetting the dwell timer on slight diagonal hand motion at high DPI.
    let mw = (max_x - min_x).max(1.0);
    let mh = (max_y - min_y).max(1.0);
    let frac_for = |edge: Edge| {
        if edge.is_horizontal_crossing() {
            ((y_px - min_y) / mh).clamp(0.0, 1.0)
        } else {
            ((x_px - min_x) / mw).clamp(0.0, 1.0)
        }
    };
    let is_internal = |edge: Edge| {
        matches!(
            classify_monitor_edge(monitors, monitor_index, edge, frac_for(edge)),
            MonitorEdgeKind::OsInternal { .. }
        )
    };

    // Pass 1: Explicit outward velocity takes priority; P0 OS-Internal priority immediately yields
    // to OS multi-monitor crossing when pushing across an internal monitor seam.
    if x_px >= max_x - EDGE_PUSH_BAND_PX && dx_px > 0.0 {
        return (!is_internal(Edge::Right)).then_some((Edge::Right, dx_px / px_per_mm_x));
    }
    if x_px <= min_x + EDGE_PUSH_BAND_PX && dx_px < 0.0 {
        return (!is_internal(Edge::Left)).then_some((Edge::Left, -dx_px / px_per_mm_x));
    }
    if y_px >= max_y - EDGE_PUSH_BAND_PX && dy_px > 0.0 {
        return (!is_internal(Edge::Bottom)).then_some((Edge::Bottom, dy_px / px_per_mm_y));
    }
    if y_px <= min_y + EDGE_PUSH_BAND_PX && dy_px < 0.0 {
        return (!is_internal(Edge::Top)).then_some((Edge::Top, -dy_px / px_per_mm_y));
    }

    // Pass 2: Clamped zero-delta dwell applies strictly to `OsOuter` boundaries (OS never clamps
    // pointer coordinates against an internal monitor seam).
    if x_px >= max_x - EDGE_PUSH_BAND_PX
        && dx_px == 0.0
        && dy_px.abs() <= CLAMPED_ORTHO_HOLD_PX
        && !is_internal(Edge::Right)
    {
        let push_px = if dy_px.abs() <= CLAMPED_ORTHO_PUSH_PX {
            1.0
        } else {
            0.0
        };
        return Some((Edge::Right, push_px / px_per_mm_x));
    }
    if x_px <= min_x + EDGE_PUSH_BAND_PX
        && dx_px == 0.0
        && dy_px.abs() <= CLAMPED_ORTHO_HOLD_PX
        && !is_internal(Edge::Left)
    {
        let push_px = if dy_px.abs() <= CLAMPED_ORTHO_PUSH_PX {
            1.0
        } else {
            0.0
        };
        return Some((Edge::Left, push_px / px_per_mm_x));
    }
    if y_px >= max_y - EDGE_PUSH_BAND_PX
        && dy_px == 0.0
        && dx_px.abs() <= CLAMPED_ORTHO_HOLD_PX
        && !is_internal(Edge::Bottom)
    {
        let push_px = if dx_px.abs() <= CLAMPED_ORTHO_PUSH_PX {
            1.0
        } else {
            0.0
        };
        return Some((Edge::Bottom, push_px / px_per_mm_y));
    }
    if y_px <= min_y + EDGE_PUSH_BAND_PX
        && dy_px == 0.0
        && dx_px.abs() <= CLAMPED_ORTHO_HOLD_PX
        && !is_internal(Edge::Top)
    {
        let push_px = if dx_px.abs() <= CLAMPED_ORTHO_PUSH_PX {
            1.0
        } else {
            0.0
        };
        return Some((Edge::Top, push_px / px_per_mm_y));
    }

    None
}

#[cfg(test)]
mod clamped_edge_tests {
    use unbezel_proto::{DeviceCapabilities, DeviceRole, DisplaySpec, Platform};

    use super::*;

    #[test]
    fn slow_clamped_edge_push_and_zero_dwell_crossing_work() {
        let win = DeviceInfo::new(
            DeviceId::new("win"),
            "Win",
            Platform::Windows,
            DeviceRole::Control,
            DisplaySpec::from_diagonal_inches(3440, 1440, 34.0, 1.0),
            DeviceCapabilities::desktop_full(),
        );
        let mac = DeviceInfo::new(
            DeviceId::new("mac"),
            "Mac",
            Platform::MacOs,
            DeviceRole::Control,
            DisplaySpec::from_diagonal_inches(1728, 1117, 14.2, 2.0),
            DeviceCapabilities::desktop_full(),
        );
        let mut layout = SpaceLayout::new();
        layout.add_device(PlacedDevice::new(win, 0.0, 0.0)).unwrap();
        layout
            .place_relative(mac, &DeviceId::new("win"), Edge::Right, Alignment::End)
            .unwrap();

        // 1. With 80ms dwell, Windows-style clamped dx==0.0 packets still accumulate dwell and cross.
        let mut cfg = EngineConfig::default();
        cfg.resistance.dwell_ms = 80;
        let mut engine = DeskEngine::new(DeviceId::new("win"), layout.clone(), cfg).unwrap();
        engine.handle(EngineInput::PeerConnected {
            device: DeviceId::new("mac"),
            now_ms: 0,
        });

        engine.handle(EngineInput::LocalPointerMove {
            x_px: 3439.0,
            y_px: 1200.0,
            dx_px: 1.0,
            dy_px: 0.0,
            now_ms: 100,
        });
        assert_eq!(engine.focus().active_device, DeviceId::new("win"));

        // Clamped subsequent packet (dx == 0.0) at t=140ms must NOT reset dwell!
        engine.handle(EngineInput::LocalPointerMove {
            x_px: 3439.0,
            y_px: 1200.0,
            dx_px: 0.0,
            dy_px: 0.0,
            now_ms: 140,
        });
        assert_eq!(engine.focus().active_device, DeviceId::new("win"));

        // Clamped packet at t=185ms crosses cleanly!
        engine.handle(EngineInput::LocalPointerMove {
            x_px: 3439.0,
            y_px: 1200.0,
            dx_px: 0.0,
            dy_px: 0.0,
            now_ms: 185,
        });
        assert_eq!(engine.focus().active_device, DeviceId::new("mac"));

        // 2. With 0ms dwell (seamless mode), a slow 1px touch crosses immediately!
        let mut seamless_cfg = EngineConfig::default();
        seamless_cfg.resistance.dwell_ms = 0;
        let mut seamless = DeskEngine::new(DeviceId::new("win"), layout, seamless_cfg).unwrap();
        seamless.handle(EngineInput::PeerConnected {
            device: DeviceId::new("mac"),
            now_ms: 0,
        });
        seamless.handle(EngineInput::LocalPointerMove {
            x_px: 3439.0,
            y_px: 1200.0,
            dx_px: 1.0,
            dy_px: 0.0,
            now_ms: 100,
        });
        assert_eq!(seamless.focus().active_device, DeviceId::new("mac"));
    }

    #[test]
    fn modifier_transitions_emit_modifier_sync_and_display_hotplug_clamps_cursor() {
        let win = DeviceInfo::new(
            DeviceId::new("win"),
            "Win",
            Platform::Windows,
            DeviceRole::Control,
            DisplaySpec::from_diagonal_inches(3840, 2160, 27.0, 1.5),
            DeviceCapabilities::desktop_full(),
        );
        let mac = DeviceInfo::new(
            DeviceId::new("mac"),
            "Mac",
            Platform::MacOs,
            DeviceRole::Control,
            DisplaySpec::from_diagonal_inches(3024, 1964, 14.2, 2.0),
            DeviceCapabilities::desktop_full(),
        );
        let mut layout = SpaceLayout::new();
        layout.add_device(PlacedDevice::new(win, 0.0, 0.0)).unwrap();
        layout
            .place_relative(mac, &DeviceId::new("win"), Edge::Right, Alignment::End)
            .unwrap();

        let mut engine = DeskEngine::new(DeviceId::new("win"), layout, EngineConfig::default()).unwrap();
        engine.handle(EngineInput::PeerConnected {
            device: DeviceId::new("mac"),
            now_ms: 0,
        });
        engine.handle(EngineInput::FocusDevice {
            target: DeviceId::new("mac"),
            now_ms: 50,
        });

        // Pressing Win ControlLeft translates to Mac MetaLeft and emits ModifierSync with META_LEFT bit.
        let down_eff = engine.handle(EngineInput::LocalKey {
            code: KeyCode::ControlLeft,
            state: KeyState::Down,
            now_ms: 60,
        });
        assert!(down_eff.contains(&EngineEffect::SendControl {
            target: DeviceId::new("mac"),
            message: ControlMessage::ModifierSync {
                mask: unbezel_proto::MODIFIER_META_LEFT,
            },
        }));
        assert_eq!(engine.remote_modifier_mask(), unbezel_proto::MODIFIER_META_LEFT);

        // Releasing emits ModifierSync { mask: 0 }.
        let up_eff = engine.handle(EngineInput::LocalKey {
            code: KeyCode::ControlLeft,
            state: KeyState::Up,
            now_ms: 70,
        });
        assert!(up_eff.contains(&EngineEffect::SendControl {
            target: DeviceId::new("mac"),
            message: ControlMessage::ModifierSync { mask: 0 },
        }));
        assert_eq!(engine.remote_modifier_mask(), 0);

        // Shrinking active Mac display clamps cursor cleanly inside new bounds while keeping focus.
        let smaller = DisplaySpec::from_diagonal_inches(1280, 720, 13.0, 1.0);
        engine
            .update_device_display(&DeviceId::new("mac"), smaller)
            .expect("live display update");
        assert_eq!(engine.focus().active_device, DeviceId::new("mac"));
        let (cx, cy) = engine.cursor_px();
        assert!(cx <= 1279.0 && cy <= 719.0, "cursor ({cx}, {cy}) must clamp to new display");
    }

    #[test]
    fn phone_slide_screen_keeps_cursor_near_drawer_edge_while_desktop_warps_to_opposite() {
        let mac = DeviceInfo::new(
            DeviceId::new("mac"),
            "Mac",
            Platform::MacOs,
            DeviceRole::Control,
            DisplaySpec::from_diagonal_inches(1728, 1117, 16.2, 2.0),
            DeviceCapabilities::desktop_full(),
        );
        let android = DeviceInfo::new(
            DeviceId::new("pixel"),
            "Pixel",
            Platform::Android,
            DeviceRole::Control,
            DisplaySpec::from_diagonal_inches(1080, 2400, 6.4, 3.0),
            DeviceCapabilities::desktop_full(),
        );
        let win = DeviceInfo::new(
            DeviceId::new("win"),
            "Win",
            Platform::Windows,
            DeviceRole::Control,
            DisplaySpec::from_diagonal_inches(2560, 1440, 27.0, 1.5),
            DeviceCapabilities::desktop_full(),
        );
        let mut layout = SpaceLayout::new();
        layout.add_device(PlacedDevice::new(mac, 0.0, 0.0)).unwrap();
        layout
            .place_relative(android, &DeviceId::new("mac"), Edge::Right, Alignment::End)
            .unwrap();
        layout
            .place_relative(win, &DeviceId::new("mac"), Edge::Left, Alignment::Center)
            .unwrap();

        let mut engine = DeskEngine::new(DeviceId::new("mac"), layout, EngineConfig::default()).unwrap();
        engine.handle(EngineInput::PeerConnected {
            device: DeviceId::new("pixel"),
            now_ms: 0,
        });
        engine.handle(EngineInput::PeerConnected {
            device: DeviceId::new("win"),
            now_ms: 0,
        });
        engine.handle(EngineInput::SetPeerCrossingMode {
            device: DeviceId::new("pixel"),
            mode: CrossingMode::SlideScreen,
        });
        engine.handle(EngineInput::SetPeerCrossingMode {
            device: DeviceId::new("win"),
            mode: CrossingMode::SlideScreen,
        });

        // Entering Android Phone Drawer on the Right edge keeps cursor near Right edge (~1707),
        // NOT teleported all the way to the Left edge (~8).
        engine.handle(EngineInput::LocalPointerMove {
            x_px: 1727.0,
            y_px: 800.0,
            dx_px: 0.0,
            dy_px: 0.0,
            now_ms: 10,
        });
        let eff = engine.handle(EngineInput::FocusDevice {
            target: DeviceId::new("pixel"),
            now_ms: 20,
        });
        assert!(eff.contains(&EngineEffect::SlideFocusEntered {
            target: DeviceId::new("pixel"),
            edge: Edge::Right,
            travel_edge: Edge::Right,
            entry_display_index: 0,
            has_chained_parent: false,
            monitor_index: 0,
            return_edge_occupied: false,
            needs_connect: false,
        }));
        let (px, py) = engine.cursor_px();
        assert!(px > 1650.0 && px < 1727.0, "phone drawer entry cursor must stay near right edge: {px}");
        assert!((py - 800.0).abs() <= 1.0);

        // Entering Desktop full-screen SlideScreen on the Left edge warps to Right (edge.opposite()).
        engine.handle(EngineInput::EmergencyEscape { now_ms: 30 });
        engine.handle(EngineInput::LocalPointerMove {
            x_px: 0.0,
            y_px: 500.0,
            dx_px: 0.0,
            dy_px: 0.0,
            now_ms: 40,
        });
        let eff_win = engine.handle(EngineInput::FocusDevice {
            target: DeviceId::new("win"),
            now_ms: 50,
        });
        assert!(eff_win.contains(&EngineEffect::SlideFocusEntered {
            target: DeviceId::new("win"),
            edge: Edge::Left,
            travel_edge: Edge::Left,
            entry_display_index: 0,
            has_chained_parent: false,
            monitor_index: 0,
            return_edge_occupied: false,
            needs_connect: false,
        }));
        let (wx, _) = engine.cursor_px();
        assert!(wx > 1700.0, "desktop full-screen slide entry must still enter from opposite edge: {wx}");
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn ultrawide_full_edge_slide_and_stationary_dwell_tick_trigger_reliably() {
        // 49" 32:9 ultrawide (5120x1440, 1194x336mm) + compact Android phone docked at bottom-right.
        let win = DeviceInfo::new(
            DeviceId::new("qianding"),
            "Win",
            Platform::Windows,
            DeviceRole::Control,
            DisplaySpec {
                pixel_width: 5120,
                pixel_height: 1440,
                physical_width_mm: 1194.0,
                physical_height_mm: 336.0,
                scale_factor: 1.0,
            },
            DeviceCapabilities::desktop_full(),
        );
        let phone = DeviceInfo::new(
            DeviceId::new("android-1"),
            "Phone",
            Platform::Android,
            DeviceRole::Control,
            DisplaySpec {
                pixel_width: 1200,
                pixel_height: 2670,
                physical_width_mm: 70.0,
                physical_height_mm: 155.0,
                scale_factor: 3.0,
            },
            DeviceCapabilities::desktop_full(),
        );
        let mut layout = SpaceLayout::new();
        layout.add_device(PlacedDevice::new(win, 0.0, 0.0)).unwrap();
        layout
            .place_relative(phone, &DeviceId::new("qianding"), Edge::Right, Alignment::End)
            .unwrap();

        let mut engine =
            DeskEngine::new(DeviceId::new("qianding"), layout, EngineConfig::default()).unwrap();
        engine.handle(EngineInput::PeerConnected {
            device: DeviceId::new("android-1"),
            now_ms: 950,
        });
        engine.handle(EngineInput::SetPeerCrossingMode {
            device: DeviceId::new("android-1"),
            mode: CrossingMode::SlideScreen,
        });

        // 1. Push near the TOP of the right edge (y=120px, well outside the bottom-aligned phone's
        //    155mm physical span) and STOP moving the mouse.
        let eff_hit = engine.handle(EngineInput::LocalPointerMove {
            x_px: 5119.0,
            y_px: 120.0,
            dx_px: 8.0,
            dy_px: 0.0,
            now_ms: 1000,
        });
        assert!(
            eff_hit.iter().any(|e| matches!(
                e,
                EngineEffect::EdgeApproach { target, edge: Edge::Right, progress, .. }
                    if target == &DeviceId::new("android-1") && *progress > 0.0
            )),
            "full-edge slide fallback must start approach even far outside phone physical span: {eff_hit:?}"
        );
        // Moderate perpendicular drift (dy=8px) while clamped at x=5119 must NOT reset dwell.
        let eff_drift = engine.handle(EngineInput::LocalPointerMove {
            x_px: 5119.0,
            y_px: 128.0,
            dx_px: 0.0,
            dy_px: 8.0,
            now_ms: 1020,
        });
        assert!(
            !eff_drift.iter().any(|e| matches!(
                e,
                EngineEffect::EdgeApproach { progress, .. } if *progress == 0.0
            )),
            "minor clamped vertical drift must not abort dwell: {eff_drift:?}"
        );

        // 2. Stationary mouse: Engine schedules a pre-warm wakeup, then completes dwell at 200ms
        //    purely via EngineInput::Tick with ZERO further pointer events.
        let prewarm_at = engine
            .next_edge_dwell_wakeup_ms()
            .expect("expected prewarm wakeup while holding");
        assert!(prewarm_at > 1000 && prewarm_at < 1200, "prewarm_at={prewarm_at}");
        let eff_prewarm = engine.handle(EngineInput::Tick { now_ms: prewarm_at });
        assert!(
            eff_prewarm.iter().any(|e| matches!(
                e,
                EngineEffect::EdgeApproach { progress, .. } if *progress >= 0.25
            )),
            "prewarm tick must push EdgeApproach >= 0.25: {eff_prewarm:?}"
        );

        let cross_at = engine
            .next_edge_dwell_wakeup_ms()
            .expect("expected dwell completion wakeup");
        assert!(cross_at >= 1200, "cross_at={cross_at}");
        let eff_cross = engine.handle(EngineInput::Tick { now_ms: cross_at });
        assert!(
            eff_cross.contains(&EngineEffect::SlideFocusEntered {
                target: DeviceId::new("android-1"),
                edge: Edge::Right,
                travel_edge: Edge::Right,
                entry_display_index: 0,
                has_chained_parent: false,
                monitor_index: 0,
                return_edge_occupied: false,
                needs_connect: false,
            }),
            "stationary edge dwell must enter SlideScreen on tick: {eff_cross:?}"
        );
        assert_eq!(engine.next_edge_dwell_wakeup_ms(), None);

        // 3. Local mouse button Down cancels any pending stationary dwell (e.g. clicking edge UI).
        //    Wait past the 550ms reverse cooldown (now_ms >= 1800) before pushing Right again.
        engine.handle(EngineInput::EmergencyEscape { now_ms: 1250 });
        engine.handle(EngineInput::LocalPointerMove {
            x_px: 5119.0,
            y_px: 200.0,
            dx_px: 6.0,
            dy_px: 0.0,
            now_ms: 1900,
        });
        assert!(engine.next_edge_dwell_wakeup_ms().is_some());
        let eff_click = engine.handle(EngineInput::LocalMouseButton {
            button: MouseButton::Left,
            state: ButtonState::Down,
        });
        assert_eq!(engine.next_edge_dwell_wakeup_ms(), None);
        assert!(eff_click.iter().any(|e| matches!(
            e,
            EngineEffect::EdgeApproach { progress, .. } if *progress == 0.0
        )));
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn remote_window_mouse_button_orders_lane0_warp_strictly_before_down() {
        let win = DeviceInfo::new(
            DeviceId::new("win"),
            "Win",
            Platform::Windows,
            DeviceRole::Control,
            DisplaySpec::from_diagonal_inches(2560, 1440, 27.0, 1.0),
            DeviceCapabilities::desktop_full(),
        );
        let phone = DeviceInfo::new(
            DeviceId::new("android-1"),
            "Phone",
            Platform::Android,
            DeviceRole::Control,
            DisplaySpec::from_diagonal_inches(1080, 2400, 6.7, 3.0),
            DeviceCapabilities::desktop_full(),
        );
        let mut layout = SpaceLayout::new();
        layout.add_device(PlacedDevice::new(win, 0.0, 0.0)).unwrap();
        layout
            .place_relative(phone, &DeviceId::new("win"), Edge::Right, Alignment::End)
            .unwrap();

        let mut engine = DeskEngine::new(DeviceId::new("win"), layout, EngineConfig::default()).unwrap();
        engine.handle(EngineInput::PeerConnected {
            device: DeviceId::new("android-1"),
            now_ms: 0,
        });

        // Initial hover enters remote window target at A=(100, 200).
        let _ = engine.handle(EngineInput::RemoteWindowPointerMove {
            target: DeviceId::new("android-1"),
            x_px: 100.0,
            y_px: 200.0,
        });

        // Clicking at B=(540, 1200) must emit Lane-0 ControlMessage::FocusEnter(540, 1200)
        // STRICTLY BEFORE ControlMessage::MouseButton(Left, Down) so cross-lane UDP reordering
        // cannot land ACTION_DOWN at old position A.
        let eff_down = engine.handle(EngineInput::RemoteWindowMouseButton {
            target: DeviceId::new("android-1"),
            x_px: 540.0,
            y_px: 1200.0,
            button: MouseButton::Left,
            state: ButtonState::Down,
        });
        let focus_pos = eff_down.iter().position(|e| {
            matches!(
                e,
                EngineEffect::SendControl {
                    message: ControlMessage::FocusEnter {
                        entry_x_px,
                        entry_y_px,
                        ..
                    },
                    ..
                } if (*entry_x_px - 540.0).abs() < 0.1 && (*entry_y_px - 1200.0).abs() < 0.1
            )
        });
        let down_pos = eff_down.iter().position(|e| {
            matches!(
                e,
                EngineEffect::SendControl {
                    message: ControlMessage::MouseButton {
                        button: MouseButton::Left,
                        state: ButtonState::Down,
                    },
                    ..
                }
            )
        });
        assert!(
            matches!((focus_pos, down_pos), (Some(f), Some(d)) if f < d),
            "FocusEnter(540, 1200) must precede MouseButton(Down) on Lane 0: {eff_down:?}"
        );

        // Stationary release at the exact same coords skips redundant FocusEnter.
        let eff_up_same = engine.handle(EngineInput::RemoteWindowMouseButton {
            target: DeviceId::new("android-1"),
            x_px: 540.0,
            y_px: 1200.0,
            button: MouseButton::Left,
            state: ButtonState::Up,
        });
        assert!(
            !eff_up_same.iter().any(|e| matches!(
                e,
                EngineEffect::SendControl {
                    message: ControlMessage::FocusEnter { .. },
                    ..
                }
            )),
            "stationary release should not emit redundant FocusEnter: {eff_up_same:?}"
        );

        // Drag release at a moved endpoint emits Lane-0 FocusEnter strictly before MouseButton(Up).
        let _ = engine.handle(EngineInput::RemoteWindowMouseButton {
            target: DeviceId::new("android-1"),
            x_px: 540.0,
            y_px: 1200.0,
            button: MouseButton::Left,
            state: ButtonState::Down,
        });
        let eff_up_drag = engine.handle(EngineInput::RemoteWindowMouseButton {
            target: DeviceId::new("android-1"),
            x_px: 540.0,
            y_px: 600.0,
            button: MouseButton::Left,
            state: ButtonState::Up,
        });
        let up_focus = eff_up_drag.iter().position(|e| {
            matches!(
                e,
                EngineEffect::SendControl {
                    message: ControlMessage::FocusEnter { entry_y_px, .. },
                    ..
                } if (*entry_y_px - 600.0).abs() < 0.1
            )
        });
        let up_btn = eff_up_drag.iter().position(|e| {
            matches!(
                e,
                EngineEffect::SendControl {
                    message: ControlMessage::MouseButton {
                        button: MouseButton::Left,
                        state: ButtonState::Up,
                    },
                    ..
                }
            )
        });
        assert!(
            matches!((up_focus, up_btn), (Some(f), Some(u)) if f < u),
            "moved release must order FocusEnter before MouseButton(Up): {eff_up_drag:?}"
        );
    }

    #[test]
    fn active_timeout_override_protects_relayed_slide_and_remote_window_sessions() {
        let local = DeviceInfo::new(
            DeviceId::new("mac"),
            "Mac",
            Platform::MacOs,
            DeviceRole::Control,
            DisplaySpec::from_diagonal_inches(1728, 1117, 16.2, 2.0),
            DeviceCapabilities::desktop_full(),
        );
        let remote = DeviceInfo::new(
            DeviceId::new("win"),
            "Win",
            Platform::Windows,
            DeviceRole::Control,
            DisplaySpec::from_diagonal_inches(2560, 1440, 27.0, 1.0),
            DeviceCapabilities::desktop_full(),
        );
        let mut layout = SpaceLayout::new();
        layout
            .add_device(PlacedDevice::new(local.clone(), 0.0, 0.0))
            .expect("local placed");
        layout
            .place_relative(remote.clone(), &local.id, Edge::Left, Alignment::Center)
            .expect("peer placed");
        let mut engine = DeskEngine::new(
            local.id.clone(),
            layout,
            EngineConfig {
                heartbeat_timeout_ms: 3_000,
                ..EngineConfig::default()
            },
        )
        .expect("engine init");
        let _ = engine.handle(EngineInput::PeerConnected {
            device: remote.id.clone(),
            now_ms: 1_000,
        });
        engine.set_idle_timeout(&remote.id, Some(35_000));
        engine.set_active_timeout(&remote.id, Some(8_000));
        let _ = engine.handle(EngineInput::SetPeerCrossingMode {
            device: remote.id.clone(),
            mode: CrossingMode::SlideScreen,
        });

        // Enter active slide at t = 1_000 ms; simulate 4_500 ms WAN relay stream startup without heartbeat.
        engine.enter_slide_screen(remote.id.clone(), Edge::Left, 0, 1_000, &mut Vec::new());
        let eff_4500 = engine.handle(EngineInput::Tick { now_ms: 5_500 });
        assert!(
            !eff_4500
                .iter()
                .any(|e| matches!(e, EngineEffect::SlideFocusExited { .. })),
            "relayed active_timeout_ms=8000 must not evict active slide at 4.5s: {eff_4500:?}"
        );
        assert!(engine.active_slide().is_some());

        // Past the 8_000 ms relayed active timeout (t = 9_500 ms), watchdog still fires cleanly.
        let eff_9500 = engine.handle(EngineInput::Tick { now_ms: 9_500 });
        assert!(
            eff_9500
                .iter()
                .any(|e| matches!(e, EngineEffect::SlideFocusExited { .. })),
            "relayed active_timeout_ms=8000 must still trigger SlideFocusExited after 8.5s silence: {eff_9500:?}"
        );
        assert!(engine.active_slide().is_none());
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn three_device_slide_return_warps_to_entry_edge_and_stays_on_center_host() {
        let make_dev = |id: &str, platform: Platform| {
            DeviceInfo::new(
                DeviceId::new(id),
                id,
                platform,
                DeviceRole::Control,
                DisplaySpec::from_diagonal_inches(1920, 1080, 24.0, 1.0),
                DeviceCapabilities::desktop_full(),
            )
        };
        let macbook = make_dev("macbook", Platform::MacOs);
        let windows = make_dev("windows", Platform::Windows);
        let macmini = make_dev("macmini", Platform::MacOs);

        let mut layout = SpaceLayout::new();
        layout
            .add_device(PlacedDevice::new(macbook.clone(), 0.0, 0.0))
            .expect("macbook placed");
        layout
            .place_relative(windows.clone(), &macbook.id, Edge::Left, Alignment::Center)
            .expect("windows placed left");
        layout
            .place_relative(macmini.clone(), &macbook.id, Edge::Right, Alignment::Center)
            .expect("macmini placed right");

        // Zero dwell on physical crossing to stress the worst-case accidental overshoot into macmini.
        let mut engine = DeskEngine::new(
            macbook.id.clone(),
            layout,
            EngineConfig {
                resistance: EdgeResistanceConfig {
                    dwell_ms: 0,
                    reentry_cooldown_ms: 180,
                    ..EdgeResistanceConfig::default()
                },
                ..EngineConfig::default()
            },
        )
        .expect("engine init");

        for peer in [&windows.id, &macmini.id] {
            let _ = engine.handle(EngineInput::PeerConnected {
                device: peer.clone(),
                now_ms: 1_000,
            });
        }
        let _ = engine.handle(EngineInput::SetPeerCrossingMode {
            device: windows.id.clone(),
            mode: CrossingMode::SlideScreen,
        });

        // 1. Slide left from MacBook into Windows -> cursor warps to right edge of MacBook.
        let mut enter_effects = Vec::new();
        engine.enter_slide_screen(windows.id.clone(), Edge::Left, 0, 1_100, &mut enter_effects);
        assert!(engine.cursor_px().0 > 1900.0);
        assert_eq!(engine.active_slide(), Some((&windows.id, Edge::Left)));

        // 2. Move inside Windows then push to the right return edge (x = 1919, y = 540).
        let _ = engine.handle(EngineInput::LocalPointerMove {
            x_px: 1919.0,
            y_px: 540.0,
            dx_px: 12.0,
            dy_px: 0.0,
            now_ms: 2_000,
        });

        // 3. Return-edge dwell triggers FocusDevice(macbook): must warp back near MacBook's LEFT
        //    edge (x ~= 32) AND start reentry cooldown so continued rightward motion stays on MacBook!
        let exit_effects = engine.handle(EngineInput::FocusDevice {
            target: macbook.id.clone(),
            now_ms: 2_120,
        });
        let warp_px = exit_effects.iter().find_map(|e| match e {
            EngineEffect::SlideFocusExited {
                target,
                edge,
                warp_px,
                ..
            } if target == &windows.id && *edge == Edge::Left => *warp_px,
            _ => None,
        });
        let (wx, wy) = warp_px.expect("return-edge desktop slide exit must emit warp_px");
        assert!(
            (16.0..=64.0).contains(&wx),
            "exiting left desktop slide via right return edge must warp near local left edge: {wx}"
        );
        assert!((wy - 540.0).abs() < 1.0);
        assert_eq!(engine.cursor_px(), (wx, wy));
        assert!(engine.active_slide().is_none());
        assert_eq!(engine.focus().active_device, macbook.id);

        // 4. Even if a queued stale pre-warp pointer move at x = 1919 arrives 10 ms later pushing
        //    right, reentry cooldown must keep focus on MacBook instead of jumping to Mac mini!
        let stale_eff = engine.handle(EngineInput::LocalPointerMove {
            x_px: 1919.0,
            y_px: 540.0,
            dx_px: 15.0,
            dy_px: 0.0,
            now_ms: 2_130,
        });
        assert_eq!(
            engine.focus().active_device,
            macbook.id,
            "stale pre-warp rightward move must never jump into right-side Mac mini: {stale_eff:?}"
        );

        // 5. Normal rightward movement from the warped left edge stays cleanly on MacBook.
        let _ = engine.handle(EngineInput::LocalPointerMove {
            x_px: wx + 40.0,
            y_px: wy,
            dx_px: 40.0,
            dy_px: 0.0,
            now_ms: 2_400,
        });
        assert_eq!(engine.focus().active_device, macbook.id);

        // 6. Exiting via HUD/Esc while cursor is in the middle of the screen must NOT yank cursor.
        engine.enter_slide_screen(windows.id.clone(), Edge::Left, 0, 3_000, &mut Vec::new());
        let _ = engine.handle(EngineInput::LocalPointerMove {
            x_px: 960.0,
            y_px: 540.0,
            dx_px: -20.0,
            dy_px: 0.0,
            now_ms: 3_200,
        });
        let mid_exit = engine.handle(EngineInput::FocusDevice {
            target: macbook.id.clone(),
            now_ms: 3_300,
        });
        assert!(
            mid_exit.iter().any(|e| matches!(
                e,
                EngineEffect::SlideFocusExited {
                    warp_px: None,
                    ..
                }
            )),
            "exiting slide away from return edge must not warp cursor: {mid_exit:?}"
        );
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn chained_same_side_slide_peers_and_dual_monitor_entry_step_forward_and_back() {
        let make_dev = |id: &str, platform: Platform, display: DisplaySpec| {
            DeviceInfo::new(
                DeviceId::new(id),
                id,
                platform,
                DeviceRole::Control,
                display,
                DeviceCapabilities::desktop_full(),
            )
        };
        let macbook = make_dev(
            "macbook",
            Platform::MacOs,
            DisplaySpec::from_diagonal_inches(1920, 1080, 16.0, 2.0),
        );
        // Both Win1 and Win2 are dual-monitor Windows machines chained to the left of MacBook:
        // [Win2 (M0-L, M1-R)] <-> [Win1 (M0-L, M1-R)] <-> [MacBook]
        let dual_display = DisplaySpec {
            pixel_width: 5120,
            pixel_height: 1440,
            physical_width_mm: 1200.0,
            physical_height_mm: 336.0,
            scale_factor: 1.0,
        };
        let dual_monitors = vec![
            unbezel_proto::MonitorRect {
                x: 0,
                y: 0,
                width: 2560,
                height: 1440,
            },
            unbezel_proto::MonitorRect {
                x: 2560,
                y: 0,
                width: 2560,
                height: 1440,
            },
        ];
        let win1 = make_dev("win1", Platform::Windows, dual_display);
        let win2 = make_dev("win2", Platform::Windows, dual_display);

        let mut layout = SpaceLayout::new();
        layout
            .add_device(PlacedDevice::new(macbook.clone(), 0.0, 0.0))
            .unwrap();
        layout
            .place_relative(win1.clone(), &macbook.id, Edge::Left, Alignment::Center)
            .unwrap();
        layout
            .place_relative(win2.clone(), &win1.id, Edge::Left, Alignment::Center)
            .unwrap();
        layout
            .update_desktop(&win1.id, dual_display, dual_monitors.clone())
            .unwrap();
        layout
            .update_desktop(&win2.id, dual_display, dual_monitors)
            .unwrap();

        let mut engine = DeskEngine::new(
            macbook.id.clone(),
            layout,
            EngineConfig {
                heartbeat_timeout_ms: 10_000,
                ..EngineConfig::default()
            },
        )
        .unwrap();
        for peer in [&win1.id, &win2.id] {
            let _ = engine.handle(EngineInput::PeerConnected {
                device: peer.clone(),
                now_ms: 1_000,
            });
            let _ = engine.handle(EngineInput::SetPeerCrossingMode {
                device: peer.clone(),
                mode: CrossingMode::SlideScreen,
            });
        }

        // Corner guard: pushing the top-left corner (y=12px < 48px) must NOT start SlideScreen approach.
        let corner_eff = engine.handle(EngineInput::LocalPointerMove {
            x_px: 0.0,
            y_px: 12.0,
            dx_px: -10.0,
            dy_px: 0.0,
            now_ms: 1_000,
        });
        assert!(
            corner_eff.is_empty(),
            "top-left corner must be guarded against accidental SlideScreen trigger: {corner_eff:?}"
        );

        // 1. Slide Left from MacBook into Win1 -> enters Win1's RIGHTMOST monitor (display_index = 1).
        let _ = engine.handle(EngineInput::LocalPointerMove {
            x_px: 0.0,
            y_px: 540.0,
            dx_px: -6.0,
            dy_px: 0.0,
            now_ms: 1_100,
        });
        let enter_win1 = engine.handle(EngineInput::Tick { now_ms: 1_310 });
        assert!(
            enter_win1.contains(&EngineEffect::SlideFocusEntered {
                target: win1.id.clone(),
                edge: Edge::Left,
                travel_edge: Edge::Left,
                entry_display_index: 1,
                has_chained_parent: false,
                monitor_index: 0,
                return_edge_occupied: false,
                needs_connect: false,
            }),
            "sliding Left into dual-monitor Win1 must enter rightmost monitor (1): {enter_win1:?}"
        );
        assert_eq!(engine.slide_stack_depth(), 1);

        // 2. After crossing internally inside Win1 to its leftmost monitor (display_index = 0),
        //    pushing Win1's outer Left edge chains directly into Win2's rightmost monitor (1)!
        let chain_win2 = engine.handle(EngineInput::SlideCrossOuterEdge {
            monitor_index: 0,
            edge: Edge::Left,
            display_index: 0,
            cursor_frac: 0.5,
            now_ms: 2_000,
        });
        assert!(chain_win2.iter().any(|e| matches!(
            e,
            EngineEffect::SlideFocusExited { target, edge: Edge::Left, monitor_index: 0, warp_px: None }
                if *target == win1.id
        )));
        assert!(chain_win2.contains(&EngineEffect::SlideFocusEntered {
            target: win2.id.clone(),
            edge: Edge::Left,
            travel_edge: Edge::Left,
            entry_display_index: 1,
            has_chained_parent: true,
            monitor_index: 0,
            return_edge_occupied: false,
            needs_connect: false,
        }));
        assert_eq!(engine.slide_stack_depth(), 2);
        assert!(engine.cursor_px().0 > 1900.0, "chained Left entry warps cursor to right edge");

        // 3. Pushing Win2's outer Right return edge steps back to Win1 (NOT skipping to MacBook!),
        //    entering Win1's LEFTMOST monitor (0) with travel_edge = Edge::Right and cursor at Left edge!
        let step_back_win1 = engine.handle(EngineInput::SlideCrossOuterEdge {
            monitor_index: 0,
            edge: Edge::Right,
            display_index: 1,
            cursor_frac: 0.5,
            now_ms: 3_000,
        });
        assert!(step_back_win1.iter().any(|e| matches!(
            e,
            EngineEffect::SlideFocusExited { target, edge: Edge::Left, monitor_index: 0, warp_px: None }
                if *target == win2.id
        )));
        assert!(step_back_win1.contains(&EngineEffect::SlideFocusEntered {
            target: win1.id.clone(),
            edge: Edge::Left,
            travel_edge: Edge::Right,
            entry_display_index: 0,
            has_chained_parent: false,
            monitor_index: 0,
            return_edge_occupied: false,
            needs_connect: false,
        }));
        assert_eq!(engine.slide_stack_depth(), 1);
        assert!(engine.cursor_px().0 <= 16.0, "stepping back Right enters Win1 from Left edge");

        // 4. Pushing Win1's outer Right return edge now returns cleanly to MacBook with warp_px!
        let _ = engine.handle(EngineInput::LocalPointerMove {
            x_px: 1919.0,
            y_px: 540.0,
            dx_px: 10.0,
            dy_px: 0.0,
            now_ms: 4_000,
        });
        let back_local = engine.handle(EngineInput::SlideCrossOuterEdge {
            monitor_index: 0,
            edge: Edge::Right,
            display_index: 1,
            cursor_frac: 0.5,
            now_ms: 4_100,
        });
        assert!(back_local.iter().any(|e| matches!(
            e,
            EngineEffect::SlideFocusExited { target, edge: Edge::Left, monitor_index: 0, warp_px: Some((wx, _)) }
                if *target == win1.id && (16.0..=64.0).contains(wx)
        )));
        assert_eq!(engine.slide_stack_depth(), 0);
        assert!(engine.active_slide().is_none());
    }

    fn make_desktop_dev(id: &str, platform: Platform) -> DeviceInfo {
        DeviceInfo::new(
            DeviceId::new(id),
            id,
            platform,
            DeviceRole::Control,
            DisplaySpec::from_diagonal_inches(1920, 1080, 24.0, 1.0),
            DeviceCapabilities::desktop_full(),
        )
    }

    #[test]
    fn workspace_mode_portable_resolves_all_peers_to_slide_without_mutating_saved_config() {
        let local = make_desktop_dev("laptop", Platform::MacOs);
        let desk_pc = make_desktop_dev("desk-pc", Platform::Windows);
        let detached = make_desktop_dev("studio", Platform::MacOs);

        let mut layout = SpaceLayout::new();
        layout.add_device(PlacedDevice::new(local.clone(), 0.0, 0.0)).unwrap();
        layout
            .place_relative(desk_pc.clone(), &local.id, Edge::Right, Alignment::Center)
            .unwrap();
        layout
            .add_device(PlacedDevice::new(detached.clone(), 2000.0, 2000.0))
            .unwrap();

        let mut cfg = EngineConfig {
            heartbeat_timeout_ms: 10_000,
            ..EngineConfig::default()
        };
        cfg.resistance.dwell_ms = 0;
        let mut engine = DeskEngine::new(local.id.clone(), layout, cfg).unwrap();
        assert_eq!(engine.workspace_mode(), WorkspaceMode::Desk);
        for peer in [&desk_pc.id, &detached.id] {
            let _ = engine.handle(EngineInput::PeerConnected {
                device: peer.clone(),
                now_ms: 0,
            });
        }

        // Desk mode: saved Physical peer crosses physically.
        assert_eq!(engine.peer_crossing_mode(&desk_pc.id), CrossingMode::Physical);
        let _ = engine.handle(EngineInput::LocalPointerMove {
            x_px: 1919.0,
            y_px: 540.0,
            dx_px: 10.0,
            dy_px: 0.0,
            now_ms: 100,
        });
        assert_eq!(engine.focus().active_device, desk_pc.id);
        let _ = engine.handle(EngineInput::FocusDevice {
            target: local.id.clone(),
            now_ms: 150,
        });

        // Switch to Portable mode: all remote peers resolve to SlideScreen while saved config stays Physical.
        let _ = engine.set_workspace_mode(WorkspaceMode::Portable);
        assert_eq!(engine.workspace_mode(), WorkspaceMode::Portable);
        assert_eq!(engine.peer_crossing_mode(&desk_pc.id), CrossingMode::SlideScreen);
        assert_eq!(
            engine.configured_peer_crossing_mode(&desk_pc.id),
            CrossingMode::Physical
        );

        let approach = engine.handle(EngineInput::LocalPointerMove {
            x_px: 1919.0,
            y_px: 540.0,
            dx_px: 8.0,
            dy_px: 0.0,
            now_ms: 900,
        });
        assert!(approach.iter().any(|e| matches!(
            e,
            EngineEffect::EdgeApproach { target, edge: Edge::Right, progress, .. }
                if *target == desk_pc.id && *progress > 0.0
        )));
        let entered = engine.handle(EngineInput::Tick { now_ms: 1_110 });
        assert!(entered.contains(&EngineEffect::SlideFocusEntered {
            target: desk_pc.id.clone(),
            edge: Edge::Right,
            travel_edge: Edge::Right,
            entry_display_index: 0,
            has_chained_parent: false,
            monitor_index: 0,
            return_edge_occupied: false,
            needs_connect: false,
        }));
        assert_eq!(engine.focus().active_device, local.id);

        // Even detached peers resolve to SlideScreen on explicit focus in Portable mode.
        let _ = engine.handle(EngineInput::EmergencyEscape { now_ms: 1_200 });
        let detached_eff = engine.handle(EngineInput::FocusDevice {
            target: detached.id.clone(),
            now_ms: 1_300,
        });
        assert!(detached_eff.iter().any(|e| matches!(
            e,
            EngineEffect::SlideFocusEntered { target, needs_connect: false, .. }
                if *target == detached.id
        )));

        // Switching back to Desk restores Physical mode without mutating saved per-peer config.
        let _ = engine.handle(EngineInput::EmergencyEscape { now_ms: 1_400 });
        let _ = engine.set_workspace_mode(WorkspaceMode::Desk);
        assert_eq!(engine.peer_crossing_mode(&desk_pc.id), CrossingMode::Physical);
        let _ = engine.handle(EngineInput::LocalPointerMove {
            x_px: 1919.0,
            y_px: 540.0,
            dx_px: 10.0,
            dy_px: 0.0,
            now_ms: 2_100,
        });
        assert_eq!(engine.focus().active_device, desk_pc.id);
    }

    #[test]
    fn modifier_override_temporarily_slides_without_mutating_mode_or_sticking_keys() {
        let win = make_desktop_dev("win", Platform::Windows);
        let mac = make_desktop_dev("mac", Platform::MacOs);
        let mut layout = SpaceLayout::new();
        layout.add_device(PlacedDevice::new(win.clone(), 0.0, 0.0)).unwrap();
        layout
            .place_relative(mac.clone(), &win.id, Edge::Right, Alignment::Center)
            .unwrap();

        let mut cfg = EngineConfig {
            heartbeat_timeout_ms: 10_000,
            ..EngineConfig::default()
        };
        cfg.resistance.dwell_ms = 0;
        cfg.resistance.slide_override_modifier = Some(KeyCode::AltRight);
        let mut engine = DeskEngine::new(win.id.clone(), layout, cfg).unwrap();
        let _ = engine.handle(EngineInput::PeerConnected {
            device: mac.id.clone(),
            now_ms: 0,
        });

        // 1. Holding AltRight while pushing a Physical peer starts SlideScreen approach;
        //    releasing AltRight mid-dwell cancels the pending slide so Tick never fires it.
        let _ = engine.handle(EngineInput::LocalKey {
            code: KeyCode::AltRight,
            state: KeyState::Down,
            now_ms: 100,
        });
        assert!(engine.is_slide_override_active());
        let app = engine.handle(EngineInput::LocalPointerMove {
            x_px: 1919.0,
            y_px: 540.0,
            dx_px: 8.0,
            dy_px: 0.0,
            now_ms: 110,
        });
        assert!(app.iter().any(|e| matches!(
            e,
            EngineEffect::EdgeApproach { target, progress, .. }
                if *target == mac.id && *progress > 0.0
        )));
        let rel = engine.handle(EngineInput::LocalKey {
            code: KeyCode::AltRight,
            state: KeyState::Up,
            now_ms: 150,
        });
        assert!(rel.iter().any(|e| matches!(
            e,
            EngineEffect::EdgeApproach { target, progress, .. }
                if *target == mac.id && *progress == 0.0
        )));
        let stale_tick = engine.handle(EngineInput::Tick { now_ms: 400 });
        assert!(engine.active_slide().is_none(), "stale tick must not slide: {stale_tick:?}");

        // 2. Holding AltRight through dwell triggers SlideScreen WITHOUT mutating saved mode.
        let _ = engine.handle(EngineInput::LocalKey {
            code: KeyCode::AltRight,
            state: KeyState::Down,
            now_ms: 500,
        });
        let _ = engine.handle(EngineInput::LocalPointerMove {
            x_px: 1919.0,
            y_px: 540.0,
            dx_px: 8.0,
            dy_px: 0.0,
            now_ms: 510,
        });
        let entered = engine.handle(EngineInput::Tick { now_ms: 720 });
        assert!(entered.iter().any(|e| matches!(
            e,
            EngineEffect::SlideFocusEntered { target, edge: Edge::Right, needs_connect: false, .. }
                if *target == mac.id
        )));
        assert_eq!(engine.configured_peer_crossing_mode(&mac.id), CrossingMode::Physical);
        assert_eq!(engine.peer_crossing_mode(&mac.id), CrossingMode::Physical);

        // Attach remote-window keyboard capture while AltRight is still held, then release AltRight:
        // zero stuck keys on remote!
        let _ = engine.handle(EngineInput::SetRemoteWindowControl {
            target: Some(mac.id.clone()),
            keyboard_capture: true,
            now_ms: 725,
        });
        let up_eff = engine.handle(EngineInput::LocalKey {
            code: KeyCode::AltRight,
            state: KeyState::Up,
            now_ms: 730,
        });
        assert!(engine.remote_window_held_keys().is_empty());
        assert!(up_eff.contains(&EngineEffect::SendControl {
            target: mac.id.clone(),
            message: ControlMessage::ModifierSync { mask: 0 },
        }));

        // 3. Exit slide; next edge push without modifier crosses normally in Physical mode.
        let _ = engine.handle(EngineInput::EmergencyEscape { now_ms: 740 });
        let _ = engine.handle(EngineInput::LocalPointerMove {
            x_px: 1919.0,
            y_px: 540.0,
            dx_px: 10.0,
            dy_px: 0.0,
            now_ms: 1_500,
        });
        assert_eq!(engine.focus().active_device, mac.id);
        assert!(engine.active_slide().is_none());
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn seamless_physical_slide_promotion_and_demotion_preserve_lease_and_release_keys() {
        let local = make_desktop_dev("win", Platform::Windows);
        let dual_display = DisplaySpec {
            pixel_width: 3840,
            pixel_height: 1080,
            physical_width_mm: 1000.0,
            physical_height_mm: 300.0,
            scale_factor: 1.0,
        };
        let dual_monitors = vec![
            unbezel_proto::MonitorRect { x: 0, y: 0, width: 1920, height: 1080 },
            unbezel_proto::MonitorRect { x: 1920, y: 0, width: 1920, height: 1080 },
        ];
        let mac = DeviceInfo::new(
            DeviceId::new("mac"),
            "Mac Dual",
            Platform::MacOs,
            DeviceRole::Control,
            dual_display,
            DeviceCapabilities::desktop_full(),
        );
        let mut layout = SpaceLayout::new();
        layout.add_device(PlacedDevice::new(local.clone(), 0.0, 0.0)).unwrap();
        layout
            .place_relative(mac.clone(), &local.id, Edge::Right, Alignment::Center)
            .unwrap();
        layout
            .update_desktop(&mac.id, dual_display, dual_monitors)
            .unwrap();

        let mut engine = DeskEngine::new(local.id.clone(), layout, EngineConfig::default()).unwrap();
        let _ = engine.handle(EngineInput::PeerConnected {
            device: mac.id.clone(),
            now_ms: 0,
        });

        // 1. Enter Physical control on mac, move cursor onto monitor 1 (x > 1920), hold keys & mouse button.
        let _ = engine.handle(EngineInput::FocusDevice {
            target: mac.id.clone(),
            now_ms: 50,
        });
        let _ = engine.handle(EngineInput::RemotePointerDelta {
            dx_px: 1500.0,
            dy_px: 0.0,
            now_ms: 60,
        });
        assert!(engine.cursor_px().0 >= 1920.0);
        let _ = engine.handle(EngineInput::LocalKey {
            code: KeyCode::ShiftLeft,
            state: KeyState::Down,
            now_ms: 65,
        });
        let _ = engine.handle(EngineInput::LocalMouseButton {
            button: MouseButton::Left,
            state: ButtonState::Down,
        });

        // 2. Promote Physical -> SlideScreen ("拉入画面"):
        //    releases held keys/buttons, unlocks local cursor, keeps lease (no FocusLeave!),
        //    preserves Monitor 1 as entry_display_index.
        let promo = engine.promote_physical_to_slide(None, 70);
        assert!(promo.contains(&EngineEffect::SendControl {
            target: mac.id.clone(),
            message: ControlMessage::Key {
                code: KeyCode::ShiftLeft,
                state: KeyState::Up,
            },
        }));
        assert!(promo.contains(&EngineEffect::SendControl {
            target: mac.id.clone(),
            message: ControlMessage::MouseButton {
                button: MouseButton::Left,
                state: ButtonState::Up,
            },
        }));
        assert!(
            !promo.iter().any(|e| matches!(
                e,
                EngineEffect::SendControl { message: ControlMessage::FocusLeave { .. }, .. }
            )),
            "in-place promotion must not drop remote control lease via FocusLeave: {promo:?}"
        );
        assert!(promo.iter().any(|e| matches!(e, EngineEffect::ReleaseLocalInput { .. })));
        assert!(promo.contains(&EngineEffect::SlideFocusEntered {
            target: mac.id.clone(),
            edge: Edge::Right,
            travel_edge: Edge::Right,
            entry_display_index: 1,
            has_chained_parent: false,
            monitor_index: 0,
            return_edge_occupied: false,
            needs_connect: false,
        }));
        assert!(promo.contains(&EngineEffect::ViewModeHandoff {
            target: mac.id.clone(),
            from: CrossingMode::Physical,
            to: CrossingMode::SlideScreen,
        }));
        assert_eq!(engine.focus().active_device, local.id);
        assert_eq!(engine.remote_window_target(), Some(&mac.id));
        assert!(engine.remote_held_keys().is_empty());
        assert!(engine.remote_held_buttons().is_empty());
        assert!(engine.can_demote_slide_to_physical(&mac.id));

        // 3. Hold keys/button while in SlideScreen viewport, then demote back to Physical ("放回原屏").
        let _ = engine.handle(EngineInput::SetRemoteWindowControl {
            target: Some(mac.id.clone()),
            keyboard_capture: true,
            now_ms: 80,
        });
        let _ = engine.handle(EngineInput::LocalKey {
            code: KeyCode::ControlLeft,
            state: KeyState::Down,
            now_ms: 85,
        });
        let _ = engine.handle(EngineInput::RemoteWindowMouseButton {
            target: mac.id.clone(),
            x_px: 2500.0,
            y_px: 400.0,
            button: MouseButton::Right,
            state: ButtonState::Down,
        });
        let demote = engine.demote_slide_to_physical(90);
        assert!(demote.contains(&EngineEffect::SendControl {
            target: mac.id.clone(),
            message: ControlMessage::Key {
                code: KeyCode::MetaLeft,
                state: KeyState::Up,
            },
        }));
        assert!(demote.contains(&EngineEffect::SendControl {
            target: mac.id.clone(),
            message: ControlMessage::MouseButton {
                button: MouseButton::Right,
                state: ButtonState::Up,
            },
        }));
        assert!(demote.contains(&EngineEffect::SetKeyboardPassthrough { enabled: false }));
        assert!(demote.contains(&EngineEffect::CaptureLocalInput { lock_cursor: true }));
        assert!(
            !demote.iter().any(|e| matches!(
                e,
                EngineEffect::SendControl { message: ControlMessage::FocusLeave { .. }, .. }
            )),
            "in-place demotion must keep remote focus lease without FocusLeave: {demote:?}"
        );
        assert!(demote.contains(&EngineEffect::SlideFocusExited {
            target: mac.id.clone(),
            edge: Edge::Right,
            monitor_index: 0,
            warp_px: None,
        }));
        assert!(demote.contains(&EngineEffect::ViewModeHandoff {
            target: mac.id.clone(),
            from: CrossingMode::SlideScreen,
            to: CrossingMode::Physical,
        }));
        assert_eq!(engine.focus().active_device, mac.id);
        assert!(engine.active_slide().is_none());
        assert!(engine.remote_window_target().is_none());
        assert!(engine.remote_window_held_keys().is_empty());
        assert!(engine.remote_window_held_buttons().is_empty());
        assert!((engine.cursor_px().0 - 2500.0).abs() < 1.0);

        // 4. Failed demotion in Portable mode still guarantees zero stuck keys!
        let _ = engine.promote_physical_to_slide(None, 100);
        let _ = engine.handle(EngineInput::SetRemoteWindowControl {
            target: Some(mac.id.clone()),
            keyboard_capture: true,
            now_ms: 105,
        });
        let _ = engine.handle(EngineInput::LocalKey {
            code: KeyCode::KeyA,
            state: KeyState::Down,
            now_ms: 110,
        });
        let _ = engine.set_workspace_mode(WorkspaceMode::Portable);
        assert!(!engine.can_demote_slide_to_physical(&mac.id));
        let fail_demote = engine.demote_slide_to_physical(115);
        assert!(fail_demote.contains(&EngineEffect::SendControl {
            target: mac.id.clone(),
            message: ControlMessage::Key {
                code: KeyCode::KeyA,
                state: KeyState::Up,
            },
        }));
        assert!(engine.remote_window_held_keys().is_empty());
    }

    #[test]
    fn shared_edge_2d_devices_emit_segment_bounds_and_switch_cleanly() {
        let local = make_desktop_dev("laptop", Platform::MacOs);
        let peer_b = make_desktop_dev("home-pc", Platform::Windows);
        let peer_c = make_desktop_dev("mac-mini", Platform::MacOs);
        let lh = local.display.physical_height_mm;
        let bw = peer_b.display.physical_width_mm;
        let bh = peer_b.display.physical_height_mm;
        let cw = peer_c.display.physical_width_mm;

        let mut layout = SpaceLayout::new();
        layout.add_device(PlacedDevice::new(local.clone(), 0.0, 0.0)).unwrap();
        // Stack peer_b (top half [0, lh/2]) and peer_c (bottom half [lh/2, lh]) along local's Left edge.
        layout
            .add_device(PlacedDevice::new(peer_b.clone(), -bw, lh * 0.5 - bh))
            .unwrap();
        layout
            .add_device(PlacedDevice::new(peer_c.clone(), -cw, lh * 0.5))
            .unwrap();

        let mut engine = DeskEngine::new(
            local.id.clone(),
            layout,
            EngineConfig {
                heartbeat_timeout_ms: 10_000,
                ..EngineConfig::default()
            },
        )
        .unwrap();
        for peer in [&peer_b.id, &peer_c.id] {
            let _ = engine.handle(EngineInput::PeerConnected {
                device: peer.clone(),
                now_ms: 0,
            });
            let _ = engine.handle(EngineInput::SetPeerCrossingMode {
                device: peer.clone(),
                mode: CrossingMode::SlideScreen,
            });
        }

        // Push upper-left segment (y=25% = 270px) -> approaches peer_b with [0.0, 0.5].
        let app_b = engine.handle(EngineInput::LocalPointerMove {
            x_px: 0.0,
            y_px: 270.0,
            dx_px: -8.0,
            dy_px: 0.0,
            now_ms: 100,
        });
        assert!(app_b.iter().any(|e| matches!(
            e,
            EngineEffect::EdgeApproach { target, edge: Edge::Left, progress, start_ratio, end_ratio, monitor_index: 0 }
                if *target == peer_b.id
                    && *progress > 0.0
                    && (*start_ratio - 0.0).abs() < 0.01
                    && (*end_ratio - 0.5).abs() < 0.01
        )));

        // Slide down into lower-left segment (y=75% = 810px) at t=260ms:
        // must clear peer_b, reset dwell (NOT instantly cross using peer_b's elapsed time!),
        // and approach peer_c with [0.5, 1.0].
        let switch_c = engine.handle(EngineInput::LocalPointerMove {
            x_px: 0.0,
            y_px: 810.0,
            dx_px: -4.0,
            dy_px: 0.0,
            now_ms: 260,
        });
        assert!(switch_c.iter().any(|e| matches!(
            e,
            EngineEffect::EdgeApproach { target, edge: Edge::Left, progress, start_ratio, end_ratio, monitor_index: 0 }
                if *target == peer_b.id
                    && *progress == 0.0
                    && (*start_ratio - 0.0).abs() < 0.01
                    && (*end_ratio - 0.5).abs() < 0.01
        )));
        assert!(switch_c.iter().any(|e| matches!(
            e,
            EngineEffect::EdgeApproach { target, edge: Edge::Left, progress, start_ratio, end_ratio, monitor_index: 0 }
                if *target == peer_c.id
                    && *progress > 0.0
                    && *progress < 1.0
                    && (*start_ratio - 0.5).abs() < 0.01
                    && (*end_ratio - 1.0).abs() < 0.01
        )));
        assert!(engine.active_slide().is_none());

        // Complete dwell on peer_c via Tick -> enters peer_c!
        let cross_at = engine.next_edge_dwell_wakeup_ms().unwrap();
        let _ = engine.handle(EngineInput::Tick { now_ms: cross_at });
        let finish_at = engine.next_edge_dwell_wakeup_ms().unwrap();
        let entered_c = engine.handle(EngineInput::Tick { now_ms: finish_at });
        assert!(entered_c.contains(&EngineEffect::SlideFocusEntered {
            target: peer_c.id.clone(),
            edge: Edge::Left,
            travel_edge: Edge::Left,
            entry_display_index: 0,
            has_chained_parent: false,
            monitor_index: 0,
            return_edge_occupied: false,
            needs_connect: false,
        }));
    }

    #[test]
    fn dormant_wan_peer_approaches_slides_with_needs_connect_and_connects_cleanly() {
        let local = make_desktop_dev("laptop", Platform::MacOs);
        let wan_pc = make_desktop_dev("home-wan", Platform::Windows);
        let lw = local.display.physical_width_mm;

        let mut layout = SpaceLayout::new();
        layout.add_device(PlacedDevice::new(local.clone(), 0.0, 0.0)).unwrap();
        let mut engine = DeskEngine::new(local.id.clone(), layout, EngineConfig::default()).unwrap();

        engine
            .upsert_reachable_peer(PlacedDevice::new(wan_pc.clone(), lw, 0.0))
            .unwrap();
        assert_eq!(engine.peer_availability(&wan_pc.id), PeerAvailability::Dormant);
        assert!(engine.is_peer_dormant(&wan_pc.id));

        // Edge push on Right emits EdgeApproach [0.0, 1.0], then SlideFocusEntered with needs_connect = true!
        let app = engine.handle(EngineInput::LocalPointerMove {
            x_px: 1919.0,
            y_px: 270.0,
            dx_px: 8.0,
            dy_px: 0.0,
            now_ms: 100,
        });
        assert!(app.iter().any(|e| matches!(
            e,
            EngineEffect::EdgeApproach { target, edge: Edge::Right, start_ratio, end_ratio, progress, monitor_index: 0 }
                if *target == wan_pc.id
                    && *progress > 0.0
                    && (*start_ratio - 0.0).abs() < f32::EPSILON
                    && (*end_ratio - 1.0).abs() < f32::EPSILON
        )));
        let entered = engine.handle(EngineInput::Tick { now_ms: 310 });
        assert!(entered.contains(&EngineEffect::SlideFocusEntered {
            target: wan_pc.id.clone(),
            edge: Edge::Right,
            travel_edge: Edge::Right,
            entry_display_index: 0,
            has_chained_parent: false,
            monitor_index: 0,
            return_edge_occupied: false,
            needs_connect: true,
        }));
        assert_eq!(engine.active_slide(), Some((&wan_pc.id, Edge::Right)));

        // Heartbeat watchdog must NOT prematurely close a dormant slide while connecting.
        let wait_tick = engine.handle(EngineInput::Tick { now_ms: 1_500 });
        assert!(wait_tick.is_empty());
        assert_eq!(engine.active_slide(), Some((&wan_pc.id, Edge::Right)));

        // Once WAN QUIC session establishes, PeerConnected promotes it to Online seamlessly.
        let _ = engine.handle(EngineInput::PeerConnected {
            device: wan_pc.id.clone(),
            now_ms: 1_600,
        });
        assert_eq!(engine.peer_availability(&wan_pc.id), PeerAvailability::Online);
        assert!(!engine.is_peer_dormant(&wan_pc.id));
        assert_eq!(engine.active_slide(), Some((&wan_pc.id, Edge::Right)));

        // Dropping reachability while dormant cancels any connecting slide cleanly.
        let _ = engine.handle(EngineInput::PeerDisconnected {
            device: wan_pc.id.clone(),
            now_ms: 1_700,
        });
        assert!(engine.active_slide().is_none());
        let focus_dormant = engine.handle(EngineInput::FocusDevice {
            target: wan_pc.id.clone(),
            now_ms: 1_800,
        });
        assert!(focus_dormant.iter().any(|e| matches!(
            e,
            EngineEffect::SlideFocusEntered { target, needs_connect: true, .. }
                if *target == wan_pc.id
        )));
        let lost_reach = engine.set_peer_reachable(&wan_pc.id, false);
        assert!(lost_reach.iter().any(|e| matches!(
            e,
            EngineEffect::SlideFocusExited { target, .. } if *target == wan_pc.id
        )));
        assert_eq!(engine.peer_availability(&wan_pc.id), PeerAvailability::Offline);
    }

    #[test]
    fn chain_offline_bridge_collapse_crosses_and_returns_in_desk_engine() {
        let local = make_desktop_dev("local", Platform::Windows);
        let a = make_desktop_dev("a", Platform::MacOs);
        let b = make_desktop_dev("b", Platform::Windows);

        let mut layout = SpaceLayout::new();
        layout.add_device(PlacedDevice::new(local.clone(), 0.0, 0.0)).unwrap();
        layout.place_relative(a.clone(), &local.id, Edge::Right, Alignment::Center).unwrap();
        layout.place_relative(b.clone(), &a.id, Edge::Right, Alignment::Center).unwrap();

        let mut cfg = EngineConfig {
            heartbeat_timeout_ms: 10_000,
            ..EngineConfig::default()
        };
        cfg.resistance.dwell_ms = 0;
        let mut engine = DeskEngine::new(local.id.clone(), layout, cfg).unwrap();
        for peer in [&a.id, &b.id] {
            let _ = engine.handle(EngineInput::PeerConnected {
                device: peer.clone(),
                now_ms: 0,
            });
        }

        // Disconnect intermediate peer `a` -> local bridges directly to `b` and back!
        let _ = engine.handle(EngineInput::PeerDisconnected {
            device: a.id.clone(),
            now_ms: 50,
        });
        let _ = engine.handle(EngineInput::LocalPointerMove {
            x_px: 1919.0,
            y_px: 540.0,
            dx_px: 10.0,
            dy_px: 0.0,
            now_ms: 100,
        });
        assert_eq!(engine.focus().active_device, b.id);

        // Return across offline `a` from `b` back to `local` after reverse cooldown.
        let _ = engine.handle(EngineInput::HeartbeatReceived {
            device: b.id.clone(),
            now_ms: 600,
        });
        let _ = engine.handle(EngineInput::RemotePointerDelta {
            dx_px: -200.0,
            dy_px: 0.0,
            now_ms: 700,
        });
        assert_eq!(engine.focus().active_device, local.id);

        // Remove intermediate peer `a` completely -> absent-node bridge collapse still works!
        let _ = engine.remove_peer_device(&a.id, 750);
        let _ = engine.handle(EngineInput::HeartbeatReceived {
            device: b.id.clone(),
            now_ms: 1_300,
        });
        let _ = engine.handle(EngineInput::LocalPointerMove {
            x_px: 1919.0,
            y_px: 540.0,
            dx_px: 10.0,
            dy_px: 0.0,
            now_ms: 1_400,
        });
        assert_eq!(engine.focus().active_device, b.id);
    }

    #[test]
    fn remote_wake_blocks_passive_physical_wander_but_wakes_on_explicit_or_slide() {
        let local = make_desktop_dev("local", Platform::Windows);
        let mac = make_desktop_dev("mac", Platform::MacOs);

        let mut layout = SpaceLayout::new();
        layout.add_device(PlacedDevice::new(local.clone(), 0.0, 0.0)).unwrap();
        layout.place_relative(mac.clone(), &local.id, Edge::Right, Alignment::Center).unwrap();

        let mut cfg = EngineConfig {
            heartbeat_timeout_ms: 10_000,
            ..EngineConfig::default()
        };
        cfg.resistance.dwell_ms = 0;
        let mut engine = DeskEngine::new(local.id.clone(), layout, cfg).unwrap();
        let _ = engine.handle(EngineInput::PeerConnected {
            device: mac.id.clone(),
            now_ms: 0,
        });
        engine.set_screen_asleep(&mac.id, true);
        assert_eq!(
            engine.peer_availability(&mac.id),
            PeerAvailability::AsleepWakeable
        );

        // 1. Passive cursor push into asleep Physical screen does NOT wake and does NOT cross!
        let passive = engine.handle(EngineInput::LocalPointerMove {
            x_px: 1919.0,
            y_px: 540.0,
            dx_px: 50.0,
            dy_px: 0.0,
            now_ms: 100,
        });
        assert!(passive.is_empty(), "passive cursor must never wake asleep physical screen: {passive:?}");
        assert_eq!(engine.focus().active_device, local.id);

        // 2. Explicit FocusDevice on asleep-but-wakeable Physical peer emits RequestDisplayWake + WakeDisplay.
        let explicit_wake = engine.handle(EngineInput::FocusDevice {
            target: mac.id.clone(),
            now_ms: 150,
        });
        assert!(explicit_wake.iter().any(|e| matches!(
            e,
            EngineEffect::RequestDisplayWake { target, slide_in: false, needs_connect: false, .. }
                if *target == mac.id
        )));
        assert!(explicit_wake.iter().any(|e| matches!(
            e,
            EngineEffect::SendControl { target, message: ControlMessage::WakeDisplay(_) }
                if *target == mac.id
        )));
        assert_eq!(engine.focus().active_device, local.id);

        // WakeDisplayResult { awake: true } marks display awake so subsequent focus succeeds.
        let _ = engine.handle(EngineInput::WakeDisplayResult {
            device: mac.id.clone(),
            result: WakeDisplayResult {
                request_id: 1,
                awake: true,
                screen_locked: true,
                error: None,
            },
            now_ms: 200,
        });
        assert_eq!(engine.peer_availability(&mac.id), PeerAvailability::Online);

        // 3. Deliberate SlideScreen push into an asleep-but-wakeable peer emits wake + SlideFocusEntered.
        engine.set_screen_asleep(&mac.id, true);
        let _ = engine.handle(EngineInput::SetPeerCrossingMode {
            device: mac.id.clone(),
            mode: CrossingMode::SlideScreen,
        });
        let _ = engine.handle(EngineInput::LocalPointerMove {
            x_px: 1919.0,
            y_px: 540.0,
            dx_px: 8.0,
            dy_px: 0.0,
            now_ms: 220,
        });
        let slide_wake = engine.handle(EngineInput::Tick { now_ms: 430 });
        assert!(slide_wake.iter().any(|e| matches!(
            e,
            EngineEffect::RequestDisplayWake { target, slide_in: true, needs_connect: false, .. }
                if *target == mac.id
        )));
        assert!(slide_wake.iter().any(|e| matches!(
            e,
            EngineEffect::SlideFocusEntered { target, edge: Edge::Right, needs_connect: false, .. }
                if *target == mac.id
        )));

        // 4. Truly offline asleep peer is hard-blocked (no RequestDisplayWake emitted!).
        let _ = engine.handle(EngineInput::PeerDisconnected {
            device: mac.id.clone(),
            now_ms: 500,
        });
        assert_eq!(engine.peer_availability(&mac.id), PeerAvailability::Offline);
        let blocked = engine.handle(EngineInput::FocusDevice {
            target: mac.id.clone(),
            now_ms: 550,
        });
        assert!(!blocked.iter().any(|e| matches!(e, EngineEffect::RequestDisplayWake { .. })));
        assert!(blocked.iter().any(|e| matches!(e, EngineEffect::DiagnosticWarning(_))));
    }

    #[test]
    fn explicit_focus_honors_slide_override_and_detached_inferred_edge_in_desk_mode() {
        let local = make_desktop_dev("local-mac", Platform::MacOs);
        let lan_peer = make_desktop_dev("lan-win", Platform::Windows);
        let detached_peer = make_desktop_dev("detached-win", Platform::Windows);

        let mut layout = SpaceLayout::new();
        layout.upsert_device(PlacedDevice::new(local.clone(), 0.0, 0.0)).unwrap();
        layout
            .place_or_move_relative(lan_peer.clone(), &local.id, Edge::Right, Alignment::Center)
            .unwrap();
        // Place detached peer far away (gap > SEAM_EPSILON_MM) to verify inferred edge fallback
        // works in Desk mode whenever effective crossing mode resolves to SlideScreen.
        layout
            .upsert_device(PlacedDevice::new(detached_peer.clone(), -900.0, 0.0))
            .unwrap();

        let mut engine = DeskEngine::new(local.id.clone(), layout, EngineConfig::default()).unwrap();
        for id in [&lan_peer.id, &detached_peer.id] {
            let _ = engine.handle(EngineInput::PeerConnected {
                device: id.clone(),
                now_ms: 10,
            });
            engine.set_peer_physical_capable(id, true);
        }
        assert_eq!(engine.workspace_mode(), WorkspaceMode::Desk);

        // 1. Desk-mode Physical LAN peer + explicit slide_override_active -> slides in instead of Physical!
        let _ = engine.handle(EngineInput::SetSlideOverrideActive { active: true });
        let fx = engine.handle(EngineInput::FocusDevice {
            target: lan_peer.id.clone(),
            now_ms: 20,
        });
        assert!(
            fx.iter().any(|e| matches!(
                e,
                EngineEffect::SlideFocusEntered { target, edge: Edge::Right, .. }
                    if *target == lan_peer.id
            )),
            "expected SlideFocusEntered with slide_override_active in Desk mode: {fx:?}"
        );
        assert_eq!(engine.focus().active_device, local.id);
        assert_eq!(engine.active_slide(), Some((&lan_peer.id, Edge::Right)));

        // 2. Detached Desk-mode peer + slide_override_active -> infers Edge::Left from geometry!
        let fx_detached = engine.handle(EngineInput::FocusDevice {
            target: detached_peer.id.clone(),
            now_ms: 40,
        });
        assert!(
            fx_detached.iter().any(|e| matches!(
                e,
                EngineEffect::SlideFocusEntered { target, edge: Edge::Left, .. }
                    if *target == detached_peer.id
            )),
            "expected inferred-edge SlideFocusEntered for detached peer in Desk mode: {fx_detached:?}"
        );

        // 3. Asleep Desk-mode Physical peer + slide_override_active -> wakes with slide_in = true!
        let _ = engine.handle(EngineInput::EmergencyEscape { now_ms: 50 });
        engine.set_screen_asleep(&lan_peer.id, true);
        let fx_asleep = engine.handle(EngineInput::FocusDevice {
            target: lan_peer.id.clone(),
            now_ms: 60,
        });
        assert!(
            fx_asleep.iter().any(|e| matches!(
                e,
                EngineEffect::RequestDisplayWake { target, slide_in: true, .. }
                    if *target == lan_peer.id
            )),
            "expected RequestDisplayWake(slide_in=true) with slide_override_active: {fx_asleep:?}"
        );
        assert!(
            fx_asleep.iter().any(|e| matches!(
                e,
                EngineEffect::SlideFocusEntered { target, edge: Edge::Right, .. }
                    if *target == lan_peer.id
            )),
            "expected SlideFocusEntered for asleep peer with slide_override_active: {fx_asleep:?}"
        );

        // 4. Clearing slide_override_active restores normal Physical FocusDevice behavior.
        let _ = engine.handle(EngineInput::EmergencyEscape { now_ms: 70 });
        let _ = engine.handle(EngineInput::SetSlideOverrideActive { active: false });
        engine.set_screen_asleep(&lan_peer.id, false);
        let fx_phys = engine.handle(EngineInput::FocusDevice {
            target: lan_peer.id.clone(),
            now_ms: 80,
        });
        assert!(
            !fx_phys
                .iter()
                .any(|e| matches!(e, EngineEffect::SlideFocusEntered { .. }))
        );
        assert_eq!(engine.focus().active_device, lan_peer.id);
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn demote_slide_to_physical_works_from_standalone_viewer_and_after_sync_slide_viewport() {
        let local = make_desktop_dev("local-mac", Platform::MacOs);
        let win = make_desktop_dev("lan-win", Platform::Windows);

        let mut layout = SpaceLayout::new();
        layout.upsert_device(PlacedDevice::new(local.clone(), 0.0, 0.0)).unwrap();
        layout
            .place_or_move_relative(win.clone(), &local.id, Edge::Right, Alignment::Center)
            .unwrap();

        let mut engine = DeskEngine::new(local.id.clone(), layout, EngineConfig::default()).unwrap();
        let _ = engine.handle(EngineInput::PeerConnected {
            device: win.id.clone(),
            now_ms: 10,
        });
        engine.set_peer_physical_capable(&win.id, true);

        // Case A: Standalone Viewer active (`remote_window_target == Some(win)`, empty `slide_stack`)
        // with held keyboard key + mouse button -> DemoteSlideToPhysical releases inputs WITHOUT
        // sending FocusLeave and transitions cleanly to Physical focus!
        let _ = engine.handle(EngineInput::SetRemoteWindowControl {
            target: Some(win.id.clone()),
            keyboard_capture: true,
            now_ms: 20,
        });
        let _ = engine.handle(EngineInput::LocalKey {
            code: KeyCode::ShiftLeft,
            state: KeyState::Down,
            now_ms: 25,
        });
        let _ = engine.handle(EngineInput::RemoteWindowMouseButton {
            target: win.id.clone(),
            x_px: 400.0,
            y_px: 300.0,
            button: MouseButton::Left,
            state: ButtonState::Down,
        });
        assert!(engine.active_slide().is_none());
        assert_eq!(engine.remote_window_target(), Some(&win.id));

        let fx_a = engine.demote_slide_to_physical(30);
        assert_eq!(engine.focus().active_device, win.id);
        assert!(engine.remote_window_target().is_none());
        assert!(engine.remote_window_held_keys().is_empty());
        assert!(engine.remote_window_held_buttons().is_empty());
        assert!(
            !fx_a.iter().any(|e| matches!(
                e,
                EngineEffect::SendControl { message: ControlMessage::FocusLeave { .. }, .. }
            )),
            "demotion must preserve remote control lease without sending FocusLeave: {fx_a:?}"
        );
        assert!(fx_a.iter().any(|e| matches!(
            e,
            EngineEffect::SendControl { target, message: ControlMessage::Key { code: KeyCode::ShiftLeft, state: KeyState::Up } }
                if *target == win.id
        )));
        assert!(fx_a.iter().any(|e| matches!(
            e,
            EngineEffect::SendControl { target, message: ControlMessage::MouseButton { button: MouseButton::Left, state: ButtonState::Up } }
                if *target == win.id
        )));
        assert!(fx_a.iter().any(|e| matches!(
            e,
            EngineEffect::ViewModeHandoff { target, from: CrossingMode::SlideScreen, to: CrossingMode::Physical }
                if *target == win.id
        )));

        // Case B: Standalone Viewer -> `切为滑入` (`SyncSlideViewportTarget`) -> `放回原屏` (`DemoteSlideToPhysical`).
        let _ = engine.handle(EngineInput::FocusDevice {
            target: local.id.clone(),
            now_ms: 40,
        });
        let _ = engine.handle(EngineInput::SetRemoteWindowControl {
            target: Some(win.id.clone()),
            keyboard_capture: true,
            now_ms: 50,
        });
        let fx_sync = engine.sync_slide_viewport_target(win.id.clone(), 0, Some(Edge::Right), 60);
        assert_eq!(engine.active_slide(), Some((&win.id, Edge::Right)));
        assert_eq!(
            engine.remote_window_target(),
            Some(&win.id),
            "SyncSlideViewportTarget must preserve active remote_window_target lease"
        );
        assert!(
            !fx_sync.iter().any(|e| matches!(
                e,
                EngineEffect::SendControl { message: ControlMessage::FocusLeave { .. }, .. }
            ))
        );
        let fx_b = engine.demote_slide_to_physical(70);
        assert_eq!(engine.focus().active_device, win.id);
        assert!(engine.active_slide().is_none());
        assert!(fx_b.iter().any(|e| matches!(
            e,
            EngineEffect::SlideFocusExited { target, edge: Edge::Right, .. }
                if *target == win.id
        )));
        assert!(
            !fx_b.iter().any(|e| matches!(
                e,
                EngineEffect::SendControl { message: ControlMessage::FocusLeave { .. }, .. }
            ))
        );

        // Case C: Standalone Viewer before clicking canvas (`slide_stack` empty AND
        // `remote_window_target` is None) -> `DemoteTargetToPhysical` still succeeds cleanly!
        let _ = engine.handle(EngineInput::FocusDevice {
            target: local.id.clone(),
            now_ms: 80,
        });
        assert!(engine.active_slide().is_none());
        assert!(engine.remote_window_target().is_none());
        let fx_c = engine.demote_target_to_physical(win.id.clone(), 90);
        assert_eq!(engine.focus().active_device, win.id);
        assert!(fx_c.iter().any(|e| matches!(
            e,
            EngineEffect::ViewModeHandoff { target, from: CrossingMode::SlideScreen, to: CrossingMode::Physical }
                if *target == win.id
        )));
    }

    fn build_dual_monitor_windows_engine() -> (DeskEngine, DeviceId, DeviceId, DeviceId, DeviceId) {
        // Dual-monitor Windows host: Monitor 0 (A: 0..1920) | Monitor 1 (B: 1920..3840)
        // Left of A: Linux D (SlideScreen)
        // Right of B: MacBook C (SlideScreen) -> chained right of C: Studio E (SlideScreen)
        let dual_display = DisplaySpec {
            pixel_width: 3840,
            pixel_height: 1080,
            physical_width_mm: 1060.0,
            physical_height_mm: 300.0,
            scale_factor: 1.0,
        };
        let dual_monitors = vec![
            unbezel_proto::MonitorRect { x: 0, y: 0, width: 1920, height: 1080 },
            unbezel_proto::MonitorRect { x: 1920, y: 0, width: 1920, height: 1080 },
        ];
        let local = DeviceInfo::new(
            DeviceId::new("win-dual"),
            "Win Dual",
            Platform::Windows,
            DeviceRole::Control,
            dual_display,
            DeviceCapabilities::desktop_full(),
        );
        let mac_c = make_desktop_dev("mac-c", Platform::MacOs);
        let linux_d = make_desktop_dev("linux-d", Platform::Windows);
        let studio_e = make_desktop_dev("studio-e", Platform::MacOs);

        let mut layout = SpaceLayout::new();
        layout.add_device(PlacedDevice::new(local.clone(), 0.0, 0.0)).unwrap();
        layout
            .update_desktop(&local.id, dual_display, dual_monitors)
            .unwrap();
        layout
            .place_relative(mac_c.clone(), &local.id, Edge::Right, Alignment::Center)
            .unwrap();
        layout
            .place_relative(linux_d.clone(), &local.id, Edge::Left, Alignment::Center)
            .unwrap();
        layout
            .place_relative(studio_e.clone(), &mac_c.id, Edge::Right, Alignment::Center)
            .unwrap();

        let mut engine = DeskEngine::new(
            local.id.clone(),
            layout,
            EngineConfig {
                heartbeat_timeout_ms: 10_000,
                ..EngineConfig::default()
            },
        )
        .unwrap();
        for peer in [&mac_c.id, &linux_d.id, &studio_e.id] {
            let _ = engine.handle(EngineInput::PeerConnected {
                device: peer.clone(),
                now_ms: 0,
            });
            let _ = engine.handle(EngineInput::SetPeerCrossingMode {
                device: peer.clone(),
                mode: CrossingMode::SlideScreen,
            });
        }
        (engine, local.id, mac_c.id, linux_d.id, studio_e.id)
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn dual_monitor_concurrent_slots_os_internal_priority_and_return_strip() {
        let (mut engine, _local_id, mac_c, linux_d, studio_e) = build_dual_monitor_windows_engine();
        // Disconnect studio_e first so C has no chained right neighbor.
        let _ = engine.handle(EngineInput::PeerDisconnected {
            device: studio_e.clone(),
            now_ms: 10,
        });

        // 1. P0 OS-Internal Priority: pushing A's Right seam (x=1919) or B's Left seam (x=1920)
        //    must NEVER emit EdgeApproach or trigger a crossing!
        assert_eq!(
            engine.local_monitor_edge_kind(0, Edge::Right, 0.5),
            MonitorEdgeKind::OsInternal { neighbor_monitor: 1 }
        );
        assert_eq!(
            engine.local_monitor_edge_kind(1, Edge::Left, 0.5),
            MonitorEdgeKind::OsInternal { neighbor_monitor: 0 }
        );
        assert!(engine.is_return_edge_occupied(1, Edge::Left));
        assert!(engine.is_return_edge_occupied(0, Edge::Right));
        assert!(!engine.is_return_edge_occupied(1, Edge::Right));
        assert!(!engine.is_return_edge_occupied(0, Edge::Left));

        let seam_a = engine.handle(EngineInput::LocalPointerMove {
            x_px: 1919.0,
            y_px: 540.0,
            dx_px: 10.0,
            dy_px: 0.0,
            now_ms: 100,
        });
        assert!(seam_a.is_empty(), "OS-internal seam A.Right must yield to OS: {seam_a:?}");
        let seam_b = engine.handle(EngineInput::LocalPointerMove {
            x_px: 1920.0,
            y_px: 540.0,
            dx_px: -10.0,
            dy_px: 0.0,
            now_ms: 120,
        });
        assert!(seam_b.is_empty(), "OS-internal seam B.Left must yield to OS: {seam_b:?}");

        // 2. Slide MacBook C onto Monitor 1 (B) via B's Right outer edge.
        let app_c = engine.handle(EngineInput::LocalPointerMove {
            x_px: 3839.0,
            y_px: 540.0,
            dx_px: 8.0,
            dy_px: 0.0,
            now_ms: 200,
        });
        assert!(app_c.iter().any(|e| matches!(
            e,
            EngineEffect::EdgeApproach { target, edge: Edge::Right, monitor_index: 1, progress, .. }
                if *target == mac_c && *progress > 0.0
        )));
        let enter_c = engine.handle(EngineInput::Tick { now_ms: 420 });
        assert!(enter_c.contains(&EngineEffect::SlideFocusEntered {
            target: mac_c.clone(),
            edge: Edge::Right,
            travel_edge: Edge::Right,
            entry_display_index: 0,
            has_chained_parent: false,
            monitor_index: 1,
            return_edge_occupied: true,
            needs_connect: false,
        }));
        assert_eq!(engine.active_slide_on(1), Some((&mac_c, Edge::Right)));
        assert_eq!(engine.active_slide_on(0), None);
        // Safe entry cursor inset: B.Left is OsInternal, so entry inset widens to 56 px (1920 + 56 = 1976).
        let (cx, cy) = engine.cursor_px();
        assert!(
            (cx - 1976.0).abs() <= 1.0 && (cy - 540.0).abs() <= 1.0,
            "entry near OsInternal seam must widen inset to 56px: ({cx}, {cy})"
        );

        // 3. Crossing from Monitor 1 (B, showing C) leftward across the A|B seam into Monitor 0 (A)
        //    emits `SlideReturnStripOffered` along A's Right edge without closing B!
        let cross_to_a = engine.handle(EngineInput::LocalPointerMove {
            x_px: 1910.0,
            y_px: 540.0,
            dx_px: -12.0,
            dy_px: 0.0,
            now_ms: 600,
        });
        assert!(
            cross_to_a.iter().any(|e| matches!(
                e,
                EngineEffect::SlideReturnStripOffered {
                    target,
                    source_monitor_index: 1,
                    exit_monitor_index: 0,
                    exit_edge: Edge::Right,
                    anchor_frac,
                } if *target == mac_c && (*anchor_frac - 0.5).abs() < 0.02
            )),
            "crossing B -> A across occupied return seam must offer return strip on A.Right: {cross_to_a:?}"
        );
        assert_eq!(engine.active_slide_on(1), Some((&mac_c, Edge::Right)));

        // 4. Independent Monitor Probing: while Monitor 1 displays MacBook C, moving onto
        //    Monitor 0 (LocalNative) and pushing A's Left outer edge slides Linux D onto Monitor 0!
        let app_d = engine.handle(EngineInput::LocalPointerMove {
            x_px: 0.0,
            y_px: 540.0,
            dx_px: -8.0,
            dy_px: 0.0,
            now_ms: 700,
        });
        assert!(app_d.iter().any(|e| matches!(
            e,
            EngineEffect::EdgeApproach { target, edge: Edge::Left, monitor_index: 0, progress, .. }
                if *target == linux_d && *progress > 0.0
        )));
        assert!(engine.next_edge_dwell_wakeup_ms().is_some());
        let enter_d = engine.handle(EngineInput::Tick { now_ms: 920 });
        assert!(enter_d.contains(&EngineEffect::SlideFocusEntered {
            target: linux_d.clone(),
            edge: Edge::Left,
            travel_edge: Edge::Left,
            entry_display_index: 0,
            has_chained_parent: false,
            monitor_index: 0,
            return_edge_occupied: true,
            needs_connect: false,
        }));
        // Both Monitor 0 (D) and Monitor 1 (C) are mounted concurrently!
        let active: Vec<(usize, DeviceId, Edge)> = engine
            .active_slides()
            .map(|(m, id, e)| (m, id.clone(), e))
            .collect();
        assert_eq!(
            active,
            vec![
                (0, linux_d.clone(), Edge::Left),
                (1, mac_c.clone(), Edge::Right),
            ]
        );
        // Entry on Monitor 0 near A.Right (OsInternal) also widens inset to 56px (1919 - 56 = 1863).
        assert!((engine.cursor_px().0 - 1863.0).abs() <= 1.0);

        // 5. P0 inside SlideCrossOuterEdge: pushing Monitor 1's Left edge (OsInternal) is ignored,
        //    and pushing Monitor 1's Right edge (cur_dock_edge, no chained peer) also does NOT
        //    counter-intuitively toggle-back.
        let p0_noop = engine.handle(EngineInput::SlideCrossOuterEdge {
            monitor_index: 1,
            edge: Edge::Left,
            display_index: 0,
            cursor_frac: 0.5,
            now_ms: 1_100,
        });
        assert!(p0_noop.is_empty(), "OsInternal return edge must not exit slide: {p0_noop:?}");
        let same_edge_noop = engine.handle(EngineInput::SlideCrossOuterEdge {
            monitor_index: 1,
            edge: Edge::Right,
            display_index: 0,
            cursor_frac: 0.5,
            now_ms: 1_200,
        });
        assert!(
            same_edge_noop.is_empty(),
            "same-edge push with no chained peer must not toggle-back: {same_edge_noop:?}"
        );
        assert_eq!(engine.active_slide_on(1), Some((&mac_c, Edge::Right)));

        // 6. Clicking the return strip calls ExitSlideMonitor(1) — restores Monitor 1 ONLY
        //    (keeping Monitor 0's Linux D open!) and sets 550 ms same-edge cooldown on B.Right!
        let exit_m1 = engine.exit_slide_monitor(1, 1_500);
        assert!(exit_m1.iter().any(|e| matches!(
            e,
            EngineEffect::SlideFocusExited {
                target,
                edge: Edge::Right,
                monitor_index: 1,
                warp_px: None,
            } if *target == mac_c
        )));
        assert_eq!(engine.active_slide_on(1), None);
        assert_eq!(
            engine.active_slide_on(0),
            Some((&linux_d, Edge::Left)),
            "exiting Monitor 1 must leave Monitor 0 untouched"
        );

        // 7. Same-edge 550 ms cooldown prevents immediate bounce re-entry on B's Right edge
        //    (crossing from Monitor 0 -> Monitor 1 still legitimately offers a return strip for
        //    Monitor 0's active Linux D slide on Monitor 1's Left edge, without re-entering C!).
        let bounce_250 = engine.handle(EngineInput::LocalPointerMove {
            x_px: 3839.0,
            y_px: 540.0,
            dx_px: 500.0,
            dy_px: 0.0,
            now_ms: 1_750,
        });
        assert!(
            !bounce_250.iter().any(|e| matches!(
                e,
                EngineEffect::EdgeApproach { .. } | EngineEffect::SlideFocusEntered { .. }
            )),
            "same-edge 550ms cooldown must block bounce at +250ms: {bounce_250:?}"
        );
        assert!(
            bounce_250.iter().any(|e| matches!(
                e,
                EngineEffect::SlideReturnStripOffered {
                    target,
                    source_monitor_index: 0,
                    exit_monitor_index: 1,
                    exit_edge: Edge::Left,
                    ..
                } if *target == linux_d
            )),
            "crossing from Monitor 0 (Linux D) onto Monitor 1 should offer Monitor 0's return strip on Monitor 1's Left edge: {bounce_250:?}"
        );
        assert_eq!(engine.active_slide_on(1), None);

        // Past 550 ms cooldown (+600 ms), pushing Right resumes normal EdgeApproach on Monitor 1!
        let reenter = engine.handle(EngineInput::LocalPointerMove {
            x_px: 3839.0,
            y_px: 540.0,
            dx_px: 8.0,
            dy_px: 0.0,
            now_ms: 2_100,
        });
        assert!(reenter.iter().any(|e| matches!(
            e,
            EngineEffect::EdgeApproach { target, edge: Edge::Right, monitor_index: 1, progress, .. }
                if *target == mac_c && *progress > 0.0
        )));
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn p3_chained_peer_and_mutual_exclusion_evicts_sibling() {
        let (mut engine, _local_id, mac_c, linux_d, studio_e) = build_dual_monitor_windows_engine();

        // Mount C on Monitor 1 and D on Monitor 0.
        engine.enter_slide_screen(mac_c.clone(), Edge::Right, 1, 100, &mut Vec::new());
        engine.enter_slide_screen(linux_d.clone(), Edge::Left, 0, 200, &mut Vec::new());

        // Pure helper confirms C has chained right neighbor E.
        assert!(engine.has_chained_slide_neighbor(&mac_c, 0, Edge::Right, 0.5, Some(1)));
        assert!(!engine.has_chained_slide_neighbor(&studio_e, 0, Edge::Right, 0.5, Some(1)));

        // Pushing Right on C advances to E (P3)!
        let chain = engine.handle(EngineInput::SlideCrossOuterEdge {
            monitor_index: 1,
            edge: Edge::Right,
            display_index: 0,
            cursor_frac: 0.5,
            now_ms: 500,
        });
        assert!(chain.contains(&EngineEffect::SlideFocusExited {
            target: mac_c.clone(),
            edge: Edge::Right,
            monitor_index: 1,
            warp_px: None,
        }));
        assert!(chain.contains(&EngineEffect::SlideFocusEntered {
            target: studio_e.clone(),
            edge: Edge::Right,
            travel_edge: Edge::Right,
            entry_display_index: 0,
            has_chained_parent: true,
            monitor_index: 1,
            return_edge_occupied: true,
            needs_connect: false,
        }));
        assert_eq!(engine.slide_stack_depth_on(1), 2);
        assert_eq!(engine.active_slide_on(0), Some((&linux_d, Edge::Left)));

        // Pushing Right on E (no peer beyond E) is a no-op (no counter-intuitive toggle-back);
        // explicit ExitSlideMonitor(1) restores Monitor 1 cleanly.
        let noop_end = engine.handle(EngineInput::SlideCrossOuterEdge {
            monitor_index: 1,
            edge: Edge::Right,
            display_index: 0,
            cursor_frac: 0.5,
            now_ms: 900,
        });
        assert!(noop_end.is_empty());
        assert_eq!(engine.active_slide_on(1), Some((&studio_e, Edge::Right)));
        let exit_e = engine.exit_slide_monitor(1, 950);
        assert!(exit_e.iter().any(|e| matches!(
            e,
            EngineEffect::SlideFocusExited { target, edge: Edge::Right, monitor_index: 1, warp_px: None }
                if *target == studio_e
        )));
        assert_eq!(engine.active_slide_on(1), None);
        assert_eq!(engine.active_slide_on(0), Some((&linux_d, Edge::Left)));

        // Same-peer mutual exclusion across local monitors:
        // Mount C on Monitor 1, then move cursor onto Monitor 0 and FocusDevice(C) ->
        // must evict C from Monitor 1 AND D from Monitor 0 before mounting C on Monitor 0!
        engine.enter_slide_screen(mac_c.clone(), Edge::Right, 1, 1_100, &mut Vec::new());
        let _ = engine.handle(EngineInput::LocalPointerMove {
            x_px: 500.0,
            y_px: 540.0,
            dx_px: 0.0,
            dy_px: 0.0,
            now_ms: 1_150,
        });
        let migrate = engine.handle(EngineInput::FocusDevice {
            target: mac_c.clone(),
            now_ms: 1_200,
        });
        let exit_m1 = migrate.iter().position(|e| {
            matches!(
                e,
                EngineEffect::SlideFocusExited { target, monitor_index: 1, .. } if *target == mac_c
            )
        });
        let exit_m0 = migrate.iter().position(|e| {
            matches!(
                e,
                EngineEffect::SlideFocusExited { target, monitor_index: 0, .. } if *target == linux_d
            )
        });
        let enter_m0 = migrate.iter().position(|e| {
            matches!(
                e,
                EngineEffect::SlideFocusEntered { target, monitor_index: 0, .. } if *target == mac_c
            )
        });
        assert!(
            matches!((exit_m1, exit_m0, enter_m0), (Some(a), Some(b), Some(c)) if a < c && b < c),
            "migrating peer C to Monitor 0 must evict old slots first: {migrate:?}"
        );
        assert_eq!(engine.active_slide_on(0), Some((&mac_c, Edge::Right)));
        assert_eq!(engine.active_slide_on(1), None);
    }

    #[test]
    fn double_esc_scoping_and_per_monitor_disconnect_isolation() {
        let (mut engine, _local_id, mac_c, linux_d, _studio_e) = build_dual_monitor_windows_engine();

        // 1. Monitor 1 displays MacBook C; Monitor 0 is LocalNative.
        //    User moves cursor to Monitor 0 (LocalNative) and presses Esc × 2 ->
        //    restores Monitor 1 (most recently active slide) since Esc × 2 is the universal shortcut!
        engine.enter_slide_screen(mac_c.clone(), Edge::Right, 1, 100, &mut Vec::new());
        let _ = engine.handle(EngineInput::LocalPointerMove {
            x_px: 500.0,
            y_px: 500.0,
            dx_px: 0.0,
            dy_px: 0.0,
            now_ms: 200,
        });
        let e1 = engine.handle(EngineInput::LocalKey {
            code: KeyCode::Escape,
            state: KeyState::Down,
            now_ms: 250,
        });
        let _ = engine.handle(EngineInput::LocalKey {
            code: KeyCode::Escape,
            state: KeyState::Up,
            now_ms: 260,
        });
        let e2 = engine.handle(EngineInput::LocalKey {
            code: KeyCode::Escape,
            state: KeyState::Down,
            now_ms: 300,
        });
        assert!(e1.is_empty());
        assert!(e2.contains(&EngineEffect::SlideFocusExited {
            target: mac_c.clone(),
            edge: Edge::Right,
            monitor_index: 1,
            warp_px: None,
        }));
        assert_eq!(engine.active_slide_on(1), None);

        // 2. Mount both Monitor 1 (C) and Monitor 0 (D), focus keyboard on Monitor 1 (C), then
        //    double-Esc: must close Monitor 1 ONLY and leave Monitor 0 (D) completely intact!
        engine.enter_slide_screen(mac_c.clone(), Edge::Right, 1, 320, &mut Vec::new());
        engine.enter_slide_screen(linux_d.clone(), Edge::Left, 0, 350, &mut Vec::new());
        let _ = engine.handle(EngineInput::SetRemoteWindowControl {
            target: Some(mac_c.clone()),
            keyboard_capture: true,
            now_ms: 360,
        });
        let _ = engine.handle(EngineInput::LocalKey {
            code: KeyCode::Escape,
            state: KeyState::Down,
            now_ms: 400,
        });
        let _ = engine.handle(EngineInput::LocalKey {
            code: KeyCode::Escape,
            state: KeyState::Up,
            now_ms: 410,
        });
        let esc_m1 = engine.handle(EngineInput::LocalKey {
            code: KeyCode::Escape,
            state: KeyState::Down,
            now_ms: 450,
        });
        assert!(esc_m1.contains(&EngineEffect::SlideFocusExited {
            target: mac_c.clone(),
            edge: Edge::Right,
            monitor_index: 1,
            warp_px: None,
        }));
        assert_eq!(engine.active_slide_on(1), None);
        assert_eq!(engine.active_slide_on(0), Some((&linux_d, Edge::Left)));
        assert!(!engine.remote_window_keyboard_capture());

        // 3. Re-mount C on Monitor 1, focus keyboard on Monitor 0 (D), then disconnect C:
        //    only Monitor 1 exits; Monitor 0's slide AND keyboard capture stay alive!
        engine.enter_slide_screen(mac_c.clone(), Edge::Right, 1, 500, &mut Vec::new());
        let _ = engine.handle(EngineInput::SetRemoteWindowControl {
            target: Some(linux_d.clone()),
            keyboard_capture: true,
            now_ms: 510,
        });
        let disc_c = engine.handle(EngineInput::PeerDisconnected {
            device: mac_c.clone(),
            now_ms: 520,
        });
        assert!(disc_c.contains(&EngineEffect::SlideFocusExited {
            target: mac_c.clone(),
            edge: Edge::Right,
            monitor_index: 1,
            warp_px: None,
        }));
        assert_eq!(engine.active_slide_on(1), None);
        assert_eq!(engine.active_slide_on(0), Some((&linux_d, Edge::Left)));
        assert_eq!(engine.remote_window_target(), Some(&linux_d));
        assert!(engine.remote_window_keyboard_capture());

        // 4. ExitSlideMonitor restores only the targeted monitor.
        let exit_m0 = engine.exit_slide_monitor(0, 600);
        assert!(exit_m0.contains(&EngineEffect::SlideFocusExited {
            target: linux_d.clone(),
            edge: Edge::Left,
            monitor_index: 0,
            warp_px: None,
        }));
        assert!(!engine.has_any_active_slide());
        assert!(!engine.remote_window_keyboard_capture());
    }

    #[test]
    fn l_shaped_staggered_monitors_detect_per_monitor_outer_edges() {
        // Staggered dual-monitor local host:
        // Monitor 0: (0, 0, 1920, 1440)
        // Monitor 1: (1920, 360, 1920, 1080) -> Top edge is at y=360 (NOT global y=0)!
        let display = DisplaySpec {
            pixel_width: 3840,
            pixel_height: 1440,
            physical_width_mm: 1060.0,
            physical_height_mm: 400.0,
            scale_factor: 1.0,
        };
        let monitors = vec![
            unbezel_proto::MonitorRect { x: 0, y: 0, width: 1920, height: 1440 },
            unbezel_proto::MonitorRect { x: 1920, y: 360, width: 1920, height: 1080 },
        ];
        let local = DeviceInfo::new(
            DeviceId::new("win-l"),
            "Win L",
            Platform::Windows,
            DeviceRole::Control,
            display,
            DeviceCapabilities::desktop_full(),
        );
        let top_peer = make_desktop_dev("top-mac", Platform::MacOs);
        let right_peer = make_desktop_dev("right-mac", Platform::MacOs);

        let mut layout = SpaceLayout::new();
        layout.add_device(PlacedDevice::new(local.clone(), 0.0, 0.0)).unwrap();
        layout.update_desktop(&local.id, display, monitors).unwrap();
        layout
            .place_relative(top_peer.clone(), &local.id, Edge::Top, Alignment::End)
            .unwrap();
        layout
            .place_relative(right_peer.clone(), &local.id, Edge::Right, Alignment::Start)
            .unwrap();

        let mut engine = DeskEngine::new(local.id.clone(), layout, EngineConfig::default()).unwrap();
        for peer in [&top_peer.id, &right_peer.id] {
            let _ = engine.handle(EngineInput::PeerConnected {
                device: peer.clone(),
                now_ms: 0,
            });
            let _ = engine.handle(EngineInput::SetPeerCrossingMode {
                device: peer.clone(),
                mode: CrossingMode::SlideScreen,
            });
        }

        // 1. Pushing Monitor 1's Top edge at (2880, 360) detects Edge::Top on Monitor 1!
        let top_app = engine.handle(EngineInput::LocalPointerMove {
            x_px: 2880.0,
            y_px: 360.0,
            dx_px: 0.0,
            dy_px: -8.0,
            now_ms: 100,
        });
        assert!(
            top_app.iter().any(|e| matches!(
                e,
                EngineEffect::EdgeApproach { target, edge: Edge::Top, monitor_index: 1, progress, .. }
                    if *target == top_peer.id && *progress > 0.0
            )),
            "Monitor 1's staggered Top edge at y=360 must detect Edge::Top: {top_app:?}"
        );

        // 2. Pushing Monitor 0's exposed upper-right edge at (1919, 100) (above Monitor 1's y=360)
        //    is OsOuter and detects right_peer; pushing (1919, 720) is OsInternal and yields!
        let exposed_right = engine.handle(EngineInput::LocalPointerMove {
            x_px: 1919.0,
            y_px: 100.0,
            dx_px: 8.0,
            dy_px: 0.0,
            now_ms: 150,
        });
        assert!(
            exposed_right.iter().any(|e| matches!(
                e,
                EngineEffect::EdgeApproach { target, edge: Edge::Right, monitor_index: 0, progress, .. }
                    if *target == right_peer.id && *progress > 0.0
            )),
            "exposed upper-right overhang on Monitor 0 must detect Edge::Right: {exposed_right:?}"
        );
        let seam_mid = engine.handle(EngineInput::LocalPointerMove {
            x_px: 1919.0,
            y_px: 720.0,
            dx_px: 8.0,
            dy_px: 0.0,
            now_ms: 180,
        });
        assert!(
            seam_mid.iter().all(|e| matches!(e, EngineEffect::EdgeApproach { progress, .. } if *progress == 0.0)),
            "internal seam portion of Monitor 0 Right edge must clear approach and yield: {seam_mid:?}"
        );
    }

    #[test]
    fn local_monitor_unplug_hotplug_prunes_or_exits_stale_monitor_slot_cleanly() {
        let single_display = DisplaySpec {
            pixel_width: 1920,
            pixel_height: 1080,
            physical_width_mm: 530.0,
            physical_height_mm: 300.0,
            scale_factor: 1.0,
        };

        // Case A: Explicit ExitSlideMonitor { monitor_index: 1 } immediately after Monitor 1 is
        // unplugged must exit key 1 (not clamp 1 -> 0!), and a duplicate stale exit must not touch Monitor 0.
        let (mut engine_a, local_a, mac_c_a, linux_d_a, _) = build_dual_monitor_windows_engine();
        engine_a.enter_slide_screen(linux_d_a.clone(), Edge::Left, 0, 100, &mut Vec::new());
        engine_a.enter_slide_screen(mac_c_a.clone(), Edge::Right, 1, 120, &mut Vec::new());
        let _ = engine_a.handle(EngineInput::SetRemoteWindowControl {
            target: Some(mac_c_a.clone()),
            keyboard_capture: true,
            now_ms: 130,
        });
        engine_a
            .update_desktop(&local_a, single_display, Vec::new())
            .unwrap();

        let exit_1 = engine_a.exit_slide_monitor(1, 200);
        assert!(exit_1.contains(&EngineEffect::SlideFocusExited {
            target: mac_c_a.clone(),
            edge: Edge::Right,
            monitor_index: 1,
            warp_px: None,
        }));
        assert!(exit_1.contains(&EngineEffect::SetKeyboardPassthrough { enabled: false }));
        assert_eq!(engine_a.active_slide_on(1), None);
        assert_eq!(engine_a.active_slide_on(0), Some((&linux_d_a, Edge::Left)));

        // Duplicate stale ExitSlideMonitor { monitor_index: 1 } and SlideCrossOuterEdge { monitor_index: 1 }
        // must cleanly no-op instead of clamping onto Monitor 0!
        assert!(engine_a.exit_slide_monitor(1, 210).is_empty());
        assert!(
            engine_a
                .handle(EngineInput::SlideCrossOuterEdge {
                    monitor_index: 1,
                    edge: Edge::Right,
                    display_index: 0,
                    cursor_frac: 0.5,
                    now_ms: 220,
                })
                .is_empty()
        );
        assert_eq!(engine_a.active_slide_on(0), Some((&linux_d_a, Edge::Left)));

        // Case B: Automatic pruning on EngineInput::Tick after Monitor 1 is unplugged releases
        // Monitor 1's slide, held keys, and remote_window_control while preserving Monitor 0.
        let (mut engine_b, local_b, mac_c_b, linux_d_b, _) = build_dual_monitor_windows_engine();
        engine_b.enter_slide_screen(linux_d_b.clone(), Edge::Left, 0, 100, &mut Vec::new());
        engine_b.enter_slide_screen(mac_c_b.clone(), Edge::Right, 1, 120, &mut Vec::new());
        let _ = engine_b.handle(EngineInput::SetRemoteWindowControl {
            target: Some(mac_c_b.clone()),
            keyboard_capture: true,
            now_ms: 130,
        });
        let _ = engine_b.handle(EngineInput::LocalKey {
            code: KeyCode::KeyA,
            state: KeyState::Down,
            now_ms: 140,
        });
        engine_b
            .update_desktop(&local_b, single_display, Vec::new())
            .unwrap();

        let tick_eff = engine_b.handle(EngineInput::Tick { now_ms: 200 });
        assert!(tick_eff.contains(&EngineEffect::SlideFocusExited {
            target: mac_c_b.clone(),
            edge: Edge::Right,
            monitor_index: 1,
            warp_px: None,
        }));
        assert!(tick_eff.contains(&EngineEffect::SetKeyboardPassthrough { enabled: false }));
        assert!(tick_eff.iter().any(|e| matches!(
            e,
            EngineEffect::SendControl {
                target,
                message: ControlMessage::Key { code: KeyCode::KeyA, state: KeyState::Up }
            } if *target == mac_c_b
        )));
        assert!(tick_eff.iter().any(|e| matches!(
            e,
            EngineEffect::SendControl {
                target,
                message: ControlMessage::FocusLeave { .. }
            } if *target == mac_c_b
        )));
        assert_eq!(engine_b.active_slide_on(1), None);
        assert_eq!(engine_b.active_slide_on(0), Some((&linux_d_b, Edge::Left)));
        assert!(engine_b.remote_window_target().is_none());
        assert!(engine_b.remote_window_held_keys().is_empty());
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn edge_approach_clear_diag_classifies_inward_delta_ortho_overflow_left_band_corner_and_entry() {
        let (mut engine, _local, mac_c, _linux_d, _) = build_dual_monitor_windows_engine();
        let _ = engine.handle(EngineInput::SetPeerCrossingMode {
            device: mac_c.clone(),
            mode: CrossingMode::SlideScreen,
        });
        let right_max_x = 3839.0_f32;

        // 1. Push into right edge -> Holding -> inward delta (-1 px while still at edge) -> EdgePushInwardDelta.
        let _ = engine.handle(EngineInput::LocalPointerMove {
            x_px: right_max_x,
            y_px: 540.0,
            dx_px: 4.0,
            dy_px: 0.0,
            now_ms: 1_000,
        });
        assert!(engine.take_last_edge_approach_clear().is_none());

        let _ = engine.handle(EngineInput::LocalPointerMove {
            x_px: right_max_x,
            y_px: 540.0,
            dx_px: -1.0,
            dy_px: 0.0,
            now_ms: 1_040,
        });
        let diag = engine
            .take_last_edge_approach_clear()
            .expect("inward delta must record clear diag");
        assert_eq!(diag.reason, EdgeApproachClearReason::EdgePushInwardDelta);
        assert!(diag.reason.is_interruption());
        assert_eq!(diag.edge, Edge::Right);
        assert_eq!(diag.monitor_index, 1);
        assert_eq!(diag.dx_px, -1.0);
        assert_eq!(diag.push_started_ms, Some(1_000));
        assert!(diag.edge_dist_px <= 1.0);

        // 2. Push again -> clamped ortho drift > 12 px -> EdgePushOrthoOverflow.
        let _ = engine.handle(EngineInput::LocalPointerMove {
            x_px: right_max_x,
            y_px: 540.0,
            dx_px: 4.0,
            dy_px: 0.0,
            now_ms: 2_000,
        });
        let _ = engine.handle(EngineInput::LocalPointerMove {
            x_px: right_max_x,
            y_px: 556.0,
            dx_px: 0.0,
            dy_px: 16.0,
            now_ms: 2_030,
        });
        let diag = engine
            .take_last_edge_approach_clear()
            .expect("ortho overflow must record clear diag");
        assert_eq!(diag.reason, EdgeApproachClearReason::EdgePushOrthoOverflow);
        assert_eq!(diag.dy_px, 16.0);

        // 3. Push again -> move 3 px off edge -> EdgePushLeftBand.
        let _ = engine.handle(EngineInput::LocalPointerMove {
            x_px: right_max_x,
            y_px: 540.0,
            dx_px: 4.0,
            dy_px: 0.0,
            now_ms: 3_000,
        });
        let _ = engine.handle(EngineInput::LocalPointerMove {
            x_px: right_max_x - 3.0,
            y_px: 540.0,
            dx_px: 0.0,
            dy_px: 0.0,
            now_ms: 3_020,
        });
        let diag = engine
            .take_last_edge_approach_clear()
            .expect("leaving band must record clear diag");
        assert_eq!(diag.reason, EdgeApproachClearReason::EdgePushLeftBand);
        assert!(diag.edge_dist_px >= 2.9);

        // 4. Push again -> slide into 48 px top corner guard -> CornerGuard.
        let _ = engine.handle(EngineInput::LocalPointerMove {
            x_px: right_max_x,
            y_px: 540.0,
            dx_px: 4.0,
            dy_px: 0.0,
            now_ms: 4_000,
        });
        let _ = engine.handle(EngineInput::LocalPointerMove {
            x_px: right_max_x,
            y_px: 10.0,
            dx_px: 2.0,
            dy_px: 0.0,
            now_ms: 4_025,
        });
        let diag = engine
            .take_last_edge_approach_clear()
            .expect("corner guard must record clear diag");
        assert_eq!(diag.reason, EdgeApproachClearReason::CornerGuard);

        // 5. Push cleanly past 200 ms dwell -> EnteredSlide (not an interruption).
        let _ = engine.handle(EngineInput::LocalPointerMove {
            x_px: right_max_x,
            y_px: 540.0,
            dx_px: 4.0,
            dy_px: 0.0,
            now_ms: 5_000,
        });
        let enter_eff = engine.handle(EngineInput::LocalPointerMove {
            x_px: right_max_x,
            y_px: 540.0,
            dx_px: 2.0,
            dy_px: 0.0,
            now_ms: 5_220,
        });
        assert!(
            enter_eff
                .iter()
                .any(|e| matches!(e, EngineEffect::SlideFocusEntered { target, .. } if *target == mac_c))
        );
        let diag = engine
            .take_last_edge_approach_clear()
            .expect("slide enter must record EnteredSlide clear diag");
        assert_eq!(diag.reason, EdgeApproachClearReason::EnteredSlide);
        assert!(!diag.reason.is_interruption());
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn multi_monitor_bottom_slide_enters_aligned_monitor_and_blocks_disconnected_monitor_return() {
        use unbezel_proto::MonitorRect;

        let mac_display = DisplaySpec {
            pixel_width: 1512,
            pixel_height: 982,
            physical_width_mm: 344.24,
            physical_height_mm: 222.52,
            scale_factor: 2.0,
        };
        let win_display = DisplaySpec {
            pixel_width: 5120,
            pixel_height: 1440,
            physical_width_mm: 1194.0,
            physical_height_mm: 336.0,
            scale_factor: 1.0,
        };
        let mini_display = DisplaySpec {
            pixel_width: 1920,
            pixel_height: 1080,
            physical_width_mm: 400.0,
            physical_height_mm: 225.0,
            scale_factor: 1.0,
        };
        let mac = DeviceInfo::new(
            DeviceId::new("mac"),
            "Mac",
            Platform::MacOs,
            DeviceRole::Control,
            mac_display,
            DeviceCapabilities::desktop_full(),
        );
        let win = DeviceInfo::new(
            DeviceId::new("win"),
            "Win",
            Platform::Windows,
            DeviceRole::Control,
            win_display,
            DeviceCapabilities::desktop_full(),
        );
        let mini = DeviceInfo::new(
            DeviceId::new("mini"),
            "MacMini",
            Platform::MacOs,
            DeviceRole::Control,
            mini_display,
            DeviceCapabilities::desktop_full(),
        );
        let peer_above_m0 = DeviceInfo::new(
            DeviceId::new("peer-m0"),
            "PeerAboveM0",
            Platform::MacOs,
            DeviceRole::Control,
            DisplaySpec {
                pixel_width: 1280,
                pixel_height: 800,
                physical_width_mm: 200.0,
                physical_height_mm: 140.0,
                scale_factor: 1.0,
            },
            DeviceCapabilities::desktop_full(),
        );

        let mut layout = SpaceLayout::new();
        layout
            .add_device(PlacedDevice::new(mac.clone(), 0.0, 0.0))
            .unwrap();
        layout
            .add_device(PlacedDevice::new(
                peer_above_m0.clone(),
                360.0,
                mac_display.physical_height_mm - peer_above_m0.display.physical_height_mm,
            ))
            .unwrap();
        layout
            .add_device(PlacedDevice::new(
                win.clone(),
                0.0,
                mac_display.physical_height_mm,
            ))
            .unwrap();
        layout
            .add_device(PlacedDevice::new(
                mini.clone(),
                700.0,
                mac_display.physical_height_mm - mini_display.physical_height_mm,
            ))
            .unwrap();
        layout
            .update_desktop(
                &win.id,
                win_display,
                vec![
                    MonitorRect {
                        x: 0,
                        y: 0,
                        width: 2560,
                        height: 1440,
                    },
                    MonitorRect {
                        x: 2560,
                        y: 0,
                        width: 2560,
                        height: 1440,
                    },
                ],
            )
            .unwrap();

        let mut engine = DeskEngine::new(
            mac.id.clone(),
            layout,
            EngineConfig {
                heartbeat_timeout_ms: 10_000,
                ..EngineConfig::default()
            },
        )
        .unwrap();
        engine.handle(EngineInput::PeerConnected {
            device: win.id.clone(),
            now_ms: 100,
        });
        engine.handle(EngineInput::SetPeerCrossingMode {
            device: win.id.clone(),
            mode: CrossingMode::SlideScreen,
        });
        // Connect an additional SlideScreen peer (`peer_above_m0` at [360..560mm]) above Monitor 0
        // ONLY — pushing Top on Monitor 1 ([597..1194mm]) must NOT borrow `peer_above_m0` via
        // whole-desktop slide-edge fallback!
        engine.handle(EngineInput::PeerConnected {
            device: peer_above_m0.id.clone(),
            now_ms: 100,
        });
        engine.handle(EngineInput::SetPeerCrossingMode {
            device: peer_above_m0.id.clone(),
            mode: CrossingMode::SlideScreen,
        });

        // 1. Push Bottom from the RIGHT half of Mac (x=1300/1512 => 296mm, still directly above
        //    Win Monitor 0 [0..597mm]): must enter display_index = 0 (NOT Monitor 1)!
        let _ = engine.handle(EngineInput::LocalPointerMove {
            x_px: 1300.0,
            y_px: 981.0,
            dx_px: 0.0,
            dy_px: 6.0,
            now_ms: 1_000,
        });
        let entered = engine.handle(EngineInput::Tick { now_ms: 1_220 });
        assert!(
            entered.contains(&EngineEffect::SlideFocusEntered {
                target: win.id.clone(),
                edge: Edge::Bottom,
                travel_edge: Edge::Bottom,
                entry_display_index: 0,
                has_chained_parent: false,
                monitor_index: 0,
                return_edge_occupied: false,
                needs_connect: false,
            }),
            "sliding Bottom from right half of Mac above Win Monitor 0 must enter display 0: {entered:?}"
        );

        // 2. After switching to Win Monitor 1 ([597..1194mm], NOT touching Mac [0..344.24mm]),
        //    pushing Top MUST NOT return to Mac!
        let blocked_return = engine.handle(EngineInput::SlideCrossOuterEdge {
            monitor_index: 0,
            edge: Edge::Top,
            display_index: 1,
            cursor_frac: 0.5,
            now_ms: 2_000,
        });
        assert!(
            blocked_return.is_empty(),
            "pushing Top from disconnected Win Monitor 1 must not exit to Mac: {blocked_return:?}"
        );
        assert_eq!(engine.active_slide_on(0), Some((&win.id, Edge::Bottom)));

        // 3. Pushing Top from Win Monitor 0 ([0..597mm], touching Mac) DOES return to Mac!
        let returned = engine.handle(EngineInput::SlideCrossOuterEdge {
            monitor_index: 0,
            edge: Edge::Top,
            display_index: 0,
            cursor_frac: 0.5,
            now_ms: 2_500,
        });
        assert!(
            returned.iter().any(|e| matches!(
                e,
                EngineEffect::SlideFocusExited {
                    target,
                    edge: Edge::Bottom,
                    monitor_index: 0,
                    warp_px: Some(_),
                } if *target == win.id
            )),
            "pushing Top from connected Win Monitor 0 must return to Mac: {returned:?}"
        );
        assert_eq!(engine.active_slide_on(0), None);

        // 4. If another SlideScreen peer (`mini`) sits above Win Monitor 1 [700..1100mm], pushing
        //    Top on Win Monitor 1 chains into `mini` instead of exiting to Mac!
        engine.handle(EngineInput::PeerConnected {
            device: mini.id.clone(),
            now_ms: 3_000,
        });
        engine.handle(EngineInput::SetPeerCrossingMode {
            device: mini.id.clone(),
            mode: CrossingMode::SlideScreen,
        });
        engine.enter_slide_screen(win.id.clone(), Edge::Bottom, 0, 3_100, &mut Vec::new());
        let chained = engine.handle(EngineInput::SlideCrossOuterEdge {
            monitor_index: 0,
            edge: Edge::Top,
            display_index: 1,
            cursor_frac: 0.5,
            now_ms: 3_500,
        });
        assert!(
            chained.contains(&EngineEffect::SlideFocusEntered {
                target: mini.id.clone(),
                edge: Edge::Top,
                travel_edge: Edge::Top,
                entry_display_index: 0,
                has_chained_parent: true,
                monitor_index: 0,
                return_edge_occupied: false,
                needs_connect: false,
            }),
            "pushing Top on disconnected Win Monitor 1 should chain into peer above Monitor 1: {chained:?}"
        );
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn shared_edge_gap_stays_empty_and_asleep_wakeable_beats_awake_fallback() {
        let local_display = DisplaySpec {
            pixel_width: 1000,
            pixel_height: 1000,
            physical_width_mm: 500.0,
            physical_height_mm: 300.0,
            scale_factor: 1.0,
        };
        let peer_display = DisplaySpec {
            pixel_width: 400,
            pixel_height: 300,
            physical_width_mm: 200.0,
            physical_height_mm: 100.0,
            scale_factor: 1.0,
        };
        let local = DeviceInfo::new(
            DeviceId::new("local"),
            "Local",
            Platform::MacOs,
            DeviceRole::Control,
            local_display,
            DeviceCapabilities::desktop_full(),
        );
        let upper = DeviceInfo::new(
            DeviceId::new("upper"),
            "Upper",
            Platform::Windows,
            DeviceRole::Control,
            peer_display,
            DeviceCapabilities::desktop_full(),
        );
        let lower = DeviceInfo::new(
            DeviceId::new("lower"),
            "Lower",
            Platform::MacOs,
            DeviceRole::Control,
            peer_display,
            DeviceCapabilities::desktop_full(),
        );

        let mut layout = SpaceLayout::new();
        layout
            .add_device(PlacedDevice::new(local.clone(), 0.0, 0.0))
            .unwrap();
        // Upper occupies [0..100mm], lower occupies [200..300mm], leaving [100..200mm] uncovered.
        layout
            .add_device(PlacedDevice::new(upper.clone(), 500.0, 0.0))
            .unwrap();
        layout
            .add_device(PlacedDevice::new(lower.clone(), 500.0, 200.0))
            .unwrap();

        let mut engine = DeskEngine::new(
            local.id.clone(),
            layout,
            EngineConfig {
                heartbeat_timeout_ms: 10_000,
                ..EngineConfig::default()
            },
        )
        .unwrap();
        for peer in [&upper.id, &lower.id] {
            engine.handle(EngineInput::PeerConnected {
                device: peer.clone(),
                now_ms: 100,
            });
            engine.handle(EngineInput::SetPeerCrossingMode {
                device: peer.clone(),
                mode: CrossingMode::SlideScreen,
            });
        }

        // 1. Pushing through the uncovered middle gap (y=500px => 150mm) must NOT invoke
        //    full-edge fallback or emit any EdgeApproach highlight.
        let gap_effects = engine.handle(EngineInput::LocalPointerMove {
            x_px: 999.0,
            y_px: 500.0,
            dx_px: 8.0,
            dy_px: 0.0,
            now_ms: 1_000,
        });
        assert!(
            !gap_effects
                .iter()
                .any(|e| matches!(e, EngineEffect::EdgeApproach { .. })),
            "uncovered gap between stacked peers must not capture or glow: {gap_effects:?}"
        );

        // 2. Make lower peer asleep & wakeable. Pushing lower segment (y=850px => 255mm) must
        //    target `lower` with `target_asleep: true`, NEVER letting awake `upper` steal it!
        engine.set_screen_asleep(&lower.id, true);
        engine.set_peer_wakeable(&lower.id, true);
        let lower_effects = engine.handle(EngineInput::LocalPointerMove {
            x_px: 999.0,
            y_px: 850.0,
            dx_px: 8.0,
            dy_px: 0.0,
            now_ms: 1_100,
        });
        assert!(
            lower_effects.iter().any(|e| matches!(
                e,
                EngineEffect::EdgeApproach {
                    target,
                    edge: Edge::Right,
                    start_ratio,
                    end_ratio,
                    ..
                } if *target == lower.id && *start_ratio > 0.6 && *end_ratio >= 0.99
            )),
            "pushing asleep wakeable lower segment must hit lower (not awake upper): {lower_effects:?}"
        );
        let wake_effects = engine.handle(EngineInput::Tick { now_ms: 1_400 });
        assert!(
            wake_effects.iter().any(|e| matches!(
                e,
                EngineEffect::RequestDisplayWake {
                    target,
                    slide_in: true,
                    ..
                } if *target == lower.id
            )),
            "dwelling on asleep wakeable lower segment must emit RequestDisplayWake for lower: {wake_effects:?}"
        );
    }

    #[test]
    fn shared_edge_preserves_narrow_segment_and_half_open_boundary_is_deterministic() {
        let local_display = DisplaySpec {
            pixel_width: 1000,
            pixel_height: 1000,
            physical_width_mm: 500.0,
            physical_height_mm: 1000.0,
            scale_factor: 1.0,
        };
        // Narrow 30mm tall peer (3% of 1000mm height -> < 5% overlap).
        let narrow_display = DisplaySpec {
            pixel_width: 200,
            pixel_height: 60,
            physical_width_mm: 150.0,
            physical_height_mm: 30.0,
            scale_factor: 1.0,
        };
        let half_display = DisplaySpec {
            pixel_width: 400,
            pixel_height: 500,
            physical_width_mm: 200.0,
            physical_height_mm: 500.0,
            scale_factor: 1.0,
        };
        let local = DeviceInfo::new(
            DeviceId::new("local"),
            "Local",
            Platform::MacOs,
            DeviceRole::Control,
            local_display,
            DeviceCapabilities::desktop_full(),
        );
        let narrow = DeviceInfo::new(
            DeviceId::new("narrow"),
            "Narrow",
            Platform::Android,
            DeviceRole::Control,
            narrow_display,
            DeviceCapabilities::desktop_full(),
        );
        let top_half = DeviceInfo::new(
            DeviceId::new("z-top"),
            "Top",
            Platform::Windows,
            DeviceRole::Control,
            half_display,
            DeviceCapabilities::desktop_full(),
        );
        let bottom_half = DeviceInfo::new(
            DeviceId::new("a-bottom"),
            "Bottom",
            Platform::MacOs,
            DeviceRole::Control,
            half_display,
            DeviceCapabilities::desktop_full(),
        );

        let mut layout = SpaceLayout::new();
        layout
            .add_device(PlacedDevice::new(local.clone(), 0.0, 0.0))
            .unwrap();
        layout
            .add_device(PlacedDevice::new(narrow.clone(), 500.0, 0.0))
            .unwrap();
        layout
            .add_device(PlacedDevice::new(top_half.clone(), 500.0, 50.0))
            .unwrap();
        layout
            .add_device(PlacedDevice::new(bottom_half.clone(), 500.0, 550.0))
            .unwrap();

        let seg = layout.edge_approach_segment(
            &local.id,
            &narrow.id,
            Edge::Right,
            999.0,
            10.0,
            true,
            |_| true,
        );
        assert!(
            seg.0.abs() < 1e-4 && (seg.1 - 0.03).abs() < 1e-4,
            "narrow 3% overlap must stay (0.0, 0.03) instead of expanding to full edge: {seg:?}"
        );

        // Exact shared seam y=550mm between top_half [50..550] and bottom_half [550..1050]:
        // half-open [start, end) ownership deterministically picks bottom_half.
        let seam = layout
            .find_crossing_with_bridge(&local.id, Edge::Right, 999.0, 550.0, |_| true)
            .expect("crossing at shared boundary");
        assert_eq!(seam.target_device, bottom_half.id);

        // Even 1 mm inside an uncovered gap [30..50] between `narrow` [0..30] and `top_half`
        // [50..550] must return None (no ±2 mm bleed into shared-edge gaps).
        let gap_edge =
            layout.find_crossing_with_bridge(&local.id, Edge::Right, 999.0, 31.0, |_| true);
        assert!(
            gap_edge.is_none(),
            "1 mm inside shared-edge gap must stay empty without ±2 mm overshoot: {gap_edge:?}"
        );
    }

    #[test]
    fn chained_slide_traversal_leaves_uncovered_shared_edge_gap_empty() {
        let local_display = DisplaySpec {
            pixel_width: 1000,
            pixel_height: 1000,
            physical_width_mm: 400.0,
            physical_height_mm: 300.0,
            scale_factor: 1.0,
        };
        let peer_a_display = DisplaySpec {
            pixel_width: 1000,
            pixel_height: 1000,
            physical_width_mm: 400.0,
            physical_height_mm: 300.0,
            scale_factor: 1.0,
        };
        let small_display = DisplaySpec {
            pixel_width: 400,
            pixel_height: 300,
            physical_width_mm: 200.0,
            physical_height_mm: 100.0,
            scale_factor: 1.0,
        };
        let mk = |id: &str, d: DisplaySpec| {
            DeviceInfo::new(
                DeviceId::new(id),
                id,
                Platform::MacOs,
                DeviceRole::Control,
                d,
                DeviceCapabilities::desktop_full(),
            )
        };
        let local = mk("local", local_display);
        let peer_a = mk("peer-a", peer_a_display);
        let upper_b = mk("upper-b", small_display);
        let lower_c = mk("lower-c", small_display);

        let mut layout = SpaceLayout::new();
        layout
            .add_device(PlacedDevice::new(local.clone(), 0.0, 0.0))
            .unwrap();
        layout
            .add_device(PlacedDevice::new(peer_a.clone(), 400.0, 0.0))
            .unwrap();
        layout
            .add_device(PlacedDevice::new(upper_b.clone(), 800.0, 0.0))
            .unwrap();
        layout
            .add_device(PlacedDevice::new(lower_c.clone(), 800.0, 200.0))
            .unwrap();

        let mut engine = DeskEngine::new(
            local.id.clone(),
            layout,
            EngineConfig {
                heartbeat_timeout_ms: 10_000,
                ..EngineConfig::default()
            },
        )
        .unwrap();
        for id in [&peer_a.id, &upper_b.id, &lower_c.id] {
            engine.handle(EngineInput::PeerConnected {
                device: id.clone(),
                now_ms: 100,
            });
            engine.handle(EngineInput::SetPeerCrossingMode {
                device: id.clone(),
                mode: CrossingMode::SlideScreen,
            });
        }
        engine.enter_slide_screen(peer_a.id.clone(), Edge::Right, 0, 200, &mut Vec::new());

        // Pushing through uncovered middle gap [100..200mm] on peer_a's Right edge (frac=0.5)
        // must NOT chain into upper_b or lower_c via full-edge fallback!
        let gap_res = engine.handle(EngineInput::SlideCrossOuterEdge {
            monitor_index: 0,
            edge: Edge::Right,
            display_index: 0,
            cursor_frac: 0.5,
            now_ms: 300,
        });
        assert!(
            gap_res.is_empty(),
            "chained slide push through uncovered gap must not capture a neighbor: {gap_res:?}"
        );
        assert_eq!(engine.active_slide_on(0), Some((&peer_a.id, Edge::Right)));

        // Pushing through lower_c's segment (frac=0.85 => 255mm) chains directly into lower_c.
        let hit_res = engine.handle(EngineInput::SlideCrossOuterEdge {
            monitor_index: 0,
            edge: Edge::Right,
            display_index: 0,
            cursor_frac: 0.85,
            now_ms: 400,
        });
        assert!(
            hit_res.iter().any(|e| matches!(
                e,
                EngineEffect::SlideFocusEntered { target, .. } if *target == lower_c.id
            )),
            "chained slide push through lower_c's segment must enter lower_c: {hit_res:?}"
        );
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn explicit_remote_window_control_is_decoupled_from_2d_layout_blocking() {
        let local = DeviceInfo::new(
            DeviceId::new("phone"),
            "Phone",
            Platform::Ios,
            DeviceRole::Pocket,
            DisplaySpec {
                pixel_width: 1170,
                pixel_height: 2532,
                physical_width_mm: 65.0,
                physical_height_mm: 140.0,
                scale_factor: 3.0,
            },
            DeviceCapabilities::desktop_full(),
        );
        let peer = DeviceInfo::new(
            DeviceId::new("mac"),
            "Mac",
            Platform::MacOs,
            DeviceRole::Control,
            DisplaySpec {
                pixel_width: 2560,
                pixel_height: 1440,
                physical_width_mm: 600.0,
                physical_height_mm: 340.0,
                scale_factor: 2.0,
            },
            DeviceCapabilities::desktop_full(),
        );
        let mut layout = SpaceLayout::new();
        layout
            .upsert_device(PlacedDevice::new(local.clone(), 0.0, 0.0))
            .unwrap();
        layout
            .upsert_device(PlacedDevice::new(peer.clone(), 600.0, 0.0))
            .unwrap();

        let mut engine =
            DeskEngine::new(local.id.clone(), layout, EngineConfig::default()).unwrap();
        engine.handle(EngineInput::PeerConnected {
            device: peer.id.clone(),
            now_ms: 100,
        });

        // Even when BOTH local and target are blocked in 2D physical layout, explicit
        // remote-window / mobile control MUST remain allowed (while physical crossing is blocked).
        engine.set_blocked_screens([local.id.clone(), peer.id.clone()]);
        assert!(engine.layout().is_blocked(&local.id));
        assert!(engine.layout().is_blocked(&peer.id));
        assert!(
            engine
                .layout()
                .find_crossing(&local.id, Edge::Right, 1169.0, 500.0)
                .is_none()
        );

        let delta_effects = engine.handle(EngineInput::RemoteWindowPointerDelta {
            target: peer.id.clone(),
            dx: 12.5,
            dy: -8.0,
        });
        assert!(
            delta_effects.iter().any(|e| matches!(
                e,
                EngineEffect::SendDatagram {
                    target,
                    frame: DatagramFrame::PointerDelta { dx, dy, .. },
                } if *target == peer.id && (*dx - 12.5).abs() < 1e-4 && (*dy + 8.0).abs() < 1e-4
            )),
            "relative pointer delta must succeed despite 2D blocked layout: {delta_effects:?}"
        );

        // Subsequent relative clicks and IME text reuse the active generation without re-warping.
        let click_effects = engine.handle(EngineInput::RemoteWindowRelativeMouseButton {
            target: peer.id.clone(),
            button: MouseButton::Left,
            state: ButtonState::Down,
        });
        assert!(
            click_effects.iter().any(|e| matches!(
                e,
                EngineEffect::SendControl {
                    target,
                    message: ControlMessage::MouseButton {
                        button: MouseButton::Left,
                        state: ButtonState::Down,
                    },
                } if *target == peer.id
            )),
            "relative mouse button must emit MouseButton without warping: {click_effects:?}"
        );
        assert!(
            !click_effects.iter().any(|e| matches!(
                e,
                EngineEffect::SendDatagram {
                    frame: DatagramFrame::PointerWarp { .. },
                    ..
                }
            )),
            "relative mouse button on active target must not warp cursor: {click_effects:?}"
        );

        let text_effects = engine.handle(EngineInput::RemoteWindowInputText {
            target: peer.id.clone(),
            text: "你好世界".to_owned(),
        });
        assert!(
            text_effects.iter().any(|e| matches!(
                e,
                EngineEffect::SendControl {
                    target,
                    message: ControlMessage::InputText { generation, text },
                } if *target == peer.id && *generation > 0 && text == "你好世界"
            )),
            "InputText must emit generation-tagged ControlMessage::InputText: {text_effects:?}"
        );

        // Oversized or empty text is rejected cleanly.
        assert!(
            engine
                .handle(EngineInput::RemoteWindowInputText {
                    target: peer.id.clone(),
                    text: String::new(),
                })
                .is_empty()
        );
        assert!(
            engine
                .handle(EngineInput::RemoteWindowInputText {
                    target: peer.id.clone(),
                    text: "a".repeat(unbezel_proto::MAX_INPUT_TEXT_BYTES + 1),
                })
                .is_empty()
        );

        // Remote window modifier mask reflects held modifiers while keyboard capture is active.
        engine.handle(EngineInput::SetRemoteWindowControl {
            target: Some(peer.id.clone()),
            keyboard_capture: true,
            now_ms: 200,
        });
        engine.handle(EngineInput::LocalKey {
            code: KeyCode::ShiftLeft,
            state: KeyState::Down,
            now_ms: 210,
        });
        assert_eq!(
            engine.remote_window_modifier_mask(),
            unbezel_proto::MODIFIER_SHIFT_LEFT
        );
    }
}
