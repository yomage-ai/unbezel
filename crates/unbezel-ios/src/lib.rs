//! iOS / iPadOS C-ABI static library (`libunbezel_ios.a` -> `UnbezelCore.xcframework`)
//! embedding `unbezel`'s QUIC 3-lane transport, lazy clipboard, BLAKE3 Spatial Shelf,
//! and remote desktop preview / control engine.

#![allow(unsafe_code)]

mod bridge;

use crate::bridge::{IosPlatformBridge, UnbezelEventCallback};
use serde_json::json;
use std::ffi::{CStr, CString, c_char, c_void};
use std::{
    path::PathBuf,
    sync::{Arc, Mutex, OnceLock},
};
use tokio::runtime::Runtime;
use unbezel_proto::{DeviceCapabilities, DeviceId, DeviceInfo, DeviceRole, DisplaySpec, Platform};
use unbezel_runtime::{mobile_link, mobile_space::MobileSpace, split_platform_bundle};

struct IosEngine {
    personal: MobileSpace,
    bridge: Arc<IosPlatformBridge>,
    _rt: Runtime,
}

static ENGINE: OnceLock<Mutex<Option<IosEngine>>> = OnceLock::new();

fn engine_cell() -> &'static Mutex<Option<IosEngine>> {
    ENGINE.get_or_init(|| Mutex::new(None))
}

fn read_c_str(ptr: *const c_char) -> String {
    if ptr.is_null() {
        return String::new();
    }
    // SAFETY: Caller passes a valid NUL-terminated UTF-8 string (or NULL, checked above).
    unsafe { CStr::from_ptr(ptr) }
        .to_string_lossy()
        .into_owned()
}

fn into_c_string(s: &str) -> *mut c_char {
    let clean = s.replace('\0', "");
    CString::new(clean)
        .unwrap_or_else(|_| CString::new("{}").expect("static json"))
        .into_raw()
}

fn json_result(res: Result<serde_json::Value, String>) -> *mut c_char {
    let out = match res {
        Ok(val) => val.to_string(),
        Err(e) => json!({ "ok": false, "error": e }).to_string(),
    };
    into_c_string(&out)
}

/// Frees a C string previously returned by an `unbezel_ios_*` FFI function.
///
/// # Safety
/// `ptr` must either be null or a pointer returned by an `unbezel_ios_*` function that has not
/// already been freed.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn unbezel_ios_free_string(ptr: *mut c_char) {
    if !ptr.is_null() {
        // SAFETY: `ptr` was allocated by `into_c_string` via `CString::into_raw`.
        unsafe {
            let _ = CString::from_raw(ptr);
        }
    }
}

#[unsafe(no_mangle)]
#[allow(clippy::too_many_arguments)]
pub extern "C" fn unbezel_ios_init(
    device_id: *const c_char,
    device_name: *const c_char,
    width_px: u32,
    height_px: u32,
    phys_w_mm: f32,
    phys_h_mm: f32,
    scale_factor: f32,
    role: *const c_char,
    inbox_dir: *const c_char,
    callback: Option<UnbezelEventCallback>,
    user_data: *mut c_void,
) -> *mut c_char {
    let id_str = read_c_str(device_id);
    let name_str = read_c_str(device_name);
    let role_str = read_c_str(role);
    let inbox_str = read_c_str(inbox_dir);

    let res = init_inner(
        &id_str,
        &name_str,
        width_px,
        height_px,
        phys_w_mm,
        phys_h_mm,
        scale_factor,
        &role_str,
        &inbox_str,
        callback,
        user_data as usize,
    );
    json_result(res)
}

#[allow(clippy::too_many_arguments)]
fn init_inner(
    device_id: &str,
    device_name: &str,
    width_px: u32,
    height_px: u32,
    phys_w_mm: f32,
    phys_h_mm: f32,
    scale_factor: f32,
    role_str: &str,
    inbox_dir: &str,
    callback: Option<UnbezelEventCallback>,
    user_data: usize,
) -> Result<serde_json::Value, String> {
    let clean_id = match device_id.trim() {
        "" => "ios-device",
        id => id,
    };
    let clean_name = if device_name.trim().is_empty() {
        format!("iOS ({clean_id})")
    } else {
        device_name.trim().to_owned()
    };
    let inbox = PathBuf::from(match inbox_dir.trim() {
        "" => ".",
        path => path,
    });
    std::fs::create_dir_all(&inbox).map_err(|e| format!("无法创建收件目录: {e}"))?;

    let display = DisplaySpec {
        pixel_width: width_px.max(1),
        pixel_height: height_px.max(1),
        physical_width_mm: phys_w_mm.max(40.0),
        physical_height_mm: phys_h_mm.max(40.0),
        scale_factor: scale_factor.max(1.0),
    };

    // Default to `Pocket` on iOS/iPadOS so connecting never steals desktop mouse focus on edge crossing.
    let dev_role = match role_str.to_ascii_lowercase().as_str() {
        "display" => DeviceRole::Display,
        "portal" => DeviceRole::Portal,
        "control" => DeviceRole::Control,
        _ => DeviceRole::Pocket,
    };
    let mut caps = DeviceCapabilities::mobile_pocket();
    caps.display_sink = dev_role == DeviceRole::Display;

    let local_device = DeviceInfo::new(
        DeviceId::new(clean_id),
        clean_name,
        Platform::Ios,
        dev_role,
        display,
        caps,
    );
    let id_path = inbox
        .parent()
        .unwrap_or(&inbox)
        .join("unbezel-identity.json");
    let (identity, space) = MobileSpace::load(&id_path, clean_id)?;
    let fingerprint = identity.fingerprint().to_string();
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .map_err(|e| format!("build tokio runtime: {e}"))?;

    let (bridge, bundle) = IosPlatformBridge::new(callback, user_data, display);
    let (services, _) = split_platform_bundle(bundle)?;

    let mut guard = engine_cell().lock().expect("engine lock");
    drop(guard.take());

    bridge.emit_log(
        "ok",
        &format!(
            "Unbezel iOS 引擎就绪 | ID={clean_id} | Role={dev_role:?} | {}x{}px ({:.0}x{:.0}mm) | FP={fingerprint}",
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
            inbox,
            move |event| output.emit_event(&event),
        )?
    };
    let personal_info = personal.info();
    *guard = Some(IosEngine {
        personal,
        bridge,
        _rt: rt,
    });

    Ok(json!({
        "ok": true,
        "fingerprint": fingerprint,
        "personal": personal_info,
        "role": format!("{dev_role:?}"),
    }))
}

