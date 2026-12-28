//! Authenticated uplink for an already provisioned UDP circuit. The inner packet
//! is an opaque, independently protected device datagram (QUIC in this prototype).
#![forbid(unsafe_code)]

use ring::hmac;
use std::{
    fmt,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
};

/// Fixed inner MTU for the prototype. Never truncate a larger datagram.
pub const MTU: usize = 1200;
/// Wire header length: 4B magic (`UBR3`) + 4B generation + 8B circuit id + 8B sequence.
pub const HEADER: usize = 24;
/// Truncated HMAC-SHA256-128 authentication tag length (RFC 4868 / 128-bit security).
pub const TAG: usize = 16;
/// Total per-packet wire overhead (`HEADER + TAG`).
pub const OVERHEAD: usize = HEADER + TAG;
pub const MAX_PACKET: usize = OVERHEAD + MTU;
const MAGIC: [u8; 4] = *b"UBR3";

/// Authenticated control frame magic (`UBRC`) for return-routability path validation and keepalive.
pub const CONTROL_MAGIC: [u8; 4] = *b"UBRC";
/// Unauthenticated prefix length of a control frame (`4B magic + 1B op + 1B side + 2B flags + 4B gen + 8B id + 8B seq + 16B token`).
pub const CONTROL_HEADER: usize = 44;
/// Fixed wire length of every control frame (`44B + 16B HMAC-SHA256-128 = 60B`, strict 1:1 anti-amplification).
pub const CONTROL_PACKET: usize = CONTROL_HEADER + TAG;
/// Flag set on `BindChallenge` / `BindAck` when the paired peer direction has already validated its address.
pub const CONTROL_FLAG_PEER_BOUND: u16 = 1 << 0;

/// RFC 5389 STUN fixed 20-byte header size.
pub const STUN_HEADER_LEN: usize = 20;
/// RFC 5389 STUN Binding Request message type (`0x0001`).
pub const STUN_BINDING_REQUEST: u16 = 0x0001;
/// RFC 5389 STUN Binding Success Response message type (`0x0101`).
pub const STUN_BINDING_SUCCESS: u16 = 0x0101;
/// RFC 5389 STUN magic cookie (`0x2112A442`).
pub const STUN_MAGIC_COOKIE: u32 = 0x2112_A442;
/// RFC 5389 STUN `MAPPED-ADDRESS` attribute type.
pub const STUN_ATTR_MAPPED_ADDRESS: u16 = 0x0001;
/// RFC 5389 STUN `XOR-MAPPED-ADDRESS` attribute type.
pub const STUN_ATTR_XOR_MAPPED_ADDRESS: u16 = 0x0020;
/// Maximum byte length of a minimal STUN Binding Success Response (`20B header + 4B attr + 20B IPv6 = 44B`).
pub const STUN_MAX_RESPONSE_LEN: usize = 44;

const _: () = assert!(TAG == 16);
const _: () = assert!(CONTROL_PACKET == 60);
const _: () = assert!(STUN_HEADER_LEN == 20);
const _: () = assert!(STUN_MAX_RESPONSE_LEN == 44);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Circuit {
    pub id: u64,
    pub generation: u32,
}

/// Precomputed direction authentication key (HMAC-SHA256, 100% nonce-free).
pub struct Key {
    inner: hmac::Key,
}

impl fmt::Debug for Key {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Key").finish_non_exhaustive()
    }
}

impl Key {
    #[inline]
    pub fn new(secret: &[u8; 32]) -> Self {
        Self {
            inner: hmac::Key::new(hmac::HMAC_SHA256, secret),
        }
    }

    /// Computes a 16-byte truncated HMAC-SHA256-128 tag over `data`.
    #[inline]
    pub fn sign_tag(&self, data: &[u8]) -> [u8; TAG] {
        let full = hmac::sign(&self.inner, data);
        let mut out = [0u8; TAG];
        out.copy_from_slice(&full.as_ref()[..TAG]);
        out
    }

