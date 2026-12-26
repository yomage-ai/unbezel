//! Ultra-fast Lossless 4:4:4 `YCoCg-R` Micro-Tile Codec.
//!
//! Features:
//! - Exact bit-for-bit reversible Malvar-Sullivan integer `RGB <-> YCoCg-R` lifting transform
//!   (8-bit `Y`, 9-bit signed `Co`/`Cg`, 8-bit `A`).
//! - Adaptive tile modes in the `YCoCg-R` domain:
//!   - `SolidYCoCgR`: constant-color tiles in 7 bytes.
//!   - `PaletteYCoCgR`: crisp UI/text/code tiles (`<= 64` colors) stored with YCoCg-R palette +
//!     bit-packed (1/2/4/8 bpp) RLE+LZ indices.
//!   - `PredictiveYCoCgR`: continuous-tone, anti-aliased text, gradients, and photos using
//!     planar `Y, Co, Cg, A` + adaptive `None`/`Left`/`Up`/`Paeth` spatial prediction +
//!     fast RLE+LZ77 entropy coding.
//! - Zero heap allocations on steady-state encode & decode using caller-provided
//!   `TileCodecScratch` and reusable output `Vec<u8>`.

use thiserror::Error;
pub use unbezel_stream_proto::{TileEncoding, TileFlags};

use crate::tile::{BYTES_PER_PIXEL, FrameView, PixelFormat, Rect};

/// Wire header for an encoded lossless `DamageTile` (exact 12 bytes little-endian,
/// byte-identical to `unbezel_stream_proto::DamageTileHeader` and RFC §4.4).
///
/// Layout:
/// - `0..2`: `x: u16` LE
/// - `2..4`: `y: u16` LE
/// - `4..6`: `width: u16` LE
/// - `6..8`: `height: u16` LE
/// - `8`: `encoding: u8` ([`TileEncoding`])
/// - `9`: `flags: u8` ([`TileFlags`])
/// - `10..12`: `payload_len: u16` LE
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct DamageTileHeader {
    /// Destination X coordinate in pixels.
    pub x: u16,
    /// Destination Y coordinate in pixels.
    pub y: u16,
    /// Tile width in pixels.
    pub width: u16,
    /// Tile height in pixels.
    pub height: u16,
    /// Pixel encoding algorithm carried in wire byte 8.
    pub encoding: TileEncoding,
    /// Format and settle-refinement flags carried in wire byte 9.
    pub flags: TileFlags,
    /// Exact byte length of the encoded payload immediately following this header (`u16` LE).
    pub payload_len: u16,
}

impl DamageTileHeader {
    /// Exact little-endian wire size in bytes.
    pub const WIRE_SIZE: usize = 12;

    /// Creates a new `DamageTileHeader`.
    #[inline]
    pub const fn new(
        x: u16,
        y: u16,
        width: u16,
        height: u16,
        encoding: TileEncoding,
        flags: TileFlags,
        payload_len: u16,
    ) -> Self {
        Self {
            x,
            y,
            width,
            height,
            encoding,
            flags,
            payload_len,
        }
    }

    /// Encodes the 12-byte header into `dst` with zero allocations.
    #[inline]
    pub fn encode_into(&self, dst: &mut [u8; Self::WIRE_SIZE]) {
        dst[0..2].copy_from_slice(&self.x.to_le_bytes());
        dst[2..4].copy_from_slice(&self.y.to_le_bytes());
        dst[4..6].copy_from_slice(&self.width.to_le_bytes());
        dst[6..8].copy_from_slice(&self.height.to_le_bytes());
        dst[8] = self.encoding.as_u8();
        dst[9] = self.flags.bits();
        dst[10..12].copy_from_slice(&self.payload_len.to_le_bytes());
    }

    /// Decodes a 12-byte header from `src`, validating byte 8 (`TileEncoding`).
    #[inline]
    pub const fn decode_from(src: &[u8; Self::WIRE_SIZE]) -> Result<Self, CodecError> {
        let Ok(encoding) = TileEncoding::from_u8(src[8]) else {
            return Err(CodecError::UnknownEncoding(src[8]));
        };
        Ok(Self {
            x: u16::from_le_bytes([src[0], src[1]]),
            y: u16::from_le_bytes([src[2], src[3]]),
            width: u16::from_le_bytes([src[4], src[5]]),
            height: u16::from_le_bytes([src[6], src[7]]),
            encoding,
            flags: TileFlags::from_bits(src[9]),
            payload_len: u16::from_le_bytes([src[10], src[11]]),
        })
    }

    /// Returns the destination rectangle described by this header.
    #[inline]
    pub const fn rect(&self) -> Rect {
        Rect::new(
            self.x as u32,
            self.y as u32,
            self.width as u32,
            self.height as u32,
        )
    }
}

impl From<DamageTileHeader> for unbezel_stream_proto::DamageTileHeader {
    #[inline]
    fn from(h: DamageTileHeader) -> Self {
        Self {
            x: h.x,
            y: h.y,
            width: h.width,
            height: h.height,
            payload_len: h.payload_len,
            encoding: h.encoding,
            flags: h.flags,
        }
    }
}

impl From<&DamageTileHeader> for unbezel_stream_proto::DamageTileHeader {
    #[inline]
    fn from(h: &DamageTileHeader) -> Self {
        Self::from(*h)
    }
}

impl From<unbezel_stream_proto::DamageTileHeader> for DamageTileHeader {
    #[inline]
    fn from(h: unbezel_stream_proto::DamageTileHeader) -> Self {
        Self {
            x: h.x,
            y: h.y,
            width: h.width,
            height: h.height,
            encoding: h.encoding,
            flags: h.flags,
            payload_len: h.payload_len,
        }
    }
}

/// Errors produced by `TileCodec`.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum CodecError {
    /// Tile rectangle is empty or out of bounds for the framebuffer.
    #[error("tile rect {rect:?} is invalid or out of bounds for {fb_w}x{fb_h}")]
    OutOfBounds { rect: Rect, fb_w: u32, fb_h: u32 },
    /// Encoded bitstream is truncated, malformed, or violates bounds.
    #[error("corrupt damage tile stream: {0}")]
    CorruptStream(&'static str),
    /// Destination framebuffer slice is too small for the declared stride and height.
    #[error("destination buffer too small")]
    DestinationTooSmall,
    /// Wire header carried an unrecognized `TileEncoding` discriminant in byte 8.
    #[error("unknown damage tile encoding byte: {0}")]
    UnknownEncoding(u8),
    /// Encoded tile payload exceeded the 16-bit wire `payload_len` ceiling (`65,535` bytes).
    #[error("encoded tile payload length {actual} exceeds maximum {max} bytes")]
    PayloadTooLarge { actual: usize, max: usize },
}

/// Spatial predictor used for planar `PredictiveYCoCgR` encoding.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum Predictor {
    /// No prediction (`pred = 0`).
    None = 0,
    /// Horizontal left-neighbor prediction.
    Left = 1,
    /// Vertical top-neighbor prediction.
    Up = 2,
    /// Paeth predictor (`left`, `up`, `up_left`).
    Paeth = 3,
}

impl Predictor {
    #[inline]
    const fn from_u8(v: u8) -> Option<Self> {
        match v {
            0 => Some(Self::None),
            1 => Some(Self::Left),
            2 => Some(Self::Up),
            3 => Some(Self::Paeth),
            _ => None,
        }
    }
}

/// Encoding strategy selector for `TileCodec`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum CodecModePreference {
    /// Automatically choose `SolidYCoCgR`, `PaletteYCoCgR` (`<= 64` colors), or `PredictiveYCoCgR`.
    #[default]
    Auto,
    /// Always use `PredictiveYCoCgR` (useful for testing and benchmarking the predictive pipeline).
    ForcePredictiveYCoCgR,
}

/// Exact reversible integer `RGB -> YCoCg-R` lifting transform (Malvar & Sullivan).
///
/// Output ranges:
/// - `y`: `0..=255` (`u8`)
/// - `co`: `-255..=255` (9-bit signed in `i16`)
/// - `cg`: `-255..=255` (9-bit signed in `i16`)
#[inline]
pub const fn rgb_to_ycocg_r(red: u8, green: u8, blue: u8) -> (u8, i16, i16) {
    let r16 = red as i16;
    let g16 = green as i16;
    let b16 = blue as i16;
    let co = r16 - b16;
    let tmp = b16 + (co >> 1);
    let cg = g16 - tmp;
    let luma = tmp + (cg >> 1);
    (luma as u8, co, cg)
}

/// Exact inverse integer `YCoCg-R -> RGB` lifting transform.
///
/// Recovers the original `(r, g, b)` bit-for-bit identically for all `256^3` triples.
#[inline]
pub const fn ycocg_r_to_rgb(luma: u8, co: i16, cg: i16) -> (u8, u8, u8) {
    let tmp = (luma as i16) - (cg >> 1);
    let green = cg + tmp;
    let blue = tmp - (co >> 1);
    let red = blue + co;
    (red as u8, green as u8, blue as u8)
}

/// Paeth predictor for 8-bit unsigned samples.
#[inline]
pub const fn paeth_u8(a: u8, b: u8, c: u8) -> u8 {
    let a32 = a as i32;
    let b32 = b as i32;
    let c32 = c as i32;
    let p = a32 + b32 - c32;
    let pa = (p - a32).abs();
    let pb = (p - b32).abs();
    let pc = (p - c32).abs();
    if pa <= pb && pa <= pc {
        a
    } else if pb <= pc {
        b
    } else {
        c
    }
}

/// Paeth predictor for 9-bit signed `Co`/`Cg` samples in `[-255, +255]`.
#[inline]
pub const fn paeth_i16(a: i16, b: i16, c: i16) -> i16 {
    let a32 = a as i32;
    let b32 = b as i32;
    let c32 = c as i32;
    let p = a32 + b32 - c32;
    let pa = (p - a32).abs();
    let pb = (p - b32).abs();
    let pc = (p - c32).abs();
    if pa <= pb && pa <= pc {
        a
    } else if pb <= pc {
        b
    } else {
        c
    }
}

