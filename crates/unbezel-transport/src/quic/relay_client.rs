//! Production relay control client (pinned TLS 1.3 `/v1/rendezvous`, `/v1/revoke`,
//! `/v1/probe`, `/v1/events` SSE presence/signaling), profile URI parser, and 1-RTT
//! `UBRC` UDP return-routability path validation.

use std::{
    collections::HashMap,
    fmt,
    fmt::Write as _,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, UdpSocket},
    sync::{Arc, Mutex as StdMutex},
    time::{Duration, Instant},
};

use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use ring::{
    digest::{SHA256, digest},
    rand::{SecureRandom, SystemRandom},
};
use rustls::{
    CertificateError, ClientConfig as RustlsClientConfig, DigitallySignedStruct,
    Error as RustlsError, SignatureScheme,
    client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier},
    crypto::{CryptoProvider, verify_tls12_signature, verify_tls13_signature},
    pki_types::{CertificateDer, ServerName, UnixTime},
};
use serde::{Deserialize, Serialize};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpStream, UdpSocket as TokioUdpSocket},
    sync::{mpsc, watch},
    task::JoinHandle,
    time::{Instant as TokioInstant, timeout},
};
use tokio_rustls::{TlsConnector, client::TlsStream};
use unbezel_relay_proto::{
    CONTROL_PACKET, Circuit, ControlFrame, ControlOp, ControlPacket, TAG, Ticket,
};

use super::{PeerFingerprint, PeerSession, PersonalLink, QuicNode, TransportError};

const CONTROL_IO_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_CONTROL_RESPONSE_BYTES: usize = 64 * 1024;
const MAX_HTTP_HEADER_BYTES: usize = 8 * 1024;
const PROBE_RETRY_INTERVAL: Duration = Duration::from_millis(200);
const SSE_IDLE_READ_TIMEOUT: Duration = Duration::from_secs(60);
const SSE_INITIAL_BACKOFF: Duration = Duration::from_secs(1);
const SSE_MAX_BACKOFF: Duration = Duration::from_secs(30);
/// Maximum UTF-8 byte length of any single discovery metadata string (`id`, `name`, `plat`, `ver`).
pub const MAX_RELAY_DISCOVERY_FIELD_BYTES: usize = 128;
const MAX_RAW_DISCOVERY_QUERY_VAL_BYTES: usize = 2048;

/// Connection details for a production `unbezel-relay node` TLS 1.3 control plane.
#[derive(Clone, PartialEq, Eq)]
pub struct RelayControlEndpoint {
    /// Host and port of the relay's TLS 1.3 control listener (e.g. `"168.107.59.157:44781"`).
    pub control_addr: String,
    /// Account-scoped bearer token (`Authorization: Bearer <token>`).
    pub bearer_token: String,
    /// Pinned 64-hex lowercase SHA-256 digest of the relay server's leaf DER certificate.
    pub tls_sha256_pin: String,
}

impl fmt::Debug for RelayControlEndpoint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RelayControlEndpoint")
            .field("control_addr", &self.control_addr)
            .field("tls_sha256_pin", &self.tls_sha256_pin)
            .finish_non_exhaustive()
    }
}

/// Authorized one-direction circuit lease returned by `POST /v1/rendezvous`.
#[derive(Clone)]
pub struct RelayLease {
    pub circuit: Circuit,
    pub side: u8,
    pub secret: [u8; 32],
    pub udp_addr: SocketAddr,
    pub expires_in_secs: u32,
    pub rendezvous_rtt: Duration,
    /// Relay-observed control-plane IP of the remote peer (when provided by the relay server).
    pub peer_observed_ip: Option<IpAddr>,
}

impl fmt::Debug for RelayLease {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RelayLease")
            .field("circuit", &self.circuit)
            .field("side", &self.side)
            .field("udp_addr", &self.udp_addr)
            .field("expires_in_secs", &self.expires_in_secs)
            .field("rendezvous_rtt", &self.rendezvous_rtt)
            .finish_non_exhaustive()
    }
}

/// Result of completing the 1-RTT `UBRC` return-routability UDP handshake.
#[derive(Debug, Clone, Copy)]
pub struct RelayPathStatus {
    pub peer_bound: bool,
    pub bind_rtt: Duration,
}

/// Connection metadata returned when establishing a session via [`QuicNode::resume_via_public_relay`].
#[derive(Debug, Clone, Copy)]
pub struct RelayConnectionInfo {
    pub circuit: Circuit,
    pub side: u8,
    pub udp_addr: SocketAddr,
    pub expires_in_secs: u32,
    pub rendezvous_rtt: Duration,
    pub bind_rtt: Duration,
    pub peer_bound: bool,
    pub peer_observed_ip: Option<IpAddr>,
}

#[derive(Deserialize)]
struct RendezvousApiResponse {
    circuit_id: u64,
    generation: u32,
    side: u8,
    secret_b64: String,
    udp_addr: String,
    expires_in_secs: u32,
    #[serde(default)]
    peer_observed_ip: Option<IpAddr>,
}

#[derive(Deserialize)]
struct ProbeApiResponse {
    ok: bool,
    circuit_id: u64,
    generation: u32,
    side: u8,
    secret_b64: String,
    udp_addr: String,
    #[allow(dead_code)]
    expires_in_secs: u32,
}

/// Lightweight same-account discovery summary optionally advertised on `GET /v1/events`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RelayDiscoveryCard {
    pub device_id: String,
    pub name: String,
    pub platform: String,
    pub protocol_version: u16,
    pub app_version: String,
    pub supports_tables: bool,
    pub discoverable: bool,
}

/// Online peer entry observed on the same relay account, pairing its 64-hex fingerprint with
/// an optional [`RelayDiscoveryCard`] when that peer opted into same-relay discoverability.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RelayPresencePeer {
    pub fingerprint: String,
    pub card: Option<RelayDiscoveryCard>,
}

#[derive(Deserialize)]
struct PresencePeerApiPayload {
    fp: String,
    #[serde(default)]
    discoverable: bool,
    #[serde(default)]
    id: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    platform: String,
    #[serde(default)]
    proto: u16,
    #[serde(default)]
    app_ver: String,
    #[serde(default)]
    supports_tables: bool,
}

#[derive(Deserialize)]
struct PresenceApiPayload {
    online: Vec<String>,
    #[serde(default)]
    peers: Vec<PresencePeerApiPayload>,
}

#[derive(Deserialize)]
struct IncomingRendezvousApiPayload {
    peer_fp: String,
    purpose: String,
    circuit_id: u64,
    generation: u32,
    side: u8,
    secret_b64: String,
    udp_addr: String,
    expires_in_secs: u32,
    #[serde(default)]
    peer_observed_ip: Option<IpAddr>,
}

/// End-to-end health probe report for a production relay endpoint.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RelayProbeReport {
    pub tls_ok: bool,
    pub auth_ok: bool,
    pub udp_ok: bool,
    pub tls_rtt_ms: Option<f64>,
    pub udp_rtt_ms: Option<f64>,
    pub udp_addr: Option<String>,
    pub error: Option<String>,
}

/// Events emitted by [`RelayPresenceClient`] over pinned TLS 1.3 SSE (`GET /v1/events`).
#[derive(Debug, Clone)]
pub enum RelayPresenceEvent {
    Connected {
        tls_rtt: Duration,
    },
    OnlinePeers(Vec<String>),
    IncomingRendezvous {
        peer_fp: String,
        purpose: String,
        lease: RelayLease,
    },
    Disconnected(String),
}

/// Handle controlling a background [`RelayPresenceClient`] task; stops cleanly on `stop()` or drop.
pub struct RelayPresenceHandle {
    stop_tx: watch::Sender<bool>,
    online_peers: Arc<StdMutex<Vec<RelayPresencePeer>>>,
    task: StdMutex<Option<JoinHandle<()>>>,
}

impl fmt::Debug for RelayPresenceHandle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RelayPresenceHandle")
            .field("stopped", &*self.stop_tx.borrow())
            .finish_non_exhaustive()
    }
}

impl RelayPresenceHandle {
    /// Returns the latest account-scoped online peers and their sanitized [`RelayDiscoveryCard`]s.
    ///
    /// Updated synchronously right before each [`RelayPresenceEvent::OnlinePeers`] event is sent.
    #[must_use]
    pub fn online_peers_meta(&self) -> Vec<RelayPresencePeer> {
        self.online_peers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// Signals the presence stream to stop and cancels any in-flight I/O immediately.
    pub fn stop(&self) {
        let _ = self.stop_tx.send(true);
        if let Ok(mut guard) = self.task.lock()
            && let Some(task) = guard.take()
        {
            task.abort();
        }
    }
}

impl Drop for RelayPresenceHandle {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Long-lived pinned TLS 1.3 SSE presence and incoming-rendezvous client with exponential backoff.
#[derive(Debug)]
pub struct RelayPresenceClient;

impl RelayPresenceClient {
    /// Spawns a background presence/signaling stream for `(endpoint, local_fp)`.
    ///
    /// Never logs bearer tokens. Stops cleanly when the returned [`RelayPresenceHandle`]
    /// is stopped/dropped or when the event receiver is dropped.
    pub fn spawn(
        endpoint: RelayControlEndpoint,
        local_fp: PeerFingerprint,
    ) -> (
        RelayPresenceHandle,
        mpsc::UnboundedReceiver<RelayPresenceEvent>,
    ) {
        Self::spawn_with_card(endpoint, local_fp, None)
    }

