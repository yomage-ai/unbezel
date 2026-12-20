//! Android platform trait implementations bridged to Kotlin (`UnbezelBridge`) via JNI.

use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc,
    },
    time::Duration,
};

use jni::{
    JavaVM,
    objects::{GlobalRef, JValue},
};
use unbezel_platform::{
    ClipboardBackend, EdgeCatcher, HookLatencySnapshot, InputCapture, InputInjector,
    LocalClipboardMeta, PlatformBundle, PlatformError, PlatformEvent, ScreenCapture,
};
use unbezel_proto::{
    ButtonState, CapturedScreen, DisplaySpec, Edge, KeyCode, KeyState, MouseButton, PayloadOffer,
    ScreenCaptureRequest,
};

type ShotReplyTx = mpsc::SyncSender<Result<(u32, u32, Vec<u8>), String>>;

/// Shared Android OS bridge implementing all `unbezel-platform` traits.
pub(crate) struct AndroidPlatformBridge {
    jvm: JavaVM,
    callback: GlobalRef,
    display: DisplaySpec,
    locked: AtomicBool,
    cursor: Mutex<(f32, f32)>,
    held_keys: Mutex<Vec<KeyCode>>,
    held_buttons: Mutex<Vec<MouseButton>>,
    clipboard: Mutex<(u64, String)>,
    next_shot_id: AtomicU64,
    pending_shots: Mutex<HashMap<u64, ShotReplyTx>>,
}

impl std::fmt::Debug for AndroidPlatformBridge {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AndroidPlatformBridge")
            .field("display", &self.display)
            .finish_non_exhaustive()
    }
}

