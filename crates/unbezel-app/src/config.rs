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
    /// Fail closed if a previously enrolled device loses its signed roster.
    pub(crate) personal_space_migrated: bool,
    pub(crate) device_id: String,
    pub(crate) owner_label: String,
    pub(crate) peer_side: String,
    pub(crate) allow_agent: bool,
    pub(crate) permission_policy: PermissionPolicy,
    pub(crate) edge_dwell_ms: u64,
    pub(crate) auto_listen: bool,
    pub(crate) minimize_to_tray: bool,
    /// Automatically write incoming text, screenshots (<= 8 MiB), and SMS OTPs from `Personal`
    /// peers into the local OS clipboard so Cmd+V / Ctrl+V works seamlessly.
    pub(crate) auto_sync_clipboard: bool,
    /// Hide OTP digits in the cursor-side floating HUD until hovered (for screen-sharing privacy).
    pub(crate) otp_hud_hide_digits: bool,
    /// Play a subtle OS chime when an SMS OTP arrives on desktop.
    pub(crate) otp_hud_sound: bool,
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
            permission_policy: PermissionPolicy::default(),
            edge_dwell_ms: 0,
            // Discoverable & ready to accept pairings on LAN out of the box (no manual "Start Listen" hurdle).
            auto_listen: true,
            minimize_to_tray: true,
            auto_sync_clipboard: true,
            otp_hud_hide_digits: false,
            otp_hud_sound: true,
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
        }
        let mut cfg: Self = serde_json::from_value(data)?;
        cfg.normalize_drawer();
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
    pub(crate) fn is_slide_screen_peer(
        &self,
        device_id: &str,
        fingerprint: Option<&str>,
    ) -> bool {
        let fp = fingerprint.map(str::trim).filter(|s| !s.is_empty());
        let dev = device_id.trim();
        self.slide_screen_peers.iter().any(|entry| {
            let trimmed = entry.trim();
            !trimmed.is_empty()
                && (fp.is_some_and(|f| trimmed.eq_ignore_ascii_case(f))
                    || (!dev.is_empty() && trimmed.eq_ignore_ascii_case(dev)))
        })
    }

    /// Enables or disables virtual edge slide-in for a peer, preferring its normalized fingerprint
    /// as the persistent key and falling back to `device_id` when no fingerprint is known yet.
    /// Returns `true` if `slide_screen_peers` changed.
    pub(crate) fn set_slide_screen_peer(
        &mut self,
        device_id: &str,
        fingerprint: Option<&str>,
        enabled: bool,
    ) -> bool {
        let before = self.slide_screen_peers.clone();
        let fp = fingerprint
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_ascii_uppercase);
        let dev = device_id.trim();

        // Remove any prior entry matching either fingerprint or device_id to avoid duplicates.
        self.slide_screen_peers.retain(|entry| {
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
                self.slide_screen_peers.push(key);
                self.slide_screen_peers.sort();
                self.slide_screen_peers.dedup();
            }
        }
        self.slide_screen_peers != before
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
        assert_eq!(reloaded.slide_screen_peers, vec!["AA11-BB22-CC33".to_owned()]);
        assert!(reloaded.is_slide_screen_peer("mac-mini", Some("aa11-bb22-cc33")));

        // Disabling clears it cleanly.
        assert!(reloaded.set_slide_screen_peer("mac-mini", Some("aa11-bb22-cc33"), false));
        assert!(reloaded.slide_screen_peers.is_empty());
        assert!(!reloaded.is_slide_screen_peer("mac-mini", Some("aa11-bb22-cc33")));
    }
}
