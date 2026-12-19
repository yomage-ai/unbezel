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

/// Temporary per-circle grant (e.g. 24h Guest table) whose elevated relation and trust expire
/// automatically when the circle expires or is left.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct TemporaryCircleGrant {
    pub(crate) circle_id: String,
    pub(crate) relation: PeerRelation,
    pub(crate) expires_at_ms: u64,
}

/// Persistent relationship and access policy profile for a trusted peer (keyed by fingerprint).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct TrustedPeerProfile {
    pub(crate) device_id: String,
    pub(crate) relation: PeerRelation,
    /// Independently granted permanent relation (`None` if peer trust originated solely from a
    /// temporary expiring circle such as a 24h Guest invite).
    pub(crate) permanent_relation: Option<PeerRelation>,
    pub(crate) owner_label: String,
    pub(crate) space_fp: String,
    /// Explicitly granted permanent circle IDs, strictly separated from `Personal` inheritance.
    pub(crate) granted_circles: Vec<String>,
    /// Expiring circle-scoped grants (automatically pruned on expiry/leave/startup).
    pub(crate) temporary_circle_grants: Vec<TemporaryCircleGrant>,
    pub(crate) policy: PeerAccessPolicy,
}

impl Default for TrustedPeerProfile {
    fn default() -> Self {
        Self {
            device_id: String::new(),
            relation: PeerRelation::Personal,
            permanent_relation: Some(PeerRelation::Personal),
            owner_label: String::new(),
            space_fp: String::new(),
            granted_circles: Vec::new(),
            temporary_circle_grants: Vec::new(),
            policy: PeerAccessPolicy::for_relation(PeerRelation::Personal),
        }
    }
}

/// Result of reconciling expired/left circle memberships and associated peer permissions.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct ReconcileCirclesResult {
    pub(crate) expired_circle_ids: Vec<String>,
    pub(crate) revoked_fingerprints: Vec<String>,
    pub(crate) policy_changed: bool,
}

