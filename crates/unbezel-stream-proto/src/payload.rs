//! Zero-allocation fixed binary codecs for all USP v1/v2 hot-plane packet payloads:
//! - [`BlitOp`] (16 bytes each)
//! - [`DamageTileHeader`] (12 bytes)
//! - [`FeedbackAck`] (28 bytes)
//! - [`CursorShapeHeader`] (20 bytes)
//! - [`CursorPacket`] (`Move`: 16 bytes, `Shape`: 20-byte header + borrowed bitmap slice)
//! - [`AudioFrameHeader`] (12 bytes)
//! - [`ControlSync`] (16 bytes)
//! - FEC symbol length prefix helpers (2 bytes)

use core::ops::{BitAnd, BitAndAssign, BitOr, BitOrAssign, Not};

use crate::error::ProtoError;
use crate::header::{FRAME_ID_MASK, MAX_FEC_DATA_K, MAX_KEY_EPOCH, mask_frame_id};

/// Fixed wire size of a single [`BlitOp`] record (bytes).
pub const BLIT_OP_LEN: usize = 16;

/// Fixed wire size of a [`DamageTileHeader`] (bytes).
pub const DAMAGE_TILE_HEADER_LEN: usize = 12;

/// Fixed wire size of a [`FeedbackAck`] payload (bytes).
pub const FEEDBACK_ACK_LEN: usize = 28;

/// Fixed wire size of a [`CursorShapeHeader`] (bytes).
pub const CURSOR_SHAPE_HEADER_LEN: usize = 20;

/// Fixed wire size of a compact [`CursorPacket::Move`] payload (bytes).
pub const CURSOR_MOVE_LEN: usize = 16;

/// Fixed wire header size of a [`CursorPacket::Shape`] payload before `compressed_bgra` bytes.
pub const CURSOR_SHAPE_HDR_LEN: usize = 20;

/// Fixed wire size of an [`AudioFrameHeader`] payload prefix (bytes).
pub const AUDIO_FRAME_HDR_LEN: usize = 12;

/// Wire [`AudioFrameHeader::codec_tag`] value for raw 16-bit LE signed PCM (`0`).
pub const AUDIO_CODEC_PCM16: u8 = 0;

/// Wire [`AudioFrameHeader::codec_tag`] value for low-latency 4:1 IMA-ADPCM (`1`).
pub const AUDIO_CODEC_IMA_ADPCM: u8 = 1;

/// Wire [`AudioFrameHeader::codec_tag`] value for Opus compressed audio (`2`).
pub const AUDIO_CODEC_OPUS: u8 = 2;

/// [`AudioFrameHeader::flags`] value indicating no special audio frame flags (`0x00`).
pub const AUDIO_FLAG_NONE: u8 = 0x00;

/// [`AudioFrameHeader::flags`] bit indicating an audio timeline discontinuity or stream reset.
pub const AUDIO_FLAG_DISCONTINUITY: u8 = 0x01;

/// [`AudioFrameHeader::flags`] bit indicating a DTX / digital-silence frame.
pub const AUDIO_FLAG_SILENCE: u8 = 0x02;

/// [`AudioFrameHeader::flags`] bit advising the receiver to apply packet loss concealment.
pub const AUDIO_FLAG_PLC_HINT: u8 = 0x04;

/// [`AudioFrameHeader::flags`] bit indicating an RFC 2198-style single-frame RED payload
/// (`[primary_len: u16 LE | prev_len: u16 LE | prev_samples: u16 LE | primary | prev]`).
pub const AUDIO_FLAG_HAS_RED: u8 = 0x08;

/// Fixed wire size of the Audio RED subheader immediately following [`AudioFrameHeader`] when
/// [`AUDIO_FLAG_HAS_RED`] is set (bytes).
pub const AUDIO_RED_SUBHDR_LEN: usize = 6;

/// Fixed wire size of a [`ControlSync`] payload (bytes).
pub const CONTROL_SYNC_LEN: usize = 16;

/// Fixed wire size of the per-symbol byte-length prefix inside FEC-protected blocks (bytes).
pub const FEC_SYMBOL_PREFIX_LEN: usize = 2;

// ============================================================================
// BlitOp (16 bytes)
// ============================================================================

/// 16-bit flags field carried in bytes `14..16` of a [`BlitOp`] record.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[repr(transparent)]
pub struct BlitFlags(u16);

impl BlitFlags {
    /// Default framebuffer copy with overlap-safe `memmove` semantics.
    pub const NONE: Self = Self(0x0000);
    /// Hint that source and destination rectangles overlap (always safe to honor).
    pub const OVERLAP_SAFE: Self = Self(0x0001);
    /// Hint that this move resulted from vertical scrolling.
    pub const VERTICAL_SCROLL: Self = Self(0x0002);
    /// Hint that this move resulted from horizontal scrolling.
    pub const HORIZONTAL_SCROLL: Self = Self(0x0004);

    /// Wraps raw 16-bit flags.
    #[inline]
    pub const fn from_bits(bits: u16) -> Self {
        Self(bits)
    }

    /// Returns raw 16-bit wire flags.
    #[inline]
    pub const fn bits(self) -> u16 {
        self.0
    }

    /// Returns `true` if all bits in `other` are set.
    #[inline]
    pub const fn contains(self, other: Self) -> bool {
        (self.0 & other.0) == other.0
    }
}

impl BitOr for BlitFlags {
    type Output = Self;

    #[inline]
    fn bitor(self, rhs: Self) -> Self::Output {
        Self(self.0 | rhs.0)
    }
}

impl BitOrAssign for BlitFlags {
    #[inline]
    fn bitor_assign(&mut self, rhs: Self) {
        self.0 |= rhs.0;
    }
}

impl BitAnd for BlitFlags {
    type Output = Self;

    #[inline]
    fn bitand(self, rhs: Self) -> Self::Output {
        Self(self.0 & rhs.0)
    }
}

impl BitAndAssign for BlitFlags {
    #[inline]
    fn bitand_assign(&mut self, rhs: Self) {
        self.0 &= rhs.0;
    }
}

impl Not for BlitFlags {
    type Output = Self;

    #[inline]
    fn not(self) -> Self::Output {
        Self(!self.0)
    }
}

/// 16-byte Little-Endian framebuffer rectangle copy / scroll operation.
///
/// Wire layout (16 bytes):
/// - `0..2`: `src_x: u16` LE
/// - `2..4`: `src_y: u16` LE
/// - `4..6`: `dst_x: u16` LE
/// - `6..8`: `dst_y: u16` LE
/// - `8..10`: `width: u16` LE
/// - `10..12`: `height: u16` LE
/// - `12..14`: `surface_id: u16` LE (`0` = primary display framebuffer)
/// - `14..16`: `flags: u16` LE
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[repr(C)]
pub struct BlitOp {
    /// Source top-left X coordinate in pixels.
    pub src_x: u16,
    /// Source top-left Y coordinate in pixels.
    pub src_y: u16,
    /// Destination top-left X coordinate in pixels.
    pub dst_x: u16,
    /// Destination top-left Y coordinate in pixels.
    pub dst_y: u16,
    /// Rectangle width in pixels.
    pub width: u16,
    /// Rectangle height in pixels.
    pub height: u16,
    /// Target surface / display ID (`0` = primary display).
    pub surface_id: u16,
    /// Blit behavior hints / flags.
    pub flags: BlitFlags,
}

impl BlitOp {
    /// Creates a primary-surface `BlitOp` with default flags.
    #[inline]
    pub const fn new(
        src_x: u16,
        src_y: u16,
        dst_x: u16,
        dst_y: u16,
        width: u16,
        height: u16,
    ) -> Self {
        Self {
            src_x,
            src_y,
            dst_x,
            dst_y,
            width,
            height,
            surface_id: 0,
            flags: BlitFlags::NONE,
        }
    }

    /// Encodes this 16-byte `BlitOp` into `buf` with zero heap allocations.
    #[inline]
    pub fn encode_into(&self, buf: &mut [u8]) -> Result<usize, ProtoError> {
        encode_blit_op_into(self, buf)
    }

    /// Decodes a 16-byte `BlitOp` from `buf` with zero heap allocations.
    #[inline]
    pub fn decode(buf: &[u8]) -> Result<Self, ProtoError> {
        decode_blit_op(buf)
    }
}

/// Encodes a single 16-byte [`BlitOp`] into `buf` with zero heap allocations.
#[inline]
pub fn encode_blit_op_into(op: &BlitOp, buf: &mut [u8]) -> Result<usize, ProtoError> {
    if buf.len() < BLIT_OP_LEN {
        return Err(ProtoError::BufferTooShort {
            expected: BLIT_OP_LEN,
            actual: buf.len(),
        });
    }
    let out = &mut buf[..BLIT_OP_LEN];
    out[0..2].copy_from_slice(&op.src_x.to_le_bytes());
    out[2..4].copy_from_slice(&op.src_y.to_le_bytes());
    out[4..6].copy_from_slice(&op.dst_x.to_le_bytes());
    out[6..8].copy_from_slice(&op.dst_y.to_le_bytes());
    out[8..10].copy_from_slice(&op.width.to_le_bytes());
    out[10..12].copy_from_slice(&op.height.to_le_bytes());
    out[12..14].copy_from_slice(&op.surface_id.to_le_bytes());
    out[14..16].copy_from_slice(&op.flags.bits().to_le_bytes());
    Ok(BLIT_OP_LEN)
}

/// Decodes a single 16-byte [`BlitOp`] from `buf` with zero heap allocations.
#[inline]
pub fn decode_blit_op(buf: &[u8]) -> Result<BlitOp, ProtoError> {
    if buf.len() < BLIT_OP_LEN {
        return Err(ProtoError::BufferTooShort {
            expected: BLIT_OP_LEN,
            actual: buf.len(),
        });
    }
    let b = &buf[..BLIT_OP_LEN];
    Ok(BlitOp {
        src_x: u16::from_le_bytes([b[0], b[1]]),
        src_y: u16::from_le_bytes([b[2], b[3]]),
        dst_x: u16::from_le_bytes([b[4], b[5]]),
        dst_y: u16::from_le_bytes([b[6], b[7]]),
        width: u16::from_le_bytes([b[8], b[9]]),
        height: u16::from_le_bytes([b[10], b[11]]),
        surface_id: u16::from_le_bytes([b[12], b[13]]),
        flags: BlitFlags::from_bits(u16::from_le_bytes([b[14], b[15]])),
    })
}

