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
    /// Emit automatic 1-frame `SettleRefine` lossless 4:4:4 tiles once `MotionVideo` tiles stop moving.
    pub enable_settle_refinement: bool,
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
        self.active_video_count = 0;
        self.classified.clear();
    }

    /// Returns `true` if any tiles were `MotionVideo` on the previous frame and may need
    /// 1-frame settle refinement if they became stationary on the current frame.
    #[inline]
    pub const fn has_active_video(&self) -> bool {
        self.active_video_count > 0
    }

    /// Returns the classification results from the most recent `classify_frame` call.
    #[inline]
    pub fn classified_tiles(&self) -> &[ClassifiedTile] {
        &self.classified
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
        let mut next_video_count = 0usize;

        for ty in 0..grid.rows() {
            let base = (ty as usize) * cols;
            for tx in 0..grid.cols() {
                let idx = base + tx as usize;
                let is_dirty = dirty_flags[idx];

                if !is_dirty {
                    self.motion_streak[idx] = 0;
                    if self.was_video[idx] {
                        self.was_video[idx] = false;
                        if self.config.enable_settle_refinement {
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
                        }
                    }
                    continue;
                }

                let rect = grid.tile_rect(tx, ty);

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

                let streak = self.motion_streak[idx].saturating_add(1);
                self.motion_streak[idx] = streak;
                let features = extract_tile_features(frame, rect, streak);

                let is_motion_video = streak >= self.config.motion_streak_threshold
                    && features.flat_ratio < self.config.max_flat_ratio_for_video
                    && (features.unique_colors >= self.config.video_high_entropy_colors
                        || (features.unique_colors >= self.config.video_min_unique_colors
                            && features.gradient_ratio >= self.config.video_min_gradient_ratio));

                let class = if is_motion_video {
                    self.was_video[idx] = true;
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
}
