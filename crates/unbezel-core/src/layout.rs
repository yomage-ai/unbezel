use std::collections::BTreeMap;

use unbezel_proto::{DeviceId, DeviceInfo, DisplaySpec, Edge, EdgePortalSlot};

use crate::error::CoreError;

/// Proportional edge portal segment `[start_ratio, end_ratio]` (`0.0..=1.0`, non-empty)
/// binding a `SlideScreen` peer to a sub-segment of a host's edge.
pub type PortalSlot = EdgePortalSlot;

/// Maximum millimeter gap tolerated between two adjacent screen seams.
pub const SEAM_EPSILON_MM: f32 = 2.0;

/// Maximum pixel gap tolerated between two adjacent monitors inside a single multi-monitor OS desktop.
const MONITOR_SEAM_EPSILON_PX: f32 = 4.0;

/// Classification of a local physical monitor's edge inside an OS multi-monitor layout.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MonitorEdgeKind {
    /// Edge touches an adjacent OS monitor (`neighbor_monitor`); OS-native cursor crossing
    /// always takes priority over Unbezel edge routing.
    OsInternal { neighbor_monitor: usize },
    /// Outer boundary of the OS desktop along this edge (or along this perpendicular position
    /// in an L-shaped / staggered multi-monitor layout).
    OsOuter,
}

/// Classifies `edge` of `monitors[monitor_index]` at normalized perpendicular coordinate
/// `cursor_frac` (`0.0..=1.0`) as [`MonitorEdgeKind::OsInternal`] or [`MonitorEdgeKind::OsOuter`].
pub fn classify_monitor_edge(
    monitors: &[unbezel_proto::MonitorRect],
    monitor_index: usize,
    edge: Edge,
    cursor_frac: f32,
) -> MonitorEdgeKind {
    find_adjacent_monitor(monitors, monitor_index, edge, cursor_frac).map_or(
        MonitorEdgeKind::OsOuter,
        |(neighbor_monitor, _)| MonitorEdgeKind::OsInternal { neighbor_monitor },
    )
}

