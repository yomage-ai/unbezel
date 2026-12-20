//! iOS / iPadOS C-ABI static library (`libunbezel_ios.a` -> `UnbezelCore.xcframework`)
//! embedding `unbezel`'s QUIC 3-lane transport, lazy clipboard, BLAKE3 Spatial Shelf,
//! and remote desktop preview / control engine.

#![allow(unsafe_code)]

mod bridge;

use crate::bridge::{IosPlatformBridge, UnbezelEventCallback};
use serde_json::json;
use std::collections::HashSet;
use std::ffi::{CStr, CString, c_char, c_void};
use std::{
    net::SocketAddr,
    path::PathBuf,
    sync::{Arc, Mutex, OnceLock},
    time::Duration,
};
use tokio::runtime::Runtime;
use unbezel_proto::{DeviceCapabilities, DeviceId, DeviceInfo, DeviceRole, DisplaySpec, Platform};
use unbezel_runtime::{
    extract_sms_otp, mobile_link,
    mobile_space::{MobileSpace, push_otp_oneshot_detailed, push_otp_oneshot_with_space},
    split_platform_bundle,
};

struct IosEngine {
    personal: MobileSpace,
    bridge: Arc<IosPlatformBridge>,
    rt: Runtime,
}

static ENGINE: OnceLock<Mutex<Option<IosEngine>>> = OnceLock::new();
/// Serializes cold-start roster access in one-shot `AppIntents` against `init_inner`
/// so two independent `PersonalSpace` instances never open or write the on-disk roster concurrently.
static ROSTER_LOCK: OnceLock<Mutex<()>> = OnceLock::new();

fn engine_cell() -> &'static Mutex<Option<IosEngine>> {
    ENGINE.get_or_init(|| Mutex::new(None))
}

fn roster_lock() -> &'static Mutex<()> {
    ROSTER_LOCK.get_or_init(|| Mutex::new(()))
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
    let _roster_guard = roster_lock().lock().map_err(|_| "roster lock")?;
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
        rt,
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
        let seq = eng.bridge.update_local_clipboard(val);
        let _ = eng
            .personal
            .request(&json!({"action":"publish", "sequence": seq}).to_string());
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn unbezel_ios_extract_otp(text: *const c_char) -> *mut c_char {
    let raw = read_c_str(text);
    let out = match extract_sms_otp(&raw) {
        Some(otp) => json!({
            "found": true,
            "code": otp.code,
            "sender": otp.sender,
        }),
        None => json!({ "found": false }),
    };
    into_c_string(&out.to_string())
}

fn snapshot_live_engine() -> Option<(MobileSpace, Arc<IosPlatformBridge>, tokio::runtime::Handle)> {
    engine_cell().lock().ok().and_then(|guard| {
        guard.as_ref().map(|eng| {
            (
                eng.personal.clone(),
                Arc::clone(&eng.bridge),
                eng.rt.handle().clone(),
            )
        })
    })
}

fn push_otp_live(code: &str, sender: Option<&str>) -> Result<usize, String> {
    let (personal, _bridge, handle) =
        snapshot_live_engine().ok_or_else(|| "engine not initialized".to_owned())?;
    // Keep sensitive OTP payloads separate from ordinary clipboard bridge state.
    handle.block_on(personal.push_otp(code.to_owned(), sender.map(str::to_owned)))
}

#[unsafe(no_mangle)]
pub extern "C" fn unbezel_ios_push_otp(
    code: *const c_char,
    sender: *const c_char,
) -> *mut c_char {
    let code_str = read_c_str(code);
    let sender_raw = read_c_str(sender);
    let clean_sender = (!sender_raw.trim().is_empty()).then(|| sender_raw.trim().to_owned());
    let res = push_otp_live(&code_str, clean_sender.as_deref())
        .map(|sent| json!({ "ok": true, "sent": sent }));
    json_result(res)
}

