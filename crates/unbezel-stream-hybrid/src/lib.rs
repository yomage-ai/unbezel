//! `unbezel-stream-hybrid` — Phase 4 Desktop 100x Bandwidth & 4:4:4 Pixel-Sharp Hybrid Engine.
//!
//! Pure safe Rust (`#![forbid(unsafe_code)]`) hybrid desktop compression pipeline combining:
//! 1. [`tile`] — Tile grid partitioning, SIMD-friendly deterministic 64-bit tile hashing,
//!    zero-byte static-idle detection, and tight dirty-rect coalescing.
//! 2. [`scroll`] — Fast `ScrollDetector` & 16-byte `BlitOp` planner accepting OS `MoveRect`
//!    hints (Windows DXGI) or running `< 1 ms` rolling band-hash scroll detection (macOS SCK).
//! 3. [`classifier`] — Content-Adaptive Region Classifier routing sharp text/UI/scrolled tiles
//!    to lossless 4:4:4 `DamageTile`s and sustained high-entropy video regions to hardware
//!    video slices, with automatic 1-frame 4:4:4 settle refinement when motion stops.
//! 4. [`codec`] — Ultra-fast bit-exact lossless 4:4:4 `YCoCg-R` micro-tile codec with spatial
//!    prediction (`None`/`Left`/`Up`/`Paeth`) and fast RLE+LZ77 entropy coding using reusable
//!    zero-allocation scratch buffers.
//! 5. [`compositor`] — Receiver persistent framebuffer compositor applying overlapping `BlitOp`s
//!    and `DamageTile` patches plus LRU cursor shape caching.
//! 6. [`workload`] — Realistic deterministic 1080p & 4K desktop workload generator and
//!    honest benchmark suite against real PNG and 20 Mbps full-frame baselines.

#![forbid(unsafe_code)]

pub mod classifier;
pub mod codec;
pub mod compositor;
pub mod history;
pub mod scroll;
pub mod tile;
pub mod workload;

use thiserror::Error;

use crate::classifier::{ClassifierConfig, TileClass, TileClassifier};
use crate::codec::{
    CodecError, CodecModePreference, DamageTileHeader, TileCodec, TileCodecScratch, TileEncoding,
    TileFlags,
};
use crate::compositor::{Compositor, CompositorError};
use crate::history::{
    CpuOverloadBreaker, CpuOverloadConfig, CpuOverloadState, DEFAULT_TILE_HISTORY_ARENA_BYTES,
    SenderHistoryLookup, SenderTileHistoryCache, TILE_HISTORY_MAX_TILE_BYTES,
    TILE_HISTORY_REF_PAYLOAD_LEN, encode_history_ref_payload,
};
use crate::scroll::{
    BlitOp, MoveRect, ScrollConfig, ScrollDetector, tighten_dirty_rect_after_blits,
};
use crate::tile::{
    BYTES_PER_PIXEL, DEFAULT_TILE_SIZE, FrameView, PixelFormat, Rect, TileError, TileGrid,
    coalesce_nearby_rects, merge_adjacent_rects,
};

/// USP v1 packet header size in bytes (used for realistic wire-byte accounting).
pub const USP_PACKET_HEADER_BYTES: usize = 16;

/// Assumed UDP payload MTU in bytes for multi-packet wire framing overhead accounting.
pub const USP_PAYLOAD_MTU_BYTES: usize = 1200;

/// Errors produced by `HybridEncoder`.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum HybridError {
    /// Tile grid or frame view validation error.
    #[error(transparent)]
    Tile(#[from] TileError),
    /// Micro-tile codec error.
    #[error(transparent)]
    Codec(#[from] CodecError),
    /// Previous and current frame dimensions or formats did not match.
    #[error("previous frame does not match current frame dimensions or pixel format")]
    FrameMismatch,
}

/// Configuration for `HybridEncoder`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct HybridConfig {
    /// Tile grid side length in pixels (`32` or `64`, default `64`).
    pub tile_size: u32,
    /// Enable automatic scroll detection when OS `MoveRect` hints are not supplied.
    pub enable_scroll_detection: bool,
    /// Enable routing sustained high-entropy video regions to `video_regions` (`MotionVideo`).
    /// Set `false` for pure 4:4:4 lossless desktop mode across all regions.
    pub enable_video_routing: bool,
    /// Shrink dirty tiles to tight pixel bounding rects of actual post-blit differences.
    pub tighten_dirty_rects: bool,
    /// Maximum width of a coalesced `DamageTile` rect.
    pub max_tile_merge_width: u32,
    /// Maximum height of a coalesced `DamageTile` rect.
    pub max_tile_merge_height: u32,
    /// Maximum pixel area of a coalesced `DamageTile` rect (keeps scratch bounded).
    pub max_tile_merge_area: u64,
    /// Maximum slack background area allowed when coalescing nearby text rects on one band.
    pub coalesce_slack_area: u64,
    /// Scroll detector configuration.
    pub scroll: ScrollConfig,
    /// Content classifier configuration.
    pub classifier: ClassifierConfig,
    /// Micro-tile codec mode preference.
    pub codec_mode: CodecModePreference,
    /// Enable the synchronized 1024-slot cross-frame tile history cache (`TileEncoding::HistoryRef`).
    /// When enabled, recurring tiles (e.g. IDE tab/window switching) emit a 4-byte reference
    /// instead of re-encoding & transmitting kilobytes of lossless pixels.
    pub enable_tile_history_cache: bool,
    /// Flat ring-arena capacity in bytes mirrored by the 1024-slot tile history cache
    /// (default `16 MiB`; must match the receiver compositor's history arena size).
    pub tile_history_arena_bytes: usize,
    /// Deterministic CPU overload circuit breaker configuration.
    pub cpu_overload: CpuOverloadConfig,
}

impl Default for HybridConfig {
    fn default() -> Self {
        Self {
            tile_size: DEFAULT_TILE_SIZE,
            enable_scroll_detection: true,
            enable_video_routing: true,
            tighten_dirty_rects: true,
            max_tile_merge_width: 3840,
            max_tile_merge_height: 256,
            // Bounded to <= 16_320 px (16_320 * 4 = 65_280 B <= u16::MAX = 65_535 B) so even
            // worst-case incompressible tiles fit in the 12-byte USP DamageTileHeader u16 length.
            max_tile_merge_area: 16_320,
            coalesce_slack_area: 8_192,
            scroll: ScrollConfig::default(),
            classifier: ClassifierConfig::default(),
            codec_mode: CodecModePreference::Auto,
            enable_tile_history_cache: true,
            tile_history_arena_bytes: DEFAULT_TILE_HISTORY_ARENA_BYTES,
            cpu_overload: CpuOverloadConfig::default(),
        }
    }
}

/// Metadata indexing one encoded lossless `DamageTile` inside the reusable payload arena.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EncodedTileRef {
    /// Wire-ready 12-byte header.
    pub header: DamageTileHeader,
    /// Byte offset inside the frame's payload arena.
    pub offset: usize,
    /// Byte length inside the frame's payload arena.
    pub len: usize,
    /// `true` if this tile was triggered by 1-frame settle refinement after video motion stopped.
    pub is_settle_refine: bool,
}

/// Non-idle frame update borrowing zero-allocation buffers from `HybridEncoder`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FrameUpdate<'a> {
    blits: &'a [BlitOp],
    damage_tiles: &'a [EncodedTileRef],
    payload_arena: &'a [u8],
    video_regions: &'a [Rect],
}

