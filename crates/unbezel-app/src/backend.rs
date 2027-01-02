//! Async Tokio backend orchestrating permissions, mDNS+UDP LAN discovery, persistent multi-peer
//! `DeskHubRuntime`, local Control IPC, persistent UI preferences, file shelf transfers,
//! verified pairing approval, and remote AI control for `unbezel-app`.

mod personal;
mod relay;
mod tea;
mod updates;
pub(crate) use relay::{SecretRelayToken, SecretRelayUri};
use unbezel_runtime::personal::updates::UpdateTarget;
use updates::Requester;

use unbezel_runtime::personal::PersonalSpace;
use unbezel_transport::{PeerFingerprint, PersonalLink};

use std::{
    collections::{BTreeMap, HashMap, HashSet, VecDeque},
    net::{Ipv4Addr, SocketAddr},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
        mpsc as std_mpsc,
    },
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
    AppAlertWatcher, AppAlertWatcherConfig, GlobalShortcutEvent, GlobalShortcutId,
    GlobalShortcutManager, LocalAppAlertEvent, LocalAppAlertKind, PermissionKind,
    ShortcutRegisterOutcome, WindowsElevatedInputStatus, check_os_permissions,
    connect_windows_elevated_input, disconnect_windows_elevated_input, open_permission_settings,
    query_desktop, refresh_windows_elevated_input_status, remove_windows_elevated_input,
    request_os_permission, setup_windows_elevated_input, start_native_platform,
    start_passive_viewer_platform, supports_local_app_alerts, windows_elevated_input_status,
};
use unbezel_proto::{
    APP_VERSION, AgentAction, AgentKeyboardAction, AgentPointerAction, ButtonState, CallerIdentity,
    CallerKind, CirclePreset, CommandOutcome, DeviceCapabilities, DeviceId, DeviceInfo,
    DeviceNotification, DeviceNotificationDismiss, DeviceRole, DeviceUpdateStatus,
    DisplayProfileAck, DisplaySpec, Edge, FocusReason, ImageFormat, KeyCode,
    MAX_NOTIFICATION_ID_BYTES, MouseButton, NotificationKind, PROTOCOL_VERSION, PayloadId,
    PayloadKind, PermissionPolicy, Platform, PrivacyCurtainConfig, PrivacyCurtainState,
    RemoteCommandRequest, ScreenCaptureRequest, ScreenRegion, UpdateStage, UpdateTriggerRequest,
    WakeDisplayResult, truncate_utf8_bytes,
};
use unbezel_runtime::{
    AppIpcRequest, CrossingMode, DEFAULT_DESKTOP_AUTO_CLIPBOARD_MAX_BYTES,
    DEFAULT_RELAY_AUTO_CLIPBOARD_MAX_BYTES, DaemonControlState, DeskHubClient, DeskHubRuntime,
    DiagnosticBundleInput, DiagnosticsSnapshot, HubCommand, HubConfig, HubNotification,
    HubPeerSnapshot, IpcCommand, IpcServerGuard, PeerBundleSection, RuntimeTrafficSnapshot,
    StreamTelemetrySnapshot, TraceStatus, UnbezelLogStore, UspStreamMode, UspStreamRequest,
    WorkspaceMode, collect_net_doctor_json, default_alignment_for_edge, default_control_path,
    default_diag_bundle_filename, default_log_file_path, execute_agent_action, list_ssh_hosts,
    run_ssh_command, split_platform_bundle, start_ipc_server, stream_mode_label, strip_ssh_prefix,
    write_diagnostic_bundle,
};
use unbezel_transport::{
    DiscoveredPeer, DiscoveryEvent, DiscoveryProfile, DiscoveryService, NodeIdentity, PeerSession,
    QuicConfig, QuicNode, TransportError, TrustMode, TrustStore, default_identity_path,
    run_network_doctor,
};

use crate::{
    config::{AppConfig, DrawerMode, WorkspaceModePref, default_inbox_dir},
    state::init_local_tz_offset,
    table_drawer::{drawer_edge_label, drawer_edge_to_str},
    updater::{
        self, AvailableRelease, CheckOutcome, StagedPayload, current_platform_enum,
        current_platform_key, resolve_manifest_url, self_update_supported,
    },
};

const PENDING_INBOUND_TTL_MS: u64 = 60_000;
const SHELF_RECEIVE_TIMEOUT_MS: u64 = 60_000;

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
    pub(crate) update_in_progress: bool,
    pub(crate) workspace_mode: WorkspaceModePref,
    /// Ordered reachable personal peers as `(device_id, display_name, is_phone)`.
    pub(crate) reachable_peers: Vec<(String, String, bool)>,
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

/// Decoded live USP opaque RGBA8 frame delivered directly from the runtime to CPUI with zero PNG
/// roundtrip and zero extra copy (`Arc<[u8]>` passed straight to `cpui::Bitmap::from_rgba`).
#[derive(Debug, Clone)]
pub(crate) struct UspUiFrame {
    pub(crate) request_id: u64,
    pub(crate) session_id: u64,
    pub(crate) target: UiTarget,
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) logical_width: u32,
    pub(crate) logical_height: u32,
    pub(crate) display_index: u32,
    pub(crate) logical_origin_x: f32,
    pub(crate) logical_origin_y: f32,
    pub(crate) rgba: Arc<[u8]>,
    pub(crate) gpu_surface: Option<Arc<dyn unbezel_runtime::FrameSurface>>,
    pub(crate) telemetry: StreamTelemetrySnapshot,
}

impl UspUiFrame {
    /// Actual pixel dimensions of `self.rgba`, falling back to remote source `(width, height)`
    /// when unscaled (`telemetry.presented_width == 0 || telemetry.presented_height == 0`).
    pub(crate) const fn bitmap_dimensions(&self) -> (u32, u32) {
        if self.telemetry.presented_width > 0 && self.telemetry.presented_height > 0 {
            (
                self.telemetry.presented_width,
                self.telemetry.presented_height,
            )
        } else {
            (self.width, self.height)
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) struct UspUiCursorShape {
    pub(crate) width: u16,
    pub(crate) height: u16,
    pub(crate) hotspot_x: u16,
    pub(crate) hotspot_y: u16,
    pub(crate) rgba: Arc<[u8]>,
}

/// Decoupled hardware cursor position, visibility, and optional LRU-miss shape bitmap.
#[derive(Debug, Clone)]
pub(crate) struct UspUiCursor {
    pub(crate) request_id: u64,
    pub(crate) session_id: u64,
    pub(crate) target: UiTarget,
    pub(crate) x: i32,
    pub(crate) y: i32,
    pub(crate) visible: bool,
    pub(crate) shape_id: u64,
    pub(crate) shape: Option<UspUiCursorShape>,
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

    pub(crate) fn send_event(
        &self,
        ev: UiPushEvent,
    ) -> Result<(), std_mpsc::SendError<UiPushEvent>> {
        self.tx.send(ev)?;
        if let Ok(guard) = self.waker.lock()
            && let Some(ref waker) = *guard
        {
            waker.wake();
        }
        Ok(())
    }
}

/// Redacted wrapper for in-memory OTP strings passed between backend and floating HUD
/// so raw digits are never printed in `Debug` logs or panic traces.
#[derive(Clone)]
pub(crate) struct SecretOtp(pub(crate) String);

impl std::fmt::Debug for SecretOtp {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("SecretOtp([REDACTED])")
    }
}

/// Event payload pushed to the floating cursor-side OTP HUD window.
#[derive(Debug, Clone)]
pub(crate) struct OtpHudEvent {
    pub(crate) offer_id: u64,
    pub(crate) source_name: String,
    pub(crate) code: SecretOtp,
    pub(crate) materialized: bool,
}

/// Event payload pushed to the floating cross-device notification HUD window.
///
/// Privacy-first ("不用抓全文"): carries metadata-only alert fields in volatile memory,
/// never persisted to disk and redacting optional summary text in `Debug`.
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct NotifyHudEvent {
    pub(crate) notification_id: String,
    pub(crate) peer_id: String,
    pub(crate) peer_name: String,
    pub(crate) peer_is_mobile: bool,
    pub(crate) app_id: String,
    pub(crate) app_name: String,
    pub(crate) summary: Option<String>,
    pub(crate) unread_count: Option<u32>,
}

impl std::fmt::Debug for NotifyHudEvent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NotifyHudEvent")
            .field("notification_id", &self.notification_id)
            .field("peer_id", &self.peer_id)
            .field("peer_name", &self.peer_name)
            .field("peer_is_mobile", &self.peer_is_mobile)
            .field("app_id", &self.app_id)
            .field("app_name", &self.app_name)
            .field("summary", &self.summary.as_ref().map(|_| "[REDACTED]"))
            .field("unread_count", &self.unread_count)
            .finish()
    }
}

/// Dismissal payload pushed to the floating cross-device notification HUD window.
#[allow(dead_code)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum NotifyHudDismissEvent {
    ById {
        peer_id: String,
        notification_id: String,
    },
    ByApp {
        peer_id: String,
        app_id: String,
    },
    AllFromPeer {
        peer_id: String,
    },
}

