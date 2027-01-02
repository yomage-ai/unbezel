//! Content-Adaptive Region Classifier (`TextUi` vs `MotionVideo` vs `SettleRefine`).
//!
//! Routes crisp text/UI/freshly-scrolled tiles to the lossless 4:4:4 `DamageTile`
//! encoder while routing sustained high-entropy video/3D regions to the hardware
//! video slice encoder, with automatic 1-frame lossless 4:4:4 settle refinement
//! as soon as motion stops.

use crate::scroll::BlitOp;
use crate::tile::{BYTES_PER_PIXEL, FrameView, Rect, TileCoord, TileGrid};

/// Content classification assigned to a tile.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TileClass {
    /// Crisp text, code, UI chrome, or freshly scrolled content -> 4:4:4 lossless `DamageTile`.
    TextUi,
    /// High-entropy sustained multi-frame motion -> hardware video slice (`VideoSliceRequest`).
    MotionVideo,
    /// Previously `MotionVideo` tile whose motion just stopped -> 1-frame 4:4:4 lossless refinement.
    SettleRefine,
}

/// Sampled spatial and temporal features used to classify a tile.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TileFeatures {
    /// Number of unique quantized RGB555 colors observed in the tile sample.
    pub unique_colors: u16,
    /// Fraction of adjacent sampled pixel pairs with zero color difference.
    pub flat_ratio: f32,
    /// Fraction of adjacent sampled pixel pairs with sharp high-contrast edges (`L1 >= 90`).
    pub sharp_edge_ratio: f32,
    /// Fraction of adjacent sampled pixel pairs with smooth/noisy gradients (`1 <= L1 < 90`).
    pub gradient_ratio: f32,
    /// Number of consecutive frames this tile experienced non-scroll dirty motion.
    pub motion_streak: u16,
}

/// Output record for one classified tile.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ClassifiedTile {
    /// Tile grid coordinate.
    pub coord: TileCoord,
    /// Pixel rectangle of this tile.
    pub rect: Rect,
    /// Assigned routing class.
    pub class: TileClass,
    /// Extracted content features.
    pub features: TileFeatures,
}

/// Tuning parameters for `TileClassifier`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ClassifierConfig {
    /// Consecutive non-scroll dirty frames required before classifying a high-entropy tile as `MotionVideo`.
    pub motion_streak_threshold: u16,
    /// Minimum quantized RGB555 colors (combined with `video_min_gradient_ratio`) for `MotionVideo`.
    pub video_min_unique_colors: u16,
    /// Quantized RGB555 color threshold indicating unmistakably high-entropy natural video/3D content.
    pub video_high_entropy_colors: u16,
    /// Minimum smooth/noisy gradient transition ratio required alongside `video_min_unique_colors`.
    pub video_min_gradient_ratio: f32,
    /// Tiles with flat-pixel ratio at or above this threshold stay `TextUi` (solid UI backgrounds + text).
    pub max_flat_ratio_for_video: f32,
    /// Emit automatic `SettleRefine` lossless 4:4:4 tiles once `MotionVideo` tiles stop moving.
    pub enable_settle_refinement: bool,
    /// Number of consecutive stationary frames required after video motion stops before
    /// emitting lossless 4:4:4 `SettleRefine` `DamageTile`s (clamped to `>= 1`, default `1`;
    /// set to `8..=10` for ~133–167 ms debounce on 60 Hz streams with 24/30 fps video).
    pub settle_delay_frames: u16,
    /// Maximum number of `SettleRefine` tiles emitted in a single frame (`0` = unlimited).
    /// Setting a bounded per-frame budget (e.g. `24`) refines full-screen 2K/4K video fallbacks
    /// progressively across stationary frames so every settle burst stays within one FEC block
    /// without causing Wi-Fi bufferbloat or UDP pool exhaustion.
    pub max_settle_tiles_per_frame: usize,
    /// Maximum wire bytes (header + payload) emitted by `SettleRefine` tiles in a single frame
    /// (`0` = unlimited). When non-zero, at least one settle tile is always emitted for progress
    /// and any remaining settle tiles above the byte cap stay marked pending for the next tick.
    pub max_settle_bytes_per_frame: usize,
    /// When `true`, defer `SettleRefine` emission on frames with heavy motion (scroll `BlitOp`s
    /// or more than `max_concurrent_settle_dirty_tiles` dirty tiles) so window dragging and
    /// scrolling stay ultra-low-latency while lossless sharpening resumes automatically.
    pub defer_settle_during_motion: bool,
    /// Maximum number of non-scroll dirty tiles that still allow stationary lossy tiles to
    /// advance `SettleRefine` when `defer_settle_during_motion` is `true` (`0` = defer on any
    /// dirty tile). Prevents sparse edits (typing, blinking cursor) from starving lossless
    /// sharpening on the rest of the stationary screen.
    pub max_concurrent_settle_dirty_tiles: usize,
}