/// Packs one `(y, co, cg, a)` `YCoCg-R` color into 5 compact bytes.
#[inline]
const fn pack_ycocg_pixel(y: u8, co: i16, cg: i16, a: u8) -> [u8; 5] {
    let co_u = (co + 256) as u16; // 1..=511
    let cg_u = (cg + 256) as u16; // 1..=511
    let hi = (((co_u >> 8) & 1) | (((cg_u >> 8) & 1) << 1)) as u8;
    [y, a, (co_u & 0xFF) as u8, (cg_u & 0xFF) as u8, hi]
}

/// Unpacks a 5-byte `YCoCg-R` pixel, returning `None` if `co`/`cg` are out of range.
#[inline]
const fn unpack_ycocg_pixel(bytes: [u8; 5]) -> Option<(u8, i16, i16, u8)> {
    let y = bytes[0];
    let a = bytes[1];
    let co_u = (bytes[2] as u16) | (((bytes[4] & 1) as u16) << 8);
    let cg_u = (bytes[3] as u16) | ((((bytes[4] >> 1) & 1) as u16) << 8);
    let co = co_u.cast_signed() - 256;
    let cg = cg_u.cast_signed() - 256;
    if co < -255 || co > 255 || cg < -255 || cg > 255 {
        return None;
    }
    Some((y, co, cg, a))
}

const MODE_PALETTE_YCOCGR: u8 = 1;
const MODE_PREDICTIVE_YCOCGR: u8 = 2;

const PLANE_CONSTANT: u8 = 0;
const PLANE_RAW: u8 = 1;
const PLANE_LZ: u8 = 2;

const LZ_HASH_BITS: usize = 12;
const LZ_HASH_SIZE: usize = 1 << LZ_HASH_BITS;
const LZ_HASH_MASK: usize = LZ_HASH_SIZE - 1;
const MAX_PALETTE_COLORS: usize = 64;

/// Reusable scratch memory for zero-allocation steady-state tile encoding and decoding.
#[derive(Debug, Clone)]
pub struct TileCodecScratch {
    y_plane: Vec<u8>,
    co_plane: Vec<i16>,
    cg_plane: Vec<i16>,
    a_plane: Vec<u8>,
    residual_buf: Vec<u8>,
    compressed_buf: Vec<u8>,
    index_buf: Vec<u8>,
    packed_buf: Vec<u8>,
    lz_hash_pos: Vec<u32>,
    lz_hash_epoch: Vec<u32>,
    lz_epoch: u32,
}

impl Default for TileCodecScratch {
    fn default() -> Self {
        Self::with_max_pixels(65_536)
    }
}

impl TileCodecScratch {
    /// Pre-allocates scratch buffers for tiles up to `max_pixels` pixels (e.g. `65_536`).
    pub fn with_max_pixels(max_pixels: usize) -> Self {
        let cap = max_pixels.max(4096);
        Self {
            y_plane: Vec::with_capacity(cap),
            co_plane: Vec::with_capacity(cap),
            cg_plane: Vec::with_capacity(cap),
            a_plane: Vec::with_capacity(cap),
            residual_buf: Vec::with_capacity(cap.saturating_mul(2)),
            compressed_buf: Vec::with_capacity(cap.saturating_mul(2) + 64),
            index_buf: Vec::with_capacity(cap),
            packed_buf: Vec::with_capacity(cap),
            lz_hash_pos: vec![0u32; LZ_HASH_SIZE],
            lz_hash_epoch: vec![0u32; LZ_HASH_SIZE],
            lz_epoch: 1,
        }
    }
}

/// Stateless lossless 4:4:4 `YCoCg-R` micro-tile codec.
#[derive(Debug, Clone, Copy, Default)]
pub struct TileCodec {
    mode: CodecModePreference,
}

impl TileCodec {
    /// Creates a `TileCodec` with default `Auto` mode selection.
    #[inline]
    pub const fn new() -> Self {
        Self {
            mode: CodecModePreference::Auto,
        }
    }

    /// Creates a `TileCodec` with an explicit encoding strategy preference.
    #[inline]
    pub const fn with_preference(mode: CodecModePreference) -> Self {
        Self { mode }
    }

    /// Encodes `rect` from `frame` losslessly into `out_payload` (cleared before writing)
    /// using `scratch` with zero steady-state heap allocations.
    pub fn encode_tile(
        &self,
        frame: FrameView<'_>,
        rect: Rect,
        scratch: &mut TileCodecScratch,
        out_payload: &mut Vec<u8>,
    ) -> Result<DamageTileHeader, CodecError> {
        self.encode_tile_with_flags(frame, rect, TileFlags::NONE, scratch, out_payload)
    }

    /// Encodes `rect` from `frame` losslessly with additional wire [`TileFlags`]
    /// (such as [`TileFlags::SETTLE_REFINEMENT`]).
    pub fn encode_tile_with_flags(
        &self,
        frame: FrameView<'_>,
        rect: Rect,
        extra_flags: TileFlags,
        scratch: &mut TileCodecScratch,
        out_payload: &mut Vec<u8>,
    ) -> Result<DamageTileHeader, CodecError> {
        if rect.is_empty()
            || rect.right() > frame.width
            || rect.bottom() > frame.height
            || rect.x > u32::from(u16::MAX)
            || rect.y > u32::from(u16::MAX)
            || rect.width > u32::from(u16::MAX)
            || rect.height > u32::from(u16::MAX)
        {
            return Err(CodecError::OutOfBounds {
                rect,
                fb_w: frame.width,
                fb_h: frame.height,
            });
        }

        out_payload.clear();
        let pixel_count = (rect.width as usize) * (rect.height as usize);
        let raw_bytes = pixel_count.saturating_mul(BYTES_PER_PIXEL);
        let base_flags = match frame.format {
            PixelFormat::Bgra8 => extra_flags | TileFlags::BGR_ORDER,
            PixelFormat::Rgba8 => extra_flags,
        };

        let mut encoding = if self.mode == CodecModePreference::Auto {
            // Fast single-pass scan checking Solid and <= 64-color PaletteYCoCgR.
            // Aborts immediately if > 64 unique colors are encountered (~<1 us on video/photo).
            if let Some(enc) =
                try_encode_solid_or_palette(frame, rect, pixel_count, scratch, out_payload)
            {
                enc
            } else {
                encode_predictive_ycocg_r(frame, rect, pixel_count, scratch, out_payload);
                TileEncoding::YCoCgRLossless
            }
        } else {
            encode_predictive_ycocg_r(frame, rect, pixel_count, scratch, out_payload);
            TileEncoding::YCoCgRLossless
        };

        // Guarantee lossless tiles never expand past raw uncompressed size (in Auto mode)
        // or past the 16-bit wire `payload_len` ceiling whenever `raw_bytes <= u16::MAX`.
        let needs_raw_fallback = u16::try_from(raw_bytes).is_ok()
            && (u16::try_from(out_payload.len()).is_err()
                || (self.mode == CodecModePreference::Auto && out_payload.len() > raw_bytes));
        if needs_raw_fallback {
            encode_raw_pixels(frame, rect, out_payload);
            encoding = TileEncoding::RawPixels;
        }

        let payload_len =
            u16::try_from(out_payload.len()).map_err(|_| CodecError::PayloadTooLarge {
                actual: out_payload.len(),
                max: usize::from(u16::MAX),
            })?;

        Ok(DamageTileHeader::new(
            rect.x as u16,
            rect.y as u16,
            rect.width as u16,
            rect.height as u16,
            encoding,
            base_flags,
            payload_len,
        ))
    }

    /// Decodes a `DamageTile` payload directly into the destination framebuffer at `header.rect()`
    /// with zero steady-state heap allocations.
    #[allow(clippy::too_many_arguments)]
    pub fn decode_tile_into(
        &self,
        header: DamageTileHeader,
        payload: &[u8],
        dst_pixels: &mut [u8],
        dst_width: u32,
        dst_height: u32,
        dst_stride: usize,
        dst_format: PixelFormat,
        scratch: &mut TileCodecScratch,
    ) -> Result<(), CodecError> {
        let rect = header.rect();
        if rect.is_empty() || rect.right() > dst_width || rect.bottom() > dst_height {
            return Err(CodecError::OutOfBounds {
                rect,
                fb_w: dst_width,
                fb_h: dst_height,
            });
        }
        let min_stride = (dst_width as usize) * BYTES_PER_PIXEL;
        let required = if dst_height == 1 {
            min_stride
        } else {
            ((dst_height as usize) - 1)
                .saturating_mul(dst_stride)
                .saturating_add(min_stride)
        };
        if dst_stride < min_stride || dst_pixels.len() < required {
            return Err(CodecError::DestinationTooSmall);
        }
        if payload.is_empty() {
            return Err(CodecError::CorruptStream("empty tile payload"));
        }

        let src_is_bgr = header.flags.contains(TileFlags::BGR_ORDER);
        match header.encoding {
            TileEncoding::RawPixels => decode_raw_pixels(
                payload, rect, src_is_bgr, dst_pixels, dst_stride, dst_format,
            ),
            TileEncoding::SolidFill => decode_solid_fill(
                payload, rect, src_is_bgr, dst_pixels, dst_stride, dst_format,
            ),
            TileEncoding::YCoCgRPaletteRle => {
                if payload[0] != MODE_PALETTE_YCOCGR {
                    return Err(CodecError::CorruptStream("expected palette YCoCg-R tag"));
                }
                decode_palette_ycocg_r(
                    &payload[1..],
                    rect,
                    dst_pixels,
                    dst_stride,
                    dst_format,
                    scratch,
                )
            }
            TileEncoding::YCoCgRLossless => {
                if payload[0] != MODE_PREDICTIVE_YCOCGR {
                    return Err(CodecError::CorruptStream("expected predictive YCoCg-R tag"));
                }
                decode_predictive_ycocg_r(
                    &payload[1..],
                    rect,
                    dst_pixels,
                    dst_stride,
                    dst_format,
                    scratch,
                )
            }
            TileEncoding::HistoryRef => Err(CodecError::CorruptStream(
                "HistoryRef tiles must be resolved by Compositor tile history cache",
            )),
        }
    }
}

