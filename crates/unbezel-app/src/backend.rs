//! Async Tokio backend orchestrating permissions, mDNS discovery, QUIC live sessions,
//! local Control IPC, and remote AI test-bench operations for `unbezel-app`.

use std::{
    collections::HashMap,
    net::{Ipv4Addr, SocketAddr},
    path::PathBuf,
    sync::{
        Arc,
        atomic::Ordering,
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tao::event_loop::EventLoopProxy;
use tokio::{
    sync::{mpsc, watch},
    time::{self, MissedTickBehavior, timeout},
};
use unbezel_platform::{
    PermissionKind, PlatformEvent, check_os_permissions, open_permission_settings,
    query_primary_display, request_os_permission, start_native_platform,
};
use unbezel_proto::{
    AgentAction, AgentKeyboardAction, AgentPointerAction, DeviceCapabilities, DeviceId, DeviceInfo,
    DeviceRole, Edge, ImageFormat, MouseButton, Platform, ScreenCaptureRequest,
};
use unbezel_runtime::{
    DaemonControlState, IpcServerGuard, LivePeerRuntime, PlatformServices, RuntimeCommand,
    RuntimeConfig, RuntimeNotification, default_control_path, execute_agent_action,
    split_platform_bundle, start_ipc_server,
};
use unbezel_transport::{
    DiscoveredPeer, DiscoveryEvent, DiscoveryService, NodeIdentity, QuicConfig, QuicNode,
    TrustStore, run_network_doctor,
};

/// Custom event pushed from the Tokio backend into the `tao` UI event loop.
#[derive(Debug, Clone)]
pub(crate) enum UiPushEvent {
    Json(String),
}

/// Commands posted from the `WebView` UI (`window.ipc.postMessage`) to the Rust backend.
#[derive(Debug, Deserialize)]
#[serde(tag = "cmd", rename_all = "snake_case")]
pub(crate) enum UiCommand {
    Init,
    RefreshPermissions,
    RequestPermission {
        kind: String,
    },
    OpenPermissionSettings {
        kind: String,
    },
    RunNetDoctor,
    SetConfig {
        device_id: Option<String>,
        peer_side: Option<String>,
        allow_agent: Option<bool>,
    },
    StartListen {
        port: Option<u16>,
    },
    ConnectPeer {
        target: String,
    },
    StopSession,
    FocusLocal,
    FocusPeer,
    EmergencyEscape,
    CaptureScreen {
        target: String,
        max_width: Option<u32>,
    },
    RemoteClick {
        target: String,
        x_px: f32,
        y_px: f32,
        button: Option<String>,
        count: Option<u8>,
    },
    RemoteType {
        target: String,
        text: String,
    },
    ClipboardRead {
        target: String,
    },
    ClipboardWrite {
        target: String,
        text: String,
    },
    PasteRemoteClipboard,
    OpenInbox,
}

#[derive(Debug, Clone, Serialize)]
struct PeerCardDto {
    id: String,
    name: String,
    platform: String,
    fingerprint: String,
    addr: String,
}

#[derive(Debug, Clone, Serialize)]
struct ShelfLandingDto {
    relative_path: String,
    saved_path: String,
    bytes: u64,
    blake3: String,
    time: String,
}

#[derive(Debug, Clone, Serialize)]
struct ClipboardOfferDto {
    id: u64,
    source: String,
    total_bytes: u64,
    mime_types: Vec<String>,
}

struct ActiveSessionRunner {
    stop_tx: watch::Sender<bool>,
    join: tokio::task::JoinHandle<mpsc::UnboundedReceiver<PlatformEvent>>,
}

struct BackendState {
    proxy: EventLoopProxy<UiPushEvent>,
    local_device: DeviceInfo,
    identity: NodeIdentity,
    fingerprint: String,
    peer_side: Edge,
    allow_agent: bool,
    inbox_dir: PathBuf,
    ctl_port: u16,
    daemon_state: Arc<DaemonControlState>,
    _ipc_guard: Option<IpcServerGuard>,
    platform_ready: bool,
    platform_error: Option<String>,
    plat_rx: Option<mpsc::UnboundedReceiver<PlatformEvent>>,
    mode: String, // "idle" | "listening" | "connecting" | "connected"
    listen_addr: Option<String>,
    connected_peer: Option<DeviceInfo>,
    connected_rtt_ms: Option<f64>,
    active_focus: String,
    focus_reason: String,
    discovered: HashMap<String, PeerCardDto>,
    last_offer: Option<ClipboardOfferDto>,
    shelf_files: Vec<ShelfLandingDto>,
    session_runner: Option<ActiveSessionRunner>,
}

/// Spawns the dedicated Tokio backend thread and returns the command sender for the `WebView` IPC handler.
pub(crate) fn spawn_backend(proxy: EventLoopProxy<UiPushEvent>) -> mpsc::UnboundedSender<UiCommand> {
    let (tx, rx) = mpsc::unbounded_channel();
    std::thread::Builder::new()
        .name("unbezel-app-backend".to_owned())
        .spawn(move || {
            let rt = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .expect("build tokio runtime");
            rt.block_on(run_backend(proxy, rx));
        })
        .expect("spawn backend thread");
    tx
}

#[allow(clippy::too_many_lines)]
async fn run_backend(
    proxy: EventLoopProxy<UiPushEvent>,
    mut ui_rx: mpsc::UnboundedReceiver<UiCommand>,
) {
    let default_id = default_device_id();
    let display = query_primary_display();
    let local_device = DeviceInfo::new(
        DeviceId::new(default_id.as_str()),
        format!("Unbezel ({default_id})"),
        current_platform(),
        DeviceRole::Control,
        display,
        DeviceCapabilities::desktop_full(),
    );
    let identity = NodeIdentity::generate(&default_id).expect("generate node identity");
    let fingerprint = identity.fingerprint().to_string();
    let inbox_dir = std::env::temp_dir().join("unbezel-shelf-inbox");
    let _ = std::fs::create_dir_all(&inbox_dir);

    let daemon_state = Arc::new(DaemonControlState::new(
        local_device.clone(),
        true, // GUI enables local/remote agent control by default; user can toggle in UI
        None,
    ));

    let ipc_guard = start_ipc_server(Arc::clone(&daemon_state), 0, default_control_path())
        .await
        .ok();
    let ctl_port = ipc_guard.as_ref().map_or(0, |g| g.info.port);

    let mut st = BackendState {
        proxy,
        local_device,
        identity,
        fingerprint,
        peer_side: if cfg!(target_os = "macos") {
            Edge::Left
        } else {
            Edge::Right
        },
        allow_agent: true,
        inbox_dir,
        ctl_port,
        daemon_state,
        _ipc_guard: ipc_guard,
        platform_ready: false,
        platform_error: None,
        plat_rx: None,
        mode: "idle".to_owned(),
        listen_addr: None,
        connected_peer: None,
        connected_rtt_ms: None,
        active_focus: default_id.clone(),
        focus_reason: "Initial".to_owned(),
        discovered: HashMap::new(),
        last_offer: None,
        shelf_files: Vec::new(),
        session_runner: None,
    };

    // Attempt initial native platform startup (succeeds immediately on Windows or authorized macOS).
    st.try_init_platform().await;

    // Start continuous LAN mDNS browser.
    let (disc_tx, mut disc_rx) = mpsc::unbounded_channel();
    let _discovery_keepalive = start_mdns_browser(&default_id, disc_tx);

    // Channel for session runner status updates back to main backend loop.
    let (evt_tx, mut evt_rx) = mpsc::unbounded_channel::<SessionUiEvent>();

    let mut perm_tick = time::interval(Duration::from_secs(2));
    perm_tick.set_missed_tick_behavior(MissedTickBehavior::Skip);

    st.push_state();
    st.push_log(
        "info",
        &format!(
            "Unbezel 就绪 | 本机={} ({:?}) | 控制 IPC 127.0.0.1:{}",
            st.local_device.id, st.local_device.platform, st.ctl_port
        ),
    );

    loop {
        tokio::select! {
            Some(cmd) = ui_rx.recv() => {
                handle_ui_command(&mut st, cmd, &evt_tx).await;
            }
            Some(dev) = disc_rx.recv() => {
                handle_discovery_event(&mut st, dev);
            }
            Some(se) = evt_rx.recv() => {
                handle_session_ui_event(&mut st, se).await;
            }
            _ = perm_tick.tick() => {
                let perms = check_os_permissions();
                if perms.accessibility && !st.platform_ready {
                    st.try_init_platform().await;
                }
                st.push_permissions();
            }
        }
    }
}

#[derive(Debug)]
enum SessionUiEvent {
    Listening(String),
    Connected {
        peer: DeviceInfo,
        rtt_ms: f64,
    },
    FocusChanged {
        active: String,
        reason: String,
    },
    ClipboardOffer(ClipboardOfferDto),
    ClipboardMaterialized {
        bytes: usize,
        mime: String,
        ms: f64,
    },
    ShelfParked {
        source: String,
        bytes: u64,
    },
    ShelfReceived(ShelfLandingDto),
    Warning(String),
    Disconnected(String),
    Stopped(Option<String>),
}

impl BackendState {
    async fn try_init_platform(&mut self) {
        if self.platform_ready {
            return;
        }
        match start_native_platform() {
            Ok(bundle) => match split_platform_bundle(bundle) {
                Ok((services, rx)) => {
                    *self.daemon_state.services.write().await = Some(services);
                    self.plat_rx = Some(rx);
                    self.platform_ready = true;
                    self.platform_error = None;
                    self.push_log("ok", "原生输入捕获与截屏引擎初始化成功");
                    self.push_state();
                }
                Err(e) => {
                    self.platform_error = Some(e);
                }
            },
            Err(e) => {
                self.platform_error = Some(e.to_string());
            }
        }
    }

    fn push_event(&self, kind: &str, payload: &Value) {
        let msg = json!({
            "type": kind,
            "data": payload,
        });
        let _ = self.proxy.send_event(UiPushEvent::Json(msg.to_string()));
    }

    fn push_log(&self, level: &str, message: &str) {
        self.push_event(
            "log",
            &json!({
                "time": now_hms(),
                "level": level,
                "message": message,
            }),
        );
    }

    fn push_permissions(&self) {
        let p = check_os_permissions();
        self.push_event(
            "permissions",
            &json!({
                "accessibility": p.accessibility,
                "screen_recording": p.screen_recording,
                "needs_accessibility_prompt": p.needs_accessibility_prompt,
                "needs_screen_recording_prompt": p.needs_screen_recording_prompt,
                "platform_ready": self.platform_ready,
                "platform_error": self.platform_error,
            }),
        );
    }

    fn push_state(&self) {
        let p = check_os_permissions();
        let mut peers: Vec<&PeerCardDto> = self.discovered.values().collect();
        peers.sort_by(|a, b| a.id.cmp(&b.id));
        let lan_ip = unbezel_transport::discovery::detect_local_lan_ipv4()
            .map_or_else(|| "127.0.0.1".to_owned(), |ip| ip.to_string());

        self.push_event(
            "state",
            &json!({
                "os": std::env::consts::OS,
                "local_device": self.local_device,
                "fingerprint": self.fingerprint,
                "lan_ip": lan_ip,
                "peer_side": format!("{:?}", self.peer_side).to_ascii_lowercase(),
                "allow_agent": self.allow_agent,
                "ctl_port": self.ctl_port,
                "control_file": default_control_path().display().to_string(),
                "inbox_dir": self.inbox_dir.display().to_string(),
                "mode": self.mode,
                "listen_addr": self.listen_addr,
                "connected_peer": self.connected_peer,
                "connected_rtt_ms": self.connected_rtt_ms,
                "active_focus": self.active_focus,
                "focus_reason": self.focus_reason,
                "discovered_peers": peers,
                "last_offer": self.last_offer,
                "shelf_files": self.shelf_files,
                "permissions": {
                    "accessibility": p.accessibility,
                    "screen_recording": p.screen_recording,
                    "needs_accessibility_prompt": p.needs_accessibility_prompt,
                    "needs_screen_recording_prompt": p.needs_screen_recording_prompt,
                    "platform_ready": self.platform_ready,
                    "platform_error": self.platform_error,
                }
            }),
        );
    }

    async fn stop_active_session(&mut self) {
        if let Some(runner) = self.session_runner.take() {
            let _ = runner.stop_tx.send(true);
            if let Ok(rx) = runner.join.await {
                self.plat_rx = Some(rx);
            }
        }
        *self.daemon_state.active_peer.write().await = None;
        "idle".clone_into(&mut self.mode);
        self.listen_addr = None;
        self.connected_peer = None;
        self.connected_rtt_ms = None;
        self.local_device.id.as_str().clone_into(&mut self.active_focus);
        "Initial".clone_into(&mut self.focus_reason);
        self.push_state();
    }
}

#[allow(clippy::too_many_lines)]
async fn handle_ui_command(
    st: &mut BackendState,
    cmd: UiCommand,
    evt_tx: &mpsc::UnboundedSender<SessionUiEvent>,
) {
    match cmd {
        UiCommand::Init => {
            st.push_state();
        }
        UiCommand::RefreshPermissions => {
            let p = check_os_permissions();
            if p.accessibility && !st.platform_ready {
                st.try_init_platform().await;
            }
            st.push_state();
            st.push_log("info", "已刷新系统权限状态");
        }
        UiCommand::RequestPermission { kind } => {
            let pk = parse_permission_kind(&kind);
            let granted = request_os_permission(pk);
            if granted && !st.platform_ready {
                st.try_init_platform().await;
            }
            st.push_state();
            st.push_log(
                if granted { "ok" } else { "warn" },
                &format!(
                    "已向系统请求 {kind} 权限（当前状态：{}；若刚在系统设置勾选，请稍等 2 秒自动生效）",
                    if granted { "已授权" } else { "等待系统设置授权" }
                ),
            );
        }
        UiCommand::OpenPermissionSettings { kind } => {
            let pk = parse_permission_kind(&kind);
            match open_permission_settings(pk) {
                Ok(()) => st.push_log("info", &format!("已打开系统设置（{kind}）")),
                Err(e) => st.push_log("error", &format!("打开系统设置失败: {e}")),
            }
        }
        UiCommand::RunNetDoctor => {
            let diag = tokio::task::spawn_blocking(run_network_doctor)
                .await
                .ok();
            if let Some(d) = diag {
                st.push_event(
                    "net_doctor",
                    &json!({
                        "primary_ip": d.local_lan_ipv4.map(|ip| ip.to_string()),
                        "all_ips": d.all_lan_ipv4s.iter().map(ToString::to_string).collect::<Vec<_>>(),
                        "tun_proxy": d.detected_tun_proxy,
                        "udp_bind_ok": d.udp_bind_ok,
                        "mdns_ok": d.mdns_daemon_ok,
                        "notes": d.notes,
                    }),
                );
                st.push_log("ok", "网络自检完成");
            }
        }
        UiCommand::SetConfig {
            device_id,
            peer_side,
            allow_agent,
        } => {
            if let Some(id) = device_id
                && !id.trim().is_empty()
                && id.trim() != st.local_device.id.as_str()
            {
                let trimmed = id.trim().to_owned();
                st.local_device.id = DeviceId::new(trimmed.as_str());
                st.local_device.name = format!("Unbezel ({trimmed})");
                if let Ok(ident) = NodeIdentity::generate(&trimmed) {
                    st.fingerprint = ident.fingerprint().to_string();
                    st.identity = ident;
                }
                *st.daemon_state.local_device.write().await = st.local_device.clone();
            }
            if let Some(side) = peer_side {
                st.peer_side = parse_edge(&side);
            }
            if let Some(allow) = allow_agent {
                st.allow_agent = allow;
                st.daemon_state.allow_agent.store(allow, Ordering::Relaxed);
            }
            st.push_state();
        }
        UiCommand::StartListen { port } => {
            if !st.platform_ready {
                st.try_init_platform().await;
            }
            if !st.platform_ready {
                let err = st
                    .platform_error
                    .clone()
                    .unwrap_or_else(|| "请先完成无障碍权限授权".to_owned());
                st.push_log("error", &format!("无法启动监听：{err}"));
                st.push_state();
                return;
            }
            st.stop_active_session().await;
            let Some(plat_rx) = st.plat_rx.take() else {
                st.push_log("error", "平台事件通道忙，请重试");
                return;
            };
            let Some(services) = st.daemon_state.services.read().await.clone() else {
                st.plat_rx = Some(plat_rx);
                st.push_log("error", "平台服务未就绪");
                return;
            };

            let (stop_tx, stop_rx) = watch::channel(false);
            let local_dev = st.local_device.clone();
            let identity = st.identity.clone();
            let side = st.peer_side;
            let inbox = st.inbox_dir.clone();
            let allow_agent = st.allow_agent;
            let daemon_state = Arc::clone(&st.daemon_state);
            let tx = evt_tx.clone();
            let bind_port = port.unwrap_or(0);

            "listening".clone_into(&mut st.mode);
            st.push_state();

            let join = tokio::spawn(run_listen_session(
                local_dev,
                identity,
                bind_port,
                side,
                inbox,
                allow_agent,
                services,
                plat_rx,
                daemon_state,
                stop_rx,
                tx,
            ));
            st.session_runner = Some(ActiveSessionRunner { stop_tx, join });
        }
        UiCommand::ConnectPeer { target } => {
            if !st.platform_ready {
                st.try_init_platform().await;
            }
            if !st.platform_ready {
                let err = st
                    .platform_error
                    .clone()
                    .unwrap_or_else(|| "请先完成无障碍权限授权".to_owned());
                st.push_log("error", &format!("无法连接：{err}"));
                st.push_state();
                return;
            }
            let addr: SocketAddr = match target.trim().parse() {
                Ok(a) => a,
                Err(e) => {
                    st.push_log("error", &format!("目标地址 `{target}` 格式无效: {e}"));
                    return;
                }
            };
            st.stop_active_session().await;
            let Some(plat_rx) = st.plat_rx.take() else {
                st.push_log("error", "平台事件通道忙，请重试");
                return;
            };
            let Some(services) = st.daemon_state.services.read().await.clone() else {
                st.plat_rx = Some(plat_rx);
                st.push_log("error", "平台服务未就绪");
                return;
            };

            let (stop_tx, stop_rx) = watch::channel(false);
            let local_dev = st.local_device.clone();
            let identity = st.identity.clone();
            let side = st.peer_side;
            let inbox = st.inbox_dir.clone();
            let allow_agent = st.allow_agent;
            let daemon_state = Arc::clone(&st.daemon_state);
            let tx = evt_tx.clone();

            "connecting".clone_into(&mut st.mode);
            st.push_log("info", &format!("正在连接对端 {addr}..."));
            st.push_state();

            let join = tokio::spawn(run_connect_session(
                local_dev,
                identity,
                addr,
                side,
                inbox,
                allow_agent,
                services,
                plat_rx,
                daemon_state,
                stop_rx,
                tx,
            ));
            st.session_runner = Some(ActiveSessionRunner { stop_tx, join });
        }
        UiCommand::StopSession => {
            st.stop_active_session().await;
            st.push_log("info", "已停止当前跨屏会话");
        }
        UiCommand::FocusLocal => {
            if let Some(peer) = st.daemon_state.active_peer.read().await.clone() {
                let _ = peer.send(RuntimeCommand::FocusLocal);
            }
        }
        UiCommand::FocusPeer => {
            if let Some(peer) = st.daemon_state.active_peer.read().await.clone() {
                let _ = peer.send(RuntimeCommand::FocusPeer);
            }
        }
        UiCommand::EmergencyEscape => {
            if let Some(peer) = st.daemon_state.active_peer.read().await.clone() {
                let _ = peer.send(RuntimeCommand::EmergencyEscape);
            } else if let Some(services) = st.daemon_state.services.read().await.clone() {
                let _ = services.injector.release_all();
                let _ = services.capture.set_capture_locked(false);
            }
            st.push_log("warn", "已触发紧急逃生：焦点收回本机并释放所有按键");
        }
        UiCommand::CaptureScreen { target, max_width } => {
            handle_capture_screen(st, &target, max_width).await;
        }
        UiCommand::RemoteClick {
            target,
            x_px,
            y_px,
            button,
            count,
        } => {
            let btn = match button.as_deref().unwrap_or("left") {
                "right" => MouseButton::Right,
                "middle" => MouseButton::Middle,
                _ => MouseButton::Left,
            };
            let action = AgentAction::Pointer(AgentPointerAction::Click {
                x_px,
                y_px,
                button: btn,
                count: count.unwrap_or(1),
            });
            exec_ui_agent_action(st, &target, action, &format!("点击 ({x_px:.0}, {y_px:.0})"))
                .await;
        }
        UiCommand::RemoteType { target, text } => {
            let preview = text.clone();
            let action = AgentAction::Keyboard(AgentKeyboardAction::TypeText { text });
            exec_ui_agent_action(st, &target, action, &format!("输入文本 `{preview}`")).await;
        }
        UiCommand::ClipboardRead { target } => {
            let action = AgentAction::ClipboardRead {
                mime_type: "text/plain".to_owned(),
            };
            let res = run_action_for_target(st, &target, action).await;
            match res {
                Ok(resp) if resp.ok => {
                    let text = resp
                        .clipboard_bytes
                        .as_deref()
                        .and_then(|b| std::str::from_utf8(b).ok())
                        .unwrap_or("(非文本/空)")
                        .to_owned();
                    st.push_event(
                        "clipboard_read",
                        &json!({ "target": target, "text": text }),
                    );
                    st.push_log("ok", &format!("读取 {target} 剪贴板成功（{} 字符）", text.chars().count()));
                }
                Ok(resp) => {
                    st.push_log(
                        "error",
                        &format!(
                            "读取 {target} 剪贴板失败: {}",
                            resp.error.unwrap_or_else(|| "unknown".to_owned())
                        ),
                    );
                }
                Err(e) => st.push_log("error", &format!("读取 {target} 剪贴板失败: {e}")),
            }
        }
        UiCommand::ClipboardWrite { target, text } => {
            let action = AgentAction::ClipboardWrite {
                mime_type: "text/plain".to_owned(),
                bytes: text.into_bytes(),
            };
            exec_ui_agent_action(st, &target, action, "写入剪贴板").await;
        }
        UiCommand::PasteRemoteClipboard => {
            if let Some(peer) = st.daemon_state.active_peer.read().await.clone() {
                let _ = peer.send(RuntimeCommand::RequestRemoteClipboardPaste {
                    mime_type: "text/plain".to_owned(),
                });
                st.push_log("info", "已请求拉取远端惰性剪贴板正文...");
            } else {
                st.push_log("warn", "当前未连接远端设备");
            }
        }
        UiCommand::OpenInbox => {
            let _ = open_folder(&st.inbox_dir);
        }
    }
}

async fn handle_capture_screen(st: &BackendState, target: &str, max_width: Option<u32>) {
    let req = ScreenCaptureRequest {
        request_id: 0,
        region: None,
        max_width: max_width.or(Some(1280)),
        format: ImageFormat::Png,
    };
    let is_remote = target.eq_ignore_ascii_case("peer") || target.eq_ignore_ascii_case("remote");
    let res = if is_remote {
        if let Some(peer) = st.daemon_state.active_peer.read().await.clone() {
            peer.capture_remote_screen(req).await
        } else {
            Err("当前未连接远端设备".to_owned())
        }
    } else if let Some(peer) = st.daemon_state.active_peer.read().await.clone() {
        peer.capture_local_screen(req).await
    } else if let Some(services) = st.daemon_state.services.read().await.clone() {
        let cap = Arc::clone(&services.screen_capture);
        tokio::task::spawn_blocking(move || cap.capture_screen(&req))
            .await
            .map_err(|e| format!("capture panicked: {e}"))
            .and_then(|r| r.map_err(|e| e.to_string()))
    } else {
        Err("本机平台尚未初始化（请先授权无障碍与屏幕录制）".to_owned())
    };

    match res {
        Ok(cap) => {
            let b64 = BASE64.encode(&cap.bytes);
            st.push_event(
                "screenshot",
                &json!({
                    "target": target,
                    "width": cap.width,
                    "height": cap.height,
                    "logical_width": cap.logical_width,
                    "logical_height": cap.logical_height,
                    "scale_factor": cap.scale_factor,
                    "bytes_len": cap.bytes.len(),
                    "data_url": format!("data:{};base64,{b64}", cap.mime_type),
                }),
            );
            st.push_log(
                "ok",
                &format!(
                    "已抓取 {target} 屏幕：{}x{}px（逻辑 {}x{}，{} KB）",
                    cap.width,
                    cap.height,
                    cap.logical_width,
                    cap.logical_height,
                    cap.bytes.len() / 1024
                ),
            );
        }
        Err(e) => {
            st.push_log("error", &format!("抓取 {target} 屏幕失败: {e}"));
        }
    }
}

async fn run_action_for_target(
    st: &BackendState,
    target: &str,
    action: AgentAction,
) -> Result<unbezel_proto::AgentActionResponse, String> {
    let is_remote = target.eq_ignore_ascii_case("peer") || target.eq_ignore_ascii_case("remote");
    if is_remote {
        let peer = st
            .daemon_state
            .active_peer
            .read()
            .await
            .clone()
            .ok_or_else(|| "当前未连接远端设备".to_owned())?;
        peer.exec_remote_action(action).await
    } else if let Some(peer) = st.daemon_state.active_peer.read().await.clone() {
        peer.exec_local_action(action).await
    } else if let Some(services) = st.daemon_state.services.read().await.clone() {
        Ok(execute_agent_action(0, action, services.injector, services.clipboard).await)
    } else {
        Err("本机平台尚未初始化".to_owned())
    }
}

async fn exec_ui_agent_action(st: &BackendState, target: &str, action: AgentAction, label: &str) {
    match run_action_for_target(st, target, action).await {
        Ok(resp) if resp.ok => st.push_log("ok", &format!("[{target}] {label} 成功")),
        Ok(resp) => st.push_log(
            "error",
            &format!(
                "[{target}] {label} 被拒绝/失败: {}",
                resp.error.unwrap_or_else(|| "unknown".to_owned())
            ),
        ),
        Err(e) => st.push_log("error", &format!("[{target}] {label} 失败: {e}")),
    }
}

fn handle_discovery_event(st: &mut BackendState, ev: DiscoveryEvent) {
    match ev {
        DiscoveryEvent::PeerFound(DiscoveredPeer {
            device_id,
            name,
            platform,
            fingerprint,
            addrs,
        }) => {
            if device_id == st.local_device.id {
                return;
            }
            if let Some(addr) = addrs.iter().find(|a| a.is_ipv4()) {
                let id_s = device_id.as_str().to_owned();
                st.discovered.insert(
                    id_s.clone(),
                    PeerCardDto {
                        id: id_s,
                        name,
                        platform,
                        fingerprint,
                        addr: addr.to_string(),
                    },
                );
                st.push_state();
            }
        }
        DiscoveryEvent::PeerRemoved(id) => {
            if st.discovered.remove(id.as_str()).is_some() {
                st.push_state();
            }
        }
    }
}

async fn handle_session_ui_event(st: &mut BackendState, ev: SessionUiEvent) {
    match ev {
        SessionUiEvent::Listening(addr) => {
            "listening".clone_into(&mut st.mode);
            st.listen_addr = Some(addr.clone());
            st.connected_peer = None;
            st.connected_rtt_ms = None;
            st.push_log("info", &format!("正在监听 {addr}（mDNS 广播中），等待对端加入..."));
            st.push_state();
        }
        SessionUiEvent::Connected { peer, rtt_ms } => {
            "connected".clone_into(&mut st.mode);
            st.push_log(
                "ok",
                &format!(
                    "已连接 {} ({:?}) | 物理 {:.0}x{:.0}mm | RTT {:.2}ms",
                    peer.id,
                    peer.platform,
                    peer.display.physical_width_mm,
                    peer.display.physical_height_mm,
                    rtt_ms
                ),
            );
            st.connected_peer = Some(peer);
            st.connected_rtt_ms = Some(rtt_ms);
            st.push_state();
        }
        SessionUiEvent::FocusChanged { active, reason } => {
            st.active_focus.clone_from(&active);
            st.focus_reason.clone_from(&reason);
            st.push_log("info", &format!("焦点切换 -> {active}（{reason}）"));
            st.push_state();
        }
        SessionUiEvent::ClipboardOffer(offer) => {
            st.push_log(
                "info",
                &format!(
                    "收到惰性剪贴板 Offer #{}（来自 {}，{} B，按需拉取）",
                    offer.id, offer.source, offer.total_bytes
                ),
            );
            st.last_offer = Some(offer);
            st.push_state();
        }
        SessionUiEvent::ClipboardMaterialized { bytes, mime, ms } => {
            st.push_log(
                "ok",
                &format!("惰性剪贴板已落盘写入（{mime}，{bytes} B，耗时 {ms:.1}ms）"),
            );
        }
        SessionUiEvent::ShelfParked { source, bytes } => {
            st.push_log("info", &format!("中转架暂存来自 {source} 的文件（{bytes} B）"));
        }
        SessionUiEvent::ShelfReceived(file) => {
            st.push_log(
                "ok",
                &format!(
                    "中转架文件已原子落盘：{}（{} B，BLAKE3 校验通过）",
                    file.relative_path, file.bytes
                ),
            );
            st.shelf_files.insert(0, file);
            st.shelf_files.truncate(20);
            st.push_state();
        }
        SessionUiEvent::Warning(w) => st.push_log("warn", &w),
        SessionUiEvent::Disconnected(reason) => {
            st.connected_peer = None;
            st.connected_rtt_ms = None;
            st.local_device.id.as_str().clone_into(&mut st.active_focus);
            st.push_log("warn", &format!("对端已断开：{reason}"));
            st.push_state();
        }
        SessionUiEvent::Stopped(err) => {
            if let Some(runner) = st.session_runner.take()
                && let Ok(rx) = runner.join.await
            {
                st.plat_rx = Some(rx);
            }
            *st.daemon_state.active_peer.write().await = None;
            "idle".clone_into(&mut st.mode);
            st.listen_addr = None;
            st.connected_peer = None;
            st.connected_rtt_ms = None;
            if let Some(e) = err {
                st.push_log("error", &e);
            }
            st.push_state();
        }
    }
}

#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
async fn run_listen_session(
    local_device: DeviceInfo,
    identity: NodeIdentity,
    port: u16,
    side: Edge,
    inbox: PathBuf,
    allow_agent: bool,
    services: PlatformServices,
    mut plat_rx: mpsc::UnboundedReceiver<PlatformEvent>,
    daemon_state: Arc<DaemonControlState>,
    mut stop_rx: watch::Receiver<bool>,
    evt_tx: mpsc::UnboundedSender<SessionUiEvent>,
) -> mpsc::UnboundedReceiver<PlatformEvent> {
    let fp = identity.fingerprint();
    let node = match QuicNode::bind(
        SocketAddr::from((Ipv4Addr::UNSPECIFIED, port)),
        local_device.clone(),
        identity,
        TrustStore::allow_pairing_tofu(),
        QuicConfig::default(),
    ) {
        Ok(n) => n,
        Err(e) => {
            let _ = evt_tx.send(SessionUiEvent::Stopped(Some(format!(
                "绑定 QUIC 端口失败: {e}"
            ))));
            return plat_rx;
        }
    };

    let bound_port = node.local_addr().map_or(port, |a| a.port());
    let lan_ip = unbezel_transport::discovery::detect_local_lan_ipv4()
        .unwrap_or(Ipv4Addr::LOCALHOST);
    let listen_addr = format!("{lan_ip}:{bound_port}");

    let mut discovery = DiscoveryService::new().ok();
    if let Some(ref mut d) = discovery
        && let Err(e) = d.advertise(&local_device, fp, bound_port)
    {
        let _ = evt_tx.send(SessionUiEvent::Warning(format!(
            "mDNS 广播失败（仍支持 IP 直连）: {e}"
        )));
    }

    loop {
        let _ = evt_tx.send(SessionUiEvent::Listening(listen_addr.clone()));
        let session = tokio::select! {
            _ = stop_rx.changed() => break,
            accepted = node.accept() => match accepted {
                Ok(Some(s)) => s,
                Ok(None) => break,
                Err(e) => {
                    let _ = evt_tx.send(SessionUiEvent::Warning(format!("接受连接失败: {e}")));
                    continue;
                }
            }
        };

        while plat_rx.try_recv().is_ok() {}
        let peer_info = session.remote_device().clone();
        let rtt_ms = session.rtt().as_secs_f64() * 1000.0;
        let _ = evt_tx.send(SessionUiEvent::Connected {
            peer: peer_info,
            rtt_ms,
        });

        let mut cfg = RuntimeConfig::new(side, inbox.clone());
        cfg.allow_agent = daemon_state.allow_agent.load(Ordering::Relaxed) || allow_agent;
        let mut handle = match LivePeerRuntime::spawn_reusable(
            local_device.clone(),
            session,
            services.clone(),
            plat_rx,
            cfg,
        ) {
            Ok(h) => h,
            Err(e) => {
                let _ = evt_tx.send(SessionUiEvent::Stopped(Some(format!(
                    "启动会话运行时失败: {e}"
                ))));
                // We cannot recover plat_rx on spawn error; exit loop.
                return mpsc::unbounded_channel().1;
            }
        };
        *daemon_state.active_peer.write().await = Some(handle.control());

        let mut stopped = false;
        loop {
            tokio::select! {
                _ = stop_rx.changed() => {
                    stopped = true;
                    break;
                }
                Some(note) = handle.notifications.recv() => {
                    let disconnected = forward_notification(&evt_tx, note);
                    if disconnected {
                        break;
                    }
                }
            }
        }

        *daemon_state.active_peer.write().await = None;
        plat_rx = match handle.shutdown_reusable().await {
            Ok(rx) => rx,
            Err(_) => mpsc::unbounded_channel().1,
        };
        if stopped {
            break;
        }
    }

    node.close("stopped");
    if let Some(d) = discovery {
        d.shutdown();
    }
    plat_rx
}

#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
async fn run_connect_session(
    local_device: DeviceInfo,
    identity: NodeIdentity,
    target: SocketAddr,
    side: Edge,
    inbox: PathBuf,
    allow_agent: bool,
    services: PlatformServices,
    mut plat_rx: mpsc::UnboundedReceiver<PlatformEvent>,
    daemon_state: Arc<DaemonControlState>,
    mut stop_rx: watch::Receiver<bool>,
    evt_tx: mpsc::UnboundedSender<SessionUiEvent>,
) -> mpsc::UnboundedReceiver<PlatformEvent> {
    let node = match QuicNode::bind(
        SocketAddr::from((Ipv4Addr::UNSPECIFIED, 0)),
        local_device.clone(),
        identity,
        TrustStore::allow_pairing_tofu(),
        QuicConfig::default(),
    ) {
        Ok(n) => n,
        Err(e) => {
            let _ = evt_tx.send(SessionUiEvent::Stopped(Some(format!(
                "创建本地 QUIC 端点失败: {e}"
            ))));
            return plat_rx;
        }
    };

    let mut attempt: u32 = 0;
    loop {
        if *stop_rx.borrow() {
            break;
        }
        attempt = attempt.saturating_add(1);
        let connect_fut = timeout(Duration::from_secs(6), node.connect(target));
        let session = tokio::select! {
            _ = stop_rx.changed() => break,
            res = connect_fut => match res {
                Ok(Ok(s)) => s,
                Ok(Err(e)) => {
                    if attempt == 1 {
                        let _ = evt_tx.send(SessionUiEvent::Stopped(Some(format!(
                            "连接 {target} 失败: {e}"
                        ))));
                        node.close("connect error");
                        return plat_rx;
                    }
                    let _ = evt_tx.send(SessionUiEvent::Warning(format!(
                        "自动重连 {target} 失败 ({e})，1 秒后重试..."
                    )));
                    tokio::select! {
                        _ = stop_rx.changed() => break,
                        () = time::sleep(Duration::from_secs(1)) => continue,
                    }
                }
                Err(_) => {
                    if attempt == 1 {
                        let _ = evt_tx.send(SessionUiEvent::Stopped(Some(format!(
                            "连接 {target} 超时（6s），请检查对端防火墙与地址"
                        ))));
                        node.close("connect timeout");
                        return plat_rx;
                    }
                    let _ = evt_tx.send(SessionUiEvent::Warning(format!(
                        "自动重连 {target} 超时，1 秒后重试..."
                    )));
                    tokio::select! {
                        _ = stop_rx.changed() => break,
                        () = time::sleep(Duration::from_secs(1)) => continue,
                    }
                }
            }
        };

        while plat_rx.try_recv().is_ok() {}
        let peer_info = session.remote_device().clone();
        let rtt_ms = session.rtt().as_secs_f64() * 1000.0;
        let _ = evt_tx.send(SessionUiEvent::Connected {
            peer: peer_info,
            rtt_ms,
        });

        let mut cfg = RuntimeConfig::new(side, inbox.clone());
        cfg.allow_agent = daemon_state.allow_agent.load(Ordering::Relaxed) || allow_agent;
        let mut handle = match LivePeerRuntime::spawn_reusable(
            local_device.clone(),
            session,
            services.clone(),
            plat_rx,
            cfg,
        ) {
            Ok(h) => h,
            Err(e) => {
                node.close("runtime error");
                let _ = evt_tx.send(SessionUiEvent::Stopped(Some(format!(
                    "启动运行时失败: {e}"
                ))));
                return mpsc::unbounded_channel().1;
            }
        };
        *daemon_state.active_peer.write().await = Some(handle.control());

        let mut user_stopped = false;
        loop {
            tokio::select! {
                _ = stop_rx.changed() => {
                    user_stopped = true;
                    break;
                }
                Some(note) = handle.notifications.recv() => {
                    if forward_notification(&evt_tx, note) {
                        break;
                    }
                }
            }
        }

        *daemon_state.active_peer.write().await = None;
        plat_rx = handle
            .shutdown_reusable()
            .await
            .unwrap_or_else(|_| mpsc::unbounded_channel().1);
        if user_stopped {
            break;
        }
        let _ = evt_tx.send(SessionUiEvent::Warning(format!(
            "连接意外中断，1 秒后自动重连 {target}..."
        )));
        tokio::select! {
            _ = stop_rx.changed() => break,
            () = time::sleep(Duration::from_secs(1)) => {}
        }
    }

    node.close("done");
    let _ = evt_tx.send(SessionUiEvent::Stopped(None));
    plat_rx
}

fn forward_notification(
    evt_tx: &mpsc::UnboundedSender<SessionUiEvent>,
    note: RuntimeNotification,
) -> bool {
    match note {
        RuntimeNotification::FocusChanged(s) => {
            let _ = evt_tx.send(SessionUiEvent::FocusChanged {
                active: s.active_device.as_str().to_owned(),
                reason: format!("{:?}", s.reason),
            });
            false
        }
        RuntimeNotification::ClipboardOfferReceived(offer) => {
            let mime_types = match offer.kind {
                unbezel_proto::PayloadKind::Clipboard { mime_types } => mime_types,
                unbezel_proto::PayloadKind::TextSnippet { .. } => vec!["text/plain".to_owned()],
                unbezel_proto::PayloadKind::Files { .. } => Vec::new(),
            };
            let _ = evt_tx.send(SessionUiEvent::ClipboardOffer(ClipboardOfferDto {
                id: offer.id.0,
                source: offer.source.as_str().to_owned(),
                total_bytes: offer.total_bytes,
                mime_types,
            }));
            false
        }
        RuntimeNotification::ClipboardMaterialized {
            mime_type,
            bytes_len,
            elapsed,
            ..
        } => {
            let _ = evt_tx.send(SessionUiEvent::ClipboardMaterialized {
                bytes: bytes_len,
                mime: mime_type,
                ms: elapsed.as_secs_f64() * 1000.0,
            });
            false
        }
        RuntimeNotification::ShelfParked(item) => {
            let _ = evt_tx.send(SessionUiEvent::ShelfParked {
                source: item.offer.source.as_str().to_owned(),
                bytes: item.offer.total_bytes,
            });
            false
        }
        RuntimeNotification::ShelfFileReceived {
            relative_path,
            saved_path,
            bytes_transferred,
            blake3_hex,
            ..
        } => {
            let _ = evt_tx.send(SessionUiEvent::ShelfReceived(ShelfLandingDto {
                relative_path,
                saved_path: saved_path.display().to_string(),
                bytes: bytes_transferred,
                blake3: blake3_hex[..12.min(blake3_hex.len())].to_owned(),
                time: now_hms(),
            }));
            false
        }
        RuntimeNotification::Warning(w) => {
            let _ = evt_tx.send(SessionUiEvent::Warning(w));
            false
        }
        RuntimeNotification::Disconnected(r) => {
            let _ = evt_tx.send(SessionUiEvent::Disconnected(r));
            true
        }
    }
}

fn start_mdns_browser(
    local_id: &str,
    tx: mpsc::UnboundedSender<DiscoveryEvent>,
) -> Option<DiscoveryService> {
    let service = DiscoveryService::new().ok()?;
    let mut rx = service.browse(DeviceId::new(local_id)).ok()?;
    tokio::spawn(async move {
        while let Some(ev) = rx.recv().await {
            if tx.send(ev).is_err() {
                break;
            }
        }
    });
    Some(service)
}

fn parse_permission_kind(raw: &str) -> PermissionKind {
    match raw.to_ascii_lowercase().as_str() {
        "screen_recording" | "screen" => PermissionKind::ScreenRecording,
        "local_network" | "network" => PermissionKind::LocalNetwork,
        _ => PermissionKind::Accessibility,
    }
}

fn parse_edge(raw: &str) -> Edge {
    match raw.to_ascii_lowercase().as_str() {
        "left" => Edge::Left,
        "top" => Edge::Top,
        "bottom" => Edge::Bottom,
        _ => Edge::Right,
    }
}

fn default_device_id() -> String {
    if cfg!(target_os = "macos") {
        "mac".to_owned()
    } else if cfg!(target_os = "windows") {
        "win".to_owned()
    } else {
        "linux".to_owned()
    }
}

const fn current_platform() -> Platform {
    if cfg!(target_os = "macos") {
        Platform::MacOs
    } else if cfg!(target_os = "windows") {
        Platform::Windows
    } else {
        Platform::Linux
    }
}

fn open_folder(path: &std::path::Path) -> std::io::Result<()> {
    #[cfg(target_os = "macos")]
    {
        std::process::Command::new("open").arg(path).spawn()?;
    }
    #[cfg(target_os = "windows")]
    {
        std::process::Command::new("explorer").arg(path).spawn()?;
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        let _ = path;
    }
    Ok(())
}

fn now_hms() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let h = (secs / 3600) % 24;
    let m = (secs / 60) % 60;
    let s = secs % 60;
    format!("{h:02}:{m:02}:{s:02}")
}