impl Default for ClassifierConfig {
    fn default() -> Self {
        Self {
            motion_streak_threshold: 3,
            video_min_unique_colors: 24,
            video_high_entropy_colors: 44,
            video_min_gradient_ratio: 0.18,
            max_flat_ratio_for_video: 0.78,
            enable_settle_refinement: true,
            settle_delay_frames: 1,
            max_settle_tiles_per_frame: 0,
            max_settle_bytes_per_frame: 0,
            defer_settle_during_motion: false,
            max_concurrent_settle_dirty_tiles: 0,
        }
    }
}

/// Reusable zero-allocation content classifier over a `TileGrid`.
#[derive(Debug, Clone)]
pub struct TileClassifier {
    config: ClassifierConfig,
    cols: u32,
    rows: u32,
    motion_streak: Vec<u16>,
    was_video: Vec<bool>,
    // A `was_video` tile the viewer most likely shows sharp already. It only
    // covers a lost region update, so every visibly lossy tile goes first.
    recheck: Vec<bool>,
    // Dirty tiles changing from video to text must be covered in full.
    // Keep the pre-classification flag separate from the next frame's state.
    full_damage: Vec<bool>,
    still_streak: Vec<u16>,
    active_video_count: usize,
    classified: Vec<ClassifiedTile>,
}

impl TileClassifier {
    /// Creates a new `TileClassifier` sized for `cols x rows` tiles.
    pub fn new(cols: u32, rows: u32, config: ClassifierConfig) -> Self {
        let total = (cols as usize) * (rows as usize);
        Self {
            config,
            cols,
            rows,
            motion_streak: vec![0u16; total],
            was_video: vec![false; total],
            recheck: vec![false; total],
            full_damage: vec![false; total],
            still_streak: vec![0u16; total],
            active_video_count: 0,
            classified: Vec::with_capacity(total),
        }
    }

    /// Returns the classifier configuration.
    #[inline]
    pub const fn config(&self) -> ClassifierConfig {
        self.config
    }

    /// Resets temporal motion history (e.g. on keyframe or stream reset).
    pub fn reset(&mut self) {
        self.motion_streak.fill(0);
        self.was_video.fill(false);
        self.recheck.fill(false);
        self.full_damage.fill(false);
        self.still_streak.fill(0);
        self.active_video_count = 0;
        self.classified.clear();
    }

    /// Marks every tile in the grid as having received lossy video pixels (e.g. after an
    /// `AutoHybrid` full-frame video fallback) so stationary tiles converge back to exact
    /// 4:4:4 lossless `SettleRefine` tiles once motion pauses for `settle_delay_frames`.
    ///
    /// Performs zero heap allocations.
    pub fn mark_all_as_video_for_settle(&mut self) {
        if !self.config.enable_settle_refinement {
            return;
        }
        self.was_video.fill(true);
        self.recheck.fill(false);
        self.still_streak.fill(0);
        self.active_video_count = self.was_video.len();
    }

    /// Marks tiles under `regions` as showing lossy video, and every other tile as sharp but
    /// unconfirmed: the viewer replaces the whole screen if it misses the region update.
    ///
    /// Tiles outside `regions` that are still waiting to be sharpened keep their progress.
    pub fn mark_regions_as_video_for_settle(&mut self, grid: &TileGrid, regions: &[Rect]) {
        if !self.config.enable_settle_refinement {
            return;
        }
        for idx in 0..self.was_video.len() {
            let (tx, ty) = (idx as u32 % self.cols, idx as u32 / self.cols);
            let rect = grid.tile_rect(tx, ty);
            if regions.iter().any(|region| region.intersects(rect)) {
                self.recheck[idx] = false;
                self.still_streak[idx] = 0;
            } else if !self.was_video[idx] || self.recheck[idx] {
                // Starting over on every video frame holds rechecks until the video stops.
                self.recheck[idx] = true;
                self.still_streak[idx] = 0;
            }
        }
        self.was_video.fill(true);
        self.active_video_count = self.was_video.len();
    }

