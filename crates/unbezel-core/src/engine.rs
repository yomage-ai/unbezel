use std::collections::BTreeMap;

use unbezel_proto::{
    ButtonState, ControlMessage, DatagramFrame, DeviceId, DeviceInfo, DisplaySpec, Edge, FileEntry,
    FocusReason, FocusState, KeyCode, KeyState, MouseButton, PayloadId, PayloadOffer, Platform,
    StreamRoute, modifier_mask_from_keys,
};

use crate::{
    clipboard::{ClipboardCoordinator, SpatialShelf},
    error::CoreError,
    keymap::{KeyTranslator, KeymapConfig},
    layout::{
        Alignment, PlacedDevice, SEAM_EPSILON_MM, SpaceLayout, monitor_edge_to_desktop_px,
        select_entry_monitor_index,
    },
    resistance::{EdgeDecision, EdgeResistanceConfig, EdgeResistanceTracker},
};

/// Corner guard (logical/virtual pixels) along screen edges for `SlideScreen` triggers so clicking
/// top-right close buttons, macOS Control Center / Apple menu, or bottom corners never slides in.
const SLIDE_EDGE_CORNER_GUARD_PX: f32 = 48.0;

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
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PeerState {
    pub connected: bool,
    pub last_heartbeat_ms: u64,
    /// Negotiated per connection. Never extends the watchdog on a focused screen.
    pub idle_timeout_ms: Option<u64>,
    /// Optional active-control heartbeat timeout floor for high-RTT/relayed peers.
    pub active_timeout_ms: Option<u64>,
    pub foreground_app: Option<String>,
    pub fullscreen_active: bool,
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
    /// Triggered by the active `SlideScreen` viewport when the pointer pushes across an outer edge
    /// of the remote peer (either stepping back toward a chained parent/local host, or chaining
    /// forward into another adjacent `SlideScreen` peer on the same side).
    SlideCrossOuterEdge {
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
    /// retreating or cleared.
    EdgeApproach {
        target: DeviceId,
        edge: Edge,
        progress: f32,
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
    },
    /// Emitted alongside [`Self::FocusChanged`] when focus exits an active `SlideScreen` peer.
    SlideFocusExited {
        target: DeviceId,
        edge: Edge,
        /// Optional local-union pixel coordinate to warp the OS cursor back to on return-edge exit
        /// (e.g. exiting a left-edge desktop slide via the right return edge warps back near the
        /// local left edge so 3-screen layouts return cleanly to the center host instead of
        /// immediately crossing into a right-side peer).
        warp_px: Option<(f32, f32)>,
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

/// Pure, deterministic Desk Space engine unifying all four first-class citizens.
#[derive(Debug, Clone)]
pub struct DeskEngine {
    local_device: DeviceId,
    config: EngineConfig,
    layout: SpaceLayout,
    peers: BTreeMap<DeviceId, PeerState>,
    crossing_modes: BTreeMap<DeviceId, CrossingMode>,
    active_approach: Option<(DeviceId, Edge)>,
    active_approach_progress: f32,
    pending_edge_crossing: Option<(crate::layout::CrossingMatch, Edge, bool)>,
    slide_stack: Vec<(DeviceId, Edge)>,
    focus: FocusState,
    cursor_x_px: f32,
    cursor_y_px: f32,
    datagram_seq: u32,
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
                    last_heartbeat_ms: 0,
                    idle_timeout_ms: None,
                    active_timeout_ms: None,
                    foreground_app: None,
                    fullscreen_active: false,
                },
            );
        }

        let resistance = EdgeResistanceTracker::new(config.resistance.clone());
        let keymap = KeyTranslator::new(config.keymap.clone());

        Ok(Self {
            focus: FocusState::initial(local_device.clone()),
            local_device,
            config,
            layout,
            peers,
            crossing_modes: BTreeMap::new(),
            active_approach: None,
            active_approach_progress: 0.0,
            pending_edge_crossing: None,
            slide_stack: Vec::new(),
            cursor_x_px: center_x,
            cursor_y_px: center_y,
            datagram_seq: 0,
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

    pub fn peer_state(&self, id: &DeviceId) -> Option<&PeerState> {
        self.peers.get(id)
    }

    pub fn peer_crossing_mode(&self, id: &DeviceId) -> CrossingMode {
        if *id == self.local_device {
            return CrossingMode::Physical;
        }
        self.crossing_modes
            .get(id)
            .copied()
            .unwrap_or(CrossingMode::Physical)
    }

    pub fn active_slide(&self) -> Option<(&DeviceId, Edge)> {
        self.slide_stack.last().map(|(id, edge)| (id, *edge))
    }

    /// Returns the number of chained slide peers currently stacked (`0` when local).
    pub fn slide_stack_depth(&self) -> usize {
        self.slide_stack.len()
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
        if self.focus.is_remote() || !self.slide_stack.is_empty() {
            return None;
        }
        let (crossing, edge, target_is_slide) = self.pending_edge_crossing.as_ref()?;
        if !self.is_peer_connected(&crossing.target_device) {
            return None;
        }
        let (push_edge, started_at_ms) = self.resistance.pending_push()?;
        if push_edge != *edge {
            return None;
        }
        let dwell_ms = self.resistance.effective_dwell_ms(*target_is_slide);
        if dwell_ms == 0 {
            return Some(started_at_ms);
        }
        if *target_is_slide && self.active_approach_progress < 0.25 {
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
            EngineInput::EmergencyEscape { now_ms } => {
                if let Some((_, edge)) = self.active_slide() {
                    self.resistance
                        .record_manual_cross_edge(edge.opposite(), now_ms);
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
            EngineInput::SlideCrossOuterEdge {
                edge,
                display_index,
                cursor_frac,
                now_ms,
            } => {
                self.handle_slide_cross_outer_edge(edge, display_index, cursor_frac, now_ms, effects);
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
                let source = self.focus.active_device.clone();
                let item = self.shelf.park_files(source, edge, entries, now_ms);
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
                    || self.slide_stack.iter().any(|(sid, _)| sid == *id);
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
        if self.focus.is_remote() || !self.slide_stack.is_empty() {
            self.pending_edge_crossing = None;
            return;
        }
        let Some((crossing, edge, target_is_slide)) = self.pending_edge_crossing.clone() else {
            return;
        };
        let Some((push_edge, started_at_ms)) = self.resistance.pending_push() else {
            self.pending_edge_crossing = None;
            self.clear_edge_approach(effects);
            return;
        };
        let dwell_ms = self.resistance.effective_dwell_ms(target_is_slide);
        // Cancel stale stationary dwells after a long silence/sleep jump (never past the active
        // heartbeat watchdog) so a delayed Tick cannot surprise-cross into a silent peer.
        let stale_after_ms = dwell_ms
            .saturating_add(500)
            .min(self.config.heartbeat_timeout_ms);
        if !self.is_peer_connected(&crossing.target_device)
            || push_edge != edge
            || now_ms.saturating_sub(started_at_ms) >= stale_after_ms
        {
            self.pending_edge_crossing = None;
            self.resistance.reset_push();
            self.clear_edge_approach(effects);
            return;
        }
        let fullscreen = self
            .peers
            .get(&self.local_device)
            .is_some_and(|p| p.fullscreen_active);
        let _ = self.evaluate_crossing_attempt(
            crossing,
            edge,
            0.0,
            now_ms,
            fullscreen,
            false,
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
        if self
            .pending_edge_crossing
            .as_ref()
            .is_some_and(|(m, _, _)| m.target_device == *device)
        {
            self.pending_edge_crossing = None;
            self.resistance.reset_push();
        }
        if self.active_approach.as_ref().is_some_and(|(id, _)| id == device) {
            self.clear_edge_approach(effects);
        }
        if self.slide_stack.last().is_some_and(|(id, _)| id == device) {
            self.exit_all_slides(false, effects);
        } else {
            self.slide_stack.retain(|(id, _)| id != device);
        }
        if self.focus.active_device == *device {
            effects.push(EngineEffect::DiagnosticWarning(format!(
                "peer `{device}` lost ({reason:?}); reclaiming local focus and releasing {} held key(s)",
                self.remote_held_keys.len()
            )));
            self.reclaim_local_focus(reason, now_ms, effects);
        }
    }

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
        let max_x = (display.pixel_width.saturating_sub(1)) as f32;
        let max_y = (display.pixel_height.saturating_sub(1)) as f32;
        self.cursor_x_px = x_px.clamp(0.0, max_x);
        self.cursor_y_px = y_px.clamp(0.0, max_y);

        // While a SlideScreen viewport is active, the local OS cursor remains unlocked so the
        // borderless viewport can natively handle pointer mapping, HUD hover, IME, file drop,
        // internal multi-monitor crossing, and outer-edge navigation; suppress core edge probes.
        if !self.slide_stack.is_empty() {
            self.resistance.reset_push();
            self.pending_edge_crossing = None;
            self.clear_edge_approach(effects);
            return;
        }

        let edge_push = detect_edge_push(
            self.cursor_x_px,
            self.cursor_y_px,
            dx_px,
            dy_px,
            max_x,
            max_y,
            display.px_per_mm_x(),
            display.px_per_mm_y(),
        );

        let Some((edge, push_mm)) = edge_push else {
            self.resistance.reset_push();
            self.pending_edge_crossing = None;
            self.clear_edge_approach(effects);
            return;
        };

        let exact = self
            .layout
            .find_crossing(&self.local_device, edge, self.cursor_x_px, self.cursor_y_px)
            .filter(|m| self.is_peer_connected(&m.target_device));
        let crossing = exact.or_else(|| {
            self.layout.find_slide_edge_fallback(
                &self.local_device,
                edge,
                self.cursor_x_px,
                self.cursor_y_px,
                |id| {
                    self.peer_crossing_mode(id) == CrossingMode::SlideScreen
                        && self.is_peer_connected(id)
                },
            )
        });
        let Some(crossing) = crossing else {
            self.resistance.reset_push();
            self.pending_edge_crossing = None;
            self.clear_edge_approach(effects);
            return;
        };

        if self.peer_crossing_mode(&crossing.target_device) == CrossingMode::SlideScreen
            && self.is_in_local_slide_corner_guard(edge)
        {
            self.resistance.reset_push();
            self.pending_edge_crossing = None;
            self.clear_edge_approach(effects);
            return;
        }

        let fullscreen = self
            .peers
            .get(&self.local_device)
            .is_some_and(|p| p.fullscreen_active);
        let _ = self.evaluate_crossing_attempt(
            crossing,
            edge,
            push_mm,
            now_ms,
            fullscreen,
            false,
            effects,
        );
    }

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
            && let Some(crossing) =
                self.layout
                    .find_crossing(&active_id, edge, self.cursor_x_px, self.cursor_y_px)
            && self.is_peer_connected(&crossing.target_device)
        {
            let fullscreen = self
                .peers
                .get(&active_id)
                .is_some_and(|p| p.fullscreen_active);
            let leaving_slide = !self.slide_stack.is_empty();
            if self.evaluate_crossing_attempt(
                crossing,
                edge,
                push_mm,
                now_ms,
                fullscreen,
                leaving_slide,
                effects,
            ) {
                return;
            }
        } else {
            self.resistance.reset_push();
            self.clear_edge_approach(effects);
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

    #[allow(clippy::too_many_arguments)]
    fn evaluate_crossing_attempt(
        &mut self,
        crossing: crate::layout::CrossingMatch,
        edge: Edge,
        push_mm: f32,
        now_ms: u64,
        fullscreen: bool,
        leaving_slide: bool,
        effects: &mut Vec<EngineEffect>,
    ) -> bool {
        let bypass_held = self.is_bypass_modifier_held();
        let target_is_slide =
            self.peer_crossing_mode(&crossing.target_device) == CrossingMode::SlideScreen;

        if target_is_slide {
            let (decision, progress) =
                self.resistance
                    .evaluate_slide(edge, push_mm, now_ms, fullscreen, bypass_held);
            match decision {
                EdgeDecision::Cross => {
                    self.pending_edge_crossing = None;
                    let slide_edge = if self.focus.is_remote() {
                        self.seam_edge_between_local(&crossing.target_device)
                            .unwrap_or(edge)
                    } else {
                        edge
                    };
                    self.enter_slide_screen(crossing.target_device, slide_edge, now_ms, effects);
                    true
                }
                EdgeDecision::Holding { .. } => {
                    let target = crossing.target_device.clone();
                    if !self.focus.is_remote() {
                        self.pending_edge_crossing = Some((crossing, edge, true));
                    }
                    self.update_edge_approach(target, edge, progress, effects);
                    false
                }
                EdgeDecision::Cooldown | EdgeDecision::LockedByFullscreen => {
                    self.pending_edge_crossing = None;
                    self.clear_edge_approach(effects);
                    false
                }
            }
        } else {
            self.clear_edge_approach(effects);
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
                        self.pending_edge_crossing = Some((crossing, edge, false));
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
            }
        }

        if self.check_emergency_escape_key(code, state, now_ms) {
            if let Some((_, edge)) = self.active_slide() {
                self.resistance
                    .record_manual_cross_edge(edge.opposite(), now_ms);
            }
            self.exit_all_slides(false, effects);
            if self.remote_window_kb_capture || self.remote_window_target.is_some() {
                self.release_remote_window_control(effects);
            }
            self.reclaim_local_focus(FocusReason::EmergencyEscape, now_ms, effects);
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
            self.resistance.reset_push();
            self.pending_edge_crossing = None;
            self.clear_edge_approach(effects);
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
        if *target != self.local_device && self.layout.is_asleep(target) {
            effects.push(EngineEffect::DiagnosticWarning(format!(
                "cannot focus device `{target}` (screen is off)"
            )));
            return;
        }
        if *target != self.local_device
            && (!placed.info.role.accepts_edge_crossing()
                || self.layout.is_blocked(target)
                || self.layout.is_blocked(&self.local_device)
                || !self.is_peer_connected(target))
        {
            effects.push(EngineEffect::DiagnosticWarning(format!(
                "cannot focus device `{target}` (offline or non-control role)"
            )));
            return;
        }
        let (center_x, center_y) = placed.primary_center();
        if *target == self.local_device {
            if let Some((_, edge)) = self.active_slide() {
                self.resistance
                    .record_manual_cross_edge(edge.opposite(), now_ms);
                self.exit_all_slides(true, effects);
            }
            if !self.focus.is_remote() {
                return;
            }
        } else if self.peer_crossing_mode(target) == CrossingMode::SlideScreen
            && let Some(edge) = self.seam_edge_between_local(target)
        {
            self.resistance.record_manual_cross_edge(edge, now_ms);
            self.enter_slide_screen(target.clone(), edge, now_ms, effects);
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
        self.clear_edge_approach(effects);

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

    fn local_monitor_rect_at_cursor(&self) -> Option<(f32, f32, f32, f32)> {
        let local = self.layout.get(&self.local_device)?;
        let display = local.info.display;
        if let Some(m) = local
            .monitors()
            .iter()
            .find(|m| {
                self.cursor_x_px >= m.x as f32
                    && self.cursor_x_px < (m.x + m.width) as f32
                    && self.cursor_y_px >= m.y as f32
                    && self.cursor_y_px < (m.y + m.height) as f32
            })
            .or_else(|| local.monitors().first())
        {
            Some((m.x as f32, m.y as f32, m.width as f32, m.height as f32))
        } else {
            Some((0.0, 0.0, display.pixel_width as f32, display.pixel_height as f32))
        }
    }

    fn local_cursor_edge_fraction(&self, edge: Edge) -> f32 {
        let Some((mx, my, mw, mh)) = self.local_monitor_rect_at_cursor() else {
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
    fn is_in_local_slide_corner_guard(&self, edge: Edge) -> bool {
        let Some((mx, my, mw, mh)) = self.local_monitor_rect_at_cursor() else {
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

    /// Computes a smooth entry cursor coordinate on the local monitor currently containing
    /// `(self.cursor_x_px, self.cursor_y_px)`:
    /// - For desktop full-screen slide-in peers (`MacOs` / `Windows`), enters just inside
    ///   `travel_edge.opposite()` so the pointer glides seamlessly into the slid-in remote desktop.
    /// - For mobile drawer peers (`Android` / `Ios`), stays near `travel_edge` (nudged ~20 px
    ///   inward) so the pointer lands directly inside the edge-docked phone drawer.
    fn compute_slide_entry_cursor(
        &self,
        target: &DeviceId,
        travel_edge: Edge,
        cursor_frac_override: Option<f32>,
    ) -> Option<(f32, f32)> {
        let (mx, my, mw, mh) = self.local_monitor_rect_at_cursor()?;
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
        let inset = 8.0_f32.min(mw * 0.25).min(mh * 0.25);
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

    fn enter_slide_screen(
        &mut self,
        target: DeviceId,
        edge: Edge,
        now_ms: u64,
        effects: &mut Vec<EngineEffect>,
    ) {
        if self
            .slide_stack
            .last()
            .is_some_and(|(id, e)| *id == target && *e == edge)
        {
            self.clear_edge_approach(effects);
            return;
        }

        // If coming from a Physical remote peer, release remote focus and local cursor lock first.
        if self.focus.is_remote()
            && let Some(local) = self.layout.get(&self.local_device)
        {
            let (cx, cy) = local.primary_center();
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

        if !self.slide_stack.is_empty() {
            self.exit_all_slides(false, effects);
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

        let cursor_frac = self.local_cursor_edge_fraction(edge);
        let entry_display_index = self
            .layout
            .get(&target)
            .map_or(0, |placed| select_entry_monitor_index(placed.monitors(), edge, cursor_frac));

        if let Some((wx, wy)) = self.compute_slide_entry_cursor(&target, edge, None) {
            self.cursor_x_px = wx;
            self.cursor_y_px = wy;
        }

        self.slide_stack.push((target.clone(), edge));
        self.pending_edge_crossing = None;
        self.clear_edge_approach(effects);
        effects.push(EngineEffect::SlideFocusEntered {
            target,
            edge,
            travel_edge: edge,
            entry_display_index,
            has_chained_parent: false,
        });
    }

    #[allow(clippy::too_many_lines)]
    fn handle_slide_cross_outer_edge(
        &mut self,
        push_edge: Edge,
        display_index: u32,
        cursor_frac: f32,
        now_ms: u64,
        effects: &mut Vec<EngineEffect>,
    ) {
        let Some((cur_target, cur_dock_edge)) = self.slide_stack.last().cloned() else {
            return;
        };
        let frac = if cursor_frac.is_finite() {
            cursor_frac.clamp(0.0, 1.0)
        } else {
            0.5
        };

        // Case 1: Pushing the return edge steps back along the slide stack (Win2 -> Win1 -> Local).
        if push_edge == cur_dock_edge.opposite() {
            let _ = self.slide_stack.pop();
            if self.remote_window_target.as_ref() == Some(&cur_target)
                || self.remote_window_kb_capture
                || self.remote_window_relative_lock
            {
                self.release_remote_window_control(effects);
            }
            if let Some((parent_target, parent_dock_edge)) = self.slide_stack.last().cloned()
                && self.is_peer_connected(&parent_target)
            {
                effects.push(EngineEffect::SlideFocusExited {
                    target: cur_target,
                    edge: cur_dock_edge,
                    warp_px: None,
                });
                if let Some(peer) = self.peers.get_mut(&parent_target)
                    && peer.idle_timeout_ms.is_some()
                {
                    peer.last_heartbeat_ms = now_ms;
                }
                let entry_display_index = self.layout.get(&parent_target).map_or(0, |placed| {
                    select_entry_monitor_index(placed.monitors(), push_edge, frac)
                });
                if let Some((wx, wy)) =
                    self.compute_slide_entry_cursor(&parent_target, push_edge, Some(frac))
                {
                    self.cursor_x_px = wx;
                    self.cursor_y_px = wy;
                }
                self.resistance.record_manual_cross_edge(push_edge, now_ms);
                effects.push(EngineEffect::SlideFocusEntered {
                    target: parent_target,
                    edge: parent_dock_edge,
                    travel_edge: push_edge,
                    entry_display_index,
                    has_chained_parent: self.slide_stack.len() > 1,
                });
                return;
            }

            // Stack is empty (or parent disconnected): return cleanly to local host.
            self.slide_stack.clear();
            let warp_px = self.compute_slide_exit_cursor(&cur_target, cur_dock_edge);
            if let Some((wx, wy)) = warp_px {
                self.cursor_x_px = wx;
                self.cursor_y_px = wy;
            }
            self.resistance.record_manual_cross_edge(push_edge, now_ms);
            effects.push(EngineEffect::SlideFocusExited {
                target: cur_target,
                edge: cur_dock_edge,
                warp_px,
            });
            return;
        }

        // Case 2: Pushing another outer edge checks for a chained adjacent `SlideScreen` peer
        // in the 2D Desk Space topology (e.g. `[Win2] <-> [Win1] <-> [MacBook]`).
        let Some(cur_placed) = self.layout.get(&cur_target) else {
            return;
        };
        let (px, py) = monitor_edge_to_desktop_px(
            cur_placed.monitors(),
            cur_placed.info.display,
            display_index as usize,
            push_edge,
            frac,
        );
        let eligible = |id: &DeviceId| {
            *id != self.local_device
                && self.is_peer_connected(id)
                && self.peer_crossing_mode(id) == CrossingMode::SlideScreen
                && !self.slide_stack.iter().any(|(sid, _)| sid == id)
        };
        let crossing = self
            .layout
            .find_crossing(&cur_target, push_edge, px, py)
            .filter(|m| eligible(&m.target_device))
            .or_else(|| {
                self.layout
                    .find_slide_edge_fallback(&cur_target, push_edge, px, py, eligible)
            });
        let Some(crossing) = crossing else {
            return;
        };
        let next_target = crossing.target_device;
        if self.remote_window_target.as_ref() == Some(&cur_target)
            || self.remote_window_kb_capture
            || self.remote_window_relative_lock
        {
            self.release_remote_window_control(effects);
        }
        effects.push(EngineEffect::SlideFocusExited {
            target: cur_target,
            edge: cur_dock_edge,
            warp_px: None,
        });
        if let Some(peer) = self.peers.get_mut(&next_target)
            && peer.idle_timeout_ms.is_some()
        {
            peer.last_heartbeat_ms = now_ms;
        }
        let entry_display_index = self.layout.get(&next_target).map_or(0, |placed| {
            select_entry_monitor_index(placed.monitors(), push_edge, frac)
        });
        if let Some((wx, wy)) =
            self.compute_slide_entry_cursor(&next_target, push_edge, Some(frac))
        {
            self.cursor_x_px = wx;
            self.cursor_y_px = wy;
        }
        self.slide_stack.push((next_target.clone(), push_edge));
        self.resistance.record_manual_cross_edge(push_edge, now_ms);
        effects.push(EngineEffect::SlideFocusEntered {
            target: next_target,
            edge: push_edge,
            travel_edge: push_edge,
            entry_display_index,
            has_chained_parent: self.slide_stack.len() > 1,
        });
    }

    /// Computes the seamless return coordinate on the local monitor when exiting a full-screen
    /// desktop `SlideScreen` via its return edge (`edge.opposite()`):
    /// - Entering a left-side desktop peer warped the local cursor to the right edge (`edge.opposite()`).
    /// - Returning rightward across the remote desktop's right edge corresponds spatially to entering
    ///   the local monitor from `edge` (the left edge), so we warp just inside `edge` (`32 px` inset).
    /// - This keeps cursor motion physically continuous AND prevents immediately crossing into an
    ///   adjacent peer docked on `edge.opposite()` in 3+ device layouts (`Left <-> Local <-> Right`).
    /// - Returns `None` for compact `PhoneDrawer` peers (which never warp to `edge.opposite()`) or
    ///   when exiting away from the return edge (e.g. HUD button or `Esc × 2` in the middle of the screen).
    fn compute_slide_exit_cursor(&self, target: &DeviceId, edge: Edge) -> Option<(f32, f32)> {
        let is_phone_drawer = self
            .layout
            .get(target)
            .is_some_and(|n| matches!(n.info.platform, Platform::Android | Platform::Ios));
        if is_phone_drawer {
            return None;
        }
        let local = self.layout.get(&self.local_device)?;
        let display = local.info.display;
        let (mx, my, mw, mh) = if let Some(m) = local
            .monitors()
            .iter()
            .find(|m| {
                self.cursor_x_px >= m.x as f32
                    && self.cursor_x_px < (m.x + m.width) as f32
                    && self.cursor_y_px >= m.y as f32
                    && self.cursor_y_px < (m.y + m.height) as f32
            })
            .or_else(|| local.monitors().first())
        {
            (m.x as f32, m.y as f32, m.width as f32, m.height as f32)
        } else {
            (0.0, 0.0, display.pixel_width as f32, display.pixel_height as f32)
        };
        if mw <= 1.0 || mh <= 1.0 {
            return None;
        }
        let max_x = (mx + mw - 1.0).max(mx);
        let max_y = (my + mh - 1.0).max(my);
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

    fn exit_all_slides(
        &mut self,
        warp_from_return_edge: bool,
        effects: &mut Vec<EngineEffect>,
    ) {
        let Some((target, edge)) = self.slide_stack.pop() else {
            return;
        };
        let root_edge = self
            .slide_stack
            .first()
            .map_or(edge, |(_, e)| *e);
        self.slide_stack.clear();
        if self.remote_window_target.as_ref() == Some(&target)
            || self.remote_window_kb_capture
            || self.remote_window_relative_lock
        {
            self.release_remote_window_control(effects);
        }
        let warp_px = if warp_from_return_edge {
            self.compute_slide_exit_cursor(&target, root_edge)
        } else {
            None
        };
        if let Some((wx, wy)) = warp_px {
            self.cursor_x_px = wx;
            self.cursor_y_px = wy;
        }
        effects.push(EngineEffect::SlideFocusExited {
            target,
            edge,
            warp_px,
        });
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
                if self
                    .active_approach
                    .as_ref()
                    .is_some_and(|(id, _)| *id == device)
                {
                    self.clear_edge_approach(effects);
                }
                if self
                    .slide_stack
                    .last()
                    .is_some_and(|(id, _)| *id == device)
                {
                    self.exit_all_slides(false, effects);
                } else {
                    self.slide_stack.retain(|(id, _)| *id != device);
                }
            }
            CrossingMode::SlideScreen => {
                self.crossing_modes.insert(device, mode);
            }
        }
    }

    fn update_edge_approach(
        &mut self,
        target: DeviceId,
        edge: Edge,
        progress: f32,
        effects: &mut Vec<EngineEffect>,
    ) {
        if let Some((ref prev_target, prev_edge)) = self.active_approach
            && (prev_target != &target || prev_edge != edge)
        {
            let prev_target = prev_target.clone();
            effects.push(EngineEffect::EdgeApproach {
                target: prev_target,
                edge: prev_edge,
                progress: 0.0,
            });
        }
        let clamped = progress.clamp(0.0, 1.0);
        self.active_approach = Some((target.clone(), edge));
        self.active_approach_progress = clamped;
        effects.push(EngineEffect::EdgeApproach {
            target,
            edge,
            progress: clamped,
        });
    }

    fn clear_edge_approach(&mut self, effects: &mut Vec<EngineEffect>) {
        self.active_approach_progress = 0.0;
        if let Some((target, edge)) = self.active_approach.take() {
            effects.push(EngineEffect::EdgeApproach {
                target,
                edge,
                progress: 0.0,
            });
        }
    }

    /// Returns the local display edge along which `target` shares a crossable physical seam.
    fn seam_edge_between_local(&self, target: &DeviceId) -> Option<Edge> {
        let local = self.layout.get(&self.local_device)?;
        let peer = self.layout.get(target)?;
        if !peer.info.role.accepts_edge_crossing()
            || self.layout.is_blocked(&self.local_device)
            || self.layout.is_blocked(target)
        {
            return None;
        }
        let vert_overlap =
            local.bottom_mm().min(peer.bottom_mm()) - local.top_mm().max(peer.top_mm());
        let horiz_overlap =
            local.right_mm().min(peer.right_mm()) - local.left_mm().max(peer.left_mm());

        let candidates = [
            (
                Edge::Right,
                (peer.left_mm() - local.right_mm()).abs(),
                vert_overlap >= -SEAM_EPSILON_MM,
            ),
            (
                Edge::Left,
                (local.left_mm() - peer.right_mm()).abs(),
                vert_overlap >= -SEAM_EPSILON_MM,
            ),
            (
                Edge::Bottom,
                (peer.top_mm() - local.bottom_mm()).abs(),
                horiz_overlap >= -SEAM_EPSILON_MM,
            ),
            (
                Edge::Top,
                (local.top_mm() - peer.bottom_mm()).abs(),
                horiz_overlap >= -SEAM_EPSILON_MM,
            ),
        ];

        candidates
            .into_iter()
            .filter(|&(_, gap, span_ok)| span_ok && gap <= SEAM_EPSILON_MM)
            .min_by(|a, b| a.1.total_cmp(&b.1))
            .map(|(edge, _, _)| edge)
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
        *target != self.local_device
            && !self.focus.is_remote()
            && self.is_peer_connected(target)
            && !self.layout.is_asleep(target)
            && !self.layout.is_blocked(target)
            && !self.layout.is_blocked(&self.local_device)
            && self.layout.get(target).is_some()
    }

    fn clamp_remote_coords(&self, target: &DeviceId, x_px: f32, y_px: f32) -> Option<(f32, f32)> {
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
                let _ = self.release_remote_window_keys(&next, effects);
                self.last_escape_down_ms = None;
                if self.remote_window_relative_lock {
                    self.remote_window_relative_lock = false;
                    effects.push(EngineEffect::ReleaseLocalInput {
                        warp_x_px: self.cursor_x_px,
                        warp_y_px: self.cursor_y_px,
                    });
                }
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

    fn check_emergency_escape_key(&mut self, code: KeyCode, state: KeyState, now_ms: u64) -> bool {
        if (!self.focus.is_remote()
            && !self.remote_window_kb_capture
            && self.slide_stack.is_empty())
            || state != KeyState::Down
        {
            return false;
        }

        // Hard combo: Ctrl + Alt + Shift + Backspace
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
            return true;
        }

        // Quick panic double-tap Escape within configured window
        if code == KeyCode::Escape {
            if let Some(prev) = self.last_escape_down_ms
                && now_ms.saturating_sub(prev) <= self.config.escape_double_tap_ms
            {
                self.last_escape_down_ms = None;
                return true;
            }
            self.last_escape_down_ms = Some(now_ms);
        } else {
            self.last_escape_down_ms = None;
        }

        false
    }

    fn is_peer_connected(&self, id: &DeviceId) -> bool {
        *id == self.local_device || self.peers.get(id).is_some_and(|p| p.connected)
    }

    fn is_bypass_modifier_held(&self) -> bool {
        self.resistance
            .config()
            .bypass_modifier
            .is_some_and(|m| self.physical_held_keys.contains(&m))
    }
}

#[allow(clippy::too_many_arguments)]
fn detect_edge_push(
    x_px: f32,
    y_px: f32,
    dx_px: f32,
    dy_px: f32,
    max_x: f32,
    max_y: f32,
    px_per_mm_x: f32,
    px_per_mm_y: f32,
) -> Option<(Edge, f32)> {
    const EDGE_BAND_PX: f32 = 1.0;
    // Windows WH_MOUSE_LL clamps `pt` to the display boundary once the cursor hits an edge,
    // causing continued outward pushes to report `dx == 0` (or `dy == 0`) while `WM_MOUSEMOVE`
    // keeps firing with minor natural hand drift along the perpendicular axis.
    // - Within `CLAMPED_ORTHO_PUSH_PX` (<= 3px), count a gentle 1px outward push.
    // - Within `CLAMPED_ORTHO_HOLD_PX` (<= 12px), maintain dwell (`0.0` push_mm) instead of
    //   resetting the dwell timer on slight diagonal hand motion at high DPI.
    const CLAMPED_ORTHO_PUSH_PX: f32 = 3.0;
    const CLAMPED_ORTHO_HOLD_PX: f32 = 12.0;

    if x_px >= max_x - EDGE_BAND_PX
        && (dx_px > 0.0 || (dx_px == 0.0 && dy_px.abs() <= CLAMPED_ORTHO_HOLD_PX))
    {
        let push_px = if dx_px > 0.0 {
            dx_px
        } else if dy_px.abs() <= CLAMPED_ORTHO_PUSH_PX {
            1.0
        } else {
            0.0
        };
        Some((Edge::Right, push_px / px_per_mm_x))
    } else if x_px <= EDGE_BAND_PX
        && (dx_px < 0.0 || (dx_px == 0.0 && dy_px.abs() <= CLAMPED_ORTHO_HOLD_PX))
    {
        let push_px = if dx_px < 0.0 {
            -dx_px
        } else if dy_px.abs() <= CLAMPED_ORTHO_PUSH_PX {
            1.0
        } else {
            0.0
        };
        Some((Edge::Left, push_px / px_per_mm_x))
    } else if y_px >= max_y - EDGE_BAND_PX
        && (dy_px > 0.0 || (dy_px == 0.0 && dx_px.abs() <= CLAMPED_ORTHO_HOLD_PX))
    {
        let push_px = if dy_px > 0.0 {
            dy_px
        } else if dx_px.abs() <= CLAMPED_ORTHO_PUSH_PX {
            1.0
        } else {
            0.0
        };
        Some((Edge::Bottom, push_px / px_per_mm_y))
    } else if y_px <= EDGE_BAND_PX
        && (dy_px < 0.0 || (dy_px == 0.0 && dx_px.abs() <= CLAMPED_ORTHO_HOLD_PX))
    {
        let push_px = if dy_px < 0.0 {
            -dy_px
        } else if dx_px.abs() <= CLAMPED_ORTHO_PUSH_PX {
            1.0
        } else {
            0.0
        };
        Some((Edge::Top, push_px / px_per_mm_y))
    } else {
        None
    }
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
                EngineEffect::EdgeApproach { target, edge: Edge::Right, progress }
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
        engine.enter_slide_screen(remote.id.clone(), Edge::Left, 1_000, &mut Vec::new());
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
        engine.enter_slide_screen(windows.id.clone(), Edge::Left, 1_100, &mut enter_effects);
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
        engine.enter_slide_screen(windows.id.clone(), Edge::Left, 3_000, &mut Vec::new());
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
            }),
            "sliding Left into dual-monitor Win1 must enter rightmost monitor (1): {enter_win1:?}"
        );
        assert_eq!(engine.slide_stack_depth(), 1);

        // 2. After crossing internally inside Win1 to its leftmost monitor (display_index = 0),
        //    pushing Win1's outer Left edge chains directly into Win2's rightmost monitor (1)!
        let chain_win2 = engine.handle(EngineInput::SlideCrossOuterEdge {
            edge: Edge::Left,
            display_index: 0,
            cursor_frac: 0.5,
            now_ms: 2_000,
        });
        assert!(chain_win2.iter().any(|e| matches!(
            e,
            EngineEffect::SlideFocusExited { target, edge: Edge::Left, warp_px: None }
                if *target == win1.id
        )));
        assert!(chain_win2.contains(&EngineEffect::SlideFocusEntered {
            target: win2.id.clone(),
            edge: Edge::Left,
            travel_edge: Edge::Left,
            entry_display_index: 1,
            has_chained_parent: true,
        }));
        assert_eq!(engine.slide_stack_depth(), 2);
        assert!(engine.cursor_px().0 > 1900.0, "chained Left entry warps cursor to right edge");

        // 3. Pushing Win2's outer Right return edge steps back to Win1 (NOT skipping to MacBook!),
        //    entering Win1's LEFTMOST monitor (0) with travel_edge = Edge::Right and cursor at Left edge!
        let step_back_win1 = engine.handle(EngineInput::SlideCrossOuterEdge {
            edge: Edge::Right,
            display_index: 1,
            cursor_frac: 0.5,
            now_ms: 3_000,
        });
        assert!(step_back_win1.iter().any(|e| matches!(
            e,
            EngineEffect::SlideFocusExited { target, edge: Edge::Left, warp_px: None }
                if *target == win2.id
        )));
        assert!(step_back_win1.contains(&EngineEffect::SlideFocusEntered {
            target: win1.id.clone(),
            edge: Edge::Left,
            travel_edge: Edge::Right,
            entry_display_index: 0,
            has_chained_parent: false,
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
            edge: Edge::Right,
            display_index: 1,
            cursor_frac: 0.5,
            now_ms: 4_100,
        });
        assert!(back_local.iter().any(|e| matches!(
            e,
            EngineEffect::SlideFocusExited { target, edge: Edge::Left, warp_px: Some((wx, _)) }
                if *target == win1.id && (16.0..=64.0).contains(wx)
        )));
        assert_eq!(engine.slide_stack_depth(), 0);
        assert!(engine.active_slide().is_none());
    }
}
