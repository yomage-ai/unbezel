//! Fast `ScrollDetector` and 16-byte `BlitOp` planner.
//!
//! Supports BOTH:
//! - OS-provided `MoveRect` hints (e.g. Windows DXGI Desktop Duplication), and
//! - Fast rolling row-hash & column-hash band matching for platforms without
//!   OS move hints (e.g. macOS `ScreenCaptureKit`), running in `< 1 ms` at 1080p/4K.

use crate::tile::{BYTES_PER_PIXEL, FrameView, Rect, TileGrid, hash_row_strip};

/// OS-provided move hint (e.g. from Windows DXGI `IDXGIOutputDuplication::GetFrameMoveRects`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct MoveRect {
    /// Source rectangle X in previous framebuffer.
    pub src_x: u32,
    /// Source rectangle Y in previous framebuffer.
    pub src_y: u32,
    /// Destination rectangle X in current framebuffer.
    pub dst_x: u32,
    /// Destination rectangle Y in current framebuffer.
    pub dst_y: u32,
    /// Rectangle width in pixels.
    pub width: u32,
    /// Rectangle height in pixels.
    pub height: u32,
}

impl MoveRect {
    /// Creates a new OS move hint.
    #[inline]
    pub const fn new(
        src_x: u32,
        src_y: u32,
        dst_x: u32,
        dst_y: u32,
        width: u32,
        height: u32,
    ) -> Self {
        Self {
            src_x,
            src_y,
            dst_x,
            dst_y,
            width,
            height,
        }
    }
}

/// Compact 16-byte wire `BlitOp` instructing the receiver to copy
/// `(src_x, src_y, width, height)` to `(dst_x, dst_y, width, height)`
/// on its persistent framebuffer before decoding `DamageTile` patches.
///
/// Exact USP v1 little-endian wire layout (matches `unbezel-stream-proto` RFC §4.3):
/// - `0..2`: `src_x: u16`
/// - `2..4`: `src_y: u16`
/// - `4..6`: `dst_x: u16`
/// - `6..8`: `dst_y: u16`
/// - `8..10`: `width: u16`
/// - `10..12`: `height: u16`
/// - `12..14`: `surface_id: u16`
/// - `14..16`: `flags: u16`
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct BlitOp {
    /// Source X coordinate in pixels.
    pub src_x: u16,
    /// Source Y coordinate in pixels.
    pub src_y: u16,
    /// Destination X coordinate in pixels.
    pub dst_x: u16,
    /// Destination Y coordinate in pixels.
    pub dst_y: u16,
    /// Width in pixels.
    pub width: u16,
    /// Height in pixels.
    pub height: u16,
    /// Target surface identifier (`0` for primary desktop surface).
    pub surface_id: u16,
    /// Bitflags (`0` in USP v1).
    pub flags: u16,
}

impl BlitOp {
    /// Exact little-endian wire size in bytes.
    pub const WIRE_SIZE: usize = 16;

    /// Constructs a `BlitOp` for the primary surface (`surface_id = 0, flags = 0`).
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
            flags: 0,
        }
    }

    /// Encodes this `BlitOp` into a 16-byte little-endian buffer with zero allocations.
    #[inline]
    pub fn encode_into(&self, dst: &mut [u8; Self::WIRE_SIZE]) {
        dst[0..2].copy_from_slice(&self.src_x.to_le_bytes());
        dst[2..4].copy_from_slice(&self.src_y.to_le_bytes());
        dst[4..6].copy_from_slice(&self.dst_x.to_le_bytes());
        dst[6..8].copy_from_slice(&self.dst_y.to_le_bytes());
        dst[8..10].copy_from_slice(&self.width.to_le_bytes());
        dst[10..12].copy_from_slice(&self.height.to_le_bytes());
        dst[12..14].copy_from_slice(&self.surface_id.to_le_bytes());
        dst[14..16].copy_from_slice(&self.flags.to_le_bytes());
    }

    /// Decodes a `BlitOp` from a 16-byte little-endian buffer.
    #[inline]
    pub const fn decode_from(src: &[u8; Self::WIRE_SIZE]) -> Self {
        Self {
            src_x: u16::from_le_bytes([src[0], src[1]]),
            src_y: u16::from_le_bytes([src[2], src[3]]),
            dst_x: u16::from_le_bytes([src[4], src[5]]),
            dst_y: u16::from_le_bytes([src[6], src[7]]),
            width: u16::from_le_bytes([src[8], src[9]]),
            height: u16::from_le_bytes([src[10], src[11]]),
            surface_id: u16::from_le_bytes([src[12], src[13]]),
            flags: u16::from_le_bytes([src[14], src[15]]),
        }
    }

    /// Source rectangle in pixel coordinates.
    #[inline]
    pub const fn src_rect(&self) -> Rect {
        Rect::new(
            self.src_x as u32,
            self.src_y as u32,
            self.width as u32,
            self.height as u32,
        )
    }

    /// Destination rectangle in pixel coordinates.
    #[inline]
    pub const fn dst_rect(&self) -> Rect {
        Rect::new(
            self.dst_x as u32,
            self.dst_y as u32,
            self.width as u32,
            self.height as u32,
        )
    }

    /// Horizontal displacement `dst_x - src_x`.
    #[inline]
    pub const fn dx(&self) -> i32 {
        (self.dst_x as i32) - (self.src_x as i32)
    }

    /// Vertical displacement `dst_y - src_y`.
    #[inline]
    pub const fn dy(&self) -> i32 {
        (self.dst_y as i32) - (self.src_y as i32)
    }
}

impl From<BlitOp> for unbezel_stream_proto::BlitOp {
    #[inline]
    fn from(op: BlitOp) -> Self {
        Self {
            src_x: op.src_x,
            src_y: op.src_y,
            dst_x: op.dst_x,
            dst_y: op.dst_y,
            width: op.width,
            height: op.height,
            surface_id: op.surface_id,
            flags: unbezel_stream_proto::BlitFlags::from_bits(op.flags),
        }
    }
}

impl From<&BlitOp> for unbezel_stream_proto::BlitOp {
    #[inline]
    fn from(op: &BlitOp) -> Self {
        Self::from(*op)
    }
}

impl From<unbezel_stream_proto::BlitOp> for BlitOp {
    #[inline]
    fn from(op: unbezel_stream_proto::BlitOp) -> Self {
        Self {
            src_x: op.src_x,
            src_y: op.src_y,
            dst_x: op.dst_x,
            dst_y: op.dst_y,
            width: op.width,
            height: op.height,
            surface_id: op.surface_id,
            flags: op.flags.bits(),
        }
    }
}

/// Configuration knobs for `ScrollDetector`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScrollConfig {
    /// Minimum number of dirty tiles before running scroll detection.
    pub min_dirty_tiles: usize,
    /// Minimum width (px) of a detected scrolled region.
    pub min_blit_width: u32,
    /// Minimum height (px) of a detected scrolled region.
    pub min_blit_height: u32,
    /// Minimum area (pixels) of a detected scrolled region.
    pub min_blit_area: u64,
    /// Maximum vertical or horizontal scroll displacement (px) per frame.
    pub max_scroll_delta: i32,
    /// Whether to run horizontal scroll detection when no vertical scroll matches.
    pub enable_horizontal: bool,
    /// Maximum number of `BlitOp`s emitted per frame.
    pub max_blits_per_frame: usize,
}

