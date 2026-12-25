//! Monitor rectangles are in the same units as pointer events, relative to the
//! top left of the virtual desktop. The primary monitor comes first. An empty
//! list means a single rectangular desktop (also the legacy wire behavior).
use crate::DisplaySpec;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct MonitorRect {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

impl MonitorRect {
    pub const LIMIT: usize = 32;

    pub fn contains(self, x: f32, y: f32) -> bool {
        x >= self.x as f32
            && x < self.x as f32 + self.width as f32
            && y >= self.y as f32
            && y < self.y as f32 + self.height as f32
    }

    /// A partial, overlapping or out-of-date list cannot safely guide input.
    pub fn valid_layout(monitors: &[Self], display: DisplaySpec) -> bool {
        if monitors.is_empty() {
            return true;
        }
        if !(2..=Self::LIMIT).contains(&monitors.len()) || !display.is_valid() {
            return false;
        }
        let (mut left, mut top, mut right, mut bottom) = (u32::MAX, u32::MAX, 0, 0);
        for (index, m) in monitors.iter().enumerate() {
            let (Some(x1), Some(y1)) = (m.x.checked_add(m.width), m.y.checked_add(m.height)) else {
                return false;
            };
            if m.width == 0
                || m.height == 0
                || monitors[..index]
                    .iter()
                    .any(|n| m.x < n.x + n.width && n.x < x1 && m.y < n.y + n.height && n.y < y1)
            {
                return false;
            }
            left = left.min(m.x);
            top = top.min(m.y);
            right = right.max(x1);
            bottom = bottom.max(y1);
        }
        (left, top, right, bottom) == (0, 0, display.pixel_width, display.pixel_height)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validated_rectangles_can_have_holes_but_not_overlap_or_overflow() {
        let d = DisplaySpec::from_diagonal_inches(3000, 1600, 30., 1.);
        let a = MonitorRect {
            x: 1000,
            y: 0,
            width: 2000,
            height: 1200,
        };
        let b = MonitorRect {
            x: 0,
            y: 0,
            width: 1000,
            height: 1600,
        };
        assert!(MonitorRect::valid_layout(&[a, b], d));
        assert!(!MonitorRect::valid_layout(
            &[a, MonitorRect { width: 1001, ..b }],
            d
        ));
        assert!(!MonitorRect::valid_layout(
            &[a, MonitorRect { height: 1599, ..b }],
            d
        ));
        assert!(!MonitorRect::valid_layout(
            &[b, MonitorRect { x: u32::MAX, ..a }],
            d
        ));
        assert!(!a.contains(1000., 1200.));
    }
}
