//! Exact 16-byte Little-Endian USP v1 wire header, deterministic 12-byte AEAD nonce builder,
//! and wrap-aware 24-bit `frame_id` / 16-bit `packet_seq` arithmetic.
//!
//! All functions in this module are strictly zero-allocation and operate directly on
//! caller-provided `&[u8]` / `&mut [u8]` buffers.

use core::cmp::Ordering;
use core::ops::{BitAnd, BitAndAssign, BitOr, BitOrAssign, Not};

use serde::{Deserialize, Serialize};

use crate::error::ProtoError;

/// Current USP wire protocol version (`1`).
pub const USP_VERSION: u8 = 1;

/// Exact byte length of the USP v1 wire packet header.
pub const HEADER_LEN: usize = 16;

/// Exact byte length of the deterministic AEAD nonce (never transmitted on wire).
pub const AEAD_NONCE_LEN: usize = 12;

/// Exact byte length of the appended AEAD authentication tag (`AES-128-GCM` / `ChaCha20-Poly1305`).
pub const AEAD_TAG_LEN: usize = 16;

/// Total per-packet wire overhead (`HEADER_LEN + AEAD_TAG_LEN`, zero wire nonce).
pub const MEDIA_OVERHEAD_LEN: usize = HEADER_LEN + AEAD_TAG_LEN;

/// Bitmask for 24-bit `frame_id` values (`0x00FF_FFFF`).
pub const FRAME_ID_MASK: u32 = 0x00FF_FFFF;

/// Maximum representable 24-bit `frame_id` (`16_777_215`).
pub const MAX_FRAME_ID: u32 = FRAME_ID_MASK;

/// Maximum representable value for 4-bit header nibbles (`version`, `stream_id`, `key_epoch`, `slice_id`).
pub const MAX_NIBBLE: u8 = 0x0F;

/// Maximum valid `stream_id` (`0..=15`).
pub const MAX_STREAM_ID: u8 = MAX_NIBBLE;

/// Maximum valid `key_epoch` (`0..=15`).
pub const MAX_KEY_EPOCH: u8 = MAX_NIBBLE;

/// Maximum valid `slice_id` (`0..=15`).
pub const MAX_SLICE_ID: u8 = MAX_NIBBLE;

/// Maximum supported FEC source symbols per block (`data_k`).
pub const MAX_FEC_DATA_K: u8 = 128;

/// Maximum supported FEC parity symbols per block (`parity_m`).
pub const MAX_FEC_PARITY_M: u8 = 64;

/// 4-bit USP packet type carried in the low nibble of header byte 0.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[repr(u8)]
pub enum PacketType {
    /// Hardware or software compressed video slice payload.
    VideoSlice = 0,
    /// Cauchy Reed-Solomon GF(2^8) parity symbol payload.
    FecParity = 1,
    /// Packed array of 16-byte framebuffer `BlitOp` scroll/move records.
    BlitOp = 2,
    /// 12-byte `DamageTileHeader` followed by sharp 4:4:4 tile data.
    DamageTile = 3,
    /// 20-byte `CursorShapeHeader` followed by optional cursor bitmap data.
    CursorShape = 4,
    /// Encoded Opus audio frame payload.
    AudioFrame = 5,
    /// Fixed 28-byte receiver telemetry and 64-bit SACK feedback packet.
    FeedbackAck = 6,
    /// Fixed 16-byte control sync packet (MTU probe, `VSync` PLL, LTR, pause/resume).
    ControlSync = 7,
}

impl PacketType {
    /// Returns the 4-bit wire discriminant (`0..=7`).
    #[inline]
    pub const fn as_u8(self) -> u8 {
        self as u8
    }

    /// Parses a 4-bit wire discriminant into a [`PacketType`].
    #[inline]
    pub const fn from_u8(raw: u8) -> Result<Self, ProtoError> {
        match raw {
            0 => Ok(Self::VideoSlice),
            1 => Ok(Self::FecParity),
            2 => Ok(Self::BlitOp),
            3 => Ok(Self::DamageTile),
            4 => Ok(Self::CursorShape),
            5 => Ok(Self::AudioFrame),
            6 => Ok(Self::FeedbackAck),
            7 => Ok(Self::ControlSync),
            other => Err(ProtoError::UnknownPacketType(other)),
        }
    }
}

impl TryFrom<u8> for PacketType {
    type Error = ProtoError;

    #[inline]
    fn try_from(value: u8) -> Result<Self, Self::Error> {
        Self::from_u8(value)
    }
}

