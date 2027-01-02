//! RFC 5389 STUN reflective address discovery and authenticated UDP hole-punching (`UBHP`)
//! for cross-WAN P2P Unbezel Stream Protocol (`USP`) direct connectivity.
//!
//! Security properties:
//! - Written in 100% safe Rust (`#![forbid(unsafe_code)]`).
//! - Hole-punch probes carry a 128-bit HKDF-SHA256 session token derived from the mTLS 1.3
//!   QUIC exporter secret (`unbezel-usp-v1-nat-punch`), verified in constant time so unsolicited
//!   WAN scanners can never hijack or poison a peer's pinhole.

use std::{
    fmt,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, UdpSocket},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use ring::hkdf;

use crate::{error::TransportError, recv_wait::recv_from, udp::bind_tuned_udp_socket};

/// RFC 5389 STUN fixed 20-byte header size.
pub const STUN_HEADER_LEN: usize = 20;
/// RFC 5389 STUN Binding Request message type.
pub const STUN_BINDING_REQUEST: u16 = 0x0001;
/// RFC 5389 STUN Binding Success Response message type.
pub const STUN_BINDING_SUCCESS: u16 = 0x0101;
/// RFC 5389 STUN magic cookie (`0x2112A442`).
pub const STUN_MAGIC_COOKIE: u32 = 0x2112_A442;
/// RFC 5389 STUN `MAPPED-ADDRESS` attribute type.
pub const STUN_ATTR_MAPPED_ADDRESS: u16 = 0x0001;
/// RFC 5389 STUN `XOR-MAPPED-ADDRESS` attribute type.
pub const STUN_ATTR_XOR_MAPPED_ADDRESS: u16 = 0x0020;

/// Authenticated Unbezel UDP hole-punch wire magic (`UBHP`).
pub const PUNCH_MAGIC: [u8; 4] = *b"UBHP";
/// Hole-punch probe opcode (initiating / probing a candidate peer address).
pub const PUNCH_OP_PROBE: u8 = 1;
/// Hole-punch acknowledgment opcode (proves bidirectional reachability).
pub const PUNCH_OP_ACK: u8 = 2;
/// Fixed wire length of a `UBHP` hole-punch packet (`4B magic + 1B op + 3B rsv + 16B token`).
pub const PUNCH_PACKET_LEN: usize = 24;

const PUNCH_HKDF_INFO: &[u8] = b"unbezel-usp-v1-nat-punch";

/// Derives a 128-bit hole-punch authentication token from the mTLS QUIC exporter secret and
/// USP session identifier using HKDF-SHA256.
pub fn derive_punch_token(exporter_secret: &[u8; 32], session_id: &[u8]) -> [u8; 16] {
    struct TokenLen;
    impl hkdf::KeyType for TokenLen {
        fn len(&self) -> usize {
            16
        }
    }

    let salt = hkdf::Salt::new(hkdf::HKDF_SHA256, session_id);
    let prk = salt.extract(exporter_secret);
    let info = [PUNCH_HKDF_INFO];
    let mut out = [0u8; 16];
    if let Ok(okm) = prk.expand(&info, TokenLen) {
        let _ = okm.fill(&mut out);
    }
    out
}

/// Encodes a minimal 20-byte RFC 5389 STUN Binding Request.
#[inline]
pub fn encode_stun_binding_request(tx_id: [u8; 12]) -> [u8; STUN_HEADER_LEN] {
    let mut buf = [0u8; STUN_HEADER_LEN];
    buf[0..2].copy_from_slice(&STUN_BINDING_REQUEST.to_be_bytes());
    buf[2..4].copy_from_slice(&0u16.to_be_bytes());
    buf[4..8].copy_from_slice(&STUN_MAGIC_COOKIE.to_be_bytes());
    buf[8..20].copy_from_slice(&tx_id);
    buf
}

