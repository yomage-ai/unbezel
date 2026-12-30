//! Tile grid partitioning, deterministic SIMD-friendly 64-bit tile hashing,
//! dirty-tile detection, and tight bounding-rect merging.

use thiserror::Error;

/// Default tile side length in pixels (`64x64`).
pub const DEFAULT_TILE_SIZE: u32 = 64;

/// Bytes per pixel for 32-bit RGBA/BGRA framebuffers.
pub const BYTES_PER_PIXEL: usize = 4;

/// Supported 32-bit packed pixel layouts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PixelFormat {
    /// 8-bit Blue, Green, Red, Alpha (Windows DXGI / macOS `ScreenCaptureKit` native).
    Bgra8,
    /// 8-bit Red, Green, Blue, Alpha.
    Rgba8,
}

impl PixelFormat {
    /// Converts a 4-byte pixel in this format to `(r, g, b, a)`.
    #[inline]
    pub const fn unpack_rgba(self, px: [u8; 4]) -> (u8, u8, u8, u8) {
        match self {
            Self::Bgra8 => (px[2], px[1], px[0], px[3]),
            Self::Rgba8 => (px[0], px[1], px[2], px[3]),
        }
    }

    /// Converts `(r, g, b, a)` into a 4-byte pixel in this format.
    #[inline]
    pub const fn pack_rgba(self, r: u8, g: u8, b: u8, a: u8) -> [u8; 4] {
        match self {
            Self::Bgra8 => [b, g, r, a],
            Self::Rgba8 => [r, g, b, a],
        }
    }
}

/// Axis-aligned pixel rectangle within a framebuffer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct Rect {
    /// Left X coordinate in pixels.
    pub x: u32,
    /// Top Y coordinate in pixels.
    pub y: u32,
    /// Width in pixels.
    pub width: u32,
    /// Height in pixels.
    pub height: u32,
}

impl Rect {
    /// Constructs a new rectangle.
    #[inline]
    pub const fn new(x: u32, y: u32, width: u32, height: u32) -> Self {
        Self {
            x,
            y,
            width,
            height,
        }
    }

    /// Returns `true` if either dimension is zero.
    #[inline]
    pub const fn is_empty(self) -> bool {
        self.width == 0 || self.height == 0
    }

    /// Exclusive right X coordinate (`x + width`).
    #[inline]
    pub const fn right(self) -> u32 {
        self.x.saturating_add(self.width)
    }

    /// Exclusive bottom Y coordinate (`y + height`).
    #[inline]
    pub const fn bottom(self) -> u32 {
        self.y.saturating_add(self.height)
    }

    /// Area in pixels.
    #[inline]
    pub const fn area(self) -> u64 {
        (self.width as u64) * (self.height as u64)
    }

    /// Returns `true` if `(px, py)` lies inside `self`.
    #[inline]
    pub const fn contains_point(self, px: u32, py: u32) -> bool {
        px >= self.x && px < self.right() && py >= self.y && py < self.bottom()
    }

    /// Returns `true` if `other` is completely contained within `self`.
    #[inline]
    pub const fn contains_rect(self, other: Self) -> bool {
        !other.is_empty()
            && other.x >= self.x
            && other.y >= self.y
            && other.right() <= self.right()
            && other.bottom() <= self.bottom()
    }

    /// Returns `true` if `self` and `other` have a non-empty intersection.
    #[inline]
    pub const fn intersects(self, other: Self) -> bool {
        !self.is_empty()
            && !other.is_empty()
            && self.x < other.right()
            && other.x < self.right()
            && self.y < other.bottom()
            && other.y < self.bottom()
    }

    /// Computes the intersection rectangle, if non-empty.
    #[inline]
    pub const fn intersection(self, other: Self) -> Option<Self> {
        let x0 = if self.x > other.x { self.x } else { other.x };
        let y0 = if self.y > other.y { self.y } else { other.y };
        let x1 = if self.right() < other.right() {
            self.right()
        } else {
            other.right()
        };
        let y1 = if self.bottom() < other.bottom() {
            self.bottom()
        } else {
            other.bottom()
        };
        if x0 < x1 && y0 < y1 {
            Some(Self::new(x0, y0, x1 - x0, y1 - y0))
        } else {
            None
        }
    }

    /// Computes the tight bounding rectangle enclosing both `self` and `other`.
    #[inline]
    #[must_use]
    pub const fn union(self, other: Self) -> Self {
        if self.is_empty() {
            return other;
        }
        if other.is_empty() {
            return self;
        }
        let x0 = if self.x < other.x { self.x } else { other.x };
        let y0 = if self.y < other.y { self.y } else { other.y };
        let x1 = if self.right() > other.right() {
            self.right()
        } else {
            other.right()
        };
        let y1 = if self.bottom() > other.bottom() {
            self.bottom()
        } else {
            other.bottom()
        };
        Self::new(x0, y0, x1 - x0, y1 - y0)
    }
}

