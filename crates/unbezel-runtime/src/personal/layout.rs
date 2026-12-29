//! Replicated positions use a fixed space origin. The only conversion to the
//! local device's frame happens when projecting the current online screens.
use super::{PersonalSpace, Result, Roster, State, encode, sign};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use unbezel_core::SEAM_EPSILON_MM;
use unbezel_proto::{DeviceInfo, Edge, EdgePortalSlot, Platform};
use unbezel_transport::NodeIdentity;

pub(crate) type Point = (f32, f32);

// DeviceInfo currently describes one logical desktop (including a virtual
// desktop spanning monitors). Keep the display ID distinct from admission.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub(crate) struct ScreenId {
    pub member: String,
    pub display: u32,
}

impl ScreenId {
    pub(crate) fn desktop(member: String) -> Self {
        Self { member, display: 0 }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Body {
    space: String,
    screen: ScreenId,
    admission: String,
    writer: String,
    writer_admission: String,
    manual: bool,
    counter: u64,
    // Integral micrometres keep the signed representation independent of
    // floating point formatting and rounding on different platforms.
    origin: [i64; 2],
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Position {
    body: Body,
    signature: String,
}

impl Position {
    fn current(&self, roster: &Roster) -> bool {
        let b = &self.body;
        roster.space.as_ref() == Some(&b.space)
            && roster
                .members
                .get(&b.screen.member)
                .is_some_and(|m| m.admission == b.admission)
            && roster
                .members
                .get(&b.writer)
                .is_some_and(|m| m.admission == b.writer_admission)
    }

    fn version(&self) -> (bool, u64, &str) {
        (self.body.manual, self.body.counter, &self.body.writer)
    }

    fn xy(&self) -> Point {
        let [x, y] = self.body.origin;
        (x as f32 / 1000., y as f32 / 1000.)
    }
}

fn signing_bytes(body: &Body) -> Result<Vec<u8>> {
    encode(&("unbezel/screen-position/v1", body))
}

/// Persisted state of a proportional edge portal slot in `PersonalSpace`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum PortalSlotRecordState {
    Missing,
    Cleared,
    Bound(EdgePortalSlot),
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub(crate) struct PortalSlotKey {
    pub host: String,
    pub target: String,
}

/// Deterministic integer-scaled proportional portal slot (`0..=10_000` => `0.0..=1.0`)
/// persisted in `personal-space-v1.json` with `#[serde(default)]` for backward compatibility.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct StoredPortalSlot {
    pub edge: Edge,
    pub start_ten_thousandths: u16,
    pub end_ten_thousandths: u16,
}

impl Default for StoredPortalSlot {
    fn default() -> Self {
        Self {
            edge: Edge::Right,
            start_ten_thousandths: 0,
            end_ten_thousandths: 10_000,
        }
    }
}

impl StoredPortalSlot {
    pub(crate) fn from_slot(slot: EdgePortalSlot) -> Option<Self> {
        let norm = slot.normalized()?;
        let start = (norm.start_ratio * 10_000.0).round().clamp(0.0, 10_000.0) as u16;
        let end = (norm.end_ratio * 10_000.0).round().clamp(0.0, 10_000.0) as u16;
        if end <= start || end > 10_000 {
            return None;
        }
        Some(Self {
            edge: norm.edge,
            start_ten_thousandths: start,
            end_ten_thousandths: end,
        })
    }

    pub(crate) fn to_slot(self) -> Option<EdgePortalSlot> {
        if self.end_ten_thousandths <= self.start_ten_thousandths
            || self.end_ten_thousandths > 10_000
        {
            return None;
        }
        EdgePortalSlot::new(
            self.edge,
            f32::from(self.start_ten_thousandths) / 10_000.0,
            f32::from(self.end_ten_thousandths) / 10_000.0,
        )
    }

    fn cmp_key(self) -> (u8, u16, u16) {
        let edge_ord = match self.edge {
            Edge::Left => 0,
            Edge::Right => 1,
            Edge::Top => 2,
            Edge::Bottom => 3,
        };
        (edge_ord, self.start_ten_thousandths, self.end_ten_thousandths)
    }
}

/// Last-writer-wins persisted proportional edge portal slot binding (with `None` tombstone
/// for deletions) replicated across Personal Space devices.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct PortalSlotRecord {
    pub host: String,
    pub target: String,
    pub updated_at_ms: u64,
    pub slot: Option<StoredPortalSlot>,
}

impl PortalSlotRecord {
    fn key(&self) -> PortalSlotKey {
        PortalSlotKey {
            host: self.host.clone(),
            target: self.target.clone(),
        }
    }