/// Copies uncompressed packed 32-bpp pixels from `rect` into `out_payload`.
fn encode_raw_pixels(frame: FrameView<'_>, rect: Rect, out_payload: &mut Vec<u8>) {
    out_payload.clear();
    let x_start = (rect.x as usize) * BYTES_PER_PIXEL;
    let x_end = (rect.right() as usize) * BYTES_PER_PIXEL;
    for y in rect.y..rect.bottom() {
        out_payload.extend_from_slice(&frame.row_bytes(y)[x_start..x_end]);
    }
}

/// Decodes uncompressed packed 32-bpp pixels directly into `dst_pixels`, swizzling
/// RGB/BGR only when wire `TileFlags::BGR_ORDER` differs from `dst_format`.
fn decode_raw_pixels(
    payload: &[u8],
    rect: Rect,
    src_is_bgr: bool,
    dst_pixels: &mut [u8],
    dst_stride: usize,
    dst_format: PixelFormat,
) -> Result<(), CodecError> {
    let w_bytes = (rect.width as usize) * BYTES_PER_PIXEL;
    let expected = w_bytes * (rect.height as usize);
    if payload.len() != expected {
        return Err(CodecError::CorruptStream(
            "raw tile payload length mismatch",
        ));
    }
    let dst_is_bgr = dst_format == PixelFormat::Bgra8;
    let x0 = (rect.x as usize) * BYTES_PER_PIXEL;
    for row in 0..rect.height {
        let src_off = (row as usize) * w_bytes;
        let dst_off = ((rect.y + row) as usize) * dst_stride + x0;
        let src_row = &payload[src_off..src_off + w_bytes];
        let dst_row = &mut dst_pixels[dst_off..dst_off + w_bytes];
        if src_is_bgr == dst_is_bgr {
            dst_row.copy_from_slice(src_row);
        } else {
            let (s_chunks, _) = src_row.as_chunks::<4>();
            let (d_chunks, _) = dst_row.as_chunks_mut::<4>();
            for (s, d) in s_chunks.iter().zip(d_chunks.iter_mut()) {
                *d = [s[2], s[1], s[0], s[3]];
            }
        }
    }
    Ok(())
}

/// Attempts single-pass `SolidFill` or `PaletteYCoCgR` encoding.
/// Returns `Some(TileEncoding)` if encoded into `out_payload`, or `None` if `> MAX_PALETTE_COLORS` unique colors exist.
fn try_encode_solid_or_palette(
    frame: FrameView<'_>,
    rect: Rect,
    pixel_count: usize,
    scratch: &mut TileCodecScratch,
    out_payload: &mut Vec<u8>,
) -> Option<TileEncoding> {
    // 256-slot stack open-addressed table mapping packed u32 pixel -> palette index.
    const HT_CAP: usize = 256;
    const HT_MASK: usize = HT_CAP - 1;
    let mut ht_keys = [0u32; HT_CAP];
    let mut ht_vals = [u8::MAX; HT_CAP];
    let mut palette_raw = [0u32; MAX_PALETTE_COLORS];
    let mut palette_len = 0usize;

    scratch.index_buf.clear();
    let x_start = (rect.x as usize) * BYTES_PER_PIXEL;
    let x_end = (rect.right() as usize) * BYTES_PER_PIXEL;

    for y in rect.y..rect.bottom() {
        let row = &frame.row_bytes(y)[x_start..x_end];
        let (pixels, _) = row.as_chunks::<4>();
        for &px in pixels {
            let key = u32::from_le_bytes(px);
            let mut slot = ((key.wrapping_mul(0x9E37_79B1)) >> 24) as usize & HT_MASK;
            let mut found_idx = u8::MAX;
            for _ in 0..HT_CAP {
                let v = ht_vals[slot];
                if v == u8::MAX {
                    if palette_len >= MAX_PALETTE_COLORS {
                        return None;
                    }
                    let idx = palette_len as u8;
                    ht_keys[slot] = key;
                    ht_vals[slot] = idx;
                    palette_raw[palette_len] = key;
                    palette_len += 1;
                    found_idx = idx;
                    break;
                }
                if ht_keys[slot] == key {
                    found_idx = v;
                    break;
                }
                slot = (slot + 1) & HT_MASK;
            }
            if found_idx == u8::MAX {
                return None;
            }
            scratch.index_buf.push(found_idx);
        }
    }

    debug_assert_eq!(scratch.index_buf.len(), pixel_count);

    // SolidFill (RFC §4.4): exact 4-byte packed pixel matching `TileFlags::BGR_ORDER`.
    if palette_len == 1 {
        out_payload.extend_from_slice(&palette_raw[0].to_le_bytes());
        return Some(TileEncoding::SolidFill);
    }

    // PaletteYCoCgR (2..=64 unique colors).
    let (bpp_code, packed_len) =
        pack_palette_indices(&scratch.index_buf, palette_len, &mut scratch.packed_buf);
    debug_assert_eq!(scratch.packed_buf.len(), packed_len);

    // Compress packed indices with fast RLE+LZ77.
    scratch.compressed_buf.clear();
    fast_lz_compress(
        &scratch.packed_buf,
        &mut scratch.compressed_buf,
        &mut scratch.lz_hash_pos,
        &mut scratch.lz_hash_epoch,
        &mut scratch.lz_epoch,
    );

    let use_lz = scratch.compressed_buf.len() < scratch.packed_buf.len();
    let flags = bpp_code | if use_lz { 0x04 } else { 0x00 };

    out_payload.push(MODE_PALETTE_YCOCGR);
    out_payload.push(palette_len as u8);
    out_payload.push(flags);

    for &raw_px in &palette_raw[..palette_len] {
        let (red, green, blue, alpha) = frame.format.unpack_rgba(raw_px.to_le_bytes());
        let (luma, co, cg) = rgb_to_ycocg_r(red, green, blue);
        out_payload.extend_from_slice(&pack_ycocg_pixel(luma, co, cg, alpha));
    }

    if use_lz {
        out_payload.extend_from_slice(&scratch.compressed_buf);
    } else {
        out_payload.extend_from_slice(&scratch.packed_buf);
    }
    Some(TileEncoding::YCoCgRPaletteRle)
}

/// Bit-packs `indices` into `packed` using 1, 2, 4, or 8 bits per pixel depending on `palette_len`.
/// Returns `(bpp_code, byte_len)` where `bpp_code` is `0=1bpp, 1=2bpp, 2=4bpp, 3=8bpp`.
fn pack_palette_indices(indices: &[u8], palette_len: usize, packed: &mut Vec<u8>) -> (u8, usize) {
    packed.clear();
    if palette_len <= 2 {
        let (chunks, rem) = indices.as_chunks::<8>();
        for c in chunks {
            let byte = (c[0] & 1)
                | ((c[1] & 1) << 1)
                | ((c[2] & 1) << 2)
                | ((c[3] & 1) << 3)
                | ((c[4] & 1) << 4)
                | ((c[5] & 1) << 5)
                | ((c[6] & 1) << 6)
                | ((c[7] & 1) << 7);
            packed.push(byte);
        }
        if !rem.is_empty() {
            let mut byte = 0u8;
            for (i, &v) in rem.iter().enumerate() {
                byte |= (v & 1) << i;
            }
            packed.push(byte);
        }
        (0, packed.len())
    } else if palette_len <= 4 {
        let (chunks, rem) = indices.as_chunks::<4>();
        for c in chunks {
            let byte = (c[0] & 3) | ((c[1] & 3) << 2) | ((c[2] & 3) << 4) | ((c[3] & 3) << 6);
            packed.push(byte);
        }
        if !rem.is_empty() {
            let mut byte = 0u8;
            for (i, &v) in rem.iter().enumerate() {
                byte |= (v & 3) << (i * 2);
            }
            packed.push(byte);
        }
        (1, packed.len())
    } else if palette_len <= 16 {
        let (chunks, rem) = indices.as_chunks::<2>();
        for c in chunks {
            packed.push((c[0] & 0x0F) | ((c[1] & 0x0F) << 4));
        }
        if let Some(&v) = rem.first() {
            packed.push(v & 0x0F);
        }
        (2, packed.len())
    } else {
        packed.extend_from_slice(indices);
        (3, packed.len())
    }
}

fn decode_solid_fill(
    data: &[u8],
    rect: Rect,
    src_is_bgr: bool,
    dst_pixels: &mut [u8],
    dst_stride: usize,
    dst_format: PixelFormat,
) -> Result<(), CodecError> {
    if data.len() != 4 {
        return Err(CodecError::CorruptStream("solid payload must be 4 bytes"));
    }
    let src_fmt = if src_is_bgr {
        PixelFormat::Bgra8
    } else {
        PixelFormat::Rgba8
    };
    let (red, green, blue, alpha) = src_fmt.unpack_rgba([data[0], data[1], data[2], data[3]]);
    let px = dst_format.pack_rgba(red, green, blue, alpha);
    let x0 = (rect.x as usize) * BYTES_PER_PIXEL;
    let w_bytes = (rect.width as usize) * BYTES_PER_PIXEL;

    for row in 0..rect.height {
        let off = ((rect.y + row) as usize) * dst_stride + x0;
        let row_slice = &mut dst_pixels[off..off + w_bytes];
        let (chunks, _) = row_slice.as_chunks_mut::<4>();
        for dst_px in chunks {
            *dst_px = px;
        }
    }
    Ok(())
}

