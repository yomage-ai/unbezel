//! iOS / iPadOS C-ABI static library (`libunbezel_ios.a` -> `UnbezelCore.xcframework`)
//! embedding `unbezel`'s QUIC 3-lane transport, lazy clipboard, BLAKE3 Spatial Shelf,
//! and remote desktop preview / control engine.

#![allow(unsafe_code)]

mod bridge;

use std::{
    ffi::{CStr, CString, c_char, c_void},
    net::{Ipv4Addr, SocketAddr},
    path::PathBuf,
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::Duration,
};

use base64::Engine as _;
use serde_json::json;
use tokio::{
    runtime::Runtime,
    sync::{mpsc, watch},
    time::timeout,
};
use unbezel_platform::PlatformEvent;
use unbezel_proto::{
    AgentAction, AgentKeyboardAction, AgentPointerAction, DeviceCapabilities, DeviceId, DeviceInfo,
    DeviceRole, DisplaySpec, Edge, ImageFormat, MouseButton, PayloadId, PayloadKind, Platform,
    ScreenCaptureRequest,
};
use unbezel_runtime::{
    LiveControlClient, LivePeerRuntime, PlatformServices, RuntimeCommand, RuntimeConfig,
    RuntimeNotification, split_platform_bundle,
};
use unbezel_transport::{NodeIdentity, QuicConfig, QuicNode, TrustStore};

use crate::bridge::{IosPlatformBridge, UnbezelEventCallback};

struct ActiveSession {
    stop_tx: watch::Sender<bool>,
    join: tokio::task::JoinHandle<mpsc::UnboundedReceiver<PlatformEvent>>,
}

struct IosEngine {
    rt: Runtime,
    local_device: DeviceInfo,
    identity: NodeIdentity,
    fingerprint: String,
    inbox_dir: PathBuf,
    bridge: Arc<IosPlatformBridge>,
    services: PlatformServices,
    plat_rx: Option<mpsc::UnboundedReceiver<PlatformEvent>>,
    active_peer: Arc<tokio::sync::RwLock<Option<LiveControlClient>>>,
    allow_agent: Arc<AtomicBool>,
    has_remote_offer: Arc<AtomicBool>,
    next_remote_shot_id: AtomicU64,
    session: Option<ActiveSession>,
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
    let clean_id = if device_id.trim().is_empty() {
        "ios-device"
    } else {
        device_id.trim()
    };
    let clean_name = if device_name.trim().is_empty() {
        format!("iOS ({clean_id})")
    } else {
        device_name.trim().to_owned()
    };
    let inbox = PathBuf::from(if inbox_dir.trim().is_empty() {
        "."
    } else {
        inbox_dir.trim()
    });
    let _ = std::fs::create_dir_all(&inbox);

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
    let identity = NodeIdentity::load_or_create(&id_path, clean_id)
        .or_else(|_| NodeIdentity::generate(clean_id))
        .map_err(|e| e.to_string())?;
    let fingerprint = identity.fingerprint().to_string();
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .map_err(|e| format!("build tokio runtime: {e}"))?;

    let (bridge, bundle) = IosPlatformBridge::new(callback, user_data, display);
    let (services, plat_rx) = split_platform_bundle(bundle)?;

    let mut guard = engine_cell().lock().expect("engine lock");
    if let Some(mut prev) = guard.take() {
        stop_active(&mut prev);
    }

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

    *guard = Some(IosEngine {
        rt,
        local_device,
        identity,
        fingerprint: fingerprint.clone(),
        inbox_dir: inbox,
        bridge,
        services,
        plat_rx: Some(plat_rx),
        active_peer: Arc::new(tokio::sync::RwLock::new(None)),
        allow_agent: Arc::new(AtomicBool::new(false)),
        has_remote_offer: Arc::new(AtomicBool::new(false)),
        next_remote_shot_id: AtomicU64::new(1),
        session: None,
    });

    Ok(json!({
        "ok": true,
        "fingerprint": fingerprint,
        "role": format!("{dev_role:?}"),
    }))
}

