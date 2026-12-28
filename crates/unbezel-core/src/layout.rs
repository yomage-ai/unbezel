use std::collections::BTreeMap;

use unbezel_proto::{DeviceId, DeviceInfo, DisplaySpec, Edge};

use crate::error::CoreError;

/// Maximum millimeter gap tolerated between two adjacent screen seams.
pub const SEAM_EPSILON_MM: f32 = 2.0;

/// Maximum pixel gap tolerated between two adjacent monitors inside a single multi-monitor OS desktop.
const MONITOR_SEAM_EPSILON_PX: f32 = 4.0;

/// Selects the best zero-based monitor index on a multi-monitor remote peer when sliding into it
/// moving along `travel_edge` (e.g. moving `Edge::Left` enters the peer's `Edge::Right` boundary)
/// at normalized perpendicular position `cursor_frac` (`0.0..=1.0`).
///
/// Returns `0` for single-monitor peers (`monitors.len() < 2`).
pub fn select_entry_monitor_index(
    monitors: &[unbezel_proto::MonitorRect],
    travel_edge: Edge,
    cursor_frac: f32,
) -> u32 {
    if monitors.len() < 2 {
        return 0;
    }
    let frac = if cursor_frac.is_finite() {
        cursor_frac.clamp(0.0, 1.0)
    } else {
        0.5
    };
    let union_left = monitors.iter().map(|m| m.x).min().unwrap_or(0) as f32;
    let union_top = monitors.iter().map(|m| m.y).min().unwrap_or(0) as f32;
    let union_right = monitors
        .iter()
        .map(|m| m.x.saturating_add(m.width))
        .max()
        .unwrap_or(1) as f32;
    let union_bottom = monitors
        .iter()
        .map(|m| m.y.saturating_add(m.height))
        .max()
        .unwrap_or(1) as f32;
    let union_w = (union_right - union_left).max(1.0);
    let union_h = (union_bottom - union_top).max(1.0);

    // Moving along `travel_edge` enters the peer across `travel_edge.opposite()`.
    let entry_side = travel_edge.opposite();
    let target_perp = if travel_edge.is_horizontal_crossing() {
        union_top + frac * union_h
    } else {
        union_left + frac * union_w
    };

    let mut best: Option<(f32, f32, usize)> = None;
    for (idx, m) in monitors.iter().enumerate() {
        if m.width == 0 || m.height == 0 {
            continue;
        }
        let mx0 = m.x as f32;
        let my0 = m.y as f32;
        let mx1 = m.x.saturating_add(m.width) as f32;
        let my1 = m.y.saturating_add(m.height) as f32;

        // Distance from this monitor's outer face to the union boundary on `entry_side`.
        let edge_dist = match entry_side {
            Edge::Left => (mx0 - union_left).abs(),
            Edge::Right => (union_right - mx1).abs(),
            Edge::Top => (my0 - union_top).abs(),
            Edge::Bottom => (union_bottom - my1).abs(),
        };
        // Distance along the perpendicular axis to `target_perp` (0 when inside span).
        let (p0, p1) = if travel_edge.is_horizontal_crossing() {
            (my0, my1)
        } else {
            (mx0, mx1)
        };
        let perp_dist = if target_perp < p0 {
            p0 - target_perp
        } else if target_perp > p1 {
            target_perp - p1
        } else {
            0.0
        };

        let better = best.is_none_or(|(b_edge, b_perp, _)| {
            edge_dist < b_edge - MONITOR_SEAM_EPSILON_PX
                || ((edge_dist - b_edge).abs() <= MONITOR_SEAM_EPSILON_PX && perp_dist < b_perp)
        });
        if better {
            best = Some((edge_dist, perp_dist, idx));
        }
    }

    best.map_or(0, |(_, _, idx)| idx as u32)
}

