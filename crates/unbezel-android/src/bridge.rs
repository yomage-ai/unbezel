//! Thin Android JNI callback sink implementing [`unbezel_mobile::MobileHostSink`].

use std::sync::{Mutex, OnceLock};

use jni::{
    JavaVM,
    objects::{GlobalRef, JValue},
};
use unbezel_mobile::MobileHostSink;
use unbezel_platform::{EncodedVideoStreamConfig, EncodedVideoStreamHandle, PlatformError};
use unbezel_proto::{KeyCode, MouseButton};

static ENHANCED_DAEMON_ENDPOINT: OnceLock<Mutex<Option<(String, String)>>> = OnceLock::new();

fn daemon_endpoint_cell() -> &'static Mutex<Option<(String, String)>> {
    ENHANCED_DAEMON_ENDPOINT.get_or_init(|| Mutex::new(None))
}

/// Updates (or clears when empty) the authenticated local abstract Unix socket endpoint for
/// Android's built-in `UnbezelShellDaemon` so Rust USP streaming connects directly with zero JNI
/// per frame.
pub(crate) fn set_enhanced_daemon_endpoint(socket_name: Option<String>, token: Option<String>) {
    if let Ok(mut guard) = daemon_endpoint_cell().lock() {
        *guard = match (socket_name, token) {
            (Some(s), Some(t)) if !s.trim().is_empty() && t.len() >= 16 => Some((s, t)),
            _ => None,
        };
    }
}

fn current_daemon_endpoint() -> Option<(String, String)> {
    daemon_endpoint_cell()
        .lock()
        .ok()
        .and_then(|guard| guard.clone())
}

/// JNI host sink forwarding shared mobile engine events to Kotlin (`UnbezelCallback`).
pub(crate) struct AndroidHostSink {
    jvm: JavaVM,
    callback: GlobalRef,
}

impl std::fmt::Debug for AndroidHostSink {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AndroidHostSink").finish_non_exhaustive()
    }
}

impl AndroidHostSink {
    pub(crate) fn new(jvm: JavaVM, callback: GlobalRef) -> Self {
        Self { jvm, callback }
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
}

impl MobileHostSink for AndroidHostSink {
    fn on_ui_event(&self, payload: &serde_json::Value) {
        self.call_void_str("onStateJson", &payload.to_string());
    }

    fn on_log(&self, level: &str, message: &str) {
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

    fn on_clipboard_write(
        &self,
        _source: Option<&str>,
        _offer_id: Option<u64>,
        text: &str,
        sensitive: bool,
        auto_sync: bool,
    ) {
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

    fn on_screenshot_request(&self, request_id: u64, max_width: u32) {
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

    fn on_pointer_move(&self, x_px: f32, y_px: f32, visible: bool) {
        if let Ok(mut env) = self.jvm.attach_current_thread_permanently() {
            let _ = env.call_method(
                self.callback.as_obj(),
                "onPointerMove",
                "(FFZ)V",
                &[
                    JValue::Float(x_px),
                    JValue::Float(y_px),
                    JValue::Bool(u8::from(visible)),
                ],
            );
            clear_exc(&mut env);
        }
    }

    fn on_mouse_button(&self, x_px: f32, y_px: f32, button: MouseButton, down: bool) {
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
                    JValue::Float(x_px),
                    JValue::Float(y_px),
                    JValue::Int(btn_code),
                    JValue::Bool(u8::from(down)),
                ],
            );
            clear_exc(&mut env);
        }
    }

    fn on_scroll(&self, x_px: f32, y_px: f32, dx: f32, dy: f32) {
        if let Ok(mut env) = self.jvm.attach_current_thread_permanently() {
            let _ = env.call_method(
                self.callback.as_obj(),
                "onScroll",
                "(FFFF)V",
                &[
                    JValue::Float(x_px),
                    JValue::Float(y_px),
                    JValue::Float(dx),
                    JValue::Float(dy),
                ],
            );
            clear_exc(&mut env);
        }
    }

