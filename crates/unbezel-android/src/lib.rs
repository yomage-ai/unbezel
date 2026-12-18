//! Android JNI native library (`libunbezel_android.so`) embedding `unbezel`'s QUIC 3-lane
//! transport, state machine, lazy clipboard, BLAKE3 Spatial Shelf, and remote agent engine.

#![allow(unsafe_code)]

mod bridge;

use std::{
    net::{Ipv4Addr, SocketAddr},
    path::PathBuf,
    sync::{Arc, Mutex, OnceLock},
    time::Duration,
};

use jni::{
    JNIEnv,
    objects::{JByteArray, JClass, JObject, JString},
    sys::{jboolean, jfloat, jint, jlong, jstring},
};
use serde_json::json;
use tokio::{
    runtime::Runtime,
    sync::{mpsc, watch},
    time::timeout,
};
use unbezel_platform::PlatformEvent;
use unbezel_proto::{
    DeviceCapabilities, DeviceId, DeviceInfo, DeviceRole, DisplaySpec, Edge, Platform,
};
use unbezel_runtime::{
    LiveControlClient, LivePeerRuntime, PlatformServices, RuntimeCommand, RuntimeConfig,
    RuntimeNotification, split_platform_bundle,
};
use unbezel_transport::{NodeIdentity, QuicConfig, QuicNode, TrustStore};

use crate::bridge::AndroidPlatformBridge;

struct ActiveSession {
    stop_tx: watch::Sender<bool>,
    join: tokio::task::JoinHandle<mpsc::UnboundedReceiver<PlatformEvent>>,
}

struct AndroidEngine {
    rt: Runtime,
    local_device: DeviceInfo,
    identity: NodeIdentity,
    fingerprint: String,
    inbox_dir: PathBuf,
    bridge: Arc<AndroidPlatformBridge>,
    services: PlatformServices,
    plat_rx: Option<mpsc::UnboundedReceiver<PlatformEvent>>,
    active_peer: Arc<tokio::sync::RwLock<Option<LiveControlClient>>>,
    session: Option<ActiveSession>,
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
    let jvm = env
        .get_java_vm()
        .map_err(|e| format!("get JavaVM: {e}"))?;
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

    let local_device = DeviceInfo::new(
        DeviceId::new(id_str.as_str()),
        format!("Android ({id_str})"),
        Platform::Android,
        dev_role,
        display,
        caps,
    );
    let identity = NodeIdentity::generate(&id_str).map_err(|e| e.to_string())?;
    let fingerprint = identity.fingerprint().to_string();
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .map_err(|e| format!("build tokio runtime: {e}"))?;

    let (bridge, bundle) = AndroidPlatformBridge::new(jvm, global_cb, display);
    let (services, plat_rx) = split_platform_bundle(bundle)?;

    let mut guard = engine_cell().lock().expect("engine lock");
    if let Some(mut prev) = guard.take() {
        stop_active(&mut prev);
    }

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

    *guard = Some(AndroidEngine {
        rt,
        local_device,
        identity,
        fingerprint: fingerprint.clone(),
        inbox_dir: PathBuf::from(inbox_str),
        bridge,
        services,
        plat_rx: Some(plat_rx),
        active_peer: Arc::new(tokio::sync::RwLock::new(None)),
        session: None,
    });