#[unsafe(no_mangle)]
pub extern "C" fn unbezel_ios_start_listen(
    port: u16,
    side: *const c_char,
    allow_agent: bool,
) -> *mut c_char {
    let edge = parse_edge(&read_c_str(side));
    json_result(start_listen_inner(port, edge, allow_agent))
}

#[allow(clippy::too_many_lines)]
fn start_listen_inner(
    port: u16,
    side: Edge,
    allow_agent: bool,
) -> Result<serde_json::Value, String> {
    let mut guard = engine_cell().lock().expect("engine lock");
    let eng = guard
        .as_mut()
        .ok_or_else(|| "Unbezel iOS engine not initialized".to_owned())?;
    stop_active(eng);

    let plat_rx = eng
        .plat_rx
        .take()
        .ok_or_else(|| "platform event stream unavailable".to_owned())?;

    let node = {
        let _enter = eng.rt.enter();
        QuicNode::bind(
            SocketAddr::from((Ipv4Addr::UNSPECIFIED, port)),
            eng.local_device.clone(),
            eng.identity.clone(),
            TrustStore::allow_pairing_tofu(),
            QuicConfig::default(),
        )
        .map_err(|e| e.to_string())?
    };
    let bound_port = node.local_addr().map_err(|e| e.to_string())?.port();
    let lan_ip = unbezel_transport::discovery::detect_local_lan_ipv4()
        .unwrap_or(Ipv4Addr::LOCALHOST);
    let listen_addr = format!("{lan_ip}:{bound_port}");
    let fp = eng.fingerprint.clone();

    let (stop_tx, mut stop_rx) = watch::channel(false);
    let local_device = eng.local_device.clone();
    let inbox_dir = eng.inbox_dir.clone();
    let services = eng.services.clone();
    let bridge = Arc::clone(&eng.bridge);
    let active_peer = Arc::clone(&eng.active_peer);
    let has_remote_offer = Arc::clone(&eng.has_remote_offer);
    eng.allow_agent.store(allow_agent, Ordering::Relaxed);
    let allow_flag = Arc::clone(&eng.allow_agent);
    let addr_copy = listen_addr.clone();
    let fp_for_task = fp.clone();

    let join = eng.rt.spawn(async move {
        let mut rx = plat_rx;
        loop {
            bridge.emit_state(json!({
                "mode": "listening",
                "listen_addr": addr_copy,
                "port": bound_port,
                "peer": serde_json::Value::Null,
            }));
            bridge.emit_log("info", &format!("正在监听 {addr_copy}，等待 Mac/Windows 连接..."));

            let session = tokio::select! {
                _ = stop_rx.changed() => break,
                accepted = node.accept() => match accepted {
                    Ok(Some(s)) => s,
                    Ok(None) => break,
                    Err(e) => {
                        bridge.emit_log("warn", &format!("接受连接失败: {e}"));
                        continue;
                    }
                }
            };

            let peer = session.remote_device().clone();
            let rtt_ms = session.rtt().as_secs_f64() * 1000.0;
            bridge.emit_state(json!({
                "mode": "connected",
                "listen_addr": addr_copy,
                "port": bound_port,
                "peer": peer,
                "rtt_ms": rtt_ms,
            }));
            bridge.emit_log(
                "ok",
                &format!("已连接 {} ({:?}) | RTT {:.2}ms", peer.id, peer.platform, rtt_ms),
            );

            let mut cfg = RuntimeConfig::new(side, inbox_dir.clone());
            cfg.allow_agent = allow_flag.load(Ordering::Relaxed);
            cfg.permission_policy =
                unbezel_proto::PermissionPolicy::from_allow_agent(cfg.allow_agent);
            cfg.local_fingerprint.clone_from(&fp_for_task);
            cfg.engine_config.heartbeat_timeout_ms = 4_000;
            let mut handle = match LivePeerRuntime::spawn_reusable(
                local_device.clone(),
                session,
                services.clone(),
                rx,
                cfg,
            ) {
                Ok(h) => h,
                Err(e) => {
                    bridge.emit_log("error", &format!("启动运行时失败: {e}"));
                    return mpsc::unbounded_channel().1;
                }
            };
            *active_peer.write().await = Some(handle.control());
            has_remote_offer.store(false, Ordering::Relaxed);

            let mut stopped = false;
            loop {
                tokio::select! {
                    _ = stop_rx.changed() => {
                        stopped = true;
                        break;
                    }
                    Some(note) = handle.notifications.recv() => {
                        if handle_note(&bridge, &has_remote_offer, note) {
                            break;
                        }
                    }
                }
            }

            *active_peer.write().await = None;
            has_remote_offer.store(false, Ordering::Relaxed);
            rx = handle
                .shutdown_reusable()
                .await
                .unwrap_or_else(|_| mpsc::unbounded_channel().1);
            if stopped {
                break;
            }
        }
        node.close("stopped");
        bridge.emit_state(json!({
            "mode": "idle",
            "peer": serde_json::Value::Null,
        }));
        rx
    });

    eng.session = Some(ActiveSession { stop_tx, join });
    Ok(json!({
        "ok": true,
        "addr": listen_addr,
        "port": bound_port,
        "fingerprint": fp,
    }))
}

