//! Thin iOS / iPadOS C-ABI callback sink implementing [`unbezel_mobile::MobileHostSink`].

#![allow(unsafe_code)]

use std::{
    ffi::{CString, c_char, c_void},
    sync::{Mutex, OnceLock},
};

use serde_json::json;
use unbezel_mobile::MobileHostSink;
use unbezel_platform::PlatformError;

pub(crate) type UnbezelEventCallback =
    extern "C" fn(event_json: *const c_char, user_data: *mut c_void);

pub(crate) type UnbezelFrameCallback = extern "C" fn(
    session_id: u64,
    frame_id: u32,
    width: u32,
    height: u32,
    logical_width: u32,
    logical_height: u32,
    user_data: *mut c_void,
);

static FRAME_CALLBACK: OnceLock<Mutex<Option<(UnbezelFrameCallback, usize)>>> = OnceLock::new();

fn frame_callback_cell() -> &'static Mutex<Option<(UnbezelFrameCallback, usize)>> {
    FRAME_CALLBACK.get_or_init(|| Mutex::new(None))
}

pub(crate) fn set_frame_callback(cb: Option<UnbezelFrameCallback>, user_data: usize) {
    if let Ok(mut guard) = frame_callback_cell().lock() {
        *guard = cb.map(|f| (f, user_data));
    }
}

/// C-ABI host sink forwarding shared mobile engine events to Swift.
pub(crate) struct IosHostSink {
    callback: Option<UnbezelEventCallback>,
    user_data: usize,
}

impl std::fmt::Debug for IosHostSink {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("IosHostSink")
            .field("has_callback", &self.callback.is_some())
            .finish_non_exhaustive()
    }
}

impl IosHostSink {
    pub(crate) fn new(callback: Option<UnbezelEventCallback>, user_data: usize) -> Self {
        Self {
            callback,
            user_data,
        }
    }

    fn emit_json(&self, payload: &serde_json::Value) {
        let Some(cb) = self.callback else {
            return;
        };
        let sanitized = payload.to_string().replace('\0', "");
        let Ok(cstr) = CString::new(sanitized) else {
            return;
        };
        // SAFETY: `cb` was registered by the Swift host with matching `user_data` lifetime,
        // and `cstr` stays alive for the duration of the synchronous callback call.
        cb(cstr.as_ptr(), self.user_data as *mut c_void);
    }
}

impl MobileHostSink for IosHostSink {
    fn on_ui_event(&self, payload: &serde_json::Value) {
        self.emit_json(payload);
    }

    fn on_log(&self, level: &str, message: &str) {
        self.emit_json(&json!({
            "type": "log",
            "level": level,
            "message": message,
        }));
    }

    fn on_clipboard_write(
        &self,
        source: Option<&str>,
        offer_id: Option<u64>,
        text: &str,
        sensitive: bool,
        auto_sync: bool,
    ) {
        self.emit_json(&json!({
            "type": "clipboard_write",
            "source": source,
            "offer_id": offer_id,
            "text": text,
            "sensitive": sensitive,
            "auto_sync": auto_sync,
        }));
    }

    fn on_screenshot_request(&self, request_id: u64, max_width: u32) {
        self.emit_json(&json!({
            "type": "screenshot_request",
            "request_id": request_id,
            "max_width": max_width,
        }));
    }

    fn on_type_text(&self, _text: &str) -> Result<(), PlatformError> {
        Err(PlatformError::Unsupported(
            "iOS sandbox does not allow system-wide keyboard injection".to_owned(),
        ))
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
        let cb = frame_callback_cell().lock().ok().and_then(|g| *g);
        if let Some((func, user_data)) = cb {
            func(
                session_id,
                frame_id,
                width,
                height,
                logical_width,
                logical_height,
                user_data as *mut c_void,
            );
        }
    }
}