    /// Advances all pending `was_video` tiles to the threshold of `settle_delay_frames` so the
    /// next stationary `classify_frame` call begins emitting budgeted `SettleRefine` tiles
    /// immediately (used after an external zero-readback stationary countdown).
    pub fn mark_settle_ready_now(&mut self) {
        if !self.config.enable_settle_refinement {
            return;
        }
        let ready = self.config.settle_delay_frames.max(1).saturating_sub(1);
        for (was_v, still) in self.was_video.iter().zip(self.still_streak.iter_mut()) {
            if *was_v {
                *still = (*still).max(ready);
            }
        }
    }

    /// Marks all tiles intersecting `rect` as having received lossy video pixels so they
    /// emit lossless 4:4:4 `SettleRefine` tiles after `settle_delay_frames` stationary frames.
    ///
    /// Performs zero heap allocations.
    pub fn mark_rect_as_video_for_settle(&mut self, grid: &TileGrid, rect: Rect) {
        if !self.config.enable_settle_refinement || rect.is_empty() {
            return;
        }
        debug_assert_eq!(self.cols, grid.cols());
        debug_assert_eq!(self.rows, grid.rows());
        let cols = grid.cols() as usize;
        for ty in 0..grid.rows() {
            let base = (ty as usize) * cols;
            for tx in 0..grid.cols() {
                if grid.tile_rect(tx, ty).intersects(rect) {
                    let idx = base + tx as usize;
                    if !self.was_video[idx] {
                        self.was_video[idx] = true;
                        self.active_video_count += 1;
                    }
                    self.recheck[idx] = false;
                    self.still_streak[idx] = 0;
                }
            }
        }
    }

    /// Returns `true` if any tiles were `MotionVideo` on the previous frame and may need
    /// 1-frame settle refinement if they became stationary on the current frame.
    #[inline]
    pub const fn has_active_video(&self) -> bool {
        self.active_video_count > 0
    }

    pub(crate) fn is_lossy(&self, index: usize) -> bool {
        self.was_video[index] && !self.recheck[index]
    }

    pub(crate) fn needs_recheck(&self, index: usize) -> bool {
        self.was_video[index] && self.recheck[index]
    }

    pub(crate) fn mark_recheck(&mut self, index: usize) {
        if self.config.enable_settle_refinement && !self.was_video[index] {
            self.was_video[index] = true;
            self.recheck[index] = true;
            self.still_streak[index] = 0;
            self.active_video_count += 1;
        }
    }

    /// Re-queues tiles intersecting `rect` as immediately ready for `SettleRefine` on the next
    /// tick (used when a per-frame settle byte budget defers trailing settle tiles without losing
    /// tracking of lossy pixels).
    pub(crate) fn requeue_settle_rect(&mut self, grid: &TileGrid, rect: Rect) {
        if !self.config.enable_settle_refinement || rect.is_empty() {
            return;
        }
        debug_assert_eq!(self.cols, grid.cols());
        debug_assert_eq!(self.rows, grid.rows());
        let cols = grid.cols() as usize;
        let ready_streak = self.config.settle_delay_frames.max(1);
        for ty in 0..grid.rows() {
            let base = (ty as usize) * cols;
            for tx in 0..grid.cols() {
                if grid.tile_rect(tx, ty).intersects(rect) {
                    let idx = base + tx as usize;
                    if !self.was_video[idx] {
                        self.was_video[idx] = true;
                        self.active_video_count += 1;
                    }
                    self.still_streak[idx] = ready_streak;
                }
            }
        }
    }

    /// Only queried for `TextUi` tiles from the current classification.
    pub(crate) fn needs_full_damage(&self, index: usize) -> bool {
        self.full_damage[index]
    }

    /// Returns the classification results from the most recent `classify_frame` call.
    #[inline]
    pub fn classified_tiles(&self) -> &[ClassifiedTile] {
        &self.classified
    }