/// Encodes an RFC 5389 STUN Binding Success Response carrying `XOR-MAPPED-ADDRESS`.
pub fn encode_stun_binding_response(tx_id: [u8; 12], mapped: SocketAddr) -> Vec<u8> {
    let cookie_bytes = STUN_MAGIC_COOKIE.to_be_bytes();
    let xport = mapped.port() ^ ((STUN_MAGIC_COOKIE >> 16) as u16);

    let (family, addr_bytes_len, mut attr_val) = match mapped.ip() {
        IpAddr::V4(v4) => {
            let octets = v4.octets();
            let mut xip = [0u8; 4];
            for i in 0..4 {
                xip[i] = octets[i] ^ cookie_bytes[i];
            }
            let mut val = Vec::with_capacity(8);
            val.push(0);
            val.push(0x01); // IPv4
            val.extend_from_slice(&xport.to_be_bytes());
            val.extend_from_slice(&xip);
            (0x01u8, 8u16, val)
        }
        IpAddr::V6(v6) => {
            let octets = v6.octets();
            let mut xip = [0u8; 16];
            for i in 0..4 {
                xip[i] = octets[i] ^ cookie_bytes[i];
            }
            for i in 0..12 {
                xip[4 + i] = octets[4 + i] ^ tx_id[i];
            }
            let mut val = Vec::with_capacity(20);
            val.push(0);
            val.push(0x02); // IPv6
            val.extend_from_slice(&xport.to_be_bytes());
            val.extend_from_slice(&xip);
            (0x02u8, 20u16, val)
        }
    };
    let _ = family;

    let msg_len = 4u16 + addr_bytes_len;
    let mut out = Vec::with_capacity(STUN_HEADER_LEN + usize::from(msg_len));
    out.extend_from_slice(&STUN_BINDING_SUCCESS.to_be_bytes());
    out.extend_from_slice(&msg_len.to_be_bytes());
    out.extend_from_slice(&cookie_bytes);
    out.extend_from_slice(&tx_id);
    out.extend_from_slice(&STUN_ATTR_XOR_MAPPED_ADDRESS.to_be_bytes());
    out.extend_from_slice(&addr_bytes_len.to_be_bytes());
    out.append(&mut attr_val);
    out
}

/// Decodes an RFC 5389 STUN Binding Success Response, preferring `XOR-MAPPED-ADDRESS` over
/// legacy `MAPPED-ADDRESS` and strictly validating the magic cookie and transaction ID.
pub fn decode_stun_binding_response(
    packet: &[u8],
    expected_tx_id: [u8; 12],
) -> Result<SocketAddr, TransportError> {
    if packet.len() < STUN_HEADER_LEN {
        return Err(TransportError::InvalidConfig(
            "STUN response shorter than 20 bytes".to_owned(),
        ));
    }
    let msg_type = u16::from_be_bytes([packet[0], packet[1]]);
    let msg_len = usize::from(u16::from_be_bytes([packet[2], packet[3]]));
    let cookie = u32::from_be_bytes([packet[4], packet[5], packet[6], packet[7]]);
    if msg_type != STUN_BINDING_SUCCESS || cookie != STUN_MAGIC_COOKIE {
        return Err(TransportError::InvalidConfig(
            "not a valid RFC 5389 STUN Binding Success response".to_owned(),
        ));
    }
    if packet[8..20] != expected_tx_id {
        return Err(TransportError::InvalidConfig(
            "STUN transaction ID mismatch".to_owned(),
        ));
    }
    let body_end = STUN_HEADER_LEN
        .checked_add(msg_len)
        .filter(|&end| end <= packet.len())
        .ok_or_else(|| {
            TransportError::InvalidConfig("STUN response body exceeds packet length".to_owned())
        })?;

    let mut xor_mapped = None;
    let mut legacy_mapped = None;
    let mut off = STUN_HEADER_LEN;
    while off + 4 <= body_end {
        let attr_type = u16::from_be_bytes([packet[off], packet[off + 1]]);
        let attr_len = usize::from(u16::from_be_bytes([packet[off + 2], packet[off + 3]]));
        let val_start = off + 4;
        let Some(val_end) = val_start.checked_add(attr_len) else {
            break;
        };
        if val_end > body_end {
            break;
        }
        let val = &packet[val_start..val_end];
        match attr_type {
            STUN_ATTR_XOR_MAPPED_ADDRESS => {
                xor_mapped = parse_stun_addr_attr(val, Some(expected_tx_id));
            }
            STUN_ATTR_MAPPED_ADDRESS => {
                legacy_mapped = parse_stun_addr_attr(val, None);
            }
            _ => {}
        }
        // RFC 5389 attributes are padded to 4-byte boundaries.
        let padded = (attr_len + 3) & !3;
        off = val_start.saturating_add(padded);
    }

    xor_mapped.or(legacy_mapped).ok_or_else(|| {
        TransportError::InvalidConfig(
            "STUN response missing XOR-MAPPED-ADDRESS / MAPPED-ADDRESS".to_owned(),
        )
    })
}