impl Default for ScrollConfig {
    fn default() -> Self {
        Self {
            min_dirty_tiles: 4,
            min_blit_width: 96,
            min_blit_height: 64,
            min_blit_area: 16_384,
            max_scroll_delta: 1024,
            enable_horizontal: true,
            max_blits_per_frame: 4,
        }
    }
}

/// Metadata for a verified/planned `BlitOp`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PlannedBlit {
    /// Wire-ready 16-byte blit operation.
    pub op: BlitOp,
    /// Whether every pixel inside `op.dst_rect()` was verified exact (`prev[src] == curr[dst]`).
    pub fully_verified: bool,
}

/// Fixed-capacity open-addressed hash table with O(1) epoch reset (zero heap allocs).
const HASH_TABLE_CAP: usize = 16_384;
const HASH_TABLE_MASK: usize = HASH_TABLE_CAP - 1;

#[derive(Debug, Clone)]
struct ProbeTable {
    keys: Vec<u64>,
    vals: Vec<u32>,
    epochs: Vec<u32>,
    epoch: u32,
}

impl ProbeTable {
    fn new() -> Self {
        Self {
            keys: vec![0u64; HASH_TABLE_CAP],
            vals: vec![0u32; HASH_TABLE_CAP],
            epochs: vec![0u32; HASH_TABLE_CAP],
            epoch: 1,
        }
    }

    #[inline]
    fn clear(&mut self) {
        self.epoch = self.epoch.wrapping_add(1);
        if self.epoch == 0 {
            self.epochs.fill(0);
            self.epoch = 1;
        }
    }

    /// Inserts `(hash, coord)` allowing up to 8 duplicate occurrences of the same hash
    /// so repeated code lines or `HiDPI` 2x-scaled rows still vote cleanly for the true scroll delta.
    #[inline]
    fn insert(&mut self, raw_hash: u64, coord: u32) {
        let key = raw_hash | 1;
        let mut slot = (key as usize) & HASH_TABLE_MASK;
        let mut same_count = 0u8;
        for _ in 0..24 {
            if self.epochs[slot] != self.epoch {
                self.epochs[slot] = self.epoch;
                self.keys[slot] = key;
                self.vals[slot] = coord;
                return;
            }
            if self.keys[slot] == key {
                same_count += 1;
                if same_count >= 8 {
                    return;
                }
            }
            slot = (slot + 1) & HASH_TABLE_MASK;
        }
    }

    /// Invokes `f(coord)` for every stored entry matching `raw_hash`.
    #[inline]
    fn for_each_match(&self, raw_hash: u64, mut f: impl FnMut(u32)) {
        let key = raw_hash | 1;
        let mut slot = (key as usize) & HASH_TABLE_MASK;
        for _ in 0..24 {
            if self.epochs[slot] != self.epoch {
                return;
            }
            if self.keys[slot] == key {
                f(self.vals[slot]);
            }
            slot = (slot + 1) & HASH_TABLE_MASK;
        }
    }
}

/// Reusable zero-allocation detector that plans `BlitOp` moves and updates
/// remaining dirty tiles accurately.
#[derive(Debug, Clone)]
pub struct ScrollDetector {
    config: ScrollConfig,
    max_dim: usize,
    table: ProbeTable,
    /// O(1) direct-indexed vote counts for `delta in [-max_scroll_delta ..= +max_scroll_delta]`.
    vote_counts: Vec<u32>,
    /// Epoch tag per vote bucket for O(1) clearing without scanning `vote_counts`.
    vote_epochs: Vec<u32>,
    vote_epoch: u32,
    /// List of active delta indices voted on in the current epoch.
    touched_votes: Vec<usize>,
    /// Per-row verification flag for the latest vertical blit (`true` = entire row exact match).
    row_exact: Vec<bool>,
    /// Per-row inclusion flag for the latest vertical blit (`true` = included in blit rect).
    row_included: Vec<bool>,
    /// Reusable column hashes for horizontal scroll detection.
    prev_col_hashes: Vec<u64>,
    prev_col_uniform: Vec<bool>,
    curr_col_hashes: Vec<u64>,
    curr_col_uniform: Vec<bool>,
    /// Output list of planned blits for the current frame.
    planned: Vec<PlannedBlit>,
}

impl ScrollDetector {
    /// Creates a new `ScrollDetector` pre-allocated for frames up to `width x height`.
    pub fn new(width: u32, height: u32, config: ScrollConfig) -> Self {
        let max_dim = (width.max(height) as usize).max(64);
        let vote_slots = (config.max_scroll_delta.max(1) as usize) * 2 + 1;
        Self {
            config,
            max_dim,
            table: ProbeTable::new(),
            vote_counts: vec![0u32; vote_slots],
            vote_epochs: vec![0u32; vote_slots],
            vote_epoch: 1,
            touched_votes: Vec::with_capacity(vote_slots.min(512)),
            row_exact: vec![false; max_dim],
            row_included: vec![false; max_dim],
            prev_col_hashes: vec![0u64; width as usize],
            prev_col_uniform: vec![false; width as usize],
            curr_col_hashes: vec![0u64; width as usize],
            curr_col_uniform: vec![false; width as usize],
            planned: Vec::with_capacity(config.max_blits_per_frame.max(4)),
        }
    }

    /// Returns the detector configuration.
    #[inline]
    pub const fn config(&self) -> ScrollConfig {
        self.config
    }

    /// Returns the planned blits from the most recent `detect` or `plan_with_hints` call.
    #[inline]
    pub fn planned_blits(&self) -> &[PlannedBlit] {
        &self.planned
    }

    /// Plans `BlitOp`s from OS-provided `MoveRect` hints (e.g. Windows DXGI Desktop Duplication)
    /// and updates `grid`'s dirty flags to subtract verified moved tiles while retaining
    /// any newly exposed or modified regions.
    pub fn plan_with_hints(
        &mut self,
        prev: FrameView<'_>,
        curr: FrameView<'_>,
        grid: &mut TileGrid,
        hints: &[MoveRect],
    ) {
        self.planned.clear();
        if hints.is_empty() || grid.dirty_tiles().is_empty() {
            return;
        }
        let w = curr.width;
        let h = curr.height;
        self.ensure_capacity(w, h);

        for hint in hints {
            if self.planned.len() >= self.config.max_blits_per_frame {
                break;
            }
            if hint.width == 0 || hint.height == 0 {
                continue;
            }
            if hint.src_x.saturating_add(hint.width) > w
                || hint.src_y.saturating_add(hint.height) > h
                || hint.dst_x.saturating_add(hint.width) > w
                || hint.dst_y.saturating_add(hint.height) > h
            {
                continue;
            }
            if hint.src_x == hint.dst_x && hint.src_y == hint.dst_y {
                continue;
            }
            let op = BlitOp::new(
                hint.src_x as u16,
                hint.src_y as u16,
                hint.dst_x as u16,
                hint.dst_y as u16,
                hint.width as u16,
                hint.height as u16,
            );
            if !self.is_disjoint_from_planned(op) {
                continue;
            }
            let fully_verified = self.verify_blit_rows(prev, curr, op);
            self.planned.push(PlannedBlit { op, fully_verified });
            self.apply_blit_to_dirty_grid(grid, op, fully_verified, false);
        }
        grid.rebuild_dirty_list();
    }