    /// Computes a 16-byte truncated HMAC-SHA256-128 tag over multiple slices without copying.
    #[inline]
    pub fn sign_tag_parts(&self, parts: &[&[u8]]) -> [u8; TAG] {
        let mut ctx = hmac::Context::with_key(&self.inner);
        for part in parts {
            ctx.update(part);
        }
        let full = ctx.sign();
        let mut out = [0u8; TAG];
        out.copy_from_slice(&full.as_ref()[..TAG]);
        out
    }
}

/// A distinct, fresh secret is provisioned for each direction and generation.
/// Never send the secret on the UDP path.
pub struct Ticket {
    circuit: Circuit,
    key: Key,
}

impl fmt::Debug for Ticket {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Ticket")
            .field("circuit", &self.circuit)
            .finish_non_exhaustive()
    }
}

impl Ticket {
    pub fn new(circuit: Circuit, secret: &[u8; 32]) -> Self {
        Self {
            circuit,
            key: Key::new(secret),
        }
    }

    #[inline]
    pub fn circuit(&self) -> Circuit {
        self.circuit
    }

    #[inline]
    fn write_header(&self, seq: u64, dst: &mut [u8; HEADER]) {
        dst[0..4].copy_from_slice(&MAGIC);
        dst[4..8].copy_from_slice(&self.circuit.generation.to_be_bytes());
        dst[8..16].copy_from_slice(&self.circuit.id.to_be_bytes());
        dst[16..HEADER].copy_from_slice(&seq.to_be_bytes());
    }

    #[inline]
    pub fn encode<'a>(
        &self,
        seq: u64,
        payload: &[u8],
        buf: &'a mut [u8; MAX_PACKET],
    ) -> Option<&'a [u8]> {
        self.encode_into(seq, payload, buf.as_mut_slice())
    }

    /// Encodes a packet into any caller-provided slice of at least `payload.len() + OVERHEAD` bytes.
    #[inline]
    pub fn encode_into<'a>(
        &self,
        seq: u64,
        payload: &[u8],
        buf: &'a mut [u8],
    ) -> Option<&'a [u8]> {
        let payload_len = payload.len();
        if payload_len == 0 || payload_len > MTU {
            return None;
        }
        let end = HEADER + payload_len;
        let total = end + TAG;
        if buf.len() < total {
            return None;
        }
        let header: &mut [u8; HEADER] = (&mut buf[..HEADER]).try_into().ok()?;
        self.write_header(seq, header);
        buf[HEADER..end].copy_from_slice(payload);
        let tag = hmac::sign(&self.key.inner, &buf[..end]);
        buf[end..total].copy_from_slice(&tag.as_ref()[..TAG]);
        Some(&buf[..total])
    }

    /// Computes header and authentication tag without copying `payload`
    /// (for scatter-gather / vectored UDP transmission).
    #[inline]
    pub fn encode_into_parts(&self, seq: u64, payload: &[u8]) -> Option<([u8; HEADER], [u8; TAG])> {
        if payload.is_empty() || payload.len() > MTU {
            return None;
        }
        let mut header = [0u8; HEADER];
        self.write_header(seq, &mut header);
        let mut ctx = hmac::Context::with_key(&self.key.inner);
        ctx.update(&header);
        ctx.update(payload);
        let full = ctx.sign();
        let tag: [u8; TAG] = full.as_ref()[..TAG].try_into().ok()?;
        Some((header, tag))
    }
}

/// Constant-time equality check over a fixed 16-byte authentication tag,
/// delegating directly to `ring`/`BoringSSL` `CRYPTO_memcmp`.
#[inline]
#[allow(deprecated)]
pub fn ct_eq_16(a: &[u8; TAG], b: &[u8; TAG]) -> bool {
    ring::constant_time::verify_slices_are_equal(a, b).is_ok()
}

#[inline]
fn ct_eq_tag(a: &[u8; TAG], b: &[u8; TAG]) -> bool {
    ct_eq_16(a, b)
}