/// Encodes a contiguous slice of [`BlitOp`] records into `buf` with zero heap allocations.
///
/// Returns the exact number of bytes written (`ops.len() * BLIT_OP_LEN`).
#[inline]
pub fn encode_blit_ops_into(ops: &[BlitOp], buf: &mut [u8]) -> Result<usize, ProtoError> {
    let needed = ops.len().saturating_mul(BLIT_OP_LEN);
    if buf.len() < needed {
        return Err(ProtoError::BufferTooShort {
            expected: needed,
            actual: buf.len(),
        });
    }
    for (idx, op) in ops.iter().enumerate() {
        let offset = idx * BLIT_OP_LEN;
        encode_blit_op_into(op, &mut buf[offset..offset + BLIT_OP_LEN])?;
    }
    Ok(needed)
}

/// Zero-allocation iterator decoding packed 16-byte [`BlitOp`] records from a payload slice.
#[derive(Debug, Clone)]
pub struct BlitOpIter<'a> {
    remaining: &'a [u8],
}

impl<'a> BlitOpIter<'a> {
    /// Creates an iterator over a packed `BlitOp` packet payload.
    ///
    /// Rejects payloads whose length is not an exact multiple of [`BLIT_OP_LEN`] (16 bytes).
    #[inline]
    pub const fn new(payload: &'a [u8]) -> Result<Self, ProtoError> {
        if !payload.len().is_multiple_of(BLIT_OP_LEN) {
            return Err(ProtoError::InvalidPayloadLength {
                actual: payload.len(),
                reason: "BlitOp payload length must be a multiple of 16 bytes",
            });
        }
        Ok(Self { remaining: payload })
    }

    /// Number of remaining [`BlitOp`] records in this payload.
    #[inline]
    pub const fn remaining_ops(&self) -> usize {
        self.remaining.len() / BLIT_OP_LEN
    }
}

impl Iterator for BlitOpIter<'_> {
    type Item = BlitOp;

    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        if self.remaining.len() < BLIT_OP_LEN {
            return None;
        }
        let (head, tail) = self.remaining.split_at(BLIT_OP_LEN);
        self.remaining = tail;
        // `head` is guaranteed to be exactly `BLIT_OP_LEN` bytes.
        decode_blit_op(head).ok()
    }

    #[inline]
    fn size_hint(&self) -> (usize, Option<usize>) {
        let n = self.remaining_ops();
        (n, Some(n))
    }
}

impl ExactSizeIterator for BlitOpIter<'_> {}

// ============================================================================
// DamageTileHeader (12 bytes)
// ============================================================================

/// Encoding format of the pixel payload following a [`DamageTileHeader`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum TileEncoding {
    /// Raw uncompressed 32-bpp BGRA8/RGBA8 pixels.
    RawPixels = 0,
    /// Lossless 4:4:4 integer `YCoCg-R` pixel stream with spatial prediction + fast entropy coding.
    YCoCgRLossless = 1,
    /// Lossless `YCoCg-R` + palette / RLE fast path for flat UI surfaces.
    YCoCgRPaletteRle = 2,
    /// Solid-color rectangle fill (payload is 4 bytes of BGRA8/RGBA8 color).
    SolidFill = 3,
    /// 4-byte reference (`[slot_u16_le, tag16_le]`) into the synchronized 1024-slot cross-frame
    /// tile history cache (`TILE_HISTORY_REF_LEN` bytes).
    HistoryRef = 4,
}

/// Exact payload length in bytes of a [`TileEncoding::HistoryRef`] damage tile.
pub const TILE_HISTORY_REF_LEN: usize = 4;

impl TileEncoding {
    /// Returns the wire discriminant byte.
    #[inline]
    pub const fn as_u8(self) -> u8 {
        self as u8
    }

    /// Parses a wire byte into a [`TileEncoding`].
    #[inline]
    pub const fn from_u8(raw: u8) -> Result<Self, ProtoError> {
        match raw {
            0 => Ok(Self::RawPixels),
            1 => Ok(Self::YCoCgRLossless),
            2 => Ok(Self::YCoCgRPaletteRle),
            3 => Ok(Self::SolidFill),
            4 => Ok(Self::HistoryRef),
            other => Err(ProtoError::UnknownTileEncoding(other)),
        }
    }
}

impl TryFrom<u8> for TileEncoding {
    type Error = ProtoError;

    #[inline]
    fn try_from(value: u8) -> Result<Self, Self::Error> {
        Self::from_u8(value)
    }
}

/// 8-bit flags carried in byte 9 of [`DamageTileHeader`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[repr(transparent)]
pub struct TileFlags(u8);

impl TileFlags {
    /// No special flags.
    pub const NONE: Self = Self(0x00);
    /// Crisp 4:4:4 settle refinement tile emitted immediately after video motion stops.
    pub const SETTLE_REFINEMENT: Self = Self(0x01);
    /// Alpha channel is uniformly `0xFF` and omitted from the encoded stream.
    pub const ALPHA_OPAQUE: Self = Self(0x02);
    /// Channel order is BGRA (when clear, channel order is RGBA).
    pub const BGR_ORDER: Self = Self(0x04);
    /// Instructs the receiver to commit the decoded tile pixels into the synchronized
    /// 1024-slot cross-frame tile history cache for future 4-byte [`TileEncoding::HistoryRef`] hits.
    pub const HISTORY_INSERT: Self = Self(0x08);

    /// Wraps a raw flags byte.
    #[inline]
    pub const fn from_bits(bits: u8) -> Self {
        Self(bits)
    }

    /// Returns the raw flags byte.
    #[inline]
    pub const fn bits(self) -> u8 {
        self.0
    }

    /// Returns `true` if all bits in `other` are set.
    #[inline]
    pub const fn contains(self, other: Self) -> bool {
        (self.0 & other.0) == other.0
    }
}

impl BitOr for TileFlags {
    type Output = Self;

    #[inline]
    fn bitor(self, rhs: Self) -> Self::Output {
        Self(self.0 | rhs.0)
    }
}

impl BitOrAssign for TileFlags {
    #[inline]
    fn bitor_assign(&mut self, rhs: Self) {
        self.0 |= rhs.0;
    }
}

impl BitAnd for TileFlags {
    type Output = Self;

    #[inline]
    fn bitand(self, rhs: Self) -> Self::Output {
        Self(self.0 & rhs.0)
    }
}

impl BitAndAssign for TileFlags {
    #[inline]
    fn bitand_assign(&mut self, rhs: Self) {
        self.0 &= rhs.0;
    }
}

/// 12-byte Little-Endian header preceding encoded pixel data in a `DamageTile` packet.
///
/// Wire layout (12 bytes):
/// - `0..2`: `x: u16` LE
/// - `2..4`: `y: u16` LE
/// - `4..6`: `width: u16` LE
/// - `6..8`: `height: u16` LE
/// - `8`: `encoding: u8` ([`TileEncoding`])
/// - `9`: `flags: u8` ([`TileFlags`])
/// - `10..12`: `payload_len: u16` LE
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(C)]
pub struct DamageTileHeader {
    /// Destination top-left X coordinate in pixels.
    pub x: u16,
    /// Destination top-left Y coordinate in pixels.
    pub y: u16,
    /// Tile width in pixels.
    pub width: u16,
    /// Tile height in pixels.
    pub height: u16,
    /// Exact byte length of the encoded tile payload immediately following this header.
    pub payload_len: u16,
    /// Pixel encoding algorithm.
    pub encoding: TileEncoding,
    /// Tile format and refinement flags.
    pub flags: TileFlags,
}

impl DamageTileHeader {
    /// Encodes this 12-byte header into `buf` with zero heap allocations.
    #[inline]
    pub fn encode_into(&self, buf: &mut [u8]) -> Result<usize, ProtoError> {
        encode_damage_tile_header_into(self, buf)
    }

    /// Decodes a 12-byte header from `buf` with zero heap allocations.
    #[inline]
    pub fn decode(buf: &[u8]) -> Result<Self, ProtoError> {
        decode_damage_tile_header(buf)
    }
}

/// Encodes a 12-byte [`DamageTileHeader`] into `buf` with zero heap allocations.
#[inline]
pub fn encode_damage_tile_header_into(
    tile: &DamageTileHeader,
    buf: &mut [u8],
) -> Result<usize, ProtoError> {
    if buf.len() < DAMAGE_TILE_HEADER_LEN {
        return Err(ProtoError::BufferTooShort {
            expected: DAMAGE_TILE_HEADER_LEN,
            actual: buf.len(),
        });
    }
    let out = &mut buf[..DAMAGE_TILE_HEADER_LEN];
    out[0..2].copy_from_slice(&tile.x.to_le_bytes());
    out[2..4].copy_from_slice(&tile.y.to_le_bytes());
    out[4..6].copy_from_slice(&tile.width.to_le_bytes());
    out[6..8].copy_from_slice(&tile.height.to_le_bytes());
    out[8] = tile.encoding.as_u8();
    out[9] = tile.flags.bits();
    out[10..12].copy_from_slice(&tile.payload_len.to_le_bytes());
    Ok(DAMAGE_TILE_HEADER_LEN)
}

