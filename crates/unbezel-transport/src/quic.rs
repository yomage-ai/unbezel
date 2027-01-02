#[cfg(any(target_os = "ios", all(test, target_os = "macos")))]
mod ios_udp;
mod p2p;
mod path;
mod port_map;
mod relay;
mod relay_client;

pub use p2p::{
    MAX_P2P_CANDIDATES, MAX_P2P_WIRE_CANDIDATES, P2pBundleTelemetry, P2pDiscoveryOptions,
    P2pPathBundle, P2pPunchOptions, P2pV2Secret, PUNCH_MAGIC, PUNCH_OP_ACK, PUNCH_OP_PROBE,
    PUNCH_PACKET_LEN, PUNCH_V2_MAGIC, PUNCH_V2_PACKET_LEN, PunchRole, PunchedPath,
    WanP2pCandidates, bind_and_discover_wan_udp_candidates, bind_p2p_udp_socket,
    decode_p2p_punch_packet, discover_wan_udp_candidates, encode_p2p_punch_packet,
    generate_p2p_punch_token, parse_dns_a_response, punch_udp_hole_async, sanitize_p2p_candidates,
};
pub use path::{
    CandidateOrigin, NatMappingBehavior, NatProfile, P2pCandidate, PathQualitySample,
    PathSwitchDecision, PathSwitchPolicy, PortMapProtocol, PunchStrategy, TransportPathKind,
    classify_ipv4_nat_behavior,
};
pub(crate) use port_map::detect_default_gateway_ipv4_sync;
pub use port_map::{DEFAULT_PORT_MAP_LIFETIME_SECS, PortMappingLease, try_map_udp_port};
pub use relay_client::{
    MAX_RELAY_DISCOVERY_FIELD_BYTES, RelayConnectionInfo, RelayControlEndpoint, RelayDiscoveryCard,
    RelayLease, RelayPathStatus, RelayPresenceClient, RelayPresenceEvent, RelayPresenceHandle,
    RelayPresencePeer, RelayProbeReport, RelayProfileUri, decode_relay_discovery_query,
    encode_relay_discovery_query, parse_relay_presence_payload, probe_relay_endpoint,
    rendezvous_pair_via_relay, rendezvous_via_relay, rendezvous_via_relay_purpose,
    renew_relay_circuit, revoke_relay_circuit, validate_relay_path,
};

use std::{
    collections::{HashMap, VecDeque},
    net::{IpAddr, SocketAddr},
    path::Path,
    sync::{
        Arc, Mutex as StdMutex, OnceLock, RwLock as StdRwLock,
        atomic::{AtomicBool, AtomicU8, AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use quinn::{
    ClientConfig, Connecting, Connection, Endpoint, EndpointConfig, MtuDiscoveryConfig, RecvStream,
    SendStream, ServerConfig, TransportConfig, VarInt, ZeroRttAccepted,
    congestion::CubicConfig,
    crypto::rustls::{HandshakeData, QuicClientConfig, QuicServerConfig},
};
use rustls::{
    client::Resumption,
    pki_types::CertificateDer,
    server::{ServerSessionMemoryCache, StoresServerSessions},
};
use serde::{Deserialize, Serialize};
use tokio::{
    sync::{Mutex, Notify, mpsc, oneshot, watch},
    task::{JoinHandle, JoinSet},
    time::timeout,
};
use unbezel_proto::{
    CapabilityTlv, CapturedScreen, CircleInviteOffer, ControlCapabilities, ControlHandshakeV4,
    ControlMessage, DatagramFrame, DeviceInfo, HandshakeMode, HandshakeRole, PROTOCOL_VERSION,
    PROTOCOL_VERSION_V4, PayloadId, Platform, SpaceAttestation, SpaceSyncMessage, encode_frame,
};

use crate::{
    bulk::{
        BulkInProgress, BulkPayloadKind, IncomingBulkStream, ReceivedBulkPayload,
        STREAM_TAG_STRIPED_BULK, STRIPED_MIN_BYTES, SentBulkSummary, StripeCoordinator,
        StripeDispatch, probe_file_compressible, read_striped_header, write_clipboard_bulk,
        write_direct_file_bulk, write_screenshot_bulk, write_shelf_file_bulk,
        write_striped_file_bulk_multi,
    },
    error::TransportError,
    framing::{
        BulkStats, STREAM_TAG_CONTROL, decode_datagram_bytes, encode_datagram_bytes,
        read_bulk_stream, read_control_frame, read_v4_handshake_frame, write_bulk_stream,
        write_control_frame, write_v4_handshake_frame,
    },
    identity::{FingerprintVerifier, NodeIdentity, PeerFingerprint, TrustStore, ring_provider},
};

/// ALPN protocol identifier for legacy v3 interactive `unbezel` QUIC connections (Lane 1 + Lane 2).
pub const UNBEZEL_ALPN: &[u8] = b"unbezel/1";

/// ALPN protocol identifier for Control Protocol v4 interactive `unbezel` QUIC connections,
/// carrying a unified handshake envelope and capability bitmask without post-connect probes.
pub const UNBEZEL_V2_ALPN: &[u8] = b"unbezel/2";

/// ALPN protocol identifier for companion bulk `unbezel` QUIC connections (Lane 3).
pub const UNBEZEL_BULK_ALPN: &[u8] = b"unbezel-bulk/1";

/// Control stream tag sent by dual-connection peers: followed by 16-byte pairing token then `Hello`.
const STREAM_TAG_CONTROL_DUAL: u8 = 0x11;

/// Control stream tag for single-connection handshake immediately carrying a `CircleInviteOffer`.
const STREAM_TAG_CONTROL_INVITE: u8 = 0x13;

/// Control stream tag for dual-connection handshake immediately carrying a `CircleInviteOffer`.
const STREAM_TAG_CONTROL_DUAL_INVITE: u8 = 0x14;

/// Control stream tag for single-connection handshake exchanging mutual `SpaceAttestation`s.
const STREAM_TAG_CONTROL_ATTEST: u8 = 0x15;

/// Control stream tag for dual-connection handshake exchanging mutual `SpaceAttestation`s.
const STREAM_TAG_CONTROL_DUAL_ATTEST: u8 = 0x16;

/// Dedicated 1-RTT handshakes. An old listener rejects these tags before any
/// pairing, roster data or application traffic can be exchanged.
const PAIR: u8 = 0x17;
const PAIR_DUAL: u8 = 0x18;
const RESUME: u8 = 0x19;
const RESUME_DUAL: u8 = 0x1a;
const TABLE_ONLY: u8 = 0x1b;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PersonalLink {
    Pair,
    Resume,
}

/// Network path taken by an established [`PeerSession`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ConnectionPath {
    #[default]
    DirectLan,
    DirectWan,
    Relay {
        udp_addr: SocketAddr,
        circuit_id: u64,
    },
}

impl ConnectionPath {
    pub fn is_relay(&self) -> bool {
        matches!(self, Self::Relay { .. })
    }

    pub fn is_p2p_wan(&self) -> bool {
        matches!(self, Self::DirectWan)
    }

    pub fn is_wan(&self) -> bool {
        !matches!(self, Self::DirectLan)
    }

    pub fn label_zh(&self) -> &'static str {
        match self {
            Self::DirectLan => "局域网直连",
            Self::DirectWan => "P2P 直连",
            Self::Relay { .. } => "中继转发",
        }
    }
}

fn direct_connection_path(remote_addr: SocketAddr) -> ConnectionPath {
    let is_lan = match remote_addr.ip() {
        std::net::IpAddr::V4(ip) => {
            let oct = ip.octets();
            ip.is_loopback()
                || ip.is_private()
                || ip.is_link_local()
                || (oct[0] == 100 && (oct[1] & 0b1100_0000) == 64)
        }
        std::net::IpAddr::V6(ip) => {
            ip.is_loopback() || ip.is_unique_local() || ip.is_unicast_link_local()
        }
    };
    if is_lan {
        ConnectionPath::DirectLan
    } else {
        ConnectionPath::DirectWan
    }
}

/// Initial 17-byte uni-stream header on `unbezel-bulk/1` carrying `[0x10, token[0..16]]`.
const STREAM_TAG_BULK_BIND: u8 = 0x10;

/// Bi-stream advertisement tag on `bulk_0` announcing 3 extra dedicated OS UDP stripe endpoints.
const STREAM_TAG_BULK_LANES: u8 = 0x12;

/// Number of extra dedicated UDP bulk stripe endpoints paired lazily in background (`1 + 3 = 4`).
const EXTRA_STRIPE_LANES: usize = 3;

/// Total companion bulk lanes (`bulk_0` + `EXTRA_STRIPE_LANES`).
const MAX_BULK_LANES: usize = 1 + EXTRA_STRIPE_LANES;

/// Fixed 26-byte advertisement payload: `[0x12, primary_port:u16, count:u8, port1..3:u16, token:16B]`.
const BULK_LANES_AD_BYTES: usize = 1 + 2 + 1 + EXTRA_STRIPE_LANES * 2 + 16;

/// Maximum brief wait for background 4-lane stripe socket setup before sending a large
/// incompressible file (`>= 16 MiB`); wakes immediately once all 4 lanes are paired.
const STRIPE_LANES_READY_WAIT: Duration = Duration::from_millis(30);

/// LAN/loopback initial RTT estimate for fast QUIC handshake PTO and pacing warmup.
const LAN_INITIAL_RTT: Duration = Duration::from_millis(2);

/// Grace period to finish the companion bulk TLS handshake after the primary connection is ready.
const BULK_CONNECT_GRACE: Duration = Duration::from_millis(500);

/// Maximum time the server waits for a declared companion bulk connection to pair with primary.
const BULK_PAIR_TIMEOUT: Duration = Duration::from_secs(2);

/// Maximum time an incoming bulk connection has to send its 17-byte bind frame.
const BULK_BIND_READ_TIMEOUT: Duration = Duration::from_secs(2);

/// TTL for orphaned unpaired entries in [`BulkPairingTable`].
const PAIRING_TTL: Duration = Duration::from_secs(10);

/// Hard cap on pending unpaired bulk connections to prevent unbounded memory growth.
const MAX_PENDING_PAIRINGS: usize = 64;

/// Stagger interval between parallel Happy Eyeballs candidate dials in [`QuicNode::connect_best`].
const HAPPY_EYEBALLS_STAGGER: Duration = Duration::from_millis(25);

/// Per-lane bulk connection flow-control and congestion tuning constants.
///
/// Sized to `8 MiB` per socket (`4 x 8 MiB = 32 MiB` aggregate across 4 parallel stripe sockets)
/// with `1 MiB` initial cwnd so OS UDP socket receive buffers never overflow on LAN/loopback.
const BULK_SEND_WINDOW_BYTES: u64 = 8 * 1024 * 1024;
const BULK_RECEIVE_WINDOW_BYTES: u32 = 8 * 1024 * 1024;
const BULK_STREAM_RECEIVE_WINDOW_BYTES: u32 = 8 * 1024 * 1024;
const BULK_INITIAL_CWND_BYTES: u64 = 1024 * 1024;
const BULK_MAX_CONCURRENT_UNI_STREAMS: u32 = 64;
const BULK_MAX_UDP_PAYLOAD_BYTES: u16 = 8952;
const BULK_MTUD_UPPER_BOUND: u16 = 8952;
const BULK_MTUD_MIN_CHANGE: u16 = 512;

/// Preferred kernel UDP socket send/receive buffer sizes (fallback cascade if OS cap is lower).
const UDP_SOCKET_BUFFER_TARGETS: [usize; 5] = [
    7 * 1024 * 1024,
    6 * 1024 * 1024,
    4 * 1024 * 1024,
    2 * 1024 * 1024,
    1024 * 1024,
];

/// Interactive connection flow-control limits (lean, low-latency Lane 1 + Lane 2 only).
const INTERACTIVE_SEND_WINDOW_BYTES: u64 = 4 * 1024 * 1024;
const INTERACTIVE_RECEIVE_WINDOW_BYTES: u32 = 4 * 1024 * 1024;
const INTERACTIVE_STREAM_RECEIVE_WINDOW_BYTES: u32 = 2 * 1024 * 1024;

/// Priority boost applied to interactive bulk payloads (screenshots, clipboard fetches)
/// so they preempt large background file streams on the bulk connection.
const INTERACTIVE_BULK_PRIORITY_BOOST: i32 = 80;

/// TLS 1.3 client session resumption cache capacity.
const TLS_RESUMPTION_SESSIONS: usize = 32;

/// Number of single-use TLS 1.3 session tickets issued per handshake (supports rapid reconnects).
const SERVER_SEND_TLS13_TICKETS: usize = 4;

/// Stateful server-side TLS 1.3 session cache capacity per node identity (single-use anti-replay).
const SERVER_RESUMPTION_SESSIONS: usize = 256;

/// Hard bound on process-local per-identity server session caches.
const MAX_SERVER_SESSION_CACHES: usize = 32;

/// Process-local per-identity stateful TLS 1.3 server session cache so rebinding the same
/// [`NodeIdentity`] after sleep-wake or interface change preserves true 0-RTT early data while
/// enforcing single-use anti-replay (`ServerSessionMemoryCache::take`) and strict post-handshake
/// [`TrustStore::verify_or_record`] checks.
static SERVER_SESSION_CACHES: OnceLock<
    StdMutex<HashMap<PeerFingerprint, Arc<dyn StoresServerSessions>>>,
> = OnceLock::new();

fn server_session_storage_for(fp: PeerFingerprint) -> Arc<dyn StoresServerSessions> {
    let map = SERVER_SESSION_CACHES.get_or_init(|| StdMutex::new(HashMap::new()));
    let Ok(mut guard) = map.lock() else {
        return ServerSessionMemoryCache::new(SERVER_RESUMPTION_SESSIONS);
    };
    if let Some(existing) = guard.get(&fp) {
        return Arc::clone(existing);
    }
    if guard.len() >= MAX_SERVER_SESSION_CACHES {
        guard.clear();
    }
    let cache: Arc<dyn StoresServerSessions> =
        ServerSessionMemoryCache::new(SERVER_RESUMPTION_SESSIONS);
    guard.insert(fp, Arc::clone(&cache));
    cache
}

/// Transport tuning parameters implementing `unbezel`'s 3-lane isolation.
#[derive(Debug, Clone)]
pub struct QuicConfig {
    /// Production apps only negotiate signed personal or isolated table links.
    pub require_signed_links: bool,
    /// Only listeners that gate Hub admission on the signed roster opt in.
    pub accept_personal_links: bool,
    /// Allow the isolated table protocol. It never enters a desk session.
    pub accept_table_links: bool,
    /// Prefer Control Protocol v4 (`unbezel/2` ALPN + unified capability handshake) with
    /// seamless fallback to legacy v3 (`unbezel/1`). Enabled by [`Self::mesh`] and
    /// [`Self::app_listener`]; standalone [`Self::default`] remains v3 for legacy clients.
    pub prefer_protocol_v4: bool,
    /// Explicit Control Protocol v4 capabilities advertised on `unbezel/2` handshakes.
    /// When `None`, defaults to [`ControlCapabilities::for_platform`] scoped for the link mode.
    pub local_capabilities: Option<ControlCapabilities>,
    pub heartbeat_interval: Duration,
    pub idle_timeout: Duration,
    pub datagram_buffer_bytes: usize,
    pub control_stream_priority: i32,
    pub bulk_stream_priority: i32,
}

impl Default for QuicConfig {
    fn default() -> Self {
        Self {
            require_signed_links: false,
            accept_personal_links: false,
            accept_table_links: false,
            prefer_protocol_v4: false,
            local_capabilities: None,
            heartbeat_interval: Duration::from_millis(250),
            idle_timeout: Duration::from_millis(6_000),
            // 2 MiB QUIC datagram send/receive buffer (~1,700 MTU-sized USP packets) so large
            // 2K/4K keyframes and 4:4:4 settle bursts never silently evict their own leading
            // datagrams inside Quinn's ring buffer (`make_space_for`).
            datagram_buffer_bytes: 2 * 1024 * 1024,
            control_stream_priority: 100,
            bulk_stream_priority: -100,
        }
    }
}

impl QuicConfig {
    pub fn app_listener() -> Self {
        Self {
            require_signed_links: true,
            accept_personal_links: true,
            accept_table_links: true,
            ..Self::mesh()
        }
    }

    /// App endpoints multiplex an interactive connection and several bulk lanes.
    /// Let the application probe first. QUIC only needs a fallback for quiet
    /// lanes, including during pairing. Keep standalone clients' defaults.
    pub fn mesh() -> Self {
        Self {
            prefer_protocol_v4: true,
            heartbeat_interval: Duration::from_secs(20),
            idle_timeout: Duration::from_secs(45),
            ..Self::default()
        }
    }

    /// Standalone transport configuration opting into Control Protocol v4 (`unbezel/2`) with
    /// automatic fallback to legacy v3 (`unbezel/1`).
    pub fn v4() -> Self {
        Self {
            prefer_protocol_v4: true,
            ..Self::default()
        }
    }

    /// Explicit legacy v3 (`unbezel/1`-only) transport configuration for interop testing.
    pub fn legacy_v3() -> Self {
        Self {
            prefer_protocol_v4: false,
            ..Self::default()
        }
    }

    /// Resolves the local [`ControlCapabilities`] bitmask to advertise for `platform` and `mode`.
    #[must_use]
    pub fn effective_capabilities_for(
        &self,
        platform: Platform,
        mode: HandshakeMode,
    ) -> ControlCapabilities {
        let base = self
            .local_capabilities
            .unwrap_or_else(|| ControlCapabilities::for_platform(platform));
        base.scoped_for_mode(mode)
    }
}

type PairKey = (PeerFingerprint, [u8; 16]);
type ActiveErrSlot = Arc<StdMutex<Option<oneshot::Sender<TransportError>>>>;

#[derive(Debug)]
enum PairingSlot {
    Ready {
        conn: Connection,
        arrived_at: Instant,
    },
    Waiting {
        tx: oneshot::Sender<Connection>,
        registered_at: Instant,
    },
}

#[derive(Debug, Default)]
struct BulkPairingTable {
    slots: StdMutex<HashMap<PairKey, PairingSlot>>,
}

impl BulkPairingTable {
    fn prune_locked(map: &mut HashMap<PairKey, PairingSlot>, now: Instant) {
        map.retain(|_, slot| match slot {
            PairingSlot::Ready { conn, arrived_at } => {
                let keep = now.saturating_duration_since(*arrived_at) < PAIRING_TTL;
                if !keep {
                    conn.close(VarInt::from_u32(0), b"bulk pairing expired");
                }
                keep
            }
            PairingSlot::Waiting {
                tx, registered_at, ..
            } => !tx.is_closed() && now.saturating_duration_since(*registered_at) < PAIRING_TTL,
        });
    }

    fn insert_ready(&self, key: PairKey, conn: Connection) {
        let Ok(mut map) = self.slots.lock() else {
            conn.close(VarInt::from_u32(0), b"pairing lock poisoned");
            return;
        };
        let now = Instant::now();
        Self::prune_locked(&mut map, now);

        match map.remove(&key) {
            Some(PairingSlot::Waiting { tx, .. }) => {
                if let Err(unclaimed) = tx.send(conn) {
                    unclaimed.close(VarInt::from_u32(0), b"primary pairing cancelled");
                }
            }
            Some(PairingSlot::Ready { conn: old, .. }) => {
                old.close(VarInt::from_u32(0), b"duplicate bulk pairing token");
                map.insert(
                    key,
                    PairingSlot::Ready {
                        conn,
                        arrived_at: now,
                    },
                );
            }
            None => {
                if map.len() >= MAX_PENDING_PAIRINGS {
                    // Evict the oldest ready entry (if any) to enforce bounded memory.
                    if let Some(oldest_key) = map
                        .iter()
                        .filter_map(|(k, v)| match v {
                            PairingSlot::Ready { arrived_at, .. } => Some((*k, *arrived_at)),
                            PairingSlot::Waiting { .. } => None,
                        })
                        .min_by_key(|(_, ts)| *ts)
                        .map(|(k, _)| k)
                        && let Some(PairingSlot::Ready { conn: evicted, .. }) =
                            map.remove(&oldest_key)
                    {
                        evicted.close(VarInt::from_u32(0), b"bulk pairing table full");
                    }
                }
                map.insert(
                    key,
                    PairingSlot::Ready {
                        conn,
                        arrived_at: now,
                    },
                );
            }
        }
    }

    async fn take_or_wait(&self, key: PairKey, wait_limit: Duration) -> Option<Connection> {
        let rx = {
            let Ok(mut map) = self.slots.lock() else {
                return None;
            };
            let now = Instant::now();
            Self::prune_locked(&mut map, now);
            if let Some(PairingSlot::Ready { conn, .. }) = map.remove(&key) {
                return Some(conn);
            }
            let (tx, rx) = oneshot::channel();
            map.insert(
                key,
                PairingSlot::Waiting {
                    tx,
                    registered_at: now,
                },
            );
            rx
        };

        if let Ok(Ok(conn)) = timeout(wait_limit, rx).await {
            Some(conn)
        } else {
            if let Ok(mut map) = self.slots.lock()
                && matches!(map.get(&key), Some(PairingSlot::Waiting { .. }))
            {
                map.remove(&key);
            }
            None
        }
    }

    fn clear(&self) {
        if let Ok(mut map) = self.slots.lock() {
            for (_, slot) in map.drain() {
                if let PairingSlot::Ready { conn, .. } = slot {
                    conn.close(VarInt::from_u32(0), b"endpoint closed");
                }
            }
        }
    }
}

struct ClearErrSlotOnDrop {
    slot: ActiveErrSlot,
}

impl Drop for ClearErrSlotOnDrop {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.slot.lock() {
            *guard = None;
        }
    }
}