/// Control frame opcodes for 1-RTT return-routability address binding and NAT keepalive.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum ControlOp {
    /// Client -> Relay: request a stateless return-routability challenge for its current NAT address.
    BindRequest = 1,
    /// Relay -> Client: stateless 16-byte challenge bound to observed source address and time bucket.
    BindChallenge = 2,
    /// Client -> Relay: echo challenge token to prove return-routability and bind source address.
    BindConfirm = 3,
    /// Relay -> Client: acknowledge address binding (`CONTROL_FLAG_PEER_BOUND` reports peer state).
    BindAck = 4,
    /// Client -> Relay: authenticated NAT pinhole keepalive (no forwarding to peer).
    Keepalive = 5,
}

impl ControlOp {
    #[inline]
    pub const fn from_u8(v: u8) -> Option<Self> {
        match v {
            1 => Some(Self::BindRequest),
            2 => Some(Self::BindChallenge),
            3 => Some(Self::BindConfirm),
            4 => Some(Self::BindAck),
            5 => Some(Self::Keepalive),
            _ => None,
        }
    }
}

/// Decoded and authenticated `UBRC` control frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ControlFrame {
    pub op: ControlOp,
    pub side: u8,
    pub flags: u16,
    pub circuit: Circuit,
    pub seq: u64,
    pub token: [u8; TAG],
}

impl ControlFrame {
    /// Encodes and authenticates a 60-byte `UBRC` control frame with `key`.
    #[inline]
    pub fn encode_with_key<'a>(
        self,
        key: &Key,
        buf: &'a mut [u8; CONTROL_PACKET],
    ) -> Option<&'a [u8]> {
        if self.side > 1 {
            return None;
        }
        buf[0..4].copy_from_slice(&CONTROL_MAGIC);
        buf[4] = self.op as u8;
        buf[5] = self.side;
        buf[6..8].copy_from_slice(&self.flags.to_be_bytes());
        buf[8..12].copy_from_slice(&self.circuit.generation.to_be_bytes());
        buf[12..20].copy_from_slice(&self.circuit.id.to_be_bytes());
        buf[20..28].copy_from_slice(&self.seq.to_be_bytes());
        buf[28..CONTROL_HEADER].copy_from_slice(&self.token);
        let tag = key.sign_tag(&buf[..CONTROL_HEADER]);
        buf[CONTROL_HEADER..CONTROL_PACKET].copy_from_slice(&tag);
        Some(buf.as_slice())
    }

    /// Encodes and authenticates a 60-byte `UBRC` control frame using a client `Ticket`.
    #[inline]
    pub fn encode<'a>(
        self,
        ticket: &Ticket,
        buf: &'a mut [u8; CONTROL_PACKET],
    ) -> Option<&'a [u8]> {
        if self.circuit != ticket.circuit {
            return None;
        }
        self.encode_with_key(&ticket.key, buf)
    }

    /// Returns `true` when `CONTROL_FLAG_PEER_BOUND` is set.
    #[inline]
    pub const fn peer_bound(self) -> bool {
        (self.flags & CONTROL_FLAG_PEER_BOUND) != 0
    }
}

/// Borrowed view over an unverified 60-byte `UBRC` control packet.
/// Only `circuit()` and `side()` may be used to locate the key before authentication.
#[derive(Debug, Clone, Copy)]
pub struct ControlPacket<'a> {
    bytes: &'a [u8; CONTROL_PACKET],
    op: ControlOp,
    side: u8,
    circuit: Circuit,
}

impl<'a> ControlPacket<'a> {
    /// Fast check whether `bytes` has the exact length and `UBRC` magic of a control frame.
    #[inline]
    pub fn is_control(bytes: &[u8]) -> bool {
        bytes.len() == CONTROL_PACKET && bytes[0..4] == CONTROL_MAGIC
    }