/// Decodes a 12-byte [`DamageTileHeader`] from `buf` with zero heap allocations.
#[inline]
pub fn decode_damage_tile_header(buf: &[u8]) -> Result<DamageTileHeader, ProtoError> {
    if buf.len() < DAMAGE_TILE_HEADER_LEN {
        return Err(ProtoError::BufferTooShort {
            expected: DAMAGE_TILE_HEADER_LEN,
            actual: buf.len(),
        });
    }
    let b = &buf[..DAMAGE_TILE_HEADER_LEN];
    let encoding = TileEncoding::from_u8(b[8])?;
    Ok(DamageTileHeader {
        x: u16::from_le_bytes([b[0], b[1]]),
        y: u16::from_le_bytes([b[2], b[3]]),
        width: u16::from_le_bytes([b[4], b[5]]),
        height: u16::from_le_bytes([b[6], b[7]]),
        payload_len: u16::from_le_bytes([b[10], b[11]]),
        encoding,
        flags: TileFlags::from_bits(b[9]),
    })
}

// ============================================================================
// FeedbackAck (28 bytes)
// ============================================================================

/// 8-bit status flags carried in byte 3 of [`FeedbackAck`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[repr(transparent)]
pub struct FeedbackFlags(u8);

impl FeedbackFlags {
    /// No flags set.
    pub const NONE: Self = Self(0x00);
    /// `ltr_frame_id` / `ltr_slot_id` identify a verified decoded LTR reference frame.
    pub const LTR_ACK_VALID: Self = Self(0x01);
    /// Receiver experienced unrecoverable burst loss and requests LTR delta recovery from `ltr_frame_id`.
    pub const REQUEST_LTR_RECOVERY: Self = Self(0x02);
    /// Decoder has no valid reference and requests a full IDR keyframe.
    pub const REQUEST_KEYFRAME: Self = Self(0x04);
    /// One or more recent packets required Reed-Solomon FEC parity reconstruction.
    pub const FEC_RECOVERED: Self = Self(0x08);
    /// Receiver detected queueing/ECN congestion pressure.
    pub const CONGESTION_WARNING: Self = Self(0x10);

    /// Wraps raw 8-bit feedback flags.
    #[inline]
    pub const fn from_bits(bits: u8) -> Self {
        Self(bits)
    }

    /// Returns the raw 8-bit wire flags byte.
    #[inline]
    pub const fn bits(self) -> u8 {
        self.0
    }

    /// Returns `true` if all bits in `other` are set.
    #[inline]
    pub const fn contains(self, other: Self) -> bool {
        (self.0 & other.0) == other.0
    }
}

impl BitOr for FeedbackFlags {
    type Output = Self;

    #[inline]
    fn bitor(self, rhs: Self) -> Self::Output {
        Self(self.0 | rhs.0)
    }
}

impl BitOrAssign for FeedbackFlags {
    #[inline]
    fn bitor_assign(&mut self, rhs: Self) {
        self.0 |= rhs.0;
    }
}

impl BitAnd for FeedbackFlags {
    type Output = Self;

    #[inline]
    fn bitand(self, rhs: Self) -> Self::Output {
        Self(self.0 & rhs.0)
    }
}

impl BitAndAssign for FeedbackFlags {
    #[inline]
    fn bitand_assign(&mut self, rhs: Self) {
        self.0 &= rhs.0;
    }
}

/// Fixed 28-byte Little-Endian receiver congestion, SACK, and LTR acknowledgement payload.
///
/// Wire layout (28 bytes):
/// - `0..2`: `highest_packet_seq: u16` LE (anchor sequence number for `sack_bitmap`)
/// - `2`: `decode_queue_depth: u8` (frames/slices queued in receiver decode pipeline)
/// - `3`: `flags: u8` ([`FeedbackFlags`])
/// - `4..8`: `echo_capture_ts_us: u32` LE (sender `capture_ts_us` echoed from triggering packet)
/// - `8..16`: `sack_bitmap: u64` LE (bit `i` = 1 iff `highest_packet_seq - (i + 1)` received)
/// - `16..20`: `owd_gradient_us: i32` LE (filtered one-way delay gradient / queuing delta in us)
/// - `20..23`: `ltr_frame_id: u24` LE (last known-good decoded LTR frame ID, masked to `0x00FF_FFFF`)
/// - `23`: `ltr_slot_id: u8` (LTR reference pool slot index, or `0xFF` if none)
/// - `24..28`: `recv_rate_kbps: u32` LE (receiver-measured goodput in kbps)
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[repr(C)]
pub struct FeedbackAck {
    /// 64-bit selective acknowledgement bitmap covering `highest_packet_seq - 1` down to `- 64`.
    pub sack_bitmap: u64,
    /// Echoed sender `capture_ts_us` of the packet that triggered this feedback.
    pub echo_capture_ts_us: u32,
    /// Filtered one-way delay gradient / queuing delay trend in microseconds.
    pub owd_gradient_us: i32,
    /// 24-bit last verified decoded Long-Term Reference frame ID (`0..=0x00FF_FFFF`).
    pub ltr_frame_id: u32,
    /// Receiver-measured media goodput in kbps.
    pub recv_rate_kbps: u32,
    /// Highest received 16-bit `packet_seq` (bit `-1` anchor for `sack_bitmap`).
    pub highest_packet_seq: u16,
    /// Number of frames/slices currently buffered in the receiver decode queue.
    pub decode_queue_depth: u8,
    /// Receiver status / recovery flags.
    pub flags: FeedbackFlags,
    /// LTR reference slot index (`0..=15`, or `0xFF` when unset).
    pub ltr_slot_id: u8,
}

impl FeedbackAck {
    /// Marks `seq` as received relative to `self.highest_packet_seq` if within `[highest - 64, highest - 1]`.
    ///
    /// Returns `true` if `seq` fell inside the 64-packet SACK window or equals `highest_packet_seq`.
    #[inline]
    pub fn mark_received(&mut self, seq: u16) -> bool {
        if seq == self.highest_packet_seq {
            return true;
        }
        let delta = self.highest_packet_seq.wrapping_sub(seq);
        if (1..=64).contains(&delta) {
            self.sack_bitmap |= 1u64 << (delta - 1);
            true
        } else {
            false
        }
    }

    /// Queries whether `seq` is acknowledged by either `highest_packet_seq` or `sack_bitmap`.
    #[inline]
    pub const fn is_acked(&self, seq: u16) -> bool {
        if seq == self.highest_packet_seq {
            return true;
        }
        let delta = self.highest_packet_seq.wrapping_sub(seq);
        if delta >= 1 && delta <= 64 {
            ((self.sack_bitmap >> (delta - 1)) & 1) != 0
        } else {
            false
        }
    }

    /// Total number of received packets represented by `highest_packet_seq` plus `sack_bitmap` (`1..=65`).
    #[inline]
    pub const fn acked_count(&self) -> u32 {
        1 + self.sack_bitmap.count_ones()
    }

    /// Encodes this 28-byte `FeedbackAck` into `buf` with zero heap allocations.
    #[inline]
    pub fn encode_into(&self, buf: &mut [u8]) -> Result<usize, ProtoError> {
        encode_feedback_ack_into(self, buf)
    }

    /// Decodes a 28-byte `FeedbackAck` from `buf` with zero heap allocations.
    #[inline]
    pub fn decode(buf: &[u8]) -> Result<Self, ProtoError> {
        decode_feedback_ack(buf)
    }
}

/// Encodes a 28-byte [`FeedbackAck`] into `buf` with zero heap allocations.
#[inline]
pub fn encode_feedback_ack_into(ack: &FeedbackAck, buf: &mut [u8]) -> Result<usize, ProtoError> {
    if buf.len() < FEEDBACK_ACK_LEN {
        return Err(ProtoError::BufferTooShort {
            expected: FEEDBACK_ACK_LEN,
            actual: buf.len(),
        });
    }
    let ltr = (ack.ltr_frame_id & FRAME_ID_MASK).to_le_bytes();
    let out = &mut buf[..FEEDBACK_ACK_LEN];
    out[0..2].copy_from_slice(&ack.highest_packet_seq.to_le_bytes());
    out[2] = ack.decode_queue_depth;
    out[3] = ack.flags.bits();
    out[4..8].copy_from_slice(&ack.echo_capture_ts_us.to_le_bytes());
    out[8..16].copy_from_slice(&ack.sack_bitmap.to_le_bytes());
    out[16..20].copy_from_slice(&ack.owd_gradient_us.to_le_bytes());
    out[20] = ltr[0];
    out[21] = ltr[1];
    out[22] = ltr[2];
    out[23] = ack.ltr_slot_id;
    out[24..28].copy_from_slice(&ack.recv_rate_kbps.to_le_bytes());
    Ok(FEEDBACK_ACK_LEN)
}

/// Decodes a 28-byte [`FeedbackAck`] from `buf` with zero heap allocations.
#[inline]
pub fn decode_feedback_ack(buf: &[u8]) -> Result<FeedbackAck, ProtoError> {
    if buf.len() < FEEDBACK_ACK_LEN {
        return Err(ProtoError::BufferTooShort {
            expected: FEEDBACK_ACK_LEN,
            actual: buf.len(),
        });
    }
    let b = &buf[..FEEDBACK_ACK_LEN];
    Ok(FeedbackAck {
        highest_packet_seq: u16::from_le_bytes([b[0], b[1]]),
        decode_queue_depth: b[2],
        flags: FeedbackFlags::from_bits(b[3]),
        echo_capture_ts_us: u32::from_le_bytes([b[4], b[5], b[6], b[7]]),
        sack_bitmap: u64::from_le_bytes([b[8], b[9], b[10], b[11], b[12], b[13], b[14], b[15]]),
        owd_gradient_us: i32::from_le_bytes([b[16], b[17], b[18], b[19]]),
        ltr_frame_id: u32::from_le_bytes([b[20], b[21], b[22], 0]),
        ltr_slot_id: b[23],
        recv_rate_kbps: u32::from_le_bytes([b[24], b[25], b[26], b[27]]),
    })
}

// ============================================================================
// CursorShapeHeader (20 bytes)
// ============================================================================

/// Pixel format of the cursor bitmap following a [`CursorShapeHeader`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum CursorPixelFormat {
    /// 32-bpp premultiplied RGBA8 bitmap.
    Rgba8Premul = 0,
    /// 32-bpp premultiplied BGRA8 bitmap.
    Bgra8Premul = 1,
    /// 1-bpp AND/XOR monochrome mask (Windows legacy cursors).
    MonochromeMask = 2,
    /// Cache-hit activation referencing `shape_hash` (`payload_len` MUST be `0`).
    CachedReference = 3,
}

