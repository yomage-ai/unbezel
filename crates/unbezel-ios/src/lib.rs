//! Thin iOS / iPadOS C-ABI static library (`libunbezel_ios.a` -> `UnbezelCore.xcframework`)
//! delegating runtime, platform bridge, and authoritative mobile UI state projection
//! to [`unbezel_mobile::MobileEngine`].

#![allow(unsafe_code)]

mod bridge;

use std::{
    collections::{HashMap, HashSet},
    ffi::{CStr, CString, c_char, c_void},
    net::SocketAddr,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, OnceLock},
    time::Duration,
};

use serde_json::json;
use unbezel_mobile::{
    MobileBridgeConfig, MobileEngine, MobileEngineConfig, MobileNativeSurface, MobileUiConfig,
    ViewportTransform,
};
use unbezel_proto::{
    DeviceCapabilities, DeviceId, DeviceInfo, DeviceNotification, DeviceNotificationDismiss,
    DeviceRole, DisplaySpec, NotificationKind, Platform,
};
use unbezel_runtime::{
    clipboard_pull::{
        ClipboardPullPreference, DEFAULT_CLIPBOARD_PULL_BYTES, is_image_mime,
        write_pulled_clipboard_image,
    },
    extract_sms_otp, mobile_link,
    mobile_space::{
        DesktopClipboardFetchReport, DesktopClipboardFetchStatus, MobileSpace,
        clipboard_monotonic_now_ms, fetch_desktop_clipboard_oneshot_detailed,
        fetch_desktop_clipboard_oneshot_with_live_guard, merge_desktop_clipboard_reports,
        push_otp_oneshot_detailed, push_otp_oneshot_with_space,
    },
};

use crate::bridge::{IosHostSink, UnbezelEventCallback, UnbezelFrameCallback};

static ENGINE: OnceLock<Mutex<Option<Arc<MobileEngine>>>> = OnceLock::new();
/// Serializes cold-start roster access in one-shot `AppIntents` against `init_inner`
/// so two independent `PersonalSpace` instances never open or write the on-disk roster concurrently.
static ROSTER_LOCK: OnceLock<Mutex<()>> = OnceLock::new();

fn engine_cell() -> &'static Mutex<Option<Arc<MobileEngine>>> {
    ENGINE.get_or_init(|| Mutex::new(None))
}

fn current_engine() -> Result<Arc<MobileEngine>, String> {
    let guard = engine_cell().lock().map_err(|_| "engine lock".to_owned())?;
    guard
        .as_ref()
        .map(Arc::clone)
        .ok_or_else(|| "engine not initialized".to_owned())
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

fn catch_ffi<T>(fallback: T, f: impl FnOnce() -> T) -> T {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)).unwrap_or(fallback)
}

fn catch_ffi_void(f: impl FnOnce()) {
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(f));
}

fn catch_ffi_json(f: impl FnOnce() -> *mut c_char) -> *mut c_char {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)).unwrap_or_else(|_| {
        into_c_string(r#"{"ok":false,"error":"internal panic across iOS FFI"}"#)
    })
}

/// Frees a C string previously returned by an `unbezel_ios_*` FFI function.
///
/// # Safety
/// `ptr` must either be null or a pointer returned by an `unbezel_ios_*` function that has not
/// already been freed.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn unbezel_ios_free_string(ptr: *mut c_char) {
    catch_ffi_void(|| {
        if !ptr.is_null() {
            // SAFETY: `ptr` was allocated by `into_c_string` via `CString::into_raw`.
            unsafe {
                let _ = CString::from_raw(ptr);
            }
        }
    });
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
    catch_ffi_json(|| {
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
    })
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
    let startup_log = format!(
        "Unbezel iOS 引擎就绪 | ID={clean_id} | Role={dev_role:?} | {}x{}px ({:.0}x{:.0}mm) | FP={{fp}}",
        display.pixel_width,
        display.pixel_height,
        display.physical_width_mm,
        display.physical_height_mm
    );

    let _roster_guard = roster_lock().lock().map_err(|_| "roster lock")?;
    let previous = {
        let mut guard = engine_cell().lock().map_err(|_| "engine lock".to_owned())?;
        guard.take()
    };
    if let Some(prev) = previous {
        prev.shutdown();
        drop(prev);
    }

    let sink = Arc::new(IosHostSink::new(callback, user_data));
    let (engine, summary) = MobileEngine::start(
        MobileEngineConfig {
            local_device,
            inbox_dir: inbox,
            bridge: MobileBridgeConfig {
                platform_label: "iOS",
                log_lazy_clipboard_offer: false,
                screenshot_timeout_message: "iOS in-app screenshot timed out (keep Unbezel in foreground to capture)",
            },
            ui: MobileUiConfig::ios(),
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
        "role": format!("{dev_role:?}"),
    }))
}

