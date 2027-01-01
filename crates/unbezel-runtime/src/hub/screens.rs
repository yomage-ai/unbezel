//! Project a shared personal layout into the live engine. All non-paused Personal Space
//! members (online, WAN-dormant, and offline) retain their signed 2D global coordinates and
//! last-known physical display geometry. Persistence runs off the input loop.
use super::{DeskHubRuntime, HubNotification};
use crate::personal::{
    PersonalDevice, PersonalSpace, default_display_for_platform,
    layout::{Point, Screen, ScreenId},
};
use crate::telemetry::FlightEventKind;
use std::collections::{HashMap, HashSet};
use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicU64, Ordering},
};
use std::time::{Duration, Instant};
use tokio::sync::mpsc;
use unbezel_core::{Alignment, EngineInput, PlacedDevice, SEAM_EPSILON_MM, SpaceLayout};
use unbezel_proto::{
    ControlMessage, DeviceCapabilities, DeviceId, DeviceInfo, DeviceRole, DisplaySpec, Edge,
    MonitorRect, Platform,
};
use unbezel_transport::PeerFingerprint;

pub(super) const MONITOR_PROBE: &str = "__unbezel_cap_monitors_v1__";

enum Job {
    Place {
        screens: Vec<Screen>,
        edit: Option<(ScreenId, Point)>,
        expected_admission: Option<(String, String)>,
        epoch: u64,
    },
    PersistLocalGeometry {
        display: DisplaySpec,
        monitors: Vec<MonitorRect>,
    },
}

pub(super) struct Desk {
    space: PersonalSpace,
    version: (u64, u64, u64),
    last_published_geometry: Option<(DisplaySpec, Vec<MonitorRect>)>,
    last_geometry_submit: Option<Instant>,
    /// Set to `true` ONLY after the background worker exhausts its bounded exponential retry
    /// budget, so periodic polling never resets an in-progress backoff schedule.
    geometry_retries_exhausted: Arc<AtomicBool>,
    topology: Arc<AtomicU64>,
    tx: mpsc::UnboundedSender<Job>,
}

const GEOMETRY_RETRY_MAX_ATTEMPTS: u32 = 5;
const GEOMETRY_EXHAUSTED_RECHECK: Duration = Duration::from_secs(60);

impl Desk {
    #[allow(clippy::too_many_lines)]
    pub(super) fn start(
        space: PersonalSpace,
        events: mpsc::UnboundedSender<HubNotification>,
    ) -> Self {
        let (tx, mut rx) = mpsc::unbounded_channel::<Job>();
        let topology = Arc::new(AtomicU64::new(0));
        let geometry_retries_exhausted = Arc::new(AtomicBool::new(false));
        let current = topology.clone();
        let exhausted_flag = geometry_retries_exhausted.clone();
        let replica = space.clone();
        // Serialize successive releases even when disk flushes are slow.
        tokio::spawn(async move {
            let mut pending_geom_retry: Option<(
                DisplaySpec,
                Vec<MonitorRect>,
                u32,
                tokio::time::Instant,
            )> = None;
            loop {
                let job = if let Some((_, _, _, deadline)) = pending_geom_retry {
                    tokio::select! {
                        maybe_job = rx.recv() => {
                            let Some(job) = maybe_job else { break; };
                            Some(job)
                        }
                        () = tokio::time::sleep_until(deadline) => None,
                    }
                } else {
                    match rx.recv().await {
                        Some(job) => Some(job),
                        None => break,
                    }
                };

                match job {
                    Some(Job::Place {
                        screens,
                        edit,
                        expected_admission,
                        epoch,
                    }) => {
                        let replica = replica.clone();
                        let current = current.clone();
                        let result = tokio::task::spawn_blocking(move || {
                            let manual = edit.is_some();
                            if current.load(Ordering::Acquire) != epoch {
                                return if manual {
                                    Err("屏幕连接已变化，请重新调整".into())
                                } else {
                                    Ok(())
                                };
                            }
                            if let Some((ref fp, ref adm)) = expected_admission
                                && replica.member_admission(fp).as_deref() != Some(adm.as_str())
                            {
                                return Err("设备成员身份已变化，请重新调整".into());
                            }
                            replica.place_screens(screens, edit)
                        })
                        .await
                        .unwrap_or_else(|e| Err(e.to_string()));
                        if let Err(error) = result {
                            let _ = events.send(HubNotification::Warning(error));
                        }
                    }
                    Some(Job::PersistLocalGeometry { display, monitors }) => {
                        pending_geom_retry = None;
                        exhausted_flag.store(false, Ordering::Release);
                        let replica = replica.clone();
                        let mon_clone = monitors.clone();
                        let result = tokio::task::spawn_blocking(move || {
                            replica.update_local_geometry(display, &mon_clone)
                        })
                        .await
                        .unwrap_or_else(|e| Err(e.to_string()));
                        match result {
                            Ok(()) => {
                                exhausted_flag.store(false, Ordering::Release);
                            }
                            Err(error) => {
                                pending_geom_retry = Some((
                                    display,
                                    monitors,
                                    1,
                                    tokio::time::Instant::now() + Duration::from_secs(2),
                                ));
                                let _ = events.send(HubNotification::Warning(error));
                            }
                        }
                    }
                    None => {
                        let Some((display, monitors, attempt, _)) = pending_geom_retry.take()
                        else {
                            continue;
                        };
                        let replica = replica.clone();
                        let mon_clone = monitors.clone();
                        let result = tokio::task::spawn_blocking(move || {
                            replica.update_local_geometry(display, &mon_clone)
                        })
                        .await
                        .unwrap_or_else(|e| Err(e.to_string()));
                        if result.is_ok() {
                            exhausted_flag.store(false, Ordering::Release);
                        } else if attempt < GEOMETRY_RETRY_MAX_ATTEMPTS {
                            let backoff_secs = (2_u64 << attempt.min(4)).min(30);
                            pending_geom_retry = Some((
                                display,
                                monitors,
                                attempt + 1,
                                tokio::time::Instant::now() + Duration::from_secs(backoff_secs),
                            ));
                        } else {
                            exhausted_flag.store(true, Ordering::Release);
                        }
                    }
                }
            }
        });
        Self {
            space,
            version: (0, 0, 0),
            last_published_geometry: None,
            last_geometry_submit: None,
            geometry_retries_exhausted,
            topology,
            tx,
        }
    }

