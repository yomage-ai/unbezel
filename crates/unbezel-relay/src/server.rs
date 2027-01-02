//! Production multi-core Unbezel relay server (`unbezel-relay node`).
//!
//! Architecture:
//! - Data plane: `N` Share-Nothing OS worker threads (`DynamicWorker`), each owning
//!   its UDP socket (`udp_base_port + shard`), RX/TX buffers, `DynamicRouter`, and
//!   per-account budgets with zero cross-core locks on the hot path.
//! - Control plane: bounded TLS 1.3 (`tokio-rustls`) HTTP/1.1 JSON & SSE server isolated on
//!   Tokio, providing:
//!     * Multi-tenant account-scoped device presence & signaling (`GET /v1/events?fp=<64hex>`)
//!     * Multi-tenant account-scoped device rendezvous (`POST /v1/rendezvous`, `POST /v1/revoke`)
//!     * End-to-end TLS + auth + UDP path probe (`POST /v1/probe`)
//!     * Admin provisioning & instant revocation (`POST /v1/grants`, `DELETE /v1/grants/{id}`,
//!       `DELETE /v1/accounts/{id}`, `GET /v1/stats`)
//!     * Observability (`GET /healthz`, optional loopback `GET /metrics` in Prometheus format)
//! - Never logs bearer tokens, ticket secrets, or peer fingerprints.

use std::{
    collections::HashMap,
    fmt,
    fmt::Write as _,
    fs, io,
    net::{IpAddr, SocketAddr},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use ring::{
    digest::{SHA256, digest},
    rand::{SecureRandom, SystemRandom},
};
use rustls::{
    ServerConfig as RustlsServerConfig,
    pki_types::{CertificateDer, PrivateKeyDer, pem::PemObject},
};
use serde::{Deserialize, Serialize};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    net::TcpListener,
    sync::{Semaphore, mpsc, oneshot, watch},
    task::JoinHandle,
    time::{Instant as TokioInstant, MissedTickBehavior, interval_at, timeout},
};
use tokio_rustls::TlsAcceptor;

use crate::{
    AccountQuota, DynamicConfig, DynamicGrant, DynamicPeer, DynamicStats, DynamicWorker,
    WorkerHandle,
};

const MAX_HTTP_HEADER_BYTES: usize = 8 * 1024;
const MAX_HTTP_BODY_BYTES: usize = 64 * 1024;
const HTTP_IO_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_CONTROL_CONNS: usize = 1024;
const MAX_SSE_CONNS: usize = 512;
const SSE_PING_INTERVAL: Duration = Duration::from_secs(25);
const SSE_CHANNEL_CAPACITY: usize = 64;
const PROBE_TTL_SECS: u32 = 15;
const RENDEZVOUS_WINDOW: Duration = Duration::from_secs(60);
const RENDEZVOUS_MAX_PER_WINDOW: u32 = 60;
const PAIR_RENDEZVOUS_MAX_PER_WINDOW: u32 = 12;
const MAX_DISCOVERY_FIELD_BYTES: usize = 128;
const MAX_RAW_DISCOVERY_PARAM_BYTES: usize = 2048;

/// TLS certificate source for the control/signaling HTTPS listener.
#[derive(Debug, Clone)]
pub enum TlsMode {
    /// Load operator-managed PEM certificate chain and private key (e.g., Let's Encrypt).
    PemFiles {
        cert_path: PathBuf,
        key_path: PathBuf,
    },
    /// Generate and persist an ECDSA P-256 certificate in `dir` for pinned-fingerprint deployments.
    SelfSignedDir { dir: PathBuf, sans: Vec<String> },
    /// Ephemeral in-memory ECDSA P-256 certificate (for automated tests).
    SelfSignedEphemeral { sans: Vec<String> },
}

/// Complete configuration for starting a production [`RelayServer`].
#[derive(Clone)]
pub struct ServerConfig {
    pub udp_listen: SocketAddr,
    pub public_host: Option<String>,
    pub control_listen: SocketAddr,
    pub metrics_listen: Option<SocketAddr>,
    pub workers: usize,
    pub dynamic: DynamicConfig,
    pub default_ttl_secs: u32,
    pub admin_token: Option<String>,
    pub account_tokens: Vec<(u64, String)>,
    pub tls: TlsMode,
}

impl fmt::Debug for ServerConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ServerConfig")
            .field("udp_listen", &self.udp_listen)
            .field("public_host", &self.public_host)
            .field("control_listen", &self.control_listen)
            .field("metrics_listen", &self.metrics_listen)
            .field("workers", &self.workers)
            .field("dynamic", &self.dynamic)
            .field("default_ttl_secs", &self.default_ttl_secs)
            .field("has_admin_token", &self.admin_token.is_some())
            .field("account_token_count", &self.account_tokens.len())
            .finish_non_exhaustive()
    }
}

/// Loaded multi-tenant account and admin token credentials (from a `0600` file, never CLI flags).
#[derive(Default)]
pub struct TokenFile {
    pub admin_token: Option<String>,
    pub account_tokens: Vec<(u64, String)>,
}

impl fmt::Debug for TokenFile {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TokenFile")
            .field("has_admin_token", &self.admin_token.is_some())
            .field("account_count", &self.account_tokens.len())
            .finish()
    }
}

/// Parses a token file's UTF-8 contents with one credential per non-empty, non-`#` line:
/// - `admin:<secret>` (optional operator provisioning/revocation credential)
/// - `<account_id>:<secret>` (multi-tenant account rendezvous credential, `account_id >= 1`)
pub fn parse_token_file_str(raw: &str) -> io::Result<TokenFile> {
    let mut parsed = TokenFile::default();
    for (line_no, line) in raw.lines().enumerate() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let Some((lhs, rhs)) = trimmed.split_once(':') else {
            return Err(io::Error::other(format!(
                "invalid token file syntax at line {}",
                line_no + 1
            )));
        };
        let key = lhs.trim();
        let secret = rhs.trim();
        if secret.len() < 16 {
            return Err(io::Error::other(format!(
                "token at line {} must be at least 16 characters",
                line_no + 1
            )));
        }
        if key.eq_ignore_ascii_case("admin") {
            if parsed.admin_token.is_some() {
                return Err(io::Error::other("duplicate admin token entry"));
            }
            parsed.admin_token = Some(secret.to_owned());
        } else {
            let account_id: u64 = key.parse().map_err(|_| {
                io::Error::other(format!("invalid account id at line {}", line_no + 1))
            })?;
            if account_id == 0 {
                return Err(io::Error::other("account id must be >= 1"));
            }
            if parsed
                .account_tokens
                .iter()
                .any(|(id, _)| *id == account_id)
            {
                return Err(io::Error::other(format!(
                    "duplicate account id {account_id} in token file"
                )));
            }
            parsed.account_tokens.push((account_id, secret.to_owned()));
        }
    }
    if parsed.admin_token.is_none() && parsed.account_tokens.is_empty() {
        return Err(io::Error::other("token file contains no credentials"));
    }
    Ok(parsed)
}

/// Loads and parses a token file from disk via [`parse_token_file_str`].
pub fn load_token_file(path: &Path) -> io::Result<TokenFile> {
    let raw = fs::read_to_string(path)?;
    parse_token_file_str(&raw)
}

/// Maximum age during which two simultaneous `replace = false` dials from opposite sides may
/// coalesce onto the same freshly allocated circuit before a new generation is allocated.
const RENDEZVOUS_COALESCE_WINDOW: Duration = Duration::from_secs(15);

#[derive(Clone)]
struct ActivePair {
    circuit_id: u64,
    generation: u32,
    shard: usize,
    secrets: [[u8; 32]; 2],
    ttl_secs: u32,
    created_at: Instant,
    expires_at: Instant,
    served_sides: [bool; 2],
}

#[derive(Clone, Copy)]
struct RateWindow {
    window_start: Instant,
    count: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum CircuitPurpose {
    Control,
    Media,
    Pair,
}

impl CircuitPurpose {
    fn parse(raw: Option<&str>) -> Option<Self> {
        match raw {
            None | Some("control") => Some(Self::Control),
            Some("media") => Some(Self::Media),
            Some("pair") => Some(Self::Pair),
            Some(_) => None,
        }
    }

    const fn as_str(self) -> &'static str {
        match self {
            Self::Control => "control",
            Self::Media => "media",
            Self::Pair => "pair",
        }
    }
}

/// Sanitized optional same-account discovery card attached to an active SSE presence session.
/// Never implements revealing `Debug` or logging so device names and IDs never hit server logs.
#[derive(Clone, PartialEq, Eq)]
struct PresencePeerMeta {
    discoverable: bool,
    id: String,
    name: String,
    platform: String,
    proto: u16,
    app_ver: String,
    supports_tables: bool,
}

struct PresenceEntry {
    conn_id: u64,
    observed_ip: Option<IpAddr>,
    meta: Option<PresencePeerMeta>,
    tx: mpsc::Sender<String>,
}

const fn normalize_observed_ip(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V4(v4) => IpAddr::V4(v4),
        IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
            Some(v4) => IpAddr::V4(v4),
            None => IpAddr::V6(v6),
        },
    }
}

type PairKey = (u64, [u8; 32], [u8; 32], CircuitPurpose);