    /// Automatically detects vertical or horizontal scrolling between `prev` and `curr`
    /// without OS hints (for macOS `ScreenCaptureKit` or generic capture), plans verified `BlitOp`s,
    /// and subtracts verified moved regions from `grid`'s dirty tiles.
    pub fn detect(&mut self, prev: FrameView<'_>, curr: FrameView<'_>, grid: &mut TileGrid) {
        self.planned.clear();
        if grid.dirty_tiles().len() < self.config.min_dirty_tiles {
            return;
        }
        let Some(dirty_bounds) = grid.dirty_bounding_rect() else {
            return;
        };
        if dirty_bounds.width < self.config.min_blit_width
            || dirty_bounds.height < self.config.min_blit_height
        {
            return;
        }
        self.ensure_capacity(curr.width, curr.height);

        // 1. Try vertical scroll detection on the dominant dirty column cluster (isolates scrolling
        //    panes from distant 1-tile UI elements such as scrollbars or clocks).
        let vertical_bounds = dominant_vertical_scroll_bounds(grid).unwrap_or(dirty_bounds);
        if vertical_bounds.width >= self.config.min_blit_width
            && vertical_bounds.height >= self.config.min_blit_height
            && self.detect_vertical(prev, curr, grid, vertical_bounds)
        {
            grid.rebuild_dirty_list();
            return;
        }

        // 2. Fallback to horizontal scroll detection if enabled.
        if self.config.enable_horizontal && self.detect_horizontal(prev, curr, grid, dirty_bounds) {
            grid.rebuild_dirty_list();
        }
    }

    fn ensure_capacity(&mut self, width: u32, height: u32) {
        let dim = width.max(height) as usize;
        if dim > self.max_dim {
            self.max_dim = dim;
            self.row_exact.resize(dim, false);
            self.row_included.resize(dim, false);
        }
        if (width as usize) > self.prev_col_hashes.len() {
            self.prev_col_hashes.resize(width as usize, 0);
            self.prev_col_uniform.resize(width as usize, false);
            self.curr_col_hashes.resize(width as usize, 0);
            self.curr_col_uniform.resize(width as usize, false);
        }
    }

    fn is_disjoint_from_planned(&self, candidate: BlitOp) -> bool {
        let c_box = candidate.src_rect().union(candidate.dst_rect());
        for existing in &self.planned {
            let e_box = existing.op.src_rect().union(existing.op.dst_rect());
            if c_box.intersects(e_box) {
                return false;
            }
        }
        true
    }

    #[inline]
    fn clear_votes(&mut self) {
        self.touched_votes.clear();
        self.vote_epoch = self.vote_epoch.wrapping_add(1);
        if self.vote_epoch == 0 {
            self.vote_epochs.fill(0);
            self.vote_epoch = 1;
        }
    }

    #[inline]
    fn record_vote(&mut self, delta: i32) {
        let max_d = self.config.max_scroll_delta.max(1);
        let idx = (delta + max_d) as usize;
        if idx >= self.vote_counts.len() {
            return;
        }
        if self.vote_epochs[idx] == self.vote_epoch {
            self.vote_counts[idx] = self.vote_counts[idx].saturating_add(1);
        } else {
            self.vote_epochs[idx] = self.vote_epoch;
            self.vote_counts[idx] = 1;
            self.touched_votes.push(idx);
        }
    }

    fn best_vote(&self, span: u32) -> Option<(i32, u32)> {
        let mut best_delta = 0i32;
        let mut best_count = 0u32;
        let mut best_score = 0u64;
        let max_d = self.config.max_scroll_delta.max(1);
        let span_u64 = u64::from(span.max(1));
        for &idx in &self.touched_votes {
            let count = self.vote_counts[idx];
            if count < 8 {
                continue;
            }
            let delta = (idx as u32).cast_signed() - max_d;
            // Weight votes by remaining overlap height/width so the true small displacement
            // beats periodic aliases (e.g. repeated code/log blocks at `dy + period`).
            let overlap = span_u64.saturating_sub(u64::from(delta.unsigned_abs()));
            let score = u64::from(count) * overlap;
            if score > best_score
                || (score == best_score && delta.unsigned_abs() < best_delta.unsigned_abs())
            {
                best_score = score;
                best_delta = delta;
                best_count = count;
            }
        }
        if best_count >= 8 {
            Some((best_delta, best_count))
        } else {
            None
        }
    }

    fn vote_vertical_delta(
        &mut self,
        prev: FrameView<'_>,
        curr: FrameView<'_>,
        bounds: Rect,
        probe_w: u32,
    ) -> Option<(i32, u32)> {
        // Probe percentages biased slightly left because code/terminal text is left-aligned.
        let probe_pcts = [15u32, 35, 58, 78];
        let max_delta = self.config.max_scroll_delta;

        for &pct in &probe_pcts {
            let offset = (bounds.width.saturating_sub(probe_w) * pct) / 100;
            let px0 = bounds.x + offset;
            let px1 = (px0 + probe_w).min(bounds.right());
            let x_byte_start = (px0 as usize) * BYTES_PER_PIXEL;
            let x_byte_end = (px1 as usize) * BYTES_PER_PIXEL;

            self.table.clear();
            self.clear_votes();

            for y in bounds.y..bounds.bottom() {
                let row = prev.row_bytes(y);
                let (h, uniform) = hash_row_strip(&row[x_byte_start..x_byte_end]);
                if !uniform {
                    self.table.insert(h, y);
                }
            }

            // On tall 4K viewports, querying every 2nd current row against all previous rows
            // preserves exact detection of both odd and even `dy` while halving probe lookups.
            let curr_step = if bounds.height >= 1200 { 2 } else { 1 };
            let mut y_curr = bounds.y;
            while y_curr < bounds.bottom() {
                let row = curr.row_bytes(y_curr);
                let (h, uniform) = hash_row_strip(&row[x_byte_start..x_byte_end]);
                if !uniform {
                    let mut local_deltas = [0i32; 8];
                    let mut local_n = 0usize;
                    self.table.for_each_match(h, |y_prev| {
                        let dy = y_curr.cast_signed() - y_prev.cast_signed();
                        if dy != 0 && dy.abs() <= max_delta && local_n < local_deltas.len() {
                            local_deltas[local_n] = dy;
                            local_n += 1;
                        }
                    });
                    for &dy in &local_deltas[..local_n] {
                        self.record_vote(dy);
                    }
                }
                y_curr += curr_step;
            }

            if let Some((dy, _votes)) = self.best_vote(bounds.height) {
                return Some((dy, px0));
            }
        }
        None
    }

