//! Space-wide self-update protocol domain types for coordinating single-device
//! and fleet ("update all") software upgrades across personal space devices.

use serde::{Deserialize, Serialize};

use crate::device::{DeviceId, Platform};

/// Lifecycle phase of a device's in-app self-update workflow.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UpdateStage {
    /// No update check has run yet or state was reset.
    #[default]
    Idle,
    /// Querying the release manifest.
    Checking,
    /// Installed version is already the latest available.
    UpToDate,
    /// A newer version is available and ready to download.
    Available,
    /// Streaming the update archive from the release mirror.
    Downloading,
    /// Verifying SHA-256 checksum, signature, and archive integrity.
    Verifying,
    /// Staging and applying the new bundle/binary.
    Installing,
    /// Handed off to the update applier; process is about to restart into the new version.
    Restarting,
    /// Platform or runtime environment does not support automated in-app replacement.
    Unsupported,
    /// Remote update trigger was rejected by local policy (e.g. non-personal peer or disabled).
    Denied,
    /// Check, download, verification, or installation failed.
    Failed,
}

impl UpdateStage {
    /// Returns `true` when an update operation is actively in progress.
    #[must_use]
    pub const fn is_busy(self) -> bool {
        matches!(self, Self::Checking) || self.is_installing()
    }

    /// Returns `true` when an update package is actively being downloaded, verified, installed, or restarted.
    #[must_use]
    pub const fn is_installing(self) -> bool {
        matches!(
            self,
            Self::Downloading | Self::Verifying | Self::Installing | Self::Restarting
        )
    }

    /// Returns a compact human-readable Chinese status label.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Idle => "未检查",
            Self::Checking => "检查中…",
            Self::UpToDate => "已是最新",
            Self::Available => "有新版本",
            Self::Downloading => "下载中",
            Self::Verifying => "校验中…",
            Self::Installing => "安装中…",
            Self::Restarting => "正在重启…",
            Self::Unsupported => "需手动更新",
            Self::Denied => "已拒绝",
            Self::Failed => "更新失败",
        }
    }
}

/// Self-update capability and live progress snapshot reported by a device in the space.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct DeviceUpdateStatus {
    pub device: DeviceId,
    pub platform: Platform,
    /// Target key matching release manifest entries (e.g. `darwin-aarch64`, `windows-x86_64`).
    pub target_arch: String,
    pub current_version: String,
    pub available_version: Option<String>,
    pub release_notes: Option<String>,
    pub stage: UpdateStage,
    pub downloaded_bytes: u64,
    pub total_bytes: u64,
    pub message: Option<String>,
    pub self_update_supported: bool,
    pub updated_at_ms: u64,
}

impl Default for DeviceUpdateStatus {
    fn default() -> Self {
        Self {
            device: DeviceId::new("unknown"),
            platform: Platform::Linux,
            target_arch: String::new(),
            current_version: crate::APP_VERSION.to_owned(),
            available_version: None,
            release_notes: None,
            stage: UpdateStage::Idle,
            downloaded_bytes: 0,
            total_bytes: 0,
            message: None,
            self_update_supported: false,
            updated_at_ms: 0,
        }
    }
}

/// Request sent by a controller device in the personal space to check or execute
/// an in-app update on a connected peer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct UpdateTriggerRequest {
    pub request_id: u64,
    /// Optional target version hint; `None` selects the latest version from the manifest.
    pub target_version: Option<String>,
    /// Update channel (`"stable"` or `"beta"`).
    pub channel: String,
    /// Optional manifest URL override propagated within a trusted personal space
    /// (e.g. a private mirror or local release server).
    pub manifest_url: Option<String>,
    /// When `true`, the target device only checks for updates and reports status without installing.
    pub check_only: bool,
}

impl Default for UpdateTriggerRequest {
    fn default() -> Self {
        Self {
            request_id: 0,
            target_version: None,
            channel: "stable".to_owned(),
            manifest_url: None,
            check_only: false,
        }
    }
}
