//! Receiver Framebuffer Compositor & Cursor Shape Cache.
//!
//! Safely applies `BlitOp` copies (handling all vertical/horizontal self-overlap
//! cases via `copy_within` memmove semantics), decodes `DamageTile` patches onto
//! the persistent RGBA/BGRA framebuffer with zero steady-state allocations, and
//! maintains an LRU cursor shape cache so cursor motion transmits coordinates only.

use thiserror::Error;

use crate::codec::{
    CodecError, DamageTileHeader, TileCodec, TileCodecScratch, TileEncoding, TileFlags,
};
use crate::history::{
    DEFAULT_TILE_HISTORY_ARENA_BYTES, ReceiverTileHistoryCache, decode_history_ref_payload,
};
use crate::scroll::BlitOp;
use crate::tile::{BYTES_PER_PIXEL, FrameView, PixelFormat, Rect, TileError};

/// Errors produced by `Compositor`.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum CompositorError {
    /// Invalid framebuffer dimensions.
    #[error(transparent)]
    Tile(#[from] TileError),
    /// Lossless tile decoding failed.
    #[error(transparent)]
    Codec(#[from] CodecError),
    /// Blit source or destination rectangle exceeds framebuffer bounds.
    #[error("blit op {op:?} is out of bounds for {fb_w}x{fb_h}")]
    BlitOutOfBounds { op: BlitOp, fb_w: u32, fb_h: u32 },
    /// Raw rect patch exceeds bounds or has an invalid pixel buffer.
    #[error("raw patch {rect:?} is invalid for {fb_w}x{fb_h}")]
    InvalidPatch { rect: Rect, fb_w: u32, fb_h: u32 },
    /// Cursor shape definition has mismatched pixel length.
    #[error("cursor shape {width}x{height} expected {expected} bytes, got {actual}")]
    InvalidCursorShape {
        width: u16,
        height: u16,
        expected: usize,
        actual: usize,
    },
    /// Referenced cursor `shape_id` is not present in the receiver cursor cache.
    #[error("cursor shape id {0:#018x} not found in cache")]
    CursorCacheMiss(u64),
    /// Referenced tile history `(slot, tag16)` is missing or evicted in the receiver cache.
    #[error("tile history cache miss for slot {slot} (tag {tag16:#06x})")]
    HistoryCacheMiss {
        /// Direct-mapped history slot index.
        slot: u16,
        /// Verification tag carried in the `HistoryRef` payload.
        tag16: u16,
    },
}

/// Cached RGBA/BGRA cursor bitmap plus hotspot metadata.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CursorShape {
    /// Deterministic 64-bit content hash identifying this shape.
    pub shape_id: u64,
    /// Width in pixels.
    pub width: u16,
    /// Height in pixels.
    pub height: u16,
    /// Hotspot X offset in pixels.
    pub hotspot_x: u16,
    /// Hotspot Y offset in pixels.
    pub hotspot_y: u16,
    /// Tightly packed 32-bit cursor pixels (`width * height * 4` bytes).
    pub pixels: Vec<u8>,
}

impl CursorShape {
    /// Constructs a `CursorShape` and computes its deterministic 64-bit `shape_id`.
    pub fn new(
        width: u16,
        height: u16,
        hotspot_x: u16,
        hotspot_y: u16,
        pixels: Vec<u8>,
    ) -> Result<Self, CompositorError> {
        let expected = usize::from(width) * usize::from(height) * BYTES_PER_PIXEL;
        if pixels.len() != expected {
            return Err(CompositorError::InvalidCursorShape {
                width,
                height,
                expected,
                actual: pixels.len(),
            });
        }
        let shape_id = compute_cursor_shape_id(width, height, hotspot_x, hotspot_y, &pixels);
        Ok(Self {
            shape_id,
            width,
            height,
            hotspot_x,
            hotspot_y,
            pixels,
        })
    }
}

