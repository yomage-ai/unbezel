//! Thin Android JNI library (`libunbezel_android.so`) delegating runtime, platform bridge,
//! and authoritative mobile UI state projection to [`unbezel_mobile::MobileEngine`].

#![allow(unsafe_code)]

mod adb_wireless;
mod bridge;
mod daemon_stream;

use std::{
    path::PathBuf,
    sync::{Arc, Mutex, OnceLock},
};

use jni::{
    JNIEnv,
    objects::{JByteArray, JByteBuffer, JClass, JFloatArray, JIntArray, JObject, JString},
    sys::{jboolean, jfloat, jint, jlong, jstring},
};
use serde_json::json;
use unbezel_mobile::{
    MobileBridgeConfig, MobileEngine, MobileEngineConfig, MobileNativeSurface,
    MobileRemotePermissions, MobileUiConfig, ViewportTransform,
};
use unbezel_proto::{
    DeviceCapabilities, DeviceId, DeviceInfo, DeviceNotification, DeviceNotificationDismiss,
    DeviceRole, DisplaySpec, NotificationKind, Platform, RemoteCommandResult, UiTreeResponse,
};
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

fn catch_jni<T>(fallback: T, f: impl FnOnce() -> T) -> T {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)).unwrap_or(fallback)
}

fn catch_jni_void(f: impl FnOnce()) {
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(f));
}