/// Finds an adjacent monitor inside the same peer's OS multi-monitor layout (`monitors`) when
/// pushing `push_edge` of `monitors[current_idx]` at normalized perpendicular coordinate
/// `cursor_frac` (`0.0..=1.0`).
///
/// Returns `Some((next_monitor_idx, mapped_entry_frac))` where `mapped_entry_frac` (`0.0..=1.0`)
/// preserves physical alignment across different resolutions or vertical/horizontal offsets
/// configured in Windows/macOS display settings. Returns `None` when `push_edge` is an outer
/// boundary of the peer's desktop.
pub fn find_adjacent_monitor(
    monitors: &[unbezel_proto::MonitorRect],
    current_idx: usize,
    push_edge: Edge,
    cursor_frac: f32,
) -> Option<(usize, f32)> {
    let cur = monitors.get(current_idx)?;
    if cur.width == 0 || cur.height == 0 || monitors.len() < 2 {
        return None;
    }
    let frac = if cursor_frac.is_finite() {
        cursor_frac.clamp(0.0, 1.0)
    } else {
        0.5
    };
    let cx0 = cur.x as f32;
    let cy0 = cur.y as f32;
    let cx1 = cur.x.saturating_add(cur.width) as f32;
    let cy1 = cur.y.saturating_add(cur.height) as f32;
    let cursor_perp = if push_edge.is_horizontal_crossing() {
        cy0 + frac * (cy1 - cy0)
    } else {
        cx0 + frac * (cx1 - cx0)
    };

    let mut best: Option<(f32, f32, usize, f32)> = None;
    for (idx, cand) in monitors.iter().enumerate() {
        if idx == current_idx || cand.width == 0 || cand.height == 0 {
            continue;
        }
        let mx0 = cand.x as f32;
        let my0 = cand.y as f32;
        let mx1 = cand.x.saturating_add(cand.width) as f32;
        let my1 = cand.y.saturating_add(cand.height) as f32;

        let seam_gap = match push_edge {
            Edge::Right => (mx0 - cx1).abs(),
            Edge::Left => (cx0 - mx1).abs(),
            Edge::Bottom => (my0 - cy1).abs(),
            Edge::Top => (cy0 - my1).abs(),
        };
        if seam_gap > MONITOR_SEAM_EPSILON_PX {
            continue;
        }

        let (p0, p1) = if push_edge.is_horizontal_crossing() {
            (my0, my1)
        } else {
            (mx0, mx1)
        };
        let (cp0, cp1) = if push_edge.is_horizontal_crossing() {
            (cy0, cy1)
        } else {
            (cx0, cx1)
        };
        // Require the two monitors to genuinely share a seam span on the perpendicular axis.
        if cp1.min(p1) - cp0.max(p0) < -MONITOR_SEAM_EPSILON_PX {
            continue;
        }
        // Require cursor_perp to fall on (or within a tiny corner margin of) the neighbor's span.
        if cursor_perp < p0 - MONITOR_SEAM_EPSILON_PX || cursor_perp > p1 + MONITOR_SEAM_EPSILON_PX {
            continue;
        }
        let perp_dist = if cursor_perp < p0 {
            p0 - cursor_perp
        } else if cursor_perp > p1 {
            cursor_perp - p1
        } else {
            0.0
        };
        let span = (p1 - p0).max(1.0);
        let mapped_frac = ((cursor_perp - p0) / span).clamp(0.0, 1.0);

        let better = best.is_none_or(|(b_perp, b_gap, _, _)| {
            perp_dist < b_perp - f32::EPSILON
                || ((perp_dist - b_perp).abs() <= f32::EPSILON && seam_gap < b_gap)
        });
        if better {
            best = Some((perp_dist, seam_gap, idx, mapped_frac));
        }
    }

    best.map(|(_, _, idx, mapped_frac)| (idx, mapped_frac))
}

/// Converts a pushed `(edge, cursor_frac)` on `monitors[display_index]` (or the full `display`
/// when `monitors` is empty) into virtual-desktop pixel coordinates inside that peer.
pub fn monitor_edge_to_desktop_px(
    monitors: &[unbezel_proto::MonitorRect],
    display: DisplaySpec,
    display_index: usize,
    edge: Edge,
    cursor_frac: f32,
) -> (f32, f32) {
    let frac = if cursor_frac.is_finite() {
        cursor_frac.clamp(0.0, 1.0)
    } else {
        0.5
    };
    let (mx, my, mw, mh) = monitors.get(display_index).map_or_else(
        || (0.0, 0.0, display.pixel_width as f32, display.pixel_height as f32),
        |m| (m.x as f32, m.y as f32, m.width as f32, m.height as f32),
    );
    let max_x = (mx + mw - 1.0).max(mx);
    let max_y = (my + mh - 1.0).max(my);
    match edge {
        Edge::Left => (mx, (my + frac * (mh - 1.0).max(0.0)).clamp(my, max_y)),
        Edge::Right => (max_x, (my + frac * (mh - 1.0).max(0.0)).clamp(my, max_y)),
        Edge::Top => ((mx + frac * (mw - 1.0).max(0.0)).clamp(mx, max_x), my),
        Edge::Bottom => ((mx + frac * (mw - 1.0).max(0.0)).clamp(mx, max_x), max_y),
    }
}

/// Returns whether two physical millimeter screen boxes share a crossable seam according to
/// [`SpaceLayout::find_crossing`] (`seam_gap <= SEAM_EPSILON_MM` and perpendicular span overlap
/// within `SEAM_EPSILON_MM`, including near-corner crossings).
pub fn screens_can_cross(
    a_origin_mm: (f32, f32),
    a_size_mm: (f32, f32),
    b_origin_mm: (f32, f32),
    b_size_mm: (f32, f32),
) -> bool {
    let (ax0, ay0) = a_origin_mm;
    let (ax1, ay1) = (ax0 + a_size_mm.0, ay0 + a_size_mm.1);
    let (bx0, by0) = b_origin_mm;
    let (bx1, by1) = (bx0 + b_size_mm.0, by0 + b_size_mm.1);

    let horiz_touch =
        (bx0 - ax1).abs() <= SEAM_EPSILON_MM || (ax0 - bx1).abs() <= SEAM_EPSILON_MM;
    let vert_span_ok = ay1.min(by1) - ay0.max(by0) >= -SEAM_EPSILON_MM;
    if horiz_touch && vert_span_ok {
        return true;
    }

    let vert_touch =
        (by0 - ay1).abs() <= SEAM_EPSILON_MM || (ay0 - by1).abs() <= SEAM_EPSILON_MM;
    let horiz_span_ok = ax1.min(bx1) - ax0.max(bx0) >= -SEAM_EPSILON_MM;
    vert_touch && horiz_span_ok
}

/// Entry inset in pixels so crossing into a neighbor does not immediately bounce back.
pub const ENTRY_INSET_PX: f32 = 10.0;