/// Persisted local item placed on a circle's Shared Coffee Table so it survives restarts.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct PersistedTableItem {
    pub(crate) item: SharedTableItem,
    #[serde(default)]
    pub(crate) files: Vec<(String, PathBuf)>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum DrawerMode {
    Minimal,
    Always,
    Off,
    #[default]
    #[serde(other)]
    Smart,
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
    /// Optional custom directory for received files (defaults to `~/Downloads/Unbezel`).
    pub(crate) inbox_dir: Option<String>,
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
    /// Keep the last dock position even when automatic display is disabled.
    pub(crate) table_drawer_edge: String,
    pub(crate) table_drawer_mode: DrawerMode,
    /// Freeform normalized `(x, y)` tabletop coordinates keyed by `"{source}:{id}"`.
    pub(crate) table_item_positions: HashMap<String, [f32; 2]>,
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
            // Discoverable & ready to accept pairings on LAN out of the box (no manual "Start Listen" hurdle).
            auto_listen: true,
            minimize_to_tray: true,
            theme: "auto".to_owned(),
            inbox_dir: None,
            require_trusted_pairing: false,
            saved_layouts: HashMap::new(),
            trusted_fingerprints: HashMap::new(),
            peer_profiles: HashMap::new(),
            circles: Vec::new(),
            table_drawer_edge: "top".to_owned(),
            table_drawer_mode: DrawerMode::default(),
            table_item_positions: HashMap::new(),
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

    pub(crate) fn resolved_inbox_dir(&self) -> PathBuf {
        if let Some(ref custom) = self.inbox_dir {
            let trimmed = custom.trim();
            if !trimmed.is_empty() {
                return PathBuf::from(trimmed);
            }
        }
        default_inbox_dir()
    }

    fn normalize_drawer(&mut self) {
        // Previous versions encoded "off" in the placement field.
        if crate::table_drawer::parse_drawer_edge(&self.table_drawer_edge).is_none() {
            self.table_drawer_mode = DrawerMode::Off;
            "top".clone_into(&mut self.table_drawer_edge);
        }
    }

    pub(crate) fn load() -> Self {
        let path = Self::path();
        let Ok(raw) = fs::read_to_string(&path) else {
            return Self::default();
        };
        let mut cfg: Self = serde_json::from_str(&raw).unwrap_or_default();
        cfg.normalize_drawer();
        if cfg.device_id.trim().is_empty() {
            cfg.device_id = default_device_id();
        }
        if cfg.owner_label.trim().is_empty() {
            cfg.owner_label = default_owner_label();
        }
        if !matches!(cfg.theme.as_str(), "auto" | "light" | "dark") {
            "auto".clone_into(&mut cfg.theme);
        }
        cfg.migrate_legacy_permissions_on_load();
        cfg.normalize_peer_profiles_on_load();
        cfg
    }

    /// Runs one-time legacy `allow_agent` migration on startup load ONLY.
    ///
    /// Legacy configs created before granular flags existed stored `allow_agent: true` with all
    /// five granular flags `false`. Runtime toggles must call [`Self::sync_allow_agent_from_policy`]
    /// instead so turning off permissions never triggers migration.
    pub(crate) fn migrate_legacy_permissions_on_load(&mut self) {
        let p = &mut self.permission_policy;
        let any_granular = p.screenshot || p.input || p.file_read || p.file_write || p.command_exec;
        if self.allow_agent && !any_granular {
            p.screenshot = true;
            p.input = true;
            p.file_read = true;
        }
        self.sync_allow_agent_from_policy();
    }

    /// Derives `allow_agent` directly from the authoritative granular `permission_policy`.
    pub(crate) fn sync_allow_agent_from_policy(&mut self) {
        let p = &self.permission_policy;
        self.allow_agent = p.screenshot || p.input || p.file_read || p.file_write || p.command_exec;
    }

    /// Applies the quick master remote-automation toggle without ever triggering legacy migration.
    pub(crate) fn apply_master_automation_toggle(&mut self, allow: bool) {
        self.permission_policy.screenshot = allow;
        self.permission_policy.input = allow;
        self.permission_policy.file_read = allow;
        if !allow {
            self.permission_policy.file_write = false;
            self.permission_policy.command_exec = false;
        }
        self.sync_allow_agent_from_policy();
    }

    /// Backwards-compatible load normalization for persisted peer profiles:
    /// - Ensures every trusted fingerprint has a profile.
    /// - Separates `Personal` inheritance from explicit `granted_circles`.
    /// - Strips previously persisted overbroad multi-circle leaks on non-Personal peers.
    pub(crate) fn normalize_peer_profiles_on_load(&mut self) {
        let active_cids = self.circle_ids();
        for (fp, dev_id) in &self.trusted_fingerprints {
            let norm = fp.trim().to_ascii_uppercase();
            self.peer_profiles.entry(norm).or_insert_with(|| {
                let mut profile = TrustedPeerProfile {
                    device_id: dev_id.clone(),
                    relation: PeerRelation::Personal,
                    permanent_relation: Some(PeerRelation::Personal),
                    owner_label: String::new(),
                    space_fp: String::new(),
                    granted_circles: Vec::new(),
                    temporary_circle_grants: Vec::new(),
                    policy: PeerAccessPolicy::for_relation(PeerRelation::Personal),
                };
                recompute_profile_policy(&mut profile, &active_cids);
                profile
            });
        }
        for profile in self.peer_profiles.values_mut() {
            if profile.permanent_relation.is_none() && profile.temporary_circle_grants.is_empty() {
                profile.permanent_relation = Some(profile.relation);
            }
            if profile.relation != PeerRelation::Personal
                && profile.granted_circles.is_empty()
                && profile.temporary_circle_grants.is_empty()
                && !profile.policy.circle_ids.is_empty()
            {
                let active_legacy: Vec<String> = profile
                    .policy
                    .circle_ids
                    .iter()
                    .filter(|c| active_cids.contains(*c))
                    .cloned()
                    .collect();
                // Migrate unambiguous single-circle membership; strip previously leaked overbroad
                // multi-circle grants so unrelated circles are never carried forward silently.
                if active_legacy.len() == 1 {
                    profile.granted_circles = active_legacy;
                }
            }
            profile.granted_circles.retain(|c| active_cids.contains(c));
            recompute_profile_policy(profile, &active_cids);
        }
    }

    pub(crate) fn circle_ids(&self) -> Vec<String> {
        self.circles.iter().map(|c| c.circle_id.clone()).collect()
    }

    /// Creates or updates a permanently trusted peer profile.
    ///
    /// `explicit_extra_circles` are recorded ONLY as explicit grants (never mixed with `Personal`
    /// inheritance). Downgrading a `Personal` peer to `CircleMember`/`SharedDevice` therefore
    /// drops all inherited circles immediately.
    pub(crate) fn upsert_peer_profile(
        &mut self,
        fingerprint: &str,
        device_id: &str,
        relation: PeerRelation,
        owner_label: Option<String>,
        space_fp: Option<String>,
        explicit_extra_circles: &[String],
    ) -> TrustedPeerProfile {
        let norm = fingerprint.trim().to_ascii_uppercase();
        self.trusted_fingerprints
            .insert(norm.clone(), device_id.to_owned());
        self.revoked_fingerprints
            .retain(|f| !f.eq_ignore_ascii_case(&norm));

        let active_cids = self.circle_ids();
        let existing = self.peer_profiles.get(&norm);
        let mut granted_circles = existing.map_or_default(|e| e.granted_circles.clone());
        let temporary_circle_grants =
            existing.map_or_default(|e| e.temporary_circle_grants.clone());
        for c in explicit_extra_circles {
            if !c.is_empty() && !granted_circles.iter().any(|x| x == c) {
                granted_circles.push(c.clone());
            }
        }
        granted_circles.retain(|c| active_cids.contains(c));

        let mut profile = TrustedPeerProfile {
            device_id: device_id.to_owned(),
            relation,
            permanent_relation: Some(relation),
            owner_label: owner_label
                .filter(|s| !s.trim().is_empty())
                .or_else(|| existing.map(|e| e.owner_label.clone()))
                .unwrap_or_default(),
            space_fp: space_fp
                .filter(|s| !s.trim().is_empty())
                .or_else(|| existing.map(|e| e.space_fp.clone()))
                .unwrap_or_default(),
            granted_circles,
            temporary_circle_grants,
            policy: PeerAccessPolicy::for_relation(relation),
        };
        recompute_profile_policy(&mut profile, &active_cids);
        self.peer_profiles.insert(norm, profile.clone());
        profile
    }

    /// Replaces the explicit permanent circle grants for an existing peer without touching
    /// unrelated circles or `Personal` inheritance.
    pub(crate) fn set_peer_circles(
        &mut self,
        fingerprint: &str,
        circle_ids: &[String],
    ) -> Option<TrustedPeerProfile> {
        let norm = fingerprint.trim().to_ascii_uppercase();
        let active_cids = self.circle_ids();
        let profile = self.peer_profiles.get_mut(&norm)?;
        let mut deduped = Vec::new();
        for c in circle_ids {
            if active_cids.contains(c) && !deduped.contains(c) {
                deduped.push(c.clone());
            }
        }
        profile.granted_circles = deduped;
        recompute_profile_policy(profile, &active_cids);
        Some(profile.clone())
    }

    /// Grants a temporary circle-scoped relation (e.g., 24h Guest circle).
    ///
    /// Preserves any independently granted `permanent_relation` on an existing peer, while
    /// marking newly added Guest-only peers as `permanent_relation: None` so expiry/leave
    /// revokes their trust and shared-device input control completely.
    pub(crate) fn grant_temporary_circle_peer(
        &mut self,
        fingerprint: &str,
        device_id: &str,
        relation: PeerRelation,
        owner_label: Option<String>,
        circle_id: &str,
        expires_at_ms: u64,
    ) -> TrustedPeerProfile {
        let norm = fingerprint.trim().to_ascii_uppercase();
        self.trusted_fingerprints
            .insert(norm.clone(), device_id.to_owned());
        self.revoked_fingerprints
            .retain(|f| !f.eq_ignore_ascii_case(&norm));

        let active_cids = self.circle_ids();
        let mut profile = self
            .peer_profiles
            .get(&norm)
            .cloned()
            .unwrap_or_else(|| TrustedPeerProfile {
                device_id: device_id.to_owned(),
                relation,
                permanent_relation: None,
                owner_label: String::new(),
                space_fp: String::new(),
                granted_circles: Vec::new(),
                temporary_circle_grants: Vec::new(),
                policy: PeerAccessPolicy::for_relation(relation),
            });

        if !device_id.trim().is_empty() {
            device_id.clone_into(&mut profile.device_id);
        }
        if let Some(owner) = owner_label.filter(|s| !s.trim().is_empty()) {
            profile.owner_label = owner;
        }
        profile
            .temporary_circle_grants
            .retain(|g| g.circle_id != circle_id);
        profile.temporary_circle_grants.push(TemporaryCircleGrant {
            circle_id: circle_id.to_owned(),
            relation,
            expires_at_ms,
        });
        recompute_profile_policy(&mut profile, &active_cids);
        self.peer_profiles.insert(norm, profile.clone());
        profile
    }

    /// Binds a peer to a circle after an explicit LAN circle invitation is accepted.
    ///
    /// - Preserves higher existing permanent relations (`Personal` > `SharedDevice` > `CircleMember`)
    ///   so inviting a `Personal` or `SharedDevice` peer into a circle never downgrades it.
    /// - Uses temporary circle-scoped grants for expiring Guest circles so 24h expiry or leaving
    ///   revokes temporary trust and `SharedDevice` input control cleanly.
    pub(crate) fn bind_circle_invite_peer(
        &mut self,
        fingerprint: &str,
        device_id: &str,
        requested_relation: PeerRelation,
        owner_label: Option<String>,
        circle_id: &str,
        expires_at_ms: Option<u64>,
    ) -> TrustedPeerProfile {
        let norm = fingerprint.trim().to_ascii_uppercase();
        if let Some(exp_ms) = expires_at_ms {
            self.grant_temporary_circle_peer(
                &norm,
                device_id,
                requested_relation,
                owner_label,
                circle_id,
                exp_ms,
            )
        } else {
            let existing_perm = self
                .peer_profiles
                .get(&norm)
                .and_then(|p| p.permanent_relation);
            let effective_perm = match (existing_perm, requested_relation) {
                (Some(PeerRelation::Personal), _) | (_, PeerRelation::Personal) => {
                    PeerRelation::Personal
                }
                (Some(PeerRelation::SharedDevice), _) | (_, PeerRelation::SharedDevice) => {
                    PeerRelation::SharedDevice
                }
                _ => PeerRelation::CircleMember,
            };
            let explicit_circles = if effective_perm == PeerRelation::Personal {
                Vec::new()
            } else {
                vec![circle_id.to_owned()]
            };
            self.upsert_peer_profile(
                &norm,
                device_id,
                effective_perm,
                owner_label,
                None,
                &explicit_circles,
            )
        }
    }

    /// Removes expired circles and recalculates all peer policies, revoking temporary-only peers
    /// and downgrading temporary `SharedDevice` upgrades whose circles have expired or been left.
    pub(crate) fn reconcile_circle_memberships(&mut self, now_ms: u64) -> ReconcileCirclesResult {
        let mut result = ReconcileCirclesResult::default();
        for c in &self.circles {
            if c.is_expired(now_ms) {
                result.expired_circle_ids.push(c.circle_id.clone());
            }
        }
        if !result.expired_circle_ids.is_empty() {
            self.circles.retain(|c| !c.is_expired(now_ms));
            result.policy_changed = true;
        }

        let active_cids = self.circle_ids();
        let before_items = self.local_table_items.len();
        self.local_table_items.retain(|t| {
            active_cids.contains(&t.item.circle_id) && !t.item.is_expired(now_ms)
        });
        if self.local_table_items.len() != before_items {
            result.policy_changed = true;
        }

        let mut to_revoke = Vec::new();
        for (fp, profile) in &mut self.peer_profiles {
            let prev_rel = profile.relation;
            let prev_policy = profile.policy.clone();
            let prev_temp_len = profile.temporary_circle_grants.len();
            let prev_grant_len = profile.granted_circles.len();

            profile
                .temporary_circle_grants
                .retain(|g| g.expires_at_ms > now_ms && active_cids.contains(&g.circle_id));
            profile.granted_circles.retain(|c| active_cids.contains(c));

            if profile.permanent_relation.is_none() && profile.temporary_circle_grants.is_empty() {
                to_revoke.push(fp.clone());
                result.policy_changed = true;
                continue;
            }

            recompute_profile_policy(profile, &active_cids);
            if profile.relation != prev_rel
                || profile.policy != prev_policy
                || profile.temporary_circle_grants.len() != prev_temp_len
                || profile.granted_circles.len() != prev_grant_len
            {
                result.policy_changed = true;
            }
        }

        for fp in to_revoke {
            self.peer_profiles.remove(&fp);
            self.trusted_fingerprints
                .retain(|k, _| !k.eq_ignore_ascii_case(&fp));
            result.revoked_fingerprints.push(fp);
        }

        result
    }

    /// Leaves a circle and immediately reconciles all affected peer permissions & temporary trust.
    pub(crate) fn leave_circle(&mut self, circle_id: &str, now_ms: u64) -> ReconcileCirclesResult {
        self.circles.retain(|c| c.circle_id != circle_id);
        self.local_table_items
            .retain(|t| t.item.circle_id != circle_id);
        let mut res = self.reconcile_circle_memberships(now_ms);
        res.policy_changed = true;
        res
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

fn recompute_profile_policy(profile: &mut TrustedPeerProfile, active_cids: &[String]) {
    let effective_relation = match profile.permanent_relation {
        Some(PeerRelation::Personal) => PeerRelation::Personal,
        Some(base) => {
            if profile
                .temporary_circle_grants
                .iter()
                .any(|g| g.relation == PeerRelation::SharedDevice)
            {
                PeerRelation::SharedDevice
            } else {
                base
            }
        }
        None => {
            if profile
                .temporary_circle_grants
                .iter()
                .any(|g| g.relation == PeerRelation::SharedDevice)
            {
                PeerRelation::SharedDevice
            } else {
                PeerRelation::CircleMember
            }
        }
    };

    let mut effective_circles = if effective_relation == PeerRelation::Personal {
        active_cids.to_vec()
    } else {
        let mut out = Vec::new();
        for c in &profile.granted_circles {
            if active_cids.contains(c) && !out.contains(c) {
                out.push(c.clone());
            }
        }
        for g in &profile.temporary_circle_grants {
            if active_cids.contains(&g.circle_id) && !out.contains(&g.circle_id) {
                out.push(g.circle_id.clone());
            }
        }
        out
    };
    effective_circles.retain(|c| active_cids.contains(c));

    profile.relation = effective_relation;
    let mut policy = PeerAccessPolicy::for_relation(effective_relation);
    policy.circle_ids = effective_circles;
    profile.policy = policy;
}

pub(crate) fn default_inbox_dir() -> PathBuf {
    if let Some(home) = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE")) {
        return PathBuf::from(home).join("Downloads").join("Unbezel");
    }
    std::env::temp_dir().join("unbezel-shelf-inbox")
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

#[cfg(test)]
mod tests {
    use super::*;
    use unbezel_proto::CirclePreset;

    #[test]
    fn drawer_defaults_to_smart_and_preserves_disabled_legacy_settings() {
        let mut cfg: AppConfig = serde_json::from_str(r#"{"table_drawer_edge":"off"}"#).unwrap();
        assert_eq!(cfg.table_drawer_mode, DrawerMode::Smart);
        cfg.normalize_drawer();
        assert_eq!(cfg.table_drawer_mode, DrawerMode::Off);
        cfg.table_drawer_edge = "right".into();
        for mode in [
            DrawerMode::Smart,
            DrawerMode::Minimal,
            DrawerMode::Always,
            DrawerMode::Off,
        ] {
            cfg.table_drawer_mode = mode;
            let mut decoded: AppConfig =
                serde_json::from_str(&serde_json::to_string(&cfg).unwrap()).unwrap();
            decoded.normalize_drawer();
            assert_eq!(decoded.table_drawer_mode, mode);
            assert_eq!(decoded.table_drawer_edge, "right");
        }
    }

    #[test]
    fn granular_command_only_policy_does_not_broaden_on_normalize() {
        let mut cfg = AppConfig {
            allow_agent: true,
            permission_policy: PermissionPolicy {
                screenshot: false,
                input: false,
                clipboard: true,
                file_read: false,
                file_write: false,
                command_exec: true,
                allowed_file_roots: Vec::new(),
            },
            ..AppConfig::default()
        };
        cfg.migrate_legacy_permissions_on_load();
        assert!(cfg.allow_agent);
        assert!(cfg.permission_policy.command_exec);
        assert!(!cfg.permission_policy.screenshot);
        assert!(!cfg.permission_policy.input);
        assert!(!cfg.permission_policy.file_read);
        assert!(!cfg.permission_policy.file_write);
    }

    #[test]
    fn legacy_allow_agent_migrates_once_when_all_granular_flags_are_false() {
        let mut cfg = AppConfig {
            allow_agent: true,
            permission_policy: PermissionPolicy::default(),
            ..AppConfig::default()
        };
        cfg.migrate_legacy_permissions_on_load();
        assert!(cfg.allow_agent);
        assert!(cfg.permission_policy.screenshot);
        assert!(cfg.permission_policy.input);
        assert!(cfg.permission_policy.file_read);
        assert!(!cfg.permission_policy.file_write);
        assert!(!cfg.permission_policy.command_exec);
    }

    #[test]
    fn master_toggle_disable_stays_disabled_immediately_and_after_restart() {
        let mut cfg = AppConfig::default();
        cfg.apply_master_automation_toggle(true);
        assert!(cfg.allow_agent);
        assert!(cfg.permission_policy.screenshot);
        assert!(cfg.permission_policy.input);
        assert!(cfg.permission_policy.file_read);

        // Turning off the master toggle MUST immediately clear allow_agent & all granular flags
        // and MUST NOT trigger legacy migration.
        cfg.apply_master_automation_toggle(false);
        assert!(!cfg.allow_agent);
        assert!(!cfg.permission_policy.screenshot);
        assert!(!cfg.permission_policy.input);
        assert!(!cfg.permission_policy.file_read);
        assert!(!cfg.permission_policy.file_write);
        assert!(!cfg.permission_policy.command_exec);

        // Simulate restart roundtrip via serde JSON + load migration.
        let serialized = serde_json::to_string(&cfg).expect("serialize");
        let mut reloaded: AppConfig = serde_json::from_str(&serialized).expect("deserialize");
        reloaded.migrate_legacy_permissions_on_load();
        assert!(!reloaded.allow_agent);
        assert!(!reloaded.permission_policy.screenshot);
        assert!(!reloaded.permission_policy.input);
        assert!(!reloaded.permission_policy.file_read);
    }

    #[test]
    fn relation_change_and_downgrade_preserve_explicit_grants_and_drop_inheritance() {
        let mut cfg = AppConfig::default();
        let home = CircleMembership::create("我家", CirclePreset::Home, None).expect("home");
        let team = CircleMembership::create("团队", CirclePreset::Team, None).expect("team");
        cfg.circles.push(home.clone());
        cfg.circles.push(team.clone());

        // Home-only member changed to SharedDevice MUST retain Home ONLY (never gain Team).
        let home_member = cfg.upsert_peer_profile(
            "AA11-BB22-CC33",
            "family-mac",
            PeerRelation::CircleMember,
            Some("家人".to_owned()),
            None,
            std::slice::from_ref(&home.circle_id),
        );
        assert_eq!(home_member.policy.circle_ids, vec![home.circle_id.clone()]);
        assert!(!home_member.policy.shares_circle(&team.circle_id));

        let promoted = cfg.upsert_peer_profile(
            "AA11-BB22-CC33",
            "family-mac",
            PeerRelation::SharedDevice,
            None,
            None,
            &[],
        );
        assert_eq!(promoted.policy.circle_ids, vec![home.circle_id.clone()]);
        assert!(!promoted.policy.shares_circle(&team.circle_id));

        // Personal peer inherits Home + Team, but downgrading it to CircleMember MUST remove
        // all inherited circles (keeping only explicit grants, which is empty here).
        let own_pc = cfg.upsert_peer_profile(
            "DD44-EE55-FF66",
            "my-win",
            PeerRelation::Personal,
            Some("我".to_owned()),
            None,
            &[],
        );
        assert!(own_pc.policy.shares_circle(&home.circle_id));
        assert!(own_pc.policy.shares_circle(&team.circle_id));

        let downgraded = cfg.upsert_peer_profile(
            "DD44-EE55-FF66",
            "my-win",
            PeerRelation::CircleMember,
            None,
            None,
            &[],
        );
        assert!(downgraded.policy.circle_ids.is_empty());
        assert!(!downgraded.policy.shares_circle(&home.circle_id));
        assert!(!downgraded.policy.shares_circle(&team.circle_id));
    }

    #[test]
    fn legacy_overbroad_non_personal_profile_is_stripped_on_load() {
        let mut cfg = AppConfig::default();
        let home = CircleMembership::create("我家", CirclePreset::Home, None).expect("home");
        let team = CircleMembership::create("团队", CirclePreset::Team, None).expect("team");
        cfg.circles.push(home.clone());
        cfg.circles.push(team.clone());

        let mut legacy_policy = PeerAccessPolicy::for_relation(PeerRelation::CircleMember);
        legacy_policy.circle_ids = vec![home.circle_id.clone(), team.circle_id.clone()];
        cfg.peer_profiles.insert(
            "1111-2222-3333".to_owned(),
            TrustedPeerProfile {
                device_id: "legacy-overbroad".to_owned(),
                relation: PeerRelation::CircleMember,
                permanent_relation: None,
                owner_label: String::new(),
                space_fp: String::new(),
                granted_circles: Vec::new(),
                temporary_circle_grants: Vec::new(),
                policy: legacy_policy,
            },
        );
        cfg.normalize_peer_profiles_on_load();
        let cleaned = &cfg.peer_profiles["1111-2222-3333"];
        assert!(
            cleaned.policy.circle_ids.is_empty(),
            "previously persisted overbroad multi-circle non-Personal profile must be stripped"
        );
    }

    #[test]
    fn guest_shared_device_expiry_revokes_input_control_and_preserves_independent_grants() {
        let mut cfg = AppConfig::default();
        let home = CircleMembership::create("我家", CirclePreset::Home, None).expect("home");
        let mut guest = CircleMembership::create("临时桌", CirclePreset::Guest, None).expect("guest");
        guest.expires_at_ms = Some(10_000);
        cfg.circles.push(home.clone());
        cfg.circles.push(guest.clone());

        // Peer 1: Brand new inviter from Guest circle joined as SharedDevice -> temporary trust only.
        let p1 = cfg.grant_temporary_circle_peer(
            "AAAA-BBBB-CCCC",
            "guest-host",
            PeerRelation::SharedDevice,
            Some("访客".to_owned()),
            &guest.circle_id,
            10_000,
        );
        assert!(p1.policy.input_control);
        assert!(p1.policy.shares_circle(&guest.circle_id));

        // Peer 2: Independently trusted Home CircleMember who also received temporary Guest SharedDevice grant.
        cfg.upsert_peer_profile(
            "DDDD-EEEE-FFFF",
            "home-friend",
            PeerRelation::CircleMember,
            Some("家人".to_owned()),
            None,
            std::slice::from_ref(&home.circle_id),
        );
        let p2_during = cfg.grant_temporary_circle_peer(
            "DDDD-EEEE-FFFF",
            "home-friend",
            PeerRelation::SharedDevice,
            None,
            &guest.circle_id,
            10_000,
        );
        assert!(p2_during.policy.input_control);
        assert!(p2_during.policy.shares_circle(&home.circle_id));
        assert!(p2_during.policy.shares_circle(&guest.circle_id));

        // After Guest expires at t = 10_000:
        let res = cfg.reconcile_circle_memberships(10_000);
        assert_eq!(res.expired_circle_ids, vec![guest.circle_id.clone()]);
        // Peer 1 must be completely revoked (trust + profile + input_control gone).
        assert_eq!(res.revoked_fingerprints, vec!["AAAA-BBBB-CCCC".to_owned()]);
        assert!(!cfg.peer_profiles.contains_key("AAAA-BBBB-CCCC"));
        assert!(!cfg.trusted_fingerprints.contains_key("AAAA-BBBB-CCCC"));

        // Peer 2 must revert to independent CircleMember (input_control = false) while keeping Home!
        let p2_after = &cfg.peer_profiles["DDDD-EEEE-FFFF"];
        assert_eq!(p2_after.relation, PeerRelation::CircleMember);
        assert!(!p2_after.policy.input_control);
        assert_eq!(p2_after.policy.circle_ids, vec![home.circle_id]);
        assert!(cfg.trusted_fingerprints.contains_key("DDDD-EEEE-FFFF"));
    }

    #[test]
    fn bind_circle_invite_peer_preserves_personal_isolates_circles_and_expires_guest() {
        let mut cfg = AppConfig::default();
        let home = CircleMembership::create("我家", CirclePreset::Home, None).expect("home");
        let team = CircleMembership::create("团队", CirclePreset::Team, None).expect("team");
        let mut guest = CircleMembership::create("临时桌", CirclePreset::Guest, None).expect("guest");
        guest.expires_at_ms = Some(50_000);
        cfg.circles.push(home.clone());
        cfg.circles.push(team.clone());
        cfg.circles.push(guest.clone());

        // 1) Existing Personal peer invited into Home MUST remain Personal (never downgraded),
        //    and MUST NOT pollute granted_circles so a later downgrade stays clean.
        cfg.upsert_peer_profile(
            "1111-AAAA-2222",
            "my-second-mac",
            PeerRelation::Personal,
            Some("我".to_owned()),
            None,
            &[],
        );
        let kept_personal = cfg.bind_circle_invite_peer(
            "1111-AAAA-2222",
            "my-second-mac",
            PeerRelation::CircleMember,
            None,
            &home.circle_id,
            None,
        );
        assert_eq!(kept_personal.relation, PeerRelation::Personal);
        assert!(kept_personal.granted_circles.is_empty());

        // 2) Brand-new peer invited into Team gets ONLY Team (never Home) and no input_control.
        let team_peer = cfg.bind_circle_invite_peer(
            "3333-BBBB-4444",
            "colleague-pc",
            PeerRelation::CircleMember,
            Some("同事".to_owned()),
            &team.circle_id,
            None,
        );
        assert_eq!(team_peer.relation, PeerRelation::CircleMember);
        assert!(!team_peer.policy.input_control);
        assert!(team_peer.policy.shares_circle(&team.circle_id));
        assert!(!team_peer.policy.shares_circle(&home.circle_id));

        // 3) Brand-new Guest invitee bound with SharedDevice expires cleanly at t = 50_000.
        let guest_peer = cfg.bind_circle_invite_peer(
            "5555-CCCC-6666",
            "visitor-laptop",
            PeerRelation::SharedDevice,
            Some("访客".to_owned()),
            &guest.circle_id,
            Some(50_000),
        );
        assert!(guest_peer.policy.input_control);
        assert!(guest_peer.policy.shares_circle(&guest.circle_id));
        let rec = cfg.reconcile_circle_memberships(50_000);
        assert!(rec.revoked_fingerprints.contains(&"5555-CCCC-6666".to_owned()));
        assert!(!cfg.peer_profiles.contains_key("5555-CCCC-6666"));
        // Personal and permanent Team peer remain intact.
        assert_eq!(
            cfg.peer_profiles["1111-AAAA-2222"].relation,
            PeerRelation::Personal
        );
        assert_eq!(
            cfg.peer_profiles["3333-BBBB-4444"].policy.circle_ids,
            vec![team.circle_id]
        );
    }
}