    fn on_key(&self, code: KeyCode, down: bool) {
        let name = unbezel_runtime::mobile_space::key_code_to_canonical_name(code);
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

    fn on_type_text(&self, text: &str) -> Result<(), PlatformError> {
        self.call_void_str("onTypeText", text);
        Ok(())
    }

    fn on_focus_lost(&self) {
        if let Ok(mut env) = self.jvm.attach_current_thread_permanently() {
            let _ = env.call_method(self.callback.as_obj(), "onFocusLost", "()V", &[]);
            clear_exc(&mut env);
        }
    }

    fn supports_enhanced_shell(&self) -> bool {
        true
    }

    fn on_ui_tree_request(&self, request_id: u64, max_depth: u16, include_invisible: bool) -> bool {
        if let Ok(mut env) = self.jvm.attach_current_thread_permanently() {
            let ok = env
                .call_method(
                    self.callback.as_obj(),
                    "onUiTreeRequest",
                    "(JIZ)V",
                    &[
                        JValue::Long(request_id.cast_signed()),
                        JValue::Int(i32::from(max_depth)),
                        JValue::Bool(u8::from(include_invisible)),
                    ],
                )
                .is_ok();
            clear_exc(&mut env);
            return ok;
        }
        false
    }

    fn on_ui_action_request(&self, request_id: u64, action_json: &str) -> bool {
        if let Ok(mut env) = self.jvm.attach_current_thread_permanently() {
            let ok = env
                .with_local_frame(8, |env| -> jni::errors::Result<bool> {
                    let j_json = env.new_string(action_json)?;
                    let called = env
                        .call_method(
                            self.callback.as_obj(),
                            "onUiActionRequest",
                            "(JLjava/lang/String;)V",
                            &[
                                JValue::Long(request_id.cast_signed()),
                                JValue::Object(&j_json),
                            ],
                        )
                        .is_ok();
                    clear_exc(env);
                    Ok(called)
                })
                .unwrap_or(false);
            return ok;
        }
        false
    }

    fn on_command_exec_request(&self, request_id: u64, request_json: &str) -> bool {
        if let Ok(mut env) = self.jvm.attach_current_thread_permanently() {
            let ok = env
                .with_local_frame(8, |env| -> jni::errors::Result<bool> {
                    let j_json = env.new_string(request_json)?;
                    let called = env
                        .call_method(
                            self.callback.as_obj(),
                            "onCommandExecRequest",
                            "(JLjava/lang/String;)V",
                            &[
                                JValue::Long(request_id.cast_signed()),
                                JValue::Object(&j_json),
                            ],
                        )
                        .is_ok();
                    clear_exc(env);
                    Ok(called)
                })
                .unwrap_or(false);
            return ok;
        }
        false
    }

    fn supports_encoded_video_stream(&self) -> bool {
        current_daemon_endpoint().is_some()
    }

    fn start_encoded_video_stream(
        &self,
        config: EncodedVideoStreamConfig,
    ) -> Result<Box<dyn EncodedVideoStreamHandle>, PlatformError> {
        let Some((socket_name, token)) = current_daemon_endpoint() else {
            return Err(PlatformError::Os(
                "Android Enhanced Mode daemon endpoint is not configured".to_owned(),
            ));
        };
        crate::daemon_stream::connect_abstract_daemon_stream(&socket_name, &token, config)
    }

    fn on_usp_frame_ready(
        &self,
        session_id: u64,
        frame_id: u32,
        width: u32,
        height: u32,
        logical_width: u32,
        logical_height: u32,
    ) {
        if let Ok(mut env) = self.jvm.attach_current_thread_permanently() {
            let _ = env.call_method(
                self.callback.as_obj(),
                "onUspFrameReady",
                "(JIIIII)V",
                &[
                    JValue::Long(session_id.cast_signed()),
                    JValue::Int(frame_id.cast_signed()),
                    JValue::Int(width.cast_signed()),
                    JValue::Int(height.cast_signed()),
                    JValue::Int(logical_width.cast_signed()),
                    JValue::Int(logical_height.cast_signed()),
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