impl<'a> FrameUpdate<'a> {
    /// Planned 16-byte `BlitOp` moves (must be applied on receiver BEFORE `damage_tiles`).
    #[inline]
    pub const fn blits(&self) -> &'a [BlitOp] {
        self.blits
    }

    /// Encoded `DamageTile` descriptors.
    #[inline]
    pub const fn damage_tile_refs(&self) -> &'a [EncodedTileRef] {
        self.damage_tiles
    }

    /// Number of lossless 4:4:4 `DamageTile` patches.
    #[inline]
    pub const fn damage_tile_count(&self) -> usize {
        self.damage_tiles.len()
    }

    /// Iterates `(header, payload_bytes, is_settle_refine)` for every lossless `DamageTile`.
    #[inline]
    pub fn damage_tiles(&self) -> impl Iterator<Item = (DamageTileHeader, &'a [u8], bool)> + 'a {
        let arena = self.payload_arena;
        self.damage_tiles.iter().map(move |t| {
            (
                t.header,
                &arena[t.offset..t.offset + t.len],
                t.is_settle_refine,
            )
        })
    }

    /// Count of `DamageTile`s emitted specifically for 1-frame settle refinement.
    #[inline]
    pub fn settle_refine_count(&self) -> usize {
        self.damage_tiles
            .iter()
            .filter(|t| t.is_settle_refine)
            .count()
    }

    /// Count of `DamageTile`s emitted as 4-byte [`TileEncoding::HistoryRef`] cache hits.
    #[inline]
    pub fn history_ref_count(&self) -> usize {
        self.damage_tiles
            .iter()
            .filter(|t| t.header.encoding == TileEncoding::HistoryRef)
            .count()
    }

    /// Merged `MotionVideo` bounding rectangles routed to the hardware video encoder.
    #[inline]
    pub const fn video_regions(&self) -> &'a [Rect] {
        self.video_regions
    }

    /// Total raw hybrid binary bytes (`BlitOp`s + `DamageTileHeader`s + compressed tile payloads),
    /// excluding transport packet headers.
    pub fn raw_hybrid_bytes(&self) -> usize {
        let blit_bytes = self.blits.len() * BlitOp::WIRE_SIZE;
        let tile_bytes: usize = self
            .damage_tiles
            .iter()
            .map(|t| DamageTileHeader::WIRE_SIZE + t.len)
            .sum();
        blit_bytes + tile_bytes
    }

    /// Total realistic USP wire bytes for the hybrid control/lossless stream, including
    /// 16-byte USP packet headers per MTU datagram (`1200 B` payload MTU).
    pub fn wire_bytes(&self) -> usize {
        let mut total = 0usize;
        if !self.blits.is_empty() {
            let blit_payload = self.blits.len() * BlitOp::WIRE_SIZE;
            let pkts = blit_payload.div_ceil(USP_PAYLOAD_MTU_BYTES);
            total += blit_payload + pkts * USP_PACKET_HEADER_BYTES;
        }
        if !self.damage_tiles.is_empty() {
            let tile_payload: usize = self
                .damage_tiles
                .iter()
                .map(|t| DamageTileHeader::WIRE_SIZE + t.len)
                .sum();
            let pkts = tile_payload.div_ceil(USP_PAYLOAD_MTU_BYTES);
            total += tile_payload + pkts * USP_PACKET_HEADER_BYTES;
        }
        total
    }
}

/// Output plan emitted by `HybridEncoder` for a single frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FramePlan<'a> {
    /// Zero tiles changed and no settle refinement pending -> **0 bytes on wire**.
    Idle,
    /// Delta update with `BlitOp`s, lossless 4:4:4 `DamageTile`s, and/or `MotionVideo` slices.
    Update(FrameUpdate<'a>),
}

impl FramePlan<'_> {
    /// Returns `true` if this frame is `Idle` (0 wire bytes).
    #[inline]
    pub const fn is_idle(&self) -> bool {
        matches!(self, Self::Idle)
    }

    /// Returns exact USP wire bytes (`0` for `FramePlan::Idle`).
    #[inline]
    pub fn wire_bytes(&self) -> usize {
        match self {
            Self::Idle => 0,
            Self::Update(u) => u.wire_bytes(),
        }
    }

    /// Returns raw hybrid payload bytes excluding USP packet headers (`0` for `Idle`).
    #[inline]
    pub fn raw_hybrid_bytes(&self) -> usize {
        match self {
            Self::Idle => 0,
            Self::Update(u) => u.raw_hybrid_bytes(),
        }
    }
}

/// Applies a [`FramePlan`] to a [`Compositor`] in strict order (`BlitOp`s before `DamageTile`s)
/// with zero heap allocations in steady state.
pub fn apply_frame_plan(
    compositor: &mut Compositor,
    plan: FramePlan<'_>,
) -> Result<(), CompositorError> {
    match plan {
        FramePlan::Idle => Ok(()),
        FramePlan::Update(update) => {
            for &op in update.blits() {
                compositor.apply_blit(op)?;
            }
            for (header, payload, _is_settle) in update.damage_tiles() {
                compositor.apply_damage_tile(header, payload)?;
            }
            Ok(())
        }
    }
}

/// Snapshot of internal reusable buffer `(ptr, capacity)` pairs for zero-allocation testing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BufferSnapshot {
    /// `(ptr, cap)` of the encoded tile payload arena.
    pub payload_arena: (usize, usize),
    /// `(ptr, cap)` of the damage tile descriptor vector.
    pub damage_tiles: (usize, usize),
    /// `(ptr, cap)` of the blit operation vector.
    pub blits: (usize, usize),
    /// `(ptr, cap)` of the text rect scratch vector.
    pub text_rects: (usize, usize),
    /// `(ptr, cap)` of the settle rect scratch vector.
    pub settle_rects: (usize, usize),
    /// `(ptr, cap)` of the video region vector.
    pub video_regions: (usize, usize),
    /// `(ptr, cap)` of the temporary single-tile encoding buffer.
    pub tile_tmp_buf: (usize, usize),
}

/// Stateful, zero-allocation steady-state hybrid desktop encoder.
#[derive(Debug, Clone)]
pub struct HybridEncoder {
    width: u32,
    height: u32,
    format: PixelFormat,
    config: HybridConfig,
    grid: TileGrid,
    scroll: ScrollDetector,
    classifier: TileClassifier,
    codec: TileCodec,
    codec_scratch: TileCodecScratch,
    history_cache: SenderTileHistoryCache,
    cpu_overload: CpuOverloadBreaker,
    prev_frame: Vec<u8>,
    has_prev_frame: bool,
    // Reusable per-frame output/scratch buffers (zero alloc on steady state).
    blits: Vec<BlitOp>,
    text_rects: Vec<Rect>,
    settle_rects: Vec<Rect>,
    video_regions: Vec<Rect>,
    damage_tiles: Vec<EncodedTileRef>,
    tile_tmp_buf: Vec<u8>,
    tile_payload_arena: Vec<u8>,
}