impl CursorPixelFormat {
    /// Returns the wire format byte.
    #[inline]
    pub const fn as_u8(self) -> u8 {
        self as u8
    }

    /// Parses a wire byte into a [`CursorPixelFormat`].
    #[inline]
    pub const fn from_u8(raw: u8) -> Result<Self, ProtoError> {
        match raw {
            0 => Ok(Self::Rgba8Premul),
            1 => Ok(Self::Bgra8Premul),
            2 => Ok(Self::MonochromeMask),
            3 => Ok(Self::CachedReference),
            other => Err(ProtoError::UnknownCursorFormat(other)),
        }
    }
}

impl TryFrom<u8> for CursorPixelFormat {
    type Error = ProtoError;

    #[inline]
    fn try_from(value: u8) -> Result<Self, Self::Error> {
        Self::from_u8(value)
    }
}

/// 8-bit cursor flags carried in byte 17 of [`CursorShapeHeader`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[repr(transparent)]
pub struct CursorFlags(u8);

impl CursorFlags {
    /// Cursor hidden.
    pub const NONE: Self = Self(0x00);
    /// Cursor is currently visible on the remote display.
    pub const VISIBLE: Self = Self(0x01);
    /// Bitmap is authored at 2x `HiDPI` / Retina scale.
    pub const HIDPI_2X: Self = Self(0x02);
    /// Bitmap payload is RLE-compressed.
    pub const COMPRESSED_RLE: Self = Self(0x04);

    /// Wraps raw 8-bit flags.
    #[inline]
    pub const fn from_bits(bits: u8) -> Self {
        Self(bits)
    }

    /// Returns raw 8-bit flags.
    #[inline]
    pub const fn bits(self) -> u8 {
        self.0
    }

    /// Returns `true` if all bits in `other` are set.
    #[inline]
    pub const fn contains(self, other: Self) -> bool {
        (self.0 & other.0) == other.0
    }
}

impl BitOr for CursorFlags {
    type Output = Self;

    #[inline]
    fn bitor(self, rhs: Self) -> Self::Output {
        Self(self.0 | rhs.0)
    }
}

impl BitOrAssign for CursorFlags {
    #[inline]
    fn bitor_assign(&mut self, rhs: Self) {
        self.0 |= rhs.0;
    }
}

impl BitAnd for CursorFlags {
    type Output = Self;

    #[inline]
    fn bitand(self, rhs: Self) -> Self::Output {
        Self(self.0 & rhs.0)
    }
}

impl BitAndAssign for CursorFlags {
    #[inline]
    fn bitand_assign(&mut self, rhs: Self) {
        self.0 &= rhs.0;
    }
}

/// Fixed 20-byte Little-Endian cursor shape header for hardware/overlay cursor caching.
///
/// Wire layout (20 bytes):
/// - `0..8`: `shape_hash: u64` LE (64-bit content hash for receiver LRU cursor cache)
/// - `8..10`: `width: u16` LE
/// - `10..12`: `height: u16` LE
/// - `12..14`: `hotspot_x: u16` LE
/// - `14..16`: `hotspot_y: u16` LE
/// - `16`: `format: u8` ([`CursorPixelFormat`])
/// - `17`: `flags: u8` ([`CursorFlags`])
/// - `18..20`: `payload_len: u16` LE (`0` when hidden or `CachedReference`)
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(C)]
pub struct CursorShapeHeader {
    /// Deterministic 64-bit hash identifying this cursor shape in the receiver LRU cache.
    pub shape_hash: u64,
    /// Cursor width in pixels.
    pub width: u16,
    /// Cursor height in pixels.
    pub height: u16,
    /// Hotspot X offset in pixels.
    pub hotspot_x: u16,
    /// Hotspot Y offset in pixels.
    pub hotspot_y: u16,
    /// Exact byte length of the bitmap payload immediately following this header.
    pub payload_len: u16,
    /// Pixel format of the bitmap payload.
    pub format: CursorPixelFormat,
    /// Visibility and scaling flags.
    pub flags: CursorFlags,
}

impl CursorShapeHeader {
    /// Encodes this 20-byte header into `buf` with zero heap allocations.
    #[inline]
    pub fn encode_into(&self, buf: &mut [u8]) -> Result<usize, ProtoError> {
        encode_cursor_shape_header_into(self, buf)
    }

    /// Decodes a 20-byte header from `buf` with zero heap allocations.
    #[inline]
    pub fn decode(buf: &[u8]) -> Result<Self, ProtoError> {
        decode_cursor_shape_header(buf)
    }
}

/// Encodes a 20-byte [`CursorShapeHeader`] into `buf` with zero heap allocations.
#[inline]
pub fn encode_cursor_shape_header_into(
    cursor: &CursorShapeHeader,
    buf: &mut [u8],
) -> Result<usize, ProtoError> {
    if buf.len() < CURSOR_SHAPE_HEADER_LEN {
        return Err(ProtoError::BufferTooShort {
            expected: CURSOR_SHAPE_HEADER_LEN,
            actual: buf.len(),
        });
    }
    let out = &mut buf[..CURSOR_SHAPE_HEADER_LEN];
    out[0..8].copy_from_slice(&cursor.shape_hash.to_le_bytes());
    out[8..10].copy_from_slice(&cursor.width.to_le_bytes());
    out[10..12].copy_from_slice(&cursor.height.to_le_bytes());
    out[12..14].copy_from_slice(&cursor.hotspot_x.to_le_bytes());
    out[14..16].copy_from_slice(&cursor.hotspot_y.to_le_bytes());
    out[16] = cursor.format.as_u8();
    out[17] = cursor.flags.bits();
    out[18..20].copy_from_slice(&cursor.payload_len.to_le_bytes());
    Ok(CURSOR_SHAPE_HEADER_LEN)
}

/// Decodes a 20-byte [`CursorShapeHeader`] from `buf` with zero heap allocations.
#[inline]
pub fn decode_cursor_shape_header(buf: &[u8]) -> Result<CursorShapeHeader, ProtoError> {
    if buf.len() < CURSOR_SHAPE_HEADER_LEN {
        return Err(ProtoError::BufferTooShort {
            expected: CURSOR_SHAPE_HEADER_LEN,
            actual: buf.len(),
        });
    }
    let b = &buf[..CURSOR_SHAPE_HEADER_LEN];
    let format = CursorPixelFormat::from_u8(b[16])?;
    Ok(CursorShapeHeader {
        shape_hash: u64::from_le_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]]),
        width: u16::from_le_bytes([b[8], b[9]]),
        height: u16::from_le_bytes([b[10], b[11]]),
        hotspot_x: u16::from_le_bytes([b[12], b[13]]),
        hotspot_y: u16::from_le_bytes([b[14], b[15]]),
        payload_len: u16::from_le_bytes([b[18], b[19]]),
        format,
        flags: CursorFlags::from_bits(b[17]),
    })
}

// ============================================================================
// ControlSync (16 bytes)
// ============================================================================

/// Discriminant tag byte (`buf[0]`) of a fixed 16-byte [`ControlSync`] payload.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum ControlSyncKind {
    /// Path MTU discovery probe request (optionally followed by zero-padding up to `probe_mtu`).
    MtuProbe = 0,
    /// Path MTU discovery probe acknowledgement.
    MtuProbeReply = 1,
    /// Receiver `VBlank` phase telemetry for sender capture `VsyncPll`.
    VsyncPhase = 2,
    /// Explicit LTR delta recovery or IDR keyframe request.
    LtrRequest = 3,
    /// Pause active media transmission while retaining session keys.
    Pause = 4,
    /// Resume paused media transmission.
    Resume = 5,
    /// Announce upcoming AEAD key epoch rotation.
    KeyEpochRotate = 6,
    /// Announce a mid-stream source resolution / DPI change starting at `effective_frame_id`.
    ResolutionChange = 7,
    /// Announce a hybrid video ROI rectangle (mask = 1 for hardware video, mask = 0 for sharp 4:4:4
    /// `Compositor` layer) effective at `effective_frame_id`.
    VideoRegionRect = 8,
    /// Selective negative acknowledgement (NACK) requesting retransmission of missing source
    /// symbols for an incomplete hybrid desktop block (up to 64 symbols per 16-byte packet).
    Nack = 9,
}

impl ControlSyncKind {
    /// Returns the wire discriminant byte.
    #[inline]
    pub const fn as_u8(self) -> u8 {
        self as u8
    }

    /// Parses a wire byte into a [`ControlSyncKind`].
    #[inline]
    pub const fn from_u8(raw: u8) -> Result<Self, ProtoError> {
        match raw {
            0 => Ok(Self::MtuProbe),
            1 => Ok(Self::MtuProbeReply),
            2 => Ok(Self::VsyncPhase),
            3 => Ok(Self::LtrRequest),
            4 => Ok(Self::Pause),
            5 => Ok(Self::Resume),
            6 => Ok(Self::KeyEpochRotate),
            7 => Ok(Self::ResolutionChange),
            8 => Ok(Self::VideoRegionRect),
            9 => Ok(Self::Nack),
            other => Err(ProtoError::UnknownControlSyncKind(other)),
        }
    }
}