/// Computes a deterministic 64-bit hash over cursor geometry and pixel bitmap.
pub fn compute_cursor_shape_id(
    width: u16,
    height: u16,
    hotspot_x: u16,
    hotspot_y: u16,
    pixels: &[u8],
) -> u64 {
    const MUL: u64 = 0x9E37_79B1_85EB_CA87;
    let mut h: u64 = 0x9E37_79B9_7F4A_7C15
        ^ (u64::from(width) << 48)
        ^ (u64::from(height) << 32)
        ^ (u64::from(hotspot_x) << 16)
        ^ u64::from(hotspot_y);
    let (words, tail) = pixels.as_chunks::<8>();
    for w in words {
        h = (h ^ u64::from_le_bytes(*w))
            .wrapping_mul(MUL)
            .rotate_left(27);
    }
    if !tail.is_empty() {
        let mut buf = [0u8; 8];
        buf[..tail.len()].copy_from_slice(tail);
        h = (h ^ u64::from_le_bytes(buf))
            .wrapping_mul(MUL)
            .rotate_left(27);
    }
    h ^= h >> 33;
    h = h.wrapping_mul(0xFF51_AFD7_ED55_8CCD);
    h ^= h >> 33;
    h
}

/// Wire cursor update message delivered to the receiver compositor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CursorUpdate {
    /// Hide the hardware/overlay cursor.
    Hide,
    /// Move the active cursor without resending bitmap pixels.
    Move {
        /// X position in framebuffer pixels.
        x: i32,
        /// Y position in framebuffer pixels.
        y: i32,
        /// Cursor visibility flag.
        visible: bool,
    },
    /// Select a previously cached cursor shape by `shape_id` and update position.
    SelectCached {
        /// Cached shape identifier.
        shape_id: u64,
        /// X position in framebuffer pixels.
        x: i32,
        /// Y position in framebuffer pixels.
        y: i32,
        /// Cursor visibility flag.
        visible: bool,
    },
    /// Insert a new cursor shape into the cache, select it, and update position.
    DefineAndSelect {
        /// Full cursor shape bitmap and metadata.
        shape: CursorShape,
        /// X position in framebuffer pixels.
        x: i32,
        /// Y position in framebuffer pixels.
        y: i32,
        /// Cursor visibility flag.
        visible: bool,
    },
}

/// Active receiver cursor state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct CursorState {
    /// Whether the cursor is currently visible.
    pub visible: bool,
    /// X position in framebuffer pixels.
    pub x: i32,
    /// Y position in framebuffer pixels.
    pub y: i32,
    /// Active cached `shape_id`, if any.
    pub active_shape_id: Option<u64>,
}

/// Fixed-capacity LRU cursor shape cache.
#[derive(Debug, Clone)]
pub struct CursorCache {
    capacity: usize,
    entries: Vec<(u64, CursorShape)>,
    tick: u64,
    hits: u64,
    misses: u64,
}

impl CursorCache {
    /// Creates an LRU cursor cache holding up to `capacity` distinct cursor shapes.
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

    /// Maximum number of cached cursor shapes.
    #[inline]
    pub const fn capacity(&self) -> usize {
        self.capacity
    }

    /// Current number of cached cursor shapes.
    #[inline]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Returns `true` if no cursor shapes are cached.
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Total cache hits.
    #[inline]
    pub const fn hits(&self) -> u64 {
        self.hits
    }

    /// Total cache misses.
    #[inline]
    pub const fn misses(&self) -> u64 {
        self.misses
    }

    /// Returns `true` if `shape_id` is currently cached (without mutating LRU order).
    pub fn contains(&self, shape_id: u64) -> bool {
        self.entries.iter().any(|(_, s)| s.shape_id == shape_id)
    }

    /// Looks up `shape_id`, updating LRU timestamp and hit/miss counters.
    pub fn get(&mut self, shape_id: u64) -> Option<&CursorShape> {
        self.tick = self.tick.wrapping_add(1);
        let tick = self.tick;
        if let Some(idx) = self
            .entries
            .iter()
            .position(|(_, s)| s.shape_id == shape_id)
        {
            self.hits += 1;
            self.entries[idx].0 = tick;
            return Some(&self.entries[idx].1);
        }
        self.misses += 1;
        None
    }

    /// Inserts or refreshes a `CursorShape`, evicting the least-recently-used entry when full.
    pub fn insert(&mut self, shape: CursorShape) {
        self.tick = self.tick.wrapping_add(1);
        let tick = self.tick;
        if let Some(entry) = self
            .entries
            .iter_mut()
            .find(|(_, s)| s.shape_id == shape.shape_id)
        {
            entry.0 = tick;
            entry.1 = shape;
            return;
        }
        if self.entries.len() >= self.capacity
            && let Some((lru_idx, _)) = self
                .entries
                .iter()
                .enumerate()
                .min_by_key(|(_, (last_used, _))| *last_used)
        {
            self.entries[lru_idx] = (tick, shape);
            return;
        }
        self.entries.push((tick, shape));
    }
}