/// 4-bit media codec mode carried in the low nibble of header byte 3.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[repr(u8)]
pub enum CodecMode {
    /// H.265 / HEVC Annex-B hardware video stream.
    Hevc = 0,
    /// H.264 / AVC Annex-B hardware video stream.
    H264 = 1,
    /// AV1 OBU video stream.
    Av1 = 2,
    /// Lossless 4:4:4 integer `YCoCg-R` micro-tile codec.
    YCoCgRLossless = 3,
    /// Framebuffer rectangle copy / scroll operations (`BlitOp`).
    BlitOps = 4,
    /// Opus low-latency audio stream.
    Opus = 5,
    /// Uncompressed control, feedback, or cursor metadata payload.
    RawControl = 6,
}

impl CodecMode {
    /// Returns the 4-bit wire discriminant (`0..=6`).
    #[inline]
    pub const fn as_u8(self) -> u8 {
        self as u8
    }

    /// Parses a 4-bit wire discriminant into a [`CodecMode`].
    #[inline]
    pub const fn from_u8(raw: u8) -> Result<Self, ProtoError> {
        match raw {
            0 => Ok(Self::Hevc),
            1 => Ok(Self::H264),
            2 => Ok(Self::Av1),
            3 => Ok(Self::YCoCgRLossless),
            4 => Ok(Self::BlitOps),
            5 => Ok(Self::Opus),
            6 => Ok(Self::RawControl),
            other => Err(ProtoError::UnknownCodecMode(other)),
        }
    }
}

impl TryFrom<u8> for CodecMode {
    type Error = ProtoError;

    #[inline]
    fn try_from(value: u8) -> Result<Self, Self::Error> {
        Self::from_u8(value)
    }
}

/// 8-bit header flags carried in byte 1 of the 16-byte USP wire header.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[repr(transparent)]
pub struct PacketFlags(u8);

impl PacketFlags {
    /// Empty flag set (`0x00`).
    pub const EMPTY: Self = Self(0x00);
    /// Packet belongs to a video keyframe (IDR / random-access point).
    pub const KEYFRAME: Self = Self(0x01);
    /// Final symbol/packet of the current slice (`slice_id`).
    pub const END_OF_SLICE: Self = Self(0x02);
    /// Final symbol/packet of the current frame (`frame_id`).
    pub const END_OF_FRAME: Self = Self(0x04);
    /// Frame is eligible for storage in the decoder's Long-Term Reference (LTR) pool.
    pub const LTR_CANDIDATE: Self = Self(0x08);
    /// Advisory hint that this packet was retransmitted or sent in recovery mode.
    pub const RETRANSMIT_HINT: Self = Self(0x10);
    /// Payload following the 16-byte header is AEAD-encrypted with a 16-byte appended tag.
    pub const ENCRYPTED: Self = Self(0x20);
    /// Packet was sized for a LAN Jumbo MTU (> 1500 bytes).
    pub const JUMBO_MTU: Self = Self(0x40);
    /// Keepalive / static-idle heartbeat carrying no new video pixels.
    pub const IDLE_HEARTBEAT: Self = Self(0x80);

    /// Wraps a raw 8-bit flags value. All 8 bits are assigned in USP v1.
    #[inline]
    pub const fn from_bits(bits: u8) -> Self {
        Self(bits)
    }

    /// Returns the raw 8-bit wire flags byte.
    #[inline]
    pub const fn bits(self) -> u8 {
        self.0
    }

    /// Returns `true` if no flag bits are set.
    #[inline]
    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }

    /// Returns `true` if all bits in `other` are set in `self`.
    #[inline]
    pub const fn contains(self, other: Self) -> bool {
        (self.0 & other.0) == other.0
    }

    /// Returns a copy with `other` bits enabled.
    #[inline]
    #[must_use]
    pub const fn with(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    /// Returns a copy with `other` bits cleared.
    #[inline]
    #[must_use]
    pub const fn without(self, other: Self) -> Self {
        Self(self.0 & !other.0)
    }
}

impl BitOr for PacketFlags {
    type Output = Self;

    #[inline]
    fn bitor(self, rhs: Self) -> Self::Output {
        Self(self.0 | rhs.0)
    }
}

impl BitOrAssign for PacketFlags {
    #[inline]
    fn bitor_assign(&mut self, rhs: Self) {
        self.0 |= rhs.0;
    }
}

impl BitAnd for PacketFlags {
    type Output = Self;

    #[inline]
    fn bitand(self, rhs: Self) -> Self::Output {
        Self(self.0 & rhs.0)
    }
}