/// Fixed 16-byte Little-Endian in-band control synchronization message.
///
/// Every variant encodes into exactly 16 bytes (`CONTROL_SYNC_LEN`):
/// - Byte `0`: `kind: u8` ([`ControlSyncKind`])
/// - Byte `1`: `subflag: u8`
/// - Bytes `2..4`: `aux_u16: u16` LE
/// - Bytes `4..8`: `param0: u32` LE
/// - Bytes `8..12`: `param1: u32` LE
/// - Bytes `12..16`: `param2: u32` LE
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ControlSync {
    /// Path MTU discovery probe (`[1200, 1452, 4096, 8952]`).
    ///
    /// Wire UDP payload may include zero-padding bytes after byte 16 to reach `probe_mtu`.
    MtuProbe {
        /// Monotonic probe correlation ID.
        probe_id: u32,
        /// Target UDP payload size being probed in bytes.
        probe_mtu: u16,
        /// `true` if testing LAN Jumbo MTU (> 1500B).
        is_jumbo: bool,
    },
    /// Reply echoing a received [`ControlSync::MtuProbe`].
    MtuProbeReply {
        /// Echoed probe correlation ID.
        probe_id: u32,
        /// Confirmed maximum UDP payload size received intact.
        acked_mtu: u16,
        /// Receiver monotonic timestamp in microseconds when probe arrived.
        rx_ts_us: u32,
    },
    /// Receiver `VBlank` phase telemetry feeding the sender's `VsyncPll`.
    VsyncPhase {
        /// Signed phase error between frame decode completion and display `VBlank` in microseconds.
        phase_error_us: i32,
        /// Receiver display refresh interval in microseconds (e.g., `8333` for 120 Hz).
        refresh_interval_us: u32,
        /// Receiver `VBlank` counter.
        vblank_seq: u32,
    },
    /// Explicit Long-Term Reference recovery or IDR fallback request.
    LtrRequest {
        /// 24-bit last verified LTR frame ID to encode delta against (masked to `0x00FF_FFFF`).
        base_ltr_frame_id: u32,
        /// LTR pool slot index (`0..=15`, or `0xFF` if forcing IDR).
        ltr_slot_id: u8,
        /// If `true`, decoder cannot reference any LTR and requires a fresh IDR keyframe.
        force_idr: bool,
        /// Optional temporary bitrate cap in kbps (`0` = keep current target).
        target_bitrate_kbps: u32,
    },
    /// Pause active media transmission (e.g., display sleep or minimized viewer).
    Pause {
        /// Application-defined pause reason code (`0` = unspecified).
        reason_code: u16,
    },
    /// Resume paused media transmission.
    Resume {
        /// Request an immediate keyframe / full desktop refresh upon resume.
        request_keyframe: bool,
        /// Active 4-bit key epoch expected on resumed packets (`0..=15`).
        resume_epoch: u8,
    },
    /// Announce upcoming 4-bit AEAD `key_epoch` rotation starting at `effective_frame_id`.
    KeyEpochRotate {
        /// Next 4-bit key epoch (`0..=15`).
        next_epoch: u8,
        /// First 24-bit `frame_id` that will be encrypted under `next_epoch`.
        effective_frame_id: u32,
    },
    /// Announce a dynamic mid-stream source resolution / DPI change starting at
    /// `effective_frame_id` so the receiver resizes its compositor cleanly without applying
    /// out-of-sync deltas across geometry boundaries.
    ResolutionChange {
        /// New source framebuffer width in pixels (`1..=65535`).
        width: u16,
        /// New source framebuffer height in pixels (`1..=65535`).
        height: u16,
        /// Source display DPI scale factor in hundredths (e.g. `100` = 1.0x, `200` = 2.0x;
        /// `0` means unchanged/unspecified).
        scale_factor_x100: u16,
        /// First 24-bit `frame_id` encoded at the new `(width, height)` geometry.
        effective_frame_id: u32,
    },
    /// Announce a sub-frame hybrid video Region-Of-Interest (ROI) rectangle so the receiver can
    /// composite hardware-decoded video strictly inside active motion regions while preserving
    /// bit-exact 4:4:4 `Compositor` pixels for surrounding static text and UI.
    VideoRegionRect {
        /// If `true`, clears previously accumulated ROI rectangles before adding this rectangle.
        reset_regions: bool,
        /// If `true`, clears all active ROI rectangles (returns to full-screen video or pure desktop).
        clear_all: bool,
        /// ROI top-left X coordinate in pixels.
        x: u16,
        /// ROI top-left Y coordinate in pixels.
        y: u16,
        /// ROI width in pixels (`0` when `clear_all == true`).
        width: u16,
        /// ROI height in pixels (`0` when `clear_all == true`).
        height: u16,
        /// Hybrid tile grid side length in pixels (e.g. `32` or `64`).
        tile_size: u16,
        /// 24-bit `frame_id` of the hardware video frame to which this ROI mask applies.
        effective_frame_id: u32,
        /// How many rectangles that frame has, so a lost one is noticed. `0` if the sender
        /// predates this field. Older receivers ignore it.
        region_count: u8,
    },
    /// Selective negative acknowledgement (NACK) requesting retransmission of missing source
    /// symbols `base_sym_idx + bit_index` for `frame_id`.
    ///
    /// Wire layout (16 bytes):
    /// - Byte `0`: `kind = 9` ([`ControlSyncKind::Nack`])
    /// - Byte `1`: `base_sym_idx: u8` (`0..MAX_FEC_DATA_K`, typically `0` or `64`)
    /// - Bytes `2..4`: reserved (`0`)
    /// - Bytes `4..8`: `frame_id: u24` LE (masked to `0x00FF_FFFF`)
    /// - Bytes `8..12`: `missing_mask_lo: u32` LE (low 32 bits of `missing_mask`)
    /// - Bytes `12..16`: `missing_mask_hi: u32` LE (high 32 bits of `missing_mask`)
    Nack {
        /// 24-bit `frame_id` of the incomplete block (masked to `0x00FF_FFFF`).
        frame_id: u32,
        /// Starting source symbol index covered by bit 0 of the 64-bit mask (`0..MAX_FEC_DATA_K`).
        base_sym_idx: u8,
        /// Low 32 bits of the 64-bit missing-symbol mask (symbols `base_sym_idx + 0..32`).
        missing_mask_lo: u32,
        /// High 32 bits of the 64-bit missing-symbol mask (symbols `base_sym_idx + 32..64`).
        missing_mask_hi: u32,
    },
}

impl ControlSync {
    /// Constructs a [`ControlSync::Nack`] from a 64-bit `missing_mask` while keeping
    /// `ControlSync` 4-byte aligned (`size_of::<ControlSync>() <= 20`).
    #[inline]
    pub const fn nack(frame_id: u32, base_sym_idx: u8, missing_mask: u64) -> Self {
        Self::Nack {
            frame_id: mask_frame_id(frame_id),
            base_sym_idx,
            missing_mask_lo: missing_mask as u32,
            missing_mask_hi: (missing_mask >> 32) as u32,
        }
    }

    /// Reassembles the 64-bit `missing_mask` when `self` is [`ControlSync::Nack`].
    #[inline]
    pub const fn nack_missing_mask(&self) -> Option<u64> {
        match *self {
            Self::Nack {
                missing_mask_lo,
                missing_mask_hi,
                ..
            } => Some((missing_mask_lo as u64) | ((missing_mask_hi as u64) << 32)),
            _ => None,
        }
    }

    /// Returns the discriminant tag for this control message.
    #[inline]
    pub const fn kind(&self) -> ControlSyncKind {
        match self {
            Self::MtuProbe { .. } => ControlSyncKind::MtuProbe,
            Self::MtuProbeReply { .. } => ControlSyncKind::MtuProbeReply,
            Self::VsyncPhase { .. } => ControlSyncKind::VsyncPhase,
            Self::LtrRequest { .. } => ControlSyncKind::LtrRequest,
            Self::Pause { .. } => ControlSyncKind::Pause,
            Self::Resume { .. } => ControlSyncKind::Resume,
            Self::KeyEpochRotate { .. } => ControlSyncKind::KeyEpochRotate,
            Self::ResolutionChange { .. } => ControlSyncKind::ResolutionChange,
            Self::VideoRegionRect { .. } => ControlSyncKind::VideoRegionRect,
            Self::Nack { .. } => ControlSyncKind::Nack,
        }
    }

    /// Encodes this 16-byte control sync message into `buf` with zero heap allocations.
    #[inline]
    pub fn encode_into(&self, buf: &mut [u8]) -> Result<usize, ProtoError> {
        encode_control_sync_into(self, buf)
    }

    /// Decodes a 16-byte control sync message from `buf` with zero heap allocations.
    #[inline]
    pub fn decode(buf: &[u8]) -> Result<Self, ProtoError> {
        decode_control_sync(buf)
    }
}

