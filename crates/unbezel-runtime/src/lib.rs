//! Live M2+M3 Desk Space runtime uniting `unbezel-core`, `unbezel-transport`, and `unbezel-platform`.
//!
//! Coordinates bidirectional KVM input, stuck-key safety, lazy clipboard offers/fetches,
//! BLAKE3-verified Spatial Shelf & bidirectional file transfers, remote Shell/SSH execution,
//! fine-grained capability policies, caller revocation, and activity auditing.

#![forbid(unsafe_code)]

pub mod agent_exec;
pub mod audit;
pub mod clipboard_pull;
mod control_writer;
pub mod crash;
pub mod diag_bundle;
mod drawer_gesture;
pub mod hub;
mod inspect;
pub mod ipc;
pub mod log_store;
pub mod mobile_link;
pub mod mobile_space;
pub mod personal;
pub mod session;
pub mod shell;
pub mod ssh;
mod table_drop;
mod tasks;
const MOBILE_PROBE: &str = "\0unbezel/mobile-table/1";
const META_PROBE: &str = "\0unbezel/table-metadata/1";
pub use table_drop::{DropReply, FilePasteProgress, StagedTableFiles, TableMeter};
pub mod telemetry;
pub mod usp_stream;
#[cfg(feature = "verify-stream")]
pub mod verify_stream;
pub mod wan_relay;
pub mod watchdog;