#[derive(Debug)]
struct QuicNodeInner {
    endpoint: Endpoint,
    table_client: ClientConfig,
    bulk_endpoint: Endpoint,
    stripe_endpoints: [Endpoint; EXTRA_STRIPE_LANES],
    pairing: Arc<BulkPairingTable>,
    local_device: DeviceInfo,
    identity: NodeIdentity,
    trust: TrustStore,
    config: QuicConfig,
    local_space_attestation: Arc<StdRwLock<Option<SpaceAttestation>>>,
    local_capability_tlvs: Arc<StdRwLock<Vec<CapabilityTlv>>>,
    last_peer_v4: StdMutex<HashMap<SocketAddr, bool>>,
    accepted_rx: Mutex<mpsc::UnboundedReceiver<PeerSession>>,
    active_err_tx: ActiveErrSlot,
    acceptor_task: JoinHandle<()>,
    stripe_acceptor_tasks: [JoinHandle<()>; EXTRA_STRIPE_LANES],
}

impl Drop for QuicNodeInner {
    fn drop(&mut self) {
        // Stop accepting new incoming connections when the last `QuicNode` handle is dropped,
        // without tearing down existing `PeerSession`s that may outlive the `QuicNode`.
        self.endpoint.set_server_config(None);
        self.bulk_endpoint.set_server_config(None);
        for ep in &self.stripe_endpoints {
            ep.set_server_config(None);
        }
        self.pairing.clear();
        self.acceptor_task.abort();
        for task in &self.stripe_acceptor_tasks {
            task.abort();
        }
    }
}

enum BulkConnectAttempt {
    ZeroRtt {
        conn: Connection,
        zra: ZeroRttAccepted,
        bind_sent_early: bool,
    },
    Full(Connecting),
    None,
}

enum InitialHandshakePayload<'a> {
    None,
    Personal(PersonalLink),
    Table,
    CircleInvite(&'a CircleInviteOffer),
    SpaceAttest(&'a SpaceAttestation),
}

impl InitialHandshakePayload<'_> {
    const fn handshake_mode(&self) -> HandshakeMode {
        match self {
            Self::None => HandshakeMode::Standard,
            Self::Personal(PersonalLink::Pair) => HandshakeMode::PersonalPair,
            Self::Personal(PersonalLink::Resume) => HandshakeMode::PersonalResume,
            Self::Table => HandshakeMode::TableOnly,
            Self::CircleInvite(_) => HandshakeMode::CircleInvite,
            Self::SpaceAttest(_) => HandshakeMode::SpaceAttest,
        }
    }
}

#[derive(Debug, Clone)]
pub(super) struct NegotiatedProtocol {
    protocol_version: u16,
    local_capabilities: ControlCapabilities,
    remote_capabilities: ControlCapabilities,
    remote_capability_tlvs: Arc<[CapabilityTlv]>,
}

impl NegotiatedProtocol {
    pub(super) fn legacy_v3() -> Self {
        Self {
            protocol_version: PROTOCOL_VERSION,
            local_capabilities: ControlCapabilities::NONE,
            remote_capabilities: ControlCapabilities::NONE,
            remote_capability_tlvs: Arc::from([]),
        }
    }

    pub(super) fn v4(
        local_capabilities: ControlCapabilities,
        remote_capabilities: ControlCapabilities,
        remote_tlvs: Vec<CapabilityTlv>,
    ) -> Self {
        Self {
            protocol_version: PROTOCOL_VERSION_V4,
            local_capabilities,
            remote_capabilities,
            remote_capability_tlvs: Arc::from(remote_tlvs),
        }
    }
}

/// Bound QUIC node capable of both accepting and initiating dual-connection isolated peer sessions.
#[derive(Debug, Clone)]
pub struct QuicNode {
    inner: Arc<QuicNodeInner>,
}

impl QuicNode {
    pub fn bind(
        bind_addr: SocketAddr,
        local_device: DeviceInfo,
        identity: NodeIdentity,
        trust: TrustStore,
        config: QuicConfig,
    ) -> Result<Self, TransportError> {
        let server_cfg = build_server_config(&identity, trust.clone(), &config, false)?;
        let interactive_client_cfg =
            build_interactive_client_config(&identity, trust.clone(), &config, false)?;
        let table_client =
            build_interactive_client_config(&identity, trust.clone(), &config, true)?;
        let bulk_client_cfg = build_bulk_client_config(&identity, trust.clone(), &config)?;

        let runtime = quinn::default_runtime().ok_or_else(|| {
            TransportError::Tls("no Tokio runtime available for QUIC endpoint".to_owned())
        })?;

        let mut endpoint_cfg = EndpointConfig::default();
        endpoint_cfg
            .max_udp_payload_size(BULK_MAX_UDP_PAYLOAD_BYTES)
            .map_err(|e| TransportError::Tls(format!("invalid max_udp_payload_size: {e}")))?;

        let primary_socket = bind_tuned_udp_socket(bind_addr)?;
        let mut endpoint = make_endpoint(
            endpoint_cfg.clone(),
            Some(server_cfg.clone()),
            primary_socket,
            Arc::clone(&runtime),
        )?;
        endpoint.set_default_client_config(interactive_client_cfg);
        let primary_port = endpoint.local_addr()?.port();

        // Dedicated secondary OS UDP socket (ephemeral port on the same IP family) so outbound
        // bulk floods never share a kernel UDP queue or QUIC pacing state with interactive traffic.
        let bulk_bind_addr = SocketAddr::new(bind_addr.ip(), 0);
        let bulk_socket = bind_tuned_udp_socket(bulk_bind_addr)?;
        let mut bulk_endpoint =
            make_endpoint(endpoint_cfg.clone(), None, bulk_socket, Arc::clone(&runtime))?;
        bulk_endpoint.set_default_client_config(bulk_client_cfg.clone());

        // Three additional dedicated OS UDP sockets for 4-lane parallel striping across CPU cores.
        let pairing = Arc::new(BulkPairingTable::default());
        let mut stripe_eps_vec = Vec::with_capacity(EXTRA_STRIPE_LANES);
        let mut stripe_ports = [0u16; EXTRA_STRIPE_LANES];
        let mut stripe_tasks_vec = Vec::with_capacity(EXTRA_STRIPE_LANES);
        for port_slot in &mut stripe_ports {
            let sock = bind_tuned_udp_socket(bulk_bind_addr)?;
            let mut ep = make_endpoint(
                endpoint_cfg.clone(),
                Some(server_cfg.clone()),
                sock,
                Arc::clone(&runtime),
            )?;
            ep.set_default_client_config(bulk_client_cfg.clone());
            *port_slot = ep.local_addr()?.port();
            stripe_tasks_vec.push(tokio::spawn(run_stripe_acceptor(
                ep.clone(),
                trust.clone(),
                Arc::clone(&pairing),
            )));
            stripe_eps_vec.push(ep);
        }
        let stripe_endpoints: [Endpoint; EXTRA_STRIPE_LANES] = stripe_eps_vec
            .try_into()
            .map_err(|_| TransportError::Tls("stripe endpoint array size mismatch".to_owned()))?;
        let stripe_acceptor_tasks: [JoinHandle<()>; EXTRA_STRIPE_LANES] = stripe_tasks_vec
            .try_into()
            .map_err(|_| TransportError::Tls("stripe task array size mismatch".to_owned()))?;

        let (sessions_tx, sessions_rx) = mpsc::unbounded_channel();
        let active_err_tx: ActiveErrSlot = Arc::new(StdMutex::new(None));
        let local_space_attestation: Arc<StdRwLock<Option<SpaceAttestation>>> =
            Arc::new(StdRwLock::new(None));
        let local_capability_tlvs: Arc<StdRwLock<Vec<CapabilityTlv>>> =
            Arc::new(StdRwLock::new(Vec::new()));

        let acceptor_task = tokio::spawn(run_acceptor(
            endpoint.clone(),
            primary_port,
            stripe_ports,
            local_device.clone(),
            trust.clone(),
            config.clone(),
            Arc::clone(&pairing),
            Arc::clone(&local_space_attestation),
            Arc::clone(&local_capability_tlvs),
            sessions_tx,
            Arc::clone(&active_err_tx),
        ));

        Ok(Self {
            inner: Arc::new(QuicNodeInner {
                endpoint,
                table_client,
                bulk_endpoint,
                stripe_endpoints,
                pairing,
                local_device,
                identity,
                trust,
                config,
                local_space_attestation,
                local_capability_tlvs,
                last_peer_v4: StdMutex::new(HashMap::new()),
                accepted_rx: Mutex::new(sessions_rx),
                active_err_tx,
                acceptor_task,
                stripe_acceptor_tasks,
            }),
        })
    }

    /// Updates the local device's signed [`SpaceAttestation`] returned to peers during
    /// space-attested Shared Circle auto-connect handshakes.
    pub fn set_local_space_attestation(&self, attestation: Option<SpaceAttestation>) {
        if let Ok(mut guard) = self.inner.local_space_attestation.write() {
            *guard = attestation;
        }
    }

    /// Replaces the custom v4 handshake [`CapabilityTlv`] list advertised on future `unbezel/2`
    /// connections (e.g. display metadata or Wake-on-LAN MAC addresses).
    pub fn set_local_capability_tlvs(&self, tlvs: Vec<CapabilityTlv>) {
        if let Ok(mut guard) = self.inner.local_capability_tlvs.write() {
            *guard = tlvs;
        }
    }

    /// Inserts or replaces a single custom v4 handshake TLV entry by `tag`.
    pub fn upsert_local_capability_tlv(&self, tag: u16, value: Vec<u8>) {
        if let Ok(tlv) = CapabilityTlv::new(tag, value)
            && let Ok(mut guard) = self.inner.local_capability_tlvs.write()
        {
            if let Some(existing) = guard.iter_mut().find(|entry| entry.tag == tag) {
                *existing = tlv;
            } else {
                guard.push(tlv);
            }
        }
    }

    /// Returns a snapshot of custom v4 handshake TLVs configured on this node.
    #[must_use]
    pub fn local_capability_tlvs(&self) -> Vec<CapabilityTlv> {
        self.inner
            .local_capability_tlvs
            .read()
            .map_or_default(|g| g.clone())
    }

    pub fn local_addr(&self) -> Result<SocketAddr, TransportError> {
        Ok(self.inner.endpoint.local_addr()?)
    }

    pub fn local_device(&self) -> &DeviceInfo {
        &self.inner.local_device
    }

    pub fn fingerprint(&self) -> PeerFingerprint {
        self.inner.identity.fingerprint()
    }

    /// Accepts the next incoming primary peer connection and completes the symmetric `Hello`
    /// handshake (transparently pairing any companion `unbezel-bulk/1` connection).
    pub async fn accept(&self) -> Result<Option<PeerSession>, TransportError> {
        let mut rx = self.inner.accepted_rx.lock().await;
        if let Ok(session) = rx.try_recv() {
            return Ok(Some(session));
        }

        let (err_tx, err_rx) = oneshot::channel();
        if let Ok(mut guard) = self.inner.active_err_tx.lock() {
            *guard = Some(err_tx);
        }
        let _clear = ClearErrSlotOnDrop {
            slot: Arc::clone(&self.inner.active_err_tx),
        };

        tokio::select! {
            biased;
            maybe_session = rx.recv() => Ok(maybe_session),
            Ok(err) = err_rx => Err(err),
        }
    }

    /// Initiates an outbound mutual-TLS QUIC session (attempting TLS 1.3 0-RTT early data when a
    /// session ticket is cached, opening both primary and dedicated bulk connections concurrently)
    /// and completes the `Hello` handshake. Always enforces post-handshake [`TrustStore`]
    /// verification and falls back seamlessly to 1-RTT if early data is rejected.
    pub async fn connect(&self, addr: SocketAddr) -> Result<PeerSession, TransportError> {
        if self.inner.config.require_signed_links {
            return Err(TransportError::Handshake("signed link required".into()));
        }
        let server_name = "unbezel.local";
        let primary_connecting = self.inner.endpoint.connect(addr, server_name)?;
        let bulk_connecting = self.inner.bulk_endpoint.connect(addr, server_name).ok();

        let session = match primary_connecting.into_0rtt() {
            Ok((primary_conn, primary_zra)) => {
                self.connect_with_zero_rtt(addr, primary_conn, primary_zra, bulk_connecting)
                    .await?
            }
            Err(primary_connecting) => {
                self.connect_full_1rtt(
                    primary_connecting,
                    bulk_connecting,
                    InitialHandshakePayload::None,
                )
                .await?
            }
        };
        self.record_peer_v4(addr, session.is_protocol_v4());

        if session.has_dedicated_bulk_connection() {
            spawn_client_stripe_lane_connector(
                session.clone(),
                self.inner.stripe_endpoints.clone(),
                self.inner.trust.clone(),
                self.inner.config.control_stream_priority,
            );
        }
        Ok(session)
    }

    /// Initiates a 1-RTT mutual-TLS QUIC session carrying an initial [`CircleInviteOffer`]
    /// atomically as part of the control-stream handshake (zero race, zero invite codes).
    pub async fn connect_with_circle_invite(
        &self,
        addr: SocketAddr,
        offer: CircleInviteOffer,
    ) -> Result<PeerSession, TransportError> {
        if self.inner.config.require_signed_links {
            return Err(TransportError::Handshake("signed link required".into()));
        }
        let server_name = "unbezel.local";
        let primary_connecting = self.inner.endpoint.connect(addr, server_name)?;
        let bulk_connecting = self.inner.bulk_endpoint.connect(addr, server_name).ok();
        let session = self
            .connect_full_1rtt(
                primary_connecting,
                bulk_connecting,
                InitialHandshakePayload::CircleInvite(&offer),
            )
            .await?;

        if session.has_dedicated_bulk_connection() {
            spawn_client_stripe_lane_connector(
                session.clone(),
                self.inner.stripe_endpoints.clone(),
                self.inner.trust.clone(),
                self.inner.config.control_stream_priority,
            );
        }
        Ok(session)
    }

    /// Races multiple candidate peer addresses to deliver a direct LAN [`CircleInviteOffer`].
    pub async fn connect_best_with_circle_invite(
        &self,
        addrs: &[SocketAddr],
        offer: CircleInviteOffer,
    ) -> Result<PeerSession, TransportError> {
        let mut unique: Vec<SocketAddr> = Vec::with_capacity(addrs.len());
        for &addr in addrs {
            if !unique.contains(&addr) {
                unique.push(addr);
            }
        }
        if unique.is_empty() {
            return Err(TransportError::Handshake(
                "no candidate peer addresses provided".to_owned(),
            ));
        }
        if unique.len() == 1 {
            return self.connect_with_circle_invite(unique[0], offer).await;
        }

        let won = Arc::new(AtomicBool::new(false));
        let mut in_flight: JoinSet<Result<PeerSession, TransportError>> = JoinSet::new();

        let spawn_attempt =
            |set: &mut JoinSet<Result<PeerSession, TransportError>>, addr: SocketAddr| {
                let node = self.clone();
                let won_flag = Arc::clone(&won);
                let inv = offer.clone();
                set.spawn(async move {
                    let session = node.connect_with_circle_invite(addr, inv).await?;
                    if won_flag.swap(true, Ordering::AcqRel) {
                        session.close("happy eyeballs superseded");
                        return Err(TransportError::Disconnected);
                    }
                    Ok(session)
                });
            };

        spawn_attempt(&mut in_flight, unique[0]);
        let mut next_idx = 1usize;
        let mut last_err: Option<TransportError> = None;
        let stagger = tokio::time::sleep(HAPPY_EYEBALLS_STAGGER);
        tokio::pin!(stagger);

        while next_idx < unique.len() || !in_flight.is_empty() {
            if next_idx < unique.len() {
                tokio::select! {
                    biased;
                    Some(join_res) = in_flight.join_next(), if !in_flight.is_empty() => {
                        match join_res {
                            Ok(Ok(winner)) => {
                                drain_and_abort_losers(&mut in_flight);
                                return Ok(winner);
                            }
                            Ok(Err(err)) => {
                                last_err = Some(err);
                                spawn_attempt(&mut in_flight, unique[next_idx]);
                                next_idx += 1;
                                stagger
                                    .as_mut()
                                    .reset(tokio::time::Instant::now() + HAPPY_EYEBALLS_STAGGER);
                            }
                            Err(_) => {}
                        }
                    }
                    () = &mut stagger => {
                        spawn_attempt(&mut in_flight, unique[next_idx]);
                        next_idx += 1;
                        stagger
                            .as_mut()
                            .reset(tokio::time::Instant::now() + HAPPY_EYEBALLS_STAGGER);
                    }
                }
            } else if let Some(join_res) = in_flight.join_next().await {
                match join_res {
                    Ok(Ok(winner)) => {
                        drain_and_abort_losers(&mut in_flight);
                        return Ok(winner);
                    }
                    Ok(Err(err)) => {
                        last_err = Some(err);
                    }
                    Err(_) => {}
                }
            }
        }

        Err(last_err.unwrap_or(TransportError::Disconnected))
    }

