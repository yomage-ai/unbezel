//! Thin Android JNI library (`libunbezel_android.so`) delegating runtime, platform bridge,
//! and authoritative mobile UI state projection to [`unbezel_mobile::MobileEngine`].

#![allow(unsafe_code)]

mod bridge;

use std::{
    path::PathBuf,
    sync::{Arc, Mutex, OnceLock},
};

use jni::{
    JNIEnv,
    objects::{JByteArray, JClass, JObject, JString},
    sys::{jboolean, jfloat, jint, jlong, jstring},
};
use serde_json::json;
use unbezel_mobile::{MobileBridgeConfig, MobileEngine, MobileEngineConfig, MobileUiConfig};
use unbezel_proto::{DeviceCapabilities, DeviceId, DeviceInfo, DeviceRole, DisplaySpec, Platform};
use unbezel_runtime::{extract_sms_otp, mobile_link};

use crate::bridge::AndroidHostSink;

static ENGINE: OnceLock<Mutex<Option<Arc<MobileEngine>>>> = OnceLock::new();
static LIFECYCLE_LOCK: OnceLock<Mutex<()>> = OnceLock::new();

fn engine_cell() -> &'static Mutex<Option<Arc<MobileEngine>>> {
    ENGINE.get_or_init(|| Mutex::new(None))
}

fn lifecycle_lock() -> &'static Mutex<()> {
    LIFECYCLE_LOCK.get_or_init(|| Mutex::new(()))
}

fn current_engine() -> Result<Arc<MobileEngine>, String> {
    let guard = engine_cell().lock().map_err(|_| "engine lock".to_owned())?;
    guard
        .as_ref()
        .map(Arc::clone)
        .ok_or_else(|| "engine not initialized".to_owned())
}

#[unsafe(no_mangle)]
#[allow(clippy::too_many_arguments)]
pub extern "system" fn Java_com_yomage_unbezel_UnbezelNative_nativeInit(
    mut env: JNIEnv<'_>,
    _class: JClass<'_>,
    device_id: JString<'_>,
    width_px: jint,
    height_px: jint,
    phys_w_mm: jfloat,
    phys_h_mm: jfloat,
    scale_factor: jfloat,
    role: JString<'_>,
    inbox_dir: JString<'_>,
    callback: JObject<'_>,
) -> jstring {
    let res = init_inner(
        &mut env,
        &device_id,
        width_px,
        height_px,
        phys_w_mm,
        phys_h_mm,
        scale_factor,
        &role,
        &inbox_dir,
        &callback,
    );
    jni_json_result(&mut env, res)
}

fn android_device(id_str: &str, role_str: &str, display: DisplaySpec) -> DeviceInfo {
    let dev_role = if role_str.eq_ignore_ascii_case("pocket") {
        DeviceRole::Pocket
    } else {
        DeviceRole::Control
    };
    let caps = if dev_role == DeviceRole::Control {
        DeviceCapabilities::desktop_full()
    } else {
        DeviceCapabilities::mobile_pocket()
    };

    DeviceInfo::new(
        DeviceId::new(id_str),
        format!("Android ({id_str})"),
        Platform::Android,
        dev_role,
        display,
        caps,
    )
}

fn display_spec(
    width_px: jint,
    height_px: jint,
    phys_w_mm: jfloat,
    phys_h_mm: jfloat,
    scale_factor: jfloat,
) -> DisplaySpec {
    DisplaySpec {
        pixel_width: width_px.max(1) as u32,
        pixel_height: height_px.max(1) as u32,
        physical_width_mm: phys_w_mm.max(30.0),
        physical_height_mm: phys_h_mm.max(30.0),
        scale_factor: scale_factor.max(0.5),
    }
}

/// The display was turned, folded, or went on or off.
#[unsafe(no_mangle)]
pub extern "system" fn Java_com_yomage_unbezel_UnbezelNative_nativeSetScreen(
    _env: JNIEnv<'_>,
    _class: JClass<'_>,
    width_px: jint,
    height_px: jint,
    phys_w_mm: jfloat,
    phys_h_mm: jfloat,
    scale_factor: jfloat,
    active: jboolean,
) {
    if let Ok(eng) = current_engine() {
        let display = display_spec(width_px, height_px, phys_w_mm, phys_h_mm, scale_factor);
        let _ = eng.set_screen(display, active != 0);
    }
}

