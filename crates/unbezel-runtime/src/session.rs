mod mobile;
use std::{
    collections::{HashMap, HashSet},
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use tokio::{
    sync::{mpsc, oneshot, watch},
    time::{self, MissedTickBehavior},
};
use unbezel_core::{
    Alignment, DeskEngine, EngineConfig, EngineEffect, EngineInput, LockRank, OrderedMutex,
    PlacedDevice, SpaceLayout, default_alignment_for_edge,
};
use unbezel_platform::{
    ClipboardBackend, EdgeCatcher, InputCapture, InputInjector, PlatformBundle, PlatformEvent,
    ScreenCapture,
};
use unbezel_proto::{
    AgentAction, AgentActionResponse, AgentStateSnapshot, CapturedScreen, CommandOutcome,
    ControlMessage, DatagramFrame, DenialReason, DeviceCapabilityReport, DeviceInfo, Edge,
    FileEntry, FileOpResponse, FileReadRequest, FileWritePrepareRequest, FocusState, KeyCode,
    KeyState, OverwritePolicy, PayloadId, PayloadOffer, PermissionPolicy, RemoteCommandRequest,
    RemoteCommandResult, ScreenCaptureRequest, ShelfItem, is_modifier_in_mask,
};
use unbezel_transport::{PeerSession, ReceivedBulkPayload};

use crate::{
    agent_exec::execute_agent_action,
    control_writer::{
        ENTRY_WARP_CAP_PROBE, EntryWarpTracker, PeerControlTx, WarpDecision,
        coalesce_platform_event, spawn_peer_control_writer,
    },
    shell::{
        build_local_capability_report_with_shell, commit_staged_file, evaluate_file_write_prepare,
        spawn_commit_incoming_file_push, spawn_serve_file_read, spawn_serve_remote_command,
    },
};

const PENDING_RPC_TTL: Duration = Duration::from_secs(20);
const PENDING_FILE_TTL: Duration = Duration::from_secs(120);

/// Reusable, cloneable handles to OS platform services (without the single-consumer event stream).
#[derive(Debug, Clone)]
pub struct PlatformServices {
    pub capture: Arc<dyn InputCapture>,
    pub injector: Arc<dyn InputInjector>,
    pub clipboard: Arc<dyn ClipboardBackend>,
    pub edge_catcher: Arc<dyn EdgeCatcher>,
    pub screen_capture: Arc<dyn ScreenCapture>,
}

/// Bridges a [`PlatformBundle`] into reusable [`PlatformServices`] plus an async event stream.
pub fn split_platform_bundle(
    bundle: PlatformBundle,
) -> Result<(PlatformServices, mpsc::UnboundedReceiver<PlatformEvent>), String> {
    let PlatformBundle {
        capture,
        injector,
        clipboard,
        edge_catcher,
        screen_capture,
        events: std_events_rx,
    } = bundle;

    let (plat_tx, plat_rx) = mpsc::unbounded_channel();
    std::thread::Builder::new()
        .name("unbezel-event-bridge".to_owned())
        .spawn(move || {
            while let Ok(ev) = std_events_rx.recv() {
                if plat_tx.send(ev).is_err() {
                    break;
                }
            }
        })
        .map_err(|e| format!("spawn event bridge thread failed: {e}"))?;

    Ok((
        PlatformServices {
            capture,
            injector,
            clipboard,
            edge_catcher,
            screen_capture,
        },
        plat_rx,
    ))
}

/// Configuration for a live two-peer Desk Space runtime.
#[derive(Debug, Clone)]
pub struct RuntimeConfig {
    /// Side of the local display where the remote peer sits physically.
    pub remote_side: Edge,
    /// Alignment along the shared physical seam (default: bottom-aligned on desk).
    pub alignment: Alignment,
    /// Directory where incoming Spatial Shelf files land atomically after BLAKE3 verification.
    pub inbox_dir: PathBuf,
    /// Whether to poll local OS clipboard changes periodically (150ms).
    pub poll_local_clipboard: bool,
    /// Explicit opt-in allowing an authenticated peer to capture screen, inspect state, and inject agent actions.
    pub allow_agent: bool,
    /// Optional shared authoritative flag checked live at every agent capture/action boundary.
    pub allow_agent_flag: Option<Arc<AtomicBool>>,
    /// Fine-grained local permission policy for remote capabilities.
    pub permission_policy: PermissionPolicy,
    /// Local node short fingerprint reported in capability queries.
    pub local_fingerprint: String,
    /// Heartbeat transmission interval.
    pub heartbeat_interval: Duration,
    /// Engine tuning (edge resistance, keymap, heartbeat timeout).
    pub engine_config: EngineConfig,
}

impl RuntimeConfig {
    pub fn new(remote_side: Edge, inbox_dir: PathBuf) -> Self {
        // Live LAN/Wi-Fi sessions need headroom against brief wireless jitter while keeping
        // stuck-key failsafe fast (< 1.5s). Deterministic M0 unit tests still use EngineConfig::default() (300ms).
        let mut engine_config = EngineConfig {
            heartbeat_timeout_ms: 1_500,
            ..EngineConfig::default()
        };
        engine_config.resistance.dwell_ms = 0;
        Self {
            remote_side,
            alignment: default_alignment_for_edge(remote_side),
            inbox_dir,
            poll_local_clipboard: true,
            allow_agent: false,
            allow_agent_flag: None,
            permission_policy: PermissionPolicy::default(),
            local_fingerprint: String::new(),
            heartbeat_interval: Duration::from_millis(100),
            engine_config,
        }
    }
}

/// External commands controlling a running [`LivePeerRuntime`].
#[derive(Debug)]
pub enum RuntimeCommand {
    /// Require a fresh pong after the mobile app resumes, even if old frames were buffered.
    CheckConnection,
    MobileTable(String),
    FocusPeer,
    FocusLocal,
    EmergencyEscape,
    SetAllowAgent {
        allow: bool,
    },
    SetPermissionPolicy {
        policy: PermissionPolicy,
    },
    PublishLocalClipboardNow,
    RequestRemoteClipboardPaste {
        mime_type: String,
    },
    DropFilesToEdge {
        edge: Edge,
        paths: Vec<PathBuf>,
    },
    TakeShelfItem {
        payload_id: PayloadId,
    },
    GetLocalState {
        reply: oneshot::Sender<AgentStateSnapshot>,
    },
    GetRemoteState {
        reply: oneshot::Sender<Result<AgentStateSnapshot, String>>,
    },
    CaptureLocalScreen {
        request: ScreenCaptureRequest,
        reply: oneshot::Sender<Result<CapturedScreen, String>>,
    },
    CaptureRemoteScreen {
        request: ScreenCaptureRequest,
        reply: oneshot::Sender<Result<CapturedScreen, String>>,
    },
    ExecuteLocalAgentAction {
        action: AgentAction,
        reply: oneshot::Sender<AgentActionResponse>,
    },
    ExecuteRemoteAgentAction {
        action: AgentAction,
        reply: oneshot::Sender<Result<AgentActionResponse, String>>,
    },
    GetLocalCapabilities {
        reply: oneshot::Sender<DeviceCapabilityReport>,
    },
    GetRemoteCapabilities {
        reply: oneshot::Sender<Result<DeviceCapabilityReport, String>>,
    },
    ExecRemoteCommand {
        request: RemoteCommandRequest,
        reply: oneshot::Sender<Result<RemoteCommandResult, String>>,
    },
    CancelRemoteCommand {
        request_id: u64,
    },
    PushFile {
        local_path: PathBuf,
        remote_path: String,
        overwrite: OverwritePolicy,
        reply: oneshot::Sender<Result<FileOpResponse, String>>,
    },
    PullFile {
        remote_path: String,
        local_path: PathBuf,
        overwrite: OverwritePolicy,
        reply: oneshot::Sender<Result<FileOpResponse, String>>,
    },
    Shutdown,
}

/// Structured notifications emitted by [`LivePeerRuntime`] for CLI logging and automated verification.
#[derive(Debug, Clone)]
pub enum RuntimeNotification {
    MobileTable(serde_json::Value),
    FocusChanged(FocusState),
    ClipboardOfferReceived(PayloadOffer),
    ClipboardMaterialized {
        offer_id: PayloadId,
        mime_type: String,
        bytes_len: usize,
        blake3_hex: String,
        elapsed: Duration,
    },
    ShelfParked(ShelfItem),
    ShelfFileReceived {
        payload_id: PayloadId,
        relative_path: String,
        saved_path: PathBuf,
        bytes_transferred: u64,
        blake3_hex: String,
        elapsed: Duration,
    },
    Warning(String),
    Disconnected(String),
}

/// Cloneable async control client for driving a running [`LivePeerRuntime`] from CLI/IPC/MCP.
#[derive(Debug, Clone)]
pub struct LiveControlClient {
    cmd_tx: mpsc::UnboundedSender<RuntimeCommand>,
    local_device: DeviceInfo,
    remote_device: DeviceInfo,
    next_req_id: Arc<AtomicU64>,
}

impl LiveControlClient {
    pub fn local_device(&self) -> &DeviceInfo {
        &self.local_device
    }

    pub fn remote_device(&self) -> &DeviceInfo {
        &self.remote_device
    }

    pub fn send(&self, cmd: RuntimeCommand) -> Result<(), String> {
        self.cmd_tx
            .send(cmd)
            .map_err(|_| "runtime already shut down".to_owned())
    }

    fn alloc_req_id(&self) -> u64 {
        self.next_req_id.fetch_add(1, Ordering::Relaxed) + 1
    }

    pub async fn local_state(&self) -> Result<AgentStateSnapshot, String> {
        let (tx, rx) = oneshot::channel();
        self.send(RuntimeCommand::GetLocalState { reply: tx })?;
        rx.await.map_err(|_| "runtime closed before state reply".to_owned())
    }

    pub async fn remote_state(&self) -> Result<AgentStateSnapshot, String> {
        let (tx, rx) = oneshot::channel();
        self.send(RuntimeCommand::GetRemoteState { reply: tx })?;
        tokio::time::timeout(Duration::from_secs(10), rx)
            .await
            .map_err(|_| "remote state request timed out after 10s".to_owned())?
            .map_err(|_| "runtime closed before remote state reply".to_owned())?
    }

    pub async fn capture_local_screen(
        &self,
        mut request: ScreenCaptureRequest,
    ) -> Result<CapturedScreen, String> {
        if request.request_id == 0 {
            request.request_id = self.alloc_req_id();
        }
        let (tx, rx) = oneshot::channel();
        self.send(RuntimeCommand::CaptureLocalScreen { request, reply: tx })?;
        tokio::time::timeout(Duration::from_secs(15), rx)
            .await
            .map_err(|_| "local screenshot timed out after 15s".to_owned())?
            .map_err(|_| "runtime closed before screenshot reply".to_owned())?
    }

    pub async fn capture_remote_screen(
        &self,
        mut request: ScreenCaptureRequest,
    ) -> Result<CapturedScreen, String> {
        if request.request_id == 0 {
            request.request_id = self.alloc_req_id();
        }
        let (tx, rx) = oneshot::channel();
        self.send(RuntimeCommand::CaptureRemoteScreen { request, reply: tx })?;
        tokio::time::timeout(Duration::from_secs(20), rx)
            .await
            .map_err(|_| "remote screenshot timed out after 20s".to_owned())?
            .map_err(|_| "runtime closed before remote screenshot reply".to_owned())?
    }

    pub async fn exec_local_action(&self, action: AgentAction) -> Result<AgentActionResponse, String> {
        let (tx, rx) = oneshot::channel();
        self.send(RuntimeCommand::ExecuteLocalAgentAction { action, reply: tx })?;
        tokio::time::timeout(Duration::from_secs(15), rx)
            .await
            .map_err(|_| "local agent action timed out after 15s".to_owned())?
            .map_err(|_| "runtime closed before action reply".to_owned())
    }

    pub async fn exec_remote_action(
        &self,
        action: AgentAction,
    ) -> Result<AgentActionResponse, String> {
        let (tx, rx) = oneshot::channel();
        self.send(RuntimeCommand::ExecuteRemoteAgentAction { action, reply: tx })?;
        tokio::time::timeout(Duration::from_secs(15), rx)
            .await
            .map_err(|_| "remote agent action timed out after 15s".to_owned())?
            .map_err(|_| "runtime closed before remote action reply".to_owned())?
    }

    pub async fn local_capabilities(&self) -> Result<DeviceCapabilityReport, String> {
        let (tx, rx) = oneshot::channel();
        self.send(RuntimeCommand::GetLocalCapabilities { reply: tx })?;
        rx.await
            .map_err(|_| "runtime closed before local capabilities reply".to_owned())
    }

    pub async fn remote_capabilities(&self) -> Result<DeviceCapabilityReport, String> {
        let (tx, rx) = oneshot::channel();
        self.send(RuntimeCommand::GetRemoteCapabilities { reply: tx })?;
        tokio::time::timeout(Duration::from_secs(10), rx)
            .await
            .map_err(|_| "remote capabilities request timed out after 10s".to_owned())?
            .map_err(|_| "runtime closed before remote capabilities reply".to_owned())?
    }

    pub async fn exec_remote_command(
        &self,
        mut request: RemoteCommandRequest,
    ) -> Result<RemoteCommandResult, String> {
        if request.request_id == 0 {
            request.request_id = self.alloc_req_id();
        }
        let wait_ms = if request.timeout_ms == 0 {
            35_000
        } else {
            request.timeout_ms.saturating_add(10_000).min(315_000)
        };
        let (tx, rx) = oneshot::channel();
        self.send(RuntimeCommand::ExecRemoteCommand { request, reply: tx })?;
        tokio::time::timeout(Duration::from_millis(wait_ms), rx)
            .await
            .map_err(|_| format!("remote command timed out after {wait_ms}ms"))?
            .map_err(|_| "runtime closed before remote command reply".to_owned())?
    }

    pub async fn push_file(
        &self,
        local_path: PathBuf,
        remote_path: String,
        overwrite: OverwritePolicy,
    ) -> Result<FileOpResponse, String> {
        let (tx, rx) = oneshot::channel();
        self.send(RuntimeCommand::PushFile {
            local_path,
            remote_path,
            overwrite,
            reply: tx,
        })?;
        tokio::time::timeout(Duration::from_secs(120), rx)
            .await
            .map_err(|_| "file push timed out after 120s".to_owned())?
            .map_err(|_| "runtime closed before file push reply".to_owned())?
    }

    pub async fn pull_file(
        &self,
        remote_path: String,
        local_path: PathBuf,
        overwrite: OverwritePolicy,
    ) -> Result<FileOpResponse, String> {
        let (tx, rx) = oneshot::channel();
        self.send(RuntimeCommand::PullFile {
            remote_path,
            local_path,
            overwrite,
            reply: tx,
        })?;
        tokio::time::timeout(Duration::from_secs(120), rx)
            .await
            .map_err(|_| "file pull timed out after 120s".to_owned())?
            .map_err(|_| "runtime closed before file pull reply".to_owned())?
    }
}

/// Async handle to send commands and receive notifications from a running [`LivePeerRuntime`].
#[derive(Debug)]
pub struct LivePeerHandle {
    control: LiveControlClient,
    pub notifications: mpsc::UnboundedReceiver<RuntimeNotification>,
    task: tokio::task::JoinHandle<mpsc::UnboundedReceiver<PlatformEvent>>,
}

impl LivePeerHandle {
    pub fn send(&self, cmd: RuntimeCommand) -> Result<(), String> {
        self.control.send(cmd)
    }

    pub fn control(&self) -> LiveControlClient {
        self.control.clone()
    }

    pub async fn local_state(&self) -> Result<AgentStateSnapshot, String> {
        self.control.local_state().await
    }

    pub async fn remote_state(&self) -> Result<AgentStateSnapshot, String> {
        self.control.remote_state().await
    }

    pub async fn capture_local_screen(
        &self,
        request: ScreenCaptureRequest,
    ) -> Result<CapturedScreen, String> {
        self.control.capture_local_screen(request).await
    }

    pub async fn capture_remote_screen(
        &self,
        request: ScreenCaptureRequest,
    ) -> Result<CapturedScreen, String> {
        self.control.capture_remote_screen(request).await
    }

    pub async fn exec_local_action(&self, action: AgentAction) -> Result<AgentActionResponse, String> {
        self.control.exec_local_action(action).await
    }

    pub async fn exec_remote_action(
        &self,
        action: AgentAction,
    ) -> Result<AgentActionResponse, String> {
        self.control.exec_remote_action(action).await
    }

    pub async fn shutdown(self) {
        let _ = self.control.send(RuntimeCommand::Shutdown);
        let _ = self.task.await;
    }

    /// Shuts down the session cleanly and returns the reusable OS event stream for subsequent sessions.
    pub async fn shutdown_reusable(self) -> Result<mpsc::UnboundedReceiver<PlatformEvent>, String> {
        let _ = self.control.send(RuntimeCommand::Shutdown);
        self.task
            .await
            .map_err(|e| format!("runtime task join error: {e}"))
    }
}

struct PendingSessionRpc<T> {
    deadline: Instant,
    reply: oneshot::Sender<Result<T, String>>,
}

struct PendingSessionPull {
    deadline: Instant,
    local_path: PathBuf,
    overwrite: OverwritePolicy,
    reply: oneshot::Sender<Result<FileOpResponse, String>>,
}

/// Live orchestrator combining `DeskEngine`, `PeerSession`, and `PlatformBundle`.
pub struct LivePeerRuntime {
    table: mobile::Board,
    local_device: DeviceInfo,
    remote_device: DeviceInfo,
    engine: DeskEngine,
    effects_buf: Vec<EngineEffect>,
    session: PeerSession,
    control: PeerControlTx,
    ctrl_err_tx: mpsc::UnboundedSender<String>,
    entry_warp: EntryWarpTracker,
    peer_supports_gen_entry_warp: bool,
    last_remote_activity: Instant,
    has_received_remote_activity: bool,
    resume_probe: Option<(u64, Instant)>,
    capture: Arc<dyn InputCapture>,
    injector: Arc<dyn InputInjector>,
    clipboard: Arc<dyn ClipboardBackend>,
    edge_catcher: Arc<dyn EdgeCatcher>,
    screen_capture: Arc<dyn ScreenCapture>,
    config: RuntimeConfig,
    origin: Instant,
    datagram_seq: u32,
    last_clipboard_seq: u64,
    last_clipboard_offer: Option<PayloadOffer>,
    shelf_count: usize,
    staged_files: HashMap<PayloadId, Vec<(String, PathBuf)>>,
    active_shelf_sends: Arc<OrderedMutex<HashSet<PayloadId>>>,
    next_remote_req_id: u64,
    pending_captures: HashMap<u64, PendingSessionRpc<CapturedScreen>>,
    pending_actions: HashMap<u64, PendingSessionRpc<AgentActionResponse>>,
    pending_states: HashMap<u64, PendingSessionRpc<AgentStateSnapshot>>,
    pending_caps: HashMap<u64, PendingSessionRpc<DeviceCapabilityReport>>,
    pending_cmds: HashMap<u64, PendingSessionRpc<RemoteCommandResult>>,
    pending_file_prepares: HashMap<u64, PendingSessionRpc<FileOpResponse>>,
    pending_file_pushes: HashMap<u64, PendingSessionRpc<FileOpResponse>>,
    pending_file_pulls: HashMap<u64, PendingSessionPull>,
    active_cmd_cancels: Arc<OrderedMutex<HashMap<u64, watch::Sender<bool>>>>,
    agent_lease_until: Option<Instant>,
    notify_tx: mpsc::UnboundedSender<RuntimeNotification>,
}

impl std::fmt::Debug for LivePeerRuntime {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LivePeerRuntime")
            .field("local", &self.local_device.id)
            .field("remote", &self.remote_device.id)
            .field("focus", self.engine.focus())
            .finish_non_exhaustive()
    }
}