/// Alignment along the shared edge when placing one device relative to another.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Alignment {
    /// Align top edges (for Left/Right placement) or left edges (for Top/Bottom placement).
    Start,
    /// Center along the shared edge.
    Center,
    /// Align bottom edges (e.g. sitting on the same desk) or right edges.
    End,
    /// Explicit offset in millimeters from the anchor's top/left origin.
    OffsetMm(f32),
}

/// Recommended default edge alignment: bottom-aligned on desk for Left/Right, centered for Top/Bottom.
pub const fn default_alignment_for_edge(edge: Edge) -> Alignment {
    match edge {
        Edge::Left | Edge::Right => Alignment::End,
        Edge::Top | Edge::Bottom => Alignment::Center,
    }
}

/// Device positioned in the unified 2D millimeter Desk Space coordinate system.
#[derive(Debug, Clone, PartialEq)]
pub struct PlacedDevice {
    pub info: DeviceInfo,
    monitors: Vec<unbezel_proto::MonitorRect>,
    pub origin_x_mm: f32,
    pub origin_y_mm: f32,
}

impl PlacedDevice {
    pub fn new(info: DeviceInfo, origin_x_mm: f32, origin_y_mm: f32) -> Self {
        Self {
            info,
            monitors: Vec::new(),
            origin_x_mm,
            origin_y_mm,
        }
    }

    pub fn monitors(&self) -> &[unbezel_proto::MonitorRect] {
        &self.monitors
    }

    pub(crate) fn primary_center(&self) -> (f32, f32) {
        self.monitors.first().map_or_else(
            || (self.info.display.pixel_width as f32 * 0.5, self.info.display.pixel_height as f32 * 0.5),
            |m| (m.x as f32 + m.width as f32 * 0.5, m.y as f32 + m.height as f32 * 0.5),
        )
    }

    pub fn contains_pixel(&self, x: f32, y: f32) -> bool {
        self.monitors.is_empty() || self.monitors.iter().any(|m| m.contains(x, y))
    }

    /// The OS clips motion into empty corners. Keep our relative cursor on
    /// the current panel until it reaches an actual adjacent panel.
    pub(crate) fn clip_motion(&self, from: (f32, f32), to: (f32, f32)) -> (f32, f32) {
        if self.contains_pixel(to.0, to.1) {
            return to;
        }
        let Some(m) = self.monitors.iter().find(|m| m.contains(from.0, from.1)) else {
            return self.primary_center();
        };
        (
            to.0.clamp(m.x as f32, (m.x + m.width - 1) as f32),
            to.1.clamp(m.y as f32, (m.y + m.height - 1) as f32),
        )
    }

    pub fn left_mm(&self) -> f32 {
        self.origin_x_mm
    }

    pub fn right_mm(&self) -> f32 {
        self.origin_x_mm + self.info.display.physical_width_mm
    }

    pub fn top_mm(&self) -> f32 {
        self.origin_y_mm
    }

    pub fn bottom_mm(&self) -> f32 {
        self.origin_y_mm + self.info.display.physical_height_mm
    }

    /// Converts local pixel coordinates on this display into global Desk Space millimeters.
    pub fn pixel_to_global_mm(&self, x_px: f32, y_px: f32) -> (f32, f32) {
        let max_x = (self.info.display.pixel_width.saturating_sub(1)) as f32;
        let max_y = (self.info.display.pixel_height.saturating_sub(1)) as f32;
        let clamped_x = x_px.clamp(0.0, max_x);
        let clamped_y = y_px.clamp(0.0, max_y);
        let local_x_mm = clamped_x / self.info.display.px_per_mm_x();
        let local_y_mm = clamped_y / self.info.display.px_per_mm_y();
        (self.origin_x_mm + local_x_mm, self.origin_y_mm + local_y_mm)
    }

    /// Converts global Desk Space millimeters into clamped local pixel coordinates.
    pub fn global_mm_to_pixel(&self, gx_mm: f32, gy_mm: f32) -> (f32, f32) {
        let local_x_mm = (gx_mm - self.origin_x_mm).clamp(0.0, self.info.display.physical_width_mm);
        let local_y_mm =
            (gy_mm - self.origin_y_mm).clamp(0.0, self.info.display.physical_height_mm);
        let max_x = (self.info.display.pixel_width.saturating_sub(1)) as f32;
        let max_y = (self.info.display.pixel_height.saturating_sub(1)) as f32;
        let x_px = (local_x_mm * self.info.display.px_per_mm_x()).clamp(0.0, max_x);
        let y_px = (local_y_mm * self.info.display.px_per_mm_y()).clamp(0.0, max_y);
        (x_px, y_px)
    }
}

/// Result of resolving a physical screen-edge crossing between two `Control` devices.
#[derive(Debug, Clone, PartialEq)]
pub struct CrossingMatch {
    pub target_device: DeviceId,
    pub entry_edge: Edge,
    pub entry_x_mm: f32,
    pub entry_y_mm: f32,
    pub entry_x_px: f32,
    pub entry_y_px: f32,
}

/// Physical millimeter topology of all devices on the desk.
#[derive(Debug, Clone, Default)]
pub struct SpaceLayout {
    devices: BTreeMap<DeviceId, PlacedDevice>,
    blocked: std::collections::BTreeSet<DeviceId>,
    asleep: std::collections::BTreeSet<DeviceId>,
}

impl SpaceLayout {
    pub fn new() -> Self {
        Self::default()
    }

    /// Keep conflicting geometry for rendering and manual repair, but never
    /// route input through an unresolved screen.
    pub fn set_blocked_screens(&mut self, ids: impl IntoIterator<Item = DeviceId>) {
        self.blocked = ids.into_iter().collect();
    }

