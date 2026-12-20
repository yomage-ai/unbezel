//! Android JNI native library (`libunbezel_android.so`) embedding `unbezel`'s QUIC 3-lane
//! transport, state machine, lazy clipboard, BLAKE3 Spatial Shelf, and remote agent engine.

#![allow(unsafe_code)]

mod bridge;

use crate::bridge::AndroidPlatformBridge;
use jni::{
    JNIEnv,
    objects::{JByteArray, JClass, JObject, JString},
    sys::{jboolean, jfloat, jint, jlong, jstring},
};
use serde_json::json;
use std::{
    path::PathBuf,
    sync::{Arc, Mutex, OnceLock},
};
use tokio::runtime::Runtime;
use unbezel_proto::{DeviceCapabilities, DeviceId, DeviceInfo, DeviceRole, DisplaySpec, Platform};
use unbezel_runtime::{extract_sms_otp, mobile_link, mobile_space::MobileSpace, split_platform_bundle};

struct AndroidEngine {
    personal: MobileSpace,
    bridge: Arc<AndroidPlatformBridge>,
    rt: Runtime,
}

static ENGINE: OnceLock<Mutex<Option<AndroidEngine>>> = OnceLock::new();

fn engine_cell() -> &'static Mutex<Option<AndroidEngine>> {
    ENGINE.get_or_init(|| Mutex::new(None))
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
    let out = match res {
        Ok(val) => val.to_string(),
        Err(e) => json!({ "ok": false, "error": e }).to_string(),
    };
    env.new_string(out)
        .map_or(std::ptr::null_mut(), JString::into_raw)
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

    let display = DisplaySpec {
        pixel_width: width_px.max(1) as u32,
        pixel_height: height_px.max(1) as u32,
        physical_width_mm: phys_w_mm.max(30.0),
        physical_height_mm: phys_h_mm.max(30.0),
        scale_factor: scale_factor.max(0.5),
    };
    let local_device = android_device(&id_str, &role_str, display);
    let inbox_path = PathBuf::from(&inbox_str);
    let id_path = inbox_path
        .parent()
        .unwrap_or(&inbox_path)
        .join("unbezel-identity.json");
    let (identity, space) = MobileSpace::load(&id_path, &id_str)?;
    let fingerprint = identity.fingerprint().to_string();
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .map_err(|e| format!("build tokio runtime: {e}"))?;

    let (bridge, bundle) = AndroidPlatformBridge::new(jvm, global_cb, display);
    let (services, _) = split_platform_bundle(bundle)?;

    let mut guard = engine_cell().lock().expect("engine lock");
    drop(guard.take());

    bridge.emit_log(
        "ok",
        &format!(
            "Unbezel Android 引擎就绪 | ID={id_str} | {}x{}px ({:.0}x{:.0}mm) | FP={fingerprint}",
            display.pixel_width,
            display.pixel_height,
            display.physical_width_mm,
            display.physical_height_mm
        ),
    );

    let personal = {
        let _enter = rt.enter();
        let output = Arc::clone(&bridge);
        MobileSpace::start(
            local_device,
            identity,
            space,
            services,
            inbox_path,
            move |event| output.emit_state_json(&event.to_string()),
        )?
    };
    let personal_info = personal.info();
    *guard = Some(AndroidEngine {
        personal,
        bridge,
        rt,
    });

    Ok(json!({
        "ok": true,
        "fingerprint": fingerprint,
        "personal": personal_info,
    }))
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
    if let Ok(guard) = engine_cell().lock()
        && let Some(eng) = guard.as_ref()
    {
        let seq = eng.bridge.update_local_clipboard(s);
        let _ = eng
            .personal
            .request(&json!({"action":"publish", "sequence": seq}).to_string());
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
        let (personal, handle) = {
            let guard = engine_cell().lock().map_err(|_| "engine lock")?;
            let eng = guard.as_ref().ok_or("engine not initialized")?;
            (eng.personal.clone(), eng.rt.handle().clone())
        };
        // Keep sensitive OTP payloads completely separate from ordinary clipboard bridge state.
        let sent = handle.block_on(personal.push_otp(code_str, clean_sender))?;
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
    if let Ok(guard) = engine_cell().lock()
        && let Some(eng) = guard.as_ref()
    {
        let _ = eng
            .personal
            .request(&json!({"action":"permission", "allow":allow}).to_string());
        eng.bridge.emit_log(
            if allow { "warn" } else { "info" },
            if allow {
                "已开启远端 AI 截屏与操控"
            } else {
                "已关闭远端 AI 截屏与操控"
            },
        );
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

    if let Ok(guard) = engine_cell().lock()
        && let Some(eng) = guard.as_ref()
    {
        eng.bridge.complete_screenshot(request_id as u64, result);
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

fn personal_request(raw: &str) -> Result<serde_json::Value, String> {
    let guard = engine_cell().lock().map_err(|_| "engine lock")?;
    let eng = guard.as_ref().ok_or("engine not initialized")?;
    eng.personal.request(raw)
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_com_yomage_unbezel_UnbezelNative_nativePersonal(
    mut env: JNIEnv<'_>,
    _class: JClass<'_>,
    request: JString<'_>,
) -> jstring {
    let raw: String = env.get_string(&request).map_or_default(Into::into);
    jni_json_result(&mut env, personal_request(&raw))
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_com_yomage_unbezel_UnbezelNative_nativeShutdown(
    _env: JNIEnv<'_>,
    _class: JClass<'_>,
) {
    if let Ok(mut guard) = engine_cell().lock()
        && let Some(eng) = guard.take()
    {
        drop(eng);
    }
}