impl LivePeerRuntime {
    /// Spawns a live peer runtime onto the current Tokio runtime.
    pub fn spawn(
        local_device: DeviceInfo,
        session: PeerSession,
        platform: PlatformBundle,
        config: RuntimeConfig,
    ) -> Result<LivePeerHandle, String> {
        let (services, plat_rx) = split_platform_bundle(platform)?;
        Self::spawn_reusable(local_device, session, services, plat_rx, config)
    }

    /// Spawns a live peer runtime using pre-initialized [`PlatformServices`] so OS hooks can
    /// persist across peer disconnects and reconnects.
    pub fn spawn_reusable(
        local_device: DeviceInfo,
        session: PeerSession,
        services: PlatformServices,
        plat_rx: mpsc::UnboundedReceiver<PlatformEvent>,
        config: RuntimeConfig,
    ) -> Result<LivePeerHandle, String> {
        let remote_device = session.remote_device().clone();
        let mut layout = SpaceLayout::new();
        layout
            .add_device(PlacedDevice::new(local_device.clone(), 0.0, 0.0))
            .map_err(|e| e.to_string())?;
        layout
            .place_relative(
                remote_device.clone(),
                &local_device.id,
                config.remote_side,
                config.alignment,
            )
            .map_err(|e| e.to_string())?;

        let mut engine = DeskEngine::new(
            local_device.id.clone(),
            layout,
            config.engine_config.clone(),
        )
        .map_err(|e| e.to_string())?;
        engine.handle(EngineInput::PeerConnected {
            device: remote_device.id.clone(),
            now_ms: 0,
        });

        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let (notify_tx, notify_rx) = mpsc::unbounded_channel();
        let (ctrl_err_tx, ctrl_err_rx) = mpsc::unbounded_channel();
        let (control_tx, writer_task) = spawn_peer_control_writer(session.clone(), {
            let err_tx = ctrl_err_tx.clone();
            move |reason| {
                let _ = err_tx.send(reason);
            }
        });

        let control = LiveControlClient {
            cmd_tx,
            local_device: local_device.clone(),
            remote_device: remote_device.clone(),
            next_req_id: Arc::new(AtomicU64::new(0)),
        };

        let now = Instant::now();
        let runtime = Self {
            local_device,
            remote_device,
            engine,
            effects_buf: Vec::with_capacity(32),
            session,
            control: control_tx,
            ctrl_err_tx,
            entry_warp: EntryWarpTracker::default(),
            peer_supports_gen_entry_warp: false,
            last_remote_activity: now,
            has_received_remote_activity: false,
            resume_probe: None,
            capture: services.capture,
            injector: services.injector,
            clipboard: services.clipboard,
            edge_catcher: services.edge_catcher,
            screen_capture: services.screen_capture,
            config,
            origin: now,
            datagram_seq: 0,
            last_clipboard_seq: 0,
            last_clipboard_offer: None,
            table: mobile::Board::default(),
            shelf_count: 0,
            staged_files: HashMap::new(),
            active_shelf_sends: Arc::new(OrderedMutex::new(
                HashSet::new(),
                LockRank::SESSION_STATE,
                "LivePeerRuntime::active_shelf_sends",
            )),
            next_remote_req_id: 0,
            pending_captures: HashMap::new(),
            pending_actions: HashMap::new(),
            pending_states: HashMap::new(),
            pending_caps: HashMap::new(),
            pending_cmds: HashMap::new(),
            pending_file_prepares: HashMap::new(),
            pending_file_pushes: HashMap::new(),
            pending_file_pulls: HashMap::new(),
            active_cmd_cancels: Arc::new(OrderedMutex::new(
                HashMap::new(),
                LockRank::SESSION_STATE,
                "LivePeerRuntime::active_cmd_cancels",
            )),
            agent_lease_until: None,
            notify_tx,
        };

        let task = tokio::spawn(runtime.run_loop(plat_rx, cmd_rx, ctrl_err_rx, writer_task));

        Ok(LivePeerHandle {
            control,
            notifications: notify_rx,
            task,
        })
    }