    pub fn is_blocked(&self, id: &DeviceId) -> bool {
        !self.blocked.is_empty() && self.blocked.contains(id)
    }

    /// A screen that is off keeps its place but cannot be entered. Unlike a
    /// blocked one there is nothing to repair, and leaving it stays possible.
    pub fn set_screen_asleep(&mut self, id: &DeviceId, asleep: bool) {
        if !asleep {
            self.asleep.remove(id);
        } else if self.devices.contains_key(id) {
            self.asleep.insert(id.clone());
        }
    }

    pub fn is_asleep(&self, id: &DeviceId) -> bool {
        !self.asleep.is_empty() && self.asleep.contains(id)
    }

    pub fn add_device(&mut self, placed: PlacedDevice) -> Result<(), CoreError> {
        let id = placed.info.id.clone();
        if !placed.info.display.is_valid() {
            return Err(CoreError::InvalidDisplay(id));
        }
        if self.devices.contains_key(&id) {
            return Err(CoreError::DuplicateDevice(id));
        }
        self.devices.insert(id, placed);
        Ok(())
    }

    /// Places `device` flush against `anchor_id`'s `edge` using physical millimeters.
    pub fn place_relative(
        &mut self,
        device: DeviceInfo,
        anchor_id: &DeviceId,
        edge: Edge,
        alignment: Alignment,
    ) -> Result<(), CoreError> {
        if !device.display.is_valid() {
            return Err(CoreError::InvalidDisplay(device.id));
        }
        if self.devices.contains_key(&device.id) {
            return Err(CoreError::DuplicateDevice(device.id));
        }
        let anchor = self
            .devices
            .get(anchor_id)
            .ok_or_else(|| CoreError::DeviceNotFound(anchor_id.clone()))?;

        let anchor_w = anchor.info.display.physical_width_mm;
        let anchor_h = anchor.info.display.physical_height_mm;
        let dev_w = device.display.physical_width_mm;
        let dev_h = device.display.physical_height_mm;

        let (origin_x_mm, origin_y_mm) = match edge {
            Edge::Right => {
                let y = align_axis(anchor.top_mm(), anchor_h, dev_h, alignment);
                (anchor.right_mm(), y)
            }
            Edge::Left => {
                let y = align_axis(anchor.top_mm(), anchor_h, dev_h, alignment);
                (anchor.left_mm() - dev_w, y)
            }
            Edge::Bottom => {
                let x = align_axis(anchor.left_mm(), anchor_w, dev_w, alignment);
                (x, anchor.bottom_mm())
            }
            Edge::Top => {
                let x = align_axis(anchor.left_mm(), anchor_w, dev_w, alignment);
                (x, anchor.top_mm() - dev_h)
            }
        };

        self.devices.insert(
            device.id.clone(),
            PlacedDevice::new(device, origin_x_mm, origin_y_mm),
        );
        Ok(())
    }

    pub fn upsert_device(&mut self, placed: PlacedDevice) -> Result<(), CoreError> {
        let id = placed.info.id.clone();
        if !placed.info.display.is_valid() {
            return Err(CoreError::InvalidDisplay(id));
        }
        self.devices.insert(id, placed);
        Ok(())
    }

    pub fn set_device_position(
        &mut self,
        id: &DeviceId,
        origin_x_mm: f32,
        origin_y_mm: f32,
    ) -> Result<(), CoreError> {
        let dev = self
            .devices
            .get_mut(id)
            .ok_or_else(|| CoreError::DeviceNotFound(id.clone()))?;
        dev.origin_x_mm = origin_x_mm;
        dev.origin_y_mm = origin_y_mm;
        Ok(())
    }

    /// Live-updates a device's display resolution, DPI scale, and physical dimensions
    /// without removing or resetting its desk topology placement.
    pub fn update_device_display(
        &mut self,
        id: &DeviceId,
        display: DisplaySpec,
    ) -> Result<(), CoreError> {
        self.update_desktop(id, display, Vec::new())
    }

    pub fn update_desktop(
        &mut self,
        id: &DeviceId,
        display: DisplaySpec,
        monitors: Vec<unbezel_proto::MonitorRect>,
    ) -> Result<(), CoreError> {
        if !display.is_valid() || !unbezel_proto::MonitorRect::valid_layout(&monitors, display) {
            return Err(CoreError::InvalidDisplay(id.clone()));
        }
        let dev = self.devices.get_mut(id)
            .ok_or_else(|| CoreError::DeviceNotFound(id.clone()))?;
        dev.info.display = display;
        dev.monitors = monitors;
        Ok(())
    }

    pub fn remove_device(&mut self, id: &DeviceId) -> Option<PlacedDevice> {
        self.blocked.remove(id);
        self.asleep.remove(id);
        self.devices.remove(id)
    }

