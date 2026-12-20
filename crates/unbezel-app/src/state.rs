//! Typed UI state snapshots, event payloads, and formatting utilities for the
//! pure-Rust CPUI desktop frontend.

use std::{
    collections::HashMap,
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

use serde::Deserialize;
use unbezel_platform::WindowsElevatedInputStatus;
use unbezel_proto::{
    APP_VERSION, ActivityRecord, CirclePreset, ControlLeaseInfo, DeviceInfo, DeviceMode,
    DeviceUpdateStatus, PROTOCOL_VERSION, PeerAccessPolicy, PeerRelation, PermissionPolicy,
    Platform, UpdateStage,
};
use unbezel_runtime::{CallerRecord, HubPeerSnapshot, SshHostEntry};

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
    pub(crate) id: String,
    pub(crate) name: String,
    pub(crate) platform: String,
    pub(crate) fingerprint: String,
    pub(crate) addr: String,
    pub(crate) addrs: Vec<String>,
    pub(crate) protocol_version: u16,
    pub(crate) app_version: String,
    pub(crate) owner_label: String,
    pub(crate) space_fp: String,
    pub(crate) device_mode: DeviceMode,
    pub(crate) circle_ids: Vec<String>,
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
    pub(crate) owner_label: String,
    pub(crate) suggested_relation: PeerRelation,
    pub(crate) suggested_circles: Vec<String>,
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
pub(crate) struct CircleInfo {
    pub(crate) circle_id: String,
    pub(crate) name: String,
    pub(crate) preset: CirclePreset,
    pub(crate) created_at_ms: u64,
    pub(crate) expires_at_ms: Option<u64>,
    pub(crate) member_spaces: Vec<unbezel_proto::AuthorizedSpace>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub(crate) struct PeerProfileInfo {
    pub(crate) device_id: String,
    pub(crate) relation: PeerRelation,
    pub(crate) owner_label: String,
    pub(crate) space_fp: String,
    pub(crate) granted_circles: Vec<String>,
    pub(crate) policy: PeerAccessPolicy,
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

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub(crate) struct AppSnapshot {
    pub(crate) os: String,
    pub(crate) app_version: String,
    pub(crate) protocol_version: u16,
    pub(crate) version_mismatches: Vec<VersionMismatchNotice>,
    pub(crate) local_device: Option<DeviceInfo>,
    pub(crate) fingerprint: String,
    pub(crate) owner_label: String,
    pub(crate) space_fp: String,
    pub(crate) device_mode: DeviceMode,
    pub(crate) circles: Vec<CircleInfo>,
    pub(crate) peer_profiles: HashMap<String, PeerProfileInfo>,
    pub(crate) control_lease: ControlLeaseInfo,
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
    pub(crate) ctl_port: u16,
    pub(crate) control_file: String,
    pub(crate) cli_path: String,
    pub(crate) inbox_dir: String,
    pub(crate) mode: String,
    pub(crate) listening: bool,
    pub(crate) listen_addr: Option<String>,
    pub(crate) listen_error: Option<String>,
    pub(crate) connecting_count: usize,
    pub(crate) connected_peers: Vec<HubPeerSnapshot>,
    pub(crate) connected_rtt_ms: Option<f64>,
    pub(crate) peer_fingerprints: HashMap<String, String>,
    pub(crate) trusted_fingerprints: HashMap<String, String>,
    pub(crate) revoked_fingerprints: Vec<String>,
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
    pub(crate) peer_updates: HashMap<String, DeviceUpdateStatus>,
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
            fingerprint: String::new(),
            owner_label: "我".to_owned(),
            space_fp: String::new(),
            device_mode: DeviceMode::Personal,
            circles: Vec::new(),
            peer_profiles: HashMap::new(),
            control_lease: ControlLeaseInfo::default(),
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
            ctl_port: 0,
            control_file: String::new(),
            cli_path: "unbezel-cli".to_owned(),
            inbox_dir: String::new(),
            mode: "idle".to_owned(),
            listening: false,
            listen_addr: None,
            listen_error: None,
            connecting_count: 0,
            connected_peers: Vec::new(),
            connected_rtt_ms: None,
            peer_fingerprints: HashMap::new(),
            trusted_fingerprints: HashMap::new(),
            revoked_fingerprints: Vec::new(),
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
            peer_updates: HashMap::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct FileRecipient {
    pub(crate) id: String,
    pub(crate) fingerprint: String,
}

impl AppSnapshot {
    pub(crate) fn automatic_drawer_edge(&self) -> Option<unbezel_proto::Edge> {
        if self.local_device.is_none()
            || self.circles.is_empty()
            || self.table_drawer_mode == crate::config::DrawerMode::Off
        {
            return None;
        }
        crate::table_drawer::parse_drawer_edge(&self.table_drawer_edge)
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
            peer.connected && peer.device.id.as_str() == id && peer.device.capabilities.edge_shelf
        })?;
        let key = self.peer_fingerprints.get(id).unwrap_or(&peer.fingerprint);
        (!key.is_empty()).then(|| FileRecipient {
            id: id.to_owned(),
            fingerprint: key.clone(),
        })
    }

    /// Only input-capable peers belong to the physical desk. File targets and the
    /// security panel still use the complete list of authenticated connections.
    pub(crate) fn screen_peers(&self) -> impl Iterator<Item = &HubPeerSnapshot> {
        self.connected_peers
            .iter()
            .filter(|peer| self.is_screen_peer(peer))
    }

    pub(crate) fn profile_for_peer(&self, peer: &HubPeerSnapshot) -> Option<&PeerProfileInfo> {
        let fp = self
            .peer_fingerprints
            .get(peer.device.id.as_str())
            .map_or(peer.fingerprint.as_str(), String::as_str);
        self.peer_profiles.get(&fp.to_ascii_uppercase())
    }

    pub(crate) fn is_screen_peer(&self, peer: &HubPeerSnapshot) -> bool {
        peer.connected
            && peer.device.role.accepts_edge_crossing()
            && self.profile_for_peer(peer).is_none_or(|profile| {
                profile.relation != PeerRelation::CircleMember && profile.policy.input_control
            })
    }

    pub(crate) fn peer_relation(&self, device_id: &str) -> PeerRelation {
        self.peer_fingerprints
            .get(device_id)
            .and_then(|fp| self.peer_profiles.get(fp))
            .map_or(PeerRelation::Personal, |p| p.relation)
    }

    pub(crate) fn is_peer_personal(&self, device_id: &str) -> bool {
        self.peer_relation(device_id) == PeerRelation::Personal
    }

    /// Returns the highest known available release version across local and connected personal peers.
    pub(crate) fn latest_available_version(&self) -> Option<String> {
        let mut best: Option<semver::Version> = None;
        let mut consider = |v: Option<&str>| {
            if let Some(raw) = v
                && let Ok(parsed) =
                    semver::Version::parse(raw.trim().trim_start_matches(['v', 'V']))
                && best.as_ref().is_none_or(|b| parsed > *b)
            {
                best = Some(parsed);
            }
        };
        consider(self.local_update.available_version.as_deref());
        for peer in &self.connected_peers {
            let id = peer.device.id.as_str();
            if self.is_peer_personal(id)
                && let Some(st) = self.peer_updates.get(id)
            {
                consider(st.available_version.as_deref());
                consider(Some(st.current_version.as_str()));
            }
        }
        let local_cur = semver::Version::parse(
            self.local_update
                .current_version
                .trim()
                .trim_start_matches(['v', 'V']),
        )
        .ok();
        match (best, local_cur) {
            (Some(b), Some(cur)) if b > cur => Some(b.to_string()),
            (Some(b), _) => {
                // Even if local is already at `b`, check if any connected personal peer is behind `b`.
                let any_peer_behind = self.connected_peers.iter().any(|p| {
                    let id = p.device.id.as_str();
                    self.is_peer_personal(id)
                        && self.peer_updates.get(id).is_some_and(|st| {
                            st.available_version.is_some()
                                || semver::Version::parse(
                                    st.current_version.trim().trim_start_matches(['v', 'V']),
                                )
                                .is_ok_and(|pv| pv < b)
                        })
                });
                if any_peer_behind {
                    Some(b.to_string())
                } else {
                    None
                }
            }
            _ => None,
        }
    }

    /// Counts how many personal-space devices (including local) currently have an update available.
    pub(crate) fn upgradable_device_count(&self) -> usize {
        let latest = self.latest_available_version();
        let mut count = usize::from(self.local_update.available_version.is_some());
        for peer in &self.connected_peers {
            let id = peer.device.id.as_str();
            if !self.is_peer_personal(id) {
                continue;
            }
            if let Some(st) = self.peer_updates.get(id) {
                let behind = st.available_version.is_some()
                    || latest.as_deref().is_some_and(|lv| {
                        crate::updater::is_newer_version(&st.current_version, lv)
                    });
                if behind && st.self_update_supported {
                    count += 1;
                }
            }
        }
        count
    }

    /// Returns `true` if local or any currently connected personal peer is actively checking/downloading/installing.
    pub(crate) fn any_update_busy(&self) -> bool {
        if self.local_update.stage.is_busy() {
            return true;
        }
        self.connected_peers.iter().any(|peer| {
            let id = peer.device.id.as_str();
            self.is_peer_personal(id)
                && self
                    .peer_updates
                    .get(id)
                    .is_some_and(|st| st.stage.is_busy())
        })
    }

    /// Returns `true` if any active update work beyond silent checking (download/verify/install/restart) is running.
    pub(crate) fn any_update_installing(&self) -> bool {
        let is_active_install = |stage: UpdateStage| {
            matches!(
                stage,
                UpdateStage::Downloading
                    | UpdateStage::Verifying
                    | UpdateStage::Installing
                    | UpdateStage::Restarting
            )
        };
        if is_active_install(self.local_update.stage) {
            return true;
        }
        self.connected_peers.iter().any(|peer| {
            let id = peer.device.id.as_str();
            self.is_peer_personal(id)
                && self
                    .peer_updates
                    .get(id)
                    .is_some_and(|st| is_active_install(st.stage))
        })
    }

    /// The sidebar only advertises releases that can be installed and haven't been skipped.
    pub(crate) fn sidebar_update(&self) -> Option<(String, usize)> {
        let version = self.latest_available_version()?;
        if self.skipped_update_version.as_deref() == Some(version.as_str()) {
            return None;
        }
        let count = self.upgradable_device_count();
        (count > 0).then_some((version, count))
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

pub(crate) const fn relation_label(rel: PeerRelation) -> &'static str {
    match rel {
        PeerRelation::Personal => "我的设备",
        PeerRelation::SharedDevice => "允许跨屏",
        PeerRelation::CircleMember => "不共享键鼠",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn screen_layout_excludes_pocket_table_only_disconnected_and_input_disabled_peers() {
        use unbezel_proto::{
            DeviceCapabilities, DeviceId, DeviceInfo, DeviceRole, DisplaySpec, Platform,
        };
        let mut snap = AppSnapshot::default();
        for (id, role, relation) in [
            ("desktop", DeviceRole::Control, PeerRelation::Personal),
            ("android", DeviceRole::Control, PeerRelation::SharedDevice),
            ("phone", DeviceRole::Pocket, PeerRelation::Personal),
            ("table", DeviceRole::Control, PeerRelation::CircleMember),
            ("restricted", DeviceRole::Control, PeerRelation::Personal),
            ("offline", DeviceRole::Control, PeerRelation::Personal),
        ] {
            let mut policy = PeerAccessPolicy::for_relation(relation);
            policy.input_control = id != "restricted";
            snap.peer_profiles.insert(
                id.to_ascii_uppercase(),
                PeerProfileInfo {
                    relation,
                    policy,
                    ..Default::default()
                },
            );
            snap.connected_peers.push(HubPeerSnapshot {
                device: DeviceInfo::new(
                    DeviceId::new(id),
                    id.to_owned(),
                    Platform::Android,
                    role,
                    DisplaySpec::from_diagonal_inches(1920, 1080, 6.0, 1.0),
                    DeviceCapabilities::desktop_full(),
                ),
                fingerprint: id.to_owned(),
                origin_x_mm: 0.0,
                origin_y_mm: 0.0,
                rtt_ms: 1.0,
                remote_addr: String::new(),
                connected: id != "offline",
            });
        }
        let visible: Vec<_> = snap.screen_peers().map(|p| p.device.id.as_str()).collect();
        assert_eq!(visible, ["desktop", "android"]);
        assert_eq!(snap.connected_peers.len(), 6);
    }

    #[test]
    fn format_bytes_human_readable() {
        assert_eq!(format_bytes(512), "512 B");
        assert_eq!(format_bytes(2048), "2.0 KiB");
        assert_eq!(format_bytes(5 * 1024 * 1024), "5.0 MiB");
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
}
