//! Typed UI state snapshots, event payloads, and formatting utilities for the
//! pure-Rust CPUI desktop frontend.

use std::{
    collections::{BTreeMap, HashMap},
    path::Path,
    sync::atomic::{AtomicI64, Ordering},
};

static LOCAL_TZ_OFFSET_SECS: AtomicI64 = AtomicI64::new(0);

/// Detects the machine's current local UTC offset once (called from background startup thread).
pub(crate) fn init_local_tz_offset() {
    if let Some(secs) = detect_local_tz_offset_secs() {
        LOCAL_TZ_OFFSET_SECS.store(secs, Ordering::Relaxed);
    }
}

fn detect_local_tz_offset_secs() -> Option<i64> {
    #[cfg(unix)]
    {
        let out = std::process::Command::new("date")
            .arg("+%z")
            .output()
            .ok()?;
        let s = String::from_utf8_lossy(&out.stdout);
        let trimmed = s.trim();
        if trimmed.len() == 5 && (trimmed.starts_with('+') || trimmed.starts_with('-')) {
            let sign: i64 = if trimmed.starts_with('-') { -1 } else { 1 };
            let hh: i64 = trimmed[1..3].parse().ok()?;
            let mm: i64 = trimmed[3..5].parse().ok()?;
            return Some(sign * (hh * 3600 + mm * 60));
        }
        None
    }
    #[cfg(windows)]
    {
        let out = std::process::Command::new("powershell")
            .args([
                "-NoProfile",
                "-NonInteractive",
                "-Command",
                "[int][TimeZoneInfo]::Local.GetUtcOffset([DateTime]::Now).TotalSeconds",
            ])
            .output()
            .ok()?;
        String::from_utf8_lossy(&out.stdout)
            .trim()
            .parse::<i64>()
            .ok()
    }
    #[cfg(not(any(unix, windows)))]
    {
        None
    }
}