fn decode_palette_ycocg_r(
    data: &[u8],
    rect: Rect,
    dst_pixels: &mut [u8],
    dst_stride: usize,
    dst_format: PixelFormat,
    scratch: &mut TileCodecScratch,
) -> Result<(), CodecError> {
    if data.len() < 2 {
        return Err(CodecError::CorruptStream("truncated palette header"));
    }
    let count = data[0] as usize;
    if !(2..=MAX_PALETTE_COLORS).contains(&count) {
        return Err(CodecError::CorruptStream("palette count out of range"));
    }
    let flags = data[1];
    let bpp_code = flags & 0x03;
    let is_lz = (flags & 0x04) != 0;

    let pal_bytes = count * 5;
    if data.len() < 2 + pal_bytes {
        return Err(CodecError::CorruptStream("truncated palette entries"));
    }
    let mut palette_px = [[0u8; 4]; MAX_PALETTE_COLORS];
    for (i, slot) in palette_px.iter_mut().take(count).enumerate() {
        let base = 2 + i * 5;
        let (luma, co, cg, alpha) = unpack_ycocg_pixel([
            data[base],
            data[base + 1],
            data[base + 2],
            data[base + 3],
            data[base + 4],
        ])
        .ok_or(CodecError::CorruptStream("invalid palette YCoCg-R entry"))?;
        let (red, green, blue) = ycocg_r_to_rgb(luma, co, cg);
        *slot = dst_format.pack_rgba(red, green, blue, alpha);
    }

    let pixel_count = (rect.width as usize) * (rect.height as usize);
    let expected_packed_len = match bpp_code {
        0 => pixel_count.div_ceil(8),
        1 => pixel_count.div_ceil(4),
        2 => pixel_count.div_ceil(2),
        3 => pixel_count,
        _ => return Err(CodecError::CorruptStream("invalid bpp code")),
    };

    let idx_stream = &data[2 + pal_bytes..];
    let packed: &[u8] = if is_lz {
        scratch.packed_buf.clear();
        fast_lz_decompress(idx_stream, expected_packed_len, &mut scratch.packed_buf)?;
        &scratch.packed_buf
    } else {
        if idx_stream.len() != expected_packed_len {
            return Err(CodecError::CorruptStream(
                "raw palette index length mismatch",
            ));
        }
        idx_stream
    };

    // Unpack indices straight into framebuffer rows.
    let x0 = (rect.x as usize) * BYTES_PER_PIXEL;
    let w = rect.width as usize;
    let mut px_idx = 0usize;

    for row in 0..rect.height {
        let off = ((rect.y + row) as usize) * dst_stride + x0;
        let row_slice = &mut dst_pixels[off..off + w * BYTES_PER_PIXEL];
        let (dst_chunks, _) = row_slice.as_chunks_mut::<4>();
        for dst_px in dst_chunks {
            let pal_idx = match bpp_code {
                0 => ((packed[px_idx >> 3] >> (px_idx & 7)) & 1) as usize,
                1 => ((packed[px_idx >> 2] >> ((px_idx & 3) * 2)) & 3) as usize,
                2 => ((packed[px_idx >> 1] >> ((px_idx & 1) * 4)) & 0x0F) as usize,
                _ => packed[px_idx] as usize,
            };
            if pal_idx >= count {
                return Err(CodecError::CorruptStream("palette index out of range"));
            }
            *dst_px = palette_px[pal_idx];
            px_idx += 1;
        }
    }
    Ok(())
}

/// Encodes `rect` into planar `Y, Co, Cg, A` with adaptive spatial prediction and fast RLE+LZ.
fn encode_predictive_ycocg_r(
    frame: FrameView<'_>,
    rect: Rect,
    pixel_count: usize,
    scratch: &mut TileCodecScratch,
    out_payload: &mut Vec<u8>,
) {
    scratch.y_plane.clear();
    scratch.co_plane.clear();
    scratch.cg_plane.clear();
    scratch.a_plane.clear();

    let x_start = (rect.x as usize) * BYTES_PER_PIXEL;
    let x_end = (rect.right() as usize) * BYTES_PER_PIXEL;
    let fmt = frame.format;

    for y in rect.y..rect.bottom() {
        let row = &frame.row_bytes(y)[x_start..x_end];
        let (pixels, _) = row.as_chunks::<4>();
        for &px in pixels {
            let (r, g, b, a) = fmt.unpack_rgba(px);
            let (yv, co, cg) = rgb_to_ycocg_r(r, g, b);
            scratch.y_plane.push(yv);
            scratch.co_plane.push(co);
            scratch.cg_plane.push(cg);
            scratch.a_plane.push(a);
        }
    }
    debug_assert_eq!(scratch.y_plane.len(), pixel_count);

    let w = rect.width as usize;
    let h = rect.height as usize;

    out_payload.push(MODE_PREDICTIVE_YCOCGR);
    encode_u8_plane(
        &scratch.y_plane,
        w,
        h,
        &mut scratch.residual_buf,
        &mut scratch.compressed_buf,
        &mut scratch.lz_hash_pos,
        &mut scratch.lz_hash_epoch,
        &mut scratch.lz_epoch,
        out_payload,
    );
    encode_i16_plane(
        &scratch.co_plane,
        w,
        h,
        &mut scratch.residual_buf,
        &mut scratch.compressed_buf,
        &mut scratch.lz_hash_pos,
        &mut scratch.lz_hash_epoch,
        &mut scratch.lz_epoch,
        out_payload,
    );
    encode_i16_plane(
        &scratch.cg_plane,
        w,
        h,
        &mut scratch.residual_buf,
        &mut scratch.compressed_buf,
        &mut scratch.lz_hash_pos,
        &mut scratch.lz_hash_epoch,
        &mut scratch.lz_epoch,
        out_payload,
    );
    encode_u8_plane(
        &scratch.a_plane,
        w,
        h,
        &mut scratch.residual_buf,
        &mut scratch.compressed_buf,
        &mut scratch.lz_hash_pos,
        &mut scratch.lz_hash_epoch,
        &mut scratch.lz_epoch,
        out_payload,
    );
}

#[allow(clippy::too_many_arguments)]
fn encode_u8_plane(
    plane: &[u8],
    w: usize,
    h: usize,
    residual: &mut Vec<u8>,
    compressed: &mut Vec<u8>,
    lz_pos: &mut [u32],
    lz_epoch_tbl: &mut [u32],
    lz_epoch: &mut u32,
    out: &mut Vec<u8>,
) {
    let first = plane[0];
    if plane.iter().all(|&v| v == first) {
        out.push(PLANE_CONSTANT);
        out.push(first);
        return;
    }

    let pred = choose_best_u8_predictor(plane, w, h);
    predict_u8_plane(plane, w, h, pred, residual);

    compressed.clear();
    fast_lz_compress(residual, compressed, lz_pos, lz_epoch_tbl, lz_epoch);

    if compressed.len() + 4 < residual.len() {
        out.push(PLANE_LZ | ((pred as u8) << 2));
        write_var_u32(out, compressed.len() as u32);
        out.extend_from_slice(compressed);
    } else {
        out.push(PLANE_RAW | ((pred as u8) << 2));
        out.extend_from_slice(residual);
    }
}

#[allow(clippy::too_many_arguments)]
fn encode_i16_plane(
    plane: &[i16],
    w: usize,
    h: usize,
    residual: &mut Vec<u8>,
    compressed: &mut Vec<u8>,
    lz_pos: &mut [u32],
    lz_epoch_tbl: &mut [u32],
    lz_epoch: &mut u32,
    out: &mut Vec<u8>,
) {
    let first = plane[0];
    if plane.iter().all(|&v| v == first) {
        out.push(PLANE_CONSTANT);
        out.extend_from_slice(&first.to_le_bytes());
        return;
    }

    let pred = choose_best_i16_predictor(plane, w, h);
    predict_i16_plane(plane, w, h, pred, residual);

    compressed.clear();
    fast_lz_compress(residual, compressed, lz_pos, lz_epoch_tbl, lz_epoch);

    if compressed.len() + 6 < residual.len() {
        out.push(PLANE_LZ | ((pred as u8) << 2));
        write_var_u32(out, residual.len() as u32);
        write_var_u32(out, compressed.len() as u32);
        out.extend_from_slice(compressed);
    } else {
        out.push(PLANE_RAW | ((pred as u8) << 2));
        write_var_u32(out, residual.len() as u32);
        out.extend_from_slice(residual);
    }
}

/// Evaluates `None`, `Left`, `Up`, and `Paeth` SAD on an 8-bit plane (sampling rows when tall).
fn choose_best_u8_predictor(plane: &[u8], width: usize, height: usize) -> Predictor {
    let mut sad_none = 0u64;
    let mut sad_left = 0u64;
    let mut sad_up = 0u64;
    let mut sad_paeth = 0u64;

    let row_step = if height > 16 { 2 } else { 1 };
    let mut row_y = 0usize;
    while row_y < height {
        let row_off = row_y * width;
        for col_x in 0..width {
            let cur = plane[row_off + col_x];
            let left = if col_x > 0 {
                plane[row_off + col_x - 1]
            } else {
                0
            };
            let up = if row_y > 0 {
                plane[row_off - width + col_x]
            } else {
                0
            };
            let up_left = if col_x > 0 && row_y > 0 {
                plane[row_off - width + col_x - 1]
            } else {
                0
            };

            sad_none += u64::from(cur.wrapping_sub(0).cast_signed().unsigned_abs());
            sad_left += u64::from(cur.wrapping_sub(left).cast_signed().unsigned_abs());
            sad_up += u64::from(cur.wrapping_sub(up).cast_signed().unsigned_abs());
            sad_paeth += u64::from(
                cur.wrapping_sub(paeth_u8(left, up, up_left))
                    .cast_signed()
                    .unsigned_abs(),
            );
        }
        row_y += row_step;
    }

    let mut best = (sad_left, Predictor::Left);
    if sad_up < best.0 {
        best = (sad_up, Predictor::Up);
    }
    if sad_paeth < best.0 {
        best = (sad_paeth, Predictor::Paeth);
    }
    if sad_none < best.0 {
        best = (sad_none, Predictor::None);
    }
    best.1
}