impl BitAndAssign for PacketFlags {
    #[inline]
    fn bitand_assign(&mut self, rhs: Self) {
        self.0 &= rhs.0;
    }
}

impl Not for PacketFlags {
    type Output = Self;

    #[inline]
    fn not(self) -> Self::Output {
        Self(!self.0)
    }
}

/// Decoded representation of the exact 16-byte Little-Endian USP v1 wire header.
///
/// Wire layout:
/// - Byte `0`: `(version: 4b << 4) | (packet_type: 4b)`
/// - Byte `1`: `flags: u8`
/// - Byte `2`: `(stream_id: 4b << 4) | (key_epoch: 4b)`
/// - Byte `3`: `(slice_id: 4b << 4) | (codec_mode: 4b)`
/// - Bytes `4..6`: `packet_seq: u16` LE
/// - Bytes `6..9`: `frame_id: u24` LE (stored as `u32`, masked to `0x00FF_FFFF`)
/// - Byte `9`: `sym_idx: u8`
/// - Byte `10`: `data_k: u8`
/// - Byte `11`: `parity_m: u8`
/// - Bytes `12..16`: `capture_ts_us: u32` LE
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(C)]
pub struct PacketHeader {
    /// 24-bit monotonic frame counter masked to `0x00FF_FFFF`.
    pub frame_id: u32,
    /// Monotonic microsecond capture/generation timestamp (wrapping every ~71.58 min).
    pub capture_ts_us: u32,
    /// 16-bit per-stream wrapping packet sequence number.
    pub packet_seq: u16,
    /// 4-bit protocol version (`USP_VERSION = 1`).
    pub version: u8,
    /// 4-bit packet payload class.
    pub packet_type: PacketType,
    /// 8-bit packet flags bitmask.
    pub flags: PacketFlags,
    /// 4-bit logical stream identifier (`0..=15`).
    pub stream_id: u8,
    /// 4-bit AEAD key rotation epoch (`0..=15`).
    pub key_epoch: u8,
    /// 4-bit sub-frame slice index (`0..=15`).
    pub slice_id: u8,
    /// 4-bit media codec identifier.
    pub codec_mode: CodecMode,
    /// Symbol index within the FEC block (`0..data_k` source, `data_k..data_k+parity_m` parity).
    pub sym_idx: u8,
    /// Number of FEC source data symbols in this block (`0` for non-FEC packets, `1..=128` for FEC).
    pub data_k: u8,
    /// Number of FEC Reed-Solomon parity symbols in this block (`0..=64`).
    pub parity_m: u8,
}

impl PacketHeader {
    /// Creates a new USP v1 header with `version = USP_VERSION` and `frame_id` masked to 24 bits.
    #[allow(clippy::too_many_arguments)]
    #[inline]
    pub const fn new(
        packet_type: PacketType,
        flags: PacketFlags,
        stream_id: u8,
        key_epoch: u8,
        slice_id: u8,
        codec_mode: CodecMode,
        packet_seq: u16,
        frame_id: u32,
        sym_idx: u8,
        data_k: u8,
        parity_m: u8,
        capture_ts_us: u32,
    ) -> Self {
        Self {
            frame_id: mask_frame_id(frame_id),
            capture_ts_us,
            packet_seq,
            version: USP_VERSION,
            packet_type,
            flags,
            stream_id,
            key_epoch,
            slice_id,
            codec_mode,
            sym_idx,
            data_k,
            parity_m,
        }
    }

    /// Encodes this header directly into the first 16 bytes of `buf` with zero heap allocations.
    #[inline]
    pub fn encode_into(&self, buf: &mut [u8]) -> Result<usize, ProtoError> {
        encode_header_into(self, buf)
    }

    /// Decodes a 16-byte USP v1 wire header from the start of `buf` with zero heap allocations.
    #[inline]
    pub fn decode(buf: &[u8]) -> Result<Self, ProtoError> {
        decode_header(buf)
    }

    /// Derives the deterministic 12-byte AEAD nonce for this packet header and directional 4-byte salt.
    #[inline]
    pub const fn aead_nonce(&self, session_salt: [u8; 4]) -> [u8; AEAD_NONCE_LEN] {
        build_aead_nonce(self, session_salt)
    }
}

