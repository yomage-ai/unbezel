//! Platform-agnostic mobile UI state projection, formatting, and action validation.
//!
//! Android (Jetpack Compose) and iOS (`SwiftUI`) both render directly from [`MobileUiSnapshot`]
//! and dispatch user intent through [`MobileAction`], keeping business rules, copy, filtering,
//! target locking, and coffee-table projection strictly in sync.

use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    path::PathBuf,
};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::ledger::{TableLedger, all_exist};

/// Opening a picture fetches its original without another tap up to this size.
const AUTO_FETCH_LIMIT: u64 = 64 * 1024 * 1024;

// Shared positions are relative. These constants place them on a 650-wide logical canvas.
const SPACE_WIDTH: f32 = 478.0;
const SPACE_UNIT_Y: f32 = 256.0;
const SPACE_MARGIN: f32 = 16.0;

/// Per-platform presentation configuration for minor OS-specific copy differences.
#[derive(Debug, Clone)]
pub struct MobileUiConfig {
    pub table_saved_message: String,
    pub max_received_files: usize,
}

impl MobileUiConfig {
    pub fn android() -> Self {
        Self {
            table_saved_message: "已接收，可打开文件或另存到本机".to_owned(),
            max_received_files: 20,
        }
    }

    pub fn ios() -> Self {
        Self {
            table_saved_message: "已保存到「文件」中的 UnbezelInbox".to_owned(),
            max_received_files: 200,
        }
    }
}

/// Strips the `Unbezel (...)` / `Unbezel（...）` advertisement wrapper from a peer name.
pub fn peer_title(raw: &str) -> String {
    let trimmed = raw.trim();
    for (prefix, suffix) in [
        ("Unbezel (", ")"),
        ("Unbezel（", "）"),
        ("Unbezel （", "）"),
    ] {
        if let Some(rest) = trimmed.strip_prefix(prefix)
            && let Some(inner) = rest.strip_suffix(suffix)
        {
            let clean = inner.trim();
            if !clean.is_empty() {
                return clean.to_owned();
            }
        }
    }
    raw.to_owned()
}

/// Returns the address when a note is nothing but one web link.
fn web_link(text: &str) -> Option<&str> {
    let text = text.trim();
    let rest = text
        .strip_prefix("https://")
        .or_else(|| text.strip_prefix("http://"))?;
    (!rest.is_empty() && !text.contains(char::is_whitespace)).then_some(text)
}

fn is_image_name(name: &str) -> bool {
    std::path::Path::new(name)
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| {
            ["jpg", "jpeg", "png", "webp", "gif", "heic", "heif", "bmp"]
                .contains(&e.to_ascii_lowercase().as_str())
        })
}

/// Normalizes a platform label for display (`macos` -> `macOS`, `ios` -> `iOS`).
pub fn platform_display_name(raw: &str) -> String {
    if raw.eq_ignore_ascii_case("macos") {
        "macOS".to_owned()
    } else if raw.eq_ignore_ascii_case("ios") {
        "iOS".to_owned()
    } else {
        raw.to_owned()
    }
}

/// Maps a raw platform name into a stable icon category (`windows`, `mac`, `mobile`, `other`).
pub fn platform_kind(raw: &str) -> &'static str {
    let lower = raw.to_ascii_lowercase();
    if lower.contains("win") {
        "windows"
    } else if lower.contains("mac") {
        "mac"
    } else if lower.contains("android") || lower.contains("ios") {
        "mobile"
    } else {
        "other"
    }
}

/// Formats a byte count into a human-readable file size string.
pub fn format_byte_size(bytes: u64) -> String {
    let b = bytes as f64;
    if b >= 1_073_741_824.0 {
        format!("{:.2} GB", b / 1_073_741_824.0)
    } else if b >= 1_048_576.0 {
        format!("{:.1} MB", b / 1_048_576.0)
    } else if b >= 1_024.0 {
        format!("{:.1} KB", b / 1_024.0)
    } else {
        format!("{bytes} B")
    }
}

/// Returns whether a discovered LAN peer supports the current personal-space / table protocol.
pub fn is_valid_nearby_peer(supports_tables: bool, fingerprint: &str) -> bool {
    let fp = fingerprint.trim();
    supports_tables && !fp.is_empty() && !fp.eq_ignore_ascii_case("unknown")
}

/// Returns whether a same-relay discovered peer has a valid pairing code and 64-hex fingerprint
/// eligible for `PersonalSpace` cross-relay `Pair` (independent of `supports_tables`, which is
/// required only for LAN Coffee Table invitations).
fn is_valid_relay_pair_peer(short_code: &str, full_fingerprint: &str) -> bool {
    let code = short_code.trim();
    let fp = full_fingerprint.trim();
    !code.is_empty()
        && !code.eq_ignore_ascii_case("unknown")
        && fp.len() == 64
        && fp.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Nearby peer reported by Android NSD or iOS Bonjour discovery.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiscoveredPeerInput {
    pub id: String,
    pub name: String,
    pub platform: String,
    pub fingerprint: String,
    pub addr: String,
    #[serde(default)]
    pub supports_tables: bool,
}

/// Existing received file hydrated from OS storage (e.g., iOS `UnbezelInbox`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReceivedFileInput {
    pub name: String,
    pub saved_path: String,
    pub bytes: u64,
    #[serde(default)]
    pub blake3: String,
    #[serde(default)]
    pub time_text: String,
}

/// Unified typed UI actions sent from Android Compose or iOS `SwiftUI` into Rust.
#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum MobileAction {
    SetNearbyPeers {
        peers: Vec<DiscoveredPeerInput>,
    },
    Refresh,
    Wake {
        background_ms: u64,
    },
    PairPeer {
        id: String,
        code: String,
        addr: String,
    },
    RespondPair {
        token: u64,
        accept: bool,
    },
    PauseMember {
        fingerprint: String,
        paused: bool,
    },
    RemoveMember {
        fingerprint: String,
    },
    LeaveSpace,
    RetrySpace,
    ReportUpdate {
        info: Value,
    },
    InstallUpdates {
        targets: Value,
    },
    SelectFileTarget {
        route: Option<String>,
    },
    SelectViewTarget {
        route: Option<String>,
    },
    SendFile {
        expected_target: String,
        path: String,
    },
    TakeShelf {
        payload_id: u64,
    },
    DismissShelf {
        payload_id: u64,
    },
    MarkShelfFailed {
        payload_id: Option<u64>,
        reason: String,
    },
    SyncReceivedFiles {
        files: Vec<ReceivedFileInput>,
    },
    PullClipboard,
    ReportClipboardPush {
        ok: bool,
        char_count: usize,
    },
    RequestScreenshot,
    ConfirmRemoteFrame {
        route: String,
        request_id: u64,
        frame_seq: u64,
    },
    FailRemoteFrame {
        route: String,
        request_id: u64,
        frame_seq: u64,
        reason: String,
    },
    RemoteClick {
        expected_route: String,
        frame_seq: u64,
        normalized_x: f32,
        normalized_y: f32,
        button: u8,
        count: u8,
    },
    RemoteScroll {
        expected_route: String,
        frame_seq: u64,
        dx: f32,
        dy: f32,
    },
    RemoteTypeText {
        expected_route: String,
        frame_seq: u64,
        text: String,
    },
    SaveRelayConfig {
        enabled: bool,
        #[serde(default)]
        mode: String,
        #[serde(default)]
        control_addr: String,
        #[serde(default)]
        tls_sha256_pin: String,
        #[serde(default)]
        node_name: String,
        #[serde(default)]
        bearer_token: Option<String>,
        #[serde(default)]
        clear_token: bool,
        #[serde(default = "default_true")]
        on_demand_only: bool,
        #[serde(default = "default_true")]
        sync_clipboard_over_wan: bool,
        #[serde(default = "default_true")]
        auto_upgrade_lan: bool,
        #[serde(default = "default_true")]
        enable_p2p: bool,
    },
    ImportRelayUri {
        uri: String,
    },
    ExportRelayUri,
    TestRelayConnection {
        #[serde(default)]
        control_addr: Option<String>,
        #[serde(default)]
        tls_sha256_pin: Option<String>,
        #[serde(default)]
        bearer_token: Option<String>,
    },
    ConnectWanPeer {
        fingerprint: String,
        #[serde(default)]
        open_stream: bool,
    },
    StartRemoteStream {
        #[serde(default)]
        route: Option<String>,
        #[serde(default)]
        mode: Option<String>,
        #[serde(default)]
        max_width: Option<u32>,
        #[serde(default)]
        target_fps: Option<u32>,
        #[serde(default)]
        display_index: Option<u32>,
        #[serde(default)]
        enable_audio: Option<bool>,
    },
    StopRemoteStream,
    SetStreamAudioMuted {
        muted: bool,
    },
    SetAdaptiveDisplay {
        enabled: bool,
        #[serde(default)]
        width: u32,
        #[serde(default)]
        height: u32,
        #[serde(default)]
        scale_factor: f32,
        #[serde(default)]
        display_index: u32,
    },
    WakeRemoteDisplay {
        #[serde(default)]
        target: Option<String>,
        #[serde(default = "default_true")]
        open_stream: bool,
    },
    SwitchWorkspaceTarget {
        target: String,
        #[serde(default)]
        mode: Option<String>,
        #[serde(default)]
        max_width: Option<u32>,
        #[serde(default)]
        target_fps: Option<u32>,
        #[serde(default)]
        display_index: Option<u32>,
        #[serde(default)]
        enable_audio: Option<bool>,
    },
    SetPointerMode {
        mode: String,
    },
    SetRemoteControl {
        #[serde(default)]
        route: Option<String>,
        #[serde(default)]
        keyboard_capture: bool,
    },
    RemotePointerMove {
        route: String,
        normalized_x: f32,
        normalized_y: f32,
    },
    RemoteMouseButton {
        route: String,
        normalized_x: f32,
        normalized_y: f32,
        button: u8,
        down: bool,
    },
    RemoteScrollAt {
        route: String,
        normalized_x: f32,
        normalized_y: f32,
        dx: f32,
        dy: f32,
    },
    RemoteKey {
        route: String,
        code: String,
        down: bool,
    },
    RemoteHotkey {
        route: String,
        #[serde(default)]
        modifiers: Vec<String>,
        key: String,
    },
    RemoteReleaseAllInput,
    SetRemotePrivacyCurtain {
        mask_display: bool,
        lock_on_disconnect: bool,
    },
    SetRemoteViewOnly {
        view_only: bool,
    },
    SetRemoteAudioMuted {
        muted: bool,
    },
    SetAppForeground {
        foreground: bool,
    },
    NotifyNetworkChanged {
        interface_epoch: u64,
    },
    SendWakeOnLan {
        peer_id: String,
    },
    SetAwayDesktopNotifications {
        enabled: bool,
    },
    SendRemoteInputText {
        text: String,
    },
    TableSelectCircle {
        circle_id: String,
    },
    TableRefresh,
    TableCreate {
        name: String,
    },
    TableInvite {
        circle: String,
        code: String,
        addr: String,
    },
    TableRespondInvite {
        token: String,
        accept: bool,
    },
    TableLeaveParty {
        circle: String,
        party: String,
    },
    TablePostNote {
        circle: String,
        text: String,
        request_id: String,
    },
    /// Shows a placeholder while the host copies the picked files into its cache.
    TableUploadStart {
        circle: String,
        request_id: String,
        name: String,
        count: usize,
    },
    TableUploadFail {
        request_id: String,
        message: String,
    },
    /// Publishes staged copies as one card. The host deletes each on `staged_cleanup`.
    TablePostFile {
        circle: String,
        paths: Vec<String>,
        request_id: String,
        #[serde(default)]
        width: Option<u32>,
        #[serde(default)]
        height: Option<u32>,
        #[serde(default)]
        rgba: Option<String>,
    },
    TableTakeCard {
        circle: String,
        key: String,
    },
    TableRecallCard {
        circle: String,
        key: String,
    },
    /// `x` and `y` use the same logical canvas as `TableCardUi::spatial_x` and `spatial_y`.
    TableMoveCard {
        circle: String,
        key: String,
        x: f32,
        y: f32,
    },
    TableArrange {
        circle: String,
    },
    /// Clears the unread count. `done` also drops the "new" marks when the user leaves.
    TableMarkSeen {
        circle: String,
        #[serde(default)]
        done: bool,
    },
    TableSetMessage {
        #[serde(default)]
        circle: Option<String>,
        message: String,
    },
    TablePreviewEvicted {
        keys: Vec<String>,
    },
    ClearPersonalMessage,
}

/// Transient sideband events emitted alongside `ui_snapshot` for heavy binary assets or OS hooks.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum MobileSidebandEvent {
    RemoteFrame {
        route: String,
        request_id: u64,
        frame_seq: u64,
        png_base64: String,
        logical_width: f32,
        logical_height: f32,
    },
    ClearRemoteFrame,
    TablePreview {
        key: String,
        image_base64: String,
    },
    Notice {
        level: String,
        message: String,
    },
    Log {
        level: String,
        message: String,
    },
    StagedCleanup {
        path: String,
    },
    CheckUpdate,
    Listener {
        port: u16,
    },
    FileLanded {
        payload_id: Option<u64>,
        complete: bool,
        name: String,
        saved_path: String,
        bytes: u64,
        blake3: String,
    },
    TableFilesSaved {
        paths: Vec<String>,
        hashes: Vec<String>,
    },
    /// New cards from someone else. Never carries note text.
    TableArrived {
        circle: String,
        title: String,
        message: String,
    },
    /// One-shot `unbezel-relay://` profile export for local clipboard copy (never stored in snapshot).
    RelayUriExported {
        uri: String,
    },
}

const fn default_true() -> bool {
    true
}

fn default_relay_mode() -> String {
    "custom".to_owned()
}

fn default_relay_state() -> String {
    "disabled".to_owned()
}

fn default_relay_status_label() -> String {
    "未启用".to_owned()
}

fn default_pointer_mode() -> String {
    "trackpad".to_owned()
}

fn default_stream_mode() -> String {
    "hybrid".to_owned()
}

fn normalize_stream_mode_label(raw: &str) -> &'static str {
    match raw.trim() {
        "video" | "ultra_low_latency_video" | "UltraLowLatencyVideo" => "video",
        "hybrid" | "hybrid_adaptive" | "HybridAdaptive" => "hybrid",
        _ => "sharp",
    }
}

fn default_one_usize() -> usize {
    1
}

/// Complete authoritative mobile UI snapshot rendered by both Android Compose and iOS `SwiftUI`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MobileUiSnapshot {
    #[serde(default)]
    pub engine_id: u64,
    #[serde(default)]
    pub snapshot_version: u64,
    pub fingerprint: String,
    pub notification_text: String,
    pub personal: PersonalUiSnapshot,
    pub nearby_peers: Vec<NearbyPeerUi>,
    pub clipboard: ClipboardUiSnapshot,
    pub files: FilesUiSnapshot,
    pub remote: RemoteUiSnapshot,
    pub table: CoffeeTableUiSnapshot,
    #[serde(default)]
    pub relay: RelayUiSnapshot,
    #[serde(default)]
    pub workspace_switcher: Vec<WorkspaceSwitcherItemUi>,
    #[serde(default)]
    pub away_desktop_notifications_enabled: bool,
}

/// Connectivity probe result for a relay node (`TLS + auth + UDP RTT`).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct RelayProbeUi {
    #[serde(default)]
    pub tls_ok: bool,
    #[serde(default)]
    pub auth_ok: bool,
    #[serde(default)]
    pub udp_ok: bool,
    #[serde(default)]
    pub tls_rtt_ms: Option<f64>,
    #[serde(default)]
    pub udp_rtt_ms: Option<f64>,
    #[serde(default)]
    pub error: Option<String>,
}

/// Cross-WAN relay configuration and runtime health projection (never contains raw bearer token).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct RelayUiSnapshot {
    pub enabled: bool,
    #[serde(default = "default_relay_mode")]
    pub mode: String,
    pub control_addr: String,
    pub tls_sha256_pin: String,
    pub node_name: String,
    pub has_token: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub workspace_synced: bool,
    #[serde(default = "default_true")]
    pub on_demand_only: bool,
    pub sync_clipboard_over_wan: bool,
    #[serde(default = "default_true")]
    pub auto_upgrade_lan: bool,
    #[serde(default = "default_true")]
    pub enable_p2p: bool,
    #[serde(default = "default_relay_state")]
    pub state: String,
    #[serde(default = "default_relay_status_label")]
    pub status_label: String,
    pub tls_rtt_ms: Option<f64>,
    pub udp_rtt_ms: Option<f64>,
    pub error: Option<String>,
    pub online_peer_count: usize,
    pub probing: bool,
    pub last_probe: Option<RelayProbeUi>,
}

impl Default for RelayUiSnapshot {
    fn default() -> Self {
        Self {
            enabled: false,
            mode: default_relay_mode(),
            control_addr: String::new(),
            tls_sha256_pin: String::new(),
            node_name: String::new(),
            has_token: false,
            workspace_synced: false,
            on_demand_only: true,
            sync_clipboard_over_wan: false,
            auto_upgrade_lan: true,
            enable_p2p: true,
            state: default_relay_state(),
            status_label: default_relay_status_label(),
            tls_rtt_ms: None,
            udp_rtt_ms: None,
            error: None,
            online_peer_count: 0,
            probing: false,
            last_probe: None,
        }
    }
}

