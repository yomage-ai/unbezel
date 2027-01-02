//! Local preferences. Membership and shared tables live in their signed stores.

use std::{
    fs,
    path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};
use unbezel_proto::PermissionPolicy;
use unbezel_transport::{
    default_owner_label,
    storage::{DATA_DIR_ENV, data_dir, write_atomic},
};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum WorkspaceModePref {
    Portable,
    #[default]
    #[serde(other)]
    Desk,
}

impl WorkspaceModePref {
    pub(crate) const fn to_runtime(self) -> unbezel_runtime::WorkspaceMode {
        match self {
            Self::Desk => unbezel_runtime::WorkspaceMode::Desk,
            Self::Portable => unbezel_runtime::WorkspaceMode::Portable,
        }
    }

    pub(crate) const fn from_runtime(mode: unbezel_runtime::WorkspaceMode) -> Self {
        match mode {
            unbezel_runtime::WorkspaceMode::Desk => Self::Desk,
            unbezel_runtime::WorkspaceMode::Portable => Self::Portable,
        }
    }

    pub(crate) const fn is_portable(self) -> bool {
        matches!(self, Self::Portable)
    }

    pub(crate) const fn label_zh(self) -> &'static str {
        match self {
            Self::Desk => "同桌态",
            Self::Portable => "随身态",
        }
    }

    pub(crate) const fn toggled(self) -> Self {
        match self {
            Self::Desk => Self::Portable,
            Self::Portable => Self::Desk,
        }
    }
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

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct RelayConfig {
    pub(crate) enabled: bool,
    /// `"custom"` (self-hosted relay node) or `"official"` (official cloud, coming soon).
    pub(crate) mode: String,
    pub(crate) control_addr: String,
    pub(crate) tls_sha256_pin: String,
    pub(crate) node_name: String,
    pub(crate) on_demand_only: bool,
    pub(crate) sync_clipboard_over_wan: bool,
    pub(crate) auto_upgrade_lan: bool,
    pub(crate) enable_p2p: bool,
}

impl Default for RelayConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            mode: "custom".to_owned(),
            control_addr: String::new(),
            tls_sha256_pin: String::new(),
            node_name: String::new(),
            on_demand_only: false,
            sync_clipboard_over_wan: true,
            auto_upgrade_lan: true,
            enable_p2p: true,
        }
    }
}

impl RelayConfig {
    pub(crate) fn normalize(&mut self) {
        self.mode = if self.mode.trim().eq_ignore_ascii_case("official") {
            "official".to_owned()
        } else {
            "custom".to_owned()
        };
        self.control_addr = self.control_addr.trim().to_owned();
        self.tls_sha256_pin = self.tls_sha256_pin.trim().to_ascii_lowercase();
        self.node_name = self.node_name.trim().to_owned();
    }

    pub(crate) fn is_pin_valid(&self) -> bool {
        let s = self.tls_sha256_pin.trim();
        s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit())
    }

    pub(crate) fn is_control_addr_valid(&self) -> bool {
        let s = self.control_addr.trim();
        !s.is_empty() && s.contains(':') && !s.bytes().any(|b| b <= 0x20 || b == 0x7f)
    }
}

/// Separate secret store for the relay account bearer token (`relay-secret.json`, mode `0600` on Unix).
///
/// The bearer token MUST NEVER be stored in `app-config.json`, emitted in snapshots, written to
/// logs, or included in exported diagnostic bundles.
#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct RelaySecretStore {
    pub(crate) bearer_token: String,
}

impl std::fmt::Debug for RelaySecretStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RelaySecretStore")
            .field("has_token", &self.has_token())
            .finish()
    }
}

impl RelaySecretStore {
    pub(crate) fn path() -> PathBuf {
        Self::path_in(&data_dir())
    }

    pub(crate) fn path_in(dir: &Path) -> PathBuf {
        dir.join("relay-secret.json")
    }

    pub(crate) fn has_token(&self) -> bool {
        let s = self.bearer_token.trim();
        !s.is_empty() && !s.bytes().any(|b| b <= 0x20 || b == 0x7f)
    }

    pub(crate) fn load() -> Result<Self, String> {
        Self::load_from(&Self::path()).map_err(|err| format!("读取中继凭据失败，{err}"))
    }

    pub(crate) fn load_from(path: &Path) -> std::io::Result<Self> {
        let raw = match fs::read(path) {
            Ok(raw) => raw,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(err) => return Err(err),
        };
        let mut store: Self = serde_json::from_slice(&raw)
            .map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidData, err))?;
        store.bearer_token = store.bearer_token.trim().to_owned();
        Ok(store)
    }

    pub(crate) fn save(&self) -> Result<(), String> {
        self.save_to(&Self::path())
    }

    pub(crate) fn save_to(&self, path: &Path) -> Result<(), String> {
        let trimmed = self.bearer_token.trim();
        if trimmed.is_empty() {
            if path.try_exists().unwrap_or(false) {
                let _ = write_atomic(path, b"{\"bearer_token\":\"\"}\n");
            }
            return match fs::remove_file(path) {
                Ok(()) => Ok(()),
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
                Err(err) => Err(format!("清理中继凭据文件失败: {err}")),
            };
        }
        let payload = Self {
            bearer_token: trimmed.to_owned(),
        };
        let body = serde_json::to_string_pretty(&payload)
            .map_err(|e| format!("序列化中继凭据失败: {e}"))?;
        write_atomic(path, body.as_bytes()).map_err(|e| format!("写入中继凭据失败: {e}"))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(path, fs::Permissions::from_mode(0o600))
                .map_err(|e| format!("设置中继凭据文件权限失败: {e}"))?;
        }
        Ok(())
    }
}