    /// Places or repositions `device` flush against `anchor_id`'s `edge` using physical millimeters.
    pub fn place_or_move_relative(
        &mut self,
        device: DeviceInfo,
        anchor_id: &DeviceId,
        edge: Edge,
        alignment: Alignment,
    ) -> Result<PlacedDevice, CoreError> {
        if !device.display.is_valid() {
            return Err(CoreError::InvalidDisplay(device.id));
        }
        let anchor = self
            .devices
            .get(anchor_id)
            .ok_or_else(|| CoreError::DeviceNotFound(anchor_id.clone()))?;

        let anchor_w = anchor.info.display.physical_width_mm;
        let anchor_h = anchor.info.display.physical_height_mm;
        let dev_w = device.display.physical_width_mm;
        let dev_h = device.display.physical_height_mm;

        let (origin_x_mm, origin_y_mm) = match edge {
            Edge::Right => {
                let y = align_axis(anchor.top_mm(), anchor_h, dev_h, alignment);
                (anchor.right_mm(), y)
            }
            Edge::Left => {
                let y = align_axis(anchor.top_mm(), anchor_h, dev_h, alignment);
                (anchor.left_mm() - dev_w, y)
            }
            Edge::Bottom => {
                let x = align_axis(anchor.left_mm(), anchor_w, dev_w, alignment);
                (x, anchor.bottom_mm())
            }
            Edge::Top => {
                let x = align_axis(anchor.left_mm(), anchor_w, dev_w, alignment);
                (x, anchor.top_mm() - dev_h)
            }
        };

        let mut placed = PlacedDevice::new(device.clone(), origin_x_mm, origin_y_mm);
        if let Some(existing) = self.devices.get_mut(&device.id)
            && existing.info.display == device.display
        {
            placed.monitors = std::mem::take(&mut existing.monitors);
        }
        self.devices.insert(device.id, placed.clone());
        Ok(placed)
    }

    pub fn get(&self, id: &DeviceId) -> Option<&PlacedDevice> {
        self.devices.get(id)
    }

    pub fn devices(&self) -> impl Iterator<Item = &PlacedDevice> {
        self.devices.values()
    }

    /// Resolves whether crossing `exit_edge` of `from_id` at `(cursor_x_px, cursor_y_px)`
    /// physically hits an adjacent `Control` device.
    pub fn find_crossing(
        &self,
        from_id: &DeviceId,
        exit_edge: Edge,
        cursor_x_px: f32,
        cursor_y_px: f32,
    ) -> Option<CrossingMatch> {
        if self.is_blocked(from_id) { return None; }
        let from = self.devices.get(from_id)?;
        if !from.contains_pixel(cursor_x_px, cursor_y_px) {
            return None;
        }
        let (gx_mm, gy_mm) = from.pixel_to_global_mm(cursor_x_px, cursor_y_px);

        let mut best: Option<(f32, CrossingMatch)> = None;

        for candidate in self.devices.values() {
            if candidate.info.id == *from_id || !candidate.info.role.accepts_edge_crossing()
                || self.is_blocked(&candidate.info.id)
                || self.is_asleep(&candidate.info.id)
            {
                continue;
            }

            let seam_gap = match exit_edge {
                Edge::Right => (candidate.left_mm() - from.right_mm()).abs(),
                Edge::Left => (from.left_mm() - candidate.right_mm()).abs(),
                Edge::Bottom => (candidate.top_mm() - from.bottom_mm()).abs(),
                Edge::Top => (from.top_mm() - candidate.bottom_mm()).abs(),
            };

            if seam_gap > SEAM_EPSILON_MM {
                continue;
            }

            let overlaps_span = if exit_edge.is_horizontal_crossing() {
                gy_mm >= candidate.top_mm() - SEAM_EPSILON_MM
                    && gy_mm <= candidate.bottom_mm() + SEAM_EPSILON_MM
            } else {
                gx_mm >= candidate.left_mm() - SEAM_EPSILON_MM
                    && gx_mm <= candidate.right_mm() + SEAM_EPSILON_MM
            };

            if !overlaps_span {
                continue;
            }

            let entry_edge = exit_edge.opposite();
            let (entry_x_mm, entry_y_mm) = match exit_edge {
                Edge::Right => (
                    candidate.left_mm(),
                    gy_mm.clamp(candidate.top_mm(), candidate.bottom_mm()),
                ),
                Edge::Left => (
                    candidate.right_mm(),
                    gy_mm.clamp(candidate.top_mm(), candidate.bottom_mm()),
                ),
                Edge::Bottom => (
                    gx_mm.clamp(candidate.left_mm(), candidate.right_mm()),
                    candidate.top_mm(),
                ),
                Edge::Top => (
                    gx_mm.clamp(candidate.left_mm(), candidate.right_mm()),
                    candidate.bottom_mm(),
                ),
            };

            let (mut entry_x_px, mut entry_y_px) =
                candidate.global_mm_to_pixel(entry_x_mm, entry_y_mm);

            if !candidate.contains_pixel(entry_x_px, entry_y_px) {
                continue;
            }
            let max_x = (candidate.info.display.pixel_width.saturating_sub(1)) as f32;
            let max_y = (candidate.info.display.pixel_height.saturating_sub(1)) as f32;
            match entry_edge {
                Edge::Left => entry_x_px = ENTRY_INSET_PX.min(max_x),
                Edge::Right => entry_x_px = (max_x - ENTRY_INSET_PX).max(0.0),
                Edge::Top => entry_y_px = ENTRY_INSET_PX.min(max_y),
                Edge::Bottom => entry_y_px = (max_y - ENTRY_INSET_PX).max(0.0),
            }

            if !candidate.contains_pixel(entry_x_px, entry_y_px) {
                continue;
            }
            let matched = CrossingMatch {
                target_device: candidate.info.id.clone(),
                entry_edge,
                entry_x_mm,
                entry_y_mm,
                entry_x_px,
                entry_y_px,
            };

            if best.as_ref().is_none_or(|(gap, _)| seam_gap < *gap) {
                best = Some((seam_gap, matched));
            }
        }

        best.map(|(_, m)| m)
    }

