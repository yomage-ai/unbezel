//! Typed UI state snapshots, event payloads, offline ISO/IEC 18004 QR generator,
//! and formatting utilities for the pure-Rust CPUI desktop frontend.

use std::collections::HashMap;

use serde::Deserialize;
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
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub(crate) struct CircleInfo {
    pub(crate) circle_id: String,
    pub(crate) name: String,
    pub(crate) preset: CirclePreset,
    pub(crate) created_at_ms: u64,
    pub(crate) expires_at_ms: Option<u64>,
    pub(crate) invite_code: String,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub(crate) struct PeerProfileInfo {
    pub(crate) device_id: String,
    pub(crate) relation: PeerRelation,
    pub(crate) owner_label: String,
    pub(crate) space_fp: String,
    pub(crate) policy: PeerAccessPolicy,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub(crate) struct SharedTableItemInfo {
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
    pub(crate) space_invite_code: String,
    pub(crate) device_mode: DeviceMode,
    pub(crate) circles: Vec<CircleInfo>,
    pub(crate) peer_profiles: HashMap<String, PeerProfileInfo>,
    pub(crate) control_lease: ControlLeaseInfo,
    pub(crate) shared_table_items: Vec<SharedTableItemInfo>,
    pub(crate) lan_ip: String,
    pub(crate) peer_side: String,
    pub(crate) allow_agent: bool,
    pub(crate) edge_dwell_ms: u64,
    pub(crate) auto_listen: bool,
    pub(crate) minimize_to_tray: bool,
    pub(crate) theme: String,
    pub(crate) file_target_device_id: Option<String>,
    pub(crate) ctl_port: u16,
    pub(crate) control_file: String,
    pub(crate) cli_path: String,
    pub(crate) inbox_dir: String,
    pub(crate) mode: String,
    pub(crate) listening: bool,
    pub(crate) listen_addr: Option<String>,
    pub(crate) connecting_count: usize,
    pub(crate) connected_peers: Vec<HubPeerSnapshot>,
    pub(crate) connected_rtt_ms: Option<f64>,
    pub(crate) peer_fingerprints: HashMap<String, String>,
    pub(crate) trusted_fingerprints: HashMap<String, String>,
    pub(crate) revoked_fingerprints: Vec<String>,
    pub(crate) require_trusted_pairing: bool,
    pub(crate) permission_policy: PermissionPolicy,
    pub(crate) ssh_hosts: Vec<SshHostEntry>,
    pub(crate) callers: Vec<CallerRecord>,
    pub(crate) activity_records: Vec<ActivityRecord>,
    pub(crate) pending_inbound: Vec<PendingInboundInfo>,
    pub(crate) active_focus: String,
    pub(crate) focus_reason: String,
    pub(crate) discovered_peers: Vec<DiscoveredPeerInfo>,
    pub(crate) last_offer: Option<ClipboardOfferInfo>,
    pub(crate) parked_shelf: Vec<ParkedShelfInfo>,
    pub(crate) shelf_files: Vec<ShelfFileInfo>,
    pub(crate) recent_logs: Vec<LogEntryInfo>,
    pub(crate) permissions: PermissionsSnapshot,
    pub(crate) auto_check_updates: bool,
    pub(crate) allow_remote_update: bool,
    pub(crate) update_manifest_url: String,
    pub(crate) skipped_update_version: Option<String>,
    pub(crate) local_update: DeviceUpdateStatus,
    pub(crate) peer_updates: HashMap<String, DeviceUpdateStatus>,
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
            space_invite_code: String::new(),
            device_mode: DeviceMode::Personal,
            circles: Vec::new(),
            peer_profiles: HashMap::new(),
            control_lease: ControlLeaseInfo::default(),
            shared_table_items: Vec::new(),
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
            theme: "auto".to_owned(),
            file_target_device_id: None,
            ctl_port: 0,
            control_file: String::new(),
            cli_path: "unbezel-cli".to_owned(),
            inbox_dir: String::new(),
            mode: "idle".to_owned(),
            listening: false,
            listen_addr: None,
            connecting_count: 0,
            connected_peers: Vec::new(),
            connected_rtt_ms: None,
            peer_fingerprints: HashMap::new(),
            trusted_fingerprints: HashMap::new(),
            revoked_fingerprints: Vec::new(),
            require_trusted_pairing: false,
            permission_policy: PermissionPolicy::default(),
            ssh_hosts: Vec::new(),
            callers: Vec::new(),
            activity_records: Vec::new(),
            pending_inbound: Vec::new(),
            active_focus: String::new(),
            focus_reason: String::new(),
            discovered_peers: Vec::new(),
            last_offer: None,
            parked_shelf: Vec::new(),
            shelf_files: Vec::new(),
            recent_logs: Vec::new(),
            permissions: PermissionsSnapshot::default(),
            auto_check_updates: true,
            allow_remote_update: true,
            update_manifest_url: String::new(),
            skipped_update_version: None,
            local_update: DeviceUpdateStatus::default(),
            peer_updates: HashMap::new(),
        }
    }
}