    /// Spawns a background presence/signaling stream carrying an optional same-account
    /// [`RelayDiscoveryCard`] on `GET /v1/events`.
    pub fn spawn_with_card(
        endpoint: RelayControlEndpoint,
        local_fp: PeerFingerprint,
        card: Option<RelayDiscoveryCard>,
    ) -> (
        RelayPresenceHandle,
        mpsc::UnboundedReceiver<RelayPresenceEvent>,
    ) {
        let (events_tx, events_rx) = mpsc::unbounded_channel();
        let (stop_tx, stop_rx) = watch::channel(false);
        let online_peers = Arc::new(StdMutex::new(Vec::new()));
        let task = tokio::spawn(run_presence_loop(
            endpoint,
            local_fp,
            card,
            Arc::clone(&online_peers),
            events_tx,
            stop_rx,
        ));
        (
            RelayPresenceHandle {
                stop_tx,
                online_peers,
                task: StdMutex::new(Some(task)),
            },
            events_rx,
        )
    }
}

/// Parsed `unbezel-relay://<host>:<port>?pin=<64hex>&token=<token>[&name=<pct-encoded>]` URI.
#[derive(Clone, PartialEq, Eq)]
pub struct RelayProfileUri {
    pub control_addr: String,
    pub tls_sha256_pin: String,
    pub bearer_token: String,
    pub name: Option<String>,
}

impl fmt::Debug for RelayProfileUri {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RelayProfileUri")
            .field("control_addr", &self.control_addr)
            .field("tls_sha256_pin", &self.tls_sha256_pin)
            .field("name", &self.name)
            .finish_non_exhaustive()
    }
}

impl RelayProfileUri {
    /// Parses and validates an `unbezel-relay://` profile URI. Never includes the token in errors.
    pub fn parse(raw: &str) -> Result<Self, String> {
        let trimmed = raw.trim();
        let scheme = "unbezel-relay://";
        let Some((prefix, rest)) = trimmed.split_at_checked(scheme.len()) else {
            return Err("invalid URI scheme (expected unbezel-relay://)".to_owned());
        };
        if !prefix.eq_ignore_ascii_case(scheme) {
            return Err("invalid URI scheme (expected unbezel-relay://)".to_owned());
        }
        if rest.contains('#') {
            return Err("URI fragment '#' is not allowed".to_owned());
        }
        let Some((authority_raw, query)) = rest.split_once('?') else {
            return Err("missing URI query parameters (?pin=...&token=...)".to_owned());
        };
        let authority = authority_raw.strip_suffix('/').unwrap_or(authority_raw);
        validate_control_addr(authority)?;

        let mut pin: Option<String> = None;
        let mut token: Option<String> = None;
        let mut name: Option<String> = None;

        for pair in query.split('&') {
            if pair.is_empty() {
                continue;
            }
            let Some((k, v)) = pair.split_once('=') else {
                return Err("malformed query parameter (expected key=value)".to_owned());
            };
            match k {
                "pin" => {
                    if pin.is_some() {
                        return Err("duplicate pin parameter".to_owned());
                    }
                    let decoded = percent_decode(v)?;
                    if decoded.len() != 64 || parse_hex_32(&decoded).is_none() {
                        return Err("invalid pin (expected 64 hex chars)".to_owned());
                    }
                    pin = Some(decoded.to_ascii_lowercase());
                }
                "token" => {
                    if token.is_some() {
                        return Err("duplicate token parameter".to_owned());
                    }
                    let decoded = percent_decode(v)?;
                    if decoded.is_empty() || decoded.bytes().any(|b| b <= 0x20 || b == 0x7f) {
                        return Err("invalid bearer token parameter".to_owned());
                    }
                    token = Some(decoded);
                }
                "name" => {
                    if name.is_some() {
                        return Err("duplicate name parameter".to_owned());
                    }
                    let decoded = percent_decode(v)?;
                    if decoded.bytes().any(|b| b < 0x20 || b == 0x7f) {
                        return Err("invalid control characters in name parameter".to_owned());
                    }
                    if !decoded.is_empty() {
                        name = Some(decoded);
                    }
                }
                "" => return Err("empty query parameter key".to_owned()),
                _ => {
                    let _ = percent_decode(v)?;
                }
            }
        }

        let tls_sha256_pin = pin.ok_or_else(|| "missing pin query parameter".to_owned())?;
        let bearer_token = token.ok_or_else(|| "missing token query parameter".to_owned())?;

        Ok(Self {
            control_addr: authority.to_owned(),
            tls_sha256_pin,
            bearer_token,
            name,
        })
    }

    /// Formats this relay profile as a shareable `unbezel-relay://` URI.
    pub fn to_uri(&self) -> String {
        let mut out = format!(
            "unbezel-relay://{}?pin={}&token={}",
            self.control_addr.trim(),
            self.tls_sha256_pin.trim().to_ascii_lowercase(),
            percent_encode(&self.bearer_token),
        );
        if let Some(ref name) = self.name
            && !name.is_empty()
        {
            out.push_str("&name=");
            out.push_str(&percent_encode(name));
        }
        out
    }

    /// Converts this parsed profile URI into a [`RelayControlEndpoint`].
    pub fn to_endpoint(&self) -> RelayControlEndpoint {
        RelayControlEndpoint {
            control_addr: self.control_addr.clone(),
            bearer_token: self.bearer_token.clone(),
            tls_sha256_pin: self.tls_sha256_pin.to_ascii_lowercase(),
        }
    }
}

/// Requests an account-scoped bidirectional circuit lease over pinned TLS 1.3 for a specific
/// `purpose` (`"control"`, `"media"`, or `"pair"`).
pub async fn rendezvous_via_relay_purpose(
    endpoint: &RelayControlEndpoint,
    local_fingerprint: PeerFingerprint,
    peer_fingerprint: PeerFingerprint,
    purpose: &str,
    ttl_secs: Option<u32>,
    replace: bool,
) -> Result<RelayLease, TransportError> {
    let started = Instant::now();
    let body = serde_json::json!({
        "local_fingerprint": local_fingerprint.full_hex(),
        "peer_fingerprint": peer_fingerprint.full_hex(),
        "purpose": purpose,
        "ttl_secs": ttl_secs,
        "replace": replace,
    })
    .to_string();

    let (status, resp_body) =
        send_pinned_https_request(endpoint, "POST", "/v1/rendezvous", Some(&body)).await?;
    if status != 200 {
        return Err(TransportError::Handshake(format!(
            "relay rendezvous failed (HTTP {status}): {resp_body}"
        )));
    }
    let parsed: RendezvousApiResponse = serde_json::from_str(&resp_body).map_err(|e| {
        TransportError::Handshake(format!("invalid relay rendezvous response: {e}"))
    })?;
    parse_lease_fields(
        parsed.circuit_id,
        parsed.generation,
        parsed.side,
        &parsed.secret_b64,
        &parsed.udp_addr,
        parsed.expires_in_secs,
        started.elapsed(),
        parsed.peer_observed_ip,
        CONTROL_IO_TIMEOUT,
    )
    .await
}

/// Requests an account-scoped bidirectional `"control"` circuit lease over pinned TLS 1.3.
pub async fn rendezvous_via_relay(
    endpoint: &RelayControlEndpoint,
    local_fingerprint: PeerFingerprint,
    peer_fingerprint: PeerFingerprint,
    ttl_secs: Option<u32>,
    replace: bool,
) -> Result<RelayLease, TransportError> {
    rendezvous_via_relay_purpose(
        endpoint,
        local_fingerprint,
        peer_fingerprint,
        "control",
        ttl_secs,
        replace,
    )
    .await
}

/// Requests an account-scoped bidirectional `"pair"` circuit lease over pinned TLS 1.3 for
/// initial cross-relay `PersonalLink::Pair` verification.
pub async fn rendezvous_pair_via_relay(
    endpoint: &RelayControlEndpoint,
    local_fingerprint: PeerFingerprint,
    peer_fingerprint: PeerFingerprint,
    ttl_secs: Option<u32>,
    replace: bool,
) -> Result<RelayLease, TransportError> {
    rendezvous_via_relay_purpose(
        endpoint,
        local_fingerprint,
        peer_fingerprint,
        "pair",
        ttl_secs,
        replace,
    )
    .await
}

/// End-to-end relay connectivity probe: verifies pinned TLS 1.3 handshake, Bearer token
/// authentication (`POST /v1/probe`), and a real 1-RTT `UBRC` UDP bind on the returned worker.
#[allow(clippy::too_many_lines)]
pub async fn probe_relay_endpoint(
    endpoint: &RelayControlEndpoint,
    overall_timeout: Duration,
) -> RelayProbeReport {
    let mut report = RelayProbeReport::default();
    let deadline = TokioInstant::now() + overall_timeout;

    let rem = deadline.saturating_duration_since(TokioInstant::now());
    if rem.is_zero() {
        report.error = Some("probe timed out before connecting".to_owned());
        return report;
    }

    let (mut tls, tls_rtt) = match connect_pinned_tls(endpoint, rem).await {
        Ok(pair) => pair,
        Err(err) => {
            report.error = Some(err.to_string());
            return report;
        }
    };
    report.tls_ok = true;
    report.tls_rtt_ms = Some(tls_rtt.as_secs_f64() * 1000.0);

    if let Err(err) = validate_header_bearer_token(&endpoint.bearer_token) {
        report.error = Some(err.to_string());
        return report;
    }

    let rem = deadline.saturating_duration_since(TokioInstant::now());
    if rem.is_zero() {
        report.error = Some("probe timed out after TLS handshake".to_owned());
        return report;
    }

    let req = format!(
        "POST /v1/probe HTTP/1.1\r\nHost: {}\r\nAuthorization: Bearer {}\r\nContent-Type: application/json\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
        endpoint.control_addr, endpoint.bearer_token
    );
    if !matches!(
        timeout(rem, tls.write_all(req.as_bytes())).await,
        Ok(Ok(()))
    ) || !matches!(
        timeout(
            deadline.saturating_duration_since(TokioInstant::now()),
            tls.flush()
        )
        .await,
        Ok(Ok(()))
    ) {
        report.error = Some("failed to send relay probe request".to_owned());
        return report;
    }

    let rem = deadline.saturating_duration_since(TokioInstant::now());
    let (status, resp_body) = match read_full_http_response(&mut tls, rem).await {
        Ok(res) => res,
        Err(err) => {
            report.error = Some(err.to_string());
            return report;
        }
    };
    drop(tls);

    if status == 401 {
        report.error = Some("relay authentication failed (HTTP 401)".to_owned());
        return report;
    }
    if status != 200 {
        if matches!(status, 429 | 503) {
            report.auth_ok = true;
        }
        report.error = Some(format!("relay probe failed (HTTP {status}): {resp_body}"));
        return report;
    }
    report.auth_ok = true;

    let parsed: ProbeApiResponse = match serde_json::from_str(&resp_body) {
        Ok(p) => p,
        Err(err) => {
            report.error = Some(format!("invalid relay probe response: {err}"));
            return report;
        }
    };
    if !parsed.ok || parsed.side > 1 {
        report.error = Some("relay probe returned invalid circuit parameters".to_owned());
        return report;
    }
    let secret = match decode_secret_b64(&parsed.secret_b64) {
        Ok(s) => s,
        Err(err) => {
            report.error = Some(err.to_string());
            return report;
        }
    };
    report.udp_addr = Some(parsed.udp_addr.clone());

    let rem = deadline.saturating_duration_since(TokioInstant::now());
    let udp_addr = match resolve_udp_addr(&parsed.udp_addr, rem).await {
        Ok(addr) => addr,
        Err(err) => {
            report.error = Some(err.to_string());
            return report;
        }
    };
    let bind_addr = match udp_addr {
        SocketAddr::V4(_) => SocketAddr::from((Ipv4Addr::UNSPECIFIED, 0)),
        SocketAddr::V6(_) => SocketAddr::from((Ipv6Addr::UNSPECIFIED, 0)),
    };
    let socket = match UdpSocket::bind(bind_addr) {
        Ok(s) => s,
        Err(err) => {
            report.error = Some(format!("failed to bind local UDP probe socket: {err}"));
            return report;
        }
    };
    let ticket = Ticket::new(
        Circuit {
            id: parsed.circuit_id,
            generation: parsed.generation,
        },
        &secret,
    );
    let rem = deadline.saturating_duration_since(TokioInstant::now());
    match validate_relay_path(&socket, udp_addr, &ticket, parsed.side, rem, false).await {
        Ok(status) => {
            report.udp_ok = true;
            report.udp_rtt_ms = Some(status.bind_rtt.as_secs_f64() * 1000.0);
        }
        Err(err) => {
            report.error = Some(err.to_string());
        }
    }
    report
}

/// Revokes an account-owned circuit on the relay control plane over pinned TLS 1.3.
pub async fn revoke_relay_circuit(
    endpoint: &RelayControlEndpoint,
    circuit_id: u64,
) -> Result<bool, TransportError> {
    let body = serde_json::json!({ "circuit_id": circuit_id }).to_string();
    let (status, resp_body) =
        send_pinned_https_request(endpoint, "POST", "/v1/revoke", Some(&body)).await?;
    if status != 200 {
        return Err(TransportError::Handshake(format!(
            "relay revoke failed (HTTP {status}): {resp_body}"
        )));
    }
    let v: serde_json::Value = serde_json::from_str(&resp_body)
        .map_err(|e| TransportError::Handshake(format!("invalid revoke response: {e}")))?;
    Ok(v.get("revoked")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false))
}

