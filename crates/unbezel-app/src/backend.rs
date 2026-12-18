//! Async Tokio backend orchestrating permissions, mDNS+UDP LAN discovery, persistent multi-peer
//! `DeskHubRuntime`, local Control IPC, and remote AI test-bench operations for `unbezel-app`.

use std::{
    collections::{HashMap, VecDeque},
    net::{Ipv4Addr, SocketAddr},
    path::PathBuf,
    sync::{Arc, atomic::Ordering},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tao::event_loop::EventLoopProxy;
use tokio::{
    sync::{mpsc, oneshot, watch},
    task::JoinHandle,
    time::{self, MissedTickBehavior, timeout},
};
use unbezel_platform::{
    PermissionKind, check_os_permissions, open_permission_settings, query_primary_display,
    request_os_permission, start_native_platform,
};
use unbezel_proto::{
    AgentAction, AgentKeyboardAction, AgentPointerAction, DeviceCapabilities, DeviceId, DeviceInfo,
    DeviceRole, Edge, ImageFormat, MouseButton, Platform, ScreenCaptureRequest,
};
use unbezel_runtime::{
    AppIpcRequest, DaemonControlState, DeskHubClient, DeskHubRuntime, HubCommand, HubConfig,
    HubNotification, HubPeerSnapshot, IpcCommand, IpcServerGuard, default_alignment_for_edge,
    default_control_path, execute_agent_action, split_platform_bundle, start_ipc_server,
};
use unbezel_transport::{
    DiscoveredPeer, DiscoveryEvent, DiscoveryService, NodeIdentity, PeerSession, QuicConfig,
    QuicNode, TrustStore, run_network_doctor,
};

/// Startup options parsed from CLI arguments (e.g. `--auto-listen --port 54466`).
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct LaunchOptions {
    pub(crate) auto_listen: bool,
    pub(crate) port: u16,
}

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
        edge_dwell_ms: Option<u64>,
        target_device_id: Option<String>,
    },
    UpdateDevicePosition {
        device_id: String,
        origin_x_mm: f32,
        origin_y_mm: f32,
    },
    PlacePeerRelative {
        device_id: String,
        edge: String,
    },
    StartListen {
        port: Option<u16>,
    },
    StopListen,
    ConnectPeer {
        target: String,
    },
    DisconnectPeer {
        device_id: String,
    },
    StopSession,
    FocusLocal,
    FocusPeer,
    FocusDevice {
        device_id: String,
    },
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
    ts_ms: u64,
}

#[derive(Debug, Clone, Serialize)]
struct ClipboardOfferDto {
    id: u64,
    source: String,
    total_bytes: u64,
    mime_types: Vec<String>,
}

struct ListenerHandle {
    stop_tx: watch::Sender<bool>,
    join: JoinHandle<()>,
}

enum InternalEvent {
    ListenerReady {
        listen_addr: String,
        bound_port: u16,
    },
    ListenerStopped(Option<String>),
    SessionAccepted(PeerSession),
    OutboundConnected {
        session: PeerSession,
        reply: Option<oneshot::Sender<Result<Value, String>>>,
    },
    OutboundFailed {
        target: SocketAddr,
        error: String,
        reply: Option<oneshot::Sender<Result<Value, String>>>,
    },
    Hub(HubNotification),
}

struct BackendState {
    proxy: EventLoopProxy<UiPushEvent>,
    local_device: DeviceInfo,
    identity: NodeIdentity,
    fingerprint: String,
    peer_side: Edge,
    allow_agent: bool,
    edge_dwell_ms: u64,
    inbox_dir: PathBuf,
    ctl_port: u16,
    daemon_state: Arc<DaemonControlState>,
    _ipc_guard: Option<IpcServerGuard>,
    discovery: Option<DiscoveryService>,
    platform_ready: bool,
    platform_error: Option<String>,
    hub_client: Option<DeskHubClient>,
    hub_task: Option<JoinHandle<()>>,
    listener: Option<ListenerHandle>,
    listening: bool,
    listen_addr: Option<String>,
    pending_listen_replies: Vec<oneshot::Sender<Result<Value, String>>>,
    connecting_count: usize,
    connected_peers: Vec<HubPeerSnapshot>,
    active_focus: String,
    focus_reason: String,
    discovered: HashMap<String, PeerCardDto>,
    last_offer: Option<ClipboardOfferDto>,
    shelf_files: Vec<ShelfLandingDto>,
    recent_logs: VecDeque<String>,
    internal_tx: mpsc::UnboundedSender<InternalEvent>,
}