/// Reachable workspace entry rendered inside the remote viewer's top `工作区切换条`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceSwitcherItemUi {
    pub fingerprint: String,
    pub route: Option<String>,
    pub target_key: String,
    pub display_name: String,
    pub platform_kind: String,
    pub status_text: String,
    #[serde(default)]
    pub connection_path_label: String,
    pub online: bool,
    #[serde(default)]
    pub wan_reachable: bool,
    #[serde(default)]
    pub screen_off: bool,
    pub input: bool,
    pub active: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PersonalUiSnapshot {
    pub joined: bool,
    pub blocked: bool,
    pub pairing: bool,
    pub remaining: usize,
    pub device_count_text: String,
    pub can_share: bool,
    pub pending: Option<PendingInvitationUi>,
    pub updates: Option<UpdatePlanUi>,
    pub members: Vec<PersonalMemberUi>,
    pub online_targets: Vec<TargetOptionUi>,
    pub message: String,
    #[serde(default)]
    pub remove_member_warning: String,
    #[serde(default)]
    pub leave_space_warning: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingInvitationUi {
    pub token: u64,
    pub name: String,
    pub code: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateTargetUi {
    pub fingerprint: String,
    pub admission: String,
    pub version: String,
    pub channel: String,
    pub generation: u64,
    pub sequence: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdatePlanUi {
    pub summary: String,
    pub details: String,
    pub targets: Vec<UpdateTargetUi>,
    pub found: usize,
    pub ready: usize,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PersonalMemberUi {
    pub fingerprint: String,
    pub name: String,
    pub display_name: String,
    pub platform: String,
    pub platform_label: String,
    pub platform_kind: String,
    pub code: String,
    pub picker_label: String,
    pub status_text: String,
    pub paused: bool,
    pub input: bool,
    pub online: bool,
    pub route: Option<String>,
    pub peer_id: Option<String>,
    #[serde(default)]
    pub connection_path: String,
    #[serde(default)]
    pub connection_path_label: String,
    #[serde(default)]
    pub rtt_ms: Option<f64>,
    #[serde(default)]
    pub wan_reachable: bool,
    #[serde(default)]
    pub wan_connecting: bool,
    #[serde(default)]
    pub wan_error: Option<String>,
    #[serde(default)]
    pub reachable: bool,
    #[serde(default)]
    pub screen_off: bool,
    #[serde(default = "default_one_usize")]
    pub monitor_count: usize,
    #[serde(default)]
    pub streaming: bool,
    #[serde(default)]
    pub view_action_label: String,
    #[serde(default)]
    pub route_token: u64,
    #[serde(default)]
    pub screen_locked: bool,
    #[serde(default)]
    pub wol_supported: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TargetOptionUi {
    pub route: String,
    pub label: String,
    pub input: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NearbyPeerUi {
    pub id: String,
    pub name: String,
    pub display_name: String,
    pub platform: String,
    pub platform_label: String,
    pub platform_kind: String,
    pub subtitle: String,
    pub fingerprint: String,
    pub addr: String,
    pub can_pair: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub relay_fingerprint: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClipboardUiSnapshot {
    pub status_text: String,
    pub last_remote_text: String,
    pub can_share: bool,
    pub can_pull_text: bool,
    pub token: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FilesUiSnapshot {
    pub file_target: Option<String>,
    pub file_target_label: String,
    pub can_send_file: bool,
    pub parked_items: Vec<ParkedShelfUi>,
    pub received_files: Vec<ReceivedFileUi>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ParkedShelfUi {
    pub payload_id: u64,
    pub source: String,
    pub summary: String,
    pub total_bytes: u64,
    pub size_text: String,
    pub file_count: usize,
    pub received_count: usize,
    pub receiving: bool,
    pub expired: bool,
    pub error: Option<String>,
    pub subtitle: String,
    pub action_label: String,
    pub can_act: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReceivedFileUi {
    pub name: String,
    pub saved_path: String,
    pub bytes: u64,
    pub size_text: String,
    pub blake3: String,
    pub time_text: String,
}

/// Remote display metadata projected from `RemoteDisplayInfo` (zero pixel payloads).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RemoteDisplayUi {
    pub index: u32,
    pub name: String,
    pub width: u32,
    pub height: u32,
    pub x: i32,
    pub y: i32,
    pub is_primary: bool,
    pub scale_factor: f32,
}

/// Live USP streaming & input telemetry for the active mobile remote viewer.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct RemoteStreamUiSnapshot {
    pub active: bool,
    pub session_id: u64,
    pub connecting: bool,
    pub waking: bool,
    pub transition_label: String,
    pub width: u32,
    pub height: u32,
    pub fps: f32,
    pub rtt_ms: f32,
    pub bitrate_kbps: u32,
    pub transport: String,
    #[serde(default = "default_stream_mode")]
    pub mode: String,
    pub codec: String,
    pub display_index: u32,
    #[serde(default = "default_true")]
    pub audio_supported: bool,
    pub audio_active: bool,
    #[serde(default = "default_true")]
    pub audio_muted: bool,
    pub adaptive_resolution: bool,
    #[serde(default = "default_pointer_mode")]
    pub pointer_mode: String,
}

impl Default for RemoteStreamUiSnapshot {
    fn default() -> Self {
        Self {
            active: false,
            session_id: 0,
            connecting: false,
            waking: false,
            transition_label: String::new(),
            width: 0,
            height: 0,
            fps: 0.0,
            rtt_ms: 0.0,
            bitrate_kbps: 0,
            transport: String::new(),
            mode: default_stream_mode(),
            codec: String::new(),
            display_index: 0,
            audio_supported: true,
            audio_active: false,
            audio_muted: true,
            adaptive_resolution: false,
            pointer_mode: default_pointer_mode(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RemoteUiSnapshot {
    pub view_target: Option<String>,
    pub view_target_label: String,
    pub can_preview: bool,
    pub view_only: bool,
    pub interactive: bool,
    pub access_hint: String,
    pub is_loading: bool,
    pub has_frame: bool,
    pub error: Option<String>,
    pub logical_width: f32,
    pub logical_height: f32,
    pub frame_seq: u64,
    pub request_seq: u64,
    #[serde(default)]
    pub control_status_label: String,
    #[serde(default)]
    pub view_target_fingerprint: Option<String>,
    #[serde(default)]
    pub target_screen_off: bool,
    #[serde(default = "default_one_usize")]
    pub monitor_count: usize,
    #[serde(default)]
    pub displays: Vec<RemoteDisplayUi>,
    #[serde(default)]
    pub route_token: u64,
    #[serde(default)]
    pub screen_locked: bool,
    #[serde(default)]
    pub privacy_curtain_active: bool,
    #[serde(default)]
    pub privacy_mask_display: bool,
    #[serde(default)]
    pub privacy_lock_on_disconnect: bool,
    #[serde(default)]
    pub privacy_curtain_supported: bool,
    #[serde(default)]
    pub user_view_only: bool,
    #[serde(default)]
    pub control_holder_label: Option<String>,
    #[serde(default)]
    pub input_feedback: Option<String>,
    #[serde(default)]
    pub stream: RemoteStreamUiSnapshot,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CoffeeTableUiSnapshot {
    /// False until the runtime has reported the saved tables once.
    pub loaded: bool,
    pub unread_total: usize,
    pub circles: Vec<TableCircleUi>,
    pub active_circle_id: String,
    pub active_circle_title: String,
    pub can_switch_circle: bool,
    pub ready: bool,
    pub manages: bool,
    pub has_online_files: bool,
    pub empty_title: String,
    pub empty_subtitle: String,
    pub footer_hint: String,
    pub message: String,
    pub invitation: Option<TableInvitationUi>,
    pub members: Vec<TablePartyUi>,
    pub invite_candidates: Vec<InviteCandidateUi>,
    pub cards: Vec<TableCardUi>,
    pub uploads: Vec<TableUploadUi>,
    #[serde(default)]
    pub all_preview_keys: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TableCircleUi {
    pub id: String,
    pub title: String,
    pub unread: usize,
}

/// Files being copied or published. Replaced by the real card once it is on the table.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TableUploadUi {
    pub id: String,
    pub circle: String,
    pub name: String,
    pub count: usize,
    pub status_text: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TableInvitationUi {
    pub token: String,
    pub name: String,
    pub code: String,
    pub title: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TablePartyUi {
    pub id: String,
    pub circle: String,
    pub label: String,
    pub display_label: String,
    pub mine: bool,
    pub can_remove: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InviteCandidateUi {
    pub id: String,
    pub name: String,
    pub display_name: String,
    pub fingerprint: String,
    pub addr: String,
    pub label: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TableCardUi {
    pub key: String,
    /// `note`, `link`, `image`, `file` or `files`.
    pub kind: String,
    /// The address when `kind` is `link`, otherwise empty.
    pub link: String,
    pub fresh: bool,
    pub selectable: bool,
    pub auto_fetch: bool,
    pub circle: String,
    pub name: String,
    pub owner: String,
    pub text: String,
    pub note: String,
    pub size: u64,
    pub size_text: String,
    pub count: usize,
    pub meta_text: String,
    pub mine: bool,
    pub online: bool,
    pub offline: bool,
    pub has_preview: bool,
    pub spatial_x: f32,
    pub spatial_y: f32,
    pub layer: u64,
    pub fraction: Option<f64>,
    pub rate: u64,
    pub progress_text: Option<String>,
    pub failed: bool,
    pub files: Vec<String>,
    pub status_label: String,
    pub primary_action_label: String,
}

/// Output of preparing a [`MobileAction`] against [`MobileUiStore`].
#[derive(Debug, Default)]
pub struct ActionOutcome {
    pub forward_request: Option<Value>,
    pub sidebands: Vec<MobileSidebandEvent>,
    pub snapshot_changed: bool,
    pub error: Option<String>,
    pub shelf_watchdog: Option<(u64, u64, u64)>,
}

/// Outcome of polling a per-transfer shelf receive watchdog.
#[derive(Debug, Clone, PartialEq)]
pub enum ShelfWatchdogPoll {
    /// Transfer is no longer receiving or attempt changed; stop the watchdog.
    Done,
    /// Progress occurred since the last check; sleep another interval with the updated progress seq.
    Continue(u64),
    /// No progress observed for the entire interval; item was marked failed and notice emitted.
    Stalled(MobileSidebandEvent),
}

#[derive(Debug, Clone)]
struct PendingRemoteFrame {
    route: String,
    request_id: u64,
    frame_seq: u64,
    logical_width: f32,
    logical_height: f32,
}

#[derive(Debug, Clone)]
struct RosterMemberState {
    fingerprint: String,
    name: String,
    platform: String,
    code: String,
    paused: bool,
    input: bool,
    route: Option<String>,
    route_token: u64,
    peer_id: Option<String>,
    connection_path: String,
    rtt_ms: Option<f64>,
    wan_reachable: bool,
    wan_connecting: bool,
    wan_error: Option<String>,
    screen_off: bool,
    screen_locked: bool,
    monitor_count: usize,
    displays: Vec<RemoteDisplayUi>,
    privacy_curtain_active: bool,
    privacy_mask_display: bool,
    privacy_lock_on_disconnect: bool,
    privacy_curtain_supported: bool,
    wol_supported: bool,
    streaming: bool,
}

#[derive(Debug, Clone)]
struct ParkedShelfState {
    payload_id: u64,
    source: String,
    summary: String,
    total_bytes: u64,
    file_count: usize,
    received_count: usize,
    landed_paths: HashSet<String>,
    receiving: bool,
    expired: bool,
    error: Option<String>,
    take_attempt: u64,
    progress_seq: u64,
}

#[derive(Debug, Clone)]
struct TableCardState {
    key: String,
    circle: String,
    name: String,
    owner: String,
    text: String,
    note: String,
    size: u64,
    count: usize,
    mine: bool,
    online: bool,
    has_preview: bool,
    preview_emitted: bool,
    slot: Option<usize>,
    revision: u64,
    position: Option<[f32; 2]>,
    fraction: Option<f64>,
    rate: u64,
    failed: bool,
    fresh: bool,
    files: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct RelayDiscoveredPeerState {
    fingerprint: String,
    short_code: String,
    id: String,
    name: String,
    platform: String,
    supports_tables: bool,
}

struct MergedNearbyCandidate<'a> {
    id: &'a str,
    name: &'a str,
    platform: &'a str,
    short_code: &'a str,
    addr: &'a str,
    supports_tables: bool,
    relay_fingerprint: Option<String>,
    via_relay_only: bool,
    title: String,
}

/// Authoritative in-memory presentation state store shared across Android and iOS.
#[derive(Debug)]
pub struct MobileUiStore {
    config: MobileUiConfig,
    engine_id: u64,
    snapshot_version: u64,
    fingerprint: String,

    // Personal roster
    joined: bool,
    blocked: bool,
    pairing: bool,
    remaining: usize,
    pending: Option<PendingInvitationUi>,
    updates: Option<UpdatePlanUi>,
    members: Vec<RosterMemberState>,
    personal_message: String,

    // Discovery (physical LAN vs same-relay presence strictly isolated)
    discovered_peers: Vec<DiscoveredPeerInput>,
    relay_discovered_peers: Vec<RelayDiscoveredPeerState>,

    // Clipboard
    clipboard_token: Option<String>,
    clipboard_auto: bool,
    clipboard_materialized: bool,
    clipboard_can_pull_text: bool,
    clipboard_status: String,
    last_remote_clipboard: String,

    // Targets & Remote Preview
    file_target: Option<String>,
    view_target: Option<String>,
    view_target_fingerprint: Option<String>,
    screen_request: u64,
    remote_loading: bool,
    remote_has_frame: bool,
    remote_error: Option<String>,
    remote_logical_width: f32,
    remote_logical_height: f32,
    remote_frame_seq: u64,
    remote_confirmed_frame_seq: u64,
    pending_remote_frame: Option<PendingRemoteFrame>,
    user_view_only: bool,
    away_desktop_notifications_enabled: bool,
    control_holder_label: Option<String>,
    input_feedback: Option<String>,
    privacy_mask_display_override: Option<bool>,
    privacy_lock_on_disconnect_override: Option<bool>,
    stream: RemoteStreamUiSnapshot,

    // Cross-WAN Relay
    relay: RelayUiSnapshot,

    // Direct transfers
    offer_routes: HashMap<u64, String>,
    parked_items: Vec<ParkedShelfState>,
    received_files: Vec<ReceivedFileUi>,

    // Shared Coffee Table
    table_circles: Vec<TableCircleUi>,
    table_active_circle: String,
    table_members: Vec<TablePartyUi>,
    table_member_codes: HashMap<String, HashSet<String>>,
    table_cards: Vec<TableCardState>,
    table_invitation: Option<TableInvitationUi>,
    table_message: String,
    table_message_circle: Option<String>,
    table_uploads: Vec<TableUploadUi>,
    table_loaded: bool,
    ledger: TableLedger,
}

impl MobileUiStore {
    pub fn new(config: MobileUiConfig, fingerprint: String) -> Self {
        Self::with_engine_id(config, fingerprint, 1)
    }

    pub fn with_engine_id(config: MobileUiConfig, fingerprint: String, engine_id: u64) -> Self {
        Self {
            config,
            engine_id,
            snapshot_version: 1,
            fingerprint,
            joined: false,
            blocked: false,
            pairing: false,
            remaining: 0,
            pending: None,
            updates: None,
            members: Vec::new(),
            personal_message: String::new(),
            discovered_peers: Vec::new(),
            relay_discovered_peers: Vec::new(),
            clipboard_token: None,
            clipboard_auto: false,
            clipboard_materialized: false,
            clipboard_can_pull_text: false,
            clipboard_status: "等待连接后同步".to_owned(),
            last_remote_clipboard: String::new(),
            file_target: None,
            view_target: None,
            view_target_fingerprint: None,
            screen_request: 0,
            remote_loading: false,
            remote_has_frame: false,
            remote_error: None,
            remote_logical_width: 0.0,
            remote_logical_height: 0.0,
            remote_frame_seq: 0,
            remote_confirmed_frame_seq: 0,
            pending_remote_frame: None,
            user_view_only: false,
            away_desktop_notifications_enabled: false,
            control_holder_label: None,
            input_feedback: None,
            privacy_mask_display_override: None,
            privacy_lock_on_disconnect_override: None,
            stream: RemoteStreamUiSnapshot::default(),
            relay: RelayUiSnapshot::default(),
            offer_routes: HashMap::new(),
            parked_items: Vec::new(),
            received_files: Vec::new(),
            table_circles: Vec::new(),
            table_active_circle: String::new(),
            table_members: Vec::new(),
            table_member_codes: HashMap::new(),
            table_cards: Vec::new(),
            table_invitation: None,
            table_message: String::new(),
            table_message_circle: None,
            table_uploads: Vec::new(),
            table_loaded: false,
            ledger: TableLedger::default(),
        }
    }

    /// Remembers seen and downloaded cards in `file`. Call before the first runtime event.
    pub fn open_ledger(&mut self, file: PathBuf, inbox: PathBuf) {
        self.ledger = TableLedger::open(file, inbox);
    }

    pub fn snapshot_version(&self) -> u64 {
        self.snapshot_version
    }

    pub fn next_snapshot(&mut self) -> MobileUiSnapshot {
        self.snapshot_version = self.snapshot_version.saturating_add(1);
        self.snapshot()
    }

    pub fn poll_shelf_watchdog(
        &mut self,
        payload_id: u64,
        attempt: u64,
        seen_progress_seq: u64,
        reason: &str,
    ) -> ShelfWatchdogPoll {
        let Some(item) = self
            .parked_items
            .iter_mut()
            .find(|p| p.payload_id == payload_id && p.receiving && p.take_attempt == attempt)
        else {
            return ShelfWatchdogPoll::Done;
        };
        if item.progress_seq != seen_progress_seq {
            return ShelfWatchdogPoll::Continue(item.progress_seq);
        }
        item.receiving = false;
        item.error = Some(reason.to_owned());
        ShelfWatchdogPoll::Stalled(MobileSidebandEvent::Notice {
            level: "error".to_owned(),
            message: "文件接收超时，请在列表中点击重试".to_owned(),
        })
    }

    pub fn is_connected(&self) -> bool {
        self.members.iter().any(|m| m.route.is_some())
    }

    fn online_routes(&self) -> HashSet<&str> {
        self.members
            .iter()
            .filter_map(|m| m.route.as_deref())
            .collect()
    }

    fn host_view_only(&self) -> bool {
        let Some(target) = self.view_target.as_deref() else {
            return false;
        };
        !self
            .members
            .iter()
            .any(|m| m.route.as_deref() == Some(target) && m.input)
    }

    fn view_only(&self) -> bool {
        self.user_view_only || self.host_view_only()
    }

    fn clear_remote_preview(&mut self) {
        self.screen_request = self.screen_request.wrapping_add(1);
        self.remote_loading = false;
        self.remote_has_frame = false;
        self.remote_confirmed_frame_seq = 0;
        self.pending_remote_frame = None;
        self.remote_error = None;
        self.remote_logical_width = 0.0;
        self.remote_logical_height = 0.0;
        self.control_holder_label = None;
        self.input_feedback = None;
        self.privacy_mask_display_override = None;
        self.privacy_lock_on_disconnect_override = None;
        let pointer_mode = self.stream.pointer_mode.clone();
        let audio_supported = self.stream.audio_supported;
        self.stream = RemoteStreamUiSnapshot {
            audio_supported,
            pointer_mode,
            ..RemoteStreamUiSnapshot::default()
        };
    }

    fn clear_remote_frame_only(&mut self) {
        self.screen_request = self.screen_request.wrapping_add(1);
        self.remote_has_frame = false;
        self.remote_confirmed_frame_seq = 0;
        self.pending_remote_frame = None;
        self.remote_logical_width = 0.0;
        self.remote_logical_height = 0.0;
    }

    /// Projects the entire current mobile state into a clean, serializable [`MobileUiSnapshot`].
    #[allow(clippy::too_many_lines)]
    pub fn snapshot(&self) -> MobileUiSnapshot {
        let online_count = self.members.iter().filter(|m| m.route.is_some()).count();
        let reachable_count = self
            .members
            .iter()
            .filter(|m| !m.paused && (m.route.is_some() || m.wan_reachable))
            .count();
        let total_count = self.members.len() + 1;
        let device_count_text = if reachable_count > online_count {
            format!("共 {total_count} 台，{} 台可达", reachable_count + 1)
        } else {
            format!("共 {total_count} 台，{} 台在线", online_count + 1)
        };
        let can_share = online_count > 0;

        let notification_text = if let Some(pending) = &self.pending {
            format!("「{}」请求加入我的设备，请核对配对码", pending.name)
        } else {
            device_count_text.clone()
        };

        let members: Vec<PersonalMemberUi> = self
            .members
            .iter()
            .map(|m| {
                let display_name = peer_title(&m.name);
                let suffix: String = m
                    .code
                    .chars()
                    .rev()
                    .take(4)
                    .collect::<String>()
                    .chars()
                    .rev()
                    .collect();
                let online = m.route.is_some();
                let reachable = !m.paused && (online || m.wan_reachable);
                let viewing_this = (self.view_target.is_some() && self.view_target == m.route)
                    || (self.stream.active
                        && self
                            .view_target_fingerprint
                            .as_deref()
                            .is_some_and(|fp| fp.eq_ignore_ascii_case(&m.fingerprint)))
                    || m.streaming;
                let status_text = if m.paused {
                    "已暂停"
                } else if m.streaming || (viewing_this && self.stream.active) {
                    "画面中"
                } else if online && m.screen_off {
                    "已息屏"
                } else if online {
                    "在线"
                } else if m.wan_connecting {
                    "正在接通工作区…"
                } else if m.wan_reachable {
                    "跨网待机"
                } else {
                    "离线"
                };
                let connection_path_label = format_connection_path_label(
                    &m.connection_path,
                    m.rtt_ms,
                    m.wan_reachable,
                    online,
                );
                let view_action_label =
                    if viewing_this && (self.remote_has_frame || self.stream.active) {
                        "回到画面"
                    } else {
                        "进入画面"
                    };
                PersonalMemberUi {
                    fingerprint: m.fingerprint.clone(),
                    name: m.name.clone(),
                    display_name: display_name.clone(),
                    platform: m.platform.clone(),
                    platform_label: platform_display_name(&m.platform),
                    platform_kind: platform_kind(&m.platform).to_owned(),
                    code: m.code.clone(),
                    picker_label: format!("{display_name} · {suffix}"),
                    status_text: status_text.to_owned(),
                    paused: m.paused,
                    input: m.input,
                    online,
                    route: m.route.clone(),
                    peer_id: m.peer_id.clone(),
                    connection_path: m.connection_path.clone(),
                    connection_path_label,
                    rtt_ms: m.rtt_ms,
                    wan_reachable: m.wan_reachable,
                    wan_connecting: m.wan_connecting,
                    wan_error: m.wan_error.clone(),
                    reachable,
                    screen_off: m.screen_off,
                    monitor_count: m.monitor_count.max(1),
                    streaming: m.streaming || (viewing_this && self.stream.active),
                    view_action_label: view_action_label.to_owned(),
                    route_token: m.route_token,
                    screen_locked: m.screen_locked,
                    wol_supported: m.wol_supported,
                }
            })
            .collect();

        let online_targets: Vec<TargetOptionUi> = members
            .iter()
            .filter_map(|m| {
                m.route.as_ref().map(|route| TargetOptionUi {
                    route: route.clone(),
                    label: m.picker_label.clone(),
                    input: m.input,
                })
            })
            .collect();

        let mut workspace_switcher: Vec<WorkspaceSwitcherItemUi> = members
            .iter()
            .filter(|m| m.reachable)
            .map(|m| {
                let target_key = m.route.clone().unwrap_or_else(|| m.fingerprint.clone());
                let active = (self.view_target.is_some() && self.view_target == m.route)
                    || self
                        .view_target_fingerprint
                        .as_deref()
                        .is_some_and(|fp| fp.eq_ignore_ascii_case(&m.fingerprint));
                WorkspaceSwitcherItemUi {
                    fingerprint: m.fingerprint.clone(),
                    route: m.route.clone(),
                    target_key,
                    display_name: m.display_name.clone(),
                    platform_kind: m.platform_kind.clone(),
                    status_text: m.status_text.clone(),
                    connection_path_label: m.connection_path_label.clone(),
                    online: m.online,
                    wan_reachable: m.wan_reachable,
                    screen_off: m.screen_off,
                    input: m.input,
                    active,
                }
            })
            .collect();
        workspace_switcher.sort_by(|a, b| {
            b.online
                .cmp(&a.online)
                .then(a.display_name.cmp(&b.display_name))
        });

        // Filter & merge nearby peers across physical LAN discovery (`self.discovered_peers`) and
        // same-relay presence (`self.relay_discovered_peers`) while keeping backend LAN tables
        // and Coffee Table `invite_candidates` strictly isolated.
        let mut merged_nearby: Vec<MergedNearbyCandidate<'_>> = Vec::new();
        let mut seen_short_codes: HashSet<String> = HashSet::new();
        for peer in &self.discovered_peers {
            if !is_valid_nearby_peer(peer.supports_tables, &peer.fingerprint)
                || self
                    .members
                    .iter()
                    .any(|m| m.code.eq_ignore_ascii_case(&peer.fingerprint))
            {
                continue;
            }
            let code_upper = peer.fingerprint.trim().to_ascii_uppercase();
            if !seen_short_codes.insert(code_upper) {
                continue;
            }
            let relay_fp = self
                .relay_discovered_peers
                .iter()
                .find(|r| r.short_code.eq_ignore_ascii_case(&peer.fingerprint))
                .map(|r| r.fingerprint.clone());
            let raw = if peer.name.trim().is_empty() {
                peer.id.as_str()
            } else {
                peer.name.as_str()
            };
            merged_nearby.push(MergedNearbyCandidate {
                id: &peer.id,
                name: &peer.name,
                platform: &peer.platform,
                short_code: &peer.fingerprint,
                addr: &peer.addr,
                supports_tables: peer.supports_tables,
                relay_fingerprint: relay_fp,
                via_relay_only: false,
                title: peer_title(raw),
            });
        }
        for r in &self.relay_discovered_peers {
            if !is_valid_relay_pair_peer(&r.short_code, &r.fingerprint)
                || self.members.iter().any(|m| {
                    m.code.eq_ignore_ascii_case(&r.short_code)
                        || m.fingerprint.eq_ignore_ascii_case(&r.fingerprint)
                })
            {
                continue;
            }
            let code_upper = r.short_code.trim().to_ascii_uppercase();
            if !seen_short_codes.insert(code_upper) {
                continue;
            }
            let raw = if r.name.trim().is_empty() {
                r.id.as_str()
            } else {
                r.name.as_str()
            };
            merged_nearby.push(MergedNearbyCandidate {
                id: &r.id,
                name: &r.name,
                platform: &r.platform,
                short_code: &r.short_code,
                addr: "",
                supports_tables: r.supports_tables,
                relay_fingerprint: Some(r.fingerprint.clone()),
                via_relay_only: true,
                title: peer_title(raw),
            });
        }

        let can_pair_global = !self.pairing && !self.blocked && self.pending.is_none();
        let nearby_peers: Vec<NearbyPeerUi> = merged_nearby
            .iter()
            .map(|cand| {
                let duplicate_name = merged_nearby.iter().any(|other| {
                    !other.short_code.eq_ignore_ascii_case(cand.short_code)
                        && other.id != cand.id
                        && other.title == cand.title
                });
                let plat_label = platform_display_name(cand.platform);
                let subtitle = if cand.via_relay_only {
                    if duplicate_name {
                        let suffix: String = cand
                            .short_code
                            .chars()
                            .rev()
                            .take(4)
                            .collect::<String>()
                            .chars()
                            .rev()
                            .collect();
                        format!("{plat_label} · 同中继可发现 · {suffix}")
                    } else {
                        format!("{plat_label} · 同中继可发现")
                    }
                } else if duplicate_name {
                    format!("{plat_label} · {}", cand.addr)
                } else {
                    plat_label.clone()
                };
                let pair_eligible = if cand.via_relay_only {
                    cand.relay_fingerprint
                        .as_deref()
                        .is_some_and(|fp| is_valid_relay_pair_peer(cand.short_code, fp))
                } else {
                    is_valid_nearby_peer(cand.supports_tables, cand.short_code)
                };
                NearbyPeerUi {
                    id: cand.id.to_owned(),
                    name: cand.name.to_owned(),
                    display_name: cand.title.clone(),
                    platform: cand.platform.to_owned(),
                    platform_label: plat_label,
                    platform_kind: platform_kind(cand.platform).to_owned(),
                    subtitle,
                    fingerprint: cand.short_code.to_owned(),
                    addr: cand.addr.to_owned(),
                    can_pair: can_pair_global && pair_eligible,
                    relay_fingerprint: cand.relay_fingerprint.clone(),
                }
            })
            .collect();

        let file_target_label = self
            .file_target
            .as_deref()
            .and_then(|r| online_targets.iter().find(|t| t.route == r))
            .map_or_else(
                || {
                    if online_targets.is_empty() {
                        "暂无在线设备".to_owned()
                    } else {
                        "请选择设备".to_owned()
                    }
                },
                |t| t.label.clone(),
            );

        let view_target_member = self
            .view_target
            .as_deref()
            .and_then(|r| members.iter().find(|m| m.route.as_deref() == Some(r)))
            .or_else(|| {
                self.view_target_fingerprint.as_deref().and_then(|fp| {
                    members
                        .iter()
                        .find(|m| m.fingerprint.eq_ignore_ascii_case(fp))
                })
            });
        let view_target_label = view_target_member.map_or_else(
            || {
                if online_targets.is_empty() && workspace_switcher.is_empty() {
                    "暂无在线设备".to_owned()
                } else {
                    "请选择设备".to_owned()
                }
            },
            |m| m.picker_label.clone(),
        );
        let view_target_state = self
            .view_target
            .as_deref()
            .and_then(|r| self.members.iter().find(|m| m.route.as_deref() == Some(r)))
            .or_else(|| {
                self.view_target_fingerprint.as_deref().and_then(|fp| {
                    self.members
                        .iter()
                        .find(|m| m.fingerprint.eq_ignore_ascii_case(fp))
                })
            });
        let target_screen_off = view_target_member.is_some_and(|m| m.screen_off);
        let monitor_count = view_target_member.map_or(1, |m| m.monitor_count.max(1));
        let displays = view_target_state.map_or_else(Vec::new, |m| m.displays.clone());
        let route_token = view_target_state.map_or(0, |m| m.route_token);
        let screen_locked = view_target_state.is_some_and(|m| m.screen_locked);
        let privacy_curtain_active = view_target_state.is_some_and(|m| m.privacy_curtain_active);
        let privacy_mask_display = self
            .privacy_mask_display_override
            .unwrap_or_else(|| view_target_state.is_some_and(|m| m.privacy_mask_display));
        let privacy_lock_on_disconnect = self
            .privacy_lock_on_disconnect_override
            .unwrap_or_else(|| view_target_state.is_some_and(|m| m.privacy_lock_on_disconnect));
        let privacy_curtain_supported =
            view_target_state.is_some_and(|m| m.privacy_curtain_supported);

        let parked_items: Vec<ParkedShelfUi> = self
            .parked_items
            .iter()
            .map(|item| {
                let size_text = format_byte_size(item.total_bytes);
                let progress_tag = if item.file_count > 1 && item.received_count > 0 {
                    format!(" · 已完成 {}/{}", item.received_count, item.file_count)
                } else {
                    String::new()
                };
                let err_line = item
                    .error
                    .as_deref()
                    .filter(|e| !e.is_empty())
                    .map_or_default(|e| format!("\n{e}"));
                let subtitle =
                    format!("来自 {} · {size_text}{progress_tag}{err_line}", item.source);
                let action_label = if item.receiving {
                    "接收中..."
                } else if item.expired {
                    "清除"
                } else if item.error.as_deref().is_some_and(|e| !e.is_empty()) {
                    "重试"
                } else {
                    "接收"
                };
                ParkedShelfUi {
                    payload_id: item.payload_id,
                    source: item.source.clone(),
                    summary: item.summary.clone(),
                    total_bytes: item.total_bytes,
                    size_text,
                    file_count: item.file_count,
                    received_count: item.received_count,
                    receiving: item.receiving,
                    expired: item.expired,
                    error: item.error.clone(),
                    subtitle,
                    action_label: action_label.to_owned(),
                    can_act: !item.receiving,
                }
            })
            .collect();

        let can_preview =
            self.view_target.is_some() || self.stream.connecting || self.stream.waking;
        let host_view_only = self.host_view_only();
        let view_only = self.user_view_only || host_view_only;
        let interactive = self.view_target.is_some()
            && !view_only
            && self.remote_has_frame
            && self.remote_confirmed_frame_seq > 0;
        let access_hint = if host_view_only {
            "此设备仅支持查看画面。".to_owned()
        } else if self.user_view_only {
            "已切换为仅查看模式，可随时恢复远端操控。".to_owned()
        } else {
            "对方允许远端操控后，可轻点画面进行操作。".to_owned()
        };
        let transition_label = if self.stream.waking {
            "正在唤醒远端屏幕…".to_owned()
        } else if self.stream.connecting {
            "正在接通工作区…".to_owned()
        } else {
            String::new()
        };
        let control_status_label = if !can_preview {
            "设备已断开"
        } else if self.stream.waking {
            "正在唤醒远端屏幕…"
        } else if self.stream.connecting {
            "正在接通工作区…"
        } else if self.remote_loading && !self.remote_has_frame {
            "正在读取画面…"
        } else if interactive {
            "可控制"
        } else if self.remote_has_frame || view_only {
            "仅查看"
        } else {
            "尚未读取画面"
        }
        .to_owned();
        let mut stream_snap = self.stream.clone();
        stream_snap.transition_label = transition_label;

        // Shared Coffee Table projection
        let active_id = self.table_active_circle.clone();
        let ready = !active_id.is_empty();
        let active_title = self
            .table_circles
            .iter()
            .find(|c| c.id == active_id)
            .map_or_else(|| "共享茶几".to_owned(), |c| c.title.clone());

        let active_members_raw: Vec<&TablePartyUi> = self
            .table_members
            .iter()
            .filter(|m| m.circle == active_id)
            .collect();
        let manages = active_members_raw
            .iter()
            .any(|m| m.mine && m.id == active_id);
        let active_members: Vec<TablePartyUi> = active_members_raw
            .into_iter()
            .map(|m| {
                let can_remove = !m.mine && manages;
                let display_label = if m.mine {
                    "我的设备".to_owned()
                } else if manages {
                    format!("移出 {}", m.label)
                } else {
                    m.label.clone()
                };
                TablePartyUi {
                    id: m.id.clone(),
                    circle: m.circle.clone(),
                    label: m.label.clone(),
                    display_label,
                    mine: m.mine,
                    can_remove,
                }
            })
            .collect();

        let existing_codes = self.table_member_codes.get(&active_id);
        let invite_candidates: Vec<InviteCandidateUi> = self
            .discovered_peers
            .iter()
            .filter(|peer| {
                if !is_valid_nearby_peer(peer.supports_tables, &peer.fingerprint) {
                    return false;
                }
                let upper = peer.fingerprint.to_ascii_uppercase();
                let in_circle = existing_codes.is_some_and(|set| set.contains(&upper));
                let in_personal = self
                    .members
                    .iter()
                    .any(|m| m.code.eq_ignore_ascii_case(&peer.fingerprint));
                !in_circle && !in_personal
            })
            .map(|peer| {
                let display_name = peer_title(if peer.name.trim().is_empty() {
                    &peer.id
                } else {
                    &peer.name
                });
                InviteCandidateUi {
                    id: peer.id.clone(),
                    name: peer.name.clone(),
                    label: format!("{display_name} · {}", peer.fingerprint),
                    display_name,
                    fingerprint: peer.fingerprint.clone(),
                    addr: peer.addr.clone(),
                }
            })
            .collect();

        let active_cards_raw: Vec<&TableCardState> = self
            .table_cards
            .iter()
            .filter(|c| c.circle == active_id)
            .collect();
        let has_online_files = active_cards_raw
            .iter()
            .any(|c| c.text.is_empty() && c.online);
        let circles: Vec<TableCircleUi> = self
            .table_circles
            .iter()
            .map(|c| TableCircleUi {
                unread: self.unread(&c.id),
                ..c.clone()
            })
            .collect();
        let unread_total = circles.iter().map(|c| c.unread).sum();
        let audience = match active_members.len() {
            0 | 1 => "仅我的设备可见".to_owned(),
            n => format!("{n} 位成员可见"),
        };

        let cards: Vec<TableCardUi> = active_cards_raw
            .iter()
            .enumerate()
            .map(|(idx, card)| {
                let offline = card.text.is_empty() && !card.online && card.files.is_empty();
                let size_text = format_byte_size(card.size);
                let mut meta_parts = Vec::with_capacity(3);
                if card.mine {
                    meta_parts.push("我放的".to_owned());
                } else if !card.owner.is_empty() {
                    meta_parts.push(card.owner.clone());
                }
                if card.count > 1 {
                    meta_parts.push(format!("{} 个文件", card.count));
                }
                if card.text.is_empty() && card.size > 0 {
                    meta_parts.push(size_text.clone());
                }
                let meta_text = meta_parts.join(" · ");

                let slot = card.slot.unwrap_or(idx);
                let spatial_x = match card.position {
                    Some([px, _]) => px * SPACE_WIDTH + SPACE_MARGIN,
                    None => ((slot % 3) as f32 / 2.0) * SPACE_WIDTH + SPACE_MARGIN,
                };
                let spatial_y = match card.position {
                    Some([_, py]) => py * SPACE_UNIT_Y + SPACE_MARGIN,
                    None => (slot / 3) as f32 * 174.0 + SPACE_MARGIN,
                };

                let progress_text = card.fraction.map(|frac| {
                    let pct = (frac * 100.0).clamp(0.0, 100.0) as u32;
                    let rate_str = if card.rate > 0 {
                        format!("{}/s", format_byte_size(card.rate))
                    } else {
                        "正在接收".to_owned()
                    };
                    format!("{pct}%  {rate_str}")
                });

                let link = web_link(&card.text);
                let kind = if link.is_some() {
                    "link"
                } else if !card.text.is_empty() {
                    "note"
                } else if card.count > 1 {
                    "files"
                } else if card.has_preview || is_image_name(&card.name) {
                    "image"
                } else {
                    "file"
                };
                // The publisher already owns the original, so it is opened, not downloaded.
                let primary_action_label = if link.is_some() {
                    "打开链接"
                } else if !card.text.is_empty() {
                    "复制"
                } else if card.failed {
                    "重试"
                } else if card.mine || !card.files.is_empty() {
                    "打开"
                } else {
                    "下载"
                };
                let status_label = if offline {
                    "来源设备离线"
                } else {
                    primary_action_label
                };

                TableCardUi {
                    key: card.key.clone(),
                    kind: kind.to_owned(),
                    link: link.unwrap_or_default().to_owned(),
                    fresh: card.fresh,
                    selectable: card.text.is_empty() && !offline,
                    auto_fetch: card.has_preview
                        && card.text.is_empty()
                        && card.online
                        && card.files.is_empty()
                        && card.fraction.is_none()
                        && card.size <= AUTO_FETCH_LIMIT,
                    circle: card.circle.clone(),
                    name: card.name.clone(),
                    owner: card.owner.clone(),
                    text: card.text.clone(),
                    note: card.note.clone(),
                    size: card.size,
                    size_text,
                    count: card.count,
                    meta_text,
                    mine: card.mine,
                    online: card.online,
                    offline,
                    has_preview: card.has_preview,
                    spatial_x,
                    spatial_y,
                    layer: card.revision,
                    fraction: card.fraction,
                    rate: card.rate,
                    progress_text,
                    failed: card.failed,
                    files: card.files.clone(),
                    status_label: status_label.to_owned(),
                    primary_action_label: primary_action_label.to_owned(),
                }
            })
            .collect();

        let visible_table_message = if !self.table_message.is_empty()
            && (self.table_message_circle.is_none()
                || self.table_message_circle.as_deref() == Some(active_id.as_str()))
        {
            self.table_message.clone()
        } else {
            String::new()
        };

        let (empty_title, empty_subtitle) = if ready {
            (
                "茶几上还没有内容".to_owned(),
                "用下方按钮放照片、文件或便签".to_owned(),
            )
        } else {
            (
                "暂无茶几".to_owned(),
                "在本机新建茶几，或接受附近的邀请".to_owned(),
            )
        };

        let all_preview_keys: Vec<String> = self
            .table_cards
            .iter()
            .filter(|c| c.has_preview)
            .map(|c| c.key.clone())
            .collect();

        MobileUiSnapshot {
            engine_id: self.engine_id,
            snapshot_version: self.snapshot_version,
            fingerprint: self.fingerprint.clone(),
            notification_text,
            personal: PersonalUiSnapshot {
                joined: self.joined,
                blocked: self.blocked,
                pairing: self.pairing,
                remaining: self.remaining,
                device_count_text,
                can_share,
                pending: self.pending.clone(),
                updates: self.updates.clone(),
                members,
                online_targets,
                message: self.personal_message.clone(),
                remove_member_warning:
                    "所有个人设备都将停止与它同步，已接收的本地文件会保留。离线设备会在重连后收到变更，再次加入需要重新配对。"
                        .to_owned(),
                leave_space_warning:
                    "本机将停止同步，已接收的本地文件会保留。其他设备仍可互联，重新加入需要配对。"
                        .to_owned(),
            },
            nearby_peers,
            clipboard: ClipboardUiSnapshot {
                status_text: self.clipboard_status.clone(),
                last_remote_text: self.last_remote_clipboard.clone(),
                can_share,
                can_pull_text: can_share
                    && self.clipboard_token.is_some()
                    && self.clipboard_can_pull_text,
                token: self.clipboard_token.clone(),
            },
            files: FilesUiSnapshot {
                file_target: self.file_target.clone(),
                file_target_label,
                can_send_file: self.file_target.is_some(),
                parked_items,
                received_files: self.received_files.clone(),
            },
            remote: RemoteUiSnapshot {
                view_target: self.view_target.clone(),
                view_target_label,
                can_preview,
                view_only,
                interactive,
                access_hint,
                is_loading: self.remote_loading || self.stream.connecting || self.stream.waking,
                has_frame: self.remote_has_frame,
                error: self.remote_error.clone(),
                logical_width: self.remote_logical_width,
                logical_height: self.remote_logical_height,
                frame_seq: self.remote_confirmed_frame_seq,
                request_seq: self.screen_request,
                control_status_label,
                view_target_fingerprint: self.view_target_fingerprint.clone(),
                target_screen_off,
                monitor_count,
                displays,
                route_token,
                screen_locked,
                privacy_curtain_active,
                privacy_mask_display,
                privacy_lock_on_disconnect,
                privacy_curtain_supported,
                user_view_only: self.user_view_only,
                control_holder_label: self.control_holder_label.clone(),
                input_feedback: self.input_feedback.clone(),
                stream: stream_snap,
            },
            table: CoffeeTableUiSnapshot {
                loaded: self.table_loaded,
                unread_total,
                circles,
                active_circle_id: active_id,
                active_circle_title: active_title,
                can_switch_circle: self.table_circles.len() > 1,
                ready,
                manages,
                has_online_files,
                empty_title,
                empty_subtitle,
                footer_hint: format!("{audience} · 原件由发布设备提供"),
                message: visible_table_message,
                invitation: self.table_invitation.clone(),
                members: active_members,
                invite_candidates,
                cards,
                uploads: self
                    .table_uploads
                    .iter()
                    .filter(|u| u.circle == self.table_active_circle)
                    .cloned()
                    .collect(),
                all_preview_keys,
            },
            relay: self.relay.clone(),
            workspace_switcher,
            away_desktop_notifications_enabled: self.away_desktop_notifications_enabled,
        }
    }

    /// Updates clipboard UI projection when the runtime writes a received clipboard payload.
    pub fn apply_clipboard_write(
        &mut self,
        text: &str,
        sensitive: bool,
        auto_sync: bool,
    ) -> MobileSidebandEvent {
        let char_count = text.chars().count();
        self.last_remote_clipboard = if sensitive {
            format!("验证码已复制到本机剪贴板（{char_count} 位）")
        } else {
            text.to_owned()
        };
        self.clipboard_status = match (sensitive, auto_sync) {
            (true, true) => format!("已自动同步验证码到本机剪贴板（{char_count} 位）"),
            (true, false) => format!("已手动拉取验证码到本机剪贴板（{char_count} 位）"),
            (false, true) => format!("已自动同步到本机剪贴板（{char_count} 字）"),
            (false, false) => format!("已手动拉取到本机剪贴板（{char_count} 字）"),
        };
        let notice = match (sensitive, auto_sync) {
            (true, true) => "已同步验证码到本机剪贴板".to_owned(),
            (true, false) => "已拉取验证码到本机剪贴板".to_owned(),
            (false, true) => format!("已自动同步剪贴板（{char_count} 字）"),
            (false, false) => format!("已拉取剪贴板到本机（{char_count} 字）"),
        };
        MobileSidebandEvent::Notice {
            level: "ok".to_owned(),
            message: notice,
        }
    }

    /// Applies an event emitted by [`unbezel_runtime::mobile_space::MobileSpace`].
    /// Returns `(snapshot_changed, sideband_events)`.
    #[allow(clippy::too_many_lines)]
    pub fn apply_runtime_event(&mut self, event: &Value) -> (bool, Vec<MobileSidebandEvent>) {
        let mut sidebands = Vec::new();
        if event.get("type").and_then(Value::as_str) != Some("personal") {
            return (false, sidebands);
        }
        let kind = event.get("event").and_then(Value::as_str).unwrap_or("");
        match kind {
            "listener" => {
                if let Some(port) = event
                    .get("port")
                    .and_then(Value::as_u64)
                    .and_then(|p| u16::try_from(p).ok())
                    .filter(|&p| p > 0)
                {
                    sidebands.push(MobileSidebandEvent::Listener { port });
                    sidebands.push(MobileSidebandEvent::Log {
                        level: "info".to_owned(),
                        message: format!("局域网监听已恢复，端口 {port}"),
                    });
                }
                (false, sidebands)
            }
            "check_update" => {
                sidebands.push(MobileSidebandEvent::CheckUpdate);
                (false, sidebands)
            }
            "roster" => {
                self.apply_roster(event, &mut sidebands);
                (true, sidebands)
            }
            "table" => {
                let changed = event
                    .get("payload")
                    .is_some_and(|payload| self.apply_table_event(payload, &mut sidebands));
                (changed, sidebands)
            }
            "offer" => {
                let Some(route) = event.get("route").and_then(Value::as_str) else {
                    return (false, sidebands);
                };
                let Some(token) = event.get("token").and_then(Value::as_u64) else {
                    return (false, sidebands);
                };
                if !self.online_routes().contains(route) {
                    return (false, sidebands);
                }
                let source = event
                    .get("source")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                let summary = event
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or("文件")
                    .to_owned();
                let total_bytes = event.get("bytes").and_then(Value::as_u64).unwrap_or(0);
                let file_count = event
                    .get("count")
                    .and_then(Value::as_u64)
                    .unwrap_or(1)
                    .max(1) as usize;
                self.offer_routes.insert(token, route.to_owned());
                self.parked_items.retain(|item| item.payload_id != token);
                self.parked_items.insert(
                    0,
                    ParkedShelfState {
                        payload_id: token,
                        source: source.clone(),
                        summary: summary.clone(),
                        total_bytes,
                        file_count,
                        received_count: 0,
                        landed_paths: HashSet::new(),
                        receiving: false,
                        expired: false,
                        error: None,
                        take_attempt: 0,
                        progress_seq: 0,
                    },
                );
                if self.parked_items.len() > 10 {
                    self.parked_items.truncate(10);
                }
                sidebands.push(MobileSidebandEvent::Notice {
                    level: "info".to_owned(),
                    message: format!("收到来自 {source} 的文件「{summary}」，请点击接收"),
                });
                (true, sidebands)
            }
            "file" => {
                let token = event.get("token").and_then(Value::as_u64);
                let name = event
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or("file")
                    .to_owned();
                let saved_path = event
                    .get("path")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                let bytes = event.get("bytes").and_then(Value::as_u64).unwrap_or(0);
                let hash = event
                    .get("hash")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();

                let remaining_opt = event.get("remaining").and_then(Value::as_u64);
                let mut complete = true;
                if let Some(pid) = token
                    && let Some(idx) = self.parked_items.iter().position(|p| p.payload_id == pid)
                {
                    let item = &mut self.parked_items[idx];
                    item.landed_paths.insert(name.clone());
                    item.progress_seq = item.progress_seq.wrapping_add(1);
                    let distinct_count = item.landed_paths.len();
                    let is_done = remaining_opt
                        .map_or(distinct_count >= item.file_count.max(1), |rem| rem == 0);
                    if is_done {
                        self.parked_items.remove(idx);
                        self.offer_routes.remove(&pid);
                        complete = true;
                    } else {
                        item.received_count = distinct_count;
                        item.error = None;
                        complete = false;
                    }
                } else if let Some(pid) = token {
                    self.offer_routes.remove(&pid);
                }

                self.push_received_file(ReceivedFileUi {
                    name: name.clone(),
                    saved_path: saved_path.clone(),
                    bytes,
                    size_text: format_byte_size(bytes),
                    blake3: hash.clone(),
                    time_text: String::new(),
                });
                sidebands.push(MobileSidebandEvent::FileLanded {
                    payload_id: token,
                    complete,
                    name: name.clone(),
                    saved_path: saved_path.clone(),
                    bytes,
                    blake3: hash,
                });
                sidebands.push(MobileSidebandEvent::Log {
                    level: "ok".to_owned(),
                    message: format!("文件已保存: {saved_path} ({bytes} B)"),
                });
                sidebands.push(MobileSidebandEvent::Notice {
                    level: "ok".to_owned(),
                    message: format!("已接收「{name}」，点击列表项即可打开"),
                });
                (true, sidebands)
            }
            "shelf_progress" => {
                if let Some(pid) = event.get("token").and_then(Value::as_u64)
                    && let Some(item) = self
                        .parked_items
                        .iter_mut()
                        .find(|p| p.payload_id == pid && p.receiving)
                {
                    item.progress_seq = item.progress_seq.wrapping_add(1);
                }
                (false, sidebands)
            }
            "bulk_failed" => {
                let token = event.get("token").and_then(Value::as_u64);
                let msg = event
                    .get("message")
                    .and_then(Value::as_str)
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or("文件传输中断，请点击重试")
                    .to_owned();
                let mut changed = false;
                if let Some(pid) = token
                    && let Some(item) = self
                        .parked_items
                        .iter_mut()
                        .find(|p| p.payload_id == pid && p.receiving)
                {
                    item.receiving = false;
                    item.error = Some(msg.clone());
                    changed = true;
                }
                if changed {
                    sidebands.push(MobileSidebandEvent::Notice {
                        level: "error".to_owned(),
                        message: msg,
                    });
                }
                (changed, sidebands)
            }
            "screen" => {
                let route = event.get("route").and_then(Value::as_str);
                let req_id = event.get("request_id").and_then(Value::as_u64);
                if route != self.view_target.as_deref() || req_id != Some(self.screen_request) {
                    return (false, sidebands);
                }
                let ok = event.get("ok").and_then(Value::as_bool).unwrap_or(false);
                if ok
                    && let Some(route_str) = route
                    && let Some(png_base64) = event
                        .get("png_base64")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                {
                    let lw = event
                        .get("logical_width")
                        .and_then(Value::as_f64)
                        .unwrap_or(0.0) as f32;
                    let lh = event
                        .get("logical_height")
                        .and_then(Value::as_f64)
                        .unwrap_or(0.0) as f32;
                    let next_seq = self.remote_frame_seq.wrapping_add(1).max(1);
                    self.remote_frame_seq = next_seq;
                    self.pending_remote_frame = Some(PendingRemoteFrame {
                        route: route_str.to_owned(),
                        request_id: self.screen_request,
                        frame_seq: next_seq,
                        logical_width: lw,
                        logical_height: lh,
                    });
                    // Keep interactive/dimensions gated until the host confirms PNG decode.
                    self.remote_error = None;
                    sidebands.push(MobileSidebandEvent::RemoteFrame {
                        route: route_str.to_owned(),
                        request_id: self.screen_request,
                        frame_seq: next_seq,
                        png_base64: png_base64.to_owned(),
                        logical_width: lw,
                        logical_height: lh,
                    });
                } else {
                    self.remote_loading = false;
                    self.remote_has_frame = false;
                    self.remote_confirmed_frame_seq = 0;
                    self.pending_remote_frame = None;
                    self.remote_error = Some(
                        event
                            .get("error")
                            .and_then(Value::as_str)
                            .filter(|s| !s.is_empty())
                            .unwrap_or("对端未开启允许远端截屏或获取失败")
                            .to_owned(),
                    );
                    sidebands.push(MobileSidebandEvent::ClearRemoteFrame);
                }
                (true, sidebands)
            }
            "input" => {
                let route = event.get("route").and_then(Value::as_str);
                if route != self.view_target.as_deref() {
                    return (false, sidebands);
                }
                let ok = event.get("ok").and_then(Value::as_bool).unwrap_or(false);
                if !ok
                    && let Some(err) = event
                        .get("error")
                        .and_then(Value::as_str)
                        .filter(|s| !s.trim().is_empty())
                {
                    self.remote_error = Some(err.to_owned());
                    sidebands.push(MobileSidebandEvent::Log {
                        level: "warn".to_owned(),
                        message: format!("远端操控被拒绝或失败: {err}"),
                    });
                    return (true, sidebands);
                }
                (false, sidebands)
            }
            "sent" => {
                let ok = event.get("ok").and_then(Value::as_bool).unwrap_or(false);
                let msg = if ok {
                    "文件已发出，等待对方接收".to_owned()
                } else {
                    event
                        .get("message")
                        .and_then(Value::as_str)
                        .unwrap_or("发送失败")
                        .to_owned()
                };
                self.personal_message.clone_from(&msg);
                sidebands.push(MobileSidebandEvent::Notice {
                    level: if ok { "ok" } else { "error" }.to_owned(),
                    message: msg,
                });
                (true, sidebands)
            }
            "clipboard_inline" => {
                let src = event
                    .get("source")
                    .and_then(Value::as_str)
                    .unwrap_or("设备");
                let sensitive = event
                    .get("sensitive")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let len = event.get("len").and_then(Value::as_u64).unwrap_or(0);
                let label = event
                    .get("label")
                    .and_then(Value::as_str)
                    .map_or("", str::trim);
                let origin = if label.is_empty() {
                    src.to_owned()
                } else {
                    format!("{src} · {label}")
                };
                let msg = if sensitive {
                    format!("已自动复制来自 {origin} 的验证码（{len} 位）")
                } else {
                    format!("已自动同步来自 {origin} 的剪贴板（{len} 字）")
                };
                sidebands.push(MobileSidebandEvent::Log {
                    level: "ok".to_owned(),
                    message: msg,
                });
                (false, sidebands)
            }
            "stream_connecting" => {
                let fp = event
                    .get("fingerprint")
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                let route = event
                    .get("route")
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                let waking = event
                    .get("waking")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                if let Some(r) = route {
                    self.view_target = Some(r);
                }
                if let Some(f) = fp {
                    self.view_target_fingerprint = Some(f);
                }
                self.clear_remote_frame_only();
                self.remote_error = None;
                self.stream.connecting = true;
                self.stream.waking = waking;
                self.remote_loading = true;
                sidebands.push(MobileSidebandEvent::ClearRemoteFrame);
                (true, sidebands)
            }
            "stream_started" => {
                let route = event
                    .get("route")
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                let fp = event
                    .get("fingerprint")
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                if let Some(r) = route {
                    self.view_target = Some(r);
                }
                if let Some(f) = fp {
                    self.view_target_fingerprint = Some(f);
                }
                self.stream.active = true;
                self.stream.session_id =
                    event.get("session_id").and_then(Value::as_u64).unwrap_or(0);
                self.stream.width = event.get("width").and_then(Value::as_u64).unwrap_or(0) as u32;
                self.stream.height =
                    event.get("height").and_then(Value::as_u64).unwrap_or(0) as u32;
                if let Some(mode) = event.get("mode").and_then(Value::as_str) {
                    normalize_stream_mode_label(mode).clone_into(&mut self.stream.mode);
                }
                self.stream.audio_supported = event
                    .get("audio_supported")
                    .and_then(Value::as_bool)
                    .unwrap_or(self.stream.audio_supported);
                self.stream.audio_muted = if self.stream.audio_supported {
                    event
                        .get("audio_muted")
                        .and_then(Value::as_bool)
                        .unwrap_or(self.stream.audio_muted)
                } else {
                    true
                };
                if !self.stream.audio_supported {
                    self.stream.audio_active = false;
                }
                self.stream.display_index = event
                    .get("display_index")
                    .and_then(Value::as_u64)
                    .unwrap_or(0) as u32;
                self.remote_error = None;
                (true, sidebands)
            }
            "stream_frame_meta" => {
                let route = event.get("route").and_then(Value::as_str);
                if self.view_target.is_some() && route != self.view_target.as_deref() {
                    return (false, sidebands);
                }
                if self.view_target.is_none()
                    && let Some(r) = route
                {
                    self.view_target = Some(r.to_owned());
                }
                self.stream.active = true;
                self.stream.connecting = false;
                self.stream.waking = false;
                self.stream.session_id = event
                    .get("session_id")
                    .and_then(Value::as_u64)
                    .unwrap_or(self.stream.session_id);
                self.stream.width = event.get("width").and_then(Value::as_u64).unwrap_or(0) as u32;
                self.stream.height =
                    event.get("height").and_then(Value::as_u64).unwrap_or(0) as u32;
                self.stream.display_index = event
                    .get("display_index")
                    .and_then(Value::as_u64)
                    .unwrap_or(0) as u32;
                self.remote_logical_width = event
                    .get("logical_width")
                    .and_then(Value::as_f64)
                    .unwrap_or(self.stream.width as f64)
                    as f32;
                self.remote_logical_height = event
                    .get("logical_height")
                    .and_then(Value::as_f64)
                    .unwrap_or(self.stream.height as f64)
                    as f32;
                let next_seq = self.remote_frame_seq.wrapping_add(1).max(1);
                self.remote_frame_seq = next_seq;
                self.remote_confirmed_frame_seq = next_seq;
                self.remote_has_frame = true;
                self.remote_loading = false;
                self.remote_error = None;
                (true, sidebands)
            }
            "stream_telemetry" => {
                let route = event.get("route").and_then(Value::as_str);
                if route != self.view_target.as_deref() {
                    return (false, sidebands);
                }
                self.stream.fps = event.get("fps").and_then(Value::as_f64).unwrap_or(0.0) as f32;
                self.stream.rtt_ms =
                    event.get("rtt_ms").and_then(Value::as_f64).unwrap_or(0.0) as f32;
                self.stream.bitrate_kbps = event
                    .get("bitrate_kbps")
                    .and_then(Value::as_u64)
                    .unwrap_or(0) as u32;
                if let Some(t) = event.get("transport").and_then(Value::as_str) {
                    t.clone_into(&mut self.stream.transport);
                }
                if let Some(c) = event.get("codec").and_then(Value::as_str) {
                    c.clone_into(&mut self.stream.codec);
                }
                self.stream.audio_supported = event
                    .get("audio_supported")
                    .and_then(Value::as_bool)
                    .unwrap_or(self.stream.audio_supported);
                self.stream.audio_active = self.stream.audio_supported
                    && event
                        .get("audio_active")
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                self.stream.audio_muted = if self.stream.audio_supported {
                    event
                        .get("audio_muted")
                        .and_then(Value::as_bool)
                        .unwrap_or(self.stream.audio_muted)
                } else {
                    true
                };
                (true, sidebands)
            }
            "stream_stopped" => {
                let is_error = event
                    .get("is_error")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let fallback_png = event
                    .get("fallback_png")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let reason = event
                    .get("reason")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                let pointer_mode = self.stream.pointer_mode.clone();
                let audio_supported = self.stream.audio_supported;
                self.stream = RemoteStreamUiSnapshot {
                    audio_supported,
                    pointer_mode,
                    ..RemoteStreamUiSnapshot::default()
                };
                self.remote_loading = false;
                if is_error && !reason.is_empty() && !fallback_png {
                    self.remote_error = Some(reason);
                }
                (true, sidebands)
            }
            "wake_result" => {
                let route = event.get("route").and_then(Value::as_str);
                let fp = event.get("fingerprint").and_then(Value::as_str);
                let matches_viewer = (route.is_some() && route == self.view_target.as_deref())
                    || (fp.is_some()
                        && self
                            .view_target_fingerprint
                            .as_deref()
                            .is_some_and(|v| fp.is_some_and(|f| v.eq_ignore_ascii_case(f))))
                    || self.stream.waking;
                let ok = event.get("ok").and_then(Value::as_bool).unwrap_or(false);
                if let Some(locked) = event.get("screen_locked").and_then(Value::as_bool)
                    && let Some(member) = self.members.iter_mut().find(|m| {
                        (route.is_some() && m.route.as_deref() == route)
                            || fp.is_some_and(|f| m.fingerprint.eq_ignore_ascii_case(f))
                    })
                {
                    member.screen_locked = locked;
                    if ok {
                        member.screen_off = false;
                    }
                }
                let open_stream = event
                    .get("open_stream")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                if matches_viewer {
                    self.stream.waking = false;
                    self.stream.connecting = false;
                    self.remote_loading = false;
                }
                if !ok {
                    let msg = event
                        .get("message")
                        .and_then(Value::as_str)
                        .filter(|s| !s.trim().is_empty())
                        .unwrap_or("未能唤醒屏幕，请在设备端亮屏后重试")
                        .to_owned();
                    if matches_viewer {
                        self.remote_error = Some(msg.clone());
                    }
                    sidebands.push(MobileSidebandEvent::Notice {
                        level: "warn".to_owned(),
                        message: msg,
                    });
                } else if !open_stream {
                    sidebands.push(MobileSidebandEvent::Notice {
                        level: "ok".to_owned(),
                        message: "已唤醒远端屏幕".to_owned(),
                    });
                }
                (matches_viewer, sidebands)
            }
            "display_profile" => {
                let ok = event.get("ok").and_then(Value::as_bool).unwrap_or(false);
                let restored = event
                    .get("restored")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                self.stream.adaptive_resolution = ok && !restored;
                if !ok
                    && let Some(msg) = event
                        .get("message")
                        .and_then(Value::as_str)
                        .filter(|s| !s.trim().is_empty())
                {
                    sidebands.push(MobileSidebandEvent::Notice {
                        level: "warn".to_owned(),
                        message: msg.to_owned(),
                    });
                }
                (true, sidebands)
            }
            "relay_probe" => {
                self.relay.probing = false;
                if let Some(rep) = event.get("report") {
                    let probe = parse_relay_probe(rep);
                    let notice = if probe.tls_ok && probe.auth_ok && probe.udp_ok {
                        let tls = probe
                            .tls_rtt_ms
                            .map_or_else(String::new, |v| format!("TLS {v:.0}ms"));
                        let udp = probe
                            .udp_rtt_ms
                            .map_or_else(String::new, |v| format!(" · UDP {v:.0}ms"));
                        MobileSidebandEvent::Notice {
                            level: "ok".to_owned(),
                            message: format!("中继连通性探测通过（{tls}{udp}）"),
                        }
                    } else {
                        MobileSidebandEvent::Notice {
                            level: "warn".to_owned(),
                            message: probe
                                .error
                                .clone()
                                .unwrap_or_else(|| "中继连通性探测未通过".to_owned()),
                        }
                    };
                    self.relay.last_probe = Some(probe);
                    sidebands.push(notice);
                }
                (true, sidebands)
            }
            "relay_uri" => {
                if let Some(uri) = event
                    .get("uri")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    sidebands.push(MobileSidebandEvent::RelayUriExported {
                        uri: uri.to_owned(),
                    });
                }
                (false, sidebands)
            }
            "control_busy" => {
                let holder = event
                    .get("holder_label")
                    .and_then(Value::as_str)
                    .filter(|s| !s.trim().is_empty())
                    .or_else(|| event.get("holder").and_then(Value::as_str))
                    .map(str::to_owned);
                let evicted_by_host = event
                    .get("evicted_by_host")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                self.control_holder_label.clone_from(&holder);
                let message = if evicted_by_host {
                    "远端桌面已接管控制权".to_owned()
                } else if let Some(label) = holder {
                    format!("控制权正由 {label} 持有")
                } else {
                    "远端控制权已被其他设备接管".to_owned()
                };
                sidebands.push(MobileSidebandEvent::Notice {
                    level: "info".to_owned(),
                    message,
                });
                (true, sidebands)
            }
            "control_lease_changed" => {
                let next_holder = if event.get("holder").is_some_and(Value::is_null) {
                    None
                } else {
                    event
                        .get("holder_label")
                        .and_then(Value::as_str)
                        .filter(|s| !s.trim().is_empty())
                        .or_else(|| {
                            event
                                .get("holder")
                                .and_then(Value::as_str)
                                .filter(|s| !s.trim().is_empty())
                        })
                        .map(str::to_owned)
                };
                let changed = self.control_holder_label != next_holder;
                self.control_holder_label = next_holder;
                (changed, sidebands)
            }
            "privacy_curtain" => {
                let route = event.get("route").and_then(Value::as_str);
                let device_id = event.get("device_id").and_then(Value::as_str);
                let state = event.get("state");
                if let Some(st) = state {
                    let active = st
                        .get("curtain_active")
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    let lock_armed = st
                        .get("lock_on_disconnect_armed")
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    let supported = st
                        .get("supported")
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    let dismissed = st
                        .get("locally_dismissed")
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    if let Some(member) = self.members.iter_mut().find(|m| {
                        (route.is_some() && m.route.as_deref() == route)
                            || (device_id.is_some() && m.peer_id.as_deref() == device_id)
                    }) {
                        member.privacy_curtain_active = active;
                        member.privacy_mask_display = active;
                        member.privacy_lock_on_disconnect = lock_armed;
                        member.privacy_curtain_supported = supported;
                    }
                    if route.is_none() || route == self.view_target.as_deref() {
                        self.privacy_mask_display_override = None;
                        self.privacy_lock_on_disconnect_override = None;
                    }
                    if dismissed {
                        sidebands.push(MobileSidebandEvent::Notice {
                            level: "info".to_owned(),
                            message: "远端用户已在物理屏幕解除隐私黑屏".to_owned(),
                        });
                    } else if let Some(err) = st
                        .get("error")
                        .and_then(Value::as_str)
                        .filter(|s| !s.trim().is_empty())
                    {
                        sidebands.push(MobileSidebandEvent::Notice {
                            level: "warn".to_owned(),
                            message: err.to_owned(),
                        });
                    }
                    return (true, sidebands);
                }
                (false, sidebands)
            }
            "input_feedback" => {
                let route = event.get("route").and_then(Value::as_str);
                let msg = event
                    .get("message")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned);
                let matches_viewer = route.is_none() || route == self.view_target.as_deref();
                if matches_viewer {
                    self.input_feedback.clone_from(&msg);
                }
                if let Some(message) = msg {
                    sidebands.push(MobileSidebandEvent::Notice {
                        level: "warn".to_owned(),
                        message,
                    });
                }
                (matches_viewer, sidebands)
            }
            "wol_result" => {
                let ok = event.get("ok").and_then(Value::as_bool).unwrap_or(false);
                let msg = event
                    .get("message")
                    .and_then(Value::as_str)
                    .filter(|s| !s.trim().is_empty())
                    .map_or_else(
                        || {
                            if ok {
                                "已发送网络唤醒（Wake-on-LAN）指令".to_owned()
                            } else {
                                "网络唤醒发送失败，请检查设备网卡设置".to_owned()
                            }
                        },
                        str::to_owned,
                    );
                sidebands.push(MobileSidebandEvent::Notice {
                    level: if ok { "ok" } else { "warn" }.to_owned(),
                    message: msg,
                });
                (false, sidebands)
            }
            "away_desktop_notification" => {
                if self.away_desktop_notifications_enabled {
                    let source_name = event
                        .get("source_name")
                        .and_then(Value::as_str)
                        .map_or_else(|| "桌面设备".to_owned(), peer_title);
                    let app_name = event
                        .get("app_name")
                        .and_then(Value::as_str)
                        .filter(|s| !s.trim().is_empty())
                        .unwrap_or("新提醒");
                    sidebands.push(MobileSidebandEvent::Notice {
                        level: "info".to_owned(),
                        message: format!("{source_name} · {app_name}"),
                    });
                }
                (false, sidebands)
            }
            "error" => {
                let msg = event
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("设备操作失败")
                    .to_owned();
                if let Some(pid) = event.get("token").and_then(Value::as_u64)
                    && let Some(item) = self.parked_items.iter_mut().find(|p| p.payload_id == pid)
                {
                    item.receiving = false;
                    item.error = Some(msg.clone());
                } else {
                    self.personal_message.clone_from(&msg);
                }
                sidebands.push(MobileSidebandEvent::Log {
                    level: "warn".to_owned(),
                    message: msg.clone(),
                });
                sidebands.push(MobileSidebandEvent::Notice {
                    level: "error".to_owned(),
                    message: msg,
                });
                (true, sidebands)
            }
            // Includes inbound `device_notification` / `device_notification_dismiss`: mobile
            // intentionally ignores desktop app alerts by default so they do not double-buzz
            // the phone, without logging or persisting payloads.
            _ => (false, sidebands),
        }
    }

    #[allow(clippy::too_many_lines)]
    fn apply_roster(&mut self, obj: &Value, sidebands: &mut Vec<MobileSidebandEvent>) {
        let prev_connected = self.is_connected();
        let prev_members_key: Vec<(String, bool, Option<String>)> = self
            .members
            .iter()
            .map(|m| (m.fingerprint.clone(), m.paused, m.route.clone()))
            .collect();

        let members = obj
            .get("members")
            .and_then(Value::as_array)
            .map_or_default(|list| {
                list.iter()
                    .filter_map(|entry| {
                        Some(RosterMemberState {
                            fingerprint: entry.get("fingerprint")?.as_str()?.to_owned(),
                            name: entry.get("name")?.as_str()?.to_owned(),
                            platform: entry
                                .get("platform")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .to_owned(),
                            code: entry
                                .get("code")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .to_owned(),
                            paused: entry
                                .get("paused")
                                .and_then(Value::as_bool)
                                .unwrap_or(false),
                            input: entry.get("input").and_then(Value::as_bool).unwrap_or(false),
                            route: entry
                                .get("route")
                                .and_then(Value::as_str)
                                .map(str::to_owned),
                            route_token: entry
                                .get("route_token")
                                .and_then(Value::as_u64)
                                .unwrap_or(0),
                            peer_id: entry.get("id").and_then(Value::as_str).map(str::to_owned),
                            connection_path: entry
                                .get("connection_path")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .to_owned(),
                            rtt_ms: entry.get("rtt_ms").and_then(Value::as_f64),
                            wan_reachable: entry
                                .get("wan_reachable")
                                .and_then(Value::as_bool)
                                .unwrap_or(false),
                            wan_connecting: entry
                                .get("wan_connecting")
                                .and_then(Value::as_bool)
                                .unwrap_or(false),
                            wan_error: entry
                                .get("wan_error")
                                .and_then(Value::as_str)
                                .map(str::to_owned),
                            screen_off: entry
                                .get("screen_off")
                                .and_then(Value::as_bool)
                                .unwrap_or(false),
                            screen_locked: entry
                                .get("screen_locked")
                                .and_then(Value::as_bool)
                                .unwrap_or(false),
                            monitor_count: entry
                                .get("monitor_count")
                                .and_then(Value::as_u64)
                                .unwrap_or(1)
                                .max(1) as usize,
                            displays: entry
                                .get("displays")
                                .and_then(Value::as_array)
                                .map_or_default(|arr| {
                                    arr.iter()
                                        .filter_map(|d| {
                                            serde_json::from_value::<RemoteDisplayUi>(d.clone())
                                                .ok()
                                        })
                                        .collect()
                                }),
                            privacy_curtain_active: entry
                                .get("privacy_curtain")
                                .and_then(|pc| pc.get("curtain_active"))
                                .and_then(Value::as_bool)
                                .unwrap_or(false),
                            privacy_mask_display: entry
                                .get("privacy_curtain")
                                .and_then(|pc| pc.get("curtain_active"))
                                .and_then(Value::as_bool)
                                .unwrap_or(false),
                            privacy_lock_on_disconnect: entry
                                .get("privacy_curtain")
                                .and_then(|pc| pc.get("lock_on_disconnect_armed"))
                                .and_then(Value::as_bool)
                                .unwrap_or(false),
                            privacy_curtain_supported: entry
                                .get("privacy_curtain")
                                .and_then(|pc| pc.get("supported"))
                                .and_then(Value::as_bool)
                                .unwrap_or(false),
                            wol_supported: entry
                                .get("wol_mac_addrs")
                                .and_then(Value::as_array)
                                .is_some_and(|arr| !arr.is_empty()),
                            streaming: entry
                                .get("streaming")
                                .and_then(Value::as_bool)
                                .unwrap_or(false),
                        })
                    })
                    .collect::<Vec<_>>()
            });

        let next_members_key: Vec<(String, bool, Option<String>)> = members
            .iter()
            .map(|m| (m.fingerprint.clone(), m.paused, m.route.clone()))
            .collect();
        if prev_members_key != next_members_key {
            self.personal_message.clear();
        }

        self.members = members;
        self.joined = obj.get("joined").and_then(Value::as_bool).unwrap_or(false);
        self.blocked = obj.get("blocked").and_then(Value::as_bool).unwrap_or(false);
        self.pairing = obj.get("pairing").and_then(Value::as_bool).unwrap_or(false);
        self.remaining = obj.get("remaining").and_then(Value::as_u64).unwrap_or(0) as usize;
        self.pending = obj.get("pending").and_then(|p| {
            Some(PendingInvitationUi {
                token: p.get("token")?.as_u64()?,
                name: p.get("name")?.as_str()?.to_owned(),
                code: p.get("code")?.as_str()?.to_owned(),
            })
        });
        self.updates = obj.get("updates").and_then(|u| {
            if u.is_null() {
                return None;
            }
            let summary = u.get("summary")?.as_str()?.to_owned();
            let details = u.get("details")?.as_str()?.to_owned();
            let targets: Vec<UpdateTargetUi> = u
                .get("targets")
                .and_then(|t| serde_json::from_value(t.clone()).ok())
                .unwrap_or_default();
            let found = u.get("found").and_then(Value::as_u64).unwrap_or(0) as usize;
            let ready = u.get("ready").and_then(Value::as_u64).unwrap_or(0) as usize;
            Some(UpdatePlanUi {
                summary,
                details,
                targets,
                found,
                ready,
            })
        });

        if let Some(view_only) = obj.get("view_only").and_then(Value::as_bool) {
            self.user_view_only = view_only;
        }
        if let Some(away_notify) = obj
            .get("away_desktop_notifications")
            .and_then(Value::as_bool)
        {
            self.away_desktop_notifications_enabled = away_notify;
        }
        if let Some(relay_val) = obj.get("relay") {
            self.apply_relay_value(relay_val);
        }
        if let Some(arr) = obj.get("relay_discovered").and_then(Value::as_array) {
            self.relay_discovered_peers = arr
                .iter()
                .filter_map(|entry| {
                    let fp = entry
                        .get("fingerprint")?
                        .as_str()?
                        .trim()
                        .to_ascii_lowercase();
                    let short_code = entry.get("short_code")?.as_str()?.trim().to_owned();
                    if fp.len() != 64
                        || !fp.bytes().all(|b| b.is_ascii_hexdigit())
                        || short_code.is_empty()
                    {
                        return None;
                    }
                    let id = entry
                        .get("device_id")
                        .and_then(Value::as_str)
                        .filter(|s| !s.trim().is_empty())
                        .unwrap_or(&short_code)
                        .trim()
                        .to_owned();
                    let name = entry
                        .get("name")
                        .and_then(Value::as_str)
                        .filter(|s| !s.trim().is_empty())
                        .unwrap_or(&id)
                        .trim()
                        .to_owned();
                    let platform = entry
                        .get("platform")
                        .and_then(Value::as_str)
                        .unwrap_or("unknown")
                        .trim()
                        .to_owned();
                    let supports_tables = entry
                        .get("supports_tables")
                        .and_then(Value::as_bool)
                        .unwrap_or(true);
                    Some(RelayDiscoveredPeerState {
                        fingerprint: fp,
                        short_code,
                        id,
                        name,
                        platform,
                        supports_tables,
                    })
                })
                .collect();
        }

        let active: HashSet<String> = self
            .members
            .iter()
            .filter_map(|m| m.route.clone())
            .collect();

        if self
            .file_target
            .as_ref()
            .is_some_and(|r| !active.contains(r))
        {
            self.file_target = None;
        }
        if self.view_target.is_none()
            && let Some(ref target_fp) = self.view_target_fingerprint
            && let Some(online_route) = self
                .members
                .iter()
                .find(|m| m.fingerprint.eq_ignore_ascii_case(target_fp))
                .and_then(|m| m.route.clone())
        {
            self.view_target = Some(online_route);
        }
        if self
            .view_target
            .as_ref()
            .is_some_and(|r| !active.contains(r))
        {
            let still_connecting_wan = self.stream.connecting
                && self.view_target_fingerprint.as_deref().is_some_and(|fp| {
                    self.members.iter().any(|m| {
                        !m.paused
                            && m.fingerprint.eq_ignore_ascii_case(fp)
                            && (m.wan_reachable || m.wan_connecting)
                    })
                });
            self.view_target = None;
            if still_connecting_wan {
                self.clear_remote_frame_only();
            } else {
                self.view_target_fingerprint = None;
                self.clear_remote_preview();
            }
            sidebands.push(MobileSidebandEvent::ClearRemoteFrame);
        }

        let dropped_offers: HashSet<u64> = self
            .offer_routes
            .iter()
            .filter(|(_, route)| !active.contains(*route))
            .map(|(token, _)| *token)
            .collect();
        if !dropped_offers.is_empty() {
            self.offer_routes
                .retain(|token, _| !dropped_offers.contains(token));
            self.parked_items
                .retain(|item| !dropped_offers.contains(&item.payload_id));
        }

        let now_connected = self.is_connected();
        let token = obj
            .get("clipboard")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let auto_sync = obj
            .get("clipboard_auto")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let materialized = obj
            .get("clipboard_materialized")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let has_plain_text = match obj.get("clipboard_mimes").and_then(Value::as_array) {
            None => token.is_some(),
            Some(mimes) => mimes.iter().any(|m| m.as_str() == Some("text/plain")),
        };
        let can_pull_text = token.is_some() && has_plain_text;

        let status_changed = prev_connected != now_connected
            || self.clipboard_token != token
            || self.clipboard_auto != auto_sync
            || self.clipboard_materialized != materialized
            || self.clipboard_can_pull_text != can_pull_text;
        if status_changed {
            self.clipboard_status = if !now_connected {
                "等待设备上线".to_owned()
            } else if token.is_none() {
                "已连接，自动同步在线个人设备剪贴板".to_owned()
            } else if materialized && auto_sync {
                "已自动同步到本机剪贴板".to_owned()
            } else if materialized {
                "已复制到本机剪贴板".to_owned()
            } else if auto_sync {
                "已收到新剪贴板，正自动同步到本机".to_owned()
            } else if can_pull_text {
                "远端文本较大，可手动拉取到本机".to_owned()
            } else {
                "远端复制了非文本内容（暂不支持自动同步到手机）".to_owned()
            };
        }

        self.clipboard_token = token;
        self.clipboard_auto = auto_sync;
        self.clipboard_materialized = materialized;
        self.clipboard_can_pull_text = can_pull_text;
    }

    #[allow(clippy::too_many_lines)]
    fn apply_table_event(
        &mut self,
        data: &Value,
        sidebands: &mut Vec<MobileSidebandEvent>,
    ) -> bool {
        let kind = data.get("event").and_then(Value::as_str).unwrap_or("");
        match kind {
            "staged" => {
                if let Some(path) = data.get("path").and_then(Value::as_str) {
                    sidebands.push(MobileSidebandEvent::StagedCleanup {
                        path: path.to_owned(),
                    });
                }
                false
            }
            "posted" => {
                let id = data.get("request_id").and_then(Value::as_str);
                let before = self.table_uploads.len();
                self.table_uploads.retain(|u| Some(u.id.as_str()) != id);
                self.table_uploads.len() != before
            }
            "invitation" => {
                let Some(token) = data.get("token").and_then(Value::as_str) else {
                    return false;
                };
                let Some(title) = data.get("title").and_then(Value::as_str) else {
                    return false;
                };
                let name = data.get("name").and_then(Value::as_str).unwrap_or("");
                let code = data.get("code").and_then(Value::as_str).unwrap_or("");
                self.table_invitation = Some(TableInvitationUi {
                    token: token.to_owned(),
                    name: peer_title(name),
                    code: code.to_owned(),
                    title: title.to_owned(),
                });
                true
            }
            "dismiss" => {
                let token = data.get("token").and_then(Value::as_str);
                if self.table_invitation.as_ref().map(|i| i.token.as_str()) == token {
                    self.table_invitation = None;
                    return true;
                }
                false
            }
            "created" => {
                if let Some(circle) = data.get("circle").and_then(Value::as_str) {
                    self.switch_table_circle(circle);
                    return true;
                }
                false
            }
            "catalog" => {
                self.table_members = data
                    .get("members")
                    .and_then(Value::as_array)
                    .map_or_default(|list| {
                        list.iter()
                            .filter_map(|row| {
                                let id = row.get("id")?.as_str()?.to_owned();
                                let circle = row.get("circle")?.as_str()?.to_owned();
                                let label = peer_title(row.get("label")?.as_str()?);
                                let mine =
                                    row.get("mine").and_then(Value::as_bool).unwrap_or(false);
                                Some(TablePartyUi {
                                    id,
                                    circle,
                                    display_label: label.clone(),
                                    label,
                                    mine,
                                    can_remove: false,
                                })
                            })
                            .collect()
                    });

                self.table_circles = data
                    .get("circles")
                    .and_then(Value::as_array)
                    .map_or_default(|pairs| {
                        pairs
                            .iter()
                            .filter_map(|pair| {
                                let arr = pair.as_array()?;
                                if arr.len() < 2 {
                                    return None;
                                }
                                Some(TableCircleUi {
                                    id: arr[0].as_str()?.to_owned(),
                                    title: arr[1].as_str()?.to_owned(),
                                    unread: 0,
                                })
                            })
                            .collect()
                    });

                self.table_member_codes.clear();
                if let Some(details) = data.get("details").and_then(Value::as_object) {
                    for (circle_id, info) in details {
                        let codes =
                            info.get("codes")
                                .and_then(Value::as_array)
                                .map_or_default(|arr| {
                                    arr.iter()
                                        .filter_map(|v| v.as_str().map(str::to_ascii_uppercase))
                                        .collect::<HashSet<_>>()
                                });
                        self.table_member_codes.insert(circle_id.clone(), codes);
                    }
                }

                let mut prev_map: HashMap<(String, String), TableCardState> = self
                    .table_cards
                    .drain(..)
                    .map(|c| ((c.key.clone(), c.circle.clone()), c))
                    .collect();

                if let Some(rows) = data.get("cards").and_then(Value::as_array) {
                    for row in rows {
                        let Some(key) = row.get("key").and_then(Value::as_str) else {
                            continue;
                        };
                        let Some(circle) = row.get("circle").and_then(Value::as_str) else {
                            continue;
                        };
                        let mut card = prev_map
                            .remove(&(key.to_owned(), circle.to_owned()))
                            .unwrap_or_else(|| TableCardState {
                                key: key.to_owned(),
                                circle: circle.to_owned(),
                                name: row
                                    .get("name")
                                    .and_then(Value::as_str)
                                    .unwrap_or("文件")
                                    .to_owned(),
                                owner: peer_title(
                                    row.get("owner").and_then(Value::as_str).unwrap_or(""),
                                ),
                                text: row
                                    .get("text")
                                    .and_then(Value::as_str)
                                    .unwrap_or("")
                                    .to_owned(),
                                note: row
                                    .get("note")
                                    .and_then(Value::as_str)
                                    .unwrap_or("")
                                    .to_owned(),
                                size: row.get("size").and_then(Value::as_u64).unwrap_or(0),
                                count: row.get("count").and_then(Value::as_u64).unwrap_or(1)
                                    as usize,
                                mine: row.get("mine").and_then(Value::as_bool).unwrap_or(false),
                                online: true,
                                has_preview: false,
                                preview_emitted: false,
                                slot: None,
                                revision: 0,
                                position: None,
                                fraction: None,
                                rate: 0,
                                failed: false,
                                fresh: false,
                                files: self.ledger.files(key),
                            });
                        // The user may have cleaned up the inbox in the meantime.
                        if !card.files.is_empty() && !all_exist(&card.files) {
                            card.files.clear();
                        }
                        if let Some(online) = row.get("online").and_then(Value::as_bool) {
                            card.online = online;
                            card.mine = row
                                .get("mine")
                                .and_then(Value::as_bool)
                                .unwrap_or(card.mine);
                            card.slot = row.get("slot").and_then(Value::as_u64).map(|s| s as usize);
                            card.revision =
                                row.get("revision").and_then(Value::as_u64).unwrap_or(0);
                            card.position = parse_position(row.get("position"));
                            if !card.preview_emitted
                                && let Some(preview) = row
                                    .get("preview")
                                    .and_then(Value::as_str)
                                    .filter(|s| !s.is_empty())
                            {
                                card.has_preview = true;
                                card.preview_emitted = true;
                                sidebands.push(MobileSidebandEvent::TablePreview {
                                    key: card.key.clone(),
                                    image_base64: preview.to_owned(),
                                });
                            }
                        }
                        self.table_cards.push(card);
                    }
                }
                self.track_arrivals(sidebands);

                if !self
                    .table_circles
                    .iter()
                    .any(|c| c.id == self.table_active_circle)
                {
                    let fallback = self
                        .table_circles
                        .first()
                        .map_or_else(String::new, |c| c.id.clone());
                    self.switch_table_circle(&fallback);
                }
                true
            }
            "message" => {
                data.get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .clone_into(&mut self.table_message);
                self.table_message_circle = data
                    .get("circle")
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                true
            }
            _ => {
                let Some(key) = data.get("key").and_then(Value::as_str) else {
                    return false;
                };
                let Some(card) = self.table_cards.iter_mut().find(|c| c.key == key) else {
                    return false;
                };
                match kind {
                    "layout" => {
                        card.slot = data.get("slot").and_then(Value::as_u64).map(|s| s as usize);
                        card.revision = data.get("revision").and_then(Value::as_u64).unwrap_or(0);
                        card.position = parse_position(data.get("position"));
                        true
                    }
                    "image" => {
                        if let Some(image) = data
                            .get("image")
                            .and_then(Value::as_str)
                            .filter(|s| !s.is_empty())
                        {
                            card.has_preview = true;
                            card.preview_emitted = true;
                            sidebands.push(MobileSidebandEvent::TablePreview {
                                key: card.key.clone(),
                                image_base64: image.to_owned(),
                            });
                            return true;
                        }
                        false
                    }
                    "progress" => {
                        card.failed = false;
                        card.fraction = data.get("fraction").and_then(Value::as_f64);
                        card.rate = data.get("rate").and_then(Value::as_u64).unwrap_or(0);
                        true
                    }
                    "failed" => {
                        card.fraction = None;
                        card.failed = true;
                        let circle = card.circle.clone();
                        data.get("message")
                            .and_then(Value::as_str)
                            .unwrap_or("接收失败，请重试")
                            .clone_into(&mut self.table_message);
                        self.table_message_circle = Some(circle);
                        true
                    }
                    "saved" => {
                        card.fraction = None;
                        card.failed = false;
                        let circle = card.circle.clone();
                        let mine = card.mine;
                        let paths: Vec<String> = data
                            .get("paths")
                            .and_then(Value::as_array)
                            .map_or_default(|arr| {
                                arr.iter()
                                    .filter_map(|v| v.as_str().map(str::to_owned))
                                    .collect()
                            });
                        let fallback_hash = data
                            .get("hash")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_owned();
                        let hashes: Vec<String> =
                            data.get("hashes").and_then(Value::as_array).map_or_else(
                                || vec![fallback_hash.clone(); paths.len()],
                                |arr| {
                                    arr.iter()
                                        .map(|v| {
                                            v.as_str().map_or_else(
                                                || fallback_hash.clone(),
                                                str::to_owned,
                                            )
                                        })
                                        .collect()
                                },
                            );
                        card.files.clone_from(&paths);
                        self.ledger.record_files(key, &paths);
                        self.ledger.save();
                        // Opening your own card only unpacks the local original.
                        if mine {
                            return true;
                        }
                        self.table_message
                            .clone_from(&self.config.table_saved_message);
                        self.table_message_circle = Some(circle);

                        for (idx, path_str) in paths.iter().enumerate() {
                            let path = std::path::Path::new(path_str);
                            let name = path
                                .file_name()
                                .and_then(|n| n.to_str())
                                .unwrap_or("file")
                                .to_owned();
                            let bytes = std::fs::metadata(path).map_or(0, |m| m.len());
                            let hash = hashes.get(idx).cloned().unwrap_or_default();
                            self.push_received_file(ReceivedFileUi {
                                name,
                                saved_path: path_str.clone(),
                                bytes,
                                size_text: format_byte_size(bytes),
                                blake3: hash,
                                time_text: String::new(),
                            });
                        }
                        sidebands.push(MobileSidebandEvent::TableFilesSaved { paths, hashes });
                        true
                    }
                    _ => false,
                }
            }
        }
    }

    fn unread(&self, circle: &str) -> usize {
        self.table_cards
            .iter()
            .filter(|c| c.circle == circle && !c.mine && !self.ledger.is_seen(circle, &c.key))
            .count()
    }

    fn has_table(&self, circle: &str) -> bool {
        self.table_circles.iter().any(|c| c.id == circle)
    }

    /// Compares a fresh catalog with what the user has already seen on this device.
    fn track_arrivals(&mut self, sidebands: &mut Vec<MobileSidebandEvent>) {
        // Everything already on a table when it first appears here counts as read.
        let first_seen: HashSet<String> = self
            .table_circles
            .iter()
            .filter(|c| !self.ledger.knows_table(&c.id))
            .map(|c| c.id.clone())
            .collect();
        for circle in &first_seen {
            self.ledger.add_table(circle);
        }
        let mut arrivals: BTreeMap<String, (usize, BTreeSet<String>)> = BTreeMap::new();
        for card in &mut self.table_cards {
            if card.mine || first_seen.contains(&card.circle) {
                self.ledger.mark_seen(&card.circle, &card.key);
            } else if !card.fresh && !self.ledger.is_seen(&card.circle, &card.key) {
                card.fresh = true;
                let entry = arrivals.entry(card.circle.clone()).or_default();
                entry.0 += 1;
                entry.1.insert(card.owner.clone());
            }
        }
        let tables = self.table_circles.iter().map(|c| c.id.as_str()).collect();
        let cards = self.table_cards.iter().map(|c| c.key.as_str()).collect();
        self.ledger.retain(&tables, &cards);
        self.ledger.save();
        self.table_uploads
            .retain(|u| self.table_circles.iter().any(|c| c.id == u.circle));

        // Unread cards restored from disk at startup were announced before the restart.
        if !std::mem::replace(&mut self.table_loaded, true) {
            return;
        }
        for (circle, (count, owners)) in arrivals {
            let Some(table) = self.table_circles.iter().find(|c| c.id == circle) else {
                continue;
            };
            let who = match owners.len() {
                1 => owners.into_iter().next().unwrap_or_default(),
                n => format!("{n} 台设备"),
            };
            sidebands.push(MobileSidebandEvent::TableArrived {
                title: table.title.clone(),
                circle,
                message: format!("{who} 放了 {count} 项新内容"),
            });
        }
    }

    fn switch_table_circle(&mut self, next_circle: &str) {
        if self.table_active_circle == next_circle {
            return;
        }
        if self.table_message_circle.as_deref() != Some(next_circle) {
            self.table_message.clear();
            self.table_message_circle = None;
        }
        next_circle.clone_into(&mut self.table_active_circle);
    }

    fn push_received_file(&mut self, item: ReceivedFileUi) {
        self.received_files
            .retain(|existing| existing.saved_path != item.saved_path);
        self.received_files.insert(0, item);
        if self.received_files.len() > self.config.max_received_files {
            self.received_files.truncate(self.config.max_received_files);
        }
    }

    /// Validates a [`MobileAction`], mutates presentation state, and produces any runtime request.
    #[allow(clippy::too_many_lines)]
    pub fn prepare_action(&mut self, action: MobileAction) -> ActionOutcome {
        let mut out = ActionOutcome::default();
        match action {
            MobileAction::SetNearbyPeers { peers } => {
                let valid: Vec<DiscoveredPeerInput> = peers
                    .into_iter()
                    .filter(|p| is_valid_nearby_peer(p.supports_tables, &p.fingerprint))
                    .collect();
                let wire: Vec<Value> = valid
                    .iter()
                    .map(|p| json!({ "code": p.fingerprint, "addr": p.addr }))
                    .collect();
                self.discovered_peers = valid;
                out.snapshot_changed = true;
                out.forward_request = Some(json!({ "action": "nearby", "peers": wire }));
            }
            MobileAction::Refresh => {
                out.forward_request = Some(json!({ "action": "refresh" }));
            }
            MobileAction::Wake { background_ms } => {
                out.forward_request =
                    Some(json!({ "action": "wake", "background_ms": background_ms }));
            }
            MobileAction::PairPeer { id, code, addr } => {
                let trimmed_addr = addr.trim();
                let lan_present = !trimmed_addr.is_empty()
                    && self.discovered_peers.iter().any(|p| {
                        p.id == id
                            && p.addr == trimmed_addr
                            && p.fingerprint.eq_ignore_ascii_case(&code)
                    });
                if lan_present {
                    self.personal_message.clear();
                    out.snapshot_changed = true;
                    out.forward_request = Some(json!({
                        "action": "pair",
                        "code": code,
                        "addr": trimmed_addr,
                    }));
                } else if trimmed_addr.is_empty()
                    && let Some(relay_peer) = self
                        .relay_discovered_peers
                        .iter()
                        .find(|p| p.id == id && p.short_code.eq_ignore_ascii_case(&code))
                {
                    self.personal_message.clear();
                    out.snapshot_changed = true;
                    out.forward_request = Some(json!({
                        "action": "pair",
                        "code": code,
                        "relay_fingerprint": relay_peer.fingerprint,
                    }));
                } else {
                    let msg = "附近设备已变化，请重新选择并核对配对码".to_owned();
                    self.personal_message.clone_from(&msg);
                    out.error = Some(msg.clone());
                    out.sidebands.push(MobileSidebandEvent::Notice {
                        level: "warn".to_owned(),
                        message: msg,
                    });
                    out.snapshot_changed = true;
                }
            }
            MobileAction::RespondPair { token, accept } => {
                if accept {
                    self.personal_message.clear();
                    out.snapshot_changed = true;
                }
                out.forward_request = Some(json!({
                    "action": "respond",
                    "token": token,
                    "accept": accept,
                }));
            }
            MobileAction::PauseMember {
                fingerprint,
                paused,
            } => {
                out.forward_request = Some(json!({
                    "action": "pause",
                    "fingerprint": fingerprint,
                    "paused": paused,
                }));
            }
            MobileAction::RemoveMember { fingerprint } => {
                out.forward_request = Some(json!({
                    "action": "remove",
                    "fingerprint": fingerprint,
                }));
            }
            MobileAction::LeaveSpace => {
                out.forward_request = Some(json!({ "action": "leave" }));
            }
            MobileAction::RetrySpace => {
                out.forward_request = Some(json!({ "action": "retry" }));
            }
            MobileAction::ReportUpdate { info } => {
                out.forward_request = Some(json!({ "action": "report_update", "info": info }));
            }
            MobileAction::InstallUpdates { targets } => {
                out.forward_request =
                    Some(json!({ "action": "install_updates", "targets": targets }));
            }
            MobileAction::SelectFileTarget { route } => {
                if let Some(ref r) = route
                    && !self.online_routes().contains(r.as_str())
                {
                    let msg = "设备已离线，请重新选择".to_owned();
                    out.error = Some(msg.clone());
                    out.sidebands.push(MobileSidebandEvent::Notice {
                        level: "warn".to_owned(),
                        message: msg,
                    });
                    return out;
                }
                if self.file_target != route {
                    self.file_target = route;
                    out.snapshot_changed = true;
                }
            }
            MobileAction::SelectViewTarget { route } => {
                if let Some(ref r) = route
                    && !self.online_routes().contains(r.as_str())
                {
                    let msg = "设备已离线，请重新选择".to_owned();
                    out.error = Some(msg.clone());
                    out.sidebands.push(MobileSidebandEvent::Notice {
                        level: "warn".to_owned(),
                        message: msg,
                    });
                    return out;
                }
                if self.view_target != route {
                    self.view_target_fingerprint = route.as_deref().and_then(|r| {
                        self.members
                            .iter()
                            .find(|m| m.route.as_deref() == Some(r))
                            .map(|m| m.fingerprint.clone())
                    });
                    self.view_target = route;
                    self.clear_remote_preview();
                    out.sidebands.push(MobileSidebandEvent::ClearRemoteFrame);
                    out.snapshot_changed = true;
                }
            }
            MobileAction::SendFile {
                expected_target,
                path,
            } => {
                if expected_target.is_empty()
                    || self.file_target.as_deref() != Some(expected_target.as_str())
                {
                    let msg = "接收设备已变更，文件未发送".to_owned();
                    self.personal_message.clone_from(&msg);
                    out.error = Some(msg.clone());
                    out.sidebands.push(MobileSidebandEvent::Notice {
                        level: "error".to_owned(),
                        message: msg,
                    });
                    out.snapshot_changed = true;
                } else {
                    self.personal_message.clear();
                    out.snapshot_changed = true;
                    out.forward_request = Some(json!({
                        "action": "file",
                        "target": expected_target,
                        "path": path,
                    }));
                }
            }
            MobileAction::TakeShelf { payload_id } => {
                let valid = self
                    .parked_items
                    .iter()
                    .find(|p| p.payload_id == payload_id)
                    .is_some_and(|p| !p.expired)
                    && self.offer_routes.contains_key(&payload_id);
                if !valid {
                    let msg = "发送方此前已断开，请让对方重新发送".to_owned();
                    out.error = Some(msg.clone());
                    out.sidebands.push(MobileSidebandEvent::Notice {
                        level: "warn".to_owned(),
                        message: msg,
                    });
                } else if !self.is_connected() {
                    for item in &mut self.parked_items {
                        item.receiving = false;
                        item.expired = true;
                        item.error = Some("发送方已断开，请让对方重新发送".to_owned());
                    }
                    let msg = "发送设备已离线，无法接收文件".to_owned();
                    out.error = Some(msg.clone());
                    out.sidebands.push(MobileSidebandEvent::Notice {
                        level: "error".to_owned(),
                        message: msg,
                    });
                    out.snapshot_changed = true;
                } else {
                    if let Some(item) = self
                        .parked_items
                        .iter_mut()
                        .find(|p| p.payload_id == payload_id)
                    {
                        item.receiving = true;
                        item.error = None;
                        item.take_attempt = item.take_attempt.wrapping_add(1);
                        item.progress_seq = item.progress_seq.wrapping_add(1);
                        out.shelf_watchdog =
                            Some((payload_id, item.take_attempt, item.progress_seq));
                    }
                    out.snapshot_changed = true;
                    out.forward_request = Some(json!({ "action": "take", "token": payload_id }));
                    out.sidebands.push(MobileSidebandEvent::Notice {
                        level: "info".to_owned(),
                        message: "开始接收文件...".to_owned(),
                    });
                }
            }
            MobileAction::DismissShelf { payload_id } => {
                let before = self.parked_items.len();
                self.parked_items.retain(|p| p.payload_id != payload_id);
                self.offer_routes.remove(&payload_id);
                out.snapshot_changed = self.parked_items.len() != before;
            }
            MobileAction::MarkShelfFailed { payload_id, reason } => {
                let mut changed = false;
                for item in &mut self.parked_items {
                    let matches = payload_id.map_or(item.receiving, |pid| item.payload_id == pid);
                    if matches && item.receiving {
                        item.receiving = false;
                        item.error = Some(reason.clone());
                        changed = true;
                    }
                }
                out.snapshot_changed = changed;
            }
            MobileAction::SyncReceivedFiles { files } => {
                let scanned_by_path: HashMap<String, ReceivedFileInput> = files
                    .iter()
                    .cloned()
                    .map(|f| (f.saved_path.clone(), f))
                    .collect();
                let mut seen = HashSet::new();
                let mut merged = Vec::new();
                // Live received files always take precedence so records landing during async
                // startup scanning are never erased and keep their verified BLAKE3 hashes.
                for live in &self.received_files {
                    if !seen.insert(live.saved_path.clone()) {
                        continue;
                    }
                    let mut entry = live.clone();
                    if entry.time_text.is_empty()
                        && let Some(disk) = scanned_by_path.get(&entry.saved_path)
                        && !disk.time_text.is_empty()
                    {
                        entry.time_text.clone_from(&disk.time_text);
                    }
                    merged.push(entry);
                    if merged.len() >= self.config.max_received_files {
                        break;
                    }
                }
                for f in files {
                    if merged.len() >= self.config.max_received_files {
                        break;
                    }
                    if !seen.insert(f.saved_path.clone()) {
                        continue;
                    }
                    merged.push(ReceivedFileUi {
                        size_text: format_byte_size(f.bytes),
                        name: f.name,
                        saved_path: f.saved_path,
                        bytes: f.bytes,
                        blake3: f.blake3,
                        time_text: f.time_text,
                    });
                }
                self.received_files = merged;
                out.snapshot_changed = true;
            }
            MobileAction::PullClipboard => {
                if self.is_connected()
                    && self.clipboard_can_pull_text
                    && let Some(token) = &self.clipboard_token
                {
                    "正在复制…".clone_into(&mut self.clipboard_status);
                    out.snapshot_changed = true;
                    out.forward_request = Some(json!({ "action": "paste", "token": token }));
                }
            }
            MobileAction::ReportClipboardPush { ok, char_count } => {
                if ok {
                    let msg = format!("已共享到在线设备（{char_count} 字）");
                    self.clipboard_status.clone_from(&msg);
                    out.sidebands.push(MobileSidebandEvent::Log {
                        level: "ok".to_owned(),
                        message: format!("已推送本机剪贴板（{char_count} 字）"),
                    });
                    out.sidebands.push(MobileSidebandEvent::Notice {
                        level: "ok".to_owned(),
                        message: msg,
                    });
                } else {
                    "本机剪贴板为空（仅支持文本）".clone_into(&mut self.clipboard_status);
                    out.sidebands.push(MobileSidebandEvent::Log {
                        level: "warn".to_owned(),
                        message: "本机系统剪贴板暂无文本内容".to_owned(),
                    });
                    out.sidebands.push(MobileSidebandEvent::Notice {
                        level: "warn".to_owned(),
                        message: "当前手机剪贴板为空".to_owned(),
                    });
                }
                out.snapshot_changed = true;
            }
            MobileAction::RequestScreenshot => {
                let Some(target) = self.view_target.clone() else {
                    let msg = "请先选择在线设备".to_owned();
                    self.remote_error = Some(msg.clone());
                    out.error = Some(msg);
                    out.snapshot_changed = true;
                    return out;
                };
                self.remote_error = None;
                self.remote_loading = true;
                self.pending_remote_frame = None;
                self.screen_request = self.screen_request.wrapping_add(1);
                out.snapshot_changed = true;
                out.forward_request = Some(json!({
                    "action": "screen",
                    "target": target,
                    "request": self.screen_request,
                }));
            }
            MobileAction::ConfirmRemoteFrame {
                route,
                request_id,
                frame_seq,
            } => {
                let matches_pending = self.pending_remote_frame.as_ref().is_some_and(|p| {
                    p.route == route && p.request_id == request_id && p.frame_seq == frame_seq
                });
                if matches_pending
                    && self.view_target.as_deref() == Some(route.as_str())
                    && request_id == self.screen_request
                    && let Some(pending) = self.pending_remote_frame.take()
                {
                    self.remote_has_frame = true;
                    self.remote_confirmed_frame_seq = pending.frame_seq;
                    self.remote_logical_width = pending.logical_width;
                    self.remote_logical_height = pending.logical_height;
                    self.remote_loading = false;
                    self.remote_error = None;
                    out.snapshot_changed = true;
                }
            }
            MobileAction::FailRemoteFrame {
                route,
                request_id,
                frame_seq,
                reason,
            } => {
                let matches = self.view_target.as_deref() == Some(route.as_str())
                    && request_id == self.screen_request
                    && self
                        .pending_remote_frame
                        .as_ref()
                        .is_none_or(|p| p.frame_seq == frame_seq);
                if matches {
                    self.pending_remote_frame = None;
                    self.remote_loading = false;
                    self.remote_has_frame = false;
                    self.remote_confirmed_frame_seq = 0;
                    self.remote_logical_width = 0.0;
                    self.remote_logical_height = 0.0;
                    self.remote_error = Some(if reason.trim().is_empty() {
                        "画面解码失败，请点击刷新重试".to_owned()
                    } else {
                        reason
                    });
                    out.sidebands.push(MobileSidebandEvent::ClearRemoteFrame);
                    out.snapshot_changed = true;
                }
            }
            MobileAction::RemoteClick {
                expected_route,
                frame_seq,
                normalized_x,
                normalized_y,
                button,
                count,
            } => {
                if let Some(target) = self.view_target.clone()
                    && target == expected_route
                    && !self.view_only()
                    && self.remote_has_frame
                    && self.remote_confirmed_frame_seq > 0
                    && self.remote_confirmed_frame_seq == frame_seq
                    && self.remote_logical_width > 0.0
                    && self.remote_logical_height > 0.0
                {
                    let x = normalized_x.clamp(0.0, 1.0) * self.remote_logical_width;
                    let y = normalized_y.clamp(0.0, 1.0) * self.remote_logical_height;
                    out.forward_request = Some(json!({
                        "action": "click",
                        "target": target,
                        "x": x,
                        "y": y,
                        "button": button,
                        "count": count.max(1),
                    }));
                }
            }
            MobileAction::RemoteScroll {
                expected_route,
                frame_seq,
                dx,
                dy,
            } => {
                if let Some(target) = self.view_target.clone()
                    && target == expected_route
                    && !self.view_only()
                    && self.remote_has_frame
                    && self.remote_confirmed_frame_seq > 0
                    && self.remote_confirmed_frame_seq == frame_seq
                {
                    out.forward_request = Some(json!({
                        "action": "scroll",
                        "target": target,
                        "dx": dx,
                        "dy": dy,
                    }));
                }
            }
            MobileAction::RemoteTypeText {
                expected_route,
                frame_seq,
                text,
            } => {
                if let Some(target) = self.view_target.clone()
                    && target == expected_route
                    && !self.view_only()
                    && self.remote_has_frame
                    && self.remote_confirmed_frame_seq > 0
                    && self.remote_confirmed_frame_seq == frame_seq
                    && !text.is_empty()
                {
                    let len = text.chars().count();
                    out.sidebands.push(MobileSidebandEvent::Log {
                        level: "info".to_owned(),
                        message: format!("已发送文本输入（{len} 字）"),
                    });
                    out.forward_request = Some(json!({
                        "action": "text",
                        "target": target,
                        "text": text,
                    }));
                }
            }
            MobileAction::TableSelectCircle { circle_id } => {
                if self.table_circles.iter().any(|c| c.id == circle_id)
                    && self.table_active_circle != circle_id
                {
                    self.switch_table_circle(&circle_id);
                    out.snapshot_changed = true;
                }
            }
            MobileAction::TableRefresh => {
                out.forward_request = Some(json!({
                    "action": "table",
                    "request": { "action": "refresh" },
                }));
            }
            MobileAction::TableCreate { name } => {
                let clean = name.trim();
                if !clean.is_empty() {
                    out.forward_request = Some(json!({
                        "action": "table",
                        "request": { "action": "create", "name": clean },
                    }));
                }
            }
            MobileAction::TableInvite { circle, code, addr } => {
                if circle == self.table_active_circle && !circle.is_empty() {
                    out.forward_request = Some(json!({
                        "action": "table",
                        "request": {
                            "action": "invite",
                            "circle": circle,
                            "code": code,
                            "addr": addr,
                        },
                    }));
                }
            }
            MobileAction::TableRespondInvite { token, accept } => {
                if self.table_invitation.as_ref().map(|i| i.token.as_str()) == Some(token.as_str())
                {
                    self.table_invitation = None;
                    out.snapshot_changed = true;
                }
                out.forward_request = Some(json!({
                    "action": "table",
                    "request": {
                        "action": "respond",
                        "token": token,
                        "accept": accept,
                    },
                }));
            }
            MobileAction::TableLeaveParty { circle, party } => {
                out.forward_request = Some(json!({
                    "action": "table",
                    "request": {
                        "action": "leave",
                        "circle": circle,
                        "party": party,
                    },
                }));
            }
            MobileAction::TablePostNote {
                circle,
                text,
                request_id,
            } => {
                if !text.trim().is_empty() && self.has_table(&circle) {
                    out.forward_request = Some(json!({
                        "action": "table",
                        "request": {
                            "action": "post",
                            "circle": circle,
                            "text": text,
                            "request_id": request_id,
                        },
                    }));
                }
            }
            MobileAction::TableUploadStart {
                circle,
                request_id,
                name,
                count,
            } => {
                if self.has_table(&circle) {
                    self.table_uploads.retain(|u| u.id != request_id);
                    self.table_uploads.insert(
                        0,
                        TableUploadUi {
                            id: request_id,
                            circle,
                            name,
                            count,
                            status_text: "正在读取".to_owned(),
                        },
                    );
                    out.snapshot_changed = true;
                }
            }
            MobileAction::TableUploadFail {
                request_id,
                message,
            } => {
                if let Some(at) = self.table_uploads.iter().position(|u| u.id == request_id) {
                    let upload = self.table_uploads.remove(at);
                    self.table_message = message;
                    self.table_message_circle = Some(upload.circle);
                    out.snapshot_changed = true;
                }
            }
            MobileAction::TablePostFile {
                circle,
                paths,
                request_id,
                width,
                height,
                rgba,
            } => {
                if paths.is_empty() || !self.has_table(&circle) {
                    self.table_uploads.retain(|u| u.id != request_id);
                    out.sidebands.extend(
                        paths
                            .into_iter()
                            .map(|path| MobileSidebandEvent::StagedCleanup { path }),
                    );
                    out.snapshot_changed = true;
                    out.error = Some("茶几已不可用，内容未放入".to_owned());
                } else {
                    if let Some(upload) = self.table_uploads.iter_mut().find(|u| u.id == request_id)
                    {
                        "正在放入".clone_into(&mut upload.status_text);
                        out.snapshot_changed = true;
                    }
                    let mut req = json!({
                        "action": "post",
                        "circle": circle,
                        "staged": paths,
                        "request_id": request_id,
                    });
                    if let (Some(w), Some(h), Some(px)) = (width, height, rgba) {
                        req["width"] = json!(w);
                        req["height"] = json!(h);
                        req["rgba"] = json!(px);
                    }
                    out.forward_request = Some(json!({
                        "action": "table",
                        "request": req,
                    }));
                }
            }
            MobileAction::TableTakeCard { circle, key } => {
                // A second download would only leave a renamed duplicate in the inbox.
                let can_take = self.table_cards.iter().any(|c| {
                    c.circle == circle
                        && c.key == key
                        && c.text.is_empty()
                        && c.online
                        && c.fraction.is_none()
                        && !all_exist(&c.files)
                });
                if can_take {
                    out.forward_request = Some(json!({
                        "action": "table",
                        "request": {
                            "action": "take",
                            "circle": circle,
                            "key": key,
                        },
                    }));
                }
            }
            MobileAction::TableRecallCard { circle, key } => {
                out.forward_request = Some(json!({
                    "action": "table",
                    "request": {
                        "action": "recall",
                        "circle": circle,
                        "key": key,
                    },
                }));
            }
            MobileAction::TableMoveCard { circle, key, x, y } => {
                let top = self
                    .table_cards
                    .iter()
                    .filter(|c| c.circle == circle)
                    .map(|c| c.revision)
                    .max()
                    .unwrap_or(0);
                let card = self
                    .table_cards
                    .iter_mut()
                    .find(|c| c.circle == circle && c.key == key);
                if let Some(card) = card
                    && x.is_finite()
                    && y.is_finite()
                {
                    let position = [
                        ((x - SPACE_MARGIN) / SPACE_WIDTH).clamp(0.0, 1.0),
                        ((y - SPACE_MARGIN) / SPACE_UNIT_Y).clamp(0.0, 256.0),
                    ];
                    // Keep the card where it was dropped until the catalog confirms it.
                    card.position = Some(position);
                    card.revision = top.saturating_add(1);
                    out.snapshot_changed = true;
                    out.forward_request = Some(json!({
                        "action": "table",
                        "request": {
                            "action": "layout",
                            "circle": circle,
                            "key": key,
                            "position": position,
                        },
                    }));
                }
            }
            MobileAction::TableArrange { circle } => {
                if self.has_table(&circle) {
                    out.forward_request = Some(json!({
                        "action": "table",
                        "request": { "action": "arrange", "circle": circle },
                    }));
                }
            }
            MobileAction::TableMarkSeen { circle, done } => {
                for card in self.table_cards.iter_mut().filter(|c| c.circle == circle) {
                    out.snapshot_changed |= self.ledger.mark_seen(&circle, &card.key);
                    if done && card.fresh {
                        card.fresh = false;
                        out.snapshot_changed = true;
                    }
                }
                self.ledger.save();
            }
            MobileAction::TableSetMessage { circle, message } => {
                self.table_message = message;
                self.table_message_circle = circle;
                out.snapshot_changed = true;
            }
            MobileAction::TablePreviewEvicted { keys } => {
                let evicted: HashSet<&str> = keys.iter().map(String::as_str).collect();
                for card in &mut self.table_cards {
                    if evicted.contains(card.key.as_str()) {
                        card.preview_emitted = false;
                    }
                }
            }
            MobileAction::SaveRelayConfig {
                enabled,
                mode,
                control_addr,
                tls_sha256_pin,
                node_name,
                bearer_token,
                clear_token,
                on_demand_only,
                sync_clipboard_over_wan,
                auto_upgrade_lan,
                enable_p2p,
            } => {
                out.forward_request = Some(json!({
                    "action": "save_relay_config",
                    "enabled": enabled,
                    "mode": mode,
                    "control_addr": control_addr,
                    "tls_sha256_pin": tls_sha256_pin,
                    "node_name": node_name,
                    "bearer_token": bearer_token,
                    "clear_token": clear_token,
                    "on_demand_only": on_demand_only,
                    "sync_clipboard_over_wan": sync_clipboard_over_wan,
                    "auto_upgrade_lan": auto_upgrade_lan,
                    "enable_p2p": enable_p2p,
                }));
            }
            MobileAction::ImportRelayUri { uri } => {
                let trimmed = uri.trim();
                if trimmed.is_empty() {
                    let msg = "请粘贴 unbezel-relay:// 配置链接".to_owned();
                    out.error = Some(msg.clone());
                    out.sidebands.push(MobileSidebandEvent::Notice {
                        level: "warn".to_owned(),
                        message: msg,
                    });
                } else {
                    out.forward_request = Some(json!({
                        "action": "import_relay_uri",
                        "uri": trimmed,
                    }));
                }
            }
            MobileAction::ExportRelayUri => {
                out.forward_request = Some(json!({ "action": "export_relay_uri" }));
            }
            MobileAction::TestRelayConnection {
                control_addr,
                tls_sha256_pin,
                bearer_token,
            } => {
                self.relay.probing = true;
                out.snapshot_changed = true;
                out.forward_request = Some(json!({
                    "action": "test_relay_connection",
                    "control_addr": control_addr,
                    "tls_sha256_pin": tls_sha256_pin,
                    "bearer_token": bearer_token,
                }));
            }
            MobileAction::ConnectWanPeer {
                fingerprint,
                open_stream,
            } => {
                let fp = fingerprint.trim().to_owned();
                let member = self
                    .members
                    .iter()
                    .find(|m| !m.paused && m.fingerprint.eq_ignore_ascii_case(&fp));
                let Some(member) = member else {
                    let msg = "目标设备不可达或已暂停".to_owned();
                    out.error = Some(msg.clone());
                    out.sidebands.push(MobileSidebandEvent::Notice {
                        level: "warn".to_owned(),
                        message: msg,
                    });
                    return out;
                };
                let member_route = member.route.clone();
                let member_fp = member.fingerprint.clone();
                let screen_off = member.screen_off;
                if open_stream {
                    self.view_target = member_route;
                    self.view_target_fingerprint = Some(member_fp.clone());
                    self.clear_remote_preview();
                    self.stream.connecting = true;
                    self.stream.waking = screen_off;
                    self.remote_loading = true;
                    out.sidebands.push(MobileSidebandEvent::ClearRemoteFrame);
                    out.snapshot_changed = true;
                }
                out.forward_request = Some(json!({
                    "action": "connect_wan_peer",
                    "fingerprint": member_fp,
                    "open_stream": open_stream,
                }));
            }
            MobileAction::StartRemoteStream {
                route,
                mode,
                max_width,
                target_fps,
                display_index,
                enable_audio,
            } => {
                let Some(target) = route.or_else(|| self.view_target.clone()) else {
                    let msg = "请先选择可达设备".to_owned();
                    self.remote_error = Some(msg.clone());
                    out.error = Some(msg);
                    out.snapshot_changed = true;
                    return out;
                };
                if !self.online_routes().contains(target.as_str()) {
                    let msg = "设备已离线，请重新选择".to_owned();
                    out.error = Some(msg.clone());
                    out.sidebands.push(MobileSidebandEvent::Notice {
                        level: "warn".to_owned(),
                        message: msg,
                    });
                    return out;
                }
                let member_fp = self
                    .members
                    .iter()
                    .find(|m| m.route.as_deref() == Some(target.as_str()))
                    .map(|m| (m.fingerprint.clone(), m.screen_off));
                self.view_target = Some(target.clone());
                self.view_target_fingerprint = member_fp.as_ref().map(|(fp, _)| fp.clone());
                let waking = member_fp.is_some_and(|(_, off)| off);
                self.clear_remote_frame_only();
                self.remote_error = None;
                self.stream.connecting = true;
                self.stream.waking = waking;
                self.remote_loading = true;
                let normalized_mode = mode.as_deref().map(normalize_stream_mode_label);
                if let Some(m) = normalized_mode {
                    m.clone_into(&mut self.stream.mode);
                }
                if let Some(d) = display_index {
                    self.stream.display_index = d;
                }
                let effective_audio = if self.stream.audio_supported {
                    enable_audio
                } else {
                    Some(false)
                };
                if let Some(audio) = effective_audio {
                    self.stream.audio_muted = !audio;
                }
                out.sidebands.push(MobileSidebandEvent::ClearRemoteFrame);
                out.snapshot_changed = true;
                out.forward_request = Some(json!({
                    "action": "start_remote_stream",
                    "target": target,
                    "mode": normalized_mode,
                    "max_width": max_width,
                    "target_fps": target_fps,
                    "display_index": display_index,
                    "enable_audio": effective_audio,
                }));
            }
            MobileAction::StopRemoteStream => {
                let pointer_mode = self.stream.pointer_mode.clone();
                let audio_supported = self.stream.audio_supported;
                self.stream = RemoteStreamUiSnapshot {
                    audio_supported,
                    pointer_mode,
                    ..RemoteStreamUiSnapshot::default()
                };
                self.remote_loading = false;
                out.snapshot_changed = true;
                out.forward_request = Some(json!({ "action": "stop_remote_stream" }));
            }
            MobileAction::SetStreamAudioMuted { muted }
            | MobileAction::SetRemoteAudioMuted { muted } => {
                if !self.stream.audio_supported {
                    self.stream.audio_muted = true;
                    out.sidebands.push(MobileSidebandEvent::Notice {
                        level: "info".to_owned(),
                        message: "移动端暂不支持远端音频播放".to_owned(),
                    });
                    return out;
                }
                self.stream.audio_muted = muted;
                out.snapshot_changed = true;
                out.forward_request = Some(json!({
                    "action": "set_stream_audio_muted",
                    "muted": muted,
                }));
            }
            MobileAction::SetAdaptiveDisplay {
                enabled,
                width,
                height,
                scale_factor,
                display_index,
            } => {
                let Some(target) = self.view_target.clone() else {
                    return out;
                };
                self.stream.adaptive_resolution = enabled;
                out.snapshot_changed = true;
                out.forward_request = Some(json!({
                    "action": "set_adaptive_display",
                    "target": target,
                    "enabled": enabled,
                    "width": width,
                    "height": height,
                    "scale_factor": scale_factor,
                    "display_index": display_index,
                }));
            }
            MobileAction::WakeRemoteDisplay {
                target,
                open_stream,
            } => {
                let Some(target_key) = target
                    .or_else(|| self.view_target.clone())
                    .or_else(|| self.view_target_fingerprint.clone())
                else {
                    return out;
                };
                let trimmed = target_key.trim();
                let member = self.members.iter().find(|m| {
                    !m.paused
                        && (m.route.as_deref() == Some(trimmed)
                            || m.fingerprint.eq_ignore_ascii_case(trimmed))
                        && (m.route.is_some() || m.wan_reachable)
                });
                if open_stream {
                    if let Some(m) = member {
                        self.view_target.clone_from(&m.route);
                        self.view_target_fingerprint = Some(m.fingerprint.clone());
                    }
                    self.clear_remote_frame_only();
                    self.stream.connecting = true;
                    self.stream.waking = true;
                    self.remote_loading = true;
                    self.remote_error = None;
                    out.sidebands.push(MobileSidebandEvent::ClearRemoteFrame);
                    out.snapshot_changed = true;
                }
                out.forward_request = Some(json!({
                    "action": "wake_remote_display",
                    "target": trimmed,
                    "open_stream": open_stream,
                }));
            }
            MobileAction::SwitchWorkspaceTarget {
                target,
                mode,
                max_width,
                target_fps,
                display_index,
                enable_audio,
            } => {
                let trimmed = target.trim();
                let member = self.members.iter().find(|m| {
                    !m.paused
                        && (m.route.as_deref() == Some(trimmed)
                            || m.fingerprint.eq_ignore_ascii_case(trimmed))
                        && (m.route.is_some() || m.wan_reachable)
                });
                let Some(member) = member else {
                    let msg = "目标设备当前不可达，请重新选择".to_owned();
                    out.error = Some(msg.clone());
                    out.sidebands.push(MobileSidebandEvent::Notice {
                        level: "warn".to_owned(),
                        message: msg,
                    });
                    return out;
                };
                let next_route = member.route.clone();
                let next_fp = member.fingerprint.clone();
                let screen_off = member.screen_off;
                let pointer_mode = self.stream.pointer_mode.clone();
                self.view_target = next_route;
                self.view_target_fingerprint = Some(next_fp);
                self.clear_remote_preview();
                self.stream.pointer_mode = pointer_mode;
                self.stream.connecting = true;
                self.stream.waking = screen_off;
                self.remote_loading = true;
                let normalized_mode = mode.as_deref().map(normalize_stream_mode_label);
                if let Some(m) = normalized_mode {
                    m.clone_into(&mut self.stream.mode);
                }
                if let Some(d) = display_index {
                    self.stream.display_index = d;
                }
                let effective_audio = if self.stream.audio_supported {
                    enable_audio
                } else {
                    Some(false)
                };
                if let Some(audio) = effective_audio {
                    self.stream.audio_muted = !audio;
                }
                out.sidebands.push(MobileSidebandEvent::ClearRemoteFrame);
                out.snapshot_changed = true;
                out.forward_request = Some(json!({
                    "action": "switch_workspace_target",
                    "target": trimmed,
                    "mode": normalized_mode,
                    "max_width": max_width,
                    "target_fps": target_fps,
                    "display_index": display_index,
                    "enable_audio": effective_audio,
                }));
            }
            MobileAction::SetPointerMode { mode } => {
                let normalized = if mode.trim().eq_ignore_ascii_case("trackpad") {
                    "trackpad"
                } else {
                    "direct"
                };
                if self.stream.pointer_mode != normalized {
                    normalized.clone_into(&mut self.stream.pointer_mode);
                    out.snapshot_changed = true;
                }
            }
            MobileAction::SetRemoteControl {
                route,
                keyboard_capture,
            } => {
                out.forward_request = Some(json!({
                    "action": "set_remote_control",
                    "target": route,
                    "keyboard_capture": keyboard_capture,
                }));
            }
            MobileAction::RemotePointerMove {
                route,
                normalized_x,
                normalized_y,
            } => {
                if self.view_target.as_deref() == Some(route.as_str())
                    && !self.view_only()
                    && self.remote_has_frame
                {
                    out.forward_request = Some(json!({
                        "action": "remote_pointer_move",
                        "target": route,
                        "normalized_x": normalized_x,
                        "normalized_y": normalized_y,
                    }));
                }
            }
            MobileAction::RemoteMouseButton {
                route,
                normalized_x,
                normalized_y,
                button,
                down,
            } => {
                if self.view_target.as_deref() == Some(route.as_str())
                    && !self.view_only()
                    && self.remote_has_frame
                {
                    out.forward_request = Some(json!({
                        "action": "remote_mouse_button",
                        "target": route,
                        "normalized_x": normalized_x,
                        "normalized_y": normalized_y,
                        "button": button,
                        "down": down,
                    }));
                }
            }
            MobileAction::RemoteScrollAt {
                route,
                normalized_x,
                normalized_y,
                dx,
                dy,
            } => {
                if self.view_target.as_deref() == Some(route.as_str())
                    && !self.view_only()
                    && self.remote_has_frame
                {
                    out.forward_request = Some(json!({
                        "action": "remote_scroll_at",
                        "target": route,
                        "normalized_x": normalized_x,
                        "normalized_y": normalized_y,
                        "dx": dx,
                        "dy": dy,
                    }));
                }
            }
            MobileAction::RemoteKey { route, code, down } => {
                if self.view_target.as_deref() == Some(route.as_str())
                    && !self.view_only()
                    && self.remote_has_frame
                {
                    out.forward_request = Some(json!({
                        "action": "remote_key",
                        "target": route,
                        "code": code,
                        "down": down,
                    }));
                }
            }
            MobileAction::RemoteHotkey {
                route,
                modifiers,
                key,
            } => {
                if self.view_target.as_deref() == Some(route.as_str())
                    && !self.view_only()
                    && self.remote_has_frame
                {
                    out.forward_request = Some(json!({
                        "action": "remote_hotkey",
                        "target": route,
                        "modifiers": modifiers,
                        "key": key,
                    }));
                }
            }
            MobileAction::RemoteReleaseAllInput => {
                out.forward_request = Some(json!({ "action": "remote_release_all_input" }));
            }
            MobileAction::SetRemotePrivacyCurtain {
                mask_display,
                lock_on_disconnect,
            } => {
                let Some(target) = self.view_target.clone() else {
                    let msg = "请先选择在线设备".to_owned();
                    out.error = Some(msg.clone());
                    out.sidebands.push(MobileSidebandEvent::Notice {
                        level: "warn".to_owned(),
                        message: msg,
                    });
                    return out;
                };
                self.privacy_mask_display_override = Some(mask_display);
                self.privacy_lock_on_disconnect_override = Some(lock_on_disconnect);
                out.snapshot_changed = true;
                out.forward_request = Some(json!({
                    "action": "set_privacy_curtain",
                    "target": target,
                    "mask_display": mask_display,
                    "lock_on_disconnect": lock_on_disconnect,
                }));
            }
            MobileAction::SetRemoteViewOnly { view_only } => {
                if self.user_view_only != view_only {
                    self.user_view_only = view_only;
                    out.snapshot_changed = true;
                }
                out.forward_request = Some(json!({
                    "action": "set_view_only",
                    "view_only": view_only,
                }));
            }
            MobileAction::SetAppForeground { foreground } => {
                out.forward_request = Some(json!({
                    "action": "set_app_foreground",
                    "foreground": foreground,
                }));
            }
            MobileAction::NotifyNetworkChanged { interface_epoch } => {
                out.forward_request = Some(json!({
                    "action": "network_changed",
                    "interface_epoch": interface_epoch,
                }));
            }
            MobileAction::SendWakeOnLan { peer_id } => {
                let trimmed = peer_id.trim();
                let resolved_fp = self
                    .members
                    .iter()
                    .find(|m| {
                        m.fingerprint.eq_ignore_ascii_case(trimmed)
                            || m.peer_id.as_deref() == Some(trimmed)
                            || m.route.as_deref() == Some(trimmed)
                    })
                    .map_or_else(|| trimmed.to_owned(), |m| m.fingerprint.clone());
                if resolved_fp.is_empty() {
                    let msg = "目标设备标识无效".to_owned();
                    out.error = Some(msg.clone());
                    out.sidebands.push(MobileSidebandEvent::Notice {
                        level: "warn".to_owned(),
                        message: msg,
                    });
                    return out;
                }
                out.forward_request = Some(json!({
                    "action": "wake_on_lan",
                    "target_fingerprint": resolved_fp,
                }));
            }
            MobileAction::SetAwayDesktopNotifications { enabled } => {
                if self.away_desktop_notifications_enabled != enabled {
                    self.away_desktop_notifications_enabled = enabled;
                    out.snapshot_changed = true;
                }
                out.forward_request = Some(json!({
                    "action": "set_away_desktop_notifications",
                    "enabled": enabled,
                }));
            }
            MobileAction::SendRemoteInputText { text } => {
                if text.is_empty() {
                    return out;
                }
                let Some(target) = self.view_target.clone() else {
                    let msg = "请先选择在线设备".to_owned();
                    out.error = Some(msg.clone());
                    out.sidebands.push(MobileSidebandEvent::Notice {
                        level: "warn".to_owned(),
                        message: msg,
                    });
                    return out;
                };
                if self.view_only() {
                    let msg = "当前处于仅查看模式".to_owned();
                    out.error = Some(msg.clone());
                    out.sidebands.push(MobileSidebandEvent::Notice {
                        level: "info".to_owned(),
                        message: msg,
                    });
                    return out;
                }
                out.forward_request = Some(json!({
                    "action": "text",
                    "target": target,
                    "text": text,
                }));
            }
            MobileAction::ClearPersonalMessage => {
                if !self.personal_message.is_empty() {
                    self.personal_message.clear();
                    out.snapshot_changed = true;
                }
            }
        }
        out
    }

    fn apply_relay_value(&mut self, relay: &Value) {
        self.relay.enabled = relay
            .get("enabled")
            .and_then(Value::as_bool)
            .unwrap_or(self.relay.enabled);
        if let Some(mode) = relay.get("mode").and_then(Value::as_str) {
            mode.clone_into(&mut self.relay.mode);
        }
        if let Some(addr) = relay.get("control_addr").and_then(Value::as_str) {
            addr.clone_into(&mut self.relay.control_addr);
        }
        if let Some(pin) = relay.get("tls_sha256_pin").and_then(Value::as_str) {
            pin.clone_into(&mut self.relay.tls_sha256_pin);
        }
        if let Some(name) = relay.get("node_name").and_then(Value::as_str) {
            name.clone_into(&mut self.relay.node_name);
        }
        self.relay.has_token = relay
            .get("has_token")
            .and_then(Value::as_bool)
            .unwrap_or(self.relay.has_token);
        self.relay.workspace_synced = relay
            .get("workspace_synced")
            .and_then(Value::as_bool)
            .unwrap_or(self.relay.workspace_synced);
        self.relay.on_demand_only = relay
            .get("on_demand_only")
            .and_then(Value::as_bool)
            .unwrap_or(self.relay.on_demand_only);
        self.relay.sync_clipboard_over_wan = relay
            .get("sync_clipboard_over_wan")
            .and_then(Value::as_bool)
            .unwrap_or(self.relay.sync_clipboard_over_wan);
        self.relay.auto_upgrade_lan = relay
            .get("auto_upgrade_lan")
            .and_then(Value::as_bool)
            .unwrap_or(self.relay.auto_upgrade_lan);
        self.relay.enable_p2p = relay
            .get("enable_p2p")
            .and_then(Value::as_bool)
            .unwrap_or(self.relay.enable_p2p);
        if let Some(state) = relay.get("state").and_then(Value::as_str) {
            state.clone_into(&mut self.relay.state);
            relay_state_label(state).clone_into(&mut self.relay.status_label);
        }
        self.relay.tls_rtt_ms = relay.get("tls_rtt_ms").and_then(Value::as_f64);
        self.relay.udp_rtt_ms = relay.get("udp_rtt_ms").and_then(Value::as_f64);
        self.relay.error = relay
            .get("error")
            .and_then(Value::as_str)
            .map(str::to_owned);
        self.relay.online_peer_count = relay
            .get("online_peer_count")
            .and_then(Value::as_u64)
            .unwrap_or(0) as usize;
        if let Some(probe) = relay.get("last_probe")
            && !probe.is_null()
        {
            self.relay.last_probe = Some(parse_relay_probe(probe));
        }
    }

    /// Reverts optimistic state if forwarding a prepared action to `MobileSpace` fails.
    pub fn record_forward_error(
        &mut self,
        action: &MobileAction,
        err: &str,
    ) -> MobileSidebandEvent {
        if matches!(
            action,
            MobileAction::RequestScreenshot
                | MobileAction::StartRemoteStream { .. }
                | MobileAction::SwitchWorkspaceTarget { .. }
                | MobileAction::ConnectWanPeer {
                    open_stream: true,
                    ..
                }
                | MobileAction::WakeRemoteDisplay { .. }
        ) {
            self.remote_loading = false;
            self.stream.connecting = false;
            self.stream.waking = false;
            self.pending_remote_frame = None;
            self.remote_error = Some(err.to_owned());
        } else if matches!(action, MobileAction::TestRelayConnection { .. }) {
            self.relay.probing = false;
        } else if let MobileAction::TakeShelf { payload_id } = action {
            if let Some(item) = self
                .parked_items
                .iter_mut()
                .find(|p| p.payload_id == *payload_id)
            {
                item.receiving = false;
                item.error = Some(err.to_owned());
            }
        } else if matches!(
            action,
            MobileAction::TableRefresh
                | MobileAction::TableCreate { .. }
                | MobileAction::TableInvite { .. }
                | MobileAction::TableRespondInvite { .. }
                | MobileAction::TableLeaveParty { .. }
                | MobileAction::TablePostNote { .. }
                | MobileAction::TablePostFile { .. }
                | MobileAction::TableTakeCard { .. }
                | MobileAction::TableRecallCard { .. }
                | MobileAction::TableMoveCard { .. }
                | MobileAction::TableArrange { .. }
        ) {
            if let MobileAction::TablePostFile { request_id, .. } = action {
                self.table_uploads.retain(|u| u.id != *request_id);
            }
            err.clone_into(&mut self.table_message);
            self.table_message_circle = None;
        } else {
            err.clone_into(&mut self.personal_message);
        }
        MobileSidebandEvent::Notice {
            level: "error".to_owned(),
            message: err.to_owned(),
        }
    }
}

fn parse_position(val: Option<&Value>) -> Option<[f32; 2]> {
    let arr = val?.as_array()?;
    if arr.len() < 2 {
        return None;
    }
    Some([arr[0].as_f64()? as f32, arr[1].as_f64()? as f32])
}

fn parse_relay_probe(val: &Value) -> RelayProbeUi {
    RelayProbeUi {
        tls_ok: val.get("tls_ok").and_then(Value::as_bool).unwrap_or(false),
        auth_ok: val.get("auth_ok").and_then(Value::as_bool).unwrap_or(false),
        udp_ok: val.get("udp_ok").and_then(Value::as_bool).unwrap_or(false),
        tls_rtt_ms: val.get("tls_rtt_ms").and_then(Value::as_f64),
        udp_rtt_ms: val.get("udp_rtt_ms").and_then(Value::as_f64),
        error: val.get("error").and_then(Value::as_str).map(str::to_owned),
    }
}

fn relay_state_label(state: &str) -> String {
    match state {
        "disabled" => "未启用",
        "unconfigured" => "待配置",
        "connecting" => "正在连接…",
        "ready" => "跨网就绪",
        "auth_failed" => "凭据无效",
        "udp_blocked" => "UDP 受阻",
        _ => "连接异常",
    }
    .to_owned()
}

fn format_connection_path_label(
    path: &str,
    rtt_ms: Option<f64>,
    wan_reachable: bool,
    online: bool,
) -> String {
    let base = match path {
        "lan" => "局域网直连",
        "p2p" => "P2P 直连",
        "relay" => "中继转发",
        _ if !online && wan_reachable => return "跨网待机 · 按需接通".to_owned(),
        _ => return String::new(),
    };
    if let Some(rtt) = rtt_ms
        && rtt.is_finite()
        && rtt >= 0.0
    {
        format!("{base} · {rtt:.0} ms")
    } else {
        base.to_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_roster(route: Option<&str>, input: bool, clip: Option<&str>) -> Value {
        json!({
            "type": "personal",
            "event": "roster",
            "joined": true,
            "blocked": false,
            "pairing": false,
            "remaining": 0,
            "pending": null,
            "updates": null,
            "members": [{
                "fingerprint": "fp-mac",
                "name": "Unbezel (MacBook Pro)",
                "platform": "macos",
                "code": "AAAA-BBBB-CCCC",
                "paused": false,
                "input": input,
                "route": route,
                "id": "mac-1"
            }],
            "clipboard": clip,
            "clipboard_auto": true,
            "clipboard_materialized": false,
            "clipboard_mimes": ["text/plain"],
        })
    }

    #[test]
    fn peer_title_and_formatters_match_cross_platform_rules() {
        assert_eq!(peer_title("Unbezel (MacBook)"), "MacBook");
        assert_eq!(peer_title("Unbezel（办公室电脑）"), "办公室电脑");
        assert_eq!(peer_title("Unbezel （iPad）"), "iPad");
        assert_eq!(peer_title("Pixel 9"), "Pixel 9");
        assert_eq!(platform_display_name("macos"), "macOS");
        assert_eq!(platform_display_name("ios"), "iOS");
        assert_eq!(platform_display_name("Windows"), "Windows");
        assert_eq!(format_byte_size(512), "512 B");
        assert_eq!(format_byte_size(1_536), "1.5 KB");
        assert_eq!(format_byte_size(2 * 1_048_576), "2.0 MB");
    }

    #[test]
    fn nearby_peers_filter_incompatible_and_joined_and_disambiguate_names() {
        let mut store = MobileUiStore::new(MobileUiConfig::android(), "1111-2222".into());
        store.apply_runtime_event(&sample_roster(Some("r1"), true, None));
        store.prepare_action(MobileAction::SetNearbyPeers {
            peers: vec![
                DiscoveredPeerInput {
                    id: "old".into(),
                    name: "Legacy".into(),
                    platform: "Windows".into(),
                    fingerprint: "9999-8888".into(),
                    addr: "192.168.1.2:54466".into(),
                    supports_tables: false,
                },
                DiscoveredPeerInput {
                    id: "joined".into(),
                    name: "MacBook Pro".into(),
                    platform: "macos".into(),
                    fingerprint: "aaaa-bbbb-cccc".into(),
                    addr: "192.168.1.3:54466".into(),
                    supports_tables: true,
                },
                DiscoveredPeerInput {
                    id: "win-1".into(),
                    name: "Unbezel (Desk)".into(),
                    platform: "Windows".into(),
                    fingerprint: "1234-5678".into(),
                    addr: "192.168.1.4:54466".into(),
                    supports_tables: true,
                },
                DiscoveredPeerInput {
                    id: "win-2".into(),
                    name: "Desk".into(),
                    platform: "Windows".into(),
                    fingerprint: "8765-4321".into(),
                    addr: "192.168.1.5:54466".into(),
                    supports_tables: true,
                },
            ],
        });
        let snap = store.snapshot();
        assert_eq!(snap.nearby_peers.len(), 2);
        assert_eq!(snap.nearby_peers[0].display_name, "Desk");
        assert_eq!(snap.nearby_peers[0].subtitle, "Windows · 192.168.1.4:54466");
        assert_eq!(snap.nearby_peers[1].subtitle, "Windows · 192.168.1.5:54466");
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn disconnect_invalidates_targets_remote_preview_and_offers() {
        let mut store = MobileUiStore::new(MobileUiConfig::ios(), "SELF".into());
        store.apply_runtime_event(&sample_roster(Some("route-1"), true, None));
        store.prepare_action(MobileAction::SelectFileTarget {
            route: Some("route-1".into()),
        });
        store.prepare_action(MobileAction::SelectViewTarget {
            route: Some("route-1".into()),
        });
        let req = store.prepare_action(MobileAction::RequestScreenshot);
        let req_id = req.forward_request.unwrap()["request"].as_u64().unwrap();
        let (_, frame_events) = store.apply_runtime_event(&json!({
            "type": "personal",
            "event": "screen",
            "route": "route-1",
            "request_id": req_id,
            "ok": true,
            "png_base64": "iVBORw0KGgo=",
            "logical_width": 1280.0,
            "logical_height": 720.0
        }));
        let frame_seq = match frame_events.first() {
            Some(MobileSidebandEvent::RemoteFrame {
                route,
                frame_seq,
                request_id,
                ..
            }) => {
                assert_eq!(route, "route-1");
                assert_eq!(*request_id, req_id);
                *frame_seq
            }
            other => panic!("expected RemoteFrame, got {other:?}"),
        };

        // Before host confirms PNG decode, interaction MUST remain disabled and inputs rejected.
        assert!(!store.snapshot().remote.interactive);
        assert!(
            store
                .prepare_action(MobileAction::RemoteClick {
                    expected_route: "route-1".into(),
                    frame_seq,
                    normalized_x: 0.5,
                    normalized_y: 0.5,
                    button: 0,
                    count: 1,
                })
                .forward_request
                .is_none()
        );

        // Confirm decode -> now interactive and matching frame_seq clicks forward with logical coords.
        let confirm = store.prepare_action(MobileAction::ConfirmRemoteFrame {
            route: "route-1".into(),
            request_id: req_id,
            frame_seq,
        });
        assert!(confirm.snapshot_changed);
        assert!(store.snapshot().remote.interactive);
        assert_eq!(store.snapshot().remote.frame_seq, frame_seq);

        let click = store.prepare_action(MobileAction::RemoteClick {
            expected_route: "route-1".into(),
            frame_seq,
            normalized_x: 0.5,
            normalized_y: 0.25,
            button: 0,
            count: 1,
        });
        let click_req = click.forward_request.expect("confirmed click must forward");
        assert!((click_req["x"].as_f64().unwrap() - 640.0).abs() < 0.01);
        assert!((click_req["y"].as_f64().unwrap() - 180.0).abs() < 0.01);

        // Stale frame_seq or wrong route must be rejected.
        assert!(
            store
                .prepare_action(MobileAction::RemoteScroll {
                    expected_route: "route-1".into(),
                    frame_seq: frame_seq + 99,
                    dx: 0.0,
                    dy: 5.0,
                })
                .forward_request
                .is_none()
        );
        assert!(
            store
                .prepare_action(MobileAction::RemoteTypeText {
                    expected_route: "other-route".into(),
                    frame_seq,
                    text: "hello".into(),
                })
                .forward_request
                .is_none()
        );

        store.apply_runtime_event(&json!({
            "type": "personal",
            "event": "offer",
            "route": "route-1",
            "token": 7,
            "source": "Mac",
            "name": "report.pdf",
            "bytes": 2048,
            "count": 1
        }));
        assert_eq!(store.snapshot().files.parked_items.len(), 1);

        // Peer disconnects: targets, remote frame, and parked offers must all clear.
        let (_, sidebands) = store.apply_runtime_event(&sample_roster(None, false, None));
        assert!(sidebands.contains(&MobileSidebandEvent::ClearRemoteFrame));
        let snap = store.snapshot();
        assert_eq!(snap.files.file_target, None);
        assert_eq!(snap.remote.view_target, None);
        assert!(!snap.remote.has_frame);
        assert!(!snap.remote.interactive);
        assert_eq!(snap.remote.frame_seq, 0);
        assert!(snap.files.parked_items.is_empty());
        assert_eq!(snap.clipboard.status_text, "等待设备上线");
    }

    #[test]
    fn remote_decode_failure_clears_frame_and_disables_input() {
        let mut store = MobileUiStore::new(MobileUiConfig::android(), "SELF".into());
        store.apply_runtime_event(&sample_roster(Some("route-1"), true, None));
        store.prepare_action(MobileAction::SelectViewTarget {
            route: Some("route-1".into()),
        });
        let req = store.prepare_action(MobileAction::RequestScreenshot);
        let req_id = req.forward_request.unwrap()["request"].as_u64().unwrap();
        let (_, events) = store.apply_runtime_event(&json!({
            "type": "personal",
            "event": "screen",
            "route": "route-1",
            "request_id": req_id,
            "ok": true,
            "png_base64": "NOT_VALID_PNG",
            "logical_width": 1000.0,
            "logical_height": 500.0
        }));
        let frame_seq = match events.first() {
            Some(MobileSidebandEvent::RemoteFrame { frame_seq, .. }) => *frame_seq,
            other => panic!("expected RemoteFrame, got {other:?}"),
        };
        let failed = store.prepare_action(MobileAction::FailRemoteFrame {
            route: "route-1".into(),
            request_id: req_id,
            frame_seq,
            reason: "画面解码失败".into(),
        });
        assert!(failed.snapshot_changed);
        assert!(
            failed
                .sidebands
                .contains(&MobileSidebandEvent::ClearRemoteFrame)
        );
        let snap = store.snapshot();
        assert!(!snap.remote.interactive);
        assert!(!snap.remote.has_frame);
        assert_eq!(snap.remote.error.as_deref(), Some("画面解码失败"));
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn shelf_failure_and_timeout_isolate_same_route_transfers_and_deduplicate_retries() {
        let mut store = MobileUiStore::new(MobileUiConfig::ios(), "SELF".into());
        store.apply_runtime_event(&sample_roster(Some("route-1"), true, None));
        // Two concurrent offers from the SAME route (e.g. same Mac).
        store.apply_runtime_event(&json!({
            "type": "personal",
            "event": "offer",
            "route": "route-1",
            "token": 10,
            "source": "Mac",
            "name": "a.zip",
            "bytes": 1024,
            "count": 2
        }));
        store.apply_runtime_event(&json!({
            "type": "personal",
            "event": "offer",
            "route": "route-1",
            "token": 20,
            "source": "Mac",
            "name": "b.zip",
            "bytes": 2048,
            "count": 1
        }));
        let t1 = store.prepare_action(MobileAction::TakeShelf { payload_id: 10 });
        let t2 = store.prepare_action(MobileAction::TakeShelf { payload_id: 20 });
        let (_, attempt10, pseq10) = t1.shelf_watchdog.unwrap();
        let (_, attempt20, pseq20) = t2.shelf_watchdog.unwrap();

        // First file of token 10 arrives.
        store.apply_runtime_event(&json!({
            "type": "personal",
            "event": "file",
            "token": 10,
            "name": "a1.txt",
            "path": "/inbox/a1.txt",
            "bytes": 512,
            "hash": "h1",
            "remaining": 1
        }));
        assert_eq!(store.snapshot().files.parked_items.len(), 2);

        // Bulk error attributed to token 10 MUST NOT fail sibling token 20 on the same route.
        let (changed, _) = store.apply_runtime_event(&json!({
            "type": "personal",
            "event": "bulk_failed",
            "token": 10,
            "route": "route-1",
            "message": "stream reset"
        }));
        assert!(changed);
        let snap = store.snapshot();
        let item10 = snap
            .files
            .parked_items
            .iter()
            .find(|p| p.payload_id == 10)
            .unwrap();
        let item20 = snap
            .files
            .parked_items
            .iter()
            .find(|p| p.payload_id == 20)
            .unwrap();
        assert!(!item10.receiving);
        assert_eq!(item10.action_label, "重试");
        assert!(item20.receiving);
        assert_eq!(item20.action_label, "接收中...");

        // Retry token 10: duplicate delivery of a1.txt MUST NOT falsely mark the 2-file offer complete.
        store.prepare_action(MobileAction::TakeShelf { payload_id: 10 });
        store.apply_runtime_event(&json!({
            "type": "personal",
            "event": "file",
            "token": 10,
            "name": "a1.txt",
            "path": "/inbox/a1.txt",
            "bytes": 512,
            "hash": "h1",
            "remaining": 1
        }));
        let still10 = store
            .snapshot()
            .files
            .parked_items
            .into_iter()
            .find(|p| p.payload_id == 10)
            .expect("offer 10 must remain until a2.txt lands");
        assert_eq!(still10.received_count, 1);

        // Now a2.txt lands -> offer 10 completes cleanly.
        store.apply_runtime_event(&json!({
            "type": "personal",
            "event": "file",
            "token": 10,
            "name": "a2.txt",
            "path": "/inbox/a2.txt",
            "bytes": 512,
            "hash": "h2",
            "remaining": 0
        }));
        assert!(
            !store
                .snapshot()
                .files
                .parked_items
                .iter()
                .any(|p| p.payload_id == 10)
        );
        // Old attempt10 watchdog stops cleanly.
        assert_eq!(
            store.poll_shelf_watchdog(10, attempt10, pseq10, "timeout"),
            ShelfWatchdogPoll::Done
        );

        // Byte progress extends token 20 watchdog instead of timing it out.
        store.apply_runtime_event(&json!({
            "type": "personal",
            "event": "shelf_progress",
            "token": 20,
            "bytes": 1024
        }));
        let next_seq = match store.poll_shelf_watchdog(20, attempt20, pseq20, "接收超时") {
            ShelfWatchdogPoll::Continue(next) => next,
            other => panic!("expected Continue after byte progress, got {other:?}"),
        };
        assert_ne!(next_seq, pseq20);

        // Without further progress, the next poll marks token 20 stalled.
        assert!(matches!(
            store.poll_shelf_watchdog(20, attempt20, next_seq, "接收超时"),
            ShelfWatchdogPoll::Stalled(_)
        ));
        let item20_after = store
            .snapshot()
            .files
            .parked_items
            .into_iter()
            .find(|p| p.payload_id == 20)
            .unwrap();
        assert!(!item20_after.receiving);
        assert_eq!(item20_after.action_label, "重试");
    }

    #[test]
    fn sync_received_files_preserves_live_arrivals_and_verified_blake3_and_warnings() {
        let mut store = MobileUiStore::new(MobileUiConfig::ios(), "SELF".into());
        // Live files arriving during an async startup scan must survive SyncReceivedFiles.
        store.apply_runtime_event(&json!({
            "type": "personal",
            "event": "file",
            "token": 1,
            "name": "doc.pdf",
            "path": "/inbox/doc.pdf",
            "bytes": 4096,
            "hash": "deadbeef1234"
        }));
        store.apply_runtime_event(&json!({
            "type": "personal",
            "event": "file",
            "token": 2,
            "name": "fresh.png",
            "path": "/inbox/fresh.png",
            "bytes": 2048,
            "hash": "cafebabe"
        }));
        store.prepare_action(MobileAction::SyncReceivedFiles {
            files: vec![
                ReceivedFileInput {
                    name: "doc.pdf".into(),
                    saved_path: "/inbox/doc.pdf".into(),
                    bytes: 4096,
                    blake3: String::new(),
                    time_text: "12:00:00".into(),
                },
                ReceivedFileInput {
                    name: "older.txt".into(),
                    saved_path: "/inbox/older.txt".into(),
                    bytes: 128,
                    blake3: String::new(),
                    time_text: "11:00:00".into(),
                },
            ],
        });
        let snap = store.snapshot();
        assert_eq!(snap.files.received_files.len(), 3);
        assert_eq!(snap.files.received_files[0].name, "fresh.png");
        assert_eq!(snap.files.received_files[0].blake3, "cafebabe");
        assert_eq!(snap.files.received_files[1].name, "doc.pdf");
        assert_eq!(snap.files.received_files[1].blake3, "deadbeef1234");
        assert_eq!(snap.files.received_files[1].time_text, "12:00:00");
        assert_eq!(snap.files.received_files[2].name, "older.txt");
        assert!(snap.personal.remove_member_warning.contains("本地文件"));
        assert!(snap.personal.leave_space_warning.contains("本地文件"));
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn table_catalog_projects_spatial_layout_preserves_downloads_and_prunes_preview_keys() {
        let mut store = MobileUiStore::new(MobileUiConfig::android(), "SELF".into());
        let (_, events) = store.apply_runtime_event(&json!({
            "type": "personal",
            "event": "table",
            "payload": {
                "event": "catalog",
                "circles": [["c1", "我家"]],
                "members": [{"id": "c1", "circle": "c1", "label": "Me", "mine": true}],
                "details": {"c1": {"codes": ["SELF"]}},
                "cards": [{
                    "key": "k1",
                    "circle": "c1",
                    "name": "photo.jpg",
                    "owner": "Unbezel (iPhone)",
                    "text": "",
                    "note": "",
                    "size": 4096,
                    "count": 1,
                    "mine": false,
                    "online": true,
                    "slot": 4,
                    "revision": 2,
                    "preview": "BASE64PNG"
                }]
            }
        }));
        assert!(matches!(
            events.first(),
            Some(MobileSidebandEvent::TablePreview { key, .. }) if key == "k1"
        ));
        let snap = store.snapshot();
        assert!(snap.table.ready);
        assert!(snap.table.manages);
        assert_eq!(snap.table.all_preview_keys, vec!["k1"]);
        assert_eq!(snap.table.cards.len(), 1);
        assert_eq!(snap.table.cards[0].owner, "iPhone");
        assert_eq!(snap.table.cards[0].meta_text, "iPhone · 4.0 KB");
        // slot 4 => col 1 (0.5 * 478 + 16 = 255), row 1 (1 * 174 + 16 = 190)
        assert!((snap.table.cards[0].spatial_x - 255.0).abs() < 0.01);
        assert!((snap.table.cards[0].spatial_y - 190.0).abs() < 0.01);

        let photo = scratch("retained").join("photo.jpg");
        std::fs::write(&photo, b"photo").unwrap();
        let photo = photo.to_string_lossy().into_owned();
        // Save file and verify a subsequent catalog refresh retains local file path without re-emitting preview.
        store.apply_runtime_event(&json!({
            "type": "personal",
            "event": "table",
            "payload": {
                "event": "saved",
                "key": "k1",
                "paths": [photo],
                "hash": "abc"
            }
        }));
        let (_, second_events) = store.apply_runtime_event(&json!({
            "type": "personal",
            "event": "table",
            "payload": {
                "event": "catalog",
                "circles": [["c1", "我家"]],
                "members": [{"id": "c1", "circle": "c1", "label": "Me", "mine": true}],
                "details": {"c1": {"codes": ["SELF"]}},
                "cards": [{
                    "key": "k1",
                    "circle": "c1",
                    "name": "photo.jpg",
                    "owner": "Unbezel (iPhone)",
                    "text": "",
                    "note": "",
                    "size": 4096,
                    "count": 1,
                    "mine": false,
                    "online": true,
                    "slot": 4,
                    "revision": 2,
                    "preview": "BASE64PNG"
                }]
            }
        }));
        assert!(second_events.is_empty());
        let after = store.snapshot();
        assert_eq!(after.table.cards[0].files, vec![photo]);
        assert_eq!(after.table.cards[0].status_label, "打开");

        // Evicting a cached preview allows a subsequent catalog refresh to re-emit it.
        store.prepare_action(MobileAction::TablePreviewEvicted {
            keys: vec!["k1".into()],
        });
        let (_, reemitted) = store.apply_runtime_event(&json!({
            "type": "personal",
            "event": "table",
            "payload": {
                "event": "catalog",
                "circles": [["c1", "我家"]],
                "members": [{"id": "c1", "circle": "c1", "label": "Me", "mine": true}],
                "details": {"c1": {"codes": ["SELF"]}},
                "cards": [{
                    "key": "k1",
                    "circle": "c1",
                    "name": "photo.jpg",
                    "owner": "Unbezel (iPhone)",
                    "text": "",
                    "note": "",
                    "size": 4096,
                    "count": 1,
                    "mine": false,
                    "online": true,
                    "slot": 4,
                    "revision": 2,
                    "preview": "BASE64PNG"
                }]
            }
        }));
        assert!(matches!(
            reemitted.first(),
            Some(MobileSidebandEvent::TablePreview { key, .. }) if key == "k1"
        ));

        // Recall card -> all_preview_keys must drop k1 immediately.
        store.apply_runtime_event(&json!({
            "type": "personal",
            "event": "table",
            "payload": {
                "event": "catalog",
                "circles": [["c1", "我家"]],
                "members": [{"id": "c1", "circle": "c1", "label": "Me", "mine": true}],
                "details": {"c1": {"codes": ["SELF"]}},
                "cards": []
            }
        }));
        assert!(store.snapshot().table.all_preview_keys.is_empty());
    }

    fn scratch(label: &str) -> PathBuf {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "unbezel-projection-{label}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn table_event(store: &mut MobileUiStore, payload: &Value) -> Vec<MobileSidebandEvent> {
        store
            .apply_runtime_event(&json!({"type":"personal","event":"table","payload":payload}))
            .1
    }

    fn row(key: &str, mine: bool) -> Value {
        json!({"key":key,"circle":"c1","name":format!("{key}.bin"),"owner":"Unbezel (Pixel)",
            "text":"","size":10,"count":1,"mine":mine,"online":true,"slot":0,"revision":1})
    }

    fn catalog(cards: &[Value]) -> Value {
        json!({"event":"catalog","circles":[["c1","我家"]],"cards":cards,
            "members":[{"id":"c1","circle":"c1","label":"Me","mine":true}]})
    }

    fn arrivals(events: &[MobileSidebandEvent]) -> Vec<&str> {
        events
            .iter()
            .filter_map(|e| match e {
                MobileSidebandEvent::TableArrived { message, .. } => Some(message.as_str()),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn unread_cards_are_announced_once_and_survive_restart() {
        let dir = scratch("unread");
        let open = || {
            let mut store = MobileUiStore::new(MobileUiConfig::android(), "SELF".into());
            store.open_ledger(dir.join("ui.json"), dir.clone());
            store
        };
        let mut store = open();
        assert!(!store.snapshot().table.loaded);
        // Content that was there before this device joined is not news.
        let first = table_event(&mut store, &catalog(&[row("old", false)]));
        assert!(arrivals(&first).is_empty());
        assert!(store.snapshot().table.loaded);
        assert_eq!(store.snapshot().table.unread_total, 0);

        let cards = [
            row("a", false),
            row("b", false),
            row("me", true),
            row("old", false),
        ];
        let added = table_event(&mut store, &catalog(&cards));
        assert_eq!(arrivals(&added), ["Pixel 放了 2 项新内容"]);
        assert!(arrivals(&table_event(&mut store, &catalog(&cards))).is_empty());
        assert_eq!(store.snapshot().table.circles[0].unread, 2);

        // A restart keeps the count without announcing the same cards again.
        let mut store = open();
        assert!(arrivals(&table_event(&mut store, &catalog(&cards))).is_empty());
        assert_eq!(store.snapshot().table.unread_total, 2);

        let seen = |done| MobileAction::TableMarkSeen {
            circle: "c1".into(),
            done,
        };
        assert!(store.prepare_action(seen(false)).snapshot_changed);
        let table = store.snapshot().table;
        assert_eq!(table.unread_total, 0);
        assert!(table.cards[0].fresh && !table.cards[2].fresh);
        assert!(!store.prepare_action(seen(false)).snapshot_changed);
        assert!(store.prepare_action(seen(true)).snapshot_changed);
        assert!(store.snapshot().table.cards.iter().all(|c| !c.fresh));

        let mut store = open();
        table_event(&mut store, &catalog(&cards));
        assert_eq!(store.snapshot().table.unread_total, 0);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn downloads_survive_restart_until_the_file_is_removed() {
        let dir = scratch("downloads");
        let file = dir.join("a.bin");
        std::fs::write(&file, b"data").unwrap();
        let open = || {
            let mut store = MobileUiStore::new(MobileUiConfig::ios(), "SELF".into());
            store.open_ledger(dir.join("ui.json"), dir.clone());
            table_event(&mut store, &catalog(&[row("a", false), row("me", true)]));
            store
        };
        let take = || MobileAction::TableTakeCard {
            circle: "c1".into(),
            key: "a".into(),
        };
        let mut store = open();
        assert_eq!(store.snapshot().table.cards[0].primary_action_label, "下载");
        assert_eq!(store.snapshot().table.cards[1].primary_action_label, "打开");
        assert_eq!(store.snapshot().table.cards[1].meta_text, "我放的 · 10 B");
        assert!(store.prepare_action(take()).forward_request.is_some());
        table_event(
            &mut store,
            &json!({"event":"saved","key":"a","paths":[file],"hash":"h"}),
        );
        // The record is relative because iOS relocates the app container.
        let raw = std::fs::read_to_string(dir.join("ui.json")).unwrap();
        assert!(raw.contains(r#"["a.bin"]"#), "{raw}");

        let mut store = open();
        assert_eq!(store.snapshot().table.cards[0].primary_action_label, "打开");
        assert!(store.prepare_action(take()).forward_request.is_none());

        std::fs::remove_file(&file).unwrap();
        assert!(store.prepare_action(take()).forward_request.is_some());
        let store = open();
        assert_eq!(store.snapshot().table.cards[0].primary_action_label, "下载");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn uploads_show_a_placeholder_until_the_runtime_confirms_them() {
        let mut store = MobileUiStore::new(MobileUiConfig::android(), "SELF".into());
        let start = |circle: &str| MobileAction::TableUploadStart {
            circle: circle.into(),
            request_id: "r1".into(),
            name: "a.jpg".into(),
            count: 2,
        };
        let post = |circle: &str| MobileAction::TablePostFile {
            circle: circle.into(),
            paths: vec!["/cache/a.jpg".into(), "/cache/b.jpg".into()],
            request_id: "r1".into(),
            width: None,
            height: None,
            rgba: None,
        };
        assert!(!store.prepare_action(start("c1")).snapshot_changed);
        table_event(&mut store, &catalog(&[]));
        store.prepare_action(start("c1"));
        assert_eq!(store.snapshot().table.uploads[0].status_text, "正在读取");
        let request = store.prepare_action(post("c1")).forward_request.unwrap();
        assert_eq!(request["request"]["staged"].as_array().unwrap().len(), 2);
        assert_eq!(store.snapshot().table.uploads[0].status_text, "正在放入");
        table_event(
            &mut store,
            &json!({"event":"posted","circle":"c1","request_id":"r1","ok":true}),
        );
        assert!(store.snapshot().table.uploads.is_empty());

        store.prepare_action(start("c1"));
        store.prepare_action(MobileAction::TableUploadFail {
            request_id: "r1".into(),
            message: "读取文件失败".into(),
        });
        assert!(store.snapshot().table.uploads.is_empty());
        assert_eq!(store.snapshot().table.message, "读取文件失败");

        // Leaving the table while files are being copied must release both copies.
        let gone = store.prepare_action(post("other"));
        assert!(gone.forward_request.is_none() && gone.error.is_some());
        assert_eq!(gone.sidebands.len(), 2);
    }

    #[test]
    fn moving_a_card_uses_the_same_coordinates_that_are_displayed() {
        let mut store = MobileUiStore::new(MobileUiConfig::android(), "SELF".into());
        table_event(&mut store, &catalog(&[row("a", false), row("b", false)]));
        let moved = store.prepare_action(MobileAction::TableMoveCard {
            circle: "c1".into(),
            key: "a".into(),
            x: 255.0,
            y: 272.0,
        });
        let request = moved.forward_request.unwrap();
        assert_eq!(request["request"]["position"], json!([0.5, 1.0]));
        let card = store.snapshot().table.cards[0].clone();
        assert!((card.spatial_x - 255.0).abs() < 0.01 && (card.spatial_y - 272.0).abs() < 0.01);
        assert!(card.layer > store.snapshot().table.cards[1].layer);
    }

    #[test]
    fn only_a_note_that_is_a_single_web_address_becomes_a_link() {
        assert_eq!(web_link(" https://a.cn/x \n"), Some("https://a.cn/x"));
        assert_eq!(web_link("https://a.cn 看这个"), None);
        assert_eq!(web_link("https://"), None);
        assert_eq!(web_link("javascript:alert(1)"), None);
    }

    #[test]
    fn send_file_rejects_mismatched_target_lock() {
        let mut store = MobileUiStore::new(MobileUiConfig::android(), "SELF".into());
        store.apply_runtime_event(&sample_roster(Some("route-1"), true, None));
        store.prepare_action(MobileAction::SelectFileTarget {
            route: Some("route-1".into()),
        });
        let res = store.prepare_action(MobileAction::SendFile {
            expected_target: "route-stale".into(),
            path: "/tmp/a.txt".into(),
        });
        assert!(res.forward_request.is_none());
        assert_eq!(res.error.as_deref(), Some("接收设备已变更，文件未发送"));
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn shared_contract_fixture_roundtrips_real_store_snapshot() {
        let mut store =
            MobileUiStore::with_engine_id(MobileUiConfig::android(), "1111-2222-3333".into(), 7);
        store.apply_runtime_event(&json!({
            "type": "personal",
            "event": "roster",
            "joined": true,
            "blocked": false,
            "pairing": false,
            "remaining": 1,
            "pending": { "token": 99, "name": "iPad Pro", "code": "482910" },
            "updates": {
                "summary": "发现 1 台设备有更新",
                "details": "Mac Studio: 0.2.13 -> 0.2.14",
                "targets": [{
                    "fingerprint": "FP-MAC",
                    "admission": "adm-1",
                    "version": "0.2.14",
                    "channel": "stable",
                    "generation": 2,
                    "sequence": 5
                }],
                "found": 1,
                "ready": 1
            },
            "members": [{
                "fingerprint": "FP-MAC",
                "name": "Unbezel (Mac Studio)",
                "platform": "macos",
                "code": "AAAA-BBBB-CCCC",
                "paused": false,
                "input": true,
                "route": "route-mac",
                "id": "mac-studio"
            }],
            "clipboard": "clip-1",
            "clipboard_auto": true,
            "clipboard_materialized": true,
            "clipboard_mimes": ["text/plain"]
        }));
        store.prepare_action(MobileAction::SetNearbyPeers {
            peers: vec![DiscoveredPeerInput {
                id: "ipad-1".into(),
                name: "Unbezel (iPad Pro)".into(),
                platform: "ios".into(),
                fingerprint: "DDDD-EEEE-FFFF".into(),
                addr: "192.168.1.20:54466".into(),
                supports_tables: true,
            }],
        });
        store.apply_clipboard_write("hello world", false, true);
        store.prepare_action(MobileAction::SelectFileTarget {
            route: Some("route-mac".into()),
        });
        store.prepare_action(MobileAction::SelectViewTarget {
            route: Some("route-mac".into()),
        });
        let req = store.prepare_action(MobileAction::RequestScreenshot);
        let req_id = req.forward_request.unwrap()["request"].as_u64().unwrap();
        let (_, frame_ev) = store.apply_runtime_event(&json!({
            "type": "personal",
            "event": "screen",
            "route": "route-mac",
            "request_id": req_id,
            "ok": true,
            "png_base64": "iVBORw0KGgo=",
            "logical_width": 1440.0,
            "logical_height": 900.0
        }));
        let frame_seq = match frame_ev.first() {
            Some(MobileSidebandEvent::RemoteFrame { frame_seq, .. }) => *frame_seq,
            other => panic!("expected RemoteFrame: {other:?}"),
        };
        store.prepare_action(MobileAction::ConfirmRemoteFrame {
            route: "route-mac".into(),
            request_id: req_id,
            frame_seq,
        });
        store.apply_runtime_event(&json!({
            "type": "personal",
            "event": "offer",
            "route": "route-mac",
            "token": 42,
            "source": "Mac Studio",
            "name": "spec.pdf",
            "bytes": 2_097_152,
            "count": 1
        }));
        store.apply_runtime_event(&json!({
            "type": "personal",
            "event": "file",
            "token": 100,
            "name": "photo.png",
            "path": "/tmp/photo.png",
            "bytes": 1024,
            "hash": "deadbeef"
        }));
        store.apply_runtime_event(&json!({
            "type": "personal",
            "event": "table",
            "payload": {
                "event": "catalog",
                "circles": [["circle-1", "我的茶几"]],
                "members": [{"id": "circle-1", "circle": "circle-1", "label": "我", "mine": true}],
                "details": {"circle-1": {"codes": ["1111-2222-3333"]}},
                "cards": [{
                    "key": "card-1",
                    "circle": "circle-1",
                    "name": "design.png",
                    "owner": "Unbezel (Mac Studio)",
                    "text": "",
                    "note": "",
                    "size": 4096,
                    "count": 1,
                    "mine": false,
                    "online": true,
                    "slot": 1,
                    "revision": 2,
                    "preview": "BASE64PNG"
                }]
            }
        }));
        store.apply_runtime_event(&json!({
            "type": "personal",
            "event": "table",
            "payload": {
                "event": "invitation",
                "token": "inv-1",
                "name": "Alice",
                "code": "1234-5678",
                "title": "设计讨论"
            }
        }));

        let snap = store.next_snapshot();
        let serialized = serde_json::to_string_pretty(&snap).expect("serialize contract snapshot");
        let fixture_path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/mobile_ui_snapshot_contract.json");
        if std::env::var_os("UNBEZEL_UPDATE_CONTRACT").is_some() {
            std::fs::create_dir_all(fixture_path.parent().unwrap()).unwrap();
            std::fs::write(&fixture_path, format!("{serialized}\n")).unwrap();
        }
        let expected = std::fs::read_to_string(&fixture_path)
            .expect("contract fixture must exist at crates/unbezel-mobile/tests/fixtures/mobile_ui_snapshot_contract.json");
        let actual_val: Value = serde_json::from_str(&serialized).unwrap();
        let expected_val: Value = serde_json::from_str(&expected).unwrap();
        assert_eq!(
            actual_val, expected_val,
            "Rust MobileUiSnapshot drifted from shared contract fixture!"
        );
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn wan_reachability_workspace_switching_wake_and_unified_terminology() {
        let mut store = MobileUiStore::new(MobileUiConfig::android(), "SELF-FP".into());
        store.apply_runtime_event(&json!({
            "type": "personal",
            "event": "roster",
            "joined": true,
            "blocked": false,
            "pairing": false,
            "remaining": 0,
            "pending": null,
            "updates": null,
            "members": [
                {
                    "fingerprint": "fp-lan",
                    "name": "Unbezel (Studio Mac)",
                    "platform": "macos",
                    "code": "AAAA-1111",
                    "paused": false,
                    "input": true,
                    "route": "fp-lan/1",
                    "id": "studio-mac",
                    "connection_path": "lan",
                    "rtt_ms": 1.5,
                    "wan_reachable": false,
                    "screen_off": false,
                    "monitor_count": 2
                },
                {
                    "fingerprint": "fp-wan",
                    "name": "Unbezel (Office PC)",
                    "platform": "windows",
                    "code": "BBBB-2222",
                    "paused": false,
                    "input": true,
                    "route": null,
                    "id": null,
                    "connection_path": "",
                    "rtt_ms": null,
                    "wan_reachable": true,
                    "wan_connecting": false,
                    "screen_off": false,
                    "monitor_count": 1
                },
                {
                    "fingerprint": "fp-asleep",
                    "name": "Unbezel (Home Mini)",
                    "platform": "macos",
                    "code": "CCCC-3333",
                    "paused": false,
                    "input": true,
                    "route": "fp-asleep/2",
                    "id": "home-mini",
                    "connection_path": "p2p",
                    "rtt_ms": 18.0,
                    "wan_reachable": true,
                    "screen_off": true,
                    "monitor_count": 1
                }
            ],
            "relay": {
                "enabled": true,
                "mode": "custom",
                "control_addr": "relay.example.com:44781",
                "tls_sha256_pin": "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
                "node_name": "Home Relay",
                "has_token": true,
                "on_demand_only": true,
                "sync_clipboard_over_wan": false,
                "auto_upgrade_lan": true,
                "enable_p2p": true,
                "state": "ready",
                "tls_rtt_ms": 14.0,
                "udp_rtt_ms": 19.0,
                "error": null,
                "online_peer_count": 2,
                "last_probe": null
            }
        }));

        let snap = store.snapshot();
        assert_eq!(snap.personal.device_count_text, "共 4 台，4 台可达");
        assert_eq!(snap.relay.status_label, "跨网就绪");
        assert_eq!(snap.workspace_switcher.len(), 3);

        let lan = snap
            .personal
            .members
            .iter()
            .find(|m| m.fingerprint == "fp-lan")
            .unwrap();
        assert_eq!(lan.status_text, "在线");
        assert_eq!(lan.view_action_label, "进入画面");
        assert!(lan.connection_path_label.contains("局域网直连"));

        let wan = snap
            .personal
            .members
            .iter()
            .find(|m| m.fingerprint == "fp-wan")
            .unwrap();
        assert_eq!(wan.status_text, "跨网待机");
        assert!(wan.reachable);
        assert_eq!(wan.view_action_label, "进入画面");
        assert_eq!(wan.connection_path_label, "跨网待机 · 按需接通");

        let asleep = snap
            .personal
            .members
            .iter()
            .find(|m| m.fingerprint == "fp-asleep")
            .unwrap();
        assert_eq!(asleep.status_text, "已息屏");
        assert!(asleep.connection_path_label.contains("P2P 直连"));

        // Switch directly to dormant WAN peer -> shows "正在接通工作区…" immediately.
        let sw = store.prepare_action(MobileAction::SwitchWorkspaceTarget {
            target: "fp-wan".into(),
            mode: Some("hybrid".into()),
            max_width: Some(1920),
            target_fps: Some(60),
            display_index: Some(0),
            enable_audio: Some(false),
        });
        assert!(sw.forward_request.is_some());
        assert!(
            sw.sidebands
                .contains(&MobileSidebandEvent::ClearRemoteFrame)
        );
        let connecting = store.snapshot();
        assert!(connecting.remote.can_preview);
        assert!(connecting.remote.stream.connecting);
        assert_eq!(connecting.remote.stream.transition_label, "正在接通工作区…");
        assert_eq!(connecting.remote.control_status_label, "正在接通工作区…");

        // Switch to asleep peer -> shows "正在唤醒远端屏幕…".
        let wake_sw = store.prepare_action(MobileAction::SwitchWorkspaceTarget {
            target: "fp-asleep/2".into(),
            mode: None,
            max_width: None,
            target_fps: None,
            display_index: None,
            enable_audio: None,
        });
        assert!(wake_sw.forward_request.is_some());
        let waking = store.snapshot();
        assert!(waking.remote.stream.waking);
        assert_eq!(waking.remote.stream.transition_label, "正在唤醒远端屏幕…");
        assert_eq!(waking.remote.control_status_label, "正在唤醒远端屏幕…");

        // First decoded USP frame arrives -> clears waking/connecting and unlocks "可控制" + "回到画面".
        store.apply_runtime_event(&json!({
            "type": "personal",
            "event": "stream_frame_meta",
            "route": "fp-asleep/2",
            "session_id": 88,
            "frame_id": 1,
            "width": 1920,
            "height": 1080,
            "logical_width": 1920,
            "logical_height": 1080,
            "display_index": 0
        }));
        let live = store.snapshot();
        assert!(live.remote.stream.active);
        assert!(live.remote.interactive);
        assert_eq!(live.remote.control_status_label, "可控制");
        let asleep_live = live
            .personal
            .members
            .iter()
            .find(|m| m.fingerprint == "fp-asleep")
            .unwrap();
        assert_eq!(asleep_live.view_action_label, "回到画面");

        // Pointer mode defaults to "trackpad" (UU-style) and switches cleanly to "direct" & back.
        assert_eq!(store.snapshot().remote.stream.pointer_mode, "trackpad");
        let direct = store.prepare_action(MobileAction::SetPointerMode {
            mode: "direct".into(),
        });
        assert!(direct.snapshot_changed);
        assert_eq!(store.snapshot().remote.stream.pointer_mode, "direct");
        let tp = store.prepare_action(MobileAction::SetPointerMode {
            mode: "trackpad".into(),
        });
        assert!(tp.snapshot_changed);
        assert_eq!(store.snapshot().remote.stream.pointer_mode, "trackpad");

        let hk = store.prepare_action(MobileAction::RemoteHotkey {
            route: "fp-asleep/2".into(),
            modifiers: vec!["MetaLeft".into()],
            key: "Tab".into(),
        });
        assert_eq!(hk.forward_request.unwrap()["action"], "remote_hotkey");

        let adaptive = store.prepare_action(MobileAction::SetAdaptiveDisplay {
            enabled: true,
            width: 1180,
            height: 820,
            scale_factor: 2.0,
            display_index: 0,
        });
        assert_eq!(
            adaptive.forward_request.unwrap()["action"],
            "set_adaptive_display"
        );
        assert!(store.snapshot().remote.stream.adaptive_resolution);
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn wake_remote_display_always_clears_spinner_and_audio_honesty_is_enforced() {
        let mut store = MobileUiStore::new(MobileUiConfig::android(), "SELF-FP".into());
        store.apply_runtime_event(&json!({
            "type": "personal",
            "event": "roster",
            "joined": true,
            "blocked": false,
            "pairing": false,
            "remaining": 0,
            "pending": null,
            "updates": null,
            "members": [{
                "fingerprint": "fp-sleep",
                "name": "Unbezel (Studio)",
                "platform": "macos",
                "code": "1111-2222",
                "paused": false,
                "input": true,
                "route": "fp-sleep/1",
                "id": "studio",
                "connection_path": "lan",
                "rtt_ms": 2.0,
                "wan_reachable": false,
                "screen_off": true,
                "monitor_count": 1
            }]
        }));

        // Default stream mode is "hybrid", pointer_mode is "trackpad", audio_supported is true,
        // and audio_muted defaults to true until explicitly unmuted.
        let init = store.snapshot();
        assert_eq!(init.remote.stream.mode, "hybrid");
        assert_eq!(init.remote.stream.pointer_mode, "trackpad");
        assert!(init.remote.stream.audio_supported);
        assert!(init.remote.stream.audio_muted);

        // Legacy "lossless" mode normalizes to "sharp".
        let start = store.prepare_action(MobileAction::StartRemoteStream {
            route: Some("fp-sleep/1".into()),
            mode: Some("lossless".into()),
            max_width: None,
            target_fps: None,
            display_index: None,
            enable_audio: Some(true),
        });
        let fwd = start.forward_request.unwrap();
        assert_eq!(fwd["mode"], "sharp");
        assert_eq!(fwd["enable_audio"], true);
        assert_eq!(store.snapshot().remote.stream.mode, "sharp");
        assert!(!store.snapshot().remote.stream.audio_muted);

        // Re-mute via new SetRemoteAudioMuted works when supported.
        let mute_on = store.prepare_action(MobileAction::SetRemoteAudioMuted { muted: true });
        assert_eq!(
            mute_on.forward_request.unwrap()["action"],
            "set_stream_audio_muted"
        );
        assert!(store.snapshot().remote.stream.audio_muted);

        // When runtime reports audio_supported == false, unmuting refuses cleanly and stays muted.
        store.apply_runtime_event(&json!({
            "type": "personal",
            "event": "stream_telemetry",
            "route": "fp-sleep/1",
            "session_id": 1,
            "audio_supported": false,
            "audio_active": false,
            "audio_muted": true
        }));
        assert!(!store.snapshot().remote.stream.audio_supported);
        let mute_toggle = store.prepare_action(MobileAction::SetStreamAudioMuted { muted: false });
        assert!(mute_toggle.forward_request.is_none());
        assert!(store.snapshot().remote.stream.audio_muted);

        // WakeRemoteDisplay + failed wake_result must clear waking, connecting, AND remote_loading.
        store.prepare_action(MobileAction::WakeRemoteDisplay {
            target: Some("fp-sleep/1".into()),
            open_stream: true,
        });
        assert!(store.snapshot().remote.stream.waking);
        assert!(store.snapshot().remote.stream.connecting);
        assert!(store.snapshot().remote.is_loading);

        let (changed, sidebands) = store.apply_runtime_event(&json!({
            "type": "personal",
            "event": "wake_result",
            "route": "fp-sleep/1",
            "fingerprint": "fp-sleep",
            "ok": false,
            "awake": false,
            "open_stream": false,
            "message": "未能唤醒屏幕"
        }));
        assert!(changed);
        assert!(!sidebands.is_empty());
        let after_err = store.snapshot();
        assert!(!after_err.remote.stream.waking);
        assert!(!after_err.remote.stream.connecting);
        assert!(!after_err.remote.is_loading);
        assert_eq!(after_err.remote.error.as_deref(), Some("未能唤醒屏幕"));

        // Successful wake_result also clears connecting/waking/loading rather than hanging forever.
        store.prepare_action(MobileAction::WakeRemoteDisplay {
            target: Some("fp-sleep/1".into()),
            open_stream: true,
        });
        store.apply_runtime_event(&json!({
            "type": "personal",
            "event": "wake_result",
            "route": "fp-sleep/1",
            "fingerprint": "fp-sleep",
            "ok": true,
            "awake": true,
            "open_stream": false,
            "message": null
        }));
        let after_ok = store.snapshot();
        assert!(!after_ok.remote.stream.waking);
        assert!(!after_ok.remote.stream.connecting);
        assert!(!after_ok.remote.is_loading);
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn wave2_mobile_actions_snapshot_fields_and_size_latency_budget() {
        let mut store = MobileUiStore::new(MobileUiConfig::ios(), "SELF-IOS".into());
        assert_eq!(store.snapshot().remote.stream.pointer_mode, "trackpad");
        assert!(!store.snapshot().away_desktop_notifications_enabled);

        store.apply_runtime_event(&json!({
            "type": "personal",
            "event": "roster",
            "joined": true,
            "blocked": false,
            "pairing": false,
            "remaining": 0,
            "pending": null,
            "updates": null,
            "view_only": false,
            "away_desktop_notifications": false,
            "members": [{
                "fingerprint": "fp-desk",
                "name": "Unbezel (Work Mac)",
                "platform": "macos",
                "code": "ABCD-1234",
                "paused": false,
                "input": true,
                "route": "fp-desk/1",
                "route_token": 77,
                "id": "work-mac",
                "connection_path": "lan",
                "rtt_ms": 1.5,
                "wan_reachable": true,
                "screen_off": false,
                "screen_locked": true,
                "monitor_count": 2,
                "wol_mac_addrs": ["02:11:22:33:44:55"],
                "displays": [
                    {
                        "index": 0,
                        "name": "Studio Display",
                        "width": 5120,
                        "height": 2880,
                        "x": 0,
                        "y": 0,
                        "is_primary": true,
                        "scale_factor": 2.0
                    },
                    {
                        "index": 1,
                        "name": "Side Monitor",
                        "width": 1920,
                        "height": 1080,
                        "x": 5120,
                        "y": 0,
                        "is_primary": false,
                        "scale_factor": 1.0
                    }
                ],
                "privacy_curtain": {
                    "curtain_active": true,
                    "lock_on_disconnect_armed": true,
                    "locally_dismissed": false,
                    "supported": true,
                    "error": null
                }
            }]
        }));

        store.prepare_action(MobileAction::SelectViewTarget {
            route: Some("fp-desk/1".into()),
        });
        let snap = store.snapshot();
        assert!(snap.personal.members[0].wol_supported);
        assert_eq!(snap.personal.members[0].route_token, 77);
        assert!(snap.personal.members[0].screen_locked);
        assert_eq!(snap.remote.route_token, 77);
        assert!(snap.remote.screen_locked);
        assert_eq!(snap.remote.displays.len(), 2);
        assert_eq!(snap.remote.displays[0].name, "Studio Display");
        assert!(snap.remote.privacy_curtain_active);
        assert!(snap.remote.privacy_mask_display);
        assert!(snap.remote.privacy_lock_on_disconnect);
        assert!(snap.remote.privacy_curtain_supported);

        // Toggle user_view_only independently from host read-only.
        let vo = store.prepare_action(MobileAction::SetRemoteViewOnly { view_only: true });
        assert_eq!(vo.forward_request.unwrap()["action"], "set_view_only");
        let vo_snap = store.snapshot();
        assert!(vo_snap.remote.user_view_only);
        assert!(vo_snap.remote.view_only);
        let blocked_txt = store.prepare_action(MobileAction::SendRemoteInputText {
            text: "blocked".into(),
        });
        assert!(blocked_txt.error.is_some());

        // Restore control & verify SendRemoteInputText forwards lease-governed text.
        store.prepare_action(MobileAction::SetRemoteViewOnly { view_only: false });
        let txt = store.prepare_action(MobileAction::SendRemoteInputText {
            text: "你好世界".into(),
        });
        let txt_fwd = txt.forward_request.unwrap();
        assert_eq!(txt_fwd["action"], "text");
        assert_eq!(txt_fwd["text"], "你好世界");

        // Privacy curtain, foreground, network change, WoL, away notifications, pointer toggle.
        let pc = store.prepare_action(MobileAction::SetRemotePrivacyCurtain {
            mask_display: false,
            lock_on_disconnect: true,
        });
        assert_eq!(pc.forward_request.unwrap()["action"], "set_privacy_curtain");
        assert!(!store.snapshot().remote.privacy_mask_display);
        assert!(store.snapshot().remote.privacy_lock_on_disconnect);

        let fg = store.prepare_action(MobileAction::SetAppForeground { foreground: false });
        assert_eq!(fg.forward_request.unwrap()["action"], "set_app_foreground");

        let net = store.prepare_action(MobileAction::NotifyNetworkChanged { interface_epoch: 9 });
        let net_fwd = net.forward_request.unwrap();
        assert_eq!(net_fwd["action"], "network_changed");
        assert_eq!(net_fwd["interface_epoch"], 9);

        let wol = store.prepare_action(MobileAction::SendWakeOnLan {
            peer_id: "work-mac".into(),
        });
        let wol_fwd = wol.forward_request.unwrap();
        assert_eq!(wol_fwd["action"], "wake_on_lan");
        assert_eq!(wol_fwd["target_fingerprint"], "fp-desk");

        let away =
            store.prepare_action(MobileAction::SetAwayDesktopNotifications { enabled: true });
        assert_eq!(
            away.forward_request.unwrap()["action"],
            "set_away_desktop_notifications"
        );
        assert!(store.snapshot().away_desktop_notifications_enabled);

        // One-tap switch back to direct touch mode works cleanly.
        store.prepare_action(MobileAction::SetPointerMode {
            mode: "direct".into(),
        });
        assert_eq!(store.snapshot().remote.stream.pointer_mode, "direct");

        // Control busy & input feedback populate snapshot labels cleanly.
        store.apply_runtime_event(&json!({
            "type": "personal",
            "event": "control_busy",
            "route": "fp-desk/1",
            "holder": "ipad-pro",
            "holder_label": "iPad Pro",
            "evicted_by_host": false
        }));
        store.apply_runtime_event(&json!({
            "type": "personal",
            "event": "input_feedback",
            "route": "fp-desk/1",
            "code": "sas_requires_helper",
            "message": "请开启提权助手以发送 Ctrl+Alt+Del"
        }));
        let full = store.next_snapshot();
        assert_eq!(
            full.remote.control_holder_label.as_deref(),
            Some("iPad Pro")
        );
        assert_eq!(
            full.remote.input_feedback.as_deref(),
            Some("请开启提权助手以发送 Ctrl+Alt+Del")
        );

        // Enforce perf budget: `mobile.snapshot_json_bytes <= 16384 B`.
        let bytes = serde_json::to_vec(&full).expect("serialize full snapshot");
        assert!(
            bytes.len() <= 16_384,
            "snapshot JSON exceeded 16 KiB budget: {} bytes",
            bytes.len()
        );
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn relay_discovered_peers_merge_dedup_with_lan_exclude_table_invites_and_prepare_pair_action() {
        let mut store = MobileUiStore::new(MobileUiConfig::ios(), "SELF-CODE".into());
        let fp_office = "11".repeat(32);
        let fp_cloud = "22".repeat(32);
        let fp_dup = "33".repeat(32);

        // LAN discovery sees `office-win` locally.
        store.prepare_action(MobileAction::SetNearbyPeers {
            peers: vec![DiscoveredPeerInput {
                id: "office-win".into(),
                name: "Unbezel (Office PC)".into(),
                platform: "Windows".into(),
                fingerprint: "AAAA-BBBB-CCCC".into(),
                addr: "192.168.1.50:54466".into(),
                supports_tables: true,
            }],
        });

        // Coffee Table active so `invite_candidates` filtering is also exercised.
        store.apply_runtime_event(&json!({
            "type": "personal",
            "event": "table",
            "payload": {
                "event": "catalog",
                "circles": [["circle-1", "共享茶几"]],
                "members": [{"id": "circle-1", "circle": "circle-1", "label": "我", "mine": true}],
                "details": {"circle-1": {"codes": []}},
                "cards": []
            }
        }));

        // Runtime roster reports workspace-synced relay + 3 same-relay discoverable peers:
        // - `office-win` (also on LAN -> must deduplicate & keep LAN `addr`)
        // - `cloud-1` & `cloud-2` (relay-only, duplicate display name -> disambiguated subtitle)
        store.apply_runtime_event(&json!({
            "type": "personal",
            "event": "roster",
            "joined": false,
            "blocked": false,
            "pairing": false,
            "remaining": 0,
            "pending": null,
            "updates": null,
            "members": [],
            "relay": {
                "enabled": true,
                "mode": "custom",
                "control_addr": "relay.example.com:44781",
                "tls_sha256_pin": "aa".repeat(32),
                "node_name": "Team Relay",
                "has_token": true,
                "workspace_synced": true,
                "on_demand_only": true,
                "sync_clipboard_over_wan": true,
                "auto_upgrade_lan": true,
                "enable_p2p": true,
                "state": "ready",
                "online_peer_count": 0
            },
            "relay_discovered": [
                {
                    "fingerprint": fp_office,
                    "short_code": "aaaa-bbbb-cccc",
                    "device_id": "office-win",
                    "name": "Unbezel (Office PC)",
                    "platform": "Windows",
                    "protocol_version": 4,
                    "app_version": "0.3.19",
                    "supports_tables": true
                },
                {
                    "fingerprint": fp_cloud,
                    "short_code": "DDDD-EEEE-1111",
                    "device_id": "cloud-1",
                    "name": "Cloud Host",
                    "platform": "Linux",
                    "protocol_version": 4,
                    "app_version": "0.3.19",
                    "supports_tables": true
                },
                {
                    "fingerprint": fp_dup,
                    "short_code": "DDDD-EEEE-2222",
                    "device_id": "cloud-2",
                    "name": "Unbezel (Cloud Host)",
                    "platform": "Linux",
                    "protocol_version": 4,
                    "app_version": "0.3.19",
                    "supports_tables": true
                }
            ]
        }));

        let snap = store.snapshot();
        assert!(snap.relay.workspace_synced);
        assert!(snap.relay.sync_clipboard_over_wan);
        assert_eq!(snap.nearby_peers.len(), 3);

        // 1. Dual-path peer keeps physical LAN address so direct LAN pairing wins.
        let office = snap
            .nearby_peers
            .iter()
            .find(|p| p.id == "office-win")
            .expect("deduplicated office-win");
        assert_eq!(office.addr, "192.168.1.50:54466");
        assert_eq!(office.subtitle, "Windows");
        assert_eq!(
            office.relay_fingerprint.as_deref(),
            Some(fp_office.as_str())
        );

        // 2. Relay-only peers expose empty `addr`, `同中继可发现` subtitle, and 64-hex `relay_fingerprint`.
        let cloud1 = snap
            .nearby_peers
            .iter()
            .find(|p| p.id == "cloud-1")
            .expect("cloud-1");
        assert!(cloud1.addr.is_empty());
        assert_eq!(cloud1.fingerprint, "DDDD-EEEE-1111");
        assert_eq!(cloud1.subtitle, "Linux · 同中继可发现 · 1111");
        assert_eq!(cloud1.relay_fingerprint.as_deref(), Some(fp_cloud.as_str()));

        // 3. Coffee Table `invite_candidates` must remain strictly LAN-only.
        assert_eq!(snap.table.invite_candidates.len(), 1);
        assert_eq!(snap.table.invite_candidates[0].id, "office-win");

        // 4. `PairPeer` routes LAN peer via `addr` and relay-only peer via `relay_fingerprint`.
        let lan_pair = store.prepare_action(MobileAction::PairPeer {
            id: office.id.clone(),
            code: office.fingerprint.clone(),
            addr: office.addr.clone(),
        });
        let lan_fwd = lan_pair.forward_request.expect("lan pair forward");
        assert_eq!(lan_fwd["action"], "pair");
        assert_eq!(lan_fwd["addr"], "192.168.1.50:54466");
        assert!(lan_fwd.get("relay_fingerprint").is_none());

        let relay_pair = store.prepare_action(MobileAction::PairPeer {
            id: cloud1.id.clone(),
            code: cloud1.fingerprint.clone(),
            addr: cloud1.addr.clone(),
        });
        let relay_fwd = relay_pair.forward_request.expect("relay pair forward");
        assert_eq!(relay_fwd["action"], "pair");
        assert_eq!(relay_fwd["code"], "DDDD-EEEE-1111");
        assert_eq!(relay_fwd["relay_fingerprint"], fp_cloud);
        assert!(relay_fwd.get("addr").is_none());

        // 5. Once `cloud-1` joins `members`, it is filtered out of `nearby_peers`.
        store.apply_runtime_event(&json!({
            "type": "personal",
            "event": "roster",
            "joined": true,
            "blocked": false,
            "pairing": false,
            "remaining": 0,
            "pending": null,
            "updates": null,
            "members": [{
                "fingerprint": fp_cloud,
                "name": "Cloud Host",
                "platform": "Linux",
                "code": "DDDD-EEEE-1111",
                "paused": false,
                "input": true,
                "route": "cloud/1",
                "id": "cloud-1"
            }]
        }));
        let after_join = store.snapshot();
        assert!(
            !after_join.nearby_peers.iter().any(|p| p.id == "cloud-1"),
            "joined member must no longer appear in nearby_peers"
        );
    }

    #[test]
    fn relay_discovered_peer_without_supports_tables_remains_pairable_and_excluded_from_table_invites()
     {
        let mut store = MobileUiStore::new(MobileUiConfig::android(), "SELF-CODE".into());
        let fp_notables = "44".repeat(32);

        store.apply_runtime_event(&json!({
            "type": "personal",
            "event": "table",
            "payload": {
                "event": "catalog",
                "circles": [["circle-1", "共享茶几"]],
                "members": [{"id": "circle-1", "circle": "circle-1", "label": "我", "mine": true}],
                "details": {"circle-1": {"codes": []}},
                "cards": []
            }
        }));
        store.apply_runtime_event(&json!({
            "type": "personal",
            "event": "roster",
            "joined": false,
            "blocked": false,
            "pairing": false,
            "members": [],
            "relay_discovered": [{
                "fingerprint": fp_notables,
                "short_code": "EEEE-FFFF-0000",
                "device_id": "headless-relay-node",
                "name": "Headless Server",
                "platform": "Linux",
                "protocol_version": 4,
                "app_version": "0.3.19",
                "supports_tables": false
            }]
        }));

        let snap = store.snapshot();
        assert_eq!(
            snap.nearby_peers.len(),
            1,
            "relay-discovered peer with supports_tables=false must still appear for PersonalSpace pairing"
        );
        let peer = &snap.nearby_peers[0];
        assert!(
            peer.can_pair,
            "relay-discovered peer with valid short_code + 64-hex fingerprint must have can_pair=true"
        );
        assert!(
            snap.table.invite_candidates.is_empty(),
            "Coffee Table invite_candidates must exclude relay-only and supports_tables=false peers"
        );

        let pair_out = store.prepare_action(MobileAction::PairPeer {
            id: peer.id.clone(),
            code: peer.fingerprint.clone(),
            addr: peer.addr.clone(),
        });
        let fwd = pair_out
            .forward_request
            .expect("forward cross-relay pair for supports_tables=false peer");
        assert_eq!(fwd["action"], "pair");
        assert_eq!(fwd["code"], "EEEE-FFFF-0000");
        assert_eq!(fwd["relay_fingerprint"], fp_notables);
    }
}