/// Extends an active account-owned relay circuit's TTL in place over pinned TLS 1.3 (`POST /v1/renew`)
/// without interrupting the live QUIC session or resetting replay state.
///
/// Returns `Ok(Some(new_expires_in_secs))` when renewed, or `Ok(None)` when the relay node does not
/// support `/v1/renew` (HTTP 404/405) or the circuit is no longer active.
pub async fn renew_relay_circuit(
    endpoint: &RelayControlEndpoint,
    circuit_id: u64,
    ttl_secs: Option<u32>,
) -> Result<Option<u32>, TransportError> {
    let body = serde_json::json!({
        "circuit_id": circuit_id,
        "ttl_secs": ttl_secs,
    })
    .to_string();
    let (status, resp_body) =
        send_pinned_https_request(endpoint, "POST", "/v1/renew", Some(&body)).await?;
    if status == 404 || status == 405 {
        return Ok(None);
    }
    if status != 200 {
        return Err(TransportError::Handshake(format!(
            "relay renew failed (HTTP {status}): {resp_body}"
        )));
    }
    let v: serde_json::Value = serde_json::from_str(&resp_body)
        .map_err(|e| TransportError::Handshake(format!("invalid renew response: {e}")))?;
    let renewed = v
        .get("renewed")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false);
    if !renewed {
        return Ok(None);
    }
    let expires = v
        .get("expires_in_secs")
        .and_then(serde_json::Value::as_u64)
        .and_then(|n| u32::try_from(n).ok())
        .unwrap_or_else(|| ttl_secs.unwrap_or(3600));
    Ok(Some(expires))
}

/// Completes the 1-RTT `UBRC` return-routability UDP address validation on `socket`.
///
/// The caller retains ownership of `socket` (unconnected) so it can immediately be
/// passed into [`QuicNode::resume_via_relay`] on the exact NAT-mapped port that was validated.
#[allow(clippy::too_many_lines)]
pub async fn validate_relay_path(
    socket: &UdpSocket,
    relay: SocketAddr,
    ticket: &Ticket,
    side: u8,
    overall_timeout: Duration,
    wait_for_peer: bool,
) -> Result<RelayPathStatus, TransportError> {
    let seq = std::sync::atomic::AtomicU64::new(1);
    validate_relay_path_from_seq(
        socket,
        relay,
        ticket,
        side,
        &seq,
        overall_timeout,
        wait_for_peer,
    )
    .await
}

/// Completes a 1-RTT `UBRC` return-routability bind using a caller-supplied monotonic sequence
/// counter so repeated rebinds on the same live circuit satisfy server-side replay protection.
#[allow(clippy::too_many_lines)]
pub(super) async fn validate_relay_path_from_seq(
    socket: &UdpSocket,
    relay: SocketAddr,
    ticket: &Ticket,
    side: u8,
    seq_counter: &std::sync::atomic::AtomicU64,
    overall_timeout: Duration,
    wait_for_peer: bool,
) -> Result<RelayPathStatus, TransportError> {
    if side > 1 {
        return Err(TransportError::Handshake("invalid relay side".into()));
    }
    let cloned = socket.try_clone()?;
    cloned.set_nonblocking(true)?;
    let sock = TokioUdpSocket::from_std(cloned)?;

    let deadline = TokioInstant::now() + overall_timeout;
    let mut client_nonce = [0_u8; TAG];
    SystemRandom::new()
        .fill(&mut client_nonce)
        .map_err(|_| TransportError::Handshake("system entropy unavailable".into()))?;

    let mut tx_buf = [0_u8; CONTROL_PACKET];
    let mut rx_buf = [0_u8; 2048];

    // Phase 1: BindRequest -> BindChallenge (proves relay holds our direction key).
    let bind_started = Instant::now();
    let challenge_token = loop {
        let now = TokioInstant::now();
        if now >= deadline {
            return Err(TransportError::Handshake(
                "relay UDP path validation timed out waiting for challenge".into(),
            ));
        }
        let req_seq = seq_counter.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let wire = ControlFrame {
            op: ControlOp::BindRequest,
            side,
            flags: 0,
            circuit: ticket.circuit(),
            seq: req_seq,
            token: client_nonce,
        }
        .encode(ticket, &mut tx_buf)
        .ok_or_else(|| TransportError::Handshake("failed to encode BindRequest".into()))?;
        let _ = sock.send_to(wire, relay).await;

        let wait_until = (now + PROBE_RETRY_INTERVAL).min(deadline);
        if let Some(frame) = recv_matching_control(
            &sock,
            relay,
            ticket,
            side,
            ControlOp::BindChallenge,
            wait_until,
            &mut rx_buf,
        )
        .await?
        {
            break frame.token;
        }
    };

    // Phase 2: BindConfirm -> BindAck (proves return-routability at our NAT address).
    let mut peer_bound = loop {
        let now = TokioInstant::now();
        if now >= deadline {
            return Err(TransportError::Handshake(
                "relay UDP path validation timed out waiting for bind ack".into(),
            ));
        }
        let conf_seq = seq_counter.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let wire = ControlFrame {
            op: ControlOp::BindConfirm,
            side,
            flags: 0,
            circuit: ticket.circuit(),
            seq: conf_seq,
            token: challenge_token,
        }
        .encode(ticket, &mut tx_buf)
        .ok_or_else(|| TransportError::Handshake("failed to encode BindConfirm".into()))?;
        let _ = sock.send_to(wire, relay).await;

        let wait_until = (now + PROBE_RETRY_INTERVAL).min(deadline);
        if let Some(frame) = recv_matching_control(
            &sock,
            relay,
            ticket,
            side,
            ControlOp::BindAck,
            wait_until,
            &mut rx_buf,
        )
        .await?
        {
            break frame.peer_bound();
        }
    };
    let bind_rtt = bind_started.elapsed();

    // Phase 3 (optional): Keepalive until paired peer also finishes return-routability bind.
    if wait_for_peer && !peer_bound {
        while !peer_bound {
            let now = TokioInstant::now();
            if now >= deadline {
                return Err(TransportError::Handshake(
                    "timed out waiting for peer to bind on relay".into(),
                ));
            }
            let ka_seq = seq_counter.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let wire = ControlFrame {
                op: ControlOp::Keepalive,
                side,
                flags: 0,
                circuit: ticket.circuit(),
                seq: ka_seq,
                token: [0; TAG],
            }
            .encode(ticket, &mut tx_buf)
            .ok_or_else(|| TransportError::Handshake("failed to encode Keepalive".into()))?;
            let _ = sock.send_to(wire, relay).await;

            let wait_until = (now + PROBE_RETRY_INTERVAL).min(deadline);
            while TokioInstant::now() < wait_until {
                let rem = wait_until.saturating_duration_since(TokioInstant::now());
                match timeout(rem, sock.recv_from(&mut rx_buf)).await {
                    Ok(Ok((n, from))) if from == relay => {
                        if let Some(frame) =
                            ControlPacket::parse(&rx_buf[..n]).and_then(|p| p.verify(ticket, side))
                        {
                            if frame.op == ControlOp::BindAck && frame.peer_bound() {
                                peer_bound = true;
                                break;
                            }
                        } else if n > 0 {
                            // A non-control packet from `relay` proves the peer is already bound
                            // and forwarding QUIC; proceed immediately so QUIC picks up the handshake.
                            peer_bound = true;
                            break;
                        }
                    }
                    Ok(Ok(_)) => {}
                    Ok(Err(e))
                        if matches!(
                            e.kind(),
                            std::io::ErrorKind::Interrupted
                                | std::io::ErrorKind::ConnectionReset
                                | std::io::ErrorKind::ConnectionRefused
                        ) => {}
                    Ok(Err(e)) => return Err(TransportError::Io(e)),
                    Err(_) => break,
                }
            }
        }
    }

    Ok(RelayPathStatus {
        peer_bound,
        bind_rtt,
    })
}