    fn version(&self) -> (u64, bool, Option<(u8, u16, u16)>) {
        (
            self.updated_at_ms,
            self.slot.is_some(),
            self.slot.map(StoredPortalSlot::cmp_key),
        )
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct Layout {
    pub clock: u64,
    pub positions: BTreeMap<ScreenId, Position>,
    pub portal_slots: BTreeMap<PortalSlotKey, PortalSlotRecord>,
}

impl Layout {
    pub(super) fn merge(&mut self, roster: &Roster, incoming: Vec<Position>) -> Result<()> {
        for pos in incoming {
            let b = &pos.body;
            if !pos.current(roster) || self.positions.get(&b.screen) == Some(&pos) {
                continue;
            }
            if b.counter == 0
                || b.counter == u64::MAX
                || b.screen.display >= 32
                || b.origin.iter().any(|v| v.unsigned_abs() > 1_000_000_000)
            {
                return Err("屏幕位置或版本无效".into());
            }
            roster.members[&b.writer]
                .device
                .verify(&signing_bytes(b)?, &pos.signature)?;
            self.clock = self.clock.max(b.counter);
            // In a duplicated restore of one identity two operations may even
            // have the same writer and counter. Keep a deterministic final tie.
            if self
                .positions
                .get(&b.screen)
                .is_none_or(|old| (pos.version(), b.origin) > (old.version(), old.body.origin))
            {
                self.positions.insert(b.screen.clone(), pos);
            }
        }
        Ok(())
    }

    pub(super) fn merge_portal_slots(
        &mut self,
        roster: &Roster,
        incoming: Vec<PortalSlotRecord>,
    ) -> Result<()> {
        for rec in incoming {
            if rec.host.is_empty()
                || rec.target.is_empty()
                || rec.host == rec.target
                || rec.updated_at_ms == 0
                || !roster.members.contains_key(&rec.host)
                || !roster.members.contains_key(&rec.target)
            {
                continue;
            }
            if let Some(slot) = rec.slot
                && slot.to_slot().is_none()
            {
                return Err("门户边段比例无效".into());
            }
            let key = rec.key();
            if self
                .portal_slots
                .get(&key)
                .is_none_or(|old| rec.version() > old.version())
            {
                self.portal_slots.insert(key, rec);
            }
        }
        Ok(())
    }

    pub(super) fn reconcile(
        &mut self,
        roster: &Roster,
        owner: &str,
        key: &NodeIdentity,
    ) -> Result<()> {
        if !roster.members.contains_key(owner) {
            *self = Self::default();
            return Ok(());
        }
        // A known position of a remaining screen survives the departure of
        // its editor. New messages from the retired credential cannot write.
        let mut retained = vec![];
        self.positions.retain(|id, p| {
            if p.current(roster) {
                return true;
            }
            if roster
                .members
                .get(&id.member)
                .is_some_and(|m| m.admission == p.body.admission)
                && roster.space.as_ref() == Some(&p.body.space)
            {
                retained.push((id.clone(), p.xy(), p.body.manual));
            }
            false
        });
        for (id, xy, manual) in retained {
            self.write(roster, key, id, xy, manual)?;
        }
        self.portal_slots.retain(|k, _| {
            roster.members.contains_key(&k.host) && roster.members.contains_key(&k.target)
        });
        Ok(())
    }

    fn write(
        &mut self,
        roster: &Roster,
        key: &NodeIdentity,
        screen: ScreenId,
        xy: Point,
        manual: bool,
    ) -> Result<()> {
        if !xy.0.is_finite() || !xy.1.is_finite() || xy.0.abs().max(xy.1.abs()) > 1_000_000. {
            return Err("屏幕位置超出范围".into());
        }
        let writer = key.fingerprint().full_hex();
        let counter = self
            .clock
            .checked_add(1)
            .filter(|n| *n < u64::MAX)
            .ok_or("布局计数已满")?;
        let body = Body {
            space: roster.space.clone().ok_or("尚未加入个人空间")?,
            writer_admission: roster
                .members
                .get(&writer)
                .ok_or("本机已退出")?
                .admission
                .clone(),
            admission: roster
                .members
                .get(&screen.member)
                .ok_or("屏幕已移除")?
                .admission
                .clone(),
            writer,
            screen: screen.clone(),
            counter,
            manual,
            origin: [(xy.0 * 1000.).round() as i64, (xy.1 * 1000.).round() as i64],
        };
        let signature = sign(key, &signing_bytes(&body)?)?;
        self.positions.insert(screen, Position { body, signature });
        self.clock = counter;
        Ok(())
    }
}

/// Live geometry comes from authenticated device metrics. No offline rectangle
/// or intermediary's copy of a screen size participates in hit testing.
#[derive(Clone, Debug)]
pub(crate) struct Screen {
    pub id: ScreenId,
    pub size: Point,
    /// A phone or tablet held sideways. Its signed position always describes the
    /// upright screen, so turning it never rewrites the shared layout.
    pub sideways: bool,
}

impl Screen {
    pub(crate) fn new(id: ScreenId, device: &DeviceInfo) -> Self {
        let size = (
            device.display.physical_width_mm,
            device.display.physical_height_mm,
        );
        let handheld = matches!(device.platform, Platform::Android | Platform::Ios);
        Self {
            id,
            size,
            sideways: handheld && size.0 > size.1,
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct Projected {
    pub origin: Point,
    pub blocked: bool,
}

pub(crate) type Projection = BTreeMap<ScreenId, Projected>;

pub(crate) fn overlaps(a: Point, size: Point, b: Point, other: Point) -> bool {
    a.0 + 0.01 < b.0 + other.0
        && b.0 + 0.01 < a.0 + size.0
        && a.1 + 0.01 < b.1 + other.1
        && b.1 + 0.01 < a.1 + size.1
}

/// Slide the centred new span so it keeps up to 5 mm of the shared edge. Sizes come
/// from peers, so this must hold for any length.
fn regrip(start: f32, len: f32, new_len: f32, (from, to): Point) -> f32 {
    let grip = (to - from).min(new_len).clamp(0., 5.);
    (start + (len - new_len) / 2.)
        .min(to - grip)
        .max(from - new_len + grip)
}

/// Turn a rectangle a quarter while keeping the edge it shares with a neighbour,
/// centred where it was as far as that edge allows. A detached one keeps its origin.
fn turn((x, y): Point, (w, h): Point, neighbours: &[(Point, Point)]) -> Point {
    let mut longest = None;
    for &((nx, ny), (nw, nh)) in neighbours {
        let shared_y = (y.max(ny), (y + h).min(ny + nh));
        let shared_x = (x.max(nx), (x + w).min(nx + nw));
        // After the turn the width is `h` and the height is `w`.
        for (gap, shared, vertical_edge, fixed) in [
            (x - (nx + nw), shared_y, true, nx + nw),
            (x + w - nx, shared_y, true, nx - h),
            (y - (ny + nh), shared_x, false, ny + nh),
            (y + h - ny, shared_x, false, ny - w),
        ] {
            let length = shared.1 - shared.0;
            if gap.abs() > SEAM_EPSILON_MM
                || length < -SEAM_EPSILON_MM
                || longest.is_some_and(|(best, _)| length <= best)
            {
                continue;
            }
            let to = if vertical_edge {
                (fixed, regrip(y, h, w, shared))
            } else {
                (regrip(x, w, h, shared), fixed)
            };
            longest = Some((length, to));
        }
    }
    longest.map_or((x, y), |(_, to)| to)
}

impl Layout {
    // Only screens that are not sideways themselves can hold a turned one in
    // place, so every device derives the same result in any order.
    fn neighbours(&self, id: &ScreenId, screens: &[Screen]) -> Vec<(Point, Point)> {
        screens
            .iter()
            .filter(|s| s.id != *id && !s.sideways)
            .filter_map(|s| Some((self.positions.get(&s.id)?.xy(), s.size)))
            .collect()
    }

    /// Where the screen is right now, in the shared frame.
    fn place(&self, screen: &Screen, screens: &[Screen]) -> Option<Point> {
        let xy = self.positions.get(&screen.id)?.xy();
        Some(if screen.sideways {
            let (w, h) = screen.size;
            turn(xy, (h, w), &self.neighbours(&screen.id, screens))
        } else {
            xy
        })
    }

    /// The upright position to sign for a screen the user sees at `xy`.
    fn upright(&self, screen: &Screen, xy: Point, screens: &[Screen]) -> Point {
        if screen.sideways {
            turn(xy, screen.size, &self.neighbours(&screen.id, screens))
        } else {
            xy
        }
    }

    pub(crate) fn project(&self, local: &ScreenId, screens: &[Screen]) -> Projection {
        let Some(anchor) = screens
            .iter()
            .find(|s| s.id == *local)
            .and_then(|s| self.place(s, screens))
        else {
            return Projection::new();
        };
        let mut ordered: Vec<_> = screens
            .iter()
            .filter_map(|s| Some((s, self.positions.get(&s.id)?, self.place(s, screens)?)))
            .collect();
        // Turning a phone may leave no room for it, but never disables another screen.
        ordered.sort_by(|(a, x, _), (b, y, _)| {
            a.sideways
                .cmp(&b.sideways)
                .then_with(|| y.version().cmp(&x.version()))
                .then_with(|| a.id.cmp(&b.id))
        });
        let mut result = Projection::new();
        let mut occupied = vec![];
        for (s, _, xy) in ordered {
            let blocked = occupied
                .iter()
                .any(|&(o, size)| overlaps(xy, s.size, o, size));
            if !blocked {
                occupied.push((xy, s.size));
            }
            result.insert(
                s.id.clone(),
                Projected {
                    origin: (xy.0 - anchor.0, xy.1 - anchor.1),
                    blocked,
                },
            );
        }
        result
    }

    fn vacant(&self, target: &Screen, screens: &[Screen]) -> Point {
        let occupied: Vec<_> = screens
            .iter()
            .filter_map(|s| Some((self.place(s, screens)?, s.size)))
            .collect();
        let (w, h) = target.size;
        for &((x, y), (aw, ah)) in &occupied {
            let cx = x + (aw - w) / 2.;
            let cy = y + (ah - h) / 2.;
            for xy in [(x + aw, cy), (x - w, cy), (cx, y + ah), (cx, y - h)] {
                if !occupied
                    .iter()
                    .any(|&(o, size)| overlaps(xy, target.size, o, size))
                {
                    return xy;
                }
            }
        }
        (0., 0.)
    }
}

impl PersonalSpace {
    pub(crate) fn layout_revision(&self) -> u64 {
        self.state.borrow().layout_revision
    }

    pub(crate) fn project(&self, screens: &[Screen]) -> Projection {
        let state = self.state.borrow();
        if !state.active(&self.owner) {
            return Projection::new();
        }
        state
            .layout
            .project(&ScreenId::desktop(self.owner.clone()), screens)
    }

    pub(crate) fn local_screen(&self) -> ScreenId {
        ScreenId::desktop(self.owner.clone())
    }

    /// Returns the persisted relative `(x_mm, y_mm)` placement of `target_fp` relative to `local`
    /// if both devices already have signed positions in the personal layout.
    pub(crate) fn projected_position_for(
        &self,
        local: &DeviceInfo,
        target_fp: &str,
        target: &DeviceInfo,
    ) -> Option<Point> {
        let fp = target_fp.trim().to_ascii_lowercase();
        if fp.is_empty() || fp == self.owner {
            return None;
        }
        let screens = vec![
            Screen::new(self.local_screen(), local),
            Screen::new(ScreenId::desktop(fp.clone()), target),
        ];
        let proj = self.project(&screens);
        proj.get(&ScreenId::desktop(fp)).map(|p| p.origin)
    }

    /// Persisted state of a proportional edge portal slot record in `PersonalSpace`.
    pub(crate) fn portal_slot_record(
        &self,
        host_fp: &str,
        target_fp: &str,
    ) -> PortalSlotRecordState {
        let state = self.state.borrow();
        if !state.active(&self.owner) {
            return PortalSlotRecordState::Missing;
        }
        let key = PortalSlotKey {
            host: host_fp.trim().to_ascii_lowercase(),
            target: target_fp.trim().to_ascii_lowercase(),
        };
        match state.layout.portal_slots.get(&key) {
            None => PortalSlotRecordState::Missing,
            Some(rec) => match rec.slot.and_then(StoredPortalSlot::to_slot) {
                Some(slot) => PortalSlotRecordState::Bound(slot),
                None => PortalSlotRecordState::Cleared,
            },
        }
    }

    /// Returns the persisted proportional edge portal slot for `(host_fp, target_fp)`, if any.
    pub fn portal_slot(&self, host_fp: &str, target_fp: &str) -> Option<EdgePortalSlot> {
        let state = self.state.borrow();
        if !state.active(&self.owner) {
            return None;
        }
        let key = PortalSlotKey {
            host: host_fp.trim().to_ascii_lowercase(),
            target: target_fp.trim().to_ascii_lowercase(),
        };
        state
            .layout
            .portal_slots
            .get(&key)
            .and_then(|rec| rec.slot)
            .and_then(StoredPortalSlot::to_slot)
    }

    /// Returns all active proportional edge portal slots persisted for `host_fp`.
    pub fn portal_slots_for_host(&self, host_fp: &str) -> Vec<(String, EdgePortalSlot)> {
        let state = self.state.borrow();
        if !state.active(&self.owner) {
            return Vec::new();
        }
        let host = host_fp.trim().to_ascii_lowercase();
        state
            .layout
            .portal_slots
            .iter()
            .filter_map(|(k, rec)| {
                if k.host != host {
                    return None;
                }
                let slot = rec.slot.and_then(StoredPortalSlot::to_slot)?;
                Some((k.target.clone(), slot))
            })
            .collect()
    }

    /// Returns all active persisted `(host_fp, target_fp, EdgePortalSlot)` bindings.
    pub fn all_portal_slots(&self) -> Vec<(String, String, EdgePortalSlot)> {
        let state = self.state.borrow();
        if !state.active(&self.owner) {
            return Vec::new();
        }
        state
            .layout
            .portal_slots
            .iter()
            .filter_map(|(k, rec)| {
                let slot = rec.slot.and_then(StoredPortalSlot::to_slot)?;
                Some((k.host.clone(), k.target.clone(), slot))
            })
            .collect()
    }

    /// Returns the highest timestamp across all persisted portal slot records (`0` if none).
    pub fn portal_layout_updated_at_ms(&self) -> u64 {
        self.state
            .borrow()
            .layout
            .portal_slots
            .values()
            .map(|r| r.updated_at_ms)
            .max()
            .unwrap_or(0)
    }

    /// Atomically persists (via `storage::write_atomic`) a portal slot binding or tombstone.
    pub fn set_portal_slot(
        &self,
        host_fp: &str,
        target_fp: &str,
        slot: Option<EdgePortalSlot>,
        updated_at_ms: u64,
    ) -> Result<()> {
        let host = host_fp.trim().to_ascii_lowercase();
        let target = target_fp.trim().to_ascii_lowercase();
        if host.is_empty() || target.is_empty() || host == target {
            return Err("门户边段的目标设备无效".into());
        }
        let stored = match slot {
            Some(s) => Some(StoredPortalSlot::from_slot(s).ok_or("门户边段比例无效")?),
            None => None,
        };
        let ts = updated_at_ms.max(1);
        self.commit(|state| {
            if !state.active(&self.owner) {
                return Err("尚未加入个人空间".into());
            }
            if !state.roster.members.contains_key(&host)
                || !state.roster.members.contains_key(&target)
            {
                return Err("目标设备不在个人空间中".into());
            }
            let key = PortalSlotKey {
                host: host.clone(),
                target: target.clone(),
            };
            let next_ts = state
                .layout
                .portal_slots
                .get(&key)
                .map_or(ts, |old| ts.max(old.updated_at_ms.saturating_add(1)));
            state.layout.portal_slots.insert(
                key,
                PortalSlotRecord {
                    host,
                    target,
                    updated_at_ms: next_ts,
                    slot: stored,
                },
            );
            Ok(())
        })
    }

    /// Merges remote portal slot bindings `(host_fp, target_fp, Option<EdgePortalSlot>)` using
    /// last-writer-wins timestamps and persists atomically via `storage::write_atomic`.
    pub fn apply_portal_slot_updates(
        &self,
        updates: Vec<(String, String, Option<EdgePortalSlot>)>,
        updated_at_ms: u64,
    ) -> Result<()> {
        let ts = updated_at_ms.max(1);
        let mut records = Vec::with_capacity(updates.len());
        for (host, target, slot) in updates {
            let stored = match slot {
                Some(s) => Some(StoredPortalSlot::from_slot(s).ok_or("门户边段比例无效")?),
                None => None,
            };
            records.push(PortalSlotRecord {
                host: host.trim().to_ascii_lowercase(),
                target: target.trim().to_ascii_lowercase(),
                updated_at_ms: ts,
                slot: stored,
            });
        }
        if records.is_empty() {
            return Ok(());
        }
        self.commit(|state| state.apply_portal_slots(records))
    }

    pub(crate) fn place_screens(
        &self,
        mut screens: Vec<Screen>,
        edit: Option<(ScreenId, Point)>,
    ) -> Result<()> {
        let local = self.local_screen();
        screens.sort_by(|a, b| a.id.cmp(&b.id));
        self.commit(|state| {
            screens.retain(|s| state.allows(&s.id.member));
            if !screens.iter().any(|s| s.id == local) {
                return Err("本机已退出".into());
            }
            let layout = &mut state.layout;
            if let Some((id, delta)) = edit {
                let target = screens
                    .iter()
                    .find(|s| s.id == id)
                    .ok_or("目标屏幕已离线")?;
                let anchor = screens
                    .iter()
                    .find(|s| s.id == local)
                    .and_then(|s| layout.place(s, &screens))
                    .ok_or("本机位置尚未同步")?;
                let xy = (anchor.0 + delta.0, anchor.1 + delta.1);
                if screens.iter().filter(|s| s.id != id).any(|s| {
                    layout
                        .place(s, &screens)
                        .is_some_and(|at| overlaps(xy, target.size, at, s.size))
                }) {
                    return Err("屏幕位置重叠，已保留原位置".into());
                }
                let xy = layout.upright(target, xy, &screens);
                return layout.write(&state.roster, &self.identity, id, xy, true);
            }
            // A new device receives its first position from a peer already
            // on this desk, which can see the other occupied edges.
            if !layout.positions.contains_key(&local)
                && screens.iter().any(|s| layout.positions.contains_key(&s.id))
            {
                return Ok(());
            }
            for screen in &screens {
                if !layout.positions.contains_key(&screen.id) {
                    let xy = layout.vacant(screen, &screens);
                    let xy = layout.upright(screen, xy, &screens);
                    layout.write(&state.roster, &self.identity, screen.id.clone(), xy, false)?;
                }
            }
            Ok(())
        })
    }
}

impl State {
    pub(super) fn apply_positions(&mut self, positions: Vec<Position>) -> Result<()> {
        self.layout.merge(&self.roster, positions)
    }

    pub(super) fn apply_portal_slots(
        &mut self,
        portal_slots: Vec<PortalSlotRecord>,
    ) -> Result<()> {
        self.layout.merge_portal_slots(&self.roster, portal_slots)
    }
}
