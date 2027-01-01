//! Replicated positions use a fixed space origin. The only conversion to the
//! local device's frame happens when projecting the current online screens.
use super::{PersonalSpace, Result, Roster, State, encode, sign};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use unbezel_core::SEAM_EPSILON_MM;
use unbezel_proto::{DeviceInfo, DisplaySpec, MonitorRect, Platform};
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

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct StoredMonitorRect {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

impl From<&MonitorRect> for StoredMonitorRect {
    fn from(m: &MonitorRect) -> Self {
        Self {
            x: m.x,
            y: m.y,
            width: m.width,
            height: m.height,
        }
    }
}

impl From<&StoredMonitorRect> for MonitorRect {
    fn from(m: &StoredMonitorRect) -> Self {
        Self {
            x: m.x,
            y: m.y,
            width: m.width,
            height: m.height,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct GeometryBody {
    space: String,
    screen: ScreenId,
    admission: String,
    counter: u64,
    pixel_width: u32,
    pixel_height: u32,
    width_um: u32,
    height_um: u32,
    scale_milli: u32,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    monitors: Vec<StoredMonitorRect>,
}

/// Signed last-known display metrics and monitor arrangement published by each member
/// for itself, gossiped across the Personal Space so offline and WAN-dormant peers
/// preserve their true physical size without requiring an active session.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Geometry {
    body: GeometryBody,
    signature: String,
}

fn geometry_signing_bytes(body: &GeometryBody) -> Result<Vec<u8>> {
    encode(&("unbezel/screen-geometry/v1", body))
}

impl Geometry {
    fn current(&self, roster: &Roster) -> bool {
        let b = &self.body;
        roster.space.as_ref() == Some(&b.space)
            && roster
                .members
                .get(&b.screen.member)
                .is_some_and(|m| m.admission == b.admission)
    }

    pub(super) fn to_display_and_monitors(&self) -> Option<(DisplaySpec, Vec<MonitorRect>)> {
        let b = &self.body;
        let display = DisplaySpec {
            pixel_width: b.pixel_width,
            pixel_height: b.pixel_height,
            physical_width_mm: b.width_um as f32 / 1000.0,
            physical_height_mm: b.height_um as f32 / 1000.0,
            scale_factor: b.scale_milli as f32 / 1000.0,
        };
        if !display.is_valid() {
            return None;
        }
        let monitors: Vec<MonitorRect> = b.monitors.iter().map(MonitorRect::from).collect();
        if !MonitorRect::valid_layout(&monitors, display) {
            return None;
        }
        Some((display, monitors))
    }

    fn matches_metrics(
        &self,
        pixel_width: u32,
        pixel_height: u32,
        width_um: u32,
        height_um: u32,
        scale_milli: u32,
        monitors: &[StoredMonitorRect],
    ) -> bool {
        let b = &self.body;
        b.pixel_width == pixel_width
            && b.pixel_height == pixel_height
            && b.width_um == width_um
            && b.height_um == height_um
            && b.scale_milli == scale_milli
            && b.monitors == monitors
    }
}

pub(super) type Geometries = BTreeMap<ScreenId, Geometry>;

pub(super) fn merge_geometries(
    geometries: &mut Geometries,
    roster: &Roster,
    incoming: Vec<Geometry>,
) -> Result<()> {
    for geo in incoming {
        let b = &geo.body;
        if !geo.current(roster) || geometries.get(&b.screen) == Some(&geo) {
            continue;
        }
        if b.counter == 0
            || b.counter == u64::MAX
            || b.screen.display >= 32
            || b.monitors.len() > 16
            || b.width_um == 0
            || b.height_um == 0
            || b.width_um > 20_000_000
            || b.height_um > 20_000_000
            || b.scale_milli == 0
            || b.scale_milli > 16_000
            || geo.to_display_and_monitors().is_none()
        {
            return Err("屏幕几何参数无效".into());
        }
        roster.members[&b.screen.member]
            .device
            .verify(&geometry_signing_bytes(b)?, &geo.signature)?;
        if geometries
            .get(&b.screen)
            .is_none_or(|old| b.counter > old.body.counter)
        {
            geometries.insert(b.screen.clone(), geo);
        }
    }
    Ok(())
}

pub(super) fn reconcile_geometries(geometries: &mut Geometries, roster: &Roster, owner: &str) {
    if !roster.members.contains_key(owner) {
        geometries.clear();
        return;
    }
    geometries.retain(|_, g| g.current(roster));
}

pub(super) fn write_local_geometry(
    geometries: &mut Geometries,
    roster: &Roster,
    key: &NodeIdentity,
    display: DisplaySpec,
    monitors: &[MonitorRect],
) -> Result<()> {
    if !display.is_valid() || !MonitorRect::valid_layout(monitors, display) || monitors.len() > 16 {
        return Err("显示器几何参数无效".into());
    }
    let width_um = (display.physical_width_mm * 1000.0).round();
    let height_um = (display.physical_height_mm * 1000.0).round();
    let scale_milli = (display.scale_factor * 1000.0).round();
    if !width_um.is_finite()
        || !height_um.is_finite()
        || !scale_milli.is_finite()
        || width_um < 1.0
        || height_um < 1.0
        || width_um > 20_000_000.0
        || height_um > 20_000_000.0
        || scale_milli < 1.0
        || scale_milli > 16_000.0
    {
        return Err("显示器几何参数超出范围".into());
    }
    let width_um = width_um as u32;
    let height_um = height_um as u32;
    let scale_milli = scale_milli as u32;
    let stored_monitors: Vec<StoredMonitorRect> =
        monitors.iter().map(StoredMonitorRect::from).collect();
    let owner = key.fingerprint().full_hex();
    let screen = ScreenId::desktop(owner.clone());
    let space = roster.space.clone().ok_or("尚未加入个人空间")?;
    let admission = roster
        .members
        .get(&owner)
        .ok_or("本机已退出")?
        .admission
        .clone();
    if let Some(existing) = geometries.get(&screen)
        && existing.body.space == space
        && existing.body.admission == admission
        && existing.matches_metrics(
            display.pixel_width,
            display.pixel_height,
            width_um,
            height_um,
            scale_milli,
            &stored_monitors,
        )
    {
        return Ok(());
    }
    let counter = geometries
        .get(&screen)
        .map_or(1, |g| g.body.counter.saturating_add(1));
    if counter == u64::MAX {
        return Err("几何版本计数已满".into());
    }
    let body = GeometryBody {
        space,
        screen: screen.clone(),
        admission,
        counter,
        pixel_width: display.pixel_width,
        pixel_height: display.pixel_height,
        width_um,
        height_um,
        scale_milli,
        monitors: stored_monitors,
    };
    let signature = sign(key, &geometry_signing_bytes(&body)?)?;
    geometries.insert(screen, Geometry { body, signature });
    Ok(())
}

/// Fallback physical display spec used only for a personal member whose real geometry has not
/// been gossiped yet (e.g. legacy peer before geometry replication).
pub fn default_display_for_platform(platform: Platform) -> DisplaySpec {
    match platform {
        Platform::Android | Platform::Ios => {
            DisplaySpec::from_diagonal_inches(1170, 2532, 6.1, 3.0)
        }
        Platform::MacOs => DisplaySpec::from_diagonal_inches(2880, 1800, 14.2, 2.0),
        Platform::Windows | Platform::Linux => {
            DisplaySpec::from_diagonal_inches(1920, 1080, 24.0, 1.0)
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct Layout {
    pub clock: u64,
    pub positions: BTreeMap<ScreenId, Position>,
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
    pub fn layout_revision(&self) -> u64 {
        self.state.borrow().layout_revision
    }

    pub fn geometry_revision(&self) -> u64 {
        self.state.borrow().geometry_revision
    }

    /// Monotonic tuple tracking roster, layout position, and display geometry revisions.
    pub fn workspace_revision(&self) -> (u64, u64, u64) {
        let s = self.state.borrow();
        (s.revision, s.layout_revision, s.geometry_revision)
    }

    /// Persists and signs this device's current display metrics & multi-monitor layout
    /// so other Personal Space members (including offline or non-relay LAN peers via gossip)
    /// render its true physical dimensions.
    pub fn update_local_geometry(
        &self,
        display: DisplaySpec,
        monitors: &[MonitorRect],
    ) -> Result<()> {
        self.commit(|state| {
            if !state.active(&self.owner) {
                return Ok(());
            }
            write_local_geometry(
                &mut state.geometries,
                &state.roster,
                &self.identity,
                display,
                monitors,
            )
        })
    }

    /// Returns the last signed `(DisplaySpec, Vec<MonitorRect>)` gossiped for `member_fp`, if any.
    pub fn member_geometry(&self, member_fp: &str) -> Option<(DisplaySpec, Vec<MonitorRect>)> {
        let fp = member_fp.trim().to_ascii_lowercase();
        if fp.is_empty() {
            return None;
        }
        let state = self.state.borrow();
        if !state.active(&self.owner) {
            return None;
        }
        state
            .geometries
            .get(&ScreenId::desktop(fp))
            .and_then(Geometry::to_display_and_monitors)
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

    pub(crate) fn has_position(&self, id: &ScreenId) -> bool {
        self.state.borrow().layout.positions.contains_key(id)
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
                    .ok_or("目标屏幕不在个人空间中")?;
                // Ensure the local screen has a deterministic anchor before applying a manual
                // edit (e.g. moving an offline/WAN peer before any live session has run
                // auto-placement), without auto-signing unrelated unplaced peers that may still
                // have guessed fallback dimensions.
                if !layout.positions.contains_key(&local)
                    && let Some(local_screen) = screens.iter().find(|s| s.id == local)
                {
                    let xy = layout.vacant(local_screen, &screens);
                    let xy = layout.upright(local_screen, xy, &screens);
                    layout.write(
                        &state.roster,
                        &self.identity,
                        local_screen.id.clone(),
                        xy,
                        false,
                    )?;
                }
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

    pub(super) fn apply_geometries(&mut self, geometries: Vec<Geometry>) -> Result<()> {
        merge_geometries(&mut self.geometries, &self.roster, geometries)
    }
}