async fn recv_matching_control(
    sock: &TokioUdpSocket,
    relay: SocketAddr,
    ticket: &Ticket,
    side: u8,
    expected_op: ControlOp,
    wait_until: TokioInstant,
    rx_buf: &mut [u8],
) -> Result<Option<ControlFrame>, TransportError> {
    while TokioInstant::now() < wait_until {
        let rem = wait_until.saturating_duration_since(TokioInstant::now());
        match timeout(rem, sock.recv_from(rx_buf)).await {
            Ok(Ok((n, from))) if from == relay => {
                if let Some(frame) =
                    ControlPacket::parse(&rx_buf[..n]).and_then(|p| p.verify(ticket, side))
                    && frame.op == expected_op
                {
                    return Ok(Some(frame));
                }
            }
            Ok(Ok(_)) => {}
            Ok(Err(e))
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::Interrupted
                        | std::io::ErrorKind::ConnectionReset
                        | std::io::ErrorKind::ConnectionRefused
                ) => {}
            Ok(Err(e)) => return Err(TransportError::Io(e)),
            Err(_) => break,
        }
    }
    Ok(None)
}

impl QuicNode {
    /// Connects a 1-RTT `PersonalLink` (`Pair` or `Resume`) mTLS QUIC session directly from an
    /// already-obtained [`RelayLease`] (e.g. from [`rendezvous_pair_via_relay`] or SSE
    /// `IncomingRendezvous`), completing 1-RTT `UBRC` return-routability UDP validation.
    ///
    /// - When `mode == PersonalLink::Resume`, `expected` must already be pinned in this node's
    ///   [`TrustStore`].
    /// - When `mode == PersonalLink::Pair`, `expected` is pinned only in a per-session
    ///   [`TrustStore::pinned_only`] without requiring or mutating global node trust.
    pub async fn connect_via_relay_lease(
        &self,
        lease: &RelayLease,
        expected: PeerFingerprint,
        mode: PersonalLink,
        wait_for_peer_timeout: Duration,
    ) -> Result<(PeerSession, RelayConnectionInfo), TransportError> {
        if expected == self.fingerprint()
            || (mode == PersonalLink::Resume && !self.inner.trust.is_pinned(expected))
        {
            return Err(TransportError::Handshake(
                "relay requires a trusted peer".into(),
            ));
        }
        if !self.inner.config.accept_personal_links {
            return Err(TransportError::Handshake("personal links disabled".into()));
        }
        if lease.side > 1 {
            return Err(TransportError::Handshake("invalid relay side".into()));
        }
        let expected_side = u8::from(self.fingerprint().0 >= expected.0);
        if lease.side != expected_side {
            return Err(TransportError::Handshake(
                "relay lease side does not match peer fingerprint ordering".into(),
            ));
        }

        let bind_addr = match lease.udp_addr {
            SocketAddr::V4(_) => SocketAddr::from((Ipv4Addr::UNSPECIFIED, 0)),
            SocketAddr::V6(_) => SocketAddr::from((Ipv6Addr::UNSPECIFIED, 0)),
        };
        let socket = UdpSocket::bind(bind_addr)?;
        let ticket = Ticket::new(lease.circuit, &lease.secret);
        let control_seq = std::sync::atomic::AtomicU64::new(1);
        let status = validate_relay_path_from_seq(
            &socket,
            lease.udp_addr,
            &ticket,
            lease.side,
            &control_seq,
            wait_for_peer_timeout,
            true,
        )
        .await?;
        let next_control_seq = control_seq.load(std::sync::atomic::Ordering::Relaxed);
        let session = self
            .connect_via_relay_with_rebind(
                socket,
                lease.udp_addr,
                ticket,
                lease.side,
                next_control_seq,
                expected,
                mode,
            )
            .await?;
        session.set_relay_peer_observed_ip(lease.peer_observed_ip);
        Ok((
            session,
            RelayConnectionInfo {
                circuit: lease.circuit,
                side: lease.side,
                udp_addr: lease.udp_addr,
                expires_in_secs: lease.expires_in_secs,
                rendezvous_rtt: lease.rendezvous_rtt,
                bind_rtt: status.bind_rtt,
                peer_bound: status.peer_bound,
                peer_observed_ip: lease.peer_observed_ip,
            },
        ))
    }

    /// Connects a pinned 1-RTT `PersonalLink::Resume` mTLS QUIC session directly from an
    /// already-obtained [`RelayLease`] (e.g. received via SSE `IncomingRendezvous`), completing
    /// 1-RTT `UBRC` return-routability UDP validation without an extra HTTPS call.
    ///
    /// Preserves deterministic `side == 0` dial / `side == 1` accept role matching
    /// [`Self::resume_via_public_relay`].
    pub async fn resume_via_relay_lease(
        &self,
        lease: &RelayLease,
        peer_fp: PeerFingerprint,
        wait_timeout: Duration,
    ) -> Result<(PeerSession, RelayConnectionInfo), TransportError> {
        self.connect_via_relay_lease(lease, peer_fp, PersonalLink::Resume, wait_timeout)
            .await
    }

    /// Full production WAN relay connection:
    /// 1. Authenticates to the relay control plane over pinned TLS 1.3 (`POST /v1/rendezvous`);
    /// 2. Completes 1-RTT `UBRC` return-routability UDP path validation on a fresh local socket
    ///    and waits for the paired peer to bind;
    /// 3. Establishes a pinned 1-RTT `PersonalLink::Resume` mTLS QUIC session over that validated socket.
    pub async fn resume_via_public_relay(
        &self,
        endpoint: &RelayControlEndpoint,
        expected: PeerFingerprint,
        ttl_secs: Option<u32>,
        replace: bool,
        wait_for_peer_timeout: Duration,
    ) -> Result<(PeerSession, RelayConnectionInfo), TransportError> {
        if expected == self.fingerprint() || !self.inner.trust.is_pinned(expected) {
            return Err(TransportError::Handshake(
                "relay requires a trusted peer".into(),
            ));
        }
        let lease =
            rendezvous_via_relay(endpoint, self.fingerprint(), expected, ttl_secs, replace).await?;
        self.resume_via_relay_lease(&lease, expected, wait_for_peer_timeout)
            .await
    }
}

fn validate_header_control_addr(addr: &str) -> Result<(), TransportError> {
    if addr.is_empty() || addr.bytes().any(|b| b <= 0x20 || b == 0x7f) {
        return Err(TransportError::Handshake(
            "invalid relay control_addr (empty or contains whitespace/control characters)".into(),
        ));
    }
    Ok(())
}

fn validate_header_bearer_token(token: &str) -> Result<(), TransportError> {
    if token.is_empty() || token.bytes().any(|b| b <= 0x20 || b == 0x7f) {
        return Err(TransportError::Handshake(
            "invalid relay bearer token (empty or contains whitespace/control characters)".into(),
        ));
    }
    Ok(())
}

async fn connect_pinned_tls(
    endpoint: &RelayControlEndpoint,
    io_timeout: Duration,
) -> Result<(TlsStream<TcpStream>, Duration), TransportError> {
    validate_header_control_addr(&endpoint.control_addr)?;
    let expected_pin = parse_hex_32(&endpoint.tls_sha256_pin).ok_or_else(|| {
        TransportError::Handshake("invalid tls_sha256_pin (expected 64 hex chars)".into())
    })?;
    let host_part = extract_host_for_sni(&endpoint.control_addr);
    let server_name = ServerName::try_from(host_part.to_owned())
        .or_else(|_| ServerName::try_from("localhost".to_owned()))
        .map_err(|e| TransportError::Tls(format!("invalid TLS server name: {e}")))?;

    #[allow(deprecated)]
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let verifier = Arc::new(PinnedServerCertVerifier {
        expected_sha256: expected_pin,
        provider: Arc::clone(&provider),
    });
    let tls_cfg = RustlsClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|e| TransportError::Tls(e.to_string()))?
        .dangerous()
        .with_custom_certificate_verifier(verifier)
        .with_no_client_auth();

    let started = Instant::now();
    let deadline = TokioInstant::now() + io_timeout;

    let tcp = timeout(
        deadline.saturating_duration_since(TokioInstant::now()),
        TcpStream::connect(&endpoint.control_addr),
    )
    .await
    .map_err(|_| TransportError::Handshake("relay control TCP connect timed out".into()))?
    .map_err(|e| TransportError::Handshake(format!("relay control connect failed: {e}")))?;
    let _ = tcp.set_nodelay(true);

    let connector = TlsConnector::from(Arc::new(tls_cfg));
    let tls = timeout(
        deadline.saturating_duration_since(TokioInstant::now()),
        connector.connect(server_name, tcp),
    )
    .await
    .map_err(|_| TransportError::Handshake("relay control TLS handshake timed out".into()))?
    .map_err(|e| TransportError::Tls(format!("relay control TLS handshake failed: {e}")))?;

    Ok((tls, started.elapsed()))
}

