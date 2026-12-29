//! Live M2+M3 Desk Space runtime uniting `unbezel-core`, `unbezel-transport`, and `unbezel-platform`.
//!
//! Coordinates bidirectional KVM input, stuck-key safety, lazy clipboard offers/fetches,
//! BLAKE3-verified Spatial Shelf & bidirectional file transfers, remote Shell/SSH execution,
//! fine-grained capability policies, caller revocation, and activity auditing.

#![forbid(unsafe_code)]

pub mod agent_exec;
pub mod audit;
mod control_writer;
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
pub use table_drop::{DropReply, StagedTableFiles, TableMeter};
pub mod telemetry;
pub mod usp_stream;
pub mod wan_relay;

pub use agent_exec::execute_agent_action;
pub use audit::{AuditAndCallerState, CallerRecord};
pub use diag_bundle::{
    DiagnosticBundleInput, DiagnosticBundleReport, PeerBundleSection, analyze_bundle_hints,
    build_diagnostic_zip_bytes, collect_net_doctor_json, default_diag_bundle_filename,
    default_diag_export_dir, write_diagnostic_bundle,
};
pub use hub::{
    DEFAULT_DESKTOP_AUTO_CLIPBOARD_MAX_BYTES, DEFAULT_MOBILE_AUTO_CLIPBOARD_MAX_BYTES,
    DeskHubClient, DeskHubHandle, DeskHubRuntime, DrawerPlacement, HostControlStatus, HubCommand,
    HubConfig, HubEvent, HubNotification, HubPeerSnapshot, HubSnapshot,
    MAX_INLINE_CLIPBOARD_BYTES, USP_PREWARM_REQUEST_ID,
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
    DEFAULT_FLIGHT_RING_CAPACITY, DiagnosticsSnapshot, FlightEvent, FlightEventKind,
    FlightRecorder, PeerRttStats, StreamTraceRecorder, TelemetryCounters, TraceEventKind,
    TraceSample, TraceStatus, USP_HISTORY_RING_CAPACITY, UspDiagnosticsRegistry, UspSecondSample,
    UspStartupTiming, UspStreamDiagnostics,
};
pub use usp_stream::{
    StreamTelemetrySnapshot, UspCaptureMode, UspCursorShapeRgba, UspCursorUpdate, UspDecodedFrame,
    UspStreamMode, UspStreamRequest, derive_usp_exporter_secret, stream_mode_label,
};
pub use wan_relay::{
    WanPeerReachability, WanPeerStatus, WanRelayClient, WanRelayConfig, WanRelayConnectionState,
    WanRelayEvent, WanRelayHandle, WanRelaySecret, WanRelaySnapshot, WanRelayStatus,
    apply_relay_uri, build_relay_endpoint, build_relay_endpoint_for_probe, format_relay_error,
    format_relay_uri, parse_relay_uri, redact_relay_secret, relay_node_quic_config,
};
pub use unbezel_stream_transport::{
    RelayServerConfig, RelayServerStats, StunResponder, UdpRelayServer, discover_reflexive_addr,
    punch_udp_hole,
};
pub use unbezel_core::{
    Alignment, CrossingMode, ExtractedOtp, PeerAvailability, SEAM_EPSILON_MM, WorkspaceMode,
    default_alignment_for_edge, extract_sms_otp, find_adjacent_monitor, monitor_edge_to_desktop_px,
    screens_can_cross, select_entry_monitor_index,
};
pub use unbezel_proto::{
    DisplayProfileAck, DisplayProfileRequest, EdgePortalSlot, PortalLayoutSync,
    PrivacyCurtainConfig, PrivacyCurtainState, WakeDisplay, WakeDisplayResult,
};
