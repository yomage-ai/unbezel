//! Thin Android JNI callback sink implementing [`unbezel_mobile::MobileHostSink`].

use jni::{
    JavaVM,
    objects::{GlobalRef, JValue},
};
use unbezel_mobile::MobileHostSink;
use unbezel_platform::PlatformError;
use unbezel_proto::{KeyCode, MouseButton};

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
}

fn clear_exc(env: &mut jni::JNIEnv<'_>) {
    if env.exception_check().unwrap_or(false) {
        let _ = env.exception_clear();
    }
}
