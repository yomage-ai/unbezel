use std::{
    collections::HashSet,
    fmt,
    fs,
    path::{Path, PathBuf},
    sync::{Arc, OnceLock, RwLock},
};

use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use rcgen::{CertificateParams, KeyPair, PKCS_ED25519};
use rustls::{
    DigitallySignedStruct, DistinguishedName, Error as TlsError, SignatureScheme,
    client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier},
    crypto::{
        CryptoProvider, WebPkiSupportedAlgorithms, verify_tls12_signature, verify_tls13_signature,
    },
    pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, ServerName, UnixTime},
    server::danger::{ClientCertVerified, ClientCertVerifier},
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::error::TransportError;

/// Default persistent Ed25519 identity path on desktop platforms (`~/.unbezel/identity.json`).
pub fn default_identity_path() -> PathBuf {
    let home = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map_or_else(std::env::temp_dir, PathBuf::from);
    home.join(".unbezel").join("identity.json")
}

/// SHA-256 fingerprint of a peer's Ed25519 X.509 certificate.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct PeerFingerprint(pub [u8; 32]);

impl PeerFingerprint {
    pub fn from_cert_der(der: &[u8]) -> Self {
        let digest = Sha256::digest(der);
        let mut bytes = [0u8; 32];
        bytes.copy_from_slice(&digest);
        Self(bytes)
    }

    /// Compact 12-hex-char pairing code formatted as `XXXX-XXXX-XXXX`.
    pub fn short_code(&self) -> String {
        format!(
            "{:02X}{:02X}-{:02X}{:02X}-{:02X}{:02X}",
            self.0[0], self.0[1], self.0[2], self.0[3], self.0[4], self.0[5]
        )
    }

    pub fn full_hex(&self) -> String {
        let mut out = String::with_capacity(64);
        for b in self.0 {
            use std::fmt::Write as _;
            let _ = write!(&mut out, "{b:02x}");
        }
        out
    }

    /// Parses a 64-character hexadecimal SHA-256 certificate fingerprint (case-insensitive).
    pub fn from_hex(hex: &str) -> Option<Self> {
        let bytes = hex.trim().as_bytes();
        if bytes.len() != 64 {
            return None;
        }
        let (pairs, remainder) = bytes.as_chunks::<2>();
        if !remainder.is_empty() {
            return None;
        }
        let mut out = [0u8; 32];
        for (dst, &[hi_b, lo_b]) in out.iter_mut().zip(pairs) {
            let hi = hex_nibble(hi_b)?;
            let lo = hex_nibble(lo_b)?;
            *dst = (hi << 4) | lo;
        }
        Some(Self(out))
    }
}

const fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

impl fmt::Debug for PeerFingerprint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "PeerFingerprint({})", self.short_code())
    }
}

impl fmt::Display for PeerFingerprint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.short_code())
    }
}

/// Self-signed Ed25519 node identity used for mutual TLS over QUIC.
#[derive(Debug, Clone)]
pub struct NodeIdentity {
    cert_der: CertificateDer<'static>,
    key_der: Vec<u8>,
    fingerprint: PeerFingerprint,
}

#[derive(Debug, Serialize, Deserialize)]
struct PersistedIdentity {
    version: u8,
    device_id: String,
    fingerprint_short: String,
    fingerprint_hex: String,
    cert_der_b64: String,
    key_der_b64: String,
}

impl NodeIdentity {
    /// Loads a persisted Ed25519 identity from `path`, or generates and persists a new one
    /// atomically (with `0600` Unix permissions) so this device keeps a stable cryptographic
    /// identity across restarts, renames, and IP changes.
    pub fn load_or_generate(path: &Path, device_id: &str) -> Result<Self, TransportError> {
        Self::load_or_create(path, device_id)
    }

    /// Loads a persisted Ed25519 identity from `path`, or generates and persists a new one
    /// atomically so this device keeps a stable cryptographic identity across restarts, renames,
    /// and IP changes.
    pub fn load_or_create(path: &Path, device_id: &str) -> Result<Self, TransportError> {
        if path.try_exists()? {
            return Self::load_from_file(path);
        }
        let fresh = Self::generate(device_id)?;
        fresh.save_to_file(path, device_id)?;
        Ok(fresh)
    }