use serde::{Deserialize, Serialize};
use unbezel_platform::WindowsElevatedInputStatus;
use unbezel_proto::{
    APP_VERSION, ActivityRecord, CirclePreset, DeviceInfo, DeviceUpdateStatus, PROTOCOL_VERSION,
    PermissionPolicy, Platform, PrivacyCurtainState,
};
use unbezel_runtime::{CallerRecord, CrossingMode, HubPeerSnapshot, SshHostEntry};

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub(crate) struct PermissionsSnapshot {
    pub(crate) accessibility: bool,
    pub(crate) screen_recording: bool,
    pub(crate) needs_accessibility_prompt: bool,
    pub(crate) needs_screen_recording_prompt: bool,
    pub(crate) platform_ready: bool,
    pub(crate) platform_error: Option<String>,
    pub(crate) windows_elevated: WindowsElevatedInputStatus,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub(crate) struct DiscoveredPeerInfo {
    pub(crate) supports_tables: bool,
    pub(crate) id: String,
    pub(crate) name: String,
    pub(crate) platform: String,
    pub(crate) fingerprint: String,
    pub(crate) addr: String,
    pub(crate) addrs: Vec<String>,
    pub(crate) protocol_version: u16,
    pub(crate) app_version: String,
    pub(crate) owner_label: String,
    #[serde(default)]
    pub(crate) relay_fingerprint: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub(crate) struct VersionMismatchNotice {
    pub(crate) peer_id: String,
    pub(crate) local_version: u16,
    pub(crate) remote_version: u16,
    pub(crate) message: String,
    pub(crate) ts_ms: u64,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub(crate) struct PendingInboundInfo {
    pub(crate) pending_id: String,
    pub(crate) device_id: String,
    pub(crate) platform: Option<Platform>,
    pub(crate) fingerprint: String,
    pub(crate) remote_addr: String,
    pub(crate) received_at_ms: u64,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub(crate) struct PendingCircleInviteInfo {
    pub(crate) pending_invite_id: String,
    pub(crate) invite_id: u64,
    pub(crate) circle_id: String,
    pub(crate) circle_name: String,
    pub(crate) preset: CirclePreset,
    pub(crate) inviter_device_id: String,
    pub(crate) inviter_owner: String,
    pub(crate) inviter_fingerprint: String,
    pub(crate) remote_addr: String,
    pub(crate) expires_at_ms: Option<u64>,
    pub(crate) received_at_ms: u64,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub(crate) struct PendingOutboundCircleInviteInfo {
    pub(crate) invite_id: u64,
    pub(crate) circle_id: String,
    pub(crate) circle_name: String,
    pub(crate) target_device_id: String,
    pub(crate) target_fingerprint: String,
    pub(crate) sent_at_ms: u64,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub(crate) struct TableParty {
    pub(crate) id: String,
    pub(crate) label: String,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub(crate) struct CircleInfo {
    pub(crate) party: Option<String>,
    pub(crate) parties: Vec<TableParty>,
    pub(crate) table_codes: Vec<String>,
    pub(crate) circle_id: String,
    pub(crate) name: String,
    pub(crate) preset: CirclePreset,
    pub(crate) created_at_ms: u64,
    pub(crate) expires_at_ms: Option<u64>,
}

impl CircleInfo {
    pub(crate) fn manages(&self) -> bool {
        self.party
            .as_ref()
            .is_some_and(|party| self.circle_id.strip_prefix("tea:") == Some(party.as_str()))
    }

    pub(crate) fn can_invite(&self) -> bool {
        self.manages()
    }
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub(crate) struct SharedTableItemInfo {
    pub(crate) transfer_label: Option<String>,
    pub(crate) transfer_fraction: f32,
    pub(crate) slot: Option<u32>,
    pub(crate) revision: u64,
    pub(crate) id: u64,
    pub(crate) circle_id: String,
    pub(crate) source: String,
    pub(crate) owner_label: String,
    pub(crate) note: Option<String>,
    pub(crate) is_local: bool,
    pub(crate) is_text: bool,
    pub(crate) text: String,
    pub(crate) preview: String,
    pub(crate) files: Vec<String>,
    pub(crate) local_paths: Vec<String>,
    pub(crate) total_bytes: u64,
    pub(crate) created_at_ms: u64,
    pub(crate) expires_at_ms: Option<u64>,
    pub(crate) source_online: bool,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub(crate) struct ClipboardOfferInfo {
    pub(crate) id: u64,
    pub(crate) source: String,
    pub(crate) total_bytes: u64,
    pub(crate) mime_types: Vec<String>,
    pub(crate) ts_ms: u64,
    pub(crate) retained_inline: bool,
    pub(crate) expires_at_ms: Option<u64>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub(crate) struct ParkedShelfInfo {
    pub(crate) id: u64,
    pub(crate) source: String,
    pub(crate) total_bytes: u64,
    pub(crate) files: Vec<String>,
    pub(crate) remaining_files: Vec<String>,
    pub(crate) ts_ms: u64,
    pub(crate) status: String,
    pub(crate) error: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub(crate) struct ShelfFileInfo {
    pub(crate) id: u64,
    pub(crate) relative_path: String,
    pub(crate) saved_path: String,
    pub(crate) bytes: u64,
    pub(crate) elapsed_ms: u64,
    pub(crate) blake3: String,
    pub(crate) ts_ms: u64,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub(crate) struct LogEntryInfo {
    pub(crate) ts_ms: u64,
    pub(crate) level: String,
    pub(crate) message: String,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub(crate) struct NetDoctorReport {
    pub(crate) primary_ip: Option<String>,
    pub(crate) all_ips: Vec<String>,
    pub(crate) tun_proxy: bool,
    pub(crate) udp_bind_ok: bool,
    pub(crate) mdns_ok: bool,
    pub(crate) notes: Vec<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub(crate) struct CommandResultInfo {
    pub(crate) target_device: String,
    pub(crate) transport: String,
    pub(crate) execution_account: String,
    pub(crate) outcome: String,
    pub(crate) exit_code: Option<i32>,
    pub(crate) stdout: String,
    pub(crate) stderr: String,
    pub(crate) duration_ms: u64,
    pub(crate) error: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub(crate) struct ToastPayload {
    pub(crate) level: String,
    pub(crate) title: String,
    pub(crate) message: String,
    pub(crate) action_tab: Option<String>,
}

/// Sanitized relay configuration exposed to the UI (NEVER contains `bearer_token`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct RelaySettingsSnapshot {
    pub(crate) enabled: bool,
    pub(crate) mode: String,
    pub(crate) control_addr: String,
    pub(crate) tls_sha256_pin: String,
    pub(crate) node_name: String,
    pub(crate) has_token: bool,
    pub(crate) on_demand_only: bool,
    pub(crate) sync_clipboard_over_wan: bool,
    pub(crate) auto_upgrade_lan: bool,
    pub(crate) enable_p2p: bool,
    #[serde(default)]
    pub(crate) workspace_synced: bool,
}

impl Default for RelaySettingsSnapshot {
    fn default() -> Self {
        Self {
            enabled: false,
            mode: "custom".to_owned(),
            control_addr: String::new(),
            tls_sha256_pin: String::new(),
            node_name: String::new(),
            has_token: false,
            on_demand_only: false,
            sync_clipboard_over_wan: true,
            auto_upgrade_lan: true,
            enable_p2p: true,
            workspace_synced: false,
        }
    }
}

/// Live health status of the background WAN relay presence client.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct RelayStatusSnapshot {
    /// `"disabled"` | `"unconfigured"` | `"connecting"` | `"ready"` | `"auth_failed"` | `"udp_blocked"` | `"error"`
    pub(crate) state: String,
    pub(crate) tls_rtt_ms: Option<f64>,
    pub(crate) udp_rtt_ms: Option<f64>,
    pub(crate) error: Option<String>,
    pub(crate) online_peer_count: usize,
}

impl Default for RelayStatusSnapshot {
    fn default() -> Self {
        Self {
            state: "disabled".to_owned(),
            tls_rtt_ms: None,
            udp_rtt_ms: None,
            error: None,
            online_peer_count: 0,
        }
    }
}

/// WAN reachability / connection state for a known Personal Space member (keyed by fingerprint).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct WanPeerState {
    /// `"reachable"` | `"connecting"` | `"failed"`
    pub(crate) status: String,
    pub(crate) detail: Option<String>,
}

/// Result of an end-to-end relay probe (`TLS` + `auth` + 1-RTT `UBRC` UDP bind).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct RelayProbeSnapshot {
    pub(crate) tls_ok: bool,
    pub(crate) auth_ok: bool,
    pub(crate) udp_ok: bool,
    pub(crate) tls_rtt_ms: Option<f64>,
    pub(crate) udp_rtt_ms: Option<f64>,
    pub(crate) udp_addr: Option<String>,
    pub(crate) error: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub(crate) struct AppSnapshot {
    pub(crate) os: String,
    pub(crate) app_version: String,
    pub(crate) protocol_version: u16,
    pub(crate) version_mismatches: Vec<VersionMismatchNotice>,
    pub(crate) local_device: Option<DeviceInfo>,
    pub(crate) local_monitors: Vec<unbezel_proto::MonitorRect>,
    pub(crate) fingerprint: String,
    pub(crate) owner_label: String,
    pub(crate) circles: Vec<CircleInfo>,
    pub(crate) shared_table_items: Vec<SharedTableItemInfo>,
    pub(crate) table_drawer_edge: String,
    pub(crate) table_drawer_mode: crate::config::DrawerMode,
    pub(crate) table_item_positions: HashMap<String, [f32; 2]>,
    pub(crate) lan_ip: String,
    pub(crate) peer_side: String,
    pub(crate) allow_agent: bool,
    pub(crate) edge_dwell_ms: u64,
    pub(crate) auto_listen: bool,
    pub(crate) minimize_to_tray: bool,
    pub(crate) auto_sync_clipboard: bool,
    pub(crate) file_clipboard: bool,
    pub(crate) otp_hud_hide_digits: bool,
    pub(crate) otp_hud_sound: bool,
    pub(crate) cross_device_notify_receive: bool,
    pub(crate) cross_device_notify_send: bool,
    pub(crate) cross_device_notify_sound: bool,
    pub(crate) cross_device_notify_muted_apps: Vec<String>,
    pub(crate) ctl_port: u16,
    pub(crate) control_file: String,
    pub(crate) cli_path: String,
    pub(crate) inbox_dir: String,
    pub(crate) mode: String,
    pub(crate) listening: bool,
    pub(crate) listen_addr: Option<String>,
    pub(crate) listen_error: Option<String>,
    pub(crate) personal_devices: Vec<unbezel_runtime::personal::PersonalDevice>,
    pub(crate) personal_joined: bool,
    pub(crate) personal_blocked: bool,
    pub(crate) pending_removals: usize,
    pub(crate) connected_peers: Vec<HubPeerSnapshot>,
    pub(crate) peer_fingerprints: HashMap<String, String>,
    pub(crate) slide_screen_peers: Vec<String>,
    #[serde(default)]
    pub(crate) physical_screen_peers: Vec<String>,
    pub(crate) slide_stacks: BTreeMap<usize, Vec<String>>,
    pub(crate) workspace_mode: crate::config::WorkspaceModePref,
    pub(crate) slide_audio_follow: bool,
    pub(crate) allow_privacy_curtain: bool,
    pub(crate) lock_on_remote_disconnect: bool,
    pub(crate) local_privacy_curtain: PrivacyCurtainState,
    pub(crate) local_display_adapted: bool,
    pub(crate) adaptive_resolution_peers: Vec<String>,
    pub(crate) shortcut_warnings: Vec<String>,
    pub(crate) require_trusted_pairing: bool,
    pub(crate) temp_pairing_remaining_secs: u64,
    pub(crate) permission_policy: PermissionPolicy,
    pub(crate) ssh_hosts: Vec<SshHostEntry>,
    pub(crate) callers: Vec<CallerRecord>,
    pub(crate) activity_records: Vec<ActivityRecord>,
    pub(crate) pending_inbound: Vec<PendingInboundInfo>,
    pub(crate) pending_circle_invites: Vec<PendingCircleInviteInfo>,
    pub(crate) pending_outbound_circle_invites: Vec<PendingOutboundCircleInviteInfo>,
    pub(crate) active_focus: String,
    pub(crate) focus_reason: String,
    #[serde(default)]
    pub(crate) controlled_by: Option<unbezel_runtime::HostControlStatus>,
    pub(crate) discovered_peers: Vec<DiscoveredPeerInfo>,
    pub(crate) last_offer: Option<ClipboardOfferInfo>,
    pub(crate) parked_shelf: Vec<ParkedShelfInfo>,
    pub(crate) shelf_files: Vec<ShelfFileInfo>,
    pub(crate) recent_logs: Vec<LogEntryInfo>,
    pub(crate) permissions: PermissionsSnapshot,
    pub(crate) win_elevated_input: bool,
    pub(crate) win_elevated_busy: bool,
    pub(crate) windows_elevated: WindowsElevatedInputStatus,
    pub(crate) auto_check_updates: bool,
    pub(crate) allow_remote_update: bool,
    pub(crate) update_manifest_url: String,
    pub(crate) skipped_update_version: Option<String>,
    pub(crate) local_update: DeviceUpdateStatus,
    pub(crate) updates: unbezel_runtime::personal::updates::Updates,
    pub(crate) relay: RelaySettingsSnapshot,
    pub(crate) relay_status: RelayStatusSnapshot,
    pub(crate) wan_peers: HashMap<String, WanPeerState>,
}

/// Both drag previews and committed positions must account for the same occupied space.
pub(crate) fn layout_position_overlaps(
    local: &DeviceInfo,
    peers: &[HubPeerSnapshot],
    moving_id: &str,
    (x, y): (f32, f32),
) -> bool {
    let Some(moving) = peers.iter().find(|p| p.device.id.as_str() == moving_id) else {
        return false;
    };
    let mw = moving.device.display.physical_width_mm.max(30.0);
    let mh = moving.device.display.physical_height_mm.max(30.0);
    let eps = 0.01_f32;
    let overlaps = |ax: f32, ay: f32, aw: f32, ah: f32| {
        (x + eps < ax + aw) && (x + mw - eps > ax) && (y + eps < ay + ah) && (y + mh - eps > ay)
    };
    let lw = local.display.physical_width_mm.max(30.0);
    let lh = local.display.physical_height_mm.max(30.0);
    if overlaps(0.0, 0.0, lw, lh) {
        return true;
    }
    peers.iter().any(|other| {
        if other.device.id.as_str() == moving_id {
            return false;
        }
        let ow = other.device.display.physical_width_mm.max(30.0);
        let oh = other.device.display.physical_height_mm.max(30.0);
        overlaps(other.origin_x_mm, other.origin_y_mm, ow, oh)
    })
}

impl Default for AppSnapshot {
    fn default() -> Self {
        Self {
            os: std::env::consts::OS.to_owned(),
            app_version: APP_VERSION.to_owned(),
            protocol_version: PROTOCOL_VERSION,
            version_mismatches: Vec::new(),
            local_device: None,
            local_monitors: Vec::new(),
            fingerprint: String::new(),
            owner_label: "我".to_owned(),
            circles: Vec::new(),
            shared_table_items: Vec::new(),
            table_drawer_edge: "top".to_owned(),
            table_drawer_mode: crate::config::DrawerMode::default(),
            table_item_positions: HashMap::new(),
            lan_ip: "127.0.0.1".to_owned(),
            peer_side: if cfg!(target_os = "macos") {
                "left".to_owned()
            } else {
                "right".to_owned()
            },
            allow_agent: false,
            edge_dwell_ms: 0,
            auto_listen: false,
            minimize_to_tray: true,
            auto_sync_clipboard: true,
            file_clipboard: true,
            otp_hud_hide_digits: false,
            otp_hud_sound: true,
            cross_device_notify_receive: true,
            cross_device_notify_send: false,
            cross_device_notify_sound: true,
            cross_device_notify_muted_apps: Vec::new(),
            ctl_port: 0,
            control_file: String::new(),
            cli_path: "unbezel-cli".to_owned(),
            inbox_dir: String::new(),
            mode: "idle".to_owned(),
            listening: false,
            listen_addr: None,
            listen_error: None,
            personal_devices: Vec::new(),
            personal_joined: false,
            personal_blocked: false,
            pending_removals: 0,
            connected_peers: Vec::new(),
            peer_fingerprints: HashMap::new(),
            slide_screen_peers: Vec::new(),
            physical_screen_peers: Vec::new(),
            slide_stacks: BTreeMap::new(),
            workspace_mode: crate::config::WorkspaceModePref::Desk,
            slide_audio_follow: true,
            allow_privacy_curtain: false,
            lock_on_remote_disconnect: false,
            local_privacy_curtain: PrivacyCurtainState::default(),
            local_display_adapted: false,
            adaptive_resolution_peers: Vec::new(),
            shortcut_warnings: Vec::new(),
            require_trusted_pairing: false,
            temp_pairing_remaining_secs: 0,
            permission_policy: PermissionPolicy::default(),
            ssh_hosts: Vec::new(),
            callers: Vec::new(),
            activity_records: Vec::new(),
            pending_inbound: Vec::new(),
            pending_circle_invites: Vec::new(),
            pending_outbound_circle_invites: Vec::new(),
            active_focus: String::new(),
            focus_reason: String::new(),
            controlled_by: None,
            discovered_peers: Vec::new(),
            last_offer: None,
            parked_shelf: Vec::new(),
            shelf_files: Vec::new(),
            recent_logs: Vec::new(),
            permissions: PermissionsSnapshot::default(),
            win_elevated_input: false,
            win_elevated_busy: false,
            windows_elevated: WindowsElevatedInputStatus::default(),
            auto_check_updates: true,
            allow_remote_update: true,
            update_manifest_url: String::new(),
            skipped_update_version: None,
            local_update: DeviceUpdateStatus::default(),
            updates: unbezel_runtime::personal::updates::Updates::default(),
            relay: RelaySettingsSnapshot::default(),
            relay_status: RelayStatusSnapshot::default(),
            wan_peers: HashMap::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct FileRecipient {
    pub(crate) id: String,
    pub(crate) fingerprint: String,
}

impl AppSnapshot {
    pub(crate) fn can_invite_to_table(
        &self,
        table: &CircleInfo,
        peer: &DiscoveredPeerInfo,
    ) -> bool {
        let code = &peer.fingerprint;
        table.manages()
            && peer.supports_tables
            && (!peer.addr.trim().is_empty() || peer.relay_fingerprint.is_none())
            && !code.is_empty()
            && !code.eq_ignore_ascii_case("unknown")
            && !table
                .table_codes
                .iter()
                .any(|fp| fp.eq_ignore_ascii_case(code))
            && !self.personal_devices.iter().any(|member| {
                unbezel_transport::PeerFingerprint::from_hex(&member.fingerprint)
                    .is_some_and(|fp| fp.short_code().eq_ignore_ascii_case(code))
            })
    }

    pub(crate) fn automatic_drawer_edge(&self) -> Option<unbezel_proto::Edge> {
        crate::table_drawer::automatic_edge(
            self.table_drawer_mode,
            &self.table_drawer_edge,
            self.local_device.is_some() && !self.circles.is_empty(),
        )
    }

    pub(crate) fn local_id(&self) -> &str {
        self.local_device.as_ref().map_or("本机", |d| d.id.as_str())
    }

    pub(crate) fn mcp_config_json(&self) -> String {
        let escaped = self.cli_path.replace('\\', "\\\\").replace('"', "\\\"");
        format!(
            "{{\n  \"mcpServers\": {{\n    \"unbezel\": {{\n      \"command\": \"{escaped}\",\n      \"args\": [\"mcp\"]\n    }}\n  }}\n}}"
        )
    }

    /// Returns true only when listening on a non-loopback, non-unspecified LAN address.
    pub(crate) fn has_usable_listen_addr(&self) -> bool {
        if !self.listening {
            return false;
        }
        let Some(raw) = self.listen_addr.as_deref() else {
            return false;
        };
        raw.parse::<std::net::SocketAddr>()
            .is_ok_and(|addr| !addr.ip().is_loopback() && !addr.ip().is_unspecified())
    }

    pub(crate) fn file_recipient(&self, id: &str) -> Option<FileRecipient> {
        let peer = self.connected_peers.iter().find(|peer| {
            (peer.connected || peer.reachable)
                && peer.device.id.as_str() == id
                && peer.device.capabilities.edge_shelf
        })?;
        let key = self.peer_fingerprints.get(id).unwrap_or(&peer.fingerprint);
        (!key.is_empty()).then(|| FileRecipient {
            id: id.to_owned(),
            fingerprint: key.clone(),
        })
    }

    pub(crate) fn peer_by_id(&self, id: &str) -> Option<&HubPeerSnapshot> {
        self.connected_peers
            .iter()
            .find(|peer| peer.device.id.as_str() == id)
    }

    pub(crate) fn is_notify_app_muted(&self, app_id: &str) -> bool {
        let target = app_id.trim();
        !target.is_empty()
            && self
                .cross_device_notify_muted_apps
                .iter()
                .any(|entry| entry.trim().eq_ignore_ascii_case(target))
    }

    pub(crate) fn is_portable_mode(&self) -> bool {
        self.workspace_mode.is_portable()
    }

    /// All non-paused personal devices with input support (online, WAN-dormant, and offline
    /// placeholders) belong to the unified 2D workspace so positions remain stable across disconnects.
    pub(crate) fn screen_peers(&self) -> impl Iterator<Item = &HubPeerSnapshot> {
        self.connected_peers
            .iter()
            .filter(|peer| self.is_screen_peer(peer))
    }

    /// Checks whether moving `moving_id` to `(x, y)` overlaps the local display or any OTHER
    /// visible cross-screen peer, ignoring invisible `Pocket` / table-only peers.
    pub(crate) fn screen_position_overlaps(&self, moving_id: &str, pos: (f32, f32)) -> bool {
        let Some(local) = self.local_device.as_ref() else {
            return false;
        };
        let visible: Vec<HubPeerSnapshot> = self.screen_peers().cloned().collect();
        layout_position_overlaps(local, &visible, moving_id, pos)
    }

    pub(crate) fn screen_generation(&self, id: &str) -> Option<u64> {
        self.screen_peers()
            .find(|p| p.device.id.as_str() == id)
            .map(|p| p.generation)
    }

    /// Returns `(generation, normalized_fingerprint, admission)` for `id`, uniquely pinning
    /// both live (`generation >= 1`) and offline/dormant (`generation == 0`) screen edits across
    /// same-name member removal and re-admission.
    pub(crate) fn screen_edit_identity(
        &self,
        id: &str,
    ) -> Option<(u64, Option<String>, Option<String>)> {
        let p = self.screen_peers().find(|p| p.device.id.as_str() == id)?;
        let fp =
            (!p.fingerprint.trim().is_empty()).then(|| p.fingerprint.trim().to_ascii_lowercase());
        Some((p.generation, fp, p.admission.clone()))
    }

    pub(crate) fn is_screen_peer(&self, peer: &HubPeerSnapshot) -> bool {
        peer.device.role.accepts_edge_crossing()
            && self
                .personal_devices
                .iter()
                .any(|d| !d.paused && d.fingerprint.eq_ignore_ascii_case(&peer.fingerprint))
    }

    pub(crate) fn personal_fingerprint(&self, id: &str) -> Option<&str> {
        let peer = self
            .connected_peers
            .iter()
            .find(|p| p.device.id.as_str() == id)?;
        self.personal_devices
            .iter()
            .find(|d| !d.paused && d.fingerprint.eq_ignore_ascii_case(&peer.fingerprint))
            .map(|d| d.fingerprint.as_str())
    }

    fn resolve_peer_fingerprint(&self, dev: &str) -> Option<&str> {
        self.peer_fingerprints
            .get(dev)
            .map(String::as_str)
            .or_else(|| {
                self.connected_peers
                    .iter()
                    .find(|p| p.device.id.as_str() == dev)
                    .map(|p| p.fingerprint.as_str())
            })
            .map(str::trim)
            .filter(|s| !s.is_empty())
    }

    pub(crate) fn is_explicit_slide_peer(&self, device_id: &str) -> bool {
        let dev = device_id.trim();
        if dev.is_empty() || self.slide_screen_peers.is_empty() {
            return false;
        }
        let fp = self.resolve_peer_fingerprint(dev);
        self.slide_screen_peers.iter().any(|entry| {
            let trimmed = entry.trim();
            !trimmed.is_empty()
                && (trimmed.eq_ignore_ascii_case(dev)
                    || fp.is_some_and(|f| trimmed.eq_ignore_ascii_case(f)))
        })
    }

    pub(crate) fn is_explicit_physical_peer(&self, device_id: &str) -> bool {
        let dev = device_id.trim();
        if dev.is_empty()
            || self.physical_screen_peers.is_empty()
            || self.is_explicit_slide_peer(dev)
        {
            return false;
        }
        let fp = self.resolve_peer_fingerprint(dev);
        self.physical_screen_peers.iter().any(|entry| {
            let trimmed = entry.trim();
            !trimmed.is_empty()
                && (trimmed.eq_ignore_ascii_case(dev)
                    || fp.is_some_and(|f| trimmed.eq_ignore_ascii_case(f)))
        })
    }

    /// Returns whether the peer identified by `device_id` is currently using virtual edge slide-in
    /// under the active workspace mode (Portable mode and dormant reachable peers always resolve to
    /// `SlideScreen`; WAN peers default to `SlideScreen` unless explicitly configured for
    /// `CrossingMode::Physical` in `Desk` mode).
    pub(crate) fn is_slide_screen(&self, device_id: &str) -> bool {
        let dev = device_id.trim();
        if dev.is_empty() || dev == self.local_id() {
            return false;
        }
        if self.is_portable_mode() {
            return true;
        }
        if let Some(peer) = self
            .connected_peers
            .iter()
            .find(|p| (p.connected || p.reachable) && p.device.id.as_str() == dev)
        {
            if !peer.connected || !peer.physical_capable {
                return true;
            }
            if self.is_explicit_slide_peer(dev) {
                return true;
            }
            if self.is_explicit_physical_peer(dev) {
                return peer.can_demote_to_physical
                    && peer.crossing_mode == CrossingMode::SlideScreen;
            }
            return peer.crossing_mode == CrossingMode::SlideScreen
                || peer.connection_path.is_wan();
        }
        self.is_configured_slide_screen(dev)
    }

    /// Returns the saved per-peer slide preference ignoring host-level `Portable` override.
    pub(crate) fn is_configured_slide_screen(&self, device_id: &str) -> bool {
        let dev = device_id.trim();
        if dev.is_empty() {
            return false;
        }
        if let Some(p) = self
            .connected_peers
            .iter()
            .find(|p| (p.connected || p.reachable) && p.device.id.as_str() == dev)
        {
            if !p.connected || !p.physical_capable {
                return true;
            }
            if self.is_explicit_slide_peer(dev) {
                return true;
            }
            if self.is_explicit_physical_peer(dev) {
                return false;
            }
            return p.configured_crossing_mode == CrossingMode::SlideScreen
                || p.connection_path.is_wan();
        }
        self.is_explicit_slide_peer(dev)
    }

    /// Returns `true` when `device_id` can be demoted in-place back to physical adjacent crossing
    /// ("放回原屏"): Desk mode + connected + physical-capable (LAN by default, or WAN explicitly
    /// configured for physical crossing).
    pub(crate) fn can_demote_to_physical(&self, device_id: &str) -> bool {
        if self.is_portable_mode() {
            return false;
        }
        self.connected_peers.iter().any(|p| {
            p.connected
                && p.device.id.as_str() == device_id
                && (p.can_demote_to_physical
                    || (p.physical_capable
                        && (!p.connection_path.is_wan()
                            || self.is_explicit_physical_peer(device_id))))
        })
    }

    /// Returns whether "适配本屏尺寸" is remembered ON for `device_id`.
    pub(crate) fn is_adaptive_resolution_peer(&self, device_id: &str) -> bool {
        let dev = device_id.trim();
        if dev.is_empty() || self.adaptive_resolution_peers.is_empty() {
            return false;
        }
        let fp = self
            .peer_fingerprints
            .get(dev)
            .map(String::as_str)
            .or_else(|| {
                self.connected_peers
                    .iter()
                    .find(|p| p.device.id.as_str() == dev)
                    .map(|p| p.fingerprint.as_str())
            })
            .map(str::trim)
            .filter(|s| !s.is_empty());
        self.adaptive_resolution_peers.iter().any(|entry| {
            let trimmed = entry.trim();
            !trimmed.is_empty()
                && (trimmed.eq_ignore_ascii_case(dev)
                    || fp.is_some_and(|f| trimmed.eq_ignore_ascii_case(f)))
        })
    }

    /// Formats compact connection path + RTT tooltip/telemetry copy per DESIGN.md.
    pub(crate) fn peer_path_tooltip(peer: &HubPeerSnapshot) -> String {
        if !peer.connected && !peer.reachable {
            return "当前离线".to_owned();
        }
        if !peer.connected && peer.reachable {
            return "跨网待机 · 按需接通".to_owned();
        }
        let (path_label, _) = Self::peer_path_info(peer);
        if peer.rtt_ms > 0.0 {
            format!("{path_label} · {}", format_rtt_ms(peer.rtt_ms))
        } else {
            path_label.to_owned()
        }
    }

    pub(crate) fn any_update_installing(&self) -> bool {
        self.updates
            .devices
            .iter()
            .any(|r| r.online && r.stage.is_installing())
    }

    pub(crate) fn sidebar_update(&self) -> Option<&str> {
        self.updates
            .local_notice(self.skipped_update_version.as_deref())
    }

    /// Looks up the WAN reachability state of a known personal member by fingerprint (case-insensitive).
    pub(crate) fn wan_peer_state(&self, fingerprint: &str) -> Option<&WanPeerState> {
        let lower = fingerprint.trim().to_ascii_lowercase();
        if lower.is_empty() {
            return None;
        }
        self.wan_peers.get(&lower).or_else(|| {
            self.wan_peers
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case(&lower))
                .map(|(_, v)| v)
        })
    }

    /// Returns `(path_label_zh, is_relay)` for a connected peer snapshot.
    pub(crate) fn peer_path_info(peer: &HubPeerSnapshot) -> (&'static str, bool) {
        (
            peer.connection_path.label_zh(),
            peer.connection_path.is_relay(),
        )
    }

    /// Unified AirDrop-style visibility mode combining listener state & strict pairing.
    pub(crate) fn visibility_mode(&self) -> &'static str {
        if !self.listening {
            "hidden"
        } else if self.require_trusted_pairing {
            "trusted_only"
        } else {
            "discoverable"
        }
    }

    /// Best-effort check for whether `cli_path` points to an existing executable on disk.
    pub(crate) fn cli_available(&self) -> bool {
        let p = Path::new(&self.cli_path);
        if p.is_absolute() || self.cli_path.contains(std::path::MAIN_SEPARATOR) {
            return p.is_file();
        }
        std::env::var_os("PATH").is_some_and(|paths| {
            std::env::split_paths(&paths).any(|dir| {
                let candidate = dir.join(&self.cli_path);
                candidate.is_file() || dir.join(format!("{}.exe", self.cli_path)).is_file()
            })
        })
    }
}

pub(crate) fn format_bytes(bytes: u64) -> String {
    const KIB: f64 = 1024.0;
    const MIB: f64 = 1024.0 * 1024.0;
    const GIB: f64 = 1024.0 * 1024.0 * 1024.0;
    let b = bytes as f64;
    if b >= GIB {
        format!("{:.2} GiB", b / GIB)
    } else if b >= MIB {
        format!("{:.1} MiB", b / MIB)
    } else if b >= KIB {
        format!("{:.1} KiB", b / KIB)
    } else {
        format!("{bytes} B")
    }
}

pub(crate) fn format_bitrate_kbps(kbps: u32) -> String {
    if kbps >= 1_000 {
        format!("{:.1} Mbps", f64::from(kbps) / 1000.0)
    } else {
        format!("{kbps} kbps")
    }
}

pub(crate) fn format_rtt_us(rtt_us: u64) -> String {
    let ms = (rtt_us as f64) / 1000.0;
    if ms < 10.0 {
        format!("{ms:.1} ms")
    } else {
        format!("{ms:.0} ms")
    }
}

pub(crate) fn format_rtt_ms(rtt_ms: f64) -> String {
    let ms = rtt_ms.max(0.0);
    if ms < 10.0 {
        format!("{ms:.1} ms")
    } else {
        format!("{ms:.0} ms")
    }
}

pub(crate) fn format_prep_us(prep_us: u64) -> String {
    if prep_us < 1_000 {
        format!("{prep_us} µs")
    } else {
        let ms = (prep_us as f64) / 1000.0;
        format!("{ms:.1} ms")
    }
}

pub(crate) fn format_time_hms(ts_ms: u64) -> String {
    let offset = LOCAL_TZ_OFFSET_SECS.load(Ordering::Relaxed);
    let unix_secs = i64::try_from(ts_ms / 1000).unwrap_or(0);
    let local_day_secs = (unix_secs.saturating_add(offset)).rem_euclid(86_400);
    let h = local_day_secs / 3600;
    let m = (local_day_secs % 3600) / 60;
    let s = local_day_secs % 60;
    format!("{h:02}:{m:02}:{s:02}")
}

pub(crate) fn parked_status_label(status: &str) -> &'static str {
    match status {
        "parked" => "等待接收",
        "receiving" => "正在接收",
        "completed" => "已完成",
        "failed" => "接收失败",
        _ => "待处理",
    }
}

pub(crate) fn mime_types_label(mimes: &[String]) -> String {
    if mimes.is_empty() {
        return "未知内容".to_owned();
    }
    let mut labels: Vec<&str> = Vec::new();
    for m in mimes {
        let lower = m.to_ascii_lowercase();
        let label = if lower.starts_with("image/") {
            "图片"
        } else if lower == "text/html" {
            "富文本"
        } else if lower.starts_with("text/") {
            "纯文本"
        } else {
            "文件/数据"
        };
        if !labels.contains(&label) {
            labels.push(label);
        }
    }
    labels.join(" / ")
}

pub(crate) fn command_outcome_label(outcome: &str) -> &'static str {
    match outcome {
        "completed" => "已执行",
        "timed_out" => "执行超时",
        "cancelled" => "已取消",
        "denied" => "权限被拒",
        "failed_to_start" => "启动失败",
        "disconnected_unknown" => "连接中断（结果未知）",
        _ => "状态未知",
    }
}

pub(crate) fn platform_label(platform: &str) -> &'static str {
    match platform.to_ascii_lowercase().as_str() {
        "macos" => "macOS",
        "windows" => "Windows",
        "linux" => "Linux",
        "android" => "Android",
        "ios" => "iOS",
        _ => "设备",
    }
}

pub(crate) fn platform_enum_label(platform: Option<Platform>) -> &'static str {
    match platform {
        Some(Platform::MacOs) => "macOS",
        Some(Platform::Windows) => "Windows",
        Some(Platform::Linux) => "Linux",
        Some(Platform::Android) => "Android",
        Some(Platform::Ios) => "iOS",
        None => "设备",
    }
}

#[cfg(test)]
pub(crate) fn test_hub_peer(
    device: DeviceInfo,
    fingerprint: impl Into<String>,
    origin_x_mm: f32,
    origin_y_mm: f32,
    connected: bool,
) -> HubPeerSnapshot {
    HubPeerSnapshot {
        native_file_drag: false,
        generation: 0,
        layout_conflict: false,
        screen_off: false,
        monitors: Vec::new(),
        device,
        fingerprint: fingerprint.into(),
        admission: None,
        origin_x_mm,
        origin_y_mm,
        rtt_ms: 1.0,
        remote_addr: String::new(),
        connected,
        connection_path: unbezel_transport::ConnectionPath::default(),
        reachable: connected,
        availability: if connected {
            unbezel_runtime::PeerAvailability::Online
        } else {
            unbezel_runtime::PeerAvailability::Offline
        },
        crossing_mode: CrossingMode::Physical,
        configured_crossing_mode: CrossingMode::Physical,
        physical_capable: connected,
        can_demote_to_physical: connected,
        seam_edge: None,
        is_bridged: false,
        displays: Vec::new(),
        supports_input_text: false,
        supports_wake_on_lan: false,
        wol_mac_addrs: Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use unbezel_proto::{DeviceCapabilities, DeviceId, DeviceInfo, DeviceRole, DisplaySpec, Platform};

    #[test]
    fn screen_layout_retains_offline_personal_peers_and_excludes_pocket_unpaired_and_paused() {
        let mut snap = AppSnapshot::default();
        for (id, role) in [
            ("desktop", DeviceRole::Control),
            ("android", DeviceRole::Control),
            ("phone", DeviceRole::Pocket),
            ("table", DeviceRole::Control),
            ("restricted", DeviceRole::Control),
            ("offline", DeviceRole::Control),
        ] {
            if id != "table" {
                snap.personal_devices
                    .push(unbezel_runtime::personal::PersonalDevice {
                        name: id.into(),
                        fingerprint: id.into(),
                        platform: Platform::Android,
                        paused: id == "restricted",
                    });
            }
            snap.connected_peers.push(test_hub_peer(
                DeviceInfo::new(
                    DeviceId::new(id),
                    id.to_owned(),
                    Platform::Android,
                    role,
                    DisplaySpec::from_diagonal_inches(1920, 1080, 6.0, 1.0),
                    DeviceCapabilities::desktop_full(),
                ),
                id,
                0.0,
                0.0,
                id != "offline",
            ));
        }
        let visible: Vec<_> = snap.screen_peers().map(|p| p.device.id.as_str()).collect();
        assert_eq!(visible, ["desktop", "android", "offline"]);
        assert_eq!(snap.connected_peers.len(), 6);
    }

    #[test]
    fn screen_position_overlaps_ignores_invisible_pocket_and_circle_peers() {
        let mut snap = AppSnapshot {
            local_device: Some(DeviceInfo::new(
                DeviceId::new("小丁"),
                "小丁",
                Platform::MacOs,
                DeviceRole::Control,
                DisplaySpec {
                    pixel_width: 1728,
                    pixel_height: 1117,
                    physical_width_mm: 344.24,
                    physical_height_mm: 222.52,
                    scale_factor: 2.0,
                },
                DeviceCapabilities::desktop_full(),
            )),
            ..AppSnapshot::default()
        };
        let specs = [
            (
                "superbia",
                "78CE-BA6D-5136",
                Platform::Windows,
                DeviceRole::Control,
                810.0,
                350.0,
                -810.0,
                -127.0,
            ),
            (
                "win",
                "4F7A-78F5-747D",
                Platform::Windows,
                DeviceRole::Pocket,
                797.0,
                334.0,
                344.24,
                -111.48,
            ),
            (
                "mac",
                "1189-F2B1-9EE7",
                Platform::MacOs,
                DeviceRole::Pocket,
                301.21,
                195.63,
                43.0,
                -196.0,
            ),
            (
                "android",
                "69BE-7719-F14B",
                Platform::Android,
                DeviceRole::Control,
                72.7,
                158.0,
                100.0,
                222.52,
            ),
        ];
        for (id, fp, platform, role, w, h, ox, oy) in specs {
            snap.personal_devices
                .push(unbezel_runtime::personal::PersonalDevice {
                    name: id.into(),
                    fingerprint: fp.into(),
                    platform,
                    paused: false,
                });
            let mut peer = test_hub_peer(
                DeviceInfo::new(
                    DeviceId::new(id),
                    id,
                    platform,
                    role,
                    DisplaySpec {
                        pixel_width: 1920,
                        pixel_height: 1080,
                        physical_width_mm: w,
                        physical_height_mm: h,
                        scale_factor: 1.0,
                    },
                    DeviceCapabilities::desktop_full(),
                ),
                fp,
                ox,
                oy,
                true,
            );
            peer.rtt_ms = 4.0;
            snap.connected_peers.push(peer);
        }

        // Moving Android to the right or top of Mac must succeed despite invisible Pocket peers.
        assert!(!snap.screen_position_overlaps("android", (344.24, 30.0)));
        assert!(!snap.screen_position_overlaps("android", (120.0, -158.0)));
        // Overlapping visible `superbia` on the left or local Mac must still be rejected.
        assert!(snap.screen_position_overlaps("android", (-100.0, 20.0)));
        assert!(snap.screen_position_overlaps("android", (100.0, 50.0)));
    }

    #[test]
    fn legacy_snapshot_cannot_authorize_a_screen_or_restore_grants() {
        let snap: AppSnapshot = serde_json::from_value(serde_json::json!({
            "trusted_fingerprints":{"old":"win"},
            "peer_profiles":{"old":{"relation":"personal"}}
        }))
        .unwrap();
        assert!(snap.personal_devices.is_empty());
        assert!(snap.personal_fingerprint("win").is_none());
    }

    #[test]
    fn format_bytes_human_readable() {
        assert_eq!(format_bytes(512), "512 B");
        assert_eq!(format_bytes(2048), "2.0 KiB");
        assert_eq!(format_bytes(5 * 1024 * 1024), "5.0 MiB");
        assert_eq!(format_bitrate_kbps(0), "0 kbps");
        assert_eq!(format_bitrate_kbps(640), "640 kbps");
        assert_eq!(format_bitrate_kbps(12_400), "12.4 Mbps");
        assert_eq!(format_rtt_us(400), "0.4 ms");
        assert_eq!(format_rtt_us(15_200), "15 ms");
    }

    #[test]
    fn command_outcome_and_visibility_labels_cover_all_states() {
        assert_eq!(command_outcome_label("completed"), "已执行");
        assert_eq!(command_outcome_label("timed_out"), "执行超时");
        assert_eq!(command_outcome_label("cancelled"), "已取消");
        assert_eq!(command_outcome_label("denied"), "权限被拒");
        assert_eq!(command_outcome_label("failed_to_start"), "启动失败");
        assert_eq!(
            command_outcome_label("disconnected_unknown"),
            "连接中断（结果未知）"
        );
        assert_eq!(command_outcome_label("unexpected_value"), "状态未知");

        let mut snap = AppSnapshot {
            listening: false,
            require_trusted_pairing: false,
            ..AppSnapshot::default()
        };
        assert_eq!(snap.visibility_mode(), "hidden");
        snap.listening = true;
        assert_eq!(snap.visibility_mode(), "discoverable");
        snap.require_trusted_pairing = true;
        assert_eq!(snap.visibility_mode(), "trusted_only");

        snap.listen_addr = Some("127.0.0.1:54466".to_owned());
        assert!(!snap.has_usable_listen_addr());

        snap.listen_addr = Some("0.0.0.0:54466".to_owned());
        assert!(!snap.has_usable_listen_addr());

        snap.listen_addr = Some("192.168.1.42:54466".to_owned());
        assert!(snap.has_usable_listen_addr());
    }

    #[test]
    fn is_slide_screen_matches_by_fingerprint_or_device_id() {
        let mut snap = AppSnapshot::default();
        snap.peer_fingerprints
            .insert("mac-pro".to_owned(), "AA11-BB22-CC33".to_owned());
        snap.slide_screen_peers = vec!["aa11-bb22-cc33".to_owned(), "fallback-pc".to_owned()];

        assert!(snap.is_slide_screen("mac-pro"));
        assert!(snap.is_slide_screen("fallback-pc"));
        assert!(!snap.is_slide_screen("other-device"));

        // Relayed WAN peers default to SlideScreen even when not in `slide_screen_peers`.
        let mut relayed_peer = test_hub_peer(
            DeviceInfo::new(
                DeviceId::new("wan-win"),
                "wan-win",
                Platform::Windows,
                DeviceRole::Control,
                DisplaySpec::from_diagonal_inches(1920, 1080, 24.0, 1.0),
                DeviceCapabilities::desktop_full(),
            ),
            "cc".repeat(32),
            350.0,
            0.0,
            true,
        );
        relayed_peer.generation = 1;
        relayed_peer.rtt_ms = 42.0;
        relayed_peer.remote_addr = "168.107.59.157:44780".into();
        relayed_peer.connection_path = unbezel_transport::ConnectionPath::Relay {
            udp_addr: "168.107.59.157:44780".parse().unwrap(),
            circuit_id: 99,
        };
        relayed_peer.crossing_mode = CrossingMode::SlideScreen;
        relayed_peer.physical_capable = false;
        relayed_peer.can_demote_to_physical = false;
        assert_eq!(AppSnapshot::peer_path_info(&relayed_peer), ("中继转发", true));
        let mut p2p_peer = relayed_peer.clone();
        p2p_peer.connection_path = unbezel_transport::ConnectionPath::DirectWan;
        assert_eq!(AppSnapshot::peer_path_info(&p2p_peer), ("P2P 直连", false));
        let mut p2p_snap = AppSnapshot::default();
        p2p_snap.connected_peers.push(p2p_peer);
        assert!(p2p_snap.is_slide_screen("wan-win"));
        snap.connected_peers.push(relayed_peer);
        assert!(snap.is_slide_screen("wan-win"));

        // Explicit `physical_screen_peers` overrides the WAN SlideScreen default in Desk mode
        // when the connected WAN desktop peer is `physical_capable`, and unlocks `can_demote_to_physical`.
        snap.connected_peers[0].physical_capable = true;
        snap.connected_peers[0].crossing_mode = CrossingMode::Physical;
        snap.connected_peers[0].configured_crossing_mode = CrossingMode::Physical;
        assert!(
            snap.is_slide_screen("wan-win"),
            "unconfigured WAN peer must still default to SlideScreen"
        );
        assert!(!snap.can_demote_to_physical("wan-win"));

        snap.physical_screen_peers = vec!["cc".repeat(32)];
        assert!(!snap.is_slide_screen("wan-win"));
        assert!(!snap.is_configured_slide_screen("wan-win"));
        assert!(snap.can_demote_to_physical("wan-win"));

        // Host-level Portable mode still overrides explicit physical peers to SlideScreen.
        snap.workspace_mode = crate::config::WorkspaceModePref::Portable;
        assert!(snap.is_slide_screen("wan-win"));
        assert!(!snap.can_demote_to_physical("wan-win"));
    }

    #[test]
    fn layout_position_overlaps_enforces_2d_rects_including_stacked_and_offline_peers() {
        let local = DeviceInfo::new(
            DeviceId::new("local"),
            "Local",
            Platform::MacOs,
            DeviceRole::Control,
            DisplaySpec::from_diagonal_inches(2880, 1800, 14.2, 2.0),
            DeviceCapabilities::desktop_full(),
        );
        let lw = local.display.physical_width_mm;

        let mk_peer = |id: &str, ox: f32, oy: f32, connected: bool| {
            let mut p = test_hub_peer(
                DeviceInfo::new(
                    DeviceId::new(id),
                    id,
                    Platform::Windows,
                    DeviceRole::Control,
                    DisplaySpec::from_diagonal_inches(1920, 1080, 14.0, 1.0),
                    DeviceCapabilities::desktop_full(),
                ),
                format!("fp-{id}"),
                ox,
                oy,
                connected,
            );
            p.crossing_mode = CrossingMode::SlideScreen;
            p
        };

        // Two peers stacked vertically along the Right edge in global 2D coordinates (one offline).
        let peer_a = mk_peer("PeerA", lw, -80.0, true);
        let ph = peer_a.device.display.physical_height_mm;
        let peer_b = mk_peer("PeerB", lw, -80.0 + ph, false);
        let peer_c = mk_peer("PeerC", -310.0, 0.0, true);
        let peers = vec![peer_a, peer_b, peer_c];

        // Dropping PeerC on top of online PeerA or offline PeerB MUST be blocked.
        assert!(layout_position_overlaps(
            &local,
            &peers,
            "PeerC",
            (lw, -80.0)
        ));
        assert!(layout_position_overlaps(
            &local,
            &peers,
            "PeerC",
            (lw, -80.0 + ph)
        ));
        // Dropping PeerC on the free Left edge succeeds cleanly.
        let cw = peers[2].device.display.physical_width_mm;
        assert!(!layout_position_overlaps(
            &local,
            &peers,
            "PeerC",
            (-cw, 0.0)
        ));
    }
}
