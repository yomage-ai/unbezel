//! The OS owns the arrangement within a computer. Scale the union by the
//! primary's pixel density so that all contacts and gaps map to pointer space.
use unbezel_proto::{DisplaySpec, MonitorRect};

#[derive(Debug, Clone, PartialEq)]
pub struct DesktopGeometry {
    pub display: DisplaySpec,
    pub monitors: Vec<MonitorRect>,
}

impl DesktopGeometry {
    pub fn single(display: DisplaySpec) -> Self {
        Self {
            display,
            monitors: Vec::new(),
        }
    }

    /// A macOS drawer docks to the main panel in global points. Windows
    /// resolves its work area separately, using the virtual desktop.
    pub fn drawer_display(display: DisplaySpec, monitors: &[MonitorRect]) -> DisplaySpec {
        if cfg!(target_os = "macos")
            && let Some(m) = monitors.first()
        {
            return DisplaySpec {
                pixel_width: m.width,
                pixel_height: m.height,
                ..display
            };
        }
        display
    }

    /// Native rectangles are relative to the primary screen and may be negative.
    #[cfg(any(target_os = "macos", windows, test))]
    pub(crate) fn from_native(
        primary: DisplaySpec,
        mut rects: Vec<(i32, i32, u32, u32)>,
    ) -> Option<Self> {
        rects.sort_unstable_by_key(|&(x, y, ..)| ((x, y) != (0, 0), x, y));
        rects.dedup();
        let &(0, 0, w, h) = rects.first()? else {
            return None;
        };
        if w == 0 || h == 0 || rects.len() > MonitorRect::LIMIT {
            return None;
        }
        let left = rects.iter().map(|r| r.0).min()?;
        let top = rects.iter().map(|r| r.1).min()?;
        let monitors: Vec<_> = rects
            .into_iter()
            .map(|(x, y, width, height)| MonitorRect {
                x: x.abs_diff(left),
                y: y.abs_diff(top),
                width,
                height,
            })
            .collect();
        let width = monitors.iter().map(|m| m.x.saturating_add(m.width)).max()?;
        let height = monitors
            .iter()
            .map(|m| m.y.saturating_add(m.height))
            .max()?;
        let display = DisplaySpec {
            pixel_width: width,
            pixel_height: height,
            physical_width_mm: primary.physical_width_mm * (width as f32 / w as f32),
            physical_height_mm: primary.physical_height_mm * (height as f32 / h as f32),
            ..primary
        };
        if monitors.len() == 1 {
            return Some(Self::single(display));
        }
        MonitorRect::valid_layout(&monitors, display).then_some(Self { display, monitors })
    }
}

/// Sample outside the event tap, including when only the arrangement changes.
pub fn query_desktop() -> DesktopGeometry {
    let display = crate::query_primary_display();
    #[cfg(target_os = "macos")]
    if let Some(desktop) = crate::mac::desktop_geometry(display) {
        return desktop;
    }
    #[cfg(windows)]
    if let Some(desktop) = crate::win::desktop_geometry(display) {
        return desktop;
    }
    DesktopGeometry::single(display)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_negative_origins_deduplicate_mirrors_and_preserve_primary() {
        let spec = DisplaySpec::from_diagonal_inches(1920, 1080, 24., 1.);
        let primary = (0, 0, 1920, 1080);
        let portrait = (-1080, -420, 1080, 1920);
        let d = DesktopGeometry::from_native(spec, vec![portrait, primary, primary]).unwrap();
        assert_eq!(
            (d.display.pixel_width, d.display.pixel_height),
            (3000, 1920)
        );
        assert_eq!((d.monitors[0].x, d.monitors[0].y), (1080, 420));
        assert_eq!(d.monitors.len(), 2);
        assert!(DesktopGeometry::from_native(spec, vec![portrait]).is_none());
        assert_eq!(
            DesktopGeometry::from_native(spec, vec![primary, primary]),
            Some(DesktopGeometry::single(spec))
        );
    }
}