    /// Loads a persisted [`NodeIdentity`] from disk and validates its SHA-256 certificate digest.
    pub fn load_from_file(path: &Path) -> Result<Self, TransportError> {
        let raw = fs::read_to_string(path).map_err(TransportError::Io)?;
        let persisted: PersistedIdentity = serde_json::from_str(&raw)
            .map_err(|e| TransportError::Tls(format!("invalid identity file JSON: {e}")))?;
        let cert_bytes = BASE64
            .decode(persisted.cert_der_b64.trim())
            .map_err(|e| TransportError::Tls(format!("decode cert_der_b64: {e}")))?;
        let key_bytes = BASE64
            .decode(persisted.key_der_b64.trim())
            .map_err(|e| TransportError::Tls(format!("decode key_der_b64: {e}")))?;
        if cert_bytes.is_empty() || key_bytes.is_empty() {
            return Err(TransportError::Tls(
                "identity file contains empty cert or key".to_owned(),
            ));
        }
        let fingerprint = PeerFingerprint::from_cert_der(&cert_bytes);
        if !persisted.fingerprint_hex.is_empty()
            && !persisted
                .fingerprint_hex
                .eq_ignore_ascii_case(&fingerprint.full_hex())
        {
            return Err(TransportError::Tls(
                "persisted identity fingerprint mismatch".to_owned(),
            ));
        }
        let identity = Self {
            cert_der: CertificateDer::from(cert_bytes),
            key_der: key_bytes,
            fingerprint,
        };
        // A valid certificate alone is insufficient if a backup restored the wrong key.
        let challenge = b"unbezel/identity/check/v1";
        let proof = identity.sign_membership(challenge)?;
        verify_membership(identity.cert_der.as_ref(), challenge, &proof)?;
        Ok(identity)
    }

    /// Saves this identity atomically to `path` (restricting permissions to `0600` on Unix).
    pub fn save_to_file(&self, path: &Path, device_id: &str) -> Result<(), TransportError> {
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent)?;
        }
        let payload = PersistedIdentity {
            version: 1,
            device_id: device_id.to_owned(),
            fingerprint_short: self.fingerprint.short_code(),
            fingerprint_hex: self.fingerprint.full_hex(),
            cert_der_b64: BASE64.encode(self.cert_der.as_ref()),
            key_der_b64: BASE64.encode(&self.key_der),
        };
        let encoded = serde_json::to_string_pretty(&payload)
            .map_err(|e| TransportError::Tls(format!("serialize identity: {e}")))?;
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

    /// Generates a fresh Ed25519 self-signed certificate for `device_id`.
    pub fn generate(device_id: &str) -> Result<Self, TransportError> {
        let key_pair =
            KeyPair::generate_for(&PKCS_ED25519).map_err(|e| TransportError::Tls(e.to_string()))?;
        let params = CertificateParams::new(vec![
            format!("{device_id}.unbezel.local"),
            "unbezel.local".to_owned(),
        ])
        .map_err(|e| TransportError::Tls(e.to_string()))?;
        let cert = params
            .self_signed(&key_pair)
            .map_err(|e| TransportError::Tls(e.to_string()))?;
        let cert_der = CertificateDer::from(cert.der().to_vec());
        let fingerprint = PeerFingerprint::from_cert_der(cert_der.as_ref());
        let key_der = key_pair.serialize_der();

        Ok(Self {
            cert_der,
            key_der,
            fingerprint,
        })
    }

    pub fn fingerprint(&self) -> PeerFingerprint {
        self.fingerprint
    }

    pub fn sign_membership(&self, record: &[u8]) -> Result<Vec<u8>, TransportError> {
        let key = ring::signature::Ed25519KeyPair::from_pkcs8_maybe_unchecked(&self.key_der)
            .map_err(|_| TransportError::Tls("invalid node signing key".into()))?;
        Ok(key.sign(&membership_message(record)).as_ref().to_vec())
    }

    pub fn cert_chain(&self) -> Vec<CertificateDer<'static>> {
        vec![self.cert_der.clone()]
    }

    pub fn private_key(&self) -> PrivateKeyDer<'static> {
        PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(self.key_der.clone()))
    }
}

fn membership_message(record: &[u8]) -> Vec<u8> {
    [b"unbezel/personal-space/v1\0".as_slice(), record].concat()
}

