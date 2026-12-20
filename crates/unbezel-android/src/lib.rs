//! Android JNI native library (`libunbezel_android.so`) embedding `unbezel`'s QUIC 3-lane
//! transport, state machine, lazy clipboard, BLAKE3 Spatial Shelf, and remote agent engine.

#![allow(unsafe_code)]

mod bridge;

use std::{
    collections::HashSet,
    net::{Ipv4Addr, SocketAddr},
    path::PathBuf,
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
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
    sync::{mpsc, oneshot, watch},
    time::timeout,
};
use unbezel_platform::PlatformEvent;
use unbezel_proto::{
    AgentAction, DeviceCapabilities, DeviceId, DeviceInfo, DeviceRole, DisplaySpec, Edge,
    PayloadId, PayloadKind, Platform,
};
use unbezel_runtime::mobile_space::MobileSpace;
use unbezel_runtime::{
    LiveControlClient, LivePeerRuntime, PlatformServices, RuntimeCommand, RuntimeConfig,
    RuntimeNotification, mobile_link, split_platform_bundle,
};
use unbezel_transport::{NodeIdentity, QuicConfig, QuicNode, TrustStore};

use crate::bridge::AndroidPlatformBridge;

struct ActiveSession {
    stop_tx: watch::Sender<bool>,
    join: tokio::task::JoinHandle<mpsc::UnboundedReceiver<PlatformEvent>>,
}

struct PendingInboundSlot {
    req_id: u64,
    fingerprint: String,
    reply: oneshot::Sender<bool>,
}

struct AndroidEngine {
    personal: MobileSpace,
    rt: Runtime,
    local_device: DeviceInfo,
    identity: NodeIdentity,
    fingerprint: String,
    inbox_dir: PathBuf,
    bridge: Arc<AndroidPlatformBridge>,
    services: PlatformServices,
    plat_rx: Option<mpsc::UnboundedReceiver<PlatformEvent>>,
    active_peer: Arc<tokio::sync::RwLock<Option<LiveControlClient>>>,
    allow_agent: Arc<AtomicBool>,
    trusted_fps: Arc<Mutex<HashSet<String>>>,
    pending_inbound: Arc<Mutex<Option<PendingInboundSlot>>>,
    next_pending_id: Arc<AtomicU64>,
    next_remote_shot_id: AtomicU64,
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

    let personal = {
        let _enter = rt.enter();
        let output = Arc::clone(&bridge);
        MobileSpace::start(
            local_device.clone(),
            identity.clone(),
            space,
            services.clone(),
            inbox_path.clone(),
            move |event| output.emit_state_json(&event.to_string()),
        )?
    };
    let personal_info = personal.info();
    *guard = Some(AndroidEngine {
        personal,
        rt,
        local_device,
        identity,
        fingerprint: fingerprint.clone(),
        inbox_dir: PathBuf::from(inbox_str),
        bridge,
        services,
        plat_rx: Some(plat_rx),
        active_peer: Arc::new(tokio::sync::RwLock::new(None)),
        allow_agent: Arc::new(AtomicBool::new(false)),
        trusted_fps: Arc::new(Mutex::new(HashSet::new())),
        pending_inbound: Arc::new(Mutex::new(None)),
        next_pending_id: Arc::new(AtomicU64::new(1)),
        next_remote_shot_id: AtomicU64::new(1),
        session: None,
    });