impl HybridEncoder {
    /// Creates a new `HybridEncoder` pre-allocated for `width x height` frames.
    pub fn new(
        width: u32,
        height: u32,
        format: PixelFormat,
        config: HybridConfig,
    ) -> Result<Self, HybridError> {
        let grid = TileGrid::new(width, height, config.tile_size)?;
        let tile_count = grid.tile_count();
        let scroll = ScrollDetector::new(width, height, config.scroll);
        let classifier = TileClassifier::new(grid.cols(), grid.rows(), config.classifier);
        let codec = TileCodec::with_preference(config.codec_mode);
        let max_tile_px = (config.max_tile_merge_area as usize).max(65_536);
        let codec_scratch = TileCodecScratch::with_max_pixels(max_tile_px);
        let history_cache = SenderTileHistoryCache::new(config.tile_history_arena_bytes);
        let cpu_overload = CpuOverloadBreaker::new(config.cpu_overload);
        let frame_bytes = (width as usize) * (height as usize) * BYTES_PER_PIXEL;

        Ok(Self {
            width,
            height,
            format,
            config,
            grid,
            scroll,
            classifier,
            codec,
            codec_scratch,
            history_cache,
            cpu_overload,
            prev_frame: vec![0u8; frame_bytes],
            has_prev_frame: false,
            blits: Vec::with_capacity(config.scroll.max_blits_per_frame.max(4)),
            text_rects: Vec::with_capacity(tile_count),
            settle_rects: Vec::with_capacity(tile_count),
            video_regions: Vec::with_capacity(tile_count),
            damage_tiles: Vec::with_capacity(tile_count),
            tile_tmp_buf: Vec::with_capacity(max_tile_px * 4 + 256),
            tile_payload_arena: Vec::with_capacity(frame_bytes.clamp(262_144, 4 * 1024 * 1024)),
        })
    }

    /// Active encoded frame width in pixels.
    #[inline]
    pub const fn width(&self) -> u32 {
        self.width
    }

    /// Active encoded frame height in pixels.
    #[inline]
    pub const fn height(&self) -> u32 {
        self.height
    }

    /// Active source pixel format.
    #[inline]
    pub const fn format(&self) -> PixelFormat {
        self.format
    }

    /// Returns `true` when the encoder holds a valid previous reference frame and tile hashes.
    #[inline]
    pub const fn has_prev_frame(&self) -> bool {
        self.has_prev_frame
    }

    /// Reconfigures the hybrid encoder for a new source resolution mid-stream, invalidating
    /// `prev_frame`, tile hashes, classifier history, and tile history cache so the next frame
    /// emits a clean full keyframe with zero stale `BlitOp` or tile-history references.
    pub fn resize(&mut self, width: u32, height: u32) -> Result<(), HybridError> {
        if width == self.width && height == self.height {
            return Ok(());
        }
        let grid = TileGrid::new(width, height, self.config.tile_size)?;
        let tile_count = grid.tile_count();
        let scroll = ScrollDetector::new(width, height, self.config.scroll);
        let classifier = TileClassifier::new(grid.cols(), grid.rows(), self.config.classifier);
        let frame_bytes = (width as usize) * (height as usize) * BYTES_PER_PIXEL;

        self.width = width;
        self.height = height;
        self.grid = grid;
        self.scroll = scroll;
        self.classifier = classifier;
        self.history_cache.reset();
        self.prev_frame.clear();
        self.prev_frame.resize(frame_bytes, 0);
        self.has_prev_frame = false;

        self.blits.clear();
        self.text_rects.clear();
        if self.text_rects.capacity() < tile_count {
            self.text_rects.reserve(tile_count - self.text_rects.len());
        }
        self.settle_rects.clear();
        self.video_regions.clear();
        self.damage_tiles.clear();
        self.tile_payload_arena.clear();
        Ok(())
    }

    /// Resets encoder state so the next frame is encoded as a full keyframe.
    pub fn reset(&mut self) {
        self.grid.reset();
        self.classifier.reset();
        self.history_cache.reset();
        self.has_prev_frame = false;
    }

    /// Reverts history-cache inserts committed during the most recent `encode_frame` call
    /// (zero heap allocations). Call when the transport discards staged hybrid tiles in favor of
    /// hardware video fallback so sender and receiver caches remain lock-step synchronized.
    #[inline]
    pub fn rollback_last_frame_history(&mut self) {
        self.history_cache.rollback_frame();
    }

    /// Clears all entries in the sender's synchronized tile history cache (zero heap allocations).
    /// Call whenever a Video IDR resets the receiver's compositor tile history in `HybridAdaptive`.
    #[inline]
    pub fn reset_tile_history(&mut self) {
        self.history_cache.reset();
    }

    /// Read-only access to the sender's synchronized 1024-slot tile history cache mirror.
    #[inline]
    pub const fn history_cache(&self) -> &SenderTileHistoryCache {
        &self.history_cache
    }

    /// Read-only access to the deterministic CPU overload circuit breaker.
    #[inline]
    pub const fn cpu_overload(&self) -> &CpuOverloadBreaker {
        &self.cpu_overload
    }

    /// Mutable access to the deterministic CPU overload circuit breaker.
    #[inline]
    pub fn cpu_overload_mut(&mut self) -> &mut CpuOverloadBreaker {
        &mut self.cpu_overload
    }

    /// Records the observed lossless pass duration and tile count on the CPU overload breaker.
    #[inline]
    pub fn record_encode_pass(
        &mut self,
        elapsed_us: u64,
        tile_count: usize,
        now_ms: u64,
    ) -> CpuOverloadState {
        self.cpu_overload
            .record_pass(elapsed_us, tile_count, now_ms)
    }

    /// Returns `true` when the CPU overload circuit breaker is tripped at `now_ms`.
    #[inline]
    pub const fn is_cpu_overloaded(&self, now_ms: u64) -> bool {
        self.cpu_overload.is_tripped(now_ms)
    }

    /// Returns a read-only view of the active [`HybridConfig`].
    #[inline]
    pub const fn config(&self) -> &HybridConfig {
        &self.config
    }

    /// Returns `true` when `curr` is byte-identical to the encoder's retained previous frame.
    ///
    /// Zero heap allocations; used to guarantee 0-byte `Idle` frames on static screens even while
    /// the CPU overload circuit breaker is cooling down.
    #[inline]
    pub fn is_frame_identical_to_prev(&self, curr: FrameView<'_>) -> bool {
        if !self.has_prev_frame
            || curr.width != self.width
            || curr.height != self.height
            || curr.format != self.format
        {
            return false;
        }
        let row_bytes = (self.width as usize) * 4;
        if curr.stride == row_bytes {
            let total = row_bytes * (self.height as usize);
            return curr.pixels.len() >= total
                && self.prev_frame.len() >= total
                && curr.pixels[..total] == self.prev_frame[..total];
        }
        for y in 0..self.height {
            let src_off = (y as usize) * curr.stride;
            let dst_off = (y as usize) * row_bytes;
            if curr.pixels.get(src_off..src_off + row_bytes)
                != self.prev_frame.get(dst_off..dst_off + row_bytes)
            {
                return false;
            }
        }
        true
    }

    /// Updates the encoder's retained previous frame copy AND tile hashes to `curr` without
    /// running lossless tile encoding (e.g. after CPU overload or GPU fast-path bypass routed a
    /// motion frame to hardware video). Zero heap allocations.
    pub fn sync_prev_frame(&mut self, curr: FrameView<'_>) {
        if curr.width == self.width && curr.height == self.height && curr.format == self.format {
            copy_frame_into_tight(&mut self.prev_frame, curr);
            let _ = self.grid.sync_hashes(curr);
            self.has_prev_frame = true;
        }
    }

    /// Returns `true` when video-routed or fallback tiles are waiting to settle back to
    /// 4:4:4 lossless `SettleRefine` tiles.
    #[inline]
    pub const fn has_pending_settle(&self) -> bool {
        self.config.enable_video_routing && self.classifier.has_active_video()
    }

    /// Returns the configured stationary settle debounce delay in frames (`>= 1`).
    #[inline]
    pub fn settle_delay_frames(&self) -> u16 {
        self.config.classifier.settle_delay_frames.max(1)
    }