/// Errors produced by tile grid validation and frame views.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum TileError {
    /// Frame dimensions must be non-zero and fit in `u16` wire coordinates.
    #[error("invalid frame dimensions {width}x{height}")]
    InvalidDimensions { width: u32, height: u32 },
    /// Tile size must be a power of two in `16..=128`.
    #[error("invalid tile size {0}; expected power of two in 16..=128")]
    InvalidTileSize(u32),
    /// Row stride is smaller than `width * 4`.
    #[error("row stride {stride} is smaller than minimum row bytes {min_stride}")]
    InvalidStride { stride: usize, min_stride: usize },
    /// Pixel buffer is too small for the declared height and stride.
    #[error("pixel buffer length {actual} is smaller than required {required}")]
    BufferTooSmall { actual: usize, required: usize },
    /// Frame dimensions do not match the configured grid dimensions.
    #[error("frame dimensions {actual_w}x{actual_h} do not match grid {expected_w}x{expected_h}")]
    DimensionMismatch {
        expected_w: u32,
        expected_h: u32,
        actual_w: u32,
        actual_h: u32,
    },
}

/// Read-only view over a 32-bit BGRA/RGBA framebuffer.
#[derive(Debug, Clone, Copy)]
pub struct FrameView<'a> {
    /// Raw pixel storage.
    pub pixels: &'a [u8],
    /// Frame width in pixels.
    pub width: u32,
    /// Frame height in pixels.
    pub height: u32,
    /// Byte stride between consecutive rows.
    pub stride: usize,
    /// Channel order of each 4-byte pixel.
    pub format: PixelFormat,
}

impl<'a> FrameView<'a> {
    /// Creates a tightly packed view (`stride == width * 4`).
    pub fn new(
        pixels: &'a [u8],
        width: u32,
        height: u32,
        format: PixelFormat,
    ) -> Result<Self, TileError> {
        let stride = (width as usize).saturating_mul(BYTES_PER_PIXEL);
        Self::with_stride(pixels, width, height, stride, format)
    }

    /// Creates a view with an explicit row byte stride.
    pub fn with_stride(
        pixels: &'a [u8],
        width: u32,
        height: u32,
        stride: usize,
        format: PixelFormat,
    ) -> Result<Self, TileError> {
        if width == 0 || height == 0 || width > u32::from(u16::MAX) || height > u32::from(u16::MAX)
        {
            return Err(TileError::InvalidDimensions { width, height });
        }
        let min_stride = (width as usize).saturating_mul(BYTES_PER_PIXEL);
        if stride < min_stride {
            return Err(TileError::InvalidStride { stride, min_stride });
        }
        let required = if height == 1 {
            min_stride
        } else {
            ((height as usize) - 1)
                .saturating_mul(stride)
                .saturating_add(min_stride)
        };
        if pixels.len() < required {
            return Err(TileError::BufferTooSmall {
                actual: pixels.len(),
                required,
            });
        }
        Ok(Self {
            pixels,
            width,
            height,
            stride,
            format,
        })
    }

    /// Returns the exact `width * 4` byte slice for row `y`.
    #[inline]
    pub fn row_bytes(&self, y: u32) -> &'a [u8] {
        let start = (y as usize) * self.stride;
        let len = (self.width as usize) * BYTES_PER_PIXEL;
        &self.pixels[start..start + len]
    }

    /// Returns the 4-byte pixel at `(x, y)`.
    #[inline]
    pub fn pixel_at(&self, x: u32, y: u32) -> [u8; 4] {
        let idx = (y as usize) * self.stride + (x as usize) * BYTES_PER_PIXEL;
        [
            self.pixels[idx],
            self.pixels[idx + 1],
            self.pixels[idx + 2],
            self.pixels[idx + 3],
        ]
    }
}

/// Grid coordinate of a tile.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct TileCoord {
    /// Column index (`0..cols`).
    pub tx: u32,
    /// Row index (`0..rows`).
    pub ty: u32,
}

impl TileCoord {
    /// Creates a new tile coordinate.
    #[inline]
    pub const fn new(tx: u32, ty: u32) -> Self {
        Self { tx, ty }
    }
}

/// Fast mixing constants (64-bit `SplitMix` / xxHash-inspired odd primes).
const HASH_M1: u64 = 0x9E37_79B1_85EB_CA87;
const HASH_M2: u64 = 0xC2B2_AE3D_27D4_EB4F;
const SEED0: u64 = 0x9E37_79B9_7F4A_7C15;
const SEED1: u64 = 0xBF58_476D_1CE4_E5B9;
const SEED2: u64 = 0x94D0_49BB_1331_11EB;
const SEED3: u64 = 0xD6E8_FEB8_6659_FD93;

/// Finalizes 4 independent hash lanes into a single high-avalanche 64-bit hash.
#[inline]
const fn finalize_lanes(lanes: [u64; 4], mix_meta: u64) -> u64 {
    let mut h = lanes[0]
        ^ lanes[1].rotate_left(13)
        ^ lanes[2].rotate_left(29)
        ^ lanes[3].rotate_left(47)
        ^ mix_meta;
    h ^= h >> 33;
    h = h.wrapping_mul(0xFF51_AFD7_ED55_8CCD);
    h ^= h >> 33;
    h = h.wrapping_mul(0xC4CE_B9FE_1A85_EC53);
    h ^= h >> 33;
    h
}

