//! Lock-free/low-contention USP frame slot and low-latency remote input controller for mobile.

use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
};

use tokio::sync::mpsc;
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

/// Routes 60–120 Hz mobile/tablet pointer, scroll, button, key, and hotkey events directly to
/// `DeskHubRuntime` without JSON roundtrip overhead while guaranteeing zero stuck keys.
pub(crate) struct FastInputController {
    hub: DeskHubClient,
    platform_events_tx: mpsc::UnboundedSender<PlatformEvent>,
    routes: Mutex<HashMap<String, FastRouteInfo>>,
    state: Mutex<ActiveInputState>,
}

impl FastInputController {
    pub(crate) fn new(
        hub: DeskHubClient,
        platform_events_tx: mpsc::UnboundedSender<PlatformEvent>,
    ) -> Self {
        Self {
            hub,
            platform_events_tx,
            routes: Mutex::new(HashMap::new()),
            state: Mutex::new(ActiveInputState::default()),
        }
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

    fn release_held_locked(&self, state: &mut ActiveInputState) {
        let now = now_ms();
        let keys: Vec<KeyCode> = std::mem::take(&mut state.held_keys);
        for code in keys {
            let _ = self.platform_events_tx.send(PlatformEvent::Key {
                code,
                state: KeyState::Up,
                now_ms: now,
            });
        }
        let buttons: Vec<(MouseButton, f32, f32)> = std::mem::take(&mut state.held_buttons);
        if let Some(target_id) = state.target_id.clone() {
            let client = self.hub.clone().for_connection(target_id.clone(), state.generation);
            for (button, x_px, y_px) in buttons {
                let _ = client.remote_window_mouse_button(
                    target_id.clone(),
                    x_px,
                    y_px,
                    button,
                    ButtonState::Up,
                );
            }
        }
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
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let switching_target = state.route.as_deref() != route;
        let disabling_keyboard = state.keyboard_capture && !keyboard_capture;
        if switching_target {
            self.release_held_locked(&mut state);
        } else if disabling_keyboard {
            let now = now_ms();
            for code in state.held_keys.drain(..) {
                let _ = self.platform_events_tx.send(PlatformEvent::Key {
                    code,
                    state: KeyState::Up,
                    now_ms: now,
                });
            }
        }
        if let Some((route_key, info)) = target_info {
            self.hub
                .clone()
                .for_connection(info.id.clone(), info.generation)
                .set_remote_window_control(Some(info.id.clone()), keyboard_capture)?;
            state.route = Some(route_key);
            state.target_id = Some(info.id);
            state.generation = info.generation;
            state.keyboard_capture = keyboard_capture;
        } else {
            let _ = self.hub.set_remote_window_control(None, false);
            state.route = None;
            state.target_id = None;
            state.generation = 0;
            state.keyboard_capture = false;
        }
        Ok(())
    }

    pub(crate) fn release_all(&self) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        self.release_held_locked(&mut state);
        state.route = None;
        state.target_id = None;
        state.generation = 0;
        state.keyboard_capture = false;
        let _ = self.hub.set_remote_window_control(None, false);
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
        {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if state.route.as_deref() != Some(route) {
                self.release_held_locked(&mut state);
                let _ = self
                    .hub
                    .clone()
                    .for_connection(info.id.clone(), info.generation)
                    .set_remote_window_control(Some(info.id.clone()), false);
                state.route = Some(route.to_owned());
                state.target_id = Some(info.id.clone());
                state.generation = info.generation;
                state.keyboard_capture = false;
            }
            if down {
                if !state.held_buttons.iter().any(|(b, _, _)| *b == button) {
                    state.held_buttons.push((button, x_px, y_px));
                }
            } else {
                state.held_buttons.retain(|(b, _, _)| *b != button);
            }
        }
        self.hub
            .clone()
            .for_connection(info.id.clone(), info.generation)
            .remote_window_mouse_button(
                info.id,
                x_px,
                y_px,
                button,
                if down {
                    ButtonState::Down
                } else {
                    ButtonState::Up
                },
            )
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
        let should_emit = {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if state.route.as_deref() != Some(route) || !state.keyboard_capture {
                if !down {
                    // Never forward stray key-up events to an uncontrolled target.
                    state.held_keys.retain(|k| *k != code);
                    return Ok(());
                }
                if state.route.as_deref() != Some(route) {
                    self.release_held_locked(&mut state);
                }
                self.hub
                    .clone()
                    .for_connection(info.id.clone(), info.generation)
                    .set_remote_window_control(Some(info.id.clone()), true)?;
                state.route = Some(route.to_owned());
                state.target_id = Some(info.id.clone());
                state.generation = info.generation;
                state.keyboard_capture = true;
            }
            if down {
                if !state.held_keys.contains(&code) {
                    state.held_keys.push(code);
                }
                true
            } else {
                state.held_keys.retain(|k| *k != code);
                true
            }
        };
        if should_emit {
            self.platform_events_tx
                .send(PlatformEvent::Key {
                    code,
                    state: if down { KeyState::Down } else { KeyState::Up },
                    now_ms: now_ms(),
                })
                .map_err(|_| "hub input channel closed".to_owned())?;
        }
        Ok(())
    }

    pub(crate) fn send_hotkey(
        &self,
        route: &str,
        modifiers: Vec<KeyCode>,
        key: KeyCode,
    ) -> Result<(), String> {
        let info = self.resolve_route(route)?;
        self.hub
            .clone()
            .for_connection(info.id.clone(), info.generation)
            .remote_window_hotkey(info.id, modifiers, key)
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

/// Parses a USP stream mode string (`"sharp"` | `"video"` | `"hybrid"`).
pub fn parse_stream_mode(raw: Option<&str>) -> UspStreamMode {
    match raw.map_or("", str::trim) {
        "sharp" | "sharp_desktop" | "SharpDesktop" => UspStreamMode::SharpDesktop,
        "video" | "ultra_low_latency_video" | "UltraLowLatencyVideo" => {
            UspStreamMode::UltraLowLatencyVideo
        }
        _ => UspStreamMode::HybridAdaptive,
    }
}

/// Parses a canonical `KeyCode` name (matching `unbezel_proto::KeyCode` serde/debug names).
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