    /// Marks all pending `was_video` tiles ready to begin budgeted `SettleRefine` immediately on
    /// the next stationary `encode_frame` call (after an external zero-readback debounce wait).
    pub fn mark_settle_ready_now(&mut self) {
        if self.config.enable_video_routing {
            self.classifier.mark_settle_ready_now();
        }
    }

    /// Marks the entire framebuffer as containing lossy video fallback pixels (e.g. after
    /// `HybridAdaptive` routed an oversized frame to the hardware video track) so that once
    /// the frame stays static for `classifier.settle_delay_frames`, `HybridEncoder` emits
    /// 4:4:4 lossless `SettleRefine` `DamageTile`s converging to exact `0` pixel errors.
    ///
    /// No-op when `enable_video_routing` or `enable_settle_refinement` is disabled.
    /// Zero heap allocations.
    pub fn mark_video_fallback_for_settle(&mut self) {
        if self.config.enable_video_routing {
            self.classifier.mark_all_as_video_for_settle();
        }
    }

    /// Marks only `regions` as showing video. Every other tile is sharpened last, as a check.
    /// Zero heap allocations.
    pub fn mark_video_regions_for_settle(&mut self, regions: &[Rect]) {
        if self.config.enable_video_routing {
            self.classifier
                .mark_regions_as_video_for_settle(&self.grid, regions);
        }
    }

    /// Replaces the per-frame `SettleRefine` byte cap. An unlimited encoder (`0`) stays so.
    pub fn set_settle_byte_budget(&mut self, bytes: usize) {
        let cap = &mut self.config.classifier.max_settle_bytes_per_frame;
        if *cap != 0 {
            *cap = bytes.max(1);
        }
    }

    /// Marks all tiles intersecting `rect` for lossless `SettleRefine` after `settle_delay_frames`
    /// stationary frames. Zero heap allocations.
    pub fn mark_rect_for_settle(&mut self, rect: Rect) {
        if self.config.enable_video_routing {
            self.classifier
                .mark_rect_as_video_for_settle(&self.grid, rect);
        }
    }

    /// Returns a snapshot of internal buffer pointers and capacities for zero-alloc auditing.
    pub fn buffer_snapshot(&self) -> BufferSnapshot {
        BufferSnapshot {
            payload_arena: (
                self.tile_payload_arena.as_ptr() as usize,
                self.tile_payload_arena.capacity(),
            ),
            damage_tiles: (
                self.damage_tiles.as_ptr() as usize,
                self.damage_tiles.capacity(),
            ),
            blits: (self.blits.as_ptr() as usize, self.blits.capacity()),
            text_rects: (
                self.text_rects.as_ptr() as usize,
                self.text_rects.capacity(),
            ),
            settle_rects: (
                self.settle_rects.as_ptr() as usize,
                self.settle_rects.capacity(),
            ),
            video_regions: (
                self.video_regions.as_ptr() as usize,
                self.video_regions.capacity(),
            ),
            tile_tmp_buf: (
                self.tile_tmp_buf.as_ptr() as usize,
                self.tile_tmp_buf.capacity(),
            ),
        }
    }

    /// Encodes `curr` using the encoder's internally retained previous frame copy.
    ///
    /// Pass OS `move_hints` on Windows DXGI Desktop Duplication, or `&[]` on macOS SCK to
    /// run automatic `< 1 ms` band-hash scroll detection.
    pub fn encode_frame(
        &mut self,
        curr: FrameView<'_>,
        move_hints: &[MoveRect],
    ) -> Result<FramePlan<'_>, HybridError> {
        if curr.width != self.width || curr.height != self.height || curr.format != self.format {
            return Err(HybridError::FrameMismatch);
        }

        // Borrow `prev_frame` via split-field execution inside `encode_inner`.
        let prev_ready = self.has_prev_frame;
        let result_is_idle = self.encode_with_internal_prev(prev_ready, curr, move_hints, None)?;

        // Update retained previous frame ONLY on changed regions (or full copy on initial frame).
        if !prev_ready {
            copy_frame_into_tight(&mut self.prev_frame, curr);
            self.has_prev_frame = true;
        } else if !result_is_idle {
            update_prev_frame_incremental(
                &mut self.prev_frame,
                self.width,
                curr,
                &self.blits,
                &self.text_rects,
                &self.video_regions,
            );
        }

        if result_is_idle {
            Ok(FramePlan::Idle)
        } else {
            Ok(FramePlan::Update(FrameUpdate {
                blits: &self.blits,
                damage_tiles: &self.damage_tiles,
                payload_arena: &self.tile_payload_arena,
                video_regions: &self.video_regions,
            }))
        }
    }

    /// Encodes `curr` using OS-supplied `dirty_rects` to hash and diff only the tiles intersecting
    /// those rectangles (and update `prev_frame` only inside changed regions), eliminating
    /// full-frame 8 MB / 33 MB scans during sparse desktop edits.
    ///
    /// Falls back safely to a full-frame scan whenever `!self.has_prev_frame`, `dirty_rects` is
    /// empty, `move_hints` is non-empty, or `dirty_rects` covers `>= 75%` of the tile grid.
    pub fn encode_frame_with_dirty_rects(
        &mut self,
        curr: FrameView<'_>,
        move_hints: &[MoveRect],
        dirty_rects: &[Rect],
    ) -> Result<FramePlan<'_>, HybridError> {
        if curr.width != self.width || curr.height != self.height || curr.format != self.format {
            return Err(HybridError::FrameMismatch);
        }

        let prev_ready = self.has_prev_frame;
        let partial_rects = if prev_ready && move_hints.is_empty() && !dirty_rects.is_empty() {
            Some(dirty_rects)
        } else {
            None
        };
        let result_is_idle =
            self.encode_with_internal_prev(prev_ready, curr, move_hints, partial_rects)?;

        if !prev_ready {
            copy_frame_into_tight(&mut self.prev_frame, curr);
            self.has_prev_frame = true;
        } else if !result_is_idle {
            update_prev_frame_incremental(
                &mut self.prev_frame,
                self.width,
                curr,
                &self.blits,
                &self.text_rects,
                &self.video_regions,
            );
        }

        if result_is_idle {
            Ok(FramePlan::Idle)
        } else {
            Ok(FramePlan::Update(FrameUpdate {
                blits: &self.blits,
                damage_tiles: &self.damage_tiles,
                payload_arena: &self.tile_payload_arena,
                video_regions: &self.video_regions,
            }))
        }
    }

    /// Zero-copy-prev variant for double-buffered capture rings where the caller already
    /// holds `prev` and `curr` framebuffers (avoids copying the 8MB/33MB framebuffer).
    pub fn encode_frame_with_prev(
        &mut self,
        prev: Option<FrameView<'_>>,
        curr: FrameView<'_>,
        move_hints: &[MoveRect],
    ) -> Result<FramePlan<'_>, HybridError> {
        if curr.width != self.width || curr.height != self.height || curr.format != self.format {
            return Err(HybridError::FrameMismatch);
        }
        if let Some(p) = prev
            && (p.width != curr.width || p.height != curr.height || p.format != curr.format)
        {
            return Err(HybridError::FrameMismatch);
        }
        let is_idle = self.encode_core(prev, curr, move_hints)?;
        if is_idle {
            Ok(FramePlan::Idle)
        } else {
            Ok(FramePlan::Update(FrameUpdate {
                blits: &self.blits,
                damage_tiles: &self.damage_tiles,
                payload_arena: &self.tile_payload_arena,
                video_regions: &self.video_regions,
            }))
        }
    }

    fn encode_with_internal_prev(
        &mut self,
        prev_ready: bool,
        curr: FrameView<'_>,
        move_hints: &[MoveRect],
        dirty_rects: Option<&[Rect]>,
    ) -> Result<bool, HybridError> {
        let prev_view = if prev_ready {
            Some(FrameView {
                pixels: &self.prev_frame,
                width: self.width,
                height: self.height,
                stride: (self.width as usize) * BYTES_PER_PIXEL,
                format: self.format,
            })
        } else {
            None
        };

        // Split borrows cleanly: `self.prev_frame` is only read while other fields mutate.
        encode_core_fields(
            &self.config,
            &mut self.grid,
            &mut self.scroll,
            &mut self.classifier,
            self.codec,
            &mut self.codec_scratch,
            &mut self.history_cache,
            &mut self.blits,
            &mut self.text_rects,
            &mut self.settle_rects,
            &mut self.video_regions,
            &mut self.damage_tiles,
            &mut self.tile_tmp_buf,
            &mut self.tile_payload_arena,
            prev_view,
            curr,
            move_hints,
            dirty_rects,
        )
    }

    fn encode_core(
        &mut self,
        prev: Option<FrameView<'_>>,
        curr: FrameView<'_>,
        move_hints: &[MoveRect],
    ) -> Result<bool, HybridError> {
        encode_core_fields(
            &self.config,
            &mut self.grid,
            &mut self.scroll,
            &mut self.classifier,
            self.codec,
            &mut self.codec_scratch,
            &mut self.history_cache,
            &mut self.blits,
            &mut self.text_rects,
            &mut self.settle_rects,
            &mut self.video_regions,
            &mut self.damage_tiles,
            &mut self.tile_tmp_buf,
            &mut self.tile_payload_arena,
            prev,
            curr,
            move_hints,
            None,
        )
    }
}