#[allow(clippy::too_many_arguments)]
fn run_live_or_shared_oneshot(
    personal: &MobileSpace,
    bridge: &Arc<IosPlatformBridge>,
    handle: &tokio::runtime::Handle,
    local_device: DeviceInfo,
    code_str: String,
    clean_sender: Option<String>,
    extra_nearby: Vec<(String, SocketAddr)>,
    exclude_fps: HashSet<String>,
    budget: Duration,
) -> Result<serde_json::Value, String> {
    let space = personal.space();
    if !space.joined() || space.is_blocked() {
        // Fail closed against the authoritative live space; never re-open an older on-disk roster.
        return Ok(json!({
            "ok": true,
            "sent": 0,
            "confirmed_fps": [],
            "remaining": 0,
            "blocked": space.is_blocked(),
            "mode": "blocked",
        }));
    }

    let mut newly_confirmed: Vec<String> = Vec::new();
    let mut all_excluded = exclude_fps;
    let mut used_live = false;

    if all_excluded.is_empty() && extra_nearby.is_empty() {
        let _ = bridge;
        if let Ok(live_report) =
            handle.block_on(personal.push_otp_confirmed(code_str.clone(), clean_sender.clone()))
            && !live_report.confirmed_fps.is_empty()
        {
            used_live = true;
            for fp in live_report.confirmed_fps {
                all_excluded.insert(fp.clone());
                newly_confirmed.push(fp);
            }
        }
    }
    // Always recompute remaining eligible peers from the authoritative live roster so a
    // live actor timeout or transport error never suppresses cached/Bonjour fallback.
    let mut remaining = space
        .devices()
        .into_iter()
        .filter(|m| !m.paused && !all_excluded.contains(&m.fingerprint.to_ascii_lowercase()))
        .count();

    let mut used_oneshot = false;
    if remaining > 0 {
        let oneshot_report = handle.block_on(push_otp_oneshot_with_space(
            personal.identity(),
            space,
            local_device,
            code_str,
            clean_sender,
            extra_nearby,
            all_excluded,
            budget,
        ))?;
        if !oneshot_report.confirmed_fps.is_empty() {
            used_oneshot = true;
            newly_confirmed.extend(oneshot_report.confirmed_fps);
        }
        remaining = oneshot_report.remaining_eligible;
    }

    let mode = match (used_live, used_oneshot) {
        (true, true) => "live+oneshot",
        (true, false) => "live",
        (false, _) => "oneshot",
    };
    Ok(json!({
        "ok": true,
        "sent": newly_confirmed.len(),
        "confirmed_fps": newly_confirmed,
        "remaining": remaining,
        "blocked": false,
        "mode": mode,
    }))
}

