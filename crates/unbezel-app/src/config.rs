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
    AuthorizedSpace, CircleSyncEntry, DeviceMode, PeerAccessPolicy, PeerRelation, PermissionPolicy,
    SharedTableItem,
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
    /// Cryptographically verified 32-byte raw Ed25519 space public key (base64) when attested.
    pub(crate) space_pubkey_b64: String,
    /// True when this peer was auto-authorized strictly via a circle's `member_spaces` attestation
    /// (automatically revoked & disconnected if that member space loses access to all circles).
    pub(crate) space_attested_only: bool,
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
            space_pubkey_b64: String::new(),
            space_attested_only: false,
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
    /// A missing post-migration roster must not reactivate legacy trust.
    pub(crate) personal_space_migrated: bool,
    pub(crate) device_id: String,
    pub(crate) owner_label: String,
    pub(crate) device_mode: DeviceMode,
    pub(crate) peer_side: String,
    pub(crate) allow_agent: bool,
    pub(crate) permission_policy: PermissionPolicy,
    pub(crate) edge_dwell_ms: u64,
    pub(crate) auto_listen: bool,
    pub(crate) minimize_to_tray: bool,
    /// Optional custom directory for received files (defaults to `~/Downloads/Unbezel`).
    pub(crate) inbox_dir: Option<String>,
    /// When true, only explicitly trusted fingerprints can complete the QUIC TLS handshake.
    pub(crate) require_trusted_pairing: bool,
    /// Saved `(origin_x_mm, origin_y_mm)` layout positions keyed by remote `device_id`.
    pub(crate) saved_layouts: HashMap<String, [f32; 2]>,
    /// Last-writer-wins timestamp (epoch ms) for personal-space synchronized screen layouts.
    #[serde(default)]
    pub(crate) layout_updated_at_ms: u64,
    /// User-confirmed trusted peers keyed by short Ed25519 fingerprint -> last known device ID.
    pub(crate) trusted_fingerprints: HashMap<String, String>,
    /// Per-peer relationship & isolation policies keyed by uppercase short Ed25519 fingerprint.
    pub(crate) peer_profiles: HashMap<String, TrustedPeerProfile>,
    /// Shared Circles this device belongs to (Home / Team / Guest).
    pub(crate) circles: Vec<CircleMembership>,
    /// Left-circle tombstones (`circle_id -> left_at_ms`) synchronized across `Personal` devices
    /// so offline personal devices never resurrect a circle the user explicitly left.
    pub(crate) left_circles: HashMap<String, u64>,
    /// Keep the last dock position even when automatic display is disabled.
    pub(crate) table_drawer_edge: String,
    pub(crate) table_drawer_mode: DrawerMode,
    pub(crate) table_layouts: HashMap<String, unbezel_proto::TableLayout>,
    /// Legacy freeform normalized `(x, y)` tabletop coordinates keyed by `"{source}:{id}"`.
    pub(crate) table_item_positions: HashMap<String, [f32; 2]>,
    /// Local items placed on Shared Coffee Tables (restored on restart if not expired).
    pub(crate) local_table_items: Vec<PersistedTableItem>,
    /// Explicitly revoked fingerprints blocked at the TLS handshake until re-approved.
    pub(crate) revoked_fingerprints: Vec<String>,
    /// Revoked CLI / MCP caller IDs blocked by the local IPC server.
    pub(crate) revoked_callers: Vec<String>,
    /// Check for updates after startup and periodically while the app is running.
    pub(crate) auto_check_updates: bool,
    /// Allow controller devices in the same Personal space to trigger self-update on this device.
    pub(crate) allow_remote_update: bool,
    /// Optional custom `latest.json` manifest URL (blank uses official GitHub Releases).
    pub(crate) update_manifest_url: String,
    /// Version string skipped by the user so the banner does not nag for the same release.
    pub(crate) skipped_update_version: Option<String>,
    /// Windows-only: automatically connect the High-IL on-demand input helper so remote peers can
    /// control Task Manager and elevated Administrator windows while keeping the GUI at Medium IL.
    pub(crate) win_elevated_input: bool,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            personal_space_migrated: false,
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
            inbox_dir: None,
            require_trusted_pairing: false,
            saved_layouts: HashMap::new(),
            layout_updated_at_ms: 0,
            trusted_fingerprints: HashMap::new(),
            peer_profiles: HashMap::new(),
            circles: Vec::new(),
            left_circles: HashMap::new(),
            table_drawer_edge: "top".to_owned(),
            table_drawer_mode: DrawerMode::default(),
            table_layouts: HashMap::new(),
            table_item_positions: HashMap::new(),
            local_table_items: Vec::new(),
            revoked_fingerprints: Vec::new(),
            revoked_callers: Vec::new(),
            auto_check_updates: true,
            allow_remote_update: true,
            update_manifest_url: String::new(),
            skipped_update_version: None,
            win_elevated_input: false,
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
                    space_pubkey_b64: String::new(),
                    space_attested_only: false,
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
            space_pubkey_b64: existing
                .map_or_default(|e| e.space_pubkey_b64.clone()),
            space_attested_only: false,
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
                space_pubkey_b64: String::new(),
                space_attested_only: false,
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

            if (profile.permanent_relation.is_none() && profile.temporary_circle_grants.is_empty())
                || (profile.space_attested_only
                    && profile.granted_circles.is_empty()
                    && profile.temporary_circle_grants.is_empty())
            {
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
        self.left_circles.insert(circle_id.to_owned(), now_ms);
        self.local_table_items
            .retain(|t| t.item.circle_id != circle_id);
        let mut res = self.reconcile_circle_memberships(now_ms);
        res.policy_changed = true;
        res
    }

    /// Records a cryptographically verified member user space inside `circle_id` unless locally
    /// revoked at a newer timestamp. Returns `true` if circle state changed.
    pub(crate) fn record_circle_member_space(
        &mut self,
        circle_id: &str,
        space: AuthorizedSpace,
    ) -> bool {
        if space.space_pubkey_b64.trim().is_empty() || space.space_fp.trim().is_empty() {
            return false;
        }
        let Some(circle) = self.circles.iter_mut().find(|c| c.circle_id == circle_id) else {
            return false;
        };
        if let Some(&revoked_at) = circle.revoked_member_spaces.get(&space.space_pubkey_b64)
            && revoked_at >= space.added_at_ms
        {
            return false;
        }
        if let Some(existing) = circle
            .member_spaces
            .iter_mut()
            .find(|s| s.space_pubkey_b64 == space.space_pubkey_b64)
        {
            let mut changed = false;
            if existing.space_fp != space.space_fp {
                existing.space_fp = space.space_fp;
                changed = true;
            }
            if !space.owner_label.trim().is_empty() && existing.owner_label != space.owner_label {
                existing.owner_label = space.owner_label;
                changed = true;
            }
            if space.added_at_ms > existing.added_at_ms {
                existing.added_at_ms = space.added_at_ms;
                changed = true;
            }
            return changed;
        }
        circle.member_spaces.push(space);
        true
    }

    /// Removes an entire member user space from `circle_id` (recording an LWW tombstone for
    /// Personal-device sync) and revokes `circle_id` access from every device belonging to that space.
    pub(crate) fn remove_circle_member_space(
        &mut self,
        circle_id: &str,
        space_pubkey_b64: &str,
        now_ms: u64,
    ) -> ReconcileCirclesResult {
        let mut removed_fp = String::new();
        if let Some(circle) = self.circles.iter_mut().find(|c| c.circle_id == circle_id) {
            for s in &circle.member_spaces {
                if s.space_pubkey_b64 == space_pubkey_b64 {
                    removed_fp.clone_from(&s.space_fp);
                }
            }
            circle
                .member_spaces
                .retain(|s| s.space_pubkey_b64 != space_pubkey_b64);
            circle
                .revoked_member_spaces
                .insert(space_pubkey_b64.to_owned(), now_ms);
        }
        for profile in self.peer_profiles.values_mut() {
            let matches_space = (!space_pubkey_b64.is_empty()
                && profile.space_pubkey_b64 == space_pubkey_b64)
                || (!removed_fp.is_empty()
                    && profile.space_pubkey_b64.is_empty()
                    && profile.space_fp.eq_ignore_ascii_case(&removed_fp));
            if matches_space && profile.relation != PeerRelation::Personal {
                profile.granted_circles.retain(|c| c != circle_id);
                profile
                    .temporary_circle_grants
                    .retain(|g| g.circle_id != circle_id);
            }
        }
        let mut res = self.reconcile_circle_memberships(now_ms);
        res.policy_changed = true;
        res
    }

    /// Returns all active, non-expired circle IDs where `space_pubkey_b64` is an authorized member.
    pub(crate) fn authorized_circles_for_space_pubkey(
        &self,
        space_pubkey_b64: &str,
        now_ms: u64,
    ) -> Vec<String> {
        if space_pubkey_b64.trim().is_empty() {
            return Vec::new();
        }
        self.circles
            .iter()
            .filter(|c| !c.is_expired(now_ms))
            .filter(|c| {
                c.member_spaces.iter().any(|s| {
                    s.space_pubkey_b64 == space_pubkey_b64
                        && c.revoked_member_spaces
                            .get(&s.space_pubkey_b64)
                            .is_none_or(|&rev| rev < s.added_at_ms)
                })
            })
            .map(|c| c.circle_id.clone())
            .collect()
    }

    /// Fast discovery check: returns `true` if a LAN peer advertising `(space_fp, advertised_circles)`
    /// matches at least one active circle's authorized `member_spaces`.
    pub(crate) fn has_authorized_space_fp_for_circles(
        &self,
        space_fp: &str,
        advertised_circles: &[String],
        now_ms: u64,
    ) -> bool {
        let clean = space_fp.trim();
        if clean.is_empty() {
            return false;
        }
        self.circles.iter().any(|c| {
            if c.is_expired(now_ms) {
                return false;
            }
            let circle_matches =
                advertised_circles.is_empty() || advertised_circles.iter().any(|id| id == &c.circle_id);
            circle_matches
                && c.member_spaces
                    .iter()
                    .any(|s| s.space_fp.eq_ignore_ascii_case(clean))
        })
    }

    /// Binds a device whose QUIC TLS certificate was cryptographically attested by an authorized
    /// member space as strictly `PeerRelation::CircleMember` (Shared Table only; never escalates
    /// to `Personal` or `SharedDevice`).
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn bind_space_attested_circle_peer(
        &mut self,
        fingerprint: &str,
        device_id: &str,
        space_fp: &str,
        space_pubkey_b64: &str,
        owner_label: &str,
        circle_ids: &[String],
        now_ms: u64,
    ) -> TrustedPeerProfile {
        let norm = fingerprint.trim().to_ascii_uppercase();
        let active_cids = self.circle_ids();
        let valid_cids: Vec<String> = circle_ids
            .iter()
            .filter(|c| active_cids.contains(c))
            .cloned()
            .collect();

        if !device_id.trim().is_empty() {
            self.trusted_fingerprints
                .insert(norm.clone(), device_id.to_owned());
        }
        self.revoked_fingerprints
            .retain(|f| !f.eq_ignore_ascii_case(&norm));

        let existing = self.peer_profiles.get(&norm).cloned();
        let mut profile = if let Some(mut prev) = existing {
            if !device_id.trim().is_empty() {
                device_id.clone_into(&mut prev.device_id);
            }
            if !owner_label.trim().is_empty() {
                owner_label.clone_into(&mut prev.owner_label);
            }
            if !space_fp.trim().is_empty() {
                space_fp.clone_into(&mut prev.space_fp);
            }
            if !space_pubkey_b64.trim().is_empty() {
                space_pubkey_b64.clone_into(&mut prev.space_pubkey_b64);
            }
            if prev.permanent_relation != Some(PeerRelation::Personal) {
                for c in &valid_cids {
                    if !prev.granted_circles.contains(c) {
                        prev.granted_circles.push(c.clone());
                    }
                }
            }
            prev
        } else {
            TrustedPeerProfile {
                device_id: device_id.to_owned(),
                relation: PeerRelation::CircleMember,
                permanent_relation: Some(PeerRelation::CircleMember),
                owner_label: owner_label.to_owned(),
                space_fp: space_fp.to_owned(),
                space_pubkey_b64: space_pubkey_b64.to_owned(),
                space_attested_only: true,
                granted_circles: valid_cids,
                temporary_circle_grants: Vec::new(),
                policy: PeerAccessPolicy::for_relation(PeerRelation::CircleMember),
            }
        };

        recompute_profile_policy(&mut profile, &active_cids);
        self.peer_profiles.insert(norm, profile.clone());
        let _ = self.reconcile_circle_memberships(now_ms);
        profile
    }

    /// Binds a device whose QUIC TLS certificate was cryptographically attested by our OWN
    /// Personal Space Ed25519 key as `PeerRelation::Personal`, enabling zero-prompt personal mesh
    /// auto-connection across a user's computers.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn bind_space_attested_personal_peer(
        &mut self,
        fingerprint: &str,
        device_id: &str,
        space_fp: &str,
        space_pubkey_b64: &str,
        owner_label: &str,
        now_ms: u64,
    ) -> TrustedPeerProfile {
        let norm = fingerprint.trim().to_ascii_uppercase();
        let active_cids = self.circle_ids();

        if !device_id.trim().is_empty() {
            self.trusted_fingerprints
                .insert(norm.clone(), device_id.to_owned());
        }
        self.revoked_fingerprints
            .retain(|f| !f.eq_ignore_ascii_case(&norm));

        let mut profile = TrustedPeerProfile {
            device_id: device_id.to_owned(),
            relation: PeerRelation::Personal,
            permanent_relation: Some(PeerRelation::Personal),
            owner_label: owner_label.to_owned(),
            space_fp: space_fp.to_owned(),
            space_pubkey_b64: space_pubkey_b64.to_owned(),
            space_attested_only: false,
            granted_circles: Vec::new(),
            temporary_circle_grants: Vec::new(),
            policy: PeerAccessPolicy::for_relation(PeerRelation::Personal),
        };
        recompute_profile_policy(&mut profile, &active_cids);
        self.peer_profiles.insert(norm, profile.clone());
        let _ = self.reconcile_circle_memberships(now_ms);
        profile
    }

    /// Deterministic LWW merge of Shared Circles, `member_spaces`, and `left_circles` tombstones
    /// synchronized from another `PeerRelation::Personal` device of the same user.
    #[allow(clippy::too_many_lines)]
    pub(crate) fn merge_personal_circles(
        &mut self,
        local_space_pubkey_b64: &str,
        remote_circles: &[CircleSyncEntry],
        remote_left: &[(String, u64)],
        now_ms: u64,
    ) -> (bool, ReconcileCirclesResult) {
        let mut changed = false;

        // 1. Merge left-circle tombstones (keep max timestamp per circle_id).
        for (cid, left_at) in remote_left {
            let entry = self.left_circles.entry(cid.clone()).or_insert(0);
            if *left_at > *entry {
                *entry = *left_at;
                changed = true;
            }
        }

        // Remove any local circles superseded by a newer leave tombstone.
        let before_len = self.circles.len();
        self.circles.retain(|c| {
            self.left_circles
                .get(&c.circle_id)
                .is_none_or(|&left_at| left_at <= c.created_at_ms)
        });
        if self.circles.len() != before_len {
            changed = true;
        }

        // 2. Merge remote circles & their member_spaces / revocations.
        for remote in remote_circles {
            if remote.circle_id.trim().is_empty() {
                continue;
            }
            if remote
                .expires_at_ms
                .is_some_and(|exp| exp > 0 && now_ms >= exp)
            {
                continue;
            }
            if self
                .left_circles
                .get(&remote.circle_id)
                .is_some_and(|&left_at| left_at > remote.created_at_ms)
            {
                continue;
            }

            if let Some(local) = self
                .circles
                .iter_mut()
                .find(|c| c.circle_id == remote.circle_id)
            {
                for (pub_b64, rev_at) in &remote.revoked_member_spaces {
                    let slot = local
                        .revoked_member_spaces
                        .entry(pub_b64.clone())
                        .or_insert(0);
                    if *rev_at > *slot {
                        *slot = *rev_at;
                        changed = true;
                    }
                }
                for space in &remote.member_spaces {
                    if space.space_pubkey_b64 == local_space_pubkey_b64
                        || space.space_pubkey_b64.trim().is_empty()
                    {
                        continue;
                    }
                    if local
                        .revoked_member_spaces
                        .get(&space.space_pubkey_b64)
                        .is_some_and(|&rev| rev >= space.added_at_ms)
                    {
                        continue;
                    }
                    if let Some(ex) = local
                        .member_spaces
                        .iter_mut()
                        .find(|s| s.space_pubkey_b64 == space.space_pubkey_b64)
                    {
                        if space.added_at_ms > ex.added_at_ms {
                            ex.added_at_ms = space.added_at_ms;
                            changed = true;
                        }
                        if !space.owner_label.trim().is_empty() && ex.owner_label != space.owner_label {
                            ex.owner_label.clone_from(&space.owner_label);
                            changed = true;
                        }
                    } else {
                        local.member_spaces.push(space.clone());
                        changed = true;
                    }
                }
                // Prune any member_spaces superseded by merged revocations.
                let before_members = local.member_spaces.len();
                local.member_spaces.retain(|s| {
                    s.space_pubkey_b64 != local_space_pubkey_b64
                        && local
                            .revoked_member_spaces
                            .get(&s.space_pubkey_b64)
                            .is_none_or(|&rev| rev < s.added_at_ms)
                });
                if local.member_spaces.len() != before_members {
                    changed = true;
                }
            } else {
                let mut added = CircleMembership::from_sync_entry(remote);
                added.member_spaces.retain(|s| {
                    s.space_pubkey_b64 != local_space_pubkey_b64
                        && !s.space_pubkey_b64.trim().is_empty()
                        && added
                            .revoked_member_spaces
                            .get(&s.space_pubkey_b64)
                            .is_none_or(|&rev| rev < s.added_at_ms)
                });
                self.circles.push(added);
                changed = true;
            }
        }

        // 3. Synchronize peer profiles whose verified space_pubkey_b64 gained or lost circles.
        let active_circles: Vec<(String, Vec<String>)> = self
            .circles
            .iter()
            .filter(|c| !c.is_expired(now_ms))
            .map(|c| {
                (
                    c.circle_id.clone(),
                    c.member_spaces
                        .iter()
                        .map(|s| s.space_pubkey_b64.clone())
                        .collect(),
                )
            })
            .collect();
        for profile in self.peer_profiles.values_mut() {
            if profile.relation == PeerRelation::Personal || profile.space_pubkey_b64.is_empty() {
                continue;
            }
            for (cid, pubkeys) in &active_circles {
                let space_authorized = pubkeys.iter().any(|pk| pk == &profile.space_pubkey_b64);
                if space_authorized {
                    if !profile.granted_circles.contains(cid) {
                        profile.granted_circles.push(cid.clone());
                        changed = true;
                    }
                } else if profile.space_attested_only && profile.granted_circles.contains(cid) {
                    profile.granted_circles.retain(|c| c != cid);
                    changed = true;
                }
            }
        }

        let res = self.reconcile_circle_memberships(now_ms);
        (changed || res.policy_changed, res)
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
                space_pubkey_b64: String::new(),
                space_attested_only: false,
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

    #[test]
    fn space_scoped_circle_sync_auto_binds_member_devices_and_revokes_entire_user_space() {
        // User A (小丁) has circle "我家" with User B's space authorized.
        let mut cfg_a = AppConfig::default();
        let mut home = CircleMembership::create("我家", CirclePreset::Home, None).unwrap();
        home.created_at_ms = 1_000;
        let home_id = home.circle_id.clone();
        cfg_a.circles.push(home);
        assert!(cfg_a.record_circle_member_space(
            &home_id,
            AuthorizedSpace {
                space_fp: "SP-BBBB-2222".to_owned(),
                space_pubkey_b64: "PUBKEY_USER_B".to_owned(),
                owner_label: "家人".to_owned(),
                added_at_ms: 2_000,
            }
        ));

        // User A's second personal device (superbia) starts empty and merges from 小丁.
        let mut cfg_a2 = AppConfig::default();
        let sync_entries: Vec<CircleSyncEntry> =
            cfg_a.circles.iter().map(CircleMembership::to_sync_entry).collect();
        let (changed, _) = cfg_a2.merge_personal_circles("PUBKEY_USER_A", &sync_entries, &[], 3_000);
        assert!(changed);
        assert_eq!(
            cfg_a2.authorized_circles_for_space_pubkey("PUBKEY_USER_B", 3_000),
            vec![home_id.clone()]
        );
        assert!(cfg_a2.has_authorized_space_fp_for_circles(
            "SP-BBBB-2222",
            std::slice::from_ref(&home_id),
            3_000
        ));

        // User B's Windows (never manually paired with superbia) auto-binds via SpaceAttestation:
        // strictly CircleMember (no cross-screen input, isolated clipboard, Shared Table only).
        let bound = cfg_a2.bind_space_attested_circle_peer(
            "9999-DDDD-8888",
            "family-win",
            "SP-BBBB-2222",
            "PUBKEY_USER_B",
            "家人",
            std::slice::from_ref(&home_id),
            3_500,
        );
        assert_eq!(bound.relation, PeerRelation::CircleMember);
        assert!(!bound.policy.input_control);
        assert!(!bound.policy.allows_clipboard_auto_sync());
        assert!(bound.policy.shares_circle(&home_id));
        assert!(bound.space_attested_only);

        // Removing User B's space from "我家" on 小丁 and syncing to superbia revokes family-win.
        let _ = cfg_a.remove_circle_member_space(&home_id, "PUBKEY_USER_B", 4_000);
        let updated_entries: Vec<CircleSyncEntry> =
            cfg_a.circles.iter().map(CircleMembership::to_sync_entry).collect();
        let (changed2, rec2) =
            cfg_a2.merge_personal_circles("PUBKEY_USER_A", &updated_entries, &[], 4_500);
        assert!(changed2);
        assert!(
            rec2.revoked_fingerprints
                .contains(&"9999-DDDD-8888".to_owned()),
            "removing a user space must revoke all auto-attested devices of that user"
        );
        assert!(!cfg_a2.peer_profiles.contains_key("9999-DDDD-8888"));
        assert!(
            cfg_a2
                .authorized_circles_for_space_pubkey("PUBKEY_USER_B", 4_500)
                .is_empty()
        );

        // Leaving the circle records a tombstone preventing resurrection from an offline Personal peer.
        let _ = cfg_a.leave_circle(&home_id, 5_000);
        let left_vec: Vec<(String, u64)> = cfg_a
            .left_circles
            .iter()
            .map(|(k, &v)| (k.clone(), v))
            .collect();
        let (changed3, _) = cfg_a2.merge_personal_circles("PUBKEY_USER_A", &[], &left_vec, 5_500);
        assert!(changed3);
        assert!(cfg_a2.circles.is_empty());
        // Stale older snapshot from an offline device must NOT resurrect the left circle!
        let (resurrected, _) =
            cfg_a2.merge_personal_circles("PUBKEY_USER_A", &sync_entries, &[], 6_000);
        assert!(!resurrected);
        assert!(cfg_a2.circles.is_empty());
    }
}