impl AppSnapshot {
    pub(crate) fn local_id(&self) -> &str {
        self.local_device
            .as_ref()
            .map_or("本机", |d| d.id.as_str())
    }

    pub(crate) fn mcp_config_json(&self) -> String {
        let escaped = self.cli_path.replace('\\', "\\\\").replace('"', "\\\"");
        format!(
            "{{\n  \"mcpServers\": {{\n    \"unbezel\": {{\n      \"command\": \"{escaped}\",\n      \"args\": [\"mcp\"]\n    }}\n  }}\n}}"
        )
    }

    pub(crate) fn qr_uri(&self) -> Option<String> {
        let addr = self.listen_addr.as_deref()?;
        Some(build_qr_uri(addr, self.local_id(), &self.fingerprint))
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
                && let Ok(parsed) = semver::Version::parse(raw.trim().trim_start_matches(['v', 'V']))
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

    /// Returns `true` if local or any connected personal peer is actively checking/downloading/installing.
    pub(crate) fn any_update_busy(&self) -> bool {
        if self.local_update.stage.is_busy() {
            return true;
        }
        self.peer_updates
            .values()
            .any(|st| st.stage.is_busy())
    }

    /// Returns `true` when the global update banner should be displayed.
    pub(crate) fn should_show_update_banner(&self) -> bool {
        if self.any_update_busy()
            || matches!(
                self.local_update.stage,
                UpdateStage::Installing | UpdateStage::Restarting
            )
        {
            return true;
        }
        let Some(ver) = self.latest_available_version() else {
            return false;
        };
        if self.upgradable_device_count() == 0 {
            return false;
        }
        self.skipped_update_version.as_deref() != Some(ver.as_str())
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
    let secs = (ts_ms / 1000) % 86_400;
    let h = (secs / 3600) % 24;
    let m = (secs % 3600) / 60;
    let s = secs % 60;
    format!("{h:02}:{m:02}:{s:02}")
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
        PeerRelation::SharedDevice => "共享设备",
        PeerRelation::CircleMember => "共享圈成员（仅茶几）",
    }
}

pub(crate) const fn device_mode_label(mode: DeviceMode) -> &'static str {
    match mode {
        DeviceMode::Personal => "个人设备",
        DeviceMode::Shared => "共享设备",
    }
}

pub(crate) const fn circle_preset_label(preset: CirclePreset) -> &'static str {
    match preset {
        CirclePreset::Home => "家庭",
        CirclePreset::Team => "团队",
        CirclePreset::Guest => "临时桌",
    }
}

fn percent_encode_component(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for b in input.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            use std::fmt::Write as _;
            let _ = write!(out, "%{b:02X}");
        }
    }
    out
}

fn trim_utf8_bytes(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

pub(crate) fn build_qr_uri(listen_addr: &str, device_id: &str, fp: &str) -> String {
    let base = format!("unbezel://{listen_addr}");
    let fp_part = if fp.is_empty() {
        String::new()
    } else {
        format!("fp={}", percent_encode_component(fp))
    };
    let short_id = trim_utf8_bytes(device_id, 18);
    let full = if fp_part.is_empty() {
        format!("{base}?id={}", percent_encode_component(short_id))
    } else {
        format!(
            "{base}?id={}&{fp_part}",
            percent_encode_component(short_id)
        )
    };
    if full.len() <= 132 {
        full
    } else if fp_part.is_empty() {
        base
    } else {
        format!("{base}?{fp_part}")
    }
}

/// Pure-Rust offline ISO/IEC 18004 QR Code matrix (Byte mode, ECC-L, Version 1..6).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct QrMatrix {
    pub(crate) size: usize,
    pub(crate) modules: Vec<bool>,
}

