//! Persistent local Personal Space & Shared Circle identities, invite codes, and
//! discovery profile metadata (zero-account, purely local cryptographic identifiers).

use std::{
    fs,
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

use base64::{
    Engine as _,
    engine::general_purpose::{STANDARD as BASE64, URL_SAFE_NO_PAD as BASE64_URL},
};
use rcgen::{KeyPair, PKCS_ED25519};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use unbezel_proto::{CirclePreset, DeviceMode};

use crate::error::TransportError;

const SPACE_INVITE_PREFIX: &str = "UBZ-SPACE:";
const CIRCLE_INVITE_PREFIX: &str = "UBZ-CIRCLE:";

/// Default persistent space identity path (`~/.unbezel/space.json`).
pub fn default_space_path() -> PathBuf {
    let home = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map_or_else(std::env::temp_dir, PathBuf::from);
    home.join(".unbezel").join("space.json")
}

/// Optional discovery metadata advertised via mDNS TXT records and UDP LAN beacons.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiscoveryProfile {
    pub owner_label: String,
    pub space_fp: String,
    pub device_mode: DeviceMode,
    pub circle_ids: Vec<String>,
}

/// Persistent local personal space identity (`~/.unbezel/space.json`).
///
/// Devices that join the same `space_fp` belong to the same person's private space
/// (automatic clipboard sync and seamless screen crossing).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SpaceIdentity {
    pub version: u8,
    /// Compact deterministic space fingerprint formatted as `SP-XXXX-XXXX`.
    pub space_fp: String,
    /// Human-readable owner label (e.g. `"我"`, `"小熊"`, `"家人"`).
    pub owner_label: String,
    /// Whether this device operates in Personal or Shared mode.
    pub device_mode: DeviceMode,
    /// Optional PKCS#8 Ed25519 key (base64) for space owners; empty on shared devices or imported spaces.
    pub key_der_b64: String,
}

impl Default for SpaceIdentity {
    fn default() -> Self {
        Self {
            version: 1,
            space_fp: String::new(),
            owner_label: default_owner_label(),
            device_mode: DeviceMode::Personal,
            key_der_b64: String::new(),
        }
    }
}

impl SpaceIdentity {
    /// Loads a persisted [`SpaceIdentity`] from `path` or generates and saves a fresh one.
    pub fn load_or_create(path: &Path) -> Result<Self, TransportError> {
        if path.exists()
            && let Ok(loaded) = Self::load_from_file(path)
            && !loaded.space_fp.is_empty()
        {
            return Ok(loaded);
        }
        let fresh = Self::generate(default_owner_label(), DeviceMode::Personal)?;
        fresh.save_to_file(path)?;
        Ok(fresh)
    }

    pub fn load_from_file(path: &Path) -> Result<Self, TransportError> {
        let raw = fs::read_to_string(path).map_err(TransportError::Io)?;
        let mut space: Self = serde_json::from_str(&raw)
            .map_err(|e| TransportError::Tls(format!("invalid space identity JSON: {e}")))?;
        if space.owner_label.trim().is_empty() {
            space.owner_label = default_owner_label();
        }
        Ok(space)
    }

    pub fn generate(
        owner_label: impl Into<String>,
        device_mode: DeviceMode,
    ) -> Result<Self, TransportError> {
        let key_pair =
            KeyPair::generate_for(&PKCS_ED25519).map_err(|e| TransportError::Tls(e.to_string()))?;
        let pub_der = key_pair.public_key_der();
        let space_fp = format_prefixed_code("SP", &pub_der);
        let key_der_b64 = BASE64.encode(key_pair.serialize_der());
        Ok(Self {
            version: 1,
            space_fp,
            owner_label: owner_label.into(),
            device_mode,
            key_der_b64,
        })
    }

    pub fn save_to_file(&self, path: &Path) -> Result<(), TransportError> {
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent)?;
        }
        let encoded = serde_json::to_string_pretty(self)
            .map_err(|e| TransportError::Tls(format!("serialize space identity: {e}")))?;
        let mut tmp_os = path.as_os_str().to_os_string();
        tmp_os.push(".tmp");
        let tmp = PathBuf::from(tmp_os);
        #[cfg(unix)]
        {
            use std::{
                io::Write as _,
                os::unix::fs::{OpenOptionsExt as _, PermissionsExt as _},
            };
            let mut file = fs::OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .mode(0o600)
                .open(&tmp)?;
            file.write_all(encoded.as_bytes())?;
            file.sync_all()?;
            fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600))?;
        }
        #[cfg(not(unix))]
        {
            fs::write(&tmp, encoded)?;
        }
        fs::rename(&tmp, path)?;
        Ok(())
    }
}