/// Evaluates `None`, `Left`, `Up`, and `Paeth` wrapped 9-bit SAD on a `Co`/`Cg` plane.
fn choose_best_i16_predictor(plane: &[i16], width: usize, height: usize) -> Predictor {
    let mut sad_none = 0u64;
    let mut sad_left = 0u64;
    let mut sad_up = 0u64;
    let mut sad_paeth = 0u64;

    let row_step = if height > 16 { 2 } else { 1 };
    let mut row_y = 0usize;
    while row_y < height {
        let row_off = row_y * width;
        for col_x in 0..width {
            let cur = plane[row_off + col_x];
            let left = if col_x > 0 {
                plane[row_off + col_x - 1]
            } else {
                0
            };
            let up = if row_y > 0 {
                plane[row_off - width + col_x]
            } else {
                0
            };
            let up_left = if col_x > 0 && row_y > 0 {
                plane[row_off - width + col_x - 1]
            } else {
                0
            };

            sad_none += u64::from(wrap_diff_9bit(cur, 0).unsigned_abs());
            sad_left += u64::from(wrap_diff_9bit(cur, left).unsigned_abs());
            sad_up += u64::from(wrap_diff_9bit(cur, up).unsigned_abs());
            sad_paeth +=
                u64::from(wrap_diff_9bit(cur, paeth_i16(left, up, up_left)).unsigned_abs());
        }
        row_y += row_step;
    }

    let mut best = (sad_left, Predictor::Left);
    if sad_up < best.0 {
        best = (sad_up, Predictor::Up);
    }
    if sad_paeth < best.0 {
        best = (sad_paeth, Predictor::Paeth);
    }
    if sad_none < best.0 {
        best = (sad_none, Predictor::None);
    }
    best.1
}

fn predict_u8_plane(plane: &[u8], width: usize, height: usize, pred: Predictor, out: &mut Vec<u8>) {
    out.clear();
    match pred {
        Predictor::None => out.extend_from_slice(plane),
        Predictor::Left => {
            for row_y in 0..height {
                let row = &plane[row_y * width..(row_y + 1) * width];
                let mut prev = 0u8;
                for &cur in row {
                    out.push(cur.wrapping_sub(prev));
                    prev = cur;
                }
            }
        }
        Predictor::Up => {
            out.extend_from_slice(&plane[..width]);
            for row_y in 1..height {
                let prev_row = &plane[(row_y - 1) * width..row_y * width];
                let cur_row = &plane[row_y * width..(row_y + 1) * width];
                for col_x in 0..width {
                    out.push(cur_row[col_x].wrapping_sub(prev_row[col_x]));
                }
            }
        }
        Predictor::Paeth => {
            for row_y in 0..height {
                let row_off = row_y * width;
                for col_x in 0..width {
                    let left = if col_x > 0 {
                        plane[row_off + col_x - 1]
                    } else {
                        0
                    };
                    let up = if row_y > 0 {
                        plane[row_off - width + col_x]
                    } else {
                        0
                    };
                    let up_left = if col_x > 0 && row_y > 0 {
                        plane[row_off - width + col_x - 1]
                    } else {
                        0
                    };
                    out.push(plane[row_off + col_x].wrapping_sub(paeth_u8(left, up, up_left)));
                }
            }
        }
    }
}

/// Computes signed 9-bit wrapped residual in `[-256, +255]` from `val, pred in [-255, +255]`.
#[inline]
const fn wrap_diff_9bit(val: i16, pred: i16) -> i16 {
    let mut d = val - pred;
    if d > 255 {
        d -= 512;
    } else if d < -256 {
        d += 512;
    }
    d
}

/// Reconstructs exact `val in [-255, +255]` from `pred in [-255, +255]` and `diff in [-256, +255]`.
#[inline]
const fn unwrap_val_9bit(pred: i16, diff: i16) -> i16 {
    let mut v = pred + diff;
    if v > 255 {
        v -= 512;
    } else if v < -255 {
        v += 512;
    }
    v
}

/// Zigzag-encodes a 9-bit signed residual `d in [-256, +255]` into `0..=511`
/// and writes 1 byte for `[-127, +126]` or 2 bytes for larger residuals.
#[inline]
fn push_signed_9bit(out: &mut Vec<u8>, d: i16) {
    let z: u16 = if d >= 0 {
        (d as u16) * 2
    } else {
        ((-d) as u16) * 2 - 1
    };
    if z < 254 {
        out.push(z as u8);
    } else {
        let rem = z - 254;
        out.push(254 + ((rem >> 8) as u8));
        out.push((rem & 0xFF) as u8);
    }
}

/// Decodes one 9-bit signed residual from `src[*pos..]`.
#[inline]
fn read_signed_9bit(src: &[u8], pos: &mut usize) -> Result<i16, CodecError> {
    if *pos >= src.len() {
        return Err(CodecError::CorruptStream("truncated 9-bit residual stream"));
    }
    let b0 = src[*pos];
    *pos += 1;
    let z: u16 = if b0 < 254 {
        u16::from(b0)
    } else {
        if *pos >= src.len() {
            return Err(CodecError::CorruptStream("truncated 9-bit escape residual"));
        }
        let b1 = src[*pos];
        *pos += 1;
        let hi = u16::from(b0 - 254);
        let z = 254 + (hi << 8) + u16::from(b1);
        if z > 511 {
            return Err(CodecError::CorruptStream("9-bit residual out of range"));
        }
        z
    };
    let diff = if (z & 1) == 0 {
        (z >> 1).cast_signed()
    } else {
        -((z + 1) >> 1).cast_signed()
    };
    Ok(diff)
}

fn predict_i16_plane(
    plane: &[i16],
    width: usize,
    height: usize,
    pred: Predictor,
    out: &mut Vec<u8>,
) {
    out.clear();
    match pred {
        Predictor::None => {
            for &cur in plane {
                push_signed_9bit(out, cur);
            }
        }
        Predictor::Left => {
            for row_y in 0..height {
                let row = &plane[row_y * width..(row_y + 1) * width];
                let mut prev = 0i16;
                for &cur in row {
                    push_signed_9bit(out, wrap_diff_9bit(cur, prev));
                    prev = cur;
                }
            }
        }
        Predictor::Up => {
            for &cur in &plane[..width] {
                push_signed_9bit(out, cur);
            }
            for row_y in 1..height {
                let prev_row = &plane[(row_y - 1) * width..row_y * width];
                let cur_row = &plane[row_y * width..(row_y + 1) * width];
                for col_x in 0..width {
                    push_signed_9bit(out, wrap_diff_9bit(cur_row[col_x], prev_row[col_x]));
                }
            }
        }
        Predictor::Paeth => {
            for row_y in 0..height {
                let row_off = row_y * width;
                for col_x in 0..width {
                    let left = if col_x > 0 {
                        plane[row_off + col_x - 1]
                    } else {
                        0
                    };
                    let up = if row_y > 0 {
                        plane[row_off - width + col_x]
                    } else {
                        0
                    };
                    let up_left = if col_x > 0 && row_y > 0 {
                        plane[row_off - width + col_x - 1]
                    } else {
                        0
                    };
                    push_signed_9bit(
                        out,
                        wrap_diff_9bit(plane[row_off + col_x], paeth_i16(left, up, up_left)),
                    );
                }
            }
        }
    }
}

fn decode_predictive_ycocg_r(
    data: &[u8],
    rect: Rect,
    dst_pixels: &mut [u8],
    dst_stride: usize,
    dst_format: PixelFormat,
    scratch: &mut TileCodecScratch,
) -> Result<(), CodecError> {
    let width = rect.width as usize;
    let height = rect.height as usize;
    let mut pos = 0usize;

    decode_u8_plane(
        data,
        &mut pos,
        width,
        height,
        &mut scratch.residual_buf,
        &mut scratch.y_plane,
    )?;
    decode_i16_plane(
        data,
        &mut pos,
        width,
        height,
        &mut scratch.residual_buf,
        &mut scratch.co_plane,
    )?;
    decode_i16_plane(
        data,
        &mut pos,
        width,
        height,
        &mut scratch.residual_buf,
        &mut scratch.cg_plane,
    )?;
    decode_u8_plane(
        data,
        &mut pos,
        width,
        height,
        &mut scratch.residual_buf,
        &mut scratch.a_plane,
    )?;

    if pos != data.len() {
        return Err(CodecError::CorruptStream(
            "trailing bytes in predictive tile",
        ));
    }

    let x0 = (rect.x as usize) * BYTES_PER_PIXEL;
    for row in 0..height {
        let off = ((rect.y as usize) + row) * dst_stride + x0;
        let row_slice = &mut dst_pixels[off..off + width * BYTES_PER_PIXEL];
        let (dst_chunks, _) = row_slice.as_chunks_mut::<4>();
        let p_base = row * width;
        for (col_x, dst_px) in dst_chunks.iter_mut().enumerate() {
            let idx = p_base + col_x;
            let (red, green, blue) = ycocg_r_to_rgb(
                scratch.y_plane[idx],
                scratch.co_plane[idx],
                scratch.cg_plane[idx],
            );
            *dst_px = dst_format.pack_rgba(red, green, blue, scratch.a_plane[idx]);
        }
    }
    Ok(())
}

fn decode_u8_plane(
    src: &[u8],
    pos: &mut usize,
    w: usize,
    h: usize,
    residual_scratch: &mut Vec<u8>,
    out_plane: &mut Vec<u8>,
) -> Result<(), CodecError> {
    if *pos >= src.len() {
        return Err(CodecError::CorruptStream("missing u8 plane header"));
    }
    let tag = src[*pos];
    *pos += 1;
    let kind = tag & 0x03;
    let pixel_count = w * h;

    out_plane.clear();
    if kind == PLANE_CONSTANT {
        if *pos >= src.len() {
            return Err(CodecError::CorruptStream("missing constant u8 plane value"));
        }
        let val = src[*pos];
        *pos += 1;
        out_plane.resize(pixel_count, val);
        return Ok(());
    }

    let pred = Predictor::from_u8((tag >> 2) & 0x03)
        .ok_or(CodecError::CorruptStream("invalid u8 predictor"))?;

    let residuals: &[u8] = match kind {
        PLANE_RAW => {
            if src.len().saturating_sub(*pos) < pixel_count {
                return Err(CodecError::CorruptStream("truncated raw u8 plane"));
            }
            let slice = &src[*pos..*pos + pixel_count];
            *pos += pixel_count;
            slice
        }
        PLANE_LZ => {
            let comp_len = read_var_u32(src, pos)? as usize;
            if src.len().saturating_sub(*pos) < comp_len {
                return Err(CodecError::CorruptStream("truncated lz u8 plane"));
            }
            let comp = &src[*pos..*pos + comp_len];
            *pos += comp_len;
            residual_scratch.clear();
            fast_lz_decompress(comp, pixel_count, residual_scratch)?;
            residual_scratch.as_slice()
        }
        _ => return Err(CodecError::CorruptStream("unknown u8 plane kind")),
    };

    reconstruct_u8_plane(residuals, w, h, pred, out_plane);
    Ok(())
}