    #[inline]
    pub fn parse(bytes: &'a [u8]) -> Option<Self> {
        let bytes: &'a [u8; CONTROL_PACKET] = bytes.try_into().ok()?;
        if bytes[0..4] != CONTROL_MAGIC {
            return None;
        }
        let op = ControlOp::from_u8(bytes[4])?;
        let side = bytes[5];
        if side > 1 {
            return None;
        }
        let generation = u32::from_be_bytes([bytes[8], bytes[9], bytes[10], bytes[11]]);
        let id = u64::from_be_bytes([
            bytes[12], bytes[13], bytes[14], bytes[15], bytes[16], bytes[17], bytes[18], bytes[19],
        ]);
        Some(Self {
            bytes,
            op,
            side,
            circuit: Circuit { id, generation },
        })
    }

    #[inline]
    pub const fn op(&self) -> ControlOp {
        self.op
    }

    #[inline]
    pub const fn side(&self) -> u8 {
        self.side
    }

    #[inline]
    pub const fn circuit(&self) -> Circuit {
        self.circuit
    }

    /// Authenticates the full control header in constant time against `expected`, `expected_side`, and `key`.
    #[inline]
    pub fn verify_with_key(
        self,
        expected: Circuit,
        expected_side: u8,
        key: &Key,
    ) -> Option<ControlFrame> {
        if expected != self.circuit || expected_side != self.side {
            return None;
        }
        let wire_tag: &[u8; TAG] = self.bytes[CONTROL_HEADER..CONTROL_PACKET].try_into().ok()?;
        let expected_tag = key.sign_tag(&self.bytes[..CONTROL_HEADER]);
        if !ct_eq_tag(&expected_tag, wire_tag) {
            return None;
        }
        let flags = u16::from_be_bytes([self.bytes[6], self.bytes[7]]);
        let seq = u64::from_be_bytes([
            self.bytes[20],
            self.bytes[21],
            self.bytes[22],
            self.bytes[23],
            self.bytes[24],
            self.bytes[25],
            self.bytes[26],
            self.bytes[27],
        ]);
        let mut token = [0u8; TAG];
        token.copy_from_slice(&self.bytes[28..CONTROL_HEADER]);
        Some(ControlFrame {
            op: self.op,
            side: self.side,
            flags,
            circuit: self.circuit,
            seq,
            token,
        })
    }

    #[inline]
    pub fn verify(self, ticket: &Ticket, expected_side: u8) -> Option<ControlFrame> {
        self.verify_with_key(ticket.circuit, expected_side, &ticket.key)
    }
}

/// Borrowed view. Only the circuit selector may be used before authentication.
pub struct Packet<'a> {
    bytes: &'a [u8],
    circuit: Circuit,
}

impl fmt::Debug for Packet<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Packet")
            .field("circuit", &self.circuit)
            .field("len", &self.bytes.len())
            .finish()
    }
}

impl<'a> Packet<'a> {
    #[inline]
    pub fn parse(bytes: &'a [u8]) -> Option<Self> {
        if !(OVERHEAD + 1..=MAX_PACKET).contains(&bytes.len()) {
            return None;
        }
        let hdr: &[u8; HEADER] = bytes[..HEADER].try_into().ok()?;
        if hdr[0..4] != MAGIC {
            return None;
        }
        let generation = u32::from_be_bytes([hdr[4], hdr[5], hdr[6], hdr[7]]);
        let id = u64::from_be_bytes([
            hdr[8], hdr[9], hdr[10], hdr[11], hdr[12], hdr[13], hdr[14], hdr[15],
        ]);
        Some(Self {
            bytes,
            circuit: Circuit { id, generation },
        })
    }

    #[inline]
    pub fn circuit(&self) -> Circuit {
        self.circuit
    }

    #[inline]
    pub fn verify(self, ticket: &Ticket) -> Option<(u64, &'a [u8])> {
        self.verify_with_key(ticket.circuit, &ticket.key)
    }