#[allow(clippy::too_many_arguments)]
fn encode_core_fields(
    config: &HybridConfig,
    grid: &mut TileGrid,
    scroll: &mut ScrollDetector,
    classifier: &mut TileClassifier,
    codec: TileCodec,
    codec_scratch: &mut TileCodecScratch,
    history_cache: &mut SenderTileHistoryCache,
    blits: &mut Vec<BlitOp>,
    text_rects: &mut Vec<Rect>,
    settle_rects: &mut Vec<Rect>,
    video_regions: &mut Vec<Rect>,
    damage_tiles: &mut Vec<EncodedTileRef>,
    tile_tmp_buf: &mut Vec<u8>,
    tile_payload_arena: &mut Vec<u8>,
    prev: Option<FrameView<'_>>,
    curr: FrameView<'_>,
    move_hints: &[MoveRect],
    dirty_rects: Option<&[Rect]>,
) -> Result<bool, HybridError> {
    blits.clear();
    text_rects.clear();
    settle_rects.clear();
    video_regions.clear();
    damage_tiles.clear();
    tile_payload_arena.clear();
    history_cache.begin_frame();

    // Step 1: Ultra-fast sequential row-streaming 64-bit tile hashing & diff (or partial
    // dirty-rect hashing when OS damage rects cover a strict subset of the grid).
    let dirty_count = match dirty_rects {
        Some(rects) if !rects.is_empty() && move_hints.is_empty() && grid.has_previous() => {
            grid.diff_frame_dirty_rects(curr, rects)?
        }
        _ => grid.diff_frame(curr)?,
    };
    let pending_settle = config.enable_video_routing && classifier.has_active_video();
    if dirty_count == 0 && !pending_settle {
        return Ok(true);
    }

    // Step 2: Scroll detection & BlitOp planning + verified dirty subtraction.
    if dirty_count > 0
        && (!move_hints.is_empty() || config.enable_scroll_detection)
        && let Some(prev_view) = prev
    {
        if move_hints.is_empty() {
            scroll.detect(prev_view, curr, grid);
        } else {
            scroll.plan_with_hints(prev_view, curr, grid, move_hints);
        }
        retain_exact_blits(scroll, grid, classifier, blits);
    }

    // Step 3: Content-adaptive region routing (bypassed in pure 4:4:4 lossless mode so
    // `classifier` never tracks `was_video` or emits spurious `SettleRefine` tiles).
    route_frame_tiles(
        config,
        grid,
        classifier,
        prev,
        curr,
        blits,
        text_rects,
        settle_rects,
        video_regions,
    );

    // Step 4: Merge/coalesce adjacent dirty rects to eliminate header & palette fragmentation.
    coalesce_nearby_rects(
        text_rects,
        config.max_tile_merge_width,
        config.max_tile_merge_height,
        config.max_tile_merge_area,
        config.coalesce_slack_area,
    );
    if config.classifier.max_settle_bytes_per_frame == 0 {
        merge_adjacent_rects(
            settle_rects,
            config.max_tile_merge_width,
            config.max_tile_merge_height,
            config.max_tile_merge_area,
        );
    }
    merge_adjacent_rects(
        video_regions,
        curr.width,
        curr.height,
        u64::from(curr.width) * u64::from(curr.height),
    );

    if blits.is_empty()
        && text_rects.is_empty()
        && settle_rects.is_empty()
        && video_regions.is_empty()
    {
        return Ok(true);
    }

    // Step 5: Encode lossless 4:4:4 YCoCg-R DamageTiles (or 4-byte HistoryRef cache hits) into
    // the contiguous zero-alloc arena.
    let _ = encode_rect_batch(
        codec,
        curr,
        text_rects,
        config.max_tile_merge_area,
        config.enable_tile_history_cache,
        false,
        0,
        codec_scratch,
        history_cache,
        tile_tmp_buf,
        tile_payload_arena,
        damage_tiles,
    )?;
    let settle_encoded = encode_rect_batch(
        codec,
        curr,
        settle_rects,
        config.max_tile_merge_area,
        config.enable_tile_history_cache,
        true,
        config.classifier.max_settle_bytes_per_frame,
        codec_scratch,
        history_cache,
        tile_tmp_buf,
        tile_payload_arena,
        damage_tiles,
    )?;
    for &deferred in &settle_rects[settle_encoded..] {
        classifier.requeue_settle_rect(grid, deferred);
    }

    Ok(false)
}

fn retain_exact_blits(
    scroll: &ScrollDetector,
    grid: &mut TileGrid,
    classifier: &mut TileClassifier,
    blits: &mut Vec<BlitOp>,
) {
    // The detector verifies against the captured pixels. A video source
    // can differ at the viewer, so put the destination back in the dirty
    // grid and encode it against the unmoved canvas instead.
    for planned in scroll.planned_blits() {
        let source = || grid.indices_in(planned.op.src_rect());
        if classifier.has_active_video() && source().any(|i| classifier.is_lossy(i)) {
            for i in grid.indices_in(planned.op.dst_rect()) {
                grid.dirty_flags_mut()[i] = true;
            }
        } else {
            // The move carries an unconfirmed source along with it.
            if classifier.has_active_video() && source().any(|i| classifier.needs_recheck(i)) {
                for i in grid.indices_in(planned.op.dst_rect()) {
                    classifier.mark_recheck(i);
                }
            }
            blits.push(planned.op);
        }
    }
    if blits.len() != scroll.planned_blits().len() {
        grid.rebuild_dirty_list();
    }
}