#[inline]
#[allow(clippy::too_many_lines)]
const fn control_sync_to_fields(
    msg: &ControlSync,
) -> Result<(u8, u8, u16, u32, u32, u32), ProtoError> {
    match *msg {
        ControlSync::MtuProbe {
            probe_id,
            probe_mtu,
            is_jumbo,
        } => Ok((
            ControlSyncKind::MtuProbe.as_u8(),
            is_jumbo as u8,
            probe_mtu,
            probe_id,
            0,
            0,
        )),
        ControlSync::MtuProbeReply {
            probe_id,
            acked_mtu,
            rx_ts_us,
        } => Ok((
            ControlSyncKind::MtuProbeReply.as_u8(),
            0,
            acked_mtu,
            probe_id,
            rx_ts_us,
            0,
        )),
        ControlSync::VsyncPhase {
            phase_error_us,
            refresh_interval_us,
            vblank_seq,
        } => Ok((
            ControlSyncKind::VsyncPhase.as_u8(),
            0,
            0,
            phase_error_us.cast_unsigned(),
            refresh_interval_us,
            vblank_seq,
        )),
        ControlSync::LtrRequest {
            base_ltr_frame_id,
            ltr_slot_id,
            force_idr,
            target_bitrate_kbps,
        } => Ok((
            ControlSyncKind::LtrRequest.as_u8(),
            force_idr as u8,
            ltr_slot_id as u16,
            mask_frame_id(base_ltr_frame_id),
            target_bitrate_kbps,
            0,
        )),
        ControlSync::Pause { reason_code } => {
            Ok((ControlSyncKind::Pause.as_u8(), 0, reason_code, 0, 0, 0))
        }
        ControlSync::Resume {
            request_keyframe,
            resume_epoch,
        } => {
            if resume_epoch > MAX_KEY_EPOCH {
                return Err(ProtoError::FieldOutOfRange {
                    field: "resume_epoch",
                    value: resume_epoch as u32,
                    max: MAX_KEY_EPOCH as u32,
                });
            }
            Ok((
                ControlSyncKind::Resume.as_u8(),
                request_keyframe as u8,
                resume_epoch as u16,
                0,
                0,
                0,
            ))
        }
        ControlSync::KeyEpochRotate {
            next_epoch,
            effective_frame_id,
        } => {
            if next_epoch > MAX_KEY_EPOCH {
                return Err(ProtoError::FieldOutOfRange {
                    field: "next_epoch",
                    value: next_epoch as u32,
                    max: MAX_KEY_EPOCH as u32,
                });
            }
            Ok((
                ControlSyncKind::KeyEpochRotate.as_u8(),
                next_epoch,
                0,
                mask_frame_id(effective_frame_id),
                0,
                0,
            ))
        }
        ControlSync::ResolutionChange {
            width,
            height,
            scale_factor_x100,
            effective_frame_id,
        } => {
            if width == 0 {
                return Err(ProtoError::FieldOutOfRange {
                    field: "width",
                    value: 0,
                    max: u16::MAX as u32,
                });
            }
            if height == 0 {
                return Err(ProtoError::FieldOutOfRange {
                    field: "height",
                    value: 0,
                    max: u16::MAX as u32,
                });
            }
            Ok((
                ControlSyncKind::ResolutionChange.as_u8(),
                0,
                scale_factor_x100,
                width as u32,
                height as u32,
                mask_frame_id(effective_frame_id),
            ))
        }
        ControlSync::VideoRegionRect {
            reset_regions,
            clear_all,
            x,
            y,
            width,
            height,
            tile_size,
            effective_frame_id,
            region_count,
        } => {
            let subflag = (reset_regions as u8) | ((clear_all as u8) << 1);
            let p0 = (y as u32) | ((width as u32) << 16);
            let p1 = (height as u32) | ((tile_size as u32) << 16);
            Ok((
                ControlSyncKind::VideoRegionRect.as_u8(),
                subflag,
                x,
                p0,
                p1,
                mask_frame_id(effective_frame_id) | ((region_count as u32) << 24),
            ))
        }
        ControlSync::Nack {
            frame_id,
            base_sym_idx,
            missing_mask_lo,
            missing_mask_hi,
        } => {
            if base_sym_idx >= MAX_FEC_DATA_K {
                return Err(ProtoError::FieldOutOfRange {
                    field: "base_sym_idx",
                    value: base_sym_idx as u32,
                    max: (MAX_FEC_DATA_K - 1) as u32,
                });
            }
            Ok((
                ControlSyncKind::Nack.as_u8(),
                base_sym_idx,
                0,
                mask_frame_id(frame_id),
                missing_mask_lo,
                missing_mask_hi,
            ))
        }
    }
}

/// Encodes a fixed 16-byte [`ControlSync`] payload into `buf` with zero heap allocations.
#[inline]
pub fn encode_control_sync_into(msg: &ControlSync, buf: &mut [u8]) -> Result<usize, ProtoError> {
    if buf.len() < CONTROL_SYNC_LEN {
        return Err(ProtoError::BufferTooShort {
            expected: CONTROL_SYNC_LEN,
            actual: buf.len(),
        });
    }

    let (kind, subflag, aux_u16, p0, p1, p2) = control_sync_to_fields(msg)?;

    let out = &mut buf[..CONTROL_SYNC_LEN];
    out[0] = kind;
    out[1] = subflag;
    out[2..4].copy_from_slice(&aux_u16.to_le_bytes());
    out[4..8].copy_from_slice(&p0.to_le_bytes());
    out[8..12].copy_from_slice(&p1.to_le_bytes());
    out[12..16].copy_from_slice(&p2.to_le_bytes());
    Ok(CONTROL_SYNC_LEN)
}

#[inline]
const fn decode_bool_byte(raw: u8, field: &'static str) -> Result<bool, ProtoError> {
    match raw {
        0 => Ok(false),
        1 => Ok(true),
        other => Err(ProtoError::InvalidBooleanByte {
            field,
            value: other,
        }),
    }
}

/// Decodes a fixed 16-byte [`ControlSync`] payload from `buf` with zero heap allocations.
#[inline]
#[allow(clippy::too_many_lines)]
pub fn decode_control_sync(buf: &[u8]) -> Result<ControlSync, ProtoError> {
    if buf.len() < CONTROL_SYNC_LEN {
        return Err(ProtoError::BufferTooShort {
            expected: CONTROL_SYNC_LEN,
            actual: buf.len(),
        });
    }
    let b = &buf[..CONTROL_SYNC_LEN];
    let kind = ControlSyncKind::from_u8(b[0])?;
    let subflag = b[1];
    let aux_u16 = u16::from_le_bytes([b[2], b[3]]);
    let p0 = u32::from_le_bytes([b[4], b[5], b[6], b[7]]);
    let p1 = u32::from_le_bytes([b[8], b[9], b[10], b[11]]);
    let p2 = u32::from_le_bytes([b[12], b[13], b[14], b[15]]);

    match kind {
        ControlSyncKind::MtuProbe => Ok(ControlSync::MtuProbe {
            probe_id: p0,
            probe_mtu: aux_u16,
            is_jumbo: decode_bool_byte(subflag, "is_jumbo")?,
        }),
        ControlSyncKind::MtuProbeReply => Ok(ControlSync::MtuProbeReply {
            probe_id: p0,
            acked_mtu: aux_u16,
            rx_ts_us: p1,
        }),
        ControlSyncKind::VsyncPhase => Ok(ControlSync::VsyncPhase {
            phase_error_us: p0.cast_signed(),
            refresh_interval_us: p1,
            vblank_seq: p2,
        }),
        ControlSyncKind::LtrRequest => {
            if aux_u16 > u16::from(u8::MAX) {
                return Err(ProtoError::FieldOutOfRange {
                    field: "ltr_slot_id",
                    value: u32::from(aux_u16),
                    max: u32::from(u8::MAX),
                });
            }
            Ok(ControlSync::LtrRequest {
                base_ltr_frame_id: mask_frame_id(p0),
                ltr_slot_id: aux_u16 as u8,
                force_idr: decode_bool_byte(subflag, "force_idr")?,
                target_bitrate_kbps: p1,
            })
        }
        ControlSyncKind::Pause => Ok(ControlSync::Pause {
            reason_code: aux_u16,
        }),
        ControlSyncKind::Resume => {
            if aux_u16 > u16::from(MAX_KEY_EPOCH) {
                return Err(ProtoError::FieldOutOfRange {
                    field: "resume_epoch",
                    value: u32::from(aux_u16),
                    max: u32::from(MAX_KEY_EPOCH),
                });
            }
            Ok(ControlSync::Resume {
                request_keyframe: decode_bool_byte(subflag, "request_keyframe")?,
                resume_epoch: aux_u16 as u8,
            })
        }
        ControlSyncKind::KeyEpochRotate => {
            if subflag > MAX_KEY_EPOCH {
                return Err(ProtoError::FieldOutOfRange {
                    field: "next_epoch",
                    value: u32::from(subflag),
                    max: u32::from(MAX_KEY_EPOCH),
                });
            }
            Ok(ControlSync::KeyEpochRotate {
                next_epoch: subflag,
                effective_frame_id: mask_frame_id(p0),
            })
        }
        ControlSyncKind::ResolutionChange => {
            if p0 == 0 || p0 > u32::from(u16::MAX) {
                return Err(ProtoError::FieldOutOfRange {
                    field: "width",
                    value: p0,
                    max: u32::from(u16::MAX),
                });
            }
            if p1 == 0 || p1 > u32::from(u16::MAX) {
                return Err(ProtoError::FieldOutOfRange {
                    field: "height",
                    value: p1,
                    max: u32::from(u16::MAX),
                });
            }
            Ok(ControlSync::ResolutionChange {
                width: p0 as u16,
                height: p1 as u16,
                scale_factor_x100: aux_u16,
                effective_frame_id: mask_frame_id(p2),
            })
        }
        ControlSyncKind::VideoRegionRect => {
            if (subflag & !0x03) != 0 {
                return Err(ProtoError::FieldOutOfRange {
                    field: "video_region_flags",
                    value: u32::from(subflag),
                    max: 0x03,
                });
            }
            Ok(ControlSync::VideoRegionRect {
                reset_regions: (subflag & 0x01) != 0,
                clear_all: (subflag & 0x02) != 0,
                x: aux_u16,
                y: (p0 & 0xFFFF) as u16,
                width: (p0 >> 16) as u16,
                height: (p1 & 0xFFFF) as u16,
                tile_size: (p1 >> 16) as u16,
                effective_frame_id: mask_frame_id(p2),
                region_count: (p2 >> 24) as u8,
            })
        }
        ControlSyncKind::Nack => {
            if subflag >= MAX_FEC_DATA_K {
                return Err(ProtoError::FieldOutOfRange {
                    field: "base_sym_idx",
                    value: u32::from(subflag),
                    max: u32::from(MAX_FEC_DATA_K - 1),
                });
            }
            Ok(ControlSync::Nack {
                frame_id: mask_frame_id(p0),
                base_sym_idx: subflag,
                missing_mask_lo: p1,
                missing_mask_hi: p2,
            })
        }
    }
}

// ============================================================================
// FEC Symbol Length Prefix (2 bytes)
// ============================================================================

/// Encodes the 2-byte LE valid-data length prefix for a source symbol inside an FEC block.
///
/// When `parity_m > 0` or `data_k > 1`, each source symbol begins with this 2-byte prefix
/// followed by `valid_len` data bytes and zero-padding up to the uniform FEC symbol size `S`,
/// guaranteeing exact byte-length recovery on any erasure pattern.
#[inline]
pub fn encode_fec_symbol_len_into(valid_len: u16, buf: &mut [u8]) -> Result<usize, ProtoError> {
    if buf.len() < FEC_SYMBOL_PREFIX_LEN {
        return Err(ProtoError::BufferTooShort {
            expected: FEC_SYMBOL_PREFIX_LEN,
            actual: buf.len(),
        });
    }
    buf[0..2].copy_from_slice(&valid_len.to_le_bytes());
    Ok(FEC_SYMBOL_PREFIX_LEN)
}