#[unsafe(no_mangle)]
pub extern "C" fn unbezel_ios_dispatch_action(action_json: *const c_char) -> *mut c_char {
    catch_ffi_json(|| {
        let raw = read_c_str(action_json);
        let res = current_engine().and_then(|eng| eng.dispatch_action(&raw));
        json_result(res)
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn unbezel_ios_get_snapshot() -> *mut c_char {
    catch_ffi_json(|| {
        let res = current_engine().and_then(|eng| eng.snapshot_value());
        json_result(res)
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn unbezel_ios_push_clipboard(text: *const c_char, manual: bool) -> bool {
    catch_ffi(false, || {
        let val = read_c_str(text);
        if val.is_empty() {
            return false;
        }
        current_engine().is_ok_and(|eng| eng.push_clipboard(val, manual))
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn unbezel_ios_extract_otp(text: *const c_char) -> *mut c_char {
    catch_ffi_json(|| {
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
    })
}

fn snapshot_live_engine() -> Option<(MobileSpace, tokio::runtime::Handle)> {
    engine_cell().lock().ok().and_then(|guard| {
        guard
            .as_ref()
            .map(|eng| (eng.personal_handle(), eng.runtime_handle()))
    })
}

fn push_otp_live(code: &str, sender: Option<&str>) -> Result<usize, String> {
    let (personal, handle) =
        snapshot_live_engine().ok_or_else(|| "engine not initialized".to_owned())?;
    handle.block_on(personal.push_otp(code.to_owned(), sender.map(str::to_owned)))
}

#[unsafe(no_mangle)]
pub extern "C" fn unbezel_ios_push_otp(code: *const c_char, sender: *const c_char) -> *mut c_char {
    catch_ffi_json(|| {
        let code_str = read_c_str(code);
        let sender_raw = read_c_str(sender);
        let clean_sender = (!sender_raw.trim().is_empty()).then(|| sender_raw.trim().to_owned());
        let res = push_otp_live(&code_str, clean_sender.as_deref())
            .map(|sent| json!({ "ok": true, "sent": sent }));
        json_result(res)
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn unbezel_ios_publish_device_notification(
    notification_id: *const c_char,
    app_id: *const c_char,
    app_name: *const c_char,
    unread_count: u32,
    timestamp_ms: u64,
) -> *mut c_char {
    catch_ffi_json(|| {
        let notification = DeviceNotification {
            notification_id: read_c_str(notification_id),
            app_id: read_c_str(app_id),
            app_name: read_c_str(app_name),
            unread_count: (unread_count > 0).then_some(unread_count),
            summary: None,
            kind: NotificationKind::AppAlert,
            timestamp_ms,
        };
        let res = current_engine()
            .and_then(|eng| eng.publish_device_notification(notification))
            .map(|()| json!({ "ok": true }));
        json_result(res)
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn unbezel_ios_dismiss_device_notification(
    notification_id: *const c_char,
    app_id: *const c_char,
    timestamp_ms: u64,
) -> *mut c_char {
    catch_ffi_json(|| {
        let nid = read_c_str(notification_id);
        let aid = read_c_str(app_id);
        let dismiss = DeviceNotificationDismiss {
            notification_id: (!nid.trim().is_empty()).then_some(nid),
            app_id: (!aid.trim().is_empty()).then_some(aid),
            timestamp_ms,
        };
        let res = current_engine()
            .and_then(|eng| eng.dismiss_device_notification(dismiss))
            .map(|()| json!({ "ok": true }));
        json_result(res)
    })
}

#[allow(clippy::too_many_arguments)]
fn run_live_or_shared_oneshot(
    personal: &MobileSpace,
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

    if all_excluded.is_empty()
        && extra_nearby.is_empty()
        && let Ok(live_report) =
            handle.block_on(personal.push_otp_confirmed(code_str.clone(), clean_sender.clone()))
        && !live_report.confirmed_fps.is_empty()
    {
        used_live = true;
        for fp in live_report.confirmed_fps {
            all_excluded.insert(fp.clone());
            newly_confirmed.push(fp);
        }
    }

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
    catch_ffi_json(|| {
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

            if let Some((personal, handle)) = snapshot_live_engine() {
                return run_live_or_shared_oneshot(
                    &personal,
                    &handle,
                    local_device,
                    code_str,
                    clean_sender,
                    extra_nearby,
                    exclude_fps,
                    budget,
                );
            }

            let roster_guard = roster_lock().lock().map_err(|_| "roster lock")?;
            if let Some((personal, handle)) = snapshot_live_engine() {
                drop(roster_guard);
                return run_live_or_shared_oneshot(
                    &personal,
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
    })
}

#[allow(clippy::too_many_lines)]
fn format_clipboard_fetch_report(
    report: DesktopClipboardFetchReport,
    output_dir: &Path,
    mode: &str,
) -> Result<serde_json::Value, String> {
    let remaining = report.remaining_eligible;
    let responded_fps = report.responded_fps;
    let live_fps = report.live_fps;
    let mut base = json!({
        "ok": true,
        "status": "offline",
        "kind": serde_json::Value::Null,
        "mime_type": serde_json::Value::Null,
        "file_path": serde_json::Value::Null,
        "text": serde_json::Value::Null,
        "byte_len": 0u64,
        "digest": serde_json::Value::Null,
        "source_fp": serde_json::Value::Null,
        "source_name": serde_json::Value::Null,
        "age_ms": serde_json::Value::Null,
        "responded_fps": responded_fps,
        "live_fps": live_fps,
        "remaining": remaining,
        "blocked": false,
        "mode": mode,
    });
    match report.status {
        DesktopClipboardFetchStatus::Fetched {
            mime_type,
            bytes,
            digest,
            source_fp,
            source_name,
            age_ms,
            copied_at_ms,
        } => {
            let effective_age_ms = copied_at_ms
                .map(|c| {
                    u64::try_from(clipboard_monotonic_now_ms().saturating_sub(c).max(0))
                        .unwrap_or(0)
                })
                .or(age_ms);
            base["status"] = json!("fetched");
            base["byte_len"] = json!(bytes.len() as u64);
            base["digest"] = json!(digest);
            base["source_fp"] = json!(source_fp);
            base["source_name"] = json!(source_name);
            base["age_ms"] = json!(effective_age_ms);
            if is_image_mime(&mime_type) {
                let path = write_pulled_clipboard_image(output_dir, &mime_type, &bytes)?;
                base["kind"] = json!("image");
                base["file_path"] = json!(path.to_string_lossy());
            } else {
                base["kind"] = json!("text");
                base["text"] = json!(String::from_utf8_lossy(&bytes).into_owned());
            }
            base["mime_type"] = json!(mime_type);
        }
        DesktopClipboardFetchStatus::Unchanged {
            mime_type,
            digest,
            byte_len,
            source_fp,
            source_name,
            age_ms,
            copied_at_ms,
        } => {
            let effective_age_ms = copied_at_ms
                .map(|c| {
                    u64::try_from(clipboard_monotonic_now_ms().saturating_sub(c).max(0))
                        .unwrap_or(0)
                })
                .or(age_ms);
            base["status"] = json!("unchanged");
            base["kind"] = json!(if is_image_mime(&mime_type) {
                "image"
            } else {
                "text"
            });
            base["mime_type"] = json!(mime_type);
            base["byte_len"] = json!(byte_len);
            base["digest"] = json!(digest);
            base["source_fp"] = json!(source_fp);
            base["source_name"] = json!(source_name);
            base["age_ms"] = json!(effective_age_ms);
        }
        DesktopClipboardFetchStatus::TooLarge {
            byte_len,
            source_fp,
            source_name,
        } => {
            base["status"] = json!("too_large");
            base["byte_len"] = json!(byte_len);
            base["source_fp"] = json!(source_fp);
            base["source_name"] = json!(source_name);
        }
        DesktopClipboardFetchStatus::Denied {
            source_fp,
            source_name,
        } => {
            base["status"] = json!("denied");
            base["source_fp"] = json!(source_fp);
            base["source_name"] = json!(source_name);
        }
        DesktopClipboardFetchStatus::Empty => {
            base["status"] = json!("empty");
        }
        DesktopClipboardFetchStatus::Offline => {
            base["status"] = json!("offline");
        }
        DesktopClipboardFetchStatus::Blocked => {
            base["status"] = json!("blocked");
            base["responded_fps"] = json!([]);
            base["live_fps"] = json!([]);
            base["remaining"] = json!(0);
            base["blocked"] = json!(true);
        }
    }
    Ok(base)
}

#[allow(clippy::too_many_arguments)]
fn run_live_or_shared_clipboard_pull(
    personal: &MobileSpace,
    handle: &tokio::runtime::Handle,
    local_device: DeviceInfo,
    output_dir: &Path,
    prefer: ClipboardPullPreference,
    known_digests: HashMap<String, String>,
    target_query: Option<String>,
    max_bytes: u64,
    extra_nearby: Vec<(String, SocketAddr)>,
    exclude_fps: HashSet<String>,
    budget: Duration,
) -> Result<serde_json::Value, String> {
    let space = personal.space();
    if !space.joined() || space.is_blocked() {
        return format_clipboard_fetch_report(
            DesktopClipboardFetchReport {
                status: DesktopClipboardFetchStatus::Blocked,
                responded_fps: Vec::new(),
                live_fps: Vec::new(),
                remaining_eligible: 0,
            },
            output_dir,
            "blocked",
        );
    }

    let deadline = std::time::Instant::now() + budget;
    let mut all_excluded = exclude_fps;
    let mut live_report_opt: Option<DesktopClipboardFetchReport> = None;
    let mut used_live = false;

    if all_excluded.is_empty()
        && extra_nearby.is_empty()
        && let Ok(live_report) = handle.block_on(personal.fetch_desktop_clipboard(
            prefer,
            known_digests.clone(),
            target_query.clone(),
            max_bytes,
            budget.min(Duration::from_millis(2000)),
        ))
        && (!live_report.responded_fps.is_empty() || !live_report.live_fps.is_empty())
    {
        used_live = true;
        for fp in &live_report.responded_fps {
            all_excluded.insert(fp.clone());
        }
        // Exclude every healthy live connection (even non-responders) so oneshot never hijacks
        // or disconnects an active remote viewing/control session.
        for fp in &live_report.live_fps {
            all_excluded.insert(fp.clone());
        }
        if live_report.remaining_eligible == 0 {
            return format_clipboard_fetch_report(live_report, output_dir, "live");
        }
        live_report_opt = Some(live_report);
    }

    let remaining_budget = deadline.saturating_duration_since(std::time::Instant::now());
    if remaining_budget < Duration::from_millis(200)
        && let Some(live_report) = live_report_opt
    {
        return format_clipboard_fetch_report(live_report, output_dir, "live");
    }

    let oneshot_report = handle.block_on(fetch_desktop_clipboard_oneshot_with_live_guard(
        personal.identity(),
        space.clone(),
        local_device,
        prefer,
        known_digests,
        target_query,
        max_bytes,
        extra_nearby,
        all_excluded,
        Some(personal.clone()),
        remaining_budget.max(Duration::from_millis(250)),
    ))?;

    let used_oneshot = !oneshot_report.responded_fps.is_empty();
    let mut merged = match live_report_opt {
        Some(prev) => merge_desktop_clipboard_reports(prev, oneshot_report),
        None => oneshot_report,
    };

    // Revalidate current Personal Space membership before materializing any first-pass result.
    if !space.joined() || space.is_blocked() {
        merged = DesktopClipboardFetchReport {
            status: DesktopClipboardFetchStatus::Blocked,
            responded_fps: Vec::new(),
            live_fps: Vec::new(),
            remaining_eligible: 0,
        };
    } else if let DesktopClipboardFetchStatus::Fetched {
        ref source_fp,
        ref source_name,
        ..
    }
    | DesktopClipboardFetchStatus::Unchanged {
        ref source_fp,
        ref source_name,
        ..
    } = merged.status
        && !space.allows(source_fp)
    {
        merged.status = DesktopClipboardFetchStatus::Denied {
            source_fp: source_fp.clone(),
            source_name: source_name.clone(),
        };
    }

    let mode = match (used_live, used_oneshot) {
        (true, true) => "live+oneshot",
        (true, false) => "live",
        (false, _) => "oneshot",
    };
    format_clipboard_fetch_report(merged, output_dir, mode)
}

#[unsafe(no_mangle)]
#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
pub extern "C" fn unbezel_ios_fetch_desktop_clipboard_oneshot(
    inbox_dir: *const c_char,
    output_dir: *const c_char,
    device_id: *const c_char,
    device_name: *const c_char,
    preference: *const c_char,
    known_digests_json: *const c_char,
    target_query: *const c_char,
    nearby_json: *const c_char,
    exclude_fps_json: *const c_char,
    max_bytes: u64,
    timeout_ms: u32,
) -> *mut c_char {
    catch_ffi_json(|| {
        let inbox_str = read_c_str(inbox_dir);
        let output_str = read_c_str(output_dir);
        let id_str = read_c_str(device_id);
        let name_str = read_c_str(device_name);
        let pref_str = read_c_str(preference);
        let known_raw = read_c_str(known_digests_json);
        let target_raw = read_c_str(target_query);
        let nearby_raw = read_c_str(nearby_json);
        let exclude_raw = read_c_str(exclude_fps_json);

        let res = (|| -> Result<serde_json::Value, String> {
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
            let out_dir = if output_str.trim().is_empty() {
                inbox.join("clipboard-pull")
            } else {
                PathBuf::from(output_str.trim())
            };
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

            let prefer = ClipboardPullPreference::parse(&pref_str);
            let target_opt = (!target_raw.trim().is_empty()).then(|| target_raw.trim().to_owned());

            let mut known_digests: HashMap<String, String> = HashMap::new();
            if !known_raw.trim().is_empty()
                && let Ok(serde_json::Value::Object(map)) = serde_json::from_str(&known_raw)
            {
                for (k, v) in map {
                    if let Some(digest) = v.as_str() {
                        let fp = k.trim().to_ascii_lowercase();
                        let d = digest.trim().to_ascii_lowercase();
                        if !fp.is_empty() && !d.is_empty() {
                            known_digests.insert(fp, d);
                        }
                    }
                }
            }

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

            let cap = if max_bytes == 0 {
                DEFAULT_CLIPBOARD_PULL_BYTES
            } else {
                max_bytes
            };
            let budget = Duration::from_millis(u64::from(timeout_ms.clamp(1000, 15_000)));

            if let Some((personal, handle)) = snapshot_live_engine() {
                return run_live_or_shared_clipboard_pull(
                    &personal,
                    &handle,
                    local_device,
                    &out_dir,
                    prefer,
                    known_digests,
                    target_opt,
                    cap,
                    extra_nearby,
                    exclude_fps,
                    budget,
                );
            }

            let roster_guard = roster_lock().lock().map_err(|_| "roster lock")?;
            if let Some((personal, handle)) = snapshot_live_engine() {
                drop(roster_guard);
                return run_live_or_shared_clipboard_pull(
                    &personal,
                    &handle,
                    local_device,
                    &out_dir,
                    prefer,
                    known_digests,
                    target_opt,
                    cap,
                    extra_nearby,
                    exclude_fps,
                    budget,
                );
            }

            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(|e| format!("build oneshot runtime: {e}"))?;
            let report = rt.block_on(fetch_desktop_clipboard_oneshot_detailed(
                &id_path,
                local_device,
                prefer,
                known_digests,
                target_opt,
                cap,
                extra_nearby,
                exclude_fps,
                budget,
            ))?;
            format_clipboard_fetch_report(report, &out_dir, "oneshot")
        })();

        json_result(res)
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn unbezel_ios_set_allow_agent(allow_agent: bool) {
    catch_ffi_void(|| {
        if let Ok(eng) = current_engine() {
            eng.set_allow_agent(
                allow_agent,
                "已开启远端 AI 应用内截屏与状态读取",
                "已关闭远端 AI 访问",
            );
        }
    });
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
    catch_ffi_void(|| {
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

        if let Ok(eng) = current_engine() {
            eng.complete_screenshot(request_id, result);
        }
    });
}

#[unsafe(no_mangle)]
pub extern "C" fn unbezel_ios_detect_lan_ip() -> *mut c_char {
    catch_ffi_json(|| {
        let ip = mobile_link::detect_lan_ip();
        into_c_string(&json!({ "ip": ip }).to_string())
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn unbezel_ios_personal(request: *const c_char) -> *mut c_char {
    catch_ffi_json(|| {
        let raw = read_c_str(request);
        let res = current_engine().and_then(|eng| eng.personal_request(&raw));
        json_result(res)
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn unbezel_ios_set_frame_callback(
    callback: Option<UnbezelFrameCallback>,
    user_data: *mut c_void,
) {
    catch_ffi_void(|| {
        bridge::set_frame_callback(callback, user_data as usize);
    });
}

/// Copies the latest decoded opaque RGBA8 USP frame into `out_rgba`.
///
/// # Safety
/// Any non-null output pointer must be valid and properly aligned for writes; if `out_rgba` is
/// non-null it must point to at least `out_capacity` writable bytes.
#[unsafe(no_mangle)]
#[allow(clippy::too_many_arguments)]
pub unsafe extern "C" fn unbezel_ios_copy_latest_frame(
    out_rgba: *mut u8,
    out_capacity: usize,
    out_session_id: *mut u64,
    out_frame_id: *mut u32,
    out_width: *mut u32,
    out_height: *mut u32,
    out_logical_width: *mut u32,
    out_logical_height: *mut u32,
    out_byte_len: *mut usize,
) -> i64 {
    catch_ffi(-1, || {
        let Ok(eng) = current_engine() else {
            return 0;
        };
        let Some(frame) = eng.latest_usp_frame() else {
            return 0;
        };
        let byte_len = frame.rgba.len();
        // SAFETY: Caller guarantees any non-null metadata pointer is valid for writes.
        unsafe {
            if !out_session_id.is_null() {
                *out_session_id = frame.session_id;
            }
            if !out_frame_id.is_null() {
                *out_frame_id = frame.frame_id;
            }
            if !out_width.is_null() {
                *out_width = frame.width;
            }
            if !out_height.is_null() {
                *out_height = frame.height;
            }
            if !out_logical_width.is_null() {
                *out_logical_width = frame.logical_width;
            }
            if !out_logical_height.is_null() {
                *out_logical_height = frame.logical_height;
            }
            if !out_byte_len.is_null() {
                *out_byte_len = byte_len;
            }
        }
        if out_rgba.is_null() || out_capacity < byte_len {
            return -1;
        }
        // SAFETY: Caller guarantees `out_rgba` points to `out_capacity >= byte_len` writable bytes.
        unsafe {
            std::ptr::copy_nonoverlapping(frame.rgba.as_ptr(), out_rgba, byte_len);
        }
        frame.seq.cast_signed()
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn unbezel_ios_set_remote_control(route: *const c_char, keyboard_capture: bool) {
    catch_ffi_void(|| {
        let route_s = read_c_str(route);
        let route_opt = (!route_s.is_empty()).then_some(route_s.as_str());
        if let Ok(eng) = current_engine() {
            let _ = eng.set_remote_control(route_opt, keyboard_capture);
        }
    });
}

#[unsafe(no_mangle)]
pub extern "C" fn unbezel_ios_pointer_move(
    route: *const c_char,
    normalized_x: f32,
    normalized_y: f32,
) {
    catch_ffi_void(|| {
        let route_s = read_c_str(route);
        if route_s.is_empty() {
            return;
        }
        if let Ok(eng) = current_engine() {
            let _ = eng.send_remote_pointer_move(&route_s, normalized_x, normalized_y);
        }
    });
}

#[unsafe(no_mangle)]
pub extern "C" fn unbezel_ios_mouse_button(
    route: *const c_char,
    normalized_x: f32,
    normalized_y: f32,
    button: u8,
    down: bool,
) {
    catch_ffi_void(|| {
        let route_s = read_c_str(route);
        if route_s.is_empty() {
            return;
        }
        if let Ok(eng) = current_engine() {
            let _ =
                eng.send_remote_mouse_button(&route_s, normalized_x, normalized_y, button, down);
        }
    });
}

#[unsafe(no_mangle)]
pub extern "C" fn unbezel_ios_scroll(
    route: *const c_char,
    normalized_x: f32,
    normalized_y: f32,
    dx: f32,
    dy: f32,
) {
    catch_ffi_void(|| {
        let route_s = read_c_str(route);
        if route_s.is_empty() {
            return;
        }
        if let Ok(eng) = current_engine() {
            let _ = eng.send_remote_scroll(&route_s, normalized_x, normalized_y, dx, dy);
        }
    });
}

#[unsafe(no_mangle)]
pub extern "C" fn unbezel_ios_key(route: *const c_char, code: *const c_char, down: bool) {
    catch_ffi_void(|| {
        let route_s = read_c_str(route);
        let code_s = read_c_str(code);
        if route_s.is_empty() || code_s.is_empty() {
            return;
        }
        if let Ok(eng) = current_engine() {
            let _ = eng.send_remote_key(&route_s, &code_s, down);
        }
    });
}

#[unsafe(no_mangle)]
pub extern "C" fn unbezel_ios_hotkey(
    route: *const c_char,
    modifiers_csv: *const c_char,
    key: *const c_char,
) {
    catch_ffi_void(|| {
        let route_s = read_c_str(route);
        let key_s = read_c_str(key);
        if route_s.is_empty() || key_s.is_empty() {
            return;
        }
        let mods_raw = read_c_str(modifiers_csv);
        let mods: Vec<&str> = mods_raw
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .collect();
        if let Ok(eng) = current_engine() {
            let _ = eng.send_remote_hotkey(&route_s, &mods, &key_s);
        }
    });
}

#[unsafe(no_mangle)]
pub extern "C" fn unbezel_ios_release_all_input() {
    catch_ffi_void(|| {
        if let Ok(eng) = current_engine() {
            let _ = eng.release_all_remote_input();
        }
    });
}

#[unsafe(no_mangle)]
pub extern "C" fn unbezel_ios_attach_video_surface(
    metal_layer_ptr: *mut c_void,
    width: u32,
    height: u32,
    scale: f32,
) -> bool {
    catch_ffi(false, || {
        let Ok(eng) = current_engine() else {
            return false;
        };
        if metal_layer_ptr.is_null() {
            eng.detach_video_surface_sync();
            return false;
        }
        eng.attach_video_surface(
            MobileNativeSurface::IosMetalLayer {
                layer_ptr: metal_layer_ptr as usize,
            },
            width.max(1),
            height.max(1),
            scale,
        )
        .is_ok()
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn unbezel_ios_resize_video_surface(width: u32, height: u32, scale: f32) {
    catch_ffi_void(|| {
        if let Ok(eng) = current_engine() {
            let _ = eng.resize_video_surface(width.max(1), height.max(1), scale);
        }
    });
}

#[unsafe(no_mangle)]
pub extern "C" fn unbezel_ios_detach_video_surface() {
    catch_ffi_void(|| {
        if let Ok(eng) = current_engine() {
            eng.detach_video_surface_sync();
        }
    });
}

#[unsafe(no_mangle)]
pub extern "C" fn unbezel_ios_set_viewport_transform(
    zoom: f32,
    pan_x: f32,
    pan_y: f32,
    magnifier_active: bool,
    magnifier_x: f32,
    magnifier_y: f32,
    magnifier_zoom: f32,
) {
    catch_ffi_void(|| {
        if let Ok(eng) = current_engine() {
            eng.set_viewport_transform(
                ViewportTransform {
                    zoom,
                    pan_x,
                    pan_y,
                    magnifier_active,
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
pub extern "C" fn unbezel_ios_report_vblank(delta_us: u64, period_us: u64) {
    catch_ffi_void(|| {
        if let Ok(eng) = current_engine() {
            eng.report_vblank(delta_us, period_us);
        }
    });
}

#[unsafe(no_mangle)]
pub extern "C" fn unbezel_ios_set_relative_lock(route_token: u64, locked: bool) {
    catch_ffi_void(|| {
        if let Ok(eng) = current_engine() {
            let _ = eng.set_remote_relative_pointer_lock_by_token(route_token, locked);
        }
    });
}

#[unsafe(no_mangle)]
pub extern "C" fn unbezel_ios_pointer_delta(route_token: u64, dx: f32, dy: f32) {
    catch_ffi_void(|| {
        if let Ok(eng) = current_engine() {
            let _ = eng.send_remote_pointer_delta_by_token(route_token, dx, dy);
        }
    });
}

#[unsafe(no_mangle)]
pub extern "C" fn unbezel_ios_relative_mouse_button(route_token: u64, button: u8, down: bool) {
    catch_ffi_void(|| {
        if let Ok(eng) = current_engine() {
            let _ = eng.send_remote_relative_mouse_button_by_token(route_token, button, down);
        }
    });
}

#[unsafe(no_mangle)]
pub extern "C" fn unbezel_ios_relative_scroll(route_token: u64, dx: f32, dy: f32) {
    catch_ffi_void(|| {
        if let Ok(eng) = current_engine() {
            let _ = eng.send_remote_relative_scroll_by_token(route_token, dx, dy);
        }
    });
}

#[unsafe(no_mangle)]
pub extern "C" fn unbezel_ios_input_text(text_utf8: *const c_char) {
    catch_ffi_void(|| {
        let text = read_c_str(text_utf8);
        if text.is_empty() {
            return;
        }
        if let Ok(eng) = current_engine() {
            let _ = eng.send_remote_input_text_active(text);
        }
    });
}

/// Writes lightweight hardware cursor metadata (`x`, `y`, `visible`, `shape_id`) without copying
/// any cursor bitmap.
///
/// # Safety
/// Every non-null output pointer must be valid, properly aligned, and writable for a single value.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn unbezel_ios_latest_cursor(
    out_x: *mut f32,
    out_y: *mut f32,
    out_visible: *mut bool,
    out_shape_id: *mut u64,
) -> bool {
    catch_ffi(false, || {
        let Ok(eng) = current_engine() else {
            return false;
        };
        let cursor = eng.latest_usp_cursor();
        // SAFETY: Caller guarantees every non-null out pointer is valid and writable.
        unsafe {
            if !out_x.is_null() {
                *out_x = cursor.x as f32;
            }
            if !out_y.is_null() {
                *out_y = cursor.y as f32;
            }
            if !out_visible.is_null() {
                *out_visible = cursor.visible;
            }
            if !out_shape_id.is_null() {
                *out_shape_id = cursor.shape_id;
            }
        }
        cursor.session_id != 0
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    extern "C" fn test_callback(event_json: *const c_char, user_data: *mut c_void) {
        let s = read_c_str(event_json);
        let events = unsafe { &*(user_data.cast::<Mutex<Vec<String>>>()) };
        events.lock().expect("events lock").push(s);
        // Reentrantly query snapshot over C-ABI during callback to verify zero lock inversion.
        let snap_ptr = unbezel_ios_get_snapshot();
        unsafe { unbezel_ios_free_string(snap_ptr) };
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn c_abi_init_dispatch_reentrant_callback_and_shutdown() {
        let collected = Box::new(Mutex::new(Vec::<String>::new()));
        let user_ptr = std::ptr::from_ref(&*collected).cast_mut().cast::<c_void>();

        let id = CString::new("ipad-test").unwrap();
        let name = CString::new("iPad Air M4").unwrap();
        let role = CString::new("pocket").unwrap();
        let test_root =
            std::env::temp_dir().join(format!("unbezel-ios-cabi-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&test_root);
        let inbox_path = test_root.join("inbox");
        let inbox = CString::new(inbox_path.to_string_lossy().as_ref()).unwrap();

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
        assert!(init_json["engine_id"].as_u64().unwrap_or(0) > 0);
        assert_eq!(init_json["role"], "Pocket");
        assert!(init_json["personal"]["port"].as_u64().unwrap_or(0) > 0);
        assert!(init_json["snapshot"]["personal"]["device_count_text"].is_string());

        let act =
            CString::new(r#"{"action":"table_set_message","circle":null,"message":"ok"}"#).unwrap();
        let act_ptr = unbezel_ios_dispatch_action(act.as_ptr());
        let act_json: serde_json::Value =
            serde_json::from_str(&read_c_str(act_ptr)).expect("valid action json");
        unsafe { unbezel_ios_free_string(act_ptr) };
        assert_eq!(act_json["ok"], true);

        let snap_ptr = unbezel_ios_get_snapshot();
        let snap_json: serde_json::Value =
            serde_json::from_str(&read_c_str(snap_ptr)).expect("valid snapshot json");
        unsafe { unbezel_ios_free_string(snap_ptr) };
        assert!(snap_json["table"]["footer_hint"].is_string());
        assert!(snap_json["relay"]["enabled"].is_boolean());
        assert!(snap_json["workspace_switcher"].is_array());
        assert!(snap_json["remote"]["control_status_label"].is_string());
        assert!(snap_json["remote"]["stream"]["pointer_mode"].is_string());
        assert!(snap_json["snapshot_version"].as_u64().unwrap_or(0) >= 2);

        let mut session_id = 0u64;
        let mut frame_id = 0u32;
        let mut width = 0u32;
        let mut height = 0u32;
        let mut logical_width = 0u32;
        let mut logical_height = 0u32;
        let mut byte_len = 0usize;
        let copied = unsafe {
            unbezel_ios_copy_latest_frame(
                std::ptr::null_mut(),
                0,
                &raw mut session_id,
                &raw mut frame_id,
                &raw mut width,
                &raw mut height,
                &raw mut logical_width,
                &raw mut logical_height,
                &raw mut byte_len,
            )
        };
        assert_eq!(copied, 0);
        unbezel_ios_release_all_input();

        // Exercise zero-copy GPU surface lifecycle, VSync, viewport transform, token input, and cursor metadata.
        let dummy_layer = 0x1000usize as *mut c_void;
        assert!(unbezel_ios_attach_video_surface(
            dummy_layer,
            1179,
            2556,
            3.0
        ));
        unbezel_ios_resize_video_surface(2556, 1179, 3.0);
        unbezel_ios_set_viewport_transform(2.0, 0.5, 0.5, true, 0.4, 0.6, 2.2);
        unbezel_ios_report_vblank(4_000, 8_333);
        unbezel_ios_set_relative_lock(0, false);
        unbezel_ios_pointer_delta(0, 4.0, -2.0);
        unbezel_ios_relative_mouse_button(0, 0, true);
        unbezel_ios_relative_scroll(0, 0.0, -1.0);
        let sample_text = CString::new("hello").unwrap();
        unbezel_ios_input_text(sample_text.as_ptr());
        let mut cx = -1.0f32;
        let mut cy = -1.0f32;
        let mut cvis = true;
        let mut cshape = 99u64;
        let has_cursor = unsafe {
            unbezel_ios_latest_cursor(&raw mut cx, &raw mut cy, &raw mut cvis, &raw mut cshape)
        };
        assert!(!has_cursor);
        assert_eq!(cshape, 0);
        unbezel_ios_detach_video_surface();
        assert!(!unbezel_ios_attach_video_surface(
            std::ptr::null_mut(),
            0,
            0,
            1.0
        ));

        let ip_ptr = unbezel_ios_detect_lan_ip();
        let ip_json: serde_json::Value =
            serde_json::from_str(&read_c_str(ip_ptr)).expect("valid ip json");
        unsafe { unbezel_ios_free_string(ip_ptr) };
        assert!(ip_json.get("ip").is_some());

        assert_c_abi_device_notification_roundtrip();

        let prev = engine_cell().lock().expect("engine lock").take();
        if let Some(eng) = prev {
            eng.shutdown();
            drop(eng);
        }
        assert!(!collected.lock().expect("events lock").is_empty());
    }

    fn assert_c_abi_device_notification_roundtrip() {
        let nid = CString::new("ios-notify-1").unwrap();
        let aid = CString::new("com.apple.MobileSMS").unwrap();
        let aname = CString::new("信息").unwrap();

        let pub_ptr = unbezel_ios_publish_device_notification(
            nid.as_ptr(),
            aid.as_ptr(),
            aname.as_ptr(),
            2,
            1_765_000_000_000,
        );
        let pub_json: serde_json::Value =
            serde_json::from_str(&read_c_str(pub_ptr)).expect("valid publish json");
        unsafe { unbezel_ios_free_string(pub_ptr) };
        assert_eq!(pub_json["ok"], true);

        let bad_pub_ptr = unbezel_ios_publish_device_notification(
            std::ptr::null(),
            aid.as_ptr(),
            aname.as_ptr(),
            0,
            0,
        );
        let bad_pub_json: serde_json::Value =
            serde_json::from_str(&read_c_str(bad_pub_ptr)).expect("valid bad publish json");
        unsafe { unbezel_ios_free_string(bad_pub_ptr) };
        assert_eq!(bad_pub_json["ok"], false);

        let dis_ptr =
            unbezel_ios_dismiss_device_notification(nid.as_ptr(), aid.as_ptr(), 1_765_000_001_000);
        let dis_json: serde_json::Value =
            serde_json::from_str(&read_c_str(dis_ptr)).expect("valid dismiss json");
        unsafe { unbezel_ios_free_string(dis_ptr) };
        assert_eq!(dis_json["ok"], true);

        let bad_dis_ptr =
            unbezel_ios_dismiss_device_notification(std::ptr::null(), std::ptr::null(), 0);
        let bad_dis_json: serde_json::Value =
            serde_json::from_str(&read_c_str(bad_dis_ptr)).expect("valid bad dismiss json");
        unsafe { unbezel_ios_free_string(bad_dis_ptr) };
        assert_eq!(bad_dis_json["ok"], false);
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

    #[test]
    fn ffi_panic_boundary_returns_safe_fallbacks_instead_of_aborting() {
        let err_ptr = catch_ffi_json(|| panic!("synthetic ios panic"));
        let err_json: serde_json::Value =
            serde_json::from_str(&read_c_str(err_ptr)).expect("valid panic fallback json");
        unsafe { unbezel_ios_free_string(err_ptr) };
        assert_eq!(err_json["ok"], false);
        assert!(err_json["error"].as_str().unwrap_or("").contains("panic"));
        assert_eq!(catch_ffi(-1_i64, || panic!("synthetic frame panic")), -1);
        catch_ffi_void(|| panic!("synthetic void panic"));
    }
}
