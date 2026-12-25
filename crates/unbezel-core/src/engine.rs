use std::collections::BTreeMap;

use unbezel_proto::{
    ButtonState, ControlMessage, DatagramFrame, DeviceId, DeviceInfo, DisplaySpec, Edge, FileEntry,
    FocusReason, FocusState, KeyCode, KeyState, MouseButton, PayloadId, PayloadOffer, StreamRoute,
    modifier_mask_from_keys,
};

use crate::{
    clipboard::{ClipboardCoordinator, SpatialShelf},
    error::CoreError,
    keymap::{KeyTranslator, KeymapConfig},
    layout::{Alignment, PlacedDevice, SpaceLayout},
    resistance::{EdgeDecision, EdgeResistanceConfig, EdgeResistanceTracker},
};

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
}

/// Deterministic side effects emitted by [`DeskEngine::handle`] for the transport/OS shell.
#[derive(Debug, Clone, PartialEq)]
pub enum EngineEffect {
    CaptureLocalInput {
        lock_cursor: bool,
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
    focus: FocusState,
    cursor_x_px: f32,
    cursor_y_px: f32,
    datagram_seq: u32,
    resistance: EdgeResistanceTracker,
    keymap: KeyTranslator,
    physical_held_keys: SmallSortedSet<KeyCode>,
    remote_held_keys: SmallSortedSet<KeyCode>,
    remote_held_buttons: SmallSortedSet<MouseButton>,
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
            cursor_x_px: center_x,
            cursor_y_px: center_y,
            datagram_seq: 0,
            resistance,
            keymap,
            physical_held_keys: SmallSortedSet::with_capacity(16),
            remote_held_keys: SmallSortedSet::with_capacity(16),
            remote_held_buttons: SmallSortedSet::with_capacity(8),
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

    pub fn set_idle_timeout(&mut self, id: &DeviceId, timeout_ms: Option<u64>) {
        if let Some(peer) = self.peers.get_mut(id) {
            peer.idle_timeout_ms = timeout_ms;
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
            EngineInput::EmergencyEscape { now_ms } => {
                self.reclaim_local_focus(FocusReason::EmergencyEscape, now_ms, effects);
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
                let timeout = if **id == self.focus.active_device {
                    self.config.heartbeat_timeout_ms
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

        let Some(local) = self.layout.get(&self.local_device) else {
            return;
        };
        let display = local.info.display;
        let max_x = (display.pixel_width.saturating_sub(1)) as f32;
        let max_y = (display.pixel_height.saturating_sub(1)) as f32;
        self.cursor_x_px = x_px.clamp(0.0, max_x);
        self.cursor_y_px = y_px.clamp(0.0, max_y);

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
            return;
        };

        let Some(crossing) = self.layout.find_crossing(
            &self.local_device,
            edge,
            self.cursor_x_px,
            self.cursor_y_px,
        ) else {
            self.resistance.reset_push();
            return;
        };

        if !self.is_peer_connected(&crossing.target_device) {
            self.resistance.reset_push();
            return;
        }

        let fullscreen = self
            .peers
            .get(&self.local_device)
            .is_some_and(|p| p.fullscreen_active);
        let bypass_held = self.is_bypass_modifier_held();

        if self
            .resistance
            .evaluate(edge, push_mm, now_ms, fullscreen, bypass_held)
            == EdgeDecision::Cross
        {
            self.transition_focus(
                crossing.target_device,
                crossing.entry_x_px,
                crossing.entry_y_px,
                FocusReason::EdgeCross(edge),
                now_ms,
                effects,
            );
        }
    }

    fn handle_remote_pointer_delta(
        &mut self,
        dx_px: f32,
        dy_px: f32,
        now_ms: u64,
        effects: &mut Vec<EngineEffect>,
    ) {
        if !self.focus.is_remote() {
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
            let bypass_held = self.is_bypass_modifier_held();

            if self
                .resistance
                .evaluate(edge, push_mm, now_ms, fullscreen, bypass_held)
                == EdgeDecision::Cross
            {
                self.transition_focus(
                    crossing.target_device,
                    crossing.entry_x_px,
                    crossing.entry_y_px,
                    FocusReason::EdgeCross(edge),
                    now_ms,
                    effects,
                );
                return;
            }
        } else {
            self.resistance.reset_push();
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
            self.reclaim_local_focus(FocusReason::EmergencyEscape, now_ms, effects);
            return;
        }

        if !self.focus.is_remote() {
            return;
        }

        let target_id = self.focus.active_device.clone();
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

        match state {
            KeyState::Down => {
                self.remote_held_keys.insert(translated);
            }
            KeyState::Up => {
                self.remote_held_keys.remove(&translated);
            }
        }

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
                    mask: self.remote_modifier_mask(),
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
        if !self.focus.is_remote() {
            return;
        }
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
        self.resistance.record_manual_cross(now_ms);
        self.transition_focus(
            target.clone(),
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
        self.transition_focus(
            self.local_device.clone(),
            center_x,
            center_y,
            reason,
            now_ms,
            effects,
        );
    }

    fn transition_focus(
        &mut self,
        next_target: DeviceId,
        entry_x_px: f32,
        entry_y_px: f32,
        reason: FocusReason,
        now_ms: u64,
        effects: &mut Vec<EngineEffect>,
    ) {
        if self.focus.active_device == next_target {
            return;
        }

        let prev_target = self.focus.active_device.clone();
        let leaving_remote = prev_target != self.local_device;
        let entering_remote = next_target != self.local_device;
        // The last idle probe can be older than the entire active watchdog.
        // Give the first fast probe a full window, exactly once on entry.
        if entering_remote
            && let Some(peer) = self.peers.get_mut(&next_target)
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
            .get(&next_target)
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
                target: next_target,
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

    fn check_emergency_escape_key(&mut self, code: KeyCode, state: KeyState, now_ms: u64) -> bool {
        if !self.focus.is_remote() || state != KeyState::Down {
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
    // causing continued slow outward pushes to report `dx == 0` (or `dy == 0`) while `WM_MOUSEMOVE`
    // keeps firing. Treat active edge-pinned motion with negligible perpendicular movement as a
    // gentle outward push instead of resetting the dwell timer.
    const CLAMPED_ORTHO_TOLERANCE_PX: f32 = 2.0;

    if x_px >= max_x - EDGE_BAND_PX && (dx_px > 0.0 || (dx_px == 0.0 && dy_px.abs() <= CLAMPED_ORTHO_TOLERANCE_PX)) {
        let push_px = if dx_px > 0.0 { dx_px } else { 1.0 };
        Some((Edge::Right, push_px / px_per_mm_x))
    } else if x_px <= EDGE_BAND_PX && (dx_px < 0.0 || (dx_px == 0.0 && dy_px.abs() <= CLAMPED_ORTHO_TOLERANCE_PX)) {
        let push_px = if dx_px < 0.0 { -dx_px } else { 1.0 };
        Some((Edge::Left, push_px / px_per_mm_x))
    } else if y_px >= max_y - EDGE_BAND_PX && (dy_px > 0.0 || (dy_px == 0.0 && dx_px.abs() <= CLAMPED_ORTHO_TOLERANCE_PX)) {
        let push_px = if dy_px > 0.0 { dy_px } else { 1.0 };
        Some((Edge::Bottom, push_px / px_per_mm_y))
    } else if y_px <= EDGE_BAND_PX && (dy_px < 0.0 || (dy_px == 0.0 && dx_px.abs() <= CLAMPED_ORTHO_TOLERANCE_PX)) {
        let push_px = if dy_px < 0.0 { -dy_px } else { 1.0 };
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
}
