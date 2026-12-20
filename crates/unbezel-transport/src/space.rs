//! Persistent local Personal Space & Shared Circle identities, invite codes, and
//! discovery profile metadata (zero-account, purely local cryptographic identifiers).

use std::{
    collections::HashMap,
    fs,
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

use base64::{
    Engine as _,
    engine::general_purpose::{STANDARD as BASE64, URL_SAFE_NO_PAD as BASE64_URL},
};
use rcgen::{KeyPair, PKCS_ED25519};
use ring::signature::{ED25519, Ed25519KeyPair, KeyPair as _, UnparsedPublicKey};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use unbezel_proto::{AuthorizedSpace, CirclePreset, CircleSyncEntry, DeviceMode, SpaceAttestation};

use crate::error::TransportError;

const SPACE_INVITE_PREFIX: &str = "UBZ-SPACE:";
const CIRCLE_INVITE_PREFIX: &str = "UBZ-CIRCLE:";
/// Fixed 12-byte ASN.1 DER `SubjectPublicKeyInfo` header preceding a 32-byte raw Ed25519 public key.
const ED25519_SPKI_PREFIX: [u8; 12] = [
    0x30, 0x2a, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x03, 0x21, 0x00,
];
const ATTESTATION_DOMAIN: &[u8] = b"unbezel-space-attest-v1\0";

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
    #[serde(default)]
    pub supports_tables: bool,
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
        if path.try_exists()? {
            let loaded = Self::load_from_file(path)?;
            loaded.public_key_raw_b64()?;
            if loaded.space_fp.is_empty() {
                return Err(TransportError::Tls("missing space identity".into()));
            }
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

    fn load_signing_keypair(&self) -> Result<Ed25519KeyPair, TransportError> {
        let key_der = BASE64
            .decode(self.key_der_b64.trim())
            .map_err(|e| TransportError::Tls(format!("decode space key_der_b64: {e}")))?;
        Ed25519KeyPair::from_pkcs8_maybe_unchecked(&key_der)
            .map_err(|e| TransportError::Tls(format!("parse Ed25519 space key: {e}")))
    }

    /// Returns the base64-encoded 32-byte raw Ed25519 public key of this space identity.
    pub fn public_key_raw_b64(&self) -> Result<String, TransportError> {
        let kp = self.load_signing_keypair()?;
        Ok(BASE64.encode(kp.public_key().as_ref()))
    }

    /// Signs a cryptographic [`SpaceAttestation`] binding `device_fp_hex` (the local device's
    /// full 64-char QUIC TLS SHA-256 certificate digest) to this user's personal space.
    pub fn sign_device_attestation(
        &self,
        device_fp_hex: &str,
    ) -> Result<SpaceAttestation, TransportError> {
        let kp = self.load_signing_keypair()?;
        let pub_raw = kp.public_key().as_ref();
        let derived_fp = space_fp_from_raw_pubkey(pub_raw)?;
        let clean_device_fp = device_fp_hex.trim().to_ascii_lowercase();
        if clean_device_fp.len() != 64 || !clean_device_fp.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(TransportError::Tls(
                "invalid 64-char hex device fingerprint for space attestation".to_owned(),
            ));
        }
        let issued_at_ms = now_epoch_ms();
        let msg = build_attestation_signing_message(&derived_fp, &clean_device_fp, issued_at_ms);
        let sig = kp.sign(&msg);
        Ok(SpaceAttestation {
            space_fp: derived_fp,
            space_pubkey_b64: BASE64.encode(pub_raw),
            device_fp_hex: clean_device_fp,
            owner_label: self.owner_label.clone(),
            issued_at_ms,
            signature_b64: BASE64.encode(sig.as_ref()),
        })
    }

    /// Validates and adopts a canonical Ed25519 space keypair received from a locally verified
    /// `PeerRelation::Personal` device of the same user.
    pub fn adopt_canonical_keypair(
        &mut self,
        expected_space_fp: &str,
        key_der_b64: &str,
        owner_label: Option<&str>,
    ) -> Result<bool, TransportError> {
        let key_der = BASE64
            .decode(key_der_b64.trim())
            .map_err(|e| TransportError::Tls(format!("decode canonical space key: {e}")))?;
        let kp = Ed25519KeyPair::from_pkcs8_maybe_unchecked(&key_der)
            .map_err(|e| TransportError::Tls(format!("parse canonical Ed25519 space key: {e}")))?;
        let derived_fp = space_fp_from_raw_pubkey(kp.public_key().as_ref())?;
        if !derived_fp.eq_ignore_ascii_case(expected_space_fp.trim()) {
            return Err(TransportError::Tls(format!(
                "canonical space fingerprint mismatch (derived={derived_fp}, expected={expected_space_fp})"
            )));
        }
        let changed = self.space_fp != derived_fp || self.key_der_b64 != key_der_b64.trim();
        self.space_fp = derived_fp;
        key_der_b64.trim().clone_into(&mut self.key_der_b64);
        if let Some(label) = owner_label
            && !label.trim().is_empty()
            && self.owner_label.trim().is_empty()
        {
            label.trim().clone_into(&mut self.owner_label);
        }
        Ok(changed)
    }
}

