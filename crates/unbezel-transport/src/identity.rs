use std::{
    collections::HashSet,
    fmt,
    sync::{Arc, RwLock},
};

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
use sha2::{Digest, Sha256};

use crate::error::TransportError;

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

impl NodeIdentity {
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

    pub fn cert_chain(&self) -> Vec<CertificateDer<'static>> {
        vec![self.cert_der.clone()]
    }

    pub fn private_key(&self) -> PrivateKeyDer<'static> {
        PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(self.key_der.clone()))
    }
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
}

impl TrustStore {
    pub fn new(mode: TrustMode) -> Self {
        Self {
            inner: Arc::new(RwLock::new(TrustInner {
                mode,
                trusted: HashSet::new(),
            })),
        }
    }

    pub fn allow_pairing_tofu() -> Self {
        Self::new(TrustMode::AllowPairingTofu)
    }

    pub fn pinned_only() -> Self {
        Self::new(TrustMode::PinnedOnly)
    }

    pub fn trust(&self, fp: PeerFingerprint) {
        if let Ok(mut guard) = self.inner.write() {
            guard.trusted.insert(fp);
        }
    }

    pub fn is_trusted(&self, fp: PeerFingerprint) -> bool {
        self.inner
            .read()
            .is_ok_and(|guard| guard.trusted.contains(&fp))
    }

    pub fn verify_or_record(&self, fp: PeerFingerprint) -> bool {
        let Ok(mut guard) = self.inner.write() else {
            return false;
        };
        if guard.trusted.contains(&fp) {
            return true;
        }
        match guard.mode {
            TrustMode::PinnedOnly => false,
            TrustMode::AllowPairingTofu => {
                guard.trusted.insert(fp);
                true
            }
        }
    }
}

#[allow(deprecated)] // `ring` compiles zero-CMake on Win/Mac; upgrade to PQ provider when aws-lc-rs is zero-dep.
pub(crate) fn ring_provider() -> Arc<CryptoProvider> {
    Arc::new(rustls::crypto::ring::default_provider())
}

/// Mutual-TLS verifier validating cryptographic handshake signatures and checking
/// the peer's SHA-256 certificate fingerprint against [`TrustStore`].
#[derive(Debug)]
pub(crate) struct FingerprintVerifier {
    trust: TrustStore,
    supported: WebPkiSupportedAlgorithms,
}

impl FingerprintVerifier {
    #[allow(deprecated)]
    pub(crate) fn new(trust: TrustStore) -> Self {
        Self {
            trust,
            supported: rustls::crypto::ring::default_provider().signature_verification_algorithms,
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
        if self.trust.verify_or_record(fp) {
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
        if self.trust.verify_or_record(fp) {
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
