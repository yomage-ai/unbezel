//! Authenticated uplink for an already provisioned UDP circuit. The inner packet
//! is an opaque, independently protected device datagram (QUIC in this prototype).
#![forbid(unsafe_code)]

use ring::hmac;
use std::fmt;

/// Fixed inner MTU for the prototype. Never truncate a larger datagram.
pub const MTU: usize = 1200;
const HEADER: usize = 24;
const TAG: usize = 32;
pub const MAX_PACKET: usize = HEADER + MTU + TAG;
const MAGIC: &[u8; 4] = b"UBR2";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Circuit {
    pub id: u64,
    pub generation: u32,
}

/// A distinct, fresh secret is provisioned for each direction and generation.
/// Never send the secret on the UDP path.
pub struct Ticket {
    circuit: Circuit,
    key: hmac::Key,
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
            key: hmac::Key::new(hmac::HMAC_SHA256, secret),
        }
    }

    pub fn encode<'a>(
        &self,
        seq: u64,
        payload: &[u8],
        buf: &'a mut [u8; MAX_PACKET],
    ) -> Option<&'a [u8]> {
        if payload.is_empty() || payload.len() > MTU {
            return None;
        }
        let end = HEADER + payload.len();
        buf[..4].copy_from_slice(MAGIC);
        buf[4..12].copy_from_slice(&self.circuit.id.to_be_bytes());
        buf[12..16].copy_from_slice(&self.circuit.generation.to_be_bytes());
        buf[16..HEADER].copy_from_slice(&seq.to_be_bytes());
        buf[HEADER..end].copy_from_slice(payload);
        let tag = hmac::sign(&self.key, &buf[..end]);
        buf[end..end + TAG].copy_from_slice(tag.as_ref());
        Some(&buf[..end + TAG])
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
    pub fn parse(bytes: &'a [u8]) -> Option<Self> {
        if !(HEADER + TAG + 1..=MAX_PACKET).contains(&bytes.len()) || &bytes[..4] != MAGIC {
            return None;
        }
        let circuit = Circuit {
            id: u64::from_be_bytes(bytes[4..12].try_into().ok()?),
            generation: u32::from_be_bytes(bytes[12..16].try_into().ok()?),
        };
        Some(Self { bytes, circuit })
    }

    pub fn circuit(&self) -> Circuit {
        self.circuit
    }

    pub fn verify(self, ticket: &Ticket) -> Option<(u64, &'a [u8])> {
        if ticket.circuit != self.circuit {
            return None;
        }
        let (body, tag) = self.bytes.split_at(self.bytes.len() - TAG);
        hmac::verify(&ticket.key, body, tag).ok()?;
        Some((
            u64::from_be_bytes(body[16..HEADER].try_into().ok()?),
            &body[HEADER..],
        ))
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
        assert!(ticket.encode(0, &[], &mut buf).is_none());
        assert!(ticket.encode(0, &[1; MTU + 1], &mut buf).is_none());
        let wire = ticket.encode(7, &[9; MTU], &mut buf).unwrap();
        assert_eq!(
            Packet::parse(wire).unwrap().verify(&ticket),
            Some((7, &[9; MTU][..]))
        );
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
        for i in [0, 4, 12, 16, HEADER, MAX_PACKET - 1] {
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
}