/// Encodes a [`PacketHeader`] into the first 16 bytes of `buf` with **zero heap allocations**.
///
/// Validates `version == USP_VERSION` and that the 4-bit nibble fields (`stream_id`,
/// `key_epoch`, `slice_id`) are in `0..=15`. `frame_id` is masked to 24 bits (`0x00FF_FFFF`).
///
/// Returns `Ok(HEADER_LEN)` on success.
#[inline]
pub fn encode_header_into(header: &PacketHeader, buf: &mut [u8]) -> Result<usize, ProtoError> {
    if buf.len() < HEADER_LEN {
        return Err(ProtoError::BufferTooShort {
            expected: HEADER_LEN,
            actual: buf.len(),
        });
    }
    if header.version != USP_VERSION {
        return Err(ProtoError::UnsupportedVersion {
            expected: USP_VERSION,
            actual: header.version,
        });
    }
    if (header.stream_id | header.key_epoch | header.slice_id) > MAX_NIBBLE {
        return Err(out_of_range_nibble_error(header));
    }

    let seq = header.packet_seq.to_le_bytes();
    let frame = (header.frame_id & FRAME_ID_MASK).to_le_bytes();
    let ts = header.capture_ts_us.to_le_bytes();

    let out = &mut buf[..HEADER_LEN];
    out[0] = (header.version << 4) | (header.packet_type.as_u8() & 0x0F);
    out[1] = header.flags.bits();
    out[2] = (header.stream_id << 4) | (header.key_epoch & 0x0F);
    out[3] = (header.slice_id << 4) | (header.codec_mode.as_u8() & 0x0F);
    out[4] = seq[0];
    out[5] = seq[1];
    out[6] = frame[0];
    out[7] = frame[1];
    out[8] = frame[2];
    out[9] = header.sym_idx;
    out[10] = header.data_k;
    out[11] = header.parity_m;
    out[12] = ts[0];
    out[13] = ts[1];
    out[14] = ts[2];
    out[15] = ts[3];

    Ok(HEADER_LEN)
}

#[cold]
#[inline(never)]
const fn out_of_range_nibble_error(header: &PacketHeader) -> ProtoError {
    if header.stream_id > MAX_NIBBLE {
        ProtoError::FieldOutOfRange {
            field: "stream_id",
            value: header.stream_id as u32,
            max: MAX_NIBBLE as u32,
        }
    } else if header.key_epoch > MAX_NIBBLE {
        ProtoError::FieldOutOfRange {
            field: "key_epoch",
            value: header.key_epoch as u32,
            max: MAX_NIBBLE as u32,
        }
    } else {
        ProtoError::FieldOutOfRange {
            field: "slice_id",
            value: header.slice_id as u32,
            max: MAX_NIBBLE as u32,
        }
    }
}

/// Decodes a 16-byte USP v1 wire header directly from `buf` with **zero heap allocations**.
///
/// Rejects truncated buffers, unsupported versions, and reserved `PacketType` or `CodecMode` values.
#[inline]
pub fn decode_header(buf: &[u8]) -> Result<PacketHeader, ProtoError> {
    if buf.len() < HEADER_LEN {
        return Err(ProtoError::BufferTooShort {
            expected: HEADER_LEN,
            actual: buf.len(),
        });
    }
    let b = &buf[..HEADER_LEN];

    let version = b[0] >> 4;
    if version != USP_VERSION {
        return Err(ProtoError::UnsupportedVersion {
            expected: USP_VERSION,
            actual: version,
        });
    }

    let packet_type = PacketType::from_u8(b[0] & 0x0F)?;
    let flags = PacketFlags::from_bits(b[1]);
    let stream_id = b[2] >> 4;
    let key_epoch = b[2] & 0x0F;
    let slice_id = b[3] >> 4;
    let codec_mode = CodecMode::from_u8(b[3] & 0x0F)?;
    let packet_seq = u16::from_le_bytes([b[4], b[5]]);
    let frame_id = u32::from_le_bytes([b[6], b[7], b[8], 0]);
    let sym_idx = b[9];
    let data_k = b[10];
    let parity_m = b[11];
    let capture_ts_us = u32::from_le_bytes([b[12], b[13], b[14], b[15]]);

    Ok(PacketHeader {
        frame_id,
        capture_ts_us,
        packet_seq,
        version,
        packet_type,
        flags,
        stream_id,
        key_epoch,
        slice_id,
        codec_mode,
        sym_idx,
        data_k,
        parity_m,
    })
}