    /// Initiates a 1-RTT mutual-TLS QUIC session exchanging cryptographic [`SpaceAttestation`]s
    /// atomically during handshake so circle-authorized member devices can verify each other
    /// before entering `DeskHubRuntime` (zero pairing prompt, zero public-Wi-Fi exposure).
    pub async fn connect_with_space_attestation(
        &self,
        addr: SocketAddr,
        attestation: SpaceAttestation,
    ) -> Result<PeerSession, TransportError> {
        if self.inner.config.require_signed_links {
            return Err(TransportError::Handshake("signed link required".into()));
        }
        self.connect_tagged(addr, InitialHandshakePayload::SpaceAttest(&attestation))
            .await
    }

    pub async fn connect_personal(
        &self,
        addr: SocketAddr,
        mode: PersonalLink,
    ) -> Result<PeerSession, TransportError> {
        self.connect_tagged(addr, InitialHandshakePayload::Personal(mode))
            .await
    }

    pub async fn connect_table(&self, addr: SocketAddr) -> Result<PeerSession, TransportError> {
        let connection = self.inner.endpoint.connect_with(
            self.inner.table_client.clone(),
            addr,
            "unbezel.local",
        )?;
        self.connect_full_1rtt(connection, None, InitialHandshakePayload::Table)
            .await
    }

    async fn connect_tagged(
        &self,
        addr: SocketAddr,
        payload: InitialHandshakePayload<'_>,
    ) -> Result<PeerSession, TransportError> {
        let server_name = "unbezel.local";
        let primary_connecting = self.inner.endpoint.connect(addr, server_name)?;
        let bulk_connecting = self.inner.bulk_endpoint.connect(addr, server_name).ok();
        let session = self
            .connect_full_1rtt(primary_connecting, bulk_connecting, payload)
            .await?;

        if session.has_dedicated_bulk_connection() {
            spawn_client_stripe_lane_connector(
                session.clone(),
                self.inner.stripe_endpoints.clone(),
                self.inner.trust.clone(),
                self.inner.config.control_stream_priority,
            );
        }
        Ok(session)
    }

    /// Races multiple candidate peer addresses for a space-attested circle auto-connect handshake.
    pub async fn connect_best_with_space_attestation(
        &self,
        addrs: &[SocketAddr],
        attestation: SpaceAttestation,
    ) -> Result<PeerSession, TransportError> {
        let mut unique: Vec<SocketAddr> = Vec::with_capacity(addrs.len());
        for &addr in addrs {
            if !unique.contains(&addr) {
                unique.push(addr);
            }
        }
        if unique.is_empty() {
            return Err(TransportError::Handshake(
                "no candidate peer addresses provided".to_owned(),
            ));
        }
        if unique.len() == 1 {
            return self
                .connect_with_space_attestation(unique[0], attestation)
                .await;
        }

        let won = Arc::new(AtomicBool::new(false));
        let mut in_flight: JoinSet<Result<PeerSession, TransportError>> = JoinSet::new();
        let spawn_attempt =
            |set: &mut JoinSet<Result<PeerSession, TransportError>>, addr: SocketAddr| {
                let node = self.clone();
                let won_flag = Arc::clone(&won);
                let att = attestation.clone();
                set.spawn(async move {
                    let session = node.connect_with_space_attestation(addr, att).await?;
                    if won_flag.swap(true, Ordering::AcqRel) {
                        session.close("happy eyeballs superseded");
                        return Err(TransportError::Disconnected);
                    }
                    Ok(session)
                });
            };

        spawn_attempt(&mut in_flight, unique[0]);
        let mut next_idx = 1usize;
        let mut last_err: Option<TransportError> = None;
        let stagger = tokio::time::sleep(HAPPY_EYEBALLS_STAGGER);
        tokio::pin!(stagger);

        while next_idx < unique.len() || !in_flight.is_empty() {
            if next_idx < unique.len() {
                tokio::select! {
                    biased;
                    Some(join_res) = in_flight.join_next(), if !in_flight.is_empty() => {
                        match join_res {
                            Ok(Ok(winner)) => {
                                drain_and_abort_losers(&mut in_flight);
                                return Ok(winner);
                            }
                            Ok(Err(err)) => {
                                last_err = Some(err);
                                spawn_attempt(&mut in_flight, unique[next_idx]);
                                next_idx += 1;
                                stagger
                                    .as_mut()
                                    .reset(tokio::time::Instant::now() + HAPPY_EYEBALLS_STAGGER);
                            }
                            Err(_) => {}
                        }
                    }
                    () = &mut stagger => {
                        spawn_attempt(&mut in_flight, unique[next_idx]);
                        next_idx += 1;
                        stagger
                            .as_mut()
                            .reset(tokio::time::Instant::now() + HAPPY_EYEBALLS_STAGGER);
                    }
                }
            } else if let Some(join_res) = in_flight.join_next().await {
                match join_res {
                    Ok(Ok(winner)) => {
                        drain_and_abort_losers(&mut in_flight);
                        return Ok(winner);
                    }
                    Ok(Err(err)) => {
                        last_err = Some(err);
                    }
                    Err(_) => {}
                }
            }
        }

        Err(last_err.unwrap_or(TransportError::Disconnected))
    }

    /// Races multiple candidate peer addresses using staggered Happy Eyeballs (25 ms stagger,
    /// immediate promotion on fast failure), returning the fastest verified [`PeerSession`] and
    /// cleanly closing any slower runners.
    pub async fn connect_best(&self, addrs: &[SocketAddr]) -> Result<PeerSession, TransportError> {
        let mut unique: Vec<SocketAddr> = Vec::with_capacity(addrs.len());
        for &addr in addrs {
            if !unique.contains(&addr) {
                unique.push(addr);
            }
        }
        if unique.is_empty() {
            return Err(TransportError::Handshake(
                "no candidate peer addresses provided".to_owned(),
            ));
        }
        if unique.len() == 1 {
            return self.connect(unique[0]).await;
        }

        let won = Arc::new(AtomicBool::new(false));
        let mut in_flight: JoinSet<Result<PeerSession, TransportError>> = JoinSet::new();

        let spawn_attempt =
            |set: &mut JoinSet<Result<PeerSession, TransportError>>, addr: SocketAddr| {
                let node = self.clone();
                let won_flag = Arc::clone(&won);
                set.spawn(async move {
                    let session = node.connect(addr).await?;
                    if won_flag.swap(true, Ordering::AcqRel) {
                        session.close("happy eyeballs superseded");
                        return Err(TransportError::Disconnected);
                    }
                    Ok(session)
                });
            };

        spawn_attempt(&mut in_flight, unique[0]);
        let mut next_idx = 1usize;
        let mut last_err: Option<TransportError> = None;
        let stagger = tokio::time::sleep(HAPPY_EYEBALLS_STAGGER);
        tokio::pin!(stagger);

        while next_idx < unique.len() || !in_flight.is_empty() {
            if next_idx < unique.len() {
                tokio::select! {
                    biased;
                    Some(join_res) = in_flight.join_next(), if !in_flight.is_empty() => {
                        match join_res {
                            Ok(Ok(winner)) => {
                                drain_and_abort_losers(&mut in_flight);
                                return Ok(winner);
                            }
                            Ok(Err(err)) => {
                                last_err = Some(err);
                                // Fast failure: immediately promote next candidate without waiting out stagger.
                                spawn_attempt(&mut in_flight, unique[next_idx]);
                                next_idx += 1;
                                stagger
                                    .as_mut()
                                    .reset(tokio::time::Instant::now() + HAPPY_EYEBALLS_STAGGER);
                            }
                            Err(_) => {}
                        }
                    }
                    () = &mut stagger => {
                        spawn_attempt(&mut in_flight, unique[next_idx]);
                        next_idx += 1;
                        stagger
                            .as_mut()
                            .reset(tokio::time::Instant::now() + HAPPY_EYEBALLS_STAGGER);
                    }
                }
            } else if let Some(join_res) = in_flight.join_next().await {
                match join_res {
                    Ok(Ok(winner)) => {
                        drain_and_abort_losers(&mut in_flight);
                        return Ok(winner);
                    }
                    Ok(Err(err)) => {
                        last_err = Some(err);
                    }
                    Err(_) => {}
                }
            }
        }

        Err(last_err.unwrap_or(TransportError::Disconnected))
    }

    fn record_peer_v4(&self, addr: SocketAddr, is_v4: bool) {
        if let Ok(mut map) = self.inner.last_peer_v4.lock() {
            if map.len() >= 64 && !map.contains_key(&addr) {
                map.clear();
            }
            map.insert(addr, is_v4);
        }
    }

    fn expected_zero_rtt_v4(&self, addr: SocketAddr) -> bool {
        self.inner
            .last_peer_v4
            .lock()
            .ok()
            .and_then(|map| map.get(&addr).copied())
            .unwrap_or(self.inner.config.prefer_protocol_v4)
    }

    #[allow(clippy::too_many_lines)]
    async fn connect_with_zero_rtt(
        &self,
        addr: SocketAddr,
        primary_conn: Connection,
        primary_zra: ZeroRttAccepted,
        bulk_connecting: Option<Connecting>,
    ) -> Result<PeerSession, TransportError> {
        let token = generate_pair_token()?;
        let early_is_v4 = self.expected_zero_rtt_v4(addr);
        let hello = ControlMessage::Hello {
            protocol_version: PROTOCOL_VERSION,
            device: self.inner.local_device.clone(),
        };
        let ctrl_prio = self.inner.config.control_stream_priority;

        let declare_dual = bulk_connecting.is_some();
        let early_v4_caps = self
            .inner
            .config
            .effective_capabilities_for(self.inner.local_device.platform, HandshakeMode::Standard);
        let (bulk_attempt, early_ctrl) = tokio::join!(
            async {
                match bulk_connecting {
                    Some(bc) => match bc.into_0rtt() {
                        Ok((bulk_conn, bulk_zra)) => {
                            let bind_sent_early = send_bulk_bind_frame(&bulk_conn, &token, ctrl_prio)
                                .await
                                .is_ok();
                            BulkConnectAttempt::ZeroRtt {
                                conn: bulk_conn,
                                zra: bulk_zra,
                                bind_sent_early,
                            }
                        }
                        Err(bc) => BulkConnectAttempt::Full(bc),
                    },
                    None => BulkConnectAttempt::None,
                }
            },
            async {
                match primary_conn.open_bi().await {
                    Ok((mut tx, rx)) => {
                        let _ = tx.set_priority(ctrl_prio);
                        let res = if early_is_v4 {
                            let tlvs = self.local_capability_tlvs();
                            let hs = build_client_v4_handshake(
                                &self.inner.local_device,
                                &self.inner.config,
                                &InitialHandshakePayload::None,
                                declare_dual.then_some(token),
                                &tlvs,
                            );
                            write_v4_handshake_frame(&mut tx, true, &hs).await
                        } else if declare_dual {
                            let mut prefix = [0u8; 17];
                            prefix[0] = STREAM_TAG_CONTROL_DUAL;
                            prefix[1..17].copy_from_slice(&token);
                            write_prefixed_control_frame(&mut tx, &prefix, &hello).await
                        } else {
                            write_prefixed_control_frame(&mut tx, &[STREAM_TAG_CONTROL], &hello)
                                .await
                        };
                        res.ok().map(|()| (tx, rx))
                    }
                    Err(_) => None,
                }
            }
        );

        // Drive primary TLS completion concurrently with companion bulk completion.
        let mut bulk_fut = std::pin::pin!(resolve_bulk_attempt(bulk_attempt));
        let mut primary_fut = std::pin::pin!(primary_zra);
        let mut bulk_resolved: Option<(Option<Connection>, bool)> = None;
        let primary_accepted = loop {
            tokio::select! {
                accepted = &mut primary_fut => break accepted,
                res = &mut bulk_fut, if bulk_resolved.is_none() => {
                    bulk_resolved = Some(res);
                }
            }
        };

        // `ZeroRttAccepted` returns `false` on both 0-RTT rejection AND fatal handshake failure;
        // check `close_reason()` immediately to distinguish connection loss from 1-RTT fallback.
        if let Some(reason) = primary_conn.close_reason() {
            if let Some((Some(bc), _)) = bulk_resolved {
                bc.close(VarInt::from_u32(0), b"primary handshake failed");
            }
            return Err(TransportError::Connection(reason));
        }

        let (mut bulk_conn, mut bulk_bind_accepted) = match bulk_resolved {
            Some(res) => res,
            None => (timeout(BULK_CONNECT_GRACE, bulk_fut).await).unwrap_or((None, false)),
        };

        // ALWAYS enforce post-handshake trust verification even when resuming via a cached ticket.
        let remote_fp = extract_peer_fingerprint(&primary_conn)?;
        if !self.inner.trust.verify_or_record(remote_fp) {
            primary_conn.close(VarInt::from_u32(0), b"peer fingerprint not trusted");
            if let Some(bc) = bulk_conn {
                bc.close(VarInt::from_u32(0), b"peer fingerprint not trusted");
            }
            return Err(TransportError::Handshake(format!(
                "untrusted peer certificate fingerprint {remote_fp}"
            )));
        }

        if let Some(ref bc) = bulk_conn
            && !extract_peer_fingerprint(bc).is_ok_and(|fp| fp == remote_fp)
        {
            bc.close(VarInt::from_u32(0), b"bulk fingerprint mismatch");
            bulk_conn = None;
            bulk_bind_accepted = false;
        }

        // If companion bulk connection succeeded via 1-RTT (or its 0-RTT was rejected), resend
        // the 17-byte bind frame carrying the exact same pairing token now.
        if let Some(ref bc) = bulk_conn
            && !bulk_bind_accepted
        {
            if send_bulk_bind_frame(bc, &token, ctrl_prio).await.is_ok() {
                bulk_bind_accepted = true;
            } else {
                bc.close(VarInt::from_u32(0), b"bulk bind write failed");
                bulk_conn = None;
            }
        }

        let negotiated_is_v4 = is_v4_alpn(&primary_conn);
        let (ctrl_tx, mut ctrl_rx, used_zero_rtt, is_v4) = if primary_accepted
            && early_is_v4 == negotiated_is_v4
            && let Some((tx, rx)) = early_ctrl
        {
            (tx, rx, true, negotiated_is_v4)
        } else {
            // Seamless 1-RTT fallback when server rejected 0-RTT early data.
            drop(early_ctrl);
            let is_v4 = negotiated_is_v4;
            let (mut tx, rx) = primary_conn.open_bi().await?;
            let _ = tx.set_priority(ctrl_prio);
            if is_v4 {
                let tlvs = self.local_capability_tlvs();
                let hs = build_client_v4_handshake(
                    &self.inner.local_device,
                    &self.inner.config,
                    &InitialHandshakePayload::None,
                    (bulk_bind_accepted && bulk_conn.is_some()).then_some(token),
                    &tlvs,
                );
                write_v4_handshake_frame(&mut tx, true, &hs).await?;
            } else if bulk_bind_accepted && bulk_conn.is_some() {
                let mut prefix = [0u8; 17];
                prefix[0] = STREAM_TAG_CONTROL_DUAL;
                prefix[1..17].copy_from_slice(&token);
                write_prefixed_control_frame(&mut tx, &prefix, &hello).await?;
            } else {
                write_prefixed_control_frame(&mut tx, &[STREAM_TAG_CONTROL], &hello).await?;
            }
            (tx, rx, false, is_v4)
        };

        let (remote_device, protocol) = if is_v4 {
            let server_hs = read_v4_handshake_frame(&mut ctrl_rx, false)
                .await?
                .ok_or_else(|| {
                    TransportError::Handshake("server closed before v4 handshake".to_owned())
                })?;
            let (dev, remote_caps, remote_tlvs, _) =
                validate_v4_server_handshake(server_hs, HandshakeMode::Standard)?;
            (
                dev,
                NegotiatedProtocol::v4(early_v4_caps, remote_caps, remote_tlvs),
            )
        } else {
            let peer_hello = read_control_frame(&mut ctrl_rx).await?.ok_or_else(|| {
                TransportError::Handshake("server closed before Hello".to_owned())
            })?;
            (validate_hello(peer_hello)?, NegotiatedProtocol::legacy_v3())
        };

        Ok(PeerSession::new(
            primary_conn,
            bulk_conn,
            remote_device,
            remote_fp,
            ctrl_tx,
            ctrl_rx,
            self.inner.config.clone(),
            true,
            used_zero_rtt,
            None,
            None,
            protocol,
        ))
    }