    /// Detects a vertically scrolled pane inside `bounds`, verifies exact pixel match,
    /// and updates `grid`'s dirty flags.
    fn detect_vertical(
        &mut self,
        prev: FrameView<'_>,
        curr: FrameView<'_>,
        grid: &mut TileGrid,
        bounds: Rect,
    ) -> bool {
        let probe_w = 64u32.min(bounds.width / 2).max(16);
        let Some((dy, px0)) = self.vote_vertical_delta(prev, curr, bounds, probe_w) else {
            return false;
        };

        let px1 = (px0 + probe_w).min(bounds.right());
        let y_start = bounds.y.max(dy.max(0) as u32);
        let y_end = bounds.bottom().min(if dy < 0 {
            curr.height.saturating_sub((-dy) as u32)
        } else {
            curr.height
        });
        if y_end <= y_start {
            return false;
        }

        // Fast 16-row pre-pass locks initial horizontal bounds in < 10 us, then a single
        // fused SIMD verification sweep refines any rare edge mismatch and checks all rows
        // in one memory pass (halving 4K DRAM traffic).
        let (mut pane_x0, mut pane_x1) = refine_horizontal_bounds_sampled(
            prev,
            curr,
            dy,
            y_start..y_end,
            bounds.x,
            bounds.right(),
            px0,
            px1,
        );
        if pane_x1.saturating_sub(pane_x0) < self.config.min_blit_width {
            return false;
        }

        let probe_b0 = (px0 as usize) * BYTES_PER_PIXEL;
        let probe_b1 = (px1 as usize) * BYTES_PER_PIXEL;
        let mut bx0 = (pane_x0 as usize) * BYTES_PER_PIXEL;
        let mut bx1 = (pane_x1 as usize) * BYTES_PER_PIXEL;

        for y in y_start..y_end {
            let y_src = (y.cast_signed() - dy) as u32;
            let p_row = prev.row_bytes(y_src);
            let c_row = curr.row_bytes(y);
            if p_row[bx0..bx1] == c_row[bx0..bx1] {
                self.row_exact[y as usize] = true;
                self.row_included[y as usize] = true;
                continue;
            }

            // If the interior probe still matches, check whether the mismatch lies strictly
            // at the left/right chrome edge; shrinking [pane_x0..pane_x1] preserves exactness
            // of all previously verified rows because sub-slices of equal slices remain equal.
            if p_row[probe_b0..probe_b1] == c_row[probe_b0..probe_b1]
                && tighten_row_horizontal_edges(
                    p_row,
                    c_row,
                    px0,
                    px1,
                    self.config.min_blit_width,
                    &mut pane_x0,
                    &mut pane_x1,
                )
            {
                bx0 = (pane_x0 as usize) * BYTES_PER_PIXEL;
                bx1 = (pane_x1 as usize) * BYTES_PER_PIXEL;
                if p_row[bx0..bx1] == c_row[bx0..bx1] {
                    self.row_exact[y as usize] = true;
                    self.row_included[y as usize] = true;
                    continue;
                }
            }

            self.row_exact[y as usize] = false;
            self.row_included[y as usize] =
                row_mostly_matches(&p_row[bx0..bx1], &c_row[bx0..bx1], bx1 - bx0);
        }

        let pane_w = pane_x1.saturating_sub(pane_x0);
        if pane_w < self.config.min_blit_width {
            return false;
        }

        let (best_y0, best_y1) = self.longest_vertical_span(y_start, y_end);
        let pane_h = best_y1.saturating_sub(best_y0);
        if pane_h < self.config.min_blit_height
            || u64::from(pane_w) * u64::from(pane_h) < self.config.min_blit_area
        {
            return false;
        }

        let src_y = (best_y0.cast_signed() - dy) as u32;
        let op = BlitOp::new(
            pane_x0 as u16,
            src_y as u16,
            pane_x0 as u16,
            best_y0 as u16,
            pane_w as u16,
            pane_h as u16,
        );
        let fully_verified = (best_y0..best_y1).all(|y| self.row_exact[y as usize]);

        self.planned.push(PlannedBlit { op, fully_verified });
        self.apply_blit_to_dirty_grid(grid, op, fully_verified, true);
        true
    }

    fn longest_vertical_span(&self, y_start: u32, y_end: u32) -> (u32, u32) {
        let mut best_y0 = 0u32;
        let mut best_y1 = 0u32;
        let mut cur_y = y_start;
        while cur_y < y_end {
            if !self.row_included[cur_y as usize] {
                cur_y += 1;
                continue;
            }
            let span_start = cur_y;
            while cur_y < y_end && self.row_included[cur_y as usize] {
                cur_y += 1;
            }
            let mut s0 = span_start;
            let mut s1 = cur_y;
            while s0 < s1 && !self.row_exact[s0 as usize] {
                s0 += 1;
            }
            while s1 > s0 && !self.row_exact[(s1 - 1) as usize] {
                s1 -= 1;
            }
            if s1.saturating_sub(s0) > best_y1.saturating_sub(best_y0) {
                best_y0 = s0;
                best_y1 = s1;
            }
        }
        (best_y0, best_y1)
    }

    fn vote_horizontal_delta(
        &mut self,
        prev: FrameView<'_>,
        curr: FrameView<'_>,
        bounds: Rect,
        strip_h: u32,
    ) -> Option<(i32, u32)> {
        let probe_pcts = [25u32, 50, 75];
        let max_delta = self.config.max_scroll_delta;

        for &pct in &probe_pcts {
            let offset = (bounds.height.saturating_sub(strip_h) * pct) / 100;
            let py0 = bounds.y + offset;
            let py1 = (py0 + strip_h).min(bounds.bottom());

            hash_column_strip(
                prev,
                bounds.x,
                bounds.right(),
                py0,
                py1,
                &mut self.prev_col_hashes,
                &mut self.prev_col_uniform,
            );
            hash_column_strip(
                curr,
                bounds.x,
                bounds.right(),
                py0,
                py1,
                &mut self.curr_col_hashes,
                &mut self.curr_col_uniform,
            );

            self.table.clear();
            self.clear_votes();
            for x in bounds.x..bounds.right() {
                if !self.prev_col_uniform[x as usize] {
                    self.table.insert(self.prev_col_hashes[x as usize], x);
                }
            }

            for x_curr in bounds.x..bounds.right() {
                if self.curr_col_uniform[x_curr as usize] {
                    continue;
                }
                let h = self.curr_col_hashes[x_curr as usize];
                let mut local_deltas = [0i32; 8];
                let mut local_n = 0usize;
                self.table.for_each_match(h, |x_prev| {
                    let dx = x_curr.cast_signed() - x_prev.cast_signed();
                    if dx != 0 && dx.abs() <= max_delta && local_n < local_deltas.len() {
                        local_deltas[local_n] = dx;
                        local_n += 1;
                    }
                });
                for &dx in &local_deltas[..local_n] {
                    self.record_vote(dx);
                }
            }

            if let Some((dx, _)) = self.best_vote(bounds.width) {
                return Some((dx, py0));
            }
        }
        None
    }