    #[allow(clippy::too_many_lines)]
    async fn run_loop(
        mut self,
        mut plat_rx: mpsc::UnboundedReceiver<PlatformEvent>,
        mut cmd_rx: mpsc::UnboundedReceiver<RuntimeCommand>,
        mut ctrl_err_rx: mpsc::UnboundedReceiver<String>,
        writer_task: tokio::task::JoinHandle<()>,
    ) -> mpsc::UnboundedReceiver<PlatformEvent> {
        let mut hb_tick = time::interval(self.config.heartbeat_interval);
        hb_tick.set_missed_tick_behavior(MissedTickBehavior::Skip);

        let mut cb_tick = time::interval(Duration::from_millis(500));
        cb_tick.set_missed_tick_behavior(MissedTickBehavior::Skip);
        let (cb_tx, mut cb_rx) =
            mpsc::unbounded_channel::<unbezel_platform::LocalClipboardMeta>();
        let cb_inflight = Arc::new(AtomicBool::new(false));

        let (bulk_tx, mut bulk_rx) = mpsc::unbounded_channel();
        if self.is_mobile() {
            self.table_refresh();
        } else {
            let _ = self.enqueue_control(ControlMessage::TableSyncRequest {
                circle_id: ENTRY_WARP_CAP_PROBE.to_owned(),
            });
        }
        let bulk_task = spawn_bulk_receiver(
            self.table.meters.clone(),
            self.session.clone(),
            self.config.inbox_dir.clone(),
            bulk_tx,
            self.notify_tx.clone(),
        );

        let disconnect_reason = loop {
            tokio::select! {
                Some(reason) = ctrl_err_rx.recv() => {
                    break reason;
                }
                Some(ev) = plat_rx.recv() => {
                    let mut current = Some(ev);
                    while let Some(item) = current.take() {
                        let (coalesced, next) = coalesce_platform_event(item, &mut plat_rx);
                        self.handle_platform_event(coalesced).await;
                        current = next;
                    }
                }
                Some(cmd) = cmd_rx.recv() => {
                    if self.handle_command(cmd).await {
                        break "shutdown".to_owned();
                    }
                }
                dg = self.session.recv_datagram() => {
                    match dg {
                        Ok(frame) => {
                            self.last_remote_activity = Instant::now();
                            self.has_received_remote_activity = true;
                            self.handle_incoming_datagram(frame);
                        }
                        Err(e) => break format!("datagram channel closed: {e}"),
                    }
                }
                ctrl = self.session.recv_control() => {
                    match ctrl {
                        Ok(Some(msg)) => {
                            self.last_remote_activity = Instant::now();
                            self.has_received_remote_activity = true;
                            self.handle_incoming_control(msg).await;
                        }
                        Ok(None) => break "peer closed control stream".to_owned(),
                        Err(e) => break format!("control stream error: {e}"),
                    }
                }
                Some(bulk) = bulk_rx.recv() => {
                    self.last_remote_activity = Instant::now();
                    self.has_received_remote_activity = true;
                    self.handle_received_bulk(bulk);
                }
                Some(meta) = cb_rx.recv() => {
                    if meta.sequence != self.last_clipboard_seq {
                        self.last_clipboard_seq = meta.sequence;
                        self.dispatch_engine(EngineInput::LocalClipboardChanged {
                            mime_types: meta.mime_types,
                            total_bytes: meta.total_bytes,
                        });
                    }
                }
                _ = cb_tick.tick(), if self.config.poll_local_clipboard => {
                    // Never block the main heartbeat/input select loop on OS clipboard IPC (e.g. macOS pbpaste).
                    if cb_inflight
                        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                        .is_ok()
                    {
                        let clipboard = Arc::clone(&self.clipboard);
                        let tx = cb_tx.clone();
                        let inflight = Arc::clone(&cb_inflight);
                        tokio::spawn(async move {
                            let res = tokio::task::spawn_blocking(move || clipboard.read_local_meta()).await;
                            inflight.store(false, Ordering::Release);
                            if let Ok(Ok(Some(meta))) = res {
                                let _ = tx.send(meta);
                            }
                        });
                    }
                }
                _ = hb_tick.tick() => {
                    if self.is_mobile() { self.table_tick(); }
                    if let Err(reason) = self.handle_heartbeat_tick() {
                        break reason;
                    }
                }
            }
        };

        bulk_task.abort();
        writer_task.abort();
        self.cleanup_on_disconnect(&disconnect_reason);
        plat_rx
    }

    #[allow(clippy::too_many_lines)]
    async fn handle_platform_event(&mut self, event: PlatformEvent) {
        match event {
            PlatformEvent::PointerMove {
                x_px,
                y_px,
                dx_px,
                dy_px,
                now_ms,
            } => {
                self.dispatch_engine(EngineInput::LocalPointerMove {
                    x_px,
                    y_px,
                    dx_px,
                    dy_px,
                    now_ms,
                });
            }
            PlatformEvent::PointerDelta {
                dx_px,
                dy_px,
                now_ms,
            } => {
                self.dispatch_engine(EngineInput::RemotePointerDelta {
                    dx_px,
                    dy_px,
                    now_ms,
                });
            }
            PlatformEvent::Scroll { dx, dy, .. } => {
                if self.engine.focus().is_remote() {
                    self.datagram_seq = self.datagram_seq.wrapping_add(1);
                    let _ = self.session.send_datagram(&DatagramFrame::Scroll {
                        seq: self.datagram_seq,
                        dx,
                        dy,
                    });
                }
            }
            PlatformEvent::Key {
                code,
                state,
                now_ms,
            } => {
                if code == KeyCode::Escape
                    && state == KeyState::Down
                    && self
                        .agent_lease_until
                        .is_some_and(|until| Instant::now() < until)
                {
                    self.agent_lease_until = None;
                    let _ = self.injector.release_all();
                    let _ = self.notify_tx.send(RuntimeNotification::Warning(
                        "Human override (Esc): cancelled active remote agent lease and released synthetic inputs"
                            .to_owned(),
                    ));
                }
                self.dispatch_engine(EngineInput::LocalKey {
                    code,
                    state,
                    now_ms,
                });
            }
            PlatformEvent::MouseButton { button, state } => {
                self.dispatch_engine(EngineInput::LocalMouseButton { button, state });
            }
            PlatformEvent::ForegroundApp {
                app_name,
                fullscreen,
            } => {
                let local_id = self.local_device.id.clone();
                self.dispatch_engine(EngineInput::SetFullscreen {
                    device: local_id.clone(),
                    fullscreen,
                });
                self.dispatch_engine(EngineInput::SetForegroundApp {
                    device: local_id.clone(),
                    app_name: app_name.clone(),
                });
                let _ = self.enqueue_control(ControlMessage::ForegroundAppChanged {
                    device: local_id,
                    app_name,
                });
            }
            PlatformEvent::ClipboardChanged {
                sequence,
                mime_types,
                total_bytes,
            } => {
                if sequence != self.last_clipboard_seq {
                    self.last_clipboard_seq = sequence;
                    self.dispatch_engine(EngineInput::LocalClipboardChanged {
                        mime_types,
                        total_bytes,
                    });
                }
            }
            PlatformEvent::EdgeFilesDropped {
                edge,
                paths,
                now_ms,
            } => {
                self.stage_and_park_files(edge, paths, now_ms).await;
            }
            PlatformEvent::ExternalDragStarted => {}
        }
    }

