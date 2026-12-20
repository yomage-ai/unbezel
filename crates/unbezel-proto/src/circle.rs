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
        self.expires_at_ms
            .is_some_and(|exp| exp > 0 && now_ms >= exp)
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
        self.expires_at_ms
            .is_some_and(|exp| exp > 0 && now_ms >= exp)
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

/// Each edit replaces the previous placement. The device breaks ties for concurrent edits.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TableLayout {
    pub slot: u32,
    pub position: Option<[f32; 2]>,
    pub revision: u64,
    pub editor: DeviceId,
}

impl TableLayout {
    pub fn newer_than(&self, other: &Self) -> bool {
        (self.revision, &self.editor) > (other.revision, &other.editor)
    }
}

/// Optional metadata is negotiated separately so the v3 item and snapshot encodings stay stable.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TableMetadata {
    pub circle_id: String,
    pub source: DeviceId,
    pub id: PayloadId,
    pub created_at_ms: u64,
    pub content: TableContent,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum TableContent {
    Layout(TableLayout),
    Preview {
        width: u32,
        height: u32,
        rgba: Vec<u8>,
    },
}

impl SharedTableItem {
    pub fn metadata(&self, content: TableContent) -> TableMetadata {
        TableMetadata {
            circle_id: self.circle_id.clone(),
            source: self.source.clone(),
            id: self.id,
            created_at_ms: self.created_at_ms,
            content,
        }
    }
}

/// Only sent after the phone opted in using a legacy-safe `TableSyncRequest`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum MobileTable {
    Directory(Vec<(String, String)>),
    Snapshot {
        circle: String,
        items: Vec<SharedTableItem>,
    },
    Get {
        source: DeviceId,
        id: PayloadId,
        created: u64,
        transfer: PayloadId,
    },
    Post {
        transfer: PayloadId,
        circle: String,
        kind: SharedTableKind,
        preview: Option<TableContent>,
    },
    Result {
        transfer: PayloadId,
        error: Option<String>,
    },
}

/// Cryptographically verified user/space authorized as a member of a Shared Circle.
///
/// Any device presenting a valid [`SpaceAttestation`] signed by `space_pubkey_b64` automatically
/// joins the circle as a `CircleMember` (Shared Coffee Table + Unbezel-only diagnostics; clipboard
/// and cross-screen input remain strictly isolated) without requiring redundant per-device pairing.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AuthorizedSpace {
    /// Display space code (`SP-XXXX-XXXX`) deterministically derived from `space_pubkey_b64`.
    pub space_fp: String,
    /// Standard base64 encoding of the 32-byte raw Ed25519 public key of this user's space.
    pub space_pubkey_b64: String,
    /// Human-readable owner label (e.g. `"小熊"`, `"家人"`).
    pub owner_label: String,
    /// Timestamp (ms since Unix epoch) when this space was authorized into the circle.
    pub added_at_ms: u64,
}

/// Cryptographic proof binding a device's QUIC mTLS certificate fingerprint (`device_fp_hex`)
/// to a user's Ed25519 Personal Space (`space_pubkey_b64` / `space_fp`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpaceAttestation {
    pub space_fp: String,
    pub space_pubkey_b64: String,
    /// Full 64-char lowercase hex SHA-256 of the attested device's TLS certificate.
    pub device_fp_hex: String,
    pub owner_label: String,
    pub issued_at_ms: u64,
    /// Standard base64 encoding of the 64-byte Ed25519 signature over the canonical domain message.
    pub signature_b64: String,
}

/// Wire representation of a Shared Circle synchronized across a user's `Personal` devices.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CircleSyncEntry {
    pub circle_id: String,
    pub name: String,
    pub preset: CirclePreset,
    pub created_at_ms: u64,
    pub expires_at_ms: Option<u64>,
    pub member_spaces: Vec<AuthorizedSpace>,
    /// Revoked member spaces (`(space_pubkey_b64, revoked_at_ms)`) for LWW removal sync.
    pub revoked_member_spaces: Vec<(String, u64)>,
}

/// Private synchronization bundle exchanged strictly between `PeerRelation::Personal` devices of
/// the same user over authenticated mTLS QUIC so all of a person's devices share one canonical
/// space identity and one synchronized set of Shared Circles.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PersonalSpaceSync {
    pub space_fp: String,
    pub space_pubkey_b64: String,
    /// Standard base64 PKCS#8 Ed25519 private key of the canonical personal space.
    pub space_key_der_b64: String,
    pub owner_label: String,
    /// Deterministic tie-break priority counts so the device with existing circles wins unification.
    pub circle_count: u32,
    pub member_space_count: u32,
    pub circles: Vec<CircleSyncEntry>,
    /// Left-circle tombstones (`(circle_id, left_at_ms)`) so offline devices never resurrect left circles.
    pub left_circles: Vec<(String, u64)>,
}

/// Space identity and circle synchronization control payload.
/// Only transmitted after negotiating `SPACE_SYNC_CAP_PROBE` so legacy v3 peers stay compatible.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpaceSyncMessage {
    pub attestation: SpaceAttestation,
    /// Present only when sending to a locally verified `PeerRelation::Personal` peer.
    pub personal: Option<PersonalSpaceSync>,
}

/// Synchronized physical millimeter screen layout exchanged across a user's `Personal` devices.
/// Only transmitted after negotiating `LAYOUT_SYNC_CAP_PROBE` so legacy v3 peers stay compatible.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DeskLayoutSync {
    pub updated_at_ms: u64,
    /// Physical millimeter origins `(device_id, origin_x_mm, origin_y_mm)` in the sender's
    /// coordinate frame (including the sender itself at `(0.0, 0.0)`).
    pub positions: Vec<(DeviceId, f32, f32)>,
}
