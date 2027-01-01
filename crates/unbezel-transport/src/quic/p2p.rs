//! Cross-WAN dual-stack (IPv6 + IPv4) authenticated simultaneous UDP hole-punching (`UBHP`),
//! gateway port mapping (PCP / NAT-PMP / `UPnP` IGD), symmetric NAT traversal (ordered dual-STUN
//! stride prediction + TLS-1.3-exporter-keyed `UBH2` directional challenge-response birthday pool),
//! and direct P2P mTLS 1.3 QUIC session establishment.
//!
//! Security & reliability properties:
//! - 100% safe Rust (`#![forbid(unsafe_code)]`).
//! - Uses the user's configured relay node's existing UDP socket for RFC 5389 STUN reflexive
//!   address discovery (zero extra firewall ports).
//! - Legacy `UBHP` hole-punching is used exclusively for Phase-1 advertised candidates (100%
//!   wire-compatible with v0.3.x peers).
//! - Phase-2 Symmetric<->Symmetric birthday traversal (`UBH2`) derives its directional keyed
//!   BLAKE3 authentication key exclusively from an RFC 8446 TLS 1.3 exporter secret (`P2pV2Secret`)
//!   bound to the live relay mTLS 1.3 session — completely independent of the Phase-1 `UBHP`
//!   `punch_token` and never transmitted on the wire. It activates ONLY when mutually negotiated
//!   (`WAN_P2P_SYMMETRIC_V2`), locally classified as unmapped symmetric NAT, targeting a
//!   relay-attested IPv4 address (enforced on both scheduled probes and reactive receive handling),
//!   and permitted by process-wide & per-destination traffic budgets (1 unit per transmitted
//!   reactive datagram, stopping automatically once QUIC establishes).
//! - Multi-path Responders (`QuicNode::establish_direct_p2p`) keep same-family and cross-family
//!   paths alive (and keep the Phase-2 birthday timer armed while primary handshakes are
//!   unconfirmed) until a real pinned-certificate mTLS 1.3 QUIC handshake completes.
//! - Dual-stack Initiators (`QuicNode::establish_direct_p2p`) retain the alternate punched family
//!   until the preferred family's QUIC handshake succeeds, automatically falling back if the
//!   preferred family passes small punch probes but drops 1200-byte QUIC Initial datagrams.

use std::{
    collections::{HashMap, HashSet},
    fmt,
    future::Future,
    io::{self, IoSliceMut},
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, UdpSocket},
    pin::Pin,
    sync::{
        Arc, Mutex as StdMutex, OnceLock,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    task::{Context, Poll, ready},
    time::{Duration, Instant},
};

use bytes::Bytes;
use quinn::{
    AsyncUdpSocket, Endpoint, EndpointConfig, MtuDiscoveryConfig, TransportConfig, UdpPoller,
    congestion::CubicConfig,
    udp::{RecvMeta, Transmit, UdpSocketState},
};
use ring::rand::{SecureRandom, SystemRandom};
use tokio::{
    io::Interest,
    net::UdpSocket as TokioUdpSocket,
    task::JoinSet,
    time::{Instant as TokioInstant, timeout},
};
use unbezel_relay_proto::{
    MTU, ct_eq_16, decode_stun_binding_response, encode_stun_binding_request,
};

use super::{
    ConnectionPath, InitialHandshakePayload, PeerFingerprint, PeerSession, PersonalLink, QuicNode,
    TransportError, TrustStore, UDP_SOCKET_BUFFER_TARGETS, build_interactive_client_config,
    build_server_config,
    path::{
        CandidateOrigin, NatMappingBehavior, NatProfile, P2pCandidate, PunchStrategy,
        TransportPathKind, classify_ipv4_nat_behavior,
    },
    port_map::{OwnedPortMapping, PortMappingLease, try_map_udp_port_owned},
};

/// Authenticated legacy Unbezel UDP hole-punch wire magic (`UBHP`, Phase-1 advertised candidates).
pub const PUNCH_MAGIC: [u8; 4] = *b"UBHP";
/// Authenticated Phase-2 directional keyed challenge-response wire magic (`UBH2`).
pub const PUNCH_V2_MAGIC: [u8; 4] = *b"UBH2";
/// Hole-punch probe opcode (initiating / probing a candidate peer address).
pub const PUNCH_OP_PROBE: u8 = 1;
/// Hole-punch acknowledgment opcode (proves bidirectional reachability).
pub const PUNCH_OP_ACK: u8 = 2;
/// Fixed wire length of a `UBHP` hole-punch packet (`4B magic + 1B op + 3B rsv + 16B token`).
pub const PUNCH_PACKET_LEN: usize = 24;
/// Fixed wire length of a `UBH2` challenge-response packet
/// (`4B magic + 1B op + 1B dir + 2B rsv + 8B nonce + 16B keyed BLAKE3 tag`).
pub const PUNCH_V2_PACKET_LEN: usize = 32;
/// Direction flag for Initiator -> Responder `UBH2` packets.
const PUNCH_DIR_INIT_TO_RESP: u8 = 0;
/// Direction flag for Responder -> Initiator `UBH2` packets.
const PUNCH_DIR_RESP_TO_INIT: u8 = 1;
/// Maximum same-family candidate addresses accepted/probed per P2P attempt (anti-amplification bound).
pub const MAX_P2P_CANDIDATES: usize = 8;
/// Maximum total mixed-family (`IPv6 + IPv4`) candidates advertised on the wire in `WanP2pSignal`.
/// Legacy IPv4-only peers filter by `is_v4` before capping at [`MAX_P2P_CANDIDATES`], so advertising
/// IPv6 + IPv4 together stays 100% wire-compatible with older releases.
pub const MAX_P2P_WIRE_CANDIDATES: usize = 16;
/// Maximum QUIC datagrams Quinn may pack into a single `Transmit` for `PunchedUdpSocket`.
const MAX_PUNCHED_TRANSMIT_SEGMENTS: usize = 16;
const STUN_RETRY_INTERVAL: Duration = Duration::from_millis(150);
const PUNCH_BLAST_INTERVAL: Duration = Duration::from_millis(25);
const AUX_STUN_GRACE: Duration = Duration::from_millis(250);
const AUX_DNS_TIMEOUT: Duration = Duration::from_millis(300);
const IPV6_STUN_GRACE: Duration = Duration::from_millis(350);
const DEFAULT_PORT_MAP_TIMEOUT: Duration = Duration::from_millis(650);
const DEFAULT_IPV6_HEAD_START: Duration = Duration::from_millis(120);
const DEFAULT_BIRTHDAY_DELAY: Duration = Duration::from_millis(1_100);
const DEFAULT_BIRTHDAY_SOCKETS: usize = 32;
const MAX_BIRTHDAY_SOCKETS: usize = 48;
const DEFAULT_BIRTHDAY_SPRAY_PACKETS: usize = 128;
const MAX_BIRTHDAY_SPRAY_PACKETS: usize = 192;
const BIRTHDAY_SPRAY_PACE: Duration = Duration::from_millis(5);
/// Strict per-attempt cap on total reactive UDP datagrams (ACKs + reprobes, including post-handoff
/// `PunchedUdpSocket` replies) emitted by Phase-2 `UBH2` traversal.
const MAX_BIRTHDAY_REACTIVE_PACKETS: usize = 16;
#[cfg(not(test))]
const MAX_CONCURRENT_BIRTHDAY_POOLS: usize = 1;
#[cfg(test)]
const MAX_CONCURRENT_BIRTHDAY_POOLS: usize = 8;
const BIRTHDAY_DEST_COOLDOWN: Duration = Duration::from_secs(60);
const BIRTHDAY_COOLDOWN_TABLE_CAP: usize = 256;
const RESPONDER_QUIC_COMMIT_GRACE: Duration = Duration::from_millis(900);
const INITIATOR_PREFERRED_HANDSHAKE_CAP: Duration = Duration::from_millis(2_500);
const P2P_QUIC_INITIAL_RTT: Duration = Duration::from_millis(30);
const P2P_QUIC_INITIAL_CWND_BYTES: u64 = 128 * 1024;
const QUIC_MIN_INITIAL_DATAGRAM_LEN: usize = 1200;
const MAX_UDP_PAYLOAD_IPV4: usize = 1452;
const MAX_UDP_PAYLOAD_IPV6: usize = 1432;

/// Process-wide concurrency limiter for Phase-2 symmetric birthday pools.
static BIRTHDAY_ACTIVE_POOLS: AtomicUsize = AtomicUsize::new(0);
/// Per-destination IPv4 cooldown table preventing repeated Phase-2 spraying against the same IP.
static BIRTHDAY_DEST_COOLDOWNS: OnceLock<StdMutex<HashMap<Ipv4Addr, Instant>>> = OnceLock::new();

/// Public direct-path RFC 5389 STUN reflectors queried strictly in parallel with the configured
/// relay STUN (carrying only a random 12-byte transaction ID — zero user/peer metadata).
const AUX_DIRECT_STUN_HOSTS: &[(&str, u16)] = &[
    ("stun.chat.bilibili.com", 3478),
    ("stun.hitv.com", 3478),
    ("stun.miwifi.com", 3478),
];
/// Fallback public anycast DNS resolvers queried ONLY when OS DNS returns a Fake-IP (`198.18.0.0/15`).
const FAKE_IP_BYPASS_DNS_SERVERS: &[SocketAddr] = &[
    SocketAddr::new(IpAddr::V4(Ipv4Addr::new(223, 5, 5, 5)), 53),
    SocketAddr::new(IpAddr::V4(Ipv4Addr::new(119, 29, 29, 29)), 53),
];

/// Confidential 32-byte Phase-2 `UBH2` authentication secret exported from the live relay TLS 1.3
/// session (RFC 8446 §7.5), cryptographically independent of Phase-1 `UBHP` `punch_token` and
/// redacted in `Debug` output.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct P2pV2Secret([u8; 32]);

impl P2pV2Secret {
    pub const fn new(bytes: [u8; 32]) -> Self {
        Self(bytes)
    }

    pub const fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }
}

impl fmt::Debug for P2pV2Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("P2pV2Secret([REDACTED])")
    }
}

struct BirthdayAdmissionGuard;

impl Drop for BirthdayAdmissionGuard {
    fn drop(&mut self) {
        BIRTHDAY_ACTIVE_POOLS.fetch_sub(1, Ordering::AcqRel);
    }
}

fn try_consume_tx_budget(budget: &AtomicUsize, cap: usize) -> bool {
    let mut cur = budget.load(Ordering::Acquire);
    loop {
        if cur >= cap {
            return false;
        }
        match budget.compare_exchange_weak(cur, cur + 1, Ordering::AcqRel, Ordering::Acquire) {
            Ok(_) => return true,
            Err(next) => cur = next,
        }
    }
}

fn try_acquire_birthday_admission(
    target_ip: Ipv4Addr,
    bypass_dest_cooldown: bool,
) -> Option<BirthdayAdmissionGuard> {
    try_acquire_birthday_admission_with_cap(
        target_ip,
        bypass_dest_cooldown,
        MAX_CONCURRENT_BIRTHDAY_POOLS,
    )
}

fn try_acquire_birthday_admission_with_cap(
    target_ip: Ipv4Addr,
    bypass_dest_cooldown: bool,
    max_concurrent: usize,
) -> Option<BirthdayAdmissionGuard> {
    let mut cur = BIRTHDAY_ACTIVE_POOLS.load(Ordering::Acquire);
    loop {
        if cur >= max_concurrent {
            return None;
        }
        match BIRTHDAY_ACTIVE_POOLS.compare_exchange_weak(
            cur,
            cur + 1,
            Ordering::AcqRel,
            Ordering::Acquire,
        ) {
            Ok(_) => break,
            Err(next) => cur = next,
        }
    }
    let guard = BirthdayAdmissionGuard;

    if !bypass_dest_cooldown {
        let now = Instant::now();
        let table = BIRTHDAY_DEST_COOLDOWNS.get_or_init(|| StdMutex::new(HashMap::new()));
        let Ok(mut map) = table.lock() else {
            return None;
        };
        if map
            .get(&target_ip)
            .is_some_and(|&prev| now.saturating_duration_since(prev) < BIRTHDAY_DEST_COOLDOWN)
        {
            return None;
        }
        if map.len() >= BIRTHDAY_COOLDOWN_TABLE_CAP {
            map.retain(|_, prev| now.saturating_duration_since(*prev) < BIRTHDAY_DEST_COOLDOWN);
        }
        if map.len() >= BIRTHDAY_COOLDOWN_TABLE_CAP {
            return None;
        }
        map.insert(target_ip, now);
    }

    Some(guard)
}

/// Directional keyed BLAKE3 challenge-response authenticator for Phase-2 `UBH2` symmetric traversal.
///
/// Derives its subkey exclusively from `(v2_secret, attempt_id)` where `v2_secret` is exported
/// directly from the live mTLS 1.3 relay session (completely independent of Phase-1 `punch_token`),
/// never transmitting any secret material on the wire.
#[derive(Debug, Clone, Copy)]
struct Ubh2Auth {
    key: [u8; 32],
    local_dir: u8,
    peer_dir: u8,
}

impl Ubh2Auth {
    fn new(v2_secret: P2pV2Secret, attempt_id: u64, role: PunchRole) -> Self {
        let mut material = [0u8; 40];
        material[..32].copy_from_slice(v2_secret.as_bytes());
        material[32..40].copy_from_slice(&attempt_id.to_be_bytes());
        let key = blake3::derive_key("unbezel-wan-p2p-symmetric-v2-exporter-key", &material);
        let (local_dir, peer_dir) = match role {
            PunchRole::Initiator => (PUNCH_DIR_INIT_TO_RESP, PUNCH_DIR_RESP_TO_INIT),
            PunchRole::Responder => (PUNCH_DIR_RESP_TO_INIT, PUNCH_DIR_INIT_TO_RESP),
        };
        Self {
            key,
            local_dir,
            peer_dir,
        }
    }

    fn tag_for(&self, domain: u8, dir: u8, nonce: [u8; 8]) -> [u8; 16] {
        let mut input = [0u8; 10];
        input[0] = domain;
        input[1] = dir;
        input[2..10].copy_from_slice(&nonce);
        let hash = blake3::keyed_hash(&self.key, &input);
        let mut out = [0u8; 16];
        out.copy_from_slice(&hash.as_bytes()[..16]);
        out
    }

    fn encode_probe(&self, nonce: [u8; 8]) -> [u8; PUNCH_V2_PACKET_LEN] {
        let mut pkt = [0u8; PUNCH_V2_PACKET_LEN];
        pkt[0..4].copy_from_slice(&PUNCH_V2_MAGIC);
        pkt[4] = PUNCH_OP_PROBE;
        pkt[5] = self.local_dir;
        pkt[8..16].copy_from_slice(&nonce);
        pkt[16..32].copy_from_slice(&self.tag_for(b'P', self.local_dir, nonce));
        pkt
    }

    fn encode_ack(&self, echoed_nonce: [u8; 8]) -> [u8; PUNCH_V2_PACKET_LEN] {
        let mut pkt = [0u8; PUNCH_V2_PACKET_LEN];
        pkt[0..4].copy_from_slice(&PUNCH_V2_MAGIC);
        pkt[4] = PUNCH_OP_ACK;
        pkt[5] = self.local_dir;
        pkt[8..16].copy_from_slice(&echoed_nonce);
        pkt[16..32].copy_from_slice(&self.tag_for(b'A', self.local_dir, echoed_nonce));
        pkt
    }

    fn decode_peer_probe(&self, pkt: &[u8]) -> Option<[u8; 8]> {
        if pkt.len() != PUNCH_V2_PACKET_LEN
            || pkt[0..4] != PUNCH_V2_MAGIC
            || pkt[4] != PUNCH_OP_PROBE
            || pkt[5] != self.peer_dir
        {
            return None;
        }
        let nonce: [u8; 8] = pkt[8..16].try_into().ok()?;
        let wire_tag: &[u8; 16] = pkt[16..32].try_into().ok()?;
        let expected = self.tag_for(b'P', self.peer_dir, nonce);
        ct_eq_16(wire_tag, &expected).then_some(nonce)
    }

    fn decode_peer_ack(&self, pkt: &[u8], expected_nonce: Option<[u8; 8]>) -> Option<[u8; 8]> {
        if pkt.len() != PUNCH_V2_PACKET_LEN
            || pkt[0..4] != PUNCH_V2_MAGIC
            || pkt[4] != PUNCH_OP_ACK
            || pkt[5] != self.peer_dir
        {
            return None;
        }
        let nonce: [u8; 8] = pkt[8..16].try_into().ok()?;
        if let Some(exp) = expected_nonce
            && nonce != exp
        {
            return None;
        }
        let wire_tag: &[u8; 16] = pkt[16..32].try_into().ok()?;
        let expected = self.tag_for(b'A', self.peer_dir, nonce);
        ct_eq_16(wire_tag, &expected).then_some(nonce)
    }
}

/// Result of RFC 5389 STUN reflexive discovery and local candidate gathering on a bound UDP socket.
#[derive(Debug, Clone)]
pub struct WanP2pCandidates {
    /// Public NAT-mapped reflexive address reported by the primary relay STUN responder (or first
    /// auxiliary direct-path STUN responder if primary STUN timed out).
    pub reflexive: SocketAddr,
    /// Optional direct-path reflexive address when split-routing / proxy exit differs from relay STUN.
    pub direct_reflexive: Option<SocketAddr>,
    /// Ranked unique candidate addresses.
    pub candidates: Vec<SocketAddr>,
    /// Round-trip time of the primary (or fastest auxiliary) STUN Binding query.
    pub stun_rtt: Duration,
    /// Whether the socket was bound to a physical LAN NIC to bypass a local proxy TUN adapter.
    pub bypassed_tun: bool,
    /// Distinct `(stun_server, observed_reflexive)` mappings collected in probe issuance order.
    pub stun_observations: Vec<(SocketAddr, SocketAddr)>,
    /// Inferred NAT mapping behavior across ordered direct-path STUN destinations.
    pub nat_behavior: NatMappingBehavior,
    /// Last ordered direct-path reflexive observation anchoring sequential stride prediction.
    pub prediction_base: Option<SocketAddr>,
}

/// Configuration for [`P2pPathBundle::prepare`].
#[derive(Debug, Clone)]
pub struct P2pDiscoveryOptions {
    pub stun_timeout: Duration,
    pub port_map_timeout: Duration,
    pub enable_ipv6: bool,
    pub enable_port_mapping: bool,
    /// Optional explicit IPv4 auxiliary STUN servers (overrides public STUN DNS lookup when non-empty).
    pub extra_ipv4_aux_stun_servers: Vec<SocketAddr>,
    /// Optional explicit IPv6 STUN servers (primarily for deterministic testing or IPv6-only relays).
    pub extra_ipv6_stun_servers: Vec<SocketAddr>,
    /// Optional explicit IPv6 interface addresses (overrides OS interface scan when non-empty).
    pub extra_ipv6_local_addrs: Vec<Ipv6Addr>,
}

impl Default for P2pDiscoveryOptions {
    fn default() -> Self {
        Self {
            stun_timeout: Duration::from_millis(2_500),
            port_map_timeout: DEFAULT_PORT_MAP_TIMEOUT,
            enable_ipv6: true,
            enable_port_mapping: true,
            extra_ipv4_aux_stun_servers: Vec::new(),
            extra_ipv6_stun_servers: Vec::new(),
            extra_ipv6_local_addrs: Vec::new(),
        }
    }
}

/// Deterministic coordination role for multi-path hole-punching races.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PunchRole {
    /// QUIC client (`local_fp < remote_fp`): selects preferred path with fallback retention.
    Initiator,
    /// QUIC server (`local_fp > remote_fp`): keeps same-family and cross-family paths alive until
    /// a pinned mTLS 1.3 QUIC handshake completes.
    Responder,
}

/// Configuration for [`P2pPathBundle::race_punch`] and [`QuicNode::establish_direct_p2p`].
#[derive(Debug, Clone)]
pub struct P2pPunchOptions {
    pub overall_timeout: Duration,
    /// Attempt identifier exchanged in `WanP2pSignal::Offer`/`Answer` (binds `UBH2` key derivation).
    pub attempt_id: u64,
    /// RFC 8305 Happy Eyeballs grace window when IPv4 succeeds before an active IPv6 race.
    pub ipv6_head_start: Duration,
    /// Phase-1 delay before activating bounded Symmetric<->Symmetric `UBH2` birthday traversal.
    pub birthday_delay: Duration,
    pub enable_symmetric_birthday: bool,
    /// Must be `true` (negotiated via Control Protocol v4 `WAN_P2P_SYMMETRIC_V2`) before Phase-2
    /// `UBH2` traversal may activate. Defaults to `false` (fail-closed for legacy v0.3.x peers).
    pub peer_supports_symmetric_v2: bool,
    /// Confidential TLS 1.3 exporter secret from the live relay session (independent of Phase-1
    /// `punch_token`). Phase-2 `UBH2` fails closed whenever this is `None`.
    pub symmetric_v2_secret: Option<P2pV2Secret>,
    /// Relay-attested remote IPv4 address observed on the control plane; Phase-2 scheduled probes
    /// AND reactive receive handling accept ONLY this independently verified IPv4.
    pub verified_peer_ipv4: Option<Ipv4Addr>,
    pub birthday_socket_count: usize,
    pub birthday_spray_count: usize,
    /// Must remain `false` in production (never spray private/loopback subnets); tests may set `true`.
    pub allow_non_public_birthday: bool,
    /// Optional `(min_port, max_port)` override for deterministic symmetric NAT simulation tests.
    pub birthday_port_range: Option<(u16, u16)>,
}

impl Default for P2pPunchOptions {
    fn default() -> Self {
        Self {
            overall_timeout: Duration::from_secs(4),
            attempt_id: 0,
            ipv6_head_start: DEFAULT_IPV6_HEAD_START,
            birthday_delay: DEFAULT_BIRTHDAY_DELAY,
            enable_symmetric_birthday: true,
            peer_supports_symmetric_v2: false,
            symmetric_v2_secret: None,
            verified_peer_ipv4: None,
            birthday_socket_count: DEFAULT_BIRTHDAY_SOCKETS,
            birthday_spray_count: DEFAULT_BIRTHDAY_SPRAY_PACKETS,
            allow_non_public_birthday: false,
            birthday_port_range: None,
        }
    }
}

/// Privacy-safe summary of a prepared [`P2pPathBundle`] for diagnostics and bundle export.
///
/// Never includes secret tokens, raw socket handles, or credentials.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct P2pBundleTelemetry {
    pub nat_profile: NatProfile,
    pub local_v6_candidates: usize,
    pub local_v4_candidates: usize,
    pub local_candidate_origins: Vec<CandidateOrigin>,
}