/// Maximum number of disjoint dirty rectangles tracked per desktop frame before collapsing to
/// their bounding box (bounds GPU sub-rect upload call count while keeping zero steady-state allocs).
const MAX_TRACKED_DIRTY_RECTS: usize = 64;

/// Receiver persistent framebuffer compositor.
#[derive(Debug, Clone)]
pub struct Compositor {
    width: u32,
    height: u32,
    stride: usize,
    format: PixelFormat,
    framebuffer: Vec<u8>,
    // Lazy mirror. During a desktop transaction readers see this last
    // committed image. Only the dirty bounds are copied at commit.
    committed: Vec<u8>,
    editing: Option<Rect>,
    pending_dirty_rects: Vec<Rect>,
    pending_dirty_overflow: bool,
    last_committed_dirty_rects: Vec<Rect>,
    codec: TileCodec,
    codec_scratch: TileCodecScratch,
    cursor_cache: CursorCache,
    cursor_state: CursorState,
    tile_history: ReceiverTileHistoryCache,
}

impl Compositor {
    /// Creates a new zero-initialized persistent framebuffer compositor.
    pub fn new(width: u32, height: u32, format: PixelFormat) -> Result<Self, CompositorError> {
        Self::with_history_arena(width, height, format, DEFAULT_TILE_HISTORY_ARENA_BYTES)
    }

    /// Creates a new persistent framebuffer compositor with a custom tile history ring arena size.
    pub fn with_history_arena(
        width: u32,
        height: u32,
        format: PixelFormat,
        history_arena_bytes: usize,
    ) -> Result<Self, CompositorError> {
        if width == 0 || height == 0 || width > u32::from(u16::MAX) || height > u32::from(u16::MAX)
        {
            return Err(CompositorError::Tile(TileError::InvalidDimensions {
                width,
                height,
            }));
        }
        let stride = (width as usize) * BYTES_PER_PIXEL;
        let framebuffer = vec![0u8; stride * (height as usize)];
        Ok(Self {
            width,
            height,
            stride,
            format,
            framebuffer,
            committed: Vec::new(),
            editing: None,
            pending_dirty_rects: Vec::with_capacity(MAX_TRACKED_DIRTY_RECTS),
            pending_dirty_overflow: false,
            last_committed_dirty_rects: Vec::with_capacity(MAX_TRACKED_DIRTY_RECTS),
            codec: TileCodec::new(),
            codec_scratch: TileCodecScratch::default(),
            cursor_cache: CursorCache::new(32),
            cursor_state: CursorState::default(),
            tile_history: ReceiverTileHistoryCache::new(history_arena_bytes),
        })
    }

    /// Framebuffer width in pixels.
    #[inline]
    pub const fn width(&self) -> u32 {
        self.width
    }

    /// Framebuffer height in pixels.
    #[inline]
    pub const fn height(&self) -> u32 {
        self.height
    }

    /// Row stride in bytes (`width * 4`).
    #[inline]
    pub const fn stride(&self) -> usize {
        self.stride
    }

    /// Pixel format of the persistent framebuffer.
    #[inline]
    pub const fn format(&self) -> PixelFormat {
        self.format
    }

    /// Returns a read-only byte slice of the persistent framebuffer.
    #[inline]
    pub fn framebuffer(&self) -> &[u8] {
        if self.editing.is_some() {
            &self.committed
        } else {
            &self.framebuffer
        }
    }

    /// Start a logical desktop image. Successive blocks can update pixels
    /// and reference history, but cannot publish pixels until commit.
    pub fn begin_frame(&mut self) {
        debug_assert!(self.editing.is_none());
        if self.committed.len() != self.framebuffer.len() {
            self.committed.clone_from(&self.framebuffer);
        }
        self.editing = Some(Rect::new(0, 0, 0, 0));
        self.pending_dirty_rects.clear();
        self.pending_dirty_overflow = false;
    }