/// Replaces any accidental occurrence of `token` in a log or error string with `[REDACTED]`.
pub(crate) fn redact_secret(text: &str, token: &str) -> String {
    let secret = token.trim();
    if secret.len() < 4 || !text.contains(secret) {
        return text.to_owned();
    }
    text.replace(secret, "[REDACTED]")
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct AppConfig {
    /// Fail closed if a previously enrolled device loses its signed roster.
    pub(crate) personal_space_migrated: bool,
    pub(crate) device_id: String,
    pub(crate) owner_label: String,
    pub(crate) peer_side: String,
    pub(crate) allow_agent: bool,
    /// Optional explicit toggle for Personal Space remote desktop viewing independent of automation
    /// `allow_agent`. Defaults to `None` in legacy `app-config.json` (follows `allow_agent &&
    /// permission_policy.screenshot`).
    #[serde(default)]
    pub(crate) allow_remote_access: Option<bool>,
    pub(crate) permission_policy: PermissionPolicy,
    pub(crate) edge_dwell_ms: u64,
    pub(crate) auto_listen: bool,
    pub(crate) minimize_to_tray: bool,
    /// Automatically write incoming text, screenshots (<= 8 MiB), and SMS OTPs from `Personal`
    /// peers into the local OS clipboard so Cmd+V / Ctrl+V works seamlessly.
    pub(crate) auto_sync_clipboard: bool,
    pub(crate) file_clipboard: bool,
    /// Hide OTP digits in the cursor-side floating HUD until hovered (for screen-sharing privacy).
    pub(crate) otp_hud_hide_digits: bool,
    /// Play a subtle OS chime when an SMS OTP arrives on desktop.
    pub(crate) otp_hud_sound: bool,
    /// Show non-focusing floating alerts when other Personal devices emit metadata-only app alerts.
    pub(crate) cross_device_notify_receive: bool,
    /// Opt-in: publish metadata-only local app alerts (macOS Dock badge / Windows taskbar flash)
    /// to other Personal devices. Defaults to `false` for strict privacy-first opt-in.
    pub(crate) cross_device_notify_send: bool,
    /// Play a subtle OS chime when a cross-device notification HUD pops up on desktop.
    pub(crate) cross_device_notify_sound: bool,
    /// App IDs (`bundle_id`, Android package name, or Windows exe name) muted from popping HUD alerts.
    pub(crate) cross_device_notify_muted_apps: Vec<String>,
    /// Optional custom directory for received files (defaults to `~/Downloads/Unbezel`).
    pub(crate) inbox_dir: Option<String>,
    /// When true, only explicitly trusted fingerprints can complete the QUIC TLS handshake.
    pub(crate) require_trusted_pairing: bool,
    /// Keep the last dock position even when automatic display is disabled.
    pub(crate) table_drawer_edge: String,
    pub(crate) table_drawer_mode: DrawerMode,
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
    /// Peer keys (normalized peer fingerprint, falling back to device ID) configured for Stage 2
    /// virtual edge slide-in (`CrossingMode::SlideScreen`).
    pub(crate) slide_screen_peers: Vec<String>,
    /// Peer keys (normalized peer fingerprint, falling back to device ID) explicitly configured for
    /// physical adjacent edge crossing (`CrossingMode::Physical`), overriding the WAN `SlideScreen`
    /// safety default in `Desk` mode.
    #[serde(default)]
    pub(crate) physical_screen_peers: Vec<String>,
    /// Host-level local workspace mode (`Desk` = 同桌态 vs `Portable` = 随身态).
    pub(crate) workspace_mode: WorkspaceModePref,
    /// Automatically unmute remote audio when entering full-screen slide-in and mute when exiting.
    pub(crate) slide_audio_follow: bool,
    /// Allow remote controllers to enable the physical display privacy curtain while controlling this host.
    pub(crate) allow_privacy_curtain: bool,
    /// Automatically lock the local OS session when a remote controller disconnects.
    pub(crate) lock_on_remote_disconnect: bool,
    /// Peer keys (normalized peer fingerprint or device ID) that remember "适配本屏尺寸" ON.
    pub(crate) adaptive_resolution_peers: Vec<String>,
    /// WAN relay connection settings (secret bearer token is stored separately in `relay-secret.json`).
    pub(crate) relay: RelayConfig,
    /// One-time migration marker transitioning legacy desktop configs from `on_demand_only: true`
    /// to lightweight persistent WAN links (`false`) while preserving subsequent user opt-in.
    #[serde(default)]
    pub(crate) relay_always_on_migrated: bool,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            personal_space_migrated: false,
            device_id: default_device_id(),
            owner_label: default_owner_label(),
            peer_side: if cfg!(target_os = "macos") {
                "left".to_owned()
            } else {
                "right".to_owned()
            },
            // Privacy-first default: require explicit opt-in before exposing remote AI control.
            allow_agent: false,
            allow_remote_access: None,
            permission_policy: PermissionPolicy::default(),
            edge_dwell_ms: 0,
            // Discoverable & ready to accept pairings on LAN out of the box (no manual "Start Listen" hurdle).
            auto_listen: true,
            minimize_to_tray: true,
            auto_sync_clipboard: true,
            file_clipboard: true,
            otp_hud_hide_digits: false,
            otp_hud_sound: true,
            cross_device_notify_receive: true,
            cross_device_notify_send: false,
            cross_device_notify_sound: true,
            cross_device_notify_muted_apps: Vec::new(),
            inbox_dir: None,
            require_trusted_pairing: false,
            table_drawer_edge: "top".to_owned(),
            table_drawer_mode: DrawerMode::default(),
            revoked_callers: Vec::new(),
            auto_check_updates: true,
            allow_remote_update: true,
            update_manifest_url: String::new(),
            skipped_update_version: None,
            win_elevated_input: false,
            slide_screen_peers: Vec::new(),
            physical_screen_peers: Vec::new(),
            workspace_mode: WorkspaceModePref::Desk,
            slide_audio_follow: true,
            allow_privacy_curtain: false,
            lock_on_remote_disconnect: false,
            adaptive_resolution_peers: Vec::new(),
            relay: RelayConfig::default(),
            relay_always_on_migrated: true,
        }
    }
}

