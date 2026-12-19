//! Multi-person space, shared circle, per-peer access policy, shared-device control lease,
//! and Shared Coffee Table (共享茶几) protocol domain types.

use serde::{Deserialize, Serialize};

use crate::{
    device::DeviceId,
    ops::PermissionPolicy,
    payload::{FileEntry, PayloadId},
};

/// Default circle identifier for single-circle quick setups.
pub const DEFAULT_CIRCLE_ID: &str = "default";

/// Operating mode of a local device node.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeviceMode {
    /// Owned by a single person; participates in that person's private clipboard & desktop space.
    #[default]
    Personal,
    /// Shared household / studio / lab device; does not own a private clipboard space and
    /// arbitrates concurrent remote input with an exclusive control lease.
    Shared,
}

impl DeviceMode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Personal => "personal",
            Self::Shared => "shared",
        }
    }

    pub fn from_str_lossy(raw: &str) -> Self {
        if raw.trim().eq_ignore_ascii_case("shared") {
            Self::Shared
        } else {
            Self::Personal
        }
    }
}

/// Relationship between the local user and a remote peer device.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PeerRelation {
    /// Another device belonging to the same owner (private space: full clipboard + seamless crossing).
    #[default]
    Personal,
    /// A shared device accessible to circle members (clipboard isolated, queued input crossing).
    SharedDevice,
    /// Another person's private device in a shared circle (Pocket role: clipboard & input isolated, Shared Table only).
    CircleMember,
}

impl PeerRelation {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Personal => "personal",
            Self::SharedDevice => "shared_device",
            Self::CircleMember => "circle_member",
        }
    }

    pub fn from_str_lossy(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "shared" | "shared_device" => Self::SharedDevice,
            "family" | "member" | "circle_member" | "circle" => Self::CircleMember,
            _ => Self::Personal,
        }
    }
}

/// Clipboard isolation boundary enforced per peer relationship.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ClipboardIsolation {
    /// Automatically advertises local clipboard offers and accepts remote lazy offers.
    #[default]
    AutoSync,
    /// Never auto-broadcasts or auto-accepts; only explicit user-triggered one-shot sends/fetches.
    ManualOnly,
    /// Completely isolated: drops incoming offers, never broadcasts, rejects fetch/read/write.
    Isolated,
}

/// Preset flavor when creating a shared circle (all presets share the exact same underlying engine).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CirclePreset {
    /// Home / family circle (persistent coffee table, shared household devices).
    #[default]
    Home,
    /// Studio / engineering team circle (shared test devices, build artifacts).
    Team,
    /// Ephemeral guest table (auto-expires after TTL).
    Guest,
}

impl CirclePreset {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Home => "home",
            Self::Team => "team",
            Self::Guest => "guest",
        }
    }

    pub fn from_str_lossy(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "team" | "studio" | "work" => Self::Team,
            "guest" | "temp" | "temporary" => Self::Guest,
            _ => Self::Home,
        }
    }
}

/// Fine-grained per-peer access policy governing clipboard isolation, input crossing,
/// Shared Table participation, and remote agent/command capabilities.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct PeerAccessPolicy {
    pub relation: PeerRelation,
    pub clipboard: ClipboardIsolation,
    /// Whether this peer may cross pointer/keyboard into this device (or be crossed into).
    pub input_control: bool,
    /// Whether this peer participates in Shared Table sync & file/snippet exchange.
    pub shared_table: bool,
    /// Shared circle IDs in common with this peer.
    pub circle_ids: Vec<String>,
    /// Optional per-peer override for remote agent / file / command permissions.
    /// When `None`, falls back to the local global `PermissionPolicy` for `Personal` peers
    /// and to a locked-down default (`all false`) for `SharedDevice` / `CircleMember`.
    pub agent_override: Option<PermissionPolicy>,
}

impl Default for PeerAccessPolicy {
    fn default() -> Self {
        Self::for_relation(PeerRelation::Personal)
    }
}

