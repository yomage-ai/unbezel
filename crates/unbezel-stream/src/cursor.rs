//! Decoupled hardware cursor separation wire framing, fast 32-bit pixel RLE codec,
//! and sender-side LRU cursor shape cache.
//!
//! Uses exact Little-Endian wire layouts matching `unbezel-stream-proto` (`PacketType::CursorShape`):
//! - `CursorPacket::Move`: fixed **16 bytes** (`CURSOR_MOVE_LEN`) carrying `(x, y, visible, shape_id)`
//!   with **0 screen pixel bytes**.
//! - `CursorPacket::Shape`: **20-byte** header (`CURSOR_SHAPE_HDR_LEN`) + RLE-compressed BGRA bitmap,
//!   transmitted only on sender LRU shape cache misses.

use unbezel_stream_hybrid::compositor::CursorShape;

use crate::error::{StreamError, StreamResult};

/// Fixed wire byte length of a [`CursorPacket::Move`] payload (`16` bytes).
pub const CURSOR_MOVE_LEN: usize = 16;

/// Fixed wire header byte length of a [`CursorPacket::Shape`] payload (`20` bytes).
pub const CURSOR_SHAPE_HDR_LEN: usize = 20;

/// Wire discriminant byte for [`CursorPacket::Move`].
pub const CURSOR_KIND_MOVE: u8 = 0;

/// Wire discriminant byte for [`CursorPacket::Shape`].
pub const CURSOR_KIND_SHAPE: u8 = 1;

/// Default LRU cache capacity matching `unbezel_stream_hybrid::compositor::Compositor`.
pub const DEFAULT_CURSOR_CACHE_CAPACITY: usize = 32;

/// Maximum cursor width or height in pixels (`256x256`).
pub const MAX_CURSOR_DIM: u16 = 256;

/// Inner compression tag byte inside `compressed_bgra[0]`: raw uncompressed BGRA pixels.
const CURSOR_COMPRESS_RAW: u8 = 0x00;
/// Inner compression tag byte inside `compressed_bgra[0]`: 32-bit pixel RLE.
const CURSOR_COMPRESS_RLE: u8 = 0x01;

/// Zero-allocation borrowed wire view of a decoded `PacketType::CursorShape` payload.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CursorPacket<'a> {
    /// Fixed 16-byte compact cursor position/visibility update (0 screen bytes).
    Move {
        /// Cursor X coordinate in framebuffer pixels.
        x: i16,
        /// Cursor Y coordinate in framebuffer pixels.
        y: i16,
        /// Whether the cursor is visible.
        visible: bool,
        /// Active 64-bit cursor shape cache ID (`0` if unchanged / unspecified).
        shape_id: u64,
    },
    /// 20-byte cursor shape header + compressed 32-bpp BGRA bitmap payload.
    Shape {
        /// Deterministic 64-bit cursor shape hash ID.
        shape_id: u64,
        /// Cursor bitmap width in pixels.
        width: u16,
        /// Cursor bitmap height in pixels.
        height: u16,
        /// Hotspot X offset in pixels.
        hotspot_x: u16,
        /// Hotspot Y offset in pixels.
        hotspot_y: u16,
        /// Compressed BGRA payload (`compressed_bgra.len() <= u16::MAX`).
        compressed_bgra: &'a [u8],
    },
}

/// Encodes a fixed 16-byte [`CursorPacket::Move`] directly into `buf` with zero heap allocations.
///
/// Exact Little-Endian layout (`CURSOR_MOVE_LEN = 16`):
/// - `[0]` `kind = 0`
/// - `[1]` `visible` (`0` or `1`)
/// - `[2..4]` `reserved = 0`
/// - `[4..6]` `x: i16` LE
/// - `[6..8]` `y: i16` LE
/// - `[8..16]` `shape_id: u64` LE
#[inline]
pub fn encode_cursor_move_into(
    x: i16,
    y: i16,
    visible: bool,
    shape_id: u64,
    buf: &mut [u8],
) -> StreamResult<usize> {
    if buf.len() < CURSOR_MOVE_LEN {
        return Err(StreamError::InvalidConfig(
            "buffer shorter than 16-byte CursorPacket::Move",
        ));
    }
    let out = &mut buf[..CURSOR_MOVE_LEN];
    out[0] = CURSOR_KIND_MOVE;
    out[1] = u8::from(visible);
    out[2] = 0;
    out[3] = 0;
    out[4..6].copy_from_slice(&x.to_le_bytes());
    out[6..8].copy_from_slice(&y.to_le_bytes());
    out[8..16].copy_from_slice(&shape_id.to_le_bytes());
    Ok(CURSOR_MOVE_LEN)
}