/// Prepared dual-stack P2P socket bundle, uniquely-owned gateway port mapping, NAT profile, and
/// ranked candidates.
///
/// Dropping an unconsumed bundle automatically releases its [`OwnedPortMapping`] asynchronously
/// without blocking or taking locks.
#[derive(Debug)]
pub struct P2pPathBundle {
    pub v4_socket: Option<UdpSocket>,
    pub v6_socket: Option<UdpSocket>,
    port_mapping: Option<OwnedPortMapping>,
    pub punch_token: [u8; 16],
    pub candidates: Vec<P2pCandidate>,
    pub nat_profile: NatProfile,
    /// Physical local IPv4 used when bypassing a proxy TUN adapter (reused by birthday sockets).
    physical_bind_ipv4: Option<Ipv4Addr>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WinningSocketKind {
    Ipv6,
    PrimaryV4,
    BirthdayPoolV4,
}

#[derive(Debug)]
struct ReadySocket {
    socket: UdpSocket,
    peer_addr: SocketAddr,
    kind: WinningSocketKind,
    initial_datagram: Option<Bytes>,
    v2_state: Option<Ubh2SocketState>,
}

#[derive(Debug, Clone)]
struct Ubh2SocketState {
    auth: Ubh2Auth,
    reactive_budget: Arc<AtomicUsize>,
}

fn finalize_punched_path(
    ready: ReadySocket,
    punch_token: [u8; 16],
    punch_rtt: Duration,
    mut port_mapping: Option<OwnedPortMapping>,
) -> PunchedPath {
    let path_kind = direct_path_kind_for(ready.peer_addr);
    let keep_lease = matches!(
        (ready.kind, port_mapping.as_ref().and_then(OwnedPortMapping::lease)),
        (WinningSocketKind::PrimaryV4, Some(lease))
            if path_kind != TransportPathKind::DirectLan && lease.matches_socket(&ready.socket)
    );
    // Dropping `port_mapping` when `!keep_lease` immediately schedules async gateway deletion.
    let retained_lease = if keep_lease {
        port_mapping.take()
    } else {
        drop(port_mapping);
        None
    };
    let strategy = match ready.kind {
        WinningSocketKind::Ipv6 => PunchStrategy::DirectIpv6,
        WinningSocketKind::BirthdayPoolV4 => PunchStrategy::SymmetricBirthdayIpv4,
        WinningSocketKind::PrimaryV4 => {
            if retained_lease.is_some() {
                PunchStrategy::PortMappedIpv4
            } else {
                PunchStrategy::SimultaneousIpv4
            }
        }
    };
    PunchedPath {
        socket: ready.socket,
        peer_addr: ready.peer_addr,
        punch_token,
        path_kind,
        strategy,
        punch_rtt,
        port_mapping: retained_lease,
        initial_datagram: ready.initial_datagram,
        v2_state: ready.v2_state,
    }
}

impl P2pPathBundle {
    /// Returns the active gateway port mapping metadata acquired during bundle preparation, if any.
    pub fn port_mapping(&self) -> Option<&PortMappingLease> {
        self.port_mapping.as_ref().and_then(OwnedPortMapping::lease)
    }

    /// Concurrently prepares dual-stack IPv4 + IPv6 sockets, runs ordered STUN discovery & NAT
    /// mapping classification, and attempts automatic gateway PCP/NAT-PMP/`UPnP` UDP port mapping.
    pub async fn prepare(
        relay_stun_addr: SocketAddr,
        punch_token: [u8; 16],
        opts: &P2pDiscoveryOptions,
    ) -> Result<Self, TransportError> {
        Self::prepare_internal(relay_stun_addr, punch_token, opts, None).await
    }

    #[allow(clippy::too_many_lines)]
    async fn prepare_internal(
        relay_stun_addr: SocketAddr,
        punch_token: [u8; 16],
        opts: &P2pDiscoveryOptions,
        test_port_map_override: Option<OwnedPortMapping>,
    ) -> Result<Self, TransportError> {
        let v4_fut = async {
            if !relay_stun_addr.is_ipv4() {
                return Err(TransportError::Handshake("relay STUN is not IPv4".into()));
            }
            discover_ipv4_path_with_port_map(
                relay_stun_addr,
                opts.stun_timeout,
                opts.enable_port_mapping,
                opts.port_map_timeout,
                &opts.extra_ipv4_aux_stun_servers,
                test_port_map_override,
            )
            .await
        };

        let v6_fut = async {
            if !opts.enable_ipv6 {
                return None;
            }
            discover_ipv6_path(relay_stun_addr, opts).await
        };

        let (v4_res, v6_opt) = tokio::join!(v4_fut, v6_fut);

        let mut candidates: Vec<P2pCandidate> = Vec::with_capacity(MAX_P2P_WIRE_CANDIDATES);
        let mut nat_profile = NatProfile::default();
        let mut v4_socket: Option<UdpSocket> = None;
        let mut v6_socket: Option<UdpSocket> = None;
        let mut port_mapping: Option<OwnedPortMapping> = None;
        let mut physical_bind_ipv4: Option<Ipv4Addr> = None;

        if let Some((sock_v6, v6_cands, v6_stun_rtt)) = v6_opt {
            v6_socket = Some(sock_v6);
            nat_profile.ipv6_available = true;
            if nat_profile.primary_stun_rtt.is_none() {
                nat_profile.primary_stun_rtt = v6_stun_rtt;
            }
            candidates.extend(v6_cands);
        }

        let mut v4_err: Option<TransportError> = None;
        match v4_res {
            Ok(v4) => {
                v4_socket = Some(v4.socket);
                physical_bind_ipv4 = v4.physical_bind_ip;
                nat_profile.bypassed_tun = v4.bypassed_tun;
                nat_profile.primary_stun_rtt = v4.stun_rtt.or(nat_profile.primary_stun_rtt);
                nat_profile.ipv4_behavior = v4.nat_behavior;
                if let Some(owned_lease) = v4.port_mapping {
                    if let Some(lease) = owned_lease.lease() {
                        nat_profile.port_mapped = true;
                        nat_profile.port_map_protocol = Some(lease.protocol);
                    }
                    port_mapping = Some(owned_lease);
                }
                candidates.extend(v4.candidates);
            }
            Err(err) => {
                v4_err = Some(err);
            }
        }

        candidates.sort_by_key(|a| std::cmp::Reverse(a.priority));
        let mut deduped: Vec<P2pCandidate> = Vec::with_capacity(candidates.len());
        for cand in candidates {
            if !deduped.iter().any(|existing| existing.addr == cand.addr) {
                deduped.push(cand);
            }
        }

        if deduped.is_empty() {
            // `port_mapping` drops cleanly here, releasing any mapping automatically.
            return Err(v4_err.unwrap_or_else(|| {
                TransportError::Handshake("no usable IPv4 or IPv6 P2P candidates discovered".into())
            }));
        }

        Ok(Self {
            v4_socket,
            v6_socket,
            port_mapping,
            punch_token,
            candidates: deduped,
            nat_profile,
            physical_bind_ipv4,
        })
    }

    /// Returns ranked wire candidates (`IPv6` + `IPv4`, capped at [`MAX_P2P_WIRE_CANDIDATES`])
    /// suitable for [`unbezel_proto::WanP2pSignal::Offer`] / `Answer`.
    pub fn wire_candidates(&self) -> Vec<SocketAddr> {
        let mut out = Vec::with_capacity(MAX_P2P_WIRE_CANDIDATES);
        let mut v6_count = 0usize;
        let mut v4_count = 0usize;
        for cand in &self.candidates {
            if cand.addr.is_ipv6() {
                if v6_count < 6 && !out.contains(&cand.addr) {
                    out.push(cand.addr);
                    v6_count += 1;
                }
            } else if v4_count < MAX_P2P_CANDIDATES && !out.contains(&cand.addr) {
                out.push(cand.addr);
                v4_count += 1;
            }
            if out.len() >= MAX_P2P_WIRE_CANDIDATES {
                break;
            }
        }
        out
    }

    /// Compact summary of local bound ports for diagnostics logs.
    pub fn local_ports_summary(&self) -> String {
        let mut parts = Vec::with_capacity(2);
        if let Some(ref s6) = self.v6_socket
            && let Ok(addr) = s6.local_addr()
        {
            parts.push(format!("v6:{}", addr.port()));
        }
        if let Some(ref s4) = self.v4_socket
            && let Ok(addr) = s4.local_addr()
        {
            parts.push(format!("v4:{}", addr.port()));
        }
        if parts.is_empty() {
            "-".to_owned()
        } else {
            parts.join("/")
        }
    }

    /// Captures a privacy-safe diagnostic summary of this bundle before it is consumed by punching.
    pub fn telemetry_summary(&self) -> P2pBundleTelemetry {
        let wire = self.wire_candidates();
        let local_v6_candidates = wire.iter().filter(|a| a.is_ipv6()).count();
        let local_v4_candidates = wire.len().saturating_sub(local_v6_candidates);
        let mut local_candidate_origins = Vec::with_capacity(self.candidates.len());
        for cand in &self.candidates {
            if !local_candidate_origins.contains(&cand.origin) {
                local_candidate_origins.push(cand.origin);
            }
        }
        P2pBundleTelemetry {
            nat_profile: self.nat_profile.clone(),
            local_v6_candidates,
            local_v4_candidates,
            local_candidate_origins,
        }
    }

    /// Returns `true` when Phase-2 `UBH2` symmetric birthday traversal is permitted to arm for
    /// this bundle, `remote_candidates`, and `opts`.
    pub fn is_symmetric_v2_eligible(
        &self,
        remote_candidates: &[SocketAddr],
        opts: &P2pPunchOptions,
    ) -> bool {
        let remote_v4 = sanitize_p2p_candidates(remote_candidates, true);
        select_verified_birthday_target(&self.nat_profile, &remote_v4, opts).is_some()
    }