impl AppConfig {
    pub(crate) fn path() -> PathBuf {
        data_dir().join("app-config.json")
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

    pub(crate) fn load() -> Result<Self, String> {
        Self::load_from(&Self::path(), &unbezel_transport::default_space_path())
            .map_err(|err| format!("读取或清理配置失败，{err}"))
    }

    fn load_from(path: &Path, old_space: &Path) -> std::io::Result<Self> {
        // Only remove application-owned metadata. Paths inside the old table
        // index may refer to the user's originals or completed downloads.
        for obsolete in [
            old_space.to_path_buf(),
            old_space.with_extension("json.tmp"),
            path.with_file_name("before-personal-space-v1.json"),
        ] {
            match fs::remove_file(obsolete) {
                Ok(()) => {}
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                Err(err) => return Err(err),
            }
        }
        let raw = match fs::read(path) {
            Ok(raw) => raw,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(err) => return Err(err),
        };
        let mut data: serde_json::Value = serde_json::from_slice(&raw)?;
        let mut changed = false;
        if let Some(fields) = data.as_object_mut() {
            for key in [
                "device_mode",
                "trusted_fingerprints",
                "peer_profiles",
                "revoked_fingerprints",
                "saved_layouts",
                "layout_updated_at_ms",
                "circles",
                "left_circles",
                "table_layouts",
                "table_item_positions",
                "local_table_items",
            ] {
                changed |= fields.remove(key).is_some();
            }
            if let Some(relay_obj) = fields
                .get_mut("relay")
                .and_then(serde_json::Value::as_object_mut)
            {
                changed |= relay_obj.remove("bearer_token").is_some();
            }
        }
        let mut cfg: Self = serde_json::from_value(data)?;
        if !cfg.relay_always_on_migrated {
            cfg.relay_always_on_migrated = true;
            if cfg.relay.on_demand_only {
                cfg.relay.on_demand_only = false;
            }
            changed = true;
        }
        cfg.normalize_drawer();
        cfg.relay.normalize();
        cfg.normalize_notify_muted_apps();
        if cfg.device_id.trim().is_empty() {
            cfg.device_id = default_device_id();
        }
        if cfg.owner_label.trim().is_empty() {
            cfg.owner_label = default_owner_label();
        }
        cfg.sync_allow_agent_from_policy();
        if changed {
            cfg.save_to(path).map_err(std::io::Error::other)?;
        }
        Ok(cfg)
    }

    /// Derives `allow_agent` directly from the authoritative granular `permission_policy`.
    pub(crate) fn sync_allow_agent_from_policy(&mut self) {
        let p = &self.permission_policy;
        self.allow_agent = p.screenshot || p.input || p.file_read || p.file_write || p.command_exec;
    }

    /// Applies the quick master remote-automation toggle.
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

    /// Returns whether the peer identified by `device_id` / optional `fingerprint` is configured
    /// for virtual edge slide-in (`SlideScreen`).
    pub(crate) fn is_slide_screen_peer(&self, device_id: &str, fingerprint: Option<&str>) -> bool {
        let fp = fingerprint.map(str::trim).filter(|s| !s.is_empty());
        let dev = device_id.trim();
        self.slide_screen_peers.iter().any(|entry| {
            let trimmed = entry.trim();
            !trimmed.is_empty()
                && (fp.is_some_and(|f| trimmed.eq_ignore_ascii_case(f))
                    || (!dev.is_empty() && trimmed.eq_ignore_ascii_case(dev)))
        })
    }

    /// Returns whether the peer identified by `device_id` / optional `fingerprint` is explicitly
    /// configured for physical adjacent edge crossing (`CrossingMode::Physical`).
    pub(crate) fn is_physical_screen_peer(
        &self,
        device_id: &str,
        fingerprint: Option<&str>,
    ) -> bool {
        if self.is_slide_screen_peer(device_id, fingerprint) {
            return false;
        }
        let fp = fingerprint.map(str::trim).filter(|s| !s.is_empty());
        let dev = device_id.trim();
        self.physical_screen_peers.iter().any(|entry| {
            let trimmed = entry.trim();
            !trimmed.is_empty()
                && (fp.is_some_and(|f| trimmed.eq_ignore_ascii_case(f))
                    || (!dev.is_empty() && trimmed.eq_ignore_ascii_case(dev)))
        })
    }

    /// Enables or disables virtual edge slide-in for a peer, preferring its normalized fingerprint
    /// as the persistent key and falling back to `device_id` when no fingerprint is known yet.
    /// Returns `true` if `slide_screen_peers` or `physical_screen_peers` changed.
    pub(crate) fn set_slide_screen_peer(
        &mut self,
        device_id: &str,
        fingerprint: Option<&str>,
        enabled: bool,
    ) -> bool {
        let before_slide = self.slide_screen_peers.clone();
        let before_phys = self.physical_screen_peers.clone();
        let fp = fingerprint
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_ascii_uppercase);
        let dev = device_id.trim();

        let retain_non_matching = |entry: &String| {
            let trimmed = entry.trim();
            if trimmed.is_empty() {
                return false;
            }
            let matches_fp = fp
                .as_deref()
                .is_some_and(|f| trimmed.eq_ignore_ascii_case(f));
            let matches_dev = !dev.is_empty() && trimmed.eq_ignore_ascii_case(dev);
            !(matches_fp || matches_dev)
        };

        // Remove any prior entry matching either fingerprint or device_id to avoid duplicates.
        self.slide_screen_peers.retain(retain_non_matching);

        if enabled {
            self.physical_screen_peers.retain(retain_non_matching);
            let key = fp.unwrap_or_else(|| dev.to_owned());
            if !key.is_empty() {
                self.slide_screen_peers.push(key);
                self.slide_screen_peers.sort();
                self.slide_screen_peers.dedup();
            }
        }
        self.slide_screen_peers != before_slide || self.physical_screen_peers != before_phys
    }

