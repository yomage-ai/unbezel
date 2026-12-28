//! Cross-WAN authenticated simultaneous UDP hole-punching (`UBHP`) and direct P2P mTLS 1.3
//! QUIC session establishment (`ConnectionPath::DirectWan`).
//!
//! Security properties:
//! - 100% safe Rust (`#![forbid(unsafe_code)]`).
//! - Uses the user's configured relay node's existing UDP socket for RFC 5389 STUN reflexive
//!   address discovery (zero third-party servers, zero extra firewall ports).
//! - Hole-punch probes authenticate with a fresh 128-bit secret token exchanged strictly inside
//!   an already-authenticated mTLS 1.3 `PersonalLink` session and verified in constant time.
//! - After hole-punching succeeds, the exact same NAT-mapped `UdpSocket` is handed directly to
//!   Quinn for a full pinned-certificate mTLS 1.3 `PersonalLink::Resume` QUIC handshake.

use std::{
    future::Future,
    io::{self, IoSliceMut},
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, UdpSocket},
    pin::Pin,
    sync::Arc,
    task::{Context, Poll, ready},
    time::{Duration, Instant},
};

use quinn::{
    AsyncUdpSocket, Endpoint, EndpointConfig, MtuDiscoveryConfig, TransportConfig, UdpPoller,
    udp::{RecvMeta, Transmit, UdpSocketState},
};
use ring::rand::{SecureRandom, SystemRandom};
use tokio::{
    io::Interest,
    net::UdpSocket as TokioUdpSocket,
    time::{Instant as TokioInstant, timeout},
};
use unbezel_relay_proto::{
    MTU, ct_eq_16, decode_stun_binding_response, encode_stun_binding_request,
};

use super::{
    ConnectionPath, InitialHandshakePayload, PeerFingerprint, PeerSession, PersonalLink, QuicNode,
    TransportError, TrustStore, UDP_SOCKET_BUFFER_TARGETS, build_interactive_client_config,
    build_server_config,
};

/// Authenticated Unbezel UDP hole-punch wire magic (`UBHP`).
pub const PUNCH_MAGIC: [u8; 4] = *b"UBHP";
/// Hole-punch probe opcode (initiating / probing a candidate peer address).
pub const PUNCH_OP_PROBE: u8 = 1;
/// Hole-punch acknowledgment opcode (proves bidirectional reachability).
pub const PUNCH_OP_ACK: u8 = 2;
/// Fixed wire length of a `UBHP` hole-punch packet (`4B magic + 1B op + 3B rsv + 16B token`).
pub const PUNCH_PACKET_LEN: usize = 24;
/// Maximum candidate addresses accepted/probed per P2P attempt (anti-amplification bound).
pub const MAX_P2P_CANDIDATES: usize = 6;
/// Maximum QUIC datagrams Quinn may pack into a single `Transmit` for `PunchedUdpSocket`.
const MAX_PUNCHED_TRANSMIT_SEGMENTS: usize = 16;
const STUN_RETRY_INTERVAL: Duration = Duration::from_millis(150);
const PUNCH_BLAST_INTERVAL: Duration = Duration::from_millis(25);