/// Updates 4 independent `u64` hash accumulators over a contiguous row segment.
///
/// Uses `slice::as_chunks::<32>()` so LLVM unrolls and vectorizes across 4 lanes
/// with zero `unsafe` code and zero bounds checks in the inner loop.
#[inline]
fn mix_row_segment(lanes: &mut [u64; 4], row_seg: &[u8], row_tag: u64) {
    let mut h0 = lanes[0];
    let mut h1 = lanes[1];
    let mut h2 = lanes[2];
    let mut h3 = lanes[3];

    let (quads, rem32) = row_seg.as_chunks::<32>();
    for chunk in quads {
        let w0 = u64::from_le_bytes([
            chunk[0], chunk[1], chunk[2], chunk[3], chunk[4], chunk[5], chunk[6], chunk[7],
        ]);
        let w1 = u64::from_le_bytes([
            chunk[8], chunk[9], chunk[10], chunk[11], chunk[12], chunk[13], chunk[14], chunk[15],
        ]);
        let w2 = u64::from_le_bytes([
            chunk[16], chunk[17], chunk[18], chunk[19], chunk[20], chunk[21], chunk[22], chunk[23],
        ]);
        let w3 = u64::from_le_bytes([
            chunk[24], chunk[25], chunk[26], chunk[27], chunk[28], chunk[29], chunk[30], chunk[31],
        ]);

        h0 = (h0 ^ w0).wrapping_mul(HASH_M1).rotate_left(27);
        h1 = (h1 ^ w1).wrapping_mul(HASH_M2).rotate_left(31);
        h2 = (h2 ^ w2).wrapping_mul(HASH_M1).rotate_left(23);
        h3 = (h3 ^ w3).wrapping_mul(HASH_M2).rotate_left(29);
    }

    let (words, tail) = rem32.as_chunks::<8>();
    for (idx, word) in words.iter().enumerate() {
        let w = u64::from_le_bytes(*word);
        match idx {
            0 => h0 = (h0 ^ w).wrapping_mul(HASH_M1).rotate_left(27),
            1 => h1 = (h1 ^ w).wrapping_mul(HASH_M2).rotate_left(31),
            _ => h2 = (h2 ^ w).wrapping_mul(HASH_M1).rotate_left(23),
        }
    }

    if !tail.is_empty() {
        let mut buf = [0u8; 8];
        buf[..tail.len()].copy_from_slice(tail);
        let w = u64::from_le_bytes(buf);
        h3 = (h3 ^ w).wrapping_mul(HASH_M2).rotate_left(29);
    }

    // Mix row position so vertical swaps of identical rows within a tile never collide.
    h0 = (h0 ^ row_tag).wrapping_mul(HASH_M2);
    lanes[0] = h0;
    lanes[1] = h1;
    lanes[2] = h2;
    lanes[3] = h3;
}

/// Deterministically hashes an arbitrary pixel rectangle within `frame`.
pub fn hash_rect(frame: FrameView<'_>, rect: Rect) -> u64 {
    let mut lanes = [SEED0, SEED1, SEED2, SEED3];
    let x_byte_start = (rect.x as usize) * BYTES_PER_PIXEL;
    let x_byte_end = (rect.right() as usize) * BYTES_PER_PIXEL;
    for y_rel in 0..rect.height {
        let row = frame.row_bytes(rect.y + y_rel);
        let seg = &row[x_byte_start..x_byte_end];
        mix_row_segment(&mut lanes, seg, u64::from(y_rel) + 1);
    }
    let meta = (u64::from(rect.width) << 32) | u64::from(rect.height);
    finalize_lanes(lanes, meta)
}

/// Fast row-segment hash returning `(hash, is_uniform)` where `is_uniform` is true
/// iff every 32-bit pixel in `row_seg` equals the first 32-bit pixel.
#[inline]
pub fn hash_row_strip(row_seg: &[u8]) -> (u64, bool) {
    debug_assert!(row_seg.len().is_multiple_of(BYTES_PER_PIXEL));
    if row_seg.is_empty() {
        return (0, true);
    }
    let first_px = u32::from_le_bytes([row_seg[0], row_seg[1], row_seg[2], row_seg[3]]);
    let first_pair = u64::from(first_px) | (u64::from(first_px) << 32);

    let mut h0 = SEED0;
    let mut h1 = SEED1;
    let mut h2 = SEED2;
    let mut h3 = SEED3;
    let mut diff_acc: u64 = 0;

    let (quads, rem32) = row_seg.as_chunks::<32>();
    for chunk in quads {
        let w0 = u64::from_le_bytes([
            chunk[0], chunk[1], chunk[2], chunk[3], chunk[4], chunk[5], chunk[6], chunk[7],
        ]);
        let w1 = u64::from_le_bytes([
            chunk[8], chunk[9], chunk[10], chunk[11], chunk[12], chunk[13], chunk[14], chunk[15],
        ]);
        let w2 = u64::from_le_bytes([
            chunk[16], chunk[17], chunk[18], chunk[19], chunk[20], chunk[21], chunk[22], chunk[23],
        ]);
        let w3 = u64::from_le_bytes([
            chunk[24], chunk[25], chunk[26], chunk[27], chunk[28], chunk[29], chunk[30], chunk[31],
        ]);
        diff_acc |= (w0 ^ first_pair) | (w1 ^ first_pair) | (w2 ^ first_pair) | (w3 ^ first_pair);
        h0 = (h0 ^ w0).wrapping_mul(HASH_M1).rotate_left(27);
        h1 = (h1 ^ w1).wrapping_mul(HASH_M2).rotate_left(31);
        h2 = (h2 ^ w2).wrapping_mul(HASH_M1).rotate_left(23);
        h3 = (h3 ^ w3).wrapping_mul(HASH_M2).rotate_left(29);
    }

    let (words, tail) = rem32.as_chunks::<8>();
    for (idx, word) in words.iter().enumerate() {
        let w = u64::from_le_bytes(*word);
        diff_acc |= w ^ first_pair;
        match idx {
            0 => h0 = (h0 ^ w).wrapping_mul(HASH_M1).rotate_left(27),
            1 => h1 = (h1 ^ w).wrapping_mul(HASH_M2).rotate_left(31),
            _ => h2 = (h2 ^ w).wrapping_mul(HASH_M1).rotate_left(23),
        }
    }

    if tail.len() == 4 {
        let px = u32::from_le_bytes([tail[0], tail[1], tail[2], tail[3]]);
        diff_acc |= u64::from(px ^ first_px);
        h3 = (h3 ^ u64::from(px)).wrapping_mul(HASH_M2).rotate_left(29);
    }

    let hash = finalize_lanes([h0, h1, h2, h3], row_seg.len() as u64);
    (hash, diff_acc == 0)
}