    /// Authenticates header + payload against `expected` circuit and `key` in constant time.
    #[inline]
    pub fn verify_with_key(self, expected: Circuit, key: &Key) -> Option<(u64, &'a [u8])> {
        if expected != self.circuit {
            return None;
        }
        let (body, tag) = self.bytes.split_at(self.bytes.len() - TAG);
        let wire_tag: &[u8; TAG] = tag.try_into().ok()?;
        let computed = hmac::sign(&key.inner, body);
        let expected_tag: &[u8; TAG] = computed.as_ref()[..TAG].try_into().ok()?;
        if !ct_eq_tag(expected_tag, wire_tag) {
            return None;
        }
        let seq = u64::from_be_bytes(body[16..HEADER].try_into().ok()?);
        Some((seq, &body[HEADER..]))
    }
}

/// Fast check whether `bytes` is a minimal RFC 5389 STUN Binding Request (`20B` header with
/// magic cookie `0x2112A442` and zero-length body). Completely disjoint from `UBR3` and `UBRC`.
#[inline]
pub fn is_stun_binding_request(bytes: &[u8]) -> bool {
    parse_stun_binding_request(bytes).is_some()
}

/// Parses a minimal RFC 5389 STUN Binding Request, returning its 12-byte transaction ID.
///
/// Rejects packets with trailing/oversized attributes (`body_len != 0`) to guarantee strict
/// bounded processing and prevent reflection abuse on relay UDP shards.
#[inline]
pub fn parse_stun_binding_request(bytes: &[u8]) -> Option<[u8; 12]> {
    if bytes.len() != STUN_HEADER_LEN {
        return None;
    }
    let msg_type = u16::from_be_bytes([bytes[0], bytes[1]]);
    let msg_len = u16::from_be_bytes([bytes[2], bytes[3]]);
    let cookie = u32::from_be_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]);
    if msg_type != STUN_BINDING_REQUEST || msg_len != 0 || cookie != STUN_MAGIC_COOKIE {
        return None;
    }
    let mut tx_id = [0u8; 12];
    tx_id.copy_from_slice(&bytes[8..20]);
    Some(tx_id)
}

/// Encodes a minimal 20-byte RFC 5389 STUN Binding Request with zero heap allocation.
#[inline]
pub fn encode_stun_binding_request(tx_id: [u8; 12]) -> [u8; STUN_HEADER_LEN] {
    let mut buf = [0u8; STUN_HEADER_LEN];
    buf[0..2].copy_from_slice(&STUN_BINDING_REQUEST.to_be_bytes());
    buf[2..4].copy_from_slice(&0u16.to_be_bytes());
    buf[4..8].copy_from_slice(&STUN_MAGIC_COOKIE.to_be_bytes());
    buf[8..20].copy_from_slice(&tx_id);
    buf
}

/// Encodes a minimal RFC 5389 STUN Binding Success Response carrying `XOR-MAPPED-ADDRESS` into
/// `out` with zero heap allocation (`32B` for IPv4, `44B` for IPv6).
#[inline]
pub fn encode_stun_binding_response_into(
    tx_id: [u8; 12],
    mapped: SocketAddr,
    out: &mut [u8; STUN_MAX_RESPONSE_LEN],
) -> usize {
    let cookie_bytes = STUN_MAGIC_COOKIE.to_be_bytes();
    let xport = mapped.port() ^ ((STUN_MAGIC_COOKIE >> 16) as u16);

    let (attr_len, total_len) = match mapped.ip() {
        IpAddr::V4(v4) => {
            let octets = v4.octets();
            out[24] = 0;
            out[25] = 0x01;
            out[26..28].copy_from_slice(&xport.to_be_bytes());
            for i in 0..4 {
                out[28 + i] = octets[i] ^ cookie_bytes[i];
            }
            (8u16, 32usize)
        }
        IpAddr::V6(v6) => {
            let octets = v6.octets();
            out[24] = 0;
            out[25] = 0x02;
            out[26..28].copy_from_slice(&xport.to_be_bytes());
            for i in 0..4 {
                out[28 + i] = octets[i] ^ cookie_bytes[i];
            }
            for i in 0..12 {
                out[32 + i] = octets[4 + i] ^ tx_id[i];
            }
            (20u16, 44usize)
        }
    };

    let msg_len = 4u16 + attr_len;
    out[0..2].copy_from_slice(&STUN_BINDING_SUCCESS.to_be_bytes());
    out[2..4].copy_from_slice(&msg_len.to_be_bytes());
    out[4..8].copy_from_slice(&cookie_bytes);
    out[8..20].copy_from_slice(&tx_id);
    out[20..22].copy_from_slice(&STUN_ATTR_XOR_MAPPED_ADDRESS.to_be_bytes());
    out[22..24].copy_from_slice(&attr_len.to_be_bytes());
    total_len
}