#[unsafe(no_mangle)]
pub extern "C" fn unbezel_ios_connect(
    target_addr: *const c_char,
    side: *const c_char,
    allow_agent: bool,
) -> *mut c_char {
    let target = read_c_str(target_addr);
    let edge = parse_edge(&read_c_str(side));
    json_result(connect_inner(&target, edge, allow_agent))
}

#[allow(clippy::too_many_lines)]
fn connect_inner(
    target_str: &str,
    side: Edge,
    allow_agent: bool,
) -> Result<serde_json::Value, String> {
    let addr: SocketAddr = target_str
        .trim()
        .parse()
        .map_err(|e| format!("无效地址 `{target_str}`: {e}"))?;

    let mut guard = engine_cell().lock().expect("engine lock");
    let eng = guard
        .as_mut()
        .ok_or_else(|| "Unbezel iOS engine not initialized".to_owned())?;
    stop_active(eng);

    let plat_rx = eng
        .plat_rx
        .take()
        .ok_or_else(|| "platform event stream unavailable".to_owned())?;

    let (stop_tx, mut stop_rx) = watch::channel(false);
    let local_device = eng.local_device.clone();
    let identity = eng.identity.clone();
    let fp_for_task = eng.fingerprint.clone();
    let inbox_dir = eng.inbox_dir.clone();
    let services = eng.services.clone();
    let bridge = Arc::clone(&eng.bridge);
    let active_peer = Arc::clone(&eng.active_peer);
    let has_remote_offer = Arc::clone(&eng.has_remote_offer);
    eng.allow_agent.store(allow_agent, Ordering::Relaxed);
    let allow_flag = Arc::clone(&eng.allow_agent);

    let join = eng.rt.spawn(async move {
        let mut rx = plat_rx;
        let node = match QuicNode::bind(
            SocketAddr::from((Ipv4Addr::UNSPECIFIED, 0)),
            local_device.clone(),
            identity,
            TrustStore::allow_pairing_tofu(),
            QuicConfig::default(),
        ) {
            Ok(n) => n,
            Err(e) => {
                bridge.emit_log("error", &format!("创建 QUIC 端点失败: {e}"));
                return rx;
            }
        };

        let mut attempt = 0u32;
        loop {
            if *stop_rx.borrow() {
                break;
            }
            attempt = attempt.saturating_add(1);
            bridge.emit_state(json!({
                "mode": "connecting",
                "target": addr.to_string(),
            }));
            bridge.emit_log("info", &format!("正在连接 {addr}..."));

            let session = tokio::select! {
                _ = stop_rx.changed() => break,
                res = timeout(Duration::from_secs(6), node.connect(addr)) => match res {
                    Ok(Ok(s)) => s,
                    Ok(Err(e)) => {
                        bridge.emit_log("warn", &format!("连接 {addr} 失败: {e}"));
                        if attempt == 1 {
                            break;
                        }
                        tokio::select! {
                            _ = stop_rx.changed() => break,
                            () = tokio::time::sleep(Duration::from_secs(2)) => continue,
                        }
                    }
                    Err(_) => {
                        bridge.emit_log("warn", &format!("连接 {addr} 超时（6s）"));
                        if attempt == 1 {
                            break;
                        }
                        tokio::select! {
                            _ = stop_rx.changed() => break,
                            () = tokio::time::sleep(Duration::from_secs(2)) => continue,
                        }
                    }
                }
            };

            let peer = session.remote_device().clone();
            let rtt_ms = session.rtt().as_secs_f64() * 1000.0;
            bridge.emit_state(json!({
                "mode": "connected",
                "target": addr.to_string(),
                "peer": peer,
                "rtt_ms": rtt_ms,
            }));
            bridge.emit_log(
                "ok",
                &format!("已连接 {} ({:?}) | RTT {:.2}ms", peer.id, peer.platform, rtt_ms),
            );

            let mut cfg = RuntimeConfig::new(side, inbox_dir.clone());
            cfg.allow_agent = allow_flag.load(Ordering::Relaxed);
            cfg.permission_policy =
                unbezel_proto::PermissionPolicy::from_allow_agent(cfg.allow_agent);
            cfg.local_fingerprint.clone_from(&fp_for_task);
            cfg.engine_config.heartbeat_timeout_ms = 4_000;
            let mut handle = match LivePeerRuntime::spawn_reusable(
                local_device.clone(),
                session,
                services.clone(),
                rx,
                cfg,
            ) {
                Ok(h) => h,
                Err(e) => {
                    bridge.emit_log("error", &format!("启动运行时失败: {e}"));
                    return mpsc::unbounded_channel().1;
                }
            };
            *active_peer.write().await = Some(handle.control());
            has_remote_offer.store(false, Ordering::Relaxed);

            let mut stopped = false;
            loop {
                tokio::select! {
                    _ = stop_rx.changed() => {
                        stopped = true;
                        break;
                    }
                    Some(note) = handle.notifications.recv() => {
                        if handle_note(&bridge, &has_remote_offer, note) {
                            break;
                        }
                    }
                }
            }

            *active_peer.write().await = None;
            has_remote_offer.store(false, Ordering::Relaxed);
            rx = handle
                .shutdown_reusable()
                .await
                .unwrap_or_else(|_| mpsc::unbounded_channel().1);
            if stopped {
                break;
            }
            bridge.emit_log("warn", "连接中断，2 秒后自动重连...");
            tokio::select! {
                _ = stop_rx.changed() => break,
                () = tokio::time::sleep(Duration::from_secs(2)) => {}
            }
        }

        node.close("done");
        bridge.emit_state(json!({
            "mode": "idle",
            "peer": serde_json::Value::Null,
        }));
        rx
    });

    eng.session = Some(ActiveSession { stop_tx, join });
    Ok(json!({ "ok": true }))
}