struct ControlState {
    started: Instant,
    public_host: String,
    default_ttl_secs: u32,
    admin_token: Option<Vec<u8>>,
    account_tokens: Vec<(u64, Vec<u8>)>,
    workers: Vec<WorkerHandle>,
    next_circuit_id: AtomicU64,
    next_conn_id: AtomicU64,
    pairs: Mutex<HashMap<PairKey, ActivePair>>,
    circuit_owners: Mutex<HashMap<u64, (u64, usize)>>,
    rendezvous_rates: Mutex<HashMap<u64, RateWindow>>,
    pair_rates: Mutex<HashMap<u64, RateWindow>>,
    presence: Mutex<HashMap<u64, HashMap<[u8; 32], PresenceEntry>>>,
    sse_sem: Arc<Semaphore>,
    shutdown_watch: watch::Sender<bool>,
}

impl ControlState {
    fn shard_for_account(&self, account_id: u64) -> usize {
        (account_id.wrapping_sub(1) as usize) % self.workers.len()
    }

    fn udp_addr_for_shard(&self, shard: usize) -> String {
        let port = self.workers[shard].local_addr().port();
        if self.public_host.contains(':') && !self.public_host.starts_with('[') {
            format!("[{}]:{port}", self.public_host)
        } else {
            format!("{}:{port}", self.public_host)
        }
    }

    fn verify_admin(&self, token: &str) -> bool {
        let Some(expected) = &self.admin_token else {
            return false;
        };
        ct_eq_bytes(expected, token.as_bytes())
    }

    fn authenticate_account(&self, token: &str) -> Option<u64> {
        let provided = token.as_bytes();
        let mut matched = None;
        // Scan every entry to avoid timing leaks on account table position.
        for (account_id, expected) in &self.account_tokens {
            if ct_eq_bytes(expected, provided) {
                matched = Some(*account_id);
            }
        }
        matched
    }

    fn check_rendezvous_rate(&self, account_id: u64) -> bool {
        check_rate_window(
            &self.rendezvous_rates,
            account_id,
            RENDEZVOUS_WINDOW,
            RENDEZVOUS_MAX_PER_WINDOW,
        )
    }

    fn check_pair_rate(&self, account_id: u64) -> bool {
        check_rate_window(
            &self.pair_rates,
            account_id,
            RENDEZVOUS_WINDOW,
            PAIR_RENDEZVOUS_MAX_PER_WINDOW,
        )
    }

    fn format_presence_event(
        account_map: &HashMap<[u8; 32], PresenceEntry>,
        exclude_fp: &[u8; 32],
    ) -> String {
        let mut items: Vec<(String, Option<&PresencePeerMeta>)> = account_map
            .iter()
            .filter(|(fp, _)| *fp != exclude_fp)
            .map(|(fp, entry)| (encode_hex_32(fp), entry.meta.as_ref()))
            .collect();
        items.sort_unstable_by(|a, b| a.0.cmp(&b.0));

        let online: Vec<&str> = items.iter().map(|(fp, _)| fp.as_str()).collect();
        let peers: Vec<serde_json::Value> = items
            .iter()
            .map(|(fp, meta)| match meta {
                Some(m) if m.discoverable => serde_json::json!({
                    "fp": fp,
                    "discoverable": true,
                    "id": m.id,
                    "name": m.name,
                    "platform": m.platform,
                    "proto": m.proto,
                    "app_ver": m.app_ver,
                    "supports_tables": m.supports_tables,
                }),
                _ => serde_json::json!({
                    "fp": fp,
                    "discoverable": false,
                }),
            })
            .collect();

        format!(
            "event: presence\ndata: {}\n\n",
            serde_json::json!({
                "online": online,
                "peers": peers,
            })
        )
    }

    fn register_presence(
        &self,
        account_id: u64,
        fp: [u8; 32],
        observed_ip: Option<IpAddr>,
        meta: Option<PresencePeerMeta>,
    ) -> Option<(u64, mpsc::Receiver<String>, String)> {
        let conn_id = self.next_conn_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = mpsc::channel(SSE_CHANNEL_CAPACITY);
        let (initial_event, notifications) = {
            let Ok(mut map) = self.presence.lock() else {
                return None;
            };
            let account_map = map.entry(account_id).or_default();
            // Replacing an older connection drops its `Sender`, terminating that SSE stream.
            // Also notify peers in the same `account_id` whenever presence membership or
            // discovery metadata changes.
            let should_notify = account_map.get(&fp).is_none_or(|old| old.meta != meta);
            account_map.insert(
                fp,
                PresenceEntry {
                    conn_id,
                    observed_ip,
                    meta,
                    tx,
                },
            );
            let initial = Self::format_presence_event(account_map, &fp);
            let mut notify = Vec::new();
            if should_notify {
                for (other_fp, entry) in account_map.iter() {
                    if other_fp != &fp {
                        let event = Self::format_presence_event(account_map, other_fp);
                        notify.push((entry.tx.clone(), event));
                    }
                }
            }
            (initial, notify)
        };
        for (peer_tx, event) in notifications {
            let _ = peer_tx.try_send(event);
        }
        Some((conn_id, rx, initial_event))
    }

    fn unregister_presence(&self, account_id: u64, fp: [u8; 32], conn_id: u64) {
        let notifications = {
            let Ok(mut map) = self.presence.lock() else {
                return;
            };
            let Some(account_map) = map.get_mut(&account_id) else {
                return;
            };
            if account_map
                .get(&fp)
                .is_none_or(|entry| entry.conn_id != conn_id)
            {
                return;
            }
            account_map.remove(&fp);
            let mut notify = Vec::new();
            if account_map.is_empty() {
                map.remove(&account_id);
            } else {
                for (other_fp, entry) in account_map.iter() {
                    let event = Self::format_presence_event(account_map, other_fp);
                    notify.push((entry.tx.clone(), event));
                }
            }
            notify
        };
        for (peer_tx, event) in notifications {
            let _ = peer_tx.try_send(event);
        }
    }

    fn push_incoming_rendezvous(&self, account_id: u64, peer_fp: [u8; 32], event: String) {
        let target_tx = self
            .presence
            .lock()
            .ok()
            .and_then(|map| map.get(&account_id)?.get(&peer_fp).map(|e| e.tx.clone()));
        if let Some(tx) = target_tx {
            let _ = tx.try_send(event);
        }
    }

    fn peer_observed_ip(&self, account_id: u64, peer_fp: [u8; 32]) -> Option<IpAddr> {
        self.presence
            .lock()
            .ok()
            .and_then(|map| map.get(&account_id)?.get(&peer_fp)?.observed_ip)
    }

    #[allow(clippy::too_many_lines)]
    fn handle_rendezvous(
        &self,
        account_id: u64,
        requester_ip: Option<IpAddr>,
        req: &RendezvousRequest,
    ) -> Result<RendezvousResponse, (u16, &'static str)> {
        if !self.check_rendezvous_rate(account_id) {
            return Err((429, "rendezvous rate limit exceeded"));
        }
        let purpose = CircuitPurpose::parse(req.purpose.as_deref()).ok_or((
            400,
            "invalid purpose (expected \"control\", \"media\", or \"pair\")",
        ))?;
        let local_fp = parse_hex_32(&req.local_fingerprint)
            .ok_or((400, "invalid local_fingerprint (expected 64 hex chars)"))?;
        let peer_fp = parse_hex_32(&req.peer_fingerprint)
            .ok_or((400, "invalid peer_fingerprint (expected 64 hex chars)"))?;
        if local_fp == peer_fp {
            return Err((400, "local_fingerprint and peer_fingerprint must differ"));
        }
        let ttl_secs = req
            .ttl_secs
            .unwrap_or(self.default_ttl_secs)
            .clamp(30, 86_400);
        let (fp0, fp1, side) = if local_fp < peer_fp {
            (local_fp, peer_fp, 0_u8)
        } else {
            (peer_fp, local_fp, 1_u8)
        };
        let peer_side = 1 - side;
        let pair_key = (account_id, fp0, fp1, purpose);
        let now = Instant::now();
        let peer_observed_ip = self.peer_observed_ip(account_id, peer_fp);

        let (resp, peer_event) = {
            let mut pairs = self
                .pairs
                .lock()
                .map_err(|_| (500, "control state lock error"))?;
            let side_idx = usize::from(side);
            let mut generation = 1_u32;
            let mut reuse_result = None;
            let mut rotate_old = None;

            if let Some(existing) = pairs.get_mut(&pair_key) {
                let remaining = existing.expires_at.saturating_duration_since(now).as_secs();
                let min_remaining = u64::from((existing.ttl_secs / 4).clamp(5, 60));
                let within_coalesce_window = now.saturating_duration_since(existing.created_at)
                    <= RENDEZVOUS_COALESCE_WINDOW;
                let reusable = !req.replace
                    && remaining > min_remaining
                    && within_coalesce_window
                    && !existing.served_sides[side_idx]
                    && self.workers[existing.shard]
                        .is_circuit_reusable(existing.circuit_id, side_idx)
                        .unwrap_or(false);
                if reusable {
                    existing.served_sides[side_idx] = true;
                    let udp_addr = self.udp_addr_for_shard(existing.shard);
                    let expires_in_secs = remaining as u32;
                    let peer_event = format_incoming_rendezvous_event(
                        &local_fp,
                        purpose,
                        existing.circuit_id,
                        existing.generation,
                        peer_side,
                        &existing.secrets[usize::from(peer_side)],
                        &udp_addr,
                        expires_in_secs,
                        requester_ip,
                    );
                    let resp = RendezvousResponse {
                        circuit_id: existing.circuit_id,
                        generation: existing.generation,
                        side,
                        secret_b64: BASE64.encode(existing.secrets[side_idx]),
                        udp_addr,
                        expires_in_secs,
                        peer_observed_ip,
                    };
                    reuse_result = Some((resp, peer_event));
                } else {
                    generation = existing.generation.saturating_add(1).max(1);
                    rotate_old = Some((existing.circuit_id, existing.shard));
                }
            }

            if let Some(reused) = reuse_result {
                reused
            } else {
                if purpose == CircuitPurpose::Pair && !self.check_pair_rate(account_id) {
                    return Err((429, "pair rendezvous rate limit exceeded"));
                }
                if let Some((old_id, old_shard)) = rotate_old {
                    let _ = self.workers[old_shard].revoke_circuit(old_id);
                    if let Ok(mut owners) = self.circuit_owners.lock() {
                        owners.remove(&old_id);
                    }
                }
                self.allocate_pair_locked(
                    &mut pairs,
                    account_id,
                    pair_key,
                    fp0,
                    fp1,
                    local_fp,
                    purpose,
                    side,
                    peer_side,
                    generation,
                    ttl_secs,
                    now,
                    requester_ip,
                    peer_observed_ip,
                )?
            }
        };

        self.push_incoming_rendezvous(account_id, peer_fp, peer_event);
        Ok(resp)
    }