fn parse_stun_addr_attr(val: &[u8], xor_tx_id: Option<[u8; 12]>) -> Option<SocketAddr> {
    if val.len() < 4 {
        return None;
    }
    let family = val[1];
    let raw_port = u16::from_be_bytes([val[2], val[3]]);
    let port = if xor_tx_id.is_some() {
        raw_port ^ ((STUN_MAGIC_COOKIE >> 16) as u16)
    } else {
        raw_port
    };
    let cookie = STUN_MAGIC_COOKIE.to_be_bytes();
    match family {
        0x01 if val.len() >= 8 => {
            let mut ip = [val[4], val[5], val[6], val[7]];
            if xor_tx_id.is_some() {
                for i in 0..4 {
                    ip[i] ^= cookie[i];
                }
            }
            Some(SocketAddr::new(IpAddr::V4(Ipv4Addr::from(ip)), port))
        }
        0x02 if val.len() >= 20 => {
            let mut ip = [0u8; 16];
            ip.copy_from_slice(&val[4..20]);
            if let Some(tx_id) = xor_tx_id {
                for i in 0..4 {
                    ip[i] ^= cookie[i];
                }
                for i in 0..12 {
                    ip[4 + i] ^= tx_id[i];
                }
            }
            Some(SocketAddr::new(IpAddr::V6(Ipv6Addr::from(ip)), port))
        }
        _ => None,
    }
}

/// Discovers this socket's public reflexive `SocketAddr` via an RFC 5389 STUN Binding query.
///
/// The query runs directly on `socket` so the returned NAT mapping corresponds to the exact
/// local UDP port that will be used for hole-punching and USP media packets.
pub fn discover_reflexive_addr(
    socket: &UdpSocket,
    stun_server: SocketAddr,
    timeout: Duration,
) -> Result<SocketAddr, TransportError> {
    let tx_id = generate_tx_id();
    let req = encode_stun_binding_request(tx_id);

    let prev_timeout = socket.read_timeout().ok().flatten();
    let _ = socket.set_nonblocking(false);
    let _ = socket.set_read_timeout(Some(Duration::from_millis(50)));

    let deadline = Instant::now() + timeout.max(Duration::from_millis(50));
    let mut last_send = Instant::now()
        .checked_sub(Duration::from_secs(1))
        .unwrap_or_else(Instant::now);
    let mut rx_buf = [0u8; 256];
    let mut result = Err(TransportError::Timeout);

    while Instant::now() < deadline {
        if last_send.elapsed() >= Duration::from_millis(120) {
            if let Err(e) = socket.send_to(&req, stun_server) {
                result = Err(TransportError::Io(e));
                break;
            }
            last_send = Instant::now();
        }
        match recv_from(socket, &mut rx_buf) {
            Ok((n, src)) if src == stun_server => {
                if let Ok(mapped) = decode_stun_binding_response(&rx_buf[..n], tx_id) {
                    result = Ok(mapped);
                    break;
                }
            }
            Ok(_) => {}
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) => {}
            Err(e) => {
                result = Err(TransportError::Io(e));
                break;
            }
        }
    }

    let _ = socket.set_read_timeout(prev_timeout);
    result
}

/// Encodes a 24-byte authenticated `UBHP` UDP hole-punch packet.
#[inline]
pub fn encode_punch_packet(op: u8, token: [u8; 16]) -> [u8; PUNCH_PACKET_LEN] {
    let mut out = [0u8; PUNCH_PACKET_LEN];
    out[0..4].copy_from_slice(&PUNCH_MAGIC);
    out[4] = op;
    out[8..24].copy_from_slice(&token);
    out
}

/// Decodes and authenticates a 24-byte `UBHP` packet against `expected_token` in constant time.
#[inline]
pub fn decode_punch_packet(packet: &[u8], expected_token: [u8; 16]) -> Option<u8> {
    if packet.len() != PUNCH_PACKET_LEN || packet[0..4] != PUNCH_MAGIC {
        return None;
    }
    let op = packet[4];
    if op != PUNCH_OP_PROBE && op != PUNCH_OP_ACK {
        return None;
    }
    let mut diff = 0u8;
    for i in 0..16 {
        diff |= packet[8 + i] ^ expected_token[i];
    }
    (diff == 0).then_some(op)
}