fn reconstruct_u8_plane(
    residuals: &[u8],
    width: usize,
    height: usize,
    pred: Predictor,
    out: &mut Vec<u8>,
) {
    out.clear();
    match pred {
        Predictor::None => out.extend_from_slice(residuals),
        Predictor::Left => {
            for row_y in 0..height {
                let row = &residuals[row_y * width..(row_y + 1) * width];
                let mut prev = 0u8;
                for &res in row {
                    let val = prev.wrapping_add(res);
                    out.push(val);
                    prev = val;
                }
            }
        }
        Predictor::Up => {
            out.extend_from_slice(&residuals[..width]);
            for row_y in 1..height {
                let base = row_y * width;
                for col_x in 0..width {
                    let up = out[base - width + col_x];
                    out.push(up.wrapping_add(residuals[base + col_x]));
                }
            }
        }
        Predictor::Paeth => {
            for row_y in 0..height {
                let base = row_y * width;
                for col_x in 0..width {
                    let left = if col_x > 0 { out[base + col_x - 1] } else { 0 };
                    let up = if row_y > 0 {
                        out[base - width + col_x]
                    } else {
                        0
                    };
                    let up_left = if col_x > 0 && row_y > 0 {
                        out[base - width + col_x - 1]
                    } else {
                        0
                    };
                    out.push(paeth_u8(left, up, up_left).wrapping_add(residuals[base + col_x]));
                }
            }
        }
    }
}

fn decode_i16_plane(
    src: &[u8],
    pos: &mut usize,
    w: usize,
    h: usize,
    residual_scratch: &mut Vec<u8>,
    out_plane: &mut Vec<i16>,
) -> Result<(), CodecError> {
    if *pos >= src.len() {
        return Err(CodecError::CorruptStream("missing i16 plane header"));
    }
    let tag = src[*pos];
    *pos += 1;
    let kind = tag & 0x03;
    let pixel_count = w * h;

    out_plane.clear();
    if kind == PLANE_CONSTANT {
        if src.len().saturating_sub(*pos) < 2 {
            return Err(CodecError::CorruptStream(
                "missing constant i16 plane value",
            ));
        }
        let val = i16::from_le_bytes([src[*pos], src[*pos + 1]]);
        *pos += 2;
        if !(-255..=255).contains(&val) {
            return Err(CodecError::CorruptStream(
                "constant chroma value out of range",
            ));
        }
        out_plane.resize(pixel_count, val);
        return Ok(());
    }

    let pred = Predictor::from_u8((tag >> 2) & 0x03)
        .ok_or(CodecError::CorruptStream("invalid i16 predictor"))?;

    let residuals: &[u8] = match kind {
        PLANE_RAW => {
            let raw_len = read_var_u32(src, pos)? as usize;
            if src.len().saturating_sub(*pos) < raw_len {
                return Err(CodecError::CorruptStream("truncated raw i16 plane"));
            }
            let slice = &src[*pos..*pos + raw_len];
            *pos += raw_len;
            slice
        }
        PLANE_LZ => {
            let uncomp_len = read_var_u32(src, pos)? as usize;
            if uncomp_len > pixel_count.saturating_mul(2) {
                return Err(CodecError::CorruptStream(
                    "i16 uncompressed len exceeds max",
                ));
            }
            let comp_len = read_var_u32(src, pos)? as usize;
            if src.len().saturating_sub(*pos) < comp_len {
                return Err(CodecError::CorruptStream("truncated lz i16 plane"));
            }
            let comp = &src[*pos..*pos + comp_len];
            *pos += comp_len;
            residual_scratch.clear();
            fast_lz_decompress(comp, uncomp_len, residual_scratch)?;
            residual_scratch.as_slice()
        }
        _ => return Err(CodecError::CorruptStream("unknown i16 plane kind")),
    };

    reconstruct_i16_plane(residuals, w, h, pred, out_plane)
}

fn reconstruct_i16_plane(
    residuals: &[u8],
    width: usize,
    height: usize,
    pred: Predictor,
    out: &mut Vec<i16>,
) -> Result<(), CodecError> {
    out.clear();
    let mut rpos = 0usize;
    match pred {
        Predictor::None => {
            for _ in 0..(width * height) {
                let val = read_signed_9bit(residuals, &mut rpos)?;
                if !(-255..=255).contains(&val) {
                    return Err(CodecError::CorruptStream("decoded chroma out of range"));
                }
                out.push(val);
            }
        }
        Predictor::Left => {
            for _row_y in 0..height {
                let mut prev = 0i16;
                for _col_x in 0..width {
                    let diff = read_signed_9bit(residuals, &mut rpos)?;
                    let val = unwrap_val_9bit(prev, diff);
                    if !(-255..=255).contains(&val) {
                        return Err(CodecError::CorruptStream("decoded chroma out of range"));
                    }
                    out.push(val);
                    prev = val;
                }
            }
        }
        Predictor::Up => {
            for _col_x in 0..width {
                let diff = read_signed_9bit(residuals, &mut rpos)?;
                let val = unwrap_val_9bit(0, diff);
                if !(-255..=255).contains(&val) {
                    return Err(CodecError::CorruptStream("decoded chroma out of range"));
                }
                out.push(val);
            }
            for row_y in 1..height {
                let base = row_y * width;
                for col_x in 0..width {
                    let up = out[base - width + col_x];
                    let diff = read_signed_9bit(residuals, &mut rpos)?;
                    let val = unwrap_val_9bit(up, diff);
                    if !(-255..=255).contains(&val) {
                        return Err(CodecError::CorruptStream("decoded chroma out of range"));
                    }
                    out.push(val);
                }
            }
        }
        Predictor::Paeth => {
            for row_y in 0..height {
                let base = row_y * width;
                for col_x in 0..width {
                    let left = if col_x > 0 { out[base + col_x - 1] } else { 0 };
                    let up = if row_y > 0 {
                        out[base - width + col_x]
                    } else {
                        0
                    };
                    let up_left = if col_x > 0 && row_y > 0 {
                        out[base - width + col_x - 1]
                    } else {
                        0
                    };
                    let diff = read_signed_9bit(residuals, &mut rpos)?;
                    let val = unwrap_val_9bit(paeth_i16(left, up, up_left), diff);
                    if !(-255..=255).contains(&val) {
                        return Err(CodecError::CorruptStream("decoded chroma out of range"));
                    }
                    out.push(val);
                }
            }
        }
    }
    if rpos != residuals.len() {
        return Err(CodecError::CorruptStream("trailing bytes in i16 residuals"));
    }
    Ok(())
}

/// Compact unsigned LEB128 varint writer.
#[inline]
fn write_var_u32(out: &mut Vec<u8>, mut v: u32) {
    while v >= 0x80 {
        out.push(((v as u8) & 0x7F) | 0x80);
        v >>= 7;
    }
    out.push(v as u8);
}

/// Compact unsigned LEB128 varint reader.
#[inline]
fn read_var_u32(src: &[u8], pos: &mut usize) -> Result<u32, CodecError> {
    let mut out = 0u32;
    let mut shift = 0u32;
    for _ in 0..5 {
        if *pos >= src.len() {
            return Err(CodecError::CorruptStream("truncated varint"));
        }
        let b = src[*pos];
        *pos += 1;
        out |= u32::from(b & 0x7F) << shift;
        if (b & 0x80) == 0 {
            return Ok(out);
        }
        shift += 7;
    }
    Err(CodecError::CorruptStream("varint overflow"))
}

/// Fast byte-aligned RLE + LZ77 compressor tuned for desktop residuals and bit-packed indices.
///
/// Token format:
/// - `0x00..=0x3F`: Literal run of `(tok + 1)` bytes (`1..=64`).
/// - `0x40..=0x7E`: RLE repeat of `(tok - 0x40 + 3)` copies (`3..=65`) of next 1 byte.
/// - `0x7F`: Long RLE repeat of `(66 + u16_le)` copies of next 1 byte (4 bytes total!).
/// - `0x80..=0xBE`: Short-offset LZ match of `(tok - 0x80 + 3)` bytes (`3..=65`), 1-byte `offset - 1` (`1..=256`).
/// - `0xBF`: Long-length short-offset LZ match of `(66 + u8)` bytes, 1-byte `offset - 1` (`1..=256`).
/// - `0xC0..=0xFE`: Long-offset LZ match of `(tok - 0xC0 + 4)` bytes (`4..=66`), 2-byte LE `offset` (`1..=65535`).
/// - `0xFF`: Long-length long-offset LZ match of `(67 + u8)` bytes, 2-byte LE `offset` (`1..=65535`).
pub fn fast_lz_compress(
    src: &[u8],
    dst: &mut Vec<u8>,
    hash_pos: &mut [u32],
    hash_epoch: &mut [u32],
    epoch: &mut u32,
) {
    let n = src.len();
    if n == 0 {
        return;
    }

    *epoch = epoch.wrapping_add(1);
    if *epoch == 0 {
        hash_epoch.fill(0);
        *epoch = 1;
    }
    let cur_epoch = *epoch;

    let mut pos = 0usize;
    let mut lit_start = 0usize;

    while pos < n {
        // 1. Check single-byte RLE run (>= 3 identical bytes).
        let b0 = src[pos];
        if pos + 2 < n && src[pos + 1] == b0 && src[pos + 2] == b0 {
            let max_run = (n - pos).min(66 + usize::from(u16::MAX));
            let mut run = 3usize;
            while run < max_run && src[pos + run] == b0 {
                run += 1;
            }
            flush_literals(src, lit_start, pos, dst);
            if run <= 65 {
                dst.push(0x40 | ((run - 3) as u8));
                dst.push(b0);
            } else {
                let extra = (run - 66) as u16;
                dst.push(0x7F);
                dst.push(b0);
                dst.extend_from_slice(&extra.to_le_bytes());
            }
            // Seed hash table with end of run for subsequent context.
            if pos + 4 <= n {
                let h = hash4(src, pos);
                hash_pos[h] = pos as u32;
                hash_epoch[h] = cur_epoch;
            }
            pos += run;
            lit_start = pos;
            continue;
        }

        // 2. Check 4-byte hash match (and 3-byte short-offset match).
        if pos + 4 <= n {
            let h = hash4(src, pos);
            let prev = hash_pos[h] as usize;
            let hit = hash_epoch[h] == cur_epoch && prev < pos;
            hash_pos[h] = pos as u32;
            hash_epoch[h] = cur_epoch;

            if hit {
                let offset = pos - prev;
                if u16::try_from(offset).is_ok() {
                    let max_ml = if offset <= 256 {
                        (n - pos).min(66 + 255)
                    } else {
                        (n - pos).min(67 + 255)
                    };
                    let mut mlen = 0usize;
                    while mlen < max_ml && src[prev + mlen] == src[pos + mlen] {
                        mlen += 1;
                    }
                    if offset <= 256 && mlen >= 3 {
                        flush_literals(src, lit_start, pos, dst);
                        if mlen <= 65 {
                            dst.push(0x80 | ((mlen - 3) as u8));
                        } else {
                            dst.push(0xBF);
                            dst.push((mlen - 66) as u8);
                        }
                        dst.push((offset - 1) as u8);
                        pos += mlen;
                        lit_start = pos;
                        continue;
                    }
                    if mlen >= 4 {
                        flush_literals(src, lit_start, pos, dst);
                        if mlen <= 66 {
                            dst.push(0xC0 | ((mlen - 4) as u8));
                        } else {
                            dst.push(0xFF);
                            dst.push((mlen - 67) as u8);
                        }
                        dst.extend_from_slice(&(offset as u16).to_le_bytes());
                        pos += mlen;
                        lit_start = pos;
                        continue;
                    }
                }
            }
        }

        pos += 1;
        if pos - lit_start == 64 {
            flush_literals(src, lit_start, pos, dst);
            lit_start = pos;
        }
    }

    flush_literals(src, lit_start, n, dst);
}