    #[allow(clippy::too_many_arguments)]
    fn handle_clean_video_tile(
        &mut self,
        idx: usize,
        tx: u32,
        ty: u32,
        grid: &TileGrid,
        settle_delay: u16,
        settle_cap: usize,
        defer_settle: bool,
        settle_emitted: &mut usize,
    ) -> bool {
        if !self.config.enable_settle_refinement {
            self.was_video[idx] = false;
            self.still_streak[idx] = 0;
            return false;
        }
        if defer_settle {
            self.still_streak[idx] = 0;
            return true;
        }
        let still = self.still_streak[idx].saturating_add(1);
        if still < settle_delay {
            self.still_streak[idx] = still;
            return true;
        }
        if settle_cap != 0 && *settle_emitted >= settle_cap {
            // Budget reached for this frame; keep ready for the next stationary frame.
            self.still_streak[idx] = settle_delay;
            return true;
        }
        self.was_video[idx] = false;
        self.still_streak[idx] = 0;
        *settle_emitted += 1;
        let rect = grid.tile_rect(tx, ty);
        self.classified.push(ClassifiedTile {
            coord: TileCoord::new(tx, ty),
            rect,
            class: TileClass::SettleRefine,
            features: TileFeatures {
                unique_colors: 0,
                flat_ratio: 0.0,
                sharp_edge_ratio: 0.0,
                gradient_ratio: 0.0,
                motion_streak: 0,
            },
        });
        false
    }

    /// Classifies all dirty tiles in `grid` (plus any previously `MotionVideo` tiles that
    /// became stationary and require 1-frame `SettleRefine`).
    ///
    /// Performs zero heap allocations in steady state.
    pub fn classify_frame(
        &mut self,
        frame: FrameView<'_>,
        grid: &TileGrid,
        scroll_blits: &[BlitOp],
    ) -> &[ClassifiedTile] {
        debug_assert_eq!(self.cols, grid.cols());
        debug_assert_eq!(self.rows, grid.rows());
        self.classified.clear();

        let cols = grid.cols() as usize;
        let dirty_flags = grid.dirty_flags();
        let ts = grid.tile_size();
        let settle_delay = self.config.settle_delay_frames.max(1);
        let settle_cap = self.config.max_settle_tiles_per_frame;
        let defer_settle = self.config.defer_settle_during_motion
            && (!scroll_blits.is_empty()
                || grid.dirty_tiles().len() > self.config.max_concurrent_settle_dirty_tiles);
        let mut settle_emitted = 0usize;
        let mut next_video_count = 0usize;
        // Motion elsewhere must not hold rechecks back forever.
        let hold_rechecks =
            (0..self.was_video.len()).any(|idx| !dirty_flags[idx] && self.is_lossy(idx));

        for ty in 0..grid.rows() {
            let base = (ty as usize) * cols;
            for tx in 0..grid.cols() {
                let idx = base + tx as usize;
                let is_dirty = dirty_flags[idx];

                if !is_dirty {
                    self.motion_streak[idx] = 0;
                    if self.was_video[idx]
                        && self.handle_clean_video_tile(
                            idx,
                            tx,
                            ty,
                            grid,
                            settle_delay,
                            settle_cap,
                            defer_settle || (hold_rechecks && self.recheck[idx]),
                            &mut settle_emitted,
                        )
                    {
                        next_video_count += 1;
                    }
                    continue;
                }

                let rect = grid.tile_rect(tx, ty);
                self.full_damage[idx] = self.was_video[idx];
                let was_paused_video = self.was_video[idx] && self.still_streak[idx] > 0;
                self.still_streak[idx] = 0;

                // Freshly scrolled regions (adjacent to or exposed by a BlitOp) stay sharp TextUi.
                if is_scroll_affected(rect, scroll_blits, ts) {
                    self.motion_streak[idx] = 0;
                    self.was_video[idx] = false;
                    let features = extract_tile_features(frame, rect, 0);
                    self.classified.push(ClassifiedTile {
                        coord: TileCoord::new(tx, ty),
                        rect,
                        class: TileClass::TextUi,
                        features,
                    });
                    continue;
                }

                let streak = if was_paused_video {
                    self.config.motion_streak_threshold
                } else {
                    self.motion_streak[idx].saturating_add(1)
                };
                self.motion_streak[idx] = streak;
                let features = extract_tile_features(frame, rect, streak);

                let is_motion_video = streak >= self.config.motion_streak_threshold
                    && features.flat_ratio < self.config.max_flat_ratio_for_video
                    && (features.unique_colors >= self.config.video_high_entropy_colors
                        || (features.unique_colors >= self.config.video_min_unique_colors
                            && features.gradient_ratio >= self.config.video_min_gradient_ratio));

                let class = if is_motion_video {
                    self.was_video[idx] = true;
                    self.recheck[idx] = false;
                    next_video_count += 1;
                    TileClass::MotionVideo
                } else {
                    self.was_video[idx] = false;
                    TileClass::TextUi
                };

                self.classified.push(ClassifiedTile {
                    coord: TileCoord::new(tx, ty),
                    rect,
                    class,
                    features,
                });
            }
        }

        self.active_video_count = next_video_count;
        &self.classified
    }
}

