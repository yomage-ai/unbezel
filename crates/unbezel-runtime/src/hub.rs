//! Multi-peer live Desk Space hub runtime supporting simultaneous connections across
//! Windows, macOS, Linux, and Android with live 2D millimeter layout updates.

mod file_clipboard;
mod file_drag;
mod heartbeat;
pub(crate) use heartbeat::IDLE_TIMEOUT_MS;
mod mobile;
mod notify;
mod path_upgrade;
mod screens;
mod table_metadata;
pub mod wol;
mod workspace;

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    path::PathBuf,
    sync::{
        Arc, OnceLock,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use serde::{Deserialize, Serialize};
use tokio::{
    sync::{mpsc, oneshot, watch},
    task::JoinHandle,
    time::{self, MissedTickBehavior},
};
use unbezel_core::{
    Alignment, CrossingMode, DeskEngine, EngineConfig, EngineEffect, EngineInput, LockRank,
    OrderedMutex, PeerAvailability, PlacedDevice, SpaceLayout, WorkspaceMode,
    default_alignment_for_edge,
};
use unbezel_platform::{
    ClipboardBackend, DisplayProfileGuard, EdgeCatcher, InputCapture, InputInjector, PlatformError,
    PlatformEvent, PrivacyCurtainGuard, ScreenCapture,
};
use unbezel_proto::{
    AgentAction, AgentActionResponse, AgentStateSnapshot, ButtonState, CapturedScreen,
    CircleInviteOffer, CircleInviteReply, CommandOutcome, ControlCapabilities, ControlLeaseInfo,
    ControlMessage, DatagramFrame, DenialReason, DeskLayoutSync, DeviceCapabilityReport, DeviceId,
    DeviceInfo, DeviceMode, DeviceNotification, DeviceNotificationDismiss, DeviceRole,
    DeviceUpdateStatus, DisplayProfileAck, DisplaySpec, Edge, FileEntry, FileOpResponse,
    FileReadRequest, FileWritePrepareRequest, FocusState, InlineClipboard, KeyCode, KeyState,
    MAX_INPUT_TEXT_BYTES, MODIFIER_ALT_LEFT, MODIFIER_ALT_RIGHT, MODIFIER_CONTROL_LEFT,
    MODIFIER_CONTROL_RIGHT, MODIFIER_META_LEFT, MODIFIER_META_RIGHT, MODIFIER_SHIFT_LEFT,
    MODIFIER_SHIFT_RIGHT, MouseButton, OverwritePolicy, PayloadId, PayloadKind, PayloadOffer,
    PeerAccessPolicy, PeerRelation, PermissionPolicy, Platform, PrivacyCurtainConfig,
    PrivacyCurtainState, RemoteCommandRequest, RemoteCommandResult, RemoteDiagnosticsResponse,
    RemoteDisplayInfo, RemoteInputErrorCode, ScreenCaptureRequest, SharedTableItem,
    SharedTableKind, ShelfItem, SpaceSyncMessage, TLV_TAG_DISPLAY_METADATA, TLV_TAG_WOL_MAC_ADDRS,
    UiTreeRequest, UiTreeResponse, UnbezelLogEntry, UpdateTriggerRequest, WakeDisplayResult,
    WakeOnLanRequest, WakeOnLanResult, WanP2pSignal, decode_display_metadata_tlv,
    decode_wol_macs_tlv, is_modifier_in_mask, is_valid_wol_mac,
};
use unbezel_stream_transport::{USP_HEADER_LEN, USP_VERSION};
use unbezel_transport::{
    ConnectionPath, PeerFingerprint, PeerSession, ReceivedBulkPayload, RelayControlEndpoint,
};

use crate::{
    agent_exec::execute_agent_action,
    control_writer::{
        ENTRY_WARP_CAP_PROBE, EntryWarpTracker, MOUSE_BUTTON_AT_CAP_PROBE, PeerControlTx,
        WarpDecision, can_coalesce_rx_delta, can_coalesce_rx_scroll,
        coalesce_platform_event_with_count, spawn_peer_control_writer,
    },
    drawer_gesture::DrawerGesture,
    log_store::UnbezelLogStore,
    session::PlatformServices,
    shell::{
        build_local_capability_report_with_shell, commit_staged_file, evaluate_file_write_prepare,
        spawn_commit_incoming_file_push, spawn_serve_file_read, spawn_serve_remote_command,
    },
    table_drop::{DropReply, TableDrops},
    telemetry::{
        ActivePeerRttInput, DiagnosticsSnapshot, FlightEventKind, FlightRecorder, P2pAttemptRecord,
        RuntimeTrafficSnapshot, TraceAnomalySnapshot, TraceEventKind, TraceSample, TraceStatus,
    },
    usp_stream::{
        IncomingOfferParams, PHONE_DRAWER_DEFAULT_MAX_LONG_EDGE, PeerQuicMediaInbox,
        PreboundUbr3Relay, PreparedRemoteOffer, RelayOffers, RelaySetup, RemoteOfferParams,
        StartedLocalStream, StreamTelemetrySnapshot, USP_RELAY_QUIC_FALLBACK_PREFIX, UdpBindPolicy,
        UspCaptureMode, UspCursorUpdate, UspDecodedFrame, UspStreamManager, UspStreamMode,
        UspStreamRequest, WAN_RELAY_DEFAULT_MAX_WIDTH, announce_quic_fallback,
        build_peer_quic_fallback, build_peer_quic_fallback_sender,
        offer_bytes_is_speculative_prewarm, prepare_ubr3_media_socket,
    },
};

/// Stop notification emitted when the same paired peer replaces a lower-ranked path.
pub const USP_PATH_UPGRADED: &str = "peer disconnected: upgraded connection path";
/// Re-exported non-fatal rejection/stop reason emitted when a speculative prewarm hits an asleep host.
pub use crate::usp_stream::USP_PREWARM_SKIPPED_DISPLAY_ASLEEP;

const PATH_UPGRADE_CLOSE: &str = "upgraded connection path";
/// Both devices dialled at once, and the other connection was kept.
const GLARE_CLOSE: &str = "glare loser";
const INFERIOR_PATH_CLOSE: &str = "inferior path glare loser";
const REPLACED_CLOSE: &str = "replaced by newer connection";
/// Reasons for closing a connection that another one to the same peer has already replaced.
const SUPERSEDED: [&str; 4] = [
    PATH_UPGRADE_CLOSE,
    GLARE_CLOSE,
    INFERIOR_PATH_CLOSE,
    REPLACED_CLOSE,
];
const PATH_UPGRADE_GRACE: Duration = Duration::from_millis(500);

const PENDING_RPC_TTL: Duration = Duration::from_secs(20);
const PENDING_FILE_TTL: Duration = Duration::from_secs(120);
/// Time window during which opposite-direction simultaneous connects are treated as glare.
const GLARE_WINDOW: Duration = Duration::from_secs(3);
/// Minimum interval between `ControlBusy` notices sent to a blocked peer.
const CONTROL_BUSY_THROTTLE: Duration = Duration::from_millis(500);
/// Grace window after the local host explicitly disconnects a remote controller
/// (`DisconnectRemoteController` or `Esc×3`) during which in-flight remote input
/// frames (`PointerWarp` / `PointerDelta` / `Scroll` / `FocusEnter` / `Key` / `MouseButton`)
/// from that peer are dropped so they cannot re-acquire control during RTT.
const HOST_DISCONNECT_INPUT_COOLDOWN: Duration = Duration::from_millis(1_800);
/// Periodic sweep interval for expiring Shared Coffee Table items.
const TABLE_SWEEP_INTERVAL: Duration = Duration::from_secs(5);
/// Periodic interval for logging concise Unbezel-only input performance summaries.
const PERF_SUMMARY_INTERVAL: Duration = Duration::from_secs(5);
/// Grace period before tearing down a pre-warmed USP stream after `EdgeApproach` drops to `0.0`,
/// preventing rapid session thrashing when the cursor micro-jitters 1px off the screen edge.
const RELAY_ACTIVE_HEARTBEAT_MIN_MS: u64 = 8_000;
const RELAY_ACTIVE_HEARTBEAT_MAX_MS: u64 = 15_000;

fn relayed_active_heartbeat_timeout_ms(rtt: Duration) -> u64 {
    let rtt_ms = u64::try_from(rtt.as_millis()).unwrap_or(u64::MAX);
    rtt_ms
        .saturating_mul(8)
        .clamp(RELAY_ACTIVE_HEARTBEAT_MIN_MS, RELAY_ACTIVE_HEARTBEAT_MAX_MS)
}

const USP_PREWARM_RETREAT_GRACE: Duration = Duration::from_millis(600);
/// Minimum interval between UIPI-blocked notifications emitted to the UI.
const UIPI_NOTIFY_THROTTLE: Duration = Duration::from_secs(15);
/// Maximum consecutive incoming `PointerDelta` datagrams folded into one `move_delta` call.
const MAX_COALESCED_RX_DELTAS: usize = 64;
/// Backward-compatible v3 capability probe (old v3 peers ignore unknown `TableSyncRequest` circle IDs).
const TASK_PROBE: &str = "__unbezel_cap_tasks_v1__";
const DIAG_CAP_PROBE: &str = "__unbezel_cap_diag_v1__";
/// Backward-compatible v3 capability probe indicating support for `ControlMessage::SpaceSync`.
const SPACE_SYNC_CAP_PROBE: &str = "__unbezel_cap_space_v1__";
/// Backward-compatible v3 capability probe indicating support for `ControlMessage::DeskLayoutSync`.
const LAYOUT_SYNC_CAP_PROBE: &str = "__unbezel_cap_layout_v1__";
/// Peers without this capability would drop the connection on `ScreenActive`.
const SCREEN_STATE_CAP_PROBE: &str = "__unbezel_cap_screen_v1__";
/// Legacy sentinel USP `request_id` in the hub pre-warm high-bit namespace (`bit 63 == 1`).
///
/// Live hub-initiated pre-warm and slide-in streams allocate unique monotonic IDs via
/// [`allocate_usp_prewarm_request_id`] in `(USP_PREWARM_REQUEST_ID_BIT + 1)..u64::MAX` so
/// delayed stop notifications from an earlier pre-warm attempt can never clear a newer attempt
/// while it is still `Starting` (`session_id == None`).
pub const USP_PREWARM_REQUEST_ID: u64 = u64::MAX;

/// High-bit tag reserving `[1 << 63 ..= u64::MAX]` for hub-initiated pre-warm/slide USP requests
/// (strictly disjoint from monotonic UI-initiated request IDs `1..` and wildcard `0`).
const USP_PREWARM_REQUEST_ID_BIT: u64 = 1u64 << 63;

static NEXT_USP_PREWARM_REQUEST_ID: AtomicU64 = AtomicU64::new(USP_PREWARM_REQUEST_ID_BIT | 1);
static LATEST_HUB_PREWARM_REQUEST_IDS: OnceLock<OrderedMutex<HashMap<String, (u64, u32)>>> =
    OnceLock::new();

fn latest_hub_prewarm_request_ids() -> &'static OrderedMutex<HashMap<String, (u64, u32)>> {
    LATEST_HUB_PREWARM_REQUEST_IDS.get_or_init(|| {
        OrderedMutex::new(
            HashMap::new(),
            LockRank::LEAF,
            "hub_latest_usp_prewarm_request_ids",
        )
    })
}

/// Returns `true` when `request_id` belongs to the hub-initiated pre-warm/slide namespace.
#[must_use]
pub const fn is_usp_prewarm_request_id(request_id: u64) -> bool {
    (request_id & USP_PREWARM_REQUEST_ID_BIT) != 0
}

/// Returns the next monotonic pre-warm request ID that will be allocated without consuming it.
#[must_use]
pub fn peek_next_usp_prewarm_request_id() -> u64 {
    NEXT_USP_PREWARM_REQUEST_ID.load(Ordering::Acquire)
}

/// Allocates a globally unique, strictly monotonic request ID in the hub pre-warm namespace
/// (never returning `0` or the legacy sentinel [`USP_PREWARM_REQUEST_ID`]).
#[must_use]
pub fn allocate_usp_prewarm_request_id() -> u64 {
    loop {
        let cur = NEXT_USP_PREWARM_REQUEST_ID.load(Ordering::Acquire);
        let next = if cur >= USP_PREWARM_REQUEST_ID - 1 {
            USP_PREWARM_REQUEST_ID_BIT | 1
        } else {
            cur + 1
        };
        if NEXT_USP_PREWARM_REQUEST_ID
            .compare_exchange_weak(cur, next, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
        {
            return cur;
        }
    }
}

/// Atomically allocates a monotonic hub pre-warm `request_id` and publishes
/// `(request_id, display_index)` for `peer_id` under the map lock so no concurrent UI reader can
/// observe an allocated ID before it is recorded (or compute a higher `min_req_id` via `peek`).
#[must_use]
fn allocate_and_record_usp_prewarm_request(peer_id: &str, display_index: u32) -> u64 {
    if let Ok(mut map) = latest_hub_prewarm_request_ids().lock() {
        let request_id = allocate_usp_prewarm_request_id();
        if !peer_id.is_empty() {
            if map.len() >= 64 && !map.contains_key(peer_id) {
                map.clear();
            }
            map.insert(peer_id.to_owned(), (request_id, display_index));
        }
        request_id
    } else {
        allocate_usp_prewarm_request_id()
    }
}

/// Records the latest hub-allocated pre-warm `(request_id, display_index)` for `peer_id` so UI
/// slide attachments bind to both the exact attempt ID and the pre-warmed remote monitor index,
/// avoiding spurious restarts or `last_finished_hub_prewarm_request_id` poisoning on multi-monitor
/// peers.
pub fn record_usp_prewarm_request(peer_id: &str, request_id: u64, display_index: u32) {
    if peer_id.is_empty() || !is_usp_prewarm_request_id(request_id) {
        return;
    }
    if let Ok(mut map) = latest_hub_prewarm_request_ids().lock() {
        if map.len() >= 64 && !map.contains_key(peer_id) {
            map.clear();
        }
        map.insert(peer_id.to_owned(), (request_id, display_index));
    }
}

/// Records the latest hub-allocated pre-warm `request_id` for `peer_id` (display `0`).
pub fn record_usp_prewarm_request_id(peer_id: &str, request_id: u64) {
    record_usp_prewarm_request(peer_id, request_id, 0);
}

/// Returns the latest hub-allocated pre-warm `(request_id, display_index)` recorded for `peer_id`,
/// if any.
#[must_use]
pub fn latest_usp_prewarm_request_for_peer(peer_id: &str) -> Option<(u64, u32)> {
    latest_hub_prewarm_request_ids()
        .lock()
        .ok()
        .and_then(|map| map.get(peer_id).copied())
}

/// Returns the latest hub-allocated pre-warm `request_id` recorded for `peer_id`, if any.
#[must_use]
pub fn latest_usp_prewarm_request_id_for_peer(peer_id: &str) -> Option<u64> {
    latest_usp_prewarm_request_for_peer(peer_id).map(|(request_id, _)| request_id)
}

/// Peers without this capability would drop the connection on `StreamOffer` / `StreamAccept`.
const USP_STREAM_CAP_PROBE: &str = "__unbezel_cap_usp_v1__";
/// Bounded grace window waiting for an in-flight `USP_STREAM_CAP_PROBE` on a freshly connected
/// peer before rejecting `StartUspStream` with `platform_unsupported`.
const USP_CAP_PROBE_WAIT_TIMEOUT: Duration = Duration::from_millis(2_000);
const WAN_P2P_CAP_PROBE: &str = "__unbezel_cap_wan_p2p_v1__";
/// Backward-compatible v3 capability probe indicating support for `ControlMessage::ClipboardInline`.
pub(crate) const CLIPBOARD_INLINE_CAP_PROBE: &str = "__unbezel_cap_clip_inline_v1__";
/// Backward-compatible v3 application-level acknowledgment prefix correlated to `InlineClipboard.id`
/// (`"<prefix><offer_id>:<0|1>"`).
pub(crate) const CLIPBOARD_INLINE_ACK_PREFIX: &str = "__unbezel_ack_clip_inline_v1__:";
/// Default byte ceiling for seamless desktop auto-materialization of remote clipboard payloads (8 MiB).
pub const DEFAULT_DESKTOP_AUTO_CLIPBOARD_MAX_BYTES: u64 = 8 * 1024 * 1024;
/// Byte ceiling for automatic background clipboard materialization when a peer is currently
/// routed through a bandwidth-limited WAN relay (256 KiB covers text/code/OTP while keeping
/// multi-megabyte screenshots lazy/on-demand; direct LAN and P2P `DirectWan` keep the full 8 MiB).
pub const DEFAULT_RELAY_AUTO_CLIPBOARD_MAX_BYTES: u64 = 256 * 1024;
/// Default byte ceiling for seamless mobile auto-materialization of remote text clipboards (256 KiB).
pub const DEFAULT_MOBILE_AUTO_CLIPBOARD_MAX_BYTES: u64 = 256 * 1024;
/// Strict wire-size budget for 1-RTT inline clipboard pushes on the control lane.
pub const MAX_INLINE_CLIPBOARD_BYTES: usize = 4096;
/// Prefix used transiently while awaiting a newly connected peer's capability advertisement.
const DIAG_NEGOTIATING_PREFIX: &str = "diagnostics_negotiating:";
/// Bounded grace window after connection before concluding a peer is legacy v3 without diagnostics.
const DIAG_NEGOTIATION_GRACE: Duration = Duration::from_millis(500);
/// Strict wire-size budget for `DiagnosticsResponse` (well below the 1 MiB control frame limit).
const MAX_DIAG_RESPONSE_BYTES: usize = 256 * 1024;
/// Safety bounds for recursive directory staging on the Shared Coffee Table.
const MAX_TABLE_FILES: usize = 2_000;
const MAX_TABLE_DEPTH: usize = 16;

/// Serializable snapshot of a connected or WAN-reachable peer and its 2D workspace placement.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HubPeerSnapshot {
    #[serde(default)]
    pub native_file_drag: bool,
    #[serde(default)]
    pub generation: u64,
    #[serde(default)]
    pub layout_conflict: bool,
    /// The peer's screen is off, so the pointer cannot enter it without waking.
    #[serde(default)]
    pub screen_off: bool,
    #[serde(default)]
    pub monitors: Vec<unbezel_proto::MonitorRect>,
    pub device: DeviceInfo,
    pub fingerprint: String,
    /// Active Personal Space admission record ID for this member (used to pin offline/dormant
    /// layout edits to the exact member identity across removal/re-admission).
    #[serde(default)]
    pub admission: Option<String>,
    pub origin_x_mm: f32,
    pub origin_y_mm: f32,
    pub rtt_ms: f64,
    pub remote_addr: String,
    pub connected: bool,
    #[serde(default)]
    pub connection_path: ConnectionPath,
    /// `true` when this peer is reachable on demand (e.g. WAN relay/P2P presence) even while
    /// `connected == false`.
    #[serde(default)]
    pub reachable: bool,
    /// Effective availability (`online`, `dormant`, `asleep_wakeable`, or `offline`).
    #[serde(
        default = "workspace::default_peer_availability",
        with = "workspace::peer_availability_serde"
    )]
    pub availability: PeerAvailability,
    /// Effective crossing mode under the active `WorkspaceMode` (`physical` or `slide_screen`).
    #[serde(default, with = "workspace::crossing_mode_serde")]
    pub crossing_mode: CrossingMode,
    /// Saved per-peer crossing mode ignoring `WorkspaceMode::Portable` and temporary overrides.
    #[serde(default, with = "workspace::crossing_mode_serde")]
    pub configured_crossing_mode: CrossingMode,
    /// `true` when this peer supports `CrossingMode::Physical` (adjacent desktop screen crossing).
    #[serde(default)]
    pub physical_capable: bool,
    /// `true` when an active `SlideScreen` session on this peer can be demoted in-place back to
    /// `Physical` ("放回原屏").
    #[serde(default)]
    pub can_demote_to_physical: bool,
    /// Effective seam edge from the local host to this peer (direct or bridged).
    #[serde(default)]
    pub seam_edge: Option<Edge>,
    /// `true` when `seam_edge` is currently established through chain offline bridge-collapse.
    #[serde(default)]
    pub is_bridged: bool,
    /// Complete per-display geometry and label metadata (populated from v4 TLV or synthesized
    /// from `device.display` + `monitors`).
    #[serde(default)]
    pub displays: Vec<RemoteDisplayInfo>,
    /// `true` when this peer supports lease-governed `ControlMessage::InputText`.
    #[serde(default)]
    pub supports_input_text: bool,
    /// `true` when this peer supports same-Personal-Space Wake-on-LAN proxy requests.
    #[serde(default)]
    pub supports_wake_on_lan: bool,
    /// Hardware LAN MAC addresses advertised by this peer via `TLV_TAG_WOL_MAC_ADDRS`.
    #[serde(default)]
    pub wol_mac_addrs: Vec<[u8; 6]>,
}

impl HubPeerSnapshot {
    /// Returns `true` when this peer is connected through a WAN relay circuit.
    pub fn via_relay(&self) -> bool {
        self.connection_path.is_relay()
    }
}

/// Complete live workspace snapshot of [`DeskHubRuntime`] for UI, CLI, and mobile consumers.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HubSnapshot {
    #[serde(default, with = "workspace::workspace_mode_serde")]
    pub workspace_mode: WorkspaceMode,
    #[serde(default)]
    pub slide_override_modifier: Option<KeyCode>,
    #[serde(default)]
    pub slide_override_active: bool,
    #[serde(default)]
    pub allow_privacy_curtain: bool,
    #[serde(default)]
    pub lock_on_remote_disconnect: bool,
    #[serde(default)]
    pub local_privacy_curtain: PrivacyCurtainState,
    pub active_focus: DeviceId,
    #[serde(default)]
    pub active_slide: Option<(DeviceId, Edge)>,
    #[serde(default)]
    pub active_slides: BTreeMap<usize, (DeviceId, Edge)>,
    #[serde(default)]
    pub slide_stacks: BTreeMap<usize, Vec<DeviceId>>,
    #[serde(default)]
    pub peers: Vec<HubPeerSnapshot>,
}

/// Summary of a remote peer actively streaming or controlling this host device.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostControlStatus {
    pub peer_id: String,
    pub peer_name: String,
    pub streaming: bool,
    pub input_active: bool,
    pub audio_streaming: bool,
    /// All peer IDs currently viewing or controlling this host (sorted & deduplicated) so
    /// multi-viewer sessions always promote and protect every active viewer from idle sleep.
    #[serde(default)]
    pub all_viewer_ids: Vec<String>,
}

/// Configuration for [`DeskHubRuntime`].
#[derive(Debug, Clone)]
pub struct HubConfig {
    pub personal_space: Option<crate::personal::PersonalSpace>,
    pub default_edge: Edge,
    pub inbox_dir: PathBuf,
    pub poll_local_clipboard: bool,
    pub file_clipboard: bool,
    /// Automatically materialize incoming `Personal` clipboard offers up to this byte limit (`0` = manual/lazy only).
    pub auto_materialize_clipboard_max_bytes: u64,
    pub allow_agent: bool,
    /// Explicit override decoupling Personal Space remote desktop viewing/adaptive-display from
    /// automation `allow_agent`. When `None` (legacy default), follows `allow_agent &&
    /// permission_policy.screenshot`.
    pub allow_remote_access: Option<bool>,
    pub permission_policy: PermissionPolicy,
    pub local_fingerprint: String,
    pub device_mode: DeviceMode,
    pub owner_label: String,
    pub circle_ids: Vec<String>,
    pub circle_names: HashMap<String,String>,
    /// Effective automatic drawer edge supplied by the desktop's current table catalog.
    /// Independent of legacy circle IDs, which are only for the old transfer protocol.
    pub table_drawer_edge: Option<Edge>,
    pub control_lease_idle_timeout: Duration,
    pub heartbeat_interval: Duration,
    pub engine_config: EngineConfig,
    /// Optional shared Unbezel-only diagnostic log store (defaults to in-memory-only for tests).
    pub log_store: Option<Arc<UnbezelLogStore>>,
    /// Screen frame acquisition strategy for USP live streaming sender sessions.
    pub usp_capture_mode: UspCaptureMode,
    /// Optional RFC 5389 STUN server address for cross-WAN NAT reflexive endpoint discovery.
    pub wan_stun_server: Option<std::net::SocketAddr>,
    /// Optional zero-trust E2E-encrypted UDP relay (`UBRL`) for cross-WAN symmetric NAT fallback.
    pub wan_relay_server: Option<std::net::SocketAddr>,
    /// Optional production `unbezel-relay node` TLS 1.3 control plane endpoint for
    /// authenticated `"media"` (`UBR3`) USP streaming circuits.
    pub wan_relay_control: Option<RelayControlEndpoint>,
    /// Host-level spatial operating mode (`Desk` vs `Portable`).
    pub workspace_mode: WorkspaceMode,
    /// Whether remote controllers are allowed to activate the physical display privacy curtain.
    pub allow_privacy_curtain: bool,
    /// Whether this host automatically locks its OS session when a remote controller disconnects.
    pub lock_on_remote_disconnect: bool,
}

impl HubConfig {
    pub fn new(default_edge: Edge, inbox_dir: PathBuf) -> Self {
        let mut engine_config = EngineConfig {
            heartbeat_timeout_ms: 3_000,
            ..EngineConfig::default()
        };
        // Default live desktop crossing to seamless (0ms dwell), matching native multi-monitor feel
        // while keeping reentry cooldown (180ms) and fullscreen edge lock active.
        engine_config.resistance.dwell_ms = 0;
        Self {
            personal_space: None,
            default_edge,
            inbox_dir,
            poll_local_clipboard: true,
            file_clipboard: true,
            auto_materialize_clipboard_max_bytes: 0,
            allow_agent: true,
            allow_remote_access: None,
            permission_policy: PermissionPolicy::from_allow_agent(true),
            local_fingerprint: String::new(),
            device_mode: DeviceMode::Personal,
            owner_label: "我".to_owned(),
            circle_ids: Vec::new(),
            circle_names: HashMap::new(),
            table_drawer_edge: None,
            control_lease_idle_timeout: Duration::from_secs(10),
            heartbeat_interval: Duration::from_millis(100),
            engine_config,
            log_store: None,
            usp_capture_mode: UspCaptureMode::Native,
            wan_stun_server: None,
            wan_relay_server: None,
            wan_relay_control: None,
            workspace_mode: WorkspaceMode::Desk,
            allow_privacy_curtain: false,
            lock_on_remote_disconnect: false,
        }
    }
}

/// Commands controlling a live multi-peer [`DeskHubRuntime`].
#[derive(Debug)]
pub enum HubCommand {
    /// Drop a queued action if its target has reconnected or been replaced.
    IfCurrent {
        device: DeviceId,
        generation: u64,
        command: Box<HubCommand>,
    },
    /// Drop a queued layout edit for a dormant/offline Personal Space member if it has connected,
    /// been removed, or been replaced by a different fingerprint or admission.
    IfCurrentUnconnected {
        device: DeviceId,
        fingerprint: String,
        admission: String,
        command: Box<HubCommand>,
    },
    PasteOffer {
        source: DeviceId,
        id: PayloadId,
    },
    AddPeer {
        session: PeerSession,
        preferred_edge: Option<Edge>,
        origin_mm: Option<(f32, f32)>,
    },
    RemovePeer {
        device_id: DeviceId,
    },
    UpdateDevicePosition {
        device_id: DeviceId,
        origin_x_mm: f32,
        origin_y_mm: f32,
    },
    PlacePeerRelative {
        device_id: DeviceId,
        edge: Edge,
        alignment: Alignment,
    },
    SetDefaultEdge {
        edge: Edge,
    },
    SetInboxDir {
        path: PathBuf,
    },
    SetAllowAgent {
        allow: bool,
    },
    SetPermissionPolicy {
        policy: PermissionPolicy,
    },
    SetPeerPolicy {
        device_id: DeviceId,
        policy: PeerAccessPolicy,
    },
    SetCircleNames(HashMap<String,String>),
    SetLocalProfile {
        mode: DeviceMode,
        owner_label: String,
        circle_ids: Vec<String>,
    },
    ReleaseControlLease,
    PublishTableFiles {
        circle_id: String,
        paths: Vec<PathBuf>,
        note: Option<String>,
        ttl_ms: Option<u64>,
        reply: oneshot::Sender<Result<(SharedTableItem, Vec<PathBuf>), String>>,
    },
    PublishTableText {
        circle_id: String,
        text: String,
        note: Option<String>,
        ttl_ms: Option<u64>,
        reply: oneshot::Sender<Result<SharedTableItem, String>>,
    },
    RestoreLocalTableItem {
        item: SharedTableItem,
        files: Vec<(String, PathBuf)>,
    },
    RemoveTableItem {
        circle_id: String,
        payload_id: PayloadId,
    },
    TakeTableItem {
        circle_id: String,
        payload_id: PayloadId,
        from: DeviceId,
    },
    TableMetadata(unbezel_proto::TableMetadata),
    TrackTableTransfer { from: DeviceId, id: PayloadId, meter: Arc<crate::TableMeter> },
    StageTableItem {
        item: Box<SharedTableItem>,
        reply: DropReply,
    },
    RequestTableSync {
        circle_id: String,
    },
    SendCircleInvite {
        target: DeviceId,
        offer: CircleInviteOffer,
    },
    SendCircleInviteReply {
        target: DeviceId,
        reply: CircleInviteReply,
    },
    /// Sends a space attestation and (for `Personal` peers) private space/circle sync bundle.
    SendSpaceSync {
        target: DeviceId,
        payload: Box<SpaceSyncMessage>,
    },
    /// Sends a synchronized physical screen layout snapshot to a `Personal` peer.
    SendDeskLayoutSync {
        target: DeviceId,
        payload: Box<DeskLayoutSync>,
    },
    SetEdgeDwellMs {
        dwell_ms: u64,
    },
    SetPeerCrossingMode {
        device_id: DeviceId,
        mode: CrossingMode,
    },
    SetTableDrawerEdge {
        edge: Option<Edge>,
    },
    FocusDevice {
        target: DeviceId,
    },
    FocusLocal,
    EmergencyEscape,
    PublishLocalClipboardNow,
    /// Publishes local clipboard only if its current native/bridge sequence still matches `sequence`
    /// (prevents a delayed ordinary mobile publish from rebroadcasting a newer OTP or remote write).
    PublishLocalClipboardIfSequence {
        sequence: u64,
    },
    SetFileClipboard {
        enabled: bool,
    },
    /// Live-updates the byte ceiling for seamless personal clipboard auto-materialization (`0` = manual only).
    SetAutoMaterializeClipboard {
        max_bytes: u64,
    },
    /// Writes a local sensitive text payload (e.g. re-copying an OTP from the floating HUD)
    /// while updating echo-suppression state so it is never rebroadcast as an ordinary offer.
    WriteLocalSensitiveClipboard {
        text: String,
        clear_pending_offer: Option<PayloadId>,
    },
    /// Publishes short text (such as an SMS OTP) with 1-RTT inline delivery to capable personal peers,
    /// falling back to a standard clipboard offer for older peers.
    PublishInlineClipboard {
        text: String,
        sensitive: bool,
        label: Option<String>,
        /// Optional exact `(device_id, conn_gen, full_fingerprint_hex)` recipients captured when
        /// the caller accepted the OTP; excludes replacement connections and newly joined peers.
        targets: Option<Vec<(DeviceId, u64, String)>>,
        /// Optional deadline after which a queued request is dropped instead of delivered.
        expires_at: Option<Instant>,
        /// Optional reply receiving full hex fingerprints of peers that acknowledged receipt
        /// on the ordered control stream within the bounded ack window.
        ack_reply: Option<oneshot::Sender<Vec<String>>>,
    },
    DragEdge {
        target: DeviceId,
        edge: Edge,
    },
    DropOnViewer {
        target: DeviceId,
        paths: Vec<PathBuf>,
        x_px: f32,
        y_px: f32,
    },
    DragOutOfViewer {
        target: DeviceId,
    },
    RequestRemoteClipboardPaste {
        mime_type: String,
    },
    /// Pulls a snapshot of a remote personal peer's current clipboard (image or text) with
    /// optional BLAKE3 digest deduplication so unchanged clipboards transfer zero payload bytes.
    PullRemoteClipboard {
        target: DeviceId,
        prefer: crate::clipboard_pull::ClipboardPullPreference,
        known_digest: Option<String>,
        max_bytes: u64,
        reply: oneshot::Sender<Result<crate::clipboard_pull::ClipboardPullResult, String>>,
    },
    DropFilesToEdge {
        edge: Edge,
        paths: Vec<PathBuf>,
    },
    SendFilesToPeer {
        target: DeviceId,
        edge: Edge,
        paths: Vec<PathBuf>,
        reply: oneshot::Sender<Result<usize, String>>,
    },
    TakeShelfItem {
        payload_id: PayloadId,
        from: Option<DeviceId>,
    },
    ListPeers {
        reply: oneshot::Sender<Vec<HubPeerSnapshot>>,
    },
    GetLocalState {
        reply: oneshot::Sender<AgentStateSnapshot>,
    },
    GetRemoteState {
        target: DeviceId,
        reply: oneshot::Sender<Result<AgentStateSnapshot, String>>,
    },
    CaptureLocalScreen {
        request: ScreenCaptureRequest,
        reply: oneshot::Sender<Result<CapturedScreen, String>>,
    },
    CaptureRemoteScreen {
        target: DeviceId,
        request: ScreenCaptureRequest,
        reply: oneshot::Sender<Result<CapturedScreen, String>>,
    },
    ExecuteLocalAgentAction {
        action: AgentAction,
        reply: oneshot::Sender<AgentActionResponse>,
    },
    ExecuteRemoteAgentAction {
        target: DeviceId,
        action: AgentAction,
        reply: oneshot::Sender<Result<AgentActionResponse, String>>,
    },
    DumpLocalUiTree {
        request: UiTreeRequest,
        reply: oneshot::Sender<Result<UiTreeResponse, String>>,
    },
    DumpRemoteUiTree {
        target: DeviceId,
        request: UiTreeRequest,
        reply: oneshot::Sender<Result<UiTreeResponse, String>>,
    },
    GetLocalCapabilities {
        reply: oneshot::Sender<DeviceCapabilityReport>,
    },
    GetRemoteCapabilities {
        target: DeviceId,
        reply: oneshot::Sender<Result<DeviceCapabilityReport, String>>,
    },
    TaskEndpoint {
        target: DeviceId,
        reply: oneshot::Sender<Result<String, String>>,
    },
    TaskRpc {
        target: DeviceId,
        fingerprint: String,
        caller: String,
        action: Box<unbezel_proto::ops::TaskAction>,
        reply: oneshot::Sender<Result<String, String>>,
    },
    ExecRemoteCommand {
        target: DeviceId,
        request: RemoteCommandRequest,
        reply: oneshot::Sender<Result<RemoteCommandResult, String>>,
    },
    CancelRemoteCommand {
        target: DeviceId,
        request_id: u64,
    },
    PushFile {
        target: DeviceId,
        local_path: PathBuf,
        remote_path: String,
        overwrite: OverwritePolicy,
        reply: oneshot::Sender<Result<FileOpResponse, String>>,
    },
    PullFile {
        target: DeviceId,
        remote_path: String,
        local_path: PathBuf,
        overwrite: OverwritePolicy,
        reply: oneshot::Sender<Result<FileOpResponse, String>>,
    },
    UpdateLocalDisplay(DisplaySpec),
    UpdateDesktop(unbezel_platform::DesktopGeometry),
    /// The local screen turned on or off.
    SetScreenActive(bool),
    BroadcastUpdateStatus(DeviceUpdateStatus),
    SendUpdateStatus {
        target: DeviceId,
        status: DeviceUpdateStatus,
    },
    QueryPeerUpdateStatus {
        target: Option<DeviceId>,
    },
    TriggerRemoteUpdate {
        target: DeviceId,
        request: UpdateTriggerRequest,
    },
    GetDiagnostics {
        reply: oneshot::Sender<DiagnosticsSnapshot>,
    },
    GetLocalLogs {
        limit: usize,
        reply: oneshot::Sender<Vec<UnbezelLogEntry>>,
    },
    GetRemoteDiagnostics {
        target: DeviceId,
        include_logs: bool,
        log_limit: u32,
        reply: oneshot::Sender<Result<RemoteDiagnosticsResponse, String>>,
    },
    StartTrace {
        duration_secs: u64,
        reply: oneshot::Sender<TraceStatus>,
    },
    StopTrace {
        reply: oneshot::Sender<TraceStatus>,
    },
    GetTraceStatus {
        reply: oneshot::Sender<TraceStatus>,
    },
    GetTrafficSummary {
        reply: oneshot::Sender<RuntimeTrafficSnapshot>,
    },
    GetTraceSamples {
        reply: oneshot::Sender<(TraceStatus, Vec<TraceSample>)>,
    },
    GetTraceBundle {
        reply: oneshot::Sender<(TraceStatus, Vec<TraceSample>, Vec<TraceAnomalySnapshot>)>,
    },
    MarkTraceAnomaly {
        reason: String,
        reply: oneshot::Sender<TraceStatus>,
    },
    /// Records a UI-side edge-preheat glow lifecycle event (e.g. forced reopen or non-entry close)
    /// into `FlightRecorder`, `UnbezelLogStore`, and active `StreamTraceRecorder`.
    RecordEdgeGlowEvent {
        reopen: bool,
        detail: String,
    },
    /// Starts a 0-RTT USP live screen stream (`target: None` = local loopback self-test,
    /// `target: Some(peer)` = remote peer over mTLS QUIC control + encrypted UDP).
    StartUspStream {
        target: Option<DeviceId>,
        request: UspStreamRequest,
        reply: oneshot::Sender<Result<u64, String>>,
    },
    /// Stops an active or pending USP live screen stream (`session_id: None` stops ALL active and
    /// pending viewer streams across every peer).
    StopUspStream {
        session_id: Option<u64>,
        reason: Option<String>,
    },
    /// Stops active/pending USP viewer stream(s) and cancels in-flight capability/relay/prewarm
    /// setup scoped strictly to `target`:
    /// - `Some(peer_id)` affects ONLY `peer_id` without disturbing any sibling peer/monitor stream.
    /// - `None` stops ONLY local loopback viewer stream(s).
    StopUspStreamForPeer {
        target: Option<DeviceId>,
        reason: Option<String>,
    },
    /// Instantly mutes or unmutes audio playback on the targeted USP receiver stream (`None` = all
    /// active viewer streams; 0 ms, no restart).
    SetUspAudioMuted {
        session_id: Option<u64>,
        muted: bool,
    },
    /// Arms a per-session keep-warm idle timer so a parked viewer stream (e.g. collapsed Phone
    /// Drawer on Monitor A) stays warm for `timeout_ms` without affecting other monitors' streams.
    ParkUspStreamKeepWarm {
        session_id: u64,
        timeout_ms: u64,
    },
    /// Cancels a per-session keep-warm idle timer (`None` cancels all parked keep-warm timers).
    CancelUspStreamKeepWarm {
        session_id: Option<u64>,
    },
    /// Host-side emergency one-click disconnect: stops outbound screen/audio streaming and revokes
    /// active remote control input lease for `peer_id` (or all active remote controllers if `None`).
    DisconnectRemoteController {
        peer_id: Option<DeviceId>,
    },
    /// Queries the number of currently active USP worker threads (for diagnostics & leak verification).
    GetUspActiveWorkers {
        reply: oneshot::Sender<usize>,
    },
    /// Enables or disables real-time remote viewer window control (keyboard passthrough + release).
    SetRemoteWindowControl {
        target: Option<DeviceId>,
        keyboard_capture: bool,
    },
    /// Enables or disables relative pointer lock mode (fullscreen / 3D / game capture) for the
    /// remote viewer window. Automatically unlocked on `Esc × 2`, blur, disconnect, or read-only.
    SetRemoteWindowRelativeLock {
        target: Option<DeviceId>,
        locked: bool,
    },
    /// Sends an immediate low-latency absolute pointer move from the remote control viewer canvas.
    RemoteWindowPointerMove {
        target: DeviceId,
        x_px: f32,
        y_px: f32,
    },
    /// Sends a real-time mouse button down/up event from the remote control viewer canvas.
    RemoteWindowMouseButton {
        target: DeviceId,
        x_px: f32,
        y_px: f32,
        button: MouseButton,
        state: ButtonState,
    },
    /// Sends a real-time scroll gesture from the remote control viewer canvas.
    RemoteWindowScroll {
        target: DeviceId,
        x_px: f32,
        y_px: f32,
        dx: f32,
        dy: f32,
    },
    /// Sends a remote system shortcut chord (e.g. Alt+Tab, Task Manager, Lock Screen).
    RemoteWindowHotkey {
        target: DeviceId,
        modifiers: Vec<KeyCode>,
        key: KeyCode,
    },
    /// Sends a relative pointer movement delta (`DatagramFrame::PointerDelta`) for UU-style
    /// mobile mouse emulation without forcing an absolute cursor warp.
    RemoteWindowPointerDelta {
        target: DeviceId,
        dx: f32,
        dy: f32,
    },
    /// Sends a mouse button press/release at the remote host's current cursor position.
    RemoteWindowRelativeMouseButton {
        target: DeviceId,
        button: MouseButton,
        state: ButtonState,
    },
    /// Sends a scroll gesture at the remote host's current cursor position.
    RemoteWindowRelativeScroll {
        target: DeviceId,
        dx: f32,
        dy: f32,
    },
    /// Sends a lease-governed Unicode/IME text commit (`ControlMessage::InputText`) to `target`.
    RemoteWindowInputText {
        target: DeviceId,
        text: String,
    },
    /// Updates the Personal Space remote desktop access override independent of automation `allow_agent`.
    SetAllowRemoteAccess {
        allow: Option<bool>,
    },
    /// Dispatches a Wake-on-LAN magic packet locally (`proxy_peer == None`) or via an online
    /// same-Personal-Space LAN peer (`proxy_peer == Some(id)`).
    SendWakeOnLan {
        target_fingerprint: String,
        target_device_id: Option<DeviceId>,
        mac_address: [u8; 6],
        broadcast_ipv4: Option<[u8; 4]>,
        proxy_peer: Option<DeviceId>,
        reply: oneshot::Sender<Result<WakeOnLanResult, String>>,
    },
    /// Attempts in-place 1-RTT `UBRC` UDP rebinding on a relayed peer session (Wi-Fi <-> 5G).
    RebindPeerRelayUdp {
        peer_id: DeviceId,
        timeout: Duration,
        reply: oneshot::Sender<Result<(), String>>,
    },
    /// Sends an immediate control-channel heartbeat probe and reports whether an ACK arrived
    /// within `timeout` (used on mobile foreground resume before deciding to reconnect).
    ProbePeerControl {
        peer_id: DeviceId,
        timeout: Duration,
        reply: oneshot::Sender<bool>,
    },
    /// Triggers an outer-edge crossing from the active `SlideScreen` viewport on `monitor_index`
    /// (stepping back to a chained parent / local host, chaining into an adjacent `SlideScreen`
    /// peer, or occupied-return-edge toggle-back when `return_edge` is `OsInternal`).
    SlideCrossOuterEdge {
        monitor_index: usize,
        edge: Edge,
        display_index: u32,
        cursor_frac: f32,
    },
    /// Explicitly exits the `SlideScreen` stack hosted on `monitor_index` without disturbing
    /// sibling monitors' active slide slots or streams.
    ExitSlideMonitor {
        monitor_index: usize,
    },
    /// Warps the local OS cursor to `entry_edge` of `monitor_index` at `cursor_frac` (`0.0..=1.0`)
    /// after seamlessly crossing an internal remote monitor seam inside `SlideScreen`.
    WarpLocalSlideMonitorCursor {
        monitor_index: usize,
        entry_edge: Edge,
        cursor_frac: f32,
    },
    /// Updates the live production `unbezel-relay node` control endpoint without restarting the hub.
    UpdateRelayEndpoint(Option<RelayControlEndpoint>),
    /// Sends an authenticated cross-WAN P2P NAT hole-punching signal to a capable personal peer.
    SendWanP2pSignal {
        target: DeviceId,
        signal: Box<WanP2pSignal>,
    },
    /// Replaces the peer's connection with this better one as soon as both sides are ready.
    /// Requires [`ControlCapabilities::PATH_HANDOFF`]; exactly one side must lead.
    UpgradePath {
        session: PeerSession,
        leader: bool,
    },
    /// Records a privacy-safe cross-WAN P2P upgrade attempt into [`DiagnosticsSnapshot::p2p`]
    /// and the flight recorder so both local and remote diagnostic bundles capture it.
    RecordP2pAttempt(Box<P2pAttemptRecord>),
    /// Switches the host-level spatial mode (`WorkspaceMode::Desk` vs `WorkspaceMode::Portable`)
    /// without mutating saved per-peer crossing modes.
    SetWorkspaceMode(WorkspaceMode),
    /// Configures the optional modifier key (e.g. `Option`/`Alt`) that temporarily overrides
    /// `Physical` crossing to `SlideScreen` while pushing an edge in `Desk` mode.
    SetSlideOverrideModifier(Option<KeyCode>),
    /// Explicitly toggles the temporary modifier-key `SlideScreen` override active flag.
    SetSlideOverrideActive(bool),
    /// Registers or updates a WAN-reachable Personal Space peer in the 2D spatial map before an
    /// active QUIC session is established so edge pushes emit `SlideFocusEntered { needs_connect: true }`.
    UpsertReachablePeer {
        device: DeviceInfo,
        fingerprint: String,
        origin_mm: Option<(f32, f32)>,
        preferred_edge: Option<Edge>,
    },
    /// Removes a dormant WAN-reachable peer from the 2D spatial map (if currently connected,
    /// clears only its dormant reachability flag without dropping the live session).
    RemoveReachablePeer {
        device_id: DeviceId,
    },
    /// Promotes an active `Physical` remote session in-place to `SlideScreen` ("拉入画面")
    /// without dropping the active remote control lease or stranding keys.
    PromotePhysicalToSlide {
        edge: Option<Edge>,
    },
    /// Demotes an active `SlideScreen` or remote viewer session on a physical-capable peer
    /// in-place back to `Physical` ("放回原屏") without dropping the active remote control lease.
    DemoteSlideToPhysical,
    /// Demotes a specifically named physical-capable peer (from Standalone Viewer or Slide
    /// Viewport) in-place back to `Physical` ("放回原屏") without dropping its control lease.
    DemoteTargetToPhysical {
        device_id: DeviceId,
    },
    /// Synchronizes the engine's slide stack on `monitor_index` with a peer presented in the Slide
    /// Viewport (e.g. after Standalone Viewer -> Slide Viewport handoff "切为滑入") without
    /// dropping its lease.
    SyncSlideViewportTarget {
        device_id: DeviceId,
        monitor_index: usize,
        edge: Option<Edge>,
    },
    /// Requests a remote peer (connected or dormant WAN) to wake its sleeping display.
    WakeRemoteDisplay {
        device_id: DeviceId,
        slide_in: bool,
    },
    /// Requests a connected peer to adapt its display resolution/DPI or restore its native mode.
    SetRemoteDisplayProfile {
        device_id: DeviceId,
        display_index: u32,
        width: u32,
        height: u32,
        scale_factor: f32,
        restore: bool,
    },
    /// Requests a connected peer to enable/disable its controlled-side privacy curtain and/or
    /// lock-on-disconnect policy.
    SetRemotePrivacyCurtain {
        device_id: DeviceId,
        config: PrivacyCurtainConfig,
    },
    /// Updates local controlled-side privacy curtain and lock-on-disconnect settings.
    SetPrivacySettings {
        allow_privacy_curtain: bool,
        lock_on_remote_disconnect: bool,
    },
    /// Queries a complete [`HubSnapshot`] including workspace mode, peers, portal slots, and privacy state.
    GetSnapshot {
        reply: oneshot::Sender<HubSnapshot>,
    },
    /// Broadcasts (or targets) a lightweight, metadata-only notification to eligible `Personal` peers.
    PublishDeviceNotification {
        notification: DeviceNotification,
        target: Option<DeviceId>,
        reply: Option<oneshot::Sender<Result<Vec<DeviceId>, String>>>,
    },
    /// Broadcasts (or targets) a notification dismissal to eligible `Personal` peers.
    DismissDeviceNotification {
        dismiss: DeviceNotificationDismiss,
        target: Option<DeviceId>,
        reply: Option<oneshot::Sender<Result<Vec<DeviceId>, String>>>,
    },
    Shutdown,
}

/// An explicit drag placement travels with activation, independent of hover state.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum DrawerPlacement {
    Pointer((f32, f32)),
    Top { monitor: usize, fraction: f32 },
}

/// Alias for [`HubNotification`] exposed for Wave 2 Unified Workspace consumers.
pub type HubEvent = HubNotification;

/// Notifications emitted by [`DeskHubRuntime`] for GUI / CLI / telemetry consumers.
#[derive(Debug, Clone)]
pub enum HubNotification {
    PersonalConnected {
        peer: HubPeerSnapshot,
        generation: u64,
    },
    PeerConnected(HubPeerSnapshot),
    PeerDisconnected {
        device_id: DeviceId,
        reason: String,
    },
    LayoutChanged(Vec<HubPeerSnapshot>),
    FocusChanged(FocusState),
    /// Emitted when the host's [`WorkspaceMode`] changes (`Desk` <-> `Portable`).
    WorkspaceModeChanged(WorkspaceMode),
    /// Emitted while pushing against a `SlideScreen` seam (`0.0..=1.0`), and with `0.0` when
    /// retreating or cleared. Carries proportional portal bounds `[start_ratio, end_ratio]` and
    /// target display name for the slot-scoped pre-warm glow and frosted pill (`→ 设备名`).
    EdgeApproach {
        device_id: DeviceId,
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
    /// Emitted alongside [`Self::FocusChanged`] when focus enters a `SlideScreen` peer.
    SlideFocusEntered {
        device_id: DeviceId,
        device_name: String,
        /// Docked slide edge relative to the previous host (`return_edge == edge.opposite()`).
        edge: Edge,
        /// Direction of cursor travel into `device_id` (`== edge` on forward slide-in;
        /// `== edge.opposite()` when stepping back from a deeper chained slide peer).
        travel_edge: Edge,
        /// Zero-based remote monitor index selected to match `travel_edge` & entry cursor.
        entry_display_index: u32,
        /// `true` when stepping back via `edge.opposite()` returns to a chained parent peer.
        has_chained_parent: bool,
        monitor_index: usize,
        /// `true` when `edge.opposite()` (the return edge) touches an adjacent local OS monitor
        /// (`MonitorEdgeKind::OsInternal`), so crossing back across that seam offers a clickable
        /// cobalt return strip on the adjacent monitor.
        return_edge_occupied: bool,
        /// Cursor position fraction (`0.0..=1.0`) along the docked edge on the active monitor so
        /// a Phone Drawer slides out right where the pointer pushed instead of far away.
        cursor_anchor_frac: Option<f32>,
        /// `true` when `device_id` is currently dormant (WAN on-demand) and requires establishing
        /// a live session before streaming frames.
        needs_connect: bool,
    },
    /// Emitted alongside [`Self::FocusChanged`] when focus exits a `SlideScreen` peer on `monitor_index`.
    SlideFocusExited {
        device_id: DeviceId,
        edge: Edge,
        monitor_index: usize,
    },
    /// Authoritative snapshot of every monitor's slide stack (`[parent0, ..., active_top]`),
    /// emitted whenever `DeskEngine` mutates any monitor's slide stack (including chained transitions
    /// and non-top parent eviction/disconnection).
    SlideStacksUpdated {
        stacks: BTreeMap<usize, Vec<DeviceId>>,
    },
    /// Emitted when the cursor crosses from a monitor hosting an active full-display `SlideScreen`
    /// across its `OsInternal` return seam into an adjacent local monitor, offering a 3-second
    /// clickable cobalt return light strip along `exit_monitor_index`'s `exit_edge`.
    SlideReturnStripOffered {
        device_id: DeviceId,
        device_name: String,
        source_monitor_index: usize,
        exit_monitor_index: usize,
        exit_edge: Edge,
        anchor_frac: f32,
    },
    /// Emitted when an active control session transitions in-place between `Physical` and
    /// `SlideScreen` without dropping the remote control lease.
    ViewModeHandoff {
        target: DeviceId,
        from: CrossingMode,
        to: CrossingMode,
    },
    /// Emitted when an explicit wake or deliberate entry into an asleep peer requests display wake.
    WakeDisplayRequested {
        device_id: DeviceId,
        request_id: u64,
        slide_in: bool,
        needs_connect: bool,
    },
    /// Emitted when a remote peer replies to a display wake request (or wake fails locally).
    WakeDisplayResult {
        device_id: DeviceId,
        result: WakeDisplayResult,
    },
    /// Emitted on both controller (`is_local: false`) and controlled (`is_local: true`) sides
    /// when adaptive display resolution/DPI is applied or restored.
    DisplayProfileChanged {
        device_id: DeviceId,
        is_local: bool,
        ack: DisplayProfileAck,
    },
    /// Emitted on both controller (`is_local: false`) and controlled (`is_local: true`) sides
    /// when the privacy curtain or lock-on-disconnect state changes (including local `Esc×3` escape).
    PrivacyCurtainChanged {
        device_id: DeviceId,
        is_local: bool,
        state: PrivacyCurtainState,
    },
    ClipboardOfferReceived(PayloadOffer),
    FilePasteStarted(Arc<crate::FilePasteProgress>),
    ClipboardMaterialized {
        offer_id: PayloadId,
        mime_type: String,
        bytes_len: usize,
        blake3_hex: String,
        elapsed: Duration,
    },
    ClipboardInlineReceived {
        offer_id: PayloadId,
        source: DeviceId,
        text: String,
        sensitive: bool,
        label: Option<String>,
        materialized: bool,
    },
    ShelfParked(ShelfItem),
    ShelfFoldersCreated {
        source: DeviceId,
        conn_gen: u64,
        payload_id: PayloadId,
        folders: Vec<String>,
    },
    ShelfFileReceived {
        source: DeviceId,
        conn_gen: u64,
        payload_id: PayloadId,
        relative_path: String,
        saved_path: PathBuf,
        bytes_transferred: u64,
        blake3_hex: String,
        elapsed: Duration,
    },
    BulkReceiveFailed {
        source: DeviceId,
        conn_gen: u64,
        payload_id: Option<PayloadId>,
        error: String,
    },
    ShelfReceiveProgress {
        source: DeviceId,
        conn_gen: u64,
        payload_id: PayloadId,
        bytes: u64,
    },
    ControlLeaseChanged(ControlLeaseInfo),
    ControlBusy {
        target: DeviceId,
        holder: DeviceId,
        holder_label: String,
    },
    TableItemAdded(SharedTableItem),
    /// A temporary, verified copy hosted for a phone. Never persist its private path.
    MobileFilesHosted { item: SharedTableItem, files: Vec<(String, PathBuf)> },
    TableMetadata(unbezel_proto::TableMetadata),
    TableItemRemoved {
        source: DeviceId,
        circle_id: String,
        payload_id: PayloadId,
    },
    TableSnapshotUpdated {
        source: DeviceId,
        circle_id: String,
        items: Vec<SharedTableItem>,
    },
    /// Only transitions across the activation zone are forwarded to the desktop UI.
    TableDrawerApproach {
        edge: Edge,
        inside: bool,
    },
    TableDrawerRequested {
        active: bool,
        edge: Edge,
        placement: Option<DrawerPlacement>,
    },
    TableDrawerToggleRequested {
        edge: Edge,
    },
    PersonalUpdateRequest {
        from: DeviceId,
        fingerprint: String,
        generation: u64,
        request: UpdateTriggerRequest,
    },
    PeerUpdateStatus(DeviceUpdateStatus),
    RemoteUpdateQuery {
        from: DeviceId,
    },
    RemoteUpdateRequested {
        from: DeviceId,
        request: UpdateTriggerRequest,
    },
    CircleInviteReceived {
        from: DeviceId,
        offer: CircleInviteOffer,
    },
    CircleInviteReplied {
        from: DeviceId,
        reply: CircleInviteReply,
    },
    /// Peer advertised `SPACE_SYNC_CAP_PROBE`; caller may now send `HubCommand::SendSpaceSync`.
    SpaceSyncReady {
        peer_id: DeviceId,
    },
    /// Peer delivered a `SpaceSyncMessage` bound to its authenticated full TLS SHA-256 fingerprint.
    SpaceSyncReceived {
        from: DeviceId,
        full_fingerprint_hex: String,
        payload: Box<SpaceSyncMessage>,
    },
    /// Peer advertised `LAYOUT_SYNC_CAP_PROBE`; caller may now send `HubCommand::SendDeskLayoutSync`.
    LayoutSyncReady {
        peer_id: DeviceId,
    },
    /// Peer delivered a `DeskLayoutSync` snapshot for cross-device screen layout convergence.
    DeskLayoutSyncReceived {
        from: DeviceId,
        payload: Box<DeskLayoutSync>,
    },
    /// Peer advertised `WAN_P2P_CAP_PROBE` or Control Protocol v4 `WAN_P2P`; caller may now
    /// exchange `WanP2pSignal` messages.
    WanP2pReady {
        peer_id: DeviceId,
        full_fingerprint_hex: String,
        /// The connection may be replaced while the peer is in use (`UpgradePath`).
        supports_handoff: bool,
    },
    /// An `UpgradePath` ended. On an error the peer keeps its current connection.
    PathUpgradeFinished {
        peer_id: DeviceId,
        result: Result<(), String>,
    },
    /// Peer delivered an authenticated cross-WAN P2P NAT hole-punching signal over mTLS QUIC.
    WanP2pSignalReceived {
        from: DeviceId,
        full_fingerprint_hex: String,
        relay_udp_addr: Option<std::net::SocketAddr>,
        supports_symmetric_v2: bool,
        peer_observed_ip: Option<std::net::IpAddr>,
        symmetric_v2_secret: Option<unbezel_transport::P2pV2Secret>,
        signal: Box<WanP2pSignal>,
    },
    /// Emitted (throttled) when Windows UIPI blocks injected input (`SendInput == 0`) while the
    /// elevated input helper is not connected.
    UipiBlocked {
        count: u64,
    },
    /// A USP live screen stream was negotiated and started.
    UspStreamStarted {
        request_id: u64,
        session_id: u64,
        target: Option<DeviceId>,
        width: u32,
        height: u32,
        mode: UspStreamMode,
    },
    /// A decoded BGRA8 live screen frame + telemetry snapshot arrived from USP.
    UspStreamFrame(UspDecodedFrame),
    /// A decoupled hardware cursor position/visibility/shape update arrived from USP.
    UspStreamCursor(UspCursorUpdate),
    /// Periodic live USP telemetry update (also emitted during 0-byte static idle periods).
    UspStreamTelemetry {
        request_id: u64,
        target: Option<DeviceId>,
        telemetry: StreamTelemetrySnapshot,
    },
    /// A USP live screen stream stopped cleanly or failed/was rejected.
    UspStreamStopped {
        request_id: u64,
        session_id: u64,
        target: Option<DeviceId>,
        reason: String,
        is_error: bool,
    },
    /// Final exact wire-byte totals emitted after the USP receiver transport finishes shutting down.
    UspStreamFinalBytes {
        request_id: u64,
        session_id: u64,
        target: Option<DeviceId>,
        rx_bytes: u64,
        tx_bytes: u64,
    },
    /// Emitted on the controlled host whenever a remote peer starts, updates, or stops live
    /// remote viewing / remote control of this device.
    HostControlStateChanged(Option<HostControlStatus>),
    /// Emitted when an authenticated `Personal` peer sends a lightweight metadata-only notification.
    PeerNotificationReceived {
        from: DeviceId,
        notification: DeviceNotification,
    },
    /// Emitted when an authenticated `Personal` peer dismisses a prior notification.
    PeerNotificationDismissed {
        from: DeviceId,
        dismiss: DeviceNotificationDismiss,
    },
    /// Emitted when the controlled host reports a structured input error (e.g. Windows SAS
    /// requires the elevated input helper).
    RemoteInputFeedback {
        source: DeviceId,
        code: RemoteInputErrorCode,
        message: String,
    },
    Warning(String),
}

/// Cloneable async client for driving a multi-peer [`DeskHubRuntime`].
#[derive(Debug, Clone)]
pub struct DeskHubClient {
    pin: Option<(DeviceId, u64)>,
    cmd_tx: mpsc::UnboundedSender<HubCommand>,
    local_device: DeviceInfo,
    next_req_id: Arc<AtomicU64>,
}

impl DeskHubClient {
    pub fn local_device(&self) -> &DeviceInfo {
        &self.local_device
    }

    #[must_use]
    pub fn for_connection(mut self, id: DeviceId, generation: u64) -> Self {
        self.pin = Some((id, generation));
        self
    }

    pub fn send(&self, cmd: HubCommand) -> Result<(), String> {
        let cmd = if let Some((id, generation)) = &self.pin {
            HubCommand::IfCurrent {
                device: id.clone(),
                generation: *generation,
                command: Box::new(cmd),
            }
        } else {
            cmd
        };
        self.cmd_tx
            .send(cmd)
            .map_err(|_| "desk hub runtime shut down".to_owned())
    }

    fn alloc_req_id(&self) -> u64 {
        self.next_req_id.fetch_add(1, Ordering::Relaxed) + 1
    }

    pub async fn send_files_to_peer(
        &self,
        target: DeviceId,
        edge: Edge,
        paths: Vec<PathBuf>,
    ) -> Result<usize, String> {
        let (tx, rx) = oneshot::channel();
        self.send(HubCommand::SendFilesToPeer {
            target,
            edge,
            paths,
            reply: tx,
        })?;
        tokio::time::timeout(Duration::from_secs(15), rx)
            .await
            .map_err(|_| "sending file offer timed out after 15s".to_owned())?
            .map_err(|_| "hub closed before file offer reply".to_owned())?
    }

    pub async fn list_peers(&self) -> Result<Vec<HubPeerSnapshot>, String> {
        let (tx, rx) = oneshot::channel();
        self.send(HubCommand::ListPeers { reply: tx })?;
        rx.await.map_err(|_| "hub closed before peers reply".to_owned())
    }

    pub async fn local_state(&self) -> Result<AgentStateSnapshot, String> {
        let (tx, rx) = oneshot::channel();
        self.send(HubCommand::GetLocalState { reply: tx })?;
        rx.await.map_err(|_| "hub closed before local state reply".to_owned())
    }

    pub async fn remote_state(&self, target: DeviceId) -> Result<AgentStateSnapshot, String> {
        let (tx, rx) = oneshot::channel();
        self.send(HubCommand::GetRemoteState { target, reply: tx })?;
        tokio::time::timeout(Duration::from_secs(10), rx)
            .await
            .map_err(|_| "remote state request timed out after 10s".to_owned())?
            .map_err(|_| "hub closed before remote state reply".to_owned())?
    }

    pub async fn capture_local_screen(
        &self,
        mut request: ScreenCaptureRequest,
    ) -> Result<CapturedScreen, String> {
        if request.request_id == 0 {
            request.request_id = self.alloc_req_id();
        }
        let (tx, rx) = oneshot::channel();
        self.send(HubCommand::CaptureLocalScreen { request, reply: tx })?;
        tokio::time::timeout(Duration::from_secs(15), rx)
            .await
            .map_err(|_| "local screenshot timed out after 15s".to_owned())?
            .map_err(|_| "hub closed before local screenshot reply".to_owned())?
    }

    pub async fn capture_remote_screen(
        &self,
        target: DeviceId,
        mut request: ScreenCaptureRequest,
    ) -> Result<CapturedScreen, String> {
        if request.request_id == 0 {
            request.request_id = self.alloc_req_id();
        }
        let (tx, rx) = oneshot::channel();
        self.send(HubCommand::CaptureRemoteScreen {
            target,
            request,
            reply: tx,
        })?;
        tokio::time::timeout(Duration::from_secs(20), rx)
            .await
            .map_err(|_| "remote screenshot timed out after 20s".to_owned())?
            .map_err(|_| "hub closed before remote screenshot reply".to_owned())?
    }

    /// Pulls a remote personal peer's current clipboard (image or text) on demand.
    pub async fn pull_remote_clipboard(
        &self,
        target: DeviceId,
        prefer: crate::clipboard_pull::ClipboardPullPreference,
        known_digest: Option<String>,
        max_bytes: u64,
        budget: Duration,
    ) -> Result<crate::clipboard_pull::ClipboardPullResult, String> {
        let (tx, rx) = oneshot::channel();
        self.send(HubCommand::PullRemoteClipboard {
            target,
            prefer,
            known_digest,
            max_bytes,
            reply: tx,
        })?;
        tokio::time::timeout(budget, rx)
            .await
            .map_err(|_| "pull remote clipboard timed out".to_owned())?
            .map_err(|_| "hub closed before clipboard pull reply".to_owned())?
    }

    pub async fn start_usp_stream(
        &self,
        target: Option<DeviceId>,
        request: UspStreamRequest,
    ) -> Result<u64, String> {
        let (tx, rx) = oneshot::channel();
        self.send(HubCommand::StartUspStream {
            target,
            request,
            reply: tx,
        })?;
        tokio::time::timeout(Duration::from_secs(12), rx)
            .await
            .map_err(|_| "starting USP stream timed out after 12s".to_owned())?
            .map_err(|_| "hub closed before USP stream start reply".to_owned())?
    }

    pub fn stop_usp_stream(
        &self,
        session_id: Option<u64>,
        reason: Option<String>,
    ) -> Result<(), String> {
        self.send(HubCommand::StopUspStream { session_id, reason })
    }

    pub fn stop_usp_stream_for_peer(
        &self,
        target: Option<DeviceId>,
        reason: Option<String>,
    ) -> Result<(), String> {
        self.send(HubCommand::StopUspStreamForPeer { target, reason })
    }

    pub fn set_usp_audio_muted(&self, session_id: Option<u64>, muted: bool) -> Result<(), String> {
        self.send(HubCommand::SetUspAudioMuted { session_id, muted })
    }

    pub fn park_usp_stream_keep_warm(&self, session_id: u64, timeout_ms: u64) -> Result<(), String> {
        self.send(HubCommand::ParkUspStreamKeepWarm {
            session_id,
            timeout_ms,
        })
    }

    pub fn cancel_usp_stream_keep_warm(&self, session_id: Option<u64>) -> Result<(), String> {
        self.send(HubCommand::CancelUspStreamKeepWarm { session_id })
    }

    pub fn disconnect_remote_controller(&self, peer_id: Option<DeviceId>) -> Result<(), String> {
        self.send(HubCommand::DisconnectRemoteController { peer_id })
    }

    pub async fn usp_active_workers(&self) -> Result<usize, String> {
        let (tx, rx) = oneshot::channel();
        self.send(HubCommand::GetUspActiveWorkers { reply: tx })?;
        rx.await
            .map_err(|_| "hub closed before USP worker count reply".to_owned())
    }

    pub fn set_remote_window_control(
        &self,
        target: Option<DeviceId>,
        keyboard_capture: bool,
    ) -> Result<(), String> {
        self.send(HubCommand::SetRemoteWindowControl {
            target,
            keyboard_capture,
        })
    }

    pub fn set_peer_crossing_mode(
        &self,
        device_id: DeviceId,
        mode: CrossingMode,
    ) -> Result<(), String> {
        self.send(HubCommand::SetPeerCrossingMode { device_id, mode })
    }

    pub fn slide_cross_outer_edge(
        &self,
        monitor_index: usize,
        edge: Edge,
        display_index: u32,
        cursor_frac: f32,
    ) -> Result<(), String> {
        self.send(HubCommand::SlideCrossOuterEdge {
            monitor_index,
            edge,
            display_index,
            cursor_frac,
        })
    }

    pub fn exit_slide_monitor(&self, monitor_index: usize) -> Result<(), String> {
        self.send(HubCommand::ExitSlideMonitor { monitor_index })
    }

    pub fn warp_local_slide_monitor_cursor(
        &self,
        monitor_index: usize,
        entry_edge: Edge,
        cursor_frac: f32,
    ) -> Result<(), String> {
        self.send(HubCommand::WarpLocalSlideMonitorCursor {
            monitor_index,
            entry_edge,
            cursor_frac,
        })
    }

    pub fn update_relay_endpoint(
        &self,
        endpoint: Option<RelayControlEndpoint>,
    ) -> Result<(), String> {
        self.send(HubCommand::UpdateRelayEndpoint(endpoint))
    }

    pub fn send_wan_p2p_signal(
        &self,
        target: DeviceId,
        signal: WanP2pSignal,
    ) -> Result<(), String> {
        self.send(HubCommand::SendWanP2pSignal {
            target,
            signal: Box::new(signal),
        })
    }

    pub fn upgrade_path(&self, session: PeerSession, leader: bool) -> Result<(), String> {
        self.send(HubCommand::UpgradePath { session, leader })
    }

    /// Records a privacy-safe cross-WAN P2P upgrade attempt into runtime diagnostics.
    pub fn record_p2p_attempt(&self, record: P2pAttemptRecord) -> Result<(), String> {
        self.send(HubCommand::RecordP2pAttempt(Box::new(record)))
    }

    pub fn set_remote_window_relative_lock(
        &self,
        target: Option<DeviceId>,
        locked: bool,
    ) -> Result<(), String> {
        self.send(HubCommand::SetRemoteWindowRelativeLock { target, locked })
    }

    pub fn remote_window_pointer_move(
        &self,
        target: DeviceId,
        x_px: f32,
        y_px: f32,
    ) -> Result<(), String> {
        self.send(HubCommand::RemoteWindowPointerMove { target, x_px, y_px })
    }

    pub fn remote_window_mouse_button(
        &self,
        target: DeviceId,
        x_px: f32,
        y_px: f32,
        button: MouseButton,
        state: ButtonState,
    ) -> Result<(), String> {
        self.send(HubCommand::RemoteWindowMouseButton {
            target,
            x_px,
            y_px,
            button,
            state,
        })
    }

    pub fn remote_window_scroll(
        &self,
        target: DeviceId,
        x_px: f32,
        y_px: f32,
        dx: f32,
        dy: f32,
    ) -> Result<(), String> {
        self.send(HubCommand::RemoteWindowScroll {
            target,
            x_px,
            y_px,
            dx,
            dy,
        })
    }

    pub fn remote_window_hotkey(
        &self,
        target: DeviceId,
        modifiers: Vec<KeyCode>,
        key: KeyCode,
    ) -> Result<(), String> {
        self.send(HubCommand::RemoteWindowHotkey {
            target,
            modifiers,
            key,
        })
    }

    pub fn remote_window_pointer_delta(
        &self,
        target: DeviceId,
        dx: f32,
        dy: f32,
    ) -> Result<(), String> {
        self.send(HubCommand::RemoteWindowPointerDelta { target, dx, dy })
    }

    pub fn remote_window_relative_mouse_button(
        &self,
        target: DeviceId,
        button: MouseButton,
        state: ButtonState,
    ) -> Result<(), String> {
        self.send(HubCommand::RemoteWindowRelativeMouseButton {
            target,
            button,
            state,
        })
    }

    pub fn remote_window_relative_scroll(
        &self,
        target: DeviceId,
        dx: f32,
        dy: f32,
    ) -> Result<(), String> {
        self.send(HubCommand::RemoteWindowRelativeScroll { target, dx, dy })
    }

    pub fn remote_window_input_text(&self, target: DeviceId, text: String) -> Result<(), String> {
        self.send(HubCommand::RemoteWindowInputText { target, text })
    }

    pub fn set_allow_remote_access(&self, allow: Option<bool>) -> Result<(), String> {
        self.send(HubCommand::SetAllowRemoteAccess { allow })
    }

    pub async fn send_wake_on_lan(
        &self,
        target_fingerprint: String,
        target_device_id: Option<DeviceId>,
        mac_address: [u8; 6],
        broadcast_ipv4: Option<[u8; 4]>,
        proxy_peer: Option<DeviceId>,
    ) -> Result<WakeOnLanResult, String> {
        let (tx, rx) = oneshot::channel();
        self.send(HubCommand::SendWakeOnLan {
            target_fingerprint,
            target_device_id,
            mac_address,
            broadcast_ipv4,
            proxy_peer,
            reply: tx,
        })?;
        tokio::time::timeout(Duration::from_secs(6), rx)
            .await
            .map_err(|_| "Wake-on-LAN request timed out".to_owned())?
            .map_err(|_| "hub closed before Wake-on-LAN reply".to_owned())?
    }

    pub async fn rebind_peer_relay_udp(
        &self,
        peer_id: DeviceId,
        timeout: Duration,
    ) -> Result<(), String> {
        let (tx, rx) = oneshot::channel();
        self.send(HubCommand::RebindPeerRelayUdp {
            peer_id,
            timeout,
            reply: tx,
        })?;
        tokio::time::timeout(timeout + Duration::from_secs(1), rx)
            .await
            .map_err(|_| "relay UDP rebind timed out".to_owned())?
            .map_err(|_| "hub closed before relay UDP rebind reply".to_owned())?
    }

    pub async fn probe_peer_control(&self, peer_id: DeviceId, timeout: Duration) -> bool {
        let (tx, rx) = oneshot::channel();
        if self
            .send(HubCommand::ProbePeerControl {
                peer_id,
                timeout,
                reply: tx,
            })
            .is_err()
        {
            return false;
        }
        tokio::time::timeout(timeout + Duration::from_millis(200), rx)
            .await
            .ok()
            .and_then(Result::ok)
            .unwrap_or(false)
    }

    pub async fn exec_local_action(
        &self,
        action: AgentAction,
    ) -> Result<AgentActionResponse, String> {
        let (tx, rx) = oneshot::channel();
        self.send(HubCommand::ExecuteLocalAgentAction { action, reply: tx })?;
        tokio::time::timeout(Duration::from_secs(15), rx)
            .await
            .map_err(|_| "local agent action timed out after 15s".to_owned())?
            .map_err(|_| "hub closed before action reply".to_owned())
    }

    pub async fn dump_local_ui_tree(
        &self,
        mut request: UiTreeRequest,
    ) -> Result<UiTreeResponse, String> {
        if request.request_id == 0 {
            request.request_id = self.alloc_req_id();
        }
        let (tx, rx) = oneshot::channel();
        self.send(HubCommand::DumpLocalUiTree { request, reply: tx })?;
        tokio::time::timeout(Duration::from_secs(15), rx)
            .await
            .map_err(|_| "local ui tree request timed out after 15s".to_owned())?
            .map_err(|_| "hub closed before local ui tree reply".to_owned())?
    }

    pub async fn dump_remote_ui_tree(
        &self,
        target: DeviceId,
        mut request: UiTreeRequest,
    ) -> Result<UiTreeResponse, String> {
        if request.request_id == 0 {
            request.request_id = self.alloc_req_id();
        }
        let (tx, rx) = oneshot::channel();
        self.send(HubCommand::DumpRemoteUiTree {
            target,
            request,
            reply: tx,
        })?;
        tokio::time::timeout(Duration::from_secs(15), rx)
            .await
            .map_err(|_| "remote ui tree request timed out after 15s".to_owned())?
            .map_err(|_| "hub closed before remote ui tree reply".to_owned())?
    }

    pub async fn exec_remote_action(
        &self,
        target: DeviceId,
        action: AgentAction,
    ) -> Result<AgentActionResponse, String> {
        let (tx, rx) = oneshot::channel();
        self.send(HubCommand::ExecuteRemoteAgentAction {
            target,
            action,
            reply: tx,
        })?;
        tokio::time::timeout(Duration::from_secs(15), rx)
            .await
            .map_err(|_| "remote agent action timed out after 15s".to_owned())?
            .map_err(|_| "hub closed before remote action reply".to_owned())?
    }

    pub async fn local_capabilities(&self) -> Result<DeviceCapabilityReport, String> {
        let (tx, rx) = oneshot::channel();
        self.send(HubCommand::GetLocalCapabilities { reply: tx })?;
        rx.await
            .map_err(|_| "hub closed before local capabilities reply".to_owned())
    }

    pub async fn remote_capabilities(
        &self,
        target: DeviceId,
    ) -> Result<DeviceCapabilityReport, String> {
        let (tx, rx) = oneshot::channel();
        self.send(HubCommand::GetRemoteCapabilities { target, reply: tx })?;
        tokio::time::timeout(Duration::from_secs(10), rx)
            .await
            .map_err(|_| "remote capabilities request timed out after 10s".to_owned())?
            .map_err(|_| "hub closed before remote capabilities reply".to_owned())?
    }

    pub async fn exec_remote_command(
        &self,
        target: DeviceId,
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
        self.send(HubCommand::ExecRemoteCommand {
            target,
            request,
            reply: tx,
        })?;
        tokio::time::timeout(Duration::from_millis(wait_ms), rx)
            .await
            .map_err(|_| format!("remote command timed out waiting for reply after {wait_ms}ms"))?
            .map_err(|_| "hub closed before remote command reply".to_owned())?
    }

    pub async fn push_file(
        &self,
        target: DeviceId,
        local_path: PathBuf,
        remote_path: String,
        overwrite: OverwritePolicy,
    ) -> Result<FileOpResponse, String> {
        let (tx, rx) = oneshot::channel();
        self.send(HubCommand::PushFile {
            target,
            local_path,
            remote_path,
            overwrite,
            reply: tx,
        })?;
        tokio::time::timeout(Duration::from_secs(120), rx)
            .await
            .map_err(|_| "file push timed out after 120s".to_owned())?
            .map_err(|_| "hub closed before file push reply".to_owned())?
    }

    pub fn broadcast_update_status(&self, status: DeviceUpdateStatus) -> Result<(), String> {
        self.send(HubCommand::BroadcastUpdateStatus(status))
    }

    pub fn send_update_status(
        &self,
        target: DeviceId,
        status: DeviceUpdateStatus,
    ) -> Result<(), String> {
        self.send(HubCommand::SendUpdateStatus { target, status })
    }

    pub fn query_peer_update_status(&self, target: Option<DeviceId>) -> Result<(), String> {
        self.send(HubCommand::QueryPeerUpdateStatus { target })
    }

    pub fn trigger_remote_update(
        &self,
        target: DeviceId,
        mut request: UpdateTriggerRequest,
    ) -> Result<u64, String> {
        if request.request_id == 0 {
            request.request_id = self.alloc_req_id();
        }
        let req_id = request.request_id;
        self.send(HubCommand::TriggerRemoteUpdate { target, request })?;
        Ok(req_id)
    }

    pub async fn pull_file(
        &self,
        target: DeviceId,
        remote_path: String,
        local_path: PathBuf,
        overwrite: OverwritePolicy,
    ) -> Result<FileOpResponse, String> {
        let (tx, rx) = oneshot::channel();
        self.send(HubCommand::PullFile {
            target,
            remote_path,
            local_path,
            overwrite,
            reply: tx,
        })?;
        tokio::time::timeout(Duration::from_secs(120), rx)
            .await
            .map_err(|_| "file pull timed out after 120s".to_owned())?
            .map_err(|_| "hub closed before file pull reply".to_owned())?
    }

    pub fn update_local_display(&self, display: DisplaySpec) -> Result<(), String> {
        self.send(HubCommand::UpdateLocalDisplay(display))
    }

    pub fn set_screen_active(&self, active: bool) -> Result<(), String> {
        self.send(HubCommand::SetScreenActive(active))
    }

    pub fn set_peer_policy(
        &self,
        device_id: DeviceId,
        policy: PeerAccessPolicy,
    ) -> Result<(), String> {
        self.send(HubCommand::SetPeerPolicy { device_id, policy })
    }

    pub fn set_local_profile(
        &self,
        mode: DeviceMode,
        owner_label: String,
        circle_ids: Vec<String>,
    ) -> Result<(), String> {
        self.send(HubCommand::SetLocalProfile {
            mode,
            owner_label,
            circle_ids,
        })
    }

    pub fn release_control_lease(&self) -> Result<(), String> {
        self.send(HubCommand::ReleaseControlLease)
    }

    pub async fn publish_table_files(
        &self,
        circle_id: String,
        paths: Vec<PathBuf>,
        note: Option<String>,
        ttl_ms: Option<u64>,
    ) -> Result<SharedTableItem, String> {
        self.publish_table_files_with_paths(circle_id, paths, note, ttl_ms).await.map(|(item, _)| item)
    }

    /// Return the exact resolved files in manifest order, including nested folders.
    pub async fn publish_table_files_with_paths(
        &self,
        circle_id: String,
        paths: Vec<PathBuf>,
        note: Option<String>,
        ttl_ms: Option<u64>,
    ) -> Result<(SharedTableItem, Vec<PathBuf>), String> {
        let (tx, rx) = oneshot::channel();
        self.send(HubCommand::PublishTableFiles {
            circle_id,
            paths,
            note,
            ttl_ms,
            reply: tx,
        })?;
        tokio::time::timeout(Duration::from_secs(15), rx)
            .await
            .map_err(|_| "publishing shared table files timed out after 15s".to_owned())?
            .map_err(|_| "hub closed before shared table publish reply".to_owned())?
    }

    pub async fn publish_table_text(
        &self,
        circle_id: String,
        text: String,
        note: Option<String>,
        ttl_ms: Option<u64>,
    ) -> Result<SharedTableItem, String> {
        let (tx, rx) = oneshot::channel();
        self.send(HubCommand::PublishTableText {
            circle_id,
            text,
            note,
            ttl_ms,
            reply: tx,
        })?;
        tokio::time::timeout(Duration::from_secs(10), rx)
            .await
            .map_err(|_| "publishing shared table text timed out after 10s".to_owned())?
            .map_err(|_| "hub closed before shared table text reply".to_owned())?
    }

    pub fn remove_table_item(
        &self,
        circle_id: String,
        payload_id: PayloadId,
    ) -> Result<(), String> {
        self.send(HubCommand::RemoveTableItem {
            circle_id,
            payload_id,
        })
    }

    pub fn take_table_item(
        &self,
        circle_id: String,
        payload_id: PayloadId,
        from: DeviceId,
    ) -> Result<(), String> {
        self.send(HubCommand::TakeTableItem {
            circle_id,
            payload_id,
            from,
        })
    }

    pub fn request_table_sync(&self, circle_id: String) -> Result<(), String> {
        self.send(HubCommand::RequestTableSync { circle_id })
    }

    pub fn send_circle_invite(
        &self,
        target: DeviceId,
        offer: CircleInviteOffer,
    ) -> Result<(), String> {
        self.send(HubCommand::SendCircleInvite { target, offer })
    }

    pub fn send_circle_invite_reply(
        &self,
        target: DeviceId,
        reply: CircleInviteReply,
    ) -> Result<(), String> {
        self.send(HubCommand::SendCircleInviteReply { target, reply })
    }

    pub fn send_space_sync(
        &self,
        target: DeviceId,
        payload: SpaceSyncMessage,
    ) -> Result<(), String> {
        self.send(HubCommand::SendSpaceSync {
            target,
            payload: Box::new(payload),
        })
    }

    pub fn send_desk_layout_sync(
        &self,
        target: DeviceId,
        payload: DeskLayoutSync,
    ) -> Result<(), String> {
        self.send(HubCommand::SendDeskLayoutSync {
            target,
            payload: Box::new(payload),
        })
    }

    pub fn set_table_drawer_edge(&self, edge: Option<Edge>) -> Result<(), String> {
        self.send(HubCommand::SetTableDrawerEdge { edge })
    }

    pub async fn diagnostics(&self) -> Result<DiagnosticsSnapshot, String> {
        let (tx, rx) = oneshot::channel();
        self.send(HubCommand::GetDiagnostics { reply: tx })?;
        rx.await
            .map_err(|_| "hub closed before diagnostics reply".to_owned())
    }

    pub async fn local_logs(&self, limit: usize) -> Result<Vec<UnbezelLogEntry>, String> {
        let (tx, rx) = oneshot::channel();
        self.send(HubCommand::GetLocalLogs { limit, reply: tx })?;
        rx.await
            .map_err(|_| "hub closed before local logs reply".to_owned())
    }

    pub async fn start_trace(&self, duration_secs: u64) -> Result<TraceStatus, String> {
        let (tx, rx) = oneshot::channel();
        self.send(HubCommand::StartTrace {
            duration_secs,
            reply: tx,
        })?;
        rx.await
            .map_err(|_| "hub closed before start_trace reply".to_owned())
    }

    pub async fn stop_trace(&self) -> Result<TraceStatus, String> {
        let (tx, rx) = oneshot::channel();
        self.send(HubCommand::StopTrace { reply: tx })?;
        rx.await
            .map_err(|_| "hub closed before stop_trace reply".to_owned())
    }

    pub async fn trace_status(&self) -> Result<TraceStatus, String> {
        let (tx, rx) = oneshot::channel();
        self.send(HubCommand::GetTraceStatus { reply: tx })?;
        rx.await
            .map_err(|_| "hub closed before trace_status reply".to_owned())
    }

    pub async fn traffic_summary(&self) -> Result<RuntimeTrafficSnapshot, String> {
        let (tx, rx) = oneshot::channel();
        self.send(HubCommand::GetTrafficSummary { reply: tx })?;
        rx.await
            .map_err(|_| "hub closed before traffic_summary reply".to_owned())
    }

    pub async fn trace_samples(&self) -> Result<(TraceStatus, Vec<TraceSample>), String> {
        let (tx, rx) = oneshot::channel();
        self.send(HubCommand::GetTraceSamples { reply: tx })?;
        rx.await
            .map_err(|_| "hub closed before trace_samples reply".to_owned())
    }

    pub async fn trace_bundle(
        &self,
    ) -> Result<(TraceStatus, Vec<TraceSample>, Vec<TraceAnomalySnapshot>), String> {
        let (tx, rx) = oneshot::channel();
        self.send(HubCommand::GetTraceBundle { reply: tx })?;
        rx.await
            .map_err(|_| "hub closed before trace_bundle reply".to_owned())
    }

    pub async fn mark_trace_anomaly(
        &self,
        reason: impl Into<String>,
    ) -> Result<TraceStatus, String> {
        let (tx, rx) = oneshot::channel();
        self.send(HubCommand::MarkTraceAnomaly {
            reason: reason.into(),
            reply: tx,
        })?;
        rx.await
            .map_err(|_| "hub closed before mark_trace_anomaly reply".to_owned())
    }

    pub fn record_edge_glow_event(&self, reopen: bool, detail: String) -> Result<(), String> {
        self.send(HubCommand::RecordEdgeGlowEvent { reopen, detail })
    }

    pub async fn remote_diagnostics(
        &self,
        target: DeviceId,
        include_logs: bool,
        log_limit: u32,
    ) -> Result<RemoteDiagnosticsResponse, String> {
        let negotiation_deadline = Instant::now() + DIAG_NEGOTIATION_GRACE + Duration::from_millis(150);
        loop {
            let (tx, rx) = oneshot::channel();
            self.send(HubCommand::GetRemoteDiagnostics {
                target: target.clone(),
                include_logs,
                log_limit,
                reply: tx,
            })?;
            let res = tokio::time::timeout(Duration::from_secs(10), rx)
                .await
                .map_err(|_| "remote diagnostics request timed out after 10s".to_owned())?
                .map_err(|_| "hub closed before remote diagnostics reply".to_owned())?;
            match res {
                Err(ref err)
                    if err.starts_with(DIAG_NEGOTIATING_PREFIX)
                        && Instant::now() < negotiation_deadline =>
                {
                    tokio::time::sleep(Duration::from_millis(40)).await;
                }
                other => return other,
            }
        }
    }

    pub async fn snapshot(&self) -> Result<HubSnapshot, String> {
        let (tx, rx) = oneshot::channel();
        self.send(HubCommand::GetSnapshot { reply: tx })?;
        rx.await
            .map_err(|_| "hub closed before snapshot reply".to_owned())
    }

    pub fn set_workspace_mode(&self, mode: WorkspaceMode) -> Result<(), String> {
        self.send(HubCommand::SetWorkspaceMode(mode))
    }

    pub fn set_slide_override_modifier(&self, modifier: Option<KeyCode>) -> Result<(), String> {
        self.send(HubCommand::SetSlideOverrideModifier(modifier))
    }

    pub fn set_slide_override_active(&self, active: bool) -> Result<(), String> {
        self.send(HubCommand::SetSlideOverrideActive(active))
    }

    pub fn upsert_reachable_peer(
        &self,
        device: DeviceInfo,
        fingerprint: String,
        origin_mm: Option<(f32, f32)>,
        preferred_edge: Option<Edge>,
    ) -> Result<(), String> {
        self.send(HubCommand::UpsertReachablePeer {
            device,
            fingerprint,
            origin_mm,
            preferred_edge,
        })
    }

    pub fn remove_reachable_peer(&self, device_id: DeviceId) -> Result<(), String> {
        self.send(HubCommand::RemoveReachablePeer { device_id })
    }

    pub fn promote_physical_to_slide(&self, edge: Option<Edge>) -> Result<(), String> {
        self.send(HubCommand::PromotePhysicalToSlide { edge })
    }

    pub fn demote_slide_to_physical(&self) -> Result<(), String> {
        self.send(HubCommand::DemoteSlideToPhysical)
    }

    pub fn demote_target_to_physical(&self, device_id: DeviceId) -> Result<(), String> {
        self.send(HubCommand::DemoteTargetToPhysical { device_id })
    }

    pub fn sync_slide_viewport_target(
        &self,
        device_id: DeviceId,
        monitor_index: usize,
        edge: Option<Edge>,
    ) -> Result<(), String> {
        self.send(HubCommand::SyncSlideViewportTarget {
            device_id,
            monitor_index,
            edge,
        })
    }

    pub fn wake_remote_display(&self, device_id: DeviceId, slide_in: bool) -> Result<(), String> {
        self.send(HubCommand::WakeRemoteDisplay {
            device_id,
            slide_in,
        })
    }

    pub fn set_remote_display_profile(
        &self,
        device_id: DeviceId,
        display_index: u32,
        width: u32,
        height: u32,
        scale_factor: f32,
        restore: bool,
    ) -> Result<(), String> {
        self.send(HubCommand::SetRemoteDisplayProfile {
            device_id,
            display_index,
            width,
            height,
            scale_factor,
            restore,
        })
    }

    pub fn set_remote_privacy_curtain(
        &self,
        device_id: DeviceId,
        config: PrivacyCurtainConfig,
    ) -> Result<(), String> {
        self.send(HubCommand::SetRemotePrivacyCurtain { device_id, config })
    }

    pub fn set_privacy_settings(
        &self,
        allow_privacy_curtain: bool,
        lock_on_remote_disconnect: bool,
    ) -> Result<(), String> {
        self.send(HubCommand::SetPrivacySettings {
            allow_privacy_curtain,
            lock_on_remote_disconnect,
        })
    }

    /// Broadcasts (or targets) a lightweight, metadata-only notification to eligible `Personal`
    /// peers that advertised [`unbezel_proto::DEVICE_NOTIFY_CAP_PROBE`].
    ///
    /// Strictly validates fields before enqueueing; non-blocking and never persists or logs text.
    pub fn publish_device_notification(
        &self,
        notification: DeviceNotification,
        target: Option<DeviceId>,
    ) -> Result<(), String> {
        notification
            .validate()
            .map_err(|e| format!("invalid_notification: {e}"))?;
        self.send(HubCommand::PublishDeviceNotification {
            notification,
            target,
            reply: None,
        })
    }

    /// Sends a lightweight notification and awaits the list of `Personal` peers it was queued to.
    pub async fn publish_device_notification_checked(
        &self,
        notification: DeviceNotification,
        target: Option<DeviceId>,
    ) -> Result<Vec<DeviceId>, String> {
        notification
            .validate()
            .map_err(|e| format!("invalid_notification: {e}"))?;
        let (tx, rx) = oneshot::channel();
        self.send(HubCommand::PublishDeviceNotification {
            notification,
            target,
            reply: Some(tx),
        })?;
        tokio::time::timeout(Duration::from_secs(5), rx)
            .await
            .map_err(|_| "publishing device notification timed out after 5s".to_owned())?
            .map_err(|_| "hub closed before device notification reply".to_owned())?
    }

    /// Broadcasts (or targets) a notification dismissal to eligible `Personal` peers.
    pub fn dismiss_device_notification(
        &self,
        dismiss: DeviceNotificationDismiss,
        target: Option<DeviceId>,
    ) -> Result<(), String> {
        dismiss
            .validate()
            .map_err(|e| format!("invalid_notification_dismiss: {e}"))?;
        self.send(HubCommand::DismissDeviceNotification {
            dismiss,
            target,
            reply: None,
        })
    }

    /// Sends a notification dismissal and awaits the list of `Personal` peers it was queued to.
    pub async fn dismiss_device_notification_checked(
        &self,
        dismiss: DeviceNotificationDismiss,
        target: Option<DeviceId>,
    ) -> Result<Vec<DeviceId>, String> {
        dismiss
            .validate()
            .map_err(|e| format!("invalid_notification_dismiss: {e}"))?;
        let (tx, rx) = oneshot::channel();
        self.send(HubCommand::DismissDeviceNotification {
            dismiss,
            target,
            reply: Some(tx),
        })?;
        tokio::time::timeout(Duration::from_secs(5), rx)
            .await
            .map_err(|_| "dismissing device notification timed out after 5s".to_owned())?
            .map_err(|_| "hub closed before device notification dismiss reply".to_owned())?
    }
}

/// Running handle for [`DeskHubRuntime`].
#[derive(Debug)]
pub struct DeskHubHandle {
    client: DeskHubClient,
    pub notifications: mpsc::UnboundedReceiver<HubNotification>,
    task: JoinHandle<mpsc::UnboundedReceiver<PlatformEvent>>,
}

impl DeskHubHandle {
    pub fn client(&self) -> DeskHubClient {
        self.client.clone()
    }

    pub fn send(&self, cmd: HubCommand) -> Result<(), String> {
        self.client.send(cmd)
    }

    pub async fn shutdown(self) -> Result<mpsc::UnboundedReceiver<PlatformEvent>, String> {
        let _ = self.client.send(HubCommand::Shutdown);
        self.task
            .await
            .map_err(|e| format!("hub task join error: {e}"))
    }
}

type FileBatch = (Vec<FileEntry>, Vec<(String, PathBuf)>);

enum PeerWireEvent {
    PathUpgradeReady {
        peer_id: DeviceId,
        id: u64,
        ready: bool,
    },
    DirectFilesReady {
        target: DeviceId,
        generation: u64,
        edge: Edge,
        batch: Result<FileBatch, String>,
        reply: oneshot::Sender<Result<usize, String>>,
    },
    FileDrag(file_drag::Event),
    FileClipboard(file_clipboard::Event),
    ClipboardPullSnapshotReady {
        peer_id: DeviceId,
        conn_gen: u64,
        observed_write_epoch: u64,
        request: crate::clipboard_pull::ClipboardPullRequest,
        snapshot: crate::clipboard_pull::LocalClipboardSnapshot,
    },
    LocalClipboardSequenceSampled {
        observed_write_epoch: u64,
        os_seq: Option<u64>,
    },
    Datagram {
        peer_id: DeviceId,
        conn_gen: u64,
        frame: DatagramFrame,
    },
    Control {
        peer_id: DeviceId,
        conn_gen: u64,
        msg: ControlMessage,
    },
    Bulk {
        peer_id: DeviceId,
        conn_gen: u64,
        payload: ReceivedBulkPayload,
    },
    BulkError {
        peer_id: DeviceId,
        conn_gen: u64,
        shelf_payload_id: Option<PayloadId>,
        error: String,
    },
    ShelfProgress {
        peer_id: DeviceId,
        conn_gen: u64,
        payload_id: PayloadId,
        bytes: u64,
    },
    Disconnected {
        peer_id: DeviceId,
        conn_gen: u64,
        reason: String,
    },
    UpgradeExpired {
        peer_id: DeviceId,
        conn_gen: u64,
        reason: String,
    },
    RelayedViewerOfferPrepared {
        nonce: u64,
        peer_id: DeviceId,
        conn_gen: u64,
        request: UspStreamRequest,
        speculative_prewarm: bool,
        reply: oneshot::Sender<Result<u64, String>>,
        prebound_ubr3: Option<PreboundUbr3Relay>,
        ubr3_endpoint: Option<RelayControlEndpoint>,
        ubr3_error: Option<String>,
    },
    RelayedSenderMediaReady {
        peer_id: DeviceId,
        conn_gen: u64,
        setup: RelaySetup,
        udp_port: u16,
        offer_bytes: Vec<u8>,
        prebound_ubr3: Option<PreboundUbr3Relay>,
        ubr3_endpoint: Option<RelayControlEndpoint>,
        ubr3_error: Option<String>,
    },
    Ubr3MediaCircuitRenewed {
        session_id: u64,
        circuit_id: u64,
        result: Result<Option<u32>, ()>,
    },
    LocalDisplayWakeFinished {
        peer_id: DeviceId,
        conn_gen: u64,
        request_id: u64,
        result: Result<unbezel_platform::ScreenPowerState, String>,
    },
    DisplayProfileNegotiated {
        peer_id: DeviceId,
        conn_gen: u64,
        request_id: u64,
        display_index: u32,
        result: Result<DisplayProfileGuard, String>,
    },
    DisplayProfileRestored {
        peer_id: DeviceId,
        conn_gen: u64,
        request_id: u64,
        display_index: u32,
        actual_width: u32,
        actual_height: u32,
        actual_scale_factor: f32,
        error: Option<String>,
    },
    PrivacyCurtainActivated {
        peer_id: DeviceId,
        conn_gen: u64,
        request_seq: u64,
        lock_on_disconnect_armed: bool,
        result: Result<PrivacyCurtainGuard, String>,
    },
    PrivacyCurtainLocallyEscaped {
        peer_id: DeviceId,
        conn_gen: u64,
    },
}

struct ConnectedPeer {
    heartbeat: heartbeat::Heartbeat,
    mobile: Option<mobile::Subscription>,
    table_metadata: bool,
    supports_tasks: bool,
    supports_diagnostics: bool,
    supports_gen_entry_warp: bool,
    supports_mouse_button_at: bool,
    supports_space_sync: bool,
    supports_layout_sync: bool,
    supports_clipboard_inline: bool,
    supports_drag: bool,
    supports_file_clipboard: bool,
    empty_folders: BTreeMap<PayloadId, Vec<String>>,
    supports_screen_state: bool,
    supports_monitors: bool,
    supports_usp_stream: bool,
    supports_wan_p2p: bool,
    supports_wan_p2p_symmetric_v2: bool,
    supports_workspace_v1: bool,
    supports_device_notify: bool,
    supports_input_text: bool,
    supports_wake_on_lan: bool,
    remote_displays: Vec<RemoteDisplayInfo>,
    wol_mac_addrs: Vec<[u8; 6]>,
    echoed_inline_cap_probe: bool,
    notify_gate: notify::PeerNotifyGate,
    table_drops: TableDrops,
    conn_gen: u64,
    connected_at: Instant,
    is_outbound: bool,
    session: PeerSession,
    control: PeerControlTx,
    quic_media_inbox: PeerQuicMediaInbox,
    quic_fallback_offer_sessions: HashSet<u64>,
    relay_offers: RelayOffers,
    entry_warp: EntryWarpTracker,
    last_pointer_rx_at: Option<Instant>,
    last_pointer_tx_at: Option<Instant>,
    last_activity: Instant,
    /// Milliseconds from `connected_at` to the last message that was not merely periodic.
    exchanged_ms: AtomicU64,
    tasks: [JoinHandle<()>; 4],
}

const fn is_heartbeat(msg: &ControlMessage) -> bool {
    matches!(
        msg,
        ControlMessage::Heartbeat { .. } | ControlMessage::HeartbeatAck { .. }
    )
}

/// Repeated on a timer whether or not anything happens.
const fn is_periodic(msg: &ControlMessage) -> bool {
    is_heartbeat(msg) || matches!(msg, ControlMessage::ModifierSync { .. })
}

impl ConnectedPeer {
    fn note_exchange(&self) {
        let at = u64::try_from(self.connected_at.elapsed().as_millis()).unwrap_or(u64::MAX);
        self.exchanged_ms.store(at, Ordering::Relaxed);
    }

    fn exchanged_within(&self, window: Duration, now: Instant) -> bool {
        let at =
            self.connected_at + Duration::from_millis(self.exchanged_ms.load(Ordering::Relaxed));
        now.saturating_duration_since(at) < window
    }

    fn enqueue(
        &self,
        peer_id: &DeviceId,
        msg: ControlMessage,
        wire_tx: &mpsc::UnboundedSender<PeerWireEvent>,
    ) -> Result<(), String> {
        self.enqueue_with_expiry(peer_id, msg, None, wire_tx)
    }

    fn enqueue_with_expiry(
        &self,
        peer_id: &DeviceId,
        msg: ControlMessage,
        expires_at: Option<Instant>,
        wire_tx: &mpsc::UnboundedSender<PeerWireEvent>,
    ) -> Result<(), String> {
        if expires_at.is_some_and(|exp| Instant::now() >= exp) {
            return Err("control message expired before enqueue".to_owned());
        }
        if !is_periodic(&msg) {
            self.note_exchange();
        }
        if let Err(reason) = self.control.try_send_with_expiry(msg, expires_at) {
            if reason == "control message expired before enqueue" {
                return Err(reason);
            }
            if self.control.mark_disconnect_signaled() {
                let _ = wire_tx.send(PeerWireEvent::Disconnected {
                    peer_id: peer_id.clone(),
                    conn_gen: self.conn_gen,
                    reason: reason.clone(),
                });
            }
            self.session.close(&reason);
            return Err(reason);
        }
        Ok(())
    }

    fn abort_all(&self) {
        for task in &self.tasks {
            task.abort();
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ClipboardFetchOrigin {
    Auto,
    Manual,
}

/// Time window within which identical auto-synced clipboard payloads are skipped to prevent
/// repeated OS clipboard rewrites / notification spam from multi-device or OEM bounces.
const AUTO_CLIPBOARD_DEDUP_WINDOW: Duration = Duration::from_secs(5);

#[derive(Debug, Clone)]
struct ServedClipboardDigest {
    write_epoch: u64,
    sequence: u64,
    mime_type: String,
    blake3_hex: String,
}

#[derive(Debug, Default)]
struct ServedClipboardGuard {
    write_epoch: u64,
    active_local_offer: Option<PayloadId>,
    digest: Option<ServedClipboardDigest>,
}

#[derive(Debug, Clone)]
struct MaterializedClipboardDigest {
    mime_type: String,
    blake3_hex: String,
    at: Instant,
}

impl MaterializedClipboardDigest {
    fn matches_auto_dedup(&self, mime_type: &str, blake3_hex: &str, now: Instant) -> bool {
        self.mime_type == mime_type
            && self.blake3_hex == blake3_hex
            && now.saturating_duration_since(self.at) < AUTO_CLIPBOARD_DEDUP_WINDOW
    }
}

struct ClipboardSampleResult {
    observed_gen: u64,
    previous_seq: u64,
    observed_write_epoch: u64,
    expected_sequence: Option<u64>,
    advance_baseline: bool,
    sample: Option<unbezel_platform::LocalClipboardMeta>,
}

struct PendingInlineClipboard {
    offer_id: PayloadId,
    source: DeviceId,
    source_fp: String,
    text: String,
    sensitive: bool,
    expires_at: Instant,
}

#[derive(Clone)]
struct StagedOffer {
    allowed_recipient: Option<(DeviceId, u64)>,
    files: Vec<(String, PathBuf)>,
}

#[derive(Clone)]
struct StagedTableEntry {
    item: SharedTableItem,
    files: Vec<(String, PathBuf)>,
}

struct PendingPeerRpc<T> {
    peer_id: DeviceId,
    deadline: Instant,
    reply: oneshot::Sender<Result<T, String>>,
}

struct PendingDiagRpc {
    peer_id: DeviceId,
    conn_gen: u64,
    deadline: Instant,
    reply: oneshot::Sender<Result<RemoteDiagnosticsResponse, String>>,
}

struct PendingHubPull {
    peer_id: DeviceId,
    deadline: Instant,
    local_path: PathBuf,
    overwrite: OverwritePolicy,
    reply: oneshot::Sender<Result<FileOpResponse, String>>,
}

struct PerfLogState {
    summary_at: Instant,
    pointer_tx: u64,
    pointer_rx: u64,
    datagram_tx_err: u64,
    coalesced_tx_batches: u64,
    coalesced_rx_batches: u64,
    uipi_blocked: u64,
    uipi_notify_at: Option<Instant>,
}

impl PerfLogState {
    fn new(now: Instant) -> Self {
        Self {
            summary_at: now,
            pointer_tx: 0,
            pointer_rx: 0,
            datagram_tx_err: 0,
            coalesced_tx_batches: 0,
            coalesced_rx_batches: 0,
            uipi_blocked: 0,
            uipi_notify_at: None,
        }
    }
}

const MAX_DRAG_PROBE_RETRIES: u8 = 3;
const DRAG_PROBE_RETRY_DELAY: Duration = Duration::from_millis(30);
const DRAG_PROBE_THROTTLE: Duration = Duration::from_millis(50);

#[derive(Debug, Clone, Copy)]
struct PendingDragProbe {
    point: (f32, f32),
    shook: bool,
    deadline: Option<Instant>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ActiveUspViewerEntry {
    session_id: u64,
    display_index: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PendingRelayViewer {
    nonce: u64,
    display_index: u32,
    request_id: u64,
}

struct ActiveUbr3MediaLease {
    peer_id: DeviceId,
    circuit_id: u64,
    endpoint: RelayControlEndpoint,
    installed_at: Instant,
    expires_at: Instant,
    ttl_secs: u32,
    is_viewer: bool,
    renew_in_flight: bool,
    last_renew_attempt: Option<Instant>,
    server_lacks_renew: bool,
}

struct PendingUspCapStart {
    peer_id: DeviceId,
    conn_gen: u64,
    request: UspStreamRequest,
    reply: oneshot::Sender<Result<u64, String>>,
    deadline: Instant,
}

struct PendingClipboardPullMeta {
    digest: String,
    mime_type: String,
    byte_len: u64,
    age_ms: Option<u64>,
}

struct PendingClipboardPull {
    deadline: Instant,
    max_bytes: u64,
    header: Option<PendingClipboardPullMeta>,
    bulk: Option<(String, Vec<u8>)>,
    reply: oneshot::Sender<Result<crate::clipboard_pull::ClipboardPullResult, String>>,
}

/// Persistent multi-peer Desk Space runtime orchestrating arbitrary simultaneous peers.
pub struct DeskHubRuntime {
    personal_desk: Option<screens::Desk>,
    local_device: DeviceInfo,
    engine: DeskEngine,
    effects_buf: Vec<EngineEffect>,
    peers: HashMap<DeviceId, ConnectedPeer>,
    peer_policies: HashMap<DeviceId, PeerAccessPolicy>,
    explicit_crossing_modes: HashMap<DeviceId, CrossingMode>,
    controlling_peer: Option<DeviceId>,
    controlling_peer_label: Option<String>,
    controlling_lease_acquired_ms: u64,
    controlling_last_input_at: Option<Instant>,
    last_busy_sent_at: HashMap<DeviceId, Instant>,
    host_disconnect_cooldown: HashMap<DeviceId, Instant>,
    remembered_positions: HashMap<DeviceId, (f32, f32)>,
    next_conn_gen: u64,
    wire_tx: mpsc::UnboundedSender<PeerWireEvent>,
    capture: Arc<dyn InputCapture>,
    injector: Arc<dyn InputInjector>,
    clipboard: Arc<dyn ClipboardBackend>,
    edge_catcher: Arc<dyn EdgeCatcher>,
    screen_capture: Arc<dyn ScreenCapture>,
    config: HubConfig,
    shared_inbox_dir: Arc<OrderedMutex<PathBuf>>,
    origin: Instant,
    datagram_seq: u32,
    drag: file_drag::State,
    file_clipboard: file_clipboard::State,
    last_clipboard_seq: u64,
    clipboard_write_epoch: u64,
    clipboard_sampled_through: u64,
    clipboard_guard: Arc<OrderedMutex<ServedClipboardGuard>>,
    last_materialized_clipboard: Option<MaterializedClipboardDigest>,
    cb_tx: mpsc::UnboundedSender<ClipboardSampleResult>,
    cb_rx: Option<mpsc::UnboundedReceiver<ClipboardSampleResult>>,
    last_clipboard_offer: Option<PayloadOffer>,
    clipboard_offer_recipients: HashMap<PayloadId, HashSet<DeviceId>>,
    pending_clipboard_fetches: HashMap<(DeviceId, u64, PayloadId, String), ClipboardFetchOrigin>,
    pending_inline_clipboard: Option<PendingInlineClipboard>,
    local_inline_offers: HashMap<PayloadId, String>,
    pending_inline_acks: HashMap<(DeviceId, u64, PayloadId), (Instant, oneshot::Sender<bool>)>,
    pending_legacy_otp_acks: HashMap<(DeviceId, u64, PayloadId), (Instant, oneshot::Sender<bool>)>,
    pending_clipboard_pulls: HashMap<(DeviceId, u64, PayloadId), PendingClipboardPull>,
    next_clipboard_pull_nonce: u64,
    local_clipboard_changed_at: Option<Instant>,
    local_clipboard_os_seq_baselined: bool,
    local_clipboard_observed_os_seq: Option<u64>,
    local_clipboard_observed_meta_seq: Option<u64>,
    local_clipboard_observed_file_seq: Option<u64>,
    shelf_count: usize,
    staged_files: HashMap<PayloadId, StagedOffer>,
    active_shelf_sends: Arc<OrderedMutex<HashSet<(DeviceId, PayloadId)>>>,
    mobile: mobile::Gateway,
    next_table_payload_id: u64,
    local_table_items: HashMap<PayloadId, StagedTableEntry>,
    table_metadata: HashMap<(DeviceId, PayloadId, bool), unbezel_proto::TableMetadata>,
    remote_table_items: HashMap<(DeviceId, PayloadId), SharedTableItem>,
    last_table_sweep_at: Instant,
    drawer_screen: unbezel_platform::DrawerScreen,
    local_left_down: bool,
    drag_start_px: Option<(f32, f32)>,
    #[cfg(windows)]
    drag_monitors: Option<Vec<unbezel_platform::win::DragMonitor>>,
    #[cfg(all(windows, test))]
    test_drag_monitors: Option<Vec<unbezel_platform::win::DragMonitor>>,
    drawer_gesture: DrawerGesture,
    /// Metrics every handshake announces. Later changes are sent after connecting.
    hello_display: DisplaySpec,
    primary_offset: (f32, f32),
    screen_active: bool,
    drag_baseline_token: Option<u64>,
    drag_last_probe_at: Option<Instant>,
    pending_drag_probe: Option<PendingDragProbe>,
    drag_retry_budget: u8,
    drag_confirmed_os_drag: bool,
    table_drawer_open: bool,
    drawer_inside: bool,
    local_modifier_mask: u8,
    next_remote_req_id: u64,
    pending_captures: HashMap<u64, PendingPeerRpc<CapturedScreen>>,
    pending_actions: HashMap<u64, PendingPeerRpc<AgentActionResponse>>,
    pending_ui_trees: HashMap<u64, PendingPeerRpc<UiTreeResponse>>,
    pending_states: HashMap<u64, PendingPeerRpc<AgentStateSnapshot>>,
    task_registry: crate::tasks::Registry,
    pending_tasks: HashMap<u64, PendingPeerRpc<String>>,
    pending_caps: HashMap<u64, PendingPeerRpc<DeviceCapabilityReport>>,
    pending_cmds: HashMap<u64, PendingPeerRpc<RemoteCommandResult>>,
    pending_file_prepares: HashMap<u64, PendingPeerRpc<FileOpResponse>>,
    pending_file_pushes: HashMap<u64, PendingPeerRpc<FileOpResponse>>,
    pending_file_pulls: HashMap<u64, PendingHubPull>,
    pending_diagnostics: HashMap<u64, PendingDiagRpc>,
    pending_wol: HashMap<u64, PendingPeerRpc<WakeOnLanResult>>,
    pending_probes: HashMap<(DeviceId, u64), (Instant, oneshot::Sender<bool>)>,
    next_probe_seq: u64,
    active_cmd_cancels: Arc<OrderedMutex<HashMap<u64, watch::Sender<bool>>>>,
    agent_lease_until: Option<Instant>,
    flight: FlightRecorder,
    log_store: Arc<UnbezelLogStore>,
    perf_state: PerfLogState,
    usp_streams: UspStreamManager,
    last_local_cursor_px: Option<(f32, f32)>,
    active_usp_viewers: HashMap<DeviceId, ActiveUspViewerEntry>,
    active_ubr3_media_leases: HashMap<u64, ActiveUbr3MediaLease>,
    relayed_offer_nonce: u64,
    in_flight_relayed_offers: HashMap<DeviceId, PendingRelayViewer>,
    usp_prewarm_pending_nonces: HashMap<DeviceId, u64>,
    usp_prewarm_sessions: HashMap<DeviceId, u64>,
    usp_prewarm_retreat_deadlines: HashMap<DeviceId, (u64, Instant)>,
    pending_usp_cap_starts: HashMap<DeviceId, PendingUspCapStart>,
    active_drag_edge_approach: Option<(DeviceId, Edge, f32, f32, usize)>,
    edge_approach_active: HashMap<usize, (DeviceId, Edge, Instant, f32)>,
    edge_approach_burst: HashMap<usize, (DeviceId, Instant, u32, Instant, Instant)>,
    last_published_slide_stacks: BTreeMap<usize, Vec<DeviceId>>,
    last_pointer_clock_skew_ms: Option<i64>,
    last_host_control_status: Option<HostControlStatus>,
    dormant_peers: HashMap<DeviceId, workspace::DormantPeer>,
    /// Collision-safe spatial `DeviceId` -> lowercase 64-hex fingerprint map for offline Personal
    /// Space placeholders currently projected into `self.engine`.
    offline_peer_fingerprints: HashMap<DeviceId, String>,
    last_seen_geometries: HashMap<String, (DisplaySpec, Vec<unbezel_proto::MonitorRect>)>,
    explicit_slide_override_active: bool,
    auto_alt_slide_override: bool,
    next_wake_req_id: u64,
    next_display_profile_req_id: u64,
    path_upgrades: HashMap<DeviceId, path_upgrade::PathUpgrade>,
    next_path_upgrade_id: u64,
    pending_wakes: HashMap<DeviceId, workspace::PendingWakeRequest>,
    pending_dormant_slide_display: HashMap<DeviceId, u32>,
    active_display_profiles: HashMap<(DeviceId, u32), workspace::ActiveDisplayProfile>,
    active_privacy_curtain: Option<workspace::ActivePrivacyCurtain>,
    privacy_curtain_req_seq: u64,
    pending_privacy_curtain: Option<(DeviceId, u64)>,
    remote_privacy_states: HashMap<DeviceId, PrivacyCurtainState>,
    had_remote_control_peers: HashSet<DeviceId>,
    locally_escaped_peers: HashSet<DeviceId>,
    #[cfg(test)]
    test_lock_screen_calls: Arc<std::sync::atomic::AtomicUsize>,
    #[cfg(test)]
    test_display_profile_restore_calls: Arc<OrderedMutex<Vec<Option<DeviceId>>>>,
    notify_tx: mpsc::UnboundedSender<HubNotification>,
}

impl std::fmt::Debug for DeskHubRuntime {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DeskHubRuntime")
            .field("local", &self.local_device.id)
            .field("peers", &self.peers.len())
            .field("focus", self.engine.focus())
            .finish_non_exhaustive()
    }
}

/// The deep central target stays aligned with the docked panel. A shallow
/// strip additionally catches a file dragged straight up on a wide screen.
#[cfg(any(windows, test))]
fn top_drop_fraction(size: (f32, f32), point: (f32, f32), scale: f32) -> Option<f32> {
    let (w, h) = size;
    let (x, y) = point;
    if !(0.0..w).contains(&x) || !(0.0..h).contains(&y) {
        return None;
    }
    if in_drag_zone(w, h, x - w * 0.5, y, 300.0, scale) {
        Some(0.5)
    } else if y <= 32.0 * scale {
        Some(x / w)
    } else {
        None
    }
}

fn in_drag_zone(span: f32, perpendicular: f32, offset: f32, depth: f32, half_span: f32, scale: f32) -> bool {
    offset.abs() <= (half_span * scale).min(span * 0.30)
        && depth <= (200.0 * scale).min(perpendicular * 0.25)
}

// Pointer coordinates on macOS are already in points, as are the display bounds.
fn near_drawer(edge: Edge, display: DisplaySpec, x: f32, y: f32, dragging: bool) -> bool {
    let w = display.pixel_width as f32;
    let h = display.pixel_height as f32;
    if !(0.0..w).contains(&x) || !(0.0..h).contains(&y) {
        return false;
    }
    let scale = if cfg!(target_os = "macos") {
        1.0
    } else {
        display.scale_factor.max(1.0)
    };
    let (offset, depth) = match edge {
        Edge::Top => (x - w / 2.0, y),
        Edge::Bottom => (x - w / 2.0, h - y),
        Edge::Left => (y - h / 2.0, x),
        Edge::Right => (y - h / 2.0, w - x),
    };
    let inset = match edge {
        Edge::Top if cfg!(target_os = "macos") => 28.0,
        Edge::Bottom if !cfg!(windows) => 52.0,
        _ => 0.0,
    };
    if !dragging {
        return offset.abs() <= 48.0 * scale && depth <= (inset + 10.0) * scale;
    }

    // Aim for the future drop surface, leaving a margin inside its 680 × 408
    // (side: 452 × 556) frame. Keep the corners clear on smaller displays.
    let (span, perpendicular, half_span) = match edge {
        Edge::Top | Edge::Bottom => (w, h, 300.0),
        Edge::Left | Edge::Right => (h, w, 240.0),
    };
    in_drag_zone(span, perpendicular, offset, depth - inset * scale, half_span, scale)
}

impl DeskHubRuntime {
    #[allow(clippy::too_many_lines, clippy::type_complexity)]
    fn build(
        local_device: DeviceInfo,
        services: PlatformServices,
        config: HubConfig,
    ) -> Result<
        (
            Self,
            DeskHubClient,
            mpsc::UnboundedReceiver<HubCommand>,
            mpsc::UnboundedReceiver<PeerWireEvent>,
            mpsc::UnboundedReceiver<HubNotification>,
        ),
        String,
    > {
        let mut layout = SpaceLayout::new();
        layout
            .add_device(PlacedDevice::new(local_device.clone(), 0.0, 0.0))
            .map_err(|e| e.to_string())?;
        let mut engine = DeskEngine::new(
            local_device.id.clone(),
            layout,
            config.engine_config.clone(),
        )
        .map_err(|e| e.to_string())?;
        if config.workspace_mode != WorkspaceMode::Desk {
            let _ = engine.set_workspace_mode(config.workspace_mode);
        }

        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let (notify_tx, notify_rx) = mpsc::unbounded_channel();
        let (wire_tx, wire_rx) = mpsc::unbounded_channel();

        let client = DeskHubClient {
            pin: None,
            cmd_tx,
            local_device: local_device.clone(),
            next_req_id: Arc::new(AtomicU64::new(0)),
        };

        let now = Instant::now();
        let log_store = config
            .log_store
            .clone()
            .unwrap_or_else(|| Arc::new(UnbezelLogStore::in_memory_only()));
        let drag_baseline_token = services.capture.drag_pasteboard_token();
        let use_null_audio_sink = config.usp_capture_mode == UspCaptureMode::Synthetic;
        let wan_stun_server = config.wan_stun_server;
        let wan_relay_server = config.wan_relay_server;
        let (cb_tx, cb_rx) = mpsc::unbounded_channel::<ClipboardSampleResult>();
        let runtime = Self {
            personal_desk: config.personal_space.clone().map(|space| screens::Desk::start(space, notify_tx.clone())),
            drawer_screen: unbezel_platform::DrawerScreen::query(local_device.display),
            hello_display: local_device.display,
            primary_offset: (0., 0.),
            screen_active: true,
            local_device,
            engine,
            effects_buf: Vec::with_capacity(32),
            peers: HashMap::new(),
            peer_policies: HashMap::new(),
            explicit_crossing_modes: HashMap::new(),
            controlling_peer: None,
            controlling_peer_label: None,
            controlling_lease_acquired_ms: 0,
            controlling_last_input_at: None,
            last_busy_sent_at: HashMap::new(),
            host_disconnect_cooldown: HashMap::new(),
            remembered_positions: HashMap::new(),
            next_conn_gen: 0,
            wire_tx,
            capture: services.capture,
            injector: services.injector,
            clipboard: services.clipboard,
            edge_catcher: services.edge_catcher,
            screen_capture: services.screen_capture,
            shared_inbox_dir: Arc::new(OrderedMutex::new(
                config.inbox_dir.clone(),
                LockRank::SESSION_STATE,
                "DeskHubRuntime::shared_inbox_dir",
            )),
            config,
            origin: now,
            datagram_seq: 0,
            drag: file_drag::State::default(),
            file_clipboard: file_clipboard::State::default(),
            last_clipboard_seq: 0,
            clipboard_write_epoch: 0,
            clipboard_sampled_through: 0,
            clipboard_guard: Arc::new(OrderedMutex::new(
                ServedClipboardGuard::default(),
                LockRank::LEAF,
                "DeskHubRuntime::clipboard_guard",
            )),
            last_materialized_clipboard: None,
            cb_tx,
            cb_rx: Some(cb_rx),
            last_clipboard_offer: None,
            clipboard_offer_recipients: HashMap::new(),
            pending_clipboard_fetches: HashMap::new(),
            pending_inline_clipboard: None,
            local_inline_offers: HashMap::new(),
            pending_inline_acks: HashMap::new(),
            pending_legacy_otp_acks: HashMap::new(),
            pending_clipboard_pulls: HashMap::new(),
            next_clipboard_pull_nonce: 1,
            local_clipboard_changed_at: None,
            local_clipboard_os_seq_baselined: false,
            local_clipboard_observed_os_seq: None,
            local_clipboard_observed_meta_seq: None,
            local_clipboard_observed_file_seq: None,
            shelf_count: 0,
            staged_files: HashMap::new(),
            active_shelf_sends: Arc::new(OrderedMutex::new(
                HashSet::new(),
                LockRank::SESSION_STATE,
                "DeskHubRuntime::active_shelf_sends",
            )),
            mobile: mobile::Gateway::default(),
            next_table_payload_id: 2_000_000,
            local_table_items: HashMap::new(),
            table_metadata: HashMap::new(),
            remote_table_items: HashMap::new(),
            last_table_sweep_at: now,
            local_left_down: false,
            drag_start_px: None,
            #[cfg(windows)]
            drag_monitors: None,
            #[cfg(all(windows, test))]
            test_drag_monitors: None,
            drawer_gesture: DrawerGesture::default(),
            drag_baseline_token,
            drag_last_probe_at: None,
            pending_drag_probe: None,
            drag_retry_budget: 0,
            drag_confirmed_os_drag: false,
            table_drawer_open: false,
            drawer_inside: false,
            local_modifier_mask: 0,
            next_remote_req_id: 0,
            pending_captures: HashMap::new(),
            pending_actions: HashMap::new(),
            pending_ui_trees: HashMap::new(),
            pending_states: HashMap::new(),
            task_registry: crate::tasks::Registry::default(),
            pending_tasks: HashMap::new(),
            pending_caps: HashMap::new(),
            pending_cmds: HashMap::new(),
            pending_file_prepares: HashMap::new(),
            pending_file_pushes: HashMap::new(),
            pending_file_pulls: HashMap::new(),
            pending_diagnostics: HashMap::new(),
            pending_wol: HashMap::new(),
            pending_probes: HashMap::new(),
            next_probe_seq: 1,
            active_cmd_cancels: Arc::new(OrderedMutex::new(
                HashMap::new(),
                LockRank::SESSION_STATE,
                "DeskHubRuntime::active_cmd_cancels",
            )),
            agent_lease_until: None,
            flight: FlightRecorder::with_default_capacity(),
            log_store: Arc::clone(&log_store),
            perf_state: PerfLogState::new(now),
            usp_streams: {
                let mut mgr = UspStreamManager::new(notify_tx.clone());
                mgr.set_use_null_audio_sink(use_null_audio_sink);
                mgr.set_wan_config(wan_stun_server, wan_relay_server);
                mgr.set_log_store(log_store);
                crate::watchdog::bind_stall_trace_recorder(Arc::downgrade(&mgr.diag().trace_arc()));
                mgr
            },
            last_local_cursor_px: None,
            active_usp_viewers: HashMap::new(),
            active_ubr3_media_leases: HashMap::new(),
            relayed_offer_nonce: 0,
            in_flight_relayed_offers: HashMap::new(),
            usp_prewarm_pending_nonces: HashMap::new(),
            usp_prewarm_sessions: HashMap::new(),
            usp_prewarm_retreat_deadlines: HashMap::new(),
            pending_usp_cap_starts: HashMap::new(),
            active_drag_edge_approach: None,
            edge_approach_active: HashMap::new(),
            edge_approach_burst: HashMap::new(),
            last_published_slide_stacks: BTreeMap::new(),
            last_pointer_clock_skew_ms: None,
            last_host_control_status: None,
            dormant_peers: HashMap::new(),
            offline_peer_fingerprints: HashMap::new(),
            last_seen_geometries: HashMap::new(),
            explicit_slide_override_active: false,
            auto_alt_slide_override: false,
            next_wake_req_id: 1_u64 << 32,
            next_display_profile_req_id: 0,
            path_upgrades: HashMap::new(),
            next_path_upgrade_id: 0,
            pending_wakes: HashMap::new(),
            pending_dormant_slide_display: HashMap::new(),
            active_display_profiles: HashMap::new(),
            active_privacy_curtain: None,
            privacy_curtain_req_seq: 0,
            pending_privacy_curtain: None,
            remote_privacy_states: HashMap::new(),
            had_remote_control_peers: HashSet::new(),
            locally_escaped_peers: HashSet::new(),
            #[cfg(test)]
            test_lock_screen_calls: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            #[cfg(test)]
            test_display_profile_restore_calls: Arc::new(OrderedMutex::new(
                Vec::new(),
                LockRank::LEAF,
                "DeskHubRuntime::test_display_profile_restore_calls",
            )),
            notify_tx,
        };
        Ok((runtime, client, cmd_rx, wire_rx, notify_rx))
    }

    /// Spawns a persistent multi-peer hub runtime onto the current Tokio runtime.
    pub fn spawn(
        local_device: DeviceInfo,
        services: PlatformServices,
        plat_rx: mpsc::UnboundedReceiver<PlatformEvent>,
        config: HubConfig,
    ) -> Result<DeskHubHandle, String> {
        let (runtime, client, cmd_rx, wire_rx, notify_rx) =
            Self::build(local_device, services, config)?;

        let task = tokio::spawn(runtime.run_loop(plat_rx, cmd_rx, wire_rx));

        Ok(DeskHubHandle {
            client,
            notifications: notify_rx,
            task,
        })
    }

    #[allow(clippy::too_many_lines)]
    async fn run_loop(
        mut self,
        mut plat_rx: mpsc::UnboundedReceiver<PlatformEvent>,
        mut cmd_rx: mpsc::UnboundedReceiver<HubCommand>,
        mut wire_rx: mpsc::UnboundedReceiver<PeerWireEvent>,
    ) -> mpsc::UnboundedReceiver<PlatformEvent> {
        let mut hb_tick = time::interval(self.config.heartbeat_interval);
        hb_tick.set_missed_tick_behavior(MissedTickBehavior::Skip);

        let mut upgrade_tick = time::interval(path_upgrade::POLL_INTERVAL);
        upgrade_tick.set_missed_tick_behavior(MissedTickBehavior::Skip);

        let mut cb_tick = time::interval(Duration::from_millis(300));
        cb_tick.set_missed_tick_behavior(MissedTickBehavior::Skip);
        let mut cb_rx = self
            .cb_rx
            .take()
            .expect("DeskHubRuntime::run called at most once");
        let cb_inflight = Arc::new(AtomicBool::new(false));

        // Project persisted Personal Space members (including offline placeholders) immediately on
        // startup so the 2D canvas opens with stable coordinates and real last-known geometry.
        self.project_screens(false);
        let initial_peers = self.build_peer_snapshots();
        if !initial_peers.is_empty() {
            let _ = self
                .notify_tx
                .send(HubNotification::LayoutChanged(initial_peers));
        }

        let mut space_watcher = self.personal_desk.as_ref().map(|d| d.space().watch());

        loop {
            tokio::select! {
                Some(ev) = plat_rx.recv() => {
                    let mut current = Some(ev);
                    while let Some(item) = current.take() {
                        let (coalesced, next, merged) =
                            coalesce_platform_event_with_count(item, &mut plat_rx);
                        self.flight.record_coalesced_batch(merged);
                        self.handle_platform_event(coalesced).await;
                        current = next;
                    }
                }
                Some(cmd) = cmd_rx.recv() => {
                    if matches!(&cmd, HubCommand::AddPeer { session, .. } if session.personal_link().is_some()) {
                        cb_tick.reset_immediately();
                    }
                    if self.handle_command(cmd).await {
                        break;
                    }
                }
                Some(wire) = wire_rx.recv() => {
                    let mut current = Some(wire);
                    let mut steps = 0usize;
                    while let Some(item) = current.take() {
                        current = self.handle_wire_event_coalesced(item, &mut wire_rx).await;
                        steps += 1;
                        if steps >= 16 {
                            if let Some(rem) = current.take() {
                                self.handle_wire_event(rem).await;
                            }
                            break;
                        }
                    }
                }
                Some(result) = cb_rx.recv() => {
                    // Discard stale poll/event metadata samples if a remote clipboard write
                    // occurred while the blocking metadata inspection was in flight (on
                    // macOS/Windows, echo-suppressed writes leave `last_clipboard_seq` unchanged).
                    if result.observed_write_epoch == self.clipboard_write_epoch {
                        let matches_expected = result.expected_sequence.is_none_or(|expected| {
                            result
                                .sample
                                .as_ref()
                                .is_some_and(|meta| meta.sequence == expected)
                        });
                        if matches_expected {
                            if result.expected_sequence.is_some() && result.advance_baseline {
                                self.clipboard_sampled_through =
                                    self.clipboard_sampled_through.max(result.observed_gen);
                            }
                            // The first poll sample after a signed connection establishes a
                            // baseline. Existing peers still receive a new local copy.
                            if let Some(meta) = result.sample
                                && result.previous_seq == self.last_clipboard_seq
                                && !self.peers.is_empty()
                                && self.config.device_mode != DeviceMode::Shared
                            {
                                self.publish_local_clipboard_change(
                                    meta.sequence,
                                    meta.mime_types,
                                    meta.total_bytes,
                                    false,
                                );
                            }
                            if result.expected_sequence.is_none() && result.advance_baseline {
                                self.clipboard_sampled_through =
                                    self.clipboard_sampled_through.max(result.observed_gen);
                            }
                        }
                    }
                }
                _ = cb_tick.tick(), if self.config.poll_local_clipboard && self.config.device_mode != DeviceMode::Shared && (!self.peers.is_empty() || self.is_desktop_host()) => {
                    if !self.peers.is_empty() {
                        self.poll_file_clipboard();
                        if cb_inflight
                            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                            .is_ok()
                        {
                            let clipboard = Arc::clone(&self.clipboard);
                            let tx = self.cb_tx.clone();
                            let wire_tx = self.wire_tx.clone();
                            let observed_gen = self.next_conn_gen;
                            let previous_seq = self.last_clipboard_seq;
                            let observed_write_epoch = self.clipboard_write_epoch;
                            let inflight = Arc::clone(&cb_inflight);
                            tokio::spawn(async move {
                                let (os_seq, res) = tokio::task::spawn_blocking(move || {
                                    let seq = clipboard.local_clipboard_sequence();
                                    let meta = clipboard.read_local_meta();
                                    (seq, meta)
                                })
                                .await
                                .map_or((None, Err(())), |(seq, meta)| (seq, meta.map_err(|_| ())));
                                inflight.store(false, Ordering::Release);
                                let _ = wire_tx.send(PeerWireEvent::LocalClipboardSequenceSampled {
                                    observed_write_epoch,
                                    os_seq,
                                });
                                if let Ok(sample) = res {
                                    let _ = tx.send(ClipboardSampleResult {
                                        observed_gen,
                                        previous_seq,
                                        observed_write_epoch,
                                        expected_sequence: None,
                                        advance_baseline: true,
                                        sample,
                                    });
                                }
                            });
                        }
                    } else if cb_inflight
                        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                        .is_ok()
                    {
                        let clipboard = Arc::clone(&self.clipboard);
                        let wire_tx = self.wire_tx.clone();
                        let observed_write_epoch = self.clipboard_write_epoch;
                        let inflight = Arc::clone(&cb_inflight);
                        tokio::spawn(async move {
                            let os_seq = tokio::task::spawn_blocking(move || {
                                clipboard.local_clipboard_sequence()
                            })
                            .await
                            .ok()
                            .flatten();
                            inflight.store(false, Ordering::Release);
                            let _ = wire_tx.send(PeerWireEvent::LocalClipboardSequenceSampled {
                                observed_write_epoch,
                                os_seq,
                            });
                        });
                    }
                }
                () = async {
                    if let Some(ref mut watcher) = space_watcher {
                        let _ = watcher.changed().await;
                    }
                }, if space_watcher.is_some() => {
                    self.poll_screens();
                }
                _ = upgrade_tick.tick(), if !self.path_upgrades.is_empty() => {
                    self.poll_path_upgrades();
                }
                _ = hb_tick.tick(), if !self.peers.is_empty() => {
                    self.poll_screens();
                    self.handle_heartbeat_tick();
                }
                () = async {
                    if let Some(deadline) = self.pending_drag_probe.and_then(|p| p.deadline) {
                        time::sleep_until(tokio::time::Instant::from_std(deadline)).await;
                    }
                }, if self.pending_drag_probe.and_then(|p| p.deadline).is_some() => {
                    self.handle_pending_drag_probe(true);
                }
                () = async {
                    if let Some(deadline) = self.next_prewarm_retreat_deadline() {
                        time::sleep_until(tokio::time::Instant::from_std(deadline)).await;
                    }
                }, if !self.usp_prewarm_retreat_deadlines.is_empty() => {
                    self.flush_prewarm_retreat_deadlines();
                }
                () = async {
                    if let Some(deadline) = self.next_pending_usp_cap_start_deadline() {
                        time::sleep_until(tokio::time::Instant::from_std(deadline)).await;
                    }
                }, if !self.pending_usp_cap_starts.is_empty() => {
                    self.flush_pending_usp_cap_starts();
                }
                () = async {
                    if let Some(deadline) = self.usp_streams.next_keep_warm_deadline() {
                        time::sleep_until(tokio::time::Instant::from_std(deadline)).await;
                    }
                }, if self.usp_streams.next_keep_warm_deadline().is_some() => {
                    self.flush_expired_keep_warms();
                }
                () = async {
                    if let Some(deadline) = self.next_pending_wake_deadline() {
                        time::sleep_until(tokio::time::Instant::from_std(deadline)).await;
                    }
                }, if !self.pending_wakes.is_empty() => {
                    self.sweep_expired_pending_wakes(Instant::now());
                }
                () = async {
                    if let Some(wakeup_ms) = self.engine.next_edge_dwell_wakeup_ms() {
                        let deadline =
                            self.origin + Duration::from_millis(wakeup_ms.saturating_add(1));
                        time::sleep_until(tokio::time::Instant::from_std(deadline)).await;
                    }
                }, if self.engine.next_edge_dwell_wakeup_ms().is_some() => {
                    let now_ms = self.now_ms();
                    self.dispatch_engine(EngineInput::Tick { now_ms });
                }
            }
        }

        self.shutdown_all_peers();
        plat_rx
    }

    fn add_peer(
        &mut self,
        session: PeerSession,
        preferred_edge: Option<Edge>,
        origin_mm: Option<(f32, f32)>,
    ) {
        self.install_peer(session, preferred_edge, origin_mm, None);
    }

    /// `first` goes out before any other message on this connection.
    #[allow(clippy::too_many_lines)]
    fn install_peer(
        &mut self,
        session: PeerSession,
        preferred_edge: Option<Edge>,
        origin_mm: Option<(f32, f32)>,
        first: Option<ControlMessage>,
    ) {
        if session.table_only() {
            session.close("table links cannot enter a desk");
            return;
        }
        let mut remote_device = session.remote_device().clone();
        let peer_id = remote_device.id.clone();
        if self.peers.get(&peer_id).is_some_and(|p| {
            (session.personal_link().is_some() || p.session.personal_link().is_some())
                && p.session.remote_fingerprint() != session.remote_fingerprint()
        }) {
            session.close("duplicate device name with different identity");
            return;
        }
        if peer_id == self.local_device.id {
            session.close("self connection ignored");
            return;
        }
        // Enforce Pocket role for peers without input_control (e.g. CircleMember / family devices)
        // so accidental edge crossing into their screen is impossible at the DeskEngine level.
        let policy = self.effective_peer_policy(&peer_id);
        if !policy.input_control {
            remote_device.role = DeviceRole::Pocket;
        }

        let now = Instant::now();
        let now_ms = self.now_ms();
        let incoming_is_outbound = session.is_outbound();
        if self.resolve_existing_peer_on_add(&peer_id, incoming_is_outbound, now, now_ms, &session)
        {
            return;
        }

        let signed = session.personal_link().is_some() && self.personal_desk.is_some();
        let saved = if signed {
            None
        } else {
            origin_mm.or_else(|| self.remembered_positions.get(&peer_id).copied())
        };
        let placement_res = if let Some((ox, oy)) = saved {
            self.engine
                .upsert_peer_device(PlacedDevice::new(remote_device.clone(), ox, oy), now_ms)
                .map(|()| PlacedDevice::new(remote_device.clone(), ox, oy))
        } else {
            let edge = self.choose_free_edge(preferred_edge.unwrap_or(self.config.default_edge));
            let align = default_alignment_for_edge(edge);
            self.engine
                .place_or_move_peer_relative(remote_device.clone(), edge, align, now_ms)
        };

        let placed = match placement_res {
            Ok(p) => p,
            Err(e) => {
                let _ = self.notify_tx.send(HubNotification::Warning(format!(
                    "无法将设备 `{peer_id}` 加入桌面拓扑: {e}"
                )));
                session.close("layout error");
                return;
            }
        };
        if !signed {
            self.remembered_positions
                .insert(peer_id.clone(), (placed.origin_x_mm, placed.origin_y_mm));
        }

        // A replacement connection must advertise its own monitor list.
        if !placed.monitors().is_empty() {
            let _ = self.engine.update_device_display(&peer_id, remote_device.display);
        }
        self.next_conn_gen = self.next_conn_gen.wrapping_add(1);
        self.engine.set_idle_timeout(&peer_id, None);
        let conn_gen = self.next_conn_gen;

        let table_drops = TableDrops::default();
        let quic_media_inbox = PeerQuicMediaInbox::new();
        let [dg_task, ctrl_task, bulk_task] = spawn_peer_readers(
            peer_id.clone(),
            conn_gen,
            session.clone(),
            Arc::clone(&self.shared_inbox_dir),
            table_drops.clone(),
            quic_media_inbox.clone(),
            self.flight.bulk_bytes_rx_counter(),
            self.wire_tx.clone(),
        );
        let (control, writer_task) = spawn_peer_control_writer(session.clone(), {
            let wire_tx = self.wire_tx.clone();
            let peer_id = peer_id.clone();
            move |reason| {
                let _ = wire_tx.send(PeerWireEvent::Disconnected {
                    peer_id,
                    conn_gen,
                    reason,
                });
            }
        });

        if let Some(first) = first {
            let _ = control.try_send(first);
        }

        let initial_rtt = session.rtt();
        let rtt_ms = initial_rtt.as_secs_f64() * 1000.0;
        let remote_addr_str = session.remote_addr().to_string();
        let used_0rtt = session.used_zero_rtt();
        let connection_path = session.connection_path();
        let is_wan = connection_path.is_wan();
        let was_dormant = self.dormant_peers.contains_key(&peer_id);
        let peer_fp_lower = session.peer_key().to_ascii_lowercase();
        let initial_monitors = self
            .engine
            .layout()
            .get(&peer_id)
            .map_or_default(|p| p.monitors().to_vec());
        self.last_seen_geometries
            .insert(peer_fp_lower, (remote_device.display, initial_monitors));
        let physical_capable = policy.input_control && remote_device.role.accepts_edge_crossing();

        // Keep any preserved RAII display profile / privacy curtain bound to the new generation
        // across seamless connection-path upgrades (Relay -> DirectWan -> DirectLan).
        for ((id, _), entry) in &mut self.active_display_profiles {
            if *id == peer_id {
                entry.conn_gen = conn_gen;
            }
        }
        if let Some(ref mut curtain) = self.active_privacy_curtain
            && curtain.peer_id == peer_id
        {
            curtain.conn_gen = conn_gen;
        }
        if let Some(pending) = self.pending_usp_cap_starts.get_mut(&peer_id) {
            pending.conn_gen = conn_gen;
        }
        self.on_peer_connected_for_pending_wake(&peer_id, now);

        self.flight.observe_peer_rtt(peer_id.as_str(), rtt_ms);
        let conn_detail = format!(
            "connected {} via {remote_addr_str} (gen={conn_gen}, rtt={rtt_ms:.2}ms, 0rtt={used_0rtt})",
            if incoming_is_outbound { "outbound" } else { "inbound" }
        );
        self.flight.record_event(
            now_ms,
            FlightEventKind::PeerConnected,
            Some(peer_id.as_str()),
            conn_detail.clone(),
        );
        self.log_store.record(
            "info",
            "hub",
            format!("peer `{peer_id}` {conn_detail}"),
        );

        for recipients in self.clipboard_offer_recipients.values_mut() {
            recipients.remove(&peer_id);
        }
        let is_v4 = session.is_protocol_v4();
        let is_personal_link = session.personal_link().is_some();
        let remote_caps = if is_v4 {
            session.remote_capabilities()
        } else {
            ControlCapabilities::NONE
        };
        let negotiated_caps = if is_v4 {
            session.negotiated_capabilities()
        } else {
            ControlCapabilities::NONE
        };
        let mut peer_heartbeat = heartbeat::Heartbeat::new(now);
        peer_heartbeat.negotiated =
            is_v4 && negotiated_caps.contains(ControlCapabilities::IDLE_HEARTBEAT);
        let v4_idle_heartbeat = peer_heartbeat.negotiated;
        let v4_supports_monitors =
            is_v4 && is_personal_link && remote_caps.contains(ControlCapabilities::MULTI_MONITOR);
        let v4_supports_wan_p2p =
            is_v4 && is_personal_link && remote_caps.contains(ControlCapabilities::WAN_P2P);
        let v4_supports_wan_p2p_symmetric_v2 = is_v4
            && is_personal_link
            && negotiated_caps.contains(ControlCapabilities::WAN_P2P_SYMMETRIC_V2);
        let v4_supports_space_sync =
            is_v4 && !is_personal_link && remote_caps.contains(ControlCapabilities::SPACE_SYNC);
        let v4_supports_layout_sync =
            is_v4 && remote_caps.contains(ControlCapabilities::LAYOUT_SYNC);
        let v4_supports_screen_state =
            is_v4 && remote_caps.contains(ControlCapabilities::SCREEN_STATE);
        let v4_supports_usp_stream = is_v4 && remote_caps.contains(ControlCapabilities::USP_STREAM);
        let v4_supports_workspace_v1 =
            is_v4 && remote_caps.contains(ControlCapabilities::WORKSPACE_V1);
        let v4_supports_input_text =
            is_v4 && negotiated_caps.contains(ControlCapabilities::INPUT_TEXT);
        let v4_supports_wake_on_lan =
            is_v4 && is_personal_link && negotiated_caps.contains(ControlCapabilities::WAKE_ON_LAN);
        let v4_remote_displays = session
            .remote_capability_tlv(TLV_TAG_DISPLAY_METADATA)
            .and_then(|raw| decode_display_metadata_tlv(raw).ok())
            .unwrap_or_default();
        let v4_wol_mac_addrs = session
            .remote_capability_tlv(TLV_TAG_WOL_MAC_ADDRS)
            .and_then(|raw| decode_wol_macs_tlv(raw).ok())
            .unwrap_or_default();
        let v4_full_fp_hex = v4_supports_wan_p2p.then(|| session.remote_fingerprint().full_hex());

        self.peers.insert(
            peer_id.clone(),
            ConnectedPeer {
                heartbeat: peer_heartbeat,
                mobile: (is_v4 && remote_caps.contains(ControlCapabilities::MOBILE_TABLE))
                    .then(mobile::Subscription::default),
                table_metadata: is_v4 && remote_caps.contains(ControlCapabilities::TABLE_METADATA),
                supports_tasks: is_v4 && remote_caps.contains(ControlCapabilities::TASKS),
                supports_diagnostics: is_v4
                    && remote_caps.contains(ControlCapabilities::DIAGNOSTICS),
                supports_gen_entry_warp: is_v4
                    && remote_caps.contains(ControlCapabilities::ENTRY_WARP),
                supports_mouse_button_at: is_v4
                    && remote_caps.contains(ControlCapabilities::MOUSE_BUTTON_AT),
                supports_space_sync: v4_supports_space_sync,
                supports_layout_sync: v4_supports_layout_sync,
                supports_clipboard_inline: is_v4
                    && remote_caps.contains(ControlCapabilities::CLIPBOARD_INLINE),
                supports_drag: is_v4 && remote_caps.contains(ControlCapabilities::FILE_DRAG),
                supports_file_clipboard: is_v4
                    && remote_caps.contains(ControlCapabilities::FILE_CLIPBOARD),
                empty_folders: BTreeMap::new(),
                supports_screen_state: v4_supports_screen_state,
                supports_monitors: false,
                supports_usp_stream: v4_supports_usp_stream,
                supports_wan_p2p: v4_supports_wan_p2p,
                supports_wan_p2p_symmetric_v2: v4_supports_wan_p2p_symmetric_v2,
                supports_workspace_v1: v4_supports_workspace_v1,
                supports_device_notify: is_v4
                    && remote_caps.contains(ControlCapabilities::DEVICE_NOTIFY),
                supports_input_text: v4_supports_input_text,
                supports_wake_on_lan: v4_supports_wake_on_lan,
                remote_displays: v4_remote_displays,
                wol_mac_addrs: v4_wol_mac_addrs,
                echoed_inline_cap_probe: false,
                notify_gate: notify::PeerNotifyGate::new(now),
                table_drops,
                conn_gen,
                connected_at: now,
                is_outbound: incoming_is_outbound,
                session,
                control,
                quic_media_inbox,
                quic_fallback_offer_sessions: HashSet::new(),
                relay_offers: RelayOffers::default(),
                entry_warp: EntryWarpTracker::default(),
                last_pointer_rx_at: None,
                last_pointer_tx_at: None,
                last_activity: now,
                exchanged_ms: AtomicU64::new(0),
                tasks: [dg_task, ctrl_task, bulk_task, writer_task],
            },
        );
        if v4_idle_heartbeat {
            self.engine
                .set_idle_timeout(&peer_id, Some(heartbeat::IDLE_TIMEOUT_MS));
        }

        // The new connection reports a dark screen again if it still is.
        self.engine.set_screen_asleep(&peer_id, false);
        self.engine.set_peer_physical_capable(&peer_id, physical_capable);
        if was_dormant {
            self.dispatch_engine(EngineInput::SetPeerReachable {
                device: peer_id.clone(),
                reachable: true,
            });
        }
        self.engine.set_active_timeout(
            &peer_id,
            is_wan.then(|| relayed_active_heartbeat_timeout_ms(initial_rtt)),
        );
        // WAN peers (both Relay and P2P DirectWan) default to `SlideScreen` so users never
        // accidentally push the cursor across a physical monitor edge onto a remote screen;
        // direct LAN peers default to seamless `Physical` crossing unless configured otherwise.
        let default_crossing_mode = self
            .explicit_crossing_modes
            .get(&peer_id)
            .copied()
            .unwrap_or(if is_wan {
                CrossingMode::SlideScreen
            } else {
                CrossingMode::Physical
            });
        self.dispatch_engine(EngineInput::SetPeerCrossingMode {
            device: peer_id.clone(),
            mode: default_crossing_mode,
        });
        self.project_screens(true);
        let snap = self
            .build_single_peer_snapshot(&peer_id)
            .expect("newly inserted peer must produce snapshot");

        if is_v4 {
            // Control Protocol v4 (`unbezel/2`) exchanged `ControlCapabilities` during the
            // handshake: emit zero fake `TableSyncRequest` probes and immediately apply wire state.
            if v4_supports_monitors {
                self.negotiate_monitors(&peer_id);
            }
            if v4_supports_screen_state && !self.screen_active {
                let _ = self.enqueue_control(&peer_id, ControlMessage::ScreenActive(false));
            }
        } else {
            // Existing v3 peers ignore unknown capability probes.
            let _ = self.enqueue_control(
                &peer_id,
                ControlMessage::TableSyncRequest {
                    circle_id: workspace::WORKSPACE_CAP_PROBE.to_owned(),
                },
            );
            let _ = self.enqueue_control(
                &peer_id,
                ControlMessage::TableSyncRequest {
                    circle_id: notify::NOTIFY_CAP_PROBE.to_owned(),
                },
            );
            let _ = self.enqueue_control(
                &peer_id,
                ControlMessage::TableSyncRequest {
                    circle_id: heartbeat::PROBE.to_owned(),
                },
            );
            if !matches!(
                self.local_device.platform,
                Platform::Ios | Platform::Android
            ) {
                let _ = self.enqueue_control(
                    &peer_id,
                    ControlMessage::TableSyncRequest {
                        circle_id: TASK_PROBE.to_owned(),
                    },
                );
            }
            let _ = self.enqueue_control(
                &peer_id,
                ControlMessage::TableSyncRequest {
                    circle_id: DIAG_CAP_PROBE.to_owned(),
                },
            );
            let _ = self.enqueue_control(
                &peer_id,
                ControlMessage::TableSyncRequest {
                    circle_id: ENTRY_WARP_CAP_PROBE.to_owned(),
                },
            );
            let _ = self.enqueue_control(
                &peer_id,
                ControlMessage::TableSyncRequest {
                    circle_id: MOUSE_BUTTON_AT_CAP_PROBE.to_owned(),
                },
            );
            if self.peers[&peer_id].session.personal_link().is_none() {
                let _ = self.enqueue_control(
                    &peer_id,
                    ControlMessage::TableSyncRequest {
                        circle_id: SPACE_SYNC_CAP_PROBE.to_owned(),
                    },
                );
            }
            let _ = self.enqueue_control(
                &peer_id,
                ControlMessage::TableSyncRequest {
                    circle_id: LAYOUT_SYNC_CAP_PROBE.to_owned(),
                },
            );
            if matches!(
                self.local_device.platform,
                Platform::MacOs | Platform::Windows
            ) {
                let _ = self.enqueue_control(
                    &peer_id,
                    ControlMessage::TableSyncRequest {
                        circle_id: file_drag::PROBE.to_owned(),
                    },
                );
                let _ = self.enqueue_control(
                    &peer_id,
                    ControlMessage::TableSyncRequest {
                        circle_id: file_clipboard::PROBE.to_owned(),
                    },
                );
            }
            let _ = self.enqueue_control(
                &peer_id,
                ControlMessage::TableSyncRequest {
                    circle_id: CLIPBOARD_INLINE_CAP_PROBE.to_owned(),
                },
            );
            let _ = self.enqueue_control(
                &peer_id,
                ControlMessage::TableSyncRequest {
                    circle_id: SCREEN_STATE_CAP_PROBE.to_owned(),
                },
            );
            let _ = self.enqueue_control(
                &peer_id,
                ControlMessage::TableSyncRequest {
                    circle_id: USP_STREAM_CAP_PROBE.to_owned(),
                },
            );
            if self.peers[&peer_id].session.personal_link().is_some() {
                let _ = self.enqueue_control(
                    &peer_id,
                    ControlMessage::TableSyncRequest {
                        circle_id: screens::MONITOR_PROBE.to_owned(),
                    },
                );
                let _ = self.enqueue_control(
                    &peer_id,
                    ControlMessage::TableSyncRequest {
                        circle_id: WAN_P2P_CAP_PROBE.to_owned(),
                    },
                );
            }
        }
        // The handshake repeats the metrics the endpoint was opened with.
        if self.local_device.display != self.hello_display {
            let _ = self.enqueue_control(
                &peer_id,
                ControlMessage::DisplayMetricsUpdated(self.local_device.display),
            );
        }

        if self.peers[&peer_id].session.personal_link().is_some() {
            let _ = self.notify_tx.send(HubNotification::PersonalConnected {
                peer: snap.clone(),
                generation: conn_gen,
            });
        }
        let _ = self.notify_tx.send(HubNotification::PeerConnected(snap));
        let _ = self
            .notify_tx
            .send(HubNotification::LayoutChanged(self.build_peer_snapshots()));

        // Synchronize Shared Coffee Table snapshots and current shared-device control lease.
        self.sync_tables_with_peer(&peer_id);
        if self.config.device_mode == DeviceMode::Shared && policy.input_control {
            let _ = self.enqueue_control(
                &peer_id,
                ControlMessage::ControlLeaseChanged(self.current_lease_info()),
            );
        }

        if is_v4 {
            if v4_supports_workspace_v1 {
                self.flush_pending_dormant_wake(&peer_id);
            } else {
                self.fail_pending_wake_for_peer(
                    &peer_id,
                    "platform_unsupported: 对端版本过旧，不支持远程唤醒屏幕",
                );
            }
            if v4_supports_usp_stream {
                if self
                    .pending_usp_cap_starts
                    .get(&peer_id)
                    .is_some_and(|p| p.conn_gen == conn_gen)
                {
                    let pending = self
                        .pending_usp_cap_starts
                        .remove(&peer_id)
                        .expect("checked pending");
                    self.handle_start_usp_stream(
                        Some(pending.peer_id),
                        pending.request,
                        pending.reply,
                    );
                } else if self.is_peer_in_active_slide(&peer_id)
                    && let Some(display_idx) = self.pending_dormant_slide_display.remove(&peer_id)
                {
                    self.maybe_prewarm_usp_stream(&peer_id, false, display_idx);
                }
            } else if let Some(pending) = self.pending_usp_cap_starts.remove(&peer_id) {
                let err = format!(
                    "platform_unsupported: peer `{peer_id}` does not support USP live streaming"
                );
                let _ = self.notify_tx.send(HubNotification::UspStreamStopped {
                    request_id: pending.request.request_id,
                    session_id: 0,
                    target: Some(pending.peer_id),
                    reason: err.clone(),
                    is_error: true,
                });
                let _ = pending.reply.send(Err(err));
            }
            if let Some(full_fingerprint_hex) = v4_full_fp_hex {
                let _ = self.notify_tx.send(HubNotification::WanP2pReady {
                    peer_id: peer_id.clone(),
                    full_fingerprint_hex,
                    supports_handoff: negotiated_caps.contains(ControlCapabilities::PATH_HANDOFF),
                });
            }
            if v4_supports_space_sync {
                let _ = self.notify_tx.send(HubNotification::SpaceSyncReady {
                    peer_id: peer_id.clone(),
                });
            }
            if v4_supports_layout_sync {
                let _ = self.notify_tx.send(HubNotification::LayoutSyncReady {
                    peer_id: peer_id.clone(),
                });
            }
        }
    }

    /// Resolves an existing entry for `peer_id` before inserting `incoming`.
    ///
    /// Returns `true` if `incoming` lost a deterministic glare tie-break and was closed so the
    /// caller should keep the existing winning connection untouched.
    fn resolve_existing_peer_on_add(
        &mut self,
        peer_id: &DeviceId,
        incoming_is_outbound: bool,
        now: Instant,
        now_ms: u64,
        incoming: &PeerSession,
    ) -> bool {
        let Some(existing) = self.peers.get(peer_id) else {
            return false;
        };

        let path_rank = |path: ConnectionPath| -> u8 {
            match path {
                ConnectionPath::DirectLan => 3,
                ConnectionPath::DirectWan => 2,
                ConnectionPath::Relay { .. } => 1,
            }
        };
        let existing_rank = path_rank(existing.session.connection_path());
        let incoming_rank = path_rank(incoming.connection_path());
        if incoming_rank > existing_rank {
            // Seamless path upgrade (Relay -> DirectWan P2P, or WAN -> DirectLan): always win
            // cleanly without firing spurious disconnect or releasing remote inputs.
            self.replace_existing_peer(peer_id, now_ms, PATH_UPGRADE_CLOSE, false);
            return false;
        }
        let within_glare_window = now.saturating_duration_since(existing.connected_at) < GLARE_WINDOW;
        if within_glare_window && incoming_rank < existing_rank {
            incoming.close(INFERIOR_PATH_CLOSE);
            return true;
        }
        if within_glare_window && existing.is_outbound != incoming_is_outbound {
            // Canonical deterministic tie-breaker: the connection initiated by the
            // lexicographically smaller DeviceId wins on BOTH endpoints.
            let prefer_outbound = self.local_device.id < *peer_id;
            let existing_dir = if existing.is_outbound { "outbound" } else { "inbound" };
            let incoming_dir = if incoming_is_outbound { "outbound" } else { "inbound" };
            let existing_gen = existing.conn_gen;

            if existing.is_outbound == prefer_outbound {
                self.flight.record_glare_resolved(
                    now_ms,
                    peer_id.as_str(),
                    format!(
                        "kept existing {existing_dir} winner (gen={existing_gen}); closed incoming {incoming_dir} glare loser"
                    ),
                );
                incoming.close(GLARE_CLOSE);
                return true;
            }

            self.flight.record_glare_resolved(
                now_ms,
                peer_id.as_str(),
                format!(
                    "replaced existing {existing_dir} glare loser (gen={existing_gen}) with incoming {incoming_dir} winner"
                ),
            );
            // Replace cleanly without firing spurious disconnect or injector.release_all();
            // any pending Disconnected event from the old connection carries `existing_gen`
            // and is ignored once the winning connection installs a higher `conn_gen`.
            self.replace_existing_peer(peer_id, now_ms, GLARE_CLOSE, false);
            return false;
        }

        // Same direction (e.g. real fast-reconnect after drop) or outside glare window:
        // preserve full replacement semantics including injector.release_all().
        self.replace_existing_peer(peer_id, now_ms, REPLACED_CLOSE, true);
        false
    }

    fn replace_existing_peer(
        &mut self,
        peer_id: &DeviceId,
        now_ms: u64,
        reason: &str,
        release_inputs: bool,
    ) {
        self.revoke_drag(peer_id);
        self.revoke_file_clipboard(Some(peer_id));
        if let Some(prev) = self.peers.remove(peer_id) {
            prev.abort_all();
            prev.session.close(reason);
            if self.controlling_peer.as_ref() == Some(peer_id) {
                self.release_control_lease_internal(false, false);
            }
            // Always reset per-source clipboard freshness when a connection generation is replaced
            // so a live session replacing an epoch-ms one-shot session is never rejected as stale.
            self.engine.clipboard_mut().forget_source(peer_id);
            self.pending_clipboard_fetches
                .retain(|(id, _, _, _), _| id != peer_id);
            self.fail_pending_inline_acks_for_peer(peer_id);
            self.fail_pending_rpcs_for_peer(peer_id, reason);
            // To a stream, every replacement is the same: open again on the new connection.
            self.interrupt_relay_viewer_setup(peer_id, PATH_UPGRADE_CLOSE);
            self.usp_streams
                .stop_all_for_peer(peer_id, PATH_UPGRADE_CLOSE);
            self.active_ubr3_media_leases
                .retain(|_, lease| lease.peer_id != *peer_id);
            self.clear_usp_viewer_for_peer(peer_id);
            if release_inputs {
                self.restore_display_profiles_for_peer(Some(peer_id));
                self.teardown_privacy_curtain_for_peer(Some(peer_id), false);
            }
            if let Some(pending) = self.pending_usp_cap_starts.remove(peer_id) {
                let err = USP_PATH_UPGRADED.to_owned();
                let _ = self.notify_tx.send(HubNotification::UspStreamStopped {
                    request_id: pending.request.request_id,
                    session_id: 0,
                    target: Some(pending.peer_id),
                    reason: err.clone(),
                    is_error: true,
                });
                let _ = pending.reply.send(Err(err));
            }
            self.sync_host_control_status();
            if release_inputs && self.engine.focus().active_device == *peer_id {
                self.dispatch_engine(EngineInput::PeerDisconnected {
                    device: peer_id.clone(),
                    now_ms,
                });
            }
        }
    }

    fn choose_free_edge(&self, preferred: Edge) -> Edge {
        let Some(local) = self.engine.layout().get(&self.local_device.id) else {
            return preferred;
        };
        let order = [
            preferred,
            Edge::Right,
            Edge::Left,
            Edge::Bottom,
            Edge::Top,
        ];
        for edge in order {
            let occupied = self.engine.layout().devices().any(|d| {
                if d.info.id == self.local_device.id || !d.info.role.accepts_edge_crossing() {
                    return false;
                }
                match edge {
                    Edge::Right => (d.left_mm() - local.right_mm()).abs() <= 5.0,
                    Edge::Left => (local.left_mm() - d.right_mm()).abs() <= 5.0,
                    Edge::Bottom => (d.top_mm() - local.bottom_mm()).abs() <= 5.0,
                    Edge::Top => (local.top_mm() - d.bottom_mm()).abs() <= 5.0,
                }
            });
            if !occupied {
                return edge;
            }
        }
        preferred
    }

    fn fail_pending_rpcs_for_peer(&mut self, peer_id: &DeviceId, reason: &str) {
        let err_msg = format!("peer `{peer_id}` disconnected: {reason}");
        fail_peer_rpc_map(&mut self.pending_captures, peer_id, &err_msg);
        fail_peer_rpc_map(&mut self.pending_actions, peer_id, &err_msg);
        fail_peer_rpc_map(&mut self.pending_ui_trees, peer_id, &err_msg);
        fail_peer_rpc_map(&mut self.pending_states, peer_id, &err_msg);
        fail_peer_rpc_map(&mut self.pending_tasks, peer_id, &err_msg);
        fail_peer_rpc_map(&mut self.pending_caps, peer_id, &err_msg);

        let disconnected_cmds: Vec<u64> = self
            .pending_cmds
            .iter()
            .filter_map(|(k, entry)| (entry.peer_id == *peer_id).then_some(*k))
            .collect();
        for req_id in disconnected_cmds {
            if let Some(entry) = self.pending_cmds.remove(&req_id) {
                let _ = entry.reply.send(Ok(RemoteCommandResult {
                    request_id: req_id,
                    target_device: entry.peer_id.to_string(),
                    transport: "native_quic".to_owned(),
                    execution_account: "unknown".to_owned(),
                    outcome: CommandOutcome::DisconnectedUnknown,
                    exit_code: None,
                    stdout: String::new(),
                    stderr: String::new(),
                    duration_ms: 0,
                    denial_reason: Some(DenialReason::DeviceOffline),
                    error: Some(format!(
                        "peer `{}` disconnected mid-command ({reason}); remote outcome unknown (not retried)",
                        entry.peer_id
                    )),
                }));
            }
        }
        fail_peer_rpc_map(&mut self.pending_file_prepares, peer_id, &err_msg);
        fail_peer_rpc_map(&mut self.pending_file_pushes, peer_id, &err_msg);
        let disconnected_diags: Vec<u64> = self
            .pending_diagnostics
            .iter()
            .filter_map(|(k, entry)| (entry.peer_id == *peer_id).then_some(*k))
            .collect();
        for req_id in disconnected_diags {
            if let Some(entry) = self.pending_diagnostics.remove(&req_id) {
                let _ = entry.reply.send(Err(err_msg.clone()));
            }
        }

        let disconnected_pulls: Vec<u64> = self
            .pending_file_pulls
            .iter()
            .filter_map(|(k, entry)| (entry.peer_id == *peer_id).then_some(*k))
            .collect();
        for req_id in disconnected_pulls {
            if let Some(entry) = self.pending_file_pulls.remove(&req_id) {
                let _ = entry.reply.send(Err(err_msg.clone()));
            }
        }
    }

    fn sweep_expired_pending_rpcs(&mut self, now: Instant) {
        sweep_expired_rpc_map(&mut self.pending_captures, now, "remote capture");
        sweep_expired_rpc_map(&mut self.pending_actions, now, "remote action");
        sweep_expired_rpc_map(&mut self.pending_ui_trees, now, "remote ui tree");
        sweep_expired_rpc_map(&mut self.pending_states, now, "remote state");
        sweep_expired_rpc_map(&mut self.pending_tasks, now, "task request");
        sweep_expired_rpc_map(&mut self.pending_caps, now, "remote capabilities");
        sweep_expired_rpc_map(&mut self.pending_cmds, now, "remote command");
        sweep_expired_rpc_map(&mut self.pending_file_prepares, now, "file prepare");
        sweep_expired_rpc_map(&mut self.pending_file_pushes, now, "file push");
        let expired_diags: Vec<u64> = self
            .pending_diagnostics
            .iter()
            .filter_map(|(k, entry)| (entry.deadline <= now).then_some(*k))
            .collect();
        for req_id in expired_diags {
            if let Some(entry) = self.pending_diagnostics.remove(&req_id) {
                let _ = entry
                    .reply
                    .send(Err("remote diagnostics request timed out (TTL expired)".to_owned()));
            }
        }

        let expired_pulls: Vec<u64> = self
            .pending_file_pulls
            .iter()
            .filter_map(|(k, entry)| (entry.deadline <= now).then_some(*k))
            .collect();
        for req_id in expired_pulls {
            if let Some(entry) = self.pending_file_pulls.remove(&req_id) {
                let _ = entry
                    .reply
                    .send(Err("file pull request timed out (TTL expired)".to_owned()));
            }
        }

        let expired_acks: Vec<(DeviceId, u64, PayloadId)> = self
            .pending_inline_acks
            .iter()
            .filter_map(|(k, (deadline, _))| (*deadline <= now).then_some(k.clone()))
            .collect();
        for key in expired_acks {
            if let Some((_, tx)) = self.pending_inline_acks.remove(&key) {
                let _ = tx.send(false);
            }
        }
        let expired_legacy: Vec<(DeviceId, u64, PayloadId)> = self
            .pending_legacy_otp_acks
            .iter()
            .filter_map(|(k, (deadline, _))| (*deadline <= now).then_some(k.clone()))
            .collect();
        for key in expired_legacy {
            if let Some((_, tx)) = self.pending_legacy_otp_acks.remove(&key) {
                let _ = tx.send(false);
            }
        }
        let expired_pulls: Vec<(DeviceId, u64, PayloadId)> = self
            .pending_clipboard_pulls
            .iter()
            .filter_map(|(k, entry)| (entry.deadline <= now).then_some(k.clone()))
            .collect();
        for key in expired_pulls {
            if let Some(entry) = self.pending_clipboard_pulls.remove(&key) {
                let _ = entry.reply.send(Err("clipboard pull timed out".to_owned()));
            }
        }
        if self
            .pending_inline_clipboard
            .as_ref()
            .is_some_and(|p| p.expires_at <= now)
        {
            self.pending_inline_clipboard = None;
        }
    }

    fn fail_pending_inline_acks_for_peer(&mut self, peer_id: &DeviceId) {
        let keys: Vec<(DeviceId, u64, PayloadId)> = self
            .pending_inline_acks
            .keys()
            .filter(|(id, _, _)| id == peer_id)
            .cloned()
            .collect();
        for key in keys {
            if let Some((_, tx)) = self.pending_inline_acks.remove(&key) {
                let _ = tx.send(false);
            }
        }
        let legacy_keys: Vec<(DeviceId, u64, PayloadId)> = self
            .pending_legacy_otp_acks
            .keys()
            .filter(|(id, _, _)| id == peer_id)
            .cloned()
            .collect();
        for key in legacy_keys {
            if let Some((_, tx)) = self.pending_legacy_otp_acks.remove(&key) {
                let _ = tx.send(false);
            }
        }
        let pull_keys: Vec<(DeviceId, u64, PayloadId)> = self
            .pending_clipboard_pulls
            .keys()
            .filter(|(id, _, _)| id == peer_id)
            .cloned()
            .collect();
        for key in pull_keys {
            if let Some(entry) = self.pending_clipboard_pulls.remove(&key) {
                let _ = entry
                    .reply
                    .send(Err("peer disconnected during clipboard pull".to_owned()));
            }
        }
    }

    #[allow(clippy::too_many_lines)]
    fn remove_peer_internal(&mut self, peer_id: &DeviceId, reason: &str, close_quic: bool) {
        self.revoke_drag(peer_id);
        let departing_is_personal_space = self.is_same_personal_space_peer(peer_id);
        let probe_keys: Vec<(DeviceId, u64)> = self
            .pending_probes
            .keys()
            .filter(|(id, _)| id == peer_id)
            .cloned()
            .collect();
        for key in probe_keys {
            if let Some((_, reply)) = self.pending_probes.remove(&key) {
                let _ = reply.send(false);
            }
        }
        let wol_ids: Vec<u64> = self
            .pending_wol
            .iter()
            .filter_map(|(&id, p)| (p.peer_id == *peer_id).then_some(id))
            .collect();
        for id in wol_ids {
            if let Some(pending) = self.pending_wol.remove(&id) {
                let _ = pending
                    .reply
                    .send(Err(format!("Wake-on-LAN proxy `{peer_id}` disconnected")));
            }
        }
        self.revoke_file_clipboard(Some(peer_id));
        if let Some(entry) = self.peers.remove(peer_id) {
            if let Some(placed) = self.engine.layout().get(peer_id) {
                let fp = entry.session.peer_key().to_ascii_lowercase();
                self.last_seen_geometries
                    .insert(fp, (placed.info.display, placed.monitors().to_vec()));
            }
            entry.quic_media_inbox.close_permanently();
            entry.abort_all();
            if close_quic {
                entry.session.close(reason);
            }
        } else {
            return;
        }
        self.interrupt_relay_viewer_setup(peer_id, reason);

        // A bystander disconnect must not release another peer's held keys.
        self.last_busy_sent_at.remove(peer_id);
        self.host_disconnect_cooldown.remove(peer_id);
        self.pending_clipboard_fetches
            .retain(|(id, _, _, _), _| id != peer_id);
        self.fail_pending_inline_acks_for_peer(peer_id);
        if self.controlling_peer.as_ref() == Some(peer_id) {
            self.release_control_lease_internal(false, false);
        }

        self.fail_pending_rpcs_for_peer(peer_id, reason);
        self.fail_pending_usp_cap_start_for_peer(peer_id, reason);
        self.fail_pending_wake_for_peer(peer_id, "device_offline: 目标设备已断开连接");
        self.usp_streams.stop_all_for_peer(peer_id, reason);
        self.active_ubr3_media_leases
            .retain(|_, lease| lease.peer_id != *peer_id);
        self.clear_usp_viewer_for_peer(peer_id);
        self.restore_display_profiles_for_peer(Some(peer_id));
        let handoff_active =
            departing_is_personal_space && self.has_active_same_space_controller_excluding(peer_id);
        self.teardown_privacy_curtain_for_peer_ex(Some(peer_id), true, handoff_active);
        self.remote_privacy_states.remove(peer_id);
        self.had_remote_control_peers.remove(peer_id);
        self.locally_escaped_peers.remove(peer_id);
        self.pending_dormant_slide_display.remove(peer_id);
        self.sync_host_control_status();

        let now_ms = self.now_ms();
        self.flight.remove_peer_rtt(peer_id.as_str());
        if reason.contains("backpressure") {
            self.flight
                .record_slow_peer_eviction(now_ms, peer_id.as_str(), reason);
            self.log_store.record(
                "warn",
                "hub",
                format!("slow-peer eviction `{peer_id}`: {reason}"),
            );
        } else {
            self.flight.record_event(
                now_ms,
                FlightEventKind::PeerDisconnected,
                Some(peer_id.as_str()),
                reason.to_owned(),
            );
            self.log_store.record(
                "info",
                "hub",
                format!("peer `{peer_id}` disconnected: {reason}"),
            );
        }
        let effects = self.engine.remove_peer_device(peer_id, now_ms);
        self.sync_slide_stacks_notification();
        for effect in effects {
            self.execute_effect(effect);
        }
        self.restore_dormant_peer_if_reachable(peer_id);

        if self.peers.is_empty() {
            self.agent_lease_until = None;
            let _ = self.capture.set_capture_locked(false);
        }

        self.project_screens(true);
        let _ = self.notify_tx.send(HubNotification::PeerDisconnected {
            device_id: peer_id.clone(),
            reason: reason.to_owned(),
        });
        let _ = self
            .notify_tx
            .send(HubNotification::LayoutChanged(self.build_peer_snapshots()));
    }

    async fn handle_wire_event_coalesced(
        &mut self,
        ev: PeerWireEvent,
        wire_rx: &mut mpsc::UnboundedReceiver<PeerWireEvent>,
    ) -> Option<PeerWireEvent> {
        match ev {
            PeerWireEvent::Datagram {
                peer_id,
                conn_gen,
                frame: DatagramFrame::PointerDelta { dx, dy, .. },
            } => {
                let mut total_dx = dx;
                let mut total_dy = dy;
                let mut merged = 1usize;
                let mut next_event = None;
                while merged < MAX_COALESCED_RX_DELTAS {
                    match wire_rx.try_recv() {
                        Ok(PeerWireEvent::Datagram {
                            peer_id: next_id,
                            conn_gen: next_gen,
                            frame: DatagramFrame::PointerDelta { dx: ndx, dy: ndy, .. },
                        }) if next_id == peer_id
                            && next_gen == conn_gen
                            && can_coalesce_rx_delta(total_dx, total_dy, ndx, ndy) =>
                        {
                            total_dx += ndx;
                            total_dy += ndy;
                            merged += 1;
                        }
                        Ok(other) => {
                            next_event = Some(other);
                            break;
                        }
                        Err(_) => break,
                    }
                }
                self.handle_incoming_pointer_delta(&peer_id, conn_gen, total_dx, total_dy, merged);
                next_event
            }
            PeerWireEvent::Datagram {
                peer_id,
                conn_gen,
                frame: DatagramFrame::Scroll { dx, dy, .. },
            } => {
                let mut total_dx = dx;
                let mut total_dy = dy;
                let mut merged = 1usize;
                let mut next_event = None;
                while merged < MAX_COALESCED_RX_DELTAS {
                    match wire_rx.try_recv() {
                        Ok(PeerWireEvent::Datagram {
                            peer_id: next_id,
                            conn_gen: next_gen,
                            frame: DatagramFrame::Scroll { dx: ndx, dy: ndy, .. },
                        }) if next_id == peer_id
                            && next_gen == conn_gen
                            && can_coalesce_rx_scroll(total_dx, total_dy, ndx, ndy) =>
                        {
                            total_dx += ndx;
                            total_dy += ndy;
                            merged += 1;
                        }
                        Ok(other) => {
                            next_event = Some(other);
                            break;
                        }
                        Err(_) => break,
                    }
                }
                self.handle_incoming_scroll(&peer_id, conn_gen, total_dx, total_dy, merged);
                next_event
            }
            other => {
                self.handle_wire_event(other).await;
                None
            }
        }
    }

    fn handle_incoming_scroll(
        &mut self,
        peer_id: &DeviceId,
        conn_gen: u64,
        dx: f32,
        dy: f32,
        merged: usize,
    ) {
        let allows_motion = {
            let Some(peer) = self.peers.get_mut(peer_id) else {
                return;
            };
            if peer.conn_gen != conn_gen {
                return;
            }
            peer.last_activity = Instant::now();
            peer.note_exchange();
            peer.entry_warp.allows_input()
        };
        self.flight.inc_datagrams_rx_by(merged as u64);
        if !dx.is_finite() || !dy.is_finite() || (dx == 0.0 && dy == 0.0) {
            return;
        }
        if !allows_motion || !self.authorize_input_event(peer_id, true) {
            return;
        }
        let _ = self.injector.scroll(dx, dy);
    }

    fn handle_incoming_pointer_delta(
        &mut self,
        peer_id: &DeviceId,
        conn_gen: u64,
        dx: f32,
        dy: f32,
        merged: usize,
    ) {
        let now = Instant::now();
        let (gap_ms, allows_motion) = {
            let Some(peer) = self.peers.get_mut(peer_id) else {
                return;
            };
            if peer.conn_gen != conn_gen {
                return;
            }
            let gap = peer
                .last_pointer_rx_at
                .map(|prev| now.saturating_duration_since(prev).as_millis() as u64);
            peer.last_pointer_rx_at = Some(now);
            peer.last_activity = now;
            peer.note_exchange();
            (gap, peer.entry_warp.allows_input())
        };
        self.flight.inc_datagrams_rx_by(merged as u64);
        self.flight.record_pointer_rx(merged, gap_ms);
        let gap_us = gap_ms.unwrap_or(0).saturating_mul(1_000);
        if self
            .usp_streams
            .diag()
            .trace()
            .should_record_pointer(gap_us)
        {
            self.usp_streams.diag().trace().record_fast(
                TraceEventKind::InputPointerRx,
                0,
                Some(peer_id.as_str()),
                0,
                u32::try_from(merged).unwrap_or(u32::MAX),
                false,
                0,
                0,
                gap_us,
                0,
                None,
            );
        }
        if !allows_motion || !self.authorize_input_event(peer_id, true) {
            return;
        }
        let _ = self.injector.move_delta(dx, dy);
    }

    #[allow(clippy::too_many_lines)]
    async fn handle_wire_event(&mut self, ev: PeerWireEvent) {
        match ev {
            PeerWireEvent::DirectFilesReady {
                target,
                generation,
                edge,
                batch,
                reply,
            } => {
                if !reply.is_closed() {
                    let result = batch
                        .and_then(|batch| self.send_direct_batch(&target, generation, edge, batch));
                    let _ = reply.send(result);
                }
            }
            PeerWireEvent::FileDrag(event) => self.on_drag_event(event),
            PeerWireEvent::FileClipboard(event) => self.handle_file_clipboard(event),
            PeerWireEvent::ClipboardPullSnapshotReady {
                peer_id,
                conn_gen,
                observed_write_epoch,
                request,
                snapshot,
            } => {
                self.finish_clipboard_pull_request(
                    &peer_id,
                    conn_gen,
                    observed_write_epoch,
                    &request,
                    snapshot,
                );
            }
            PeerWireEvent::LocalClipboardSequenceSampled {
                observed_write_epoch,
                os_seq,
            } => {
                self.observe_local_clipboard_os_seq(observed_write_epoch, os_seq);
            }
            PeerWireEvent::Datagram {
                peer_id,
                conn_gen,
                frame,
            } => {
                let Some(peer) = self.peers.get_mut(&peer_id) else {
                    return;
                };
                if peer.conn_gen != conn_gen {
                    return;
                }
                peer.last_activity = Instant::now();
                if !matches!(
                    frame,
                    DatagramFrame::Ping { .. } | DatagramFrame::Pong { .. }
                ) {
                    peer.note_exchange();
                }
                self.flight.inc_datagrams_rx();
                self.handle_incoming_datagram(&peer_id, frame);
            }
            PeerWireEvent::Control {
                peer_id,
                conn_gen,
                msg,
            } => {
                let Some(peer) = self.peers.get_mut(&peer_id) else {
                    return;
                };
                if peer.conn_gen != conn_gen {
                    return;
                }
                peer.last_activity = Instant::now();
                peer.heartbeat
                    .received(peer.last_activity, is_heartbeat(&msg));
                if !is_periodic(&msg) {
                    peer.note_exchange();
                }
                self.handle_incoming_control(&peer_id, conn_gen, msg).await;
            }
            PeerWireEvent::Bulk {
                peer_id,
                conn_gen,
                payload,
            } => {
                let Some(peer) = self.peers.get_mut(&peer_id) else {
                    return;
                };
                if peer.conn_gen != conn_gen {
                    return;
                }
                peer.last_activity = Instant::now();
                peer.heartbeat.received(peer.last_activity, false);
                self.handle_received_bulk(&peer_id, conn_gen, payload);
            }
            PeerWireEvent::BulkError {
                peer_id,
                conn_gen,
                shelf_payload_id,
                error,
            } => {
                if self
                    .peers
                    .get(&peer_id)
                    .is_none_or(|p| p.conn_gen != conn_gen)
                {
                    return;
                }
                self.flight
                    .record_bulk_error(self.now_ms(), peer_id.as_str(), &error);
                let _ = self.notify_tx.send(HubNotification::BulkReceiveFailed {
                    source: peer_id.clone(),
                    conn_gen,
                    payload_id: shelf_payload_id,
                    error: error.clone(),
                });
                let _ = self.notify_tx.send(HubNotification::Warning(format!(
                    "bulk receive from `{peer_id}` failed: {error}"
                )));
            }
            PeerWireEvent::ShelfProgress {
                peer_id,
                conn_gen,
                payload_id,
                bytes,
            } => {
                if self
                    .peers
                    .get(&peer_id)
                    .is_none_or(|p| p.conn_gen != conn_gen)
                {
                    return;
                }
                let _ = self.notify_tx.send(HubNotification::ShelfReceiveProgress {
                    source: peer_id,
                    conn_gen,
                    payload_id,
                    bytes,
                });
            }
            PeerWireEvent::Disconnected {
                peer_id,
                conn_gen,
                reason,
            } => {
                let Some(peer) = self.peers.get(&peer_id).filter(|p| p.conn_gen == conn_gen) else {
                    return;
                };
                // The authenticated QUIC close can beat AddPeer on another
                // channel. Only an actual higher-ranked replacement can trigger
                // recovery. A close reason alone must never start a stream.
                if self.path_upgrades.contains_key(&peer_id)
                    || SUPERSEDED
                        .iter()
                        .any(|reason| peer.session.remote_closed_with(reason.as_bytes()))
                        && (self.in_flight_relayed_offers.contains_key(&peer_id)
                        || self.active_usp_viewers.contains_key(&peer_id)
                        || self.pending_usp_cap_starts.contains_key(&peer_id))
                {
                    if self.controlling_peer.as_ref() == Some(&peer_id) {
                        self.release_control_lease_internal(false, false);
                    }
                    let wire = self.wire_tx.clone();
                    tokio::spawn(async move {
                        tokio::time::sleep(PATH_UPGRADE_GRACE).await;
                        let _ = wire.send(PeerWireEvent::UpgradeExpired {
                            peer_id,
                            conn_gen,
                            reason,
                        });
                    });
                } else {
                    self.remove_peer_internal(&peer_id, &reason, false);
                }
            }
            PeerWireEvent::PathUpgradeReady { peer_id, id, ready } => {
                self.on_path_upgrade_ready(&peer_id, id, ready);
            }
            PeerWireEvent::UpgradeExpired {
                peer_id,
                conn_gen,
                reason,
            } => {
                if self
                    .peers
                    .get(&peer_id)
                    .is_some_and(|p| p.conn_gen == conn_gen)
                {
                    self.remove_peer_internal(&peer_id, &reason, false);
                }
            }
            PeerWireEvent::RelayedViewerOfferPrepared {
                nonce,
                peer_id,
                conn_gen,
                request,
                speculative_prewarm,
                reply,
                prebound_ubr3,
                ubr3_endpoint,
                ubr3_error,
            } => {
                self.finish_relayed_viewer_offer(
                    nonce,
                    peer_id,
                    conn_gen,
                    request,
                    speculative_prewarm,
                    reply,
                    prebound_ubr3,
                    ubr3_endpoint,
                    ubr3_error,
                );
            }
            PeerWireEvent::RelayedSenderMediaReady {
                peer_id,
                conn_gen,
                setup,
                udp_port,
                offer_bytes,
                prebound_ubr3,
                ubr3_endpoint,
                ubr3_error,
            } => {
                self.finish_relayed_sender_offer(
                    &peer_id,
                    conn_gen,
                    setup,
                    udp_port,
                    offer_bytes,
                    prebound_ubr3,
                    ubr3_endpoint,
                    ubr3_error,
                );
            }
            PeerWireEvent::Ubr3MediaCircuitRenewed {
                session_id,
                circuit_id,
                result,
            } => {
                if let Some(lease) = self.active_ubr3_media_leases.get_mut(&session_id)
                    && lease.circuit_id == circuit_id
                {
                    lease.renew_in_flight = false;
                    match result {
                        Ok(Some(new_ttl)) => {
                            lease.ttl_secs = new_ttl;
                            lease.expires_at =
                                Instant::now() + Duration::from_secs(u64::from(new_ttl));
                        }
                        Ok(None) => {
                            lease.server_lacks_renew = true;
                        }
                        Err(()) => {}
                    }
                }
            }
            PeerWireEvent::LocalDisplayWakeFinished {
                peer_id,
                conn_gen,
                request_id,
                result,
            } => {
                self.finish_local_display_wake(&peer_id, conn_gen, request_id, result);
            }
            PeerWireEvent::DisplayProfileNegotiated {
                peer_id,
                conn_gen,
                request_id,
                display_index,
                result,
            } => {
                self.finish_display_profile_negotiated(
                    &peer_id,
                    conn_gen,
                    request_id,
                    display_index,
                    result,
                );
            }
            PeerWireEvent::DisplayProfileRestored {
                peer_id,
                conn_gen,
                request_id,
                display_index,
                actual_width,
                actual_height,
                actual_scale_factor,
                error,
            } => {
                self.finish_display_profile_restored(
                    &peer_id,
                    conn_gen,
                    request_id,
                    display_index,
                    actual_width,
                    actual_height,
                    actual_scale_factor,
                    error,
                );
            }
            PeerWireEvent::PrivacyCurtainActivated {
                peer_id,
                conn_gen,
                request_seq,
                lock_on_disconnect_armed,
                result,
            } => {
                self.finish_privacy_curtain_activated(
                    &peer_id,
                    conn_gen,
                    request_seq,
                    lock_on_disconnect_armed,
                    result,
                );
            }
            PeerWireEvent::PrivacyCurtainLocallyEscaped { peer_id, conn_gen } => {
                self.handle_privacy_curtain_locally_escaped(&peer_id, conn_gen);
            }
        }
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
                if self.local_left_down && !self.engine.focus().is_remote() {
                    // A single coalesced mouse move can already end at the screen edge.
                    #[cfg(windows)]
                    self.drag_start_px.get_or_insert((x_px - dx_px, y_px - dy_px));
                    self.handle_drag_drawer_move(x_px, y_px, now_ms, false);
                    if self.has_any_active_or_reachable_peer() {
                        self.probe_drag_edge(x_px, y_px, dx_px, dy_px);
                    }
                    // Never trigger cross-screen focus switch while dragging locally (e.g. Finder).
                    return;
                }
                if !self.engine.focus().is_remote()
                    && let Some(edge) = self.config.table_drawer_edge
                {
                    let (x, y) = self.drawer_screen.local(x_px, y_px);
                    self.set_drawer_inside(near_drawer(edge, self.drawer_screen.display, x, y, false));
                }
                if !self.has_any_active_or_reachable_peer() {
                    return;
                }
                let union_x = x_px + self.primary_offset.0;
                let union_y = y_px + self.primary_offset.1;
                let hub_ms = self.now_ms();
                self.last_pointer_clock_skew_ms = i64::try_from(now_ms)
                    .ok()
                    .and_then(|p| i64::try_from(hub_ms).ok().map(|h| p.saturating_sub(h)));
                if !self.engine.focus().is_remote() {
                    self.last_local_cursor_px = Some((union_x, union_y));
                }
                self.dispatch_engine(EngineInput::LocalPointerMove {
                    x_px: union_x,
                    y_px: union_y,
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
                    let active = self.engine.focus().active_device.clone();
                    if let Some(peer) = self.peers.get(&active) {
                        self.datagram_seq = self.datagram_seq.wrapping_add(1);
                        if peer
                            .session
                            .send_datagram(&DatagramFrame::Scroll {
                                seq: self.datagram_seq,
                                dx,
                                dy,
                            })
                            .is_ok()
                        {
                            peer.note_exchange();
                            self.flight.inc_datagrams_tx();
                        }
                    }
                }
            }
            PlatformEvent::Key {
                code,
                state,
                now_ms,
            } => {
                if !self.engine.focus().is_remote() && !self.engine.remote_window_keyboard_capture() {
                    if let Some(bit) = code.modifier_bit() {
                        match state {
                            KeyState::Down => self.local_modifier_mask |= bit,
                            KeyState::Up => self.local_modifier_mask &= !bit,
                        }
                        self.sync_auto_alt_slide_override();
                        // Shift can be pressed after the drag has stopped moving.
                        if state == KeyState::Down
                            && self.local_left_down
                            && DrawerGesture::shift_only(self.local_modifier_mask)
                            && let Some((x, y)) = self.drawer_gesture.pointer
                        {
                            self.handle_drag_drawer_move(x, y, now_ms, true);
                        }
                    } else if code == KeyCode::KeyT && state == KeyState::Down {
                        let has_alt = (self.local_modifier_mask
                            & (MODIFIER_ALT_LEFT | MODIFIER_ALT_RIGHT))
                            != 0;
                        let has_shift = (self.local_modifier_mask
                            & (MODIFIER_SHIFT_LEFT | MODIFIER_SHIFT_RIGHT))
                            != 0;
                        let has_other = (self.local_modifier_mask
                            & (MODIFIER_CONTROL_LEFT
                                | MODIFIER_CONTROL_RIGHT
                                | MODIFIER_META_LEFT
                                | MODIFIER_META_RIGHT))
                            != 0;
                        if has_alt && has_shift && !has_other {
                            let edge = self.config.table_drawer_edge.unwrap_or(Edge::Top);
                            let _ = self
                                .notify_tx
                                .send(HubNotification::TableDrawerToggleRequested { edge });
                        }
                    }
                }
                if code == KeyCode::Escape && state == KeyState::Down {
                    self.cancel_drag_gesture();
                    if self.local_left_down
                        && (self.drag_confirmed_os_drag
                            || self.table_drawer_open
                            || self.pending_drag_probe.is_some())
                    {
                        self.drawer_gesture.cancelled = true;
                        self.pending_drag_probe = None;
                        self.drag_retry_budget = 0;
                        self.finish_drawer_drag();
                    }
                    if self
                        .agent_lease_until
                        .is_some_and(|until| Instant::now() < until)
                    {
                        self.agent_lease_until = None;
                        let _ = self.injector.release_all();
                        let _ = self.notify_tx.send(HubNotification::Warning(
                            "Human override (Esc): cancelled active remote agent lease and released synthetic inputs"
                                .to_owned(),
                        ));
                    }
                    if self.controlling_peer.is_some() {
                        // A single local Esc releases the remote control lease, but never silently
                        // dismisses an active privacy curtain (which requires Esc×3).
                        let teardown = !self.has_active_privacy_curtain_guard();
                        self.release_control_lease_internal(teardown, false);
                    }
                }
                if self.has_any_active_or_reachable_peer() || self.engine.focus().is_remote() {
                    self.dispatch_engine(EngineInput::LocalKey {
                        code,
                        state,
                        now_ms,
                    });
                }
            }
            PlatformEvent::MouseButton { button, state } => {
                if button == MouseButton::Left && self.drag_button(state) {
                    return;
                }
                if self.engine.focus().is_remote() {
                    self.dispatch_engine(EngineInput::LocalMouseButton { button, state });
                } else {
                    if state == ButtonState::Down && self.has_any_active_or_reachable_peer() {
                        self.dispatch_engine(EngineInput::LocalMouseButton { button, state });
                    }
                    self.handle_drag_drawer_button(button, state);
                }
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
                let msg = ControlMessage::ForegroundAppChanged {
                    device: local_id,
                    app_name,
                };
                self.broadcast_control(&msg);
            }
            PlatformEvent::ClipboardChanged {
                sequence,
                mime_types: _,
                total_bytes: _,
            } => {
                if sequence != self.last_clipboard_seq
                    && !self.peers.is_empty()
                    && self.config.device_mode != DeviceMode::Shared
                {
                    // Re-verify queued platform notifications off-thread against live clipboard
                    // metadata and `clipboard_write_epoch` so a Windows notification enqueued
                    // before an intervening remote write cannot publish stale metadata or trigger
                    // an echo fetch of the just-materialized remote text.
                    let clipboard = Arc::clone(&self.clipboard);
                    let tx = self.cb_tx.clone();
                    let observed_gen = self.next_conn_gen;
                    let previous_seq = self.last_clipboard_seq;
                    let observed_write_epoch = self.clipboard_write_epoch;
                    let advance_baseline = !self.config.poll_local_clipboard;
                    tokio::spawn(async move {
                        if let Ok(Ok(sample)) =
                            tokio::task::spawn_blocking(move || clipboard.read_local_meta()).await
                        {
                            let _ = tx.send(ClipboardSampleResult {
                                observed_gen,
                                previous_seq,
                                observed_write_epoch,
                                expected_sequence: Some(sequence),
                                advance_baseline,
                                sample,
                            });
                        }
                    });
                }
            }
            PlatformEvent::EdgeFilesDropped {
                edge,
                paths,
                now_ms,
            } => {
                if !self.peers.is_empty() {
                    self.stage_and_park_files(edge, paths, now_ms).await;
                }
            }
            PlatformEvent::ExternalDragStarted => {
                self.handle_pending_drag_probe(false);
                self.probe_ole_seam();
            }
        }
    }

    #[allow(clippy::too_many_lines)]
    async fn handle_command(&mut self, cmd: HubCommand) -> bool {
        let now_ms = self.now_ms();
        let mut expected_admission: Option<(String, String)> = None;
        let cmd = match cmd {
            HubCommand::IfCurrent {
                device,
                generation,
                command,
            } => {
                if generation == 0
                    || self
                        .peers
                        .get(&device)
                        .is_none_or(|peer| peer.conn_gen != generation || peer.session.is_closed())
                {
                    return false;
                }
                *command
            }
            HubCommand::IfCurrentUnconnected {
                device,
                fingerprint,
                admission,
                command,
            } => {
                let target_matches = match &*command {
                    HubCommand::UpdateDevicePosition { device_id, .. }
                    | HubCommand::PlacePeerRelative { device_id, .. } => *device_id == device,
                    _ => false,
                };
                let fp_expected = fingerprint.trim().to_ascii_lowercase();
                let identity_matches = !self.peers.contains_key(&device)
                    && !fp_expected.is_empty()
                    && !admission.is_empty()
                    && self
                        .personal_fingerprint_for_device(&device)
                        .is_some_and(|fp| fp.eq_ignore_ascii_case(&fp_expected))
                    && self
                        .personal_desk
                        .as_ref()
                        .and_then(|d| d.space().member_admission(&fp_expected))
                        .is_some_and(|cur| cur == admission);
                if !target_matches || !identity_matches {
                    return false;
                }
                expected_admission = Some((fp_expected, admission));
                *command
            }
            other => other,
        };
        match cmd {
            HubCommand::IfCurrent { .. } | HubCommand::IfCurrentUnconnected { .. } => return false,
            HubCommand::PasteOffer { source, id } => {
                if self.try_materialize_pending_inline(Some((&source, id)), "text/plain") {
                    return false;
                }
                if self
                    .engine
                    .clipboard()
                    .active_offer()
                    .is_some_and(|o| o.source == source && o.id == id)
                {
                    if let Some(peer) = self.peers.get(&source) {
                        let conn_gen = peer.conn_gen;
                        self.record_pending_clipboard_fetch(
                            source,
                            conn_gen,
                            id,
                            "text/plain".to_owned(),
                            ClipboardFetchOrigin::Manual,
                        );
                    }
                    self.dispatch_engine(EngineInput::RequestClipboardPaste {
                        requester: self.local_device.id.clone(),
                        mime_type: "text/plain".to_owned(),
                    });
                }
            }
            HubCommand::AddPeer {
                session,
                preferred_edge,
                origin_mm,
            } => {
                self.add_peer(session, preferred_edge, origin_mm);
            }
            HubCommand::RemovePeer { device_id } => {
                self.end_path_upgrade(&device_id, "user disconnected");
                self.remove_peer_internal(&device_id, "user disconnected", true);
            }
            HubCommand::UpdateDevicePosition {
                device_id,
                origin_x_mm,
                origin_y_mm,
            } => {
                if self.move_personal_screen_checked(
                    &device_id,
                    (origin_x_mm, origin_y_mm),
                    expected_admission,
                ) {
                    return false;
                }
                self.remembered_positions
                    .insert(device_id.clone(), (origin_x_mm, origin_y_mm));
                if let Err(e) =
                    self.engine
                        .update_device_position(&device_id, origin_x_mm, origin_y_mm)
                {
                    let _ = self.notify_tx.send(HubNotification::Warning(format!(
                        "更新设备 `{device_id}` 布局失败: {e}"
                    )));
                } else {
                    let _ = self
                        .notify_tx
                        .send(HubNotification::LayoutChanged(self.build_peer_snapshots()));
                }
            }
            HubCommand::PlacePeerRelative {
                device_id,
                edge,
                alignment,
            } => {
                let dev_opt = self
                    .engine
                    .layout()
                    .get(&device_id)
                    .map(|p| p.info.clone())
                    .or_else(|| {
                        self.peers
                            .get(&device_id)
                            .map(|p| p.session.remote_device().clone())
                    })
                    .or_else(|| self.dormant_peers.get(&device_id).map(|d| d.device.clone()));
                if let Some(dev) = dev_opt {
                    if self.personal_fingerprint_for_device(&device_id).is_some() {
                        if let Some((ox, oy)) = screens::non_overlapping_relative_origin(
                            self.engine.layout(),
                            &self.local_device.id,
                            &dev,
                            edge,
                            alignment,
                        ) {
                            self.move_personal_screen_checked(
                                &device_id,
                                (ox, oy),
                                expected_admission,
                            );
                        }
                        return false;
                    }
                    match self
                        .engine
                        .place_or_move_peer_relative(dev, edge, alignment, now_ms)
                    {
                        Ok(placed) => {
                            self.remembered_positions
                                .insert(device_id, (placed.origin_x_mm, placed.origin_y_mm));
                            let _ = self
                                .notify_tx
                                .send(HubNotification::LayoutChanged(self.build_peer_snapshots()));
                        }
                        Err(e) => {
                            let _ = self.notify_tx.send(HubNotification::Warning(format!(
                                "重排设备 `{device_id}` 失败: {e}"
                            )));
                        }
                    }
                }
            }
            HubCommand::SetDefaultEdge { edge } => {
                self.config.default_edge = edge;
            }
            HubCommand::SetInboxDir { path } => {
                // Only update the incoming Spatial Shelf / Shared Coffee Table receive directory;
                // keep `self.config.inbox_dir` decoupled so changing receive folder never silently
                // expands remote agent `file_read`/`file_write` authorization fallback roots.
                if let Ok(mut guard) = self.shared_inbox_dir.lock() {
                    *guard = path;
                }
            }
            HubCommand::SetAllowAgent { allow } => {
                self.config.allow_agent = allow;
                self.config.permission_policy.screenshot = allow;
                self.config.permission_policy.input = allow;
                self.config.permission_policy.file_read = allow;
                self.enforce_usp_sender_permissions();
            }
            HubCommand::SetPermissionPolicy { policy } => {
                self.config.allow_agent = policy.screenshot
                    || policy.input
                    || policy.file_read
                    || policy.file_write
                    || policy.command_exec;
                if !policy.command_exec {
                    self.task_registry.revoke(None, None);
                }
                self.config.permission_policy = policy;
                self.enforce_usp_sender_permissions();
            }
            HubCommand::SetPeerPolicy { device_id, policy } => {
                let prev_input = self
                    .peer_policies
                    .get(&device_id)
                    .is_none_or(|p| p.input_control);
                let new_input = policy.input_control;
                let shared_table = policy.shared_table;
                let allows_clip_fetch = policy.allows_clipboard_fetch();
                self.peer_policies.insert(device_id.clone(), policy);
                if !self.drag_allowed(&device_id) {
                    self.revoke_drag(&device_id);
                }
                if !self.file_clipboard_allowed(&device_id) {
                    self.revoke_file_clipboard(Some(&device_id));
                }
                if !self.effective_agent_policy_for(&device_id).command_exec
                    && let Some(peer) = self.peers.get(&device_id)
                {
                    self.task_registry
                        .revoke(Some(&peer.session.remote_fingerprint().full_hex()), None);
                }
                self.enforce_usp_sender_permissions();
                if !allows_clip_fetch
                    && self
                        .pending_inline_clipboard
                        .as_ref()
                        .is_some_and(|p| p.source == device_id)
                {
                    self.pending_inline_clipboard = None;
                }

                if !new_input {
                    if self.controlling_peer.as_ref() == Some(&device_id) {
                        self.release_control_lease_internal(true, false);
                    } else if !self.is_peer_streaming_outgoing(&device_id) {
                        self.restore_display_profiles_for_peer(Some(&device_id));
                        self.teardown_privacy_curtain_for_peer(Some(&device_id), false);
                    }
                }

                // Update the live DeskEngine DeviceRole (Control <-> Pocket) if already connected.
                if prev_input != new_input
                    && let Some(placed) = self.engine.layout().get(&device_id).cloned()
                {
                    let mut updated_dev = placed.info.clone();
                    updated_dev.role = if new_input {
                        // Granting input permission cannot upgrade a peer's advertised role.
                        self.peers.get(&device_id).map_or(DeviceRole::Pocket, |peer| {
                            peer.session.remote_device().role
                        })
                    } else {
                        DeviceRole::Pocket
                    };
                    let updated_role = updated_dev.role;
                    if self
                        .engine
                        .upsert_peer_device(
                            PlacedDevice::new(updated_dev, placed.origin_x_mm, placed.origin_y_mm),
                            now_ms,
                        )
                        .is_ok()
                    {
                        self.engine.set_peer_physical_capable(
                            &device_id,
                            new_input && updated_role.accepts_edge_crossing(),
                        );
                        self.project_screens(true);
                        let _ = self
                            .notify_tx
                            .send(HubNotification::LayoutChanged(self.build_peer_snapshots()));
                    }
                    if !new_input && self.engine.focus().active_device == device_id {
                        let target = self.local_device.id.clone();
                        self.dispatch_engine(EngineInput::FocusDevice { target, now_ms });
                    }
                }

                if shared_table && self.peers.contains_key(&device_id) {
                    self.sync_tables_with_peer(&device_id);
                }
            }
            HubCommand::SetCircleNames(names) => self.config.circle_names = names,
            HubCommand::SetLocalProfile {
                mode,
                owner_label,
                circle_ids,
            } => {
                self.config.device_mode = mode;
                if !owner_label.trim().is_empty() {
                    owner_label.trim().clone_into(&mut self.config.owner_label);
                }
                self.config.circle_ids = circle_ids;
                let peer_ids: Vec<DeviceId> = self.peers.keys().cloned().collect();
                for peer_id in peer_ids {
                    self.sync_tables_with_peer(&peer_id);
                }
            }
            HubCommand::ReleaseControlLease => {
                self.release_control_lease();
            }
            HubCommand::PublishTableFiles {
                circle_id,
                paths,
                note,
                ttl_ms,
                reply,
            } => {
                let res = self
                    .publish_table_files(circle_id, paths, note, ttl_ms)
                    .await;
                let _ = reply.send(res);
            }
            HubCommand::PublishTableText {
                circle_id,
                text,
                note,
                ttl_ms,
                reply,
            } => {
                let res = self.publish_table_text(&circle_id, &text, note, ttl_ms);
                let _ = reply.send(res);
            }
            HubCommand::RestoreLocalTableItem { item, files } => {
                if !item.is_expired(now_epoch_ms()) {
                    if item.id.0 >= self.next_table_payload_id {
                        self.next_table_payload_id = item.id.0.saturating_add(1);
                    }
                    let circle_id = item.circle_id.clone();
                    self.local_table_items.insert(
                        item.id,
                        StagedTableEntry {
                            item: item.clone(),
                            files,
                        },
                    );
                    self.broadcast_table_control(
                        &circle_id,
                        &ControlMessage::TableItemPublished(Box::new(item)),
                    );
                }
            }
            HubCommand::RemoveTableItem {
                circle_id,
                payload_id,
            } => {
                if self.local_table_items.remove(&payload_id).is_some() {
                    self.broadcast_table_control(
                        &circle_id,
                        &ControlMessage::TableItemRemoved {
                            circle_id: circle_id.clone(),
                            payload_id,
                        },
                    );
                    let _ = self.notify_tx.send(HubNotification::TableItemRemoved {
                        source: self.local_device.id.clone(),
                        circle_id,
                        payload_id,
                    });
                }
            }
            HubCommand::TableMetadata(data) => self.apply_table_metadata(None, data),
            HubCommand::TrackTableTransfer { from, id, meter } => {
                if let Some(peer) = self.peers.get(&from) {
                    peer.table_drops.track(id, &meter);
                } else {
                    meter.failed.store(true, Ordering::Release);
                }
            }
            HubCommand::StageTableItem { item, reply } => {
                let from = &item.source;
                if let Some(peer) = self.peers.get(from)
                    && self.peer_shares_active_circle(from, &item.circle_id)
                    && !item.is_expired(now_epoch_ms())
                {
                    if let Err(e) = peer.table_drops.begin(item.id, &item.kind, reply.clone()) {
                        peer.table_drops.fail_meter(item.id);
                        let _ = reply.send(Err(e));
                    } else if let Err(e) = self.enqueue_control(
                        from,
                        ControlMessage::TableItemTake {
                            circle_id: item.circle_id,
                            payload_id: item.id,
                        },
                    ) {
                        peer.table_drops.fail(item.id, e);
                    }
                } else {
                    if let Some(peer) = self.peers.get(from) {
                        peer.table_drops.fail_meter(item.id);
                    }
                    let _ = reply.send(Err("来源离线或文件已失效".into()));
                }
            }
            HubCommand::TakeTableItem {
                circle_id,
                payload_id,
                from,
            } => {
                if self.enqueue_control(
                    &from,
                    ControlMessage::TableItemTake {
                        circle_id,
                        payload_id,
                    },
                ).is_err() && let Some(peer) = self.peers.get(&from) {
                    peer.table_drops.fail_meter(payload_id);
                }
            }
            HubCommand::SendCircleInvite { target, offer } => {
                let _ = self.enqueue_control(
                    &target,
                    ControlMessage::CircleInviteOffer(Box::new(offer)),
                );
            }
            HubCommand::SendCircleInviteReply { target, reply } => {
                let _ = self.enqueue_control(&target, ControlMessage::CircleInviteReply(reply));
            }
            HubCommand::RequestTableSync { circle_id } => {
                self.broadcast_table_control(
                    &circle_id,
                    &ControlMessage::TableSyncRequest {
                        circle_id: circle_id.clone(),
                    },
                );
            }
            HubCommand::SetEdgeDwellMs { dwell_ms } => {
                self.config.engine_config.resistance.dwell_ms = dwell_ms;
                self.engine.set_edge_dwell_ms(dwell_ms);
            }
            HubCommand::SetPeerCrossingMode { device_id, mode } => {
                self.explicit_crossing_modes.insert(device_id.clone(), mode);
                self.dispatch_engine(EngineInput::SetPeerCrossingMode {
                    device: device_id,
                    mode,
                });
            }
            HubCommand::SetTableDrawerEdge { edge } => {
                self.set_drawer_inside(false);
                if self.config.table_drawer_edge != edge {
                    self.finish_drawer_drag();
                    self.drawer_gesture = DrawerGesture::default();
                }
                self.config.table_drawer_edge = edge;
            }
            HubCommand::DragEdge { target, edge } => self.drag_edge(target, edge),
            HubCommand::DropOnViewer {
                target,
                paths,
                x_px,
                y_px,
            } => {
                self.viewer_drop(target, paths, x_px, y_px);
            }
            HubCommand::DragOutOfViewer { target } => {
                if self.engine.remote_window_target() == Some(&target)
                    && self
                        .engine
                        .remote_window_held_buttons()
                        .contains(&MouseButton::Left)
                {
                    self.pull_drag(&target);
                }
            }
            HubCommand::FocusDevice { target } => {
                self.dispatch_engine(EngineInput::FocusDevice { target, now_ms });
            }
            HubCommand::FocusLocal => {
                self.dispatch_engine(EngineInput::SetRemoteWindowControl {
                    target: None,
                    keyboard_capture: false,
                    now_ms,
                });
                let target = self.local_device.id.clone();
                self.dispatch_engine(EngineInput::FocusDevice { target, now_ms });
            }
            HubCommand::EmergencyEscape => {
                self.clear_transient_slide_override();
                self.dispatch_engine(EngineInput::EmergencyEscape { now_ms });
            }
            HubCommand::PublishLocalClipboardNow => {
                self.clipboard_sampled_through = self.next_conn_gen;
                self.poll_and_publish_clipboard(true);
            }
            HubCommand::PublishLocalClipboardIfSequence { sequence } => {
                self.clipboard_sampled_through = self.next_conn_gen;
                if let Ok(Some(meta)) = self.clipboard.read_local_meta()
                    && meta.sequence == sequence
                {
                    self.publish_local_clipboard_change(
                        meta.sequence,
                        meta.mime_types,
                        meta.total_bytes,
                        true,
                    );
                }
            }
            HubCommand::SetFileClipboard { enabled } => {
                self.config.file_clipboard = enabled;
                if !enabled {
                    self.revoke_file_clipboard(None);
                }
            }
            HubCommand::SetAutoMaterializeClipboard { max_bytes } => {
                self.config.auto_materialize_clipboard_max_bytes = max_bytes;
                if max_bytes == 0 {
                    self.revoke_file_clipboard(None);
                }
            }
            HubCommand::WriteLocalSensitiveClipboard {
                text,
                clear_pending_offer,
            } => {
                self.begin_local_clipboard_write();
                if let Err(e) = self.clipboard.write_local_text(&text, true) {
                    let _ = self.notify_tx.send(HubNotification::Warning(format!(
                        "write clipboard failed: {e}"
                    )));
                } else {
                    if let Some(offer_id) = clear_pending_offer
                        && self
                            .pending_inline_clipboard
                            .as_ref()
                            .is_some_and(|p| p.offer_id == offer_id)
                    {
                        self.pending_inline_clipboard = None;
                    }
                    self.finish_local_clipboard_write(None);
                }
            }
            HubCommand::PublishInlineClipboard {
                text,
                sensitive,
                label,
                targets,
                expires_at,
                ack_reply,
            } => {
                self.publish_inline_clipboard(text, sensitive, label, targets, expires_at, ack_reply);
            }
            HubCommand::RequestRemoteClipboardPaste { mime_type } => {
                if self.try_materialize_pending_inline(None, &mime_type) {
                    return false;
                }
                if let Some(offer) = self
                    .engine
                    .clipboard()
                    .resolve_paste(&self.local_device.id, &mime_type)
                    .cloned()
                    && let Some(peer) = self.peers.get(&offer.source)
                {
                    let conn_gen = peer.conn_gen;
                    self.record_pending_clipboard_fetch(
                        offer.source,
                        conn_gen,
                        offer.id,
                        mime_type.clone(),
                        ClipboardFetchOrigin::Manual,
                    );
                }
                let requester = self.local_device.id.clone();
                self.dispatch_engine(EngineInput::RequestClipboardPaste {
                    requester,
                    mime_type,
                });
            }
            HubCommand::PullRemoteClipboard {
                target,
                prefer,
                known_digest,
                max_bytes,
                reply,
            } => {
                self.start_clipboard_pull(&target, prefer, known_digest, max_bytes, reply);
            }
            HubCommand::DropFilesToEdge { edge, paths } => {
                self.stage_and_park_files(edge, paths, now_ms).await;
            }
            HubCommand::SendFilesToPeer {
                target,
                edge,
                paths,
                reply,
            } => {
                let Some(peer) = self.peers.get(&target) else {
                    let _ = reply.send(Err("接收设备已断开".into()));
                    return false;
                };
                let generation = peer.conn_gen;
                let include_dirs = peer.supports_file_clipboard;
                let tx = self.wire_tx.clone();
                tokio::spawn(async move {
                    let batch = collect_transfer_files(&paths, include_dirs).await;
                    let _ = tx.send(PeerWireEvent::DirectFilesReady {
                        target,
                        generation,
                        edge,
                        batch,
                        reply,
                    });
                });
            }
            HubCommand::TakeShelfItem { payload_id, from } => {
                let target = self.local_device.id.clone();
                let msg = ControlMessage::ShelfTake { payload_id, target };
                if let Some(peer_id) = from {
                    if let Some(peer) = self.peers.get(&peer_id)
                        && let Some(folders) = peer.empty_folders.get(&payload_id)
                    {
                        let inbox = self
                            .shared_inbox_dir
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .clone();
                        for folder in folders {
                            let Ok(path) = unbezel_transport::sanitize_relative_path(folder) else {
                                return false;
                            };
                            if let Err(e) =
                                unbezel_transport::bulk::create_shelf_directory(&inbox, &path).await
                            {
                                let _ = self.notify_tx.send(HubNotification::BulkReceiveFailed {
                                    source: peer_id,
                                    conn_gen: peer.conn_gen,
                                    payload_id: Some(payload_id),
                                    error: e.to_string(),
                                });
                                return false;
                            }
                        }
                        let _ = self.notify_tx.send(HubNotification::ShelfFoldersCreated {
                            source: peer_id.clone(),
                            conn_gen: peer.conn_gen,
                            payload_id,
                            folders: folders.clone(),
                        });
                    }
                    let _ = self.enqueue_control(&peer_id, msg);
                } else {
                    self.broadcast_control(&msg);
                }
            }
            HubCommand::ListPeers { reply } => {
                let _ = reply.send(self.build_peer_snapshots());
            }
            HubCommand::GetLocalState { reply } => {
                let _ = reply.send(self.build_local_state_snapshot());
            }
            HubCommand::GetRemoteState { target, reply } => {
                if !self.peers.contains_key(&target) {
                    let _ = reply.send(Err(format!("peer `{target}` is not connected")));
                    return false;
                }
                self.next_remote_req_id = self.next_remote_req_id.wrapping_add(1);
                let request_id = self.next_remote_req_id;
                let deadline = Instant::now() + PENDING_RPC_TTL;
                self.pending_states.insert(
                    request_id,
                    PendingPeerRpc {
                        peer_id: target.clone(),
                        deadline,
                        reply,
                    },
                );
                if let Err(e) =
                    self.enqueue_control(&target, ControlMessage::AgentStateRequest { request_id })
                    && let Some(entry) = self.pending_states.remove(&request_id)
                {
                    let _ = entry
                        .reply
                        .send(Err(format!("send state request failed: {e}")));
                }
            }
            HubCommand::CaptureLocalScreen { request, reply } => {
                let capture = Arc::clone(&self.screen_capture);
                tokio::spawn(async move {
                    let res = tokio::task::spawn_blocking(move || capture.capture_screen(&request))
                        .await
                        .map_err(|e| format!("capture task panicked: {e}"))
                        .and_then(|r| r.map_err(|e| e.to_string()));
                    let _ = reply.send(res);
                });
            }
            HubCommand::CaptureRemoteScreen {
                target,
                mut request,
                reply,
            } => {
                if !self.peers.contains_key(&target) {
                    let _ = reply.send(Err(format!("peer `{target}` is not connected")));
                    return false;
                }
                self.next_remote_req_id = self.next_remote_req_id.wrapping_add(1);
                let request_id = self.next_remote_req_id;
                request.request_id = request_id;
                let deadline = Instant::now() + PENDING_RPC_TTL;
                self.pending_captures.insert(
                    request_id,
                    PendingPeerRpc {
                        peer_id: target.clone(),
                        deadline,
                        reply,
                    },
                );
                if let Err(e) = self.enqueue_control(
                    &target,
                    ControlMessage::AgentCaptureRequest(Box::new(request)),
                ) && let Some(entry) = self.pending_captures.remove(&request_id)
                {
                    let _ = entry
                        .reply
                        .send(Err(format!("send capture request failed: {e}")));
                }
            }
            HubCommand::ExecuteLocalAgentAction { action, reply } => {
                let injector = Arc::clone(&self.injector);
                let clipboard = Arc::clone(&self.clipboard);
                tokio::spawn(async move {
                    let resp = execute_agent_action(0, action, injector, clipboard).await;
                    let _ = reply.send(resp);
                });
            }
            HubCommand::ExecuteRemoteAgentAction {
                target,
                action,
                reply,
            } => {
                if !self.peers.contains_key(&target) {
                    let _ = reply.send(Err(format!("peer `{target}` is not connected")));
                    return false;
                }
                self.next_remote_req_id = self.next_remote_req_id.wrapping_add(1);
                let request_id = self.next_remote_req_id;
                let deadline = Instant::now() + PENDING_RPC_TTL;
                self.pending_actions.insert(
                    request_id,
                    PendingPeerRpc {
                        peer_id: target.clone(),
                        deadline,
                        reply,
                    },
                );
                if let Err(e) = self.enqueue_control(
                    &target,
                    ControlMessage::AgentActionRequest {
                        request_id,
                        action: Box::new(action),
                    },
                ) && let Some(entry) = self.pending_actions.remove(&request_id)
                {
                    let _ = entry
                        .reply
                        .send(Err(format!("send action request failed: {e}")));
                }
            }
            HubCommand::DumpLocalUiTree { request, reply } => {
                let injector = Arc::clone(&self.injector);
                tokio::spawn(async move {
                    let res = tokio::task::spawn_blocking(move || injector.dump_ui_tree(&request))
                        .await
                        .map_err(|e| format!("ui tree task panicked: {e}"))
                        .and_then(|r| r.map_err(|e| e.to_string()));
                    let _ = reply.send(res);
                });
            }
            HubCommand::DumpRemoteUiTree {
                target,
                mut request,
                reply,
            } => {
                if !self.peers.contains_key(&target) {
                    let _ = reply.send(Err(format!("peer `{target}` is not connected")));
                    return false;
                }
                self.next_remote_req_id = self.next_remote_req_id.wrapping_add(1);
                let request_id = self.next_remote_req_id;
                request.request_id = request_id;
                let deadline = Instant::now() + PENDING_RPC_TTL;
                self.pending_ui_trees.insert(
                    request_id,
                    PendingPeerRpc {
                        peer_id: target.clone(),
                        deadline,
                        reply,
                    },
                );
                if let Err(e) =
                    self.enqueue_control(&target, ControlMessage::UiTreeRequest(Box::new(request)))
                    && let Some(entry) = self.pending_ui_trees.remove(&request_id)
                {
                    let _ = entry
                        .reply
                        .send(Err(format!("send ui tree request failed: {e}")));
                }
            }
            HubCommand::GetLocalCapabilities { reply } => {
                let shell_support = self.injector.custom_command_support();
                let mut report = build_local_capability_report_with_shell(
                    &self.local_device,
                    &self.config.local_fingerprint,
                    &self.config.permission_policy,
                    &shell_support,
                );
                crate::shell::describe_file_scope(&mut report, &self.config.inbox_dir);
                let _ = reply.send(report);
            }
            HubCommand::GetRemoteCapabilities { target, reply } => {
                if !self.peers.contains_key(&target) {
                    let _ = reply.send(Err(format!("peer `{target}` is not connected")));
                    return false;
                }
                self.next_remote_req_id = self.next_remote_req_id.wrapping_add(1);
                let request_id = self.next_remote_req_id;
                let deadline = Instant::now() + PENDING_RPC_TTL;
                self.pending_caps.insert(
                    request_id,
                    PendingPeerRpc {
                        peer_id: target.clone(),
                        deadline,
                        reply,
                    },
                );
                if let Err(e) = self.enqueue_control(
                    &target,
                    ControlMessage::CapabilitiesRequest { request_id },
                ) && let Some(entry) = self.pending_caps.remove(&request_id)
                {
                    let _ = entry
                        .reply
                        .send(Err(format!("send capabilities request failed: {e}")));
                }
            }
            HubCommand::TaskEndpoint { target, reply } => {
                let _ = reply.send(self.task_endpoint(&target));
            }
            HubCommand::TaskRpc {
                target,
                fingerprint,
                caller,
                action,
                reply,
            } => {
                if self.task_endpoint(&target).as_ref() != Ok(&fingerprint) {
                    let _ = reply.send(Err(
                        "identity_changed: target changed before task dispatch".into(),
                    ));
                    return false;
                }
                self.next_remote_req_id = self.next_remote_req_id.wrapping_add(1);
                let request_id = self.next_remote_req_id;
                let deadline = Instant::now() + PENDING_RPC_TTL;
                self.pending_tasks.insert(
                    request_id,
                    PendingPeerRpc {
                        peer_id: target.clone(),
                        deadline,
                        reply,
                    },
                );
                let msg = ControlMessage::TaskRequest {
                    request_id,
                    caller,
                    action,
                };
                if let Err(e) = self.enqueue_control_with_expiry(&target, msg, Some(deadline))
                    && let Some(entry) = self.pending_tasks.remove(&request_id)
                {
                    let _ = entry.reply.send(Err(e));
                }
            }
            HubCommand::ExecRemoteCommand {
                target,
                mut request,
                reply,
            } => {
                if !self.peers.contains_key(&target) {
                    let _ = reply.send(Err(format!("peer `{target}` is not connected")));
                    return false;
                }
                self.next_remote_req_id = self.next_remote_req_id.wrapping_add(1);
                let request_id = self.next_remote_req_id;
                request.request_id = request_id;
                let ttl_ms = if request.timeout_ms == 0 {
                    40_000
                } else {
                    request.timeout_ms.saturating_add(15_000).clamp(35_000, 320_000)
                };
                let deadline = Instant::now() + Duration::from_millis(ttl_ms);
                self.pending_cmds.insert(
                    request_id,
                    PendingPeerRpc {
                        peer_id: target.clone(),
                        deadline,
                        reply,
                    },
                );
                if let Err(e) = self.enqueue_control(
                    &target,
                    ControlMessage::RemoteCommandExec(Box::new(request)),
                ) && let Some(entry) = self.pending_cmds.remove(&request_id)
                {
                    let _ = entry
                        .reply
                        .send(Err(format!("send remote command failed: {e}")));
                }
            }
            HubCommand::CancelRemoteCommand { target, request_id } => {
                let _ = self.enqueue_control(
                    &target,
                    ControlMessage::RemoteCommandCancel { request_id },
                );
            }
            HubCommand::PushFile {
                target,
                local_path,
                remote_path,
                overwrite,
                reply,
            } => {
                let Some(session) = self.peers.get(&target).map(|p| p.session.clone()) else {
                    let _ = reply.send(Err(format!("peer `{target}` is not connected")));
                    return false;
                };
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
                let now = Instant::now();
                let (prep_tx, prep_rx) = oneshot::channel();
                self.pending_file_prepares.insert(
                    request_id,
                    PendingPeerRpc {
                        peer_id: target.clone(),
                        deadline: now + PENDING_RPC_TTL,
                        reply: prep_tx,
                    },
                );
                let (done_tx, done_rx) = oneshot::channel();
                self.pending_file_pushes.insert(
                    request_id,
                    PendingPeerRpc {
                        peer_id: target.clone(),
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
                if let Err(e) = self.enqueue_control(
                    &target,
                    ControlMessage::FileWritePrepare(Box::new(prep_req)),
                ) {
                    self.pending_file_prepares.remove(&request_id);
                    self.pending_file_pushes.remove(&request_id);
                    let _ = reply.send(Err(format!("send file prepare failed: {e}")));
                    return false;
                }

                let bulk_tx_counter = self.flight.bulk_bytes_tx_counter();
                let push_bytes = meta.len();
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
                    bulk_tx_counter.fetch_add(push_bytes, Ordering::Relaxed);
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
            HubCommand::PullFile {
                target,
                remote_path,
                local_path,
                overwrite,
                reply,
            } => {
                if !self.peers.contains_key(&target) {
                    let _ = reply.send(Err(format!("peer `{target}` is not connected")));
                    return false;
                }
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
                    PendingHubPull {
                        peer_id: target.clone(),
                        deadline,
                        local_path,
                        overwrite,
                        reply,
                    },
                );
                if let Err(e) = self.enqueue_control(
                    &target,
                    ControlMessage::FileReadReq(Box::new(FileReadRequest {
                        request_id,
                        path: remote_path,
                    })),
                ) && let Some(entry) = self.pending_file_pulls.remove(&request_id)
                {
                    let _ = entry
                        .reply
                        .send(Err(format!("send file read request failed: {e}")));
                }
            }
            HubCommand::UpdateLocalDisplay(display) => {
                self.update_desktop(unbezel_platform::DesktopGeometry::single(display), now_ms);
            }
            HubCommand::UpdateDesktop(desktop) => self.update_desktop(desktop, now_ms),
            HubCommand::SetScreenActive(active) => self.set_screen_active(active),
            HubCommand::BroadcastUpdateStatus(status) => {
                self.broadcast_control(&ControlMessage::AppUpdateStatus(Box::new(status)));
            }
            HubCommand::SendUpdateStatus { target, status } => {
                let _ = self.enqueue_control(
                    &target,
                    ControlMessage::AppUpdateStatus(Box::new(status)),
                );
            }
            HubCommand::QueryPeerUpdateStatus { target } => {
                if let Some(id) = target {
                    let _ = self.enqueue_control(&id, ControlMessage::AppUpdateQuery);
                } else {
                    self.broadcast_control(&ControlMessage::AppUpdateQuery);
                }
            }
            HubCommand::TriggerRemoteUpdate { target, request } => {
                if let Err(e) = self.enqueue_control(
                    &target,
                    ControlMessage::AppUpdateTrigger(Box::new(request)),
                ) {
                    let _ = self.notify_tx.send(HubNotification::Warning(format!(
                        "向 {} 发送更新指令失败: {e}",
                        target.as_str()
                    )));
                }
            }
            HubCommand::GetDiagnostics { reply } => {
                let _ = reply.send(self.build_diagnostics_snapshot());
            }
            HubCommand::SendSpaceSync { target, payload } => {
                if self.peers.get(&target).is_some_and(|peer| {
                    peer.supports_space_sync && peer.session.personal_link().is_none()
                }) {
                    let _ = self.enqueue_control(&target, ControlMessage::SpaceSync(payload));
                }
            }
            HubCommand::SendDeskLayoutSync { target, payload } => {
                if self
                    .peers
                    .get(&target)
                    .is_some_and(|peer| peer.supports_layout_sync && peer.session.personal_link().is_none())
                {
                    let _ = self.enqueue_control(&target, ControlMessage::DeskLayoutSync(payload));
                }
            }
            HubCommand::GetLocalLogs { limit, reply } => {
                let _ = reply.send(self.log_store.recent(limit));
            }
            HubCommand::StartTrace {
                duration_secs,
                reply,
            } => {
                let status = self.usp_streams.diag().trace().start(duration_secs);
                self.log_store.record(
                    "info",
                    "diag",
                    format!("started latency trace recording ({duration_secs}s)"),
                );
                let _ = reply.send(status);
            }
            HubCommand::StopTrace { reply } => {
                let status = self.usp_streams.diag().trace().stop();
                self.log_store.record(
                    "info",
                    "diag",
                    format!(
                        "stopped latency trace recording ({} samples)",
                        status.sample_count
                    ),
                );
                let _ = reply.send(status);
            }
            HubCommand::GetTraceStatus { reply } => {
                let _ = reply.send(self.usp_streams.diag().trace().status());
            }
            HubCommand::GetTrafficSummary { reply } => {
                let (bulk_bytes_rx, bulk_bytes_tx) = self.flight.bulk_bytes();
                let _ = reply.send(RuntimeTrafficSnapshot {
                    usp: self.usp_streams.diag().snapshot_traffic(),
                    bulk_bytes_rx,
                    bulk_bytes_tx,
                });
            }
            HubCommand::GetTraceSamples { reply } => {
                let trace = self.usp_streams.diag().trace();
                let _ = reply.send((trace.status(), trace.snapshot_samples()));
            }
            HubCommand::GetTraceBundle { reply } => {
                let trace = self.usp_streams.diag().trace();
                let _ = reply.send((
                    trace.status(),
                    trace.snapshot_samples(),
                    trace.snapshot_anomalies(),
                ));
            }
            HubCommand::MarkTraceAnomaly { reason, reply } => {
                let clean_reason = {
                    let trimmed = reason.trim();
                    if trimmed.is_empty() {
                        "manual_mark".to_owned()
                    } else {
                        trimmed.to_owned()
                    }
                };
                let trace = self.usp_streams.diag().trace();
                let _ = trace.trigger_anomaly(
                    &clean_reason,
                    format!("manual stutter mark: {clean_reason}"),
                    true,
                );
                let status = trace.status();
                self.log_store.record(
                    "info",
                    "diag",
                    format!(
                        "marked latency stutter anomaly (reason={clean_reason}, anomalies={})",
                        status.anomaly_count
                    ),
                );
                let _ = reply.send(status);
            }
            HubCommand::RecordEdgeGlowEvent { reopen, detail } => {
                let now_ms = self.now_ms();
                self.flight.record_edge_glow_event(now_ms, reopen, detail.clone());
                self.log_store.record("perf", "edge", detail.clone());
                self.usp_streams.diag().trace().record_fast(
                    TraceEventKind::EdgeApproach,
                    0,
                    None,
                    0,
                    0,
                    false,
                    0,
                    0,
                    0,
                    0,
                    Some(detail),
                );
            }
            HubCommand::GetRemoteDiagnostics {
                target,
                include_logs,
                log_limit,
                reply,
            } => {
                let Some(peer) = self.peers.get(&target) else {
                    let _ = reply.send(Err(format!(
                        "{}: peer `{target}` is not connected",
                        DenialReason::DeviceOffline.as_code()
                    )));
                    return false;
                };
                if !peer.supports_diagnostics {
                    if !peer.session.is_protocol_v4()
                        && peer.connected_at.elapsed() < DIAG_NEGOTIATION_GRACE
                    {
                        let _ = reply.send(Err(format!(
                            "{DIAG_NEGOTIATING_PREFIX} awaiting capability advertisement from `{target}`"
                        )));
                    } else {
                        let _ = reply.send(Err(format!(
                            "{}: peer `{target}` does not support remote diagnostics (upgrade Unbezel on that device)",
                            DenialReason::PlatformUnsupported.as_code()
                        )));
                    }
                    return false;
                }
                let conn_gen = peer.conn_gen;
                self.next_remote_req_id = self.next_remote_req_id.wrapping_add(1);
                let request_id = self.next_remote_req_id;
                let deadline = Instant::now() + PENDING_RPC_TTL;
                self.pending_diagnostics.insert(
                    request_id,
                    PendingDiagRpc {
                        peer_id: target.clone(),
                        conn_gen,
                        deadline,
                        reply,
                    },
                );
                if let Err(e) = self.enqueue_control(
                    &target,
                    ControlMessage::DiagnosticsRequest {
                        request_id,
                        include_logs,
                        log_limit: log_limit.min(500),
                    },
                ) && let Some(entry) = self.pending_diagnostics.remove(&request_id)
                {
                    let _ = entry
                        .reply
                        .send(Err(format!("send diagnostics request failed: {e}")));
                }
            }
            HubCommand::StartUspStream {
                target,
                request,
                reply,
            } => {
                self.handle_start_usp_stream(target, request, reply);
            }
            HubCommand::StopUspStream { session_id, reason } => {
                let msg = reason.unwrap_or_else(|| "viewer stopped stream".to_owned());
                // Capability and relay preparation have no assigned session ID yet.
                // A stop addressed to an older viewer must not cancel either one.
                if session_id.is_none() {
                    self.relayed_offer_nonce = self.relayed_offer_nonce.wrapping_add(1);
                    self.in_flight_relayed_offers.clear();
                    self.usp_prewarm_pending_nonces.clear();
                    for (_, pending) in self.pending_usp_cap_starts.drain() {
                        let _ = pending.reply.send(Err(msg.clone()));
                        let _ = self.notify_tx.send(HubNotification::UspStreamStopped {
                            request_id: pending.request.request_id,
                            session_id: 0,
                            target: Some(pending.peer_id),
                            reason: msg.clone(),
                            is_error: false,
                        });
                    }
                }
                self.clear_usp_viewer_matching(None, session_id);
                for (peer_id, sid) in self.usp_streams.stop_viewer_stream(session_id, &msg) {
                    let _ = self.enqueue_control(
                        &peer_id,
                        ControlMessage::StreamStop {
                            session_id: sid,
                            reason: Some(msg.clone()),
                        },
                    );
                }
            }
            HubCommand::StopUspStreamForPeer { target, reason } => {
                let msg = reason.unwrap_or_else(|| "viewer stopped stream".to_owned());
                if let Some(peer_id) = target {
                    if let Some(pending) = self.pending_usp_cap_starts.remove(&peer_id) {
                        let _ = pending.reply.send(Err(msg.clone()));
                        let _ = self.notify_tx.send(HubNotification::UspStreamStopped {
                            request_id: pending.request.request_id,
                            session_id: 0,
                            target: Some(pending.peer_id),
                            reason: msg.clone(),
                            is_error: false,
                        });
                    }
                    self.clear_usp_viewer_for_peer(&peer_id);
                    for (stopped_peer, sid) in self
                        .usp_streams
                        .stop_viewer_stream_for_target(Some(&peer_id), &msg)
                    {
                        let _ = self.enqueue_control(
                            &stopped_peer,
                            ControlMessage::StreamStop {
                                session_id: sid,
                                reason: Some(msg.clone()),
                            },
                        );
                    }
                } else {
                    let _ = self.usp_streams.stop_viewer_stream_for_target(None, &msg);
                }
            }
            HubCommand::SetUspAudioMuted { session_id, muted } => {
                let _ = self.usp_streams.set_viewer_audio_muted(session_id, muted);
            }
            HubCommand::ParkUspStreamKeepWarm {
                session_id,
                timeout_ms,
            } => {
                let clamped = timeout_ms.clamp(1, 60_000);
                let _ = self.usp_streams.park_viewer_stream_keep_warm(
                    session_id,
                    clamped,
                    Instant::now(),
                );
            }
            HubCommand::CancelUspStreamKeepWarm { session_id } => {
                let _ = self.usp_streams.cancel_viewer_keep_warm(session_id);
            }
            HubCommand::DisconnectRemoteController { peer_id } => {
                let stopped = self.usp_streams.stop_outgoing_senders(peer_id.as_ref());
                let mut affected_peers: HashSet<DeviceId> = HashSet::new();
                if let Some(ref target) = peer_id {
                    affected_peers.insert(target.clone());
                }
                for (viewer_id, sid) in stopped {
                    affected_peers.insert(viewer_id.clone());
                    let _ = self.enqueue_control(
                        &viewer_id,
                        ControlMessage::StreamStop {
                            session_id: sid,
                            reason: Some("stopped_by_host: 对方已断开远程控制".to_owned()),
                        },
                    );
                }
                let should_release_lease = match (&peer_id, &self.controlling_peer) {
                    (None, Some(holder)) => {
                        affected_peers.insert(holder.clone());
                        true
                    }
                    (Some(target), Some(holder)) if target == holder => {
                        affected_peers.insert(holder.clone());
                        true
                    }
                    _ => false,
                };
                if should_release_lease {
                    self.release_control_lease_internal(false, false);
                } else {
                    let _ = self.injector.release_all();
                }
                let cooldown_until = Instant::now() + HOST_DISCONNECT_INPUT_COOLDOWN;
                for id in &affected_peers {
                    if let Some(peer) = self.peers.get_mut(id) {
                        peer.entry_warp.force_revoke();
                    }
                    self.host_disconnect_cooldown
                        .insert(id.clone(), cooldown_until);
                    let _ = self.enqueue_control(
                        id,
                        ControlMessage::ControlBusy {
                            holder: self.local_device.id.clone(),
                            holder_label: self.local_device.name.clone(),
                        },
                    );
                }
                // Local host user explicitly disconnected remote controller: restore display
                // profiles and tear down privacy curtain without locking the local user out.
                self.restore_display_profiles_for_peer(peer_id.as_ref());
                self.teardown_privacy_curtain_for_peer(peer_id.as_ref(), false);
                self.sync_host_control_status();
            }
            HubCommand::GetUspActiveWorkers { reply } => {
                let _ = reply.send(self.usp_streams.active_worker_count());
            }
            HubCommand::SetRemoteWindowControl {
                target,
                keyboard_capture,
            } => {
                let allowed_target = target.filter(|id| {
                    self.peers.contains_key(id) && self.effective_peer_policy(id).input_control
                });
                let now_ms = self.now_ms();
                self.dispatch_engine(EngineInput::SetRemoteWindowControl {
                    target: allowed_target,
                    keyboard_capture,
                    now_ms,
                });
            }
            HubCommand::SetRemoteWindowRelativeLock { target, locked } => {
                let allowed_target = target.filter(|id| {
                    self.peers.contains_key(id) && self.effective_peer_policy(id).input_control
                });
                let now_ms = self.now_ms();
                self.dispatch_engine(EngineInput::SetRemoteWindowRelativeLock {
                    target: allowed_target,
                    locked,
                    now_ms,
                });
            }
            HubCommand::RemoteWindowPointerMove { target, x_px, y_px } => {
                if self.peers.contains_key(&target)
                    && self.effective_peer_policy(&target).input_control
                {
                    self.dispatch_engine(EngineInput::RemoteWindowPointerMove {
                        target,
                        x_px,
                        y_px,
                    });
                }
            }
            HubCommand::RemoteWindowMouseButton {
                target,
                x_px,
                y_px,
                button,
                state,
            } => {
                if self.peers.contains_key(&target)
                    && self.effective_peer_policy(&target).input_control
                {
                    if self
                        .peers
                        .get(&target)
                        .is_some_and(|p| p.supports_mouse_button_at)
                    {
                        self.dispatch_remote_window_mouse_button_at(
                            &target, x_px, y_px, button, state,
                        );
                    } else {
                        self.dispatch_engine(EngineInput::RemoteWindowMouseButton {
                            target,
                            x_px,
                            y_px,
                            button,
                            state,
                        });
                    }
                }
            }
            HubCommand::RemoteWindowScroll {
                target,
                x_px,
                y_px,
                dx,
                dy,
            } => {
                if self.peers.contains_key(&target)
                    && self.effective_peer_policy(&target).input_control
                {
                    self.dispatch_engine(EngineInput::RemoteWindowScroll {
                        target,
                        x_px,
                        y_px,
                        dx,
                        dy,
                    });
                }
            }
            HubCommand::RemoteWindowHotkey {
                target,
                modifiers,
                key,
            } => {
                if self.peers.contains_key(&target)
                    && self.effective_peer_policy(&target).input_control
                {
                    self.dispatch_engine(EngineInput::RemoteWindowHotkey {
                        target,
                        modifiers,
                        key,
                    });
                }
            }
            HubCommand::RemoteWindowPointerDelta { target, dx, dy } => {
                if self.peers.contains_key(&target)
                    && self.effective_peer_policy(&target).input_control
                {
                    self.dispatch_engine(EngineInput::RemoteWindowPointerDelta { target, dx, dy });
                }
            }
            HubCommand::RemoteWindowRelativeMouseButton {
                target,
                button,
                state,
            } => {
                if self.peers.contains_key(&target)
                    && self.effective_peer_policy(&target).input_control
                {
                    self.dispatch_engine(EngineInput::RemoteWindowRelativeMouseButton {
                        target,
                        button,
                        state,
                    });
                }
            }
            HubCommand::RemoteWindowRelativeScroll { target, dx, dy } => {
                if self.peers.contains_key(&target)
                    && self.effective_peer_policy(&target).input_control
                {
                    self.dispatch_engine(EngineInput::RemoteWindowRelativeScroll {
                        target,
                        dx,
                        dy,
                    });
                }
            }
            HubCommand::RemoteWindowInputText { target, text } => {
                if self
                    .peers
                    .get(&target)
                    .is_some_and(|p| p.supports_input_text)
                    && self.effective_peer_policy(&target).input_control
                {
                    self.dispatch_engine(EngineInput::RemoteWindowInputText { target, text });
                }
            }
            HubCommand::SetAllowRemoteAccess { allow } => {
                self.config.allow_remote_access = allow;
                self.enforce_usp_sender_permissions();
            }
            HubCommand::SendWakeOnLan {
                target_fingerprint,
                target_device_id,
                mac_address,
                broadcast_ipv4,
                proxy_peer,
                reply,
            } => {
                self.handle_send_wake_on_lan(
                    target_fingerprint,
                    target_device_id,
                    mac_address,
                    broadcast_ipv4,
                    proxy_peer,
                    reply,
                );
            }
            HubCommand::RebindPeerRelayUdp {
                peer_id,
                timeout,
                reply,
            } => {
                let Some(peer) = self.peers.get(&peer_id) else {
                    let _ = reply.send(Err("peer is not connected".to_owned()));
                    return false;
                };
                if !peer.session.supports_relay_rebind() {
                    let _ = reply.send(Err(
                        "peer session does not use a rebindable relay socket".to_owned()
                    ));
                    return false;
                }
                let session = peer.session.clone();
                tokio::spawn(async move {
                    let res = session
                        .rebind_relay_udp(timeout)
                        .await
                        .map(|_| ())
                        .map_err(|e| e.to_string());
                    let _ = reply.send(res);
                });
            }
            HubCommand::ProbePeerControl {
                peer_id,
                timeout,
                reply,
            } => {
                if !self.peers.contains_key(&peer_id) {
                    let _ = reply.send(false);
                    return false;
                }
                // Tag probe timestamps in the upper bit range so normal wall-clock heartbeats
                // never collide with active foreground control probes.
                let token = (1_u64 << 62) | self.next_probe_seq;
                self.next_probe_seq = self.next_probe_seq.wrapping_add(1).max(1);
                if self
                    .enqueue_control(&peer_id, ControlMessage::Heartbeat { sent_at_ms: token })
                    .is_err()
                {
                    let _ = reply.send(false);
                    return false;
                }
                self.pending_probes
                    .insert((peer_id, token), (Instant::now() + timeout, reply));
            }
            HubCommand::SlideCrossOuterEdge {
                monitor_index,
                edge,
                display_index,
                cursor_frac,
            } => {
                let now_ms = self.now_ms();
                self.dispatch_engine(EngineInput::SlideCrossOuterEdge {
                    monitor_index,
                    edge,
                    display_index,
                    cursor_frac,
                    now_ms,
                });
            }
            HubCommand::ExitSlideMonitor { monitor_index } => {
                let now_ms = self.now_ms();
                self.dispatch_engine(EngineInput::ExitSlideMonitor {
                    monitor_index,
                    now_ms,
                });
            }
            HubCommand::WarpLocalSlideMonitorCursor {
                monitor_index,
                entry_edge,
                cursor_frac,
            } => {
                self.warp_local_slide_monitor_cursor(monitor_index, entry_edge, cursor_frac);
            }
            HubCommand::UpdateRelayEndpoint(endpoint) => {
                let state = endpoint.as_ref().map_or_else(
                    || "disabled".to_owned(),
                    |ep| format!("enabled ({})", ep.control_addr),
                );
                self.config.wan_relay_control = endpoint;
                self.log_store.record(
                    "info",
                    "hub",
                    format!("relay media control endpoint updated: {state}"),
                );
            }
            HubCommand::SendWanP2pSignal { target, signal } => {
                let can_send = self
                    .peers
                    .get(&target)
                    .is_some_and(|p| p.supports_wan_p2p && p.session.personal_link().is_some());
                if can_send {
                    let _ = self.enqueue_control(&target, ControlMessage::WanP2pSignal(signal));
                }
            }
            HubCommand::UpgradePath { session, leader } => {
                self.begin_path_upgrade(session, leader);
            }
            HubCommand::RecordP2pAttempt(record) => {
                self.flight.record_p2p_attempt(*record);
            }
            HubCommand::SetWorkspaceMode(mode) => {
                self.set_workspace_mode(mode);
            }
            HubCommand::SetSlideOverrideModifier(modifier) => {
                self.set_slide_override_modifier(modifier);
            }
            HubCommand::SetSlideOverrideActive(active) => {
                self.set_slide_override_active(active);
            }
            HubCommand::UpsertReachablePeer {
                device,
                fingerprint,
                origin_mm,
                preferred_edge,
            } => {
                self.upsert_reachable_peer(device, &fingerprint, origin_mm, preferred_edge);
            }
            HubCommand::RemoveReachablePeer { device_id } => {
                self.remove_reachable_peer(&device_id);
            }
            HubCommand::PromotePhysicalToSlide { edge } => {
                self.dispatch_engine(EngineInput::PromotePhysicalToSlide { edge, now_ms });
            }
            HubCommand::DemoteSlideToPhysical => {
                self.dispatch_engine(EngineInput::DemoteSlideToPhysical {
                    entry_x_px: None,
                    entry_y_px: None,
                    now_ms,
                });
            }
            HubCommand::DemoteTargetToPhysical { device_id } => {
                self.dispatch_engine(EngineInput::DemoteTargetToPhysical {
                    target: device_id,
                    entry_x_px: None,
                    entry_y_px: None,
                    now_ms,
                });
            }
            HubCommand::SyncSlideViewportTarget {
                device_id,
                monitor_index,
                edge,
            } => {
                self.dispatch_engine(EngineInput::SyncSlideViewportTarget {
                    target: device_id,
                    monitor_index,
                    edge,
                    now_ms,
                });
            }
            HubCommand::WakeRemoteDisplay {
                device_id,
                slide_in,
            } => {
                self.wake_remote_display(device_id, slide_in);
            }
            HubCommand::SetRemoteDisplayProfile {
                device_id,
                display_index,
                width,
                height,
                scale_factor,
                restore,
            } => {
                self.set_remote_display_profile(
                    device_id,
                    display_index,
                    width,
                    height,
                    scale_factor,
                    restore,
                );
            }
            HubCommand::SetRemotePrivacyCurtain { device_id, config } => {
                self.set_remote_privacy_curtain(device_id, config);
            }
            HubCommand::SetPrivacySettings {
                allow_privacy_curtain,
                lock_on_remote_disconnect,
            } => {
                self.set_privacy_settings(allow_privacy_curtain, lock_on_remote_disconnect);
            }
            HubCommand::GetSnapshot { reply } => {
                let _ = reply.send(self.build_hub_snapshot());
            }
            HubCommand::PublishDeviceNotification {
                notification,
                target,
                reply,
            } => {
                let res = self.publish_device_notification(notification, target);
                if let Some(reply) = reply {
                    let _ = reply.send(res);
                }
            }
            HubCommand::DismissDeviceNotification {
                dismiss,
                target,
                reply,
            } => {
                let res = self.dismiss_device_notification(dismiss, target);
                if let Some(reply) = reply {
                    let _ = reply.send(res);
                }
            }
            HubCommand::Shutdown => return true,
        }
        false
    }

    fn handle_incoming_datagram(&mut self, peer_id: &DeviceId, frame: DatagramFrame) {
        match frame {
            DatagramFrame::PointerDelta { dx, dy, .. } => {
                let now = Instant::now();
                let Some((gap_ms, allows_motion)) = self.peers.get_mut(peer_id).map(|peer| {
                    let gap = peer
                        .last_pointer_rx_at
                        .map(|prev| now.saturating_duration_since(prev).as_millis() as u64);
                    peer.last_pointer_rx_at = Some(now);
                    (gap, peer.entry_warp.allows_input())
                }) else {
                    return;
                };
                self.flight.record_pointer_rx(1, gap_ms);
                let gap_us = gap_ms.unwrap_or(0).saturating_mul(1_000);
                if self
                    .usp_streams
                    .diag()
                    .trace()
                    .should_record_pointer(gap_us)
                {
                    self.usp_streams.diag().trace().record_fast(
                        TraceEventKind::InputPointerRx,
                        0,
                        Some(peer_id.as_str()),
                        0,
                        1,
                        false,
                        0,
                        0,
                        gap_us,
                        0,
                        None,
                    );
                }
                if !allows_motion || !self.authorize_input_event(peer_id, true) {
                    return;
                }
                let _ = self.injector.move_delta(dx, dy);
            }
            DatagramFrame::PointerWarp { seq, x_px, y_px } => {
                if !self.effective_peer_policy(peer_id).input_control {
                    return;
                }
                let decision = {
                    let Some(peer) = self.peers.get_mut(peer_id) else {
                        return;
                    };
                    peer.entry_warp.observe_entry(seq)
                };
                match decision {
                    WarpDecision::Accept => {
                        self.flight.record_pointer_rx(1, None);
                        if self.authorize_entry(peer_id) {
                            self.warp_desktop(x_px, y_px);
                        }
                    }
                    WarpDecision::Duplicate => {}
                    WarpDecision::Stale => {
                        self.flight
                            .record_stale_warp_dropped(self.now_ms(), peer_id.as_str(), seq);
                    }
                }
            }
            DatagramFrame::Scroll { dx, dy, .. } => {
                if !dx.is_finite() || !dy.is_finite() || (dx == 0.0 && dy == 0.0) {
                    return;
                }
                let allows_motion = self
                    .peers
                    .get(peer_id)
                    .is_some_and(|peer| peer.entry_warp.allows_input());
                if !allows_motion || !self.authorize_input_event(peer_id, true) {
                    return;
                }
                let _ = self.injector.scroll(dx, dy);
            }
            DatagramFrame::Ping { seq, sent_at_us } => {
                if let Some(peer) = self.peers.get(peer_id)
                    && peer
                        .session
                        .send_datagram(&DatagramFrame::Pong { seq, sent_at_us })
                        .is_ok()
                {
                    self.flight.inc_datagrams_tx();
                }
            }
            DatagramFrame::Pong { .. } => {}
        }
    }

    #[allow(clippy::too_many_lines)]
    async fn handle_incoming_control(
        &mut self,
        peer_id: &DeviceId,
        conn_gen: u64,
        msg: ControlMessage,
    ) {
        let now_ms = self.now_ms();
        match msg {
            ControlMessage::Heartbeat { sent_at_ms } => {
                self.dispatch_engine(EngineInput::HeartbeatReceived {
                    device: peer_id.clone(),
                    now_ms,
                });
                let _ = self.enqueue_control(
                    peer_id,
                    ControlMessage::HeartbeatAck { sent_at_ms },
                );
            }
            ControlMessage::HeartbeatAck { sent_at_ms } => {
                if let Some((_, reply)) = self.pending_probes.remove(&(peer_id.clone(), sent_at_ms))
                {
                    let _ = reply.send(true);
                }
                self.dispatch_engine(EngineInput::HeartbeatReceived {
                    device: peer_id.clone(),
                    now_ms,
                });
            }
            ControlMessage::FocusEnter {
                target,
                entry_x_px,
                entry_y_px,
                generation,
            } => {
                if target != self.local_device.id
                    || !self.effective_peer_policy(peer_id).input_control
                {
                    return;
                }
                let Some(peer) = self.peers.get_mut(peer_id) else {
                    return;
                };
                // A companion warp already attempted the grant. A late copy
                // must never evict a subsequent holder or undo a local revoke.
                if peer.entry_warp.observe_entry(generation as u32) == WarpDecision::Accept
                    && self.authorize_entry(peer_id)
                {
                    self.warp_desktop(entry_x_px, entry_y_px);
                }
            }
            ControlMessage::FocusLeave { generation, .. } => {
                let should_release = self
                    .peers
                    .get_mut(peer_id)
                    .is_none_or(|peer| peer.entry_warp.observe_leave(generation as u32));
                if !should_release {
                    return;
                }
                if self.controlling_peer.as_ref() == Some(peer_id) {
                    self.release_control_lease_internal(false, false);
                }
                if !self.is_peer_streaming_outgoing(peer_id) {
                    self.restore_display_profiles_for_peer(Some(peer_id));
                    self.teardown_privacy_curtain_for_peer(Some(peer_id), true);
                }
            }
            ControlMessage::ReleaseAllInputs => {
                // Physical/slide handoffs clear held inputs on the same lease.
                // FocusLeave ends the lease separately.
                if self.controlling_peer.as_ref() == Some(peer_id) {
                    self.end_control_drag();
                    let _ = self.injector.release_all();
                }
            }
            ControlMessage::Key { code, state } => {
                if !self.authorize_input_event(peer_id, state == KeyState::Down) {
                    return;
                }
                if state == KeyState::Down
                    && code == KeyCode::Delete
                    && self.local_device.platform == Platform::Windows
                {
                    let held = self.injector.held_keys();
                    let has_ctrl = held.contains(&KeyCode::ControlLeft)
                        || held.contains(&KeyCode::ControlRight);
                    let has_alt =
                        held.contains(&KeyCode::AltLeft) || held.contains(&KeyCode::AltRight);
                    if has_ctrl && has_alt {
                        let _ = self.injector.release_all();
                        if let Err(err) = self.injector.send_sas() {
                            let code = match err {
                                PlatformError::PermissionDenied(_) => {
                                    RemoteInputErrorCode::SasElevationRequired
                                }
                                _ => RemoteInputErrorCode::Unspecified,
                            };
                            let message = format!(
                                "Windows 安全选项（Ctrl+Alt+Del）发送失败：{err}。请在 Windows 端开启提权输入助手或以管理员身份运行。"
                            );
                            let _ = self
                                .notify_tx
                                .send(HubNotification::Warning(message.clone()));
                            if self
                                .peers
                                .get(peer_id)
                                .is_some_and(|p| p.supports_input_text)
                            {
                                let _ = self.enqueue_control(
                                    peer_id,
                                    ControlMessage::InputFeedback { code, message },
                                );
                            }
                        }
                        return;
                    }
                }
                let _ = self.injector.key(code, state);
            }
            ControlMessage::MouseButton { button, state } => {
                if !self.authorize_input_event(peer_id, state == ButtonState::Down) {
                    return;
                }
                self.observe_drag_button(peer_id, button, state);
                let _ = self.injector.mouse_button(button, state);
            }
            ControlMessage::MouseButtonAt {
                button,
                state,
                x_px,
                y_px,
                generation,
            } => {
                if !x_px.is_finite()
                    || !y_px.is_finite()
                    || !self.effective_peer_policy(peer_id).input_control
                {
                    return;
                }
                let seq = generation as u32;
                let (was_behind_active, decision, live_after_completed) = {
                    let Some(peer) = self.peers.get_mut(peer_id) else {
                        return;
                    };
                    let behind = peer.entry_warp.active_gen_is_newer_than(seq);
                    let decision = peer.entry_warp.observe_entry(seq);
                    let live = peer.entry_warp.is_live_after_completed(seq);
                    (behind, decision, live)
                };
                let authorized = match decision {
                    WarpDecision::Accept => self.authorize_entry(peer_id),
                    WarpDecision::Duplicate | WarpDecision::Stale => {
                        live_after_completed && self.authorize_input_event(peer_id, false)
                    }
                };
                if !authorized {
                    return;
                }
                let restore_cursor = (was_behind_active && state == ButtonState::Up)
                    .then(|| self.injector.cursor_position());
                self.observe_drag_button(peer_id, button, state);
                self.mouse_button_desktop_at(x_px, y_px, button, state);
                if let Some((rx, ry)) = restore_cursor
                    && self.injector.held_buttons().is_empty()
                {
                    let _ = self.injector.warp_absolute(rx, ry);
                }
            }
            ControlMessage::FileDrag(msg) => self.on_drag_message(peer_id, conn_gen, *msg),
            ControlMessage::ForegroundAppChanged { device, app_name } => {
                self.dispatch_engine(EngineInput::SetForegroundApp { device, app_name });
            }
            ControlMessage::ClipboardOffer(offer) => {
                // Gate 2 (Receive): enforce per-peer clipboard isolation & shared-device boundary.
                if self.config.device_mode == DeviceMode::Shared
                    || offer.source != *peer_id
                    || !self.engine.clipboard().is_fresh(&offer)
                    || !self.effective_peer_policy(peer_id).allows_clipboard_auto_sync()
                {
                    return;
                }
                if matches!(offer.kind, PayloadKind::Files { .. }) {
                    self.receive_file_clipboard(peer_id, conn_gen, offer);
                    return;
                }
                self.pending_inline_clipboard = None;
                self.last_clipboard_offer = Some(offer.clone());
                self.clipboard_guard
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .active_local_offer = None;
                let _ = self.clipboard.advertise_remote_lazy(&offer);
                let _ = self
                    .notify_tx
                    .send(HubNotification::ClipboardOfferReceived(offer.clone()));
                let offer_id = offer.id;
                let effective_auto_max = self.effective_auto_clipboard_max_bytes(peer_id);
                let auto_mime = if effective_auto_max > 0
                    && offer.total_bytes > 0
                    && offer.total_bytes <= effective_auto_max
                {
                    match &offer.kind {
                        PayloadKind::Clipboard { mime_types } => {
                            preferred_auto_clipboard_mime(self.local_device.platform, mime_types)
                                .map(str::to_owned)
                        }
                        _ => None,
                    }
                } else {
                    None
                };
                self.dispatch_engine(EngineInput::RemoteClipboardOffer(offer));
                if let Some(mime_type) = auto_mime {
                    self.record_pending_clipboard_fetch(
                        peer_id.clone(),
                        conn_gen,
                        offer_id,
                        mime_type.clone(),
                        ClipboardFetchOrigin::Auto,
                    );
                    let requester = self.local_device.id.clone();
                    self.dispatch_engine(EngineInput::RequestClipboardPaste {
                        requester,
                        mime_type,
                    });
                }
            }
            ControlMessage::ClipboardFetchRequest {
                offer_id,
                mime_type,
            } => {
                if mime_type == file_clipboard::UNAVAILABLE && offer_id.is_clipboard_files() {
                    if let Some(peer) = self.peers.get(peer_id) {
                        peer.table_drops
                            .fail(offer_id, "源文件已变化或授权已失效，请重新复制".into());
                    }
                    return;
                }
                if mime_type == file_clipboard::MIME {
                    self.serve_file_clipboard(peer_id, conn_gen, offer_id);
                    return;
                }
                self.serve_clipboard_fetch(peer_id, conn_gen, offer_id, mime_type);
            }
            ControlMessage::ShelfPark(item) => {
                if item.offer.source != *peer_id {
                    return;
                }
                let PayloadKind::Files { entries } = &item.offer.kind else {
                    return;
                };
                if entries.is_empty()
                    || entries.len() > MAX_TABLE_FILES
                    || entries.iter().any(|e| {
                        unbezel_transport::sanitize_relative_path(&e.relative_path).is_err()
                    })
                {
                    return;
                }
                if let Some(peer) = self.peers.get_mut(peer_id) {
                    peer.empty_folders.remove(&item.offer.id);
                    let folders: Vec<_> = entries
                        .iter()
                        .filter(|e| e.is_dir)
                        .map(|e| e.relative_path.clone())
                        .collect();
                    if !folders.is_empty() {
                        if peer.empty_folders.len() >= 32 {
                            peer.empty_folders.pop_first();
                        }
                        peer.empty_folders.insert(item.offer.id, folders);
                    }
                }
                self.shelf_count = self.shelf_count.saturating_add(1);
                let _ = self
                    .edge_catcher
                    .set_active_edge(Some(item.origin_edge.opposite()), self.shelf_count);
                let _ = self.notify_tx.send(HubNotification::ShelfParked(item));
            }
            ControlMessage::ShelfTake { payload_id, .. } => {
                self.serve_shelf_take(peer_id, payload_id);
            }
            ControlMessage::AgentCaptureRequest(req) => {
                self.serve_agent_capture(peer_id, *req);
            }
            ControlMessage::AgentCaptureError { request_id, error } => {
                if let Some(entry) = self.pending_captures.remove(&request_id) {
                    let _ = entry.reply.send(Err(error));
                }
            }
            ControlMessage::AgentActionRequest { request_id, action } => {
                self.serve_agent_action(peer_id, request_id, *action);
            }
            ControlMessage::AgentActionResponse(resp) => {
                if let Some(entry) = self.pending_actions.remove(&resp.request_id) {
                    let _ = entry.reply.send(Ok(*resp));
                }
            }
            ControlMessage::AgentStateRequest { request_id } => {
                let snapshot = self.build_local_state_snapshot();
                let _ = self.enqueue_control(
                    peer_id,
                    ControlMessage::AgentStateResponse {
                        request_id,
                        snapshot: Box::new(snapshot),
                    },
                );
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
                let effective_policy = self.effective_agent_policy_for(peer_id);
                let shell_support = self.injector.custom_command_support();
                let mut report = build_local_capability_report_with_shell(
                    &self.local_device,
                    &self.config.local_fingerprint,
                    &effective_policy,
                    &shell_support,
                );
                crate::shell::describe_file_scope(&mut report, &self.config.inbox_dir);
                let _ = self.enqueue_control(
                    peer_id,
                    ControlMessage::CapabilitiesResponse {
                        request_id,
                        report: Box::new(report),
                    },
                );
            }
            ControlMessage::CapabilitiesResponse { request_id, report } => {
                if self
                    .pending_caps
                    .get(&request_id)
                    .is_some_and(|p| p.peer_id == *peer_id)
                    && let Some(entry) = self.pending_caps.remove(&request_id)
                {
                    let _ = entry.reply.send(Ok(*report));
                }
            }
            ControlMessage::UiTreeRequest(req) => {
                self.serve_ui_tree(peer_id, *req);
            }
            ControlMessage::UiTreeResponse(resp) => {
                if let Some(entry) = self.pending_ui_trees.remove(&resp.request_id) {
                    let _ = entry.reply.send(Ok(*resp));
                }
            }
            ControlMessage::TaskRequest {
                request_id,
                caller,
                action,
            } => {
                self.serve_task(peer_id, request_id, caller, *action);
            }
            ControlMessage::TaskResponse { request_id, result } => {
                if self
                    .pending_tasks
                    .get(&request_id)
                    .is_some_and(|p| p.peer_id == *peer_id)
                    && let Some(entry) = self.pending_tasks.remove(&request_id)
                {
                    let _ = entry.reply.send(result);
                }
            }
            ControlMessage::WanP2pSignal(signal) => {
                if let Some(peer) = self.peers.get(peer_id)
                    && peer.session.personal_link().is_some()
                {
                    let full_fingerprint_hex = peer.session.remote_fingerprint().full_hex();
                    let relay_udp_addr = match peer.session.connection_path() {
                        ConnectionPath::Relay { udp_addr, .. } => Some(udp_addr),
                        _ => None,
                    };
                    let supports_symmetric_v2 = peer.supports_wan_p2p_symmetric_v2;
                    let peer_observed_ip = peer.session.relay_peer_observed_ip();
                    let symmetric_v2_secret = if supports_symmetric_v2 {
                        peer.session
                            .export_p2p_v2_secret()
                            .map(unbezel_transport::P2pV2Secret::new)
                    } else {
                        None
                    };
                    let _ = self.notify_tx.send(HubNotification::WanP2pSignalReceived {
                        from: peer_id.clone(),
                        full_fingerprint_hex,
                        relay_udp_addr,
                        supports_symmetric_v2,
                        peer_observed_ip,
                        symmetric_v2_secret,
                        signal,
                    });
                }
            }
            ControlMessage::RemoteCommandExec(req) => {
                let effective_policy = self.effective_agent_policy_for(peer_id);
                if let Some(peer) = self.peers.get(peer_id) {
                    spawn_serve_remote_command(
                        peer.session.clone(),
                        self.local_device.clone(),
                        &effective_policy,
                        *req,
                        Arc::clone(&self.active_cmd_cancels),
                        Some(Arc::clone(&self.injector)),
                    );
                }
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
                let effective_policy = self.effective_agent_policy_for(peer_id);
                let resp = evaluate_file_write_prepare(
                    &effective_policy,
                    &self.config.inbox_dir,
                    &req,
                )
                .await;
                let _ = self.enqueue_control(peer_id, ControlMessage::FileOpResp(Box::new(resp)));
            }
            ControlMessage::FileReadReq(req) => {
                let effective_policy = self.effective_agent_policy_for(peer_id);
                if let Some(peer) = self.peers.get(peer_id) {
                    spawn_serve_file_read(
                        peer.session.clone(),
                        effective_policy,
                        self.config.inbox_dir.clone(),
                        *req,
                        Some(self.flight.bulk_bytes_tx_counter()),
                    );
                }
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
                if self.controlling_peer.as_ref() == Some(peer_id) {
                    let held = self.injector.held_keys();
                    let mut healed = 0u64;
                    for code in held {
                        if code.is_modifier() && !is_modifier_in_mask(code, mask) {
                            let _ = self.injector.key(code, KeyState::Up);
                            healed = healed.saturating_add(1);
                        }
                    }
                    if healed > 0 {
                        self.flight.record_modifier_healing(
                            now_ms,
                            peer_id.as_str(),
                            healed,
                            mask,
                        );
                    }
                }
            }
            ControlMessage::DisplayMetricsUpdated(display) => {
                self.peer_desktop(peer_id, display, Vec::new(), now_ms);
            }
            ControlMessage::DesktopMonitors(display, monitors) => {
                if self.peers.get(peer_id).is_some_and(|peer| peer.supports_monitors) {
                    self.peer_desktop(peer_id, display, monitors, now_ms);
                }
            }
            ControlMessage::StreamOffer {
                session_id,
                udp_port,
                offer_bytes,
            } => {
                self.dispatch_engine(EngineInput::HeartbeatReceived {
                    device: peer_id.clone(),
                    now_ms,
                });
                self.serve_usp_stream_offer(peer_id, session_id, udp_port, offer_bytes);
            }
            ControlMessage::StreamAccept {
                session_id,
                udp_port,
                accept_bytes,
            } => {
                self.dispatch_engine(EngineInput::HeartbeatReceived {
                    device: peer_id.clone(),
                    now_ms,
                });
                match self
                    .usp_streams
                    .handle_incoming_accept(peer_id, session_id, udp_port, &accept_bytes)
                {
                    Ok(true) => {}
                    Ok(false) => {
                        let _ = self.enqueue_control(
                            peer_id,
                            ControlMessage::StreamStop {
                                session_id,
                                reason: Some("stale stream accept".to_owned()),
                            },
                        );
                    }
                    Err(reason) => {
                        self.clear_usp_viewer_matching(Some(peer_id), Some(session_id));
                        let _ = self.enqueue_control(
                            peer_id,
                            ControlMessage::StreamStop {
                                session_id,
                                reason: Some(reason),
                            },
                        );
                    }
                }
            }
            ControlMessage::StreamStop { session_id, reason } => {
                self.dispatch_engine(EngineInput::HeartbeatReceived {
                    device: peer_id.clone(),
                    now_ms,
                });
                let host_revoked = reason.as_deref().is_some_and(|r| {
                    r.starts_with("stopped_by_host")
                        || r.starts_with("permission_revoked")
                        || r.starts_with("user_denied")
                });
                let prewarm_skipped_asleep =
                    reason.as_deref() == Some(USP_PREWARM_SKIPPED_DISPLAY_ASLEEP);
                let stopped_display = self
                    .active_usp_viewers
                    .get(peer_id)
                    .filter(|entry| entry.session_id == session_id)
                    .map(|entry| entry.display_index);
                if let Some(peer) = self.peers.get_mut(peer_id) {
                    peer.relay_offers.cancel(session_id);
                }
                self.clear_usp_viewer_matching(Some(peer_id), Some(session_id));
                self.usp_streams
                    .handle_incoming_stop(peer_id, session_id, reason);
                if prewarm_skipped_asleep
                    && self.is_peer_in_active_slide(peer_id)
                    && let Some(display_index) = stopped_display
                {
                    self.maybe_prewarm_usp_stream(peer_id, false, display_index);
                }
                if host_revoked {
                    self.revoke_local_control_of_peer(peer_id, now_ms);
                }
                let still_streaming_peer = self.is_peer_streaming_outgoing(peer_id);
                if !still_streaming_peer {
                    // Always restore native display profile when live streaming ends (even if
                    // physical control remains active, such as `放回原屏`).
                    self.restore_display_profiles_for_peer(Some(peer_id));
                    if self.controlling_peer.as_ref() != Some(peer_id) {
                        self.teardown_privacy_curtain_for_peer(Some(peer_id), true);
                    }
                }
                self.sync_host_control_status();
            }
            ControlMessage::StreamRejected { session_id, reason } => {
                self.dispatch_engine(EngineInput::HeartbeatReceived {
                    device: peer_id.clone(),
                    now_ms,
                });
                let prewarm_skipped_asleep = reason == USP_PREWARM_SKIPPED_DISPLAY_ASLEEP;
                let rejected_display = self
                    .active_usp_viewers
                    .get(peer_id)
                    .filter(|entry| entry.session_id == session_id)
                    .map(|entry| entry.display_index);
                if self.usp_streams.handle_incoming_rejected(peer_id, session_id, reason) {
                    self.clear_usp_viewer_matching(Some(peer_id), Some(session_id));
                    if prewarm_skipped_asleep
                        && self.is_peer_in_active_slide(peer_id)
                        && let Some(display_index) = rejected_display
                    {
                        self.maybe_prewarm_usp_stream(peer_id, false, display_index);
                    }
                }
            }
            ControlMessage::ScreenActive(active) => self.peer_screen_active(peer_id, active),
            ControlMessage::ControlBusy {
                holder,
                holder_label,
            } => {
                self.revoke_local_control_of_peer(peer_id, now_ms);
                let _ = self.notify_tx.send(HubNotification::ControlBusy {
                    target: peer_id.clone(),
                    holder,
                    holder_label,
                });
            }
            ControlMessage::ControlLeaseChanged(info) => {
                if info
                    .holder
                    .as_ref()
                    .is_some_and(|h| *h != self.local_device.id)
                {
                    self.revoke_local_control_of_peer(peer_id, now_ms);
                }
                let _ = self.notify_tx.send(HubNotification::ControlLeaseChanged(info));
            }
            ControlMessage::MobileTable(request) => self.mobile_request(peer_id, *request),
            ControlMessage::TableMetadata(data) => self.apply_table_metadata(Some(peer_id), *data),
            ControlMessage::TableSyncRequest { circle_id } => {
                if circle_id == crate::MOBILE_PROBE {
                    if let Some(peer) = self.peers.get_mut(peer_id) {
                        peer.mobile = Some(mobile::Subscription::default());
                    }
                    return;
                }
                if circle_id == table_metadata::PROBE {
                    if let Some(peer) = self.peers.get_mut(peer_id) {
                        peer.table_metadata = true;
                    }
                    return;
                }
                if circle_id == heartbeat::PROBE {
                    if let Some(peer) = self.peers.get_mut(peer_id) {
                        peer.heartbeat.negotiated = true;
                        self.engine
                            .set_idle_timeout(peer_id, Some(heartbeat::IDLE_TIMEOUT_MS));
                    }
                    return;
                }
                if circle_id == screens::MONITOR_PROBE {
                    self.negotiate_monitors(peer_id);
                    return;
                }
                if circle_id == SCREEN_STATE_CAP_PROBE {
                    if let Some(peer) = self.peers.get_mut(peer_id) {
                        peer.supports_screen_state = true;
                    }
                    if !self.screen_active {
                        let _ = self.enqueue_control(peer_id, ControlMessage::ScreenActive(false));
                    }
                    return;
                }
                if circle_id == USP_STREAM_CAP_PROBE {
                    let conn_gen = self.peers.get_mut(peer_id).map(|peer| {
                        peer.supports_usp_stream = true;
                        peer.conn_gen
                    });
                    if let Some(conn_gen) = conn_gen
                        && self
                            .pending_usp_cap_starts
                            .get(peer_id)
                            .is_some_and(|p| p.conn_gen == conn_gen)
                    {
                        let pending = self
                            .pending_usp_cap_starts
                            .remove(peer_id)
                            .expect("checked pending");
                        self.handle_start_usp_stream(
                            Some(pending.peer_id),
                            pending.request,
                            pending.reply,
                        );
                    } else if self.is_peer_in_active_slide(peer_id)
                        && let Some(display_idx) = self.pending_dormant_slide_display.remove(peer_id)
                    {
                        self.maybe_prewarm_usp_stream(peer_id, false, display_idx);
                    }
                    return;
                }
                if circle_id == workspace::WORKSPACE_CAP_PROBE {
                    let first = self.peers.get_mut(peer_id).is_some_and(|peer| {
                        let newly = !peer.supports_workspace_v1;
                        peer.supports_workspace_v1 = true;
                        newly
                    });
                    if first {
                        self.flush_pending_dormant_wake(peer_id);
                    }
                    return;
                }
                if circle_id == notify::NOTIFY_CAP_PROBE {
                    if let Some(peer) = self.peers.get_mut(peer_id) {
                        peer.supports_device_notify = true;
                    }
                    return;
                }
                if circle_id == WAN_P2P_CAP_PROBE {
                    let newly_ready = self.peers.get_mut(peer_id).and_then(|peer| {
                        if peer.session.personal_link().is_none() || peer.supports_wan_p2p {
                            return None;
                        }
                        peer.supports_wan_p2p = true;
                        Some(peer.session.remote_fingerprint().full_hex())
                    });
                    if let Some(full_fingerprint_hex) = newly_ready {
                        let _ = self.notify_tx.send(HubNotification::WanP2pReady {
                            peer_id: peer_id.clone(),
                            full_fingerprint_hex,
                            supports_handoff: false,
                        });
                    }
                    return;
                }
                if let Some(sid_str) = circle_id.strip_prefix(USP_RELAY_QUIC_FALLBACK_PREFIX)
                    && let Ok(sid) = sid_str.parse::<u64>()
                {
                    self.usp_streams
                        .switch_pending_viewer_to_quic_backup(peer_id, sid);
                    if let Some(peer) = self.peers.get_mut(peer_id) {
                        if peer.quic_fallback_offer_sessions.len() >= 16 {
                            peer.quic_fallback_offer_sessions.clear();
                        }
                        peer.quic_fallback_offer_sessions.insert(sid);
                    }
                    return;
                }
                if circle_id == TASK_PROBE {
                    if let Some(peer) = self.peers.get_mut(peer_id) {
                        peer.supports_tasks = true;
                    }
                    return;
                }
                if circle_id == DIAG_CAP_PROBE {
                    if let Some(peer) = self.peers.get_mut(peer_id) {
                        peer.supports_diagnostics = true;
                    }
                    return;
                }
                if circle_id == ENTRY_WARP_CAP_PROBE {
                    if let Some(peer) = self.peers.get_mut(peer_id) {
                        peer.supports_gen_entry_warp = true;
                    }
                    return;
                }
                if circle_id == MOUSE_BUTTON_AT_CAP_PROBE {
                    if let Some(peer) = self.peers.get_mut(peer_id) {
                        peer.supports_mouse_button_at = true;
                    }
                    return;
                }
                if circle_id == SPACE_SYNC_CAP_PROBE {
                    let newly_ready = self.peers.get_mut(peer_id).is_some_and(|peer| {
                        let first = !peer.supports_space_sync;
                        peer.supports_space_sync = true;
                        first
                    });
                    if newly_ready {
                        let _ = self.notify_tx.send(HubNotification::SpaceSyncReady {
                            peer_id: peer_id.clone(),
                        });
                    }
                    return;
                }
                if circle_id == LAYOUT_SYNC_CAP_PROBE {
                    let newly_ready = self.peers.get_mut(peer_id).is_some_and(|peer| {
                        let first = !peer.supports_layout_sync;
                        peer.supports_layout_sync = true;
                        first
                    });
                    if newly_ready {
                        let _ = self.notify_tx.send(HubNotification::LayoutSyncReady {
                            peer_id: peer_id.clone(),
                        });
                    }
                    return;
                }
                if circle_id == file_drag::PROBE {
                    if let Some(peer) = self.peers.get_mut(peer_id) {
                        peer.supports_drag = true;
                    }
                    return;
                }
                if circle_id == file_clipboard::PROBE {
                    if let Some(peer) = self.peers.get_mut(peer_id) {
                        peer.supports_file_clipboard = true;
                    }
                    return;
                }
                if circle_id == CLIPBOARD_INLINE_CAP_PROBE {
                    let should_echo = self.peers.get_mut(peer_id).is_some_and(|peer| {
                        peer.supports_clipboard_inline = true;
                        peer.session.is_protocol_v4()
                            && !std::mem::replace(&mut peer.echoed_inline_cap_probe, true)
                    });
                    if should_echo {
                        let _ = self.enqueue_control(
                            peer_id,
                            ControlMessage::TableSyncRequest {
                                circle_id: CLIPBOARD_INLINE_CAP_PROBE.to_owned(),
                            },
                        );
                    }
                    return;
                }
                if let Some(rest) = circle_id.strip_prefix(CLIPBOARD_INLINE_ACK_PREFIX) {
                    if let Some((id_str, ok_str)) = rest.split_once(':')
                        && let Ok(offer_id) = id_str.parse::<u64>()
                        && let Some((_, tx)) = self.pending_inline_acks.remove(&(
                            peer_id.clone(),
                            conn_gen,
                            PayloadId(offer_id),
                        ))
                    {
                        let _ = tx.send(ok_str == "1");
                    }
                    return;
                }
                if let Some(req) = crate::clipboard_pull::ClipboardPullRequest::parse(&circle_id) {
                    self.handle_clipboard_pull_request(peer_id, conn_gen, req);
                    return;
                }
                if let Some(header) = crate::clipboard_pull::ClipboardPullHeader::parse(&circle_id)
                {
                    self.handle_clipboard_pull_response(peer_id, conn_gen, header);
                    return;
                }
                if self.peer_shares_active_circle(peer_id, &circle_id) {
                    let now = now_epoch_ms();
                    let items: Vec<SharedTableItem> = self
                        .local_table_items
                        .values()
                        .filter(|e| e.item.circle_id == circle_id && !e.item.is_expired(now))
                        .map(|e| e.item.clone())
                        .collect();
                    let _ = self.enqueue_control(
                        peer_id,
                        ControlMessage::TableSyncSnapshot { circle_id: circle_id.clone(), items },
                    );
                    self.send_table_metadata(peer_id, &circle_id);
                }
            }
            ControlMessage::TableSyncSnapshot { circle_id, items } => {
                if self.peer_shares_active_circle(peer_id, &circle_id) {
                    let now = now_epoch_ms();
                    self.remote_table_items
                        .retain(|(src, _), it| !(src == peer_id && it.circle_id == circle_id));
                    let mut accepted = Vec::new();
                    for item in items {
                        if item.source == *peer_id && item.circle_id == circle_id && !item.is_expired(now) {
                            self.remote_table_items
                                .insert((peer_id.clone(), item.id), item.clone());
                            accepted.push(item);
                        }
                    }
                    let _ = self
                        .notify_tx
                        .send(HubNotification::TableSnapshotUpdated {
                            source: peer_id.clone(),
                            circle_id,
                            items: accepted,
                        });
                }
            }
            ControlMessage::TableItemPublished(item) => {
                let item = *item;
                if item.source == *peer_id && self.peer_shares_active_circle(peer_id, &item.circle_id)
                    && !item.is_expired(now_epoch_ms())
                {
                    self.remote_table_items
                        .insert((peer_id.clone(), item.id), item.clone());
                    let _ = self.notify_tx.send(HubNotification::TableItemAdded(item));
                }
            }
            ControlMessage::TableItemRemoved {
                circle_id,
                payload_id,
            } => {
                if self.peer_shares_active_circle(peer_id, &circle_id) {
                    self.remote_table_items
                        .remove(&(peer_id.clone(), payload_id));
                    let _ = self.notify_tx.send(HubNotification::TableItemRemoved {
                        source: peer_id.clone(),
                        circle_id,
                        payload_id,
                    });
                }
            }
            ControlMessage::TableItemTake {
                circle_id,
                payload_id,
            } => {
                self.serve_table_take(peer_id, &circle_id, payload_id);
            }
            ControlMessage::AppUpdateStatus(mut status) => {
                // Bind reported device ID to the authenticated QUIC peer identity to prevent spoofing.
                status.device = peer_id.clone();
                let _ = self
                    .notify_tx
                    .send(HubNotification::PeerUpdateStatus(*status));
            }
            ControlMessage::AppUpdateQuery => {
                let _ = self.notify_tx.send(HubNotification::RemoteUpdateQuery {
                    from: peer_id.clone(),
                });
            }
            ControlMessage::AppUpdateTrigger(request) => {
                if let Some(peer) = self.peers.get(peer_id)
                    && peer.session.personal_link().is_some()
                {
                    let _ = self.notify_tx.send(HubNotification::PersonalUpdateRequest {
                        from: peer_id.clone(),
                        fingerprint: peer.session.peer_key(),
                        generation: peer.conn_gen,
                        request: *request,
                    });
                    return;
                }
                let _ = self.notify_tx.send(HubNotification::RemoteUpdateRequested {
                    from: peer_id.clone(),
                    request: *request,
                });
            }
            ControlMessage::CircleInviteOffer(offer) => {
                let _ = self.notify_tx.send(HubNotification::CircleInviteReceived {
                    from: peer_id.clone(),
                    offer: *offer,
                });
            }
            ControlMessage::CircleInviteReply(reply) => {
                let _ = self.notify_tx.send(HubNotification::CircleInviteReplied {
                    from: peer_id.clone(),
                    reply,
                });
            }
            ControlMessage::DiagnosticsRequest {
                request_id,
                include_logs,
                log_limit,
            } => {
                if self.effective_peer_policy(peer_id).relation
                    == unbezel_proto::PeerRelation::CircleMember
                {
                    let denied = RemoteDiagnosticsResponse {
                        request_id,
                        ok: false,
                        denial_reason: Some(unbezel_proto::DenialReason::UserDenied),
                        error: Some("共享茶几不开放设备诊断".into()),
                        diagnostics_json: None,
                        logs: Vec::new(),
                    };
                    let _ = self.enqueue_control(
                        peer_id,
                        ControlMessage::DiagnosticsResponse(Box::new(denied)),
                    );
                    return;
                }
                // Redact absolute local home directory paths before sending over the wire.
                let mut snap = self.build_diagnostics_snapshot();
                if snap.log_file_path.is_some() {
                    snap.log_file_path = Some("~/.unbezel/logs/unbezel.log".to_owned());
                }
                let logs = if include_logs {
                    self.log_store.recent((log_limit as usize).min(500))
                } else {
                    Vec::new()
                };
                let resp = build_bounded_diagnostics_response(request_id, snap, &logs);
                let _ = self.enqueue_control(
                    peer_id,
                    ControlMessage::DiagnosticsResponse(Box::new(resp)),
                );
            }
            ControlMessage::DiagnosticsResponse(resp) => {
                let matches_expected = self
                    .pending_diagnostics
                    .get(&resp.request_id)
                    .is_some_and(|entry| entry.peer_id == *peer_id && entry.conn_gen == conn_gen);
                if matches_expected
                    && let Some(entry) = self.pending_diagnostics.remove(&resp.request_id)
                {
                    let _ = entry.reply.send(Ok(*resp));
                }
            }
            ControlMessage::SpaceSync(payload) => {
                if let Some(peer) = self
                    .peers
                    .get(peer_id)
                    .filter(|p| p.session.personal_link().is_none())
                {
                    let full_fingerprint_hex = peer.session.remote_fingerprint().full_hex();
                    let _ = self.notify_tx.send(HubNotification::SpaceSyncReceived {
                        from: peer_id.clone(),
                        full_fingerprint_hex,
                        payload,
                    });
                }
            }
            ControlMessage::DeskLayoutSync(payload) => {
                if self.peers.get(peer_id).is_some_and(|peer| peer.session.personal_link().is_some()) { return; }
                let _ = self.notify_tx.send(HubNotification::DeskLayoutSyncReceived {
                    from: peer_id.clone(),
                    payload,
                });
            }
            ControlMessage::ClipboardInline(inline) => {
                self.handle_clipboard_inline(peer_id, *inline);
            }
            ControlMessage::WakeDisplay(req) => {
                self.handle_incoming_wake_display(peer_id, conn_gen, &req);
            }
            ControlMessage::WakeDisplayResult(result) => {
                self.handle_incoming_wake_display_result(peer_id, *result);
            }
            ControlMessage::DisplayProfileRequest(req) => {
                self.handle_incoming_display_profile_request(peer_id, conn_gen, *req);
            }
            ControlMessage::DisplayProfileAck(ack) => {
                self.handle_incoming_display_profile_ack(peer_id, *ack);
            }
            ControlMessage::PrivacyCurtainRequest(cfg) => {
                self.handle_incoming_privacy_curtain_request(peer_id, conn_gen, cfg);
            }
            ControlMessage::PrivacyCurtainState(state) => {
                self.handle_incoming_privacy_curtain_state(peer_id, *state);
            }
            ControlMessage::DeviceNotification(notification) => {
                self.handle_incoming_device_notification(peer_id, *notification);
            }
            ControlMessage::DeviceNotificationDismiss(dismiss) => {
                self.handle_incoming_device_notification_dismiss(peer_id, *dismiss);
            }
            ControlMessage::InputText { generation, text } => {
                self.handle_incoming_input_text(peer_id, generation, &text);
            }
            ControlMessage::InputFeedback { code, message } => {
                let _ = self.notify_tx.send(HubNotification::RemoteInputFeedback {
                    source: peer_id.clone(),
                    code,
                    message,
                });
            }
            ControlMessage::WakeOnLanRequest(req) => {
                self.handle_incoming_wake_on_lan_request(peer_id, &req);
            }
            ControlMessage::WakeOnLanResult(res) => {
                if let Some(pending) = self.pending_wol.remove(&res.request_id)
                    && pending.peer_id == *peer_id
                {
                    let _ = pending.reply.send(Ok(*res));
                }
            }
            // Legacy v0.3.x clients may still send `PortalLayoutSync`; global 2D coordinates are
            // the single source of truth so ignore wire portal slots gracefully.
            ControlMessage::PortalLayoutSync(_)
            | ControlMessage::Hello { .. }
            | ControlMessage::ShelfClear
            | ControlMessage::StreamRouteUpdate(_)
            | ControlMessage::RemoteCommandOutput { .. } => {}
        }
    }

    fn effective_auto_clipboard_max_bytes(&self, peer_id: &DeviceId) -> u64 {
        let peer_is_relayed = self
            .peers
            .get(peer_id)
            .is_some_and(|p| p.session.connection_path().is_relay());
        if peer_is_relayed {
            self.config
                .auto_materialize_clipboard_max_bytes
                .min(DEFAULT_RELAY_AUTO_CLIPBOARD_MAX_BYTES)
        } else {
            self.config.auto_materialize_clipboard_max_bytes
        }
    }

    #[allow(clippy::too_many_lines)]
    fn handle_received_bulk(&mut self, peer_id: &DeviceId, conn_gen: u64, bulk: ReceivedBulkPayload) {
        let now_ms = self.now_ms();
        match bulk {
            ReceivedBulkPayload::Clipboard {
                offer_id,
                mime_type,
                bytes,
                blake3_hex,
                elapsed,
            } => {
                if crate::clipboard_pull::is_clipboard_pull_payload(offer_id) {
                    self.flight.record_bulk_rx(
                        now_ms,
                        peer_id.as_str(),
                        bytes.len() as u64,
                        "clipboard_pull",
                    );
                    self.handle_clipboard_pull_bulk(peer_id, conn_gen, offer_id, mime_type, bytes);
                    return;
                }
                let is_personal_link = self
                    .peers
                    .get(peer_id)
                    .is_some_and(|p| p.session.personal_link().is_some());
                if !self.effective_peer_policy(peer_id).allows_clipboard_fetch()
                    || (is_personal_link
                        && self
                            .engine
                            .clipboard()
                            .active_offer()
                            .is_none_or(|o| o.source != *peer_id || o.id != offer_id))
                {
                    return;
                }
                let fetch_origin = self.pending_clipboard_fetches.remove(&(
                    peer_id.clone(),
                    conn_gen,
                    offer_id,
                    mime_type.clone(),
                ));
                match fetch_origin {
                    Some(ClipboardFetchOrigin::Auto) => {
                        let max_bytes = self.effective_auto_clipboard_max_bytes(peer_id);
                        if max_bytes == 0 || (bytes.len() as u64) > max_bytes {
                            return;
                        }
                    }
                    Some(ClipboardFetchOrigin::Manual) => {}
                    None => {
                        // Personal-space peers must match an explicit pending Auto or Manual fetch.
                        if is_personal_link {
                            return;
                        }
                    }
                }
                let auto_sync = matches!(fetch_origin, Some(ClipboardFetchOrigin::Auto));
                self.flight.record_bulk_rx(
                    now_ms,
                    peer_id.as_str(),
                    bytes.len() as u64,
                    "clipboard",
                );
                if auto_sync {
                    let matches_served_local = self
                        .clipboard_guard
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .digest
                        .as_ref()
                        .is_some_and(|served| {
                            served.write_epoch == self.clipboard_write_epoch
                                && served.sequence == self.last_clipboard_seq
                                && served.mime_type == mime_type
                                && served.blake3_hex == blake3_hex
                        });
                    let matches_recent_remote = self
                        .last_materialized_clipboard
                        .as_ref()
                        .is_some_and(|prev| {
                            prev.matches_auto_dedup(&mime_type, &blake3_hex, Instant::now())
                        });
                    if matches_served_local || matches_recent_remote {
                        if matches!(
                            self.local_device.platform,
                            Platform::Android | Platform::Ios
                        ) {
                            let _ = self
                                .notify_tx
                                .send(HubNotification::ClipboardMaterialized {
                                    offer_id,
                                    mime_type,
                                    bytes_len: bytes.len(),
                                    blake3_hex,
                                    elapsed,
                                });
                        }
                        return;
                    }
                }
                self.begin_local_clipboard_write();
                if let Err(e) = self.clipboard.write_remote_clipboard(
                    peer_id,
                    offer_id,
                    &mime_type,
                    &bytes,
                    false,
                    auto_sync,
                ) {
                    let _ = self.notify_tx.send(HubNotification::Warning(format!(
                        "write clipboard failed: {e}"
                    )));
                    return;
                }
                self.finish_local_clipboard_write(Some((mime_type.clone(), blake3_hex.clone())));
                let _ = self
                    .notify_tx
                    .send(HubNotification::ClipboardMaterialized {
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
                self.flight.record_bulk_rx(
                    now_ms,
                    peer_id.as_str(),
                    bytes_transferred,
                    "shelf_file",
                );
                self.shelf_count = self.shelf_count.saturating_sub(1);
                let _ = self.edge_catcher.set_active_edge(None, self.shelf_count);
                let _ = self.notify_tx.send(HubNotification::ShelfFileReceived {
                    source: peer_id.clone(),
                    conn_gen,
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
                self.flight.record_bulk_rx(
                    now_ms,
                    peer_id.as_str(),
                    bytes.len() as u64,
                    "screenshot",
                );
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
                self.flight.record_bulk_rx(
                    now_ms,
                    peer_id.as_str(),
                    bytes_transferred,
                    "direct_file",
                );
                if is_pull_reply {
                    if let Some(PendingHubPull {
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
                } else if let Some(peer) = self.peers.get(peer_id) {
                    let effective_policy = self.effective_agent_policy_for(peer_id);
                    spawn_commit_incoming_file_push(
                        peer.session.clone(),
                        effective_policy,
                        self.config.inbox_dir.clone(),
                        request_id,
                        target_path,
                        overwrite,
                        staged_path,
                        bytes_transferred,
                        blake3_hex,
                    );
                } else {
                    let _ = std::fs::remove_file(&staged_path);
                }
            }
        }
    }

    fn build_single_peer_snapshot(&self, id: &DeviceId) -> Option<HubPeerSnapshot> {
        let entry = self.peers.get(id)?;
        let (device, ox, oy) = self.engine.layout().get(id).map_or_else(
            || (entry.session.remote_device().clone(), 0.0, 0.0),
            |p| (p.info.clone(), p.origin_x_mm, p.origin_y_mm),
        );
        let (seam_edge, is_bridged) = self.peer_seam_info(id);
        let fp = entry.session.peer_key();
        let admission = self
            .personal_desk
            .as_ref()
            .and_then(|d| d.space().member_admission(&fp));
        let monitors = self
            .engine
            .layout()
            .get(id)
            .map_or_default(|p| p.monitors().to_vec());
        let displays = if entry.remote_displays.is_empty() {
            RemoteDisplayInfo::from_display_and_monitors(&device.display, &monitors)
        } else {
            entry.remote_displays.clone()
        };
        let connection_path = entry.session.connection_path();
        let configured_crossing_mode = self.engine.configured_peer_crossing_mode(id);
        let can_demote_to_physical = self.engine.can_demote_slide_to_physical(id)
            && (!connection_path.is_wan() || configured_crossing_mode == CrossingMode::Physical);
        Some(HubPeerSnapshot {
            native_file_drag: self.drag_allowed(id),
            generation: entry.conn_gen,
            layout_conflict: self.screen_conflict(id),
            screen_off: self.engine.layout().is_asleep(id),
            monitors,
            device,
            fingerprint: fp,
            admission,
            origin_x_mm: ox,
            origin_y_mm: oy,
            rtt_ms: entry.session.rtt().as_secs_f64() * 1000.0,
            remote_addr: entry.session.remote_addr().to_string(),
            connected: true,
            connection_path,
            reachable: self.engine.is_peer_reachable(id),
            availability: self.engine.peer_availability(id),
            crossing_mode: self.effective_peer_crossing_mode(id),
            configured_crossing_mode,
            physical_capable: self.engine.peer_state(id).is_some_and(|p| p.physical_capable),
            can_demote_to_physical,
            seam_edge,
            is_bridged,
            displays,
            supports_input_text: entry.supports_input_text,
            supports_wake_on_lan: entry.supports_wake_on_lan,
            wol_mac_addrs: entry.wol_mac_addrs.clone(),
        })
    }

    #[allow(clippy::too_many_lines)]
    fn build_peer_snapshots(&self) -> Vec<HubPeerSnapshot> {
        let mut out = Vec::with_capacity(self.peers.len() + self.dormant_peers.len());
        let mut seen_fps: HashSet<String> = HashSet::new();
        for id in self.peers.keys() {
            if let Some(snap) = self.build_single_peer_snapshot(id) {
                let fp = snap.fingerprint.trim().to_ascii_lowercase();
                if !fp.is_empty() {
                    seen_fps.insert(fp);
                }
                out.push(snap);
            }
        }
        for (id, dormant) in &self.dormant_peers {
            let fp_lower = dormant.fingerprint.trim().to_ascii_lowercase();
            if self.peers.contains_key(id) || (!fp_lower.is_empty() && seen_fps.contains(&fp_lower))
            {
                continue;
            }
            if !fp_lower.is_empty() {
                seen_fps.insert(fp_lower);
            }
            let (device, ox, oy) = self.engine.layout().get(id).map_or_else(
                || (dormant.device.clone(), 0.0, 0.0),
                |p| (p.info.clone(), p.origin_x_mm, p.origin_y_mm),
            );
            let admission = self
                .personal_desk
                .as_ref()
                .and_then(|d| d.space().member_admission(&dormant.fingerprint));
            let (seam_edge, is_bridged) = self.peer_seam_info(id);
            let monitors = self
                .engine
                .layout()
                .get(id)
                .map_or_default(|p| p.monitors().to_vec());
            let displays = RemoteDisplayInfo::from_display_and_monitors(&device.display, &monitors);
            out.push(HubPeerSnapshot {
                native_file_drag: false,
                generation: 0,
                layout_conflict: self.screen_conflict(id),
                screen_off: self.engine.layout().is_asleep(id),
                monitors,
                device,
                fingerprint: dormant.fingerprint.clone(),
                admission,
                origin_x_mm: ox,
                origin_y_mm: oy,
                rtt_ms: 0.0,
                remote_addr: String::new(),
                connected: false,
                connection_path: ConnectionPath::DirectWan,
                reachable: self.engine.is_peer_reachable(id),
                availability: self.engine.peer_availability(id),
                crossing_mode: self.effective_peer_crossing_mode(id),
                configured_crossing_mode: self.engine.configured_peer_crossing_mode(id),
                physical_capable: false,
                can_demote_to_physical: false,
                seam_edge,
                is_bridged,
                displays,
                supports_input_text: false,
                supports_wake_on_lan: false,
                wol_mac_addrs: Vec::new(),
            });
        }
        // Include non-paused offline Personal Space members using their collision-safe spatial
        // `DeviceId`s so same-name offline members never overwrite each other on the canvas.
        for (dev_id, fp_lower) in &self.offline_peer_fingerprints {
            if fp_lower.is_empty()
                || seen_fps.contains(fp_lower)
                || *dev_id == self.local_device.id
                || self.peers.contains_key(dev_id)
                || self.dormant_peers.contains_key(dev_id)
            {
                continue;
            }
            let Some(placed) = self.engine.layout().get(dev_id) else {
                continue;
            };
            let admission = self
                .personal_desk
                .as_ref()
                .and_then(|d| d.space().member_admission(fp_lower));
            seen_fps.insert(fp_lower.clone());
            let (seam_edge, is_bridged) = self.peer_seam_info(dev_id);
            let monitors = placed.monitors().to_vec();
            let displays =
                RemoteDisplayInfo::from_display_and_monitors(&placed.info.display, &monitors);
            out.push(HubPeerSnapshot {
                native_file_drag: false,
                generation: 0,
                layout_conflict: self.screen_conflict(dev_id),
                screen_off: false,
                monitors,
                device: placed.info.clone(),
                fingerprint: fp_lower.clone(),
                admission,
                origin_x_mm: placed.origin_x_mm,
                origin_y_mm: placed.origin_y_mm,
                rtt_ms: 0.0,
                remote_addr: String::new(),
                connected: false,
                connection_path: ConnectionPath::default(),
                reachable: false,
                availability: PeerAvailability::Offline,
                crossing_mode: self.effective_peer_crossing_mode(dev_id),
                configured_crossing_mode: self.engine.configured_peer_crossing_mode(dev_id),
                physical_capable: false,
                can_demote_to_physical: false,
                seam_edge,
                is_bridged,
                displays,
                supports_input_text: false,
                supports_wake_on_lan: false,
                wol_mac_addrs: Vec::new(),
            });
        }
        out.sort_by(|a, b| a.device.id.cmp(&b.device.id));
        out
    }

    fn build_diagnostics_snapshot(&self) -> DiagnosticsSnapshot {
        struct OwnedPeerDiagRow {
            id: String,
            addr: String,
            is_outbound: bool,
            rtt_ms: f64,
            path_kind: unbezel_transport::TransportPathKind,
            supports_symmetric_v2: bool,
            relay_peer_observed_ip: Option<String>,
            port_map_protocol: Option<unbezel_transport::PortMapProtocol>,
        }
        let owned: Vec<OwnedPeerDiagRow> = self
            .peers
            .iter()
            .map(|(id, entry)| {
                let _ = entry.connected_at;
                OwnedPeerDiagRow {
                    id: id.as_str().to_owned(),
                    addr: entry.session.remote_addr().to_string(),
                    is_outbound: entry.is_outbound,
                    rtt_ms: entry.session.rtt().as_secs_f64() * 1000.0,
                    path_kind: entry.session.transport_path_kind(),
                    supports_symmetric_v2: entry.supports_wan_p2p_symmetric_v2,
                    relay_peer_observed_ip: entry
                        .session
                        .relay_peer_observed_ip()
                        .map(|ip| ip.to_string()),
                    port_map_protocol: entry.session.port_mapping().map(|lease| lease.protocol),
                }
            })
            .collect();
        let inputs: Vec<ActivePeerRttInput<'_>> = owned
            .iter()
            .map(|row| ActivePeerRttInput {
                peer_id: row.id.as_str(),
                remote_addr: row.addr.as_str(),
                is_outbound: row.is_outbound,
                current_rtt_ms: row.rtt_ms,
                path_kind: Some(row.path_kind),
                supports_symmetric_v2: row.supports_symmetric_v2,
                relay_peer_observed_ip: row.relay_peer_observed_ip.as_deref(),
                port_map_protocol: row.port_map_protocol,
            })
            .collect();
        let mut snap = self.flight.snapshot(
            self.local_device.id.as_str(),
            self.now_ms(),
            &inputs,
        );
        snap.capture = self.capture.capture_diagnostics();
        snap.injector = self.injector.injector_diagnostics();
        snap.windows_elevated = unbezel_platform::windows_elevated_input_status();
        snap.log_file_path = self
            .log_store
            .file_path()
            .map(|p| p.display().to_string());
        snap.usp_streams = self.usp_streams.diag().snapshot_streams();
        snap.usp_traffic = self.usp_streams.diag().snapshot_traffic();
        let trace = self.usp_streams.diag().trace();
        snap.trace_status = trace.status();
        snap.trace_anomalies = trace.anomaly_summaries();
        snap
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
            agent_enabled: self.config.allow_agent,
            last_clipboard_offer: self.last_clipboard_offer.clone(),
            shelf_count: self.shelf_count,
        }
    }

    fn local_full_fingerprint(&self) -> Option<PeerFingerprint> {
        PeerFingerprint::from_hex(&self.config.local_fingerprint).or_else(|| {
            self.config
                .personal_space
                .as_ref()
                .map(crate::personal::PersonalSpace::local_fingerprint)
        })
    }

    fn handle_start_usp_stream(
        &mut self,
        target: Option<DeviceId>,
        request: UspStreamRequest,
        reply: oneshot::Sender<Result<u64, String>>,
    ) {
        self.handle_start_usp_stream_inner(target, request, false, reply);
    }

    #[allow(clippy::too_many_lines)]
    fn handle_start_usp_stream_inner(
        &mut self,
        target: Option<DeviceId>,
        request: UspStreamRequest,
        speculative_prewarm: bool,
        reply: oneshot::Sender<Result<u64, String>>,
    ) {
        let Some(peer_id) = target else {
            let local_monitors = self
                .engine
                .layout()
                .get(&self.local_device.id)
                .map_or_default(|p| p.monitors().to_vec());
            match self.usp_streams.start_local_loopback(
                &self.local_device.id,
                self.local_device.display,
                &local_monitors,
                &self.config.local_fingerprint,
                self.config.usp_capture_mode,
                Arc::clone(&self.screen_capture),
                request,
            ) {
                Ok(StartedLocalStream {
                    session_id,
                    prev_remote_stop,
                }) => {
                    if let Some((prev_peer, prev_sid)) = prev_remote_stop {
                        let _ = self.enqueue_control(
                            &prev_peer,
                            ControlMessage::StreamStop {
                                session_id: prev_sid,
                                reason: Some("replaced by local stream".to_owned()),
                            },
                        );
                    }
                    let _ = reply.send(Ok(session_id));
                }
                Err(err) => {
                    let _ = self.notify_tx.send(HubNotification::UspStreamStopped {
                        request_id: request.request_id,
                        session_id: 0,
                        target: None,
                        reason: err.clone(),
                        is_error: true,
                    });
                    let _ = reply.send(Err(err));
                }
            }
            return;
        };

        // Supersede ONLY any prior pending capability wait / async relay prep for THIS peer,
        // never clobbering another peer's concurrent stream negotiation or playback.
        if let Some(prev) = self.pending_usp_cap_starts.remove(&peer_id) {
            let _ = prev.reply.send(Err("stream request superseded".to_owned()));
        }
        self.relayed_offer_nonce = self.relayed_offer_nonce.wrapping_add(1).max(1);
        let offer_nonce = self.relayed_offer_nonce;
        self.in_flight_relayed_offers.remove(&peer_id);
        self.usp_prewarm_pending_nonces.remove(&peer_id);

        let Some(peer) = self.peers.get(&peer_id) else {
            let err = format!("peer `{peer_id}` is not connected");
            let _ = self.notify_tx.send(HubNotification::UspStreamStopped {
                request_id: request.request_id,
                session_id: 0,
                target: Some(peer_id),
                reason: err.clone(),
                is_error: true,
            });
            let _ = reply.send(Err(err));
            return;
        };
        if !peer.supports_usp_stream {
            if !peer.session.is_protocol_v4() {
                let remaining =
                    USP_CAP_PROBE_WAIT_TIMEOUT.saturating_sub(peer.connected_at.elapsed());
                if !remaining.is_zero() {
                    self.pending_usp_cap_starts.insert(
                        peer_id.clone(),
                        PendingUspCapStart {
                            peer_id,
                            conn_gen: peer.conn_gen,
                            request,
                            reply,
                            deadline: Instant::now() + remaining,
                        },
                    );
                    return;
                }
            }
            let err = format!(
                "platform_unsupported: peer `{peer_id}` does not support USP live streaming"
            );
            let _ = self.notify_tx.send(HubNotification::UspStreamStopped {
                request_id: request.request_id,
                session_id: 0,
                target: Some(peer_id),
                reason: err.clone(),
                is_error: true,
            });
            let _ = reply.send(Err(err));
            return;
        }
        if peer.heartbeat.negotiated {
            let now_ms = self.now_ms();
            let _ = self.enqueue_control(
                &peer_id,
                ControlMessage::Heartbeat { sent_at_ms: now_ms },
            );
        }
        let Some(peer) = self.peers.get(&peer_id) else {
            return;
        };
        if peer.session.via_relay() {
            let conn_gen = peer.conn_gen;
            let remote_cert_fp = peer.session.remote_fingerprint();
            let local_fp = self.local_full_fingerprint();
            let wan_relay_control = self.config.wan_relay_control.clone();
            self.in_flight_relayed_offers.insert(
                peer_id.clone(),
                PendingRelayViewer {
                    nonce: offer_nonce,
                    display_index: request.display_index,
                    request_id: request.request_id,
                },
            );
            if let (Some(endpoint), Some(local_fp)) = (wan_relay_control, local_fp) {
                let wire_tx = self.wire_tx.clone();
                let peer_id_task = peer_id.clone();
                tokio::spawn(async move {
                    let res = prepare_ubr3_media_socket(
                        &endpoint,
                        local_fp,
                        remote_cert_fp,
                        true,
                        false,
                        Duration::from_secs(5),
                    )
                    .await;
                    let (prebound_ubr3, ubr3_error) = match res {
                        Ok(prebound) => (Some(prebound), None),
                        Err(err) => (None, Some(err)),
                    };
                    let _ = wire_tx.send(PeerWireEvent::RelayedViewerOfferPrepared {
                        nonce: offer_nonce,
                        peer_id: peer_id_task,
                        conn_gen,
                        request,
                        speculative_prewarm,
                        reply,
                        prebound_ubr3,
                        ubr3_endpoint: Some(endpoint),
                        ubr3_error,
                    });
                });
            } else {
                self.finish_relayed_viewer_offer(
                    offer_nonce,
                    peer_id,
                    conn_gen,
                    request,
                    speculative_prewarm,
                    reply,
                    None,
                    None,
                    None,
                );
            }
            return;
        }
        let target_display = peer.session.remote_device().display;
        let target_is_phone = matches!(
            peer.session.remote_device().platform,
            unbezel_proto::Platform::Android | unbezel_proto::Platform::Ios
        );
        let target_monitors = self
            .engine
            .layout()
            .get(&peer_id)
            .map_or_default(|p| p.monitors().to_vec());
        let remote_addr = peer.session.remote_addr();
        let remote_cert_fp = peer.session.remote_fingerprint();
        let initial_rtt_us = u64::try_from(peer.session.rtt().as_micros()).unwrap_or(1_000);
        let request_id = request.request_id;
        let display_index = request.display_index;
        let is_p2p_wan = peer.session.connection_path().is_p2p_wan();
        let p2p_quic_transport = is_p2p_wan
            .then(|| build_peer_quic_fallback(peer.session.clone(), peer.quic_media_inbox.clone()));

        let offer_res = if let Some(quic_transport) = p2p_quic_transport {
            // DirectWan P2P runs USP directly over RFC 9221 unreliable QUIC datagrams on the
            // already hole-punched P2P UDP socket: 0-RTT startup, zero relay hop, no extra NAT punch.
            self.usp_streams.start_remote_offer_with_transport(
                RemoteOfferParams {
                    viewer_id: self.local_device.id.clone(),
                    target_peer: peer_id.clone(),
                    target_display,
                    target_monitors,
                    target_is_phone,
                    remote_addr,
                    remote_cert_fp,
                    initial_rtt_us,
                    request,
                    speculative_prewarm,
                    reply,
                },
                UdpBindPolicy::QuicFallbackOnly,
                Some(quic_transport),
            )
        } else {
            self.usp_streams.start_remote_offer(RemoteOfferParams {
                viewer_id: self.local_device.id.clone(),
                target_peer: peer_id.clone(),
                target_display,
                target_monitors,
                target_is_phone,
                remote_addr,
                remote_cert_fp,
                initial_rtt_us,
                request,
                speculative_prewarm,
                reply,
            })
        };

        match offer_res {
            Ok(PreparedRemoteOffer {
                session_id,
                udp_port,
                offer_bytes,
                prev_remote_stop,
                ..
            }) => {
                if let Some((prev_peer, prev_sid)) = prev_remote_stop {
                    let _ = self.enqueue_control(
                        &prev_peer,
                        ControlMessage::StreamStop {
                            session_id: prev_sid,
                            reason: Some("replaced by new stream".to_owned()),
                        },
                    );
                }
                if let Err(e) = self.enqueue_control(
                    &peer_id,
                    ControlMessage::StreamOffer {
                        session_id,
                        udp_port,
                        offer_bytes,
                    },
                ) {
                    self.active_usp_viewers.remove(&peer_id);
                    self.usp_prewarm_sessions.remove(&peer_id);
                    self.usp_prewarm_retreat_deadlines.remove(&peer_id);
                    self.usp_streams
                        .abort_pending_offer(session_id, format!("send stream offer failed: {e}"));
                } else {
                    self.active_usp_viewers.insert(
                        peer_id.clone(),
                        ActiveUspViewerEntry {
                            session_id,
                            display_index,
                        },
                    );
                    self.usp_prewarm_sessions.remove(&peer_id);
                    self.usp_prewarm_retreat_deadlines.remove(&peer_id);
                }
            }
            Err(err) => {
                self.active_usp_viewers.remove(&peer_id);
                let _ = self.notify_tx.send(HubNotification::UspStreamStopped {
                    request_id,
                    session_id: 0,
                    target: Some(peer_id),
                    reason: err,
                    is_error: true,
                });
            }
        }
    }

    #[allow(clippy::too_many_arguments, clippy::too_many_lines)]
    fn finish_relayed_viewer_offer(
        &mut self,
        nonce: u64,
        peer_id: DeviceId,
        conn_gen: u64,
        request: UspStreamRequest,
        speculative_prewarm: bool,
        reply: oneshot::Sender<Result<u64, String>>,
        prebound_ubr3: Option<PreboundUbr3Relay>,
        ubr3_endpoint: Option<RelayControlEndpoint>,
        ubr3_error: Option<String>,
    ) {
        let valid_nonce = self
            .in_flight_relayed_offers
            .get(&peer_id)
            .is_some_and(|pending| pending.nonce == nonce);
        if valid_nonce {
            self.in_flight_relayed_offers.remove(&peer_id);
        }
        let was_prewarm = self
            .usp_prewarm_pending_nonces
            .get(&peer_id)
            .is_some_and(|&n| n == nonce);
        if was_prewarm {
            self.usp_prewarm_pending_nonces.remove(&peer_id);
        }
        if !valid_nonce {
            let _ = reply.send(Err("stream request superseded".to_owned()));
            return;
        }
        let Some(peer) = self
            .peers
            .get(&peer_id)
            .filter(|p| p.conn_gen == conn_gen)
        else {
            let err = format!("peer `{peer_id}` disconnected during relay media setup");
            let _ = self.notify_tx.send(HubNotification::UspStreamStopped {
                request_id: request.request_id,
                session_id: 0,
                target: Some(peer_id),
                reason: err.clone(),
                is_error: true,
            });
            let _ = reply.send(Err(err));
            return;
        };
        if let Some(err) = ubr3_error {
            self.log_store.record(
                "warn",
                "usp",
                format!(
                    "UBR3 media setup failed for relayed peer `{peer_id}` ({err}); falling back to QUIC datagrams"
                ),
            );
        }
        let target_display = peer.session.remote_device().display;
        let target_is_phone = matches!(
            peer.session.remote_device().platform,
            unbezel_proto::Platform::Android | unbezel_proto::Platform::Ios
        );
        let target_monitors = self
            .engine
            .layout()
            .get(&peer_id)
            .map_or_default(|p| p.monitors().to_vec());
        let remote_addr = peer.session.remote_addr();
        let remote_cert_fp = peer.session.remote_fingerprint();
        let initial_rtt_us = u64::try_from(peer.session.rtt().as_micros()).unwrap_or(1_000);
        let quic_backup =
            build_peer_quic_fallback(peer.session.clone(), peer.quic_media_inbox.clone());
        let request_id = request.request_id;
        let display_index = request.display_index;
        let ubr3_meta = prebound_ubr3.as_ref().and_then(|p| {
            ubr3_endpoint.map(|ep| (p.lease.circuit.id, p.lease.expires_in_secs, ep))
        });

        let effective_prewarm = (speculative_prewarm || was_prewarm)
            && self.engine.focus().active_device != peer_id
            && !self.is_peer_in_active_slide(&peer_id);

        match self.usp_streams.start_remote_offer_for_relayed_peer(
            RemoteOfferParams {
                viewer_id: self.local_device.id.clone(),
                target_peer: peer_id.clone(),
                target_display,
                target_monitors,
                target_is_phone,
                remote_addr,
                remote_cert_fp,
                initial_rtt_us,
                request,
                speculative_prewarm: effective_prewarm,
                reply,
            },
            prebound_ubr3,
            quic_backup,
        ) {
            Ok(PreparedRemoteOffer {
                session_id,
                udp_port,
                offer_bytes,
                prev_remote_stop,
                quic_fallback_only,
            }) => {
                if let Some((prev_peer, prev_sid)) = prev_remote_stop {
                    self.active_ubr3_media_leases.remove(&prev_sid);
                    let _ = self.enqueue_control(
                        &prev_peer,
                        ControlMessage::StreamStop {
                            session_id: prev_sid,
                            reason: Some("replaced by new stream".to_owned()),
                        },
                    );
                }
                if !quic_fallback_only && let Some((circuit_id, ttl_secs, endpoint)) = ubr3_meta {
                    let now = Instant::now();
                    self.active_ubr3_media_leases.insert(
                        session_id,
                        ActiveUbr3MediaLease {
                            peer_id: peer_id.clone(),
                            circuit_id,
                            endpoint,
                            installed_at: now,
                            expires_at: now + Duration::from_secs(u64::from(ttl_secs)),
                            ttl_secs,
                            is_viewer: true,
                            renew_in_flight: false,
                            last_renew_attempt: None,
                            server_lacks_renew: false,
                        },
                    );
                }
                let announced = if quic_fallback_only {
                    announce_quic_fallback(session_id, |msg| self.enqueue_control(&peer_id, msg))
                } else {
                    Ok(())
                };
                if let Err(e) = announced.and_then(|()| {
                    self.enqueue_control(
                        &peer_id,
                        ControlMessage::StreamOffer { session_id, udp_port, offer_bytes },
                    )
                }) {
                    self.active_usp_viewers.remove(&peer_id);
                    self.usp_prewarm_sessions.remove(&peer_id);
                    self.usp_prewarm_retreat_deadlines.remove(&peer_id);
                    self.usp_streams
                        .abort_pending_offer(session_id, format!("send stream offer failed: {e}"));
                } else {
                    self.active_usp_viewers.insert(
                        peer_id.clone(),
                        ActiveUspViewerEntry {
                            session_id,
                            display_index,
                        },
                    );
                    let still_prewarm = was_prewarm
                        && self.engine.focus().active_device != peer_id
                        && !self.is_peer_in_active_slide(&peer_id);
                    if still_prewarm {
                        self.usp_prewarm_sessions.insert(peer_id.clone(), session_id);
                        if let Some((sid, _)) = self.usp_prewarm_retreat_deadlines.get_mut(&peer_id)
                        {
                            *sid = session_id;
                        }
                    } else {
                        self.usp_prewarm_sessions.remove(&peer_id);
                        self.usp_prewarm_retreat_deadlines.remove(&peer_id);
                    }
                }
            }
            Err(err) => {
                self.active_usp_viewers.remove(&peer_id);
                let _ = self.notify_tx.send(HubNotification::UspStreamStopped {
                    request_id,
                    session_id: 0,
                    target: Some(peer_id),
                    reason: err,
                    is_error: true,
                });
            }
        }
    }

    fn is_local_display_asleep_for_prewarm(&self) -> bool {
        !self.screen_active
            || (self.config.usp_capture_mode == UspCaptureMode::Native
                && unbezel_platform::is_display_asleep())
    }

    fn notify_peer_display_asleep(&mut self, peer_id: &DeviceId) {
        let was_active = self.screen_active;
        self.set_screen_active(false);
        if !was_active
            && self
                .peers
                .get(peer_id)
                .is_some_and(|peer| peer.supports_screen_state)
        {
            let _ = self.enqueue_control(peer_id, ControlMessage::ScreenActive(false));
        }
    }

    #[allow(clippy::too_many_lines)]
    fn serve_usp_stream_offer(
        &mut self,
        peer_id: &DeviceId,
        session_id: u64,
        udp_port: u16,
        offer_bytes: Vec<u8>,
    ) {
        if !self.peers.contains_key(peer_id) {
            return;
        }
        // Enforce the EXACT same screen-capture permission policy as `serve_agent_capture`.
        if !Self::allows_usp_sender(&self.config, &self.peer_policies, peer_id) {
            let _ = self.enqueue_control(
                peer_id,
                ControlMessage::StreamRejected {
                    session_id,
                    reason: "user_denied: remote screen viewing is disabled on this peer"
                        .to_owned(),
                },
            );
            return;
        }
        // Speculative edge-approach prewarms must never wake a sleeping monitor (even when the
        // viewer had a stale awake cache between local display-sleep polls). Refresh the peer's
        // sleep state and reject non-fatally; deliberate slide entry sends a non-prewarm offer.
        if offer_bytes_is_speculative_prewarm(&offer_bytes)
            && self.is_local_display_asleep_for_prewarm()
        {
            self.notify_peer_display_asleep(peer_id);
            let _ = self.enqueue_control(
                peer_id,
                ControlMessage::StreamRejected {
                    session_id,
                    reason: USP_PREWARM_SKIPPED_DISPLAY_ASLEEP.to_owned(),
                },
            );
            return;
        }
        let Some(peer) = self.peers.get(peer_id) else {
            return;
        };
        // An explicit new stream offer from a permitted peer means the controller intentionally
        // reconnected after a prior host-side disconnect; lift any remaining input cooldown.
        self.host_disconnect_cooldown.remove(peer_id);
        if peer.session.via_relay() {
            let conn_gen = peer.conn_gen;
            let viewer_fp = peer.session.remote_fingerprint();
            let Some(peer) = self.peers.get_mut(peer_id) else {
                return;
            };
            let viewer_forced_quic = peer.quic_fallback_offer_sessions.remove(&session_id);
            let setup = peer.relay_offers.begin(session_id);
            let local_fp = self.local_full_fingerprint();
            let wan_relay_control = self.config.wan_relay_control.clone();
            if !viewer_forced_quic
                && let (Some(endpoint), Some(local_fp)) = (wan_relay_control, local_fp)
            {
                let wire_tx = self.wire_tx.clone();
                let peer_id_task = peer_id.clone();
                tokio::spawn(async move {
                    let res = prepare_ubr3_media_socket(
                        &endpoint,
                        local_fp,
                        viewer_fp,
                        false,
                        true,
                        Duration::from_secs(5),
                    )
                    .await;
                    let (prebound_ubr3, ubr3_error) = match res {
                        Ok(prebound) => (Some(prebound), None),
                        Err(err) => (None, Some(err)),
                    };
                    let _ = wire_tx.send(PeerWireEvent::RelayedSenderMediaReady {
                        peer_id: peer_id_task,
                        conn_gen,
                        setup,
                        udp_port,
                        offer_bytes,
                        prebound_ubr3,
                        ubr3_endpoint: Some(endpoint),
                        ubr3_error,
                    });
                });
            } else {
                if !viewer_forced_quic
                    && announce_quic_fallback(session_id, |msg| self.enqueue_control(peer_id, msg))
                        .is_err()
                {
                    return;
                }
                self.finish_relayed_sender_offer(
                    peer_id,
                    conn_gen,
                    setup,
                    udp_port,
                    offer_bytes,
                    None,
                    None,
                    None,
                );
            }
            return;
        }
        let viewer_ip = peer.session.remote_addr().ip();
        let control = peer.control.clone();
        let is_p2p_wan = peer.session.connection_path().is_p2p_wan();
        let p2p_quic_transport = is_p2p_wan.then(|| {
            build_peer_quic_fallback_sender(peer.session.clone(), peer.quic_media_inbox.clone())
        });
        let local_monitors = self
            .engine
            .layout()
            .get(&self.local_device.id)
            .map_or_default(|p| p.monitors().to_vec());
        let incoming_params = IncomingOfferParams {
            viewer_peer: peer_id.clone(),
            viewer_ip,
            viewer_udp_port: udp_port,
            session_id,
            offer_bytes,
            local_device_id: self.local_device.id.clone(),
            local_display: self.local_device.display,
            local_monitors,
            local_fingerprint: self.config.local_fingerprint.clone(),
            capture_mode: self.config.usp_capture_mode,
            screen_capture: Arc::clone(&self.screen_capture),
            control,
        };
        if let Some(quic_transport) = p2p_quic_transport {
            self.usp_streams.handle_incoming_offer_with_transport(
                incoming_params,
                UdpBindPolicy::QuicFallbackOnly,
                Some(quic_transport),
            );
        } else {
            self.usp_streams.handle_incoming_offer(incoming_params);
        }
        self.sync_host_control_status();
    }

    #[allow(clippy::too_many_arguments)]
    fn finish_relayed_sender_offer(
        &mut self,
        peer_id: &DeviceId,
        conn_gen: u64,
        setup: RelaySetup,
        udp_port: u16,
        offer_bytes: Vec<u8>,
        prebound_ubr3: Option<PreboundUbr3Relay>,
        ubr3_endpoint: Option<RelayControlEndpoint>,
        ubr3_error: Option<String>,
    ) {
        let Some(peer) = self
            .peers
            .get_mut(peer_id)
            .filter(|p| p.conn_gen == conn_gen)
        else {
            return;
        };
        if !peer.relay_offers.complete(setup) {
            return;
        }
        let session_id = setup.session_id;
        // Re-verify permissions in case they were revoked while async relay setup was in flight.
        if !Self::allows_usp_sender(&self.config, &self.peer_policies, peer_id) {
            let _ = self.enqueue_control(
                peer_id,
                ControlMessage::StreamRejected {
                    session_id,
                    reason: "user_denied: remote screen viewing is disabled on this peer"
                        .to_owned(),
                },
            );
            return;
        }
        if offer_bytes_is_speculative_prewarm(&offer_bytes)
            && self.is_local_display_asleep_for_prewarm()
        {
            self.notify_peer_display_asleep(peer_id);
            let _ = self.enqueue_control(
                peer_id,
                ControlMessage::StreamRejected {
                    session_id,
                    reason: USP_PREWARM_SKIPPED_DISPLAY_ASLEEP.to_owned(),
                },
            );
            return;
        }
        if let Some(err) = ubr3_error {
            self.log_store.record(
                "warn",
                "usp",
                format!(
                    "sender UBR3 media setup failed for relayed peer `{peer_id}` ({err}); falling back to QUIC datagrams"
                ),
            );
            if announce_quic_fallback(session_id, |msg| self.enqueue_control(peer_id, msg)).is_err() {
                return;
            }
        }
        let Some(peer) = self.peers.get(peer_id) else {
            return;
        };
        let viewer_ip = peer.session.remote_addr().ip();
        let control = peer.control.clone();
        let quic_fallback =
            build_peer_quic_fallback_sender(peer.session.clone(), peer.quic_media_inbox.clone());
        let local_monitors = self
            .engine
            .layout()
            .get(&self.local_device.id)
            .map_or_default(|p| p.monitors().to_vec());
        let ubr3_meta = prebound_ubr3.as_ref().and_then(|p| {
            ubr3_endpoint.map(|ep| (p.lease.circuit.id, p.lease.expires_in_secs, ep))
        });
        self.usp_streams.handle_incoming_offer_for_relayed_peer(
            IncomingOfferParams {
                viewer_peer: peer_id.clone(),
                viewer_ip,
                viewer_udp_port: udp_port,
                session_id,
                offer_bytes,
                local_device_id: self.local_device.id.clone(),
                local_display: self.local_device.display,
                local_monitors,
                local_fingerprint: self.config.local_fingerprint.clone(),
                capture_mode: self.config.usp_capture_mode,
                screen_capture: Arc::clone(&self.screen_capture),
                control,
            },
            prebound_ubr3,
            quic_fallback,
        );
        if let Some((circuit_id, ttl_secs, endpoint)) = ubr3_meta {
            let now = Instant::now();
            self.active_ubr3_media_leases.insert(
                session_id,
                ActiveUbr3MediaLease {
                    peer_id: peer_id.clone(),
                    circuit_id,
                    endpoint,
                    installed_at: now,
                    expires_at: now + Duration::from_secs(u64::from(ttl_secs)),
                    ttl_secs,
                    is_viewer: false,
                    renew_in_flight: false,
                    last_renew_attempt: None,
                    server_lacks_renew: false,
                },
            );
        }
        self.sync_host_control_status();
    }

    fn sync_host_control_status(&mut self) {
        let outgoing = self.usp_streams.active_outgoing_viewers();
        for (viewer_id, _) in &outgoing {
            self.had_remote_control_peers.insert(viewer_id.clone());
        }
        let mut all_viewer_ids: Vec<String> =
            outgoing.iter().map(|(id, _)| id.to_string()).collect();
        if let Some(ref ctrl) = self.controlling_peer {
            let ctrl_str = ctrl.to_string();
            if !all_viewer_ids.contains(&ctrl_str) {
                all_viewer_ids.push(ctrl_str);
            }
        }
        all_viewer_ids.sort();
        all_viewer_ids.dedup();
        let next = outgoing.first().map(|(viewer_id, audio_streaming)| {
            let peer_name = self
                .peers
                .get(viewer_id)
                .map_or_else(
                    || viewer_id.to_string(),
                    |p| p.session.remote_device().name.clone(),
                );
            let input_active = self.controlling_peer.as_ref() == Some(viewer_id);
            HostControlStatus {
                peer_id: viewer_id.to_string(),
                peer_name,
                streaming: true,
                input_active,
                audio_streaming: *audio_streaming,
                all_viewer_ids,
            }
        });
        if next != self.last_host_control_status {
            self.last_host_control_status.clone_from(&next);
            let _ = self
                .notify_tx
                .send(HubNotification::HostControlStateChanged(next));
        }
    }

    pub(super) fn allows_usp_sender(
        config: &HubConfig,
        policies: &HashMap<DeviceId, PeerAccessPolicy>,
        id: &DeviceId,
    ) -> bool {
        let peer_policy = policies.get(id).cloned().unwrap_or_default();
        if peer_policy.relation == PeerRelation::CircleMember {
            return false;
        }
        match config.allow_remote_access {
            Some(false) => false,
            Some(true) => {
                // Personal Space remote desktop viewing is decoupled from automation `allow_agent`,
                // while still honoring explicit per-peer `agent_override` denials and SharedDevice bounds.
                if peer_policy.relation == PeerRelation::Personal {
                    peer_policy
                        .agent_override
                        .as_ref()
                        .is_none_or(|override_policy| override_policy.screenshot)
                } else {
                    peer_policy
                        .effective_agent_policy(&config.permission_policy)
                        .screenshot
                }
            }
            None => {
                config.allow_agent
                    && peer_policy
                        .effective_agent_policy(&config.permission_policy)
                        .screenshot
            }
        }
    }

    fn enforce_usp_sender_permissions(&mut self) {
        const REVOKED: &str = "permission_revoked: remote screen viewing was disabled on this peer";
        let allowed =
            |id: &DeviceId| Self::allows_usp_sender(&self.config, &self.peer_policies, id);
        let revoked = self.usp_streams.enforce_sender_permissions(allowed);
        let mut revoked_peers: HashSet<DeviceId> = HashSet::new();
        // A permission snapshot at completion cannot detect revoke -> regrant.
        // Retire the token on this hub turn, before a later grant can be processed.
        for (id, peer) in &mut self.peers {
            if !allowed(id)
                && let Some(session_id) = peer.relay_offers.revoke()
            {
                let _ = peer.enqueue(
                    id,
                    ControlMessage::StreamRejected {
                        session_id,
                        reason: REVOKED.to_owned(),
                    },
                    &self.wire_tx,
                );
            }
        }
        for (peer_id, session_id) in revoked {
            revoked_peers.insert(peer_id.clone());
            let _ = self.enqueue_control(
                &peer_id,
                ControlMessage::StreamStop {
                    session_id,
                    reason: Some(REVOKED.to_owned()),
                },
            );
        }
        // Close the blind-input race window on the SAME hub tick: if the current lease holder
        // lost remote-viewing permission (e.g. a mobile/viewer controller whose screen stream
        // was just revoked), synchronously release its lease, force-revoke its entry generation,
        // restore display profiles, and tear down any privacy curtain without locking the host.
        if let Some(holder) = self.controlling_peer.clone()
            && !allowed(&holder)
        {
            if let Some(peer) = self.peers.get_mut(&holder) {
                peer.entry_warp.force_revoke();
            }
            self.release_control_lease_internal(false, false);
            let _ = self.enqueue_control(
                &holder,
                ControlMessage::ControlBusy {
                    holder: self.local_device.id.clone(),
                    holder_label: self.local_device.name.clone(),
                },
            );
            revoked_peers.insert(holder);
        }
        for peer_id in revoked_peers {
            self.restore_display_profiles_for_peer(Some(&peer_id));
            self.teardown_privacy_curtain_for_peer(Some(&peer_id), false);
        }
        self.sync_host_control_status();
    }

    fn serve_agent_capture(&self, peer_id: &DeviceId, req: ScreenCaptureRequest) {
        let Some(peer) = self.peers.get(peer_id) else {
            return;
        };
        let request_id = req.request_id;
        let session = peer.session.clone();
        let control = peer.control.clone();
        let effective_policy = self.effective_agent_policy_for(peer_id);
        if !self.config.allow_agent || !effective_policy.screenshot {
            let _ = self.enqueue_control(
                peer_id,
                ControlMessage::AgentCaptureError {
                    request_id,
                    error: "user_denied: remote screenshot is disabled on this peer".to_owned(),
                },
            );
            return;
        }
        let capture = Arc::clone(&self.screen_capture);
        let notify = self.notify_tx.clone();
        let bulk_tx_counter = self.flight.bulk_bytes_tx_counter();
        tokio::spawn(async move {
            let result = tokio::task::spawn_blocking(move || capture.capture_screen(&req))
                .await
                .map_err(|e| format!("screen capture task panicked: {e}"))
                .and_then(|r| r.map_err(|e| e.to_string()));
            match result {
                Ok(captured) => {
                    let byte_len = captured.bytes.len() as u64;
                    if let Err(e) = session.send_screenshot_bulk(&captured).await {
                        let _ = notify.send(HubNotification::Warning(format!(
                            "send screenshot bulk failed: {e}"
                        )));
                        let _ = control.try_send(ControlMessage::AgentCaptureError {
                            request_id,
                            error: e.to_string(),
                        });
                    } else {
                        bulk_tx_counter.fetch_add(byte_len, Ordering::Relaxed);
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

    fn serve_agent_action(
        &mut self,
        peer_id: &DeviceId,
        request_id: u64,
        action: AgentAction,
    ) {
        let Some(peer) = self.peers.get(peer_id) else {
            return;
        };
        let control = peer.control.clone();
        let effective_policy = self.effective_agent_policy_for(peer_id);
        let action_allowed = match &action {
            AgentAction::Pointer(_)
            | AgentAction::Keyboard(_)
            | AgentAction::UiAction(_) => self.config.allow_agent && effective_policy.input,
            AgentAction::ClipboardRead { .. } | AgentAction::ClipboardWrite { .. } => {
                self.config.allow_agent && effective_policy.clipboard
            }
        };
        if !action_allowed {
            let _ = self.enqueue_control(
                peer_id,
                ControlMessage::AgentActionResponse(Box::new(AgentActionResponse {
                    request_id,
                    ok: false,
                    error: Some(
                        "user_denied: requested remote capability is disabled on this peer"
                            .to_owned(),
                    ),
                    clipboard_bytes: None,
                })),
            );
            return;
        }
        self.agent_lease_until = Some(Instant::now() + Duration::from_secs(5));
        let injector = Arc::clone(&self.injector);
        let clipboard = Arc::clone(&self.clipboard);
        tokio::spawn(async move {
            let resp = execute_agent_action(request_id, action, injector, clipboard).await;
            let _ = control.try_send(ControlMessage::AgentActionResponse(Box::new(resp)));
        });
    }

    fn serve_ui_tree(&self, peer_id: &DeviceId, req: UiTreeRequest) {
        let Some(peer) = self.peers.get(peer_id) else {
            return;
        };
        let request_id = req.request_id;
        let control = peer.control.clone();
        let effective_policy = self.effective_agent_policy_for(peer_id);
        if !self.config.allow_agent || !(effective_policy.screenshot || effective_policy.input) {
            let _ = self.enqueue_control(
                peer_id,
                ControlMessage::UiTreeResponse(Box::new(UiTreeResponse {
                    request_id,
                    ok: false,
                    foreground_package: None,
                    display_width: self.local_device.display.pixel_width,
                    display_height: self.local_device.display.pixel_height,
                    nodes: Vec::new(),
                    error: Some(
                        "user_denied: remote UI inspection is disabled on this peer".to_owned(),
                    ),
                })),
            );
            return;
        }
        let injector = Arc::clone(&self.injector);
        let disp = self.local_device.display;
        tokio::spawn(async move {
            let resp = match tokio::task::spawn_blocking(move || injector.dump_ui_tree(&req)).await
            {
                Ok(Ok(mut r)) => {
                    r.request_id = request_id;
                    r
                }
                Ok(Err(e)) => UiTreeResponse {
                    request_id,
                    ok: false,
                    foreground_package: None,
                    display_width: disp.pixel_width,
                    display_height: disp.pixel_height,
                    nodes: Vec::new(),
                    error: Some(e.to_string()),
                },
                Err(e) => UiTreeResponse {
                    request_id,
                    ok: false,
                    foreground_package: None,
                    display_width: disp.pixel_width,
                    display_height: disp.pixel_height,
                    nodes: Vec::new(),
                    error: Some(format!("ui tree task panicked: {e}")),
                },
            };
            let _ = control.try_send(ControlMessage::UiTreeResponse(Box::new(resp)));
        });
    }

    #[allow(clippy::too_many_lines)]
    fn handle_heartbeat_tick(&mut self) {
        self.sweep_drags();
        self.poll_mobile();
        let now_ms = self.now_ms();
        let now = Instant::now();
        if self.engine.focus().is_remote() {
            let active = self.engine.focus().active_device.clone();
            let mask = self.engine.remote_modifier_mask();
            let _ = self.enqueue_control(&active, ControlMessage::ModifierSync { mask });
        } else if let Some(target) = self.engine.remote_window_target().cloned() {
            let mask = self.engine.remote_window_modifier_mask();
            let _ = self.enqueue_control(&target, ControlMessage::ModifierSync { mask });
        }
        let expired_probes: Vec<(DeviceId, u64)> = self
            .pending_probes
            .iter()
            .filter_map(|(k, (deadline, _))| (now >= *deadline).then_some(k.clone()))
            .collect();
        for key in expired_probes {
            if let Some((_, reply)) = self.pending_probes.remove(&key) {
                let _ = reply.send(false);
            }
        }
        let expired_wol: Vec<u64> = self
            .pending_wol
            .iter()
            .filter_map(|(&id, pending)| (now >= pending.deadline).then_some(id))
            .collect();
        for id in expired_wol {
            if let Some(pending) = self.pending_wol.remove(&id) {
                let _ = pending
                    .reply
                    .send(Err("Wake-on-LAN proxy timed out".to_owned()));
            }
        }
        let sweep = now.saturating_duration_since(self.last_table_sweep_at) >= TABLE_SWEEP_INTERVAL;
        let active_focus = self.engine.focus().active_device.clone();
        let active_slide_peers: HashSet<DeviceId> = self
            .engine
            .active_slides()
            .map(|(_, id, _)| id.clone())
            .collect();
        let remote_window_peer = self.engine.remote_window_target().cloned();
        let mut relayed_timeouts: Vec<(DeviceId, u64)> = Vec::new();
        let mut silent_viewers = Vec::new();
        for (peer_id, peer) in &mut self.peers {
            let viewing = self.active_usp_viewers.contains_key(peer_id);
            let input = active_focus == *peer_id
                || self.controlling_peer.as_ref() == Some(peer_id)
                || active_slide_peers.contains(peer_id)
                || remote_window_peer.as_ref() == Some(peer_id)
                || viewing
                || self.in_flight_relayed_offers.contains_key(peer_id);
            if peer.heartbeat.due(now, peer.is_outbound, input, || {
                peer.session.bulk_stream_frames()
            }) {
                let _ = peer.enqueue(
                    peer_id,
                    ControlMessage::Heartbeat { sent_at_ms: now_ms },
                    &self.wire_tx,
                );
            }
            if input || !peer.heartbeat.negotiated || sweep {
                peer.table_drops.sweep(now);
                let rtt = peer.session.rtt();
                self.flight
                    .observe_peer_rtt(peer_id.as_str(), rtt.as_secs_f64() * 1000.0);
                self.usp_streams
                    .observe_peer_rtt(peer_id, u64::try_from(rtt.as_micros()).unwrap_or(u64::MAX));
                let timeout_ms = relayed_active_heartbeat_timeout_ms(rtt);
                if peer.heartbeat.viewer_timed_out(
                    now,
                    viewing,
                    peer.last_activity,
                    Duration::from_millis(timeout_ms),
                ) {
                    silent_viewers.push(peer_id.clone());
                } else if peer.session.connection_path().is_wan() {
                    relayed_timeouts.push((peer_id.clone(), timeout_ms));
                }
            }
        }
        for peer_id in silent_viewers {
            self.remove_peer_internal(&peer_id, "stream peer heartbeat timed out", true);
        }
        for (peer_id, timeout_ms) in relayed_timeouts {
            self.engine.set_active_timeout(&peer_id, Some(timeout_ms));
        }
        self.sweep_expired_pending_rpcs(now);
        for (peer_id, session_id) in self.usp_streams.sweep_expired_offers(now) {
            self.clear_usp_viewer_matching(Some(&peer_id), Some(session_id));
            let _ = self.enqueue_control(
                &peer_id,
                ControlMessage::StreamStop {
                    session_id,
                    reason: Some("stream negotiation timed out".to_owned()),
                },
            );
        }
        let pruned_viewers = self.usp_streams.prune_finished_viewers();
        for (target, sid) in pruned_viewers {
            if let Some(peer_id) = target {
                self.clear_usp_viewer_matching(Some(&peer_id), Some(sid));
            }
        }
        let pruned_senders = self.usp_streams.prune_finished_senders();
        if !pruned_senders.is_empty() {
            for pruned_peer in &pruned_senders {
                if !self.is_peer_streaming_outgoing(pruned_peer) {
                    self.restore_display_profiles_for_peer(Some(pruned_peer));
                    if self.controlling_peer.as_ref() != Some(pruned_peer) {
                        self.teardown_privacy_curtain_for_peer(Some(pruned_peer), true);
                    }
                }
            }
            self.sync_host_control_status();
        }
        self.sweep_expired_pending_wakes(now);
        self.drive_ubr3_media_circuit_renewals(now);

        // Receiver-side dead-man's switch: if local injector holds synthetic keys/buttons and
        // the controlling peer has gone silent beyond heartbeat_timeout_ms, force-release all.
        let has_held =
            !self.injector.held_keys().is_empty() || !self.injector.held_buttons().is_empty();
        if has_held && self.agent_lease_until.is_none_or(|until| now >= until) {
            let timeout_dur = Duration::from_millis(self.config.engine_config.heartbeat_timeout_ms);
            let controller_silent = match &self.controlling_peer {
                None => true,
                Some(id) => self
                    .peers
                    .get(id)
                    .is_none_or(|p| now.saturating_duration_since(p.last_activity) > timeout_dur),
            };
            if controller_silent {
                let silent_id = self.controlling_peer.clone();
                self.release_control_lease_internal(true, true);
                self.flight.record_event(
                    now_ms,
                    FlightEventKind::DeadMansSwitch,
                    silent_id.as_ref().map(DeviceId::as_str),
                    "released all held local inputs after controller silence",
                );
                if let Some(id) = silent_id {
                    let _ = self.notify_tx.send(HubNotification::Warning(format!(
                        "controlling peer `{id}` went silent; released all held local inputs"
                    )));
                }
            }
        }

        // Shared-device control lease idle expiration: automatically free the device if the
        // current holder stops sending input longer than `control_lease_idle_timeout`.
        if self.config.device_mode == DeviceMode::Shared
            && self.controlling_peer.is_some()
            && self
                .controlling_last_input_at
                .is_some_and(|t| now.saturating_duration_since(t) >= self.config.control_lease_idle_timeout)
        {
            self.release_control_lease_internal(true, true);
        }

        // Periodically expire TTL-bound Shared Coffee Table items.
        if sweep {
            self.last_table_sweep_at = now;
            self.sweep_expired_table_items();
        }

        self.check_perf_and_uipi(now, now_ms);

        self.dispatch_engine(EngineInput::Tick { now_ms });
    }

    fn check_perf_and_uipi(&mut self, now: Instant, now_ms: u64) {
        let uipi_count = self.injector.uipi_blocked_count();
        if uipi_count > self.perf_state.uipi_blocked {
            let delta = uipi_count - self.perf_state.uipi_blocked;
            self.perf_state.uipi_blocked = uipi_count;
            let elev = unbezel_platform::windows_elevated_input_status();
            let detail = format!(
                "SendInput blocked by Windows UIPI (+{delta}, total={uipi_count}, helper_connected={}, process_elevated={})",
                elev.helper_connected, elev.process_elevated
            );
            self.flight.record_event(
                now_ms,
                FlightEventKind::UipiBlocked,
                None,
                detail.clone(),
            );
            self.log_store.record("warn", "platform", detail);
            if !elev.helper_connected
                && !elev.process_elevated
                && self
                    .perf_state
                    .uipi_notify_at
                    .is_none_or(|t| now.saturating_duration_since(t) >= UIPI_NOTIFY_THROTTLE)
            {
                self.perf_state.uipi_notify_at = Some(now);
                let _ = self
                    .notify_tx
                    .send(HubNotification::UipiBlocked { count: uipi_count });
            }
        }

        let elapsed = now.saturating_duration_since(self.perf_state.summary_at);
        if elapsed < PERF_SUMMARY_INTERVAL {
            return;
        }
        self.perf_state.summary_at = now;

        let c = self.flight.counters();
        let d_tx = c.pointer_tx_frames.saturating_sub(self.perf_state.pointer_tx);
        let d_rx = c.pointer_rx_frames.saturating_sub(self.perf_state.pointer_rx);
        let d_err = c
            .datagrams_tx_errors
            .saturating_sub(self.perf_state.datagram_tx_err);
        let d_tx_coal = c
            .coalesced_input_batches
            .saturating_sub(self.perf_state.coalesced_tx_batches);
        let d_rx_coal = c
            .pointer_rx_coalesced_batches
            .saturating_sub(self.perf_state.coalesced_rx_batches);

        self.perf_state.pointer_tx = c.pointer_tx_frames;
        self.perf_state.pointer_rx = c.pointer_rx_frames;
        self.perf_state.datagram_tx_err = c.datagrams_tx_errors;
        self.perf_state.coalesced_tx_batches = c.coalesced_input_batches;
        self.perf_state.coalesced_rx_batches = c.pointer_rx_coalesced_batches;

        if d_tx == 0 && d_rx == 0 && d_err == 0 {
            return;
        }

        let secs = elapsed.as_secs_f64().max(0.001);
        let tx_rate = d_tx as f64 / secs;
        let rx_rate = d_rx as f64 / secs;
        let life_max_gap_ms = c.pointer_rx_max_gap_ms;
        let interval_gap_ms = self.flight.take_interval_pointer_rx_max_gap_ms();
        let cap = self.capture.capture_diagnostics();
        let inj = self.injector.injector_diagnostics();
        let mut rtt_parts = Vec::with_capacity(self.peers.len());
        for (id, peer) in &self.peers {
            let rtt_ms = peer.session.rtt().as_secs_f64() * 1000.0;
            rtt_parts.push(format!("{id}={rtt_ms:.1}ms@{}", peer.session.remote_addr()));
        }
        rtt_parts.sort();
        let rtt_str = if rtt_parts.is_empty() {
            "none".to_owned()
        } else {
            rtt_parts.join(",")
        };
        let summary = format!(
            "perf {secs:.1}s: tx={d_tx} ({tx_rate:.0}/s err={d_err} coal={d_tx_coal}) rx={d_rx} ({rx_rate:.0}/s coal={d_rx_coal} gap_max={interval_gap_ms}ms life_gap_max={life_max_gap_ms}ms) rtt=[{rtt_str}] cap[p99={}us warps={} fallback={} timeouts={} anchor_skip={}] inj[p99={}us uipi={} hfail={} elev={}]",
            cap.hook_latency.p99_ns / 1_000,
            cap.anchor_recenter_warps,
            cap.input_monitoring_fallback,
            cap.tap_disabled_by_timeout,
            cap.anchor_jumps_suppressed,
            inj.inject_latency.p99_ns / 1_000,
            inj.uipi_blocked_count,
            inj.helper_failed_count,
            inj.elevated_helper_connected,
        );
        self.flight.record_event(
            now_ms,
            FlightEventKind::PerfSummary,
            None,
            summary.clone(),
        );
        self.log_store.record("perf", "input", summary);
    }

    fn record_pending_clipboard_fetch(
        &mut self,
        peer_id: DeviceId,
        conn_gen: u64,
        offer_id: PayloadId,
        mime_type: String,
        origin: ClipboardFetchOrigin,
    ) {
        let key = (peer_id, conn_gen, offer_id, mime_type);
        if let Some(existing) = self.pending_clipboard_fetches.get_mut(&key) {
            if origin == ClipboardFetchOrigin::Manual {
                *existing = ClipboardFetchOrigin::Manual;
            }
            return;
        }
        if self.pending_clipboard_fetches.len() >= 64
            && let Some(oldest) = self
                .pending_clipboard_fetches
                .keys()
                .min_by_key(|(_, _, id, _)| *id)
                .cloned()
        {
            self.pending_clipboard_fetches.remove(&oldest);
        }
        self.pending_clipboard_fetches.insert(key, origin);
    }

    fn try_materialize_pending_inline(
        &mut self,
        filter: Option<(&DeviceId, PayloadId)>,
        mime_type: &str,
    ) -> bool {
        let Some(pending) = self.pending_inline_clipboard.as_ref() else {
            return false;
        };
        if Instant::now() >= pending.expires_at {
            self.pending_inline_clipboard = None;
            return false;
        }
        if mime_type != "text/plain" {
            return false;
        }
        if let Some((source, id)) = filter
            && (pending.source != *source || pending.offer_id != id)
        {
            return false;
        }
        if let Some(space) = self.config.personal_space.as_ref()
            && !space.allows(&pending.source_fp)
        {
            self.pending_inline_clipboard = None;
            return false;
        }
        if !self
            .effective_peer_policy(&pending.source)
            .allows_clipboard_fetch()
        {
            self.pending_inline_clipboard = None;
            return false;
        }
        let (offer_id, source, text, sensitive) = {
            let Some(pending) = self.pending_inline_clipboard.as_ref() else {
                return false;
            };
            (
                pending.offer_id,
                pending.source.clone(),
                pending.text.clone(),
                pending.sensitive,
            )
        };
        self.begin_local_clipboard_write();
        if let Err(e) = self.clipboard.write_remote_clipboard(
            &source,
            offer_id,
            "text/plain",
            text.as_bytes(),
            sensitive,
            false,
        ) {
            // Retain `pending_inline_clipboard` across transient OS clipboard lock failures so
            // the user can retry manual retrieval within its original TTL.
            let _ = self.notify_tx.send(HubNotification::Warning(format!(
                "write clipboard failed: {e}"
            )));
            return true;
        }
        self.pending_inline_clipboard = None;
        let digest = (!sensitive).then(|| {
            (
                "text/plain".to_owned(),
                blake3::hash(text.as_bytes()).to_hex().to_string(),
            )
        });
        self.finish_local_clipboard_write(digest);
        let _ = self
            .notify_tx
            .send(HubNotification::ClipboardMaterialized {
                offer_id,
                mime_type: "text/plain".to_owned(),
                bytes_len: text.len(),
                blake3_hex: String::new(),
                elapsed: Duration::ZERO,
            });
        true
    }

    fn begin_local_clipboard_write(&mut self) {
        self.clipboard_write_epoch = self.clipboard_write_epoch.wrapping_add(1);
        self.local_clipboard_changed_at = None;
        let mut guard = self
            .clipboard_guard
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.write_epoch = self.clipboard_write_epoch;
        guard.active_local_offer = None;
        guard.digest = None;
    }

    fn finish_local_clipboard_write(&mut self, materialized: Option<(String, String)>) {
        self.last_materialized_clipboard = materialized.map(|(mime_type, blake3_hex)| {
            MaterializedClipboardDigest {
                mime_type,
                blake3_hex,
                at: Instant::now(),
            }
        });
        if let Ok(Some(meta)) = self.clipboard.read_local_meta() {
            self.last_clipboard_seq = meta.sequence;
        }
    }

    fn publish_local_clipboard_change(
        &mut self,
        sequence: u64,
        mime_types: Vec<String>,
        total_bytes: u64,
        force: bool,
    ) {
        if !force && sequence == self.last_clipboard_seq {
            return;
        }
        self.pending_inline_clipboard = None;
        self.last_materialized_clipboard = None;
        if force {
            self.local_clipboard_observed_meta_seq = Some(sequence);
            self.local_clipboard_changed_at = Some(Instant::now());
        } else if !self.local_clipboard_os_seq_baselined {
            // Fallback when the platform backend does not provide a lightweight OS sequence:
            // track changes via metadata sequence without fabricating an age on first observation.
            if let Some(prev) = self.local_clipboard_observed_meta_seq {
                if prev != sequence {
                    self.local_clipboard_observed_meta_seq = Some(sequence);
                    self.local_clipboard_changed_at = Some(Instant::now());
                }
            } else {
                self.local_clipboard_observed_meta_seq = Some(sequence);
            }
        } else {
            // OS sequence is authoritative (including disconnected copies); associate this
            // metadata sequence without resetting the already-recorded change timestamp.
            self.local_clipboard_observed_meta_seq = Some(sequence);
        }
        self.last_clipboard_seq = sequence;
        self.dispatch_engine(EngineInput::LocalClipboardChanged {
            mime_types,
            total_bytes,
        });
    }

    fn poll_and_publish_clipboard(&mut self, force: bool) {
        if let Ok(Some(meta)) = self.clipboard.read_local_meta() {
            self.publish_local_clipboard_change(
                meta.sequence,
                meta.mime_types,
                meta.total_bytes,
                force,
            );
        }
    }

    #[allow(clippy::too_many_lines)]
    fn publish_inline_clipboard(
        &mut self,
        text: String,
        sensitive: bool,
        label: Option<String>,
        targets: Option<Vec<(DeviceId, u64, String)>>,
        expires_at: Option<Instant>,
        ack_reply: Option<oneshot::Sender<Vec<String>>>,
    ) {
        let now = Instant::now();
        if self.config.device_mode == DeviceMode::Shared
            || text.is_empty()
            || text.len() > MAX_INLINE_CLIPBOARD_BYTES
            || expires_at.is_some_and(|exp| now >= exp)
            || ack_reply.as_ref().is_some_and(oneshot::Sender::is_closed)
        {
            if let Some(reply) = ack_reply {
                let _ = reply.send(Vec::new());
            }
            return;
        }
        let eligible: Vec<(DeviceId, u64, String, bool)> = if let Some(pinned) = targets {
            pinned
                .into_iter()
                .filter_map(|(id, expected_gen, expected_fp)| {
                    let peer = self.peers.get(&id)?;
                    if peer.conn_gen != expected_gen || peer.session.is_closed() {
                        return None;
                    }
                    let actual_fp = peer.session.remote_fingerprint().full_hex();
                    if !actual_fp.eq_ignore_ascii_case(&expected_fp)
                        || !self.effective_peer_policy(&id).allows_clipboard_auto_sync()
                    {
                        return None;
                    }
                    Some((id, peer.conn_gen, actual_fp, peer.supports_clipboard_inline))
                })
                .collect()
        } else {
            self.peers
                .iter()
                .filter(|(id, peer)| {
                    !peer.session.is_closed()
                        && self.effective_peer_policy(id).allows_clipboard_auto_sync()
                })
                .map(|(id, peer)| {
                    (
                        id.clone(),
                        peer.conn_gen,
                        peer.session.remote_fingerprint().full_hex(),
                        peer.supports_clipboard_inline,
                    )
                })
                .collect()
        };
        if eligible.is_empty() {
            if let Some(reply) = ack_reply {
                let _ = reply.send(Vec::new());
            }
            return;
        }

        self.pending_inline_clipboard = None;
        self.last_materialized_clipboard = None;
        self.clipboard_sampled_through = self.next_conn_gen;
        if let Ok(Some(meta)) = self.clipboard.read_local_meta() {
            self.last_clipboard_seq = meta.sequence;
        }
        let offer = self.engine.clipboard_mut().publish_local(
            self.local_device.id.clone(),
            vec!["text/plain".to_owned()],
            text.len() as u64,
        );

        let clean_label = label
            .map(|s| s.trim().chars().take(48).collect::<String>())
            .filter(|s| !s.is_empty());
        let inline_msg = ControlMessage::ClipboardInline(Box::new(InlineClipboard {
            id: offer.id,
            source: offer.source.clone(),
            generation: offer.generation,
            text: text.clone(),
            sensitive,
            label: clean_label,
        }));

        let want_ack = ack_reply.is_some();
        let ack_deadline = expires_at.map_or_else(
            || now + Duration::from_millis(1200),
            |exp| exp.min(now + Duration::from_millis(1200)),
        );
        let mut waiters: Vec<(String, oneshot::Receiver<bool>)> = Vec::new();
        let mut legacy_recipients = HashSet::new();
        for (peer_id, conn_gen, fp, supports_inline) in eligible {
            if supports_inline {
                if self
                    .enqueue_control_with_expiry(&peer_id, inline_msg.clone(), expires_at)
                    .is_ok()
                {
                    let now_ms = self.now_ms();
                    self.flight.record_bulk_tx(
                        now_ms,
                        peer_id.as_str(),
                        text.len() as u64,
                        "clipboard_inline",
                    );
                    if want_ack {
                        let (tx, rx) = oneshot::channel();
                        self.pending_inline_acks
                            .insert((peer_id, conn_gen, offer.id), (ack_deadline, tx));
                        waiters.push((fp, rx));
                    }
                }
            } else {
                legacy_recipients.insert(peer_id.clone());
                if self
                    .enqueue_control_with_expiry(
                        &peer_id,
                        ControlMessage::ClipboardOffer(offer.clone()),
                        expires_at,
                    )
                    .is_ok()
                    && want_ack
                {
                    // Legacy confirmation completes only when the peer fetches and finishes reading
                    // the bulk clipboard stream in `serve_clipboard_fetch`.
                    let (tx, rx) = oneshot::channel();
                    self.pending_legacy_otp_acks
                        .insert((peer_id, conn_gen, offer.id), (ack_deadline, tx));
                    waiters.push((fp, rx));
                }
            }
        }
        if !legacy_recipients.is_empty() {
            if self.clipboard_offer_recipients.len() >= 32
                && let Some(oldest) = self.clipboard_offer_recipients.keys().min().copied()
            {
                self.clipboard_offer_recipients.remove(&oldest);
            }
            self.clipboard_offer_recipients
                .insert(offer.id, legacy_recipients);
            if self.local_inline_offers.len() >= 8
                && let Some(oldest) = self.local_inline_offers.keys().min().copied()
            {
                self.local_inline_offers.remove(&oldest);
            }
            self.local_inline_offers.insert(offer.id, text);
        }
        if let Some(reply) = ack_reply {
            if waiters.is_empty() {
                let _ = reply.send(Vec::new());
            } else {
                tokio::spawn(async move {
                    let mut confirmed = Vec::with_capacity(waiters.len());
                    let mut set = tokio::task::JoinSet::new();
                    for (fp, rx) in waiters {
                        set.spawn(async move { matches!(rx.await, Ok(true)).then_some(fp) });
                    }
                    while let Ok(Some(res)) = tokio::time::timeout(
                        ack_deadline.saturating_duration_since(Instant::now()),
                        set.join_next(),
                    )
                    .await
                    {
                        if let Ok(Some(fp)) = res {
                            confirmed.push(fp);
                        }
                    }
                    set.abort_all();
                    let _ = reply.send(confirmed);
                });
            }
        }
    }

    fn send_clipboard_inline_ack(&self, peer_id: &DeviceId, offer_id: PayloadId, accepted: bool) {
        let _ = self.enqueue_control(
            peer_id,
            ControlMessage::TableSyncRequest {
                circle_id: format!(
                    "{CLIPBOARD_INLINE_ACK_PREFIX}{}:{}",
                    offer_id.0,
                    u8::from(accepted)
                ),
            },
        );
    }

    fn handle_clipboard_inline(&mut self, peer_id: &DeviceId, inline: InlineClipboard) {
        let policy_allows = self.effective_peer_policy(peer_id).allows_clipboard_auto_sync();
        if inline.source != *peer_id || !policy_allows {
            return;
        }
        if self.config.device_mode == DeviceMode::Shared
            || inline.text.is_empty()
            || inline.text.len() > MAX_INLINE_CLIPBOARD_BYTES
        {
            self.send_clipboard_inline_ack(peer_id, inline.id, false);
            return;
        }
        let offer = PayloadOffer {
            id: inline.id,
            source: inline.source.clone(),
            generation: inline.generation,
            kind: PayloadKind::Clipboard {
                mime_types: vec!["text/plain".to_owned()],
            },
            total_bytes: inline.text.len() as u64,
            lazy: false,
        };
        if !self.engine.clipboard().is_fresh(&offer) {
            self.send_clipboard_inline_ack(peer_id, inline.id, false);
            return;
        }
        let source_fp = self
            .peers
            .get(peer_id)
            .map_or_default(|p| p.session.remote_fingerprint().full_hex());
        self.last_clipboard_offer = Some(offer.clone());
        self.clipboard_guard
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .active_local_offer = None;
        let _ = self.clipboard.advertise_remote_lazy(&offer);
        self.dispatch_engine(EngineInput::RemoteClipboardOffer(offer));

        let now_ms = self.now_ms();
        self.flight.record_bulk_rx(
            now_ms,
            peer_id.as_str(),
            inline.text.len() as u64,
            "clipboard_inline",
        );

        let mut materialized = false;
        if self.config.auto_materialize_clipboard_max_bytes > 0 {
            self.begin_local_clipboard_write();
            match self.clipboard.write_remote_clipboard(
                peer_id,
                inline.id,
                "text/plain",
                inline.text.as_bytes(),
                inline.sensitive,
                true,
            ) {
                Ok(()) => {
                    materialized = true;
                    self.pending_inline_clipboard = None;
                    let digest = (!inline.sensitive).then(|| {
                        (
                            "text/plain".to_owned(),
                            blake3::hash(inline.text.as_bytes()).to_hex().to_string(),
                        )
                    });
                    self.finish_local_clipboard_write(digest);
                }
                Err(e) => {
                    let _ = self.notify_tx.send(HubNotification::Warning(format!(
                        "write clipboard failed: {e}"
                    )));
                }
            }
        }
        if !materialized {
            let ttl = Duration::from_secs(if inline.sensitive { 120 } else { 300 });
            self.pending_inline_clipboard = Some(PendingInlineClipboard {
                offer_id: inline.id,
                source: inline.source.clone(),
                source_fp,
                text: inline.text.clone(),
                sensitive: inline.sensitive,
                expires_at: Instant::now() + ttl,
            });
        }
        self.send_clipboard_inline_ack(peer_id, inline.id, true);

        let clean_label = inline
            .label
            .map(|s| s.trim().chars().take(48).collect::<String>())
            .filter(|s| !s.is_empty());
        let _ = self
            .notify_tx
            .send(HubNotification::ClipboardInlineReceived {
                offer_id: inline.id,
                source: inline.source,
                text: inline.text,
                sensitive: inline.sensitive,
                label: clean_label,
                materialized,
            });
    }

    async fn stage_and_park_files(&mut self, edge: Edge, paths: Vec<PathBuf>, now_ms: u64) {
        let Ok((entries, staged)) = collect_transfer_files(&paths, false).await else {
            return;
        };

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
                self.staged_files.insert(
                    item.offer.id,
                    StagedOffer {
                        allowed_recipient: None,
                        files: staged.clone(),
                    },
                );
            }
            self.execute_effect(effect);
        }
    }

    fn send_direct_batch(
        &mut self,
        target: &DeviceId,
        generation: u64,
        edge: Edge,
        (mut entries, staged): FileBatch,
    ) -> Result<usize, String> {
        let Some(peer) = self
            .peers
            .get(target)
            .filter(|p| p.conn_gen == generation && !p.session.is_closed())
        else {
            return Err("接收设备连接已变化，请重新发送".into());
        };
        let now_ms = self.now_ms();
        let include_dirs = peer.supports_file_clipboard;
        // Non-empty parents are implicit in the existing shelf wire format.
        if include_dirs {
            let parents: HashSet<_> = entries
                .iter()
                .filter_map(|e| e.relative_path.rsplit_once('/').map(|(p, _)| p.to_owned()))
                .collect();
            entries.retain(|e| !e.is_dir || !parents.contains(&e.relative_path));
        }
        let count = entries.len();

        self.engine.handle_into(
            EngineInput::EdgeShelfDrop {
                edge,
                entries,
                now_ms,
            },
            &mut self.effects_buf,
        );
        let emitted: Vec<EngineEffect> = std::mem::take(&mut self.effects_buf);
        let mut sent_offer = false;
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
                self.staged_files.insert(
                    item.offer.id,
                    StagedOffer {
                        allowed_recipient: Some((target.clone(), self.peers[target].conn_gen)),
                        files: staged.clone(),
                    },
                );
                self.enqueue_control(target, ControlMessage::ShelfPark(item.clone()))
                    .map_err(|e| format!("向 `{target}` 发送文件通知失败: {e}"))?;
                sent_offer = true;
            } else {
                self.execute_effect(effect);
            }
        }
        if !sent_offer {
            return Err("未能创建文件中转架传输通知".to_owned());
        }
        Ok(count)
    }

    #[allow(clippy::too_many_lines)]
    fn serve_clipboard_fetch(
        &mut self,
        peer_id: &DeviceId,
        conn_gen: u64,
        offer_id: PayloadId,
        mime_type: String,
    ) {
        // Gate 3 (Fetch): strictly enforce per-peer clipboard isolation & offer recipient allowlist.
        if !self.effective_peer_policy(peer_id).allows_clipboard_fetch() {
            return;
        }
        if let Some(allowed) = self.clipboard_offer_recipients.get(&offer_id)
            && !allowed.contains(peer_id)
        {
            return;
        }
        let Some(peer) = self.peers.get(peer_id) else {
            return;
        };
        let signed = peer.session.personal_link().is_some();
        if signed
            && (!self.clipboard_offer_recipients.contains_key(&offer_id)
                || self
                    .engine
                    .clipboard()
                    .active_offer()
                    .is_none_or(|o| o.id != offer_id || o.source != self.local_device.id))
        {
            return;
        }
        let inline_payload = if mime_type == "text/plain" {
            self.local_inline_offers
                .get(&offer_id)
                .map(|s| s.as_bytes().to_vec())
        } else {
            None
        };
        let legacy_ack = self
            .pending_legacy_otp_acks
            .remove(&(peer_id.clone(), conn_gen, offer_id))
            .map(|(_, tx)| tx);
        let expected_sequence = self.last_clipboard_seq;
        let expected_write_epoch = self.clipboard_write_epoch;
        let clipboard = Arc::clone(&self.clipboard);
        let clipboard_guard = Arc::clone(&self.clipboard_guard);
        let session = peer.session.clone();
        let notify = self.notify_tx.clone();
        let bulk_tx_counter = self.flight.bulk_bytes_tx_counter();
        let record_served = inline_payload.is_none();
        tokio::spawn(async move {
            let bytes = if let Some(inline_bytes) = inline_payload {
                (mime_type, inline_bytes)
            } else {
                match tokio::task::spawn_blocking(move || {
                    {
                        let guard = clipboard_guard
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        if guard.write_epoch != expected_write_epoch
                            || (signed && guard.active_local_offer != Some(offer_id))
                        {
                            return Err(unbezel_platform::PlatformError::Clipboard(
                                "剪贴板已更新".into(),
                            ));
                        }
                    }
                    if signed {
                        match clipboard.read_current_local_meta()? {
                            Some(m) if m.sequence == expected_sequence => {}
                            _ => {
                                return Err(unbezel_platform::PlatformError::Clipboard(
                                    "剪贴板已更新".into(),
                                ));
                            }
                        }
                    }
                    let raw = clipboard.read_local_bytes(&mime_type)?;
                    let served_hash =
                        record_served.then(|| blake3::hash(&raw).to_hex().to_string());
                    {
                        let mut guard = clipboard_guard
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        if guard.write_epoch != expected_write_epoch
                            || (signed && guard.active_local_offer != Some(offer_id))
                        {
                            return Err(unbezel_platform::PlatformError::Clipboard(
                                "剪贴板已更新".into(),
                            ));
                        }
                        if let Some(blake3_hex) = served_hash {
                            guard.digest = Some(ServedClipboardDigest {
                                write_epoch: expected_write_epoch,
                                sequence: expected_sequence,
                                mime_type: mime_type.clone(),
                                blake3_hex,
                            });
                        }
                    }
                    Ok((mime_type, raw))
                })
                .await
                {
                    Ok(Ok(pair)) => pair,
                    Ok(Err(e)) => {
                        if let Some(tx) = legacy_ack {
                            let _ = tx.send(false);
                        }
                        let _ = notify.send(HubNotification::Warning(format!(
                            "read local clipboard failed: {e}"
                        )));
                        return;
                    }
                    Err(e) => {
                        if let Some(tx) = legacy_ack {
                            let _ = tx.send(false);
                        }
                        let _ = notify.send(HubNotification::Warning(format!(
                            "clipboard worker join failed: {e}"
                        )));
                        return;
                    }
                }
            };
            let byte_len = bytes.1.len() as u64;
            let send_res = if legacy_ack.is_some() {
                session
                    .send_clipboard_bulk_confirmed(offer_id, bytes.0, &bytes.1)
                    .await
            } else {
                session
                    .send_clipboard_bulk(offer_id, bytes.0, &bytes.1)
                    .await
            };
            if let Err(e) = send_res {
                if let Some(tx) = legacy_ack {
                    let _ = tx.send(false);
                }
                let _ = notify.send(HubNotification::Warning(format!(
                    "clipboard bulk send failed: {e}"
                )));
            } else {
                bulk_tx_counter.fetch_add(byte_len, Ordering::Relaxed);
                if let Some(tx) = legacy_ack {
                    let _ = tx.send(true);
                }
            }
        });
    }

    const fn is_desktop_host(&self) -> bool {
        matches!(
            self.local_device.platform,
            Platform::MacOs | Platform::Windows | Platform::Linux
        )
    }

    fn observe_local_clipboard_os_seq(&mut self, observed_write_epoch: u64, os_seq: Option<u64>) {
        if observed_write_epoch != self.clipboard_write_epoch {
            return;
        }
        if !self.local_clipboard_os_seq_baselined {
            self.local_clipboard_os_seq_baselined = true;
            self.local_clipboard_observed_os_seq = os_seq;
            return;
        }
        if let Some(seq) = os_seq
            && self.local_clipboard_observed_os_seq != Some(seq)
        {
            self.local_clipboard_observed_os_seq = Some(seq);
            self.local_clipboard_changed_at = Some(Instant::now());
        }
    }

    fn clipboard_pull_peer_allowed(&self, peer_id: &DeviceId, conn_gen: u64) -> bool {
        if !self.is_desktop_host() || self.config.device_mode == DeviceMode::Shared {
            return false;
        }
        let Some(peer) = self.peers.get(peer_id) else {
            return false;
        };
        if peer.conn_gen != conn_gen
            || peer.session.is_closed()
            || peer.session.table_only()
            || peer.session.personal_link().is_none()
        {
            return false;
        }
        let policy = self.effective_peer_policy(peer_id);
        policy.relation == PeerRelation::Personal && policy.allows_clipboard_fetch()
    }

    fn clipboard_pull_file_fallback_allowed(&self, peer_id: &DeviceId, conn_gen: u64) -> bool {
        self.clipboard_pull_peer_allowed(peer_id, conn_gen)
            && self.config.file_clipboard
            && self.config.device_mode == DeviceMode::Personal
            && self.config.auto_materialize_clipboard_max_bytes > 0
            && self
                .effective_peer_policy(peer_id)
                .allows_clipboard_auto_sync()
            && !self.file_clipboard.has_remote()
    }

    fn start_clipboard_pull(
        &mut self,
        target: &DeviceId,
        prefer: crate::clipboard_pull::ClipboardPullPreference,
        known_digest: Option<String>,
        max_bytes: u64,
        reply: oneshot::Sender<Result<crate::clipboard_pull::ClipboardPullResult, String>>,
    ) {
        let Some(peer) = self.peers.get(target) else {
            let _ = reply.send(Err("目标设备未连接".to_owned()));
            return;
        };
        if peer.session.is_closed()
            || peer.session.table_only()
            || peer.session.personal_link().is_none()
            || !self.effective_peer_policy(target).allows_clipboard_fetch()
        {
            let _ = reply.send(Err("该设备不允许同步剪贴板".to_owned()));
            return;
        }
        let conn_gen = peer.conn_gen;
        let nonce = self.next_clipboard_pull_nonce & 0x0000_ffff_ffff_ffff;
        self.next_clipboard_pull_nonce = self.next_clipboard_pull_nonce.wrapping_add(1).max(1);
        let offer_id = crate::clipboard_pull::pull_payload_id(nonce);
        let cap = max_bytes.clamp(1, crate::clipboard_pull::MAX_CLIPBOARD_PULL_BYTES);
        let req = crate::clipboard_pull::ClipboardPullRequest {
            nonce,
            prefer,
            known_digest,
            max_bytes: cap,
        };
        if let Err(err) = self.enqueue_control(
            target,
            ControlMessage::TableSyncRequest {
                circle_id: req.encode(),
            },
        ) {
            let _ = reply.send(Err(err));
            return;
        }
        self.pending_clipboard_pulls.insert(
            (target.clone(), conn_gen, offer_id),
            PendingClipboardPull {
                deadline: Instant::now() + Duration::from_secs(10),
                max_bytes: cap,
                header: None,
                bulk: None,
                reply,
            },
        );
    }

    fn handle_clipboard_pull_request(
        &mut self,
        peer_id: &DeviceId,
        conn_gen: u64,
        request: crate::clipboard_pull::ClipboardPullRequest,
    ) {
        if !self.clipboard_pull_peer_allowed(peer_id, conn_gen) {
            let _ = self.enqueue_control(
                peer_id,
                ControlMessage::TableSyncRequest {
                    circle_id: crate::clipboard_pull::ClipboardPullHeader::Denied {
                        nonce: request.nonce,
                    }
                    .encode(),
                },
            );
            return;
        }
        let clipboard = Arc::clone(&self.clipboard);
        let tx = self.wire_tx.clone();
        let peer_id = peer_id.clone();
        let observed_write_epoch = self.clipboard_write_epoch;
        let allow_file_fallback = self.clipboard_pull_file_fallback_allowed(&peer_id, conn_gen);
        tokio::spawn(async move {
            let prefer = request.prefer;
            let max_bytes = request.max_bytes;
            let snapshot = tokio::task::spawn_blocking(move || {
                crate::clipboard_pull::read_local_clipboard_snapshot(
                    clipboard.as_ref(),
                    prefer,
                    max_bytes,
                    allow_file_fallback,
                )
            })
            .await
            .unwrap_or(crate::clipboard_pull::LocalClipboardSnapshot::Empty);
            let _ = tx.send(PeerWireEvent::ClipboardPullSnapshotReady {
                peer_id,
                conn_gen,
                observed_write_epoch,
                request,
                snapshot,
            });
        });
    }

    #[allow(clippy::too_many_lines)]
    fn finish_clipboard_pull_request(
        &mut self,
        peer_id: &DeviceId,
        conn_gen: u64,
        observed_write_epoch: u64,
        request: &crate::clipboard_pull::ClipboardPullRequest,
        snapshot: crate::clipboard_pull::LocalClipboardSnapshot,
    ) {
        if !self.clipboard_pull_peer_allowed(peer_id, conn_gen) {
            let _ = self.enqueue_control(
                peer_id,
                ControlMessage::TableSyncRequest {
                    circle_id: crate::clipboard_pull::ClipboardPullHeader::Denied {
                        nonce: request.nonce,
                    }
                    .encode(),
                },
            );
            return;
        }
        if observed_write_epoch != self.clipboard_write_epoch {
            // A remote clipboard write intervened while reading; never echo it back.
            let _ = self.enqueue_control(
                peer_id,
                ControlMessage::TableSyncRequest {
                    circle_id: crate::clipboard_pull::ClipboardPullHeader::Empty {
                        nonce: request.nonce,
                    }
                    .encode(),
                },
            );
            return;
        }
        let Some(session) = self.peers.get(peer_id).map(|p| p.session.clone()) else {
            return;
        };
        match snapshot {
            crate::clipboard_pull::LocalClipboardSnapshot::Empty => {
                let _ = self.enqueue_control(
                    peer_id,
                    ControlMessage::TableSyncRequest {
                        circle_id: crate::clipboard_pull::ClipboardPullHeader::Empty {
                            nonce: request.nonce,
                        }
                        .encode(),
                    },
                );
            }
            crate::clipboard_pull::LocalClipboardSnapshot::TooLarge {
                byte_len,
                from_file,
            } => {
                if from_file && !self.clipboard_pull_file_fallback_allowed(peer_id, conn_gen) {
                    let header = if self.file_clipboard.has_remote() {
                        crate::clipboard_pull::ClipboardPullHeader::Empty {
                            nonce: request.nonce,
                        }
                    } else {
                        crate::clipboard_pull::ClipboardPullHeader::Denied {
                            nonce: request.nonce,
                        }
                    };
                    let _ = self.enqueue_control(
                        peer_id,
                        ControlMessage::TableSyncRequest {
                            circle_id: header.encode(),
                        },
                    );
                    return;
                }
                let _ = self.enqueue_control(
                    peer_id,
                    ControlMessage::TableSyncRequest {
                        circle_id: crate::clipboard_pull::ClipboardPullHeader::TooLarge {
                            nonce: request.nonce,
                            byte_len,
                        }
                        .encode(),
                    },
                );
            }
            crate::clipboard_pull::LocalClipboardSnapshot::Ready {
                mime_type,
                bytes,
                digest,
                meta_seq,
                os_seq,
                file_seq,
                from_file,
            } => {
                if from_file && !self.clipboard_pull_file_fallback_allowed(peer_id, conn_gen) {
                    let header = if self.file_clipboard.has_remote() {
                        crate::clipboard_pull::ClipboardPullHeader::Empty {
                            nonce: request.nonce,
                        }
                    } else {
                        crate::clipboard_pull::ClipboardPullHeader::Denied {
                            nonce: request.nonce,
                        }
                    };
                    let _ = self.enqueue_control(
                        peer_id,
                        ControlMessage::TableSyncRequest {
                            circle_id: header.encode(),
                        },
                    );
                    return;
                }
                if os_seq.is_some() || self.local_clipboard_os_seq_baselined {
                    // OS sequence is authoritative: record meta/file sequences without resetting
                    // the timestamp captured when the actual OS copy occurred (even while offline).
                    self.observe_local_clipboard_os_seq(observed_write_epoch, os_seq);
                    if let Some(seq) = meta_seq {
                        self.local_clipboard_observed_meta_seq = Some(seq);
                    }
                    if let Some(seq) = file_seq {
                        self.local_clipboard_observed_file_seq = Some(seq);
                    }
                } else if let Some(seq) = meta_seq {
                    if let Some(prev) = self.local_clipboard_observed_meta_seq {
                        if prev != seq {
                            self.local_clipboard_observed_meta_seq = Some(seq);
                            self.local_clipboard_changed_at = Some(Instant::now());
                        }
                    } else {
                        self.local_clipboard_observed_meta_seq = Some(seq);
                    }
                } else if let Some(seq) = file_seq {
                    if let Some(prev) = self.local_clipboard_observed_file_seq {
                        if prev != seq {
                            self.local_clipboard_observed_file_seq = Some(seq);
                            self.local_clipboard_changed_at = Some(Instant::now());
                        }
                    } else {
                        self.local_clipboard_observed_file_seq = Some(seq);
                    }
                }
                let age_ms = self
                    .local_clipboard_changed_at
                    .map(|t| t.elapsed().as_millis() as u64);
                let byte_len = bytes.len() as u64;
                if request.known_digest.as_deref() == Some(digest.as_str()) {
                    let _ = self.enqueue_control(
                        peer_id,
                        ControlMessage::TableSyncRequest {
                            circle_id: crate::clipboard_pull::ClipboardPullHeader::Unchanged {
                                nonce: request.nonce,
                                digest,
                                mime_type,
                                byte_len,
                                age_ms,
                            }
                            .encode(),
                        },
                    );
                    return;
                }
                let header = crate::clipboard_pull::ClipboardPullHeader::Ok {
                    nonce: request.nonce,
                    digest,
                    mime_type: mime_type.clone(),
                    byte_len,
                    age_ms,
                };
                if self
                    .enqueue_control(
                        peer_id,
                        ControlMessage::TableSyncRequest {
                            circle_id: header.encode(),
                        },
                    )
                    .is_err()
                {
                    return;
                }
                let offer_id = crate::clipboard_pull::pull_payload_id(request.nonce);
                let bulk_tx_counter = self.flight.bulk_bytes_tx_counter();
                tokio::spawn(async move {
                    if session
                        .send_clipboard_bulk_confirmed(offer_id, mime_type, &bytes)
                        .await
                        .is_ok()
                    {
                        bulk_tx_counter.fetch_add(byte_len, Ordering::Relaxed);
                    }
                });
            }
        }
    }

    fn handle_clipboard_pull_response(
        &mut self,
        peer_id: &DeviceId,
        conn_gen: u64,
        header: crate::clipboard_pull::ClipboardPullHeader,
    ) {
        let key = (
            peer_id.clone(),
            conn_gen,
            crate::clipboard_pull::pull_payload_id(header.nonce()),
        );
        match header {
            crate::clipboard_pull::ClipboardPullHeader::Unchanged {
                digest,
                mime_type,
                byte_len,
                age_ms,
                ..
            } => {
                if let Some(entry) = self.pending_clipboard_pulls.remove(&key) {
                    let _ = entry.reply.send(Ok(
                        crate::clipboard_pull::ClipboardPullResult::Unchanged {
                            mime_type,
                            digest,
                            byte_len,
                            age_ms,
                        },
                    ));
                }
            }
            crate::clipboard_pull::ClipboardPullHeader::Empty { .. } => {
                if let Some(entry) = self.pending_clipboard_pulls.remove(&key) {
                    let _ = entry
                        .reply
                        .send(Ok(crate::clipboard_pull::ClipboardPullResult::Empty));
                }
            }
            crate::clipboard_pull::ClipboardPullHeader::TooLarge { byte_len, .. } => {
                if let Some(entry) = self.pending_clipboard_pulls.remove(&key) {
                    let _ = entry.reply.send(Ok(
                        crate::clipboard_pull::ClipboardPullResult::TooLarge { byte_len },
                    ));
                }
            }
            crate::clipboard_pull::ClipboardPullHeader::Denied { .. } => {
                if let Some(entry) = self.pending_clipboard_pulls.remove(&key) {
                    let _ = entry
                        .reply
                        .send(Ok(crate::clipboard_pull::ClipboardPullResult::Denied));
                }
            }
            crate::clipboard_pull::ClipboardPullHeader::Ok {
                digest,
                mime_type,
                byte_len,
                age_ms,
                ..
            } => {
                let Some(entry) = self.pending_clipboard_pulls.get_mut(&key) else {
                    return;
                };
                if byte_len > entry.max_bytes {
                    if let Some(entry) = self.pending_clipboard_pulls.remove(&key) {
                        let _ = entry.reply.send(Ok(
                            crate::clipboard_pull::ClipboardPullResult::TooLarge { byte_len },
                        ));
                    }
                    return;
                }
                entry.header = Some(PendingClipboardPullMeta {
                    digest,
                    mime_type,
                    byte_len,
                    age_ms,
                });
                if entry.bulk.is_some() {
                    self.complete_pending_clipboard_pull(&key);
                }
            }
        }
    }

    fn handle_clipboard_pull_bulk(
        &mut self,
        peer_id: &DeviceId,
        conn_gen: u64,
        offer_id: PayloadId,
        mime_type: String,
        bytes: Vec<u8>,
    ) {
        let key = (peer_id.clone(), conn_gen, offer_id);
        let Some(entry) = self.pending_clipboard_pulls.get_mut(&key) else {
            return;
        };
        if (bytes.len() as u64) > entry.max_bytes {
            if let Some(entry) = self.pending_clipboard_pulls.remove(&key) {
                let _ =
                    entry
                        .reply
                        .send(Ok(crate::clipboard_pull::ClipboardPullResult::TooLarge {
                            byte_len: bytes.len() as u64,
                        }));
            }
            return;
        }
        entry.bulk = Some((mime_type, bytes));
        if entry.header.is_some() {
            self.complete_pending_clipboard_pull(&key);
        }
    }

    fn complete_pending_clipboard_pull(&mut self, key: &(DeviceId, u64, PayloadId)) {
        let Some(entry) = self.pending_clipboard_pulls.remove(key) else {
            return;
        };
        let (Some(meta), Some((bulk_mime, bytes))) = (entry.header, entry.bulk) else {
            let _ = entry
                .reply
                .send(Err("incomplete clipboard pull".to_owned()));
            return;
        };
        if (bytes.len() as u64) != meta.byte_len || bulk_mime != meta.mime_type {
            let _ = entry
                .reply
                .send(Err("clipboard pull metadata mismatch".to_owned()));
            return;
        }
        let actual_digest =
            crate::clipboard_pull::compute_clipboard_digest(&meta.mime_type, &bytes);
        if actual_digest != meta.digest {
            let _ = entry
                .reply
                .send(Err("clipboard pull digest mismatch".to_owned()));
            return;
        }
        let _ = entry
            .reply
            .send(Ok(crate::clipboard_pull::ClipboardPullResult::Fetched {
                mime_type: meta.mime_type,
                bytes,
                digest: meta.digest,
                age_ms: meta.age_ms,
            }));
    }

    fn serve_shelf_take(&mut self, peer_id: &DeviceId, payload_id: PayloadId) {
        let Some(peer) = self.peers.get(peer_id) else {
            return;
        };
        let Some(offer) = self.staged_files.get(&payload_id).cloned() else {
            return;
        };
        // Enforce recipient authorization for directed offers so other peers cannot pull them.
        if let Some((ref allowed, generation)) = offer.allowed_recipient
            && (allowed != peer_id || generation != peer.conn_gen)
        {
            return;
        }
        self.send_file_batch(peer_id, payload_id, offer.files);
    }

    fn send_file_batch(
        &self,
        peer_id: &DeviceId,
        payload_id: PayloadId,
        files: Vec<(String, PathBuf)>,
    ) {
        let Some(peer) = self.peers.get(peer_id) else {
            return;
        };
        let key = (peer_id.clone(), payload_id);
        {
            let mut active = self.active_shelf_sends.lock().expect("active shelf lock");
            if !active.insert(key.clone()) {
                // Already sending this offer to this peer; deduplicate concurrent retries.
                return;
            }
        }
        let active_sends = Arc::clone(&self.active_shelf_sends);
        let control = peer.control.clone();
        let session = peer.session.clone();
        let notify = self.notify_tx.clone();
        let bulk_tx_counter = self.flight.bulk_bytes_tx_counter();
        tokio::spawn(async move {
            for (rel_path, src_path) in files {
                let meta = tokio::fs::symlink_metadata(&src_path).await;
                let result = if let Ok(meta) = meta
                    && meta.is_file()
                {
                    session
                        .send_shelf_file_bulk(payload_id, rel_path, &src_path)
                        .await
                        .map(|sent| sent.bytes_transferred)
                        .map_err(|e| e.to_string())
                } else {
                    Err("源文件已移动或类型变化".into())
                };
                match result {
                    Ok(size) => {
                        bulk_tx_counter.fetch_add(size, Ordering::Relaxed);
                    }
                    Err(e) => {
                        let _ = notify.send(HubNotification::Warning(format!("文件发送失败：{e}")));
                        if payload_id.is_drag_files() {
                            let _ = control.try_send(file_drag::cancel(payload_id));
                            break;
                        }
                        if payload_id.is_clipboard_files() {
                            let _ = control.try_send(file_clipboard::unavailable(payload_id));
                            break;
                        }
                    }
                }
            }
            active_sends.lock().expect("active shelf lock").remove(&key);
        });
    }

    fn enqueue_control(&self, peer_id: &DeviceId, msg: ControlMessage) -> Result<(), String> {
        self.enqueue_control_with_expiry(peer_id, msg, None)
    }

    fn enqueue_control_with_expiry(
        &self,
        peer_id: &DeviceId,
        msg: ControlMessage,
        expires_at: Option<Instant>,
    ) -> Result<(), String> {
        let Some(peer) = self.peers.get(peer_id) else {
            return Err(format!("peer `{peer_id}` is not connected"));
        };
        peer.enqueue_with_expiry(peer_id, msg, expires_at, &self.wire_tx)
    }

    fn broadcast_control(&self, msg: &ControlMessage) {
        for (peer_id, peer) in &self.peers {
            let _ = peer.enqueue(peer_id, msg.clone(), &self.wire_tx);
        }
    }

    fn effective_peer_policy(&self, peer_id: &DeviceId) -> PeerAccessPolicy {
        self.peer_policies
            .get(peer_id)
            .cloned()
            .unwrap_or_default()
    }

    fn task_endpoint(&self, id: &DeviceId) -> Result<String, String> {
        let peer = self
            .peers
            .get(id)
            .ok_or("device_offline: task peer disconnected")?;
        if !peer.supports_tasks {
            return Err("platform_unsupported: tasks require a compatible desktop peer".into());
        }
        Ok(peer.session.remote_fingerprint().full_hex())
    }

    fn serve_task(
        &self,
        peer_id: &DeviceId,
        request_id: u64,
        caller: String,
        action: unbezel_proto::ops::TaskAction,
    ) {
        let Some(peer) = self.peers.get(peer_id) else {
            return;
        };
        let target = self.local_device.id.to_string();
        let result = if matches!(
            self.local_device.platform,
            Platform::Android | Platform::Ios
        ) {
            Err("platform_unsupported: desktop tasks only".to_owned())
        } else if !self.effective_agent_policy_for(peer_id).command_exec {
            Err("user_denied: command execution disabled".to_owned())
        } else if caller.is_empty() || caller.len() > 256 {
            Err("invalid caller".to_owned())
        } else if matches!(action, unbezel_proto::ops::TaskAction::Inspect) {
            let session = peer.session.clone();
            tokio::spawn(async move {
                let result = crate::inspect::inspect(target).await.map(|v| v.to_string());
                let _ = session
                    .send_control(&ControlMessage::TaskResponse { request_id, result })
                    .await;
            });
            return;
        } else {
            let owner = (peer.session.remote_fingerprint().full_hex(), caller);
            self.task_registry
                .handle(owner, target, action)
                .map(|v| v.to_string())
        };
        let _ = self.enqueue_control(peer_id, ControlMessage::TaskResponse { request_id, result });
    }

    fn effective_agent_policy_for(&self, peer_id: &DeviceId) -> PermissionPolicy {
        self.effective_peer_policy(peer_id)
            .effective_agent_policy(&self.config.permission_policy)
    }

    fn current_lease_info(&self) -> ControlLeaseInfo {
        ControlLeaseInfo {
            holder: self.controlling_peer.clone(),
            holder_label: self.controlling_peer_label.clone(),
            acquired_at_ms: self.controlling_lease_acquired_ms,
        }
    }

    fn broadcast_lease_state(&self) {
        let info = self.current_lease_info();
        let _ = self
            .notify_tx
            .send(HubNotification::ControlLeaseChanged(info.clone()));
        let msg = ControlMessage::ControlLeaseChanged(info);
        for peer_id in self.peers.keys() {
            if self.effective_peer_policy(peer_id).input_control {
                let _ = self.enqueue_control(peer_id, msg.clone());
            }
        }
    }

    pub(super) fn is_peer_streaming_outgoing(&mut self, peer_id: &DeviceId) -> bool {
        self.usp_streams
            .active_outgoing_viewers()
            .iter()
            .any(|(id, _)| id == peer_id)
    }

    fn release_control_lease(&mut self) {
        self.release_control_lease_internal(true, false);
    }

    pub(super) fn release_control_lease_internal(
        &mut self,
        teardown_workspace: bool,
        allow_lock_on_disconnect: bool,
    ) {
        self.end_control_drag();
        let prev_holder = self.controlling_peer.take();
        if let Some(peer) = prev_holder.as_ref().and_then(|id| self.peers.get_mut(id)) {
            peer.entry_warp.retire_active();
        }
        self.controlling_peer_label = None;
        self.controlling_lease_acquired_ms = 0;
        self.controlling_last_input_at = None;
        let _ = self.injector.release_all();
        if prev_holder.is_some() {
            self.broadcast_lease_state();
        }
        if teardown_workspace
            && let Some(ref peer_id) = prev_holder
            && !self.is_peer_streaming_outgoing(peer_id)
        {
            self.restore_display_profiles_for_peer(Some(peer_id));
            self.teardown_privacy_curtain_for_peer(Some(peer_id), allow_lock_on_disconnect);
        }
        self.sync_host_control_status();
    }

    fn revoke_local_control_of_peer(&mut self, peer_id: &DeviceId, now_ms: u64) {
        let slide_monitors: Vec<usize> = self
            .engine
            .active_slides()
            .filter_map(|(monitor_index, target, _)| (target == peer_id).then_some(monitor_index))
            .collect();
        for monitor_index in slide_monitors {
            self.dispatch_engine(EngineInput::ExitSlideMonitor {
                monitor_index,
                now_ms,
            });
        }
        if self.engine.remote_window_target() == Some(peer_id) {
            self.dispatch_engine(EngineInput::SetRemoteWindowControl {
                target: None,
                keyboard_capture: false,
                now_ms,
            });
        }
        if self.engine.focus().active_device == *peer_id {
            let target = self.local_device.id.clone();
            self.dispatch_engine(EngineInput::FocusDevice { target, now_ms });
        }
    }

    fn authorize_entry(&mut self, peer_id: &DeviceId) -> bool {
        if self.authorize_remote_input(peer_id, true) {
            return true;
        }
        // A busy/denied generation cannot spring to life when the holder leaves.
        if let Some(peer) = self.peers.get_mut(peer_id) {
            peer.entry_warp.retire_active();
        }
        false
    }

    fn authorize_input_event(&mut self, peer_id: &DeviceId, legacy_acquire: bool) -> bool {
        // Ordinary events can initiate control only between legacy unsigned
        // connections. Once an entry/leave was seen, require a fresh entry.
        if self.controlling_peer.as_ref() != Some(peer_id) {
            let requires_entry = |id: &DeviceId| {
                self.peers.get(id).is_none_or(|peer| {
                    peer.session.personal_link().is_some() || peer.entry_warp.has_generation()
                })
            };
            if !legacy_acquire
                || requires_entry(peer_id)
                || self.controlling_peer.as_ref().is_some_and(requires_entry)
            {
                return false;
            }
        }
        self.authorize_remote_input(peer_id, legacy_acquire)
    }

    pub(super) fn is_same_personal_space_peer(&self, peer_id: &DeviceId) -> bool {
        if self.effective_peer_policy(peer_id).relation != PeerRelation::Personal {
            return false;
        }
        let Some(peer) = self.peers.get(peer_id) else {
            return false;
        };
        if let Some(space) = self.config.personal_space.as_ref() {
            return peer.session.personal_link().is_some()
                && space.allows(&peer.session.remote_fingerprint().full_hex());
        }
        // In non-roster unit tests / legacy Personal mode, any `PeerRelation::Personal` peer on a
        // `DeviceMode::Personal` host belongs to the same personal space.
        self.config.device_mode == DeviceMode::Personal
    }

    pub(super) fn has_active_same_space_controller_excluding(
        &mut self,
        departing: &DeviceId,
    ) -> bool {
        if let Some(holder) = self.controlling_peer.as_ref()
            && holder != departing
            && self.is_same_personal_space_peer(holder)
        {
            return true;
        }
        let viewers: Vec<DeviceId> = self
            .usp_streams
            .active_outgoing_viewers()
            .into_iter()
            .map(|(id, _)| id)
            .collect();
        viewers
            .into_iter()
            .any(|id| id != *departing && self.is_same_personal_space_peer(&id))
    }

    pub(super) fn has_other_active_same_space_controller(&mut self, departing: &DeviceId) -> bool {
        self.is_same_personal_space_peer(departing)
            && self.has_active_same_space_controller_excluding(departing)
    }

    fn handle_incoming_input_text(&mut self, peer_id: &DeviceId, generation: u64, text: &str) {
        if text.is_empty()
            || text.len() > MAX_INPUT_TEXT_BYTES
            || !self.effective_peer_policy(peer_id).input_control
        {
            return;
        }
        let seq = generation as u32;
        let matches_active_gen = self.peers.get(peer_id).is_some_and(|peer| {
            // Side-effect-free exact active generation check (`ControlLease.tla::FreshGrant`):
            // `InputText` must NEVER open a new generation or accept a stale/completed generation.
            let mut probe = peer.entry_warp;
            peer.entry_warp.allows_input()
                && peer.entry_warp.is_live_after_completed(seq)
                && probe.observe_entry(seq) == WarpDecision::Duplicate
        });
        if !matches_active_gen || !self.authorize_input_event(peer_id, false) {
            return;
        }
        if let Err(err) = self.injector.type_text(text)
            && matches!(err, PlatformError::PermissionDenied(_))
            && self
                .peers
                .get(peer_id)
                .is_some_and(|p| p.supports_input_text)
        {
            let _ = self.enqueue_control(
                peer_id,
                ControlMessage::InputFeedback {
                    code: RemoteInputErrorCode::PermissionDenied,
                    message: format!("远端文本注入权限不足：{err}"),
                },
            );
        }
    }

    fn is_personal_space_fingerprint_allowed(&self, fingerprint_hex: &str) -> bool {
        let normalized = fingerprint_hex.trim().to_ascii_lowercase();
        if normalized.is_empty() {
            return false;
        }
        if let Some(space) = self.config.personal_space.as_ref() {
            return space.allows(&normalized);
        }
        // Fallback for non-roster tests: allow only known connected/dormant Personal peers.
        self.peers.iter().any(|(id, p)| {
            self.effective_peer_policy(id).relation == PeerRelation::Personal
                && p.session
                    .remote_fingerprint()
                    .full_hex()
                    .eq_ignore_ascii_case(&normalized)
        }) || self
            .dormant_peers
            .values()
            .any(|d| d.fingerprint.eq_ignore_ascii_case(&normalized))
    }

    fn handle_send_wake_on_lan(
        &mut self,
        target_fingerprint: String,
        target_device_id: Option<DeviceId>,
        mac_address: [u8; 6],
        broadcast_ipv4: Option<[u8; 4]>,
        proxy_peer: Option<DeviceId>,
        reply: oneshot::Sender<Result<WakeOnLanResult, String>>,
    ) {
        if !is_valid_wol_mac(mac_address) {
            let _ = reply.send(Err("无效的 Wake-on-LAN MAC 地址".to_owned()));
            return;
        }
        if !self.is_personal_space_fingerprint_allowed(&target_fingerprint) {
            let _ = reply.send(Err(
                "安全拒绝：仅允许向同个人空间内未暂停的成员发送 Wake-on-LAN".to_owned(),
            ));
            return;
        }
        self.next_remote_req_id = self.next_remote_req_id.wrapping_add(1).max(1);
        let request_id = self.next_remote_req_id;
        if let Some(proxy_id) = proxy_peer {
            let valid_proxy = self.peers.get(&proxy_id).is_some_and(|p| {
                p.supports_wake_on_lan && self.is_same_personal_space_peer(&proxy_id)
            });
            if !valid_proxy {
                let _ = reply.send(Err(
                    "指定的代理设备离线或不支持个人空间 Wake-on-LAN".to_owned()
                ));
                return;
            }
            let req = WakeOnLanRequest {
                request_id,
                target_fingerprint,
                target_device_id,
                mac_address,
                broadcast_ipv4,
            };
            if let Err(err) =
                self.enqueue_control(&proxy_id, ControlMessage::WakeOnLanRequest(Box::new(req)))
            {
                let _ = reply.send(Err(err));
                return;
            }
            self.pending_wol.insert(
                request_id,
                PendingPeerRpc {
                    peer_id: proxy_id,
                    deadline: Instant::now() + Duration::from_secs(5),
                    reply,
                },
            );
            return;
        }
        tokio::spawn(async move {
            let res = tokio::task::spawn_blocking(move || {
                wol::send_wol_magic_packet(mac_address, broadcast_ipv4)
            })
            .await
            .map_err(|e| format!("WoL task panicked: {e}"))
            .and_then(|r| r);
            let _ = reply.send(res.map(|()| WakeOnLanResult {
                request_id,
                sent: true,
                proxy_device_id: None,
                error: None,
            }));
        });
    }

    fn handle_incoming_wake_on_lan_request(&mut self, peer_id: &DeviceId, req: &WakeOnLanRequest) {
        let local_id = self.local_device.id.clone();
        let reject = |this: &Self, reason: &str| {
            let _ = this.enqueue_control(
                peer_id,
                ControlMessage::WakeOnLanResult(Box::new(WakeOnLanResult {
                    request_id: req.request_id,
                    sent: false,
                    proxy_device_id: Some(local_id.clone()),
                    error: Some(reason.to_owned()),
                })),
            );
        };
        if self.config.device_mode != DeviceMode::Personal
            || !self.is_same_personal_space_peer(peer_id)
        {
            reject(self, "user_denied: 仅同个人空间成员可请求代理唤醒");
            return;
        }
        if !is_valid_wol_mac(req.mac_address) {
            reject(self, "invalid_argument: 无效的 MAC 地址");
            return;
        }
        if !self.is_personal_space_fingerprint_allowed(&req.target_fingerprint) {
            reject(self, "user_denied: 目标设备不属于当前个人空间或已暂停");
            return;
        }
        let Some(control) = self.peers.get(peer_id).map(|p| p.control.clone()) else {
            return;
        };
        let request_id = req.request_id;
        let mac = req.mac_address;
        let bcast = req.broadcast_ipv4;
        tokio::spawn(async move {
            let res = tokio::task::spawn_blocking(move || wol::send_wol_magic_packet(mac, bcast))
                .await
                .map_err(|e| format!("WoL task panicked: {e}"))
                .and_then(|r| r);
            let reply = match res {
                Ok(()) => WakeOnLanResult {
                    request_id,
                    sent: true,
                    proxy_device_id: Some(local_id),
                    error: None,
                },
                Err(err) => WakeOnLanResult {
                    request_id,
                    sent: false,
                    proxy_device_id: Some(local_id),
                    error: Some(err),
                },
            };
            let _ = control.try_send(ControlMessage::WakeOnLanResult(Box::new(reply)));
        });
    }

    fn authorize_remote_input(&mut self, peer_id: &DeviceId, acquire: bool) -> bool {
        // Explicit remote-window / mobile control is decoupled from 2D physical layout overlap
        // (`layout.is_blocked`), which only gates physical edge crossing and slide seams.
        if !self.effective_peer_policy(peer_id).input_control {
            return false;
        }
        let now = Instant::now();
        if let Some(&until) = self.host_disconnect_cooldown.get(peer_id) {
            if now < until {
                return false;
            }
            self.host_disconnect_cooldown.remove(peer_id);
        }
        let new_label = self.peers.get(peer_id).map_or_else(
            || peer_id.to_string(),
            |p| p.session.remote_device().name.clone(),
        );
        if let Some(holder) = self.controlling_peer.clone() {
            if holder == *peer_id {
                self.controlling_last_input_at = Some(now);
                return true;
            }
            let lease_active = self.controlling_last_input_at.is_some_and(|t| {
                now.saturating_duration_since(t) < self.config.control_lease_idle_timeout
            });
            if self.config.device_mode == DeviceMode::Shared && lease_active {
                let should_notify = self.last_busy_sent_at.get(peer_id).is_none_or(|last| {
                    now.saturating_duration_since(*last) >= CONTROL_BUSY_THROTTLE
                });
                if should_notify {
                    self.last_busy_sent_at.insert(peer_id.clone(), now);
                    let holder_label = self
                        .controlling_peer_label
                        .clone()
                        .unwrap_or_else(|| holder.to_string());
                    let _ = self.enqueue_control(
                        peer_id,
                        ControlMessage::ControlBusy {
                            holder,
                            holder_label,
                        },
                    );
                }
                return false;
            }
            // Previous lease expired or device is in Personal mode: release synthetic keys cleanly,
            // force-revoke the preempted peer's active generation, suppress lock-on-disconnect
            // during same-Personal-Space handoffs, and send `ControlBusy` to the evicted peer so
            // its local capture / FastInputController releases immediately without ping-ponging.
            let handoff_to_same_space = self.is_same_personal_space_peer(&holder)
                && self.is_same_personal_space_peer(peer_id);
            if let Some(old_peer) = self.peers.get_mut(&holder) {
                old_peer.entry_warp.force_revoke();
            }
            self.release_control_lease_internal(false, false);
            if !self.is_peer_streaming_outgoing(&holder) {
                self.restore_display_profiles_for_peer(Some(&holder));
            }
            // Always release exclusive curtain ownership of the preempted peer; never trigger
            // `lock_on_disconnect` when handing off between peers in the same Personal Space.
            self.teardown_privacy_curtain_for_peer_ex(
                Some(&holder),
                !handoff_to_same_space,
                handoff_to_same_space,
            );
            if acquire {
                let _ = self.enqueue_control(
                    &holder,
                    ControlMessage::ControlBusy {
                        holder: peer_id.clone(),
                        holder_label: new_label.clone(),
                    },
                );
            }
        }

        if acquire {
            self.controlling_peer = Some(peer_id.clone());
            self.had_remote_control_peers.insert(peer_id.clone());
            self.controlling_peer_label = Some(new_label);
            self.controlling_lease_acquired_ms = now_epoch_ms();
            self.controlling_last_input_at = Some(now);
            self.broadcast_lease_state();
            self.sync_host_control_status();
        }
        true
    }

    fn peer_shares_active_circle(&self, peer_id: &DeviceId, circle_id: &str) -> bool {
        self.config.circle_ids.iter().any(|c| c == circle_id)
            && self.effective_peer_policy(peer_id).shares_circle(circle_id)
    }

    fn broadcast_table_control(&self, circle_id: &str, msg: &ControlMessage) {
        for peer_id in self.peers.keys() {
            if self.peer_shares_active_circle(peer_id, circle_id) {
                let _ = self.enqueue_control(peer_id, msg.clone());
            }
        }
    }

    fn set_drawer_inside(&mut self, inside: bool) {
        if self.drawer_inside != inside
            && let Some(edge) = self.config.table_drawer_edge
        {
            self.drawer_inside = inside;
            let _ = self
                .notify_tx
                .send(HubNotification::TableDrawerApproach { edge, inside });
        }
    }

    fn handle_drag_drawer_button(&mut self, button: MouseButton, state: ButtonState) {
        if button != MouseButton::Left {
            return;
        }
        self.drawer_gesture = DrawerGesture::default();
        match state {
            ButtonState::Down => {
                // Keep MouseButton::Down completely zero-IPC on macOS so Finder's drag start
                // is never disturbed; on Windows this snapshots press-origin window state.
                self.set_drawer_inside(false);
                self.local_left_down = true;
                self.drag_start_px = None;
                #[cfg(windows)]
                {
                    self.drag_monitors = None;
                }
                self.drag_confirmed_os_drag = false;
                self.pending_drag_probe = None;
                self.drag_retry_budget = MAX_DRAG_PROBE_RETRIES;
                if self.capture.supports_drag_pasteboard() && self.drag_baseline_token.is_none() {
                    // Pick up an already-confirmed cached baseline from an earlier async refresh
                    // without blocking on main-thread IPC.
                    self.drag_baseline_token = self.capture.drag_pasteboard_token();
                }
                self.drag_last_probe_at = self.drag_baseline_token.map(|_| Instant::now());
                self.capture.prepare_drag_probe();
            }
            ButtonState::Up => {
                let was_open = self.table_drawer_open;
                let had_drag_move = self.drag_start_px.is_some();
                let was_outbound = unbezel_platform::os_outbound_drag_active();
                if was_outbound {
                    unbezel_platform::clear_os_outbound_drag();
                }
                self.local_left_down = false;
                self.drag_start_px = None;
                self.drag_confirmed_os_drag = false;
                self.pending_drag_probe = None;
                self.drag_retry_budget = 0;
                self.finish_drawer_drag();
                if was_open || had_drag_move || was_outbound {
                    // Invalidate any stale cached baseline AFTER drag completes so a delayed async
                    // refresh from a short drag can never be reused as the next gesture's baseline.
                    self.capture.invalidate_drag_pasteboard_baseline();
                    self.drag_baseline_token = self.capture.drag_pasteboard_token();
                }
            }
        }
    }

    fn finish_drawer_drag(&mut self) {
        self.clear_drag_edge_approach();
        if std::mem::take(&mut self.table_drawer_open) {
            self.set_drawer_inside(false);
            if let Some(edge) = self.config.table_drawer_edge {
                let _ = self.notify_tx.send(HubNotification::TableDrawerRequested {
                    active: false,
                    edge,
                    placement: None,
                });
            }
        }
    }

    fn update_drag_edge_approach(&mut self, x_px: f32, y_px: f32, dx_px: f32, dy_px: f32) {
        let union_x = x_px + self.primary_offset.0;
        let union_y = y_px + self.primary_offset.1;
        let Some((target, edge, (start_ratio, end_ratio), target_asleep)) =
            self.engine
                .probe_local_drag_edge_target(union_x, union_y, dx_px, dy_px)
        else {
            self.clear_drag_edge_approach();
            return;
        };
        let monitor_index = self.local_monitor_index_at(union_x, union_y);
        if let Some((ref prev_target, prev_edge, prev_start, prev_end, prev_monitor)) =
            self.active_drag_edge_approach
            && (prev_target != &target
                || prev_edge != edge
                || (prev_start - start_ratio).abs() > f32::EPSILON
                || (prev_end - end_ratio).abs() > f32::EPSILON
                || prev_monitor != monitor_index)
        {
            self.clear_drag_edge_approach();
        }
        self.remember_edge(&target, union_x, union_y);
        self.active_drag_edge_approach =
            Some((target.clone(), edge, start_ratio, end_ratio, monitor_index));
        let device_name = self.peer_display_name(&target);
        let needs_connect = self.engine.is_peer_dormant(&target);
        let _ = self.notify_tx.send(HubNotification::EdgeApproach {
            device_id: target,
            device_name,
            edge,
            progress: 0.5,
            start_ratio,
            end_ratio,
            monitor_index,
            needs_connect,
            target_asleep,
            file_drag: true,
        });
    }

    fn clear_drag_edge_approach(&mut self) {
        if let Some((target, edge, start_ratio, end_ratio, monitor_index)) =
            self.active_drag_edge_approach.take()
        {
            let device_name = self.peer_display_name(&target);
            let needs_connect = self.engine.is_peer_dormant(&target);
            let target_asleep = self.engine.layout().is_asleep(&target);
            let _ = self.notify_tx.send(HubNotification::EdgeApproach {
                device_id: target,
                device_name,
                edge,
                progress: 0.0,
                start_ratio,
                end_ratio,
                monitor_index,
                needs_connect,
                target_asleep,
                file_drag: false,
            });
        }
    }

    fn handle_drag_drawer_move(&mut self, x_px: f32, y_px: f32, now_ms: u64, shift_pressed: bool) {
        let edge = self.config.table_drawer_edge;
        if edge.is_none() && !self.has_any_active_or_reachable_peer() {
            return;
        }
        if self.drawer_gesture.cancelled || self.drawer_gesture.invoked {
            return;
        }
        if unbezel_platform::os_outbound_drag_active() {
            // Unbezel itself initiated an outbound drag-out from the Coffee Table; never re-open
            // or hold the drawer open while the user is dropping files onto Desktop/Finder.
            if let Some(cur) = self.capture.drag_pasteboard_token() {
                self.drag_baseline_token = Some(cur);
            }
            return;
        }
        let scale = if cfg!(target_os = "macos") {
            1.0
        } else {
            self.drawer_screen.display.scale_factor.max(1.0)
        };
        // A key event reuses the last pointer sample. Probe immediately on that
        // transition, but keep pasteboard IPC throttled when Shift stays down.
        let shook = self.drawer_gesture.sample((x_px, y_px), scale, now_ms);
        let summon = shook || DrawerGesture::shift_only(self.local_modifier_mask);
        let (sx, sy) = *self.drag_start_px.get_or_insert((x_px, y_px));
        if !self.drag_confirmed_os_drag && !shook && (x_px - sx).hypot(y_px - sy) < 18.0 * scale {
            self.pending_drag_probe = None;
            self.drag_retry_budget = MAX_DRAG_PROBE_RETRIES;
            return;
        }

        let (x, y) = self.drawer_screen.local(x_px, y_px);
        let near_target = edge.is_some_and(|e| near_drawer(e, self.drawer_screen.display, x, y, true));
        let placement = if summon {
            Some(DrawerPlacement::Pointer((x_px / scale, y_px / scale)))
        } else {
            #[cfg(windows)]
            {
                edge.and_then(|e| self.top_drag_placement(e, x_px, y_px))
            }
            #[cfg(not(windows))]
            None
        };
        if !self.drag_confirmed_os_drag {
            if self.capture.supports_drag_pasteboard() {
                if !self.probe_mac_drag_pasteboard_move((x_px, y_px), shook, shift_pressed) {
                    return;
                }
            } else {
                // Only the actual Windows drop target receives the OLE data object.
                // Use the same scaled target as the drawer and require an active
                // external OLE/Shell drag so text selection and window moves never trigger.
                if edge.is_none() || (!near_target && placement.is_none()) {
                    self.pending_drag_probe = None;
                    self.drag_retry_budget = MAX_DRAG_PROBE_RETRIES;
                    return;
                }
                if shook || shift_pressed {
                    self.drag_retry_budget = MAX_DRAG_PROBE_RETRIES;
                }
                let now = Instant::now();
                if !shook
                    && !shift_pressed
                    && self.drag_last_probe_at.is_some_and(|at| {
                        now.saturating_duration_since(at) < DRAG_PROBE_THROTTLE
                    })
                {
                    self.schedule_drag_probe_retry((x_px, y_px), shook, now);
                    return;
                }
                self.drag_last_probe_at = Some(now);
                if !self.capture.external_drag_candidate() {
                    self.schedule_drag_probe_retry((x_px, y_px), shook, now);
                    return;
                }
                self.pending_drag_probe = None;
                self.drag_confirmed_os_drag = true;
            }
        }
        if let Some(drawer_edge) = edge {
            self.open_drawer_for_drag(drawer_edge, near_target, placement);
        }
    }

    fn probe_mac_drag_pasteboard_move(
        &mut self,
        point: (f32, f32),
        shook: bool,
        shift_pressed: bool,
    ) -> bool {
        // On macOS, `NSPasteboardNameDrag` lets us detect real file drags anywhere on screen.
        // Never fall back to Windows OLE heuristics when the baseline snapshot is pending;
        // fail closed and schedule bounded retries so a single qualifying move followed by a
        // stationary pointer still consumes the async main-thread refresh.
        if shook || shift_pressed {
            self.drag_retry_budget = MAX_DRAG_PROBE_RETRIES;
        }
        let now = Instant::now();
        let Some(base) = self.drag_baseline_token else {
            if let Some(tok) = self.capture.drag_pasteboard_token() {
                self.drag_baseline_token = Some(tok);
                self.pending_drag_probe = None;
            } else {
                self.schedule_drag_probe_retry(point, shook, now);
            }
            return false;
        };
        if !shook
            && !shift_pressed
            && self
                .drag_last_probe_at
                .is_some_and(|at| now.saturating_duration_since(at) < Duration::from_millis(50))
        {
            self.schedule_drag_probe_retry(point, shook, now);
            return false;
        }
        self.drag_last_probe_at = Some(now);
        let Some(cur) = self.capture.drag_pasteboard_token() else {
            self.schedule_drag_probe_retry(point, shook, now);
            return false;
        };
        if cur == base {
            self.schedule_drag_probe_retry(point, shook, now);
            return false;
        }
        if self.capture.drag_has_files() {
            self.pending_drag_probe = None;
            self.drag_confirmed_os_drag = true;
            true
        } else {
            // Non-file OS drag (e.g. selected text or browser tab): advance baseline so we do not
            // re-check or open the Coffee Table for this drag session.
            self.drag_baseline_token = Some(cur);
            self.pending_drag_probe = None;
            false
        }
    }

    fn open_drawer_for_drag(
        &mut self,
        edge: Edge,
        near_target: bool,
        placement: Option<DrawerPlacement>,
    ) {
        if !self.table_drawer_open || placement.is_some() {
            self.table_drawer_open = true;
            let _ = self.notify_tx.send(HubNotification::TableDrawerRequested {
                active: true,
                edge,
                placement,
            });
        }
        if placement.is_some() {
            self.drawer_gesture.invoked = true;
        } else {
            self.set_drawer_inside(near_target);
        }
    }

    fn schedule_drag_probe_retry(&mut self, point: (f32, f32), shook: bool, now: Instant) {
        if let Some(pending) = &mut self.pending_drag_probe {
            pending.point = point;
            pending.shook |= shook;
            if shook || (pending.deadline.is_none() && self.drag_retry_budget > 0) {
                pending.deadline = Some(now + DRAG_PROBE_RETRY_DELAY);
            }
        } else {
            let deadline = (self.drag_retry_budget > 0).then_some(now + DRAG_PROBE_RETRY_DELAY);
            self.pending_drag_probe = Some(PendingDragProbe {
                point,
                shook,
                deadline,
            });
        }
    }

    fn handle_pending_drag_probe(&mut self, from_timer: bool) {
        let Some(pending) = self.pending_drag_probe.take() else {
            return;
        };
        if !self.local_left_down
            || self.engine.focus().is_remote()
            || self.drawer_gesture.cancelled
            || self.drawer_gesture.invoked
            || self.drag_confirmed_os_drag
            || unbezel_platform::os_outbound_drag_active()
        {
            return;
        }
        let edge = self.config.table_drawer_edge;
        let (x_px, y_px) = pending.point;
        let scale = if cfg!(target_os = "macos") {
            1.0
        } else {
            self.drawer_screen.display.scale_factor.max(1.0)
        };
        let summon = pending.shook || DrawerGesture::shift_only(self.local_modifier_mask);
        let (x, y) = self.drawer_screen.local(x_px, y_px);
        let near_target =
            edge.is_some_and(|e| near_drawer(e, self.drawer_screen.display, x, y, true));
        let placement = if summon {
            Some(DrawerPlacement::Pointer((x_px / scale, y_px / scale)))
        } else {
            #[cfg(windows)]
            {
                edge.and_then(|e| self.top_drag_placement(e, x_px, y_px))
            }
            #[cfg(not(windows))]
            None
        };
        let now = Instant::now();
        if self.capture.supports_drag_pasteboard() {
            self.handle_mac_pending_drag_probe(
                pending,
                from_timer,
                edge,
                near_target,
                placement,
                now,
            );
            return;
        }
        let Some(edge) = edge else {
            return;
        };
        if !near_target && placement.is_none() {
            return;
        }
        self.drag_last_probe_at = Some(now);
        if !self.capture.external_drag_candidate() {
            let deadline = if from_timer {
                self.drag_retry_budget = self.drag_retry_budget.saturating_sub(1);
                (self.drag_retry_budget > 0).then_some(now + DRAG_PROBE_THROTTLE)
            } else {
                pending.deadline
            };
            // Keep tracking the stationary eligible point (with `deadline: None` once
            // retries finish) so a late `ExternalDragStarted` WinEvent can still wake it.
            self.pending_drag_probe = Some(PendingDragProbe {
                point: pending.point,
                shook: pending.shook,
                deadline,
            });
            return;
        }
        self.drag_confirmed_os_drag = true;
        self.open_drawer_for_drag(edge, near_target, placement);
    }

    fn handle_mac_pending_drag_probe(
        &mut self,
        pending: PendingDragProbe,
        from_timer: bool,
        edge: Option<Edge>,
        near_target: bool,
        placement: Option<DrawerPlacement>,
        now: Instant,
    ) {
        if edge.is_none() && !self.has_any_active_or_reachable_peer() {
            return;
        }
        self.drag_last_probe_at = Some(now);
        let reschedule = |this: &mut Self| {
            let deadline = if from_timer {
                this.drag_retry_budget = this.drag_retry_budget.saturating_sub(1);
                (this.drag_retry_budget > 0).then_some(now + DRAG_PROBE_THROTTLE)
            } else {
                pending.deadline
            };
            if deadline.is_some() {
                this.pending_drag_probe = Some(PendingDragProbe {
                    point: pending.point,
                    shook: pending.shook,
                    deadline,
                });
            }
        };
        let Some(base) = self.drag_baseline_token else {
            if let Some(tok) = self.capture.drag_pasteboard_token() {
                // Delayed baseline refresh arrived mid-gesture: record it and fail closed so a
                // prior drag can never authorize the current gesture.
                self.drag_baseline_token = Some(tok);
            } else {
                reschedule(self);
            }
            return;
        };
        let Some(cur) = self.capture.drag_pasteboard_token() else {
            reschedule(self);
            return;
        };
        if cur == base {
            reschedule(self);
            return;
        }
        if !self.capture.drag_has_files() {
            self.drag_baseline_token = Some(cur);
            return;
        }
        self.drag_confirmed_os_drag = true;
        if let Some(drawer_edge) = edge {
            self.open_drawer_for_drag(drawer_edge, near_target, placement);
        }
    }

    #[cfg(windows)]
    fn top_drag_placement(&mut self, edge: Edge, x: f32, y: f32) -> Option<DrawerPlacement> {
        if edge != Edge::Top {
            return None;
        }
        #[cfg(test)]
        if let Some(screens) = &self.test_drag_monitors {
            return screens.iter().enumerate().find_map(|(monitor, screen)| {
                let point = screen.local(x, y)?;
                let fraction = top_drop_fraction(screen.size, point, screen.scale)?;
                Some(DrawerPlacement::Top { monitor, fraction })
            });
        }
        let screens = self.drag_monitors.get_or_insert_with(unbezel_platform::win::drag_monitors);
        screens.iter().enumerate().find_map(|(monitor, screen)| {
            let point = screen.local(x, y)?;
            let fraction = top_drop_fraction(screen.size, point, screen.scale)?;
            Some(DrawerPlacement::Top { monitor, fraction })
        })
    }

    fn sync_tables_with_peer(&self, peer_id: &DeviceId) {
        let policy = self.effective_peer_policy(peer_id);
        if !policy.shared_table || policy.circle_ids.is_empty() {
            return;
        }
        if !self
            .peers
            .get(peer_id)
            .is_some_and(|p| p.session.is_protocol_v4())
        {
            let _ = self.enqueue_control(
                peer_id,
                ControlMessage::TableSyncRequest {
                    circle_id: table_metadata::PROBE.to_owned(),
                },
            );
        }
        let now = now_epoch_ms();
        for circle_id in &policy.circle_ids {
            if !self.config.circle_ids.iter().any(|c| c == circle_id) {
                continue;
            }
            let _ = self.enqueue_control(
                peer_id,
                ControlMessage::TableSyncRequest {
                    circle_id: circle_id.clone(),
                },
            );
            let items: Vec<SharedTableItem> = self
                .local_table_items
                .values()
                .filter(|e| e.item.circle_id == *circle_id && !e.item.is_expired(now))
                .map(|e| e.item.clone())
                .collect();
            if !items.is_empty() {
                let _ = self.enqueue_control(
                    peer_id,
                    ControlMessage::TableSyncSnapshot {
                        circle_id: circle_id.clone(),
                        items,
                    },
                );
            }
        }
    }

    async fn publish_table_files(
        &mut self,
        circle_id: String,
        paths: Vec<PathBuf>,
        note: Option<String>,
        ttl_ms: Option<u64>,
    ) -> Result<(SharedTableItem, Vec<PathBuf>), String> {
        if circle_id.trim().is_empty() {
            return Err("未指定目标共享圈".to_owned());
        }
        let (entries, staged) = collect_table_files(&paths).await?;
        if entries.is_empty() {
            return Err("未找到可放到共享茶几的文件".to_owned());
        }
        let total_bytes: u64 = entries.iter().map(|e| e.size_bytes).sum();
        let id = PayloadId(self.next_table_payload_id);
        self.next_table_payload_id = self.next_table_payload_id.saturating_add(1);
        let now = now_epoch_ms();
        let expires_at_ms = ttl_ms.map(|ttl| now.saturating_add(ttl));
        let clean_note = note
            .map(|n| n.trim().to_owned())
            .filter(|n| !n.is_empty());

        let item = SharedTableItem {
            id,
            circle_id: circle_id.clone(),
            source: self.local_device.id.clone(),
            source_fingerprint: self.config.local_fingerprint.clone(),
            owner_label: self.config.owner_label.clone(),
            note: clean_note,
            kind: SharedTableKind::Files { entries },
            total_bytes,
            created_at_ms: now,
            expires_at_ms,
        };

        if self.local_table_items.len() >= 64
            && let Some(oldest) = self.local_table_items.keys().min().copied()
        {
            self.local_table_items.remove(&oldest);
        }
        let resolved_paths = staged.iter().map(|(_, path)| path.clone()).collect();
        self.local_table_items.insert(
            id,
            StagedTableEntry {
                item: item.clone(),
                files: staged,
            },
        );

        self.broadcast_table_control(
            &circle_id,
            &ControlMessage::TableItemPublished(Box::new(item.clone())),
        );
        let _ = self
            .notify_tx
            .send(HubNotification::TableItemAdded(item.clone()));
        Ok((item, resolved_paths))
    }

    fn publish_table_text(
        &mut self,
        circle_id: &str,
        text: &str,
        note: Option<String>,
        ttl_ms: Option<u64>,
    ) -> Result<SharedTableItem, String> {
        if circle_id.trim().is_empty() {
            return Err("未指定目标共享圈".to_owned());
        }
        let trimmed = text.trim().to_owned();
        if trimmed.is_empty() {
            return Err("文本内容不能为空".to_owned());
        }
        let total_bytes = trimmed.len() as u64;
        let preview: String = trimmed.chars().take(120).collect();
        let id = PayloadId(self.next_table_payload_id);
        self.next_table_payload_id = self.next_table_payload_id.saturating_add(1);
        let now = now_epoch_ms();
        let expires_at_ms = ttl_ms.map(|ttl| now.saturating_add(ttl));
        let clean_note = note
            .map(|n| n.trim().to_owned())
            .filter(|n| !n.is_empty());

        let item = SharedTableItem {
            id,
            circle_id: circle_id.to_owned(),
            source: self.local_device.id.clone(),
            source_fingerprint: self.config.local_fingerprint.clone(),
            owner_label: self.config.owner_label.clone(),
            note: clean_note,
            kind: SharedTableKind::TextSnippet {
                text: trimmed,
                preview,
            },
            total_bytes,
            created_at_ms: now,
            expires_at_ms,
        };

        if self.local_table_items.len() >= 64
            && let Some(oldest) = self.local_table_items.keys().min().copied()
        {
            self.local_table_items.remove(&oldest);
        }
        self.local_table_items.insert(
            id,
            StagedTableEntry {
                item: item.clone(),
                files: Vec::new(),
            },
        );

        self.broadcast_table_control(
            circle_id,
            &ControlMessage::TableItemPublished(Box::new(item.clone())),
        );
        let _ = self
            .notify_tx
            .send(HubNotification::TableItemAdded(item.clone()));
        Ok(item)
    }

    fn serve_table_take(&mut self, peer_id: &DeviceId, circle_id: &str, payload_id: PayloadId) {
        if !self.peer_shares_active_circle(peer_id, circle_id) {
            return;
        }
        let Some(peer) = self.peers.get(peer_id) else {
            return;
        };
        let Some(entry) = self.local_table_items.get(&payload_id).cloned() else {
            return;
        };
        if entry.item.circle_id != circle_id || entry.item.is_expired(now_epoch_ms()) {
            return;
        }
        if entry.files.is_empty() {
            return;
        }
        let key = (peer_id.clone(), payload_id);
        {
            let mut active = self.active_shelf_sends.lock().expect("active shelf lock");
            if !active.insert(key.clone()) {
                return;
            }
        }
        let active_sends = Arc::clone(&self.active_shelf_sends);
        let session = peer.session.clone();
        let notify = self.notify_tx.clone();
        let bulk_tx_counter = self.flight.bulk_bytes_tx_counter();
        // Multi-copy semantics: do NOT remove `payload_id` from `local_table_items` so other
        // circle members can independently pull their own copies until removed or expired.
        tokio::spawn(async move {
            for (rel_path, src_path) in entry.files {
                let file_len = tokio::fs::metadata(&src_path).await.map_or(0, |m| m.len());
                if let Err(e) = session
                    .send_shelf_file_bulk(payload_id, rel_path, &src_path)
                    .await
                {
                    let _ = notify.send(HubNotification::Warning(format!(
                        "shared table file send failed: {e}"
                    )));
                } else {
                    bulk_tx_counter.fetch_add(file_len, Ordering::Relaxed);
                }
            }
            active_sends.lock().expect("active shelf lock").remove(&key);
        });
    }

    fn sweep_expired_table_items(&mut self) {
        self.prune_table_metadata();
        let now = now_epoch_ms();
        let expired_local: Vec<(String, PayloadId)> = self
            .local_table_items
            .iter()
            .filter_map(|(id, entry)| {
                entry
                    .item
                    .is_expired(now)
                    .then_some((entry.item.circle_id.clone(), *id))
            })
            .collect();
        for (circle_id, payload_id) in expired_local {
            self.local_table_items.remove(&payload_id);
            self.broadcast_table_control(
                &circle_id,
                &ControlMessage::TableItemRemoved {
                    circle_id: circle_id.clone(),
                    payload_id,
                },
            );
            let _ = self.notify_tx.send(HubNotification::TableItemRemoved {
                source: self.local_device.id.clone(),
                circle_id,
                payload_id,
            });
        }

        let expired_remote: Vec<(DeviceId, String, PayloadId)> = self
            .remote_table_items
            .iter()
            .filter_map(|((src, id), item)| {
                item.is_expired(now)
                    .then_some((src.clone(), item.circle_id.clone(), *id))
            })
            .collect();
        for (src, circle_id, payload_id) in expired_remote {
            self.remote_table_items.remove(&(src.clone(), payload_id));
            let _ = self.notify_tx.send(HubNotification::TableItemRemoved {
                source: src,
                circle_id,
                payload_id,
            });
        }
    }

    fn sync_slide_stacks_notification(&mut self) {
        if self
            .engine
            .slide_stacks_equal(&self.last_published_slide_stacks)
        {
            return;
        }
        let current = self.engine.slide_stacks();
        self.last_published_slide_stacks = current.clone();
        let _ = self
            .notify_tx
            .send(HubNotification::SlideStacksUpdated { stacks: current });
    }

    fn dispatch_engine(&mut self, input: EngineInput) {
        self.engine.handle_into(input, &mut self.effects_buf);
        self.sync_slide_stacks_notification();
        let emitted: Vec<EngineEffect> = std::mem::take(&mut self.effects_buf);
        for effect in emitted {
            self.execute_effect(effect);
        }
    }

    /// Coalesces a remote-window click's `(FocusEnter?, PointerWarp?, MouseButton)` into one
    /// atomic Lane-0 `ControlMessage::MouseButtonAt` when the peer supports it, preventing a
    /// subsequent Lane-1 `PointerWarp` datagram from displacing the click target coordinates.
    fn dispatch_remote_window_mouse_button_at(
        &mut self,
        target: &DeviceId,
        x_px: f32,
        y_px: f32,
        button: MouseButton,
        state: ButtonState,
    ) {
        let fallback_coords = self.engine.clamp_remote_coords(target, x_px, y_px);
        self.engine.handle_into(
            EngineInput::RemoteWindowMouseButton {
                target: target.clone(),
                x_px,
                y_px,
                button,
                state,
            },
            &mut self.effects_buf,
        );
        let emitted: Vec<EngineEffect> = std::mem::take(&mut self.effects_buf);
        let mut click_coords: Option<(f32, f32, u64)> = None;
        for effect in emitted {
            match effect {
                EngineEffect::SendControl {
                    target: ref eff_target,
                    message:
                        ControlMessage::FocusEnter {
                            target: ref enter_target,
                            entry_x_px,
                            entry_y_px,
                            generation,
                        },
                } if eff_target == target && enter_target == target => {
                    click_coords = Some((entry_x_px, entry_y_px, generation));
                }
                EngineEffect::SendDatagram {
                    target: ref eff_target,
                    frame: DatagramFrame::PointerWarp { .. },
                } if eff_target == target && click_coords.is_some() => {}
                EngineEffect::SendControl {
                    target: ref eff_target,
                    message: ControlMessage::MouseButton { button, state },
                } if eff_target == target => {
                    let coords = click_coords.or_else(|| {
                        fallback_coords.map(|(cx, cy)| (cx, cy, self.engine.focus().generation))
                    });
                    let message = match coords {
                        Some((cx, cy, generation)) => ControlMessage::MouseButtonAt {
                            button,
                            state,
                            x_px: cx,
                            y_px: cy,
                            generation,
                        },
                        None => ControlMessage::MouseButton { button, state },
                    };
                    self.execute_effect(EngineEffect::SendControl {
                        target: target.clone(),
                        message,
                    });
                }
                other => self.execute_effect(other),
            }
        }
    }

    #[allow(clippy::too_many_lines)]
    fn execute_effect(&mut self, effect: EngineEffect) {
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
                let _ = self.capture.release_and_warp(
                    warp_x_px - self.primary_offset.0, warp_y_px - self.primary_offset.1,
                );
            }
            EngineEffect::SendDatagram { target, frame } => {
                if let Some(peer) = self.peers.get(&target) {
                    // Only send companion Lane-1 PointerWarp to peers that advertised
                    // generation-aware deduplication; legacy v3 receivers use FocusEnter alone.
                    if let DatagramFrame::PointerWarp { seq, x_px, y_px } = frame
                        && !peer.supports_gen_entry_warp
                    {
                        if self.engine.remote_window_target() == Some(&target) {
                            let _ = self.enqueue_control(
                                &target,
                                ControlMessage::FocusEnter {
                                    target: target.clone(),
                                    entry_x_px: x_px,
                                    entry_y_px: y_px,
                                    generation: u64::from(seq),
                                },
                            );
                        }
                        return;
                    }
                }
                if let Some(peer) = self.peers.get_mut(&target) {
                    let is_pointer = matches!(
                        frame,
                        DatagramFrame::PointerDelta { .. } | DatagramFrame::PointerWarp { .. }
                    );
                    if peer.session.send_datagram(&frame).is_ok() {
                        peer.note_exchange();
                        self.flight.inc_datagrams_tx();
                        if is_pointer {
                            let now = Instant::now();
                            let tx_gap_us = peer.last_pointer_tx_at.map_or(0, |prev| {
                                u64::try_from(now.saturating_duration_since(prev).as_micros())
                                    .unwrap_or(u64::MAX)
                            });
                            peer.last_pointer_tx_at = Some(now);
                            self.flight.inc_pointer_tx();
                            if self
                                .usp_streams
                                .diag()
                                .trace()
                                .should_record_pointer(tx_gap_us)
                            {
                                self.usp_streams.diag().trace().record_fast(
                                    TraceEventKind::InputPointerTx,
                                    0,
                                    Some(target.as_str()),
                                    0,
                                    0,
                                    false,
                                    0,
                                    0,
                                    tx_gap_us,
                                    peer.session.rtt().as_micros() as u64,
                                    None,
                                );
                            }
                        }
                    } else {
                        self.flight.inc_datagrams_tx_error();
                    }
                }
            }
            EngineEffect::SendControl { target, message } => {
                self.before_drag_release(&target, &message);
                if let ControlMessage::WakeDisplay(ref req) = message
                    && !self
                        .peers
                        .get(&target)
                        .is_some_and(|p| p.supports_workspace_v1)
                {
                    let _ = self.notify_tx.send(HubNotification::WakeDisplayResult {
                        device_id: target,
                        result: WakeDisplayResult {
                            request_id: req.request_id,
                            awake: false,
                            screen_locked: false,
                            error: Some(
                                "platform_unsupported: 对端版本过旧，不支持远程唤醒屏幕"
                                    .to_owned(),
                            ),
                        },
                    });
                    return;
                }
                let _ = self.enqueue_control(&target, message);
            }
            EngineEffect::BroadcastControl { message } => match message {
                ControlMessage::ClipboardOffer(offer) => {
                    // Gate 1 (Send): never broadcast local clipboard on a Shared device or to
                    // isolated / manual-only peers; track exact recipient allowlist per offer_id.
                    if self.config.device_mode == DeviceMode::Shared {
                        return;
                    }
                    let eligible: Vec<DeviceId> = self
                        .peers
                        .keys()
                        .filter(|id| {
                            let peer = &self.peers[*id];
                            (peer.session.personal_link().is_none()
                                || peer.conn_gen <= self.clipboard_sampled_through)
                                && self.effective_peer_policy(id).allows_clipboard_auto_sync()
                        })
                        .cloned()
                        .collect();
                    if self.clipboard_offer_recipients.len() >= 32
                        && let Some(oldest) = self.clipboard_offer_recipients.keys().min().copied()
                    {
                        self.clipboard_offer_recipients.remove(&oldest);
                    }
                    let recipient_set: HashSet<DeviceId> = eligible.iter().cloned().collect();
                    self.clipboard_offer_recipients
                        .insert(offer.id, recipient_set);
                    {
                        let mut guard = self
                            .clipboard_guard
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        guard.active_local_offer = Some(offer.id);
                        guard.digest = None;
                    }
                    let wire = ControlMessage::ClipboardOffer(offer);
                    for peer_id in eligible {
                        let _ = self.enqueue_control(&peer_id, wire.clone());
                    }
                }
                other => {
                    self.broadcast_control(&other);
                }
            },
            EngineEffect::FocusChanged(state) => {
                self.drag_focus_changed(&state.active_device);
                if state.is_remote() {
                    self.set_drawer_inside(false);
                    self.clear_transient_slide_override();
                }
                if state.is_remote() && self.local_left_down {
                    self.finish_drawer_drag();
                    self.local_left_down = false;
                    self.drag_start_px = None;
                    self.drag_confirmed_os_drag = false;
                    self.pending_drag_probe = None;
                    self.drag_retry_budget = 0;
                    self.drawer_gesture = DrawerGesture::default();
                }
                let (cx, cy) = self.engine.cursor_px();
                let detail = format!(
                    "reason={:?} gen={} pos=({cx:.0},{cy:.0})",
                    state.reason, state.generation
                );
                self.flight.record_event(
                    self.now_ms(),
                    FlightEventKind::FocusChanged,
                    Some(state.active_device.as_str()),
                    detail.clone(),
                );
                self.log_store.record(
                    "info",
                    "focus",
                    format!("active={} {detail}", state.active_device),
                );
                let _ = self.notify_tx.send(HubNotification::FocusChanged(state));
            }
            EngineEffect::EdgeApproach {
                target,
                edge,
                progress,
                start_ratio,
                end_ratio,
                monitor_index,
            } => {
                let is_connected = self.peers.contains_key(&target);
                let device_name = self.peer_display_name(&target);
                let needs_connect = self.engine.is_peer_dormant(&target);
                let target_asleep = self.engine.layout().is_asleep(&target);
                let now_inst = Instant::now();
                let hub_ms = self.now_ms();
                if progress > 0.0 {
                    let already_active = self
                        .edge_approach_active
                        .get_mut(&monitor_index)
                        .is_some_and(|(active_id, active_edge, _, max_p)| {
                            if *active_id == target && *active_edge == edge {
                                if progress > *max_p {
                                    *max_p = progress;
                                }
                                true
                            } else {
                                false
                            }
                        });
                    if !already_active {
                        const EDGE_BURST_WINDOW: Duration = Duration::from_secs(5);
                        let (attempts, burst_ms) = match self.edge_approach_burst.get_mut(&monitor_index) {
                            Some((prev_id, first_at, cnt, last_started, last_at))
                                if *prev_id == target
                                    && now_inst.saturating_duration_since(*last_at) <= EDGE_BURST_WINDOW =>
                            {
                                *cnt = cnt.saturating_add(1);
                                *last_started = now_inst;
                                *last_at = now_inst;
                                (
                                    *cnt,
                                    u64::try_from(first_at.elapsed().as_millis()).unwrap_or(u64::MAX),
                                )
                            }
                            _ => {
                                self.edge_approach_burst.insert(
                                    monitor_index,
                                    (target.clone(), now_inst, 1, now_inst, now_inst),
                                );
                                (1, 0)
                            }
                        };
                        self.edge_approach_active
                            .insert(monitor_index, (target.clone(), edge, now_inst, progress));
                        self.flight.inc_edge_approach_start();
                        let skew_str = self
                            .last_pointer_clock_skew_ms
                            .map_or_else(|| "na".to_owned(), |s| format!("{s:+}ms"));
                        let msg = format!(
                            "edge approach start mon={monitor_index} peer={target} edge={edge:?} progress={progress:.2} attempt={attempts} burst_ms={burst_ms} needs_connect={needs_connect} asleep={target_asleep} skew={skew_str}"
                        );
                        self.log_store.record("perf", "edge", msg.clone());
                        self.usp_streams.diag().trace().record_fast(
                            TraceEventKind::EdgeApproach,
                            0,
                            Some(target.as_str()),
                            0,
                            0,
                            false,
                            0,
                            0,
                            0,
                            0,
                            Some(msg),
                        );
                    }
                } else {
                    let diag = self.engine.take_last_edge_approach_clear();
                    let active = self.edge_approach_active.remove(&monitor_index);
                    let attempts = if let Some((prev_id, _, cnt, _, last_at)) =
                        self.edge_approach_burst.get_mut(&monitor_index)
                        && *prev_id == target
                    {
                        *last_at = now_inst;
                        *cnt
                    } else {
                        1
                    };
                    let is_interruption = match diag {
                        Some(d) => d.reason.is_interruption(),
                        None => {
                            active.is_some()
                                && self.engine.focus().active_device != target
                                && !self.is_peer_in_active_slide(&target)
                        }
                    };
                    if is_interruption {
                        let dwell_ms = active.as_ref().map_or(0, |(_, _, started, _)| {
                            u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX)
                        });
                        let msg = if let Some(d) = diag {
                            let skew_ms = if d.input_now_ms > 0 && !d.from_tick {
                                i64::try_from(d.input_now_ms)
                                    .ok()
                                    .and_then(|p| i64::try_from(hub_ms).ok().map(|h| p.saturating_sub(h)))
                            } else {
                                self.last_pointer_clock_skew_ms
                            };
                            let skew_str =
                                skew_ms.map_or_else(|| "na".to_owned(), |s| format!("{s:+}ms"));
                            let engine_dwell = d.push_started_ms.map_or_else(
                                || "na".to_owned(),
                                |s| format!("{}ms", d.input_now_ms.saturating_sub(s)),
                            );
                            format!(
                                "edge approach reset mon={monitor_index} peer={target} edge={edge:?} reason={} progress={:.2}->0 dwell={dwell_ms}ms(eng={engine_dwell}) acc={:.1}mm pos=({:.1},{:.1}) delta=({:.1},{:.1}) dist={:.1}px tick={} skew={skew_str} attempt={attempts}",
                                d.reason.as_str(),
                                d.prev_progress,
                                d.push_accumulated_mm,
                                d.x_px,
                                d.y_px,
                                d.dx_px,
                                d.dy_px,
                                d.edge_dist_px,
                                d.from_tick,
                            )
                        } else {
                            let prev_p = active.map_or(0.0, |(_, _, _, p)| p);
                            format!(
                                "edge approach reset mon={monitor_index} peer={target} edge={edge:?} reason=unknown progress={prev_p:.2}->0 dwell={dwell_ms}ms attempt={attempts}"
                            )
                        };
                        self.log_store.record("perf", "edge", msg.clone());
                        self.flight
                            .record_edge_approach_reset(hub_ms, target.as_str(), msg.clone());
                        self.usp_streams.diag().trace().record_fast(
                            TraceEventKind::EdgeApproach,
                            0,
                            Some(target.as_str()),
                            0,
                            0,
                            false,
                            dwell_ms.saturating_mul(1_000),
                            0,
                            0,
                            0,
                            Some(msg.clone()),
                        );
                        if attempts >= 3 {
                            let _ = self.usp_streams.diag().trace().trigger_anomaly(
                                "edge_approach_bounce",
                                msg,
                                false,
                            );
                        }
                    }
                }
                if progress >= 0.25 && is_connected && !target_asleep {
                    self.usp_prewarm_retreat_deadlines.remove(&target);
                    let (cx, cy) = self.engine.cursor_px();
                    let frac = self
                        .local_cursor_edge_anchor_frac(monitor_index, edge, cx, cy)
                        .unwrap_or(0.5);
                    let entry_display_index = self.engine.layout().select_entry_monitor_index_from(
                        &self.local_device.id,
                        &target,
                        edge,
                        (cx, cy),
                        frac,
                    );
                    self.maybe_prewarm_usp_stream(&target, true, entry_display_index);
                } else if progress == 0.0
                    && self.engine.focus().active_device != target
                    && !self.is_peer_in_active_slide(&target)
                {
                    let prewarm_sid = self
                        .usp_prewarm_sessions
                        .get(&target)
                        .copied()
                        .or_else(|| {
                            self.usp_prewarm_pending_nonces
                                .contains_key(&target)
                                .then_some(0_u64)
                        });
                    if let Some(prewarm_sid) = prewarm_sid {
                        let already_armed = self
                            .usp_prewarm_retreat_deadlines
                            .get(&target)
                            .is_some_and(|&(sid, _)| sid == prewarm_sid);
                        if !already_armed {
                            self.usp_prewarm_retreat_deadlines.insert(
                                target.clone(),
                                (prewarm_sid, Instant::now() + USP_PREWARM_RETREAT_GRACE),
                            );
                        }
                    }
                }
                let _ = self.notify_tx.send(HubNotification::EdgeApproach {
                    device_id: target,
                    device_name,
                    edge,
                    progress,
                    start_ratio,
                    end_ratio,
                    monitor_index,
                    needs_connect,
                    target_asleep,
                    file_drag: self.drag_confirmed_os_drag,
                });
            }
            EngineEffect::SlideFocusEntered {
                target,
                edge,
                travel_edge,
                entry_display_index,
                has_chained_parent,
                monitor_index,
                return_edge_occupied,
                needs_connect,
            } => {
                let _ = self.engine.take_last_edge_approach_clear();
                let active_approach = self.edge_approach_active.remove(&monitor_index);
                let (attempts, burst_ms, last_dwell_ms) =
                    match self.edge_approach_burst.remove(&monitor_index) {
                        Some((id, first_at, cnt, last_started, _)) if id == target => (
                            cnt,
                            u64::try_from(first_at.elapsed().as_millis()).unwrap_or(u64::MAX),
                            u64::try_from(last_started.elapsed().as_millis()).unwrap_or(u64::MAX),
                        ),
                        _ => (
                            1,
                            0,
                            active_approach.map_or(0, |(_, _, started, _)| {
                                u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX)
                            }),
                        ),
                    };
                let skew_str = self
                    .last_pointer_clock_skew_ms
                    .map_or_else(|| "na".to_owned(), |s| format!("{s:+}ms"));
                let enter_msg = format!(
                    "edge slide enter mon={monitor_index} peer={target} edge={edge:?} attempts={attempts} last_dwell={last_dwell_ms}ms burst_ms={burst_ms} needs_connect={needs_connect} skew={skew_str}"
                );
                self.log_store.record("perf", "edge", enter_msg.clone());
                if attempts > 1 {
                    self.flight.record_event(
                        self.now_ms(),
                        FlightEventKind::EdgeApproach,
                        Some(target.as_str()),
                        enter_msg.clone(),
                    );
                }
                self.usp_streams.diag().trace().record_fast(
                    TraceEventKind::EdgeApproach,
                    0,
                    Some(target.as_str()),
                    0,
                    0,
                    false,
                    burst_ms.saturating_mul(1_000),
                    last_dwell_ms.saturating_mul(1_000),
                    0,
                    0,
                    Some(enter_msg),
                );
                self.clear_transient_slide_override();
                self.usp_prewarm_retreat_deadlines.remove(&target);
                let had_speculative_prewarm = self.usp_prewarm_sessions.remove(&target).is_some()
                    || self.usp_prewarm_pending_nonces.remove(&target).is_some();
                self.usp_streams.cancel_viewer_keep_warm_for_peer(&target);
                let reserved_prewarm_req = if needs_connect {
                    self.pending_dormant_slide_display
                        .insert(target.clone(), entry_display_index);
                    None
                } else {
                    if self.peers.get(&target).is_some_and(|p| p.heartbeat.negotiated) {
                        let now_ms = self.now_ms();
                        let _ = self.enqueue_control(
                            &target,
                            ControlMessage::Heartbeat { sent_at_ms: now_ms },
                        );
                    }
                    // If a speculative prewarm was started earlier but has NOT yet delivered frame
                    // 0 (e.g. accepted while sender DXGI stalled with `speculative_prewarm = true`
                    // and no wake recovery, or offer still in flight), replace it on deliberate
                    // entry with a non-speculative offer so the sender wakes and arms
                    // `FirstFrameWakeRecovery`. Already-streaming prewarms are reused with 0ms lag.
                    let replace_unconfirmed_prewarm = had_speculative_prewarm
                        && !self.usp_streams.active_viewer_has_received_frame(&target);
                    // Reserve & publish `(request_id, entry_display_index)` BEFORE emitting
                    // `SlideFocusEntered` so concurrent UI processing binds to the exact new ID
                    // (never a stale prior entry), then start/fail the stream strictly AFTER so
                    // any synchronous `UspStreamStopped` arrives after the viewport attaches.
                    self.reserve_usp_prewarm_request(
                        &target,
                        false,
                        entry_display_index,
                        replace_unconfirmed_prewarm,
                    )
                };
                let (wx, wy) = self.engine.cursor_px();
                let cursor_anchor_frac =
                    self.local_cursor_edge_anchor_frac(monitor_index, travel_edge, wx, wy);
                let device_name = self.peer_display_name(&target);
                self.last_local_cursor_px = Some((wx, wy));
                self.warp_desktop(wx, wy);
                let _ = self.notify_tx.send(HubNotification::SlideFocusEntered {
                    device_id: target.clone(),
                    device_name,
                    edge,
                    travel_edge,
                    entry_display_index,
                    has_chained_parent,
                    monitor_index,
                    return_edge_occupied,
                    cursor_anchor_frac,
                    needs_connect,
                });
                if let Some(prewarm_req_id) = reserved_prewarm_req {
                    self.start_reserved_usp_prewarm_stream(
                        &target,
                        false,
                        entry_display_index,
                        prewarm_req_id,
                    );
                }
            }
            EngineEffect::SlideFocusExited {
                target,
                edge,
                monitor_index,
                warp_px,
            } => {
                if !self.is_peer_in_active_slide(&target) {
                    self.pending_dormant_slide_display.remove(&target);
                }
                if let Some((wx, wy)) = warp_px {
                    self.last_local_cursor_px = Some((wx, wy));
                    self.warp_desktop(wx, wy);
                }
                let _ = self.notify_tx.send(HubNotification::SlideFocusExited {
                    device_id: target,
                    edge,
                    monitor_index,
                });
            }
            EngineEffect::SlideReturnStripOffered {
                target,
                source_monitor_index,
                exit_monitor_index,
                exit_edge,
                anchor_frac,
            } => {
                let device_name = self.peer_display_name(&target);
                let _ = self
                    .notify_tx
                    .send(HubNotification::SlideReturnStripOffered {
                        device_id: target,
                        device_name,
                        source_monitor_index,
                        exit_monitor_index,
                        exit_edge,
                        anchor_frac,
                    });
            }
            EngineEffect::ViewModeHandoff { target, from, to } => {
                self.record_view_mode_handoff(target, from, to);
            }
            EngineEffect::RequestDisplayWake {
                target,
                request_id,
                slide_in,
                needs_connect,
            } => {
                let now = Instant::now();
                if needs_connect {
                    self.pending_wakes.insert(
                        target.clone(),
                        workspace::PendingWakeRequest {
                            request_id,
                            slide_in,
                            sent: false,
                            deadline: now + workspace::DORMANT_WAKE_CONNECT_TIMEOUT,
                        },
                    );
                } else if self
                    .peers
                    .get(&target)
                    .is_some_and(|p| p.supports_workspace_v1)
                {
                    self.pending_wakes.insert(
                        target.clone(),
                        workspace::PendingWakeRequest {
                            request_id,
                            slide_in,
                            sent: true,
                            deadline: now + workspace::WAKE_DISPLAY_REPLY_TIMEOUT,
                        },
                    );
                }
                let _ = self.notify_tx.send(HubNotification::WakeDisplayRequested {
                    device_id: target,
                    request_id,
                    slide_in,
                    needs_connect,
                });
            }
            EngineEffect::FetchClipboardPayload {
                from,
                offer_id,
                mime_type,
                ..
            } => {
                let _ = self.enqueue_control(
                    &from,
                    ControlMessage::ClipboardFetchRequest {
                        offer_id,
                        mime_type,
                    },
                );
            }
            EngineEffect::ShelfUpdated { count } => {
                let edge = if count > 0 {
                    Some(self.config.default_edge)
                } else {
                    None
                };
                let _ = self.edge_catcher.set_active_edge(edge, count);
            }
            EngineEffect::DiagnosticWarning(msg) => {
                self.flight.record_event(
                    self.now_ms(),
                    FlightEventKind::Warning,
                    None,
                    msg.clone(),
                );
                self.log_store.record("warn", "hub", msg.clone());
                let _ = self.notify_tx.send(HubNotification::Warning(msg));
            }
        }
    }

    fn is_peer_in_active_slide(&self, peer_id: &DeviceId) -> bool {
        self.engine.monitor_hosting_slide_peer(peer_id).is_some()
    }

    #[cfg(test)]
    fn local_monitor_index(&self) -> usize {
        let (x, y) = self
            .last_local_cursor_px
            .unwrap_or_else(|| self.engine.cursor_px());
        self.local_monitor_index_at(x, y)
    }

    fn local_monitor_index_at(&self, x: f32, y: f32) -> usize {
        let Some(placed) = self.engine.layout().get(&self.local_device.id) else {
            return 0;
        };
        if !x.is_finite() || !y.is_finite() {
            return 0;
        }
        placed.monitor_index_at(x, y)
    }

    fn local_cursor_edge_anchor_frac(
        &self,
        monitor_index: usize,
        edge: Edge,
        wx: f32,
        wy: f32,
    ) -> Option<f32> {
        let placed = self.engine.layout().get(&self.local_device.id)?;
        let (mx, my, mw, mh) = placed
            .monitors()
            .get(monitor_index)
            .or_else(|| placed.monitors().first())
            .map_or_else(
                || {
                    let d = placed.info.display;
                    (0.0, 0.0, d.pixel_width as f32, d.pixel_height as f32)
                },
                |m| (m.x as f32, m.y as f32, m.width as f32, m.height as f32),
            );
        if mw <= 1.0 || mh <= 1.0 {
            return None;
        }
        let frac = match edge {
            Edge::Left | Edge::Right => (wy - my) / mh,
            Edge::Top | Edge::Bottom => (wx - mx) / mw,
        };
        frac.is_finite().then(|| frac.clamp(0.0, 1.0))
    }

    fn next_prewarm_retreat_deadline(&self) -> Option<Instant> {
        self.usp_prewarm_retreat_deadlines
            .values()
            .map(|&(_, deadline)| deadline)
            .min()
    }

    fn flush_prewarm_retreat_deadlines(&mut self) {
        let now = Instant::now();
        let expired: Vec<DeviceId> = self
            .usp_prewarm_retreat_deadlines
            .iter()
            .filter(|&(_, &(_, deadline))| deadline <= now)
            .map(|(peer_id, _)| peer_id.clone())
            .collect();
        for target in expired {
            let Some((sid, _)) = self.usp_prewarm_retreat_deadlines.remove(&target) else {
                continue;
            };
            if self.engine.focus().active_device == target || self.is_peer_in_active_slide(&target)
            {
                continue;
            }
            if let Some(pending_nonce) = self.usp_prewarm_pending_nonces.remove(&target)
                && self
                    .in_flight_relayed_offers
                    .get(&target)
                    .is_some_and(|pending| pending.nonce == pending_nonce)
            {
                self.in_flight_relayed_offers.remove(&target);
            }
            if sid == 0 {
                continue;
            }
            if self.usp_prewarm_sessions.get(&target).copied() != Some(sid) {
                continue;
            }
            self.usp_prewarm_sessions.remove(&target);
            self.clear_usp_viewer_matching(Some(&target), Some(sid));
            for (peer_id, stopped_sid) in self
                .usp_streams
                .stop_viewer_stream(Some(sid), "edge approach retreated")
            {
                let _ = self.enqueue_control(
                    &peer_id,
                    ControlMessage::StreamStop {
                        session_id: stopped_sid,
                        reason: Some("edge approach retreated".to_owned()),
                    },
                );
            }
        }
    }

    fn flush_expired_keep_warms(&mut self) {
        let expired = self.usp_streams.sweep_expired_keep_warms(Instant::now());
        for (peer_id, sid) in expired {
            self.clear_usp_viewer_matching(Some(&peer_id), Some(sid));
            let _ = self.enqueue_control(
                &peer_id,
                ControlMessage::StreamStop {
                    session_id: sid,
                    reason: Some("keep-warm idle expired".to_owned()),
                },
            );
        }
    }

    // Relay setup precedes session allocation, so stop_all_for_peer cannot
    // notify this viewer. Invalidate its nonce before asking the UI to reoffer.
    fn interrupt_relay_viewer_setup(&mut self, peer_id: &DeviceId, reason: &str) {
        let Some(pending) = self.in_flight_relayed_offers.remove(peer_id) else {
            return;
        };
        if self.usp_prewarm_pending_nonces.remove(peer_id) == Some(pending.nonce) {
            return;
        }
        let _ = self.notify_tx.send(HubNotification::UspStreamStopped {
            request_id: pending.request_id,
            session_id: 0,
            target: Some(peer_id.clone()),
            reason: format!("peer disconnected: {reason}"),
            is_error: true,
        });
    }

    fn clear_usp_viewer_for_peer(&mut self, peer_id: &DeviceId) {
        self.active_usp_viewers.remove(peer_id);
        self.usp_prewarm_sessions.remove(peer_id);
        self.usp_prewarm_retreat_deadlines.remove(peer_id);
        self.in_flight_relayed_offers.remove(peer_id);
        self.usp_prewarm_pending_nonces.remove(peer_id);
    }

    fn clear_usp_viewer_matching(&mut self, peer_id: Option<&DeviceId>, session_id: Option<u64>) {
        self.active_usp_viewers.retain(|id, entry| {
            !(peer_id.is_none_or(|p| p == id) && session_id.is_none_or(|s| s == entry.session_id))
        });
        self.usp_prewarm_sessions.retain(|id, sid| {
            !(peer_id.is_none_or(|p| p == id) && session_id.is_none_or(|s| s == *sid))
        });
        self.usp_prewarm_retreat_deadlines.retain(|id, (sid, _)| {
            !(peer_id.is_none_or(|p| p == id) && session_id.is_none_or(|s| s == *sid))
        });
    }

    fn warp_local_slide_monitor_cursor(
        &mut self,
        monitor_index: usize,
        entry_edge: Edge,
        cursor_frac: f32,
    ) {
        let Some(local) = self.engine.layout().get(&self.local_device.id) else {
            return;
        };
        let display = local.info.display;
        let monitors = local.monitors();
        let resolved_idx = if monitor_index < monitors.len() {
            monitor_index
        } else {
            0
        };
        let (mx, my, mw, mh) = monitors.get(resolved_idx).map_or(
            (0.0, 0.0, display.pixel_width as f32, display.pixel_height as f32),
            |m| (m.x as f32, m.y as f32, m.width as f32, m.height as f32),
        );
        if mw <= 1.0 || mh <= 1.0 {
            return;
        }
        let frac = if cursor_frac.is_finite() {
            cursor_frac.clamp(0.0, 1.0)
        } else {
            0.5
        };
        // Widen inset when `entry_edge` borders an adjacent local OS monitor so wrapping across
        // an internal remote monitor seam does not immediately slip onto the neighboring OS display.
        let base_inset = if !monitors.is_empty()
            && matches!(
                unbezel_core::classify_monitor_edge(monitors, resolved_idx, entry_edge, frac),
                unbezel_core::MonitorEdgeKind::OsInternal { .. }
            ) {
            56.0_f32
        } else {
            16.0_f32
        };
        let inset = base_inset.min(mw * 0.25).min(mh * 0.25);
        let max_x = (mx + mw - 1.0).max(mx);
        let max_y = (my + mh - 1.0).max(my);
        let desired_x = (mx + frac * (mw - 1.0)).clamp(mx + inset, (max_x - inset).max(mx));
        let desired_y = (my + frac * (mh - 1.0)).clamp(my + inset, (max_y - inset).max(my));
        let (wx, wy) = match entry_edge {
            Edge::Left => ((mx + inset).min(max_x), desired_y),
            Edge::Right => ((max_x - inset).max(mx), desired_y),
            Edge::Top => (desired_x, (my + inset).min(max_y)),
            Edge::Bottom => (desired_x, (max_y - inset).max(my)),
        };
        self.last_local_cursor_px = Some((wx, wy));
        self.warp_desktop(wx, wy);
    }

    fn reserve_usp_prewarm_request(
        &self,
        target: &DeviceId,
        is_prewarm: bool,
        display_index: u32,
        replace_unconfirmed_prewarm: bool,
    ) -> Option<u64> {
        if !replace_unconfirmed_prewarm {
            let in_flight_matches = self
                .in_flight_relayed_offers
                .get(target)
                .map(|pending| pending.display_index == display_index)
                .or_else(|| {
                    self.pending_usp_cap_starts
                        .get(target)
                        .map(|pending| pending.request.display_index == display_index)
                });
            match in_flight_matches {
                Some(true) => return None,
                Some(false) => {
                    // A competing pending offer for a different display is already in flight (e.g.
                    // rapid 0 -> 1 -> 0 across a relay). Do NOT early-return onto an older
                    // established session whose request ID was already superseded; fall through so
                    // `handle_start_usp_stream` cancels the pending offer and publishes a fresh
                    // monotonic `(request_id, display_index)`.
                }
                None => {
                    if self
                        .active_usp_viewers
                        .get(target)
                        .is_some_and(|e| e.display_index == display_index)
                    {
                        return None;
                    }
                }
            }
        }
        let peer = self.peers.get(target)?;
        if !peer.supports_usp_stream && is_prewarm {
            return None;
        }
        Some(allocate_and_record_usp_prewarm_request(
            target.as_str(),
            display_index,
        ))
    }

    fn start_reserved_usp_prewarm_stream(
        &mut self,
        target: &DeviceId,
        is_prewarm: bool,
        display_index: u32,
        prewarm_request_id: u64,
    ) {
        let Some(peer) = self.peers.get(target) else {
            return;
        };
        if !peer.supports_usp_stream
            && (peer.session.is_protocol_v4()
                || peer.connected_at.elapsed() >= USP_CAP_PROBE_WAIT_TIMEOUT)
        {
            let _ = self.notify_tx.send(HubNotification::UspStreamStopped {
                request_id: prewarm_request_id,
                session_id: 0,
                target: Some(target.clone()),
                reason: format!(
                    "platform_unsupported: peer `{target}` does not support USP live streaming"
                ),
                is_error: true,
            });
            return;
        }
        let is_phone = matches!(
            peer.session.remote_device().platform,
            unbezel_proto::Platform::Android | unbezel_proto::Platform::Ios
        );
        let is_relayed = peer.session.via_relay();
        let (reply_tx, _reply_rx) = oneshot::channel();
        let req = UspStreamRequest {
            request_id: prewarm_request_id,
            display_index,
            max_width: if is_phone {
                PHONE_DRAWER_DEFAULT_MAX_LONG_EDGE
            } else if is_relayed {
                WAN_RELAY_DEFAULT_MAX_WIDTH
            } else {
                UspStreamRequest::default().max_width
            },
            ..UspStreamRequest::default()
        };
        self.handle_start_usp_stream_inner(Some(target.clone()), req, is_prewarm, reply_tx);
        if is_prewarm {
            if let Some(entry) = self.active_usp_viewers.get(target) {
                self.usp_prewarm_sessions
                    .insert(target.clone(), entry.session_id);
            }
            if let Some(pending) = self.in_flight_relayed_offers.get(target) {
                self.usp_prewarm_pending_nonces
                    .insert(target.clone(), pending.nonce);
            }
        }
    }

    fn maybe_prewarm_usp_stream(
        &mut self,
        target: &DeviceId,
        is_prewarm: bool,
        display_index: u32,
    ) {
        if let Some(prewarm_request_id) =
            self.reserve_usp_prewarm_request(target, is_prewarm, display_index, false)
        {
            self.start_reserved_usp_prewarm_stream(
                target,
                is_prewarm,
                display_index,
                prewarm_request_id,
            );
        }
    }

    fn next_pending_usp_cap_start_deadline(&self) -> Option<Instant> {
        self.pending_usp_cap_starts
            .values()
            .map(|p| p.deadline)
            .min()
    }

    fn flush_pending_usp_cap_starts(&mut self) {
        let now = Instant::now();
        let due_peers: Vec<DeviceId> = self
            .pending_usp_cap_starts
            .iter()
            .filter(|&(_, p)| now >= p.deadline)
            .map(|(peer_id, _)| peer_id.clone())
            .collect();
        for peer_id in due_peers {
            let Some(pending) = self.pending_usp_cap_starts.remove(&peer_id) else {
                continue;
            };
            if self
                .peers
                .get(&pending.peer_id)
                .is_some_and(|p| p.conn_gen == pending.conn_gen && p.supports_usp_stream)
            {
                self.handle_start_usp_stream(Some(pending.peer_id), pending.request, pending.reply);
                continue;
            }
            let err = if self.peers.contains_key(&pending.peer_id) {
                format!(
                    "platform_unsupported: peer `{}` does not support USP live streaming",
                    pending.peer_id
                )
            } else {
                format!("peer `{}` is not connected", pending.peer_id)
            };
            let _ = self.notify_tx.send(HubNotification::UspStreamStopped {
                request_id: pending.request.request_id,
                session_id: 0,
                target: Some(pending.peer_id),
                reason: err.clone(),
                is_error: true,
            });
            let _ = pending.reply.send(Err(err));
        }
    }

    fn fail_pending_usp_cap_start_for_peer(&mut self, peer_id: &DeviceId, reason: &str) {
        if let Some(pending) = self.pending_usp_cap_starts.remove(peer_id) {
            let err = format!("peer `{peer_id}` disconnected: {reason}");
            let _ = self.notify_tx.send(HubNotification::UspStreamStopped {
                request_id: pending.request.request_id,
                session_id: 0,
                target: Some(pending.peer_id),
                reason: err.clone(),
                is_error: true,
            });
            let _ = pending.reply.send(Err(err));
        }
    }

    fn drive_ubr3_media_circuit_renewals(&mut self, now: Instant) {
        if self.active_ubr3_media_leases.is_empty() {
            return;
        }
        let live_sessions: HashSet<u64> = self
            .usp_streams
            .diag()
            .snapshot_streams()
            .into_iter()
            .map(|s| s.session_id)
            .collect();
        self.active_ubr3_media_leases.retain(|sid, lease| {
            let peer_live = self.peers.contains_key(&lease.peer_id);
            let grace = now.saturating_duration_since(lease.installed_at) < Duration::from_secs(10);
            peer_live && (live_sessions.contains(sid) || grace)
        });
        let mut to_renew: Vec<(u64, u64, u32, RelayControlEndpoint)> = Vec::new();
        for (&session_id, lease) in &mut self.active_ubr3_media_leases {
            if lease.renew_in_flight || lease.server_lacks_renew {
                continue;
            }
            let remaining = lease.expires_at.saturating_duration_since(now);
            let lead = if lease.is_viewer {
                Duration::from_secs(u64::from(lease.ttl_secs / 4).clamp(30, 900))
            } else {
                Duration::from_secs(u64::from(lease.ttl_secs / 8).clamp(15, 450))
            };
            let cooled_down = lease
                .last_renew_attempt
                .is_none_or(|prev| now.saturating_duration_since(prev) >= Duration::from_secs(60));
            if remaining <= lead && cooled_down {
                lease.renew_in_flight = true;
                lease.last_renew_attempt = Some(now);
                to_renew.push((
                    session_id,
                    lease.circuit_id,
                    lease.ttl_secs.max(3600),
                    lease.endpoint.clone(),
                ));
            }
        }
        for (session_id, circuit_id, ttl_secs, endpoint) in to_renew {
            let wire_tx = self.wire_tx.clone();
            tokio::spawn(async move {
                let result =
                    unbezel_transport::renew_relay_circuit(&endpoint, circuit_id, Some(ttl_secs))
                        .await
                        .map_err(|_| ());
                let _ = wire_tx.send(PeerWireEvent::Ubr3MediaCircuitRenewed {
                    session_id,
                    circuit_id,
                    result,
                });
            });
        }
    }

    fn shutdown_all_peers(&mut self) {
        for peer_id in self.path_upgrades.keys().cloned().collect::<Vec<_>>() {
            self.end_path_upgrade(&peer_id, "hub shut down");
        }
        self.active_usp_viewers.clear();
        self.active_ubr3_media_leases.clear();
        self.in_flight_relayed_offers.clear();
        self.usp_prewarm_pending_nonces.clear();
        self.usp_prewarm_sessions.clear();
        self.usp_prewarm_retreat_deadlines.clear();
        for (_, pending) in self.pending_usp_cap_starts.drain() {
            let _ = pending.reply.send(Err("hub shut down".to_owned()));
        }
        self.active_drag_edge_approach = None;
        self.usp_streams.shutdown_all();
        self.restore_display_profiles_for_peer(None);
        self.teardown_privacy_curtain_on_shutdown();
        self.pending_wakes.clear();
        self.pending_dormant_slide_display.clear();
        self.remote_privacy_states.clear();
        self.had_remote_control_peers.clear();
        self.locally_escaped_peers.clear();
        for (_, entry) in self.pending_captures.drain() {
            let _ = entry.reply.send(Err("hub shut down".to_owned()));
        }
        for (_, entry) in self.pending_actions.drain() {
            let _ = entry.reply.send(Err("hub shut down".to_owned()));
        }
        for (_, entry) in self.pending_ui_trees.drain() {
            let _ = entry.reply.send(Err("hub shut down".to_owned()));
        }
        for (_, entry) in self.pending_states.drain() {
            let _ = entry.reply.send(Err("hub shut down".to_owned()));
        }
        for (_, entry) in self.pending_tasks.drain() {
            let _ = entry.reply.send(Err("hub shut down".to_owned()));
        }
        for (_, entry) in self.pending_caps.drain() {
            let _ = entry.reply.send(Err("hub shut down".to_owned()));
        }
        for (_, entry) in self.pending_cmds.drain() {
            let _ = entry.reply.send(Err("hub shut down".to_owned()));
        }
        for (_, entry) in self.pending_file_prepares.drain() {
            let _ = entry.reply.send(Err("hub shut down".to_owned()));
        }
        for (_, entry) in self.pending_file_pushes.drain() {
            let _ = entry.reply.send(Err("hub shut down".to_owned()));
        }
        for (_, entry) in self.pending_file_pulls.drain() {
            let _ = entry.reply.send(Err("hub shut down".to_owned()));
        }
        for (_, entry) in self.pending_diagnostics.drain() {
            let _ = entry.reply.send(Err("hub shut down".to_owned()));
        }
        for (_, (_, tx)) in self.pending_inline_acks.drain() {
            let _ = tx.send(false);
        }
        for (_, (_, tx)) in self.pending_legacy_otp_acks.drain() {
            let _ = tx.send(false);
        }
        for (_, entry) in self.pending_clipboard_pulls.drain() {
            let _ = entry.reply.send(Err("hub shut down".to_owned()));
        }
        self.pending_clipboard_fetches.clear();
        self.pending_inline_clipboard = None;
        for (_, entry) in self.peers.drain() {
            entry.abort_all();
            entry.session.close("hub shutdown");
        }
        self.controlling_peer = None;
        self.agent_lease_until = None;
        let _ = self.injector.release_all();
        let _ = self.capture.set_capture_locked(false);
    }

    fn now_ms(&self) -> u64 {
        self.origin.elapsed().as_millis() as u64
    }
}

fn fail_peer_rpc_map<T>(
    map: &mut HashMap<u64, PendingPeerRpc<T>>,
    peer_id: &DeviceId,
    err_msg: &str,
) {
    let ids: Vec<u64> = map
        .iter()
        .filter_map(|(k, entry)| (entry.peer_id == *peer_id).then_some(*k))
        .collect();
    for id in ids {
        if let Some(entry) = map.remove(&id) {
            let _ = entry.reply.send(Err(err_msg.to_owned()));
        }
    }
}

fn sweep_expired_rpc_map<T>(
    map: &mut HashMap<u64, PendingPeerRpc<T>>,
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

fn preferred_auto_clipboard_mime(platform: Platform, mime_types: &[String]) -> Option<&str> {
    if mime_types.iter().any(|m| m == "text/plain") {
        return Some("text/plain");
    }
    if !matches!(platform, Platform::Android | Platform::Ios)
        && mime_types.iter().any(|m| m == "image/png")
    {
        return Some("image/png");
    }
    None
}

fn now_epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

/// Builds a [`RemoteDiagnosticsResponse`] strictly bounded to [`MAX_DIAG_RESPONSE_BYTES`] on the
/// postcard control wire so oversized diagnostic/log payloads can never exceed the 1 MiB control
/// frame cap or disconnect a healthy peer.
fn build_bounded_diagnostics_response(
    request_id: u64,
    mut snap: DiagnosticsSnapshot,
    logs: &[UnbezelLogEntry],
) -> RemoteDiagnosticsResponse {
    let fits = |resp: &RemoteDiagnosticsResponse| -> bool {
        unbezel_proto::encode_frame(&ControlMessage::DiagnosticsResponse(Box::new(resp.clone())))
            .is_ok_and(|bytes| bytes.len() <= MAX_DIAG_RESPONSE_BYTES)
    };

    let diag_json = serde_json::to_string(&snap).ok();
    let candidate = RemoteDiagnosticsResponse {
        request_id,
        ok: true,
        denial_reason: None,
        error: None,
        diagnostics_json: diag_json.clone(),
        logs: logs.to_vec(),
    };
    if fits(&candidate) {
        return candidate;
    }

    // Binary-search the largest newest-tail slice of `logs` that keeps the full frame <= budget.
    if !logs.is_empty() {
        let mut lo = 0usize;
        let mut hi = logs.len();
        let mut best_tail: Vec<UnbezelLogEntry> = Vec::new();
        while lo <= hi {
            let keep = lo + (hi - lo) / 2;
            let start = logs.len() - keep;
            let trial = RemoteDiagnosticsResponse {
                request_id,
                ok: true,
                denial_reason: None,
                error: None,
                diagnostics_json: diag_json.clone(),
                logs: logs[start..].to_vec(),
            };
            if fits(&trial) {
                best_tail = trial.logs;
                if keep == logs.len() {
                    break;
                }
                lo = keep + 1;
            } else if keep == 0 {
                break;
            } else {
                hi = keep - 1;
            }
        }
        let trimmed = RemoteDiagnosticsResponse {
            request_id,
            ok: true,
            denial_reason: None,
            error: None,
            diagnostics_json: diag_json,
            logs: best_tail,
        };
        if fits(&trimmed) {
            return trimmed;
        }
    }

    // Even with zero logs, trim oldest `recent_events` if the snapshot itself exceeded the budget.
    while !snap.recent_events.is_empty() {
        let drop_n = (snap.recent_events.len() / 2).max(1);
        snap.recent_events.drain(..drop_n);
        let trial = RemoteDiagnosticsResponse {
            request_id,
            ok: true,
            denial_reason: None,
            error: None,
            diagnostics_json: serde_json::to_string(&snap).ok(),
            logs: Vec::new(),
        };
        if fits(&trial) {
            return trial;
        }
    }

    RemoteDiagnosticsResponse {
        request_id,
        ok: true,
        denial_reason: None,
        error: Some("diagnostics payload exceeded wire budget and was truncated".to_owned()),
        diagnostics_json: None,
        logs: Vec::new(),
    }
}

fn sanitize_table_component(raw: &str) -> String {
    let cleaned: String = raw
        .chars()
        .map(|c| match c {
            '/' | '\\' | '\0' => '_',
            other => other,
        })
        .collect();
    if cleaned.is_empty() || cleaned == "." || cleaned == ".." {
        "file.bin".to_owned()
    } else {
        cleaned
    }
}

pub(crate) async fn collect_table_files(paths: &[PathBuf]) -> Result<FileBatch, String> {
    collect_transfer_files(paths, false).await
}

async fn collect_transfer_files(paths: &[PathBuf], directories: bool) -> Result<FileBatch, String> {
    let mut entries = Vec::new();
    let mut staged = Vec::new();
    let mut stack: Vec<(PathBuf, String, usize)> = Vec::new();
    let mut seen = HashSet::new();
    let mut budget = 900_000usize;

    for path in paths.iter().rev() {
        let base_name = path
            .file_name()
            .and_then(|s| s.to_str())
            .map(sanitize_table_component)
            .ok_or("无法传输磁盘根目录或无效文件名")?;
        stack.push((path.clone(), base_name, 0));
    }

    while let Some((curr_path, rel_path, depth)) = stack.pop() {
        if seen.len() >= MAX_TABLE_FILES {
            return Err(format!("单次传输不能超过 {MAX_TABLE_FILES} 项"));
        }
        let meta = tokio::fs::symlink_metadata(&curr_path)
            .await
            .map_err(|e| e.to_string())?;
        unbezel_transport::sanitize_relative_path(&rel_path).map_err(|e| e.to_string())?;
        budget = budget
            .checked_sub(rel_path.len() + 24)
            .ok_or("文件列表过长，请分批发送")?;
        if !seen.insert(rel_path.to_lowercase()) {
            return Err("存在同名项目，请分批发送".into());
        }
        #[cfg(windows)]
        if std::os::windows::fs::MetadataExt::file_attributes(&meta) & 0x400 != 0 {
            continue;
        }
        if meta.file_type().is_symlink() {
            continue;
        }
        if meta.is_file() {
            entries.push(FileEntry {
                relative_path: rel_path.clone(),
                size_bytes: meta.len(),
                is_dir: false,
            });
            staged.push((rel_path, curr_path));
        } else if meta.is_dir() {
            if depth >= MAX_TABLE_DEPTH {
                return Err("文件夹层级过深".into());
            }
            if directories {
                entries.push(FileEntry {
                    relative_path: rel_path.clone(),
                    size_bytes: 0,
                    is_dir: true,
                });
            }
            let mut rd = tokio::fs::read_dir(&curr_path)
                .await
                .map_err(|e| e.to_string())?;
            let mut children = Vec::new();
            while let Some(entry) = rd.next_entry().await.map_err(|e| e.to_string())? {
                if seen.len() + stack.len() + children.len() >= MAX_TABLE_FILES {
                    return Err(format!("单次传输不能超过 {MAX_TABLE_FILES} 项"));
                }
                let child_path = entry.path();
                let child_name = entry
                    .file_name()
                    .to_str()
                    .map_or_else(|| "item".to_owned(), sanitize_table_component);
                children.push((child_path, format!("{rel_path}/{child_name}")));
            }
            children.sort_by(|a, b| b.1.cmp(&a.1));
            for (child_path, child_rel) in children {
                stack.push((child_path, child_rel, depth + 1));
            }
        }
    }

    if entries.is_empty() {
        return Err("未找到可传输的文件".into());
    }
    entries
        .iter()
        .try_fold(0u64, |n, e| n.checked_add(e.size_bytes))
        .ok_or("文件总大小超出范围")?;
    Ok((entries, staged))
}

#[allow(clippy::too_many_arguments)]
fn spawn_peer_readers(
    peer_id: DeviceId,
    conn_gen: u64,
    session: PeerSession,
    inbox_dir: Arc<OrderedMutex<PathBuf>>,
    table_drops: TableDrops,
    quic_media_inbox: PeerQuicMediaInbox,
    bulk_bytes_rx: Arc<AtomicU64>,
    wire_tx: mpsc::UnboundedSender<PeerWireEvent>,
) -> [JoinHandle<()>; 3] {
    let dg_session = session.clone();
    let dg_id = peer_id.clone();
    let dg_tx = wire_tx.clone();
    let dg_task = tokio::spawn(async move {
        loop {
            match dg_session.recv_raw_datagram().await {
                Ok(raw) => {
                    // USP v1 datagrams start with upper nibble `USP_VERSION` (1), strictly
                    // disjoint from postcard `DatagramFrame` discriminants (`0..=4`).
                    if raw.len() >= USP_HEADER_LEN && (raw[0] >> 4) == USP_VERSION {
                        quic_media_inbox.push(raw);
                        continue;
                    }
                    let Ok(frame) = unbezel_transport::framing::decode_datagram_bytes(&raw) else {
                        continue;
                    };
                    if dg_tx
                        .send(PeerWireEvent::Datagram {
                            peer_id: dg_id.clone(),
                            conn_gen,
                            frame,
                        })
                        .is_err()
                    {
                        break;
                    }
                }
                Err(e) => {
                    quic_media_inbox.close_permanently();
                    let _ = dg_tx.send(PeerWireEvent::Disconnected {
                        peer_id: dg_id,
                        conn_gen,
                        reason: format!("datagram channel closed: {e}"),
                    });
                    break;
                }
            }
        }
    });

    let ctrl_session = session.clone();
    let ctrl_id = peer_id.clone();
    let ctrl_tx = wire_tx.clone();
    let ctrl_task = tokio::spawn(async move {
        loop {
            match ctrl_session.recv_control().await {
                Ok(Some(msg)) => {
                    if ctrl_tx
                        .send(PeerWireEvent::Control {
                            peer_id: ctrl_id.clone(),
                            conn_gen,
                            msg,
                        })
                        .is_err()
                    {
                        break;
                    }
                }
                Ok(None) => {
                    let _ = ctrl_tx.send(PeerWireEvent::Disconnected {
                        peer_id: ctrl_id,
                        conn_gen,
                        reason: "peer closed control stream".to_owned(),
                    });
                    break;
                }
                Err(e) => {
                    let _ = ctrl_tx.send(PeerWireEvent::Disconnected {
                        peer_id: ctrl_id,
                        conn_gen,
                        reason: format!("control stream error: {e}"),
                    });
                    break;
                }
            }
        }
    });

    let bulk_task = spawn_peer_bulk_reader(
        peer_id,
        conn_gen,
        session,
        inbox_dir,
        table_drops,
        bulk_bytes_rx,
        wire_tx,
    );

    [dg_task, ctrl_task, bulk_task]
}

#[allow(clippy::too_many_lines)]
fn spawn_peer_bulk_reader(
    peer_id: DeviceId,
    conn_gen: u64,
    session: PeerSession,
    inbox_dir: Arc<OrderedMutex<PathBuf>>,
    table_drops: TableDrops,
    bulk_bytes_rx: Arc<AtomicU64>,
    wire_tx: mpsc::UnboundedSender<PeerWireEvent>,
) -> JoinHandle<()> {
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
                    let dir = inbox_dir
                        .lock()
                        .map_or_else(|e| e.into_inner().clone(), |g| g.clone());
                    let tx = wire_tx.clone();
                    let pid = peer_id.clone();
                    let drops = table_drops.clone();
                    let bulk_rx = Arc::clone(&bulk_bytes_rx);
                    in_flight.spawn(async move {
                        let _permit = permit;
                        let mut staged = None;
                        let mut meter = None;
                        let mut shelf_payload_id: Option<PayloadId> = None;
                        let mut progress_task: Option<JoinHandle<()>> = None;
                        let (stop, stopped) = tokio::sync::oneshot::channel();
                        let receive = stream.receive_with_shelf_dir(&dir, |id, name| {
                            meter = drops.meter(id);
                            if let Some(meter) = &meter {
                                meter.started.get_or_init(Instant::now);
                            }
                            let route = if id.is_clipboard_files() {
                                drops.route_reader(id, name, Some(stop))?
                            } else {
                                drops.route(id, name)?
                            };
                            staged = route.map(|dir| (id, dir));
                            if staged.is_none() && id.is_private_files() {
                                return Err(unbezel_transport::TransportError::Handshake(
                                    "expired private file request".into(),
                                ));
                            }
                            let received_counter = if let Some(m) = &meter {
                                Some(m.bytes.clone())
                            } else if staged.is_none() {
                                shelf_payload_id = Some(id);
                                let counter = Arc::new(AtomicU64::new(0));
                                let watch_counter = Arc::clone(&counter);
                                let watch_tx = tx.clone();
                                let watch_pid = pid.clone();
                                progress_task = Some(tokio::spawn(async move {
                                    let mut last = 0u64;
                                    let mut interval =
                                        tokio::time::interval(Duration::from_secs(2));
                                    interval.tick().await;
                                    loop {
                                        interval.tick().await;
                                        let cur = watch_counter.load(Ordering::Relaxed);
                                        if cur > last {
                                            last = cur;
                                            let _ = watch_tx.send(PeerWireEvent::ShelfProgress {
                                                peer_id: watch_pid.clone(),
                                                conn_gen,
                                                payload_id: id,
                                                bytes: cur,
                                            });
                                        }
                                    }
                                }));
                                Some(counter)
                            } else {
                                None
                            };
                            Ok(unbezel_transport::bulk::ShelfDestination {
                                directory: staged.as_ref().map(|(_, temp)| temp.path().to_owned()),
                                received: received_counter,
                            })
                        });
                        // Dropping the receive future also stops the underlying bulk stream.
                        let result = tokio::select! {
                            result = receive => result,
                            Ok(()) = stopped => return,
                        };
                        if let Some(task) = progress_task {
                            task.abort();
                        }
                        if let Some(meter) = meter {
                            if result.is_ok() {
                                if let Some(start) = meter.started.get() {
                                    meter.elapsed_micros.fetch_max(
                                        start.elapsed().as_micros() as u64,
                                        Ordering::Relaxed,
                                    );
                                }
                                meter.completed.fetch_add(1, Ordering::Release);
                            } else {
                                meter.failed.store(true, Ordering::Release);
                            }
                        }
                        if let Some((id, temp)) = staged {
                            if let Ok(ref payload) = result {
                                let received_bytes = match payload {
                                    ReceivedBulkPayload::ShelfFile {
                                        bytes_transferred, ..
                                    }
                                    | ReceivedBulkPayload::DirectFile {
                                        bytes_transferred, ..
                                    } => *bytes_transferred,
                                    ReceivedBulkPayload::Clipboard { bytes, .. }
                                    | ReceivedBulkPayload::Screenshot { bytes, .. } => {
                                        bytes.len() as u64
                                    }
                                };
                                bulk_rx.fetch_add(received_bytes, Ordering::Relaxed);
                            }
                            drops.finish(id, temp, &result);
                            return;
                        }
                        match result {
                            Ok(payload) => {
                                let _ = tx.send(PeerWireEvent::Bulk {
                                    peer_id: pid,
                                    conn_gen,
                                    payload,
                                });
                            }
                            Err(e) if e.is_connection_closed() => {}
                            Err(e) => {
                                let _ = tx.send(PeerWireEvent::BulkError {
                                    peer_id: pid,
                                    conn_gen,
                                    shelf_payload_id,
                                    error: e.to_string(),
                                });
                            }
                        }
                    });
                }
                Err(e) if e.is_connection_closed() => break,
                Err(e) => {
                    drop(permit);
                    if wire_tx
                        .send(PeerWireEvent::BulkError {
                            peer_id: peer_id.clone(),
                            conn_gen,
                            shelf_payload_id: None,
                            error: e.to_string(),
                        })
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
    use unbezel_proto::{DeviceCapabilities, DeviceRole, DisplaySpec, Platform};
    use unbezel_transport::{NodeIdentity, QuicConfig, QuicNode, TrustStore};

    use super::*;
    use crate::split_platform_bundle;

    #[tokio::test]
    async fn remote_upgrade_close_without_replacement_expires_only_its_own_generation() {
        for reason in SUPERSEDED {
            superseded_close_waits_for_its_replacement(reason).await;
        }
    }

    async fn superseded_close_waits_for_its_replacement(close: &str) {
        let local = make_device("viewer", Platform::Windows, 640, 360, 14.0);
        let peer = make_device("sender", Platform::MacOs, 640, 360, 14.0);
        let a = bind_test_node(&local);
        let b = bind_test_node(&peer);
        let (incoming, remote) = tokio::join!(a.accept(), b.connect(a.local_addr().unwrap()));
        let (_mock, bundle) = MockPlatform::create();
        let (services, _rx) = split_platform_bundle(bundle).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let cfg = HubConfig::new(Edge::Right, dir.path().to_owned());
        let (mut hub, _client, _cmd, mut wire, mut notify) =
            DeskHubRuntime::build(local, services, cfg).unwrap();
        hub.add_peer(incoming.unwrap().unwrap(), Some(Edge::Right), None);
        let id = peer.id;
        let conn_gen = hub.peers[&id].conn_gen;
        hub.in_flight_relayed_offers.insert(
            id.clone(),
            PendingRelayViewer {
                nonce: 1,
                display_index: 0,
                request_id: 27,
            },
        );
        remote.unwrap().close(close);
        tokio::time::timeout(Duration::from_secs(4), async {
            while !hub.peers[&id].session.remote_closed_with(close.as_bytes()) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        hub.handle_wire_event(PeerWireEvent::Disconnected {
            peer_id: id.clone(),
            conn_gen,
            reason: "control stream closed".into(),
        })
        .await;
        hub.handle_wire_event(PeerWireEvent::UpgradeExpired {
            peer_id: id.clone(),
            conn_gen: conn_gen.wrapping_sub(1),
            reason: "stale".into(),
        })
        .await;
        assert!(hub.in_flight_relayed_offers.contains_key(&id));
        let timeout = tokio::time::timeout(Duration::from_secs(4), async {
            while let Some(event) = wire.recv().await {
                if matches!(event, PeerWireEvent::UpgradeExpired { .. }) {
                    return event;
                }
            }
            panic!("missing upgrade timeout");
        })
        .await
        .unwrap();
        hub.handle_wire_event(timeout).await;
        assert!(!hub.peers.contains_key(&id));
        let mut stops = 0;
        while let Ok(event) = notify.try_recv() {
            if let HubNotification::UspStreamStopped {
                request_id: 27,
                reason,
                ..
            } = event
            {
                assert_ne!(reason, USP_PATH_UPGRADED);
                stops += 1;
            }
        }
        assert_eq!(stops, 1);
    }

    #[tokio::test]
    async fn upgrade_during_relay_setup_notifies_once_and_ignores_late_completion() {
        let device = make_device("viewer", Platform::Windows, 640, 360, 14.0);
        let (_mock, bundle) = MockPlatform::create();
        let (services, _rx) = split_platform_bundle(bundle).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let cfg = HubConfig::new(Edge::Right, dir.path().to_owned());
        let (mut hub, _client, _cmd, _wire, mut notify) =
            DeskHubRuntime::build(device, services, cfg).unwrap();
        let peer = DeviceId::new("sender");
        let first = PendingRelayViewer {
            nonce: 1,
            display_index: 1,
            request_id: 42,
        };
        hub.in_flight_relayed_offers.insert(peer.clone(), first);
        hub.interrupt_relay_viewer_setup(&peer, "upgraded connection path");
        assert!(
            matches!(notify.try_recv(), Ok(HubNotification::UspStreamStopped {
            request_id: 42, session_id: 0, target: Some(id), reason, is_error: true,
        }) if id == peer && reason == USP_PATH_UPGRADED)
        );
        let current = PendingRelayViewer {
            nonce: 2,
            request_id: 43,
            ..first
        };
        hub.in_flight_relayed_offers.insert(peer.clone(), current);
        let (reply, rx) = oneshot::channel();
        hub.finish_relayed_viewer_offer(
            first.nonce,
            peer.clone(),
            1,
            UspStreamRequest::default(),
            false,
            reply,
            None,
            None,
            None,
        );
        assert!(rx.await.unwrap().is_err());
        assert_eq!(hub.in_flight_relayed_offers.get(&peer), Some(&current));
        hub.clear_usp_viewer_for_peer(&peer);
        hub.interrupt_relay_viewer_setup(&peer, "upgraded connection path");
        hub.in_flight_relayed_offers.insert(peer.clone(), first);
        hub.usp_prewarm_pending_nonces
            .insert(peer.clone(), first.nonce);
        hub.interrupt_relay_viewer_setup(&peer, "upgraded connection path");
        assert!(notify.try_recv().is_err());
    }

    #[tokio::test]
    async fn path_upgrade_notifies_pending_usp_cap_start_with_usp_path_upgraded() {
        for reason in SUPERSEDED {
            pending_stream_start_is_told_to_open_again(reason).await;
        }
    }

    async fn pending_stream_start_is_told_to_open_again(close: &str) {
        let local = make_device("viewer", Platform::Windows, 640, 360, 14.0);
        let peer = make_device("sender", Platform::MacOs, 640, 360, 14.0);
        let a = bind_test_node(&local);
        let b = bind_test_node(&peer);
        let (incoming, _remote) = tokio::join!(a.accept(), b.connect(a.local_addr().unwrap()));
        let (_mock, bundle) = MockPlatform::create();
        let (services, _rx) = split_platform_bundle(bundle).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let cfg = HubConfig::new(Edge::Right, dir.path().to_owned());
        let (mut hub, _client, _cmd, _wire, mut notify) =
            DeskHubRuntime::build(local, services, cfg).unwrap();
        hub.add_peer(incoming.unwrap().unwrap(), Some(Edge::Right), None);
        let peer_id = peer.id;
        let conn_gen = hub.peers[&peer_id].conn_gen;
        let (reply, mut rx) = oneshot::channel();
        hub.pending_usp_cap_starts.insert(
            peer_id.clone(),
            PendingUspCapStart {
                peer_id: peer_id.clone(),
                conn_gen,
                request: UspStreamRequest {
                    request_id: 77,
                    ..UspStreamRequest::default()
                },
                reply,
                deadline: Instant::now() + Duration::from_secs(5),
            },
        );
        hub.replace_existing_peer(&peer_id, 1000, close, close == REPLACED_CLOSE);
        assert!(hub.pending_usp_cap_starts.is_empty());
        assert_eq!(rx.try_recv().unwrap(), Err(USP_PATH_UPGRADED.to_owned()));
        let mut saw_upgrade = false;
        while let Ok(note) = notify.try_recv() {
            if let HubNotification::UspStreamStopped {
                request_id: 77,
                session_id: 0,
                target: Some(ref id),
                ref reason,
                is_error: true,
            } = note
                && id == &peer_id
                && reason == USP_PATH_UPGRADED
            {
                saw_upgrade = true;
            }
        }
        assert!(
            saw_upgrade,
            "path upgrade during pending_usp_cap_starts must emit USP_PATH_UPGRADED"
        );
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn mouse_button_at_lands_at_click_coords_even_when_newer_pointer_warp_overtakes_lane0() {
        let dev_a = make_device("win-viewer", Platform::Windows, 1920, 1080, 27.0);
        let dev_b = make_device("mac-host", Platform::MacOs, 1440, 900, 14.0);
        let node_a = bind_test_node(&dev_a);
        let node_b = bind_test_node(&dev_b);
        let (incoming, outgoing) = tokio::join!(
            node_b.accept(),
            node_a.connect(node_b.local_addr().unwrap())
        );
        let (mock_b, bundle_b) = MockPlatform::create();
        let (services_b, _rx_b) = split_platform_bundle(bundle_b).unwrap();
        let dir_b = tempfile::tempdir().unwrap();
        let cfg_b = HubConfig::new(Edge::Left, dir_b.path().to_owned());
        let (mut hub_b, _client_b, _cmd_b, _wire_b, _notify_b) =
            DeskHubRuntime::build(dev_b.clone(), services_b, cfg_b).unwrap();
        hub_b.add_peer(incoming.unwrap().unwrap(), Some(Edge::Left), None);
        let peer_a = dev_a.id.clone();
        let conn_gen = hub_b.peers[&peer_a].conn_gen;

        // 1. User clicks Window B at (900, 500) (gen=100), then immediately moves toward Window A
        //    at (200, 200) (seq=101). Lane-1 PointerWarp(seq=101) overtakes Lane-0 MouseButtonAt(gen=100)!
        hub_b.handle_incoming_datagram(
            &peer_a,
            DatagramFrame::PointerWarp {
                seq: 101,
                x_px: 200.0,
                y_px: 200.0,
            },
        );
        assert_eq!(mock_b.cursor_position(), (200.0, 200.0));

        // 2. Lane-0 delivers MouseButtonAt(Down, 900, 500, gen=100) and MouseButtonAt(Up, 900, 500, gen=100).
        //    Both MUST land at (900, 500), and post-Up must restore cursor to the moved (220, 210).
        hub_b
            .handle_incoming_control(
                &peer_a,
                conn_gen,
                ControlMessage::MouseButtonAt {
                    button: MouseButton::Left,
                    state: ButtonState::Down,
                    x_px: 900.0,
                    y_px: 500.0,
                    generation: 100,
                },
            )
            .await;
        hub_b.handle_incoming_datagram(
            &peer_a,
            DatagramFrame::PointerWarp {
                seq: 102,
                x_px: 220.0,
                y_px: 210.0,
            },
        );
        hub_b
            .handle_incoming_control(
                &peer_a,
                conn_gen,
                ControlMessage::MouseButtonAt {
                    button: MouseButton::Left,
                    state: ButtonState::Up,
                    x_px: 900.0,
                    y_px: 500.0,
                    generation: 100,
                },
            )
            .await;

        let actions = mock_b.injected_actions();
        let down_idx = actions
            .iter()
            .position(|a| {
                matches!(
                    a,
                    unbezel_platform::mock::InjectedAction::MouseButton(
                        MouseButton::Left,
                        ButtonState::Down
                    )
                )
            })
            .expect("Down injected");
        let up_idx = actions
            .iter()
            .position(|a| {
                matches!(
                    a,
                    unbezel_platform::mock::InjectedAction::MouseButton(
                        MouseButton::Left,
                        ButtonState::Up
                    )
                )
            })
            .expect("Up injected");
        assert_eq!(
            actions[down_idx - 1],
            unbezel_platform::mock::InjectedAction::WarpAbsolute(900.0, 500.0),
            "Down must warp atomically to click coords (900, 500), actions={actions:?}"
        );
        assert_eq!(
            actions[up_idx - 1],
            unbezel_platform::mock::InjectedAction::WarpAbsolute(900.0, 500.0),
            "Up must warp atomically to click coords (900, 500), actions={actions:?}"
        );
        assert_eq!(
            mock_b.cursor_position(),
            (220.0, 210.0),
            "after Up completes, cursor must restore to latest moved position"
        );

        // 3. After FocusLeave(gen=105), a delayed MouseButtonAt(gen=100) MUST be rejected.
        let before_leave_len = mock_b.injected_actions().len();
        hub_b
            .handle_incoming_control(
                &peer_a,
                conn_gen,
                ControlMessage::FocusLeave {
                    target: dev_b.id.clone(),
                    generation: 105,
                },
            )
            .await;
        hub_b
            .handle_incoming_control(
                &peer_a,
                conn_gen,
                ControlMessage::MouseButtonAt {
                    button: MouseButton::Left,
                    state: ButtonState::Down,
                    x_px: 400.0,
                    y_px: 400.0,
                    generation: 100,
                },
            )
            .await;
        assert!(
            mock_b.injected_actions()[before_leave_len..]
                .iter()
                .all(|a| !matches!(
                    a,
                    unbezel_platform::mock::InjectedAction::MouseButton(
                        MouseButton::Left,
                        ButtonState::Down
                    )
                )),
            "delayed MouseButtonAt after FocusLeave must never inject or re-acquire control"
        );
        drop(outgoing);
    }

    #[tokio::test]
    async fn remote_window_mouse_button_sends_atomic_mouse_button_at_only_when_negotiated() {
        let dev_a = make_device("win-viewer", Platform::Windows, 1920, 1080, 27.0);
        let dev_new = make_device("mac-new", Platform::MacOs, 1440, 900, 14.0);
        let dev_old = make_device("mac-old", Platform::MacOs, 1440, 900, 14.0);
        let node_a = bind_test_node(&dev_a);
        let node_new = bind_test_node(&dev_new);
        let node_old = bind_test_node(&dev_old);
        let (in_new, out_new) = tokio::join!(
            node_new.accept(),
            node_a.connect(node_new.local_addr().unwrap())
        );
        let (in_old, out_old) = tokio::join!(
            node_old.accept(),
            node_a.connect(node_old.local_addr().unwrap())
        );
        let (_mock_a, bundle_a) = MockPlatform::create();
        let (services_a, _rx_a) = split_platform_bundle(bundle_a).unwrap();
        let dir_a = tempfile::tempdir().unwrap();
        let cfg_a = HubConfig::new(Edge::Right, dir_a.path().to_owned());
        let (mut hub_a, _client_a, _cmd_a, _wire_a, _notify_a) =
            DeskHubRuntime::build(dev_a.clone(), services_a, cfg_a).unwrap();
        hub_a.add_peer(out_new.unwrap(), Some(Edge::Right), None);
        hub_a.add_peer(out_old.unwrap(), Some(Edge::Left), None);
        let peer_new = dev_new.id.clone();
        let peer_old = dev_old.id.clone();
        let s_new = in_new.unwrap().unwrap();
        let s_old = in_old.unwrap().unwrap();

        hub_a
            .peers
            .get_mut(&peer_new)
            .unwrap()
            .supports_mouse_button_at = true;
        hub_a
            .peers
            .get_mut(&peer_old)
            .unwrap()
            .supports_mouse_button_at = false;

        // Click on `mac-new`: must emit atomic MouseButtonAt with clamped coords, no legacy MouseButton.
        hub_a
            .handle_command(HubCommand::RemoteWindowMouseButton {
                target: peer_new.clone(),
                x_px: 812.0,
                y_px: 444.0,
                button: MouseButton::Left,
                state: ButtonState::Down,
            })
            .await;
        let got_at = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                match s_new.recv_control().await.unwrap() {
                    Some(ControlMessage::MouseButtonAt {
                        button: MouseButton::Left,
                        state: ButtonState::Down,
                        x_px,
                        y_px,
                        ..
                    }) => break (x_px, y_px),
                    Some(ControlMessage::MouseButton { .. }) => {
                        panic!("negotiated peer must receive atomic MouseButtonAt");
                    }
                    _ => {}
                }
            }
        })
        .await
        .expect("received MouseButtonAt");
        assert!((got_at.0 - 812.0).abs() < 0.5 && (got_at.1 - 444.0).abs() < 0.5);

        // Click on `mac-old`: must fall back to classic FocusEnter + MouseButton (never MouseButtonAt).
        hub_a
            .handle_command(HubCommand::RemoteWindowMouseButton {
                target: peer_old.clone(),
                x_px: 310.0,
                y_px: 220.0,
                button: MouseButton::Left,
                state: ButtonState::Down,
            })
            .await;
        let mut saw_focus = false;
        let mut saw_button = false;
        tokio::time::timeout(Duration::from_secs(2), async {
            while !(saw_focus && saw_button) {
                match s_old.recv_control().await.unwrap() {
                    Some(ControlMessage::FocusEnter { .. }) => saw_focus = true,
                    Some(ControlMessage::MouseButton {
                        button: MouseButton::Left,
                        state: ButtonState::Down,
                    }) => saw_button = true,
                    Some(ControlMessage::MouseButtonAt { .. }) => {
                        panic!(
                            "legacy peer without capability probe must never receive MouseButtonAt"
                        );
                    }
                    _ => {}
                }
            }
        })
        .await
        .expect("received legacy FocusEnter + MouseButton");
    }

    #[tokio::test]
    async fn usp_stale_control_does_not_cancel_preparation_or_clear_active_viewer() {
        let device = make_device("viewer", Platform::MacOs, 640, 360, 14.0);
        let (_mock, bundle) = MockPlatform::create();
        let (services, _rx) = split_platform_bundle(bundle).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let cfg = HubConfig::new(Edge::Right, dir.path().to_owned());
        let (mut hub, _client, _cmd, _wire, _notify) =
            DeskHubRuntime::build(device, services, cfg).unwrap();
        let peer = DeviceId::new("sender");
        hub.active_usp_viewers.insert(
            peer.clone(),
            ActiveUspViewerEntry {
                session_id: 1,
                display_index: 0,
            },
        );
        hub.handle_incoming_control(
            &peer,
            1,
            ControlMessage::StreamRejected { session_id: 1, reason: "late".into() },
        ).await;
        assert_eq!(
            hub.active_usp_viewers.get(&peer),
            Some(&ActiveUspViewerEntry {
                session_id: 1,
                display_index: 0,
            })
        );

        let (reply, mut response) = oneshot::channel();
        hub.pending_usp_cap_starts.insert(
            peer.clone(),
            PendingUspCapStart {
                peer_id: peer.clone(),
                conn_gen: 1,
                request: UspStreamRequest::default(),
                reply,
                deadline: Instant::now() + Duration::from_secs(1),
            },
        );
        let stop = |session_id| HubCommand::StopUspStream { session_id, reason: None };
        hub.handle_command(stop(Some(1))).await;
        assert!(!hub.active_usp_viewers.contains_key(&peer));
        assert_eq!(response.try_recv(), Err(oneshot::error::TryRecvError::Empty));
        hub.handle_command(stop(None)).await;
        assert!(response.try_recv().unwrap().is_err());

        let nonce = hub.relayed_offer_nonce;
        let pending = PendingRelayViewer {
            nonce,
            display_index: 0,
            request_id: 42,
        };
        hub.in_flight_relayed_offers.insert(peer.clone(), pending);
        hub.handle_command(stop(Some(1))).await;
        assert_eq!(hub.in_flight_relayed_offers.get(&peer), Some(&pending));
        assert_eq!(hub.relayed_offer_nonce, nonce);
        hub.handle_command(stop(None)).await;
        assert!(hub.in_flight_relayed_offers.is_empty());
        assert_ne!(hub.relayed_offer_nonce, nonce);
    }

    #[test]
    fn top_drag_keeps_the_deep_center_and_accepts_the_whole_top_edge() {
        for scale in [1.0, 1.25, 1.5, 2.0] {
            let size = (1920.0 * scale, 1080.0 * scale);
            let hit = |x, y| top_drop_fraction(size, (x * scale, y * scale), scale);
            assert_eq!(hit(960.0, 0.0), Some(0.5));
            assert_eq!(hit(680.0, 199.0), Some(0.5));
            assert_eq!(hit(960.0, 201.0), None);
            assert_eq!(hit(120.0, 32.0), Some(0.0625));
            assert_eq!(hit(120.0, 33.0), None);
            assert!(hit(1919.0, 0.0).is_some());
            assert!(hit(1920.0, 0.0).is_none());
            assert!(hit(-1.0, 0.0).is_none());
        }
    }

    // The same gestures with and without a system drag, on the path Windows takes.
    #[tokio::test]
    async fn only_a_system_drag_opens_the_table_never_text_selection() {
        let device = make_device("win", Platform::Windows, 1920, 1080, 24.0);
        let screen = unbezel_platform::DrawerScreen::query(device.display);
        let center = screen.display.pixel_width as f32 / 2.0;
        let (dx, dy) = screen.hook_origin;
        let approach = vec![(center, 400.0), (center, 200.0), (center, 5.0)];
        let shake = [500.0, 640.0, 360.0, 640.0, 360.0, 640.0].map(|x| (x, 600.0)).to_vec();
        let select = vec![(500.0, 600.0), (560.0, 600.0), (620.0, 600.0)];
        for (gesture, shift, path) in [
            ("approach", false, approach),
            ("shake", false, shake),
            ("shift", true, select),
        ] {
            for system_drag in [false, true] {
                let (input, bundle) = MockPlatform::create();
                input.set_drag_pasteboard_supported(false);
                input.set_external_drag_candidate(system_drag);
                let (services, rx) = split_platform_bundle(bundle).unwrap();
                let mut config = HubConfig::new(Edge::Right, std::env::temp_dir());
                config.table_drawer_edge = Some(Edge::Top);
                let mut hub = DeskHubRuntime::spawn(device.clone(), services, rx, config).unwrap();
                if shift {
                    input.emit_event(PlatformEvent::Key {
                        code: KeyCode::ShiftLeft,
                        state: KeyState::Down,
                        now_ms: 0,
                    });
                }
                let button = |state| PlatformEvent::MouseButton { button: MouseButton::Left, state };
                input.emit_event(button(ButtonState::Down));
                for (step, (x, y)) in path.iter().enumerate() {
                    input.emit_event(PlatformEvent::PointerMove {
                        x_px: x + dx,
                        y_px: y + dy,
                        dx_px: 0.0,
                        dy_px: 0.0,
                        now_ms: step as u64 * 90,
                    });
                }
                input.emit_event(button(ButtonState::Up));
                let mut opened = false;
                while let Ok(Some(note)) =
                    tokio::time::timeout(Duration::from_millis(400), hub.notifications.recv()).await
                {
                    opened |= matches!(note, HubNotification::TableDrawerRequested { active: true, .. });
                }
                assert_eq!(opened, system_drag, "{gesture}");
                hub.shutdown().await.unwrap();
            }
        }
    }

    #[test]
    fn drawer_hover_is_narrower_than_the_file_drop_zone() {
        let display = DisplaySpec::from_diagonal_inches(1440, 900, 14.0, 1.0);
        assert!(near_drawer(Edge::Top, display, 720.0, 2.0, false));
        assert!(!near_drawer(Edge::Top, display, 720.0, 55.0, false));
        assert!(near_drawer(Edge::Top, display, 720.0, 55.0, true));
        assert!(!near_drawer(Edge::Top, display, 600.0, 2.0, false));
        assert!(!near_drawer(Edge::Left, display, -1.0, 450.0, false));
        assert!(near_drawer(Edge::Right, display, 1438.0, 450.0, false));
    }

    #[test]
    fn drawer_uses_primary_work_area_with_a_monitor_to_the_left() {
        let screen = unbezel_platform::DrawerScreen {
            display: DisplaySpec::from_diagonal_inches(1920, 1040, 24.0, 1.0),
            logical_origin: (0.0, 40.0),
            hook_origin: (1600.0, 40.0),
        };
        let (x, y) = screen.local(2560.0, 43.0);
        assert!(near_drawer(Edge::Top, screen.display, x, y, false));
        let (x, y) = screen.local(800.0, 43.0);
        assert!(!near_drawer(Edge::Top, screen.display, x, y, true));
    }

    #[test]
    fn file_drag_can_approach_diagonally_before_reaching_the_handle() {
        let display = DisplaySpec::from_diagonal_inches(1440, 900, 14.0, 1.0);
        for (edge, x, y) in [
            (Edge::Top, 440.0, 190.0),
            (Edge::Top, 1000.0, 190.0),
            (Edge::Bottom, 1000.0, 710.0),
            (Edge::Left, 190.0, 230.0),
            (Edge::Right, 1250.0, 670.0),
        ] {
            assert!(near_drawer(edge, display, x, y, true));
            assert!(!near_drawer(edge, display, x, y, false));
        }
        assert!(!near_drawer(Edge::Top, display, 410.0, 10.0, true));
        assert!(!near_drawer(Edge::Top, display, 720.0, 240.0, true));
        assert!(!near_drawer(Edge::Right, display, 1430.0, 180.0, true));
        let small = DisplaySpec::from_diagonal_inches(800, 600, 10.0, 1.0);
        assert!(!near_drawer(Edge::Top, small, 120.0, 40.0, true));
        assert!(!near_drawer(Edge::Top, small, 400.0, 190.0, true));
    }

    struct WindowsDragTestRig {
        mock: MockPlatform,
        runtime: DeskHubRuntime,
        client: DeskHubClient,
        plat_rx: mpsc::UnboundedReceiver<PlatformEvent>,
        cmd_rx: mpsc::UnboundedReceiver<HubCommand>,
        wire_rx: mpsc::UnboundedReceiver<PeerWireEvent>,
        notify_rx: mpsc::UnboundedReceiver<HubNotification>,
    }

    fn build_deterministic_windows_drag_runtime() -> WindowsDragTestRig {
        let win_dev = make_device("win-drag", Platform::Windows, 1920, 1080, 27.0);
        let display = win_dev.display;
        let (mock, bundle) = MockPlatform::create();
        mock.set_drag_pasteboard_supported(false);
        mock.set_external_drag_candidate(false);
        let (services, plat_rx) = split_platform_bundle(bundle).unwrap();
        let mut cfg = HubConfig::new(Edge::Right, std::env::temp_dir());
        cfg.poll_local_clipboard = false;
        cfg.table_drawer_edge = Some(Edge::Top);
        let (mut runtime, client, cmd_rx, wire_rx, notify_rx) =
            DeskHubRuntime::build(win_dev, services, cfg).unwrap();
        runtime.drawer_screen = unbezel_platform::DrawerScreen {
            display,
            logical_origin: (0.0, 0.0),
            hook_origin: (0.0, 0.0),
        };
        #[cfg(windows)]
        {
            runtime.test_drag_monitors = Some(vec![unbezel_platform::win::DragMonitor {
                origin: (0.0, 0.0),
                size: (1920.0, 1080.0),
                scale: 1.0,
            }]);
        }
        WindowsDragTestRig {
            mock,
            runtime,
            client,
            plat_rx,
            cmd_rx,
            wire_rx,
            notify_rx,
        }
    }

    fn drain_drawer_notifications(
        rx: &mut mpsc::UnboundedReceiver<HubNotification>,
    ) -> Vec<HubNotification> {
        std::iter::from_fn(|| rx.try_recv().ok())
            .filter(|n| {
                matches!(
                    n,
                    HubNotification::TableDrawerRequested { .. }
                        | HubNotification::TableDrawerApproach { .. }
                )
            })
            .collect()
    }

    #[tokio::test]
    async fn windows_text_selection_never_summons_drawer_while_ole_drag_still_does() {
        let WindowsDragTestRig {
            mock,
            mut runtime,
            mut notify_rx,
            ..
        } = build_deterministic_windows_drag_runtime();
        let move_ev = |x_px, y_px, now_ms| PlatformEvent::PointerMove {
            x_px,
            y_px,
            dx_px: 0.0,
            dy_px: 0.0,
            now_ms,
        };
        let left_btn = |state| PlatformEvent::MouseButton {
            button: MouseButton::Left,
            state,
        };

        // 1. Selecting text (external_drag_candidate == false): dragging into the top drop zone,
        //    shaking back and forth, and pressing Shift must never summon the Shared Coffee Table.
        runtime.handle_platform_event(left_btn(ButtonState::Down)).await;
        for (i, (x, y)) in [
            (960., 400.),
            (960., 40.),
            (1040., 40.),
            (880., 40.),
            (1040., 40.),
            (880., 40.),
        ]
        .into_iter()
        .enumerate()
        {
            runtime.handle_platform_event(move_ev(x, y, i as u64 * 90)).await;
        }
        for (state, ts) in [(KeyState::Down, 600), (KeyState::Up, 650)] {
            runtime
                .handle_platform_event(PlatformEvent::Key {
                    code: KeyCode::ShiftLeft,
                    state,
                    now_ms: ts,
                })
                .await;
        }
        runtime.handle_platform_event(left_btn(ButtonState::Up)).await;
        assert!(drain_drawer_notifications(&mut notify_rx).is_empty());

        // 2. Real external OLE drag (file or dragged text): shaking summons at pointer.
        mock.set_external_drag_candidate(true);
        runtime.handle_platform_event(left_btn(ButtonState::Down)).await;
        for (i, x) in [500., 580., 420., 580., 420.].into_iter().enumerate() {
            runtime.handle_platform_event(move_ev(x, 600., 1_000 + i as u64 * 90)).await;
        }
        runtime.handle_platform_event(left_btn(ButtonState::Up)).await;
        let notes = drain_drawer_notifications(&mut notify_rx);
        assert!(notes.iter().any(|n| matches!(
            n,
            HubNotification::TableDrawerRequested {
                active: true,
                edge: Edge::Top,
                placement: Some(DrawerPlacement::Pointer(_)),
            }
        )));
        assert!(matches!(
            notes.last(),
            Some(HubNotification::TableDrawerRequested { active: false, .. })
        ));

        // 3. Real external OLE drag: pressing Shift summons at pointer.
        runtime.handle_platform_event(left_btn(ButtonState::Down)).await;
        runtime.handle_platform_event(move_ev(500., 500., 2_000)).await;
        runtime.handle_platform_event(move_ev(560., 500., 2_040)).await;
        runtime
            .handle_platform_event(PlatformEvent::Key {
                code: KeyCode::ShiftLeft,
                state: KeyState::Down,
                now_ms: 2_080,
            })
            .await;
        runtime
            .handle_platform_event(PlatformEvent::Key {
                code: KeyCode::ShiftLeft,
                state: KeyState::Up,
                now_ms: 2_120,
            })
            .await;
        runtime.handle_platform_event(left_btn(ButtonState::Up)).await;
        let notes = drain_drawer_notifications(&mut notify_rx);
        assert!(notes.iter().any(|n| matches!(
            n,
            HubNotification::TableDrawerRequested {
                active: true,
                edge: Edge::Top,
                placement: Some(DrawerPlacement::Pointer((560.0, 500.0))),
            }
        )));
    }

    async fn wait_drawer_requested(
        rx: &mut mpsc::UnboundedReceiver<HubNotification>,
        expected_active: bool,
    ) -> bool {
        tokio::time::timeout(Duration::from_millis(300), async {
            while let Some(note) = rx.recv().await {
                if matches!(
                    note,
                    HubNotification::TableDrawerRequested { active, edge: Edge::Top, .. }
                        if active == expected_active
                ) {
                    return true;
                }
            }
            false
        })
        .await
        .unwrap_or(false)
    }

    #[tokio::test]
    async fn windows_fast_edge_drag_retries_without_extra_moves_and_cancels_on_exit_or_release() {
        let WindowsDragTestRig {
            mock,
            runtime,
            client,
            plat_rx,
            cmd_rx,
            wire_rx,
            mut notify_rx,
        } = build_deterministic_windows_drag_runtime();
        let task = tokio::spawn(runtime.run_loop(plat_rx, cmd_rx, wire_rx));
        let move_ev = |x_px, y_px, now_ms| PlatformEvent::PointerMove {
            x_px,
            y_px,
            dx_px: 0.0,
            dy_px: 0.0,
            now_ms,
        };
        let left_btn = |state| PlatformEvent::MouseButton {
            button: MouseButton::Left,
            state,
        };

        // 1. Fast drag into top drop zone before DoDragDrop starts, then cursor stops completely:
        //    once external_drag_candidate flips true, the bounded retry opens the drawer with
        //    zero subsequent pointer movement.
        mock.emit_event(left_btn(ButtonState::Down));
        mock.emit_event(move_ev(960., 300., 10));
        mock.emit_event(move_ev(960., 40., 20));
        tokio::time::sleep(Duration::from_millis(12)).await;
        mock.set_external_drag_candidate(true);
        assert!(
            wait_drawer_requested(&mut notify_rx, true).await,
            "deferred retry must open drawer without extra pointer moves"
        );
        mock.emit_event(left_btn(ButtonState::Up));
        assert!(
            wait_drawer_requested(&mut notify_rx, false).await,
            "mouse-up must close the opened drag drawer"
        );
        let _ = drain_drawer_notifications(&mut notify_rx);

        // 2. Releasing button, leaving the target, returning near the press origin, or pressing
        //    Escape cancels pending retries and late ExternalDragStarted wakeups.
        for cancel_event in [
            left_btn(ButtonState::Up),
            move_ev(960., 600., 140),
            move_ev(960., 300., 140),
            PlatformEvent::Key {
                code: KeyCode::Escape,
                state: KeyState::Down,
                now_ms: 140,
            },
        ] {
            mock.set_external_drag_candidate(false);
            mock.emit_event(left_btn(ButtonState::Down));
            mock.emit_event(move_ev(960., 300., 100));
            mock.emit_event(move_ev(960., 40., 110));
            tokio::time::sleep(Duration::from_millis(10)).await;
            mock.emit_event(cancel_event.clone());
            tokio::time::sleep(Duration::from_millis(10)).await;
            mock.set_external_drag_candidate(true);
            mock.emit_event(PlatformEvent::ExternalDragStarted);
            tokio::time::sleep(Duration::from_millis(90)).await;
            mock.emit_event(left_btn(ButtonState::Up));
            tokio::time::sleep(Duration::from_millis(10)).await;
            let notes = drain_drawer_notifications(&mut notify_rx);
            assert!(
                notes.is_empty(),
                "pending retry must cancel after {cancel_event:?}, got {notes:?}"
            );
        }

        // 3. Late OLE capture starting AFTER the bounded retry budget expires still wakes a
        //    stationary drag sitting at the top edge via ExternalDragStarted.
        mock.set_external_drag_candidate(false);
        mock.emit_event(left_btn(ButtonState::Down));
        mock.emit_event(move_ev(960., 300., 200));
        mock.emit_event(move_ev(960., 40., 210));
        tokio::time::sleep(Duration::from_millis(180)).await;
        assert!(drain_drawer_notifications(&mut notify_rx).is_empty());

        mock.set_external_drag_candidate(true);
        mock.emit_event(PlatformEvent::ExternalDragStarted);
        assert!(
            wait_drawer_requested(&mut notify_rx, true).await,
            "late ExternalDragStarted must wake stationary drag after retry budget expires"
        );
        mock.emit_event(left_btn(ButtonState::Up));
        let _ = client.send(HubCommand::Shutdown);
        let _ = task.await;
    }

    #[tokio::test]
    async fn macos_short_drag_with_delayed_refresh_never_authorizes_text_selection_or_return_drag()
    {
        let mac_dev = make_device("mac-drag", Platform::MacOs, 1920, 1080, 14.2);
        let display = mac_dev.display;
        let (mock, bundle) = MockPlatform::create();
        mock.set_drag_pasteboard_supported(true);
        // Even if the Windows fallback flag were erroneously `true`, macOS must fail closed when
        // drag pasteboard baseline is unavailable.
        mock.set_external_drag_candidate(true);
        let (services, _plat_rx) = split_platform_bundle(bundle).unwrap();
        let mut cfg = HubConfig::new(Edge::Right, std::env::temp_dir());
        cfg.poll_local_clipboard = false;
        cfg.table_drawer_edge = Some(Edge::Top);
        let (mut runtime, _client, _cmd_rx, _wire_rx, mut notify_rx) =
            DeskHubRuntime::build(mac_dev, services, cfg).unwrap();
        runtime.drawer_screen = unbezel_platform::DrawerScreen {
            display,
            logical_origin: (0.0, 0.0),
            hook_origin: (0.0, 0.0),
        };
        let move_ev = |x_px, y_px, now_ms| PlatformEvent::PointerMove {
            x_px,
            y_px,
            dx_px: 0.0,
            dy_px: 0.0,
            now_ms,
        };
        let left_btn = |state| PlatformEvent::MouseButton {
            button: MouseButton::Left,
            state,
        };
        let stale_file = std::env::temp_dir().join("unbezel-stale-drag-test.txt");

        // 1. Short Finder file drag bumps token A -> B and finishes while async refresh is still
        //    pending (`drag_token_unavailable == true`). Mouse-up invalidates baseline -> `None`.
        runtime
            .handle_platform_event(left_btn(ButtonState::Down))
            .await;
        runtime.handle_platform_event(move_ev(400., 400., 10)).await;
        mock.begin_file_drag(vec![stale_file.clone()]);
        mock.set_drag_token_unavailable(true);
        runtime
            .handle_platform_event(left_btn(ButtonState::Up))
            .await;
        assert_eq!(runtime.drag_baseline_token, None);

        // 2. Subsequent text selection while refresh is STILL pending (unavailable baseline) must
        //    fail closed even near the top edge and even with `external_drag_candidate == true`.
        runtime
            .handle_platform_event(left_btn(ButtonState::Down))
            .await;
        runtime
            .handle_platform_event(move_ev(960., 300., 100))
            .await;
        runtime.handle_platform_event(move_ev(960., 40., 170)).await;
        assert!(
            drain_drawer_notifications(&mut notify_rx).is_empty(),
            "unavailable macOS baseline must fail closed and never open drawer"
        );

        // 3. Delayed async refresh lands mid-gesture with stale B (which still carries `stale_file`):
        //    Hub must record B as baseline and stay closed (must NOT classify prior drag as fresh).
        mock.set_drag_token_unavailable(false);
        runtime.handle_platform_event(move_ev(960., 35., 260)).await;
        runtime.handle_platform_event(move_ev(960., 30., 350)).await;
        runtime
            .handle_platform_event(left_btn(ButtonState::Up))
            .await;
        assert!(
            drain_drawer_notifications(&mut notify_rx).is_empty(),
            "text selection after short file drag must never summon drawer"
        );

        // 4. `return_drag` with unavailable baseline at injected MouseButton::Down must fail closed
        //    even after the delayed refresh completes before `FileDrag::Pull` arrives.
        let peer_id = DeviceId::new("peer-return-drag");
        runtime.controlling_peer = Some(peer_id.clone());
        let _ = runtime
            .injector
            .mouse_button(MouseButton::Left, ButtonState::Down);
        runtime
            .drag
            .set_injected_press_for_test(peer_id.clone(), None);
        runtime.return_drag(&peer_id, 1);
        assert!(
            !runtime.drag.has_sending_for_test(),
            "return_drag with unavailable macOS baseline must fail closed"
        );

        // 5. `return_drag` with confirmed baseline B during a non-file selection (token stays B,
        //    stale files still on pasteboard) must also refuse handoff.
        let baseline_b = mock.drag_pasteboard_token().expect("confirmed baseline B");
        runtime
            .drag
            .set_injected_press_for_test(peer_id.clone(), Some(baseline_b));
        runtime.return_drag(&peer_id, 2);
        assert!(
            !runtime.drag.has_sending_for_test(),
            "return_drag must not offer stale files when token did not advance past baseline"
        );
    }

    #[tokio::test]
    async fn macos_single_move_then_stationary_pointer_consumes_async_drag_refresh() {
        let mac_dev = make_device("mac-single-move", Platform::MacOs, 1920, 1080, 14.2);
        let display = mac_dev.display;
        let (mock, bundle) = MockPlatform::create();
        mock.set_drag_pasteboard_supported(true);
        let (services, plat_rx) = split_platform_bundle(bundle).unwrap();
        let mut cfg = HubConfig::new(Edge::Right, std::env::temp_dir());
        cfg.poll_local_clipboard = false;
        cfg.table_drawer_edge = Some(Edge::Top);
        let (mut runtime, client, cmd_rx, wire_rx, mut notify_rx) =
            DeskHubRuntime::build(mac_dev, services, cfg).unwrap();
        runtime.drawer_screen = unbezel_platform::DrawerScreen {
            display,
            logical_origin: (0.0, 0.0),
            hook_origin: (0.0, 0.0),
        };
        let task = tokio::spawn(runtime.run_loop(plat_rx, cmd_rx, wire_rx));
        let move_ev = |x_px, y_px, now_ms| PlatformEvent::PointerMove {
            x_px,
            y_px,
            dx_px: 0.0,
            dy_px: 0.0,
            now_ms,
        };
        let left_btn = |state| PlatformEvent::MouseButton {
            button: MouseButton::Left,
            state,
        };

        // Press and make a SINGLE qualifying move while async refresh has not yet observed the
        // bumped drag token; then keep the pointer completely stationary.
        mock.emit_event(left_btn(ButtonState::Down));
        mock.emit_event(move_ev(960., 300., 10));
        mock.emit_event(move_ev(960., 40., 20));
        tokio::time::sleep(Duration::from_millis(15)).await;
        // Async refresh now completes with bumped token + files; zero additional pointer moves!
        mock.begin_drag(true);
        assert!(
            wait_drawer_requested(&mut notify_rx, true).await,
            "bounded retry must consume async macOS drag refresh for a stationary pointer"
        );
        mock.emit_event(left_btn(ButtonState::Up));
        assert!(
            wait_drawer_requested(&mut notify_rx, false).await,
            "mouse-up must close the drag drawer"
        );
        let _ = client.send(HubCommand::Shutdown);
        let _ = task.await;
    }

    fn make_device(id: &str, platform: Platform, w: u32, h: u32, diag_in: f32) -> DeviceInfo {
        DeviceInfo::new(
            DeviceId::new(id),
            id,
            platform,
            DeviceRole::Control,
            DisplaySpec::from_diagonal_inches(w, h, diag_in, 1.0),
            DeviceCapabilities::desktop_full(),
        )
    }

    #[tokio::test]
    async fn multi_peer_hub_live_relayout_and_bottom_crossing() {
        let win_dev = make_device("win", Platform::Windows, 3440, 1440, 34.0);
        let mac_dev = make_device("mac", Platform::MacOs, 1728, 1117, 14.2);
        let android_dev = make_device("android", Platform::Android, 1080, 2400, 6.7);

        let win_node = QuicNode::bind(
            SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
            win_dev.clone(),
            NodeIdentity::generate("win").unwrap(),
            TrustStore::allow_pairing_tofu(),
            QuicConfig::default(),
        )
        .unwrap();
        let addr = win_node.local_addr().unwrap();

        let mac_node = QuicNode::bind(
            SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
            mac_dev.clone(),
            NodeIdentity::generate("mac").unwrap(),
            TrustStore::allow_pairing_tofu(),
            QuicConfig::default(),
        )
        .unwrap();
        let android_node = QuicNode::bind(
            SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
            android_dev.clone(),
            NodeIdentity::generate("android").unwrap(),
            TrustStore::allow_pairing_tofu(),
            QuicConfig::default(),
        )
        .unwrap();

        let (win_mock, win_bundle) = MockPlatform::create();
        let (win_services, win_rx) = split_platform_bundle(win_bundle).unwrap();
        let mut hub = DeskHubRuntime::spawn(
            win_dev.clone(),
            win_services,
            win_rx,
            HubConfig::new(Edge::Right, std::env::temp_dir()),
        )
        .unwrap();

        let (s_mac, _c_mac) = tokio::join!(win_node.accept(), mac_node.connect(addr));
        let (s_and, _c_and) = tokio::join!(win_node.accept(), android_node.connect(addr));

        hub.send(HubCommand::AddPeer {
            session: s_mac.unwrap().unwrap(),
            preferred_edge: Some(Edge::Left),
            origin_mm: None,
        })
        .unwrap();
        hub.send(HubCommand::AddPeer {
            session: s_and.unwrap().unwrap(),
            preferred_edge: Some(Edge::Right),
            origin_mm: None,
        })
        .unwrap();

        let peers = hub.client().list_peers().await.unwrap();
        assert_eq!(peers.len(), 2);

        // Live-move Android to Bottom (centered under Windows) without disconnecting!
        hub.send(HubCommand::PlacePeerRelative {
            device_id: DeviceId::new("android"),
            edge: Edge::Bottom,
            alignment: default_alignment_for_edge(Edge::Bottom),
        })
        .unwrap();

        let peers_after = hub.client().list_peers().await.unwrap();
        let and_snap = peers_after
            .iter()
            .find(|p| p.device.id == DeviceId::new("android"))
            .unwrap();
        // Centered horizontally under Windows and flush to bottom seam!
        assert!((and_snap.origin_y_mm - win_dev.display.physical_height_mm).abs() < 0.5);
        assert!(and_snap.origin_x_mm > 100.0 && and_snap.origin_x_mm < win_dev.display.physical_width_mm * 0.6);

        // Push cursor downward from center of Windows display -> should cross into Android!
        for step in 0..8u64 {
            win_mock.emit_event(PlatformEvent::PointerMove {
                x_px: 1720.0,
                y_px: 1439.0,
                dx_px: 0.0,
                dy_px: 12.0,
                now_ms: step * 20,
            });
        }

        let mut crossed_to_android = false;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while tokio::time::Instant::now() < deadline {
            if let Ok(Some(HubNotification::FocusChanged(f))) =
                tokio::time::timeout(Duration::from_millis(200), hub.notifications.recv()).await
                && f.active_device == DeviceId::new("android")
            {
                crossed_to_android = true;
                break;
            }
        }
        assert!(
            crossed_to_android,
            "pushing downward from Windows center must cross into bottom-placed Android"
        );

        let _ = hub.shutdown().await;
    }

    #[tokio::test]
    async fn slow_peer_isolated_and_evicted_without_blocking_healthy_peer() {
        let hub_dev = make_device("hub-iso-t", Platform::Windows, 2560, 1440, 27.0);
        let healthy_dev = make_device("healthy-t", Platform::MacOs, 2560, 1440, 27.0);
        let stalled_dev = make_device("stalled-t", Platform::Android, 1080, 2400, 6.7);

        let bind_node = |dev: &DeviceInfo| {
            QuicNode::bind(
                SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
                dev.clone(),
                NodeIdentity::generate(dev.id.as_str()).unwrap(),
                TrustStore::allow_pairing_tofu(),
                QuicConfig::default(),
            )
            .unwrap()
        };

        let hub_node = bind_node(&hub_dev);
        let addr = hub_node.local_addr().unwrap();
        let healthy_node = bind_node(&healthy_dev);
        let stalled_node = bind_node(&stalled_dev);

        let (ha, pa) = tokio::join!(hub_node.accept(), healthy_node.connect(addr));
        let (hb, pb_stalled) = tokio::join!(hub_node.accept(), stalled_node.connect(addr));

        let (hub_mock, hub_bundle) = MockPlatform::create();
        let (services, rx) = split_platform_bundle(hub_bundle).unwrap();
        let mut cfg = HubConfig::new(Edge::Right, std::env::temp_dir());
        cfg.poll_local_clipboard = false;
        let mut hub = DeskHubRuntime::spawn(hub_dev, services, rx, cfg).unwrap();

        hub.send(HubCommand::AddPeer {
            session: ha.unwrap().unwrap(),
            preferred_edge: Some(Edge::Left),
            origin_mm: None,
        })
        .unwrap();
        hub.send(HubCommand::AddPeer {
            session: hb.unwrap().unwrap(),
            preferred_edge: Some(Edge::Right),
            origin_mm: None,
        })
        .unwrap();
        assert_eq!(hub.client().list_peers().await.unwrap().len(), 2);

        let pa = pa.unwrap();
        let pb_stalled = pb_stalled.unwrap();

        let (ack_tx, mut ack_rx) = mpsc::unbounded_channel();
        let reader = tokio::spawn({
            let s = pa.clone();
            async move {
                while let Ok(Some(msg)) = s.recv_control().await {
                    if let ControlMessage::HeartbeatAck { sent_at_ms } = msg {
                        let _ = ack_tx.send(sent_at_ms);
                    }
                }
            }
        });

        // Flood 128 KiB foreground updates so stalled peer B hits QUIC flow control + write timeout.
        let pad = "Z".repeat(128 * 1024);
        for i in 0..64 {
            hub_mock.emit_event(PlatformEvent::ForegroundApp {
                app_name: Some(format!("burst-{i}-{pad}")),
                fullscreen: false,
            });
        }

        // Healthy peer A must still answer heartbeat promptly despite peer B stalling.
        pa.send_control(&ControlMessage::Heartbeat { sent_at_ms: 4242 })
            .await
            .unwrap();
        let ack = tokio::time::timeout(Duration::from_secs(2), async {
            while let Some(tok) = ack_rx.recv().await {
                if tok == 4242 {
                    return true;
                }
            }
            false
        })
        .await
        .unwrap_or(false);
        assert!(ack, "healthy peer A must stay responsive while peer B stalls");

        // Wait for stalled peer B to be evicted via write timeout / backpressure.
        let evicted = tokio::time::timeout(Duration::from_secs(3), async {
            while let Some(note) = hub.notifications.recv().await {
                if let HubNotification::PeerDisconnected { device_id, reason } = note
                    && device_id == stalled_dev.id
                    && reason.contains("backpressure")
                {
                    return true;
                }
            }
            false
        })
        .await
        .unwrap_or(false);
        assert!(evicted, "stalled peer B must be evicted due to backpressure");

        // Healthy peer A must remain connected after peer B eviction.
        let remaining = hub.client().list_peers().await.unwrap();
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].device.id, healthy_dev.id);

        reader.abort();
        pa.close("done");
        pb_stalled.close("done");
        healthy_node.close("done");
        stalled_node.close("done");
        hub_node.close("done");
        let _ = hub.shutdown().await;
    }

    #[tokio::test]
    async fn receiver_dead_mans_switch_releases_held_inputs_on_silence() {
        let hub_dev = make_device("hub-dms", Platform::Windows, 1920, 1080, 24.0);
        let peer_dev = make_device("peer-dms", Platform::MacOs, 1920, 1080, 24.0);

        let hub_node = QuicNode::bind(
            SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
            hub_dev.clone(),
            NodeIdentity::generate("hub-dms").unwrap(),
            TrustStore::allow_pairing_tofu(),
            QuicConfig::default(),
        )
        .unwrap();
        let addr = hub_node.local_addr().unwrap();
        let peer_node = QuicNode::bind(
            SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
            peer_dev.clone(),
            NodeIdentity::generate("peer-dms").unwrap(),
            TrustStore::allow_pairing_tofu(),
            QuicConfig::default(),
        )
        .unwrap();

        let (hs, ps) = tokio::join!(hub_node.accept(), peer_node.connect(addr));
        let (hub_mock, hub_bundle) = MockPlatform::create();
        let (services, rx) = split_platform_bundle(hub_bundle).unwrap();
        let mut cfg = HubConfig::new(Edge::Right, std::env::temp_dir());
        cfg.poll_local_clipboard = false;
        cfg.heartbeat_interval = Duration::from_millis(50);
        cfg.engine_config.heartbeat_timeout_ms = 150;
        let hub = DeskHubRuntime::spawn(hub_dev, services, rx, cfg).unwrap();

        hub.send(HubCommand::AddPeer {
            session: hs.unwrap().unwrap(),
            preferred_edge: Some(Edge::Right),
            origin_mm: None,
        })
        .unwrap();
        let _ = hub.client().list_peers().await.unwrap();

        let ps = ps.unwrap();
        ps.send_control(&ControlMessage::Key {
            code: KeyCode::ShiftLeft,
            state: KeyState::Down,
        })
        .await
        .unwrap();

        // Wait for key down to register on mock injector.
        let mut down = false;
        for _ in 0..50 {
            if hub_mock.held_keys().contains(&KeyCode::ShiftLeft) {
                down = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(down, "ShiftLeft should be held");

        // Peer stops sending anything (still connected, just silent); dead-man's switch must release.
        let mut released = false;
        for _ in 0..50 {
            if hub_mock.held_keys().is_empty() {
                released = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(released, "dead-man's switch must release held keys when controlling peer goes silent");

        ps.close("done");
        peer_node.close("done");
        hub_node.close("done");
        let _ = hub.shutdown().await;
    }

    #[test]
    fn pending_rpc_ttl_sweep_expires_old_entries_only() {
        let mut map: HashMap<u64, PendingPeerRpc<u32>> = HashMap::new();
        let now = Instant::now();
        let (tx_old, mut rx_old) = oneshot::channel();
        let (tx_fresh, mut rx_fresh) = oneshot::channel();

        map.insert(
            1,
            PendingPeerRpc {
                peer_id: DeviceId::new("p1"),
                deadline: now.checked_sub(Duration::from_secs(1)).unwrap_or(now),
                reply: tx_old,
            },
        );
        map.insert(
            2,
            PendingPeerRpc {
                peer_id: DeviceId::new("p1"),
                deadline: now + Duration::from_secs(10),
                reply: tx_fresh,
            },
        );

        sweep_expired_rpc_map(&mut map, now, "test rpc");
        assert!(!map.contains_key(&1));
        assert!(map.contains_key(&2));
        assert!(matches!(rx_old.try_recv(), Ok(Err(msg)) if msg.contains("timed out")));
        assert!(rx_fresh.try_recv().is_err());
    }

    #[tokio::test]
    async fn modifier_sync_idempotently_heals_drifted_modifiers_without_disturbing_active_keys() {
        let hub_dev = make_device("hub-mod", Platform::Windows, 2560, 1440, 27.0);
        let peer_dev = make_device("peer-mod", Platform::MacOs, 2560, 1440, 27.0);

        let hub_node = QuicNode::bind(
            SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
            hub_dev.clone(),
            NodeIdentity::generate("hub-mod").unwrap(),
            TrustStore::allow_pairing_tofu(),
            QuicConfig::default(),
        )
        .unwrap();
        let addr = hub_node.local_addr().unwrap();
        let peer_node = QuicNode::bind(
            SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
            peer_dev.clone(),
            NodeIdentity::generate("peer-mod").unwrap(),
            TrustStore::allow_pairing_tofu(),
            QuicConfig::default(),
        )
        .unwrap();

        let (hs, ps) = tokio::join!(hub_node.accept(), peer_node.connect(addr));
        let (hub_mock, hub_bundle) = MockPlatform::create();
        let (services, rx) = split_platform_bundle(hub_bundle).unwrap();
        let mut cfg = HubConfig::new(Edge::Right, std::env::temp_dir());
        cfg.poll_local_clipboard = false;
        let hub = DeskHubRuntime::spawn(hub_dev, services, rx, cfg).unwrap();

        hub.send(HubCommand::AddPeer {
            session: hs.unwrap().unwrap(),
            preferred_edge: Some(Edge::Right),
            origin_mm: None,
        })
        .unwrap();
        assert_eq!(hub.client().list_peers().await.unwrap().len(), 1);

        let ps = ps.unwrap();
        // Press ShiftLeft, ControlLeft, AltRight, and non-modifier KeyA on receiver.
        for code in [
            KeyCode::ShiftLeft,
            KeyCode::ControlLeft,
            KeyCode::AltRight,
            KeyCode::KeyA,
        ] {
            ps.send_control(&ControlMessage::Key {
                code,
                state: KeyState::Down,
            })
            .await
            .unwrap();
        }

        let mut all_down = false;
        for _ in 0..50 {
            let held = hub_mock.held_keys();
            if held.contains(&KeyCode::ShiftLeft)
                && held.contains(&KeyCode::ControlLeft)
                && held.contains(&KeyCode::AltRight)
                && held.contains(&KeyCode::KeyA)
            {
                all_down = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(all_down, "expected all 4 test keys down before ModifierSync");

        // Send ModifierSync indicating ONLY ControlLeft is truly held on host.
        ps.send_control(&ControlMessage::ModifierSync {
            mask: unbezel_proto::MODIFIER_CONTROL_LEFT,
        })
        .await
        .unwrap();

        let mut healed = false;
        for _ in 0..50 {
            let held = hub_mock.held_keys();
            if !held.contains(&KeyCode::ShiftLeft)
                && !held.contains(&KeyCode::AltRight)
                && held.contains(&KeyCode::ControlLeft)
                && held.contains(&KeyCode::KeyA)
            {
                healed = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(
            healed,
            "ModifierSync must release drifted ShiftLeft+AltRight while preserving ControlLeft+KeyA"
        );

        let diag_after_first = hub.client().diagnostics().await.unwrap();
        assert_eq!(diag_after_first.counters.modifier_healings, 2);

        // Sending identical ModifierSync again must be 100% idempotent (no extra healings).
        ps.send_control(&ControlMessage::ModifierSync {
            mask: unbezel_proto::MODIFIER_CONTROL_LEFT,
        })
        .await
        .unwrap();
        tokio::time::sleep(Duration::from_millis(30)).await;
        let diag_after_second = hub.client().diagnostics().await.unwrap();
        assert_eq!(diag_after_second.counters.modifier_healings, 2);
        assert!(hub_mock.held_keys().contains(&KeyCode::ControlLeft));
        assert!(hub_mock.held_keys().contains(&KeyCode::KeyA));

        ps.close("done");
        peer_node.close("done");
        hub_node.close("done");
        let _ = hub.shutdown().await;
    }

    #[tokio::test]
    async fn dynamic_display_hotplug_propagates_live_without_dropping_session() {
        let dev_a = make_device("hub-disp-a", Platform::Windows, 2560, 1440, 27.0);
        let dev_b = make_device("hub-disp-b", Platform::MacOs, 1728, 1117, 14.2);

        let node_a = QuicNode::bind(
            SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
            dev_a.clone(),
            NodeIdentity::generate("hub-disp-a").unwrap(),
            TrustStore::allow_pairing_tofu(),
            QuicConfig::default(),
        )
        .unwrap();
        let addr_a = node_a.local_addr().unwrap();
        let node_b = QuicNode::bind(
            SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
            dev_b.clone(),
            NodeIdentity::generate("hub-disp-b").unwrap(),
            TrustStore::allow_pairing_tofu(),
            QuicConfig::default(),
        )
        .unwrap();

        let (sa, sb) = tokio::join!(node_a.accept(), node_b.connect(addr_a));
        let (_mock_a, bundle_a) = MockPlatform::create();
        let (services_a, rx_a) = split_platform_bundle(bundle_a).unwrap();
        let mut cfg_a = HubConfig::new(Edge::Right, std::env::temp_dir());
        cfg_a.poll_local_clipboard = false;
        let mut hub_a = DeskHubRuntime::spawn(dev_a.clone(), services_a, rx_a, cfg_a).unwrap();

        let (_mock_b, bundle_b) = MockPlatform::create();
        let (services_b, rx_b) = split_platform_bundle(bundle_b).unwrap();
        let mut cfg_b = HubConfig::new(Edge::Left, std::env::temp_dir());
        cfg_b.poll_local_clipboard = false;
        let hub_b = DeskHubRuntime::spawn(dev_b.clone(), services_b, rx_b, cfg_b).unwrap();

        hub_a
            .send(HubCommand::AddPeer {
                session: sa.unwrap().unwrap(),
                preferred_edge: Some(Edge::Right),
                origin_mm: None,
            })
            .unwrap();
        hub_b
            .send(HubCommand::AddPeer {
                session: sb.unwrap(),
                preferred_edge: Some(Edge::Left),
                origin_mm: None,
            })
            .unwrap();

        assert_eq!(hub_a.client().list_peers().await.unwrap().len(), 1);
        assert_eq!(hub_b.client().list_peers().await.unwrap().len(), 1);

        // Drain initial notifications on hub_a before hot-plugging hub_b's display.
        while hub_a.notifications.try_recv().is_ok() {}

        // Hot-plug a 32" 6K external monitor on hub_b.
        let hotplugged = DisplaySpec::from_diagonal_inches(6016, 3384, 32.0, 2.0);
        hub_b.client().update_local_display(hotplugged).unwrap();

        // hub_b's local state immediately reflects the hot-plugged monitor.
        let b_local = hub_b.client().local_state().await.unwrap();
        assert_eq!(b_local.device.display, hotplugged);

        // hub_a receives DisplayMetricsUpdated, emits LayoutChanged, and updates peer_b's display live.
        let mut saw_updated_layout = false;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while tokio::time::Instant::now() < deadline {
            if let Ok(Some(HubNotification::LayoutChanged(peers))) =
                tokio::time::timeout(Duration::from_millis(200), hub_a.notifications.recv()).await
                && peers
                    .iter()
                    .any(|p| p.device.id == dev_b.id && p.device.display == hotplugged)
            {
                saw_updated_layout = true;
                break;
            }
        }
        assert!(
            saw_updated_layout,
            "hub_a must emit LayoutChanged with hot-plugged peer DisplaySpec without dropping session"
        );

        let peers_a = hub_a.client().list_peers().await.unwrap();
        assert_eq!(peers_a.len(), 1);
        assert!(peers_a[0].connected);
        assert_eq!(peers_a[0].device.display, hotplugged);

        // Diagnostics records display updates on both ends + tracks RTT and flight events.
        let diag_a = hub_a.client().diagnostics().await.unwrap();
        let diag_b = hub_b.client().diagnostics().await.unwrap();
        assert!(diag_a.counters.display_updates >= 1);
        assert!(diag_b.counters.display_updates >= 1);
        assert_eq!(diag_a.peer_rtt.len(), 1);

        node_a.close("done");
        node_b.close("done");
        let _ = hub_a.shutdown().await;
        let _ = hub_b.shutdown().await;
    }

    fn bind_test_node(dev: &DeviceInfo) -> QuicNode {
        QuicNode::bind(
            SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
            dev.clone(),
            NodeIdentity::generate(dev.id.as_str()).unwrap(),
            TrustStore::allow_pairing_tofu(),
            QuicConfig::default(),
        )
        .unwrap()
    }

    mod focus_contract;
    mod mesh;
    mod path_upgrade;
    mod privacy_curtain;
    mod revocation;

    #[tokio::test]
    async fn host_heartbeat_modifier_sync_and_flight_recorder_counters_work_end_to_end() {
        let dev_a = make_device("hub-sync-a", Platform::Windows, 2560, 1440, 27.0);
        let dev_b = make_device("hub-sync-b", Platform::Windows, 2560, 1440, 27.0);

        let node_a = bind_test_node(&dev_a);
        let addr_a = node_a.local_addr().unwrap();
        let node_b = bind_test_node(&dev_b);

        let (sa, sb) = tokio::join!(node_a.accept(), node_b.connect(addr_a));
        let (mock_a, bundle_a) = MockPlatform::create();
        let (services_a, rx_a) = split_platform_bundle(bundle_a).unwrap();
        let mut cfg_a = HubConfig::new(Edge::Right, std::env::temp_dir());
        cfg_a.poll_local_clipboard = false;
        cfg_a.heartbeat_interval = Duration::from_millis(30);
        let hub_a = DeskHubRuntime::spawn(dev_a.clone(), services_a, rx_a, cfg_a).unwrap();

        let (mock_b, bundle_b) = MockPlatform::create();
        let (services_b, rx_b) = split_platform_bundle(bundle_b).unwrap();
        let mut cfg_b = HubConfig::new(Edge::Left, std::env::temp_dir());
        cfg_b.poll_local_clipboard = false;
        cfg_b.heartbeat_interval = Duration::from_millis(30);
        let hub_b = DeskHubRuntime::spawn(dev_b.clone(), services_b, rx_b, cfg_b).unwrap();

        let sa = sa.unwrap().unwrap();
        let sa_warp = sa.clone();
        hub_a
            .send(HubCommand::AddPeer {
                session: sa,
                preferred_edge: Some(Edge::Right),
                origin_mm: None,
            })
            .unwrap();
        hub_b
            .send(HubCommand::AddPeer {
                session: sb.unwrap(),
                preferred_edge: Some(Edge::Left),
                origin_mm: None,
            })
            .unwrap();

        assert_eq!(hub_a.client().list_peers().await.unwrap().len(), 1);
        assert_eq!(hub_b.client().list_peers().await.unwrap().len(), 1);

        // Focus B from A and hold ShiftLeft on A -> propagates to B.
        hub_a
            .send(HubCommand::FocusDevice {
                target: dev_b.id.clone(),
            })
            .unwrap();
        let _ = hub_a.client().local_state().await.unwrap();
        mock_a.emit_event(PlatformEvent::Key {
            code: KeyCode::ShiftLeft,
            state: KeyState::Down,
            now_ms: 10,
        });

        let mut shift_down = false;
        for _ in 0..50 {
            if mock_b.held_keys().contains(&KeyCode::ShiftLeft) {
                shift_down = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(shift_down, "ShiftLeft must reach peer B");

        // Artificially inject a drifted AltLeft directly on B's injector.
        mock_b.key(KeyCode::AltLeft, KeyState::Down).unwrap();
        assert!(mock_b.held_keys().contains(&KeyCode::AltLeft));

        // Host A's periodic heartbeat ModifierSync heals AltLeft on B while preserving ShiftLeft!
        let mut healed_by_hb = false;
        for _ in 0..50 {
            let held = mock_b.held_keys();
            if !held.contains(&KeyCode::AltLeft) && held.contains(&KeyCode::ShiftLeft) {
                healed_by_hb = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
        assert!(
            healed_by_hb,
            "periodic host ModifierSync must heal drifted AltLeft while keeping ShiftLeft held"
        );

        // Send valid warp seq=10 then stale warp seq=5; verify stale_warps_dropped counter increments.
        sa_warp
            .send_datagram(&DatagramFrame::PointerWarp {
                seq: 10,
                x_px: 300.0,
                y_px: 200.0,
            })
            .unwrap();
        tokio::time::sleep(Duration::from_millis(15)).await;
        sa_warp
            .send_datagram(&DatagramFrame::PointerWarp {
                seq: 5,
                x_px: 10.0,
                y_px: 10.0,
            })
            .unwrap();
        tokio::time::sleep(Duration::from_millis(25)).await;

        let diag_b = hub_b.client().diagnostics().await.unwrap();
        assert!(diag_b.counters.modifier_healings >= 1);
        assert!(diag_b.counters.datagrams_rx >= 2);
        assert_eq!(diag_b.counters.stale_warps_dropped, 1);

        node_a.close("done");
        node_b.close("done");
        let _ = hub_a.shutdown().await;
        let _ = hub_b.shutdown().await;
    }

    #[tokio::test]
    async fn glare_tie_breaker_converges_deterministically_in_both_arrival_orders() {
        let dev_a = make_device("glare-a", Platform::Windows, 2560, 1440, 27.0);
        let dev_b = make_device("glare-b", Platform::MacOs, 2560, 1440, 27.0);
        let node_a = bind_test_node(&dev_a);
        let node_b = bind_test_node(&dev_b);
        let addr_a = node_a.local_addr().unwrap();
        let addr_b = node_b.local_addr().unwrap();

        let (_mock_a, bundle_a) = MockPlatform::create();
        let (services_a, rx_a) = split_platform_bundle(bundle_a).unwrap();
        let mut cfg_a = HubConfig::new(Edge::Right, std::env::temp_dir());
        cfg_a.poll_local_clipboard = false;
        let hub_a = DeskHubRuntime::spawn(dev_a.clone(), services_a, rx_a, cfg_a).unwrap();

        let (_mock_b, bundle_b) = MockPlatform::create();
        let (services_b, rx_b) = split_platform_bundle(bundle_b).unwrap();
        let mut cfg_b = HubConfig::new(Edge::Left, std::env::temp_dir());
        cfg_b.poll_local_clipboard = false;
        let hub_b = DeskHubRuntime::spawn(dev_b.clone(), services_b, rx_b, cfg_b).unwrap();

        for inbound_first in [false, true] {
            let ((a_out, b_in), (b_out, a_in)) = tokio::join!(
                async { tokio::join!(node_a.connect(addr_b), node_b.accept()) },
                async { tokio::join!(node_b.connect(addr_a), node_a.accept()) },
            );
            let (a_out, b_in) = (a_out.unwrap(), b_in.unwrap().unwrap());
            let (b_out, a_in) = (b_out.unwrap(), a_in.unwrap().unwrap());

            let (a1, a2, b1, b2) = if inbound_first {
                (a_in, a_out, b_in, b_out)
            } else {
                (a_out, a_in, b_out, b_in)
            };
            hub_a
                .send(HubCommand::AddPeer {
                    session: a1,
                    preferred_edge: Some(Edge::Right),
                    origin_mm: None,
                })
                .unwrap();
            hub_b
                .send(HubCommand::AddPeer {
                    session: b1,
                    preferred_edge: Some(Edge::Left),
                    origin_mm: None,
                })
                .unwrap();
            hub_a
                .send(HubCommand::AddPeer {
                    session: a2,
                    preferred_edge: Some(Edge::Right),
                    origin_mm: None,
                })
                .unwrap();
            hub_b
                .send(HubCommand::AddPeer {
                    session: b2,
                    preferred_edge: Some(Edge::Left),
                    origin_mm: None,
                })
                .unwrap();

            tokio::time::sleep(Duration::from_millis(60)).await;

            // Both hubs must retain exactly one live session and complete bidirectional RPCs.
            assert_eq!(hub_a.client().list_peers().await.unwrap().len(), 1);
            assert_eq!(hub_b.client().list_peers().await.unwrap().len(), 1);
            hub_a.client().remote_state(dev_b.id.clone()).await.unwrap();
            hub_b.client().remote_state(dev_a.id.clone()).await.unwrap();

            // Canonical winner: "glare-a" < "glare-b" => A holds outbound, B holds inbound.
            let diag_a = hub_a.client().diagnostics().await.unwrap();
            let diag_b = hub_b.client().diagnostics().await.unwrap();
            assert!(diag_a.peer_rtt[0].is_outbound, "glare-a must keep outbound winner");
            assert!(!diag_b.peer_rtt[0].is_outbound, "glare-b must keep inbound winner");
            assert!(diag_a.counters.glare_tie_breaks_resolved >= 1);

            // Clean up between rounds.
            hub_a
                .send(HubCommand::RemovePeer {
                    device_id: dev_b.id.clone(),
                })
                .unwrap();
            hub_b
                .send(HubCommand::RemovePeer {
                    device_id: dev_a.id.clone(),
                })
                .unwrap();
            for _ in 0..40 {
                if hub_a.client().list_peers().await.unwrap().is_empty()
                    && hub_b.client().list_peers().await.unwrap().is_empty()
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        }

        node_a.close("done");
        node_b.close("done");
        let _ = hub_a.shutdown().await;
        let _ = hub_b.shutdown().await;
    }

    #[tokio::test]
    async fn remote_diagnostics_and_unbezel_logs_respect_peer_isolation() {
        let dev_a = make_device("diag-mac", Platform::MacOs, 2560, 1440, 27.0);
        let dev_b = make_device("diag-win", Platform::Windows, 2560, 1440, 27.0);

        let node_a = bind_test_node(&dev_a);
        let addr_a = node_a.local_addr().unwrap();
        let node_b = bind_test_node(&dev_b);

        let (sa, sb) = tokio::join!(node_a.accept(), node_b.connect(addr_a));
        let (_mock_a, bundle_a) = MockPlatform::create();
        let (services_a, rx_a) = split_platform_bundle(bundle_a).unwrap();
        let mut cfg_a = HubConfig::new(Edge::Right, std::env::temp_dir());
        cfg_a.poll_local_clipboard = false;
        let hub_a = DeskHubRuntime::spawn(dev_a.clone(), services_a, rx_a, cfg_a).unwrap();

        let (_mock_b, bundle_b) = MockPlatform::create();
        let (services_b, rx_b) = split_platform_bundle(bundle_b).unwrap();
        let store_b = Arc::new(UnbezelLogStore::in_memory_only());
        store_b.record("perf", "input", "synthetic perf sample for diagnostics test");
        let mut cfg_b = HubConfig::new(Edge::Left, std::env::temp_dir());
        cfg_b.poll_local_clipboard = false;
        cfg_b.log_store = Some(Arc::clone(&store_b));
        let hub_b = DeskHubRuntime::spawn(dev_b.clone(), services_b, rx_b, cfg_b).unwrap();

        hub_a
            .send(HubCommand::AddPeer {
                session: sa.unwrap().unwrap(),
                preferred_edge: Some(Edge::Right),
                origin_mm: None,
            })
            .unwrap();
        hub_b
            .send(HubCommand::AddPeer {
                session: sb.unwrap(),
                preferred_edge: Some(Edge::Left),
                origin_mm: None,
            })
            .unwrap();
        assert_eq!(hub_a.client().list_peers().await.unwrap().len(), 1);
        assert_eq!(hub_b.client().list_peers().await.unwrap().len(), 1);
        // Allow the v3 capability probe frame to settle before requesting diagnostics.
        tokio::time::sleep(Duration::from_millis(30)).await;

        // Personal peer is allowed to pull Unbezel-only diagnostics & logs without file_read/exec.
        let resp = hub_a
            .client()
            .remote_diagnostics(dev_b.id.clone(), true, 50)
            .await
            .unwrap();
        assert!(resp.ok, "personal peer diagnostics must succeed: {resp:?}");
        let snap: DiagnosticsSnapshot =
            serde_json::from_str(resp.diagnostics_json.as_deref().unwrap()).unwrap();
        assert_eq!(snap.local_device_id, "diag-win");
        assert!(
            resp.logs
                .iter()
                .any(|e| e.message.contains("synthetic perf sample")),
            "remote logs must include Unbezel-only entries"
        );

        // Downgrading a live session to table-only must also stop diagnostics.
        hub_b
            .client()
            .set_peer_policy(
                dev_a.id.clone(),
                PeerAccessPolicy::for_relation(unbezel_proto::PeerRelation::CircleMember),
            )
            .unwrap();
        let _ = hub_b.client().local_state().await.unwrap();

        let member_resp = hub_a
            .client()
            .remote_diagnostics(dev_b.id.clone(), true, 50)
            .await
            .unwrap();
        assert!(!member_resp.ok);
        assert!(member_resp.diagnostics_json.is_none());
        assert!(member_resp.logs.is_empty());

        node_a.close("done");
        node_b.close("done");
        let _ = hub_a.shutdown().await;
        let _ = hub_b.shutdown().await;
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn remote_diagnostics_bounds_wire_size_ignores_spoofing_and_guards_legacy_v3() {
        let dev_a = make_device("diag-ctrl", Platform::MacOs, 2560, 1440, 27.0);
        let dev_b = make_device("diag-big", Platform::Windows, 2560, 1440, 27.0);
        let dev_c = make_device("diag-spoof", Platform::Linux, 1920, 1080, 24.0);
        let dev_d = make_device("diag-slow", Platform::Linux, 1920, 1080, 24.0);

        let node_a = bind_test_node(&dev_a);
        let addr_a = node_a.local_addr().unwrap();
        let node_b = bind_test_node(&dev_b);
        let node_c = bind_test_node(&dev_c);
        let node_d = bind_test_node(&dev_d);

        let (sa_b, sb) = tokio::join!(node_a.accept(), node_b.connect(addr_a));
        let (sa_c, sc) = tokio::join!(node_a.accept(), node_c.connect(addr_a));
        let (sa_d, sd) = tokio::join!(node_a.accept(), node_d.connect(addr_a));
        let sa_b = sa_b.unwrap().unwrap();
        let sb = sb.unwrap();
        let sa_c = sa_c.unwrap().unwrap();
        let sc_raw = sc.unwrap();
        let sa_d = sa_d.unwrap().unwrap();
        let sd_raw = sd.unwrap();

        let (_mock_a, bundle_a) = MockPlatform::create();
        let (services_a, rx_a) = split_platform_bundle(bundle_a).unwrap();
        let mut cfg_a = HubConfig::new(Edge::Right, std::env::temp_dir());
        cfg_a.poll_local_clipboard = false;
        let hub_a = DeskHubRuntime::spawn(dev_a.clone(), services_a, rx_a, cfg_a).unwrap();

        let (_mock_b, bundle_b) = MockPlatform::create();
        let (services_b, rx_b) = split_platform_bundle(bundle_b).unwrap();
        let store_b = Arc::new(UnbezelLogStore::in_memory_only());
        // Fill 500 max-length Chinese log entries (> 1.5 MiB uncompressed UTF-8).
        for i in 0..500 {
            let msg = format!("第{i:03}条日志-{}", "汉".repeat(1000));
            store_b.record("perf", "input", msg);
        }
        let mut cfg_b = HubConfig::new(Edge::Left, std::env::temp_dir());
        cfg_b.poll_local_clipboard = false;
        cfg_b.log_store = Some(Arc::clone(&store_b));
        let hub_b = DeskHubRuntime::spawn(dev_b.clone(), services_b, rx_b, cfg_b).unwrap();

        // Connect B (modern), C (legacy v3 / attacker), and D (raw diagnostics peer).
        hub_a
            .send(HubCommand::AddPeer {
                session: sa_b,
                preferred_edge: Some(Edge::Right),
                origin_mm: None,
            })
            .unwrap();
        hub_b
            .send(HubCommand::AddPeer {
                session: sb,
                preferred_edge: Some(Edge::Left),
                origin_mm: None,
            })
            .unwrap();
        hub_a
            .send(HubCommand::AddPeer {
                session: sa_c,
                preferred_edge: Some(Edge::Bottom),
                origin_mm: None,
            })
            .unwrap();
        hub_a
            .send(HubCommand::AddPeer {
                session: sa_d,
                preferred_edge: Some(Edge::Top),
                origin_mm: None,
            })
            .unwrap();

        // 1. Immediate query right after AddPeer (0ms sleep!) succeeds cleanly thanks to bounded
        //    capability negotiation grace, and trims oversized logs to <= 256 KiB.
        let big_resp = hub_a
            .client()
            .remote_diagnostics(dev_b.id.clone(), true, 500)
            .await
            .unwrap();
        assert!(big_resp.ok);
        let wire_len = unbezel_proto::encode_frame(&ControlMessage::DiagnosticsResponse(Box::new(
            big_resp.clone(),
        )))
        .unwrap()
        .len();
        assert!(
            wire_len <= MAX_DIAG_RESPONSE_BYTES,
            "diagnostics frame must stay within 256 KiB budget, got {wire_len}"
        );
        let snap: DiagnosticsSnapshot =
            serde_json::from_str(big_resp.diagnostics_json.as_deref().unwrap()).unwrap();
        assert_eq!(snap.local_device_id, "diag-big");
        assert!(
            big_resp
                .logs
                .iter()
                .any(|e| e.message.starts_with("第499条日志")),
            "bounded trimming must retain the newest log entries"
        );
        assert!(
            !big_resp
                .logs
                .iter()
                .any(|e| e.message.starts_with("第000条日志")),
            "bounded trimming must drop oldest entries to stay under 256 KiB"
        );

        // 2. Legacy v3 peer C (never sent DIAG_CAP_PROBE): returns platform_unsupported without
        //    sending DiagnosticsRequest over the wire or disconnecting peer C.
        let legacy_err = hub_a
            .client()
            .remote_diagnostics(dev_c.id.clone(), true, 50)
            .await
            .unwrap_err();
        assert!(
            legacy_err.contains("platform_unsupported"),
            "expected platform_unsupported for legacy peer, got: {legacy_err}"
        );
        assert_eq!(hub_a.client().list_peers().await.unwrap().len(), 3);

        // 3. Synchronized in-flight spoofing test: peer D advertises diagnostics capability, hub A
        //    starts an in-flight request to D, D observes the exact `request_id` on the wire, then
        //    attacker C sends a forged DiagnosticsResponse for that exact `request_id` WHILE the
        //    request is pending. Hub A MUST ignore C's forgery and resolve only on D's real reply.
        sd_raw
            .send_control(&ControlMessage::TableSyncRequest {
                circle_id: DIAG_CAP_PROBE.to_owned(),
            })
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(25)).await;
        let client_a = hub_a.client();
        let target_d = dev_d.id.clone();
        let mut inflight = tokio::spawn(async move {
            client_a.remote_diagnostics(target_d, false, 0).await
        });
        let req_id = tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                if let Some(ControlMessage::DiagnosticsRequest { request_id, .. }) =
                    sd_raw.recv_control().await.unwrap()
                {
                    break request_id;
                }
            }
        })
        .await
        .expect("peer D must receive DiagnosticsRequest");

        // Attacker C injects forged response with exact in-flight `req_id`.
        sc_raw
            .send_control(&ControlMessage::DiagnosticsResponse(Box::new(
                RemoteDiagnosticsResponse {
                    request_id: req_id,
                    ok: true,
                    denial_reason: None,
                    error: None,
                    diagnostics_json: Some("{\"local_device_id\":\"SPOOFED\"}".to_owned()),
                    logs: Vec::new(),
                },
            )))
            .await
            .unwrap();
        // Confirm hub A did NOT accept C's spoofed reply.
        assert!(
            tokio::time::timeout(Duration::from_millis(40), &mut inflight)
                .await
                .is_err(),
            "in-flight diagnostics RPC must ignore spoofed response from another peer"
        );
        // Now peer D sends the genuine response for `req_id`.
        sd_raw
            .send_control(&ControlMessage::DiagnosticsResponse(Box::new(
                RemoteDiagnosticsResponse {
                    request_id: req_id,
                    ok: true,
                    denial_reason: None,
                    error: None,
                    diagnostics_json: Some("{\"local_device_id\":\"REAL_D\"}".to_owned()),
                    logs: Vec::new(),
                },
            )))
            .await
            .unwrap();
        let real_resp = inflight.await.unwrap().unwrap();
        assert_eq!(
            real_resp.diagnostics_json.as_deref(),
            Some("{\"local_device_id\":\"REAL_D\"}")
        );
        assert_eq!(hub_a.client().list_peers().await.unwrap().len(), 3);

        node_a.close("done");
        node_b.close("done");
        node_c.close("done");
        node_d.close("done");
        let _ = hub_a.shutdown().await;
        let _ = hub_b.shutdown().await;
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn entry_warp_dedup_prevents_snapback_and_post_leave_reacquire() {
        let dev_a = make_device("warp-win", Platform::Windows, 1920, 1080, 24.0);
        let dev_b = make_device("warp-mac", Platform::MacOs, 1440, 900, 14.0);
        let dev_legacy = make_device("warp-legacy", Platform::MacOs, 1440, 900, 14.0);

        let node_a = bind_test_node(&dev_a);
        let addr_a = node_a.local_addr().unwrap();
        let node_b = bind_test_node(&dev_b);
        let node_legacy = bind_test_node(&dev_legacy);

        let (sa, sb) = tokio::join!(node_a.accept(), node_b.connect(addr_a));
        let (sa_leg, s_leg) = tokio::join!(node_a.accept(), node_legacy.connect(addr_a));
        let sa = sa.unwrap().unwrap();
        let sa_raw = sa.clone();
        let sa_leg = sa_leg.unwrap().unwrap();
        let s_leg_raw = s_leg.unwrap();

        let (_mock_a, bundle_a) = MockPlatform::create();
        let (services_a, rx_a) = split_platform_bundle(bundle_a).unwrap();
        let mut cfg_a = HubConfig::new(Edge::Right, std::env::temp_dir());
        cfg_a.poll_local_clipboard = false;
        let hub_a = DeskHubRuntime::spawn(dev_a.clone(), services_a, rx_a, cfg_a).unwrap();

        let (mock_b, bundle_b) = MockPlatform::create();
        let (services_b, rx_b) = split_platform_bundle(bundle_b).unwrap();
        let mut cfg_b = HubConfig::new(Edge::Left, std::env::temp_dir());
        cfg_b.poll_local_clipboard = false;
        cfg_b.device_mode = DeviceMode::Shared;
        let hub_b = DeskHubRuntime::spawn(dev_b.clone(), services_b, rx_b, cfg_b).unwrap();

        hub_a
            .send(HubCommand::AddPeer {
                session: sa,
                preferred_edge: Some(Edge::Right),
                origin_mm: None,
            })
            .unwrap();
        hub_b
            .send(HubCommand::AddPeer {
                session: sb.unwrap(),
                preferred_edge: Some(Edge::Left),
                origin_mm: None,
            })
            .unwrap();
        hub_a
            .send(HubCommand::AddPeer {
                session: sa_leg,
                preferred_edge: Some(Edge::Bottom),
                origin_mm: None,
            })
            .unwrap();
        assert_eq!(hub_b.client().list_peers().await.unwrap().len(), 1);
        tokio::time::sleep(Duration::from_millis(30)).await;

        // 1. Warp-first (gen=1), then deltas +80px, then late FocusEnter(gen=1) -> NO snapback!
        sa_raw
            .send_datagram(&DatagramFrame::PointerWarp {
                seq: 1,
                x_px: 0.0,
                y_px: 450.0,
            })
            .unwrap();
        tokio::time::sleep(Duration::from_millis(15)).await;
        sa_raw
            .send_datagram(&DatagramFrame::PointerDelta {
                seq: 2,
                dx: 80.0,
                dy: 10.0,
            })
            .unwrap();
        tokio::time::sleep(Duration::from_millis(20)).await;
        sa_raw
            .send_control(&ControlMessage::FocusEnter {
                target: dev_b.id.clone(),
                entry_x_px: 0.0,
                entry_y_px: 450.0,
                generation: 1,
            })
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(25)).await;
        let (x1, y1) = mock_b.cursor_position();
        assert!(
            (x1 - 80.0).abs() < 1.0 && (y1 - 460.0).abs() < 1.0,
            "late FocusEnter(gen=1) must not snap back, got ({x1}, {y1})"
        );

        // 2. FocusLeave(gen=1) -> rapid re-entry FocusEnter(gen=3) first -> deltas -> delayed
        //    PointerWarp(seq=3) -> NO snapback!
        sa_raw
            .send_control(&ControlMessage::FocusLeave {
                target: dev_b.id.clone(),
                generation: 1,
            })
            .await
            .unwrap();
        sa_raw
            .send_control(&ControlMessage::FocusEnter {
                target: dev_b.id.clone(),
                entry_x_px: 10.0,
                entry_y_px: 200.0,
                generation: 3,
            })
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(15)).await;
        sa_raw
            .send_datagram(&DatagramFrame::PointerDelta {
                seq: 3,
                dx: 50.0,
                dy: 0.0,
            })
            .unwrap();
        tokio::time::sleep(Duration::from_millis(15)).await;
        sa_raw
            .send_datagram(&DatagramFrame::PointerWarp {
                seq: 3,
                x_px: 10.0,
                y_px: 200.0,
            })
            .unwrap();
        tokio::time::sleep(Duration::from_millis(20)).await;
        let (x2, y2) = mock_b.cursor_position();
        assert!(
            (x2 - 60.0).abs() < 1.0 && (y2 - 200.0).abs() < 1.0,
            "delayed PointerWarp(seq=3) after FocusEnter(gen=3)+deltas must not snap back, got ({x2}, {y2})"
        );

        // 3. FocusLeave(gen=5) followed by delayed PointerWarp(seq=5), delayed PointerDelta, and
        //    delayed Scroll -> cursor must NOT move and control lease must stay released!
        sa_raw
            .send_control(&ControlMessage::FocusLeave {
                target: dev_b.id.clone(),
                generation: 5,
            })
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(15)).await;
        sa_raw
            .send_datagram(&DatagramFrame::PointerWarp {
                seq: 5,
                x_px: 500.0,
                y_px: 500.0,
            })
            .unwrap();
        sa_raw
            .send_datagram(&DatagramFrame::PointerDelta {
                seq: 6,
                dx: 45.0,
                dy: -15.0,
            })
            .unwrap();
        sa_raw
            .send_datagram(&DatagramFrame::Scroll {
                seq: 7,
                dx: 0.0,
                dy: 120.0,
            })
            .unwrap();
        tokio::time::sleep(Duration::from_millis(25)).await;
        let (x3, y3) = mock_b.cursor_position();
        assert!(
            (x3 - 60.0).abs() < 1.0 && (y3 - 200.0).abs() < 1.0,
            "delayed warp/motion after FocusLeave(gen=5) must be ignored, got ({x3}, {y3})"
        );
        assert!(
            !mock_b
                .injected_actions()
                .iter()
                .any(|a| matches!(a, unbezel_platform::mock::InjectedAction::Scroll(..))),
            "delayed Scroll after FocusLeave(gen=5) must never be injected"
        );

        // 4. Rapid re-entry where newer PointerWarp(seq=7) arrives BEFORE obsolete FocusLeave(gen=5):
        //    stale FocusLeave(5) must NOT release gen-7's held key or active lease!
        sa_raw
            .send_datagram(&DatagramFrame::PointerWarp {
                seq: 7,
                x_px: 100.0,
                y_px: 100.0,
            })
            .unwrap();
        tokio::time::sleep(Duration::from_millis(15)).await;
        sa_raw
            .send_control(&ControlMessage::Key {
                code: unbezel_proto::KeyCode::KeyA,
                state: unbezel_proto::KeyState::Down,
            })
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(15)).await;
        assert!(mock_b.held_keys().contains(&unbezel_proto::KeyCode::KeyA));
        // Obsolete leave for gen=5 arrives late on Lane-2:
        sa_raw
            .send_control(&ControlMessage::FocusLeave {
                target: dev_b.id.clone(),
                generation: 5,
            })
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(
            mock_b.held_keys().contains(&unbezel_proto::KeyCode::KeyA),
            "obsolete FocusLeave(gen=5) must not release active gen=7 held keys"
        );
        // Subsequent motion & duplicate FocusEnter(7) keep working smoothly:
        sa_raw
            .send_datagram(&DatagramFrame::PointerDelta {
                seq: 8,
                dx: 25.0,
                dy: 5.0,
            })
            .unwrap();
        tokio::time::sleep(Duration::from_millis(15)).await;
        sa_raw
            .send_control(&ControlMessage::FocusEnter {
                target: dev_b.id.clone(),
                entry_x_px: 100.0,
                entry_y_px: 100.0,
                generation: 7,
            })
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(20)).await;
        let (x4, y4) = mock_b.cursor_position();
        assert!(
            (x4 - 125.0).abs() < 1.0 && (y4 - 105.0).abs() < 1.0,
            "gen=7 motion & FocusEnter dedup must remain intact after obsolete FocusLeave(5), got ({x4}, {y4})"
        );

        // 5. Mixed-version legacy peer (never sent ENTRY_WARP_CAP_PROBE) receives FocusEnter ONLY
        //    (no companion Lane-1 PointerWarp datagram).
        hub_a
            .send(HubCommand::FocusDevice {
                target: dev_legacy.id.clone(),
            })
            .unwrap();
        let got_focus_enter = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if let Some(ControlMessage::FocusEnter { .. }) =
                    s_leg_raw.recv_control().await.unwrap()
                {
                    break true;
                }
            }
        })
        .await
        .expect("legacy peer must receive FocusEnter");
        assert!(got_focus_enter);
        let legacy_got_warp = tokio::time::timeout(Duration::from_millis(80), async {
            loop {
                match s_leg_raw.recv_datagram().await {
                    Ok(DatagramFrame::PointerWarp { .. }) => break true,
                    Ok(_) => {}
                    Err(_) => break false,
                }
            }
        })
        .await
        .unwrap_or(false);
        assert!(
            !legacy_got_warp,
            "legacy v3 receiver must not receive companion Lane-1 PointerWarp"
        );

        let diag_b = hub_b.client().diagnostics().await.unwrap();
        assert!(diag_b.counters.pointer_rx_frames >= 3);
        assert_eq!(diag_b.counters.stale_warps_dropped, 0);

        node_a.close("done");
        node_b.close("done");
        node_legacy.close("done");
        let _ = hub_a.shutdown().await;
        let _ = hub_b.shutdown().await;
    }

    async fn assert_no_legacy_space_sync(session: &PeerSession) {
        let _ = tokio::time::timeout(Duration::from_millis(80), async {
            while let Ok(Some(message)) = session.recv_control().await {
                assert!(!matches!(message, ControlMessage::SpaceSync(_)));
            }
        })
        .await;
    }

    fn spawn_space_hub(device: &DeviceInfo, edge: Edge) -> DeskHubHandle {
        let (_, bundle) = MockPlatform::create();
        let (services, rx) = split_platform_bundle(bundle).unwrap();
        let mut cfg = HubConfig::new(edge, std::env::temp_dir());
        cfg.poll_local_clipboard = false;
        DeskHubRuntime::spawn(device.clone(), services, rx, cfg).unwrap()
    }

    #[tokio::test]
    async fn space_sync_negotiates_capability_delivers_verified_fingerprint_and_skips_legacy_v3() {
        use unbezel_proto::SpaceAttestation;

        let dev_a = make_device("space-a", Platform::MacOs, 2560, 1440, 27.0);
        let dev_b = make_device("space-b", Platform::Windows, 2560, 1440, 27.0);
        let dev_legacy = make_device("space-legacy", Platform::Linux, 1920, 1080, 24.0);

        let node_a = bind_test_node(&dev_a);
        let addr_a = node_a.local_addr().unwrap();
        let expected_a_full_fp = node_a.fingerprint().full_hex();
        let node_b = bind_test_node(&dev_b);
        let node_legacy = bind_test_node(&dev_legacy);

        let (sa_b, sb) = tokio::join!(node_a.accept(), node_b.connect(addr_a));
        let (sa_leg, s_leg) = tokio::join!(node_a.accept(), node_legacy.connect(addr_a));
        let sa_b = sa_b.unwrap().unwrap();
        let sb = sb.unwrap();
        let sa_leg = sa_leg.unwrap().unwrap();
        let s_leg_raw = s_leg.unwrap();

        let mut hub_a = spawn_space_hub(&dev_a, Edge::Right);
        let mut hub_b = spawn_space_hub(&dev_b, Edge::Left);
        for (hub, session, edge) in [
            (&hub_a, sa_b, Edge::Right),
            (&hub_b, sb, Edge::Left),
            (&hub_a, sa_leg, Edge::Bottom),
        ] {
            hub.send(HubCommand::AddPeer {
                session,
                preferred_edge: Some(edge),
                origin_mm: None,
            })
            .unwrap();
        }

        // Wait for hub_a to observe SpaceSyncReady for modern peer B.
        let ready = tokio::time::timeout(Duration::from_secs(2), async {
            while let Some(n) = hub_a.notifications.recv().await {
                if matches!(n, HubNotification::SpaceSyncReady { ref peer_id } if *peer_id == dev_b.id)
                {
                    return true;
                }
            }
            false
        })
        .await
        .unwrap_or(false);
        assert!(ready, "hub_a must emit SpaceSyncReady for modern peer B");

        let msg = SpaceSyncMessage {
            attestation: SpaceAttestation {
                space_fp: "SP-AAAA-1111".to_owned(),
                space_pubkey_b64: "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=".to_owned(),
                device_fp_hex: expected_a_full_fp.clone(),
                owner_label: "小熊".to_owned(),
                issued_at_ms: 1234,
                signature_b64: "sig".to_owned(),
            },
            personal: None,
        };
        hub_a
            .client()
            .send_space_sync(dev_b.id.clone(), msg.clone())
            .unwrap();
        // Sending to legacy peer (which never sent SPACE_SYNC_CAP_PROBE) must be silently skipped.
        hub_a
            .client()
            .send_space_sync(dev_legacy.id.clone(), msg.clone())
            .unwrap();

        let received = tokio::time::timeout(Duration::from_secs(2), async {
            while let Some(n) = hub_b.notifications.recv().await {
                if let HubNotification::SpaceSyncReceived {
                    from,
                    full_fingerprint_hex,
                    payload,
                } = n
                {
                    return Some((from, full_fingerprint_hex, *payload));
                }
            }
            None
        })
        .await
        .ok()
        .flatten()
        .expect("hub_b must receive SpaceSyncMessage");
        assert_eq!(received.0, dev_a.id);
        assert_eq!(received.1, expected_a_full_fp);
        assert_eq!(received.2, msg);

        assert_no_legacy_space_sync(&s_leg_raw).await;

        node_a.close("done");
        node_b.close("done");
        node_legacy.close("done");
        let _ = hub_a.shutdown().await;
        let _ = hub_b.shutdown().await;
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn incoming_scroll_coalescing_enforces_ordering_caps_conn_gen_and_auth() {
        use unbezel_platform::mock::InjectedAction;
        use unbezel_proto::{ButtonState, MouseButton};

        let local_dev = make_device("scroll-rx-android", Platform::Android, 1080, 2400, 6.5);
        let peer_a = make_device("scroll-tx-mac-a", Platform::MacOs, 1440, 900, 14.0);
        let peer_b = make_device("scroll-tx-mac-b", Platform::MacOs, 1440, 900, 14.0);

        let local_node = bind_test_node(&local_dev);
        let local_addr = local_node.local_addr().unwrap();
        let node_a = bind_test_node(&peer_a);
        let node_b = bind_test_node(&peer_b);

        let (s_local_a, _s_a) = tokio::join!(local_node.accept(), node_a.connect(local_addr));
        let (s_local_b, _s_b) = tokio::join!(local_node.accept(), node_b.connect(local_addr));
        let s_local_a = s_local_a.unwrap().unwrap();
        let s_local_b = s_local_b.unwrap().unwrap();

        let (mock, bundle) = MockPlatform::create();
        let (services, _plat_rx) = split_platform_bundle(bundle).unwrap();
        let mut cfg = HubConfig::new(Edge::Left, std::env::temp_dir());
        cfg.poll_local_clipboard = false;
        let (mut runtime, _client, _cmd_rx, mut wire_rx, _notify_rx) =
            DeskHubRuntime::build(local_dev.clone(), services, cfg).unwrap();

        runtime.add_peer(s_local_a, Some(Edge::Left), None);
        runtime.add_peer(s_local_b, Some(Edge::Right), None);
        let gen_a = runtime.peers.get(&peer_a.id).unwrap().conn_gen;
        let gen_b = runtime.peers.get(&peer_b.id).unwrap().conn_gen;
        let mut denied_policy = runtime.effective_peer_policy(&peer_b.id);
        denied_policy.input_control = false;
        runtime.peer_policies.insert(peer_b.id.clone(), denied_policy);

        // Drain any background probe wire events and feed a deterministic sequence directly.
        while wire_rx.try_recv().is_ok() {}
        let (tx, mut rx) = mpsc::unbounded_channel();
        let send_scroll = |id: &DeviceId, conn_gen: u64, seq: u32, dx: f32, dy: f32| {
            tx.send(PeerWireEvent::Datagram {
                peer_id: id.clone(),
                conn_gen,
                frame: DatagramFrame::Scroll { seq, dx, dy },
            })
            .unwrap();
        };

        // 1. Consecutive same-direction scrolls from peer_a merge into one Scroll(0.2, -1.2).
        send_scroll(&peer_a.id, gen_a, 1, 0.0, -0.3);
        send_scroll(&peer_a.id, gen_a, 2, 0.0, -0.4);
        send_scroll(&peer_a.id, gen_a, 3, 0.2, -0.5);
        // 2. Direction reversal splits into a separate Scroll(0.0, 0.4).
        send_scroll(&peer_a.id, gen_a, 4, 0.0, 0.4);
        // 3. Magnitude cap (> 16.0 units) splits (-10.0) and (-8.0).
        send_scroll(&peer_a.id, gen_a, 5, 0.0, -10.0);
        send_scroll(&peer_a.id, gen_a, 6, 0.0, -8.0);
        // 4. Intervening ControlMessage::MouseButton preserves exact order between scrolls.
        tx.send(PeerWireEvent::Control {
            peer_id: peer_a.id.clone(),
            conn_gen: gen_a,
            msg: ControlMessage::MouseButton {
                button: MouseButton::Left,
                state: ButtonState::Down,
            },
        })
        .unwrap();
        send_scroll(&peer_a.id, gen_a, 7, 0.0, -1.0);
        // 5. Stale conn_gen from peer_a must be dropped and must not merge into gen_a.
        send_scroll(&peer_a.id, gen_a.wrapping_sub(1), 8, 0.0, -5.0);
        // 6. Unauthorized peer_b scroll must be dropped and must not merge with peer_a.
        send_scroll(&peer_b.id, gen_b, 9, 0.0, -3.0);
        // 7. FocusLeave blocks subsequent scroll from peer_a.
        tx.send(PeerWireEvent::Control {
            peer_id: peer_a.id.clone(),
            conn_gen: gen_a,
            msg: ControlMessage::FocusLeave {
                target: local_dev.id.clone(),
                generation: 1,
            },
        })
        .unwrap();
        send_scroll(&peer_a.id, gen_a, 10, 0.0, -4.0);

        while let Ok(ev) = rx.try_recv() {
            let mut current = Some(ev);
            while let Some(item) = current.take() {
                current = runtime.handle_wire_event_coalesced(item, &mut rx).await;
            }
        }

        let actions = mock.injected_actions();
        let assert_scroll = |idx: usize, expected_dx: f32, expected_dy: f32| match actions.get(idx) {
            Some(InjectedAction::Scroll(dx, dy)) => {
                assert!(
                    (dx - expected_dx).abs() < 1e-4 && (dy - expected_dy).abs() < 1e-4,
                    "action[{idx}] expected Scroll({expected_dx}, {expected_dy}), got Scroll({dx}, {dy})"
                );
            }
            other => panic!("action[{idx}] expected Scroll, got {other:?} (all: {actions:?})"),
        };

        assert_eq!(actions.len(), 8, "unexpected injected action sequence: {actions:?}");
        assert_scroll(0, 0.2, -1.2);
        assert_scroll(1, 0.0, 0.4);
        assert_scroll(2, 0.0, -10.0);
        assert_scroll(3, 0.0, -8.0);
        assert_eq!(
            actions[4],
            InjectedAction::MouseButton(MouseButton::Left, ButtonState::Down)
        );
        assert_scroll(5, 0.0, -1.0);
        assert_eq!(
            actions[6],
            InjectedAction::MouseButton(MouseButton::Left, ButtonState::Up)
        );
        assert_eq!(actions[7], InjectedAction::ReleaseAll);

        local_node.close("done");
        node_a.close("done");
        node_b.close("done");
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn remote_window_control_pointer_scroll_keyboard_passthrough_and_release() {
        use unbezel_platform::mock::InjectedAction;
        use unbezel_proto::{ButtonState, KeyCode, KeyState, MouseButton};

        let dev_a = make_device("rw-ctrl-mac", Platform::MacOs, 1920, 1080, 14.0);
        let dev_b = make_device("rw-host-win", Platform::Windows, 2560, 1440, 27.0);

        let node_a = bind_test_node(&dev_a);
        let node_b = bind_test_node(&dev_b);
        let addr_b = node_b.local_addr().unwrap();

        let (sb_res, sa_res) = tokio::join!(node_b.accept(), node_a.connect(addr_b));
        let sa = sa_res.unwrap();
        let sb = sb_res.unwrap().unwrap();

        let (mock_a, bundle_a) = MockPlatform::create();
        let (mock_b, bundle_b) = MockPlatform::create();
        let (services_a, plat_rx_a) = split_platform_bundle(bundle_a).unwrap();
        let (services_b, plat_rx_b) = split_platform_bundle(bundle_b).unwrap();
        let mut cfg_a = HubConfig::new(Edge::Right, std::env::temp_dir());
        cfg_a.poll_local_clipboard = false;
        let mut cfg_b = HubConfig::new(Edge::Left, std::env::temp_dir());
        cfg_b.poll_local_clipboard = false;

        let hub_a = DeskHubRuntime::spawn(dev_a.clone(), services_a, plat_rx_a, cfg_a).unwrap();
        let hub_b = DeskHubRuntime::spawn(dev_b.clone(), services_b, plat_rx_b, cfg_b).unwrap();

        hub_a
            .send(HubCommand::AddPeer {
                session: sa,
                preferred_edge: Some(Edge::Right),
                origin_mm: None,
            })
            .unwrap();
        hub_b
            .send(HubCommand::AddPeer {
                session: sb,
                preferred_edge: Some(Edge::Left),
                origin_mm: None,
            })
            .unwrap();
        tokio::time::sleep(Duration::from_millis(60)).await;

        let client_a = hub_a.client();

        // 1. Enable focused remote-window keyboard passthrough -> MockPlatform switches kb_passthrough ON.
        client_a
            .set_remote_window_control(Some(dev_b.id.clone()), true)
            .unwrap();
        let kb_on = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if mock_a.is_keyboard_passthrough() {
                    return true;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap_or(false);
        assert!(kb_on, "MockPlatform must activate keyboard_passthrough");
        assert!(
            !mock_a.is_capture_locked(),
            "remote window keyboard passthrough must NOT lock/hide local mouse cursor"
        );

        // 2. Real-time absolute pointer move, drag, scroll, hotkey, and OS physical key passthrough.
        client_a
            .remote_window_pointer_move(dev_b.id.clone(), 840.0, 520.0)
            .unwrap();
        client_a
            .remote_window_mouse_button(
                dev_b.id.clone(),
                840.0,
                520.0,
                MouseButton::Left,
                ButtonState::Down,
            )
            .unwrap();
        client_a
            .remote_window_pointer_move(dev_b.id.clone(), 920.0, 610.0)
            .unwrap();
        client_a
            .remote_window_mouse_button(
                dev_b.id.clone(),
                920.0,
                610.0,
                MouseButton::Left,
                ButtonState::Up,
            )
            .unwrap();
        client_a
            .remote_window_scroll(dev_b.id.clone(), 920.0, 610.0, 0.0, -2.0)
            .unwrap();
        client_a
            .remote_window_hotkey(dev_b.id.clone(), vec![KeyCode::AltLeft], KeyCode::Tab)
            .unwrap();
        // Physical Cmd+C on macOS translates cleanly to Ctrl+C on Windows peer.
        mock_a.emit_event(unbezel_platform::PlatformEvent::Key {
            code: KeyCode::MetaLeft,
            state: KeyState::Down,
            now_ms: 100,
        });
        mock_a.emit_event(unbezel_platform::PlatformEvent::Key {
            code: KeyCode::KeyC,
            state: KeyState::Down,
            now_ms: 101,
        });

        // 3. Blur / disable remote window control -> turns kb_passthrough OFF & releases held Ctrl+C!
        tokio::time::sleep(Duration::from_millis(80)).await;
        client_a.set_remote_window_control(None, false).unwrap();

        let verified = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                let actions = mock_b.injected_actions();
                let saw_down = actions.contains(&InjectedAction::MouseButton(
                    MouseButton::Left,
                    ButtonState::Down,
                ));
                let saw_up = actions.contains(&InjectedAction::MouseButton(
                    MouseButton::Left,
                    ButtonState::Up,
                ));
                let saw_scroll = actions
                    .iter()
                    .any(|a| matches!(a, InjectedAction::Scroll(_, dy) if *dy < -1.0));
                let saw_tab = actions.contains(&InjectedAction::Key(KeyCode::Tab, KeyState::Down));
                let saw_ctrl_down =
                    actions.contains(&InjectedAction::Key(KeyCode::ControlLeft, KeyState::Down));
                let saw_ctrl_up =
                    actions.contains(&InjectedAction::Key(KeyCode::ControlLeft, KeyState::Up));
                let saw_c_up = actions.contains(&InjectedAction::Key(KeyCode::KeyC, KeyState::Up));
                let saw_release_all = actions.contains(&InjectedAction::ReleaseAll);
                if saw_down
                    && saw_up
                    && saw_scroll
                    && saw_tab
                    && saw_ctrl_down
                    && saw_ctrl_up
                    && saw_c_up
                    && saw_release_all
                    && !mock_a.is_keyboard_passthrough()
                {
                    return true;
                }
                tokio::time::sleep(Duration::from_millis(15)).await;
            }
        })
        .await
        .unwrap_or(false);
        assert!(
            verified,
            "remote window control actions did not all arrive cleanly; mock_b actions={:?}, kb_passthrough={}",
            mock_b.injected_actions(),
            mock_a.is_keyboard_passthrough()
        );
        let (x, y) = mock_b.cursor_position();
        assert!(
            (x - 920.0).abs() < 1.5 && (y - 610.0).abs() < 1.5,
            "expected remote cursor at (920, 610), got ({x}, {y})"
        );

        node_a.close("done");
        node_b.close("done");
        let _ = hub_a.shutdown().await;
        let _ = hub_b.shutdown().await;
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn remote_window_relative_lock_and_windows_ctrl_alt_del_sas() {
        use unbezel_platform::mock::InjectedAction;
        use unbezel_proto::{KeyCode, KeyState};

        let dev_a = make_device("mac-rel", Platform::MacOs, 1920, 1080, 14.0);
        let dev_b = make_device("win-sas", Platform::Windows, 2560, 1440, 27.0);

        let node_a = bind_test_node(&dev_a);
        let node_b = bind_test_node(&dev_b);
        let addr_b = node_b.local_addr().unwrap();

        let (sb_res, sa_res) = tokio::join!(node_b.accept(), node_a.connect(addr_b));
        let sa = sa_res.unwrap();
        let sb = sb_res.unwrap().unwrap();

        let (mock_a, bundle_a) = MockPlatform::create();
        let (mock_b, bundle_b) = MockPlatform::create();
        let (services_a, rx_a) = split_platform_bundle(bundle_a).unwrap();
        let (services_b, rx_b) = split_platform_bundle(bundle_b).unwrap();

        let mut cfg_a = HubConfig::new(Edge::Right, std::env::temp_dir());
        cfg_a.poll_local_clipboard = false;
        let mut cfg_b = HubConfig::new(Edge::Left, std::env::temp_dir());
        cfg_b.poll_local_clipboard = false;

        let hub_a = DeskHubRuntime::spawn(dev_a.clone(), services_a, rx_a, cfg_a).unwrap();
        let hub_b = DeskHubRuntime::spawn(dev_b.clone(), services_b, rx_b, cfg_b).unwrap();

        hub_a
            .send(HubCommand::AddPeer {
                session: sa,
                preferred_edge: Some(Edge::Right),
                origin_mm: None,
            })
            .unwrap();
        hub_b
            .send(HubCommand::AddPeer {
                session: sb,
                preferred_edge: Some(Edge::Left),
                origin_mm: None,
            })
            .unwrap();
        tokio::time::sleep(Duration::from_millis(60)).await;

        let client_a = hub_a.client();

        // 1. Engage relative pointer lock mode -> locks local cursor & forwards raw PointerDelta.
        client_a
            .set_remote_window_relative_lock(Some(dev_b.id.clone()), true)
            .unwrap();
        let locked = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if mock_a.is_capture_locked() {
                    return true;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap_or(false);
        assert!(locked, "relative pointer lock must engage OS capture lock");

        mock_a.emit_event(unbezel_platform::PlatformEvent::PointerMove {
            x_px: 500.0,
            y_px: 500.0,
            dx_px: 42.0,
            dy_px: -18.0,
            now_ms: 200,
        });
        // Double-Esc must immediately unlock relative pointer mode!
        mock_a.emit_event(unbezel_platform::PlatformEvent::Key {
            code: KeyCode::Escape,
            state: KeyState::Down,
            now_ms: 220,
        });
        mock_a.emit_event(unbezel_platform::PlatformEvent::Key {
            code: KeyCode::Escape,
            state: KeyState::Up,
            now_ms: 230,
        });
        mock_a.emit_event(unbezel_platform::PlatformEvent::Key {
            code: KeyCode::Escape,
            state: KeyState::Down,
            now_ms: 280,
        });
        mock_a.emit_event(unbezel_platform::PlatformEvent::Key {
            code: KeyCode::Escape,
            state: KeyState::Up,
            now_ms: 290,
        });

        // 2. Send Windows SAS hotkey chord (`Ctrl+Alt+Del`) -> host intercepts & invokes `send_sas()`.
        client_a
            .remote_window_hotkey(
                dev_b.id.clone(),
                vec![KeyCode::ControlLeft, KeyCode::AltLeft],
                KeyCode::Delete,
            )
            .unwrap();

        let verified = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                let actions = mock_b.injected_actions();
                let saw_delta = actions.iter().any(|a| {
                    matches!(
                        a,
                        InjectedAction::MoveDelta(dx, dy)
                            if (*dx - 42.0).abs() < 0.5 && (*dy + 18.0).abs() < 0.5
                    )
                });
                let saw_sas = actions.contains(&InjectedAction::SendSas);
                let unlocked = !mock_a.is_capture_locked();
                if saw_delta && saw_sas && unlocked {
                    return true;
                }
                tokio::time::sleep(Duration::from_millis(15)).await;
            }
        })
        .await
        .unwrap_or(false);
        assert!(
            verified,
            "expected relative MoveDelta + Escx2 unlock + Windows SendSas; actions={:?}, locked={}",
            mock_b.injected_actions(),
            mock_a.is_capture_locked()
        );
        assert!(
            mock_b.held_keys().is_empty(),
            "Windows SAS interception must leave zero held modifiers"
        );

        node_a.close("done");
        node_b.close("done");
        let _ = hub_a.shutdown().await;
        let _ = hub_b.shutdown().await;
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn slide_screen_edge_approach_prewarms_usp_without_duplicates_and_reports_monitor_index() {
        let dev_a = make_device("slide-mac", Platform::MacOs, 3840, 1080, 34.0);
        let dev_b = make_device("slide-win", Platform::Windows, 1920, 1080, 24.0);

        let node_a = bind_test_node(&dev_a);
        let node_b = bind_test_node(&dev_b);
        let addr_b = node_b.local_addr().unwrap();

        let (sb_res, sa_res) = tokio::join!(node_b.accept(), node_a.connect(addr_b));
        let sa = sa_res.unwrap();
        let sb = sb_res.unwrap().unwrap();

        let (mock_a, bundle_a) = MockPlatform::create();
        let (_mock_b, bundle_b) = MockPlatform::create();
        let (services_a, rx_a) = split_platform_bundle(bundle_a).unwrap();
        let (services_b, rx_b) = split_platform_bundle(bundle_b).unwrap();

        let mut cfg_a = HubConfig::new(Edge::Right, std::env::temp_dir());
        cfg_a.poll_local_clipboard = false;
        cfg_a.usp_capture_mode = UspCaptureMode::Synthetic;
        let mut cfg_b = HubConfig::new(Edge::Left, std::env::temp_dir());
        cfg_b.poll_local_clipboard = false;
        cfg_b.usp_capture_mode = UspCaptureMode::Synthetic;

        let test_origin = Instant::now();
        let mut hub_a = DeskHubRuntime::spawn(dev_a.clone(), services_a, rx_a, cfg_a).unwrap();
        let hub_b = DeskHubRuntime::spawn(dev_b.clone(), services_b, rx_b, cfg_b).unwrap();

        // Configure two side-by-side monitors on hub_a so monitor_index == 1 on right edge.
        hub_a
            .send(HubCommand::UpdateDesktop(unbezel_platform::DesktopGeometry {
                display: dev_a.display,
                monitors: vec![
                    unbezel_proto::MonitorRect {
                        x: 0,
                        y: 0,
                        width: 1920,
                        height: 1080,
                    },
                    unbezel_proto::MonitorRect {
                        x: 1920,
                        y: 0,
                        width: 1920,
                        height: 1080,
                    },
                ],
            }))
            .unwrap();

        hub_a
            .send(HubCommand::AddPeer {
                session: sa,
                preferred_edge: Some(Edge::Right),
                origin_mm: None,
            })
            .unwrap();
        hub_b
            .send(HubCommand::AddPeer {
                session: sb,
                preferred_edge: Some(Edge::Left),
                origin_mm: None,
            })
            .unwrap();

        // Wait for capability probes (USP_STREAM_CAP_PROBE) to exchange.
        tokio::time::sleep(Duration::from_millis(120)).await;

        let client_a = hub_a.client();
        client_a
            .set_peer_crossing_mode(dev_b.id.clone(), CrossingMode::SlideScreen)
            .unwrap();
        tokio::time::sleep(Duration::from_millis(20)).await;

        // Drain initial connection notifications.
        while hub_a.notifications.try_recv().is_ok() {}

        // 1. Push gently on right edge of monitor 1 -> EdgeApproach progress grows past 0.25 and pre-warms USP.
        // Anchor mock timestamps to the hub's real monotonic clock so slow CI startup cannot
        // trip `TickStale` in `DeskHubRuntime::select!` between consecutive pointer samples.
        let base_ms = (test_origin.elapsed().as_millis() as u64).max(1_000);
        mock_a.emit_event(PlatformEvent::PointerMove {
            x_px: 3839.0,
            y_px: 540.0,
            dx_px: 4.0,
            dy_px: 0.0,
            now_ms: base_ms,
        });
        mock_a.emit_event(PlatformEvent::PointerMove {
            x_px: 3839.0,
            y_px: 540.0,
            dx_px: 4.0,
            dy_px: 0.0,
            now_ms: base_ms + 65,
        });
        mock_a.emit_event(PlatformEvent::PointerMove {
            x_px: 3839.0,
            y_px: 540.0,
            dx_px: 4.0,
            dy_px: 0.0,
            now_ms: base_ms + 120,
        });
        // 2. Break through at >= 200ms dwell -> SlideFocusEntered on monitor_index == 1.
        mock_a.emit_event(PlatformEvent::PointerMove {
            x_px: 3839.0,
            y_px: 540.0,
            dx_px: 4.0,
            dy_px: 0.0,
            now_ms: base_ms + 210,
        });

        let mut saw_prewarm_approach = false;
        let mut saw_slide_enter = false;
        let mut usp_started_count = 0usize;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        while tokio::time::Instant::now() < deadline {
            if saw_prewarm_approach && saw_slide_enter && usp_started_count >= 1 {
                break;
            }
            match tokio::time::timeout(Duration::from_millis(200), hub_a.notifications.recv()).await
            {
                Ok(Some(HubNotification::EdgeApproach {
                    device_id,
                    edge,
                    progress,
                    monitor_index,
                    ..
                })) if device_id == dev_b.id
                    && edge == Edge::Right
                    && progress >= 0.25
                    && monitor_index == 1 =>
                {
                    saw_prewarm_approach = true;
                }
                Ok(Some(HubNotification::SlideFocusEntered {
                    device_id,
                    edge,
                    monitor_index,
                    ..
                })) => {
                    assert_eq!(device_id, dev_b.id);
                    assert_eq!(edge, Edge::Right);
                    assert_eq!(monitor_index, 1);
                    saw_slide_enter = true;
                }
                Ok(Some(HubNotification::UspStreamStarted { target, .. }))
                    if target.as_ref() == Some(&dev_b.id) =>
                {
                    usp_started_count += 1;
                }
                _ => {}
            }
        }
        assert!(saw_prewarm_approach, "expected EdgeApproach >= 0.25 on monitor 1");
        assert!(saw_slide_enter, "expected SlideFocusEntered on monitor 1");
        assert_eq!(
            usp_started_count, 1,
            "USP pre-warm + SlideFocusEntered must start stream exactly once without duplicates"
        );

        // 3. FocusLocal emits SlideFocusExited { edge: Right, monitor_index: 1 }.
        client_a.send(HubCommand::FocusLocal).unwrap();
        let mut saw_slide_exit = false;
        let exit_deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while tokio::time::Instant::now() < exit_deadline && !saw_slide_exit {
            if let Ok(Some(HubNotification::SlideFocusExited {
                device_id,
                edge,
                monitor_index,
            })) = tokio::time::timeout(Duration::from_millis(200), hub_a.notifications.recv()).await
            {
                assert_eq!(device_id, dev_b.id);
                assert_eq!(edge, Edge::Right);
                assert_eq!(monitor_index, 1);
                saw_slide_exit = true;
            }
        }
        assert!(saw_slide_exit, "expected SlideFocusExited on FocusLocal");

        node_a.close("done");
        node_b.close("done");
        let _ = hub_a.shutdown().await;
        let _ = hub_b.shutdown().await;
    }

    #[test]
    fn relayed_active_heartbeat_timeout_scales_with_rtt_and_clamps() {
        assert_eq!(
            relayed_active_heartbeat_timeout_ms(Duration::from_millis(50)),
            RELAY_ACTIVE_HEARTBEAT_MIN_MS
        );
        assert_eq!(
            relayed_active_heartbeat_timeout_ms(Duration::from_millis(600)),
            RELAY_ACTIVE_HEARTBEAT_MIN_MS
        );
        assert_eq!(
            relayed_active_heartbeat_timeout_ms(Duration::from_millis(1_250)),
            10_000
        );
        assert_eq!(
            relayed_active_heartbeat_timeout_ms(Duration::from_millis(4_000)),
            RELAY_ACTIVE_HEARTBEAT_MAX_MS
        );
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn stream_stop_restores_display_profile_while_controlling_and_focus_leave_tears_down_privacy_curtain()
    {
        let dev_host = make_device("host-mac", Platform::MacOs, 1920, 1080, 14.2);
        let dev_ctrl = make_device("ctrl-win", Platform::Windows, 1920, 1080, 24.0);

        let node_host = QuicNode::bind(
            SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
            dev_host.clone(),
            NodeIdentity::generate("host-mac").unwrap(),
            TrustStore::allow_pairing_tofu(),
            QuicConfig::default(),
        )
        .unwrap();
        let addr_host = node_host.local_addr().unwrap();
        let node_ctrl = QuicNode::bind(
            SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
            dev_ctrl.clone(),
            NodeIdentity::generate("ctrl-win").unwrap(),
            TrustStore::allow_pairing_tofu(),
            QuicConfig::default(),
        )
        .unwrap();

        let (s_host, s_ctrl) = tokio::join!(node_host.accept(), node_ctrl.connect(addr_host));
        let s_host = s_host.unwrap().unwrap();
        let s_ctrl = s_ctrl.unwrap();

        let (_mock, bundle) = MockPlatform::create();
        let (services, _plat_rx) = split_platform_bundle(bundle).unwrap();
        let mut cfg = HubConfig::new(Edge::Right, std::env::temp_dir());
        cfg.poll_local_clipboard = false;
        cfg.allow_privacy_curtain = true;
        cfg.lock_on_remote_disconnect = true;

        let (mut rt, _client, _cmd_rx, _wire_rx, mut notify_rx) =
            DeskHubRuntime::build(dev_host.clone(), services, cfg).unwrap();
        let lock_calls = Arc::clone(&rt.test_lock_screen_calls);
        let restore_calls = Arc::clone(&rt.test_display_profile_restore_calls);

        rt.add_peer(s_host, Some(Edge::Right), None);
        let conn_gen = rt.peers[&dev_ctrl.id].conn_gen;

        // 1. Controller acquires physical control lease + armed privacy curtain (simulating
        // SlideScreen + adaptive resolution + privacy curtain).
        rt.handle_incoming_control(
            &dev_ctrl.id,
            conn_gen,
            ControlMessage::FocusEnter {
                target: dev_host.id.clone(),
                entry_x_px: 500.0,
                entry_y_px: 500.0,
                generation: 1,
            },
        )
        .await;
        assert_eq!(rt.controlling_peer.as_ref(), Some(&dev_ctrl.id));

        rt.active_privacy_curtain = Some(workspace::ActivePrivacyCurtain {
            peer_id: dev_ctrl.id.clone(),
            conn_gen,
            request_seq: 1,
            guard: None,
            lock_on_disconnect_armed: true,
            locally_dismissed: false,
        });

        // 2. Controller executes `放回原屏`: stops USP stream (`StreamStop`) while keeping
        // physical control lease (`controlling_peer == Some(dev_ctrl.id)`).
        // MUST immediately restore adapted display profile, and NOT tear down privacy curtain yet!
        restore_calls.lock().unwrap().clear();
        rt.handle_incoming_control(
            &dev_ctrl.id,
            conn_gen,
            ControlMessage::StreamStop {
                session_id: 42,
                reason: Some("demote_to_physical".to_owned()),
            },
        )
        .await;
        assert!(
            restore_calls
                .lock()
                .unwrap()
                .contains(&Some(dev_ctrl.id.clone())),
            "StreamStop MUST restore display profiles even when controlling_peer == Some(peer_id)"
        );
        assert!(
            rt.active_privacy_curtain.is_some(),
            "privacy curtain must remain while physical control is still active"
        );
        assert_eq!(lock_calls.load(Ordering::Acquire), 0);

        // 3. Controller leaves physical control (`FocusLeave`): no stream remains, so privacy
        // curtain MUST tear down AND lock_on_remote_disconnect MUST fire cleanly!
        rt.handle_incoming_control(
            &dev_ctrl.id,
            conn_gen,
            ControlMessage::FocusLeave {
                target: dev_host.id.clone(),
                generation: 1,
            },
        )
        .await;
        assert!(
            rt.active_privacy_curtain.is_none(),
            "FocusLeave with no active stream must tear down privacy curtain"
        );
        assert_eq!(
            lock_calls.load(Ordering::Acquire),
            1,
            "lock_on_remote_disconnect must trigger once when remote session ends"
        );

        // 4. View-only / StreamStop-after-FocusLeave session: StreamStop with no controlling_peer
        // MUST tear down privacy curtain and trigger lock_on_remote_disconnect cleanly!
        rt.active_privacy_curtain = Some(workspace::ActivePrivacyCurtain {
            peer_id: dev_ctrl.id.clone(),
            conn_gen,
            request_seq: 2,
            guard: None,
            lock_on_disconnect_armed: true,
            locally_dismissed: false,
        });
        rt.handle_incoming_control(
            &dev_ctrl.id,
            conn_gen,
            ControlMessage::StreamStop {
                session_id: 43,
                reason: Some("viewer closed".to_owned()),
            },
        )
        .await;
        assert!(rt.active_privacy_curtain.is_none());
        assert_eq!(lock_calls.load(Ordering::Acquire), 2);

        let mut saw_curtain_off = false;
        while let Ok(n) = notify_rx.try_recv() {
            if let HubNotification::PrivacyCurtainChanged {
                is_local: true,
                state,
                ..
            } = n
                && !state.curtain_active
            {
                saw_curtain_off = true;
            }
        }
        assert!(saw_curtain_off);

        rt.shutdown_all_peers();
        s_ctrl.close("done");
        node_host.close("done");
        node_ctrl.close("done");
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn privacy_curtain_triple_esc_disconnects_controller_and_stops_stream_without_locking() {
        let dev_host = make_device("host-esc", Platform::MacOs, 1920, 1080, 14.2);
        let dev_ctrl = make_device("ctrl-esc", Platform::Windows, 1920, 1080, 24.0);

        let node_host = QuicNode::bind(
            SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
            dev_host.clone(),
            NodeIdentity::generate("host-esc").unwrap(),
            TrustStore::allow_pairing_tofu(),
            QuicConfig::default(),
        )
        .unwrap();
        let addr_host = node_host.local_addr().unwrap();
        let node_ctrl = QuicNode::bind(
            SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
            dev_ctrl.clone(),
            NodeIdentity::generate("ctrl-esc").unwrap(),
            TrustStore::allow_pairing_tofu(),
            QuicConfig::default(),
        )
        .unwrap();

        let (s_host, s_ctrl) = tokio::join!(node_host.accept(), node_ctrl.connect(addr_host));
        let s_host = s_host.unwrap().unwrap();
        let s_ctrl = s_ctrl.unwrap();

        let (mock, bundle) = MockPlatform::create();
        let (services, _plat_rx) = split_platform_bundle(bundle).unwrap();
        let mut cfg = HubConfig::new(Edge::Right, std::env::temp_dir());
        cfg.poll_local_clipboard = false;
        cfg.allow_privacy_curtain = true;
        cfg.lock_on_remote_disconnect = true;
        cfg.allow_agent = true;
        cfg.usp_capture_mode = UspCaptureMode::Synthetic;

        let (mut rt, _client, _cmd_rx, _wire_rx, _notify_rx) =
            DeskHubRuntime::build(dev_host.clone(), services, cfg).unwrap();
        let lock_calls = Arc::clone(&rt.test_lock_screen_calls);
        let restore_calls = Arc::clone(&rt.test_display_profile_restore_calls);

        rt.add_peer(s_host, Some(Edge::Right), None);
        let conn_gen = rt.peers[&dev_ctrl.id].conn_gen;

        // Controller enters focus and holds a key down on controlled machine.
        rt.handle_incoming_control(
            &dev_ctrl.id,
            conn_gen,
            ControlMessage::FocusEnter {
                target: dev_host.id.clone(),
                entry_x_px: 300.0,
                entry_y_px: 300.0,
                generation: 5,
            },
        )
        .await;
        rt.handle_incoming_control(
            &dev_ctrl.id,
            conn_gen,
            ControlMessage::Key {
                code: KeyCode::KeyA,
                state: KeyState::Down,
            },
        )
        .await;
        assert!(mock.held_keys().contains(&KeyCode::KeyA));
        assert_eq!(rt.controlling_peer.as_ref(), Some(&dev_ctrl.id));

        rt.active_privacy_curtain = Some(workspace::ActivePrivacyCurtain {
            peer_id: dev_ctrl.id.clone(),
            conn_gen,
            request_seq: 3,
            guard: None,
            lock_on_disconnect_armed: true,
            locally_dismissed: false,
        });

        restore_calls.lock().unwrap().clear();

        // Controlled user presses Esc×3: MUST revoke control lease, release all injected keys,
        // revoke entry_warp motion, restore display profiles, notify controller with ControlBusy +
        // PrivacyCurtainState(locally_dismissed=true), and NEVER lock the screen!
        rt.handle_privacy_curtain_locally_escaped(&dev_ctrl.id, conn_gen);

        assert!(rt.controlling_peer.is_none(), "Esc×3 must revoke control lease");
        assert!(
            mock.held_keys().is_empty(),
            "Esc×3 must release all injected keys"
        );
        assert!(
            !rt.peers[&dev_ctrl.id].entry_warp.allows_input(),
            "Esc×3 must immediately block buffered in-flight pointer datagrams"
        );
        assert!(rt.active_privacy_curtain.is_none());
        assert!(
            restore_calls
                .lock()
                .unwrap()
                .contains(&Some(dev_ctrl.id.clone())),
            "Esc×3 must restore adapted display profiles"
        );
        assert_eq!(
            lock_calls.load(Ordering::Acquire),
            0,
            "Esc×3 must NEVER trigger lock_on_remote_disconnect"
        );

        let mut saw_busy = false;
        let mut saw_dismissed_state = false;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while tokio::time::Instant::now() < deadline && !(saw_busy && saw_dismissed_state) {
            if let Ok(Ok(Some(msg))) =
                tokio::time::timeout(Duration::from_millis(200), s_ctrl.recv_control()).await
            {
                match msg {
                    ControlMessage::ControlBusy { holder, .. } if holder == dev_host.id => {
                        saw_busy = true;
                    }
                    ControlMessage::PrivacyCurtainState(st)
                        if !st.curtain_active
                            && !st.lock_on_disconnect_armed
                            && st.locally_dismissed =>
                    {
                        saw_dismissed_state = true;
                    }
                    _ => {}
                }
            }
        }
        assert!(saw_busy, "controller must receive ControlBusy on Esc×3");
        assert!(
            saw_dismissed_state,
            "controller must receive PrivacyCurtainState(locally_dismissed=true) on Esc×3"
        );

        // Even when the peer later disconnects, Esc×3 must still suppress lock_on_remote_disconnect!
        rt.remove_peer_internal(&dev_ctrl.id, "done", true);
        assert_eq!(
            lock_calls.load(Ordering::Acquire),
            0,
            "subsequent disconnect after Esc×3 must still NOT lock screen"
        );

        rt.shutdown_all_peers();
        s_ctrl.close("done");
        node_host.close("done");
        node_ctrl.close("done");
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn privacy_curtain_async_races_drop_stale_activations_and_enforce_peer_ownership() {
        let dev_host = make_device("host-race", Platform::MacOs, 1920, 1080, 14.2);
        let dev_a = make_device("peer-a", Platform::Windows, 1920, 1080, 24.0);
        let dev_b = make_device("peer-b", Platform::Windows, 1920, 1080, 24.0);

        let node_host = QuicNode::bind(
            SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
            dev_host.clone(),
            NodeIdentity::generate("host-race").unwrap(),
            TrustStore::allow_pairing_tofu(),
            QuicConfig::default(),
        )
        .unwrap();
        let addr_host = node_host.local_addr().unwrap();
        let node_a = QuicNode::bind(
            SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
            dev_a.clone(),
            NodeIdentity::generate("peer-a").unwrap(),
            TrustStore::allow_pairing_tofu(),
            QuicConfig::default(),
        )
        .unwrap();
        let node_b = QuicNode::bind(
            SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
            dev_b.clone(),
            NodeIdentity::generate("peer-b").unwrap(),
            TrustStore::allow_pairing_tofu(),
            QuicConfig::default(),
        )
        .unwrap();

        let (ha, sa) = tokio::join!(node_host.accept(), node_a.connect(addr_host));
        let (hb, sb) = tokio::join!(node_host.accept(), node_b.connect(addr_host));
        let sa = sa.unwrap();
        let sb = sb.unwrap();

        let (_mock, bundle) = MockPlatform::create();
        let (services, _plat_rx) = split_platform_bundle(bundle).unwrap();
        let mut cfg = HubConfig::new(Edge::Right, std::env::temp_dir());
        cfg.poll_local_clipboard = false;
        cfg.allow_privacy_curtain = true;

        let (mut rt, _client, _cmd_rx, _wire_rx, _notify_rx) =
            DeskHubRuntime::build(dev_host.clone(), services, cfg).unwrap();
        rt.add_peer(ha.unwrap().unwrap(), Some(Edge::Right), None);
        rt.add_peer(hb.unwrap().unwrap(), Some(Edge::Left), None);
        let gen_a = rt.peers[&dev_a.id].conn_gen;
        let gen_b = rt.peers[&dev_b.id].conn_gen;

        // 1. Peer A owns active curtain (seq = 5).
        rt.privacy_curtain_req_seq = 5;
        rt.active_privacy_curtain = Some(workspace::ActivePrivacyCurtain {
            peer_id: dev_a.id.clone(),
            conn_gen: gen_a,
            request_seq: 5,
            guard: None,
            lock_on_disconnect_armed: true,
            locally_dismissed: false,
        });

        // 2. Unrelated Peer B sends `mask_display: false` -> MUST be denied and leave Peer A's
        // curtain intact!
        rt.handle_incoming_privacy_curtain_request(
            &dev_b.id,
            gen_b,
            unbezel_proto::PrivacyCurtainConfig {
                mask_display: false,
                lock_on_disconnect: false,
            },
        );
        assert!(
            rt.active_privacy_curtain
                .as_ref()
                .is_some_and(|c| c.peer_id == dev_a.id && c.lock_on_disconnect_armed),
            "unrelated peer B must NOT dismiss or alter peer A's privacy curtain"
        );
        let mut saw_denied_b = false;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while tokio::time::Instant::now() < deadline {
            if let Ok(Ok(Some(ControlMessage::PrivacyCurtainState(st)))) =
                tokio::time::timeout(Duration::from_millis(200), sb.recv_control()).await
                && st.error.as_deref().is_some_and(|e| e.contains("user_denied"))
            {
                saw_denied_b = true;
                break;
            }
        }
        assert!(saw_denied_b, "peer B must receive user_denied when trying to disable peer A's curtain");

        // 3. Peer A turns off curtain -> bumps `privacy_curtain_req_seq`. A stale late
        // `finish_privacy_curtain_activated` with seq=5 (from before turn-off) MUST be dropped!
        rt.handle_incoming_privacy_curtain_request(
            &dev_a.id,
            gen_a,
            unbezel_proto::PrivacyCurtainConfig {
                mask_display: false,
                lock_on_disconnect: false,
            },
        );
        assert!(rt.active_privacy_curtain.is_none());
        let current_seq = rt.privacy_curtain_req_seq;
        assert!(current_seq > 5);

        rt.finish_privacy_curtain_activated(
            &dev_a.id,
            gen_a,
            5, // stale seq!
            true,
            Err("stale activation should be ignored".to_owned()),
        );
        assert!(
            rt.active_privacy_curtain.is_none(),
            "late PrivacyCurtainActivated with stale seq must NOT re-arm or mutate curtain state"
        );

        // 4. Pending activation canceled by teardown before completion also bumps seq!
        rt.pending_privacy_curtain = Some((dev_a.id.clone(), current_seq));
        rt.teardown_privacy_curtain_for_peer(Some(&dev_a.id), false);
        assert!(rt.pending_privacy_curtain.is_none());
        assert!(rt.privacy_curtain_req_seq > current_seq);

        rt.shutdown_all_peers();
        sa.close("done");
        sb.close("done");
        node_host.close("done");
        node_a.close("done");
        node_b.close("done");
    }

    #[tokio::test]
    async fn start_usp_stream_waits_for_in_flight_capability_probe_instead_of_failing_immediately() {
        let dev_a = make_device("wan-viewer", Platform::MacOs, 1920, 1080, 14.2);
        let dev_b = make_device("wan-sender", Platform::Windows, 1920, 1080, 24.0);

        let node_a = QuicNode::bind(
            SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
            dev_a.clone(),
            NodeIdentity::generate("wan-viewer").unwrap(),
            TrustStore::allow_pairing_tofu(),
            QuicConfig::default(),
        )
        .unwrap();
        let addr_a = node_a.local_addr().unwrap();
        let node_b = QuicNode::bind(
            SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
            dev_b.clone(),
            NodeIdentity::generate("wan-sender").unwrap(),
            TrustStore::allow_pairing_tofu(),
            QuicConfig::default(),
        )
        .unwrap();

        let (sa, sb) = tokio::join!(node_a.accept(), node_b.connect(addr_a));
        let sa = sa.unwrap().unwrap();
        let sb = sb.unwrap();

        let (_mock, bundle) = MockPlatform::create();
        let (services, plat_rx) = split_platform_bundle(bundle).unwrap();
        let mut cfg = HubConfig::new(Edge::Right, std::env::temp_dir());
        cfg.poll_local_clipboard = false;
        let mut hub = DeskHubRuntime::spawn(dev_a.clone(), services, plat_rx, cfg).unwrap();
        let client = hub.client();
        client
            .send(HubCommand::AddPeer {
                session: sa,
                preferred_edge: Some(Edge::Right),
                origin_mm: None,
            })
            .unwrap();

        // Wait for PeerConnected (USP_STREAM_CAP_PROBE has NOT been sent back by peer B yet!).
        let mut connected = false;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while tokio::time::Instant::now() < deadline {
            if let Ok(Some(HubNotification::PeerConnected(snap))) =
                tokio::time::timeout(Duration::from_millis(200), hub.notifications.recv()).await
                && snap.device.id == dev_b.id
            {
                connected = true;
                break;
            }
        }
        assert!(connected);

        // Immediately issue StartUspStream before peer B replies with USP_STREAM_CAP_PROBE!
        let client_clone = client.clone();
        let peer_b_id = dev_b.id.clone();
        let start_task = tokio::spawn(async move {
            client_clone
                .start_usp_stream(
                    Some(peer_b_id),
                    UspStreamRequest {
                        request_id: 101,
                        mode: unbezel_stream::StreamMode::SharpDesktop,
                        max_width: 1280,
                        target_fps: 30,
                        display_index: 0,
                        enable_audio: false,
                    },
                )
                .await
        });

        // Simulate WAN latency: wait 150ms, then send USP_STREAM_CAP_PROBE from peer B.
        tokio::time::sleep(Duration::from_millis(150)).await;
        assert!(
            !start_task.is_finished(),
            "StartUspStream must wait for in-flight USP_STREAM_CAP_PROBE instead of failing immediately"
        );
        sb.send_control(&ControlMessage::TableSyncRequest {
            circle_id: USP_STREAM_CAP_PROBE.to_owned(),
        })
        .await
        .unwrap();

        // Peer B MUST now receive StreamOffer (proving hub resumed stream start on probe arrival!).
        let mut saw_offer = false;
        let offer_deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        while tokio::time::Instant::now() < offer_deadline {
            if let Ok(Ok(Some(ControlMessage::StreamOffer { .. }))) =
                tokio::time::timeout(Duration::from_millis(200), sb.recv_control()).await
            {
                saw_offer = true;
                break;
            }
        }
        assert!(
            saw_offer,
            "hub must emit StreamOffer immediately after delayed USP_STREAM_CAP_PROBE arrives"
        );

        let _ = client.stop_usp_stream(None, Some("test done".to_owned()));
        let _ = start_task.await;
        sb.close("done");
        node_a.close("done");
        node_b.close("done");
        let _ = hub.shutdown().await;
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn edge_approach_exposes_real_os_file_drag_flag_and_ignores_text_selection() {
        let dev_a = make_device("drag-local", Platform::MacOs, 1920, 1080, 14.2);
        let dev_b = make_device("drag-peer", Platform::Windows, 1920, 1080, 24.0);

        let node_a = QuicNode::bind(
            SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
            dev_a.clone(),
            NodeIdentity::generate("drag-local").unwrap(),
            TrustStore::allow_pairing_tofu(),
            QuicConfig::default(),
        )
        .unwrap();
        let addr_a = node_a.local_addr().unwrap();
        let node_b = QuicNode::bind(
            SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
            dev_b.clone(),
            NodeIdentity::generate("drag-peer").unwrap(),
            TrustStore::allow_pairing_tofu(),
            QuicConfig::default(),
        )
        .unwrap();

        let (sa, sb) = tokio::join!(node_a.accept(), node_b.connect(addr_a));
        let (mock, bundle) = MockPlatform::create();
        mock.set_drag_pasteboard_supported(true);
        let (services, plat_rx) = split_platform_bundle(bundle).unwrap();
        let mut cfg = HubConfig::new(Edge::Right, std::env::temp_dir());
        cfg.poll_local_clipboard = false;
        cfg.table_drawer_edge = Some(Edge::Top);
        let mut hub = DeskHubRuntime::spawn(dev_a.clone(), services, plat_rx, cfg).unwrap();
        hub.client()
            .send(HubCommand::AddPeer {
                session: sa.unwrap().unwrap(),
                preferred_edge: Some(Edge::Right),
                origin_mm: None,
            })
            .unwrap();

        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while tokio::time::Instant::now() < deadline {
            if let Ok(Some(HubNotification::PeerConnected(_))) =
                tokio::time::timeout(Duration::from_millis(200), hub.notifications.recv()).await
            {
                break;
            }
        }

        // 1. Plain text-selection drag (no OS file drag) pushed to right edge: MUST NOT emit
        // `EdgeApproach { file_drag: true }`!
        mock.emit_event(PlatformEvent::MouseButton {
            button: MouseButton::Left,
            state: ButtonState::Down,
        });
        mock.begin_drag(false);
        mock.emit_event(PlatformEvent::PointerMove {
            x_px: 1000.0,
            y_px: 540.0,
            dx_px: 10.0,
            dy_px: 0.0,
            now_ms: 10,
        });
        tokio::time::sleep(Duration::from_millis(60)).await;
        mock.emit_event(PlatformEvent::PointerMove {
            x_px: 1919.0,
            y_px: 540.0,
            dx_px: 30.0,
            dy_px: 0.0,
            now_ms: 80,
        });
        tokio::time::sleep(Duration::from_millis(60)).await;
        while let Ok(n) = hub.notifications.try_recv() {
            if let HubNotification::EdgeApproach { file_drag, .. } = n {
                assert!(!file_drag, "text selection drag must never set file_drag=true");
            }
        }
        mock.emit_event(PlatformEvent::MouseButton {
            button: MouseButton::Left,
            state: ButtonState::Up,
        });
        tokio::time::sleep(Duration::from_millis(30)).await;

        // 2. Confirmed OS file drag (Finder drag pasteboard token bumps + drag_has_files = true)
        // pushed to right edge: MUST emit `EdgeApproach { file_drag: true, progress > 0.0 }`!
        mock.emit_event(PlatformEvent::MouseButton {
            button: MouseButton::Left,
            state: ButtonState::Down,
        });
        mock.begin_drag(true);
        mock.emit_event(PlatformEvent::PointerMove {
            x_px: 1000.0,
            y_px: 540.0,
            dx_px: 10.0,
            dy_px: 0.0,
            now_ms: 200,
        });
        tokio::time::sleep(Duration::from_millis(60)).await;
        mock.emit_event(PlatformEvent::PointerMove {
            x_px: 1919.0,
            y_px: 540.0,
            dx_px: 30.0,
            dy_px: 0.0,
            now_ms: 270,
        });

        let mut saw_file_drag_approach = false;
        let drag_deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while tokio::time::Instant::now() < drag_deadline {
            if let Ok(Some(HubNotification::EdgeApproach {
                device_id,
                edge,
                progress,
                file_drag,
                ..
            })) = tokio::time::timeout(Duration::from_millis(200), hub.notifications.recv()).await
                && device_id == dev_b.id
                && edge == Edge::Right
                && progress > 0.0
                && file_drag
            {
                saw_file_drag_approach = true;
                break;
            }
        }
        assert!(
            saw_file_drag_approach,
            "confirmed OS file drag at peer edge must emit EdgeApproach with file_drag=true"
        );

        // Releasing mouse button clears drag edge approach (`progress == 0.0, file_drag == false`).
        mock.emit_event(PlatformEvent::MouseButton {
            button: MouseButton::Left,
            state: ButtonState::Up,
        });
        let mut saw_clear = false;
        let clear_deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while tokio::time::Instant::now() < clear_deadline {
            if let Ok(Some(HubNotification::EdgeApproach {
                device_id,
                progress,
                file_drag,
                ..
            })) = tokio::time::timeout(Duration::from_millis(200), hub.notifications.recv()).await
                && device_id == dev_b.id
                && progress == 0.0
                && !file_drag
            {
                saw_clear = true;
                break;
            }
        }
        assert!(saw_clear, "releasing OS file drag must clear EdgeApproach");

        sb.unwrap().close("done");
        node_a.close("done");
        node_b.close("done");
        let _ = hub.shutdown().await;
    }

    #[tokio::test]
    async fn dormant_wake_display_times_out_cleanly_on_legacy_peer_without_workspace_probe() {
        let dev_a = make_device("wake-hub", Platform::MacOs, 1920, 1080, 14.2);
        let dev_legacy = make_device("legacy-peer", Platform::Windows, 1920, 1080, 24.0);

        let node_a = QuicNode::bind(
            SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
            dev_a.clone(),
            NodeIdentity::generate("wake-hub").unwrap(),
            TrustStore::allow_pairing_tofu(),
            QuicConfig::default(),
        )
        .unwrap();
        let addr_a = node_a.local_addr().unwrap();
        let node_legacy = QuicNode::bind(
            SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
            dev_legacy.clone(),
            NodeIdentity::generate("legacy-peer").unwrap(),
            TrustStore::allow_pairing_tofu(),
            QuicConfig::default(),
        )
        .unwrap();

        let (sa, sb) = tokio::join!(node_a.accept(), node_legacy.connect(addr_a));
        let (_mock, bundle) = MockPlatform::create();
        let (services, _plat_rx) = split_platform_bundle(bundle).unwrap();
        let mut cfg = HubConfig::new(Edge::Right, std::env::temp_dir());
        cfg.poll_local_clipboard = false;
        let (mut rt, _client, _cmd_rx, _wire_rx, mut notify_rx) =
            DeskHubRuntime::build(dev_a.clone(), services, cfg).unwrap();

        // 1. Register dormant WAN peer and request remote display wake.
        rt.upsert_reachable_peer(dev_legacy.clone(), &"b".repeat(64), None, Some(Edge::Right));
        rt.wake_remote_display(dev_legacy.id.clone(), true);
        assert!(rt.pending_wakes.contains_key(&dev_legacy.id));

        // 2. Legacy peer connects but NEVER sends WORKSPACE_CAP_PROBE.
        rt.add_peer(sa.unwrap().unwrap(), Some(Edge::Right), None);
        let deadline = rt.pending_wakes[&dev_legacy.id].deadline;
        assert!(
            deadline <= Instant::now() + workspace::LEGACY_WORKSPACE_CAP_TIMEOUT + Duration::from_millis(50),
            "connecting a dormant peer must tighten pending wake deadline for legacy probe timeout"
        );

        // 3. Sweep at deadline -> fails cleanly with `platform_unsupported` instead of hanging!
        rt.sweep_expired_pending_wakes(deadline + Duration::from_millis(1));
        assert!(!rt.pending_wakes.contains_key(&dev_legacy.id));

        let mut saw_unsupported = false;
        while let Ok(n) = notify_rx.try_recv() {
            if let HubNotification::WakeDisplayResult { device_id, result } = n
                && device_id == dev_legacy.id
                && !result.awake
                && result
                    .error
                    .as_deref()
                    .is_some_and(|e| e.contains("platform_unsupported"))
            {
                saw_unsupported = true;
            }
        }
        assert!(
            saw_unsupported,
            "dormant wake on legacy peer must fail with platform_unsupported after bounded timeout"
        );

        rt.shutdown_all_peers();
        sb.unwrap().close("done");
        node_a.close("done");
        node_legacy.close("done");
    }

    #[tokio::test]
    async fn remove_reachable_peer_preserves_pending_slide_and_wake_when_peer_connected() {
        let dev_a = make_device("dormant-hub", Platform::MacOs, 1920, 1080, 14.2);
        let dev_connected = make_device("connected-peer", Platform::Windows, 1920, 1080, 24.0);
        let dev_offline = make_device("offline-peer", Platform::Windows, 1920, 1080, 24.0);

        let node_a = QuicNode::bind(
            SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
            dev_a.clone(),
            NodeIdentity::generate("dormant-hub").unwrap(),
            TrustStore::allow_pairing_tofu(),
            QuicConfig::default(),
        )
        .unwrap();
        let addr_a = node_a.local_addr().unwrap();
        let node_connected = QuicNode::bind(
            SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
            dev_connected.clone(),
            NodeIdentity::generate("connected-peer").unwrap(),
            TrustStore::allow_pairing_tofu(),
            QuicConfig::default(),
        )
        .unwrap();

        let (sa, sb) = tokio::join!(node_a.accept(), node_connected.connect(addr_a));
        let (_mock, bundle) = MockPlatform::create();
        let (services, _plat_rx) = split_platform_bundle(bundle).unwrap();
        let mut cfg = HubConfig::new(Edge::Right, std::env::temp_dir());
        cfg.poll_local_clipboard = false;
        let (mut rt, _client, _cmd_rx, _wire_rx, mut notify_rx) =
            DeskHubRuntime::build(dev_a.clone(), services, cfg).unwrap();

        // 1. Dormant peer transitions to live connection: backend calls `remove_reachable_peer`
        //    right after `LayoutChanged`, before v3 capability probes return.
        rt.upsert_reachable_peer(
            dev_connected.clone(),
            &"c".repeat(64),
            None,
            Some(Edge::Right),
        );
        rt.wake_remote_display(dev_connected.id.clone(), true);
        rt.pending_dormant_slide_display
            .insert(dev_connected.id.clone(), 0);

        rt.add_peer(sa.unwrap().unwrap(), Some(Edge::Right), None);
        // Drain notifications emitted before dormant cleanup.
        while notify_rx.try_recv().is_ok() {}

        rt.remove_reachable_peer(&dev_connected.id);

        assert!(
            rt.pending_wakes.contains_key(&dev_connected.id),
            "cleaning up dormant record for a live peer must preserve pending wake"
        );
        assert_eq!(
            rt.pending_dormant_slide_display.get(&dev_connected.id),
            Some(&0),
            "cleaning up dormant record for a live peer must preserve pending dormant slide display"
        );
        while let Ok(n) = notify_rx.try_recv() {
            if let HubNotification::WakeDisplayResult { device_id, result } = n
                && device_id == dev_connected.id
            {
                panic!(
                    "connected peer must not receive bogus device_offline wake failure: {result:?}"
                );
            }
        }

        // 2. Truly offline dormant peer: `remove_reachable_peer` must fail pending wake and
        //    clear `pending_dormant_slide_display`.
        rt.upsert_reachable_peer(dev_offline.clone(), &"d".repeat(64), None, Some(Edge::Left));
        rt.wake_remote_display(dev_offline.id.clone(), false);
        rt.pending_dormant_slide_display
            .insert(dev_offline.id.clone(), 1);
        while notify_rx.try_recv().is_ok() {}

        rt.remove_reachable_peer(&dev_offline.id);

        assert!(!rt.pending_wakes.contains_key(&dev_offline.id));
        assert!(
            !rt.pending_dormant_slide_display
                .contains_key(&dev_offline.id)
        );
        let mut saw_offline_failure = false;
        while let Ok(n) = notify_rx.try_recv() {
            if let HubNotification::WakeDisplayResult { device_id, result } = n
                && device_id == dev_offline.id
                && !result.awake
                && result
                    .error
                    .as_deref()
                    .is_some_and(|e| e.contains("device_offline"))
            {
                saw_offline_failure = true;
            }
        }
        assert!(
            saw_offline_failure,
            "truly offline dormant peer must fail pending wake with device_offline"
        );

        rt.shutdown_all_peers();
        sb.unwrap().close("done");
        node_a.close("done");
        node_connected.close("done");
    }

    #[test]
    fn usp_prewarm_request_ids_are_monotonic_unique_and_tracked_per_peer() {
        let peek_before = peek_next_usp_prewarm_request_id();
        let req_a = allocate_usp_prewarm_request_id();
        let req_b = allocate_usp_prewarm_request_id();
        let peek_after = peek_next_usp_prewarm_request_id();

        assert!(is_usp_prewarm_request_id(req_a));
        assert!(is_usp_prewarm_request_id(req_b));
        assert!(is_usp_prewarm_request_id(USP_PREWARM_REQUEST_ID));
        assert!(!is_usp_prewarm_request_id(0));
        assert!(!is_usp_prewarm_request_id(1));
        assert!(req_a >= peek_before);
        assert!(req_b > req_a);
        assert!(peek_after > req_b);
        assert_ne!(req_a, USP_PREWARM_REQUEST_ID);
        assert_ne!(req_b, USP_PREWARM_REQUEST_ID);

        record_usp_prewarm_request_id("hub-prewarm-test-peer", req_a);
        assert_eq!(
            latest_usp_prewarm_request_id_for_peer("hub-prewarm-test-peer"),
            Some(req_a)
        );
        record_usp_prewarm_request_id("hub-prewarm-test-peer", req_b);
        assert_eq!(
            latest_usp_prewarm_request_id_for_peer("hub-prewarm-test-peer"),
            Some(req_b)
        );
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn dual_monitor_hub_concurrent_slide_slots_streams_and_return_strip() {
        let dev_host = make_device("win-dual", Platform::Windows, 3840, 1080, 32.0);
        let dev_c = make_device("mac-c", Platform::MacOs, 640, 360, 14.0);
        let dev_d = make_device("linux-d", Platform::Linux, 640, 360, 14.0);

        let id_host = NodeIdentity::generate("win-dual").unwrap();
        let id_c = NodeIdentity::generate("mac-c").unwrap();
        let id_d = NodeIdentity::generate("linux-d").unwrap();

        let node_host = QuicNode::bind(
            SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
            dev_host.clone(),
            id_host.clone(),
            TrustStore::allow_pairing_tofu(),
            QuicConfig::default(),
        )
        .unwrap();
        let node_c = QuicNode::bind(
            SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
            dev_c.clone(),
            id_c.clone(),
            TrustStore::allow_pairing_tofu(),
            QuicConfig::default(),
        )
        .unwrap();
        let node_d = QuicNode::bind(
            SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
            dev_d.clone(),
            id_d.clone(),
            TrustStore::allow_pairing_tofu(),
            QuicConfig::default(),
        )
        .unwrap();

        let ((hc_sess, ch_sess), (hd_sess, dh_sess)) = tokio::join!(
            async {
                let (a, b) = tokio::join!(
                    node_host.connect(node_c.local_addr().unwrap()),
                    node_c.accept()
                );
                (a.unwrap(), b.unwrap().unwrap())
            },
            async {
                let (a, b) = tokio::join!(
                    node_host.connect(node_d.local_addr().unwrap()),
                    node_d.accept()
                );
                (a.unwrap(), b.unwrap().unwrap())
            }
        );

        let (mock_host, bundle_host) = MockPlatform::create();
        let (_mock_c, bundle_c) = MockPlatform::create();
        let (_mock_d, bundle_d) = MockPlatform::create();
        let (svcs_host, rx_host) = split_platform_bundle(bundle_host).unwrap();
        let (svcs_c, rx_c) = split_platform_bundle(bundle_c).unwrap();
        let (svcs_d, rx_d) = split_platform_bundle(bundle_d).unwrap();

        let dir_host = tempfile::tempdir().unwrap();
        let dir_c = tempfile::tempdir().unwrap();
        let dir_d = tempfile::tempdir().unwrap();

        let mut cfg_host = HubConfig::new(Edge::Right, dir_host.path().to_owned());
        cfg_host.poll_local_clipboard = false;
        cfg_host.local_fingerprint = id_host.fingerprint().short_code();
        cfg_host.usp_capture_mode = UspCaptureMode::Synthetic;

        let make_peer_cfg = |edge, path, fp| {
            let mut cfg = HubConfig::new(edge, path);
            cfg.poll_local_clipboard = false;
            cfg.allow_agent = true;
            cfg.permission_policy.screenshot = true;
            cfg.local_fingerprint = fp;
            cfg.usp_capture_mode = UspCaptureMode::Synthetic;
            cfg
        };

        let test_origin = Instant::now();
        let mut hub_host =
            DeskHubRuntime::spawn(dev_host.clone(), svcs_host, rx_host, cfg_host).unwrap();
        let hub_c = DeskHubRuntime::spawn(
            dev_c.clone(),
            svcs_c,
            rx_c,
            make_peer_cfg(Edge::Left, dir_c.path().to_owned(), id_c.fingerprint().short_code()),
        )
        .unwrap();
        let hub_d = DeskHubRuntime::spawn(
            dev_d.clone(),
            svcs_d,
            rx_d,
            make_peer_cfg(Edge::Right, dir_d.path().to_owned(), id_d.fingerprint().short_code()),
        )
        .unwrap();

        // Configure dual-monitor local desktop [A (0..1920) | B (1920..3840)].
        hub_host
            .send(HubCommand::UpdateDesktop(unbezel_platform::DesktopGeometry {
                display: dev_host.display,
                monitors: vec![
                    unbezel_proto::MonitorRect {
                        x: 0,
                        y: 0,
                        width: 1920,
                        height: 1080,
                    },
                    unbezel_proto::MonitorRect {
                        x: 1920,
                        y: 0,
                        width: 1920,
                        height: 1080,
                    },
                ],
            }))
            .unwrap();

        hub_host
            .send(HubCommand::AddPeer {
                session: hc_sess,
                preferred_edge: Some(Edge::Right),
                origin_mm: None,
            })
            .unwrap();
        hub_host
            .send(HubCommand::AddPeer {
                session: hd_sess,
                preferred_edge: Some(Edge::Left),
                origin_mm: None,
            })
            .unwrap();
        hub_c
            .send(HubCommand::AddPeer {
                session: ch_sess,
                preferred_edge: Some(Edge::Left),
                origin_mm: None,
            })
            .unwrap();
        hub_d
            .send(HubCommand::AddPeer {
                session: dh_sess,
                preferred_edge: Some(Edge::Right),
                origin_mm: None,
            })
            .unwrap();

        let client = hub_host.client();
        client
            .set_peer_crossing_mode(dev_c.id.clone(), CrossingMode::SlideScreen)
            .unwrap();
        client
            .set_peer_crossing_mode(dev_d.id.clone(), CrossingMode::SlideScreen)
            .unwrap();
        // Each ListPeers reply is a FIFO barrier after AddPeer and the mode updates.
        tokio::time::timeout(Duration::from_secs(4), async {
            assert_eq!(client.list_peers().await.unwrap().len(), 2);
            assert_eq!(hub_c.client().list_peers().await.unwrap().len(), 1);
            assert_eq!(hub_d.client().list_peers().await.unwrap().len(), 1);
        })
        .await
        .expect("all three hubs must process their setup commands");
        while hub_host.notifications.try_recv().is_ok() {}

        // 1. Push Monitor 1 (B) right outer edge -> SlideFocusEntered(C, monitor 1, return_edge_occupied=true).
        // Anchor synthetic pointer timestamps to the hub's real monotonic clock so a slower CI
        // handshake or first-frame render never makes `DeskHubRuntime`'s edge-dwell tick treat the
        // burst as stale and cancel the prewarm stream with "edge approach retreated".
        let base_c = (test_origin.elapsed().as_millis() as u64).max(1_000);
        for &(dt_ms, dx) in &[(0, 4.0), (70, 4.0), (130, 4.0), (220, 4.0)] {
            mock_host.emit_event(PlatformEvent::PointerMove {
                x_px: 3839.0,
                y_px: 540.0,
                dx_px: dx,
                dy_px: 0.0,
                now_ms: base_c + dt_ms,
            });
        }

        let mut sid_c = None;
        let mut saw_c_enter = false;
        let mut saw_c_frame = false;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        while tokio::time::Instant::now() < deadline && !(saw_c_enter && saw_c_frame) {
            if let Ok(Some(note)) =
                tokio::time::timeout(Duration::from_millis(200), hub_host.notifications.recv())
                    .await
            {
                match note {
                    HubNotification::SlideFocusEntered {
                        device_id,
                        edge,
                        monitor_index,
                        return_edge_occupied,
                        ..
                    } if device_id == dev_c.id => {
                        assert_eq!(edge, Edge::Right);
                        assert_eq!(monitor_index, 1);
                        assert!(
                            return_edge_occupied,
                            "Monitor 1's Left edge borders Monitor 0 so return_edge_occupied must be true"
                        );
                        saw_c_enter = true;
                    }
                    HubNotification::UspStreamStarted {
                        session_id,
                        target,
                        ..
                    } if target.as_ref() == Some(&dev_c.id) => {
                        sid_c = Some(session_id);
                    }
                    HubNotification::UspStreamFrame(frame)
                        if frame.source.as_ref() == Some(&dev_c.id) =>
                    {
                        sid_c.get_or_insert(frame.session_id);
                        saw_c_frame = true;
                    }
                    HubNotification::UspStreamStopped { target, reason, .. } => {
                        panic!("stream stopped before first frame: {target:?} ({reason})");
                    }
                    _ => {}
                }
            }
        }
        assert!(
            saw_c_enter,
            "expected SlideFocusEntered for Peer C on monitor 1"
        );
        assert!(
            saw_c_frame,
            "expected live USP frame for Peer C, session={sid_c:?}"
        );
        let sid_c = sid_c.expect("Peer C session_id");

        // 2. Move across OS-internal seam (A | B) onto Monitor 0 (A) and push A's left outer edge ->
        //    enters Peer D on monitor 0 concurrently WITHOUT stopping Peer C on monitor 1!
        let base_d = (test_origin.elapsed().as_millis() as u64).max(base_c + 1_000);
        for &(x_px, dx, dt_ms) in &[
            (1920.0, -8.0, 0),
            (1919.0, -8.0, 20),
            (960.0, -8.0, 40),
            (0.0, -4.0, 100),
            (0.0, -4.0, 170),
            (0.0, -4.0, 230),
            (0.0, -4.0, 330),
        ] {
            mock_host.emit_event(PlatformEvent::PointerMove {
                x_px,
                y_px: 540.0,
                dx_px: dx,
                dy_px: 0.0,
                now_ms: base_d + dt_ms,
            });
        }

        let mut sid_d = None;
        let mut saw_c_return_strip = false;
        let mut saw_d_enter = false;
        let mut saw_c_concurrent_frame = false;
        let mut saw_d_concurrent_frame = false;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        while tokio::time::Instant::now() < deadline
            && !(saw_c_return_strip
                && saw_d_enter
                && saw_c_concurrent_frame
                && saw_d_concurrent_frame)
        {
            if let Ok(Some(note)) =
                tokio::time::timeout(Duration::from_millis(200), hub_host.notifications.recv())
                    .await
            {
                match note {
                    HubNotification::SlideReturnStripOffered {
                        device_id,
                        source_monitor_index,
                        exit_monitor_index,
                        exit_edge,
                        ..
                    } if device_id == dev_c.id => {
                        assert_eq!(source_monitor_index, 1);
                        assert_eq!(exit_monitor_index, 0);
                        assert_eq!(exit_edge, Edge::Right);
                        saw_c_return_strip = true;
                    }
                    HubNotification::SlideFocusEntered {
                        device_id,
                        edge,
                        monitor_index,
                        return_edge_occupied,
                        ..
                    } if device_id == dev_d.id => {
                        assert_eq!(edge, Edge::Left);
                        assert_eq!(monitor_index, 0);
                        assert!(
                            return_edge_occupied,
                            "Monitor 0's Right edge borders Monitor 1 so return_edge_occupied must be true"
                        );
                        saw_d_enter = true;
                    }
                    HubNotification::SlideFocusExited { device_id, .. } => {
                        panic!("entering Peer D on Monitor 0 must NOT exit {device_id}");
                    }
                    HubNotification::UspStreamStopped { target, reason, .. } => {
                        panic!("entering Peer D on Monitor 0 must NOT stop {target:?} ({reason})");
                    }
                    HubNotification::UspStreamStarted {
                        session_id,
                        target,
                        ..
                    } if target.as_ref() == Some(&dev_d.id) => {
                        sid_d = Some(session_id);
                    }
                    HubNotification::UspStreamFrame(frame) => {
                        if frame.source.as_ref() == Some(&dev_d.id) {
                            sid_d.get_or_insert(frame.session_id);
                            saw_d_concurrent_frame = true;
                        } else if frame.source.as_ref() == Some(&dev_c.id) && saw_d_enter {
                            saw_c_concurrent_frame = true;
                        }
                    }
                    _ => {}
                }
            }
        }
        assert!(
            saw_c_return_strip,
            "crossing B -> A across OS-internal seam must emit SlideReturnStripOffered on A's right edge"
        );
        assert!(saw_d_enter, "expected SlideFocusEntered for Peer D on monitor 0");
        assert!(saw_d_concurrent_frame, "expected live USP frames from Peer D");
        assert!(
            saw_c_concurrent_frame,
            "Peer C stream must remain live concurrently after Monitor 0 enters Peer D"
        );
        let sid_d = sid_d.expect("Peer D session_id");
        assert_ne!(sid_c, sid_d);

        let snap_both = client.snapshot().await.unwrap();
        assert_eq!(
            snap_both.active_slides.get(&0),
            Some(&(dev_d.id.clone(), Edge::Left))
        );
        assert_eq!(
            snap_both.active_slides.get(&1),
            Some(&(dev_c.id.clone(), Edge::Right))
        );
        assert_eq!(client.usp_active_workers().await.unwrap(), 2);

        // 3. Explicit per-monitor exit on Monitor 1 (e.g. clicking the A-side exit return strip or
        //    Esc × 2) restores Monitor 1 WITHOUT affecting Monitor 0's slide slot or Peer D's stream!
        client.exit_slide_monitor(1).unwrap();
        let mut saw_c_exit = false;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while tokio::time::Instant::now() < deadline && !saw_c_exit {
            if let Ok(Some(HubNotification::SlideFocusExited {
                device_id,
                edge,
                monitor_index,
            })) = tokio::time::timeout(Duration::from_millis(200), hub_host.notifications.recv())
                .await
            {
                assert_eq!(device_id, dev_c.id);
                assert_eq!(edge, Edge::Right);
                assert_eq!(monitor_index, 1);
                saw_c_exit = true;
            }
        }
        assert!(
            saw_c_exit,
            "exit_slide_monitor(1) must emit SlideFocusExited for monitor 1"
        );

        let snap_after_toggle = client.snapshot().await.unwrap();
        assert!(
            !snap_after_toggle.active_slides.contains_key(&1),
            "Monitor 1 must be restored to LocalNative"
        );
        assert_eq!(
            snap_after_toggle.active_slides.get(&0),
            Some(&(dev_d.id.clone(), Edge::Left)),
            "Monitor 0 must remain hosting Peer D after Monitor 1 toggles back"
        );

        // Stopping Peer C's stream explicitly leaves Peer D's stream delivering frames!
        client
            .stop_usp_stream(Some(sid_c), Some("monitor 1 restored".to_owned()))
            .unwrap();
        let mut saw_d_still_live = false;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        while tokio::time::Instant::now() < deadline && !saw_d_still_live {
            if let Ok(Some(HubNotification::UspStreamFrame(frame))) =
                tokio::time::timeout(Duration::from_millis(200), hub_host.notifications.recv())
                    .await
                && frame.session_id == sid_d
            {
                saw_d_still_live = true;
            }
        }
        assert!(saw_d_still_live, "Peer D stream must survive Monitor 1 teardown");

        // 4. Disconnecting Peer D cleanly tears down Monitor 0's slide slot and stream.
        hub_host
            .send(HubCommand::RemovePeer {
                device_id: dev_d.id.clone(),
            })
            .unwrap();
        let mut saw_d_exit = false;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while tokio::time::Instant::now() < deadline && !saw_d_exit {
            if let Ok(Some(HubNotification::SlideFocusExited {
                device_id,
                monitor_index,
                ..
            })) = tokio::time::timeout(Duration::from_millis(200), hub_host.notifications.recv())
                .await
                && device_id == dev_d.id
            {
                assert_eq!(monitor_index, 0);
                saw_d_exit = true;
            }
        }
        assert!(saw_d_exit, "disconnecting Peer D must exit Monitor 0 slide slot");
        assert!(client.snapshot().await.unwrap().active_slides.is_empty());

        node_host.close("done");
        node_c.close("done");
        node_d.close("done");
        let _ = hub_host.shutdown().await;
        let _ = hub_c.shutdown().await;
        let _ = hub_d.shutdown().await;
    }

    #[test]
    fn local_monitor_index_and_warp_handle_staggered_and_negative_origin_monitors() {
        // macOS dual-monitor where secondary display is to the LEFT and vertically staggered:
        // Native coords: primary = (0, 0, 1920, 1080), left secondary = (-1920, 300, 1920, 1080).
        // Normalized union space:
        //   monitor 0 (primary):   x=1920, y=0,   w=1920, h=1080  (primary_offset = (1920, 0))
        //   monitor 1 (secondary): x=0,    y=300, w=1920, h=1080
        let display = DisplaySpec::from_diagonal_inches(3840, 1380, 34.0, 2.0);
        let device = DeviceInfo::new(
            DeviceId::new("mac-stagger"),
            "Mac Stagger",
            Platform::MacOs,
            DeviceRole::Control,
            display,
            DeviceCapabilities::desktop_full(),
        );
        let (mock, bundle) = MockPlatform::create();
        let (services, _rx) = split_platform_bundle(bundle).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let cfg = HubConfig::new(Edge::Right, dir.path().to_owned());
        let (mut hub, _client, _cmd, _wire, _notify) =
            DeskHubRuntime::build(device, services, cfg).unwrap();

        hub.update_desktop(
            unbezel_platform::DesktopGeometry {
                display,
                monitors: vec![
                    unbezel_proto::MonitorRect {
                        x: 1920,
                        y: 0,
                        width: 1920,
                        height: 1080,
                    },
                    unbezel_proto::MonitorRect {
                        x: 0,
                        y: 300,
                        width: 1920,
                        height: 1080,
                    },
                ],
            },
            100,
        );
        assert_eq!(hub.primary_offset, (1920.0, 0.0));

        // Monitor detection handles staggered rects and L-shaped dead corner cleanly.
        assert_eq!(hub.local_monitor_index_at(2000.0, 100.0), 0);
        assert_eq!(hub.local_monitor_index_at(500.0, 600.0), 1);
        assert_eq!(hub.local_monitor_index_at(1910.0, 50.0), 0); // dead corner closer to monitor 0

        // Warp onto Monitor 0's Left edge at frac=0.5 (y=540, which borders Monitor 1 -> OsInternal):
        // must use 56 px safe inset in union space and subtract primary_offset (1920, 0)!
        hub.warp_local_slide_monitor_cursor(0, Edge::Left, 0.5);
        assert_eq!(hub.last_local_cursor_px, Some((1920.0 + 56.0, 539.5)));
        assert_eq!(mock.cursor_position(), (56.0, 539.5));
        assert_eq!(hub.local_monitor_index(), 0);

        // Warp onto Monitor 1's Left edge at frac=0.5 (OsOuter):
        // must use 16 px inset in union space -> native X = 16 - 1920 = -1904!
        hub.warp_local_slide_monitor_cursor(1, Edge::Left, 0.5);
        assert_eq!(hub.last_local_cursor_px, Some((16.0, 300.0 + 539.5)));
        assert_eq!(mock.cursor_position(), (-1904.0, 839.5));
        assert_eq!(hub.local_monitor_index(), 1);
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn stop_usp_stream_for_peer_cancels_only_target_and_preserves_sibling_peers() {
        let device = make_device("viewer", Platform::Windows, 3840, 1080, 32.0);
        let (_mock, bundle) = MockPlatform::create();
        let (services, _rx) = split_platform_bundle(bundle).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let cfg = HubConfig::new(Edge::Right, dir.path().to_owned());
        let (mut hub, _client, _cmd, _wire, mut notify_rx) =
            DeskHubRuntime::build(device, services, cfg).unwrap();

        let peer_c = DeviceId::new("peer-c");
        let peer_d = DeviceId::new("peer-d");
        let now = Instant::now();

        hub.active_usp_viewers.insert(
            peer_c.clone(),
            ActiveUspViewerEntry {
                session_id: 101,
                display_index: 0,
            },
        );
        hub.usp_prewarm_sessions.insert(peer_c.clone(), 101);
        hub.usp_prewarm_retreat_deadlines
            .insert(peer_c.clone(), (101, now + Duration::from_secs(5)));
        let pending_c = PendingRelayViewer {
            nonce: 11,
            display_index: 0,
            request_id: 701,
        };
        hub.in_flight_relayed_offers
            .insert(peer_c.clone(), pending_c);
        hub.usp_prewarm_pending_nonces.insert(peer_c.clone(), 11);
        let (reply_c, mut rx_c) = oneshot::channel();
        hub.pending_usp_cap_starts.insert(
            peer_c.clone(),
            PendingUspCapStart {
                peer_id: peer_c.clone(),
                conn_gen: 1,
                request: UspStreamRequest {
                    request_id: 701,
                    ..Default::default()
                },
                reply: reply_c,
                deadline: now + Duration::from_secs(5),
            },
        );

        hub.active_usp_viewers.insert(
            peer_d.clone(),
            ActiveUspViewerEntry {
                session_id: 202,
                display_index: 1,
            },
        );
        hub.usp_prewarm_sessions.insert(peer_d.clone(), 202);
        hub.usp_prewarm_retreat_deadlines
            .insert(peer_d.clone(), (202, now + Duration::from_secs(5)));
        hub.in_flight_relayed_offers.insert(
            peer_d.clone(),
            PendingRelayViewer {
                nonce: 22,
                display_index: 1,
                request_id: 702,
            },
        );
        hub.usp_prewarm_pending_nonces.insert(peer_d.clone(), 22);
        let (reply_d, mut rx_d) = oneshot::channel();
        hub.pending_usp_cap_starts.insert(
            peer_d.clone(),
            PendingUspCapStart {
                peer_id: peer_d.clone(),
                conn_gen: 2,
                request: UspStreamRequest {
                    request_id: 702,
                    ..Default::default()
                },
                reply: reply_d,
                deadline: now + Duration::from_secs(5),
            },
        );

        // Cancel ONLY Peer D (as when Monitor 0 closes before session_id is assigned).
        hub.handle_command(HubCommand::StopUspStreamForPeer {
            target: Some(peer_d.clone()),
            reason: Some("cancel peer d".to_owned()),
        })
        .await;

        assert!(rx_d.try_recv().unwrap().is_err());
        assert!(!hub.active_usp_viewers.contains_key(&peer_d));
        assert!(!hub.usp_prewarm_sessions.contains_key(&peer_d));
        assert!(!hub.usp_prewarm_retreat_deadlines.contains_key(&peer_d));
        assert!(!hub.in_flight_relayed_offers.contains_key(&peer_d));
        assert!(!hub.usp_prewarm_pending_nonces.contains_key(&peer_d));
        assert!(!hub.pending_usp_cap_starts.contains_key(&peer_d));

        let mut saw_d_stopped = false;
        while let Ok(note) = notify_rx.try_recv() {
            if let HubNotification::UspStreamStopped {
                request_id,
                target,
                ..
            } = note
            {
                assert_eq!(target.as_ref(), Some(&peer_d));
                assert_eq!(request_id, 702);
                saw_d_stopped = true;
            }
        }
        assert!(saw_d_stopped);

        // Every Peer C entry must remain 100% untouched!
        assert_eq!(rx_c.try_recv(), Err(oneshot::error::TryRecvError::Empty));
        assert_eq!(
            hub.active_usp_viewers.get(&peer_c),
            Some(&ActiveUspViewerEntry {
                session_id: 101,
                display_index: 0,
            })
        );
        assert_eq!(hub.usp_prewarm_sessions.get(&peer_c), Some(&101));
        assert!(hub.usp_prewarm_retreat_deadlines.contains_key(&peer_c));
        assert_eq!(hub.in_flight_relayed_offers.get(&peer_c), Some(&pending_c));
        assert_eq!(hub.usp_prewarm_pending_nonces.get(&peer_c), Some(&11));
        assert!(hub.pending_usp_cap_starts.contains_key(&peer_c));

        // Stopping target=None (local loopback only) must ALSO preserve Peer C!
        hub.handle_command(HubCommand::StopUspStreamForPeer {
            target: None,
            reason: None,
        })
        .await;
        assert_eq!(rx_c.try_recv(), Err(oneshot::error::TryRecvError::Empty));
        assert!(hub.active_usp_viewers.contains_key(&peer_c));
        assert!(hub.in_flight_relayed_offers.contains_key(&peer_c));
        assert!(hub.pending_usp_cap_starts.contains_key(&peer_c));

        hub.shutdown_all_peers();
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn drag_edge_approach_tracks_monitor_index_and_clears_old_monitor_on_cross_or_release() {
        let display = DisplaySpec::from_diagonal_inches(3840, 1080, 32.0, 1.0);
        let device = DeviceInfo::new(
            DeviceId::new("win-drag-dual"),
            "Win Drag Dual",
            Platform::Windows,
            DeviceRole::Control,
            display,
            DeviceCapabilities::desktop_full(),
        );
        let (_mock, bundle) = MockPlatform::create();
        let (services, _rx) = split_platform_bundle(bundle).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let cfg = HubConfig::new(Edge::Right, dir.path().to_owned());
        let (mut hub, _client, _cmd, _wire, mut notify_rx) =
            DeskHubRuntime::build(device, services, cfg).unwrap();

        hub.update_desktop(
            unbezel_platform::DesktopGeometry {
                display,
                monitors: vec![
                    unbezel_proto::MonitorRect {
                        x: 0,
                        y: 0,
                        width: 1920,
                        height: 1080,
                    },
                    unbezel_proto::MonitorRect {
                        x: 1920,
                        y: 0,
                        width: 1920,
                        height: 1080,
                    },
                ],
            },
            100,
        );

        let peer_c = make_device("peer-c", Platform::MacOs, 1920, 1080, 14.0);
        let peer_d = make_device("peer-d", Platform::Linux, 1920, 1080, 14.0);
        hub.engine
            .place_or_move_peer_relative(
                peer_c.clone(),
                Edge::Right,
                default_alignment_for_edge(Edge::Right),
                200,
            )
            .unwrap();
        hub.engine
            .place_or_move_peer_relative(
                peer_d.clone(),
                Edge::Left,
                default_alignment_for_edge(Edge::Left),
                200,
            )
            .unwrap();
        while notify_rx.try_recv().is_ok() {}

        // 1. Drag against Monitor 1's right outer edge -> active on monitor 1.
        hub.last_local_cursor_px = Some((3839.0, 540.0));
        hub.update_drag_edge_approach(3839.0, 540.0, 4.0, 0.0);
        let mut events = Vec::new();
        while let Ok(HubNotification::EdgeApproach {
            device_id,
            edge,
            progress,
            monitor_index,
            file_drag,
            ..
        }) = notify_rx.try_recv()
        {
            events.push((device_id, edge, progress, monitor_index, file_drag));
        }
        assert_eq!(
            events,
            vec![(peer_c.id.clone(), Edge::Right, 0.5, 1, true)]
        );

        // 2. Drag moves onto Monitor 0's left outer edge -> MUST clear Monitor 1 first, then light up Monitor 0!
        hub.last_local_cursor_px = Some((0.0, 540.0));
        hub.update_drag_edge_approach(0.0, 540.0, -4.0, 0.0);
        events.clear();
        while let Ok(HubNotification::EdgeApproach {
            device_id,
            edge,
            progress,
            monitor_index,
            file_drag,
            ..
        }) = notify_rx.try_recv()
        {
            events.push((device_id, edge, progress, monitor_index, file_drag));
        }
        assert_eq!(
            events,
            vec![
                (peer_c.id.clone(), Edge::Right, 0.0, 1, false),
                (peer_d.id.clone(), Edge::Left, 0.5, 0, true),
            ],
            "switching drag target across monitors must clear old monitor_index before lighting new monitor_index"
        );

        // 3. Cursor moves back onto Monitor 1 before drag release -> clear MUST still clear stored Monitor 0!
        hub.last_local_cursor_px = Some((3000.0, 540.0));
        hub.clear_drag_edge_approach();
        events.clear();
        while let Ok(HubNotification::EdgeApproach {
            device_id,
            edge,
            progress,
            monitor_index,
            file_drag,
            ..
        }) = notify_rx.try_recv()
        {
            events.push((device_id, edge, progress, monitor_index, file_drag));
        }
        assert_eq!(
            events,
            vec![(peer_d.id.clone(), Edge::Left, 0.0, 0, false)],
            "clear_drag_edge_approach must use stored monitor_index, not current cursor monitor"
        );
    }

    #[test]
    fn auto_clipboard_dedup_window_expires_and_distinguishes_mime_and_digest() {
        let t0 = Instant::now();
        let entry = MaterializedClipboardDigest {
            mime_type: "text/plain".to_owned(),
            blake3_hex: "abc123".to_owned(),
            at: t0,
        };
        assert!(entry.matches_auto_dedup(
            "text/plain",
            "abc123",
            t0 + AUTO_CLIPBOARD_DEDUP_WINDOW.saturating_sub(Duration::from_millis(1)),
        ));
        assert!(!entry.matches_auto_dedup(
            "text/plain",
            "abc123",
            t0 + AUTO_CLIPBOARD_DEDUP_WINDOW,
        ));
        assert!(!entry.matches_auto_dedup("image/png", "abc123", t0));
        assert!(!entry.matches_auto_dedup("text/plain", "def456", t0));
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn edge_approach_resets_and_multi_attempt_slide_entry_recorded_in_perf_logs_flight_and_trace()
    {
        let display = DisplaySpec::from_diagonal_inches(1920, 1080, 27.0, 1.0);
        let device = DeviceInfo::new(
            DeviceId::new("local-edge-diag"),
            "Local Edge Diag",
            Platform::MacOs,
            DeviceRole::Control,
            display,
            DeviceCapabilities::desktop_full(),
        );
        let (_mock, bundle) = MockPlatform::create();
        let (services, _rx) = split_platform_bundle(bundle).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let cfg = HubConfig::new(Edge::Right, dir.path().to_owned());
        let (mut hub, _client, _cmd, _wire, _notify_rx) =
            DeskHubRuntime::build(device, services, cfg).unwrap();

        let peer = make_device("peer-edge-diag", Platform::Windows, 1920, 1080, 27.0);
        let _ = hub
            .handle_command(HubCommand::UpsertReachablePeer {
                device: peer.clone(),
                fingerprint: "aa".repeat(32),
                origin_mm: None,
                preferred_edge: Some(Edge::Right),
            })
            .await;
        hub.dispatch_engine(EngineInput::SetPeerCrossingMode {
            device: peer.id.clone(),
            mode: CrossingMode::SlideScreen,
        });

        let _ = hub.usp_streams.diag().trace().start(30);

        // Attempt 1: push right edge, then inward micro-jitter resets dwell.
        hub.handle_platform_event(PlatformEvent::PointerMove {
            x_px: 1919.0,
            y_px: 540.0,
            dx_px: 4.0,
            dy_px: 0.0,
            now_ms: 1_000,
        })
        .await;
        hub.handle_platform_event(PlatformEvent::PointerMove {
            x_px: 1919.0,
            y_px: 540.0,
            dx_px: -1.0,
            dy_px: 0.0,
            now_ms: 1_040,
        })
        .await;

        // Attempt 2: push right edge, then diagonal drift > 12 px resets dwell.
        hub.handle_platform_event(PlatformEvent::PointerMove {
            x_px: 1919.0,
            y_px: 540.0,
            dx_px: 4.0,
            dy_px: 0.0,
            now_ms: 1_100,
        })
        .await;
        hub.handle_platform_event(PlatformEvent::PointerMove {
            x_px: 1919.0,
            y_px: 558.0,
            dx_px: 0.0,
            dy_px: 18.0,
            now_ms: 1_130,
        })
        .await;

        // Simulate a UI edge-glow window reopen during approach.
        let _ = hub
            .handle_command(HubCommand::RecordEdgeGlowEvent {
                reopen: true,
                detail: "edge_glow reopen mon=0 edge=Right progress=0.30".to_owned(),
            })
            .await;

        // Attempt 3: sustained dwell past 200 ms enters slide viewport.
        hub.handle_platform_event(PlatformEvent::PointerMove {
            x_px: 1919.0,
            y_px: 540.0,
            dx_px: 4.0,
            dy_px: 0.0,
            now_ms: 1_200,
        })
        .await;
        hub.handle_platform_event(PlatformEvent::PointerMove {
            x_px: 1919.0,
            y_px: 540.0,
            dx_px: 2.0,
            dy_px: 0.0,
            now_ms: 1_430,
        })
        .await;

        let snap = hub.flight.snapshot(hub.local_device.id.as_str(), hub.now_ms(), &[]);
        assert_eq!(snap.counters.edge_approach_starts, 3);
        assert_eq!(snap.counters.edge_approach_resets, 2);
        assert_eq!(snap.counters.edge_glow_reopens, 1);

        let edge_logs: Vec<String> = hub
            .log_store
            .recent(64)
            .into_iter()
            .filter(|e| e.subsystem == "edge")
            .map(|e| e.message)
            .collect();
        assert!(
            edge_logs.iter().any(|m| m.contains("reason=inward_delta")),
            "expected inward_delta reset log: {edge_logs:?}"
        );
        assert!(
            edge_logs.iter().any(|m| m.contains("reason=ortho_overflow")),
            "expected ortho_overflow reset log: {edge_logs:?}"
        );
        assert!(
            edge_logs.iter().any(|m| m.contains("edge_glow reopen")),
            "expected edge_glow reopen log: {edge_logs:?}"
        );
        assert!(
            edge_logs
                .iter()
                .any(|m| m.contains("edge slide enter") && m.contains("attempts=3")),
            "expected multi-attempt slide enter log: {edge_logs:?}"
        );

        assert!(
            snap.recent_events
                .iter()
                .any(|ev| ev.kind == FlightEventKind::EdgeApproach),
            "expected FlightEventKind::EdgeApproach in flight ring"
        );

        let trace_samples = hub.usp_streams.diag().trace().snapshot_samples();
        let edge_trace_count = trace_samples
            .iter()
            .filter(|s| s.kind == TraceEventKind::EdgeApproach)
            .count();
        assert!(
            edge_trace_count >= 5,
            "expected start/reset/reopen/enter trace samples, got {edge_trace_count}"
        );
    }

    #[test]
    fn record_usp_prewarm_request_preserves_display_index_and_request_id() {
        let peer = "hub-prewarm-display-index-test-peer";
        let req0 = allocate_usp_prewarm_request_id();
        record_usp_prewarm_request(peer, req0, 1);
        assert_eq!(latest_usp_prewarm_request_for_peer(peer), Some((req0, 1)));
        assert_eq!(latest_usp_prewarm_request_id_for_peer(peer), Some(req0));

        let req1 = allocate_usp_prewarm_request_id();
        record_usp_prewarm_request(peer, req1, 2);
        assert_eq!(latest_usp_prewarm_request_for_peer(peer), Some((req1, 2)));
        assert_eq!(latest_usp_prewarm_request_id_for_peer(peer), Some(req1));
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn slide_enter_delivers_focus_before_unsupported_stop_and_supersedes_competing_relay_offer()
     {
        let dev_local = make_device("hub-local-order", Platform::MacOs, 1920, 1080, 16.0);
        let dev_peer = make_device("hub-peer-order", Platform::Windows, 5120, 1440, 49.0);
        let node_a = QuicNode::bind(
            SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
            dev_local.clone(),
            NodeIdentity::generate("hub-local-order").unwrap(),
            TrustStore::allow_pairing_tofu(),
            QuicConfig::default(),
        )
        .unwrap();
        let addr_a = node_a.local_addr().unwrap();
        let node_b = QuicNode::bind(
            SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
            dev_peer.clone(),
            NodeIdentity::generate("hub-peer-order").unwrap(),
            TrustStore::allow_pairing_tofu(),
            QuicConfig::default(),
        )
        .unwrap();
        let (sa, sb) = tokio::join!(node_a.accept(), node_b.connect(addr_a));

        let (_mock, bundle) = MockPlatform::create();
        let (services, _rx) = split_platform_bundle(bundle).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let cfg = HubConfig::new(Edge::Right, dir.path().to_owned());
        let (mut hub, _client, _cmd, _wire, mut notify_rx) =
            DeskHubRuntime::build(dev_local.clone(), services, cfg).unwrap();

        hub.add_peer(sa.unwrap().unwrap(), Some(Edge::Right), None);
        while notify_rx.try_recv().is_ok() {}

        // 1. Unsupported peer whose capability probe already timed out, WITH a stale prior
        //    request ID recorded in the global map:
        //    - Reserve publishes fresh `(req > stale_req, 1)` BEFORE `SlideFocusEntered`,
        //    - `SlideFocusEntered` is delivered strictly BEFORE `UspStreamStopped(req, is_error: true)`.
        let stale_req = allocate_usp_prewarm_request_id();
        record_usp_prewarm_request(dev_peer.id.as_str(), stale_req, 0);
        if let Some(p) = hub.peers.get_mut(&dev_peer.id) {
            p.supports_usp_stream = false;
            p.connected_at = Instant::now()
                .checked_sub(USP_CAP_PROBE_WAIT_TIMEOUT + Duration::from_secs(1))
                .expect("checked_sub");
        }
        hub.execute_effect(EngineEffect::SlideFocusEntered {
            target: dev_peer.id.clone(),
            edge: Edge::Right,
            travel_edge: Edge::Right,
            entry_display_index: 1,
            has_chained_parent: false,
            monitor_index: 0,
            return_edge_occupied: false,
            needs_connect: false,
        });
        let (published_req, published_disp) =
            latest_usp_prewarm_request_for_peer(dev_peer.id.as_str())
                .expect("new request must overwrite stale entry");
        assert!(
            published_req > stale_req && published_disp == 1,
            "fresh reserved request ({published_req}, {published_disp}) must supersede stale {stale_req}"
        );
        let mut order: Vec<&'static str> = Vec::new();
        let mut stop_req_id = None;
        while let Ok(note) = notify_rx.try_recv() {
            match note {
                HubNotification::SlideFocusEntered { device_id, .. }
                    if device_id == dev_peer.id =>
                {
                    order.push("entered");
                }
                HubNotification::UspStreamStopped {
                    request_id,
                    target: Some(t),
                    is_error: true,
                    reason,
                    ..
                } if t == dev_peer.id && reason.contains("platform_unsupported") => {
                    stop_req_id = Some(request_id);
                    order.push("unsupported_stop");
                }
                _ => {}
            }
        }
        assert_eq!(
            order,
            vec!["entered", "unsupported_stop"],
            "SlideFocusEntered must precede synchronous terminal UspStreamStopped"
        );
        assert_eq!(
            stop_req_id,
            Some(published_req),
            "terminal stop must match the exact reserved request published before focus"
        );

        // 2. Competing relay `0 -> 1 -> 0`: an established display-0 session plus an in-flight
        //    relayed offer for display-1 must NOT early-return onto display 0 with stale `(r1, 1)`;
        //    pre-warming display 0 supersedes the pending display-1 offer with fresh `(r2 > r1, 0)`.
        if let Some(p) = hub.peers.get_mut(&dev_peer.id) {
            p.supports_usp_stream = true;
        }
        let r1 = allocate_usp_prewarm_request_id();
        record_usp_prewarm_request(dev_peer.id.as_str(), r1, 1);
        hub.active_usp_viewers.insert(
            dev_peer.id.clone(),
            ActiveUspViewerEntry {
                session_id: 400,
                display_index: 0,
            },
        );
        hub.in_flight_relayed_offers.insert(
            dev_peer.id.clone(),
            PendingRelayViewer {
                nonce: 77,
                display_index: 1,
                request_id: r1,
            },
        );
        hub.maybe_prewarm_usp_stream(&dev_peer.id, true, 0);
        assert!(
            hub.in_flight_relayed_offers
                .get(&dev_peer.id)
                .is_none_or(|p| p.nonce != 77),
            "stale competing relayed offer nonce=77 for display 1 must be cancelled"
        );
        let (r2, d2) = latest_usp_prewarm_request_for_peer(dev_peer.id.as_str())
            .expect("fresh pre-warm request must be published");
        assert!(r2 > r1, "expected monotonic r2 ({r2}) > r1 ({r1})");
        assert_eq!(
            d2, 0,
            "published pre-warm display must match requested display 0"
        );

        // 3. Retreat cleanup with BOTH an established prewarm session AND a superseded in-flight
        //    relay prewarm nonce:
        //    (a) Retreat expiring BEFORE relay completion cancels the pending nonce AND stops the
        //        established session.
        let past = Instant::now()
            .checked_sub(Duration::from_secs(1))
            .expect("checked_sub");
        hub.active_usp_viewers.insert(
            dev_peer.id.clone(),
            ActiveUspViewerEntry {
                session_id: 500,
                display_index: 0,
            },
        );
        hub.usp_prewarm_sessions.insert(dev_peer.id.clone(), 500);
        hub.in_flight_relayed_offers.insert(
            dev_peer.id.clone(),
            PendingRelayViewer {
                nonce: 88,
                display_index: 1,
                request_id: r2,
            },
        );
        hub.usp_prewarm_pending_nonces
            .insert(dev_peer.id.clone(), 88);
        hub.usp_prewarm_retreat_deadlines
            .insert(dev_peer.id.clone(), (500, past));
        hub.flush_prewarm_retreat_deadlines();
        assert!(
            !hub.in_flight_relayed_offers.contains_key(&dev_peer.id),
            "retreat expiry must cancel competing in-flight prewarm relay offer even when sid != 0"
        );
        assert!(
            !hub.usp_prewarm_pending_nonces.contains_key(&dev_peer.id),
            "retreat expiry must clear usp_prewarm_pending_nonces"
        );
        assert!(
            !hub.usp_prewarm_sessions.contains_key(&dev_peer.id),
            "retreat expiry must clear old established prewarm session"
        );

        //    (b) Relay completion BEFORE retreat expiry transfers the armed retreat deadline from
        //        the old session (500) to the newly prepared replacement session so retreat stops
        //        the replacement stream instead of leaking it indefinitely.
        let conn_gen = hub
            .peers
            .get(&dev_peer.id)
            .expect("peer connected")
            .conn_gen;
        hub.active_usp_viewers.insert(
            dev_peer.id.clone(),
            ActiveUspViewerEntry {
                session_id: 500,
                display_index: 0,
            },
        );
        hub.usp_prewarm_sessions.insert(dev_peer.id.clone(), 500);
        hub.in_flight_relayed_offers.insert(
            dev_peer.id.clone(),
            PendingRelayViewer {
                nonce: 99,
                display_index: 1,
                request_id: r2,
            },
        );
        hub.usp_prewarm_pending_nonces
            .insert(dev_peer.id.clone(), 99);
        hub.usp_prewarm_retreat_deadlines.insert(
            dev_peer.id.clone(),
            (500, Instant::now() + Duration::from_secs(30)),
        );
        let (reply_tx, _reply_rx) = oneshot::channel();
        hub.finish_relayed_viewer_offer(
            99,
            dev_peer.id.clone(),
            conn_gen,
            UspStreamRequest {
                request_id: r2,
                display_index: 1,
                ..UspStreamRequest::default()
            },
            true,
            reply_tx,
            None,
            None,
            None,
        );
        let replacement_sid = hub
            .usp_prewarm_sessions
            .get(&dev_peer.id)
            .copied()
            .expect("replacement relay prewarm must remain tracked in usp_prewarm_sessions");
        assert_ne!(replacement_sid, 500);
        assert_eq!(
            hub.usp_prewarm_retreat_deadlines
                .get(&dev_peer.id)
                .map(|&(sid, _)| sid),
            Some(replacement_sid),
            "retreat deadline armed against old session 500 must transfer to replacement session"
        );
        hub.usp_prewarm_retreat_deadlines
            .insert(dev_peer.id.clone(), (replacement_sid, past));
        hub.flush_prewarm_retreat_deadlines();
        assert!(
            !hub.usp_prewarm_sessions.contains_key(&dev_peer.id)
                && !hub.active_usp_viewers.contains_key(&dev_peer.id),
            "expired transferred retreat deadline must stop replacement prewarm session"
        );

        hub.shutdown_all_peers();
        sb.unwrap().close("done");
        node_a.close("done");
        node_b.close("done");
    }

    #[tokio::test]
    async fn non_top_parent_disconnect_publishes_updated_slide_stack() {
        let dev_local = make_device("stack-local", Platform::MacOs, 1920, 1080, 16.0);
        let dev_a = make_device("stack-peer-a", Platform::Windows, 1920, 1080, 24.0);
        let dev_b = make_device("stack-peer-b", Platform::Windows, 1920, 1080, 24.0);

        let (_mock, bundle) = MockPlatform::create();
        let (services, _rx) = split_platform_bundle(bundle).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let cfg = HubConfig::new(Edge::Right, dir.path().to_owned());
        let (mut hub, _client, _cmd, _wire, mut notify_rx) =
            DeskHubRuntime::build(dev_local.clone(), services, cfg).unwrap();

        let _ = hub.engine.place_or_move_peer_relative(
            dev_a.clone(),
            Edge::Right,
            Alignment::Center,
            100,
        );
        let _ = hub.engine.upsert_peer_device(
            unbezel_core::PlacedDevice::new(
                dev_b.clone(),
                dev_local.display.physical_width_mm + dev_a.display.physical_width_mm,
                0.0,
            ),
            100,
        );
        hub.dispatch_engine(EngineInput::PeerConnected {
            device: dev_a.id.clone(),
            now_ms: 100,
        });
        hub.dispatch_engine(EngineInput::PeerConnected {
            device: dev_b.id.clone(),
            now_ms: 100,
        });
        hub.dispatch_engine(EngineInput::SetPeerCrossingMode {
            device: dev_a.id.clone(),
            mode: CrossingMode::SlideScreen,
        });
        hub.dispatch_engine(EngineInput::SetPeerCrossingMode {
            device: dev_b.id.clone(),
            mode: CrossingMode::SlideScreen,
        });
        hub.dispatch_engine(EngineInput::FocusDevice {
            target: dev_a.id.clone(),
            now_ms: 200,
        });
        hub.dispatch_engine(EngineInput::SlideCrossOuterEdge {
            monitor_index: 0,
            edge: Edge::Right,
            display_index: 0,
            cursor_frac: 0.5,
            now_ms: 300,
        });
        while notify_rx.try_recv().is_ok() {}

        // Non-top parent A disconnects while B remains active on monitor 0:
        // Hub MUST publish `SlideStacksUpdated` shrinking `[A, B]` -> `[B]`!
        hub.dispatch_engine(EngineInput::PeerDisconnected {
            device: dev_a.id.clone(),
            now_ms: 400,
        });
        let mut latest_stack: Option<Vec<DeviceId>> = None;
        while let Ok(note) = notify_rx.try_recv() {
            if let HubNotification::SlideStacksUpdated { stacks } = note {
                latest_stack = stacks.get(&0).cloned();
            }
        }
        assert_eq!(
            latest_stack,
            Some(vec![dev_b.id.clone()]),
            "disconnecting non-top parent A must publish authoritative stack [B]"
        );
        assert_eq!(
            hub.build_hub_snapshot().slide_stacks.get(&0),
            Some(&vec![dev_b.id.clone()])
        );
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn v4_peer_populates_capabilities_immediately_sends_zero_probes_and_bypasses_usp_wait() {
        let dev_a = make_device("v4-hub-mac", Platform::MacOs, 2560, 1440, 27.0);
        let dev_b = make_device("v4-peer-win", Platform::Windows, 1920, 1080, 24.0);
        let dev_no_usp = make_device("v4-peer-no-usp", Platform::Linux, 1920, 1080, 24.0);

        let node_a = QuicNode::bind(
            SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
            dev_a.clone(),
            NodeIdentity::generate("v4-hub-mac").unwrap(),
            TrustStore::allow_pairing_tofu(),
            QuicConfig::v4(),
        )
        .unwrap();
        let addr_a = node_a.local_addr().unwrap();

        let node_b = QuicNode::bind(
            SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
            dev_b.clone(),
            NodeIdentity::generate("v4-peer-win").unwrap(),
            TrustStore::allow_pairing_tofu(),
            QuicConfig::v4(),
        )
        .unwrap();

        let mut no_usp_cfg = QuicConfig::v4();
        no_usp_cfg.local_capabilities = Some(
            ControlCapabilities::for_platform(Platform::Linux)
                .without(ControlCapabilities::USP_STREAM),
        );
        let node_no_usp = QuicNode::bind(
            SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
            dev_no_usp.clone(),
            NodeIdentity::generate("v4-peer-no-usp").unwrap(),
            TrustStore::allow_pairing_tofu(),
            no_usp_cfg,
        )
        .unwrap();

        let (sa_b, sb) = tokio::join!(node_a.accept(), node_b.connect(addr_a));
        let sa_b = sa_b.unwrap().unwrap();
        let sb = sb.unwrap();
        assert!(sa_b.is_protocol_v4() && sb.is_protocol_v4());

        let (sa_no_usp, sb_no_usp) = tokio::join!(node_a.accept(), node_no_usp.connect(addr_a));
        let sa_no_usp = sa_no_usp.unwrap().unwrap();
        let sb_no_usp = sb_no_usp.unwrap();
        assert!(sa_no_usp.is_protocol_v4());

        // 1. Inspect `ConnectedPeer` state synchronously right after `add_peer` (0ms wait).
        let (_mock, bundle) = MockPlatform::create();
        let (services, _rx) = split_platform_bundle(bundle).unwrap();
        let mut cfg = HubConfig::new(Edge::Right, std::env::temp_dir());
        cfg.poll_local_clipboard = false;
        let (mut rt, _client, _cmd_rx, _wire_rx, mut notify_rx) =
            DeskHubRuntime::build(dev_a.clone(), services, cfg).unwrap();

        rt.add_peer(sa_b, Some(Edge::Right), None);
        let peer_b = &rt.peers[&dev_b.id];
        assert!(peer_b.heartbeat.negotiated);
        assert!(peer_b.table_metadata);
        assert!(peer_b.supports_tasks);
        assert!(peer_b.supports_diagnostics);
        assert!(peer_b.supports_gen_entry_warp);
        assert!(peer_b.supports_mouse_button_at);
        assert!(peer_b.supports_space_sync);
        assert!(peer_b.supports_layout_sync);
        assert!(peer_b.supports_clipboard_inline);
        assert!(peer_b.supports_drag);
        assert!(peer_b.supports_file_clipboard);
        assert!(peer_b.supports_screen_state);
        assert!(peer_b.supports_usp_stream);
        assert!(peer_b.supports_workspace_v1);
        assert!(peer_b.supports_device_notify);
        assert!(
            !peer_b.supports_monitors,
            "Standard link must not set monitors"
        );
        assert!(
            !peer_b.supports_wan_p2p,
            "Standard link must not set wan_p2p"
        );

        let mut saw_space_ready = false;
        let mut saw_layout_ready = false;
        while let Ok(note) = notify_rx.try_recv() {
            match note {
                HubNotification::SpaceSyncReady { peer_id } if peer_id == dev_b.id => {
                    saw_space_ready = true;
                }
                HubNotification::LayoutSyncReady { peer_id } if peer_id == dev_b.id => {
                    saw_layout_ready = true;
                }
                _ => {}
            }
        }
        assert!(
            saw_space_ready,
            "v4 Standard peer must emit SpaceSyncReady immediately"
        );
        assert!(
            saw_layout_ready,
            "v4 peer must emit LayoutSyncReady immediately"
        );

        // 2. Verify ZERO fake `TableSyncRequest` capability probes were sent over the wire by
        //    enqueueing a sentinel Heartbeat right after `add_peer` and draining everything before it.
        rt.enqueue_control(&dev_b.id, ControlMessage::Heartbeat { sent_at_ms: 4242 })
            .unwrap();
        let mut cap_probes_seen = 0usize;
        tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                match sb.recv_control().await.unwrap().unwrap() {
                    ControlMessage::TableSyncRequest { circle_id }
                        if circle_id.starts_with("__unbezel_") || circle_id.starts_with('\0') =>
                    {
                        cap_probes_seen += 1;
                    }
                    ControlMessage::Heartbeat { sent_at_ms: 4242 } => break,
                    _ => {}
                }
            }
        })
        .await
        .expect("heartbeat barrier on v4 peer");
        assert_eq!(
            cap_probes_seen, 0,
            "v4 <-> v4 connection must send ZERO fake TableSyncRequest capability probes"
        );

        // 3. Immediate USP readiness on v4 peer WITH USP_STREAM (0ms probe wait) -> StreamOffer sent!
        let (reply_tx, _reply_rx) = oneshot::channel();
        rt.handle_start_usp_stream(
            Some(dev_b.id.clone()),
            UspStreamRequest {
                request_id: 777,
                mode: unbezel_stream::StreamMode::SharpDesktop,
                max_width: 640,
                target_fps: 30,
                display_index: 0,
                enable_audio: false,
            },
            reply_tx,
        );
        assert!(
            rt.pending_usp_cap_starts.is_empty(),
            "v4 peer with USP_STREAM must never enqueue into pending_usp_cap_starts"
        );
        let saw_offer = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if let Ok(Some(ControlMessage::StreamOffer { .. })) = sb.recv_control().await {
                    return true;
                }
            }
        })
        .await
        .expect("v4 peer must receive StreamOffer immediately without cap-probe wait");
        assert!(saw_offer);

        // 4. V4 peer WITHOUT USP_STREAM bypasses `USP_CAP_PROBE_WAIT_TIMEOUT` (2,000 ms) and fails
        //    synchronously with `platform_unsupported`!
        rt.add_peer(sa_no_usp, Some(Edge::Left), None);
        assert!(!rt.peers[&dev_no_usp.id].supports_usp_stream);
        let started = Instant::now();
        let (no_usp_tx, no_usp_rx) = oneshot::channel();
        rt.handle_start_usp_stream(
            Some(dev_no_usp.id.clone()),
            UspStreamRequest {
                request_id: 778,
                mode: unbezel_stream::StreamMode::SharpDesktop,
                max_width: 640,
                target_fps: 30,
                display_index: 0,
                enable_audio: false,
            },
            no_usp_tx,
        );
        let err = no_usp_rx
            .await
            .expect("immediate reply")
            .expect_err("v4 peer without USP_STREAM must be rejected immediately");
        assert!(err.contains("platform_unsupported"), "got: {err}");
        assert!(
            started.elapsed() < Duration::from_millis(200),
            "v4 peer without USP_STREAM must bypass 2000ms USP_CAP_PROBE_WAIT_TIMEOUT, took {:?}",
            started.elapsed()
        );
        assert!(rt.pending_usp_cap_starts.is_empty());

        rt.shutdown_all_peers();
        sb.close("done");
        sb_no_usp.close("done");
        node_a.close("done");
        node_b.close("done");
        node_no_usp.close("done");
    }

    #[tokio::test]
    async fn v4_personal_link_populates_monitors_and_wan_p2p_with_zero_probes() {
        let dev_a = make_device("v4-pers-a", Platform::MacOs, 2560, 1440, 27.0);
        let dev_b = make_device("v4-pers-b", Platform::Windows, 1920, 1080, 24.0);

        let node_a = QuicNode::bind(
            SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
            dev_a.clone(),
            NodeIdentity::generate("v4-pers-a").unwrap(),
            TrustStore::allow_pairing_tofu(),
            QuicConfig::app_listener(),
        )
        .unwrap();
        let node_b = QuicNode::bind(
            SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
            dev_b.clone(),
            NodeIdentity::generate("v4-pers-b").unwrap(),
            TrustStore::allow_pairing_tofu(),
            QuicConfig::app_listener(),
        )
        .unwrap();

        let (sa, sb) = tokio::join!(
            node_a.accept(),
            node_b.connect_personal(
                node_a.local_addr().unwrap(),
                unbezel_transport::PersonalLink::Resume
            )
        );
        let sa = sa.unwrap().unwrap();
        let sb = sb.unwrap();
        assert!(sa.is_protocol_v4() && sb.is_protocol_v4());

        let (_mock, bundle) = MockPlatform::create();
        let (services, _rx) = split_platform_bundle(bundle).unwrap();
        let mut cfg = HubConfig::new(Edge::Right, std::env::temp_dir());
        cfg.poll_local_clipboard = false;
        let (mut rt, _client, _cmd_rx, _wire_rx, mut notify_rx) =
            DeskHubRuntime::build(dev_a.clone(), services, cfg).unwrap();

        rt.add_peer(sa, Some(Edge::Right), None);
        let peer_b = &rt.peers[&dev_b.id];
        assert!(peer_b.supports_monitors);
        assert!(peer_b.supports_wan_p2p);
        assert!(
            !peer_b.supports_space_sync,
            "PersonalLink must not set legacy space_sync"
        );

        let mut events: Vec<&'static str> = Vec::new();
        while let Ok(note) = notify_rx.try_recv() {
            match note {
                HubNotification::PersonalConnected { .. } => events.push("personal_connected"),
                HubNotification::PeerConnected(_) => events.push("peer_connected"),
                HubNotification::WanP2pReady { peer_id, .. } if peer_id == dev_b.id => {
                    events.push("wan_p2p_ready");
                }
                HubNotification::LayoutSyncReady { peer_id } if peer_id == dev_b.id => {
                    events.push("layout_sync_ready");
                }
                _ => {}
            }
        }
        assert!(events.contains(&"wan_p2p_ready"));
        assert!(events.contains(&"layout_sync_ready"));
        let conn_pos = events.iter().position(|&e| e == "peer_connected").unwrap();
        let p2p_pos = events.iter().position(|&e| e == "wan_p2p_ready").unwrap();
        assert!(
            conn_pos < p2p_pos,
            "PeerConnected must precede WanP2pReady: {events:?}"
        );

        rt.enqueue_control(&dev_b.id, ControlMessage::Heartbeat { sent_at_ms: 9191 })
            .unwrap();
        tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                match sb.recv_control().await.unwrap().unwrap() {
                    ControlMessage::TableSyncRequest { circle_id }
                        if circle_id.starts_with("__unbezel_") || circle_id.starts_with('\0') =>
                    {
                        panic!("v4 personal peer must not receive legacy cap probe `{circle_id}`");
                    }
                    ControlMessage::Heartbeat { sent_at_ms: 9191 } => break,
                    _ => {}
                }
            }
        })
        .await
        .expect("heartbeat barrier on v4 personal peer");

        rt.shutdown_all_peers();
        sb.close("done");
        node_a.close("done");
        node_b.close("done");
    }

    #[tokio::test]
    async fn v4_hub_falls_back_to_v3_capability_probes_when_peer_is_legacy_v3() {
        let dev_v4 = make_device("v4-modern", Platform::MacOs, 2560, 1440, 27.0);
        let dev_v3 = make_device("v3-legacy", Platform::Windows, 1920, 1080, 24.0);

        let node_v4 = QuicNode::bind(
            SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
            dev_v4.clone(),
            NodeIdentity::generate("v4-modern").unwrap(),
            TrustStore::allow_pairing_tofu(),
            QuicConfig::v4(),
        )
        .unwrap();
        let node_v3 = QuicNode::bind(
            SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
            dev_v3.clone(),
            NodeIdentity::generate("v3-legacy").unwrap(),
            TrustStore::allow_pairing_tofu(),
            QuicConfig::legacy_v3(),
        )
        .unwrap();

        let (s_v4, s_v3) = tokio::join!(
            node_v4.connect(node_v3.local_addr().unwrap()),
            node_v3.accept()
        );
        let s_v4 = s_v4.unwrap();
        let s_v3 = s_v3.unwrap().unwrap();
        assert!(!s_v4.is_protocol_v4() && !s_v3.is_protocol_v4());

        let (_mock, bundle) = MockPlatform::create();
        let (services, _rx) = split_platform_bundle(bundle).unwrap();
        let mut cfg = HubConfig::new(Edge::Right, std::env::temp_dir());
        cfg.poll_local_clipboard = false;
        let (mut rt, _client, _cmd_rx, _wire_rx, _notify_rx) =
            DeskHubRuntime::build(dev_v4.clone(), services, cfg).unwrap();

        rt.add_peer(s_v4, Some(Edge::Right), None);
        // Legacy v3 peer starts with all flags false until probes arrive.
        assert!(!rt.peers[&dev_v3.id].supports_usp_stream);
        assert!(!rt.peers[&dev_v3.id].supports_workspace_v1);

        // Modern v4 hub MUST still send legacy `TableSyncRequest` probes to a v3 peer.
        let mut saw_usp_probe = false;
        let mut saw_workspace_probe = false;
        rt.enqueue_control(&dev_v3.id, ControlMessage::Heartbeat { sent_at_ms: 5555 })
            .unwrap();
        tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                match s_v3.recv_control().await.unwrap().unwrap() {
                    ControlMessage::TableSyncRequest { circle_id }
                        if circle_id == USP_STREAM_CAP_PROBE =>
                    {
                        saw_usp_probe = true;
                    }
                    ControlMessage::TableSyncRequest { circle_id }
                        if circle_id == workspace::WORKSPACE_CAP_PROBE =>
                    {
                        saw_workspace_probe = true;
                    }
                    ControlMessage::Heartbeat { sent_at_ms: 5555 } => break,
                    _ => {}
                }
            }
        })
        .await
        .expect("v3 legacy peer must receive legacy capability probes before heartbeat barrier");
        assert!(saw_usp_probe && saw_workspace_probe);

        rt.shutdown_all_peers();
        s_v3.close("done");
        node_v4.close("done");
        node_v3.close("done");
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn relay_clipboard_auto_limit_enforces_256kib_on_offers_and_actual_payloads_while_preserving_manual_and_direct()
     {
        use unbezel_proto::{PayloadId, PayloadKind, PayloadOffer};
        use unbezel_relay::{DynamicConfig, RelayServer, ServerConfig, TlsMode};
        use unbezel_transport::{
            NodeIdentity, QuicConfig, QuicNode, RelayControlEndpoint, TrustStore,
        };

        let server = RelayServer::start(ServerConfig {
            udp_listen: SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
            public_host: Some("127.0.0.1".to_owned()),
            control_listen: SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
            metrics_listen: None,
            workers: 1,
            dynamic: DynamicConfig::default(),
            default_ttl_secs: 120,
            admin_token: Some("adm_clip_test".to_owned()),
            account_tokens: vec![(1, "tok_clip_test".to_owned())],
            tls: TlsMode::SelfSignedEphemeral {
                sans: vec!["127.0.0.1".to_owned()],
            },
        })
        .await
        .unwrap();
        let endpoint = RelayControlEndpoint {
            control_addr: server.control_addr().to_string(),
            bearer_token: "tok_clip_test".to_owned(),
            tls_sha256_pin: server.tls_sha256_hex().to_owned(),
        };

        let dev_local = DeviceInfo::new(
            DeviceId::new("clip-local"),
            "clip-local",
            Platform::MacOs,
            DeviceRole::Control,
            DisplaySpec::from_diagonal_inches(1920, 1080, 24.0, 1.0),
            DeviceCapabilities::desktop_full(),
        );
        let dev_relay = DeviceInfo::new(
            DeviceId::new("clip-relay"),
            "clip-relay",
            Platform::Windows,
            DeviceRole::Control,
            DisplaySpec::from_diagonal_inches(1920, 1080, 24.0, 1.0),
            DeviceCapabilities::desktop_full(),
        );
        let dev_direct = DeviceInfo::new(
            DeviceId::new("clip-direct"),
            "clip-direct",
            Platform::Windows,
            DeviceRole::Control,
            DisplaySpec::from_diagonal_inches(1920, 1080, 24.0, 1.0),
            DeviceCapabilities::desktop_full(),
        );

        let id_local = NodeIdentity::generate("clip-local").unwrap();
        let id_relay = NodeIdentity::generate("clip-relay").unwrap();
        let id_direct = NodeIdentity::generate("clip-direct").unwrap();
        let fp_local = id_local.fingerprint();
        let fp_relay = id_relay.fingerprint();

        let trust_local = TrustStore::allow_pairing_tofu();
        trust_local.sync_approved_codes([fp_relay.full_hex(), id_direct.fingerprint().full_hex()]);
        let trust_relay = TrustStore::allow_pairing_tofu();
        trust_relay.sync_approved_codes([fp_local.full_hex()]);

        let mut relay_cfg = QuicConfig::app_listener();
        relay_cfg.accept_personal_links = true;
        relay_cfg.require_signed_links = true;
        let node_local = QuicNode::bind(
            SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
            dev_local.clone(),
            id_local,
            trust_local,
            relay_cfg.clone(),
        )
        .unwrap();
        let node_relay = QuicNode::bind(
            SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
            dev_relay.clone(),
            id_relay,
            trust_relay,
            relay_cfg,
        )
        .unwrap();
        let node_direct_client = QuicNode::bind(
            SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
            dev_local.clone(),
            NodeIdentity::generate("clip-local-direct").unwrap(),
            TrustStore::allow_pairing_tofu(),
            QuicConfig::v4(),
        )
        .unwrap();
        let node_direct = QuicNode::bind(
            SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
            dev_direct.clone(),
            id_direct,
            TrustStore::allow_pairing_tofu(),
            QuicConfig::v4(),
        )
        .unwrap();

        let ((sess_relay_local, _), (sess_relay_remote, _)) = tokio::try_join!(
            node_local.resume_via_public_relay(
                &endpoint,
                fp_relay,
                Some(60),
                false,
                Duration::from_secs(10),
            ),
            node_relay.resume_via_public_relay(
                &endpoint,
                fp_local,
                Some(60),
                false,
                Duration::from_secs(10),
            ),
        )
        .unwrap();
        assert!(sess_relay_local.connection_path().is_relay());

        let (sess_direct_local, sess_direct_remote) =
            tokio::time::timeout(Duration::from_secs(5), async {
                tokio::join!(
                    node_direct_client.connect(node_direct.local_addr().unwrap()),
                    node_direct.accept()
                )
            })
            .await
            .expect("direct LAN test handshake timed out");
        let sess_direct_local = sess_direct_local.unwrap();
        let sess_direct_remote = sess_direct_remote.unwrap().unwrap();
        assert!(!sess_direct_local.connection_path().is_relay());

        let (_mock, bundle) = MockPlatform::create();
        let (services, _rx) = split_platform_bundle(bundle).unwrap();
        let mut cfg = HubConfig::new(Edge::Right, std::env::temp_dir());
        cfg.poll_local_clipboard = false;
        cfg.auto_materialize_clipboard_max_bytes = DEFAULT_DESKTOP_AUTO_CLIPBOARD_MAX_BYTES;
        let (mut rt, _client, _cmd_rx, _wire_rx, mut notify_rx) =
            DeskHubRuntime::build(dev_local, services, cfg).unwrap();

        rt.add_peer(sess_relay_local, Some(Edge::Right), None);
        rt.add_peer(sess_direct_local, Some(Edge::Left), None);
        while notify_rx.try_recv().is_ok() {}

        let relay_gen = rt.peers[&dev_relay.id].conn_gen;
        let direct_gen = rt.peers[&dev_direct.id].conn_gen;
        assert_eq!(
            rt.effective_auto_clipboard_max_bytes(&dev_relay.id),
            DEFAULT_RELAY_AUTO_CLIPBOARD_MAX_BYTES
        );
        assert_eq!(
            rt.effective_auto_clipboard_max_bytes(&dev_direct.id),
            DEFAULT_DESKTOP_AUTO_CLIPBOARD_MAX_BYTES
        );

        let cap = DEFAULT_RELAY_AUTO_CLIPBOARD_MAX_BYTES;
        let cap_usize = usize::try_from(cap).unwrap();
        let make_offer = |id: u64, src: &DeviceId, total_bytes: u64| PayloadOffer {
            id: PayloadId(id),
            source: src.clone(),
            kind: PayloadKind::Clipboard {
                mime_types: vec!["text/plain".to_owned()],
            },
            total_bytes,
            generation: id,
            lazy: true,
        };

        // 1. Relayed offer at exact 256 KiB boundary triggers Auto fetch and materializes.
        rt.handle_incoming_control(
            &dev_relay.id,
            relay_gen,
            ControlMessage::ClipboardOffer(make_offer(101, &dev_relay.id, cap)),
        )
        .await;
        assert!(
            rt.pending_clipboard_fetches.contains_key(&(
                dev_relay.id.clone(),
                relay_gen,
                PayloadId(101),
                "text/plain".to_owned(),
            )),
            "relayed offer at exact 256 KiB must schedule auto fetch"
        );
        while notify_rx.try_recv().is_ok() {}
        rt.handle_received_bulk(
            &dev_relay.id,
            relay_gen,
            ReceivedBulkPayload::Clipboard {
                offer_id: PayloadId(101),
                mime_type: "text/plain".to_owned(),
                bytes: vec![b'a'; cap_usize],
                blake3_hex: "hash-101".to_owned(),
                elapsed: Duration::from_millis(5),
            },
        );
        let mut materialized_101 = false;
        while let Ok(note) = notify_rx.try_recv() {
            if matches!(
                note,
                HubNotification::ClipboardMaterialized {
                    offer_id: PayloadId(101),
                    ..
                }
            ) {
                materialized_101 = true;
            }
        }
        assert!(
            materialized_101,
            "exact 256 KiB relayed payload must auto-materialize"
        );

        // 2. Relayed offer at 256 KiB + 1 must NOT schedule auto fetch.
        rt.handle_incoming_control(
            &dev_relay.id,
            relay_gen,
            ControlMessage::ClipboardOffer(make_offer(102, &dev_relay.id, cap + 1)),
        )
        .await;
        assert!(
            !rt.pending_clipboard_fetches.contains_key(&(
                dev_relay.id.clone(),
                relay_gen,
                PayloadId(102),
                "text/plain".to_owned(),
            )),
            "relayed offer > 256 KiB must stay lazy/on-demand"
        );

        // 3. Spoofed small offer (100 B) that delivers 256 KiB + 1 bytes MUST be rejected on Auto.
        rt.handle_incoming_control(
            &dev_relay.id,
            relay_gen,
            ControlMessage::ClipboardOffer(make_offer(103, &dev_relay.id, 100)),
        )
        .await;
        assert!(rt.pending_clipboard_fetches.contains_key(&(
            dev_relay.id.clone(),
            relay_gen,
            PayloadId(103),
            "text/plain".to_owned(),
        )));
        while notify_rx.try_recv().is_ok() {}
        rt.handle_received_bulk(
            &dev_relay.id,
            relay_gen,
            ReceivedBulkPayload::Clipboard {
                offer_id: PayloadId(103),
                mime_type: "text/plain".to_owned(),
                bytes: vec![b'b'; cap_usize + 1],
                blake3_hex: "hash-103-auto".to_owned(),
                elapsed: Duration::from_millis(5),
            },
        );
        while let Ok(note) = notify_rx.try_recv() {
            assert!(
                !matches!(
                    note,
                    HubNotification::ClipboardMaterialized {
                        offer_id: PayloadId(103),
                        ..
                    }
                ),
                "oversized actual payload over relay must be rejected on Auto fetch"
            );
        }

        // 4. Manual fetch of 256 KiB + 1 over Relay still succeeds cleanly.
        rt.record_pending_clipboard_fetch(
            dev_relay.id.clone(),
            relay_gen,
            PayloadId(103),
            "text/plain".to_owned(),
            ClipboardFetchOrigin::Manual,
        );
        rt.handle_received_bulk(
            &dev_relay.id,
            relay_gen,
            ReceivedBulkPayload::Clipboard {
                offer_id: PayloadId(103),
                mime_type: "text/plain".to_owned(),
                bytes: vec![b'c'; cap_usize + 1],
                blake3_hex: "hash-103-manual".to_owned(),
                elapsed: Duration::from_millis(5),
            },
        );
        let mut materialized_manual = false;
        while let Ok(note) = notify_rx.try_recv() {
            if matches!(
                note,
                HubNotification::ClipboardMaterialized {
                    offer_id: PayloadId(103),
                    ..
                }
            ) {
                materialized_manual = true;
            }
        }
        assert!(
            materialized_manual,
            "manual fetch > 256 KiB over relay must remain allowed"
        );

        // 5. Direct LAN peer auto-materializes payloads > 256 KiB (up to 8 MiB).
        rt.handle_incoming_control(
            &dev_direct.id,
            direct_gen,
            ControlMessage::ClipboardOffer(make_offer(104, &dev_direct.id, cap + 1)),
        )
        .await;
        assert!(rt.pending_clipboard_fetches.contains_key(&(
            dev_direct.id.clone(),
            direct_gen,
            PayloadId(104),
            "text/plain".to_owned(),
        )));
        while notify_rx.try_recv().is_ok() {}
        rt.handle_received_bulk(
            &dev_direct.id,
            direct_gen,
            ReceivedBulkPayload::Clipboard {
                offer_id: PayloadId(104),
                mime_type: "text/plain".to_owned(),
                bytes: vec![b'd'; cap_usize + 1],
                blake3_hex: "hash-104-direct".to_owned(),
                elapsed: Duration::from_millis(5),
            },
        );
        let mut materialized_direct = false;
        while let Ok(note) = notify_rx.try_recv() {
            if matches!(
                note,
                HubNotification::ClipboardMaterialized {
                    offer_id: PayloadId(104),
                    ..
                }
            ) {
                materialized_direct = true;
            }
        }
        assert!(
            materialized_direct,
            "direct peer must keep full 8 MiB auto-clipboard limit"
        );

        rt.shutdown_all_peers();
        sess_relay_remote.close("done");
        sess_direct_remote.close("done");
        node_local.close("done");
        node_relay.close("done");
        node_direct_client.close("done");
        node_direct.close("done");
        let _ = server.shutdown().await;
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn personal_preemption_notifies_evicted_peer_blocks_stale_input_text_and_skips_handoff_lock()
     {
        use std::net::Ipv4Addr;
        use unbezel_platform::MockPlatform;
        use unbezel_platform::mock::InjectedAction;
        use unbezel_transport::{NodeIdentity, QuicConfig, QuicNode, TrustStore};

        let make_dev = |id: &str, name: &str, platform: Platform, role: DeviceRole| {
            DeviceInfo::new(
                DeviceId::new(id),
                name,
                platform,
                role,
                DisplaySpec {
                    pixel_width: 1920,
                    pixel_height: 1080,
                    physical_width_mm: 520.0,
                    physical_height_mm: 295.0,
                    scale_factor: 1.0,
                },
                DeviceCapabilities::desktop_full(),
            )
        };
        let dev_host = make_dev("host-b", "Host B", Platform::MacOs, DeviceRole::Control);
        let dev_desk_a = make_dev("desk-a", "Desk A", Platform::MacOs, DeviceRole::Control);
        let dev_phone_c = make_dev("phone-c", "iPhone C", Platform::Ios, DeviceRole::Pocket);

        let node_host = QuicNode::bind(
            SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
            dev_host.clone(),
            NodeIdentity::generate("host-b").unwrap(),
            TrustStore::allow_pairing_tofu(),
            QuicConfig::v4(),
        )
        .unwrap();
        let host_addr = node_host.local_addr().unwrap();
        let node_a = QuicNode::bind(
            SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
            dev_desk_a.clone(),
            NodeIdentity::generate("desk-a").unwrap(),
            TrustStore::allow_pairing_tofu(),
            QuicConfig::v4(),
        )
        .unwrap();
        let node_c = QuicNode::bind(
            SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
            dev_phone_c.clone(),
            NodeIdentity::generate("phone-c").unwrap(),
            TrustStore::allow_pairing_tofu(),
            QuicConfig::v4(),
        )
        .unwrap();

        let (sa_remote, sa_host) = tokio::join!(node_a.connect(host_addr), node_host.accept());
        let sa_remote = sa_remote.unwrap();
        let sa_host = sa_host.unwrap().unwrap();
        let (sc_remote, sc_host) = tokio::join!(node_c.connect(host_addr), node_host.accept());
        let sc_remote = sc_remote.unwrap();
        let sc_host = sc_host.unwrap().unwrap();

        let (mock_host, bundle) = MockPlatform::create();
        let (services, _rx) = split_platform_bundle(bundle).unwrap();
        let mut cfg = HubConfig::new(Edge::Right, std::env::temp_dir());
        cfg.poll_local_clipboard = false;
        cfg.device_mode = DeviceMode::Personal;
        cfg.allow_agent = false;
        cfg.allow_remote_access = Some(true);
        cfg.allow_privacy_curtain = true;
        cfg.lock_on_remote_disconnect = true;
        let (mut rt, _client, _cmd_rx, _wire_rx, _notify_rx) =
            DeskHubRuntime::build(dev_host.clone(), services, cfg).unwrap();

        rt.add_peer(sa_host, Some(Edge::Left), None);
        rt.add_peer(sc_host, Some(Edge::Right), None);
        let gen_a = rt.peers[&dev_desk_a.id].conn_gen;
        let gen_c = rt.peers[&dev_phone_c.id].conn_gen;

        // 1. Even when 2D physical layout marks host-b and desk-a blocked, explicit remote control
        //    MUST remain allowed (decoupled from 2D overlap blocking).
        rt.engine
            .set_blocked_screens([dev_host.id.clone(), dev_desk_a.id.clone()]);

        // 2. Desk A acquires lease (gen=10), holds a key, and arms lock_on_disconnect curtain.
        rt.handle_incoming_control(
            &dev_desk_a.id,
            gen_a,
            ControlMessage::FocusEnter {
                target: dev_host.id.clone(),
                entry_x_px: 300.0,
                entry_y_px: 300.0,
                generation: 10,
            },
        )
        .await;
        assert_eq!(rt.controlling_peer.as_ref(), Some(&dev_desk_a.id));
        rt.handle_incoming_control(
            &dev_desk_a.id,
            gen_a,
            ControlMessage::Key {
                code: KeyCode::KeyA,
                state: KeyState::Down,
            },
        )
        .await;
        assert!(mock_host.held_keys().contains(&KeyCode::KeyA));
        rt.active_privacy_curtain = Some(workspace::ActivePrivacyCurtain {
            peer_id: dev_desk_a.id.clone(),
            conn_gen: gen_a,
            request_seq: 1,
            guard: None,
            lock_on_disconnect_armed: true,
            locally_dismissed: false,
        });

        // 3. Phone C preempts Host B in Personal mode (gen=20).
        rt.handle_incoming_control(
            &dev_phone_c.id,
            gen_c,
            ControlMessage::FocusEnter {
                target: dev_host.id.clone(),
                entry_x_px: 500.0,
                entry_y_px: 400.0,
                generation: 20,
            },
        )
        .await;
        assert_eq!(rt.controlling_peer.as_ref(), Some(&dev_phone_c.id));
        assert!(
            mock_host.held_keys().is_empty(),
            "preemption must release all synthetic keys from evicted holder"
        );
        assert_eq!(
            rt.test_lock_screen_calls.load(Ordering::Acquire),
            0,
            "same-Personal-Space handoff from Desk A to Phone C MUST NOT trigger lock_on_disconnect"
        );

        // 4. Evicted Desk A MUST receive ControlBusy { holder: phone-c } so it releases local capture.
        let mut saw_eviction_busy = false;
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            if let Ok(Ok(Some(msg))) =
                tokio::time::timeout(Duration::from_millis(200), sa_remote.recv_control()).await
                && matches!(
                    msg,
                    ControlMessage::ControlBusy { ref holder, .. } if *holder == dev_phone_c.id
                )
            {
                saw_eviction_busy = true;
                break;
            }
        }
        assert!(
            saw_eviction_busy,
            "evicted Personal peer must receive ControlBusy carrying the new holder"
        );

        // 5. Late stale InputText(gen=10) & Key from Desk A MUST be strictly rejected.
        rt.handle_incoming_control(
            &dev_desk_a.id,
            gen_a,
            ControlMessage::InputText {
                generation: 10,
                text: "stale-from-a".to_owned(),
            },
        )
        .await;
        rt.handle_incoming_control(
            &dev_desk_a.id,
            gen_a,
            ControlMessage::Key {
                code: KeyCode::KeyB,
                state: KeyState::Down,
            },
        )
        .await;
        assert_eq!(rt.controlling_peer.as_ref(), Some(&dev_phone_c.id));
        assert!(mock_host.held_keys().is_empty());

        // 6. Active Phone C sends lease-governed InputText(gen=20) even with allow_agent=false!
        rt.handle_incoming_control(
            &dev_phone_c.id,
            gen_c,
            ControlMessage::InputText {
                generation: 20,
                text: "你好 Unbezel 🚀".to_owned(),
            },
        )
        .await;
        let typed: Vec<String> = mock_host
            .injected_actions()
            .into_iter()
            .filter_map(|a| match a {
                InjectedAction::TypeText(s) => Some(s),
                _ => None,
            })
            .collect();
        assert_eq!(typed, vec!["你好 Unbezel 🚀".to_owned()]);

        // 7. When Desk A disconnects while Phone C is still controlling, lock_on_disconnect stays suppressed.
        rt.remove_peer_internal(&dev_desk_a.id, "desk left", true);
        assert_eq!(
            rt.test_lock_screen_calls.load(Ordering::Acquire),
            0,
            "disconnecting an inactive peer while another Personal Space peer controls must not lock"
        );

        // 8. When the LAST remote controller (Phone C) disconnects, lock_on_disconnect fires.
        rt.remove_peer_internal(&dev_phone_c.id, "phone left", true);
        assert_eq!(
            rt.test_lock_screen_calls.load(Ordering::Acquire),
            1,
            "disconnecting the last active controller with lock_on_remote_disconnect must lock host"
        );

        rt.shutdown_all_peers();
        sa_remote.close("done");
        sc_remote.close("done");
        node_a.close("done");
        node_c.close("done");
        node_host.close("done");
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn permission_split_and_revocation_synchronously_releases_lease_and_closes_blind_window()
    {
        use std::net::Ipv4Addr;
        use unbezel_platform::MockPlatform;
        use unbezel_transport::{NodeIdentity, QuicConfig, QuicNode, TrustStore};

        let make_dev = |id: &str, platform: Platform, role: DeviceRole| {
            DeviceInfo::new(
                DeviceId::new(id),
                id,
                platform,
                role,
                DisplaySpec {
                    pixel_width: 1920,
                    pixel_height: 1080,
                    physical_width_mm: 520.0,
                    physical_height_mm: 295.0,
                    scale_factor: 1.0,
                },
                DeviceCapabilities::desktop_full(),
            )
        };
        let dev_host = make_dev("host-perm", Platform::Windows, DeviceRole::Control);
        let dev_phone = make_dev("phone-perm", Platform::Ios, DeviceRole::Pocket);

        let node_host = QuicNode::bind(
            SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
            dev_host.clone(),
            NodeIdentity::generate("host-perm").unwrap(),
            TrustStore::allow_pairing_tofu(),
            QuicConfig::v4(),
        )
        .unwrap();
        let node_phone = QuicNode::bind(
            SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
            dev_phone.clone(),
            NodeIdentity::generate("phone-perm").unwrap(),
            TrustStore::allow_pairing_tofu(),
            QuicConfig::v4(),
        )
        .unwrap();
        let (sp_remote, sp_host) = tokio::join!(
            node_phone.connect(node_host.local_addr().unwrap()),
            node_host.accept()
        );
        let sp_remote = sp_remote.unwrap();
        let sp_host = sp_host.unwrap().unwrap();

        let (mock_host, bundle) = MockPlatform::create();
        let (services, _rx) = split_platform_bundle(bundle).unwrap();
        let mut cfg = HubConfig::new(Edge::Right, std::env::temp_dir());
        cfg.poll_local_clipboard = false;
        cfg.allow_agent = false;
        cfg.permission_policy.screenshot = false;
        cfg.allow_remote_access = Some(true);
        let (mut rt, _client, _cmd_rx, _wire_rx, _notify_rx) =
            DeskHubRuntime::build(dev_host.clone(), services, cfg).unwrap();
        rt.add_peer(sp_host, Some(Edge::Right), None);
        let gen_p = rt.peers[&dev_phone.id].conn_gen;

        // Remote desktop viewing is allowed independently of allow_agent == false.
        assert!(DeskHubRuntime::allows_usp_sender(
            &rt.config,
            &rt.peer_policies,
            &dev_phone.id
        ));

        // Phone acquires lease and holds a key.
        rt.handle_incoming_control(
            &dev_phone.id,
            gen_p,
            ControlMessage::FocusEnter {
                target: dev_host.id.clone(),
                entry_x_px: 100.0,
                entry_y_px: 100.0,
                generation: 5,
            },
        )
        .await;
        rt.handle_incoming_control(
            &dev_phone.id,
            gen_p,
            ControlMessage::Key {
                code: KeyCode::ShiftLeft,
                state: KeyState::Down,
            },
        )
        .await;
        assert_eq!(rt.controlling_peer.as_ref(), Some(&dev_phone.id));

        // Revoking remote access synchronously releases the lease, clears held keys, force-revokes
        // entry_warp, and notifies the controller with ControlBusy on the exact same tick.
        rt.handle_command(HubCommand::SetAllowRemoteAccess { allow: Some(false) })
            .await;
        assert!(!DeskHubRuntime::allows_usp_sender(
            &rt.config,
            &rt.peer_policies,
            &dev_phone.id
        ));
        assert_eq!(rt.controlling_peer, None);
        assert!(mock_host.held_keys().is_empty());
        assert!(!rt.peers[&dev_phone.id].entry_warp.allows_input());

        // Late blind input from the revoked generation MUST NOT inject or reacquire.
        rt.handle_incoming_control(
            &dev_phone.id,
            gen_p,
            ControlMessage::InputText {
                generation: 5,
                text: "blind-after-revoke".to_owned(),
            },
        )
        .await;
        assert_eq!(rt.controlling_peer, None);
        assert!(mock_host.injected_actions().iter().all(|a| !matches!(
            a,
            unbezel_platform::mock::InjectedAction::TypeText(s) if s == "blind-after-revoke"
        )));

        let mut saw_busy = false;
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            if let Ok(Ok(Some(msg))) =
                tokio::time::timeout(Duration::from_millis(200), sp_remote.recv_control()).await
                && matches!(msg, ControlMessage::ControlBusy { ref holder, .. } if *holder == dev_host.id)
            {
                saw_busy = true;
                break;
            }
        }
        assert!(saw_busy, "revoked controller must receive ControlBusy");

        rt.shutdown_all_peers();
        sp_remote.close("done");
        node_phone.close("done");
        node_host.close("done");
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn windows_sas_error_reports_feedback_wol_enforces_space_and_remote_window_syncs_modifiers()
     {
        use std::net::Ipv4Addr;
        use unbezel_platform::MockPlatform;
        use unbezel_transport::{NodeIdentity, QuicConfig, QuicNode, TrustStore};

        #[derive(Debug)]
        struct DeniedSasInjector(Arc<dyn InputInjector>);
        impl InputInjector for DeniedSasInjector {
            fn warp_absolute(&self, x: f32, y: f32) -> Result<(), PlatformError> {
                self.0.warp_absolute(x, y)
            }
            fn move_delta(&self, dx: f32, dy: f32) -> Result<(), PlatformError> {
                self.0.move_delta(dx, dy)
            }
            fn mouse_button(&self, b: MouseButton, s: ButtonState) -> Result<(), PlatformError> {
                self.0.mouse_button(b, s)
            }
            fn scroll(&self, dx: f32, dy: f32) -> Result<(), PlatformError> {
                self.0.scroll(dx, dy)
            }
            fn key(&self, c: KeyCode, s: KeyState) -> Result<(), PlatformError> {
                self.0.key(c, s)
            }
            fn send_sas(&self) -> Result<(), PlatformError> {
                Err(PlatformError::PermissionDenied(
                    "elevated helper not connected".to_owned(),
                ))
            }
            fn type_text(&self, text: &str) -> Result<(), PlatformError> {
                self.0.type_text(text)
            }
            fn release_all(&self) -> Result<(), PlatformError> {
                self.0.release_all()
            }
            fn cursor_position(&self) -> (f32, f32) {
                self.0.cursor_position()
            }
            fn held_keys(&self) -> Vec<KeyCode> {
                self.0.held_keys()
            }
            fn held_buttons(&self) -> Vec<MouseButton> {
                self.0.held_buttons()
            }
        }

        let make_dev = |id: &str, platform: Platform, role: DeviceRole| {
            DeviceInfo::new(
                DeviceId::new(id),
                id,
                platform,
                role,
                DisplaySpec {
                    pixel_width: 1920,
                    pixel_height: 1080,
                    physical_width_mm: 520.0,
                    physical_height_mm: 295.0,
                    scale_factor: 1.0,
                },
                DeviceCapabilities::desktop_full(),
            )
        };
        let dev_win = make_dev("win-sas", Platform::Windows, DeviceRole::Control);
        let dev_phone = make_dev("phone-sas", Platform::Ios, DeviceRole::Pocket);

        let node_win = QuicNode::bind(
            SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
            dev_win.clone(),
            NodeIdentity::generate("win-sas").unwrap(),
            TrustStore::allow_pairing_tofu(),
            QuicConfig::v4(),
        )
        .unwrap();
        let node_phone = QuicNode::bind(
            SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
            dev_phone.clone(),
            NodeIdentity::generate("phone-sas").unwrap(),
            TrustStore::allow_pairing_tofu(),
            QuicConfig::v4(),
        )
        .unwrap();
        let (sp_phone, sp_win) = tokio::join!(
            node_phone.connect(node_win.local_addr().unwrap()),
            node_win.accept()
        );
        let sp_phone = sp_phone.unwrap();
        let sp_win = sp_win.unwrap().unwrap();

        let (_mock, bundle) = MockPlatform::create();
        let (mut services, _rx) = split_platform_bundle(bundle).unwrap();
        services.injector = Arc::new(DeniedSasInjector(services.injector));
        let mut cfg = HubConfig::new(Edge::Right, std::env::temp_dir());
        cfg.poll_local_clipboard = false;
        let (mut rt_win, _client, _cmd_rx, _wire_rx, _notify_rx) =
            DeskHubRuntime::build(dev_win.clone(), services, cfg).unwrap();
        rt_win.add_peer(sp_win, Some(Edge::Right), None);
        let gen_p = rt_win.peers[&dev_phone.id].conn_gen;

        // 1. Ctrl+Alt+Delete on Windows with denied SAS MUST emit InputFeedback(SasElevationRequired).
        rt_win
            .handle_incoming_control(
                &dev_phone.id,
                gen_p,
                ControlMessage::FocusEnter {
                    target: dev_win.id.clone(),
                    entry_x_px: 100.0,
                    entry_y_px: 100.0,
                    generation: 1,
                },
            )
            .await;
        for code in [KeyCode::ControlLeft, KeyCode::AltLeft, KeyCode::Delete] {
            rt_win
                .handle_incoming_control(
                    &dev_phone.id,
                    gen_p,
                    ControlMessage::Key {
                        code,
                        state: KeyState::Down,
                    },
                )
                .await;
        }
        let mut saw_sas_feedback = false;
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            if let Ok(Ok(Some(msg))) =
                tokio::time::timeout(Duration::from_millis(200), sp_phone.recv_control()).await
                && matches!(
                    msg,
                    ControlMessage::InputFeedback {
                        code: RemoteInputErrorCode::SasElevationRequired,
                        ..
                    }
                )
            {
                saw_sas_feedback = true;
                break;
            }
        }
        assert!(
            saw_sas_feedback,
            "Windows SAS PermissionDenied must be reported back to controller as InputFeedback"
        );

        // 2. WakeOnLanRequest targeting an unknown foreign fingerprint MUST be rejected.
        rt_win
            .handle_incoming_control(
                &dev_phone.id,
                gen_p,
                ControlMessage::WakeOnLanRequest(Box::new(WakeOnLanRequest {
                    request_id: 77,
                    target_fingerprint: "deadbeef".repeat(8),
                    target_device_id: None,
                    mac_address: [0x02, 0x11, 0x22, 0x33, 0x44, 0x55],
                    broadcast_ipv4: Some([127, 0, 0, 1]),
                })),
            )
            .await;
        let mut saw_wol_denied = false;
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            if let Ok(Ok(Some(msg))) =
                tokio::time::timeout(Duration::from_millis(200), sp_phone.recv_control()).await
                && let ControlMessage::WakeOnLanResult(res) = msg
                && res.request_id == 77
            {
                assert!(!res.sent);
                assert!(res.error.as_deref().unwrap_or("").contains("user_denied"));
                saw_wol_denied = true;
                break;
            }
        }
        assert!(saw_wol_denied, "foreign WoL target must be denied");

        // 3. Periodic ModifierSync heartbeat covers remote_window_target().is_some().
        rt_win
            .handle_command(HubCommand::SetRemoteWindowControl {
                target: Some(dev_phone.id.clone()),
                keyboard_capture: true,
            })
            .await;
        rt_win.dispatch_engine(EngineInput::LocalKey {
            code: KeyCode::ShiftLeft,
            state: KeyState::Down,
            now_ms: rt_win.now_ms(),
        });
        rt_win.handle_heartbeat_tick();
        let mut saw_mod_sync = false;
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            if let Ok(Ok(Some(msg))) =
                tokio::time::timeout(Duration::from_millis(200), sp_phone.recv_control()).await
                && matches!(msg, ControlMessage::ModifierSync { mask } if mask == MODIFIER_SHIFT_LEFT)
            {
                saw_mod_sync = true;
                break;
            }
        }
        assert!(
            saw_mod_sync,
            "handle_heartbeat_tick must emit ModifierSync for remote_window_target"
        );

        rt_win.shutdown_all_peers();
        sp_phone.close("done");
        node_phone.close("done");
        node_win.close("done");
    }

    #[tokio::test]
    async fn edge_approach_skips_usp_prewarm_when_target_display_is_asleep() {
        let make_dev = |id: &str, platform: Platform| {
            DeviceInfo::new(
                DeviceId::new(id),
                id,
                platform,
                DeviceRole::Control,
                DisplaySpec {
                    pixel_width: 1920,
                    pixel_height: 1080,
                    physical_width_mm: 527.0,
                    physical_height_mm: 295.0,
                    scale_factor: 1.0,
                },
                DeviceCapabilities::desktop_full(),
            )
        };
        let dev_mac = make_dev("mac-edge-prewarm", Platform::MacOs);
        let dev_win = make_dev("win-edge-prewarm", Platform::Windows);

        let node_mac = QuicNode::bind(
            SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
            dev_mac.clone(),
            NodeIdentity::generate("mac-edge-prewarm").unwrap(),
            TrustStore::allow_pairing_tofu(),
            QuicConfig::v4(),
        )
        .unwrap();
        let node_win = QuicNode::bind(
            SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
            dev_win.clone(),
            NodeIdentity::generate("win-edge-prewarm").unwrap(),
            TrustStore::allow_pairing_tofu(),
            QuicConfig::v4(),
        )
        .unwrap();
        let (sp_mac, sp_win) = tokio::join!(
            node_mac.connect(node_win.local_addr().unwrap()),
            node_win.accept()
        );
        let sp_mac = sp_mac.unwrap();
        let sp_win = sp_win.unwrap().unwrap();

        let (_mock, bundle) = MockPlatform::create();
        let (services, _rx) = split_platform_bundle(bundle).unwrap();
        let mut cfg = HubConfig::new(Edge::Right, std::env::temp_dir());
        cfg.poll_local_clipboard = false;
        let (mut rt_mac, _client, _cmd_rx, _wire_rx, _notify_rx) =
            DeskHubRuntime::build(dev_mac.clone(), services, cfg).unwrap();
        rt_mac.add_peer(sp_mac, Some(Edge::Right), None);
        rt_mac
            .peers
            .get_mut(&dev_win.id)
            .unwrap()
            .supports_usp_stream = true;

        // 1. When target display is asleep, EdgeApproach at progress >= 0.25 must NOT prewarm
        //    (preventing accidental edge brushes from waking a sleeping remote monitor).
        rt_mac.engine.set_screen_asleep(&dev_win.id, true);
        rt_mac.execute_effect(EngineEffect::EdgeApproach {
            target: dev_win.id.clone(),
            edge: Edge::Right,
            progress: 0.40,
            start_ratio: 0.0,
            end_ratio: 1.0,
            monitor_index: 0,
        });
        assert!(
            !rt_mac.active_usp_viewers.contains_key(&dev_win.id)
                && !rt_mac.usp_prewarm_sessions.contains_key(&dev_win.id),
            "asleep peer must not start USP prewarm on EdgeApproach"
        );

        // 2. Once target display is awake, EdgeApproach at progress >= 0.25 starts USP prewarm.
        rt_mac.engine.set_screen_asleep(&dev_win.id, false);
        rt_mac.execute_effect(EngineEffect::EdgeApproach {
            target: dev_win.id.clone(),
            edge: Edge::Right,
            progress: 0.40,
            start_ratio: 0.0,
            end_ratio: 1.0,
            monitor_index: 0,
        });
        assert!(
            rt_mac.active_usp_viewers.contains_key(&dev_win.id)
                || rt_mac.usp_prewarm_sessions.contains_key(&dev_win.id)
                || rt_mac.in_flight_relayed_offers.contains_key(&dev_win.id),
            "awake peer should start USP prewarm on EdgeApproach progress >= 0.25"
        );

        rt_mac.shutdown_all_peers();
        sp_win.close("done");
        node_win.close("done");
        node_mac.close("done");
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn sender_rejects_speculative_prewarm_when_asleep_despite_stale_viewer_state() {
        let dev_mac = DeviceInfo::new(
            DeviceId::new("mac-stale-prewarm"),
            "Mac",
            Platform::MacOs,
            DeviceRole::Control,
            DisplaySpec::from_diagonal_inches(2560, 1440, 27.0, 2.0),
            DeviceCapabilities::desktop_full(),
        );
        let dev_win = DeviceInfo::new(
            DeviceId::new("win-asleep-host"),
            "Win",
            Platform::Windows,
            DeviceRole::Control,
            DisplaySpec::from_diagonal_inches(2560, 1440, 27.0, 1.0),
            DeviceCapabilities::desktop_full(),
        );
        let id_mac = NodeIdentity::generate("mac-stale-prewarm").unwrap();
        let id_win = NodeIdentity::generate("win-asleep-host").unwrap();
        let win_fp = id_win.fingerprint().full_hex();
        let node_mac = QuicNode::bind(
            SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
            dev_mac.clone(),
            id_mac,
            TrustStore::allow_pairing_tofu(),
            QuicConfig::v4(),
        )
        .unwrap();
        let node_win = QuicNode::bind(
            SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
            dev_win.clone(),
            id_win,
            TrustStore::allow_pairing_tofu(),
            QuicConfig::v4(),
        )
        .unwrap();
        let (sp_mac, sp_win) = tokio::join!(
            node_mac.connect(node_win.local_addr().unwrap()),
            node_win.accept()
        );
        let sp_mac = sp_mac.unwrap();
        let sp_win = sp_win.unwrap().unwrap();

        let (_mock_mac, bundle_mac) = MockPlatform::create();
        let (services_mac, _rx_mac) = split_platform_bundle(bundle_mac).unwrap();
        let mut cfg_mac = HubConfig::new(Edge::Right, std::env::temp_dir());
        cfg_mac.poll_local_clipboard = false;
        cfg_mac.usp_capture_mode = UspCaptureMode::Synthetic;
        let (mut rt_mac, _c_mac, _cmd_mac, mut wire_rx_mac, mut notify_mac) =
            DeskHubRuntime::build(dev_mac.clone(), services_mac, cfg_mac).unwrap();
        rt_mac.add_peer(sp_mac, Some(Edge::Right), None);
        rt_mac
            .peers
            .get_mut(&dev_win.id)
            .unwrap()
            .supports_usp_stream = true;
        rt_mac
            .peers
            .get_mut(&dev_win.id)
            .unwrap()
            .supports_screen_state = true;

        let (_mock_win, bundle_win) = MockPlatform::create();
        let (services_win, _rx_win) = split_platform_bundle(bundle_win).unwrap();
        let mut cfg_win = HubConfig::new(Edge::Left, std::env::temp_dir());
        cfg_win.poll_local_clipboard = false;
        cfg_win.usp_capture_mode = UspCaptureMode::Synthetic;
        cfg_win.local_fingerprint = win_fp;
        let (mut rt_win, _c_win, _cmd_win, mut wire_rx_win, _notify_win) =
            DeskHubRuntime::build(dev_win.clone(), services_win, cfg_win).unwrap();
        rt_win.add_peer(sp_win, Some(Edge::Left), None);
        rt_win
            .peers
            .get_mut(&dev_mac.id)
            .unwrap()
            .supports_usp_stream = true;
        rt_win
            .peers
            .get_mut(&dev_mac.id)
            .unwrap()
            .supports_screen_state = true;

        // Simulate Windows entering display sleep while Mac STILL has a stale awake view
        // (`rt_mac.engine.layout().is_asleep(&dev_win.id) == false`).
        rt_win.screen_active = false;
        assert!(!rt_mac.engine.layout().is_asleep(&dev_win.id));

        // 1. Accidental edge brush sends a speculative prewarm offer (`speculative_prewarm = true`).
        rt_mac.execute_effect(EngineEffect::EdgeApproach {
            target: dev_win.id.clone(),
            edge: Edge::Right,
            progress: 0.40,
            start_ratio: 0.0,
            end_ratio: 1.0,
            monitor_index: 0,
        });
        let offer_msg = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                match wire_rx_win.recv().await {
                    Some(PeerWireEvent::Control {
                        msg: msg @ ControlMessage::StreamOffer { .. },
                        ..
                    }) => break msg,
                    Some(_) => {}
                    None => panic!("wire channel closed before StreamOffer"),
                }
            }
        })
        .await
        .expect("Windows host must receive speculative StreamOffer");
        let ControlMessage::StreamOffer {
            session_id: prewarm_sid,
            udp_port,
            offer_bytes,
        } = offer_msg
        else {
            unreachable!();
        };
        assert!(
            offer_bytes_is_speculative_prewarm(&offer_bytes),
            "EdgeApproach prewarm offer must carry speculative_prewarm marker"
        );

        // 2. Sleeping Windows host rejects the speculative prewarm WITHOUT starting a sender
        //    stream and pushes `ScreenActive(false)` so the viewer updates its stale cache.
        rt_win.serve_usp_stream_offer(&dev_mac.id, prewarm_sid, udp_port, offer_bytes);
        assert!(
            !rt_win.is_peer_streaming_outgoing(&dev_mac.id),
            "sleeping host must NOT start a sender stream on a speculative prewarm"
        );

        let mut saw_screen_inactive = false;
        let mut saw_prewarm_reject = false;
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline && !(saw_screen_inactive && saw_prewarm_reject) {
            if let Ok(Some(PeerWireEvent::Control {
                peer_id,
                conn_gen,
                msg,
            })) = tokio::time::timeout(Duration::from_millis(200), wire_rx_mac.recv()).await
            {
                match msg {
                    ControlMessage::ScreenActive(false) => {
                        saw_screen_inactive = true;
                        rt_mac
                            .handle_incoming_control(
                                &peer_id,
                                conn_gen,
                                ControlMessage::ScreenActive(false),
                            )
                            .await;
                    }
                    ControlMessage::StreamRejected { session_id, reason }
                        if session_id == prewarm_sid =>
                    {
                        assert_eq!(reason, USP_PREWARM_SKIPPED_DISPLAY_ASLEEP);
                        saw_prewarm_reject = true;
                        rt_mac
                            .handle_incoming_control(
                                &peer_id,
                                conn_gen,
                                ControlMessage::StreamRejected { session_id, reason },
                            )
                            .await;
                    }
                    _ => {}
                }
            }
        }
        assert!(saw_screen_inactive, "host must push ScreenActive(false)");
        assert!(
            saw_prewarm_reject,
            "host must reject speculative prewarm with USP_PREWARM_SKIPPED_DISPLAY_ASLEEP"
        );
        assert!(
            rt_mac.engine.layout().is_asleep(&dev_win.id),
            "viewer must update its stale layout state to asleep"
        );
        assert!(
            !rt_mac.active_usp_viewers.contains_key(&dev_win.id)
                && !rt_mac.usp_prewarm_sessions.contains_key(&dev_win.id),
            "rejected speculative prewarm must clear viewer prewarm tracking cleanly"
        );
        let mut saw_non_error_stop = false;
        while let Ok(ev) = notify_mac.try_recv() {
            if let HubNotification::UspStreamStopped {
                session_id,
                reason,
                is_error,
                ..
            } = ev
                && session_id == prewarm_sid
            {
                assert!(
                    !is_error,
                    "skipped asleep speculative prewarm must be non-fatal (is_error=false)"
                );
                assert_eq!(reason, USP_PREWARM_SKIPPED_DISPLAY_ASLEEP);
                saw_non_error_stop = true;
            }
        }
        assert!(saw_non_error_stop);

        // 3. Deliberate user entry (`is_prewarm = false`) MUST NOT carry the speculative marker
        //    and MUST be accepted by the host even while `screen_active == false` so wake runs.
        rt_mac.maybe_prewarm_usp_stream(&dev_win.id, false, 0);
        let deliberate_msg = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                match wire_rx_win.recv().await {
                    Some(PeerWireEvent::Control {
                        msg: msg @ ControlMessage::StreamOffer { .. },
                        ..
                    }) => break msg,
                    Some(_) => {}
                    None => panic!("wire channel closed before deliberate StreamOffer"),
                }
            }
        })
        .await
        .expect("Windows host must receive deliberate StreamOffer");
        let ControlMessage::StreamOffer {
            session_id: deliberate_sid,
            udp_port: deliberate_port,
            offer_bytes: deliberate_bytes,
        } = deliberate_msg
        else {
            unreachable!();
        };
        assert!(
            !offer_bytes_is_speculative_prewarm(&deliberate_bytes),
            "deliberate slide entry must send non-speculative offer"
        );
        rt_win.serve_usp_stream_offer(
            &dev_mac.id,
            deliberate_sid,
            deliberate_port,
            deliberate_bytes,
        );
        assert!(
            rt_win.is_peer_streaming_outgoing(&dev_mac.id),
            "deliberate offer must start sender stream even when host screen was asleep"
        );

        rt_win.shutdown_all_peers();
        rt_mac.shutdown_all_peers();
        node_win.close("done");
        node_mac.close("done");
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn deliberate_slide_entry_replaces_stalled_zero_frame_speculative_prewarm() {
        let dev_mac = DeviceInfo::new(
            DeviceId::new("mac-stalled-prewarm"),
            "Mac",
            Platform::MacOs,
            DeviceRole::Control,
            DisplaySpec::from_diagonal_inches(2560, 1440, 27.0, 2.0),
            DeviceCapabilities::desktop_full(),
        );
        let dev_win = DeviceInfo::new(
            DeviceId::new("win-stalled-dxgi"),
            "Win",
            Platform::Windows,
            DeviceRole::Control,
            DisplaySpec::from_diagonal_inches(2560, 1440, 27.0, 1.0),
            DeviceCapabilities::desktop_full(),
        );
        let node_mac = QuicNode::bind(
            SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
            dev_mac.clone(),
            NodeIdentity::generate("mac-stalled-prewarm").unwrap(),
            TrustStore::allow_pairing_tofu(),
            QuicConfig::v4(),
        )
        .unwrap();
        let node_win = QuicNode::bind(
            SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
            dev_win.clone(),
            NodeIdentity::generate("win-stalled-dxgi").unwrap(),
            TrustStore::allow_pairing_tofu(),
            QuicConfig::v4(),
        )
        .unwrap();
        let (sp_mac, sp_win) = tokio::join!(
            node_mac.connect(node_win.local_addr().unwrap()),
            node_win.accept()
        );
        let sp_mac = sp_mac.unwrap();
        let sp_win = sp_win.unwrap().unwrap();

        let (_mock_mac, bundle_mac) = MockPlatform::create();
        let (services_mac, _rx_mac) = split_platform_bundle(bundle_mac).unwrap();
        let mut cfg_mac = HubConfig::new(Edge::Right, std::env::temp_dir());
        cfg_mac.poll_local_clipboard = false;
        cfg_mac.usp_capture_mode = UspCaptureMode::Synthetic;
        let (mut rt_mac, _c_mac, _cmd_mac, _wire_mac, _notify_mac) =
            DeskHubRuntime::build(dev_mac.clone(), services_mac, cfg_mac).unwrap();
        rt_mac.add_peer(sp_mac, Some(Edge::Right), None);
        rt_mac
            .peers
            .get_mut(&dev_win.id)
            .unwrap()
            .supports_usp_stream = true;

        // 1. EdgeApproach initiates a speculative prewarm (`speculative_prewarm = true`).
        rt_mac.execute_effect(EngineEffect::EdgeApproach {
            target: dev_win.id.clone(),
            edge: Edge::Right,
            progress: 0.40,
            start_ratio: 0.0,
            end_ratio: 1.0,
            monitor_index: 0,
        });
        let first_offer = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                match sp_win.recv_control().await.unwrap() {
                    Some(msg @ ControlMessage::StreamOffer { .. }) => break msg,
                    Some(_) => {}
                    None => panic!("closed before first offer"),
                }
            }
        })
        .await
        .expect("must receive speculative offer");
        let ControlMessage::StreamOffer {
            session_id: prewarm_sid,
            offer_bytes: prewarm_offer_bytes,
            ..
        } = first_offer
        else {
            unreachable!();
        };
        assert!(offer_bytes_is_speculative_prewarm(&prewarm_offer_bytes));
        assert!(rt_mac.usp_prewarm_sessions.contains_key(&dev_win.id));

        // Simulate sender accepting the speculative offer while Windows reports awake, then DXGI
        // timing out repeatedly (0 frames arrive on the promoted active viewer).
        let (wire_offer, _) =
            crate::usp_stream::decode_wire_stream_offer_for_test(&prewarm_offer_bytes);
        let mut local_caps = unbezel_stream::StreamCapabilities::desktop_default();
        local_caps.max_width = 2560;
        local_caps.max_height = 1440;
        let accept = unbezel_stream::negotiate_stream_accept(&wire_offer, &local_caps, 55555);
        assert!(accept.accepted);
        let accept_bytes =
            crate::usp_stream::encode_wire_stream_accept_for_test(accept, 2560, 1440, false);
        assert!(
            rt_mac
                .usp_streams
                .handle_incoming_accept(&dev_win.id, prewarm_sid, 55555, &accept_bytes)
                .unwrap()
        );
        assert!(
            rt_mac.usp_streams.has_active_viewer_session(prewarm_sid),
            "speculative prewarm must be promoted into active_viewers after StreamAccept"
        );
        assert!(
            !rt_mac
                .usp_streams
                .active_viewer_has_received_frame(&dev_win.id)
        );

        // 2. Deliberate SlideFocusEntered while frame 0 has NOT been received MUST replace the
        //    accepted-but-stalled speculative prewarm with a deliberate (`speculative_prewarm =
        //    false`) offer so the sender can wake and arm `FirstFrameWakeRecovery`.
        rt_mac.execute_effect(EngineEffect::SlideFocusEntered {
            target: dev_win.id.clone(),
            edge: Edge::Right,
            travel_edge: Edge::Right,
            entry_display_index: 0,
            has_chained_parent: false,
            monitor_index: 0,
            return_edge_occupied: false,
            needs_connect: false,
        });
        let second_offer = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                match sp_win.recv_control().await.unwrap() {
                    Some(msg @ ControlMessage::StreamOffer { .. }) => break msg,
                    Some(_) => {}
                    None => panic!("closed before deliberate replacement offer"),
                }
            }
        })
        .await
        .expect(
            "deliberate SlideFocusEntered must replace accepted zero-frame speculative prewarm",
        );
        let ControlMessage::StreamOffer {
            session_id: deliberate_sid,
            offer_bytes: deliberate_offer_bytes,
            ..
        } = second_offer
        else {
            unreachable!();
        };
        assert_ne!(deliberate_sid, prewarm_sid);
        assert!(
            !offer_bytes_is_speculative_prewarm(&deliberate_offer_bytes),
            "replacement offer on SlideFocusEntered must be deliberate (non-speculative)"
        );

        // 3. Conversely, once a speculative prewarm HAS delivered frame 0, deliberate
        //    SlideFocusEntered MUST reuse it with zero replacement offer.
        let (wire_offer2, _) =
            crate::usp_stream::decode_wire_stream_offer_for_test(&deliberate_offer_bytes);
        let accept2 = unbezel_stream::negotiate_stream_accept(&wire_offer2, &local_caps, 55556);
        let accept_bytes2 =
            crate::usp_stream::encode_wire_stream_accept_for_test(accept2, 2560, 1440, false);
        assert!(
            rt_mac
                .usp_streams
                .handle_incoming_accept(&dev_win.id, deliberate_sid, 55556, &accept_bytes2)
                .unwrap()
        );
        rt_mac
            .usp_prewarm_sessions
            .insert(dev_win.id.clone(), deliberate_sid);
        rt_mac
            .usp_streams
            .mark_active_viewer_first_frame_for_test(deliberate_sid);
        assert!(
            rt_mac
                .usp_streams
                .active_viewer_has_received_frame(&dev_win.id)
        );
        assert!(
            rt_mac
                .reserve_usp_prewarm_request(&dev_win.id, false, 0, false)
                .is_none(),
            "already-streaming prewarm must be reused on SlideFocusEntered without replacement"
        );

        rt_mac.shutdown_all_peers();
        sp_win.close("done");
        node_win.close("done");
        node_mac.close("done");
    }

    #[tokio::test]
    async fn hub_screen_active_recovers_after_off_on_between_polls() {
        let dev_mac = DeviceInfo::new(
            DeviceId::new("mac-poll-viewer"),
            "Mac",
            Platform::MacOs,
            DeviceRole::Control,
            DisplaySpec::from_diagonal_inches(2560, 1440, 27.0, 2.0),
            DeviceCapabilities::desktop_full(),
        );
        let dev_win = DeviceInfo::new(
            DeviceId::new("win-poll-host"),
            "Win",
            Platform::Windows,
            DeviceRole::Control,
            DisplaySpec::from_diagonal_inches(2560, 1440, 27.0, 1.0),
            DeviceCapabilities::desktop_full(),
        );
        let node_mac = QuicNode::bind(
            SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
            dev_mac.clone(),
            NodeIdentity::generate("mac-poll-viewer").unwrap(),
            TrustStore::allow_pairing_tofu(),
            QuicConfig::v4(),
        )
        .unwrap();
        let node_win = QuicNode::bind(
            SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
            dev_win.clone(),
            NodeIdentity::generate("win-poll-host").unwrap(),
            TrustStore::allow_pairing_tofu(),
            QuicConfig::v4(),
        )
        .unwrap();
        let (sp_mac, sp_win) = tokio::join!(
            node_mac.connect(node_win.local_addr().unwrap()),
            node_win.accept()
        );
        let sp_mac = sp_mac.unwrap();
        let sp_win = sp_win.unwrap().unwrap();

        let (_mock_win, bundle_win) = MockPlatform::create();
        let (services_win, _rx_win) = split_platform_bundle(bundle_win).unwrap();
        let mut cfg_win = HubConfig::new(Edge::Left, std::env::temp_dir());
        cfg_win.poll_local_clipboard = false;
        let (mut rt_win, _c_win, _cmd_win, _wire_win, _notify_win) =
            DeskHubRuntime::build(dev_win.clone(), services_win, cfg_win).unwrap();
        rt_win.add_peer(sp_win, Some(Edge::Left), None);
        rt_win
            .peers
            .get_mut(&dev_mac.id)
            .unwrap()
            .supports_screen_state = true;

        // Simulate display turning off and an incoming speculative offer flipping `rt_win.screen_active`
        // to `false` between backend polls, then waking back up before the next poll.
        assert!(rt_win.screen_active);
        rt_win.notify_peer_display_asleep(&dev_mac.id);
        assert!(!rt_win.screen_active);

        // Next periodic poll forwards authoritative `set_screen_active(true)` unconditionally:
        // hub MUST recover `screen_active == true` and broadcast `ScreenActive(true)` to peers.
        rt_win.set_screen_active(true);
        assert!(rt_win.screen_active);

        let mut saw_false = false;
        let mut saw_true = false;
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline && !(saw_false && saw_true) {
            if let Ok(Ok(Some(msg))) =
                tokio::time::timeout(Duration::from_millis(200), sp_mac.recv_control()).await
            {
                match msg {
                    ControlMessage::ScreenActive(false) => saw_false = true,
                    ControlMessage::ScreenActive(true) => saw_true = true,
                    _ => {}
                }
            }
        }
        assert!(saw_false && saw_true);

        rt_win.shutdown_all_peers();
        sp_mac.close("done");
        node_win.close("done");
        node_mac.close("done");
    }
}