async fn send_pinned_https_request(
    endpoint: &RelayControlEndpoint,
    method: &str,
    path: &str,
    json_body: Option<&str>,
) -> Result<(u16, String), TransportError> {
    validate_header_control_addr(&endpoint.control_addr)?;
    validate_header_bearer_token(&endpoint.bearer_token)?;
    let (mut tls, _) = connect_pinned_tls(endpoint, CONTROL_IO_TIMEOUT).await?;

    let payload = json_body.unwrap_or("");
    let req = format!(
        "{method} {path} HTTP/1.1\r\nHost: {}\r\nAuthorization: Bearer {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
        endpoint.control_addr,
        endpoint.bearer_token,
        payload.len()
    );
    timeout(CONTROL_IO_TIMEOUT, tls.write_all(req.as_bytes()))
        .await
        .map_err(|_| TransportError::Handshake("relay control write timed out".into()))??;
    timeout(CONTROL_IO_TIMEOUT, tls.flush())
        .await
        .map_err(|_| TransportError::Handshake("relay control flush timed out".into()))??;

    read_full_http_response(&mut tls, CONTROL_IO_TIMEOUT).await
}

async fn read_full_http_response(
    tls: &mut TlsStream<TcpStream>,
    io_timeout: Duration,
) -> Result<(u16, String), TransportError> {
    let deadline = TokioInstant::now() + io_timeout;
    let mut raw = Vec::with_capacity(1024);
    let mut buf = [0_u8; 2048];
    loop {
        let rem = deadline.saturating_duration_since(TokioInstant::now());
        let n = timeout(rem, tls.read(&mut buf))
            .await
            .map_err(|_| TransportError::Handshake("relay control read timed out".into()))??;
        if n == 0 {
            break;
        }
        if raw.len() + n > MAX_CONTROL_RESPONSE_BYTES {
            return Err(TransportError::Handshake(
                "relay control response exceeded size limit".into(),
            ));
        }
        raw.extend_from_slice(&buf[..n]);
    }

    let header_end = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or_else(|| TransportError::Handshake("malformed relay HTTP response".into()))?;
    let headers = std::str::from_utf8(&raw[..header_end])
        .map_err(|_| TransportError::Handshake("non-utf8 relay HTTP headers".into()))?;
    let status = parse_http_status(headers)?;
    let body = String::from_utf8_lossy(&raw[header_end + 4..]).into_owned();
    Ok((status, body))
}

fn parse_http_status(headers: &str) -> Result<u16, TransportError> {
    let status_line = headers
        .lines()
        .next()
        .ok_or_else(|| TransportError::Handshake("missing HTTP status line".into()))?;
    status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| TransportError::Handshake("invalid HTTP status code".into()))
}

fn headers_have_chunked_encoding(headers: &str) -> bool {
    headers.lines().skip(1).any(|line| {
        line.split_once(':').is_some_and(|(k, v)| {
            k.trim().eq_ignore_ascii_case("transfer-encoding")
                && v.to_ascii_lowercase().contains("chunked")
        })
    })
}

fn decode_secret_b64(secret_b64: &str) -> Result<[u8; 32], TransportError> {
    let secret_vec = BASE64
        .decode(secret_b64.trim())
        .map_err(|e| TransportError::Handshake(format!("invalid relay secret base64: {e}")))?;
    secret_vec
        .try_into()
        .map_err(|_| TransportError::Handshake("invalid relay secret length".into()))
}

async fn resolve_udp_addr(raw: &str, io_timeout: Duration) -> Result<SocketAddr, TransportError> {
    if let Ok(addr) = raw.parse::<SocketAddr>() {
        return Ok(addr);
    }
    timeout(io_timeout, tokio::net::lookup_host(raw))
        .await
        .map_err(|_| TransportError::Handshake("resolve relay udp_addr timed out".into()))?
        .map_err(|e| TransportError::Handshake(format!("resolve relay udp_addr failed: {e}")))?
        .next()
        .ok_or_else(|| TransportError::Handshake("relay udp_addr resolved to no address".into()))
}

#[allow(clippy::too_many_arguments)]
async fn parse_lease_fields(
    circuit_id: u64,
    generation: u32,
    side: u8,
    secret_b64: &str,
    udp_addr_raw: &str,
    expires_in_secs: u32,
    rendezvous_rtt: Duration,
    peer_observed_ip: Option<IpAddr>,
    io_timeout: Duration,
) -> Result<RelayLease, TransportError> {
    if side > 1 {
        return Err(TransportError::Handshake("invalid relay side".into()));
    }
    let secret = decode_secret_b64(secret_b64)?;
    let udp_addr = resolve_udp_addr(udp_addr_raw, io_timeout).await?;
    Ok(RelayLease {
        circuit: Circuit {
            id: circuit_id,
            generation,
        },
        side,
        secret,
        udp_addr,
        expires_in_secs,
        rendezvous_rtt,
        peer_observed_ip,
    })
}

#[allow(clippy::too_many_lines)]
async fn run_presence_loop(
    endpoint: RelayControlEndpoint,
    local_fp: PeerFingerprint,
    card: Option<RelayDiscoveryCard>,
    online_peers: Arc<StdMutex<Vec<RelayPresencePeer>>>,
    events_tx: mpsc::UnboundedSender<RelayPresenceEvent>,
    mut stop_rx: watch::Receiver<bool>,
) {
    let mut backoff = SSE_INITIAL_BACKOFF;
    let query = encode_relay_discovery_query(local_fp, card.as_ref());
    drop(card);

    loop {
        if *stop_rx.borrow() || events_tx.is_closed() {
            break;
        }

        let connect_outcome = tokio::select! {
            biased;
            changed = stop_rx.changed() => {
                if changed.is_err() || *stop_rx.borrow() {
                    break;
                }
                continue;
            }
            res = open_sse_stream(&endpoint, &query) => res,
        };

        let (mut reader, tls_rtt) = match connect_outcome {
            Ok(pair) => pair,
            Err(reason) => {
                if let Ok(mut guard) = online_peers.lock() {
                    guard.clear();
                }
                if *stop_rx.borrow()
                    || events_tx
                        .send(RelayPresenceEvent::Disconnected(reason))
                        .is_err()
                {
                    break;
                }
                if !sleep_or_stop(backoff, &mut stop_rx).await {
                    break;
                }
                backoff = (backoff * 2).min(SSE_MAX_BACKOFF);
                continue;
            }
        };

        backoff = SSE_INITIAL_BACKOFF;
        if events_tx
            .send(RelayPresenceEvent::Connected { tls_rtt })
            .is_err()
        {
            break;
        }

        let mut event_name: Option<String> = None;
        let mut data_lines: Vec<String> = Vec::new();
        let disconnect_reason: Option<String> = loop {
            if *stop_rx.borrow() || events_tx.is_closed() {
                break None;
            }
            match reader.next_line(SSE_IDLE_READ_TIMEOUT, &mut stop_rx).await {
                Ok(Some(line)) => {
                    if line.is_empty() {
                        if data_lines.is_empty() {
                            event_name = None;
                        } else {
                            let ev_type = event_name.take().unwrap_or_else(|| "message".to_owned());
                            let data = data_lines.join("\n");
                            data_lines.clear();
                            if let Some((ev, maybe_peers)) = parse_sse_event(&ev_type, &data).await
                            {
                                if let Some(peers_meta) = maybe_peers
                                    && let Ok(mut guard) = online_peers.lock()
                                {
                                    *guard = peers_meta;
                                }
                                if events_tx.send(ev).is_err() {
                                    break None;
                                }
                            }
                        }
                    } else if line.starts_with(':') {
                        // SSE keepalive comment (`: ping`).
                    } else if let Some(rest) = line.strip_prefix("event:") {
                        let val = rest.strip_prefix(' ').unwrap_or(rest);
                        event_name = Some(val.to_owned());
                    } else if let Some(rest) = line.strip_prefix("data:") {
                        let val = rest.strip_prefix(' ').unwrap_or(rest);
                        data_lines.push(val.to_owned());
                    }
                }
                Ok(None) => {
                    if *stop_rx.borrow() {
                        break None;
                    }
                    break Some("relay event stream closed by server".to_owned());
                }
                Err(err) => {
                    if *stop_rx.borrow() {
                        break None;
                    }
                    break Some(err);
                }
            }
        };

        let Some(reason) = disconnect_reason else {
            break;
        };
        if let Ok(mut guard) = online_peers.lock() {
            guard.clear();
        }
        if events_tx
            .send(RelayPresenceEvent::Disconnected(reason))
            .is_err()
        {
            break;
        }
        if !sleep_or_stop(backoff, &mut stop_rx).await {
            break;
        }
        backoff = (backoff * 2).min(SSE_MAX_BACKOFF);
    }
}

async fn sleep_or_stop(dur: Duration, stop_rx: &mut watch::Receiver<bool>) -> bool {
    tokio::select! {
        biased;
        changed = stop_rx.changed() => !(changed.is_err() || *stop_rx.borrow()),
        () = tokio::time::sleep(dur) => !*stop_rx.borrow(),
    }
}