#[unsafe(no_mangle)]
#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
pub extern "C" fn unbezel_ios_push_otp_oneshot(
    inbox_dir: *const c_char,
    device_id: *const c_char,
    device_name: *const c_char,
    code: *const c_char,
    sender: *const c_char,
    nearby_json: *const c_char,
    exclude_fps_json: *const c_char,
    timeout_ms: u32,
) -> *mut c_char {
    let inbox_str = read_c_str(inbox_dir);
    let id_str = read_c_str(device_id);
    let name_str = read_c_str(device_name);
    let code_str = read_c_str(code);
    let sender_raw = read_c_str(sender);
    let nearby_raw = read_c_str(nearby_json);
    let exclude_raw = read_c_str(exclude_fps_json);
    let clean_sender = (!sender_raw.trim().is_empty()).then(|| sender_raw.trim().to_owned());

    let res = (|| -> Result<serde_json::Value, String> {
        if code_str.trim().is_empty() {
            return Err("empty otp code".into());
        }

        let clean_id = match id_str.trim() {
            "" => "ios-device",
            id => id,
        };
        let clean_name = if name_str.trim().is_empty() {
            format!("iOS ({clean_id})")
        } else {
            name_str.trim().to_owned()
        };
        let inbox = PathBuf::from(match inbox_str.trim() {
            "" => ".",
            path => path,
        });
        let id_path = inbox
            .parent()
            .unwrap_or(&inbox)
            .join("unbezel-identity.json");
        let local_device = DeviceInfo::new(
            DeviceId::new(clean_id),
            clean_name,
            Platform::Ios,
            DeviceRole::Pocket,
            DisplaySpec {
                pixel_width: 1179,
                pixel_height: 2556,
                physical_width_mm: 65.0,
                physical_height_mm: 141.0,
                scale_factor: 3.0,
            },
            DeviceCapabilities::mobile_pocket(),
        );

        let mut extra_nearby: Vec<(String, SocketAddr)> = Vec::new();
        if !nearby_raw.trim().is_empty()
            && let Ok(serde_json::Value::Array(items)) = serde_json::from_str(&nearby_raw)
        {
            for item in items {
                if let (Some(c), Some(a)) = (
                    item.get("code").and_then(|v| v.as_str()),
                    item.get("addr").and_then(|v| v.as_str()),
                ) && let Ok(sock) = a.parse::<SocketAddr>()
                {
                    extra_nearby.push((c.to_owned(), sock));
                }
            }
        }

        let mut exclude_fps: HashSet<String> = HashSet::new();
        if !exclude_raw.trim().is_empty()
            && let Ok(serde_json::Value::Array(items)) = serde_json::from_str(&exclude_raw)
        {
            for item in items {
                if let Some(fp) = item.as_str() {
                    let norm = fp.trim().to_ascii_lowercase();
                    if !norm.is_empty() {
                        exclude_fps.insert(norm);
                    }
                }
            }
        }

        let budget = Duration::from_millis(u64::from(timeout_ms.clamp(1000, 15_000)));

        // 1. If the live engine is running, always reuse its authoritative PersonalSpace.
        if let Some((personal, bridge, handle)) = snapshot_live_engine() {
            return run_live_or_shared_oneshot(
                &personal,
                &bridge,
                &handle,
                local_device,
                code_str,
                clean_sender,
                extra_nearby,
                exclude_fps,
                budget,
            );
        }

        // 2. Cold-start path: serialize disk roster access against `init_inner`.
        let roster_guard = roster_lock().lock().map_err(|_| "roster lock")?;
        if let Some((personal, bridge, handle)) = snapshot_live_engine() {
            drop(roster_guard);
            return run_live_or_shared_oneshot(
                &personal,
                &bridge,
                &handle,
                local_device,
                code_str,
                clean_sender,
                extra_nearby,
                exclude_fps,
                budget,
            );
        }

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|e| format!("build oneshot runtime: {e}"))?;
        let report = rt.block_on(push_otp_oneshot_detailed(
            &id_path,
            local_device,
            code_str,
            clean_sender,
            extra_nearby,
            exclude_fps,
            budget,
        ))?;
        Ok(json!({
            "ok": true,
            "sent": report.confirmed_fps.len(),
            "confirmed_fps": report.confirmed_fps,
            "remaining": report.remaining_eligible,
            "blocked": false,
            "mode": "oneshot",
        }))
    })();

    json_result(res)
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

    #[test]
    fn c_abi_extract_otp_parses_sms_and_ignores_plain_text() {
        let sms = CString::new("【招商银行】您的登录验证码为 839201，5分钟内有效。").unwrap();
        let ptr = unbezel_ios_extract_otp(sms.as_ptr());
        let parsed: serde_json::Value =
            serde_json::from_str(&read_c_str(ptr)).expect("valid otp json");
        unsafe { unbezel_ios_free_string(ptr) };
        assert_eq!(parsed["found"], true);
        assert_eq!(parsed["code"], "839201");
        assert_eq!(parsed["sender"], "招商银行");

        let plain = CString::new("今晚一起吃饭吗").unwrap();
        let plain_ptr = unbezel_ios_extract_otp(plain.as_ptr());
        let plain_json: serde_json::Value =
            serde_json::from_str(&read_c_str(plain_ptr)).expect("valid plain json");
        unsafe { unbezel_ios_free_string(plain_ptr) };
        assert_eq!(plain_json["found"], false);
    }
}
