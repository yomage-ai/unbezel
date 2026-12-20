//! Replicated positions use a fixed space origin. The only conversion to the
//! local device's frame happens when projecting the current online screens.
use super::{PersonalSpace, Result, Roster, State, encode, sign};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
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

impl Layout {
    fn project(&self, local: &ScreenId, screens: &[Screen]) -> Projection {
        let Some(anchor) = self.positions.get(local).map(Position::xy) else {
            return Projection::new();
        };
        let mut ordered: Vec<_> = screens
            .iter()
            .filter_map(|s| Some((s, self.positions.get(&s.id)?)))
            .collect();
        ordered
            .sort_by(|(a, x), (b, y)| y.version().cmp(&x.version()).then_with(|| a.id.cmp(&b.id)));
        let mut result = Projection::new();
        let mut occupied = vec![];
        for (s, p) in ordered {
            let xy = p.xy();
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
            .filter_map(|s| Some((self.positions.get(&s.id)?.xy(), s.size)))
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
                let anchor = layout.positions.get(&local).ok_or("本机位置尚未同步")?.xy();
                let xy = (anchor.0 + delta.0, anchor.1 + delta.1);
                if screens.iter().filter(|s| s.id != id).any(|s| {
                    layout
                        .positions
                        .get(&s.id)
                        .is_some_and(|p| overlaps(xy, target.size, p.xy(), s.size))
                }) {
                    return Err("屏幕位置重叠，已保留原位置".into());
                }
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
}