/// Result of RFC 5389 STUN reflexive discovery and local candidate gathering on a bound UDP socket.
#[derive(Debug, Clone)]
pub struct WanP2pCandidates {
    /// Public NAT-mapped reflexive address reported by the STUN responder.
    pub reflexive: SocketAddr,
    /// Ranked unique candidate addresses (reflexive first, followed by same-family local shortcuts).
    pub candidates: Vec<SocketAddr>,
    /// Round-trip time of the STUN Binding query.
    pub stun_rtt: Duration,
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

/// Binds an ephemeral local UDP socket matching the address family of `stun_server`.
pub fn bind_p2p_udp_socket(stun_server: SocketAddr) -> io::Result<UdpSocket> {
    let bind_addr = match stun_server {
        SocketAddr::V4(_) => SocketAddr::from((Ipv4Addr::UNSPECIFIED, 0)),
        SocketAddr::V6(_) => SocketAddr::from((Ipv6Addr::UNSPECIFIED, 0)),
    };
    UdpSocket::bind(bind_addr)
}

fn is_valid_candidate(addr: SocketAddr, is_v4: bool) -> bool {
    if addr.port() == 0 {
        return false;
    }
    match addr.ip() {
        IpAddr::V4(ip) => {
            is_v4 && !ip.is_unspecified() && !ip.is_multicast() && !ip.is_broadcast()
        }
        IpAddr::V6(ip) => !is_v4 && !ip.is_unspecified() && !ip.is_multicast(),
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
/// and appends ranked same-family local interface shortcuts (for NAT hairpinning / shared CGNAT).
///
/// The caller retains ownership of `socket` so hole-punching and QUIC reuse the exact NAT mapping.
pub async fn discover_wan_udp_candidates(
    socket: &UdpSocket,
    stun_server: SocketAddr,
    overall_timeout: Duration,
) -> Result<WanP2pCandidates, TransportError> {
    let local_port = socket.local_addr()?.port();
    let cloned = socket.try_clone()?;
    cloned.set_nonblocking(true)?;
    let sock = TokioUdpSocket::from_std(cloned)?;

    let mut tx_id = [0u8; 12];
    SystemRandom::new()
        .fill(&mut tx_id)
        .map_err(|_| TransportError::Handshake("system entropy unavailable".into()))?;
    let req = encode_stun_binding_request(tx_id);

    let started = Instant::now();
    let deadline = TokioInstant::now() + overall_timeout.max(Duration::from_millis(100));
    let mut rx_buf = [0u8; 256];

    let reflexive = loop {
        let now = TokioInstant::now();
        if now >= deadline {
            return Err(TransportError::Handshake(
                "STUN reflexive discovery timed out".into(),
            ));
        }
        let _ = sock.send_to(&req, stun_server).await;

        let wait_until = (now + STUN_RETRY_INTERVAL).min(deadline);
        let mut found = None;
        while TokioInstant::now() < wait_until {
            let rem = wait_until.saturating_duration_since(TokioInstant::now());
            match timeout(rem, sock.recv_from(&mut rx_buf)).await {
                Ok(Ok((n, src))) if src == stun_server => {
                    if let Some(mapped) = decode_stun_binding_response(&rx_buf[..n], tx_id) {
                        found = Some(mapped);
                        break;
                    }
                }
                Ok(Ok(_)) => {}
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
        if let Some(addr) = found {
            break addr;
        }
    };
    let stun_rtt = started.elapsed();

    let is_v4 = stun_server.is_ipv4();
    let mut raw_candidates = Vec::with_capacity(MAX_P2P_CANDIDATES);
    raw_candidates.push(reflexive);

    // Append local interface candidates on the same bound port for hairpin / shared-NAT shortcuts
    // (skip when reflexive is loopback in local tests to avoid probing unrelated LAN interfaces).
    if !reflexive.ip().is_loopback() && local_port != 0 {
        if is_v4 {
            for ip in crate::discovery::detect_all_candidate_ipv4s()
                .into_iter()
                .take(4)
            {
                raw_candidates.push(SocketAddr::new(IpAddr::V4(ip), local_port));
            }
        } else if let Ok(ifaces) = if_addrs::get_if_addrs() {
            for iface in ifaces {
                if let IpAddr::V6(v6) = iface.ip()
                    && !v6.is_loopback()
                    && !v6.is_unspecified()
                    && !v6.is_multicast()
                    && !v6.is_unicast_link_local()
                {
                    raw_candidates.push(SocketAddr::new(IpAddr::V6(v6), local_port));
                    if raw_candidates.len() >= MAX_P2P_CANDIDATES {
                        break;
                    }
                }
            }
        }
    }

    let candidates = sanitize_p2p_candidates(&raw_candidates, is_v4);
    Ok(WanP2pCandidates {
        reflexive,
        candidates,
        stun_rtt,
    })
}

/// Performs asynchronous simultaneous authenticated `UBHP` UDP hole-punching on `socket` against
/// `candidates`, returning the first peer `SocketAddr` confirmed bidirectionally.
///
/// Learns the actual verified source address (`src`) even when one side's NAT rewrote its port
/// (allowing Cone <-> Symmetric NAT traversal to succeed automatically).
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
    cloned.set_nonblocking(true)?;
    let sock = TokioUdpSocket::from_std(cloned)?;

    let probe = encode_p2p_punch_packet(PUNCH_OP_PROBE, punch_token);
    let ack = encode_p2p_punch_packet(PUNCH_OP_ACK, punch_token);

    let deadline = TokioInstant::now() + overall_timeout.max(Duration::from_millis(100));
    let mut rx_buf = [0u8; 128];
    let mut verified_peer: Option<SocketAddr> = None;

    while TokioInstant::now() < deadline {
        for &cand in &sanitized {
            let _ = sock.send_to(&probe, cand).await;
        }
        if let Some(peer) = verified_peer {
            let _ = sock.send_to(&ack, peer).await;
        }

        let wait_until = (TokioInstant::now() + PUNCH_BLAST_INTERVAL).min(deadline);
        while TokioInstant::now() < wait_until {
            let rem = wait_until.saturating_duration_since(TokioInstant::now());
            match timeout(rem, sock.recv_from(&mut rx_buf)).await {
                Ok(Ok((n, src))) => {
                    if let Some(op) = decode_p2p_punch_packet(&rx_buf[..n], punch_token) {
                        verified_peer = Some(src);
                        let _ = sock.send_to(&ack, src).await;
                        if op == PUNCH_OP_ACK {
                            // Send redundant ACKs so the remote peer exits its punch loop promptly.
                            let _ = sock.send_to(&ack, src).await;
                            let _ = sock.send_to(&ack, src).await;
                            return Ok(src);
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
                Ok(Err(e)) => return Err(TransportError::Io(e)),
                Err(_) => break,
            }
        }
    }

    Err(TransportError::Handshake(
        "P2P UDP hole-punching timed out (NAT may be symmetric)".into(),
    ))
}

/// Connected direct UDP socket adapter for Quinn that preserves the hole-punched NAT pinhole
/// and cleanly absorbs/acknowledges any trailing `UBHP` punch packets during QUIC startup.
#[derive(Debug)]
struct PunchedUdpSocket {
    io: TokioUdpSocket,
    udp: UdpSocketState,
    peer: SocketAddr,
    punch_token: [u8; 16],
    ack_packet: [u8; PUNCH_PACKET_LEN],
}

impl PunchedUdpSocket {
    fn new(socket: UdpSocket, peer: SocketAddr, punch_token: [u8; 16]) -> io::Result<Self> {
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
        Ok(Self {
            io: TokioUdpSocket::from_std(socket)?,
            udp,
            peer,
            punch_token,
            ack_packet: encode_p2p_punch_packet(PUNCH_OP_ACK, punch_token),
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
                        if stride == len
                            && len == PUNCH_PACKET_LEN
                            && len <= bufs[i].len()
                            && let Some(op) =
                                decode_p2p_punch_packet(&bufs[i][..len], self.punch_token)
                        {
                            if op == PUNCH_OP_PROBE {
                                // Help the peer exit its punch loop immediately if our final ACK was lost.
                                let _ = self.io.try_send(&self.ack_packet);
                            }
                            continue;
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
    /// Establishes a pinned 1-RTT `PersonalLink::Resume` mTLS 1.3 QUIC session directly over an
    /// already hole-punched UDP socket (`ConnectionPath::DirectWan`).
    ///
    /// Deterministic client/server role (`self.fingerprint() < expected`) ensures simultaneous
    /// P2P upgrades never collide.
    pub async fn resume_via_punched_udp(
        &self,
        socket: UdpSocket,
        peer_addr: SocketAddr,
        punch_token: [u8; 16],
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
        tokio::time::timeout(
            handshake_timeout,
            self.handshake_punched_udp(socket, peer_addr, punch_token, expected),
        )
        .await
        .map_err(|_| TransportError::Handshake("P2P QUIC handshake timed out".into()))?
    }

    async fn handshake_punched_udp(
        &self,
        socket: UdpSocket,
        peer_addr: SocketAddr,
        punch_token: [u8; 16],
        expected: PeerFingerprint,
    ) -> Result<PeerSession, TransportError> {
        let outbound = self.fingerprint().0 < expected.0;
        let pins = TrustStore::pinned_only();
        pins.trust_code(&expected.full_hex());
        let mut cfg = self.inner.config.clone();
        cfg.accept_table_links = false;

        let mut transport = TransportConfig::default();
        let mut mtu_disc = MtuDiscoveryConfig::default();
        mtu_disc.upper_bound(1452);
        transport
            .initial_mtu(MTU as u16)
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
        ec.max_udp_payload_size(1452)
            .map_err(|e| TransportError::Tls(e.to_string()))?;

        let punched = PunchedUdpSocket::new(socket, peer_addr, punch_token)?;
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

        if session.remote_fingerprint() != expected || !self.inner.trust.is_pinned(expected) {
            session.close("P2P peer identity changed");
            return Err(TransportError::Handshake(
                "P2P peer identity changed".into(),
            ));
        }
        session.connection_path = ConnectionPath::DirectWan;
        Ok(session)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{NodeIdentity, QuicConfig, TrustStore};
    use unbezel_proto::{DeviceCapabilities, DeviceId, DeviceInfo, DeviceRole, DisplaySpec, Platform};
    use unbezel_relay_proto::{STUN_MAX_RESPONSE_LEN, encode_stun_binding_response_into, parse_stun_binding_request};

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

    #[tokio::test]
    async fn stun_discovery_simultaneous_punch_and_direct_wan_quic_handshake_succeed() {
        // Minimal loopback RFC 5389 STUN responder (mirrors unbezel-relay worker behavior).
        let stun_sock = TokioUdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let stun_addr = stun_sock.local_addr().unwrap();
        let stun_task = tokio::spawn(async move {
            let mut rx = [0u8; 64];
            let mut resp = [0u8; STUN_MAX_RESPONSE_LEN];
            for _ in 0..8 {
                if let Ok(Ok((n, src))) =
                    timeout(Duration::from_secs(3), stun_sock.recv_from(&mut rx)).await
                    && let Some(tx_id) = parse_stun_binding_request(&rx[..n])
                {
                    let len = encode_stun_binding_response_into(tx_id, src, &mut resp);
                    let _ = stun_sock.send_to(&resp[..len], src).await;
                }
            }
        });

        let id_a = NodeIdentity::generate("p2p-a").unwrap();
        let id_b = NodeIdentity::generate("p2p-b").unwrap();
        let fp_a = id_a.fingerprint();
        let fp_b = id_b.fingerprint();

        let trust_a = TrustStore::pinned_only();
        trust_a.trust_code(&fp_b.full_hex());
        let trust_b = TrustStore::pinned_only();
        trust_b.trust_code(&fp_a.full_hex());

        let cfg = QuicConfig {
            accept_personal_links: true,
            ..QuicConfig::default()
        };
        let node_a = QuicNode::bind(
            SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
            test_device("p2p-a"),
            id_a,
            trust_a,
            cfg.clone(),
        )
        .unwrap();
        let node_b = QuicNode::bind(
            SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
            test_device("p2p-b"),
            id_b,
            trust_b,
            cfg,
        )
        .unwrap();

        let sock_a = bind_p2p_udp_socket(stun_addr).unwrap();
        let sock_b = bind_p2p_udp_socket(stun_addr).unwrap();

        let cand_a = discover_wan_udp_candidates(&sock_a, stun_addr, Duration::from_secs(2))
            .await
            .unwrap();
        let cand_b = discover_wan_udp_candidates(&sock_b, stun_addr, Duration::from_secs(2))
            .await
            .unwrap();
        assert_eq!(cand_a.reflexive.port(), sock_a.local_addr().unwrap().port());
        assert_eq!(cand_b.reflexive.port(), sock_b.local_addr().unwrap().port());
        assert_eq!(cand_a.reflexive.ip(), IpAddr::V4(Ipv4Addr::LOCALHOST));
        assert_eq!(cand_b.reflexive.ip(), IpAddr::V4(Ipv4Addr::LOCALHOST));

        let token = generate_p2p_punch_token().unwrap();
        // Inject a bogus packet with wrong token to verify constant-time token filtering.
        let rogue = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let bad_pkt = encode_p2p_punch_packet(PUNCH_OP_ACK, [0xFF; 16]);
        let _ = rogue.send_to(&bad_pkt, cand_a.reflexive);

        let (peer_a_res, peer_b_res) = tokio::join!(
            punch_udp_hole_async(&sock_a, &cand_b.candidates, token, Duration::from_secs(2)),
            punch_udp_hole_async(&sock_b, &cand_a.candidates, token, Duration::from_secs(2)),
        );
        let peer_for_a = peer_a_res.unwrap();
        let peer_for_b = peer_b_res.unwrap();
        assert_eq!(peer_for_a, cand_b.reflexive);
        assert_eq!(peer_for_b, cand_a.reflexive);

        // Transition exact punched sockets into pinned mTLS 1.3 QUIC DirectWan sessions.
        let (sess_a_res, sess_b_res) = tokio::join!(
            node_a.resume_via_punched_udp(sock_a, peer_for_a, token, fp_b, Duration::from_secs(5)),
            node_b.resume_via_punched_udp(sock_b, peer_for_b, token, fp_a, Duration::from_secs(5)),
        );
        let sess_a = sess_a_res.unwrap();
        let sess_b = sess_b_res.unwrap();
        assert_eq!(sess_a.connection_path(), ConnectionPath::DirectWan);
        assert_eq!(sess_b.connection_path(), ConnectionPath::DirectWan);
        assert!(!sess_a.via_relay());
        assert!(sess_a.connection_path().is_p2p_wan());
        assert!(sess_a.connection_path().is_wan());
        assert_eq!(sess_a.remote_fingerprint(), fp_b);
        assert_eq!(sess_b.remote_fingerprint(), fp_a);

        // Verify bidirectional RFC 9221 unreliable datagrams flow directly over the punched socket.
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
}