/// Spawns the dedicated Tokio backend thread and returns the command sender for the `WebView` IPC handler.
pub(crate) fn spawn_backend(
    proxy: EventLoopProxy<UiPushEvent>,
    launch_opts: LaunchOptions,
) -> mpsc::UnboundedSender<UiCommand> {
    let (tx, rx) = mpsc::unbounded_channel();
    std::thread::Builder::new()
        .name("unbezel-app-backend".to_owned())
        .spawn(move || {
            let rt = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .expect("build tokio runtime");
            rt.block_on(run_backend(proxy, rx, launch_opts));
        })
        .expect("spawn backend thread");
    tx
}

#[allow(clippy::too_many_lines)]
async fn run_backend(
    proxy: EventLoopProxy<UiPushEvent>,
    mut ui_rx: mpsc::UnboundedReceiver<UiCommand>,
    launch_opts: LaunchOptions,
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
        true,
        None,
    ));

    let (app_ipc_tx, mut app_ipc_rx) = mpsc::unbounded_channel::<AppIpcRequest>();
    *daemon_state.app_ipc.write().await = Some(app_ipc_tx);

    let ipc_guard = start_ipc_server(Arc::clone(&daemon_state), 0, default_control_path())
        .await
        .ok();
    let ctl_port = ipc_guard.as_ref().map_or(0, |g| g.info.port);

    let (disc_tx, mut disc_rx) = mpsc::unbounded_channel();
    let discovery = start_lan_discovery(&default_id, disc_tx);

    let (internal_tx, mut internal_rx) = mpsc::unbounded_channel::<InternalEvent>();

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
        edge_dwell_ms: 0,
        inbox_dir,
        ctl_port,
        daemon_state,
        _ipc_guard: ipc_guard,
        discovery,
        platform_ready: false,
        platform_error: None,
        hub_client: None,
        hub_task: None,
        listener: None,
        listening: false,
        listen_addr: None,
        pending_listen_replies: Vec::new(),
        connecting_count: 0,
        connected_peers: Vec::new(),
        active_focus: default_id.clone(),
        focus_reason: "Initial".to_owned(),
        discovered: HashMap::new(),
        last_offer: None,
        shelf_files: Vec::new(),
        recent_logs: VecDeque::with_capacity(64),
        internal_tx,
    };

    st.try_init_platform().await;
    if launch_opts.auto_listen && st.platform_ready {
        handle_ui_command(
            &mut st,
            UiCommand::StartListen {
                port: Some(launch_opts.port),
            },
        )
        .await;
    }

    let mut perm_tick = time::interval(Duration::from_secs(2));
    perm_tick.set_missed_tick_behavior(MissedTickBehavior::Skip);

    st.push_state();
    st.push_log(
        "info",
        &format!(
            "Unbezel 多机桌面空间就绪 | 本机={} ({:?}) {}x{}px | 控制 IPC 127.0.0.1:{}",
            st.local_device.id,
            st.local_device.platform,
            st.local_device.display.pixel_width,
            st.local_device.display.pixel_height,
            st.ctl_port
        ),
    );

    loop {
        tokio::select! {
            Some(cmd) = ui_rx.recv() => {
                handle_ui_command(&mut st, cmd).await;
            }
            Some(req) = app_ipc_rx.recv() => {
                handle_app_ipc_request(&mut st, req).await;
            }
            Some(dev) = disc_rx.recv() => {
                handle_discovery_event(&mut st, dev);
            }
            Some(ev) = internal_rx.recv() => {
                handle_internal_event(&mut st, ev);
            }
            _ = perm_tick.tick() => {
                let perms = check_os_permissions();
                if perms.accessibility && !st.platform_ready {
                    st.try_init_platform().await;
                    if launch_opts.auto_listen && st.platform_ready && !st.listening {
                        handle_ui_command(
                            &mut st,
                            UiCommand::StartListen {
                                port: Some(launch_opts.port),
                            },
                        )
                        .await;
                    }
                }
                st.push_permissions();
            }
        }
    }
}