    /// Fallback edge-crossing lookup for `SlideScreen` peers (such as compact phones docked along
    /// a wide or tall desktop monitor).
    ///
    /// When [`Self::find_crossing`] finds no exact physical-span hit at `(cursor_x_px, cursor_y_px)`,
    /// this matches the nearest adjacent candidate along `exit_edge` whose `predicate` returns
    /// `true`, allowing pushing anywhere along the docked screen edge to reveal a slide drawer
    /// while preserving exact physical spans whenever multiple peers share an edge.
    pub fn find_slide_edge_fallback(
        &self,
        from_id: &DeviceId,
        exit_edge: Edge,
        cursor_x_px: f32,
        cursor_y_px: f32,
        mut predicate: impl FnMut(&DeviceId) -> bool,
    ) -> Option<CrossingMatch> {
        if self.is_blocked(from_id) {
            return None;
        }
        let from = self.devices.get(from_id)?;
        if !from.contains_pixel(cursor_x_px, cursor_y_px) {
            return None;
        }
        let (gx_mm, gy_mm) = from.pixel_to_global_mm(cursor_x_px, cursor_y_px);

        let mut best: Option<(f32, f32, CrossingMatch)> = None;

        for candidate in self.devices.values() {
            if candidate.info.id == *from_id
                || !candidate.info.role.accepts_edge_crossing()
                || self.is_blocked(&candidate.info.id)
                || self.is_asleep(&candidate.info.id)
                || !predicate(&candidate.info.id)
            {
                continue;
            }

            let seam_gap = match exit_edge {
                Edge::Right => (candidate.left_mm() - from.right_mm()).abs(),
                Edge::Left => (from.left_mm() - candidate.right_mm()).abs(),
                Edge::Bottom => (candidate.top_mm() - from.bottom_mm()).abs(),
                Edge::Top => (from.top_mm() - candidate.bottom_mm()).abs(),
            };
            if seam_gap > SEAM_EPSILON_MM {
                continue;
            }

            // Require the candidate to overlap at least part of the source device's edge span
            // (not detached in outer space) so it genuinely shares this docked edge.
            let shares_edge = if exit_edge.is_horizontal_crossing() {
                from.bottom_mm().min(candidate.bottom_mm())
                    - from.top_mm().max(candidate.top_mm())
                    >= -SEAM_EPSILON_MM
            } else {
                from.right_mm().min(candidate.right_mm())
                    - from.left_mm().max(candidate.left_mm())
                    >= -SEAM_EPSILON_MM
            };
            if !shares_edge {
                continue;
            }

            let span_dist = if exit_edge.is_horizontal_crossing() {
                if gy_mm < candidate.top_mm() {
                    candidate.top_mm() - gy_mm
                } else if gy_mm > candidate.bottom_mm() {
                    gy_mm - candidate.bottom_mm()
                } else {
                    0.0
                }
            } else if gx_mm < candidate.left_mm() {
                candidate.left_mm() - gx_mm
            } else if gx_mm > candidate.right_mm() {
                gx_mm - candidate.right_mm()
            } else {
                0.0
            };

            let Some(matched) = build_crossing_match(candidate, exit_edge, gx_mm, gy_mm) else {
                continue;
            };

            let better = best.as_ref().is_none_or(|(best_dist, best_gap, _)| {
                span_dist < *best_dist - f32::EPSILON
                    || ((span_dist - *best_dist).abs() <= f32::EPSILON && seam_gap < *best_gap)
            });
            if better {
                best = Some((span_dist, seam_gap, matched));
            }
        }

        best.map(|(_, _, m)| m)
    }
}

fn build_crossing_match(
    candidate: &PlacedDevice,
    exit_edge: Edge,
    gx_mm: f32,
    gy_mm: f32,
) -> Option<CrossingMatch> {
    let entry_edge = exit_edge.opposite();
    let (entry_x_mm, entry_y_mm) = match exit_edge {
        Edge::Right => (
            candidate.left_mm(),
            gy_mm.clamp(candidate.top_mm(), candidate.bottom_mm()),
        ),
        Edge::Left => (
            candidate.right_mm(),
            gy_mm.clamp(candidate.top_mm(), candidate.bottom_mm()),
        ),
        Edge::Bottom => (
            gx_mm.clamp(candidate.left_mm(), candidate.right_mm()),
            candidate.top_mm(),
        ),
        Edge::Top => (
            gx_mm.clamp(candidate.left_mm(), candidate.right_mm()),
            candidate.bottom_mm(),
        ),
    };

    let (mut entry_x_px, mut entry_y_px) = candidate.global_mm_to_pixel(entry_x_mm, entry_y_mm);
    if !candidate.contains_pixel(entry_x_px, entry_y_px) {
        return None;
    }
    let max_x = (candidate.info.display.pixel_width.saturating_sub(1)) as f32;
    let max_y = (candidate.info.display.pixel_height.saturating_sub(1)) as f32;
    match entry_edge {
        Edge::Left => entry_x_px = ENTRY_INSET_PX.min(max_x),
        Edge::Right => entry_x_px = (max_x - ENTRY_INSET_PX).max(0.0),
        Edge::Top => entry_y_px = ENTRY_INSET_PX.min(max_y),
        Edge::Bottom => entry_y_px = (max_y - ENTRY_INSET_PX).max(0.0),
    }
    if !candidate.contains_pixel(entry_x_px, entry_y_px) {
        return None;
    }
    Some(CrossingMatch {
        target_device: candidate.info.id.clone(),
        entry_edge,
        entry_x_mm,
        entry_y_mm,
        entry_x_px,
        entry_y_px,
    })
}