    #[allow(clippy::too_many_lines)]
    async fn handle_command(&mut self, cmd: RuntimeCommand) -> bool {
        let now_ms = self.now_ms();
        match cmd {
            RuntimeCommand::CheckConnection => {
                if self.is_mobile() && self.resume_probe.is_none() {
                    let token = u64::MAX - self.now_ms();
                    if self.has_received_remote_activity {
                        self.resume_probe = Some((token, Instant::now()));
                    }
                    let _ = self.enqueue_control(ControlMessage::Heartbeat { sent_at_ms: token });
                }
            }
            RuntimeCommand::MobileTable(request) => self.table_command(&request),
            RuntimeCommand::FocusPeer => {
                let target = self.remote_device.id.clone();
                self.dispatch_engine(EngineInput::FocusDevice { target, now_ms });
            }
            RuntimeCommand::FocusLocal => {
                let target = self.local_device.id.clone();
                self.dispatch_engine(EngineInput::FocusDevice { target, now_ms });
            }
            RuntimeCommand::EmergencyEscape => {
                self.dispatch_engine(EngineInput::EmergencyEscape { now_ms });
            }
            RuntimeCommand::SetAllowAgent { allow } => {
                self.config.allow_agent = allow;
                self.config.permission_policy.screenshot = allow;
                self.config.permission_policy.input = allow;
                self.config.permission_policy.file_read = allow;
                if let Some(ref flag) = self.config.allow_agent_flag {
                    flag.store(allow, Ordering::Release);
                }
            }
            RuntimeCommand::SetPermissionPolicy { policy } => {
                let any_agent = policy.screenshot
                    || policy.input
                    || policy.file_read
                    || policy.file_write
                    || policy.command_exec;
                self.config.allow_agent = any_agent;
                self.config.permission_policy = policy;
                if let Some(ref flag) = self.config.allow_agent_flag {
                    flag.store(any_agent, Ordering::Release);
                }
            }
            RuntimeCommand::PublishLocalClipboardNow => {
                self.poll_and_publish_clipboard(true);
            }
            RuntimeCommand::RequestRemoteClipboardPaste { mime_type } => {
                let requester = self.local_device.id.clone();
                self.dispatch_engine(EngineInput::RequestClipboardPaste {
                    requester,
                    mime_type,
                });
            }
            RuntimeCommand::DropFilesToEdge { edge, paths } => {
                self.stage_and_park_files(edge, paths, now_ms).await;
            }
            RuntimeCommand::TakeShelfItem { payload_id } => {
                let target = self.local_device.id.clone();
                let _ = self.enqueue_control(ControlMessage::ShelfTake { payload_id, target });
            }
            RuntimeCommand::GetLocalState { reply } => {
                let _ = reply.send(self.build_local_state_snapshot());
            }
            RuntimeCommand::GetRemoteState { reply } => {
                self.next_remote_req_id = self.next_remote_req_id.wrapping_add(1);
                let request_id = self.next_remote_req_id;
                let deadline = Instant::now() + PENDING_RPC_TTL;
                self.pending_states
                    .insert(request_id, PendingSessionRpc { deadline, reply });
                if let Err(e) =
                    self.enqueue_control(ControlMessage::AgentStateRequest { request_id })
                    && let Some(entry) = self.pending_states.remove(&request_id)
                {
                    let _ = entry
                        .reply
                        .send(Err(format!("send state request failed: {e}")));
                }
            }
            RuntimeCommand::CaptureLocalScreen { request, reply } => {
                let capture = Arc::clone(&self.screen_capture);
                tokio::spawn(async move {
                    let res = tokio::task::spawn_blocking(move || capture.capture_screen(&request))
                        .await
                        .map_err(|e| format!("capture task panicked: {e}"))
                        .and_then(|r| r.map_err(|e| e.to_string()));
                    let _ = reply.send(res);
                });
            }
            RuntimeCommand::CaptureRemoteScreen { mut request, reply } => {
                self.next_remote_req_id = self.next_remote_req_id.wrapping_add(1);
                let request_id = self.next_remote_req_id;
                request.request_id = request_id;
                let deadline = Instant::now() + PENDING_RPC_TTL;
                self.pending_captures
                    .insert(request_id, PendingSessionRpc { deadline, reply });
                if let Err(e) =
                    self.enqueue_control(ControlMessage::AgentCaptureRequest(Box::new(request)))
                    && let Some(entry) = self.pending_captures.remove(&request_id)
                {
                    let _ = entry
                        .reply
                        .send(Err(format!("send capture request failed: {e}")));
                }
            }
            RuntimeCommand::ExecuteLocalAgentAction { action, reply } => {
                let injector = Arc::clone(&self.injector);
                let clipboard = Arc::clone(&self.clipboard);
                tokio::spawn(async move {
                    let resp = execute_agent_action(0, action, injector, clipboard).await;
                    let _ = reply.send(resp);
                });
            }
            RuntimeCommand::ExecuteRemoteAgentAction { action, reply } => {
                self.next_remote_req_id = self.next_remote_req_id.wrapping_add(1);
                let request_id = self.next_remote_req_id;
                let deadline = Instant::now() + PENDING_RPC_TTL;
                self.pending_actions
                    .insert(request_id, PendingSessionRpc { deadline, reply });
                if let Err(e) = self.enqueue_control(ControlMessage::AgentActionRequest {
                    request_id,
                    action: Box::new(action),
                }) && let Some(entry) = self.pending_actions.remove(&request_id)
                {
                    let _ = entry
                        .reply
                        .send(Err(format!("send action request failed: {e}")));
                }
            }
            RuntimeCommand::GetLocalCapabilities { reply } => {
                let mut policy = self.config.permission_policy.clone();
                if self.is_agent_allowed() {
                    policy.screenshot = true;
                    policy.input = true;
                    policy.file_read = true;
                }
                let shell_support = self.injector.custom_command_support();
                let mut report = build_local_capability_report_with_shell(
                    &self.local_device,
                    &self.config.local_fingerprint,
                    &policy,
                    &shell_support,
                );
                crate::shell::describe_file_scope(&mut report, &self.config.inbox_dir);
                let _ = reply.send(report);
            }
            RuntimeCommand::GetRemoteCapabilities { reply } => {
                self.next_remote_req_id = self.next_remote_req_id.wrapping_add(1);
                let request_id = self.next_remote_req_id;
                let deadline = Instant::now() + PENDING_RPC_TTL;
                self.pending_caps
                    .insert(request_id, PendingSessionRpc { deadline, reply });
                if let Err(e) =
                    self.enqueue_control(ControlMessage::CapabilitiesRequest { request_id })
                    && let Some(entry) = self.pending_caps.remove(&request_id)
                {
                    let _ = entry
                        .reply
                        .send(Err(format!("send capabilities request failed: {e}")));
                }
            }
            RuntimeCommand::ExecRemoteCommand { mut request, reply } => {
                self.next_remote_req_id = self.next_remote_req_id.wrapping_add(1);
                let request_id = self.next_remote_req_id;
                request.request_id = request_id;
                let ttl_ms = if request.timeout_ms == 0 {
                    40_000
                } else {
                    request.timeout_ms.saturating_add(15_000).clamp(35_000, 320_000)
                };
                let deadline = Instant::now() + Duration::from_millis(ttl_ms);
                self.pending_cmds
                    .insert(request_id, PendingSessionRpc { deadline, reply });
                if let Err(e) =
                    self.enqueue_control(ControlMessage::RemoteCommandExec(Box::new(request)))
                    && let Some(entry) = self.pending_cmds.remove(&request_id)
                {
                    let _ = entry
                        .reply
                        .send(Err(format!("send remote command failed: {e}")));
                }
            }
            RuntimeCommand::CancelRemoteCommand { request_id } => {
                let _ = self.enqueue_control(ControlMessage::RemoteCommandCancel { request_id });
            }
            RuntimeCommand::PushFile {
                local_path,
                remote_path,
                overwrite,
                reply,
            } => {
                let Ok(meta) = tokio::fs::metadata(&local_path).await else {
                    let _ = reply.send(Err(format!(
                        "local source file `{}` not found",
                        local_path.display()
                    )));
                    return false;
                };
                if !meta.is_file() {
                    let _ = reply.send(Err(format!(
                        "local path `{}` is not a regular file",
                        local_path.display()
                    )));
                    return false;
                }
                self.next_remote_req_id = self.next_remote_req_id.wrapping_add(1);
                let request_id = self.next_remote_req_id;
                let session = self.session.clone();
                let now = Instant::now();
                let (prep_tx, prep_rx) = oneshot::channel();
                self.pending_file_prepares.insert(
                    request_id,
                    PendingSessionRpc {
                        deadline: now + PENDING_RPC_TTL,
                        reply: prep_tx,
                    },
                );
                let (done_tx, done_rx) = oneshot::channel();
                self.pending_file_pushes.insert(
                    request_id,
                    PendingSessionRpc {
                        deadline: now + PENDING_FILE_TTL,
                        reply: done_tx,
                    },
                );

                let prep_req = FileWritePrepareRequest {
                    request_id,
                    path: remote_path.clone(),
                    overwrite,
                    total_bytes: meta.len(),
                };
                if let Err(e) =
                    self.enqueue_control(ControlMessage::FileWritePrepare(Box::new(prep_req)))
                {
                    self.pending_file_prepares.remove(&request_id);
                    self.pending_file_pushes.remove(&request_id);
                    let _ = reply.send(Err(format!("send file prepare failed: {e}")));
                    return false;
                }

                tokio::spawn(async move {
                    let prep_resp = match tokio::time::timeout(Duration::from_secs(15), prep_rx).await
                    {
                        Ok(Ok(Ok(r))) => r,
                        Ok(Ok(Err(e))) => {
                            let _ = reply.send(Err(e));
                            return;
                        }
                        _ => {
                            let _ = reply.send(Err("file push prepare timed out".to_owned()));
                            return;
                        }
                    };
                    if !prep_resp.ok {
                        let _ = reply.send(Ok(prep_resp));
                        return;
                    }
                    if let Err(e) = session
                        .send_direct_file_bulk(
                            request_id,
                            remote_path,
                            overwrite == OverwritePolicy::Overwrite,
                            false,
                            &local_path,
                        )
                        .await
                    {
                        let _ = reply.send(Err(format!("bulk file push failed: {e}")));
                        return;
                    }
                    match tokio::time::timeout(Duration::from_secs(60), done_rx).await {
                        Ok(Ok(res)) => {
                            let _ = reply.send(res);
                        }
                        _ => {
                            let _ = reply.send(Err("timed out waiting for remote commit".to_owned()));
                        }
                    }
                });
            }
            RuntimeCommand::PullFile {
                remote_path,
                local_path,
                overwrite,
                reply,
            } => {
                if overwrite == OverwritePolicy::FailIfExists
                    && tokio::fs::try_exists(&local_path).await.unwrap_or(false)
                {
                    let _ = reply.send(Ok(FileOpResponse {
                        request_id: 0,
                        ok: false,
                        path: local_path.display().to_string(),
                        bytes_len: 0,
                        blake3_hex: None,
                        denial_reason: Some(DenialReason::UserDenied),
                        error: Some(format!(
                            "local file `{}` already exists (overwrite policy is fail_if_exists)",
                            local_path.display()
                        )),
                    }));
                    return false;
                }
                self.next_remote_req_id = self.next_remote_req_id.wrapping_add(1);
                let request_id = self.next_remote_req_id;
                let deadline = Instant::now() + PENDING_FILE_TTL;
                self.pending_file_pulls.insert(
                    request_id,
                    PendingSessionPull {
                        deadline,
                        local_path,
                        overwrite,
                        reply,
                    },
                );
                if let Err(e) = self.enqueue_control(ControlMessage::FileReadReq(Box::new(
                    FileReadRequest {
                        request_id,
                        path: remote_path,
                    },
                ))) && let Some(entry) = self.pending_file_pulls.remove(&request_id)
                {
                    let _ = entry
                        .reply
                        .send(Err(format!("send file read request failed: {e}")));
                }
            }
            RuntimeCommand::Shutdown => return true,
        }
        false
    }

    fn handle_incoming_datagram(&mut self, frame: DatagramFrame) {
        match frame {
            DatagramFrame::PointerDelta { dx, dy, .. } => {
                if !self.entry_warp.allows_input() {
                    return;
                }
                let _ = self.injector.move_delta(dx, dy);
            }
            DatagramFrame::PointerWarp { seq, x_px, y_px } => {
                if self.entry_warp.observe_entry(seq) != WarpDecision::Accept {
                    return;
                }
                let _ = self.injector.warp_absolute(x_px, y_px);
            }
            DatagramFrame::Scroll { dx, dy, .. } => {
                if !self.entry_warp.allows_input() {
                    return;
                }
                let _ = self.injector.scroll(dx, dy);
            }
            DatagramFrame::Ping { seq, sent_at_us } => {
                let _ = self
                    .session
                    .send_datagram(&DatagramFrame::Pong { seq, sent_at_us });
            }
            DatagramFrame::Pong { .. } => {}
        }
    }