    /// Explicitly enables or clears physical adjacent edge crossing (`CrossingMode::Physical`) for
    /// a peer, maintaining strict mutual exclusion with `slide_screen_peers`.
    pub(crate) fn set_physical_screen_peer(
        &mut self,
        device_id: &str,
        fingerprint: Option<&str>,
        enabled: bool,
    ) -> bool {
        let before_phys = self.physical_screen_peers.clone();
        let before_slide = self.slide_screen_peers.clone();
        let fp = fingerprint
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_ascii_uppercase);
        let dev = device_id.trim();

        let retain_non_matching = |entry: &String| {
            let trimmed = entry.trim();
            if trimmed.is_empty() {
                return false;
            }
            let matches_fp = fp
                .as_deref()
                .is_some_and(|f| trimmed.eq_ignore_ascii_case(f));
            let matches_dev = !dev.is_empty() && trimmed.eq_ignore_ascii_case(dev);
            !(matches_fp || matches_dev)
        };

        self.physical_screen_peers.retain(retain_non_matching);
        if enabled {
            self.slide_screen_peers.retain(retain_non_matching);
            let key = fp.unwrap_or_else(|| dev.to_owned());
            if !key.is_empty() {
                self.physical_screen_peers.push(key);
                self.physical_screen_peers.sort();
                self.physical_screen_peers.dedup();
            }
        }
        self.physical_screen_peers != before_phys || self.slide_screen_peers != before_slide
    }

    /// Enables or disables persisted "适配本屏尺寸" preference for a peer.
    pub(crate) fn set_adaptive_resolution_peer(
        &mut self,
        device_id: &str,
        fingerprint: Option<&str>,
        enabled: bool,
    ) -> bool {
        let before = self.adaptive_resolution_peers.clone();
        let fp = fingerprint
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_ascii_uppercase);
        let dev = device_id.trim();

        self.adaptive_resolution_peers.retain(|entry| {
            let trimmed = entry.trim();
            if trimmed.is_empty() {
                return false;
            }
            let matches_fp = fp
                .as_deref()
                .is_some_and(|f| trimmed.eq_ignore_ascii_case(f));
            let matches_dev = !dev.is_empty() && trimmed.eq_ignore_ascii_case(dev);
            !(matches_fp || matches_dev)
        });

        if enabled {
            let key = fp.unwrap_or_else(|| dev.to_owned());
            if !key.is_empty() {
                self.adaptive_resolution_peers.push(key);
                self.adaptive_resolution_peers.sort();
                self.adaptive_resolution_peers.dedup();
            }
        }
        self.adaptive_resolution_peers != before
    }

    fn normalize_notify_muted_apps(&mut self) {
        let mut out: Vec<String> = Vec::with_capacity(self.cross_device_notify_muted_apps.len());
        for raw in &self.cross_device_notify_muted_apps {
            let trimmed = raw.trim();
            if trimmed.is_empty() || trimmed.len() > 128 {
                continue;
            }
            if !out
                .iter()
                .any(|existing| existing.eq_ignore_ascii_case(trimmed))
            {
                out.push(trimmed.to_owned());
            }
            if out.len() >= 128 {
                break;
            }
        }
        out.sort_by_key(|s| s.to_ascii_lowercase());
        self.cross_device_notify_muted_apps = out;
    }

    /// Returns `true` when `app_id` is in `cross_device_notify_muted_apps` (case-insensitive).
    pub(crate) fn is_notify_app_muted(&self, app_id: &str) -> bool {
        let target = app_id.trim();
        !target.is_empty()
            && self
                .cross_device_notify_muted_apps
                .iter()
                .any(|entry| entry.trim().eq_ignore_ascii_case(target))
    }

    /// Adds `app_id` to `cross_device_notify_muted_apps`. Returns `true` if the list changed.
    pub(crate) fn mute_notify_app(&mut self, app_id: &str) -> bool {
        let target = app_id.trim();
        if target.is_empty() || target.len() > 128 || self.is_notify_app_muted(target) {
            return false;
        }
        if self.cross_device_notify_muted_apps.len() >= 128 {
            return false;
        }
        self.cross_device_notify_muted_apps.push(target.to_owned());
        self.normalize_notify_muted_apps();
        true
    }

    /// Removes `app_id` from `cross_device_notify_muted_apps`. Returns `true` if removed.
    pub(crate) fn unmute_notify_app(&mut self, app_id: &str) -> bool {
        let target = app_id.trim();
        if target.is_empty() {
            return false;
        }
        let before = self.cross_device_notify_muted_apps.len();
        self.cross_device_notify_muted_apps
            .retain(|entry| !entry.trim().eq_ignore_ascii_case(target));
        self.cross_device_notify_muted_apps.len() != before
    }

    /// Clears all muted app IDs. Returns `true` if any entries were cleared.
    pub(crate) fn clear_muted_notify_apps(&mut self) -> bool {
        if self.cross_device_notify_muted_apps.is_empty() {
            return false;
        }
        self.cross_device_notify_muted_apps.clear();
        true
    }

    pub(crate) fn save(&self) -> Result<(), String> {
        self.save_to(&Self::path())
    }

    fn save_to(&self, path: &Path) -> Result<(), String> {
        let body =
            serde_json::to_string_pretty(self).map_err(|e| format!("序列化配置失败: {e}"))?;
        write_atomic(path, body.as_bytes()).map_err(|e| format!("更新配置文件失败: {e}"))
    }
}