impl AndroidPlatformBridge {
    pub(crate) fn new(
        jvm: JavaVM,
        callback: GlobalRef,
        display: DisplaySpec,
    ) -> (Arc<Self>, PlatformBundle) {
        let (_tx, rx) = mpsc::sync_channel::<PlatformEvent>(256);
        let cx = (display.pixel_width as f32) * 0.5;
        let cy = (display.pixel_height as f32) * 0.5;
        let bridge = Arc::new(Self {
            jvm,
            callback,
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

    pub(crate) fn emit_state_json(&self, json: &str) {
        self.call_void_str("onStateJson", json);
    }

    pub(crate) fn emit_log(&self, level: &str, message: &str) {
        if let Ok(mut env) = self.jvm.attach_current_thread_permanently() {
            let _ = env.with_local_frame(8, |env| -> jni::errors::Result<()> {
                let j_lvl = env.new_string(level)?;
                let j_msg = env.new_string(message)?;
                let _ = env.call_method(
                    self.callback.as_obj(),
                    "onLog",
                    "(Ljava/lang/String;Ljava/lang/String;)V",
                    &[JValue::Object(&j_lvl), JValue::Object(&j_msg)],
                );
                clear_exc(env);
                Ok(())
            });
        }
    }

    fn call_void_str(&self, method: &str, arg: &str) {
        if let Ok(mut env) = self.jvm.attach_current_thread_permanently() {
            let _ = env.with_local_frame(8, |env| -> jni::errors::Result<()> {
                let j_arg = env.new_string(arg)?;
                let _ = env.call_method(
                    self.callback.as_obj(),
                    method,
                    "(Ljava/lang/String;)V",
                    &[JValue::Object(&j_arg)],
                );
                clear_exc(env);
                Ok(())
            });
        }
    }

    fn call_pointer_move(&self, x: f32, y: f32, visible: bool) {
        if let Ok(mut env) = self.jvm.attach_current_thread_permanently() {
            let _ = env.call_method(
                self.callback.as_obj(),
                "onPointerMove",
                "(FFZ)V",
                &[
                    JValue::Float(x),
                    JValue::Float(y),
                    JValue::Bool(u8::from(visible)),
                ],
            );
            clear_exc(&mut env);
        }
    }

    fn call_mouse_button(&self, x: f32, y: f32, button: MouseButton, down: bool) {
        let btn_code = match button {
            MouseButton::Left => 0,
            MouseButton::Right => 1,
            MouseButton::Middle => 2,
            MouseButton::Back => 3,
            MouseButton::Forward => 4,
        };
        if let Ok(mut env) = self.jvm.attach_current_thread_permanently() {
            let _ = env.call_method(
                self.callback.as_obj(),
                "onMouseButton",
                "(FFIZ)V",
                &[
                    JValue::Float(x),
                    JValue::Float(y),
                    JValue::Int(btn_code),
                    JValue::Bool(u8::from(down)),
                ],
            );
            clear_exc(&mut env);
        }
    }

    fn call_scroll(&self, x: f32, y: f32, dx: f32, dy: f32) {
        if let Ok(mut env) = self.jvm.attach_current_thread_permanently() {
            let _ = env.call_method(
                self.callback.as_obj(),
                "onScroll",
                "(FFFF)V",
                &[
                    JValue::Float(x),
                    JValue::Float(y),
                    JValue::Float(dx),
                    JValue::Float(dy),
                ],
            );
            clear_exc(&mut env);
        }
    }

    fn call_key(&self, code: KeyCode, down: bool) {
        let name = format!("{code:?}");
        if let Ok(mut env) = self.jvm.attach_current_thread_permanently() {
            let _ = env.with_local_frame(8, |env| -> jni::errors::Result<()> {
                let j_name = env.new_string(&name)?;
                let _ = env.call_method(
                    self.callback.as_obj(),
                    "onKey",
                    "(Ljava/lang/String;Z)V",
                    &[JValue::Object(&j_name), JValue::Bool(u8::from(down))],
                );
                clear_exc(env);
                Ok(())
            });
        }
    }

    fn call_clipboard_write(&self, text: &str, sensitive: bool, auto_sync: bool) {
        if let Ok(mut env) = self.jvm.attach_current_thread_permanently() {
            let _ = env.with_local_frame(8, |env| -> jni::errors::Result<()> {
                let j_text = env.new_string(text)?;
                let _ = env.call_method(
                    self.callback.as_obj(),
                    "onClipboardWrite",
                    "(Ljava/lang/String;ZZ)V",
                    &[
                        JValue::Object(&j_text),
                        JValue::Bool(u8::from(sensitive)),
                        JValue::Bool(u8::from(auto_sync)),
                    ],
                );
                clear_exc(env);
                Ok(())
            });
        }
    }

    fn call_focus_lost(&self) {
        if let Ok(mut env) = self.jvm.attach_current_thread_permanently() {
            let _ = env.call_method(self.callback.as_obj(), "onFocusLost", "()V", &[]);
            clear_exc(&mut env);
        }
    }

    fn call_screenshot_request(&self, request_id: u64, max_width: u32) {
        if let Ok(mut env) = self.jvm.attach_current_thread_permanently() {
            let _ = env.call_method(
                self.callback.as_obj(),
                "onScreenshotRequest",
                "(JI)V",
                &[
                    JValue::Long(request_id.cast_signed()),
                    JValue::Int(max_width.cast_signed()),
                ],
            );
            clear_exc(&mut env);
        }
    }
}

fn clear_exc(env: &mut jni::JNIEnv<'_>) {
    if env.exception_check().unwrap_or(false) {
        let _ = env.exception_clear();
    }
}

impl InputCapture for AndroidPlatformBridge {
    fn set_capture_locked(&self, locked: bool) -> Result<(), PlatformError> {
        self.locked.store(locked, Ordering::Release);
        Ok(())
    }

    fn release_and_warp(&self, x_px: f32, y_px: f32) -> Result<(), PlatformError> {
        self.locked.store(false, Ordering::Release);
        let mut guard = self.cursor.lock().expect("cursor lock");
        *guard = (x_px, y_px);
        Ok(())
    }

    fn hook_latency_snapshot(&self) -> HookLatencySnapshot {
        HookLatencySnapshot::default()
    }
}

impl InputInjector for AndroidPlatformBridge {
    fn move_delta(&self, dx: f32, dy: f32) -> Result<(), PlatformError> {
        let max_x = (self.display.pixel_width.saturating_sub(1)) as f32;
        let max_y = (self.display.pixel_height.saturating_sub(1)) as f32;
        let (nx, ny) = {
            let mut guard = self.cursor.lock().expect("cursor lock");
            guard.0 = (guard.0 + dx).clamp(0.0, max_x);
            guard.1 = (guard.1 + dy).clamp(0.0, max_y);
            *guard
        };
        self.call_pointer_move(nx, ny, true);
        Ok(())
    }

    fn warp_absolute(&self, x_px: f32, y_px: f32) -> Result<(), PlatformError> {
        let max_x = (self.display.pixel_width.saturating_sub(1)) as f32;
        let max_y = (self.display.pixel_height.saturating_sub(1)) as f32;
        let (nx, ny) = (x_px.clamp(0.0, max_x), y_px.clamp(0.0, max_y));
        *self.cursor.lock().expect("cursor lock") = (nx, ny);
        self.call_pointer_move(nx, ny, true);
        Ok(())
    }

    fn scroll(&self, dx: f32, dy: f32) -> Result<(), PlatformError> {
        let (x, y) = *self.cursor.lock().expect("cursor lock");
        self.call_scroll(x, y, dx, dy);
        Ok(())
    }

    fn key(&self, code: KeyCode, state: KeyState) -> Result<(), PlatformError> {
        {
            let mut guard = self.held_keys.lock().expect("keys lock");
            match state {
                KeyState::Down => {
                    if !guard.contains(&code) {
                        guard.push(code);
                    }
                }
                KeyState::Up => guard.retain(|k| *k != code),
            }
        }
        self.call_key(code, state == KeyState::Down);
        Ok(())
    }

    fn mouse_button(&self, button: MouseButton, state: ButtonState) -> Result<(), PlatformError> {
        let (x, y) = *self.cursor.lock().expect("cursor lock");
        {
            let mut guard = self.held_buttons.lock().expect("buttons lock");
            match state {
                ButtonState::Down => {
                    if !guard.contains(&button) {
                        guard.push(button);
                    }
                }
                ButtonState::Up => guard.retain(|b| *b != button),
            }
        }
        self.call_mouse_button(x, y, button, state == ButtonState::Down);
        Ok(())
    }

    fn type_text(&self, text: &str) -> Result<(), PlatformError> {
        self.call_void_str("onTypeText", text);
        Ok(())
    }

    fn release_all(&self) -> Result<(), PlatformError> {
        self.held_keys.lock().expect("keys lock").clear();
        self.held_buttons.lock().expect("buttons lock").clear();
        self.call_focus_lost();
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

impl ClipboardBackend for AndroidPlatformBridge {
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
                "Android clipboard bridge supports text/plain (got {mime_type})"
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

    fn advertise_remote_lazy(&self, offer: &PayloadOffer) -> Result<(), PlatformError> {
        self.emit_log(
            "info",
            &format!(
                "收到来自 {} 的剪贴板（{} B）",
                offer.source, offer.total_bytes
            ),
        );
        Ok(())
    }

    fn write_local_bytes(&self, mime_type: &str, bytes: &[u8]) -> Result<(), PlatformError> {
        if mime_type != "text/plain" {
            return Err(PlatformError::Clipboard(format!(
                "Android clipboard bridge supports text/plain (got {mime_type})"
            )));
        }
        let text = String::from_utf8_lossy(bytes).into_owned();
        self.write_local_text(&text, false)
    }

    fn write_local_text(&self, text: &str, sensitive: bool) -> Result<(), PlatformError> {
        let _ = self.update_local_clipboard(text.to_owned());
        self.call_clipboard_write(text, sensitive, true);
        Ok(())
    }

    fn write_remote_clipboard(
        &self,
        _source: &unbezel_proto::DeviceId,
        _offer_id: unbezel_proto::PayloadId,
        mime_type: &str,
        bytes: &[u8],
        sensitive: bool,
        auto_sync: bool,
    ) -> Result<(), PlatformError> {
        if mime_type != "text/plain" {
            return Err(PlatformError::Clipboard(format!(
                "Android clipboard bridge supports text/plain (got {mime_type})"
            )));
        }
        let text = String::from_utf8_lossy(bytes).into_owned();
        let _ = self.update_local_clipboard(text.clone());
        self.call_clipboard_write(&text, sensitive, auto_sync);
        Ok(())
    }
}

impl EdgeCatcher for AndroidPlatformBridge {
    fn set_active_edge(
        &self,
        _edge: Option<Edge>,
        _shelf_item_count: usize,
    ) -> Result<(), PlatformError> {
        Ok(())
    }
}

impl ScreenCapture for AndroidPlatformBridge {
    fn capture_screen(&self, req: &ScreenCaptureRequest) -> Result<CapturedScreen, PlatformError> {
        let internal_id = self.next_shot_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = mpsc::sync_channel(1);
        self.pending_shots
            .lock()
            .expect("shots lock")
            .insert(internal_id, tx);

        self.call_screenshot_request(internal_id, req.max_width.unwrap_or(1080));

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
                "Android screenshot timed out (enable Unbezel Accessibility Service on Android 11+)"
                    .to_owned(),
            )),
        }
    }
}