/// The caller must also check the full certificate fingerprint against the roster or TLS peer.
pub fn verify_membership(cert: &[u8], record: &[u8], proof: &[u8]) -> Result<(), TransportError> {
    let der = CertificateDer::from(cert);
    webpki::EndEntityCert::try_from(&der)
        .and_then(|leaf| {
            leaf.verify_signature(webpki::ring::ED25519, &membership_message(record), proof)
        })
        .map_err(|_| TransportError::Tls("invalid personal space signature".into()))
}

/// Verification policy for peer certificate fingerprints.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrustMode {
    /// Only explicitly pinned fingerprints are accepted.
    PinnedOnly,
    /// Trust-on-first-use pairing mode: accepts unknown peers and records their fingerprint.
    AllowPairingTofu,
}

/// Thread-safe store of trusted peer fingerprints.
#[derive(Debug, Clone)]
pub struct TrustStore {
    inner: Arc<RwLock<TrustInner>>,
}

#[derive(Debug)]
struct TrustInner {
    mode: TrustMode,
    trusted: HashSet<PeerFingerprint>,
    table_peers: HashSet<PeerFingerprint>,
    trusted_codes: HashSet<String>,
    revoked_codes: HashSet<String>,
}

fn normalize_fp_code(code: &str) -> String {
    code.trim().to_ascii_uppercase()
}

impl TrustStore {
    pub fn new(mode: TrustMode) -> Self {
        Self {
            inner: Arc::new(RwLock::new(TrustInner {
                mode,
                trusted: HashSet::new(),
                table_peers: HashSet::new(),
                trusted_codes: HashSet::new(),
                revoked_codes: HashSet::new(),
            })),
        }
    }

    pub fn allow_pairing_tofu() -> Self {
        Self::new(TrustMode::AllowPairingTofu)
    }

    pub fn pinned_only() -> Self {
        Self::new(TrustMode::PinnedOnly)
    }

    pub fn set_mode(&self, mode: TrustMode) {
        if let Ok(mut guard) = self.inner.write() {
            guard.mode = mode;
        }
    }

    pub fn mode(&self) -> TrustMode {
        self.inner
            .read()
            .map_or(TrustMode::PinnedOnly, |guard| guard.mode)
    }

    pub fn trust(&self, fp: PeerFingerprint) {
        if let Ok(mut guard) = self.inner.write() {
            let short = normalize_fp_code(&fp.short_code());
            let full = normalize_fp_code(&fp.full_hex());
            guard.revoked_codes.remove(&short);
            guard.revoked_codes.remove(&full);
            guard.trusted_codes.insert(short);
            guard.trusted_codes.insert(full);
            guard.trusted.insert(fp);
        }
    }

    /// Trusts a peer by its short pairing code (`XXXX-XXXX-XXXX`) or full 64-char SHA-256 hex.
    pub fn trust_code(&self, code: &str) {
        let norm = normalize_fp_code(code);
        if norm.is_empty() {
            return;
        }
        if let Ok(mut guard) = self.inner.write() {
            guard.revoked_codes.remove(&norm);
            guard.trusted_codes.insert(norm);
        }
    }

    /// Revokes a peer fingerprint so active & future TLS handshakes reject it until re-trusted.
    pub fn revoke(&self, fp: PeerFingerprint) {
        if let Ok(mut guard) = self.inner.write() {
            let short = normalize_fp_code(&fp.short_code());
            let full = normalize_fp_code(&fp.full_hex());
            guard.trusted.remove(&fp);
            guard.trusted_codes.remove(&short);
            guard.trusted_codes.remove(&full);
            guard.revoked_codes.insert(short);
            guard.revoked_codes.insert(full);
        }
    }

    /// Revokes a peer by short pairing code (`XXXX-XXXX-XXXX`) or full 64-char SHA-256 hex.
    pub fn revoke_code(&self, code: &str) {
        let norm = normalize_fp_code(code);
        if norm.is_empty() {
            return;
        }
        if let Ok(mut guard) = self.inner.write() {
            guard.trusted.retain(|fp| {
                normalize_fp_code(&fp.short_code()) != norm
                    && normalize_fp_code(&fp.full_hex()) != norm
            });
            guard.trusted_codes.remove(&norm);
            guard.revoked_codes.insert(norm);
        }
    }