/// Computes the canonical `SP-XXXX-XXXX` code from a 32-byte raw Ed25519 public key using the
/// exact SPKI DER representation emitted by `rcgen::KeyPair::public_key_der()`.
pub fn space_fp_from_raw_pubkey(raw_pubkey: &[u8]) -> Result<String, TransportError> {
    if raw_pubkey.len() != 32 {
        return Err(TransportError::Tls(format!(
            "invalid Ed25519 raw public key length: {} (expected 32)",
            raw_pubkey.len()
        )));
    }
    let mut spki = [0u8; 44];
    spki[..12].copy_from_slice(&ED25519_SPKI_PREFIX);
    spki[12..].copy_from_slice(raw_pubkey);
    Ok(format_prefixed_code("SP", &spki))
}

fn build_attestation_signing_message(
    space_fp: &str,
    device_fp_hex: &str,
    issued_at_ms: u64,
) -> Vec<u8> {
    let mut msg = Vec::with_capacity(
        ATTESTATION_DOMAIN.len() + space_fp.len() + device_fp_hex.len() + 16,
    );
    msg.extend_from_slice(ATTESTATION_DOMAIN);
    msg.extend_from_slice(space_fp.as_bytes());
    msg.push(0);
    msg.extend_from_slice(device_fp_hex.as_bytes());
    msg.push(0);
    msg.extend_from_slice(&issued_at_ms.to_le_bytes());
    msg
}

/// Verifies a remote peer's [`SpaceAttestation`] cryptographically against its QUIC mTLS
/// certificate's full 64-char SHA-256 fingerprint (`expected_device_fp_hex`).
pub fn verify_space_attestation(
    att: &SpaceAttestation,
    expected_device_fp_hex: &str,
) -> Result<(), String> {
    let expected = expected_device_fp_hex.trim().to_ascii_lowercase();
    if expected.len() != 64 || !expected.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err("invalid expected device fingerprint hex".to_owned());
    }
    if !att.device_fp_hex.eq_ignore_ascii_case(&expected) {
        return Err("space attestation device fingerprint does not match TLS certificate".to_owned());
    }
    let raw_pubkey = BASE64
        .decode(att.space_pubkey_b64.trim())
        .map_err(|e| format!("decode space_pubkey_b64 failed: {e}"))?;
    let derived_fp = space_fp_from_raw_pubkey(&raw_pubkey).map_err(|e| e.to_string())?;
    if !derived_fp.eq_ignore_ascii_case(att.space_fp.trim()) {
        return Err(format!(
            "space_fp mismatch (derived={derived_fp}, claimed={})",
            att.space_fp
        ));
    }
    let sig_bytes = BASE64
        .decode(att.signature_b64.trim())
        .map_err(|e| format!("decode signature_b64 failed: {e}"))?;
    if sig_bytes.len() != 64 {
        return Err("invalid Ed25519 signature length".to_owned());
    }
    let msg = build_attestation_signing_message(&derived_fp, &expected, att.issued_at_ms);
    UnparsedPublicKey::new(&ED25519, &raw_pubkey)
        .verify(&msg, &sig_bytes)
        .map_err(|_| "Ed25519 space attestation signature verification failed".to_owned())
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
    /// Cryptographically verified user/space identities authorized as members of this circle.
    /// Any device proving membership in one of these spaces automatically joins this circle's
    /// Shared Coffee Table without requiring redundant per-device pairing.
    pub member_spaces: Vec<AuthorizedSpace>,
    /// Tombstones (`space_pubkey_b64 -> revoked_at_ms`) so removed member spaces stay revoked
    /// across Personal-device syncs.
    pub revoked_member_spaces: HashMap<String, u64>,
}