/// Checks whether `rect` lies inside or immediately adjacent to the union of any `BlitOp`
/// (i.e., a newly exposed scroll strip).
#[inline]
fn is_scroll_affected(rect: Rect, blits: &[BlitOp], tile_size: u32) -> bool {
    for b in blits {
        let affected = b.src_rect().union(b.dst_rect());
        let expanded = Rect::new(
            affected.x.saturating_sub(tile_size),
            affected.y.saturating_sub(tile_size),
            affected.width.saturating_add(tile_size.saturating_mul(2)),
            affected.height.saturating_add(tile_size.saturating_mul(2)),
        );
        if expanded.intersects(rect) {
            return true;
        }
    }
    false
}

/// Extracts spatial content features over `rect` using a fast 2x2 subsampled scan
/// and a stack-allocated 128-slot open-addressed RGB555 color set (zero allocations).
pub fn extract_tile_features(frame: FrameView<'_>, rect: Rect, motion_streak: u16) -> TileFeatures {
    // 128-slot open-addressed table of 15-bit RGB555 keys (0xFFFF = empty).
    const SET_CAP: usize = 128;
    const SET_MASK: usize = SET_CAP - 1;
    let mut color_set = [u16::MAX; SET_CAP];
    let mut unique_colors = 0u16;

    let mut pairs = 0u32;
    let mut flat_pairs = 0u32;
    let mut sharp_pairs = 0u32;
    let mut grad_pairs = 0u32;

    let step_x = if rect.width >= 32 { 2 } else { 1 };
    let step_y = if rect.height >= 32 { 2 } else { 1 };
    let fmt = frame.format;

    let mut row_y = rect.y;
    while row_y < rect.bottom() {
        let row = frame.row_bytes(row_y);
        let mut prev_rgb: Option<(i32, i32, i32)> = None;
        let mut col_x = rect.x;
        while col_x < rect.right() {
            let byte_off = (col_x as usize) * BYTES_PER_PIXEL;
            let (red, green, blue, _alpha) = fmt.unpack_rgba([
                row[byte_off],
                row[byte_off + 1],
                row[byte_off + 2],
                row[byte_off + 3],
            ]);

            // Quantize to RGB555 (15-bit) so slight 1-2 LSB dithering doesn't spoof video,
            // while true natural video/gradients rapidly saturate unique color counts.
            let key = ((u16::from(red >> 3)) << 10)
                | ((u16::from(green >> 3)) << 5)
                | u16::from(blue >> 3);
            if unique_colors < 96 {
                let mut slot = ((key.wrapping_mul(0x9E37)) as usize) & SET_MASK;
                for _ in 0..16 {
                    let cur = color_set[slot];
                    if cur == key {
                        break;
                    }
                    if cur == u16::MAX {
                        color_set[slot] = key;
                        unique_colors += 1;
                        break;
                    }
                    slot = (slot + 1) & SET_MASK;
                }
            }

            let cur_rgb = (i32::from(red), i32::from(green), i32::from(blue));
            if let Some((pr, pg, pb)) = prev_rgb {
                let l1 = (cur_rgb.0 - pr).abs() + (cur_rgb.1 - pg).abs() + (cur_rgb.2 - pb).abs();
                pairs += 1;
                if l1 == 0 {
                    flat_pairs += 1;
                } else if l1 >= 90 {
                    sharp_pairs += 1;
                } else {
                    grad_pairs += 1;
                }
            }
            prev_rgb = Some(cur_rgb);
            col_x += step_x;
        }
        row_y += step_y;
    }

    let denom = pairs.max(1) as f32;
    TileFeatures {
        unique_colors,
        flat_ratio: (flat_pairs as f32) / denom,
        sharp_edge_ratio: (sharp_pairs as f32) / denom,
        gradient_ratio: (grad_pairs as f32) / denom,
        motion_streak,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tile::PixelFormat;

    #[test]
    fn classifies_text_ui_vs_motion_video_and_triggers_settle_refine() {
        let width = 128u32;
        let height = 64u32;
        let mut grid = TileGrid::new(width, height, 64).unwrap();
        let mut classifier =
            TileClassifier::new(grid.cols(), grid.rows(), ClassifierConfig::default());
        let mut buf = vec![0u8; (width * height * 4) as usize];

        // Tile (0,0): crisp 2-color text pattern toggling every frame (e.g. fast typing / terminal).
        // Tile (1,0): high-entropy colorful smoothly varying video frame changing every frame.
        for frame_idx in 0u32..5 {
            for py in 0..height {
                for px in 0..width {
                    let off = ((py * width + px) * 4) as usize;
                    if px < 64 {
                        // Crisp 2-color text pattern
                        let on = ((px + frame_idx) % 7 == 0) && (py % 12 < 8);
                        let pixel = if on {
                            [230, 220, 210, 255]
                        } else {
                            [30, 30, 46, 255]
                        };
                        buf[off..off + 4].copy_from_slice(&pixel);
                    } else {
                        // High-entropy colorful animated video gradient
                        let red = ((px.wrapping_mul(5) + py.wrapping_mul(3) + frame_idx * 17)
                            & 0xFF) as u8;
                        let green = ((px.wrapping_mul(3) + py.wrapping_mul(7) + frame_idx * 29)
                            & 0xFF) as u8;
                        let blue = ((px.wrapping_mul(11) ^ py.wrapping_mul(5))
                            .wrapping_add(frame_idx * 13)
                            & 0xFF) as u8;
                        buf[off..off + 4].copy_from_slice(&[blue, green, red, 255]);
                    }
                }
            }
            let view = FrameView::new(&buf, width, height, PixelFormat::Bgra8).unwrap();
            grid.diff_frame(view).unwrap();
            let classified = classifier.classify_frame(view, &grid, &[]);
            assert_eq!(classified.len(), 2);
            // Left tile is ALWAYS TextUi even across 5 consecutive changing frames.
            assert_eq!(classified[0].class, TileClass::TextUi);
            // Right tile transitions to MotionVideo on frame 2 (3rd consecutive frame, 0-indexed).
            if frame_idx < 2 {
                assert_eq!(classified[1].class, TileClass::TextUi);
            } else {
                assert_eq!(classified[1].class, TileClass::MotionVideo);
            }
        }

        assert!(classifier.has_active_video());

        // Frame 5: motion stops completely (buffer unchanged).
        let view = FrameView::new(&buf, width, height, PixelFormat::Bgra8).unwrap();
        assert_eq!(grid.diff_frame(view).unwrap(), 0);
        let settled = classifier.classify_frame(view, &grid, &[]);
        assert_eq!(settled.len(), 1);
        assert_eq!(settled[0].coord, TileCoord::new(1, 0));
        assert_eq!(settled[0].class, TileClass::SettleRefine);
        assert!(!classifier.has_active_video());

        // Frame 6: still stationary -> nothing emitted!
        assert_eq!(grid.diff_frame(view).unwrap(), 0);
        let idle = classifier.classify_frame(view, &grid, &[]);
        assert!(idle.is_empty());
    }

    #[test]
    fn settle_delay_frames_debounces_brief_pauses_and_refines_after_delay() {
        let width = 64u32;
        let height = 64u32;
        let mut grid = TileGrid::new(width, height, 64).unwrap();
        let cfg = ClassifierConfig {
            settle_delay_frames: 8,
            ..ClassifierConfig::default()
        };
        let mut classifier = TileClassifier::new(grid.cols(), grid.rows(), cfg);
        let mut buf = vec![0u8; (width * height * 4) as usize];

        let fill_video = |buf: &mut [u8], frame_idx: u32| {
            for py in 0..height {
                for px in 0..width {
                    let off = ((py * width + px) * 4) as usize;
                    let red =
                        ((px.wrapping_mul(5) + py.wrapping_mul(3) + frame_idx * 17) & 0xFF) as u8;
                    let green =
                        ((px.wrapping_mul(3) + py.wrapping_mul(7) + frame_idx * 29) & 0xFF) as u8;
                    let blue = ((px.wrapping_mul(11) ^ py.wrapping_mul(5))
                        .wrapping_add(frame_idx * 13)
                        & 0xFF) as u8;
                    buf[off..off + 4].copy_from_slice(&[blue, green, red, 255]);
                }
            }
        };

        // 4 moving frames -> enters MotionVideo.
        for f in 0..4u32 {
            fill_video(&mut buf, f);
            let view = FrameView::new(&buf, width, height, PixelFormat::Bgra8).unwrap();
            grid.diff_frame(view).unwrap();
            let res = classifier.classify_frame(view, &grid, &[]);
            if f >= 2 {
                assert_eq!(res[0].class, TileClass::MotionVideo);
            }
        }
        assert!(classifier.has_active_video());

        // Brief 2-frame pause (like 24/30 fps video on 60 Hz display) must NOT settle prematurely.
        let view = FrameView::new(&buf, width, height, PixelFormat::Bgra8).unwrap();
        for _ in 0..2 {
            assert_eq!(grid.diff_frame(view).unwrap(), 0);
            assert!(classifier.classify_frame(view, &grid, &[]).is_empty());
            assert!(classifier.has_active_video());
        }

        // Motion resumes -> stays MotionVideo immediately, resetting still_streak.
        fill_video(&mut buf, 10);
        let view_move = FrameView::new(&buf, width, height, PixelFormat::Bgra8).unwrap();
        assert_eq!(grid.diff_frame(view_move).unwrap(), 1);
        let resumed = classifier.classify_frame(view_move, &grid, &[]);
        assert_eq!(resumed[0].class, TileClass::MotionVideo);

        // Now pause for full settle_delay_frames = 8: frames 1..=7 stay silent, frame 8 settles!
        for step in 1..=7 {
            assert_eq!(grid.diff_frame(view_move).unwrap(), 0);
            let pending = classifier.classify_frame(view_move, &grid, &[]);
            assert!(
                pending.is_empty(),
                "must not settle before settle_delay_frames (step {step})"
            );
            assert!(classifier.has_active_video());
        }
        assert_eq!(grid.diff_frame(view_move).unwrap(), 0);
        let settled = classifier.classify_frame(view_move, &grid, &[]);
        assert_eq!(settled.len(), 1);
        assert_eq!(settled[0].class, TileClass::SettleRefine);
        assert!(!classifier.has_active_video());

        // Subsequent stationary frame is completely idle.
        assert_eq!(grid.diff_frame(view_move).unwrap(), 0);
        assert!(classifier.classify_frame(view_move, &grid, &[]).is_empty());
    }

    #[test]
    fn mark_all_as_video_for_settle_refines_every_tile_after_delay() {
        let width = 128u32;
        let height = 128u32;
        let mut grid = TileGrid::new(width, height, 64).unwrap();
        let cfg = ClassifierConfig {
            settle_delay_frames: 3,
            ..ClassifierConfig::default()
        };
        let mut classifier = TileClassifier::new(grid.cols(), grid.rows(), cfg);
        let buf = vec![42u8; (width * height * 4) as usize];
        let view = FrameView::new(&buf, width, height, PixelFormat::Bgra8).unwrap();
        let _ = grid.diff_frame(view).unwrap();

        classifier.mark_all_as_video_for_settle();
        assert!(classifier.has_active_video());

        // 2 stationary frames -> silent countdown.
        for _ in 0..2 {
            assert_eq!(grid.diff_frame(view).unwrap(), 0);
            assert!(classifier.classify_frame(view, &grid, &[]).is_empty());
        }
        // 3rd stationary frame -> all 4 tiles emit SettleRefine.
        assert_eq!(grid.diff_frame(view).unwrap(), 0);
        let settled = classifier.classify_frame(view, &grid, &[]);
        assert_eq!(settled.len(), 4);
        assert!(settled.iter().all(|t| t.class == TileClass::SettleRefine));
        assert!(!classifier.has_active_video());
    }

    #[test]
    fn budgeted_settle_defers_during_motion_and_converges_progressively() {
        let width = 512u32;
        let height = 256u32;
        let mut grid = TileGrid::new(width, height, 64).unwrap(); // 8x4 = 32 tiles
        let cfg = ClassifierConfig {
            settle_delay_frames: 2,
            max_settle_tiles_per_frame: 6,
            defer_settle_during_motion: true,
            ..ClassifierConfig::default()
        };
        let mut classifier = TileClassifier::new(grid.cols(), grid.rows(), cfg);
        let mut buf = vec![32u8; (width * height * 4) as usize];
        let view = FrameView::new(&buf, width, height, PixelFormat::Bgra8).unwrap();
        let _ = grid.diff_frame(view).unwrap();
        classifier.mark_all_as_video_for_settle();
        assert!(classifier.has_active_video());

        // Active motion in tile (0,0) across 5 frames: background settle MUST stay deferred!
        for step in 1u8..=5 {
            buf[0] = step.wrapping_mul(37);
            let mv = FrameView::new(&buf, width, height, PixelFormat::Bgra8).unwrap();
            assert_eq!(grid.diff_frame(mv).unwrap(), 1);
            let classified = classifier.classify_frame(mv, &grid, &[]);
            assert!(
                classified.iter().all(|t| t.class != TileClass::SettleRefine),
                "step {step}: SettleRefine must be deferred while motion is active"
            );
            assert!(classifier.has_active_video());
        }

        // Motion stops: frame 1 waits for settle_delay_frames=2 (0 tiles emitted).
        let still = FrameView::new(&buf, width, height, PixelFormat::Bgra8).unwrap();
        assert_eq!(grid.diff_frame(still).unwrap(), 0);
        assert!(classifier.classify_frame(still, &grid, &[]).is_empty());
        assert!(classifier.has_active_video());

        // Remaining 31 background tiles refine progressively at <= 6 tiles per frame (6 frames).
        let mut settled_total = 0usize;
        let mut rounds = 0usize;
        while classifier.has_active_video() {
            assert_eq!(grid.diff_frame(still).unwrap(), 0);
            let batch = classifier.classify_frame(still, &grid, &[]);
            assert!(!batch.is_empty());
            assert!(
                batch.len() <= 6,
                "progressive settle emitted {} tiles, exceeding budget 6",
                batch.len()
            );
            assert!(batch.iter().all(|t| t.class == TileClass::SettleRefine));
            settled_total += batch.len();
            rounds += 1;
            assert!(rounds <= 10, "progressive settle failed to converge");
        }
        assert_eq!(settled_total, 31);
        assert_eq!(rounds, 6);

        // Fully converged -> subsequent stationary frame is 100% idle.
        assert_eq!(grid.diff_frame(still).unwrap(), 0);
        assert!(classifier.classify_frame(still, &grid, &[]).is_empty());
    }

    #[test]
    fn sparse_typing_allows_concurrent_settle_while_heavy_motion_still_defers() {
        let width = 512u32;
        let height = 256u32;
        let mut grid = TileGrid::new(width, height, 64).unwrap(); // 8x4 = 32 tiles
        let cfg = ClassifierConfig {
            settle_delay_frames: 2,
            max_settle_tiles_per_frame: 8,
            defer_settle_during_motion: true,
            max_concurrent_settle_dirty_tiles: 2,
            ..ClassifierConfig::default()
        };
        let mut classifier = TileClassifier::new(grid.cols(), grid.rows(), cfg);
        let mut buf = vec![32u8; (width * height * 4) as usize];
        let view = FrameView::new(&buf, width, height, PixelFormat::Bgra8).unwrap();
        let _ = grid.diff_frame(view).unwrap();
        classifier.mark_all_as_video_for_settle();

        // Heavy motion (3 dirty tiles > 2) must still defer SettleRefine.
        for step in 1u8..=4 {
            for tile_x in 0..3usize {
                buf[tile_x * 64 * 4] = step.wrapping_mul(19);
            }
            let mv = FrameView::new(&buf, width, height, PixelFormat::Bgra8).unwrap();
            assert_eq!(grid.diff_frame(mv).unwrap(), 3);
            let classified = classifier.classify_frame(mv, &grid, &[]);
            assert!(
                classified.iter().all(|t| t.class != TileClass::SettleRefine),
                "heavy motion (> max_concurrent_settle_dirty_tiles) must defer settle"
            );
        }

        // Scroll BlitOp must also defer SettleRefine even with 0 dirty tiles.
        let blit = [BlitOp::new(0, 64, 0, 0, 512, 128)];
        let still_view = FrameView::new(&buf, width, height, PixelFormat::Bgra8).unwrap();
        assert_eq!(grid.diff_frame(still_view).unwrap(), 0);
        let scroll_cls = classifier.classify_frame(still_view, &grid, &blit);
        assert!(scroll_cls.iter().all(|t| t.class != TileClass::SettleRefine));
        assert!(classifier.has_active_video());

        // Continuous sparse typing (1 dirty tile <= 2 every frame, zero idle frames!) must NOT
        // starve SettleRefine on the remaining 29 stationary lossy tiles.
        let mut settle_emitted = 0usize;
        for step in 1u8..=10 {
            buf[0] = step.wrapping_mul(41).wrapping_add(7);
            let mv = FrameView::new(&buf, width, height, PixelFormat::Bgra8).unwrap();
            assert_eq!(grid.diff_frame(mv).unwrap(), 1);
            let classified = classifier.classify_frame(mv, &grid, &[]);
            settle_emitted += classified
                .iter()
                .filter(|t| t.class == TileClass::SettleRefine)
                .count();
        }
        assert!(
            settle_emitted >= 29,
            "continuous sparse typing must allow all stationary lossy tiles to settle, got {settle_emitted}"
        );
        assert!(!classifier.has_active_video());
    }
}