    fn note_write(&mut self, rect: Rect) {
        if let Some(dirty) = &mut self.editing {
            *dirty = dirty.union(rect);
            if !rect.is_empty() && !self.pending_dirty_overflow {
                if self.pending_dirty_rects.len() < MAX_TRACKED_DIRTY_RECTS {
                    self.pending_dirty_rects.push(rect);
                } else {
                    self.pending_dirty_overflow = true;
                    self.pending_dirty_rects.clear();
                }
            }
        } else {
            // A direct write (e.g. importing a video surface) invalidates the mirror and forces
            // full-frame GPU upload on the next presentation.
            self.committed.clear();
            self.last_committed_dirty_rects.clear();
        }
    }

    /// Make the complete image visible and synchronize the reusable mirror.
    pub fn commit_frame(&mut self) {
        if let Some(rect) = self.editing.take() {
            let len = rect.width as usize * BYTES_PER_PIXEL;
            for y in rect.y..rect.bottom() {
                let i = y as usize * self.stride + rect.x as usize * BYTES_PER_PIXEL;
                self.committed[i..i + len].copy_from_slice(&self.framebuffer[i..i + len]);
            }
            self.last_committed_dirty_rects.clear();
            if self.pending_dirty_overflow {
                if !rect.is_empty() {
                    self.last_committed_dirty_rects.push(rect);
                }
            } else {
                self.last_committed_dirty_rects
                    .extend_from_slice(&self.pending_dirty_rects);
            }
            self.pending_dirty_rects.clear();
            self.pending_dirty_overflow = false;
        }
    }

    /// Restore the last published pixels. History is unusable until a new base.
    pub fn abort_frame(&mut self) {
        if self.editing.take().is_some() {
            self.framebuffer.copy_from_slice(&self.committed);
            self.reset_tile_history();
            self.pending_dirty_rects.clear();
            self.pending_dirty_overflow = false;
        }
    }

    /// Dirty pixel rectangles written during the most recently committed desktop frame.
    ///
    /// Empty after resize, direct raw writes, or an empty commit (GPU presenters fall back to
    /// uploading the full frame whenever this slice is empty).
    #[inline]
    pub fn last_committed_dirty_rects(&self) -> &[Rect] {
        &self.last_committed_dirty_rects
    }