/// Custom event pushed from the Tokio backend into the CPUI app.
#[derive(Debug, Clone)]
pub(crate) enum UiPushEvent {
    Json(String),
    Screenshot(ScreenshotFrame),
    UspStreamStarted {
        request_id: u64,
        session_id: u64,
        target: UiTarget,
        width: u32,
        height: u32,
        mode: UspStreamMode,
    },
    UspStreamFrame(Box<UspUiFrame>),
    UspStreamCursor(Box<UspUiCursor>),
    UspStreamTelemetry {
        request_id: u64,
        target: UiTarget,
        telemetry: Box<StreamTelemetrySnapshot>,
    },
    UspStreamStopped {
        request_id: u64,
        session_id: Option<u64>,
        target: UiTarget,
        reason: Option<String>,
        is_error: bool,
    },
    HostDisconnectedControl {
        target: UiTarget,
        reason: String,
    },
    TraySync(TraySnapshot),
    AttentionPendingInbound,
    TableDrawer {
        active: bool,
        edge: Edge,
        placement: Option<unbezel_runtime::DrawerPlacement>,
    },
    TableDrawerApproach {
        edge: Edge,
        inside: bool,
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
    FilePaste(Arc<unbezel_runtime::FilePasteProgress>),
    OtpHud(OtpHudEvent),
    NotifyHud(Box<NotifyHudEvent>),
    NotifyHudDismiss(NotifyHudDismissEvent),
    CopyRelayUri(SecretRelayUri),
    EdgeApproach {
        device_id: String,
        device_name: String,
        edge: Edge,
        progress: f32,
        start_ratio: f32,
        end_ratio: f32,
        monitor_index: usize,
        needs_connect: bool,
        target_asleep: bool,
        file_drag: bool,
    },
    SlideFocusEntered {
        device_id: String,
        edge: Edge,
        travel_edge: Edge,
        entry_display_index: u32,
        has_chained_parent: bool,
        monitor_index: usize,
        return_edge_occupied: bool,
        cursor_anchor_frac: Option<f32>,
        needs_connect: bool,
    },
    SlideFocusExited {
        device_id: String,
        edge: Edge,
        monitor_index: usize,
    },
    SlideStacksUpdated(BTreeMap<usize, Vec<String>>),
    SlideReturnStripOffered {
        device_id: String,
        device_name: String,
        source_monitor_index: usize,
        exit_monitor_index: usize,
        exit_edge: Edge,
        anchor_frac: f32,
    },
    ViewModeHandoff {
        device_id: String,
        to: CrossingMode,
    },
    WakeDisplayRequested {
        device_id: String,
        slide_in: bool,
    },
    WakeDisplayResult {
        device_id: String,
        result: WakeDisplayResult,
    },
    DisplayProfileChanged {
        is_local: bool,
        ack: DisplayProfileAck,
    },
    PrivacyCurtainChanged {
        device_id: String,
        is_local: bool,
        state: PrivacyCurtainState,
    },
    ToggleSpaceSwitcher,
    OnDemandDialFailed {
        device_id: String,
        fingerprint: String,
        error: String,
    },
    PeerElevatedInputStatus {
        device_id: String,
        supported: bool,
        helper_connected: bool,
        process_elevated: bool,
        uipi_blocked_count: u64,
    },
    LocalMonitorSnapshot {
        request_id: u64,
        monitor_index: usize,
        width: u32,
        height: u32,
        rgba: Arc<[u8]>,
    },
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
    SetFileClipboard {
        enabled: bool,
    },
    SetAutoSyncClipboard {
        enabled: bool,
    },
    SetOtpHudPrefs {
        hide_digits: Option<bool>,
        sound: Option<bool>,
    },
    CopyOtpFromHud {
        offer_id: u64,
        code: SecretOtp,
    },
    SetCrossDeviceNotifyPrefs {
        receive: Option<bool>,
        send: Option<bool>,
        sound: Option<bool>,
    },
    MuteCrossDeviceNotifyApp {
        app_id: String,
    },
    UnmuteCrossDeviceNotifyApp {
        app_id: String,
    },
    ClearMutedCrossDeviceNotifyApps,
    ReconnectWinElevatedInput,
    RunNetDoctor,
    ExportDiagnosticBundle {
        target_peer: Option<String>,
    },
    StartLatencyTrace {
        duration_secs: u64,
    },
    StopLatencyTrace,
    MarkLatencyAnomaly {
        reason: Option<String>,
    },
    RecordDiagnosticLog {
        level: String,
        subsystem: String,
        message: String,
    },
    RecordEdgeGlowEvent {
        reopen: bool,
        detail: String,
    },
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
        fingerprint: Option<String>,
        admission: Option<String>,
        origin_x_mm: f32,
        origin_y_mm: f32,
    },
    PlacePeerRelative {
        device_id: String,
        generation: u64,
        fingerprint: Option<String>,
        admission: Option<String>,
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
    JoinPersonal {
        addr: String,
        code: String,
        relay_fingerprint: Option<String>,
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
    },
    RejectPendingInbound {
        pending_id: String,
    },
    SetLocalProfile {
        owner_label: Option<String>,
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
    },
    LeaveCircle {
        circle_id: String,
    },
    RemoveTableParty {
        circle_id: String,
        party: String,
    },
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
    ClearTableItemPositions {
        circle_id: String,
    },
    SetTableDrawer {
        edge: Edge,
        mode: DrawerMode,
    },
    DismissVersionMismatch {
        peer_id: String,
    },
    SetPermissionPolicy {
        policy: PermissionPolicy,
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
    SetPeerSlideMode {
        device_id: String,
        enabled: bool,
    },
    GrabLocalMonitorSnapshot {
        monitor_index: usize,
        request_id: u64,
    },
    EmergencyEscape,
    CaptureScreen {
        target: UiTarget,
        max_width: Option<u32>,
        request_id: u64,
    },
    StartUspStream {
        request_id: u64,
        target: UiTarget,
        mode: UspStreamMode,
        max_width: u32,
        display_index: u32,
        enable_audio: bool,
    },
    StopUspStream {
        session_id: Option<u64>,
    },
    /// Peer-scoped USP stream cancel/stop used when a viewer is still `Starting` (`session_id: None`)
    /// so cancelling one monitor's pending stream never tears down sibling monitors' live streams.
    StopUspStreamForPeer {
        target: UiTarget,
    },
    /// Arms a bounded keep-warm standby timer for a hidden Phone Drawer stream so rapid re-entry
    /// renders frame 0 instantaneously while guaranteeing clean teardown after `timeout_ms`.
    ParkSlideStreamKeepWarm {
        session_id: u64,
        timeout_ms: u64,
    },
    /// Cancels armed keep-warm standby timer(s) once a stream is resumed or handed off.
    CancelSlideStreamKeepWarm {
        session_id: Option<u64>,
    },
    SetUspAudioMuted {
        session_id: Option<u64>,
        muted: bool,
    },
    DisconnectRemoteController {
        peer_id: Option<String>,
    },
    SetRemoteWindowControl {
        target: Option<UiTarget>,
        keyboard_capture: bool,
    },
    SetRemoteWindowRelativeLock {
        target: Option<UiTarget>,
        locked: bool,
    },
    RemotePointerMove {
        target: UiTarget,
        x_px: f32,
        y_px: f32,
    },
    RemoteMouseButton {
        target: UiTarget,
        x_px: f32,
        y_px: f32,
        button: MouseButton,
        state: ButtonState,
    },
    RemoteScroll {
        target: UiTarget,
        x_px: f32,
        y_px: f32,
        dx: f32,
        dy: f32,
    },
    RemoteHotkey {
        target: UiTarget,
        modifiers: Vec<KeyCode>,
        key: KeyCode,
    },
    SlideCrossOuterEdge {
        monitor_index: usize,
        edge: Edge,
        display_index: u32,
        cursor_frac: f32,
    },
    ExitSlideMonitor {
        monitor_index: usize,
    },
    WarpLocalSlideMonitorCursor {
        monitor_index: usize,
        entry_edge: Edge,
        cursor_frac: f32,
    },
    ProbePeerElevatedInput {
        device_id: String,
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
    RemoteUiAction {
        target: UiTarget,
        action: unbezel_proto::AgentUiAction,
        label: String,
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
    DropOnViewer {
        recipient: crate::state::FileRecipient,
        generation: u64,
        paths: Vec<PathBuf>,
        x_px: f32,
        y_px: f32,
    },
    DragOutOfViewer {
        recipient: crate::state::FileRecipient,
        generation: u64,
    },
    SendFiles {
        recipient: crate::state::FileRecipient,
        paths: Vec<String>,
    },
    PickAndSendFolder {
        recipient: crate::state::FileRecipient,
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
    SaveRelayConfig {
        enabled: Option<bool>,
        mode: Option<String>,
        control_addr: Option<String>,
        tls_sha256_pin: Option<String>,
        node_name: Option<String>,
        bearer_token: Option<SecretRelayToken>,
        on_demand_only: Option<bool>,
        sync_clipboard_over_wan: Option<bool>,
        auto_upgrade_lan: Option<bool>,
        enable_p2p: Option<bool>,
    },
    ImportRelayUri {
        uri: SecretRelayUri,
    },
    CopyRelayUri,
    TestRelayConnection {
        control_addr: Option<String>,
        tls_sha256_pin: Option<String>,
        bearer_token: Option<SecretRelayToken>,
    },
    ConnectPeerViaRelay {
        fingerprint: String,
        open_viewer: bool,
    },
    SetWorkspaceMode {
        mode: WorkspaceMode,
    },
    SetSlideAudioFollow {
        enabled: bool,
    },
    SetPrivacySettings {
        allow_privacy_curtain: bool,
        lock_on_remote_disconnect: bool,
    },
    SetRemotePrivacyCurtain {
        device_id: String,
        config: PrivacyCurtainConfig,
    },
    SetRemoteDisplayProfile {
        device_id: String,
        display_index: u32,
        width: u32,
        height: u32,
        scale_factor: f32,
        restore: bool,
    },
    SetAdaptiveResolutionPref {
        device_id: String,
        enabled: bool,
    },
    PromotePhysicalToSlide {
        edge: Option<Edge>,
    },
    DemoteTargetToPhysical {
        device_id: String,
    },
    SyncSlideViewportTarget {
        device_id: String,
        monitor_index: usize,
        edge: Option<Edge>,
    },
    WakeRemoteDisplay {
        device_id: String,
        slide_in: bool,
    },
    EnterRemoteWorkspace {
        device_id: String,
        fingerprint: Option<String>,
        as_window: bool,
    },
    TriggerDragEdgeSlide {
        device_id: String,
        edge: Edge,
    },
}

#[derive(Debug, Clone, Serialize)]
pub(super) struct PeerCardDto {
    pub(super) id: String,
    pub(super) name: String,
    pub(super) platform: String,
    pub(super) fingerprint: String,
    pub(super) addr: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(super) addrs: Vec<String>,
    pub(super) protocol_version: u16,
    pub(super) supports_tables: bool,
    pub(super) app_version: String,
    pub(super) owner_label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) relay_fingerprint: Option<String>,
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
    // UI handles are local. Payload numbers are only unique within a sender session.
    id: u64,
    #[serde(skip)]
    payload: PayloadId,
    #[serde(skip)]
    generation: u64,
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

impl ParkedShelfDto {
    fn matches(&self, source: &DeviceId, generation: u64, payload: PayloadId) -> bool {
        self.source == source.as_str() && self.generation == generation && self.payload == payload
    }
}

#[derive(Debug, Clone, Serialize)]
struct PendingInboundDto {
    pending_id: String,
    device_id: String,
    platform: Platform,
    fingerprint: String,
    remote_addr: String,
    received_at_ms: u64,
}

struct PendingInboundSession {
    pending_id: String,
    listener_gen: Option<u64>,
    device_id: String,
    platform: Platform,
    fingerprint: String,
    remote_addr: String,
    received_at_ms: u64,
    relay_lease: Option<(u64, u32, unbezel_transport::RelayControlEndpoint)>,
    session: PeerSession,
}

impl PendingInboundSession {
    fn close_and_revoke(self, reason: &str) {
        self.session.close(reason);
        if let Some((cid, _, ep)) = self.relay_lease {
            relay::spawn_revoke_relay_circuit(ep, cid);
        }
    }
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

#[derive(Debug, Clone, Serialize)]
struct ClipboardOfferDto {
    id: u64,
    source: String,
    total_bytes: u64,
    mime_types: Vec<String>,
    ts_ms: u64,
    retained_inline: bool,
    expires_at_ms: Option<u64>,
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
        counted_admission: bool,
        dial: Option<String>,
        relay_lease: Option<(u64, u32, unbezel_transport::RelayControlEndpoint)>,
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
    RelayPresence {
        presence_gen: u64,
        event: unbezel_transport::RelayPresenceEvent,
    },
    RelayDialLeaseAllocated {
        session_gen: u64,
        dial_id: u64,
        fp: String,
        circuit_id: u64,
        generation: u32,
    },
    RelayDialFinished {
        session_gen: u64,
        dial_id: u64,
        fp: String,
        manual: bool,
        lease_meta: Option<(u64, u32, unbezel_transport::RelayControlEndpoint)>,
        result: Result<PeerSession, String>,
    },
    RelayCircuitRenewed {
        session_gen: u64,
        fp: String,
        circuit_id: u64,
        result: Result<Option<u32>, String>,
    },
    RelayProbeFinished {
        probe_presence_gen: u64,
        matches_active: bool,
        report: unbezel_transport::RelayProbeReport,
    },
    RelayPairOutboundFinished {
        session_gen: u64,
        fp: String,
        lease_meta: Option<(u64, u32, unbezel_transport::RelayControlEndpoint)>,
        result: Result<PeerSession, String>,
    },
    RelayInboundPairReady {
        session_gen: u64,
        fp: String,
        lease_meta: Option<(u64, u32, unbezel_transport::RelayControlEndpoint)>,
        result: Result<PeerSession, String>,
    },
    P2pOfferReady {
        session_gen: u64,
        fp: String,
        peer_id: DeviceId,
        attempt_id: u64,
        stun_addr: std::net::SocketAddr,
        duration_ms: u64,
        result: Result<Box<unbezel_transport::P2pPathBundle>, String>,
    },
    P2pUpgradeFinished {
        session_gen: u64,
        fp: String,
        peer_id: DeviceId,
        record: Box<unbezel_runtime::P2pAttemptRecord>,
        result: Result<(PeerSession, unbezel_transport::PunchStrategy), String>,
    },
    GlobalShortcut(GlobalShortcutEvent),
    LocalAppAlert(LocalAppAlertEvent),
    Hub(HubNotification),
}

#[derive(Debug, Clone, Serialize)]
struct UspStreamStatsRecord {
    target: String,
    request_id: u64,
    session_id: Option<u64>,
    state: String,
    mode: String,
    width: u32,
    height: u32,
    started_at_ms: u64,
    updated_at_ms: u64,
    elapsed_ms: u64,
    frames_received: u64,
    gpu_frames: u64,
    cpu_frames: u64,
    gpu_cpu_switches: u64,
    last_frame_was_gpu: Option<bool>,
    telemetry_samples: u64,
    min_fps: Option<f32>,
    max_fps: Option<f32>,
    min_bitrate_kbps: Option<u32>,
    max_bitrate_kbps: Option<u32>,
    rx_bytes: u64,
    tx_bytes: u64,
    max_loss_pct: f32,
    max_rtt_us: u64,
    last_stop_reason: Option<String>,
    failure_code: Option<&'static str>,
    telemetry: Option<StreamTelemetrySnapshot>,
}

impl UspStreamStatsRecord {
    fn new_starting(target: String, request_id: u64, mode: &str, now_ms: u64) -> Self {
        Self {
            target,
            request_id,
            session_id: None,
            state: "starting".to_owned(),
            mode: mode.to_owned(),
            width: 0,
            height: 0,
            started_at_ms: now_ms,
            updated_at_ms: now_ms,
            elapsed_ms: 0,
            frames_received: 0,
            gpu_frames: 0,
            cpu_frames: 0,
            gpu_cpu_switches: 0,
            last_frame_was_gpu: None,
            telemetry_samples: 0,
            min_fps: None,
            max_fps: None,
            min_bitrate_kbps: None,
            max_bitrate_kbps: None,
            rx_bytes: 0,
            tx_bytes: 0,
            max_loss_pct: 0.0,
            max_rtt_us: 0,
            last_stop_reason: None,
            failure_code: None,
            telemetry: None,
        }
    }

    fn on_started(
        &mut self,
        request_id: u64,
        session_id: u64,
        width: u32,
        height: u32,
        mode: &str,
        now_ms: u64,
    ) {
        if self.request_id != request_id
            || self.session_id.is_some_and(|id| id != session_id)
            || !matches!(self.state.as_str(), "starting" | "active")
        {
            return;
        }
        self.request_id = request_id;
        self.session_id = Some(session_id);
        "active".clone_into(&mut self.state);
        mode.clone_into(&mut self.mode);
        self.width = width;
        self.height = height;
        self.updated_at_ms = now_ms;
        self.elapsed_ms = now_ms.saturating_sub(self.started_at_ms);
        self.last_stop_reason = None;
    }

    fn observe_telemetry(&mut self, tel: &StreamTelemetrySnapshot, now_ms: u64) {
        self.telemetry_samples = self.telemetry_samples.saturating_add(1);
        if tel.fps > 0.05 {
            self.min_fps = Some(self.min_fps.map_or(tel.fps, |m| m.min(tel.fps)));
            self.max_fps = Some(self.max_fps.map_or(tel.fps, |m| m.max(tel.fps)));
        }
        if tel.bitrate_kbps > 0 {
            self.min_bitrate_kbps = Some(
                self.min_bitrate_kbps
                    .map_or(tel.bitrate_kbps, |m| m.min(tel.bitrate_kbps)),
            );
            self.max_bitrate_kbps = Some(
                self.max_bitrate_kbps
                    .map_or(tel.bitrate_kbps, |m| m.max(tel.bitrate_kbps)),
            );
        }
        self.rx_bytes = self.rx_bytes.max(tel.rx_bytes);
        self.tx_bytes = self.tx_bytes.max(tel.tx_bytes);
        self.max_loss_pct = self.max_loss_pct.max(tel.loss_pct);
        self.max_rtt_us = self.max_rtt_us.max(tel.rtt_us);
        self.updated_at_ms = now_ms;
        self.elapsed_ms = now_ms.saturating_sub(self.started_at_ms);
        self.telemetry = Some(tel.clone());
    }

    fn on_telemetry(&mut self, request_id: u64, tel: &StreamTelemetrySnapshot, now_ms: u64) {
        if self.request_id != request_id
            || (tel.session_id > 0 && self.session_id.is_some_and(|sid| sid != tel.session_id))
            || matches!(self.state.as_str(), "stopped" | "error" | "reconnecting")
        {
            return;
        }
        self.observe_telemetry(tel, now_ms);
    }

    fn on_frame(
        &mut self,
        request_id: u64,
        session_id: u64,
        dims: (u32, u32),
        is_gpu: bool,
        tel: &StreamTelemetrySnapshot,
        now_ms: u64,
    ) {
        if self.request_id != request_id
            || self.session_id.is_some_and(|sid| sid != session_id)
            || matches!(self.state.as_str(), "stopped" | "error" | "reconnecting")
        {
            return;
        }
        self.request_id = request_id;
        self.session_id = Some(session_id);
        "active".clone_into(&mut self.state);
        self.width = dims.0;
        self.height = dims.1;
        self.frames_received = self.frames_received.saturating_add(1);
        if is_gpu {
            self.gpu_frames = self.gpu_frames.saturating_add(1);
        } else {
            self.cpu_frames = self.cpu_frames.saturating_add(1);
        }
        if self.last_frame_was_gpu.is_some_and(|prev| prev != is_gpu) {
            self.gpu_cpu_switches = self.gpu_cpu_switches.saturating_add(1);
        }
        self.last_frame_was_gpu = Some(is_gpu);
        self.observe_telemetry(tel, now_ms);
    }

    fn on_stopped(
        &mut self,
        request_id: u64,
        session_id: u64,
        reason: Option<String>,
        is_error: bool,
        now_ms: u64,
    ) {
        if self.request_id != request_id
            || (session_id > 0 && self.session_id.is_some_and(|cur| cur != session_id))
        {
            return;
        }
        if matches!(self.state.as_str(), "stopped" | "error") {
            return;
        }
        let upgrading =
            is_error && reason.as_deref() == Some(unbezel_runtime::hub::USP_PATH_UPGRADED);
        match (upgrading, is_error) {
            (true, _) => "reconnecting",
            (_, true) => "error",
            _ => "stopped",
        }
        .clone_into(&mut self.state);
        self.failure_code = reason.as_deref().and_then(|raw| {
            ["user_denied", "permission_revoked", "missing_os_permission"]
                .iter()
                .any(|code| raw.contains(code))
                .then_some("permission_denied")
        });
        self.last_stop_reason = reason;
        self.updated_at_ms = now_ms;
        self.elapsed_ms = now_ms.saturating_sub(self.started_at_ms);
    }

    /// Commits exact post-shutdown wire bytes emitted by `HubNotification::UspStreamFinalBytes`,
    /// even after `on_stopped` has already transitioned the record to `"stopped"` / `"error"`.
    fn apply_final_bytes(
        &mut self,
        request_id: u64,
        session_id: u64,
        rx_bytes: u64,
        tx_bytes: u64,
    ) {
        if self.request_id != request_id || self.session_id != Some(session_id) {
            return;
        }
        self.rx_bytes = self.rx_bytes.max(rx_bytes);
        self.tx_bytes = self.tx_bytes.max(tx_bytes);
        if let Some(ref mut tel) = self.telemetry
            && tel.session_id == session_id
        {
            tel.rx_bytes = tel.rx_bytes.max(rx_bytes);
            tel.tx_bytes = tel.tx_bytes.max(tx_bytes);
        }
    }

    fn snapshot_at(&self, now_ms: u64) -> Self {
        let mut copy = self.clone();
        if copy.state == "active" || copy.state == "starting" {
            copy.elapsed_ms = now_ms.saturating_sub(copy.started_at_ms);
        }
        copy
    }
}

fn should_reset_stats_for_hub_prewarm(
    existing: &UspStreamStatsRecord,
    request_id: u64,
    session_id: u64,
) -> bool {
    if !unbezel_runtime::hub::is_usp_prewarm_request_id(request_id) {
        return false;
    }
    if unbezel_runtime::hub::is_usp_prewarm_request_id(existing.request_id) {
        if existing.request_id == request_id && existing.session_id == Some(session_id) {
            return false;
        }
        if request_id != unbezel_runtime::USP_PREWARM_REQUEST_ID
            && existing.request_id != unbezel_runtime::USP_PREWARM_REQUEST_ID
        {
            return request_id > existing.request_id;
        }
        return existing.session_id != Some(session_id);
    }
    existing.request_id == 0
        || matches!(
            existing.state.as_str(),
            "stopped" | "error" | "reconnecting"
        )
}

#[allow(clippy::too_many_arguments)]
fn record_usp_stream_started(
    stats: &mut BTreeMap<String, UspStreamStatsRecord>,
    label: String,
    request_id: u64,
    session_id: u64,
    width: u32,
    height: u32,
    mode: &str,
    now_ms: u64,
) {
    if stats.get(&label).is_some_and(|existing| {
        should_reset_stats_for_hub_prewarm(existing, request_id, session_id)
    }) {
        stats.insert(
            label.clone(),
            UspStreamStatsRecord::new_starting(label.clone(), request_id, mode, now_ms),
        );
    }
    stats
        .entry(label.clone())
        .or_insert_with(|| UspStreamStatsRecord::new_starting(label, request_id, mode, now_ms))
        .on_started(request_id, session_id, width, height, mode, now_ms);
}

fn resolve_ipc_stream_target(
    connected_peers: &[HubPeerSnapshot],
    local_id: &str,
    raw: &str,
) -> Result<(UiTarget, String), String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("local") || trimmed == local_id {
        return Ok((UiTarget::Local, local_id.to_owned()));
    }
    if let Some(found) = connected_peers
        .iter()
        .find(|p| (p.connected || p.reachable) && p.device.id.as_str() == trimmed)
    {
        let id = found.device.id.as_str().to_owned();
        return Ok((UiTarget::Peer(id.clone()), id));
    }
    if trimmed.eq_ignore_ascii_case("peer") || trimmed.eq_ignore_ascii_case("remote") {
        let live: Vec<&HubPeerSnapshot> = connected_peers
            .iter()
            .filter(|p| p.connected || p.reachable)
            .collect();
        return match live.as_slice() {
            [only] => {
                let id = only.device.id.as_str().to_owned();
                Ok((UiTarget::Peer(id.clone()), id))
            }
            [] => Err("device_offline: 当前没有已连接的远端设备".to_owned()),
            _ => {
                let ids: Vec<&str> = live.iter().map(|p| p.device.id.as_str()).collect();
                Err(format!(
                    "target_ambiguous: 当前已连接 {} 台设备 [{}]，请通过 --target 指定设备名",
                    live.len(),
                    ids.join(", ")
                ))
            }
        };
    }
    Err(format!("device_offline: 目标设备 `{trimmed}` 当前未连接"))
}

struct BackendState {
    personal: PersonalSpace,
    tea: tea::Tea,
    personal_revision: (u64, u64),
    personal_was_joined: bool,
    in_flight_personal_admissions: usize,
    personal_attempts: HashMap<String, personal::Retry>,
    proxy: UiEventSink,
    config: AppConfig,
    local_device: DeviceInfo,
    local_monitors: Vec<unbezel_proto::MonitorRect>,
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
    relay_node: Option<QuicNode>,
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
    connected_peers: Vec<HubPeerSnapshot>,
    peer_fingerprints: HashMap<String, String>,
    /// Tracks the latest live hub connection `generation` per connected `device_id`.
    peer_generations: HashMap<String, u64>,
    /// Counts active outbound file-send RPCs per `device_id` so metadata auto-sleep never
    /// tears down a relay circuit mid-transfer.
    active_file_sends: HashMap<String, usize>,
    pending_inbound: Vec<PendingInboundSession>,
    next_pending_id: u64,
    session_gen: u64,
    active_focus: String,
    slide_stacks: BTreeMap<usize, Vec<String>>,
    focus_reason: String,
    controlled_by: Option<unbezel_runtime::HostControlStatus>,
    discovered: HashMap<String, PeerCardDto>,
    last_offer: Option<ClipboardOfferDto>,
    parked_shelf: Vec<ParkedShelfDto>,
    shelf_files: Vec<ShelfLandingDto>,
    version_mismatches: Vec<VersionMismatchDto>,
    last_mismatch_toast_ms: HashMap<(String, u16), u64>,
    next_shelf_file_id: u64,
    recent_logs: VecDeque<LogEntryDto>,
    log_store: Arc<UnbezelLogStore>,
    win_elevated_op_lock: Arc<tokio::sync::Mutex<()>>,
    win_elevated_op_seq: u64,
    win_elevated_active_op: Option<u64>,
    updating_for_restart: bool,
    local_update: DeviceUpdateStatus,
    cached_release: Option<AvailableRelease>,
    update_in_flight: bool,
    update_channel: String,
    keep_warm_deadlines: HashMap<u64, time::Instant>,
    trace_watch_gen: Arc<AtomicU64>,
    last_pushed_trace_status: Option<TraceStatus>,
    last_pushed_traffic_summary: Option<RuntimeTrafficSnapshot>,
    relay: relay::RelayState,
    _shortcut_manager: Option<GlobalShortcutManager>,
    app_alert_watcher: Option<AppAlertWatcher>,
    shortcut_warnings: Vec<String>,
    synced_reachable_peers: HashMap<String, String>,
    local_privacy_curtain: PrivacyCurtainState,
    local_display_adapted: bool,
    pending_wan_files:
        HashMap<String, Vec<(crate::state::FileRecipient, Vec<PathBuf>, time::Instant)>>,
    pending_wan_slide: HashMap<String, (String, bool, time::Instant)>,
    usp_stream_stats: BTreeMap<String, UspStreamStatsRecord>,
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
    let config = match AppConfig::load() {
        Ok(config) => config,
        Err(error) => {
            let _ = proxy.send_event(UiPushEvent::Json(json!({
                "type": "toast",
                "data": {"level": "error", "title": "无法读取本机配置", "message": error, "action_tab": null}
            }).to_string()));
            return;
        }
    };
    let (identity, personal) = match personal::open(&config) {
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
    let default_id = config.device_id.clone();
    let desktop = query_desktop();
    let display = desktop.display;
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
    // Only the explicit local permission policy enables remote automation.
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
    let peer_side = parse_edge(&config.peer_side);
    let allow_agent = config.allow_agent;
    let edge_dwell_ms = config.edge_dwell_ms;

    let (mut shortcut_mgr, shortcut_rx) = GlobalShortcutManager::new();
    let mut shortcut_warnings = Vec::new();
    for (id, outcome) in shortcut_mgr.register_defaults() {
        if let ShortcutRegisterOutcome::Unavailable(reason) = outcome {
            let label = match id {
                GlobalShortcutId::SpaceSwitcher => "全局工作区切换器 (Option/Alt + Space)",
                GlobalShortcutId::ToggleWorkspaceMode => "切换工作模式 (Cmd/Ctrl + Shift + M)",
                GlobalShortcutId::Custom(_) => "自定义快捷键",
            };
            shortcut_warnings.push(format!("{label} 暂不可用（{reason}）"));
        }
    }
    let shortcut_tx = internal_tx.clone();
    std::thread::Builder::new()
        .name("unbezel-global-shortcuts".to_owned())
        .spawn(move || {
            while let Ok(ev) = shortcut_rx.recv() {
                if shortcut_tx.send(InternalEvent::GlobalShortcut(ev)).is_err() {
                    break;
                }
            }
        })
        .ok();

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
        personal_revision: (u64::MAX, u64::MAX),
        personal_was_joined: false,
        in_flight_personal_admissions: 0,
        personal_attempts: HashMap::new(),
        proxy,
        config,
        local_device,
        local_monitors: desktop.monitors,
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
        relay_node: None,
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
        connected_peers: Vec::new(),
        peer_fingerprints: HashMap::new(),
        peer_generations: HashMap::new(),
        active_file_sends: HashMap::new(),
        pending_inbound: Vec::new(),
        next_pending_id: 1,
        session_gen: 1,
        active_focus: default_id.clone(),
        slide_stacks: BTreeMap::new(),
        focus_reason: "初始状态".to_owned(),
        controlled_by: None,
        discovered: HashMap::new(),
        last_offer: None,
        parked_shelf: Vec::new(),
        shelf_files: Vec::new(),
        version_mismatches: Vec::new(),
        last_mismatch_toast_ms: HashMap::new(),
        next_shelf_file_id: 1,
        recent_logs: VecDeque::with_capacity(80),
        log_store,
        win_elevated_op_lock: Arc::new(tokio::sync::Mutex::new(())),
        win_elevated_op_seq: 0,
        win_elevated_active_op: None,
        updating_for_restart: false,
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
        update_in_flight: false,
        update_channel: "stable".into(),
        keep_warm_deadlines: HashMap::new(),
        trace_watch_gen: Arc::new(AtomicU64::new(0)),
        last_pushed_trace_status: None,
        last_pushed_traffic_summary: None,
        relay: relay::RelayState::load(),
        _shortcut_manager: Some(shortcut_mgr),
        app_alert_watcher: None,
        shortcut_warnings,
        synced_reachable_peers: HashMap::new(),
        local_privacy_curtain: PrivacyCurtainState::default(),
        local_display_adapted: false,
        pending_wan_files: HashMap::new(),
        pending_wan_slide: HashMap::new(),
        usp_stream_stats: BTreeMap::new(),
        internal_tx,
    };

    st.try_init_platform().await;
    maybe_auto_start_listener(&mut st).await;

    let mut perm_tick = time::interval(Duration::from_secs(2));
    perm_tick.set_missed_tick_behavior(MissedTickBehavior::Skip);

    let mut reconnect_tick = time::interval(Duration::from_millis(500));
    reconnect_tick.set_missed_tick_behavior(MissedTickBehavior::Skip);

    let mut update_tick = background_update_timer(time::Instant::now());

    if st.personal.joined() && !st.personal.is_blocked() {
        st.finalize_post_admit_bootstrap_relay();
    }
    st.refresh_personal();
    st.reconcile_relay_if_effective_changed();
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
    let mut host_wake_lock = unbezel_platform::HostWakeLockController::new();
    let mut last_wake_lock_active: Option<bool> = None;
    if cfg!(target_os = "macos") {
        let active = host_wake_lock.sync(unbezel_platform::HostSleepPolicy::AcPowerOnly, false);
        last_wake_lock_active = Some(active);
        if active {
            st.push_diag_log(
                "info",
                "power",
                "已启用 macOS 插电防系统休眠守卫（屏幕可正常熄灭省电，保持远程随时可唤醒）",
            );
        }
    }
    loop {
        tokio::select! {
            _ = expiry.tick() => st.push_state(),
            cmd = ui_rx.recv() => {
                let Some(cmd) = cmd else {
                    st.stop_local_app_alert_watcher();
                    break;
                };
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
            () = async {
                if let Some(earliest) = st.keep_warm_deadlines.values().copied().min() {
                    time::sleep_until(earliest).await;
                }
            }, if !st.keep_warm_deadlines.is_empty() => {
                let now = time::Instant::now();
                let expired: Vec<u64> = st
                    .keep_warm_deadlines
                    .iter()
                    .filter_map(|(&sid, &dl)| (dl <= now).then_some(sid))
                    .collect();
                for sid in expired {
                    st.keep_warm_deadlines.remove(&sid);
                    if let Some(ref hub) = st.hub_client {
                        let _ = hub.stop_usp_stream(
                            Some(sid),
                            Some("keep-warm idle expired".to_owned()),
                        );
                    }
                }
            }
            _ = update_tick.tick(), if st.config.auto_check_updates => {
                if !st.update_in_flight && !st.updating_for_restart {
                    start_local_update_check(&mut st, false, None);
                }
            }
            _ = reconnect_tick.tick() => {
                st.drive_personal();
                st.drive_relay().await;
                st.sync_reachable_peers_to_hub();
                st.drive_tables();
                if let Some(ref hub) = st.hub_client {
                    // Always forward live platform display state so `DeskHubRuntime::set_screen_active`
                    // remains the single deduplication point (preventing stale asleep state after an
                    // off->on transition between backend polls).
                    let _ = hub.set_screen_active(!unbezel_platform::is_display_asleep());
                }
                if reports != st.personal.report_revision() {
                    reports = st.personal.report_revision();
                    st.push_state();
                }
            }
            _ = perm_tick.tick() => {
                let perms = check_os_permissions();
                if perms.accessibility && !st.platform_ready {
                    st.try_init_platform().await;
                    maybe_auto_start_listener(&mut st).await;
                }
                let desktop = query_desktop();
                let latest_display = desktop.display;
                if latest_display.is_valid() && (latest_display != st.local_device.display || desktop.monitors != st.local_monitors) {
                    st.local_device.display = latest_display;
                    st.local_monitors.clone_from(&desktop.monitors);
                    *st.daemon_state.local_device.write().await = st.local_device.clone();
                    if let Some(ref hub) = st.hub_client {
                        let _ = hub.send(HubCommand::UpdateDesktop(desktop));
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
                if cfg!(target_os = "macos") {
                    let wake_lock_now =
                        host_wake_lock.sync(unbezel_platform::HostSleepPolicy::AcPowerOnly, false);
                    if last_wake_lock_active != Some(wake_lock_now) {
                        last_wake_lock_active = Some(wake_lock_now);
                        let msg = if wake_lock_now {
                            "已启用 macOS 插电防系统休眠守卫（屏幕可正常熄灭省电，保持远程随时可唤醒）"
                        } else {
                            "已释放 macOS 防系统休眠守卫（当前为电池供电，避免后台耗电）"
                        };
                        st.push_diag_log("info", "power", msg);
                    }
                }
                if let Some(hub) = st.hub_client.clone() {
                    let _ = hub.set_screen_active(!unbezel_platform::is_display_asleep());
                    if let Ok(trace_status) = hub.trace_status().await {
                        st.maybe_push_trace_status(trace_status);
                    }
                    if let Ok(traffic) = hub.traffic_summary().await {
                        st.maybe_push_traffic_summary(traffic);
                    }
                } else {
                    st.last_pushed_trace_status = None;
                    st.last_pushed_traffic_summary = None;
                }
            }
        }
    }
}

impl BackendState {
    #[allow(clippy::too_many_lines)]
    async fn try_init_platform(&mut self) {
        if self.platform_ready {
            return;
        }
        let viewer_only =
            std::env::var_os("UNBEZEL_VIEWER_ONLY").is_some_and(|v| !v.is_empty() && v != "0");
        let platform_bundle = if viewer_only {
            self.push_diag_log(
                "info",
                "platform",
                "以 viewer-only 模式初始化网络与串流引擎（本地输入捕获/注入保持关闭）",
            );
            let bundle = start_passive_viewer_platform();
            #[cfg(feature = "verify-stream")]
            let bundle = if unbezel_runtime::verify_stream::enabled() {
                unbezel_platform::PlatformBundle {
                    injector: Arc::new(unbezel_runtime::verify_stream::VirtualInput),
                    ..bundle
                }
            } else {
                bundle
            };
            Ok(bundle)
        } else {
            start_native_platform()
        };
        match platform_bundle {
            Ok(bundle) => match split_platform_bundle(bundle) {
                Ok((services, rx)) => {
                    *self.daemon_state.services.write().await = Some(services.clone());
                    let default_inbox = default_inbox_dir();
                    let mut cfg = HubConfig::new(self.peer_side, default_inbox.clone());
                    cfg.personal_space = Some(self.personal.clone());
                    cfg.file_clipboard = self.config.file_clipboard;
                    cfg.auto_materialize_clipboard_max_bytes = if self.config.auto_sync_clipboard {
                        DEFAULT_DESKTOP_AUTO_CLIPBOARD_MAX_BYTES
                    } else {
                        0
                    };
                    cfg.allow_agent = self.allow_agent;
                    cfg.allow_remote_access = self.config.allow_remote_access;
                    cfg.permission_policy = self.config.permission_policy.clone();
                    cfg.local_fingerprint.clone_from(&self.fingerprint);
                    cfg.owner_label.clone_from(&self.config.owner_label);
                    cfg.table_drawer_edge = self.tea.drawer_edge(&self.config);
                    cfg.engine_config.resistance.dwell_ms = self.edge_dwell_ms;
                    cfg.log_store = Some(Arc::clone(&self.log_store));
                    cfg.wan_relay_control = self.build_relay_endpoint();
                    cfg.workspace_mode = self.config.workspace_mode.to_runtime();
                    cfg.allow_privacy_curtain = self.config.allow_privacy_curtain;
                    cfg.lock_on_remote_disconnect = self.config.lock_on_remote_disconnect;
                    if std::env::var_os("UNBEZEL_SYNTHETIC_CAPTURE")
                        .is_some_and(|v| !v.is_empty() && v != "0")
                    {
                        cfg.usp_capture_mode = unbezel_runtime::UspCaptureMode::Synthetic;
                    }
                    match DeskHubRuntime::spawn(self.local_device.clone(), services, rx, cfg) {
                        Ok(mut handle) => {
                            let client = handle.client();
                            let _ = client.set_slide_override_modifier(Some(KeyCode::AltLeft));
                            if !self.local_monitors.is_empty() {
                                let _ = client.send(HubCommand::UpdateDesktop(
                                    unbezel_platform::DesktopGeometry {
                                        display: self.local_device.display,
                                        monitors: self.local_monitors.clone(),
                                    },
                                ));
                            }
                            if self.inbox_dir != default_inbox {
                                let _ = client.send(HubCommand::SetInboxDir {
                                    path: self.inbox_dir.clone(),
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
                            if let Some(hub) = self.hub_client.clone() {
                                if let Ok(ts) = hub.trace_status().await {
                                    self.maybe_push_trace_status(ts);
                                }
                                if let Ok(traffic) = hub.traffic_summary().await {
                                    self.maybe_push_traffic_summary(traffic);
                                }
                            }
                            self.sync_all_peer_slide_modes();
                            self.sync_reachable_peers_to_hub();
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
        if !cfg!(target_os = "windows") {
            return;
        }
        if self.updating_for_restart || self.win_elevated_active_op.is_some() {
            return;
        }
        let op_id = self.alloc_win_elevated_op();
        let tx = self.internal_tx.clone();
        let op_lock = Arc::clone(&self.win_elevated_op_lock);
        let auto_connect_legacy = self.config.win_elevated_input;
        tokio::spawn(async move {
            let _guard = op_lock.lock().await;
            let (status, result) = tokio::task::spawn_blocking(move || {
                let st = refresh_windows_elevated_input_status();
                if st.process_elevated || st.helper_connected {
                    return (st, Ok(()));
                }
                // Always auto-connect when `UnbezelInputService` (LocalSystem) is installed so
                // perMachine installer builds get zero-click Administrator & UAC window control.
                if st.service_installed {
                    let res = connect_windows_elevated_input().map_err(|e| e.to_string());
                    return (refresh_windows_elevated_input_status(), res);
                }
                if !auto_connect_legacy {
                    return (st, Ok(()));
                }
                if !st.task_installed {
                    return (
                        st,
                        Err("未找到管理员输入服务或任务计划，请在「系统权限」重新开启".to_owned()),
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
        let mut changed = self.tea.clear_transfer_labels(std::time::Instant::now());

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
            let device_id = item.device_id.clone();
            let fingerprint = item.fingerprint.clone();
            item.close_and_revoke("remote closed pending inbound");
            self.push_log(
                "info",
                &format!("待确认接入请求已由对端关闭：{device_id}（配对码 {fingerprint}）"),
            );
            changed = true;
        }
        for item in expired {
            let device_id = item.device_id.clone();
            let fingerprint = item.fingerprint.clone();
            item.close_and_revoke("inbound approval timed out");
            self.push_log(
                "warn",
                &format!("未确认接入请求已超时关闭：{device_id}（配对码 {fingerprint}）"),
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
                        pending.close_and_revoke("temporary pairing window expired");
                    }
                    self.reconcile_relay_presence_card();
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

    fn peer_display_name(&self, id: &DeviceId) -> String {
        if let Some(peer) = self.connected_peers.iter().find(|p| p.device.id == *id) {
            let trimmed = peer.device.name.trim();
            if !trimmed.is_empty() {
                return trimmed.to_owned();
            }
        }
        if let Some(fp) = self.peer_fingerprints.get(id.as_str())
            && let Some(member) = self
                .personal
                .devices()
                .into_iter()
                .find(|d| d.fingerprint == *fp)
        {
            let trimmed = member.name.trim();
            if !trimmed.is_empty() {
                return trimmed.to_owned();
            }
        }
        id.as_str().to_owned()
    }

    fn submit_screen_edit(
        &mut self,
        id: &str,
        generation: u64,
        expected_fp: Option<&str>,
        expected_admission: Option<String>,
        command: HubCommand,
    ) {
        let Some(peer) = self
            .connected_peers
            .iter()
            .find(|p| p.device.id.as_str() == id && self.is_screen_peer(p))
            .cloned()
        else {
            self.push_toast("warn", "屏幕已断开", "连接已变化，请重新选择屏幕。", None);
            return;
        };
        if peer.generation != generation {
            self.push_toast("warn", "屏幕已断开", "连接已变化，请重新选择屏幕。", None);
            return;
        }
        let Some(hub) = &self.hub_client else {
            return;
        };
        if generation == 0 {
            let Some(fp_pinned) = expected_fp
                .map(|s| s.trim().to_ascii_lowercase())
                .filter(|s| !s.is_empty())
            else {
                self.push_toast("warn", "设备成员状态已变化", "请刷新后重试。", None);
                return;
            };
            let Some(admission_pinned) = expected_admission.filter(|a| !a.is_empty()) else {
                self.push_toast("warn", "设备成员状态已变化", "请刷新后重试。", None);
                return;
            };
            let cur_fp = peer.fingerprint.trim().to_ascii_lowercase();
            let cur_admission = self.personal.member_admission(&fp_pinned);
            if cur_fp != fp_pinned || cur_admission.as_deref() != Some(admission_pinned.as_str()) {
                self.push_toast("warn", "设备成员状态已变化", "请重新选择屏幕后调整。", None);
                return;
            }
            let _ = hub.send(HubCommand::IfCurrentUnconnected {
                device: DeviceId::new(id),
                fingerprint: fp_pinned,
                admission: admission_pinned,
                command: Box::new(command),
            });
        } else {
            let _ = hub.send(HubCommand::IfCurrent {
                device: DeviceId::new(id),
                generation,
                command: Box::new(command),
            });
        }
    }

    fn derived_mode(&self) -> &'static str {
        if self.connected_peers.iter().any(|p| p.connected) {
            "connected"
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

    fn maybe_push_trace_status(&mut self, status: TraceStatus) {
        let changed = self.last_pushed_trace_status.as_ref().is_none_or(|prev| {
            status.active
                || prev.active != status.active
                || prev.always_on != status.always_on
                || prev.anomaly_count != status.anomaly_count
                || prev.freeze_pending != status.freeze_pending
                || prev.last_anomaly_ts_ms != status.last_anomaly_ts_ms
                || prev.last_anomaly_reason != status.last_anomaly_reason
                || (prev.sample_count > 0) != (status.sample_count > 0)
                || (prev.sample_count / 32) != (status.sample_count / 32)
        });
        if changed {
            self.push_event(
                "trace_status",
                &serde_json::to_value(&status).unwrap_or_else(|_| json!({})),
            );
            self.last_pushed_trace_status = Some(status);
        }
    }

    fn maybe_push_traffic_summary(&mut self, summary: RuntimeTrafficSnapshot) {
        if self.last_pushed_traffic_summary.as_ref() != Some(&summary) {
            self.push_event(
                "traffic_summary",
                &serde_json::to_value(&summary).unwrap_or_else(|_| json!({})),
            );
            self.last_pushed_traffic_summary = Some(summary);
        }
    }

    fn push_tray_sync(&self) {
        let count = self.connected_peers.iter().filter(|p| p.connected).count();
        let reachable_count = self
            .connected_peers
            .iter()
            .filter(|p| p.connected || p.reachable)
            .count();
        let pending = self.pending_inbound.len() + usize::from(self.tea.invitation.is_some());
        let status_text = if pending > 0 {
            format!("Unbezel · 有 {pending} 条待确认请求")
        } else if reachable_count > 0 {
            format!(
                "Unbezel · {} 台可达 · {}",
                reachable_count,
                self.config.workspace_mode.label_zh()
            )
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
        } else if reachable_count > 0 {
            format!(
                "Unbezel — {} 台设备可达 · {}（焦点：{}）",
                reachable_count,
                self.config.workspace_mode.label_zh(),
                self.active_focus
            )
        } else if let Some(ref addr) = self.listen_addr {
            format!("Unbezel — 局域网可被发现 ({addr})")
        } else {
            "Unbezel — 点击打开主窗口".to_owned()
        };
        let reachable_peers = build_tray_reachable_peers(&self.connected_peers, |fp| {
            self.personal.allows(&fp.to_ascii_lowercase())
        });
        let (update_available_version, update_in_progress) = self.tray_update_summary();
        let _ = self.proxy.send_event(UiPushEvent::TraySync(TraySnapshot {
            status_text,
            tooltip,
            listening: self.listening,
            connected_count: count,
            minimize_to_tray: self.config.minimize_to_tray,
            update_available_version,
            update_in_progress,
            workspace_mode: self.config.workspace_mode,
            reachable_peers,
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

    fn is_screen_peer(&self, peer: &HubPeerSnapshot) -> bool {
        if !peer.device.role.accepts_edge_crossing() {
            return false;
        }
        let fp = peer.fingerprint.trim().to_ascii_lowercase();
        !fp.is_empty() && self.personal.allows(&fp)
    }

    fn sync_peer_slide_mode(&self, device_id: &str, fingerprint: Option<&str>) {
        let Some(ref hub) = self.hub_client else {
            return;
        };
        let resolved_fp = fingerprint
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
            .or_else(|| self.peer_fingerprint_for_device(device_id));
        let via_wan = self.connected_peers.iter().any(|p| {
            p.connected && p.device.id.as_str() == device_id && p.connection_path.is_wan()
        }) || resolved_fp
            .as_deref()
            .is_some_and(|f| self.relay.relayed_fps.contains(&f.to_ascii_lowercase()));
        let mode = self.effective_crossing_mode(device_id, resolved_fp.as_deref(), via_wan);
        let _ = hub.set_peer_crossing_mode(DeviceId::new(device_id), mode);
    }

    fn sync_all_peer_slide_modes(&self) {
        for peer in &self.connected_peers {
            if !peer.connected && !peer.reachable {
                continue;
            }
            self.sync_peer_slide_mode(peer.device.id.as_str(), Some(peer.fingerprint.as_str()));
        }
    }

    fn default_dormant_display(platform: Platform) -> DisplaySpec {
        match platform {
            Platform::Android | Platform::Ios => {
                DisplaySpec::from_diagonal_inches(1170, 2532, 6.1, 3.0)
            }
            Platform::MacOs => DisplaySpec::from_diagonal_inches(2880, 1800, 14.2, 2.0),
            Platform::Windows | Platform::Linux => {
                DisplaySpec::from_diagonal_inches(1920, 1080, 24.0, 1.0)
            }
        }
    }

    /// Synchronizes WAN-reachable personal peers (`wan_peers` in `reachable` / `connecting`) into
    /// `DeskHubRuntime` via `upsert_reachable_peer` / `remove_reachable_peer` so they appear
    /// seamlessly in the 2D Workspace canvas and edge portals without ever entering "附近设备".
    fn sync_reachable_peers_to_hub(&mut self) {
        let Some(hub) = self.hub_client.clone() else {
            return;
        };
        let mut desired: HashMap<String, (DeviceInfo, String)> = HashMap::new();
        if !self.personal.is_blocked() {
            let members = self.personal.devices();
            let mut name_counts: HashMap<&str, usize> = HashMap::new();
            for m in &members {
                if !m.paused {
                    *name_counts.entry(m.name.as_str()).or_insert(0) += 1;
                }
            }
            let mut used_ids: HashSet<String> = HashSet::new();
            used_ids.insert(self.local_device.id.as_str().to_owned());
            for p in &self.connected_peers {
                if p.connected {
                    used_ids.insert(p.device.id.as_str().to_owned());
                }
            }
            for member in &members {
                if member.paused {
                    continue;
                }
                let fp_lower = member.fingerprint.trim().to_ascii_lowercase();
                if fp_lower.is_empty() {
                    continue;
                }
                let is_connected = self
                    .connected_peers
                    .iter()
                    .any(|p| p.connected && p.fingerprint.eq_ignore_ascii_case(&fp_lower));
                let wan_active = self
                    .relay
                    .wan_peers
                    .get(&fp_lower)
                    .is_some_and(|w| matches!(w.status.as_str(), "reachable" | "connecting"));
                if wan_active && !is_connected {
                    let dev_id_str = if name_counts.get(member.name.as_str()).copied().unwrap_or(0)
                        <= 1
                        && !used_ids.contains(&member.name)
                    {
                        member.name.clone()
                    } else {
                        let tag = PeerFingerprint::from_hex(&fp_lower)
                            .map_or_else(|| fp_lower.chars().take(8).collect(), |p| p.short_code());
                        let cand = format!("{} ({tag})", member.name);
                        if used_ids.contains(&cand) {
                            let long_tag: String = fp_lower.chars().take(12).collect();
                            format!("{} ({long_tag})", member.name)
                        } else {
                            cand
                        }
                    };
                    used_ids.insert(dev_id_str.clone());
                    let display = self.personal.member_geometry(&fp_lower).map_or_else(
                        || Self::default_dormant_display(member.platform),
                        |(d, _)| d,
                    );
                    let dev = DeviceInfo::new(
                        DeviceId::new(dev_id_str.as_str()),
                        member.name.clone(),
                        member.platform,
                        DeviceRole::Control,
                        display,
                        DeviceCapabilities::desktop_full(),
                    );
                    desired.insert(fp_lower.clone(), (dev, fp_lower));
                }
            }
        }

        let ReachablePeerSyncPlan {
            removals: stale_removals,
            upserts: new_upserts,
        } = plan_reachable_peer_sync(&self.synced_reachable_peers, desired);

        // Always remove stale entries from both `synced_reachable_peers` and `DeskHubRuntime`
        // (including peers that just transitioned to connected!), so `hub.dormant_peers` never
        // retains an outdated record that would resurrect a ghost dormant peer after disconnect
        // if WAN presence already dropped while connected.
        for (fp, dev_id) in stale_removals {
            self.synced_reachable_peers.remove(&fp);
            let _ = hub.remove_reachable_peer(DeviceId::new(dev_id.as_str()));
        }

        // Upsert newly WAN-reachable peers into the spatial hub.
        for (fp, device, full_fp) in new_upserts {
            let dev_id = device.id.as_str().to_owned();
            if hub
                .upsert_reachable_peer(device, full_fp, None, None)
                .is_ok()
            {
                self.synced_reachable_peers.insert(fp, dev_id);
            }
        }
    }

    fn apply_workspace_mode(&mut self, mode: WorkspaceMode, show_toast: bool) {
        let pref = WorkspaceModePref::from_runtime(mode);
        let changed = self.config.workspace_mode != pref;
        self.config.workspace_mode = pref;
        if changed {
            let _ = self.persist_config();
        }
        if let Some(ref hub) = self.hub_client {
            let _ = hub.set_workspace_mode(mode);
        }
        if show_toast {
            let (title, body) = match mode {
                WorkspaceMode::Portable => (
                    "已切换至随身态",
                    "所有邻屏边缘穿越均自动滑入本屏，不再误入视线外物理显示器。",
                ),
                WorkspaceMode::Desk => (
                    "已切换至同桌态",
                    "局域网实体邻屏恢复直接跨屏，按住 Option/Alt 推边可临时滑入。",
                ),
            };
            self.push_toast("ok", title, body, None);
        }
        self.push_log("info", &format!("工作模式已切换为「{}」", pref.label_zh()));
        self.push_state();
    }

    fn flush_pending_wan_actions(&mut self) {
        let now = time::Instant::now();
        let ttl = Duration::from_secs(35);
        self.pending_wan_files.retain(|_, list| {
            list.retain(|(_, _, at)| now.saturating_duration_since(*at) <= ttl);
            !list.is_empty()
        });
        self.pending_wan_slide
            .retain(|_, (_, _, at)| now.saturating_duration_since(*at) <= ttl);

        // Flush any queued file drops whose target peer just finished connecting via WAN.
        let ready_fps: Vec<(String, String)> = self
            .pending_wan_files
            .keys()
            .filter_map(|fp| {
                self.connected_peers
                    .iter()
                    .find(|p| p.connected && p.fingerprint.eq_ignore_ascii_case(fp))
                    .map(|p| (fp.clone(), p.device.id.as_str().to_owned()))
            })
            .collect();
        for (fp, actual_id) in ready_fps {
            if let Some(entries) = self.pending_wan_files.remove(&fp) {
                for (mut recipient, paths, _) in entries {
                    recipient.id.clone_from(&actual_id);
                    recipient.fingerprint = fp.to_ascii_uppercase();
                    send_files_to_pinned_peer(self, recipient, paths);
                }
            }
        }

        // Flush any queued explicit workspace entries (slide-in or window) for newly connected peers.
        let ready_entries: Vec<(String, String)> = self
            .pending_wan_slide
            .keys()
            .filter_map(|fp| {
                self.connected_peers
                    .iter()
                    .find(|p| p.connected && p.fingerprint.eq_ignore_ascii_case(fp))
                    .map(|p| (fp.clone(), p.device.id.as_str().to_owned()))
            })
            .collect();
        for (fp, actual_id) in ready_entries {
            if let Some((_, as_window, _)) = self.pending_wan_slide.remove(&fp) {
                let connected_peer = self
                    .connected_peers
                    .iter()
                    .find(|p| p.connected && p.device.id.as_str() == actual_id)
                    .cloned();
                let is_asleep = connected_peer.as_ref().is_some_and(|p| p.screen_off);
                if is_asleep {
                    if let Some(ref hub) = self.hub_client {
                        let _ =
                            hub.wake_remote_display(DeviceId::new(actual_id.as_str()), !as_window);
                    }
                } else if as_window {
                    self.push_event("open_remote_viewer", &json!({ "device_id": actual_id }));
                } else if let Some(ref hub) = self.hub_client {
                    let is_slide = self.config.workspace_mode.is_portable()
                        || connected_peer
                            .as_ref()
                            .is_some_and(|p| p.crossing_mode == CrossingMode::SlideScreen)
                        || self.effective_crossing_mode(
                            &actual_id,
                            Some(fp.as_str()),
                            connected_peer
                                .as_ref()
                                .is_some_and(|p| p.connection_path.is_wan()),
                        ) == CrossingMode::SlideScreen;
                    if !is_slide {
                        let _ = hub.set_slide_override_active(true);
                    }
                    let _ = hub.send(HubCommand::FocusDevice {
                        target: DeviceId::new(actual_id.as_str()),
                    });
                    if !is_slide {
                        let _ = hub.set_slide_override_active(false);
                    }
                }
            }
        }
    }

    /// Merges pure-LAN `self.discovered` with same-relay `self.relay.discovered_peers` for UI and
    /// IPC projection, deduplicating by short pairing code while preserving `self.discovered` for
    /// LAN reconnects and `auto_upgrade_lan`.
    fn merged_discovered_peers(&self) -> Vec<PeerCardDto> {
        let mut peers: Vec<PeerCardDto> = self.discovered.values().cloned().collect();
        let mut seen_codes: HashSet<String> = peers
            .iter()
            .map(|p| p.fingerprint.trim().to_ascii_uppercase())
            .filter(|c| !c.is_empty())
            .collect();
        let member_fps: HashSet<String> = if self.personal.is_blocked() {
            HashSet::new()
        } else {
            self.personal
                .devices()
                .into_iter()
                .map(|d| d.fingerprint.trim().to_ascii_lowercase())
                .filter(|fp| !fp.is_empty())
                .collect()
        };
        for (fp_lower, card) in &self.relay.discovered_peers {
            if member_fps.contains(fp_lower) || self.personal.allows(fp_lower) {
                continue;
            }
            let code_upper = card.fingerprint.trim().to_ascii_uppercase();
            if code_upper.is_empty() || !seen_codes.insert(code_upper) {
                continue;
            }
            peers.push(card.clone());
        }
        peers.sort_by(|a, b| {
            a.id.cmp(&b.id)
                .then_with(|| a.fingerprint.cmp(&b.fingerprint))
        });
        peers
    }

    #[allow(clippy::too_many_lines)]
    fn state_snapshot_json(&self) -> Value {
        let p = check_os_permissions();
        let peers = self.merged_discovered_peers();
        let lan_ip = unbezel_transport::discovery::detect_local_lan_ipv4()
            .map_or_else(|| "127.0.0.1".to_owned(), |ip| ip.to_string());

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
            })
            .collect();

        let mut snapshot = json!({
            "os": std::env::consts::OS,
            "app_version": APP_VERSION,
            "protocol_version": PROTOCOL_VERSION,
            "version_mismatches": self.version_mismatches,
            "local_device": self.local_device,
            "local_monitors": self.local_monitors,
            "fingerprint": self.fingerprint,
            "owner_label": self.config.owner_label,
            "circles": [],
            "shared_table_items": [],
            "table_drawer_edge": self.config.table_drawer_edge,
            "table_drawer_mode": self.config.table_drawer_mode,
            "table_item_positions": {},
            "lan_ip": lan_ip,
            "peer_side": format!("{:?}", self.peer_side).to_ascii_lowercase(),
            "allow_agent": self.allow_agent,
            "edge_dwell_ms": self.edge_dwell_ms,
            "auto_listen": self.config.auto_listen,
            "minimize_to_tray": self.config.minimize_to_tray,
            "auto_sync_clipboard": self.config.auto_sync_clipboard,
            "file_clipboard": self.config.file_clipboard,
            "otp_hud_hide_digits": self.config.otp_hud_hide_digits,
            "otp_hud_sound": self.config.otp_hud_sound,
            "ctl_port": self.ctl_port,
            "control_file": default_control_path().display().to_string(),
            "cli_path": self.cli_path,
            "inbox_dir": self.inbox_dir.display().to_string(),
            "mode": self.derived_mode(),
            "listening": self.listening,
            "listen_addr": self.listen_addr,
            "listen_error": self.listen_error,
            "connected_peers": self.connected_peers,
            "personal_devices": self.personal.devices(),
            "personal_joined": self.personal.joined(),
            "personal_blocked": self.personal.is_blocked(),
            "pending_removals": self.personal.pending_receipts().len(),
            "peer_fingerprints": self.peer_fingerprints,
            "slide_screen_peers": self.config.slide_screen_peers,
            "slide_stacks": self.slide_stacks,
            "workspace_mode": self.config.workspace_mode,
            "slide_audio_follow": self.config.slide_audio_follow,
            "allow_privacy_curtain": self.config.allow_privacy_curtain,
            "lock_on_remote_disconnect": self.config.lock_on_remote_disconnect,
            "local_privacy_curtain": self.local_privacy_curtain,
            "local_display_adapted": self.local_display_adapted,
            "adaptive_resolution_peers": self.config.adaptive_resolution_peers,
            "shortcut_warnings": self.shortcut_warnings,
            "require_trusted_pairing": self.config.require_trusted_pairing,
            "temp_pairing_remaining_secs": self.temp_pairing_remaining_secs(now_epoch_ms()),
            "permission_policy": self.config.permission_policy,
            "ssh_hosts": list_ssh_hosts(),
            "callers": self.daemon_state.audit.list_callers(),
            "activity_records": self.daemon_state.audit.recent_activity(40),
            "pending_inbound": pending_inbound,
            "pending_circle_invites": [],
            "pending_outbound_circle_invites": [],
            "active_focus": self.active_focus,
            "focus_reason": self.focus_reason,
            "controlled_by": self.controlled_by,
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
            "relay": self.relay_settings_snapshot(),
            "relay_status": self.relay.status,
            "wan_peers": self.relay.wan_peers,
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
        if let Some(obj) = snapshot.as_object_mut() {
            obj.insert(
                "cross_device_notify_receive".to_owned(),
                json!(self.config.cross_device_notify_receive),
            );
            obj.insert(
                "cross_device_notify_send".to_owned(),
                json!(self.config.cross_device_notify_send),
            );
            obj.insert(
                "cross_device_notify_sound".to_owned(),
                json!(self.config.cross_device_notify_sound),
            );
            obj.insert(
                "cross_device_notify_muted_apps".to_owned(),
                json!(self.config.cross_device_notify_muted_apps),
            );
            obj.insert(
                "physical_screen_peers".to_owned(),
                json!(self.config.physical_screen_peers),
            );
        }
        self.tea.add_to(&mut snapshot);
        snapshot
    }

    fn push_state(&self) {
        self.push_event("state", &self.state_snapshot_json());
        self.push_tray_sync();
    }

    /// Resolves `(peer_name, peer_is_mobile)` for an incoming
    /// `HubNotification::PeerNotificationReceived` before forwarding to `push_peer_notification_hud`.
    pub(crate) fn resolve_peer_notify_meta(&self, peer_id: &str) -> (String, bool) {
        resolve_peer_notify_meta_from(&self.connected_peers, &self.personal.devices(), peer_id)
    }

    /// Fast-path suppression + memory-only UI push for `HubNotification::PeerNotificationReceived`.
    ///
    /// Performs backend-side suppression (`cross_device_notify_receive`, muted apps, active
    /// focus, local self) before waking the UI thread; the UI frontend additionally suppresses
    /// when the user is actively viewing the peer in a standalone remote viewer, slide viewport,
    /// or phone drawer and plays the optional notification chime only when actually displayed.
    pub(crate) fn push_peer_notification_hud(&self, event: NotifyHudEvent) -> bool {
        push_peer_notification_hud_to(
            &self.config,
            self.local_device.id.as_str(),
            &self.active_focus,
            &self.proxy,
            event,
        )
    }

    /// Forwards `HubNotification::PeerNotificationDismissed` to the HUD.
    pub(crate) fn push_peer_notification_dismiss(&self, event: NotifyHudDismissEvent) {
        let _ = self.proxy.send_event(UiPushEvent::NotifyHudDismiss(event));
    }

    fn handle_peer_notification_received(
        &self,
        from: &DeviceId,
        notification: DeviceNotification,
    ) -> bool {
        let (peer_name, peer_is_mobile) = self.resolve_peer_notify_meta(from.as_str());
        let event = NotifyHudEvent {
            notification_id: notification.notification_id,
            peer_id: from.as_str().to_owned(),
            peer_name,
            peer_is_mobile,
            app_id: notification.app_id,
            app_name: notification.app_name,
            summary: notification.summary,
            unread_count: notification.unread_count,
        };
        self.push_peer_notification_hud(event)
    }

    fn handle_peer_notification_dismissed(
        &self,
        from: &DeviceId,
        dismiss: &DeviceNotificationDismiss,
    ) -> bool {
        let Some(ev) = notification_dismiss_to_hud_event(from.as_str(), dismiss) else {
            return false;
        };
        self.push_peer_notification_dismiss(ev);
        true
    }

    /// Starts or stops `unbezel_platform::AppAlertWatcher` whenever
    /// `self.config.cross_device_notify_send` changes or the backend initializes.
    fn sync_local_app_alert_watcher(&mut self) {
        if !self.config.cross_device_notify_send || !supports_local_app_alerts() {
            self.stop_local_app_alert_watcher();
            return;
        }
        if self.app_alert_watcher.is_some() {
            return;
        }
        let tx = self.internal_tx.clone();
        let callback = Arc::new(move |ev: LocalAppAlertEvent| {
            let _ = tx.send(InternalEvent::LocalAppAlert(ev));
        });
        match AppAlertWatcher::start_with_callback(AppAlertWatcherConfig::default(), callback) {
            Ok(watcher) => {
                let backend = watcher.backend_name();
                self.app_alert_watcher = Some(watcher);
                self.push_diag_log(
                    "info",
                    "notify",
                    &format!("已启动本机跨设备应用提醒监听（{backend}，仅同步应用元数据）"),
                );
            }
            Err(e) => {
                self.push_diag_log("warn", "notify", &format!("启动本机应用提醒监听失败：{e}"));
            }
        }
    }

    fn stop_local_app_alert_watcher(&mut self) {
        if let Some(mut watcher) = self.app_alert_watcher.take() {
            watcher.stop();
        }
    }

    fn handle_local_app_alert_event(&self, event: LocalAppAlertEvent) -> bool {
        let Some(ref hub) = self.hub_client else {
            return false;
        };
        dispatch_local_app_alert_to_hub(&self.config, hub, event, now_epoch_ms())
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
            pending.close_and_revoke("listener paused");
        }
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
        self.reconcile_relay_presence_card();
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
            QuicConfig {
                require_signed_links: true,
                ..QuicConfig::mesh()
            },
        )
        .map_err(|e| format!("创建本地网络端点失败: {e}"))?;
        self.client_node = Some(node.clone());
        Ok(node)
    }

    /// Dedicated QUIC configuration for WAN relay sessions.
    ///
    /// Relay handshakes assign client/server roles deterministically by fingerprint ordering,
    /// so `accept_personal_links` must be enabled on both ends while keeping table links disabled.
    pub(super) fn relay_node_quic_config() -> QuicConfig {
        QuicConfig {
            require_signed_links: true,
            accept_personal_links: true,
            accept_table_links: false,
            ..QuicConfig::mesh()
        }
    }

    pub(super) fn ensure_relay_node(&mut self) -> Result<QuicNode, String> {
        if let Some(ref node) = self.relay_node {
            return Ok(node.clone());
        }
        let node = QuicNode::bind(
            SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
            self.local_device.clone(),
            self.identity.clone(),
            self.trust_store.clone(),
            Self::relay_node_quic_config(),
        )
        .map_err(|e| format!("创建跨网中继端点失败: {e}"))?;
        self.relay_node = Some(node.clone());
        Ok(node)
    }

    fn disconnect_all_peers(&mut self) {
        self.personal_attempts.clear();
        self.in_flight_personal_admissions = 0;
        self.session_gen = self.session_gen.saturating_add(1);
        for pending in self.pending_inbound.drain(..) {
            pending.close_and_revoke("session stopped");
        }
        self.close_retired_listener_nodes();
        if let Some(ref hub) = self.hub_client {
            let ids: Vec<DeviceId> = self
                .connected_peers
                .iter()
                .filter(|p| p.connected)
                .map(|p| p.device.id.clone())
                .collect();
            for device_id in ids {
                let _ = hub.send(HubCommand::RemovePeer { device_id });
            }
        }
        // Retain all non-connected snapshots (both WAN-dormant and offline placeholders) so
        // stopping live sessions never blanks a dormant-only or offline-only 2D canvas.
        self.connected_peers.retain(|p| !p.connected);
        self.peer_fingerprints.clear();
        self.peer_generations.clear();
        self.active_file_sends.clear();
        self.peer_listener_gen.clear();
        self.parked_shelf.clear();
        self.clear_relay_transient_state();
        self.sync_reachable_peers_to_hub();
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
            ..DiscoveryProfile::default()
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

    fn clear_pending_inbound_for_fp(&mut self, fp: &str, close_reason: &str) -> usize {
        let mut removed = 0usize;
        let mut kept = Vec::with_capacity(self.pending_inbound.len());
        for item in self.pending_inbound.drain(..) {
            if item.fingerprint.eq_ignore_ascii_case(fp) {
                item.close_and_revoke(close_reason);
                removed += 1;
            } else {
                kept.push(item);
            }
        }
        self.pending_inbound = kept;
        removed
    }

    fn enqueue_pending_inbound(
        &mut self,
        session: PeerSession,
        listener_gen: Option<u64>,
        remote_addr: String,
        relay_lease: Option<(u64, u32, unbezel_transport::RelayControlEndpoint)>,
    ) {
        let peer_id = session.remote_device().id.as_str().to_owned();
        let platform = session.remote_device().platform;
        let fp = session.remote_fingerprint().short_code();
        let reusable_id = self
            .pending_inbound
            .iter()
            .find(|p| {
                p.session.remote_fingerprint() == session.remote_fingerprint()
                    && p.session.personal_link() == session.personal_link()
                    && p.device_id == peer_id
            })
            .map(|p| p.pending_id.clone());
        let replaced_existing =
            self.clear_pending_inbound_for_fp(&fp, "replaced by newer inbound request") > 0;
        let pending_id = reusable_id.unwrap_or_else(|| {
            let id = format!("p{}", self.next_pending_id);
            self.next_pending_id = self.next_pending_id.saturating_add(1);
            id
        });
        if self.pending_inbound.len() >= 8 {
            let evicted = self.pending_inbound.remove(0);
            evicted.close_and_revoke("too many pending inbound peers");
        }
        self.pending_inbound.push(PendingInboundSession {
            pending_id,
            listener_gen,
            device_id: peer_id.clone(),
            platform,
            fingerprint: fp.clone(),
            remote_addr,
            received_at_ms: now_epoch_ms(),
            relay_lease,
            session,
        });
        if !replaced_existing {
            let _ = self.proxy.send_event(UiPushEvent::AttentionPendingInbound);
        }
        self.push_log(
            "warn",
            &format!("收到未知设备「{peer_id}」（配对码 {fp}）的接入请求，等待人工确认"),
        );
        if !replaced_existing {
            self.push_toast(
                "warn",
                &format!("新设备「{peer_id}」请求接入"),
                &format!("配对码 {fp} · 尚未激活会话，请在顶部横幅核对后点击允许。"),
                Some("desk"),
            );
        }
        self.push_state();
    }

    fn activate_peer_session(&mut self, session: PeerSession, inbound_listener_gen: Option<u64>) {
        if !self.admit_peer_session(&session) {
            return;
        }
        self.register_peer_session(&session, inbound_listener_gen);
        if let Some(ref hub) = self.hub_client {
            let _ = hub.send(HubCommand::AddPeer {
                session,
                preferred_edge: Some(self.peer_side),
                origin_mm: None,
            });
        }
    }

    /// Closes `session` and returns `false` unless it belongs to one of the user's own devices.
    fn admit_peer_session(&mut self, session: &PeerSession) -> bool {
        let peer_id = session.remote_device().id.as_str().to_owned();
        let fp = session.peer_key();
        if session.is_closed()
            || session.personal_link().is_none()
            || !self.personal.allows(&fp)
            || self
                .peer_fingerprints
                .get(&peer_id)
                .is_some_and(|old| !old.eq_ignore_ascii_case(&fp))
        {
            let fp_lower = fp.to_ascii_lowercase();
            self.relay.metadata_sync_sessions.remove(&fp_lower);
            self.relay.deferred_tea_sessions.remove(&fp_lower);
            self.relay.inbound_on_demand_fps.remove(&fp_lower);
            if let unbezel_transport::ConnectionPath::Relay { circuit_id, .. } =
                session.connection_path()
            {
                self.revoke_pending_relay_circuit_if_matches(&fp_lower, circuit_id);
            }
            session.close("identity changed or personal admission required");
            return false;
        }
        true
    }

    /// Everything that follows the peer's connection, apart from the hub itself.
    fn register_peer_session(&mut self, session: &PeerSession, inbound_listener_gen: Option<u64>) {
        let peer_id = session.remote_device().id.as_str().to_owned();
        let fp = session.peer_key();
        let code = session.remote_fingerprint().short_code();
        let _ = self.clear_pending_inbound_for_fp(&code, "peer session activated");
        self.version_mismatches.retain(|m| m.peer_id != peer_id);
        self.peer_fingerprints.insert(peer_id.clone(), fp.clone());
        if let Some(lgen) = inbound_listener_gen {
            self.peer_listener_gen.insert(peer_id.clone(), lgen);
        } else {
            self.peer_listener_gen.remove(&peer_id);
        }
        if let Some(ref hub) = self.hub_client {
            let via_relay = session.via_relay();
            let via_wan = session.connection_path().is_wan();
            let fp_lower = fp.to_ascii_lowercase();
            if via_relay {
                self.relay.relayed_fps.insert(fp_lower.clone());
            } else {
                self.relay.relayed_fps.remove(&fp_lower);
            }
            // Defer shared-table attachment during outbound silent metadata-sync relay circuits so
            // small layout edits never trigger full shared-table record replication over relay.
            let defer_tea = via_relay
                && self.config.relay.on_demand_only
                && self.relay.metadata_sync_sessions.contains_key(&fp_lower);
            if defer_tea {
                self.relay
                    .deferred_tea_sessions
                    .insert(fp_lower, session.clone());
            } else {
                self.relay.deferred_tea_sessions.remove(&fp_lower);
                self.tea.engine.attach(session.clone());
            }
            let policy = self.build_personal_peer_policy(via_wan);
            // Apply per-peer isolation/role policy BEFORE AddPeer so Pocket role and
            // clipboard isolation (including sync_clipboard_over_wan) are active from frame 0.
            let _ = hub.set_peer_policy(DeviceId::new(peer_id.as_str()), policy);
            let mode = self.effective_crossing_mode(&peer_id, Some(&fp), via_wan);
            let _ = hub.set_peer_crossing_mode(DeviceId::new(peer_id.as_str()), mode);
        }
    }
}

#[allow(clippy::too_many_lines)]
async fn handle_ui_command(st: &mut BackendState, cmd: UiCommand) {
    match cmd {
        UiCommand::Init => {
            st.sync_all_peer_slide_modes();
            st.sync_local_app_alert_watcher();
            if let Some(hub) = st.hub_client.clone() {
                if let Ok(ts) = hub.trace_status().await {
                    st.last_pushed_trace_status = None;
                    st.maybe_push_trace_status(ts);
                }
                if let Ok(traffic) = hub.traffic_summary().await {
                    st.last_pushed_traffic_summary = None;
                    st.maybe_push_traffic_summary(traffic);
                }
            }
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
            st.push_toast(
                "info",
                "权限状态已刷新",
                "已重新检测当前系统授权状态。",
                None,
            );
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
                if granted {
                    "权限已生效"
                } else {
                    "请在系统设置中勾选"
                },
                &msg,
                None,
            );
        }
        UiCommand::OpenPermissionSettings { kind } => {
            let pk = parse_permission_kind(&kind);
            match open_permission_settings(pk) {
                Ok(()) => {
                    st.push_log("info", &format!("已打开系统设置（{kind}）"));
                    st.push_toast(
                        "info",
                        "已打开系统设置",
                        "勾选 Unbezel 后会自动检测生效。",
                        None,
                    );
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
                st.push_toast(
                    "info",
                    "正在准备更新重启",
                    "更新安装期间无法修改管理员权限助手。",
                    None,
                );
                return;
            }
            if st.win_elevated_active_op.is_some() {
                st.push_toast(
                    "info",
                    "正在处理管理员权限请求",
                    "请等待当前操作或系统弹窗完成。",
                    None,
                );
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
                        if !initial.service_installed || !initial.service_running || initial.helper_outdated {
                            if let Err(e) = setup_windows_elevated_input() {
                                return (refresh_windows_elevated_input_status(), Err(e.to_string()));
                            }
                            let deadline = std::time::Instant::now() + Duration::from_secs(4);
                            let mut st_now = refresh_windows_elevated_input_status();
                            while !st_now.service_running && std::time::Instant::now() < deadline {
                                std::thread::sleep(Duration::from_millis(200));
                                st_now = refresh_windows_elevated_input_status();
                            }
                            if !st_now.service_installed {
                                return (
                                    st_now,
                                    Err("管理员配置已退出但无法查询到系统输入服务（UnbezelInputService）".to_owned()),
                                );
                            }
                            let mut last_err = "系统输入服务启动后连接失败".to_owned();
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
                        let res = connect_windows_elevated_input().map_err(|e| e.to_string());
                        (refresh_windows_elevated_input_status(), res)
                    } else {
                        let initial = refresh_windows_elevated_input_status();
                        let _ = disconnect_windows_elevated_input();
                        if !initial.service_installed && !initial.task_installed {
                            return (refresh_windows_elevated_input_status(), Ok(()));
                        }
                        if let Err(e) = remove_windows_elevated_input() {
                            return (refresh_windows_elevated_input_status(), Err(e.to_string()));
                        }
                        let deadline = std::time::Instant::now() + Duration::from_secs(3);
                        let mut st_now = refresh_windows_elevated_input_status();
                        while (st_now.service_installed || st_now.task_installed)
                            && std::time::Instant::now() < deadline
                        {
                            std::thread::sleep(Duration::from_millis(200));
                            st_now = refresh_windows_elevated_input_status();
                        }
                        if !st_now.service_installed && !st_now.task_installed {
                            (st_now, Ok(()))
                        } else {
                            (
                                st_now,
                                Err("卸载命令已返回但系统输入服务仍存在（可能正在等待停止）".to_owned()),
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
        UiCommand::SetFileClipboard { enabled } => {
            st.config.file_clipboard = enabled;
            st.persist_config();
            if let Some(ref hub) = st.hub_client {
                let _ = hub.send(HubCommand::SetFileClipboard { enabled });
            }
            st.push_state();
        }
        UiCommand::SetAutoSyncClipboard { enabled } => {
            st.config.auto_sync_clipboard = enabled;
            st.persist_config();
            let max_bytes = if enabled {
                DEFAULT_DESKTOP_AUTO_CLIPBOARD_MAX_BYTES
            } else {
                0
            };
            if let Some(ref hub) = st.hub_client {
                let _ = hub.send(HubCommand::SetAutoMaterializeClipboard { max_bytes });
            }
            st.push_log(
                "info",
                if enabled {
                    "已开启「我的设备间自动同步剪贴板」"
                } else {
                    "已关闭「我的设备间自动同步剪贴板」（改为手动拉取）"
                },
            );
            st.push_state();
        }
        UiCommand::SetOtpHudPrefs { hide_digits, sound } => {
            if let Some(v) = hide_digits {
                st.config.otp_hud_hide_digits = v;
            }
            if let Some(v) = sound {
                st.config.otp_hud_sound = v;
            }
            st.persist_config();
            st.push_state();
        }
        UiCommand::CopyOtpFromHud { offer_id, code } => {
            if let Some(ref hub) = st.hub_client {
                let _ = hub.send(HubCommand::WriteLocalSensitiveClipboard {
                    text: code.0,
                    clear_pending_offer: Some(PayloadId(offer_id)),
                });
                if let Some(ref mut offer) = st.last_offer
                    && offer.id == offer_id
                    && offer.retained_inline
                {
                    offer.retained_inline = false;
                    offer.expires_at_ms = None;
                    st.push_state();
                }
            }
        }
        UiCommand::SetCrossDeviceNotifyPrefs {
            receive,
            send,
            sound,
        } => {
            let mut send_changed = false;
            if let Some(v) = receive {
                st.config.cross_device_notify_receive = v;
            }
            if let Some(v) = send {
                send_changed = st.config.cross_device_notify_send != v;
                st.config.cross_device_notify_send = v;
            }
            if let Some(v) = sound {
                st.config.cross_device_notify_sound = v;
            }
            st.persist_config();
            if send_changed {
                st.sync_local_app_alert_watcher();
            }
            st.push_state();
        }
        UiCommand::MuteCrossDeviceNotifyApp { app_id } => {
            if st.config.mute_notify_app(&app_id) {
                st.persist_config();
                st.push_peer_notification_dismiss(NotifyHudDismissEvent::ByApp {
                    peer_id: String::new(),
                    app_id,
                });
                st.push_state();
            }
        }
        UiCommand::UnmuteCrossDeviceNotifyApp { app_id } => {
            if st.config.unmute_notify_app(&app_id) {
                st.persist_config();
                st.push_state();
            }
        }
        UiCommand::ClearMutedCrossDeviceNotifyApps => {
            if st.config.clear_muted_notify_apps() {
                st.persist_config();
                st.push_state();
            }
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
                        "preferred_global_ipv6": d.preferred_global_ipv6.map(|ip| ip.to_string()),
                        "all_ipv6s": d.all_candidate_ipv6s.iter().map(ToString::to_string).collect::<Vec<_>>(),
                        "ipv6_global_ready": d.preferred_global_ipv6.is_some(),
                        "default_gateway_ipv4": d.default_gateway_ipv4.map(|ip| ip.to_string()),
                        "tun_proxy": d.detected_tun_proxy,
                        "udp_bind_ok": d.udp_bind_ok,
                        "udp_v6_bind_ok": d.udp_v6_bind_ok,
                        "mdns_ok": d.mdns_daemon_ok,
                        "notes": d.notes,
                    }),
                );
                st.push_log("ok", "网络自检完成");
                st.push_toast(
                    if warn { "warn" } else { "ok" },
                    if warn {
                        "网络自检发现提示项"
                    } else {
                        "局域网环境正常"
                    },
                    if warn {
                        "检测到代理网卡或端口提醒，请查看下方自检详情。"
                    } else {
                        "UDP 与局域网发现服务均已就绪。"
                    },
                    None,
                );
            }
        }
        UiCommand::ExportDiagnosticBundle { target_peer } => {
            let hub_opt = st.hub_client.clone();
            let log_store = Arc::clone(&st.log_store);
            let local_id = st.local_device.id.as_str().to_owned();
            let peer_ids: Vec<DeviceId> = match target_peer
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                Some(id) => vec![DeviceId::new(id)],
                None => st
                    .connected_peers
                    .iter()
                    .filter(|p| p.connected)
                    .map(|p| p.device.id.clone())
                    .collect(),
            };
            let connected_count = st.connected_peers.iter().filter(|p| p.connected).count();
            let proxy = st.proxy.clone();
            let mut relay_secrets_for_scrub = Vec::new();
            let eff_tok = st.effective_relay_bearer_token();
            if !eff_tok.trim().is_empty() {
                relay_secrets_for_scrub.push(eff_tok);
            }
            if !st.relay.secret.bearer_token.trim().is_empty()
                && !relay_secrets_for_scrub.contains(&st.relay.secret.bearer_token)
            {
                relay_secrets_for_scrub.push(st.relay.secret.bearer_token.clone());
            }
            tokio::spawn(async move {
                let emit_json = |kind: &str, payload: Value| {
                    let msg = json!({ "type": kind, "data": payload });
                    let _ = proxy.send_event(UiPushEvent::Json(msg.to_string()));
                };
                let default_name = default_diag_bundle_filename();
                let picked = rfd::AsyncFileDialog::new()
                    .set_title("导出 Unbezel 网络与延迟诊断包")
                    .set_file_name(&default_name)
                    .add_filter("ZIP 诊断包", &["zip"])
                    .save_file()
                    .await;
                let Some(handle) = picked else {
                    emit_json("diag_export_cancelled", json!({}));
                    return;
                };
                let dest_path = handle.path().to_path_buf();

                let (
                    mut local_diagnostics,
                    mut local_logs,
                    trace_status,
                    trace_samples,
                    trace_anomalies,
                ) = if let Some(ref hub) = hub_opt {
                    let mut diag = hub
                        .diagnostics()
                        .await
                        .unwrap_or_else(|_| DiagnosticsSnapshot::idle(&local_id, connected_count));
                    let logs = hub
                        .local_logs(500)
                        .await
                        .unwrap_or_else(|_| log_store.recent(500));
                    let (ts, samples, anomalies) = hub
                        .trace_bundle()
                        .await
                        .unwrap_or_else(|_| (diag.trace_status.clone(), Vec::new(), Vec::new()));
                    if diag.log_file_path.is_none() {
                        diag.log_file_path = log_store.file_path().map(|p| p.display().to_string());
                    }
                    (diag, logs, ts, samples, anomalies)
                } else {
                    let mut diag = DiagnosticsSnapshot::idle(&local_id, connected_count);
                    diag.log_file_path = log_store.file_path().map(|p| p.display().to_string());
                    (
                        diag,
                        log_store.recent(500),
                        TraceStatus::default(),
                        Vec::new(),
                        Vec::new(),
                    )
                };
                for secret_tok in &relay_secrets_for_scrub {
                    for entry in &mut local_logs {
                        entry.message = crate::config::redact_secret(&entry.message, secret_tok);
                    }
                    for attempt in &mut local_diagnostics.p2p.recent_attempts {
                        if let Some(ref mut detail) = attempt.detail {
                            *detail = crate::config::redact_secret(detail, secret_tok);
                        }
                    }
                    for event in &mut local_diagnostics.recent_events {
                        event.detail = crate::config::redact_secret(&event.detail, secret_tok);
                    }
                }

                let mut peers = Vec::with_capacity(peer_ids.len());
                if let Some(ref hub) = hub_opt {
                    for pid in peer_ids {
                        match hub.remote_diagnostics(pid.clone(), true, 500).await {
                            Ok(resp) => peers.push(PeerBundleSection {
                                peer_id: pid.as_str().to_owned(),
                                diagnostics_json: resp.diagnostics_json,
                                logs: resp.logs,
                                error: resp.error,
                            }),
                            Err(err) => peers.push(PeerBundleSection {
                                peer_id: pid.as_str().to_owned(),
                                diagnostics_json: None,
                                logs: Vec::new(),
                                error: Some(err),
                            }),
                        }
                    }
                }

                let net_doctor = tokio::task::spawn_blocking(collect_net_doctor_json)
                    .await
                    .ok();
                let exported_at_ms = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map_or(0, |d| d.as_millis() as u64);
                let status_for_ui = trace_status.clone();
                let input = DiagnosticBundleInput {
                    exported_at_ms,
                    local_diagnostics,
                    local_logs,
                    net_doctor,
                    peers,
                    trace_status,
                    trace_samples,
                    trace_anomalies,
                };
                let write_res = tokio::task::spawn_blocking(move || {
                    write_diagnostic_bundle(&dest_path, &input)
                })
                .await
                .map_err(|e| format!("export task failed: {e}"))
                .and_then(|r| r);

                match write_res {
                    Ok(report) => {
                        log_store.record(
                            "info",
                            "diag",
                            format!(
                                "exported diagnostic bundle path={} bytes={} peers={} trace={} anomalies={}",
                                report.path,
                                report.bytes,
                                report.peer_count,
                                report.trace_sample_count,
                                report.anomaly_count
                            ),
                        );
                        emit_json(
                            "trace_status",
                            serde_json::to_value(&status_for_ui).unwrap_or_else(|_| json!({})),
                        );
                        emit_json(
                            "diag_export",
                            serde_json::to_value(&report).unwrap_or_else(|_| json!({})),
                        );
                        let summary_msg = if report.anomaly_count > 0 {
                            format!(
                                "{}（含 {} 台对端、{} 条追踪样本与 {} 份卡顿现场）",
                                report.path,
                                report.peer_count,
                                report.trace_sample_count,
                                report.anomaly_count
                            )
                        } else {
                            format!(
                                "{}（含 {} 台对端与 {} 条追踪样本）",
                                report.path, report.peer_count, report.trace_sample_count
                            )
                        };
                        emit_json(
                            "toast",
                            json!({
                                "level": "ok",
                                "title": "已导出网络与延迟诊断包",
                                "message": summary_msg,
                            }),
                        );
                    }
                    Err(err) => {
                        emit_json("diag_export_cancelled", json!({ "error": err }));
                        emit_json(
                            "toast",
                            json!({
                                "level": "error",
                                "title": "导出诊断包失败",
                                "message": err,
                            }),
                        );
                    }
                }
            });
        }
        UiCommand::StartLatencyTrace { duration_secs } => {
            if let Some(ref hub) = st.hub_client {
                match hub.start_trace(duration_secs).await {
                    Ok(status) => {
                        st.last_pushed_trace_status = Some(status.clone());
                        st.push_event(
                            "trace_status",
                            &serde_json::to_value(&status).unwrap_or_else(|_| json!({})),
                        );
                        st.push_toast(
                            "info",
                            "已开始高频延迟追踪",
                            &format!(
                                "将在未来 {} 秒内全量高频记录逐帧与指针样本（黑匣子原有记录保留），结束后点击「导出诊断包」。",
                                duration_secs.clamp(1, 60)
                            ),
                            None,
                        );
                        let watch_id = st.trace_watch_gen.fetch_add(1, Ordering::AcqRel) + 1;
                        let watch_gen = Arc::clone(&st.trace_watch_gen);
                        let hub_bg = hub.clone();
                        let proxy = st.proxy.clone();
                        tokio::spawn(async move {
                            let emit_json = |kind: &str, payload: Value| {
                                let msg = json!({ "type": kind, "data": payload });
                                let _ = proxy.send_event(UiPushEvent::Json(msg.to_string()));
                            };
                            loop {
                                time::sleep(Duration::from_secs(1)).await;
                                if watch_gen.load(Ordering::Acquire) != watch_id {
                                    break;
                                }
                                if let Ok(cur_status) = hub_bg.trace_status().await {
                                    if watch_gen.load(Ordering::Acquire) != watch_id {
                                        break;
                                    }
                                    emit_json(
                                        "trace_status",
                                        serde_json::to_value(&cur_status)
                                            .unwrap_or_else(|_| json!({})),
                                    );
                                    if !cur_status.active {
                                        emit_json(
                                            "toast",
                                            json!({
                                                "level": "ok",
                                                "title": "高频延迟追踪完成",
                                                "message": format!(
                                                    "已采集 {} 条样本，点击「导出诊断包」即可保存分析。",
                                                    cur_status.sample_count
                                                ),
                                            }),
                                        );
                                        break;
                                    }
                                } else {
                                    emit_json(
                                        "trace_status",
                                        serde_json::to_value(TraceStatus::default())
                                            .unwrap_or_else(|_| json!({})),
                                    );
                                    break;
                                }
                            }
                        });
                    }
                    Err(e) => {
                        st.push_toast("error", "开启延迟追踪失败", &e, None);
                    }
                }
            } else {
                st.push_toast(
                    "warn",
                    "无法开启延迟追踪",
                    "尚未建立运行中的跨屏会话。",
                    None,
                );
            }
        }
        UiCommand::StopLatencyTrace => {
            st.trace_watch_gen.fetch_add(1, Ordering::AcqRel);
            if let Some(ref hub) = st.hub_client {
                match hub.stop_trace().await {
                    Ok(status) => {
                        st.last_pushed_trace_status = Some(status.clone());
                        st.push_event(
                            "trace_status",
                            &serde_json::to_value(&status).unwrap_or_else(|_| json!({})),
                        );
                        st.push_toast(
                            "ok",
                            "已停止高频延迟追踪",
                            &format!(
                                "已采集 {} 条样本（黑匣子将继续低开销常驻），点击「导出诊断包」即可保存分析。",
                                status.sample_count
                            ),
                            None,
                        );
                    }
                    Err(e) => {
                        st.last_pushed_trace_status = None;
                        st.push_event(
                            "trace_status",
                            &serde_json::to_value(TraceStatus::default())
                                .unwrap_or_else(|_| json!({})),
                        );
                        st.push_toast("warn", "延迟追踪已重置", &e, None);
                    }
                }
            } else {
                st.last_pushed_trace_status = None;
                st.push_event(
                    "trace_status",
                    &serde_json::to_value(TraceStatus::default()).unwrap_or_else(|_| json!({})),
                );
            }
        }
        UiCommand::MarkLatencyAnomaly { reason } => {
            if let Some(ref hub) = st.hub_client {
                let tag = reason.unwrap_or_else(|| "manual_mark".to_owned());
                match hub.mark_trace_anomaly(tag).await {
                    Ok(status) => {
                        st.last_pushed_trace_status = Some(status.clone());
                        st.push_event(
                            "trace_status",
                            &serde_json::to_value(&status).unwrap_or_else(|_| json!({})),
                        );
                        st.push_toast(
                            "ok",
                            "已锁定此刻卡顿现场",
                            &format!(
                                "正保留前 20 秒并续录后 5 秒（当前共锁定 {} 份现场），导出诊断包时将自动附带。",
                                status.anomaly_count
                            ),
                            None,
                        );
                        let hub_bg = hub.clone();
                        let proxy = st.proxy.clone();
                        tokio::spawn(async move {
                            time::sleep(Duration::from_secs(6)).await;
                            if let Ok(done_status) = hub_bg.trace_status().await {
                                let msg = json!({
                                    "type": "trace_status",
                                    "data": serde_json::to_value(&done_status)
                                        .unwrap_or_else(|_| json!({})),
                                });
                                let _ = proxy.send_event(UiPushEvent::Json(msg.to_string()));
                            }
                        });
                    }
                    Err(e) => {
                        st.push_toast("error", "标记卡顿现场失败", &e, None);
                    }
                }
            } else {
                st.push_toast(
                    "warn",
                    "无法标记卡顿现场",
                    "尚未建立运行中的跨屏会话。",
                    None,
                );
            }
        }
        UiCommand::RecordDiagnosticLog {
            level,
            subsystem,
            message,
        } => {
            st.log_store.record(&level, &subsystem, &message);
            st.push_log(&level, &message);
        }
        UiCommand::RecordEdgeGlowEvent { reopen, detail } => {
            if let Some(ref hub) = st.hub_client {
                let _ = hub.record_edge_glow_event(reopen, detail);
            } else {
                st.log_store.record("perf", "edge", &detail);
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
                st.relay_node = None;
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
                        .or_else(|| {
                            st.connected_peers
                                .iter()
                                .find(|p| p.connected || p.reachable)
                                .or_else(|| st.connected_peers.first())
                                .map(|p| p.device.id.clone())
                        });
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
                st.daemon_state
                    .set_policy(st.config.permission_policy.clone())
                    .await;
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
                st.refresh_discovery_advertisement();
                st.reconcile_relay_presence_card();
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
            fingerprint,
            admission,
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
            st.submit_screen_edit(
                &device_id,
                generation,
                fingerprint.as_deref(),
                admission,
                command,
            );
        }
        UiCommand::PlacePeerRelative {
            device_id,
            generation,
            fingerprint,
            admission,
            edge,
        } => {
            let edge = parse_edge(&edge);
            let command = HubCommand::PlacePeerRelative {
                device_id: DeviceId::new(device_id.as_str()),
                edge,
                alignment: default_alignment_for_edge(edge),
            };
            st.submit_screen_edit(
                &device_id,
                generation,
                fingerprint.as_deref(),
                admission,
                command,
            );
        }
        UiCommand::StartListen { port } => {
            st.reconnect_paused = false;
            st.sync_local_app_alert_watcher();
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
            st.reconcile_relay_presence_card();
            st.push_state();

            let join = tokio::spawn(run_multi_peer_listener(
                session_gen,
                listener_gen,
                local_dev,
                identity,
                st.trust_store.clone(),
                bind_port,
                stop_rx,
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
                        pending.close_and_revoke("strict trusted-only mode");
                    }
                    let _ = st.persist_config();
                    st.reconcile_relay_presence_card();
                    st.push_log("info", "可见性已切换为：仅允许已配对设备");
                    if st.listening {
                        st.push_state();
                    } else {
                        Box::pin(handle_ui_command(
                            st,
                            UiCommand::StartListen { port: Some(0) },
                        ))
                        .await;
                    }
                    st.push_toast(
                        "ok",
                        "已切换为仅已配对设备",
                        "已配对的设备可自动重连，新配对请求将被拦截。",
                        None,
                    );
                }
                _ => {
                    st.config.auto_listen = true;
                    st.config.require_trusted_pairing = false;
                    st.trust_store.set_mode(TrustMode::AllowPairingTofu);
                    let _ = st.persist_config();
                    st.reconcile_relay_presence_card();
                    st.push_log("info", "可见性已切换为：可被发现");
                    if st.listening {
                        st.push_state();
                    } else {
                        Box::pin(handle_ui_command(
                            st,
                            UiCommand::StartListen { port: Some(0) },
                        ))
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
                if st.listening {
                    st.reconcile_relay_presence_card();
                } else {
                    Box::pin(handle_ui_command(
                        st,
                        UiCommand::StartListen { port: Some(0) },
                    ))
                    .await;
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
                    pending.close_and_revoke("strict trusted-only mode restored");
                }
                st.reconcile_relay_presence_card();
                st.push_log(
                    "info",
                    "已手动结束临时配对窗口，恢复「仅允许已配对设备」模式",
                );
                st.push_state();
            }
        }
        UiCommand::JoinPersonal {
            addr,
            code,
            relay_fingerprint,
        } => {
            if addr.trim().is_empty() {
                st.dial_personal_pair_via_relay(&code, relay_fingerprint.as_deref())
                    .await;
            } else {
                st.dial_personal(vec![addr], code, PersonalLink::Pair);
            }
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
        UiCommand::LeavePersonal => {
            let leave_res = st.personal.leave();
            st.purge_local_bootstrap_relay();
            st.personal_result(leave_res);
        }
        UiCommand::RetryPersonalSave => st.personal_result(st.personal.retry_save()),
        UiCommand::DisconnectPeer { device_id } => {
            if let Some(fp) = st.peer_fingerprint_for_device(&device_id)
                && st.personal.allows(&fp.to_ascii_lowercase())
            {
                st.personal_result(st.personal.set_paused(&fp.to_ascii_lowercase(), true));
                return;
            }
            if let Some(ref hub) = st.hub_client {
                let _ = hub.send(HubCommand::RemovePeer {
                    device_id: DeviceId::new(device_id.as_str()),
                });
                st.push_log("info", &format!("正在断开 `{device_id}`..."));
            }
        }
        UiCommand::ApprovePendingInbound { pending_id } => {
            if let Some(pos) = st
                .pending_inbound
                .iter()
                .position(|p| p.pending_id == pending_id)
            {
                let pending = st.pending_inbound.remove(pos);
                st.accept_personal(pending.session, pending.listener_gen, pending.relay_lease);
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
                let device_id = pending.device_id.clone();
                let fingerprint = pending.fingerprint.clone();
                let _ = st.clear_pending_inbound_for_fp(&fingerprint, "rejected by local user");
                pending.close_and_revoke("rejected by local user");
                st.push_log(
                    "warn",
                    &format!("已拒绝未知设备 `{device_id}`（配对码 {fingerprint}）的接入请求"),
                );
                st.push_toast(
                    "info",
                    "已拒绝接入请求",
                    &format!("已断开来自 {device_id} 的连接。"),
                    None,
                );
                st.push_state();
            }
        }
        UiCommand::SetLocalProfile { owner_label } => {
            if let Some(label) = owner_label {
                let clean = label.trim().to_owned();
                if !clean.is_empty() {
                    st.config.owner_label.clone_from(&clean);
                }
            }
            let _ = st.persist_config();
            st.refresh_discovery_advertisement();
            st.push_toast("ok", "已保存本机设置", &st.config.owner_label, None);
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
            }
        }
        UiCommand::RespondCircleInvite {
            pending_invite_id,
            accept,
        } => {
            if let Some(token) = tea::raw(&pending_invite_id) {
                st.tea
                    .request(json!({"action":"respond","token":token,"accept":accept}));
            }
        }
        UiCommand::LeaveCircle { circle_id } => {
            if let Some(id) = tea::raw(&circle_id)
                && let Some(party) = st.tea.party(&circle_id)
            {
                st.tea
                    .request(json!({"action":"leave","circle":id,"party":party}));
            }
        }
        UiCommand::RemoveTableParty { circle_id, party } => {
            if let Some(id) = tea::raw(&circle_id) {
                st.tea
                    .request(json!({"action":"leave","circle":id,"party":party}));
            }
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
            publish_table_paths_async(st, &circle_id, path_bufs, note, drop_pos);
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
            }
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
            }
        }
        UiCommand::TakeTableItem {
            circle_id,
            payload_id,
            from,
        } => {
            if let Some(id) = tea::raw(&circle_id)
                && let Some(key) = st.tea.card(&circle_id, &from, payload_id, None)
            {
                st.tea
                    .request(json!({"action":"take","circle":id,"key":key}));
            }
        }
        UiCommand::RemoveTableItem {
            circle_id,
            from,
            payload_id,
        } => {
            if let Some(id) = tea::raw(&circle_id)
                && let Some(key) = st.tea.card(&circle_id, &from, payload_id, None)
            {
                st.tea
                    .request(json!({"action":"recall","circle":id,"key":key}));
            }
        }
        UiCommand::SetTableItemPosition { key, x, y } => {
            st.tea.move_card(&key, x, y);
        }
        UiCommand::ClearTableItemPositions { circle_id } => {
            if let Some(id) = tea::raw(&circle_id) {
                st.tea.request(json!({"action":"arrange","circle":id}));
            }
        }
        UiCommand::SetTableDrawer { edge, mode } => {
            let placement = drawer_edge_to_str(Some(edge));
            placement.clone_into(&mut st.config.table_drawer_edge);
            st.config.table_drawer_mode = mode;
            let _ = st.persist_config();
            let active = (mode != DrawerMode::Off).then_some(edge);
            if let Some(ref hub) = st.hub_client {
                let _ = hub.set_table_drawer_edge(st.tea.drawer_edge(&st.config));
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
        UiCommand::SetPermissionPolicy { policy } => {
            st.config.permission_policy = policy.clone();
            st.config.sync_allow_agent_from_policy();
            st.allow_agent = st.config.allow_agent;
            st.daemon_state
                .allow_agent
                .store(st.allow_agent, Ordering::Relaxed);
            st.daemon_state.set_policy(policy.clone()).await;
            if let Some(ref hub) = st.hub_client {
                let _ = hub.send(HubCommand::SetPermissionPolicy { policy });
            }
            let _ = st.persist_config();
            st.push_log("info", "已更新分项能力授权策略");
            st.push_state();
        }
        UiCommand::RevokeCaller { caller_id } => {
            st.daemon_state.revoke_caller(&caller_id);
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
                    Ok(
                        run_ssh_command(0, ssh_host, &trimmed_cmd, cwd.as_deref(), 30_000, None)
                            .await,
                    )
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
            st.stop_local_app_alert_watcher();
            st.keep_warm_deadlines.clear();
            if let Some(ref hub) = st.hub_client {
                let _ = hub.stop_usp_stream(None, Some("session stopped".to_owned()));
            }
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
            if let Some(hub) = st.hub_client.clone()
                && let Some(first) = st.connected_peers.iter().find(|p| p.connected).cloned()
            {
                st.promote_metadata_sync_session(&first.fingerprint);
                let _ = hub.send(HubCommand::FocusDevice {
                    target: first.device.id,
                });
            }
        }
        UiCommand::FocusDevice { device_id } => {
            if let Some(hub) = st.hub_client.clone() {
                if device_id == st.local_device.id.as_str() {
                    let _ = hub.send(HubCommand::FocusLocal);
                } else {
                    st.promote_metadata_sync_for_device(&device_id);
                    let _ = hub.send(HubCommand::FocusDevice {
                        target: DeviceId::new(device_id.as_str()),
                    });
                }
            }
        }
        UiCommand::SetPeerSlideMode { device_id, enabled } => {
            let fp = st.peer_fingerprint_for_device(&device_id);
            let via_wan = st.connected_peers.iter().any(|p| {
                p.device.id.as_str() == device_id
                    && (p.connected || p.reachable)
                    && (p.connection_path.is_wan() || !p.connected)
            }) || fp.as_deref().is_some_and(|f| {
                let lower = f.to_ascii_lowercase();
                st.relay.relayed_fps.contains(&lower) || st.relay.wan_peers.contains_key(&lower)
            });
            let changed = if enabled {
                st.config
                    .set_slide_screen_peer(&device_id, fp.as_deref(), true)
            } else {
                let mut c = st
                    .config
                    .set_slide_screen_peer(&device_id, fp.as_deref(), false);
                if via_wan {
                    c |= st
                        .config
                        .set_physical_screen_peer(&device_id, fp.as_deref(), true);
                } else {
                    c |= st
                        .config
                        .set_physical_screen_peer(&device_id, fp.as_deref(), false);
                }
                c
            };
            if changed {
                let _ = st.persist_config();
            }
            st.sync_peer_slide_mode(&device_id, fp.as_deref());
            st.push_log(
                "info",
                &format!(
                    "已将 {} 切换为{}",
                    device_id,
                    if enabled {
                        "滑入本屏"
                    } else {
                        "实体邻屏"
                    }
                ),
            );
            if !enabled
                && via_wan
                && let Some(ref raw_fp) = fp
            {
                let lower = raw_fp.trim().to_ascii_lowercase();
                if !lower.is_empty()
                    && !st.is_peer_connected_by_fp(&lower)
                    && st.relay.wan_peers.contains_key(&lower)
                {
                    st.connect_peer_via_relay(lower, None, true).await;
                }
            }
            st.push_state();
        }
        UiCommand::GrabLocalMonitorSnapshot {
            monitor_index,
            request_id,
        } => {
            spawn_local_monitor_snapshot(st, monitor_index, request_id).await;
        }
        UiCommand::EmergencyEscape => {
            if let Some(ref hub) = st.hub_client {
                let _ = hub.send(HubCommand::EmergencyEscape);
            } else if let Some(services) = st.daemon_state.services.read().await.clone() {
                let _ = services.injector.release_all();
                let _ = services.capture.set_capture_locked(false);
            }
            st.push_log("warn", "已触发紧急逃生：焦点收回本机并释放所有按键");
            st.push_toast(
                "ok",
                "焦点已收回本机",
                "已释放所有远端按键。平时可随时双击 Esc 快速收回。",
                None,
            );
        }
        UiCommand::CaptureScreen {
            target,
            max_width,
            request_id,
        } => {
            handle_capture_screen(st, &target, max_width, request_id).await;
        }
        UiCommand::StartUspStream {
            request_id,
            target,
            mode,
            max_width,
            display_index,
            enable_audio,
        } => {
            handle_start_usp_stream(
                st,
                request_id,
                target,
                mode,
                max_width,
                display_index,
                enable_audio,
            );
        }
        UiCommand::StopUspStream { session_id } => {
            if let Some(sid) = session_id {
                st.keep_warm_deadlines.remove(&sid);
            } else {
                st.keep_warm_deadlines.clear();
            }
            if let Some(ref hub) = st.hub_client {
                let _ = hub.stop_usp_stream(session_id, Some("viewer stopped".to_owned()));
            }
        }
        UiCommand::StopUspStreamForPeer { target } => {
            if let Some(ref hub) = st.hub_client {
                let hub_target = match target {
                    UiTarget::Local => Some(None),
                    UiTarget::Peer(id) => {
                        match resolve_ui_target(&st.connected_peers, &UiTarget::Peer(id.clone())) {
                            Ok(Some(peer_id)) => Some(Some(peer_id)),
                            _ if !id.trim().is_empty() => Some(Some(DeviceId::new(id.as_str()))),
                            _ => None,
                        }
                    }
                };
                if let Some(peer_target) = hub_target {
                    let _ = hub
                        .stop_usp_stream_for_peer(peer_target, Some("viewer stopped".to_owned()));
                }
            }
        }
        UiCommand::ParkSlideStreamKeepWarm {
            session_id,
            timeout_ms,
        } => {
            let clamped = timeout_ms.clamp(1_000, 60_000);
            st.keep_warm_deadlines.insert(
                session_id,
                time::Instant::now() + Duration::from_millis(clamped),
            );
            if let Some(ref hub) = st.hub_client {
                let _ = hub.park_usp_stream_keep_warm(session_id, clamped);
            }
        }
        UiCommand::CancelSlideStreamKeepWarm { session_id } => {
            if let Some(sid) = session_id {
                st.keep_warm_deadlines.remove(&sid);
            } else {
                st.keep_warm_deadlines.clear();
            }
            if let Some(ref hub) = st.hub_client {
                let _ = hub.cancel_usp_stream_keep_warm(session_id);
            }
        }
        UiCommand::SetUspAudioMuted { session_id, muted } => {
            if let Some(ref hub) = st.hub_client {
                let _ = hub.set_usp_audio_muted(session_id, muted);
            }
        }
        UiCommand::DisconnectRemoteController { peer_id } => {
            if let Some(ref hub) = st.hub_client {
                let id = peer_id.map(DeviceId::new);
                let _ = hub.disconnect_remote_controller(id);
            }
            st.controlled_by = None;
            st.push_state();
        }
        UiCommand::SetRemoteWindowControl {
            target,
            keyboard_capture,
        } => {
            if let Some(ref hub) = st.hub_client {
                let resolved =
                    target.and_then(|t| match resolve_ui_target(&st.connected_peers, &t) {
                        Ok(Some(id)) => Some(id),
                        _ => None,
                    });
                let _ = hub.set_remote_window_control(resolved, keyboard_capture);
            }
        }
        UiCommand::SetRemoteWindowRelativeLock { target, locked } => {
            if let Some(ref hub) = st.hub_client {
                let resolved =
                    target.and_then(|t| match resolve_ui_target(&st.connected_peers, &t) {
                        Ok(Some(id)) => Some(id),
                        _ => None,
                    });
                let _ = hub.set_remote_window_relative_lock(resolved, locked);
            }
        }
        UiCommand::RemotePointerMove { target, x_px, y_px } => {
            if let Some(ref hub) = st.hub_client
                && let Ok(Some(peer_id)) = resolve_ui_target(&st.connected_peers, &target)
            {
                let _ = hub.remote_window_pointer_move(peer_id, x_px, y_px);
            }
        }
        UiCommand::RemoteMouseButton {
            target,
            x_px,
            y_px,
            button,
            state,
        } => {
            if let Some(ref hub) = st.hub_client
                && let Ok(Some(peer_id)) = resolve_ui_target(&st.connected_peers, &target)
            {
                let _ = hub.remote_window_mouse_button(peer_id, x_px, y_px, button, state);
            }
        }
        UiCommand::RemoteScroll {
            target,
            x_px,
            y_px,
            dx,
            dy,
        } => {
            if let Some(ref hub) = st.hub_client
                && let Ok(Some(peer_id)) = resolve_ui_target(&st.connected_peers, &target)
            {
                let _ = hub.remote_window_scroll(peer_id, x_px, y_px, dx, dy);
            }
        }
        UiCommand::RemoteHotkey {
            target,
            modifiers,
            key,
        } => {
            if let Some(ref hub) = st.hub_client
                && let Ok(Some(peer_id)) = resolve_ui_target(&st.connected_peers, &target)
            {
                let _ = hub.remote_window_hotkey(peer_id, modifiers, key);
            }
        }
        UiCommand::SlideCrossOuterEdge {
            monitor_index,
            edge,
            display_index,
            cursor_frac,
        } => {
            if let Some(ref hub) = st.hub_client {
                let _ = hub.slide_cross_outer_edge(monitor_index, edge, display_index, cursor_frac);
            }
        }
        UiCommand::ExitSlideMonitor { monitor_index } => {
            if let Some(ref hub) = st.hub_client {
                let _ = hub.exit_slide_monitor(monitor_index);
            }
        }
        UiCommand::WarpLocalSlideMonitorCursor {
            monitor_index,
            entry_edge,
            cursor_frac,
        } => {
            if let Some(ref hub) = st.hub_client {
                let _ = hub.warp_local_slide_monitor_cursor(monitor_index, entry_edge, cursor_frac);
            }
        }
        UiCommand::ProbePeerElevatedInput { device_id } => {
            if let Some(hub) = st.hub_client.clone() {
                let proxy = st.proxy.clone();
                let target_id = DeviceId::new(device_id.clone());
                tokio::spawn(async move {
                    if let Ok(resp) = hub.remote_diagnostics(target_id, false, 0).await
                        && resp.ok
                        && let Some(raw) = resp.diagnostics_json
                        && let Ok(val) = serde_json::from_str::<serde_json::Value>(&raw)
                        && let Some(elev) = val.get("windows_elevated")
                    {
                        let supported = elev
                            .get("supported")
                            .and_then(serde_json::Value::as_bool)
                            .unwrap_or(false);
                        let helper_connected = elev
                            .get("helper_connected")
                            .and_then(serde_json::Value::as_bool)
                            .unwrap_or(false);
                        let process_elevated = elev
                            .get("process_elevated")
                            .and_then(serde_json::Value::as_bool)
                            .unwrap_or(false);
                        let uipi_blocked_count = elev
                            .get("uipi_blocked_count")
                            .and_then(serde_json::Value::as_u64)
                            .unwrap_or(0);
                        let _ = proxy.send_event(UiPushEvent::PeerElevatedInputStatus {
                            device_id,
                            supported,
                            helper_connected,
                            process_elevated,
                            uipi_blocked_count,
                        });
                    }
                });
            }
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
            let label = format_remote_type_action_label(&text);
            let action = AgentAction::Keyboard(AgentKeyboardAction::TypeText { text });
            // Privacy boundary: NEVER embed typed characters/passwords into UI or diagnostic logs.
            exec_ui_agent_action(st, &target, action, &label).await;
        }
        UiCommand::RemoteUiAction {
            target,
            action,
            label,
        } => {
            exec_ui_agent_action(st, &target, AgentAction::UiAction(action), &label).await;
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
                    st.push_event("clipboard_read", &json!({ "target": target, "text": text }));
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
                    let err = resp
                        .error
                        .unwrap_or_else(|| "对端未授权或无文本内容".to_owned());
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
            let active_fps: Vec<String> = st
                .connected_peers
                .iter()
                .filter(|p| p.connected && !p.fingerprint.trim().is_empty())
                .map(|p| p.fingerprint.clone())
                .collect();
            for fp in active_fps {
                st.promote_metadata_sync_session(&fp);
            }
            if let Some(ref hub) = st.hub_client {
                let _ = hub.send(HubCommand::PublishLocalClipboardNow);
                st.push_log("info", "已向已连接设备广播本机剪贴板");
                st.push_toast(
                    "ok",
                    "已同步本机剪贴板",
                    "对端设备现可直接粘贴或拉取最新内容。",
                    None,
                );
            } else {
                st.push_toast(
                    "warn",
                    "引擎尚未就绪",
                    "请先完成系统权限授权。",
                    Some("perms"),
                );
            }
        }
        UiCommand::PasteRemoteClipboard => {
            if let Some(offer) = st.last_offer.as_ref()
                && offer.retained_inline
                && offer.expires_at_ms.is_some_and(|exp| now_epoch_ms() >= exp)
            {
                st.last_offer = None;
                st.push_toast(
                    "warn",
                    "剪贴板暂存已过期",
                    "该验证码或临时内容已超过保留期限，请重新发送。",
                    None,
                );
                st.push_state();
            } else if let Some(hub) = st.hub_client.clone() {
                if let Some(src) = st.last_offer.as_ref().map(|o| o.source.clone()) {
                    st.promote_metadata_sync_for_device(&src);
                }
                let mime_type = st
                    .last_offer
                    .as_ref()
                    .and_then(|offer| {
                        offer
                            .mime_types
                            .iter()
                            .find(|m| m.as_str() == "text/plain")
                            .or_else(|| offer.mime_types.iter().find(|m| m.as_str() == "image/png"))
                            .or_else(|| offer.mime_types.first())
                            .cloned()
                    })
                    .unwrap_or_else(|| "text/plain".to_owned());
                let _ = hub.send(HubCommand::RequestRemoteClipboardPaste { mime_type });
                st.push_log("info", "正在拉取远端剪贴板内容...");
            } else {
                st.push_log("warn", "桌面引擎尚未就绪");
                st.push_toast(
                    "warn",
                    "引擎尚未就绪",
                    "请先完成系统权限授权。",
                    Some("perms"),
                );
            }
        }
        UiCommand::DropOnViewer {
            recipient,
            generation,
            paths,
            x_px,
            y_px,
        } => {
            let target = DeviceId::new(recipient.id.as_str());
            send_viewer_drag(
                st,
                &recipient,
                generation,
                HubCommand::DropOnViewer {
                    target,
                    paths,
                    x_px,
                    y_px,
                },
            );
        }
        UiCommand::DragOutOfViewer {
            recipient,
            generation,
        } => {
            let target = DeviceId::new(recipient.id.as_str());
            send_viewer_drag(
                st,
                &recipient,
                generation,
                HubCommand::DragOutOfViewer { target },
            );
        }
        UiCommand::SendFiles { recipient, paths } => {
            let paths = paths
                .into_iter()
                .filter(|p| !p.trim().is_empty())
                .map(PathBuf::from)
                .collect();
            if let Some(dial_fp) = send_files_to_pinned_peer(st, recipient, paths) {
                st.connect_peer_via_relay(dial_fp, None, true).await;
            }
        }
        UiCommand::PickAndSendFolder { recipient } => {
            let tx = st.internal_tx.clone();
            tokio::spawn(async move {
                if let Some(handles) = rfd::AsyncFileDialog::new()
                    .set_title(format!("发送文件夹给「{}」", recipient.id))
                    .pick_folders()
                    .await
                {
                    let paths = handles.into_iter().map(|h| h.path().to_owned()).collect();
                    let _ = tx.send(InternalEvent::FilesPicked { recipient, paths });
                }
            });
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
                        let _ = tx.send(InternalEvent::FilesPicked { recipient, paths });
                    }
                }
            });
        }
        UiCommand::TakeShelfItem { payload_id, from } => {
            let Some(ref hub) = st.hub_client else {
                st.push_toast(
                    "warn",
                    "引擎尚未就绪",
                    "请先完成系统权限授权。",
                    Some("perms"),
                );
                return;
            };
            let Some(item) = st.parked_shelf.iter_mut().find(|i| i.id == payload_id) else {
                return;
            };
            if from.as_ref().is_some_and(|id| id != &item.source) || item.status == "receiving" {
                return;
            }
            let current = st.connected_peers.iter().any(|p| {
                p.connected
                    && p.device.id.as_str() == item.source
                    && p.generation == item.generation
            });
            if !current || item.status == "expired" {
                "expired".clone_into(&mut item.status);
                item.error = Some("发送方连接已变化，请让对方重新发送".to_owned());
                st.push_state();
                return;
            }
            let source_name = item.source.clone();
            let source = DeviceId::new(item.source.as_str());
            if hub
                .clone()
                .for_connection(source.clone(), item.generation)
                .send(HubCommand::TakeShelfItem {
                    payload_id: item.payload,
                    from: Some(source),
                })
                .is_err()
            {
                return;
            }
            "receiving".clone_into(&mut item.status);
            item.error = None;
            item.started_at_ms = Some(now_epoch_ms());
            st.promote_metadata_sync_for_device(&source_name);
            st.push_log("info", &format!("正在接收中转架文件 #{payload_id}..."));
            st.push_toast(
                "info",
                "开始接收文件",
                "传输完成后将自动保存到收件箱并校验完整性。",
                None,
            );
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
            st.push_log(
                "info",
                &format!("接收文件保存目录已恢复默认：{}", path.display()),
            );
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
            if let Some(id) = tea::raw(&circle) {
                st.tea.engine.refresh(Some(id));
                st.drive_tables();
            }
        }
        UiCommand::RevealTablePath(path) => {
            if let Err(e) = reveal_file_in_os(&path) {
                st.push_toast("warn", "无法定位该文件", &e.to_string(), None);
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
        UiCommand::SaveRelayConfig {
            enabled,
            mode,
            control_addr,
            tls_sha256_pin,
            node_name,
            bearer_token,
            on_demand_only,
            sync_clipboard_over_wan,
            auto_upgrade_lan,
            enable_p2p,
        } => {
            st.handle_save_relay_config(
                enabled,
                mode,
                control_addr,
                tls_sha256_pin,
                node_name,
                bearer_token,
                on_demand_only,
                sync_clipboard_over_wan,
                auto_upgrade_lan,
                enable_p2p,
            );
        }
        UiCommand::ImportRelayUri { uri } => {
            st.handle_import_relay_uri(&uri);
        }
        UiCommand::CopyRelayUri => {
            st.handle_copy_relay_uri();
        }
        UiCommand::TestRelayConnection {
            control_addr,
            tls_sha256_pin,
            bearer_token,
        } => {
            st.handle_test_relay_connection(
                control_addr.as_deref(),
                tls_sha256_pin.as_deref(),
                bearer_token.as_ref(),
            );
        }
        UiCommand::ConnectPeerViaRelay {
            fingerprint,
            open_viewer,
        } => {
            st.connect_peer_via_relay(fingerprint, open_viewer.then(|| json!({})), true)
                .await;
        }
        UiCommand::SetWorkspaceMode { mode } => {
            st.apply_workspace_mode(mode, true);
        }
        UiCommand::SetSlideAudioFollow { enabled } => {
            if st.config.slide_audio_follow != enabled {
                st.config.slide_audio_follow = enabled;
                let _ = st.persist_config();
            }
            st.push_state();
        }
        UiCommand::SetPrivacySettings {
            allow_privacy_curtain,
            lock_on_remote_disconnect,
        } => {
            st.config.allow_privacy_curtain = allow_privacy_curtain;
            st.config.lock_on_remote_disconnect = lock_on_remote_disconnect;
            let _ = st.persist_config();
            if let Some(ref hub) = st.hub_client {
                let _ = hub.set_privacy_settings(allow_privacy_curtain, lock_on_remote_disconnect);
            }
            st.local_privacy_curtain.lock_on_disconnect_armed = lock_on_remote_disconnect;
            st.push_log(
                "info",
                &format!(
                    "已更新被控端安全策略：隐私黑屏={}，断开自动锁屏={}",
                    if allow_privacy_curtain {
                        "允许"
                    } else {
                        "关闭"
                    },
                    if lock_on_remote_disconnect {
                        "开启"
                    } else {
                        "关闭"
                    }
                ),
            );
            st.push_state();
        }
        UiCommand::SetRemotePrivacyCurtain { device_id, config } => {
            if let Some(ref hub) = st.hub_client {
                let _ = hub.set_remote_privacy_curtain(DeviceId::new(device_id.as_str()), config);
            }
        }
        UiCommand::SetRemoteDisplayProfile {
            device_id,
            display_index,
            width,
            height,
            scale_factor,
            restore,
        } => {
            if let Some(ref hub) = st.hub_client {
                let _ = hub.set_remote_display_profile(
                    DeviceId::new(device_id.as_str()),
                    display_index,
                    width,
                    height,
                    scale_factor,
                    restore,
                );
            }
        }
        UiCommand::SetAdaptiveResolutionPref { device_id, enabled } => {
            let fp = st.peer_fingerprint_for_device(&device_id);
            if st
                .config
                .set_adaptive_resolution_peer(&device_id, fp.as_deref(), enabled)
            {
                let _ = st.persist_config();
            }
            st.push_state();
        }
        UiCommand::PromotePhysicalToSlide { edge } => {
            if let Some(ref hub) = st.hub_client {
                let _ = hub.promote_physical_to_slide(edge);
            }
        }
        UiCommand::DemoteTargetToPhysical { device_id } => {
            if let Some(ref hub) = st.hub_client {
                let _ = hub.demote_target_to_physical(DeviceId::new(device_id.as_str()));
            }
        }
        UiCommand::SyncSlideViewportTarget {
            device_id,
            monitor_index,
            edge,
        } => {
            if let Some(ref hub) = st.hub_client {
                let _ = hub.sync_slide_viewport_target(
                    DeviceId::new(device_id.as_str()),
                    monitor_index,
                    edge,
                );
            }
        }
        UiCommand::WakeRemoteDisplay {
            device_id,
            slide_in,
        } => {
            st.promote_metadata_sync_for_device(&device_id);
            if let Some(ref hub) = st.hub_client {
                let _ = hub.wake_remote_display(DeviceId::new(device_id.as_str()), slide_in);
            }
        }
        UiCommand::EnterRemoteWorkspace {
            device_id,
            fingerprint,
            as_window,
        } => {
            let fp_lower = fingerprint
                .as_deref()
                .or_else(|| {
                    st.connected_peers
                        .iter()
                        .find(|p| p.device.id.as_str() == device_id)
                        .map(|p| p.fingerprint.as_str())
                })
                .or_else(|| {
                    st.personal
                        .devices()
                        .into_iter()
                        .find(|d| d.name == device_id)
                        .map(|_| "")
                })
                .map(|s| s.trim().to_ascii_lowercase())
                .filter(|s| !s.is_empty())
                .or_else(|| {
                    st.personal
                        .devices()
                        .into_iter()
                        .find(|d| d.name == device_id)
                        .map(|d| d.fingerprint.to_ascii_lowercase())
                });

            let connected_peer = st.connected_peers.iter().find(|p| {
                p.connected
                    && (p.device.id.as_str() == device_id
                        || fp_lower
                            .as_deref()
                            .is_some_and(|fp| p.fingerprint.eq_ignore_ascii_case(fp)))
            });
            if let Some(peer) = connected_peer.cloned() {
                st.promote_metadata_sync_session(&peer.fingerprint);
                if peer.screen_off {
                    if let Some(ref hub) = st.hub_client {
                        let _ = hub.wake_remote_display(peer.device.id.clone(), !as_window);
                    }
                } else if as_window {
                    st.push_event(
                        "open_remote_viewer",
                        &json!({ "device_id": peer.device.id.as_str() }),
                    );
                } else if let Some(ref hub) = st.hub_client {
                    let is_slide = st.config.workspace_mode.is_portable()
                        || peer.crossing_mode == CrossingMode::SlideScreen
                        || st.effective_crossing_mode(
                            peer.device.id.as_str(),
                            Some(peer.fingerprint.as_str()),
                            peer.connection_path.is_wan(),
                        ) == CrossingMode::SlideScreen;
                    if !is_slide {
                        let _ = hub.set_slide_override_active(true);
                    }
                    let _ = hub.send(HubCommand::FocusDevice {
                        target: peer.device.id.clone(),
                    });
                    if !is_slide {
                        let _ = hub.set_slide_override_active(false);
                    }
                }
            } else if let Some(fp) = fp_lower {
                st.pending_wan_slide.insert(
                    fp.clone(),
                    (device_id.clone(), as_window, time::Instant::now()),
                );
                // `pending_wan_slide` owns auto-opening either slide-in or standalone viewer once
                // connected (including wake-if-asleep); pass `open_viewer = false` to avoid
                // duplicate `open_remote_viewer` pushes from `flush_pending_open_viewer`.
                st.connect_peer_via_relay(fp, None, true).await;
            }
        }
        UiCommand::TriggerDragEdgeSlide { device_id, edge } => {
            if let Some(hub) = st.hub_client.clone() {
                let peer = st
                    .connected_peers
                    .iter()
                    .find(|p| p.device.id.as_str() == device_id)
                    .cloned();
                if let Some(p) = peer {
                    if !p.connected && p.reachable {
                        let fp = p.fingerprint.to_ascii_lowercase();
                        st.pending_wan_slide
                            .insert(fp.clone(), (device_id.clone(), false, time::Instant::now()));
                        st.connect_peer_via_relay(fp, None, true).await;
                    } else if p.screen_off {
                        st.promote_metadata_sync_session(&p.fingerprint);
                        let _ = hub.wake_remote_display(DeviceId::new(device_id.as_str()), true);
                    } else {
                        st.promote_metadata_sync_session(&p.fingerprint);
                        let target = DeviceId::new(device_id.as_str());
                        let _ = hub
                            .for_connection(target.clone(), p.generation)
                            .send(HubCommand::DragEdge { target, edge });
                    }
                }
            }
        }
    }
}

fn send_viewer_drag(
    st: &mut BackendState,
    recipient: &crate::state::FileRecipient,
    generation: u64,
    command: HubCommand,
) {
    if let Some(hub) = &st.hub_client
        && st.connected_peers.iter().any(|p| {
            p.connected
                && p.native_file_drag
                && p.device.id.as_str() == recipient.id
                && p.generation == generation
                && p.fingerprint.eq_ignore_ascii_case(&recipient.fingerprint)
        })
        && hub
            .clone()
            .for_connection(DeviceId::new(recipient.id.as_str()), generation)
            .send(command)
            .is_ok()
    {
        st.promote_metadata_sync_session(&recipient.fingerprint);
        return;
    }
    st.push_toast("warn", "拖放已取消", "设备连接或权限已变化。", None);
}

fn send_files_to_pinned_peer(
    st: &mut BackendState,
    recipient: crate::state::FileRecipient,
    paths: Vec<PathBuf>,
) -> Option<String> {
    let crate::state::FileRecipient {
        id: target_id,
        fingerprint: expected_fp,
    } = recipient;
    let valid_files = paths;
    if valid_files.is_empty() {
        st.push_toast("warn", "未选择文件", "请选择文件或文件夹进行传输。", None);
        return None;
    }
    let still_connected_peer = st.connected_peers.iter().any(|p| {
        p.connected && p.device.capabilities.edge_shelf && p.device.id.as_str() == target_id
    }) && st
        .peer_fingerprints
        .get(&target_id)
        .is_some_and(|fp| fp.eq_ignore_ascii_case(&expected_fp));
    if !still_connected_peer {
        // Support unified reachability: if the pinned target is a dormant WAN-reachable personal
        // member with exact matching fingerprint, queue the files and return its fingerprint to dial.
        let expected_lower = expected_fp.trim().to_ascii_lowercase();
        let dormant_match = !expected_lower.is_empty()
            && !st.personal.is_blocked()
            && st
                .personal
                .devices()
                .into_iter()
                .any(|d| !d.paused && d.fingerprint.eq_ignore_ascii_case(&expected_lower))
            && st
                .relay
                .wan_peers
                .get(&expected_lower)
                .is_some_and(|w| matches!(w.status.as_str(), "reachable" | "connecting"));
        if dormant_match {
            st.pending_wan_files
                .entry(expected_lower.clone())
                .or_default()
                .push((
                    crate::state::FileRecipient {
                        id: target_id.clone(),
                        fingerprint: expected_fp,
                    },
                    valid_files,
                    time::Instant::now(),
                ));
            st.push_toast(
                "info",
                &format!("正在接通「{target_id}」发送文件…"),
                "安全会话建立后将自动投递。",
                None,
            );
            return Some(expected_lower);
        }
        st.push_toast(
            "error",
            "接收设备状态已变化",
            &format!("「{target_id}」已断开或身份变化，本次发送已取消。"),
            Some("desk"),
        );
        return None;
    }
    let Some(hub) = st.hub_client.clone() else {
        st.push_toast(
            "warn",
            "引擎尚未就绪",
            "请先完成系统权限授权。",
            Some("perms"),
        );
        return None;
    };

    let generation = st
        .connected_peers
        .iter()
        .find(|p| p.connected && p.device.id.as_str() == target_id)?
        .generation;
    // Promote any silent metadata-sync relay circuit immediately before offering files so
    // the 12s auto-sleep timer never severs an active transfer or invalidates pending offers.
    st.promote_metadata_sync_session(&expected_fp);
    *st.active_file_sends.entry(target_id.clone()).or_insert(0) += 1;
    let hub = hub.for_connection(DeviceId::new(target_id.as_str()), generation);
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
    None
}

// A drop or a picker result belongs to exactly the table the user saw.
/// The announced path under the file name it was saved as, which is numbered if the name was taken.
fn landed_name(announced: &str, saved: &Path) -> String {
    let folder = announced
        .rfind(['/', '\\'])
        .map_or("", |i| &announced[..=i]);
    let name = saved.file_name().unwrap_or_default().to_string_lossy();
    format!("{folder}{name}")
}

fn table_is_available(st: &mut BackendState, id: &str) -> bool {
    if tea::raw(id).is_some_and(|id| st.tea.engine.available(id)) {
        return true;
    }
    st.push_toast(
        "warn",
        "茶几已不可用",
        "没有分享任何内容，请重新选择茶几。",
        Some("table"),
    );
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
    } else if matches!(
        ext.as_str(),
        "jpg" | "jpeg" | "bmp" | "tif" | "tiff" | "gif" | "webp"
    ) {
        let mut reader = image::ImageReader::open(path)
            .ok()?
            .with_guessed_format()
            .ok()?;
        let mut limits = image::Limits::default();
        limits.max_image_width = Some(12_000);
        limits.max_image_height = Some(12_000);
        limits.max_alloc = Some(192 * 1024 * 1024);
        reader.limits(limits);
        let mut img = reader.decode().ok()?;
        if img.width().max(img.height()) > max_edge {
            img = img.thumbnail(max_edge, max_edge);
        }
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
                std::fs::read(&tmp)
                    .ok()
                    .and_then(|b| decode_png_to_rgba(&b))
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

fn publish_table_paths_async(
    st: &mut BackendState,
    circle_id: &str,
    paths: Vec<PathBuf>,
    note: Option<String>,
    drop_pos: Option<[f32; 2]>,
) {
    if paths.is_empty() {
        st.push_toast(
            "warn",
            "未选择文件",
            "请选择至少一个文件或文件夹放到共享茶几。",
            None,
        );
        return;
    }
    if let Some(id) = tea::raw(circle_id) {
        st.tea.publish_files(id, paths, note, drop_pos);
    }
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
            let peers = st.merged_discovered_peers();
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
        IpcCommand::Disconnect { device_id } => {
            handle_ui_command(
                st,
                UiCommand::DisconnectPeer {
                    device_id: device_id.clone(),
                },
            )
            .await;
            #[cfg(feature = "verify-stream")]
            if unbezel_runtime::verify_stream::lease_secs().is_some()
                && device_id.starts_with("verify-")
                && st.local_device.id.as_str().starts_with("verify-")
                && let Some(endpoint) = st.build_relay_endpoint()
            {
                let result = unbezel_runtime::verify_stream::release_circuits(&endpoint).await;
                let _ = req.reply.send(result.map(|count| {
                    json!({
                        "ok":true, "disconnected":device_id,"released_test_circuits":count
                    })
                }));
                return;
            }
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
            let Some(peer) = st
                .connected_peers
                .iter()
                .find(|p| p.device.id.as_str() == device_id && st.is_screen_peer(p))
                .cloned()
            else {
                let _ = req.reply.send(Err("目标屏幕未连接或不支持跨屏".to_owned()));
                return;
            };
            let generation = peer.generation;
            let fingerprint = (!peer.fingerprint.trim().is_empty())
                .then(|| peer.fingerprint.trim().to_ascii_lowercase());
            let admission = peer.admission.or_else(|| {
                fingerprint
                    .as_deref()
                    .and_then(|fp| st.personal.member_admission(fp))
            });
            if let Some(edge_str) = edge {
                handle_ui_command(
                    st,
                    UiCommand::PlacePeerRelative {
                        generation,
                        fingerprint,
                        admission,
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
                        fingerprint,
                        admission,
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
        IpcCommand::SetWorkspaceMode { mode } => {
            let (parsed, label) = match parse_ipc_workspace_mode(&mode) {
                Ok(v) => v,
                Err(err) => {
                    let _ = req.reply.send(Err(err));
                    return;
                }
            };
            st.apply_workspace_mode(parsed, false);
            let _ = req
                .reply
                .send(Ok(json!({ "ok": true, "workspace_mode": label })));
        }
        IpcCommand::Diagnostics => {
            let res = if let Some(ref hub) = st.hub_client {
                hub.diagnostics()
                    .await
                    .and_then(|snap| serde_json::to_value(snap).map_err(|e| e.to_string()))
            } else {
                serde_json::to_value(DiagnosticsSnapshot::idle(
                    st.local_device.id.as_str(),
                    st.connected_peers.iter().filter(|p| p.connected).count(),
                ))
                .map_err(|e| e.to_string())
            };
            let _ = req.reply.send(res);
        }
        IpcCommand::StreamStart {
            target,
            mode,
            max_width,
            display_index,
            audio,
        } => {
            let (ui_target, resolved_label) = match resolve_ipc_stream_target(
                &st.connected_peers,
                st.local_device.id.as_str(),
                &target,
            ) {
                Ok(v) => v,
                Err(err) => {
                    let _ = req.reply.send(Err(err));
                    return;
                }
            };
            if st.hub_client.is_none() {
                let _ = req
                    .reply
                    .send(Err("桌面引擎尚未就绪，请先授予系统权限".to_owned()));
                return;
            }
            let is_local = matches!(ui_target, UiTarget::Local);
            let dormant_wan_fp = if is_local {
                None
            } else {
                st.connected_peers
                    .iter()
                    .find(|p| {
                        p.device.id.as_str() == resolved_label
                            && !p.connected
                            && p.reachable
                            && !p.fingerprint.trim().is_empty()
                    })
                    .map(|p| p.fingerprint.clone())
            };
            let now = now_epoch_ms();
            let mode_str = mode.as_deref().unwrap_or("hybrid");
            st.usp_stream_stats.insert(
                resolved_label.clone(),
                UspStreamStatsRecord::new_starting(resolved_label.clone(), 0, mode_str, now),
            );
            let opts = json!({
                "device_id": resolved_label,
                "is_local": is_local,
                "mode": mode,
                "restart_stream": true,
                "max_width": max_width,
                "display_index": display_index,
                "audio": audio,
            });
            if let Some(fp) = dormant_wan_fp {
                // Manual dial replaces stale circuits. Queue the complete viewer request.
                st.connect_peer_via_relay(fp, Some(opts), true).await;
            } else {
                st.cancel_pending_viewer(Some(&resolved_label));
                st.push_event("open_remote_viewer", &opts);
            }
            let _ = req.reply.send(Ok(json!({
                "ok": true,
                "target": resolved_label,
                "is_local": is_local,
                "mode": mode_str,
                "state": "starting",
            })));
        }
        IpcCommand::StreamStop { target } => {
            let resolved_label = target
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(|raw| {
                    resolve_ipc_stream_target(&st.connected_peers, st.local_device.id.as_str(), raw)
                        .map_or_else(|_| raw.to_owned(), |(_, label)| label)
                });
            st.cancel_pending_viewer(resolved_label.as_deref());
            for (id, rec) in &mut st.usp_stream_stats {
                if resolved_label.as_ref().is_none_or(|target| id == target)
                    && matches!(rec.state.as_str(), "starting" | "reconnecting" | "active")
                {
                    rec.on_stopped(
                        rec.request_id,
                        0,
                        Some("ctl stream stop".into()),
                        false,
                        now_epoch_ms(),
                    );
                }
            }
            st.push_event(
                "close_remote_viewer",
                &json!({ "device_id": resolved_label }),
            );
            if let Some(ref hub) = st.hub_client {
                match resolved_label.as_deref() {
                    None => {
                        st.keep_warm_deadlines.clear();
                        let _ = hub.stop_usp_stream(None, Some("ctl stream stop".to_owned()));
                    }
                    Some(id) if id == st.local_device.id.as_str() => {
                        let _ =
                            hub.stop_usp_stream_for_peer(None, Some("ctl stream stop".to_owned()));
                    }
                    Some(id) => {
                        let _ = hub.stop_usp_stream_for_peer(
                            Some(DeviceId::new(id)),
                            Some("ctl stream stop".to_owned()),
                        );
                    }
                }
            }
            let _ = req.reply.send(Ok(json!({
                "ok": true,
                "target": resolved_label.unwrap_or_else(|| "all".to_owned()),
            })));
        }
        IpcCommand::StreamStats { target } => {
            let now = now_epoch_ms();
            let all: Vec<UspStreamStatsRecord> = st
                .usp_stream_stats
                .values()
                .map(|r| r.snapshot_at(now))
                .collect();
            let payload = if let Some(raw) =
                target.as_deref().map(str::trim).filter(|s| !s.is_empty())
            {
                let key = if raw.eq_ignore_ascii_case("local") {
                    st.local_device.id.as_str().to_owned()
                } else if (raw.eq_ignore_ascii_case("peer") || raw.eq_ignore_ascii_case("remote"))
                    && all.len() == 1
                {
                    all[0].target.clone()
                } else {
                    raw.to_owned()
                };
                let matched = all.iter().find(|r| r.target == key).cloned();
                json!({
                    "target": key,
                    "stream": matched,
                    "streams": all,
                })
            } else {
                json!({
                    "streams": all,
                })
            };
            let _ = req.reply.send(Ok(payload));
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
                    &format!(
                        "已监听端口 {bound_port}，但尚未检测到可用局域网 IP（联网后自动刷新）"
                    ),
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
            counted_admission,
            dial,
            relay_lease,
            result,
        } => {
            if counted_admission && session_gen == st.session_gen {
                st.in_flight_personal_admissions =
                    st.in_flight_personal_admissions.saturating_sub(1);
            }
            if session_gen != st.session_gen
                || listener_gen.is_some_and(|g| g != st.listener_gen || !st.listening)
            {
                if let Some((cid, _, ep)) = relay_lease {
                    relay::spawn_revoke_relay_circuit(ep, cid);
                }
                if let Ok(session) = result {
                    session.close("stale personal session");
                }
                return;
            }
            if let Some(fp) = dial {
                st.finish_personal_dial(&fp, result.is_ok());
            }
            match &result {
                Ok(session) => {
                    if relay_lease.is_some() {
                        let fp_lower = session.peer_key().to_ascii_lowercase();
                        st.finish_relay_dial_success(&fp_lower, relay_lease);
                    }
                    st.finalize_post_admit_bootstrap_relay();
                }
                Err(_) => {
                    if let Some((cid, _, ep)) = relay_lease {
                        relay::spawn_revoke_relay_circuit(ep, cid);
                    }
                }
            }
            st.refresh_personal();
            if st.in_flight_personal_admissions == 0 {
                st.reconcile_relay_if_effective_changed();
            }
            match result {
                Ok(session) => st.activate_peer_session(session, listener_gen),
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
            let fp = session.remote_fingerprint().short_code();
            let remote_addr = session.remote_addr().to_string();

            if session.table_only() {
                st.tea
                    .engine
                    .accept(session, !st.effective_require_trusted_pairing());
                return;
            }
            if session.personal_link() == Some(PersonalLink::Resume) {
                st.accept_personal(session, Some(listener_gen), None);
                return;
            }
            if session.personal_link() != Some(PersonalLink::Pair) {
                session.close("personal admission required");
                return;
            }
            if st.effective_require_trusted_pairing() {
                session.close("strict trusted-only mode");
                st.push_log(
                    "warn",
                    &format!(
                        "已拦截未配对设备 `{peer_id}`（配对码 {fp}）：当前为仅允许已配对设备模式"
                    ),
                );
                return;
            }
            // Hold untrusted inbound sessions OUTSIDE DeskHubRuntime until user explicitly approves.
            // Deduplicate by fingerprint so retries from the same peer replace the stale socket
            // rather than stacking duplicate approval banners.
            st.enqueue_pending_inbound(session, Some(listener_gen), remote_addr, None);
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
        InternalEvent::FilesPicked { recipient, paths } => {
            if let Some(dial_fp) = send_files_to_pinned_peer(st, recipient, paths) {
                st.connect_peer_via_relay(dial_fp, None, true).await;
            }
        }
        InternalEvent::TableFilesPicked {
            circle_id,
            note,
            paths,
        } => {
            if table_is_available(st, &circle_id) {
                publish_table_paths_async(st, &circle_id, paths, note, None);
            }
        }
        InternalEvent::FilesSendFinished {
            target_id,
            first_name,
            result,
        } => {
            if let Some(count) = st.active_file_sends.get_mut(&target_id) {
                *count = count.saturating_sub(1);
                if *count == 0 {
                    st.active_file_sends.remove(&target_id);
                }
            }
            match result {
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
                    st.push_toast(
                        "ok",
                        &format!("已通知 {target_id}"),
                        &summary,
                        Some("share"),
                    );
                }
                Err(err) => {
                    st.push_log("error", &format!("发送文件到 `{target_id}` 失败：{err}"));
                    st.push_toast("error", "文件发送失败", &err, Some("share"));
                }
            }
        }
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
            st.push_log(
                "ok",
                &format!("接收文件保存目录已更改为：{}", path.display()),
            );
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
                                "已启用 Windows 系统输入服务（LocalSystem），并已建立连接",
                            );
                            st.push_toast(
                                "ok",
                                "已开启管理员窗口控制",
                                "Unbezel 系统输入服务已启动，可直接操作管理员控制台、任务管理器与 UAC 界面。",
                                None,
                            );
                        }
                        "disable" => {
                            st.push_diag_log(
                                "info",
                                "platform",
                                "已关闭 Windows 管理员窗口控制并卸载系统输入服务",
                            );
                            st.push_toast(
                                "info",
                                "已关闭管理员窗口控制",
                                "已断开连接并卸载 Unbezel 系统输入服务。",
                                None,
                            );
                        }
                        "reconnect" => {
                            st.push_diag_log("ok", "platform", "Windows 管理员输入服务已重新连接");
                            st.push_toast(
                                "ok",
                                "系统输入服务已连接",
                                "已恢复控制管理员窗口与 UAC 安全桌面。",
                                None,
                            );
                        }
                        _ => {
                            if status.helper_connected || status.process_elevated {
                                st.push_diag_log(
                                    "ok",
                                    "platform",
                                    if status.service_installed {
                                        "启动时已自动连接 Windows LocalSystem 系统输入服务"
                                    } else {
                                        "启动时已自动连接 Windows 管理员输入助手"
                                    },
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
        InternalEvent::RelayPresence {
            presence_gen,
            event,
        } => {
            st.handle_relay_presence_event(presence_gen, event).await;
            st.sync_reachable_peers_to_hub();
        }
        InternalEvent::GlobalShortcut(ev) => match ev.id {
            GlobalShortcutId::SpaceSwitcher => {
                // Reclaim local input focus immediately if a remote peer currently holds physical
                // focus so typing, Arrows, Enter, and Esc work locally in the Space Switcher.
                if !st.active_focus.is_empty()
                    && st.active_focus != st.local_device.id.as_str()
                    && let Some(ref hub) = st.hub_client
                {
                    let _ = hub.send(HubCommand::FocusLocal);
                }
                let _ = st.proxy.send_event(UiPushEvent::ToggleSpaceSwitcher);
            }
            GlobalShortcutId::ToggleWorkspaceMode => {
                let next = st.config.workspace_mode.toggled().to_runtime();
                st.apply_workspace_mode(next, true);
            }
            GlobalShortcutId::Custom(_) => {}
        },
        InternalEvent::RelayDialLeaseAllocated {
            session_gen,
            dial_id,
            fp,
            circuit_id,
            generation,
        } => {
            st.handle_relay_dial_lease_allocated(session_gen, dial_id, &fp, circuit_id, generation);
        }
        InternalEvent::RelayDialFinished {
            session_gen,
            dial_id,
            fp,
            manual,
            lease_meta,
            result,
        } => {
            if session_gen != st.session_gen {
                if let Ok(session) = result {
                    session.close("stale relay session");
                }
                return;
            }
            let fp_lower = fp.trim().to_ascii_lowercase();
            let is_current = st
                .relay
                .in_flight_dials
                .get(&fp_lower)
                .is_some_and(|cur| cur.dial_id == dial_id);
            if !is_current {
                // Always discard superseded dial completions (both Ok and Err) without modifying
                // the active replacement dial or pending viewer/slide requests.
                if let Ok(session) = result {
                    session.close("superseded relay dial");
                }
                return;
            }
            let finished_dial = st.relay.in_flight_dials.remove(&fp_lower);
            let was_rotation = finished_dial.as_ref().is_some_and(|d| d.rotation);
            let buffered_inbound = finished_dial.and_then(|d| d.pending_inbound_lease);
            match result {
                Ok(session) => {
                    st.finish_relay_dial_success(&fp_lower, lease_meta);
                    Box::pin(handle_internal_event(
                        st,
                        InternalEvent::PersonalReady {
                            session_gen,
                            listener_gen: None,
                            manual: false,
                            counted_admission: false,
                            dial: None,
                            relay_lease: None,
                            result: Ok(session),
                        },
                    ))
                    .await;
                }
                Err(err) => {
                    if let Some(inbound_lease) = buffered_inbound
                        && !st.is_peer_connected_by_fp(&fp_lower)
                        && st.hub_client.is_some()
                    {
                        st.spawn_inbound_relay_lease_dial(fp_lower, inbound_lease);
                        return;
                    }
                    if was_rotation && st.is_peer_connected_by_fp(&fp_lower) {
                        st.relay.silent_rotation_fps.remove(&fp_lower);
                        return;
                    }
                    let safe =
                        crate::config::redact_secret(&err, &st.effective_relay_bearer_token());
                    let friendly = relay::format_relay_error(&safe);
                    let was_silent_sync = st.relay.metadata_sync_in_flight.contains(&fp_lower);
                    let pending_slide = st.pending_wan_slide.remove(&fp_lower);
                    let had_pending_files = st.pending_wan_files.remove(&fp_lower).is_some();
                    let dev_id = pending_slide
                        .as_ref()
                        .map(|(id, _, _)| id.clone())
                        .or_else(|| {
                            st.personal
                                .devices()
                                .into_iter()
                                .find(|d| d.fingerprint.eq_ignore_ascii_case(&fp_lower))
                                .map(|d| d.name)
                        })
                        .unwrap_or_else(|| fp_lower.clone());
                    if had_pending_files {
                        st.push_toast("error", &format!("发送给「{dev_id}」失败"), &friendly, None);
                    }
                    if !was_silent_sync || manual || pending_slide.is_some() || had_pending_files {
                        let _ = st.proxy.send_event(UiPushEvent::OnDemandDialFailed {
                            device_id: dev_id,
                            fingerprint: fp_lower.clone(),
                            error: friendly,
                        });
                    }
                    st.finish_relay_dial_error(&fp_lower, manual, &err);
                    st.sync_reachable_peers_to_hub();
                }
            }
        }
        InternalEvent::RelayCircuitRenewed {
            session_gen,
            fp,
            circuit_id,
            result,
        } => {
            st.handle_relay_circuit_renewed(session_gen, &fp, circuit_id, result);
        }
        InternalEvent::RelayProbeFinished {
            probe_presence_gen,
            matches_active,
            report,
        } => {
            st.handle_relay_probe_finished(probe_presence_gen, matches_active, &report);
        }
        InternalEvent::RelayPairOutboundFinished {
            session_gen,
            fp,
            lease_meta,
            result,
        } => {
            let fp_lower = fp.trim().to_ascii_lowercase();
            st.relay.in_flight_pair_handshakes.remove(&fp_lower);
            if session_gen == st.session_gen {
                st.in_flight_personal_admissions =
                    st.in_flight_personal_admissions.saturating_sub(1);
            }
            if session_gen != st.session_gen {
                if let Some((cid, _, ep)) = lease_meta {
                    relay::spawn_revoke_relay_circuit(ep, cid);
                }
                if let Ok(session) = result {
                    session.close("stale relay pair session");
                }
                return;
            }
            match result {
                Ok(session) => {
                    st.finish_relay_dial_success(&fp_lower, lease_meta);
                    st.finalize_post_admit_bootstrap_relay();
                    st.refresh_personal();
                    if st.in_flight_personal_admissions == 0 {
                        st.reconcile_relay_if_effective_changed();
                    }
                    st.activate_peer_session(session, None);
                    st.push_state();
                }
                Err(error) => {
                    if st.in_flight_personal_admissions == 0 {
                        st.reconcile_relay_if_effective_changed();
                    }
                    let safe =
                        crate::config::redact_secret(&error, &st.effective_relay_bearer_token());
                    let friendly = relay::format_relay_error(&safe);
                    st.push_toast("error", "未能加入我的设备", &friendly, None);
                    st.push_state();
                }
            }
        }
        InternalEvent::RelayInboundPairReady {
            session_gen,
            fp,
            lease_meta,
            result,
        } => {
            let fp_lower = fp.trim().to_ascii_lowercase();
            st.relay.in_flight_pair_handshakes.remove(&fp_lower);
            if session_gen != st.session_gen
                || !st.listening
                || st.effective_require_trusted_pairing()
                || st.personal.is_blocked()
                || st.personal.allows(&fp_lower)
            {
                if let Some((cid, _, ep)) = lease_meta {
                    relay::spawn_revoke_relay_circuit(ep, cid);
                }
                if let Ok(session) = result {
                    session.close("relay pair rejected by local visibility");
                }
                return;
            }
            match result {
                Ok(session) => {
                    st.enqueue_pending_inbound(session, None, "跨网中继".to_owned(), lease_meta);
                }
                Err(error) => {
                    let safe =
                        crate::config::redact_secret(&error, &st.effective_relay_bearer_token());
                    st.push_diag_log("warn", "relay", &format!("跨网配对握手未完成：{safe}"));
                }
            }
        }
        InternalEvent::P2pOfferReady {
            session_gen,
            fp,
            peer_id,
            attempt_id,
            stun_addr,
            duration_ms,
            result,
        } => {
            st.handle_p2p_offer_ready(
                session_gen,
                &fp,
                peer_id,
                attempt_id,
                stun_addr,
                duration_ms,
                result,
            );
        }
        InternalEvent::P2pUpgradeFinished {
            session_gen,
            fp,
            peer_id,
            record,
            result,
        } => {
            if session_gen != st.session_gen {
                if let Ok((session, _)) = result {
                    session.close("stale p2p session");
                }
                return;
            }
            if let Some(ref hub) = st.hub_client {
                let _ = hub.record_p2p_attempt(*record);
            }
            match result {
                Ok((session, strategy))
                    if session
                        .negotiated_capabilities()
                        .contains(unbezel_proto::ControlCapabilities::PATH_HANDOFF) =>
                {
                    st.begin_p2p_handoff(fp, &peer_id, session, strategy);
                }
                Ok((session, strategy)) => {
                    if st.is_fp_user_busy(&fp, Some(peer_id.as_str())) {
                        // Mirror mobile `wan_relay`: defer adopting a completed P2P session if the
                        // peer became busy (active stream, focus, or file transfer) mid-punch so
                        // the working Relay session is never disrupted.
                        st.relay.p2p_in_flight.remove(&fp);
                        st.relay.p2p_pending_offers.remove(&fp);
                        session.close("deferred p2p upgrade while peer is busy");
                        st.push_diag_log(
                            "info",
                            "p2p",
                            &format!("「{peer_id}」正在进行画面/控制/传输，已延后 P2P 直连切换"),
                        );
                        return;
                    }
                    let rtt_ms = session.rtt().as_secs_f64() * 1000.0;
                    st.handle_p2p_upgrade_finished(
                        &fp,
                        &peer_id,
                        true,
                        Some(rtt_ms),
                        Some(strategy),
                        None,
                    );
                    Box::pin(handle_internal_event(
                        st,
                        InternalEvent::PersonalReady {
                            session_gen,
                            listener_gen: None,
                            manual: false,
                            counted_admission: false,
                            dial: None,
                            relay_lease: None,
                            result: Ok(session),
                        },
                    ))
                    .await;
                }
                Err(err) => {
                    st.handle_p2p_upgrade_finished(&fp, &peer_id, false, None, None, Some(&err));
                }
            }
        }
        InternalEvent::LocalAppAlert(alert) => {
            let _ = st.handle_local_app_alert_event(alert);
        }
        InternalEvent::Hub(note) => match note {
            HubNotification::PeerConnected(snap) => {
                let fp_lower = snap.fingerprint.trim().to_ascii_lowercase();
                st.peer_generations
                    .insert(snap.device.id.as_str().to_owned(), snap.generation);
                if !fp_lower.is_empty() {
                    st.peer_fingerprints.insert(
                        snap.device.id.as_str().to_owned(),
                        snap.fingerprint.trim().to_ascii_uppercase(),
                    );
                    if st
                        .relay
                        .silent_disconnect_fps
                        .get(&fp_lower)
                        .is_some_and(|&g| g != snap.generation)
                    {
                        st.relay.silent_disconnect_fps.remove(&fp_lower);
                    }
                    if !snap.connection_path.is_wan() {
                        // A direct LAN session is never a silent WAN metadata-sync circuit.
                        st.promote_metadata_sync_session(&fp_lower);
                    }
                    st.confirm_hub_peer_path(&fp_lower, snap.generation, &snap.connection_path);
                    // Keep any outbound `PendingActivation` lease pending until `LayoutChanged`
                    // atomically installs the authoritative connected snapshot into
                    // `st.connected_peers`, so a 500ms tick between notifications never drops it.
                }
                st.sync_peer_slide_mode(snap.device.id.as_str(), Some(snap.fingerprint.as_str()));
                let was_silent_rotation =
                    !fp_lower.is_empty() && st.relay.silent_rotation_fps.remove(&fp_lower);
                let is_silent = was_silent_rotation
                    || (!fp_lower.is_empty()
                        && snap.connection_path.is_wan()
                        && (st.relay.metadata_sync_sessions.contains_key(&fp_lower)
                            || st.relay.metadata_sync_in_flight.contains(&fp_lower)
                            || st.relay.inbound_on_demand_fps.contains(&fp_lower)));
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
                if !is_silent {
                    st.push_toast(
                        "ok",
                        &format!("已连接 {}", snap.device.id),
                        &format!("延迟 {:.1}ms · 拖动屏幕可实时调整跨屏位置", snap.rtt_ms),
                        None,
                    );
                }
                if st.personal.allows(&fp_lower) {
                    st.personal_attempts.remove(&fp_lower);
                }
            }
            HubNotification::PeerDisconnected { device_id, reason } => {
                if st.last_offer.as_ref().is_some_and(|offer| {
                    offer.source == device_id.as_str() && !offer.retained_inline
                }) {
                    st.last_offer = None;
                }
                let disconnected_gen =
                    st.peer_generations.remove(device_id.as_str()).or_else(|| {
                        st.connected_peers
                            .iter()
                            .find(|p| p.connected && p.device.id == device_id)
                            .map(|p| p.generation)
                    });
                let disconnected_fp = st
                    .peer_fingerprints
                    .remove(device_id.as_str())
                    .map(|fp| fp.to_ascii_lowercase());
                let is_silent = disconnected_fp.as_deref().is_some_and(|fp| {
                    st.relay.deferred_tea_sessions.remove(fp);
                    st.relay.silent_rotation_fps.remove(fp);
                    st.revoke_confirmed_relay_circuit_for_gen(fp, disconnected_gen);
                    if st.relay.online_fps.contains(fp) {
                        st.relay
                            .peer_ready_at
                            .insert(fp.to_owned(), time::Instant::now());
                    }
                    let was_sleep = disconnected_gen.is_some_and(|conn_gen| {
                        st.relay.silent_disconnect_fps.get(fp) == Some(&conn_gen)
                    });
                    if was_sleep {
                        st.relay.silent_disconnect_fps.remove(fp);
                    }
                    let was_meta = st.relay.metadata_sync_sessions.remove(fp).is_some();
                    let was_inbound = st.relay.inbound_on_demand_fps.remove(fp);
                    if !was_sleep {
                        let cur_rev = st.personal.workspace_revision();
                        let unconfirmed = was_meta
                            || st.relay.synced_workspace_rev.get(fp) != Some(&cur_rev)
                            || st.is_workspace_rev_recently_changed();
                        if unconfirmed {
                            // Keep any prior confirmed revision instead of erasing to `None`, so a
                            // higher-fingerprint peer does not lose retry eligibility.
                            if st.relay.synced_workspace_rev.get(fp) == Some(&cur_rev) {
                                st.relay.synced_workspace_rev.remove(fp);
                            }
                            if was_meta || st.is_workspace_rev_recently_changed() {
                                st.relay.dirty_sync_fps.insert(fp.to_owned());
                            }
                            if was_meta {
                                st.record_metadata_sync_retry_backoff(fp);
                            }
                        }
                    }
                    was_sleep || was_meta || was_inbound
                });
                st.peer_listener_gen.remove(device_id.as_str());
                st.prune_retired_listener_nodes();
                for item in &mut st.parked_shelf {
                    if item.source == device_id.as_str() {
                        "expired".clone_into(&mut item.status);
                        item.error =
                            Some("发送方已断开，该传输任务已失效，请在发送端重新发送".to_owned());
                        item.started_at_ms = None;
                    }
                }
                if is_silent {
                    st.push_diag_log(
                        "info",
                        "relay",
                        &format!("设备 `{device_id}` 跨网同步会话已结束（{reason}）"),
                    );
                } else {
                    st.push_log("warn", &format!("设备 `{device_id}` 已断开：{reason}"));
                    st.push_toast("warn", &format!("设备 `{device_id}` 已断开"), &reason, None);
                }
            }
            HubNotification::LayoutChanged(peers) => {
                // Reconcile `peer_fingerprints` and `peer_generations` strictly against actively
                // connected peers so offline/dormant placeholders never block LAN auto-reconnect.
                let mut active_fps = HashMap::with_capacity(peers.len());
                let mut active_gens = HashMap::with_capacity(peers.len());
                for p in &peers {
                    if !p.connected {
                        continue;
                    }
                    active_gens.insert(p.device.id.as_str().to_owned(), p.generation);
                    let norm = p.fingerprint.trim().to_ascii_uppercase();
                    if !norm.is_empty() {
                        active_fps.insert(p.device.id.as_str().to_owned(), norm);
                    }
                }
                st.peer_fingerprints = active_fps;
                st.peer_generations = active_gens;
                st.connected_peers = peers;
                // Atomically confirm any `PendingActivation` metadata-sync lease once the
                // authoritative `connected_peers` snapshot contains the live WAN peer.
                let now = time::Instant::now();
                let cur_rev = st.personal.workspace_revision();
                let mut promote_after_layout: Vec<String> = Vec::new();
                for p in &st.connected_peers {
                    if !p.connected {
                        continue;
                    }
                    let fp_lower = p.fingerprint.trim().to_ascii_lowercase();
                    if fp_lower.is_empty() {
                        continue;
                    }
                    if matches!(
                        st.relay.metadata_sync_sessions.get(&fp_lower),
                        Some(relay::MetadataSyncLease::PendingActivation { .. })
                    ) {
                        if !st.config.relay.on_demand_only || !st.is_connected_peer_wan(p) {
                            promote_after_layout.push(fp_lower);
                        } else {
                            st.relay.metadata_sync_sessions.insert(
                                fp_lower,
                                relay::MetadataSyncLease::Active {
                                    generation: p.generation,
                                    settled_at: now,
                                    settled_rev: cur_rev,
                                },
                            );
                        }
                    }
                }
                for fp_lower in promote_after_layout {
                    st.promote_metadata_sync_session(&fp_lower);
                }
                st.relay.relayed_fps.retain(|fp| {
                    st.connected_peers.iter().any(|p| {
                        p.connected
                            && p.connection_path.is_relay()
                            && p.fingerprint.eq_ignore_ascii_case(fp)
                    })
                });
                let connected_paths: Vec<(String, u64, unbezel_transport::ConnectionPath)> = st
                    .connected_peers
                    .iter()
                    .filter_map(|p| {
                        if !p.connected {
                            return None;
                        }
                        let fp = p.fingerprint.trim().to_ascii_lowercase();
                        (!fp.is_empty()).then_some((fp, p.generation, p.connection_path.clone()))
                    })
                    .collect();
                let mut live_relay_circuits: HashMap<String, u64> = HashMap::new();
                for (fp, conn_gen, path) in &connected_paths {
                    st.confirm_hub_peer_path(fp, *conn_gen, path);
                    if let unbezel_transport::ConnectionPath::Relay { circuit_id, .. } = *path {
                        live_relay_circuits.insert(fp.clone(), circuit_id);
                    }
                }
                let tracked_fps: Vec<String> =
                    st.relay.active_relay_circuits.keys().cloned().collect();
                for fp in tracked_fps {
                    let keep = live_relay_circuits.get(&fp).copied();
                    st.revoke_tracked_relay_circuit(&fp, keep);
                }
                st.relay.p2p_capable_fps.retain(|fp, _| {
                    st.connected_peers
                        .iter()
                        .any(|p| p.connected && p.fingerprint.eq_ignore_ascii_case(fp))
                });
                st.sync_all_peer_policies();
                st.sync_all_peer_slide_modes();
                st.peer_listener_gen.retain(|id, _| {
                    st.connected_peers
                        .iter()
                        .any(|p| p.connected && p.device.id.as_str() == id)
                });
                st.prune_retired_listener_nodes();
                if !st
                    .connected_peers
                    .iter()
                    .any(|p| p.connected && p.device.id.as_str() == st.active_focus)
                {
                    st.local_device.id.as_str().clone_into(&mut st.active_focus);
                }
                st.sync_reachable_peers_to_hub();
                st.push_state();
                st.flush_pending_open_viewer();
                st.flush_pending_wan_actions();
            }
            HubNotification::FocusChanged(f) => {
                f.active_device.as_str().clone_into(&mut st.active_focus);
                if st.active_focus != st.local_device.id.as_str() {
                    let focused = st.active_focus.clone();
                    st.promote_metadata_sync_for_device(&focused);
                }
                focus_reason_label(f.reason).clone_into(&mut st.focus_reason);
                st.push_log(
                    "info",
                    &format!("焦点切换 -> {}（{}）", st.active_focus, st.focus_reason),
                );
                st.push_state();
            }
            HubNotification::WorkspaceModeChanged(mode) => {
                let pref = WorkspaceModePref::from_runtime(mode);
                if st.config.workspace_mode != pref {
                    st.config.workspace_mode = pref;
                    let _ = st.persist_config();
                }
                st.push_state();
            }
            HubNotification::EdgeApproach {
                device_id,
                device_name,
                edge,
                progress,
                start_ratio,
                end_ratio,
                monitor_index,
                needs_connect,
                target_asleep,
                file_drag,
            } => {
                let _ = st.proxy.send_event(UiPushEvent::EdgeApproach {
                    device_id: device_id.as_str().to_owned(),
                    device_name,
                    edge,
                    progress,
                    start_ratio,
                    end_ratio,
                    monitor_index,
                    needs_connect,
                    target_asleep,
                    file_drag,
                });
            }
            HubNotification::SlideFocusEntered {
                device_id,
                device_name,
                edge,
                travel_edge,
                entry_display_index,
                has_chained_parent,
                monitor_index,
                return_edge_occupied,
                cursor_anchor_frac,
                needs_connect,
            } => {
                let dev_id_str = device_id.as_str().to_owned();
                st.promote_metadata_sync_for_device(&dev_id_str);
                if needs_connect && let Some(fp) = st.peer_fingerprint_for_device(&dev_id_str) {
                    let fp_lower = fp.to_ascii_lowercase();
                    st.pending_wan_slide.insert(
                        fp_lower.clone(),
                        (dev_id_str.clone(), false, time::Instant::now()),
                    );
                    st.connect_peer_via_relay(fp_lower, None, true).await;
                }
                let _ = device_name;
                let _ = st.proxy.send_event(UiPushEvent::SlideFocusEntered {
                    device_id: dev_id_str,
                    edge,
                    travel_edge,
                    entry_display_index,
                    has_chained_parent,
                    monitor_index,
                    return_edge_occupied,
                    cursor_anchor_frac,
                    needs_connect,
                });
            }
            HubNotification::SlideFocusExited {
                device_id,
                edge,
                monitor_index,
            } => {
                let _ = st.proxy.send_event(UiPushEvent::SlideFocusExited {
                    device_id: device_id.as_str().to_owned(),
                    edge,
                    monitor_index,
                });
            }
            HubNotification::SlideStacksUpdated { stacks } => {
                let mapped: BTreeMap<usize, Vec<String>> = stacks
                    .into_iter()
                    .map(|(mon_idx, peers)| {
                        (
                            mon_idx,
                            peers.into_iter().map(|id| id.as_str().to_owned()).collect(),
                        )
                    })
                    .collect();
                st.slide_stacks = mapped.clone();
                let _ = st.proxy.send_event(UiPushEvent::SlideStacksUpdated(mapped));
            }
            HubNotification::SlideReturnStripOffered {
                device_id,
                device_name,
                source_monitor_index,
                exit_monitor_index,
                exit_edge,
                anchor_frac,
            } => {
                let _ = st.proxy.send_event(UiPushEvent::SlideReturnStripOffered {
                    device_id: device_id.as_str().to_owned(),
                    device_name,
                    source_monitor_index,
                    exit_monitor_index,
                    exit_edge,
                    anchor_frac,
                });
            }
            HubNotification::ViewModeHandoff { target, from, to } => {
                st.push_log(
                    "info",
                    &format!("控制形态无损切换：{target} ({from:?} -> {to:?})"),
                );
                let _ = st.proxy.send_event(UiPushEvent::ViewModeHandoff {
                    device_id: target.as_str().to_owned(),
                    to,
                });
                st.push_state();
            }
            HubNotification::WakeDisplayRequested {
                device_id,
                request_id: _,
                slide_in,
                needs_connect,
            } => {
                let dev_id_str = device_id.as_str().to_owned();
                if needs_connect && let Some(fp) = st.peer_fingerprint_for_device(&dev_id_str) {
                    let fp_lower = fp.to_ascii_lowercase();
                    st.connect_peer_via_relay(fp_lower, None, true).await;
                }
                let _ = st.proxy.send_event(UiPushEvent::WakeDisplayRequested {
                    device_id: dev_id_str,
                    slide_in,
                });
            }
            HubNotification::WakeDisplayResult { device_id, result } => {
                let _ = st.proxy.send_event(UiPushEvent::WakeDisplayResult {
                    device_id: device_id.as_str().to_owned(),
                    result,
                });
            }
            HubNotification::DisplayProfileChanged {
                device_id: _,
                is_local,
                ack,
            } => {
                if is_local {
                    st.local_display_adapted = ack.applied && !ack.restored;
                    st.push_state();
                }
                let _ = st
                    .proxy
                    .send_event(UiPushEvent::DisplayProfileChanged { is_local, ack });
            }
            HubNotification::PrivacyCurtainChanged {
                device_id,
                is_local,
                state,
            } => {
                if is_local {
                    st.local_privacy_curtain = state.clone();
                    st.push_state();
                }
                let _ = st.proxy.send_event(UiPushEvent::PrivacyCurtainChanged {
                    device_id: device_id.as_str().to_owned(),
                    is_local,
                    state,
                });
            }
            HubNotification::FilePasteStarted(progress) => {
                let proxy = st.proxy.clone();
                tokio::spawn(async move {
                    // Avoid flashing a window on an ordinary instant paste.
                    time::sleep(Duration::from_millis(250)).await;
                    if progress.outcome.get()
                        != Some(&unbezel_platform::traits::FilePasteOutcome::Delivered)
                    {
                        let _ = proxy.send_event(UiPushEvent::FilePaste(progress));
                    }
                });
            }
            HubNotification::ClipboardOfferReceived(offer) => {
                let mime_types = match offer.kind {
                    PayloadKind::Clipboard { mime_types } => mime_types,
                    PayloadKind::TextSnippet { .. } => vec!["text/plain".to_owned()],
                    PayloadKind::Files { .. } => {
                        vec![unbezel_proto::payload::FILE_CLIPBOARD_MIME.to_owned()]
                    }
                };
                let dto = ClipboardOfferDto {
                    id: offer.id.0,
                    source: offer.source.as_str().to_owned(),
                    total_bytes: offer.total_bytes,
                    mime_types,
                    ts_ms: now_epoch_ms(),
                    retained_inline: false,
                    expires_at_ms: None,
                };
                let source_via_relay = st.connected_peers.iter().any(|p| {
                    p.connected
                        && p.device.id.as_str() == dto.source
                        && p.connection_path.is_relay()
                });
                let effective_auto_max = if source_via_relay {
                    DEFAULT_DESKTOP_AUTO_CLIPBOARD_MAX_BYTES
                        .min(DEFAULT_RELAY_AUTO_CLIPBOARD_MAX_BYTES)
                } else {
                    DEFAULT_DESKTOP_AUTO_CLIPBOARD_MAX_BYTES
                };
                let will_auto = st.config.auto_sync_clipboard
                    && !offer.id.is_clipboard_files()
                    && dto.total_bytes > 0
                    && dto.total_bytes <= effective_auto_max;
                st.push_log(
                    "info",
                    &format!(
                        "收到来自 {} 的共享剪贴板（{} B，{}）",
                        dto.source,
                        dto.total_bytes,
                        if will_auto {
                            "自动同步"
                        } else {
                            "按需拉取"
                        }
                    ),
                );
                st.last_offer = Some(dto);
                st.push_state();
            }
            HubNotification::ClipboardMaterialized {
                offer_id,
                mime_type,
                bytes_len,
                elapsed,
                ..
            } => {
                if let Some(offer) = st.last_offer.as_mut()
                    && offer.id == offer_id.0
                    && offer.retained_inline
                {
                    offer.retained_inline = false;
                    offer.expires_at_ms = None;
                    st.push_state();
                }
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
            HubNotification::ClipboardInlineReceived {
                offer_id,
                source,
                text,
                sensitive,
                label,
                materialized,
            } => {
                let source_name = source.as_str().to_owned();
                let byte_len = text.len() as u64;
                let char_len = text.chars().count();
                let now_ms = now_epoch_ms();
                let ttl_ms = if sensitive { 120_000 } else { 300_000 };
                st.last_offer = Some(ClipboardOfferDto {
                    id: offer_id.0,
                    source: source_name.clone(),
                    total_bytes: byte_len,
                    mime_types: vec!["text/plain".to_owned()],
                    ts_ms: now_ms,
                    retained_inline: !materialized,
                    expires_at_ms: (!materialized).then(|| now_ms.saturating_add(ttl_ms)),
                });
                let paste_hint = if cfg!(target_os = "macos") {
                    "⌘V"
                } else {
                    "Ctrl+V"
                };
                if sensitive {
                    // Never interpolate raw OTP digits OR untrusted SMS-derived sender labels
                    // into logs or toasts; pass only trusted source device names to the HUD.
                    let friendly_source = st.peer_display_name(&source);
                    if materialized {
                        st.push_log(
                            "ok",
                            &format!("已自动复制来自 {friendly_source} 的验证码（{char_len} 位）"),
                        );
                        let title = "已复制短信验证码".to_owned();
                        let body = format!(
                            "来自 {friendly_source}（{char_len} 位），可直接 {paste_hint} 粘贴"
                        );
                        st.push_toast("ok", &title, &body, None);
                    } else {
                        st.push_log(
                            "info",
                            &format!(
                                "收到来自 {friendly_source} 的验证码（{char_len} 位，未自动写入剪贴板，可手动拉取）"
                            ),
                        );
                        st.push_toast(
                            "info",
                            "收到短信验证码",
                            &format!("来自 {friendly_source}（{char_len} 位），可手动拉取到剪贴板"),
                            None,
                        );
                    }
                    if st.config.otp_hud_sound {
                        unbezel_platform::play_otp_chime();
                    }
                    let _ = st.proxy.send_event(UiPushEvent::OtpHud(OtpHudEvent {
                        offer_id: offer_id.0,
                        source_name: friendly_source,
                        code: SecretOtp(text),
                        materialized,
                    }));
                } else {
                    let origin = match label.as_deref() {
                        Some(tag) if !tag.is_empty() => format!("{source_name} · {tag}"),
                        _ => source_name.clone(),
                    };
                    if materialized {
                        st.push_log(
                            "ok",
                            &format!("远端剪贴板已同步到本机（text/plain，{byte_len} B）"),
                        );
                        st.push_toast(
                            "ok",
                            "剪贴板已同步到本机",
                            &format!("来自 {origin}，可直接 {paste_hint} 粘贴"),
                            None,
                        );
                    } else {
                        st.push_log(
                            "info",
                            &format!(
                                "收到来自 {origin} 的剪贴板（text/plain，{byte_len} B，可手动拉取）"
                            ),
                        );
                    }
                }
                st.push_state();
            }
            HubNotification::ShelfParked(item) => {
                let files = match item.offer.kind {
                    PayloadKind::Files { entries } => entries
                        .into_iter()
                        .map(|e| e.relative_path)
                        .collect::<Vec<_>>(),
                    _ => Vec::new(),
                };
                let Some(generation) = st
                    .connected_peers
                    .iter()
                    .find(|p| p.connected && p.device.id == item.offer.source)
                    .map(|p| p.generation)
                else {
                    return;
                };
                st.promote_metadata_sync_for_device(item.offer.source.as_str());
                let id = st.next_shelf_file_id;
                st.next_shelf_file_id = id.saturating_add(1);
                let dto = ParkedShelfDto {
                    id,
                    generation,
                    payload: item.offer.id,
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
                    format!(
                        "来自 {} 的文件（{}）",
                        dto.source,
                        format_bytes(dto.total_bytes)
                    )
                } else if files.len() == 1 {
                    format!(
                        "{} 发来「{}」（{}）",
                        dto.source,
                        files[0],
                        format_bytes(dto.total_bytes)
                    )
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
                st.parked_shelf
                    .retain(|p| !p.matches(&item.offer.source, generation, item.offer.id));
                st.parked_shelf.insert(0, dto);
                st.parked_shelf.truncate(12);
                st.push_state();
            }
            HubNotification::ShelfFoldersCreated {
                source,
                conn_gen,
                payload_id,
                folders,
            } => {
                let mut finished = false;
                st.parked_shelf.retain_mut(|item| {
                    if item.matches(&source, conn_gen, payload_id) {
                        item.remaining_files.retain(|name| !folders.contains(name));
                        finished = item.remaining_files.is_empty();
                        return !finished;
                    }
                    true
                });
                if finished && let Some(folder) = folders.first() {
                    st.push_toast("ok", "文件夹已保存到收件箱", folder, Some("share"));
                }
                st.push_state();
            }
            HubNotification::ShelfFileReceived {
                source,
                conn_gen,
                payload_id,
                relative_path,
                saved_path,
                bytes_transferred,
                blake3_hex,
                elapsed,
            } => {
                let file_id = st.next_shelf_file_id;
                st.next_shelf_file_id = st.next_shelf_file_id.saturating_add(1);
                let landed_as = landed_name(&relative_path, &saved_path);
                let dto = ShelfLandingDto {
                    id: file_id,
                    relative_path: landed_as.clone(),
                    saved_path: saved_path.display().to_string(),
                    bytes: bytes_transferred,
                    elapsed_ms: u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX),
                    blake3: blake3_hex[..12.min(blake3_hex.len())].to_owned(),
                    ts_ms: now_epoch_ms(),
                };
                // Track batch completion per file so partial batches retain retry controls.
                st.parked_shelf.retain_mut(|p| {
                    if p.matches(&source, conn_gen, payload_id)
                        && let Some(pos) =
                            p.remaining_files.iter().position(|n| n == &relative_path)
                    {
                        p.remaining_files.remove(pos);
                        p.started_at_ms = Some(now_epoch_ms());
                        return !p.remaining_files.is_empty();
                    }
                    true
                });
                st.push_log(
                    "ok",
                    &format!(
                        "文件已接收：{landed_as}（{}，完整性校验通过）",
                        format_bytes(bytes_transferred)
                    ),
                );
                st.push_toast(
                    "ok",
                    "文件已保存到收件箱",
                    &format!("{landed_as}（{}）", format_bytes(bytes_transferred)),
                    Some("share"),
                );
                st.shelf_files.insert(0, dto);
                st.shelf_files.truncate(30);
                st.push_state();
            }
            HubNotification::ControlBusy {
                target,
                holder,
                holder_label,
            } => {
                if holder == target {
                    let reason = "对方已主动断开远程控制".to_owned();
                    let msg = format!("「{holder_label}」已主动断开远程控制。");
                    st.push_log("info", &msg);
                    st.push_toast("info", "对方已断开远程控制", &msg, Some("desk"));
                    let _ = st.proxy.send_event(UiPushEvent::HostDisconnectedControl {
                        target: UiTarget::Peer(target.as_str().to_owned()),
                        reason,
                    });
                } else {
                    let is_personal_handoff = st.personal.joined();
                    let (title, msg) = if is_personal_handoff {
                        (
                            "已由同空间设备接管",
                            format!(
                                "「{holder_label}」已接管对「{target}」的控制，本机已安全释放焦点。"
                            ),
                        )
                    } else {
                        (
                            "公用电脑正在使用中",
                            format!(
                                "「{holder_label}」（{holder}）正在操作「{target}」，请稍后重试。"
                            ),
                        )
                    };
                    st.push_log("info", &msg);
                    st.push_toast("info", title, &msg, Some("desk"));
                }
                st.push_state();
            }
            HubNotification::TableDrawerApproach { edge, inside } => {
                let _ = st
                    .proxy
                    .send_event(UiPushEvent::TableDrawerApproach { edge, inside });
            }
            HubNotification::TableDrawerRequested {
                active,
                edge,
                placement,
            } => {
                let _ = st.proxy.send_event(UiPushEvent::TableDrawer {
                    active,
                    edge,
                    placement,
                });
            }
            HubNotification::TableDrawerToggleRequested { edge } => {
                let _ = st.proxy.send_event(UiPushEvent::TableDrawerToggle { edge });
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
            HubNotification::PersonalConnected { .. }
            | HubNotification::ControlLeaseChanged(_)
            | HubNotification::TableMetadata(_)
            | HubNotification::MobileFilesHosted { .. }
            | HubNotification::TableItemAdded(_)
            | HubNotification::TableItemRemoved { .. }
            | HubNotification::TableSnapshotUpdated { .. }
            | HubNotification::PeerUpdateStatus(_)
            | HubNotification::RemoteUpdateQuery { .. }
            | HubNotification::RemoteUpdateRequested { .. }
            | HubNotification::CircleInviteReceived { .. }
            | HubNotification::CircleInviteReplied { .. }
            | HubNotification::SpaceSyncReady { .. }
            | HubNotification::SpaceSyncReceived { .. }
            | HubNotification::LayoutSyncReady { .. }
            | HubNotification::DeskLayoutSyncReceived { .. } => {}
            HubNotification::BulkReceiveFailed {
                source,
                conn_gen,
                payload_id,
                error,
            } => {
                if let Some(id) = payload_id
                    && let Some(item) = st
                        .parked_shelf
                        .iter_mut()
                        .find(|p| p.matches(&source, conn_gen, id))
                {
                    "failed".clone_into(&mut item.status);
                    item.error = Some(error);
                    item.started_at_ms = None;
                    st.push_state();
                }
            }
            HubNotification::ShelfReceiveProgress {
                source,
                conn_gen,
                payload_id,
                ..
            } => {
                if let Some(item) = st
                    .parked_shelf
                    .iter_mut()
                    .find(|p| p.matches(&source, conn_gen, payload_id))
                {
                    item.started_at_ms = Some(now_epoch_ms());
                }
            }
            HubNotification::PeerNotificationReceived { from, notification } => {
                let _ = st.handle_peer_notification_received(&from, notification);
            }
            HubNotification::PeerNotificationDismissed { from, dismiss } => {
                let _ = st.handle_peer_notification_dismissed(&from, &dismiss);
            }
            HubNotification::WanP2pReady {
                full_fingerprint_hex,
                supports_handoff,
                ..
            } => {
                st.on_peer_wan_p2p_ready(&full_fingerprint_hex, supports_handoff);
            }
            HubNotification::PathUpgradeFinished { peer_id, result } => {
                st.handle_path_upgrade_finished(&peer_id, result);
            }
            HubNotification::WanP2pSignalReceived {
                from,
                full_fingerprint_hex,
                relay_udp_addr,
                supports_symmetric_v2,
                peer_observed_ip,
                symmetric_v2_secret,
                signal,
            } => {
                st.handle_wan_p2p_signal(
                    from,
                    &full_fingerprint_hex,
                    relay_udp_addr,
                    supports_symmetric_v2,
                    peer_observed_ip,
                    symmetric_v2_secret,
                    *signal,
                );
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
            HubNotification::UspStreamStarted {
                request_id,
                session_id,
                target,
                width,
                height,
                mode,
            } => {
                let ui_target =
                    target.map_or(UiTarget::Local, |id| UiTarget::Peer(id.as_str().to_owned()));
                let label = ui_target
                    .display_label(st.local_device.id.as_str())
                    .to_owned();
                let now = now_epoch_ms();
                record_usp_stream_started(
                    &mut st.usp_stream_stats,
                    label.clone(),
                    request_id,
                    session_id,
                    width,
                    height,
                    stream_mode_label(mode),
                    now,
                );
                st.push_diag_log(
                    "ok",
                    "usp",
                    &format!(
                        "USP 极速串流已建立：{label} · {width}×{height} · {} (session={session_id})",
                        stream_mode_label(mode)
                    ),
                );
                let _ = st.proxy.send_event(UiPushEvent::UspStreamStarted {
                    request_id,
                    session_id,
                    target: ui_target,
                    width,
                    height,
                    mode,
                });
            }
            HubNotification::UspStreamFrame(frame) => {
                let ui_target = frame
                    .source
                    .map_or(UiTarget::Local, |id| UiTarget::Peer(id.as_str().to_owned()));
                let label = ui_target
                    .display_label(st.local_device.id.as_str())
                    .to_owned();
                let mut telemetry = frame.telemetry;
                if !frame.rgba.is_empty() && frame.rgba_width > 0 && frame.rgba_height > 0 {
                    telemetry.presented_width = frame.rgba_width;
                    telemetry.presented_height = frame.rgba_height;
                }
                let now = now_epoch_ms();
                st.usp_stream_stats
                    .entry(label.clone())
                    .or_insert_with(|| {
                        UspStreamStatsRecord::new_starting(
                            label.clone(),
                            frame.request_id,
                            &telemetry.mode_label,
                            now,
                        )
                    })
                    .on_frame(
                        frame.request_id,
                        frame.session_id,
                        (frame.width, frame.height),
                        frame.gpu_surface.is_some(),
                        &telemetry,
                        now,
                    );
                let _ = st
                    .proxy
                    .send_event(UiPushEvent::UspStreamFrame(Box::new(UspUiFrame {
                        request_id: frame.request_id,
                        session_id: frame.session_id,
                        target: ui_target,
                        width: frame.width,
                        height: frame.height,
                        logical_width: frame.logical_width,
                        logical_height: frame.logical_height,
                        display_index: frame.display_index,
                        logical_origin_x: frame.logical_origin_x,
                        logical_origin_y: frame.logical_origin_y,
                        rgba: frame.rgba,
                        gpu_surface: frame.gpu_surface,
                        telemetry,
                    })));
            }
            HubNotification::UspStreamCursor(cur) => {
                let ui_target = cur
                    .source
                    .map_or(UiTarget::Local, |id| UiTarget::Peer(id.as_str().to_owned()));
                let shape = cur.shape.map(|s| UspUiCursorShape {
                    width: s.width,
                    height: s.height,
                    hotspot_x: s.hotspot_x,
                    hotspot_y: s.hotspot_y,
                    rgba: s.rgba,
                });
                let _ = st
                    .proxy
                    .send_event(UiPushEvent::UspStreamCursor(Box::new(UspUiCursor {
                        request_id: cur.request_id,
                        session_id: cur.session_id,
                        target: ui_target,
                        x: cur.x,
                        y: cur.y,
                        visible: cur.visible,
                        shape_id: cur.shape_id,
                        shape,
                    })));
            }
            HubNotification::HostControlStateChanged(status) => {
                if let Some(ref s) = status {
                    st.promote_metadata_sync_for_device(&s.peer_id);
                    for viewer_id in &s.all_viewer_ids {
                        st.promote_metadata_sync_for_device(viewer_id);
                    }
                }
                if st.controlled_by != status {
                    if let Some(ref s) = status {
                        st.push_log(
                            "info",
                            &format!(
                                "远程会话状态：「{}」{}",
                                s.peer_name,
                                if s.input_active {
                                    "正在远程控制此设备"
                                } else {
                                    "正在查看此屏幕"
                                }
                            ),
                        );
                    }
                    st.controlled_by = status;
                    st.push_state();
                }
            }
            HubNotification::UspStreamTelemetry {
                request_id,
                target,
                telemetry,
            } => {
                let ui_target =
                    target.map_or(UiTarget::Local, |id| UiTarget::Peer(id.as_str().to_owned()));
                let label = ui_target
                    .display_label(st.local_device.id.as_str())
                    .to_owned();
                let now = now_epoch_ms();
                if let Some(rec) = st.usp_stream_stats.get_mut(&label) {
                    rec.on_telemetry(request_id, &telemetry, now);
                }
                let _ = st.proxy.send_event(UiPushEvent::UspStreamTelemetry {
                    request_id,
                    target: ui_target,
                    telemetry: Box::new(telemetry),
                });
            }
            HubNotification::UspStreamStopped {
                request_id,
                session_id,
                target,
                reason,
                is_error,
            } => {
                if session_id == 0 {
                    st.keep_warm_deadlines.clear();
                } else {
                    st.keep_warm_deadlines.remove(&session_id);
                }
                let ui_target =
                    target.map_or(UiTarget::Local, |id| UiTarget::Peer(id.as_str().to_owned()));
                let label = ui_target
                    .display_label(st.local_device.id.as_str())
                    .to_owned();
                let display_reason = if is_error
                    && reason == unbezel_runtime::hub::USP_PATH_UPGRADED
                {
                    st.push_diag_log(
                        "info",
                        "usp",
                        &format!("USP 连接路径已升级（{label}, session={session_id}）"),
                    );
                    Some(reason.clone())
                } else if is_error {
                    let formatted = format_usp_stream_error(&reason);
                    let diag_msg = if formatted == reason {
                        format!("USP 串流中断（{label}, session={session_id}）：{formatted}")
                    } else {
                        format!(
                            "USP 串流中断（{label}, session={session_id}）：{formatted} [{reason}]"
                        )
                    };
                    st.push_diag_log("error", "usp", &diag_msg);
                    Some(formatted)
                } else {
                    st.push_diag_log(
                        "info",
                        "usp",
                        &format!("USP 串流已停止（{label}, session={session_id}）：{reason}"),
                    );
                    (reason == unbezel_runtime::hub::USP_PREWARM_SKIPPED_DISPLAY_ASLEEP)
                        .then(|| reason.clone())
                };
                if let Some(rec) = st.usp_stream_stats.get_mut(&label) {
                    rec.on_stopped(
                        request_id,
                        session_id,
                        Some(reason.clone()),
                        is_error,
                        now_epoch_ms(),
                    );
                }
                if let Some(hub) = st.hub_client.clone()
                    && let Ok(traffic) = hub.traffic_summary().await
                {
                    st.maybe_push_traffic_summary(traffic);
                }
                let _ = st.proxy.send_event(UiPushEvent::UspStreamStopped {
                    request_id,
                    session_id: (session_id > 0).then_some(session_id),
                    target: ui_target,
                    reason: display_reason,
                    is_error,
                });
            }
            HubNotification::UspStreamFinalBytes {
                request_id,
                session_id,
                target,
                rx_bytes,
                tx_bytes,
            } => {
                let ui_target =
                    target.map_or(UiTarget::Local, |id| UiTarget::Peer(id.as_str().to_owned()));
                let label = ui_target
                    .display_label(st.local_device.id.as_str())
                    .to_owned();
                if let Some(rec) = st.usp_stream_stats.get_mut(&label) {
                    rec.apply_final_bytes(request_id, session_id, rx_bytes, tx_bytes);
                }
                if let Some(hub) = st.hub_client.clone()
                    && let Ok(traffic) = hub.traffic_summary().await
                {
                    st.maybe_push_traffic_summary(traffic);
                }
            }
            HubNotification::RemoteInputFeedback {
                source,
                code,
                message,
            } => {
                st.push_log("warn", &format!("[{source}] ({code:?}) {message}"));
                st.push_toast("warn", "远端输入提醒", &message, Some("desk"));
            }
            HubNotification::Warning(w) => {
                st.push_log("warn", &w);
                st.push_toast("warn", "运行提醒", &w, None);
            }
        },
    }
}

#[allow(clippy::too_many_lines)]
fn format_remote_type_action_label(text: &str) -> String {
    format!("输入文本（{} 字符）", text.chars().count())
}

fn resolve_peer_notify_meta_from(
    connected_peers: &[HubPeerSnapshot],
    personal_devices: &[unbezel_runtime::personal::PersonalDevice],
    peer_id: &str,
) -> (String, bool) {
    if let Some(peer) = connected_peers
        .iter()
        .find(|p| p.device.id.as_str() == peer_id)
    {
        let name = if peer.device.name.trim().is_empty() {
            peer.device.id.as_str().to_owned()
        } else {
            peer.device.name.clone()
        };
        let is_mobile = crate::remote_viewer::is_phone_platform(peer.device.platform);
        return (name, is_mobile);
    }
    if let Some(member) = personal_devices.iter().find(|d| d.name == peer_id) {
        let is_mobile = crate::remote_viewer::is_phone_platform(member.platform);
        return (member.name.clone(), is_mobile);
    }
    (peer_id.to_owned(), false)
}

fn push_peer_notification_hud_to(
    config: &AppConfig,
    local_device_id: &str,
    active_focus: &str,
    proxy: &UiEventSink,
    event: NotifyHudEvent,
) -> bool {
    if !config.cross_device_notify_receive {
        return false;
    }
    if event.peer_id.trim().is_empty() {
        return false;
    }
    if local_device_id == event.peer_id {
        return false;
    }
    if active_focus == event.peer_id {
        return false;
    }
    if config.is_notify_app_muted(&event.app_id) {
        return false;
    }
    let _ = proxy.send_event(UiPushEvent::NotifyHud(Box::new(event)));
    true
}

fn notification_dismiss_to_hud_event(
    peer_id: &str,
    dismiss: &DeviceNotificationDismiss,
) -> Option<NotifyHudDismissEvent> {
    let peer = peer_id.trim();
    if peer.is_empty() {
        return None;
    }
    if let Some(nid) = dismiss
        .notification_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return Some(NotifyHudDismissEvent::ById {
            peer_id: peer.to_owned(),
            notification_id: nid.to_owned(),
        });
    }
    if let Some(aid) = dismiss
        .app_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return Some(NotifyHudDismissEvent::ByApp {
            peer_id: peer.to_owned(),
            app_id: aid.to_owned(),
        });
    }
    None
}

fn build_local_app_alert_notification(
    app_id: &str,
    app_name: &str,
    unread_count: Option<u32>,
    kind: LocalAppAlertKind,
    timestamp_ms: u64,
) -> Option<DeviceNotification> {
    let trimmed_app_id = app_id.trim();
    if trimmed_app_id.is_empty() {
        return None;
    }
    let raw_id = format!("desk-{trimmed_app_id}");
    let notification_id = truncate_utf8_bytes(&raw_id, MAX_NOTIFICATION_ID_BYTES).to_owned();
    let proto_kind = match kind {
        LocalAppAlertKind::AppBadge => NotificationKind::AppBadge,
        LocalAppAlertKind::AppAlert => NotificationKind::AppAlert,
    };
    DeviceNotification {
        notification_id,
        app_id: trimmed_app_id.to_owned(),
        app_name: app_name.to_owned(),
        unread_count,
        summary: None,
        kind: proto_kind,
        timestamp_ms,
    }
    .sanitized()
    .ok()
}

fn build_local_app_alert_dismiss(
    app_id: &str,
    timestamp_ms: u64,
) -> Option<DeviceNotificationDismiss> {
    DeviceNotificationDismiss::by_app(app_id, timestamp_ms)
        .sanitized()
        .ok()
}

fn dispatch_local_app_alert_to_hub(
    config: &AppConfig,
    hub: &DeskHubClient,
    event: LocalAppAlertEvent,
    now_ms: u64,
) -> bool {
    if !config.cross_device_notify_send {
        return false;
    }
    match event {
        LocalAppAlertEvent::Posted {
            app_id,
            app_name,
            unread_count,
            kind,
        } => {
            if config.is_notify_app_muted(&app_id) {
                return false;
            }
            let Some(notification) =
                build_local_app_alert_notification(&app_id, &app_name, unread_count, kind, now_ms)
            else {
                return false;
            };
            hub.publish_device_notification(notification, None).is_ok()
        }
        LocalAppAlertEvent::Dismissed { app_id } => {
            let Some(dismiss) = build_local_app_alert_dismiss(&app_id, now_ms) else {
                return false;
            };
            hub.dismiss_device_notification(dismiss, None).is_ok()
        }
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
    TrustStore::new(mode)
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
    tx: mpsc::UnboundedSender<InternalEvent>,
) -> Option<QuicNode> {
    let local_display = local_device.display;
    let node = match QuicNode::bind(
        SocketAddr::from((Ipv4Addr::UNSPECIFIED, port)),
        local_device,
        identity,
        trust_store,
        QuicConfig::app_listener(),
    ) {
        Ok(n) => {
            let wol_macs = unbezel_runtime::discover_local_lan_macs();
            unbezel_runtime::advertise_local_v4_tlvs(&n, &local_display, &[], &wol_macs);
            n
        }
        Err(e) => {
            let _ = tx.send(InternalEvent::ListenerStopped {
                session_gen,
                listener_gen,
                error: Some(format!("绑定本地网络端口失败: {e}")),
            });
            return None;
        }
    };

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
            if let Some(found) = connected_peers
                .iter()
                .find(|p| p.connected && p.device.id.as_str() == id)
            {
                return Ok(Some(found.device.id.clone()));
            }
            Err(format!("目标设备 `{id}` 当前未连接"))
        }
    }
}

async fn spawn_local_monitor_snapshot(st: &BackendState, monitor_index: usize, request_id: u64) {
    let Some(services) = st.daemon_state.services.read().await.clone() else {
        return;
    };
    let region = if st.local_monitors.len() > 1 {
        st.local_monitors.get(monitor_index).map(|m| ScreenRegion {
            x: m.x,
            y: m.y,
            width: m.width,
            height: m.height,
        })
    } else {
        None
    };
    let req = ScreenCaptureRequest {
        request_id,
        region,
        max_width: Some(1280),
        format: ImageFormat::Png,
    };
    let cap = Arc::clone(&services.screen_capture);
    let proxy = st.proxy.clone();
    tokio::spawn(async move {
        let Ok(Some((width, height, rgba))) = tokio::task::spawn_blocking(move || {
            let captured = cap.capture_screen(&req).ok()?;
            decode_png_to_rgba(&captured.bytes)
        })
        .await
        else {
            return;
        };
        let _ = proxy.send_event(UiPushEvent::LocalMonitorSnapshot {
            request_id,
            monitor_index,
            width,
            height,
            rgba: Arc::from(rgba),
        });
    });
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
            let _ = st
                .proxy
                .send_event(UiPushEvent::Screenshot(ScreenshotFrame {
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

fn format_usp_stream_error(reason: &str) -> String {
    if reason.contains("platform_unsupported") {
        "对端版本暂不支持 USP 极速串流，请升级对端 Unbezel 或改用单帧刷新".to_owned()
    } else if reason.contains("user_denied") {
        "对端未开启远端查看权限，请在对方「设置 → 远程访问」中允许查看画面".to_owned()
    } else if reason.contains("permission_revoked") {
        "对端已关闭远端查看权限，极速串流已自动停止".to_owned()
    } else if reason.contains("stopped_by_host") {
        "对方已主动断开远程控制".to_owned()
    } else if let Some(rest) = reason
        .split_once("secure_desktop_blocked:")
        .map(|(_, r)| r.trim())
    {
        if rest.is_empty() {
            "远端 Windows 正处于锁屏/登录安全桌面（Winlogon），请在远端「系统权限」安装或更新系统服务后重试"
                .to_owned()
        } else {
            rest.to_owned()
        }
    } else if reason.contains("DuplicateOutput")
        && (reason.contains("0x80070005") || reason.contains("-2147024891"))
    {
        "远端 Windows 正处于锁屏/登录安全桌面（Winlogon），请在远端「系统权限」安装或更新系统服务后重试"
            .to_owned()
    } else if reason.contains("missing_os_permission") {
        "目标设备缺少系统「屏幕录制」权限，请先在系统设置中授予后重试".to_owned()
    } else if reason.contains("quic_fallback_unavailable") {
        "直连 UDP 不可用，且当前会话暂未启用 QUIC 数据报兜底通道，请检查防火墙设置或改用单帧刷新"
            .to_owned()
    } else if reason.contains("udp_bind_failed") {
        "无法绑定 UDP 媒体端口，请检查系统防火墙或网络权限后重试".to_owned()
    } else if reason.contains("timed out") {
        "建立 USP 串流超时，请确认对端版本支持极速串流且局域网 UDP 未被拦截".to_owned()
    } else {
        reason.to_owned()
    }
}

fn handle_start_usp_stream(
    st: &mut BackendState,
    request_id: u64,
    target: UiTarget,
    mode: UspStreamMode,
    max_width: u32,
    display_index: u32,
    enable_audio: bool,
) {
    let clamped_width = max_width.clamp(64, 3840);
    let target_label = target.display_label(st.local_device.id.as_str()).to_owned();
    let resolved = match resolve_ui_target(&st.connected_peers, &target) {
        Ok(r) => r,
        Err(e) => {
            st.push_diag_log(
                "error",
                "usp",
                &format!("启动 {target_label} USP 串流失败: {e}"),
            );
            let _ = st.proxy.send_event(UiPushEvent::UspStreamStopped {
                request_id,
                session_id: None,
                target,
                reason: Some(e),
                is_error: true,
            });
            return;
        }
    };
    if let Some(ref peer_id) = resolved {
        st.promote_metadata_sync_for_device(peer_id.as_str());
    }
    let Some(hub) = st.hub_client.clone() else {
        let err = "桌面引擎尚未就绪，请先在「设置 → 系统权限」授予权限".to_owned();
        st.push_diag_log(
            "error",
            "usp",
            &format!("启动 {target_label} USP 串流失败: {err}"),
        );
        let _ = st.proxy.send_event(UiPushEvent::UspStreamStopped {
            request_id,
            session_id: None,
            target,
            reason: Some(err),
            is_error: true,
        });
        return;
    };
    let proxy = st.proxy.clone();
    st.usp_stream_stats.insert(
        target_label.clone(),
        UspStreamStatsRecord::new_starting(
            target_label.clone(),
            request_id,
            stream_mode_label(mode),
            now_epoch_ms(),
        ),
    );
    st.push_diag_log(
        "info",
        "usp",
        &format!(
            "正在启动 USP 极速串流：{target_label}（{} · ≤{clamped_width}px）",
            stream_mode_label(mode)
        ),
    );
    tokio::spawn(async move {
        let target_fps = unbezel_runtime::local_display_refresh_hz().clamp(60, 120);
        let req = UspStreamRequest {
            request_id,
            mode,
            max_width: clamped_width,
            target_fps,
            display_index,
            enable_audio,
        };
        if let Err(err) = hub.start_usp_stream(resolved, req).await {
            // Hub emits UspStreamStopped for rejected/negotiation/unsupported failures; send
            // fallback notice here only when the hub itself couldn't be reached or timed out.
            if err.contains("timed out") || err.contains("hub closed") || err.contains("shut down")
            {
                let _ = proxy.send_event(UiPushEvent::UspStreamStopped {
                    request_id,
                    session_id: None,
                    target,
                    reason: Some(format_usp_stream_error(&err)),
                    is_error: true,
                });
            }
        }
    });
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
    if let UiTarget::Peer(peer_id) = target {
        st.promote_metadata_sync_for_device(peer_id);
    }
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
            ..
        }) => {
            if device_id == st.local_device.id || !supports_tables || fingerprint.is_empty() {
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
                        relay_fingerprint: None,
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

#[cfg_attr(
    not(any(target_os = "macos", target_os = "windows")),
    allow(clippy::unnecessary_wraps)
)]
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

#[cfg_attr(
    not(any(target_os = "macos", target_os = "windows")),
    allow(clippy::unnecessary_wraps)
)]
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
        st.push_toast(
            "info",
            "更新任务进行中",
            "正在下载或安装更新，请稍候。",
            None,
        );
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

/// Builds tray quick-enter menu items `(device_id, display_name, is_phone)` for reachable
/// personal peers, using the human-readable device name instead of raw SHA-256 fingerprints.
pub(crate) fn build_tray_reachable_peers(
    peers: &[HubPeerSnapshot],
    allows_fingerprint: impl Fn(&str) -> bool,
) -> Vec<(String, String, bool)> {
    peers
        .iter()
        .filter(|p| (p.connected || p.reachable) && allows_fingerprint(&p.fingerprint))
        .take(6)
        .map(|p| {
            let trimmed_name = p.device.name.trim();
            let display_name = if trimmed_name.is_empty() {
                p.device.id.as_str().to_owned()
            } else {
                trimmed_name.to_owned()
            };
            (
                p.device.id.as_str().to_owned(),
                display_name,
                matches!(p.device.platform, Platform::Android | Platform::Ios),
            )
        })
        .collect()
}

fn parse_ipc_workspace_mode(mode: &str) -> Result<(WorkspaceMode, &'static str), String> {
    match mode.trim().to_ascii_lowercase().as_str() {
        "desk" => Ok((WorkspaceMode::Desk, "desk")),
        "portable" => Ok((WorkspaceMode::Portable, "portable")),
        other => Err(format!(
            "invalid workspace mode `{other}` (expected `desk` or `portable`)"
        )),
    }
}

struct ReachablePeerSyncPlan {
    removals: Vec<(String, String)>,
    upserts: Vec<(String, DeviceInfo, String)>,
}

/// Computes the exact `(removals, upserts)` diff between currently synced dormant WAN peers and
/// the desired dormant set. Every peer leaving `desired` (including peers that just became
/// connected) is returned in `removals` so `DeskHubRuntime::remove_reachable_peer` clears any
/// stale `dormant_peers` entry before a later disconnect could resurrect a ghost dormant peer.
fn plan_reachable_peer_sync(
    synced: &HashMap<String, String>,
    desired: HashMap<String, (DeviceInfo, String)>,
) -> ReachablePeerSyncPlan {
    let removals: Vec<(String, String)> = synced
        .iter()
        .filter(|(fp, _)| !desired.contains_key(*fp))
        .map(|(fp, id)| (fp.clone(), id.clone()))
        .collect();
    let upserts: Vec<(String, DeviceInfo, String)> = desired
        .into_iter()
        .filter(|(fp, (device, _))| {
            synced
                .get(fp)
                .is_none_or(|existing| existing != device.id.as_str())
        })
        .map(|(fp, (device, full_fp))| (fp, device, full_fp))
        .collect();
    ReachablePeerSyncPlan { removals, upserts }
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
        let mut p = crate::state::test_hub_peer(
            DeviceInfo::new(
                DeviceId::new(id),
                id,
                Platform::Windows,
                DeviceRole::Control,
                DisplaySpec::from_diagonal_inches(1920, 1080, 24.0, 1.0),
                DeviceCapabilities::desktop_full(),
            ),
            "AA11-BB22-CC33",
            310.0,
            0.0,
            true,
        );
        p.remote_addr = "192.168.1.20:54466".to_owned();
        p.rtt_ms = 1.5;
        p
    }

    #[test]
    fn same_file_number_from_two_sources_or_sessions_stays_distinct() {
        let task = ParkedShelfDto {
            id: 7,
            payload: PayloadId(1_000_000),
            source: "mac".into(),
            generation: 1,
            files: Vec::new(),
            remaining_files: Vec::new(),
            total_bytes: 0,
            ts_ms: 0,
            status: "pending".into(),
            error: None,
            started_at_ms: None,
        };
        assert!(task.matches(&"mac".into(), 1, task.payload));
        assert!(!task.matches(&"win".into(), 1, task.payload));
        assert!(!task.matches(&"mac".into(), 2, task.payload));
        assert!(!task.matches(&"mac".into(), 1, PayloadId(7)));
    }

    #[test]
    fn received_files_are_listed_under_the_name_they_were_saved_as() {
        let saved = Path::new("inbox").join("shared").join("photo (2).jpg");
        assert_eq!(
            landed_name("shared/photo.jpg", &saved),
            "shared/photo (2).jpg"
        );
        assert_eq!(landed_name("photo.jpg", &saved), "photo (2).jpg");
    }

    #[test]
    fn resolve_ui_target_never_confuses_peers_named_local_or_peer_with_aliases() {
        let peers = vec![
            mock_peer("first-win"),
            mock_peer("local"),
            mock_peer("peer"),
        ];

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
    fn remote_type_summary_never_embeds_user_content() {
        let text = "secret test draft";
        let label = format_remote_type_action_label(text);
        assert!(!label.contains(text));
        assert!(label.contains(&text.chars().count().to_string()));
    }

    #[test]
    fn decode_png_to_rgba_decodes_synthetic_snapshot() {
        let png = unbezel_platform::capture::generate_synthetic_png(16, 12).expect("synthetic png");
        let (w, h, rgba) = decode_png_to_rgba(&png).expect("decode rgba");
        assert_eq!((w, h), (16, 12));
        assert_eq!(rgba.len(), 16 * 12 * 4);
    }

    #[test]
    fn tray_reachable_peers_display_human_names_instead_of_sha256_fingerprints() {
        let sha_mac = "a1b2c3d4".repeat(8);
        let sha_phone = "f0e1d2c3".repeat(8);
        let mut mac_peer = crate::state::test_hub_peer(
            DeviceInfo::new(
                DeviceId::new("office-mac-id"),
                "办公 Mac Studio",
                Platform::MacOs,
                DeviceRole::Control,
                DisplaySpec::from_diagonal_inches(2560, 1440, 27.0, 2.0),
                DeviceCapabilities::desktop_full(),
            ),
            &sha_mac,
            350.0,
            0.0,
            true,
        );
        mac_peer.reachable = true;

        let mut phone_peer = crate::state::test_hub_peer(
            DeviceInfo::new(
                DeviceId::new("pixel-9-id"),
                "",
                Platform::Android,
                DeviceRole::Control,
                DisplaySpec::from_diagonal_inches(1080, 2400, 6.3, 3.0),
                DeviceCapabilities::desktop_full(),
            ),
            &sha_phone,
            -200.0,
            0.0,
            false,
        );
        phone_peer.reachable = true;

        let entries = build_tray_reachable_peers(&[mac_peer, phone_peer], |_| true);
        assert_eq!(entries.len(), 2);
        assert_eq!(
            entries[0],
            (
                "office-mac-id".to_owned(),
                "办公 Mac Studio".to_owned(),
                false
            )
        );
        assert_ne!(entries[0].1, sha_mac);
        assert_eq!(
            entries[1],
            ("pixel-9-id".to_owned(), "pixel-9-id".to_owned(), true)
        );
        assert_ne!(entries[1].1, sha_phone);
    }

    #[test]
    fn reachable_peer_sync_plan_removes_connected_peers_to_prevent_ghost_dormant_resurrection() {
        let fp = "ab".repeat(32);
        let dev = DeviceInfo::new(
            DeviceId::new("Office-Mac"),
            "Office-Mac",
            Platform::MacOs,
            DeviceRole::Control,
            DisplaySpec::from_diagonal_inches(2880, 1800, 14.2, 2.0),
            DeviceCapabilities::desktop_full(),
        );

        // 1. Initially WAN-reachable dormant peer -> upserted into hub.
        let mut synced = HashMap::new();
        let mut desired = HashMap::new();
        desired.insert(fp.clone(), (dev.clone(), fp.clone()));
        let step1 = plan_reachable_peer_sync(&synced, desired);
        assert!(step1.removals.is_empty());
        assert_eq!(step1.upserts.len(), 1);
        synced.insert(fp.clone(), "Office-Mac".to_owned());

        // 2. Peer connects (so `desired` no longer contains `fp`) -> MUST emit removal so
        //    `hub.remove_reachable_peer` clears `hub.dormant_peers` even while connected.
        let step2 = plan_reachable_peer_sync(&synced, HashMap::new());
        assert_eq!(step2.removals, vec![(fp.clone(), "Office-Mac".to_owned())]);
        assert!(step2.upserts.is_empty());
        synced.remove(&fp);

        // 3. Peer later disconnects after WAN presence already dropped -> zero ghost resurrection!
        let step3 = plan_reachable_peer_sync(&synced, HashMap::new());
        assert!(step3.removals.is_empty());
        assert!(step3.upserts.is_empty());

        // 4. If WAN presence is still active on disconnect, it cleanly re-upserts.
        let mut still_wan = HashMap::new();
        still_wan.insert(fp.clone(), (dev, fp));
        let step4 = plan_reachable_peer_sync(&synced, still_wan);
        assert!(step4.removals.is_empty());
        assert_eq!(step4.upserts.len(), 1);
    }

    #[test]
    fn ipc_workspace_mode_parser_accepts_desk_and_portable_case_insensitively() {
        assert_eq!(
            parse_ipc_workspace_mode("desk"),
            Ok((WorkspaceMode::Desk, "desk"))
        );
        assert_eq!(
            parse_ipc_workspace_mode(" Portable "),
            Ok((WorkspaceMode::Portable, "portable"))
        );
        assert!(parse_ipc_workspace_mode("invalid").is_err());
    }

    #[test]
    fn format_usp_stream_error_translates_windows_secure_desktop_access_denied() {
        let legacy = format_usp_stream_error(
            "hardware capture start failed: backend error (code=-2147024891): IDXGIOutput1::DuplicateOutput failed: 拒绝访问。 (0x80070005)",
        );
        assert!(legacy.contains("锁屏/登录安全桌面"));
        assert!(legacy.contains("系统权限"));

        let prefixed = format_usp_stream_error(
            "secure_desktop_blocked: 系统服务版本已过期，请在「系统权限」点击「更新服务」",
        );
        assert_eq!(
            prefixed,
            "系统服务版本已过期，请在「系统权限」点击「更新服务」"
        );
    }

    #[test]
    fn usp_stream_stats_tracks_gpu_cpu_switches_summary_and_ignores_stale_stops() {
        let mut rec = UspStreamStatsRecord::new_starting("qianding".to_owned(), 10, "hybrid", 1000);
        rec.on_started(10, 42, 2560, 1440, "混合智能", 1120);
        assert_eq!(rec.state, "active");
        assert_eq!(rec.session_id, Some(42));

        let mut tel = StreamTelemetrySnapshot {
            session_id: 42,
            fps: 60.0,
            bitrate_kbps: 12_400,
            rtt_us: 13_000,
            loss_pct: 0.0,
            gpu_zero_copy: true,
            gpu_cas_active: true,
            codec_label: "HEVC".to_owned(),
            rx_bytes: 1_500_000,
            tx_bytes: 32_000,
            ..StreamTelemetrySnapshot::default()
        };
        rec.on_frame(10, 42, (2560, 1440), true, &tel, 1200);
        rec.on_frame(10, 42, (2560, 1440), true, &tel, 1216);
        assert_eq!(rec.gpu_frames, 2);
        assert_eq!(rec.cpu_frames, 0);
        assert_eq!(rec.gpu_cpu_switches, 0);
        assert_eq!(rec.rx_bytes, 1_500_000);
        assert_eq!(rec.tx_bytes, 32_000);

        // One GPU->CPU transition and back counts 2 switches and preserves min/max bounds.
        tel.fps = 55.0;
        tel.bitrate_kbps = 16_800;
        tel.loss_pct = 0.25;
        tel.rtt_us = 18_500;
        tel.rx_bytes = 4_200_000;
        tel.tx_bytes = 64_000;
        rec.on_frame(10, 42, (2560, 1440), false, &tel, 1250);
        rec.on_frame(10, 42, (2560, 1440), true, &tel, 1266);
        assert_eq!(rec.gpu_frames, 3);
        assert_eq!(rec.cpu_frames, 1);
        assert_eq!(rec.gpu_cpu_switches, 2);
        assert_eq!(rec.min_fps, Some(55.0));
        assert_eq!(rec.max_fps, Some(60.0));
        assert_eq!(rec.min_bitrate_kbps, Some(12_400));
        assert_eq!(rec.max_bitrate_kbps, Some(16_800));
        assert_eq!(rec.rx_bytes, 4_200_000);
        assert_eq!(rec.tx_bytes, 64_000);
        assert!((rec.max_loss_pct - 0.25).abs() < 1e-6);
        assert_eq!(rec.max_rtt_us, 18_500);

        // Delayed stop from an older session/request MUST NOT overwrite the active stream.
        rec.on_stopped(9, 41, Some("old".to_owned()), true, 1300);
        assert_eq!(rec.state, "active");

        rec.on_stopped(
            10,
            42,
            Some(unbezel_runtime::hub::USP_PATH_UPGRADED.into()),
            true,
            1350,
        );
        rec.on_frame(10, 42, (2560, 1440), true, &tel, 1360);
        assert_eq!(rec.state, "reconnecting");
        rec.on_stopped(10, 42, Some("user_denied".into()), true, 1370);
        assert_eq!(rec.failure_code, Some("permission_denied"));
        // Late cleanup or start notifications must not erase a terminal failure.
        rec.on_stopped(10, 42, Some("ctl stream stop".to_owned()), false, 1500);
        rec.on_started(10, 42, 2560, 1440, "hybrid", 1501);
        assert_eq!(rec.state, "error");
        assert_eq!(rec.elapsed_ms, 370);

        // Post-shutdown final bytes for the matching session update stopped records monotonically,
        // while mismatched session/request IDs are ignored.
        rec.apply_final_bytes(10, 99, 99_000_000, 99_000);
        assert_eq!(rec.rx_bytes, 4_200_000);
        rec.apply_final_bytes(10, 42, 5_100_000, 72_000);
        assert_eq!(rec.state, "error");
        assert_eq!(rec.rx_bytes, 5_100_000);
        assert_eq!(rec.tx_bytes, 72_000);
        assert_eq!(rec.telemetry.as_ref().unwrap().rx_bytes, 5_100_000);
        assert_eq!(rec.telemetry.as_ref().unwrap().tx_bytes, 72_000);
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn usp_stream_stats_isolates_consecutive_hub_prewarms_and_rejects_mismatched_telemetry() {
        let mut stats: BTreeMap<String, UspStreamStatsRecord> = BTreeMap::new();
        let peer = "win-prewarm".to_owned();

        // 1. First hub-initiated prewarm (no prior UI record insertion).
        let req1 = unbezel_runtime::hub::allocate_usp_prewarm_request_id();
        record_usp_stream_started(
            &mut stats,
            peer.clone(),
            req1,
            101,
            1920,
            1080,
            "hybrid",
            1000,
        );
        let rec1 = stats.get_mut(&peer).expect("prewarm 1 record");
        assert_eq!(rec1.request_id, req1);
        assert_eq!(rec1.session_id, Some(101));
        assert_eq!(rec1.state, "active");

        let tel1 = StreamTelemetrySnapshot {
            session_id: 101,
            fps: 60.0,
            bitrate_kbps: 8_000,
            rx_bytes: 500_000,
            tx_bytes: 12_000,
            ..StreamTelemetrySnapshot::default()
        };
        rec1.on_telemetry(req1, &tel1, 1200);
        // Mismatched request_id or session_id telemetry MUST be ignored.
        rec1.on_telemetry(
            req1 + 1,
            &StreamTelemetrySnapshot {
                session_id: 102,
                rx_bytes: 9_999_999,
                tx_bytes: 999_999,
                ..StreamTelemetrySnapshot::default()
            },
            1250,
        );
        assert_eq!(rec1.rx_bytes, 500_000);
        assert_eq!(rec1.tx_bytes, 12_000);

        rec1.on_stopped(req1, 101, Some("retreat".to_owned()), false, 1500);
        rec1.apply_final_bytes(req1, 101, 620_000, 14_000);
        assert_eq!(rec1.state, "stopped");
        assert_eq!(rec1.rx_bytes, 620_000);
        assert_eq!(rec1.tx_bytes, 14_000);

        // 2. Second consecutive hub-initiated prewarm on the SAME peer MUST reset cleanly to a
        //    fresh record rather than sticking to prewarm 1 or mixing counters.
        let req2 = unbezel_runtime::hub::allocate_usp_prewarm_request_id();
        assert!(req2 > req1);
        record_usp_stream_started(
            &mut stats,
            peer.clone(),
            req2,
            102,
            2560,
            1440,
            "hybrid",
            2000,
        );
        let rec2 = stats.get_mut(&peer).expect("prewarm 2 record");
        assert_eq!(rec2.request_id, req2);
        assert_eq!(rec2.session_id, Some(102));
        assert_eq!(rec2.state, "active");
        assert_eq!(rec2.rx_bytes, 0);
        assert_eq!(rec2.tx_bytes, 0);

        // Delayed notifications from prewarm 1 MUST NOT alter prewarm 2.
        rec2.on_telemetry(req1, &tel1, 2050);
        rec2.on_stopped(req1, 101, Some("late".to_owned()), true, 2060);
        rec2.apply_final_bytes(req1, 101, 999_999, 99_999);
        assert_eq!(rec2.state, "active");
        assert_eq!(rec2.rx_bytes, 0);

        let tel2 = StreamTelemetrySnapshot {
            session_id: 102,
            fps: 58.0,
            bitrate_kbps: 10_000,
            rx_bytes: 210_000,
            tx_bytes: 6_000,
            ..StreamTelemetrySnapshot::default()
        };
        rec2.on_telemetry(req2, &tel2, 2200);
        assert_eq!(rec2.rx_bytes, 210_000);
        assert_eq!(rec2.tx_bytes, 6_000);

        rec2.on_stopped(req2, 102, Some("retreat".to_owned()), false, 2400);
        // Post-stop periodic telemetry MUST NOT mutate the stopped record.
        rec2.on_telemetry(
            req2,
            &StreamTelemetrySnapshot {
                session_id: 102,
                rx_bytes: 300_000,
                tx_bytes: 8_000,
                ..StreamTelemetrySnapshot::default()
            },
            2450,
        );
        assert_eq!(rec2.rx_bytes, 210_000);
        // Exact post-shutdown final bytes for prewarm 2 MUST be accepted.
        rec2.apply_final_bytes(req2, 102, 285_000, 7_500);
        assert_eq!(rec2.rx_bytes, 285_000);
        assert_eq!(rec2.tx_bytes, 7_500);

        // Late start from older prewarm 1 MUST NOT clobber prewarm 2.
        record_usp_stream_started(
            &mut stats,
            peer.clone(),
            req1,
            101,
            1920,
            1080,
            "hybrid",
            2500,
        );
        let rec_after = stats.get(&peer).unwrap();
        assert_eq!(rec_after.request_id, req2);
        assert_eq!(rec_after.session_id, Some(102));
        assert_eq!(rec_after.rx_bytes, 285_000);
    }

    #[test]
    fn resolve_ipc_stream_target_handles_local_single_peer_and_ambiguous_peers() {
        let one = vec![mock_peer("qianding")];
        assert_eq!(
            resolve_ipc_stream_target(&one, "小丁", "local"),
            Ok((UiTarget::Local, "小丁".to_owned()))
        );
        assert_eq!(
            resolve_ipc_stream_target(&one, "小丁", "peer"),
            Ok((UiTarget::Peer("qianding".to_owned()), "qianding".to_owned()))
        );
        assert_eq!(
            resolve_ipc_stream_target(&one, "小丁", "qianding"),
            Ok((UiTarget::Peer("qianding".to_owned()), "qianding".to_owned()))
        );
        assert!(resolve_ipc_stream_target(&one, "小丁", "missing").is_err());

        let two = vec![mock_peer("qianding"), mock_peer("macMini")];
        let ambig = resolve_ipc_stream_target(&two, "小丁", "peer").unwrap_err();
        assert!(ambig.contains("target_ambiguous"), "got: {ambig}");
    }

    #[test]
    fn peer_notification_hub_routing_resolves_meta_suppresses_and_maps_dismissals() {
        let (proxy, rx) = UiEventSink::new();
        let mut cfg = AppConfig::default();
        cfg.mute_notify_app("com.noisy.app");

        let mut phone = mock_peer("pixel-9");
        phone.device.name = "Pixel 9".to_owned();
        phone.device.platform = Platform::Android;
        let desktop = mock_peer("studio-win");
        let peers = vec![phone, desktop];

        let (phone_name, phone_mobile) = resolve_peer_notify_meta_from(&peers, &[], "pixel-9");
        assert_eq!(phone_name, "Pixel 9");
        assert!(phone_mobile);

        let (desk_name, desk_mobile) = resolve_peer_notify_meta_from(&peers, &[], "studio-win");
        assert_eq!(desk_name, "studio-win");
        assert!(!desk_mobile);

        let mk = |peer_id: &str, app_id: &str| NotifyHudEvent {
            notification_id: "n-1".to_owned(),
            peer_id: peer_id.to_owned(),
            peer_name: peer_id.to_owned(),
            peer_is_mobile: peer_id == "pixel-9",
            app_id: app_id.to_owned(),
            app_name: "WeChat".to_owned(),
            summary: None,
            unread_count: Some(2),
        };

        // Allowed notification reaches UI sink.
        assert!(push_peer_notification_hud_to(
            &cfg,
            "local-mac",
            "local-mac",
            &proxy,
            mk("pixel-9", "com.tencent.mm")
        ));
        assert!(matches!(
            rx.try_recv(),
            Ok(UiPushEvent::NotifyHud(ev)) if ev.peer_id == "pixel-9" && ev.unread_count == Some(2)
        ));

        // Suppressed when muted, focused on sender, local self, or receive disabled.
        assert!(!push_peer_notification_hud_to(
            &cfg,
            "local-mac",
            "local-mac",
            &proxy,
            mk("pixel-9", "COM.NOISY.APP")
        ));
        assert!(!push_peer_notification_hud_to(
            &cfg,
            "local-mac",
            "pixel-9",
            &proxy,
            mk("pixel-9", "com.tencent.mm")
        ));
        assert!(!push_peer_notification_hud_to(
            &cfg,
            "local-mac",
            "local-mac",
            &proxy,
            mk("local-mac", "com.tencent.mm")
        ));
        cfg.cross_device_notify_receive = false;
        assert!(!push_peer_notification_hud_to(
            &cfg,
            "local-mac",
            "local-mac",
            &proxy,
            mk("pixel-9", "com.tencent.mm")
        ));
        assert!(rx.try_recv().is_err());

        // Dismiss mapping prefers ById when notification_id is set and falls back to ByApp.
        let by_id =
            DeviceNotificationDismiss::by_id("and-123", Some("com.tencent.mm".to_owned()), 42);
        assert_eq!(
            notification_dismiss_to_hud_event("pixel-9", &by_id),
            Some(NotifyHudDismissEvent::ById {
                peer_id: "pixel-9".to_owned(),
                notification_id: "and-123".to_owned(),
            })
        );
        let by_app = DeviceNotificationDismiss::by_app("wechat.exe", 43);
        assert_eq!(
            notification_dismiss_to_hud_event("studio-win", &by_app),
            Some(NotifyHudDismissEvent::ByApp {
                peer_id: "studio-win".to_owned(),
                app_id: "wechat.exe".to_owned(),
            })
        );
    }

    #[test]
    fn local_app_alert_payload_builder_bounds_ids_strips_summary_and_maps_kind() {
        let long_app_id = format!("com.example.{}", "a".repeat(200));
        let built = build_local_app_alert_notification(
            &long_app_id,
            "微信",
            Some(4),
            LocalAppAlertKind::AppBadge,
            1_700_000_000_000,
        )
        .expect("valid sanitized notification");
        assert!(built.notification_id.starts_with("desk-"));
        assert!(built.notification_id.len() <= MAX_NOTIFICATION_ID_BYTES);
        assert_eq!(built.summary, None);
        assert_eq!(built.unread_count, Some(4));
        assert_eq!(built.kind, NotificationKind::AppBadge);

        let win_alert = build_local_app_alert_notification(
            "slack.exe",
            "Slack",
            None,
            LocalAppAlertKind::AppAlert,
            1_700_000_000_001,
        )
        .expect("valid windows alert");
        assert_eq!(win_alert.notification_id, "desk-slack.exe");
        assert_eq!(win_alert.kind, NotificationKind::AppAlert);
        assert_eq!(win_alert.summary, None);
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn local_app_alert_dispatch_and_hub_e2e_delivery_respect_opt_in_and_mute() {
        use unbezel_platform::MockPlatform;
        use unbezel_proto::DeviceMode;

        let dir_a = tempfile::tempdir().expect("tempdir a");
        let dir_b = tempfile::tempdir().expect("tempdir b");

        let make_dev = |id: &str, name: &str, platform: Platform| {
            DeviceInfo::new(
                DeviceId::new(id),
                name,
                platform,
                DeviceRole::Control,
                DisplaySpec::from_diagonal_inches(1920, 1080, 15.6, 1.0),
                DeviceCapabilities::desktop_full(),
            )
        };
        let dev_a = make_dev("sender-mac", "Sender Mac", Platform::MacOs);
        let dev_b = make_dev("receiver-win", "Receiver Win", Platform::Windows);

        let bind = |dev: &DeviceInfo| {
            let id = NodeIdentity::generate(dev.id.as_str()).expect("id");
            QuicNode::bind(
                SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
                dev.clone(),
                id,
                TrustStore::allow_pairing_tofu(),
                QuicConfig::default(),
            )
            .expect("bind")
        };
        let node_a = bind(&dev_a);
        let node_b = bind(&dev_b);

        let spawn = |dev: DeviceInfo, dir: &Path| {
            let (_mock, bundle) = MockPlatform::create();
            let (services, rx) = split_platform_bundle(bundle).expect("split");
            let mut cfg = HubConfig::new(Edge::Right, dir.to_path_buf());
            cfg.poll_local_clipboard = false;
            cfg.device_mode = DeviceMode::Personal;
            DeskHubRuntime::spawn(dev, services, rx, cfg).expect("spawn hub")
        };
        let hub_a = spawn(dev_a.clone(), dir_a.path());
        let mut hub_b = spawn(dev_b.clone(), dir_b.path());
        let client_a = hub_a.client();
        let client_b = hub_b.client();

        let (sa, sb) = tokio::join!(
            node_a.connect(node_b.local_addr().unwrap()),
            node_b.accept()
        );
        let (sa, sb) = (sa.expect("connect"), sb.expect("accept").expect("session"));
        client_a
            .send(HubCommand::AddPeer {
                session: sa,
                preferred_edge: Some(Edge::Right),
                origin_mm: None,
            })
            .expect("add peer b");
        client_b
            .send(HubCommand::AddPeer {
                session: sb,
                preferred_edge: Some(Edge::Left),
                origin_mm: None,
            })
            .expect("add peer a");

        // Wait for capability probe negotiation between the two hubs.
        timeout(Duration::from_secs(5), async {
            loop {
                let probe = DeviceNotificationDismiss::by_id("probe-notify-cap", None, 1);
                if let Ok(sent) = client_a
                    .dismiss_device_notification_checked(probe, Some(dev_b.id.clone()))
                    .await
                    && !sent.is_empty()
                {
                    break;
                }
                time::sleep(Duration::from_millis(25)).await;
            }
        })
        .await
        .expect("notify capability probe ready");

        // 1. Strict opt-in off (`send == false`): neither Posted nor Dismissed publishes.
        let mut cfg = AppConfig::default();
        assert!(!cfg.cross_device_notify_send);
        assert!(!dispatch_local_app_alert_to_hub(
            &cfg,
            &client_a,
            LocalAppAlertEvent::Posted {
                app_id: "com.tencent.xinWeChat".to_owned(),
                app_name: "微信".to_owned(),
                unread_count: Some(3),
                kind: LocalAppAlertKind::AppBadge,
            },
            100,
        ));

        // 2. Opt-in enabled + muted app: muted Posted is skipped; unmuted Posted & Dismissed flow
        //    through Hub -> PeerNotificationReceived / PeerNotificationDismissed -> UI sink!
        cfg.cross_device_notify_send = true;
        cfg.mute_notify_app("com.muted.app");
        assert!(!dispatch_local_app_alert_to_hub(
            &cfg,
            &client_a,
            LocalAppAlertEvent::Posted {
                app_id: "COM.MUTED.APP".to_owned(),
                app_name: "Muted".to_owned(),
                unread_count: Some(1),
                kind: LocalAppAlertKind::AppBadge,
            },
            101,
        ));

        assert!(dispatch_local_app_alert_to_hub(
            &cfg,
            &client_a,
            LocalAppAlertEvent::Posted {
                app_id: "com.tencent.xinWeChat".to_owned(),
                app_name: "微信".to_owned(),
                unread_count: Some(5),
                kind: LocalAppAlertKind::AppBadge,
            },
            102,
        ));
        let received = timeout(Duration::from_secs(5), async {
            loop {
                if let Some(HubNotification::PeerNotificationReceived { from, notification }) =
                    hub_b.notifications.recv().await
                {
                    return (from, notification);
                }
            }
        })
        .await
        .expect("peer B receives posted notification");
        assert_eq!(received.0, dev_a.id);
        assert_eq!(received.1.notification_id, "desk-com.tencent.xinWeChat");
        assert_eq!(received.1.app_id, "com.tencent.xinWeChat");
        assert_eq!(received.1.app_name, "微信");
        assert_eq!(received.1.unread_count, Some(5));
        assert_eq!(received.1.summary, None);
        assert_eq!(received.1.kind, NotificationKind::AppBadge);

        // Route received HubNotification into receiver's UI sink via the exact backend helper.
        let (proxy_b, ui_rx_b) = UiEventSink::new();
        let recv_cfg = AppConfig::default();
        assert!(push_peer_notification_hud_to(
            &recv_cfg,
            dev_b.id.as_str(),
            dev_b.id.as_str(),
            &proxy_b,
            NotifyHudEvent {
                notification_id: received.1.notification_id,
                peer_id: received.0.as_str().to_owned(),
                peer_name: "Sender Mac".to_owned(),
                peer_is_mobile: false,
                app_id: received.1.app_id,
                app_name: received.1.app_name,
                summary: received.1.summary,
                unread_count: received.1.unread_count,
            },
        ));
        assert!(matches!(
            ui_rx_b.try_recv(),
            Ok(UiPushEvent::NotifyHud(ev))
                if ev.peer_id == "sender-mac"
                    && ev.app_id == "com.tencent.xinWeChat"
                    && ev.unread_count == Some(5)
                    && ev.summary.is_none()
        ));

        // 3. Local Dismissed flows over Hub -> PeerNotificationDismissed -> NotifyHudDismiss::ByApp.
        assert!(dispatch_local_app_alert_to_hub(
            &cfg,
            &client_a,
            LocalAppAlertEvent::Dismissed {
                app_id: "com.tencent.xinWeChat".to_owned(),
            },
            103,
        ));
        let dismissed = timeout(Duration::from_secs(5), async {
            loop {
                if let Some(HubNotification::PeerNotificationDismissed { from, dismiss }) =
                    hub_b.notifications.recv().await
                    && dismiss.app_id.as_deref() == Some("com.tencent.xinWeChat")
                {
                    return (from, dismiss);
                }
            }
        })
        .await
        .expect("peer B receives app dismissal");
        assert_eq!(dismissed.0, dev_a.id);
        assert_eq!(
            notification_dismiss_to_hud_event(dismissed.0.as_str(), &dismissed.1),
            Some(NotifyHudDismissEvent::ByApp {
                peer_id: "sender-mac".to_owned(),
                app_id: "com.tencent.xinWeChat".to_owned(),
            })
        );

        let _ = client_a.send(HubCommand::Shutdown);
        let _ = client_b.send(HubCommand::Shutdown);
    }
}