/// Performs simultaneous authenticated UDP hole-punching against one or more candidate peer
/// addresses on `socket`, returning the first peer `SocketAddr` confirmed bidirectionally.
pub fn punch_udp_hole(
    socket: &UdpSocket,
    candidates: &[SocketAddr],
    punch_token: [u8; 16],
    timeout: Duration,
) -> Result<SocketAddr, TransportError> {
    if candidates.is_empty() {
        return Err(TransportError::InvalidConfig(
            "punch_udp_hole requires at least one candidate address".to_owned(),
        ));
    }

    let probe = encode_punch_packet(PUNCH_OP_PROBE, punch_token);
    let ack = encode_punch_packet(PUNCH_OP_ACK, punch_token);

    let prev_timeout = socket.read_timeout().ok().flatten();
    let _ = socket.set_nonblocking(false);
    let _ = socket.set_read_timeout(Some(Duration::from_millis(20)));

    let deadline = Instant::now() + timeout.max(Duration::from_millis(50));
    let mut last_blast = Instant::now()
        .checked_sub(Duration::from_secs(1))
        .unwrap_or_else(Instant::now);
    let mut rx_buf = [0u8; 128];
    let mut verified_peer: Option<SocketAddr> = None;
    let mut ack_received = false;

    while Instant::now() < deadline {
        if last_blast.elapsed() >= Duration::from_millis(25) {
            for &cand in candidates {
                let _ = socket.send_to(&probe, cand);
            }
            if let Some(peer) = verified_peer {
                let _ = socket.send_to(&ack, peer);
            }
            last_blast = Instant::now();
        }

        match recv_from(socket, &mut rx_buf) {
            Ok((n, src)) => {
                if let Some(op) = decode_punch_packet(&rx_buf[..n], punch_token) {
                    verified_peer = Some(src);
                    let _ = socket.send_to(&ack, src);
                    if op == PUNCH_OP_ACK {
                        ack_received = true;
                        // Send one extra Ack so the remote peer exits its punch loop promptly.
                        let _ = socket.send_to(&ack, src);
                        break;
                    }
                }
            }
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) => {}
            Err(e) => {
                let _ = socket.set_read_timeout(prev_timeout);
                return Err(TransportError::Io(e));
            }
        }
    }

    let _ = socket.set_read_timeout(prev_timeout);
    if ack_received && let Some(peer) = verified_peer {
        return Ok(peer);
    }
    Err(TransportError::Timeout)
}

/// Lightweight RFC 5389 UDP STUN Binding responder (for self-hosted relays & deterministic tests).
pub struct StunResponder {
    local_addr: SocketAddr,
    stop: Arc<AtomicBool>,
    requests_served: Arc<AtomicU64>,
    thread: Option<thread::JoinHandle<()>>,
}

impl fmt::Debug for StunResponder {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StunResponder")
            .field("local_addr", &self.local_addr)
            .field("requests_served", &self.requests_served())
            .finish_non_exhaustive()
    }
}

impl StunResponder {
    /// Binds a STUN Binding responder on `bind_addr` and spawns its background UDP loop.
    pub fn bind(bind_addr: SocketAddr) -> Result<Self, TransportError> {
        let (socket, _, _) = bind_tuned_udp_socket(bind_addr)?;
        let local_addr = socket.local_addr()?;
        socket.set_nonblocking(false)?;
        socket.set_read_timeout(Some(Duration::from_millis(50)))?;

        let stop = Arc::new(AtomicBool::new(false));
        let requests_served = Arc::new(AtomicU64::new(0));
        let stop_bg = Arc::clone(&stop);
        let served_bg = Arc::clone(&requests_served);

        let thread = thread::Builder::new()
            .name("unbezel-stun".to_owned())
            .spawn(move || {
                let mut buf = [0u8; 256];
                while !stop_bg.load(Ordering::Acquire) {
                    match recv_from(&socket, &mut buf) {
                        Ok((n, peer)) if n >= STUN_HEADER_LEN => {
                            let msg_type = u16::from_be_bytes([buf[0], buf[1]]);
                            let cookie = u32::from_be_bytes([buf[4], buf[5], buf[6], buf[7]]);
                            if msg_type == STUN_BINDING_REQUEST && cookie == STUN_MAGIC_COOKIE {
                                let mut tx_id = [0u8; 12];
                                tx_id.copy_from_slice(&buf[8..20]);
                                let resp = encode_stun_binding_response(tx_id, peer);
                                served_bg.fetch_add(1, Ordering::Release);
                                if socket.send_to(&resp, peer).is_err() {
                                    served_bg.fetch_sub(1, Ordering::Release);
                                }
                            }
                        }
                        Ok(_) => {}
                        Err(e)
                            if matches!(
                                e.kind(),
                                std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                            ) => {}
                        Err(_) => break,
                    }
                }
            })?;

        Ok(Self {
            local_addr,
            stop,
            requests_served,
            thread: Some(thread),
        })
    }

