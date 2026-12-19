//! Async Tokio backend orchestrating permissions, mDNS+UDP LAN discovery, persistent multi-peer
//! `DeskHubRuntime`, local Control IPC, persistent UI preferences, file shelf transfers,
//! verified pairing approval, and remote AI control for `unbezel-app`.

use std::{
    collections::{HashMap, VecDeque},
    net::{Ipv4Addr, SocketAddr},
    path::{Path, PathBuf},
    sync::{Arc, Mutex, atomic::Ordering, mpsc as std_mpsc},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use cpui::Waker;
use serde::Serialize;
use serde_json::{Value, json};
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
    APP_VERSION, AgentAction, AgentKeyboardAction, AgentPointerAction, CallerIdentity, CallerKind,
    CirclePreset, CommandOutcome, ControlLeaseInfo, DeviceCapabilities, DeviceId, DeviceInfo,
    DeviceMode, DeviceRole, DeviceUpdateStatus, Edge, ImageFormat, MouseButton, PROTOCOL_VERSION,
    PayloadId, PayloadKind, PeerAccessPolicy, PeerRelation, PermissionPolicy, Platform,
    RemoteCommandRequest, ScreenCaptureRequest, SharedTableItem, SharedTableKind, UpdateStage,
    UpdateTriggerRequest,
};
use unbezel_runtime::{
    AppIpcRequest, DaemonControlState, DeskHubClient, DeskHubRuntime, DiagnosticsSnapshot,
    HubCommand, HubConfig, HubNotification, HubPeerSnapshot, IpcCommand, IpcServerGuard,
    default_alignment_for_edge, default_control_path, execute_agent_action, list_ssh_hosts,
    run_ssh_command, split_platform_bundle, start_ipc_server, strip_ssh_prefix,
};
use unbezel_transport::{
    CircleInvite, CircleMembership, DiscoveredPeer, DiscoveryEvent, DiscoveryProfile,
    DiscoveryService, NodeIdentity, PeerSession, QuicConfig, QuicNode, SpaceIdentity, SpaceInvite,
    TransportError, TrustMode, TrustStore, default_identity_path, default_space_path,
    run_network_doctor,
};

use crate::{
    config::{AppConfig, PersistedTableItem},
    updater::{
        self, AvailableRelease, CheckOutcome, StagedPayload, current_platform_enum,
        current_platform_key, is_newer_version, resolve_manifest_url, self_update_supported,
    },
};

const PENDING_INBOUND_TTL_MS: u64 = 60_000;
const SHELF_RECEIVE_TIMEOUT_MS: u64 = 60_000;
const RECONNECT_INITIAL_BACKOFF_MS: u64 = 500;
const RECONNECT_MAX_BACKOFF_MS: u64 = 30_000;

#[derive(Debug, Clone)]
struct ReconnectTarget {
    device_id: String,
    addr: SocketAddr,
    candidate_addrs: Vec<SocketAddr>,
    expected_fingerprint: Option<String>,
    remember_trust: bool,
    attempt: u32,
    next_retry_at: tokio::time::Instant,
    in_flight: bool,
}

impl ReconnectTarget {
    fn next_backoff(&self) -> Duration {
        let shift = self.attempt.min(6);
        let ms = RECONNECT_INITIAL_BACKOFF_MS
            .saturating_mul(1u64 << shift)
            .min(RECONNECT_MAX_BACKOFF_MS);
        Duration::from_millis(ms)
    }
}

/// Startup options parsed from CLI arguments (e.g. `--auto-listen --port 54466`).
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct LaunchOptions {
    pub(crate) auto_listen: bool,
    pub(crate) port: u16,
}

/// Snapshot used to synchronize native menu-bar / system-tray items.
#[derive(Debug, Clone)]
pub(crate) struct TraySnapshot {
    pub(crate) status_text: String,
    pub(crate) tooltip: String,
    pub(crate) listening: bool,
    pub(crate) connected_count: usize,
    pub(crate) minimize_to_tray: bool,
    pub(crate) update_available_version: Option<String>,
    pub(crate) update_fleet_count: usize,
    pub(crate) update_in_progress: bool,
}

/// Decoded-ready PNG frame delivered directly from the backend to CPUI without base64 overhead.
#[derive(Debug, Clone)]
pub(crate) struct ScreenshotFrame {
    pub(crate) target: String,
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) logical_width: u32,
    pub(crate) logical_height: u32,
    pub(crate) png_bytes: Vec<u8>,
}

/// Thread-safe event sink pushing backend updates to the CPUI event loop and waking it.
#[derive(Debug, Clone)]
pub(crate) struct UiEventSink {
    tx: std_mpsc::Sender<UiPushEvent>,
    waker: Arc<Mutex<Option<Waker>>>,
}

impl UiEventSink {
    pub(crate) fn new() -> (Self, std_mpsc::Receiver<UiPushEvent>) {
        let (tx, rx) = std_mpsc::channel();
        (
            Self {
                tx,
                waker: Arc::new(Mutex::new(None)),
            },
            rx,
        )
    }

    pub(crate) fn attach_waker(&self, waker: Waker) {
        if let Ok(mut guard) = self.waker.lock() {
            *guard = Some(waker);
        }
    }

    pub(crate) fn send_event(&self, ev: UiPushEvent) -> Result<(), std_mpsc::SendError<UiPushEvent>> {
        self.tx.send(ev)?;
        if let Ok(guard) = self.waker.lock()
            && let Some(ref waker) = *guard
        {
            waker.wake();
        }
        Ok(())
    }
}

/// Custom event pushed from the Tokio backend into the CPUI app.
#[derive(Debug, Clone)]
pub(crate) enum UiPushEvent {
    Json(String),
    Screenshot(ScreenshotFrame),
    TraySync(TraySnapshot),
    AttentionPendingInbound,
    QuitForUpdate,
}

/// Commands posted from the CPUI interface or native tray to the Tokio backend.
#[allow(dead_code)]
#[derive(Debug)]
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
        auto_listen: Option<bool>,
        minimize_to_tray: Option<bool>,
        theme: Option<String>,
    },
    SetFileTarget {
        device_id: String,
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
        expected_fingerprint: Option<String>,
        remember_trust: bool,
    },
    DisconnectPeer {
        device_id: String,
    },
    ApprovePendingInbound {
        pending_id: String,
        remember: bool,
        relation: PeerRelation,
    },
    RejectPendingInbound {
        pending_id: String,
    },
    TrustPeer {
        fingerprint: String,
        device_id: String,
    },
    SetPeerRelation {
        fingerprint: String,
        device_id: String,
        relation: PeerRelation,
    },
    SetLocalProfile {
        owner_label: Option<String>,
        device_mode: Option<DeviceMode>,
    },
    JoinSpaceByCode {
        code: String,
    },
    CreateCircle {
        name: String,
        preset: CirclePreset,
    },
    JoinCircleByCode {
        code: String,
        as_shared_device: bool,
    },
    LeaveCircle {
        circle_id: String,
    },
    ReleaseControlLease,
    PublishTableFiles {
        circle_id: String,
        paths: Vec<String>,
        note: Option<String>,
    },
    PickTableFiles {
        circle_id: String,
        note: Option<String>,
        pick_folder: bool,
    },
    PublishTableText {
        circle_id: String,
        text: String,
        note: Option<String>,
    },
    TakeTableItem {
        circle_id: String,
        payload_id: u64,
        from: String,
    },
    RemoveTableItem {
        circle_id: String,
        payload_id: u64,
    },
    DismissVersionMismatch {
        peer_id: String,
    },
    RevokeTrustedPeer {
        fingerprint: String,
    },
    SetPermissionPolicy {
        policy: PermissionPolicy,
    },
    SetRequireTrustedPairing {
        require: bool,
    },
    RevokeCaller {
        caller_id: String,
    },
    RestoreCaller {
        caller_id: String,
    },
    ExecRemoteCommand {
        target: String,
        command: String,
        cwd: Option<String>,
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
        request_id: u64,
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
    PublishLocalClipboard,
    PasteRemoteClipboard,
    SendFiles {
        target_device_id: Option<String>,
        edge: Option<String>,
        paths: Vec<String>,
    },
    PickAndSendFiles {
        target_device_id: Option<String>,
        edge: Option<String>,
    },
    TakeShelfItem {
        payload_id: u64,
        from: Option<String>,
    },
    DismissParkedShelf {
        payload_id: u64,
    },
    OpenInbox,
    RevealFile {
        id: u64,
    },
    NotifyMinimizedToTray,
    CheckForUpdates {
        manual: bool,
        include_peers: bool,
    },
    StartLocalUpdate,
    TriggerPeerUpdate {
        device_id: String,
    },
    StartSpaceUpdateAll,
    SkipUpdateVersion {
        version: String,
    },
    SetUpdatePrefs {
        auto_check_updates: Option<bool>,
        allow_remote_update: Option<bool>,
        update_manifest_url: Option<String>,
    },
}