impl QrMatrix {
    #[allow(clippy::too_many_lines, clippy::cast_possible_wrap)]
    pub(crate) fn encode(text: &str) -> Option<Self> {
        struct QrSpec {
            size: usize,
            data_cw: usize,
            ec_cw: usize,
            blocks: usize,
            align: &'static [usize],
        }
        const SPECS: [QrSpec; 6] = [
            QrSpec { size: 21, data_cw: 19, ec_cw: 7, blocks: 1, align: &[] },
            QrSpec { size: 25, data_cw: 34, ec_cw: 10, blocks: 1, align: &[6, 18] },
            QrSpec { size: 29, data_cw: 55, ec_cw: 15, blocks: 1, align: &[6, 22] },
            QrSpec { size: 33, data_cw: 80, ec_cw: 20, blocks: 1, align: &[6, 26] },
            QrSpec { size: 37, data_cw: 108, ec_cw: 26, blocks: 1, align: &[6, 30] },
            QrSpec { size: 41, data_cw: 136, ec_cw: 18, blocks: 2, align: &[6, 34] },
        ];

        let bytes = text.as_bytes();
        let spec = SPECS.iter().find(|s| bytes.len() + 2 <= s.data_cw)?;

        let mut bits: Vec<u8> = Vec::with_capacity(spec.data_cw * 8);
        let push_bits = |bits: &mut Vec<u8>, val: usize, len: usize| {
            for i in (0..len).rev() {
                bits.push(((val >> i) & 1) as u8);
            }
        };
        push_bits(&mut bits, 0b0100, 4);
        push_bits(&mut bits, bytes.len(), 8);
        for &b in bytes {
            push_bits(&mut bits, usize::from(b), 8);
        }
        let rem = (spec.data_cw * 8).saturating_sub(bits.len()).min(4);
        push_bits(&mut bits, 0, rem);
        while !bits.len().is_multiple_of(8) {
            bits.push(0);
        }

        let mut cw: Vec<u8> = Vec::with_capacity(spec.data_cw);
        for chunk in bits.as_chunks::<8>().0 {
            let mut v = 0u8;
            for &bit in chunk {
                v = (v << 1) | bit;
            }
            cw.push(v);
        }
        let mut pad_idx = 0usize;
        while cw.len() < spec.data_cw {
            cw.push(if pad_idx.is_multiple_of(2) { 0xEC } else { 0x11 });
            pad_idx += 1;
        }

        let block_len = spec.data_cw / spec.blocks;
        let mut data_blocks = Vec::with_capacity(spec.blocks);
        let mut ec_blocks = Vec::with_capacity(spec.blocks);
        for b in 0..spec.blocks {
            let slice = &cw[b * block_len..(b + 1) * block_len];
            data_blocks.push(slice.to_vec());
            ec_blocks.push(rs_remainder(slice, spec.ec_cw));
        }
        let mut stream = Vec::with_capacity(spec.data_cw + spec.blocks * spec.ec_cw);
        for i in 0..block_len {
            for blk in &data_blocks {
                stream.push(blk[i]);
            }
        }
        for i in 0..spec.ec_cw {
            for blk in &ec_blocks {
                stream.push(blk[i]);
            }
        }

        let n = spec.size;
        let mut mat = vec![0i8; n * n];
        let mut func = vec![false; n * n];
        let set_fn = |mat: &mut [i8], func: &mut [bool], r: isize, c: isize, dark: bool| {
            if r >= 0 && r < n as isize && c >= 0 && c < n as isize {
                let idx = (r as usize) * n + (c as usize);
                mat[idx] = if dark { 1 } else { -1 };
                func[idx] = true;
            }
        };
        let draw_finder = |mat: &mut [i8], func: &mut [bool], r0: isize, c0: isize| {
            for r in -1..=7 {
                for c in -1..=7 {
                    let dark = (0..=6).contains(&r)
                        && (0..=6).contains(&c)
                        && (r == 0
                            || r == 6
                            || c == 0
                            || c == 6
                            || ((2..=4).contains(&r) && (2..=4).contains(&c)));
                    set_fn(mat, func, r0 + r, c0 + c, dark);
                }
            }
        };
        draw_finder(&mut mat, &mut func, 0, 0);
        draw_finder(&mut mat, &mut func, 0, (n - 7) as isize);
        draw_finder(&mut mat, &mut func, (n - 7) as isize, 0);
        for i in 8..(n - 8) {
            let dark = i.is_multiple_of(2);
            set_fn(&mut mat, &mut func, 6, i as isize, dark);
            set_fn(&mut mat, &mut func, i as isize, 6, dark);
        }
        set_fn(&mut mat, &mut func, (n - 8) as isize, 8, true);
        for &r in spec.align {
            for &c in spec.align {
                if (r < 9 && (c < 9 || c > n - 10)) || (r > n - 10 && c < 9) {
                    continue;
                }
                for dr in -2..=2_isize {
                    for dc in -2..=2_isize {
                        let dark = dr.abs().max(dc.abs()) != 1;
                        set_fn(&mut mat, &mut func, r as isize + dr, c as isize + dc, dark);
                    }
                }
            }
        }
        for i in 0..9 {
            func[8 * n + i] = true;
            func[i * n + 8] = true;
        }
        for i in 0..8 {
            func[8 * n + (n - 1 - i)] = true;
            func[(n - 1 - i) * n + 8] = true;
        }

        let mut data_bits = Vec::with_capacity(stream.len() * 8);
        for b in stream {
            for i in (0..8).rev() {
                data_bits.push((b >> i) & 1);
            }
        }
        let mut bi = 0usize;
        let mut up = true;
        let mut col = (n - 1) as isize;
        while col > 0 {
            if col == 6 {
                col -= 1;
            }
            for i in 0..n {
                let row = if up { n - 1 - i } else { i };
                for dc in 0..2_isize {
                    let c = (col - dc) as usize;
                    let idx = row * n + c;
                    if !func[idx] {
                        let bit = data_bits.get(bi).copied().unwrap_or(0);
                        bi += 1;
                        let mask = u8::from((row + c).is_multiple_of(2));
                        mat[idx] = if (bit ^ mask) != 0 { 1 } else { -1 };
                    }
                }
            }
            up = !up;
            col -= 2;
        }

        let fmt: u16 = 0x77C4;
        let coords1 = [
            (8, 0),
            (8, 1),
            (8, 2),
            (8, 3),
            (8, 4),
            (8, 5),
            (8, 7),
            (8, 8),
            (7, 8),
            (5, 8),
            (4, 8),
            (3, 8),
            (2, 8),
            (1, 8),
            (0, 8),
        ];
        let coords2 = [
            (n - 1, 8),
            (n - 2, 8),
            (n - 3, 8),
            (n - 4, 8),
            (n - 5, 8),
            (n - 6, 8),
            (n - 7, 8),
            (8, n - 8),
            (8, n - 7),
            (8, n - 6),
            (8, n - 5),
            (8, n - 4),
            (8, n - 3),
            (8, n - 2),
            (8, n - 1),
        ];
        for i in 0..15 {
            let dark = if ((fmt >> (14 - i)) & 1) != 0 { 1 } else { -1 };
            mat[coords1[i].0 * n + coords1[i].1] = dark;
            mat[coords2[i].0 * n + coords2[i].1] = dark;
        }

        Some(Self {
            size: n,
            modules: mat.into_iter().map(|v| v == 1).collect(),
        })
    }