/// Decodes the 2-byte LE valid-data length prefix from a recovered or received FEC source symbol.
///
/// Validates that `valid_len <= buf.len() - FEC_SYMBOL_PREFIX_LEN`.
#[inline]
pub fn decode_fec_symbol_len(buf: &[u8]) -> Result<u16, ProtoError> {
    if buf.len() < FEC_SYMBOL_PREFIX_LEN {
        return Err(ProtoError::BufferTooShort {
            expected: FEC_SYMBOL_PREFIX_LEN,
            actual: buf.len(),
        });
    }
    let len = u16::from_le_bytes([buf[0], buf[1]]);
    let max_payload = buf.len() - FEC_SYMBOL_PREFIX_LEN;
    if usize::from(len) > max_payload {
        return Err(ProtoError::InvalidPayloadLength {
            actual: usize::from(len),
            reason: "FEC symbol valid_len exceeds symbol buffer",
        });
    }
    Ok(len)
}

// ============================================================================
// CursorPacket (Move: 16 bytes | Shape: 20-byte header + borrowed payload)
// ============================================================================

/// Discriminant tag byte (`buf[0]`) distinguishing [`CursorPacket`] variants inside
/// `PacketType::CursorShape`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum CursorPacketKind {
    /// Fixed 16-byte compact cursor position / visibility update (`CURSOR_MOVE_LEN = 16`).
    Move = 0,
    /// Cursor shape definition with 20-byte header (`CURSOR_SHAPE_HDR_LEN = 20`) + bitmap bytes.
    Shape = 1,
}

impl CursorPacketKind {
    /// Returns the wire tag byte (`0` or `1`).
    #[inline]
    pub const fn as_u8(self) -> u8 {
        self as u8
    }

    /// Parses a wire tag byte into a [`CursorPacketKind`].
    #[inline]
    pub const fn from_u8(raw: u8) -> Result<Self, ProtoError> {
        match raw {
            0 => Ok(Self::Move),
            1 => Ok(Self::Shape),
            other => Err(ProtoError::UnknownCursorPacketKind(other)),
        }
    }
}

impl TryFrom<u8> for CursorPacketKind {
    type Error = ProtoError;

    #[inline]
    fn try_from(value: u8) -> Result<Self, Self::Error> {
        Self::from_u8(value)
    }
}

/// Zero-allocation Little-Endian wire representation of a decoupled hardware cursor packet
/// carried in `PacketType::CursorShape`.
///
/// Wire layouts (all multi-byte fields naturally aligned):
/// - `Move` (`CURSOR_MOVE_LEN = 16` bytes):
///   - `0`: `kind: u8 = 0`
///   - `1`: `visible: u8` (`0` = false, `1` = true)
///   - `2..4`: `reserved: u16 = 0` LE
///   - `4..6`: `x: i16` LE
///   - `6..8`: `y: i16` LE
///   - `8..16`: `shape_id: u64` LE
/// - `Shape` (`CURSOR_SHAPE_HDR_LEN = 20` bytes + `compressed_bgra.len()`):
///   - `0`: `kind: u8 = 1`
///   - `1`: `flags: u8 = 0` (reserved)
///   - `2..4`: `payload_len: u16` LE (`compressed_bgra.len()`)
///   - `4..6`: `width: u16` LE
///   - `6..8`: `height: u16` LE
///   - `8..16`: `shape_id: u64` LE
///   - `16..18`: `hotspot_x: u16` LE
///   - `18..20`: `hotspot_y: u16` LE
///   - `20..20 + payload_len`: `compressed_bgra` bytes
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CursorPacket<'a> {
    /// Fixed 16-byte compact cursor motion and visibility update (zero screen bytes).
    Move {
        /// Cursor display X coordinate in pixels (signed for negative multi-monitor origins).
        x: i16,
        /// Cursor display Y coordinate in pixels (signed for negative multi-monitor origins).
        y: i16,
        /// `true` if the cursor is currently visible.
        visible: bool,
        /// 64-bit deterministic hash identifying the active shape in the receiver LRU cache.
        shape_id: u64,
    },
    /// Cursor bitmap definition sent on receiver LRU shape-cache miss.
    Shape {
        /// 64-bit deterministic hash identifying this cursor shape.
        shape_id: u64,
        /// Cursor width in pixels.
        width: u16,
        /// Cursor height in pixels.
        height: u16,
        /// Cursor hotspot X offset in pixels.
        hotspot_x: u16,
        /// Cursor hotspot Y offset in pixels.
        hotspot_y: u16,
        /// Borrowed compressed (or raw) BGRA8 cursor bitmap payload.
        compressed_bgra: &'a [u8],
    },
}

impl CursorPacket<'_> {
    /// Returns the wire discriminant tag for this cursor packet.
    #[inline]
    pub const fn kind(&self) -> CursorPacketKind {
        match self {
            Self::Move { .. } => CursorPacketKind::Move,
            Self::Shape { .. } => CursorPacketKind::Shape,
        }
    }

    /// Returns the exact encoded wire byte length of this cursor packet.
    #[inline]
    pub const fn encoded_len(&self) -> usize {
        match self {
            Self::Move { .. } => CURSOR_MOVE_LEN,
            Self::Shape {
                compressed_bgra, ..
            } => CURSOR_SHAPE_HDR_LEN + compressed_bgra.len(),
        }
    }

    /// Encodes this [`CursorPacket`] directly into `buf` with zero heap allocations.
    #[inline]
    pub fn encode_into(&self, buf: &mut [u8]) -> Result<usize, ProtoError> {
        encode_cursor_packet_into(self, buf)
    }
}

impl<'a> CursorPacket<'a> {
    /// Decodes a [`CursorPacket`] borrowing any shape bitmap slice directly from `buf`
    /// with zero heap allocations.
    #[inline]
    pub fn decode(buf: &'a [u8]) -> Result<Self, ProtoError> {
        decode_cursor_packet(buf)
    }
}

/// Encodes a [`CursorPacket`] into `buf` with **zero heap allocations**.
///
/// Returns `Ok(CURSOR_MOVE_LEN)` for `Move` or `Ok(CURSOR_SHAPE_HDR_LEN + compressed_bgra.len())`
/// for `Shape`.
#[inline]
pub fn encode_cursor_packet_into(
    packet: &CursorPacket<'_>,
    buf: &mut [u8],
) -> Result<usize, ProtoError> {
    match *packet {
        CursorPacket::Move {
            x,
            y,
            visible,
            shape_id,
        } => {
            if buf.len() < CURSOR_MOVE_LEN {
                return Err(ProtoError::BufferTooShort {
                    expected: CURSOR_MOVE_LEN,
                    actual: buf.len(),
                });
            }
            let out = &mut buf[..CURSOR_MOVE_LEN];
            out[0] = CursorPacketKind::Move.as_u8();
            out[1] = u8::from(visible);
            out[2..4].copy_from_slice(&0u16.to_le_bytes());
            out[4..6].copy_from_slice(&x.to_le_bytes());
            out[6..8].copy_from_slice(&y.to_le_bytes());
            out[8..16].copy_from_slice(&shape_id.to_le_bytes());
            Ok(CURSOR_MOVE_LEN)
        }
        CursorPacket::Shape {
            shape_id,
            width,
            height,
            hotspot_x,
            hotspot_y,
            compressed_bgra,
        } => {
            let Ok(payload_len) = u16::try_from(compressed_bgra.len()) else {
                return Err(ProtoError::FieldOutOfRange {
                    field: "compressed_bgra_len",
                    value: u32::try_from(compressed_bgra.len()).unwrap_or(u32::MAX),
                    max: u32::from(u16::MAX),
                });
            };
            let total = CURSOR_SHAPE_HDR_LEN + compressed_bgra.len();
            if buf.len() < total {
                return Err(ProtoError::BufferTooShort {
                    expected: total,
                    actual: buf.len(),
                });
            }
            let out = &mut buf[..total];
            out[0] = CursorPacketKind::Shape.as_u8();
            out[1] = 0;
            out[2..4].copy_from_slice(&payload_len.to_le_bytes());
            out[4..6].copy_from_slice(&width.to_le_bytes());
            out[6..8].copy_from_slice(&height.to_le_bytes());
            out[8..16].copy_from_slice(&shape_id.to_le_bytes());
            out[16..18].copy_from_slice(&hotspot_x.to_le_bytes());
            out[18..20].copy_from_slice(&hotspot_y.to_le_bytes());
            out[CURSOR_SHAPE_HDR_LEN..total].copy_from_slice(compressed_bgra);
            Ok(total)
        }
    }
}

