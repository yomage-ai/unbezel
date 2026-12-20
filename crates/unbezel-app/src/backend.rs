//! Async Tokio backend orchestrating permissions, mDNS+UDP LAN discovery, persistent multi-peer
//! `DeskHubRuntime`, local Control IPC, persistent UI preferences, file shelf transfers,
//! verified pairing approval, and remote AI control for `unbezel-app`.

mod personal;
mod table;
mod tea;
mod updates;
use unbezel_runtime::personal::updates::UpdateTarget;
use updates::Requester;

use unbezel_runtime::personal::PersonalSpace;
use unbezel_transport::PersonalLink;

use std::{
    collections::{HashMap, VecDeque},
    net::{Ipv4Addr, SocketAddr},
    path::{Path, PathBuf},
    sync::{Arc, Mutex, atomic::Ordering, mpsc as std_mpsc},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use cpui::Waker;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::{
    sync::{mpsc, oneshot, watch},
    task::JoinHandle,
    time::{self, MissedTickBehavior, timeout},
};
use unbezel_platform::{
    PermissionKind, WindowsElevatedInputStatus, check_os_permissions,
    connect_windows_elevated_input, disconnect_windows_elevated_input, open_permission_settings,
    query_primary_display, refresh_windows_elevated_input_status, remove_windows_elevated_input,
    request_os_permission, setup_windows_elevated_input, start_native_platform,
    windows_elevated_input_status,
};
use unbezel_proto::{
    APP_VERSION, AgentAction, AgentKeyboardAction, AgentPointerAction, AuthorizedSpace,
    CallerIdentity, CallerKind, CircleInviteOffer, CircleInviteReply, CirclePreset, CommandOutcome,
    ControlLeaseInfo, ControlMessage, DeskLayoutSync, DeviceCapabilities, DeviceId, DeviceInfo,
    DeviceMode,
    DeviceRole, DeviceUpdateStatus, Edge, FocusReason, ImageFormat, MouseButton, PROTOCOL_VERSION,
    PayloadId, PayloadKind, PeerAccessPolicy, PeerRelation, PermissionPolicy, PersonalSpaceSync,
    Platform, RemoteCommandRequest, ScreenCaptureRequest, SharedTableItem, SharedTableKind,
    SpaceAttestation, SpaceSyncMessage, UpdateStage, UpdateTriggerRequest,
};
use unbezel_runtime::{
    AppIpcRequest, DaemonControlState, DeskHubClient, DeskHubRuntime, DiagnosticsSnapshot,
    HubCommand, HubConfig, HubNotification, HubPeerSnapshot, IpcCommand, IpcServerGuard,
    UnbezelLogStore, default_alignment_for_edge, default_control_path, default_log_file_path,
    execute_agent_action, list_ssh_hosts, run_ssh_command, split_platform_bundle, start_ipc_server,
    strip_ssh_prefix,
};
use unbezel_transport::{
    CircleMembership, DiscoveredPeer, DiscoveryEvent, DiscoveryProfile, DiscoveryService,
    NodeIdentity, PeerSession, QuicConfig, QuicNode, SpaceIdentity, TransportError, TrustMode,
    TrustStore, default_identity_path, default_space_path, run_network_doctor,
    verify_space_attestation,
};

use crate::{
    config::{
        AppConfig, DrawerMode, PersistedTableItem, ReconcileCirclesResult, default_inbox_dir,
    },
    state::init_local_tz_offset,
    table_drawer::{drawer_edge_label, drawer_edge_to_str, parse_drawer_edge},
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

/// Typed UI action target distinguishing the local device from an exact connected remote peer ID,
/// so a peer literally named `"local"`, `"peer"`, or `"remote"` can never be misrouted.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "device_id", rename_all = "snake_case")]
pub(crate) enum UiTarget {
    Local,
    Peer(String),
}

impl UiTarget {
    pub(crate) fn display_label<'a>(&'a self, local_id: &'a str) -> &'a str {
        match self {
            Self::Local => local_id,
            Self::Peer(id) => id.as_str(),
        }
    }
}

/// Decoded-ready PNG frame delivered directly from the backend to CPUI without base64 overhead.
#[derive(Debug, Clone)]
pub(crate) struct ScreenshotFrame {
    pub(crate) request_id: u64,
    pub(crate) target: UiTarget,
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
    TableDrawer {
        active: bool,
        edge: Edge,
    },
    TableDrawerApproach {
        edge: Edge,
        inside: bool,
    },
    TableDrawerAtPointer {
        edge: Edge,
        point: (f32, f32),
    },
    TableDrawerToggle {
        edge: Edge,
    },
    TableDrawerPeek {
        circle_id: String,
        summary: String,
    },
    TableThumbnail {
        key: String,
        index: usize,
        width: u32,
        height: u32,
        rgba: Vec<u8>,
    },
    OpenUpdateDialog,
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
    SetWinElevatedInput {
        enabled: bool,
    },
    ReconnectWinElevatedInput,
    RunNetDoctor,
    SetConfig {
        device_id: Option<String>,
        peer_side: Option<String>,
        allow_agent: Option<bool>,
        edge_dwell_ms: Option<u64>,
        target_device_id: Option<String>,
        auto_listen: Option<bool>,
        minimize_to_tray: Option<bool>,
    },
    UpdateDevicePosition {
        device_id: String,
        generation: u64,
        origin_x_mm: f32,
        origin_y_mm: f32,
    },
    PlacePeerRelative {
        device_id: String,
        generation: u64,
        edge: String,
    },
    StartListen {
        port: Option<u16>,
    },
    StopListen,
    SetVisibility {
        mode: String,
    },
    EnableTemporaryPairing {
        duration_secs: u64,
    },
    CancelTemporaryPairing,
    ConnectPeer {
        target: String,
        expected_fingerprint: Option<String>,
        remember_trust: bool,
    },
    JoinPersonal {
        addr: String,
        code: String,
    },
    PausePersonal {
        fingerprint: String,
        paused: bool,
    },
    RemovePersonal {
        fingerprint: String,
    },
    LeavePersonal,
    RetryPersonalSave,
    DisconnectPeer {
        device_id: String,
    },
    ApprovePendingInbound {
        pending_id: String,
        remember: bool,
        relation: PeerRelation,
        circle_ids: Vec<String>,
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
    SetPeerCircles {
        fingerprint: String,
        circle_ids: Vec<String>,
    },
    SetLocalProfile {
        owner_label: Option<String>,
        device_mode: Option<DeviceMode>,
    },
    CreateCircle {
        name: String,
        preset: CirclePreset,
    },
    InvitePeerToCircle {
        circle_id: String,
        device_id: String,
        addr: Option<String>,
        fingerprint: Option<String>,
    },
    RespondCircleInvite {
        pending_invite_id: String,
        accept: bool,
        as_shared_device: bool,
    },
    LeaveCircle {
        circle_id: String,
    },
    RemoveTableParty {
        circle_id: String,
        party: String,
    },
    RemoveCircleMemberSpace {
        circle_id: String,
        space_pubkey_b64: String,
    },
    ReleaseControlLease,
    PublishTableFiles {
        circle_id: String,
        paths: Vec<String>,
        note: Option<String>,
        drop_pos: Option<[f32; 2]>,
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
        drop_pos: Option<[f32; 2]>,
    },
    StageTableItem {
        circle_id: String,
        payload_id: u64,
        from: String,
        created_at_ms: u64,
        reply: unbezel_runtime::DropReply,
    },
    TakeTableItem {
        circle_id: String,
        payload_id: u64,
        from: String,
    },
    RemoveTableItem {
        from: String,
        circle_id: String,
        payload_id: u64,
    },
    SetTableItemPosition {
        key: String,
        x: f32,
        y: f32,
    },
    ClearTableItemPositions { circle_id: String },
    SetTableDrawer {
        edge: Edge,
        mode: DrawerMode,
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
        target: UiTarget,
        max_width: Option<u32>,
        request_id: u64,
    },
    RemoteClick {
        target: UiTarget,
        x_px: f32,
        y_px: f32,
        button: Option<String>,
        count: Option<u8>,
    },
    RemoteType {
        target: UiTarget,
        text: String,
    },
    ClipboardRead {
        target: UiTarget,
    },
    ClipboardWrite {
        target: UiTarget,
        text: String,
    },
    PublishLocalClipboard,
    PasteRemoteClipboard,
    SendFiles {
        recipient: crate::state::FileRecipient,
        paths: Vec<String>,
    },
    PickAndSendFiles {
        recipient: crate::state::FileRecipient,
    },
    TakeShelfItem {
        payload_id: u64,
        from: Option<String>,
    },
    DismissParkedShelf {
        payload_id: u64,
    },
    OpenInbox,
    PickInboxDir,
    ResetInboxDir,
    TableSaveFinished(Result<PathBuf, String>),
    SyncTable(String),
    RevealTablePath(PathBuf),
    RevealFile {
        id: u64,
    },
    NotifyMinimizedToTray,
    CheckForUpdates {
        manual: bool,
        include_peers: bool,
    },
    InstallUpdates(Vec<UpdateTarget>),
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
    supports_tables: bool,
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
    elapsed_ms: u64,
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
    personal_pair: bool,
    pending_id: String,
    device_id: String,
    platform: Platform,
    fingerprint: String,
    remote_addr: String,
    received_at_ms: u64,
    owner_label: String,
    suggested_relation: PeerRelation,
    suggested_circles: Vec<String>,
}

struct PendingInboundSession {
    pending_id: String,
    listener_gen: u64,
    device_id: String,
    platform: Platform,
    fingerprint: String,
    remote_addr: String,
    received_at_ms: u64,
    owner_label: String,
    space_fp: String,
    suggested_relation: PeerRelation,
    suggested_circles: Vec<String>,
    session: PeerSession,
}

#[derive(Debug, Clone, Serialize)]
struct PendingCircleInviteDto {
    pending_invite_id: String,
    invite_id: u64,
    circle_id: String,
    circle_name: String,
    preset: CirclePreset,
    inviter_device_id: String,
    inviter_owner: String,
    inviter_fingerprint: String,
    remote_addr: String,
    expires_at_ms: Option<u64>,
    received_at_ms: u64,
}

enum PendingCircleInviteSource {
    ConnectedPeer(DeviceId),
    InboundSession {
        session: Box<PeerSession>,
        listener_gen: u64,
    },
}

struct PendingInboundCircleInvite {
    pending_invite_id: String,
    offer: CircleInviteOffer,
    inviter_device_id: String,
    inviter_fingerprint: String,
    remote_addr: String,
    received_at_ms: u64,
    source: PendingCircleInviteSource,
}

impl PendingInboundCircleInvite {
    fn close_if_inbound(self, reason: &str) {
        if let PendingCircleInviteSource::InboundSession { session, .. } = self.source {
            session.close(reason);
        }
    }

    fn is_inbound_session(&self) -> bool {
        matches!(self.source, PendingCircleInviteSource::InboundSession { .. })
    }
}

#[derive(Debug, Clone, Serialize)]
struct PendingOutboundCircleInvite {
    invite_id: u64,
    circle_id: String,
    circle_name: String,
    #[serde(skip)]
    expires_at_ms: Option<u64>,
    target_device_id: String,
    target_fingerprint: String,
    sent_at_ms: u64,
    #[serde(skip)]
    via_hub: bool,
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ListenerStopMode {
    Running,
    /// Stop accepting new inbound sessions while keeping QUIC endpoints alive for existing peers.
    PauseKeepSessions,
    /// Close the listener endpoints and terminate all sessions served by them.
    CloseAll,
}

struct ListenerHandle {
    listener_gen: u64,
    stop_tx: watch::Sender<ListenerStopMode>,
    join: JoinHandle<Option<QuicNode>>,
}

enum InternalEvent {
    Tea(Value),
    PersonalReady {
        session_gen: u64,
        listener_gen: Option<u64>,
        manual: bool,
        dial: Option<String>,
        result: Result<PeerSession, String>,
    },
    ListenerReady {
        session_gen: u64,
        listener_gen: u64,
        listen_addr: Option<String>,
        bound_port: u16,
    },
    ListenerStopped {
        session_gen: u64,
        listener_gen: u64,
        error: Option<String>,
    },
    SessionAccepted {
        session_gen: u64,
        listener_gen: u64,
        session: PeerSession,
    },
    InboundVersionMismatch {
        session_gen: u64,
        listener_gen: u64,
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
    OutboundCircleInviteConnected {
        session_gen: u64,
        invite_id: u64,
        session: PeerSession,
        reply: CircleInviteReply,
    },
    OutboundCircleInviteFailed {
        session_gen: u64,
        invite_id: u64,
        target_device_id: String,
        error: String,
        version_mismatch: Option<(String, u16, u16)>,
    },
    OutboundSpaceAttestedConnected {
        session_gen: u64,
        session: PeerSession,
    },
    OutboundSpaceAttestedFailed {
        session_gen: u64,
        fingerprint: String,
    },
    FilesPicked {
        recipient: crate::state::FileRecipient,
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
        drop_pos: Option<[f32; 2]>,
        result: Result<SharedTableItem, String>,
    },
    InboxDirPicked {
        path: PathBuf,
    },
    UpdateCheckFinished {
        manual: bool,
        requester: Option<Requester>,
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
    WinElevatedOpFinished {
        op_id: u64,
        action: &'static str,
        enabled_target: Option<bool>,
        status: WindowsElevatedInputStatus,
        result: Result<(), String>,
    },
    Hub(HubNotification),
}

struct BackendState {
    personal: PersonalSpace,
    tea: tea::Tea,
    personal_revision: u64,
    personal_attempts: HashMap<String, personal::Retry>,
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
    paused_peers: std::collections::HashSet<String>,
    reconnect_paused: bool,
    listener: Option<ListenerHandle>,
    retired_listener_nodes: Vec<(u64, QuicNode)>,
    peer_listener_gen: HashMap<String, u64>,
    listening: bool,
    listen_port: u16,
    listen_addr: Option<String>,
    listen_error: Option<String>,
    listener_gen: u64,
    temp_pairing_until_ms: Option<u64>,
    launch_auto_listen: bool,
    launch_port: u16,
    pending_listen_replies: Vec<oneshot::Sender<Result<Value, String>>>,
    connecting_count: usize,
    connected_peers: Vec<HubPeerSnapshot>,
    peer_fingerprints: HashMap<String, String>,
    pending_inbound: Vec<PendingInboundSession>,
    pending_circle_invites: Vec<PendingInboundCircleInvite>,
    pending_outbound_circle_invites: Vec<PendingOutboundCircleInvite>,
    next_pending_id: u64,
    next_circle_invite_id: u64,
    session_gen: u64,
    active_focus: String,
    focus_reason: String,
    control_lease: ControlLeaseInfo,
    discovered: HashMap<String, PeerCardDto>,
    last_offer: Option<ClipboardOfferDto>,
    parked_shelf: Vec<ParkedShelfDto>,
    shelf_files: Vec<ShelfLandingDto>,
    shared_table_items: Vec<SharedTableItem>,
    table_transfers: HashMap<String, table::Transfer>,
    table_saved_paths: HashMap<(DeviceId, PayloadId, u64), HashMap<String, PathBuf>>,
    version_mismatches: Vec<VersionMismatchDto>,
    last_mismatch_toast_ms: HashMap<(String, u16), u64>,
    next_shelf_file_id: u64,
    recent_logs: VecDeque<LogEntryDto>,
    log_store: Arc<UnbezelLogStore>,
    win_elevated_op_lock: Arc<tokio::sync::Mutex<()>>,
    win_elevated_op_seq: u64,
    win_elevated_active_op: Option<u64>,
    updating_for_restart: bool,
    local_attest_tx: watch::Sender<Option<SpaceAttestation>>,
    auto_circle_connect_attempts: HashMap<String, tokio::time::Instant>,
    local_update: DeviceUpdateStatus,
    cached_release: Option<AvailableRelease>,
    peer_updates: HashMap<String, DeviceUpdateStatus>,
    update_in_flight: bool,
    update_channel: String,
    pending_layout_broadcast: bool,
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
    let (identity, personal, mut space_identity) = match personal::open(&config) {
        Ok(identities) => identities,
        Err(error) => {
            let _ = proxy.send_event(UiPushEvent::Json(json!({
                "type": "toast",
                "data": {"level": "error", "title": "无法读取设备身份或名册",
                         "message": format!("{error}。请恢复原文件后重启。"), "action_tab": null}
            }).to_string()));
            return;
        }
    };
    if config.owner_label.trim().is_empty() {
        config.owner_label.clone_from(&space_identity.owner_label);
    } else {
        space_identity.owner_label.clone_from(&config.owner_label);
    }
    space_identity.device_mode = config.device_mode;
    let _ = space_identity.save_to_file(&default_space_path());
    let now_init = now_epoch_ms();
    let startup_reconcile = config.reconcile_circle_memberships(now_init);
    if startup_reconcile.policy_changed {
        let _ = config.save();
    }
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
    let fingerprint = identity.fingerprint().to_string();
    let trust_store = build_trust_store_from_config(&config);
    let inbox_dir = config.resolved_inbox_dir();
    let agent_fallback_inbox = default_inbox_dir();
    let _ = std::fs::create_dir_all(&inbox_dir);
    let _ = std::fs::create_dir_all(&agent_fallback_inbox);
    let cli_path = detect_cli_executable_path();
    tokio::task::spawn_blocking(init_local_tz_offset);

    let log_store = Arc::new(UnbezelLogStore::with_file(default_log_file_path()));
    let daemon_state = Arc::new(DaemonControlState::new(
        local_device.clone(),
        config.allow_agent,
        None,
    ));
    *daemon_state.log_store.write().await = Arc::clone(&log_store);
    *daemon_state.local_fingerprint.write().await = fingerprint.clone();
    // Keep remote agent file-access fallback pinned to the dedicated Unbezel default folder,
    // decoupled from any user-selected Shelf receive directory (e.g. ~/Documents).
    *daemon_state.inbox_dir.write().await = agent_fallback_inbox;
    // Granular permission_policy is authoritative (legacy migration already ran once in AppConfig::load).
    *daemon_state.permission_policy.write().await = config.permission_policy.clone();
    daemon_state
        .audit
        .load_revoked_callers(config.revoked_callers.iter().cloned());

    let (app_ipc_tx, mut app_ipc_rx) = mpsc::unbounded_channel::<AppIpcRequest>();
    *daemon_state.personal.write().await = Some(personal.clone());
    *daemon_state.app_ipc.write().await = Some(app_ipc_tx);

    let ipc_guard = start_ipc_server(Arc::clone(&daemon_state), 0, default_control_path())
        .await
        .ok();
    let ctl_port = ipc_guard.as_ref().map_or(0, |g| g.info.port);

    let (disc_tx, mut disc_rx) = mpsc::unbounded_channel();
    let discovery = start_lan_discovery(&default_id, disc_tx);

    let (internal_tx, mut internal_rx) = mpsc::unbounded_channel::<InternalEvent>();
    let initial_space_attest = space_identity
        .sign_device_attestation(&identity.fingerprint().full_hex())
        .ok();
    let (local_attest_tx, _initial_attest_rx) = watch::channel(initial_space_attest);
    let peer_side = parse_edge(&config.peer_side);
    let allow_agent = config.allow_agent;
    let edge_dwell_ms = config.edge_dwell_ms;

    let tea = tea::Tea::open(
        personal.clone(),
        &local_device,
        inbox_dir.clone(),
        internal_tx.clone(),
    );
    tea.engine.snapshot();
    let mut st = BackendState {
        tea,
        personal,
        personal_revision: u64::MAX,
        personal_attempts: HashMap::new(),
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
        paused_peers: std::collections::HashSet::new(),
        reconnect_paused: false,
        listener: None,
        retired_listener_nodes: Vec::new(),
        peer_listener_gen: HashMap::new(),
        listening: false,
        listen_port: 0,
        listen_addr: None,
        listen_error: None,
        listener_gen: 0,
        temp_pairing_until_ms: None,
        launch_auto_listen: launch_opts.auto_listen,
        launch_port: launch_opts.port,
        pending_listen_replies: Vec::new(),
        connecting_count: 0,
        connected_peers: Vec::new(),
        peer_fingerprints: HashMap::new(),
        pending_inbound: Vec::new(),
        pending_circle_invites: Vec::new(),
        pending_outbound_circle_invites: Vec::new(),
        next_pending_id: 1,
        next_circle_invite_id: 1,
        session_gen: 1,
        active_focus: default_id.clone(),
        focus_reason: "初始状态".to_owned(),
        control_lease: ControlLeaseInfo::default(),
        discovered: HashMap::new(),
        last_offer: None,
        parked_shelf: Vec::new(),
        shelf_files: Vec::new(),
        shared_table_items: initial_table_items,
        table_transfers: HashMap::new(),
        table_saved_paths: HashMap::new(),
        version_mismatches: Vec::new(),
        last_mismatch_toast_ms: HashMap::new(),
        next_shelf_file_id: 1,
        recent_logs: VecDeque::with_capacity(80),
        log_store,
        win_elevated_op_lock: Arc::new(tokio::sync::Mutex::new(())),
        win_elevated_op_seq: 0,
        win_elevated_active_op: None,
        updating_for_restart: false,
        local_attest_tx,
        auto_circle_connect_attempts: HashMap::new(),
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
        update_channel: "stable".into(),
        pending_layout_broadcast: false,
        internal_tx,
    };

    for item in st.shared_table_items.clone() {
        st.ensure_layout(&item);
    }
    st.try_init_platform().await;
    maybe_auto_start_listener(&mut st).await;

    let mut perm_tick = time::interval(Duration::from_secs(2));
    perm_tick.set_missed_tick_behavior(MissedTickBehavior::Skip);

    let mut reconnect_tick = time::interval(Duration::from_millis(500));
    reconnect_tick.set_missed_tick_behavior(MissedTickBehavior::Skip);

    let mut update_tick = background_update_timer(time::Instant::now());

    st.refresh_personal();
    st.push_diag_log(
        "info",
        "app",
        &format!(
            "Unbezel 就绪 | 本机={} ({:?}) {}x{}px | 控制端口 127.0.0.1:{}",
            st.local_device.id,
            st.local_device.platform,
            st.local_device.display.pixel_width,
            st.local_device.display.pixel_height,
            st.ctl_port
        ),
    );

    let mut reports = st.personal.report_revision();
    let mut expiry = time::interval(Duration::from_secs(30));
    expiry.set_missed_tick_behavior(MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            _ = expiry.tick() => st.push_state(),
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
            _ = update_tick.tick(), if st.config.auto_check_updates => {
                if !st.update_in_flight && !st.updating_for_restart {
                    start_local_update_check(&mut st, false, None);
                }
            }
            _ = reconnect_tick.tick() => {
                drive_auto_reconnect(&mut st);
                if reports != st.personal.report_revision() {
                    reports = st.personal.report_revision();
                    st.push_state();
                }
                st.sample_table_transfers();
            }
            _ = perm_tick.tick() => {
                let perms = check_os_permissions();
                if perms.accessibility && !st.platform_ready {
                    st.try_init_platform().await;
                    maybe_auto_start_listener(&mut st).await;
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
                st.refresh_listen_addr_if_changed();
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
                    let default_inbox = default_inbox_dir();
                    let mut cfg = HubConfig::new(self.peer_side, default_inbox.clone());
                    cfg.personal_space = Some(self.personal.clone());
                    cfg.allow_agent = self.allow_agent;
                    cfg.permission_policy = self.config.permission_policy.clone();
                    cfg.local_fingerprint.clone_from(&self.fingerprint);
                    cfg.device_mode = self.config.device_mode;
                    cfg.owner_label.clone_from(&self.config.owner_label);
                    cfg.circle_ids = self.config.circle_ids();
                    cfg.circle_names = self.config.circles.iter().map(|c| (c.circle_id.clone(), c.name.clone())).collect();
                    cfg.table_drawer_edge = match self.config.table_drawer_mode {
                        DrawerMode::Off => None,
                        _ => parse_drawer_edge(&self.config.table_drawer_edge),
                    };
                    cfg.engine_config.resistance.dwell_ms = self.edge_dwell_ms;
                    cfg.log_store = Some(Arc::clone(&self.log_store));
                    match DeskHubRuntime::spawn(self.local_device.clone(), services, rx, cfg) {
                        Ok(mut handle) => {
                            let client = handle.client();
                            if self.inbox_dir != default_inbox {
                                let _ = client.send(HubCommand::SetInboxDir {
                                    path: self.inbox_dir.clone(),
                                });
                            }
                            for persisted in &self.config.local_table_items {
                                let _ = client.send(HubCommand::RestoreLocalTableItem {
                                    item: persisted.item.clone(),
                                    files: persisted.files.clone(),
                                });
                                if let Some(layout) = self.config.table_layouts.get(&table::layout_key(&persisted.item)) {
                                    let _ = client.send(HubCommand::TableMetadata(persisted.item.metadata(unbezel_proto::TableContent::Layout(layout.clone()))));
                                }
                                let paths: Vec<PathBuf> =
                                    persisted.files.iter().map(|(_, p)| p.clone()).collect();
                                if !paths.is_empty() {
                                    let key = format!(
                                        "{}:{}",
                                        persisted.item.source.as_str(),
                                        persisted.item.id.0
                                    );
                                    spawn_table_thumbnails_for_paths(
                                        key,
                                        paths,
                                        self.proxy.clone(),
                                        Some((client.clone(), persisted.item.clone())),
                                    );
                                }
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
                            self.push_diag_log(
                                "ok",
                                "platform",
                                "原生输入捕获与多机跨屏引擎初始化成功",
                            );
                            self.spawn_startup_win_elevated_connect();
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

    fn alloc_win_elevated_op(&mut self) -> u64 {
        self.win_elevated_op_seq = self.win_elevated_op_seq.saturating_add(1);
        let id = self.win_elevated_op_seq;
        self.win_elevated_active_op = Some(id);
        id
    }

    fn spawn_startup_win_elevated_connect(&mut self) {
        if !(cfg!(target_os = "windows") && self.config.win_elevated_input) {
            return;
        }
        if self.updating_for_restart || self.win_elevated_active_op.is_some() {
            return;
        }
        let op_id = self.alloc_win_elevated_op();
        let tx = self.internal_tx.clone();
        let op_lock = Arc::clone(&self.win_elevated_op_lock);
        tokio::spawn(async move {
            let _guard = op_lock.lock().await;
            let (status, result) = tokio::task::spawn_blocking(|| {
                let st = refresh_windows_elevated_input_status();
                if st.process_elevated || st.helper_connected {
                    return (st, Ok(()));
                }
                if !st.task_installed {
                    return (
                        st,
                        Err("未找到管理员输入助手任务计划，请在「系统权限」重新开启".to_owned()),
                    );
                }
                let res = connect_windows_elevated_input().map_err(|e| e.to_string());
                (refresh_windows_elevated_input_status(), res)
            })
            .await
            .unwrap_or_else(|e| {
                (
                    windows_elevated_input_status(),
                    Err(format!("startup helper task panicked: {e}")),
                )
            });
            let _ = tx.send(InternalEvent::WinElevatedOpFinished {
                op_id,
                action: "startup_connect",
                enabled_target: None,
                status,
                result,
            });
        });
    }

    #[allow(clippy::too_many_lines)]
    fn expire_pending_timers(&mut self) {
        let now = now_epoch_ms();
        let mut changed = false;

        let mut kept = Vec::with_capacity(self.pending_inbound.len());
        let mut expired = Vec::new();
        let mut disconnected = Vec::new();
        for item in self.pending_inbound.drain(..) {
            if item.session.is_closed() {
                disconnected.push(item);
            } else if now.saturating_sub(item.received_at_ms) >= PENDING_INBOUND_TTL_MS {
                expired.push(item);
            } else {
                kept.push(item);
            }
        }
        self.pending_inbound = kept;
        for item in disconnected {
            self.push_log(
                "info",
                &format!(
                    "待确认接入请求已由对端关闭：{}（配对码 {}）",
                    item.device_id, item.fingerprint
                ),
            );
            changed = true;
        }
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

        let mut kept_invites = Vec::with_capacity(self.pending_circle_invites.len());
        let mut expired_invites = Vec::new();
        for item in self.pending_circle_invites.drain(..) {
            if now.saturating_sub(item.received_at_ms) >= PENDING_INBOUND_TTL_MS
                || item.offer.is_expired(now)
            {
                expired_invites.push(item);
            } else {
                kept_invites.push(item);
            }
        }
        self.pending_circle_invites = kept_invites;
        for item in expired_invites {
            let circle_name = item.offer.name.clone();
            let inviter = item.inviter_device_id.clone();
            item.close_if_inbound("circle invite timed out");
            self.push_log(
                "warn",
                &format!("来自 `{inviter}` 的茶几「{circle_name}」邀请已超时关闭"),
            );
            changed = true;
        }

        let mut kept_outbound = Vec::with_capacity(self.pending_outbound_circle_invites.len());
        let mut timed_out_outbound = Vec::new();
        for item in self.pending_outbound_circle_invites.drain(..) {
            if now.saturating_sub(item.sent_at_ms) >= PENDING_INBOUND_TTL_MS + 5_000 {
                timed_out_outbound.push(item);
            } else {
                kept_outbound.push(item);
            }
        }
        self.pending_outbound_circle_invites = kept_outbound;
        for item in timed_out_outbound {
            self.push_log(
                "warn",
                &format!(
                    "发往 `{}` 的茶几「{}」邀请已超时（对方未在 60 秒内确认）",
                    item.target_device_id, item.circle_name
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

        // Expire temporary pairing window (M3) and auto-restore strict trusted-only mode.
        if let Some(until) = self.temp_pairing_until_ms {
            if now >= until {
                self.temp_pairing_until_ms = None;
                if self.config.require_trusted_pairing {
                    self.trust_store.sync_approved_codes(self.approved_codes());
                    self.trust_store.set_mode(TrustMode::PinnedOnly);
                    for pending in self.pending_inbound.drain(..) {
                        pending.session.close("temporary pairing window expired");
                    }
                    self.close_untrusted_inbound_circle_invites("temporary pairing window expired");
                    self.push_log(
                        "info",
                        "临时配对窗口已到期，已自动恢复「仅允许已配对设备」模式",
                    );
                    self.push_toast(
                        "info",
                        "已恢复仅允许已配对设备",
                        "临时邀请窗口已结束，未配对设备接入将重新拦截。",
                        None,
                    );
                }
                changed = true;
            } else {
                // Keep UI countdown fresh every tick while temporary window is open.
                changed = true;
            }
        }

        // Sweep expired Guest circles, temporary grants, and table items at runtime so 24h TTL
        // revokes SharedDevice input_control & temporary trust cleanly.
        let reconcile = self.config.reconcile_circle_memberships(now);
        if !reconcile.expired_circle_ids.is_empty()
            || !reconcile.revoked_fingerprints.is_empty()
            || reconcile.policy_changed
        {
            let expired_count = reconcile.expired_circle_ids.len();
            let revoked_count = reconcile.revoked_fingerprints.len();
            let _ = self.persist_config();
            self.apply_circle_reconcile(&reconcile);
            if expired_count > 0 || revoked_count > 0 {
                self.push_log(
                    "info",
                    &format!(
                        "已自动清理 {expired_count} 个到期临时茶几，回收 {revoked_count} 个临时设备授权"
                    ),
                );
            }
            changed = true;
        } else {
            let before_shared = self.shared_table_items.len();
            self.shared_table_items.retain(|t| !t.is_expired(now));
            if self.shared_table_items.len() != before_shared {
                changed = true;
            }
        }

        if changed {
            self.push_state();
        }
    }

    fn effective_require_trusted_pairing(&self) -> bool {
        self.config.require_trusted_pairing && self.temp_pairing_until_ms.is_none()
    }

    fn temp_pairing_remaining_secs(&self, now_ms: u64) -> u64 {
        self.temp_pairing_until_ms
            .map_or(0, |until| until.saturating_sub(now_ms).div_ceil(1000))
    }

    fn refresh_listen_addr_if_changed(&mut self) {
        if !self.listening || self.listen_port == 0 {
            return;
        }
        let fresh = unbezel_transport::discovery::detect_local_lan_ipv4()
            .map(|ip| format!("{ip}:{}", self.listen_port));
        if fresh != self.listen_addr {
            self.listen_addr = fresh;
            if self.listen_addr.is_some() {
                self.refresh_discovery_advertisement();
            }
            self.push_state();
        }
    }

    fn apply_circle_reconcile(&mut self, res: &ReconcileCirclesResult) {
        let now = now_epoch_ms();
        let active_cids = self.config.circle_ids();
        self.shared_table_items
            .retain(|t| active_cids.contains(&t.circle_id) && !t.is_expired(now));

        for fp in &res.revoked_fingerprints {
            self.trust_store.unapprove_code(fp);
            let victims: Vec<String> = self
                .peer_fingerprints
                .iter()
                .filter(|(_, pfp)| pfp.eq_ignore_ascii_case(fp))
                .map(|(id, _)| id.clone())
                .collect();
            self.reconnect_targets.retain(|id, t| {
                !victims.contains(id)
                    && !t
                        .expected_fingerprint
                        .as_deref()
                        .is_some_and(|rfp| rfp.eq_ignore_ascii_case(fp))
            });
            if let Some(ref hub) = self.hub_client {
                for dev_id in &victims {
                    let _ = hub.send(HubCommand::RemovePeer {
                        device_id: DeviceId::new(dev_id.as_str()),
                    });
                }
            }
        }

        self.sync_hub_profile_and_policies();
        self.refresh_discovery_advertisement();
    }

    fn sign_local_space_attestation(&self) -> Option<SpaceAttestation> {
        self.space_identity
            .sign_device_attestation(&self.identity.fingerprint().full_hex())
            .ok()
    }

    fn refresh_local_space_attestation(&self) {
        let _ = self.local_attest_tx.send(self.sign_local_space_attestation());
    }

    fn build_space_sync_message(&self, include_personal: bool) -> Option<SpaceSyncMessage> {
        let attestation = self.sign_local_space_attestation()?;
        let personal = if include_personal && self.config.device_mode == DeviceMode::Personal {
            let space_pubkey_b64 = self.space_identity.public_key_raw_b64().ok()?;
            let circle_count = self.config.circles.len() as u32;
            let member_space_count = self
                .config
                .circles
                .iter()
                .map(|c| c.member_spaces.len() as u32)
                .sum();
            let circles = self
                .config
                .circles
                .iter()
                .map(CircleMembership::to_sync_entry)
                .collect();
            let mut left_circles: Vec<(String, u64)> = self
                .config
                .left_circles
                .iter()
                .map(|(k, &v)| (k.clone(), v))
                .collect();
            left_circles.sort_by(|a, b| a.0.cmp(&b.0));
            Some(PersonalSpaceSync {
                space_fp: self.space_identity.space_fp.clone(),
                space_pubkey_b64,
                space_key_der_b64: self.space_identity.key_der_b64.clone(),
                owner_label: self.config.owner_label.clone(),
                circle_count,
                member_space_count,
                circles,
                left_circles,
            })
        } else {
            None
        };
        Some(SpaceSyncMessage {
            attestation,
            personal,
        })
    }

    fn send_space_sync_to_peer(&self, peer_id: &DeviceId) {
        if self.personal.has_history() {
            return;
        }
        let Some(ref hub) = self.hub_client else {
            return;
        };
        let is_personal = self.peer_relation_for_device(peer_id.as_str()) == PeerRelation::Personal;
        if let Some(msg) = self.build_space_sync_message(is_personal) {
            let _ = hub.send_space_sync(peer_id.clone(), msg);
        }
    }

    fn broadcast_space_sync_to_peers(&self, personal_only: bool, skip_peer: Option<&DeviceId>) {
        let peer_ids: Vec<DeviceId> = self
            .connected_peers
            .iter()
            .map(|p| p.device.id.clone())
            .collect();
        for pid in peer_ids {
            if skip_peer.is_some_and(|s| s == &pid) {
                continue;
            }
            if personal_only && self.peer_relation_for_device(pid.as_str()) != PeerRelation::Personal
            {
                continue;
            }
            self.send_space_sync_to_peer(&pid);
        }
    }

    fn screen_generation(&self, id: &str) -> Option<u64> {
        self.connected_peers.iter()
            .find(|p| p.device.id.as_str() == id && self.is_screen_peer(p))
            .map(|p| p.generation)
    }

    fn submit_screen_edit(&mut self, id: &str, generation: u64, command: HubCommand) {
        if self.screen_generation(id) != Some(generation) {
            self.push_toast("warn", "屏幕已断开", "连接已变化，请重新选择屏幕。", None);
            return;
        }
        if !self.personal.has_history() {
            self.config.layout_updated_at_ms = now_epoch_ms().max(self.config.layout_updated_at_ms.saturating_add(1));
            self.pending_layout_broadcast = true;
        }
        if let Some(hub) = &self.hub_client {
            let _ = hub.send(HubCommand::IfCurrent {
                device: DeviceId::new(id), generation, command: Box::new(command),
            });
        }
    }

    fn build_desk_layout_sync(&self) -> Option<DeskLayoutSync> {
        if self.personal.has_history() || self.config.device_mode != DeviceMode::Personal || self.config.layout_updated_at_ms == 0 {
            return None;
        }
        let mut positions = Vec::with_capacity(1 + self.connected_peers.len());
        positions.push((self.local_device.id.clone(), 0.0, 0.0));
        for peer in &self.connected_peers {
            if self.is_screen_peer(peer) {
                positions.push((
                    peer.device.id.clone(),
                    peer.origin_x_mm,
                    peer.origin_y_mm,
                ));
            }
        }
        (positions.len() >= 2).then_some(DeskLayoutSync {
            updated_at_ms: self.config.layout_updated_at_ms,
            positions,
        })
    }

    fn send_desk_layout_sync_to_peer(&self, peer_id: &DeviceId) {
        let Some(ref hub) = self.hub_client else {
            return;
        };
        if self.peer_relation_for_device(peer_id.as_str()) != PeerRelation::Personal {
            return;
        }
        if let Some(msg) = self.build_desk_layout_sync() {
            let _ = hub.send_desk_layout_sync(peer_id.clone(), msg);
        }
    }

    fn broadcast_desk_layout_sync(&self, skip_peer: Option<&DeviceId>) {
        let peer_ids: Vec<DeviceId> = self
            .connected_peers
            .iter()
            .filter(|p| self.peer_relation_for_device(p.device.id.as_str()) == PeerRelation::Personal)
            .map(|p| p.device.id.clone())
            .collect();
        for pid in peer_ids {
            if skip_peer.is_some_and(|s| s == &pid) {
                continue;
            }
            self.send_desk_layout_sync_to_peer(&pid);
        }
    }

    /// Auto-connects discovered LAN devices belonging either to our own Personal Space (same
    /// canonical Ed25519 keypair) or to an authorized member space of our active Shared Circles
    /// using mutual cryptographic Ed25519 `SpaceAttestation` (zero pairing prompt).
    #[allow(clippy::too_many_lines)]
    fn maybe_auto_connect_circle_spaces(&mut self) {
        if self.effective_require_trusted_pairing() || self.hub_client.is_none() {
            return;
        }
        let Some(local_att) = self.sign_local_space_attestation() else {
            return;
        };
        let now_ms = now_epoch_ms();
        let now_inst = tokio::time::Instant::now();
        let candidates: Vec<PeerCardDto> = self.discovered.values().cloned().collect();
        for card in candidates {
            let norm_fp = card.fingerprint.trim().to_ascii_uppercase();
            if norm_fp.is_empty() || card.space_fp.trim().is_empty() {
                continue;
            }
            if self
                .config
                .revoked_fingerprints
                .iter()
                .any(|r| r.eq_ignore_ascii_case(&norm_fp))
            {
                continue;
            }
            if self.paused_peers.contains(&card.id) {
                continue;
            }
            let already_connected = self
                .connected_peers
                .iter()
                .any(|p| p.device.id.as_str() == card.id)
                || self
                    .peer_fingerprints
                    .values()
                    .any(|fp| fp.eq_ignore_ascii_case(&norm_fp));
            if already_connected {
                continue;
            }
            let already_reconnecting = self.reconnect_targets.values().any(|t| {
                t.device_id == card.id
                    || t.expected_fingerprint
                        .as_deref()
                        .is_some_and(|fp| fp.eq_ignore_ascii_case(&norm_fp))
            });
            if already_reconnecting {
                continue;
            }
            if self
                .auto_circle_connect_attempts
                .get(&norm_fp)
                .is_some_and(|last| now_inst.saturating_duration_since(*last) < Duration::from_secs(10))
            {
                continue;
            }
            let is_same_personal_space = self.config.device_mode == DeviceMode::Personal
                && card.device_mode == DeviceMode::Personal
                && card
                    .space_fp
                    .eq_ignore_ascii_case(&self.space_identity.space_fp);
            if self.personal.has_code(&norm_fp)
                || (is_same_personal_space && self.personal.has_history())
            {
                continue;
            }
            if !is_same_personal_space
                && !self.config.has_authorized_space_fp_for_circles(
                    &card.space_fp,
                    &card.circle_ids,
                    now_ms,
                )
            {
                continue;
            }
            let addrs: Vec<SocketAddr> = card
                .addrs
                .iter()
                .filter_map(|s| s.parse::<SocketAddr>().ok())
                .collect();
            if addrs.is_empty() {
                continue;
            }
            let Ok(node) = self.ensure_client_node() else {
                return;
            };
            self.auto_circle_connect_attempts
                .insert(norm_fp.clone(), now_inst);
            let tx = self.internal_tx.clone();
            let session_gen = self.session_gen;
            let att = local_att.clone();
            tokio::spawn(async move {
                match timeout(
                    Duration::from_secs(6),
                    node.connect_best_with_space_attestation(&addrs, att),
                )
                .await
                {
                    Ok(Ok(session)) => {
                        let _ = tx.send(InternalEvent::OutboundSpaceAttestedConnected {
                            session_gen,
                            session,
                        });
                    }
                    _ => {
                        let _ = tx.send(InternalEvent::OutboundSpaceAttestedFailed {
                            session_gen,
                            fingerprint: norm_fp,
                        });
                    }
                }
            });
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

    /// Records a UI-visible log entry ONLY (never persisted to `log_store` or exposed via
    /// remote/MCP diagnostics so arbitrary user content can never leak across the diagnostic boundary).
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

    /// Explicitly allowlisted privacy-safe operational/diagnostic log entry that is BOTH shown in
    /// the local UI log viewer AND persisted to `UnbezelLogStore` (`~/.unbezel/logs/unbezel.log`)
    /// for local/remote Unbezel diagnostics. Callers MUST NEVER pass user-typed text, passwords,
    /// clipboard content, file contents, or Shared Table notes here.
    fn push_diag_log(&mut self, level: &str, subsystem: &str, message: &str) {
        self.log_store.record(level, subsystem, message);
        self.push_log(level, message);
    }

    fn push_permissions(&self) {
        let p = check_os_permissions();
        let win_elev = windows_elevated_input_status();
        self.push_event(
            "permissions",
            &json!({
                "accessibility": p.accessibility,
                "screen_recording": p.screen_recording,
                "needs_accessibility_prompt": p.needs_accessibility_prompt,
                "needs_screen_recording_prompt": p.needs_screen_recording_prompt,
                "platform_ready": self.platform_ready,
                "platform_error": self.platform_error,
                "windows_elevated": win_elev,
            }),
        );
    }

    fn push_tray_sync(&self) {
        let count = self.connected_peers.len();
        let pending = self.pending_inbound.len()
            + self.pending_circle_invites.len()
            + usize::from(self.tea.invitation.is_some());
        let status_text = if pending > 0 {
            format!("Unbezel · 有 {pending} 条待确认请求")
        } else if count > 0 {
            format!("Unbezel · 已连接 {count} 台设备")
        } else if self.listening && self.config.require_trusted_pairing {
            "Unbezel · 仅允许已配对设备".to_owned()
        } else if let Some(ref addr) = self.listen_addr {
            format!("Unbezel · 可被发现 ({addr})")
        } else if self.listening {
            "Unbezel · 正在准备局域网发现…".to_owned()
        } else {
            "Unbezel · 已暂停接收新连接".to_owned()
        };
        let tooltip = if pending > 0 {
            format!("Unbezel — 有 {pending} 台新设备请求接入，请点击核对")
        } else if count > 0 {
            format!("Unbezel — 已连接 {count} 台设备（焦点：{}）", self.active_focus)
        } else if let Some(ref addr) = self.listen_addr {
            format!("Unbezel — 局域网可被发现 ({addr})")
        } else {
            "Unbezel — 点击打开主窗口".to_owned()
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

    fn peer_fingerprint_for_device(&self, device_id: &str) -> Option<String> {
        self.peer_fingerprints
            .get(device_id)
            .map(String::as_str)
            .or_else(|| {
                self.connected_peers
                    .iter()
                    .find(|p| p.device.id.as_str() == device_id)
                    .map(|p| p.fingerprint.as_str())
            })
            .map(|raw| raw.trim().to_ascii_uppercase())
            .filter(|s| !s.is_empty())
    }

    fn peer_relation_for_device(&self, device_id: &str) -> PeerRelation {
        let Some(fp) = self.peer_fingerprint_for_device(device_id) else {
            return PeerRelation::CircleMember;
        };
        if self.personal.allows(&fp.to_ascii_lowercase()) {
            return PeerRelation::Personal;
        }
        if let Some(profile) = self.config.peer_profiles.get(&fp) {
            return profile.relation;
        }
        if self
            .config
            .trusted_fingerprints
            .keys()
            .any(|k| k.eq_ignore_ascii_case(&fp))
        {
            PeerRelation::Personal
        } else {
            PeerRelation::CircleMember
        }
    }

    fn is_screen_peer(&self, peer: &HubPeerSnapshot) -> bool {
        if !peer.connected || !peer.device.role.accepts_edge_crossing() {
            return false;
        }
        let fp = self
            .peer_fingerprints
            .get(peer.device.id.as_str())
            .map_or(peer.fingerprint.as_str(), String::as_str)
            .trim()
            .to_ascii_uppercase();
        self.config.peer_profiles.get(&fp).is_none_or(|profile| {
            profile.relation != PeerRelation::CircleMember && profile.policy.input_control
        })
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
                personal_pair: item.session.personal_link() == Some(PersonalLink::Pair),
                pending_id: item.pending_id.clone(),
                device_id: item.device_id.clone(),
                platform: item.platform,
                fingerprint: item.fingerprint.clone(),
                remote_addr: item.remote_addr.clone(),
                received_at_ms: item.received_at_ms,
                owner_label: item.owner_label.clone(),
                suggested_relation: item.suggested_relation,
                suggested_circles: item.suggested_circles.clone(),
            })
            .collect();

        let pending_circle_invites: Vec<PendingCircleInviteDto> = self
            .pending_circle_invites
            .iter()
            .map(|item| PendingCircleInviteDto {
                pending_invite_id: item.pending_invite_id.clone(),
                invite_id: item.offer.invite_id,
                circle_id: item.offer.circle_id.clone(),
                circle_name: item.offer.name.clone(),
                preset: item.offer.preset,
                inviter_device_id: item.inviter_device_id.clone(),
                inviter_owner: item.offer.inviter_owner.clone(),
                inviter_fingerprint: item.inviter_fingerprint.clone(),
                remote_addr: item.remote_addr.clone(),
                expires_at_ms: item.offer.expires_at_ms,
                received_at_ms: item.received_at_ms,
            })
            .collect();

        let circles_json: Vec<Value> = self
            .config
            .circles
            .iter()
            .filter(|c| tea::raw(&c.circle_id).is_none())
            .map(|c| {
                json!({
                    "circle_id": c.circle_id,
                    "name": c.name,
                    "preset": c.preset,
                    "created_at_ms": c.created_at_ms,
                    "expires_at_ms": c.expires_at_ms,
                    "member_spaces": c.member_spaces,
                })
            })
            .collect();

        let table_items_json: Vec<Value> = self
            .shared_table_items
            .iter()
            .filter(|item| tea::raw(&item.circle_id).is_none())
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
                let local_paths: Vec<String> = if is_text {
                    Vec::new()
                } else if is_local && let Some(p) = self.config.local_table_items.iter()
                    .find(|p| p.item.id == item.id && p.item.created_at_ms == item.created_at_ms) {
                    collapse_drag_paths(&p.files)
                        .into_iter()
                        .filter(|p| p.exists())
                        .map(|p| p.display().to_string())
                        .collect()
                } else {
                    // Preserve manifest order. A partial batch is not a draggable local copy.
                    self.table_saved_paths
                        .get(&(item.source.clone(), item.id, item.created_at_ms))
                        .and_then(|saved| {
                            files
                                .iter()
                                .map(|name| {
                                    saved
                                        .get(name)
                                        .filter(|p| p.is_file())
                                        .map(|p| p.display().to_string())
                                })
                                .collect::<Option<Vec<_>>>()
                        })
                        .unwrap_or_default()
                };
                let layout = self.config.table_layouts.get(&table::layout_key(item));
                let transfer = self.table_transfers.get(&table::layout_key(item));
                json!({
                    "transfer_label": transfer.map(|t| t.label.as_str()),
                    "transfer_fraction": transfer.map_or(0.0, |t| t.fraction),
                    "slot": layout.map(|l| l.slot),
                    "revision": layout.map_or(0, |l| l.revision),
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
                    "local_paths": local_paths,
                    "total_bytes": item.total_bytes,
                    "created_at_ms": item.created_at_ms,
                    "expires_at_ms": item.expires_at_ms,
                    "source_online": source_online,
                })
            })
            .collect();

        let mut snapshot = json!({
            "os": std::env::consts::OS,
            "app_version": APP_VERSION,
            "protocol_version": PROTOCOL_VERSION,
            "version_mismatches": self.version_mismatches,
            "local_device": self.local_device,
            "fingerprint": self.fingerprint,
            "owner_label": self.config.owner_label,
            "space_fp": self.space_identity.space_fp,
            "device_mode": self.config.device_mode,
            "circles": circles_json,
            "peer_profiles": self.config.peer_profiles,
            "control_lease": self.control_lease,
            "shared_table_items": table_items_json,
            "table_drawer_edge": self.config.table_drawer_edge,
            "table_drawer_mode": self.config.table_drawer_mode,
            "table_item_positions": self.shared_table_items.iter().filter_map(|item| {
                self.config.table_layouts.get(&table::layout_key(item))?.position.map(|p| (table::key(item), p))
            }).collect::<HashMap<_, _>>(),
            "lan_ip": lan_ip,
            "peer_side": format!("{:?}", self.peer_side).to_ascii_lowercase(),
            "allow_agent": self.allow_agent,
            "edge_dwell_ms": self.edge_dwell_ms,
            "auto_listen": self.config.auto_listen,
            "minimize_to_tray": self.config.minimize_to_tray,
            "ctl_port": self.ctl_port,
            "control_file": default_control_path().display().to_string(),
            "cli_path": self.cli_path,
            "inbox_dir": self.inbox_dir.display().to_string(),
            "mode": self.derived_mode(),
            "listening": self.listening,
            "listen_addr": self.listen_addr,
            "listen_error": self.listen_error,
            "connecting_count": self.connecting_count,
            "connected_peers": self.connected_peers,
            "connected_peer": first_peer.map(|p| &p.device),
            "connected_rtt_ms": first_peer.map(|p| p.rtt_ms),
            "personal_devices": self.personal.devices(),
            "personal_joined": self.personal.joined(),
            "personal_blocked": self.personal.is_blocked(),
            "pending_removals": self.personal.pending_receipts().len(),
            "peer_fingerprints": self.peer_fingerprints,
            "trusted_fingerprints": self.config.trusted_fingerprints,
            "revoked_fingerprints": self.config.revoked_fingerprints,
            "require_trusted_pairing": self.config.require_trusted_pairing,
            "temp_pairing_remaining_secs": self.temp_pairing_remaining_secs(now_epoch_ms()),
            "permission_policy": self.config.permission_policy,
            "ssh_hosts": list_ssh_hosts(),
            "callers": self.daemon_state.audit.list_callers(),
            "activity_records": self.daemon_state.audit.recent_activity(40),
            "pending_inbound": pending_inbound,
            "pending_circle_invites": pending_circle_invites,
            "pending_outbound_circle_invites": self.pending_outbound_circle_invites,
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
            "updates": self.updates(),
            "win_elevated_input": self.config.win_elevated_input,
            "win_elevated_busy": self.win_elevated_active_op.is_some(),
            "windows_elevated": windows_elevated_input_status(),
            "permissions": {
                "accessibility": p.accessibility,
                "screen_recording": p.screen_recording,
                "needs_accessibility_prompt": p.needs_accessibility_prompt,
                "needs_screen_recording_prompt": p.needs_screen_recording_prompt,
                "platform_ready": self.platform_ready,
                "platform_error": self.platform_error,
                "windows_elevated": windows_elevated_input_status(),
            }
        });
        self.tea.add_to(&mut snapshot);
        snapshot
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

    async fn stop_listener(&mut self, close_endpoints: bool) {
        self.listener_gen = self.listener_gen.saturating_add(1);
        if let Some(ref mut disc) = self.discovery {
            disc.unadvertise();
        }
        // Close any unapproved pending inbound handshakes immediately so hidden mode accepts no newcomers.
        for pending in self.pending_inbound.drain(..) {
            pending.session.close("listener paused");
        }
        let mut kept_connected_invites = Vec::with_capacity(self.pending_circle_invites.len());
        for inv in self.pending_circle_invites.drain(..) {
            if inv.is_inbound_session() {
                inv.close_if_inbound("listener paused");
            } else {
                kept_connected_invites.push(inv);
            }
        }
        self.pending_circle_invites = kept_connected_invites;
        if let Some(handle) = self.listener.take() {
            let stopped_gen = handle.listener_gen;
            let stop_mode = if close_endpoints {
                ListenerStopMode::CloseAll
            } else {
                ListenerStopMode::PauseKeepSessions
            };
            let _ = handle.stop_tx.send(stop_mode);
            if let Ok(Some(retained)) = handle.join.await {
                let owns_live_peer = self.peer_listener_gen.values().any(|&g| g == stopped_gen);
                if owns_live_peer {
                    self.retired_listener_nodes.push((stopped_gen, retained));
                } else {
                    retained.close("listener paused");
                }
            }
        }
        if close_endpoints {
            self.close_retired_listener_nodes();
        } else {
            self.prune_retired_listener_nodes();
        }
        self.listening = false;
        self.listen_addr = None;
        self.listen_error = None;
    }

    fn close_retired_listener_nodes(&mut self) {
        for (_, node) in self.retired_listener_nodes.drain(..) {
            node.close("session stopped");
        }
    }

    fn prune_retired_listener_nodes(&mut self) {
        let mut kept = Vec::with_capacity(self.retired_listener_nodes.len());
        for (lgen, node) in self.retired_listener_nodes.drain(..) {
            if self.peer_listener_gen.values().any(|&g| g == lgen) {
                kept.push((lgen, node));
            } else {
                node.close("no live sessions");
            }
        }
        self.retired_listener_nodes = kept;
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

    fn close_untrusted_inbound_circle_invites(&mut self, reason: &str) {
        let mut kept = Vec::with_capacity(self.pending_circle_invites.len());
        for inv in self.pending_circle_invites.drain(..) {
            let trusted = self
                .config
                .trusted_fingerprints
                .contains_key(&inv.inviter_fingerprint);
            if inv.is_inbound_session() && !trusted {
                inv.close_if_inbound(reason);
            } else {
                kept.push(inv);
            }
        }
        self.pending_circle_invites = kept;
    }

    fn disconnect_all_peers(&mut self) {
        self.personal_attempts.clear();
        self.session_gen = self.session_gen.saturating_add(1);
        self.connecting_count = 0;
        self.reconnect_targets.clear();
        for pending in self.pending_inbound.drain(..) {
            pending.session.close("session stopped");
        }
        for inv in self.pending_circle_invites.drain(..) {
            inv.close_if_inbound("session stopped");
        }
        self.pending_outbound_circle_invites.clear();
        self.close_retired_listener_nodes();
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
        self.peer_listener_gen.clear();
        self.parked_shelf.clear();
        self.local_device
            .id
            .as_str()
            .clone_into(&mut self.active_focus);
        "初始状态".clone_into(&mut self.focus_reason);
    }

    fn discovery_profile(&self) -> DiscoveryProfile {
        DiscoveryProfile {
            supports_tables: true,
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

    fn infer_relation_for_peer(&self, fp: &str) -> (PeerRelation, String, String) {
        let norm_fp = fp.trim().to_ascii_uppercase();
        if let Some(existing) = self.config.peer_profiles.get(&norm_fp) {
            return (
                existing.relation,
                existing.owner_label.clone(),
                existing.space_fp.clone(),
            );
        }
        // Match discovery cards strictly by verified Ed25519 fingerprint (never by spoofable device ID).
        let disc = self
            .discovered
            .values()
            .find(|d| d.fingerprint.eq_ignore_ascii_case(&norm_fp));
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

    fn discovered_overlapping_circles(&self, fp: &str) -> Vec<String> {
        let local_circles = self.config.circle_ids();
        let norm_fp = fp.trim().to_ascii_uppercase();
        self.discovered
            .values()
            .find(|d| d.fingerprint.eq_ignore_ascii_case(&norm_fp))
            .map_or_default(|d| {
                d.circle_ids
                    .iter()
                    .filter(|cid| local_circles.contains(*cid))
                    .cloned()
                    .collect()
            })
    }

    fn suggest_circles_for_inbound(&self, fp: &str) -> Vec<String> {
        let discovered = self.discovered_overlapping_circles(fp);
        if !discovered.is_empty() {
            return discovered;
        }
        // If discovery hasn't caught up yet (or peer is hidden) and local device has exactly one
        // circle, pre-select it as a convenience default for explicit user confirmation.
        if self.config.circles.len() == 1 {
            return vec![self.config.circles[0].circle_id.clone()];
        }
        Vec::new()
    }

    fn effective_policy_for_fp(&self, fp: &str) -> PeerAccessPolicy {
        if self.personal.allows(&fp.to_ascii_lowercase()) {
            let mut policy = PeerAccessPolicy::for_relation(PeerRelation::Personal);
            // Signed peers synchronize their own tables on an authenticated
            // stream. Do not extend legacy grants to newly paired devices.
            policy.shared_table = false;
            return policy;
        }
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
        if policy.relation == PeerRelation::Personal {
            policy.circle_ids = local_circles;
        } else {
            // Strictly enforce per-peer circle membership intersection with active local circles.
            policy.circle_ids.retain(|c| local_circles.contains(c));
        }
        policy
    }

    fn sync_hub_profile_and_policies(&self) {
        let Some(ref hub) = self.hub_client else {
            return;
        };
        let _ = hub.send(HubCommand::SetCircleNames(self.config.circles.iter().map(|c| (c.circle_id.clone(), c.name.clone())).collect()));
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

    fn clear_pending_inbound_for_fp(&mut self, fp: &str, close_reason: &str) -> usize {
        let mut removed = 0usize;
        let mut kept = Vec::with_capacity(self.pending_inbound.len());
        for item in self.pending_inbound.drain(..) {
            if item.fingerprint.eq_ignore_ascii_case(fp) {
                item.session.close(close_reason);
                removed += 1;
            } else {
                kept.push(item);
            }
        }
        self.pending_inbound = kept;
        removed
    }

    fn activate_peer_session(
        &mut self,
        session: PeerSession,
        inbound_listener_gen: Option<u64>,
        policy_override: Option<PeerAccessPolicy>,
    ) {
        let peer_id = session.remote_device().id.as_str().to_owned();
        let fp = session.peer_key();
        let code = session.remote_fingerprint().short_code();
        if session.is_closed()
            || (session.personal_link().is_some() && !self.personal.allows(&fp))
            || (session.personal_link().is_none() && self.personal.has_code(&code))
            || self
                .peer_fingerprints
                .get(&peer_id)
                .is_some_and(|old| !old.eq_ignore_ascii_case(&fp))
        {
            session.close("identity changed or personal admission required");
            return;
        }
        let _ = self.clear_pending_inbound_for_fp(&code, "peer session activated");
        self.version_mismatches.retain(|m| m.peer_id != peer_id);
        self.peer_fingerprints.insert(peer_id.clone(), fp.clone());
        if let Some(lgen) = inbound_listener_gen {
            self.peer_listener_gen.insert(peer_id.clone(), lgen);
        } else {
            self.peer_listener_gen.remove(&peer_id);
        }
        let saved_origin = self
            .config
            .saved_layouts
            .get(&peer_id)
            .filter(|_| session.personal_link().is_none())
            .map(|xy| (xy[0], xy[1]));

        let policy = policy_override.unwrap_or_else(|| self.effective_policy_for_fp(&fp));
        if let Some(ref hub) = self.hub_client {
            if session.personal_link().is_some() {
                self.tea.engine.attach(session.clone());
            }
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
                maybe_auto_start_listener(st).await;
            }
            if cfg!(target_os = "windows") {
                let _ = tokio::task::spawn_blocking(refresh_windows_elevated_input_status).await;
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
                maybe_auto_start_listener(st).await;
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
        UiCommand::SetWinElevatedInput { enabled } => {
            if !cfg!(target_os = "windows") {
                return;
            }
            if st.updating_for_restart {
                st.push_toast("info", "正在准备更新重启", "更新安装期间无法修改管理员权限助手。", None);
                return;
            }
            if st.win_elevated_active_op.is_some() {
                st.push_toast("info", "正在处理管理员权限请求", "请等待当前操作或系统弹窗完成。", None);
                return;
            }
            let op_id = st.alloc_win_elevated_op();
            st.push_state();
            let tx = st.internal_tx.clone();
            let op_lock = Arc::clone(&st.win_elevated_op_lock);
            tokio::spawn(async move {
                let _guard = op_lock.lock().await;
                let (status, result) = tokio::task::spawn_blocking(move || {
                    if enabled {
                        let initial = refresh_windows_elevated_input_status();
                        if initial.process_elevated {
                            return (initial, Ok(()));
                        }
                        if !initial.task_installed || initial.helper_outdated {
                            let upgrading_existing = initial.task_installed && initial.helper_outdated;
                            if let Err(e) = setup_windows_elevated_input() {
                                return (refresh_windows_elevated_input_status(), Err(e.to_string()));
                            }
                            if upgrading_existing {
                                let mut last_err = "提权输入助手更新后重连失败".to_owned();
                                for attempt in 0..5 {
                                    match connect_windows_elevated_input() {
                                        Ok(()) => {
                                            return (refresh_windows_elevated_input_status(), Ok(()));
                                        }
                                        Err(e) => {
                                            last_err = e.to_string();
                                            if attempt < 4 {
                                                std::thread::sleep(Duration::from_millis(300));
                                            }
                                        }
                                    }
                                }
                                return (refresh_windows_elevated_input_status(), Err(last_err));
                            }
                            let deadline = std::time::Instant::now() + Duration::from_secs(2);
                            let mut installed = refresh_windows_elevated_input_status().task_installed;
                            while !installed && std::time::Instant::now() < deadline {
                                std::thread::sleep(Duration::from_millis(200));
                                installed = refresh_windows_elevated_input_status().task_installed;
                            }
                            if !installed {
                                return (
                                    refresh_windows_elevated_input_status(),
                                    Err("管理员配置已退出但无法查询到计划任务（请检查 Windows 任务计划程序服务或权限）".to_owned()),
                                );
                            }
                        }
                        let res = connect_windows_elevated_input().map_err(|e| e.to_string());
                        (refresh_windows_elevated_input_status(), res)
                    } else {
                        let initial = refresh_windows_elevated_input_status();
                        let _ = disconnect_windows_elevated_input();
                        if !initial.task_installed {
                            return (refresh_windows_elevated_input_status(), Ok(()));
                        }
                        if let Err(e) = remove_windows_elevated_input() {
                            return (refresh_windows_elevated_input_status(), Err(e.to_string()));
                        }
                        let deadline = std::time::Instant::now() + Duration::from_secs(2);
                        let mut removed = !refresh_windows_elevated_input_status().task_installed;
                        while !removed && std::time::Instant::now() < deadline {
                            std::thread::sleep(Duration::from_millis(200));
                            removed = !refresh_windows_elevated_input_status().task_installed;
                        }
                        let final_st = refresh_windows_elevated_input_status();
                        if removed {
                            (final_st, Ok(()))
                        } else {
                            (
                                final_st,
                                Err("计划任务删除命令已返回但任务仍存在".to_owned()),
                            )
                        }
                    }
                })
                .await
                .unwrap_or_else(|e| {
                    (
                        windows_elevated_input_status(),
                        Err(format!("elevated input task panicked: {e}")),
                    )
                });
                let _ = tx.send(InternalEvent::WinElevatedOpFinished {
                    op_id,
                    action: if enabled { "enable" } else { "disable" },
                    enabled_target: Some(enabled),
                    status,
                    result,
                });
            });
        }
        UiCommand::ReconnectWinElevatedInput => {
            if !cfg!(target_os = "windows") {
                return;
            }
            if st.updating_for_restart || st.win_elevated_active_op.is_some() {
                return;
            }
            let op_id = st.alloc_win_elevated_op();
            st.push_state();
            let tx = st.internal_tx.clone();
            let op_lock = Arc::clone(&st.win_elevated_op_lock);
            tokio::spawn(async move {
                let _guard = op_lock.lock().await;
                let (status, result) = tokio::task::spawn_blocking(|| {
                    let res = connect_windows_elevated_input().map_err(|e| e.to_string());
                    (refresh_windows_elevated_input_status(), res)
                })
                .await
                .unwrap_or_else(|e| {
                    (
                        windows_elevated_input_status(),
                        Err(format!("reconnect helper panicked: {e}")),
                    )
                });
                let _ = tx.send(InternalEvent::WinElevatedOpFinished {
                    op_id,
                    action: "reconnect",
                    enabled_target: Some(true),
                    status,
                    result,
                });
            });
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
                // listener and its pairing fingerprint never diverge.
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
                st.config.apply_master_automation_toggle(allow);
                st.allow_agent = st.config.allow_agent;
                config_dirty = true;
                st.daemon_state
                    .allow_agent
                    .store(st.allow_agent, Ordering::Relaxed);
                *st.daemon_state.permission_policy.write().await =
                    st.config.permission_policy.clone();
                if let Some(ref hub) = st.hub_client {
                    let _ = hub.send(HubCommand::SetPermissionPolicy {
                        policy: st.config.permission_policy.clone(),
                    });
                }
                st.push_log(
                    if allow { "warn" } else { "info" },
                    if allow {
                        "已开启远端查看画面与自动化操控权限"
                    } else {
                        "已关闭本机全部远端自动化权限"
                    },
                );
                st.push_toast(
                    if allow { "warn" } else { "info" },
                    if allow {
                        "已允许远端画面与自动化操控"
                    } else {
                        "已关闭远端自动化操控"
                    },
                    if allow {
                        "独立画面窗口及授权的 MCP / CLI 现可截屏、输入和读受限文件，双击 Esc 随时收回焦点。"
                    } else {
                        "已关闭截屏、输入、远程文件与命令权限，普通键鼠跨屏不受影响。"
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
            let saved = !config_dirty || st.persist_config();
            if let Some(name) = updated_device_name {
                st.push_log("info", &format!("本机设备名称已更新为 `{name}`"));
                if saved {
                    st.push_toast("ok", "已保存本机名称", &format!("当前标识：{name}"), None);
                }
            }
            st.push_state();
        }
        UiCommand::UpdateDevicePosition {
            device_id,
            generation,
            origin_x_mm,
            origin_y_mm,
        } => {
            let screen_peers: Vec<HubPeerSnapshot> = st
                .connected_peers
                .iter()
                .filter(|p| st.is_screen_peer(p))
                .cloned()
                .collect();
            if crate::state::layout_position_overlaps(
                &st.local_device,
                &screen_peers,
                &device_id,
                (origin_x_mm, origin_y_mm),
            ) {
                st.push_toast(
                    "warn",
                    "屏幕位置重叠",
                    "拖动目标与其他屏幕重叠，已保持原位置。",
                    None,
                );
                st.push_state();
                return;
            }
            let command = HubCommand::UpdateDevicePosition {
                device_id: DeviceId::new(device_id.as_str()),
                origin_x_mm,
                origin_y_mm,
            };
            st.submit_screen_edit(&device_id, generation, command);
        }
        UiCommand::PlacePeerRelative { device_id, generation, edge } => {
            let edge = parse_edge(&edge);
            let command = HubCommand::PlacePeerRelative {
                device_id: DeviceId::new(device_id.as_str()),
                edge,
                alignment: default_alignment_for_edge(edge),
            };
            st.submit_screen_edit(&device_id, generation, command);
        }
        UiCommand::StartListen { port } => {
            st.reconnect_paused = false;
            if !st.platform_ready {
                st.try_init_platform().await;
            }
            if !st.platform_ready {
                let err = st
                    .platform_error
                    .clone()
                    .unwrap_or_else(|| "请先完成辅助功能 / 无障碍权限授权".to_owned());
                st.listen_error = Some(err.clone());
                st.push_log("error", &format!("无法启动监听：{err}"));
                st.push_toast("error", "无法启动监听", &err, Some("perms"));
                st.push_state();
                return;
            }
            if st.listening {
                st.push_log("info", "监听已在运行中，可直接接入多台设备");
                return;
            }

            let (stop_tx, stop_rx) = watch::channel(ListenerStopMode::Running);
            let local_dev = st.local_device.clone();
            let identity = st.identity.clone();
            let tx = st.internal_tx.clone();
            let bind_port = port.unwrap_or(0);
            let session_gen = st.session_gen;
            st.listener_gen = st.listener_gen.saturating_add(1);
            let listener_gen = st.listener_gen;

            st.listening = true;
            st.listen_error = None;
            st.push_state();

            let join = tokio::spawn(run_multi_peer_listener(
                session_gen,
                listener_gen,
                local_dev,
                identity,
                st.trust_store.clone(),
                bind_port,
                stop_rx,
                st.local_attest_tx.subscribe(),
                tx,
            ));
            st.listener = Some(ListenerHandle {
                listener_gen,
                stop_tx,
                join,
            });
        }
        UiCommand::StopListen => {
            st.stop_listener(false).await;
            st.push_log("info", "已暂停接收新连接（已连接设备保持在线）");
            st.push_toast(
                "info",
                "已切换为暂不接收",
                "当前已连接的设备不受影响，仍可继续跨屏使用。",
                None,
            );
            st.push_state();
        }
        UiCommand::SetVisibility { mode } => {
            st.temp_pairing_until_ms = None;
            match mode.as_str() {
                "hidden" => {
                    st.config.auto_listen = false;
                    let _ = st.persist_config();
                    st.stop_listener(false).await;
                    st.push_log("info", "可见性已切换为：暂不接收新连接");
                    st.push_toast(
                        "info",
                        "已切换为暂不接收",
                        "本机不再对外广播，已有连接保持在线。",
                        None,
                    );
                    st.push_state();
                }
                "trusted_only" => {
                    st.config.auto_listen = true;
                    st.config.require_trusted_pairing = true;
                    // Flush any provisional TOFU certs so previously rejected/unapproved peers are blocked at TLS.
                    st.trust_store.sync_approved_codes(st.approved_codes());
                    st.trust_store.set_mode(TrustMode::PinnedOnly);
                    for pending in st.pending_inbound.drain(..) {
                        pending.session.close("strict trusted-only mode");
                    }
                    st.close_untrusted_inbound_circle_invites("strict trusted-only mode");
                    let _ = st.persist_config();
                    st.push_log("info", "可见性已切换为：仅允许已配对设备");
                    if st.listening {
                        st.push_state();
                    } else {
                        Box::pin(handle_ui_command(st, UiCommand::StartListen { port: Some(0) }))
                            .await;
                    }
                    st.push_toast(
                        "ok",
                        "已切换为仅已配对设备",
                        "老设备可自动重连，陌生设备请求将被直接拦截。",
                        None,
                    );
                }
                _ => {
                    st.config.auto_listen = true;
                    st.config.require_trusted_pairing = false;
                    st.trust_store.set_mode(TrustMode::AllowPairingTofu);
                    let _ = st.persist_config();
                    st.push_log("info", "可见性已切换为：可被发现");
                    if st.listening {
                        st.push_state();
                    } else {
                        Box::pin(handle_ui_command(st, UiCommand::StartListen { port: Some(0) }))
                            .await;
                    }
                }
            }
        }
        UiCommand::EnableTemporaryPairing { duration_secs } => {
            if st.config.require_trusted_pairing {
                let secs = duration_secs.clamp(30, 1800);
                st.temp_pairing_until_ms = Some(now_epoch_ms().saturating_add(secs * 1000));
                // Keep `require_trusted_pairing = true` persisted on disk so restarts or expiry
                // always return to strict trusted-only mode.
                st.trust_store.set_mode(TrustMode::AllowPairingTofu);
                if !st.listening {
                    Box::pin(handle_ui_command(st, UiCommand::StartListen { port: Some(0) })).await;
                }
                st.push_log(
                    "info",
                    &format!("已临时开放新设备接入窗口（{secs} 秒后自动恢复「仅已配对」模式）"),
                );
                st.push_toast(
                    "ok",
                    "已临时开放新设备配对",
                    &format!(
                        "{} 分钟内新设备可直接发起连接或茶几邀请（仍需人工确认），到期自动恢复「仅已配对」。",
                        secs.div_ceil(60)
                    ),
                    None,
                );
                st.push_state();
            }
        }
        UiCommand::CancelTemporaryPairing => {
            if st.temp_pairing_until_ms.take().is_some() && st.config.require_trusted_pairing {
                st.trust_store.sync_approved_codes(st.approved_codes());
                st.trust_store.set_mode(TrustMode::PinnedOnly);
                for pending in st.pending_inbound.drain(..) {
                    pending.session.close("strict trusted-only mode restored");
                }
                st.close_untrusted_inbound_circle_invites("strict trusted-only mode restored");
                st.push_log("info", "已手动结束临时配对窗口，恢复「仅允许已配对设备」模式");
                st.push_state();
            }
        }
        UiCommand::ConnectPeer {
            target,
            expected_fingerprint,
            remember_trust,
        } => {
            spawn_outbound_connect(st, &target, expected_fingerprint, remember_trust, None).await;
        }
        UiCommand::JoinPersonal { addr, code } => {
            st.dial_personal(vec![addr], code, PersonalLink::Pair);
        }
        UiCommand::PausePersonal {
            fingerprint,
            paused,
        } => {
            st.personal_attempts.remove(&fingerprint);
            st.personal_result(st.personal.set_paused(&fingerprint, paused));
        }
        UiCommand::RemovePersonal { fingerprint } => {
            st.personal_result(st.personal.remove(&fingerprint));
        }
        UiCommand::LeavePersonal => st.personal_result(st.personal.leave()),
        UiCommand::RetryPersonalSave => st.personal_result(st.personal.retry_save()),
        UiCommand::DisconnectPeer { device_id } => {
            if let Some(fp) = st.peer_fingerprint_for_device(&device_id)
                && st.personal.allows(&fp.to_ascii_lowercase())
            {
                st.personal_result(st.personal.set_paused(&fp.to_ascii_lowercase(), true));
                return;
            }
            st.paused_peers.insert(device_id.clone());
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
            circle_ids,
        } => {
            if let Some(pos) = st
                .pending_inbound
                .iter()
                .position(|p| p.pending_id == pending_id)
            {
                let pending = st.pending_inbound.remove(pos);
                if pending.session.personal_link() == Some(PersonalLink::Pair) {
                    if relation == PeerRelation::Personal && remember {
                        st.accept_personal(pending.session, pending.listener_gen);
                    } else {
                        pending.session.close("personal confirmation required");
                    }
                    st.push_state();
                    return;
                }
                let active_cids = st.config.circle_ids();
                // Explicitly bind approval to the user-selected circles (never depending on discovery
                // timing or spoofable device names).
                let explicit_circles: Vec<String> = if relation == PeerRelation::Personal {
                    Vec::new()
                } else {
                    circle_ids
                        .into_iter()
                        .filter(|c| active_cids.contains(c))
                        .collect()
                };
                let policy_override = if remember {
                    st.config.upsert_peer_profile(
                        &pending.fingerprint,
                        &pending.device_id,
                        relation,
                        Some(pending.owner_label.clone()),
                        Some(pending.space_fp.clone()),
                        &explicit_circles,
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
                    None
                } else {
                    // Apply requested relation & circles for this session without persisting trust.
                    let mut policy = PeerAccessPolicy::for_relation(relation);
                    policy.circle_ids = if relation == PeerRelation::Personal {
                        active_cids
                    } else {
                        explicit_circles
                    };
                    st.push_log(
                        "ok",
                        &format!(
                            "已允许设备 `{}` 本次接入（配对码 {}，关系={}）",
                            pending.device_id,
                            pending.fingerprint,
                            relation.as_str()
                        ),
                    );
                    Some(policy)
                };
                let _ = st.clear_pending_inbound_for_fp(
                    &pending.fingerprint,
                    "superseded by approved inbound request",
                );
                st.activate_peer_session(
                    pending.session,
                    Some(pending.listener_gen),
                    policy_override,
                );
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
                let _ = st.clear_pending_inbound_for_fp(
                    &pending.fingerprint,
                    "rejected by local user",
                );
                if !st.config.trusted_fingerprints.contains_key(&pending.fingerprint) {
                    st.trust_store.unapprove_code(&pending.fingerprint);
                }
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
                let (inferred_rel, owner, space_fp) = st.infer_relation_for_peer(&clean_fp);
                let circles = if inferred_rel == PeerRelation::Personal {
                    Vec::new()
                } else {
                    st.discovered_overlapping_circles(&clean_fp)
                };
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
                while let Some(pos) = st.pending_inbound.iter().position(|p| {
                    p.session.personal_link().is_none()
                        && p.fingerprint.eq_ignore_ascii_case(&clean_fp)
                }) {
                    let pending = st.pending_inbound.remove(pos);
                    st.activate_peer_session(pending.session, Some(pending.listener_gen), None);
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
                // Pass no extra circles so changing relation preserves explicit grants ONLY and
                // downgrading Personal -> CircleMember/SharedDevice drops inherited circles.
                let profile = st.config.upsert_peer_profile(
                    &clean_fp,
                    &device_id,
                    relation,
                    None,
                    None,
                    &[],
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
                    for id in &matched_ids {
                        let _ =
                            hub.set_peer_policy(DeviceId::new(id.as_str()), profile.policy.clone());
                    }
                    if relation == PeerRelation::Personal {
                        for id in &matched_ids {
                            st.send_space_sync_to_peer(&DeviceId::new(id.as_str()));
                        }
                    }
                }
                st.push_log(
                    "ok",
                    &format!("已将设备 `{device_id}` 设为「{}」", relation.as_str()),
                );
                st.push_toast(
                    "ok",
                    "设备权限已更新",
                    &format!("「{device_id}」的更改已生效。"),
                    None,
                );
                st.push_state();
            }
        }
        UiCommand::SetPeerCircles {
            fingerprint,
            circle_ids,
        } => {
            let clean_fp = fingerprint.trim().to_ascii_uppercase();
            if let Some(profile) = st.config.set_peer_circles(&clean_fp, &circle_ids) {
                let mut space_updated = false;
                if profile.relation != PeerRelation::Personal
                    && !profile.space_pubkey_b64.is_empty()
                    && !profile.space_fp.is_empty()
                {
                    let now = now_epoch_ms();
                    for cid in &profile.granted_circles {
                        if st.config.record_circle_member_space(
                            cid,
                            AuthorizedSpace {
                                space_fp: profile.space_fp.clone(),
                                space_pubkey_b64: profile.space_pubkey_b64.clone(),
                                owner_label: profile.owner_label.clone(),
                                added_at_ms: now,
                            },
                        ) {
                            space_updated = true;
                        }
                    }
                }
                let _ = st.persist_config();
                if let Some(ref hub) = st.hub_client {
                    let matched_ids: Vec<String> = st
                        .peer_fingerprints
                        .iter()
                        .filter(|(_, fp)| fp.eq_ignore_ascii_case(&clean_fp))
                        .map(|(id, _)| id.clone())
                        .collect();
                    for id in matched_ids {
                        let _ =
                            hub.set_peer_policy(DeviceId::new(id.as_str()), profile.policy.clone());
                    }
                }
                if space_updated {
                    st.broadcast_space_sync_to_peers(true, None);
                    st.maybe_auto_connect_circle_spaces();
                }
                st.push_log(
                    "ok",
                    &format!(
                        "已更新设备 `{}` 的茶几授权（共 {} 个）",
                        profile.device_id,
                        profile.granted_circles.len()
                    ),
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
            st.refresh_local_space_attestation();
            let _ = st.persist_config();
            st.sync_hub_profile_and_policies();
            st.refresh_discovery_advertisement();
            st.broadcast_space_sync_to_peers(false, None);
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
                "已保存本机设置",
                &format!(
                    "{} · {}",
                    if st.config.device_mode == DeviceMode::Shared {
                        "公用电脑（剪贴板已隔离）"
                    } else {
                        "个人设备"
                    },
                    st.config.owner_label
                ),
                None,
            );
            st.push_state();
        }
        UiCommand::CreateCircle { name, preset } => {
            let expires = (preset == CirclePreset::Guest).then(|| now_epoch_ms() + 86_400_000);
            st.tea
                .request(json!({"action":"create", "name":name, "expires":expires}));
        }
        UiCommand::InvitePeerToCircle {
            circle_id,
            device_id,
            addr,
            fingerprint,
        } => {
            if let Some(id) = tea::raw(&circle_id) {
                st.invite_table(id, &device_id, fingerprint.as_deref(), addr.as_deref());
                return;
            }
            handle_invite_peer_to_circle(st, circle_id, device_id, addr, fingerprint).await;
        }
        UiCommand::RespondCircleInvite {
            pending_invite_id,
            accept,
            as_shared_device,
        } => {
            if let Some(token) = tea::raw(&pending_invite_id) {
                st.tea
                    .request(json!({"action":"respond","token":token,"accept":accept}));
                return;
            }
            handle_respond_circle_invite(st, pending_invite_id, accept, as_shared_device).await;
        }
        UiCommand::LeaveCircle { circle_id } => {
            if let Some(id) = tea::raw(&circle_id) {
                if let Some(party) = st.tea.party(&circle_id) {
                    st.tea
                        .request(json!({"action":"leave","circle":id,"party":party}));
                }
                return;
            }
            let reconcile = st.config.leave_circle(&circle_id, now_epoch_ms());
            st.pending_outbound_circle_invites
                .retain(|inv| inv.circle_id != circle_id);
            let _ = st.persist_config();
            st.apply_circle_reconcile(&reconcile);
            st.broadcast_space_sync_to_peers(true, None);
            st.push_log("info", &format!("已退出茶几 {circle_id}"));
            st.push_state();
        }
        UiCommand::RemoveTableParty { circle_id, party } => {
            if let Some(id) = tea::raw(&circle_id) {
                st.tea
                    .request(json!({"action":"leave","circle":id,"party":party}));
            }
        }
        UiCommand::RemoveCircleMemberSpace {
            circle_id,
            space_pubkey_b64,
        } => {
            let owner_name = st
                .config
                .circles
                .iter()
                .find(|c| c.circle_id == circle_id)
                .and_then(|c| {
                    c.member_spaces
                        .iter()
                        .find(|s| s.space_pubkey_b64 == space_pubkey_b64)
                        .map(|s| s.owner_label.clone())
                })
                .unwrap_or_else(|| "成员".to_owned());
            let reconcile = st.config.remove_circle_member_space(
                &circle_id,
                &space_pubkey_b64,
                now_epoch_ms(),
            );
            let _ = st.persist_config();
            st.apply_circle_reconcile(&reconcile);
            st.broadcast_space_sync_to_peers(true, None);
            st.push_log(
                "info",
                &format!("已将成员「{owner_name}」及其设备移出茶几 {circle_id}"),
            );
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
            drop_pos,
        } => {
            if !table_is_available(st, &circle_id) {
                return;
            }
            let path_bufs: Vec<PathBuf> = paths
                .into_iter()
                .map(|p| PathBuf::from(p.trim()))
                .filter(|p| !p.as_os_str().is_empty())
                .collect();
            publish_table_paths_async(st, circle_id, path_bufs, note, drop_pos);
        }
        UiCommand::PickTableFiles {
            circle_id,
            note,
            pick_folder,
        } => {
            if !table_is_available(st, &circle_id) {
                return;
            }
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
            drop_pos,
        } => {
            if !table_is_available(st, &circle_id) {
                return;
            }
            if let Some(id) = tea::raw(&circle_id) {
                st.tea.request(json!({"action":"post","circle":id,"text":text,"note":note,"position":drop_pos}));
                return;
            }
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
                    drop_pos,
                    result,
                });
            });
        }
        UiCommand::StageTableItem {
            circle_id,
            payload_id,
            from,
            created_at_ms,
            reply,
        } => {
            if let Some(id) = tea::raw(&circle_id) {
                let Some(key) = st
                    .tea
                    .card(&circle_id, &from, payload_id, Some(created_at_ms))
                else {
                    let _ = reply.send(Err("文件已从茶几撤回".into()));
                    return;
                };
                let engine = st.tea.engine.clone();
                let (id, key) = (id.to_owned(), key.to_owned());
                tokio::spawn(async move {
                    let _ = reply.send(engine.stage_drop(id, key).await.map(Arc::new));
                });
                return;
            }
            let Some(item) = st.shared_table_items.iter().find(|item| {
                item.circle_id == circle_id
                    && item.source.as_str() == from
                    && item.id.0 == payload_id
                    && item.created_at_ms == created_at_ms
            }) else {
                let _ = reply.send(Err("文件已从茶几撤回".into()));
                return;
            };
            let item = item.clone();
            if !st.track_table_receive(&item) {
                let _ = reply.send(Err("文件正在接收或传输服务不可用".into()));
                return;
            }
            let Some(hub) = &st.hub_client else {
                let _ = reply.send(Err("传输服务不可用".into()));
                return;
            };
            if let Err(e) = hub.send(HubCommand::StageTableItem {
                item: Box::new(item),
                reply: reply.clone(),
            }) {
                let _ = reply.send(Err(e));
            } else {
                st.push_toast("info", "正在接收茶几文件", "完成后将保存到拖放位置。", None);
            }
        }
        UiCommand::TakeTableItem {
            circle_id,
            payload_id,
            from,
        } => {
            if let Some(id) = tea::raw(&circle_id) {
                if let Some(key) = st.tea.card(&circle_id, &from, payload_id, None) {
                    st.tea
                        .request(json!({"action":"take","circle":id,"key":key}));
                }
                return;
            }
            let Some(item) = st.shared_table_items.iter().find(|it| it.circle_id == circle_id && it.source.as_str() == from && it.id.0 == payload_id).cloned() else { return; };
            if !st.track_table_receive(&item) { return; }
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
            from,
            payload_id,
        } => {
            if let Some(id) = tea::raw(&circle_id) {
                if let Some(key) = st.tea.card(&circle_id, &from, payload_id, None) {
                    st.tea
                        .request(json!({"action":"recall","circle":id,"key":key}));
                }
                return;
            }
            st.remove_card(&st.local_device.id.clone(), &circle_id, PayloadId(payload_id));
            let _ = st.persist_config();
            if let Some(ref hub) = st.hub_client {
                let _ = hub.remove_table_item(circle_id, PayloadId(payload_id));
            }
            st.push_log("info", &format!("已从共享茶几撤回项目 #{payload_id}"));
            st.push_state();
        }
        UiCommand::SetTableItemPosition { key, x, y } => {
            if st.tea.move_card(&key, x, y) { return; }
            if x.is_finite() && y.is_finite() && let Some(item) = st.shared_table_items.iter().find(|item| table::key(item) == key).cloned() {
                st.edit_layout(&item, Some([x.clamp(0.0, 1.0), y.clamp(0.0, 256.0)]), None);
                let _ = st.persist_config();
                st.push_state();
            }
        }
        UiCommand::ClearTableItemPositions { circle_id } => {
            if let Some(id) = tea::raw(&circle_id) {
                st.tea.request(json!({"action":"arrange","circle":id}));
                return;
            }
            let mut items: Vec<_> = st.shared_table_items.iter().filter(|it| it.circle_id == circle_id).cloned().collect();
            items.sort_by_key(|it| (it.created_at_ms, it.source.clone(), it.id));
            for (slot, item) in items.iter().enumerate() {
                st.edit_layout(item, None, Some(slot as u32));
            }
            let _ = st.persist_config();
            st.push_state();
        }
        UiCommand::SetTableDrawer { edge, mode } => {
            let placement = drawer_edge_to_str(Some(edge));
            placement.clone_into(&mut st.config.table_drawer_edge);
            st.config.table_drawer_mode = mode;
            let _ = st.persist_config();
            let active = (mode != DrawerMode::Off).then_some(edge);
            if let Some(ref hub) = st.hub_client {
                let _ = hub.set_table_drawer_edge(active);
            }
            st.push_log(
                "info",
                &format!(
                    "茶几小窗 · {}",
                    drawer_edge_label(drawer_edge_to_str(active))
                ),
            );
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
                let mut kept_in_invites = Vec::with_capacity(st.pending_circle_invites.len());
                for inv in st.pending_circle_invites.drain(..) {
                    if inv.inviter_fingerprint.eq_ignore_ascii_case(&clean_fp) {
                        inv.close_if_inbound("peer revoked");
                    } else {
                        kept_in_invites.push(inv);
                    }
                }
                st.pending_circle_invites = kept_in_invites;
                st.pending_outbound_circle_invites.retain(|inv| {
                    !inv.target_fingerprint.eq_ignore_ascii_case(&clean_fp)
                        && !victims.contains(&inv.target_device_id)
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
            st.config.permission_policy = policy.clone();
            st.config.sync_allow_agent_from_policy();
            st.allow_agent = st.config.allow_agent;
            st.daemon_state
                .allow_agent
                .store(st.allow_agent, Ordering::Relaxed);
            *st.daemon_state.permission_policy.write().await = policy.clone();
            if let Some(ref hub) = st.hub_client {
                let _ = hub.send(HubCommand::SetPermissionPolicy { policy });
            }
            let _ = st.persist_config();
            st.push_log("info", "已更新分项能力授权策略");
            st.push_state();
        }
        UiCommand::SetRequireTrustedPairing { require } => {
            st.temp_pairing_until_ms = None;
            st.config.require_trusted_pairing = require;
            if require {
                st.trust_store.sync_approved_codes(st.approved_codes());
                for pending in st.pending_inbound.drain(..) {
                    pending.session.close("strict trusted-only mode");
                }
                st.close_untrusted_inbound_circle_invites("strict trusted-only mode");
            }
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
            st.reconnect_paused = true;
            st.stop_listener(true).await;
            st.disconnect_all_peers();
            st.push_log("info", "已断开所有跨屏会话并暂停对外接入");
            st.push_toast("info", "已断开全部连接", "所有设备会话均已安全断开。", None);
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
            let label = format_remote_type_action_label(&text);
            let action = AgentAction::Keyboard(AgentKeyboardAction::TypeText { text });
            // Privacy boundary: NEVER embed typed characters/passwords into UI or diagnostic logs.
            exec_ui_agent_action(st, &target, action, &label).await;
        }
        UiCommand::ClipboardRead { target } => {
            let target_label = target.display_label(st.local_device.id.as_str()).to_owned();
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
                        &format!(
                            "读取 {target_label} 剪贴板成功（{} 字符）",
                            text.chars().count()
                        ),
                    );
                    st.push_toast(
                        "ok",
                        "已读取远端剪贴板",
                        &format!("来自 {target_label}（{} 字符）", text.chars().count()),
                        None,
                    );
                }
                Ok(resp) => {
                    let err = resp.error.unwrap_or_else(|| "对端未授权或无文本内容".to_owned());
                    st.push_log("error", &format!("读取 {target_label} 剪贴板失败: {err}"));
                    st.push_toast("error", "读取剪贴板失败", &err, None);
                }
                Err(e) => {
                    st.push_log("error", &format!("读取 {target_label} 剪贴板失败: {e}"));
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
        UiCommand::SendFiles { recipient, paths } => {
            let paths = paths
                .into_iter()
                .filter(|p| !p.trim().is_empty())
                .map(PathBuf::from)
                .collect();
            send_files_to_pinned_peer(st, recipient, paths);
        }
        UiCommand::PickAndSendFiles { recipient } => {
            let tx = st.internal_tx.clone();
            tokio::spawn(async move {
                let picked = rfd::AsyncFileDialog::new()
                    .set_title(format!("发送给「{}」", recipient.id))
                    .pick_files()
                    .await;
                if let Some(handles) = picked {
                    let paths: Vec<PathBuf> = handles
                        .into_iter()
                        .map(|h| h.path().to_path_buf())
                        .collect();
                    if !paths.is_empty() {
                        let _ = tx.send(InternalEvent::FilesPicked {
                            recipient,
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
            let _ = std::fs::create_dir_all(&st.inbox_dir);
            if let Err(e) = open_folder(&st.inbox_dir) {
                st.push_toast("error", "无法打开文件夹", &e.to_string(), None);
            }
        }
        UiCommand::PickInboxDir => {
            let tx = st.internal_tx.clone();
            let current = st.inbox_dir.clone();
            tokio::task::spawn_blocking(move || {
                let mut dialog = rfd::FileDialog::new().set_title("选择接收文件保存目录");
                if current.is_dir() {
                    dialog = dialog.set_directory(&current);
                }
                if let Some(path) = dialog.pick_folder() {
                    let _ = tx.send(InternalEvent::InboxDirPicked { path });
                }
            });
        }
        UiCommand::ResetInboxDir => {
            let path = default_inbox_dir();
            let _ = std::fs::create_dir_all(&path);
            st.config.inbox_dir = None;
            st.inbox_dir.clone_from(&path);
            st.tea.engine.set_inbox(path.clone());
            if let Some(ref hub) = st.hub_client {
                let _ = hub.send(HubCommand::SetInboxDir { path: path.clone() });
            }
            let _ = st.persist_config();
            st.push_log("info", &format!("接收文件保存目录已恢复默认：{}", path.display()));
            st.push_toast(
                "ok",
                "已恢复默认保存位置",
                &path.display().to_string(),
                None,
            );
            st.push_state();
        }
        UiCommand::TableSaveFinished(result) => match result {
            Ok(path) => st.push_toast("ok", "文件已保存", &path.display().to_string(), None),
            Err(error) => st.push_toast("warn", "另存失败", &error, None),
        },
        UiCommand::SyncTable(circle) => {
            if tea::raw(&circle).is_some() {
                st.tea.engine.snapshot();
                st.drive_tables();
                return;
            }
            if let Some(hub) = &st.hub_client && st.config.circle_ids().contains(&circle) {
                let _ = hub.request_table_sync(circle);
            }
        }
        UiCommand::RevealTablePath(path) => {
            if let Err(e) = reveal_file_in_os(&path) { st.push_toast("warn", "无法定位该文件", &e.to_string(), None); }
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
            start_local_update_check(st, manual, None);
            if include_peers {
                st.ask_peers_to_check();
            }
        }
        UiCommand::InstallUpdates(targets) => st.install_confirmed(&targets),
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
                if st.update_in_flight {
                    st.push_toast("warn", "正在更新", "请在更新结束后更改更新源。", None);
                    return;
                }
                st.cached_release = None;
                st.local_update.stage = UpdateStage::Idle;
                st.local_update.available_version = None;
                st.local_update.release_notes = None;
                st.local_update.message = None;
                st.local_update.updated_at_ms = now_epoch_ms();
                st.config.update_manifest_url = trimmed;
                dirty = true;
            }
            if dirty {
                let _ = st.persist_config();
                st.broadcast_local_update_status();
                st.push_log("ok", "已保存自动更新偏好设置");
                st.push_state();
            }
        }
    }
}

fn send_files_to_pinned_peer(
    st: &mut BackendState,
    recipient: crate::state::FileRecipient,
    paths: Vec<PathBuf>,
) {
    let crate::state::FileRecipient {
        id: target_id,
        fingerprint: expected_fp,
    } = recipient;
    let valid_files: Vec<PathBuf> = paths.into_iter().filter(|p| p.is_file()).collect();
    if valid_files.is_empty() {
        st.push_toast("warn", "暂不支持直接发送文件夹", "请选择单个或多个文件进行传输。", None);
        return;
    }
    let still_same_peer = st
        .connected_peers
        .iter()
        .any(|p| p.connected && p.device.capabilities.edge_shelf && p.device.id.as_str() == target_id)
        && st
            .peer_fingerprints
            .get(&target_id)
            .is_some_and(|fp| fp == &expected_fp);
    if !still_same_peer {
        st.push_toast(
            "error",
            "接收设备状态已变化",
            &format!("「{target_id}」已断开或身份变化，本次发送已取消。"),
            Some("desk"),
        );
        return;
    }
    let Some(hub) = st.hub_client.clone() else {
        st.push_toast("warn", "引擎尚未就绪", "请先完成系统权限授权。", Some("perms"));
        return;
    };

    let edge = st.peer_side;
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

// A drop or a picker result belongs to exactly the table the user saw.
fn table_is_available(st: &mut BackendState, id: &str) -> bool {
    if tea::raw(id).is_some_and(|id| st.tea.engine.available(id)) {
        return true;
    }
    if tea::raw(id).is_none()
        && !id.is_empty()
        && st
            .config
            .circles
            .iter()
            .any(|c| c.circle_id == id && !c.is_expired(now_epoch_ms()))
    {
        return true;
    }
    st.push_toast("warn", "茶几已不可用", "没有分享任何内容，请重新选择茶几。", Some("table"));
    false
}

fn is_supported_image_path(path: &Path) -> bool {
    let Some(ext) = path.extension().and_then(|e| e.to_str()) else {
        return false;
    };
    matches!(
        ext.to_ascii_lowercase().as_str(),
        "png" | "jpg" | "jpeg" | "webp" | "heic" | "heif" | "gif" | "bmp" | "tif" | "tiff"
    )
}

fn decode_png_to_rgba(bytes: &[u8]) -> Option<(u32, u32, Vec<u8>)> {
    let mut decoder = png::Decoder::new(std::io::Cursor::new(bytes));
    decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
    let mut reader = decoder.read_info().ok()?;
    let info = reader.info();
    if info.width == 0 || info.height == 0 || info.width > 12_000 || info.height > 12_000 {
        return None;
    }
    let mut buf = vec![0_u8; reader.output_buffer_size()];
    let out = reader.next_frame(&mut buf).ok()?;
    let data = &buf[..out.buffer_size()];
    let pixel_count = (out.width as usize).checked_mul(out.height as usize)?;
    let rgba = match out.color_type {
        png::ColorType::Rgba => data.to_vec(),
        png::ColorType::Rgb => {
            let mut dst = Vec::with_capacity(pixel_count * 4);
            for chunk in data.as_chunks::<3>().0 {
                dst.extend_from_slice(&[chunk[0], chunk[1], chunk[2], 255]);
            }
            dst
        }
        png::ColorType::GrayscaleAlpha => {
            let mut dst = Vec::with_capacity(pixel_count * 4);
            for chunk in data.as_chunks::<2>().0 {
                dst.extend_from_slice(&[chunk[0], chunk[0], chunk[0], chunk[1]]);
            }
            dst
        }
        png::ColorType::Grayscale => {
            let mut dst = Vec::with_capacity(pixel_count * 4);
            for &g in data {
                dst.extend_from_slice(&[g, g, g, 255]);
            }
            dst
        }
        png::ColorType::Indexed => return None,
    };
    Some((out.width, out.height, rgba))
}

fn resize_preserve_aspect_rgba(
    src_w: u32,
    src_h: u32,
    src: &[u8],
    max_edge: u32,
) -> Option<(u32, u32, Vec<u8>)> {
    if src_w == 0 || src_h == 0 || max_edge == 0 {
        return None;
    }
    let scale = (max_edge as f32 / src_w.max(src_h) as f32).min(1.0);
    let dst_w = ((src_w as f32 * scale).round() as u32).max(1);
    let dst_h = ((src_h as f32 * scale).round() as u32).max(1);
    if dst_w == src_w && dst_h == src_h {
        return Some((dst_w, dst_h, src.to_vec()));
    }

    let sw = src_w as f32;
    let sh = src_h as f32;
    let dw = dst_w as f32;
    let dh = dst_h as f32;
    let mut out = vec![0_u8; (dst_w as usize) * (dst_h as usize) * 4];
    let max_sx = (src_w - 1) as usize;
    let max_sy = (src_h - 1) as usize;

    for y in 0..dst_h {
        let fy = ((y as f32 + 0.5) / dh) * sh - 0.5;
        let sy0 = fy.floor().max(0.0) as usize;
        let sy1 = (sy0 + 1).min(max_sy);
        let ty = (fy - sy0 as f32).clamp(0.0, 1.0);
        let sy0 = sy0.min(max_sy);

        for x in 0..dst_w {
            let fx = ((x as f32 + 0.5) / dw) * sw - 0.5;
            let sx0 = fx.floor().max(0.0) as usize;
            let sx1 = (sx0 + 1).min(max_sx);
            let tx = (fx - sx0 as f32).clamp(0.0, 1.0);
            let sx0 = sx0.min(max_sx);

            let i00 = (sy0 * src_w as usize + sx0) * 4;
            let i10 = (sy0 * src_w as usize + sx1) * 4;
            let i01 = (sy1 * src_w as usize + sx0) * 4;
            let i11 = (sy1 * src_w as usize + sx1) * 4;
            let dst_i = ((y * dst_w + x) as usize) * 4;

            for c in 0..4 {
                let top = f32::from(src[i00 + c]) * (1.0 - tx) + f32::from(src[i10 + c]) * tx;
                let bot = f32::from(src[i01 + c]) * (1.0 - tx) + f32::from(src[i11 + c]) * tx;
                out[dst_i + c] = (top * (1.0 - ty) + bot * ty).round().clamp(0.0, 255.0) as u8;
            }
        }
    }
    Some((dst_w, dst_h, out))
}

fn load_thumbnail_rgba(path: &Path, max_edge: u32) -> Option<(u32, u32, Vec<u8>)> {
    if !is_supported_image_path(path) || !path.is_file() {
        return None;
    }
    let meta = std::fs::metadata(path).ok()?;
    if meta.len() == 0 || meta.len() > 48 * 1024 * 1024 {
        return None;
    }
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map_or_default(str::to_ascii_lowercase);

    let (src_w, src_h, src_rgba) = if ext == "png" {
        let bytes = std::fs::read(path).ok()?;
        decode_png_to_rgba(&bytes)?
    } else if matches!(ext.as_str(), "jpg" | "jpeg" | "bmp" | "tif" | "tiff" | "gif" | "webp") {
        let mut reader = image::ImageReader::open(path).ok()?.with_guessed_format().ok()?;
        let mut limits = image::Limits::default();
        limits.max_image_width = Some(12_000);
        limits.max_image_height = Some(12_000);
        limits.max_alloc = Some(192 * 1024 * 1024);
        reader.limits(limits);
        let mut img = reader.decode().ok()?;
        if img.width().max(img.height()) > max_edge { img = img.thumbnail(max_edge, max_edge); }
        (img.width(), img.height(), img.into_rgba8().into_raw())
    } else {
        #[cfg(target_os = "macos")]
        {
            let scratch = tempfile::tempdir().ok()?;
            let tmp = scratch.path().join("thumb.png");
            let max_arg = max_edge.to_string();
            let status = std::process::Command::new("/usr/bin/sips")
                .args(["-s", "format", "png", "-Z", &max_arg])
                .arg(path)
                .arg("--out")
                .arg(&tmp)
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status()
                .ok()?;
            let decoded = if status.success() {
                std::fs::read(&tmp).ok().and_then(|b| decode_png_to_rgba(&b))
            } else {
                None
            };
            let _ = std::fs::remove_file(&tmp);
            decoded?
        }
        #[cfg(not(target_os = "macos"))]
        {
            return None;
        }
    };

    resize_preserve_aspect_rgba(src_w, src_h, &src_rgba, max_edge)
}

fn collect_preview_image_paths(paths: &[PathBuf], limit: usize) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for p in paths {
        if out.len() >= limit {
            break;
        }
        if p.is_symlink() {
            continue;
        }
        if p.is_file() && is_supported_image_path(p) {
            out.push(p.clone());
        } else if p.is_dir()
            && let Ok(entries) = std::fs::read_dir(p)
        {
            for entry in entries.flatten() {
                if out.len() >= limit {
                    break;
                }
                let child = entry.path();
                if !child.is_symlink() && child.is_file() && is_supported_image_path(&child) {
                    out.push(child);
                }
            }
        }
    }
    out
}

/// Collapses expanded `(relative_path, local_path)` entries back into top-level draggable files
/// or folders so dragging a folder card off the Coffee Table drags the whole directory cleanly.
fn collapse_drag_paths(files: &[(String, PathBuf)]) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = Vec::new();
    for (rel, local) in files {
        let candidate = if let Some((top_dir, rest)) = rel.split_once('/') {
            let depth = rest.split('/').count();
            let mut cur = local.as_path();
            for _ in 0..depth {
                if let Some(parent) = cur.parent() {
                    cur = parent;
                }
            }
            if cur
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n == top_dir)
                && cur.is_dir()
            {
                cur.to_path_buf()
            } else {
                local.clone()
            }
        } else {
            local.clone()
        };
        if !out.iter().any(|p| p == &candidate) {
            out.push(candidate);
        }
    }
    out
}

fn spawn_table_thumbnails_for_paths(key: String, paths: Vec<PathBuf>, proxy: UiEventSink, publish: Option<(DeskHubClient, SharedTableItem)>) {
    tokio::task::spawn_blocking(move || {
        let images = collect_preview_image_paths(&paths, 3);
        for (index, img_path) in images.into_iter().enumerate() {
            if let Some((width, height, rgba)) = load_thumbnail_rgba(&img_path, 360) {
                if index == 0 && let Some((hub, item)) = &publish
                    && let Some((width, height, rgba)) = resize_preserve_aspect_rgba(width, height, &rgba, 176) {
                    let _ = hub.send(HubCommand::TableMetadata(item.metadata(unbezel_proto::TableContent::Preview { width, height, rgba })));
                }
                let _ = proxy.send_event(UiPushEvent::TableThumbnail {
                    key: key.clone(),
                    index,
                    width,
                    height,
                    rgba,
                });
            }
        }
    });
}

fn publish_table_paths_async(
    st: &mut BackendState,
    circle_id: String,
    paths: Vec<PathBuf>,
    note: Option<String>,
    drop_pos: Option<[f32; 2]>,
) {
    if paths.is_empty() {
        st.push_toast("warn", "未选择文件", "请选择至少一个文件或文件夹放到共享茶几。", None);
        return;
    }
    if let Some(id) = tea::raw(&circle_id) {
        st.tea.publish_files(id, paths, note, drop_pos);
        return;
    }
    let Some(ref hub) = st.hub_client else {
        st.push_toast("warn", "引擎尚未就绪", "请先完成系统权限授权。", Some("perms"));
        return;
    };
    let hub = hub.clone();
    let tx = st.internal_tx.clone();
    // Publish a multi-file drop as one cohesive macOS-style stack so it displays as a fanned pile
    // and family members download the entire batch together in one click.
    tokio::spawn(async move {
        let result = hub
            .publish_table_files_with_paths(circle_id, paths, note, Some(24 * 60 * 60 * 1000))
            .await;
        let (result, paths) = match result {
            Ok((item, paths)) => (Ok(item), paths),
            Err(e) => (Err(e), Vec::new()),
        };
        let _ = tx.send(InternalEvent::TablePublishFinished {
            paths,
            drop_pos,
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
        let msg = "连接地址缺少有效的配对码（fp），已拒绝未校验连接；请手动输入 IP:端口".to_owned();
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
    st.drive_personal();
    st.drive_tables();
    if st.platform_ready && !st.reconnect_paused {
        st.restore_circle_connections();
    }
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
        IpcCommand::Peers => {
            let _ = req.reply.send(Ok(json!(st.updates())));
        }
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
            let Some(generation) = st.screen_generation(&device_id) else {
                let _ = req.reply.send(Err("目标屏幕未连接或不支持跨屏".to_owned()));
                return;
            };
            if let Some(edge_str) = edge {
                handle_ui_command(
                    st,
                    UiCommand::PlacePeerRelative {
                        generation,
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
                        generation,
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
        InternalEvent::Tea(event) => st.handle_table_event(&event),
        InternalEvent::ListenerReady {
            session_gen,
            listener_gen,
            listen_addr,
            bound_port,
        } => {
            if session_gen != st.session_gen || listener_gen != st.listener_gen || !st.listening {
                return;
            }
            st.listening = true;
            st.listen_port = bound_port;
            st.listen_addr.clone_from(&listen_addr);
            st.listen_error = None;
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
            if let Some(ref addr) = listen_addr {
                st.push_log("info", &format!("本机已进入局域网可被发现状态（{addr}）"));
            } else {
                st.push_log(
                    "warn",
                    &format!("已监听端口 {bound_port}，但尚未检测到可用局域网 IP（联网后自动刷新）"),
                );
            }
            st.push_state();
        }
        InternalEvent::ListenerStopped {
            session_gen,
            listener_gen,
            error,
        } => {
            if session_gen != st.session_gen || listener_gen != st.listener_gen {
                return;
            }
            if let Some(ref mut disc) = st.discovery {
                disc.unadvertise();
            }
            st.listener = None;
            st.listening = false;
            st.listen_addr = None;
            st.listen_error.clone_from(&error);
            let err_msg = error
                .clone()
                .unwrap_or_else(|| "listener stopped before ready".to_owned());
            for tx in st.pending_listen_replies.drain(..) {
                let _ = tx.send(Err(err_msg.clone()));
            }
            if let Some(e) = error {
                st.push_log("error", &e);
                st.push_toast("error", "局域网接入服务异常停止", &e, Some("settings"));
            }
            st.push_state();
        }
        InternalEvent::PersonalReady {
            session_gen,
            listener_gen,
            manual,
            dial,
            result,
        } => {
            if session_gen != st.session_gen
                || listener_gen.is_some_and(|g| g != st.listener_gen || !st.listening)
            {
                if let Ok(session) = result {
                    session.close("stale personal session");
                }
                return;
            }
            if let Some(fp) = dial {
                st.finish_personal_dial(&fp, result.is_ok());
            }
            st.refresh_personal();
            match result {
                Ok(session) => st.activate_peer_session(session, listener_gen, None),
                Err(error) if manual => st.push_toast("error", "未能加入我的设备", &error, None),
                Err(error) => st.push_diag_log("warn", "personal", &error),
            }
            st.push_state();
        }
        InternalEvent::SessionAccepted {
            session_gen,
            listener_gen,
            session,
        } => {
            if session_gen != st.session_gen || listener_gen != st.listener_gen || !st.listening {
                session.close("listener stopped");
                return;
            }
            let peer_id = session.remote_device().id.as_str().to_owned();
            let platform = session.remote_device().platform;
            let fp = session.remote_fingerprint().short_code();
            let remote_addr = session.remote_addr().to_string();

            if session.table_only() {
                st.tea
                    .engine
                    .accept(session, !st.effective_require_trusted_pairing());
                return;
            }
            if session.personal_link() == Some(PersonalLink::Resume) {
                st.accept_personal(session, listener_gen);
                return;
            }
            if session.personal_link().is_none() && st.personal.has_code(&fp) {
                session.close("personal admission required");
                return;
            }
            let is_trusted_fp = session.personal_link().is_none()
                && st.config.trusted_fingerprints.contains_key(&fp);
            if st.effective_require_trusted_pairing() && !is_trusted_fp {
                session.close("strict trusted-only mode");
                st.push_log(
                    "warn",
                    &format!("已拦截未配对设备 `{peer_id}`（配对码 {fp}）：当前为仅允许已配对设备模式"),
                );
                return;
            }
            // If this inbound QUIC session carries an atomic direct LAN circle invitation,
            // hold it OUTSIDE DeskHubRuntime until the local user accepts/declines so the
            // user explicitly chooses their device role and CircleInviteReply is sent first.
            if let Some(offer) = session.take_initial_circle_invite() {
                queue_inbound_circle_invite(
                    st,
                    offer,
                    &peer_id,
                    &fp,
                    remote_addr,
                    PendingCircleInviteSource::InboundSession {
                        session: Box::new(session),
                        listener_gen,
                    },
                );
                return;
            }
            if !is_trusted_fp
                && let Some(att) = session.take_initial_space_attestation()
            {
                let full_fp_hex = session.remote_fingerprint().full_hex();
                let now = now_epoch_ms();
                let revoked = st
                    .config
                    .revoked_fingerprints
                    .iter()
                    .any(|r| r.eq_ignore_ascii_case(&fp));
                let local_space_pubkey = st
                    .space_identity
                    .public_key_raw_b64()
                    .unwrap_or_default();
                let att_valid = !revoked && verify_space_attestation(&att, &full_fp_hex).is_ok();
                let same_personal_space = att_valid
                    && st.config.device_mode == DeviceMode::Personal
                    && !local_space_pubkey.is_empty()
                    && att.space_pubkey_b64 == local_space_pubkey;
                let matched_circles = if att_valid && !same_personal_space {
                    st.config
                        .authorized_circles_for_space_pubkey(&att.space_pubkey_b64, now)
                } else {
                    Vec::new()
                };
                if same_personal_space && st.personal.has_history() {
                    session.close("legacy space admission disabled");
                    return;
                }
                if same_personal_space {
                    st.config.bind_space_attested_personal_peer(
                        &fp,
                        &peer_id,
                        &att.space_fp,
                        &att.space_pubkey_b64,
                        &att.owner_label,
                        now,
                    );
                    st.trust_store.trust_code(&fp);
                    let _ = st.persist_config();
                    st.activate_peer_session(session, Some(listener_gen), None);
                    st.sync_hub_profile_and_policies();
                    st.push_diag_log(
                        "info",
                        "circle",
                        &format!("我的设备 `{peer_id}` 已通过个人空间签名自动接入"),
                    );
                    st.push_state();
                } else if matched_circles.is_empty() {
                    session.close("unauthorized space attestation");
                } else {
                    st.config.bind_space_attested_circle_peer(
                        &fp,
                        &peer_id,
                        &att.space_fp,
                        &att.space_pubkey_b64,
                        &att.owner_label,
                        &matched_circles,
                        now,
                    );
                    st.trust_store.trust_code(&fp);
                    let _ = st.persist_config();
                    st.activate_peer_session(session, Some(listener_gen), None);
                    st.sync_hub_profile_and_policies();
                    st.push_diag_log(
                        "info",
                        "circle",
                        &format!(
                            "茶几成员设备 `{peer_id}`（{}）已通过空间校验自动接入茶几",
                            att.owner_label
                        ),
                    );
                    st.push_state();
                }
                return;
            }
            let prior_fp_for_same_id = st
                .config
                .trusted_fingerprints
                .iter()
                .find(|(known_fp, known_id)| {
                    *known_id == &peer_id && !known_fp.eq_ignore_ascii_case(&fp)
                })
                .map(|(known_fp, _)| known_fp.clone());

            if is_trusted_fp {
                st.activate_peer_session(session, Some(listener_gen), None);
                st.push_state();
            } else {
                // Hold untrusted inbound sessions OUTSIDE DeskHubRuntime until user explicitly approves.
                // Deduplicate by fingerprint so retries from the same peer replace the stale socket
                // rather than stacking duplicate approval banners. Reuse `pending_id` ONLY when both
                // fingerprint and device_id are identical so an open review modal stays attached to
                // the live retry socket without ever transferring approval across identities.
                let reusable_id = st
                    .pending_inbound
                    .iter()
                    .find(|p| {
                        p.session.remote_fingerprint() == session.remote_fingerprint()
                            && p.session.personal_link() == session.personal_link()
                            && p.device_id == peer_id
                    })
                    .map(|p| p.pending_id.clone());
                let replaced_existing = st.clear_pending_inbound_for_fp(
                    &fp,
                    "replaced by newer inbound request",
                ) > 0;
                let pending_id = reusable_id.unwrap_or_else(|| {
                    let id = format!("p{}", st.next_pending_id);
                    st.next_pending_id = st.next_pending_id.saturating_add(1);
                    id
                });
                if st.pending_inbound.len() >= 8 {
                    let evicted = st.pending_inbound.remove(0);
                    evicted.session.close("too many pending inbound peers");
                }
                let (suggested_relation, owner_label, space_fp) = st.infer_relation_for_peer(&fp);
                let suggested_circles = st.suggest_circles_for_inbound(&fp);
                st.pending_inbound.push(PendingInboundSession {
                    pending_id,
                    listener_gen,
                    device_id: peer_id.clone(),
                    platform,
                    fingerprint: fp.clone(),
                    remote_addr,
                    received_at_ms: now_epoch_ms(),
                    owner_label,
                    space_fp,
                    suggested_relation,
                    suggested_circles,
                    session,
                });
                if !replaced_existing {
                    let _ = st.proxy.send_event(UiPushEvent::AttentionPendingInbound);
                }
                if let Some(old_fp) = prior_fp_for_same_id {
                    st.push_log(
                        "error",
                        &format!(
                            "警告：同名设备「{peer_id}」身份指纹发生变化（旧={old_fp} -> 新={fp}），已拦截自动信任，需人工重新核对"
                        ),
                    );
                    if !replaced_existing {
                        st.push_toast(
                            "error",
                            &format!("同名设备「{peer_id}」指纹已变化"),
                            &format!("旧指纹 {old_fp}，新指纹 {fp}。已拒绝沿用历史授权，请确认后决定是否允许。"),
                            Some("desk"),
                        );
                    }
                } else {
                    st.push_log(
                        "warn",
                        &format!("收到未知设备「{peer_id}」（配对码 {fp}）的接入请求，等待人工确认"),
                    );
                    if !replaced_existing {
                        st.push_toast(
                            "warn",
                            &format!("新设备「{peer_id}」请求接入"),
                            &format!("配对码 {fp} · 尚未激活会话，请在顶部横幅核对后点击允许。"),
                            Some("desk"),
                        );
                    }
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
            if st
                .personal
                .has_code(&session.remote_fingerprint().short_code())
            {
                session.close("personal admission required");
                if let Some(tx) = reply {
                    let _ = tx.send(Err("请从我的设备恢复连接".to_owned()));
                }
                return;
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

            if !is_reconnect { st.paused_peers.remove(&peer_id); }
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
            st.activate_peer_session(session, None, None);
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
            listener_gen,
            peer_id,
            local_version,
            remote_version,
            message,
        } => {
            if session_gen != st.session_gen || listener_gen != st.listener_gen {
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
        InternalEvent::OutboundCircleInviteConnected {
            session_gen,
            invite_id,
            session,
            reply,
        } => {
            if session_gen != st.session_gen {
                session.close("session stopped");
                return;
            }
            let peer_id = session.remote_device().id.as_str().to_owned();
            let peer_fp = session.remote_fingerprint().short_code();
            complete_outbound_circle_invite_reply(
                st,
                invite_id,
                &peer_id,
                &peer_fp,
                &reply,
                Some(session),
            );
        }
        InternalEvent::OutboundCircleInviteFailed {
            session_gen,
            invite_id,
            target_device_id,
            error,
            version_mismatch,
        } => {
            if session_gen != st.session_gen {
                return;
            }
            st.pending_outbound_circle_invites
                .retain(|inv| inv.invite_id != invite_id);
            if let Some((peer_id, local_v, remote_v)) = version_mismatch {
                record_version_mismatch(st, peer_id, local_v, remote_v, &error);
                return;
            }
            st.push_log(
                "warn",
                &format!("向 `{target_device_id}` 发送茶几邀请失败：{error}"),
            );
            st.push_toast(
                "warn",
                &format!("邀请 {target_device_id} 未成功"),
                &error,
                None,
            );
            st.push_state();
        }
        InternalEvent::OutboundSpaceAttestedConnected {
            session_gen,
            session,
        } => {
            if session_gen != st.session_gen {
                session.close("session stopped");
                return;
            }
            let peer_id = session.remote_device().id.as_str().to_owned();
            let fp = session.remote_fingerprint().short_code();
            let full_fp_hex = session.remote_fingerprint().full_hex();
            let now = now_epoch_ms();
            let revoked = st
                .config
                .revoked_fingerprints
                .iter()
                .any(|r| r.eq_ignore_ascii_case(&fp));
            let verified_att = session.take_initial_space_attestation().filter(|att| {
                !revoked && verify_space_attestation(att, &full_fp_hex).is_ok()
            });
            let Some(att) = verified_att else {
                session.close("invalid server space attestation");
                return;
            };
            let local_space_pubkey = st
                .space_identity
                .public_key_raw_b64()
                .unwrap_or_default();
            let same_personal_space = st.config.device_mode == DeviceMode::Personal
                && !local_space_pubkey.is_empty()
                && att.space_pubkey_b64 == local_space_pubkey;
            let matched_circles = if same_personal_space {
                Vec::new()
            } else {
                st.config
                    .authorized_circles_for_space_pubkey(&att.space_pubkey_b64, now)
            };
            if st.personal.has_code(&fp) || (same_personal_space && st.personal.has_history()) {
                session.close("legacy space admission disabled");
                return;
            }
            if !same_personal_space && matched_circles.is_empty() {
                session.close("unauthorized server space attestation");
                return;
            }
            let already_connected = st
                .connected_peers
                .iter()
                .any(|p| p.device.id.as_str() == peer_id)
                || st
                    .peer_fingerprints
                    .values()
                    .any(|existing| existing.eq_ignore_ascii_case(&fp));
            if already_connected {
                session.close("duplicate space-attested session");
                return;
            }
            if same_personal_space {
                st.config.bind_space_attested_personal_peer(
                    &fp,
                    &peer_id,
                    &att.space_fp,
                    &att.space_pubkey_b64,
                    &att.owner_label,
                    now,
                );
            } else {
                st.config.bind_space_attested_circle_peer(
                    &fp,
                    &peer_id,
                    &att.space_fp,
                    &att.space_pubkey_b64,
                    &att.owner_label,
                    &matched_circles,
                    now,
                );
            }
            st.trust_store.trust_code(&fp);
            let _ = st.persist_config();
            let remote_addr = session.remote_addr();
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
                    device_id: peer_id.clone(),
                    addr: remote_addr,
                    candidate_addrs,
                    expected_fingerprint: Some(fp),
                    remember_trust: true,
                    attempt: 0,
                    next_retry_at: tokio::time::Instant::now(),
                    in_flight: false,
                },
            );
            st.activate_peer_session(session, None, None);
            st.sync_hub_profile_and_policies();
            st.push_diag_log(
                "info",
                "circle",
                &if same_personal_space {
                    format!("已通过个人空间自动发现并连接我的设备 `{peer_id}`")
                } else {
                    format!(
                        "已自动发现并接入茶几成员设备 `{peer_id}`（{}）",
                        att.owner_label
                    )
                },
            );
            st.push_state();
        }
        InternalEvent::OutboundSpaceAttestedFailed {
            session_gen,
            fingerprint,
        } => {
            if session_gen != st.session_gen {
                return;
            }
            st.auto_circle_connect_attempts
                .insert(fingerprint, tokio::time::Instant::now());
        }
        InternalEvent::FilesPicked { recipient, paths } => {
            send_files_to_pinned_peer(st, recipient, paths);
        }
        InternalEvent::TableFilesPicked {
            circle_id,
            note,
            paths,
        } => {
            if table_is_available(st, &circle_id) {
                publish_table_paths_async(st, circle_id, paths, note, None);
            }
        }
        InternalEvent::TablePublishFinished {
            paths,
            drop_pos,
            result,
        } => match result {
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
                let item_key = format!("{}:{}", item.source.as_str(), item.id.0);
                st.edit_layout(&item, drop_pos, None);
                if !paths.is_empty() {
                    spawn_table_thumbnails_for_paths(item_key, paths, st.proxy.clone(), st.hub_client.clone().map(|hub| (hub, item.clone())));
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
                    "在线成员现在可以拿取副本。",
                    Some("share_table"),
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
                st.push_event("files_offered", &json!({
                    "target": target_id, "name": first_name, "count": count, "ts_ms": now_epoch_ms(),
                }));
                let summary = if count == 1 {
                    format!("「{first_name}」等待对方接收。")
                } else {
                    format!("「{first_name}」等 {count} 个文件等待对方接收。")
                };
                st.push_log("ok", &format!("已通知 {target_id}，{summary}"));
                st.push_toast("ok", &format!("已通知 {target_id}"), &summary, Some("share"));
            }
            Err(err) => {
                st.push_log("error", &format!("发送文件到 `{target_id}` 失败：{err}"));
                st.push_toast("error", "文件发送失败", &err, Some("share"));
            }
        },
        InternalEvent::InboxDirPicked { path } => {
            if let Err(e) = std::fs::create_dir_all(&path) {
                st.push_toast("error", "无法使用所选目录", &e.to_string(), None);
                return;
            }
            st.config.inbox_dir = Some(path.display().to_string());
            st.inbox_dir.clone_from(&path);
            st.tea.engine.set_inbox(path.clone());
            if let Some(ref hub) = st.hub_client {
                let _ = hub.send(HubCommand::SetInboxDir { path: path.clone() });
            }
            let _ = st.persist_config();
            st.push_log("ok", &format!("接收文件保存目录已更改为：{}", path.display()));
            st.push_toast(
                "ok",
                "已更新接收文件保存位置",
                &format!(
                    "{}（仅影响接收文件保存，不会扩大远程文件访问授权）",
                    path.display()
                ),
                None,
            );
            st.push_state();
        }
        InternalEvent::UpdateCheckFinished {
            manual,
            requester,
            result,
        } => {
            st.update_in_flight = false;
            st.local_update.updated_at_ms = now_epoch_ms();
            let auto_install = requester
                .as_ref()
                .is_some_and(|r| st.can_finish_remote_check(r));
            match result {
                Ok(CheckOutcome::UpToDate {
                    latest_version,
                    channel,
                }) => {
                    st.update_channel = channel;
                    st.cached_release = None;
                    st.local_update.available_version = None;
                    st.local_update.release_notes = None;
                    st.local_update.downloaded_bytes = 0;
                    st.local_update.total_bytes = 0;
                    st.local_update.stage = UpdateStage::UpToDate;
                    st.local_update.message = Some(format!("当前已是最新版本 v{latest_version}"));
                    st.broadcast_local_update_status();
                    st.push_state();
                    if manual && st.updates().found > 0 {
                        let _ = st.proxy.send_event(UiPushEvent::OpenUpdateDialog);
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
                    st.update_channel.clone_from(&release.channel);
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
                    if manual && st.config.skipped_update_version.is_some() {
                        st.config.skipped_update_version = None;
                        let _ = st.persist_config();
                    }
                    st.broadcast_local_update_status();
                    st.push_log("ok", &format!("发现 Unbezel 新版本 v{version}"));
                    st.push_state();

                    if auto_install {
                        start_local_download_and_install(st, release);
                    } else if manual {
                        let _ = st.proxy.send_event(UiPushEvent::OpenUpdateDialog);
                        st.push_toast(
                            "info",
                            &format!("发现新版本 v{version}"),
                            "已在更新弹窗中展示详情，可更新本机或全部个人设备。",
                            None,
                        );
                    }
                }
                Err(err) => {
                    st.cached_release = None;
                    st.local_update.available_version = None;
                    st.local_update.release_notes = None;
                    st.local_update.stage = UpdateStage::Failed;
                    st.local_update.message = Some(err.clone());
                    st.broadcast_local_update_status();
                    st.push_log("warn", &format!("检查更新失败：{err}"));
                    st.push_state();
                    if manual || auto_install {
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
            if !st.personal.has_history() {
                st.broadcast_local_update_status();
            }
            st.push_state();
        }
        InternalEvent::UpdateDownloadFinished { version, result } => {
            st.update_in_flight = false;
            match result {
                Ok(staged) => {
                    st.updating_for_restart = true;
                    st.local_update.stage = UpdateStage::Installing;
                    st.local_update.message = Some(format!("正在安装 v{version}…"));
                    st.local_update.updated_at_ms = now_epoch_ms();
                    st.broadcast_local_update_status();
                    st.push_state();

                    // Hold the Windows elevated lifecycle lock across helper teardown AND installer
                    // spawn so no concurrent connect/setup can race update preparation, and abort
                    // installer launch if helper exit cannot be confirmed.
                    let elev_guard = if cfg!(target_os = "windows") {
                        let guard = st.win_elevated_op_lock.lock().await;
                        let exited = tokio::task::spawn_blocking(disconnect_windows_elevated_input)
                            .await
                            .unwrap_or(false);
                        if !exited {
                            drop(guard);
                            st.updating_for_restart = false;
                            let err = "提权输入助手未能及时退出，请先在「系统权限」关闭管理员窗口控制后再重试更新".to_owned();
                            st.local_update.stage = UpdateStage::Failed;
                            st.local_update.message = Some(err.clone());
                            st.local_update.updated_at_ms = now_epoch_ms();
                            st.broadcast_local_update_status();
                            st.push_diag_log("error", "updater", &err);
                            st.push_toast("error", "无法启动更新安装", &err, Some("perms"));
                            st.push_state();
                            return;
                        }
                        Some(guard)
                    } else {
                        None
                    };

                    let spawn_res = updater::spawn_apply_helper(&staged);
                    drop(elev_guard);

                    match spawn_res {
                        Ok(()) => {
                            st.local_update.stage = UpdateStage::Restarting;
                            st.local_update.message =
                                Some(format!("正在重启以完成 v{version} 更新…"));
                            st.local_update.updated_at_ms = now_epoch_ms();
                            st.broadcast_local_update_status();
                            st.push_diag_log(
                                "ok",
                                "updater",
                                &format!("v{version} 校验通过，正在切换版本并自动重启…"),
                            );
                            st.push_state();
                            // Let control frames (including remote triggers & Restarting status) flush.
                            time::sleep(Duration::from_millis(450)).await;
                            st.stop_listener(true).await;
                            st.disconnect_all_peers();
                            let _ = st.proxy.send_event(UiPushEvent::QuitForUpdate);
                        }
                        Err(err) => {
                            st.updating_for_restart = false;
                            st.local_update.stage = UpdateStage::Failed;
                            st.local_update.message = Some(err.clone());
                            st.local_update.updated_at_ms = now_epoch_ms();
                            st.broadcast_local_update_status();
                            st.push_diag_log(
                                "error",
                                "updater",
                                &format!("启动更新安装器失败：{err}"),
                            );
                            st.push_toast("error", "安装更新失败", &err, None);
                            // Restore the elevated helper if installer launch failed.
                            st.spawn_startup_win_elevated_connect();
                            st.push_state();
                        }
                    }
                }
                Err(err) => {
                    st.cached_release = None;
                    st.local_update.available_version = None;
                    st.local_update.release_notes = None;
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
        InternalEvent::WinElevatedOpFinished {
            op_id,
            action,
            enabled_target,
            status,
            result,
        } => {
            if st.win_elevated_active_op == Some(op_id) {
                st.win_elevated_active_op = None;
            }
            match result {
                Ok(()) => {
                    if let Some(en) = enabled_target {
                        st.config.win_elevated_input = en;
                        st.persist_config();
                    }
                    match action {
                        "enable" => {
                            st.push_diag_log(
                                "ok",
                                "platform",
                                "已开启 Windows 管理员窗口控制，助手已连接",
                            );
                            st.push_toast(
                                "ok",
                                "已开启管理员窗口控制",
                                "现在可以从其他设备直接操作任务管理器与管理员窗口，后续启动无需再次 UAC。",
                                None,
                            );
                        }
                        "disable" => {
                            st.push_diag_log(
                                "info",
                                "platform",
                                "已关闭 Windows 管理员窗口控制并移除计划任务",
                            );
                            st.push_toast(
                                "info",
                                "已关闭管理员窗口控制",
                                "已断开提权输入助手并移除对应计划任务。",
                                None,
                            );
                        }
                        "reconnect" => {
                            st.push_diag_log(
                                "ok",
                                "platform",
                                "Windows 管理员输入助手已重新连接",
                            );
                            st.push_toast(
                                "ok",
                                "管理员输入助手已连接",
                                "已恢复控制管理员窗口，并已开启启动自动连接。",
                                None,
                            );
                        }
                        _ => {
                            if status.helper_connected || status.process_elevated {
                                st.push_diag_log(
                                    "ok",
                                    "platform",
                                    "启动时已自动连接 Windows 管理员输入助手",
                                );
                            }
                        }
                    }
                }
                Err(err) => {
                    if action == "startup_connect" {
                        st.push_diag_log(
                            "warn",
                            "platform",
                            &format!("启动自动连接管理员输入助手失败：{err}"),
                        );
                    } else {
                        st.push_diag_log(
                            "warn",
                            "platform",
                            &format!("管理员窗口控制操作失败：{err}"),
                        );
                        st.push_toast("warn", "管理员窗口控制未生效", &err, Some("perms"));
                    }
                }
            }
            st.push_state();
            st.push_permissions();
        }
        InternalEvent::Hub(note) => match note {
            HubNotification::PersonalConnected { .. } => {}
            HubNotification::PeerConnected(snap) => {
                if !snap.fingerprint.trim().is_empty() {
                    st.peer_fingerprints.insert(
                        snap.device.id.as_str().to_owned(),
                        snap.fingerprint.trim().to_ascii_uppercase(),
                    );
                }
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
                if st.personal.allows(&snap.fingerprint.to_ascii_lowercase()) {
                    st.personal_attempts
                        .remove(&snap.fingerprint.to_ascii_lowercase());
                }
                if !st.personal.has_history()
                    && st.peer_relation_for_device(snap.device.id.as_str())
                        == PeerRelation::Personal
                    && let Some(ref hub) = st.hub_client
                {
                    let _ = hub.send_update_status(snap.device.id.clone(), st.local_update.clone());
                    let _ = hub.query_peer_update_status(Some(snap.device.id.clone()));
                }
            }
            HubNotification::PeerDisconnected { device_id, reason } => {
                for item in &st.shared_table_items {
                    if item.source == device_id && let Some(t) = st.table_transfers.get(&table::layout_key(item)) {
                        t.meter.failed.store(true, Ordering::Release);
                    }
                }
                if st
                    .last_offer
                    .as_ref()
                    .is_some_and(|offer| offer.source == device_id.as_str())
                {
                    st.last_offer = None;
                }
                let disconnected_fp = st.peer_fingerprints.remove(device_id.as_str());
                st.peer_listener_gen.remove(device_id.as_str());
                st.prune_retired_listener_nodes();
                st.pending_circle_invites.retain(|inv| {
                    !matches!(&inv.source, PendingCircleInviteSource::ConnectedPeer(id) if id == &device_id)
                });
                st.pending_outbound_circle_invites.retain(|inv| {
                    !(inv.via_hub
                        && (inv.target_device_id == device_id.as_str()
                            || disconnected_fp.as_deref().is_some_and(|fp| {
                                !inv.target_fingerprint.is_empty()
                                    && inv.target_fingerprint.eq_ignore_ascii_case(fp)
                            })))
                });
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
                // Reconcile `peer_fingerprints` strictly against the hub's authoritative connected
                // peer list so reconnect/glare races can never drop a peer's fingerprint and cause
                // CircleMember devices to lose their profile lookup.
                let mut active_fps = HashMap::with_capacity(peers.len());
                for p in &peers {
                    let norm = p.fingerprint.trim().to_ascii_uppercase();
                    if !norm.is_empty() {
                        active_fps.insert(p.device.id.as_str().to_owned(), norm);
                    }
                }
                st.peer_fingerprints = active_fps;
                let mut layout_changed = false;
                for p in &peers {
                    if !st.is_screen_peer(p) || st.personal.has_seen(&p.fingerprint) {
                        continue;
                    }
                    let pos = [p.origin_x_mm, p.origin_y_mm];
                    if st.config.saved_layouts.get(p.device.id.as_str()) != Some(&pos) {
                        st.config
                            .saved_layouts
                            .insert(p.device.id.as_str().to_owned(), pos);
                        layout_changed = true;
                    }
                }
                let should_broadcast = st.pending_layout_broadcast;
                st.pending_layout_broadcast = false;
                if layout_changed || should_broadcast {
                    let _ = st.persist_config();
                }
                st.connected_peers = peers;
                if should_broadcast {
                    st.broadcast_desk_layout_sync(None);
                }
                st.peer_listener_gen.retain(|id, _| {
                    st.connected_peers
                        .iter()
                        .any(|p| p.device.id.as_str() == id)
                });
                st.prune_retired_listener_nodes();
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
                focus_reason_label(f.reason).clone_into(&mut st.focus_reason);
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
                source,
                payload_id,
                relative_path,
                saved_path,
                bytes_transferred,
                blake3_hex,
                elapsed,
            } => {
                let file_id = st.next_shelf_file_id;
                st.next_shelf_file_id = st.next_shelf_file_id.saturating_add(1);
                let dto = ShelfLandingDto {
                    id: file_id,
                    relative_path: relative_path.clone(),
                    saved_path: saved_path.display().to_string(),
                    bytes: bytes_transferred,
                    elapsed_ms: u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX),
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
                // Peer payload counters can overlap. A later inbox write also invalidates
                // any other card that used the same destination.
                st.table_saved_paths.retain(|_, saved| {
                    saved.retain(|_, path| path != &saved_path);
                    !saved.is_empty()
                });
                if let Some(item) = st
                    .shared_table_items
                    .iter()
                    .find(|it| it.source == source && it.id == payload_id)
                {
                    let key = format!("{}:{}", item.source.as_str(), item.id.0);
                    st.table_saved_paths
                        .entry((source, payload_id, item.created_at_ms))
                        .or_default()
                        .insert(relative_path, saved_path.clone());
                    spawn_table_thumbnails_for_paths(
                        key,
                        vec![saved_path.clone()],
                        st.proxy.clone(),
                        None,
                    );
                }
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
                    "「{holder_label}」（{holder}）正在操作「{target}」，请稍后重试。"
                );
                st.push_log("warn", &msg);
                st.push_toast("warn", "公用电脑正在使用中", &msg, Some("desk"));
                st.push_state();
            }
            HubNotification::TableMetadata(data) => st.apply_metadata(data),
            HubNotification::MobileFilesHosted { item, files } => {
                st.table_saved_paths.insert((item.source, item.id, item.created_at_ms), files.into_iter().collect());
            }
            HubNotification::TableItemAdded(item) => {
                st.ensure_layout(&item);
                if item.source == st.local_device.id
                    && let Some(layout) = st.config.table_layouts.get(&table::layout_key(&item))
                    && let Some(hub) = &st.hub_client {
                    let _ = hub.send(HubCommand::TableMetadata(item.metadata(unbezel_proto::TableContent::Layout(layout.clone()))));
                }
                let is_remote = item.source != st.local_device.id;
                st.shared_table_items
                    .retain(|existing| !(existing.source == item.source && existing.id == item.id));
                st.shared_table_items.insert(0, item.clone());
                st.shared_table_items.truncate(64);
                if is_remote {
                    let summary = format_remote_table_log_summary(
                        &item.owner_label,
                        &item.kind,
                        item.total_bytes,
                    );
                    st.push_log("info", &summary);
                    if st.config.table_drawer_mode == DrawerMode::Off {
                        st.push_toast("info", "共享茶几有新内容", &summary, Some("share_table"));
                    } else {
                        // Keep private note contents out of the always-on-top notification.
                        let summary = match &item.kind {
                            SharedTableKind::TextSnippet { .. } => {
                                format!("{} 放入了一条便签", item.owner_label)
                            }
                            SharedTableKind::Files { entries } => {
                                format!("{} 放入了 {} 个文件", item.owner_label, entries.len())
                            }
                        };
                        let _ = st.proxy.send_event(UiPushEvent::TableDrawerPeek {
                            circle_id: item.circle_id.clone(),
                            summary,
                        });
                    }
                }
                st.push_state();
            }
            HubNotification::TableItemRemoved { source, circle_id, payload_id } => {
                st.remove_card(&source, &circle_id, payload_id);
                let _ = st.persist_config();
                st.push_state();
            }
            HubNotification::TableSnapshotUpdated { source, circle_id, mut items } => {
                // A snapshot replaces only this publisher's rows, including an empty snapshot.
                st.shared_table_items.retain(|it| it.source != source || it.circle_id != circle_id);
                items.sort_by_key(|it| (it.created_at_ms, it.id));
                for item in items {
                    st.ensure_layout(&item);
                    if let Some(layout) = st.config.table_layouts.get(&table::layout_key(&item))
                        && layout.editor == st.local_device.id && layout.revision > 0
                        && let Some(hub) = &st.hub_client {
                        let _ = hub.send(HubCommand::TableMetadata(item.metadata(unbezel_proto::TableContent::Layout(layout.clone()))));
                    }
                    st.shared_table_items.push(item);
                }
                st.shared_table_items.sort_by_key(|a| std::cmp::Reverse(a.created_at_ms));
                st.shared_table_items.truncate(64);
                st.push_state();
            }
            HubNotification::TableDrawerApproach { edge, inside } => {
                let _ = st
                    .proxy
                    .send_event(UiPushEvent::TableDrawerApproach { edge, inside });
            }
            HubNotification::TableDrawerRequested { active, edge } => {
                let _ = st
                    .proxy
                    .send_event(UiPushEvent::TableDrawer { active, edge });
            }
            HubNotification::TableDrawerAtPointer { edge, point } => {
                let _ = st
                    .proxy
                    .send_event(UiPushEvent::TableDrawerAtPointer { edge, point });
            }
            HubNotification::TableDrawerToggleRequested { edge } => {
                let _ = st
                    .proxy
                    .send_event(UiPushEvent::TableDrawerToggle { edge });
            }
            HubNotification::PeerUpdateStatus(status) => {
                let peer_key = status.device.as_str().to_owned();
                if st.personal.has_history()
                    || st.peer_relation_for_device(&peer_key) != PeerRelation::Personal
                {
                    return;
                }
                let was_restarting = st.peer_updates.get(&peer_key).is_some_and(|prev| {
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
                if !st.personal.has_history()
                    && st.peer_relation_for_device(from.as_str()) == PeerRelation::Personal
                    && let Some(ref hub) = st.hub_client
                {
                    let _ = hub.send_update_status(from, st.local_update.clone());
                }
            }
            HubNotification::PersonalUpdateRequest {
                from,
                fingerprint,
                generation,
                request,
            } => {
                if st.personal.allows(&fingerprint) {
                    st.remote_update(
                        Requester {
                            from,
                            fingerprint,
                            generation,
                        },
                        &request,
                    );
                }
            }
            HubNotification::RemoteUpdateRequested { from, request } => {
                if !st.personal.has_history()
                    && let Some(p) = st.connected_peers.iter().find(|p| p.device.id == from)
                {
                    st.remote_update(
                        Requester {
                            from,
                            fingerprint: p.fingerprint.clone(),
                            generation: p.generation,
                        },
                        &request,
                    );
                }
            }
            HubNotification::CircleInviteReceived { from, offer } => {
                let Some(fp) = st.peer_fingerprints.get(from.as_str()).cloned() else {
                    return;
                };
                let remote_addr = st
                    .connected_peers
                    .iter()
                    .find(|p| p.device.id == from)
                    .map_or_else(String::new, |p| p.remote_addr.clone());
                let inviter_id = from.as_str().to_owned();
                queue_inbound_circle_invite(
                    st,
                    offer,
                    &inviter_id,
                    &fp,
                    remote_addr,
                    PendingCircleInviteSource::ConnectedPeer(from),
                );
            }
            HubNotification::CircleInviteReplied { from, reply } => {
                let Some(fp) = st.peer_fingerprints.get(from.as_str()).cloned() else {
                    return;
                };
                complete_outbound_circle_invite_reply(
                    st,
                    reply.invite_id,
                    from.as_str(),
                    &fp,
                    &reply,
                    None,
                );
            }
            HubNotification::SpaceSyncReady { peer_id } => {
                st.send_space_sync_to_peer(&peer_id);
            }
            HubNotification::SpaceSyncReceived {
                from,
                full_fingerprint_hex,
                payload,
            } => {
                handle_space_sync_received(st, &from, &full_fingerprint_hex, *payload);
            }
            HubNotification::LayoutSyncReady { peer_id } => {
                st.send_desk_layout_sync_to_peer(&peer_id);
            }
            HubNotification::DeskLayoutSyncReceived { from, payload } => {
                handle_desk_layout_sync_received(st, &from, &payload);
            }
            HubNotification::UipiBlocked { count } => {
                st.push_diag_log(
                    "warn",
                    "platform",
                    &format!(
                        "远端输入注入失败（累计 {count} 次，可能是任务管理器等管理员窗口拦截），可在「设置 → 系统权限」开启管理员窗口控制。"
                    ),
                );
                st.push_toast(
                    "warn",
                    "远端输入注入受阻",
                    "可能是任务管理器等管理员窗口拦截了输入，可在「系统权限」开启管理员窗口控制。",
                    Some("perms"),
                );
                st.push_permissions();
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

#[allow(clippy::too_many_lines)]
fn handle_space_sync_received(
    st: &mut BackendState,
    from: &DeviceId,
    full_fingerprint_hex: &str,
    payload: SpaceSyncMessage,
) {
    if st.personal.has_history() {
        return;
    }
    if verify_space_attestation(&payload.attestation, full_fingerprint_hex).is_err() {
        st.push_diag_log(
            "warn",
            "circle",
            &format!("忽略来自 `{from}` 的无效空间签名（证书不匹配或验签失败）"),
        );
        return;
    }

    let now = now_epoch_ms();
    let att = &payload.attestation;
    let Some(short_fp) = st.peer_fingerprints.get(from.as_str()).cloned() else {
        return;
    };
    let norm_fp = short_fp.to_ascii_uppercase();
    let local_relation = st.peer_relation_for_device(from.as_str());
    let mut config_changed = false;
    let mut space_identity_changed = false;

    // 1. Record verified space metadata on the peer profile.
    if let Some(profile) = st.config.peer_profiles.get_mut(&norm_fp) {
        if profile.space_fp != att.space_fp {
            profile.space_fp.clone_from(&att.space_fp);
            config_changed = true;
        }
        if profile.space_pubkey_b64 != att.space_pubkey_b64 {
            profile.space_pubkey_b64.clone_from(&att.space_pubkey_b64);
            config_changed = true;
        }
        if !att.owner_label.trim().is_empty() && profile.owner_label != att.owner_label {
            profile.owner_label.clone_from(&att.owner_label);
            config_changed = true;
        }
    }

    // 2. If this peer is another user sharing active circle(s) with us, promote their verified
    //    space into those circles' `member_spaces` so all of their personal devices can join!
    let local_pubkey_before = st
        .space_identity
        .public_key_raw_b64()
        .unwrap_or_default();
    if local_relation != PeerRelation::Personal && att.space_pubkey_b64 != local_pubkey_before {
        let shared_cids: Vec<String> = st
            .config
            .peer_profiles
            .get(&norm_fp)
            .map_or_default(|p| p.policy.circle_ids.clone());
        for cid in shared_cids {
            if st.config.record_circle_member_space(
                &cid,
                AuthorizedSpace {
                    space_fp: att.space_fp.clone(),
                    space_pubkey_b64: att.space_pubkey_b64.clone(),
                    owner_label: att.owner_label.clone(),
                    added_at_ms: att.issued_at_ms.max(now),
                },
            ) {
                config_changed = true;
            }
        }
    }

    // 3. Strictly for locally verified `PeerRelation::Personal` peers: unify SpaceIdentity & LWW-merge circles.
    if local_relation == PeerRelation::Personal
        && st.config.device_mode == DeviceMode::Personal
        && let Some(ps) = payload.personal
    {
        let local_circle_count = st.config.circles.len() as u32;
        let local_member_count: u32 = st
            .config
            .circles
            .iter()
            .map(|c| c.member_spaces.len() as u32)
            .sum();
        let remote_wins_canonical = (
            ps.circle_count,
            ps.member_space_count,
            std::cmp::Reverse(ps.space_fp.as_str()),
        ) > (
            local_circle_count,
            local_member_count,
            std::cmp::Reverse(st.space_identity.space_fp.as_str()),
        );
        if remote_wins_canonical
            && ps.space_fp != st.space_identity.space_fp
            && let Ok(adopted) = st.space_identity.adopt_canonical_keypair(
                &ps.space_fp,
                &ps.space_key_der_b64,
                Some(&ps.owner_label),
            )
            && adopted
        {
            let _ = st.space_identity.save_to_file(&default_space_path());
            st.refresh_local_space_attestation();
            space_identity_changed = true;
            st.push_diag_log(
                "info",
                "circle",
                &format!(
                    "已与我的设备 `{from}` 自动统一用户空间（{}）",
                    st.space_identity.space_fp
                ),
            );
        }

        let local_pubkey_now = st
            .space_identity
            .public_key_raw_b64()
            .unwrap_or_default();
        let (circles_changed, reconcile) = st.config.merge_personal_circles(
            &local_pubkey_now,
            &ps.circles,
            &ps.left_circles,
            now,
        );
        if circles_changed {
            config_changed = true;
            st.apply_circle_reconcile(&reconcile);
        }
    }

    if config_changed || space_identity_changed {
        let _ = st.persist_config();
        st.sync_hub_profile_and_policies();
        st.refresh_discovery_advertisement();
        if space_identity_changed {
            // Re-attest with the newly adopted canonical space key to ALL connected peers.
            st.broadcast_space_sync_to_peers(false, None);
        } else {
            // Propagate newly learned member spaces or merged circles to our other Personal devices.
            st.broadcast_space_sync_to_peers(true, Some(from));
        }
        st.maybe_auto_connect_circle_spaces();
        st.push_state();
    }
}

fn translate_desk_layout_for_local(
    local_id: &str,
    positions: &[(DeviceId, f32, f32)],
) -> Option<Vec<(String, f32, f32)>> {
    if positions.len() > 64 {
        return None;
    }
    let (lx, ly) = positions.iter().find_map(|(id, x, y)| {
        (id.as_str() == local_id && x.is_finite() && y.is_finite()).then_some((*x, *y))
    })?;
    let mut translated = Vec::with_capacity(positions.len().saturating_sub(1));
    for (id, x, y) in positions {
        if id.as_str() == local_id || !x.is_finite() || !y.is_finite() {
            continue;
        }
        translated.push((id.as_str().to_owned(), *x - lx, *y - ly));
    }
    Some(translated)
}

fn handle_desk_layout_sync_received(
    st: &mut BackendState,
    from: &DeviceId,
    payload: &DeskLayoutSync,
) {
    if st.personal.has_history() || st.config.device_mode != DeviceMode::Personal
        || st.peer_relation_for_device(from.as_str()) != PeerRelation::Personal
    {
        return;
    }
    if payload.updated_at_ms == 0 || payload.updated_at_ms <= st.config.layout_updated_at_ms {
        return;
    }
    let Some(translated) =
        translate_desk_layout_for_local(st.local_device.id.as_str(), &payload.positions)
    else {
        return;
    };

    st.config.layout_updated_at_ms = payload.updated_at_ms;
    let mut any_saved = false;
    for (dev_id, tx, ty) in &translated {
        let pos = [*tx, *ty];
        if st.config.saved_layouts.get(dev_id.as_str()) != Some(&pos) {
            st.config.saved_layouts.insert(dev_id.clone(), pos);
            any_saved = true;
        }
        if let Some(peer) = st
            .connected_peers
            .iter()
            .find(|p| p.device.id.as_str() == dev_id.as_str() && st.is_screen_peer(p))
            && ((peer.origin_x_mm - *tx).abs() > 0.01 || (peer.origin_y_mm - *ty).abs() > 0.01)
            && let Some(ref hub) = st.hub_client
        {
            let _ = hub.send(HubCommand::UpdateDevicePosition {
                device_id: DeviceId::new(dev_id.as_str()),
                origin_x_mm: *tx,
                origin_y_mm: *ty,
            });
        }
    }
    if any_saved {
        let _ = st.persist_config();
    }
    // Forward the newer canonical layout to any other connected Personal peers without looping back.
    if let Some(ref hub) = st.hub_client {
        let forward_targets: Vec<DeviceId> = st
            .connected_peers
            .iter()
            .filter(|p| {
                p.device.id != *from
                    && st.peer_relation_for_device(p.device.id.as_str()) == PeerRelation::Personal
            })
            .map(|p| p.device.id.clone())
            .collect();
        for target in forward_targets {
            let _ = hub.send_desk_layout_sync(target, payload.clone());
        }
    }
    st.push_state();
}

fn format_remote_type_action_label(text: &str) -> String {
    format!("输入文本（{} 字符）", text.chars().count())
}

fn format_remote_table_log_summary(
    owner_label: &str,
    kind: &SharedTableKind,
    total_bytes: u64,
) -> String {
    match kind {
        SharedTableKind::TextSnippet { .. } => {
            format!(
                "{owner_label} 放了一段便签文字到茶几（{}）",
                format_bytes(total_bytes)
            )
        }
        SharedTableKind::Files { entries } => format!(
            "{owner_label} 放了 {} 个文件到茶几（{}）",
            entries.len(),
            format_bytes(total_bytes)
        ),
    }
}

fn find_matching_outbound_invite_index(
    pending: &[PendingOutboundCircleInvite],
    invite_id: u64,
    circle_id: &str,
    peer_fp: &str,
) -> Option<usize> {
    pending.iter().position(|inv| {
        inv.invite_id == invite_id
            && inv.circle_id == circle_id
            && (inv.target_fingerprint.is_empty()
                || inv.target_fingerprint.eq_ignore_ascii_case(peer_fp))
    })
}

fn queue_inbound_circle_invite(
    st: &mut BackendState,
    offer: CircleInviteOffer,
    inviter_device_id: &str,
    inviter_fingerprint: &str,
    remote_addr: String,
    source: PendingCircleInviteSource,
) {
    let now = now_epoch_ms();
    if offer.circle_id.trim().is_empty() || offer.name.trim().is_empty() {
        if let PendingCircleInviteSource::InboundSession { session, .. } = source {
            session.close("invalid circle invite offer");
        }
        return;
    }
    if offer.is_expired(now) {
        if let PendingCircleInviteSource::InboundSession { session, .. } = source {
            session.close("circle invite expired");
        }
        st.push_log(
            "warn",
            &format!(
                "已忽略来自 `{inviter_device_id}` 的过期茶几邀请「{}」",
                offer.name
            ),
        );
        return;
    }

    // Deduplicate concurrent invites from the same verified peer for the same circle.
    let mut kept = Vec::with_capacity(st.pending_circle_invites.len() + 1);
    for existing in st.pending_circle_invites.drain(..) {
        if existing
            .inviter_fingerprint
            .eq_ignore_ascii_case(inviter_fingerprint)
            && existing.offer.circle_id == offer.circle_id
        {
            existing.close_if_inbound("superseded by newer circle invite");
        } else {
            kept.push(existing);
        }
    }
    st.pending_circle_invites = kept;
    if st.pending_circle_invites.len() >= 8 {
        let evicted = st.pending_circle_invites.remove(0);
        evicted.close_if_inbound("too many pending circle invites");
    }

    let pending_invite_id = format!("ci{}", st.next_pending_id);
    st.next_pending_id = st.next_pending_id.saturating_add(1);
    let owner_label = if offer.inviter_owner.trim().is_empty() {
        inviter_device_id.to_owned()
    } else {
        offer.inviter_owner.clone()
    };
    let circle_name = offer.name.clone();

    st.pending_circle_invites.push(PendingInboundCircleInvite {
        pending_invite_id,
        offer,
        inviter_device_id: inviter_device_id.to_owned(),
        inviter_fingerprint: inviter_fingerprint.to_owned(),
        remote_addr,
        received_at_ms: now,
        source,
    });
    let _ = st.proxy.send_event(UiPushEvent::AttentionPendingInbound);
    st.push_log(
        "info",
        &format!(
            "收到来自「{owner_label}」({inviter_device_id} · {inviter_fingerprint}) 的茶几邀请「{circle_name}」"
        ),
    );
    st.push_toast(
        "info",
        &format!("收到茶几邀请「{circle_name}」"),
        &format!("「{owner_label}」({inviter_device_id}) 邀请你加入，请在顶部核对配对码后决定是否加入。"),
        Some("table"),
    );
    st.push_state();
}

#[allow(clippy::too_many_lines)]
async fn handle_invite_peer_to_circle(
    st: &mut BackendState,
    circle_id: String,
    device_id: String,
    addr: Option<String>,
    fingerprint: Option<String>,
) {
    let now = now_epoch_ms();
    let Some(circle) = st
        .config
        .circles
        .iter()
        .find(|c| c.circle_id == circle_id)
        .cloned()
    else {
        st.push_toast("error", "茶几不存在", "请先创建茶几后再邀请设备。", None);
        return;
    };
    if circle.is_expired(now) {
        st.push_toast(
            "error",
            "茶几已过期",
            "该临时共享桌已到期，请重新创建后再邀请设备。",
            None,
        );
        return;
    }

    let norm_fp = fingerprint
        .as_deref()
        .map(|s| s.trim().to_ascii_uppercase())
        .filter(|s| !s.is_empty());

    // Check if target is already connected (prefer matching verified fingerprint, then exact ID).
    let connected_peer_id = norm_fp
        .as_deref()
        .and_then(|fp| {
            st.peer_fingerprints
                .iter()
                .find(|(_, pfp)| pfp.eq_ignore_ascii_case(fp))
                .map(|(id, _)| id.clone())
        })
        .or_else(|| {
            st.connected_peers
                .iter()
                .find(|p| p.device.id.as_str() == device_id.trim())
                .map(|p| p.device.id.as_str().to_owned())
        });

    let target_fp = connected_peer_id
        .as_deref()
        .and_then(|id| st.peer_fingerprints.get(id).cloned())
        .or_else(|| norm_fp.clone())
        .or_else(|| {
            st.discovered
                .get(device_id.trim())
                .map(|d| d.fingerprint.trim().to_ascii_uppercase())
                .filter(|s| !s.is_empty())
        })
        .unwrap_or_default();

    if !target_fp.is_empty()
        && st
            .config
            .revoked_fingerprints
            .iter()
            .any(|r| r.eq_ignore_ascii_case(&target_fp))
    {
        st.push_toast(
            "error",
            "无法邀请已撤销信任的设备",
            &format!("设备 {device_id}（{target_fp}）处于已撤销状态，请先重新信任或配对后再邀请。"),
            Some("security"),
        );
        return;
    }

    let already_pending = st.pending_outbound_circle_invites.iter().any(|inv| {
        inv.circle_id == circle.circle_id
            && (inv.target_device_id == device_id.trim()
                || (!target_fp.is_empty() && inv.target_fingerprint.eq_ignore_ascii_case(&target_fp)))
    });
    if already_pending {
        st.push_toast(
            "info",
            "邀请已发送",
            &format!("正在等待 {device_id} 确认加入「{}」。", circle.name),
            None,
        );
        return;
    }

    let invite_id = st.next_circle_invite_id;
    st.next_circle_invite_id = st.next_circle_invite_id.saturating_add(1);
    let offer = CircleInviteOffer {
        invite_id,
        circle_id: circle.circle_id.clone(),
        name: circle.name.clone(),
        preset: circle.preset,
        inviter_owner: st.config.owner_label.clone(),
        expires_at_ms: circle.expires_at_ms,
    };

    if let Some(peer_id) = connected_peer_id {
        let Some(ref hub) = st.hub_client else {
            st.push_toast("warn", "引擎尚未就绪", "请先完成系统权限授权。", Some("perms"));
            return;
        };
        if let Err(e) = hub.send_circle_invite(DeviceId::new(peer_id.as_str()), offer) {
            st.push_toast("error", "发送茶几邀请失败", &e, None);
            return;
        }
        st.pending_outbound_circle_invites
            .push(PendingOutboundCircleInvite {
                invite_id,
                circle_id: circle.circle_id,
                circle_name: circle.name.clone(),
                expires_at_ms: circle.expires_at_ms,
                target_device_id: peer_id.clone(),
                target_fingerprint: target_fp,
                sent_at_ms: now,
                via_hub: true,
            });
        st.push_log(
            "info",
            &format!("已向已连接设备 `{peer_id}` 发送茶几「{}」邀请", circle.name),
        );
        st.push_toast(
            "ok",
            "已发送茶几邀请",
            &format!("等待 {peer_id} 在顶部横幅点击接受即可同步茶几。"),
            None,
        );
        st.push_state();
        return;
    }

    // Target is a nearby LAN device that is not yet connected: dial directly with atomic offer.
    if !st.platform_ready {
        st.try_init_platform().await;
    }
    if !st.platform_ready {
        let err = st
            .platform_error
            .clone()
            .unwrap_or_else(|| "请先完成辅助功能 / 无障碍权限授权".to_owned());
        st.push_toast("error", "无法发送茶几邀请", &err, Some("perms"));
        return;
    }

    let mut candidate_addrs: Vec<SocketAddr> = Vec::new();
    if let Some(raw_addr) = addr.as_deref()
        && let Ok(parsed) = raw_addr.trim().parse::<SocketAddr>()
    {
        candidate_addrs.push(parsed);
    }
    let matched_card = if target_fp.is_empty() {
        st.discovered.get(device_id.trim())
    } else {
        st.discovered
            .values()
            .find(|c| c.fingerprint.eq_ignore_ascii_case(&target_fp))
    };
    if let Some(card) = matched_card {
        if let Ok(primary) = card.addr.parse::<SocketAddr>()
            && !candidate_addrs.contains(&primary)
        {
            candidate_addrs.push(primary);
        }
        for raw in &card.addrs {
            if let Ok(parsed) = raw.parse::<SocketAddr>()
                && !candidate_addrs.contains(&parsed)
            {
                candidate_addrs.push(parsed);
            }
        }
    }
    if candidate_addrs.is_empty() {
        st.push_toast(
            "error",
            "无法定位目标设备",
            &format!("未找到 `{device_id}` 的局域网直连地址，请确认对方已打开 Unbezel 且处于同一局域网。"),
            None,
        );
        return;
    }

    let is_already_trusted =
        !target_fp.is_empty() && st.config.trusted_fingerprints.contains_key(&target_fp);
    let (node, ephemeral_node) = if !st.effective_require_trusted_pairing() || is_already_trusted {
        match st.ensure_client_node() {
            Ok(n) => (n, false),
            Err(err) => {
                st.push_toast("error", "无法发送茶几邀请", &err, Some("perms"));
                return;
            }
        }
    } else if !target_fp.is_empty() {
        // Strict trusted-only mode: keep inbound listener strictly PinnedOnly while allowing
        // this explicit user-initiated outbound invite pinned ONLY to the target's fingerprint.
        let single_store = TrustStore::pinned_only();
        for rev in &st.config.revoked_fingerprints {
            single_store.revoke_code(rev);
        }
        single_store.trust_code(&target_fp);
        match QuicNode::bind(
            SocketAddr::from((Ipv4Addr::UNSPECIFIED, 0)),
            st.local_device.clone(),
            st.identity.clone(),
            single_store,
            QuicConfig::default(),
        ) {
            Ok(n) => (n, true),
            Err(e) => {
                st.push_toast(
                    "error",
                    "无法发送茶几邀请",
                    &format!("创建临时网络端点失败: {e}"),
                    Some("perms"),
                );
                return;
            }
        }
    } else {
        st.push_toast(
            "error",
            "无法验证目标设备身份",
            "当前为「仅允许已配对设备」模式且目标设备缺少配对码，无法发起未校验邀请。",
            None,
        );
        return;
    };

    let target_label = if device_id.trim().is_empty() {
        candidate_addrs[0].to_string()
    } else {
        device_id.trim().to_owned()
    };
    st.pending_outbound_circle_invites
        .push(PendingOutboundCircleInvite {
            invite_id,
            circle_id: circle.circle_id,
            circle_name: circle.name.clone(),
            expires_at_ms: circle.expires_at_ms,
            target_device_id: target_label.clone(),
            target_fingerprint: target_fp.clone(),
            sent_at_ms: now,
            via_hub: false,
        });
    st.push_log(
        "info",
        &format!(
            "正在向附近设备 `{target_label}` 发送茶几「{}」邀请…",
            circle.name
        ),
    );
    st.push_toast(
        "info",
        "已发送茶几邀请",
        &format!("正在等待 {target_label} 在顶部横幅确认加入「{}」。", circle.name),
        None,
    );
    st.push_state();

    let tx = st.internal_tx.clone();
    let session_gen = st.session_gen;
    let expected_fp = (!target_fp.is_empty()).then_some(target_fp);
    let revoked_fps = st.config.revoked_fingerprints.clone();

    tokio::spawn(async move {
        let session = match timeout(
            Duration::from_secs(6),
            node.connect_best_with_circle_invite(&candidate_addrs, offer),
        )
        .await
        {
            Ok(Ok(s)) => s,
            Ok(Err(e)) => {
                if ephemeral_node {
                    node.close("circle invite dial failed");
                }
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
                    format!("对方未处于可接收状态或拒绝连接：{e}")
                };
                let _ = tx.send(InternalEvent::OutboundCircleInviteFailed {
                    session_gen,
                    invite_id,
                    target_device_id: target_label,
                    error,
                    version_mismatch,
                });
                return;
            }
            Err(_) => {
                if ephemeral_node {
                    node.close("circle invite dial timed out");
                }
                let _ = tx.send(InternalEvent::OutboundCircleInviteFailed {
                    session_gen,
                    invite_id,
                    target_device_id: target_label,
                    error: "连接超时（6 秒），请确认对方已打开 Unbezel 且处于同一局域网".to_owned(),
                    version_mismatch: None,
                });
                return;
            }
        };

        let actual_fp = session.remote_fingerprint().short_code();
        if let Some(ref exp) = expected_fp
            && !exp.eq_ignore_ascii_case(&actual_fp)
        {
            session.close("fingerprint mismatch");
            if ephemeral_node {
                node.close("fingerprint mismatch");
            }
            let _ = tx.send(InternalEvent::OutboundCircleInviteFailed {
                session_gen,
                invite_id,
                target_device_id: target_label,
                error: format!(
                    "配对码校验失败：远端实际为 {actual_fp}，与发现信息 {exp} 不一致，已中止邀请"
                ),
                version_mismatch: None,
            });
            return;
        }
        if revoked_fps
            .iter()
            .any(|rev| rev.eq_ignore_ascii_case(&actual_fp))
        {
            session.close("peer revoked");
            if ephemeral_node {
                node.close("peer revoked");
            }
            let _ = tx.send(InternalEvent::OutboundCircleInviteFailed {
                session_gen,
                invite_id,
                target_device_id: target_label,
                error: "目标设备已被撤销信任，已中止邀请".to_owned(),
                version_mismatch: None,
            });
            return;
        }

        // Hold the live QUIC session until the remote user clicks Accept or Reject (up to 60s).
        match timeout(
            Duration::from_millis(PENDING_INBOUND_TTL_MS),
            session.recv_control(),
        )
        .await
        {
            Ok(Ok(Some(ControlMessage::CircleInviteReply(reply)))) => {
                // Drop `node` WITHOUT calling `node.close(...)` so `session` stays alive if accepted.
                let _ = tx.send(InternalEvent::OutboundCircleInviteConnected {
                    session_gen,
                    invite_id,
                    session,
                    reply,
                });
            }
            Ok(Ok(Some(_unexpected))) => {
                session.close("unexpected control frame before invite reply");
                if ephemeral_node {
                    node.close("unexpected frame");
                }
                let _ = tx.send(InternalEvent::OutboundCircleInviteFailed {
                    session_gen,
                    invite_id,
                    target_device_id: target_label,
                    error: "对端返回了意外协议帧，请确认双方已升级到相同版本的 Unbezel".to_owned(),
                    version_mismatch: None,
                });
            }
            Ok(Ok(None) | Err(_)) => {
                if ephemeral_node {
                    node.close("invite closed by peer");
                }
                let _ = tx.send(InternalEvent::OutboundCircleInviteFailed {
                    session_gen,
                    invite_id,
                    target_device_id: target_label,
                    error: "对方已拒绝邀请、当前设为「仅允许已配对设备」，或连接已中断".to_owned(),
                    version_mismatch: None,
                });
            }
            Err(_) => {
                session.close("circle invite timed out");
                if ephemeral_node {
                    node.close("circle invite timed out");
                }
                let _ = tx.send(InternalEvent::OutboundCircleInviteFailed {
                    session_gen,
                    invite_id,
                    target_device_id: target_label,
                    error: "对方 60 秒内未回应茶几邀请，已自动取消".to_owned(),
                    version_mismatch: None,
                });
            }
        }
    });
}

#[allow(clippy::too_many_lines)]
async fn handle_respond_circle_invite(
    st: &mut BackendState,
    pending_invite_id: String,
    accept: bool,
    as_shared_device: bool,
) {
    let Some(pos) = st
        .pending_circle_invites
        .iter()
        .position(|p| p.pending_invite_id == pending_invite_id)
    else {
        return;
    };
    let pending = st.pending_circle_invites.remove(pos);
    let now = now_epoch_ms();

    let send_reject_and_close = |source: PendingCircleInviteSource,
                                 hub_client: Option<DeskHubClient>,
                                 invite_id: u64,
                                 circle_id: String| {
        let reject_reply = CircleInviteReply {
            invite_id,
            circle_id,
            accepted: false,
            as_shared_device: false,
        };
        match source {
            PendingCircleInviteSource::ConnectedPeer(dev_id) => {
                if let Some(hub) = hub_client {
                    let _ = hub.send_circle_invite_reply(dev_id, reject_reply);
                }
            }
            PendingCircleInviteSource::InboundSession { session, .. } => {
                tokio::spawn(async move {
                    let _ = timeout(
                        Duration::from_secs(2),
                        session.send_control(&ControlMessage::CircleInviteReply(reject_reply)),
                    )
                    .await;
                    time::sleep(Duration::from_millis(120)).await;
                    session.close("circle invite rejected");
                });
            }
        }
    };

    if !accept {
        if pending.is_inbound_session()
            && !st
                .config
                .trusted_fingerprints
                .contains_key(&pending.inviter_fingerprint)
        {
            st.trust_store.unapprove_code(&pending.inviter_fingerprint);
        }
        send_reject_and_close(
            pending.source,
            st.hub_client.clone(),
            pending.offer.invite_id,
            pending.offer.circle_id.clone(),
        );
        st.push_log(
            "info",
            &format!(
                "已拒绝来自 `{}` 的茶几「{}」邀请",
                pending.inviter_device_id, pending.offer.name
            ),
        );
        st.push_toast(
            "info",
            "已拒绝茶几邀请",
            &format!("未加入「{}」。", pending.offer.name),
            None,
        );
        st.push_state();
        return;
    }

    if pending.offer.is_expired(now) {
        send_reject_and_close(
            pending.source,
            st.hub_client.clone(),
            pending.offer.invite_id,
            pending.offer.circle_id.clone(),
        );
        st.push_toast(
            "error",
            "茶几邀请已过期",
            "该临时共享桌已超过有效期，请让对方重新创建后再邀请。",
            None,
        );
        st.push_state();
        return;
    }

    let accept_reply = CircleInviteReply {
        invite_id: pending.offer.invite_id,
        circle_id: pending.offer.circle_id.clone(),
        accepted: true,
        as_shared_device,
    };

    // For a fresh inbound QUIC session, write CircleInviteReply FIRST before mutating local trust
    // or handing the session to DeskHubRuntime so a dropped link fails cleanly and reply arrives first.
    let inbound_to_activate = match pending.source {
        PendingCircleInviteSource::ConnectedPeer(dev_id) => {
            if let Some(ref hub) = st.hub_client
                && let Err(e) = hub.send_circle_invite_reply(dev_id, accept_reply)
            {
                st.push_toast(
                    "error",
                    "回复邀请失败",
                    &format!("与对方的连接已中断（{e}），请重试。"),
                    None,
                );
                st.push_state();
                return;
            }
            None
        }
        PendingCircleInviteSource::InboundSession {
            session,
            listener_gen,
        } => {
            if let Ok(Ok(())) = timeout(
                Duration::from_secs(2),
                session.send_control(&ControlMessage::CircleInviteReply(accept_reply)),
            )
            .await
            {
                Some((*session, listener_gen))
            } else {
                session.close("failed to deliver circle invite reply");
                st.push_toast(
                    "error",
                    "邀请连接已断开",
                    "未能把确认消息发回对方，请让对方重新点击发送邀请。",
                    None,
                );
                st.push_state();
                return;
            }
        }
    };

    if !st
        .config
        .circles
        .iter()
        .any(|c| c.circle_id == pending.offer.circle_id)
    {
        st.config.circles.push(CircleMembership {
            circle_id: pending.offer.circle_id.clone(),
            name: pending.offer.name.clone(),
            preset: pending.offer.preset,
            created_at_ms: now,
            expires_at_ms: pending.offer.expires_at_ms,
            member_spaces: Vec::new(),
            revoked_member_spaces: HashMap::new(),
        });
    }
    if as_shared_device {
        st.config.device_mode = DeviceMode::Shared;
        st.space_identity.device_mode = DeviceMode::Shared;
        let _ = st.space_identity.save_to_file(&default_space_path());
    }

    let inviter_rel = if as_shared_device {
        PeerRelation::SharedDevice
    } else {
        PeerRelation::CircleMember
    };
    st.config.bind_circle_invite_peer(
        &pending.inviter_fingerprint,
        &pending.inviter_device_id,
        inviter_rel,
        Some(pending.offer.inviter_owner.clone()),
        &pending.offer.circle_id,
        pending.offer.expires_at_ms,
    );
    st.trust_store.trust_code(&pending.inviter_fingerprint);

    // Propagate the newly joined circle to Personal peers only (never unrelated circle members).
    for profile in st.config.peer_profiles.values_mut() {
        if profile.relation == PeerRelation::Personal
            && !profile
                .policy
                .circle_ids
                .iter()
                .any(|c| c == &pending.offer.circle_id)
        {
            profile
                .policy
                .circle_ids
                .push(pending.offer.circle_id.clone());
        }
    }

    let _ = st.persist_config();

    if let Some((session, listener_gen)) = inbound_to_activate {
        let already_connected = st
            .connected_peers
            .iter()
            .any(|p| p.device.id.as_str() == pending.inviter_device_id)
            || st
                .peer_fingerprints
                .values()
                .any(|fp| fp.eq_ignore_ascii_case(&pending.inviter_fingerprint));
        if already_connected {
            tokio::spawn(async move {
                time::sleep(Duration::from_millis(120)).await;
                session.close("duplicate session after circle invite glare");
            });
        } else {
            st.activate_peer_session(session, Some(listener_gen), None);
        }
    }

    st.sync_hub_profile_and_policies();
    st.refresh_discovery_advertisement();
    st.broadcast_space_sync_to_peers(false, None);
    st.push_log(
        "ok",
        &format!(
            "已加入茶几「{}」（{}，模式={}）",
            pending.offer.name,
            pending.offer.circle_id,
            if as_shared_device {
                "共享设备"
            } else {
                "个人成员"
            }
        ),
    );
    st.push_toast(
        "ok",
        "已加入茶几",
        &format!(
            "已加入「{}」，键鼠和剪贴板权限保持不变。",
            pending.offer.name
        ),
        Some("share_table"),
    );
    st.push_state();
}

#[allow(clippy::too_many_lines)]
fn complete_outbound_circle_invite_reply(
    st: &mut BackendState,
    invite_id: u64,
    peer_id: &str,
    peer_fp: &str,
    reply: &CircleInviteReply,
    outbound_session: Option<PeerSession>,
) {
    let Some(pos) = find_matching_outbound_invite_index(
        &st.pending_outbound_circle_invites,
        invite_id,
        &reply.circle_id,
        peer_fp,
    ) else {
        if let Some(session) = outbound_session {
            session.close("unsolicited circle invite reply");
        }
        st.push_log(
            "warn",
            &format!("已忽略未匹配的茶几邀请回复（from={peer_id}, invite_id={invite_id}）"),
        );
        return;
    };
    let pending = st.pending_outbound_circle_invites.remove(pos);

    let now = now_epoch_ms();
    let circle_active = st
        .config
        .circles
        .iter()
        .find(|c| c.circle_id == pending.circle_id)
        .is_some_and(|c| !c.is_expired(now));
    if !circle_active {
        if let Some(session) = outbound_session {
            session.close("circle no longer active");
        }
        st.push_toast(
            "warn",
            "茶几已失效",
            &format!("「{}」已退出或过期，未添加成员 {peer_id}。", pending.circle_name),
            None,
        );
        st.push_state();
        return;
    }

    if !reply.accepted {
        if let Some(session) = outbound_session {
            session.close("circle invite rejected");
        }
        st.push_log(
            "info",
            &format!("`{peer_id}` 拒绝了茶几「{}」的邀请", pending.circle_name),
        );
        st.push_toast(
            "info",
            "对方拒绝了茶几邀请",
            &format!("{peer_id} 未加入「{}」。", pending.circle_name),
            None,
        );
        st.push_state();
        return;
    }

    // Security invariant: never let a remote CircleInviteReply unilaterally escalate local
    // `input_control` to SharedDevice. Bind as CircleMember (preserving any existing Personal
    // or SharedDevice permanent relation already granted by the local user).
    let profile = st.config.bind_circle_invite_peer(
        peer_fp,
        peer_id,
        PeerRelation::CircleMember,
        None,
        &pending.circle_id,
        pending.expires_at_ms,
    );
    st.trust_store.trust_code(peer_fp);
    let _ = st.persist_config();

    if let Some(session) = outbound_session {
        let already_connected = st
            .connected_peers
            .iter()
            .any(|p| p.device.id.as_str() == peer_id)
            || st
                .peer_fingerprints
                .values()
                .any(|fp| fp.eq_ignore_ascii_case(peer_fp));
        if already_connected {
            session.close("duplicate session after circle invite glare");
        } else {
            let remote_addr = session.remote_addr();
            let mut candidate_addrs = vec![remote_addr];
            if let Some(card) = st.discovered.get(peer_id) {
                for raw in &card.addrs {
                    if let Ok(parsed) = raw.parse::<SocketAddr>()
                        && !candidate_addrs.contains(&parsed)
                    {
                        candidate_addrs.push(parsed);
                    }
                }
            }
            st.reconnect_targets.insert(
                peer_id.to_owned(),
                ReconnectTarget {
                    device_id: peer_id.to_owned(),
                    addr: remote_addr,
                    candidate_addrs,
                    expected_fingerprint: Some(peer_fp.to_owned()),
                    remember_trust: true,
                    attempt: 0,
                    next_retry_at: tokio::time::Instant::now(),
                    in_flight: false,
                },
            );
            st.activate_peer_session(session, None, None);
        }
    }

    st.sync_hub_profile_and_policies();
    st.refresh_discovery_advertisement();
    st.broadcast_space_sync_to_peers(false, None);
    st.push_log(
        "ok",
        &format!(
            "设备 `{peer_id}`（{peer_fp}）已加入茶几「{}」",
            pending.circle_name
        ),
    );
    let toast_body = if reply.as_shared_device && profile.relation == PeerRelation::CircleMember {
        format!(
            "{peer_id} 已加入「{}」。如需跨屏控制，请在「设备权限」中开启「允许跨屏」。",
            pending.circle_name
        )
    } else {
        format!(
            "{peer_id} 已加入「{}」，共享茶几内容已自动同步。",
            pending.circle_name
        )
    };
    st.push_toast("ok", "成员已加入茶几", &toast_body, Some("share_table"));
    st.push_state();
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

async fn maybe_auto_start_listener(st: &mut BackendState) {
    if (st.launch_auto_listen || st.config.auto_listen) && st.platform_ready && !st.listening {
        let port = st.launch_port;
        Box::pin(handle_ui_command(
            st,
            UiCommand::StartListen { port: Some(port) },
        ))
        .await;
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_multi_peer_listener(
    session_gen: u64,
    listener_gen: u64,
    local_device: DeviceInfo,
    identity: NodeIdentity,
    trust_store: TrustStore,
    port: u16,
    mut stop_rx: watch::Receiver<ListenerStopMode>,
    mut attest_rx: watch::Receiver<Option<SpaceAttestation>>,
    tx: mpsc::UnboundedSender<InternalEvent>,
) -> Option<QuicNode> {
    let node = match QuicNode::bind(
        SocketAddr::from((Ipv4Addr::UNSPECIFIED, port)),
        local_device,
        identity,
        trust_store,
        QuicConfig {
            accept_personal_links: true,
            accept_table_links: true,
            ..QuicConfig::default()
        },
    ) {
        Ok(n) => n,
        Err(e) => {
            let _ = tx.send(InternalEvent::ListenerStopped {
                session_gen,
                listener_gen,
                error: Some(format!("绑定本地网络端口失败: {e}")),
            });
            return None;
        }
    };
    node.set_local_space_attestation(attest_rx.borrow().clone());

    let bound_port = node.local_addr().map_or(port, |a| a.port());
    // Never advertise a loopback fallback as a usable LAN invite address.
    let listen_addr = unbezel_transport::discovery::detect_local_lan_ipv4()
        .map(|ip| format!("{ip}:{bound_port}"));
    let _ = tx.send(InternalEvent::ListenerReady {
        session_gen,
        listener_gen,
        listen_addr,
        bound_port,
    });

    loop {
        tokio::select! {
            _ = stop_rx.changed() => break,
            Ok(()) = attest_rx.changed() => {
                node.set_local_space_attestation(attest_rx.borrow().clone());
            }
            accepted = node.accept() => match accepted {
                Ok(Some(session)) => {
                    let _ = tx.send(InternalEvent::SessionAccepted { session_gen, listener_gen, session });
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
                        listener_gen,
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

    let stop_mode = *stop_rx.borrow();
    if stop_mode == ListenerStopMode::PauseKeepSessions {
        // Refuse new inbound handshakes immediately while keeping established inbound peers online.
        node.stop_accepting();
        return Some(node);
    }

    node.close("listener stopped");
    let _ = tx.send(InternalEvent::ListenerStopped {
        session_gen,
        listener_gen,
        error: None,
    });
    None
}

fn resolve_ui_target(
    connected_peers: &[HubPeerSnapshot],
    target: &UiTarget,
) -> Result<Option<DeviceId>, String> {
    match target {
        UiTarget::Local => Ok(None),
        UiTarget::Peer(raw) => {
            let id = raw.trim();
            if id.is_empty() {
                return Err("未选择目标设备".to_owned());
            }
            if let Some(found) = connected_peers.iter().find(|p| p.device.id.as_str() == id) {
                return Ok(Some(found.device.id.clone()));
            }
            Err(format!("目标设备 `{id}` 当前未连接"))
        }
    }
}

async fn handle_capture_screen(
    st: &mut BackendState,
    target: &UiTarget,
    max_width: Option<u32>,
    request_id: u64,
) {
    let target_label = target.display_label(st.local_device.id.as_str()).to_owned();
    let req = ScreenCaptureRequest {
        request_id: 0,
        region: None,
        max_width: max_width.or(Some(1280)),
        format: ImageFormat::Png,
    };
    let resolved = match resolve_ui_target(&st.connected_peers, target) {
        Ok(r) => r,
        Err(e) => {
            st.push_log("error", &format!("抓取 {target_label} 画面失败: {e}"));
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
                request_id,
                target: target.clone(),
                width,
                height,
                logical_width: cap.logical_width,
                logical_height: cap.logical_height,
                png_bytes: cap.bytes,
            }));
            st.push_log(
                "ok",
                &format!(
                    "已抓取 {target_label} 画面：{}×{}px（{}）",
                    width,
                    height,
                    format_bytes(bytes_len as u64)
                ),
            );
        }
        Err(e) => {
            st.push_log("error", &format!("抓取 {target_label} 画面失败: {e}"));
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
    target: &UiTarget,
    action: AgentAction,
) -> Result<unbezel_proto::AgentActionResponse, String> {
    let resolved = resolve_ui_target(&st.connected_peers, target)?;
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
    target: &UiTarget,
    action: AgentAction,
    label: &str,
) {
    let target_label = target.display_label(st.local_device.id.as_str()).to_owned();
    match run_action_for_target(st, target, action).await {
        Ok(resp) if resp.ok => {
            st.push_log("ok", &format!("[{target_label}] {label} 成功"));
            st.push_event(
                "agent_action_result",
                &json!({ "ok": true, "target": target, "label": label }),
            );
        }
        Ok(resp) => {
            let err = resp
                .error
                .unwrap_or_else(|| "对端未开启「允许远端 AI 截屏与操控」".to_owned());
            st.push_log("error", &format!("[{target_label}] {label} 被拒绝: {err}"));
            st.push_toast("error", &format!("{label} 被拒绝"), &err, None);
            st.push_event(
                "agent_action_result",
                &json!({ "ok": false, "target": target, "label": label, "error": err }),
            );
        }
        Err(e) => {
            st.push_log("error", &format!("[{target_label}] {label} 失败: {e}"));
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
            supports_tables,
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
                        supports_tables,
                        app_version,
                        owner_label,
                        space_fp,
                        device_mode,
                        circle_ids,
                    },
                );
                st.maybe_auto_connect_circle_spaces();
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

fn background_update_timer(start: time::Instant) -> time::Interval {
    let mut timer = time::interval_at(start + Duration::from_secs(5), Duration::from_hours(6));
    // Resume with one check after sleep, without replaying missed checks.
    timer.set_missed_tick_behavior(MissedTickBehavior::Delay);
    timer
}

fn start_local_update_check(st: &mut BackendState, manual: bool, requester: Option<Requester>) {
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

    let manifest_url = resolve_manifest_url(Some(st.config.update_manifest_url.as_str()), None);
    let expected = requester
        .as_ref()
        .and_then(|_| st.local_update.available_version.clone())
        .map(|v| (v, st.update_channel.clone()));
    st.update_in_flight = true;
    st.local_update.stage = UpdateStage::Checking;
    st.local_update.message = Some("正在检查更新…".to_owned());
    st.local_update.updated_at_ms = now_epoch_ms();
    st.broadcast_local_update_status();
    st.push_state();

    let tx = st.internal_tx.clone();
    tokio::spawn(async move {
        let result = updater::check_update(
            &manifest_url,
            expected.as_ref().map(|(v, c)| (v.as_str(), c.as_str())),
        )
        .await;
        let _ = tx.send(InternalEvent::UpdateCheckFinished {
            manual,
            requester,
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

const fn focus_reason_label(reason: FocusReason) -> &'static str {
    match reason {
        FocusReason::Initial => "初始状态",
        FocusReason::EdgeCross(Edge::Left) => "从左侧边缘跨入",
        FocusReason::EdgeCross(Edge::Right) => "从右侧边缘跨入",
        FocusReason::EdgeCross(Edge::Top) => "从上方边缘跨入",
        FocusReason::EdgeCross(Edge::Bottom) => "从下方边缘跨入",
        FocusReason::ExplicitCommand => "手动切换",
        FocusReason::EmergencyEscape => "紧急收回",
        FocusReason::PeerDisconnected => "对端断开自动收回",
        FocusReason::HeartbeatTimeout => "连接超时自动收回",
    }
}

fn now_epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

#[cfg(test)]
mod tests {
    use super::*;
    use unbezel_proto::DisplaySpec;

    #[tokio::test]
    async fn automatic_checks_start_after_five_seconds_and_repeat_without_catching_up() {
        let now = time::Instant::now();
        let mut timer = background_update_timer(now - Duration::from_secs(5));
        assert_eq!(timer.tick().await, now);
        assert_eq!(timer.period(), Duration::from_hours(6));
        assert_eq!(timer.missed_tick_behavior(), MissedTickBehavior::Delay);
    }

    fn mock_peer(id: &str) -> HubPeerSnapshot {
        HubPeerSnapshot {
            generation: 0,
            layout_conflict: false,
            device: DeviceInfo::new(
                DeviceId::new(id),
                id,
                Platform::Windows,
                DeviceRole::Control,
                DisplaySpec::from_diagonal_inches(1920, 1080, 24.0, 1.0),
                DeviceCapabilities::desktop_full(),
            ),
            fingerprint: "AA11-BB22-CC33".to_owned(),
            remote_addr: "192.168.1.20:54466".to_owned(),
            origin_x_mm: 310.0,
            origin_y_mm: 0.0,
            rtt_ms: 1.5,
            connected: true,
        }
    }

    #[test]
    fn resolve_ui_target_never_confuses_peers_named_local_or_peer_with_aliases() {
        let peers = vec![mock_peer("first-win"), mock_peer("local"), mock_peer("peer")];

        // Typed Local resolves to None (local machine).
        assert_eq!(resolve_ui_target(&peers, &UiTarget::Local), Ok(None));

        // Peer literally named "local" MUST resolve to that exact remote peer, NOT local!
        assert_eq!(
            resolve_ui_target(&peers, &UiTarget::Peer("local".to_owned())),
            Ok(Some(DeviceId::new("local")))
        );

        // Peer literally named "peer" MUST resolve to "peer", NOT "first-win"!
        assert_eq!(
            resolve_ui_target(&peers, &UiTarget::Peer("peer".to_owned())),
            Ok(Some(DeviceId::new("peer")))
        );

        // Empty peer target is strictly rejected (never falls back to local).
        assert!(resolve_ui_target(&peers, &UiTarget::Peer(String::new())).is_err());

        // Disconnected peer is rejected (even if named "remote").
        assert!(resolve_ui_target(&peers, &UiTarget::Peer("remote".to_owned())).is_err());
    }

    #[test]
    fn outbound_circle_invite_reply_matching_rejects_unsolicited_or_spoofed_replies() {
        let pending = vec![PendingOutboundCircleInvite {
            invite_id: 42,
            circle_id: "CR-HOME-1234".to_owned(),
            circle_name: "我家".to_owned(),
            expires_at_ms: None,
            target_device_id: "family-mac".to_owned(),
            target_fingerprint: "AA11-BB22-CC33".to_owned(),
            sent_at_ms: 1_000,
            via_hub: true,
        }];

        // Exact match (case-insensitive fingerprint) succeeds.
        assert_eq!(
            find_matching_outbound_invite_index(&pending, 42, "CR-HOME-1234", "aa11-bb22-cc33"),
            Some(0)
        );
        // Wrong invite_id rejected.
        assert_eq!(
            find_matching_outbound_invite_index(&pending, 99, "CR-HOME-1234", "AA11-BB22-CC33"),
            None
        );
        // Wrong circle_id rejected (cannot redirect reply into another circle).
        assert_eq!(
            find_matching_outbound_invite_index(&pending, 42, "CR-TEAM-9999", "AA11-BB22-CC33"),
            None
        );
        // Wrong peer fingerprint rejected (another peer cannot spoof acceptance).
        assert_eq!(
            find_matching_outbound_invite_index(&pending, 42, "CR-HOME-1234", "DD44-EE55-FF66"),
            None
        );
    }

    #[test]
    fn remote_type_and_table_summaries_never_embed_user_content() {
        let secret_pwd = "S3cr3t-P@ssw0rd-9911";
        let secret_note = "BankPIN=482910-do-not-log";
        let secret_file = "2026-tax-return-private.pdf";

        // Exercise the exact production UI/log formatters.
        let type_label = format_remote_type_action_label(secret_pwd);
        assert!(!type_label.contains(secret_pwd));
        assert!(type_label.contains(&secret_pwd.chars().count().to_string()));

        let text_summary = format_remote_table_log_summary(
            "家人 Mac",
            &SharedTableKind::TextSnippet {
                text: secret_note.to_owned(),
                preview: secret_note.to_owned(),
            },
            secret_note.len() as u64,
        );
        assert!(!text_summary.contains(secret_note));
        assert!(text_summary.contains("便签文字"));

        let file_summary = format_remote_table_log_summary(
            "家人 Mac",
            &SharedTableKind::Files {
                entries: vec![unbezel_proto::FileEntry {
                    relative_path: format!("private/{secret_file}"),
                    size_bytes: 4096,
                    is_dir: false,
                }],
            },
            4096,
        );
        assert!(!file_summary.contains(secret_file));
        assert!(file_summary.contains("1 个文件"));
    }

    #[test]
    fn desk_layout_sync_translates_coordinates_into_receivers_frame() {
        let positions = vec![
            (DeviceId::new("小丁"), 0.0, 0.0),
            (DeviceId::new("superbia"), -810.0, -127.0),
            (DeviceId::new("android"), 344.24, 32.0),
        ];

        let on_superbia = translate_desk_layout_for_local("superbia", &positions)
            .expect("superbia must find its own anchor");
        assert_eq!(
            on_superbia,
            vec![
                ("小丁".to_owned(), 810.0, 127.0),
                ("android".to_owned(), 1154.24, 159.0),
            ]
        );

        // Missing local device or non-finite anchor is rejected safely.
        assert_eq!(translate_desk_layout_for_local("other", &positions), None);
        let bad = vec![(DeviceId::new("superbia"), f32::NAN, 0.0)];
        assert_eq!(translate_desk_layout_for_local("superbia", &bad), None);
    }
}
