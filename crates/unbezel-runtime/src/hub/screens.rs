//! Project a shared personal layout into the live engine. Only currently
//! admitted, crossable peers get geometry. Persistence runs off the input loop.
use super::{DeskHubRuntime, HubNotification};
use crate::personal::{
    PersonalSpace,
    layout::{Point, Screen, ScreenId},
};
use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
};
use tokio::sync::mpsc;
use unbezel_core::EngineInput;
use unbezel_proto::{ControlMessage, DeviceId, DisplaySpec};

struct Job {
    screens: Vec<Screen>,
    edit: Option<(ScreenId, Point)>,
    epoch: u64,
}

pub(super) struct Desk {
    space: PersonalSpace,
    version: u64,
    topology: Arc<AtomicU64>,
    tx: mpsc::UnboundedSender<Job>,
}

impl Desk {
    pub(super) fn start(
        space: PersonalSpace,
        events: mpsc::UnboundedSender<HubNotification>,
    ) -> Self {
        let (tx, mut rx) = mpsc::unbounded_channel::<Job>();
        let topology = Arc::new(AtomicU64::new(0));
        let current = topology.clone();
        let replica = space.clone();
        // Serialize successive releases even when disk flushes are slow.
        tokio::spawn(async move {
            while let Some(job) = rx.recv().await {
                let replica = replica.clone();
                let current = current.clone();
                let manual = job.edit.is_some();
                let result = tokio::task::spawn_blocking(move || {
                    if current.load(Ordering::Acquire) != job.epoch {
                        return if manual {
                            Err("屏幕连接已变化，请重新调整".into())
                        } else {
                            Ok(())
                        };
                    }
                    replica.place_screens(job.screens, job.edit)
                })
                .await
                .unwrap_or_else(|e| Err(e.to_string()));
                if let Err(error) = result {
                    let _ = events.send(HubNotification::Warning(error));
                }
            }
        });
        Self {
            space,
            version: 0,
            topology,
            tx,
        }
    }

    fn submit(&self, screens: Vec<Screen>, edit: Option<(ScreenId, Point)>) {
        let _ = self.tx.send(Job {
            screens,
            edit,
            epoch: self.topology.load(Ordering::Acquire),
        });
    }
}

fn size(display: DisplaySpec) -> Point {
    (display.physical_width_mm, display.physical_height_mm)
}

impl DeskHubRuntime {
    // The local tile is fixed on the canvas. If its own position loses,
    // offer to move the overlapping remote tile from this viewpoint.
    pub(super) fn screen_conflict(&self, id: &DeviceId) -> bool {
        let layout = self.engine.layout();
        if layout.is_blocked(id) {
            return true;
        }
        layout.is_blocked(&self.local_device.id)
            && layout.get(id).is_some_and(|p| {
                crate::personal::layout::overlaps(
                    (0., 0.),
                    size(self.local_device.display),
                    (p.origin_x_mm, p.origin_y_mm),
                    size(p.info.display),
                )
            })
    }

    fn live_screens(&self, desk: &Desk) -> Vec<Screen> {
        let mut screens = Vec::new();
        if !self.local_device.role.accepts_edge_crossing() || !desk.space.joined() {
            return screens;
        }
        screens.push(Screen::new(desk.space.local_screen(), &self.local_device));
        for (id, peer) in &self.peers {
            if peer.session.personal_link().is_none() || peer.session.is_closed() {
                continue;
            }
            let fp = peer.session.peer_key();
            if let Some(placed) = self.engine.layout().get(id)
                && placed.info.role.accepts_edge_crossing()
                && desk.space.allows(&fp)
            {
                screens.push(Screen::new(ScreenId::desktop(fp), &placed.info));
            }
        }
        screens
    }

    pub(super) fn move_personal_screen(&self, id: &DeviceId, xy: Point) -> bool {
        let Some(peer) = self.peers.get(id) else {
            return false;
        };
        if peer.session.personal_link().is_none() {
            return false;
        }
        let Some(desk) = &self.personal_desk else {
            return false;
        };
        let key = ScreenId::desktop(peer.session.peer_key());
        let screens = self.live_screens(desk);
        if screens.iter().any(|s| s.id == key) {
            desk.submit(screens, Some((key, xy)));
        }
        true
    }

    /// Tell peers that understand it whether this screen can take the pointer.
    pub(super) fn set_screen_active(&mut self, active: bool) {
        if std::mem::replace(&mut self.screen_active, active) == active {
            return;
        }
        for (id, peer) in &self.peers {
            if peer.supports_screen_state {
                let _ = self.enqueue_control(id, ControlMessage::ScreenActive(active));
            }
        }
    }

    pub(super) fn peer_screen_active(&mut self, id: &DeviceId, active: bool) {
        if self.engine.layout().is_asleep(id) != active {
            return;
        }
        self.engine.set_screen_asleep(id, !active);
        // Nothing is visible or clickable over there. Bring the pointer home.
        if !active && self.engine.focus().active_device == *id {
            self.dispatch_engine(EngineInput::FocusDevice {
                target: self.local_device.id.clone(),
                now_ms: self.now_ms(),
            });
        }
        let _ = self
            .notify_tx
            .send(HubNotification::LayoutChanged(self.build_peer_snapshots()));
    }

    pub(super) fn poll_screens(&mut self) {
        if self
            .personal_desk
            .as_ref()
            .is_some_and(|d| d.version != d.space.layout_revision())
        {
            self.project_screens(false);
            let _ = self
                .notify_tx
                .send(HubNotification::LayoutChanged(self.build_peer_snapshots()));
        }
    }

    pub(super) fn project_screens(&mut self, topology_changed: bool) {
        let Some(desk) = &mut self.personal_desk else {
            return;
        };
        if topology_changed {
            desk.topology.fetch_add(1, Ordering::Release);
        }
        desk.version = desk.space.layout_revision();
        let Some(desk) = &self.personal_desk else {
            return;
        };
        let screens = self.live_screens(desk);
        let projection = desk.space.project(&screens);
        let local = desk.space.local_screen();
        let mut blocked = Vec::new();
        if projection.get(&local).is_some_and(|p| p.blocked) {
            blocked.push(self.local_device.id.clone());
        }
        for (id, peer) in &self.peers {
            if peer.session.personal_link().is_none()
                || !self.local_device.role.accepts_edge_crossing()
                || !self
                    .engine
                    .layout()
                    .get(id)
                    .is_some_and(|p| p.info.role.accepts_edge_crossing())
            {
                continue;
            }
            let key = ScreenId::desktop(peer.session.peer_key());
            if let Some(place) = projection.get(&key) {
                let _ = self
                    .engine
                    .update_device_position(id, place.origin.0, place.origin.1);
                if !place.blocked {
                    continue;
                }
            }
            // A missing position is never allowed to use a temporary edge.
            blocked.push(id.clone());
        }
        if screens.len() > 1 && projection.len() != screens.len() {
            desk.submit(screens, None);
        }
        let focus = &self.engine.focus().active_device;
        let reclaim = *focus != self.local_device.id
            && (blocked.contains(focus) || blocked.contains(&self.local_device.id));
        if self.controlling_peer.as_ref().is_some_and(|holder| {
            blocked.contains(holder) || blocked.contains(&self.local_device.id)
        }) {
            self.release_control_lease();
        }
        self.engine.set_blocked_screens(blocked);
        if reclaim {
            self.dispatch_engine(EngineInput::FocusDevice {
                target: self.local_device.id.clone(),
                now_ms: self.now_ms(),
            });
        }
    }
}