    /// Removes a provisional or rejected peer fingerprint from trusted memory without permanently banning it.
    pub fn unapprove_code(&self, code: &str) {
        let norm = normalize_fp_code(code);
        if norm.is_empty() {
            return;
        }
        if let Ok(mut guard) = self.inner.write() {
            guard.trusted.retain(|fp| {
                normalize_fp_code(&fp.short_code()) != norm
                    && normalize_fp_code(&fp.full_hex()) != norm
            });
            guard.trusted_codes.remove(&norm);
        }
    }

    /// Replaces all in-memory trusted pins (including any provisional TOFU entries) with the
    /// exact set of user-approved pairing codes.
    pub fn sync_approved_codes<I, S>(&self, codes: I)
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        if let Ok(mut guard) = self.inner.write() {
            guard.trusted.clear();
            guard.trusted_codes.clear();
            for raw in codes {
                let norm = normalize_fp_code(raw.as_ref());
                if !norm.is_empty() && !guard.revoked_codes.contains(&norm) {
                    guard.trusted_codes.insert(norm);
                }
            }
        }
    }

    /// Separate admission list for reconnecting table-only connections in
    /// pinned mode. These keys are never trusted for a desktop session.
    pub fn sync_table_peers(&self, peers: impl IntoIterator<Item = PeerFingerprint>) {
        if let Ok(mut guard) = self.inner.write() {
            guard.table_peers = peers.into_iter().collect();
        }
    }

    pub(crate) fn permits_table(&self, fp: PeerFingerprint) -> bool {
        self.inner.read().is_ok_and(|guard| {
            guard.table_peers.contains(&fp)
                && !guard
                    .revoked_codes
                    .contains(&normalize_fp_code(&fp.short_code()))
                && !guard
                    .revoked_codes
                    .contains(&normalize_fp_code(&fp.full_hex()))
        })
    }

    pub fn is_trusted(&self, fp: PeerFingerprint) -> bool {
        self.inner.read().is_ok_and(|guard| {
            let short = normalize_fp_code(&fp.short_code());
            let full = normalize_fp_code(&fp.full_hex());
            if guard.revoked_codes.contains(&short) || guard.revoked_codes.contains(&full) {
                return false;
            }
            guard.trusted.contains(&fp)
                || guard.trusted_codes.contains(&short)
                || guard.trusted_codes.contains(&full)
        })
    }

    pub fn is_revoked(&self, fp: PeerFingerprint) -> bool {
        self.inner.read().is_ok_and(|guard| {
            let short = normalize_fp_code(&fp.short_code());
            let full = normalize_fp_code(&fp.full_hex());
            guard.revoked_codes.contains(&short) || guard.revoked_codes.contains(&full)
        })
    }

    pub fn verify_or_record(&self, fp: PeerFingerprint) -> bool {
        let Ok(guard) = self.inner.read() else {
            return false;
        };
        let short = normalize_fp_code(&fp.short_code());
        let full = normalize_fp_code(&fp.full_hex());
        if guard.revoked_codes.contains(&short) || guard.revoked_codes.contains(&full) {
            return false;
        }
        if guard.trusted.contains(&fp)
            || guard.trusted_codes.contains(&short)
            || guard.trusted_codes.contains(&full)
        {
            return true;
        }
        match guard.mode {
            TrustMode::PinnedOnly => false,
            TrustMode::AllowPairingTofu => {
                // Allow the handshake to complete for interactive app-level pairing approval
                // without promoting an unapproved peer into the pinned trust set.
                true
            }
        }
    }
}

#[allow(deprecated)] // `ring` compiles zero-CMake on Win/Mac; upgrade to PQ provider when aws-lc-rs is zero-dep.
pub(crate) fn ring_provider() -> Arc<CryptoProvider> {
    static PROVIDER: OnceLock<Arc<CryptoProvider>> = OnceLock::new();
    Arc::clone(PROVIDER.get_or_init(|| Arc::new(rustls::crypto::ring::default_provider())))
}

/// Mutual-TLS verifier validating cryptographic handshake signatures and checking
/// the peer's SHA-256 certificate fingerprint against [`TrustStore`].
#[derive(Debug)]
pub(crate) struct FingerprintVerifier {
    // QUIC authenticates the certificate before the application tag is read.
    // Table pins only open that first gate. The tag is checked again in quic.rs.
    table_pins: bool,
    trust: TrustStore,
    supported: WebPkiSupportedAlgorithms,
}