#[derive(Debug, Clone, Serialize)]
struct PeerCardDto {
    id: String,
    name: String,
    platform: String,
    fingerprint: String,
    addr: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    addrs: Vec<String>,
    protocol_version: u16,
    app_version: String,
    owner_label: String,
    space_fp: String,
    device_mode: DeviceMode,
    #[serde(default)]
    circle_ids: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
struct VersionMismatchDto {
    peer_id: String,
    local_version: u16,
    remote_version: u16,
    message: String,
    ts_ms: u64,
}

#[derive(Debug, Clone, Serialize)]
struct ShelfLandingDto {
    id: u64,
    relative_path: String,
    saved_path: String,
    bytes: u64,
    blake3: String,
    ts_ms: u64,
}

#[derive(Debug, Clone, Serialize)]
struct ParkedShelfDto {
    id: u64,
    source: String,
    total_bytes: u64,
    files: Vec<String>,
    remaining_files: Vec<String>,
    ts_ms: u64,
    status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
    #[serde(skip)]
    started_at_ms: Option<u64>,
}

#[derive(Debug, Clone, Serialize)]
struct PendingInboundDto {
    pending_id: String,
    device_id: String,
    platform: Platform,
    fingerprint: String,
    remote_addr: String,
    received_at_ms: u64,
    owner_label: String,
    suggested_relation: PeerRelation,
}

struct PendingInboundSession {
    pending_id: String,
    device_id: String,
    platform: Platform,
    fingerprint: String,
    remote_addr: String,
    received_at_ms: u64,
    owner_label: String,
    space_fp: String,
    suggested_relation: PeerRelation,
    session: PeerSession,
}

#[derive(Debug, Clone, Serialize)]
struct ClipboardOfferDto {
    id: u64,
    source: String,
    total_bytes: u64,
    mime_types: Vec<String>,
    ts_ms: u64,
}

#[derive(Debug, Clone, Serialize)]
struct LogEntryDto {
    ts_ms: u64,
    level: String,
    message: String,
}

struct ListenerHandle {
    stop_tx: watch::Sender<bool>,
    join: JoinHandle<()>,
}

enum InternalEvent {
    ListenerReady {
        session_gen: u64,
        listen_addr: String,
        bound_port: u16,
    },
    ListenerStopped {
        session_gen: u64,
        error: Option<String>,
    },
    SessionAccepted {
        session_gen: u64,
        session: PeerSession,
    },
    InboundVersionMismatch {
        session_gen: u64,
        peer_id: String,
        local_version: u16,
        remote_version: u16,
        message: String,
    },
    OutboundConnected {
        session_gen: u64,
        session: PeerSession,
        expected_fingerprint: Option<String>,
        remember_trust: bool,
        is_reconnect: bool,
        reconnect_device_id: Option<String>,
        reply: Option<oneshot::Sender<Result<Value, String>>>,
    },
    OutboundFailed {
        session_gen: u64,
        target: SocketAddr,
        error: String,
        version_mismatch: Option<(String, u16, u16)>,
        is_reconnect: bool,
        reconnect_device_id: Option<String>,
        reply: Option<oneshot::Sender<Result<Value, String>>>,
    },
    FilesPicked {
        pinned_target: Option<(String, String)>,
        edge: Option<String>,
        paths: Vec<PathBuf>,
    },
    FilesSendFinished {
        target_id: String,
        first_name: String,
        result: Result<usize, String>,
    },
    TableFilesPicked {
        circle_id: String,
        note: Option<String>,
        paths: Vec<PathBuf>,
    },
    TablePublishFinished {
        paths: Vec<PathBuf>,
        result: Result<SharedTableItem, String>,
    },
    StartupAutoCheckUpdates,
    UpdateCheckFinished {
        manual: bool,
        auto_install: bool,
        result: Result<CheckOutcome, String>,
    },
    UpdateDownloadProgress {
        version: String,
        received: u64,
        total: u64,
    },
    UpdateDownloadFinished {
        version: String,
        result: Result<StagedPayload, String>,
    },
    Hub(HubNotification),
}

struct BackendState {
    proxy: UiEventSink,
    config: AppConfig,
    space_identity: SpaceIdentity,
    local_device: DeviceInfo,
    identity: NodeIdentity,
    trust_store: TrustStore,
    fingerprint: String,
    peer_side: Edge,
    allow_agent: bool,
    edge_dwell_ms: u64,
    inbox_dir: PathBuf,
    cli_path: String,
    ctl_port: u16,
    daemon_state: Arc<DaemonControlState>,
    _ipc_guard: Option<IpcServerGuard>,
    discovery: Option<DiscoveryService>,
    platform_ready: bool,
    platform_error: Option<String>,
    hub_client: Option<DeskHubClient>,
    hub_task: Option<JoinHandle<()>>,
    client_node: Option<QuicNode>,
    reconnect_targets: HashMap<String, ReconnectTarget>,
    listener: Option<ListenerHandle>,
    listening: bool,
    listen_port: u16,
    listen_addr: Option<String>,
    pending_listen_replies: Vec<oneshot::Sender<Result<Value, String>>>,
    connecting_count: usize,
    connected_peers: Vec<HubPeerSnapshot>,
    peer_fingerprints: HashMap<String, String>,
    pending_inbound: Vec<PendingInboundSession>,
    next_pending_id: u64,
    session_gen: u64,
    file_target_device_id: Option<String>,
    active_focus: String,
    focus_reason: String,
    control_lease: ControlLeaseInfo,
    discovered: HashMap<String, PeerCardDto>,
    last_offer: Option<ClipboardOfferDto>,
    parked_shelf: Vec<ParkedShelfDto>,
    shelf_files: Vec<ShelfLandingDto>,
    shared_table_items: Vec<SharedTableItem>,
    version_mismatches: Vec<VersionMismatchDto>,
    last_mismatch_toast_ms: HashMap<(String, u16), u64>,
    next_shelf_file_id: u64,
    recent_logs: VecDeque<LogEntryDto>,
    local_update: DeviceUpdateStatus,
    cached_release: Option<AvailableRelease>,
    peer_updates: HashMap<String, DeviceUpdateStatus>,
    update_in_flight: bool,
    pending_space_update_after_check: bool,
    internal_tx: mpsc::UnboundedSender<InternalEvent>,
}

/// Spawns the dedicated Tokio backend thread and returns the command sender for the CPUI frontend.
pub(crate) fn spawn_backend(
    proxy: UiEventSink,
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
    proxy: UiEventSink,
    mut ui_rx: mpsc::UnboundedReceiver<UiCommand>,
    launch_opts: LaunchOptions,
) {
    let mut config = AppConfig::load();
    let mut space_identity = SpaceIdentity::load_or_create(&default_space_path())
        .or_else(|_| SpaceIdentity::generate(config.owner_label.clone(), config.device_mode))
        .expect("load or generate space identity");
    if config.owner_label.trim().is_empty() {
        config.owner_label.clone_from(&space_identity.owner_label);
    } else {
        space_identity.owner_label.clone_from(&config.owner_label);
    }
    space_identity.device_mode = config.device_mode;
    let _ = space_identity.save_to_file(&default_space_path());
    let now_init = now_epoch_ms();
    config.circles.retain(|c| !c.is_expired(now_init));
    config
        .local_table_items
        .retain(|t| !t.item.is_expired(now_init));
    let initial_table_items: Vec<SharedTableItem> = config
        .local_table_items
        .iter()
        .map(|t| t.item.clone())
        .collect();
    let default_id = config.device_id.clone();
    let display = query_primary_display();
    let local_device = DeviceInfo::new(
        DeviceId::new(default_id.as_str()),
        format!("Unbezel ({default_id})"),
        current_platform(),
        DeviceRole::Control,
        display,
        DeviceCapabilities::desktop_full(),
    );
    let identity = NodeIdentity::load_or_generate(&default_identity_path(), &default_id)
        .or_else(|_| NodeIdentity::generate(&default_id))
        .expect("load or generate node identity");
    let fingerprint = identity.fingerprint().to_string();
    let trust_store = build_trust_store_from_config(&config);
    let inbox_dir = std::env::temp_dir().join("unbezel-shelf-inbox");
    let _ = std::fs::create_dir_all(&inbox_dir);
    let cli_path = detect_cli_executable_path();

    let daemon_state = Arc::new(DaemonControlState::new(
        local_device.clone(),
        config.allow_agent,
        None,
    ));
    *daemon_state.local_fingerprint.write().await = fingerprint.clone();
    *daemon_state.inbox_dir.write().await = inbox_dir.clone();
    let mut effective_policy = config.permission_policy.clone();
    if config.allow_agent {
        effective_policy.screenshot = true;
        effective_policy.input = true;
        effective_policy.file_read = true;
    }
    *daemon_state.permission_policy.write().await = effective_policy;
    daemon_state
        .audit
        .load_revoked_callers(config.revoked_callers.iter().cloned());

    let (app_ipc_tx, mut app_ipc_rx) = mpsc::unbounded_channel::<AppIpcRequest>();
    *daemon_state.app_ipc.write().await = Some(app_ipc_tx);

    let ipc_guard = start_ipc_server(Arc::clone(&daemon_state), 0, default_control_path())
        .await
        .ok();
    let ctl_port = ipc_guard.as_ref().map_or(0, |g| g.info.port);

    let (disc_tx, mut disc_rx) = mpsc::unbounded_channel();
    let discovery = start_lan_discovery(&default_id, disc_tx);

    let (internal_tx, mut internal_rx) = mpsc::unbounded_channel::<InternalEvent>();
    let should_auto_listen = launch_opts.auto_listen || config.auto_listen;
    let peer_side = parse_edge(&config.peer_side);
    let allow_agent = config.allow_agent;
    let edge_dwell_ms = config.edge_dwell_ms;

    let mut st = BackendState {
        proxy,
        config,
        space_identity,
        local_device,
        identity,
        trust_store,
        fingerprint,
        peer_side,
        allow_agent,
        edge_dwell_ms,
        inbox_dir,
        cli_path,
        ctl_port,
        daemon_state,
        _ipc_guard: ipc_guard,
        discovery,
        platform_ready: false,
        platform_error: None,
        hub_client: None,
        hub_task: None,
        client_node: None,
        reconnect_targets: HashMap::new(),
        listener: None,
        listening: false,
        listen_port: 0,
        listen_addr: None,
        pending_listen_replies: Vec::new(),
        connecting_count: 0,
        connected_peers: Vec::new(),
        peer_fingerprints: HashMap::new(),
        pending_inbound: Vec::new(),
        next_pending_id: 1,
        session_gen: 1,
        file_target_device_id: None,
        active_focus: default_id.clone(),
        focus_reason: "Initial".to_owned(),
        control_lease: ControlLeaseInfo::default(),
        discovered: HashMap::new(),
        last_offer: None,
        parked_shelf: Vec::new(),
        shelf_files: Vec::new(),
        shared_table_items: initial_table_items,
        version_mismatches: Vec::new(),
        last_mismatch_toast_ms: HashMap::new(),
        next_shelf_file_id: 1,
        recent_logs: VecDeque::with_capacity(80),
        local_update: DeviceUpdateStatus {
            device: DeviceId::new(default_id.as_str()),
            platform: current_platform_enum(),
            target_arch: current_platform_key().to_owned(),
            current_version: APP_VERSION.to_owned(),
            available_version: None,
            release_notes: None,
            stage: if self_update_supported() {
                UpdateStage::Idle
            } else {
                UpdateStage::Unsupported
            },
            downloaded_bytes: 0,
            total_bytes: 0,
            message: None,
            self_update_supported: self_update_supported(),
            updated_at_ms: now_epoch_ms(),
        },
        cached_release: None,
        peer_updates: HashMap::new(),
        update_in_flight: false,
        pending_space_update_after_check: false,
        internal_tx,
    };

    st.try_init_platform().await;
    if should_auto_listen && st.platform_ready {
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

    let mut reconnect_tick = time::interval(Duration::from_millis(500));
    reconnect_tick.set_missed_tick_behavior(MissedTickBehavior::Skip);

    if st.config.auto_check_updates {
        let tx = st.internal_tx.clone();
        tokio::spawn(async move {
            time::sleep(Duration::from_secs(5)).await;
            let _ = tx.send(InternalEvent::StartupAutoCheckUpdates);
        });
    }

    st.push_state();
    st.push_log(
        "info",
        &format!(
            "Unbezel 就绪 | 本机={} ({:?}) {}x{}px | 控制端口 127.0.0.1:{}",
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
                handle_internal_event(&mut st, ev).await;
            }
            _ = reconnect_tick.tick() => {
                drive_auto_reconnect(&mut st);
            }
            _ = perm_tick.tick() => {
                let perms = check_os_permissions();
                if perms.accessibility && !st.platform_ready {
                    st.try_init_platform().await;
                    if (launch_opts.auto_listen || st.config.auto_listen)
                        && st.platform_ready
                        && !st.listening
                    {
                        handle_ui_command(
                            &mut st,
                            UiCommand::StartListen {
                                port: Some(launch_opts.port),
                            },
                        )
                        .await;
                    }
                }
                let latest_display = query_primary_display();
                if latest_display.is_valid() && latest_display != st.local_device.display {
                    st.local_device.display = latest_display;
                    *st.daemon_state.local_device.write().await = st.local_device.clone();
                    if let Some(ref hub) = st.hub_client {
                        let _ = hub.update_local_display(latest_display);
                    }
                    st.push_log(
                        "info",
                        &format!(
                            "检测到本机显示器变化：{}x{}px ({:.0}x{:.0}mm, scale={:.2})，已实时同步拓扑",
                            latest_display.pixel_width,
                            latest_display.pixel_height,
                            latest_display.physical_width_mm,
                            latest_display.physical_height_mm,
                            latest_display.scale_factor
                        ),
                    );
                    st.push_state();
                }
                st.expire_pending_timers();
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
                    let mut pol = self.config.permission_policy.clone();
                    if self.allow_agent {
                        pol.screenshot = true;
                        pol.input = true;
                        pol.file_read = true;
                    }
                    cfg.permission_policy = pol;
                    cfg.local_fingerprint.clone_from(&self.fingerprint);
                    cfg.device_mode = self.config.device_mode;
                    cfg.owner_label.clone_from(&self.config.owner_label);
                    cfg.circle_ids = self.config.circle_ids();
                    cfg.engine_config.resistance.dwell_ms = self.edge_dwell_ms;
                    match DeskHubRuntime::spawn(self.local_device.clone(), services, rx, cfg) {
                        Ok(mut handle) => {
                            let client = handle.client();
                            for persisted in &self.config.local_table_items {
                                let _ = client.send(HubCommand::RestoreLocalTableItem {
                                    item: persisted.item.clone(),
                                    files: persisted.files.clone(),
                                });
                            }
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

    fn expire_pending_timers(&mut self) {
        let now = now_epoch_ms();
        let mut changed = false;

        let mut kept = Vec::with_capacity(self.pending_inbound.len());
        let mut expired = Vec::new();
        for item in self.pending_inbound.drain(..) {
            if now.saturating_sub(item.received_at_ms) >= PENDING_INBOUND_TTL_MS {
                expired.push(item);
            } else {
                kept.push(item);
            }
        }
        self.pending_inbound = kept;
        for item in expired {
            item.session.close("inbound approval timed out");
            self.push_log(
                "warn",
                &format!(
                    "未确认接入请求已超时关闭：{}（配对码 {}）",
                    item.device_id, item.fingerprint
                ),
            );
            changed = true;
        }

        let mut timed_out_names = Vec::new();
        for item in &mut self.parked_shelf {
            if item.status == "receiving"
                && let Some(started) = item.started_at_ms
                && now.saturating_sub(started) >= SHELF_RECEIVE_TIMEOUT_MS
            {
                "failed".clone_into(&mut item.status);
                item.error = Some("接收超时，请检查连接后点击重试".to_owned());
                item.started_at_ms = None;
                timed_out_names.push(
                    item.files
                        .first()
                        .cloned()
                        .unwrap_or_else(|| format!("#{}", item.id)),
                );
                changed = true;
            }
        }
        for name in timed_out_names {
            self.push_log("warn", &format!("文件「{name}」长时间无进度，可点击重试"));
            self.push_toast(
                "error",
                "文件接收超时",
                &format!("「{name}」超过 60 秒无新进度，可在列表中点击重试。"),
                Some("share"),
            );
        }

        if changed {
            self.push_state();
        }
    }

    fn sync_file_target(&mut self) {
        let still_valid = self
            .file_target_device_id
            .as_deref()
            .is_some_and(|id| self.connected_peers.iter().any(|p| p.device.id.as_str() == id));
        if !still_valid {
            self.file_target_device_id = self
                .connected_peers
                .first()
                .map(|p| p.device.id.as_str().to_owned());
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

    fn push_toast(&self, level: &str, title: &str, message: &str, action_tab: Option<&str>) {
        self.push_event(
            "toast",
            &json!({
                "level": level,
                "title": title,
                "message": message,
                "action_tab": action_tab,
            }),
        );
    }

    fn push_log(&mut self, level: &str, message: &str) {
        let ts_ms = now_epoch_ms();
        if self.recent_logs.len() >= 80 {
            self.recent_logs.pop_front();
        }
        self.recent_logs.push_back(LogEntryDto {
            ts_ms,
            level: level.to_owned(),
            message: message.to_owned(),
        });
        self.push_event(
            "log",
            &json!({
                "ts_ms": ts_ms,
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

    fn push_tray_sync(&self) {
        let count = self.connected_peers.len();
        let pending = self.pending_inbound.len();
        let status_text = if pending > 0 {
            format!("Unbezel · 有 {pending} 个新设备待确认接入")
        } else if count > 0 {
            format!("Unbezel · 已连接 {count} 台设备")
        } else if let Some(ref addr) = self.listen_addr {
            format!("Unbezel · 监听中 ({addr})")
        } else if self.listening {
            "Unbezel · 正在启动监听...".to_owned()
        } else {
            "Unbezel · 未连接".to_owned()
        };
        let tooltip = if pending > 0 {
            format!("Unbezel — 有 {pending} 台新设备请求接入，请点击核对")
        } else if count > 0 {
            format!("Unbezel — 已连接 {count} 台设备（焦点：{}）", self.active_focus)
        } else if let Some(ref addr) = self.listen_addr {
            format!("Unbezel — 正在监听 {addr}")
        } else {
            "Unbezel — 点击打开桌面空间".to_owned()
        };
        let (update_available_version, update_fleet_count, update_in_progress) =
            self.tray_update_summary();
        let _ = self.proxy.send_event(UiPushEvent::TraySync(TraySnapshot {
            status_text,
            tooltip,
            listening: self.listening,
            connected_count: count,
            minimize_to_tray: self.config.minimize_to_tray,
            update_available_version,
            update_fleet_count,
            update_in_progress,
        }));
    }

    fn peer_relation_for_device(&self, device_id: &str) -> PeerRelation {
        self.peer_fingerprints
            .get(device_id)
            .and_then(|fp| self.config.peer_profiles.get(fp))
            .map_or(PeerRelation::Personal, |p| p.relation)
    }

    fn tray_update_summary(&self) -> (Option<String>, usize, bool) {
        let mut best: Option<String> = self.local_update.available_version.clone();
        let mut count = usize::from(self.local_update.available_version.is_some());
        let mut busy = self.local_update.stage.is_busy();
        for peer in &self.connected_peers {
            let id = peer.device.id.as_str();
            if self.peer_relation_for_device(id) != PeerRelation::Personal {
                continue;
            }
            if let Some(st) = self.peer_updates.get(id) {
                if st.stage.is_busy() {
                    busy = true;
                }
                if let Some(ref avail) = st.available_version {
                    if best
                        .as_deref()
                        .is_none_or(|b| is_newer_version(b, avail))
                    {
                        best = Some(avail.clone());
                    }
                    if st.self_update_supported {
                        count += 1;
                    }
                } else if best
                    .as_deref()
                    .is_some_and(|b| is_newer_version(&st.current_version, b))
                    && st.self_update_supported
                {
                    count += 1;
                }
            }
        }
        (best, count, busy)
    }

    fn broadcast_local_update_status(&self) {
        if let Some(ref hub) = self.hub_client {
            let _ = hub.broadcast_update_status(self.local_update.clone());
        }
    }

    #[allow(clippy::too_many_lines)]
    fn state_snapshot_json(&self) -> Value {
        let p = check_os_permissions();
        let mut peers: Vec<&PeerCardDto> = self.discovered.values().collect();
        peers.sort_by(|a, b| a.id.cmp(&b.id));
        let lan_ip = unbezel_transport::discovery::detect_local_lan_ipv4()
            .map_or_else(|| "127.0.0.1".to_owned(), |ip| ip.to_string());

        let first_peer = self.connected_peers.first();
        let pending_inbound: Vec<PendingInboundDto> = self
            .pending_inbound
            .iter()
            .map(|item| PendingInboundDto {
                pending_id: item.pending_id.clone(),
                device_id: item.device_id.clone(),
                platform: item.platform,
                fingerprint: item.fingerprint.clone(),
                remote_addr: item.remote_addr.clone(),
                received_at_ms: item.received_at_ms,
                owner_label: item.owner_label.clone(),
                suggested_relation: item.suggested_relation,
            })
            .collect();

        let space_invite_code = SpaceInvite {
            space_fp: self.space_identity.space_fp.clone(),
            owner_label: self.config.owner_label.clone(),
            inviter_device_id: self.local_device.id.as_str().to_owned(),
            inviter_fingerprint: self.fingerprint.clone(),
            inviter_addr: self.listen_addr.clone(),
        }
        .encode_code()
        .unwrap_or_default();

        let circles_json: Vec<Value> = self
            .config
            .circles
            .iter()
            .map(|c| {
                let invite_code = CircleInvite {
                    circle_id: c.circle_id.clone(),
                    name: c.name.clone(),
                    preset: c.preset,
                    inviter_device_id: self.local_device.id.as_str().to_owned(),
                    inviter_fingerprint: self.fingerprint.clone(),
                    inviter_owner: self.config.owner_label.clone(),
                    inviter_addr: self.listen_addr.clone(),
                    expires_at_ms: c.expires_at_ms,
                }
                .encode_code()
                .unwrap_or_default();
                json!({
                    "circle_id": c.circle_id,
                    "name": c.name,
                    "preset": c.preset,
                    "created_at_ms": c.created_at_ms,
                    "expires_at_ms": c.expires_at_ms,
                    "invite_code": invite_code,
                })
            })
            .collect();

        let table_items_json: Vec<Value> = self
            .shared_table_items
            .iter()
            .map(|item| {
                let is_local = item.source == self.local_device.id;
                let source_online = is_local
                    || self
                        .connected_peers
                        .iter()
                        .any(|p| p.device.id == item.source);
                let (is_text, text, preview, files) = match &item.kind {
                    SharedTableKind::TextSnippet { text, preview } => {
                        (true, text.clone(), preview.clone(), Vec::new())
                    }
                    SharedTableKind::Files { entries } => {
                        let names: Vec<String> =
                            entries.iter().map(|e| e.relative_path.clone()).collect();
                        let summary = if names.is_empty() {
                            format!("文件包 #{}", item.id.0)
                        } else if names.len() == 1 {
                            names[0].clone()
                        } else {
                            format!("{} 等 {} 个文件", names[0], names.len())
                        };
                        (false, String::new(), summary, names)
                    }
                };
                json!({
                    "id": item.id.0,
                    "circle_id": item.circle_id,
                    "source": item.source.as_str(),
                    "owner_label": item.owner_label,
                    "note": item.note,
                    "is_local": is_local,
                    "is_text": is_text,
                    "text": text,
                    "preview": preview,
                    "files": files,
                    "total_bytes": item.total_bytes,
                    "created_at_ms": item.created_at_ms,
                    "expires_at_ms": item.expires_at_ms,
                    "source_online": source_online,
                })
            })
            .collect();

        json!({
            "os": std::env::consts::OS,
            "app_version": APP_VERSION,
            "protocol_version": PROTOCOL_VERSION,
            "version_mismatches": self.version_mismatches,
            "local_device": self.local_device,
            "fingerprint": self.fingerprint,
            "owner_label": self.config.owner_label,
            "space_fp": self.space_identity.space_fp,
            "space_invite_code": space_invite_code,
            "device_mode": self.config.device_mode,
            "circles": circles_json,
            "peer_profiles": self.config.peer_profiles,
            "control_lease": self.control_lease,
            "shared_table_items": table_items_json,
            "lan_ip": lan_ip,
            "peer_side": format!("{:?}", self.peer_side).to_ascii_lowercase(),
            "allow_agent": self.allow_agent,
            "edge_dwell_ms": self.edge_dwell_ms,
            "auto_listen": self.config.auto_listen,
            "minimize_to_tray": self.config.minimize_to_tray,
            "theme": self.config.theme,
            "file_target_device_id": self.file_target_device_id,
            "ctl_port": self.ctl_port,
            "control_file": default_control_path().display().to_string(),
            "cli_path": self.cli_path,
            "inbox_dir": self.inbox_dir.display().to_string(),
            "mode": self.derived_mode(),
            "listening": self.listening,
            "listen_addr": self.listen_addr,
            "connecting_count": self.connecting_count,
            "connected_peers": self.connected_peers,
            "connected_peer": first_peer.map(|p| &p.device),
            "connected_rtt_ms": first_peer.map(|p| p.rtt_ms),
            "peer_fingerprints": self.peer_fingerprints,
            "trusted_fingerprints": self.config.trusted_fingerprints,
            "revoked_fingerprints": self.config.revoked_fingerprints,
            "require_trusted_pairing": self.config.require_trusted_pairing,
            "permission_policy": self.config.permission_policy,
            "ssh_hosts": list_ssh_hosts(),
            "callers": self.daemon_state.audit.list_callers(),
            "activity_records": self.daemon_state.audit.recent_activity(40),
            "pending_inbound": pending_inbound,
            "active_focus": self.active_focus,
            "focus_reason": self.focus_reason,
            "discovered_peers": peers,
            "last_offer": self.last_offer,
            "parked_shelf": self.parked_shelf,
            "shelf_files": self.shelf_files,
            "recent_logs": self.recent_logs,
            "auto_check_updates": self.config.auto_check_updates,
            "allow_remote_update": self.config.allow_remote_update,
            "update_manifest_url": self.config.update_manifest_url,
            "skipped_update_version": self.config.skipped_update_version,
            "local_update": self.local_update,
            "peer_updates": self.peer_updates,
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
        self.push_tray_sync();
    }

    fn persist_config(&mut self) -> bool {
        match self.config.save() {
            Ok(()) => true,
            Err(e) => {
                self.push_log("error", &format!("保存配置失败（仅本次运行生效）：{e}"));
                self.push_toast(
                    "warn",
                    "配置未能写入磁盘",
                    &format!("{e}；当前修改仅在本次运行生效，重启后会恢复原配置。"),
                    None,
                );
                false
            }
        }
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

    fn ensure_client_node(&mut self) -> Result<QuicNode, String> {
        if let Some(ref node) = self.client_node {
            return Ok(node.clone());
        }
        let node = QuicNode::bind(
            SocketAddr::from((Ipv4Addr::UNSPECIFIED, 0)),
            self.local_device.clone(),
            self.identity.clone(),
            self.trust_store.clone(),
            QuicConfig::default(),
        )
        .map_err(|e| format!("创建本地网络端点失败: {e}"))?;
        self.client_node = Some(node.clone());
        Ok(node)
    }

    fn disconnect_all_peers(&mut self) {
        self.session_gen = self.session_gen.saturating_add(1);
        self.connecting_count = 0;
        self.reconnect_targets.clear();
        for pending in self.pending_inbound.drain(..) {
            pending.session.close("session stopped");
        }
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
        self.peer_fingerprints.clear();
        self.file_target_device_id = None;
        self.parked_shelf.clear();
        self.local_device
            .id
            .as_str()
            .clone_into(&mut self.active_focus);
        "Initial".clone_into(&mut self.focus_reason);
    }

    fn discovery_profile(&self) -> DiscoveryProfile {
        DiscoveryProfile {
            owner_label: self.config.owner_label.clone(),
            space_fp: if self.config.device_mode == DeviceMode::Shared {
                String::new()
            } else {
                self.space_identity.space_fp.clone()
            },
            device_mode: self.config.device_mode,
            circle_ids: self.config.circle_ids(),
        }
    }

    fn refresh_discovery_advertisement(&mut self) {
        if self.listening && self.listen_port > 0 {
            let profile = self.discovery_profile();
            let fp = self.identity.fingerprint();
            let dev = self.local_device.clone();
            let port = self.listen_port;
            if let Some(ref mut disc) = self.discovery {
                let _ = disc.advertise_with_profile(&dev, fp, port, &profile);
            }
        }
    }

    fn infer_relation_for_peer(&self, peer_id: &str, fp: &str) -> (PeerRelation, String, String) {
        let norm_fp = fp.trim().to_ascii_uppercase();
        if let Some(existing) = self.config.peer_profiles.get(&norm_fp) {
            return (
                existing.relation,
                existing.owner_label.clone(),
                existing.space_fp.clone(),
            );
        }
        let disc = self
            .discovered
            .values()
            .find(|d| d.fingerprint.eq_ignore_ascii_case(&norm_fp) || d.id == peer_id);
        if let Some(d) = disc {
            let relation = if d.device_mode == DeviceMode::Shared {
                PeerRelation::SharedDevice
            } else if !d.space_fp.is_empty()
                && !self.space_identity.space_fp.is_empty()
                && d.space_fp == self.space_identity.space_fp
            {
                PeerRelation::Personal
            } else if !d.space_fp.is_empty() && !self.space_identity.space_fp.is_empty() {
                PeerRelation::CircleMember
            } else {
                PeerRelation::Personal
            };
            return (relation, d.owner_label.clone(), d.space_fp.clone());
        }
        (PeerRelation::Personal, String::new(), String::new())
    }

    fn effective_policy_for_fp(&self, fp: &str) -> PeerAccessPolicy {
        let norm = fp.trim().to_ascii_uppercase();
        let mut policy = self
            .config
            .peer_profiles
            .get(&norm)
            .map_or_else(
                || PeerAccessPolicy::for_relation(PeerRelation::Personal),
                |p| p.policy.clone(),
            );
        let local_circles = self.config.circle_ids();
        for c in local_circles {
            if !policy.circle_ids.iter().any(|x| x == &c) {
                policy.circle_ids.push(c);
            }
        }
        policy
    }

    fn sync_hub_profile_and_policies(&self) {
        let Some(ref hub) = self.hub_client else {
            return;
        };
        let _ = hub.set_local_profile(
            self.config.device_mode,
            self.config.owner_label.clone(),
            self.config.circle_ids(),
        );
        for (peer_id, fp) in &self.peer_fingerprints {
            let policy = self.effective_policy_for_fp(fp);
            let _ = hub.set_peer_policy(DeviceId::new(peer_id.as_str()), policy);
        }
    }

    fn activate_peer_session(&mut self, session: PeerSession) {
        let peer_id = session.remote_device().id.as_str().to_owned();
        let fp = session.remote_fingerprint().short_code();
        self.version_mismatches.retain(|m| m.peer_id != peer_id);
        self.peer_fingerprints.insert(peer_id.clone(), fp.clone());
        let saved_origin = self
            .config
            .saved_layouts
            .get(&peer_id)
            .map(|xy| (xy[0], xy[1]));

        let policy = self.effective_policy_for_fp(&fp);
        if let Some(ref hub) = self.hub_client {
            // Apply per-peer isolation/role policy BEFORE AddPeer so Pocket role and
            // clipboard isolation are active from the very first frame.
            let _ = hub.set_peer_policy(DeviceId::new(peer_id.as_str()), policy);
            let _ = hub.send(HubCommand::AddPeer {
                session,
                preferred_edge: Some(self.peer_side),
                origin_mm: saved_origin,
            });
        }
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
            st.push_toast("info", "权限状态已刷新", "已重新检测当前系统授权状态。", None);
        }
        UiCommand::RequestPermission { kind } => {
            let pk = parse_permission_kind(&kind);
            let granted = request_os_permission(pk);
            if granted && !st.platform_ready {
                st.try_init_platform().await;
            }
            st.push_state();
            let msg = format!(
                "已向系统请求 {kind} 权限（当前：{}；若刚在系统设置中勾选，2 秒内会自动生效）",
                if granted { "已授权" } else { "等待授权" }
            );
            st.push_log(if granted { "ok" } else { "warn" }, &msg);
            st.push_toast(
                if granted { "ok" } else { "warn" },
                if granted { "权限已生效" } else { "请在系统设置中勾选" },
                &msg,
                None,
            );
        }
        UiCommand::OpenPermissionSettings { kind } => {
            let pk = parse_permission_kind(&kind);
            match open_permission_settings(pk) {
                Ok(()) => {
                    st.push_log("info", &format!("已打开系统设置（{kind}）"));
                    st.push_toast("info", "已打开系统设置", "勾选 Unbezel 后会自动检测生效。", None);
                }
                Err(e) => {
                    st.push_log("error", &format!("打开系统设置失败: {e}"));
                    st.push_toast("error", "无法打开系统设置", &e.to_string(), None);
                }
            }
        }
        UiCommand::RunNetDoctor => {
            let diag = tokio::task::spawn_blocking(run_network_doctor).await.ok();
            if let Some(d) = diag {
                let primary = d.local_lan_ipv4.map(|ip| ip.to_string());
                let warn = d.detected_tun_proxy || !d.udp_bind_ok || !d.mdns_daemon_ok;
                st.push_event(
                    "net_doctor",
                    &json!({
                        "primary_ip": primary,
                        "all_ips": d.all_lan_ipv4s.iter().map(ToString::to_string).collect::<Vec<_>>(),
                        "tun_proxy": d.detected_tun_proxy,
                        "udp_bind_ok": d.udp_bind_ok,
                        "mdns_ok": d.mdns_daemon_ok,
                        "notes": d.notes,
                    }),
                );
                st.push_log("ok", "网络自检完成");
                st.push_toast(
                    if warn { "warn" } else { "ok" },
                    if warn { "网络自检发现提示项" } else { "局域网环境正常" },
                    if warn {
                        "检测到代理网卡或端口提醒，请查看下方自检详情。"
                    } else {
                        "UDP 与局域网发现服务均已就绪。"
                    },
                    None,
                );
            }
        }
        UiCommand::SetConfig {
            device_id,
            peer_side,
            allow_agent,
            edge_dwell_ms,
            target_device_id,
            auto_listen,
            minimize_to_tray,
            theme,
        } => {
            let mut config_dirty = false;
            let mut updated_device_name: Option<String> = None;
            if let Some(id) = device_id
                && !id.trim().is_empty()
                && id.trim() != st.local_device.id.as_str()
            {
                let trimmed = id.trim().to_owned();
                st.local_device.id = DeviceId::new(trimmed.as_str());
                st.local_device.name = format!("Unbezel ({trimmed})");
                st.local_update.device = st.local_device.id.clone();
                // Keep TLS identity & fingerprint stable across display-name renames so an active
                // listener and its QR pairing code never diverge.
                // Drop cached client handle (without closing existing connections) so future
                // outbound connects advertise the updated local DeviceInfo.
                st.client_node = None;
                *st.daemon_state.local_device.write().await = st.local_device.clone();
                st.config.device_id.clone_from(&trimmed);
                config_dirty = true;
                updated_device_name = Some(trimmed);
            }
            if let Some(side) = peer_side {
                let edge = parse_edge(&side);
                st.peer_side = edge;
                st.config.peer_side = format!("{edge:?}").to_ascii_lowercase();
                config_dirty = true;
                if let Some(ref hub) = st.hub_client {
                    let _ = hub.send(HubCommand::SetDefaultEdge { edge });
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
                        st.push_log(
                            "ok",
                            &format!("已将 `{dev_id}` 调整至本机 {} 侧", edge_label_zh(edge)),
                        );
                    }
                }
            }
            if let Some(allow) = allow_agent {
                st.allow_agent = allow;
                st.config.allow_agent = allow;
                st.config.permission_policy.screenshot = allow;
                st.config.permission_policy.input = allow;
                st.config.permission_policy.file_read = allow;
                config_dirty = true;
                st.daemon_state.allow_agent.store(allow, Ordering::Relaxed);
                *st.daemon_state.permission_policy.write().await =
                    st.config.permission_policy.clone();
                if let Some(ref hub) = st.hub_client {
                    let _ = hub.send(HubCommand::SetAllowAgent { allow });
                }
                st.push_log(
                    if allow { "warn" } else { "info" },
                    if allow {
                        "已开启远端 AI 截屏与操控权限"
                    } else {
                        "已关闭远端 AI 截屏与操控权限"
                    },
                );
                st.push_toast(
                    if allow { "warn" } else { "info" },
                    if allow { "已允许远端自动化操控" } else { "已关闭远端自动化操控" },
                    if allow {
                        "已连接的设备及本机 MCP / CLI 现可请求截屏与输入，双击 Esc 可随时收回焦点。"
                    } else {
                        "远端截屏与键鼠自动化请求将被拒绝，普通键鼠跨屏不受影响。"
                    },
                    None,
                );
            }
            if let Some(dwell_ms) = edge_dwell_ms {
                st.edge_dwell_ms = dwell_ms;
                st.config.edge_dwell_ms = dwell_ms;
                config_dirty = true;
                if let Some(ref hub) = st.hub_client {
                    let _ = hub.send(HubCommand::SetEdgeDwellMs { dwell_ms });
                }
                let label = if dwell_ms == 0 {
                    "丝滑直跨（无停顿）".to_owned()
                } else {
                    format!("轻度防误触阻尼（{dwell_ms}ms）")
                };
                st.push_log("info", &format!("跨屏边缘手感已切换为：{label}"));
            }
            if let Some(auto) = auto_listen {
                st.config.auto_listen = auto;
                config_dirty = true;
                st.push_log(
                    "info",
                    if auto {
                        "已开启「启动后自动监听」"
                    } else {
                        "已关闭「启动后自动监听」"
                    },
                );
            }
            if let Some(min_tray) = minimize_to_tray {
                st.config.minimize_to_tray = min_tray;
                config_dirty = true;
                st.push_log(
                    "info",
                    if min_tray {
                        "关闭窗口将隐藏至菜单栏/托盘继续运行"
                    } else {
                        "关闭窗口将直接退出 Unbezel"
                    },
                );
            }
            if let Some(th) = theme
                && matches!(th.as_str(), "auto" | "light" | "dark")
                && st.config.theme != th
            {
                st.config.theme = th;
                config_dirty = true;
            }
            let saved = !config_dirty || st.persist_config();
            if let Some(name) = updated_device_name {
                st.push_log("info", &format!("本机设备名称已更新为 `{name}`"));
                if saved {
                    st.push_toast("ok", "已保存本机名称", &format!("当前标识：{name}"), None);
                }
            }
            st.push_state();
        }
        UiCommand::SetFileTarget { device_id } => {
            if st
                .connected_peers
                .iter()
                .any(|p| p.device.id.as_str() == device_id)
            {
                st.file_target_device_id = Some(device_id);
                st.push_state();
            }
        }
        UiCommand::UpdateDevicePosition {
            device_id,
            origin_x_mm,
            origin_y_mm,
        } => {
            if layout_position_overlaps(st, &device_id, origin_x_mm, origin_y_mm) {
                st.push_toast("warn", "屏幕位置重叠", "拖动目标与其他屏幕重叠，已保持原位置。", None);
                st.push_state();
                return;
            }
            // Persist saved_layouts only in HubNotification::LayoutChanged after hub accepts it.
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
                st.push_log(
                    "ok",
                    &format!("已将 `{device_id}` 吸附至本机 {} 侧", edge_label_zh(parsed)),
                );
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
                    .unwrap_or_else(|| "请先完成辅助功能 / 无障碍权限授权".to_owned());
                st.push_log("error", &format!("无法启动监听：{err}"));
                st.push_toast("error", "无法启动监听", &err, Some("perms"));
                st.push_state();
                return;
            }
            if st.listening {
                st.push_log("info", "监听已在运行中，可直接接入多台设备");
                return;
            }

            let (stop_tx, stop_rx) = watch::channel(false);
            let local_dev = st.local_device.clone();
            let identity = st.identity.clone();
            let tx = st.internal_tx.clone();
            let bind_port = port.unwrap_or(0);
            let session_gen = st.session_gen;

            st.listening = true;
            st.push_state();

            let join = tokio::spawn(run_multi_peer_listener(
                session_gen,
                local_dev,
                identity,
                st.trust_store.clone(),
                bind_port,
                stop_rx,
                tx,
            ));
            st.listener = Some(ListenerHandle { stop_tx, join });
        }
        UiCommand::StopListen => {
            st.stop_listener().await;
            st.push_log("info", "已停止监听（已连接设备保持在线）");
            st.push_toast("info", "已停止对外监听", "当前已连接的设备不受影响，仍可继续使用。", None);
            st.push_state();
        }
        UiCommand::ConnectPeer {
            target,
            expected_fingerprint,
            remember_trust,
        } => {
            spawn_outbound_connect(st, &target, expected_fingerprint, remember_trust, None).await;
        }
        UiCommand::DisconnectPeer { device_id } => {
            st.reconnect_targets.remove(&device_id);
            if let Some(ref hub) = st.hub_client {
                let _ = hub.send(HubCommand::RemovePeer {
                    device_id: DeviceId::new(device_id.as_str()),
                });
                st.push_log("info", &format!("正在断开 `{device_id}`..."));
            }
        }
        UiCommand::ApprovePendingInbound {
            pending_id,
            remember,
            relation,
        } => {
            if let Some(pos) = st
                .pending_inbound
                .iter()
                .position(|p| p.pending_id == pending_id)
            {
                let pending = st.pending_inbound.remove(pos);
                let circles = st.config.circle_ids();
                if remember {
                    st.config.upsert_peer_profile(
                        &pending.fingerprint,
                        &pending.device_id,
                        relation,
                        Some(pending.owner_label.clone()),
                        Some(pending.space_fp.clone()),
                        &circles,
                    );
                    st.trust_store.trust_code(&pending.fingerprint);
                    let saved = st.persist_config();
                    if saved {
                        st.push_log(
                            "ok",
                            &format!(
                                "已允许并信任设备 `{}`（配对码 {}，关系={}）",
                                pending.device_id,
                                pending.fingerprint,
                                relation.as_str()
                            ),
                        );
                    }
                } else {
                    // Apply requested relation for this session even without persisting trust.
                    let mut policy = PeerAccessPolicy::for_relation(relation);
                    policy.circle_ids = circles;
                    if let Some(ref hub) = st.hub_client {
                        let _ = hub.set_peer_policy(
                            DeviceId::new(pending.device_id.as_str()),
                            policy,
                        );
                    }
                    st.push_log(
                        "ok",
                        &format!(
                            "已允许设备 `{}` 本次接入（配对码 {}，关系={}）",
                            pending.device_id,
                            pending.fingerprint,
                            relation.as_str()
                        ),
                    );
                }
                st.activate_peer_session(pending.session);
                st.push_state();
            }
        }
        UiCommand::RejectPendingInbound { pending_id } => {
            if let Some(pos) = st
                .pending_inbound
                .iter()
                .position(|p| p.pending_id == pending_id)
            {
                let pending = st.pending_inbound.remove(pos);
                pending.session.close("rejected by local user");
                st.push_log(
                    "warn",
                    &format!(
                        "已拒绝未知设备 `{}`（配对码 {}）的接入请求",
                        pending.device_id, pending.fingerprint
                    ),
                );
                st.push_toast(
                    "info",
                    "已拒绝接入请求",
                    &format!("已断开来自 {} 的连接。", pending.device_id),
                    None,
                );
                st.push_state();
            }
        }
        UiCommand::TrustPeer {
            fingerprint,
            device_id,
        } => {
            let clean_fp = fingerprint.trim().to_ascii_uppercase();
            if !clean_fp.is_empty() {
                let (inferred_rel, owner, space_fp) =
                    st.infer_relation_for_peer(&device_id, &clean_fp);
                let circles = st.config.circle_ids();
                st.config.upsert_peer_profile(
                    &clean_fp,
                    &device_id,
                    inferred_rel,
                    Some(owner),
                    Some(space_fp),
                    &circles,
                );
                st.trust_store.trust_code(&clean_fp);
                let saved = st.persist_config();
                st.push_log("ok", &format!("已信任设备 `{device_id}`（配对码 {clean_fp}）"));
                if saved {
                    st.push_toast("ok", "已记住信任设备", &format!("{device_id}（{clean_fp}）"), None);
                }
                while let Some(pos) = st
                    .pending_inbound
                    .iter()
                    .position(|p| p.fingerprint.eq_ignore_ascii_case(&clean_fp))
                {
                    let pending = st.pending_inbound.remove(pos);
                    st.activate_peer_session(pending.session);
                }
                st.sync_hub_profile_and_policies();
                st.push_state();
            }
        }
        UiCommand::SetPeerRelation {
            fingerprint,
            device_id,
            relation,
        } => {
            let clean_fp = fingerprint.trim().to_ascii_uppercase();
            if !clean_fp.is_empty() {
                let circles = st.config.circle_ids();
                let profile = st.config.upsert_peer_profile(
                    &clean_fp,
                    &device_id,
                    relation,
                    None,
                    None,
                    &circles,
                );
                st.trust_store.trust_code(&clean_fp);
                let _ = st.persist_config();
                if let Some(ref hub) = st.hub_client {
                    let matched_ids: Vec<String> = st
                        .peer_fingerprints
                        .iter()
                        .filter(|(_, fp)| fp.eq_ignore_ascii_case(&clean_fp))
                        .map(|(id, _)| id.clone())
                        .collect();
                    for id in matched_ids {
                        let _ = hub.set_peer_policy(DeviceId::new(id.as_str()), profile.policy.clone());
                    }
                }
                st.push_log(
                    "ok",
                    &format!("已将设备 `{device_id}` 设为「{}」", relation.as_str()),
                );
                st.push_toast(
                    "ok",
                    "设备关系已更新",
                    &format!("{device_id} 已即时应用新的隔离与跨屏规则。"),
                    None,
                );
                st.push_state();
            }
        }
        UiCommand::SetLocalProfile {
            owner_label,
            device_mode,
        } => {
            if let Some(label) = owner_label {
                let clean = label.trim().to_owned();
                if !clean.is_empty() {
                    st.config.owner_label.clone_from(&clean);
                    st.space_identity.owner_label = clean;
                }
            }
            if let Some(mode) = device_mode {
                st.config.device_mode = mode;
                st.space_identity.device_mode = mode;
            }
            let _ = st.space_identity.save_to_file(&default_space_path());
            let _ = st.persist_config();
            st.sync_hub_profile_and_policies();
            st.refresh_discovery_advertisement();
            st.push_log(
                "ok",
                &format!(
                    "已更新本机空间档案：归属={}，模式={}",
                    st.config.owner_label,
                    st.config.device_mode.as_str()
                ),
            );
            st.push_toast(
                "ok",
                "本机空间设置已生效",
                &format!(
                    "当前模式：{}（归属：{}）",
                    if st.config.device_mode == DeviceMode::Shared {
                        "共享设备（剪贴板已隔离，支持排队跨屏）"
                    } else {
                        "个人设备"
                    },
                    st.config.owner_label
                ),
                None,
            );
            st.push_state();
        }
        UiCommand::JoinSpaceByCode { code } => match SpaceInvite::decode_code(&code) {
            Ok(invite) => {
                st.space_identity.space_fp.clone_from(&invite.space_fp);
                if !invite.owner_label.trim().is_empty() {
                    st.space_identity.owner_label.clone_from(&invite.owner_label);
                    st.config.owner_label.clone_from(&invite.owner_label);
                }
                st.space_identity.device_mode = DeviceMode::Personal;
                st.config.device_mode = DeviceMode::Personal;
                let _ = st.space_identity.save_to_file(&default_space_path());

                let circles = st.config.circle_ids();
                if !invite.inviter_fingerprint.trim().is_empty() {
                    st.config.upsert_peer_profile(
                        &invite.inviter_fingerprint,
                        &invite.inviter_device_id,
                        PeerRelation::Personal,
                        Some(invite.owner_label.clone()),
                        Some(invite.space_fp.clone()),
                        &circles,
                    );
                    st.trust_store.trust_code(&invite.inviter_fingerprint);
                }
                let _ = st.persist_config();
                st.sync_hub_profile_and_policies();
                st.refresh_discovery_advertisement();
                st.push_log(
                    "ok",
                    &format!(
                        "已加入个人空间「{}」（{}）",
                        st.config.owner_label, st.space_identity.space_fp
                    ),
                );
                st.push_toast(
                    "ok",
                    "已加入我的空间",
                    &format!(
                        "本机已与「{}」同属一个个人空间，跨屏和剪贴板自动互通。",
                        st.config.owner_label
                    ),
                    None,
                );
                if let Some(addr) = invite.inviter_addr.filter(|a| !a.trim().is_empty()) {
                    spawn_outbound_connect(
                        st,
                        &addr,
                        Some(invite.inviter_fingerprint),
                        true,
                        None,
                    )
                    .await;
                }
                st.push_state();
            }
            Err(e) => {
                st.push_toast("error", "空间加入码无效", &e.to_string(), None);
            }
        },
        UiCommand::CreateCircle { name, preset } => {
            match CircleMembership::create(name, preset, None) {
                Ok(circle) => {
                    let label = circle.name.clone();
                    let cid = circle.circle_id.clone();
                    st.config.circles.push(circle);
                    let all_cids = st.config.circle_ids();
                    for profile in st.config.peer_profiles.values_mut() {
                        if !profile.policy.circle_ids.iter().any(|c| c == &cid) {
                            profile.policy.circle_ids.push(cid.clone());
                        }
                    }
                    let _ = all_cids;
                    let _ = st.persist_config();
                    st.sync_hub_profile_and_policies();
                    st.refresh_discovery_advertisement();
                    st.push_log("ok", &format!("已创建共享圈「{label}」（{cid}）"));
                    st.push_toast(
                        "ok",
                        "共享圈已创建",
                        &format!("「{label}」已就绪，复制邀请码发给家人或团队成员即可加入。"),
                        None,
                    );
                    st.push_state();
                }
                Err(e) => {
                    st.push_toast("error", "创建共享圈失败", &e.to_string(), None);
                }
            }
        }
        UiCommand::JoinCircleByCode {
            code,
            as_shared_device,
        } => match CircleInvite::decode_code(&code) {
            Ok(invite) => {
                if !st
                    .config
                    .circles
                    .iter()
                    .any(|c| c.circle_id == invite.circle_id)
                {
                    st.config.circles.push(CircleMembership {
                        circle_id: invite.circle_id.clone(),
                        name: invite.name.clone(),
                        preset: invite.preset,
                        created_at_ms: now_epoch_ms(),
                        expires_at_ms: invite.expires_at_ms,
                    });
                }
                if as_shared_device {
                    st.config.device_mode = DeviceMode::Shared;
                    st.space_identity.device_mode = DeviceMode::Shared;
                    let _ = st.space_identity.save_to_file(&default_space_path());
                }
                if !invite.inviter_fingerprint.trim().is_empty() {
                    // When joining as a Shared Device, the inviter is allowed to cross in (SharedDevice policy);
                    // when joining as a person's own device, the inviter is a CircleMember (Pocket + Table only).
                    let inviter_rel = if as_shared_device {
                        PeerRelation::SharedDevice
                    } else {
                        PeerRelation::CircleMember
                    };
                    st.config.upsert_peer_profile(
                        &invite.inviter_fingerprint,
                        &invite.inviter_device_id,
                        inviter_rel,
                        Some(invite.inviter_owner.clone()),
                        None,
                        std::slice::from_ref(&invite.circle_id),
                    );
                    st.trust_store.trust_code(&invite.inviter_fingerprint);
                }
                for profile in st.config.peer_profiles.values_mut() {
                    if !profile
                        .policy
                        .circle_ids
                        .iter()
                        .any(|c| c == &invite.circle_id)
                    {
                        profile.policy.circle_ids.push(invite.circle_id.clone());
                    }
                }
                let _ = st.persist_config();
                st.sync_hub_profile_and_policies();
                st.refresh_discovery_advertisement();
                st.push_log(
                    "ok",
                    &format!(
                        "已加入共享圈「{}」（{}，模式={}）",
                        invite.name,
                        invite.circle_id,
                        if as_shared_device { "共享设备" } else { "成员设备" }
                    ),
                );
                st.push_toast(
                    "ok",
                    "已加入共享圈",
                    &format!(
                        "已加入「{}」，剪贴板默认完全隔离，共享茶几已连通。",
                        invite.name
                    ),
                    Some("share"),
                );
                if let Some(addr) = invite.inviter_addr.filter(|a| !a.trim().is_empty()) {
                    spawn_outbound_connect(
                        st,
                        &addr,
                        Some(invite.inviter_fingerprint),
                        true,
                        None,
                    )
                    .await;
                }
                st.push_state();
            }
            Err(e) => {
                st.push_toast("error", "共享圈邀请码无效", &e.to_string(), None);
            }
        },
        UiCommand::LeaveCircle { circle_id } => {
            st.config.circles.retain(|c| c.circle_id != circle_id);
            st.config
                .local_table_items
                .retain(|t| t.item.circle_id != circle_id);
            st.shared_table_items
                .retain(|t| t.circle_id != circle_id);
            for profile in st.config.peer_profiles.values_mut() {
                profile.policy.circle_ids.retain(|c| c != &circle_id);
            }
            let _ = st.persist_config();
            st.sync_hub_profile_and_policies();
            st.refresh_discovery_advertisement();
            st.push_log("info", &format!("已退出共享圈 {circle_id}"));
            st.push_state();
        }
        UiCommand::ReleaseControlLease => {
            if let Some(ref hub) = st.hub_client {
                let _ = hub.release_control_lease();
            }
            st.push_log("info", "已释放当前远端键鼠占用租约");
        }
        UiCommand::PublishTableFiles {
            circle_id,
            paths,
            note,
        } => {
            let path_bufs: Vec<PathBuf> = paths
                .into_iter()
                .map(|p| PathBuf::from(p.trim()))
                .filter(|p| !p.as_os_str().is_empty())
                .collect();
            publish_table_paths_async(st, circle_id, path_bufs, note);
        }
        UiCommand::PickTableFiles {
            circle_id,
            note,
            pick_folder,
        } => {
            let tx = st.internal_tx.clone();
            tokio::task::spawn_blocking(move || {
                let picked = if pick_folder {
                    rfd::FileDialog::new()
                        .set_title("选择要放到共享茶几的文件夹")
                        .pick_folders()
                } else {
                    rfd::FileDialog::new()
                        .set_title("选择要放到共享茶几的文件")
                        .pick_files()
                };
                if let Some(paths) = picked
                    && !paths.is_empty()
                {
                    let _ = tx.send(InternalEvent::TableFilesPicked {
                        circle_id,
                        note,
                        paths,
                    });
                }
            });
        }
        UiCommand::PublishTableText {
            circle_id,
            text,
            note,
        } => {
            let Some(ref hub) = st.hub_client else {
                st.push_toast("warn", "引擎尚未就绪", "请先完成系统权限授权。", Some("perms"));
                return;
            };
            let hub = hub.clone();
            let tx = st.internal_tx.clone();
            tokio::spawn(async move {
                let result = hub
                    .publish_table_text(circle_id, text, note, Some(24 * 60 * 60 * 1000))
                    .await;
                let _ = tx.send(InternalEvent::TablePublishFinished {
                    paths: Vec::new(),
                    result,
                });
            });
        }
        UiCommand::TakeTableItem {
            circle_id,
            payload_id,
            from,
        } => {
            let Some(ref hub) = st.hub_client else {
                st.push_toast("warn", "引擎尚未就绪", "请先完成系统权限授权。", Some("perms"));
                return;
            };
            let _ = hub.take_table_item(circle_id, PayloadId(payload_id), DeviceId::new(from.as_str()));
            st.push_log("info", &format!("正在从共享茶几取回文件副本 #{payload_id}（来源：{from}）..."));
            st.push_toast("info", "正在从茶几拿取文件", "文件将经加密高速通道保存到本机收件箱，不影响其他成员拿取。", None);
        }
        UiCommand::RemoveTableItem {
            circle_id,
            payload_id,
        } => {
            st.config
                .local_table_items
                .retain(|t| t.item.id != PayloadId(payload_id));
            st.shared_table_items
                .retain(|t| !(t.circle_id == circle_id && t.id == PayloadId(payload_id)));
            let _ = st.persist_config();
            if let Some(ref hub) = st.hub_client {
                let _ = hub.remove_table_item(circle_id, PayloadId(payload_id));
            }
            st.push_log("info", &format!("已从共享茶几撤回项目 #{payload_id}"));
            st.push_state();
        }
        UiCommand::DismissVersionMismatch { peer_id } => {
            st.version_mismatches.retain(|m| m.peer_id != peer_id);
            st.push_state();
        }
        UiCommand::RevokeTrustedPeer { fingerprint } => {
            let clean_fp = fingerprint.trim().to_ascii_uppercase();
            if !clean_fp.is_empty() {
                let removed_name = st
                    .config
                    .trusted_fingerprints
                    .remove(&clean_fp)
                    .or_else(|| st.config.trusted_fingerprints.remove(fingerprint.trim()));
                st.config.peer_profiles.remove(&clean_fp);
                if !st
                    .config
                    .revoked_fingerprints
                    .iter()
                    .any(|f| f.eq_ignore_ascii_case(&clean_fp))
                {
                    st.config.revoked_fingerprints.push(clean_fp.clone());
                }
                st.trust_store.revoke_code(&clean_fp);

                // Disconnect any active peer currently using this revoked fingerprint and stop
                // any auto-reconnect targeting it.
                let victims: Vec<String> = st
                    .peer_fingerprints
                    .iter()
                    .filter(|(_, fp)| fp.eq_ignore_ascii_case(&clean_fp))
                    .map(|(id, _)| id.clone())
                    .collect();
                st.reconnect_targets.retain(|id, t| {
                    !victims.contains(id)
                        && !t
                            .expected_fingerprint
                            .as_deref()
                            .is_some_and(|fp| fp.eq_ignore_ascii_case(&clean_fp))
                });
                if let Some(ref hub) = st.hub_client {
                    for dev_id in &victims {
                        let _ = hub.send(HubCommand::RemovePeer {
                            device_id: DeviceId::new(dev_id.as_str()),
                        });
                    }
                }
                let saved = st.persist_config();
                let label = removed_name
                    .or_else(|| victims.first().cloned())
                    .unwrap_or_else(|| clean_fp.clone());
                st.push_log(
                    "warn",
                    &format!("已撤销对 `{label}`（{clean_fp}）的信任并断开旧授权连接"),
                );
                if saved {
                    st.push_toast(
                        "info",
                        "已撤销设备信任",
                        &format!("{label} 已断开，重新信任前无法再次接入。"),
                        None,
                    );
                }
                st.push_state();
            }
        }
        UiCommand::SetPermissionPolicy { policy } => {
            let any_agent = policy.screenshot
                || policy.input
                || policy.file_read
                || policy.file_write
                || policy.command_exec;
            st.allow_agent = any_agent;
            st.config.allow_agent = any_agent;
            st.config.permission_policy = policy.clone();
            st.daemon_state.allow_agent.store(any_agent, Ordering::Relaxed);
            *st.daemon_state.permission_policy.write().await = policy.clone();
            if let Some(ref hub) = st.hub_client {
                let _ = hub.send(HubCommand::SetPermissionPolicy { policy });
            }
            let _ = st.persist_config();
            st.push_log("info", "已更新分项能力授权策略");
            st.push_state();
        }
        UiCommand::SetRequireTrustedPairing { require } => {
            st.config.require_trusted_pairing = require;
            st.trust_store.set_mode(if require {
                TrustMode::PinnedOnly
            } else {
                TrustMode::AllowPairingTofu
            });
            let _ = st.persist_config();
            st.push_log(
                "info",
                if require {
                    "已开启严格已配对模式（未信任设备在 TLS 握手层直接拦截）"
                } else {
                    "已切换为标准配对模式（未知设备接入需顶部横幅人工核对）"
                },
            );
            st.push_state();
        }
        UiCommand::RevokeCaller { caller_id } => {
            st.daemon_state.audit.revoke_caller(&caller_id);
            st.config.revoked_callers = st.daemon_state.audit.revoked_caller_ids();
            let _ = st.persist_config();
            st.push_log("warn", &format!("已撤销调用端 `{caller_id}` 的自动化授权"));
            st.push_state();
        }
        UiCommand::RestoreCaller { caller_id } => {
            st.daemon_state.audit.restore_caller(&caller_id);
            st.config.revoked_callers = st.daemon_state.audit.revoked_caller_ids();
            let _ = st.persist_config();
            st.push_log("ok", &format!("已恢复调用端 `{caller_id}` 的自动化授权"));
            st.push_state();
        }
        UiCommand::ExecRemoteCommand {
            target,
            command,
            cwd,
        } => {
            let trimmed_cmd = command.trim().to_owned();
            if trimmed_cmd.is_empty() {
                return;
            }
            let proxy = st.proxy.clone();
            let hub_opt = st.hub_client.clone();
            let daemon_state = Arc::clone(&st.daemon_state);
            let target_trimmed = target.trim().to_owned();
            let caller = CallerIdentity {
                caller_id: "ui:desktop".to_owned(),
                kind: CallerKind::HumanUi,
                label: Some("Unbezel Desktop".to_owned()),
            };
            tokio::spawn(async move {
                let res = if let Some(ssh_host) = strip_ssh_prefix(&target_trimmed) {
                    Ok(run_ssh_command(0, ssh_host, &trimmed_cmd, cwd.as_deref(), 30_000, None).await)
                } else if let Some(hub) = hub_opt {
                    hub.exec_remote_command(
                        DeviceId::new(target_trimmed.as_str()),
                        RemoteCommandRequest {
                            request_id: 0,
                            command: trimmed_cmd,
                            args: Vec::new(),
                            cwd,
                            timeout_ms: 30_000,
                            use_shell: true,
                        },
                    )
                    .await
                } else {
                    Err("当前未连接目标设备".to_owned())
                };
                match res {
                    Ok(out) => {
                        daemon_state.audit.record_activity(
                            &caller,
                            &out.target_device,
                            "exec_command",
                            Some(out.execution_account.clone()),
                            &out.transport,
                            out.outcome == CommandOutcome::Completed && out.exit_code == Some(0),
                            out.denial_reason,
                            format!(
                                "outcome={:?} exit_code={:?} duration_ms={}",
                                out.outcome, out.exit_code, out.duration_ms
                            ),
                        );
                        if let Ok(val) = serde_json::to_value(&out) {
                            let msg = json!({ "type": "command_result", "data": val }).to_string();
                            let _ = proxy.send_event(UiPushEvent::Json(msg));
                        }
                    }
                    Err(e) => {
                        daemon_state.audit.record_activity(
                            &caller,
                            &target_trimmed,
                            "exec_command",
                            None,
                            "quic",
                            false,
                            None,
                            "dispatch failed",
                        );
                        let msg = json!({
                            "type": "command_result",
                            "data": {
                                "target_device": target_trimmed,
                                "transport": "quic",
                                "execution_account": "-",
                                "outcome": "failed_to_start",
                                "exit_code": null,
                                "stdout": "",
                                "stderr": "",
                                "duration_ms": 0,
                                "error": e,
                            }
                        })
                        .to_string();
                        let _ = proxy.send_event(UiPushEvent::Json(msg));
                    }
                }
            });
        }
        UiCommand::StopSession => {
            st.stop_listener().await;
            st.disconnect_all_peers();
            st.push_log("info", "已停止监听并断开所有跨屏会话");
            st.push_toast("info", "已断开全部连接", "所有设备会话和监听均已停止。", None);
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
            st.push_toast("ok", "焦点已收回本机", "已释放所有远端按键。平时可随时双击 Esc 快速收回。", None);
        }
        UiCommand::CaptureScreen {
            target,
            max_width,
            request_id,
        } => {
            handle_capture_screen(st, &target, max_width, request_id).await;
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
            exec_ui_agent_action(
                st,
                &target,
                action,
                &format!("点击 ({x_px:.0}, {y_px:.0})"),
            )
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
                    st.push_toast(
                        "ok",
                        "已读取远端剪贴板",
                        &format!("来自 {target}（{} 字符）", text.chars().count()),
                        None,
                    );
                }
                Ok(resp) => {
                    let err = resp.error.unwrap_or_else(|| "对端未授权或无文本内容".to_owned());
                    st.push_log("error", &format!("读取 {target} 剪贴板失败: {err}"));
                    st.push_toast("error", "读取剪贴板失败", &err, None);
                }
                Err(e) => {
                    st.push_log("error", &format!("读取 {target} 剪贴板失败: {e}"));
                    st.push_toast("error", "读取剪贴板失败", &e, None);
                }
            }
        }
        UiCommand::ClipboardWrite { target, text } => {
            let action = AgentAction::ClipboardWrite {
                mime_type: "text/plain".to_owned(),
                bytes: text.into_bytes(),
            };
            exec_ui_agent_action(st, &target, action, "写入剪贴板").await;
        }
        UiCommand::PublishLocalClipboard => {
            if let Some(ref hub) = st.hub_client {
                let _ = hub.send(HubCommand::PublishLocalClipboardNow);
                st.push_log("info", "已向已连接设备广播本机剪贴板");
                st.push_toast("ok", "已同步本机剪贴板", "对端设备现可直接粘贴或拉取最新内容。", None);
            } else {
                st.push_toast("warn", "引擎尚未就绪", "请先完成系统权限授权。", Some("perms"));
            }
        }
        UiCommand::PasteRemoteClipboard => {
            if let Some(ref hub) = st.hub_client {
                let _ = hub.send(HubCommand::RequestRemoteClipboardPaste {
                    mime_type: "text/plain".to_owned(),
                });
                st.push_log("info", "正在拉取远端剪贴板内容...");
            } else {
                st.push_log("warn", "桌面引擎尚未就绪");
                st.push_toast("warn", "引擎尚未就绪", "请先完成系统权限授权。", Some("perms"));
            }
        }
        UiCommand::SendFiles {
            target_device_id,
            edge,
            paths,
        } => {
            let path_bufs: Vec<PathBuf> = paths
                .into_iter()
                .filter(|p| !p.trim().is_empty())
                .map(PathBuf::from)
                .collect();
            let pinned = resolve_pinned_file_target(st, target_device_id.as_deref());
            send_files_to_pinned_peer(st, pinned, edge.as_deref(), path_bufs);
        }
        UiCommand::PickAndSendFiles {
            target_device_id,
            edge,
        } => {
            let Some(pinned_target) = resolve_pinned_file_target(st, target_device_id.as_deref()) else {
                st.push_toast("warn", "尚未连接任何设备", "请先连接一台远端设备后再发送文件。", Some("desk"));
                return;
            };
            let tx = st.internal_tx.clone();
            tokio::spawn(async move {
                let picked = rfd::AsyncFileDialog::new()
                    .set_title("选择要发送到远端设备的文件")
                    .pick_files()
                    .await;
                if let Some(handles) = picked {
                    let paths: Vec<PathBuf> = handles
                        .into_iter()
                        .map(|h| h.path().to_path_buf())
                        .collect();
                    if !paths.is_empty() {
                        let _ = tx.send(InternalEvent::FilesPicked {
                            pinned_target: Some(pinned_target),
                            edge,
                            paths,
                        });
                    }
                }
            });
        }
        UiCommand::TakeShelfItem { payload_id, from } => {
            let Some(ref hub) = st.hub_client else {
                st.push_toast("warn", "引擎尚未就绪", "请先完成系统权限授权。", Some("perms"));
                return;
            };
            if st
                .parked_shelf
                .iter()
                .find(|i| i.id == payload_id)
                .is_some_and(|i| i.status == "expired")
            {
                st.push_toast("warn", "该传输任务已失效", "发送方此前已断开，请让对方重新发送。", Some("share"));
                return;
            }
            let source_peer = from
                .filter(|s| !s.trim().is_empty())
                .or_else(|| {
                    st.parked_shelf
                        .iter()
                        .find(|item| item.id == payload_id)
                        .map(|item| item.source.clone())
                });
            let source_connected = source_peer.as_deref().is_some_and(|src| {
                st.connected_peers.iter().any(|p| p.device.id.as_str() == src)
            });
            if !source_connected {
                if let Some(item) = st.parked_shelf.iter_mut().find(|i| i.id == payload_id) {
                    "expired".clone_into(&mut item.status);
                    item.error = Some("发送方设备已断开，请在发送端重新发送".to_owned());
                    item.started_at_ms = None;
                }
                st.push_toast("error", "无法接收文件", "发送方设备已离线，请让对方重新发送。", Some("share"));
                st.push_state();
                return;
            }
            let from_id = source_peer.map(|s| DeviceId::new(s.as_str()));
            let _ = hub.send(HubCommand::TakeShelfItem {
                payload_id: PayloadId(payload_id),
                from: from_id,
            });
            if let Some(item) = st.parked_shelf.iter_mut().find(|i| i.id == payload_id) {
                "receiving".clone_into(&mut item.status);
                item.error = None;
                item.started_at_ms = Some(now_epoch_ms());
            }
            st.push_log("info", &format!("正在接收中转架文件 #{payload_id}..."));
            st.push_toast("info", "开始接收文件", "传输完成后将自动保存到收件箱并校验完整性。", None);
            st.push_state();
        }
        UiCommand::DismissParkedShelf { payload_id } => {
            st.parked_shelf.retain(|i| i.id != payload_id);
            st.push_state();
        }
        UiCommand::OpenInbox => {
            if let Err(e) = open_folder(&st.inbox_dir) {
                st.push_toast("error", "无法打开文件夹", &e.to_string(), None);
            }
        }
        UiCommand::RevealFile { id } => {
            let Some(entry) = st.shelf_files.iter().find(|f| f.id == id) else {
                st.push_toast("warn", "文件记录不存在", "未找到对应的已接收文件。", None);
                return;
            };
            let p = PathBuf::from(&entry.saved_path);
            if let Err(e) = reveal_file_in_os(&p) {
                st.push_toast("error", "无法定位文件", &e.to_string(), None);
            }
        }
        UiCommand::NotifyMinimizedToTray => {
            st.push_log("info", "Unbezel 已隐藏至菜单栏/系统托盘并在后台继续运行");
        }
        UiCommand::CheckForUpdates {
            manual,
            include_peers,
        } => {
            start_local_update_check(st, manual, false, None, None);
            if include_peers {
                trigger_all_personal_peers_update(st, true);
            }
        }
        UiCommand::StartLocalUpdate => {
            if let Some(release) = st.cached_release.clone() {
                start_local_download_and_install(st, release);
            } else {
                start_local_update_check(st, true, true, None, None);
            }
        }
        UiCommand::TriggerPeerUpdate { device_id } => {
            trigger_single_peer_update(st, &device_id, false);
        }
        UiCommand::StartSpaceUpdateAll => {
            trigger_space_update_all(st);
        }
        UiCommand::SkipUpdateVersion { version } => {
            let cleaned = version.trim().trim_start_matches(['v', 'V']).to_owned();
            st.config.skipped_update_version = if cleaned.is_empty() {
                None
            } else {
                Some(cleaned)
            };
            let _ = st.persist_config();
            st.push_state();
        }
        UiCommand::SetUpdatePrefs {
            auto_check_updates,
            allow_remote_update,
            update_manifest_url,
        } => {
            let mut dirty = false;
            if let Some(v) = auto_check_updates {
                st.config.auto_check_updates = v;
                dirty = true;
            }
            if let Some(v) = allow_remote_update {
                st.config.allow_remote_update = v;
                dirty = true;
            }
            if let Some(url) = update_manifest_url {
                let trimmed = url.trim().to_owned();
                if !trimmed.is_empty() && !updater::is_allowed_manifest_url(&trimmed) {
                    st.push_toast(
                        "error",
                        "更新清单地址无效",
                        "请填写有效的公网 https:// 更新清单地址，或留空使用默认 GitHub Releases。",
                        None,
                    );
                    return;
                }
                st.config.update_manifest_url = trimmed;
                dirty = true;
            }
            if dirty {
                let _ = st.persist_config();
                st.push_log("ok", "已保存自动更新偏好设置");
                st.push_state();
            }
        }
    }
}

fn layout_position_overlaps(st: &BackendState, moving_id: &str, x: f32, y: f32) -> bool {
    let Some(moving) = st
        .connected_peers
        .iter()
        .find(|p| p.device.id.as_str() == moving_id)
    else {
        return false;
    };
    let mw = moving.device.display.physical_width_mm.max(30.0);
    let mh = moving.device.display.physical_height_mm.max(30.0);
    let eps = 0.01_f32;
    let overlaps = |ax: f32, ay: f32, aw: f32, ah: f32| {
        (x + eps < ax + aw) && (x + mw - eps > ax) && (y + eps < ay + ah) && (y + mh - eps > ay)
    };
    let lw = st.local_device.display.physical_width_mm.max(30.0);
    let lh = st.local_device.display.physical_height_mm.max(30.0);
    if overlaps(0.0, 0.0, lw, lh) {
        return true;
    }
    st.connected_peers.iter().any(|other| {
        if other.device.id.as_str() == moving_id {
            return false;
        }
        let ow = other.device.display.physical_width_mm.max(30.0);
        let oh = other.device.display.physical_height_mm.max(30.0);
        overlaps(other.origin_x_mm, other.origin_y_mm, ow, oh)
    })
}

fn resolve_pinned_file_target(
    st: &BackendState,
    explicit_target: Option<&str>,
) -> Option<(String, String)> {
    let target_id = explicit_target
        .filter(|s| !s.trim().is_empty())
        .map(ToOwned::to_owned)
        .or_else(|| st.file_target_device_id.clone())
        .or_else(|| {
            st.connected_peers
                .first()
                .map(|p| p.device.id.as_str().to_owned())
        })?;
    if !st
        .connected_peers
        .iter()
        .any(|p| p.device.id.as_str() == target_id)
    {
        return None;
    }
    let fp = st.peer_fingerprints.get(&target_id)?.clone();
    Some((target_id, fp))
}

fn send_files_to_pinned_peer(
    st: &mut BackendState,
    pinned: Option<(String, String)>,
    edge_raw: Option<&str>,
    paths: Vec<PathBuf>,
) {
    if paths.is_empty() {
        return;
    }
    let Some((target_id, expected_fp)) = pinned else {
        st.push_toast("warn", "尚未连接设备", "请先连接至少一台设备后再发送文件。", Some("desk"));
        return;
    };
    let valid_files: Vec<PathBuf> = paths.into_iter().filter(|p| p.is_file()).collect();
    if valid_files.is_empty() {
        st.push_toast("warn", "暂不支持直接发送文件夹", "请选择单个或多个文件进行传输。", None);
        return;
    }
    let still_same_peer = st
        .connected_peers
        .iter()
        .any(|p| p.device.id.as_str() == target_id)
        && st
            .peer_fingerprints
            .get(&target_id)
            .is_some_and(|fp| fp == &expected_fp);
    if !still_same_peer {
        st.push_toast(
            "error",
            "接收设备状态已变化",
            &format!("目标设备「{target_id}」已断开或身份变化，本次发送已取消，请重新确认接收设备。"),
            Some("share"),
        );
        return;
    }
    let Some(hub) = st.hub_client.clone() else {
        st.push_toast("warn", "引擎尚未就绪", "请先完成系统权限授权。", Some("perms"));
        return;
    };

    let edge = edge_raw.map_or(st.peer_side, parse_edge);
    let first_name = valid_files[0]
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("文件")
        .to_owned();
    let tx = st.internal_tx.clone();
    let target_clone = target_id.clone();

    st.push_log("info", &format!("正在向「{target_id}」发送文件通知..."));
    tokio::spawn(async move {
        let result = hub
            .send_files_to_peer(DeviceId::new(target_clone.as_str()), edge, valid_files)
            .await;
        let _ = tx.send(InternalEvent::FilesSendFinished {
            target_id: target_clone,
            first_name,
            result,
        });
    });
}

fn publish_table_paths_async(
    st: &mut BackendState,
    circle_id: String,
    paths: Vec<PathBuf>,
    note: Option<String>,
) {
    if paths.is_empty() {
        st.push_toast("warn", "未选择文件", "请选择至少一个文件或文件夹放到共享茶几。", None);
        return;
    }
    let Some(ref hub) = st.hub_client else {
        st.push_toast("warn", "引擎尚未就绪", "请先完成系统权限授权。", Some("perms"));
        return;
    };
    let hub = hub.clone();
    let tx = st.internal_tx.clone();
    let paths_for_persist = paths.clone();
    tokio::spawn(async move {
        let result = hub
            .publish_table_files(circle_id, paths, note, Some(24 * 60 * 60 * 1000))
            .await;
        let _ = tx.send(InternalEvent::TablePublishFinished {
            paths: paths_for_persist,
            result,
        });
    });
}

#[allow(clippy::too_many_lines)]
async fn spawn_outbound_connect(
    st: &mut BackendState,
    target: &str,
    expected_fingerprint: Option<String>,
    remember_trust: bool,
    reply: Option<oneshot::Sender<Result<Value, String>>>,
) {
    if !st.platform_ready {
        st.try_init_platform().await;
    }
    if !st.platform_ready {
        let err = st
            .platform_error
            .clone()
            .unwrap_or_else(|| "请先完成辅助功能 / 无障碍权限授权".to_owned());
        st.push_log("error", &format!("无法连接：{err}"));
        st.push_toast("error", "无法发起连接", &err, Some("perms"));
        st.push_state();
        if let Some(tx) = reply {
            let _ = tx.send(Err(err));
        }
        return;
    }
    let is_pairing_uri = target.trim().to_ascii_lowercase().starts_with("unbezel://");
    let (normalized, uri_fp) = parse_target_uri(target);
    let effective_expected_fp = expected_fingerprint
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .or(uri_fp);

    if is_pairing_uri && effective_expected_fp.is_none() {
        let msg = "配对链接缺少有效的配对码（fp），已拒绝未校验连接；请重新扫描或手动输入 IP:端口".to_owned();
        st.push_log("error", &msg);
        st.push_toast("error", "配对链接缺少配对码", &msg, None);
        if let Some(tx) = reply {
            let _ = tx.send(Err(msg));
        }
        return;
    }
    if remember_trust && effective_expected_fp.is_none() {
        let msg = "缺少预期配对码，无法在未核对身份时直接记住信任设备".to_owned();
        st.push_log("error", &msg);
        st.push_toast("error", "无法信任未校验设备", &msg, None);
        if let Some(tx) = reply {
            let _ = tx.send(Err(msg));
        }
        return;
    }

    let addr: SocketAddr = match normalized.parse() {
        Ok(a) => a,
        Err(e) => {
            let msg = format!("地址 `{target}` 格式无效（示例：192.168.1.10:54466）：{e}");
            st.push_log("error", &msg);
            st.push_toast("error", "连接地址格式有误", &msg, None);
            if let Some(tx) = reply {
                let _ = tx.send(Err(msg));
            }
            return;
        }
    };

    let mut candidate_addrs = vec![addr];
    let addr_str = addr.to_string();
    for card in st.discovered.values() {
        let addr_match = card.addr == addr_str || card.addrs.iter().any(|a| a == &addr_str);
        let fp_match = effective_expected_fp.as_deref().is_some_and(|fp| {
            !card.fingerprint.is_empty() && card.fingerprint.eq_ignore_ascii_case(fp)
        });
        if addr_match || fp_match {
            for raw in &card.addrs {
                if let Ok(parsed) = raw.parse::<SocketAddr>()
                    && !candidate_addrs.contains(&parsed)
                {
                    candidate_addrs.push(parsed);
                }
            }
        }
    }

    let node = match st.ensure_client_node() {
        Ok(n) => n,
        Err(err) => {
            st.push_log("error", &err);
            st.push_toast("error", "无法发起连接", &err, Some("perms"));
            if let Some(tx) = reply {
                let _ = tx.send(Err(err));
            }
            return;
        }
    };
    let tx = st.internal_tx.clone();
    let session_gen = st.session_gen;

    st.connecting_count = st.connecting_count.saturating_add(1);
    if candidate_addrs.len() > 1 {
        st.push_log(
            "info",
            &format!(
                "正在连接新设备 {addr}（并行竞速 {} 个候选地址）...",
                candidate_addrs.len()
            ),
        );
    } else {
        st.push_log("info", &format!("正在连接新设备 {addr}..."));
    }
    st.push_state();

    tokio::spawn(async move {
        match timeout(Duration::from_secs(6), node.connect_best(&candidate_addrs)).await {
            Ok(Ok(session)) => {
                let _ = tx.send(InternalEvent::OutboundConnected {
                    session_gen,
                    session,
                    expected_fingerprint: effective_expected_fp,
                    remember_trust,
                    is_reconnect: false,
                    reconnect_device_id: None,
                    reply,
                });
            }
            Ok(Err(e)) => {
                let version_mismatch = match &e {
                    TransportError::VersionMismatch {
                        peer_id,
                        local_version,
                        remote_version,
                    } => Some((peer_id.clone(), *local_version, *remote_version)),
                    _ => None,
                };
                let error = if version_mismatch.is_some() {
                    e.to_string()
                } else {
                    format!("连接被拒绝或握手失败: {e}")
                };
                let _ = tx.send(InternalEvent::OutboundFailed {
                    session_gen,
                    target: addr,
                    error,
                    version_mismatch,
                    is_reconnect: false,
                    reconnect_device_id: None,
                    reply,
                });
            }
            Err(_) => {
                let _ = tx.send(InternalEvent::OutboundFailed {
                    session_gen,
                    target: addr,
                    error: "连接超时（6秒），请确认对端已开启监听且局域网/防火墙放行 UDP".to_owned(),
                    version_mismatch: None,
                    is_reconnect: false,
                    reconnect_device_id: None,
                    reply,
                });
            }
        }
    });
}

#[allow(clippy::too_many_lines)]
fn drive_auto_reconnect(st: &mut BackendState) {
    if !st.platform_ready || st.reconnect_targets.is_empty() {
        return;
    }
    let now = tokio::time::Instant::now();
    let due_ids: Vec<String> = st
        .reconnect_targets
        .iter()
        .filter(|(id, t)| {
            !t.in_flight
                && now >= t.next_retry_at
                && !st
                    .connected_peers
                    .iter()
                    .any(|p| p.device.id.as_str() == id.as_str())
        })
        .map(|(id, _)| id.clone())
        .collect();

    if due_ids.is_empty() {
        return;
    }
    let Ok(node) = st.ensure_client_node() else {
        return;
    };

    for dev_id in due_ids {
        let Some(target) = st.reconnect_targets.get_mut(&dev_id) else {
            continue;
        };
        // Pick up any fresher mDNS/UDP discovered addresses (Thunderbolt/LAN/Tailscale) before dialing.
        if let Some(card) = st.discovered.get(&dev_id) {
            let mut fresh: Vec<SocketAddr> = card
                .addrs
                .iter()
                .filter_map(|raw| raw.parse::<SocketAddr>().ok())
                .collect();
            if fresh.is_empty()
                && let Ok(single) = card.addr.parse::<SocketAddr>()
            {
                fresh.push(single);
            }
            if let Some(&primary) = fresh.first() {
                target.addr = primary;
                target.candidate_addrs = fresh;
            }
        }
        target.in_flight = true;
        target.attempt = target.attempt.saturating_add(1);
        let addr = target.addr;
        let mut dial_addrs = target.candidate_addrs.clone();
        if !dial_addrs.contains(&addr) {
            dial_addrs.insert(0, addr);
        }
        let expected_fingerprint = target.expected_fingerprint.clone();
        let remember_trust = target.remember_trust;
        let tx = st.internal_tx.clone();
        let session_gen = st.session_gen;
        let node_clone = node.clone();

        tokio::spawn(async move {
            match timeout(Duration::from_secs(6), node_clone.connect_best(&dial_addrs)).await {
                Ok(Ok(session)) => {
                    let _ = tx.send(InternalEvent::OutboundConnected {
                        session_gen,
                        session,
                        expected_fingerprint,
                        remember_trust,
                        is_reconnect: true,
                        reconnect_device_id: Some(dev_id),
                        reply: None,
                    });
                }
                Ok(Err(e)) => {
                    let version_mismatch = match &e {
                        TransportError::VersionMismatch {
                            peer_id,
                            local_version,
                            remote_version,
                        } => Some((peer_id.clone(), *local_version, *remote_version)),
                        _ => None,
                    };
                    let error = if version_mismatch.is_some() {
                        e.to_string()
                    } else {
                        format!("自动重连失败: {e}")
                    };
                    let _ = tx.send(InternalEvent::OutboundFailed {
                        session_gen,
                        target: addr,
                        error,
                        version_mismatch,
                        is_reconnect: true,
                        reconnect_device_id: Some(dev_id),
                        reply: None,
                    });
                }
                Err(_) => {
                    let _ = tx.send(InternalEvent::OutboundFailed {
                        session_gen,
                        target: addr,
                        error: "自动重连超时".to_owned(),
                        version_mismatch: None,
                        is_reconnect: true,
                        reconnect_device_id: Some(dev_id),
                        reply: None,
                    });
                }
            }
        });
    }
}

/// Parses both `ip:port` and `unbezel://ip:port?id=...&fp=XXXX-XXXX-XXXX` URIs.
fn parse_target_uri(raw: &str) -> (String, Option<String>) {
    let trimmed = raw.trim();
    if let Some(rest) = trimmed.strip_prefix("unbezel://") {
        let mut parts = rest.splitn(2, '?');
        let host_port = parts
            .next()
            .unwrap_or(rest)
            .split('/')
            .next()
            .unwrap_or(rest)
            .trim()
            .to_owned();
        let mut fp: Option<String> = None;
        if let Some(query) = parts.next() {
            for pair in query.split('&') {
                if let Some((k, v)) = pair.split_once('=')
                    && k.eq_ignore_ascii_case("fp")
                    && !v.trim().is_empty()
                {
                    fp = Some(percent_decode_ascii(v.trim()));
                }
            }
        }
        return (host_port, fp);
    }
    (trimmed.to_owned(), None)
}

fn percent_decode_ascii(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let Ok(hex) = std::str::from_utf8(&bytes[i + 1..i + 3])
            && let Ok(val) = u8::from_str_radix(hex, 16)
        {
            out.push(char::from(val));
            i += 3;
            continue;
        }
        out.push(char::from(bytes[i]));
        i += 1;
    }
    out
}

#[allow(clippy::too_many_lines)]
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
            spawn_outbound_connect(st, &target, None, false, Some(req.reply)).await;
        }
        IpcCommand::Disconnect { device_id } => {
            handle_ui_command(
                st,
                UiCommand::DisconnectPeer {
                    device_id: device_id.clone(),
                },
            )
            .await;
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
        IpcCommand::SetPolicy { policy } => {
            handle_ui_command(st, UiCommand::SetPermissionPolicy { policy }).await;
            let _ = req.reply.send(Ok(json!({ "ok": true })));
        }
        IpcCommand::RevokeCaller { caller_id } => {
            handle_ui_command(st, UiCommand::RevokeCaller { caller_id }).await;
            let _ = req.reply.send(Ok(json!({ "ok": true })));
        }
        IpcCommand::RestoreCaller { caller_id } => {
            handle_ui_command(st, UiCommand::RestoreCaller { caller_id }).await;
            let _ = req.reply.send(Ok(json!({ "ok": true })));
        }
        IpcCommand::TrustPeer {
            fingerprint,
            device_id,
        } => {
            let label = device_id.unwrap_or_else(|| fingerprint.clone());
            handle_ui_command(
                st,
                UiCommand::TrustPeer {
                    fingerprint: fingerprint.clone(),
                    device_id: label,
                },
            )
            .await;
            let _ = req
                .reply
                .send(Ok(json!({ "ok": true, "trusted": fingerprint })));
        }
        IpcCommand::RevokePeer { fingerprint } => {
            handle_ui_command(
                st,
                UiCommand::RevokeTrustedPeer {
                    fingerprint: fingerprint.clone(),
                },
            )
            .await;
            let _ = req
                .reply
                .send(Ok(json!({ "ok": true, "revoked": fingerprint })));
        }
        IpcCommand::Diagnostics => {
            let res = if let Some(ref hub) = st.hub_client {
                hub.diagnostics()
                    .await
                    .and_then(|snap| serde_json::to_value(snap).map_err(|e| e.to_string()))
            } else {
                serde_json::to_value(DiagnosticsSnapshot::idle(
                    st.local_device.id.as_str(),
                    st.connected_peers.len(),
                ))
                .map_err(|e| e.to_string())
            };
            let _ = req.reply.send(res);
        }
        _ => {
            let _ = req
                .reply
                .send(Err("unsupported app IPC command".to_owned()));
        }
    }
}

#[allow(clippy::too_many_lines)]
async fn handle_internal_event(st: &mut BackendState, ev: InternalEvent) {
    match ev {
        InternalEvent::ListenerReady {
            session_gen,
            listen_addr,
            bound_port,
        } => {
            if session_gen != st.session_gen {
                return;
            }
            st.listening = true;
            st.listen_port = bound_port;
            st.listen_addr = Some(listen_addr.clone());
            let disc_profile = st.discovery_profile();
            if let Some(ref mut disc) = st.discovery
                && let Err(e) = disc.advertise_with_profile(
                    &st.local_device,
                    st.identity.fingerprint(),
                    bound_port,
                    &disc_profile,
                )
            {
                st.push_log("warn", &format!("局域网广播注册失败（仍可手动直连）: {e}"));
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
                &format!("正在监听 {listen_addr}，附近设备现可发现并接入本机"),
            );
            st.push_toast(
                "ok",
                "监听已启动",
                &format!("地址 {listen_addr} · 附近设备可直接发现或扫码连接"),
                None,
            );
            st.push_state();
        }
        InternalEvent::ListenerStopped { session_gen, error } => {
            if session_gen != st.session_gen {
                return;
            }
            if let Some(ref mut disc) = st.discovery {
                disc.unadvertise();
            }
            st.listener = None;
            st.listening = false;
            st.listen_addr = None;
            let err_msg = error
                .clone()
                .unwrap_or_else(|| "listener stopped before ready".to_owned());
            for tx in st.pending_listen_replies.drain(..) {
                let _ = tx.send(Err(err_msg.clone()));
            }
            if let Some(e) = error {
                st.push_log("error", &e);
                st.push_toast("error", "监听异常停止", &e, Some("perms"));
            }
            st.push_state();
        }
        InternalEvent::SessionAccepted {
            session_gen,
            session,
        } => {
            if session_gen != st.session_gen || !st.listening {
                session.close("listener stopped");
                return;
            }
            let peer_id = session.remote_device().id.as_str().to_owned();
            let platform = session.remote_device().platform;
            let fp = session.remote_fingerprint().short_code();
            let remote_addr = session.remote_addr().to_string();

            let is_trusted_fp = st.config.trusted_fingerprints.contains_key(&fp);
            let prior_fp_for_same_id = st
                .config
                .trusted_fingerprints
                .iter()
                .find(|(known_fp, known_id)| {
                    *known_id == &peer_id && !known_fp.eq_ignore_ascii_case(&fp)
                })
                .map(|(known_fp, _)| known_fp.clone());

            if is_trusted_fp {
                st.activate_peer_session(session);
                st.push_state();
            } else {
                // Hold untrusted inbound sessions OUTSIDE DeskHubRuntime until user explicitly approves.
                let pending_id = format!("p{}", st.next_pending_id);
                st.next_pending_id = st.next_pending_id.saturating_add(1);
                if st.pending_inbound.len() >= 8 {
                    let evicted = st.pending_inbound.remove(0);
                    evicted.session.close("too many pending inbound peers");
                }
                let (suggested_relation, owner_label, space_fp) =
                    st.infer_relation_for_peer(&peer_id, &fp);
                st.pending_inbound.push(PendingInboundSession {
                    pending_id,
                    device_id: peer_id.clone(),
                    platform,
                    fingerprint: fp.clone(),
                    remote_addr,
                    received_at_ms: now_epoch_ms(),
                    owner_label,
                    space_fp,
                    suggested_relation,
                    session,
                });
                let _ = st.proxy.send_event(UiPushEvent::AttentionPendingInbound);
                if let Some(old_fp) = prior_fp_for_same_id {
                    st.push_log(
                        "error",
                        &format!(
                            "警告：同名设备「{peer_id}」身份指纹发生变化（旧={old_fp} -> 新={fp}），已拦截自动信任，需人工重新核对"
                        ),
                    );
                    st.push_toast(
                        "error",
                        &format!("同名设备「{peer_id}」指纹已变化"),
                        &format!("旧指纹 {old_fp}，新指纹 {fp}。已拒绝沿用历史授权，请确认后决定是否允许。"),
                        Some("desk"),
                    );
                } else {
                    st.push_log(
                        "warn",
                        &format!("收到未知设备「{peer_id}」（配对码 {fp}）的接入请求，等待人工确认"),
                    );
                    st.push_toast(
                        "warn",
                        &format!("新设备「{peer_id}」请求接入"),
                        &format!("配对码 {fp} · 尚未激活会话，请在顶部横幅核对后点击允许。"),
                        Some("desk"),
                    );
                }
                st.push_state();
            }
        }
        InternalEvent::OutboundConnected {
            session_gen,
            session,
            expected_fingerprint,
            remember_trust,
            is_reconnect,
            reconnect_device_id,
            reply,
        } => {
            if session_gen != st.session_gen {
                session.close("session stopped");
                if let Some(tx) = reply {
                    let _ = tx.send(Err("session stopped before connection completed".to_owned()));
                }
                return;
            }
            if !is_reconnect {
                st.connecting_count = st.connecting_count.saturating_sub(1);
            }
            let peer_info = session.remote_device().clone();
            let peer_id = peer_info.id.as_str().to_owned();
            // Respect explicit user DisconnectPeer / RevokeTrustedPeer that occurred while reconnect was in flight.
            if is_reconnect {
                let still_wanted = match reconnect_device_id.as_deref() {
                    Some(dev_id) => st.reconnect_targets.contains_key(dev_id),
                    None => st.reconnect_targets.contains_key(&peer_id),
                };
                if !still_wanted {
                    session.close("auto-reconnect cancelled by user");
                    return;
                }
            }
            let actual_fp = session.remote_fingerprint().short_code();
            let remote_addr = session.remote_addr();

            if let Some(ref expected) = expected_fingerprint
                && !expected.trim().eq_ignore_ascii_case(&actual_fp)
            {
                session.close("fingerprint mismatch");
                if is_reconnect {
                    if let Some(ref dev_id) = reconnect_device_id {
                        if peer_id == *dev_id {
                            // Same device ID presented a different cryptographic identity: stop auto-reconnect.
                            st.reconnect_targets.remove(dev_id);
                        } else if let Some(entry) = st.reconnect_targets.get_mut(dev_id) {
                            // Different device at the old IP (e.g. DHCP reassignment): clear in_flight and
                            // back off so mDNS/UDP rediscovery can recover the real peer's new address.
                            entry.in_flight = false;
                            entry.next_retry_at =
                                tokio::time::Instant::now() + entry.next_backoff();
                        }
                    } else {
                        st.reconnect_targets.remove(&peer_id);
                    }
                } else {
                    st.reconnect_targets.remove(&peer_id);
                }
                let err = format!(
                    "配对码校验失败：远端实际为 {actual_fp}，与预期 {} 不一致，已自动断开",
                    expected.trim()
                );
                st.push_log("error", &err);
                if !is_reconnect {
                    st.push_toast("error", "设备身份校验失败", &err, None);
                }
                if let Some(tx) = reply {
                    let _ = tx.send(Err(err));
                }
                st.push_state();
                return;
            }

            if remember_trust && expected_fingerprint.is_some() {
                st.config
                    .trusted_fingerprints
                    .insert(actual_fp.clone(), peer_id.clone());
                st.config
                    .revoked_fingerprints
                    .retain(|f| !f.eq_ignore_ascii_case(&actual_fp));
                st.trust_store.trust_code(&actual_fp);
                let _ = st.persist_config();
            }

            // Migrate key cleanly if the verified peer reconnected under a renamed device_id.
            if let Some(ref old_id) = reconnect_device_id
                && old_id != &peer_id
            {
                st.reconnect_targets.remove(old_id);
            }

            // Register/refresh supervised auto-reconnect target pinned to verified fingerprint.
            let mut candidate_addrs = vec![remote_addr];
            if let Some(card) = st.discovered.get(&peer_id) {
                for raw in &card.addrs {
                    if let Ok(parsed) = raw.parse::<SocketAddr>()
                        && !candidate_addrs.contains(&parsed)
                    {
                        candidate_addrs.push(parsed);
                    }
                }
            }
            st.reconnect_targets.insert(
                peer_id.clone(),
                ReconnectTarget {
                    device_id: peer_id,
                    addr: remote_addr,
                    candidate_addrs,
                    expected_fingerprint: Some(actual_fp),
                    remember_trust,
                    attempt: 0,
                    next_retry_at: tokio::time::Instant::now(),
                    in_flight: false,
                },
            );

            let rtt_ms = session.rtt().as_secs_f64() * 1000.0;
            st.activate_peer_session(session);
            if let Some(tx) = reply {
                let _ = tx.send(Ok(json!({
                    "ok": true,
                    "peer": peer_info,
                    "rtt_ms": rtt_ms,
                })));
            }
            st.push_state();
        }
        InternalEvent::InboundVersionMismatch {
            session_gen,
            peer_id,
            local_version,
            remote_version,
            message,
        } => {
            if session_gen != st.session_gen {
                return;
            }
            record_version_mismatch(st, peer_id, local_version, remote_version, &message);
        }
        InternalEvent::OutboundFailed {
            session_gen,
            target,
            error,
            version_mismatch,
            is_reconnect,
            reconnect_device_id,
            reply,
        } => {
            if session_gen != st.session_gen {
                if let Some(tx) = reply {
                    let _ = tx.send(Err("session stopped".to_owned()));
                }
                return;
            }
            if let Some((peer_id, local_v, remote_v)) = version_mismatch {
                if let Some(ref dev_id) = reconnect_device_id {
                    st.reconnect_targets.remove(dev_id);
                }
                if !is_reconnect {
                    st.connecting_count = st.connecting_count.saturating_sub(1);
                }
                record_version_mismatch(st, peer_id, local_v, remote_v, &error);
                if let Some(tx) = reply {
                    let _ = tx.send(Err(error));
                }
                return;
            }
            if is_reconnect {
                let first_fail_msg = if let Some(dev_id) = reconnect_device_id
                    && let Some(entry) = st.reconnect_targets.get_mut(&dev_id)
                {
                    entry.in_flight = false;
                    let backoff = entry.next_backoff();
                    entry.next_retry_at = tokio::time::Instant::now() + backoff;
                    (entry.attempt == 1).then(|| {
                        format!(
                            "自动重连 `{}`（{target}）失败，{}ms 后重试：{error}",
                            entry.device_id,
                            backoff.as_millis()
                        )
                    })
                } else {
                    None
                };
                if let Some(msg) = first_fail_msg {
                    st.push_log("warn", &msg);
                }
                return;
            }
            st.connecting_count = st.connecting_count.saturating_sub(1);
            st.push_log("error", &format!("连接 {target} 失败：{error}"));
            st.push_toast("error", &format!("连接 {target} 失败"), &error, Some("perms"));
            if let Some(tx) = reply {
                let _ = tx.send(Err(format!("connect {target} failed: {error}")));
            }
            st.push_state();
        }
        InternalEvent::FilesPicked {
            pinned_target,
            edge,
            paths,
        } => {
            send_files_to_pinned_peer(st, pinned_target, edge.as_deref(), paths);
        }
        InternalEvent::TableFilesPicked {
            circle_id,
            note,
            paths,
        } => {
            publish_table_paths_async(st, circle_id, paths, note);
        }
        InternalEvent::TablePublishFinished { paths, result } => match result {
            Ok(item) => {
                // Persist locally staged file paths (for single/multi files) so items survive restart.
                let mut persisted_files = Vec::new();
                if let SharedTableKind::Files { ref entries } = item.kind
                    && paths.len() == entries.len()
                    && paths.iter().all(|p| p.is_file())
                {
                    for (entry, path) in entries.iter().zip(paths.iter()) {
                        persisted_files.push((entry.relative_path.clone(), path.clone()));
                    }
                }
                st.config
                    .local_table_items
                    .retain(|t| t.item.id != item.id);
                st.config.local_table_items.insert(
                    0,
                    PersistedTableItem {
                        item: item.clone(),
                        files: persisted_files,
                    },
                );
                st.config.local_table_items.truncate(32);
                let _ = st.persist_config();

                st.shared_table_items
                    .retain(|existing| !(existing.source == item.source && existing.id == item.id));
                st.shared_table_items.insert(0, item.clone());
                st.shared_table_items.truncate(64);
                st.push_log("ok", &format!("已放到共享茶几（#{}）", item.id.0));
                st.push_toast(
                    "ok",
                    "已放到共享茶几",
                    "同一共享圈内的在线成员现已可见，可自行拿取副本。",
                    Some("share"),
                );
                st.push_state();
            }
            Err(e) => {
                st.push_log("error", &format!("放到共享茶几失败: {e}"));
                st.push_toast("error", "放到共享茶几失败", &e, None);
            }
        },
        InternalEvent::FilesSendFinished {
            target_id,
            first_name,
            result,
        } => match result {
            Ok(count) => {
                let summary = if count == 1 {
                    format!("已发送「{first_name}」到「{target_id}」，对端点击接收即可下载。")
                } else {
                    format!("已发送「{first_name}」等 {count} 个文件到「{target_id}」，对端点击接收即可下载。")
                };
                st.push_log("ok", &summary);
                st.push_toast("ok", &format!("已发往 {target_id}"), &summary, Some("share"));
            }
            Err(err) => {
                st.push_log("error", &format!("发送文件到 `{target_id}` 失败：{err}"));
                st.push_toast("error", "文件发送失败", &err, Some("share"));
            }
        },
        InternalEvent::StartupAutoCheckUpdates => {
            if st.config.auto_check_updates && !st.update_in_flight {
                start_local_update_check(st, false, false, None, None);
            }
        }
        InternalEvent::UpdateCheckFinished {
            manual,
            auto_install,
            result,
        } => {
            st.update_in_flight = false;
            st.local_update.updated_at_ms = now_epoch_ms();
            let pending_space_all = std::mem::take(&mut st.pending_space_update_after_check);
            match result {
                Ok(CheckOutcome::UpToDate { latest_version }) => {
                    st.cached_release = None;
                    st.local_update.available_version = None;
                    st.local_update.release_notes = None;
                    st.local_update.downloaded_bytes = 0;
                    st.local_update.total_bytes = 0;
                    st.local_update.stage = UpdateStage::UpToDate;
                    st.local_update.message = Some(format!("当前已是最新版本 v{latest_version}"));
                    st.broadcast_local_update_status();
                    st.push_state();
                    if pending_space_all {
                        let triggered = trigger_all_personal_peers_update(st, false);
                        if triggered > 0 {
                            st.push_toast(
                                "info",
                                &format!("本机已是最新，已触发 {triggered} 台空间设备更新"),
                                "远端设备更新完成后将自动重连回当前空间。",
                                None,
                            );
                        } else {
                            st.push_toast(
                                "ok",
                                "空间内全部设备已是最新版本",
                                &format!("当前版本 v{latest_version}"),
                                None,
                            );
                        }
                    } else if manual {
                        st.push_toast(
                            "ok",
                            "当前已是最新版本",
                            &format!("Unbezel v{latest_version} 无需更新。"),
                            None,
                        );
                    }
                }
                Ok(CheckOutcome::Available(release)) => {
                    let version = release.version.clone();
                    st.local_update.available_version = Some(version.clone());
                    st.local_update.release_notes = if release.notes.trim().is_empty() {
                        None
                    } else {
                        Some(release.notes.clone())
                    };
                    st.local_update.downloaded_bytes = 0;
                    st.local_update.total_bytes = release.artifact.size;
                    st.local_update.stage = UpdateStage::Available;
                    st.local_update.message = Some(format!("可更新至 v{version}"));
                    st.cached_release = Some(release.clone());
                    st.broadcast_local_update_status();
                    st.push_log("ok", &format!("发现 Unbezel 新版本 v{version}"));
                    st.push_state();

                    if pending_space_all {
                        let triggered = trigger_all_personal_peers_update(st, false);
                        if triggered > 0 {
                            st.push_log(
                                "info",
                                &format!("已向 {triggered} 台个人空间设备下发更新指令，同时开始更新本机"),
                            );
                        }
                        start_local_download_and_install(st, release);
                    } else if auto_install {
                        start_local_download_and_install(st, release);
                    } else if manual
                        || st.config.skipped_update_version.as_deref() != Some(version.as_str())
                    {
                        st.push_toast(
                            "info",
                            &format!("发现新版本 v{version}"),
                            "可点击顶部横幅一键更新本机或空间内全部设备。",
                            None,
                        );
                    }
                }
                Err(err) => {
                    st.local_update.stage = UpdateStage::Failed;
                    st.local_update.message = Some(err.clone());
                    st.broadcast_local_update_status();
                    st.push_log("warn", &format!("检查更新失败：{err}"));
                    st.push_state();
                    if manual || auto_install || pending_space_all {
                        st.push_toast("warn", "检查更新失败", &err, None);
                    }
                }
            }
        }
        InternalEvent::UpdateDownloadProgress {
            version,
            received,
            total,
        } => {
            st.local_update.stage = UpdateStage::Downloading;
            st.local_update.available_version = Some(version);
            st.local_update.downloaded_bytes = received;
            st.local_update.total_bytes = total;
            st.local_update.message = None;
            st.local_update.updated_at_ms = now_epoch_ms();
            st.broadcast_local_update_status();
            st.push_state();
        }
        InternalEvent::UpdateDownloadFinished { version, result } => {
            st.update_in_flight = false;
            match result {
                Ok(staged) => {
                    st.local_update.stage = UpdateStage::Installing;
                    st.local_update.message = Some(format!("正在安装 v{version}…"));
                    st.local_update.updated_at_ms = now_epoch_ms();
                    st.broadcast_local_update_status();
                    st.push_state();

                    match updater::spawn_apply_helper(&staged) {
                        Ok(()) => {
                            st.local_update.stage = UpdateStage::Restarting;
                            st.local_update.message =
                                Some(format!("正在重启以完成 v{version} 更新…"));
                            st.local_update.updated_at_ms = now_epoch_ms();
                            st.broadcast_local_update_status();
                            st.push_log(
                                "ok",
                                &format!("v{version} 校验通过，正在切换版本并自动重启…"),
                            );
                            st.push_state();
                            // Let control frames (including remote triggers & Restarting status) flush.
                            time::sleep(Duration::from_millis(450)).await;
                            st.stop_listener().await;
                            st.disconnect_all_peers();
                            let _ = st.proxy.send_event(UiPushEvent::QuitForUpdate);
                        }
                        Err(err) => {
                            st.local_update.stage = UpdateStage::Failed;
                            st.local_update.message = Some(err.clone());
                            st.local_update.updated_at_ms = now_epoch_ms();
                            st.broadcast_local_update_status();
                            st.push_log("error", &format!("启动更新安装器失败：{err}"));
                            st.push_toast("error", "安装更新失败", &err, None);
                            st.push_state();
                        }
                    }
                }
                Err(err) => {
                    st.local_update.stage = UpdateStage::Failed;
                    st.local_update.message = Some(err.clone());
                    st.local_update.updated_at_ms = now_epoch_ms();
                    st.broadcast_local_update_status();
                    st.push_log("error", &format!("下载或校验 v{version} 失败：{err}"));
                    st.push_toast("error", "更新失败", &err, None);
                    st.push_state();
                }
            }
        }
        InternalEvent::Hub(note) => match note {
            HubNotification::PeerConnected(snap) => {
                if let Some(entry) = st.reconnect_targets.get_mut(snap.device.id.as_str()) {
                    entry.attempt = 0;
                    entry.in_flight = false;
                    if let Ok(addr) = snap.remote_addr.parse::<SocketAddr>() {
                        entry.addr = addr;
                    }
                }
                st.push_log(
                    "ok",
                    &format!(
                        "设备已加入：{} ({:?}) | {:.0}×{:.0}mm | 延迟 {:.1}ms",
                        snap.device.id,
                        snap.device.platform,
                        snap.device.display.physical_width_mm,
                        snap.device.display.physical_height_mm,
                        snap.rtt_ms
                    ),
                );
                st.push_toast(
                    "ok",
                    &format!("已连接 {}", snap.device.id),
                    &format!("延迟 {:.1}ms · 拖动屏幕可实时调整跨屏位置", snap.rtt_ms),
                    None,
                );
                if let Some(ref hub) = st.hub_client {
                    let _ = hub.send_update_status(snap.device.id.clone(), st.local_update.clone());
                    let _ = hub.query_peer_update_status(Some(snap.device.id.clone()));
                }
            }
            HubNotification::PeerDisconnected { device_id, reason } => {
                st.peer_fingerprints.remove(device_id.as_str());
                if let Some(upd) = st.peer_updates.get_mut(device_id.as_str()) {
                    if upd.stage == UpdateStage::Restarting || upd.stage == UpdateStage::Installing
                    {
                        upd.stage = UpdateStage::Restarting;
                        upd.message = Some("设备正在重启安装新版，等待自动重连…".to_owned());
                        upd.updated_at_ms = now_epoch_ms();
                    } else {
                        st.peer_updates.remove(device_id.as_str());
                    }
                }
                for item in &mut st.parked_shelf {
                    if item.source == device_id.as_str() {
                        "expired".clone_into(&mut item.status);
                        item.error = Some("发送方已断开，该传输任务已失效，请在发送端重新发送".to_owned());
                        item.started_at_ms = None;
                    }
                }
                let scheduled_addr = if reason == "user disconnected" {
                    st.reconnect_targets.remove(device_id.as_str());
                    None
                } else if let Some(entry) = st.reconnect_targets.get_mut(device_id.as_str()) {
                    if let Some(card) = st.discovered.get(device_id.as_str())
                        && let Ok(fresh_addr) = card.addr.parse::<SocketAddr>()
                    {
                        entry.addr = fresh_addr;
                    }
                    entry.attempt = 0;
                    entry.in_flight = false;
                    entry.next_retry_at =
                        tokio::time::Instant::now() + Duration::from_millis(RECONNECT_INITIAL_BACKOFF_MS);
                    Some(entry.addr)
                } else {
                    None
                };
                st.push_log("warn", &format!("设备 `{device_id}` 已断开：{reason}"));
                if let Some(addr) = scheduled_addr {
                    st.push_log(
                        "info",
                        &format!("已为 `{device_id}` 开启后台指数退避自动重连（{addr}）"),
                    );
                }
                st.push_toast("warn", &format!("设备 `{device_id}` 已断开"), &reason, None);
            }
            HubNotification::LayoutChanged(peers) => {
                let mut layout_changed = false;
                for p in &peers {
                    let pos = [p.origin_x_mm, p.origin_y_mm];
                    if st.config.saved_layouts.get(p.device.id.as_str()) != Some(&pos) {
                        st.config
                            .saved_layouts
                            .insert(p.device.id.as_str().to_owned(), pos);
                        layout_changed = true;
                    }
                }
                if layout_changed {
                    let _ = st.persist_config();
                }
                st.connected_peers = peers;
                st.sync_file_target();
                if !st
                    .connected_peers
                    .iter()
                    .any(|p| p.device.id.as_str() == st.active_focus)
                {
                    st.local_device
                        .id
                        .as_str()
                        .clone_into(&mut st.active_focus);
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
                    PayloadKind::Clipboard { mime_types } => mime_types,
                    PayloadKind::TextSnippet { .. } => vec!["text/plain".to_owned()],
                    PayloadKind::Files { .. } => Vec::new(),
                };
                let dto = ClipboardOfferDto {
                    id: offer.id.0,
                    source: offer.source.as_str().to_owned(),
                    total_bytes: offer.total_bytes,
                    mime_types,
                    ts_ms: now_epoch_ms(),
                };
                st.push_log(
                    "info",
                    &format!(
                        "收到来自 {} 的共享剪贴板（{} B，按需拉取）",
                        dto.source, dto.total_bytes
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
                        "远端剪贴板已同步到本机（{mime_type}，{bytes_len} B，{:.1}ms）",
                        elapsed.as_secs_f64() * 1000.0
                    ),
                );
                st.push_toast(
                    "ok",
                    "剪贴板已同步到本机",
                    &format!("可直接粘贴（{}）", format_bytes(bytes_len as u64)),
                    None,
                );
            }
            HubNotification::ShelfParked(item) => {
                let files = match item.offer.kind {
                    PayloadKind::Files { entries } => entries
                        .into_iter()
                        .map(|e| e.relative_path)
                        .collect::<Vec<_>>(),
                    _ => Vec::new(),
                };
                let dto = ParkedShelfDto {
                    id: item.offer.id.0,
                    source: item.offer.source.as_str().to_owned(),
                    total_bytes: item.offer.total_bytes,
                    files: files.clone(),
                    remaining_files: files.clone(),
                    ts_ms: now_epoch_ms(),
                    status: "pending".to_owned(),
                    error: None,
                    started_at_ms: None,
                };
                let label = if files.is_empty() {
                    format!("来自 {} 的文件（{}）", dto.source, format_bytes(dto.total_bytes))
                } else if files.len() == 1 {
                    format!("{} 发来「{}」（{}）", dto.source, files[0], format_bytes(dto.total_bytes))
                } else {
                    format!(
                        "{} 发来「{}」等 {} 个文件（{}）",
                        dto.source,
                        files[0],
                        files.len(),
                        format_bytes(dto.total_bytes)
                    )
                };
                st.push_log("info", &format!("待接收文件：{label}"));
                st.push_toast("info", "收到待接收文件", &label, Some("share"));
                st.parked_shelf.retain(|p| p.id != dto.id);
                st.parked_shelf.insert(0, dto);
                st.parked_shelf.truncate(12);
                st.push_state();
            }
            HubNotification::ShelfFileReceived {
                payload_id,
                relative_path,
                saved_path,
                bytes_transferred,
                blake3_hex,
                ..
            } => {
                let file_id = st.next_shelf_file_id;
                st.next_shelf_file_id = st.next_shelf_file_id.saturating_add(1);
                let dto = ShelfLandingDto {
                    id: file_id,
                    relative_path: relative_path.clone(),
                    saved_path: saved_path.display().to_string(),
                    bytes: bytes_transferred,
                    blake3: blake3_hex[..12.min(blake3_hex.len())].to_owned(),
                    ts_ms: now_epoch_ms(),
                };
                // Track batch completion per file so partial batches retain retry controls.
                let mut remove_offer = false;
                if let Some(offer) = st.parked_shelf.iter_mut().find(|p| p.id == payload_id.0) {
                    if let Some(pos) = offer
                        .remaining_files
                        .iter()
                        .position(|name| name == &relative_path)
                    {
                        offer.remaining_files.remove(pos);
                    } else if !offer.remaining_files.is_empty() {
                        offer.remaining_files.remove(0);
                    }
                    if offer.remaining_files.is_empty() {
                        remove_offer = true;
                    } else {
                        offer.started_at_ms = Some(now_epoch_ms());
                    }
                }
                if remove_offer {
                    st.parked_shelf.retain(|p| p.id != payload_id.0);
                }
                st.push_log(
                    "ok",
                    &format!(
                        "文件已接收：{relative_path}（{}，完整性校验通过）",
                        format_bytes(bytes_transferred)
                    ),
                );
                st.push_toast(
                    "ok",
                    "文件已保存到收件箱",
                    &format!("{relative_path}（{}）", format_bytes(bytes_transferred)),
                    Some("share"),
                );
                st.shelf_files.insert(0, dto);
                st.shelf_files.truncate(30);
                st.push_state();
            }
            HubNotification::ControlLeaseChanged(info) => {
                st.control_lease = info.clone();
                if let Some(ref holder) = info.holder {
                    let label = info.holder_label.as_deref().unwrap_or(holder.as_str());
                    st.push_log("info", &format!("共享设备控制权已由「{label}」持有"));
                } else {
                    st.push_log("info", "共享设备控制权已释放（当前空闲）");
                }
                st.push_state();
            }
            HubNotification::ControlBusy {
                target,
                holder,
                holder_label,
            } => {
                let msg = format!(
                    "共享设备「{target}」当前正由「{holder_label}」（{holder}）使用中，请稍候或等待其释放。"
                );
                st.push_log("warn", &msg);
                st.push_toast("warn", "共享设备正在被使用", &msg, Some("desk"));
                st.push_state();
            }
            HubNotification::TableItemAdded(item) => {
                let is_remote = item.source != st.local_device.id;
                st.shared_table_items
                    .retain(|existing| !(existing.source == item.source && existing.id == item.id));
                st.shared_table_items.insert(0, item.clone());
                st.shared_table_items.truncate(64);
                if is_remote {
                    let summary = match &item.kind {
                        SharedTableKind::TextSnippet { preview, .. } => {
                            format!("{} 放了一段文字到茶几：{preview}", item.owner_label)
                        }
                        SharedTableKind::Files { entries } => format!(
                            "{} 放了 {} 个文件到茶几（{}）",
                            item.owner_label,
                            entries.len(),
                            format_bytes(item.total_bytes)
                        ),
                    };
                    st.push_log("info", &summary);
                    st.push_toast("info", "共享茶几有新内容", &summary, Some("share"));
                }
                st.push_state();
            }
            HubNotification::TableItemRemoved {
                circle_id,
                payload_id,
            } => {
                st.shared_table_items
                    .retain(|t| !(t.circle_id == circle_id && t.id == payload_id));
                st.config
                    .local_table_items
                    .retain(|t| !(t.item.circle_id == circle_id && t.item.id == payload_id));
                st.push_state();
            }
            HubNotification::TableSnapshotUpdated { circle_id, items } => {
                for item in items {
                    if item.circle_id == circle_id {
                        st.shared_table_items.retain(|existing| {
                            !(existing.source == item.source && existing.id == item.id)
                        });
                        st.shared_table_items.push(item);
                    }
                }
                st.shared_table_items
                    .sort_by_key(|a| std::cmp::Reverse(a.created_at_ms));
                st.shared_table_items.truncate(64);
                st.push_state();
            }
            HubNotification::PeerUpdateStatus(status) => {
                let peer_key = status.device.as_str().to_owned();
                let was_restarting = st
                    .peer_updates
                    .get(&peer_key)
                    .is_some_and(|prev| {
                        prev.stage == UpdateStage::Restarting
                            && is_newer_version(&prev.current_version, &status.current_version)
                    });
                let reported_ver = status.current_version.clone();
                st.peer_updates.insert(peer_key.clone(), status);
                if was_restarting {
                    st.push_log(
                        "ok",
                        &format!("空间设备 `{peer_key}` 已升级至 v{reported_ver} 并重新上线"),
                    );
                    st.push_toast(
                        "ok",
                        &format!("{peer_key} 更新完成"),
                        &format!("已成功升级至 v{reported_ver} 并自动重连。"),
                        None,
                    );
                }
                st.push_state();
            }
            HubNotification::RemoteUpdateQuery { from } => {
                if let Some(ref hub) = st.hub_client {
                    let _ = hub.send_update_status(from, st.local_update.clone());
                }
            }
            HubNotification::RemoteUpdateRequested { from, request } => {
                handle_remote_update_request(st, from, request);
            }
            HubNotification::Warning(w) => {
                if w.contains("bulk") || w.contains("shelf") {
                    for item in &mut st.parked_shelf {
                        if item.status == "receiving" {
                            "failed".clone_into(&mut item.status);
                            item.error = Some(w.clone());
                            item.started_at_ms = None;
                        }
                    }
                    st.push_state();
                }
                st.push_log("warn", &w);
                st.push_toast("warn", "运行提醒", &w, None);
            }
        },
    }
}

fn record_version_mismatch(
    st: &mut BackendState,
    peer_id: String,
    local_version: u16,
    remote_version: u16,
    message: &str,
) {
    let now = now_epoch_ms();
    st.version_mismatches.retain(|m| m.peer_id != peer_id);
    st.version_mismatches.insert(
        0,
        VersionMismatchDto {
            peer_id: peer_id.clone(),
            local_version,
            remote_version,
            message: message.to_owned(),
            ts_ms: now,
        },
    );
    st.version_mismatches.truncate(6);

    // Throttle repeated toasts/logs when an older peer auto-reconnects in a loop.
    let key = (peer_id, remote_version);
    let should_notify = st
        .last_mismatch_toast_ms
        .get(&key)
        .is_none_or(|last| now.saturating_sub(*last) >= 60_000);
    if should_notify {
        st.last_mismatch_toast_ms.insert(key, now);
        st.push_log("warn", message);
        st.push_toast("warn", "检测到不兼容的 Unbezel 版本", message, Some("desk"));
    }
    st.push_state();
}

fn build_trust_store_from_config(config: &AppConfig) -> TrustStore {
    let mode = if config.require_trusted_pairing {
        TrustMode::PinnedOnly
    } else {
        TrustMode::AllowPairingTofu
    };
    let store = TrustStore::new(mode);
    for fp in config.trusted_fingerprints.keys() {
        store.trust_code(fp);
    }
    for fp in &config.revoked_fingerprints {
        store.revoke_code(fp);
    }
    store
}

async fn run_multi_peer_listener(
    session_gen: u64,
    local_device: DeviceInfo,
    identity: NodeIdentity,
    trust_store: TrustStore,
    port: u16,
    mut stop_rx: watch::Receiver<bool>,
    tx: mpsc::UnboundedSender<InternalEvent>,
) {
    let node = match QuicNode::bind(
        SocketAddr::from((Ipv4Addr::UNSPECIFIED, port)),
        local_device,
        identity,
        trust_store,
        QuicConfig::default(),
    ) {
        Ok(n) => n,
        Err(e) => {
            let _ = tx.send(InternalEvent::ListenerStopped {
                session_gen,
                error: Some(format!("绑定监听端口失败: {e}")),
            });
            return;
        }
    };

    let bound_port = node.local_addr().map_or(port, |a| a.port());
    let lan_ip = unbezel_transport::discovery::detect_local_lan_ipv4()
        .unwrap_or(Ipv4Addr::LOCALHOST);
    let listen_addr = format!("{lan_ip}:{bound_port}");
    let _ = tx.send(InternalEvent::ListenerReady {
        session_gen,
        listen_addr,
        bound_port,
    });

    loop {
        tokio::select! {
            _ = stop_rx.changed() => break,
            accepted = node.accept() => match accepted {
                Ok(Some(session)) => {
                    let _ = tx.send(InternalEvent::SessionAccepted { session_gen, session });
                }
                Ok(None) => break,
                Err(TransportError::VersionMismatch {
                    peer_id,
                    local_version,
                    remote_version,
                }) => {
                    let message = TransportError::VersionMismatch {
                        peer_id: peer_id.clone(),
                        local_version,
                        remote_version,
                    }
                    .to_string();
                    let _ = tx.send(InternalEvent::InboundVersionMismatch {
                        session_gen,
                        peer_id,
                        local_version,
                        remote_version,
                        message,
                    });
                }
                Err(e) => {
                    let _ = tx.send(InternalEvent::Hub(HubNotification::Warning(format!(
                        "接受连接失败: {e}"
                    ))));
                }
            }
        }
    }

    node.close("listener stopped");
    let _ = tx.send(InternalEvent::ListenerStopped {
        session_gen,
        error: None,
    });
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

async fn handle_capture_screen(
    st: &mut BackendState,
    target: &str,
    max_width: Option<u32>,
    request_id: u64,
) {
    let req = ScreenCaptureRequest {
        request_id: 0,
        region: None,
        max_width: max_width.or(Some(1280)),
        format: ImageFormat::Png,
    };
    let resolved = match resolve_ui_target(st, target) {
        Ok(r) => r,
        Err(e) => {
            st.push_log("error", &format!("抓取 {target} 画面失败: {e}"));
            st.push_event(
                "screenshot_error",
                &json!({ "target": target, "request_id": request_id, "error": e }),
            );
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
            let bytes_len = cap.bytes.len();
            let width = cap.width;
            let height = cap.height;
            let _ = st.proxy.send_event(UiPushEvent::Screenshot(ScreenshotFrame {
                target: target.to_owned(),
                width,
                height,
                logical_width: cap.logical_width,
                logical_height: cap.logical_height,
                png_bytes: cap.bytes,
            }));
            st.push_log(
                "ok",
                &format!(
                    "已抓取 {target} 画面：{}×{}px（{}）",
                    width,
                    height,
                    format_bytes(bytes_len as u64)
                ),
            );
        }
        Err(e) => {
            st.push_log("error", &format!("抓取 {target} 画面失败: {e}"));
            st.push_event(
                "screenshot_error",
                &json!({
                    "target": target,
                    "request_id": request_id,
                    "error": format!("{e}（请确认目标设备已允许远端操控并授予屏幕录制/无障碍权限）"),
                }),
            );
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
        Ok(resp) if resp.ok => {
            st.push_log("ok", &format!("[{target}] {label} 成功"));
            st.push_event(
                "agent_action_result",
                &json!({ "ok": true, "target": target, "label": label }),
            );
        }
        Ok(resp) => {
            let err = resp
                .error
                .unwrap_or_else(|| "对端未开启「允许远端 AI 截屏与操控」".to_owned());
            st.push_log("error", &format!("[{target}] {label} 被拒绝: {err}"));
            st.push_toast("error", &format!("{label} 被拒绝"), &err, None);
            st.push_event(
                "agent_action_result",
                &json!({ "ok": false, "target": target, "label": label, "error": err }),
            );
        }
        Err(e) => {
            st.push_log("error", &format!("[{target}] {label} 失败: {e}"));
            st.push_toast("error", &format!("{label} 失败"), &e, None);
            st.push_event(
                "agent_action_result",
                &json!({ "ok": false, "target": target, "label": label, "error": e }),
            );
        }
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
            protocol_version,
            app_version,
            owner_label,
            space_fp,
            device_mode,
            circle_ids,
        }) => {
            if device_id == st.local_device.id {
                return;
            }
            let mut ipv4_addrs: Vec<SocketAddr> = Vec::new();
            for a in addrs {
                if a.is_ipv4() && !ipv4_addrs.contains(&a) {
                    ipv4_addrs.push(a);
                }
            }
            if let Some(&primary) = ipv4_addrs.first() {
                let id_s = device_id.as_str().to_owned();
                let is_connected = st
                    .connected_peers
                    .iter()
                    .any(|p| p.device.id.as_str() == id_s.as_str());
                // Refresh auto-reconnect candidate addresses on mDNS/UDP rediscovery (e.g. sleep/wake or DHCP change).
                for entry in st.reconnect_targets.values_mut() {
                    let fp_match = !fingerprint.is_empty()
                        && entry
                            .expected_fingerprint
                            .as_deref()
                            .is_some_and(|fp| fp.eq_ignore_ascii_case(&fingerprint));
                    if entry.device_id == id_s || fp_match {
                        entry.addr = primary;
                        entry.candidate_addrs.clone_from(&ipv4_addrs);
                        if !is_connected && !entry.in_flight {
                            entry.attempt = 0;
                            entry.next_retry_at = tokio::time::Instant::now();
                        }
                    }
                }
                let addr_strings: Vec<String> =
                    ipv4_addrs.iter().map(ToString::to_string).collect();
                st.discovered.insert(
                    id_s.clone(),
                    PeerCardDto {
                        id: id_s,
                        name,
                        platform,
                        fingerprint,
                        addr: primary.to_string(),
                        addrs: addr_strings,
                        protocol_version,
                        app_version,
                        owner_label,
                        space_fp,
                        device_mode,
                        circle_ids,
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

fn detect_cli_executable_path() -> String {
    let bin_name = if cfg!(target_os = "windows") {
        "unbezel-cli.exe"
    } else {
        "unbezel-cli"
    };
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        let sibling = dir.join(bin_name);
        if sibling.exists() {
            return sibling.display().to_string();
        }
    }
    bin_name.to_owned()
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

const fn edge_label_zh(edge: Edge) -> &'static str {
    match edge {
        Edge::Left => "左",
        Edge::Right => "右",
        Edge::Top => "上",
        Edge::Bottom => "下",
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

fn format_bytes(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = 1024.0 * 1024.0;
    const GB: f64 = 1024.0 * 1024.0 * 1024.0;
    let b = bytes as f64;
    if b >= GB {
        format!("{:.2} GB", b / GB)
    } else if b >= MB {
        format!("{:.1} MB", b / MB)
    } else if b >= KB {
        format!("{:.1} KB", b / KB)
    } else {
        format!("{bytes} B")
    }
}

fn open_folder(path: &Path) -> std::io::Result<()> {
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

fn reveal_file_in_os(path: &Path) -> std::io::Result<()> {
    #[cfg(target_os = "macos")]
    {
        std::process::Command::new("open")
            .arg("-R")
            .arg(path)
            .spawn()?;
    }
    #[cfg(target_os = "windows")]
    {
        std::process::Command::new("explorer")
            .arg(format!("/select,{}", path.display()))
            .spawn()?;
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        if let Some(parent) = path.parent() {
            let _ = open_folder(parent);
        }
    }
    Ok(())
}

fn start_local_update_check(
    st: &mut BackendState,
    manual: bool,
    auto_install: bool,
    remote_manifest_override: Option<&str>,
    target_version_hint: Option<String>,
) {
    if st.update_in_flight {
        if manual {
            st.push_toast("info", "更新任务进行中", "请等待当前检查或下载完成。", None);
        }
        return;
    }
    if !self_update_supported() {
        st.local_update.stage = UpdateStage::Unsupported;
        st.local_update.message = Some("当前运行环境不支持应用内自动更新".to_owned());
        st.local_update.updated_at_ms = now_epoch_ms();
        st.broadcast_local_update_status();
        st.push_state();
        return;
    }

    let manifest_url = resolve_manifest_url(
        Some(st.config.update_manifest_url.as_str()),
        remote_manifest_override,
    );
    st.update_in_flight = true;
    st.local_update.stage = UpdateStage::Checking;
    st.local_update.message = Some("正在检查更新…".to_owned());
    st.local_update.updated_at_ms = now_epoch_ms();
    st.broadcast_local_update_status();
    st.push_state();

    let tx = st.internal_tx.clone();
    tokio::spawn(async move {
        let result = updater::check_update(&manifest_url, target_version_hint.as_deref()).await;
        let _ = tx.send(InternalEvent::UpdateCheckFinished {
            manual,
            auto_install,
            result,
        });
    });
}

fn start_local_download_and_install(st: &mut BackendState, release: AvailableRelease) {
    if st.update_in_flight {
        st.push_toast("info", "更新任务进行中", "正在下载或安装更新，请稍候。", None);
        return;
    }
    let version = release.version.clone();
    st.update_in_flight = true;
    st.local_update.stage = UpdateStage::Downloading;
    st.local_update.available_version = Some(version.clone());
    st.local_update.downloaded_bytes = 0;
    st.local_update.total_bytes = release.artifact.size;
    st.local_update.message = Some(format!("正在下载 v{version}…"));
    st.local_update.updated_at_ms = now_epoch_ms();
    st.broadcast_local_update_status();
    st.push_log("info", &format!("开始下载 Unbezel v{version} 更新包…"));
    st.push_state();

    let tx = st.internal_tx.clone();
    tokio::spawn(async move {
        let ver_for_progress = version.clone();
        let tx_progress = tx.clone();
        let result = updater::download_verify_and_stage(&release, move |received, total| {
            let _ = tx_progress.send(InternalEvent::UpdateDownloadProgress {
                version: ver_for_progress.clone(),
                received,
                total,
            });
        })
        .await;
        let _ = tx.send(InternalEvent::UpdateDownloadFinished { version, result });
    });
}

fn build_outbound_update_trigger(st: &BackendState, check_only: bool) -> UpdateTriggerRequest {
    let manifest_override = {
        let resolved = resolve_manifest_url(Some(st.config.update_manifest_url.as_str()), None);
        if resolved == updater::DEFAULT_MANIFEST_URL {
            None
        } else {
            Some(resolved)
        }
    };
    UpdateTriggerRequest {
        request_id: 0,
        target_version: st.local_update.available_version.clone(),
        channel: "stable".to_owned(),
        manifest_url: manifest_override,
        check_only,
    }
}

fn trigger_single_peer_update(st: &mut BackendState, device_id: &str, check_only: bool) -> bool {
    let Some(ref hub) = st.hub_client else {
        st.push_toast("warn", "引擎尚未就绪", "当前未连接到任何空间设备。", None);
        return false;
    };
    if !st
        .connected_peers
        .iter()
        .any(|p| p.device.id.as_str() == device_id)
    {
        st.push_toast("warn", "设备未连接", &format!("设备 `{device_id}` 当前不在线。"), None);
        return false;
    }
    if st.peer_relation_for_device(device_id) != PeerRelation::Personal {
        st.push_toast(
            "warn",
            "仅支持更新个人空间设备",
            &format!("`{device_id}` 不是个人空间设备，出于安全边界无法远程触发更新。"),
            None,
        );
        return false;
    }

    let req = build_outbound_update_trigger(st, check_only);
    match hub.trigger_remote_update(DeviceId::new(device_id), req) {
        Ok(_) => {
            let action = if check_only { "检查更新" } else { "立即更新" };
            st.push_log("info", &format!("已向空间设备 `{device_id}` 发送{action}指令"));
            if !check_only {
                let entry = st
                    .peer_updates
                    .entry(device_id.to_owned())
                    .or_insert_with(|| DeviceUpdateStatus {
                        device: DeviceId::new(device_id),
                        ..DeviceUpdateStatus::default()
                    });
                entry.stage = UpdateStage::Checking;
                entry.message = Some("已下发更新指令，等待设备响应…".to_owned());
                entry.updated_at_ms = now_epoch_ms();
                st.push_state();
            }
            true
        }
        Err(err) => {
            st.push_log("warn", &format!("向 `{device_id}` 发送更新指令失败：{err}"));
            false
        }
    }
}

fn trigger_all_personal_peers_update(st: &mut BackendState, check_only: bool) -> usize {
    let personal_ids: Vec<String> = st
        .connected_peers
        .iter()
        .map(|p| p.device.id.as_str().to_owned())
        .filter(|id| st.peer_relation_for_device(id) == PeerRelation::Personal)
        .collect();

    let mut triggered = 0usize;
    for id in personal_ids {
        if !check_only {
            let peer_already_latest = st.peer_updates.get(&id).is_some_and(|pst| {
                let local_target = st
                    .local_update
                    .available_version
                    .as_deref()
                    .unwrap_or(APP_VERSION);
                pst.available_version.is_none()
                    && !is_newer_version(&pst.current_version, local_target)
                    && pst.stage == UpdateStage::UpToDate
            });
            if peer_already_latest {
                continue;
            }
        }
        if trigger_single_peer_update(st, &id, check_only) {
            triggered += 1;
        }
    }
    triggered
}

fn trigger_space_update_all(st: &mut BackendState) {
    if st.update_in_flight {
        st.push_toast("info", "更新任务进行中", "请等待当前更新流程完成。", None);
        return;
    }

    if let Some(release) = st.cached_release.clone() {
        // Trigger connected personal peers first so commands go out over QUIC before local restarts.
        let remote_count = trigger_all_personal_peers_update(st, false);
        if remote_count > 0 {
            st.push_toast(
                "info",
                &format!("已启动空间一键更新（本机 + {remote_count} 台设备）"),
                "所有个人空间设备将并发下载安装，完成后自动重连回当前空间。",
                None,
            );
        }
        start_local_download_and_install(st, release);
        return;
    }

    // No cached local release yet: check local first; when finished, `pending_space_update_after_check`
    // will trigger all peers (and local if local is also behind).
    st.pending_space_update_after_check = true;
    start_local_update_check(st, true, false, None, None);
}

fn handle_remote_update_request(
    st: &mut BackendState,
    from: DeviceId,
    request: UpdateTriggerRequest,
) {
    let relation = st.peer_relation_for_device(from.as_str());
    if relation != PeerRelation::Personal {
        st.push_log(
            "warn",
            &format!("已拒绝来自非个人空间设备 `{from}` 的远程更新请求"),
        );
        if let Some(ref hub) = st.hub_client {
            let mut denied = st.local_update.clone();
            denied.stage = UpdateStage::Denied;
            denied.message = Some("仅允许同个人空间内的设备触发远程更新".to_owned());
            denied.updated_at_ms = now_epoch_ms();
            let _ = hub.send_update_status(from, denied);
        }
        return;
    }

    if !request.check_only && !st.config.allow_remote_update {
        st.push_log(
            "warn",
            &format!("已拒绝来自 `{from}` 的远程安装更新请求（本机已关闭「允许主控端远程更新」）"),
        );
        if let Some(ref hub) = st.hub_client {
            let mut denied = st.local_update.clone();
            denied.stage = UpdateStage::Denied;
            denied.message = Some("目标设备已关闭「允许同空间主控端触发更新」".to_owned());
            denied.updated_at_ms = now_epoch_ms();
            let _ = hub.send_update_status(from, denied);
        }
        return;
    }

    let action = if request.check_only {
        "检查更新"
    } else {
        "一键更新"
    };
    st.push_log(
        "info",
        &format!("收到同个人空间设备 `{from}` 发起的{action}指令"),
    );
    if !request.check_only {
        st.push_toast(
            "info",
            &format!("主控端 `{from}` 已发起更新"),
            "正在从受信任更新源下载校验新版本，完成后自动重启并重连。",
            None,
        );
    }

    start_local_update_check(
        st,
        false,
        !request.check_only,
        request.manifest_url.as_deref(),
        request.target_version,
    );
}

fn now_epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}
