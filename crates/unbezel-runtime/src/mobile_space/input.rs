//! Lock-free/low-contention USP frame slot and low-latency remote input controller for mobile.

use std::{collections::HashMap, sync::Arc};

use tokio::sync::mpsc;
use unbezel_core::{LockRank, OrderedMutex};
use unbezel_platform::PlatformEvent;
use unbezel_proto::{ButtonState, DeviceId, KeyCode, KeyState, MouseButton};

use crate::{DeskHubClient, UspStreamMode, personal::updates::now_ms};

/// Latest decoded RGBA8 frame from an active mobile USP live stream.
#[derive(Debug, Clone)]
pub struct LatestUspFrame {
    pub seq: u64,
    pub session_id: u64,
    pub route: String,
    pub frame_id: u32,
    pub width: u32,
    pub height: u32,
    pub logical_width: u32,
    pub logical_height: u32,
    pub display_index: u32,
    pub logical_origin_x: f32,
    pub logical_origin_y: f32,
    pub rgba: Arc<[u8]>,
}

/// Latest decoupled hardware cursor update from an active USP stream.
#[derive(Debug, Clone, Copy, Default)]
pub struct LatestUspCursor {
    pub session_id: u64,
    pub x: i32,
    pub y: i32,
    pub visible: bool,
}

/// Lightweight host notification fired directly when a new binary USP frame lands in the slot.
pub type UspFrameCallback = Arc<dyn Fn(&LatestUspFrame) + Send + Sync>;

#[derive(Debug, Clone)]
pub(crate) struct FastRouteInfo {
    pub id: DeviceId,
    pub generation: u64,
    pub input: bool,
    pub logical_width: f32,
    pub logical_height: f32,
    pub logical_origin_x: f32,
    pub logical_origin_y: f32,
}

#[derive(Default)]
struct ActiveInputState {
    route: Option<String>,
    target_id: Option<DeviceId>,
    generation: u64,
    keyboard_capture: bool,
    held_keys: Vec<KeyCode>,
    held_buttons: Vec<(MouseButton, f32, f32)>,
}

type ReleasedMouseButton = (DeviceId, u64, MouseButton, f32, f32);
type ReleasedInputBatch = (Vec<KeyCode>, Vec<ReleasedMouseButton>);

enum OrderedInputOp {
    SetControl {
        target: Option<(DeviceId, u64)>,
        keyboard_capture: bool,
        release_keys: Vec<KeyCode>,
        release_buttons: Vec<ReleasedMouseButton>,
    },
    MouseButton {
        target: (DeviceId, u64),
        activate_control: bool,
        release_keys: Vec<KeyCode>,
        release_buttons: Vec<ReleasedMouseButton>,
        x_px: f32,
        y_px: f32,
        button: MouseButton,
        down: bool,
    },
    Key {
        target: (DeviceId, u64),
        activate_control: bool,
        release_keys: Vec<KeyCode>,
        release_buttons: Vec<ReleasedMouseButton>,
        code: KeyCode,
        down: bool,
        now_ms: u64,
    },
    Hotkey {
        target: (DeviceId, u64),
        release_keys: Vec<KeyCode>,
        modifiers: Vec<KeyCode>,
        key: KeyCode,
    },
    ReleaseAll {
        release_keys: Vec<KeyCode>,
        release_buttons: Vec<ReleasedMouseButton>,
    },
}

fn release_keys_and_buttons(
    hub: &DeskHubClient,
    platform_events_tx: &mpsc::UnboundedSender<PlatformEvent>,
    release_keys: Vec<KeyCode>,
    release_buttons: Vec<ReleasedMouseButton>,
    timestamp_ms: u64,
) {
    for code in release_keys {
        let _ = platform_events_tx.send(PlatformEvent::Key {
            code,
            state: KeyState::Up,
            now_ms: timestamp_ms,
        });
    }
    for (tid, generation, button, x_px, y_px) in release_buttons {
        let _ = hub
            .clone()
            .for_connection(tid.clone(), generation)
            .remote_window_mouse_button(tid, x_px, y_px, button, ButtonState::Up);
    }
}

