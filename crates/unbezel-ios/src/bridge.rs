//! iOS / iPadOS platform trait bridge emitting structured JSON events to Swift over C ABI.

#![allow(unsafe_code)]

use std::{
    collections::HashMap,
    ffi::{CString, c_char, c_void},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc,
    },
    time::Duration,
};

use serde_json::json;
use unbezel_platform::{
    ClipboardBackend, EdgeCatcher, HookLatencySnapshot, InputCapture, InputInjector,
    LocalClipboardMeta, PlatformBundle, PlatformError, PlatformEvent, ScreenCapture,
};
use unbezel_proto::{
    ButtonState, CapturedScreen, DisplaySpec, Edge, KeyCode, KeyState, MouseButton, PayloadOffer,
    ScreenCaptureRequest,
};

pub(crate) type UnbezelEventCallback =
    extern "C" fn(event_json: *const c_char, user_data: *mut c_void);

type ShotReplyTx = mpsc::SyncSender<Result<(u32, u32, Vec<u8>), String>>;

/// Shared iOS / iPadOS bridge implementing all `unbezel-platform` traits.
pub(crate) struct IosPlatformBridge {
    callback: Option<UnbezelEventCallback>,
    user_data: usize,
    display: DisplaySpec,
    locked: AtomicBool,
    cursor: Mutex<(f32, f32)>,
    held_keys: Mutex<Vec<KeyCode>>,
    held_buttons: Mutex<Vec<MouseButton>>,
    clipboard: Mutex<(u64, String)>,
    next_shot_id: AtomicU64,
    pending_shots: Mutex<HashMap<u64, ShotReplyTx>>,
}

impl std::fmt::Debug for IosPlatformBridge {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("IosPlatformBridge")
            .field("display", &self.display)
            .field("has_callback", &self.callback.is_some())
            .finish_non_exhaustive()
    }
}

impl IosPlatformBridge {
    pub(crate) fn new(
        callback: Option<UnbezelEventCallback>,
        user_data: usize,
        display: DisplaySpec,
    ) -> (Arc<Self>, PlatformBundle) {
        let (_tx, rx) = mpsc::sync_channel::<PlatformEvent>(256);
        let cx = (display.pixel_width as f32) * 0.5;
        let cy = (display.pixel_height as f32) * 0.5;
        let bridge = Arc::new(Self {
            callback,
            user_data,
            display,
            locked: AtomicBool::new(false),
            cursor: Mutex::new((cx, cy)),
            held_keys: Mutex::new(Vec::with_capacity(8)),
            held_buttons: Mutex::new(Vec::with_capacity(4)),
            clipboard: Mutex::new((0, String::new())),
            next_shot_id: AtomicU64::new(1),
            pending_shots: Mutex::new(HashMap::new()),
        });
        let bundle = PlatformBundle {
            capture: bridge.clone(),
            injector: bridge.clone(),
            clipboard: bridge.clone(),
            edge_catcher: bridge.clone(),
            screen_capture: bridge.clone(),
            events: rx,
        };
        (bridge, bundle)
    }

    pub(crate) fn emit_event(&self, payload: &serde_json::Value) {
        let Some(cb) = self.callback else {
            return;
        };
        let raw = payload.to_string();
        let sanitized = raw.replace('\0', "");
        let Ok(cstr) = CString::new(sanitized) else {
            return;
        };
        // SAFETY: `cb` was registered by the Swift host with matching `user_data` lifetime,
        // and `cstr` stays alive for the duration of the synchronous callback call.
        cb(cstr.as_ptr(), self.user_data as *mut c_void);
    }

    pub(crate) fn emit_log(&self, level: &str, message: &str) {
        self.emit_event(&json!({
            "type": "log",
            "level": level,
            "message": message,
        }));
    }

    pub(crate) fn emit_clipboard_write(
        &self,
        source: Option<&str>,
        offer_id: Option<u64>,
        text: &str,
        sensitive: bool,
        auto_sync: bool,
    ) {
        self.emit_event(&json!({
            "type": "clipboard_write",
            "source": source,
            "offer_id": offer_id,
            "text": text,
            "sensitive": sensitive,
            "auto_sync": auto_sync,
        }));
    }