    #[allow(clippy::too_many_lines)]
    async fn connect_full_1rtt(
        &self,
        primary_connecting: Connecting,
        bulk_connecting: Option<Connecting>,
        initial_payload: InitialHandshakePayload<'_>,
    ) -> Result<PeerSession, TransportError> {
        let (connection, mut bulk_conn) = match bulk_connecting {
            Some(mut bulk_fut) => {
                let mut primary_fut = std::pin::pin!(primary_connecting);
                let mut bulk_result: Option<Result<Connection, quinn::ConnectionError>> = None;
                let primary_conn = loop {
                    tokio::select! {
                        res = &mut primary_fut => break res?,
                        res = &mut bulk_fut, if bulk_result.is_none() => {
                            bulk_result = Some(res);
                        }
                    }
                };
                let bulk = match bulk_result {
                    Some(Ok(c)) => Some(c),
                    Some(Err(_)) => None,
                    None => match timeout(BULK_CONNECT_GRACE, bulk_fut).await {
                        Ok(Ok(c)) => Some(c),
                        _ => None,
                    },
                };
                (primary_conn, bulk)
            }
            None => (primary_connecting.await?, None),
        };

        let remote_fp = extract_peer_fingerprint(&connection)?;
        let table_allowed = matches!(initial_payload, InitialHandshakePayload::Table)
            && self.inner.trust.permits_table(remote_fp);
        if !table_allowed && !self.inner.trust.verify_or_record(remote_fp) {
            connection.close(VarInt::from_u32(0), b"peer fingerprint not trusted");
            if let Some(bc) = bulk_conn {
                bc.close(VarInt::from_u32(0), b"peer fingerprint not trusted");
            }
            return Err(TransportError::Handshake(format!(
                "untrusted peer certificate fingerprint {remote_fp}"
            )));
        }

        // Ensure companion bulk connection authenticated the exact same peer certificate.
        if let Some(ref bc) = bulk_conn {
            let bulk_fp_matches = extract_peer_fingerprint(bc).is_ok_and(|fp| fp == remote_fp);
            if !bulk_fp_matches {
                bc.close(VarInt::from_u32(0), b"bulk fingerprint mismatch");
                bulk_conn = None;
            }
        }

        let (mut ctrl_tx, mut ctrl_rx) = connection.open_bi().await?;
        let _ = ctrl_tx.set_priority(self.inner.config.control_stream_priority);

        let mut pair_token: Option<[u8; 16]> = None;
        if let Some(ref bc) = bulk_conn {
            let token = generate_pair_token()?;
            if send_bulk_bind_frame(bc, &token, self.inner.config.control_stream_priority)
                .await
                .is_ok()
            {
                pair_token = Some(token);
            } else {
                bc.close(VarInt::from_u32(0), b"bulk bind write failed");
                bulk_conn = None;
            }
        }

        let (remote_device, server_attestation, protocol) = if is_v4_alpn(&connection) {
            let mode = initial_payload.handshake_mode();
            let tlvs = self.local_capability_tlvs();
            let client_hs = build_client_v4_handshake(
                &self.inner.local_device,
                &self.inner.config,
                &initial_payload,
                pair_token,
                &tlvs,
            );
            let local_caps = client_hs.capabilities;
            write_v4_handshake_frame(&mut ctrl_tx, true, &client_hs).await?;

            let server_hs = read_v4_handshake_frame(&mut ctrl_rx, false)
                .await?
                .ok_or_else(|| {
                    TransportError::Handshake("server closed before v4 handshake".to_owned())
                })?;
            let (dev, remote_caps, remote_tlvs, server_att) =
                validate_v4_server_handshake(server_hs, mode)?;
            (
                dev,
                server_att,
                NegotiatedProtocol::v4(local_caps, remote_caps, remote_tlvs),
            )
        } else {
            let hello = ControlMessage::Hello {
                protocol_version: PROTOCOL_VERSION,
                device: self.inner.local_device.clone(),
            };
            if let Some(token) = pair_token {
                let mut prefix = [0u8; 17];
                prefix[0] = match initial_payload {
                    InitialHandshakePayload::Table => TABLE_ONLY,
                    InitialHandshakePayload::None => STREAM_TAG_CONTROL_DUAL,
                    InitialHandshakePayload::Personal(PersonalLink::Pair) => PAIR_DUAL,
                    InitialHandshakePayload::Personal(PersonalLink::Resume) => RESUME_DUAL,
                    InitialHandshakePayload::CircleInvite(_) => STREAM_TAG_CONTROL_DUAL_INVITE,
                    InitialHandshakePayload::SpaceAttest(_) => STREAM_TAG_CONTROL_DUAL_ATTEST,
                };
                prefix[1..17].copy_from_slice(&token);
                write_prefixed_control_frame(&mut ctrl_tx, &prefix, &hello).await?;
            } else {
                let tag = match initial_payload {
                    InitialHandshakePayload::Table => TABLE_ONLY,
                    InitialHandshakePayload::None => STREAM_TAG_CONTROL,
                    InitialHandshakePayload::Personal(PersonalLink::Pair) => PAIR,
                    InitialHandshakePayload::Personal(PersonalLink::Resume) => RESUME,
                    InitialHandshakePayload::CircleInvite(_) => STREAM_TAG_CONTROL_INVITE,
                    InitialHandshakePayload::SpaceAttest(_) => STREAM_TAG_CONTROL_ATTEST,
                };
                write_prefixed_control_frame(&mut ctrl_tx, &[tag], &hello).await?;
            }
            match initial_payload {
                InitialHandshakePayload::None
                | InitialHandshakePayload::Personal(_)
                | InitialHandshakePayload::Table => {}
                InitialHandshakePayload::CircleInvite(offer) => {
                    write_control_frame(
                        &mut ctrl_tx,
                        &ControlMessage::CircleInviteOffer(Box::new(offer.clone())),
                    )
                    .await?;
                }
                InitialHandshakePayload::SpaceAttest(att) => {
                    write_control_frame(
                        &mut ctrl_tx,
                        &ControlMessage::SpaceSync(Box::new(SpaceSyncMessage {
                            attestation: att.clone(),
                            personal: None,
                        })),
                    )
                    .await?;
                }
            }

            let peer_hello = read_control_frame(&mut ctrl_rx).await?.ok_or_else(|| {
                TransportError::Handshake("server closed before Hello".to_owned())
            })?;
            let remote_device = validate_hello(peer_hello)?;

            let server_attestation =
                if matches!(initial_payload, InitialHandshakePayload::SpaceAttest(_)) {
                    match timeout(BULK_BIND_READ_TIMEOUT, read_control_frame(&mut ctrl_rx)).await {
                        Ok(Ok(Some(ControlMessage::SpaceSync(sync)))) => Some(sync.attestation),
                        Ok(Ok(_)) => {
                            return Err(TransportError::Handshake(
                                "expected SpaceSync attestation after attested Hello".to_owned(),
                            ));
                        }
                        Ok(Err(e)) => return Err(e),
                        Err(_) => {
                            return Err(TransportError::Handshake(
                                "timed out reading server SpaceAttestation".to_owned(),
                            ));
                        }
                    }
                } else {
                    None
                };
            (
                remote_device,
                server_attestation,
                NegotiatedProtocol::legacy_v3(),
            )
        };

        let mut session = PeerSession::new(
            connection,
            bulk_conn,
            remote_device,
            remote_fp,
            ctrl_tx,
            ctrl_rx,
            self.inner.config.clone(),
            true,
            false,
            None,
            server_attestation,
            protocol,
        );
        if let InitialHandshakePayload::Personal(mode) = initial_payload {
            session.personal_link = Some(mode);
        }
        session.table_only = matches!(initial_payload, InitialHandshakePayload::Table);
        Ok(session)
    }

    /// Stops accepting any new inbound QUIC connections while keeping already-established
    /// [`PeerSession`]s (including bulk and stripe lanes) alive and uninterrupted.
    pub fn stop_accepting(&self) {
        self.inner.endpoint.set_server_config(None);
        self.inner.bulk_endpoint.set_server_config(None);
        for ep in &self.inner.stripe_endpoints {
            ep.set_server_config(None);
        }
        self.inner.pairing.clear();
        self.inner.acceptor_task.abort();
        for task in &self.inner.stripe_acceptor_tasks {
            task.abort();
        }
        if let Ok(mut rx) = self.inner.accepted_rx.try_lock() {
            while let Ok(session) = rx.try_recv() {
                session.close("listener paused");
            }
        }
    }

    /// Closes primary, companion bulk, and stripe endpoints and notifies connected peers immediately.
    pub fn close(&self, reason: &str) {
        self.inner.pairing.clear();
        let bytes = reason.as_bytes();
        self.inner.endpoint.close(VarInt::from_u32(0), bytes);
        self.inner.bulk_endpoint.close(VarInt::from_u32(0), bytes);
        for ep in &self.inner.stripe_endpoints {
            ep.close(VarInt::from_u32(0), bytes);
        }
    }

    /// Waits for all connections and underlying UDP socket drivers to finish shutting down.
    pub async fn wait_idle(&self) {
        tokio::join!(
            self.inner.endpoint.wait_idle(),
            self.inner.bulk_endpoint.wait_idle(),
            self.inner.stripe_endpoints[0].wait_idle(),
            self.inner.stripe_endpoints[1].wait_idle(),
            self.inner.stripe_endpoints[2].wait_idle(),
        );
    }
}

fn drain_and_abort_losers(in_flight: &mut JoinSet<Result<PeerSession, TransportError>>) {
    while let Some(res) = in_flight.try_join_next() {
        if let Ok(Ok(loser)) = res {
            loser.close("happy eyeballs superseded");
        }
    }
    in_flight.abort_all();
}

async fn resolve_bulk_attempt(attempt: BulkConnectAttempt) -> (Option<Connection>, bool) {
    match attempt {
        BulkConnectAttempt::ZeroRtt {
            conn,
            zra,
            bind_sent_early,
        } => {
            let accepted = zra.await;
            if conn.close_reason().is_some() {
                (None, false)
            } else {
                (Some(conn), accepted && bind_sent_early)
            }
        }
        BulkConnectAttempt::Full(bc) => match bc.await {
            Ok(c) => (Some(c), false),
            Err(_) => (None, false),
        },
        BulkConnectAttempt::None => (None, false),
    }
}