/// Validates cursor dimensions (`1..=256`) and exact `width * height * 4` BGRA byte length.
#[inline]
pub fn validate_cursor_shape(shape: &CursorShape) -> StreamResult<()> {
    if shape.width == 0
        || shape.height == 0
        || shape.width > MAX_CURSOR_DIM
        || shape.height > MAX_CURSOR_DIM
    {
        return Err(StreamError::InvalidConfig(
            "cursor shape dimensions must be in 1..=256",
        ));
    }
    let expected_bytes = usize::from(shape.width) * usize::from(shape.height) * 4;
    if shape.pixels.len() != expected_bytes {
        return Err(StreamError::InvalidConfig(
            "cursor shape pixel buffer length does not match width * height * 4",
        ));
    }
    Ok(())
}

/// Encodes a 20-byte [`CursorPacket::Shape`] header + `compressed_bgra` into `dst` (reusing
/// `dst`'s existing capacity for zero steady-state allocations).
///
/// Exact Little-Endian header layout (`CURSOR_SHAPE_HDR_LEN = 20`):
/// - `[0]` `kind = 1`
/// - `[1]` `flags = 0`
/// - `[2..4]` `payload_len: u16` LE
/// - `[4..6]` `width: u16` LE
/// - `[6..8]` `height: u16` LE
/// - `[8..16]` `shape_id: u64` LE
/// - `[16..18]` `hotspot_x: u16` LE
/// - `[18..20]` `hotspot_y: u16` LE
/// - `[20..20+payload_len]` `compressed_bgra`
pub fn encode_cursor_shape_into(
    shape: &CursorShape,
    compressed_bgra: &[u8],
    dst: &mut Vec<u8>,
) -> StreamResult<usize> {
    validate_cursor_shape(shape)?;
    let payload_len = u16::try_from(compressed_bgra.len())
        .map_err(|_| StreamError::InvalidConfig("compressed cursor bitmap exceeds 65535 bytes"))?;
    let total = CURSOR_SHAPE_HDR_LEN + compressed_bgra.len();
    dst.clear();
    dst.resize(CURSOR_SHAPE_HDR_LEN, 0);
    dst[0] = CURSOR_KIND_SHAPE;
    dst[1] = 0;
    dst[2..4].copy_from_slice(&payload_len.to_le_bytes());
    dst[4..6].copy_from_slice(&shape.width.to_le_bytes());
    dst[6..8].copy_from_slice(&shape.height.to_le_bytes());
    dst[8..16].copy_from_slice(&shape.shape_id.to_le_bytes());
    dst[16..18].copy_from_slice(&shape.hotspot_x.to_le_bytes());
    dst[18..20].copy_from_slice(&shape.hotspot_y.to_le_bytes());
    dst.extend_from_slice(compressed_bgra);
    Ok(total)
}