/// Decodes a [`CursorPacket`] directly from `buf` with **zero heap allocations**.
///
/// For `CursorPacket::Shape`, `compressed_bgra` borrows directly from `buf[20..20 + payload_len]`.
#[inline]
pub fn decode_cursor_packet(buf: &[u8]) -> Result<CursorPacket<'_>, ProtoError> {
    if buf.is_empty() {
        return Err(ProtoError::BufferTooShort {
            expected: CURSOR_MOVE_LEN,
            actual: 0,
        });
    }
    match CursorPacketKind::from_u8(buf[0])? {
        CursorPacketKind::Move => {
            if buf.len() < CURSOR_MOVE_LEN {
                return Err(ProtoError::BufferTooShort {
                    expected: CURSOR_MOVE_LEN,
                    actual: buf.len(),
                });
            }
            let b = &buf[..CURSOR_MOVE_LEN];
            let visible = decode_bool_byte(b[1], "visible")?;
            Ok(CursorPacket::Move {
                x: i16::from_le_bytes([b[4], b[5]]),
                y: i16::from_le_bytes([b[6], b[7]]),
                visible,
                shape_id: u64::from_le_bytes([
                    b[8], b[9], b[10], b[11], b[12], b[13], b[14], b[15],
                ]),
            })
        }
        CursorPacketKind::Shape => {
            if buf.len() < CURSOR_SHAPE_HDR_LEN {
                return Err(ProtoError::BufferTooShort {
                    expected: CURSOR_SHAPE_HDR_LEN,
                    actual: buf.len(),
                });
            }
            let payload_len = usize::from(u16::from_le_bytes([buf[2], buf[3]]));
            let total = CURSOR_SHAPE_HDR_LEN + payload_len;
            if buf.len() < total {
                return Err(ProtoError::BufferTooShort {
                    expected: total,
                    actual: buf.len(),
                });
            }
            let b = &buf[..CURSOR_SHAPE_HDR_LEN];
            Ok(CursorPacket::Shape {
                shape_id: u64::from_le_bytes([
                    b[8], b[9], b[10], b[11], b[12], b[13], b[14], b[15],
                ]),
                width: u16::from_le_bytes([b[4], b[5]]),
                height: u16::from_le_bytes([b[6], b[7]]),
                hotspot_x: u16::from_le_bytes([b[16], b[17]]),
                hotspot_y: u16::from_le_bytes([b[18], b[19]]),
                compressed_bgra: &buf[CURSOR_SHAPE_HDR_LEN..total],
            })
        }
    }
}

// ============================================================================
// AudioFrameHeader (12 bytes)
// ============================================================================

/// Wire audio payload codec tag carried in byte `0` of [`AudioFrameHeader`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum AudioCodecTag {
    /// Uncompressed 16-bit Little-Endian interleaved signed PCM (`0`).
    Pcm16 = AUDIO_CODEC_PCM16,
    /// Low-latency 4:1 IMA-ADPCM with zero lookahead (`1`).
    ImaAdpcm = AUDIO_CODEC_IMA_ADPCM,
    /// Opus low-latency compressed audio (`2`).
    Opus = AUDIO_CODEC_OPUS,
}

impl AudioCodecTag {
    /// Returns the wire codec discriminant byte (`0..=2`).
    #[inline]
    pub const fn as_u8(self) -> u8 {
        self as u8
    }

    /// Parses a wire codec discriminant byte into an [`AudioCodecTag`].
    #[inline]
    pub const fn from_u8(raw: u8) -> Result<Self, ProtoError> {
        match raw {
            AUDIO_CODEC_PCM16 => Ok(Self::Pcm16),
            AUDIO_CODEC_IMA_ADPCM => Ok(Self::ImaAdpcm),
            AUDIO_CODEC_OPUS => Ok(Self::Opus),
            other => Err(ProtoError::UnknownAudioCodec(other)),
        }
    }
}

impl TryFrom<u8> for AudioCodecTag {
    type Error = ProtoError;

    #[inline]
    fn try_from(value: u8) -> Result<Self, Self::Error> {
        Self::from_u8(value)
    }
}

/// Fixed 12-byte Little-Endian audio sub-header carried at the start of `PacketType::AudioFrame`
/// payloads (`AUDIO_FRAME_HDR_LEN = 12`).
///
/// Wire layout (12 bytes, all multi-byte fields naturally aligned):
/// - `0`: `codec_tag: u8` (`0 = Pcm16`, `1 = ImaAdpcm`, `2 = Opus`)
/// - `1`: `channels: u8` (`1` = mono, `2` = stereo)
/// - `2`: `sample_rate_khz: u8` (e.g., `48` for 48 kHz)
/// - `3`: `flags: u8` (`AUDIO_FLAG_*` bitmask)
/// - `4..6`: `frame_samples: u16` LE (per-channel samples: `120` for 2.5 ms / `240` for 5 ms)
/// - `6..8`: `seq: u16` LE (wrapping audio frame sequence number)
/// - `8..12`: `capture_ts_us: u32` LE (monotonic microsecond capture timestamp for A/V sync)
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(C)]
pub struct AudioFrameHeader {
    /// Monotonic microsecond capture timestamp shared with video for A/V sync.
    pub capture_ts_us: u32,
    /// Per-channel sample count in this frame (`120` for 2.5 ms / `240` for 5 ms at 48 kHz).
    pub frame_samples: u16,
    /// Wrapping 16-bit audio frame sequence number for jitter-buffer ordering and PLC.
    pub seq: u16,
    /// Wire audio codec discriminant (`0 = Pcm16`, `1 = ImaAdpcm`, `2 = Opus`).
    pub codec_tag: u8,
    /// Audio channel count (`1` = mono, `2` = stereo).
    pub channels: u8,
    /// Sample rate in kHz (e.g., `48` for 48 kHz).
    pub sample_rate_khz: u8,
    /// Audio frame status/concealment flags (`AUDIO_FLAG_*`).
    pub flags: u8,
}

impl AudioFrameHeader {
    /// Creates a new [`AudioFrameHeader`] from a typed [`AudioCodecTag`].
    #[inline]
    pub const fn new(
        codec: AudioCodecTag,
        channels: u8,
        sample_rate_khz: u8,
        frame_samples: u16,
        flags: u8,
        seq: u16,
        capture_ts_us: u32,
    ) -> Self {
        Self {
            capture_ts_us,
            frame_samples,
            seq,
            codec_tag: codec.as_u8(),
            channels,
            sample_rate_khz,
            flags,
        }
    }

    /// Parses `self.codec_tag` into a typed [`AudioCodecTag`].
    #[inline]
    pub const fn codec(&self) -> Result<AudioCodecTag, ProtoError> {
        AudioCodecTag::from_u8(self.codec_tag)
    }

    /// Encodes this 12-byte [`AudioFrameHeader`] into `buf` with zero heap allocations.
    #[inline]
    pub fn encode_into(&self, buf: &mut [u8]) -> Result<usize, ProtoError> {
        encode_audio_frame_header_into(self, buf)
    }

    /// Decodes a 12-byte [`AudioFrameHeader`] from `buf` with zero heap allocations.
    #[inline]
    pub fn decode(buf: &[u8]) -> Result<Self, ProtoError> {
        decode_audio_frame_header(buf)
    }
}

/// Encodes a fixed 12-byte [`AudioFrameHeader`] into `buf` with **zero heap allocations**.
///
/// Validates `hdr.codec_tag` against [`AudioCodecTag`] (`0..=2`).
#[inline]
pub fn encode_audio_frame_header_into(
    hdr: &AudioFrameHeader,
    buf: &mut [u8],
) -> Result<usize, ProtoError> {
    if buf.len() < AUDIO_FRAME_HDR_LEN {
        return Err(ProtoError::BufferTooShort {
            expected: AUDIO_FRAME_HDR_LEN,
            actual: buf.len(),
        });
    }
    let _ = AudioCodecTag::from_u8(hdr.codec_tag)?;
    let out = &mut buf[..AUDIO_FRAME_HDR_LEN];
    out[0] = hdr.codec_tag;
    out[1] = hdr.channels;
    out[2] = hdr.sample_rate_khz;
    out[3] = hdr.flags;
    out[4..6].copy_from_slice(&hdr.frame_samples.to_le_bytes());
    out[6..8].copy_from_slice(&hdr.seq.to_le_bytes());
    out[8..12].copy_from_slice(&hdr.capture_ts_us.to_le_bytes());
    Ok(AUDIO_FRAME_HDR_LEN)
}

/// Decodes a fixed 12-byte [`AudioFrameHeader`] from `buf` with **zero heap allocations**.
///
/// Rejects buffers shorter than 12 bytes and unrecognized `codec_tag` values (`>= 3`).
#[inline]
pub fn decode_audio_frame_header(buf: &[u8]) -> Result<AudioFrameHeader, ProtoError> {
    if buf.len() < AUDIO_FRAME_HDR_LEN {
        return Err(ProtoError::BufferTooShort {
            expected: AUDIO_FRAME_HDR_LEN,
            actual: buf.len(),
        });
    }
    let b = &buf[..AUDIO_FRAME_HDR_LEN];
    let _ = AudioCodecTag::from_u8(b[0])?;
    Ok(AudioFrameHeader {
        capture_ts_us: u32::from_le_bytes([b[8], b[9], b[10], b[11]]),
        frame_samples: u16::from_le_bytes([b[4], b[5]]),
        seq: u16::from_le_bytes([b[6], b[7]]),
        codec_tag: b[0],
        channels: b[1],
        sample_rate_khz: b[2],
        flags: b[3],
    })
}

/// Encodes the 6-byte Audio RED subheader (`primary_len`, `prev_len`, `prev_frame_samples`) into
/// `buf` with zero heap allocations.
#[inline]
pub fn encode_audio_red_subhdr_into(
    primary_len: u16,
    prev_len: u16,
    prev_frame_samples: u16,
    buf: &mut [u8],
) -> Result<usize, ProtoError> {
    if buf.len() < AUDIO_RED_SUBHDR_LEN {
        return Err(ProtoError::BufferTooShort {
            expected: AUDIO_RED_SUBHDR_LEN,
            actual: buf.len(),
        });
    }
    buf[0..2].copy_from_slice(&primary_len.to_le_bytes());
    buf[2..4].copy_from_slice(&prev_len.to_le_bytes());
    buf[4..6].copy_from_slice(&prev_frame_samples.to_le_bytes());
    Ok(AUDIO_RED_SUBHDR_LEN)
}

/// Decodes the 6-byte Audio RED subheader returning `(primary_len, prev_len, prev_frame_samples)`.
#[inline]
pub fn decode_audio_red_subhdr(buf: &[u8]) -> Result<(u16, u16, u16), ProtoError> {
    if buf.len() < AUDIO_RED_SUBHDR_LEN {
        return Err(ProtoError::BufferTooShort {
            expected: AUDIO_RED_SUBHDR_LEN,
            actual: buf.len(),
        });
    }
    Ok((
        u16::from_le_bytes([buf[0], buf[1]]),
        u16::from_le_bytes([buf[2], buf[3]]),
        u16::from_le_bytes([buf[4], buf[5]]),
    ))
}
