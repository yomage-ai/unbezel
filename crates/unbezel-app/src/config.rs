//! Persistent local user preferences, saved peer layouts, Space & Circle memberships,
//! per-peer relationship/access policies, and Shared Coffee Table index stored in
//! `~/.unbezel/app-config.json`.

use std::{
    collections::HashMap,
    fs,
    path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};
use unbezel_proto::{
    DeviceMode, PeerAccessPolicy, PeerRelation, PermissionPolicy, SharedTableItem,
};
use unbezel_runtime::default_control_path;
use unbezel_transport::{CircleMembership, default_owner_label};

/// Persistent relationship and access policy profile for a trusted peer (keyed by fingerprint).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct TrustedPeerProfile {
    pub(crate) device_id: String,
    pub(crate) relation: PeerRelation,
    pub(crate) owner_label: String,
    pub(crate) space_fp: String,
    pub(crate) policy: PeerAccessPolicy,
}

impl Default for TrustedPeerProfile {
    fn default() -> Self {
        Self {
            device_id: String::new(),
            relation: PeerRelation::Personal,
            owner_label: String::new(),
            space_fp: String::new(),
            policy: PeerAccessPolicy::for_relation(PeerRelation::Personal),
        }
    }
}

/// Persisted local item placed on a circle's Shared Coffee Table so it survives restarts.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct PersistedTableItem {
    pub(crate) item: SharedTableItem,
    #[serde(default)]
    pub(crate) files: Vec<(String, PathBuf)>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct AppConfig {
    pub(crate) device_id: String,
    pub(crate) owner_label: String,
    pub(crate) device_mode: DeviceMode,
    pub(crate) peer_side: String,
    pub(crate) allow_agent: bool,
    pub(crate) permission_policy: PermissionPolicy,
    pub(crate) edge_dwell_ms: u64,
    pub(crate) auto_listen: bool,
    pub(crate) minimize_to_tray: bool,
    pub(crate) theme: String,
    /// When true, only explicitly trusted fingerprints can complete the QUIC TLS handshake.
    pub(crate) require_trusted_pairing: bool,
    /// Saved `(origin_x_mm, origin_y_mm)` layout positions keyed by remote `device_id`.
    pub(crate) saved_layouts: HashMap<String, [f32; 2]>,
    /// User-confirmed trusted peers keyed by short Ed25519 fingerprint -> last known device ID.
    pub(crate) trusted_fingerprints: HashMap<String, String>,
    /// Per-peer relationship & isolation policies keyed by uppercase short Ed25519 fingerprint.
    pub(crate) peer_profiles: HashMap<String, TrustedPeerProfile>,
    /// Shared Circles this device belongs to (Home / Team / Guest).
    pub(crate) circles: Vec<CircleMembership>,
    /// Local items placed on Shared Coffee Tables (restored on restart if not expired).
    pub(crate) local_table_items: Vec<PersistedTableItem>,
    /// Explicitly revoked fingerprints blocked at the TLS handshake until re-approved.
    pub(crate) revoked_fingerprints: Vec<String>,
    /// Revoked CLI / MCP caller IDs blocked by the local IPC server.
    pub(crate) revoked_callers: Vec<String>,
    /// Automatically check for updates shortly after startup.
    pub(crate) auto_check_updates: bool,
    /// Allow controller devices in the same Personal space to trigger self-update on this device.
    pub(crate) allow_remote_update: bool,
    /// Optional custom `latest.json` manifest URL (blank uses official GitHub Releases).
    pub(crate) update_manifest_url: String,
    /// Version string skipped by the user so the banner does not nag for the same release.
    pub(crate) skipped_update_version: Option<String>,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            device_id: default_device_id(),
            owner_label: default_owner_label(),
            device_mode: DeviceMode::Personal,
            peer_side: if cfg!(target_os = "macos") {
                "left".to_owned()
            } else {
                "right".to_owned()
            },
            // Privacy-first default: require explicit opt-in before exposing remote AI control.
            allow_agent: false,
            permission_policy: PermissionPolicy::default(),
            edge_dwell_ms: 0,
            auto_listen: false,
            minimize_to_tray: true,
            theme: "auto".to_owned(),
            require_trusted_pairing: false,
            saved_layouts: HashMap::new(),
            trusted_fingerprints: HashMap::new(),
            peer_profiles: HashMap::new(),
            circles: Vec::new(),
            local_table_items: Vec::new(),
            revoked_fingerprints: Vec::new(),
            revoked_callers: Vec::new(),
            auto_check_updates: true,
            allow_remote_update: true,
            update_manifest_url: String::new(),
            skipped_update_version: None,
        }
    }
}