    #[allow(clippy::too_many_arguments)]
    fn allocate_pair_locked(
        &self,
        pairs: &mut HashMap<PairKey, ActivePair>,
        account_id: u64,
        pair_key: PairKey,
        fp0: [u8; 32],
        fp1: [u8; 32],
        local_fp: [u8; 32],
        purpose: CircuitPurpose,
        side: u8,
        peer_side: u8,
        generation: u32,
        ttl_secs: u32,
        now: Instant,
        requester_ip: Option<IpAddr>,
        peer_observed_ip: Option<IpAddr>,
    ) -> Result<(RendezvousResponse, String), (u16, &'static str)> {
        let shard = self.shard_for_account(account_id);
        let circuit_id = self.next_circuit_id.fetch_add(1, Ordering::Relaxed);
        let secrets = [
            random_secret().map_err(|_| (500, "entropy failure"))?,
            random_secret().map_err(|_| (500, "entropy failure"))?,
        ];
        let grant = DynamicGrant {
            id: circuit_id,
            generation,
            account: account_id,
            ttl_secs,
            peers: [
                DynamicPeer {
                    fingerprint: fp0,
                    secret: secrets[0],
                    prebound: None,
                },
                DynamicPeer {
                    fingerprint: fp1,
                    secret: secrets[1],
                    prebound: None,
                },
            ],
            quota: None,
        };
        self.workers[shard]
            .install_grant(grant)
            .map_err(|msg| (503, msg))?;

        pairs.insert(
            pair_key,
            ActivePair {
                circuit_id,
                generation,
                shard,
                secrets,
                ttl_secs,
                created_at: now,
                expires_at: now + Duration::from_secs(u64::from(ttl_secs)),
                served_sides: [side == 0, side == 1],
            },
        );
        if let Ok(mut owners) = self.circuit_owners.lock() {
            owners.insert(circuit_id, (account_id, shard));
        }

        let udp_addr = self.udp_addr_for_shard(shard);
        let peer_event = format_incoming_rendezvous_event(
            &local_fp,
            purpose,
            circuit_id,
            generation,
            peer_side,
            &secrets[usize::from(peer_side)],
            &udp_addr,
            ttl_secs,
            requester_ip,
        );
        let resp = RendezvousResponse {
            circuit_id,
            generation,
            side,
            secret_b64: BASE64.encode(secrets[usize::from(side)]),
            udp_addr,
            expires_in_secs: ttl_secs,
            peer_observed_ip,
        };
        Ok((resp, peer_event))
    }

    fn handle_probe(&self, account_id: u64) -> Result<ProbeResponse, (u16, &'static str)> {
        if !self.check_rendezvous_rate(account_id) {
            return Err((429, "probe rate limit exceeded"));
        }
        let shard = self.shard_for_account(account_id);
        let circuit_id = self.next_circuit_id.fetch_add(1, Ordering::Relaxed);
        let secrets = [
            random_secret().map_err(|_| (500, "entropy failure"))?,
            random_secret().map_err(|_| (500, "entropy failure"))?,
        ];
        let grant = DynamicGrant {
            id: circuit_id,
            generation: 1,
            account: account_id,
            ttl_secs: PROBE_TTL_SECS,
            peers: [
                DynamicPeer {
                    fingerprint: [0x01; 32],
                    secret: secrets[0],
                    prebound: None,
                },
                DynamicPeer {
                    fingerprint: [0x02; 32],
                    secret: secrets[1],
                    prebound: None,
                },
            ],
            quota: None,
        };
        self.workers[shard]
            .install_grant(grant)
            .map_err(|msg| (503, msg))?;

        Ok(ProbeResponse {
            ok: true,
            circuit_id,
            generation: 1,
            side: 0,
            secret_b64: BASE64.encode(secrets[0]),
            udp_addr: self.udp_addr_for_shard(shard),
            expires_in_secs: PROBE_TTL_SECS,
        })
    }

    fn handle_admin_grant(
        &self,
        req: &AdminGrantRequest,
    ) -> Result<AdminGrantResponse, (u16, &'static str)> {
        if req.account == 0 {
            return Err((400, "account must be >= 1"));
        }
        let fp_a = parse_hex_32(&req.peer_a_fingerprint)
            .ok_or((400, "invalid peer_a_fingerprint (expected 64 hex chars)"))?;
        let fp_b = parse_hex_32(&req.peer_b_fingerprint)
            .ok_or((400, "invalid peer_b_fingerprint (expected 64 hex chars)"))?;
        if fp_a == fp_b {
            return Err((400, "peer fingerprints must differ"));
        }
        let ttl_secs = req
            .ttl_secs
            .unwrap_or(self.default_ttl_secs)
            .clamp(1, 86_400);
        let shard = self.shard_for_account(req.account);
        let circuit_id = self.next_circuit_id.fetch_add(1, Ordering::Relaxed);
        let secrets = [
            random_secret().map_err(|_| (500, "entropy failure"))?,
            random_secret().map_err(|_| (500, "entropy failure"))?,
        ];
        let grant = DynamicGrant {
            id: circuit_id,
            generation: 1,
            account: req.account,
            ttl_secs,
            peers: [
                DynamicPeer {
                    fingerprint: fp_a,
                    secret: secrets[0],
                    prebound: None,
                },
                DynamicPeer {
                    fingerprint: fp_b,
                    secret: secrets[1],
                    prebound: None,
                },
            ],
            quota: req.quota,
        };
        self.workers[shard]
            .install_grant(grant)
            .map_err(|msg| (503, msg))?;
        if let Ok(mut owners) = self.circuit_owners.lock() {
            owners.insert(circuit_id, (req.account, shard));
        }
        Ok(AdminGrantResponse {
            circuit_id,
            generation: 1,
            udp_addr: self.udp_addr_for_shard(shard),
            expires_in_secs: ttl_secs,
            peer_a_secret_b64: BASE64.encode(secrets[0]),
            peer_b_secret_b64: BASE64.encode(secrets[1]),
        })
    }

    fn renew_circuit_by_id(
        &self,
        account_id: u64,
        circuit_id: u64,
        requested_ttl_secs: Option<u32>,
    ) -> Result<(bool, u32), (u16, &'static str)> {
        if !self.check_rendezvous_rate(account_id) {
            return Err((429, "renew rate limit exceeded"));
        }
        let ttl_secs = requested_ttl_secs
            .unwrap_or(self.default_ttl_secs)
            .clamp(30, 86_400);
        let owner = self
            .circuit_owners
            .lock()
            .ok()
            .and_then(|map| map.get(&circuit_id).copied());
        let Some((owner_acc, shard)) = owner else {
            return Ok((false, 0));
        };
        if owner_acc != account_id {
            return Ok((false, 0));
        }
        let Some(effective_ttl) = self.workers[shard]
            .renew_circuit(circuit_id, ttl_secs)
            .ok()
            .flatten()
        else {
            return Ok((false, 0));
        };
        let now = Instant::now();
        let next_expires = now + Duration::from_secs(u64::from(effective_ttl));
        if let Ok(mut pairs) = self.pairs.lock() {
            for active in pairs.values_mut() {
                if active.circuit_id == circuit_id {
                    active.expires_at = active.expires_at.max(next_expires);
                    active.ttl_secs = active.ttl_secs.max(effective_ttl);
                }
            }
        }
        Ok((true, effective_ttl))
    }

    fn revoke_circuit_by_id(&self, circuit_id: u64, required_account: Option<u64>) -> bool {
        let owner = self
            .circuit_owners
            .lock()
            .ok()
            .and_then(|map| map.get(&circuit_id).copied());
        if let Some((owner_acc, shard)) = owner {
            if required_account.is_some_and(|req_acc| req_acc != owner_acc) {
                return false;
            }
            let revoked = self.workers[shard]
                .revoke_circuit(circuit_id)
                .unwrap_or(false);
            if let Ok(mut owners) = self.circuit_owners.lock() {
                owners.remove(&circuit_id);
            }
            if let Ok(mut pairs) = self.pairs.lock() {
                pairs.retain(|_, v| v.circuit_id != circuit_id);
            }
            return revoked;
        }
        if required_account.is_some() {
            return false;
        }
        let mut any = false;
        for w in &self.workers {
            if w.revoke_circuit(circuit_id).unwrap_or(false) {
                any = true;
            }
        }
        any
    }