/// Decodes an RFC 5389 STUN Binding Success Response, preferring `XOR-MAPPED-ADDRESS` over
/// legacy `MAPPED-ADDRESS` and validating magic cookie and transaction ID.
pub fn decode_stun_binding_response(packet: &[u8], expected_tx_id: [u8; 12]) -> Option<SocketAddr> {
    if packet.len() < STUN_HEADER_LEN {
        return None;
    }
    let msg_type = u16::from_be_bytes([packet[0], packet[1]]);
    let msg_len = usize::from(u16::from_be_bytes([packet[2], packet[3]]));
    let cookie = u32::from_be_bytes([packet[4], packet[5], packet[6], packet[7]]);
    if msg_type != STUN_BINDING_SUCCESS
        || cookie != STUN_MAGIC_COOKIE
        || packet[8..20] != expected_tx_id
    {
        return None;
    }
    let body_end = STUN_HEADER_LEN
        .checked_add(msg_len)
        .filter(|&end| end <= packet.len())?;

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
        let padded = (attr_len + 3) & !3;
        off = val_start.saturating_add(padded);
    }

    xor_mapped.or(legacy_mapped)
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn authenticates_header_and_body_and_bounds_wire_length() {
        let circuit = Circuit {
            id: 42,
            generation: 7,
        };
        let ticket = Ticket::new(circuit, &[1; 32]);
        let mut buf = [0; MAX_PACKET];
        assert_eq!(OVERHEAD, 40);
        assert_eq!(MAX_PACKET, MTU + 40);
        assert!(ticket.encode(0, &[], &mut buf).is_none());
        assert!(ticket.encode(0, &[1; MTU + 1], &mut buf).is_none());
        assert!(ticket.encode_into(0, &[1; 8], &mut [0; OVERHEAD + 7]).is_none());
        let wire = ticket.encode(7, &[9; MTU], &mut buf).unwrap();
        assert_eq!(wire.len(), MAX_PACKET);
        assert_eq!(
            Packet::parse(wire).unwrap().verify(&ticket),
            Some((7, &[9; MTU][..]))
        );
        // Parts encoding matches contiguous encoding bit-for-bit.
        let (hdr, tag) = ticket.encode_into_parts(7, &[9; MTU]).unwrap();
        assert_eq!(&wire[..HEADER], &hdr);
        assert_eq!(&wire[wire.len() - TAG..], &tag);
        assert!(
            Packet::parse(wire)
                .unwrap()
                .verify(&Ticket::new(circuit, &[2; 32]))
                .is_none()
        );
        for end in 0..wire.len() {
            assert!(
                Packet::parse(&wire[..end])
                    .and_then(|p| p.verify(&ticket))
                    .is_none()
            );
        }
        for i in [0, 4, 8, 16, HEADER, MAX_PACKET - TAG, MAX_PACKET - 1] {
            let mut modified = buf;
            modified[i] ^= 1;
            assert!(
                Packet::parse(&modified)
                    .and_then(|p| p.verify(&ticket))
                    .is_none()
            );
        }
        assert!(Packet::parse(&[0; MAX_PACKET + 1]).is_none());
    }

    #[test]
    fn duplicate_sequence_numbers_do_not_weaken_authentication() {
        let circuit = Circuit {
            id: 99,
            generation: 1,
        };
        let ticket = Ticket::new(circuit, &[7; 32]);
        let mut buf1 = [0; MAX_PACKET];
        let mut buf2 = [0; MAX_PACKET];
        let w1 = ticket.encode(42, b"alpha", &mut buf1).unwrap();
        let w2 = ticket.encode(42, b"bravo", &mut buf2).unwrap();
        assert_eq!(Packet::parse(w1).unwrap().verify(&ticket), Some((42, &b"alpha"[..])));
        assert_eq!(Packet::parse(w2).unwrap().verify(&ticket), Some((42, &b"bravo"[..])));
        assert_ne!(&w1[w1.len() - TAG..], &w2[w2.len() - TAG..]);
    }

    #[test]
    fn control_frames_authenticate_every_field_and_keep_symmetric_size() {
        let circuit = Circuit {
            id: 0x0102_0304_0506_0708,
            generation: 9,
        };
        let ticket = Ticket::new(circuit, &[0x33; 32]);
        let wrong_ticket = Ticket::new(circuit, &[0x44; 32]);
        let frame = ControlFrame {
            op: ControlOp::BindChallenge,
            side: 1,
            flags: CONTROL_FLAG_PEER_BOUND,
            circuit,
            seq: 42,
            token: [0xAB; TAG],
        };
        let mut buf = [0u8; CONTROL_PACKET];
        let wire = frame.encode(&ticket, &mut buf).unwrap();
        assert_eq!(wire.len(), CONTROL_PACKET);
        assert!(ControlPacket::is_control(wire));
        assert!(Packet::parse(wire).is_none());

        let parsed = ControlPacket::parse(wire).unwrap();
        assert_eq!(parsed.op(), ControlOp::BindChallenge);
        assert_eq!(parsed.side(), 1);
        assert_eq!(parsed.circuit(), circuit);
        let verified = parsed.verify(&ticket, 1).unwrap();
        assert_eq!(verified, frame);
        assert!(verified.peer_bound());

        // Reject wrong side, wrong key, wrong circuit, and any single-bit flip.
        assert!(parsed.verify(&ticket, 0).is_none());
        assert!(parsed.verify(&wrong_ticket, 1).is_none());
        for idx in 0..CONTROL_PACKET {
            let mut tampered = buf;
            tampered[idx] ^= 1;
            let ok = ControlPacket::parse(&tampered)
                .and_then(|p| p.verify(&ticket, 1))
                .is_some();
            assert!(!ok, "tampered byte {idx} must be rejected");
        }
        // Invalid side > 1 is rejected on encode and parse.
        let mut bad_side = frame;
        bad_side.side = 2;
        assert!(bad_side.encode(&ticket, &mut buf).is_none());
    }

    #[test]
    fn stun_binding_roundtrip_ipv4_and_ipv6_is_disjoint_from_ubr3_and_ubrc() {
        let tx_id = [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12];
        let req = encode_stun_binding_request(tx_id);
        assert_eq!(req.len(), STUN_HEADER_LEN);
        assert!(is_stun_binding_request(&req));
        assert_eq!(parse_stun_binding_request(&req), Some(tx_id));
        assert!(!ControlPacket::is_control(&req));
        assert!(Packet::parse(&req).is_none());

        let mut resp = [0u8; STUN_MAX_RESPONSE_LEN];
        let v4 = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(203, 0, 113, 42)), 54321);
        let n4 = encode_stun_binding_response_into(tx_id, v4, &mut resp);
        assert_eq!(n4, 32);
        assert_eq!(decode_stun_binding_response(&resp[..n4], tx_id), Some(v4));
        assert_eq!(decode_stun_binding_response(&resp[..n4], [0; 12]), None);

        let v6 = SocketAddr::new(
            IpAddr::V6(Ipv6Addr::new(0x2001, 0x0db8, 0, 0, 0, 0, 0, 0x1234)),
            61234,
        );
        let n6 = encode_stun_binding_response_into(tx_id, v6, &mut resp);
        assert_eq!(n6, 44);
        assert_eq!(decode_stun_binding_response(&resp[..n6], tx_id), Some(v6));
    }
}