    /// Detects a horizontally scrolled pane inside `bounds`, verifies exact pixel match,
    /// and updates `grid`'s dirty flags.
    fn detect_horizontal(
        &mut self,
        prev: FrameView<'_>,
        curr: FrameView<'_>,
        grid: &mut TileGrid,
        bounds: Rect,
    ) -> bool {
        let strip_h = 32u32.min(bounds.height / 2).max(16);
        let Some((dx, chosen_py0)) = self.vote_horizontal_delta(prev, curr, bounds, strip_h) else {
            return false;
        };

        let x_start = bounds.x.max(dx.max(0) as u32);
        let x_end = bounds.right().min(if dx < 0 {
            curr.width.saturating_sub((-dx) as u32)
        } else {
            curr.width
        });
        if x_end.saturating_sub(x_start) < self.config.min_blit_width {
            return false;
        }

        let mut best_x0 = 0u32;
        let mut best_x1 = 0u32;
        let mut cx = x_start;
        let py1 = (chosen_py0 + strip_h).min(bounds.bottom());
        while cx < x_end {
            let sx = (cx.cast_signed() - dx) as u32;
            if columns_equal(prev, curr, sx, cx, chosen_py0, py1) {
                let s0 = cx;
                cx += 1;
                while cx < x_end {
                    let sx2 = (cx.cast_signed() - dx) as u32;
                    if !columns_equal(prev, curr, sx2, cx, chosen_py0, py1) {
                        break;
                    }
                    cx += 1;
                }
                if cx - s0 > best_x1 - best_x0 {
                    best_x0 = s0;
                    best_x1 = cx;
                }
            } else {
                cx += 1;
            }
        }

        let pane_w = best_x1.saturating_sub(best_x0);
        if pane_w < self.config.min_blit_width {
            return false;
        }

        let src_x0 = (best_x0.cast_signed() - dx) as u32;
        let src_bx0 = (src_x0 as usize) * BYTES_PER_PIXEL;
        let src_bx1 = ((src_x0 + pane_w) as usize) * BYTES_PER_PIXEL;
        let dst_bx0 = (best_x0 as usize) * BYTES_PER_PIXEL;
        let dst_bx1 = (best_x1 as usize) * BYTES_PER_PIXEL;

        let mut best_y0 = 0u32;
        let mut best_y1 = 0u32;
        let mut cy = bounds.y;
        while cy < bounds.bottom() {
            if prev.row_bytes(cy)[src_bx0..src_bx1] == curr.row_bytes(cy)[dst_bx0..dst_bx1] {
                let y0 = cy;
                self.row_exact[cy as usize] = true;
                cy += 1;
                while cy < bounds.bottom()
                    && prev.row_bytes(cy)[src_bx0..src_bx1] == curr.row_bytes(cy)[dst_bx0..dst_bx1]
                {
                    self.row_exact[cy as usize] = true;
                    cy += 1;
                }
                if cy - y0 > best_y1 - best_y0 {
                    best_y0 = y0;
                    best_y1 = cy;
                }
            } else {
                self.row_exact[cy as usize] = false;
                cy += 1;
            }
        }

        let pane_h = best_y1.saturating_sub(best_y0);
        if pane_h < self.config.min_blit_height
            || u64::from(pane_w) * u64::from(pane_h) < self.config.min_blit_area
        {
            return false;
        }

        let op = BlitOp::new(
            src_x0 as u16,
            best_y0 as u16,
            best_x0 as u16,
            best_y0 as u16,
            pane_w as u16,
            pane_h as u16,
        );
        self.planned.push(PlannedBlit {
            op,
            fully_verified: true,
        });
        self.apply_blit_to_dirty_grid(grid, op, true, false);
        true
    }

    /// Verifies row-by-row equality for a candidate `BlitOp` (used for OS hints).
    fn verify_blit_rows(&mut self, prev: FrameView<'_>, curr: FrameView<'_>, op: BlitOp) -> bool {
        let w_bytes = (op.width as usize) * BYTES_PER_PIXEL;
        let src_bx0 = (op.src_x as usize) * BYTES_PER_PIXEL;
        let dst_bx0 = (op.dst_x as usize) * BYTES_PER_PIXEL;
        let mut all_exact = true;
        for row in 0..u32::from(op.height) {
            let sy = u32::from(op.src_y) + row;
            let dy = u32::from(op.dst_y) + row;
            let exact = prev.row_bytes(sy)[src_bx0..src_bx0 + w_bytes]
                == curr.row_bytes(dy)[dst_bx0..dst_bx0 + w_bytes];
            self.row_exact[dy as usize] = exact;
            if !exact {
                all_exact = false;
            }
        }
        all_exact
    }

    /// Updates `grid`'s dirty flags for every tile touching `op.dst_rect()`:
    /// - Any tile fully inside `op.dst_rect()` whose rows are all exact-verified is marked CLEAN.
    /// - Any tile intersecting an unverified row or partial boundary of `op.dst_rect()` is marked
    ///   DIRTY so pixel-level diff against virtual post-blit state guarantees 100% bit-exactness.
    fn apply_blit_to_dirty_grid(
        &self,
        grid: &mut TileGrid,
        op: BlitOp,
        fully_verified: bool,
        use_row_exact_table: bool,
    ) {
        let dst = op.dst_rect();
        if dst.is_empty() {
            return;
        }
        let ts = grid.tile_size();
        let tx0 = dst.x / ts;
        let ty0 = dst.y / ts;
        let tx1 = (dst.right() - 1) / ts;
        let ty1 = (dst.bottom() - 1) / ts;

        for ty in ty0..=ty1 {
            for tx in tx0..=tx1 {
                let trect = grid.tile_rect(tx, ty);
                let idx = grid.tile_index(tx, ty);
                if dst.contains_rect(trect) {
                    let tile_exact = if fully_verified {
                        true
                    } else if use_row_exact_table {
                        (trect.y..trect.bottom()).all(|y| self.row_exact[y as usize])
                    } else {
                        false
                    };
                    grid.dirty_flags_mut()[idx] = !tile_exact;
                } else {
                    // Partial overlap: keep/mark dirty so tightening checks only uncovered/mismatched pixels.
                    // If the tile was previously clean AND the overlapping portion is fully verified,
                    // wait: pixels inside `dst` match `curr` identically, and pixels outside `dst`
                    // were untouched by the blit (still equal to `prev == curr`)!
                    if !fully_verified {
                        grid.dirty_flags_mut()[idx] = true;
                    }
                }
            }
        }
    }
}

/// Finds the pixel bounding box of the largest contiguous run of tile columns that each
/// have at least 3 dirty tile rows (isolating a scrolling viewport from isolated dirty UI
/// controls like a moving scrollbar thumb or status bar clock).
fn dominant_vertical_scroll_bounds(grid: &TileGrid) -> Option<Rect> {
    let cols = grid.cols();
    let rows = grid.rows();
    let flags = grid.dirty_flags();

    let mut best_c0 = 0u32;
    let mut best_c1 = 0u32;
    let mut best_tiles = 0u32;
    let mut best_min_ty = u32::MAX;
    let mut best_max_ty = 0u32;

    let mut cur_c0 = 0u32;
    let mut cur_tiles = 0u32;
    let mut cur_min_ty = u32::MAX;
    let mut cur_max_ty = 0u32;
    let mut in_run = false;

    for tx in 0..cols {
        let mut col_dirty = 0u32;
        let mut col_min_ty = u32::MAX;
        let mut col_max_ty = 0u32;
        for ty in 0..rows {
            if flags[grid.tile_index(tx, ty)] {
                col_dirty += 1;
                col_min_ty = col_min_ty.min(ty);
                col_max_ty = col_max_ty.max(ty);
            }
        }

        if col_dirty >= 3 {
            if !in_run {
                cur_c0 = tx;
                cur_tiles = 0;
                cur_min_ty = u32::MAX;
                cur_max_ty = 0;
                in_run = true;
            }
            cur_tiles += col_dirty;
            cur_min_ty = cur_min_ty.min(col_min_ty);
            cur_max_ty = cur_max_ty.max(col_max_ty);
            if cur_tiles > best_tiles {
                best_tiles = cur_tiles;
                best_c0 = cur_c0;
                best_c1 = tx + 1;
                best_min_ty = cur_min_ty;
                best_max_ty = cur_max_ty;
            }
        } else {
            in_run = false;
        }
    }

    if best_tiles == 0 || best_c1 <= best_c0 {
        return None;
    }
    let tl = grid.tile_rect(best_c0, best_min_ty);
    let br = grid.tile_rect(best_c1 - 1, best_max_ty);
    Some(tl.union(br))
}