/// Returns `true` when any other monitor in `monitors` shares a non-trivial OS internal seam
/// along `edge` of `monitors[monitor_index]`.
pub fn monitor_edge_has_adjacent(
    monitors: &[unbezel_proto::MonitorRect],
    monitor_index: usize,
    edge: Edge,
) -> bool {
    let Some(cur) = monitors.get(monitor_index) else {
        return false;
    };
    if cur.width == 0 || cur.height == 0 || monitors.len() < 2 {
        return false;
    }
    let cx0 = cur.x as f32;
    let cy0 = cur.y as f32;
    let cx1 = cur.x.saturating_add(cur.width) as f32;
    let cy1 = cur.y.saturating_add(cur.height) as f32;
    let (cp0, cp1) = if edge.is_horizontal_crossing() {
        (cy0, cy1)
    } else {
        (cx0, cx1)
    };
    monitors.iter().enumerate().any(|(idx, cand)| {
        if idx == monitor_index || cand.width == 0 || cand.height == 0 {
            return false;
        }
        let mx0 = cand.x as f32;
        let my0 = cand.y as f32;
        let mx1 = cand.x.saturating_add(cand.width) as f32;
        let my1 = cand.y.saturating_add(cand.height) as f32;
        let seam_gap = match edge {
            Edge::Right => (mx0 - cx1).abs(),
            Edge::Left => (cx0 - mx1).abs(),
            Edge::Bottom => (my0 - cy1).abs(),
            Edge::Top => (cy0 - my1).abs(),
        };
        if seam_gap > MONITOR_SEAM_EPSILON_PX {
            return false;
        }
        let (p0, p1) = if edge.is_horizontal_crossing() {
            (my0, my1)
        } else {
            (mx0, mx1)
        };
        cp1.min(p1) - cp0.max(p0) > MONITOR_SEAM_EPSILON_PX
    })
}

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

    /// Returns the zero-based monitor index containing `(x_px, y_px)`, falling back to the
    /// nearest monitor when `(x_px, y_px)` lies in a multi-monitor cutout or outside bounds,
    /// or `0` when `monitors` is empty (single-display desktop).
    pub fn monitor_index_at(&self, x_px: f32, y_px: f32) -> usize {
        if self.monitors.is_empty() {
            return 0;
        }
        if let Some(idx) = self.monitors.iter().position(|m| m.contains(x_px, y_px)) {
            return idx;
        }
        self.monitors
            .iter()
            .enumerate()
            .min_by(|(_, a), (_, b)| {
                let dist = |m: &unbezel_proto::MonitorRect| {
                    let max_x = m.x.saturating_add(m.width.saturating_sub(1)) as f32;
                    let max_y = m.y.saturating_add(m.height.saturating_sub(1)) as f32;
                    let cx = x_px.clamp(m.x as f32, max_x);
                    let cy = y_px.clamp(m.y as f32, max_y);
                    (x_px - cx).hypot(y_px - cy)
                };
                dist(a).total_cmp(&dist(b))
            })
            .map_or(0, |(idx, _)| idx)
    }

    /// Returns `(x, y, width, height)` in pixels for `monitor_index`, falling back to monitor `0`
    /// or the full `DisplaySpec` rectangle when `monitors` is empty.
    pub fn monitor_rect_f32(&self, monitor_index: usize) -> (f32, f32, f32, f32) {
        if let Some(m) = self
            .monitors
            .get(monitor_index)
            .or_else(|| self.monitors.first())
        {
            (m.x as f32, m.y as f32, m.width as f32, m.height as f32)
        } else {
            (
                0.0,
                0.0,
                self.info.display.pixel_width as f32,
                self.info.display.pixel_height as f32,
            )
        }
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

/// Physical millimeter topology of all devices on the desk, plus proportional edge portal slots.
#[derive(Debug, Clone, Default)]
pub struct SpaceLayout {
    devices: BTreeMap<DeviceId, PlacedDevice>,
    blocked: std::collections::BTreeSet<DeviceId>,
    asleep: std::collections::BTreeSet<DeviceId>,
    portal_slots: BTreeMap<(DeviceId, DeviceId), PortalSlot>,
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

    /// Binds `target_id` to a proportional sub-segment `[start_ratio, end_ratio]` along one of
    /// `host_id`'s four edges without requiring physical millimeter adjacency or triggering
    /// millimeter overlap conflicts.
    pub fn set_portal_slot(
        &mut self,
        host_id: &DeviceId,
        target_id: &DeviceId,
        slot: PortalSlot,
    ) -> Result<PortalSlot, CoreError> {
        if !self.devices.contains_key(host_id) {
            return Err(CoreError::DeviceNotFound(host_id.clone()));
        }
        if !self.devices.contains_key(target_id) {
            return Err(CoreError::DeviceNotFound(target_id.clone()));
        }
        if host_id == target_id {
            return Err(CoreError::InvalidPortalSlot(target_id.clone()));
        }
        let normalized = slot
            .normalized()
            .ok_or_else(|| CoreError::InvalidPortalSlot(target_id.clone()))?;
        self.portal_slots
            .insert((host_id.clone(), target_id.clone()), normalized);
        Ok(normalized)
    }

    /// Removes any proportional portal slot binding between `host_id` and `target_id`.
    pub fn remove_portal_slot(
        &mut self,
        host_id: &DeviceId,
        target_id: &DeviceId,
    ) -> Option<PortalSlot> {
        if self.portal_slots.is_empty() {
            return None;
        }
        self.portal_slots.remove(&(host_id.clone(), target_id.clone()))
    }

    /// Returns the proportional edge portal slot binding `(host_id, target_id)`, if configured.
    pub fn portal_slot(&self, host_id: &DeviceId, target_id: &DeviceId) -> Option<PortalSlot> {
        if self.portal_slots.is_empty() {
            return None;
        }
        self.portal_slots
            .get(&(host_id.clone(), target_id.clone()))
            .copied()
    }

    /// Returns `true` when `target_id` is bound to a proportional edge portal slot on `host_id`.
    pub fn has_portal_slot(&self, host_id: &DeviceId, target_id: &DeviceId) -> bool {
        self.portal_slot(host_id, target_id).is_some()
    }

    /// Returns all proportional edge portal slots registered on `host_id`.
    pub fn portal_slots_for_host(&self, host_id: &DeviceId) -> Vec<(DeviceId, PortalSlot)> {
        self.portal_slots
            .iter()
            .filter(|((h, _), _)| h == host_id)
            .map(|((_, t), slot)| (t.clone(), *slot))
            .collect()
    }

    /// Returns all proportional edge portal slots on `(host_id, edge)`, sorted by `(start_ratio, target)`.
    pub fn portal_slots_on_edge(
        &self,
        host_id: &DeviceId,
        edge: Edge,
    ) -> Vec<(DeviceId, PortalSlot)> {
        let mut list: Vec<(DeviceId, PortalSlot)> = self
            .portal_slots
            .iter()
            .filter(|((h, _), slot)| h == host_id && slot.edge == edge)
            .map(|((_, t), slot)| (t.clone(), *slot))
            .collect();
        list.sort_by(|(id_a, a), (id_b, b)| {
            a.start_ratio
                .total_cmp(&b.start_ratio)
                .then_with(|| a.end_ratio.total_cmp(&b.end_ratio))
                .then_with(|| id_a.cmp(id_b))
        });
        list
    }

    /// Evenly redistributes all existing portal slots bound on `(host_id, edge)` across `[0.0, 1.0]`.
    pub fn redistribute_portal_slots_evenly(
        &mut self,
        host_id: &DeviceId,
        edge: Edge,
    ) -> Vec<(DeviceId, PortalSlot)> {
        let existing = self.portal_slots_on_edge(host_id, edge);
        let new_slots = PortalSlot::split_even(edge, existing.len());
        let mut updated = Vec::with_capacity(existing.len());
        for ((target_id, _), slot) in existing.into_iter().zip(new_slots) {
            self.portal_slots
                .insert((host_id.clone(), target_id.clone()), slot);
            updated.push((target_id, slot));
        }
        updated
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
        self.portal_slots
            .retain(|(host, target), _| host != id && target != id);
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
    /// hits an adjacent `Control` device, transparently bridging across asleep, blocked, or
    /// absent intermediate nodes in chained topologies (`local <-> A <-> B`).
    pub fn find_crossing(
        &self,
        from_id: &DeviceId,
        exit_edge: Edge,
        cursor_x_px: f32,
        cursor_y_px: f32,
    ) -> Option<CrossingMatch> {
        self.find_crossing_with_bridge(from_id, exit_edge, cursor_x_px, cursor_y_px, |_| true)
    }

    /// Resolves a screen-edge crossing along `exit_edge` from `from_id`, consulting
    /// `is_available` for target eligibility and transparently bridging across offline, asleep,
    /// blocked, or absent intermediate devices in chained topologies (`local <-> A <-> B`).
    pub fn find_crossing_with_bridge(
        &self,
        from_id: &DeviceId,
        exit_edge: Edge,
        cursor_x_px: f32,
        cursor_y_px: f32,
        is_available: impl FnMut(&DeviceId) -> bool,
    ) -> Option<CrossingMatch> {
        self.find_crossing_inner(from_id, exit_edge, cursor_x_px, cursor_y_px, false, is_available)
    }

    /// Variant of [`Self::find_crossing_with_bridge`] that also considers asleep peers (used for
    /// deliberate slide-in / wake-on-slide triggers, never passive physical cursor crossings).
    pub fn find_crossing_including_asleep(
        &self,
        from_id: &DeviceId,
        exit_edge: Edge,
        cursor_x_px: f32,
        cursor_y_px: f32,
        is_available: impl FnMut(&DeviceId) -> bool,
    ) -> Option<CrossingMatch> {
        self.find_crossing_inner(from_id, exit_edge, cursor_x_px, cursor_y_px, true, is_available)
    }

    fn find_crossing_inner(
        &self,
        from_id: &DeviceId,
        exit_edge: Edge,
        cursor_x_px: f32,
        cursor_y_px: f32,
        allow_asleep: bool,
        mut is_available: impl FnMut(&DeviceId) -> bool,
    ) -> Option<CrossingMatch> {
        if self.is_blocked(from_id) {
            return None;
        }
        let from = self.devices.get(from_id)?;
        if !from.contains_pixel(cursor_x_px, cursor_y_px) {
            return None;
        }
        let (gx_mm, gy_mm) = from.pixel_to_global_mm(cursor_x_px, cursor_y_px);

        // Phase 1: Direct adjacent neighbor touching `from` on `exit_edge`.
        if let Some(direct) = self.find_direct_available_crossing(
            from,
            from_id,
            exit_edge,
            gx_mm,
            gy_mm,
            allow_asleep,
            &mut is_available,
        ) {
            return Some(direct);
        }

        // Phase 2: Chain bridge across unavailable (offline/asleep/blocked/non-control) placed
        // intermediate nodes along `exit_edge`. Strictly monotonic progress prevents cycles with
        // zero heap allocations.
        let mut cur = from;
        for _ in 0..self.devices.len() {
            let mut next_mid: Option<(f32, &PlacedDevice)> = None;
            for cand in self.devices.values() {
                if cand.info.id == cur.info.id
                    || cand.info.id == *from_id
                    || self.is_candidate_open(cand, allow_asleep, &mut is_available)
                {
                    continue;
                }
                let gap = seam_gap_mm(cur, cand, exit_edge);
                if gap > SEAM_EPSILON_MM
                    || !advances_along_edge(cur, cand, exit_edge)
                    || !covers_perp_coord(cand, exit_edge, gx_mm, gy_mm)
                {
                    continue;
                }
                if next_mid.is_none_or(|(best_gap, _)| gap < best_gap) {
                    next_mid = Some((gap, cand));
                }
            }
            let Some((_, mid)) = next_mid else {
                break;
            };
            cur = mid;
            if let Some(bridged) = self.find_direct_available_crossing(
                cur,
                from_id,
                exit_edge,
                gx_mm,
                gy_mm,
                allow_asleep,
                &mut is_available,
            ) {
                return Some(bridged);
            }
        }

        // Phase 3: Absent intermediate node bridge-collapse — when an intermediate node was
        // removed or never registered in `SpaceLayout`, bridge to the nearest available device
        // strictly beyond `exit_edge` covering `(gx_mm, gy_mm)`, without leapfrogging any
        // available direct neighbor whose perpendicular span already covers the candidate.
        let mut best_gap_match: Option<(f32, CrossingMatch)> = None;
        for cand in self.devices.values() {
            if cand.info.id == *from_id
                || !self.is_candidate_open(cand, allow_asleep, &mut is_available)
            {
                continue;
            }
            let gap = directed_gap_mm(from, cand, exit_edge);
            if gap <= SEAM_EPSILON_MM || !covers_perp_coord(cand, exit_edge, gx_mm, gy_mm) {
                continue;
            }
            // Do not leapfrog over an available direct neighbor that already sits in front of `cand`.
            let shadowed_by_direct = self.devices.values().any(|direct| {
                direct.info.id != *from_id
                    && direct.info.id != cand.info.id
                    && seam_gap_mm(from, direct, exit_edge) <= SEAM_EPSILON_MM
                    && self.is_candidate_open(direct, allow_asleep, &mut is_available)
                    && perp_spans_overlap(direct, cand, exit_edge)
            });
            if shadowed_by_direct {
                continue;
            }
            let Some(matched) = build_crossing_match(cand, exit_edge, gx_mm, gy_mm) else {
                continue;
            };
            if best_gap_match
                .as_ref()
                .is_none_or(|(best_gap, _)| gap < *best_gap)
            {
                best_gap_match = Some((gap, matched));
            }
        }
        best_gap_match.map(|(_, m)| m)
    }

    #[allow(clippy::too_many_arguments)]
    fn find_direct_available_crossing(
        &self,
        anchor: &PlacedDevice,
        from_id: &DeviceId,
        exit_edge: Edge,
        gx_mm: f32,
        gy_mm: f32,
        allow_asleep: bool,
        is_available: &mut impl FnMut(&DeviceId) -> bool,
    ) -> Option<CrossingMatch> {
        let mut best: Option<(f32, CrossingMatch)> = None;
        for candidate in self.devices.values() {
            if candidate.info.id == anchor.info.id
                || candidate.info.id == *from_id
                || !self.is_candidate_open(candidate, allow_asleep, is_available)
            {
                continue;
            }
            let seam_gap = seam_gap_mm(anchor, candidate, exit_edge);
            if seam_gap > SEAM_EPSILON_MM
                || !covers_perp_coord(candidate, exit_edge, gx_mm, gy_mm)
            {
                continue;
            }
            let Some(matched) = build_crossing_match(candidate, exit_edge, gx_mm, gy_mm) else {
                continue;
            };
            if best.as_ref().is_none_or(|(gap, _)| seam_gap < *gap) {
                best = Some((seam_gap, matched));
            }
        }
        best.map(|(_, m)| m)
    }

    fn is_candidate_open(
        &self,
        candidate: &PlacedDevice,
        allow_asleep: bool,
        is_available: &mut impl FnMut(&DeviceId) -> bool,
    ) -> bool {
        candidate.info.role.accepts_edge_crossing()
            && !self.is_blocked(&candidate.info.id)
            && (allow_asleep || !self.is_asleep(&candidate.info.id))
            && is_available(&candidate.info.id)
    }

    /// Resolves a proportional edge portal slot crossing on `(from_id, exit_edge)` at
    /// `(cursor_x_px, cursor_y_px)` for awake peers matching `predicate`.
    pub fn find_portal_crossing(
        &self,
        from_id: &DeviceId,
        exit_edge: Edge,
        cursor_x_px: f32,
        cursor_y_px: f32,
        predicate: impl FnMut(&DeviceId) -> bool,
    ) -> Option<(CrossingMatch, PortalSlot)> {
        self.find_portal_crossing_inner(from_id, exit_edge, cursor_x_px, cursor_y_px, false, predicate)
    }

    /// Variant of [`Self::find_portal_crossing`] that also considers asleep peers (for wake-on-slide).
    pub fn find_portal_crossing_including_asleep(
        &self,
        from_id: &DeviceId,
        exit_edge: Edge,
        cursor_x_px: f32,
        cursor_y_px: f32,
        predicate: impl FnMut(&DeviceId) -> bool,
    ) -> Option<(CrossingMatch, PortalSlot)> {
        self.find_portal_crossing_inner(from_id, exit_edge, cursor_x_px, cursor_y_px, true, predicate)
    }

    fn find_portal_crossing_inner(
        &self,
        from_id: &DeviceId,
        exit_edge: Edge,
        cursor_x_px: f32,
        cursor_y_px: f32,
        allow_asleep: bool,
        mut predicate: impl FnMut(&DeviceId) -> bool,
    ) -> Option<(CrossingMatch, PortalSlot)> {
        if self.portal_slots.is_empty() || self.is_blocked(from_id) {
            return None;
        }
        let from = self.devices.get(from_id)?;
        if !from.contains_pixel(cursor_x_px, cursor_y_px) {
            return None;
        }
        let (mx, my, mw, mh) = monitor_rect_containing(from, cursor_x_px, cursor_y_px);
        let ratio = if exit_edge.is_horizontal_crossing() {
            ((cursor_y_px - my) / (mh - 1.0).max(1.0)).clamp(0.0, 1.0)
        } else {
            ((cursor_x_px - mx) / (mw - 1.0).max(1.0)).clamp(0.0, 1.0)
        };

        // Rank: (partition_tier: 0 = half-open exact, 1 = closed boundary fallback;
        //        dist_to_midpoint; slot_span; target_id)
        let mut best: Option<(u8, f32, f32, CrossingMatch, PortalSlot)> = None;
        for ((host, target), &slot) in &self.portal_slots {
            if host != from_id || slot.edge != exit_edge || target == from_id {
                continue;
            }
            let tier = if slot.contains_ratio_partition(ratio) {
                0_u8
            } else if slot.contains_ratio(ratio) {
                1_u8
            } else {
                continue;
            };
            let Some(cand) = self.devices.get(target) else {
                continue;
            };
            if !self.is_candidate_open(cand, allow_asleep, &mut predicate) {
                continue;
            }
            let local_frac = ((ratio - slot.start_ratio) / slot.span().max(f32::EPSILON)).clamp(0.0, 1.0);
            let matched = build_portal_crossing_match(cand, exit_edge, local_frac);
            let dist = (ratio - slot.midpoint()).abs();
            let span = slot.span();
            let better = best.as_ref().is_none_or(|(b_tier, b_dist, b_span, b_match, _)| {
                tier < *b_tier
                    || (tier == *b_tier
                        && (dist < *b_dist - f32::EPSILON
                            || ((dist - *b_dist).abs() <= f32::EPSILON
                                && (span < *b_span - f32::EPSILON
                                    || ((span - *b_span).abs() <= f32::EPSILON
                                        && matched.target_device < b_match.target_device)))))
            });
            if better {
                best = Some((tier, dist, span, matched, slot));
            }
        }
        best.map(|(_, _, _, matched, slot)| (matched, slot))
    }

    /// Fallback edge-crossing lookup for `SlideScreen` peers (such as compact phones docked along
    /// a wide or tall desktop monitor), including transparent bridge-collapse across offline or
    /// absent intermediate nodes.
    pub fn find_slide_edge_fallback(
        &self,
        from_id: &DeviceId,
        exit_edge: Edge,
        cursor_x_px: f32,
        cursor_y_px: f32,
        predicate: impl FnMut(&DeviceId) -> bool,
    ) -> Option<CrossingMatch> {
        self.find_slide_edge_fallback_inner(from_id, exit_edge, cursor_x_px, cursor_y_px, false, predicate)
    }

    /// Variant of [`Self::find_slide_edge_fallback`] that also considers asleep peers (for wake-on-slide).
    pub fn find_slide_edge_fallback_including_asleep(
        &self,
        from_id: &DeviceId,
        exit_edge: Edge,
        cursor_x_px: f32,
        cursor_y_px: f32,
        predicate: impl FnMut(&DeviceId) -> bool,
    ) -> Option<CrossingMatch> {
        self.find_slide_edge_fallback_inner(from_id, exit_edge, cursor_x_px, cursor_y_px, true, predicate)
    }

    fn find_slide_edge_fallback_inner(
        &self,
        from_id: &DeviceId,
        exit_edge: Edge,
        cursor_x_px: f32,
        cursor_y_px: f32,
        allow_asleep: bool,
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

        // First try direct touching candidates along `exit_edge`.
        let mut best: Option<(f32, f32, CrossingMatch)> = None;
        for candidate in self.devices.values() {
            if candidate.info.id == *from_id
                || !self.is_candidate_open(candidate, allow_asleep, &mut predicate)
            {
                continue;
            }
            let seam_gap = seam_gap_mm(from, candidate, exit_edge);
            if seam_gap > SEAM_EPSILON_MM || !perp_spans_overlap(from, candidate, exit_edge) {
                continue;
            }
            let span_dist = perp_span_distance(candidate, exit_edge, gx_mm, gy_mm);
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
        if let Some((_, _, m)) = best {
            return Some(m);
        }

        // Otherwise bridge across offline/asleep/absent intermediate nodes on `exit_edge` to reach
        // the nearest available `SlideScreen` peer sharing perpendicular span with `from`.
        let mut best_bridged: Option<(f32, f32, CrossingMatch)> = None;
        for candidate in self.devices.values() {
            if candidate.info.id == *from_id
                || !self.is_candidate_open(candidate, allow_asleep, &mut predicate)
            {
                continue;
            }
            let gap = directed_gap_mm(from, candidate, exit_edge);
            if gap <= SEAM_EPSILON_MM || !perp_spans_overlap(from, candidate, exit_edge) {
                continue;
            }
            let shadowed_by_direct = self.devices.values().any(|direct| {
                direct.info.id != *from_id
                    && direct.info.id != candidate.info.id
                    && seam_gap_mm(from, direct, exit_edge) <= SEAM_EPSILON_MM
                    && self.is_candidate_open(direct, allow_asleep, &mut predicate)
                    && perp_spans_overlap(direct, candidate, exit_edge)
            });
            if shadowed_by_direct {
                continue;
            }
            let span_dist = perp_span_distance(candidate, exit_edge, gx_mm, gy_mm);
            let Some(matched) = build_crossing_match(candidate, exit_edge, gx_mm, gy_mm) else {
                continue;
            };
            let better = best_bridged.as_ref().is_none_or(|(best_gap, best_dist, _)| {
                gap < *best_gap - f32::EPSILON
                    || ((gap - *best_gap).abs() <= f32::EPSILON && span_dist < *best_dist)
            });
            if better {
                best_bridged = Some((gap, span_dist, matched));
            }
        }
        best_bridged.map(|(_, _, m)| m)
    }

    /// Returns the edge of `from_id` along which `target_id` is reachable directly or via
    /// chain offline bridge-collapse (ignoring `is_asleep` so explicit focus / wake can locate
    /// asleep peers too).
    pub fn bridged_seam_edge(
        &self,
        from_id: &DeviceId,
        target_id: &DeviceId,
        mut is_available: impl FnMut(&DeviceId) -> bool,
    ) -> Option<Edge> {
        if let Some(slot) = self.portal_slot(from_id, target_id) {
            return Some(slot.edge);
        }
        let from = self.devices.get(from_id)?;
        let target = self.devices.get(target_id)?;
        if !target.info.role.accepts_edge_crossing()
            || self.is_blocked(from_id)
            || self.is_blocked(target_id)
        {
            return None;
        }
        // Direct seam check first.
        let direct = [Edge::Right, Edge::Left, Edge::Bottom, Edge::Top]
            .into_iter()
            .filter_map(|edge| {
                let gap = seam_gap_mm(from, target, edge);
                (gap <= SEAM_EPSILON_MM && perp_spans_overlap(from, target, edge))
                    .then_some((edge, gap))
            })
            .min_by(|a, b| a.1.total_cmp(&b.1));
        if let Some((edge, _)) = direct {
            return Some(edge);
        }
        // Bridged check across offline/absent intermediate nodes (must share perpendicular span
        // with `from` and not be shadowed by an available direct neighbor).
        [Edge::Right, Edge::Left, Edge::Bottom, Edge::Top]
            .into_iter()
            .filter_map(|edge| {
                let gap = directed_gap_mm(from, target, edge);
                if gap <= SEAM_EPSILON_MM || !perp_spans_overlap(from, target, edge) {
                    return None;
                }
                let shadowed = self.devices.values().any(|direct| {
                    direct.info.id != *from_id
                        && direct.info.id != *target_id
                        && seam_gap_mm(from, direct, edge) <= SEAM_EPSILON_MM
                        && self.is_candidate_open(direct, false, &mut is_available)
                        && perp_spans_overlap(direct, target, edge)
                });
                (!shadowed).then_some((edge, gap))
            })
            .min_by(|a, b| a.1.total_cmp(&b.1))
            .map(|(edge, _)| edge)
    }

    /// Selects which monitor (`display_index`) of `target_id` a `SlideScreen` transition from
    /// `from_id` along `travel_edge` at `from_cursor_px` (in `from_id`'s virtual-desktop pixel
    /// space) should open on.
    ///
    /// - Single-monitor targets always return `0`.
    /// - Pairs bound by a proportional [`PortalSlot`] (or missing from layout) fall back to
    ///   proportional [`select_entry_monitor_index`] using `fallback_frac`.
    /// - Otherwise projects `from_cursor_px` through 2D Desk Space millimeters onto `target_id`'s
    ///   perpendicular span so a narrower host docked above/beside one monitor of a wider
    ///   multi-monitor peer enters the physically aligned monitor instead of mapping `0..1`
    ///   across the peer's entire multi-monitor union.
    #[must_use]
    pub fn select_entry_monitor_index_from(
        &self,
        from_id: &DeviceId,
        target_id: &DeviceId,
        travel_edge: Edge,
        from_cursor_px: (f32, f32),
        fallback_frac: f32,
    ) -> u32 {
        let Some(target) = self.devices.get(target_id) else {
            return 0;
        };
        if target.monitors().len() < 2 {
            return 0;
        }
        if self.portal_slot(from_id, target_id).is_some()
            || self.portal_slot(target_id, from_id).is_some()
            || !from_cursor_px.0.is_finite()
            || !from_cursor_px.1.is_finite()
        {
            return select_entry_monitor_index(target.monitors(), travel_edge, fallback_frac);
        }
        let Some(from) = self.devices.get(from_id) else {
            return select_entry_monitor_index(target.monitors(), travel_edge, fallback_frac);
        };
        let (gx_mm, gy_mm) = from.pixel_to_global_mm(from_cursor_px.0, from_cursor_px.1);
        let target_frac = if travel_edge.is_horizontal_crossing() {
            let h_mm = target.info.display.physical_height_mm.max(f32::EPSILON);
            ((gy_mm - target.top_mm()) / h_mm).clamp(0.0, 1.0)
        } else {
            let w_mm = target.info.display.physical_width_mm.max(f32::EPSILON);
            ((gx_mm - target.left_mm()) / w_mm).clamp(0.0, 1.0)
        };
        select_entry_monitor_index(target.monitors(), travel_edge, target_frac)
    }

    /// Returns whether pushing `push_edge` from `from_id`'s monitor `display_index` physically
    /// connects to `target_id` in the 2D millimeter Desk Space topology (used to decide whether
    /// pushing a `SlideScreen` viewport's `return_edge` should step back to `target_id`).
    ///
    /// - Single-monitor peers (`monitors().len() < 2`), missing devices, or pairs bound by a
    ///   proportional [`PortalSlot`] always return `true` (preserving full-edge return).
    /// - For multi-monitor peers in 2D millimeter placement, compares each monitor sitting on
    ///   `from_id`'s outer boundary along `push_edge` against the opposing-edge monitor intervals
    ///   of `target_id` (`push_edge.opposite()`):
    ///   1. If at least one outer-edge monitor has strict interior overlap (`> 1.0 mm`), returns
    ///      `true` only when `display_index` is one of those monitors.
    ///   2. Otherwise, if at least one outer-edge monitor shares a near-corner seam
    ///      (`>= -SEAM_EPSILON_MM`), returns `true` only when `display_index` does.
    ///   3. Otherwise (no monitor overlaps `target_id` along `push_edge`, e.g. manual entry),
    ///      returns `true` as an anti-trap safety fallback.
    #[must_use]
    pub fn monitor_edge_connects_to_target(
        &self,
        from_id: &DeviceId,
        display_index: usize,
        push_edge: Edge,
        target_id: &DeviceId,
    ) -> bool {
        match self.monitor_edge_overlap_status(from_id, display_index, push_edge, target_id) {
            MonitorEdgeTargetOverlap::AlwaysConnected
            | MonitorEdgeTargetOverlap::NoMonitorOverlaps => true,
            MonitorEdgeTargetOverlap::Matched(connected) => connected,
        }
    }

    /// Strict variant of [`Self::monitor_edge_connects_to_target`] used for chained `SlideScreen`
    /// peer crossings (P3): preserves single-monitor and `PortalSlot` fallback behavior, while
    /// preventing a disconnected monitor of a multi-monitor peer from borrowing a neighbor docked
    /// against a different monitor (returns `false` when no monitor or only another monitor
    /// overlaps `target_id` along `push_edge`).
    #[must_use]
    pub fn monitor_edge_connects_for_chain(
        &self,
        from_id: &DeviceId,
        display_index: usize,
        push_edge: Edge,
        target_id: &DeviceId,
    ) -> bool {
        match self.monitor_edge_overlap_status(from_id, display_index, push_edge, target_id) {
            MonitorEdgeTargetOverlap::AlwaysConnected => true,
            MonitorEdgeTargetOverlap::Matched(connected) => connected,
            MonitorEdgeTargetOverlap::NoMonitorOverlaps => false,
        }
    }

    fn monitor_edge_overlap_status(
        &self,
        from_id: &DeviceId,
        display_index: usize,
        push_edge: Edge,
        target_id: &DeviceId,
    ) -> MonitorEdgeTargetOverlap {
        const STRICT_OVERLAP_EPSILON_MM: f32 = 1.0;

        let (Some(from), Some(target)) = (self.devices.get(from_id), self.devices.get(target_id))
        else {
            return MonitorEdgeTargetOverlap::AlwaysConnected;
        };
        let monitors = from.monitors();
        if monitors.len() < 2 {
            return MonitorEdgeTargetOverlap::AlwaysConnected;
        }
        if self.portal_slot(from_id, target_id).is_some()
            || self.portal_slot(target_id, from_id).is_some()
        {
            return MonitorEdgeTargetOverlap::AlwaysConnected;
        }
        let Some(cur_mon) = monitors.get(display_index) else {
            return MonitorEdgeTargetOverlap::AlwaysConnected;
        };

        let opposing_edge = push_edge.opposite();

        let monitor_overlap = |m: &unbezel_proto::MonitorRect| -> Option<f32> {
            if !monitor_on_outer_edge(from, m, push_edge) {
                return None;
            }
            let (ml, mt, mr, mb) = monitor_bounds_mm(from, m);
            let (m_start, m_end) = if push_edge.is_horizontal_crossing() {
                (mt, mb)
            } else {
                (ml, mr)
            };
            Some(target_opposing_edge_max_overlap_mm(
                target,
                opposing_edge,
                m_start,
                m_end,
            ))
        };

        let cur_overlap = monitor_overlap(cur_mon);
        if monitors
            .iter()
            .any(|m| monitor_overlap(m).is_some_and(|ov| ov > STRICT_OVERLAP_EPSILON_MM))
        {
            return MonitorEdgeTargetOverlap::Matched(
                cur_overlap.is_some_and(|ov| ov > STRICT_OVERLAP_EPSILON_MM),
            );
        }
        if monitors
            .iter()
            .any(|m| monitor_overlap(m).is_some_and(|ov| ov >= -SEAM_EPSILON_MM))
        {
            return MonitorEdgeTargetOverlap::Matched(
                cur_overlap.is_some_and(|ov| ov >= -SEAM_EPSILON_MM),
            );
        }
        MonitorEdgeTargetOverlap::NoMonitorOverlaps
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MonitorEdgeTargetOverlap {
    AlwaysConnected,
    Matched(bool),
    NoMonitorOverlaps,
}

fn target_opposing_edge_max_overlap_mm(
    target: &PlacedDevice,
    opposing_edge: Edge,
    m_start: f32,
    m_end: f32,
) -> f32 {
    let target_monitors = target.monitors();
    if target_monitors.len() >= 2 {
        let mut best: Option<f32> = None;
        for tm in target_monitors {
            if !monitor_on_outer_edge(target, tm, opposing_edge) {
                continue;
            }
            let (tl, tt, tr, tb) = monitor_bounds_mm(target, tm);
            let (t_start, t_end) = if opposing_edge.is_horizontal_crossing() {
                (tt, tb)
            } else {
                (tl, tr)
            };
            let ov = m_end.min(t_end) - m_start.max(t_start);
            best = Some(best.map_or(ov, |b| b.max(ov)));
        }
        if let Some(best_ov) = best {
            return best_ov;
        }
    }
    let (t_start, t_end) = if opposing_edge.is_horizontal_crossing() {
        (target.top_mm(), target.bottom_mm())
    } else {
        (target.left_mm(), target.right_mm())
    };
    m_end.min(t_end) - m_start.max(t_start)
}

fn monitor_bounds_mm(dev: &PlacedDevice, m: &unbezel_proto::MonitorRect) -> (f32, f32, f32, f32) {
    let px_per_mm_x = dev.info.display.px_per_mm_x();
    let px_per_mm_y = dev.info.display.px_per_mm_y();
    let left = dev.origin_x_mm + m.x as f32 / px_per_mm_x;
    let top = dev.origin_y_mm + m.y as f32 / px_per_mm_y;
    let right = dev.origin_x_mm + m.x.saturating_add(m.width) as f32 / px_per_mm_x;
    let bottom = dev.origin_y_mm + m.y.saturating_add(m.height) as f32 / px_per_mm_y;
    (left, top, right, bottom)
}

fn monitor_on_outer_edge(
    dev: &PlacedDevice,
    m: &unbezel_proto::MonitorRect,
    push_edge: Edge,
) -> bool {
    if m.width == 0 || m.height == 0 {
        return false;
    }
    match push_edge {
        Edge::Left => (m.x as f32) <= MONITOR_SEAM_EPSILON_PX,
        Edge::Right => {
            (dev.info.display.pixel_width as f32 - m.x.saturating_add(m.width) as f32).abs()
                <= MONITOR_SEAM_EPSILON_PX
        }
        Edge::Top => (m.y as f32) <= MONITOR_SEAM_EPSILON_PX,
        Edge::Bottom => {
            (dev.info.display.pixel_height as f32 - m.y.saturating_add(m.height) as f32).abs()
                <= MONITOR_SEAM_EPSILON_PX
        }
    }
}

fn seam_gap_mm(a: &PlacedDevice, b: &PlacedDevice, exit_edge: Edge) -> f32 {
    match exit_edge {
        Edge::Right => (b.left_mm() - a.right_mm()).abs(),
        Edge::Left => (a.left_mm() - b.right_mm()).abs(),
        Edge::Bottom => (b.top_mm() - a.bottom_mm()).abs(),
        Edge::Top => (a.top_mm() - b.bottom_mm()).abs(),
    }
}

/// Signed gap strictly beyond `a`'s `exit_edge` toward `b` (positive when `b` sits beyond `a`).
fn directed_gap_mm(a: &PlacedDevice, b: &PlacedDevice, exit_edge: Edge) -> f32 {
    match exit_edge {
        Edge::Right => b.left_mm() - a.right_mm(),
        Edge::Left => a.left_mm() - b.right_mm(),
        Edge::Bottom => b.top_mm() - a.bottom_mm(),
        Edge::Top => a.top_mm() - b.bottom_mm(),
    }
}

fn advances_along_edge(cur: &PlacedDevice, next: &PlacedDevice, exit_edge: Edge) -> bool {
    match exit_edge {
        Edge::Right => next.right_mm() > cur.right_mm() + f32::EPSILON,
        Edge::Left => next.left_mm() < cur.left_mm() - f32::EPSILON,
        Edge::Bottom => next.bottom_mm() > cur.bottom_mm() + f32::EPSILON,
        Edge::Top => next.top_mm() < cur.top_mm() - f32::EPSILON,
    }
}

fn covers_perp_coord(candidate: &PlacedDevice, exit_edge: Edge, gx_mm: f32, gy_mm: f32) -> bool {
    if exit_edge.is_horizontal_crossing() {
        gy_mm >= candidate.top_mm() - SEAM_EPSILON_MM
            && gy_mm <= candidate.bottom_mm() + SEAM_EPSILON_MM
    } else {
        gx_mm >= candidate.left_mm() - SEAM_EPSILON_MM
            && gx_mm <= candidate.right_mm() + SEAM_EPSILON_MM
    }
}

fn perp_spans_overlap(a: &PlacedDevice, b: &PlacedDevice, exit_edge: Edge) -> bool {
    if exit_edge.is_horizontal_crossing() {
        a.bottom_mm().min(b.bottom_mm()) - a.top_mm().max(b.top_mm()) >= -SEAM_EPSILON_MM
    } else {
        a.right_mm().min(b.right_mm()) - a.left_mm().max(b.left_mm()) >= -SEAM_EPSILON_MM
    }
}

fn perp_span_distance(candidate: &PlacedDevice, exit_edge: Edge, gx_mm: f32, gy_mm: f32) -> f32 {
    if exit_edge.is_horizontal_crossing() {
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
    }
}

fn monitor_rect_containing(device: &PlacedDevice, x_px: f32, y_px: f32) -> (f32, f32, f32, f32) {
    if let Some(m) = device
        .monitors()
        .iter()
        .find(|m| m.contains(x_px, y_px))
        .or_else(|| device.monitors().first())
    {
        (m.x as f32, m.y as f32, m.width as f32, m.height as f32)
    } else {
        (
            0.0,
            0.0,
            device.info.display.pixel_width as f32,
            device.info.display.pixel_height as f32,
        )
    }
}

fn build_portal_crossing_match(
    candidate: &PlacedDevice,
    exit_edge: Edge,
    local_frac: f32,
) -> CrossingMatch {
    let frac = if local_frac.is_finite() {
        local_frac.clamp(0.0, 1.0)
    } else {
        0.5
    };
    let gx_mm = candidate.left_mm() + frac * candidate.info.display.physical_width_mm;
    let gy_mm = candidate.top_mm() + frac * candidate.info.display.physical_height_mm;
    if let Some(matched) = build_crossing_match(candidate, exit_edge, gx_mm, gy_mm) {
        return matched;
    }
    // Fallback for multi-monitor cutouts: land safely at primary center.
    let (cx, cy) = candidate.primary_center();
    let (mx, my) = candidate.pixel_to_global_mm(cx, cy);
    CrossingMatch {
        target_device: candidate.info.id.clone(),
        entry_edge: exit_edge.opposite(),
        entry_x_mm: mx,
        entry_y_mm: my,
        entry_x_px: cx,
        entry_y_px: cy,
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

        // MonitorEdgeKind & monitor_edge_has_adjacent agree with OS multi-monitor topology.
        assert_eq!(
            classify_monitor_edge(&monitors, 1, Edge::Left, 0.5),
            MonitorEdgeKind::OsInternal { neighbor_monitor: 0 }
        );
        assert_eq!(
            classify_monitor_edge(&monitors, 0, Edge::Right, 0.75),
            MonitorEdgeKind::OsInternal { neighbor_monitor: 1 }
        );
        assert_eq!(
            classify_monitor_edge(&monitors, 0, Edge::Right, 0.05),
            MonitorEdgeKind::OsOuter
        );
        assert_eq!(
            classify_monitor_edge(&monitors, 1, Edge::Right, 0.5),
            MonitorEdgeKind::OsOuter
        );
        assert!(monitor_edge_has_adjacent(&monitors, 1, Edge::Left));
        assert!(monitor_edge_has_adjacent(&monitors, 0, Edge::Right));
        assert!(!monitor_edge_has_adjacent(&monitors, 0, Edge::Left));
        assert!(!monitor_edge_has_adjacent(&monitors, 1, Edge::Right));
        assert!(!monitor_edge_has_adjacent(&monitors, 1, Edge::Top));

        // Diagonally corner-kissing monitors must NOT mark edges as occupied.
        let diag = vec![
            unbezel_proto::MonitorRect { x: 0, y: 0, width: 1920, height: 1080 },
            unbezel_proto::MonitorRect { x: 1920, y: 1080, width: 1920, height: 1080 },
        ];
        assert!(!monitor_edge_has_adjacent(&diag, 0, Edge::Right));
        assert!(!monitor_edge_has_adjacent(&diag, 1, Edge::Left));
    }

    #[test]
    fn proportional_edge_portal_slots_split_shared_edge_without_mm_overlap_rejection() {
        let mut layout = SpaceLayout::new();
        let local = win_27_4k();
        let peer_b = mac_14_retina();
        let peer_c = DeviceInfo::new(
            DeviceId::new("mini"),
            "Mac mini",
            Platform::MacOs,
            DeviceRole::Control,
            DisplaySpec::from_diagonal_inches(2560, 1440, 27.0, 1.0),
            DeviceCapabilities::desktop_full(),
        );
        // Intentionally give peer_b and peer_c identical overlapping physical coords — portal slots
        // must still bind and route accurately without overlap rejection.
        layout.add_device(PlacedDevice::new(local.clone(), 0.0, 0.0)).unwrap();
        layout.add_device(PlacedDevice::new(peer_b.clone(), -400.0, 0.0)).unwrap();
        layout.add_device(PlacedDevice::new(peer_c.clone(), -400.0, 0.0)).unwrap();

        // Invalid slots (empty / NaN / self-binding) are rejected.
        assert_eq!(
            layout.set_portal_slot(&local.id, &peer_b.id, PortalSlot { edge: Edge::Left, start_ratio: 0.5, end_ratio: 0.5 }),
            Err(CoreError::InvalidPortalSlot(peer_b.id.clone()))
        );
        assert_eq!(
            layout.set_portal_slot(&local.id, &local.id, PortalSlot::full(Edge::Left)),
            Err(CoreError::InvalidPortalSlot(local.id.clone()))
        );

        // Out-of-range finite ratios clamp cleanly to 0.0..=1.0.
        let top = layout
            .set_portal_slot(&local.id, &peer_b.id, PortalSlot { edge: Edge::Left, start_ratio: -0.25, end_ratio: 0.5 })
            .unwrap();
        assert_eq!(top, PortalSlot { edge: Edge::Left, start_ratio: 0.0, end_ratio: 0.5 });
        let bottom = layout
            .set_portal_slot(&local.id, &peer_c.id, PortalSlot { edge: Edge::Left, start_ratio: 0.5, end_ratio: 1.4 })
            .unwrap();
        assert_eq!(bottom, PortalSlot { edge: Edge::Left, start_ratio: 0.5, end_ratio: 1.0 });

        // Top half (y = 25% of 2160 = 540) routes to peer_b with [0.0, 0.5].
        let (m_top, slot_top) = layout
            .find_portal_crossing(&local.id, Edge::Left, 0.0, 540.0, |_| true)
            .expect("top segment matches peer_b");
        assert_eq!(m_top.target_device, peer_b.id);
        assert_eq!(slot_top, top);

        // Bottom half (y = 75% of 2160 = 1620) routes to peer_c with [0.5, 1.0].
        let (m_bot, slot_bot) = layout
            .find_portal_crossing(&local.id, Edge::Left, 0.0, 1620.0, |_| true)
            .expect("bottom segment matches peer_c");
        assert_eq!(m_bot.target_device, peer_c.id);
        assert_eq!(slot_bot, bottom);

        // Opposite edge (Right) has no portal slots -> None.
        assert!(layout.find_portal_crossing(&local.id, Edge::Right, 3839.0, 540.0, |_| true).is_none());

        // Gap between [0.0, 0.4] and [0.6, 1.0]: hitting 0.5 returns None.
        layout.set_portal_slot(&local.id, &peer_b.id, PortalSlot { edge: Edge::Left, start_ratio: 0.0, end_ratio: 0.4 }).unwrap();
        layout.set_portal_slot(&local.id, &peer_c.id, PortalSlot { edge: Edge::Left, start_ratio: 0.6, end_ratio: 1.0 }).unwrap();
        assert!(layout.find_portal_crossing(&local.id, Edge::Left, 0.0, 1080.0, |_| true).is_none());

        // Even redistribution restores contiguous [0.0, 0.5] and [0.5, 1.0].
        let redistributed = layout.redistribute_portal_slots_evenly(&local.id, Edge::Left);
        assert_eq!(redistributed.len(), 2);
        assert_eq!(redistributed[0].1.start_ratio, 0.0);
        assert_eq!(redistributed[0].1.end_ratio, 0.5);
        assert_eq!(redistributed[1].1.start_ratio, 0.5);
        assert_eq!(redistributed[1].1.end_ratio, 1.0);
    }

    #[test]
    fn chain_offline_and_absent_bridge_collapse_keeps_far_peer_reachable() {
        let make_dev = |id: &str| {
            DeviceInfo::new(
                DeviceId::new(id),
                id,
                Platform::Windows,
                DeviceRole::Control,
                DisplaySpec::from_diagonal_inches(1920, 1080, 24.0, 1.0),
                DeviceCapabilities::desktop_full(),
            )
        };
        let local = make_dev("local");
        let a = make_dev("a");
        let b = make_dev("b");
        let c = make_dev("c");

        let mut layout = SpaceLayout::new();
        layout.add_device(PlacedDevice::new(local.clone(), 0.0, 0.0)).unwrap();
        layout.place_relative(a.clone(), &local.id, Edge::Right, Alignment::Center).unwrap();
        layout.place_relative(b.clone(), &a.id, Edge::Right, Alignment::Center).unwrap();
        layout.place_relative(c.clone(), &b.id, Edge::Right, Alignment::Center).unwrap();

        // 1. All online: local -> a directly (never skips online a).
        let hit_a = layout
            .find_crossing_with_bridge(&local.id, Edge::Right, 1919.0, 540.0, |_| true)
            .expect("hits a");
        assert_eq!(hit_a.target_device, a.id);

        // 2. Intermediate node `a` offline: local transparently bridges across `a` to `b`!
        let hit_b = layout
            .find_crossing_with_bridge(&local.id, Edge::Right, 1919.0, 540.0, |id| *id != a.id)
            .expect("bridges across offline a to b");
        assert_eq!(hit_b.target_device, b.id);
        assert_eq!(hit_b.entry_edge, Edge::Left);

        // Reverse direction from `b` bridges back across offline `a` to `local`!
        let back_local = layout
            .find_crossing_with_bridge(&b.id, Edge::Left, 0.0, 540.0, |id| *id != a.id)
            .expect("b bridges back across offline a to local");
        assert_eq!(back_local.target_device, local.id);
        assert_eq!(back_local.entry_edge, Edge::Right);

        // 3. Multi-hop: BOTH `a` and `b` offline -> bridges all the way to `c`!
        let hit_c = layout
            .find_crossing_with_bridge(&local.id, Edge::Right, 1919.0, 540.0, |id| {
                *id != a.id && *id != b.id
            })
            .expect("bridges across offline a & b to c");
        assert_eq!(hit_c.target_device, c.id);

        // 4. Intermediate node `a` asleep -> standard `find_crossing` bridges to `b`!
        layout.set_screen_asleep(&a.id, true);
        let hit_b_asleep = layout
            .find_crossing(&local.id, Edge::Right, 1919.0, 540.0)
            .expect("bridges across asleep a to b");
        assert_eq!(hit_b_asleep.target_device, b.id);
        layout.set_screen_asleep(&a.id, false);

        // 5. Intermediate node `a` completely removed (absent from layout) -> gap collapse bridges to `b`!
        layout.remove_device(&a.id);
        let hit_b_absent = layout
            .find_crossing(&local.id, Edge::Right, 1919.0, 540.0)
            .expect("bridges across absent a to b");
        assert_eq!(hit_b_absent.target_device, b.id);
        let back_from_b_absent = layout
            .find_crossing(&b.id, Edge::Left, 0.0, 540.0)
            .expect("b bridges back across absent a to local");
        assert_eq!(back_from_b_absent.target_device, local.id);
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn multi_monitor_entry_and_return_edge_respect_2d_physical_mm_alignment() {
        use unbezel_proto::MonitorRect;

        // Narrow MacBook [0..344.24mm] docked above the LEFT monitor of a wide dual-monitor Windows
        // desktop [0..1194mm] (Monitor 0: [0..597mm], Monitor 1: [597..1194mm]).
        let mac_display = DisplaySpec {
            pixel_width: 1512,
            pixel_height: 982,
            physical_width_mm: 344.24,
            physical_height_mm: 222.52,
            scale_factor: 2.0,
        };
        let win_display = DisplaySpec {
            pixel_width: 5120,
            pixel_height: 1440,
            physical_width_mm: 1194.0,
            physical_height_mm: 336.0,
            scale_factor: 1.0,
        };
        let mac = DeviceInfo::new(
            DeviceId::new("mac"),
            "Mac",
            Platform::MacOs,
            DeviceRole::Control,
            mac_display,
            DeviceCapabilities::desktop_full(),
        );
        let win = DeviceInfo::new(
            DeviceId::new("win"),
            "Win",
            Platform::Windows,
            DeviceRole::Control,
            win_display,
            DeviceCapabilities::desktop_full(),
        );
        let win_monitors = vec![
            MonitorRect {
                x: 0,
                y: 0,
                width: 2560,
                height: 1440,
            },
            MonitorRect {
                x: 2560,
                y: 0,
                width: 2560,
                height: 1440,
            },
        ];

        let mut layout = SpaceLayout::new();
        layout
            .add_device(PlacedDevice::new(mac.clone(), 0.0, 0.0))
            .unwrap();
        layout
            .add_device(PlacedDevice::new(
                win.clone(),
                0.0,
                mac_display.physical_height_mm,
            ))
            .unwrap();
        layout
            .update_desktop(&win.id, win_display, win_monitors.clone())
            .unwrap();

        // 1. Sliding Bottom from BOTH left (x=150) and right (x=1400, frac=0.93) halves of Mac
        //    projects inside [0..344.24mm] < 597mm -> MUST enter Win Monitor 0 (never Monitor 1).
        assert_eq!(
            layout.select_entry_monitor_index_from(
                &mac.id,
                &win.id,
                Edge::Bottom,
                (150.0, 981.0),
                0.1
            ),
            0
        );
        assert_eq!(
            layout.select_entry_monitor_index_from(
                &mac.id,
                &win.id,
                Edge::Bottom,
                (1400.0, 981.0),
                0.93
            ),
            0
        );

        // 2. Return edge Top: Monitor 0 ([0..597mm]) connects to Mac ([0..344.24mm]),
        //    while Monitor 1 ([597..1194mm]) does NOT connect to Mac!
        assert!(layout.monitor_edge_connects_to_target(&win.id, 0, Edge::Top, &mac.id));
        assert!(!layout.monitor_edge_connects_to_target(&win.id, 1, Edge::Top, &mac.id));

        // 3. Exact flush boundary: Mac [0..597mm] flush with Monitor 0's right edge must NOT connect
        //    Monitor 1 (0 mm overlap).
        let mut flush_mac = mac.clone();
        flush_mac.display.physical_width_mm = 597.0;
        layout
            .update_device_display(&mac.id, flush_mac.display)
            .unwrap();
        assert!(layout.monitor_edge_connects_to_target(&win.id, 0, Edge::Top, &mac.id));
        assert!(!layout.monitor_edge_connects_to_target(&win.id, 1, Edge::Top, &mac.id));

        // 4. Mac centered straddling the seam [425..769.24mm]: left half enters Monitor 0,
        //    right half enters Monitor 1, and BOTH monitors connect back to Mac on Top.
        layout.update_device_display(&mac.id, mac_display).unwrap();
        layout.set_device_position(&mac.id, 425.0, 0.0).unwrap();
        assert_eq!(
            layout.select_entry_monitor_index_from(
                &mac.id,
                &win.id,
                Edge::Bottom,
                (150.0, 981.0),
                0.1
            ),
            0
        );
        assert_eq!(
            layout.select_entry_monitor_index_from(
                &mac.id,
                &win.id,
                Edge::Bottom,
                (1350.0, 981.0),
                0.89
            ),
            1
        );
        assert!(layout.monitor_edge_connects_to_target(&win.id, 0, Edge::Top, &mac.id));
        assert!(layout.monitor_edge_connects_to_target(&win.id, 1, Edge::Top, &mac.id));

        // 5. Mac docked above Monitor 1 only [850..1194.24mm]: enters Monitor 1 from anywhere on Mac,
        //    and ONLY Monitor 1 connects back on Top.
        layout.set_device_position(&mac.id, 850.0, 0.0).unwrap();
        assert_eq!(
            layout.select_entry_monitor_index_from(
                &mac.id,
                &win.id,
                Edge::Bottom,
                (100.0, 981.0),
                0.07
            ),
            1
        );
        assert!(!layout.monitor_edge_connects_to_target(&win.id, 0, Edge::Top, &mac.id));
        assert!(layout.monitor_edge_connects_to_target(&win.id, 1, Edge::Top, &mac.id));

        // 6. PortalSlot binding falls back to proportional entry and preserves full-edge return.
        layout.set_device_position(&mac.id, 0.0, 0.0).unwrap();
        layout
            .set_portal_slot(&mac.id, &win.id, PortalSlot::full(Edge::Bottom))
            .unwrap();
        assert_eq!(
            layout.select_entry_monitor_index_from(
                &mac.id,
                &win.id,
                Edge::Bottom,
                (1400.0, 981.0),
                0.93
            ),
            1
        );
        assert!(layout.monitor_edge_connects_to_target(&win.id, 1, Edge::Top, &mac.id));

        // 7. Anti-trap safety fallback: when NO monitor overlaps Mac (e.g. manual entry while Mac
        //    is completely off to the left at [-600..-255.76mm]), return stays allowed on both,
        //    whereas strict chaining rejects both monitors so a disconnected monitor stays solid.
        layout.remove_portal_slot(&mac.id, &win.id);
        layout.set_device_position(&mac.id, -600.0, 0.0).unwrap();
        assert!(layout.monitor_edge_connects_to_target(&win.id, 0, Edge::Top, &mac.id));
        assert!(layout.monitor_edge_connects_to_target(&win.id, 1, Edge::Top, &mac.id));
        assert!(!layout.monitor_edge_connects_for_chain(&win.id, 0, Edge::Top, &mac.id));
        assert!(!layout.monitor_edge_connects_for_chain(&win.id, 1, Edge::Top, &mac.id));

        // 8. L-shaped multi-monitor target: parent has a tall left monitor touching Bottom and a
        //    shorter top-aligned right monitor with an empty cutout at Bottom. Child below parent
        //    must only connect on Top from its left monitor (NOT into parent's empty cutout).
        let l_parent_display = DisplaySpec {
            pixel_width: 5120,
            pixel_height: 1440,
            physical_width_mm: 1194.0,
            physical_height_mm: 336.0,
            scale_factor: 1.0,
        };
        let l_parent = DeviceInfo::new(
            DeviceId::new("l-parent"),
            "LParent",
            Platform::Windows,
            DeviceRole::Control,
            l_parent_display,
            DeviceCapabilities::desktop_full(),
        );
        let mut l_layout = SpaceLayout::new();
        l_layout
            .add_device(PlacedDevice::new(l_parent.clone(), 0.0, 0.0))
            .unwrap();
        l_layout
            .update_desktop(
                &l_parent.id,
                l_parent_display,
                vec![
                    MonitorRect {
                        x: 0,
                        y: 0,
                        width: 2560,
                        height: 1440,
                    },
                    MonitorRect {
                        x: 2560,
                        y: 0,
                        width: 2560,
                        height: 720,
                    },
                ],
            )
            .unwrap();
        l_layout
            .add_device(PlacedDevice::new(
                win.clone(),
                0.0,
                l_parent_display.physical_height_mm,
            ))
            .unwrap();
        l_layout
            .update_desktop(&win.id, win_display, win_monitors)
            .unwrap();
        assert!(l_layout.monitor_edge_connects_to_target(&win.id, 0, Edge::Top, &l_parent.id));
        assert!(!l_layout.monitor_edge_connects_to_target(&win.id, 1, Edge::Top, &l_parent.id));
    }
}