    pub(crate) fn update_local_clipboard(&self, text: String) -> u64 {
        let mut guard = self.clipboard.lock().expect("clipboard lock");
        guard.0 = guard.0.saturating_add(1);
        guard.1 = text;
        guard.0
    }

    pub(crate) fn complete_screenshot(
        &self,
        request_id: u64,
        result: Result<(u32, u32, Vec<u8>), String>,
    ) {
        if let Some(tx) = self
            .pending_shots
            .lock()
            .expect("shots lock")
            .remove(&request_id)
        {
            let _ = tx.send(result);
        }
    }
}

impl InputCapture for IosPlatformBridge {
    fn set_capture_locked(&self, locked: bool) -> Result<(), PlatformError> {
        self.locked.store(locked, Ordering::Release);
        Ok(())
    }

    fn release_and_warp(&self, x_px: f32, y_px: f32) -> Result<(), PlatformError> {
        self.locked.store(false, Ordering::Release);
        *self.cursor.lock().expect("cursor lock") = (x_px, y_px);
        Ok(())
    }

    fn hook_latency_snapshot(&self) -> HookLatencySnapshot {
        HookLatencySnapshot::default()
    }
}

impl InputInjector for IosPlatformBridge {
    fn move_delta(&self, dx: f32, dy: f32) -> Result<(), PlatformError> {
        let max_x = (self.display.pixel_width.saturating_sub(1)) as f32;
        let max_y = (self.display.pixel_height.saturating_sub(1)) as f32;
        let mut guard = self.cursor.lock().expect("cursor lock");
        guard.0 = (guard.0 + dx).clamp(0.0, max_x);
        guard.1 = (guard.1 + dy).clamp(0.0, max_y);
        Ok(())
    }

    fn warp_absolute(&self, x_px: f32, y_px: f32) -> Result<(), PlatformError> {
        let max_x = (self.display.pixel_width.saturating_sub(1)) as f32;
        let max_y = (self.display.pixel_height.saturating_sub(1)) as f32;
        *self.cursor.lock().expect("cursor lock") =
            (x_px.clamp(0.0, max_x), y_px.clamp(0.0, max_y));
        Ok(())
    }

    fn scroll(&self, _dx: f32, _dy: f32) -> Result<(), PlatformError> {
        Ok(())
    }

    fn key(&self, code: KeyCode, state: KeyState) -> Result<(), PlatformError> {
        let mut guard = self.held_keys.lock().expect("keys lock");
        match state {
            KeyState::Down => {
                if !guard.contains(&code) {
                    guard.push(code);
                }
            }
            KeyState::Up => guard.retain(|k| *k != code),
        }
        Ok(())
    }

    fn mouse_button(&self, button: MouseButton, state: ButtonState) -> Result<(), PlatformError> {
        let mut guard = self.held_buttons.lock().expect("buttons lock");
        match state {
            ButtonState::Down => {
                if !guard.contains(&button) {
                    guard.push(button);
                }
            }
            ButtonState::Up => guard.retain(|b| *b != button),
        }
        Ok(())
    }

    fn type_text(&self, _text: &str) -> Result<(), PlatformError> {
        Err(PlatformError::Unsupported(
            "iOS sandbox does not allow system-wide keyboard injection".to_owned(),
        ))
    }

    fn release_all(&self) -> Result<(), PlatformError> {
        self.held_keys.lock().expect("keys lock").clear();
        self.held_buttons.lock().expect("buttons lock").clear();
        Ok(())
    }

    fn cursor_position(&self) -> (f32, f32) {
        *self.cursor.lock().expect("cursor lock")
    }

    fn held_keys(&self) -> Vec<KeyCode> {
        self.held_keys.lock().expect("keys lock").clone()
    }

    fn held_buttons(&self) -> Vec<MouseButton> {
        self.held_buttons.lock().expect("buttons lock").clone()
    }
}