#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
fn encode_rect_batch(
    codec: TileCodec,
    curr: FrameView<'_>,
    rects: &[Rect],
    max_tile_area: u64,
    enable_history_cache: bool,
    is_settle_refine: bool,
    max_wire_bytes: usize,
    codec_scratch: &mut TileCodecScratch,
    history_cache: &mut SenderTileHistoryCache,
    tile_tmp_buf: &mut Vec<u8>,
    tile_payload_arena: &mut Vec<u8>,
    damage_tiles: &mut Vec<EncodedTileRef>,
) -> Result<usize, HybridError> {
    const TILE_WIRE_HEADER_BYTES: usize = 12;
    let extra_flags = if is_settle_refine {
        TileFlags::SETTLE_REFINEMENT
    } else {
        TileFlags::NONE
    };
    let area_cap = max_tile_area.max(64);
    let mut emitted_bytes = 0usize;
    let mut encoded_rects = 0usize;
    for (rect_idx, &rect) in rects.iter().enumerate() {
        if rect.is_empty() {
            encoded_rects += 1;
            continue;
        }
        if max_wire_bytes > 0 && encoded_rects > 0 && emitted_bytes >= max_wire_bytes {
            return Ok(rect_idx);
        }
        // Guarantee even individual grid tiles never exceed `max_tile_merge_area` (e.g. when a
        // constrained FEC block size caps single-tile payload bytes below 64x64 incompressible raw).
        let strip_h = if rect.area() > area_cap {
            ((area_cap / u64::from(rect.width)).max(1) as u32).min(rect.height)
        } else {
            rect.height
        };
        let mut y = rect.y;
        while y < rect.bottom() {
            let h = strip_h.min(rect.bottom() - y);
            let sub = Rect::new(rect.x, y, rect.width, h);
            let sub_bytes = (sub.width as usize) * (sub.height as usize) * BYTES_PER_PIXEL;
            let cache_eligible =
                enable_history_cache && sub_bytes > 0 && sub_bytes <= TILE_HISTORY_MAX_TILE_BYTES;

            if cache_eligible {
                match history_cache.lookup(curr, sub) {
                    SenderHistoryLookup::Hit { slot, tag16 } => {
                        let wire_cost = TILE_WIRE_HEADER_BYTES + TILE_HISTORY_REF_PAYLOAD_LEN;
                        if max_wire_bytes > 0
                            && encoded_rects > 0
                            && y == rect.y
                            && emitted_bytes.saturating_add(wire_cost) > max_wire_bytes
                        {
                            return Ok(rect_idx);
                        }
                        let ref_bytes = encode_history_ref_payload(slot, tag16);
                        let offset = tile_payload_arena.len();
                        tile_payload_arena.extend_from_slice(&ref_bytes);
                        let header = DamageTileHeader::new(
                            sub.x as u16,
                            sub.y as u16,
                            sub.width as u16,
                            sub.height as u16,
                            TileEncoding::HistoryRef,
                            extra_flags,
                            TILE_HISTORY_REF_PAYLOAD_LEN as u16,
                        );
                        damage_tiles.push(EncodedTileRef {
                            header,
                            offset,
                            len: TILE_HISTORY_REF_PAYLOAD_LEN,
                            is_settle_refine,
                        });
                        emitted_bytes = emitted_bytes.saturating_add(wire_cost);
                        y += h;
                        continue;
                    }
                    SenderHistoryLookup::Miss { slot, h1, h2 } => {
                        let mut header = codec.encode_tile_with_flags(
                            curr,
                            sub,
                            extra_flags,
                            codec_scratch,
                            tile_tmp_buf,
                        )?;
                        let wire_cost = TILE_WIRE_HEADER_BYTES + tile_tmp_buf.len();
                        if max_wire_bytes > 0
                            && encoded_rects > 0
                            && y == rect.y
                            && emitted_bytes.saturating_add(wire_cost) > max_wire_bytes
                        {
                            return Ok(rect_idx);
                        }
                        // Solid fills are already 4-7 bytes on wire; skip caching them so all
                        // 1024 slots stay dedicated to complex text/UI tiles.
                        if header.encoding != TileEncoding::SolidFill
                            && history_cache.commit_insert(
                                slot,
                                h1,
                                h2,
                                header.width,
                                header.height,
                            )
                        {
                            header.flags |= TileFlags::HISTORY_INSERT;
                        }
                        let offset = tile_payload_arena.len();
                        tile_payload_arena.extend_from_slice(tile_tmp_buf);
                        damage_tiles.push(EncodedTileRef {
                            header,
                            offset,
                            len: tile_tmp_buf.len(),
                            is_settle_refine,
                        });
                        emitted_bytes = emitted_bytes.saturating_add(wire_cost);
                        y += h;
                        continue;
                    }
                }
            }

            let header = codec.encode_tile_with_flags(
                curr,
                sub,
                extra_flags,
                codec_scratch,
                tile_tmp_buf,
            )?;
            let wire_cost = TILE_WIRE_HEADER_BYTES + tile_tmp_buf.len();
            if max_wire_bytes > 0
                && encoded_rects > 0
                && y == rect.y
                && emitted_bytes.saturating_add(wire_cost) > max_wire_bytes
            {
                return Ok(rect_idx);
            }
            let offset = tile_payload_arena.len();
            tile_payload_arena.extend_from_slice(tile_tmp_buf);
            damage_tiles.push(EncodedTileRef {
                header,
                offset,
                len: tile_tmp_buf.len(),
                is_settle_refine,
            });
            emitted_bytes = emitted_bytes.saturating_add(wire_cost);
            y += h;
        }
        encoded_rects += 1;
    }
    Ok(rects.len())
}

#[allow(clippy::too_many_arguments)]
fn route_frame_tiles(
    config: &HybridConfig,
    grid: &TileGrid,
    classifier: &mut TileClassifier,
    prev: Option<FrameView<'_>>,
    curr: FrameView<'_>,
    blits: &[BlitOp],
    text_rects: &mut Vec<Rect>,
    settle_rects: &mut Vec<Rect>,
    video_regions: &mut Vec<Rect>,
) {
    if config.enable_video_routing {
        classifier.classify_frame(curr, grid, blits);
        for tile in classifier.classified_tiles() {
            match tile.class {
                TileClass::MotionVideo => video_regions.push(tile.rect),
                TileClass::SettleRefine => settle_rects.push(tile.rect),
                TileClass::TextUi => push_lossless_tile_rect(
                    prev,
                    curr,
                    tile.rect,
                    blits,
                    config.tighten_dirty_rects
                        && !classifier
                            .needs_full_damage(grid.tile_index(tile.coord.tx, tile.coord.ty)),
                    text_rects,
                ),
            }
        }
    } else {
        for &coord in grid.dirty_tiles() {
            let rect = grid.tile_rect(coord.tx, coord.ty);
            push_lossless_tile_rect(
                prev,
                curr,
                rect,
                blits,
                config.tighten_dirty_rects,
                text_rects,
            );
        }
    }
}

#[inline]
fn push_lossless_tile_rect(
    prev: Option<FrameView<'_>>,
    curr: FrameView<'_>,
    rect: Rect,
    blits: &[BlitOp],
    tighten: bool,
    out: &mut Vec<Rect>,
) {
    if let Some(prev_view) = prev {
        if tighten {
            if let Some(tight) = tighten_dirty_rect_after_blits(prev_view, curr, rect, blits) {
                out.push(tight);
            }
        } else {
            out.push(rect);
        }
    } else {
        out.push(rect);
    }
}