fn catch_jni_json(
    env: &mut JNIEnv<'_>,
    f: impl FnOnce(&mut JNIEnv<'_>) -> Result<serde_json::Value, String>,
) -> jstring {
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| f(env))) {
        Ok(res) => catch_jni(std::ptr::null_mut(), || jni_json_result(env, res)),
        Err(_) => catch_jni(std::ptr::null_mut(), || {
            jni_json_result(env, Err("internal panic across Android JNI".to_owned()))
        }),
    }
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
    catch_jni_json(&mut env, |env| {
        init_inner(
            env,
            &device_id,
            width_px,
            height_px,
            phys_w_mm,
            phys_h_mm,
            scale_factor,
            &role,
            &inbox_dir,
            &callback,
        )
    })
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
    catch_jni_void(|| {
        if let Ok(eng) = current_engine() {
            let display = display_spec(width_px, height_px, phys_w_mm, phys_h_mm, scale_factor);
            let _ = eng.set_screen(display, active != 0);
        }
    });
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
        let mut guard = engine_cell().lock().map_err(|_| "engine lock".to_owned())?;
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
                screenshot_timeout_message: "Android screenshot timed out (enable Unbezel Accessibility Service on Android 11+)",
            },
            ui: MobileUiConfig::android(),
            startup_log,
        },
        sink,
    )?;

    let engine = Arc::new(engine);
    {
        let mut guard = engine_cell().lock().map_err(|_| "engine lock".to_owned())?;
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
    catch_jni_json(&mut env, |env| {
        let raw: String = env.get_string(&action_json).map_or_default(Into::into);
        current_engine().and_then(|eng| eng.dispatch_action(&raw))
    })
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_com_yomage_unbezel_UnbezelNative_nativeGetSnapshot(
    mut env: JNIEnv<'_>,
    _class: JClass<'_>,
) -> jstring {
    catch_jni_json(&mut env, |_| {
        current_engine().and_then(|eng| eng.snapshot_value())
    })
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_com_yomage_unbezel_UnbezelNative_nativePushClipboard(
    mut env: JNIEnv<'_>,
    _class: JClass<'_>,
    text: JString<'_>,
    manual: jboolean,
) -> jboolean {
    catch_jni(0, || {
        let Ok(val) = env.get_string(&text) else {
            return 0;
        };
        let s: String = val.into();
        if s.is_empty() {
            return 0;
        }
        match current_engine() {
            Ok(eng) => u8::from(eng.push_clipboard(s, manual != 0)),
            Err(_) => 0,
        }
    })
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_com_yomage_unbezel_UnbezelNative_nativeExtractOtp(
    mut env: JNIEnv<'_>,
    _class: JClass<'_>,
    raw_text: JString<'_>,
) -> jstring {
    catch_jni(std::ptr::null_mut(), || {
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
    })
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_com_yomage_unbezel_UnbezelNative_nativePushOtp(
    mut env: JNIEnv<'_>,
    _class: JClass<'_>,
    code: JString<'_>,
    sender: JString<'_>,
) -> jstring {
    catch_jni_json(&mut env, |env| {
        let code_str: String = env.get_string(&code).map_or_default(Into::into);
        let sender_str: String = if sender.is_null() {
            String::new()
        } else {
            env.get_string(&sender).map_or_default(Into::into)
        };
        let clean_sender = (!sender_str.trim().is_empty()).then(|| sender_str.trim().to_owned());

        let eng = current_engine()?;
        let sent = eng.push_otp(code_str, clean_sender)?;
        Ok(json!({ "ok": true, "sent": sent }))
    })
}

fn read_optional_jstring(env: &mut JNIEnv<'_>, value: &JString<'_>) -> String {
    if value.is_null() {
        String::new()
    } else {
        env.get_string(value).map_or_default(Into::into)
    }
}

fn build_android_device_notification(
    notification_id: String,
    app_id: String,
    app_name: String,
    unread_count: jint,
    timestamp_ms: jlong,
) -> DeviceNotification {
    DeviceNotification {
        notification_id,
        app_id,
        app_name,
        unread_count: u32::try_from(unread_count).ok().filter(|&n| n > 0),
        // Privacy invariant ("不用抓全文"): Android general app alerts never send message summaries.
        summary: None,
        kind: NotificationKind::AppAlert,
        timestamp_ms: u64::try_from(timestamp_ms).unwrap_or(0),
    }
}

fn build_android_device_notification_dismiss(
    notification_id: String,
    app_id: String,
    timestamp_ms: jlong,
) -> DeviceNotificationDismiss {
    DeviceNotificationDismiss {
        notification_id: (!notification_id.trim().is_empty()).then_some(notification_id),
        app_id: (!app_id.trim().is_empty()).then_some(app_id),
        timestamp_ms: u64::try_from(timestamp_ms).unwrap_or(0),
    }
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_com_yomage_unbezel_UnbezelNative_nativePublishDeviceNotification(
    mut env: JNIEnv<'_>,
    _class: JClass<'_>,
    notification_id: JString<'_>,
    app_id: JString<'_>,
    app_name: JString<'_>,
    unread_count: jint,
    timestamp_ms: jlong,
) -> jstring {
    catch_jni_json(&mut env, |env| {
        let notification = build_android_device_notification(
            read_optional_jstring(env, &notification_id),
            read_optional_jstring(env, &app_id),
            read_optional_jstring(env, &app_name),
            unread_count,
            timestamp_ms,
        );
        let eng = current_engine()?;
        eng.publish_device_notification(notification)?;
        Ok(json!({ "ok": true }))
    })
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_com_yomage_unbezel_UnbezelNative_nativeDismissDeviceNotification(
    mut env: JNIEnv<'_>,
    _class: JClass<'_>,
    notification_id: JString<'_>,
    app_id: JString<'_>,
    timestamp_ms: jlong,
) -> jstring {
    catch_jni_json(&mut env, |env| {
        let dismiss = build_android_device_notification_dismiss(
            read_optional_jstring(env, &notification_id),
            read_optional_jstring(env, &app_id),
            timestamp_ms,
        );
        let eng = current_engine()?;
        eng.dismiss_device_notification(dismiss)?;
        Ok(json!({ "ok": true }))
    })
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_com_yomage_unbezel_UnbezelNative_nativeSetAllowAgent(
    _env: JNIEnv<'_>,
    _class: JClass<'_>,
    allow_agent: jboolean,
) {
    catch_jni_void(|| {
        let allow = allow_agent != 0;
        if let Ok(eng) = current_engine() {
            eng.set_allow_agent(
                allow,
                "已开启远端 AI 截屏与操控",
                "已关闭远端 AI 截屏与操控",
            );
        }
    });
}

#[unsafe(no_mangle)]
#[allow(clippy::too_many_arguments)]
pub extern "system" fn Java_com_yomage_unbezel_UnbezelNative_nativeSetRemotePermissions(
    mut env: JNIEnv<'_>,
    _class: JClass<'_>,
    allow_agent: jboolean,
    file_read: jboolean,
    file_write: jboolean,
    command_exec: jboolean,
    enhanced_ready: jboolean,
    allowed_roots_json: JString<'_>,
) {
    catch_jni_void(|| {
        let roots_raw: String = if allowed_roots_json.is_null() {
            String::new()
        } else {
            env.get_string(&allowed_roots_json)
                .map_or_default(Into::into)
        };
        let roots: Vec<String> = serde_json::from_str(&roots_raw).unwrap_or_default();
        if let Ok(eng) = current_engine() {
            let allow = allow_agent != 0;
            let fr = file_read != 0;
            let fw = file_write != 0;
            let cmd = command_exec != 0;
            let enh = enhanced_ready != 0;
            let summary = format!(
                "远端权限已更新（截屏与操控={}, 文件读写={}, Shell命令={}, 增强模式={}）",
                if allow { "开" } else { "关" },
                if fr || fw { "开" } else { "关" },
                if cmd { "开" } else { "关" },
                if enh { "就绪" } else { "未激活" },
            );
            let perms = MobileRemotePermissions {
                allow_agent: allow,
                file_read: fr,
                file_write: fw,
                command_exec: cmd,
                enhanced_ready: enh,
                allowed_file_roots: roots,
            };
            eng.set_remote_permissions(&perms, Some(&summary));
        }
    });
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_com_yomage_unbezel_UnbezelNative_nativeSetEnhancedModeReady(
    _env: JNIEnv<'_>,
    _class: JClass<'_>,
    ready: jboolean,
) {
    catch_jni_void(|| {
        if ready == 0 {
            bridge::set_enhanced_daemon_endpoint(None, None);
        }
        if let Ok(eng) = current_engine() {
            eng.set_enhanced_mode_ready(ready != 0);
        }
    });
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_com_yomage_unbezel_UnbezelNative_nativeSetEnhancedDaemonEndpoint(
    mut env: JNIEnv<'_>,
    _class: JClass<'_>,
    socket_name: JString<'_>,
    token: JString<'_>,
) {
    catch_jni_void(|| {
        let sock = if socket_name.is_null() {
            None
        } else {
            env.get_string(&socket_name)
                .ok()
                .map(Into::into)
                .filter(|s: &String| !s.trim().is_empty())
        };
        let tok = if token.is_null() {
            None
        } else {
            env.get_string(&token)
                .ok()
                .map(Into::into)
                .filter(|s: &String| !s.trim().is_empty())
        };
        bridge::set_enhanced_daemon_endpoint(sock, tok);
    });
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_com_yomage_unbezel_UnbezelNative_nativeCompleteUiTree(
    mut env: JNIEnv<'_>,
    _class: JClass<'_>,
    request_id: jlong,
    tree_json: JString<'_>,
    error: JString<'_>,
) {
    catch_jni_void(|| {
        let err_str: String = if error.is_null() {
            String::new()
        } else {
            env.get_string(&error).map_or_default(Into::into)
        };
        let result = if !err_str.is_empty() {
            Err(err_str)
        } else if tree_json.is_null() {
            Err("empty ui tree json".to_owned())
        } else {
            let raw: String = env.get_string(&tree_json).map_or_default(Into::into);
            serde_json::from_str::<UiTreeResponse>(&raw)
                .map_err(|e| format!("parse ui tree json failed: {e}"))
        };
        if let Ok(eng) = current_engine() {
            eng.complete_ui_tree(request_id as u64, result);
        }
    });
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_com_yomage_unbezel_UnbezelNative_nativeCompleteUiAction(
    mut env: JNIEnv<'_>,
    _class: JClass<'_>,
    request_id: jlong,
    ok: jboolean,
    error: JString<'_>,
) {
    catch_jni_void(|| {
        let err_str: String = if error.is_null() {
            String::new()
        } else {
            env.get_string(&error).map_or_default(Into::into)
        };
        let result = if ok != 0 && err_str.is_empty() {
            Ok(())
        } else {
            Err(if err_str.is_empty() {
                "UI action failed".to_owned()
            } else {
                err_str
            })
        };
        if let Ok(eng) = current_engine() {
            eng.complete_ui_action(request_id as u64, result);
        }
    });
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_com_yomage_unbezel_UnbezelNative_nativeCompleteCommandExec(
    mut env: JNIEnv<'_>,
    _class: JClass<'_>,
    request_id: jlong,
    result_json: JString<'_>,
    error: JString<'_>,
) {
    catch_jni_void(|| {
        let err_str: String = if error.is_null() {
            String::new()
        } else {
            env.get_string(&error).map_or_default(Into::into)
        };
        let result = if !err_str.is_empty() {
            Err(err_str)
        } else if result_json.is_null() {
            Err("empty command exec json".to_owned())
        } else {
            let raw: String = env.get_string(&result_json).map_or_default(Into::into);
            serde_json::from_str::<RemoteCommandResult>(&raw)
                .map_err(|e| format!("parse command result json failed: {e}"))
        };
        if let Ok(eng) = current_engine() {
            eng.complete_command_exec(request_id as u64, result);
        }
    });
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
    catch_jni_void(|| {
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
    });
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
    catch_jni(std::ptr::null_mut(), || {
        let ip = mobile_link::detect_lan_ip().unwrap_or_default();
        env.new_string(ip)
            .map_or(std::ptr::null_mut(), JString::into_raw)
    })
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_com_yomage_unbezel_UnbezelNative_nativePersonal(
    mut env: JNIEnv<'_>,
    _class: JClass<'_>,
    request: JString<'_>,
) -> jstring {
    catch_jni_json(&mut env, |env| {
        let raw: String = env.get_string(&request).map_or_default(Into::into);
        current_engine().and_then(|eng| eng.personal_request(&raw))
    })
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_com_yomage_unbezel_UnbezelNative_nativeAdbGenerateCert(
    env: JNIEnv<'_>,
    _class: JClass<'_>,
    pkcs8_der: JByteArray<'_>,
) -> jni::sys::jbyteArray {
    catch_jni(std::ptr::null_mut(), || {
        if pkcs8_der.is_null() {
            return std::ptr::null_mut();
        }
        let Ok(key_bytes) = env.convert_byte_array(pkcs8_der) else {
            return std::ptr::null_mut();
        };
        let Ok(cert_der) = adb_wireless::generate_self_signed_rsa_cert_der(&key_bytes) else {
            return std::ptr::null_mut();
        };
        env.byte_array_from_slice(&cert_der)
            .map_or(std::ptr::null_mut(), jni::objects::JByteArray::into_raw)
    })
}

#[unsafe(no_mangle)]
#[allow(clippy::too_many_arguments)]
pub extern "system" fn Java_com_yomage_unbezel_UnbezelNative_nativeAdbWirelessPair(
    mut env: JNIEnv<'_>,
    _class: JClass<'_>,
    host: JString<'_>,
    port: jint,
    pairing_code: JString<'_>,
    pkcs8_der: JByteArray<'_>,
    cert_der: JByteArray<'_>,
    adb_pubkey: JString<'_>,
) -> jstring {
    catch_jni_json(&mut env, |env| {
        let host_s: String = env.get_string(&host).map_or_default(Into::into);
        let code_s: String = env.get_string(&pairing_code).map_or_default(Into::into);
        let pub_s: String = env.get_string(&adb_pubkey).map_or_default(Into::into);
        let port_u16 = u16::try_from(port).map_err(|_| format!("无效端口号: {port}"))?;
        let key_bytes = env
            .convert_byte_array(pkcs8_der)
            .map_err(|e| format!("读取私钥失败: {e}"))?;
        let cert_bytes = env
            .convert_byte_array(cert_der)
            .map_err(|e| format!("读取证书失败: {e}"))?;
        let guid = adb_wireless::wireless_pair(
            &host_s,
            port_u16,
            &code_s,
            &key_bytes,
            &cert_bytes,
            &pub_s,
        )?;
        Ok(json!({ "ok": true, "guid": guid }))
    })
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_com_yomage_unbezel_UnbezelNative_nativeAdbWirelessExec(
    mut env: JNIEnv<'_>,
    _class: JClass<'_>,
    host: JString<'_>,
    port: jint,
    pkcs8_der: JByteArray<'_>,
    cert_der: JByteArray<'_>,
    command: JString<'_>,
) -> jstring {
    catch_jni_json(&mut env, |env| {
        let host_s: String = env.get_string(&host).map_or_default(Into::into);
        let cmd_s: String = env.get_string(&command).map_or_default(Into::into);
        let port_u16 = u16::try_from(port).map_err(|_| format!("无效端口号: {port}"))?;
        let key_bytes = env
            .convert_byte_array(pkcs8_der)
            .map_err(|e| format!("读取私钥失败: {e}"))?;
        let cert_bytes = env
            .convert_byte_array(cert_der)
            .map_err(|e| format!("读取证书失败: {e}"))?;
        let output =
            adb_wireless::wireless_exec(&host_s, port_u16, &key_bytes, &cert_bytes, &cmd_s)?;
        Ok(json!({ "ok": true, "output": output }))
    })
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_com_yomage_unbezel_UnbezelNative_nativeRecordLog(
    mut env: JNIEnv<'_>,
    _class: JClass<'_>,
    level: JString<'_>,
    subsystem: JString<'_>,
    message: JString<'_>,
) {
    catch_jni_void(|| {
        let level_s: String = if level.is_null() {
            "info".to_owned()
        } else {
            env.get_string(&level)
                .map_or_else(|_| "info".to_owned(), Into::into)
        };
        let subsystem_s: String = if subsystem.is_null() {
            "android".to_owned()
        } else {
            env.get_string(&subsystem)
                .map_or_else(|_| "android".to_owned(), Into::into)
        };
        let msg_s: String = if message.is_null() {
            String::new()
        } else {
            env.get_string(&message).map_or_default(Into::into)
        };
        if msg_s.is_empty() {
            return;
        }
        if let Ok(eng) = current_engine() {
            eng.record_host_log(&level_s, &subsystem_s, &msg_s);
        }
    });
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_com_yomage_unbezel_UnbezelNative_nativeCopyLatestUspFrame(
    env: JNIEnv<'_>,
    _class: JClass<'_>,
    out_buffer: JByteBuffer<'_>,
    meta_out: JIntArray<'_>,
) -> jlong {
    catch_jni(0, || {
        let Ok(eng) = current_engine() else {
            return 0;
        };
        let Some(frame) = eng.latest_usp_frame() else {
            return 0;
        };
        let byte_len = frame.rgba.len();
        if !meta_out.is_null()
            && let Ok(len) = env.get_array_length(&meta_out)
            && len >= 5
        {
            let session_lo = (frame.session_id & 0xFFFF_FFFF) as u32;
            let session_hi = (frame.session_id >> 32) as u32;
            let meta = [
                frame.frame_id.cast_signed(),
                frame.width.cast_signed(),
                frame.height.cast_signed(),
                frame.logical_width.cast_signed(),
                frame.logical_height.cast_signed(),
                frame.display_index.cast_signed(),
                i32::try_from(byte_len).unwrap_or(i32::MAX),
                session_lo.cast_signed(),
                session_hi.cast_signed(),
            ];
            let count = (len as usize).min(meta.len());
            let _ = env.set_int_array_region(&meta_out, 0, &meta[..count]);
        }
        let neg_len = -i64::try_from(byte_len).unwrap_or(i64::MAX);
        if out_buffer.is_null() {
            return neg_len;
        }
        let Ok(cap) = env.get_direct_buffer_capacity(&out_buffer) else {
            return neg_len;
        };
        if cap < byte_len {
            return neg_len;
        }
        let Ok(ptr) = env.get_direct_buffer_address(&out_buffer) else {
            return 0;
        };
        if ptr.is_null() {
            return 0;
        }
        // SAFETY: JNI guarantees `ptr` points to a valid direct ByteBuffer with at least `cap >= byte_len` writable bytes.
        unsafe {
            std::ptr::copy_nonoverlapping(frame.rgba.as_ptr(), ptr, byte_len);
        }
        frame.seq.cast_signed()
    })
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_com_yomage_unbezel_UnbezelNative_nativeSetRemoteControl(
    mut env: JNIEnv<'_>,
    _class: JClass<'_>,
    route: JString<'_>,
    keyboard_capture: jboolean,
) {
    catch_jni_void(|| {
        let route_opt = if route.is_null() {
            None
        } else {
            env.get_string(&route)
                .ok()
                .map(String::from)
                .filter(|s| !s.is_empty())
        };
        if let Ok(eng) = current_engine() {
            let _ = eng.set_remote_control(route_opt.as_deref(), keyboard_capture != 0);
        }
    });
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_com_yomage_unbezel_UnbezelNative_nativeSendPointerMove(
    mut env: JNIEnv<'_>,
    _class: JClass<'_>,
    route: JString<'_>,
    normalized_x: jfloat,
    normalized_y: jfloat,
) {
    catch_jni_void(|| {
        if route.is_null() {
            return;
        }
        let Ok(route_s) = env.get_string(&route) else {
            return;
        };
        let route_str: String = route_s.into();
        if let Ok(eng) = current_engine() {
            let _ = eng.send_remote_pointer_move(&route_str, normalized_x, normalized_y);
        }
    });
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_com_yomage_unbezel_UnbezelNative_nativeSendMouseButton(
    mut env: JNIEnv<'_>,
    _class: JClass<'_>,
    route: JString<'_>,
    normalized_x: jfloat,
    normalized_y: jfloat,
    button: jint,
    down: jboolean,
) {
    catch_jni_void(|| {
        if route.is_null() {
            return;
        }
        let Ok(route_s) = env.get_string(&route) else {
            return;
        };
        let route_str: String = route_s.into();
        if let Ok(eng) = current_engine() {
            let _ = eng.send_remote_mouse_button(
                &route_str,
                normalized_x,
                normalized_y,
                button.clamp(0, 4) as u8,
                down != 0,
            );
        }
    });
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_com_yomage_unbezel_UnbezelNative_nativeSendScroll(
    mut env: JNIEnv<'_>,
    _class: JClass<'_>,
    route: JString<'_>,
    normalized_x: jfloat,
    normalized_y: jfloat,
    dx: jfloat,
    dy: jfloat,
) {
    catch_jni_void(|| {
        if route.is_null() {
            return;
        }
        let Ok(route_s) = env.get_string(&route) else {
            return;
        };
        let route_str: String = route_s.into();
        if let Ok(eng) = current_engine() {
            let _ = eng.send_remote_scroll(&route_str, normalized_x, normalized_y, dx, dy);
        }
    });
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_com_yomage_unbezel_UnbezelNative_nativeSendKey(
    mut env: JNIEnv<'_>,
    _class: JClass<'_>,
    route: JString<'_>,
    code: JString<'_>,
    down: jboolean,
) {
    catch_jni_void(|| {
        if route.is_null() || code.is_null() {
            return;
        }
        let (Ok(route_s), Ok(code_s)) = (env.get_string(&route), env.get_string(&code)) else {
            return;
        };
        let route_str: String = route_s.into();
        let code_str: String = code_s.into();
        if let Ok(eng) = current_engine() {
            let _ = eng.send_remote_key(&route_str, &code_str, down != 0);
        }
    });
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_com_yomage_unbezel_UnbezelNative_nativeSendHotkey(
    mut env: JNIEnv<'_>,
    _class: JClass<'_>,
    route: JString<'_>,
    modifiers_csv: JString<'_>,
    key: JString<'_>,
) {
    catch_jni_void(|| {
        if route.is_null() || key.is_null() {
            return;
        }
        let (Ok(route_s), Ok(key_s)) = (env.get_string(&route), env.get_string(&key)) else {
            return;
        };
        let route_str: String = route_s.into();
        let key_str: String = key_s.into();
        let mods_raw: String = if modifiers_csv.is_null() {
            String::new()
        } else {
            env.get_string(&modifiers_csv).map_or_default(Into::into)
        };
        let mods: Vec<&str> = mods_raw
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .collect();
        if let Ok(eng) = current_engine() {
            let _ = eng.send_remote_hotkey(&route_str, &mods, &key_str);
        }
    });
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_com_yomage_unbezel_UnbezelNative_nativeReleaseAllInput(
    _env: JNIEnv<'_>,
    _class: JClass<'_>,
) {
    catch_jni_void(|| {
        if let Ok(eng) = current_engine() {
            let _ = eng.release_all_remote_input();
        }
    });
}

#[cfg(target_os = "android")]
#[link(name = "android")]
unsafe extern "C" {
    fn ANativeWindow_fromSurface(
        env: *mut jni::sys::JNIEnv,
        surface: jni::sys::jobject,
    ) -> *mut std::ffi::c_void;
    fn ANativeWindow_release(window: *mut std::ffi::c_void);
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_com_yomage_unbezel_UnbezelNative_nativeAttachVideoSurface(
    env: JNIEnv<'_>,
    _class: JClass<'_>,
    surface: JObject<'_>,
    width: jint,
    height: jint,
    scale: jfloat,
    external_tex_id: jint,
) -> jboolean {
    catch_jni(0, || {
        let Ok(eng) = current_engine() else {
            return 0;
        };
        if surface.is_null() {
            eng.detach_video_surface_sync();
            return 0;
        }
        let w = width.max(1) as u32;
        let h = height.max(1) as u32;
        let ext_tex = external_tex_id.max(0) as u32;
        #[cfg(target_os = "android")]
        {
            // SAFETY: Valid JNIEnv pointer and non-null `android.view.Surface` jobject.
            // `AndroidGlesPresenter::attach_window` acquires its own ref, so we always release
            // the local `ANativeWindow_fromSurface` ref before returning.
            let raw_win =
                unsafe { ANativeWindow_fromSurface(env.get_native_interface(), surface.as_raw()) };
            if raw_win.is_null() {
                return 0;
            }
            let native = if ext_tex != 0 {
                MobileNativeSurface::AndroidExternalOesWindow {
                    window_ptr: raw_win as usize,
                    external_tex_id: ext_tex,
                }
            } else {
                MobileNativeSurface::AndroidNativeWindow {
                    window_ptr: raw_win as usize,
                }
            };
            let ok = eng.attach_video_surface(native, w, h, scale).is_ok();
            // SAFETY: Releases the reference acquired by `ANativeWindow_fromSurface`.
            unsafe {
                ANativeWindow_release(raw_win);
            }
            u8::from(ok)
        }
        #[cfg(not(target_os = "android"))]
        {
            let _ = env;
            let native = if ext_tex != 0 {
                MobileNativeSurface::AndroidExternalOesWindow {
                    window_ptr: 0x1000,
                    external_tex_id: ext_tex,
                }
            } else {
                MobileNativeSurface::AndroidNativeWindow { window_ptr: 0x1000 }
            };
            u8::from(eng.attach_video_surface(native, w, h, scale).is_ok())
        }
    })
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_com_yomage_unbezel_UnbezelNative_nativeResizeVideoSurface(
    _env: JNIEnv<'_>,
    _class: JClass<'_>,
    width: jint,
    height: jint,
    scale: jfloat,
) {
    catch_jni_void(|| {
        if let Ok(eng) = current_engine() {
            let _ = eng.resize_video_surface(width.max(1) as u32, height.max(1) as u32, scale);
        }
    });
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_com_yomage_unbezel_UnbezelNative_nativeDetachVideoSurface(
    _env: JNIEnv<'_>,
    _class: JClass<'_>,
) {
    catch_jni_void(|| {
        if let Ok(eng) = current_engine() {
            eng.detach_video_surface_sync();
        }
    });
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_com_yomage_unbezel_UnbezelNative_nativeSetAndroidOesTransform(
    env: JNIEnv<'_>,
    _class: JClass<'_>,
    matrix: JFloatArray<'_>,
) {
    catch_jni_void(|| {
        if matrix.is_null() {
            return;
        }
        let Ok(len) = env.get_array_length(&matrix) else {
            return;
        };
        if len < 16 {
            return;
        }
        let mut buf = [0.0f32; 16];
        if env.get_float_array_region(&matrix, 0, &mut buf).is_ok()
            && let Ok(eng) = current_engine()
        {
            eng.set_android_oes_transform_matrix(buf);
        }
    });
}

#[unsafe(no_mangle)]
#[allow(clippy::too_many_arguments)]
pub extern "system" fn Java_com_yomage_unbezel_UnbezelNative_nativeSetViewportTransform(
    _env: JNIEnv<'_>,
    _class: JClass<'_>,
    zoom: jfloat,
    pan_x: jfloat,
    pan_y: jfloat,
    magnifier_active: jboolean,
    magnifier_x: jfloat,
    magnifier_y: jfloat,
    magnifier_zoom: jfloat,
) {
    catch_jni_void(|| {
        if let Ok(eng) = current_engine() {
            eng.set_viewport_transform(
                ViewportTransform {
                    zoom,
                    pan_x,
                    pan_y,
                    magnifier_active: magnifier_active != 0,
                    magnifier_x,
                    magnifier_y,
                    magnifier_zoom,
                }
                .sanitized(),
            );
        }
    });
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_com_yomage_unbezel_UnbezelNative_nativeReportVblank(
    _env: JNIEnv<'_>,
    _class: JClass<'_>,
    delta_us: jlong,
    period_us: jlong,
) {
    catch_jni_void(|| {
        if let Ok(eng) = current_engine() {
            eng.report_vblank(delta_us.max(0) as u64, period_us.max(0) as u64);
        }
    });
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_com_yomage_unbezel_UnbezelNative_nativeSetRelativeLock(
    _env: JNIEnv<'_>,
    _class: JClass<'_>,
    route_token: jlong,
    locked: jboolean,
) {
    catch_jni_void(|| {
        if let Ok(eng) = current_engine() {
            let _ = eng.set_remote_relative_pointer_lock_by_token(
                route_token.cast_unsigned(),
                locked != 0,
            );
        }
    });
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_com_yomage_unbezel_UnbezelNative_nativeSendPointerDelta(
    _env: JNIEnv<'_>,
    _class: JClass<'_>,
    route_token: jlong,
    dx: jfloat,
    dy: jfloat,
) {
    catch_jni_void(|| {
        if let Ok(eng) = current_engine() {
            let _ = eng.send_remote_pointer_delta_by_token(route_token.cast_unsigned(), dx, dy);
        }
    });
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_com_yomage_unbezel_UnbezelNative_nativeSendRelativeMouseButton(
    _env: JNIEnv<'_>,
    _class: JClass<'_>,
    route_token: jlong,
    button: jint,
    down: jboolean,
) {
    catch_jni_void(|| {
        if let Ok(eng) = current_engine() {
            let _ = eng.send_remote_relative_mouse_button_by_token(
                route_token.cast_unsigned(),
                button.clamp(0, 4) as u8,
                down != 0,
            );
        }
    });
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_com_yomage_unbezel_UnbezelNative_nativeSendRelativeScroll(
    _env: JNIEnv<'_>,
    _class: JClass<'_>,
    route_token: jlong,
    dx: jfloat,
    dy: jfloat,
) {
    catch_jni_void(|| {
        if let Ok(eng) = current_engine() {
            let _ = eng.send_remote_relative_scroll_by_token(route_token.cast_unsigned(), dx, dy);
        }
    });
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_com_yomage_unbezel_UnbezelNative_nativeSendInputText(
    mut env: JNIEnv<'_>,
    _class: JClass<'_>,
    text: JString<'_>,
) {
    catch_jni_void(|| {
        if text.is_null() {
            return;
        }
        let Ok(text_s) = env.get_string(&text) else {
            return;
        };
        let text_str: String = text_s.into();
        if text_str.is_empty() {
            return;
        }
        if let Ok(eng) = current_engine() {
            let _ = eng.send_remote_input_text_active(text_str);
        }
    });
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_com_yomage_unbezel_UnbezelNative_nativeGetLatestCursor(
    env: JNIEnv<'_>,
    _class: JClass<'_>,
    out_buf: JFloatArray<'_>,
) -> jboolean {
    catch_jni(0, || {
        let Ok(eng) = current_engine() else {
            return 0;
        };
        let cursor = eng.latest_usp_cursor();
        if !out_buf.is_null()
            && let Ok(len) = env.get_array_length(&out_buf)
            && len >= 4
        {
            let shape_lo = (cursor.shape_id & 0xFFFF_FFFF) as u32;
            let vals = [
                cursor.x as f32,
                cursor.y as f32,
                if cursor.visible { 1.0 } else { 0.0 },
                shape_lo as f32,
            ];
            let _ = env.set_float_array_region(&out_buf, 0, &vals);
        }
        u8::from(cursor.session_id != 0)
    })
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_com_yomage_unbezel_UnbezelNative_nativeShutdown(
    _env: JNIEnv<'_>,
    _class: JClass<'_>,
) {
    catch_jni_void(|| {
        let _life_guard = lifecycle_lock().lock().ok();
        let prev = engine_cell().lock().ok().and_then(|mut g| g.take());
        if let Some(eng) = prev {
            eng.shutdown();
            drop(eng);
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn jni_panic_boundary_returns_safe_fallbacks_instead_of_aborting() {
        assert_eq!(catch_jni(-1_i64, || panic!("synthetic jni panic")), -1);
        catch_jni_void(|| panic!("synthetic jni void panic"));
    }

    #[test]
    fn device_notification_builders_enforce_metadata_only_and_bounds() {
        let notif = build_android_device_notification(
            "and-0123456789abcdef".to_owned(),
            "com.tencent.mm".to_owned(),
            "微信".to_owned(),
            3,
            1_765_000_000_000,
        );
        assert_eq!(notif.unread_count, Some(3));
        assert_eq!(notif.summary, None);
        assert_eq!(notif.kind, NotificationKind::AppAlert);
        assert_eq!(notif.timestamp_ms, 1_765_000_000_000);
        assert!(notif.is_valid());

        let zero_unread = build_android_device_notification(
            "and-1".to_owned(),
            "com.tencent.mm".to_owned(),
            "微信".to_owned(),
            0,
            -5,
        );
        assert_eq!(zero_unread.unread_count, None);
        assert_eq!(zero_unread.timestamp_ms, 0);

        let dismiss = build_android_device_notification_dismiss(
            "and-1".to_owned(),
            "   ".to_owned(),
            1_765_000_000_500,
        );
        assert_eq!(dismiss.notification_id.as_deref(), Some("and-1"));
        assert_eq!(dismiss.app_id, None);
        assert!(dismiss.is_valid());
    }
}