    /// Races all available address families (`IPv6` + continuous `IPv4`, with gated Phase-2 `UBH2`
    /// symmetric traversal) and returns the winning [`PunchedPath`].
    ///
    /// Cancellation-safe: `port_mapping` stays wrapped in [`OwnedPortMapping`] across every `.await`,
    /// releasing any gateway lease automatically if this future is cancelled or fails.
    ///
    /// Prefer [`QuicNode::establish_direct_p2p`] for full dual-stack Initiator QUIC fallback and
    /// concurrent QUIC-verified Responder racing.
    #[allow(clippy::too_many_lines)]
    pub async fn race_punch(
        mut self,
        remote_candidates: &[SocketAddr],
        role: PunchRole,
        opts: &P2pPunchOptions,
    ) -> Result<PunchedPath, TransportError> {
        let started = Instant::now();
        let remote_v6 = sanitize_p2p_candidates(remote_candidates, false);
        let remote_v4 = sanitize_p2p_candidates(remote_candidates, true);

        let v6_sock = self.v6_socket.take().filter(|_| !remote_v6.is_empty());
        let v4_sock = self.v4_socket.take().filter(|_| !remote_v4.is_empty());
        // Owned RAII guard: automatically releases gateway lease on cancellation or error.
        let port_mapping = self.port_mapping.take();
        let punch_token = self.punch_token;
        let nat_profile = self.nat_profile.clone();
        let physical_bind_ipv4 = self.physical_bind_ipv4;

        let birthday_target = select_verified_birthday_target(&nat_profile, &remote_v4, opts);

        match (v6_sock, v4_sock) {
            (None, None) => Err(TransportError::Handshake(
                "no valid P2P candidate addresses to punch".into(),
            )),
            (Some(s6), None) => {
                let policy = if role == PunchRole::Responder {
                    CommitPolicy::WaitForQuicInitial
                } else {
                    CommitPolicy::OnAckOrInitial {
                        accept_initial: false,
                    }
                };
                let ready = punch_ubhp_owned(
                    s6,
                    &remote_v6,
                    punch_token,
                    opts.overall_timeout,
                    WinningSocketKind::Ipv6,
                    policy,
                )
                .await?;
                Ok(finalize_punched_path(
                    ready,
                    punch_token,
                    started.elapsed(),
                    port_mapping,
                ))
            }
            (None, Some(s4)) => {
                let policy = if role == PunchRole::Responder {
                    CommitPolicy::WaitForQuicInitial
                } else {
                    CommitPolicy::OnAckOrInitial {
                        accept_initial: false,
                    }
                };
                let ready = punch_ipv4_continuous(
                    s4,
                    &remote_v4,
                    punch_token,
                    role,
                    policy,
                    physical_bind_ipv4,
                    birthday_target,
                    opts,
                )
                .await?;
                Ok(finalize_punched_path(
                    ready,
                    punch_token,
                    started.elapsed(),
                    port_mapping,
                ))
            }
            (Some(s6), Some(s4)) => match role {
                PunchRole::Responder => {
                    let responder_timeout = opts
                        .overall_timeout
                        .saturating_add(RESPONDER_QUIC_COMMIT_GRACE);
                    let mut responder_opts = opts.clone();
                    responder_opts.overall_timeout = responder_timeout;

                    let v6_fut = punch_ubhp_owned(
                        s6,
                        &remote_v6,
                        punch_token,
                        responder_timeout,
                        WinningSocketKind::Ipv6,
                        CommitPolicy::WaitForQuicInitial,
                    );
                    let v4_fut = punch_ipv4_continuous(
                        s4,
                        &remote_v4,
                        punch_token,
                        PunchRole::Responder,
                        CommitPolicy::WaitForQuicInitial,
                        physical_bind_ipv4,
                        birthday_target,
                        &responder_opts,
                    );

                    tokio::pin!(v6_fut);
                    tokio::pin!(v4_fut);
                    let mut v6_done = false;
                    let mut v4_done = false;
                    let mut last_err: Option<TransportError> = None;

                    while !v6_done || !v4_done {
                        tokio::select! {
                            res = &mut v6_fut, if !v6_done => {
                                v6_done = true;
                                match res {
                                    Ok(r) => {
                                        return Ok(finalize_punched_path(
                                            r,
                                            punch_token,
                                            started.elapsed(),
                                            port_mapping,
                                        ));
                                    }
                                    Err(e) => last_err = Some(e),
                                }
                            }
                            res = &mut v4_fut, if !v4_done => {
                                v4_done = true;
                                match res {
                                    Ok(r) => {
                                        return Ok(finalize_punched_path(
                                            r,
                                            punch_token,
                                            started.elapsed(),
                                            port_mapping,
                                        ));
                                    }
                                    Err(e) => last_err = Some(e),
                                }
                            }
                        }
                    }
                    Err(last_err.unwrap_or_else(|| {
                        TransportError::Handshake(
                            "dual-stack P2P UDP hole-punching timed out".into(),
                        )
                    }))
                }
                PunchRole::Initiator => {
                    let v6_fut = punch_ubhp_owned(
                        s6,
                        &remote_v6,
                        punch_token,
                        opts.overall_timeout,
                        WinningSocketKind::Ipv6,
                        CommitPolicy::OnAckOrInitial {
                            accept_initial: false,
                        },
                    );
                    let v4_fut = punch_ipv4_continuous(
                        s4,
                        &remote_v4,
                        punch_token,
                        PunchRole::Initiator,
                        CommitPolicy::OnAckOrInitial {
                            accept_initial: false,
                        },
                        physical_bind_ipv4,
                        birthday_target,
                        opts,
                    );

                    tokio::pin!(v6_fut);
                    tokio::pin!(v4_fut);
                    let mut v6_done = false;
                    let mut v4_done = false;
                    let mut v4_winner: Option<ReadySocket> = None;
                    let mut v4_grace_deadline: Option<TokioInstant> = None;
                    let mut last_err: Option<TransportError> = None;
                    let ack_pkt = encode_p2p_punch_packet(PUNCH_OP_ACK, punch_token);

                    loop {
                        if let Some(deadline) = v4_grace_deadline {
                            if v6_done || TokioInstant::now() >= deadline {
                                let w = v4_winner.take().ok_or_else(|| {
                                    TransportError::Handshake("missing IPv4 punch winner".into())
                                })?;
                                return Ok(finalize_punched_path(
                                    w,
                                    punch_token,
                                    started.elapsed(),
                                    port_mapping,
                                ));
                            }
                            let rem = deadline.saturating_duration_since(TokioInstant::now());
                            let tick = rem.min(PUNCH_BLAST_INTERVAL);
                            tokio::select! {
                                res = &mut v6_fut, if !v6_done => {
                                    v6_done = true;
                                    match res {
                                        Ok(r) => {
                                            return Ok(finalize_punched_path(
                                                r,
                                                punch_token,
                                                started.elapsed(),
                                                port_mapping,
                                            ));
                                        }
                                        Err(e) => last_err = Some(e),
                                    }
                                }
                                () = tokio::time::sleep(tick) => {
                                    if let Some(ref w) = v4_winner
                                        && w.kind == WinningSocketKind::PrimaryV4
                                    {
                                        let _ = w.socket.send_to(&ack_pkt, w.peer_addr);
                                    }
                                }
                            }
                            continue;
                        }

                        if v6_done && v4_done {
                            return Err(last_err.unwrap_or_else(|| {
                                TransportError::Handshake(
                                    "dual-stack P2P UDP hole-punching timed out".into(),
                                )
                            }));
                        }

                        tokio::select! {
                            res = &mut v6_fut, if !v6_done => {
                                v6_done = true;
                                match res {
                                    Ok(r) => {
                                        return Ok(finalize_punched_path(
                                            r,
                                            punch_token,
                                            started.elapsed(),
                                            port_mapping,
                                        ));
                                    }
                                    Err(e) => last_err = Some(e),
                                }
                            }
                            res = &mut v4_fut, if !v4_done => {
                                v4_done = true;
                                match res {
                                    Ok(r) => {
                                        if v6_done || opts.ipv6_head_start.is_zero() {
                                            return Ok(finalize_punched_path(
                                                r,
                                                punch_token,
                                                started.elapsed(),
                                                port_mapping,
                                            ));
                                        }
                                        v4_winner = Some(r);
                                        v4_grace_deadline =
                                            Some(TokioInstant::now() + opts.ipv6_head_start);
                                    }
                                    Err(e) => last_err = Some(e),
                                }
                            }
                        }
                    }
                }
            },
        }
    }
}

/// Verified bidirectional direct UDP path returned by [`P2pPathBundle::race_punch`], ready to hand
/// straight into [`QuicNode::resume_via_punched_path`] or future seamless path migration.
///
/// Dropping an unconsumed [`PunchedPath`] automatically schedules lock-free asynchronous cleanup
/// of any owned gateway port mapping.
#[derive(Debug)]
pub struct PunchedPath {
    pub socket: UdpSocket,
    pub peer_addr: SocketAddr,
    pub punch_token: [u8; 16],
    pub path_kind: TransportPathKind,
    pub strategy: PunchStrategy,
    pub punch_rtt: Duration,
    port_mapping: Option<OwnedPortMapping>,
    initial_datagram: Option<Bytes>,
    v2_state: Option<Ubh2SocketState>,
}

impl PunchedPath {
    /// Returns the active gateway port mapping attached to this punched path, if any.
    pub fn port_mapping(&self) -> Option<&PortMappingLease> {
        self.port_mapping.as_ref().and_then(OwnedPortMapping::lease)
    }
}

const fn max_udp_payload_for(addr: SocketAddr) -> usize {
    match addr {
        SocketAddr::V4(_) => MAX_UDP_PAYLOAD_IPV4,
        SocketAddr::V6(_) => MAX_UDP_PAYLOAD_IPV6,
    }
}

const fn direct_path_kind_for(addr: SocketAddr) -> TransportPathKind {
    match addr.ip() {
        IpAddr::V4(ip) => {
            let oct = ip.octets();
            if ip.is_loopback()
                || ip.is_private()
                || ip.is_link_local()
                || (oct[0] == 100 && (oct[1] & 0b1100_0000) == 64)
            {
                TransportPathKind::DirectLan
            } else {
                TransportPathKind::DirectWanIpv4
            }
        }
        IpAddr::V6(ip) => {
            if ip.is_loopback() || ip.is_unique_local() || ip.is_unicast_link_local() {
                TransportPathKind::DirectLan
            } else {
                TransportPathKind::DirectWanIpv6
            }
        }
    }
}

/// Generates a cryptographically secure 128-bit `UBHP` hole-punch authentication token.
pub fn generate_p2p_punch_token() -> Result<[u8; 16], TransportError> {
    let mut token = [0u8; 16];
    SystemRandom::new()
        .fill(&mut token)
        .map_err(|_| TransportError::Handshake("system entropy unavailable".into()))?;
    Ok(token)
}

/// Encodes a 24-byte authenticated `UBHP` hole-punch packet.
#[inline]
pub fn encode_p2p_punch_packet(op: u8, token: [u8; 16]) -> [u8; PUNCH_PACKET_LEN] {
    let mut out = [0u8; PUNCH_PACKET_LEN];
    out[0..4].copy_from_slice(&PUNCH_MAGIC);
    out[4] = op;
    out[8..24].copy_from_slice(&token);
    out
}

/// Decodes and authenticates a 24-byte `UBHP` hole-punch packet in constant time.
#[inline]
pub fn decode_p2p_punch_packet(packet: &[u8], expected_token: [u8; 16]) -> Option<u8> {
    if packet.len() != PUNCH_PACKET_LEN || packet[0..4] != PUNCH_MAGIC {
        return None;
    }
    let op = packet[4];
    if op != PUNCH_OP_PROBE && op != PUNCH_OP_ACK {
        return None;
    }
    let wire_token: &[u8; 16] = packet[8..24].try_into().ok()?;
    ct_eq_16(wire_token, &expected_token).then_some(op)
}

/// Validates RFC 9000 §14.1 / §17.2.2 (QUIC v1) or RFC 9369 (QUIC v2) Initial datagram framing
/// and size bounds (`1200..=max_payload`).
#[inline]
pub(crate) fn is_valid_quic_initial(pkt: &[u8], max_payload: usize) -> bool {
    if pkt.len() < QUIC_MIN_INITIAL_DATAGRAM_LEN || pkt.len() > max_payload {
        return false;
    }
    let version = u32::from_be_bytes([pkt[1], pkt[2], pkt[3], pkt[4]]);
    let valid_initial_type = match version {
        0x0000_0001 => (pkt[0] & 0xF0) == 0xC0, // QUIC v1 Initial
        0x6b33_43cf => (pkt[0] & 0xF0) == 0xD0, // QUIC v2 Initial
        _ => false,
    };
    if !valid_initial_type {
        return false;
    }
    let dcid_len = usize::from(pkt[5]);
    if dcid_len > 20 || 6 + dcid_len >= pkt.len() {
        return false;
    }
    let scid_len = usize::from(pkt[6 + dcid_len]);
    scid_len <= 20 && 7 + dcid_len + scid_len < pkt.len()
}

/// Binds an ephemeral local UDP socket matching the address family of `stun_server`.
pub fn bind_p2p_udp_socket(stun_server: SocketAddr) -> io::Result<UdpSocket> {
    let bind_addr = match stun_server {
        SocketAddr::V4(_) => SocketAddr::from((Ipv4Addr::UNSPECIFIED, 0)),
        SocketAddr::V6(_) => SocketAddr::from((Ipv6Addr::UNSPECIFIED, 0)),
    };
    UdpSocket::bind(bind_addr)
}

/// Binds a P2P UDP socket and performs STUN candidate discovery, automatically bypassing active
/// local proxy TUN adapters (`198.18.0.0/15`, e.g. Clash/Mihomo TUN).
pub async fn bind_and_discover_wan_udp_candidates(
    stun_server: SocketAddr,
    overall_timeout: Duration,
) -> Result<(UdpSocket, WanP2pCandidates), TransportError> {
    let started = Instant::now();
    let is_public_v4 = matches!(stun_server.ip(), IpAddr::V4(v4) if is_public_ipv4(v4));
    if is_public_v4
        && let Some(phys_ip) = crate::discovery::detect_physical_wan_ipv4_if_tun_active()
        && let Ok(phys_sock) = UdpSocket::bind(SocketAddr::from((phys_ip, 0)))
    {
        let probe_timeout = overall_timeout.min(Duration::from_millis(1200));
        if let Ok(mut discovered) =
            discover_wan_udp_candidates(&phys_sock, stun_server, probe_timeout).await
        {
            discovered.bypassed_tun = true;
            return Ok((phys_sock, discovered));
        }
    }

    let remaining = overall_timeout
        .saturating_sub(started.elapsed())
        .max(Duration::from_millis(800));
    let socket = bind_p2p_udp_socket(stun_server)?;
    let discovered = discover_wan_udp_candidates(&socket, stun_server, remaining).await?;
    Ok((socket, discovered))
}

struct PreparedIpv4Path {
    socket: UdpSocket,
    physical_bind_ip: Option<Ipv4Addr>,
    bypassed_tun: bool,
    stun_rtt: Option<Duration>,
    nat_behavior: NatMappingBehavior,
    port_mapping: Option<OwnedPortMapping>,
    candidates: Vec<P2pCandidate>,
}

#[allow(clippy::too_many_lines)]
async fn discover_ipv4_path_with_port_map(
    stun_server: SocketAddr,
    overall_timeout: Duration,
    enable_port_mapping: bool,
    port_map_timeout: Duration,
    extra_aux_stun_servers: &[SocketAddr],
    test_port_map_override: Option<OwnedPortMapping>,
) -> Result<PreparedIpv4Path, TransportError> {
    let started = Instant::now();
    let is_public_v4 = matches!(stun_server.ip(), IpAddr::V4(v4) if is_public_ipv4(v4));

    let try_on_socket = |sock: UdpSocket,
                         explicit_bind_ip: Option<Ipv4Addr>,
                         bypassed_tun: bool,
                         budget: Duration,
                         override_lease: Option<OwnedPortMapping>| async move {
        let local_port = sock.local_addr()?.port();
        let stun_fut = async {
            if extra_aux_stun_servers.is_empty() {
                discover_wan_udp_candidates(&sock, stun_server, budget).await
            } else {
                discover_wan_udp_candidates_with_aux(
                    &sock,
                    stun_server,
                    extra_aux_stun_servers,
                    budget,
                )
                .await
            }
        };
        let map_fut = async {
            if let Some(owned) = override_lease {
                return Some(owned);
            }
            if enable_port_mapping && is_public_v4 {
                // Uses the OS route-associated local IPv4 for the default gateway (or verifies
                // `explicit_bind_ip` matches that route) so multihomed hosts never map an
                // unrelated interface such as Thunderbolt Bridge.
                try_map_udp_port_owned(explicit_bind_ip, local_port, port_map_timeout.min(budget))
                    .await
            } else {
                None
            }
        };
        let (stun_res, owned_lease) = tokio::join!(stun_fut, map_fut);

        match (stun_res, owned_lease) {
            (Ok(mut discovered), owned_lease) => {
                discovered.bypassed_tun = bypassed_tun;
                let has_lease = owned_lease
                    .as_ref()
                    .and_then(OwnedPortMapping::lease)
                    .is_some();

                let nat_behavior = if has_lease {
                    NatMappingBehavior::EndpointIndependent
                } else {
                    discovered.nat_behavior
                };

                let mut cands = Vec::with_capacity(MAX_P2P_CANDIDATES + 2);
                if let Some(l) = owned_lease.as_ref().and_then(OwnedPortMapping::lease) {
                    cands.push(P2pCandidate::new(
                        l.external_addr,
                        CandidateOrigin::PortMappedIpv4,
                    ));
                }
                if let Some(direct) = discovered.direct_reflexive {
                    cands.push(P2pCandidate::new(direct, CandidateOrigin::StunDirectIpv4));
                }
                cands.push(P2pCandidate::new(
                    discovered.reflexive,
                    CandidateOrigin::StunPrimaryIpv4,
                ));

                if let NatMappingBehavior::SequentialSymmetric { stride } = nat_behavior {
                    let base = discovered.prediction_base.unwrap_or(discovered.reflexive);
                    if let IpAddr::V4(ip) = base.ip() {
                        for step in [1i32, 2i32] {
                            let next_port = i32::from(base.port()) + stride * step;
                            if let Ok(port) = u16::try_from(next_port)
                                && port >= 1024
                            {
                                cands.push(P2pCandidate::new(
                                    SocketAddr::new(IpAddr::V4(ip), port),
                                    CandidateOrigin::PredictedSymmetricIpv4,
                                ));
                            }
                        }
                    }
                }

                if local_port != 0
                    && discovered.reflexive.port() != local_port
                    && !discovered.reflexive.ip().is_loopback()
                {
                    cands.push(P2pCandidate::new(
                        SocketAddr::new(discovered.reflexive.ip(), local_port),
                        CandidateOrigin::LocalPortFallbackIpv4,
                    ));
                }

                if !discovered.reflexive.ip().is_loopback() && local_port != 0 {
                    for ip in crate::discovery::detect_all_candidate_ipv4s()
                        .into_iter()
                        .take(4)
                    {
                        cands.push(P2pCandidate::new(
                            SocketAddr::new(IpAddr::V4(ip), local_port),
                            CandidateOrigin::LanShortcut,
                        ));
                    }
                }

                Ok(PreparedIpv4Path {
                    socket: sock,
                    physical_bind_ip: explicit_bind_ip,
                    bypassed_tun,
                    stun_rtt: Some(discovered.stun_rtt),
                    nat_behavior,
                    port_mapping: owned_lease,
                    candidates: cands,
                })
            }
            (Err(_), Some(owned_lease)) => {
                let Some(ext_addr) = owned_lease.lease().map(|l| l.external_addr) else {
                    return Err(TransportError::Handshake("empty port mapping lease".into()));
                };
                let mut cands = Vec::with_capacity(6);
                cands.push(P2pCandidate::new(ext_addr, CandidateOrigin::PortMappedIpv4));
                if !ext_addr.ip().is_loopback() && local_port != 0 {
                    for ip in crate::discovery::detect_all_candidate_ipv4s()
                        .into_iter()
                        .take(4)
                    {
                        cands.push(P2pCandidate::new(
                            SocketAddr::new(IpAddr::V4(ip), local_port),
                            CandidateOrigin::LanShortcut,
                        ));
                    }
                }
                Ok(PreparedIpv4Path {
                    socket: sock,
                    physical_bind_ip: explicit_bind_ip,
                    bypassed_tun,
                    stun_rtt: None,
                    nat_behavior: NatMappingBehavior::EndpointIndependent,
                    port_mapping: Some(owned_lease),
                    candidates: cands,
                })
            }
            (Err(err), None) => Err(err),
        }
    };

    if is_public_v4
        && test_port_map_override.is_none()
        && let Some(phys_ip) = crate::discovery::detect_physical_wan_ipv4_if_tun_active()
        && let Ok(phys_sock) = UdpSocket::bind(SocketAddr::from((phys_ip, 0)))
    {
        let probe_timeout = overall_timeout.min(Duration::from_millis(1200));
        if let Ok(prepared) =
            try_on_socket(phys_sock, Some(phys_ip), true, probe_timeout, None).await
        {
            return Ok(prepared);
        }
    }

    let remaining = overall_timeout
        .saturating_sub(started.elapsed())
        .max(Duration::from_millis(800));
    let socket = bind_p2p_udp_socket(stun_server)?;
    try_on_socket(socket, None, false, remaining, test_port_map_override).await
}

async fn discover_ipv6_path(
    relay_stun_addr: SocketAddr,
    opts: &P2pDiscoveryOptions,
) -> Option<(UdpSocket, Vec<P2pCandidate>, Option<Duration>)> {
    let has_relay_v6 = relay_stun_addr.is_ipv6();
    let has_extra_stun_v6 = opts.extra_ipv6_stun_servers.iter().any(SocketAddr::is_ipv6);
    if relay_stun_addr.ip().is_loopback()
        && !has_relay_v6
        && !has_extra_stun_v6
        && opts.extra_ipv6_local_addrs.is_empty()
    {
        return None;
    }
    let local_v6s = if opts.extra_ipv6_local_addrs.is_empty() {
        crate::discovery::detect_all_candidate_ipv6s()
    } else {
        opts.extra_ipv6_local_addrs.clone()
    };
    if !has_relay_v6 && !has_extra_stun_v6 && local_v6s.is_empty() {
        return None;
    }

    let sock = UdpSocket::bind(SocketAddr::from((Ipv6Addr::UNSPECIFIED, 0))).ok()?;
    let local_port = sock.local_addr().ok()?.port();
    if local_port == 0 {
        return None;
    }

    let mut cands: Vec<P2pCandidate> = Vec::with_capacity(6);
    let mut stun_rtt: Option<Duration> = None;

    let mut v6_stun_targets: Vec<SocketAddr> = Vec::new();
    if has_relay_v6 {
        v6_stun_targets.push(relay_stun_addr);
    }
    for &srv in &opts.extra_ipv6_stun_servers {
        if srv.is_ipv6() && !v6_stun_targets.contains(&srv) {
            v6_stun_targets.push(srv);
        }
    }
    if v6_stun_targets.is_empty()
        && local_v6s
            .iter()
            .any(|ip| crate::discovery::is_global_unicast_ipv6(*ip))
    {
        v6_stun_targets = resolve_aux_direct_stun_v6_addrs().await;
    }

    if let Some((reflexive_v6, rtt)) = probe_ipv6_stun(
        &sock,
        &v6_stun_targets,
        if has_relay_v6 {
            opts.stun_timeout
        } else {
            IPV6_STUN_GRACE.min(opts.stun_timeout)
        },
    )
    .await
    {
        stun_rtt = Some(rtt);
        cands.push(P2pCandidate::new(reflexive_v6, CandidateOrigin::StunIpv6));
    }

    for (idx, v6) in local_v6s.into_iter().take(4).enumerate() {
        let addr = SocketAddr::new(IpAddr::V6(v6), local_port);
        if is_valid_candidate(addr, false) {
            let origin = if crate::discovery::is_global_unicast_ipv6(v6) || v6.is_loopback() {
                CandidateOrigin::HostIpv6
            } else {
                CandidateOrigin::LanShortcut
            };
            let priority = origin.base_priority().saturating_sub(idx as u16);
            cands.push(P2pCandidate::with_priority(addr, origin, priority));
        }
    }

    if cands.is_empty() {
        return None;
    }
    Some((sock, cands, stun_rtt))
}

async fn resolve_aux_direct_stun_v6_addrs() -> Vec<SocketAddr> {
    let mut out = Vec::with_capacity(2);
    for &(host, port) in AUX_DIRECT_STUN_HOSTS {
        if out.len() >= 2 {
            break;
        }
        if let Ok(Ok(addrs)) = timeout(
            Duration::from_millis(200),
            tokio::net::lookup_host((host, port)),
        )
        .await
        {
            for addr in addrs {
                if let IpAddr::V6(v6) = addr.ip()
                    && crate::discovery::is_global_unicast_ipv6(v6)
                {
                    let sa = SocketAddr::new(IpAddr::V6(v6), port);
                    if !out.contains(&sa) {
                        out.push(sa);
                    }
                    break;
                }
            }
        }
    }
    out
}

async fn probe_ipv6_stun(
    socket: &UdpSocket,
    servers: &[SocketAddr],
    overall_timeout: Duration,
) -> Option<(SocketAddr, Duration)> {
    if servers.is_empty() {
        return None;
    }
    let cloned = socket.try_clone().ok()?;
    cloned.set_nonblocking(true).ok()?;
    let sock = TokioUdpSocket::from_std(cloned).ok()?;

    let rng = SystemRandom::new();
    let mut queries: Vec<(SocketAddr, [u8; 12], [u8; 20])> = Vec::with_capacity(servers.len());
    for &srv in servers {
        if srv.is_ipv6() {
            let mut tx_id = [0u8; 12];
            if rng.fill(&mut tx_id).is_ok() {
                queries.push((srv, tx_id, encode_stun_binding_request(tx_id)));
            }
        }
    }
    if queries.is_empty() {
        return None;
    }

    let started = Instant::now();
    let deadline = TokioInstant::now() + overall_timeout.max(Duration::from_millis(80));
    let mut rx_buf = [0u8; 256];
    while TokioInstant::now() < deadline {
        for (srv, _, req) in &queries {
            let _ = sock.send_to(req, *srv).await;
        }
        let wait_until = (TokioInstant::now() + STUN_RETRY_INTERVAL).min(deadline);
        while TokioInstant::now() < wait_until {
            let rem = wait_until.saturating_duration_since(TokioInstant::now());
            match timeout(rem, sock.recv_from(&mut rx_buf)).await {
                Ok(Ok((n, src))) => {
                    for (srv, tx_id, _) in &queries {
                        if src == *srv
                            && let Some(mapped) = decode_stun_binding_response(&rx_buf[..n], *tx_id)
                            && is_valid_candidate(mapped, false)
                        {
                            return Some((mapped, started.elapsed()));
                        }
                    }
                }
                Ok(Err(e))
                    if matches!(
                        e.kind(),
                        io::ErrorKind::Interrupted
                            | io::ErrorKind::ConnectionReset
                            | io::ErrorKind::ConnectionRefused
                    ) => {}
                _ => break,
            }
        }
    }
    None
}

const fn is_tun_fake_ipv4(ip: Ipv4Addr) -> bool {
    let [a, b, ..] = ip.octets();
    a == 198 && (b == 18 || b == 19)
}

const fn is_public_ipv4(ip: Ipv4Addr) -> bool {
    let [a, b, ..] = ip.octets();
    !ip.is_loopback()
        && !ip.is_unspecified()
        && !ip.is_private()
        && !ip.is_link_local()
        && !ip.is_multicast()
        && !ip.is_broadcast()
        && !ip.is_documentation()
        && !is_tun_fake_ipv4(ip)
        && !(a == 100 && (b & 0xC0) == 64)
}

fn encode_dns_a_query(host: &str, tx_id: u16) -> Option<Vec<u8>> {
    let mut pkt = Vec::with_capacity(64);
    pkt.extend_from_slice(&tx_id.to_be_bytes());
    pkt.extend_from_slice(&[0x01, 0x00]);
    pkt.extend_from_slice(&[0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00]);
    for label in host.split('.') {
        if label.is_empty() || label.len() > 63 || !label.is_ascii() {
            return None;
        }
        pkt.push(label.len() as u8);
        pkt.extend_from_slice(label.as_bytes());
    }
    pkt.push(0);
    pkt.extend_from_slice(&[0x00, 0x01, 0x00, 0x01]);
    Some(pkt)
}

fn skip_dns_name(buf: &[u8], mut offset: usize) -> Option<usize> {
    let mut steps = 0_usize;
    loop {
        if offset >= buf.len() || steps >= 64 {
            return None;
        }
        steps += 1;
        let len = buf[offset];
        if len == 0 {
            return Some(offset + 1);
        }
        if (len & 0xC0) == 0xC0 {
            return (offset + 2 <= buf.len()).then_some(offset + 2);
        }
        if (len & 0xC0) != 0 {
            return None;
        }
        offset = offset.checked_add(1 + usize::from(len))?;
    }
}

/// Parses a DNS `A` response packet matching `expected_tx_id`.
pub fn parse_dns_a_response(buf: &[u8], expected_tx_id: u16) -> Vec<Ipv4Addr> {
    if buf.len() < 12 {
        return Vec::new();
    }
    let tx_id = u16::from_be_bytes([buf[0], buf[1]]);
    let flags = u16::from_be_bytes([buf[2], buf[3]]);
    if tx_id != expected_tx_id || (flags & 0x8000) == 0 || (flags & 0x000F) != 0 {
        return Vec::new();
    }
    let qdcount = u16::from_be_bytes([buf[4], buf[5]]);
    let ancount = u16::from_be_bytes([buf[6], buf[7]]);
    let mut off = 12_usize;
    for _ in 0..qdcount {
        let Some(next) = skip_dns_name(buf, off) else {
            return Vec::new();
        };
        off = match next.checked_add(4) {
            Some(v) if v <= buf.len() => v,
            _ => return Vec::new(),
        };
    }
    let mut ips = Vec::new();
    for _ in 0..ancount {
        let Some(next) = skip_dns_name(buf, off) else {
            break;
        };
        let Some(hdr_end) = next.checked_add(10) else {
            break;
        };
        if hdr_end > buf.len() {
            break;
        }
        let rtype = u16::from_be_bytes([buf[next], buf[next + 1]]);
        let rclass = u16::from_be_bytes([buf[next + 2], buf[next + 3]]);
        let rdlen = usize::from(u16::from_be_bytes([buf[next + 8], buf[next + 9]]));
        let Some(rdata_end) = hdr_end.checked_add(rdlen) else {
            break;
        };
        if rdata_end > buf.len() {
            break;
        }
        if rtype == 1 && rclass == 1 && rdlen == 4 {
            let ip = Ipv4Addr::new(
                buf[hdr_end],
                buf[hdr_end + 1],
                buf[hdr_end + 2],
                buf[hdr_end + 3],
            );
            if is_public_ipv4(ip) && !ips.contains(&ip) {
                ips.push(ip);
            }
        }
        off = rdata_end;
    }
    ips
}

async fn resolve_dns_a_direct(host: &str, bind_ip: Ipv4Addr) -> Option<Ipv4Addr> {
    let mut id_bytes = [0u8; 2];
    SystemRandom::new().fill(&mut id_bytes).ok()?;
    let tx_id = u16::from_be_bytes(id_bytes);
    let query = encode_dns_a_query(host, tx_id)?;
    let sock = TokioUdpSocket::bind(SocketAddr::from((bind_ip, 0)))
        .await
        .ok()?;
    for &server in FAKE_IP_BYPASS_DNS_SERVERS {
        let _ = sock.send_to(&query, server).await;
    }
    let deadline = TokioInstant::now() + AUX_DNS_TIMEOUT;
    let mut buf = [0u8; 512];
    while TokioInstant::now() < deadline {
        let rem = deadline.saturating_duration_since(TokioInstant::now());
        match timeout(rem, sock.recv_from(&mut buf)).await {
            Ok(Ok((n, src))) if FAKE_IP_BYPASS_DNS_SERVERS.contains(&src) => {
                if let Some(ip) = parse_dns_a_response(&buf[..n], tx_id).into_iter().next() {
                    return Some(ip);
                }
            }
            Ok(Ok(_)) => {}
            _ => break,
        }
    }
    None
}

async fn resolve_aux_direct_stun_addrs(bind_ip: Ipv4Addr) -> Vec<SocketAddr> {
    let mut resolved = Vec::with_capacity(2);
    let mut saw_fake_ip = false;
    for &(host, port) in AUX_DIRECT_STUN_HOSTS {
        if resolved.len() >= 2 {
            break;
        }
        if let Ok(Ok(addrs)) = timeout(AUX_DNS_TIMEOUT, tokio::net::lookup_host((host, port))).await
        {
            for addr in addrs {
                if let IpAddr::V4(v4) = addr.ip() {
                    if is_tun_fake_ipv4(v4) {
                        saw_fake_ip = true;
                        continue;
                    }
                    if is_public_ipv4(v4) {
                        let sa = SocketAddr::new(IpAddr::V4(v4), port);
                        if !resolved.contains(&sa) {
                            resolved.push(sa);
                        }
                        break;
                    }
                }
            }
        }
    }
    if resolved.is_empty() && saw_fake_ip {
        for &(host, port) in AUX_DIRECT_STUN_HOSTS.iter().take(2) {
            if let Some(ip) = resolve_dns_a_direct(host, bind_ip).await {
                let sa = SocketAddr::new(IpAddr::V4(ip), port);
                if !resolved.contains(&sa) {
                    resolved.push(sa);
                }
            }
        }
    }
    resolved
}

fn is_valid_candidate(addr: SocketAddr, is_v4: bool) -> bool {
    if addr.port() == 0 {
        return false;
    }
    match addr.ip() {
        IpAddr::V4(ip) => {
            is_v4 && !ip.is_unspecified() && !ip.is_multicast() && !ip.is_broadcast()
        }
        IpAddr::V6(ip) => {
            !is_v4
                && !ip.is_unspecified()
                && !ip.is_multicast()
                && !ip.is_unicast_link_local()
                && ip.to_ipv4_mapped().is_none()
        }
    }
}

/// Sanitizes and deduplicates candidate peer UDP addresses to the socket's IP family and cap.
pub fn sanitize_p2p_candidates(candidates: &[SocketAddr], is_v4: bool) -> Vec<SocketAddr> {
    let mut out = Vec::with_capacity(candidates.len().min(MAX_P2P_CANDIDATES));
    for &addr in candidates {
        if is_valid_candidate(addr, is_v4) && !out.contains(&addr) {
            out.push(addr);
            if out.len() >= MAX_P2P_CANDIDATES {
                break;
            }
        }
    }
    out
}

/// Discovers this UDP socket's public reflexive address via RFC 5389 STUN against `stun_server`
/// and appends ranked same-family local interface shortcuts.
pub async fn discover_wan_udp_candidates(
    socket: &UdpSocket,
    stun_server: SocketAddr,
    overall_timeout: Duration,
) -> Result<WanP2pCandidates, TransportError> {
    let aux_servers = match (stun_server.ip(), socket.local_addr()?.ip()) {
        (IpAddr::V4(stun_v4), IpAddr::V4(local_v4)) if is_public_ipv4(stun_v4) => {
            resolve_aux_direct_stun_addrs(local_v4).await
        }
        _ => Vec::new(),
    };
    discover_wan_udp_candidates_with_aux(socket, stun_server, &aux_servers, overall_timeout).await
}

#[allow(clippy::too_many_lines)]
async fn discover_wan_udp_candidates_with_aux(
    socket: &UdpSocket,
    stun_server: SocketAddr,
    aux_stun_servers: &[SocketAddr],
    overall_timeout: Duration,
) -> Result<WanP2pCandidates, TransportError> {
    let local_port = socket.local_addr()?.port();
    let cloned = socket.try_clone()?;
    cloned.set_nonblocking(true)?;
    let sock = TokioUdpSocket::from_std(cloned)?;

    let rng = SystemRandom::new();
    let mut primary_tx_id = [0u8; 12];
    rng.fill(&mut primary_tx_id)
        .map_err(|_| TransportError::Handshake("system entropy unavailable".into()))?;
    let primary_req = encode_stun_binding_request(primary_tx_id);

    let mut aux_queries: Vec<(SocketAddr, [u8; 12], [u8; 20])> = Vec::new();
    for &aux in aux_stun_servers {
        if aux != stun_server
            && aux.is_ipv4() == stun_server.is_ipv4()
            && !aux_queries.iter().any(|(a, _, _)| *a == aux)
        {
            let mut tx_id = [0u8; 12];
            if rng.fill(&mut tx_id).is_ok() {
                aux_queries.push((aux, tx_id, encode_stun_binding_request(tx_id)));
            }
            if aux_queries.len() >= 2 {
                break;
            }
        }
    }

    let started = Instant::now();
    let overall_deadline = TokioInstant::now() + overall_timeout.max(Duration::from_millis(100));
    let mut rx_buf = [0u8; 256];
    let mut primary_reflexive: Option<SocketAddr> = None;
    let mut primary_rtt: Option<Duration> = None;
    let mut aux_slots: Vec<Option<(SocketAddr, SocketAddr)>> = vec![None; aux_queries.len()];
    let mut aux_received = 0usize;
    let mut aux_grace_deadline: Option<TokioInstant> = None;
    let mut first_round = true;

    loop {
        let now = TokioInstant::now();
        let active_deadline =
            aux_grace_deadline.map_or(overall_deadline, |g| g.min(overall_deadline));
        if now >= active_deadline {
            break;
        }
        if primary_reflexive.is_none() {
            let _ = sock.send_to(&primary_req, stun_server).await;
        }
        for (idx, (aux_addr, _, req)) in aux_queries.iter().enumerate() {
            if aux_slots[idx].is_none() {
                let _ = sock.send_to(req, *aux_addr).await;
                if first_round && idx + 1 < aux_queries.len() {
                    tokio::time::sleep(Duration::from_millis(2)).await;
                }
            }
        }
        first_round = false;

        let wait_until = (TokioInstant::now() + STUN_RETRY_INTERVAL).min(active_deadline);
        while TokioInstant::now() < wait_until {
            let rem = wait_until.saturating_duration_since(TokioInstant::now());
            match timeout(rem, sock.recv_from(&mut rx_buf)).await {
                Ok(Ok((n, src))) => {
                    if primary_reflexive.is_none()
                        && src == stun_server
                        && let Some(mapped) =
                            decode_stun_binding_response(&rx_buf[..n], primary_tx_id)
                    {
                        primary_reflexive = Some(mapped);
                        primary_rtt = Some(started.elapsed());
                        if aux_received >= aux_queries.len() {
                            break;
                        }
                        aux_grace_deadline = Some(TokioInstant::now() + AUX_STUN_GRACE);
                        break;
                    }
                    for (idx, (aux_addr, tx_id, _)) in aux_queries.iter().enumerate() {
                        if src == *aux_addr
                            && aux_slots[idx].is_none()
                            && let Some(mapped) = decode_stun_binding_response(&rx_buf[..n], *tx_id)
                        {
                            aux_slots[idx] = Some((*aux_addr, mapped));
                            aux_received += 1;
                            if primary_rtt.is_none() {
                                primary_rtt = Some(started.elapsed());
                            }
                            break;
                        }
                    }
                    if primary_reflexive.is_some() && aux_received >= aux_queries.len() {
                        break;
                    }
                }
                Ok(Err(e))
                    if matches!(
                        e.kind(),
                        io::ErrorKind::Interrupted
                            | io::ErrorKind::ConnectionReset
                            | io::ErrorKind::ConnectionRefused
                    ) => {}
                Ok(Err(e)) => return Err(TransportError::Io(e)),
                Err(_) => break,
            }
        }
        if primary_reflexive.is_some() && aux_received >= aux_queries.len() {
            break;
        }
    }

    let ordered_aux: Vec<(SocketAddr, SocketAddr)> = aux_slots.into_iter().flatten().collect();
    let Some(reflexive) = primary_reflexive.or_else(|| ordered_aux.first().map(|&(_, m)| m)) else {
        return Err(TransportError::Handshake(
            "STUN reflexive discovery timed out".into(),
        ));
    };
    let stun_rtt = primary_rtt.unwrap_or_else(|| started.elapsed());
    let direct_reflexive = ordered_aux
        .first()
        .map(|&(_, mapped)| mapped)
        .filter(|&a| a != reflexive);

    let mut stun_observations = Vec::with_capacity(1 + ordered_aux.len());
    if ordered_aux.len() >= 2 {
        stun_observations.extend_from_slice(&ordered_aux);
        if let Some(prim) = primary_reflexive {
            stun_observations.push((stun_server, prim));
        }
    } else {
        if let Some(prim) = primary_reflexive {
            stun_observations.push((stun_server, prim));
        }
        stun_observations.extend_from_slice(&ordered_aux);
    }

    let (nat_behavior, prediction_base) = if ordered_aux.len() >= 2 {
        (
            classify_ipv4_nat_behavior(&ordered_aux, false),
            ordered_aux.last().map(|&(_, m)| m),
        )
    } else if let (Some(prim), Some(aux0)) = (primary_reflexive, ordered_aux.first().copied()) {
        (
            classify_ipv4_nat_behavior(&[(stun_server, prim), aux0], false),
            Some(aux0.1),
        )
    } else {
        (NatMappingBehavior::Unknown, None)
    };

    let is_v4 = stun_server.is_ipv4();
    let mut raw_candidates = Vec::with_capacity(MAX_P2P_CANDIDATES);
    if let Some(direct) = direct_reflexive {
        raw_candidates.push(direct);
    }
    raw_candidates.push(reflexive);
    if local_port != 0 && reflexive.port() != local_port && !reflexive.ip().is_loopback() {
        raw_candidates.push(SocketAddr::new(reflexive.ip(), local_port));
    }

    if !reflexive.ip().is_loopback() && local_port != 0 {
        if is_v4 {
            for ip in crate::discovery::detect_all_candidate_ipv4s()
                .into_iter()
                .take(4)
            {
                raw_candidates.push(SocketAddr::new(IpAddr::V4(ip), local_port));
            }
        } else {
            for v6 in crate::discovery::detect_all_candidate_ipv6s()
                .into_iter()
                .take(4)
            {
                raw_candidates.push(SocketAddr::new(IpAddr::V6(v6), local_port));
            }
        }
    }

    let candidates = sanitize_p2p_candidates(&raw_candidates, is_v4);
    Ok(WanP2pCandidates {
        reflexive,
        direct_reflexive,
        candidates,
        stun_rtt,
        bypassed_tun: false,
        stun_observations,
        nat_behavior,
        prediction_base,
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CommitPolicy {
    OnAckOrInitial {
        accept_initial: bool,
    },
    /// Keep all admitted `verified_peers` active and replying until a strict RFC 9000 QUIC Initial
    /// arrives from an admitted source (prevents a single stalled ACK from closing same-family
    /// alternatives on Responder).
    WaitForQuicInitial,
}

/// Performs asynchronous simultaneous authenticated `UBHP` UDP hole-punching on `socket` against
/// `candidates`, returning the first peer `SocketAddr` confirmed bidirectionally.
pub async fn punch_udp_hole_async(
    socket: &UdpSocket,
    candidates: &[SocketAddr],
    punch_token: [u8; 16],
    overall_timeout: Duration,
) -> Result<SocketAddr, TransportError> {
    let is_v4 = socket.local_addr()?.is_ipv4();
    let sanitized = sanitize_p2p_candidates(candidates, is_v4);
    if sanitized.is_empty() {
        return Err(TransportError::Handshake(
            "no valid P2P candidate addresses to punch".into(),
        ));
    }
    let cloned = socket.try_clone()?;
    let ready = punch_ubhp_owned(
        cloned,
        &sanitized,
        punch_token,
        overall_timeout,
        if is_v4 {
            WinningSocketKind::PrimaryV4
        } else {
            WinningSocketKind::Ipv6
        },
        CommitPolicy::OnAckOrInitial {
            accept_initial: false,
        },
    )
    .await?;
    Ok(ready.peer_addr)
}

/// Core single-socket continuous `UBHP` simultaneous punch loop taking an owned `UdpSocket`
/// (1 OS FD, zero `try_clone()`).
async fn punch_ubhp_owned(
    socket: UdpSocket,
    sanitized: &[SocketAddr],
    punch_token: [u8; 16],
    overall_timeout: Duration,
    kind: WinningSocketKind,
    policy: CommitPolicy,
) -> Result<ReadySocket, TransportError> {
    socket.set_nonblocking(true)?;
    let sock = TokioUdpSocket::from_std(socket)?;

    let probe = encode_p2p_punch_packet(PUNCH_OP_PROBE, punch_token);
    let ack = encode_p2p_punch_packet(PUNCH_OP_ACK, punch_token);

    let deadline = TokioInstant::now() + overall_timeout.max(Duration::from_millis(100));
    let mut rx_buf = vec![0u8; 2048];
    let mut verified_peers: Vec<SocketAddr> = Vec::with_capacity(MAX_P2P_CANDIDATES);

    while TokioInstant::now() < deadline {
        for &cand in sanitized {
            let _ = sock.send_to(&probe, cand).await;
        }
        for &peer in &verified_peers {
            let _ = sock.send_to(&ack, peer).await;
        }

        let wait_until = (TokioInstant::now() + PUNCH_BLAST_INTERVAL).min(deadline);
        while TokioInstant::now() < wait_until {
            let rem = wait_until.saturating_duration_since(TokioInstant::now());
            match timeout(rem, sock.recv_from(&mut rx_buf)).await {
                Ok(Ok((n, src))) => {
                    if let Some(op) = decode_p2p_punch_packet(&rx_buf[..n], punch_token) {
                        let admitted = if verified_peers.contains(&src) {
                            true
                        } else if verified_peers.len() < MAX_P2P_CANDIDATES {
                            verified_peers.push(src);
                            true
                        } else {
                            false
                        };
                        if !admitted {
                            continue;
                        }
                        let _ = sock.send_to(&ack, src).await;
                        if op == PUNCH_OP_ACK
                            && matches!(policy, CommitPolicy::OnAckOrInitial { .. })
                        {
                            let _ = sock.send_to(&ack, src).await;
                            let _ = sock.send_to(&ack, src).await;
                            let std_sock = sock.into_std()?;
                            return Ok(ReadySocket {
                                socket: std_sock,
                                peer_addr: src,
                                kind,
                                initial_datagram: None,
                                v2_state: None,
                            });
                        }
                    } else if matches!(
                        policy,
                        CommitPolicy::WaitForQuicInitial
                            | CommitPolicy::OnAckOrInitial {
                                accept_initial: true
                            }
                    ) && verified_peers.contains(&src)
                        && is_valid_quic_initial(&rx_buf[..n], max_udp_payload_for(src))
                    {
                        let initial = Bytes::copy_from_slice(&rx_buf[..n]);
                        let std_sock = sock.into_std()?;
                        return Ok(ReadySocket {
                            socket: std_sock,
                            peer_addr: src,
                            kind,
                            initial_datagram: Some(initial),
                            v2_state: None,
                        });
                    }
                }
                Ok(Err(e))
                    if matches!(
                        e.kind(),
                        io::ErrorKind::Interrupted
                            | io::ErrorKind::ConnectionReset
                            | io::ErrorKind::ConnectionRefused
                    ) => {}
                Ok(Err(e)) => return Err(TransportError::Io(e)),
                Err(_) => break,
            }
        }
    }

    Err(TransportError::Handshake(
        "P2P UDP hole-punching timed out (NAT may be symmetric)".into(),
    ))
}

/// Validates ALL security & NAT preconditions required to enable Phase-2 `UBH2` birthday traversal:
/// 1. `opts.enable_symmetric_birthday == true`
/// 2. Mutually negotiated `WAN_P2P_SYMMETRIC_V2` (`opts.peer_supports_symmetric_v2 == true`)
/// 3. Confidential TLS 1.3 exporter secret (`opts.symmetric_v2_secret.is_some()`)
/// 4. Local IPv4 NAT classified as unmapped symmetric (`ipv4_behavior.is_symmetric() && !port_mapped`)
/// 5. Independently attested `opts.verified_peer_ipv4` matching a peer candidate in `remote_v4`
/// 6. Sufficient time budget beyond `opts.birthday_delay`
fn select_verified_birthday_target(
    nat_profile: &NatProfile,
    remote_v4: &[SocketAddr],
    opts: &P2pPunchOptions,
) -> Option<(Ipv4Addr, u16, P2pV2Secret)> {
    if !opts.enable_symmetric_birthday
        || !opts.peer_supports_symmetric_v2
        || !nat_profile.ipv4_behavior.is_symmetric()
        || nat_profile.port_mapped
        || opts.overall_timeout <= opts.birthday_delay + Duration::from_millis(250)
    {
        return None;
    }
    let v2_secret = opts.symmetric_v2_secret?;
    let verified_ip = opts.verified_peer_ipv4?;
    let ip_allowed = is_public_ipv4(verified_ip)
        || (opts.allow_non_public_birthday && !verified_ip.is_unspecified());
    if !ip_allowed {
        return None;
    }
    for &addr in remote_v4 {
        if let SocketAddr::V4(v4) = addr
            && *v4.ip() == verified_ip
        {
            return Some((verified_ip, v4.port(), v2_secret));
        }
    }
    None
}

/// Generates a bounded list of target ports for Symmetric<->Symmetric traversal.
pub(crate) fn generate_birthday_spray_ports(
    hint_port: u16,
    count: usize,
    port_range: Option<(u16, u16)>,
) -> Vec<u16> {
    let (lo, hi) = port_range.unwrap_or((1024, 65_535));
    let (lo, hi) = if lo <= hi { (lo, hi) } else { (hi, lo) };
    let span = usize::from(hi.saturating_sub(lo)) + 1;
    let target_len = count.min(MAX_BIRTHDAY_SPRAY_PACKETS).min(span);
    let mut ports = Vec::with_capacity(target_len);
    let mut seen = HashSet::with_capacity(target_len);

    if hint_port >= lo && hint_port <= hi && seen.insert(hint_port) {
        ports.push(hint_port);
    }
    for delta in 1i32..=32 {
        for sign in [1i32, -1i32] {
            if ports.len() >= target_len {
                break;
            }
            let cand = i32::from(hint_port) + sign * delta;
            if let Ok(p) = u16::try_from(cand)
                && p >= lo
                && p <= hi
                && seen.insert(p)
            {
                ports.push(p);
            }
        }
    }

    if ports.len() < target_len {
        let rng = SystemRandom::new();
        let mut rnd = [0u8; 2];
        let mut attempts = 0usize;
        let max_attempts = target_len.saturating_mul(8).max(64);
        let high_range_lo = lo.max(32_768);
        let has_high_bias = port_range.is_none() && high_range_lo < hi;

        while ports.len() < target_len && attempts < max_attempts {
            attempts += 1;
            if rng.fill(&mut rnd).is_err() {
                break;
            }
            let raw = u16::from_be_bytes(rnd);
            let port = if has_high_bias && (attempts & 1) == 0 {
                let hspan = u32::from(hi - high_range_lo) + 1;
                high_range_lo + (u32::from(raw) % hspan) as u16
            } else {
                lo + (u32::from(raw) % (span as u32)) as u16
            };
            if seen.insert(port) {
                ports.push(port);
            }
        }
    }
    ports
}

/// Runs a single owned `UBH2` birthday pool socket (1 OS FD, zero `try_clone()`).
///
/// Enforces `src.ip() == allowed_peer_ip` on ALL incoming `UBH2` / QUIC packets and accounts for
/// every single transmitted reactive datagram against `reactive_budget` (1 unit per packet).
#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
async fn run_ubh2_pool_member(
    sock: TokioUdpSocket,
    auth: Ubh2Auth,
    allowed_peer_ip: Ipv4Addr,
    local_nonce: [u8; 8],
    spray_dests: Vec<SocketAddr>,
    initial_delay: Duration,
    step_interval: Duration,
    deadline: TokioInstant,
    policy: CommitPolicy,
    reactive_budget: Arc<AtomicUsize>,
) -> Option<ReadySocket> {
    let probe_pkt = auth.encode_probe(local_nonce);
    let mut rx_buf = vec![0u8; 2048];
    let mut verified_peers: Vec<SocketAddr> = Vec::with_capacity(4);
    let mut spray_idx = 0usize;
    let mut next_send = TokioInstant::now() + initial_delay;
    let mut verified_reprobe_at: Option<TokioInstant> = None;

    loop {
        let now = TokioInstant::now();
        if now >= deadline {
            return None;
        }
        let rem_total = deadline.saturating_duration_since(now);
        let send_due = if spray_idx < spray_dests.len() {
            Some(next_send.saturating_duration_since(now).min(rem_total))
        } else {
            None
        };
        let reprobe_due = verified_reprobe_at
            .filter(|_| !verified_peers.is_empty())
            .map(|t| t.saturating_duration_since(now).min(rem_total));

        tokio::select! {
            biased;
            recv = timeout(rem_total, sock.recv_from(&mut rx_buf)) => {
                match recv {
                    Ok(Ok((n, src))) => {
                        // Enforce relay-attested target IPv4 on receive as well as scheduled probes.
                        if src.ip() != IpAddr::V4(allowed_peer_ip) {
                            continue;
                        }
                        if let Some(peer_nonce) = auth.decode_peer_probe(&rx_buf[..n]) {
                            let admitted = if verified_peers.contains(&src) {
                                true
                            } else if verified_peers.len() < 4 {
                                verified_peers.push(src);
                                true
                            } else {
                                false
                            };
                            if admitted {
                                // Account strictly 1 budget unit per transmitted reactive datagram.
                                if try_consume_tx_budget(&reactive_budget, MAX_BIRTHDAY_REACTIVE_PACKETS) {
                                    let ack_pkt = auth.encode_ack(peer_nonce);
                                    let _ = sock.send_to(&ack_pkt, src).await;
                                }
                                if try_consume_tx_budget(&reactive_budget, MAX_BIRTHDAY_REACTIVE_PACKETS) {
                                    let _ = sock.send_to(&probe_pkt, src).await;
                                    verified_reprobe_at =
                                        Some(TokioInstant::now() + Duration::from_millis(60));
                                }
                            }
                        } else if auth
                            .decode_peer_ack(&rx_buf[..n], Some(local_nonce))
                            .is_some()
                        {
                            let admitted = if verified_peers.contains(&src) {
                                true
                            } else if verified_peers.len() < 4 {
                                verified_peers.push(src);
                                true
                            } else {
                                false
                            };
                            if admitted && matches!(policy, CommitPolicy::OnAckOrInitial { .. }) {
                                if let Ok(std_sock) = sock.into_std() {
                                    return Some(ReadySocket {
                                        socket: std_sock,
                                        peer_addr: src,
                                        kind: WinningSocketKind::BirthdayPoolV4,
                                        initial_datagram: None,
                                        v2_state: Some(Ubh2SocketState {
                                            auth,
                                            reactive_budget,
                                        }),
                                    });
                                }
                                return None;
                            }
                        } else if matches!(
                            policy,
                            CommitPolicy::WaitForQuicInitial
                                | CommitPolicy::OnAckOrInitial {
                                    accept_initial: true
                                }
                        ) && verified_peers.contains(&src)
                            && is_valid_quic_initial(&rx_buf[..n], max_udp_payload_for(src))
                        {
                            let initial = Bytes::copy_from_slice(&rx_buf[..n]);
                            if let Ok(std_sock) = sock.into_std() {
                                return Some(ReadySocket {
                                    socket: std_sock,
                                    peer_addr: src,
                                    kind: WinningSocketKind::BirthdayPoolV4,
                                    initial_datagram: Some(initial),
                                    v2_state: Some(Ubh2SocketState {
                                        auth,
                                        reactive_budget,
                                    }),
                                });
                            }
                            return None;
                        }
                    }
                    Ok(Err(e))
                        if matches!(
                            e.kind(),
                            io::ErrorKind::Interrupted
                                | io::ErrorKind::ConnectionReset
                                | io::ErrorKind::ConnectionRefused
                        ) => {}
                    _ => return None,
                }
            }
            () = async {
                match reprobe_due {
                    Some(d) => tokio::time::sleep(d).await,
                    None => std::future::pending::<()>().await,
                }
            } => {
                let mut sent_any = false;
                for &peer in &verified_peers {
                    if !try_consume_tx_budget(&reactive_budget, MAX_BIRTHDAY_REACTIVE_PACKETS) {
                        break;
                    }
                    let _ = sock.send_to(&probe_pkt, peer).await;
                    sent_any = true;
                }
                verified_reprobe_at = if sent_any {
                    Some(TokioInstant::now() + Duration::from_millis(80))
                } else {
                    None
                };
            }
            () = async {
                match send_due {
                    Some(d) => tokio::time::sleep(d).await,
                    None => std::future::pending::<()>().await,
                }
            } => {
                if let Some(&dst) = spray_dests.get(spray_idx) {
                    let _ = sock.send_to(&probe_pkt, dst).await;
                    spray_idx += 1;
                    next_send = TokioInstant::now() + step_interval;
                }
            }
        }
    }
}

/// Spawns single-FD owned `UBH2` birthday pool tasks into `tasks`, degrading gracefully if local
/// descriptor limits or process-wide/per-destination admission budgets disallow additional sockets.
#[allow(clippy::too_many_arguments)]
fn spawn_ubh2_birthday_pool(
    tasks: &mut JoinSet<Result<ReadySocket, TransportError>>,
    target_ip: Ipv4Addr,
    hint_port: u16,
    v2_secret: P2pV2Secret,
    role: PunchRole,
    policy: CommitPolicy,
    physical_bind_ip: Option<Ipv4Addr>,
    deadline: TokioInstant,
    opts: &P2pPunchOptions,
) -> Option<BirthdayAdmissionGuard> {
    let guard = try_acquire_birthday_admission(target_ip, opts.allow_non_public_birthday)?;
    let pool_count = opts.birthday_socket_count.clamp(4, MAX_BIRTHDAY_SOCKETS);
    let spray_count = opts
        .birthday_spray_count
        .clamp(16, MAX_BIRTHDAY_SPRAY_PACKETS);
    let bind_ip = physical_bind_ip.unwrap_or(Ipv4Addr::UNSPECIFIED);

    let mut owned_sockets: Vec<TokioUdpSocket> = Vec::with_capacity(pool_count);
    for _ in 0..pool_count {
        let Ok(std_sock) = UdpSocket::bind(SocketAddr::from((bind_ip, 0))) else {
            break;
        };
        if std_sock.set_nonblocking(true).is_err() {
            break;
        }
        let Ok(tsock) = TokioUdpSocket::from_std(std_sock) else {
            break;
        };
        owned_sockets.push(tsock);
    }
    if owned_sockets.is_empty() {
        drop(guard);
        return None;
    }

    let spray_ports =
        generate_birthday_spray_ports(hint_port, spray_count, opts.birthday_port_range);
    let k = owned_sockets.len();
    let mut per_socket_dests: Vec<Vec<SocketAddr>> = vec![Vec::new(); k];
    for (step, &port) in spray_ports.iter().enumerate() {
        let dst = SocketAddr::new(IpAddr::V4(target_ip), port);
        per_socket_dests[step % k].push(dst);
    }

    let auth = Ubh2Auth::new(v2_secret, opts.attempt_id, role);
    let rng = SystemRandom::new();
    let reactive_budget = Arc::new(AtomicUsize::new(0));
    let step_interval = BIRTHDAY_SPRAY_PACE
        .saturating_mul(k as u32)
        .max(BIRTHDAY_SPRAY_PACE);

    for (idx, (sock, dests)) in owned_sockets.into_iter().zip(per_socket_dests).enumerate() {
        let mut nonce = [0u8; 8];
        if rng.fill(&mut nonce).is_err() {
            continue;
        }
        let initial_delay = BIRTHDAY_SPRAY_PACE.saturating_mul(idx as u32);
        let budget = Arc::clone(&reactive_budget);
        tasks.spawn(async move {
            run_ubh2_pool_member(
                sock,
                auth,
                target_ip,
                nonce,
                dests,
                initial_delay,
                step_interval,
                deadline,
                policy,
                budget,
            )
            .await
            .ok_or_else(|| {
                TransportError::Handshake("P2P symmetric birthday socket timed out".into())
            })
        });
    }

    Some(guard)
}

/// Continuous IPv4 hole-punching (`primary_v4` runs continuously; gated `UBH2` spawns alongside).
#[allow(clippy::too_many_arguments)]
async fn punch_ipv4_continuous(
    primary_socket: UdpSocket,
    remote_v4: &[SocketAddr],
    punch_token: [u8; 16],
    role: PunchRole,
    policy: CommitPolicy,
    physical_bind_ip: Option<Ipv4Addr>,
    birthday_target: Option<(Ipv4Addr, u16, P2pV2Secret)>,
    opts: &P2pPunchOptions,
) -> Result<ReadySocket, TransportError> {
    let deadline = TokioInstant::now() + opts.overall_timeout.max(Duration::from_millis(100));
    let mut tasks: JoinSet<Result<ReadySocket, TransportError>> = JoinSet::new();
    let remote_owned = remote_v4.to_vec();
    let overall_timeout = opts.overall_timeout;
    tasks.spawn(async move {
        punch_ubhp_owned(
            primary_socket,
            &remote_owned,
            punch_token,
            overall_timeout,
            WinningSocketKind::PrimaryV4,
            policy,
        )
        .await
    });

    let mut birthday_deadline = birthday_target.map(|_| TokioInstant::now() + opts.birthday_delay);
    let mut _admission_guard: Option<BirthdayAdmissionGuard> = None;
    let mut last_err: Option<TransportError> = None;

    loop {
        if tasks.is_empty() {
            return Err(last_err.unwrap_or_else(|| {
                TransportError::Handshake(
                    "P2P UDP hole-punching timed out (NAT may be symmetric)".into(),
                )
            }));
        }

        let bd_wait = birthday_deadline.map(|d| d.saturating_duration_since(TokioInstant::now()));

        tokio::select! {
            res = tasks.join_next() => {
                match res {
                    Some(Ok(Ok(ready))) => {
                        tasks.abort_all();
                        return Ok(ready);
                    }
                    Some(Ok(Err(e))) => last_err = Some(e),
                    Some(Err(_)) => {}
                    None => break,
                }
            }
            () = async {
                match bd_wait {
                    Some(d) => tokio::time::sleep(d).await,
                    None => std::future::pending::<()>().await,
                }
            } => {
                birthday_deadline = None;
                if let Some((target_ip, hint_port, v2_secret)) = birthday_target {
                    _admission_guard = spawn_ubh2_birthday_pool(
                        &mut tasks,
                        target_ip,
                        hint_port,
                        v2_secret,
                        role,
                        policy,
                        physical_bind_ip,
                        deadline,
                        opts,
                    );
                }
            }
        }
    }

    Err(last_err.unwrap_or_else(|| {
        TransportError::Handshake("P2P UDP hole-punching timed out (NAT may be symmetric)".into())
    }))
}

/// Connected direct UDP socket adapter for Quinn that preserves the hole-punched NAT pinhole,
/// replays a validated pre-captured QUIC Initial datagram cleanly on packet #0, and absorbs
/// trailing `UBHP` / `UBH2` punch packets during QUIC startup (sharing the Phase-2 reactive packet
/// budget and stopping punch replies once the QUIC handshake is established).
#[derive(Debug)]
struct PunchedUdpSocket {
    io: TokioUdpSocket,
    udp: UdpSocketState,
    peer: SocketAddr,
    punch_token: [u8; 16],
    ack_packet: [u8; PUNCH_PACKET_LEN],
    v2_state: Option<Ubh2SocketState>,
    quic_established: Arc<AtomicBool>,
    has_buffered_initial: AtomicBool,
    buffered_initial: StdMutex<Option<Bytes>>,
}

impl PunchedUdpSocket {
    fn new(
        socket: UdpSocket,
        peer: SocketAddr,
        punch_token: [u8; 16],
        initial_datagram: Option<Bytes>,
        v2_state: Option<Ubh2SocketState>,
        quic_established: Arc<AtomicBool>,
    ) -> io::Result<Self> {
        if let Some(ref pkt) = initial_datagram {
            let max_payload = max_udp_payload_for(peer);
            if pkt.len() > max_payload {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!(
                        "buffered QUIC initial datagram ({} B) exceeds max payload ({max_payload} B)",
                        pkt.len()
                    ),
                ));
            }
        }
        socket.connect(peer)?;
        socket.set_nonblocking(true)?;
        let udp = UdpSocketState::new((&socket).into())?;
        for target in UDP_SOCKET_BUFFER_TARGETS {
            if udp.set_recv_buffer_size((&socket).into(), target).is_ok() {
                break;
            }
        }
        for target in UDP_SOCKET_BUFFER_TARGETS {
            if udp.set_send_buffer_size((&socket).into(), target).is_ok() {
                break;
            }
        }
        let has_initial = initial_datagram.is_some();
        Ok(Self {
            io: TokioUdpSocket::from_std(socket)?,
            udp,
            peer,
            punch_token,
            ack_packet: encode_p2p_punch_packet(PUNCH_OP_ACK, punch_token),
            v2_state,
            quic_established,
            has_buffered_initial: AtomicBool::new(has_initial),
            buffered_initial: StdMutex::new(initial_datagram),
        })
    }
}

impl AsyncUdpSocket for PunchedUdpSocket {
    fn create_io_poller(self: Arc<Self>) -> Pin<Box<dyn UdpPoller>> {
        Box::pin(PunchedWritable {
            socket: self,
            waiter: None,
        })
    }

    fn try_send(&self, tx: &Transmit<'_>) -> io::Result<()> {
        if tx.destination != self.peer {
            return Err(io::Error::other("invalid P2P destination"));
        }
        let seg = tx.segment_size.unwrap_or(tx.contents.len());
        if tx.contents.is_empty() || seg == 0 {
            return Err(io::Error::other("invalid P2P payload size"));
        }
        let mut sent = 0_usize;
        for chunk in tx.contents.chunks(seg) {
            match self.io.try_send(chunk) {
                Ok(_) => sent += 1,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    return if sent == 0 { Err(e) } else { Ok(()) };
                }
                Err(_) => return Ok(()),
            }
        }
        Ok(())
    }

    fn poll_recv(
        &self,
        cx: &mut Context<'_>,
        bufs: &mut [IoSliceMut<'_>],
        meta: &mut [RecvMeta],
    ) -> Poll<io::Result<usize>> {
        let cap = bufs.len().min(meta.len());
        if cap == 0 {
            return Poll::Ready(Ok(0));
        }
        if self.has_buffered_initial.load(Ordering::Acquire) {
            let buffered = self
                .buffered_initial
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .take();
            self.has_buffered_initial.store(false, Ordering::Release);
            if let Some(pkt) = buffered {
                if pkt.len() > bufs[0].len() {
                    return Poll::Ready(Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "buffered QUIC datagram exceeds Quinn receive buffer",
                    )));
                }
                bufs[0][..pkt.len()].copy_from_slice(&pkt);
                meta[0] = RecvMeta {
                    addr: self.peer,
                    len: pkt.len(),
                    stride: pkt.len(),
                    ecn: None,
                    dst_ip: None,
                };
                return Poll::Ready(Ok(1));
            }
        }
        let established = self.quic_established.load(Ordering::Acquire);
        loop {
            ready!(self.io.poll_recv_ready(cx))?;
            match self.io.try_io(Interest::READABLE, || {
                self.udp
                    .recv((&self.io).into(), &mut bufs[..cap], &mut meta[..cap])
            }) {
                Ok(n) => {
                    let mut out = 0_usize;
                    for i in 0..n {
                        let len = meta[i].len;
                        let stride = meta[i].stride;
                        if stride == len && len <= bufs[i].len() {
                            if len == PUNCH_PACKET_LEN
                                && let Some(op) =
                                    decode_p2p_punch_packet(&bufs[i][..len], self.punch_token)
                            {
                                if op == PUNCH_OP_PROBE && !established {
                                    let _ = self.io.try_send(&self.ack_packet);
                                }
                                continue;
                            }
                            if len == PUNCH_V2_PACKET_LEN
                                && let Some(ref v2) = self.v2_state
                            {
                                if let Some(peer_nonce) = v2.auth.decode_peer_probe(&bufs[i][..len])
                                {
                                    // Stop punch replies once QUIC is established and honor the
                                    // shared Phase-2 reactive packet budget.
                                    if !established
                                        && try_consume_tx_budget(
                                            &v2.reactive_budget,
                                            MAX_BIRTHDAY_REACTIVE_PACKETS,
                                        )
                                    {
                                        let ack = v2.auth.encode_ack(peer_nonce);
                                        let _ = self.io.try_send(&ack);
                                    }
                                    continue;
                                }
                                if v2.auth.decode_peer_ack(&bufs[i][..len], None).is_some() {
                                    continue;
                                }
                            }
                        }
                        if out != i {
                            let (left, right) = bufs.split_at_mut(i);
                            left[out][..len].copy_from_slice(&right[0][..len]);
                            meta[out] = meta[i];
                        }
                        meta[out].addr = self.peer;
                        out += 1;
                    }
                    if out > 0 {
                        return Poll::Ready(Ok(out));
                    }
                }
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::WouldBlock
                            | io::ErrorKind::Interrupted
                            | io::ErrorKind::ConnectionRefused
                            | io::ErrorKind::ConnectionReset
                    ) => {}
                Err(e) => return Poll::Ready(Err(e)),
            }
        }
    }

    fn local_addr(&self) -> io::Result<SocketAddr> {
        self.io.local_addr()
    }

    fn max_transmit_segments(&self) -> usize {
        MAX_PUNCHED_TRANSMIT_SEGMENTS
    }

    fn max_receive_segments(&self) -> usize {
        self.udp.gro_segments()
    }

    fn may_fragment(&self) -> bool {
        self.udp.may_fragment()
    }
}