    fn revoke_account(&self, account_id: u64) -> u64 {
        let shard = self.shard_for_account(account_id);
        let removed = self.workers[shard].revoke_account(account_id).unwrap_or(0);
        if let Ok(mut pairs) = self.pairs.lock() {
            pairs.retain(|(acc, _, _, _), _| *acc != account_id);
        }
        if let Ok(mut owners) = self.circuit_owners.lock() {
            owners.retain(|_, (acc, _)| *acc != account_id);
        }
        if let Ok(mut presence) = self.presence.lock() {
            presence.remove(&account_id);
        }
        if let Ok(mut rates) = self.rendezvous_rates.lock() {
            rates.remove(&account_id);
        }
        if let Ok(mut pair_rates) = self.pair_rates.lock() {
            pair_rates.remove(&account_id);
        }
        removed
    }

    fn collect_stats(&self) -> NodeStats {
        let mut per_worker = Vec::with_capacity(self.workers.len());
        let mut total = DynamicStats::default();
        let mut max_p99: Option<u64> = None;
        for w in &self.workers {
            let s = w.snapshot().unwrap_or_default();
            total.active_circuits += s.active_circuits;
            total.active_accounts += s.active_accounts;
            total.grants_installed += s.grants_installed;
            total.circuits_revoked += s.circuits_revoked;
            total.circuits_expired += s.circuits_expired;
            total.forwarded += s.forwarded;
            total.bytes += s.bytes;
            total.control_handled += s.control_handled;
            total.stun_requests += s.stun_requests;
            total.bindings_completed += s.bindings_completed;
            total.rebindings += s.rebindings;
            total.unpaired += s.unpaired;
            total.malformed += s.malformed;
            total.denied += s.denied;
            total.replayed += s.replayed;
            total.limited += s.limited;
            total.send_errors += s.send_errors;
            total.receive_pool_bytes += s.receive_pool_bytes;
            if let Some(p99) = s.dispatch_p99_us {
                max_p99 = Some(max_p99.map_or(p99, |prev| prev.max(p99)));
            }
            per_worker.push(WorkerStatsView {
                shard: w.shard_id(),
                udp_port: w.local_addr().port(),
                stats: s,
            });
        }
        total.dispatch_p99_us = max_p99;
        NodeStats {
            uptime_secs: self.started.elapsed().as_secs(),
            workers: self.workers.len(),
            total,
            per_worker,
        }
    }

    fn render_prometheus_metrics(&self) -> String {
        let ns = self.collect_stats();
        let mut out = String::with_capacity(2048);
        let _ = writeln!(out, "# TYPE unbezel_relay_uptime_seconds gauge");
        let _ = writeln!(out, "unbezel_relay_uptime_seconds {}", ns.uptime_secs);
        let _ = writeln!(out, "# TYPE unbezel_relay_active_circuits gauge");
        let _ = writeln!(
            out,
            "unbezel_relay_active_circuits {}",
            ns.total.active_circuits
        );
        let _ = writeln!(out, "# TYPE unbezel_relay_active_accounts gauge");
        let _ = writeln!(
            out,
            "unbezel_relay_active_accounts {}",
            ns.total.active_accounts
        );
        let _ = writeln!(out, "# TYPE unbezel_relay_forwarded_packets_total counter");
        let _ = writeln!(
            out,
            "unbezel_relay_forwarded_packets_total {}",
            ns.total.forwarded
        );
        let _ = writeln!(out, "# TYPE unbezel_relay_forwarded_bytes_total counter");
        let _ = writeln!(
            out,
            "unbezel_relay_forwarded_bytes_total {}",
            ns.total.bytes
        );
        let _ = writeln!(out, "# TYPE unbezel_relay_bindings_completed_total counter");
        let _ = writeln!(
            out,
            "unbezel_relay_bindings_completed_total {}",
            ns.total.bindings_completed
        );
        let _ = writeln!(out, "# TYPE unbezel_relay_stun_requests_total counter");
        let _ = writeln!(
            out,
            "unbezel_relay_stun_requests_total {}",
            ns.total.stun_requests
        );
        let _ = writeln!(out, "# TYPE unbezel_relay_rebindings_total counter");
        let _ = writeln!(
            out,
            "unbezel_relay_rebindings_total {}",
            ns.total.rebindings
        );
        let _ = writeln!(out, "# TYPE unbezel_relay_drops_total counter");
        let _ = writeln!(
            out,
            "unbezel_relay_drops_total{{reason=\"malformed\"}} {}",
            ns.total.malformed
        );
        let _ = writeln!(
            out,
            "unbezel_relay_drops_total{{reason=\"denied\"}} {}",
            ns.total.denied
        );
        let _ = writeln!(
            out,
            "unbezel_relay_drops_total{{reason=\"replayed\"}} {}",
            ns.total.replayed
        );
        let _ = writeln!(
            out,
            "unbezel_relay_drops_total{{reason=\"limited\"}} {}",
            ns.total.limited
        );
        let _ = writeln!(
            out,
            "unbezel_relay_drops_total{{reason=\"unpaired\"}} {}",
            ns.total.unpaired
        );
        let _ = writeln!(
            out,
            "unbezel_relay_drops_total{{reason=\"send_error\"}} {}",
            ns.total.send_errors
        );
        if let Some(p99) = ns.total.dispatch_p99_us {
            let _ = writeln!(out, "# TYPE unbezel_relay_dispatch_p99_microseconds gauge");
            let _ = writeln!(out, "unbezel_relay_dispatch_p99_microseconds {p99}");
        }
        for w in &ns.per_worker {
            let _ = writeln!(
                out,
                "unbezel_relay_worker_forwarded_packets_total{{shard=\"{}\"}} {}",
                w.shard, w.stats.forwarded
            );
            let _ = writeln!(
                out,
                "unbezel_relay_worker_active_circuits{{shard=\"{}\"}} {}",
                w.shard, w.stats.active_circuits
            );
        }
        out
    }
}

/// Request payload for `POST /v1/rendezvous` (account-scoped device pairing on relay).
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RendezvousRequest {
    pub local_fingerprint: String,
    pub peer_fingerprint: String,
    #[serde(default)]
    pub purpose: Option<String>,
    #[serde(default)]
    pub ttl_secs: Option<u32>,
    #[serde(default)]
    pub replace: bool,
}

/// Response payload for `POST /v1/rendezvous` (contains ONLY the caller's own direction secret).
#[derive(Debug, Serialize, Deserialize)]
pub struct RendezvousResponse {
    pub circuit_id: u64,
    pub generation: u32,
    pub side: u8,
    pub secret_b64: String,
    pub udp_addr: String,
    pub expires_in_secs: u32,
    /// Relay-observed control-plane IP of the remote peer (for attested P2P target verification).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub peer_observed_ip: Option<IpAddr>,
}