async fn run_stripe_acceptor(
    endpoint: Endpoint,
    trust: TrustStore,
    pairing: Arc<BulkPairingTable>,
) {
    while let Some(incoming) = endpoint.accept().await {
        let trust = trust.clone();
        let pairing = Arc::clone(&pairing);
        tokio::spawn(async move {
            let Ok(connection) = incoming.await else {
                return;
            };
            if negotiated_alpn(&connection).as_deref() == Some(UNBEZEL_BULK_ALPN) {
                handle_incoming_bulk(connection, &trust, &pairing).await;
            } else {
                connection.close(VarInt::from_u32(0), b"bulk-only stripe endpoint");
            }
        });
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_acceptor(
    endpoint: Endpoint,
    primary_port: u16,
    stripe_ports: [u16; EXTRA_STRIPE_LANES],
    local_device: DeviceInfo,
    trust: TrustStore,
    config: QuicConfig,
    pairing: Arc<BulkPairingTable>,
    local_space_attestation: Arc<StdRwLock<Option<SpaceAttestation>>>,
    local_capability_tlvs: Arc<StdRwLock<Vec<CapabilityTlv>>>,
    sessions_tx: mpsc::UnboundedSender<PeerSession>,
    active_err_tx: ActiveErrSlot,
) {
    while let Some(incoming) = endpoint.accept().await {
        let local_device = local_device.clone();
        let trust = trust.clone();
        let config = config.clone();
        let pairing = Arc::clone(&pairing);
        let local_space_attestation = Arc::clone(&local_space_attestation);
        let local_capability_tlvs = Arc::clone(&local_capability_tlvs);
        let sessions_tx = sessions_tx.clone();
        let active_err_tx = Arc::clone(&active_err_tx);

        tokio::spawn(async move {
            let mut connecting = match incoming.accept() {
                Ok(c) => c,
                Err(e) => {
                    notify_accept_error(&active_err_tx, TransportError::Connection(e));
                    return;
                }
            };
            let is_bulk = connecting
                .handshake_data()
                .await
                .ok()
                .and_then(|d| d.downcast::<HandshakeData>().ok())
                .and_then(|h| h.protocol)
                .as_deref()
                == Some(UNBEZEL_BULK_ALPN);

            let connection = match connecting.await {
                Ok(c) => c,
                Err(e) => {
                    if !is_bulk {
                        notify_accept_error(&active_err_tx, TransportError::Connection(e));
                    }
                    return;
                }
            };

            if is_bulk || negotiated_alpn(&connection).as_deref() == Some(UNBEZEL_BULK_ALPN) {
                handle_incoming_bulk(connection, &trust, &pairing).await;
                return;
            }

            match handle_incoming_primary(
                connection,
                primary_port,
                stripe_ports,
                &local_device,
                &trust,
                &config,
                &pairing,
                &local_space_attestation,
                &local_capability_tlvs,
            )
            .await
            {
                Ok(session) => {
                    let _ = sessions_tx.send(session);
                }
                Err(e) => {
                    notify_accept_error(&active_err_tx, e);
                }
            }
        });
    }
}

fn notify_accept_error(slot: &ActiveErrSlot, err: TransportError) {
    if let Ok(mut guard) = slot.lock()
        && let Some(tx) = guard.take()
    {
        let _ = tx.send(err);
    }
}

async fn handle_incoming_bulk(
    connection: Connection,
    trust: &TrustStore,
    pairing: &BulkPairingTable,
) {
    let Ok(remote_fp) = extract_peer_fingerprint(&connection) else {
        connection.close(VarInt::from_u32(0), b"missing peer cert");
        return;
    };
    if !trust.verify_or_record(remote_fp) {
        connection.close(VarInt::from_u32(0), b"peer fingerprint not trusted");
        return;
    }

    let bind_result = timeout(BULK_BIND_READ_TIMEOUT, async {
        let mut rx = connection.accept_uni().await?;
        let mut frame = [0u8; 17];
        rx.read_exact(&mut frame).await?;
        if frame[0] != STREAM_TAG_BULK_BIND {
            return Err(TransportError::Handshake(format!(
                "expected bulk bind tag {STREAM_TAG_BULK_BIND:#x}, got {:#x}",
                frame[0]
            )));
        }
        let mut token = [0u8; 16];
        token.copy_from_slice(&frame[1..17]);
        Ok::<[u8; 16], TransportError>(token)
    })
    .await;

    match bind_result {
        Ok(Ok(token)) => pairing.insert_ready((remote_fp, token), connection),
        _ => connection.close(VarInt::from_u32(0), b"invalid bulk bind handshake"),
    }
}

#[allow(clippy::too_many_lines, clippy::too_many_arguments)]
async fn handle_incoming_primary(
    connection: Connection,
    primary_port: u16,
    stripe_ports: [u16; EXTRA_STRIPE_LANES],
    local_device: &DeviceInfo,
    trust: &TrustStore,
    config: &QuicConfig,
    pairing: &Arc<BulkPairingTable>,
    local_space_attestation: &Arc<StdRwLock<Option<SpaceAttestation>>>,
    local_capability_tlvs: &Arc<StdRwLock<Vec<CapabilityTlv>>>,
) -> Result<PeerSession, TransportError> {
    let remote_fp = extract_peer_fingerprint(&connection)?;
    let trusted = trust.verify_or_record(remote_fp);
    if !(trusted || config.accept_table_links && trust.permits_table(remote_fp)) {
        connection.close(VarInt::from_u32(0), b"peer fingerprint not trusted");
        return Err(TransportError::Handshake(format!(
            "untrusted client certificate fingerprint {remote_fp}"
        )));
    }

    if is_v4_alpn(&connection) {
        return handle_incoming_primary_v4(
            connection,
            remote_fp,
            trusted,
            primary_port,
            stripe_ports,
            local_device,
            config,
            pairing,
            local_space_attestation,
            local_capability_tlvs,
        )
        .await;
    }

    let (mut ctrl_tx, mut ctrl_rx) = connection.accept_bi().await?;
    let mut tag = [0u8; 1];
    ctrl_rx.read_exact(&mut tag).await?;

    if !trusted && tag[0] != TABLE_ONLY {
        return Err(TransportError::Handshake(
            "only table access permitted".into(),
        ));
    }
    if tag[0] == TABLE_ONLY && !config.accept_table_links {
        return Err(TransportError::Handshake("table links disabled".into()));
    }
    let personal_link = match tag[0] {
        PAIR | PAIR_DUAL => Some(PersonalLink::Pair),
        RESUME | RESUME_DUAL => Some(PersonalLink::Resume),
        _ => None,
    };
    if config.require_signed_links && personal_link.is_none() && tag[0] != TABLE_ONLY {
        connection.close(VarInt::from_u32(0), b"signed link required");
        return Err(TransportError::Handshake("signed link required".into()));
    }
    if personal_link.is_some() && !config.accept_personal_links {
        return Err(TransportError::Handshake("personal links disabled".into()));
    }
    let (pair_token, has_initial_invite, has_initial_attest) = match tag[0] {
        STREAM_TAG_CONTROL | PAIR | RESUME | TABLE_ONLY => (None, false, false),
        STREAM_TAG_CONTROL_INVITE => (None, true, false),
        STREAM_TAG_CONTROL_ATTEST => (None, false, true),
        STREAM_TAG_CONTROL_DUAL | PAIR_DUAL | RESUME_DUAL => {
            let mut token = [0u8; 16];
            ctrl_rx.read_exact(&mut token).await?;
            (Some(token), false, false)
        }
        STREAM_TAG_CONTROL_DUAL_INVITE => {
            let mut token = [0u8; 16];
            ctrl_rx.read_exact(&mut token).await?;
            (Some(token), true, false)
        }
        STREAM_TAG_CONTROL_DUAL_ATTEST => {
            let mut token = [0u8; 16];
            ctrl_rx.read_exact(&mut token).await?;
            (Some(token), false, true)
        }
        other => {
            return Err(TransportError::Handshake(format!(
                "expected control stream tag, got {other:#x}"
            )));
        }
    };
    let _ = ctrl_tx.set_priority(config.control_stream_priority);

    let peer_hello = read_control_frame(&mut ctrl_rx)
        .await?
        .ok_or_else(|| TransportError::Handshake("peer closed before Hello".to_owned()))?;
    let remote_device = match validate_hello(peer_hello) {
        Ok(dev) => dev,
        Err(err @ TransportError::VersionMismatch { .. }) => {
            // Reply with our Hello before closing so the remote peer also sees the exact
            // protocol version mismatch instead of a generic "server closed before Hello".
            let _ = write_control_frame(
                &mut ctrl_tx,
                &ControlMessage::Hello {
                    protocol_version: PROTOCOL_VERSION,
                    device: local_device.clone(),
                },
            )
            .await;
            let _ = ctrl_tx.finish();
            return Err(err);
        }
        Err(err) => return Err(err),
    };

    let initial_invite = if has_initial_invite {
        match timeout(BULK_BIND_READ_TIMEOUT, read_control_frame(&mut ctrl_rx)).await {
            Ok(Ok(Some(ControlMessage::CircleInviteOffer(offer)))) => Some(*offer),
            Ok(Ok(_)) => {
                return Err(TransportError::Handshake(
                    "expected CircleInviteOffer frame after invite Hello".to_owned(),
                ));
            }
            Ok(Err(e)) => return Err(e),
            Err(_) => {
                return Err(TransportError::Handshake(
                    "timed out reading CircleInviteOffer frame".to_owned(),
                ));
            }
        }
    } else {
        None
    };

    let initial_attest = if has_initial_attest {
        match timeout(BULK_BIND_READ_TIMEOUT, read_control_frame(&mut ctrl_rx)).await {
            Ok(Ok(Some(ControlMessage::SpaceSync(sync)))) => Some(sync.attestation),
            Ok(Ok(_)) => {
                return Err(TransportError::Handshake(
                    "expected SpaceSync attestation after attested Hello".to_owned(),
                ));
            }
            Ok(Err(e)) => return Err(e),
            Err(_) => {
                return Err(TransportError::Handshake(
                    "timed out reading client SpaceAttestation".to_owned(),
                ));
            }
        }
    } else {
        None
    };

    // Wait for companion bulk pairing BEFORE replying `Hello`, so both ends have their bulk
    // connection ready immediately when `connect()` and `accept()` return.
    let bulk_conn = if let Some(token) = pair_token {
        pairing
            .take_or_wait((remote_fp, token), BULK_PAIR_TIMEOUT)
            .await
    } else {
        None
    };

    write_control_frame(
        &mut ctrl_tx,
        &ControlMessage::Hello {
            protocol_version: PROTOCOL_VERSION,
            device: local_device.clone(),
        },
    )
    .await?;

    if has_initial_attest {
        let server_att = local_space_attestation
            .read()
            .ok()
            .and_then(|g| g.clone())
            .ok_or_else(|| {
                TransportError::Handshake(
                    "server has no local space attestation configured".to_owned(),
                )
            })?;
        write_control_frame(
            &mut ctrl_tx,
            &ControlMessage::SpaceSync(Box::new(SpaceSyncMessage {
                attestation: server_att,
                personal: None,
            })),
        )
        .await?;
    }

    let mut session = PeerSession::new(
        connection,
        bulk_conn,
        remote_device,
        remote_fp,
        ctrl_tx,
        ctrl_rx,
        config.clone(),
        false,
        false,
        initial_invite,
        initial_attest,
        NegotiatedProtocol::legacy_v3(),
    );
    session.personal_link = personal_link;
    session.table_only = tag[0] == TABLE_ONLY;

    if session.has_dedicated_bulk_connection() {
        spawn_server_stripe_lane_advertiser(
            session.clone(),
            primary_port,
            stripe_ports,
            Arc::clone(pairing),
        );
    }

    Ok(session)
}

#[allow(clippy::too_many_lines, clippy::too_many_arguments)]
async fn handle_incoming_primary_v4(
    connection: Connection,
    remote_fp: PeerFingerprint,
    trusted: bool,
    primary_port: u16,
    stripe_ports: [u16; EXTRA_STRIPE_LANES],
    local_device: &DeviceInfo,
    config: &QuicConfig,
    pairing: &Arc<BulkPairingTable>,
    local_space_attestation: &Arc<StdRwLock<Option<SpaceAttestation>>>,
    local_capability_tlvs: &Arc<StdRwLock<Vec<CapabilityTlv>>>,
) -> Result<PeerSession, TransportError> {
    let (mut ctrl_tx, mut ctrl_rx) = connection.accept_bi().await?;
    let _ = ctrl_tx.set_priority(config.control_stream_priority);

    let client_hs = read_v4_handshake_frame(&mut ctrl_rx, true)
        .await?
        .ok_or_else(|| TransportError::Handshake("peer closed before v4 handshake".to_owned()))?;
    if client_hs.role != HandshakeRole::Client {
        return Err(TransportError::Handshake(
            "expected Client role in incoming v4 handshake".to_owned(),
        ));
    }
    if client_hs.protocol_version != PROTOCOL_VERSION_V4 {
        let reply = ControlHandshakeV4::new(
            HandshakeRole::Server,
            HandshakeMode::Standard,
            local_device.clone(),
            ControlCapabilities::NONE,
        );
        let _ = write_v4_handshake_frame(&mut ctrl_tx, false, &reply).await;
        let _ = ctrl_tx.finish();
        let _ = timeout(Duration::from_millis(250), ctrl_tx.stopped()).await;
        return Err(TransportError::VersionMismatch {
            peer_id: client_hs.device.id.as_str().to_owned(),
            local_version: PROTOCOL_VERSION_V4,
            remote_version: client_hs.protocol_version,
        });
    }

    let mode = client_hs.mode;
    if !trusted && mode != HandshakeMode::TableOnly {
        connection.close(VarInt::from_u32(0), b"only table access permitted");
        return Err(TransportError::Handshake(
            "only table access permitted".into(),
        ));
    }
    if mode == HandshakeMode::TableOnly && !config.accept_table_links {
        return Err(TransportError::Handshake("table links disabled".into()));
    }
    let personal_link = match mode {
        HandshakeMode::PersonalPair => Some(PersonalLink::Pair),
        HandshakeMode::PersonalResume => Some(PersonalLink::Resume),
        _ => None,
    };
    if config.require_signed_links && personal_link.is_none() && mode != HandshakeMode::TableOnly {
        connection.close(VarInt::from_u32(0), b"signed link required");
        return Err(TransportError::Handshake("signed link required".into()));
    }
    if personal_link.is_some() && !config.accept_personal_links {
        return Err(TransportError::Handshake("personal links disabled".into()));
    }

    let server_attestation = if mode == HandshakeMode::SpaceAttest {
        let att = local_space_attestation
            .read()
            .ok()
            .and_then(|g| g.clone())
            .ok_or_else(|| {
                TransportError::Handshake(
                    "server has no local space attestation configured".to_owned(),
                )
            })?;
        Some(att)
    } else {
        None
    };

    // Wait for companion bulk pairing BEFORE replying with server handshake so both ends have
    // their bulk connection ready immediately when `connect()` and `accept()` return.
    let bulk_conn = if let Some(token) = client_hs.bulk_pair_token {
        pairing
            .take_or_wait((remote_fp, token), BULK_PAIR_TIMEOUT)
            .await
    } else {
        None
    };

    let local_caps = config.effective_capabilities_for(local_device.platform, mode);
    let mut server_hs = ControlHandshakeV4::new(
        HandshakeRole::Server,
        mode,
        local_device.clone(),
        local_caps,
    );
    if mode != HandshakeMode::TableOnly
        && let Ok(tlvs) = local_capability_tlvs.read()
    {
        attach_local_capability_tlvs(&mut server_hs, &tlvs);
    }
    server_hs.space_attestation = server_attestation.map(Box::new);
    write_v4_handshake_frame(&mut ctrl_tx, false, &server_hs).await?;

    let mut session = PeerSession::new(
        connection,
        bulk_conn,
        client_hs.device,
        remote_fp,
        ctrl_tx,
        ctrl_rx,
        config.clone(),
        false,
        false,
        client_hs.circle_invite.map(|o| *o),
        client_hs.space_attestation.map(|a| *a),
        NegotiatedProtocol::v4(local_caps, client_hs.capabilities, client_hs.tlvs),
    );
    session.personal_link = personal_link;
    session.table_only = mode == HandshakeMode::TableOnly;

    if session.has_dedicated_bulk_connection() {
        spawn_server_stripe_lane_advertiser(
            session.clone(),
            primary_port,
            stripe_ports,
            Arc::clone(pairing),
        );
    }

    Ok(session)
}

pub(super) fn attach_local_capability_tlvs(hs: &mut ControlHandshakeV4, tlvs: &[CapabilityTlv]) {
    for tlv in tlvs {
        if hs.tlvs.iter().any(|existing| existing.tag == tlv.tag) {
            continue;
        }
        let _ = hs.push_tlv(tlv.tag, tlv.value.clone());
    }
}

fn build_client_v4_handshake(
    local_device: &DeviceInfo,
    config: &QuicConfig,
    initial_payload: &InitialHandshakePayload<'_>,
    pair_token: Option<[u8; 16]>,
    local_tlvs: &[CapabilityTlv],
) -> ControlHandshakeV4 {
    let mode = initial_payload.handshake_mode();
    let local_caps = config.effective_capabilities_for(local_device.platform, mode);
    let mut hs = ControlHandshakeV4::new(
        HandshakeRole::Client,
        mode,
        local_device.clone(),
        local_caps,
    );
    if mode != HandshakeMode::TableOnly {
        hs.bulk_pair_token = pair_token;
        attach_local_capability_tlvs(&mut hs, local_tlvs);
    }
    match initial_payload {
        InitialHandshakePayload::CircleInvite(offer) => {
            hs.circle_invite = Some(Box::new((*offer).clone()));
        }
        InitialHandshakePayload::SpaceAttest(att) => {
            hs.space_attestation = Some(Box::new((*att).clone()));
        }
        InitialHandshakePayload::None
        | InitialHandshakePayload::Personal(_)
        | InitialHandshakePayload::Table => {}
    }
    hs
}

fn validate_v4_server_handshake(
    server_hs: ControlHandshakeV4,
    expected_mode: HandshakeMode,
) -> Result<
    (
        DeviceInfo,
        ControlCapabilities,
        Vec<CapabilityTlv>,
        Option<SpaceAttestation>,
    ),
    TransportError,
> {
    if server_hs.role != HandshakeRole::Server {
        return Err(TransportError::Handshake(
            "expected Server role in v4 handshake reply".to_owned(),
        ));
    }
    if server_hs.protocol_version != PROTOCOL_VERSION_V4 {
        return Err(TransportError::VersionMismatch {
            peer_id: server_hs.device.id.as_str().to_owned(),
            local_version: PROTOCOL_VERSION_V4,
            remote_version: server_hs.protocol_version,
        });
    }
    if server_hs.mode != expected_mode {
        return Err(TransportError::Handshake(format!(
            "v4 handshake mode mismatch: expected {expected_mode:?}, got {:?}",
            server_hs.mode
        )));
    }
    Ok((
        server_hs.device,
        server_hs.capabilities,
        server_hs.tlvs,
        server_hs.space_attestation.map(|a| *a),
    ))
}

fn derive_lane_token(base: &[u8; 16], lane_idx: usize) -> [u8; 16] {
    let mut t = *base;
    t[0] ^= (lane_idx as u8).wrapping_add(1);
    t
}

/// Lazily advertises the server's 3 extra dedicated UDP stripe endpoints over a bi-stream on
/// `bulk_0` (never blocking `accept()` and never interfering with `accept_uni()` bulk streams).
fn spawn_server_stripe_lane_advertiser(
    session: PeerSession,
    primary_port: u16,
    stripe_ports: [u16; EXTRA_STRIPE_LANES],
    pairing: Arc<BulkPairingTable>,
) {
    tokio::spawn(async move {
        let Some(bulk0) = session.primary_bulk_conn() else {
            return;
        };
        let Ok(base_token) = generate_pair_token() else {
            return;
        };
        let Ok((mut tx, _rx)) = bulk0.open_bi().await else {
            return;
        };

        let mut ad = [0u8; BULK_LANES_AD_BYTES];
        ad[0] = STREAM_TAG_BULK_LANES;
        ad[1..3].copy_from_slice(&primary_port.to_be_bytes());
        ad[3] = EXTRA_STRIPE_LANES as u8;
        for (i, port) in stripe_ports.iter().enumerate() {
            let off = 4 + i * 2;
            ad[off..off + 2].copy_from_slice(&port.to_be_bytes());
        }
        ad[4 + EXTRA_STRIPE_LANES * 2..].copy_from_slice(&base_token);

        if tx.write_all(&ad).await.is_err() || tx.finish().is_err() {
            return;
        }

        let remote_fp = session.remote_fingerprint();
        let mut waiters = JoinSet::new();
        for lane_idx in 0..EXTRA_STRIPE_LANES {
            let pairing = Arc::clone(&pairing);
            let sub_token = derive_lane_token(&base_token, lane_idx);
            waiters.spawn(async move {
                pairing
                    .take_or_wait((remote_fp, sub_token), BULK_PAIR_TIMEOUT)
                    .await
            });
        }

        let conn_closed = session.connection.closed();
        tokio::pin!(conn_closed);
        loop {
            tokio::select! {
                _ = &mut conn_closed => {
                    waiters.abort_all();
                    break;
                }
                maybe = waiters.join_next() => {
                    match maybe {
                        Some(Ok(Some(conn))) => session.attach_secondary_bulk_lane(conn),
                        Some(_) => {}
                        None => break,
                    }
                }
            }
        }
        session.mark_stripe_lanes_settled();
    });
}

/// Lazily connects the client's 3 extra dedicated UDP stripe endpoints in the background when
/// directly connected (automatically skipped behind port-translating UDP proxies or NATs).
fn spawn_client_stripe_lane_connector(
    session: PeerSession,
    stripe_endpoints: [Endpoint; EXTRA_STRIPE_LANES],
    trust: TrustStore,
    bind_priority: i32,
) {
    tokio::spawn(async move {
        let Some(bulk0) = session.primary_bulk_conn() else {
            session.mark_stripe_lanes_settled();
            return;
        };
        let conn_closed = session.connection.closed();
        tokio::pin!(conn_closed);
        let accepted_bi = tokio::select! {
            _ = &mut conn_closed => {
                session.mark_stripe_lanes_settled();
                return;
            }
            res = timeout(BULK_PAIR_TIMEOUT, bulk0.accept_bi()) => res,
        };
        let Ok(Ok((_tx, mut rx))) = accepted_bi else {
            session.mark_stripe_lanes_settled();
            return;
        };
        let mut ad = [0u8; BULK_LANES_AD_BYTES];
        let read_res = tokio::select! {
            _ = &mut conn_closed => {
                session.mark_stripe_lanes_settled();
                return;
            }
            res = timeout(BULK_BIND_READ_TIMEOUT, rx.read_exact(&mut ad)) => res,
        };
        if !matches!(read_res, Ok(Ok(()))) || ad[0] != STREAM_TAG_BULK_LANES {
            session.mark_stripe_lanes_settled();
            return;
        }

        let advertised_primary_port = u16::from_be_bytes([ad[1], ad[2]]);
        let remote_primary = session.remote_addr();
        // Skip direct ephemeral bulk ports when traversing a port-translating NAT or UDP proxy.
        if advertised_primary_port != remote_primary.port() {
            session.mark_stripe_lanes_settled();
            return;
        }
        let count = usize::from(ad[3]).min(EXTRA_STRIPE_LANES);
        let mut ports = [0u16; EXTRA_STRIPE_LANES];
        for (i, slot) in ports.iter_mut().enumerate().take(count) {
            let off = 4 + i * 2;
            *slot = u16::from_be_bytes([ad[off], ad[off + 1]]);
        }
        let mut base_token = [0u8; 16];
        base_token.copy_from_slice(&ad[4 + EXTRA_STRIPE_LANES * 2..]);

        let expected_fp = session.remote_fingerprint();
        let remote_ip = remote_primary.ip();
        let mut dialers = JoinSet::new();
        for (lane_idx, (ep, port)) in stripe_endpoints
            .into_iter()
            .zip(ports)
            .enumerate()
            .take(count)
        {
            if port == 0 {
                continue;
            }
            let target = SocketAddr::new(remote_ip, port);
            let sub_token = derive_lane_token(&base_token, lane_idx);
            let trust = trust.clone();
            dialers.spawn(async move {
                let connecting = ep.connect(target, "unbezel.local").ok()?;
                let conn = timeout(BULK_PAIR_TIMEOUT, connecting).await.ok()?.ok()?;
                if !extract_peer_fingerprint(&conn)
                    .is_ok_and(|fp| fp == expected_fp && trust.verify_or_record(fp))
                {
                    conn.close(VarInt::from_u32(0), b"stripe bulk fingerprint mismatch");
                    return None;
                }
                if send_bulk_bind_frame(&conn, &sub_token, bind_priority)
                    .await
                    .is_err()
                {
                    conn.close(VarInt::from_u32(0), b"stripe bulk bind failed");
                    return None;
                }
                Some(conn)
            });
        }

        loop {
            tokio::select! {
                _ = &mut conn_closed => {
                    dialers.abort_all();
                    break;
                }
                maybe = dialers.join_next() => {
                    match maybe {
                        Some(Ok(Some(conn))) => session.attach_secondary_bulk_lane(conn),
                        Some(_) => {}
                        None => break,
                    }
                }
            }
        }
        session.mark_stripe_lanes_settled();
    });
}

async fn send_bulk_bind_frame(
    bulk_conn: &Connection,
    token: &[u8; 16],
    priority: i32,
) -> Result<(), TransportError> {
    let mut tx = bulk_conn.open_uni().await?;
    let _ = tx.set_priority(priority);
    let mut frame = [0u8; 17];
    frame[0] = STREAM_TAG_BULK_BIND;
    frame[1..17].copy_from_slice(token);
    tx.write_all(&frame).await?;
    tx.finish()
        .map_err(|e| TransportError::Handshake(e.to_string()))?;
    Ok(())
}

async fn write_prefixed_control_frame(
    send: &mut SendStream,
    prefix: &[u8],
    msg: &ControlMessage,
) -> Result<(), TransportError> {
    let payload = encode_frame(msg)?;
    let len = u32::try_from(payload.len())
        .map_err(|_| TransportError::Handshake("control frame exceeds u32 length".to_owned()))?;
    let mut buf = Vec::with_capacity(prefix.len() + 4 + payload.len());
    buf.extend_from_slice(prefix);
    buf.extend_from_slice(&len.to_be_bytes());
    buf.extend_from_slice(&payload);
    send.write_all(&buf).await?;
    Ok(())
}

fn generate_pair_token() -> Result<[u8; 16], TransportError> {
    let mut token = [0u8; 16];
    ring_provider()
        .secure_random
        .fill(&mut token)
        .map_err(|_| TransportError::Tls("failed to generate random pairing token".to_owned()))?;
    Ok(token)
}

fn negotiated_alpn(conn: &Connection) -> Option<Vec<u8>> {
    let data = conn.handshake_data()?;
    let tls_data = data.downcast::<HandshakeData>().ok()?;
    tls_data.protocol
}

pub(super) fn is_v4_alpn(conn: &Connection) -> bool {
    negotiated_alpn(conn).as_deref() == Some(UNBEZEL_V2_ALPN)
}

async fn accept_any_lane_uni(lanes: &[Connection]) -> (usize, Result<RecvStream, quinn::ConnectionError>) {
    match lanes {
        [c0] => (0, c0.accept_uni().await),
        [c0, c1] => tokio::select! {
            r = c0.accept_uni() => (0, r),
            r = c1.accept_uni() => (1, r),
        },
        [c0, c1, c2] => tokio::select! {
            r = c0.accept_uni() => (0, r),
            r = c1.accept_uni() => (1, r),
            r = c2.accept_uni() => (2, r),
        },
        [c0, c1, c2, c3, ..] => tokio::select! {
            r = c0.accept_uni() => (0, r),
            r = c1.accept_uni() => (1, r),
            r = c2.accept_uni() => (2, r),
            r = c3.accept_uni() => (3, r),
        },
        [] => std::future::pending().await,
    }
}

const PATH_KIND_UNSET: u8 = 0;
const PATH_KIND_DIRECT_LAN: u8 = 1;
const PATH_KIND_DIRECT_WAN_IPV6: u8 = 2;
const PATH_KIND_DIRECT_WAN_IPV4: u8 = 3;
const PATH_KIND_RELAY: u8 = 4;

const fn encode_path_kind(kind: TransportPathKind) -> u8 {
    match kind {
        TransportPathKind::DirectLan => PATH_KIND_DIRECT_LAN,
        TransportPathKind::DirectWanIpv6 => PATH_KIND_DIRECT_WAN_IPV6,
        TransportPathKind::DirectWanIpv4 => PATH_KIND_DIRECT_WAN_IPV4,
        TransportPathKind::Relay => PATH_KIND_RELAY,
    }
}

const fn decode_path_kind(raw: u8) -> Option<TransportPathKind> {
    match raw {
        PATH_KIND_DIRECT_LAN => Some(TransportPathKind::DirectLan),
        PATH_KIND_DIRECT_WAN_IPV6 => Some(TransportPathKind::DirectWanIpv6),
        PATH_KIND_DIRECT_WAN_IPV4 => Some(TransportPathKind::DirectWanIpv4),
        PATH_KIND_RELAY => Some(TransportPathKind::Relay),
        _ => None,
    }
}

#[derive(Debug)]
struct PeerSessionExtras {
    initial_circle_invite: StdMutex<Option<CircleInviteOffer>>,
    initial_space_attestation: StdMutex<Option<SpaceAttestation>>,
    port_mapping: StdMutex<Option<PortMappingLease>>,
    transport_path_kind: AtomicU8,
    relay_peer_observed_ip: StdMutex<Option<IpAddr>>,
    relay_socket: StdMutex<Option<Arc<relay::RelaySocket>>>,
    bulk_in_progress: Arc<AtomicUsize>,
    /// Lock-free shutdown signal for background port-mapping lease renewal. Fired on both
    /// `PeerSession::close()` and `Drop` of the last `Arc<PeerSessionExtras>` clone so the
    /// renewal task never holds a strong `quinn::Connection` clone alive.
    lease_stop: watch::Sender<bool>,
}

impl Drop for PeerSessionExtras {
    fn drop(&mut self) {
        let _ = self.lease_stop.send(true);
    }
}

/// Active authenticated QUIC session with isolated Datagram, High-Priority Control, and Bulk lanes.
///
/// When connected to a dual-connection peer, Lane 3 bulk streams run on dedicated companion QUIC
/// connections (`unbezel-bulk/1`) backed by separate OS UDP sockets so multi-megabyte transfers
/// never contend with interactive pointer datagrams or keystroke control frames.
#[derive(Debug, Clone)]
pub struct PeerSession {
    connection_path: ConnectionPath,
    personal_link: Option<PersonalLink>,
    table_only: bool,
    connection: Connection,
    bulk_lanes: Arc<StdRwLock<Vec<Connection>>>,
    lanes_notify: Arc<Notify>,
    lanes_settled: Arc<AtomicBool>,
    closed: Arc<AtomicBool>,
    remote_device: DeviceInfo,
    remote_fingerprint: PeerFingerprint,
    control_tx: Arc<Mutex<SendStream>>,
    control_rx: Arc<Mutex<RecvStream>>,
    config: QuicConfig,
    is_outbound: bool,
    used_zero_rtt: bool,
    stripe_coordinator: Arc<StripeCoordinator>,
    pending_bulk_handles: Arc<Mutex<VecDeque<IncomingBulkStream>>>,
    extras: Arc<PeerSessionExtras>,
    protocol: NegotiatedProtocol,
}

impl PeerSession {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn new(
        connection: Connection,
        bulk_connection: Option<Connection>,
        remote_device: DeviceInfo,
        remote_fingerprint: PeerFingerprint,
        control_tx: SendStream,
        control_rx: RecvStream,
        config: QuicConfig,
        is_outbound: bool,
        used_zero_rtt: bool,
        initial_circle_invite: Option<CircleInviteOffer>,
        initial_space_attestation: Option<SpaceAttestation>,
        protocol: NegotiatedProtocol,
    ) -> Self {
        let mut lanes = Vec::with_capacity(1 + EXTRA_STRIPE_LANES);
        let has_bulk = bulk_connection.is_some();
        if let Some(bc) = bulk_connection {
            lanes.push(bc);
        }
        let connection_path = direct_connection_path(connection.remote_address());
        Self {
            connection_path,
            personal_link: None,
            table_only: false,
            connection,
            bulk_lanes: Arc::new(StdRwLock::new(lanes)),
            lanes_notify: Arc::new(Notify::new()),
            lanes_settled: Arc::new(AtomicBool::new(!has_bulk)),
            closed: Arc::new(AtomicBool::new(false)),
            remote_device,
            remote_fingerprint,
            control_tx: Arc::new(Mutex::new(control_tx)),
            control_rx: Arc::new(Mutex::new(control_rx)),
            config,
            is_outbound,
            used_zero_rtt,
            stripe_coordinator: Arc::new(StripeCoordinator::default()),
            pending_bulk_handles: Arc::new(Mutex::new(VecDeque::new())),
            extras: Arc::new(PeerSessionExtras {
                initial_circle_invite: StdMutex::new(initial_circle_invite),
                initial_space_attestation: StdMutex::new(initial_space_attestation),
                port_mapping: StdMutex::new(None),
                transport_path_kind: AtomicU8::new(PATH_KIND_UNSET),
                relay_peer_observed_ip: StdMutex::new(None),
                relay_socket: StdMutex::new(None),
                bulk_in_progress: Arc::default(),
                lease_stop: watch::channel(false).0,
            }),
            protocol,
        }
    }

    /// Wire control protocol version negotiated for this session (`3` for `unbezel/1`, `4` for `unbezel/2`).
    #[must_use]
    pub fn protocol_version(&self) -> u16 {
        self.protocol.protocol_version
    }

    /// Returns `true` when this session negotiated Control Protocol v4 (`unbezel/2`).
    #[must_use]
    pub fn is_protocol_v4(&self) -> bool {
        self.protocol.protocol_version >= PROTOCOL_VERSION_V4
    }

    /// Local [`ControlCapabilities`] advertised during the handshake (`NONE` on legacy v3 sessions).
    #[must_use]
    pub fn local_capabilities(&self) -> ControlCapabilities {
        self.protocol.local_capabilities
    }

    /// Remote peer's [`ControlCapabilities`] advertised during the handshake (`NONE` on legacy v3 sessions).
    #[must_use]
    pub fn remote_capabilities(&self) -> ControlCapabilities {
        self.protocol.remote_capabilities
    }

    /// Mutually supported [`ControlCapabilities`] intersection (`local & remote`).
    #[must_use]
    pub fn negotiated_capabilities(&self) -> ControlCapabilities {
        self.protocol
            .local_capabilities
            .intersection(self.protocol.remote_capabilities)
    }

    /// Forward-compatible TLV extensions advertised by the remote peer during a v4 handshake.
    #[must_use]
    pub fn remote_capability_tlvs(&self) -> &[CapabilityTlv] {
        &self.protocol.remote_capability_tlvs
    }

    /// Returns the first remote v4 TLV extension value matching `tag`, if present.
    #[must_use]
    pub fn remote_capability_tlv(&self, tag: u16) -> Option<&[u8]> {
        self.protocol
            .remote_capability_tlvs
            .iter()
            .find(|tlv| tlv.tag == tag)
            .map(|tlv| tlv.value.as_slice())
    }

    fn set_relay_socket(&self, socket: Arc<relay::RelaySocket>) {
        if let Ok(mut guard) = self.extras.relay_socket.lock() {
            *guard = Some(socket);
        }
    }

    /// Returns `true` when this session runs over a `UBR3` relay socket capable of in-place
    /// 1-RTT `UBRC` UDP rebinding on mobile network changes (Wi-Fi <-> 5G).
    #[must_use]
    pub fn supports_relay_rebind(&self) -> bool {
        self.extras.relay_socket.lock().is_ok_and(|g| g.is_some())
    }

    /// Opens a fresh local UDP socket and performs a 1-RTT `UBRC` return-routability rebind on
    /// the live relay circuit without dropping the QUIC session.
    pub async fn rebind_relay_udp(
        &self,
        timeout: Duration,
    ) -> Result<RelayPathStatus, TransportError> {
        let socket = self
            .extras
            .relay_socket
            .lock()
            .ok()
            .and_then(|g| g.clone())
            .ok_or_else(|| {
                TransportError::Handshake("session does not use a rebindable relay socket".into())
            })?;
        socket.rebind_udp(timeout).await
    }

    /// Takes the initial [`CircleInviteOffer`] delivered atomically in the handshake, if any.
    pub fn take_initial_circle_invite(&self) -> Option<CircleInviteOffer> {
        self.extras
            .initial_circle_invite
            .lock()
            .ok()
            .and_then(|mut guard| guard.take())
    }

    /// Takes the remote peer's [`SpaceAttestation`] exchanged atomically during a space-attested
    /// circle handshake, if any.
    pub fn take_initial_space_attestation(&self) -> Option<SpaceAttestation> {
        self.extras
            .initial_space_attestation
            .lock()
            .ok()
            .and_then(|mut guard| guard.take())
    }

    pub fn remote_device(&self) -> &DeviceInfo {
        &self.remote_device
    }

    pub fn remote_fingerprint(&self) -> PeerFingerprint {
        self.remote_fingerprint
    }

    /// Preserve legacy short codes on v3 links. Signed members are keyed by full TLS identity.
    pub fn peer_key(&self) -> String {
        if self.personal_link.is_some() {
            self.remote_fingerprint.full_hex()
        } else {
            self.remote_fingerprint.short_code()
        }
    }

    pub fn table_only(&self) -> bool {
        self.table_only
    }

    /// On a personal link, call only after the roster stream has been established.
    pub async fn table_stream(
        &self,
        open: bool,
    ) -> Result<(SendStream, RecvStream), TransportError> {
        if !self.table_only && self.personal_link.is_none() {
            return Err(TransportError::Handshake("missing table handshake".into()));
        }
        Ok(if open {
            self.connection.open_bi().await?
        } else {
            self.connection.accept_bi().await?
        })
    }

    pub fn personal_link(&self) -> Option<PersonalLink> {
        self.personal_link
    }

    /// A separate reliable stream keeps durable roster writes off the input lane.
    pub async fn roster_stream(&self) -> Result<(SendStream, RecvStream), TransportError> {
        if self.personal_link.is_none() {
            return Err(TransportError::Handshake(
                "missing personal handshake".into(),
            ));
        }
        Ok(if self.is_outbound {
            self.connection.open_bi().await?
        } else {
            self.connection.accept_bi().await?
        })
    }

    /// Returns the active network path (direct LAN/WAN or relayed circuit).
    pub fn connection_path(&self) -> ConnectionPath {
        self.connection_path.clone()
    }

    /// Returns the fine-grained transport path kind (`DirectLan`, `DirectWanIpv6`,
    /// `DirectWanIpv4`, or `Relay`) for telemetry and future seamless path switching.
    pub fn transport_path_kind(&self) -> TransportPathKind {
        decode_path_kind(self.extras.transport_path_kind.load(Ordering::Acquire)).unwrap_or_else(
            || TransportPathKind::from_connection_path(&self.connection_path, self.remote_addr()),
        )
    }

    pub(super) fn set_transport_path_kind(&self, kind: TransportPathKind) {
        self.extras
            .transport_path_kind
            .store(encode_path_kind(kind), Ordering::Release);
    }

    /// Returns the relay-attested remote peer IPv4/IPv6 observed on the relay control plane, if any.
    pub fn relay_peer_observed_ip(&self) -> Option<IpAddr> {
        self.extras
            .relay_peer_observed_ip
            .lock()
            .ok()
            .and_then(|guard| *guard)
    }

    pub(super) fn set_relay_peer_observed_ip(&self, ip: Option<IpAddr>) {
        if let Ok(mut guard) = self.extras.relay_peer_observed_ip.lock() {
            *guard = ip;
        }
    }

    /// Exports a 32-byte RFC 8446 §7.5 TLS 1.3 session-bound keying material secret for Phase-2
    /// `UBH2` symmetric NAT traversal.
    ///
    /// Both endpoints of the active mTLS 1.3 QUIC session derive the exact same secret without
    /// transmitting it on the wire, keeping Phase-2 authentication cryptographically independent
    /// of the Phase-1 `UBHP` `punch_token`.
    #[must_use]
    pub fn export_p2p_v2_secret(&self) -> Option<[u8; 32]> {
        let mut out = [0u8; 32];
        self.connection
            .export_keying_material(
                &mut out,
                b"EXPORTER-unbezel-p2p-v2",
                b"unbezel-wan-p2p-symmetric-v2",
            )
            .ok()?;
        Some(out)
    }

    /// Returns the active (non-expired) gateway `UPnP`/PCP/NAT-PMP port-mapping lease if this
    /// session was established using an automatically mapped IPv4 port.
    pub fn port_mapping(&self) -> Option<PortMappingLease> {
        self.extras
            .port_mapping
            .lock()
            .ok()
            .and_then(|guard| guard.clone())
            .filter(|lease| !lease.is_expired(Instant::now()))
    }

    /// Attaches a uniquely owned gateway [`port_map::OwnedPortMapping`] to this session and spawns
    /// a background renewal/cleanup task bound to application session ownership (`Weak<PeerSessionExtras>`
    /// + `lease_stop` watch channel) so it never keeps an abandoned `quinn::Connection` alive.
    pub(super) fn attach_port_mapping(&self, mut owned: port_map::OwnedPortMapping) {
        let Some(initial_lease) = owned.lease().cloned() else {
            return;
        };
        if self.closed.load(Ordering::Acquire) || self.connection.close_reason().is_some() {
            drop(owned);
            return;
        }
        if let Ok(mut guard) = self.extras.port_mapping.lock() {
            *guard = Some(initial_lease);
        }
        let weak_extras = Arc::downgrade(&self.extras);
        let mut stop_rx = self.extras.lease_stop.subscribe();
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                let mut consecutive_renew_failures: u32 = 0;
                loop {
                    if *stop_rx.borrow() || weak_extras.strong_count() == 0 {
                        break;
                    }
                    let Some(active) = owned.lease().cloned() else {
                        break;
                    };
                    let now = Instant::now();
                    if active.is_expired(now) {
                        if let Some(extras) = weak_extras.upgrade()
                            && let Ok(mut guard) = extras.port_mapping.lock()
                        {
                            *guard = None;
                        }
                        break;
                    }
                    let half_life = active.lifetime / 2;
                    let remaining = active
                        .lifetime
                        .saturating_sub(now.saturating_duration_since(active.acquired_at));
                    let wait = if consecutive_renew_failures == 0 {
                        let elapsed = now.saturating_duration_since(active.acquired_at);
                        let min_wait = Duration::from_millis(50).min(half_life.max(Duration::from_millis(1)));
                        half_life.saturating_sub(elapsed).max(min_wait)
                    } else {
                        // Retry before actual expiry on transient renewal failure.
                        (remaining / 2)
                            .max(Duration::from_millis(50))
                            .min(Duration::from_secs(5))
                            .min(remaining)
                    };
                    tokio::select! {
                        biased;
                        changed = stop_rx.changed() => {
                            if changed.is_err() || *stop_rx.borrow() {
                                break;
                            }
                        }
                        () = tokio::time::sleep(wait) => {
                            if *stop_rx.borrow() || weak_extras.strong_count() == 0 {
                                break;
                            }
                            if let Some(renewed) = active.renew(Duration::from_millis(800)).await {
                                consecutive_renew_failures = 0;
                                owned.replace(renewed.clone());
                                if let Some(extras) = weak_extras.upgrade()
                                    && let Ok(mut guard) = extras.port_mapping.lock()
                                {
                                    *guard = Some(renewed);
                                }
                            } else {
                                consecutive_renew_failures = consecutive_renew_failures.saturating_add(1);
                                if active.is_expired(Instant::now()) {
                                    if let Some(extras) = weak_extras.upgrade()
                                        && let Ok(mut guard) = extras.port_mapping.lock()
                                    {
                                        *guard = None;
                                    }
                                    break;
                                }
                            }
                        }
                    }
                }
                if let Some(extras) = weak_extras.upgrade()
                    && let Ok(mut guard) = extras.port_mapping.lock()
                {
                    *guard = None;
                }
                let _ = owned.release_now(Duration::from_millis(400)).await;
            });
        }
    }

    /// A relayed connection's address belongs to the relay, not a direct media peer.
    pub fn via_relay(&self) -> bool {
        self.connection_path.is_relay()
    }

    pub fn remote_addr(&self) -> SocketAddr {
        self.connection.remote_address()
    }

    pub fn rtt(&self) -> Duration {
        self.connection.rtt()
    }

    /// Application streams on the primary connection, excluding QUIC keepalives.
    pub fn stream_frames(&self) -> u64 {
        let stats = self.connection.stats();
        stats.frame_rx.stream.wrapping_add(stats.frame_tx.stream)
    }

    pub fn remote_closed_with(&self, reason: &[u8]) -> bool {
        matches!(self.connection.close_reason(),
            Some(quinn::ConnectionError::ApplicationClosed(close)) if close.reason.as_ref() == reason)
    }

    /// Sample only when an idle probe is due. ACKs and transport keepalives
    /// are deliberately excluded from the count.
    pub fn bulk_stream_frames(&self) -> u64 {
        self.bulk_lanes.read().map_or(0, |lanes| {
            lanes.iter().fold(0u64, |count, lane| {
                let stats = lane.stats();
                count.wrapping_add(stats.frame_rx.stream).wrapping_add(stats.frame_tx.stream)
            })
        })
    }

    /// Returns `true` when this session was initiated locally via [`QuicNode::connect`]
    /// (`false` for inbound sessions accepted via [`QuicNode::accept`]).
    pub fn is_outbound(&self) -> bool {
        self.is_outbound
    }

    /// Returns `true` when this session completed its QUIC handshake using accepted TLS 1.3 0-RTT
    /// early data.
    pub fn used_zero_rtt(&self) -> bool {
        self.used_zero_rtt
    }

    /// Returns `true` when Lane 3 bulk transfers are isolated on a dedicated companion QUIC connection.
    pub fn has_dedicated_bulk_connection(&self) -> bool {
        self.bulk_lanes
            .read()
            .is_ok_and(|lanes| !lanes.is_empty())
    }

    fn primary_bulk_conn(&self) -> Option<Connection> {
        self.bulk_lanes
            .read()
            .ok()
            .and_then(|lanes| {
                lanes
                    .iter()
                    .find(|c| c.close_reason().is_none())
                    .cloned()
            })
    }

    fn bulk_conn(&self) -> Connection {
        self.primary_bulk_conn()
            .unwrap_or_else(|| self.connection.clone())
    }

    fn bulk_lanes_snapshot(&self) -> Vec<Connection> {
        self.bulk_lanes.read().map_or_default(|lanes| {
            lanes
                .iter()
                .filter(|c| c.close_reason().is_none())
                .cloned()
                .collect()
        })
    }

    fn attach_secondary_bulk_lane(&self, conn: Connection) {
        if self.closed.load(Ordering::Acquire) || self.connection.close_reason().is_some() {
            conn.close(VarInt::from_u32(0), b"session closed");
            return;
        }
        if let Ok(mut lanes) = self.bulk_lanes.write() {
            if self.closed.load(Ordering::Acquire) || lanes.len() >= MAX_BULK_LANES {
                conn.close(VarInt::from_u32(0), b"stripe lane unneeded");
                return;
            }
            lanes.push(conn);
        } else {
            conn.close(VarInt::from_u32(0), b"stripe lane lock poisoned");
            return;
        }
        self.lanes_notify.notify_waiters();
    }

    fn mark_stripe_lanes_settled(&self) {
        self.lanes_settled.store(true, Ordering::Release);
        self.lanes_notify.notify_waiters();
    }

    async fn wait_for_stripe_lanes_ready(&self, max_wait: Duration) {
        let deadline = tokio::time::Instant::now() + max_wait;
        loop {
            if self.lanes_settled.load(Ordering::Acquire)
                || self.closed.load(Ordering::Acquire)
                || self
                    .bulk_lanes
                    .read()
                    .is_ok_and(|l| l.len() >= MAX_BULK_LANES)
            {
                return;
            }
            let notified = self.lanes_notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.lanes_settled.load(Ordering::Acquire)
                || self
                    .bulk_lanes
                    .read()
                    .is_ok_and(|l| l.len() >= MAX_BULK_LANES)
            {
                return;
            }
            if tokio::time::timeout_at(deadline, &mut notified).await.is_err() {
                return;
            }
        }
    }

    fn prune_dead_secondary_lanes(&self) {
        if let Ok(mut lanes) = self.bulk_lanes.write() {
            let mut i = 0usize;
            lanes.retain(|c| {
                let keep = i == 0 || c.close_reason().is_none();
                i += 1;
                keep
            });
        }
    }

    fn interactive_bulk_priority(&self) -> i32 {
        self.config
            .bulk_stream_priority
            .saturating_add(INTERACTIVE_BULK_PRIORITY_BOOST)
    }

    async fn accept_uni_stream(&self) -> Result<RecvStream, TransportError> {
        loop {
            if self.closed.load(Ordering::Acquire) {
                return Err(TransportError::Disconnected);
            }
            let notified = self.lanes_notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();

            let lanes = self.bulk_lanes_snapshot();
            if lanes.is_empty() {
                return Ok(self.connection.accept_uni().await?);
            }

            tokio::select! {
                (idx, res) = accept_any_lane_uni(&lanes) => {
                    match res {
                        Ok(stream) => return Ok(stream),
                        Err(e) => {
                            if let Some(reason) = self.connection.close_reason() {
                                return Err(TransportError::Connection(reason));
                            }
                            if idx == 0
                                && self
                                    .bulk_lanes
                                    .read()
                                    .is_ok_and(|l| l.first().is_some_and(|c| c.close_reason().is_some()))
                            {
                                return Err(TransportError::Connection(e));
                            }
                            self.prune_dead_secondary_lanes();
                        }
                    }
                }
                res = self.connection.accept_uni() => return Ok(res?),
                () = &mut notified => {}
            }
        }
    }

    /// Lane 1: Sends an unreliable, zero-HOL-blocking QUIC datagram on the interactive connection.
    pub fn send_datagram(&self, frame: &DatagramFrame) -> Result<(), TransportError> {
        let bytes = encode_datagram_bytes(frame)?;
        self.connection.send_datagram(bytes)?;
        Ok(())
    }

    /// Lane 1: Receives the next unreliable QUIC datagram from the interactive connection.
    pub async fn recv_datagram(&self) -> Result<DatagramFrame, TransportError> {
        let raw = self.connection.read_datagram().await?;
        decode_datagram_bytes(&raw)
    }

    /// Lane 1 (raw): Sends an opaque unreliable QUIC datagram (e.g. USP fallback media packet).
    pub fn send_raw_datagram(&self, data: bytes::Bytes) -> Result<(), TransportError> {
        self.connection.send_datagram(data)?;
        Ok(())
    }

    /// Lane 1 (raw): Receives the next opaque unreliable QUIC datagram for caller-side demuxing.
    pub async fn recv_raw_datagram(&self) -> Result<bytes::Bytes, TransportError> {
        Ok(self.connection.read_datagram().await?)
    }

    /// Lane 1: Returns the current maximum QUIC datagram payload size advertised by the connection.
    pub fn max_datagram_size(&self) -> Option<usize> {
        self.connection.max_datagram_size()
    }

    /// Lane 1: Returns the bytes currently available in Quinn's outgoing datagram buffer before
    /// older unsent datagrams would be silently evicted.
    pub fn datagram_send_buffer_space(&self) -> usize {
        self.connection.datagram_send_buffer_space()
    }

    /// Lane 2: Sends a high-priority reliable control message on the interactive connection.
    pub async fn send_control(&self, msg: &ControlMessage) -> Result<(), TransportError> {
        let mut guard = self.control_tx.lock().await;
        write_control_frame(&mut guard, msg).await
    }

    /// Lane 2: Receives the next high-priority reliable control message from the interactive connection.
    pub async fn recv_control(&self) -> Result<Option<ControlMessage>, TransportError> {
        let mut guard = self.control_rx.lock().await;
        read_control_frame(&mut guard).await
    }

    /// Clipboard, screenshot and file payloads being sent or received on this session.
    pub fn bulk_transfers(&self) -> usize {
        self.extras.bulk_in_progress.load(Ordering::Acquire)
    }

    fn bulk_started(&self) -> BulkInProgress {
        BulkInProgress::start(&self.extras.bulk_in_progress)
    }

    /// Lane 3: Opens a low-priority bulk unidirectional stream and transmits `total_bytes`.
    pub async fn send_bulk_stream(
        &self,
        payload_id: u64,
        total_bytes: u64,
        chunk_size: usize,
    ) -> Result<BulkStats, TransportError> {
        let _in_progress = self.bulk_started();
        let mut send = self.bulk_conn().open_uni().await?;
        let _ = send.set_priority(self.config.bulk_stream_priority);
        write_bulk_stream(&mut send, payload_id, total_bytes, chunk_size).await
    }

    /// Lane 3: Accepts and drains the next incoming synthetic benchmark bulk stream.
    pub async fn accept_bulk_stream(&self) -> Result<BulkStats, TransportError> {
        let mut recv = self.accept_uni_stream().await?;
        read_bulk_stream(&mut recv).await
    }

    /// Lane 3 (M3): Streams on-demand clipboard bytes with higher interactive priority and BLAKE3 verification.
    pub async fn send_clipboard_bulk(
        &self,
        offer_id: PayloadId,
        mime_type: String,
        bytes: &[u8],
    ) -> Result<SentBulkSummary, TransportError> {
        let _in_progress = self.bulk_started();
        let mut send = self.bulk_conn().open_uni().await?;
        let _ = send.set_priority(self.interactive_bulk_priority());
        write_clipboard_bulk(&mut send, offer_id, mime_type, bytes).await
    }

    /// Streams clipboard bytes and awaits QUIC transport delivery confirmation (`stopped()`)
    /// so ephemeral one-shot callers do not tear down the connection before bytes are acked.
    pub async fn send_clipboard_bulk_confirmed(
        &self,
        offer_id: PayloadId,
        mime_type: String,
        bytes: &[u8],
    ) -> Result<SentBulkSummary, TransportError> {
        let _in_progress = self.bulk_started();
        let mut send = self.bulk_conn().open_uni().await?;
        let _ = send.set_priority(self.interactive_bulk_priority());
        let summary = write_clipboard_bulk(&mut send, offer_id, mime_type, bytes).await?;
        match send.stopped().await {
            Ok(None) => Ok(summary),
            Ok(Some(code)) => Err(TransportError::Handshake(format!(
                "clipboard bulk stream reset by peer (code={code})"
            ))),
            Err(e) => Err(TransportError::Handshake(format!(
                "clipboard bulk confirmation failed: {e}"
            ))),
        }
    }

    /// Lane 3 (M3/Wave-2): Streams a local file from disk with adaptive LZ4 compression, parallel
    /// 4-stream striping for files `>= 16 MiB`, and end-to-end uncompressed BLAKE3 verification.
    pub async fn send_shelf_file_bulk(
        &self,
        payload_id: PayloadId,
        relative_path: String,
        source_path: &Path,
    ) -> Result<SentBulkSummary, TransportError> {
        let _in_progress = self.bulk_started();
        let total_bytes = tokio::fs::metadata(source_path).await?.len();
        if total_bytes >= STRIPED_MIN_BYTES {
            let (framed_v2, shared_file) = probe_file_compressible(source_path, total_bytes).await?;
            if !framed_v2 && self.has_dedicated_bulk_connection() {
                self.wait_for_stripe_lanes_ready(STRIPE_LANES_READY_WAIT)
                    .await;
            }
            let mut lanes = self.bulk_lanes_snapshot();
            if lanes.is_empty() {
                lanes.push(self.connection.clone());
            }
            return write_striped_file_bulk_multi(
                &lanes,
                self.config.bulk_stream_priority,
                BulkPayloadKind::ShelfFile {
                    payload_id,
                    relative_path,
                },
                source_path,
                total_bytes,
                framed_v2,
                shared_file,
            )
            .await;
        }
        let mut send = self.bulk_conn().open_uni().await?;
        let _ = send.set_priority(self.config.bulk_stream_priority);
        write_shelf_file_bulk(&mut send, payload_id, relative_path, source_path).await
    }

    /// Lane 3 (Agent): Streams a captured screen image with higher interactive priority so it
    /// preempts concurrent background file streams.
    pub async fn send_screenshot_bulk(
        &self,
        capture: &CapturedScreen,
    ) -> Result<SentBulkSummary, TransportError> {
        let _in_progress = self.bulk_started();
        let mut send = self.bulk_conn().open_uni().await?;
        let _ = send.set_priority(self.interactive_bulk_priority());
        write_screenshot_bulk(&mut send, capture).await
    }

    /// Lane 3 (P1/Wave-2): Streams a file for bidirectional authorized path push or pull with
    /// adaptive LZ4 compression, 4-stream striping for files `>= 16 MiB`, and BLAKE3 verification.
    pub async fn send_direct_file_bulk(
        &self,
        request_id: u64,
        target_path: String,
        overwrite: bool,
        is_pull_reply: bool,
        source_path: &Path,
    ) -> Result<SentBulkSummary, TransportError> {
        let _in_progress = self.bulk_started();
        let total_bytes = tokio::fs::metadata(source_path).await?.len();
        if total_bytes >= STRIPED_MIN_BYTES {
            let (framed_v2, shared_file) = probe_file_compressible(source_path, total_bytes).await?;
            if !framed_v2 && self.has_dedicated_bulk_connection() {
                self.wait_for_stripe_lanes_ready(STRIPE_LANES_READY_WAIT)
                    .await;
            }
            let mut lanes = self.bulk_lanes_snapshot();
            if lanes.is_empty() {
                lanes.push(self.connection.clone());
            }
            return write_striped_file_bulk_multi(
                &lanes,
                self.config.bulk_stream_priority,
                BulkPayloadKind::DirectFile {
                    request_id,
                    target_path,
                    overwrite,
                    is_pull_reply,
                },
                source_path,
                total_bytes,
                framed_v2,
                shared_file,
            )
            .await;
        }
        let mut send = self.bulk_conn().open_uni().await?;
        let _ = send.set_priority(self.config.bulk_stream_priority);
        write_direct_file_bulk(
            &mut send,
            request_id,
            target_path,
            overwrite,
            is_pull_reply,
            source_path,
        )
        .await
    }

    /// Lane 3: Accepts the next incoming logical bulk payload handle from any companion bulk lane
    /// or the primary connection without reading its body, transparently multiplexing parallel
    /// stripes for `STREAM_TAG_STRIPED_BULK` transfers.
    pub async fn accept_bulk_stream_handle(&self) -> Result<IncomingBulkStream, TransportError> {
        if let Some(queued) = self.pending_bulk_handles.lock().await.pop_front() {
            return Ok(queued);
        }
        let stream = self.accept_next_logical_bulk().await?;
        Ok(stream.counted(&self.extras.bulk_in_progress))
    }

    async fn classify_incoming_uni(
        &self,
        mut recv: RecvStream,
    ) -> Result<Option<IncomingBulkStream>, TransportError> {
        let mut tag = [0u8; 1];
        match recv.read_exact(&mut tag).await {
            Ok(()) => {}
            Err(quinn::ReadExactError::ReadError(quinn::ReadError::ConnectionLost(ce))) => {
                self.stripe_coordinator.abort_all();
                return Err(TransportError::Connection(ce));
            }
            Err(e) => {
                return Ok(Some(IncomingBulkStream::from_err(
                    TransportError::ReadExact(e),
                )));
            }
        }

        if tag[0] == STREAM_TAG_STRIPED_BULK {
            let header = match read_striped_header(&mut recv).await {
                Ok(h) => h,
                Err(e) if e.is_connection_closed() => {
                    self.stripe_coordinator.abort_all();
                    return Err(e);
                }
                Err(e) => return Ok(Some(IncomingBulkStream::from_err(e))),
            };
            match self.stripe_coordinator.dispatch(header, recv) {
                StripeDispatch::First(stream) => Ok(Some(stream)),
                StripeDispatch::Attached => Ok(None),
                StripeDispatch::Rejected(err) => Ok(Some(IncomingBulkStream::from_err(err))),
            }
        } else {
            Ok(Some(IncomingBulkStream::single_with_tag(tag[0], recv)))
        }
    }

    async fn accept_next_logical_bulk(&self) -> Result<IncomingBulkStream, TransportError> {
        loop {
            let recv = match self.accept_uni_stream().await {
                Ok(r) => r,
                Err(e) => {
                    if e.is_connection_closed() {
                        self.stripe_coordinator.abort_all();
                    }
                    return Err(e);
                }
            };
            if let Some(stream) = self.classify_incoming_uni(recv).await? {
                return Ok(stream);
            }
        }
    }

    /// Lane 3 (M3/Wave-2): Accepts the next incoming typed clipboard, screenshot, or file bulk
    /// payload (including 4-stream parallel-striped large files).
    pub async fn accept_typed_bulk(
        &self,
        inbox_dir: &Path,
    ) -> Result<ReceivedBulkPayload, TransportError> {
        let stream = self.accept_bulk_stream_handle().await?;
        if !stream.is_striped() {
            return stream.receive(inbox_dir).await;
        }

        // Pump companion stripes using only cancel-safe `accept_uni_stream()` inside `select!`.
        // Once a `RecvStream` is dequeued, classify it unconditionally so unrelated concurrent
        // streams arriving right as the striped transfer finishes are never lost.
        let mut recv_fut = std::pin::pin!(stream.receive(inbox_dir));
        loop {
            tokio::select! {
                res = &mut recv_fut => return res,
                accepted = self.accept_uni_stream() => {
                    match accepted {
                        Ok(recv) => match self.classify_incoming_uni(recv).await {
                            Ok(Some(other)) => {
                                let other = other.counted(&self.extras.bulk_in_progress);
                                self.pending_bulk_handles.lock().await.push_back(other);
                            }
                            Err(e) if e.is_connection_closed() => {
                                return recv_fut.await;
                            }
                            Ok(None) | Err(_) => {}
                        },
                        Err(e) if e.is_connection_closed() => {
                            self.stripe_coordinator.abort_all();
                            return recv_fut.await;
                        }
                        Err(_) => {}
                    }
                }
            }
        }
    }

    /// Lane 3: Accepts incoming bulk streams strictly looking for a `BulkPayloadKind::Clipboard`
    /// matching `expected_offer_id` within `max_bytes`. Unrelated file/screenshot streams are
    /// stopped before reading their body and never touch the local filesystem.
    pub async fn accept_clipboard_bulk_matching(
        &self,
        expected_offer_id: PayloadId,
        max_bytes: u64,
    ) -> Result<crate::bulk::ClipboardBulkMatch, TransportError> {
        let stream = self.accept_bulk_stream_handle().await?;
        stream
            .receive_clipboard_only(expected_offer_id, max_bytes)
            .await
    }

    /// Returns `true` if this session has been closed locally or by the remote peer.
    #[must_use]
    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Acquire) || self.connection.close_reason().is_some()
    }

    /// Waits until the primary connection is closed locally, by the remote peer, or by a timeout.
    pub async fn closed(&self) {
        self.connection.closed().await;
    }

    /// Closes the primary interactive connection and all companion bulk connections cleanly.
    pub fn close(&self, reason: &str) {
        self.closed.store(true, Ordering::Release);
        let _ = self.extras.lease_stop.send(true);
        self.stripe_coordinator.abort_all();
        let bytes = reason.as_bytes();
        // Closing twice would replace the peer's reason with ours, and a path upgrade is told
        // from a lost connection by that reason.
        if self.connection.close_reason().is_none() {
            self.connection.close(VarInt::from_u32(0), bytes);
        }
        if let Ok(mut lanes) = self.bulk_lanes.write() {
            for bulk in lanes.drain(..) {
                bulk.close(VarInt::from_u32(0), bytes);
            }
        }
        self.lanes_notify.notify_waiters();
    }

    /// Runs a standard M1 responder loop: echoes Datagram `Ping -> Pong`, answers
    /// `ControlMessage::Heartbeat -> HeartbeatAck`, and drains concurrent Bulk streams.
    pub fn spawn_responder(self) -> tokio::task::JoinHandle<()> {
        tokio::spawn(async move {
            let dgram_session = self.clone();
            let dgram_task = tokio::spawn(async move {
                while let Ok(frame) = dgram_session.recv_datagram().await {
                    if let DatagramFrame::Ping { seq, sent_at_us } = frame {
                        let _ = dgram_session
                            .send_datagram(&DatagramFrame::Pong { seq, sent_at_us });
                    }
                }
            });

            let bulk_session = self.clone();
            let bulk_task = tokio::spawn(async move {
                while bulk_session.accept_bulk_stream().await.is_ok() {}
            });

            let ctrl_session = self;
            while let Ok(Some(msg)) = ctrl_session.recv_control().await {
                if let ControlMessage::Heartbeat { sent_at_ms } = msg {
                    let _ = ctrl_session
                        .send_control(&ControlMessage::HeartbeatAck { sent_at_ms })
                        .await;
                }
            }

            dgram_task.abort();
            bulk_task.abort();
        })
    }
}