async fn open_sse_stream(
    endpoint: &RelayControlEndpoint,
    events_query: &str,
) -> Result<(SseStreamReader, Duration), String> {
    validate_header_control_addr(&endpoint.control_addr).map_err(|e| e.to_string())?;
    validate_header_bearer_token(&endpoint.bearer_token).map_err(|e| e.to_string())?;
    let (mut tls, tls_rtt) = connect_pinned_tls(endpoint, CONTROL_IO_TIMEOUT)
        .await
        .map_err(|e| e.to_string())?;
    let req = format!(
        "GET /v1/events?{events_query} HTTP/1.1\r\n\
         Host: {}\r\n\
         Authorization: Bearer {}\r\n\
         Accept: text/event-stream\r\n\
         Cache-Control: no-cache\r\n\
         Connection: close\r\n\r\n",
        endpoint.control_addr, endpoint.bearer_token
    );
    timeout(CONTROL_IO_TIMEOUT, tls.write_all(req.as_bytes()))
        .await
        .map_err(|_| "relay SSE request write timed out".to_owned())?
        .map_err(|e| format!("relay SSE request write failed: {e}"))?;
    timeout(CONTROL_IO_TIMEOUT, tls.flush())
        .await
        .map_err(|_| "relay SSE request flush timed out".to_owned())?
        .map_err(|e| format!("relay SSE request flush failed: {e}"))?;

    let deadline = TokioInstant::now() + CONTROL_IO_TIMEOUT;
    let mut head_buf = Vec::with_capacity(512);
    let mut tmp = [0_u8; 1024];
    let header_end = loop {
        let rem = deadline.saturating_duration_since(TokioInstant::now());
        let n = timeout(rem, tls.read(&mut tmp))
            .await
            .map_err(|_| "relay SSE response header timed out".to_owned())?
            .map_err(|e| format!("relay SSE response read failed: {e}"))?;
        if n == 0 {
            return Err("relay closed connection before SSE headers".to_owned());
        }
        head_buf.extend_from_slice(&tmp[..n]);
        if let Some(pos) = head_buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos;
        }
        if head_buf.len() > MAX_HTTP_HEADER_BYTES {
            return Err("relay SSE response headers exceeded size limit".to_owned());
        }
    };

    let headers = std::str::from_utf8(&head_buf[..header_end])
        .map_err(|_| "non-utf8 relay SSE headers".to_owned())?;
    let status = parse_http_status(headers).map_err(|e| e.to_string())?;
    let leftover = head_buf[header_end + 4..].to_vec();
    if status != 200 {
        let detail = String::from_utf8_lossy(&leftover);
        let detail = detail.trim();
        return Err(if detail.is_empty() {
            format!("relay event stream rejected (HTTP {status})")
        } else {
            format!("relay event stream rejected (HTTP {status}): {detail}")
        });
    }
    let chunked = headers_have_chunked_encoding(headers);
    Ok((
        SseStreamReader {
            tls,
            raw_buf: leftover,
            decoded_buf: Vec::with_capacity(1024),
            chunked,
            chunk_remaining: 0,
            chunk_need_crlf: false,
            eof: false,
            scratch: [0_u8; 4096],
        },
        tls_rtt,
    ))
}

struct SseStreamReader {
    tls: TlsStream<TcpStream>,
    raw_buf: Vec<u8>,
    decoded_buf: Vec<u8>,
    chunked: bool,
    chunk_remaining: usize,
    chunk_need_crlf: bool,
    eof: bool,
    scratch: [u8; 4096],
}

impl SseStreamReader {
    async fn next_line(
        &mut self,
        idle_timeout: Duration,
        stop_rx: &mut watch::Receiver<bool>,
    ) -> Result<Option<String>, String> {
        loop {
            if let Some(pos) = self.decoded_buf.iter().position(|&b| b == b'\n') {
                let end = if pos > 0 && self.decoded_buf[pos - 1] == b'\r' {
                    pos - 1
                } else {
                    pos
                };
                let line = String::from_utf8_lossy(&self.decoded_buf[..end]).into_owned();
                self.decoded_buf.drain(..=pos);
                return Ok(Some(line));
            }
            if self.decoded_buf.len() > MAX_CONTROL_RESPONSE_BYTES {
                return Err("relay SSE line exceeded size limit".to_owned());
            }
            if self.eof {
                if !self.decoded_buf.is_empty() {
                    let mut end = self.decoded_buf.len();
                    if self.decoded_buf[end - 1] == b'\r' {
                        end -= 1;
                    }
                    let line = String::from_utf8_lossy(&self.decoded_buf[..end]).into_owned();
                    self.decoded_buf.clear();
                    return Ok(Some(line));
                }
                return Ok(None);
            }

            if self.chunked {
                if self.decode_chunks()? {
                    continue;
                }
            } else if !self.raw_buf.is_empty() {
                self.decoded_buf.append(&mut self.raw_buf);
                continue;
            }

            let read_res = tokio::select! {
                biased;
                changed = stop_rx.changed() => {
                    if changed.is_err() || *stop_rx.borrow() {
                        return Ok(None);
                    }
                    continue;
                }
                res = timeout(idle_timeout, self.tls.read(&mut self.scratch)) => res,
            };
            match read_res {
                Ok(Ok(0)) => {
                    self.eof = true;
                }
                Ok(Ok(n)) => {
                    if self.raw_buf.len() + n > MAX_CONTROL_RESPONSE_BYTES * 2 {
                        return Err("relay SSE buffer exceeded size limit".to_owned());
                    }
                    self.raw_buf.extend_from_slice(&self.scratch[..n]);
                }
                Ok(Err(e)) => return Err(format!("relay event stream read failed: {e}")),
                Err(_) => return Err("relay event stream idle timeout".to_owned()),
            }
        }
    }

    fn decode_chunks(&mut self) -> Result<bool, String> {
        let mut progressed = false;
        loop {
            if self.chunk_remaining > 0 {
                if self.raw_buf.is_empty() {
                    break;
                }
                let take = self.chunk_remaining.min(self.raw_buf.len());
                self.decoded_buf.extend_from_slice(&self.raw_buf[..take]);
                self.raw_buf.drain(..take);
                self.chunk_remaining -= take;
                if self.chunk_remaining == 0 {
                    self.chunk_need_crlf = true;
                }
                progressed = true;
            } else if self.chunk_need_crlf {
                if self.raw_buf.len() < 2 {
                    break;
                }
                if &self.raw_buf[..2] != b"\r\n" {
                    return Err("invalid chunked SSE framing".to_owned());
                }
                self.raw_buf.drain(..2);
                self.chunk_need_crlf = false;
                progressed = true;
            } else if let Some(crlf) = self.raw_buf.windows(2).position(|w| w == b"\r\n") {
                let size_line = std::str::from_utf8(&self.raw_buf[..crlf])
                    .map_err(|_| "non-utf8 chunk size in SSE stream".to_owned())?;
                let size_hex = size_line.split(';').next().unwrap_or(size_line).trim();
                let size = usize::from_str_radix(size_hex, 16)
                    .map_err(|_| "invalid chunk size in SSE stream".to_owned())?;
                self.raw_buf.drain(..crlf + 2);
                progressed = true;
                if size == 0 {
                    self.eof = true;
                    break;
                }
                self.chunk_remaining = size;
            } else {
                break;
            }
        }
        Ok(progressed)
    }
}