#[inline]
fn hash4(src: &[u8], pos: usize) -> usize {
    let w = u32::from_le_bytes([src[pos], src[pos + 1], src[pos + 2], src[pos + 3]]);
    ((w.wrapping_mul(0x1E35_A7BD)) >> (32 - LZ_HASH_BITS)) as usize & LZ_HASH_MASK
}

#[inline]
fn flush_literals(src: &[u8], start: usize, end: usize, dst: &mut Vec<u8>) {
    let mut cur = start;
    while cur < end {
        let chunk = (end - cur).min(64);
        dst.push((chunk - 1) as u8);
        dst.extend_from_slice(&src[cur..cur + chunk]);
        cur += chunk;
    }
}

/// Decompresses a `fast_lz_compress` stream of exact uncompressed length `expected_len` into `dst`.
pub fn fast_lz_decompress(
    src: &[u8],
    expected_len: usize,
    dst: &mut Vec<u8>,
) -> Result<(), CodecError> {
    let start_len = dst.len();
    let target_len = start_len
        .checked_add(expected_len)
        .ok_or(CodecError::CorruptStream("lz output length overflow"))?;
    let mut pos = 0usize;

    while pos < src.len() {
        let tok = src[pos];
        pos += 1;

        match tok {
            0x00..=0x3F => {
                let len = usize::from(tok) + 1;
                if src.len().saturating_sub(pos) < len || dst.len() + len > target_len {
                    return Err(CodecError::CorruptStream("lz literal out of bounds"));
                }
                dst.extend_from_slice(&src[pos..pos + len]);
                pos += len;
            }
            0x40..=0x7F => {
                if pos >= src.len() {
                    return Err(CodecError::CorruptStream("truncated rle byte"));
                }
                let val = src[pos];
                pos += 1;
                let run = if tok < 0x7F {
                    usize::from(tok - 0x40) + 3
                } else {
                    if src.len().saturating_sub(pos) < 2 {
                        return Err(CodecError::CorruptStream("truncated long rle length"));
                    }
                    let extra = u16::from_le_bytes([src[pos], src[pos + 1]]);
                    pos += 2;
                    66 + usize::from(extra)
                };
                if dst.len() + run > target_len {
                    return Err(CodecError::CorruptStream("rle exceeds expected length"));
                }
                dst.resize(dst.len() + run, val);
            }
            0x80..=0xBF => {
                let mlen = if tok < 0xBF {
                    usize::from(tok - 0x80) + 3
                } else {
                    if pos >= src.len() {
                        return Err(CodecError::CorruptStream("truncated short lz extra len"));
                    }
                    let extra = src[pos];
                    pos += 1;
                    66 + usize::from(extra)
                };
                if pos >= src.len() {
                    return Err(CodecError::CorruptStream("truncated short lz offset"));
                }
                let offset = usize::from(src[pos]) + 1;
                pos += 1;
                copy_lz_match(dst, start_len, target_len, offset, mlen)?;
            }
            0xC0..=0xFF => {
                let mlen = if tok < 0xFF {
                    usize::from(tok - 0xC0) + 4
                } else {
                    if pos >= src.len() {
                        return Err(CodecError::CorruptStream("truncated long lz extra len"));
                    }
                    let extra = src[pos];
                    pos += 1;
                    67 + usize::from(extra)
                };
                if src.len().saturating_sub(pos) < 2 {
                    return Err(CodecError::CorruptStream("truncated long lz offset"));
                }
                let offset = usize::from(u16::from_le_bytes([src[pos], src[pos + 1]]));
                pos += 2;
                copy_lz_match(dst, start_len, target_len, offset, mlen)?;
            }
        }
    }

    if dst.len() != target_len {
        return Err(CodecError::CorruptStream("lz decompressed length mismatch"));
    }
    Ok(())
}