    #[allow(clippy::too_many_lines)]
    async fn handle_incoming_control(&mut self, msg: ControlMessage) {
        let now_ms = self.now_ms();
        let remote_id = self.remote_device.id.clone();
        match msg {
            ControlMessage::Heartbeat { sent_at_ms } => {
                self.dispatch_engine(EngineInput::HeartbeatReceived {
                    device: remote_id,
                    now_ms,
                });
                let _ = self.enqueue_control(ControlMessage::HeartbeatAck { sent_at_ms });
            }
            ControlMessage::HeartbeatAck { sent_at_ms } => {
                if self.resume_probe.is_some_and(|(token, _)| sent_at_ms == token) {
                    self.resume_probe = None;
                }
                self.dispatch_engine(EngineInput::HeartbeatReceived {
                    device: remote_id,
                    now_ms,
                });
            }
            ControlMessage::FocusEnter {
                entry_x_px,
                entry_y_px,
                generation,
                ..
            } => {
                if self.entry_warp.observe_entry(generation as u32) == WarpDecision::Accept {
                    let _ = self.injector.warp_absolute(entry_x_px, entry_y_px);
                }
            }
            ControlMessage::FocusLeave { generation, .. } => {
                if self.entry_warp.observe_leave(generation as u32) {
                    let _ = self.injector.release_all();
                }
            }
            ControlMessage::ReleaseAllInputs => {
                let _ = self.injector.release_all();
            }
            ControlMessage::Key { code, state } => {
                if self.entry_warp.allows_input() {
                    let _ = self.injector.key(code, state);
                }
            }
            ControlMessage::MouseButton { button, state } => {
                if self.entry_warp.allows_input() {
                    let _ = self.injector.mouse_button(button, state);
                }
            }
            ControlMessage::MouseButtonAt {
                button,
                state,
                x_px,
                y_px,
                generation,
            } => {
                if !x_px.is_finite() || !y_px.is_finite() {
                    return;
                }
                let seq = generation as u32;
                let was_behind_active = self.entry_warp.active_gen_is_newer_than(seq);
                let allowed = match self.entry_warp.observe_entry(seq) {
                    WarpDecision::Accept => true,
                    WarpDecision::Duplicate | WarpDecision::Stale => {
                        self.entry_warp.is_live_after_completed(seq)
                    }
                };
                if !allowed {
                    return;
                }
                let restore_cursor = (was_behind_active && state == unbezel_proto::ButtonState::Up)
                    .then(|| self.injector.cursor_position());
                let _ = self.injector.mouse_button_at(x_px, y_px, button, state);
                if let Some((rx, ry)) = restore_cursor
                    && self.injector.held_buttons().is_empty()
                {
                    let _ = self.injector.warp_absolute(rx, ry);
                }
            }
            ControlMessage::ForegroundAppChanged { device, app_name } => {
                self.dispatch_engine(EngineInput::SetForegroundApp { device, app_name });
            }
            ControlMessage::ClipboardOffer(offer) => {
                self.last_clipboard_offer = Some(offer.clone());
                let _ = self.clipboard.advertise_remote_lazy(&offer);
                let _ = self
                    .notify_tx
                    .send(RuntimeNotification::ClipboardOfferReceived(offer.clone()));
                self.dispatch_engine(EngineInput::RemoteClipboardOffer(offer));
            }
            ControlMessage::ClipboardFetchRequest {
                offer_id,
                mime_type,
            } => {
                self.serve_clipboard_fetch(offer_id, mime_type);
            }
            ControlMessage::ShelfPark(item) => {
                self.shelf_count = self.shelf_count.saturating_add(1);
                let _ = self
                    .edge_catcher
                    .set_active_edge(Some(item.origin_edge.opposite()), self.shelf_count);
                let _ = self.notify_tx.send(RuntimeNotification::ShelfParked(item));
            }
            ControlMessage::ShelfTake { payload_id, .. } => {
                self.serve_shelf_take(payload_id);
            }
            ControlMessage::AgentCaptureRequest(req) => {
                self.serve_agent_capture(*req);
            }
            ControlMessage::AgentCaptureError { request_id, error } => {
                if let Some(entry) = self.pending_captures.remove(&request_id) {
                    let _ = entry.reply.send(Err(error));
                }
            }
            ControlMessage::AgentActionRequest { request_id, action } => {
                self.serve_agent_action(request_id, *action);
            }
            ControlMessage::AgentActionResponse(resp) => {
                if let Some(entry) = self.pending_actions.remove(&resp.request_id) {
                    let _ = entry.reply.send(Ok(*resp));
                }
            }
            ControlMessage::AgentStateRequest { request_id } => {
                let snapshot = self.build_local_state_snapshot();
                let _ = self.enqueue_control(ControlMessage::AgentStateResponse {
                    request_id,
                    snapshot: Box::new(snapshot),
                });
            }
            ControlMessage::AgentStateResponse {
                request_id,
                snapshot,
            } => {
                if let Some(entry) = self.pending_states.remove(&request_id) {
                    let _ = entry.reply.send(Ok(*snapshot));
                }
            }
            ControlMessage::CapabilitiesRequest { request_id } => {
                let mut policy = self.config.permission_policy.clone();
                if self.is_agent_allowed() {
                    policy.screenshot = true;
                    policy.input = true;
                    policy.file_read = true;
                }
                let shell_support = self.injector.custom_command_support();
                let mut report = build_local_capability_report_with_shell(
                    &self.local_device,
                    &self.config.local_fingerprint,
                    &policy,
                    &shell_support,
                );
                crate::shell::describe_file_scope(&mut report, &self.config.inbox_dir);
                let _ = self.enqueue_control(ControlMessage::CapabilitiesResponse {
                    request_id,
                    report: Box::new(report),
                });
            }
            ControlMessage::CapabilitiesResponse { request_id, report } => {
                if let Some(entry) = self.pending_caps.remove(&request_id) {
                    let _ = entry.reply.send(Ok(*report));
                }
            }
            ControlMessage::RemoteCommandExec(req) => {
                spawn_serve_remote_command(
                    self.session.clone(),
                    self.local_device.clone(),
                    &self.config.permission_policy,
                    *req,
                    Arc::clone(&self.active_cmd_cancels),
                    Some(Arc::clone(&self.injector)),
                );
            }
            ControlMessage::RemoteCommandCancel { request_id } => {
                if let Ok(guard) = self.active_cmd_cancels.lock()
                    && let Some(cancel_tx) = guard.get(&request_id)
                {
                    let _ = cancel_tx.send(true);
                }
            }
            ControlMessage::RemoteCommandDone(result) => {
                if let Some(entry) = self.pending_cmds.remove(&result.request_id) {
                    let _ = entry.reply.send(Ok(*result));
                }
            }
            ControlMessage::FileWritePrepare(req) => {
                let resp = evaluate_file_write_prepare(
                    &self.config.permission_policy,
                    &self.config.inbox_dir,
                    &req,
                )
                .await;
                let _ = self.enqueue_control(ControlMessage::FileOpResp(Box::new(resp)));
            }
            ControlMessage::FileReadReq(req) => {
                spawn_serve_file_read(
                    self.session.clone(),
                    self.config.permission_policy.clone(),
                    self.config.inbox_dir.clone(),
                    *req,
                    None,
                );
            }
            ControlMessage::FileOpResp(resp) => {
                if let Some(entry) = self.pending_file_prepares.remove(&resp.request_id) {
                    if !resp.ok {
                        self.pending_file_pushes.remove(&resp.request_id);
                    }
                    let _ = entry.reply.send(Ok(*resp));
                } else if let Some(entry) = self.pending_file_pushes.remove(&resp.request_id) {
                    let _ = entry.reply.send(Ok(*resp));
                } else if let Some(entry) = self.pending_file_pulls.remove(&resp.request_id) {
                    let _ = entry.reply.send(Ok(*resp));
                }
            }
            ControlMessage::ModifierSync { mask } => {
                let held = self.injector.held_keys();
                for code in held {
                    if code.is_modifier() && !is_modifier_in_mask(code, mask) {
                        let _ = self.injector.key(code, KeyState::Up);
                    }
                }
            }
            ControlMessage::DisplayMetricsUpdated(display) => {
                if self.engine.update_device_display(&remote_id, display).is_ok() {
                    self.remote_device.display = display;
                }
            }
            ControlMessage::TableSyncRequest { circle_id } if circle_id == ENTRY_WARP_CAP_PROBE => {
                self.peer_supports_gen_entry_warp = true;
            }
            msg @ (ControlMessage::MobileTable(_)
            | ControlMessage::TableSyncRequest { .. }
            | ControlMessage::TableSyncSnapshot { .. }
            | ControlMessage::TableItemPublished(_)
            | ControlMessage::TableItemRemoved { .. }
            | ControlMessage::TableMetadata(_)
            | ControlMessage::TableItemTake { .. }) => { if self.is_mobile(){self.table_message(msg);} }
            ControlMessage::StreamOffer { session_id, .. } => {
                let reason = if !self.config.allow_agent || !self.config.permission_policy.screenshot {
                    "user_denied: remote screen viewing is disabled on this peer".to_owned()
                } else {
                    "unsupported: USP live streaming requires DeskHubRuntime".to_owned()
                };
                let _ = self.enqueue_control(ControlMessage::StreamRejected { session_id, reason });
            }
            ControlMessage::WakeDisplay(req) => {
                let request_id = req.request_id;
                if matches!(
                    self.local_device.platform,
                    unbezel_proto::Platform::Android | unbezel_proto::Platform::Ios
                ) {
                    let _ = self.enqueue_control(ControlMessage::WakeDisplayResult(Box::new(
                        unbezel_proto::WakeDisplayResult {
                            request_id,
                            awake: false,
                            screen_locked: false,
                            error: Some(
                                "platform_unsupported: 移动设备息屏时不支持远程唤醒".to_owned(),
                            ),
                        },
                    )));
                    return;
                }
                let allowed = !self.session.table_only()
                    && (self.session.personal_link().is_some()
                        || (self.is_agent_allowed()
                            && (self.config.permission_policy.screenshot
                                || self.config.permission_policy.input)));
                if !allowed {
                    let _ = self.enqueue_control(ControlMessage::WakeDisplayResult(Box::new(
                        unbezel_proto::WakeDisplayResult {
                            request_id,
                            awake: false,
                            screen_locked: false,
                            error: Some(
                                "user_denied: 远端控制或屏幕访问权限未开启".to_owned(),
                            ),
                        },
                    )));
                    return;
                }
                let tx = self.control.clone();
                tokio::spawn(async move {
                    let res = tokio::task::spawn_blocking(|| {
                        unbezel_platform::wake_display_and_wait(Duration::from_millis(1500))?;
                        Ok(unbezel_platform::local_screen_state())
                    })
                    .await
                    .unwrap_or_else(|e| Err(format!("wake_display task failed: {e}")));
                    let ack = match res {
                        Ok(screen_state) => unbezel_proto::WakeDisplayResult {
                            request_id,
                            awake: !screen_state.display_asleep,
                            screen_locked: screen_state.screen_locked,
                            error: None,
                        },
                        Err(err) => unbezel_proto::WakeDisplayResult {
                            request_id,
                            awake: false,
                            screen_locked: false,
                            error: Some(err),
                        },
                    };
                    let _ = tx.try_send(ControlMessage::WakeDisplayResult(Box::new(ack)));
                });
            }
            ControlMessage::WakeDisplayResult(result) => {
                self.dispatch_engine(EngineInput::WakeDisplayResult {
                    device: remote_id,
                    result: *result,
                    now_ms,
                });
            }
            ControlMessage::DisplayProfileRequest(req) => {
                let _ = self.enqueue_control(ControlMessage::DisplayProfileAck(Box::new(
                    unbezel_proto::DisplayProfileAck {
                        request_id: req.request_id,
                        display_index: req.display_index,
                        applied: false,
                        restored: req.restore,
                        actual_width: self.local_device.display.pixel_width,
                        actual_height: self.local_device.display.pixel_height,
                        actual_scale_factor: self.local_device.display.scale_factor,
                        error: Some(
                            "platform_unsupported: adaptive display profile requires DeskHubRuntime"
                                .to_owned(),
                        ),
                    },
                )));
            }
            ControlMessage::PrivacyCurtainRequest(_) => {
                let _ = self.enqueue_control(ControlMessage::PrivacyCurtainState(Box::new(
                    unbezel_proto::PrivacyCurtainState {
                        curtain_active: false,
                        lock_on_disconnect_armed: false,
                        locally_dismissed: false,
                        supported: false,
                        error: Some(
                            "platform_unsupported: privacy curtain requires DeskHubRuntime"
                                .to_owned(),
                        ),
                    },
                )));
            }
            ControlMessage::Hello { .. }
            | ControlMessage::ShelfClear
            | ControlMessage::StreamRouteUpdate(_)
            | ControlMessage::TaskRequest { .. }
            | ControlMessage::TaskResponse { .. }
            | ControlMessage::RemoteCommandOutput { .. }
            | ControlMessage::ControlBusy { .. }
            | ControlMessage::ScreenActive(_)
            | ControlMessage::DesktopMonitors(..)
            | ControlMessage::StreamAccept { .. }
            | ControlMessage::StreamStop { .. }
            | ControlMessage::StreamRejected { .. }
            | ControlMessage::ControlLeaseChanged(_)
            | ControlMessage::AppUpdateStatus(_)
            | ControlMessage::AppUpdateQuery
            | ControlMessage::AppUpdateTrigger(_)
            | ControlMessage::CircleInviteOffer(_)
            | ControlMessage::CircleInviteReply(_)
            | ControlMessage::DiagnosticsRequest { .. }
            | ControlMessage::DiagnosticsResponse(_)
            | ControlMessage::SpaceSync(_)
            | ControlMessage::DeskLayoutSync(_)
            | ControlMessage::ClipboardInline(_)
            | ControlMessage::UiTreeRequest(_)
            | ControlMessage::UiTreeResponse(_)
            | ControlMessage::WanP2pSignal(_)
            | ControlMessage::DisplayProfileAck(_)
            | ControlMessage::PrivacyCurtainState(_)
            | ControlMessage::PortalLayoutSync(_)
            | ControlMessage::DeviceNotification(_)
            | ControlMessage::FileDrag(_)
            | ControlMessage::DeviceNotificationDismiss(_)
            | ControlMessage::InputText { .. }
            | ControlMessage::InputFeedback { .. }
            | ControlMessage::WakeOnLanRequest(_)
            | ControlMessage::WakeOnLanResult(_) => {}
        }
    }