#[unsafe(no_mangle)]
pub extern "C" fn unbezel_ios_stop() {
    if let Ok(mut guard) = engine_cell().lock()
        && let Some(eng) = guard.as_mut()
    {
        stop_active(eng);
        eng.bridge.emit_log("info", "已停止当前连接");
    }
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
        let peer_lock = Arc::clone(&eng.active_peer);
        eng.rt.spawn(async move {
            if let Some(peer) = peer_lock.read().await.clone() {
                let _ = peer.send(RuntimeCommand::PublishLocalClipboardNow);
            }
        });
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn unbezel_ios_request_remote_paste() {
    if let Ok(guard) = engine_cell().lock()
        && let Some(eng) = guard.as_ref()
    {
        let peer_lock = Arc::clone(&eng.active_peer);
        let bridge = Arc::clone(&eng.bridge);
        let has_offer = eng.has_remote_offer.load(Ordering::Relaxed);
        eng.rt.spawn(async move {
            let Some(peer) = peer_lock.read().await.clone() else {
                bridge.emit_log("warn", "尚未连接电脑设备，无法拉取剪贴板");
                return;
            };
            if has_offer {
                let _ = peer.send(RuntimeCommand::RequestRemoteClipboardPaste {
                    mime_type: "text/plain".to_owned(),
                });
                return;
            }
            // No fresh clipboard change advertised since connect; read current remote clipboard directly.
            match peer
                .exec_remote_action(AgentAction::ClipboardRead {
                    mime_type: "text/plain".to_owned(),
                })
                .await
            {
                Ok(resp) if resp.ok => {
                    let bytes = resp.clipboard_bytes.unwrap_or_default();
                    let text = String::from_utf8_lossy(&bytes).into_owned();
                    if text.is_empty() {
                        bridge.emit_log("info", "对端剪贴板当前为空（在电脑复制文字后可自动同步）");
                    } else {
                        bridge.update_local_clipboard(text.clone());
                        bridge.emit_clipboard_write(&text);
                        bridge.emit_log(
                            "ok",
                            &format!("已拉取对端当前剪贴板（{} B）", bytes.len()),
                        );
                    }
                }
                Ok(resp) => {
                    bridge.emit_log(
                        "warn",
                        &format!(
                            "暂无新剪贴板推送（{}）；请在电脑上复制一次文字后再拉取",
                            resp.error.as_deref().unwrap_or("未开启远端读取")
                        ),
                    );
                }
                Err(e) => {
                    bridge.emit_log("warn", &format!("拉取对端剪贴板失败: {e}"));
                }
            }
        });
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn unbezel_ios_send_file(path: *const c_char) -> *mut c_char {
    let path_str = read_c_str(path);
    let res = if path_str.is_empty() {
        Err("empty file path".to_owned())
    } else if let Ok(guard) = engine_cell().lock()
        && let Some(eng) = guard.as_ref()
    {
        let peer_lock = Arc::clone(&eng.active_peer);
        let p = PathBuf::from(path_str);
        eng.rt.spawn(async move {
            if let Some(peer) = peer_lock.read().await.clone() {
                let _ = peer.send(RuntimeCommand::DropFilesToEdge {
                    edge: Edge::Top,
                    paths: vec![p],
                });
            }
        });
        Ok(json!({ "ok": true }))
    } else {
        Err("engine not initialized".to_owned())
    };
    json_result(res)
}

#[unsafe(no_mangle)]
pub extern "C" fn unbezel_ios_take_shelf_item(payload_id: u64) {
    if let Ok(guard) = engine_cell().lock()
        && let Some(eng) = guard.as_ref()
    {
        let peer_lock = Arc::clone(&eng.active_peer);
        eng.rt.spawn(async move {
            if let Some(peer) = peer_lock.read().await.clone() {
                let _ = peer.send(RuntimeCommand::TakeShelfItem {
                    payload_id: PayloadId(payload_id),
                });
            }
        });
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn unbezel_ios_set_allow_agent(allow_agent: bool) {
    if let Ok(guard) = engine_cell().lock()
        && let Some(eng) = guard.as_ref()
    {
        eng.allow_agent.store(allow_agent, Ordering::Relaxed);
        let peer_lock = Arc::clone(&eng.active_peer);
        eng.rt.spawn(async move {
            if let Some(peer) = peer_lock.read().await.clone() {
                let _ = peer.send(RuntimeCommand::SetAllowAgent { allow: allow_agent });
            }
        });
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
pub extern "C" fn unbezel_ios_request_remote_screenshot(max_width: u32) -> *mut c_char {
    let res = if let Ok(guard) = engine_cell().lock()
        && let Some(eng) = guard.as_ref()
    {
        let req_id = eng.next_remote_shot_id.fetch_add(1, Ordering::Relaxed);
        let peer_lock = Arc::clone(&eng.active_peer);
        let bridge = Arc::clone(&eng.bridge);
        let cap_width = if max_width == 0 {
            Some(1280)
        } else {
            Some(max_width)
        };
        eng.rt.spawn(async move {
            let Some(peer) = peer_lock.read().await.clone() else {
                bridge.emit_event(&json!({
                    "type": "remote_screenshot",
                    "request_id": req_id,
                    "ok": false,
                    "error": "尚未连接电脑设备",
                }));
                return;
            };
            let req = ScreenCaptureRequest {
                request_id: req_id,
                region: None,
                max_width: cap_width,
                format: ImageFormat::Png,
            };
            match peer.capture_remote_screen(req).await {
                Ok(shot) => {
                    let b64 = base64::engine::general_purpose::STANDARD.encode(&shot.bytes);
                    bridge.emit_event(&json!({
                        "type": "remote_screenshot",
                        "request_id": shot.request_id,
                        "ok": true,
                        "width": shot.width,
                        "height": shot.height,
                        "logical_width": shot.logical_width,
                        "logical_height": shot.logical_height,
                        "scale_factor": shot.scale_factor,
                        "png_base64": b64,
                        "error": serde_json::Value::Null,
                    }));
                }
                Err(e) => {
                    bridge.emit_event(&json!({
                        "type": "remote_screenshot",
                        "request_id": req_id,
                        "ok": false,
                        "error": e,
                    }));
                }
            }
        });
        Ok(json!({ "ok": true, "request_id": req_id }))
    } else {
        Err("engine not initialized".to_owned())
    };
    json_result(res)
}

#[unsafe(no_mangle)]
pub extern "C" fn unbezel_ios_remote_move(x_px: f32, y_px: f32) -> *mut c_char {
    dispatch_remote_action(AgentAction::Pointer(AgentPointerAction::Move { x_px, y_px }))
}

#[unsafe(no_mangle)]
pub extern "C" fn unbezel_ios_remote_click(
    x_px: f32,
    y_px: f32,
    button: u8,
    count: u8,
) -> *mut c_char {
    let btn = match button {
        1 => MouseButton::Right,
        2 => MouseButton::Middle,
        _ => MouseButton::Left,
    };
    dispatch_remote_action(AgentAction::Pointer(AgentPointerAction::Click {
        x_px,
        y_px,
        button: btn,
        count: count.max(1),
    }))
}

#[unsafe(no_mangle)]
pub extern "C" fn unbezel_ios_remote_scroll(dx: f32, dy: f32) -> *mut c_char {
    dispatch_remote_action(AgentAction::Pointer(AgentPointerAction::Scroll {
        x_px: None,
        y_px: None,
        dx,
        dy,
    }))
}

#[unsafe(no_mangle)]
pub extern "C" fn unbezel_ios_remote_type_text(text: *const c_char) -> *mut c_char {
    let s = read_c_str(text);
    if s.is_empty() {
        return json_result(Err("empty text".to_owned()));
    }
    dispatch_remote_action(AgentAction::Keyboard(AgentKeyboardAction::TypeText { text: s }))
}

#[unsafe(no_mangle)]
pub extern "C" fn unbezel_ios_send_remote_action_json(action_json: *const c_char) -> *mut c_char {
    let raw = read_c_str(action_json);
    match serde_json::from_str::<AgentAction>(&raw) {
        Ok(action) => dispatch_remote_action(action),
        Err(e) => json_result(Err(format!("invalid AgentAction JSON: {e}"))),
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn unbezel_ios_detect_lan_ip() -> *mut c_char {
    let ip = unbezel_transport::discovery::detect_local_lan_ipv4().map(|v| v.to_string());
    into_c_string(&json!({ "ip": ip }).to_string())
}

fn dispatch_remote_action(action: AgentAction) -> *mut c_char {
    let res = if let Ok(guard) = engine_cell().lock()
        && let Some(eng) = guard.as_ref()
    {
        let peer_lock = Arc::clone(&eng.active_peer);
        let bridge = Arc::clone(&eng.bridge);
        eng.rt.spawn(async move {
            let Some(peer) = peer_lock.read().await.clone() else {
                bridge.emit_event(&json!({
                    "type": "remote_action_result",
                    "ok": false,
                    "error": "尚未连接电脑设备",
                }));
                return;
            };
            match peer.exec_remote_action(action).await {
                Ok(resp) => {
                    bridge.emit_event(&json!({
                        "type": "remote_action_result",
                        "ok": resp.ok,
                        "error": resp.error,
                    }));
                }
                Err(e) => {
                    bridge.emit_event(&json!({
                        "type": "remote_action_result",
                        "ok": false,
                        "error": e,
                    }));
                }
            }
        });
        Ok(json!({ "ok": true }))
    } else {
        Err("engine not initialized".to_owned())
    };
    json_result(res)
}

fn stop_active(eng: &mut IosEngine) {
    if let Some(active) = eng.session.take() {
        let _ = active.stop_tx.send(true);
        if let Ok(rx) = eng.rt.block_on(active.join) {
            eng.plat_rx = Some(rx);
        }
    }
}

fn handle_note(
    bridge: &IosPlatformBridge,
    has_remote_offer: &AtomicBool,
    note: RuntimeNotification,
) -> bool {
    match note {
        RuntimeNotification::FocusChanged(s) => {
            bridge.emit_log("info", &format!("焦点 -> {} ({:?})", s.active_device, s.reason));
            false
        }
        RuntimeNotification::ClipboardOfferReceived(offer) => {
            has_remote_offer.store(true, Ordering::Relaxed);
            bridge.emit_log(
                "info",
                &format!(
                    "收到来自 {} 的惰性剪贴板 #{} ({} B)",
                    offer.source, offer.id.0, offer.total_bytes
                ),
            );
            false
        }
        RuntimeNotification::ClipboardMaterialized {
            mime_type,
            bytes_len,
            elapsed,
            ..
        } => {
            bridge.emit_log(
                "ok",
                &format!(
                    "已同步对端剪贴板（{mime_type}, {bytes_len} B, {:.1}ms）",
                    elapsed.as_secs_f64() * 1000.0
                ),
            );
            false
        }
        RuntimeNotification::ShelfParked(item) => {
            let summary = match &item.offer.kind {
                PayloadKind::Files { entries } if entries.len() == 1 => {
                    entries[0].relative_path.clone()
                }
                PayloadKind::Files { entries } if !entries.is_empty() => {
                    format!("{} 等 {} 个文件", entries[0].relative_path, entries.len())
                }
                _ => "共享文件".to_owned(),
            };
            bridge.emit_shelf_parked(
                item.offer.id.0,
                item.offer.source.as_str(),
                &summary,
                item.offer.total_bytes,
            );
            bridge.emit_log(
                "info",
                &format!(
                    "收到 {} 发来的文件「{summary}」（{} B）",
                    item.offer.source, item.offer.total_bytes
                ),
            );
            false
        }
        RuntimeNotification::ShelfFileReceived {
            relative_path,
            saved_path,
            bytes_transferred,
            blake3_hex,
            ..
        } => {
            bridge.emit_file_received(
                &relative_path,
                &saved_path.display().to_string(),
                bytes_transferred,
                &blake3_hex[..12.min(blake3_hex.len())],
            );
            bridge.emit_log(
                "ok",
                &format!("已接收文件：{relative_path} ({bytes_transferred} B, BLAKE3 OK)"),
            );
            false
        }
        RuntimeNotification::Warning(w) => {
            bridge.emit_log("warn", &w);
            false
        }
        RuntimeNotification::Disconnected(r) => {
            bridge.emit_log("warn", &format!("连接断开：{r}"));
            true
        }
    }
}

fn parse_edge(raw: &str) -> Edge {
    match raw.to_ascii_lowercase().as_str() {
        "left" => Edge::Left,
        "right" => Edge::Right,
        "bottom" => Edge::Bottom,
        _ => Edge::Top,
    }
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
    fn c_abi_init_listen_stop_and_lan_ip_roundtrip() {
        let collected = Box::new(Mutex::new(Vec::<String>::new()));
        let user_ptr = std::ptr::from_ref(&*collected).cast_mut().cast::<c_void>();

        let id = CString::new("ipad-test").unwrap();
        let name = CString::new("iPad Air M4").unwrap();
        let role = CString::new("pocket").unwrap();
        let inbox = CString::new(std::env::temp_dir().join("unbezel-ios-test").to_string_lossy().as_ref()).unwrap();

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

        let side = CString::new("bottom").unwrap();
        let listen_ptr = unbezel_ios_start_listen(0, side.as_ptr(), false);
        let listen_json: serde_json::Value =
            serde_json::from_str(&read_c_str(listen_ptr)).expect("valid listen json");
        unsafe { unbezel_ios_free_string(listen_ptr) };
        assert_eq!(listen_json["ok"], true);
        assert!(listen_json["port"].as_u64().unwrap_or(0) > 0);

        unbezel_ios_stop();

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
