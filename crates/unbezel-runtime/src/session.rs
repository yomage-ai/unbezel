use std::{
    collections::{HashMap, HashSet},
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use tokio::{
    sync::{mpsc, oneshot, watch},
    time::{self, MissedTickBehavior},
};
use unbezel_core::{
    Alignment, DeskEngine, EngineConfig, EngineEffect, EngineInput, PlacedDevice, SpaceLayout,
    default_alignment_for_edge,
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
    RemoteCommandResult, ScreenCaptureRequest, ShelfItem,
};
use unbezel_transport::{PeerSession, ReceivedBulkPayload, TransportError};

use crate::{
    agent_exec::execute_agent_action,
    shell::{
        build_local_capability_report, commit_staged_file, evaluate_file_write_prepare,
        spawn_commit_incoming_file_push, spawn_serve_file_read, spawn_serve_remote_command,
    },
};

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

type PendingSessionPull = (
    PathBuf,
    OverwritePolicy,
    oneshot::Sender<Result<FileOpResponse, String>>,
);

/// Live orchestrator combining `DeskEngine`, `PeerSession`, and `PlatformBundle`.
pub struct LivePeerRuntime {
    local_device: DeviceInfo,
    remote_device: DeviceInfo,
    engine: DeskEngine,
    effects_buf: Vec<EngineEffect>,
    session: PeerSession,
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
    active_shelf_sends: Arc<Mutex<HashSet<PayloadId>>>,
    next_remote_req_id: u64,
    pending_captures: HashMap<u64, oneshot::Sender<Result<CapturedScreen, String>>>,
    pending_actions: HashMap<u64, oneshot::Sender<Result<AgentActionResponse, String>>>,
    pending_states: HashMap<u64, oneshot::Sender<Result<AgentStateSnapshot, String>>>,
    pending_caps: HashMap<u64, oneshot::Sender<Result<DeviceCapabilityReport, String>>>,
    pending_cmds: HashMap<u64, oneshot::Sender<Result<RemoteCommandResult, String>>>,
    pending_file_prepares: HashMap<u64, oneshot::Sender<Result<FileOpResponse, String>>>,
    pending_file_pushes: HashMap<u64, oneshot::Sender<Result<FileOpResponse, String>>>,
    pending_file_pulls: HashMap<u64, PendingSessionPull>,
    active_cmd_cancels: Arc<Mutex<HashMap<u64, watch::Sender<bool>>>>,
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

        let control = LiveControlClient {
            cmd_tx,
            local_device: local_device.clone(),
            remote_device: remote_device.clone(),
            next_req_id: Arc::new(AtomicU64::new(0)),
        };

        let runtime = Self {
            local_device,
            remote_device,
            engine,
            effects_buf: Vec::with_capacity(32),
            session,
            capture: services.capture,
            injector: services.injector,
            clipboard: services.clipboard,
            edge_catcher: services.edge_catcher,
            screen_capture: services.screen_capture,
            config,
            origin: Instant::now(),
            datagram_seq: 0,
            last_clipboard_seq: 0,
            last_clipboard_offer: None,
            shelf_count: 0,
            staged_files: HashMap::new(),
            active_shelf_sends: Arc::new(Mutex::new(HashSet::new())),
            next_remote_req_id: 0,
            pending_captures: HashMap::new(),
            pending_actions: HashMap::new(),
            pending_states: HashMap::new(),
            pending_caps: HashMap::new(),
            pending_cmds: HashMap::new(),
            pending_file_prepares: HashMap::new(),
            pending_file_pushes: HashMap::new(),
            pending_file_pulls: HashMap::new(),
            active_cmd_cancels: Arc::new(Mutex::new(HashMap::new())),
            agent_lease_until: None,
            notify_tx,
        };

        let task = tokio::spawn(runtime.run_loop(plat_rx, cmd_rx));

        Ok(LivePeerHandle {
            control,
            notifications: notify_rx,
            task,
        })
    }

    async fn run_loop(
        mut self,
        mut plat_rx: mpsc::UnboundedReceiver<PlatformEvent>,
        mut cmd_rx: mpsc::UnboundedReceiver<RuntimeCommand>,
    ) -> mpsc::UnboundedReceiver<PlatformEvent> {
        let mut hb_tick = time::interval(self.config.heartbeat_interval);
        hb_tick.set_missed_tick_behavior(MissedTickBehavior::Skip);

        let mut cb_tick = time::interval(Duration::from_millis(500));
        cb_tick.set_missed_tick_behavior(MissedTickBehavior::Skip);
        let (cb_tx, mut cb_rx) =
            mpsc::unbounded_channel::<unbezel_platform::LocalClipboardMeta>();
        let cb_inflight = Arc::new(AtomicBool::new(false));

        let (bulk_tx, mut bulk_rx) = mpsc::unbounded_channel();
        let bulk_task = spawn_bulk_receiver(
            self.session.clone(),
            self.config.inbox_dir.clone(),
            bulk_tx,
            self.notify_tx.clone(),
        );

        let disconnect_reason = loop {
            tokio::select! {
                Some(ev) = plat_rx.recv() => {
                    self.handle_platform_event(ev).await;
                }
                Some(cmd) = cmd_rx.recv() => {
                    if self.handle_command(cmd).await {
                        break "shutdown".to_owned();
                    }
                }
                dg = self.session.recv_datagram() => {
                    match dg {
                        Ok(frame) => self.handle_incoming_datagram(frame),
                        Err(e) => break format!("datagram channel closed: {e}"),
                    }
                }
                ctrl = self.session.recv_control() => {
                    match ctrl {
                        Ok(Some(msg)) => self.handle_incoming_control(msg).await,
                        Ok(None) => break "peer closed control stream".to_owned(),
                        Err(e) => break format!("control stream error: {e}"),
                    }
                }
                Some(bulk) = bulk_rx.recv() => {
                    self.handle_received_bulk(bulk);
                }
                Some(meta) = cb_rx.recv() => {
                    if meta.sequence != self.last_clipboard_seq {
                        self.last_clipboard_seq = meta.sequence;
                        self.dispatch_engine(EngineInput::LocalClipboardChanged {
                            mime_types: meta.mime_types,
                            total_bytes: meta.total_bytes,
                        })
                        .await;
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
                    if let Err(reason) = self.handle_heartbeat_tick().await {
                        break reason;
                    }
                }
            }
        };

        bulk_task.abort();
        self.cleanup_on_disconnect(&disconnect_reason).await;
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
                })
                .await;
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
                })
                .await;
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
                })
                .await;
            }
            PlatformEvent::MouseButton { button, state } => {
                self.dispatch_engine(EngineInput::LocalMouseButton { button, state })
                    .await;
            }
            PlatformEvent::ForegroundApp {
                app_name,
                fullscreen,
            } => {
                let local_id = self.local_device.id.clone();
                self.dispatch_engine(EngineInput::SetFullscreen {
                    device: local_id.clone(),
                    fullscreen,
                })
                .await;
                self.dispatch_engine(EngineInput::SetForegroundApp {
                    device: local_id.clone(),
                    app_name: app_name.clone(),
                })
                .await;
                let _ = self
                    .session
                    .send_control(&ControlMessage::ForegroundAppChanged {
                        device: local_id,
                        app_name,
                    })
                    .await;
            }
            PlatformEvent::ClipboardChanged {
                mime_types,
                total_bytes,
            } => {
                self.dispatch_engine(EngineInput::LocalClipboardChanged {
                    mime_types,
                    total_bytes,
                })
                .await;
            }
            PlatformEvent::EdgeFilesDropped {
                edge,
                paths,
                now_ms,
            } => {
                self.stage_and_park_files(edge, paths, now_ms).await;
            }
        }
    }

    #[allow(clippy::too_many_lines)]
    async fn handle_command(&mut self, cmd: RuntimeCommand) -> bool {
        let now_ms = self.now_ms();
        match cmd {
            RuntimeCommand::FocusPeer => {
                let target = self.remote_device.id.clone();
                self.dispatch_engine(EngineInput::FocusDevice { target, now_ms })
                    .await;
            }
            RuntimeCommand::FocusLocal => {
                let target = self.local_device.id.clone();
                self.dispatch_engine(EngineInput::FocusDevice { target, now_ms })
                    .await;
            }
            RuntimeCommand::EmergencyEscape => {
                self.dispatch_engine(EngineInput::EmergencyEscape { now_ms })
                    .await;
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
                self.poll_and_publish_clipboard(true).await;
            }
            RuntimeCommand::RequestRemoteClipboardPaste { mime_type } => {
                let requester = self.local_device.id.clone();
                self.dispatch_engine(EngineInput::RequestClipboardPaste {
                    requester,
                    mime_type,
                })
                .await;
            }
            RuntimeCommand::DropFilesToEdge { edge, paths } => {
                self.stage_and_park_files(edge, paths, now_ms).await;
            }
            RuntimeCommand::TakeShelfItem { payload_id } => {
                let target = self.local_device.id.clone();
                let _ = self
                    .session
                    .send_control(&ControlMessage::ShelfTake { payload_id, target })
                    .await;
            }
            RuntimeCommand::GetLocalState { reply } => {
                let _ = reply.send(self.build_local_state_snapshot());
            }
            RuntimeCommand::GetRemoteState { reply } => {
                self.next_remote_req_id = self.next_remote_req_id.wrapping_add(1);
                let request_id = self.next_remote_req_id;
                self.pending_states.insert(request_id, reply);
                if let Err(e) = self
                    .session
                    .send_control(&ControlMessage::AgentStateRequest { request_id })
                    .await
                    && let Some(tx) = self.pending_states.remove(&request_id)
                {
                    let _ = tx.send(Err(format!("send state request failed: {e}")));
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
                self.pending_captures.insert(request_id, reply);
                if let Err(e) = self
                    .session
                    .send_control(&ControlMessage::AgentCaptureRequest(Box::new(request)))
                    .await
                    && let Some(tx) = self.pending_captures.remove(&request_id)
                {
                    let _ = tx.send(Err(format!("send capture request failed: {e}")));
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
                self.pending_actions.insert(request_id, reply);
                if let Err(e) = self
                    .session
                    .send_control(&ControlMessage::AgentActionRequest {
                        request_id,
                        action: Box::new(action),
                    })
                    .await
                    && let Some(tx) = self.pending_actions.remove(&request_id)
                {
                    let _ = tx.send(Err(format!("send action request failed: {e}")));
                }
            }
            RuntimeCommand::GetLocalCapabilities { reply } => {
                let mut policy = self.config.permission_policy.clone();
                if self.is_agent_allowed() {
                    policy.screenshot = true;
                    policy.input = true;
                    policy.file_read = true;
                }
                let report = build_local_capability_report(
                    &self.local_device,
                    &self.config.local_fingerprint,
                    &policy,
                );
                let _ = reply.send(report);
            }
            RuntimeCommand::GetRemoteCapabilities { reply } => {
                self.next_remote_req_id = self.next_remote_req_id.wrapping_add(1);
                let request_id = self.next_remote_req_id;
                self.pending_caps.insert(request_id, reply);
                if let Err(e) = self
                    .session
                    .send_control(&ControlMessage::CapabilitiesRequest { request_id })
                    .await
                    && let Some(tx) = self.pending_caps.remove(&request_id)
                {
                    let _ = tx.send(Err(format!("send capabilities request failed: {e}")));
                }
            }
            RuntimeCommand::ExecRemoteCommand { mut request, reply } => {
                self.next_remote_req_id = self.next_remote_req_id.wrapping_add(1);
                let request_id = self.next_remote_req_id;
                request.request_id = request_id;
                self.pending_cmds.insert(request_id, reply);
                if let Err(e) = self
                    .session
                    .send_control(&ControlMessage::RemoteCommandExec(Box::new(request)))
                    .await
                    && let Some(tx) = self.pending_cmds.remove(&request_id)
                {
                    let _ = tx.send(Err(format!("send remote command failed: {e}")));
                }
            }
            RuntimeCommand::CancelRemoteCommand { request_id } => {
                let _ = self
                    .session
                    .send_control(&ControlMessage::RemoteCommandCancel { request_id })
                    .await;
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
                let (prep_tx, prep_rx) = oneshot::channel();
                self.pending_file_prepares.insert(request_id, prep_tx);
                let (done_tx, done_rx) = oneshot::channel();
                self.pending_file_pushes.insert(request_id, done_tx);

                let prep_req = FileWritePrepareRequest {
                    request_id,
                    path: remote_path.clone(),
                    overwrite,
                    total_bytes: meta.len(),
                };
                if let Err(e) = session
                    .send_control(&ControlMessage::FileWritePrepare(Box::new(prep_req)))
                    .await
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
                self.pending_file_pulls
                    .insert(request_id, (local_path, overwrite, reply));
                if let Err(e) = self
                    .session
                    .send_control(&ControlMessage::FileReadReq(Box::new(FileReadRequest {
                        request_id,
                        path: remote_path,
                    })))
                    .await
                    && let Some((_, _, tx)) = self.pending_file_pulls.remove(&request_id)
                {
                    let _ = tx.send(Err(format!("send file read request failed: {e}")));
                }
            }
            RuntimeCommand::Shutdown => return true,
        }
        false
    }

    fn handle_incoming_datagram(&self, frame: DatagramFrame) {
        match frame {
            DatagramFrame::PointerDelta { dx, dy, .. } => {
                let _ = self.injector.move_delta(dx, dy);
            }
            DatagramFrame::PointerWarp { x_px, y_px, .. } => {
                let _ = self.injector.warp_absolute(x_px, y_px);
            }
            DatagramFrame::Scroll { dx, dy, .. } => {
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
                })
                .await;
                let _ = self
                    .session
                    .send_control(&ControlMessage::HeartbeatAck { sent_at_ms })
                    .await;
            }
            ControlMessage::HeartbeatAck { .. } => {
                self.dispatch_engine(EngineInput::HeartbeatReceived {
                    device: remote_id,
                    now_ms,
                })
                .await;
            }
            ControlMessage::FocusEnter {
                entry_x_px,
                entry_y_px,
                ..
            } => {
                let _ = self.injector.warp_absolute(entry_x_px, entry_y_px);
            }
            ControlMessage::FocusLeave { .. } | ControlMessage::ReleaseAllInputs => {
                let _ = self.injector.release_all();
            }
            ControlMessage::Key { code, state } => {
                let _ = self.injector.key(code, state);
            }
            ControlMessage::MouseButton { button, state } => {
                let _ = self.injector.mouse_button(button, state);
            }
            ControlMessage::ForegroundAppChanged { device, app_name } => {
                self.dispatch_engine(EngineInput::SetForegroundApp { device, app_name })
                    .await;
            }
            ControlMessage::ClipboardOffer(offer) => {
                self.last_clipboard_offer = Some(offer.clone());
                let _ = self.clipboard.advertise_remote_lazy(&offer);
                let _ = self
                    .notify_tx
                    .send(RuntimeNotification::ClipboardOfferReceived(offer.clone()));
                self.dispatch_engine(EngineInput::RemoteClipboardOffer(offer))
                    .await;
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
                self.serve_agent_capture(*req).await;
            }
            ControlMessage::AgentCaptureError { request_id, error } => {
                if let Some(tx) = self.pending_captures.remove(&request_id) {
                    let _ = tx.send(Err(error));
                }
            }
            ControlMessage::AgentActionRequest { request_id, action } => {
                self.serve_agent_action(request_id, *action).await;
            }
            ControlMessage::AgentActionResponse(resp) => {
                if let Some(tx) = self.pending_actions.remove(&resp.request_id) {
                    let _ = tx.send(Ok(*resp));
                }
            }
            ControlMessage::AgentStateRequest { request_id } => {
                let snapshot = self.build_local_state_snapshot();
                let _ = self
                    .session
                    .send_control(&ControlMessage::AgentStateResponse {
                        request_id,
                        snapshot: Box::new(snapshot),
                    })
                    .await;
            }
            ControlMessage::AgentStateResponse {
                request_id,
                snapshot,
            } => {
                if let Some(tx) = self.pending_states.remove(&request_id) {
                    let _ = tx.send(Ok(*snapshot));
                }
            }
            ControlMessage::CapabilitiesRequest { request_id } => {
                let mut policy = self.config.permission_policy.clone();
                if self.is_agent_allowed() {
                    policy.screenshot = true;
                    policy.input = true;
                    policy.file_read = true;
                }
                let report = build_local_capability_report(
                    &self.local_device,
                    &self.config.local_fingerprint,
                    &policy,
                );
                let _ = self
                    .session
                    .send_control(&ControlMessage::CapabilitiesResponse {
                        request_id,
                        report: Box::new(report),
                    })
                    .await;
            }
            ControlMessage::CapabilitiesResponse { request_id, report } => {
                if let Some(tx) = self.pending_caps.remove(&request_id) {
                    let _ = tx.send(Ok(*report));
                }
            }
            ControlMessage::RemoteCommandExec(req) => {
                spawn_serve_remote_command(
                    self.session.clone(),
                    self.local_device.clone(),
                    &self.config.permission_policy,
                    *req,
                    Arc::clone(&self.active_cmd_cancels),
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
                if let Some(tx) = self.pending_cmds.remove(&result.request_id) {
                    let _ = tx.send(Ok(*result));
                }
            }
            ControlMessage::FileWritePrepare(req) => {
                let resp = evaluate_file_write_prepare(
                    &self.config.permission_policy,
                    &self.config.inbox_dir,
                    &req,
                )
                .await;
                let _ = self
                    .session
                    .send_control(&ControlMessage::FileOpResp(Box::new(resp)))
                    .await;
            }
            ControlMessage::FileReadReq(req) => {
                spawn_serve_file_read(
                    self.session.clone(),
                    self.config.permission_policy.clone(),
                    self.config.inbox_dir.clone(),
                    *req,
                );
            }
            ControlMessage::FileOpResp(resp) => {
                if let Some(tx) = self.pending_file_prepares.remove(&resp.request_id) {
                    if !resp.ok {
                        self.pending_file_pushes.remove(&resp.request_id);
                    }
                    let _ = tx.send(Ok(*resp));
                } else if let Some(tx) = self.pending_file_pushes.remove(&resp.request_id) {
                    let _ = tx.send(Ok(*resp));
                } else if let Some((_, _, tx)) = self.pending_file_pulls.remove(&resp.request_id) {
                    let _ = tx.send(Ok(*resp));
                }
            }
            ControlMessage::Hello { .. }
            | ControlMessage::ShelfClear
            | ControlMessage::StreamRouteUpdate(_)
            | ControlMessage::RemoteCommandOutput { .. } => {}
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
                if let Some(tx) = self.pending_captures.remove(&request_id) {
                    let _ = tx.send(Ok(CapturedScreen {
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
                    if let Some((local_dest, ov, tx)) = self.pending_file_pulls.remove(&request_id)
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

    async fn serve_agent_capture(&self, req: ScreenCaptureRequest) {
        let request_id = req.request_id;
        if !self.is_agent_allowed() {
            let _ = self
                .session
                .send_control(&ControlMessage::AgentCaptureError {
                    request_id,
                    error: "remote agent control is disabled on this peer (restart with --allow-agent)"
                        .to_owned(),
                })
                .await;
            return;
        }
        let capture = Arc::clone(&self.screen_capture);
        let session = self.session.clone();
        let notify = self.notify_tx.clone();
        let allow_flag = self.config.allow_agent_flag.clone();
        tokio::spawn(async move {
            if allow_flag
                .as_ref()
                .is_some_and(|f| !f.load(Ordering::Acquire))
            {
                let _ = session
                    .send_control(&ControlMessage::AgentCaptureError {
                        request_id,
                        error: "remote agent control was disabled".to_owned(),
                    })
                    .await;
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
                let _ = session
                    .send_control(&ControlMessage::AgentCaptureError {
                        request_id,
                        error: "remote agent control was disabled before screenshot release"
                            .to_owned(),
                    })
                    .await;
                return;
            }
            match result {
                Ok(captured) => {
                    if let Err(e) = session.send_screenshot_bulk(&captured).await {
                        let _ = notify.send(RuntimeNotification::Warning(format!(
                            "send screenshot bulk failed: {e}"
                        )));
                        let _ = session
                            .send_control(&ControlMessage::AgentCaptureError {
                                request_id,
                                error: e.to_string(),
                            })
                            .await;
                    }
                }
                Err(error) => {
                    let _ = session
                        .send_control(&ControlMessage::AgentCaptureError { request_id, error })
                        .await;
                }
            }
        });
    }

    async fn serve_agent_action(&mut self, request_id: u64, action: AgentAction) {
        if !self.is_agent_allowed() {
            let _ = self
                .session
                .send_control(&ControlMessage::AgentActionResponse(Box::new(
                    AgentActionResponse {
                        request_id,
                        ok: false,
                        error: Some(
                            "remote agent control is disabled on this peer (restart with --allow-agent)"
                                .to_owned(),
                        ),
                        clipboard_bytes: None,
                    },
                )))
                .await;
            return;
        }
        self.agent_lease_until = Some(Instant::now() + Duration::from_secs(5));
        let injector = Arc::clone(&self.injector);
        let clipboard = Arc::clone(&self.clipboard);
        let session = self.session.clone();
        let allow_flag = self.config.allow_agent_flag.clone();
        tokio::spawn(async move {
            if allow_flag
                .as_ref()
                .is_some_and(|f| !f.load(Ordering::Acquire))
            {
                let _ = session
                    .send_control(&ControlMessage::AgentActionResponse(Box::new(
                        AgentActionResponse {
                            request_id,
                            ok: false,
                            error: Some("remote agent control was disabled".to_owned()),
                            clipboard_bytes: None,
                        },
                    )))
                    .await;
                return;
            }
            let resp = execute_agent_action(request_id, action, injector, clipboard).await;
            let _ = session
                .send_control(&ControlMessage::AgentActionResponse(Box::new(resp)))
                .await;
        });
    }

    async fn handle_heartbeat_tick(&mut self) -> Result<(), String> {
        let now_ms = self.now_ms();
        self.session
            .send_control(&ControlMessage::Heartbeat { sent_at_ms: now_ms })
            .await
            .map_err(|e| format!("heartbeat send failed: {e}"))?;

        self.dispatch_engine(EngineInput::Tick { now_ms }).await;
        Ok(())
    }

    async fn poll_and_publish_clipboard(&mut self, force: bool) {
        if let Ok(Some(meta)) = self.clipboard.read_local_meta()
            && (force || meta.sequence != self.last_clipboard_seq)
        {
            self.last_clipboard_seq = meta.sequence;
            self.dispatch_engine(EngineInput::LocalClipboardChanged {
                mime_types: meta.mime_types,
                total_bytes: meta.total_bytes,
            })
            .await;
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
            self.execute_effect(effect).await;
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

    async fn dispatch_engine(&mut self, input: EngineInput) {
        self.engine.handle_into(input, &mut self.effects_buf);
        let emitted: Vec<EngineEffect> = std::mem::take(&mut self.effects_buf);
        for effect in emitted {
            self.execute_effect(effect).await;
        }
    }

    async fn execute_effect(&self, effect: EngineEffect) {
        match effect {
            EngineEffect::CaptureLocalInput { lock_cursor } => {
                let _ = self.capture.set_capture_locked(lock_cursor);
            }
            EngineEffect::ReleaseLocalInput {
                warp_x_px,
                warp_y_px,
            } => {
                let _ = self.capture.release_and_warp(warp_x_px, warp_y_px);
            }
            EngineEffect::SendDatagram { frame, .. } => {
                let _ = self.session.send_datagram(&frame);
            }
            EngineEffect::SendControl { message, .. }
            | EngineEffect::BroadcastControl { message } => {
                let _ = self.session.send_control(&message).await;
            }
            EngineEffect::FocusChanged(state) => {
                let _ = self
                    .notify_tx
                    .send(RuntimeNotification::FocusChanged(state));
            }
            EngineEffect::FetchClipboardPayload {
                offer_id,
                mime_type,
                ..
            } => {
                let _ = self
                    .session
                    .send_control(&ControlMessage::ClipboardFetchRequest {
                        offer_id,
                        mime_type,
                    })
                    .await;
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

    async fn cleanup_on_disconnect(&mut self, reason: &str) {
        for (_, tx) in self.pending_captures.drain() {
            let _ = tx.send(Err(format!("peer disconnected: {reason}")));
        }
        for (_, tx) in self.pending_actions.drain() {
            let _ = tx.send(Err(format!("peer disconnected: {reason}")));
        }
        for (_, tx) in self.pending_states.drain() {
            let _ = tx.send(Err(format!("peer disconnected: {reason}")));
        }
        for (_, tx) in self.pending_caps.drain() {
            let _ = tx.send(Err(format!("peer disconnected: {reason}")));
        }
        for (req_id, tx) in self.pending_cmds.drain() {
            let _ = tx.send(Ok(RemoteCommandResult {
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
        for (_, tx) in self.pending_file_prepares.drain() {
            let _ = tx.send(Err(format!("peer disconnected: {reason}")));
        }
        for (_, tx) in self.pending_file_pushes.drain() {
            let _ = tx.send(Err(format!("peer disconnected: {reason}")));
        }
        for (_, (_, _, tx)) in self.pending_file_pulls.drain() {
            let _ = tx.send(Err(format!("peer disconnected: {reason}")));
        }
        self.agent_lease_until = None;
        let _ = self.injector.release_all();
        let now_ms = self.now_ms();
        let remote_id = self.remote_device.id.clone();
        self.dispatch_engine(EngineInput::PeerDisconnected {
            device: remote_id,
            now_ms,
        })
        .await;
        let _ = self.capture.set_capture_locked(false);
        let _ = self
            .notify_tx
            .send(RuntimeNotification::Disconnected(reason.to_owned()));
    }

    fn now_ms(&self) -> u64 {
        self.origin.elapsed().as_millis() as u64
    }
}

fn spawn_bulk_receiver(
    session: PeerSession,
    inbox_dir: PathBuf,
    tx: mpsc::UnboundedSender<ReceivedBulkPayload>,
    notify_tx: mpsc::UnboundedSender<RuntimeNotification>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        loop {
            match session.accept_typed_bulk(&inbox_dir).await {
                Ok(payload) => {
                    if tx.send(payload).is_err() {
                        break;
                    }
                }
                Err(TransportError::Connection(_) | TransportError::Disconnected) => break,
                Err(e) => {
                    let _ = notify_tx.send(RuntimeNotification::Warning(format!(
                        "bulk receive failed: {e}"
                    )));
                }
            }
        }
    })
}