fn align_axis(anchor_start: f32, anchor_len: f32, dev_len: f32, alignment: Alignment) -> f32 {
    match alignment {
        Alignment::Start => anchor_start,
        Alignment::Center => anchor_start + (anchor_len - dev_len) * 0.5,
        Alignment::End => anchor_start + anchor_len - dev_len,
        Alignment::OffsetMm(offset) => anchor_start + offset,
    }
}

#[cfg(test)]
mod tests {
    use unbezel_proto::{DeviceCapabilities, DeviceRole, DisplaySpec, Platform};

    use super::*;

    #[test]
    fn monitor_gaps_block_crossing_and_motion_but_real_edges_stay_open() {
        use unbezel_proto::MonitorRect;
        let mut layout = SpaceLayout::new();
        let win = win_27_4k();
        let mut mac = mac_14_retina();
        mac.display = win.display;
        layout.add_device(PlacedDevice::new(win.clone(), 0., 0.)).unwrap();
        layout.add_device(PlacedDevice::new(mac.clone(), win.display.physical_width_mm, 0.)).unwrap();
        let panels = vec![
            MonitorRect { x: 0, y: 0, width: 1920, height: 2160 },
            MonitorRect { x: 1920, y: 0, width: 1920, height: 1080 },
        ];
        layout.update_desktop(&win.id, win.display, panels).unwrap();
        let desk = layout.get(&win.id).unwrap();
        assert_eq!(desk.primary_center(), (960., 1080.));
        assert_eq!(desk.clip_motion((1918., 1500.), (1921., 1510.)), (1919., 1510.));
        assert_eq!(desk.clip_motion((1918., 150.), (1921., 160.)), (1921., 160.));
        for (id, edge, x) in [(&win.id, Edge::Right, 3839.), (&mac.id, Edge::Left, 0.)] {
            assert!(layout.find_crossing(id, edge, x, 1500.).is_none());
            assert!(layout.find_crossing(id, edge, x, 500.).is_some());
        }
        layout.update_device_display(&win.id, win.display).unwrap();
        assert!(layout.find_crossing(&mac.id, Edge::Left, 0., 1500.).is_some());
    }

    fn win_27_4k() -> DeviceInfo {
        DeviceInfo::new(
            DeviceId::new("win"),
            "Win 27 4K",
            Platform::Windows,
            DeviceRole::Control,
            DisplaySpec::from_diagonal_inches(3840, 2160, 27.0, 1.5),
            DeviceCapabilities::desktop_full(),
        )
    }

    fn mac_14_retina() -> DeviceInfo {
        DeviceInfo::new(
            DeviceId::new("mac"),
            "MacBook Pro 14",
            Platform::MacOs,
            DeviceRole::Control,
            DisplaySpec::from_diagonal_inches(3024, 1964, 14.2, 2.0),
            DeviceCapabilities::desktop_full(),
        )
    }

    fn android_pocket() -> DeviceInfo {
        DeviceInfo::new(
            DeviceId::new("phone"),
            "Android Pocket",
            Platform::Android,
            DeviceRole::Pocket,
            DisplaySpec::from_diagonal_inches(1080, 2400, 6.4, 3.0),
            DeviceCapabilities::mobile_pocket(),
        )
    }

    #[test]
    fn overlapping_screen_keeps_geometry_but_cannot_cross_in_either_direction() {
        let mut layout = SpaceLayout::new();
        let win = DeviceId::new("win");
        let mac = DeviceId::new("mac");
        layout.add_device(PlacedDevice::new(win_27_4k(), 0., 0.)).unwrap();
        layout.place_relative(mac_14_retina(), &win, Edge::Right, Alignment::Start).unwrap();
        let crosses = |l: &SpaceLayout| (
            l.find_crossing(&win, Edge::Right, 3839., 120.).is_some(),
            l.find_crossing(&mac, Edge::Left, 0., 120.).is_some(),
        );
        assert_eq!(crosses(&layout), (true, true));
        layout.set_blocked_screens([mac.clone()]);
        assert_eq!(crosses(&layout), (false, false));
        layout.set_blocked_screens([]);
        assert_eq!(crosses(&layout), (true, true));
        // The pointer can always leave a screen that just went dark.
        layout.set_screen_asleep(&mac, true);
        assert_eq!(crosses(&layout), (false, true));
        assert!(!layout.is_blocked(&mac));
        layout.set_screen_asleep(&mac, false);
        assert_eq!(crosses(&layout), (true, true));
    }