#[inline]
fn copy_lz_match(
    dst: &mut Vec<u8>,
    start_len: usize,
    target_len: usize,
    offset: usize,
    mlen: usize,
) -> Result<(), CodecError> {
    let written = dst.len() - start_len;
    if offset == 0 || offset > written || dst.len() + mlen > target_len {
        return Err(CodecError::CorruptStream(
            "lz match offset/length out of bounds",
        ));
    }
    let copy_start = dst.len() - offset;
    if offset >= mlen {
        dst.extend_from_within(copy_start..copy_start + mlen);
    } else {
        for i in 0..mlen {
            let b = dst[copy_start + i];
            dst.push(b);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    #[test]
    fn damage_tile_header_wire_roundtrip_12_bytes() {
        assert_eq!(DamageTileHeader::WIRE_SIZE, 12);
        let h = DamageTileHeader::new(
            128,
            256,
            64,
            48,
            TileEncoding::YCoCgRLossless,
            TileFlags::SETTLE_REFINEMENT | TileFlags::BGR_ORDER,
            12345,
        );
        let mut wire = [0u8; DamageTileHeader::WIRE_SIZE];
        h.encode_into(&mut wire);
        assert_eq!(DamageTileHeader::decode_from(&wire).unwrap(), h);

        // Exact cross-crate byte parity with `unbezel_stream_proto::DamageTileHeader`.
        let proto_h = unbezel_stream_proto::DamageTileHeader::from(h);
        let mut proto_wire = [0u8; unbezel_stream_proto::DAMAGE_TILE_HEADER_LEN];
        proto_h.encode_into(&mut proto_wire).unwrap();
        assert_eq!(wire, proto_wire);
        assert_eq!(
            unbezel_stream_proto::decode_damage_tile_header(&wire).unwrap(),
            proto_h
        );
        assert_eq!(DamageTileHeader::from(proto_h), h);
    }

    #[allow(clippy::too_many_lines)]
    #[test]
    fn proto_cross_crate_roundtrip_all_tile_encodings_and_max_incompressible_tile() {
        let codec = TileCodec::new();
        let mut scratch = TileCodecScratch::default();
        let mut payload = Vec::with_capacity(65_536);

        // 1. SolidFill, 2. Palette, 3. Predictive YCoCg-R, 4. Worst-case 16_320-px random noise -> RawPixels.
        let cases: &[(u32, u32, TileEncoding, u8)] = &[
            (32, 32, TileEncoding::SolidFill, 0),
            (32, 32, TileEncoding::YCoCgRPaletteRle, 1),
            (64, 64, TileEncoding::YCoCgRLossless, 2),
            (160, 102, TileEncoding::RawPixels, 3), // 16_320 px * 4 = 65_280 B <= 65_535
        ];

        for &(w, h, expected_enc, kind) in cases {
            let mut src = vec![0u8; (w * h * 4) as usize];
            match kind {
                0 => {
                    for px in src.as_chunks_mut::<4>().0 {
                        *px = [0x10, 0x80, 0xE0, 0xFF];
                    }
                }
                1 => {
                    for (i, px) in src.as_chunks_mut::<4>().0.iter_mut().enumerate() {
                        let c = (i % 5) as u8 * 40;
                        *px = [c, 255 - c, c / 2, 0xFF];
                    }
                }
                2 => {
                    for py in 0..h {
                        for px in 0..w {
                            let off = ((py * w + px) * 4) as usize;
                            src[off..off + 4].copy_from_slice(&[
                                (px * 4) as u8,
                                (py * 4) as u8,
                                ((px + py) * 2) as u8,
                                0xFF,
                            ]);
                        }
                    }
                }
                _ => {
                    let mut s = 0xDEAD_BEEF_CAFE_BABEu64;
                    for b in &mut src {
                        s ^= s >> 12;
                        s ^= s << 25;
                        s ^= s >> 27;
                        *b = (s.wrapping_mul(0x2545_F491_4F6C_DD1D) >> 56) as u8;
                    }
                }
            }

            let view = FrameView::new(&src, w, h, PixelFormat::Bgra8).unwrap();
            let rect = Rect::new(0, 0, w, h);
            let hdr = codec
                .encode_tile_with_flags(
                    view,
                    rect,
                    TileFlags::SETTLE_REFINEMENT,
                    &mut scratch,
                    &mut payload,
                )
                .unwrap();
            assert_eq!(hdr.encoding, expected_enc);
            assert_eq!(usize::from(hdr.payload_len), payload.len());
            assert!(
                hdr.flags
                    .contains(TileFlags::SETTLE_REFINEMENT | TileFlags::BGR_ORDER)
            );

            let mut hybrid_wire = [0u8; DamageTileHeader::WIRE_SIZE];
            hdr.encode_into(&mut hybrid_wire);
            let proto_hdr = unbezel_stream_proto::decode_damage_tile_header(&hybrid_wire).unwrap();
            assert_eq!(proto_hdr, unbezel_stream_proto::DamageTileHeader::from(hdr));
            let mut proto_wire = [0u8; unbezel_stream_proto::DAMAGE_TILE_HEADER_LEN];
            proto_hdr.encode_into(&mut proto_wire).unwrap();
            assert_eq!(hybrid_wire, proto_wire);

            let roundtripped_hdr = DamageTileHeader::from(proto_hdr);
            let mut dst = vec![0xAAu8; src.len()];
            codec
                .decode_tile_into(
                    roundtripped_hdr,
                    &payload,
                    &mut dst,
                    w,
                    h,
                    (w * 4) as usize,
                    PixelFormat::Bgra8,
                    &mut scratch,
                )
                .unwrap();
            assert_eq!(src, dst);
        }

        // Verify BlitOp cross-crate wire parity too.
        let blit = crate::scroll::BlitOp {
            src_x: 16,
            src_y: 32,
            dst_x: 16,
            dst_y: 8,
            width: 1920,
            height: 1000,
            surface_id: 2,
            flags: 0x0003,
        };
        let mut h_bytes = [0u8; crate::scroll::BlitOp::WIRE_SIZE];
        blit.encode_into(&mut h_bytes);
        let p_blit = unbezel_stream_proto::BlitOp::from(blit);
        let mut p_bytes = [0u8; unbezel_stream_proto::BLIT_OP_LEN];
        p_blit.encode_into(&mut p_bytes).unwrap();
        assert_eq!(h_bytes, p_bytes);
        assert_eq!(crate::scroll::BlitOp::from(p_blit), blit);
    }

    #[test]
    fn ycocg_r_exhaustive_all_16m_rgb_triples_bit_exact() {
        // Exhaustively verify all 256^3 = 16,777,216 RGB combinations are bit-exact!
        for r in 0u8..=255 {
            for g in 0u8..=255 {
                for b in 0u8..=255 {
                    let (y, co, cg) = rgb_to_ycocg_r(r, g, b);
                    debug_assert!((-255..=255).contains(&co));
                    debug_assert!((-255..=255).contains(&cg));
                    let (r2, g2, b2) = ycocg_r_to_rgb(y, co, cg);
                    assert_eq!((r, g, b), (r2, g2, b2));
                }
            }
        }
    }

    #[test]
    fn wrap_diff_9bit_exhaustive_bijection() {
        for orig in -255i16..=255 {
            for pred in -255i16..=255 {
                let d = wrap_diff_9bit(orig, pred);
                assert!((-256..=255).contains(&d));
                let rec = unwrap_val_9bit(pred, d);
                assert_eq!(orig, rec);
            }
        }
    }

    #[test]
    fn signed_9bit_varbyte_exhaustive() {
        let mut buf = Vec::new();
        for d in -256i16..=255 {
            buf.clear();
            push_signed_9bit(&mut buf, d);
            let mut pos = 0;
            let rec = read_signed_9bit(&buf, &mut pos).unwrap();
            assert_eq!(rec, d);
            assert_eq!(pos, buf.len());
        }
    }

    #[test]
    fn tile_codec_solid_palette_and_predictive_roundtrip_bit_exact() {
        let width = 128u32;
        let height = 96u32;
        let mut src = vec![0u8; (width * height * 4) as usize];
        let mut dst = vec![0x55u8; (width * height * 4) as usize];

        // Fill with rich multi-color gradient + sharp edges + varying alpha.
        for py in 0..height {
            for px in 0..width {
                let idx = ((py * width + px) * 4) as usize;
                let red = ((px * 2 + py) & 0xFF) as u8;
                let green = ((px ^ (py * 3)) & 0xFF) as u8;
                let blue = ((255u32.wrapping_sub(px) + py * 5) & 0xFF) as u8;
                let alpha = if px < 64 { 255 } else { (py * 2) as u8 };
                src[idx..idx + 4].copy_from_slice(&[blue, green, red, alpha]);
            }
        }

        let mut scratch = TileCodecScratch::default();
        let mut payload = Vec::with_capacity(65_536);
        let view = FrameView::new(&src, width, height, PixelFormat::Bgra8).unwrap();

        for pref in [
            CodecModePreference::Auto,
            CodecModePreference::ForcePredictiveYCoCgR,
        ] {
            dst.fill(0x55);
            let codec = TileCodec::with_preference(pref);
            let rect = Rect::new(0, 0, width, height);
            let hdr = codec
                .encode_tile(view, rect, &mut scratch, &mut payload)
                .unwrap();
            codec
                .decode_tile_into(
                    hdr,
                    &payload,
                    &mut dst,
                    width,
                    height,
                    (width * 4) as usize,
                    PixelFormat::Bgra8,
                    &mut scratch,
                )
                .unwrap();
            assert_eq!(src, dst, "mismatch in mode {pref:?}");
        }
    }

    #[allow(clippy::too_many_lines)]
    #[test]
    fn corrupt_and_truncated_streams_return_err_without_panicking() {
        let codec = TileCodec::new();
        let mut scratch = TileCodecScratch::default();
        let mut dst = vec![0u8; 64 * 64 * 4];

        let bad_cases: &[(TileEncoding, &[u8])] = &[
            (TileEncoding::RawPixels, &[]),
            (TileEncoding::RawPixels, &[1, 2, 3]),
            (TileEncoding::SolidFill, &[1, 2, 3]),
            (TileEncoding::YCoCgRPaletteRle, &[99]),
            (TileEncoding::YCoCgRPaletteRle, &[MODE_PALETTE_YCOCGR, 1, 0]),
            (
                TileEncoding::YCoCgRPaletteRle,
                &[
                    MODE_PALETTE_YCOCGR,
                    2,
                    0x04,
                    0,
                    0,
                    0,
                    0,
                    0,
                    0,
                    0,
                    0,
                    0,
                    0,
                    0x80,
                    0xFF,
                ],
            ),
            (
                TileEncoding::YCoCgRLossless,
                &[MODE_PREDICTIVE_YCOCGR, PLANE_RAW, 1, 2, 3],
            ),
            (
                TileEncoding::YCoCgRLossless,
                &[MODE_PREDICTIVE_YCOCGR, PLANE_LZ, 5, 0xFF, 0xFF],
            ),
        ];
        for &(enc, payload) in bad_cases {
            let hdr = DamageTileHeader::new(0, 0, 8, 8, enc, TileFlags::BGR_ORDER, 0);
            assert!(
                codec
                    .decode_tile_into(
                        hdr,
                        payload,
                        &mut dst,
                        64,
                        64,
                        64 * 4,
                        PixelFormat::Bgra8,
                        &mut scratch
                    )
                    .is_err()
            );
        }

        // Corrupt 1x1 PredictiveYCoCgR tile with Co diff = -256 (`[255, 1]`), which unwraps
        // from pred=0 to +256 (outside valid `[-255, +255]`): must fail for ALL 4 predictors.
        let hdr_1x1 = DamageTileHeader::new(
            0,
            0,
            1,
            1,
            TileEncoding::YCoCgRLossless,
            TileFlags::BGR_ORDER,
            0,
        );
        for pred in [
            Predictor::None,
            Predictor::Left,
            Predictor::Up,
            Predictor::Paeth,
        ] {
            let co_tag = PLANE_RAW | ((pred as u8) << 2);
            let corrupt = [
                MODE_PREDICTIVE_YCOCGR,
                PLANE_CONSTANT,
                128, // Y = 128
                co_tag,
                2, // raw_len = 2 bytes
                255,
                1, // zigzag 511 -> diff = -256 -> unwrap(0, -256) = +256 (invalid!)
                PLANE_CONSTANT,
                0,
                0, // Cg = 0
                PLANE_CONSTANT,
                255, // A = 255
            ];
            let err = codec
                .decode_tile_into(
                    hdr_1x1,
                    &corrupt,
                    &mut dst,
                    64,
                    64,
                    64 * 4,
                    PixelFormat::Bgra8,
                    &mut scratch,
                )
                .unwrap_err();
            assert_eq!(
                err,
                CodecError::CorruptStream("decoded chroma out of range"),
                "predictor {pred:?} failed to reject out-of-range chroma"
            );
        }
    }

    proptest! {
        #[test]
        fn prop_tile_codec_arbitrary_bytes_bit_exact(
            w in 1u32..=32,
            h in 1u32..=32,
            seed in any::<u64>(),
            use_rgba in any::<bool>(),
            force_pred in any::<bool>(),
        ) {
            let fmt = if use_rgba { PixelFormat::Rgba8 } else { PixelFormat::Bgra8 };
            let mut src = vec![0u8; (w * h * 4) as usize];
            let mut s = seed ^ 0x9E37_79B9_7F4A_7C15;
            for b in &mut src {
                s ^= s >> 12;
                s ^= s << 25;
                s ^= s >> 27;
                *b = (s.wrapping_mul(0x2545_F491_4F6C_DD1D) >> 56) as u8;
            }
            let view = FrameView::new(&src, w, h, fmt).unwrap();
            let pref = if force_pred {
                CodecModePreference::ForcePredictiveYCoCgR
            } else {
                CodecModePreference::Auto
            };
            let codec = TileCodec::with_preference(pref);
            let mut scratch = TileCodecScratch::default();
            let mut payload = Vec::with_capacity(8192);
            let rect = Rect::new(0, 0, w, h);
            let hdr = codec.encode_tile(view, rect, &mut scratch, &mut payload).unwrap();

            let mut dst = vec![0u8; src.len()];
            codec
                .decode_tile_into(hdr, &payload, &mut dst, w, h, (w * 4) as usize, fmt, &mut scratch)
                .unwrap();
            prop_assert_eq!(src, dst);
        }
    }
}