/// Pre-allocated tile grid tracker that hashes frames sequentially row-by-row
/// and computes dirty tiles with zero heap allocations in steady state.
#[derive(Debug, Clone)]
pub struct TileGrid {
    width: u32,
    height: u32,
    tile_size: u32,
    cols: u32,
    rows: u32,
    prev_hashes: Vec<u64>,
    curr_hashes: Vec<u64>,
    dirty_flags: Vec<bool>,
    dirty_tiles: Vec<TileCoord>,
    lane_accum: Vec<[u64; 4]>,
    scan_flags: Vec<bool>,
    scanned_cols: Vec<u32>,
    has_prev: bool,
}

impl TileGrid {
    /// Creates a new tile grid for the given frame dimensions and tile size.
    pub fn new(width: u32, height: u32, tile_size: u32) -> Result<Self, TileError> {
        if width == 0 || height == 0 || width > u32::from(u16::MAX) || height > u32::from(u16::MAX)
        {
            return Err(TileError::InvalidDimensions { width, height });
        }
        if !tile_size.is_power_of_two() || !(16..=128).contains(&tile_size) {
            return Err(TileError::InvalidTileSize(tile_size));
        }
        let cols = width.div_ceil(tile_size);
        let rows = height.div_ceil(tile_size);
        let total = (cols as usize) * (rows as usize);
        Ok(Self {
            width,
            height,
            tile_size,
            cols,
            rows,
            prev_hashes: vec![0u64; total],
            curr_hashes: vec![0u64; total],
            dirty_flags: vec![false; total],
            dirty_tiles: Vec::with_capacity(total),
            lane_accum: vec![[0u64; 4]; cols as usize],
            scan_flags: vec![false; total],
            scanned_cols: Vec::with_capacity(cols as usize),
            has_prev: false,
        })
    }

    /// Frame width in pixels.
    #[inline]
    pub const fn width(&self) -> u32 {
        self.width
    }

    /// Frame height in pixels.
    #[inline]
    pub const fn height(&self) -> u32 {
        self.height
    }

    /// Tile side length in pixels.
    #[inline]
    pub const fn tile_size(&self) -> u32 {
        self.tile_size
    }

    /// Number of tile columns.
    #[inline]
    pub const fn cols(&self) -> u32 {
        self.cols
    }

    /// Number of tile rows.
    #[inline]
    pub const fn rows(&self) -> u32 {
        self.rows
    }

    /// Total number of tiles in the grid.
    #[inline]
    pub const fn tile_count(&self) -> usize {
        (self.cols as usize) * (self.rows as usize)
    }

    /// Linear tile index for `(tx, ty)`.
    #[inline]
    pub const fn tile_index(&self, tx: u32, ty: u32) -> usize {
        (ty as usize) * (self.cols as usize) + (tx as usize)
    }

    /// Indices touched by an in-bounds move rectangle, including partial tiles.
    pub(crate) fn indices_in(&self, rect: Rect) -> impl Iterator<Item = usize> + use<> {
        let size = self.tile_size;
        let cols = self.cols as usize;
        let columns = rect.x / size..rect.right().div_ceil(size);
        (rect.y / size..rect.bottom().div_ceil(size))
            .flat_map(move |y| columns.clone().map(move |x| y as usize * cols + x as usize))
    }

    /// Pixel rectangle covered by tile `(tx, ty)` (clipped to frame dimensions).
    #[inline]
    pub const fn tile_rect(&self, tx: u32, ty: u32) -> Rect {
        let x = tx * self.tile_size;
        let y = ty * self.tile_size;
        let rem_w = self.width - x;
        let rem_h = self.height - y;
        let w = if rem_w < self.tile_size {
            rem_w
        } else {
            self.tile_size
        };
        let h = if rem_h < self.tile_size {
            rem_h
        } else {
            self.tile_size
        };
        Rect::new(x, y, w, h)
    }