impl AppConfig {
    pub(crate) fn path() -> PathBuf {
        default_control_path()
            .parent()
            .map_or_else(|| PathBuf::from(".unbezel"), Path::to_path_buf)
            .join("app-config.json")
    }

    pub(crate) fn load() -> Self {
        let path = Self::path();
        let Ok(raw) = fs::read_to_string(&path) else {
            return Self::default();
        };
        let mut cfg: Self = serde_json::from_str(&raw).unwrap_or_default();
        if cfg.device_id.trim().is_empty() {
            cfg.device_id = default_device_id();
        }
        if cfg.owner_label.trim().is_empty() {
            cfg.owner_label = default_owner_label();
        }
        if !matches!(cfg.theme.as_str(), "auto" | "light" | "dark") {
            "auto".clone_into(&mut cfg.theme);
        }
        // Backwards-compatible migration: ensure every trusted fingerprint has a peer profile.
        let circle_ids: Vec<String> = cfg.circles.iter().map(|c| c.circle_id.clone()).collect();
        for (fp, dev_id) in &cfg.trusted_fingerprints {
            let norm = fp.trim().to_ascii_uppercase();
            cfg.peer_profiles.entry(norm).or_insert_with(|| {
                let mut policy = PeerAccessPolicy::for_relation(PeerRelation::Personal);
                policy.circle_ids.clone_from(&circle_ids);
                TrustedPeerProfile {
                    device_id: dev_id.clone(),
                    relation: PeerRelation::Personal,
                    owner_label: String::new(),
                    space_fp: String::new(),
                    policy,
                }
            });
        }
        cfg
    }

    pub(crate) fn circle_ids(&self) -> Vec<String> {
        self.circles.iter().map(|c| c.circle_id.clone()).collect()
    }

    pub(crate) fn upsert_peer_profile(
        &mut self,
        fingerprint: &str,
        device_id: &str,
        relation: PeerRelation,
        owner_label: Option<String>,
        space_fp: Option<String>,
        extra_circles: &[String],
    ) -> TrustedPeerProfile {
        let norm = fingerprint.trim().to_ascii_uppercase();
        self.trusted_fingerprints
            .insert(norm.clone(), device_id.to_owned());
        self.revoked_fingerprints
            .retain(|f| !f.eq_ignore_ascii_case(&norm));

        let mut circle_ids = self.circle_ids();
        for c in extra_circles {
            if !c.is_empty() && !circle_ids.iter().any(|x| x == c) {
                circle_ids.push(c.clone());
            }
        }
        let mut policy = PeerAccessPolicy::for_relation(relation);
        policy.circle_ids = circle_ids;

        let existing = self.peer_profiles.get(&norm);
        let profile = TrustedPeerProfile {
            device_id: device_id.to_owned(),
            relation,
            owner_label: owner_label
                .filter(|s| !s.trim().is_empty())
                .or_else(|| existing.map(|e| e.owner_label.clone()))
                .unwrap_or_default(),
            space_fp: space_fp
                .filter(|s| !s.trim().is_empty())
                .or_else(|| existing.map(|e| e.space_fp.clone()))
                .unwrap_or_default(),
            policy,
        };
        self.peer_profiles.insert(norm, profile.clone());
        profile
    }

    pub(crate) fn save(&self) -> Result<(), String> {
        let path = Self::path();
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).map_err(|e| format!("创建配置目录失败: {e}"))?;
        }
        let body =
            serde_json::to_string_pretty(self).map_err(|e| format!("序列化配置失败: {e}"))?;
        let tmp = path.with_extension("json.tmp");
        fs::write(&tmp, body).map_err(|e| format!("写入临时配置文件失败: {e}"))?;
        fs::rename(&tmp, &path).map_err(|e| format!("更新配置文件失败: {e}"))?;
        Ok(())
    }
}

pub(crate) fn default_device_id() -> String {
    for key in ["COMPUTERNAME", "HOSTNAME"] {
        if let Ok(raw) = std::env::var(key) {
            let cleaned = sanitize_device_id(&raw);
            if !cleaned.is_empty() {
                return cleaned;
            }
        }
    }
    if cfg!(target_os = "macos") {
        "mac".to_owned()
    } else if cfg!(target_os = "windows") {
        "win".to_owned()
    } else {
        "linux".to_owned()
    }
}

fn sanitize_device_id(raw: &str) -> String {
    let base = raw.split('.').next().unwrap_or(raw).trim();
    let mut out = String::with_capacity(base.len().min(20));
    let mut prev_dash = false;
    for ch in base.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
            prev_dash = false;
        } else if !prev_dash && !out.is_empty() {
            out.push('-');
            prev_dash = true;
        }
        if out.len() >= 18 {
            break;
        }
    }
    out.trim_matches('-').to_owned()
}