/// Decodes a [`CursorPacket`] directly from a wire payload slice with zero heap allocations.
pub fn decode_cursor_packet(buf: &[u8]) -> StreamResult<CursorPacket<'_>> {
    if buf.is_empty() {
        return Err(StreamError::CorruptPayload("empty CursorPacket payload"));
    }
    match buf[0] {
        CURSOR_KIND_MOVE => {
            if buf.len() < CURSOR_MOVE_LEN {
                return Err(StreamError::CorruptPayload("truncated CursorPacket::Move"));
            }
            let visible = match buf[1] {
                0 => false,
                1 => true,
                _ => {
                    return Err(StreamError::CorruptPayload(
                        "invalid boolean byte in CursorPacket::Move.visible",
                    ));
                }
            };
            let x = i16::from_le_bytes([buf[4], buf[5]]);
            let y = i16::from_le_bytes([buf[6], buf[7]]);
            let shape_id = u64::from_le_bytes([
                buf[8], buf[9], buf[10], buf[11], buf[12], buf[13], buf[14], buf[15],
            ]);
            Ok(CursorPacket::Move {
                x,
                y,
                visible,
                shape_id,
            })
        }
        CURSOR_KIND_SHAPE => {
            if buf.len() < CURSOR_SHAPE_HDR_LEN {
                return Err(StreamError::CorruptPayload(
                    "truncated CursorPacket::Shape header",
                ));
            }
            let payload_len = usize::from(u16::from_le_bytes([buf[2], buf[3]]));
            let width = u16::from_le_bytes([buf[4], buf[5]]);
            let height = u16::from_le_bytes([buf[6], buf[7]]);
            let shape_id = u64::from_le_bytes([
                buf[8], buf[9], buf[10], buf[11], buf[12], buf[13], buf[14], buf[15],
            ]);
            let hotspot_x = u16::from_le_bytes([buf[16], buf[17]]);
            let hotspot_y = u16::from_le_bytes([buf[18], buf[19]]);
            if width == 0 || height == 0 || width > MAX_CURSOR_DIM || height > MAX_CURSOR_DIM {
                return Err(StreamError::CorruptPayload(
                    "CursorPacket::Shape dimensions out of range",
                ));
            }
            let end = CURSOR_SHAPE_HDR_LEN + payload_len;
            if buf.len() < end {
                return Err(StreamError::CorruptPayload(
                    "truncated CursorPacket::Shape compressed_bgra",
                ));
            }
            Ok(CursorPacket::Shape {
                shape_id,
                width,
                height,
                hotspot_x,
                hotspot_y,
                compressed_bgra: &buf[CURSOR_SHAPE_HDR_LEN..end],
            })
        }
        _ => Err(StreamError::CorruptPayload("unknown CursorPacket kind")),
    }
}

/// Compresses a 32-bpp BGRA cursor bitmap into `out` using fast 4-byte pixel RLE (falling back
/// cleanly to raw mode if RLE does not shrink the bitmap). Reuses `out` capacity.
pub fn compress_cursor_bgra_into(pixels: &[u8], out: &mut Vec<u8>) -> StreamResult<usize> {
    if !pixels.len().is_multiple_of(4) || pixels.is_empty() {
        return Err(StreamError::InvalidConfig(
            "cursor bitmap length must be a non-empty multiple of 4 bytes",
        ));
    }
    let (px, _) = pixels.as_chunks::<4>();
    out.clear();
    out.push(CURSOR_COMPRESS_RLE);

    let mut i = 0usize;
    while i < px.len() {
        let cur = px[i];
        let mut run = 1usize;
        while i + run < px.len() && run < 128 && px[i + run] == cur {
            run += 1;
        }
        if run >= 2 {
            out.push(0x80 | ((run - 1) as u8));
            out.extend_from_slice(&cur);
            i += run;
        } else {
            let lit_start = i;
            let mut lit = 0usize;
            while i < px.len() && lit < 128 {
                if i + 1 < px.len() && px[i] == px[i + 1] {
                    break;
                }
                i += 1;
                lit += 1;
            }
            out.push((lit - 1) as u8);
            for p in &px[lit_start..lit_start + lit] {
                out.extend_from_slice(p);
            }
        }
    }

    // Fall back to raw mode if RLE expanded an incompressible random cursor.
    if out.len() > pixels.len() {
        out.clear();
        out.push(CURSOR_COMPRESS_RAW);
        out.extend_from_slice(pixels);
    }
    Ok(out.len())
}