    /// Resets previous frame state so the next frame marks all tiles dirty.
    pub fn reset(&mut self) {
        self.has_prev = false;
        self.dirty_flags.fill(false);
        self.dirty_tiles.clear();
    }

    fn hash_frame_into_curr(&mut self, frame: FrameView<'_>) -> Result<(), TileError> {
        if frame.width != self.width || frame.height != self.height {
            return Err(TileError::DimensionMismatch {
                expected_w: self.width,
                expected_h: self.height,
                actual_w: frame.width,
                actual_h: frame.height,
            });
        }

        let cols = self.cols as usize;
        let tile_size = self.tile_size;
        let tile_bytes = (tile_size as usize) * BYTES_PER_PIXEL;
        let row_bytes_len = (self.width as usize) * BYTES_PER_PIXEL;

        // Stream top-to-bottom across tile bands for 100% sequential DRAM access.
        for ty in 0..self.rows {
            let y0 = ty * tile_size;
            let tile_h = (self.height - y0).min(tile_size);
            self.lane_accum.fill([SEED0, SEED1, SEED2, SEED3]);

            for y_rel in 0..tile_h {
                let row = frame.row_bytes(y0 + y_rel);
                let row_tag = u64::from(y_rel) + 1;
                let mut byte_off = 0usize;
                for acc in &mut self.lane_accum {
                    let end = (byte_off + tile_bytes).min(row_bytes_len);
                    mix_row_segment(acc, &row[byte_off..end], row_tag);
                    byte_off = end;
                }
            }

            let base_idx = (ty as usize) * cols;
            for tx in 0..self.cols {
                let x0 = tx * tile_size;
                let tile_w = (self.width - x0).min(tile_size);
                let meta = (u64::from(tile_w) << 32) | u64::from(tile_h);
                self.curr_hashes[base_idx + tx as usize] =
                    finalize_lanes(self.lane_accum[tx as usize], meta);
            }
        }
        Ok(())
    }

    /// Synchronizes stored tile hashes to `frame` and clears all dirty markers without emitting a
    /// diff (e.g. after a hardware video fast-path frame replaced the screen). Zero heap allocations.
    pub fn sync_hashes(&mut self, frame: FrameView<'_>) -> Result<(), TileError> {
        self.hash_frame_into_curr(frame)?;
        std::mem::swap(&mut self.prev_hashes, &mut self.curr_hashes);
        self.has_prev = true;
        self.dirty_flags.fill(false);
        self.dirty_tiles.clear();
        Ok(())
    }

    /// Hashes `frame` sequentially row-by-row, diffs against the previous frame,
    /// and updates the internal dirty tile set with zero heap allocations.
    ///
    /// Returns the number of dirty tiles (`0` means static/idle frame).
    pub fn diff_frame(&mut self, frame: FrameView<'_>) -> Result<usize, TileError> {
        self.hash_frame_into_curr(frame)?;

        let cols = self.cols as usize;
        self.dirty_tiles.clear();
        if self.has_prev {
            for ty in 0..self.rows {
                let base = (ty as usize) * cols;
                for tx in 0..self.cols {
                    let idx = base + tx as usize;
                    let dirty = self.curr_hashes[idx] != self.prev_hashes[idx];
                    self.dirty_flags[idx] = dirty;
                    if dirty {
                        self.dirty_tiles.push(TileCoord::new(tx, ty));
                    }
                }
            }
        } else {
            self.dirty_flags.fill(true);
            for ty in 0..self.rows {
                for tx in 0..self.cols {
                    self.dirty_tiles.push(TileCoord::new(tx, ty));
                }
            }
            self.has_prev = true;
        }

        // O(1) swap so `prev_hashes` holds the current frame's hashes for the next call.
        std::mem::swap(&mut self.prev_hashes, &mut self.curr_hashes);
        Ok(self.dirty_tiles.len())
    }