async fn apply_set_control_op(
    worker_hub: &DeskHubClient,
    active_keyboard_target: &mut Option<(DeviceId, u64)>,
    target: Option<(DeviceId, u64)>,
    keyboard_capture: bool,
) {
    if let Some((tid, generation)) = target {
        let _ = worker_hub
            .clone()
            .for_connection(tid.clone(), generation)
            .set_remote_window_control(Some(tid.clone()), keyboard_capture);
        if keyboard_capture {
            // FIFO barrier on HubCommand channel so DeskEngine processes
            // SetRemoteWindowControl before any subsequent PlatformEvent::Key.
            let _ = worker_hub.usp_active_workers().await;
            *active_keyboard_target = Some((tid, generation));
        } else {
            *active_keyboard_target = None;
        }
    } else {
        let _ = worker_hub.set_remote_window_control(None, false);
        *active_keyboard_target = None;
    }
}

async fn apply_key_op(
    worker_hub: &DeskHubClient,
    platform_events_tx: &mpsc::UnboundedSender<PlatformEvent>,
    active_keyboard_target: &mut Option<(DeviceId, u64)>,
    target: (DeviceId, u64),
    activate_control: bool,
    key_event: (KeyCode, bool, u64),
) {
    let (tid, generation) = target;
    let (code, down, ts) = key_event;
    if activate_control
        || active_keyboard_target
            .as_ref()
            .is_none_or(|(id, g)| id != &tid || *g != generation)
    {
        let _ = worker_hub
            .clone()
            .for_connection(tid.clone(), generation)
            .set_remote_window_control(Some(tid.clone()), true);
        // FIFO barrier guarantees SetRemoteWindowControl has already updated
        // DeskEngine before PlatformEvent::Key enters platform_events_tx.
        let _ = worker_hub.usp_active_workers().await;
        *active_keyboard_target = Some((tid, generation));
    }
    let state = if down { KeyState::Down } else { KeyState::Up };
    let _ = platform_events_tx.send(PlatformEvent::Key {
        code,
        state,
        now_ms: ts,
    });
}

fn apply_mouse_button_op(
    worker_hub: &DeskHubClient,
    active_keyboard_target: &mut Option<(DeviceId, u64)>,
    target: (DeviceId, u64),
    activate_control: bool,
    mouse: (f32, f32, MouseButton, bool),
) {
    let (tid, generation) = target;
    let (x_px, y_px, button, down) = mouse;
    let client = worker_hub.clone().for_connection(tid.clone(), generation);
    if activate_control {
        let _ = client.set_remote_window_control(Some(tid.clone()), false);
        *active_keyboard_target = None;
    }
    let state = if down {
        ButtonState::Down
    } else {
        ButtonState::Up
    };
    let _ = client.remote_window_mouse_button(tid, x_px, y_px, button, state);
}

async fn process_ordered_input_op(
    worker_hub: &DeskHubClient,
    platform_events_tx: &mpsc::UnboundedSender<PlatformEvent>,
    active_keyboard_target: &mut Option<(DeviceId, u64)>,
    op: OrderedInputOp,
) {
    match op {
        OrderedInputOp::SetControl {
            target,
            keyboard_capture,
            release_keys,
            release_buttons,
        } => {
            release_keys_and_buttons(worker_hub, platform_events_tx, release_keys, release_buttons, now_ms());
            apply_set_control_op(worker_hub, active_keyboard_target, target, keyboard_capture).await;
        }
        OrderedInputOp::MouseButton {
            target,
            activate_control,
            release_keys,
            release_buttons,
            x_px,
            y_px,
            button,
            down,
        } => {
            release_keys_and_buttons(worker_hub, platform_events_tx, release_keys, release_buttons, now_ms());
            apply_mouse_button_op(worker_hub, active_keyboard_target, target, activate_control, (x_px, y_px, button, down));
        }
        OrderedInputOp::Key {
            target,
            activate_control,
            release_keys,
            release_buttons,
            code,
            down,
            now_ms: ts,
        } => {
            release_keys_and_buttons(worker_hub, platform_events_tx, release_keys, release_buttons, ts);
            apply_key_op(worker_hub, platform_events_tx, active_keyboard_target, target, activate_control, (code, down, ts)).await;
        }
        OrderedInputOp::Hotkey {
            target: (tid, generation),
            release_keys,
            modifiers,
            key,
        } => {
            release_keys_and_buttons(worker_hub, platform_events_tx, release_keys, Vec::new(), now_ms());
            let _ = worker_hub
                .clone()
                .for_connection(tid.clone(), generation)
                .remote_window_hotkey(tid, modifiers, key);
        }
        OrderedInputOp::ReleaseAll {
            release_keys,
            release_buttons,
        } => {
            release_keys_and_buttons(worker_hub, platform_events_tx, release_keys, release_buttons, now_ms());
            let _ = worker_hub.set_remote_window_control(None, false);
            *active_keyboard_target = None;
        }
    }
}