    #[allow(clippy::too_many_lines)]
    fn handle_received_bulk(&mut self, bulk: ReceivedBulkPayload) {
        match bulk {
            ReceivedBulkPayload::Clipboard {
                offer_id,
                mime_type,
                bytes,
                blake3_hex,
                elapsed,
            } => {
                if let Err(e) = self.clipboard.write_local_bytes(&mime_type, &bytes) {
                    let _ = self.notify_tx.send(RuntimeNotification::Warning(format!(
                        "write clipboard failed: {e}"
                    )));
                }
                if let Ok(Some(meta)) = self.clipboard.read_local_meta() {
                    self.last_clipboard_seq = meta.sequence;
                }
                let _ = self
                    .notify_tx
                    .send(RuntimeNotification::ClipboardMaterialized {
                        offer_id,
                        mime_type,
                        bytes_len: bytes.len(),
                        blake3_hex,
                        elapsed,
                    });
            }
            ReceivedBulkPayload::ShelfFile {
                payload_id,
                relative_path,
                saved_path,
                bytes_transferred,
                blake3_hex,
                elapsed,
            } => {
                self.table_received(payload_id, &saved_path);
                self.shelf_count = self.shelf_count.saturating_sub(1);
                let _ = self.edge_catcher.set_active_edge(None, self.shelf_count);
                let _ = self
                    .notify_tx
                    .send(RuntimeNotification::ShelfFileReceived {
                        payload_id,
                        relative_path,
                        saved_path,
                        bytes_transferred,
                        blake3_hex,
                        elapsed,
                    });
            }
            ReceivedBulkPayload::Screenshot {
                request_id,
                width,
                height,
                logical_width,
                logical_height,
                scale_factor_bits,
                mime_type,
                bytes,
                ..
            } => {
                if let Some(entry) = self.pending_captures.remove(&request_id) {
                    let _ = entry.reply.send(Ok(CapturedScreen {
                        request_id,
                        width,
                        height,
                        logical_width,
                        logical_height,
                        scale_factor: f32::from_bits(scale_factor_bits),
                        mime_type,
                        bytes,
                    }));
                }
            }
            ReceivedBulkPayload::DirectFile {
                request_id,
                target_path,
                overwrite,
                is_pull_reply,
                staged_path,
                bytes_transferred,
                blake3_hex,
                ..
            } => {
                if is_pull_reply {
                    if let Some(PendingSessionPull {
                        local_path: local_dest,
                        overwrite: ov,
                        reply: tx,
                        ..
                    }) = self.pending_file_pulls.remove(&request_id)
                    {
                        tokio::spawn(async move {
                            match commit_staged_file(&staged_path, &local_dest, ov).await {
                                Ok(()) => {
                                    let _ = tx.send(Ok(FileOpResponse {
                                        request_id,
                                        ok: true,
                                        path: local_dest.display().to_string(),
                                        bytes_len: bytes_transferred,
                                        blake3_hex: Some(blake3_hex),
                                        denial_reason: None,
                                        error: None,
                                    }));
                                }
                                Err((reason, err)) => {
                                    let _ = tx.send(Ok(FileOpResponse {
                                        request_id,
                                        ok: false,
                                        path: local_dest.display().to_string(),
                                        bytes_len: 0,
                                        blake3_hex: None,
                                        denial_reason: Some(reason),
                                        error: Some(err),
                                    }));
                                }
                            }
                        });
                    } else {
                        let _ = std::fs::remove_file(&staged_path);
                    }
                } else {
                    spawn_commit_incoming_file_push(
                        self.session.clone(),
                        self.config.permission_policy.clone(),
                        self.config.inbox_dir.clone(),
                        request_id,
                        target_path,
                        overwrite,
                        staged_path,
                        bytes_transferred,
                        blake3_hex,
                    );
                }
            }
        }
    }

    fn is_agent_allowed(&self) -> bool {
        self.config
            .allow_agent_flag
            .as_ref()
            .map_or(self.config.allow_agent, |flag| flag.load(Ordering::Acquire))
    }

    fn build_local_state_snapshot(&self) -> AgentStateSnapshot {
        let (cursor_x_px, cursor_y_px) = self.injector.cursor_position();
        AgentStateSnapshot {
            device: self.local_device.clone(),
            focus: self.engine.focus().clone(),
            cursor_x_px,
            cursor_y_px,
            held_keys: self.injector.held_keys(),
            held_buttons: self.injector.held_buttons(),
            agent_enabled: self.is_agent_allowed(),
            last_clipboard_offer: self.last_clipboard_offer.clone(),
            shelf_count: self.shelf_count,
        }
    }

    fn serve_agent_capture(&self, req: ScreenCaptureRequest) {
        let request_id = req.request_id;
        if !self.is_agent_allowed() {
            let _ = self.enqueue_control(ControlMessage::AgentCaptureError {
                request_id,
                error: "remote agent control is disabled on this peer (restart with --allow-agent)"
                    .to_owned(),
            });
            return;
        }
        let capture = Arc::clone(&self.screen_capture);
        let session = self.session.clone();
        let control = self.control.clone();
        let notify = self.notify_tx.clone();
        let allow_flag = self.config.allow_agent_flag.clone();
        tokio::spawn(async move {
            if allow_flag
                .as_ref()
                .is_some_and(|f| !f.load(Ordering::Acquire))
            {
                let _ = control.try_send(ControlMessage::AgentCaptureError {
                    request_id,
                    error: "remote agent control was disabled".to_owned(),
                });
                return;
            }
            let result = tokio::task::spawn_blocking(move || capture.capture_screen(&req))
                .await
                .map_err(|e| format!("screen capture task panicked: {e}"))
                .and_then(|r| r.map_err(|e| e.to_string()));
            if allow_flag
                .as_ref()
                .is_some_and(|f| !f.load(Ordering::Acquire))
            {
                let _ = control.try_send(ControlMessage::AgentCaptureError {
                    request_id,
                    error: "remote agent control was disabled before screenshot release"
                        .to_owned(),
                });
                return;
            }
            match result {
                Ok(captured) => {
                    if let Err(e) = session.send_screenshot_bulk(&captured).await {
                        let _ = notify.send(RuntimeNotification::Warning(format!(
                            "send screenshot bulk failed: {e}"
                        )));
                        let _ = control.try_send(ControlMessage::AgentCaptureError {
                            request_id,
                            error: e.to_string(),
                        });
                    }
                }
                Err(error) => {
                    let _ = control.try_send(ControlMessage::AgentCaptureError {
                        request_id,
                        error,
                    });
                }
            }
        });
    }

    fn serve_agent_action(&mut self, request_id: u64, action: AgentAction) {
        if !self.is_agent_allowed() {
            let _ = self.enqueue_control(ControlMessage::AgentActionResponse(Box::new(
                AgentActionResponse {
                    request_id,
                    ok: false,
                    error: Some(
                        "remote agent control is disabled on this peer (restart with --allow-agent)"
                            .to_owned(),
                    ),
                    clipboard_bytes: None,
                },
            )));
            return;
        }
        self.agent_lease_until = Some(Instant::now() + Duration::from_secs(5));
        let injector = Arc::clone(&self.injector);
        let clipboard = Arc::clone(&self.clipboard);
        let control = self.control.clone();
        let allow_flag = self.config.allow_agent_flag.clone();
        tokio::spawn(async move {
            if allow_flag
                .as_ref()
                .is_some_and(|f| !f.load(Ordering::Acquire))
            {
                let _ = control.try_send(ControlMessage::AgentActionResponse(Box::new(
                    AgentActionResponse {
                        request_id,
                        ok: false,
                        error: Some("remote agent control was disabled".to_owned()),
                        clipboard_bytes: None,
                    },
                )));
                return;
            }
            let resp = execute_agent_action(request_id, action, injector, clipboard).await;
            let _ = control.try_send(ControlMessage::AgentActionResponse(Box::new(resp)));
        });
    }

