use std::io;

use thiserror::Error;

/// Cryptographic and wire-header framing errors for the USP media plane.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum CryptoError {
    /// Input buffer is too small to hold the 16-byte header, payload, and 16-byte AEAD tag.
    #[error("buffer too small: required {required} bytes, available {available}")]
    BufferTooSmall {
        /// Minimum required buffer capacity in bytes.
        required: usize,
        /// Actual provided buffer capacity in bytes.
        available: usize,
    },

    /// Received packet is shorter than the minimum 32-byte encrypted USP frame.
    #[error("packet too short: {actual} bytes (minimum {minimum})")]
    PacketTooShort {
        /// Actual wire length.
        actual: usize,
        /// Minimum valid wire length.
        minimum: usize,
    },

    /// Header protocol version nibble did not match `USP_VERSION` (1).
    #[error("unsupported USP version {0}")]
    UnsupportedVersion(u8),

    /// Header `ENCRYPTED` flag (`0x20`) was not set on a packet passed to `open_in_place`.
    #[error("packet is missing the ENCRYPTED header flag (0x20)")]
    UnencryptedPacket,

    /// Key epoch advertised in `header[2] & 0x0F` is neither current, previous, nor next.
    #[error("unknown or expired key epoch {0}")]
    UnknownKeyEpoch(u8),

    /// Packet sequence number was already accepted or fell behind the 64-packet sliding window.
    #[error("replay detected on stream {stream_id} for packet_seq {packet_seq}")]
    ReplayDetected {
        /// 4-bit USP stream identifier (`0..=15`).
        stream_id: u8,
        /// 16-bit sequence number.
        packet_seq: u16,
    },

    /// AEAD tag verification failed (tampered header AAD, tampered ciphertext, or wrong key).
    #[error("AEAD authentication failed")]
    AuthenticationFailed,

    /// AEAD encryption failed.
    #[error("AEAD seal failed")]
    SealFailed,

    /// HKDF key derivation failed.
    #[error("HKDF key derivation failed")]
    KeyDerivationFailed,

    /// Exporter secret or session identifier was empty.
    #[error("invalid key material: {0}")]
    InvalidKeyMaterial(&'static str),
}

/// Errors produced by the USP media transport layer.
#[derive(Debug, Error)]
pub enum TransportError {
    /// Underlying OS socket I/O error.
    #[error("socket I/O error: {0}")]
    Io(#[from] io::Error),

    /// Media cipher or header framing failure.
    #[error("crypto error: {0}")]
    Crypto(#[from] CryptoError),

    /// Pre-allocated packet pool currently has no free buffers.
    #[error("packet pool exhausted")]
    PoolExhausted,

    /// Packet exceeds the active path MTU or buffer capacity.
    #[error("packet length {len} exceeds maximum {max}")]
    PacketTooLarge {
        /// Attempted packet length in bytes.
        len: usize,
        /// Allowed maximum in bytes.
        max: usize,
    },

    /// Outbound queue is full (bounded real-time backpressure drop).
    #[error("outbound send queue full")]
    QueueFull,

    /// Transport has been shut down or peer connection closed.
    #[error("transport closed")]
    Closed,

    /// Fallback QUIC datagram transport error.
    #[error("QUIC datagram error: {0}")]
    QuicDatagram(String),

    /// Invalid transport or NAT/relay configuration or malformed wire control frame.
    #[error("invalid transport configuration or frame: {0}")]
    InvalidConfig(String),

    /// Operation timed out waiting for a STUN/NAT/relay response.
    #[error("transport operation timed out")]
    Timeout,
}