/// Response payload for `POST /v1/probe` (short-lived single-side UDP path verification circuit).
#[derive(Debug, Serialize, Deserialize)]
pub struct ProbeResponse {
    pub ok: bool,
    pub circuit_id: u64,
    pub generation: u32,
    pub side: u8,
    pub secret_b64: String,
    pub udp_addr: String,
    pub expires_in_secs: u32,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct RevokeRequest {
    circuit_id: u64,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct RenewRequest {
    circuit_id: u64,
    #[serde(default)]
    ttl_secs: Option<u32>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct AdminGrantRequest {
    account: u64,
    peer_a_fingerprint: String,
    peer_b_fingerprint: String,
    #[serde(default)]
    ttl_secs: Option<u32>,
    #[serde(default)]
    quota: Option<AccountQuota>,
}

#[derive(Debug, Serialize, Deserialize)]
struct AdminGrantResponse {
    circuit_id: u64,
    generation: u32,
    udp_addr: String,
    expires_in_secs: u32,
    peer_a_secret_b64: String,
    peer_b_secret_b64: String,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct WorkerStatsView {
    pub shard: usize,
    pub udp_port: u16,
    pub stats: DynamicStats,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct NodeStats {
    pub uptime_secs: u64,
    pub workers: usize,
    pub total: DynamicStats,
    pub per_worker: Vec<WorkerStatsView>,
}

/// Running production multi-core Unbezel relay server.
pub struct RelayServer {
    control_addr: SocketAddr,
    metrics_addr: Option<SocketAddr>,
    udp_addrs: Vec<SocketAddr>,
    tls_sha256_hex: String,
    state: Arc<ControlState>,
    shutdown_tx: Option<oneshot::Sender<()>>,
    control_task: Option<JoinHandle<()>>,
    metrics_task: Option<JoinHandle<()>>,
}

impl fmt::Debug for RelayServer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RelayServer")
            .field("control_addr", &self.control_addr)
            .field("metrics_addr", &self.metrics_addr)
            .field("udp_addrs", &self.udp_addrs)
            .field("tls_sha256_hex", &self.tls_sha256_hex)
            .finish_non_exhaustive()
    }
}

impl RelayServer {
    /// Starts all Share-Nothing UDP worker threads plus the TLS 1.3 control plane.
    #[allow(clippy::too_many_lines)]
    pub async fn start(config: ServerConfig) -> io::Result<Self> {
        if !(1..=64).contains(&config.workers) {
            return Err(io::Error::other("workers must be between 1 and 64"));
        }
        if config.admin_token.is_none() && config.account_tokens.is_empty() {
            return Err(io::Error::other(
                "at least one admin or account token is required",
            ));
        }

        let (tls_cfg, tls_sha256_hex) = build_tls_server_config(&config.tls)?;
        let acceptor = TlsAcceptor::from(Arc::new(tls_cfg));

        let mut workers = Vec::with_capacity(config.workers);
        let mut udp_addrs = Vec::with_capacity(config.workers);
        let base_port = config.udp_listen.port();
        for shard in 0..config.workers {
            let port = if base_port == 0 {
                0
            } else {
                base_port
                    .checked_add(shard as u16)
                    .ok_or_else(|| io::Error::other("udp port range overflow"))?
            };
            let bind_addr = SocketAddr::new(config.udp_listen.ip(), port);
            let handle = DynamicWorker::spawn(shard, bind_addr, config.dynamic)?;
            udp_addrs.push(handle.local_addr());
            workers.push(handle);
        }

        let public_host = config
            .public_host
            .unwrap_or_else(|| match config.udp_listen.ip() {
                IpAddr::V4(ip) if ip.is_unspecified() => "127.0.0.1".to_owned(),
                IpAddr::V6(ip) if ip.is_unspecified() => "::1".to_owned(),
                ip => ip.to_string(),
            });

        let control_listener = TcpListener::bind(config.control_listen).await?;
        let control_addr = control_listener.local_addr()?;

        let metrics_listener = match config.metrics_listen {
            Some(addr) => Some(TcpListener::bind(addr).await?),
            None => None,
        };
        let metrics_addr = metrics_listener.as_ref().and_then(|l| l.local_addr().ok());

        let (shutdown_watch, _) = watch::channel(false);
        let state = Arc::new(ControlState {
            started: Instant::now(),
            public_host,
            default_ttl_secs: config.default_ttl_secs.clamp(30, 86_400),
            admin_token: config.admin_token.map(String::into_bytes),
            account_tokens: config
                .account_tokens
                .into_iter()
                .map(|(id, tok)| (id, tok.into_bytes()))
                .collect(),
            workers,
            next_circuit_id: AtomicU64::new(initial_circuit_id()),
            next_conn_id: AtomicU64::new(1),
            pairs: Mutex::new(HashMap::new()),
            circuit_owners: Mutex::new(HashMap::new()),
            rendezvous_rates: Mutex::new(HashMap::new()),
            pair_rates: Mutex::new(HashMap::new()),
            presence: Mutex::new(HashMap::new()),
            sse_sem: Arc::new(Semaphore::new(MAX_SSE_CONNS)),
            shutdown_watch,
        });

        let (shutdown_tx, mut shutdown_rx) = oneshot::channel::<()>();
        let (metrics_stop_tx, mut metrics_stop_rx) = oneshot::channel::<()>();

        let state_ctl = Arc::clone(&state);
        let control_task = tokio::spawn(async move {
            let sem = Arc::new(Semaphore::new(MAX_CONTROL_CONNS));
            loop {
                tokio::select! {
                    biased;
                    _ = &mut shutdown_rx => {
                        let _ = metrics_stop_tx.send(());
                        break;
                    }
                    accepted = control_listener.accept() => {
                        let Ok((stream, peer)) = accepted else {
                            continue;
                        };
                        let Ok(permit) = Arc::clone(&sem).try_acquire_owned() else {
                            drop(stream);
                            continue;
                        };
                        let acceptor = acceptor.clone();
                        let st = Arc::clone(&state_ctl);
                        let peer_ip = normalize_observed_ip(peer.ip());
                        tokio::spawn(async move {
                            let _permit = permit;
                            let _ = stream.set_nodelay(true);
                            if let Ok(Ok(tls_stream)) =
                                timeout(HTTP_IO_TIMEOUT, acceptor.accept(stream)).await
                            {
                                serve_http_connection(tls_stream, Some(peer_ip), &st, false).await;
                            }
                        });
                    }
                }
            }
        });

        let metrics_task = metrics_listener.map(|listener| {
            let st = Arc::clone(&state);
            tokio::spawn(async move {
                let sem = Arc::new(Semaphore::new(32));
                loop {
                    tokio::select! {
                        biased;
                        _ = &mut metrics_stop_rx => break,
                        accepted = listener.accept() => {
                            let Ok((stream, _)) = accepted else {
                                continue;
                            };
                            let Ok(permit) = Arc::clone(&sem).try_acquire_owned() else {
                                drop(stream);
                                continue;
                            };
                            let st = Arc::clone(&st);
                            tokio::spawn(async move {
                                let _permit = permit;
                                serve_http_connection(stream, None, &st, true).await;
                            });
                        }
                    }
                }
            })
        });

        Ok(Self {
            control_addr,
            metrics_addr,
            udp_addrs,
            tls_sha256_hex,
            state,
            shutdown_tx: Some(shutdown_tx),
            control_task: Some(control_task),
            metrics_task,
        })
    }

    pub const fn control_addr(&self) -> SocketAddr {
        self.control_addr
    }

    pub const fn metrics_addr(&self) -> Option<SocketAddr> {
        self.metrics_addr
    }

    pub fn udp_addrs(&self) -> &[SocketAddr] {
        &self.udp_addrs
    }

    /// Lowercase 64-character SHA-256 hex digest of the control server's leaf DER certificate.
    pub fn tls_sha256_hex(&self) -> &str {
        &self.tls_sha256_hex
    }

    pub fn stats(&self) -> NodeStats {
        self.state.collect_stats()
    }

    /// Stops control listeners and gracefully drains all Share-Nothing UDP workers.
    pub async fn shutdown(mut self) -> NodeStats {
        let _ = self.state.shutdown_watch.send(true);
        if let Ok(mut presence) = self.state.presence.lock() {
            presence.clear();
        }
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(());
        }
        if let Some(task) = self.control_task.take() {
            let _ = task.await;
        }
        if let Some(task) = self.metrics_task.take() {
            let _ = task.await;
        }
        let final_stats = self.state.collect_stats();
        for w in &self.state.workers {
            let _ = w.shutdown();
        }
        final_stats
    }
}

async fn serve_http_connection<S>(
    mut stream: S,
    peer_ip: Option<IpAddr>,
    state: &ControlState,
    metrics_only: bool,
) where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let Ok(Ok(req)) = timeout(HTTP_IO_TIMEOUT, read_http_request(&mut stream)).await else {
        return;
    };

    if !metrics_only && req.method == "GET" && req.path == "/v1/events" {
        serve_sse_events(stream, peer_ip, state, &req).await;
        return;
    }

    let (status, content_type, body) = if metrics_only {
        match (req.method.as_str(), req.path.as_str()) {
            ("GET", "/metrics") => (
                200,
                "text/plain; version=0.0.4; charset=utf-8",
                state.render_prometheus_metrics(),
            ),
            ("GET", "/healthz") => {
                let st = state.collect_stats();
                (
                    200,
                    "application/json",
                    serde_json::json!({
                        "status": "ok",
                        "workers": st.workers,
                        "active_circuits": st.total.active_circuits,
                    })
                    .to_string(),
                )
            }
            _ => (
                404,
                "application/json",
                r#"{"error":"not found"}"#.to_owned(),
            ),
        }
    } else {
        dispatch_control_request(state, peer_ip, &req)
    };

    write_http_response(&mut stream, status, content_type, &body).await;
}

async fn write_http_response<S: AsyncWrite + Unpin>(
    stream: &mut S,
    status: u16,
    content_type: &str,
    body: &str,
) {
    let reason = match status {
        200 => "OK",
        400 => "Bad Request",
        401 => "Unauthorized",
        404 => "Not Found",
        405 => "Method Not Allowed",
        429 => "Too Many Requests",
        503 => "Service Unavailable",
        _ => "Internal Server Error",
    };
    let resp = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        body.len(),
        body
    );
    let _ = timeout(HTTP_IO_TIMEOUT, stream.write_all(resp.as_bytes())).await;
    let _ = timeout(HTTP_IO_TIMEOUT, stream.shutdown()).await;
}

struct PresenceDropGuard<'a> {
    state: &'a ControlState,
    account_id: u64,
    fp: [u8; 32],
    conn_id: u64,
}

impl Drop for PresenceDropGuard<'_> {
    fn drop(&mut self) {
        self.state
            .unregister_presence(self.account_id, self.fp, self.conn_id);
    }
}

async fn write_sse_frame<W: AsyncWrite + Unpin>(writer: &mut W, bytes: &[u8]) -> bool {
    matches!(
        timeout(HTTP_IO_TIMEOUT, writer.write_all(bytes)).await,
        Ok(Ok(()))
    ) && matches!(timeout(HTTP_IO_TIMEOUT, writer.flush()).await, Ok(Ok(())))
}