    /// Hashes and diffs ONLY the tiles intersecting at least one clamped rectangle in `dirty_rects`,
    /// preserving identical tile hashes and row-major dirty ordering to [`Self::diff_frame`] with
    /// zero heap allocations.
    ///
    /// Falls back safely to full-frame [`Self::diff_frame`] whenever `!self.has_prev`,
    /// `dirty_rects` is empty (or produces zero clamped tiles), or the intersecting tile set
    /// covers `>= 75%` of the tile grid.
    pub fn diff_frame_dirty_rects(
        &mut self,
        frame: FrameView<'_>,
        dirty_rects: &[Rect],
    ) -> Result<usize, TileError> {
        if frame.width != self.width || frame.height != self.height {
            return Err(TileError::DimensionMismatch {
                expected_w: self.width,
                expected_h: self.height,
                actual_w: frame.width,
                actual_h: frame.height,
            });
        }
        if !self.has_prev || dirty_rects.is_empty() {
            return self.diff_frame(frame);
        }

        let cols = self.cols as usize;
        let total = self.tile_count();
        let tile_size = self.tile_size;
        self.scan_flags.fill(false);

        let mut scanned_tiles = 0usize;
        let mut min_ty = self.rows;
        let mut max_ty = 0u32;

        for &rect in dirty_rects {
            if rect.is_empty() || rect.x >= self.width || rect.y >= self.height {
                continue;
            }
            let x0 = rect.x;
            let y0 = rect.y;
            let x1 = rect.right().min(self.width);
            let y1 = rect.bottom().min(self.height);
            if x0 >= x1 || y0 >= y1 {
                continue;
            }
            let tx0 = x0 / tile_size;
            let ty0 = y0 / tile_size;
            let tx1 = x1.div_ceil(tile_size).min(self.cols);
            let ty1 = y1.div_ceil(tile_size).min(self.rows);
            min_ty = min_ty.min(ty0);
            max_ty = max_ty.max(ty1.saturating_sub(1));
            for ty in ty0..ty1 {
                let base = (ty as usize) * cols;
                for tx in tx0..tx1 {
                    let idx = base + tx as usize;
                    if !self.scan_flags[idx] {
                        self.scan_flags[idx] = true;
                        scanned_tiles += 1;
                    }
                }
            }
        }

        // Fall back to sequential full-frame streaming scan when rects are empty/out-of-bounds
        // or cover >= 75% of the tile grid.
        if scanned_tiles == 0 || scanned_tiles.saturating_mul(4) >= total.saturating_mul(3) {
            return self.diff_frame(frame);
        }

        self.dirty_flags.fill(false);
        self.dirty_tiles.clear();

        let tile_bytes = (tile_size as usize) * BYTES_PER_PIXEL;
        let row_bytes_len = (self.width as usize) * BYTES_PER_PIXEL;

        for ty in min_ty..=max_ty {
            let base = (ty as usize) * cols;
            self.scanned_cols.clear();
            for tx in 0..self.cols {
                if self.scan_flags[base + tx as usize] {
                    self.scanned_cols.push(tx);
                    self.lane_accum[tx as usize] = [SEED0, SEED1, SEED2, SEED3];
                }
            }
            if self.scanned_cols.is_empty() {
                continue;
            }

            let y0 = ty * tile_size;
            let tile_h = (self.height - y0).min(tile_size);
            for y_rel in 0..tile_h {
                let row = frame.row_bytes(y0 + y_rel);
                let row_tag = u64::from(y_rel) + 1;
                for &tx in &self.scanned_cols {
                    let byte_start = (tx as usize) * tile_bytes;
                    let byte_end = (byte_start + tile_bytes).min(row_bytes_len);
                    mix_row_segment(
                        &mut self.lane_accum[tx as usize],
                        &row[byte_start..byte_end],
                        row_tag,
                    );
                }
            }

            for &tx in &self.scanned_cols {
                let x0 = tx * tile_size;
                let tile_w = (self.width - x0).min(tile_size);
                let meta = (u64::from(tile_w) << 32) | u64::from(tile_h);
                let new_hash = finalize_lanes(self.lane_accum[tx as usize], meta);
                let idx = base + tx as usize;
                if new_hash != self.prev_hashes[idx] {
                    self.prev_hashes[idx] = new_hash;
                    self.dirty_flags[idx] = true;
                    self.dirty_tiles.push(TileCoord::new(tx, ty));
                }
            }
        }

        Ok(self.dirty_tiles.len())
    }

    /// Returns whether the grid has processed at least one frame.
    #[inline]
    pub const fn has_previous(&self) -> bool {
        self.has_prev
    }

    /// Slice of dirty tile coordinates from the latest `diff_frame` (or post-mutation).
    #[inline]
    pub fn dirty_tiles(&self) -> &[TileCoord] {
        &self.dirty_tiles
    }

    /// Returns the dirty flag array (`cols * rows`, row-major).
    #[inline]
    pub fn dirty_flags(&self) -> &[bool] {
        &self.dirty_flags
    }

    /// Mutable access to dirty flags (caller should call `rebuild_dirty_list` afterwards).
    #[inline]
    pub fn dirty_flags_mut(&mut self) -> &mut [bool] {
        &mut self.dirty_flags
    }

    /// Rebuilds the compact `dirty_tiles` list from `dirty_flags` without allocating.
    pub fn rebuild_dirty_list(&mut self) {
        self.dirty_tiles.clear();
        let cols = self.cols as usize;
        for ty in 0..self.rows {
            let base = (ty as usize) * cols;
            for tx in 0..self.cols {
                if self.dirty_flags[base + tx as usize] {
                    self.dirty_tiles.push(TileCoord::new(tx, ty));
                }
            }
        }
    }

    /// Returns the tight pixel bounding rectangle of all currently dirty tiles, if any.
    pub fn dirty_bounding_rect(&self) -> Option<Rect> {
        if self.dirty_tiles.is_empty() {
            return None;
        }
        let mut min_tx = u32::MAX;
        let mut min_ty = u32::MAX;
        let mut max_tx = 0u32;
        let mut max_ty = 0u32;
        for &coord in &self.dirty_tiles {
            min_tx = min_tx.min(coord.tx);
            min_ty = min_ty.min(coord.ty);
            max_tx = max_tx.max(coord.tx);
            max_ty = max_ty.max(coord.ty);
        }
        let top_left = self.tile_rect(min_tx, min_ty);
        let bottom_right = self.tile_rect(max_tx, max_ty);
        Some(top_left.union(bottom_right))
    }

    /// Returns the latest committed tile hashes (row-major `cols * rows`).
    #[inline]
    pub fn hashes(&self) -> &[u64] {
        &self.prev_hashes
    }
}