impl FingerprintVerifier {
    pub(crate) fn new(trust: TrustStore, table_pins: bool) -> Self {
        let supported = ring_provider().signature_verification_algorithms;
        Self {
            table_pins,
            trust,
            supported,
        }
    }
}

impl ServerCertVerifier for FingerprintVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, TlsError> {
        let fp = PeerFingerprint::from_cert_der(end_entity.as_ref());
        if self.trust.verify_or_record(fp) || (self.table_pins && self.trust.permits_table(fp)) {
            Ok(ServerCertVerified::assertion())
        } else {
            Err(TlsError::General(format!(
                "untrusted peer certificate fingerprint {fp}"
            )))
        }
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, TlsError> {
        verify_tls12_signature(message, cert, dss, &self.supported)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, TlsError> {
        verify_tls13_signature(message, cert, dss, &self.supported)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.supported.supported_schemes()
    }
}

impl ClientCertVerifier for FingerprintVerifier {
    fn root_hint_subjects(&self) -> &[DistinguishedName] {
        &[]
    }

    fn verify_client_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _now: UnixTime,
    ) -> Result<ClientCertVerified, TlsError> {
        let fp = PeerFingerprint::from_cert_der(end_entity.as_ref());
        if self.trust.verify_or_record(fp) || (self.table_pins && self.trust.permits_table(fp)) {
            Ok(ClientCertVerified::assertion())
        } else {
            Err(TlsError::General(format!(
                "untrusted client certificate fingerprint {fp}"
            )))
        }
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, TlsError> {
        verify_tls12_signature(message, cert, dss, &self.supported)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, TlsError> {
        verify_tls13_signature(message, cert, dss, &self.supported)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.supported.supported_schemes()
    }

    fn client_auth_mandatory(&self) -> bool {
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn persistent_identity_survives_reload_and_trust_revocation_blocks_handshake() {
        let dir = std::env::temp_dir().join(format!(
            "unbezel-id-test-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos())
        ));
        let path = dir.join("identity.json");

        let id1 = NodeIdentity::load_or_create(&path, "mac-test").expect("create identity");
        let id2 = NodeIdentity::load_or_create(&path, "mac-renamed").expect("reload identity");
        assert_eq!(id1.fingerprint(), id2.fingerprint());
        assert_eq!(id1.fingerprint().short_code(), id2.fingerprint().short_code());

        let mut wrong = id1.clone();
        wrong.key_der = NodeIdentity::generate("other").unwrap().key_der;
        wrong.save_to_file(&path, "mac-test").unwrap();
        assert!(NodeIdentity::load_or_create(&path, "mac-test").is_err());
        fs::write(&path, b"damaged").unwrap();
        assert!(NodeIdentity::load_or_create(&path, "mac-test").is_err());
        assert_eq!(fs::read(&path).unwrap(), b"damaged");

        let trust = TrustStore::allow_pairing_tofu();
        assert!(trust.verify_or_record(id1.fingerprint()));
        trust.revoke_code(&id1.fingerprint().short_code());
        assert!(trust.is_revoked(id1.fingerprint()));
        assert!(!trust.verify_or_record(id1.fingerprint()));

        trust.trust_code(&id1.fingerprint().short_code());
        assert!(!trust.is_revoked(id1.fingerprint()));
        assert!(trust.is_trusted(id1.fingerprint()));
        assert!(trust.verify_or_record(id1.fingerprint()));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn pinned_only_rejects_unapproved_tofu_peer() {
        let approved = NodeIdentity::generate("approved").expect("approved");
        let rejected = NodeIdentity::generate("rejected").expect("rejected");
        let trust = TrustStore::allow_pairing_tofu();

        // Unapproved peer can finish initial handshake under TOFU for app-level review
        assert!(trust.verify_or_record(rejected.fingerprint()));
        // Explicit approval only adds the approved peer
        trust.trust_code(&approved.fingerprint().short_code());
        // Switching to PinnedOnly must reject the unapproved/rejected peer immediately
        trust.sync_approved_codes([approved.fingerprint().short_code()]);
        trust.set_mode(TrustMode::PinnedOnly);

        assert!(trust.verify_or_record(approved.fingerprint()));
        assert!(!trust.verify_or_record(rejected.fingerprint()));
    }
}