    #[test]
    fn physical_mm_alignment_prevents_vertical_jump_and_respects_overhang() {
        let mut layout = SpaceLayout::new();
        layout.add_device(PlacedDevice::new(win_27_4k(), 0.0, 0.0)).unwrap();
        layout
            .place_relative(mac_14_retina(), &DeviceId::new("win"), Edge::Right, Alignment::End)
            .unwrap();

        // Top-right corner of 27" monitor is above the 14" MacBook's top bezel: no crossing.
        let top_right = layout.find_crossing(&DeviceId::new("win"), Edge::Right, 3839.0, 100.0);
        assert!(top_right.is_none());

        // Bottom-right of 27" monitor (~90% down) aligns physically near bottom of 14" MacBook.
        let lower_right = layout
            .find_crossing(&DeviceId::new("win"), Edge::Right, 3839.0, 1944.0)
            .expect("should cross into MacBook");
        assert_eq!(lower_right.target_device, DeviceId::new("mac"));
        assert_eq!(lower_right.entry_edge, Edge::Left);
        assert!((lower_right.entry_x_px - ENTRY_INSET_PX).abs() < 0.01);

        // Verify physical millimeter height matches seamlessly across both screens!
        let win_placed = layout.get(&DeviceId::new("win")).unwrap();
        let mac_placed = layout.get(&DeviceId::new("mac")).unwrap();
        let (_, win_gy) = win_placed.pixel_to_global_mm(3839.0, 1944.0);
        let (_, mac_gy) = mac_placed.pixel_to_global_mm(lower_right.entry_x_px, lower_right.entry_y_px);
        assert!((win_gy - mac_gy).abs() < 0.5, "win_gy={win_gy}, mac_gy={mac_gy}");
    }

    #[test]
    fn pocket_device_never_accepts_mouse_crossing() {
        let mut layout = SpaceLayout::new();
        layout.add_device(PlacedDevice::new(win_27_4k(), 0.0, 0.0)).unwrap();
        layout
            .place_relative(android_pocket(), &DeviceId::new("win"), Edge::Bottom, Alignment::Center)
            .unwrap();

        let hit = layout.find_crossing(&DeviceId::new("win"), Edge::Bottom, 1920.0, 2159.0);
        assert!(hit.is_none(), "pocket devices must not trap mouse edge crossing");
    }

    #[test]
    fn update_device_display_updates_geometry_live_and_validates() {
        let mut layout = SpaceLayout::new();
        layout.add_device(PlacedDevice::new(win_27_4k(), 0.0, 0.0)).unwrap();
        layout
            .place_relative(mac_14_retina(), &DeviceId::new("win"), Edge::Right, Alignment::End)
            .unwrap();

        let new_mac_display = DisplaySpec::from_diagonal_inches(5120, 2880, 27.0, 2.0);
        layout
            .update_device_display(&DeviceId::new("mac"), new_mac_display)
            .expect("valid display hot-plug update");
        let updated = layout.get(&DeviceId::new("mac")).unwrap();
        assert_eq!(updated.info.display, new_mac_display);

        // Invalid display must be rejected without mutating existing geometry.
        let invalid = DisplaySpec {
            pixel_width: 0,
            pixel_height: 1080,
            physical_width_mm: 300.0,
            physical_height_mm: 200.0,
            scale_factor: 1.0,
        };
        assert_eq!(
            layout.update_device_display(&DeviceId::new("mac"), invalid),
            Err(CoreError::InvalidDisplay(DeviceId::new("mac")))
        );
        assert_eq!(
            layout.get(&DeviceId::new("mac")).unwrap().info.display,
            new_mac_display
        );

        // Unknown device returns DeviceNotFound.
        assert_eq!(
            layout.update_device_display(&DeviceId::new("ghost"), new_mac_display),
            Err(CoreError::DeviceNotFound(DeviceId::new("ghost")))
        );
    }

    #[test]
    fn multi_monitor_entry_selection_and_adjacent_seam_crossing_respect_os_layout() {
        // Dual-monitor Windows: Primary (0) on left 2560x1440, Secondary (1) on right 1920x1080 bottom-aligned.
        let monitors = vec![
            unbezel_proto::MonitorRect {
                x: 0,
                y: 0,
                width: 2560,
                height: 1440,
            },
            unbezel_proto::MonitorRect {
                x: 2560,
                y: 360,
                width: 1920,
                height: 1080,
            },
        ];

        // Moving Left into Windows enters Windows's Right outer edge -> selects monitor 1 (rightmost).
        assert_eq!(select_entry_monitor_index(&monitors, Edge::Left, 0.5), 1);
        // Moving Right into Windows enters Windows's Left outer edge -> selects monitor 0 (leftmost).
        assert_eq!(select_entry_monitor_index(&monitors, Edge::Right, 0.5), 0);

        // From monitor 1 (right), pushing Left crosses internally to monitor 0 with aligned vertical fraction:
        // top of monitor 1 (y=360) maps to 360/1440 = 0.25 on monitor 0!
        let (idx, frac) = find_adjacent_monitor(&monitors, 1, Edge::Left, 0.0).unwrap();
        assert_eq!(idx, 0);
        assert!((frac - 0.25).abs() < 0.01, "frac={frac}");

        // From monitor 0 (left), pushing Right at y=0.75 (y=1080) crosses into monitor 1 at (1080-360)/1080 = 0.667.
        let (idx, frac) = find_adjacent_monitor(&monitors, 0, Edge::Right, 0.75).unwrap();
        assert_eq!(idx, 1);
        assert!((frac - (720.0 / 1080.0)).abs() < 0.01, "frac={frac}");

        // Pushing Right at top-right of monitor 0 (y=100, above monitor 1's top y=360) has no neighbor.
        assert_eq!(find_adjacent_monitor(&monitors, 0, Edge::Right, 0.05), None);
        // Outer boundaries return None.
        assert_eq!(find_adjacent_monitor(&monitors, 0, Edge::Left, 0.5), None);
        assert_eq!(find_adjacent_monitor(&monitors, 1, Edge::Right, 0.5), None);
    }
}