struct PunchedWritable {
    socket: Arc<PunchedUdpSocket>,
    waiter: Option<Pin<Box<dyn Future<Output = io::Result<()>> + Send + Sync>>>,
}

impl std::fmt::Debug for PunchedWritable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PunchedWritable").finish_non_exhaustive()
    }
}

impl UdpPoller for PunchedWritable {
    fn poll_writable(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        let wait = this.waiter.get_or_insert_with(|| {
            let socket = this.socket.clone();
            Box::pin(async move { socket.io.writable().await })
        });
        let result = ready!(wait.as_mut().poll(cx));
        this.waiter = None;
        Poll::Ready(result)
    }
}

impl QuicNode {
    /// End-to-end dual-stack P2P punching + pinned mTLS 1.3 QUIC session establishment.
    ///
    /// - On `PunchRole::Initiator`: races IPv6 + continuous IPv4 (with gated `UBH2`), applies RFC
    ///   8305 IPv6 Happy-Eyeballs preference, AND retains the alternate family until the preferred
    ///   family's QUIC handshake succeeds (falling back automatically if the preferred path passed
    ///   small punch packets but dropped 1200-byte QUIC Initial datagrams).
    /// - On `PunchRole::Responder`: runs IPv6, continuous `primary_v4`, and (if gated & after
    ///   `birthday_delay`) `UBH2` pool sockets concurrently; keeps same-family alternatives live on
    ///   `primary_v4`/`v6` via `WaitForQuicInitial` and keeps `birthday_delay` armed even while a
    ///   primary QUIC handshake is still unconfirmed, committing ONLY when a pinned-certificate
    ///   mTLS 1.3 QUIC handshake completes.
    #[allow(clippy::too_many_lines)]
    pub async fn establish_direct_p2p(
        &self,
        mut bundle: P2pPathBundle,
        remote_candidates: &[SocketAddr],
        role: PunchRole,
        expected: PeerFingerprint,
        punch_opts: &P2pPunchOptions,
        handshake_timeout: Duration,
    ) -> Result<(PeerSession, PunchStrategy, TransportPathKind), TransportError> {
        if expected == self.fingerprint() || !self.inner.trust.is_pinned(expected) {
            return Err(TransportError::Handshake(
                "P2P direct connect requires a trusted peer".into(),
            ));
        }
        if !self.inner.config.accept_personal_links {
            return Err(TransportError::Handshake("personal links disabled".into()));
        }

        let remote_v6 = sanitize_p2p_candidates(remote_candidates, false);
        let remote_v4 = sanitize_p2p_candidates(remote_candidates, true);
        let v6_sock = bundle.v6_socket.take().filter(|_| !remote_v6.is_empty());
        let v4_sock = bundle.v4_socket.take().filter(|_| !remote_v4.is_empty());
        // Uniquely owned RAII guard across all awaits & fallback branches.
        let mut port_mapping = bundle.port_mapping.take();
        let punch_token = bundle.punch_token;
        let nat_profile = bundle.nat_profile.clone();
        let physical_bind_ipv4 = bundle.physical_bind_ipv4;

        if v6_sock.is_none() && v4_sock.is_none() {
            return Err(TransportError::Handshake(
                "no valid P2P candidate addresses to punch".into(),
            ));
        }

        let birthday_target = select_verified_birthday_target(&nat_profile, &remote_v4, punch_opts);

        if role == PunchRole::Initiator {
            return self
                .establish_direct_p2p_initiator(
                    v6_sock,
                    v4_sock,
                    remote_v6,
                    remote_v4,
                    port_mapping,
                    punch_token,
                    physical_bind_ipv4,
                    birthday_target,
                    expected,
                    punch_opts,
                    handshake_timeout,
                )
                .await;
        }

        // Responder: multi-path punch + concurrent real QUIC acceptors.
        // - Primary sockets (`v6`, `primary_v4`) use `WaitForQuicInitial` so a stalled/one-way
        //   `UBHP ACK` from one source NEVER locks the socket away from other verified same-family
        //   candidates.
        // - `birthday_deadline` remains armed even if `punch_tasks` becomes empty (e.g. while an
        //   unconfirmed primary handshake is stalled) until a real QUIC handshake succeeds.
        let responder_punch_timeout = punch_opts
            .overall_timeout
            .saturating_add(RESPONDER_QUIC_COMMIT_GRACE);
        let overall_deadline =
            TokioInstant::now() + responder_punch_timeout.saturating_add(handshake_timeout);
        let punch_deadline = TokioInstant::now() + responder_punch_timeout;

        let mut punch_tasks: JoinSet<Result<ReadySocket, TransportError>> = JoinSet::new();
        if let Some(s6) = v6_sock {
            punch_tasks.spawn(async move {
                punch_ubhp_owned(
                    s6,
                    &remote_v6,
                    punch_token,
                    responder_punch_timeout,
                    WinningSocketKind::Ipv6,
                    CommitPolicy::WaitForQuicInitial,
                )
                .await
            });
        }
        if let Some(s4) = v4_sock {
            punch_tasks.spawn(async move {
                punch_ubhp_owned(
                    s4,
                    &remote_v4,
                    punch_token,
                    responder_punch_timeout,
                    WinningSocketKind::PrimaryV4,
                    CommitPolicy::WaitForQuicInitial,
                )
                .await
            });
        }

        let mut birthday_deadline =
            birthday_target.map(|_| TokioInstant::now() + punch_opts.birthday_delay);
        let mut _admission_guard: Option<BirthdayAdmissionGuard> = None;
        let mut handshake_tasks: JoinSet<
            Result<(PeerSession, PunchStrategy, TransportPathKind, bool), TransportError>,
        > = JoinSet::new();
        let mut last_err: Option<TransportError> = None;
        let lease_meta = port_mapping
            .as_ref()
            .and_then(OwnedPortMapping::lease)
            .cloned();

        loop {
            let now = TokioInstant::now();
            if now >= overall_deadline
                || (punch_tasks.is_empty()
                    && handshake_tasks.is_empty()
                    && birthday_deadline.is_none())
            {
                punch_tasks.abort_all();
                handshake_tasks.abort_all();
                return Err(last_err.unwrap_or_else(|| {
                    TransportError::Handshake("P2P QUIC handshake timed out".into())
                }));
            }
            let rem_overall = overall_deadline.saturating_duration_since(now);
            let bd_wait = birthday_deadline.map(|d| d.saturating_duration_since(now));

            tokio::select! {
                res = handshake_tasks.join_next(), if !handshake_tasks.is_empty() => {
                    match res {
                        Some(Ok(Ok((session, strategy, path_kind, uses_port_map)))) => {
                            punch_tasks.abort_all();
                            handshake_tasks.abort_all();
                            if uses_port_map
                                && let Some(owned_lease) = port_mapping.take()
                            {
                                session.attach_port_mapping(owned_lease);
                            }
                            return Ok((session, strategy, path_kind));
                        }
                        Some(Ok(Err(e))) => last_err = Some(e),
                        Some(Err(_)) | None => {}
                    }
                }
                res = punch_tasks.join_next(), if !punch_tasks.is_empty() => {
                    match res {
                        Some(Ok(Ok(ready))) => {
                            let path_kind = direct_path_kind_for(ready.peer_addr);
                            let uses_port_map = matches!(
                                (ready.kind, &lease_meta),
                                (WinningSocketKind::PrimaryV4, Some(lease))
                                    if path_kind != TransportPathKind::DirectLan
                                        && lease.matches_socket(&ready.socket)
                            );
                            let strategy = match ready.kind {
                                WinningSocketKind::Ipv6 => PunchStrategy::DirectIpv6,
                                WinningSocketKind::BirthdayPoolV4 => {
                                    PunchStrategy::SymmetricBirthdayIpv4
                                }
                                WinningSocketKind::PrimaryV4 => {
                                    if uses_port_map {
                                        PunchStrategy::PortMappedIpv4
                                    } else {
                                        PunchStrategy::SimultaneousIpv4
                                    }
                                }
                            };
                            let node = self.clone();
                            let hs_budget = handshake_timeout.min(
                                overall_deadline.saturating_duration_since(TokioInstant::now()),
                            );
                            handshake_tasks.spawn(async move {
                                let sess = node
                                    .resume_via_punched_udp_internal(
                                        ready.socket,
                                        ready.peer_addr,
                                        punch_token,
                                        path_kind,
                                        ready.initial_datagram,
                                        ready.v2_state,
                                        None,
                                        expected,
                                        hs_budget,
                                    )
                                    .await?;
                                Ok((sess, strategy, path_kind, uses_port_map))
                            });
                        }
                        Some(Ok(Err(e))) => last_err = Some(e),
                        Some(Err(_)) | None => {}
                    }
                }
                () = async {
                    match bd_wait {
                        Some(d) => tokio::time::sleep(d).await,
                        None => std::future::pending::<()>().await,
                    }
                } => {
                    birthday_deadline = None;
                    if let Some((target_ip, hint_port, v2_secret)) = birthday_target {
                        _admission_guard = spawn_ubh2_birthday_pool(
                            &mut punch_tasks,
                            target_ip,
                            hint_port,
                            v2_secret,
                            PunchRole::Responder,
                            CommitPolicy::OnAckOrInitial {
                                accept_initial: true,
                            },
                            physical_bind_ipv4,
                            punch_deadline,
                            punch_opts,
                        );
                    }
                }
                () = tokio::time::sleep(rem_overall) => {
                    punch_tasks.abort_all();
                    handshake_tasks.abort_all();
                    return Err(last_err.unwrap_or_else(|| {
                        TransportError::Handshake("P2P QUIC handshake timed out".into())
                    }));
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments, clippy::too_many_lines)]
    async fn establish_direct_p2p_initiator(
        &self,
        v6_sock: Option<UdpSocket>,
        v4_sock: Option<UdpSocket>,
        remote_v6: Vec<SocketAddr>,
        remote_v4: Vec<SocketAddr>,
        mut port_mapping: Option<OwnedPortMapping>,
        punch_token: [u8; 16],
        physical_bind_ipv4: Option<Ipv4Addr>,
        birthday_target: Option<(Ipv4Addr, u16, P2pV2Secret)>,
        expected: PeerFingerprint,
        punch_opts: &P2pPunchOptions,
        handshake_timeout: Duration,
    ) -> Result<(PeerSession, PunchStrategy, TransportPathKind), TransportError> {
        let lease_meta = port_mapping
            .as_ref()
            .and_then(OwnedPortMapping::lease)
            .cloned();

        let try_handshake_ready =
            |ready: ReadySocket, budget: Duration, pm: &mut Option<OwnedPortMapping>| {
                let node = self.clone();
                let path_kind = direct_path_kind_for(ready.peer_addr);
                let uses_port_map = matches!(
                    (ready.kind, &lease_meta),
                    (WinningSocketKind::PrimaryV4, Some(lease))
                        if path_kind != TransportPathKind::DirectLan
                            && lease.matches_socket(&ready.socket)
                );
                let strategy = match ready.kind {
                    WinningSocketKind::Ipv6 => PunchStrategy::DirectIpv6,
                    WinningSocketKind::BirthdayPoolV4 => PunchStrategy::SymmetricBirthdayIpv4,
                    WinningSocketKind::PrimaryV4 => {
                        if uses_port_map {
                            PunchStrategy::PortMappedIpv4
                        } else {
                            PunchStrategy::SimultaneousIpv4
                        }
                    }
                };
                let taken_pm = if uses_port_map { pm.take() } else { None };
                async move {
                    let session = node
                        .resume_via_punched_udp_internal(
                            ready.socket,
                            ready.peer_addr,
                            punch_token,
                            path_kind,
                            ready.initial_datagram,
                            ready.v2_state,
                            taken_pm,
                            expected,
                            budget,
                        )
                        .await?;
                    Ok::<_, TransportError>((session, strategy, path_kind))
                }
            };

        match (v6_sock, v4_sock) {
            (Some(s6), None) => {
                let ready = punch_ubhp_owned(
                    s6,
                    &remote_v6,
                    punch_token,
                    punch_opts.overall_timeout,
                    WinningSocketKind::Ipv6,
                    CommitPolicy::OnAckOrInitial {
                        accept_initial: false,
                    },
                )
                .await?;
                try_handshake_ready(ready, handshake_timeout, &mut port_mapping).await
            }
            (None, Some(s4)) => {
                let ready = punch_ipv4_continuous(
                    s4,
                    &remote_v4,
                    punch_token,
                    PunchRole::Initiator,
                    CommitPolicy::OnAckOrInitial {
                        accept_initial: false,
                    },
                    physical_bind_ipv4,
                    birthday_target,
                    punch_opts,
                )
                .await?;
                try_handshake_ready(ready, handshake_timeout, &mut port_mapping).await
            }
            (Some(s6), Some(s4)) => {
                // Dual-stack Initiator: race BOTH families, prefer IPv6 with RFC 8305 Happy
                // Eyeballs, and RETAIN the alternate family until QUIC handshake succeeds!
                let v6_fut = punch_ubhp_owned(
                    s6,
                    &remote_v6,
                    punch_token,
                    punch_opts.overall_timeout,
                    WinningSocketKind::Ipv6,
                    CommitPolicy::OnAckOrInitial {
                        accept_initial: false,
                    },
                );
                let v4_fut = punch_ipv4_continuous(
                    s4,
                    &remote_v4,
                    punch_token,
                    PunchRole::Initiator,
                    CommitPolicy::OnAckOrInitial {
                        accept_initial: false,
                    },
                    physical_bind_ipv4,
                    birthday_target,
                    punch_opts,
                );
                tokio::pin!(v6_fut);
                tokio::pin!(v4_fut);
                let mut v6_done = false;
                let mut v4_done = false;
                let mut v6_ready: Option<ReadySocket> = None;
                let mut v4_ready: Option<ReadySocket> = None;
                let mut v4_grace_deadline: Option<TokioInstant> = None;
                let mut last_err: Option<TransportError> = None;
                let ack_pkt = encode_p2p_punch_packet(PUNCH_OP_ACK, punch_token);

                // Phase A: select preferred ready socket without dropping the alternate future.
                let first_choice: ReadySocket = loop {
                    if let Some(deadline) = v4_grace_deadline {
                        if v6_done || TokioInstant::now() >= deadline {
                            break v4_ready.take().ok_or_else(|| {
                                TransportError::Handshake("missing IPv4 punch winner".into())
                            })?;
                        }
                        let rem = deadline.saturating_duration_since(TokioInstant::now());
                        let tick = rem.min(PUNCH_BLAST_INTERVAL);
                        tokio::select! {
                            res = &mut v6_fut, if !v6_done => {
                                v6_done = true;
                                match res {
                                    Ok(r) => break r, // v4_ready stays retained as fallback!
                                    Err(e) => last_err = Some(e),
                                }
                            }
                            () = tokio::time::sleep(tick) => {
                                if let Some(ref w) = v4_ready
                                    && w.kind == WinningSocketKind::PrimaryV4
                                {
                                    let _ = w.socket.send_to(&ack_pkt, w.peer_addr);
                                }
                            }
                        }
                        continue;
                    }

                    if v6_done && v4_done {
                        return Err(last_err.unwrap_or_else(|| {
                            TransportError::Handshake(
                                "dual-stack P2P UDP hole-punching timed out".into(),
                            )
                        }));
                    }

                    tokio::select! {
                        res = &mut v6_fut, if !v6_done => {
                            v6_done = true;
                            match res {
                                Ok(r) => break r, // v4_fut stays alive as fallback!
                                Err(e) => last_err = Some(e),
                            }
                        }
                        res = &mut v4_fut, if !v4_done => {
                            v4_done = true;
                            match res {
                                Ok(r) => {
                                    if v6_done || punch_opts.ipv6_head_start.is_zero() {
                                        break r;
                                    }
                                    v4_ready = Some(r);
                                    v4_grace_deadline =
                                        Some(TokioInstant::now() + punch_opts.ipv6_head_start);
                                }
                                Err(e) => last_err = Some(e),
                            }
                        }
                    }
                };

                let has_alternate =
                    v4_ready.is_some() || v6_ready.is_some() || !v4_done || !v6_done;
                let first_hs_budget = if has_alternate {
                    handshake_timeout.min(INITIATOR_PREFERRED_HANDSHAKE_CAP)
                } else {
                    handshake_timeout
                };

                // Phase B: attempt QUIC on preferred path while keeping alternate punch running.
                let first_is_v6 = first_choice.kind == WinningSocketKind::Ipv6;
                let first_hs =
                    try_handshake_ready(first_choice, first_hs_budget, &mut port_mapping);
                tokio::pin!(first_hs);

                let first_res = loop {
                    tokio::select! {
                        res = &mut first_hs => break res,
                        res = &mut v4_fut, if first_is_v6 && !v4_done => {
                            v4_done = true;
                            match res {
                                Ok(r) => v4_ready = Some(r),
                                Err(e) => last_err = Some(e),
                            }
                        }
                        res = &mut v6_fut, if !first_is_v6 && !v6_done => {
                            v6_done = true;
                            match res {
                                Ok(r) => v6_ready = Some(r),
                                Err(e) => last_err = Some(e),
                            }
                        }
                    }
                };

                match first_res {
                    Ok(ok) => Ok(ok),
                    Err(first_err) => {
                        // Phase C: preferred family failed QUIC (e.g. PMTUD/1200B blackhole) ->
                        // immediately try retained alternate family!
                        let fallback_ready = if first_is_v6 {
                            if let Some(r) = v4_ready.take() {
                                Some(r)
                            } else if !v4_done {
                                (&mut v4_fut).await.ok()
                            } else {
                                None
                            }
                        } else if let Some(r) = v6_ready.take() {
                            Some(r)
                        } else if !v6_done {
                            (&mut v6_fut).await.ok()
                        } else {
                            None
                        };

                        if let Some(alt) = fallback_ready {
                            try_handshake_ready(alt, handshake_timeout, &mut port_mapping).await
                        } else {
                            Err(last_err.unwrap_or(first_err))
                        }
                    }
                }
            }
            (None, None) => Err(TransportError::Handshake(
                "no valid P2P candidate addresses to punch".into(),
            )),
        }
    }

    /// Establishes a pinned 1-RTT `PersonalLink::Resume` mTLS 1.3 QUIC session directly over a
    /// [`PunchedPath`] returned by [`P2pPathBundle::race_punch`].
    pub async fn resume_via_punched_path(
        &self,
        punched: PunchedPath,
        expected: PeerFingerprint,
        handshake_timeout: Duration,
    ) -> Result<PeerSession, TransportError> {
        self.resume_via_punched_udp_internal(
            punched.socket,
            punched.peer_addr,
            punched.punch_token,
            punched.path_kind,
            punched.initial_datagram,
            punched.v2_state,
            punched.port_mapping,
            expected,
            handshake_timeout,
        )
        .await
    }

    /// Establishes a pinned 1-RTT `PersonalLink::Resume` mTLS 1.3 QUIC session directly over an
    /// already hole-punched UDP socket (`ConnectionPath::DirectWan`).
    pub async fn resume_via_punched_udp(
        &self,
        socket: UdpSocket,
        peer_addr: SocketAddr,
        punch_token: [u8; 16],
        expected: PeerFingerprint,
        handshake_timeout: Duration,
    ) -> Result<PeerSession, TransportError> {
        self.resume_via_punched_udp_internal(
            socket,
            peer_addr,
            punch_token,
            direct_path_kind_for(peer_addr),
            None,
            None,
            None,
            expected,
            handshake_timeout,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn resume_via_punched_udp_internal(
        &self,
        socket: UdpSocket,
        peer_addr: SocketAddr,
        punch_token: [u8; 16],
        path_kind: TransportPathKind,
        initial_datagram: Option<Bytes>,
        v2_state: Option<Ubh2SocketState>,
        mut port_mapping: Option<OwnedPortMapping>,
        expected: PeerFingerprint,
        handshake_timeout: Duration,
    ) -> Result<PeerSession, TransportError> {
        if expected == self.fingerprint() || !self.inner.trust.is_pinned(expected) {
            return Err(TransportError::Handshake(
                "P2P direct connect requires a trusted peer".into(),
            ));
        }
        if !self.inner.config.accept_personal_links {
            return Err(TransportError::Handshake("personal links disabled".into()));
        }
        let session = tokio::time::timeout(
            handshake_timeout,
            self.handshake_punched_udp(
                socket,
                peer_addr,
                punch_token,
                path_kind,
                initial_datagram,
                v2_state,
                expected,
            ),
        )
        .await
        .map_err(|_| TransportError::Handshake("P2P QUIC handshake timed out".into()))??;

        if let Some(owned) = port_mapping.take() {
            session.attach_port_mapping(owned);
        }
        Ok(session)
    }

    #[allow(clippy::too_many_arguments)]
    async fn handshake_punched_udp(
        &self,
        socket: UdpSocket,
        peer_addr: SocketAddr,
        punch_token: [u8; 16],
        path_kind: TransportPathKind,
        initial_datagram: Option<Bytes>,
        v2_state: Option<Ubh2SocketState>,
        expected: PeerFingerprint,
    ) -> Result<PeerSession, TransportError> {
        let outbound = self.fingerprint().0 < expected.0;
        let pins = TrustStore::pinned_only();
        pins.trust_code(&expected.full_hex());
        let mut cfg = self.inner.config.clone();
        cfg.accept_table_links = false;

        let max_udp_payload = max_udp_payload_for(peer_addr) as u16;
        let mut transport = TransportConfig::default();
        let mut mtu_disc = MtuDiscoveryConfig::default();
        mtu_disc.upper_bound(max_udp_payload);
        let mut cubic = CubicConfig::default();
        cubic.initial_window(P2P_QUIC_INITIAL_CWND_BYTES);
        transport
            .initial_mtu(MTU as u16)
            .initial_rtt(P2P_QUIC_INITIAL_RTT)
            .send_fairness(false)
            .congestion_controller_factory(Arc::new(cubic))
            .mtu_discovery_config(Some(mtu_disc))
            .keep_alive_interval(Some(cfg.heartbeat_interval))
            .max_idle_timeout(Some(
                cfg.idle_timeout
                    .try_into()
                    .map_err(|_| TransportError::Handshake("invalid idle timeout".into()))?,
            ))
            .datagram_receive_buffer_size(Some(cfg.datagram_buffer_bytes))
            .datagram_send_buffer_size(cfg.datagram_buffer_bytes);
        let transport = Arc::new(transport);

        let server = if outbound {
            None
        } else {
            let mut server = build_server_config(&self.inner.identity, pins.clone(), &cfg, true)?;
            server.migration(false).transport_config(transport.clone());
            Some(server)
        };

        let mut ec = EndpointConfig::default();
        ec.max_udp_payload_size(max_udp_payload)
            .map_err(|e| TransportError::Tls(e.to_string()))?;

        let quic_established = Arc::new(AtomicBool::new(false));
        let punched = PunchedUdpSocket::new(
            socket,
            peer_addr,
            punch_token,
            initial_datagram,
            v2_state,
            Arc::clone(&quic_established),
        )?;
        let ep = Endpoint::new_with_abstract_socket(
            ec,
            server,
            Arc::new(punched),
            Arc::new(quinn::TokioRuntime),
        )?;

        let mut session = if outbound {
            let mut client =
                build_interactive_client_config(&self.inner.identity, pins, &cfg, false)?;
            client.transport_config(transport);
            let connecting = ep.connect_with(client, peer_addr, "unbezel.local")?;
            self.connect_full_1rtt(
                connecting,
                None,
                InitialHandshakePayload::Personal(PersonalLink::Resume),
            )
            .await?
        } else {
            self.accept_relay(&ep, expected, cfg).await?
        };
        quic_established.store(true, Ordering::Release);

        if session.remote_fingerprint() != expected || !self.inner.trust.is_pinned(expected) {
            session.close("P2P peer identity changed");
            return Err(TransportError::Handshake(
                "P2P peer identity changed".into(),
            ));
        }
        session.connection_path = ConnectionPath::DirectWan;
        session.set_transport_path_kind(path_kind);
        Ok(session)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{NodeIdentity, QuicConfig, TrustStore};
    use unbezel_proto::{DeviceCapabilities, DeviceId, DeviceInfo, DeviceRole, DisplaySpec, Platform};
    use unbezel_relay_proto::{
        STUN_MAX_RESPONSE_LEN, encode_stun_binding_response_into, parse_stun_binding_request,
    };

    fn test_device(name: &str) -> DeviceInfo {
        DeviceInfo::new(
            DeviceId::new(name),
            name.to_owned(),
            Platform::MacOs,
            DeviceRole::Control,
            DisplaySpec::from_diagonal_inches(2560, 1440, 27.0, 2.0),
            DeviceCapabilities::desktop_full(),
        )
    }

    fn make_paired_nodes() -> (QuicNode, PeerFingerprint, QuicNode, PeerFingerprint) {
        let id_1 = NodeIdentity::generate("p2p-1").unwrap();
        let id_2 = NodeIdentity::generate("p2p-2").unwrap();
        let (id_init, id_resp) = if id_1.fingerprint().0 < id_2.fingerprint().0 {
            (id_1, id_2)
        } else {
            (id_2, id_1)
        };
        let fp_init = id_init.fingerprint();
        let fp_resp = id_resp.fingerprint();

        let trust_init = TrustStore::pinned_only();
        trust_init.trust_code(&fp_resp.full_hex());
        let trust_resp = TrustStore::pinned_only();
        trust_resp.trust_code(&fp_init.full_hex());

        let cfg = QuicConfig {
            accept_personal_links: true,
            ..QuicConfig::default()
        };
        let node_init = QuicNode::bind(
            SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
            test_device("p2p-init"),
            id_init,
            trust_init,
            cfg.clone(),
        )
        .unwrap();
        let node_resp = QuicNode::bind(
            SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
            test_device("p2p-resp"),
            id_resp,
            trust_resp,
            cfg,
        )
        .unwrap();
        (node_init, fp_init, node_resp, fp_resp)
    }

    async fn spawn_loopback_stun_v4() -> (SocketAddr, tokio::task::JoinHandle<()>) {
        let stun_sock = TokioUdpSocket::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let stun_addr = stun_sock.local_addr().unwrap();
        let task = tokio::spawn(async move {
            let mut rx = [0u8; 64];
            let mut resp = [0u8; STUN_MAX_RESPONSE_LEN];
            for _ in 0..32 {
                if let Ok(Ok((n, src))) =
                    timeout(Duration::from_secs(4), stun_sock.recv_from(&mut rx)).await
                    && let Some(tx_id) = parse_stun_binding_request(&rx[..n])
                {
                    let len = encode_stun_binding_response_into(tx_id, src, &mut resp);
                    let _ = stun_sock.send_to(&resp[..len], src).await;
                }
            }
        });
        (stun_addr, task)
    }

    /// Frozen v0.3.13 IPv4-only hole-punch implementation independent of the refactored codebase,
    /// matching v0.3.13 filtering, 8-candidate cap, multi-peer verification set, and `UBHP` wire format.
    async fn frozen_v03x_punch_udp_hole(
        socket: &UdpSocket,
        candidates: &[SocketAddr],
        punch_token: [u8; 16],
        overall_timeout: Duration,
        drop_final_ack_burst: bool,
    ) -> Result<SocketAddr, TransportError> {
        let mut sanitized = Vec::with_capacity(8);
        for &addr in candidates {
            if addr.port() != 0
                && let IpAddr::V4(ip) = addr.ip()
                && !ip.is_unspecified()
                && !ip.is_multicast()
                && !ip.is_broadcast()
                && !sanitized.contains(&addr)
            {
                sanitized.push(addr);
                if sanitized.len() >= 8 {
                    break;
                }
            }
        }
        if sanitized.is_empty() {
            return Err(TransportError::Handshake(
                "no v0.3.x IPv4 candidates".into(),
            ));
        }
        let cloned = socket.try_clone()?;
        cloned.set_nonblocking(true)?;
        let sock = TokioUdpSocket::from_std(cloned)?;

        let mut probe = [0u8; 24];
        probe[0..4].copy_from_slice(b"UBHP");
        probe[4] = 1;
        probe[8..24].copy_from_slice(&punch_token);

        let mut ack = [0u8; 24];
        ack[0..4].copy_from_slice(b"UBHP");
        ack[4] = 2;
        ack[8..24].copy_from_slice(&punch_token);

        let deadline = TokioInstant::now() + overall_timeout;
        let mut rx_buf = [0u8; 256];
        let mut verified_peers: Vec<SocketAddr> = Vec::with_capacity(8);

        while TokioInstant::now() < deadline {
            for &cand in &sanitized {
                let _ = sock.send_to(&probe, cand).await;
            }
            if !drop_final_ack_burst {
                for &peer in &verified_peers {
                    let _ = sock.send_to(&ack, peer).await;
                }
            }
            let wait_until = (TokioInstant::now() + Duration::from_millis(25)).min(deadline);
            while TokioInstant::now() < wait_until {
                let rem = wait_until.saturating_duration_since(TokioInstant::now());
                match timeout(rem, sock.recv_from(&mut rx_buf)).await {
                    Ok(Ok((n, src))) => {
                        if n == 24 && &rx_buf[0..4] == b"UBHP" && rx_buf[8..24] == punch_token {
                            let op = rx_buf[4];
                            if !verified_peers.contains(&src) && verified_peers.len() < 8 {
                                verified_peers.push(src);
                            }
                            if !drop_final_ack_burst {
                                let _ = sock.send_to(&ack, src).await;
                            }
                            if op == 2 {
                                if !drop_final_ack_burst {
                                    let _ = sock.send_to(&ack, src).await;
                                    let _ = sock.send_to(&ack, src).await;
                                }
                                return Ok(src);
                            }
                        }
                    }
                    _ => break,
                }
            }
        }
        Err(TransportError::Handshake("v0.3.x punch timed out".into()))
    }

    async fn poll_until<F>(deadline: Duration, mut pred: F) -> bool
    where
        F: FnMut() -> bool,
    {
        let end = TokioInstant::now() + deadline;
        while TokioInstant::now() < end {
            if pred() {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        pred()
    }

    #[test]
    fn direct_path_kind_and_quic_initial_validator_enforce_exact_rules() {
        assert_eq!(
            direct_path_kind_for(SocketAddr::from((
                Ipv6Addr::new(0x240e, 0x390, 0, 0, 0, 0, 0, 1),
                443
            ))),
            TransportPathKind::DirectWanIpv6
        );
        assert_eq!(
            direct_path_kind_for(SocketAddr::from((Ipv4Addr::new(114, 114, 114, 114), 443))),
            TransportPathKind::DirectWanIpv4
        );
        assert_eq!(
            direct_path_kind_for(SocketAddr::from((Ipv4Addr::new(192, 168, 1, 10), 443))),
            TransportPathKind::DirectLan
        );
        assert_eq!(
            direct_path_kind_for(SocketAddr::from((
                Ipv6Addr::new(0xfd12, 0x3456, 0x789a, 1, 0, 0, 0, 1),
                443
            ))),
            TransportPathKind::DirectLan
        );
        assert_eq!(
            direct_path_kind_for(SocketAddr::from((Ipv4Addr::LOCALHOST, 443))),
            TransportPathKind::DirectLan
        );

        let mut good = vec![0u8; 1200];
        good[0] = 0xC3;
        good[1..5].copy_from_slice(&0x0000_0001u32.to_be_bytes());
        good[5] = 8;
        good[14] = 8;
        assert!(is_valid_quic_initial(&good, MAX_UDP_PAYLOAD_IPV4));
        assert!(!is_valid_quic_initial(&good[..1199], MAX_UDP_PAYLOAD_IPV4));
        let mut oversized = vec![0u8; 1600];
        oversized[..24].copy_from_slice(&good[..24]);
        assert!(!is_valid_quic_initial(&oversized, MAX_UDP_PAYLOAD_IPV4));
        let mut handshake = good.clone();
        handshake[0] = 0xE0;
        assert!(!is_valid_quic_initial(&handshake, MAX_UDP_PAYLOAD_IPV4));
        let mut bad_ver = good.clone();
        bad_ver[1..5].copy_from_slice(&0xDEAD_BEEFu32.to_be_bytes());
        assert!(!is_valid_quic_initial(&bad_ver, MAX_UDP_PAYLOAD_IPV4));
        let mut bad_cid = good;
        bad_cid[5] = 25;
        assert!(!is_valid_quic_initial(&bad_cid, MAX_UDP_PAYLOAD_IPV4));
    }

    #[test]
    fn ubh2_uses_independent_exporter_secret_and_enforces_gating_and_cooldowns() {
        let phase1_token = [0xA5u8; 16];
        let v2_secret = P2pV2Secret::new([0x7Cu8; 32]);
        assert!(format!("{v2_secret:?}").contains("REDACTED"));

        let init = Ubh2Auth::new(v2_secret, 42, PunchRole::Initiator);
        let resp = Ubh2Auth::new(v2_secret, 42, PunchRole::Responder);
        let other_attempt = Ubh2Auth::new(v2_secret, 43, PunchRole::Responder);
        let nonce = [1, 2, 3, 4, 5, 6, 7, 8];

        // Even if an attacker captures Phase-1 `UBHP` (full 16B `punch_token`) AND knows `attempt_id`,
        // deriving UBH2 with a secret built from `punch_token` MUST fail completely!
        let phase1_pkt = encode_p2p_punch_packet(PUNCH_OP_PROBE, phase1_token);
        let mut guessed_secret_bytes = [0u8; 32];
        guessed_secret_bytes[..16].copy_from_slice(&phase1_pkt[8..24]);
        let attacker_from_phase1 = Ubh2Auth::new(
            P2pV2Secret::new(guessed_secret_bytes),
            42,
            PunchRole::Responder,
        );

        let probe = init.encode_probe(nonce);
        assert!(!probe.windows(16).any(|w| w == phase1_token));
        assert!(!probe.windows(16).any(|w| w == &v2_secret.as_bytes()[..16]));
        assert!(attacker_from_phase1.decode_peer_probe(&probe).is_none());

        assert_eq!(resp.decode_peer_probe(&probe), Some(nonce));
        assert!(init.decode_peer_probe(&probe).is_none());
        assert!(other_attempt.decode_peer_probe(&probe).is_none());

        let ack = resp.encode_ack(nonce);
        assert_eq!(init.decode_peer_ack(&ack, Some(nonce)), Some(nonce));
        assert!(init.decode_peer_ack(&ack, Some([9; 8])).is_none());
        let attacker_ack = attacker_from_phase1.encode_ack(nonce);
        assert!(init.decode_peer_ack(&attacker_ack, Some(nonce)).is_none());

        let dest = Ipv4Addr::new(114, 114, 114, 77);
        let g1 = try_acquire_birthday_admission_with_cap(dest, false, 8)
            .expect("first admission for destination should succeed");
        assert!(try_acquire_birthday_admission_with_cap(dest, false, 8).is_none());
        drop(g1);
        assert!(try_acquire_birthday_admission_with_cap(dest, false, 8).is_none());

        let remote = [SocketAddr::from((dest, 40_000))];
        let mut opts = P2pPunchOptions {
            peer_supports_symmetric_v2: true,
            symmetric_v2_secret: Some(v2_secret),
            verified_peer_ipv4: Some(dest),
            ..P2pPunchOptions::default()
        };
        let sym = NatProfile {
            ipv4_behavior: NatMappingBehavior::RandomSymmetric,
            ..NatProfile::default()
        };
        assert_eq!(
            select_verified_birthday_target(&sym, &remote, &opts),
            Some((dest, 40_000, v2_secret))
        );
        // Missing independent TLS exporter secret must fail closed!
        opts.symmetric_v2_secret = None;
        assert!(select_verified_birthday_target(&sym, &remote, &opts).is_none());
        opts.symmetric_v2_secret = Some(v2_secret);
        // Non-symmetric NAT, port-mapped NAT, or mismatched verified IP must all fail closed.
        let cone = NatProfile {
            ipv4_behavior: NatMappingBehavior::EndpointIndependent,
            ..NatProfile::default()
        };
        assert!(select_verified_birthday_target(&cone, &remote, &opts).is_none());
        let sym_mapped = NatProfile {
            ipv4_behavior: NatMappingBehavior::RandomSymmetric,
            port_mapped: true,
            ..NatProfile::default()
        };
        assert!(select_verified_birthday_target(&sym_mapped, &remote, &opts).is_none());
        opts.verified_peer_ipv4 = Some(Ipv4Addr::new(223, 5, 5, 5));
        assert!(select_verified_birthday_target(&sym, &remote, &opts).is_none());
    }

    #[tokio::test]
    async fn punched_udp_socket_rejects_oversized_buffered_datagram_explicitly() {
        let sock = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let peer = SocketAddr::from((Ipv4Addr::LOCALHOST, 45_000));
        let oversized = Bytes::from(vec![0xC0u8; MAX_UDP_PAYLOAD_IPV4 + 128]);
        let err = PunchedUdpSocket::new(
            sock,
            peer,
            [0x11; 16],
            Some(oversized),
            None,
            Arc::new(AtomicBool::new(false)),
        )
        .expect_err("oversized buffered datagram must error explicitly");
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    }

    #[tokio::test]
    async fn stun_discovery_simultaneous_punch_and_direct_wan_quic_handshake_succeed() {
        let (stun_addr, stun_task) = spawn_loopback_stun_v4().await;
        let (node_a, fp_a, node_b, fp_b) = make_paired_nodes();

        let sock_a = bind_p2p_udp_socket(stun_addr).unwrap();
        let sock_b = bind_p2p_udp_socket(stun_addr).unwrap();

        let cand_a = discover_wan_udp_candidates(&sock_a, stun_addr, Duration::from_secs(2))
            .await
            .unwrap();
        let cand_b = discover_wan_udp_candidates(&sock_b, stun_addr, Duration::from_secs(2))
            .await
            .unwrap();

        let token = generate_p2p_punch_token().unwrap();
        let rogue = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let bad_pkt = encode_p2p_punch_packet(PUNCH_OP_ACK, [0xFF; 16]);
        let _ = rogue.send_to(&bad_pkt, cand_a.reflexive);

        let (peer_a_res, peer_b_res) = tokio::join!(
            punch_udp_hole_async(&sock_a, &cand_b.candidates, token, Duration::from_secs(2)),
            punch_udp_hole_async(&sock_b, &cand_a.candidates, token, Duration::from_secs(2)),
        );
        let peer_for_a = peer_a_res.unwrap();
        let peer_for_b = peer_b_res.unwrap();

        let (sess_a_res, sess_b_res) = tokio::join!(
            node_a.resume_via_punched_udp(sock_a, peer_for_a, token, fp_b, Duration::from_secs(5)),
            node_b.resume_via_punched_udp(sock_b, peer_for_b, token, fp_a, Duration::from_secs(5)),
        );
        let sess_a = sess_a_res.unwrap();
        let sess_b = sess_b_res.unwrap();
        assert_eq!(sess_a.connection_path(), ConnectionPath::DirectWan);
        assert_eq!(
            sess_a.transport_path_kind(),
            direct_path_kind_for(peer_for_a)
        );
        // Verify RFC 8446 TLS 1.3 keying material exporter matches identically on both endpoints.
        let exp_a = sess_a
            .export_p2p_v2_secret()
            .expect("TLS 1.3 exporter on A");
        let exp_b = sess_b
            .export_p2p_v2_secret()
            .expect("TLS 1.3 exporter on B");
        assert_eq!(exp_a, exp_b);

        sess_a
            .send_raw_datagram(bytes::Bytes::from_static(b"hello-p2p"))
            .unwrap();
        let got = timeout(Duration::from_secs(2), sess_b.recv_raw_datagram())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(got.as_ref(), b"hello-p2p");

        sess_a.close("test done");
        sess_b.close("test done");
        stun_task.abort();
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn dual_stack_establish_direct_p2p_prefers_ipv6_and_falls_back_when_ipv6_drops_quic_initial()
     {
        if UdpSocket::bind((Ipv6Addr::LOCALHOST, 0)).is_err() {
            return;
        }
        let (stun_v4, stun_task) = spawn_loopback_stun_v4().await;
        let (node_init, fp_init, node_resp, fp_resp) = make_paired_nodes();
        let token = generate_p2p_punch_token().unwrap();

        let disc_opts = P2pDiscoveryOptions {
            stun_timeout: Duration::from_secs(2),
            enable_ipv6: true,
            enable_port_mapping: false,
            extra_ipv6_local_addrs: vec![Ipv6Addr::LOCALHOST],
            ..P2pDiscoveryOptions::default()
        };
        let (b_init, b_resp) = tokio::join!(
            P2pPathBundle::prepare(stun_v4, token, &disc_opts),
            P2pPathBundle::prepare(stun_v4, token, &disc_opts),
        );
        let b_init = b_init.unwrap();
        let b_resp = b_resp.unwrap();
        let init_wire = b_init.wire_candidates();
        let resp_wire = b_resp.wire_candidates();

        let punch_opts = P2pPunchOptions {
            overall_timeout: Duration::from_secs(3),
            ipv6_head_start: Duration::from_millis(150),
            enable_symmetric_birthday: false,
            ..P2pPunchOptions::default()
        };

        // 1. Both IPv6 and IPv4 healthy -> IPv6 wins.
        let (res_init, res_resp) = tokio::join!(
            node_init.establish_direct_p2p(
                b_init,
                &resp_wire,
                PunchRole::Initiator,
                fp_resp,
                &punch_opts,
                Duration::from_secs(5),
            ),
            node_resp.establish_direct_p2p(
                b_resp,
                &init_wire,
                PunchRole::Responder,
                fp_init,
                &punch_opts,
                Duration::from_secs(5),
            ),
        );
        let (sess_init, strat_init, pk_init) = res_init.expect("initiator IPv6");
        let (sess_resp, strat_resp, pk_resp) = res_resp.expect("responder IPv6");
        assert_eq!(strat_init, PunchStrategy::DirectIpv6);
        assert_eq!(strat_resp, PunchStrategy::DirectIpv6);
        assert_eq!(sess_init.transport_path_kind(), pk_init);
        assert_eq!(sess_resp.transport_path_kind(), pk_resp);
        sess_init.close("done");
        sess_resp.close("done");

        // 2. IPv6 MTU/firewall blackhole: passes 24-byte UBHP probes/ACKs so IPv6 wins Initiator's
        //    punch race, but drops all >= 1200-byte QUIC Initials! Initiator MUST fall back to its
        //    retained IPv4 path and complete mTLS 1.3 QUIC with Responder!
        let token2 = generate_p2p_punch_token().unwrap();
        let (b_init2, b_resp2) = tokio::join!(
            P2pPathBundle::prepare(stun_v4, token2, &disc_opts),
            P2pPathBundle::prepare(stun_v4, token2, &disc_opts),
        );
        let b_init2 = b_init2.unwrap();
        let b_resp2 = b_resp2.unwrap();
        let resp_v6_real = b_resp2.v6_socket.as_ref().unwrap().local_addr().unwrap();
        let init_v6_real = b_init2.v6_socket.as_ref().unwrap().local_addr().unwrap();

        let mtu_proxy = TokioUdpSocket::bind((Ipv6Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let mtu_proxy_addr = mtu_proxy.local_addr().unwrap();
        let mtu_proxy_task = tokio::spawn(async move {
            let mut buf = vec![0u8; 2048];
            while let Ok((n, src)) = mtu_proxy.recv_from(&mut buf).await {
                if n >= QUIC_MIN_INITIAL_DATAGRAM_LEN {
                    continue; // Simulate IPv6 PMTUD blackhole dropping QUIC Initials!
                }
                let dst = if src == init_v6_real {
                    resp_v6_real
                } else {
                    init_v6_real
                };
                let _ = mtu_proxy.send_to(&buf[..n], dst).await;
            }
        });

        let mut init_wire2 = b_init2.wire_candidates();
        let mut resp_wire2 = b_resp2.wire_candidates();
        for addr in &mut init_wire2 {
            if addr.is_ipv6() {
                *addr = mtu_proxy_addr;
            }
        }
        for addr in &mut resp_wire2 {
            if addr.is_ipv6() {
                *addr = mtu_proxy_addr;
            }
        }

        let (r2_init, r2_resp) = tokio::join!(
            node_init.establish_direct_p2p(
                b_init2,
                &resp_wire2,
                PunchRole::Initiator,
                fp_resp,
                &punch_opts,
                Duration::from_millis(900),
            ),
            node_resp.establish_direct_p2p(
                b_resp2,
                &init_wire2,
                PunchRole::Responder,
                fp_init,
                &punch_opts,
                Duration::from_secs(5),
            ),
        );
        let (s2_init, st2_init, pk2_init) =
            r2_init.expect("initiator must fall back to IPv4 after IPv6 QUIC Initial blackhole");
        let (s2_resp, st2_resp, pk2_resp) = r2_resp.expect("responder must accept IPv4 fallback");
        assert_eq!(st2_init, PunchStrategy::SimultaneousIpv4);
        assert_eq!(st2_resp, PunchStrategy::SimultaneousIpv4);
        assert!(s2_init.remote_addr().is_ipv4());
        assert!(s2_resp.remote_addr().is_ipv4());
        assert_eq!(s2_init.transport_path_kind(), pk2_init);
        assert_eq!(s2_resp.transport_path_kind(), pk2_resp);
        s2_init.close("done");
        s2_resp.close("done");
        mtu_proxy_task.abort();
        stun_task.abort();
    }

    #[tokio::test]
    async fn responder_keeps_same_family_alternatives_alive_when_first_ack_source_stalls() {
        let (node_init, fp_init, node_resp, fp_resp) = make_paired_nodes();
        let token = generate_p2p_punch_token().unwrap();

        let sock_resp = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let resp_addr = sock_resp.local_addr().unwrap();
        let sock_init_real = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let init_real_addr = sock_init_real.local_addr().unwrap();
        let stalled_src = TokioUdpSocket::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let stalled_addr = stalled_src.local_addr().unwrap();

        let bundle_resp = P2pPathBundle {
            v4_socket: Some(sock_resp),
            v6_socket: None,
            port_mapping: None,
            punch_token: token,
            candidates: vec![P2pCandidate::new(
                resp_addr,
                CandidateOrigin::StunPrimaryIpv4,
            )],
            nat_profile: NatProfile::default(),
            physical_bind_ipv4: None,
        };
        let resp_opts = P2pPunchOptions {
            overall_timeout: Duration::from_secs(3),
            enable_symmetric_birthday: false,
            ..P2pPunchOptions::default()
        };

        // Stalled source #1 sends valid UBHP PROBE + ACK to Responder FIRST, but NEVER sends QUIC!
        // Responder (`WaitForQuicInitial`) must NOT lock `primary_v4` onto `stalled_addr`; when
        // real Initiator source #2 punches & sends QUIC Initial later, Responder must complete QUIC
        // with `init_real_addr`!
        let stall_task = tokio::spawn(async move {
            let probe = encode_p2p_punch_packet(PUNCH_OP_PROBE, token);
            let ack = encode_p2p_punch_packet(PUNCH_OP_ACK, token);
            let _ = stalled_src.send_to(&probe, resp_addr).await;
            let _ = stalled_src.send_to(&ack, resp_addr).await;
        });

        let cands = [stalled_addr, init_real_addr];
        let (res_init, res_resp) = tokio::join!(
            async {
                tokio::time::sleep(Duration::from_millis(80)).await;
                let peer = punch_udp_hole_async(
                    &sock_init_real,
                    &[resp_addr],
                    token,
                    Duration::from_secs(2),
                )
                .await?;
                node_init
                    .resume_via_punched_udp(
                        sock_init_real,
                        peer,
                        token,
                        fp_resp,
                        Duration::from_secs(4),
                    )
                    .await
            },
            node_resp.establish_direct_p2p(
                bundle_resp,
                &cands,
                PunchRole::Responder,
                fp_init,
                &resp_opts,
                Duration::from_secs(4),
            ),
        );
        let s_init = res_init.expect("real initiator must succeed on same IPv4 family");
        let (s_resp, _, _) = res_resp.expect("responder must not lock onto stalled ACK source");
        assert_eq!(s_resp.remote_addr(), init_real_addr);
        s_init.close("done");
        s_resp.close("done");
        stall_task.abort();
    }

    #[tokio::test]
    async fn malformed_and_forged_quic_datagrams_on_ipv4_cannot_break_responder_ipv6_win() {
        if UdpSocket::bind((Ipv6Addr::LOCALHOST, 0)).is_err() {
            return;
        }
        let (stun_v4, stun_task) = spawn_loopback_stun_v4().await;
        let (node_init, fp_init, node_resp, fp_resp) = make_paired_nodes();
        let token = generate_p2p_punch_token().unwrap();

        let disc_opts = P2pDiscoveryOptions {
            stun_timeout: Duration::from_secs(2),
            enable_ipv6: true,
            enable_port_mapping: false,
            extra_ipv6_local_addrs: vec![Ipv6Addr::LOCALHOST],
            ..P2pDiscoveryOptions::default()
        };
        let (b_init, b_resp) = tokio::join!(
            P2pPathBundle::prepare(stun_v4, token, &disc_opts),
            P2pPathBundle::prepare(stun_v4, token, &disc_opts),
        );
        let b_init = b_init.unwrap();
        let b_resp = b_resp.unwrap();
        let resp_v4_addr = b_resp.v4_socket.as_ref().unwrap().local_addr().unwrap();
        let init_wire = b_init.wire_candidates();
        let resp_wire = b_resp.wire_candidates();

        let attacker = TokioUdpSocket::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let attack_task = tokio::spawn(async move {
            let probe = encode_p2p_punch_packet(PUNCH_OP_PROBE, token);
            let _ = attacker.send_to(&probe, resp_v4_addr).await;
            tokio::time::sleep(Duration::from_millis(15)).await;
            let mut short_pkt = vec![0xC0u8; 80];
            short_pkt[1..5].copy_from_slice(&1u32.to_be_bytes());
            let _ = attacker.send_to(&short_pkt, resp_v4_addr).await;
            let mut bogus_initial = vec![0xAAu8; 1200];
            bogus_initial[0] = 0xC3;
            bogus_initial[1..5].copy_from_slice(&0x0000_0001u32.to_be_bytes());
            bogus_initial[5] = 8;
            bogus_initial[14] = 8;
            let _ = attacker.send_to(&bogus_initial, resp_v4_addr).await;
        });

        let punch_opts = P2pPunchOptions {
            overall_timeout: Duration::from_secs(3),
            ipv6_head_start: Duration::from_millis(150),
            enable_symmetric_birthday: false,
            ..P2pPunchOptions::default()
        };

        let (res_init, res_resp) = tokio::join!(
            async {
                tokio::time::sleep(Duration::from_millis(80)).await;
                node_init
                    .establish_direct_p2p(
                        b_init,
                        &resp_wire,
                        PunchRole::Initiator,
                        fp_resp,
                        &punch_opts,
                        Duration::from_secs(5),
                    )
                    .await
            },
            node_resp.establish_direct_p2p(
                b_resp,
                &init_wire,
                PunchRole::Responder,
                fp_init,
                &punch_opts,
                Duration::from_secs(5),
            ),
        );
        let (s_init, strat_init, _) = res_init.expect("initiator IPv6 must succeed");
        let (s_resp, strat_resp, _) = res_resp.expect("responder must stay alive on IPv6");
        assert_eq!(strat_init, PunchStrategy::DirectIpv6);
        assert_eq!(strat_resp, PunchStrategy::DirectIpv6);
        s_init.close("done");
        s_resp.close("done");
        attack_task.abort();
        stun_task.abort();
    }

    #[tokio::test]
    async fn primary_v4_preserves_verified_peers_across_phase1_phase2_boundary() {
        let (node_init, fp_init, node_resp, fp_resp) = make_paired_nodes();
        let token = generate_p2p_punch_token().unwrap();
        let v2_secret = P2pV2Secret::new([0x3Eu8; 32]);

        let sock_init = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let sock_resp = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let init_addr = sock_init.local_addr().unwrap();
        let resp_addr = sock_resp.local_addr().unwrap();

        let sym_profile = NatProfile {
            ipv4_behavior: NatMappingBehavior::RandomSymmetric,
            ..NatProfile::default()
        };
        let bundle_resp = P2pPathBundle {
            v4_socket: Some(sock_resp),
            v6_socket: None,
            port_mapping: None,
            punch_token: token,
            candidates: vec![P2pCandidate::new(
                resp_addr,
                CandidateOrigin::StunPrimaryIpv4,
            )],
            nat_profile: sym_profile,
            physical_bind_ipv4: None,
        };
        let resp_opts = P2pPunchOptions {
            overall_timeout: Duration::from_secs(3),
            attempt_id: 77,
            birthday_delay: Duration::from_millis(120),
            enable_symmetric_birthday: true,
            peer_supports_symmetric_v2: true,
            symmetric_v2_secret: Some(v2_secret),
            verified_peer_ipv4: Some(Ipv4Addr::LOCALHOST),
            birthday_socket_count: 6,
            birthday_spray_count: 24,
            allow_non_public_birthday: true,
            birthday_port_range: Some((55_000, 55_100)),
            ..P2pPunchOptions::default()
        };

        let blackhole = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let bh_cands = [blackhole.local_addr().unwrap()];
        let probe = encode_p2p_punch_packet(PUNCH_OP_PROBE, token);
        let (res_init, res_resp) = tokio::join!(
            async {
                tokio::time::sleep(Duration::from_millis(25)).await;
                let _ = sock_init.send_to(&probe, resp_addr);
                tokio::time::sleep(Duration::from_millis(180)).await;
                node_init
                    .resume_via_punched_udp(
                        sock_init,
                        resp_addr,
                        token,
                        fp_resp,
                        Duration::from_secs(4),
                    )
                    .await
            },
            node_resp.establish_direct_p2p(
                bundle_resp,
                &bh_cands,
                PunchRole::Responder,
                fp_init,
                &resp_opts,
                Duration::from_secs(4),
            ),
        );
        let s_init = res_init.expect("initiator QUIC across boundary");
        let (s_resp, strat_resp, _) =
            res_resp.expect("responder continuous primary_v4 across boundary");
        assert_eq!(strat_resp, PunchStrategy::SimultaneousIpv4);
        assert_eq!(s_resp.remote_addr(), init_addr);
        s_init.close("done");
        s_resp.close("done");
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn simulated_symmetric_symmetric_nat_completes_ubh2_despite_captured_phase1_token() {
        let (node_init, fp_init, node_resp, fp_resp) = make_paired_nodes();
        let token = generate_p2p_punch_token().unwrap();
        let v2_secret = P2pV2Secret::new([0x99u8; 32]);

        // Endpoint-dependent Symmetric NAT forwarder pair + Phase-1 eavesdropper:
        // - Phase-1 advertised STUN sockets (`eavesdrop_a`, `eavesdrop_b`) capture the raw Phase-1
        //   `UBHP` `punch_token` and drop all Phase-1 packets (modeling strict symmetric NAT).
        // - The eavesdropper tries to spoof a Phase-2 `UBH2 ACK` using the captured Phase-1 token
        //   and known `attempt_id` — which MUST be rejected!
        // - Two strict symmetric NAT external ports (`nat_a_ext`, `nat_b_ext`) enforce
        //   endpoint-dependent mapping + strict Address+Port-Dependent inbound filtering: neither
        //   peer receives any packet until BOTH sides have opened matching outbound pinholes!
        let eavesdrop_a = TokioUdpSocket::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let eavesdrop_b = TokioUdpSocket::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let fake_init_stun = eavesdrop_a.local_addr().unwrap();
        let fake_resp_stun = eavesdrop_b.local_addr().unwrap();
        let captured_token_count = Arc::new(AtomicUsize::new(0));
        let cap_clone = Arc::clone(&captured_token_count);
        let eavesdrop_task = tokio::spawn(async move {
            let mut buf = [0u8; 128];
            while let Ok((n, src)) = eavesdrop_b.recv_from(&mut buf).await {
                if n == PUNCH_PACKET_LEN && &buf[0..4] == b"UBHP" {
                    cap_clone.fetch_add(1, Ordering::Relaxed);
                    // Attempt to spoof a UBH2 ACK using the captured Phase-1 token!
                    let mut forged_sec = [0u8; 32];
                    forged_sec[..16].copy_from_slice(&buf[8..24]);
                    let fake_auth =
                        Ubh2Auth::new(P2pV2Secret::new(forged_sec), 9001, PunchRole::Responder);
                    let _ = eavesdrop_b
                        .send_to(&fake_auth.encode_ack([0; 8]), src)
                        .await;
                }
            }
        });

        let nat_a_ext = Arc::new(
            TokioUdpSocket::bind((Ipv4Addr::LOCALHOST, 0))
                .await
                .unwrap(),
        );
        let nat_b_ext = Arc::new(
            TokioUdpSocket::bind((Ipv4Addr::LOCALHOST, 0))
                .await
                .unwrap(),
        );
        let nat_a_addr = nat_a_ext.local_addr().unwrap();
        let nat_b_addr = nat_b_ext.local_addr().unwrap();

        let range_for_init = (
            nat_b_addr.port().saturating_sub(24).max(1024),
            nat_b_addr.port().saturating_add(24),
        );
        let range_for_resp = (
            nat_a_addr.port().saturating_sub(24).max(1024),
            nat_a_addr.port().saturating_add(24),
        );

        let a_internal: Arc<StdMutex<Option<SocketAddr>>> = Arc::new(StdMutex::new(None));
        let b_internal: Arc<StdMutex<Option<SocketAddr>>> = Arc::new(StdMutex::new(None));
        let a_nat = Arc::clone(&nat_a_ext);
        let b_nat = Arc::clone(&nat_b_ext);
        let a_int_1 = Arc::clone(&a_internal);
        let b_int_1 = Arc::clone(&b_internal);
        let bridge_a_to_b = tokio::spawn(async move {
            let mut buf = vec![0u8; 2048];
            while let Ok((n, src)) = b_nat.recv_from(&mut buf).await {
                let mapped_a = {
                    let mut a_lock = a_int_1.lock().unwrap();
                    *a_lock.get_or_insert(src)
                };
                if src != mapped_a {
                    continue;
                }
                let target_b = *b_int_1.lock().unwrap();
                if let Some(target_b) = target_b {
                    let _ = a_nat.send_to(&buf[..n], target_b).await;
                }
            }
        });
        let a_nat2 = Arc::clone(&nat_a_ext);
        let b_nat2 = Arc::clone(&nat_b_ext);
        let a_int_2 = Arc::clone(&a_internal);
        let b_int_2 = Arc::clone(&b_internal);
        let bridge_b_to_a = tokio::spawn(async move {
            let mut buf = vec![0u8; 2048];
            while let Ok((n, src)) = a_nat2.recv_from(&mut buf).await {
                let mapped_b = {
                    let mut b_lock = b_int_2.lock().unwrap();
                    *b_lock.get_or_insert(src)
                };
                if src != mapped_b {
                    continue;
                }
                let target_a = *a_int_2.lock().unwrap();
                if let Some(target_a) = target_a {
                    let _ = b_nat2.send_to(&buf[..n], target_a).await;
                }
            }
        });

        let sock_init = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let sock_resp = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();

        let sym_profile = NatProfile {
            ipv4_behavior: NatMappingBehavior::RandomSymmetric,
            ..NatProfile::default()
        };
        let bundle_init = P2pPathBundle {
            v4_socket: Some(sock_init),
            v6_socket: None,
            port_mapping: None,
            punch_token: token,
            candidates: vec![P2pCandidate::new(
                fake_init_stun,
                CandidateOrigin::StunPrimaryIpv4,
            )],
            nat_profile: sym_profile.clone(),
            physical_bind_ipv4: None,
        };
        let bundle_resp = P2pPathBundle {
            v4_socket: Some(sock_resp),
            v6_socket: None,
            port_mapping: None,
            punch_token: token,
            candidates: vec![P2pCandidate::new(
                fake_resp_stun,
                CandidateOrigin::StunPrimaryIpv4,
            )],
            nat_profile: sym_profile,
            physical_bind_ipv4: None,
        };

        let opts_init = P2pPunchOptions {
            overall_timeout: Duration::from_secs(4),
            attempt_id: 9001,
            birthday_delay: Duration::from_millis(120),
            enable_symmetric_birthday: true,
            peer_supports_symmetric_v2: true,
            symmetric_v2_secret: Some(v2_secret),
            verified_peer_ipv4: Some(Ipv4Addr::LOCALHOST),
            birthday_socket_count: 8,
            birthday_spray_count: 64,
            allow_non_public_birthday: true,
            birthday_port_range: Some(range_for_init),
            ..P2pPunchOptions::default()
        };
        let opts_resp = P2pPunchOptions {
            birthday_port_range: Some(range_for_resp),
            ..opts_init.clone()
        };

        let resp_cands = [fake_resp_stun];
        let init_cands = [fake_init_stun];
        let (r_init, r_resp) = tokio::join!(
            node_init.establish_direct_p2p(
                bundle_init,
                &resp_cands,
                PunchRole::Initiator,
                fp_resp,
                &opts_init,
                Duration::from_secs(5),
            ),
            node_resp.establish_direct_p2p(
                bundle_resp,
                &init_cands,
                PunchRole::Responder,
                fp_init,
                &opts_resp,
                Duration::from_secs(5),
            ),
        );
        let (s_init, strat_init, _) = r_init.expect("initiator symmetric UBH2 QUIC");
        let (s_resp, strat_resp, _) = r_resp.expect("responder symmetric UBH2 QUIC");
        assert_eq!(strat_init, PunchStrategy::SymmetricBirthdayIpv4);
        assert_eq!(strat_resp, PunchStrategy::SymmetricBirthdayIpv4);
        assert!(
            captured_token_count.load(Ordering::Relaxed) >= 1,
            "Phase 1 eavesdropper should have captured UBHP probes yet failed to spoof Phase 2"
        );

        s_init
            .send_raw_datagram(Bytes::from_static(b"sym-nat-ok"))
            .unwrap();
        let got = timeout(Duration::from_secs(2), s_resp.recv_raw_datagram())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(got.as_ref(), b"sym-nat-ok");

        s_init.close("done");
        s_resp.close("done");
        eavesdrop_task.abort();
        bridge_a_to_b.abort();
        bridge_b_to_a.abort();
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn frozen_v03x_legacy_peer_interoperates_in_both_roles_and_never_triggers_birthday_spray()
    {
        if UdpSocket::bind((Ipv6Addr::LOCALHOST, 0)).is_err() {
            return;
        }
        let (stun_v4, stun_task) = spawn_loopback_stun_v4().await;
        let (node_init, fp_init, node_resp, fp_resp) = make_paired_nodes();

        let disc_opts = P2pDiscoveryOptions {
            stun_timeout: Duration::from_secs(2),
            enable_ipv6: true,
            enable_port_mapping: false,
            extra_ipv6_local_addrs: vec![Ipv6Addr::LOCALHOST],
            ..P2pDiscoveryOptions::default()
        };
        let punch_opts = P2pPunchOptions {
            overall_timeout: Duration::from_secs(3),
            enable_symmetric_birthday: true,
            peer_supports_symmetric_v2: false,
            symmetric_v2_secret: None,
            verified_peer_ipv4: Some(Ipv4Addr::LOCALHOST),
            allow_non_public_birthday: true,
            ..P2pPunchOptions::default()
        };

        // Case A: New dual-stack Initiator <-> Frozen v0.3.x IPv4-only Responder.
        let tok_a = generate_p2p_punch_token().unwrap();
        let mut new_init = P2pPathBundle::prepare(stun_v4, tok_a, &disc_opts)
            .await
            .unwrap();
        new_init.nat_profile.ipv4_behavior = NatMappingBehavior::RandomSymmetric;
        let new_wire_a = new_init.wire_candidates();
        assert!(new_wire_a.iter().any(SocketAddr::is_ipv6));
        assert!(
            select_verified_birthday_target(&new_init.nat_profile, &new_wire_a, &punch_opts)
                .is_none()
        );

        let leg_sock_resp = bind_p2p_udp_socket(stun_v4).unwrap();
        let leg_cand_resp =
            discover_wan_udp_candidates(&leg_sock_resp, stun_v4, Duration::from_secs(2))
                .await
                .unwrap();

        let (sa_init, sa_resp) = tokio::join!(
            node_init.establish_direct_p2p(
                new_init,
                &leg_cand_resp.candidates,
                PunchRole::Initiator,
                fp_resp,
                &punch_opts,
                Duration::from_secs(5),
            ),
            async {
                let peer = frozen_v03x_punch_udp_hole(
                    &leg_sock_resp,
                    &new_wire_a,
                    tok_a,
                    Duration::from_secs(3),
                    false,
                )
                .await?;
                node_resp
                    .resume_via_punched_udp(
                        leg_sock_resp,
                        peer,
                        tok_a,
                        fp_init,
                        Duration::from_secs(5),
                    )
                    .await
            }
        );
        sa_init
            .expect("new initiator <-> frozen v0.3.x responder")
            .0
            .close("done");
        sa_resp
            .expect("frozen v0.3.x responder <-> new initiator")
            .close("done");

        // Case B: Frozen v0.3.x IPv4-only Initiator (WITH LOST FINAL ACK!) <-> New dual-stack Responder.
        let tok_b = generate_p2p_punch_token().unwrap();
        let leg_sock_init = bind_p2p_udp_socket(stun_v4).unwrap();
        let leg_cand_init =
            discover_wan_udp_candidates(&leg_sock_init, stun_v4, Duration::from_secs(2))
                .await
                .unwrap();
        let new_resp = P2pPathBundle::prepare(stun_v4, tok_b, &disc_opts)
            .await
            .unwrap();
        let new_wire_b = new_resp.wire_candidates();

        let (sb_init, sb_resp) = tokio::join!(
            async {
                let peer = frozen_v03x_punch_udp_hole(
                    &leg_sock_init,
                    &new_wire_b,
                    tok_b,
                    Duration::from_secs(3),
                    true,
                )
                .await?;
                node_init
                    .resume_via_punched_udp(
                        leg_sock_init,
                        peer,
                        tok_b,
                        fp_resp,
                        Duration::from_secs(5),
                    )
                    .await
            },
            node_resp.establish_direct_p2p(
                new_resp,
                &leg_cand_init.candidates,
                PunchRole::Responder,
                fp_init,
                &punch_opts,
                Duration::from_secs(5),
            ),
        );
        sb_init
            .expect("frozen v0.3.x initiator (lost ACK) <-> new responder")
            .close("done");
        sb_resp
            .expect("new responder <-> frozen v0.3.x initiator (lost ACK)")
            .0
            .close("done");
        stun_task.abort();
    }

    #[tokio::test]
    async fn bundle_prepare_handles_split_route_and_out_of_order_aux_stun_classification() {
        let primary_stun = TokioUdpSocket::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let primary_addr = primary_stun.local_addr().unwrap();
        let aux1 = TokioUdpSocket::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let aux1_addr = aux1.local_addr().unwrap();
        let aux2 = TokioUdpSocket::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let aux2_addr = aux2.local_addr().unwrap();

        let spawn_fixed = |sock: TokioUdpSocket, port: u16, delay: Duration| {
            tokio::spawn(async move {
                let mut rx = [0u8; 64];
                let mut resp = [0u8; STUN_MAX_RESPONSE_LEN];
                if let Ok(Ok((n, src))) =
                    timeout(Duration::from_secs(2), sock.recv_from(&mut rx)).await
                    && let Some(tx_id) = parse_stun_binding_request(&rx[..n])
                {
                    if !delay.is_zero() {
                        tokio::time::sleep(delay).await;
                    }
                    let mapped = SocketAddr::new(src.ip(), port);
                    let len = encode_stun_binding_response_into(tx_id, mapped, &mut resp);
                    let _ = sock.send_to(&resp[..len], src).await;
                }
            })
        };
        let t0 = spawn_fixed(primary_stun, 40_000, Duration::ZERO);
        let t1 = spawn_fixed(aux1, 41_000, Duration::from_millis(60));
        let t2 = spawn_fixed(aux2, 41_002, Duration::ZERO);

        let opts = P2pDiscoveryOptions {
            stun_timeout: Duration::from_secs(2),
            enable_ipv6: false,
            enable_port_mapping: false,
            extra_ipv4_aux_stun_servers: vec![aux1_addr, aux2_addr],
            ..P2pDiscoveryOptions::default()
        };
        let bundle = P2pPathBundle::prepare(primary_addr, [0x22; 16], &opts)
            .await
            .expect("bundle prepare with split-route & reordered aux STUN");

        assert_eq!(
            bundle.nat_profile.ipv4_behavior,
            NatMappingBehavior::SequentialSymmetric { stride: 2 },
        );
        let predicted: Vec<u16> = bundle
            .candidates
            .iter()
            .filter(|c| c.origin == CandidateOrigin::PredictedSymmetricIpv4)
            .map(|c| c.addr.port())
            .collect();
        assert_eq!(predicted, vec![41_004, 41_006]);
        t0.abort();
        t1.abort();
        t2.abort();
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn lease_ownership_releases_on_unused_bundle_cancelled_race_and_dropped_punched_path() {
        let dead_primary = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let dead_addr = dead_primary.local_addr().unwrap();

        // 1. Dead primary STUN + live aux STUN -> IPv4 path succeeds.
        let (aux_addr, aux_task) = spawn_loopback_stun_v4().await;
        let opts_aux = P2pDiscoveryOptions {
            stun_timeout: Duration::from_millis(250),
            enable_ipv6: false,
            enable_port_mapping: false,
            extra_ipv4_aux_stun_servers: vec![aux_addr],
            ..P2pDiscoveryOptions::default()
        };
        let b_aux = P2pPathBundle::prepare(dead_addr, [0x33; 16], &opts_aux)
            .await
            .expect("auxiliary STUN must keep IPv4 path alive when primary STUN fails");
        assert!(b_aux.v4_socket.is_some());
        aux_task.abort();

        // 2. Mock PCP gateway counting every lifetime=0 deletion across all ownership transitions.
        let pcp_gw = TokioUdpSocket::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let pcp_gw_addr = pcp_gw.local_addr().unwrap();
        let public_ip = Ipv4Addr::new(114, 114, 114, 99);
        let deleted = Arc::new(AtomicUsize::new(0));
        let deleted_clone = Arc::clone(&deleted);
        let pcp_task = tokio::spawn(async move {
            let mut rx = [0u8; 128];
            for _ in 0..16 {
                if let Ok(Ok((n, src))) =
                    timeout(Duration::from_secs(4), pcp_gw.recv_from(&mut rx)).await
                    && n >= 60
                {
                    let req_life = u32::from_be_bytes([rx[4], rx[5], rx[6], rx[7]]);
                    if req_life == 0 {
                        deleted_clone.fetch_add(1, Ordering::Relaxed);
                    }
                    let mut resp = [0u8; 60];
                    resp[0] = 2;
                    resp[1] = 0x81;
                    resp[4..8].copy_from_slice(&req_life.to_be_bytes());
                    resp[24..36].copy_from_slice(&rx[24..36]);
                    resp[36] = 17;
                    resp[40..42].copy_from_slice(&rx[40..42]);
                    let ext_port = if req_life == 0 { 0u16 } else { 52_000u16 };
                    resp[42..44].copy_from_slice(&ext_port.to_be_bytes());
                    resp[54] = 0xFF;
                    resp[55] = 0xFF;
                    resp[56..60].copy_from_slice(&public_ip.octets());
                    let _ = pcp_gw.send_to(&resp, src).await;
                }
            }
        });

        let acquire = |port: u16| async move {
            OwnedPortMapping::new(
                super::super::port_map::try_pcp_map_udp(
                    Ipv4Addr::LOCALHOST,
                    pcp_gw_addr,
                    port,
                    1_800,
                    Duration::from_secs(1),
                )
                .await
                .expect("mock PCP lease"),
            )
        };

        // Transition A: Dropping unused P2pPathBundle (dead STUN + PCP lease).
        let opts_pm = P2pDiscoveryOptions {
            stun_timeout: Duration::from_millis(120),
            enable_ipv6: false,
            enable_port_mapping: false,
            ..P2pDiscoveryOptions::default()
        };
        let b_pm = P2pPathBundle::prepare_internal(
            dead_addr,
            [0x44; 16],
            &opts_pm,
            Some(acquire(52_000).await),
        )
        .await
        .expect("port mapping must keep IPv4 path alive even when STUN fails");
        assert!(b_pm.port_mapping().is_some());
        drop(b_pm);
        assert!(
            poll_until(Duration::from_secs(1), || deleted.load(Ordering::Relaxed)
                >= 1)
            .await,
            "dropping unused bundle must release PCP lease"
        );

        // Transition B: Cancelling `race_punch` mid-flight releases its OwnedPortMapping!
        let sock_cancel = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port_cancel = sock_cancel.local_addr().unwrap().port();
        let b_cancel = P2pPathBundle {
            v4_socket: Some(sock_cancel),
            v6_socket: None,
            port_mapping: Some(acquire(port_cancel).await),
            punch_token: [0x66; 16],
            candidates: Vec::new(),
            nat_profile: NatProfile::default(),
            physical_bind_ipv4: None,
        };
        let cancel_opts = P2pPunchOptions {
            overall_timeout: Duration::from_secs(5),
            enable_symmetric_birthday: false,
            ..P2pPunchOptions::default()
        };
        let _ = timeout(
            Duration::from_millis(60),
            b_cancel.race_punch(&[dead_addr], PunchRole::Initiator, &cancel_opts),
        )
        .await;
        assert!(
            poll_until(Duration::from_secs(1), || deleted.load(Ordering::Relaxed)
                >= 2)
            .await,
            "cancelling race_punch mid-flight must release PCP lease"
        );

        // Transition C: LAN shortcut releases unused lease; WAN punched path keeps it until dropped.
        let mapped_sock = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let mapped_port = mapped_sock.local_addr().unwrap().port();
        let lan_punched = finalize_punched_path(
            ReadySocket {
                socket: mapped_sock.try_clone().unwrap(),
                peer_addr: SocketAddr::from((Ipv4Addr::new(192, 168, 1, 50), 40_000)),
                kind: WinningSocketKind::PrimaryV4,
                initial_datagram: None,
                v2_state: None,
            },
            [0x55; 16],
            Duration::from_millis(5),
            Some(acquire(mapped_port).await),
        );
        assert_eq!(lan_punched.path_kind, TransportPathKind::DirectLan);
        assert_eq!(lan_punched.strategy, PunchStrategy::SimultaneousIpv4);
        assert!(lan_punched.port_mapping().is_none());
        assert!(
            poll_until(Duration::from_secs(1), || deleted.load(Ordering::Relaxed)
                >= 3)
            .await,
            "LAN shortcut must release unused gateway lease"
        );

        let wan_punched = finalize_punched_path(
            ReadySocket {
                socket: mapped_sock,
                peer_addr: SocketAddr::from((Ipv4Addr::new(114, 114, 114, 114), 40_000)),
                kind: WinningSocketKind::PrimaryV4,
                initial_datagram: None,
                v2_state: None,
            },
            [0x55; 16],
            Duration::from_millis(5),
            Some(acquire(mapped_port).await),
        );
        assert_eq!(wan_punched.path_kind, TransportPathKind::DirectWanIpv4);
        assert_eq!(wan_punched.strategy, PunchStrategy::PortMappedIpv4);
        assert!(wan_punched.port_mapping().is_some());
        // Dropping an unconsumed PunchedPath must ALSO release its gateway lease!
        drop(wan_punched);
        assert!(
            poll_until(Duration::from_secs(1), || deleted.load(Ordering::Relaxed)
                >= 4)
            .await,
            "dropping unconsumed PunchedPath must release gateway lease"
        );

        // Transition D: Dropping all PeerSession handles stops renewal task and releases lease!
        let (node_a, fp_a, node_b, fp_b) = make_paired_nodes();
        let sa_sock = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let sb_sock = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let sa_port = sa_sock.local_addr().unwrap().port();
        let sa_addr = sa_sock.local_addr().unwrap();
        let sb_addr = sb_sock.local_addr().unwrap();
        let tok_d = generate_p2p_punch_token().unwrap();
        let (sess_a, sess_b) = tokio::join!(
            node_a.resume_via_punched_udp_internal(
                sa_sock,
                sb_addr,
                tok_d,
                TransportPathKind::DirectWanIpv4,
                None,
                None,
                Some(acquire(sa_port).await),
                fp_b,
                Duration::from_secs(5),
            ),
            node_b.resume_via_punched_udp(sb_sock, sa_addr, tok_d, fp_a, Duration::from_secs(5)),
        );
        let sess_a = sess_a.unwrap();
        let sess_b = sess_b.unwrap();
        assert!(sess_a.port_mapping().is_some());
        // Drop all PeerSession clones WITHOUT calling `close()` — lease manager MUST exit and release!
        drop(sess_a);
        assert!(
            poll_until(Duration::from_secs(1), || deleted.load(Ordering::Relaxed)
                >= 5)
            .await,
            "dropping all PeerSession handles must stop lease manager and release mapping"
        );
        sess_b.close("done");
        pcp_task.abort();
    }

    #[tokio::test]
    async fn punch_udp_hole_times_out_cleanly_on_unreachable_symmetric_nat() {
        let sock = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let blackhole = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let token = generate_p2p_punch_token().unwrap();
        let err = punch_udp_hole_async(
            &sock,
            &[blackhole.local_addr().unwrap()],
            token,
            Duration::from_millis(160),
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("timed out"));
    }

    #[test]
    fn dns_a_query_and_response_parser_filters_fake_ip_and_rejects_malformed() {
        let tx_id = 0x42A7_u16;
        let query = encode_dns_a_query("stun.chat.bilibili.com", tx_id).unwrap();
        assert_eq!(&query[0..2], &tx_id.to_be_bytes());
        assert!(encode_dns_a_query("", tx_id).is_none());

        let mut resp = query.clone();
        resp[2] = 0x81;
        resp[3] = 0x80;
        resp[6..8].copy_from_slice(&2_u16.to_be_bytes());
        resp.extend_from_slice(&[
            0xC0, 0x0C, 0x00, 0x01, 0x00, 0x01, 0x00, 0x00, 0x00, 0x3C, 0x00, 0x04, 198, 18, 9, 22,
        ]);
        resp.extend_from_slice(&[
            0xC0, 0x0C, 0x00, 0x01, 0x00, 0x01, 0x00, 0x00, 0x00, 0x3C, 0x00, 0x04, 106, 12, 251,
            193,
        ]);

        assert_eq!(
            parse_dns_a_response(&resp, tx_id),
            vec![Ipv4Addr::new(106, 12, 251, 193)]
        );
        assert!(parse_dns_a_response(&resp, tx_id ^ 1).is_empty());
        let mut nx = resp.clone();
        nx[3] = 0x83;
        assert!(parse_dns_a_response(&nx, tx_id).is_empty());
        assert!(parse_dns_a_response(&resp[..10], tx_id).is_empty());
    }

    #[tokio::test]
    async fn split_route_aux_stun_prioritizes_direct_reflexive_over_remapped_relay_port() {
        let primary_stun = TokioUdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let primary_addr = primary_stun.local_addr().unwrap();
        let aux_stun = TokioUdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let aux_addr = aux_stun.local_addr().unwrap();

        let primary_task = tokio::spawn(async move {
            let mut rx = [0u8; 64];
            let mut resp = [0u8; STUN_MAX_RESPONSE_LEN];
            if let Ok(Ok((n, src))) =
                timeout(Duration::from_secs(2), primary_stun.recv_from(&mut rx)).await
                && let Some(tx_id) = parse_stun_binding_request(&rx[..n])
            {
                let remapped_port = (src.port() ^ 0x1000).max(1024);
                let remapped = SocketAddr::new(src.ip(), remapped_port);
                let len = encode_stun_binding_response_into(tx_id, remapped, &mut resp);
                let _ = primary_stun.send_to(&resp[..len], src).await;
            }
        });

        let aux_task = tokio::spawn(async move {
            let mut rx = [0u8; 64];
            let mut resp = [0u8; STUN_MAX_RESPONSE_LEN];
            if let Ok(Ok((n, src))) =
                timeout(Duration::from_secs(2), aux_stun.recv_from(&mut rx)).await
                && let Some(tx_id) = parse_stun_binding_request(&rx[..n])
            {
                let len = encode_stun_binding_response_into(tx_id, src, &mut resp);
                let _ = aux_stun.send_to(&resp[..len], src).await;
            }
        });

        let sock = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let local_addr = sock.local_addr().unwrap();
        let expected_remapped =
            SocketAddr::new(local_addr.ip(), (local_addr.port() ^ 0x1000).max(1024));

        let res = discover_wan_udp_candidates_with_aux(
            &sock,
            primary_addr,
            &[aux_addr],
            Duration::from_secs(2),
        )
        .await
        .unwrap();

        assert_eq!(res.reflexive, expected_remapped);
        assert_eq!(res.direct_reflexive, Some(local_addr));
        assert_eq!(res.candidates.first().copied(), Some(local_addr));
        assert_eq!(res.candidates.get(1).copied(), Some(expected_remapped));

        primary_task.abort();
        aux_task.abort();
    }

    #[tokio::test]
    async fn multi_source_punch_preserves_working_peer_despite_one_way_probe_from_second_socket() {
        let sock_a = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let sock_b = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let blackhole = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let one_way = TokioUdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let addr_a = sock_a.local_addr().unwrap();
        let addr_b = sock_b.local_addr().unwrap();
        let token = generate_p2p_punch_token().unwrap();

        let probe_pkt = encode_p2p_punch_packet(PUNCH_OP_PROBE, token);
        let noise_task = tokio::spawn(async move {
            for _ in 0..80 {
                let _ = one_way.send_to(&probe_pkt, addr_a).await;
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        });

        let blackhole_cands = [blackhole.local_addr().unwrap()];
        let (res_a, res_b) = tokio::join!(
            punch_udp_hole_async(&sock_a, &blackhole_cands, token, Duration::from_secs(2)),
            async {
                tokio::time::sleep(Duration::from_millis(30)).await;
                punch_udp_hole_async(&sock_b, &[addr_a], token, Duration::from_secs(2)).await
            },
        );
        assert_eq!(res_a.unwrap(), addr_b);
        assert_eq!(res_b.unwrap(), addr_a);
        noise_task.abort();
    }

    #[tokio::test]
    async fn ipv6_only_path_succeeds_even_when_ipv4_stun_is_unreachable() {
        if UdpSocket::bind((Ipv6Addr::LOCALHOST, 0)).is_err() {
            return;
        }
        let (node_init, fp_init, node_resp, fp_resp) = make_paired_nodes();
        let blackhole_v4_stun = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let dead_stun = blackhole_v4_stun.local_addr().unwrap();
        let token = generate_p2p_punch_token().unwrap();

        let disc_opts = P2pDiscoveryOptions {
            stun_timeout: Duration::from_millis(220),
            enable_ipv6: true,
            enable_port_mapping: false,
            extra_ipv6_local_addrs: vec![Ipv6Addr::LOCALHOST],
            ..P2pDiscoveryOptions::default()
        };
        let (b_init, b_resp) = tokio::join!(
            P2pPathBundle::prepare(dead_stun, token, &disc_opts),
            P2pPathBundle::prepare(dead_stun, token, &disc_opts),
        );
        let b_init = b_init.expect("IPv6-only prepare must survive dead IPv4 STUN");
        let b_resp = b_resp.expect("IPv6-only prepare must survive dead IPv4 STUN");
        assert!(b_init.v4_socket.is_none());
        assert!(b_init.v6_socket.is_some());
        let w_init = b_init.wire_candidates();
        let w_resp = b_resp.wire_candidates();
        assert!(w_init.iter().all(SocketAddr::is_ipv6));

        let punch_opts = P2pPunchOptions {
            overall_timeout: Duration::from_secs(3),
            ..P2pPunchOptions::default()
        };
        let (r_init, r_resp) = tokio::join!(
            node_init.establish_direct_p2p(
                b_init,
                &w_resp,
                PunchRole::Initiator,
                fp_resp,
                &punch_opts,
                Duration::from_secs(5),
            ),
            node_resp.establish_direct_p2p(
                b_resp,
                &w_init,
                PunchRole::Responder,
                fp_init,
                &punch_opts,
                Duration::from_secs(5),
            ),
        );
        let (s_init, strat_init, pk_init) = r_init.expect("IPv6-only initiator QUIC");
        let (s_resp, strat_resp, pk_resp) = r_resp.expect("IPv6-only responder QUIC");
        assert_eq!(strat_init, PunchStrategy::DirectIpv6);
        assert_eq!(strat_resp, PunchStrategy::DirectIpv6);
        assert_eq!(s_init.transport_path_kind(), pk_init);
        assert_eq!(s_resp.transport_path_kind(), pk_resp);
        s_init.close("done");
        s_resp.close("done");
    }
}