    Ok(json!({
        "ok": true,
        "fingerprint": fingerprint,
    }))
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_com_yomage_unbezel_UnbezelNative_nativeStartListen(
    mut env: JNIEnv<'_>,
    _class: JClass<'_>,
    port: jint,
    side: JString<'_>,
    allow_agent: jboolean,
) -> jstring {
    let side_str: String = env
        .get_string(&side)
        .map_or_else(|_| "top".to_owned(), Into::into);
    let edge = parse_edge(&side_str);
    let allow = allow_agent != 0;

    let res = start_listen_inner(port.max(0) as u16, edge, allow);
    let out = match res {
        Ok(v) => v.to_string(),
        Err(e) => json!({ "ok": false, "error": e }).to_string(),
    };
    env.new_string(out)
        .map_or(std::ptr::null_mut(), JString::into_raw)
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
        .ok_or_else(|| "Unbezel engine not initialized".to_owned())?;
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
    let addr_copy = listen_addr.clone();

    let join = eng.rt.spawn(async move {
        let mut rx = plat_rx;
        loop {
            bridge.emit_state_json(
                &json!({
                    "mode": "listening",
                    "listen_addr": addr_copy,
                    "peer": serde_json::Value::Null,
                })
                .to_string(),
            );
            bridge.emit_log("info", &format!("正在监听 {addr_copy}，等待 Mac/Win 连接..."));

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
            bridge.emit_state_json(
                &json!({
                    "mode": "connected",
                    "listen_addr": addr_copy,
                    "peer": peer,
                    "rtt_ms": rtt_ms,
                })
                .to_string(),
            );
            bridge.emit_log(
                "ok",
                &format!("已连接 {} ({:?}) | RTT {:.2}ms", peer.id, peer.platform, rtt_ms),
            );

            let mut cfg = RuntimeConfig::new(side, inbox_dir.clone());
            cfg.allow_agent = allow_agent;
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

            let mut stopped = false;
            loop {
                tokio::select! {
                    _ = stop_rx.changed() => {
                        stopped = true;
                        break;
                    }
                    Some(note) = handle.notifications.recv() => {
                        if handle_note(&bridge, note) {
                            break;
                        }
                    }
                }
            }

            *active_peer.write().await = None;
            rx = handle
                .shutdown_reusable()
                .await
                .unwrap_or_else(|_| mpsc::unbounded_channel().1);
            if stopped {
                break;
            }
        }
        node.close("stopped");
        bridge.emit_state_json(&json!({ "mode": "idle", "peer": serde_json::Value::Null }).to_string());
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
pub extern "system" fn Java_com_yomage_unbezel_UnbezelNative_nativeConnect(
    mut env: JNIEnv<'_>,
    _class: JClass<'_>,
    target: JString<'_>,
    side: JString<'_>,
    allow_agent: jboolean,
) -> jstring {
    let target_str: String = env.get_string(&target).map_or_default(Into::into);
    let side_str: String = env
        .get_string(&side)
        .map_or_else(|_| "top".to_owned(), Into::into);
    let edge = parse_edge(&side_str);
    let allow = allow_agent != 0;

    let res = connect_inner(&target_str, edge, allow);
    let out = match res {
        Ok(v) => v.to_string(),
        Err(e) => json!({ "ok": false, "error": e }).to_string(),
    };
    env.new_string(out)
        .map_or(std::ptr::null_mut(), JString::into_raw)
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
        .map_err(|e| format!("invalid target `{target_str}`: {e}"))?;

    let mut guard = engine_cell().lock().expect("engine lock");
    let eng = guard
        .as_mut()
        .ok_or_else(|| "Unbezel engine not initialized".to_owned())?;
    stop_active(eng);

    let plat_rx = eng
        .plat_rx
        .take()
        .ok_or_else(|| "platform event stream unavailable".to_owned())?;

    let (stop_tx, mut stop_rx) = watch::channel(false);
    let local_device = eng.local_device.clone();
    let identity = eng.identity.clone();
    let inbox_dir = eng.inbox_dir.clone();
    let services = eng.services.clone();
    let bridge = Arc::clone(&eng.bridge);
    let active_peer = Arc::clone(&eng.active_peer);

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
            bridge.emit_state_json(&json!({ "mode": "connecting", "target": addr.to_string() }).to_string());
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
            bridge.emit_state_json(
                &json!({
                    "mode": "connected",
                    "peer": peer,
                    "rtt_ms": rtt_ms,
                })
                .to_string(),
            );
            bridge.emit_log(
                "ok",
                &format!("已连接 {} ({:?}) | RTT {:.2}ms", peer.id, peer.platform, rtt_ms),
            );

            let mut cfg = RuntimeConfig::new(side, inbox_dir.clone());
            cfg.allow_agent = allow_agent;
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

            let mut stopped = false;
            loop {
                tokio::select! {
                    _ = stop_rx.changed() => {
                        stopped = true;
                        break;
                    }
                    Some(note) = handle.notifications.recv() => {
                        if handle_note(&bridge, note) {
                            break;
                        }
                    }
                }
            }

            *active_peer.write().await = None;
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
        bridge.emit_state_json(&json!({ "mode": "idle", "peer": serde_json::Value::Null }).to_string());
        rx
    });

    eng.session = Some(ActiveSession { stop_tx, join });
    Ok(json!({ "ok": true }))
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_com_yomage_unbezel_UnbezelNative_nativeStop(
    _env: JNIEnv<'_>,
    _class: JClass<'_>,
) {
    if let Ok(mut guard) = engine_cell().lock()
        && let Some(eng) = guard.as_mut()
    {
        stop_active(eng);
        eng.bridge.emit_log("info", "已停止当前连接");
    }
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
        eng.bridge.update_local_clipboard(s);
        let peer_lock = Arc::clone(&eng.active_peer);
        eng.rt.spawn(async move {
            if let Some(peer) = peer_lock.read().await.clone() {
                let _ = peer.send(RuntimeCommand::PublishLocalClipboardNow);
            }
        });
    }
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_com_yomage_unbezel_UnbezelNative_nativeRequestRemotePaste(
    _env: JNIEnv<'_>,
    _class: JClass<'_>,
) {
    if let Ok(guard) = engine_cell().lock()
        && let Some(eng) = guard.as_ref()
    {
        let peer_lock = Arc::clone(&eng.active_peer);
        eng.rt.spawn(async move {
            if let Some(peer) = peer_lock.read().await.clone() {
                let _ = peer.send(RuntimeCommand::RequestRemoteClipboardPaste {
                    mime_type: "text/plain".to_owned(),
                });
            }
        });
    }
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_com_yomage_unbezel_UnbezelNative_nativeSendFile(
    mut env: JNIEnv<'_>,
    _class: JClass<'_>,
    path: JString<'_>,
) -> jstring {
    let path_str: String = env.get_string(&path).map_or_default(Into::into);
    let res = if let Ok(guard) = engine_cell().lock()
        && let Some(eng) = guard.as_ref()
    {
        let peer_lock = Arc::clone(&eng.active_peer);
        let p = PathBuf::from(&path_str);
        eng.rt.spawn(async move {
            if let Some(peer) = peer_lock.read().await.clone() {
                let _ = peer.send(RuntimeCommand::DropFilesToEdge {
                    edge: Edge::Top,
                    paths: vec![p],
                });
            }
        });
        json!({ "ok": true }).to_string()
    } else {
        json!({ "ok": false, "error": "engine not initialized" }).to_string()
    };
    env.new_string(res)
        .map_or(std::ptr::null_mut(), JString::into_raw)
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

fn stop_active(eng: &mut AndroidEngine) {
    if let Some(active) = eng.session.take() {
        let _ = active.stop_tx.send(true);
        if let Ok(rx) = eng.rt.block_on(active.join) {
            eng.plat_rx = Some(rx);
        }
    }
}

fn handle_note(bridge: &AndroidPlatformBridge, note: RuntimeNotification) -> bool {
    match note {
        RuntimeNotification::FocusChanged(s) => {
            bridge.emit_log("info", &format!("焦点 -> {} ({:?})", s.active_device, s.reason));
            false
        }
        RuntimeNotification::ClipboardOfferReceived(offer) => {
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
            bridge.emit_log(
                "info",
                &format!(
                    "中转架收到 {} 的文件（{} B）",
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