    pub(crate) fn get(&self, row: usize, col: usize) -> bool {
        self.modules
            .get(row * self.size + col)
            .copied()
            .unwrap_or(false)
    }
}

fn rs_remainder(data: &[u8], ec_len: usize) -> Vec<u8> {
    let mut gf_exp = [0u8; 512];
    let mut gf_log = [0u8; 256];
    let mut x = 1u16;
    for (i, slot) in gf_exp.iter_mut().enumerate().take(255) {
        *slot = x as u8;
        gf_log[x as usize] = i as u8;
        x <<= 1;
        if (x & 0x100) != 0 {
            x ^= 0x11D;
        }
    }
    for i in 255..512 {
        gf_exp[i] = gf_exp[i - 255];
    }
    let gf_mul = |a: u8, b: u8| -> u8 {
        if a == 0 || b == 0 {
            0
        } else {
            gf_exp[usize::from(gf_log[usize::from(a)]) + usize::from(gf_log[usize::from(b)])]
        }
    };

    let mut poly = vec![1u8];
    for &f in gf_exp.iter().take(ec_len) {
        let mut next = vec![0u8; poly.len() + 1];
        for (j, &g) in poly.iter().enumerate() {
            next[j] ^= g;
            next[j + 1] ^= gf_mul(g, f);
        }
        poly = next;
    }

    let mut res = vec![0u8; ec_len];
    for &b in data {
        let factor = b ^ res[0];
        res.rotate_left(1);
        res[ec_len - 1] = 0;
        for i in 0..ec_len {
            res[i] ^= gf_mul(poly[i + 1], factor);
        }
    }
    res
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn qr_matrix_encodes_unbezel_uri() {
        let uri = build_qr_uri("192.168.1.42:54466", "macbook-pro", "AB12-CD34-EF56");
        assert!(uri.starts_with("unbezel://192.168.1.42:54466?"));
        let qr = QrMatrix::encode(&uri).expect("QR should encode valid URI");
        assert!(qr.size >= 21 && qr.size <= 41);
        // Top-left finder pattern corner is always dark
        assert!(qr.get(0, 0));
        assert!(qr.get(0, 6));
        assert!(qr.get(6, 0));
    }

    #[test]
    fn format_bytes_human_readable() {
        assert_eq!(format_bytes(512), "512 B");
        assert_eq!(format_bytes(2048), "2.0 KiB");
        assert_eq!(format_bytes(5 * 1024 * 1024), "5.0 MiB");
    }
}