pub use agent_exec::execute_agent_action;
pub use audit::{AuditAndCallerState, CallerRecord};
pub use crash::{
    CrashReport, MAX_CRASH_BREADCRUMBS, MAX_STORED_CRASH_REPORTS, build_crash_report,
    default_crash_dir, install_panic_hook, load_recent_crash_reports,
    load_recent_crash_reports_from, record_crash_breadcrumb, redact_crash_text,
    snapshot_crash_breadcrumbs, write_crash_report_to_dir,
};
pub use diag_bundle::{
    DiagnosticBundleInput, DiagnosticBundleReport, PeerBundleSection, analyze_bundle_hints,
    build_diagnostic_zip_bytes, build_diagnostic_zip_bytes_with_crashes, collect_net_doctor_json,
    default_diag_bundle_filename, default_diag_export_dir, write_diagnostic_bundle,
};
pub use hub::{
    DEFAULT_DESKTOP_AUTO_CLIPBOARD_MAX_BYTES, DEFAULT_MOBILE_AUTO_CLIPBOARD_MAX_BYTES,
    DEFAULT_RELAY_AUTO_CLIPBOARD_MAX_BYTES, DeskHubClient, DeskHubHandle, DeskHubRuntime,
    DrawerPlacement, HostControlStatus, HubCommand, HubConfig, HubEvent, HubNotification,
    HubPeerSnapshot, HubSnapshot, MAX_INLINE_CLIPBOARD_BYTES, USP_PREWARM_REQUEST_ID,
    wol::{advertise_local_v4_tlvs, discover_local_lan_macs, send_wol_magic_packet},
};
pub use ipc::{
    AppIpcRequest, ControlEndpointInfo, DaemonControlState, IpcCommand, IpcServerGuard,
    call_daemon, call_daemon_as, default_control_path, start_ipc_server,
};
pub use log_store::{MAX_RING_LOG_ENTRIES, UnbezelLogStore, default_log_file_path};
pub use session::{
    LiveControlClient, LivePeerHandle, LivePeerRuntime, PlatformServices, RuntimeCommand,
    RuntimeConfig, RuntimeNotification, split_platform_bundle,
};
pub use shell::{
    build_local_capability_report, build_local_capability_report_with_shell, commit_staged_file,
    current_execution_account,
    execute_local_command, validate_authorized_path,
};
pub use ssh::{
    SshHostEntry, default_ssh_config_path, list_ssh_hosts, parse_ssh_config, run_ssh_command,
    ssh_pull_file, ssh_push_file, strip_ssh_prefix,
};
pub use telemetry::{
    ALWAYS_ON_INPUT_GAP_US, ANOMALY_COOLDOWN_MS, ANOMALY_POST_WINDOW_MS, ANOMALY_PRE_WINDOW_MS,
    DEFAULT_FLIGHT_RING_CAPACITY, DiagnosticsSnapshot, FlightEvent, FlightEventKind,
    FlightRecorder, MAX_INPUT_TRACE_SAMPLES, MAX_P2P_DIAG_ATTEMPTS, MAX_TRACE_ANOMALY_SNAPSHOTS,
    MAX_TRACE_SAMPLES, MAX_USP_TRAFFIC_PEERS, NatProfileSnapshot, P2pAttemptOutcome,
    P2pAttemptRecord, P2pDiagnosticsSummary, P2pStrategyCounts, PeerRttStats, PeerUspTrafficStats,
    RuntimeTrafficSnapshot, StreamTraceRecorder, TelemetryCounters, TraceAnomalySnapshot,
    TraceAnomalySummary, TraceEventKind, TraceSample, TraceStatus, USP_HISTORY_RING_CAPACITY,
    UspDiagnosticsRegistry, UspSecondSample, UspStartupTiming, UspStreamDiagnostics,
    UspTrafficBucket, UspTrafficSummary,
};
pub use unbezel_core::{
    Alignment, CrossingMode, EdgeApproachClearDiag, EdgeApproachClearReason, ExtractedOtp,
    MonitorEdgeKind, MonitorSlideEntry, PeerAvailability, PlacedDevice, SEAM_EPSILON_MM,
    SpaceLayout, WorkspaceMode, classify_monitor_edge, default_alignment_for_edge, extract_sms_otp,
    find_adjacent_monitor, monitor_edge_has_adjacent, monitor_edge_to_desktop_px,
    screens_can_cross, select_entry_monitor_index,
};
pub use unbezel_proto::{
    DEVICE_NOTIFY_CAP_PROBE, DeviceNotification, DeviceNotificationDismiss, DisplayProfileAck,
    DisplayProfileRequest, NotificationKind, NotificationValidationError, PrivacyCurtainConfig,
    PrivacyCurtainState, WakeDisplay, WakeDisplayResult,
};
#[cfg(target_os = "macos")]
pub use unbezel_stream_hw::MacVideoLayerHost;
pub use unbezel_stream_hw::{
    CpuFrameSurface, FrameSurface, HwResult, HybridOverlayInput, NativeSurfaceHandle,
    NativeVideoSurfaceCapabilities, NativeVideoSurfaceHost, PixelFormat, local_display_refresh_hz,
};
pub use unbezel_stream_transport::{
    RelayServerConfig, RelayServerStats, StunResponder, UdpRelayServer, discover_reflexive_addr,
    punch_udp_hole,
};
pub use unbezel_transport::{
    CandidateOrigin, NatMappingBehavior, NatProfile, P2pBundleTelemetry, P2pCandidate,
    P2pDiscoveryOptions, P2pPathBundle, P2pPunchOptions, P2pV2Secret, PathQualitySample,
    PathSwitchDecision, PathSwitchPolicy, PortMapProtocol, PortMappingLease, PunchRole,
    PunchStrategy, PunchedPath, TransportPathKind,
};
pub use usp_stream::{
    RgbaScaleScratch, StreamTelemetrySnapshot, UspCaptureMode, UspCursorShapeRgba, UspCursorUpdate,
    UspDecodedFrame, UspStreamMode, UspStreamRequest, UspViewerPresentation,
    allocate_usp_viewer_presentation_owner, clear_usp_viewer_presentation_for_owner,
    clear_usp_viewer_presentation_for_session, derive_usp_exporter_secret,
    resolve_viewer_scale_target, scale_rgba_opaque_into, set_usp_prefer_gpu_surface,
    set_usp_viewer_presentation_for_owner, set_usp_viewer_presentation_for_session,
    set_usp_viewer_target_px, stream_mode_label, usp_viewer_presentation,
    usp_viewer_presentation_for_session, usp_viewer_target_px,
};
pub use wan_relay::{
    WanPeerReachability, WanPeerStatus, WanRelayClient, WanRelayConfig, WanRelayConnectionState,
    WanRelayEvent, WanRelayHandle, WanRelaySecret, WanRelaySnapshot, WanRelayStatus,
    apply_relay_uri, build_relay_endpoint, build_relay_endpoint_for_probe, format_relay_error,
    format_relay_uri, parse_relay_uri, redact_relay_secret, relay_node_quic_config,
};

pub use watchdog::{
    DEFAULT_HOOK_STALL_THRESHOLD_MS, DEFAULT_UI_STALL_THRESHOLD_MS, MainThreadWatchdog,
    WatchdogCounters, WatchdogFrameGuard, record_hook_stall_ms, record_ui_stall_ms,
    watchdog_counters_snapshot,
};