#[inline]
fn tighten_row_horizontal_edges(
    p_row: &[u8],
    c_row: &[u8],
    px0: u32,
    px1: u32,
    min_blit_width: u32,
    pane_x0: &mut u32,
    pane_x1: &mut u32,
) -> bool {
    let probe_b0 = (px0 as usize) * BYTES_PER_PIXEL;
    let probe_b1 = (px1 as usize) * BYTES_PER_PIXEL;
    let bx0 = (*pane_x0 as usize) * BYTES_PER_PIXEL;
    let bx1 = (*pane_x1 as usize) * BYTES_PER_PIXEL;
    let mut tightened = false;

    if *pane_x0 < px0 && p_row[bx0..probe_b0] != c_row[bx0..probe_b0] {
        let mut lx = px0;
        while lx > *pane_x0 {
            let b = ((lx - 1) as usize) * BYTES_PER_PIXEL;
            if p_row[b..b + 4] != c_row[b..b + 4] {
                break;
            }
            lx -= 1;
        }
        if lx > *pane_x0 && pane_x1.saturating_sub(lx) >= min_blit_width {
            *pane_x0 = lx;
            tightened = true;
        }
    }
    if *pane_x1 > px1 && p_row[probe_b1..bx1] != c_row[probe_b1..bx1] {
        let mut rx = px1;
        while rx < *pane_x1 {
            let b = (rx as usize) * BYTES_PER_PIXEL;
            if p_row[b..b + 4] != c_row[b..b + 4] {
                break;
            }
            rx += 1;
        }
        if rx < *pane_x1 && rx.saturating_sub(*pane_x0) >= min_blit_width {
            *pane_x1 = rx;
            tightened = true;
        }
    }
    tightened
}

/// Samples up to 24 evenly spaced rows in `y_range` to establish initial horizontal pane
/// boundaries `[pane_x0, pane_x1]` before the fused single-pass verification sweep.
#[allow(clippy::too_many_arguments)]
fn refine_horizontal_bounds_sampled(
    prev: FrameView<'_>,
    curr: FrameView<'_>,
    dy: i32,
    y_range: std::ops::Range<u32>,
    min_x: u32,
    max_x: u32,
    probe_x0: u32,
    probe_x1: u32,
) -> (u32, u32) {
    let mut left_bound = min_x;
    let mut right_bound = max_x;
    let probe_b0 = (probe_x0 as usize) * BYTES_PER_PIXEL;
    let probe_b1 = (probe_x1 as usize) * BYTES_PER_PIXEL;
    let span = y_range.end.saturating_sub(y_range.start);
    let step = (span / 24).max(1);
    let mut matched_any = false;

    let mut y_dst = y_range.start;
    while y_dst < y_range.end {
        let y_src = (y_dst.cast_signed() - dy) as u32;
        let p_row = prev.row_bytes(y_src);
        let c_row = curr.row_bytes(y_dst);
        if p_row[probe_b0..probe_b1] == c_row[probe_b0..probe_b1] {
            matched_any = true;
            if left_bound < probe_x0 {
                let lb = (left_bound as usize) * BYTES_PER_PIXEL;
                if p_row[lb..probe_b0] != c_row[lb..probe_b0] {
                    let mut lx = probe_x0;
                    while lx > left_bound {
                        let b = ((lx - 1) as usize) * BYTES_PER_PIXEL;
                        if p_row[b..b + 4] != c_row[b..b + 4] {
                            break;
                        }
                        lx -= 1;
                    }
                    left_bound = lx;
                }
            }
            if right_bound > probe_x1 {
                let rb = (right_bound as usize) * BYTES_PER_PIXEL;
                if p_row[probe_b1..rb] != c_row[probe_b1..rb] {
                    let mut rx = probe_x1;
                    while rx < right_bound {
                        let b = (rx as usize) * BYTES_PER_PIXEL;
                        if p_row[b..b + 4] != c_row[b..b + 4] {
                            break;
                        }
                        rx += 1;
                    }
                    right_bound = rx;
                }
            }
        }
        y_dst += step;
    }

    if matched_any {
        (left_bound, right_bound)
    } else {
        (probe_x0, probe_x0)
    }
}

/// Checks whether at least 6 out of 8 equal horizontal chunks of two row segments match.
#[inline]
fn row_mostly_matches(a: &[u8], b: &[u8], len: usize) -> bool {
    if len < 64 {
        return false;
    }
    let chunk = (len / 8) & !3;
    if chunk == 0 {
        return false;
    }
    let mut matched = 0u32;
    for i in 0..8 {
        let s = i * chunk;
        let e = if i == 7 { len } else { s + chunk };
        if a[s..e] == b[s..e] {
            matched += 1;
        }
    }
    matched >= 6
}

/// Hashes every vertical column `x in x0..x1` over rows `y0..y1` into `hashes`/`uniform`.
fn hash_column_strip(
    frame: FrameView<'_>,
    x0: u32,
    x1: u32,
    y0: u32,
    y1: u32,
    hashes: &mut [u64],
    uniform: &mut [bool],
) {
    const M1: u64 = 0x9E37_79B1_85EB_CA87;
    if y0 >= y1 {
        return;
    }
    let first_row = frame.row_bytes(y0);
    for x in x0..x1 {
        let b = (x as usize) * BYTES_PER_PIXEL;
        let px = u32::from_le_bytes([
            first_row[b],
            first_row[b + 1],
            first_row[b + 2],
            first_row[b + 3],
        ]);
        hashes[x as usize] = u64::from(px) ^ 0x9E37_79B9_7F4A_7C15;
        uniform[x as usize] = true;
    }
    for y in (y0 + 1)..y1 {
        let row = frame.row_bytes(y);
        for x in x0..x1 {
            let b = (x as usize) * BYTES_PER_PIXEL;
            let px = u32::from_le_bytes([row[b], row[b + 1], row[b + 2], row[b + 3]]);
            let first_px = u32::from_le_bytes([
                first_row[b],
                first_row[b + 1],
                first_row[b + 2],
                first_row[b + 3],
            ]);
            if px != first_px {
                uniform[x as usize] = false;
            }
            let h = hashes[x as usize];
            hashes[x as usize] = (h ^ u64::from(px)).wrapping_mul(M1).rotate_left(27);
        }
    }
}

#[inline]
fn columns_equal(
    prev: FrameView<'_>,
    curr: FrameView<'_>,
    sx: u32,
    dx: u32,
    y0: u32,
    y1: u32,
) -> bool {
    let sb = (sx as usize) * BYTES_PER_PIXEL;
    let db = (dx as usize) * BYTES_PER_PIXEL;
    for y in y0..y1 {
        if prev.row_bytes(y)[sb..sb + 4] != curr.row_bytes(y)[db..db + 4] {
            return false;
        }
    }
    true
}