/// Merges horizontally and vertically adjacent rectangles in-place into tight
/// larger rectangles while respecting `max_area` and `max_width`/`max_height`.
///
/// Operates completely in-place with zero heap allocations.
pub fn merge_adjacent_rects(rects: &mut Vec<Rect>, max_width: u32, max_height: u32, max_area: u64) {
    rects.retain(|r| !r.is_empty());
    if rects.len() <= 1 {
        return;
    }

    // Pass 1: horizontal merging of rects sharing identical `(y, height)`.
    rects.sort_unstable_by_key(|r| (r.y, r.height, r.x));
    let mut write = 0usize;
    for read in 1..rects.len() {
        let prev = rects[write];
        let curr = rects[read];
        if prev.y == curr.y && prev.height == curr.height && prev.right() == curr.x {
            let new_w = prev.width.saturating_add(curr.width);
            let new_area = u64::from(new_w) * u64::from(prev.height);
            if new_w <= max_width && new_area <= max_area {
                rects[write].width = new_w;
                continue;
            }
        }
        write += 1;
        rects[write] = curr;
    }
    rects.truncate(write + 1);

    if rects.len() <= 1 {
        return;
    }

    // Pass 2: vertical merging of rects sharing identical `(x, width)`.
    rects.sort_unstable_by_key(|r| (r.x, r.width, r.y));
    let mut write = 0usize;
    for read in 1..rects.len() {
        let prev = rects[write];
        let curr = rects[read];
        if prev.x == curr.x && prev.width == curr.width && prev.bottom() == curr.y {
            let new_h = prev.height.saturating_add(curr.height);
            let new_area = u64::from(prev.width) * u64::from(new_h);
            if new_h <= max_height && new_area <= max_area {
                rects[write].height = new_h;
                continue;
            }
        }
        write += 1;
        rects[write] = curr;
    }
    rects.truncate(write + 1);

    // Deterministic scanline ordering for output stability.
    rects.sort_unstable_by_key(|r| (r.y, r.x));
}