#[allow(clippy::too_many_lines)]
async fn serve_sse_events<S>(
    mut stream: S,
    peer_ip: Option<IpAddr>,
    state: &ControlState,
    req: &HttpRequest,
) where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let Some(token) = req.bearer_token.as_deref() else {
        write_http_response(
            &mut stream,
            401,
            "application/json",
            r#"{"error":"missing bearer authorization"}"#,
        )
        .await;
        return;
    };
    let Some(account_id) = state.authenticate_account(token) else {
        write_http_response(
            &mut stream,
            401,
            "application/json",
            r#"{"error":"unauthorized"}"#,
        )
        .await;
        return;
    };
    let Some(fp_raw) = extract_query_param(req.query.as_deref(), "fp") else {
        write_http_response(
            &mut stream,
            400,
            "application/json",
            r#"{"error":"missing fp query parameter (expected 64 hex chars)"}"#,
        )
        .await;
        return;
    };
    let Some(fp) = (fp_raw.len() == 64).then(|| parse_hex_32(fp_raw)).flatten() else {
        write_http_response(
            &mut stream,
            400,
            "application/json",
            r#"{"error":"invalid fp query parameter (expected 64 hex chars)"}"#,
        )
        .await;
        return;
    };
    let meta = match parse_presence_meta_query(req.query.as_deref()) {
        Ok(meta) => meta,
        Err(msg) => {
            write_http_response(
                &mut stream,
                400,
                "application/json",
                &serde_json::json!({ "error": msg }).to_string(),
            )
            .await;
            return;
        }
    };

    let Ok(_sse_permit) = Arc::clone(&state.sse_sem).try_acquire_owned() else {
        write_http_response(
            &mut stream,
            503,
            "application/json",
            r#"{"error":"too many event streams"}"#,
        )
        .await;
        return;
    };

    let mut shutdown_rx = state.shutdown_watch.subscribe();
    if *shutdown_rx.borrow() {
        return;
    }

    let Some((conn_id, mut rx, initial_event)) =
        state.register_presence(account_id, fp, peer_ip, meta)
    else {
        write_http_response(
            &mut stream,
            500,
            "application/json",
            r#"{"error":"presence state error"}"#,
        )
        .await;
        return;
    };
    let _guard = PresenceDropGuard {
        state,
        account_id,
        fp,
        conn_id,
    };

    let mut head = String::with_capacity(160 + initial_event.len());
    head.push_str(
        "HTTP/1.1 200 OK\r\n\
         Content-Type: text/event-stream\r\n\
         Cache-Control: no-cache\r\n\
         Connection: close\r\n\
         X-Accel-Buffering: no\r\n\r\n",
    );
    head.push_str(&initial_event);
    if !write_sse_frame(&mut stream, head.as_bytes()).await {
        return;
    }

    let (mut reader, mut writer) = tokio::io::split(stream);
    let mut ping_interval = interval_at(TokioInstant::now() + SSE_PING_INTERVAL, SSE_PING_INTERVAL);
    ping_interval.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let mut discard = [0_u8; 64];

    loop {
        tokio::select! {
            biased;
            changed = shutdown_rx.changed() => {
                if changed.is_err() || *shutdown_rx.borrow() {
                    break;
                }
            }
            maybe_event = rx.recv() => {
                let Some(event) = maybe_event else {
                    break;
                };
                if !write_sse_frame(&mut writer, event.as_bytes()).await {
                    break;
                }
            }
            _ = ping_interval.tick() => {
                if !write_sse_frame(&mut writer, b": ping\n\n").await {
                    break;
                }
            }
            read_res = reader.read(&mut discard) => {
                match read_res {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {}
                }
            }
        }
    }
    let _ = timeout(Duration::from_secs(2), writer.shutdown()).await;
}

#[allow(clippy::too_many_lines)]
fn dispatch_control_request(
    state: &ControlState,
    peer_ip: Option<IpAddr>,
    req: &HttpRequest,
) -> (u16, &'static str, String) {
    if req.method == "GET" && (req.path == "/healthz" || req.path == "/v1/health") {
        let st = state.collect_stats();
        return (
            200,
            "application/json",
            serde_json::json!({
                "status": "ok",
                "workers": st.workers,
                "active_circuits": st.total.active_circuits,
            })
            .to_string(),
        );
    }

    let Some(token) = req.bearer_token.as_deref() else {
        return (
            401,
            "application/json",
            r#"{"error":"missing bearer authorization"}"#.to_owned(),
        );
    };

    match (req.method.as_str(), req.path.as_str()) {
        ("POST", "/v1/rendezvous") => {
            let Some(account_id) = state.authenticate_account(token) else {
                return (
                    401,
                    "application/json",
                    r#"{"error":"unauthorized"}"#.to_owned(),
                );
            };
            let Ok(parsed) = serde_json::from_slice::<RendezvousRequest>(&req.body) else {
                return (
                    400,
                    "application/json",
                    r#"{"error":"invalid rendezvous JSON"}"#.to_owned(),
                );
            };
            match state.handle_rendezvous(account_id, peer_ip, &parsed) {
                Ok(resp) => (
                    200,
                    "application/json",
                    serde_json::to_string(&resp).unwrap_or_else(|_| "{}".to_owned()),
                ),
                Err((code, msg)) => (
                    code,
                    "application/json",
                    serde_json::json!({ "error": msg }).to_string(),
                ),
            }
        }
        ("POST", "/v1/probe") => {
            let Some(account_id) = state.authenticate_account(token) else {
                return (
                    401,
                    "application/json",
                    r#"{"error":"unauthorized"}"#.to_owned(),
                );
            };
            match state.handle_probe(account_id) {
                Ok(resp) => (
                    200,
                    "application/json",
                    serde_json::to_string(&resp).unwrap_or_else(|_| "{}".to_owned()),
                ),
                Err((code, msg)) => (
                    code,
                    "application/json",
                    serde_json::json!({ "error": msg }).to_string(),
                ),
            }
        }
        ("POST", "/v1/revoke") => {
            let Some(account_id) = state.authenticate_account(token) else {
                return (
                    401,
                    "application/json",
                    r#"{"error":"unauthorized"}"#.to_owned(),
                );
            };
            let Ok(parsed) = serde_json::from_slice::<RevokeRequest>(&req.body) else {
                return (
                    400,
                    "application/json",
                    r#"{"error":"invalid revoke JSON"}"#.to_owned(),
                );
            };
            let revoked = state.revoke_circuit_by_id(parsed.circuit_id, Some(account_id));
            (
                200,
                "application/json",
                serde_json::json!({ "revoked": revoked }).to_string(),
            )
        }
        ("POST", "/v1/renew") => {
            let Some(account_id) = state.authenticate_account(token) else {
                return (
                    401,
                    "application/json",
                    r#"{"error":"unauthorized"}"#.to_owned(),
                );
            };
            let Ok(parsed) = serde_json::from_slice::<RenewRequest>(&req.body) else {
                return (
                    400,
                    "application/json",
                    r#"{"error":"invalid renew JSON"}"#.to_owned(),
                );
            };
            match state.renew_circuit_by_id(account_id, parsed.circuit_id, parsed.ttl_secs) {
                Ok((renewed, expires_in_secs)) => (
                    200,
                    "application/json",
                    serde_json::json!({
                        "renewed": renewed,
                        "expires_in_secs": expires_in_secs,
                    })
                    .to_string(),
                ),
                Err((code, msg)) => (
                    code,
                    "application/json",
                    serde_json::json!({ "error": msg }).to_string(),
                ),
            }
        }
        ("POST", "/v1/grants") => {
            if !state.verify_admin(token) {
                return (
                    401,
                    "application/json",
                    r#"{"error":"unauthorized"}"#.to_owned(),
                );
            }
            let Ok(parsed) = serde_json::from_slice::<AdminGrantRequest>(&req.body) else {
                return (
                    400,
                    "application/json",
                    r#"{"error":"invalid grant JSON"}"#.to_owned(),
                );
            };
            match state.handle_admin_grant(&parsed) {
                Ok(resp) => (
                    200,
                    "application/json",
                    serde_json::to_string(&resp).unwrap_or_else(|_| "{}".to_owned()),
                ),
                Err((code, msg)) => (
                    code,
                    "application/json",
                    serde_json::json!({ "error": msg }).to_string(),
                ),
            }
        }
        ("GET", "/v1/stats") => {
            if !state.verify_admin(token) {
                return (
                    401,
                    "application/json",
                    r#"{"error":"unauthorized"}"#.to_owned(),
                );
            }
            let stats = state.collect_stats();
            (
                200,
                "application/json",
                serde_json::to_string(&stats).unwrap_or_else(|_| "{}".to_owned()),
            )
        }
        ("GET", "/metrics") => {
            if !state.verify_admin(token) {
                return (
                    401,
                    "application/json",
                    r#"{"error":"unauthorized"}"#.to_owned(),
                );
            }
            (
                200,
                "text/plain; version=0.0.4; charset=utf-8",
                state.render_prometheus_metrics(),
            )
        }
        ("DELETE", path) if path.starts_with("/v1/grants/") => {
            if !state.verify_admin(token) {
                return (
                    401,
                    "application/json",
                    r#"{"error":"unauthorized"}"#.to_owned(),
                );
            }
            let Some(id) = path
                .strip_prefix("/v1/grants/")
                .and_then(|s| s.parse::<u64>().ok())
            else {
                return (
                    400,
                    "application/json",
                    r#"{"error":"invalid circuit id"}"#.to_owned(),
                );
            };
            let revoked = state.revoke_circuit_by_id(id, None);
            (
                200,
                "application/json",
                serde_json::json!({ "revoked": revoked }).to_string(),
            )
        }
        ("DELETE", path) if path.starts_with("/v1/accounts/") => {
            if !state.verify_admin(token) {
                return (
                    401,
                    "application/json",
                    r#"{"error":"unauthorized"}"#.to_owned(),
                );
            }
            let Some(acc) = path
                .strip_prefix("/v1/accounts/")
                .and_then(|s| s.parse::<u64>().ok())
            else {
                return (
                    400,
                    "application/json",
                    r#"{"error":"invalid account id"}"#.to_owned(),
                );
            };
            let revoked = state.revoke_account(acc);
            (
                200,
                "application/json",
                serde_json::json!({ "revoked_circuits": revoked }).to_string(),
            )
        }
        _ => (
            404,
            "application/json",
            r#"{"error":"not found"}"#.to_owned(),
        ),
    }
}

