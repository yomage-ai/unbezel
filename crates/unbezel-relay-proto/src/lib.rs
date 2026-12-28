//! Authenticated uplink for an already provisioned UDP circuit. The inner packet
//! is an opaque, independently protected device datagram (QUIC in this prototype).
#![forbid(unsafe_code)]

use ring::hmac;
use std::fmt;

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

const _: () = assert!(TAG == 16);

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
fn ct_eq_tag(a: &[u8; TAG], b: &[u8; TAG]) -> bool {
    ring::constant_time::verify_slices_are_equal(a, b).is_ok()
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
}