fn truncate_utf8_boundary(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

fn sanitize_discovery_field(raw: &str) -> String {
    let stripped: String = raw.chars().filter(|c| !c.is_control()).collect();
    let trimmed = stripped.trim();
    truncate_utf8_boundary(trimmed, MAX_RELAY_DISCOVERY_FIELD_BYTES).to_owned()
}

/// Encodes the `GET /v1/events?<query>` query string for `(local_fp, card)`, sanitizing and
/// UTF-8-bounding every metadata field (`<= 128` bytes, zero control characters) and omitting
/// identifying metadata when `card.discoverable == false`.
#[must_use]
pub fn encode_relay_discovery_query(
    local_fp: PeerFingerprint,
    card: Option<&RelayDiscoveryCard>,
) -> String {
    let fp_hex = local_fp.full_hex();
    let Some(card) = card else {
        return format!("fp={fp_hex}");
    };
    if !card.discoverable {
        return format!("fp={fp_hex}&disc=0");
    }
    let id = percent_encode(&sanitize_discovery_field(&card.device_id));
    let name = percent_encode(&sanitize_discovery_field(&card.name));
    let plat = percent_encode(&sanitize_discovery_field(&card.platform));
    let ver = percent_encode(&sanitize_discovery_field(&card.app_version));
    let tea = if card.supports_tables { "1" } else { "0" };
    format!(
        "fp={fp_hex}&disc=1&id={id}&name={name}&plat={plat}&proto={}&ver={ver}&tea={tea}",
        card.protocol_version
    )
}

/// Decodes and validates a `GET /v1/events?<query>` query string into an optional sanitized
/// [`RelayDiscoveryCard`]. Never echoes input or credentials in error strings.
#[allow(clippy::too_many_lines)]
pub fn decode_relay_discovery_query(query: &str) -> Result<Option<RelayDiscoveryCard>, String> {
    let mut fp_ok = false;
    let mut disc: Option<bool> = None;
    let mut id: Option<String> = None;
    let mut name: Option<String> = None;
    let mut platform: Option<String> = None;
    let mut proto: Option<u16> = None;
    let mut app_ver: Option<String> = None;
    let mut supports_tables: Option<bool> = None;

    for pair in query.split('&') {
        if pair.is_empty() {
            continue;
        }
        let Some((k, v)) = pair.split_once('=') else {
            return Err("malformed discovery query parameter".to_owned());
        };
        if v.len() > MAX_RAW_DISCOVERY_QUERY_VAL_BYTES {
            return Err("discovery query parameter exceeds size bound".to_owned());
        }
        match k {
            "fp" => {
                if fp_ok {
                    return Err("duplicate fp query parameter".to_owned());
                }
                if v.len() != 64 || parse_hex_32(v).is_none() {
                    return Err("invalid fp query parameter (expected 64 hex chars)".to_owned());
                }
                fp_ok = true;
            }
            "disc" => {
                if disc.is_some() {
                    return Err("duplicate disc query parameter".to_owned());
                }
                disc = Some(match v {
                    "1" => true,
                    "0" => false,
                    _ => return Err("invalid disc query parameter (expected 0 or 1)".to_owned()),
                });
            }
            "id" => {
                if id.is_some() {
                    return Err("duplicate id query parameter".to_owned());
                }
                id = Some(sanitize_discovery_field(&percent_decode(v)?));
            }
            "name" => {
                if name.is_some() {
                    return Err("duplicate name query parameter".to_owned());
                }
                name = Some(sanitize_discovery_field(&percent_decode(v)?));
            }
            "plat" => {
                if platform.is_some() {
                    return Err("duplicate plat query parameter".to_owned());
                }
                platform = Some(sanitize_discovery_field(&percent_decode(v)?));
            }
            "proto" => {
                if proto.is_some() {
                    return Err("duplicate proto query parameter".to_owned());
                }
                proto = Some(
                    v.parse::<u16>()
                        .map_err(|_| "invalid proto query parameter".to_owned())?,
                );
            }
            "ver" => {
                if app_ver.is_some() {
                    return Err("duplicate ver query parameter".to_owned());
                }
                app_ver = Some(sanitize_discovery_field(&percent_decode(v)?));
            }
            "tea" => {
                if supports_tables.is_some() {
                    return Err("duplicate tea query parameter".to_owned());
                }
                supports_tables = Some(match v {
                    "1" => true,
                    "0" => false,
                    _ => return Err("invalid tea query parameter (expected 0 or 1)".to_owned()),
                });
            }
            "" => return Err("empty discovery query parameter key".to_owned()),
            _ => {
                let _ = percent_decode(v)?;
            }
        }
    }

    if !fp_ok {
        return Err("missing fp query parameter".to_owned());
    }
    if disc != Some(true) {
        return Ok(None);
    }
    Ok(Some(RelayDiscoveryCard {
        device_id: id.unwrap_or_default(),
        name: name.unwrap_or_default(),
        platform: platform.unwrap_or_default(),
        protocol_version: proto.unwrap_or(0),
        app_version: app_ver.unwrap_or_default(),
        supports_tables: supports_tables.unwrap_or(false),
        discoverable: true,
    }))
}

/// Parses an SSE `event: presence` JSON payload (`{"online": [...], "peers": [...]}`),
/// bounding and sanitizing every discovery card field while preserving backward compatibility
/// with legacy `"online"`-only payloads.
#[must_use]
pub fn parse_relay_presence_payload(data: &str) -> Option<(Vec<String>, Vec<RelayPresencePeer>)> {
    let payload: PresenceApiPayload = serde_json::from_str(data).ok()?;
    let mut cards_by_fp: HashMap<String, Option<RelayDiscoveryCard>> =
        HashMap::with_capacity(payload.peers.len());
    for peer in payload.peers {
        if parse_hex_32(&peer.fp).is_none() {
            continue;
        }
        let fp_norm = peer.fp.trim().to_ascii_lowercase();
        let card = if peer.discoverable {
            Some(RelayDiscoveryCard {
                device_id: sanitize_discovery_field(&peer.id),
                name: sanitize_discovery_field(&peer.name),
                platform: sanitize_discovery_field(&peer.platform),
                protocol_version: peer.proto,
                app_version: sanitize_discovery_field(&peer.app_ver),
                supports_tables: peer.supports_tables,
                discoverable: true,
            })
        } else {
            None
        };
        cards_by_fp.insert(fp_norm, card);
    }

    let mut peers_meta = Vec::with_capacity(payload.online.len());
    for raw_fp in &payload.online {
        if parse_hex_32(raw_fp).is_none() {
            continue;
        }
        let fp_norm = raw_fp.trim().to_ascii_lowercase();
        let card = cards_by_fp.remove(&fp_norm).flatten();
        peers_meta.push(RelayPresencePeer {
            fingerprint: fp_norm,
            card,
        });
    }

    Some((payload.online, peers_meta))
}

async fn parse_sse_event(
    event_type: &str,
    data: &str,
) -> Option<(RelayPresenceEvent, Option<Vec<RelayPresencePeer>>)> {
    match event_type {
        "presence" => {
            let (online, peers_meta) = parse_relay_presence_payload(data)?;
            Some((RelayPresenceEvent::OnlinePeers(online), Some(peers_meta)))
        }
        "incoming_rendezvous" => {
            let payload: IncomingRendezvousApiPayload = serde_json::from_str(data).ok()?;
            let lease = parse_lease_fields(
                payload.circuit_id,
                payload.generation,
                payload.side,
                &payload.secret_b64,
                &payload.udp_addr,
                payload.expires_in_secs,
                Duration::ZERO,
                payload.peer_observed_ip,
                CONTROL_IO_TIMEOUT,
            )
            .await
            .ok()?;
            Some((
                RelayPresenceEvent::IncomingRendezvous {
                    peer_fp: payload.peer_fp,
                    purpose: payload.purpose,
                    lease,
                },
                None,
            ))
        }
        _ => None,
    }
}

fn validate_control_addr(addr: &str) -> Result<(), String> {
    if addr.is_empty()
        || addr
            .bytes()
            .any(|b| b <= 0x20 || b == 0x7f || matches!(b, b'@' | b'/' | b'?' | b'#'))
    {
        return Err("invalid relay control_addr".to_owned());
    }
    if let Some(rest) = addr.strip_prefix('[') {
        let Some((host, port_part)) = rest.split_once("]:") else {
            return Err("invalid IPv6 control_addr (expected [host]:port)".to_owned());
        };
        if host.is_empty() || host.parse::<Ipv6Addr>().is_err() {
            return Err("invalid IPv6 host in control_addr".to_owned());
        }
        let port: u16 = port_part
            .parse()
            .map_err(|_| "invalid port in control_addr".to_owned())?;
        if port == 0 {
            return Err("control_addr port must be >= 1".to_owned());
        }
        return Ok(());
    }
    let Some((host, port_part)) = addr.rsplit_once(':') else {
        return Err("missing port in control_addr (expected host:port)".to_owned());
    };
    if host.is_empty() || host.contains(':') {
        return Err("invalid host in control_addr".to_owned());
    }
    let port: u16 = port_part
        .parse()
        .map_err(|_| "invalid port in control_addr".to_owned())?;
    if port == 0 {
        return Err("control_addr port must be >= 1".to_owned());
    }
    Ok(())
}

fn percent_encode(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for b in input.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(char::from(b));
        } else {
            let _ = write!(out, "%{b:02X}");
        }
    }
    out
}

fn percent_decode(input: &str) -> Result<String, String> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            if i + 2 >= bytes.len() {
                return Err("truncated percent-escape in URI".to_owned());
            }
            let hi = hex_nibble(bytes[i + 1])
                .ok_or_else(|| "invalid percent-escape hex digit in URI".to_owned())?;
            let lo = hex_nibble(bytes[i + 2])
                .ok_or_else(|| "invalid percent-escape hex digit in URI".to_owned())?;
            out.push((hi << 4) | lo);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).map_err(|_| "invalid UTF-8 in percent-decoded URI parameter".to_owned())
}

fn extract_host_for_sni(addr: &str) -> &str {
    if let Some(rest) = addr.strip_prefix('[')
        && let Some((host, _)) = rest.split_once(']')
    {
        return host;
    }
    addr.rsplit_once(':').map_or(addr, |(host, _)| host)
}

#[derive(Debug)]
struct PinnedServerCertVerifier {
    expected_sha256: [u8; 32],
    provider: Arc<CryptoProvider>,
}

impl ServerCertVerifier for PinnedServerCertVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, RustlsError> {
        let actual = digest(&SHA256, end_entity.as_ref());
        #[allow(deprecated)]
        let matched =
            ring::constant_time::verify_slices_are_equal(actual.as_ref(), &self.expected_sha256)
                .is_ok();
        if matched {
            Ok(ServerCertVerified::assertion())
        } else {
            Err(RustlsError::InvalidCertificate(
                CertificateError::BadSignature,
            ))
        }
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, RustlsError> {
        verify_tls12_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, RustlsError> {
        verify_tls13_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.provider
            .signature_verification_algorithms
            .supported_schemes()
    }
}

fn parse_hex_32(hex: &str) -> Option<[u8; 32]> {
    let s = hex.trim();
    if s.len() != 64 {
        return None;
    }
    let bytes = s.as_bytes();
    let mut out = [0u8; 32];
    for (i, slot) in out.iter_mut().enumerate() {
        let hi = hex_nibble(bytes[2 * i])?;
        let lo = hex_nibble(bytes[2 * i + 1])?;
        *slot = (hi << 4) | lo;
    }
    Some(out)
}

#[inline]
const fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ConnectionPath;

    #[test]
    fn relay_profile_uri_parse_roundtrip_and_endpoint() {
        let pin = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
        let uri = RelayProfileUri {
            control_addr: "168.107.59.157:44781".to_owned(),
            tls_sha256_pin: pin.to_owned(),
            bearer_token: "tok_abc-123+xyz/==".to_owned(),
            name: Some("东京自建节点 01".to_owned()),
        };

        let encoded = uri.to_uri();
        assert!(encoded.starts_with("unbezel-relay://168.107.59.157:44781?pin="));
        assert!(encoded.contains("&name="));

        let decoded = RelayProfileUri::parse(&encoded).expect("roundtrip parse");
        assert_eq!(decoded, uri);

        let ep = decoded.to_endpoint();
        assert_eq!(ep.control_addr, "168.107.59.157:44781");
        assert_eq!(ep.tls_sha256_pin, pin);
        assert_eq!(ep.bearer_token, "tok_abc-123+xyz/==");

        // Debug must never leak bearer_token.
        let dbg = format!("{decoded:?}");
        assert!(
            !dbg.contains("tok_abc-123"),
            "Debug leaked bearer_token: {dbg}"
        );
        let ep_dbg = format!("{ep:?}");
        assert!(
            !ep_dbg.contains("tok_abc-123"),
            "Endpoint Debug leaked bearer_token: {ep_dbg}"
        );
    }