impl Default for CircleMembership {
    fn default() -> Self {
        Self {
            circle_id: String::new(),
            name: "我家".to_owned(),
            preset: CirclePreset::Home,
            created_at_ms: 0,
            expires_at_ms: None,
            member_spaces: Vec::new(),
            revoked_member_spaces: HashMap::new(),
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
            member_spaces: Vec::new(),
            revoked_member_spaces: HashMap::new(),
        })
    }

    pub fn is_expired(&self, now_ms: u64) -> bool {
        self.expires_at_ms
            .is_some_and(|exp| exp > 0 && now_ms >= exp)
    }

    pub fn to_sync_entry(&self) -> CircleSyncEntry {
        let mut revoked: Vec<(String, u64)> = self
            .revoked_member_spaces
            .iter()
            .map(|(k, &v)| (k.clone(), v))
            .collect();
        revoked.sort_by(|a, b| a.0.cmp(&b.0));
        CircleSyncEntry {
            circle_id: self.circle_id.clone(),
            name: self.name.clone(),
            preset: self.preset,
            created_at_ms: self.created_at_ms,
            expires_at_ms: self.expires_at_ms,
            member_spaces: self.member_spaces.clone(),
            revoked_member_spaces: revoked,
        }
    }

    pub fn from_sync_entry(entry: &CircleSyncEntry) -> Self {
        Self {
            circle_id: entry.circle_id.clone(),
            name: entry.name.clone(),
            preset: entry.preset,
            created_at_ms: entry.created_at_ms,
            expires_at_ms: entry.expires_at_ms,
            member_spaces: entry.member_spaces.clone(),
            revoked_member_spaces: entry.revoked_member_spaces.iter().cloned().collect(),
        }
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

    #[test]
    fn space_attestation_signs_verifies_adopts_and_rejects_tampering() {
        let owner_a = SpaceIdentity::generate("小熊", DeviceMode::Personal).expect("space a");
        let mut owner_a_second =
            SpaceIdentity::generate("小熊-Win", DeviceMode::Personal).expect("space a2");
        let device_fp = "a1b2c3d4e5f60718293a4b5c6d7e8f90a1b2c3d4e5f60718293a4b5c6d7e8f90";

        let att = owner_a
            .sign_device_attestation(device_fp)
            .expect("sign attestation");
        assert_eq!(att.space_fp, owner_a.space_fp);
        assert!(verify_space_attestation(&att, device_fp).is_ok());

        // Different TLS certificate fingerprint MUST fail verification (blocks replay on another cert).
        let other_fp = "ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff";
        assert!(verify_space_attestation(&att, other_fp).is_err());

        // Tampered space_fp MUST fail verification.
        let mut tampered_fp = att.clone();
        tampered_fp.space_fp = "SP-0000-0000".to_owned();
        assert!(verify_space_attestation(&tampered_fp, device_fp).is_err());

        // Tampered signature MUST fail verification.
        let mut tampered_sig = att;
        tampered_sig.signature_b64 = BASE64.encode([0u8; 64]);
        assert!(verify_space_attestation(&tampered_sig, device_fp).is_err());

        // Adopting canonical space keypair unifies space_fp and lets second device sign valid attestations.
        let changed = owner_a_second
            .adopt_canonical_keypair(&owner_a.space_fp, &owner_a.key_der_b64, Some("小熊"))
            .expect("adopt canonical");
        assert!(changed);
        assert_eq!(owner_a_second.space_fp, owner_a.space_fp);
        assert_eq!(
            owner_a_second.public_key_raw_b64().unwrap(),
            owner_a.public_key_raw_b64().unwrap()
        );
        let att2 = owner_a_second
            .sign_device_attestation(other_fp)
            .expect("sign after adopt");
        assert!(verify_space_attestation(&att2, other_fp).is_ok());

        // Mismatched expected_space_fp during adopt MUST fail closed.
        assert!(
            owner_a_second
                .adopt_canonical_keypair("SP-DEAD-BEEF", &owner_a.key_der_b64, None)
                .is_err()
        );
    }
}