/// Coalesces nearby rectangles along the same horizontal band (e.g. words along a newly
/// exposed scroll line) when union overhead is tiny (`<= max_slack_area` pixels), saving
/// per-tile headers and palette duplication while keeping distant regions separate.
///
/// Operates completely in-place with zero heap allocations.
pub fn coalesce_nearby_rects(
    rects: &mut Vec<Rect>,
    max_width: u32,
    max_height: u32,
    max_area: u64,
    max_slack_area: u64,
) {
    merge_adjacent_rects(rects, max_width, max_height, max_area);
    if rects.len() <= 1 {
        return;
    }

    // Sort top-to-bottom, then left-to-right; greedily coalesce into active horizontal bands.
    rects.sort_unstable_by_key(|r| (r.y, r.x));
    let mut out_len = 1usize;
    for read in 1..rects.len() {
        let curr = rects[read];
        let mut merged = false;
        // Scan existing open bands from most recent backwards (bounded check, fast O(1) typical).
        let search_start = out_len.saturating_sub(8);
        for slot in (search_start..out_len).rev() {
            let prev = rects[slot];
            let vertical_close = prev.y <= curr.bottom().saturating_add(4)
                && curr.y <= prev.bottom().saturating_add(4);
            if !vertical_close {
                continue;
            }
            let u = prev.union(curr);
            let height_ok = u.height <= prev.height.max(curr.height).saturating_add(8);
            let inter_area = prev.intersection(curr).map_or(0, Rect::area);
            let covered = prev.area() + curr.area() - inter_area;
            let slack = u.area().saturating_sub(covered);

            if height_ok
                && u.width <= max_width
                && u.height <= max_height
                && u.area() <= max_area
                && slack <= max_slack_area
            {
                rects[slot] = u;
                merged = true;
                break;
            }
        }
        if !merged {
            rects[out_len] = curr;
            out_len += 1;
        }
    }
    rects.truncate(out_len);
    rects.sort_unstable_by_key(|r| (r.y, r.x));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tile_grid_static_and_single_pixel_change() {
        let w = 200u32;
        let h = 140u32;
        let mut buf = vec![0x2Au8; (w * h * 4) as usize];
        let mut grid = TileGrid::new(w, h, 64).unwrap();
        assert_eq!(grid.cols(), 4);
        assert_eq!(grid.rows(), 3);

        // First frame marks all 12 tiles dirty.
        let view = FrameView::new(&buf, w, h, PixelFormat::Bgra8).unwrap();
        assert_eq!(grid.diff_frame(view).unwrap(), 12);

        // Identical second frame -> 0 dirty tiles.
        let view = FrameView::new(&buf, w, h, PixelFormat::Bgra8).unwrap();
        assert_eq!(grid.diff_frame(view).unwrap(), 0);

        // Flip 1 bit in tile (2, 1) at pixel (130, 70).
        let idx = ((70 * w + 130) * 4) as usize;
        buf[idx] ^= 1;
        let view = FrameView::new(&buf, w, h, PixelFormat::Bgra8).unwrap();
        assert_eq!(grid.diff_frame(view).unwrap(), 1);
        assert_eq!(grid.dirty_tiles(), &[TileCoord::new(2, 1)]);

        // Verify streaming hash matches standalone `hash_rect`.
        let r = grid.tile_rect(2, 1);
        assert_eq!(grid.hashes()[grid.tile_index(2, 1)], hash_rect(view, r));
    }

    #[test]
    fn merge_adjacent_rects_combines_strips_and_blocks() {
        let mut rects = vec![
            Rect::new(0, 0, 64, 16),
            Rect::new(64, 0, 64, 16),
            Rect::new(128, 0, 64, 16),
            Rect::new(0, 16, 64, 16),
            Rect::new(64, 16, 64, 16),
            Rect::new(128, 16, 64, 16),
        ];
        merge_adjacent_rects(&mut rects, 1920, 1080, 65_536);
        assert_eq!(rects, vec![Rect::new(0, 0, 192, 32)]);
    }

    #[test]
    fn hash_row_strip_uniform_detection() {
        let mut row = vec![0u8; 256];
        for px in row.as_chunks_mut::<4>().0 {
            px.copy_from_slice(&[10, 20, 30, 255]);
        }
        let (h1, uniform1) = hash_row_strip(&row);
        assert!(uniform1);

        row[100] = 99;
        let (h2, uniform2) = hash_row_strip(&row);
        assert!(!uniform2);
        assert_ne!(h1, h2);
    }

    #[test]
    fn sync_hashes_clears_dirty_and_prevents_false_diff_on_next_identical_frame() {
        let w = 128u32;
        let h = 128u32;
        let mut grid = TileGrid::new(w, h, 64).unwrap();
        let frame_a = vec![10u8; (w * h * 4) as usize];
        let frame_b = vec![99u8; (w * h * 4) as usize];

        let view_a = FrameView::new(&frame_a, w, h, PixelFormat::Bgra8).unwrap();
        assert_eq!(grid.diff_frame(view_a).unwrap(), 4);

        let view_b = FrameView::new(&frame_b, w, h, PixelFormat::Bgra8).unwrap();
        grid.sync_hashes(view_b).unwrap();
        assert!(grid.has_previous());
        assert!(grid.dirty_tiles().is_empty());

        // Subsequent diff against the synced frame must report 0 dirty tiles.
        assert_eq!(grid.diff_frame(view_b).unwrap(), 0);
    }

    #[test]
    fn diff_frame_dirty_rects_matches_full_diff_and_clamps_bounds() {
        let w = 260u32; // non-multiple of 64 (5x4 = 20 tiles)
        let h = 200u32;
        let mut buf = vec![0x33u8; (w * h * 4) as usize];
        let mut full = TileGrid::new(w, h, 64).unwrap();
        let mut partial = TileGrid::new(w, h, 64).unwrap();

        // Initial frame without previous hashes falls back safely to full scan.
        let v0 = FrameView::new(&buf, w, h, PixelFormat::Bgra8).unwrap();
        assert_eq!(
            partial
                .diff_frame_dirty_rects(v0, &[Rect::new(0, 0, 16, 16)])
                .unwrap(),
            20
        );
        assert_eq!(full.diff_frame(v0).unwrap(), 20);
        assert_eq!(partial.hashes(), full.hashes());

        // Modify two small disjoint regions, including a right/bottom edge tile and OOB clamp.
        for &(px, py) in &[(70u32, 66u32), (255u32, 196u32)] {
            let off = ((py * w + px) * 4) as usize;
            buf[off] ^= 0x5A;
            buf[off + 1] ^= 0xA5;
        }
        let dirty = [
            Rect::new(64, 64, 16, 16),
            Rect::new(250, 190, 500, 500), // extends past frame bounds
            Rect::new(999, 999, 32, 32),   // completely OOB -> ignored
            Rect::new(0, 0, 0, 32),        // empty -> ignored
            Rect::new(0, 0, 32, 32),       // unchanged tile -> must not be marked dirty
        ];
        let v1 = FrameView::new(&buf, w, h, PixelFormat::Bgra8).unwrap();
        assert_eq!(partial.diff_frame_dirty_rects(v1, &dirty).unwrap(), 2);
        assert_eq!(full.diff_frame(v1).unwrap(), 2);
        assert_eq!(partial.dirty_tiles(), full.dirty_tiles());
        assert_eq!(partial.dirty_flags(), full.dirty_flags());
        assert_eq!(partial.hashes(), full.hashes());

        // Subsequent full diff on the same buffer reports 0 dirty tiles (hashes stay 100% synced).
        assert_eq!(partial.diff_frame(v1).unwrap(), 0);

        // >= 75% tile coverage falls back cleanly to full-frame diff even if change is outside rect.
        let off = ((195 * w + 5) * 4) as usize;
        buf[off] ^= 0xFF;
        let v2 = FrameView::new(&buf, w, h, PixelFormat::Bgra8).unwrap();
        // Covers 16 of 20 tiles (80% >= 75%), omitting bottom-left tile (0, 3) where the edit is.
        let big_rects = [Rect::new(0, 0, w, 192), Rect::new(64, 192, w - 64, 8)];
        assert_eq!(partial.diff_frame_dirty_rects(v2, &big_rects).unwrap(), 1);
        assert_eq!(full.diff_frame(v2).unwrap(), 1);
        assert_eq!(partial.dirty_tiles(), full.dirty_tiles());
        assert_eq!(partial.hashes(), full.hashes());
    }
}