fn validate_hello(msg: ControlMessage) -> Result<DeviceInfo, TransportError> {
    match msg {
        ControlMessage::Hello {
            protocol_version,
            device,
        } => {
            if protocol_version != PROTOCOL_VERSION {
                return Err(TransportError::VersionMismatch {
                    peer_id: device.id.as_str().to_owned(),
                    local_version: PROTOCOL_VERSION,
                    remote_version: protocol_version,
                });
            }
            Ok(device)
        }
        other => Err(TransportError::Handshake(format!(
            "expected Hello as first control frame, got {other:?}"
        ))),
    }
}

fn extract_peer_fingerprint(conn: &Connection) -> Result<PeerFingerprint, TransportError> {
    let identity = conn.peer_identity().ok_or_else(|| {
        TransportError::Handshake("peer presented no TLS certificate identity".to_owned())
    })?;
    let certs = identity
        .downcast::<Vec<CertificateDer<'static>>>()
        .map_err(|_| TransportError::Handshake("unexpected peer identity type".to_owned()))?;
    let leaf = certs
        .first()
        .ok_or_else(|| TransportError::Handshake("empty peer certificate chain".to_owned()))?;
    Ok(PeerFingerprint::from_cert_der(leaf.as_ref()))
}

fn build_interactive_transport_config(
    cfg: &QuicConfig,
) -> Result<Arc<TransportConfig>, TransportError> {
    let mut transport = TransportConfig::default();
    let idle = cfg
        .idle_timeout
        .try_into()
        .map_err(|e| TransportError::Tls(format!("invalid idle timeout: {e}")))?;
    transport.max_idle_timeout(Some(idle));
    transport.keep_alive_interval(Some(cfg.heartbeat_interval));
    transport.initial_rtt(LAN_INITIAL_RTT);
    transport.send_fairness(false);
    transport.send_window(INTERACTIVE_SEND_WINDOW_BYTES);
    transport.receive_window(VarInt::from_u32(INTERACTIVE_RECEIVE_WINDOW_BYTES));
    transport.stream_receive_window(VarInt::from_u32(INTERACTIVE_STREAM_RECEIVE_WINDOW_BYTES));
    transport.datagram_receive_buffer_size(Some(cfg.datagram_buffer_bytes));
    transport.datagram_send_buffer_size(cfg.datagram_buffer_bytes);
    Ok(Arc::new(transport))
}

