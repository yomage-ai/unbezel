//! Keeps video off the parts of the desktop that did not change.
//!
//! The viewer holds a lossless canvas. A video frame may replace only part of it, but only while
//! that canvas is complete: see `apply_video_frame_roi_transition` in the receiver. This tracks
//! the same condition on the sending side, together with everything that changed since the viewer
//! last received a frame.

use unbezel_stream_hw::CapturedFrame;
use unbezel_stream_hybrid::tile::Rect;

/// The receiver keeps at most 16 rectangles per frame, and every one is sent twice.
pub(crate) const MAX_VIDEO_REGIONS: usize = 8;
/// Keeps a moving edge from changing the region on every frame: each change makes the viewer
/// read one decoded picture back.
pub(crate) const COARSE_GRID: u32 = 128;
const MAX_DAMAGE_RECTS: usize = 64;

#[derive(Debug, Default)]
pub(crate) struct VideoRegions {
    /// A tile frame completed the viewer's canvas after the last full-screen video.
    sharp_base: bool,
    /// Captured changes that no transmitted frame contains yet. `None` if the OS did not say.
    damage: Option<Vec<Rect>>,
    /// Shown as video since the last tile frame.
    shown: Vec<Rect>,
    /// What the next video frame covers. Empty means the whole screen.
    planned: Vec<Rect>,
}

impl VideoRegions {
    pub(crate) fn new() -> Self {
        Self {
            damage: Some(Vec::new()),
            ..Self::default()
        }
    }

    /// Adds the changes of a captured frame, whether or not it will be sent.
    pub(crate) fn note_capture(&mut self, frame: &CapturedFrame) {
        if frame.is_idle {
            return;
        }
        if frame.dirty_rects.is_empty() && frame.move_rects.is_empty() {
            self.damage = None;
        }
        let Some(damage) = self.damage.as_mut() else {
            return;
        };
        let moved = frame
            .move_rects
            .iter()
            .map(|m| (m.dst_x, m.dst_y, m.width, m.height));
        let dirty = frame
            .dirty_rects
            .iter()
            .map(|r| (r.x, r.y, r.width, r.height));
        for (x, y, w, h) in dirty.chain(moved) {
            let rect = Rect::new(x, y, w, h);
            if !rect.is_empty() && !damage.iter().any(|d| d.contains_rect(rect)) {
                damage.push(rect);
            }
        }
        merge_closest(damage, MAX_DAMAGE_RECTS);
    }

    /// The changes since the last transmitted frame are unknown.
    pub(crate) fn note_unknown(&mut self) {
        self.damage = None;
    }

    /// Replaces the OS report with a comparison against the last transmitted frame.
    pub(crate) fn set_exact(&mut self, changed: impl Iterator<Item = Rect>) {
        let mut damage = self.damage.take().unwrap_or_default();
        damage.clear();
        damage.extend(changed);
        self.damage = Some(damage);
    }

    /// Picks what the next video frame covers, in whole cells of `grid` pixels. Returns an
    /// empty slice for the whole screen.
    pub(crate) fn plan(&mut self, width: u32, height: u32, grid: u32) -> &[Rect] {
        self.planned.clear();
        let Some(damage) = self.damage.as_ref().filter(|_| self.sharp_base) else {
            return &self.planned;
        };
        self.planned.extend_from_slice(&self.shown);
        for rect in damage {
            let x = rect.x / grid * grid;
            let y = rect.y / grid * grid;
            let right = rect.right().next_multiple_of(grid).min(width);
            let bottom = rect.bottom().next_multiple_of(grid).min(height);
            if x < right && y < bottom {
                let snapped = Rect::new(x, y, right - x, bottom - y);
                if !self.planned.iter().any(|p| p.contains_rect(snapped)) {
                    self.planned.push(snapped);
                }
            }
        }
        merge_closest(&mut self.planned, MAX_VIDEO_REGIONS);
        // The viewer shows a full-screen picture without reading it back.
        if self
            .planned
            .iter()
            .any(|r| r.width >= width && r.height >= height)
        {
            self.planned.clear();
        }
        &self.planned
    }

    /// The planned video frame is on the wire. Returns what it covers, empty for everything.
    pub(crate) fn video_sent(&mut self) -> &[Rect] {
        self.sharp_base = !self.planned.is_empty();
        std::mem::swap(&mut self.shown, &mut self.planned);
        self.planned.clear();
        self.clear_damage();
        &self.shown
    }