    /// Returns a `FrameView` over the persistent framebuffer.
    #[inline]
    pub fn frame_view(&self) -> FrameView<'_> {
        FrameView {
            pixels: self.framebuffer(),
            width: self.width,
            height: self.height,
            stride: self.stride,
            format: self.format,
        }
    }

    /// Current cursor state.
    #[inline]
    pub const fn cursor_state(&self) -> CursorState {
        self.cursor_state
    }

    /// Read-only access to the receiver's cursor shape cache.
    #[inline]
    pub const fn cursor_cache(&self) -> &CursorCache {
        &self.cursor_cache
    }

    /// Read-only access to the receiver's synchronized 1024-slot tile history cache.
    #[inline]
    pub const fn tile_history(&self) -> &ReceiverTileHistoryCache {
        &self.tile_history
    }

    /// Mutable access to the receiver's synchronized 1024-slot tile history cache.
    #[inline]
    pub fn tile_history_mut(&mut self) -> &mut ReceiverTileHistoryCache {
        &mut self.tile_history
    }

    /// Clears all entries in the receiver's tile history cache (retaining arena allocation).
    #[inline]
    pub fn reset_tile_history(&mut self) {
        self.tile_history.reset();
    }

    /// Resizes the persistent framebuffer for a dynamic mid-stream resolution change, zeroing the
    /// new canvas and clearing `tile_history` so stale pre-resize tiles can never be referenced.
    pub fn resize(&mut self, width: u32, height: u32) -> Result<(), CompositorError> {
        if width == 0 || height == 0 || width > u32::from(u16::MAX) || height > u32::from(u16::MAX)
        {
            return Err(CompositorError::Tile(TileError::InvalidDimensions {
                width,
                height,
            }));
        }
        if width == self.width && height == self.height {
            return Ok(());
        }
        let stride = (width as usize) * BYTES_PER_PIXEL;
        let needed = stride * (height as usize);
        self.width = width;
        self.height = height;
        self.stride = stride;
        self.editing = None;
        self.pending_dirty_rects.clear();
        self.pending_dirty_overflow = false;
        self.last_committed_dirty_rects.clear();
        self.committed.clear();
        self.framebuffer.clear();
        self.framebuffer.resize(needed, 0);
        self.tile_history.reset();
        Ok(())
    }

    /// Returns the currently active cached cursor shape, if any.
    pub fn active_cursor_shape(&mut self) -> Option<&CursorShape> {
        let id = self.cursor_state.active_shape_id?;
        self.cursor_cache.get(id)
    }

    /// Safely copies `op.src_rect()` to `op.dst_rect()` in-place on the persistent framebuffer,
    /// handling all self-overlapping vertical and horizontal scroll directions with zero allocations.
    pub fn apply_blit(&mut self, op: BlitOp) -> Result<(), CompositorError> {
        let src_x = u32::from(op.src_x);
        let src_y = u32::from(op.src_y);
        let dst_x = u32::from(op.dst_x);
        let dst_y = u32::from(op.dst_y);
        let w = u32::from(op.width);
        let h = u32::from(op.height);

        if w == 0 || h == 0 {
            return Ok(());
        }
        if src_x.saturating_add(w) > self.width
            || src_y.saturating_add(h) > self.height
            || dst_x.saturating_add(w) > self.width
            || dst_y.saturating_add(h) > self.height
        {
            return Err(CompositorError::BlitOutOfBounds {
                op,
                fb_w: self.width,
                fb_h: self.height,
            });
        }
        if src_x == dst_x && src_y == dst_y {
            return Ok(());
        }

        let row_bytes = (w as usize) * BYTES_PER_PIXEL;
        let src_x_off = (src_x as usize) * BYTES_PER_PIXEL;
        let dst_x_off = (dst_x as usize) * BYTES_PER_PIXEL;
        let stride = self.stride;

        self.note_write(op.dst_rect());
        if dst_y <= src_y {
            // Top-to-bottom handles upward vertical scroll (dst_y < src_y) AND pure horizontal scroll (dst_y == src_y).
            for row in 0..h {
                let s = ((src_y + row) as usize) * stride + src_x_off;
                let d = ((dst_y + row) as usize) * stride + dst_x_off;
                self.framebuffer.copy_within(s..s + row_bytes, d);
            }
        } else {
            // Bottom-to-top handles downward vertical scroll (dst_y > src_y) safely without clobbering source rows.
            for row in (0..h).rev() {
                let s = ((src_y + row) as usize) * stride + src_x_off;
                let d = ((dst_y + row) as usize) * stride + dst_x_off;
                self.framebuffer.copy_within(s..s + row_bytes, d);
            }
        }

        Ok(())
    }

    /// Decodes a lossless `YCoCg-R` (or 4-byte `HistoryRef`) `DamageTile` patch directly onto the
    /// persistent framebuffer with zero steady-state heap allocations.
    pub fn apply_damage_tile(
        &mut self,
        header: DamageTileHeader,
        payload: &[u8],
    ) -> Result<(), CompositorError> {
        let rect = header.rect();
        if rect.right() <= self.width && rect.bottom() <= self.height {
            self.note_write(rect);
        }
        if header.encoding == TileEncoding::HistoryRef {
            if rect.is_empty() || rect.right() > self.width || rect.bottom() > self.height {
                return Err(CompositorError::Codec(CodecError::OutOfBounds {
                    rect,
                    fb_w: self.width,
                    fb_h: self.height,
                }));
            }
            let Some((slot, tag16)) = decode_history_ref_payload(payload) else {
                return Err(CompositorError::Codec(CodecError::CorruptStream(
                    "invalid HistoryRef payload length (expected 4 bytes)",
                )));
            };
            if !self.tile_history.copy_to_framebuffer(
                slot,
                tag16,
                rect,
                &mut self.framebuffer,
                self.stride,
            ) {
                return Err(CompositorError::HistoryCacheMiss { slot, tag16 });
            }
            return Ok(());
        }

        self.codec.decode_tile_into(
            header,
            payload,
            &mut self.framebuffer,
            self.width,
            self.height,
            self.stride,
            self.format,
            &mut self.codec_scratch,
        )?;

        if header.flags.contains(TileFlags::HISTORY_INSERT) {
            let fb_view = FrameView {
                pixels: &self.framebuffer,
                width: self.width,
                height: self.height,
                stride: self.stride,
                format: self.format,
            };
            self.tile_history.insert_from_framebuffer(fb_view, rect);
        }
        Ok(())
    }

    /// Blits a decoded raw pixel rectangle (e.g. from a hardware video slice decoder) onto `rect`.
    pub fn apply_raw_rect(
        &mut self,
        rect: Rect,
        src_pixels: &[u8],
        src_stride: usize,
    ) -> Result<(), CompositorError> {
        if rect.is_empty() || rect.right() > self.width || rect.bottom() > self.height {
            return Err(CompositorError::InvalidPatch {
                rect,
                fb_w: self.width,
                fb_h: self.height,
            });
        }
        let row_bytes = (rect.width as usize) * BYTES_PER_PIXEL;
        let req = if rect.height == 1 {
            row_bytes
        } else {
            ((rect.height as usize) - 1)
                .saturating_mul(src_stride)
                .saturating_add(row_bytes)
        };
        if src_stride < row_bytes || src_pixels.len() < req {
            return Err(CompositorError::InvalidPatch {
                rect,
                fb_w: self.width,
                fb_h: self.height,
            });
        }
        self.note_write(rect);
        let dst_x_off = (rect.x as usize) * BYTES_PER_PIXEL;
        for row in 0..rect.height {
            let s = (row as usize) * src_stride;
            let d = ((rect.y + row) as usize) * self.stride + dst_x_off;
            self.framebuffer[d..d + row_bytes].copy_from_slice(&src_pixels[s..s + row_bytes]);
        }
        Ok(())
    }

    /// Updates cursor position, visibility, and LRU shape cache.
    pub fn update_cursor(&mut self, update: CursorUpdate) -> Result<(), CompositorError> {
        match update {
            CursorUpdate::Hide => {
                self.cursor_state.visible = false;
            }
            CursorUpdate::Move { x, y, visible } => {
                self.cursor_state.x = x;
                self.cursor_state.y = y;
                self.cursor_state.visible = visible;
            }
            CursorUpdate::SelectCached {
                shape_id,
                x,
                y,
                visible,
            } => {
                if self.cursor_cache.get(shape_id).is_none() {
                    return Err(CompositorError::CursorCacheMiss(shape_id));
                }
                self.cursor_state.active_shape_id = Some(shape_id);
                self.cursor_state.x = x;
                self.cursor_state.y = y;
                self.cursor_state.visible = visible;
            }
            CursorUpdate::DefineAndSelect {
                shape,
                x,
                y,
                visible,
            } => {
                let id = shape.shape_id;
                self.cursor_cache.insert(shape);
                self.cursor_state.active_shape_id = Some(id);
                self.cursor_state.x = x;
                self.cursor_state.y = y;
                self.cursor_state.visible = visible;
            }
        }
        Ok(())
    }

    /// Counts how many pixels differ between this framebuffer and `reference`.
    pub fn pixel_diff_count(&self, reference: &[u8]) -> usize {
        debug_assert_eq!(self.framebuffer().len(), reference.len());
        let (a_px, _) = self.framebuffer().as_chunks::<4>();
        let (b_px, _) = reference.as_chunks::<4>();
        a_px.iter().zip(b_px.iter()).filter(|(a, b)| a != b).count()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn apply_blit_all_9_overlap_directions_match_reference_copy() {
        let w = 160u32;
        let h = 120u32;
        let mut initial = vec![0u8; (w * h * 4) as usize];
        for y in 0..h {
            for x in 0..w {
                let i = ((y * w + x) * 4) as usize;
                initial[i..i + 4].copy_from_slice(&[
                    (x & 0xFF) as u8,
                    (y & 0xFF) as u8,
                    ((x ^ y) & 0xFF) as u8,
                    255,
                ]);
            }
        }

        let deltas = [-17i32, 0, 17];
        for &dy in &deltas {
            for &dx in &deltas {
                let mut comp = Compositor::new(w, h, PixelFormat::Bgra8).unwrap();
                comp.apply_raw_rect(Rect::new(0, 0, w, h), &initial, (w * 4) as usize)
                    .unwrap();

                let src_x = 30u16;
                let src_y = 25u16;
                let bw = 80u16;
                let bh = 60u16;
                let dst_x = (i32::from(src_x) + dx) as u16;
                let dst_y = (i32::from(src_y) + dy) as u16;
                let op = BlitOp::new(src_x, src_y, dst_x, dst_y, bw, bh);

                // Reference out-of-place copy from cloned initial buffer.
                let mut expected = initial.clone();
                for row in 0..u32::from(bh) {
                    let s = (((u32::from(src_y) + row) * w + u32::from(src_x)) * 4) as usize;
                    let d = (((u32::from(dst_y) + row) * w + u32::from(dst_x)) * 4) as usize;
                    let len = (u32::from(bw) * 4) as usize;
                    expected[d..d + len].copy_from_slice(&initial[s..s + len]);
                }

                comp.apply_blit(op).unwrap();
                assert_eq!(
                    comp.framebuffer(),
                    expected.as_slice(),
                    "failed for dx={dx}, dy={dy}"
                );
            }
        }
    }

    #[test]
    fn cursor_cache_lru_and_hits() {
        let mut comp = Compositor::new(128, 128, PixelFormat::Rgba8).unwrap();
        let arrow = CursorShape::new(16, 16, 0, 0, vec![0xAA; 16 * 16 * 4]).unwrap();
        let ibeam = CursorShape::new(8, 16, 4, 8, vec![0x55; 8 * 16 * 4]).unwrap();
        let arrow_id = arrow.shape_id;
        let ibeam_id = ibeam.shape_id;
        assert_ne!(arrow_id, ibeam_id);

        comp.update_cursor(CursorUpdate::DefineAndSelect {
            shape: arrow,
            x: 10,
            y: 20,
            visible: true,
        })
        .unwrap();
        comp.update_cursor(CursorUpdate::DefineAndSelect {
            shape: ibeam,
            x: 30,
            y: 40,
            visible: true,
        })
        .unwrap();
        comp.update_cursor(CursorUpdate::SelectCached {
            shape_id: arrow_id,
            x: 50,
            y: 60,
            visible: true,
        })
        .unwrap();
        assert_eq!(comp.cursor_state().active_shape_id, Some(arrow_id));
        assert_eq!(comp.cursor_state().x, 50);
        assert_eq!(comp.cursor_cache().hits(), 1);
        assert!(
            comp.update_cursor(CursorUpdate::SelectCached {
                shape_id: 0xDEAD_BEEF,
                x: 0,
                y: 0,
                visible: true,
            })
            .is_err()
        );
    }

    #[test]
    fn compositor_tracks_committed_dirty_rects_and_clears_on_resize_or_direct_write() {
        let mut comp = Compositor::new(256, 256, PixelFormat::Rgba8).unwrap();
        assert!(comp.last_committed_dirty_rects().is_empty());

        let patch = vec![0xABu8; 32 * 32 * 4];
        let r1 = Rect::new(16, 24, 32, 32);
        let r2 = Rect::new(128, 64, 32, 32);
        comp.begin_frame();
        comp.apply_raw_rect(r1, &patch, 32 * 4).unwrap();
        comp.apply_raw_rect(r2, &patch, 32 * 4).unwrap();
        comp.commit_frame();
        assert_eq!(comp.last_committed_dirty_rects(), &[r1, r2]);

        // Aborted transaction preserves previous committed dirty rects cleanly.
        comp.begin_frame();
        comp.apply_raw_rect(Rect::new(0, 0, 32, 32), &patch, 32 * 4)
            .unwrap();
        comp.abort_frame();
        assert_eq!(comp.last_committed_dirty_rects(), &[r1, r2]);

        // Direct write outside begin_frame clears dirty rects to force full GPU upload.
        comp.apply_raw_rect(Rect::new(0, 0, 32, 32), &patch, 32 * 4)
            .unwrap();
        assert!(comp.last_committed_dirty_rects().is_empty());

        // Resize clears dirty rects.
        comp.begin_frame();
        comp.apply_raw_rect(r1, &patch, 32 * 4).unwrap();
        comp.commit_frame();
        assert_eq!(comp.last_committed_dirty_rects(), &[r1]);
        comp.resize(128, 128).unwrap();
        assert!(comp.last_committed_dirty_rects().is_empty());
    }
}
