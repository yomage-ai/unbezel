//! Project a shared personal layout into the live engine. Only currently
//! admitted, crossable peers get geometry. Persistence runs off the input loop.
use super::{DeskHubRuntime, HubNotification};
use crate::personal::{
    PersonalSpace,
    layout::{Point, Screen, ScreenId},
};
use crate::telemetry::FlightEventKind;
use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
};
use tokio::sync::mpsc;
use unbezel_core::EngineInput;
use unbezel_proto::{
    ControlMessage, DeviceId, DeviceInfo, DisplaySpec, EdgePortalSlot, MonitorRect, Platform,
};

pub(super) const MONITOR_PROBE: &str = "__unbezel_cap_monitors_v1__";

enum Job {
    Place {
        screens: Vec<Screen>,
        edit: Option<(ScreenId, Point)>,
        epoch: u64,
    },
    PersistPortalSlot {
        host_fp: String,
        target_fp: String,
        slot: Option<EdgePortalSlot>,
        updated_at_ms: u64,
    },
    PersistPortalUpdates {
        updates: Vec<(String, String, Option<EdgePortalSlot>)>,
        updated_at_ms: u64,
    },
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
                let result = tokio::task::spawn_blocking(move || match job {
                    Job::Place {
                        screens,
                        edit,
                        epoch,
                    } => {
                        let manual = edit.is_some();
                        if current.load(Ordering::Acquire) != epoch {
                            return if manual {
                                Err("屏幕连接已变化，请重新调整".into())
                            } else {
                                Ok(())
                            };
                        }
                        replica.place_screens(screens, edit)
                    }
                    Job::PersistPortalSlot {
                        host_fp,
                        target_fp,
                        slot,
                        updated_at_ms,
                    } => replica.set_portal_slot(&host_fp, &target_fp, slot, updated_at_ms),
                    Job::PersistPortalUpdates {
                        updates,
                        updated_at_ms,
                    } => replica.apply_portal_slot_updates(updates, updated_at_ms),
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
        let _ = self.tx.send(Job::Place {
            screens,
            edit,
            epoch: self.topology.load(Ordering::Acquire),
        });
    }

    pub(super) fn submit_portal_slot(
        &self,
        host_fp: String,
        target_fp: String,
        slot: Option<EdgePortalSlot>,
        updated_at_ms: u64,
    ) {
        let _ = self.tx.send(Job::PersistPortalSlot {
            host_fp,
            target_fp,
            slot,
            updated_at_ms,
        });
    }

    pub(super) fn submit_portal_updates(
        &self,
        updates: Vec<(String, String, Option<EdgePortalSlot>)>,
        updated_at_ms: u64,
    ) {
        if updates.is_empty() {
            return;
        }
        let _ = self.tx.send(Job::PersistPortalUpdates {
            updates,
            updated_at_ms,
        });
    }

    pub(super) fn space(&self) -> &PersonalSpace {
        &self.space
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
        self.sync_personal_portal_slots();
        if reclaim {
            self.dispatch_engine(EngineInput::FocusDevice {
                target: self.local_device.id.clone(),
                now_ms: self.now_ms(),
            });
        }
    }

    pub(super) fn personal_portal_slot_for(&self, peer_fp: &str) -> Option<EdgePortalSlot> {
        let desk = self.personal_desk.as_ref()?;
        let local_fp = desk.space().local_fingerprint().full_hex();
        desk.space().portal_slot(&local_fp, peer_fp)
    }

    pub(super) fn personal_projected_position_for(
        &self,
        peer_fp: &str,
        peer_dev: &DeviceInfo,
    ) -> Option<Point> {
        let desk = self.personal_desk.as_ref()?;
        desk.space()
            .projected_position_for(&self.local_device, peer_fp, peer_dev)
    }

    pub(super) fn persist_personal_portal_slot(
        &self,
        target_fp: &str,
        slot: Option<EdgePortalSlot>,
        updated_at_ms: u64,
    ) {
        let Some(desk) = self.personal_desk.as_ref() else {
            return;
        };
        let fp = target_fp.trim().to_ascii_lowercase();
        if fp.is_empty() || !desk.space().joined() || !desk.space().allows(&fp) {
            return;
        }
        let local_fp = desk.space().local_fingerprint().full_hex();
        desk.submit_portal_slot(local_fp, fp, slot, updated_at_ms);
    }

    pub(super) fn persist_personal_portal_updates(
        &self,
        updates: Vec<(String, String, Option<EdgePortalSlot>)>,
        updated_at_ms: u64,
    ) {
        let Some(desk) = self.personal_desk.as_ref() else {
            return;
        };
        if !desk.space().joined() {
            return;
        }
        desk.submit_portal_updates(updates, updated_at_ms);
    }

    fn sync_personal_portal_slots(&mut self) {
        let Some(desk) = self.personal_desk.as_ref() else {
            return;
        };
        if !desk.space().joined() {
            return;
        }
        let local_fp = desk.space().local_fingerprint().full_hex();
        let mut updates: Vec<(DeviceId, Option<EdgePortalSlot>)> = Vec::new();
        for (id, peer) in &self.peers {
            if peer.session.personal_link().is_none() {
                continue;
            }
            let fp = peer.session.peer_key().to_ascii_lowercase();
            match desk.space().portal_slot_record(&local_fp, &fp) {
                crate::personal::layout::PortalSlotRecordState::Bound(slot) => {
                    updates.push((id.clone(), Some(slot)));
                }
                crate::personal::layout::PortalSlotRecordState::Cleared => {
                    updates.push((id.clone(), None));
                }
                crate::personal::layout::PortalSlotRecordState::Missing => {}
            }
        }
        for (id, dormant) in &self.dormant_peers {
            if self.peers.contains_key(id) {
                continue;
            }
            let fp = dormant.fingerprint.to_ascii_lowercase();
            match desk.space().portal_slot_record(&local_fp, &fp) {
                crate::personal::layout::PortalSlotRecordState::Bound(slot) => {
                    updates.push((id.clone(), Some(slot)));
                }
                crate::personal::layout::PortalSlotRecordState::Cleared => {
                    updates.push((id.clone(), None));
                }
                crate::personal::layout::PortalSlotRecordState::Missing => {}
            }
        }
        for (id, slot) in updates {
            if self.engine.peer_portal_slot(&id) != slot {
                if let Some(s) = slot {
                    if self.engine.set_peer_portal_slot(&id, s).is_ok() {
                        self.remembered_portal_slots.insert(id, s);
                    }
                } else {
                    let _ = self.engine.remove_peer_portal_slot(&id);
                    self.remembered_portal_slots.remove(&id);
                }
            }
        }
    }
}

impl DeskHubRuntime {
    pub(super) fn negotiate_monitors(&mut self, id: &DeviceId) {
        let Some(peer) = self.peers.get_mut(id) else {
            return;
        };
        if peer.session.personal_link().is_none() || peer.supports_monitors {
            return;
        }
        peer.supports_monitors = true;
        if let Some(local) = self.engine.layout().get(&self.local_device.id)
            && !local.monitors().is_empty()
        {
            let _ = self.enqueue_control(
                id,
                ControlMessage::DesktopMonitors(local.info.display, local.monitors().to_vec()),
            );
        }
    }