/// Builds the deterministic 12-byte AEAD nonce from a [`PacketHeader`] and 4-byte directional `session_salt`.
///
/// Exact byte contract:
/// - `nonce[0..4]  = session_salt[0..4]`
/// - `nonce[4]     = (stream_id << 4) | (key_epoch & 0x0F)`
/// - `nonce[5..8]  = frame_id_le[0..3]`
/// - `nonce[8..10] = packet_seq_le[0..2]`
/// - `nonce[10]    = slice_id & 0x0F`
/// - `nonce[11]    = sym_idx`
#[inline]
pub const fn build_aead_nonce(
    header: &PacketHeader,
    session_salt: [u8; 4],
) -> [u8; AEAD_NONCE_LEN] {
    let frame_le = (header.frame_id & FRAME_ID_MASK).to_le_bytes();
    let seq_le = header.packet_seq.to_le_bytes();
    [
        session_salt[0],
        session_salt[1],
        session_salt[2],
        session_salt[3],
        ((header.stream_id & 0x0F) << 4) | (header.key_epoch & 0x0F),
        frame_le[0],
        frame_le[1],
        frame_le[2],
        seq_le[0],
        seq_le[1],
        header.slice_id & 0x0F,
        header.sym_idx,
    ]
}

/// Builds the identical deterministic 12-byte AEAD nonce directly from raw 16-byte wire header bytes.
///
/// Matches `unbezel-stream-transport` byte-for-byte:
/// - `nonce[0..4]  = session_salt[0..4]`
/// - `nonce[4]     = header_bytes[2]`
/// - `nonce[5..8]  = header_bytes[6..9]`
/// - `nonce[8..10] = header_bytes[4..6]`
/// - `nonce[10]    = header_bytes[3] >> 4`
/// - `nonce[11]    = header_bytes[9]`
#[inline]
pub const fn build_aead_nonce_from_wire(
    header_bytes: &[u8; HEADER_LEN],
    session_salt: [u8; 4],
) -> [u8; AEAD_NONCE_LEN] {
    [
        session_salt[0],
        session_salt[1],
        session_salt[2],
        session_salt[3],
        header_bytes[2],
        header_bytes[6],
        header_bytes[7],
        header_bytes[8],
        header_bytes[4],
        header_bytes[5],
        header_bytes[3] >> 4,
        header_bytes[9],
    ]
}

/// Masks a `u32` into the valid 24-bit `frame_id` domain (`0..=0x00FF_FFFF`).
#[inline]
pub const fn mask_frame_id(frame_id: u32) -> u32 {
    frame_id & FRAME_ID_MASK
}

/// Adds `delta` to a 24-bit `frame_id` modulo `2^24`.
#[inline]
pub const fn frame_id_wrapping_add(frame_id: u32, delta: u32) -> u32 {
    frame_id.wrapping_add(delta) & FRAME_ID_MASK
}

/// Computes `(a - b) mod 2^24` in `0..=0x00FF_FFFF`.
#[inline]
pub const fn frame_id_wrapping_sub(a: u32, b: u32) -> u32 {
    a.wrapping_sub(b) & FRAME_ID_MASK
}

/// Computes the signed wrap-aware distance `a - b` in `[-2^23, 2^23 - 1]` (`[-8_388_608, 8_388_607]`).
///
/// Positive values indicate `a` is ahead of (newer than) `b` in 24-bit serial-number space;
/// negative values indicate `a` is behind (older than) `b`.
#[inline]
pub const fn frame_id_diff(a: u32, b: u32) -> i32 {
    let diff = a.wrapping_sub(b) & FRAME_ID_MASK;
    (diff << 8).cast_signed() >> 8
}

/// Returns `true` if `candidate` is strictly newer than `reference` in 24-bit wrapping space
/// (distance in `1..=0x007F_FFFF`).
#[inline]
pub const fn frame_id_is_newer(candidate: u32, reference: u32) -> bool {
    frame_id_diff(candidate, reference) > 0
}

/// Compares two 24-bit wrapping frame IDs using RFC 1982 serial-number semantics.
///
/// Note: The exact antipodal difference (`0x0080_0000`) resolves as `Ordering::Less`
/// matching [`frame_id_diff`] (`-8_388_608`).
#[inline]
pub const fn frame_id_cmp(a: u32, b: u32) -> Ordering {
    let d = frame_id_diff(a, b);
    if d < 0 {
        Ordering::Less
    } else if d > 0 {
        Ordering::Greater
    } else {
        Ordering::Equal
    }
}

/// Computes the signed wrap-aware distance `a - b` for 16-bit `packet_seq` in `[-32768, 32767]`.
#[inline]
pub const fn seq_wrapping_diff(a: u16, b: u16) -> i16 {
    a.wrapping_sub(b).cast_signed()
}

/// Returns `true` if `candidate` is strictly newer than `reference` in 16-bit wrapping space.
#[inline]
pub const fn seq_is_newer(candidate: u16, reference: u16) -> bool {
    seq_wrapping_diff(candidate, reference) > 0
}