    fn submit(
        &self,
        screens: Vec<Screen>,
        edit: Option<(ScreenId, Point)>,
        expected_admission: Option<(String, String)>,
    ) {
        let _ = self.tx.send(Job::Place {
            screens,
            edit,
            expected_admission,
            epoch: self.topology.load(Ordering::Acquire),
        });
    }

    fn submit_local_geometry(&self, display: DisplaySpec, monitors: Vec<MonitorRect>) {
        let _ = self
            .tx
            .send(Job::PersistLocalGeometry { display, monitors });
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

    /// Resolves `(DeviceInfo, monitors)` for a non-connected Personal Space member (WAN-dormant
    /// or offline), preferring signed gossiped geometry from `PersonalSpace`, then last-seen
    /// session cache, then platform fallback.
    pub(super) fn personal_member_device_info(
        &self,
        member: &PersonalDevice,
        desk: &Desk,
        dev_id: DeviceId,
    ) -> (DeviceInfo, Vec<MonitorRect>) {
        let fp_lower = member.fingerprint.trim().to_ascii_lowercase();
        let (display, monitors) = desk
            .space
            .member_geometry(&fp_lower)
            .or_else(|| self.last_seen_geometries.get(&fp_lower).cloned())
            .or_else(|| {
                self.personal_fingerprint_for_device(&dev_id)
                    .is_some_and(|f| f.eq_ignore_ascii_case(&fp_lower))
                    .then(|| {
                        self.engine
                            .layout()
                            .get(&dev_id)
                            .map(|p| (p.info.display, p.monitors().to_vec()))
                    })
                    .flatten()
            })
            .unwrap_or_else(|| (default_display_for_platform(member.platform), Vec::new()));
        let info = DeviceInfo::new(
            dev_id,
            member.name.clone(),
            member.platform,
            DeviceRole::Control,
            display,
            DeviceCapabilities::desktop_full(),
        );
        (info, monitors)
    }

    /// Returns `true` when we have real (non-guessed) display geometry for `fp_lower`, either
    /// from an active session, signed `PersonalSpace` geometry gossip, or last-seen cache.
    fn has_authoritative_geometry(&self, fp_lower: &str, desk: &Desk) -> bool {
        if self.peers.values().any(|p| {
            p.session.personal_link().is_some()
                && !p.session.is_closed()
                && p.session.peer_key().eq_ignore_ascii_case(fp_lower)
        }) {
            return true;
        }
        desk.space.member_geometry(fp_lower).is_some()
            || self.last_seen_geometries.contains_key(fp_lower)
    }

    /// Allocates a collision-safe spatial `DeviceId` for an offline Personal Space member so
    /// two members sharing the same display name (or colliding with local/active/dormant IDs)
    /// never overwrite each other in `DeskEngine`'s layout.
    fn allocate_offline_device_id(
        member: &PersonalDevice,
        fp_lower: &str,
        duplicate_names: &HashSet<&str>,
        used_ids: &HashSet<DeviceId>,
    ) -> DeviceId {
        let base = DeviceId::new(member.name.as_str());
        if !duplicate_names.contains(member.name.as_str()) && !used_ids.contains(&base) {
            return base;
        }
        let tag = PeerFingerprint::from_hex(fp_lower)
            .map_or_else(|| fp_lower.chars().take(8).collect(), |p| p.short_code());
        let candidate = DeviceId::new(format!("{} ({tag})", member.name));
        if !used_ids.contains(&candidate) {
            return candidate;
        }
        let long_tag: String = fp_lower.chars().take(12).collect();
        DeviceId::new(format!("{} ({long_tag})", member.name))
    }

    /// Collects all non-paused Personal Space screens (local + connected + WAN-dormant + offline)
    /// so layout projection, manual edits, and auto-placement `vacant()` operate on one unified
    /// global 2D topology without offline slot theft.
    ///
    /// When `exclude_unplaced_guessed` is `true`, unplaced members whose display geometry is still
    /// a platform fallback guess are omitted so automatic placement never signs coordinates from
    /// guessed dimensions.
    fn personal_screens(&self, desk: &Desk, exclude_unplaced_guessed: bool) -> Vec<Screen> {
        let mut screens = Vec::new();
        if !self.local_device.role.accepts_edge_crossing() || !desk.space.joined() {
            return screens;
        }
        screens.push(Screen::new(desk.space.local_screen(), &self.local_device));
        let mut seen_fps: HashSet<String> = HashSet::new();
        for (id, peer) in &self.peers {
            if peer.session.personal_link().is_none() || peer.session.is_closed() {
                continue;
            }
            let fp = peer.session.peer_key().to_ascii_lowercase();
            if let Some(placed) = self.engine.layout().get(id)
                && placed.info.role.accepts_edge_crossing()
                && desk.space.allows(&fp)
            {
                seen_fps.insert(fp.clone());
                screens.push(Screen::new(ScreenId::desktop(fp), &placed.info));
            }
        }
        for member in desk.space.devices() {
            if member.paused {
                continue;
            }
            let fp = member.fingerprint.trim().to_ascii_lowercase();
            if fp.is_empty() || seen_fps.contains(&fp) || !desk.space.allows(&fp) {
                continue;
            }
            let screen_id = ScreenId::desktop(fp.clone());
            if exclude_unplaced_guessed
                && !desk.space.has_position(&screen_id)
                && !self.has_authoritative_geometry(&fp, desk)
            {
                continue;
            }
            let dev_id = self
                .dormant_peers
                .iter()
                .find(|(_, d)| d.fingerprint.eq_ignore_ascii_case(&fp))
                .map(|(id, _)| id.clone())
                .or_else(|| {
                    self.offline_peer_fingerprints
                        .iter()
                        .find(|(_, f)| f.eq_ignore_ascii_case(&fp))
                        .map(|(id, _)| id.clone())
                })
                .unwrap_or_else(|| DeviceId::new(member.name.as_str()));
            let (info, _) = self.personal_member_device_info(&member, desk, dev_id);
            seen_fps.insert(fp);
            screens.push(Screen::new(screen_id, &info));
        }
        screens
    }

    /// Resolves the lowercase Personal Space fingerprint for `id`, whether currently connected,
    /// WAN-dormant, or offline (strictly by tracked identity, never by raw name lookup).
    pub(super) fn personal_fingerprint_for_device(&self, id: &DeviceId) -> Option<String> {
        let desk = self.personal_desk.as_ref()?;
        if !desk.space.joined() {
            return None;
        }
        if let Some(peer) = self.peers.get(id) {
            peer.session.personal_link()?;
            let fp = peer.session.peer_key().to_ascii_lowercase();
            return desk.space.allows(&fp).then_some(fp);
        }
        if let Some(dormant) = self.dormant_peers.get(id) {
            let fp = dormant.fingerprint.trim().to_ascii_lowercase();
            if !fp.is_empty() && desk.space.allows(&fp) {
                return Some(fp);
            }
        }
        if let Some(fp) = self.offline_peer_fingerprints.get(id) {
            let fp = fp.trim().to_ascii_lowercase();
            if !fp.is_empty() && desk.space.allows(&fp) {
                return Some(fp);
            }
        }
        None
    }

    pub(super) fn move_personal_screen_checked(
        &self,
        id: &DeviceId,
        xy: Point,
        expected_admission: Option<(String, String)>,
    ) -> bool {
        let Some(desk) = &self.personal_desk else {
            return false;
        };
        let Some(fp) = self.personal_fingerprint_for_device(id) else {
            return false;
        };
        if let Some((ref exp_fp, _)) = expected_admission
            && !fp.eq_ignore_ascii_case(exp_fp)
        {
            return false;
        }
        let key = ScreenId::desktop(fp);
        let screens = self.personal_screens(desk, false);
        if screens.iter().any(|s| s.id == key) {
            desk.submit(screens, Some((key, xy)), expected_admission);
            return true;
        }
        false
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
        let changed = self.personal_desk.as_ref().and_then(|d| {
            let cur = d.space.workspace_revision();
            (d.version != cur).then_some(d.version.0 != cur.0)
        });
        if let Some(roster_changed) = changed {
            self.project_screens(roster_changed);
            let _ = self
                .notify_tx
                .send(HubNotification::LayoutChanged(self.build_peer_snapshots()));
        } else {
            self.publish_local_geometry_if_needed();
        }
    }

    fn publish_local_geometry_if_needed(&mut self) {
        let local_monitors = self
            .engine
            .layout()
            .get(&self.local_device.id)
            .map_or_default(|p| p.monitors().to_vec());
        let current = (self.local_device.display, local_monitors);
        let Some(desk) = &mut self.personal_desk else {
            return;
        };
        if !self.local_device.role.accepts_edge_crossing() || !desk.space.joined() {
            desk.last_published_geometry = None;
            desk.last_geometry_submit = None;
            desk.geometry_retries_exhausted
                .store(false, Ordering::Release);
            return;
        }
        if desk.geometry_retries_exhausted.load(Ordering::Acquire)
            && desk
                .last_geometry_submit
                .is_none_or(|t| t.elapsed() >= GEOMETRY_EXHAUSTED_RECHECK)
        {
            desk.last_published_geometry = None;
            desk.geometry_retries_exhausted
                .store(false, Ordering::Release);
        }
        if desk.last_published_geometry.as_ref() != Some(&current) {
            desk.last_published_geometry = Some(current.clone());
            desk.last_geometry_submit = Some(Instant::now());
            desk.submit_local_geometry(current.0, current.1);
        }
    }

    #[allow(clippy::too_many_lines)]
    pub(super) fn project_screens(&mut self, topology_changed: bool) {
        self.publish_local_geometry_if_needed();
        let Some(desk) = &mut self.personal_desk else {
            return;
        };
        if topology_changed {
            desk.topology.fetch_add(1, Ordering::Release);
        }
        desk.version = desk.space.workspace_revision();
        let space = desk.space.clone();
        let now_ms = self.now_ms();

        if !self.local_device.role.accepts_edge_crossing() || !space.joined() {
            self.offline_peer_fingerprints.clear();
            // If local is a Pocket node or left the Personal Space, prune any leftover offline placeholders.
            let stale: Vec<DeviceId> = self
                .engine
                .layout()
                .devices()
                .filter(|d| {
                    d.info.id != self.local_device.id
                        && !self.peers.contains_key(&d.info.id)
                        && !self.dormant_peers.contains_key(&d.info.id)
                })
                .map(|d| d.info.id.clone())
                .collect();
            for id in stale {
                let effects = self.engine.remove_peer_device(&id, now_ms);
                for effect in effects {
                    self.execute_effect(effect);
                }
            }
            return;
        }

        let Some(desk) = &self.personal_desk else {
            return;
        };
        let screens = self.personal_screens(desk, false);
        let projection = desk.space.project(&screens);

        // Map currently connected personal peers by lowercase fingerprint so renamed devices
        // never spawn a duplicate offline placeholder.
        let connected_fps: HashSet<String> = self
            .peers
            .values()
            .filter(|p| p.session.personal_link().is_some())
            .map(|p| p.session.peer_key().to_ascii_lowercase())
            .collect();

        let members = space.devices();
        let mut name_counts: HashMap<&str, usize> = HashMap::new();
        for m in &members {
            if !m.paused {
                *name_counts.entry(m.name.as_str()).or_insert(0) += 1;
            }
        }
        let duplicate_names: HashSet<&str> = name_counts
            .into_iter()
            .filter_map(|(name, count)| (count > 1).then_some(name))
            .collect();

        let mut used_ids: HashSet<DeviceId> = HashSet::new();
        used_ids.insert(self.local_device.id.clone());
        used_ids.extend(self.peers.keys().cloned());
        used_ids.extend(self.dormant_peers.keys().cloned());

        // Sync every non-paused Personal Space member (WAN-dormant or offline) into the 2D
        // spatial engine with its latest known geometry & saved global coordinates.
        let mut active_personal_member_ids: HashSet<DeviceId> = HashSet::new();
        let mut next_offline_fps: HashMap<DeviceId, String> = HashMap::new();
        let mut member_id_by_fp: HashMap<String, DeviceId> = HashMap::new();
        for member in &members {
            if member.paused {
                continue;
            }
            let fp = member.fingerprint.trim().to_ascii_lowercase();
            if fp.is_empty() || connected_fps.contains(&fp) {
                continue;
            }
            let dormant_id = self
                .dormant_peers
                .iter()
                .find(|(_, d)| d.fingerprint.eq_ignore_ascii_case(&fp))
                .map(|(id, _)| id.clone());
            let dev_id = if let Some(ref d_id) = dormant_id {
                d_id.clone()
            } else {
                let id = Self::allocate_offline_device_id(member, &fp, &duplicate_names, &used_ids);
                used_ids.insert(id.clone());
                id
            };
            if dev_id == self.local_device.id || self.peers.contains_key(&dev_id) {
                continue;
            }
            let Some(desk_ref) = &self.personal_desk else {
                return;
            };
            let (dev_info, monitors) =
                self.personal_member_device_info(member, desk_ref, dev_id.clone());
            let key = ScreenId::desktop(fp.clone());
            let (ox, oy) = projection
                .get(&key)
                .map(|p| p.origin)
                .or_else(|| {
                    self.engine
                        .layout()
                        .get(&dev_id)
                        .map(|p| (p.origin_x_mm, p.origin_y_mm))
                })
                .or_else(|| {
                    non_overlapping_relative_origin(
                        self.engine.layout(),
                        &self.local_device.id,
                        &dev_info,
                        Edge::Right,
                        Alignment::Center,
                    )
                })
                .unwrap_or((self.local_device.display.physical_width_mm, 0.0));
            let display = dev_info.display;
            if let Some(d_id) = dormant_id {
                if let Some(d) = self.dormant_peers.get_mut(&d_id) {
                    d.device = dev_info.clone();
                }
                let _ = self
                    .engine
                    .upsert_reachable_peer(PlacedDevice::new(dev_info, ox, oy));
                if !monitors.is_empty() {
                    let _ = self.engine.update_desktop(&dev_id, display, monitors);
                }
                self.engine.set_peer_physical_capable(&dev_id, false);
            } else {
                let _ = self
                    .engine
                    .upsert_offline_peer(PlacedDevice::new(dev_info, ox, oy));
                if !monitors.is_empty() {
                    let _ = self.engine.update_desktop(&dev_id, display, monitors);
                }
                next_offline_fps.insert(dev_id.clone(), fp.clone());
            }
            active_personal_member_ids.insert(dev_id.clone());
            member_id_by_fp.insert(fp, dev_id);
        }
        self.offline_peer_fingerprints = next_offline_fps;

        // Prune stale offline placeholders (e.g. members removed or paused in PersonalSpace, or
        // renamed peers whose active session now owns the fingerprint).
        let stale_offline: Vec<DeviceId> = self
            .engine
            .layout()
            .devices()
            .filter(|d| {
                d.info.id != self.local_device.id
                    && !self.peers.contains_key(&d.info.id)
                    && !self.dormant_peers.contains_key(&d.info.id)
                    && !active_personal_member_ids.contains(&d.info.id)
            })
            .map(|d| d.info.id.clone())
            .collect();
        for id in stale_offline {
            let effects = self.engine.remove_peer_device(&id, now_ms);
            for effect in effects {
                self.execute_effect(effect);
            }
        }

        let Some(desk) = &self.personal_desk else {
            return;
        };
        let local = desk.space.local_screen();
        let mut blocked = Vec::new();
        if projection.get(&local).is_some_and(|p| p.blocked) {
            blocked.push(self.local_device.id.clone());
        }
        for (id, peer) in &self.peers {
            let remote_dev = self.engine.layout().get(id).map(|p| &p.info);
            if peer.session.personal_link().is_none()
                || !self.local_device.role.accepts_edge_crossing()
                || !remote_dev.is_some_and(|info| info.role.accepts_edge_crossing())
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
            } else if remote_dev.is_some_and(|info| {
                matches!(
                    info.platform,
                    unbezel_proto::Platform::Android | unbezel_proto::Platform::Ios
                )
            }) {
                // Mobile devices with accessibility enabled may report `DeviceRole::Control`
                // without participating in the 2D desktop edge-crossing canvas; never mark them
                // blocked simply because they lack a signed 2D desk coordinate.
                continue;
            }
            // A missing position is never allowed to use a temporary edge.
            blocked.push(id.clone());
        }
        for (fp, id) in &member_id_by_fp {
            let key = ScreenId::desktop(fp.clone());
            if let Some(place) = projection.get(&key) {
                let _ = self
                    .engine
                    .update_device_position(id, place.origin.0, place.origin.1);
                if !place.blocked {
                    continue;
                }
            }
            blocked.push(id.clone());
        }
        // Only auto-sign positions for screens with authoritative (non-guessed) geometry so
        // first-pair races never commit overlapping coordinates from platform fallback sizes.
        let auto_screens = self.personal_screens(desk, true);
        let auto_missing = auto_screens.iter().any(|s| !projection.contains_key(&s.id));
        if auto_screens.len() > 1 && auto_missing {
            desk.submit(auto_screens, None, None);
        }
        let focus = &self.engine.focus().active_device;
        let reclaim = *focus != self.local_device.id
            && (blocked.contains(focus) || blocked.contains(&self.local_device.id));
        let release_blocked_holder = self.controlling_peer.clone().is_some_and(|holder| {
            let is_mobile_holder = self.peers.get(&holder).is_some_and(|p| {
                matches!(
                    p.session.remote_device().platform,
                    unbezel_proto::Platform::Android | unbezel_proto::Platform::Ios
                )
            });
            !is_mobile_holder
                && !self.is_peer_streaming_outgoing(&holder)
                && (blocked.contains(&holder) || blocked.contains(&self.local_device.id))
        });
        if release_blocked_holder {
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

    pub(super) fn personal_projected_position_for(
        &self,
        peer_fp: &str,
        peer_dev: &DeviceInfo,
    ) -> Option<Point> {
        let desk = self.personal_desk.as_ref()?;
        desk.space()
            .projected_position_for(&self.local_device, peer_fp, peer_dev)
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
        match self
            .engine
            .update_desktop(peer_id, display, monitors.clone())
        {
            Ok(()) => {
                if let Some(peer) = self.peers.get(peer_id) {
                    let fp = peer.session.peer_key().to_ascii_lowercase();
                    self.last_seen_geometries.insert(fp, (display, monitors));
                }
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

/// Computes a non-overlapping `(origin_x_mm, origin_y_mm)` for placing `dev` on `edge` of
/// `anchor_id`. Prefers the requested alignment; if another device already occupies that slot,
/// stacks flush against `anchor_id`'s edge where uncovered span remains (multi-device shared
/// edge), or chains outward past the blocker if the entire edge is covered.
#[allow(clippy::too_many_lines)]
pub(super) fn non_overlapping_relative_origin(
    layout: &SpaceLayout,
    anchor_id: &DeviceId,
    dev: &DeviceInfo,
    edge: Edge,
    alignment: Alignment,
) -> Option<Point> {
    let mut preview = layout.clone();
    let placed = preview
        .place_or_move_relative(dev.clone(), anchor_id, edge, alignment)
        .ok()?;
    let desired = (placed.origin_x_mm, placed.origin_y_mm);
    let dev_size = size(dev.display);
    let conflicts = |pos: Point| {
        layout.devices().any(|other| {
            other.info.id != dev.id
                && crate::personal::layout::overlaps(
                    pos,
                    dev_size,
                    (other.origin_x_mm, other.origin_y_mm),
                    size(other.info.display),
                )
        })
    };
    if !conflicts(desired) {
        return Some(desired);
    }
    let anchor = layout.get(anchor_id)?;
    let (dev_w, dev_h) = dev_size;

    let in_requested_half_plane = |pos: Point| -> bool {
        match edge {
            Edge::Right => pos.0 >= anchor.right_mm() - SEAM_EPSILON_MM,
            Edge::Left => pos.0 + dev_w <= anchor.left_mm() + SEAM_EPSILON_MM,
            Edge::Bottom => pos.1 >= anchor.bottom_mm() - SEAM_EPSILON_MM,
            Edge::Top => pos.1 + dev_h <= anchor.top_mm() + SEAM_EPSILON_MM,
        }
    };
    let other_on_requested_side = |other: &PlacedDevice| -> bool {
        match edge {
            Edge::Right => other.left_mm() >= anchor.right_mm() - SEAM_EPSILON_MM,
            Edge::Left => other.right_mm() <= anchor.left_mm() + SEAM_EPSILON_MM,
            Edge::Bottom => other.top_mm() >= anchor.bottom_mm() - SEAM_EPSILON_MM,
            Edge::Top => other.bottom_mm() <= anchor.top_mm() + SEAM_EPSILON_MM,
        }
    };
    let perp_overlap_with = |pos: Point, other: &PlacedDevice| -> f32 {
        match edge {
            Edge::Left | Edge::Right => {
                let top = pos.1.max(other.top_mm());
                let bottom = (pos.1 + dev_h).min(other.bottom_mm());
                (bottom - top).max(0.0)
            }
            Edge::Top | Edge::Bottom => {
                let left = pos.0.max(other.left_mm());
                let right = (pos.0 + dev_w).min(other.right_mm());
                (right - left).max(0.0)
            }
        }
    };

    let mut flush_candidates: Vec<Point> = Vec::new();
    let mut chain_candidates: Vec<Point> = Vec::new();
    match edge {
        Edge::Left | Edge::Right => {
            let flush_x = if edge == Edge::Right {
                anchor.right_mm()
            } else {
                anchor.left_mm() - dev_w
            };
            let mut ys = vec![desired.1, anchor.top_mm(), anchor.bottom_mm() - dev_h];
            for other in layout.devices() {
                if other.info.id == dev.id {
                    continue;
                }
                ys.push(other.top_mm() - dev_h);
                ys.push(other.bottom_mm());
                if !other_on_requested_side(other) {
                    continue;
                }
                let chain_x = if edge == Edge::Right {
                    other.right_mm()
                } else {
                    other.left_mm() - dev_w
                };
                for cand_y in [desired.1, other.origin_y_mm, other.bottom_mm() - dev_h] {
                    let cand = (chain_x, cand_y);
                    if in_requested_half_plane(cand) && perp_overlap_with(cand, other) >= 1.0 {
                        chain_candidates.push(cand);
                    }
                }
            }
            for y in ys {
                flush_candidates.push((flush_x, y));
            }
        }
        Edge::Top | Edge::Bottom => {
            let flush_y = if edge == Edge::Bottom {
                anchor.bottom_mm()
            } else {
                anchor.top_mm() - dev_h
            };
            let mut xs = vec![desired.0, anchor.left_mm(), anchor.right_mm() - dev_w];
            for other in layout.devices() {
                if other.info.id == dev.id {
                    continue;
                }
                xs.push(other.left_mm() - dev_w);
                xs.push(other.right_mm());
                if !other_on_requested_side(other) {
                    continue;
                }
                let chain_y = if edge == Edge::Bottom {
                    other.bottom_mm()
                } else {
                    other.top_mm() - dev_h
                };
                for cand_x in [desired.0, other.origin_x_mm, other.right_mm() - dev_w] {
                    let cand = (cand_x, chain_y);
                    if in_requested_half_plane(cand) && perp_overlap_with(cand, other) >= 1.0 {
                        chain_candidates.push(cand);
                    }
                }
            }
            for x in xs {
                flush_candidates.push((x, flush_y));
            }
        }
    }

    let edge_overlap = |pos: Point| -> f32 { perp_overlap_with(pos, anchor) };
    let dist_sq = |pos: Point| {
        let dx = pos.0 - desired.0;
        let dy = pos.1 - desired.1;
        dx * dx + dy * dy
    };

    // 1. Prefer a non-overlapping flush slot that shares meaningful span (>= 10 mm) with anchor.
    if let Some(best) = flush_candidates
        .iter()
        .copied()
        .filter(|p| !conflicts(*p) && edge_overlap(*p) >= 10.0)
        .min_by(|a, b| dist_sq(*a).total_cmp(&dist_sq(*b)))
    {
        return Some(best);
    }
    // 2. Otherwise chain outward on the requested directional half-plane so bridge-collapse works.
    if let Some(best) = chain_candidates
        .iter()
        .copied()
        .filter(|p| !conflicts(*p) && in_requested_half_plane(*p))
        .min_by(|a, b| dist_sq(*a).total_cmp(&dist_sq(*b)))
    {
        return Some(best);
    }
    // 3. Fallback to any non-overlapping flush candidate that still touches the requested edge,
    //    or place strictly past the furthest device on the requested side.
    if let Some(best) = flush_candidates
        .into_iter()
        .filter(|p| !conflicts(*p) && edge_overlap(*p) > 0.0)
        .min_by(|a, b| dist_sq(*a).total_cmp(&dist_sq(*b)))
    {
        return Some(best);
    }
    let outward = match edge {
        Edge::Right => {
            let max_r = layout
                .devices()
                .filter(|d| d.info.id != dev.id)
                .map(PlacedDevice::right_mm)
                .fold(anchor.right_mm(), f32::max);
            (max_r, desired.1)
        }
        Edge::Left => {
            let min_l = layout
                .devices()
                .filter(|d| d.info.id != dev.id)
                .map(PlacedDevice::left_mm)
                .fold(anchor.left_mm(), f32::min);
            (min_l - dev_w, desired.1)
        }
        Edge::Bottom => {
            let max_b = layout
                .devices()
                .filter(|d| d.info.id != dev.id)
                .map(PlacedDevice::bottom_mm)
                .fold(anchor.bottom_mm(), f32::max);
            (desired.0, max_b)
        }
        Edge::Top => {
            let min_t = layout
                .devices()
                .filter(|d| d.info.id != dev.id)
                .map(PlacedDevice::top_mm)
                .fold(anchor.top_mm(), f32::min);
            (desired.0, min_t - dev_h)
        }
    };
    (!conflicts(outward)).then_some(outward)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_device(id: &str, w: f32, h: f32) -> DeviceInfo {
        DeviceInfo::new(
            DeviceId::new(id),
            id,
            Platform::Windows,
            DeviceRole::Control,
            DisplaySpec {
                pixel_width: 1920,
                pixel_height: 1080,
                physical_width_mm: w,
                physical_height_mm: h,
                scale_factor: 1.0,
            },
            DeviceCapabilities::desktop_full(),
        )
    }

    #[test]
    fn quick_placement_enforces_requested_directional_half_plane() {
        let local = test_device("local", 300.0, 200.0);
        let wide_right = test_device("wide-right", 600.0, 200.0);
        let above_local = test_device("above-local", 200.0, 180.0);
        let target = test_device("target", 200.0, 150.0);

        let mut layout = SpaceLayout::new();
        layout
            .add_device(PlacedDevice::new(local.clone(), 0.0, 0.0))
            .unwrap();
        layout
            .add_device(PlacedDevice::new(wide_right, 300.0, 0.0))
            .unwrap();
        layout
            .add_device(PlacedDevice::new(above_local, 0.0, -180.0))
            .unwrap();

        let pos = non_overlapping_relative_origin(
            &layout,
            &local.id,
            &target,
            Edge::Right,
            Alignment::Center,
        )
        .expect("right placement succeeds");
        assert!(
            pos.0 >= 300.0 - SEAM_EPSILON_MM,
            "selecting Right must stay in the Right half-plane (x >= 300), got {pos:?}"
        );
        assert!(
            (pos.0 - 900.0).abs() < 1.0,
            "selecting Right behind full-height wide blocker should chain at x=900, got {pos:?}"
        );
    }

    #[test]
    fn offline_device_ids_are_collision_safe_for_duplicate_names() {
        let fp1 = "1111111111111111111111111111111111111111111111111111111111111111";
        let fp2 = "2222222222222222222222222222222222222222222222222222222222222222";
        let m1 = PersonalDevice {
            fingerprint: fp1.to_owned(),
            name: "MacBook".to_owned(),
            platform: Platform::MacOs,
            paused: false,
        };
        let m2 = PersonalDevice {
            fingerprint: fp2.to_owned(),
            name: "MacBook".to_owned(),
            platform: Platform::MacOs,
            paused: false,
        };
        let dups: HashSet<&str> = ["MacBook"].into_iter().collect();
        let mut used: HashSet<DeviceId> = HashSet::new();
        let id1 = DeskHubRuntime::allocate_offline_device_id(&m1, fp1, &dups, &used);
        used.insert(id1.clone());
        let id2 = DeskHubRuntime::allocate_offline_device_id(&m2, fp2, &dups, &used);
        assert_ne!(id1, id2);
        assert!(id1.as_str().starts_with("MacBook ("));
        assert!(id2.as_str().starts_with("MacBook ("));
    }
}