/// Decompresses a cursor bitmap produced by [`compress_cursor_bgra_into`] into `out`,
/// strictly validating the exact `width * height * 4` byte length.
pub fn decompress_cursor_bgra_into(
    compressed: &[u8],
    width: u16,
    height: u16,
    out: &mut Vec<u8>,
) -> StreamResult<()> {
    let expected = usize::from(width) * usize::from(height) * 4;
    if compressed.is_empty() || expected == 0 {
        return Err(StreamError::CorruptPayload("empty cursor bitmap payload"));
    }
    out.clear();
    out.reserve(expected.saturating_sub(out.capacity()));

    match compressed[0] {
        CURSOR_COMPRESS_RAW => {
            let raw = &compressed[1..];
            if raw.len() != expected {
                return Err(StreamError::CorruptPayload(
                    "raw cursor bitmap byte length mismatch",
                ));
            }
            out.extend_from_slice(raw);
            Ok(())
        }
        CURSOR_COMPRESS_RLE => {
            let mut pos = 1usize;
            while pos < compressed.len() {
                let token = compressed[pos];
                pos += 1;
                let count = usize::from(token & 0x7F) + 1;
                let add_bytes = count * 4;
                if out.len().saturating_add(add_bytes) > expected {
                    return Err(StreamError::CorruptPayload(
                        "cursor RLE bitmap overflows declared dimensions",
                    ));
                }
                if (token & 0x80) != 0 {
                    if pos + 4 > compressed.len() {
                        return Err(StreamError::CorruptPayload("truncated cursor RLE run"));
                    }
                    let px = &compressed[pos..pos + 4];
                    pos += 4;
                    for _ in 0..count {
                        out.extend_from_slice(px);
                    }
                } else {
                    if pos + add_bytes > compressed.len() {
                        return Err(StreamError::CorruptPayload(
                            "truncated cursor RLE literal run",
                        ));
                    }
                    out.extend_from_slice(&compressed[pos..pos + add_bytes]);
                    pos += add_bytes;
                }
            }
            if out.len() != expected {
                return Err(StreamError::CorruptPayload(
                    "cursor RLE bitmap shorter than declared dimensions",
                ));
            }
            Ok(())
        }
        _ => Err(StreamError::CorruptPayload(
            "unknown cursor bitmap compression mode",
        )),
    }
}

/// Summary returned by [`crate::UspSender::send_cursor_move`] and
/// [`crate::UspSender::send_cursor_shape`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct SendCursorReport {
    /// 64-bit cursor shape hash ID.
    pub shape_id: u64,
    /// `true` if a wire packet was transmitted (`false` when suppressed by LRU cache hit).
    pub sent: bool,
    /// `true` if `shape_id` was already present in the sender's mirror of the receiver LRU cache.
    pub cache_hit: bool,
    /// Plaintext wire payload bytes transmitted (`16` for Move, `0` on shape cache hit).
    pub payload_bytes: usize,
    /// Total encrypted wire bytes transmitted (`0` on shape cache hit).
    pub wire_bytes: usize,
}

/// Pre-allocated sender-side LRU tracker mirroring the receiver's cursor shape cache.
///
/// Guarantees cursor shape bitmaps are transmitted **only on LRU cache misses** with zero
/// steady-state heap allocations.
#[derive(Debug, Clone)]
pub struct CursorSenderCache {
    capacity: usize,
    entries: Vec<(u64, u64)>, // (last_used_tick, shape_id)
    tick: u64,
    hits: u64,
    misses: u64,
}

impl Default for CursorSenderCache {
    fn default() -> Self {
        Self::new(DEFAULT_CURSOR_CACHE_CAPACITY)
    }
}

impl CursorSenderCache {
    /// Creates a fixed-capacity LRU tracker sized to match the receiver's `CursorCache`.
    pub fn new(capacity: usize) -> Self {
        let cap = capacity.max(1);
        Self {
            capacity: cap,
            entries: Vec::with_capacity(cap),
            tick: 0,
            hits: 0,
            misses: 0,
        }
    }