/// Persistent shared circle membership (e.g., Home / Team / Guest circle).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct CircleMembership {
    /// Deterministic compact circle identifier formatted as `CR-XXXX-XXXX`.
    pub circle_id: String,
    /// Human-readable display name (e.g. `"我家"`, `"开发组"`, `"临时共享桌"`).
    pub name: String,
    pub preset: CirclePreset,
    pub created_at_ms: u64,
    /// Optional expiry timestamp (ms since Unix epoch); used for `Guest` circles.
    pub expires_at_ms: Option<u64>,
}

impl Default for CircleMembership {
    fn default() -> Self {
        Self {
            circle_id: String::new(),
            name: "我家".to_owned(),
            preset: CirclePreset::Home,
            created_at_ms: 0,
            expires_at_ms: None,
        }
    }
}

impl CircleMembership {
    /// Creates a brand new shared circle with a cryptographically random Ed25519-derived ID.
    pub fn create(
        name: impl Into<String>,
        preset: CirclePreset,
        ttl_ms: Option<u64>,
    ) -> Result<Self, TransportError> {
        let key_pair =
            KeyPair::generate_for(&PKCS_ED25519).map_err(|e| TransportError::Tls(e.to_string()))?;
        let circle_id = format_prefixed_code("CR", &key_pair.public_key_der());
        let now_ms = now_epoch_ms();
        let effective_ttl = ttl_ms.or(match preset {
            CirclePreset::Guest => Some(24 * 60 * 60 * 1000),
            CirclePreset::Home | CirclePreset::Team => None,
        });
        let expires_at_ms = effective_ttl.map(|ttl| now_ms.saturating_add(ttl));
        let raw_name = name.into();
        let clean_name = if raw_name.trim().is_empty() {
            default_circle_name(preset).to_owned()
        } else {
            raw_name.trim().to_owned()
        };
        Ok(Self {
            circle_id,
            name: clean_name,
            preset,
            created_at_ms: now_ms,
            expires_at_ms,
        })
    }

    pub fn is_expired(&self, now_ms: u64) -> bool {
        self.expires_at_ms
            .is_some_and(|exp| exp > 0 && now_ms >= exp)
    }
}

/// Shareable invite payload allowing another person or shared device to join a circle.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CircleInvite {
    pub circle_id: String,
    pub name: String,
    pub preset: CirclePreset,
    pub inviter_device_id: String,
    pub inviter_fingerprint: String,
    pub inviter_owner: String,
    #[serde(default)]
    pub inviter_addr: Option<String>,
    #[serde(default)]
    pub expires_at_ms: Option<u64>,
}

impl CircleInvite {
    /// Encodes this invite into a compact copy-pasteable code (`UBZ-CIRCLE:<base64url>`).
    pub fn encode_code(&self) -> Result<String, TransportError> {
        let bytes = serde_json::to_vec(self)
            .map_err(|e| TransportError::Tls(format!("encode circle invite: {e}")))?;
        Ok(format!("{CIRCLE_INVITE_PREFIX}{}", BASE64_URL.encode(bytes)))
    }

    /// Parses a `UBZ-CIRCLE:<base64url>` invite code back into a [`CircleInvite`].
    pub fn decode_code(raw: &str) -> Result<Self, TransportError> {
        let trimmed = raw.trim();
        let body = trimmed
            .strip_prefix(CIRCLE_INVITE_PREFIX)
            .ok_or_else(|| {
                TransportError::Handshake(
                    "邀请码格式无效（需以 UBZ-CIRCLE: 开头）".to_owned(),
                )
            })?;
        let bytes = BASE64_URL
            .decode(body.trim())
            .map_err(|e| TransportError::Handshake(format!("邀请码解码失败: {e}")))?;
        let invite: Self = serde_json::from_slice(&bytes)
            .map_err(|e| TransportError::Handshake(format!("邀请码内容解析失败: {e}")))?;
        if invite.circle_id.trim().is_empty() {
            return Err(TransportError::Handshake("邀请码缺少圈子 ID".to_owned()));
        }
        Ok(invite)
    }

    pub fn is_expired(&self, now_ms: u64) -> bool {
        self.expires_at_ms
            .is_some_and(|exp| exp > 0 && now_ms >= exp)
    }
}

/// Shareable invite payload allowing another device of the SAME person to join their personal space.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpaceInvite {
    pub space_fp: String,
    pub owner_label: String,
    pub inviter_device_id: String,
    pub inviter_fingerprint: String,
    #[serde(default)]
    pub inviter_addr: Option<String>,
}

impl SpaceInvite {
    pub fn encode_code(&self) -> Result<String, TransportError> {
        let bytes = serde_json::to_vec(self)
            .map_err(|e| TransportError::Tls(format!("encode space invite: {e}")))?;
        Ok(format!("{SPACE_INVITE_PREFIX}{}", BASE64_URL.encode(bytes)))
    }

