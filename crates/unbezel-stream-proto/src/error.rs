//! Error types for USP v1 wire encoding, decoding, and control-plane validation.

use thiserror::Error;

/// Errors returned by USP v1 binary wire codecs and session negotiation validators.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ProtoError {
    /// Provided input or output buffer is smaller than the required wire frame length.
    #[error("buffer too short: need at least {expected} bytes, got {actual}")]
    BufferTooShort {
        /// Minimum required length in bytes.
        expected: usize,
        /// Actual slice length provided by the caller.
        actual: usize,
    },

    /// Wire header carries an unsupported protocol version nibble.
    #[error("unsupported USP version: expected {expected}, got {actual}")]
    UnsupportedVersion {
        /// Supported USP protocol version (`1`).
        expected: u8,
        /// Version nibble encountered on the wire or in a header struct.
        actual: u8,
    },

    /// Wire header carries an unrecognized 4-bit [`crate::PacketType`] discriminant.
    #[error("unknown USP packet type: {0}")]
    UnknownPacketType(u8),

    /// Wire header carries an unrecognized 4-bit [`crate::CodecMode`] discriminant.
    #[error("unknown USP codec mode: {0}")]
    UnknownCodecMode(u8),

    /// Damage tile header carries an unrecognized [`crate::TileEncoding`] byte.
    #[error("unknown damage tile encoding: {0}")]
    UnknownTileEncoding(u8),

    /// Cursor shape header carries an unrecognized [`crate::CursorPixelFormat`] byte.
    #[error("unknown cursor pixel format: {0}")]
    UnknownCursorFormat(u8),

    /// Cursor packet carries an unrecognized [`crate::CursorPacketKind`] tag byte.
    #[error("unknown cursor packet kind: {0}")]
    UnknownCursorPacketKind(u8),

    /// Audio frame header carries an unrecognized [`crate::AudioCodecTag`] byte.
    #[error("unknown audio codec tag: {0}")]
    UnknownAudioCodec(u8),

    /// Control sync payload carries an unrecognized [`crate::ControlSyncKind`] byte.
    #[error("unknown control sync kind: {0}")]
    UnknownControlSyncKind(u8),

    /// A bit-packed header or payload field exceeds its representable wire range.
    #[error("field `{field}` value {value} exceeds maximum {max}")]
    FieldOutOfRange {
        /// Name of the offending field.
        field: &'static str,
        /// Supplied value.
        value: u32,
        /// Maximum valid value for this wire field.
        max: u32,
    },

    /// A boolean wire byte contained a value other than `0` or `1`.
    #[error("invalid boolean byte for `{field}`: {value}")]
    InvalidBooleanByte {
        /// Name of the boolean field.
        field: &'static str,
        /// Raw wire byte encountered.
        value: u8,
    },

    /// Payload length does not satisfy fixed-record or alignment constraints.
    #[error("invalid payload length: {actual} bytes ({reason})")]
    InvalidPayloadLength {
        /// Actual byte length.
        actual: usize,
        /// Human-readable constraint violated.
        reason: &'static str,
    },

    /// Control-plane negotiation message failed semantic validation.
    #[error("invalid negotiation parameter: {0}")]
    InvalidNegotiation(&'static str),
}