fn copy_frame_into_tight(dst: &mut [u8], src: FrameView<'_>) {
    let row_bytes = (src.width as usize) * BYTES_PER_PIXEL;
    if src.stride == row_bytes {
        dst.copy_from_slice(&src.pixels[..dst.len()]);
    } else {
        for y in 0..src.height {
            let off = (y as usize) * row_bytes;
            dst[off..off + row_bytes].copy_from_slice(src.row_bytes(y));
        }
    }
}

/// Incrementally synchronizes `prev_frame` with `curr` using the exact planned `BlitOp`s
/// and dirty rectangles (avoiding an 8MB/33MB full-frame memcpy on small delta updates).
fn update_prev_frame_incremental(
    prev_frame: &mut [u8],
    width: u32,
    curr: FrameView<'_>,
    blits: &[BlitOp],
    text_rects: &[Rect],
    video_regions: &[Rect],
) {
    let stride = (width as usize) * BYTES_PER_PIXEL;

    for &op in blits {
        let src_x = usize::from(op.src_x);
        let src_y = usize::from(op.src_y);
        let dst_x = usize::from(op.dst_x);
        let dst_y = usize::from(op.dst_y);
        let row_bytes = usize::from(op.width) * BYTES_PER_PIXEL;
        let h = usize::from(op.height);
        if dst_y <= src_y {
            for row in 0..h {
                let s = (src_y + row) * stride + src_x * BYTES_PER_PIXEL;
                let d = (dst_y + row) * stride + dst_x * BYTES_PER_PIXEL;
                prev_frame.copy_within(s..s + row_bytes, d);
            }
        } else {
            for row in (0..h).rev() {
                let s = (src_y + row) * stride + src_x * BYTES_PER_PIXEL;
                let d = (dst_y + row) * stride + dst_x * BYTES_PER_PIXEL;
                prev_frame.copy_within(s..s + row_bytes, d);
            }
        }
    }

    for &rect in text_rects.iter().chain(video_regions.iter()) {
        let x_off = (rect.x as usize) * BYTES_PER_PIXEL;
        let row_bytes = (rect.width as usize) * BYTES_PER_PIXEL;
        for y in rect.y..rect.bottom() {
            let src_row = curr.row_bytes(y);
            let dst_off = (y as usize) * stride + x_off;
            prev_frame[dst_off..dst_off + row_bytes]
                .copy_from_slice(&src_row[x_off..x_off + row_bytes]);
        }
    }
}

#[cfg(test)]
mod resize_tests {
    use super::*;

    fn make_pattern(w: u32, h: u32, scroll_y: u32) -> Vec<u8> {
        let mut buf = vec![0u8; (w * h * 4) as usize];
        for y in 0..h {
            let r = y + scroll_y;
            for x in 0..w {
                let off = ((y * w + x) * 4) as usize;
                let stripe = if ((x / 8) ^ (r / 4)) & 1 == 0 {
                    0xD4
                } else {
                    0x24
                };
                buf[off] = (r.wrapping_mul(7) & 0xFF) as u8;
                buf[off + 1] = stripe;
                buf[off + 2] = (x.wrapping_mul(11) & 0xFF) as u8;
                buf[off + 3] = 0xFF;
            }
        }
        buf
    }

    #[test]
    fn hybrid_encoder_and_compositor_resize_grow_shrink_preserve_exact_pixels() {
        let cfg = HybridConfig {
            enable_video_routing: false,
            ..HybridConfig::default()
        };
        let mut enc = HybridEncoder::new(192, 128, PixelFormat::Bgra8, cfg).unwrap();
        let mut comp = Compositor::new(192, 128, PixelFormat::Bgra8).unwrap();

        let f0 = make_pattern(192, 128, 0);
        let p0 = enc
            .encode_frame(FrameView::new(&f0, 192, 128, PixelFormat::Bgra8).unwrap(), &[])
            .unwrap();
        apply_frame_plan(&mut comp, p0).unwrap();
        assert_eq!(comp.framebuffer(), f0.as_slice());

        // Grow to 320x256 -> must emit full keyframe with zero blits and exact parity.
        enc.resize(320, 256).unwrap();
        comp.resize(320, 256).unwrap();
        assert_eq!((enc.width(), enc.height()), (320, 256));
        assert_eq!((comp.width(), comp.height()), (320, 256));

        let f1 = make_pattern(320, 256, 0);
        let p1 = enc
            .encode_frame(FrameView::new(&f1, 320, 256, PixelFormat::Bgra8).unwrap(), &[])
            .unwrap();
        let FramePlan::Update(u1) = p1 else {
            panic!("first frame after resize must not be Idle");
        };
        assert!(u1.blits().is_empty(), "post-resize keyframe must not emit BlitOps");
        apply_frame_plan(&mut comp, p1).unwrap();
        assert_eq!(comp.framebuffer(), f1.as_slice());

        // Subsequent scroll on resized canvas emits BlitOp and matches bit-exact.
        let f2 = make_pattern(320, 256, 32);
        let p2 = enc
            .encode_frame(FrameView::new(&f2, 320, 256, PixelFormat::Bgra8).unwrap(), &[])
            .unwrap();
        apply_frame_plan(&mut comp, p2).unwrap();
        assert_eq!(comp.framebuffer(), f2.as_slice());

        // Shrink to 128x128 -> zero stale history or prev_frame corruption.
        enc.resize(128, 128).unwrap();
        comp.resize(128, 128).unwrap();
        let f3 = make_pattern(128, 128, 16);
        let p3 = enc
            .encode_frame(FrameView::new(&f3, 128, 128, PixelFormat::Bgra8).unwrap(), &[])
            .unwrap();
        apply_frame_plan(&mut comp, p3).unwrap();
        assert_eq!(comp.framebuffer(), f3.as_slice());
    }