    /// Bound local address of this STUN responder.
    pub const fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    /// Total STUN Binding Responses successfully served.
    pub fn requests_served(&self) -> u64 {
        self.requests_served.load(Ordering::Acquire)
    }

    /// Gracefully stops the background responder thread.
    pub fn shutdown(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for StunResponder {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn generate_tx_id() -> [u8; 12] {
    static COUNTER: AtomicU64 = AtomicU64::new(1);
    let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0u128, |d| d.as_nanos());
    let mut tx_id = [0u8; 12];
    tx_id[0..8].copy_from_slice(&seq.to_le_bytes());
    tx_id[8..12].copy_from_slice(&(nanos as u32).to_le_bytes());
    tx_id
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stun_binding_v4_and_v6_xor_mapped_roundtrip() {
        let tx_id = [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12];
        let req = encode_stun_binding_request(tx_id);
        assert_eq!(req.len(), 20);
        assert_eq!(&req[4..8], &STUN_MAGIC_COOKIE.to_be_bytes());

        let v4: SocketAddr = "203.0.113.42:54321".parse().unwrap();
        let resp_v4 = encode_stun_binding_response(tx_id, v4);
        assert_eq!(decode_stun_binding_response(&resp_v4, tx_id).unwrap(), v4);

        let v6: SocketAddr = "[2001:db8::42:1]:48900".parse().unwrap();
        let resp_v6 = encode_stun_binding_response(tx_id, v6);
        assert_eq!(decode_stun_binding_response(&resp_v6, tx_id).unwrap(), v6);

        // Wrong transaction ID must be rejected.
        let mut wrong_tx = tx_id;
        wrong_tx[0] ^= 0xFF;
        assert!(decode_stun_binding_response(&resp_v4, wrong_tx).is_err());
    }

    #[test]
    fn stun_responder_and_authenticated_dual_nat_udp_hole_punch() {
        let mut stun = StunResponder::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0))).unwrap();
        let sock_a = UdpSocket::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0))).unwrap();
        let sock_b = UdpSocket::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0))).unwrap();

        let ref_a =
            discover_reflexive_addr(&sock_a, stun.local_addr(), Duration::from_secs(2)).unwrap();
        let ref_b =
            discover_reflexive_addr(&sock_b, stun.local_addr(), Duration::from_secs(2)).unwrap();
        assert_eq!(ref_a, sock_a.local_addr().unwrap());
        assert_eq!(ref_b, sock_b.local_addr().unwrap());
        assert_eq!(stun.requests_served(), 2);

        // Inject a rogue unauthenticated UDP packet into sock_a before punching — must be ignored!
        let rogue = UdpSocket::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0))).unwrap();
        let bad_token = derive_punch_token(&[0xEEu8; 32], b"wrong-session");
        let _ = rogue.send_to(&encode_punch_packet(PUNCH_OP_PROBE, bad_token), ref_a);

        let token = derive_punch_token(&[0x42u8; 32], b"usp-wan-punch-session-1");
        let t_a =
            thread::spawn(move || punch_udp_hole(&sock_a, &[ref_b], token, Duration::from_secs(2)));
        let t_b =
            thread::spawn(move || punch_udp_hole(&sock_b, &[ref_a], token, Duration::from_secs(2)));

        assert_eq!(t_a.join().unwrap().unwrap(), ref_b);
        assert_eq!(t_b.join().unwrap().unwrap(), ref_a);
        stun.shutdown();
    }
}