impl PeerAccessPolicy {
    /// Builds the privacy-first default policy for a given [`PeerRelation`].
    pub fn for_relation(relation: PeerRelation) -> Self {
        match relation {
            PeerRelation::Personal => Self {
                relation,
                clipboard: ClipboardIsolation::AutoSync,
                input_control: true,
                shared_table: true,
                circle_ids: Vec::new(),
                agent_override: None,
            },
            PeerRelation::SharedDevice => Self {
                relation,
                clipboard: ClipboardIsolation::Isolated,
                input_control: true,
                shared_table: true,
                circle_ids: Vec::new(),
                agent_override: Some(PermissionPolicy {
                    clipboard: false,
                    ..PermissionPolicy::default()
                }),
            },
            PeerRelation::CircleMember => Self {
                relation,
                clipboard: ClipboardIsolation::Isolated,
                input_control: false,
                shared_table: true,
                circle_ids: Vec::new(),
                agent_override: Some(PermissionPolicy {
                    clipboard: false,
                    ..PermissionPolicy::default()
                }),
            },
        }
    }

    pub const fn allows_clipboard_auto_sync(&self) -> bool {
        matches!(self.clipboard, ClipboardIsolation::AutoSync)
    }

    pub const fn allows_clipboard_fetch(&self) -> bool {
        !matches!(self.clipboard, ClipboardIsolation::Isolated)
    }

    pub fn shares_circle(&self, circle_id: &str) -> bool {
        if !self.shared_table {
            return false;
        }
        self.circle_ids.iter().any(|c| c == circle_id)
    }

    /// Resolves the effective remote agent/file/command [`PermissionPolicy`] for this peer.
    pub fn effective_agent_policy(&self, global: &PermissionPolicy) -> PermissionPolicy {
        let mut resolved = match &self.agent_override {
            Some(ov) => ov.clone(),
            None => match self.relation {
                PeerRelation::Personal => global.clone(),
                PeerRelation::SharedDevice | PeerRelation::CircleMember => PermissionPolicy {
                    clipboard: false,
                    ..PermissionPolicy::default()
                },
            },
        };
        if matches!(self.clipboard, ClipboardIsolation::Isolated) {
            resolved.clipboard = false;
        }
        if !self.input_control {
            resolved.input = false;
        }
        resolved
    }
}

/// Exclusive input control lease state on a device (especially [`DeviceMode::Shared`]).
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct ControlLeaseInfo {
    pub holder: Option<DeviceId>,
    pub holder_label: Option<String>,
    pub acquired_at_ms: u64,
}

/// Content carried by a [`SharedTableItem`] placed on a circle's Shared Coffee Table.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum SharedTableKind {
    /// One or more files (including nested directory trees via `FileEntry::relative_path`).
    Files { entries: Vec<FileEntry> },
    /// Plain text or URL snippet intentionally placed on the table (safe across clipboard isolation).
    TextSnippet { text: String, preview: String },
}

/// An item placed on a circle's Shared Coffee Table (共享茶几).
///
/// Unlike point-to-point pushes, table items stay visible to all circle members until removed
/// by their publisher or expired, and each member can pull their own copy independently.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SharedTableItem {
    pub id: PayloadId,
    pub circle_id: String,
    pub source: DeviceId,
    pub source_fingerprint: String,
    pub owner_label: String,
    pub note: Option<String>,
    pub kind: SharedTableKind,
    pub total_bytes: u64,
    pub created_at_ms: u64,
    pub expires_at_ms: Option<u64>,
}

impl SharedTableItem {
    pub fn is_expired(&self, now_ms: u64) -> bool {
        self.expires_at_ms.is_some_and(|exp| exp > 0 && now_ms >= exp)
    }

    pub fn file_count(&self) -> usize {
        match &self.kind {
            SharedTableKind::Files { entries } => entries.len(),
            SharedTableKind::TextSnippet { .. } => 0,
        }
    }
}

/// Direct LAN point-to-point invitation asking a peer to join a Shared Circle (zero invite codes).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CircleInviteOffer {
    pub invite_id: u64,
    pub circle_id: String,
    pub name: String,
    pub preset: CirclePreset,
    pub inviter_owner: String,
    pub expires_at_ms: Option<u64>,
}

impl CircleInviteOffer {
    pub fn is_expired(&self, now_ms: u64) -> bool {
        self.expires_at_ms.is_some_and(|exp| exp > 0 && now_ms >= exp)
    }
}

/// Peer's response to a [`CircleInviteOffer`], including whether they joined as a Shared Device.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CircleInviteReply {
    pub invite_id: u64,
    pub circle_id: String,
    pub accepted: bool,
    pub as_shared_device: bool,
}