#[allow(clippy::too_many_arguments)]
fn init_inner(
    env: &mut JNIEnv<'_>,
    device_id: &JString<'_>,
    width_px: jint,
    height_px: jint,
    phys_w_mm: jfloat,
    phys_h_mm: jfloat,
    scale_factor: jfloat,
    role: &JString<'_>,
    inbox_dir: &JString<'_>,
    callback: &JObject<'_>,
) -> Result<serde_json::Value, String> {
    let id_str: String = env
        .get_string(device_id)
        .map_err(|e| format!("read device_id: {e}"))?
        .into();
    let role_str: String = env
        .get_string(role)
        .map_err(|e| format!("read role: {e}"))?
        .into();
    let inbox_str: String = env
        .get_string(inbox_dir)
        .map_err(|e| format!("read inbox_dir: {e}"))?
        .into();
    let jvm = env.get_java_vm().map_err(|e| format!("get JavaVM: {e}"))?;
    let global_cb = env
        .new_global_ref(callback)
        .map_err(|e| format!("new_global_ref: {e}"))?;

    let display = display_spec(width_px, height_px, phys_w_mm, phys_h_mm, scale_factor);
    let local_device = android_device(&id_str, &role_str, display);
    let startup_log = format!(
        "Unbezel Android 引擎就绪 | ID={id_str} | {}x{}px ({:.0}x{:.0}mm) | FP={{fp}}",
        display.pixel_width,
        display.pixel_height,
        display.physical_width_mm,
        display.physical_height_mm
    );

    let _life_guard = lifecycle_lock()
        .lock()
        .map_err(|_| "lifecycle lock".to_owned())?;
    let previous = {
        let mut guard = engine_cell()
            .lock()
            .map_err(|_| "engine lock".to_owned())?;
        guard.take()
    };
    if let Some(prev) = previous {
        prev.shutdown();
        drop(prev);
    }

    let sink = Arc::new(AndroidHostSink::new(jvm, global_cb));
    let (engine, summary) = MobileEngine::start(
        MobileEngineConfig {
            local_device,
            inbox_dir: PathBuf::from(&inbox_str),
            bridge: MobileBridgeConfig {
                platform_label: "Android",
                log_lazy_clipboard_offer: true,
                screenshot_timeout_message:
                    "Android screenshot timed out (enable Unbezel Accessibility Service on Android 11+)",
            },
            ui: MobileUiConfig::android(),
            startup_log,
        },
        sink,
    )?;

    let engine = Arc::new(engine);
    {
        let mut guard = engine_cell()
            .lock()
            .map_err(|_| "engine lock".to_owned())?;
        *guard = Some(engine);
    }
    Ok(json!({
        "ok": true,
        "engine_id": summary.engine_id,
        "fingerprint": summary.fingerprint,
        "personal": summary.personal,
        "snapshot": summary.snapshot,
    }))
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_com_yomage_unbezel_UnbezelNative_nativeDispatchAction(
    mut env: JNIEnv<'_>,
    _class: JClass<'_>,
    action_json: JString<'_>,
) -> jstring {
    let raw: String = env.get_string(&action_json).map_or_default(Into::into);
    let res = current_engine().and_then(|eng| eng.dispatch_action(&raw));
    jni_json_result(&mut env, res)
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_com_yomage_unbezel_UnbezelNative_nativeGetSnapshot(
    mut env: JNIEnv<'_>,
    _class: JClass<'_>,
) -> jstring {
    let res = current_engine().and_then(|eng| eng.snapshot_value());
    jni_json_result(&mut env, res)
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_com_yomage_unbezel_UnbezelNative_nativePushClipboard(
    mut env: JNIEnv<'_>,
    _class: JClass<'_>,
    text: JString<'_>,
) {
    let Ok(val) = env.get_string(&text) else {
        return;
    };
    let s: String = val.into();
    if let Ok(eng) = current_engine() {
        eng.push_clipboard(s);
    }
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_com_yomage_unbezel_UnbezelNative_nativeExtractOtp(
    mut env: JNIEnv<'_>,
    _class: JClass<'_>,
    raw_text: JString<'_>,
) -> jstring {
    let raw: String = env.get_string(&raw_text).map_or_default(Into::into);
    let out = match extract_sms_otp(&raw) {
        Some(otp) => json!({
            "found": true,
            "code": otp.code,
            "sender": otp.sender,
        }),
        None => json!({ "found": false }),
    };
    env.new_string(out.to_string())
        .map_or(std::ptr::null_mut(), JString::into_raw)
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_com_yomage_unbezel_UnbezelNative_nativePushOtp(
    mut env: JNIEnv<'_>,
    _class: JClass<'_>,
    code: JString<'_>,
    sender: JString<'_>,
) -> jstring {
    let code_str: String = env.get_string(&code).map_or_default(Into::into);
    let sender_str: String = if sender.is_null() {
        String::new()
    } else {
        env.get_string(&sender).map_or_default(Into::into)
    };
    let clean_sender = (!sender_str.trim().is_empty()).then(|| sender_str.trim().to_owned());

    let res = (|| -> Result<serde_json::Value, String> {
        let eng = current_engine()?;
        let sent = eng.push_otp(code_str, clean_sender)?;
        Ok(json!({ "ok": true, "sent": sent }))
    })();

    jni_json_result(&mut env, res)
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_com_yomage_unbezel_UnbezelNative_nativeSetAllowAgent(
    _env: JNIEnv<'_>,
    _class: JClass<'_>,
    allow_agent: jboolean,
) {
    let allow = allow_agent != 0;
    if let Ok(eng) = current_engine() {
        eng.set_allow_agent(allow, "已开启远端 AI 截屏与操控", "已关闭远端 AI 截屏与操控");
    }
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_com_yomage_unbezel_UnbezelNative_nativeCompleteScreenshot(
    mut env: JNIEnv<'_>,
    _class: JClass<'_>,
    request_id: jlong,
    png_bytes: JByteArray<'_>,
    width: jint,
    height: jint,
    error: JString<'_>,
) {
    let err_str: String = if error.is_null() {
        String::new()
    } else {
        env.get_string(&error).map_or_default(Into::into)
    };

    let result = if !err_str.is_empty() {
        Err(err_str)
    } else if png_bytes.is_null() {
        Err("empty screenshot byte array".to_owned())
    } else {
        match env.convert_byte_array(png_bytes) {
            Ok(bytes) => Ok((width.max(1) as u32, height.max(1) as u32, bytes)),
            Err(e) => Err(format!("read screenshot byte array failed: {e}")),
        }
    };

    if let Ok(eng) = current_engine() {
        eng.complete_screenshot(request_id as u64, result);
    }
}

fn jni_json_result(env: &mut JNIEnv<'_>, res: Result<serde_json::Value, String>) -> jstring {
    let out = match res {
        Ok(val) => val.to_string(),
        Err(e) => json!({ "ok": false, "error": e }).to_string(),
    };
    env.new_string(out)
        .map_or(std::ptr::null_mut(), JString::into_raw)
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_com_yomage_unbezel_UnbezelNative_nativeDetectLanIp(
    env: JNIEnv<'_>,
    _class: JClass<'_>,
) -> jstring {
    let ip = mobile_link::detect_lan_ip().unwrap_or_default();
    env.new_string(ip)
        .map_or(std::ptr::null_mut(), JString::into_raw)
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_com_yomage_unbezel_UnbezelNative_nativePersonal(
    mut env: JNIEnv<'_>,
    _class: JClass<'_>,
    request: JString<'_>,
) -> jstring {
    let raw: String = env.get_string(&request).map_or_default(Into::into);
    let res = current_engine().and_then(|eng| eng.personal_request(&raw));
    jni_json_result(&mut env, res)
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_com_yomage_unbezel_UnbezelNative_nativeShutdown(
    _env: JNIEnv<'_>,
    _class: JClass<'_>,
) {
    let _life_guard = lifecycle_lock().lock().ok();
    let prev = engine_cell().lock().ok().and_then(|mut g| g.take());
    if let Some(eng) = prev {
        eng.shutdown();
        drop(eng);
    }
}