async fn run_ordered_input_worker(
    worker_hub: DeskHubClient,
    platform_events_tx: mpsc::UnboundedSender<PlatformEvent>,
    mut op_rx: mpsc::UnboundedReceiver<OrderedInputOp>,
) {
    let mut active_keyboard_target: Option<(DeviceId, u64)> = None;
    while let Some(op) = op_rx.recv().await {
        process_ordered_input_op(&worker_hub, &platform_events_tx, &mut active_keyboard_target, op).await;
    }
}

/// Routes 60–120 Hz mobile/tablet pointer, scroll, button, key, and hotkey events directly to
/// `DeskHubRuntime` without JSON roundtrip overhead while guaranteeing zero stuck keys and
/// strict ordering between `SetRemoteWindowControl` and `PlatformEvent::Key`.
pub(crate) struct FastInputController {
    hub: DeskHubClient,
    op_tx: mpsc::UnboundedSender<OrderedInputOp>,
    routes: OrderedMutex<HashMap<String, FastRouteInfo>>,
    state: OrderedMutex<ActiveInputState>,
}

impl FastInputController {
    pub(crate) fn new(
        hub: DeskHubClient,
        platform_events_tx: mpsc::UnboundedSender<PlatformEvent>,
    ) -> Self {
        let (op_tx, op_rx) = mpsc::unbounded_channel::<OrderedInputOp>();
        tokio::spawn(run_ordered_input_worker(
            hub.clone(),
            platform_events_tx,
            op_rx,
        ));
        Self {
            hub,
            op_tx,
            routes: OrderedMutex::new(
                HashMap::new(),
                LockRank::INPUT_ROUTES,
                "FastInputController::routes",
            ),
            state: OrderedMutex::new(
                ActiveInputState::default(),
                LockRank::INPUT_STATE,
                "FastInputController::state",
            ),
        }
    }

    pub(crate) fn is_controlling_peer(&self, device_id: &DeviceId) -> bool {
        let state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.target_id.as_ref() == Some(device_id)
    }

    pub(crate) fn sync_routes(&self, next_routes: HashMap<String, FastRouteInfo>) {
        let should_release = {
            let mut map = self
                .routes
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            // Preserve live frame geometry for routes that stayed connected.
            let mut merged = next_routes;
            for (k, info) in &mut merged {
                if let Some(prev) = map.get(k)
                    && prev.logical_width > 0.0
                    && prev.logical_height > 0.0
                {
                    info.logical_width = prev.logical_width;
                    info.logical_height = prev.logical_height;
                    info.logical_origin_x = prev.logical_origin_x;
                    info.logical_origin_y = prev.logical_origin_y;
                }
            }
            *map = merged;
            let state = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            state
                .route
                .as_ref()
                .is_some_and(|r| !map.get(r).is_some_and(|info| info.input))
        };
        if should_release {
            self.release_all();
        }
    }

    pub(crate) fn update_route_geometry(
        &self,
        route: &str,
        logical_width: f32,
        logical_height: f32,
        origin_x: f32,
        origin_y: f32,
    ) {
        if logical_width <= 0.0 || logical_height <= 0.0 {
            return;
        }
        let mut map = self
            .routes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(info) = map.get_mut(route) {
            info.logical_width = logical_width;
            info.logical_height = logical_height;
            info.logical_origin_x = origin_x;
            info.logical_origin_y = origin_y;
        }
    }

    fn resolve_route(&self, route: &str) -> Result<FastRouteInfo, String> {
        let map = self
            .routes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let info = map
            .get(route)
            .cloned()
            .ok_or_else(|| "目标已离线或已重新连接，请重新选择".to_owned())?;
        if !info.input {
            return Err("目标设备仅支持查看画面".to_owned());
        }
        Ok(info)
    }