    pub fn decode_code(raw: &str) -> Result<Self, TransportError> {
        let trimmed = raw.trim();
        let body = trimmed
            .strip_prefix(SPACE_INVITE_PREFIX)
            .ok_or_else(|| {
                TransportError::Handshake(
                    "空间加入码格式无效（需以 UBZ-SPACE: 开头）".to_owned(),
                )
            })?;
        let bytes = BASE64_URL
            .decode(body.trim())
            .map_err(|e| TransportError::Handshake(format!("空间加入码解码失败: {e}")))?;
        let invite: Self = serde_json::from_slice(&bytes)
            .map_err(|e| TransportError::Handshake(format!("空间加入码内容解析失败: {e}")))?;
        if invite.space_fp.trim().is_empty() {
            return Err(TransportError::Handshake("空间加入码缺少空间 ID".to_owned()));
        }
        Ok(invite)
    }
}

pub const fn default_circle_name(preset: CirclePreset) -> &'static str {
    match preset {
        CirclePreset::Home => "我家",
        CirclePreset::Team => "开发团队",
        CirclePreset::Guest => "临时茶几",
    }
}

pub fn default_owner_label() -> String {
    for key in ["USER", "USERNAME"] {
        if let Ok(raw) = std::env::var(key) {
            let trimmed = raw.trim();
            if !trimmed.is_empty() {
                return trimmed.to_owned();
            }
        }
    }
    "我".to_owned()
}

fn format_prefixed_code(prefix: &str, material: &[u8]) -> String {
    let digest = Sha256::digest(material);
    format!(
        "{prefix}-{:02X}{:02X}-{:02X}{:02X}",
        digest[0], digest[1], digest[2], digest[3]
    )
}

fn now_epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn space_identity_persists_and_invites_roundtrip() {
        let dir = std::env::temp_dir().join(format!(
            "unbezel-space-test-{}-{}",
            std::process::id(),
            now_epoch_ms()
        ));
        let path = dir.join("space.json");

        let s1 = SpaceIdentity::load_or_create(&path).expect("create space");
        assert!(s1.space_fp.starts_with("SP-"));
        let s2 = SpaceIdentity::load_or_create(&path).expect("reload space");
        assert_eq!(s1.space_fp, s2.space_fp);

        let circle = CircleMembership::create("我家", CirclePreset::Home, None).expect("circle");
        assert!(circle.circle_id.starts_with("CR-"));
        assert!(circle.expires_at_ms.is_none());

        let guest = CircleMembership::create("", CirclePreset::Guest, None).expect("guest");
        assert_eq!(guest.name, "临时茶几");
        assert!(guest.expires_at_ms.is_some());

        let invite = CircleInvite {
            circle_id: circle.circle_id.clone(),
            name: circle.name.clone(),
            preset: circle.preset,
            inviter_device_id: "mac-dev".to_owned(),
            inviter_fingerprint: "AA11-BB22-CC33".to_owned(),
            inviter_owner: "小熊".to_owned(),
            inviter_addr: Some("192.168.1.10:54466".to_owned()),
            expires_at_ms: None,
        };
        let code = invite.encode_code().expect("encode circle invite");
        assert!(code.starts_with("UBZ-CIRCLE:"));
        let decoded = CircleInvite::decode_code(&code).expect("decode circle invite");
        assert_eq!(decoded, invite);

        let sp_invite = SpaceInvite {
            space_fp: s1.space_fp.clone(),
            owner_label: "小熊".to_owned(),
            inviter_device_id: "mac-dev".to_owned(),
            inviter_fingerprint: "AA11-BB22-CC33".to_owned(),
            inviter_addr: Some("192.168.1.10:54466".to_owned()),
        };
        let sp_code = sp_invite.encode_code().expect("encode space invite");
        assert!(sp_code.starts_with("UBZ-SPACE:"));
        assert_eq!(
            SpaceInvite::decode_code(&sp_code).expect("decode space invite"),
            sp_invite
        );

        let expired_invite = CircleInvite {
            circle_id: guest.circle_id.clone(),
            name: guest.name.clone(),
            preset: CirclePreset::Guest,
            inviter_device_id: "mac-dev".to_owned(),
            inviter_fingerprint: "AA11-BB22-CC33".to_owned(),
            inviter_owner: "小熊".to_owned(),
            inviter_addr: Some("192.168.1.10:54466".to_owned()),
            expires_at_ms: Some(1_000),
        };
        assert!(expired_invite.is_expired(1_000));
        assert!(expired_invite.is_expired(5_000));
        assert!(!expired_invite.is_expired(999));

        let _ = fs::remove_dir_all(&dir);
    }
}