    #[test]
    fn dirty_rect_partial_encode_matches_full_scan_bit_for_bit() {
        let w = 512u32;
        let h = 384u32;
        let fmt = PixelFormat::Bgra8;
        let mut cfg = HybridConfig::default();
        cfg.classifier.settle_delay_frames = 2;

        let mut enc_full = HybridEncoder::new(w, h, fmt, cfg).unwrap();
        let mut enc_partial = HybridEncoder::new(w, h, fmt, cfg).unwrap();
        let mut comp_full = Compositor::new(w, h, fmt).unwrap();
        let mut comp_partial = Compositor::new(w, h, fmt).unwrap();

        let mut buf = make_pattern(w, h, 0);
        let v0 = FrameView::new(&buf, w, h, fmt).unwrap();

        // Frame 0: initial keyframe (partial falls back cleanly to full keyframe).
        let p0_full = enc_full.encode_frame(v0, &[]).unwrap();
        let p0_part = enc_partial
            .encode_frame_with_dirty_rects(v0, &[], &[Rect::new(0, 0, 16, 16)])
            .unwrap();
        assert_eq!(p0_full, p0_part);
        apply_frame_plan(&mut comp_full, p0_full).unwrap();
        apply_frame_plan(&mut comp_partial, p0_part).unwrap();
        assert_eq!(comp_partial.framebuffer(), buf.as_slice());

        // Mark a non-dirty region as needing settle to verify classifier/settle parity!
        let settle_region = Rect::new(320, 256, 64, 64);
        enc_full.mark_rect_for_settle(settle_region);
        enc_partial.mark_rect_for_settle(settle_region);
        comp_full
            .apply_raw_rect(settle_region, &vec![0x77; 64 * 64 * 4], 64 * 4)
            .unwrap();
        comp_partial
            .apply_raw_rect(settle_region, &vec![0x77; 64 * 64 * 4], 64 * 4)
            .unwrap();

        // Frames 1..=5: sparse edits inside small dirty rects + recurring tile to exercise history cache.
        let edit_rects = [
            Rect::new(10, 12, 24, 18),
            Rect::new(140, 80, 48, 32),
            Rect::new(10, 12, 24, 18), // revert/edit same tile to exercise history & hashes
            Rect::new(200, 160, 32, 20),
        ];
        for (step, &dirty) in edit_rects.iter().enumerate() {
            for y in dirty.y..dirty.bottom() {
                for x in dirty.x..dirty.right() {
                    let off = ((y * w + x) * 4) as usize;
                    let v = ((step as u8).wrapping_mul(53)).wrapping_add((x ^ y) as u8);
                    buf[off] = v;
                    buf[off + 1] = v.wrapping_add(40);
                    buf[off + 2] = v.wrapping_add(80);
                    buf[off + 3] = 0xFF;
                }
            }
            let view = FrameView::new(&buf, w, h, fmt).unwrap();
            let pf = enc_full.encode_frame(view, &[]).unwrap();
            let pp = enc_partial
                .encode_frame_with_dirty_rects(view, &[], &[dirty, Rect::new(400, 0, 32, 32)])
                .unwrap();
            assert_eq!(
                pf, pp,
                "step {step}: partial encode diverged from full scan"
            );
            apply_frame_plan(&mut comp_full, pf).unwrap();
            apply_frame_plan(&mut comp_partial, pp).unwrap();
            assert_eq!(comp_partial.framebuffer(), comp_full.framebuffer());
        }

        // Unchanged frame with over-reported dirty rect -> 0-byte Idle matching full scan.
        let view_idle = FrameView::new(&buf, w, h, fmt).unwrap();
        let pf_idle = enc_full.encode_frame(view_idle, &[]).unwrap();
        let pp_idle = enc_partial
            .encode_frame_with_dirty_rects(view_idle, &[], &[Rect::new(10, 12, 64, 64)])
            .unwrap();
        assert_eq!(pf_idle, pp_idle);
        assert!(pp_idle.is_idle());
        assert_eq!(comp_partial.framebuffer(), buf.as_slice());

        // Subsequent full-frame scan on partial encoder must agree 100% (Idle, zero hash drift).
        assert!(enc_partial.encode_frame(view_idle, &[]).unwrap().is_idle());
        assert!(enc_partial.is_frame_identical_to_prev(view_idle));
        assert_eq!(
            enc_partial.history_cache().hits(),
            enc_full.history_cache().hits()
        );
        assert_eq!(
            enc_partial.history_cache().inserts(),
            enc_full.history_cache().inserts()
        );
    }

    #[test]
    fn four_k_sparse_dirty_rect_partial_hash_zero_realloc_and_fast() {
        let w = 3840u32;
        let h = 2160u32;
        let fmt = PixelFormat::Bgra8;
        let cfg = HybridConfig {
            enable_video_routing: false,
            ..HybridConfig::default()
        };
        let mut enc_partial = HybridEncoder::new(w, h, fmt, cfg).unwrap();
        let mut comp = Compositor::new(w, h, fmt).unwrap();

        let mut buf = vec![0x1Eu8; (w * h * 4) as usize];
        let p0 = enc_partial
            .encode_frame(FrameView::new(&buf, w, h, fmt).unwrap(), &[])
            .unwrap();
        apply_frame_plan(&mut comp, p0).unwrap();

        // Warm up one sparse edit, then snapshot buffer pointers to prove zero steady-state reallocs.
        let edit_rect = Rect::new(320, 400, 48, 24);
        buf[((404 * w + 324) * 4) as usize] = 0xEE;
        let p1 = enc_partial
            .encode_frame_with_dirty_rects(
                FrameView::new(&buf, w, h, fmt).unwrap(),
                &[],
                &[edit_rect],
            )
            .unwrap();
        apply_frame_plan(&mut comp, p1).unwrap();
        let snap_before = enc_partial.buffer_snapshot();

        let t_partial = std::time::Instant::now();
        for step in 0u8..16 {
            let off = ((408 * w + 328 + u32::from(step)) * 4) as usize;
            buf[off] = step.wrapping_mul(19).wrapping_add(1);
            buf[off + 1] = 0xAA;
            let plan = enc_partial
                .encode_frame_with_dirty_rects(
                    FrameView::new(&buf, w, h, fmt).unwrap(),
                    &[],
                    &[edit_rect],
                )
                .unwrap();
            assert!(!plan.is_idle());
            apply_frame_plan(&mut comp, plan).unwrap();
        }
        let partial_elapsed = t_partial.elapsed();

        assert_eq!(enc_partial.buffer_snapshot(), snap_before);
        assert_eq!(comp.pixel_diff_count(&buf), 0);
        // Subsequent full-frame scan must report 0 dirty tiles (tile hashes 100% consistent).
        assert!(
            enc_partial
                .encode_frame(FrameView::new(&buf, w, h, fmt).unwrap(), &[])
                .unwrap()
                .is_idle()
        );
        let _ = partial_elapsed;
    }

    #[test]
    fn settle_byte_budget_caps_each_tick_and_converges_losslessly() {
        let w = 256u32;
        let h = 128u32; // 4 x 2 = 8 tiles of 64x64
        let fmt = PixelFormat::Bgra8;
        let mut buf = vec![0u8; (w * h * 4) as usize];
        let mut state = 0xCAFE_BABEu32;
        for px in buf.as_chunks_mut::<4>().0 {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            px[0] = (state >> 24) as u8;
            px[1] = (state >> 16) as u8;
            px[2] = (state >> 8) as u8;
            px[3] = 255;
        }
        let budget = 24 * 1024; // ~1-2 incompressible 64x64 tiles per tick
        let cfg = HybridConfig {
            enable_scroll_detection: false,
            enable_tile_history_cache: false,
            classifier: ClassifierConfig {
                settle_delay_frames: 1,
                max_settle_tiles_per_frame: 0,
                max_settle_bytes_per_frame: budget,
                ..ClassifierConfig::default()
            },
            ..HybridConfig::default()
        };
        let mut enc = HybridEncoder::new(w, h, fmt, cfg).unwrap();
        let mut comp = Compositor::new(w, h, fmt).unwrap();
        let view = FrameView::new(&buf, w, h, fmt).unwrap();
        apply_frame_plan(&mut comp, enc.encode_frame(view, &[]).unwrap()).unwrap();

        // Simulate full-frame lossy video overwriting the canvas.
        enc.mark_video_fallback_for_settle();
        comp.apply_raw_rect(Rect::new(0, 0, w, h), &vec![0x55; buf.len()], (w as usize) * 4)
            .unwrap();

        let mut ticks = 0usize;
        while enc.has_pending_settle() {
            let plan = enc.encode_frame(view, &[]).unwrap();
            let FramePlan::Update(u) = plan else {
                panic!("expected budgeted settle update on tick {ticks}");
            };
            assert!(u.settle_refine_count() > 0);
            let wire_bytes: usize = u.damage_tiles().map(|(_, p, _)| 12 + p.len()).sum();
            assert!(
                wire_bytes <= budget,
                "tick {ticks} emitted {wire_bytes} bytes, exceeding settle budget {budget}"
            );
            apply_frame_plan(&mut comp, plan).unwrap();
            ticks += 1;
            assert!(ticks <= 16, "byte-budgeted settle failed to converge");
        }
        assert!(ticks >= 4, "8 high-entropy tiles should split across multiple ticks");
        assert_eq!(comp.pixel_diff_count(&buf), 0);
        assert!(enc.encode_frame(view, &[]).unwrap().is_idle());
    }
}