/// Computes the exact tight bounding box of pixels inside `tile_rect` where `curr`
/// differs from the virtual post-blit framebuffer state (reading from `prev` offset by
/// any covering `BlitOp`). Returns `None` if all pixels already match bit-for-bit.
pub fn tighten_dirty_rect_after_blits(
    prev: FrameView<'_>,
    curr: FrameView<'_>,
    tile_rect: Rect,
    blits: &[BlitOp],
) -> Option<Rect> {
    let mut min_x = u32::MAX;
    let mut min_y = u32::MAX;
    let mut max_x = 0u32;
    let mut max_y = 0u32;

    // Fast path: check if a single blit covers the whole tile or no blit touches it.
    let mut covering_blit: Option<BlitOp> = None;
    let mut any_intersect = false;
    for &b in blits {
        let dst = b.dst_rect();
        if dst.contains_rect(tile_rect) {
            covering_blit = Some(b);
            any_intersect = true;
            break;
        }
        if dst.intersects(tile_rect) {
            any_intersect = true;
        }
    }

    if !any_intersect {
        // Direct row comparison `prev` vs `curr` within `tile_rect`.
        let bx0 = (tile_rect.x as usize) * BYTES_PER_PIXEL;
        let bx1 = (tile_rect.right() as usize) * BYTES_PER_PIXEL;
        for y in tile_rect.y..tile_rect.bottom() {
            let pr = &prev.row_bytes(y)[bx0..bx1];
            let cr = &curr.row_bytes(y)[bx0..bx1];
            if pr == cr {
                continue;
            }
            update_row_diff_bounds(
                pr,
                cr,
                tile_rect.x,
                y,
                &mut min_x,
                &mut max_x,
                &mut min_y,
                &mut max_y,
            );
        }
    } else if let Some(b) = covering_blit {
        // Direct row comparison `prev[y - dy, x - dx]` vs `curr[y, x]`.
        let dx = b.dx();
        let dy = b.dy();
        let p_bx0 = ((tile_rect.x.cast_signed() - dx) as usize) * BYTES_PER_PIXEL;
        let p_bx1 = ((tile_rect.right().cast_signed() - dx) as usize) * BYTES_PER_PIXEL;
        let c_bx0 = (tile_rect.x as usize) * BYTES_PER_PIXEL;
        let c_bx1 = (tile_rect.right() as usize) * BYTES_PER_PIXEL;
        for y in tile_rect.y..tile_rect.bottom() {
            let py = (y.cast_signed() - dy) as u32;
            let pr = &prev.row_bytes(py)[p_bx0..p_bx1];
            let cr = &curr.row_bytes(y)[c_bx0..c_bx1];
            if pr == cr {
                continue;
            }
            update_row_diff_bounds(
                pr,
                cr,
                tile_rect.x,
                y,
                &mut min_x,
                &mut max_x,
                &mut min_y,
                &mut max_y,
            );
        }
    } else if blits.len() == 1 {
        tighten_single_blit_partial(
            prev, curr, tile_rect, blits[0], &mut min_x, &mut max_x, &mut min_y, &mut max_y,
        );
    } else {
        // Multi-blit partial intersection: per-pixel virtual lookup.
        for y in tile_rect.y..tile_rect.bottom() {
            let c_row = curr.row_bytes(y);
            for x in tile_rect.x..tile_rect.right() {
                let expected = virtual_post_blit_pixel(prev, blits, x, y);
                let cb = (x as usize) * BYTES_PER_PIXEL;
                if expected != [c_row[cb], c_row[cb + 1], c_row[cb + 2], c_row[cb + 3]] {
                    min_x = min_x.min(x);
                    max_x = max_x.max(x);
                    min_y = min_y.min(y);
                    max_y = max_y.max(y);
                }
            }
        }
    }

    if min_x == u32::MAX {
        None
    } else {
        Some(Rect::new(
            min_x,
            min_y,
            max_x - min_x + 1,
            max_y - min_y + 1,
        ))
    }
}

#[inline]
#[allow(clippy::too_many_arguments)]
fn tighten_single_blit_partial(
    prev: FrameView<'_>,
    curr: FrameView<'_>,
    tile_rect: Rect,
    blit: BlitOp,
    min_x: &mut u32,
    max_x: &mut u32,
    min_y: &mut u32,
    max_y: &mut u32,
) {
    let dst = blit.dst_rect();
    let dx = blit.dx();
    let dy = blit.dy();
    let tx0 = tile_rect.x;
    let tx1 = tile_rect.right();
    let ix0 = tx0.max(dst.x).min(tx1);
    let ix1 = tx1.min(dst.right()).max(ix0);

    for y in tile_rect.y..tile_rect.bottom() {
        let c_row = curr.row_bytes(y);
        if y < dst.y || y >= dst.bottom() || ix0 >= ix1 {
            let p_row = prev.row_bytes(y);
            let bx0 = (tx0 as usize) * BYTES_PER_PIXEL;
            let bx1 = (tx1 as usize) * BYTES_PER_PIXEL;
            if p_row[bx0..bx1] != c_row[bx0..bx1] {
                update_row_diff_bounds(
                    &p_row[bx0..bx1],
                    &c_row[bx0..bx1],
                    tx0,
                    y,
                    min_x,
                    max_x,
                    min_y,
                    max_y,
                );
            }
            continue;
        }
        if tx0 < ix0 {
            let p_row = prev.row_bytes(y);
            let bx0 = (tx0 as usize) * BYTES_PER_PIXEL;
            let bx1 = (ix0 as usize) * BYTES_PER_PIXEL;
            if p_row[bx0..bx1] != c_row[bx0..bx1] {
                update_row_diff_bounds(
                    &p_row[bx0..bx1],
                    &c_row[bx0..bx1],
                    tx0,
                    y,
                    min_x,
                    max_x,
                    min_y,
                    max_y,
                );
            }
        }
        {
            let py = (y.cast_signed() - dy) as u32;
            let p_row = prev.row_bytes(py);
            let p_bx0 = ((ix0.cast_signed() - dx) as usize) * BYTES_PER_PIXEL;
            let p_bx1 = ((ix1.cast_signed() - dx) as usize) * BYTES_PER_PIXEL;
            let c_bx0 = (ix0 as usize) * BYTES_PER_PIXEL;
            let c_bx1 = (ix1 as usize) * BYTES_PER_PIXEL;
            if p_row[p_bx0..p_bx1] != c_row[c_bx0..c_bx1] {
                update_row_diff_bounds(
                    &p_row[p_bx0..p_bx1],
                    &c_row[c_bx0..c_bx1],
                    ix0,
                    y,
                    min_x,
                    max_x,
                    min_y,
                    max_y,
                );
            }
        }
        if ix1 < tx1 {
            let p_row = prev.row_bytes(y);
            let bx0 = (ix1 as usize) * BYTES_PER_PIXEL;
            let bx1 = (tx1 as usize) * BYTES_PER_PIXEL;
            if p_row[bx0..bx1] != c_row[bx0..bx1] {
                update_row_diff_bounds(
                    &p_row[bx0..bx1],
                    &c_row[bx0..bx1],
                    ix1,
                    y,
                    min_x,
                    max_x,
                    min_y,
                    max_y,
                );
            }
        }
    }
}