    /// A tile frame is on the wire: the viewer's canvas is complete again.
    pub(crate) fn tiles_sent(&mut self) {
        self.sharp_base = true;
        self.shown.clear();
        self.planned.clear();
        self.clear_damage();
    }

    /// The viewer's canvas can no longer be relied on.
    pub(crate) fn reset(&mut self) {
        self.sharp_base = false;
        self.shown.clear();
        self.planned.clear();
    }

    fn clear_damage(&mut self) {
        self.damage.get_or_insert_default().clear();
    }
}

/// Joins overlapping rectangles, then the pairs that add the fewest pixels, until `max` remain.
fn merge_closest(rects: &mut Vec<Rect>, max: usize) {
    loop {
        let mut best: Option<(u64, usize, usize)> = None;
        for a in 0..rects.len() {
            for b in a + 1..rects.len() {
                let joined = rects[a].union(rects[b]).area();
                let extra = joined.saturating_sub(rects[a].area() + rects[b].area());
                if best.is_none_or(|(least, ..)| extra < least) {
                    best = Some((extra, a, b));
                }
            }
        }
        match best {
            Some((extra, a, b)) if extra == 0 || rects.len() > max => {
                rects[a] = rects[a].union(rects[b]);
                rects.swap_remove(b);
            }
            _ => return,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn regions(changed: &[Rect]) -> VideoRegions {
        let mut r = VideoRegions::new();
        r.tiles_sent();
        r.set_exact(changed.iter().copied());
        r
    }

    #[test]
    fn video_stays_inside_the_changed_area() {
        let mut r = regions(&[Rect::new(300, 200, 500, 400)]);
        assert_eq!(
            r.plan(1920, 1080, COARSE_GRID),
            [Rect::new(256, 128, 640, 512)]
        );
        assert_eq!(r.video_sent(), [Rect::new(256, 128, 640, 512)]);
        // A smaller change must not shrink the region: that costs the viewer a read-back.
        r.set_exact([Rect::new(400, 300, 10, 10)].into_iter());
        assert_eq!(
            r.plan(1920, 1080, COARSE_GRID),
            [Rect::new(256, 128, 640, 512)]
        );
        // The bottom edge is not a multiple of the grid.
        let mut r = regions(&[Rect::new(0, 1070, 10, 10)]);
        assert_eq!(
            r.plan(1920, 1080, COARSE_GRID),
            [Rect::new(0, 1024, 128, 56)]
        );
    }

    #[test]
    fn whole_screen_unless_the_viewer_has_a_complete_canvas() {
        let small = Rect::new(0, 0, 64, 64);
        let mut r = VideoRegions::new();
        r.set_exact([small].into_iter());
        assert!(r.plan(1920, 1080, COARSE_GRID).is_empty());
        assert!(r.video_sent().is_empty());
        r.tiles_sent();
        r.set_exact([small].into_iter());
        assert_eq!(r.plan(1920, 1080, COARSE_GRID).len(), 1);
        r.note_unknown();
        assert!(r.plan(1920, 1080, COARSE_GRID).is_empty());
        r.set_exact([small].into_iter());
        r.reset();
        assert!(r.plan(1920, 1080, COARSE_GRID).is_empty());
    }

    #[test]
    fn unsent_changes_stay_in_the_next_region() {
        let mut r = regions(&[Rect::new(0, 0, 64, 64)]);
        r.plan(1920, 1080, COARSE_GRID);
        // That frame was deferred, and another capture arrived.
        r.damage
            .as_mut()
            .unwrap()
            .push(Rect::new(1000, 600, 64, 64));
        let planned = r.plan(1920, 1080, COARSE_GRID).to_vec();
        for rect in [Rect::new(0, 0, 64, 64), Rect::new(1000, 600, 64, 64)] {
            assert!(planned.iter().any(|p| p.contains_rect(rect)), "{planned:?}");
        }
    }

    #[test]
    fn merging_covers_every_change() {
        let all: Vec<_> = (0..40)
            .map(|i| Rect::new(i * 131 % 1800, i * 271 % 1000, 30, 30))
            .collect();
        let mut r = regions(&all);
        let planned = r.plan(1920, 1080, COARSE_GRID).to_vec();
        assert!(planned.len() <= MAX_VIDEO_REGIONS);
        for rect in all {
            assert!(
                planned.is_empty() || planned.iter().any(|p| p.contains_rect(rect)),
                "{rect:?} missing from {planned:?}"
            );
        }
    }
}