    fn map_coords(info: &FastRouteInfo, nx: f32, ny: f32) -> (f32, f32) {
        let w = info.logical_width.max(1.0);
        let h = info.logical_height.max(1.0);
        let x = info.logical_origin_x + nx.clamp(0.0, 1.0) * w;
        let y = info.logical_origin_y + ny.clamp(0.0, 1.0) * h;
        (x, y)
    }

    fn take_held_locked(state: &mut ActiveInputState) -> ReleasedInputBatch {
        let keys = std::mem::take(&mut state.held_keys);
        let buttons = if let Some(target_id) = state.target_id.clone() {
            let generation = state.generation;
            std::mem::take(&mut state.held_buttons)
                .into_iter()
                .map(|(btn, x_px, y_px)| (target_id.clone(), generation, btn, x_px, y_px))
                .collect()
        } else {
            state.held_buttons.clear();
            Vec::new()
        };
        (keys, buttons)
    }

    pub(crate) fn set_remote_control(
        &self,
        route: Option<&str>,
        keyboard_capture: bool,
    ) -> Result<(), String> {
        let target_info = match route {
            Some(r) => Some((r.to_owned(), self.resolve_route(r)?)),
            None => None,
        };
        let op = {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let switching_target = state.route.as_deref() != route;
            let disabling_keyboard = state.keyboard_capture && !keyboard_capture;
            let (release_keys, release_buttons) = if switching_target {
                Self::take_held_locked(&mut state)
            } else if disabling_keyboard {
                (std::mem::take(&mut state.held_keys), Vec::new())
            } else {
                (Vec::new(), Vec::new())
            };
            let target = if let Some((route_key, info)) = target_info {
                let target_pair = (info.id.clone(), info.generation);
                state.route = Some(route_key);
                state.target_id = Some(info.id);
                state.generation = info.generation;
                state.keyboard_capture = keyboard_capture;
                Some(target_pair)
            } else {
                state.route = None;
                state.target_id = None;
                state.generation = 0;
                state.keyboard_capture = false;
                None
            };
            OrderedInputOp::SetControl {
                target,
                keyboard_capture,
                release_keys,
                release_buttons,
            }
        };
        self.op_tx
            .send(op)
            .map_err(|_| "hub input channel closed".to_owned())
    }

    pub(crate) fn release_all(&self) {
        let (release_keys, release_buttons) = {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let held = Self::take_held_locked(&mut state);
            state.route = None;
            state.target_id = None;
            state.generation = 0;
            state.keyboard_capture = false;
            held
        };
        let _ = self.op_tx.send(OrderedInputOp::ReleaseAll {
            release_keys,
            release_buttons,
        });
    }

    pub(crate) fn send_pointer_move(
        &self,
        route: &str,
        normalized_x: f32,
        normalized_y: f32,
    ) -> Result<(), String> {
        let info = self.resolve_route(route)?;
        let (x_px, y_px) = Self::map_coords(&info, normalized_x, normalized_y);
        self.hub
            .clone()
            .for_connection(info.id.clone(), info.generation)
            .remote_window_pointer_move(info.id, x_px, y_px)
    }

    pub(crate) fn send_mouse_button(
        &self,
        route: &str,
        normalized_x: f32,
        normalized_y: f32,
        button: MouseButton,
        down: bool,
    ) -> Result<(), String> {
        let info = self.resolve_route(route)?;
        let (x_px, y_px) = Self::map_coords(&info, normalized_x, normalized_y);
        let op = {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let mut activate_control = false;
            let (release_keys, release_buttons) = if state.route.as_deref() == Some(route) {
                (Vec::new(), Vec::new())
            } else {
                activate_control = true;
                let held = Self::take_held_locked(&mut state);
                state.route = Some(route.to_owned());
                state.target_id = Some(info.id.clone());
                state.generation = info.generation;
                state.keyboard_capture = false;
                held
            };
            if down {
                if !state.held_buttons.iter().any(|(b, _, _)| *b == button) {
                    state.held_buttons.push((button, x_px, y_px));
                }
            } else {
                state.held_buttons.retain(|(b, _, _)| *b != button);
            }
            OrderedInputOp::MouseButton {
                target: (info.id, info.generation),
                activate_control,
                release_keys,
                release_buttons,
                x_px,
                y_px,
                button,
                down,
            }
        };
        self.op_tx
            .send(op)
            .map_err(|_| "hub input channel closed".to_owned())
    }