#[inline]
#[allow(clippy::too_many_arguments)]
fn update_row_diff_bounds(
    pr: &[u8],
    cr: &[u8],
    base_x: u32,
    y: u32,
    min_x: &mut u32,
    max_x: &mut u32,
    min_y: &mut u32,
    max_y: &mut u32,
) {
    let px_count = pr.len() / BYTES_PER_PIXEL;
    // Scan from left to find first differing pixel.
    let mut first = 0usize;
    while first < px_count {
        let b = first * BYTES_PER_PIXEL;
        if pr[b..b + 4] != cr[b..b + 4] {
            break;
        }
        first += 1;
    }
    if first == px_count {
        return;
    }
    // Scan from right to find last differing pixel.
    let mut last = px_count - 1;
    while last > first {
        let b = last * BYTES_PER_PIXEL;
        if pr[b..b + 4] != cr[b..b + 4] {
            break;
        }
        last -= 1;
    }
    *min_x = (*min_x).min(base_x + first as u32);
    *max_x = (*max_x).max(base_x + last as u32);
    *min_y = (*min_y).min(y);
    *max_y = (*max_y).max(y);
}

#[inline]
fn virtual_post_blit_pixel(prev: FrameView<'_>, blits: &[BlitOp], x: u32, y: u32) -> [u8; 4] {
    for b in blits.iter().rev() {
        if b.dst_rect().contains_point(x, y) {
            let sx = (x.cast_signed() - b.dx()) as u32;
            let sy = (y.cast_signed() - b.dy()) as u32;
            return prev.pixel_at(sx, sy);
        }
    }
    prev.pixel_at(x, y)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tile::PixelFormat;

    #[test]
    fn blit_op_wire_roundtrip_16_bytes() {
        assert_eq!(BlitOp::WIRE_SIZE, 16);
        let mut op = BlitOp::new(100, 200, 100, 184, 1500, 900);
        op.surface_id = 0x1234;
        op.flags = 0xABCD;
        let mut wire = [0u8; BlitOp::WIRE_SIZE];
        op.encode_into(&mut wire);
        // Verify exact USP v1 RFC §4.3 byte offsets: 12..14 = surface_id LE, 14..16 = flags LE.
        assert_eq!(&wire[12..14], &0x1234u16.to_le_bytes());
        assert_eq!(&wire[14..16], &0xABCDu16.to_le_bytes());
        assert_eq!(BlitOp::decode_from(&wire), op);
    }

    #[test]
    fn vertical_scroll_detected_inside_static_ide_chrome() {
        let w = 640u32;
        let h = 480u32;
        let mut prev_buf = vec![0u8; (w * h * 4) as usize];
        let mut curr_buf = vec![0u8; (w * h * 4) as usize];

        // Paint static left sidebar (0..120) and static top bar (0..32) with distinct pattern.
        for y in 0..h {
            for x in 0..w {
                let idx = ((y * w + x) * 4) as usize;
                if x < 120 || y < 32 {
                    let v = ((x * 7 + y * 13) & 0xFF) as u8;
                    prev_buf[idx..idx + 4].copy_from_slice(&[v, 40, 60, 255]);
                    curr_buf[idx..idx + 4].copy_from_slice(&[v, 40, 60, 255]);
                } else {
                    // Editor content: distinct row pattern per logical line.
                    let draw_line = |buf: &mut [u8], px: u32, py: u32, logical_y: u32| {
                        let i = ((py * w + px) * 4) as usize;
                        let line_id = logical_y / 16;
                        let hash = line_id
                            .wrapping_mul(0x9E37_79B1)
                            .wrapping_add(px.wrapping_mul(0x85EB_CA6B))
                            ^ (logical_y % 16).wrapping_mul(0xC2B2_AE35);
                        let is_text = (logical_y % 16) < 10 && (hash >> 29) == 0;
                        if is_text {
                            buf[i..i + 4].copy_from_slice(&[220, 200, 180, 255]);
                        } else {
                            buf[i..i + 4].copy_from_slice(&[30, 30, 46, 255]);
                        }
                    };
                    draw_line(&mut prev_buf, x, y, y);
                    // Scroll up by 16 pixels (dy = -16) inside editor.
                    draw_line(&mut curr_buf, x, y, y + 16);
                }
            }
        }

        let prev = FrameView::new(&prev_buf, w, h, PixelFormat::Bgra8).unwrap();
        let curr = FrameView::new(&curr_buf, w, h, PixelFormat::Bgra8).unwrap();
        let mut grid = TileGrid::new(w, h, 64).unwrap();
        grid.diff_frame(prev).unwrap();
        let dirty_before = grid.diff_frame(curr).unwrap();
        assert!(dirty_before > 30);

        let mut detector = ScrollDetector::new(w, h, ScrollConfig::default());
        detector.detect(prev, curr, &mut grid);
        assert_eq!(detector.planned_blits().len(), 1);
        let blit = detector.planned_blits()[0];
        assert_eq!(blit.op.dy(), -16);
        assert_eq!(blit.op.dx(), 0);
        assert!(blit.fully_verified);
        // All interior editor tiles should be subtracted cleanly; only border tiles remain,
        // and after tightening only the newly exposed bottom 16px strip has actual differing pixels.
        assert!(
            grid.dirty_tiles().len() < dirty_before / 2,
            "remaining dirty tiles: {} vs before {}",
            grid.dirty_tiles().len(),
            dirty_before
        );
        let blits = [blit.op];
        let tightened: Vec<Rect> = grid
            .dirty_tiles()
            .iter()
            .filter_map(|c| {
                tighten_dirty_rect_after_blits(prev, curr, grid.tile_rect(c.tx, c.ty), &blits)
            })
            .collect();
        assert!(!tightened.is_empty());
        for r in &tightened {
            assert!(r.y >= h - 16, "unexpected non-exposed dirty rect {r:?}");
        }
    }

    #[test]
    fn horizontal_scroll_detected() {
        let w = 640u32;
        let h = 320u32;
        let mut prev_buf = vec![0u8; (w * h * 4) as usize];
        let mut curr_buf = vec![0u8; (w * h * 4) as usize];

        for y in 0..h {
            for x in 0..w {
                let idx = ((y * w + x) * 4) as usize;
                let make_px = |lx: u32, ly: u32| -> [u8; 4] {
                    let v = ((lx.wrapping_mul(17) ^ ly.wrapping_mul(29)) & 0xFF) as u8;
                    [
                        v,
                        (lx.wrapping_mul(3) & 0xFF) as u8,
                        (ly.wrapping_mul(5) & 0xFF) as u8,
                        255,
                    ]
                };
                prev_buf[idx..idx + 4].copy_from_slice(&make_px(x, y));
                // Shift right by 20px (dx = +20)
                curr_buf[idx..idx + 4].copy_from_slice(&make_px(x.wrapping_sub(20), y));
            }
        }

        let prev = FrameView::new(&prev_buf, w, h, PixelFormat::Bgra8).unwrap();
        let curr = FrameView::new(&curr_buf, w, h, PixelFormat::Bgra8).unwrap();
        let mut grid = TileGrid::new(w, h, 64).unwrap();
        grid.diff_frame(prev).unwrap();
        grid.diff_frame(curr).unwrap();

        let mut detector = ScrollDetector::new(w, h, ScrollConfig::default());
        detector.detect(prev, curr, &mut grid);
        assert_eq!(detector.planned_blits().len(), 1);
        let blit = detector.planned_blits()[0];
        assert_eq!(blit.op.dx(), 20);
        assert_eq!(blit.op.dy(), 0);
        assert!(blit.fully_verified);
    }
}