fn build_bulk_transport_config(
    cfg: &QuicConfig,
    allow_datagrams: bool,
) -> Result<Arc<TransportConfig>, TransportError> {
    let mut transport = TransportConfig::default();
    let idle = cfg
        .idle_timeout
        .try_into()
        .map_err(|e| TransportError::Tls(format!("invalid idle timeout: {e}")))?;
    transport.max_idle_timeout(Some(idle));
    transport.keep_alive_interval(Some(cfg.heartbeat_interval));
    transport.initial_rtt(LAN_INITIAL_RTT);
    transport.send_fairness(false);
    transport.max_concurrent_uni_streams(VarInt::from_u32(BULK_MAX_CONCURRENT_UNI_STREAMS));
    transport.send_window(BULK_SEND_WINDOW_BYTES);
    transport.receive_window(VarInt::from_u32(BULK_RECEIVE_WINDOW_BYTES));
    transport.stream_receive_window(VarInt::from_u32(BULK_STREAM_RECEIVE_WINDOW_BYTES));

    let mut cubic = CubicConfig::default();
    cubic.initial_window(BULK_INITIAL_CWND_BYTES);
    transport.congestion_controller_factory(Arc::new(cubic));

    let mut mtud = MtuDiscoveryConfig::default();
    mtud.upper_bound(BULK_MTUD_UPPER_BOUND);
    mtud.minimum_change(BULK_MTUD_MIN_CHANGE);
    transport.mtu_discovery_config(Some(mtud));

    if allow_datagrams {
        transport.datagram_receive_buffer_size(Some(cfg.datagram_buffer_bytes));
        transport.datagram_send_buffer_size(cfg.datagram_buffer_bytes);
    } else {
        transport.datagram_receive_buffer_size(None);
    }

    Ok(Arc::new(transport))
}