    pub(crate) fn send_scroll(
        &self,
        route: &str,
        normalized_x: f32,
        normalized_y: f32,
        dx: f32,
        dy: f32,
    ) -> Result<(), String> {
        let info = self.resolve_route(route)?;
        let (x_px, y_px) = Self::map_coords(&info, normalized_x, normalized_y);
        self.hub
            .clone()
            .for_connection(info.id.clone(), info.generation)
            .remote_window_scroll(info.id, x_px, y_px, dx, dy)
    }

    pub(crate) fn send_key(&self, route: &str, code: KeyCode, down: bool) -> Result<(), String> {
        let info = self.resolve_route(route)?;
        let op = {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let mut activate_control = false;
            let mut release_keys = Vec::new();
            let mut release_buttons = Vec::new();
            if state.route.as_deref() != Some(route) || !state.keyboard_capture {
                if !down {
                    // Never forward stray key-up events to an uncontrolled target.
                    state.held_keys.retain(|k| *k != code);
                    return Ok(());
                }
                if state.route.as_deref() != Some(route) {
                    let held = Self::take_held_locked(&mut state);
                    release_keys = held.0;
                    release_buttons = held.1;
                }
                activate_control = true;
                state.route = Some(route.to_owned());
                state.target_id = Some(info.id.clone());
                state.generation = info.generation;
                state.keyboard_capture = true;
            }
            if down {
                if !state.held_keys.contains(&code) {
                    state.held_keys.push(code);
                }
            } else {
                state.held_keys.retain(|k| *k != code);
            }
            OrderedInputOp::Key {
                target: (info.id, info.generation),
                activate_control,
                release_keys,
                release_buttons,
                code,
                down,
                now_ms: now_ms(),
            }
        };
        self.op_tx
            .send(op)
            .map_err(|_| "hub input channel closed".to_owned())
    }

    pub(crate) fn send_hotkey(
        &self,
        route: &str,
        modifiers: Vec<KeyCode>,
        key: KeyCode,
    ) -> Result<(), String> {
        let info = self.resolve_route(route)?;
        // DeskEngine::handle_remote_window_hotkey releases all remote_window_held_keys; mirror
        // that cleanup in `held_keys` so sticky modifiers never desync.
        let release_keys = {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            std::mem::take(&mut state.held_keys)
        };
        self.op_tx
            .send(OrderedInputOp::Hotkey {
                target: (info.id, info.generation),
                release_keys,
                modifiers,
                key,
            })
            .map_err(|_| "hub input channel closed".to_owned())
    }

    #[cfg(test)]
    pub(crate) fn held_key_count(&self) -> usize {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .held_keys
            .len()
    }
}

/// Converts a compact integer mouse button code (`0=Left, 1=Right, 2=Middle, 3=Back, 4=Forward`).
pub const fn mouse_button_from_code(button: u8) -> MouseButton {
    match button {
        1 => MouseButton::Right,
        2 => MouseButton::Middle,
        3 => MouseButton::Back,
        4 => MouseButton::Forward,
        _ => MouseButton::Left,
    }
}

/// Returns whether this build has a native hardware video decoder usable by USP video modes.
pub fn mobile_has_hw_video_decoder() -> bool {
    unbezel_stream_hw::has_hardware_video_decoder(unbezel_stream_hw::VideoCodec::H264)
        || unbezel_stream_hw::has_hardware_video_decoder(unbezel_stream_hw::VideoCodec::Hevc)
}

/// Returns whether this mobile build supports live USP remote audio playback.
///
/// Android and iOS builds currently have no native `AudioRenderSink` (`NullAudioRenderSink` only).
pub const fn mobile_audio_playback_supported() -> bool {
    false
}

/// Coerces video-dependent USP modes to `SharpDesktop` whenever no hardware video decoder
/// is available, guaranteeing mobile live streaming never fails with `NoCommonCodec`.
pub const fn coerce_mobile_stream_mode_for_caps(
    requested: UspStreamMode,
    has_hw_video_decoder: bool,
) -> UspStreamMode {
    if has_hw_video_decoder {
        requested
    } else {
        UspStreamMode::SharpDesktop
    }
}