    fn handle_heartbeat_tick(&mut self) -> Result<(), String> {
        if self.is_mobile() {
            // While waiting for the user on desktop to approve an untrusted inbound pairing
            // request (PENDING_INBOUND_TTL_MS = 60s), desktop holds the session outside the
            // control loop and does not answer Heartbeats yet. Use a 60s grace window until
            // the first remote frame arrives, then enforce the tight 8s liveness threshold.
            let idle_limit = if self.has_received_remote_activity {
                Duration::from_secs(8)
            } else {
                Duration::from_secs(60)
            };
            let probe_timed_out = self.has_received_remote_activity
                && self
                    .resume_probe
                    .is_some_and(|(_, start)| start.elapsed() > Duration::from_secs(3));
            if probe_timed_out || self.last_remote_activity.elapsed() > idle_limit {
                return Err("电脑未响应，等待重新发现".into());
            }
        }
        let now_ms = self.now_ms();
        let now = Instant::now();
        self.enqueue_control(ControlMessage::Heartbeat { sent_at_ms: now_ms })
            .map_err(|e| format!("heartbeat send failed: {e}"))?;
        if self.engine.focus().is_remote() {
            let mask = self.engine.remote_modifier_mask();
            let _ = self.enqueue_control(ControlMessage::ModifierSync { mask });
        }

        self.sweep_expired_pending_rpcs(now);

        // Receiver-side dead-man's switch for local held synthetic inputs.
        let has_held =
            !self.injector.held_keys().is_empty() || !self.injector.held_buttons().is_empty();
        if has_held && self.agent_lease_until.is_none_or(|until| now >= until) {
            let timeout_dur = Duration::from_millis(self.config.engine_config.heartbeat_timeout_ms);
            if now.saturating_duration_since(self.last_remote_activity) > timeout_dur {
                self.entry_warp.retire_active();
                let _ = self.injector.release_all();
                let _ = self.notify_tx.send(RuntimeNotification::Warning(
                    "remote peer went silent while local inputs were held; released all synthetic inputs"
                        .to_owned(),
                ));
            }
        }

        self.dispatch_engine(EngineInput::Tick { now_ms });
        Ok(())
    }

    fn sweep_expired_pending_rpcs(&mut self, now: Instant) {
        sweep_expired_session_map(&mut self.pending_captures, now, "remote capture");
        sweep_expired_session_map(&mut self.pending_actions, now, "remote action");
        sweep_expired_session_map(&mut self.pending_states, now, "remote state");
        sweep_expired_session_map(&mut self.pending_caps, now, "remote capabilities");
        sweep_expired_session_map(&mut self.pending_cmds, now, "remote command");
        sweep_expired_session_map(&mut self.pending_file_prepares, now, "file prepare");
        sweep_expired_session_map(&mut self.pending_file_pushes, now, "file push");

        let expired_pulls: Vec<u64> = self
            .pending_file_pulls
            .iter()
            .filter_map(|(k, entry)| (entry.deadline <= now).then_some(*k))
            .collect();
        for id in expired_pulls {
            if let Some(entry) = self.pending_file_pulls.remove(&id) {
                let _ = entry
                    .reply
                    .send(Err("file pull request timed out (TTL expired)".to_owned()));
            }
        }
    }

    fn poll_and_publish_clipboard(&mut self, force: bool) {
        if let Ok(Some(meta)) = self.clipboard.read_local_meta()
            && (force || meta.sequence != self.last_clipboard_seq)
        {
            self.last_clipboard_seq = meta.sequence;
            self.dispatch_engine(EngineInput::LocalClipboardChanged {
                mime_types: meta.mime_types,
                total_bytes: meta.total_bytes,
            });
        }
    }

    async fn stage_and_park_files(&mut self, edge: Edge, paths: Vec<PathBuf>, now_ms: u64) {
        let mut entries = Vec::new();
        let mut staged = Vec::new();

        for path in paths {
            let Ok(meta) = tokio::fs::metadata(&path).await else {
                continue;
            };
            if meta.is_dir() {
                continue;
            }
            let rel_name = path
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("file.bin")
                .to_owned();
            entries.push(FileEntry {
                relative_path: rel_name.clone(),
                size_bytes: meta.len(),
                is_dir: false,
            });
            staged.push((rel_name, path));
        }

        if entries.is_empty() {
            return;
        }

        self.engine.handle_into(
            EngineInput::EdgeShelfDrop {
                edge,
                entries,
                now_ms,
            },
            &mut self.effects_buf,
        );

        let emitted: Vec<EngineEffect> = std::mem::take(&mut self.effects_buf);
        for effect in emitted {
            if let EngineEffect::BroadcastControl {
                message: ControlMessage::ShelfPark(ref item),
            } = effect
            {
                if self.staged_files.len() >= 32
                    && let Some(oldest) = self.staged_files.keys().min().copied()
                {
                    self.staged_files.remove(&oldest);
                }
                self.staged_files.insert(item.offer.id, staged.clone());
            }
            self.execute_effect(effect);
        }
    }

    fn serve_clipboard_fetch(&self, offer_id: PayloadId, mime_type: String) {
        let clipboard = Arc::clone(&self.clipboard);
        let session = self.session.clone();
        let notify = self.notify_tx.clone();
        tokio::spawn(async move {
            let bytes = match tokio::task::spawn_blocking(move || {
                clipboard.read_local_bytes(&mime_type).map(|b| (mime_type, b))
            })
            .await
            {
                Ok(Ok(pair)) => pair,
                Ok(Err(e)) => {
                    let _ = notify.send(RuntimeNotification::Warning(format!(
                        "read local clipboard failed: {e}"
                    )));
                    return;
                }
                Err(e) => {
                    let _ = notify.send(RuntimeNotification::Warning(format!(
                        "clipboard worker join failed: {e}"
                    )));
                    return;
                }
            };
            if let Err(e) = session
                .send_clipboard_bulk(offer_id, bytes.0, &bytes.1)
                .await
            {
                let _ = notify.send(RuntimeNotification::Warning(format!(
                    "clipboard bulk send failed: {e}"
                )));
            }
        });
    }

    fn serve_shelf_take(&mut self, payload_id: PayloadId) {
        let Some(files) = self.staged_files.get(&payload_id).cloned() else {
            return;
        };
        {
            let mut active = self.active_shelf_sends.lock().expect("active shelf lock");
            if !active.insert(payload_id) {
                return;
            }
        }
        let active_sends = Arc::clone(&self.active_shelf_sends);
        let session = self.session.clone();
        let notify = self.notify_tx.clone();
        tokio::spawn(async move {
            for (rel_path, src_path) in files {
                if let Err(e) = session
                    .send_shelf_file_bulk(payload_id, rel_path, &src_path)
                    .await
                {
                    let _ = notify.send(RuntimeNotification::Warning(format!(
                        "shelf file send failed: {e}"
                    )));
                }
            }
            active_sends
                .lock()
                .expect("active shelf lock")
                .remove(&payload_id);
        });
    }

    fn enqueue_control(&self, msg: ControlMessage) -> Result<(), String> {
        if let Err(reason) = self.control.try_send(msg) {
            if self.control.mark_disconnect_signaled() {
                let _ = self.ctrl_err_tx.send(reason.clone());
            }
            self.session.close(&reason);
            return Err(reason);
        }
        Ok(())
    }

    fn dispatch_engine(&mut self, input: EngineInput) {
        self.engine.handle_into(input, &mut self.effects_buf);
        let emitted: Vec<EngineEffect> = std::mem::take(&mut self.effects_buf);
        for effect in emitted {
            self.execute_effect(effect);
        }
    }

    fn execute_effect(&self, effect: EngineEffect) {
        match effect {
            EngineEffect::CaptureLocalInput { lock_cursor } => {
                let _ = self.capture.set_capture_locked(lock_cursor);
            }
            EngineEffect::SetKeyboardPassthrough { enabled } => {
                let _ = self.capture.set_keyboard_passthrough(enabled);
            }
            EngineEffect::ReleaseLocalInput {
                warp_x_px,
                warp_y_px,
            } => {
                let _ = self.capture.release_and_warp(warp_x_px, warp_y_px);
            }
            EngineEffect::SendDatagram { frame, .. } => {
                // Only emit companion Lane-1 PointerWarp to peers that advertised generation-aware
                // deduplication; legacy v3 peers rely solely on Lane-2 FocusEnter.
                if matches!(frame, DatagramFrame::PointerWarp { .. })
                    && !self.peer_supports_gen_entry_warp
                {
                    return;
                }
                let _ = self.session.send_datagram(&frame);
            }
            EngineEffect::SendControl { message, .. }
            | EngineEffect::BroadcastControl { message } => {
                let _ = self.enqueue_control(message);
            }
            EngineEffect::FocusChanged(state) => {
                let _ = self
                    .notify_tx
                    .send(RuntimeNotification::FocusChanged(state));
            }
            EngineEffect::EdgeApproach { .. }
            | EngineEffect::SlideFocusEntered { .. }
            | EngineEffect::SlideFocusExited { .. }
            | EngineEffect::SlideReturnStripOffered { .. }
            | EngineEffect::ViewModeHandoff { .. }
            | EngineEffect::RequestDisplayWake { .. } => {}
            EngineEffect::FetchClipboardPayload {
                offer_id,
                mime_type,
                ..
            } => {
                let _ = self.enqueue_control(ControlMessage::ClipboardFetchRequest {
                    offer_id,
                    mime_type,
                });
            }
            EngineEffect::ShelfUpdated { count } => {
                let edge = if count > 0 {
                    Some(self.config.remote_side)
                } else {
                    None
                };
                let _ = self.edge_catcher.set_active_edge(edge, count);
            }
            EngineEffect::DiagnosticWarning(msg) => {
                let _ = self.notify_tx.send(RuntimeNotification::Warning(msg));
            }
        }
    }

    fn cleanup_on_disconnect(&mut self, reason: &str) {
        for (_, entry) in self.pending_captures.drain() {
            let _ = entry.reply.send(Err(format!("peer disconnected: {reason}")));
        }
        for (_, entry) in self.pending_actions.drain() {
            let _ = entry.reply.send(Err(format!("peer disconnected: {reason}")));
        }
        for (_, entry) in self.pending_states.drain() {
            let _ = entry.reply.send(Err(format!("peer disconnected: {reason}")));
        }
        for (_, entry) in self.pending_caps.drain() {
            let _ = entry.reply.send(Err(format!("peer disconnected: {reason}")));
        }
        for (req_id, entry) in self.pending_cmds.drain() {
            let _ = entry.reply.send(Ok(RemoteCommandResult {
                request_id: req_id,
                target_device: self.remote_device.id.to_string(),
                transport: "native_quic".to_owned(),
                execution_account: "unknown".to_owned(),
                outcome: CommandOutcome::DisconnectedUnknown,
                exit_code: None,
                stdout: String::new(),
                stderr: String::new(),
                duration_ms: 0,
                denial_reason: Some(DenialReason::DeviceOffline),
                error: Some(format!(
                    "peer disconnected mid-command ({reason}); remote outcome unknown (not retried)"
                )),
            }));
        }
        for (_, entry) in self.pending_file_prepares.drain() {
            let _ = entry.reply.send(Err(format!("peer disconnected: {reason}")));
        }
        for (_, entry) in self.pending_file_pushes.drain() {
            let _ = entry.reply.send(Err(format!("peer disconnected: {reason}")));
        }
        for (_, entry) in self.pending_file_pulls.drain() {
            let _ = entry.reply.send(Err(format!("peer disconnected: {reason}")));
        }
        self.agent_lease_until = None;
        let _ = self.injector.release_all();
        let now_ms = self.now_ms();
        let remote_id = self.remote_device.id.clone();
        self.dispatch_engine(EngineInput::PeerDisconnected {
            device: remote_id,
            now_ms,
        });
        let _ = self.capture.set_capture_locked(false);
        let _ = self
            .notify_tx
            .send(RuntimeNotification::Disconnected(reason.to_owned()));
    }