    Ok(json!({
        "ok": true,
        "fingerprint": fingerprint,
        "personal": personal_info,
    }))
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_com_yomage_unbezel_UnbezelNative_nativeStartListen(
    mut env: JNIEnv<'_>,
    _class: JClass<'_>,
    port: jint,
    side: JString<'_>,
    allow_agent: jboolean,
    trusted_fps: JString<'_>,
) -> jstring {
    let side_str: String = env
        .get_string(&side)
        .map_or_else(|_| "top".to_owned(), Into::into);
    let trusted_csv: String = if trusted_fps.is_null() {
        String::new()
    } else {
        env.get_string(&trusted_fps).map_or_default(Into::into)
    };
    let edge = parse_edge(&side_str);
    let allow = allow_agent != 0;

    let res = start_listen_inner(port.max(0) as u16, edge, allow, &trusted_csv);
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
    trusted_csv: &str,
) -> Result<serde_json::Value, String> {
    let mut guard = engine_cell().lock().expect("engine lock");
    let eng = guard
        .as_mut()
        .ok_or_else(|| "Unbezel engine not initialized".to_owned())?;
    if eng.personal.migrated() {
        return Err("此设备已升级，请从我的设备连接".into());
    }
    stop_active(eng);

    {
        let mut set = eng.trusted_fps.lock().expect("trusted_fps lock");
        set.clear();
        for token in trusted_csv.split(',') {
            let clean = token.trim();
            if !clean.is_empty() {
                set.insert(clean.to_ascii_uppercase());
            }
        }
    }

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
    eng.allow_agent.store(allow_agent, Ordering::Relaxed);
    let allow_flag = Arc::clone(&eng.allow_agent);
    let trusted_fps = Arc::clone(&eng.trusted_fps);
    let pending_inbound = Arc::clone(&eng.pending_inbound);
    let next_pending_id = Arc::clone(&eng.next_pending_id);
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
            let peer_fp = session.remote_fingerprint().short_code();
            let already_trusted = trusted_fps
                .lock()
                .expect("trusted_fps lock")
                .contains(&peer_fp.to_ascii_uppercase());

            if !already_trusted {
                // Hold untrusted inbound peer outside LivePeerRuntime until user explicitly approves.
                let req_id = next_pending_id.fetch_add(1, Ordering::Relaxed);
                let (reply_tx, reply_rx) = oneshot::channel();
                {
                    let mut slot = pending_inbound.lock().expect("pending_inbound lock");
                    *slot = Some(PendingInboundSlot {
                        req_id,
                        fingerprint: peer_fp.clone(),
                        reply: reply_tx,
                    });
                }
                let plat_str = format!("{:?}", peer.platform);
                let remote_addr = session.remote_addr().to_string();
                bridge.emit_inbound_pending(
                    req_id,
                    peer.id.as_str(),
                    &plat_str,
                    &peer_fp,
                    &remote_addr,
                );
                bridge.emit_log(
                    "warn",
                    &format!("收到未知设备「{}」（配对码 {peer_fp}）接入请求，等待人工确认", peer.id),
                );

                let decision = tokio::select! {
                    _ = stop_rx.changed() => None,
                    res = timeout(Duration::from_secs(60), reply_rx) => match res {
                        Ok(Ok(approved)) => Some(approved),
                        _ => Some(false),
                    }
                };
                {
                    let mut slot = pending_inbound.lock().expect("pending_inbound lock");
                    if slot.as_ref().is_some_and(|s| s.req_id == req_id) {
                        *slot = None;
                    }
                }
                bridge.emit_inbound_cleared(req_id);

                match decision {
                    None => {
                        session.close("listener stopped");
                        break;
                    }
                    Some(false) => {
                        session.close("inbound connection rejected or timed out");
                        bridge.emit_log(
                            "warn",
                            &format!("已拒绝或超时关闭设备「{}」（配对码 {peer_fp}）的接入请求", peer.id),
                        );
                        continue;
                    }
                    Some(true) => {}
                }
            }

            let rtt_ms = session.rtt().as_secs_f64() * 1000.0;
            bridge.emit_state_json(
                &json!({
                    "mode": "connected",
                    "listen_addr": addr_copy,
                    "peer": peer,
                    "peer_fp": peer_fp,
                    "rtt_ms": rtt_ms,
                })
                .to_string(),
            );
            bridge.emit_log(
                "ok",
                &format!("已连接 {} ({:?}) | RTT {:.2}ms", peer.id, peer.platform, rtt_ms),
            );

            let mut cfg = RuntimeConfig::new(side, inbox_dir.clone());
            cfg.allow_agent = allow_flag.load(Ordering::Acquire);
            cfg.allow_agent_flag = Some(Arc::clone(&allow_flag));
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
    expected_fp: JString<'_>,
    expected_id: JString<'_>,
    attempt_id: jlong,
) -> jstring {
    let target_str: String = env.get_string(&target).map_or_default(Into::into);
    let side_str: String = env
        .get_string(&side)
        .map_or_else(|_| "top".to_owned(), Into::into);
    let expected_fp_str: String = if expected_fp.is_null() {
        String::new()
    } else {
        env.get_string(&expected_fp).map_or_default(Into::into)
    };
    let edge = parse_edge(&side_str);
    let allow = allow_agent != 0;
    let expected_id: String = env.get_string(&expected_id).map_or_default(Into::into);

    let res = connect_inner(&target_str, edge, allow, expected_id, expected_fp_str, attempt_id);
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
    expected_id: String,
    expected_fp: String,
    attempt_id: i64,
) -> Result<serde_json::Value, String> {
    let addr: SocketAddr = target_str
        .trim()
        .parse()
        .map_err(|e| format!("invalid target `{target_str}`: {e}"))?;

    let mut guard = engine_cell().lock().expect("engine lock");
    let eng = guard
        .as_mut()
        .ok_or_else(|| "Unbezel engine not initialized".to_owned())?;
    if eng.personal.migrated() {
        return Err("此设备已升级，请从我的设备连接".into());
    }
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
    eng.allow_agent.store(allow_agent, Ordering::Relaxed);
    let allow_flag = Arc::clone(&eng.allow_agent);

    let join = eng.rt.spawn(async move {
        let emit = |mut state: serde_json::Value| {
            state["attempt_id"] = json!(attempt_id);
            state["target"] = json!(addr.to_string());
            bridge.emit_state_json(&state.to_string());
        };
        emit(json!({"mode": "connecting"}));
        let result = tokio::select! {
            _ = stop_rx.changed() => {
                emit(json!({"mode":"idle"}));
                return plat_rx;
            }
            result = unbezel_runtime::mobile_link::dial(local_device.clone(), identity, addr,
                &expected_id, &expected_fp) => result,
        };
        let (node, session) = match result {
            Ok(pair) => pair,
            Err(e) => {
                let mismatch = matches!(e, unbezel_runtime::mobile_link::DialError::IdentityChanged);
                bridge.emit_log("warn", e.message());
                emit(json!({"mode":"idle","mismatch":mismatch,"error":e.message()}));
                return plat_rx;
            }
        };
        let peer = session.remote_device().clone();
        let fp = session.remote_fingerprint();
        let rtt_ms = session.rtt().as_secs_f64() * 1000.0;
        let mut cfg = RuntimeConfig::new(side, inbox_dir);
        cfg.allow_agent = allow_flag.load(Ordering::Acquire);

        cfg.allow_agent_flag = Some(Arc::clone(&allow_flag));
        cfg.engine_config.heartbeat_timeout_ms = 4_000;
        let mut handle = match LivePeerRuntime::spawn_reusable(local_device, session, services, plat_rx, cfg) {
            Ok(h) => h,
            Err(e) => {
                bridge.emit_log("error", &format!("启动运行时失败: {e}"));
                emit(json!({"mode":"idle","error":e}));
                return mpsc::unbounded_channel().1;
            }
        };
        *active_peer.write().await = Some(handle.control());

        emit(json!({"mode":"connected", "peer":peer, "peer_fp":fp.short_code(),
            "peer_pin":fp.full_hex(), "rtt_ms":rtt_ms}));
        bridge.emit_log("ok", &format!("已连接 {} | RTT {:.2}ms", peer.id, rtt_ms));
        loop {
            tokio::select! {
                _ = stop_rx.changed() => break,
                note = handle.notifications.recv() => {
                    let Some(note) = note else { break; };
                    if handle_note(&bridge, note) { break; }
                }
            }
        }
        *active_peer.write().await = None;

        let rx = handle.shutdown_reusable().await.unwrap_or_else(|_| mpsc::unbounded_channel().1);
        node.close("done");
        emit(json!({"mode":"idle"}));
        rx
    });

    eng.session = Some(ActiveSession { stop_tx, join });
    Ok(json!({ "ok": true }))
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_com_yomage_unbezel_UnbezelNative_nativeRespondInbound(
    _env: JNIEnv<'_>,
    _class: JClass<'_>,
    req_id: jlong,
    approve: jboolean,
    remember: jboolean,
) {
    let approved = approve != 0;
    let should_remember = approved && remember != 0;
    if let Ok(guard) = engine_cell().lock()
        && let Some(eng) = guard.as_ref()
    {
        let mut slot = eng.pending_inbound.lock().expect("pending_inbound lock");
        if slot.as_ref().is_some_and(|s| s.req_id == req_id.max(0) as u64)
            && let Some(pending) = slot.take()
        {
            if should_remember {
                eng.trusted_fps
                    .lock()
                    .expect("trusted_fps lock")
                    .insert(pending.fingerprint.to_ascii_uppercase());
            }
            let _ = pending.reply.send(approved);
        }
    }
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
        if eng.personal.migrated() {
            let _ = eng.personal.request(r#"{"action":"publish"}"#);
            return;
        }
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
pub extern "system" fn Java_com_yomage_unbezel_UnbezelNative_nativeSetAllowAgent(
    _env: JNIEnv<'_>,
    _class: JClass<'_>,
    allow_agent: jboolean,
) {
    let allow = allow_agent != 0;
    if let Ok(guard) = engine_cell().lock()
        && let Some(eng) = guard.as_ref()
    {
        // Authoritative atomic store read live by LivePeerRuntime::is_agent_allowed();
        // avoids task-reordering races on rapid On -> Off toggles.
        let _ = eng
            .personal
            .request(&json!({"action":"permission", "allow":allow}).to_string());
        eng.allow_agent.store(allow, Ordering::Release);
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
pub extern "system" fn Java_com_yomage_unbezel_UnbezelNative_nativeMobileTable(
    mut env: JNIEnv<'_>, _class: JClass<'_>, request: JString<'_>,
) {
    let request:String = env.get_string(&request).map_or_default(Into::into);
    if let Ok(guard) = engine_cell().lock() && let Some(eng) = guard.as_ref() {
        let active = Arc::clone(&eng.active_peer);
        eng.rt.spawn(async move {
            if let Some(peer) = active.read().await.clone() {
                let _ = peer.send(RuntimeCommand::MobileTable(request));
            }
        });
    }
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_com_yomage_unbezel_UnbezelNative_nativeTakeShelfItem(
    _env: JNIEnv<'_>,
    _class: JClass<'_>,
    payload_id: jlong,
) {
    if let Ok(guard) = engine_cell().lock()
        && let Some(eng) = guard.as_ref()
    {
        let peer_lock = Arc::clone(&eng.active_peer);
        let id = PayloadId(payload_id.max(0) as u64);
        eng.rt.spawn(async move {
            if let Some(peer) = peer_lock.read().await.clone() {
                let _ = peer.send(RuntimeCommand::TakeShelfItem { payload_id: id });
            }
        });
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

#[unsafe(no_mangle)]
pub extern "system" fn Java_com_yomage_unbezel_UnbezelNative_nativeCheckConnection(
    _env: JNIEnv<'_>, _class: JClass<'_>,
) {
    if let Ok(guard) = engine_cell().lock()
        && let Some(eng) = guard.as_ref()
    {
        let active_peer = Arc::clone(&eng.active_peer);
        eng.rt.spawn(async move {
            if let Some(peer) = active_peer.read().await.as_ref() {
                let _ = peer.send(RuntimeCommand::CheckConnection);
            }
        });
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

fn dispatch_remote_action(action: AgentAction) -> Result<serde_json::Value, String> {
    if let Ok(guard) = engine_cell().lock()
        && let Some(eng) = guard.as_ref()
    {
        let peer_lock = Arc::clone(&eng.active_peer);
        let bridge = Arc::clone(&eng.bridge);
        eng.rt.spawn(async move {
            let peer = peer_lock.read().await.clone();
            let ev = mobile_link::exec_remote_action_event(peer, action).await;
            bridge.emit_remote_action_result(&ev.to_string());
        });
        Ok(json!({ "ok": true }))
    } else {
        Err("engine not initialized".to_owned())
    }
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_com_yomage_unbezel_UnbezelNative_nativeRequestRemoteScreenshot(
    mut env: JNIEnv<'_>,
    _class: JClass<'_>,
    max_width: jint,
) -> jstring {
    let res = if let Ok(guard) = engine_cell().lock()
        && let Some(eng) = guard.as_ref()
    {
        let req_id = eng.next_remote_shot_id.fetch_add(1, Ordering::Relaxed);
        let peer_lock = Arc::clone(&eng.active_peer);
        let bridge = Arc::clone(&eng.bridge);
        let cap_w = u32::try_from(max_width.max(0)).unwrap_or(1280);
        eng.rt.spawn(async move {
            let peer = peer_lock.read().await.clone();
            let ev = mobile_link::request_remote_screenshot_event(peer, req_id, cap_w).await;
            bridge.emit_remote_screenshot(&ev.to_string());
        });
        Ok(json!({ "ok": true, "request_id": req_id }))
    } else {
        Err("engine not initialized".to_owned())
    };
    jni_json_result(&mut env, res)
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_com_yomage_unbezel_UnbezelNative_nativeRemoteClick(
    mut env: JNIEnv<'_>,
    _class: JClass<'_>,
    x_px: jfloat,
    y_px: jfloat,
    button: jint,
    count: jint,
) -> jstring {
    let btn = u8::try_from(button.clamp(0, 2)).unwrap_or(0);
    let cnt = u8::try_from(count.clamp(1, 3)).unwrap_or(1);
    let res = dispatch_remote_action(mobile_link::pointer_click_action(x_px, y_px, btn, cnt));
    jni_json_result(&mut env, res)
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_com_yomage_unbezel_UnbezelNative_nativeRemoteScroll(
    mut env: JNIEnv<'_>,
    _class: JClass<'_>,
    dx: jfloat,
    dy: jfloat,
) -> jstring {
    let res = dispatch_remote_action(mobile_link::pointer_scroll_action(dx, dy));
    jni_json_result(&mut env, res)
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_com_yomage_unbezel_UnbezelNative_nativeRemoteTypeText(
    mut env: JNIEnv<'_>,
    _class: JClass<'_>,
    text: JString<'_>,
) -> jstring {
    let s: String = env.get_string(&text).map_or_default(Into::into);
    let res = if s.is_empty() {
        Err("empty text".to_owned())
    } else {
        dispatch_remote_action(mobile_link::keyboard_type_text_action(s))
    };
    jni_json_result(&mut env, res)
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
    let mut guard = engine_cell().lock().map_err(|_| "engine lock")?;
    let eng = guard.as_mut().ok_or("engine not initialized")?;
    eng.personal.clone().submit(raw, || stop_active(eng))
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
        && let Some(mut eng) = guard.take()
    {
        stop_active(&mut eng);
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
        RuntimeNotification::MobileTable(value) => {
            bridge.emit_table(&value.to_string());
            false
        }
        RuntimeNotification::ShelfParked(item) => {
            let (summary, file_count) = match &item.offer.kind {
                PayloadKind::Files { entries } if entries.len() == 1 => {
                    (entries[0].relative_path.clone(), 1usize)
                }
                PayloadKind::Files { entries } if !entries.is_empty() => (
                    format!("{} 等 {} 个文件", entries[0].relative_path, entries.len()),
                    entries.len(),
                ),
                _ => ("共享文件".to_owned(), 1usize),
            };
            bridge.emit_shelf_parked(
                item.offer.id.0,
                item.offer.source.as_str(),
                &summary,
                item.offer.total_bytes,
                file_count,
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
            payload_id,
            relative_path,
            saved_path,
            bytes_transferred,
            blake3_hex,
            ..
        } => {
            bridge.emit_file_received(
                payload_id.0,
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