#[unsafe(no_mangle)]
pub extern "C" fn unbezel_ios_push_clipboard(text: *const c_char) {
    let val = read_c_str(text);
    if val.is_empty() {
        return;
    }
    if let Ok(guard) = engine_cell().lock()
        && let Some(eng) = guard.as_ref()
    {
        eng.bridge.update_local_clipboard(val);
        let _ = eng.personal.request(r#"{"action":"publish"}"#);
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn unbezel_ios_set_allow_agent(allow_agent: bool) {
    if let Ok(guard) = engine_cell().lock()
        && let Some(eng) = guard.as_ref()
    {
        let _ = eng
            .personal
            .request(&json!({"action":"permission", "allow":allow_agent}).to_string());
        eng.bridge.emit_log(
            if allow_agent { "warn" } else { "info" },
            if allow_agent {
                "已开启远端 AI 应用内截屏与状态读取"
            } else {
                "已关闭远端 AI 访问"
            },
        );
    }
}

/// Completes an in-flight screenshot request initiated by the Rust runtime.
///
/// # Safety
/// If `png_ptr` is non-null, it must point to at least `png_len` readable bytes for the duration
/// of this call. If `error_msg` is non-null, it must point to a valid NUL-terminated C string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn unbezel_ios_complete_screenshot(
    request_id: u64,
    png_ptr: *const u8,
    png_len: usize,
    width: u32,
    height: u32,
    error_msg: *const c_char,
) {
    let err_str = read_c_str(error_msg);
    let result = if !err_str.is_empty() {
        Err(err_str)
    } else if png_ptr.is_null() || png_len == 0 {
        Err("empty screenshot buffer".to_owned())
    } else {
        // SAFETY: Caller guarantees `png_ptr` points to `png_len` readable bytes during this call.
        let bytes = unsafe { std::slice::from_raw_parts(png_ptr, png_len) }.to_vec();
        Ok((width.max(1), height.max(1), bytes))
    };

    if let Ok(guard) = engine_cell().lock()
        && let Some(eng) = guard.as_ref()
    {
        eng.bridge.complete_screenshot(request_id, result);
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn unbezel_ios_detect_lan_ip() -> *mut c_char {
    let ip = mobile_link::detect_lan_ip();
    into_c_string(&json!({ "ip": ip }).to_string())
}

fn personal_request(raw: &str) -> Result<serde_json::Value, String> {
    let guard = engine_cell().lock().map_err(|_| "engine lock")?;
    let eng = guard.as_ref().ok_or("engine not initialized")?;
    eng.personal.request(raw)
}

#[unsafe(no_mangle)]
pub extern "C" fn unbezel_ios_personal(request: *const c_char) -> *mut c_char {
    json_result(personal_request(&read_c_str(request)))
}

#[cfg(test)]
mod tests {
    use super::*;

    extern "C" fn test_callback(event_json: *const c_char, user_data: *mut c_void) {
        let s = read_c_str(event_json);
        let events = unsafe { &*(user_data.cast::<Mutex<Vec<String>>>()) };
        events.lock().expect("events lock").push(s);
    }

    #[test]
    fn c_abi_init_starts_personal_listener_and_returns_lan_ip() {
        let collected = Box::new(Mutex::new(Vec::<String>::new()));
        let user_ptr = std::ptr::from_ref(&*collected).cast_mut().cast::<c_void>();

        let id = CString::new("ipad-test").unwrap();
        let name = CString::new("iPad Air M4").unwrap();
        let role = CString::new("pocket").unwrap();
        let inbox = CString::new(
            std::env::temp_dir()
                .join("unbezel-ios-test")
                .to_string_lossy()
                .as_ref(),
        )
        .unwrap();

        let init_ptr = unbezel_ios_init(
            id.as_ptr(),
            name.as_ptr(),
            2360,
            1640,
            247.0,
            178.0,
            2.0,
            role.as_ptr(),
            inbox.as_ptr(),
            Some(test_callback),
            user_ptr,
        );
        let init_json: serde_json::Value =
            serde_json::from_str(&read_c_str(init_ptr)).expect("valid init json");
        unsafe { unbezel_ios_free_string(init_ptr) };
        assert_eq!(init_json["ok"], true);
        assert_eq!(init_json["role"], "Pocket");

        assert!(init_json["personal"]["port"].as_u64().unwrap_or(0) > 0);

        let ip_ptr = unbezel_ios_detect_lan_ip();
        let ip_json: serde_json::Value =
            serde_json::from_str(&read_c_str(ip_ptr)).expect("valid ip json");
        unsafe { unbezel_ios_free_string(ip_ptr) };
        assert!(ip_json.get("ip").is_some());

        // Clear engine before dropping `collected` so no late callback touches freed memory.
        *engine_cell().lock().expect("engine lock") = None;
        assert!(!collected.lock().expect("events lock").is_empty());
    }
}
