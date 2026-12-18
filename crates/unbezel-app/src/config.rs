//! Persistent local user preferences, saved peer layouts, and trusted device fingerprints
//! stored in `~/.unbezel/app-config.json`.

use std::{
    collections::HashMap,
    fs,
    path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};
use unbezel_proto::PermissionPolicy;
use unbezel_runtime::default_control_path;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct AppConfig {
    pub(crate) device_id: String,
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
    /// Explicitly revoked fingerprints blocked at the TLS handshake until re-approved.
    pub(crate) revoked_fingerprints: Vec<String>,
    /// Revoked CLI / MCP caller IDs blocked by the local IPC server.
    pub(crate) revoked_callers: Vec<String>,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            device_id: default_device_id(),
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
            revoked_fingerprints: Vec::new(),
            revoked_callers: Vec::new(),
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
        if !matches!(cfg.theme.as_str(), "auto" | "light" | "dark") {
            "auto".clone_into(&mut cfg.theme);
        }
        cfg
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