/// Parses a USP stream mode string (`"sharp"` | `"lossless"` | `"video"` | `"hybrid"`).
///
/// Defaults to [`UspStreamMode::SharpDesktop`] (`"sharp"`), which works with zero mobile
/// hardware video decoder at 60 fps crisp quality.
pub fn parse_stream_mode(raw: Option<&str>) -> UspStreamMode {
    match raw.map_or("", str::trim) {
        "" | "sharp" | "sharp_desktop" | "SharpDesktop" | "lossless" => {
            UspStreamMode::SharpDesktop
        }
        "video" | "ultra_low_latency_video" | "UltraLowLatencyVideo" => {
            UspStreamMode::UltraLowLatencyVideo
        }
        "hybrid" | "hybrid_adaptive" | "HybridAdaptive" => UspStreamMode::HybridAdaptive,
        _ => UspStreamMode::SharpDesktop,
    }
}

/// Canonical USB HID Page 0x07 usage IDs for standard US-ANSI punctuation keys.
pub(super) const HID_USAGE_MINUS: u32 = 0x2D;
pub(super) const HID_USAGE_EQUAL: u32 = 0x2E;
pub(super) const HID_USAGE_BRACKET_LEFT: u32 = 0x2F;
pub(super) const HID_USAGE_BRACKET_RIGHT: u32 = 0x30;
pub(super) const HID_USAGE_BACKSLASH: u32 = 0x31;
pub(super) const HID_USAGE_SEMICOLON: u32 = 0x33;
pub(super) const HID_USAGE_QUOTE: u32 = 0x34;
pub(super) const HID_USAGE_GRAVE: u32 = 0x35;
pub(super) const HID_USAGE_COMMA: u32 = 0x36;
pub(super) const HID_USAGE_PERIOD: u32 = 0x37;
pub(super) const HID_USAGE_SLASH: u32 = 0x38;

/// Formats a canonical [`KeyCode`] (including USB HID punctuation `Unknown` usages) into its
/// canonical W3C/Unbezel key name for mobile hosts.
pub fn key_code_to_canonical_name(code: KeyCode) -> String {
    match code {
        KeyCode::Unknown(HID_USAGE_MINUS) => "Minus".to_owned(),
        KeyCode::Unknown(HID_USAGE_EQUAL) => "Equal".to_owned(),
        KeyCode::Unknown(HID_USAGE_BRACKET_LEFT) => "BracketLeft".to_owned(),
        KeyCode::Unknown(HID_USAGE_BRACKET_RIGHT) => "BracketRight".to_owned(),
        KeyCode::Unknown(HID_USAGE_BACKSLASH) => "Backslash".to_owned(),
        KeyCode::Unknown(HID_USAGE_SEMICOLON) => "Semicolon".to_owned(),
        KeyCode::Unknown(HID_USAGE_QUOTE) => "Quote".to_owned(),
        KeyCode::Unknown(HID_USAGE_GRAVE) => "Grave".to_owned(),
        KeyCode::Unknown(HID_USAGE_COMMA) => "Comma".to_owned(),
        KeyCode::Unknown(HID_USAGE_PERIOD) => "Period".to_owned(),
        KeyCode::Unknown(HID_USAGE_SLASH) => "Slash".to_owned(),
        other => format!("{other:?}"),
    }
}