impl ClipboardBackend for IosPlatformBridge {
    fn read_local_meta(&self) -> Result<Option<LocalClipboardMeta>, PlatformError> {
        let guard = self.clipboard.lock().expect("clipboard lock");
        if guard.0 == 0 || guard.1.is_empty() {
            return Ok(None);
        }
        Ok(Some(LocalClipboardMeta {
            sequence: guard.0,
            mime_types: vec!["text/plain".to_owned()],
            total_bytes: guard.1.len() as u64,
        }))
    }

    fn read_local_bytes(&self, mime_type: &str) -> Result<Vec<u8>, PlatformError> {
        if mime_type != "text/plain" {
            return Err(PlatformError::Clipboard(format!(
                "iOS clipboard bridge supports text/plain (got {mime_type})"
            )));
        }
        Ok(self
            .clipboard
            .lock()
            .expect("clipboard lock")
            .1
            .as_bytes()
            .to_vec())
    }

    fn advertise_remote_lazy(&self, _offer: &PayloadOffer) -> Result<(), PlatformError> {
        // Logged once via `RuntimeNotification::ClipboardOfferReceived`.
        Ok(())
    }

    fn write_local_bytes(&self, mime_type: &str, bytes: &[u8]) -> Result<(), PlatformError> {
        if mime_type != "text/plain" {
            return Err(PlatformError::Clipboard(format!(
                "iOS clipboard bridge supports text/plain (got {mime_type})"
            )));
        }
        let text = String::from_utf8_lossy(bytes).into_owned();
        self.write_local_text(&text, false)
    }

    fn write_local_text(&self, text: &str, sensitive: bool) -> Result<(), PlatformError> {
        let _ = self.update_local_clipboard(text.to_owned());
        self.emit_clipboard_write(None, None, text, sensitive, true);
        Ok(())
    }

    fn write_remote_clipboard(
        &self,
        source: &unbezel_proto::DeviceId,
        offer_id: unbezel_proto::PayloadId,
        mime_type: &str,
        bytes: &[u8],
        sensitive: bool,
        auto_sync: bool,
    ) -> Result<(), PlatformError> {
        if mime_type != "text/plain" {
            return Err(PlatformError::Clipboard(format!(
                "iOS clipboard bridge supports text/plain (got {mime_type})"
            )));
        }
        let text = String::from_utf8_lossy(bytes).into_owned();
        let _ = self.update_local_clipboard(text.clone());
        self.emit_clipboard_write(
            Some(source.as_str()),
            Some(offer_id.0),
            &text,
            sensitive,
            auto_sync,
        );
        Ok(())
    }
}

impl EdgeCatcher for IosPlatformBridge {
    fn set_active_edge(
        &self,
        _edge: Option<Edge>,
        _shelf_item_count: usize,
    ) -> Result<(), PlatformError> {
        Ok(())
    }
}

impl ScreenCapture for IosPlatformBridge {
    fn capture_screen(&self, req: &ScreenCaptureRequest) -> Result<CapturedScreen, PlatformError> {
        let internal_id = self.next_shot_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = mpsc::sync_channel(1);
        self.pending_shots
            .lock()
            .expect("shots lock")
            .insert(internal_id, tx);

        self.emit_event(&json!({
            "type": "screenshot_request",
            "request_id": internal_id,
            "max_width": req.max_width.unwrap_or(1080),
        }));

        let recv = rx.recv_timeout(Duration::from_secs(8));
        self.pending_shots
            .lock()
            .expect("shots lock")
            .remove(&internal_id);

        match recv {
            Ok(Ok((width, height, bytes))) => {
                let scale_factor = (width as f32) / (self.display.pixel_width.max(1) as f32);
                Ok(CapturedScreen {
                    request_id: req.request_id,
                    width,
                    height,
                    logical_width: self.display.pixel_width,
                    logical_height: self.display.pixel_height,
                    scale_factor,
                    mime_type: "image/png".to_owned(),
                    bytes,
                })
            }
            Ok(Err(err)) => Err(PlatformError::Os(err)),
            Err(_) => Err(PlatformError::Os(
                "iOS in-app screenshot timed out (keep Unbezel in foreground to capture)"
                    .to_owned(),
            )),
        }
    }
}