/// Parsed HTTP/1.1 request head returned by [`parse_http_request_head`].
pub struct ParsedHttpHead {
    pub method: String,
    pub path: String,
    pub query: Option<String>,
    pub content_length: usize,
    pub bearer_token: Option<String>,
}

impl fmt::Debug for ParsedHttpHead {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ParsedHttpHead")
            .field("method", &self.method)
            .field("path", &self.path)
            .field("has_query", &self.query.is_some())
            .field("content_length", &self.content_length)
            .field("has_bearer_token", &self.bearer_token.is_some())
            .finish()
    }
}

struct HttpRequest {
    method: String,
    path: String,
    query: Option<String>,
    bearer_token: Option<String>,
    body: Vec<u8>,
}

/// Extracts the value of `key` from a raw `k=v&...` HTTP query string.
pub fn extract_query_param<'a>(query: Option<&'a str>, key: &str) -> Option<&'a str> {
    query?.split('&').find_map(|pair| {
        let (k, v) = pair.split_once('=')?;
        (k == key).then_some(v)
    })
}

/// Synchronously parses an HTTP/1.1 request header block (bytes preceding `\r\n\r\n`), enforcing
/// `MAX_HTTP_HEADER_BYTES` and `MAX_HTTP_BODY_BYTES`.
pub fn parse_http_request_head(header_bytes: &[u8]) -> io::Result<ParsedHttpHead> {
    if header_bytes.len() > MAX_HTTP_HEADER_BYTES {
        return Err(io::Error::other("http headers too large"));
    }
    let header_text =
        std::str::from_utf8(header_bytes).map_err(|_| io::Error::other("non-utf8 headers"))?;
    let mut lines = header_text.split("\r\n");
    let request_line = lines
        .next()
        .ok_or_else(|| io::Error::other("missing request line"))?;
    let mut parts = request_line.split_whitespace();
    let method = parts
        .next()
        .ok_or_else(|| io::Error::other("missing method"))?
        .to_owned();
    let raw_target = parts
        .next()
        .ok_or_else(|| io::Error::other("missing path"))?;
    let (path, query) = match raw_target.split_once('?') {
        Some((p, q)) => (p.to_owned(), Some(q.to_owned())),
        None => (raw_target.to_owned(), None),
    };

    let mut content_length = 0_usize;
    let mut bearer_token = None;
    for line in lines {
        if let Some((name, val)) = line.split_once(':') {
            let val = val.trim();
            if name.eq_ignore_ascii_case("content-length") {
                content_length = val
                    .parse::<usize>()
                    .map_err(|_| io::Error::other("invalid content-length"))?;
                if content_length > MAX_HTTP_BODY_BYTES {
                    return Err(io::Error::other("http body too large"));
                }
            } else if name.eq_ignore_ascii_case("authorization")
                && let Some(tok) = val.strip_prefix("Bearer ")
            {
                bearer_token = Some(tok.trim().to_owned());
            }
        }
    }

    Ok(ParsedHttpHead {
        method,
        path,
        query,
        content_length,
        bearer_token,
    })
}

async fn read_http_request<S: AsyncRead + Unpin>(stream: &mut S) -> io::Result<HttpRequest> {
    let mut buf = Vec::with_capacity(1024);
    let mut chunk = [0_u8; 1024];
    let header_end = loop {
        let n = stream.read(&mut chunk).await?;
        if n == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "eof before headers",
            ));
        }
        buf.extend_from_slice(&chunk[..n]);
        if let Some(pos) = find_header_end(&buf) {
            break pos;
        }
        if buf.len() > MAX_HTTP_HEADER_BYTES {
            return Err(io::Error::other("http headers too large"));
        }
    };

    let head = parse_http_request_head(&buf[..header_end])?;
    let content_length = head.content_length;

    let body_start = header_end + 4;
    let mut body = Vec::with_capacity(content_length);
    let already = buf.len().saturating_sub(body_start).min(content_length);
    body.extend_from_slice(&buf[body_start..body_start + already]);
    while body.len() < content_length {
        let remaining = content_length - body.len();
        let take = remaining.min(chunk.len());
        let n = stream.read(&mut chunk[..take]).await?;
        if n == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "truncated body",
            ));
        }
        body.extend_from_slice(&chunk[..n]);
    }

    Ok(HttpRequest {
        method: head.method,
        path: head.path,
        query: head.query,
        bearer_token: head.bearer_token,
        body,
    })
}

fn find_header_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n")
}

fn build_tls_server_config(mode: &TlsMode) -> io::Result<(RustlsServerConfig, String)> {
    let (certs, key) = match mode {
        TlsMode::PemFiles {
            cert_path,
            key_path,
        } => {
            let cert_pem = fs::read(cert_path)?;
            let key_pem = fs::read(key_path)?;
            let certs = CertificateDer::pem_slice_iter(&cert_pem)
                .collect::<Result<Vec<_>, _>>()
                .map_err(|e| io::Error::other(format!("invalid TLS cert PEM: {e}")))?;
            if certs.is_empty() {
                return Err(io::Error::other("TLS cert PEM contains no certificates"));
            }
            let key = PrivateKeyDer::from_pem_slice(&key_pem)
                .map_err(|e| io::Error::other(format!("invalid TLS key PEM: {e}")))?;
            (certs, key)
        }
        TlsMode::SelfSignedDir { dir, sans } => {
            fs::create_dir_all(dir)?;
            let cert_path = dir.join("cert.pem");
            let key_path = dir.join("key.pem");
            if cert_path.exists() && key_path.exists() {
                return build_tls_server_config(&TlsMode::PemFiles {
                    cert_path,
                    key_path,
                });
            }
            let (cert_pem, key_pem, cert_der, key_der) = generate_self_signed_cert(sans)?;
            fs::write(&cert_path, cert_pem)?;
            fs::write(&key_path, key_pem)?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = fs::set_permissions(&key_path, fs::Permissions::from_mode(0o600));
            }
            (vec![cert_der], key_der)
        }
        TlsMode::SelfSignedEphemeral { sans } => {
            let (_, _, cert_der, key_der) = generate_self_signed_cert(sans)?;
            (vec![cert_der], key_der)
        }
    };

    let fp = sha256_hex(certs[0].as_ref());
    #[allow(deprecated)]
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let cfg = RustlsServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|e| io::Error::other(format!("rustls versions: {e}")))?
        .with_no_client_auth()
        .with_single_cert(certs, key)
        .map_err(|e| io::Error::other(format!("rustls server cert: {e}")))?;
    Ok((cfg, fp))
}

fn generate_self_signed_cert(
    sans: &[String],
) -> io::Result<(
    String,
    String,
    CertificateDer<'static>,
    PrivateKeyDer<'static>,
)> {
    let mut alt_names = sans.to_vec();
    if alt_names.is_empty() {
        alt_names.push("localhost".to_owned());
        alt_names.push("127.0.0.1".to_owned());
    }
    let certified = rcgen::generate_simple_self_signed(alt_names)
        .map_err(|e| io::Error::other(format!("generate self-signed cert: {e}")))?;
    let cert_pem = certified.cert.pem();
    let key_pem = certified.key_pair.serialize_pem();
    let cert_der = certified.cert.der().clone();
    let key_der = PrivateKeyDer::from_pem_slice(key_pem.as_bytes())
        .map_err(|e| io::Error::other(format!("parse generated key: {e}")))?;
    Ok((cert_pem, key_pem, cert_der, key_der))
}

fn sha256_hex(bytes: &[u8]) -> String {
    let d = digest(&SHA256, bytes);
    let mut out = String::with_capacity(64);
    for b in d.as_ref() {
        let _ = write!(out, "{b:02x}");
    }
    out
}

fn random_secret() -> Result<[u8; 32], &'static str> {
    let mut secret = [0u8; 32];
    SystemRandom::new()
        .fill(&mut secret)
        .map_err(|_| "system entropy unavailable")?;
    Ok(secret)
}

/// Allocates a restart-unique starting circuit ID (`bits 28..52` non-zero boot epoch,
/// `bits 0..28` per-boot counter, always `< 2^53` for JS-safe JSON) so delayed `/v1/revoke` or
/// `/v1/renew` requests from an earlier server lifetime cannot collide with newly created circuits.
fn initial_circuit_id() -> u64 {
    static BOOT_SEQ: AtomicU64 = AtomicU64::new(0);
    let seq = BOOT_SEQ.fetch_add(1, Ordering::Relaxed);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0_u64, |d| {
            u64::try_from(d.as_nanos() & 0xFFFF_FFFF_FFFF_FFFF).unwrap_or(0)
        });
    let pid = u64::from(std::process::id());
    let rand_mix = random_secret().map_or(0_u64, |raw| {
        (u64::from(raw[0]) << 16) | (u64::from(raw[1]) << 8) | u64::from(raw[2])
    });
    // Mix monotonic in-process boot sequence with OS entropy, timestamp, and PID so consecutive
    // starts within a process never collide even if entropy is unavailable.
    let mixed = (rand_mix ^ (nanos >> 8) ^ pid.wrapping_mul(0x9E37))
        .wrapping_add(seq.wrapping_mul(0x1_0003))
        & 0x00FF_FFFF;
    let non_zero_epoch = if mixed == 0 {
        (seq & 0x00FF_FFFE) | 1
    } else {
        mixed
    };
    (non_zero_epoch << 28) | 1
}