fn build_server_config(
    identity: &NodeIdentity,
    trust: TrustStore,
    cfg: &QuicConfig,
    relay_only: bool,
) -> Result<ServerConfig, TransportError> {
    let verifier = Arc::new(FingerprintVerifier::new(trust, cfg.accept_table_links));
    let mut tls = rustls::ServerConfig::builder_with_provider(ring_provider())
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(|e| TransportError::Tls(e.to_string()))?
        .with_client_cert_verifier(verifier)
        .with_single_cert(identity.cert_chain(), identity.private_key())
        .map_err(|e| TransportError::Tls(e.to_string()))?;
    tls.alpn_protocols = if cfg.prefer_protocol_v4 {
        vec![UNBEZEL_V2_ALPN.to_vec(), UNBEZEL_ALPN.to_vec()]
    } else {
        vec![UNBEZEL_ALPN.to_vec()]
    };
    if relay_only {
        tls.send_tls13_tickets = 0;
    } else {
        tls.alpn_protocols.push(UNBEZEL_BULK_ALPN.to_vec());
        tls.max_early_data_size = u32::MAX;
        tls.send_tls13_tickets = SERVER_SEND_TLS13_TICKETS;
        tls.session_storage = server_session_storage_for(identity.fingerprint());
    }

    let quic_crypto = QuicServerConfig::try_from(tls)
        .map_err(|e| TransportError::Tls(format!("quic server tls error: {e}")))?;
    let mut server_cfg = ServerConfig::with_crypto(Arc::new(quic_crypto));
    server_cfg.transport_config(build_bulk_transport_config(cfg, true)?);
    Ok(server_cfg)
}

fn build_interactive_client_config(
    identity: &NodeIdentity,
    trust: TrustStore,
    cfg: &QuicConfig,
    table_only: bool,
) -> Result<ClientConfig, TransportError> {
    let verifier = Arc::new(FingerprintVerifier::new(trust, table_only));
    let mut tls = rustls::ClientConfig::builder_with_provider(ring_provider())
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(|e| TransportError::Tls(e.to_string()))?
        .dangerous()
        .with_custom_certificate_verifier(verifier)
        .with_client_auth_cert(identity.cert_chain(), identity.private_key())
        .map_err(|e| TransportError::Tls(e.to_string()))?;
    tls.alpn_protocols = if cfg.prefer_protocol_v4 {
        vec![UNBEZEL_V2_ALPN.to_vec(), UNBEZEL_ALPN.to_vec()]
    } else {
        vec![UNBEZEL_ALPN.to_vec()]
    };
    tls.resumption = Resumption::in_memory_sessions(TLS_RESUMPTION_SESSIONS);
    tls.enable_early_data = !table_only;

    let quic_crypto = QuicClientConfig::try_from(tls)
        .map_err(|e| TransportError::Tls(format!("quic client tls error: {e}")))?;
    let mut client_cfg = ClientConfig::new(Arc::new(quic_crypto));
    client_cfg.transport_config(build_interactive_transport_config(cfg)?);
    Ok(client_cfg)
}

fn build_bulk_client_config(
    identity: &NodeIdentity,
    trust: TrustStore,
    cfg: &QuicConfig,
) -> Result<ClientConfig, TransportError> {
    let verifier = Arc::new(FingerprintVerifier::new(trust, false));
    let mut tls = rustls::ClientConfig::builder_with_provider(ring_provider())
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(|e| TransportError::Tls(e.to_string()))?
        .dangerous()
        .with_custom_certificate_verifier(verifier)
        .with_client_auth_cert(identity.cert_chain(), identity.private_key())
        .map_err(|e| TransportError::Tls(e.to_string()))?;
    tls.alpn_protocols = vec![UNBEZEL_BULK_ALPN.to_vec()];
    tls.resumption = Resumption::in_memory_sessions(TLS_RESUMPTION_SESSIONS);
    tls.enable_early_data = true;

    let quic_crypto = QuicClientConfig::try_from(tls)
        .map_err(|e| TransportError::Tls(format!("quic bulk client tls error: {e}")))?;
    let mut client_cfg = ClientConfig::new(Arc::new(quic_crypto));
    client_cfg.transport_config(build_bulk_transport_config(cfg, false)?);
    Ok(client_cfg)
}

fn make_endpoint(
    config: EndpointConfig,
    server: Option<ServerConfig>,
    socket: std::net::UdpSocket,
    runtime: Arc<dyn quinn::Runtime>,
) -> std::io::Result<Endpoint> {
    // Also run the transport suite with the iOS adapter on macOS.
    #[cfg(any(target_os = "ios", all(test, target_os = "macos")))]
    let socket = ios_udp::wrap(socket)?;
    #[cfg(not(any(target_os = "ios", all(test, target_os = "macos"))))]
    let socket = runtime.wrap_udp_socket(socket)?;
    Endpoint::new_with_abstract_socket(config, server, socket, runtime)
}

fn bind_tuned_udp_socket(addr: SocketAddr) -> Result<std::net::UdpSocket, TransportError> {
    let socket = std::net::UdpSocket::bind(addr)?;
    if let Ok(state) = quinn::udp::UdpSocketState::new(quinn::udp::UdpSockRef::from(&socket)) {
        for target in UDP_SOCKET_BUFFER_TARGETS {
            if state
                .set_recv_buffer_size(quinn::udp::UdpSockRef::from(&socket), target)
                .is_ok()
            {
                break;
            }
        }
        for target in UDP_SOCKET_BUFFER_TARGETS {
            if state
                .set_send_buffer_size(quinn::udp::UdpSockRef::from(&socket), target)
                .is_ok()
            {
                break;
            }
        }
    }
    Ok(socket)
}

#[cfg(test)]
mod tests {
    use unbezel_proto::{DeviceCapabilities, DeviceId, DeviceRole, DisplaySpec, Platform};

    use super::*;

    fn sample_dev(id: &str) -> DeviceInfo {
        DeviceInfo::new(
            DeviceId::new(id),
            id,
            Platform::Android,
            DeviceRole::Control,
            DisplaySpec::from_diagonal_inches(1080, 2400, 6.5, 2.0),
            DeviceCapabilities::mobile_pocket(),
        )
    }

    #[tokio::test]
    async fn app_endpoints_reject_legacy_sessions_even_for_previously_trusted_peers() {
        use crate::space::SpaceIdentity;
        use unbezel_proto::{CirclePreset, DeviceMode};

        let client_id = NodeIdentity::generate("client").unwrap();
        let trust = TrustStore::allow_pairing_tofu();
        trust.trust(client_id.fingerprint());
        let server = QuicNode::bind(
            "127.0.0.1:0".parse().unwrap(),
            sample_dev("host"),
            NodeIdentity::generate("host").unwrap(),
            trust,
            QuicConfig::app_listener(),
        )
        .unwrap();
        let client = QuicNode::bind(
            "127.0.0.1:0".parse().unwrap(),
            sample_dev("client"),
            client_id,
            TrustStore::allow_pairing_tofu(),
            QuicConfig::default(),
        )
        .unwrap();
        let addr = server.local_addr().unwrap();
        let invite = CircleInviteOffer {
            invite_id: 1,
            circle_id: "CR-HOME-OLD".into(),
            name: "Old table".into(),
            preset: CirclePreset::Home,
            inviter_owner: "old".into(),
            expires_at_ms: None,
        };
        let proof = SpaceIdentity::generate("old", DeviceMode::Personal)
            .unwrap()
            .sign_device_attestation(&client.fingerprint().full_hex())
            .unwrap();
        timeout(Duration::from_secs(10), async {
            assert!(client.connect(addr).await.is_err());
            assert!(client.connect_with_circle_invite(addr, invite).await.is_err());
            assert!(client.connect_with_space_attestation(addr, proof).await.is_err());
            assert!(server.connect(client.local_addr().unwrap()).await.is_err());
            let paired = client.connect_personal(addr, PersonalLink::Pair).await.unwrap();
            let received = server.accept().await.unwrap().unwrap();
            assert_eq!(received.personal_link(), Some(PersonalLink::Pair));
            assert_eq!(paired.personal_link(), received.personal_link());
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn table_pins_allow_only_table_reconnect_and_honor_revocation() {
        let id = NodeIdentity::generate("guest").unwrap();
        let fp = id.fingerprint();
        let trust = TrustStore::pinned_only();
        trust.sync_table_peers([fp]);
        let host = NodeIdentity::generate("host").unwrap();
        let guest_trust = TrustStore::pinned_only();
        guest_trust.sync_table_peers([host.fingerprint()]);
        let server = QuicNode::bind(
            "127.0.0.1:0".parse().unwrap(),
            sample_dev("host"),
            host,
            trust.clone(),
            QuicConfig {
                accept_personal_links: true,
                accept_table_links: true,
                ..Default::default()
            },
        )
        .unwrap();
        let guest = QuicNode::bind(
            "127.0.0.1:0".parse().unwrap(),
            sample_dev("guest"),
            id,
            guest_trust.clone(),
            QuicConfig::default(),
        )
        .unwrap();
        let addr = server.local_addr().unwrap();
        timeout(Duration::from_secs(6), async {
            let outgoing = guest.connect_table(addr).await.unwrap();
            let incoming = server.accept().await.unwrap().unwrap();
            assert!(incoming.table_only() && outgoing.table_only());
            assert!(!trust.is_trusted(fp));
            // A trusted server must still reject a guest attempting to use
            // its table credential for either kind of non-table session.
            guest_trust.trust(outgoing.remote_fingerprint());
            assert!(
                guest
                    .connect_personal(addr, PersonalLink::Resume)
                    .await
                    .is_err()
            );
            assert!(guest.connect(addr).await.is_err());
            trust.revoke(fp);
            trust.sync_table_peers([fp]);
            assert!(guest.connect_table(addr).await.is_err());
        })
        .await
        .unwrap();
    }

    #[test]
    fn validate_hello_rejects_mismatched_versions_with_clear_guidance() {
        let dev = sample_dev("android-old");
        let ok = validate_hello(ControlMessage::Hello {
            protocol_version: PROTOCOL_VERSION,
            device: dev.clone(),
        });
        assert!(ok.is_ok());

        let old_err = validate_hello(ControlMessage::Hello {
            protocol_version: PROTOCOL_VERSION - 1,
            device: dev.clone(),
        })
        .expect_err("older peer must be rejected");
        assert!(matches!(
            old_err,
            TransportError::VersionMismatch {
                local_version: PROTOCOL_VERSION,
                remote_version,
                ..
            } if remote_version == PROTOCOL_VERSION - 1
        ));
        let old_msg = old_err.to_string();
        assert!(old_msg.contains("android-old") && old_msg.contains("旧版本"));

        let new_err = validate_hello(ControlMessage::Hello {
            protocol_version: PROTOCOL_VERSION + 1,
            device: dev,
        })
        .expect_err("newer peer must be rejected");
        let new_msg = new_err.to_string();
        assert!(new_msg.contains("更新版本") && new_msg.contains("升级本机"));
    }

    #[tokio::test]
    async fn legacy_listener_never_falls_back_from_signed_admission() {
        let bind = |id| {
            QuicNode::bind(
                "127.0.0.1:0".parse().unwrap(),
                sample_dev(id),
                NodeIdentity::generate(id).unwrap(),
                TrustStore::allow_pairing_tofu(),
                QuicConfig::default(),
            )
            .unwrap()
        };
        let modern = bind("modern");
        let legacy = bind("legacy");
        let addr = legacy.local_addr().unwrap();
        for mode in [PersonalLink::Pair, PersonalLink::Resume] {
            let result = timeout(Duration::from_secs(3), modern.connect_personal(addr, mode)).await;
            assert!(result.unwrap().is_err());
        }
        // An explicitly chosen legacy connection still works.
        let session = modern.connect(addr).await.unwrap();
        assert!(session.personal_link().is_none());
    }

    #[tokio::test]
    async fn stop_accepting_keeps_established_session_alive_while_refusing_new_peers() {
        use std::net::{IpAddr, Ipv4Addr};
        use crate::identity::{NodeIdentity, TrustMode, TrustStore};

        let server_id = NodeIdentity::generate("server").expect("server id");
        let client1_id = NodeIdentity::generate("client1").expect("client1 id");
        let client2_id = NodeIdentity::generate("client2").expect("client2 id");

        let server = QuicNode::bind(
            SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
            sample_dev("server"),
            server_id,
            TrustStore::new(TrustMode::AllowPairingTofu),
            QuicConfig::default(),
        )
        .expect("bind server");
        let server_addr = server.local_addr().expect("server addr");

        let client1 = QuicNode::bind(
            SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
            sample_dev("client1"),
            client1_id,
            TrustStore::new(TrustMode::AllowPairingTofu),
            QuicConfig::default(),
        )
        .expect("bind client1");

        let (accepted_res, connected_res) =
            tokio::join!(server.accept(), client1.connect(server_addr));
        let server_sess = accepted_res
            .expect("accept ok")
            .expect("accepted session");
        let client_sess = connected_res.expect("client1 connected");

        // Switch server into hidden/paused mode: must NOT drop client1, MUST refuse client2.
        server.stop_accepting();

        client_sess
            .send_control(&ControlMessage::ReleaseAllInputs)
            .await
            .expect("existing session can still send");
        let msg = timeout(Duration::from_secs(2), server_sess.recv_control())
            .await
            .expect("recv before timeout")
            .expect("recv ok")
            .expect("control message");
        assert!(matches!(msg, ControlMessage::ReleaseAllInputs));

        let client2 = QuicNode::bind(
            SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
            sample_dev("client2"),
            client2_id,
            TrustStore::new(TrustMode::AllowPairingTofu),
            QuicConfig::default(),
        )
        .expect("bind client2");
        let dial_res = timeout(Duration::from_millis(600), client2.connect(server_addr)).await;
        assert!(
            matches!(dial_res, Err(_) | Ok(Err(_))),
            "new peer must not connect after stop_accepting()"
        );

        client_sess.close("done");
        server_sess.close("done");
        client1.close("done");
        client2.close("done");
        server.close("done");
    }

    #[tokio::test]
    async fn connect_with_circle_invite_delivers_offer_and_exchanges_reply() {
        use std::net::{IpAddr, Ipv4Addr};
        use unbezel_proto::{CircleInviteReply, CirclePreset};
        use crate::identity::{NodeIdentity, TrustMode, TrustStore};

        let server_id = NodeIdentity::generate("invitee").expect("invitee id");
        let client_id = NodeIdentity::generate("inviter").expect("inviter id");

        let server = QuicNode::bind(
            SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
            sample_dev("invitee"),
            server_id,
            TrustStore::new(TrustMode::AllowPairingTofu),
            QuicConfig::default(),
        )
        .expect("bind server");
        let server_addr = server.local_addr().expect("server addr");

        let client = QuicNode::bind(
            SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
            sample_dev("inviter"),
            client_id,
            TrustStore::new(TrustMode::AllowPairingTofu),
            QuicConfig::default(),
        )
        .expect("bind client");

        let offer = CircleInviteOffer {
            invite_id: 77,
            circle_id: "CR-HOME-7777".to_owned(),
            name: "我家".to_owned(),
            preset: CirclePreset::Home,
            inviter_owner: "小熊".to_owned(),
            expires_at_ms: None,
        };

        let (accepted_res, connected_res) = tokio::join!(
            server.accept(),
            client.connect_with_circle_invite(server_addr, offer.clone())
        );
        let server_sess = accepted_res.expect("accept ok").expect("accepted session");
        let client_sess = connected_res.expect("client connected");

        assert_eq!(server_sess.take_initial_circle_invite(), Some(offer));
        assert!(server_sess.take_initial_circle_invite().is_none());

        let reply = CircleInviteReply {
            invite_id: 77,
            circle_id: "CR-HOME-7777".to_owned(),
            accepted: true,
            as_shared_device: false,
        };
        server_sess
            .send_control(&ControlMessage::CircleInviteReply(reply.clone()))
            .await
            .expect("send reply");
        let got = timeout(Duration::from_secs(2), client_sess.recv_control())
            .await
            .expect("reply before timeout")
            .expect("recv ok")
            .expect("reply message");
        assert_eq!(got, ControlMessage::CircleInviteReply(reply));

        client_sess.close("done");
        server_sess.close("done");
        client.close("done");
        server.close("done");
    }

    #[tokio::test]
    async fn mutual_space_attestation_handshake_verifies_both_sides_atomically() {
        use crate::{
            identity::TrustMode,
            space::{SpaceIdentity, verify_space_attestation},
        };
        use unbezel_proto::DeviceMode;

        let server_id = NodeIdentity::generate("xiaoding").expect("server id");
        let client_id = NodeIdentity::generate("family-win").expect("client id");
        let space_a = SpaceIdentity::generate("小熊", DeviceMode::Personal).expect("space a");
        let space_b = SpaceIdentity::generate("家人", DeviceMode::Personal).expect("space b");
        let att_a = space_a
            .sign_device_attestation(&server_id.fingerprint().full_hex())
            .expect("sign server att");
        let att_b = space_b
            .sign_device_attestation(&client_id.fingerprint().full_hex())
            .expect("sign client att");

        let server = QuicNode::bind(
            SocketAddr::from(([127, 0, 0, 1], 0)),
            sample_dev("xiaoding"),
            server_id,
            TrustStore::new(TrustMode::AllowPairingTofu),
            QuicConfig::default(),
        )
        .expect("bind server");
        server.set_local_space_attestation(Some(att_a.clone()));
        let server_addr = server.local_addr().expect("server addr");

        let client = QuicNode::bind(
            SocketAddr::from(([127, 0, 0, 1], 0)),
            sample_dev("family-win"),
            client_id,
            TrustStore::new(TrustMode::AllowPairingTofu),
            QuicConfig::default(),
        )
        .expect("bind client");

        let (accepted_res, connected_res) = tokio::join!(
            server.accept(),
            client.connect_with_space_attestation(server_addr, att_b.clone())
        );
        let server_sess = accepted_res.expect("accept ok").expect("accepted session");
        let client_sess = connected_res.expect("client connected");

        let got_client_att = server_sess
            .take_initial_space_attestation()
            .expect("server got client attestation");
        let got_server_att = client_sess
            .take_initial_space_attestation()
            .expect("client got server attestation");
        assert_eq!(got_client_att, att_b);
        assert_eq!(got_server_att, att_a);
        verify_space_attestation(&got_client_att, &server_sess.remote_fingerprint().full_hex())
            .expect("verify client attestation against TLS cert");
        verify_space_attestation(&got_server_att, &client_sess.remote_fingerprint().full_hex())
            .expect("verify server attestation against TLS cert");

        client_sess.close("done");
        server_sess.close("done");
        client.close("done");
        server.close("done");
    }
}