    #[test]
    fn relay_profile_uri_supports_ipv6_hostname_and_optional_name() {
        let pin_upper = "AABBCCDDEEFF00112233445566778899AABBCCDDEEFF00112233445566778899";
        let ipv6_raw =
            format!("unbezel-relay://[2001:db8::1]:44781?pin={pin_upper}&token=my-secret-token");
        let parsed = RelayProfileUri::parse(&ipv6_raw).expect("ipv6 parse");
        assert_eq!(parsed.control_addr, "[2001:db8::1]:44781");
        assert_eq!(parsed.tls_sha256_pin, pin_upper.to_ascii_lowercase());
        assert_eq!(parsed.bearer_token, "my-secret-token");
        assert_eq!(parsed.name, None);

        let host_raw = format!(
            "  UNBEZEL-RELAY://relay.example.com:44781/?pin={pin_upper}&token=tok123&name=Home%20Relay  "
        );
        let parsed_host = RelayProfileUri::parse(&host_raw).expect("hostname parse");
        assert_eq!(parsed_host.control_addr, "relay.example.com:44781");
        assert_eq!(parsed_host.name.as_deref(), Some("Home Relay"));
    }

    #[test]
    fn relay_profile_uri_validation_rejects_malformed_inputs() {
        let pin = "a".repeat(64);
        let cases = [
            // Wrong scheme
            format!("https://1.2.3.4:44781?pin={pin}&token=secret"),
            // Missing query
            "unbezel-relay://1.2.3.4:44781".to_owned(),
            // Missing port / zero port / raw IPv6 without brackets
            format!("unbezel-relay://1.2.3.4?pin={pin}&token=secret"),
            format!("unbezel-relay://1.2.3.4:0?pin={pin}&token=secret"),
            format!("unbezel-relay://2001:db8::1:44781?pin={pin}&token=secret"),
            format!("unbezel-relay://user@1.2.3.4:44781?pin={pin}&token=secret"),
            // Invalid pin length or non-hex
            "unbezel-relay://1.2.3.4:44781?pin=abcd&token=secret".to_owned(),
            format!(
                "unbezel-relay://1.2.3.4:44781?pin={}z&token=secret",
                "a".repeat(63)
            ),
            // Missing pin or missing/empty token
            "unbezel-relay://1.2.3.4:44781?token=secret".to_owned(),
            format!("unbezel-relay://1.2.3.4:44781?pin={pin}"),
            format!("unbezel-relay://1.2.3.4:44781?pin={pin}&token="),
            // Duplicate params
            format!("unbezel-relay://1.2.3.4:44781?pin={pin}&pin={pin}&token=secret"),
            format!("unbezel-relay://1.2.3.4:44781?pin={pin}&token=a&token=b"),
            // Invalid percent escape & CRLF injection & fragment
            format!("unbezel-relay://1.2.3.4:44781?pin={pin}&token=abc%ZZ"),
            format!("unbezel-relay://1.2.3.4:44781?pin={pin}&token=abc%0D%0AX-Evil:1"),
            format!("unbezel-relay://1.2.3.4:44781?pin={pin}&token=secret#frag"),
        ];
        for bad in cases {
            let err = RelayProfileUri::parse(&bad)
                .expect_err(&format!("expected URI to be rejected: {bad}"));
            assert!(!err.contains("secret"), "parse error leaked token: {err}");
        }
    }

    #[test]
    fn connection_path_labels_and_serde_tags() {
        assert!(!ConnectionPath::DirectLan.is_relay());
        assert_eq!(ConnectionPath::DirectLan.label_zh(), "局域网直连");
        assert!(!ConnectionPath::DirectWan.is_relay());
        assert!(ConnectionPath::DirectWan.is_p2p_wan());
        assert!(ConnectionPath::DirectWan.is_wan());
        assert_eq!(ConnectionPath::DirectWan.label_zh(), "P2P 直连");

        let relay = ConnectionPath::Relay {
            udp_addr: "168.107.59.157:44780".parse().unwrap(),
            circuit_id: 42,
        };
        assert!(relay.is_relay());
        assert_eq!(relay.label_zh(), "中继转发");

        let lan_json = serde_json::to_string(&ConnectionPath::DirectLan).unwrap();
        assert_eq!(lan_json, r#"{"kind":"direct_lan"}"#);
        let wan_json = serde_json::to_string(&ConnectionPath::DirectWan).unwrap();
        assert_eq!(wan_json, r#"{"kind":"direct_wan"}"#);
        let relay_json = serde_json::to_string(&relay).unwrap();
        assert_eq!(
            relay_json,
            r#"{"kind":"relay","udp_addr":"168.107.59.157:44780","circuit_id":42}"#
        );
        let roundtrip: ConnectionPath = serde_json::from_str(&relay_json).unwrap();
        assert_eq!(roundtrip, relay);
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn http_header_injection_and_control_bytes_are_rejected_without_leaking_token() {
        use rustls::{
            ServerConfig as RustlsServerConfig,
            pki_types::{PrivateKeyDer, pem::PemObject},
        };
        use tokio::net::TcpListener;
        use tokio_rustls::TlsAcceptor;

        // Spin up a minimal pinned TLS 1.3 loopback listener that records whether ANY HTTP bytes arrive.
        let certified = rcgen::generate_simple_self_signed(vec![
            "127.0.0.1".to_owned(),
            "localhost".to_owned(),
        ])
        .unwrap();
        let cert_der = certified.cert.der().clone();
        let key_pem = certified.key_pair.serialize_pem();
        let key_der = PrivateKeyDer::from_pem_slice(key_pem.as_bytes()).unwrap();
        let pin_bytes = digest(&SHA256, cert_der.as_ref());
        let mut pin_hex = String::with_capacity(64);
        for b in pin_bytes.as_ref() {
            let _ = write!(pin_hex, "{b:02x}");
        }

        #[allow(deprecated)]
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let server_cfg = RustlsServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(vec![cert_der], key_der)
            .unwrap();
        let acceptor = TlsAcceptor::from(Arc::new(server_cfg));
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let addr = listener.local_addr().unwrap();

        let bytes_received = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let bytes_bg = Arc::clone(&bytes_received);
        let server_task = tokio::spawn(async move {
            while let Ok((tcp, _)) = listener.accept().await {
                let acc = acceptor.clone();
                let counter = Arc::clone(&bytes_bg);
                tokio::spawn(async move {
                    if let Ok(mut tls) = acc.accept(tcp).await {
                        let mut buf = [0_u8; 256];
                        if let Ok(n) = tls.read(&mut buf).await {
                            counter.fetch_add(n, std::sync::atomic::Ordering::Relaxed);
                        }
                    }
                });
            }
        });

        let injected_secret = "secret-tok-123\r\nX-Injected: evil";
        let fp_a = PeerFingerprint([0x11; 32]);
        let fp_b = PeerFingerprint([0x22; 32]);

        // 1. CRLF in bearer_token rejected before sending HTTP headers on rendezvous, SSE, and probe.
        let ep_bad_tok = RelayControlEndpoint {
            control_addr: addr.to_string(),
            bearer_token: injected_secret.to_owned(),
            tls_sha256_pin: pin_hex.clone(),
        };
        let rdv_err = rendezvous_via_relay(&ep_bad_tok, fp_a, fp_b, Some(60), false)
            .await
            .expect_err("CRLF token must fail rendezvous")
            .to_string();
        assert!(
            !rdv_err.contains("secret-tok-123"),
            "error leaked token: {rdv_err}"
        );

        let (sse_handle, mut sse_rx) = RelayPresenceClient::spawn(ep_bad_tok.clone(), fp_a);
        let ev = timeout(Duration::from_secs(3), sse_rx.recv())
            .await
            .unwrap()
            .unwrap();
        sse_handle.stop();
        match ev {
            RelayPresenceEvent::Disconnected(msg) => {
                assert!(
                    !msg.contains("secret-tok-123"),
                    "SSE error leaked token: {msg}"
                );
            }
            other => panic!("expected Disconnected on CRLF token, got {other:?}"),
        }

        // Probe preserves `tls_ok = true`, sets `auth_ok = false`, and NEVER transmits the CRLF header.
        let probe_crlf = probe_relay_endpoint(&ep_bad_tok, Duration::from_secs(5)).await;
        assert!(probe_crlf.tls_ok, "{probe_crlf:?}");
        assert!(probe_crlf.tls_rtt_ms.is_some());
        assert!(!probe_crlf.auth_ok);
        assert!(!probe_crlf.udp_ok);
        let probe_err = probe_crlf.error.as_deref().unwrap_or("");
        assert!(!probe_err.is_empty());
        assert!(
            !probe_err.contains("secret-tok-123"),
            "probe error leaked token: {probe_err}"
        );

        // Probe with empty bearer_token also preserves `tls_ok = true` and `auth_ok = false`.
        let ep_empty_tok = RelayControlEndpoint {
            control_addr: addr.to_string(),
            bearer_token: String::new(),
            tls_sha256_pin: pin_hex.clone(),
        };
        let probe_empty = probe_relay_endpoint(&ep_empty_tok, Duration::from_secs(5)).await;
        assert!(probe_empty.tls_ok, "{probe_empty:?}");
        assert!(!probe_empty.auth_ok);
        assert!(!probe_empty.udp_ok);
        assert!(probe_empty.error.is_some());

        // 2. CRLF / control bytes in control_addr rejected before TCP/TLS connect.
        let ep_bad_addr = RelayControlEndpoint {
            control_addr: format!("{addr}\r\nX-Injected: evil"),
            bearer_token: "valid-token-0123456789".to_owned(),
            tls_sha256_pin: pin_hex,
        };
        assert!(
            rendezvous_via_relay(&ep_bad_addr, fp_a, fp_b, Some(60), false)
                .await
                .is_err()
        );
        let probe_bad_addr = probe_relay_endpoint(&ep_bad_addr, Duration::from_secs(5)).await;
        assert!(!probe_bad_addr.tls_ok);
        assert!(!probe_bad_addr.auth_ok);
        assert!(!probe_bad_addr.udp_ok);
        assert!(probe_bad_addr.error.is_some());

        // Give server tasks a moment to observe EOF and confirm ZERO HTTP bytes were sent.
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(
            bytes_received.load(std::sync::atomic::Ordering::Relaxed),
            0,
            "injected HTTP headers must never hit the wire"
        );
        server_task.abort();
    }
}