    /// Maximum cached cursor shape IDs.
    #[inline]
    pub const fn capacity(&self) -> usize {
        self.capacity
    }

    /// Current cached shape ID count.
    #[inline]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Returns `true` if empty.
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Cumulative LRU cache hits (suppressed redundant shape uploads).
    #[inline]
    pub const fn hits(&self) -> u64 {
        self.hits
    }

    /// Cumulative LRU cache misses (triggered shape uploads).
    #[inline]
    pub const fn misses(&self) -> u64 {
        self.misses
    }

    /// Returns `true` if `shape_id` is currently tracked as cached on the receiver.
    #[inline]
    pub fn contains(&self, shape_id: u64) -> bool {
        self.entries.iter().any(|&(_, id)| id == shape_id)
    }

    /// Clears all cached shape IDs without freeing capacity.
    #[inline]
    pub fn clear(&mut self) {
        self.entries.clear();
    }

    /// Checks whether `shape_id` is cached without inserting on a miss.
    ///
    /// On a **cache hit**, refreshes `shape_id`'s LRU timestamp, increments `hits`, and returns
    /// `true`. On a **cache miss**, leaves the cache untouched and returns `false` so callers can
    /// validate/encode/transmit first and commit via [`Self::insert_miss`] only on success.
    pub fn touch_if_present(&mut self, shape_id: u64) -> bool {
        if let Some(entry) = self.entries.iter_mut().find(|(_, id)| *id == shape_id) {
            self.tick = self.tick.wrapping_add(1);
            entry.0 = self.tick;
            self.hits += 1;
            return true;
        }
        false
    }

    /// Commits a previously missed `shape_id` into the LRU cache after successful transmission,
    /// evicting the least-recently-used entry if at capacity.
    pub fn insert_miss(&mut self, shape_id: u64) {
        self.tick = self.tick.wrapping_add(1);
        let tick = self.tick;
        self.misses += 1;
        if let Some(entry) = self.entries.iter_mut().find(|(_, id)| *id == shape_id) {
            entry.0 = tick;
            return;
        }
        if self.entries.len() >= self.capacity
            && let Some((lru_idx, _)) = self
                .entries
                .iter()
                .enumerate()
                .min_by_key(|(_, (last_used, _))| *last_used)
        {
            self.entries[lru_idx] = (tick, shape_id);
            return;
        }
        self.entries.push((tick, shape_id));
    }