/// Parses a canonical `KeyCode` name (matching `unbezel_proto::KeyCode` serde/debug names
/// plus standard US-ANSI punctuation keys mapped to USB HID Page 0x07 `KeyCode::Unknown`).
pub fn parse_key_code(raw: &str) -> Option<KeyCode> {
    let trimmed = raw.trim();
    let code = match trimmed {
        "ControlLeft" | "Ctrl" | "Control" => KeyCode::ControlLeft,
        "ControlRight" => KeyCode::ControlRight,
        "MetaLeft" | "Meta" | "Cmd" | "Win" | "Command" => KeyCode::MetaLeft,
        "MetaRight" => KeyCode::MetaRight,
        "AltLeft" | "Alt" | "Option" => KeyCode::AltLeft,
        "AltRight" => KeyCode::AltRight,
        "ShiftLeft" | "Shift" => KeyCode::ShiftLeft,
        "ShiftRight" => KeyCode::ShiftRight,
        "Escape" | "Esc" => KeyCode::Escape,
        "Enter" | "Return" => KeyCode::Enter,
        "Tab" => KeyCode::Tab,
        "Backspace" => KeyCode::Backspace,
        "Space" => KeyCode::Space,
        "Delete" | "Del" => KeyCode::Delete,
        "Insert" => KeyCode::Insert,
        "Home" => KeyCode::Home,
        "End" => KeyCode::End,
        "PageUp" => KeyCode::PageUp,
        "PageDown" => KeyCode::PageDown,
        "ArrowUp" | "Up" => KeyCode::ArrowUp,
        "ArrowDown" | "Down" => KeyCode::ArrowDown,
        "ArrowLeft" | "Left" => KeyCode::ArrowLeft,
        "ArrowRight" | "Right" => KeyCode::ArrowRight,
        "CapsLock" => KeyCode::CapsLock,
        "ScrollLock" => KeyCode::ScrollLock,
        "Minus" => KeyCode::Unknown(HID_USAGE_MINUS),
        "Equal" | "Equals" => KeyCode::Unknown(HID_USAGE_EQUAL),
        "BracketLeft" => KeyCode::Unknown(HID_USAGE_BRACKET_LEFT),
        "BracketRight" => KeyCode::Unknown(HID_USAGE_BRACKET_RIGHT),
        "Backslash" => KeyCode::Unknown(HID_USAGE_BACKSLASH),
        "Semicolon" => KeyCode::Unknown(HID_USAGE_SEMICOLON),
        "Quote" | "Apostrophe" => KeyCode::Unknown(HID_USAGE_QUOTE),
        "Grave" | "Backquote" | "Backtick" => KeyCode::Unknown(HID_USAGE_GRAVE),
        "Comma" => KeyCode::Unknown(HID_USAGE_COMMA),
        "Period" => KeyCode::Unknown(HID_USAGE_PERIOD),
        "Slash" => KeyCode::Unknown(HID_USAGE_SLASH),
        "KeyA" => KeyCode::KeyA,
        "KeyB" => KeyCode::KeyB,
        "KeyC" => KeyCode::KeyC,
        "KeyD" => KeyCode::KeyD,
        "KeyE" => KeyCode::KeyE,
        "KeyF" => KeyCode::KeyF,
        "KeyG" => KeyCode::KeyG,
        "KeyH" => KeyCode::KeyH,
        "KeyI" => KeyCode::KeyI,
        "KeyJ" => KeyCode::KeyJ,
        "KeyK" => KeyCode::KeyK,
        "KeyL" => KeyCode::KeyL,
        "KeyM" => KeyCode::KeyM,
        "KeyN" => KeyCode::KeyN,
        "KeyO" => KeyCode::KeyO,
        "KeyP" => KeyCode::KeyP,
        "KeyQ" => KeyCode::KeyQ,
        "KeyR" => KeyCode::KeyR,
        "KeyS" => KeyCode::KeyS,
        "KeyT" => KeyCode::KeyT,
        "KeyU" => KeyCode::KeyU,
        "KeyV" => KeyCode::KeyV,
        "KeyW" => KeyCode::KeyW,
        "KeyX" => KeyCode::KeyX,
        "KeyY" => KeyCode::KeyY,
        "KeyZ" => KeyCode::KeyZ,
        "Digit0" => KeyCode::Digit0,
        "Digit1" => KeyCode::Digit1,
        "Digit2" => KeyCode::Digit2,
        "Digit3" => KeyCode::Digit3,
        "Digit4" => KeyCode::Digit4,
        "Digit5" => KeyCode::Digit5,
        "Digit6" => KeyCode::Digit6,
        "Digit7" => KeyCode::Digit7,
        "Digit8" => KeyCode::Digit8,
        "Digit9" => KeyCode::Digit9,
        "F1" => KeyCode::F1,
        "F2" => KeyCode::F2,
        "F3" => KeyCode::F3,
        "F4" => KeyCode::F4,
        "F5" => KeyCode::F5,
        "F6" => KeyCode::F6,
        "F7" => KeyCode::F7,
        "F8" => KeyCode::F8,
        "F9" => KeyCode::F9,
        "F10" => KeyCode::F10,
        "F11" => KeyCode::F11,
        "F12" => KeyCode::F12,
        other => {
            if let Some(num) = other
                .strip_prefix("Unknown(")
                .and_then(|s| s.strip_suffix(')'))
                .and_then(|s| s.parse::<u32>().ok())
            {
                KeyCode::Unknown(num)
            } else {
                serde_json::from_value::<KeyCode>(serde_json::Value::String(other.to_owned()))
                    .ok()?
            }
        }
    };
    Some(code)
}