#[allow(clippy::too_many_arguments)]
fn format_incoming_rendezvous_event(
    requester_fp: &[u8; 32],
    purpose: CircuitPurpose,
    circuit_id: u64,
    generation: u32,
    peer_side: u8,
    peer_secret: &[u8; 32],
    udp_addr: &str,
    expires_in_secs: u32,
    peer_observed_ip: Option<IpAddr>,
) -> String {
    let mut data = serde_json::json!({
        "peer_fp": encode_hex_32(requester_fp),
        "purpose": purpose.as_str(),
        "circuit_id": circuit_id,
        "generation": generation,
        "side": peer_side,
        "secret_b64": BASE64.encode(peer_secret),
        "udp_addr": udp_addr,
        "expires_in_secs": expires_in_secs,
    });
    if let Some(ip) = peer_observed_ip
        && let Some(obj) = data.as_object_mut()
    {
        obj.insert("peer_observed_ip".to_owned(), serde_json::json!(ip));
    }
    format!("event: incoming_rendezvous\ndata: {data}\n\n")
}

fn encode_hex_32(bytes: &[u8; 32]) -> String {
    let mut out = String::with_capacity(64);
    for b in bytes {
        let _ = write!(out, "{b:02x}");
    }
    out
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

#[allow(deprecated)]
fn ct_eq_bytes(a: &[u8], b: &[u8]) -> bool {
    ring::constant_time::verify_slices_are_equal(a, b).is_ok()
}

fn check_rate_window(
    table: &Mutex<HashMap<u64, RateWindow>>,
    account_id: u64,
    window: Duration,
    max_per_window: u32,
) -> bool {
    let Ok(mut map) = table.lock() else {
        return false;
    };
    let now = Instant::now();
    let entry = map.entry(account_id).or_insert(RateWindow {
        window_start: now,
        count: 0,
    });
    if now.saturating_duration_since(entry.window_start) >= window {
        entry.window_start = now;
        entry.count = 0;
    }
    if entry.count >= max_per_window {
        return false;
    }
    entry.count += 1;
    true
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

fn percent_decode_query_param(raw: &str) -> Result<String, &'static str> {
    if raw.len() > MAX_RAW_DISCOVERY_PARAM_BYTES {
        return Err("discovery query parameter too large");
    }
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            if i + 2 >= bytes.len() {
                return Err("truncated percent-escape in query parameter");
            }
            let hi = hex_nibble(bytes[i + 1]).ok_or("invalid percent-escape in query parameter")?;
            let lo = hex_nibble(bytes[i + 2]).ok_or("invalid percent-escape in query parameter")?;
            out.push((hi << 4) | lo);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).map_err(|_| "invalid UTF-8 in query parameter")
}

fn sanitize_discovery_query_str(raw: &str) -> Result<String, &'static str> {
    let decoded = percent_decode_query_param(raw)?;
    let stripped: String = decoded.chars().filter(|c| !c.is_control()).collect();
    let trimmed = stripped.trim();
    Ok(truncate_utf8_boundary(trimmed, MAX_DISCOVERY_FIELD_BYTES).to_owned())
}

#[allow(clippy::too_many_lines)]
fn parse_presence_meta_query(
    query: Option<&str>,
) -> Result<Option<PresencePeerMeta>, &'static str> {
    let Some(query) = query else {
        return Ok(None);
    };
    let mut disc: Option<bool> = None;
    let mut id: Option<String> = None;
    let mut name: Option<String> = None;
    let mut platform: Option<String> = None;
    let mut proto: Option<u16> = None;
    let mut app_ver: Option<String> = None;
    let mut supports_tables: Option<bool> = None;
    let mut has_any = false;

    for pair in query.split('&') {
        if pair.is_empty() {
            continue;
        }
        let Some((k, v)) = pair.split_once('=') else {
            return Err("malformed query parameter");
        };
        match k {
            "fp" => {}
            "disc" => {
                if disc.is_some() {
                    return Err("duplicate disc query parameter");
                }
                disc = Some(match v {
                    "1" => true,
                    "0" => false,
                    _ => return Err("invalid disc query parameter (expected 0 or 1)"),
                });
                has_any = true;
            }
            "id" => {
                if id.is_some() {
                    return Err("duplicate id query parameter");
                }
                id = Some(sanitize_discovery_query_str(v)?);
                has_any = true;
            }
            "name" => {
                if name.is_some() {
                    return Err("duplicate name query parameter");
                }
                name = Some(sanitize_discovery_query_str(v)?);
                has_any = true;
            }
            "plat" => {
                if platform.is_some() {
                    return Err("duplicate plat query parameter");
                }
                platform = Some(sanitize_discovery_query_str(v)?);
                has_any = true;
            }
            "proto" => {
                if proto.is_some() {
                    return Err("duplicate proto query parameter");
                }
                let parsed = v
                    .parse::<u16>()
                    .map_err(|_| "invalid proto query parameter")?;
                proto = Some(parsed);
                has_any = true;
            }
            "ver" => {
                if app_ver.is_some() {
                    return Err("duplicate ver query parameter");
                }
                app_ver = Some(sanitize_discovery_query_str(v)?);
                has_any = true;
            }
            "tea" => {
                if supports_tables.is_some() {
                    return Err("duplicate tea query parameter");
                }
                supports_tables = Some(match v {
                    "1" => true,
                    "0" => false,
                    _ => return Err("invalid tea query parameter (expected 0 or 1)"),
                });
                has_any = true;
            }
            "" => return Err("empty query parameter key"),
            _ => {
                let _ = percent_decode_query_param(v)?;
            }
        }
    }

    if !has_any {
        return Ok(None);
    }

    let discoverable = disc.unwrap_or(false);
    if !discoverable {
        return Ok(Some(PresencePeerMeta {
            discoverable: false,
            id: String::new(),
            name: String::new(),
            platform: String::new(),
            proto: 0,
            app_ver: String::new(),
            supports_tables: false,
        }));
    }

    Ok(Some(PresencePeerMeta {
        discoverable: true,
        id: id.unwrap_or_default(),
        name: name.unwrap_or_default(),
        platform: platform.unwrap_or_default(),
        proto: proto.unwrap_or(0),
        app_ver: app_ver.unwrap_or_default(),
        supports_tables: supports_tables.unwrap_or(false),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn presence_meta_query_sanitizes_utf8_bounds_control_chars_and_hides_non_discoverable() {
        assert!(parse_presence_meta_query(None).unwrap().is_none());
        let fp = "a".repeat(64);
        assert!(
            parse_presence_meta_query(Some(&format!("fp={fp}")))
                .unwrap()
                .is_none()
        );

        // Multi-byte UTF-8 > 128 bytes must truncate cleanly on a valid UTF-8 char boundary
        // and strip all control characters.
        let long_zh = "小熊的工作站🦀".repeat(20);
        let mut encoded_name = String::new();
        for b in format!("  \r\n{long_zh}\x00\x7f  ").bytes() {
            let _ = write!(encoded_name, "%{b:02X}");
        }
        let q = format!(
            "fp={fp}&disc=1&id=office-win%0A&name={encoded_name}&plat=Windows&proto=4&ver=0.4.0&tea=1"
        );
        let meta = parse_presence_meta_query(Some(&q))
            .unwrap()
            .expect("discoverable meta");
        assert!(meta.discoverable);
        assert_eq!(meta.id, "office-win");
        assert!(meta.name.len() <= MAX_DISCOVERY_FIELD_BYTES);
        assert!(meta.name.starts_with("小熊的工作站🦀"));
        assert!(!meta.name.chars().any(char::is_control));
        assert_eq!(meta.platform, "Windows");
        assert_eq!(meta.proto, 4);
        assert_eq!(meta.app_ver, "0.4.0");
        assert!(meta.supports_tables);

        // When `disc=0` (or omitted), non-discoverable peers drop `id`/`name` metadata.
        let hidden_q = format!(
            "fp={fp}&disc=0&id=secret-id&name=Secret%20Mac&plat=macOS&proto=4&ver=0.4.0&tea=1"
        );
        let hidden = parse_presence_meta_query(Some(&hidden_q))
            .unwrap()
            .expect("non-discoverable meta");
        assert!(!hidden.discoverable);
        assert!(hidden.id.is_empty());
        assert!(hidden.name.is_empty());
        assert!(hidden.platform.is_empty());
        assert_eq!(hidden.proto, 0);
        assert!(hidden.app_ver.is_empty());
        assert!(!hidden.supports_tables);

        // Malformed percent-escapes, non-UTF8 bytes, and invalid flags must fail without echoing input.
        for bad in [
            format!("fp={fp}&disc=2"),
            format!("fp={fp}&disc=1&tea=yes"),
            format!("fp={fp}&disc=1&proto=99999"),
            format!("fp={fp}&disc=1&name=bad%ZZ"),
            format!("fp={fp}&disc=1&name=trunc%E4%B8"),
            format!("fp={fp}&disc=1&name=%FF%FEsecret-val"),
        ] {
            let err = parse_presence_meta_query(Some(&bad))
                .err()
                .expect("must fail");
            assert!(!err.contains("secret-val"));
            assert!(!err.contains(&fp));
        }
    }
}