    /// Looks up `shape_id`:
    /// - Returns `true` on **cache hit** (updates LRU tick, caller transmits 0 shape bytes).
    /// - Returns `false` on **cache miss** (inserts `shape_id`, evicting the LRU entry if full;
    ///   caller transmits the shape bitmap over `PacketType::CursorShape`).
    pub fn check_or_insert(&mut self, shape_id: u64) -> bool {
        if self.touch_if_present(shape_id) {
            return true;
        }
        self.insert_miss(shape_id);
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cursor_move_exact_16b_le_roundtrip() {
        let mut buf = [0xFFu8; CURSOR_MOVE_LEN];
        let written = encode_cursor_move_into(-120, 1440, true, 0x0123_4567_89AB_CDEF, &mut buf)
            .expect("encode move");
        assert_eq!(written, 16);
        // Verify exact byte offsets aligned with `proto-v2`.
        assert_eq!(buf[0], 0);
        assert_eq!(buf[1], 1);
        assert_eq!([buf[2], buf[3]], [0, 0]);
        assert_eq!(i16::from_le_bytes([buf[4], buf[5]]), -120);
        assert_eq!(i16::from_le_bytes([buf[6], buf[7]]), 1440);
        assert_eq!(
            u64::from_le_bytes(buf[8..16].try_into().unwrap()),
            0x0123_4567_89AB_CDEF
        );

        assert_eq!(
            decode_cursor_packet(&buf).unwrap(),
            CursorPacket::Move {
                x: -120,
                y: 1440,
                visible: true,
                shape_id: 0x0123_4567_89AB_CDEF,
            }
        );

        // Reject invalid visible byte > 1.
        buf[1] = 2;
        assert!(decode_cursor_packet(&buf).is_err());
    }

    #[test]
    fn cursor_shape_rle_compression_and_20b_header_roundtrip() {
        // Typical 32x32 arrow cursor (mostly transparent with crisp white/black outline).
        let mut pixels = vec![0u8; 32 * 32 * 4];
        for y in 0..20usize {
            for x in 0..=y.min(12) {
                let off = (y * 32 + x) * 4;
                let border = x == 0 || x == y.min(12) || y == 19;
                pixels[off..off + 4].copy_from_slice(if border {
                    &[0, 0, 0, 255]
                } else {
                    &[255, 255, 255, 255]
                });
            }
        }
        let shape = CursorShape::new(32, 32, 1, 1, pixels.clone()).unwrap();
        let mut compressed = Vec::new();
        let comp_len = compress_cursor_bgra_into(&shape.pixels, &mut compressed).unwrap();
        // Transparent-heavy 4096 B cursor compresses well below 1 Ethernet MTU!
        assert!(
            comp_len < 600,
            "expected strong RLE compression on 32x32 cursor, got {comp_len} B"
        );

        let mut wire = Vec::new();
        let wire_len = encode_cursor_shape_into(&shape, &compressed, &mut wire).unwrap();
        assert_eq!(wire_len, CURSOR_SHAPE_HDR_LEN + comp_len);
        assert_eq!(wire[0], CURSOR_KIND_SHAPE);
        assert_eq!(wire[1], 0);
        assert_eq!(u16::from_le_bytes([wire[2], wire[3]]) as usize, comp_len);
        assert_eq!(u16::from_le_bytes([wire[4], wire[5]]), 32);
        assert_eq!(u16::from_le_bytes([wire[6], wire[7]]), 32);
        assert_eq!(
            u64::from_le_bytes(wire[8..16].try_into().unwrap()),
            shape.shape_id
        );
        assert_eq!(u16::from_le_bytes([wire[16], wire[17]]), 1);
        assert_eq!(u16::from_le_bytes([wire[18], wire[19]]), 1);

        let decoded = decode_cursor_packet(&wire).unwrap();
        let CursorPacket::Shape {
            shape_id,
            width,
            height,
            hotspot_x,
            hotspot_y,
            compressed_bgra,
        } = decoded
        else {
            panic!("expected CursorPacket::Shape");
        };
        assert_eq!(shape_id, shape.shape_id);
        assert_eq!((width, height, hotspot_x, hotspot_y), (32, 32, 1, 1));

        let mut restored = Vec::new();
        decompress_cursor_bgra_into(compressed_bgra, width, height, &mut restored).unwrap();
        assert_eq!(restored, pixels);
    }

    #[test]
    fn cursor_sender_lru_cache_evicts_oldest_and_suppresses_hits() {
        let mut cache = CursorSenderCache::new(2);
        assert!(!cache.check_or_insert(10)); // miss -> insert 10
        assert!(!cache.check_or_insert(20)); // miss -> insert 20
        assert!(cache.check_or_insert(10)); // hit -> refreshes 10, 20 is now LRU
        assert!(!cache.check_or_insert(30)); // miss -> evicts 20!
        assert!(cache.contains(10));
        assert!(cache.contains(30));
        assert!(!cache.contains(20));
        assert_eq!(cache.hits(), 1);
        assert_eq!(cache.misses(), 3);
    }

    #[test]
    fn encode_cursor_shape_rejects_mismatched_pixel_length() {
        let malformed = CursorShape {
            shape_id: 0xDEAD_BEEF,
            width: 16,
            height: 16,
            hotspot_x: 0,
            hotspot_y: 0,
            // Non-empty multiple of 4, but far shorter than 16 * 16 * 4 = 1024 bytes.
            pixels: vec![0xFFu8; 16],
        };
        let mut wire = Vec::new();
        assert!(encode_cursor_shape_into(&malformed, &[0x00, 1, 2, 3, 4], &mut wire).is_err());
    }
}