    pub(super) fn warp_desktop(&self, x: f32, y: f32) {
        let _ = self
            .injector
            .warp_absolute(x - self.primary_offset.0, y - self.primary_offset.1);
    }

    pub(super) fn mouse_button_desktop_at(
        &self,
        x: f32,
        y: f32,
        button: unbezel_proto::MouseButton,
        state: unbezel_proto::ButtonState,
    ) {
        let _ = self.injector.mouse_button_at(
            x - self.primary_offset.0,
            y - self.primary_offset.1,
            button,
            state,
        );
    }

    pub(super) fn update_desktop(
        &mut self,
        desktop: unbezel_platform::DesktopGeometry,
        now_ms: u64,
    ) {
        let unbezel_platform::DesktopGeometry { display, monitors } = desktop;

        let local_id = self.local_device.id.clone();
        match self
            .engine
            .update_desktop(&local_id, display, monitors.clone())
        {
            Ok(()) => {
                self.local_device.display = display;
                // Windows hooks already use virtual desktop coordinates. macOS
                // hooks and screen capture use the top left of the main panel.
                self.primary_offset = if self.local_device.platform == Platform::MacOs {
                    monitors
                        .first()
                        .map_or((0., 0.), |m| (m.x as f32, m.y as f32))
                } else {
                    (0., 0.)
                };
                let drawer = unbezel_platform::DesktopGeometry::drawer_display(display, &monitors);
                self.drawer_screen = unbezel_platform::DrawerScreen::query(drawer);
                self.capture.update_display_bounds(display);
                self.injector
                    .update_desktop_bounds(display, self.primary_offset);
                self.flight
                    .record_display_update(now_ms, local_id.as_str(), display);
                self.log_store.record(
                    "info",
                    "hub",
                    format!(
                        "local display updated: {}x{}px ({:.0}x{:.0}mm, scale={:.2})",
                        display.pixel_width,
                        display.pixel_height,
                        display.physical_width_mm,
                        display.physical_height_mm,
                        display.scale_factor
                    ),
                );
                for (id, peer) in &self.peers {
                    let message = if peer.supports_monitors {
                        ControlMessage::DesktopMonitors(display, monitors.clone())
                    } else {
                        ControlMessage::DisplayMetricsUpdated(display)
                    };
                    let _ = self.enqueue_control(id, message);
                }
                self.project_screens(true);
                let _ = self
                    .notify_tx
                    .send(HubNotification::LayoutChanged(self.build_peer_snapshots()));
            }
            Err(e) => {
                let msg = format!("更新本机显示器参数失败: {e}");
                self.flight.record_event(
                    now_ms,
                    FlightEventKind::Warning,
                    Some(local_id.as_str()),
                    msg.clone(),
                );
                let _ = self.notify_tx.send(HubNotification::Warning(msg));
            }
        }
    }

    pub(super) fn peer_desktop(
        &mut self,
        peer_id: &DeviceId,
        display: DisplaySpec,
        monitors: Vec<MonitorRect>,
        now_ms: u64,
    ) {
        match self.engine.update_desktop(peer_id, display, monitors) {
            Ok(()) => {
                self.flight
                    .record_display_update(now_ms, peer_id.as_str(), display);
                self.project_screens(true);
                let _ = self
                    .notify_tx
                    .send(HubNotification::LayoutChanged(self.build_peer_snapshots()));
            }
            Err(e) => {
                let msg = format!("忽略来自 `{peer_id}` 的无效显示器参数更新: {e}");
                self.flight.record_event(
                    now_ms,
                    FlightEventKind::Warning,
                    Some(peer_id.as_str()),
                    msg.clone(),
                );
                let _ = self.notify_tx.send(HubNotification::Warning(msg));
            }
        }
    }
}