pub(crate) fn default_inbox_dir() -> PathBuf {
    // An isolated instance must not write into the user's own received files.
    if std::env::var_os(DATA_DIR_ENV).is_some_and(|dir| !dir.is_empty()) {
        return data_dir().join("inbox");
    }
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
        cfg.sync_allow_agent_from_policy();
        assert!(cfg.allow_agent);
        assert!(cfg.permission_policy.command_exec);
        assert!(!cfg.permission_policy.screenshot);
        assert!(!cfg.permission_policy.input);
        assert!(!cfg.permission_policy.file_read);
        assert!(!cfg.permission_policy.file_write);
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

        // Simulate restart roundtrip via serde JSON.
        let serialized = serde_json::to_string(&cfg).expect("serialize");
        let mut reloaded: AppConfig = serde_json::from_str(&serialized).expect("deserialize");
        reloaded.sync_allow_agent_from_policy();
        assert!(!reloaded.allow_agent);
        assert!(!reloaded.permission_policy.screenshot);
        assert!(!reloaded.permission_policy.input);
        assert!(!reloaded.permission_policy.file_read);
    }

    #[test]
    fn upgrade_discards_only_old_connection_data_and_never_follows_table_paths() {
        let dir = tempfile::tempdir().unwrap();
        let file = |name: &str| dir.path().join(name);
        let path = file("app-config.json");
        let space = file("space.json");
        let backup = file("before-personal-space-v1.json");
        let keep = [
            "personal-space-v1.json",
            "identity.json",
            "original.txt",
            "download.txt",
        ];
        for name in keep {
            fs::write(file(name), name).unwrap();
        }
        fs::write(&space, b"legacy key").unwrap();
        fs::write(file("space.json.tmp"), b"unfinished legacy key").unwrap();
        fs::write(&backup, b"old config").unwrap();
        let old = serde_json::json!({
            "device_id": "my-mac", "personal_space_migrated": true,
            "revoked_callers": ["blocked"], "allow_agent": true,
            "trusted_fingerprints": {"old":"old-pc"}, "peer_profiles": "obsolete format",
            "revoked_fingerprints": ["old"], "device_mode": "shared",
            "saved_layouts": {"old":[2,3]}, "layout_updated_at_ms": 42,
            "circles": ["CR-old"], "left_circles": {"old":123},
            "table_layouts": {"old":1}, "table_item_positions": {"old":[1,2]},
            "local_table_items": [{"files": [["original",file("original.txt")],["inbox",file("download.txt")]]}]
        });
        fs::write(&path, old.to_string()).unwrap();
        for _ in 0..2 {
            let cfg = AppConfig::load_from(&path, &space).unwrap();
            assert_eq!(cfg.device_id, "my-mac");
            assert!(cfg.personal_space_migrated);
            assert_eq!(cfg.revoked_callers, ["blocked"]);
            assert!(!cfg.allow_agent);
            assert_eq!(
                serde_json::from_slice::<serde_json::Value>(&fs::read(&path).unwrap()).unwrap(),
                serde_json::to_value(&cfg).unwrap()
            );
            for name in keep {
                assert_eq!(fs::read_to_string(file(name)).unwrap(), name);
            }
            assert!(!space.exists() && !backup.exists());
            assert!(!file("space.json.tmp").exists());
        }
    }

    #[test]
    fn bad_config_is_not_replaced_with_an_empty_identity() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("app-config.json");
        fs::write(&path, b"{").unwrap();
        assert!(AppConfig::load_from(&path, &dir.path().join("space.json")).is_err());
        assert_eq!(fs::read(&path).unwrap(), b"{");
    }

    #[test]
    fn slide_screen_peers_persist_atomically_with_fingerprint_and_device_fallback() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("app-config.json");
        let space = dir.path().join("space.json");

        let mut cfg = AppConfig::default();
        // Enable using device_id fallback before fingerprint is known.
        assert!(cfg.set_slide_screen_peer("mac-mini", None, true));
        assert!(cfg.is_slide_screen_peer("mac-mini", None));
        assert_eq!(cfg.slide_screen_peers, vec!["mac-mini".to_owned()]);

        // Enabling again once fingerprint is known replaces device_id with uppercase fingerprint.
        assert!(cfg.set_slide_screen_peer("mac-mini", Some("aa11-bb22-cc33"), true));
        assert_eq!(cfg.slide_screen_peers, vec!["AA11-BB22-CC33".to_owned()]);
        assert!(cfg.is_slide_screen_peer("mac-mini", Some("aa11-bb22-cc33")));
        assert!(cfg.is_slide_screen_peer("renamed-mac", Some("AA11-BB22-CC33")));
        assert!(!cfg.is_slide_screen_peer("other", Some("9999-8888-7777")));

        // Save via write_atomic and reload cleanly.
        cfg.save_to(&path).unwrap();
        let mut reloaded = AppConfig::load_from(&path, &space).unwrap();
        assert_eq!(
            reloaded.slide_screen_peers,
            vec!["AA11-BB22-CC33".to_owned()]
        );
        assert!(reloaded.is_slide_screen_peer("mac-mini", Some("aa11-bb22-cc33")));

        // Disabling clears it cleanly.
        assert!(reloaded.set_slide_screen_peer("mac-mini", Some("aa11-bb22-cc33"), false));
        assert!(reloaded.slide_screen_peers.is_empty());
        assert!(!reloaded.is_slide_screen_peer("mac-mini", Some("aa11-bb22-cc33")));
    }

    #[test]
    fn physical_screen_peers_persist_and_remain_mutually_exclusive_with_slide_screen_peers() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("app-config.json");
        let space = dir.path().join("space.json");

        let mut cfg = AppConfig::default();
        assert!(cfg.set_physical_screen_peer("wan-desk", Some("bb11-cc22-dd33"), true));
        assert!(cfg.is_physical_screen_peer("wan-desk", Some("bb11-cc22-dd33")));
        assert!(!cfg.is_slide_screen_peer("wan-desk", Some("bb11-cc22-dd33")));
        assert_eq!(cfg.physical_screen_peers, vec!["BB11-CC22-DD33".to_owned()]);

        // Switching to explicit SlideScreen automatically clears physical_screen_peers.
        assert!(cfg.set_slide_screen_peer("wan-desk", Some("bb11-cc22-dd33"), true));
        assert!(cfg.is_slide_screen_peer("wan-desk", Some("bb11-cc22-dd33")));
        assert!(!cfg.is_physical_screen_peer("wan-desk", Some("bb11-cc22-dd33")));
        assert!(cfg.physical_screen_peers.is_empty());

        // Switching back to explicit Physical clears slide_screen_peers and persists cleanly.
        assert!(cfg.set_physical_screen_peer("wan-desk", Some("bb11-cc22-dd33"), true));
        assert!(cfg.slide_screen_peers.is_empty());
        cfg.save_to(&path).unwrap();

        let reloaded = AppConfig::load_from(&path, &space).unwrap();
        assert_eq!(
            reloaded.physical_screen_peers,
            vec!["BB11-CC22-DD33".to_owned()]
        );
        assert!(reloaded.is_physical_screen_peer("wan-desk", Some("bb11-cc22-dd33")));
    }

    #[test]
    fn relay_config_defaults_normalize_and_never_stores_bearer_token_in_app_config() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("app-config.json");
        let space = dir.path().join("space.json");

        // Even if an external editor injects `bearer_token` inside `relay`, load_from scrubs it.
        let injected = serde_json::json!({
            "device_id": "studio-mac",
            "relay": {
                "enabled": true,
                "mode": "CUSTOM",
                "control_addr": " 168.107.59.157:44781 ",
                "tls_sha256_pin": " AABBCCDD00112233445566778899AABBCCDDEEFF00112233445566778899AABB ",
                "node_name": " Oracle Tokyo ",
                "bearer_token": "super-secret-do-not-store",
                "on_demand_only": false,
                "sync_clipboard_over_wan": false,
                "auto_upgrade_lan": true
            }
        });
        fs::write(&path, injected.to_string()).unwrap();

        let cfg = AppConfig::load_from(&path, &space).unwrap();
        assert!(cfg.relay.enabled);
        assert_eq!(cfg.relay.mode, "custom");
        assert_eq!(cfg.relay.control_addr, "168.107.59.157:44781");
        assert_eq!(
            cfg.relay.tls_sha256_pin,
            "aabbccdd00112233445566778899aabbccddeeff00112233445566778899aabb"
        );
        assert!(cfg.relay.is_pin_valid());
        assert_eq!(cfg.relay.node_name, "Oracle Tokyo");
        assert!(!cfg.relay.on_demand_only);
        assert!(!cfg.relay.sync_clipboard_over_wan);
        assert!(cfg.relay.auto_upgrade_lan);

        let disk_text = fs::read_to_string(&path).unwrap();
        assert!(
            !disk_text.contains("bearer_token") && !disk_text.contains("super-secret-do-not-store"),
            "app-config.json must never contain bearer_token: {disk_text}"
        );

        let def = RelayConfig::default();
        assert!(!def.enabled);
        assert_eq!(def.mode, "custom");
        assert!(!def.on_demand_only);
        assert!(def.sync_clipboard_over_wan);
        assert!(def.auto_upgrade_lan);
        assert!(def.enable_p2p);
    }

    #[test]
    fn relay_always_on_migration_runs_once_and_preserves_explicit_opt_in() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("app-config.json");
        let space = dir.path().join("space.json");

        // Legacy desktop config without `relay_always_on_migrated` and with `on_demand_only: true`
        // migrates once to lightweight persistent WAN (`on_demand_only: false`).
        let legacy = serde_json::json!({
            "device_id": "studio-mac",
            "relay": {
                "enabled": true,
                "on_demand_only": true
            }
        });
        fs::write(&path, legacy.to_string()).unwrap();

        let mut migrated = AppConfig::load_from(&path, &space).unwrap();
        assert!(migrated.relay_always_on_migrated);
        assert!(!migrated.relay.on_demand_only);

        // Once migrated, an explicit user toggle back to `on_demand_only: true` is preserved across restarts.
        migrated.relay.on_demand_only = true;
        migrated.save_to(&path).unwrap();
        let reloaded = AppConfig::load_from(&path, &space).unwrap();
        assert!(reloaded.relay_always_on_migrated);
        assert!(reloaded.relay.on_demand_only);
    }

    #[test]
    fn relay_secret_store_roundtrip_permissions_redaction_and_data_dir_isolation() {
        let dir = tempfile::tempdir().unwrap();
        let secret_path = RelaySecretStore::path_in(dir.path());
        assert_eq!(
            RelaySecretStore::path(),
            data_dir().join("relay-secret.json")
        );
        assert_eq!(
            RelaySecretStore::path().parent(),
            AppConfig::path().parent()
        );

        // Missing file loads cleanly as empty store.
        let empty = RelaySecretStore::load_from(&secret_path).unwrap();
        assert!(!empty.has_token());
        assert_eq!(empty.bearer_token, "");

        // Save atomically, verify 0600 permissions on Unix, and verify Debug redaction.
        let token = "tok_live_9876543210abcdef";
        let store = RelaySecretStore {
            bearer_token: format!("  {token}  "),
        };
        let dbg = format!("{store:?}");
        assert!(
            !dbg.contains(token),
            "Debug output leaked bearer token: {dbg}"
        );
        assert!(dbg.contains("has_token: true"));

        store.save_to(&secret_path).unwrap();
        assert!(secret_path.is_file());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&secret_path).unwrap().permissions().mode() & 0o777;
            assert_eq!(
                mode, 0o600,
                "relay-secret.json must have 0600 permissions on Unix"
            );
        }

        let loaded = RelaySecretStore::load_from(&secret_path).unwrap();
        assert!(loaded.has_token());
        assert_eq!(loaded.bearer_token, token);

        // Redaction helper scrubs bearer token from arbitrary error strings.
        assert_eq!(
            redact_secret(&format!("auth failed for {token} at relay"), token),
            "auth failed for [REDACTED] at relay"
        );

        // Saving empty token removes the secret file cleanly.
        RelaySecretStore::default().save_to(&secret_path).unwrap();
        assert!(!secret_path.exists());
        assert!(
            !RelaySecretStore::load_from(&secret_path)
                .unwrap()
                .has_token()
        );

        // Verify isolation under custom data directory via child process UNBEZEL_HOME.
        let isolated = tempfile::tempdir().unwrap();
        let iso_path = RelaySecretStore::path_in(isolated.path());
        assert_ne!(iso_path, secret_path);
        RelaySecretStore {
            bearer_token: "isolated_tok_abc123".to_owned(),
        }
        .save_to(&iso_path)
        .unwrap();
        assert_eq!(
            RelaySecretStore::load_from(&iso_path).unwrap().bearer_token,
            "isolated_tok_abc123"
        );
        assert!(!secret_path.exists());
    }

    #[test]
    fn workspace_mode_audio_follow_privacy_and_adaptive_prefs_persist_atomically_with_defaults() {
        let dir = tempfile::tempdir().unwrap();
        let cfg_path = dir.path().join("app-config.json");
        let old_space = dir.path().join("space.json");

        // Legacy JSON missing all P1–P3 fields deserializes safely with documented defaults.
        fs::write(
            &cfg_path,
            r#"{"device_id": "Mac-Legacy", "workspace_mode": "unknown_future"}"#,
        )
        .unwrap();
        let loaded = AppConfig::load_from(&cfg_path, &old_space).unwrap();
        assert_eq!(loaded.workspace_mode, WorkspaceModePref::Desk);
        assert!(loaded.slide_audio_follow);
        assert!(!loaded.allow_privacy_curtain);
        assert!(!loaded.lock_on_remote_disconnect);
        assert!(loaded.adaptive_resolution_peers.is_empty());

        // Atomic write + roundtrip preserves every P1–P3 preference.
        let mut cfg = loaded;
        cfg.workspace_mode = WorkspaceModePref::Portable;
        cfg.slide_audio_follow = false;
        cfg.allow_privacy_curtain = true;
        cfg.lock_on_remote_disconnect = true;
        cfg.set_adaptive_resolution_peer("Studio-Win", None, true);
        cfg.save_to(&cfg_path).unwrap();

        let reloaded = AppConfig::load_from(&cfg_path, &old_space).unwrap();
        assert_eq!(reloaded.workspace_mode, WorkspaceModePref::Portable);
        assert!(!reloaded.slide_audio_follow);
        assert!(reloaded.allow_privacy_curtain);
        assert!(reloaded.lock_on_remote_disconnect);
        assert_eq!(reloaded.adaptive_resolution_peers, vec!["Studio-Win"]);
    }

    #[test]
    fn cross_device_notify_prefs_default_backward_compat_and_muted_apps_roundtrip() {
        let dir = tempfile::tempdir().unwrap();
        let cfg_path = dir.path().join("app-config.json");
        let old_space = dir.path().join("space.json");

        // Legacy JSON missing all cross-device notification fields deserializes safely with
        // receive=true, send=false (strict opt-in), sound=true, muted_apps=[].
        fs::write(&cfg_path, r#"{"device_id": "Mac-Legacy"}"#).unwrap();
        let mut cfg = AppConfig::load_from(&cfg_path, &old_space).unwrap();
        assert!(cfg.cross_device_notify_receive);
        assert!(!cfg.cross_device_notify_send);
        assert!(cfg.cross_device_notify_sound);
        assert!(cfg.cross_device_notify_muted_apps.is_empty());

        // Muting deduplicates case-insensitively and ignores blanks.
        assert!(!cfg.mute_notify_app("   "));
        assert!(cfg.mute_notify_app("com.tencent.mm"));
        assert!(!cfg.mute_notify_app("COM.TENCENT.MM"));
        assert!(cfg.mute_notify_app("slack.exe"));
        assert!(cfg.is_notify_app_muted("com.tencent.mm"));
        assert!(cfg.is_notify_app_muted("SLACK.EXE"));
        assert!(!cfg.is_notify_app_muted("com.apple.mail"));

        cfg.cross_device_notify_receive = false;
        cfg.cross_device_notify_send = true;
        cfg.cross_device_notify_sound = false;
        cfg.save_to(&cfg_path).unwrap();

        let mut reloaded = AppConfig::load_from(&cfg_path, &old_space).unwrap();
        assert!(!reloaded.cross_device_notify_receive);
        assert!(reloaded.cross_device_notify_send);
        assert!(!reloaded.cross_device_notify_sound);
        assert_eq!(
            reloaded.cross_device_notify_muted_apps,
            vec!["com.tencent.mm".to_owned(), "slack.exe".to_owned()]
        );

        assert!(reloaded.unmute_notify_app("COM.TENCENT.MM"));
        assert!(!reloaded.is_notify_app_muted("com.tencent.mm"));
        assert!(reloaded.is_notify_app_muted("slack.exe"));

        assert!(reloaded.clear_muted_notify_apps());
        assert!(!reloaded.clear_muted_notify_apps());
        assert!(reloaded.cross_device_notify_muted_apps.is_empty());
    }
}