    fn now_ms(&self) -> u64 {
        self.origin.elapsed().as_millis() as u64
    }
}

fn sweep_expired_session_map<T>(
    map: &mut HashMap<u64, PendingSessionRpc<T>>,
    now: Instant,
    label: &str,
) {
    let expired: Vec<u64> = map
        .iter()
        .filter_map(|(k, entry)| (entry.deadline <= now).then_some(*k))
        .collect();
    for id in expired {
        if let Some(entry) = map.remove(&id) {
            let _ = entry
                .reply
                .send(Err(format!("{label} request timed out (TTL expired)")));
        }
    }
}

fn spawn_bulk_receiver(
    meters: crate::table_drop::TableDrops,
    session: PeerSession,
    inbox_dir: PathBuf,
    tx: mpsc::UnboundedSender<ReceivedBulkPayload>,
    notify_tx: mpsc::UnboundedSender<RuntimeNotification>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        const MAX_CONCURRENT_BULK_STREAMS: usize = 8;
        let sem = Arc::new(tokio::sync::Semaphore::new(MAX_CONCURRENT_BULK_STREAMS));
        let mut in_flight = tokio::task::JoinSet::new();
        loop {
            while in_flight.try_join_next().is_some() {}
            let Ok(permit) = Arc::clone(&sem).acquire_owned().await else {
                break;
            };
            match session.accept_bulk_stream_handle().await {
                Ok(stream) => {
                    let dir = inbox_dir.clone();
                    let payload_tx = tx.clone();
                    let warn_tx = notify_tx.clone();
                    let meters = meters.clone();
                    in_flight.spawn(async move {
                        let _permit = permit;
                        let mut active = None;
                        let received=stream.receive_with_shelf_dir(&dir, |id,_| {
                            active=meters.meter(id);
                            if let Some(m)=&active {m.started.get_or_init(Instant::now);}
                            Ok(unbezel_transport::bulk::ShelfDestination {
                                directory: active.as_ref().map(|_| dir.join(format!("Table-{}",id.0))),
                                received: active.as_ref().map(|m|m.bytes.clone())
                            })
                        }).await;
                        if received.is_err() && let Some(m)=active {m.failed.store(true,Ordering::Release);}
                        match received {
                            Ok(payload) => {
                                let _ = payload_tx.send(payload);
                            }
                            Err(e) if e.is_connection_closed() => {}
                            Err(e) => {
                                let _ = warn_tx.send(RuntimeNotification::Warning(format!(
                                    "bulk receive failed: {e}"
                                )));
                            }
                        }
                    });
                }
                Err(e) if e.is_connection_closed() => break,
                Err(e) => {
                    drop(permit);
                    if notify_tx
                        .send(RuntimeNotification::Warning(format!(
                            "bulk receive failed: {e}"
                        )))
                        .is_err()
                    {
                        break;
                    }
                }
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use std::net::{Ipv4Addr, SocketAddr};

    use unbezel_platform::MockPlatform;
    use unbezel_proto::{DeviceCapabilities, DeviceId, DeviceRole, DisplaySpec, Platform};
    use unbezel_transport::{NodeIdentity, QuicConfig, QuicNode, TrustStore};

    use super::*;

    async fn live_input_pair() -> (QuicNode, QuicNode, MockPlatform, LivePeerHandle, PeerSession) {
        let local_dev = DeviceInfo::new(
            DeviceId::new("sess-local"),
            "sess-local",
            Platform::MacOs,
            DeviceRole::Control,
            DisplaySpec::from_diagonal_inches(2560, 1440, 27.0, 2.0),
            DeviceCapabilities::desktop_full(),
        );
        let remote_dev = DeviceInfo::new(
            DeviceId::new("sess-remote"),
            "sess-remote",
            Platform::Windows,
            DeviceRole::Control,
            DisplaySpec::from_diagonal_inches(2560, 1440, 27.0, 1.0),
            DeviceCapabilities::desktop_full(),
        );

        let local_node = QuicNode::bind(
            SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
            local_dev.clone(),
            NodeIdentity::generate("sess-local").unwrap(),
            TrustStore::allow_pairing_tofu(),
            QuicConfig::default(),
        )
        .unwrap();
        let addr = local_node.local_addr().unwrap();
        let remote_node = QuicNode::bind(
            SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
            remote_dev,
            NodeIdentity::generate("sess-remote").unwrap(),
            TrustStore::allow_pairing_tofu(),
            QuicConfig::default(),
        )
        .unwrap();

        let (ls, rs) = tokio::join!(local_node.accept(), remote_node.connect(addr));
        let (mock, bundle) = MockPlatform::create();
        let mut cfg = RuntimeConfig::new(Edge::Right, std::env::temp_dir());
        cfg.poll_local_clipboard = false;
        let handle = LivePeerRuntime::spawn(local_dev, ls.unwrap().unwrap(), bundle, cfg).unwrap();

        (local_node, remote_node, mock, handle, rs.unwrap())
    }

    #[tokio::test]
    async fn live_peer_input_requires_reentry_after_leave() {
        use unbezel_platform::mock::InjectedAction;
        use unbezel_proto::{ButtonState, MouseButton};

        let (_local, _remote, mock, handle, rs) = live_input_pair().await;
        let target = rs.remote_device().id.clone();
        let enter = |generation| ControlMessage::FocusEnter {
            target: target.clone(),
            generation,
            entry_x_px: 10.0,
            entry_y_px: 20.0,
        };
        for message in [
            enter(1),
            ControlMessage::FocusLeave { target: target.clone(), generation: 2 },
            enter(1),
            ControlMessage::Key { code: KeyCode::KeyA, state: KeyState::Down },
            ControlMessage::MouseButton { button: MouseButton::Left, state: ButtonState::Down },
            enter(3),
            ControlMessage::Key { code: KeyCode::KeyZ, state: KeyState::Down },
        ] {
            rs.send_control(&message).await.unwrap();
        }
        // KeyZ is an ordered marker that the receiver consumed the whole trace.
        time::timeout(Duration::from_secs(3), async {
            while !mock.held_keys().contains(&KeyCode::KeyZ) {
                time::sleep(Duration::from_millis(5)).await;
            }
        }).await.unwrap();
        assert!(!mock.injected_actions().iter().any(|action| matches!(
            action,
            InjectedAction::Key(KeyCode::KeyA, _) | InjectedAction::MouseButton(..)
        )));
        handle.shutdown().await;
    }

    #[tokio::test]
    async fn live_peer_runtime_modifier_sync_releases_only_drifted_modifiers() {
        let (local_node, remote_node, mock, handle, rs) = live_input_pair().await;
        for code in [KeyCode::ShiftLeft, KeyCode::MetaLeft, KeyCode::KeyZ] {
            rs.send_control(&ControlMessage::Key {
                code,
                state: KeyState::Down,
            })
            .await
            .unwrap();
        }
        let mut ready = false;
        for _ in 0..50 {
            let held = mock.held_keys();
            if held.contains(&KeyCode::ShiftLeft)
                && held.contains(&KeyCode::MetaLeft)
                && held.contains(&KeyCode::KeyZ)
            {
                ready = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(ready);

        // Only ShiftLeft is genuinely held; MetaLeft drifted and must be released while KeyZ stays.
        rs.send_control(&ControlMessage::ModifierSync {
            mask: unbezel_proto::MODIFIER_SHIFT_LEFT,
        })
        .await
        .unwrap();
        let mut healed = false;
        for _ in 0..50 {
            let held = mock.held_keys();
            if held.contains(&KeyCode::ShiftLeft)
                && !held.contains(&KeyCode::MetaLeft)
                && held.contains(&KeyCode::KeyZ)
            {
                healed = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(healed, "LivePeerRuntime must heal drifted MetaLeft via ModifierSync");

        rs.close("done");
        remote_node.close("done");
        local_node.close("done");
        handle.shutdown().await;
    }

    #[tokio::test]
    async fn live_peer_runtime_denies_wake_display_without_personal_or_agent_permission() {
        let local_dev = DeviceInfo::new(
            DeviceId::new("wake-local"),
            "wake-local",
            Platform::MacOs,
            DeviceRole::Control,
            DisplaySpec::from_diagonal_inches(2560, 1440, 27.0, 2.0),
            DeviceCapabilities::desktop_full(),
        );
        let remote_dev = DeviceInfo::new(
            DeviceId::new("wake-remote"),
            "wake-remote",
            Platform::Windows,
            DeviceRole::Control,
            DisplaySpec::from_diagonal_inches(2560, 1440, 27.0, 1.0),
            DeviceCapabilities::desktop_full(),
        );

        let local_node = QuicNode::bind(
            SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
            local_dev.clone(),
            NodeIdentity::generate("wake-local").unwrap(),
            TrustStore::allow_pairing_tofu(),
            QuicConfig::default(),
        )
        .unwrap();
        let addr = local_node.local_addr().unwrap();
        let remote_node = QuicNode::bind(
            SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
            remote_dev,
            NodeIdentity::generate("wake-remote").unwrap(),
            TrustStore::allow_pairing_tofu(),
            QuicConfig::default(),
        )
        .unwrap();

        let (ls, rs) = tokio::join!(local_node.accept(), remote_node.connect(addr));
        let (_mock, bundle) = MockPlatform::create();
        let mut cfg = RuntimeConfig::new(Edge::Right, std::env::temp_dir());
        cfg.poll_local_clipboard = false;
        cfg.allow_agent = false;
        let handle = LivePeerRuntime::spawn(local_dev, ls.unwrap().unwrap(), bundle, cfg).unwrap();

        let rs = rs.unwrap();
        rs.send_control(&ControlMessage::WakeDisplay(Box::new(
            unbezel_proto::WakeDisplay {
                request_id: 77,
                reason: Some("test".to_owned()),
            },
        )))
        .await
        .unwrap();

        let mut denied = false;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        while tokio::time::Instant::now() < deadline {
            if let Ok(Ok(Some(ControlMessage::WakeDisplayResult(res)))) =
                tokio::time::timeout(Duration::from_millis(200), rs.recv_control()).await
                && res.request_id == 77
            {
                assert!(!res.awake);
                let err = res.error.unwrap_or_default();
                assert!(
                    err.contains("user_denied"),
                    "expected user_denied for unauthorized WakeDisplay, got: {err}"
                );
                denied = true;
                break;
            }
        }
        assert!(denied, "expected WakeDisplayResult denial reply");

        rs.close("done");
        remote_node.close("done");
        local_node.close("done");
        handle.shutdown().await;
    }
}