impl BackendState {
    async fn try_init_platform(&mut self) {
        if self.platform_ready {
            return;
        }
        match start_native_platform() {
            Ok(bundle) => match split_platform_bundle(bundle) {
                Ok((services, rx)) => {
                    *self.daemon_state.services.write().await = Some(services.clone());
                    let mut cfg = HubConfig::new(self.peer_side, self.inbox_dir.clone());
                    cfg.allow_agent = self.allow_agent;
                    cfg.engine_config.resistance.dwell_ms = self.edge_dwell_ms;
                    match DeskHubRuntime::spawn(self.local_device.clone(), services, rx, cfg) {
                        Ok(mut handle) => {
                            let client = handle.client();
                            *self.daemon_state.active_hub.write().await = Some(client.clone());
                            let tx = self.internal_tx.clone();
                            let forward = tokio::spawn(async move {
                                while let Some(note) = handle.notifications.recv().await {
                                    if tx.send(InternalEvent::Hub(note)).is_err() {
                                        break;
                                    }
                                }
                            });
                            self.hub_client = Some(client);
                            self.hub_task = Some(forward);
                            self.platform_ready = true;
                            self.platform_error = None;
                            self.push_log("ok", "原生输入捕获与多机跨屏引擎初始化成功");
                            self.push_state();
                        }
                        Err(e) => {
                            self.platform_error = Some(e);
                        }
                    }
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

    fn derived_mode(&self) -> &'static str {
        if !self.connected_peers.is_empty() {
            "connected"
        } else if self.connecting_count > 0 {
            "connecting"
        } else if self.listening {
            "listening"
        } else {
            "idle"
        }
    }

    fn push_event(&self, kind: &str, payload: &Value) {
        let msg = json!({
            "type": kind,
            "data": payload,
        });
        let _ = self.proxy.send_event(UiPushEvent::Json(msg.to_string()));
    }

    fn push_log(&mut self, level: &str, message: &str) {
        let ts = now_epoch_ms();
        if self.recent_logs.len() >= 60 {
            self.recent_logs.pop_front();
        }
        self.recent_logs.push_back(format!("[{level}] {message}"));
        self.push_event(
            "log",
            &json!({
                "ts_ms": ts,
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

    fn state_snapshot_json(&self) -> Value {
        let p = check_os_permissions();
        let mut peers: Vec<&PeerCardDto> = self.discovered.values().collect();
        peers.sort_by(|a, b| a.id.cmp(&b.id));
        let lan_ip = unbezel_transport::discovery::detect_local_lan_ipv4()
            .map_or_else(|| "127.0.0.1".to_owned(), |ip| ip.to_string());

        let first_peer = self.connected_peers.first();
        json!({
            "os": std::env::consts::OS,
            "local_device": self.local_device,
            "fingerprint": self.fingerprint,
            "lan_ip": lan_ip,
            "peer_side": format!("{:?}", self.peer_side).to_ascii_lowercase(),
            "allow_agent": self.allow_agent,
            "edge_dwell_ms": self.edge_dwell_ms,
            "ctl_port": self.ctl_port,
            "control_file": default_control_path().display().to_string(),
            "inbox_dir": self.inbox_dir.display().to_string(),
            "mode": self.derived_mode(),
            "listening": self.listening,
            "listen_addr": self.listen_addr,
            "connected_peers": self.connected_peers,
            "connected_peer": first_peer.map(|p| &p.device),
            "connected_rtt_ms": first_peer.map(|p| p.rtt_ms),
            "active_focus": self.active_focus,
            "focus_reason": self.focus_reason,
            "discovered_peers": peers,
            "last_offer": self.last_offer,
            "shelf_files": self.shelf_files,
            "recent_logs": self.recent_logs,
            "permissions": {
                "accessibility": p.accessibility,
                "screen_recording": p.screen_recording,
                "needs_accessibility_prompt": p.needs_accessibility_prompt,
                "needs_screen_recording_prompt": p.needs_screen_recording_prompt,
                "platform_ready": self.platform_ready,
                "platform_error": self.platform_error,
            }
        })
    }

    fn push_state(&self) {
        self.push_event("state", &self.state_snapshot_json());
    }

    async fn stop_listener(&mut self) {
        if let Some(ref mut disc) = self.discovery {
            disc.unadvertise();
        }
        if let Some(handle) = self.listener.take() {
            let _ = handle.stop_tx.send(true);
            let _ = handle.join.await;
        }
        self.listening = false;
        self.listen_addr = None;
    }

    fn disconnect_all_peers(&mut self) {
        if let Some(ref hub) = self.hub_client {
            let ids: Vec<DeviceId> = self
                .connected_peers
                .iter()
                .map(|p| p.device.id.clone())
                .collect();
            for device_id in ids {
                let _ = hub.send(HubCommand::RemovePeer { device_id });
            }
        }
        self.connected_peers.clear();
        self.local_device.id.as_str().clone_into(&mut self.active_focus);
        "Initial".clone_into(&mut self.focus_reason);
    }
}

#[allow(clippy::too_many_lines)]
async fn handle_ui_command(st: &mut BackendState, cmd: UiCommand) {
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
            edge_dwell_ms,
            target_device_id,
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
                st.push_log("info", &format!("本机设备 ID 已更新为 `{trimmed}`"));
            }
            if let Some(side) = peer_side {
                let edge = parse_edge(&side);
                st.peer_side = edge;
                if let Some(ref hub) = st.hub_client {
                    let _ = hub.send(HubCommand::SetDefaultEdge { edge });
                    // Hot-relayout the selected (or first) connected peer immediately!
                    let target_id = target_device_id
                        .filter(|s| !s.is_empty())
                        .map(|s| DeviceId::new(s.as_str()))
                        .or_else(|| st.connected_peers.first().map(|p| p.device.id.clone()));
                    if let Some(dev_id) = target_id {
                        let _ = hub.send(HubCommand::PlacePeerRelative {
                            device_id: dev_id.clone(),
                            edge,
                            alignment: default_alignment_for_edge(edge),
                        });
                        st.push_log("ok", &format!("已实时将 `{dev_id}` 调整至本机 {edge:?} 侧"));
                    }
                }
            }
            if let Some(allow) = allow_agent {
                st.allow_agent = allow;
                st.daemon_state.allow_agent.store(allow, Ordering::Relaxed);
                if let Some(ref hub) = st.hub_client {
                    let _ = hub.send(HubCommand::SetAllowAgent { allow });
                }
            }
            if let Some(dwell_ms) = edge_dwell_ms {
                st.edge_dwell_ms = dwell_ms;
                if let Some(ref hub) = st.hub_client {
                    let _ = hub.send(HubCommand::SetEdgeDwellMs { dwell_ms });
                }
                let label = if dwell_ms == 0 {
                    "丝滑直跨（0ms 阻力）".to_owned()
                } else {
                    format!("轻度防误触阻尼（{dwell_ms}ms）")
                };
                st.push_log("info", &format!("边界跨屏手感已切换为：{label}"));
            }
            st.push_state();
        }
        UiCommand::UpdateDevicePosition {
            device_id,
            origin_x_mm,
            origin_y_mm,
        } => {
            if let Some(ref hub) = st.hub_client {
                let _ = hub.send(HubCommand::UpdateDevicePosition {
                    device_id: DeviceId::new(device_id.as_str()),
                    origin_x_mm,
                    origin_y_mm,
                });
            }
        }
        UiCommand::PlacePeerRelative { device_id, edge } => {
            let parsed = parse_edge(&edge);
            if let Some(ref hub) = st.hub_client {
                let _ = hub.send(HubCommand::PlacePeerRelative {
                    device_id: DeviceId::new(device_id.as_str()),
                    edge: parsed,
                    alignment: default_alignment_for_edge(parsed),
                });
                st.push_log("ok", &format!("已将 `{device_id}` 吸附至本机 {parsed:?} 侧"));
            }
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
            if st.listening {
                st.push_log("info", "常驻监听已在运行中，可直接接入多台设备");
                return;
            }

            let (stop_tx, stop_rx) = watch::channel(false);
            let local_dev = st.local_device.clone();
            let identity = st.identity.clone();
            let tx = st.internal_tx.clone();
            let bind_port = port.unwrap_or(0);

            st.listening = true;
            st.push_state();

            let join = tokio::spawn(run_multi_peer_listener(
                local_dev, identity, bind_port, stop_rx, tx,
            ));
            st.listener = Some(ListenerHandle { stop_tx, join });
        }
        UiCommand::StopListen => {
            st.stop_listener().await;
            st.push_log("info", "已停止监听（已连接设备保持在线）");
            st.push_state();
        }
        UiCommand::ConnectPeer { target } => {
            spawn_outbound_connect(st, &target, None).await;
        }
        UiCommand::DisconnectPeer { device_id } => {
            if let Some(ref hub) = st.hub_client {
                let _ = hub.send(HubCommand::RemovePeer {
                    device_id: DeviceId::new(device_id.as_str()),
                });
                st.push_log("info", &format!("正在断开 `{device_id}`..."));
            }
        }
        UiCommand::StopSession => {
            st.stop_listener().await;
            st.disconnect_all_peers();
            st.push_log("info", "已停止监听并断开所有跨屏会话");
            st.push_state();
        }
        UiCommand::FocusLocal => {
            if let Some(ref hub) = st.hub_client {
                let _ = hub.send(HubCommand::FocusLocal);
            }
        }
        UiCommand::FocusPeer => {
            if let Some(ref hub) = st.hub_client
                && let Some(first) = st.connected_peers.first()
            {
                let _ = hub.send(HubCommand::FocusDevice {
                    target: first.device.id.clone(),
                });
            }
        }
        UiCommand::FocusDevice { device_id } => {
            if let Some(ref hub) = st.hub_client {
                if device_id == st.local_device.id.as_str() {
                    let _ = hub.send(HubCommand::FocusLocal);
                } else {
                    let _ = hub.send(HubCommand::FocusDevice {
                        target: DeviceId::new(device_id.as_str()),
                    });
                }
            }
        }
        UiCommand::EmergencyEscape => {
            if let Some(ref hub) = st.hub_client {
                let _ = hub.send(HubCommand::EmergencyEscape);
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
            match run_action_for_target(st, &target, action).await {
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
                    st.push_log(
                        "ok",
                        &format!("读取 {target} 剪贴板成功（{} 字符）", text.chars().count()),
                    );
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
            if let Some(ref hub) = st.hub_client {
                let _ = hub.send(HubCommand::RequestRemoteClipboardPaste {
                    mime_type: "text/plain".to_owned(),
                });
                st.push_log("info", "已请求拉取远端惰性剪贴板正文...");
            } else {
                st.push_log("warn", "桌面引擎尚未就绪");
            }
        }
        UiCommand::OpenInbox => {
            let _ = open_folder(&st.inbox_dir);
        }
    }
}

async fn spawn_outbound_connect(
    st: &mut BackendState,
    target: &str,
    reply: Option<oneshot::Sender<Result<Value, String>>>,
) {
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
        if let Some(tx) = reply {
            let _ = tx.send(Err(err));
        }
        return;
    }
    let addr: SocketAddr = match target.trim().parse() {
        Ok(a) => a,
        Err(e) => {
            let msg = format!("目标地址 `{target}` 格式无效: {e}");
            st.push_log("error", &msg);
            if let Some(tx) = reply {
                let _ = tx.send(Err(msg));
            }
            return;
        }
    };

    let local_dev = st.local_device.clone();
    let identity = st.identity.clone();
    let tx = st.internal_tx.clone();

    st.connecting_count = st.connecting_count.saturating_add(1);
    st.push_log("info", &format!("正在连接新设备 {addr}..."));
    st.push_state();

    tokio::spawn(async move {
        let node = match QuicNode::bind(
            SocketAddr::from((Ipv4Addr::UNSPECIFIED, 0)),
            local_dev,
            identity,
            TrustStore::allow_pairing_tofu(),
            QuicConfig::default(),
        ) {
            Ok(n) => n,
            Err(e) => {
                let _ = tx.send(InternalEvent::OutboundFailed {
                    target: addr,
                    error: format!("创建本地 QUIC 端点失败: {e}"),
                    reply,
                });
                return;
            }
        };
        match timeout(Duration::from_secs(6), node.connect(addr)).await {
            Ok(Ok(session)) => {
                let _ = tx.send(InternalEvent::OutboundConnected { session, reply });
            }
            Ok(Err(e)) => {
                node.close("connect error");
                let _ = tx.send(InternalEvent::OutboundFailed {
                    target: addr,
                    error: format!("连接失败: {e}"),
                    reply,
                });
            }
            Err(_) => {
                node.close("connect timeout");
                let _ = tx.send(InternalEvent::OutboundFailed {
                    target: addr,
                    error: "连接超时（6s），请检查对端防火墙与地址".to_owned(),
                    reply,
                });
            }
        }
    });
}

async fn handle_app_ipc_request(st: &mut BackendState, req: AppIpcRequest) {
    match req.command {
        IpcCommand::Status => {
            let _ = req.reply.send(Ok(st.state_snapshot_json()));
        }
        IpcCommand::Discovered => {
            let mut peers: Vec<&PeerCardDto> = st.discovered.values().collect();
            peers.sort_by(|a, b| a.id.cmp(&b.id));
            let _ = req.reply.send(Ok(json!({ "discovered_peers": peers })));
        }
        IpcCommand::StartListen { port } => {
            if st.listening
                && let Some(ref addr) = st.listen_addr
            {
                let _ = req.reply.send(Ok(json!({
                    "listening": true,
                    "listen_addr": addr,
                })));
                return;
            }
            if !st.platform_ready {
                st.try_init_platform().await;
            }
            if !st.platform_ready {
                let err = st
                    .platform_error
                    .clone()
                    .unwrap_or_else(|| "platform not ready (accessibility required)".to_owned());
                let _ = req.reply.send(Err(err));
                return;
            }
            st.pending_listen_replies.push(req.reply);
            if !st.listening {
                handle_ui_command(st, UiCommand::StartListen { port }).await;
            }
        }
        IpcCommand::Connect { target } => {
            spawn_outbound_connect(st, &target, Some(req.reply)).await;
        }
        IpcCommand::Disconnect { device_id } => {
            handle_ui_command(st, UiCommand::DisconnectPeer { device_id: device_id.clone() }).await;
            let _ = req
                .reply
                .send(Ok(json!({ "ok": true, "disconnected": device_id })));
        }
        IpcCommand::SetLayout {
            device_id,
            edge,
            origin_x_mm,
            origin_y_mm,
        } => {
            if let Some(edge_str) = edge {
                handle_ui_command(
                    st,
                    UiCommand::PlacePeerRelative {
                        device_id: device_id.clone(),
                        edge: edge_str.clone(),
                    },
                )
                .await;
                let _ = req.reply.send(Ok(json!({
                    "ok": true,
                    "device_id": device_id,
                    "edge": edge_str,
                })));
            } else if let (Some(x), Some(y)) = (origin_x_mm, origin_y_mm) {
                handle_ui_command(
                    st,
                    UiCommand::UpdateDevicePosition {
                        device_id: device_id.clone(),
                        origin_x_mm: x,
                        origin_y_mm: y,
                    },
                )
                .await;
                let _ = req.reply.send(Ok(json!({
                    "ok": true,
                    "device_id": device_id,
                    "origin_x_mm": x,
                    "origin_y_mm": y,
                })));
            } else {
                let _ = req.reply.send(Err(
                    "specify either --edge <left|right|top|bottom> or --x-mm <f> --y-mm <f>"
                        .to_owned(),
                ));
            }
        }
        _ => {
            let _ = req
                .reply
                .send(Err("unsupported app IPC command".to_owned()));
        }
    }
}

#[allow(clippy::too_many_lines)]
fn handle_internal_event(st: &mut BackendState, ev: InternalEvent) {
    match ev {
        InternalEvent::ListenerReady {
            listen_addr,
            bound_port,
        } => {
            st.listening = true;
            st.listen_addr = Some(listen_addr.clone());
            if let Some(ref mut disc) = st.discovery
                && let Err(e) =
                    disc.advertise(&st.local_device, st.identity.fingerprint(), bound_port)
            {
                st.push_log("warn", &format!("mDNS/UDP 广播注册失败（仍支持 IP 直连）: {e}"));
            }
            for tx in st.pending_listen_replies.drain(..) {
                let _ = tx.send(Ok(json!({
                    "listening": true,
                    "listen_addr": listen_addr,
                    "port": bound_port,
                })));
            }
            st.push_log(
                "info",
                &format!("正在监听 {listen_addr}（mDNS + UDP 广播中），可同时接入多台设备..."),
            );
            st.push_state();
        }
        InternalEvent::ListenerStopped(err) => {
            if let Some(ref mut disc) = st.discovery {
                disc.unadvertise();
            }
            st.listener = None;
            st.listening = false;
            st.listen_addr = None;
            let err_msg = err
                .clone()
                .unwrap_or_else(|| "listener stopped before ready".to_owned());
            for tx in st.pending_listen_replies.drain(..) {
                let _ = tx.send(Err(err_msg.clone()));
            }
            if let Some(e) = err {
                st.push_log("error", &e);
            }
            st.push_state();
        }
        InternalEvent::SessionAccepted(session) => {
            if let Some(ref hub) = st.hub_client {
                let _ = hub.send(HubCommand::AddPeer {
                    session,
                    preferred_edge: Some(st.peer_side),
                    origin_mm: None,
                });
            }
        }
        InternalEvent::OutboundConnected { session, reply } => {
            st.connecting_count = st.connecting_count.saturating_sub(1);
            let peer_info = session.remote_device().clone();
            let rtt_ms = session.rtt().as_secs_f64() * 1000.0;
            if let Some(ref hub) = st.hub_client {
                let _ = hub.send(HubCommand::AddPeer {
                    session,
                    preferred_edge: Some(st.peer_side),
                    origin_mm: None,
                });
            }
            if let Some(tx) = reply {
                let _ = tx.send(Ok(json!({
                    "ok": true,
                    "peer": peer_info,
                    "rtt_ms": rtt_ms,
                })));
            }
            st.push_state();
        }
        InternalEvent::OutboundFailed {
            target,
            error,
            reply,
        } => {
            st.connecting_count = st.connecting_count.saturating_sub(1);
            st.push_log("error", &format!("连接 {target} 失败：{error}"));
            if let Some(tx) = reply {
                let _ = tx.send(Err(format!("connect {target} failed: {error}")));
            }
            st.push_state();
        }
        InternalEvent::Hub(note) => match note {
            HubNotification::PeerConnected(snap) => {
                st.push_log(
                    "ok",
                    &format!(
                        "设备已加入：{} ({:?}) | 物理 {:.0}x{:.0}mm | RTT {:.2}ms",
                        snap.device.id,
                        snap.device.platform,
                        snap.device.display.physical_width_mm,
                        snap.device.display.physical_height_mm,
                        snap.rtt_ms
                    ),
                );
            }
            HubNotification::PeerDisconnected { device_id, reason } => {
                st.push_log("warn", &format!("设备 `{device_id}` 已断开：{reason}"));
            }
            HubNotification::LayoutChanged(peers) => {
                st.connected_peers = peers;
                if !st
                    .connected_peers
                    .iter()
                    .any(|p| p.device.id.as_str() == st.active_focus)
                {
                    st.local_device.id.as_str().clone_into(&mut st.active_focus);
                }
                st.push_state();
            }
            HubNotification::FocusChanged(f) => {
                f.active_device.as_str().clone_into(&mut st.active_focus);
                st.focus_reason = format!("{:?}", f.reason);
                st.push_log(
                    "info",
                    &format!("焦点切换 -> {}（{}）", st.active_focus, st.focus_reason),
                );
                st.push_state();
            }
            HubNotification::ClipboardOfferReceived(offer) => {
                let mime_types = match offer.kind {
                    unbezel_proto::PayloadKind::Clipboard { mime_types } => mime_types,
                    unbezel_proto::PayloadKind::TextSnippet { .. } => {
                        vec!["text/plain".to_owned()]
                    }
                    unbezel_proto::PayloadKind::Files { .. } => Vec::new(),
                };
                let dto = ClipboardOfferDto {
                    id: offer.id.0,
                    source: offer.source.as_str().to_owned(),
                    total_bytes: offer.total_bytes,
                    mime_types,
                };
                st.push_log(
                    "info",
                    &format!(
                        "收到惰性剪贴板 Offer #{}（来自 {}，{} B，按需拉取）",
                        dto.id, dto.source, dto.total_bytes
                    ),
                );
                st.last_offer = Some(dto);
                st.push_state();
            }
            HubNotification::ClipboardMaterialized {
                mime_type,
                bytes_len,
                elapsed,
                ..
            } => {
                st.push_log(
                    "ok",
                    &format!(
                        "惰性剪贴板已落盘写入（{mime_type}，{bytes_len} B，耗时 {:.1}ms）",
                        elapsed.as_secs_f64() * 1000.0
                    ),
                );
            }
            HubNotification::ShelfParked(item) => {
                st.push_log(
                    "info",
                    &format!(
                        "中转架暂存来自 {} 的文件（{} B）",
                        item.offer.source, item.offer.total_bytes
                    ),
                );
            }
            HubNotification::ShelfFileReceived {
                relative_path,
                saved_path,
                bytes_transferred,
                blake3_hex,
                ..
            } => {
                let dto = ShelfLandingDto {
                    relative_path: relative_path.clone(),
                    saved_path: saved_path.display().to_string(),
                    bytes: bytes_transferred,
                    blake3: blake3_hex[..12.min(blake3_hex.len())].to_owned(),
                    ts_ms: now_epoch_ms(),
                };
                st.push_log(
                    "ok",
                    &format!(
                        "中转架文件已原子落盘：{relative_path}（{bytes_transferred} B，BLAKE3 校验通过）"
                    ),
                );
                st.shelf_files.insert(0, dto);
                st.shelf_files.truncate(20);
                st.push_state();
            }
            HubNotification::Warning(w) => st.push_log("warn", &w),
        },
    }
}

async fn run_multi_peer_listener(
    local_device: DeviceInfo,
    identity: NodeIdentity,
    port: u16,
    mut stop_rx: watch::Receiver<bool>,
    tx: mpsc::UnboundedSender<InternalEvent>,
) {
    let node = match QuicNode::bind(
        SocketAddr::from((Ipv4Addr::UNSPECIFIED, port)),
        local_device,
        identity,
        TrustStore::allow_pairing_tofu(),
        QuicConfig::default(),
    ) {
        Ok(n) => n,
        Err(e) => {
            let _ = tx.send(InternalEvent::ListenerStopped(Some(format!(
                "绑定 QUIC 端口失败: {e}"
            ))));
            return;
        }
    };

    let bound_port = node.local_addr().map_or(port, |a| a.port());
    let lan_ip = unbezel_transport::discovery::detect_local_lan_ipv4()
        .unwrap_or(Ipv4Addr::LOCALHOST);
    let listen_addr = format!("{lan_ip}:{bound_port}");
    let _ = tx.send(InternalEvent::ListenerReady {
        listen_addr,
        bound_port,
    });

    loop {
        tokio::select! {
            _ = stop_rx.changed() => break,
            accepted = node.accept() => match accepted {
                Ok(Some(session)) => {
                    let _ = tx.send(InternalEvent::SessionAccepted(session));
                }
                Ok(None) => break,
                Err(e) => {
                    let _ = tx.send(InternalEvent::Hub(HubNotification::Warning(format!(
                        "接受连接失败: {e}"
                    ))));
                }
            }
        }
    }

    node.close("listener stopped");
    let _ = tx.send(InternalEvent::ListenerStopped(None));
}

fn resolve_ui_target(st: &BackendState, target: &str) -> Result<Option<DeviceId>, String> {
    let t = target.trim();
    if t.is_empty() || t.eq_ignore_ascii_case("local") || t == st.local_device.id.as_str() {
        return Ok(None);
    }
    if t.eq_ignore_ascii_case("peer") || t.eq_ignore_ascii_case("remote") {
        return st
            .connected_peers
            .first()
            .map(|p| Some(p.device.id.clone()))
            .ok_or_else(|| "当前未连接任何远端设备".to_owned());
    }
    if let Some(found) = st.connected_peers.iter().find(|p| p.device.id.as_str() == t) {
        return Ok(Some(found.device.id.clone()));
    }
    Err(format!("目标设备 `{target}` 当前未连接"))
}

async fn handle_capture_screen(st: &mut BackendState, target: &str, max_width: Option<u32>) {
    let req = ScreenCaptureRequest {
        request_id: 0,
        region: None,
        max_width: max_width.or(Some(1280)),
        format: ImageFormat::Png,
    };
    let resolved = match resolve_ui_target(st, target) {
        Ok(r) => r,
        Err(e) => {
            st.push_log("error", &format!("抓取 {target} 屏幕失败: {e}"));
            return;
        }
    };

    let res = match (resolved, st.hub_client.as_ref()) {
        (Some(dev_id), Some(hub)) => hub.capture_remote_screen(dev_id, req).await,
        (Some(_), None) => Err("桌面引擎尚未就绪".to_owned()),
        (None, Some(hub)) => hub.capture_local_screen(req).await,
        (None, None) => {
            if let Some(services) = st.daemon_state.services.read().await.clone() {
                let cap = Arc::clone(&services.screen_capture);
                tokio::task::spawn_blocking(move || cap.capture_screen(&req))
                    .await
                    .map_err(|e| format!("capture panicked: {e}"))
                    .and_then(|r| r.map_err(|e| e.to_string()))
            } else {
                Err("本机平台尚未初始化（请先授权无障碍与屏幕录制）".to_owned())
            }
        }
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
    let resolved = resolve_ui_target(st, target)?;
    match (resolved, st.hub_client.as_ref()) {
        (Some(dev_id), Some(hub)) => hub.exec_remote_action(dev_id, action).await,
        (Some(_), None) => Err("桌面引擎尚未就绪".to_owned()),
        (None, Some(hub)) => hub.exec_local_action(action).await,
        (None, None) => {
            if let Some(services) = st.daemon_state.services.read().await.clone() {
                Ok(execute_agent_action(0, action, services.injector, services.clipboard).await)
            } else {
                Err("本机平台尚未初始化".to_owned())
            }
        }
    }
}

async fn exec_ui_agent_action(
    st: &mut BackendState,
    target: &str,
    action: AgentAction,
    label: &str,
) {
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

fn start_lan_discovery(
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

fn now_epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}
