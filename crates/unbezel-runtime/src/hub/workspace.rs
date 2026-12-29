//! Unified Workspace (P1–P3) runtime helpers for [`DeskHubRuntime`]:
//! - `WorkspaceMode` (`Desk` / `Portable`) & modifier-key `SlideScreen` override (zero stuck keys)
//! - Unified Reachability (WAN dormant peers in the 2D spatial map)
//! - Proportional Edge Portal Slots (`EdgePortalSlot`) persistence & `PortalLayoutSync`
//! - Chain bridge-collapse seam metadata
//! - Remote Display Wake (`WakeDisplay` / `WakeDisplayResult`)
//! - Adaptive Resolution / DPI Matching (`DisplayProfileGuard` RAII + USP mid-stream resize)
//! - Controlled-side Privacy Curtain (`PrivacyCurtainGuard` RAII + `Esc×3` + lock-on-disconnect)

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use serde::{Deserialize, Deserializer, Serializer};
use unbezel_core::{
    CrossingMode, EngineInput, PeerAvailability, PlacedDevice, SEAM_EPSILON_MM, SpaceLayout,
    WorkspaceMode, default_alignment_for_edge,
};
use unbezel_platform::{
    DisplayProfileGuard, PRIVACY_CURTAIN_HINT,
    PrivacyCurtainConfig as PlatformPrivacyCurtainConfig, PrivacyCurtainGuard,
};
use unbezel_proto::{
    ControlMessage, DeviceId, DeviceInfo, DisplayProfileAck, DisplayProfileRequest, Edge,
    EdgePortalSlot, KeyCode, MODIFIER_ALT_LEFT, MODIFIER_ALT_RIGHT, PeerRelation, Platform,
    PortalLayoutSync, PrivacyCurtainConfig, PrivacyCurtainState, WakeDisplay, WakeDisplayResult,
};

use super::{DeskHubRuntime, HubNotification, HubSnapshot, PeerWireEvent, now_epoch_ms};
use crate::telemetry::FlightEventKind;

/// Backward-compatible v3 capability probe indicating support for Unified Workspace P1–P3
/// control messages (`ControlMessage` tags `62..=68`).
pub(super) const WORKSPACE_CAP_PROBE: &str = "__unbezel_cap_workspace_v1__";

pub(super) mod workspace_mode_serde {
    use super::{Deserialize, Deserializer, Serializer, WorkspaceMode};

    #[allow(clippy::trivially_copy_pass_by_ref)]
    pub(in crate::hub) fn serialize<S: Serializer>(
        mode: &WorkspaceMode,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        let s = match mode {
            WorkspaceMode::Desk => "desk",
            WorkspaceMode::Portable => "portable",
        };
        serializer.serialize_str(s)
    }

    pub(in crate::hub) fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<WorkspaceMode, D::Error> {
        let s = String::deserialize(deserializer)?;
        match s.as_str() {
            "portable" => Ok(WorkspaceMode::Portable),
            _ => Ok(WorkspaceMode::Desk),
        }
    }
}

pub(super) mod crossing_mode_serde {
    use super::{CrossingMode, Deserialize, Deserializer, Serializer};

    #[allow(clippy::trivially_copy_pass_by_ref)]
    pub(in crate::hub) fn serialize<S: Serializer>(
        mode: &CrossingMode,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        let s = match mode {
            CrossingMode::Physical => "physical",
            CrossingMode::SlideScreen => "slide_screen",
        };
        serializer.serialize_str(s)
    }

    pub(in crate::hub) fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<CrossingMode, D::Error> {
        let s = String::deserialize(deserializer)?;
        match s.as_str() {
            "slide_screen" => Ok(CrossingMode::SlideScreen),
            _ => Ok(CrossingMode::Physical),
        }
    }
}

pub(super) mod peer_availability_serde {
    use super::{Deserialize, Deserializer, PeerAvailability, Serializer};

    #[allow(clippy::trivially_copy_pass_by_ref)]
    pub(in crate::hub) fn serialize<S: Serializer>(
        avail: &PeerAvailability,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        let s = match avail {
            PeerAvailability::Online => "online",
            PeerAvailability::Dormant => "dormant",
            PeerAvailability::AsleepWakeable => "asleep_wakeable",
            PeerAvailability::Offline => "offline",
        };
        serializer.serialize_str(s)
    }

    pub(in crate::hub) fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<PeerAvailability, D::Error> {
        let s = String::deserialize(deserializer)?;
        match s.as_str() {
            "online" => Ok(PeerAvailability::Online),
            "dormant" => Ok(PeerAvailability::Dormant),
            "asleep_wakeable" => Ok(PeerAvailability::AsleepWakeable),
            _ => Ok(PeerAvailability::Offline),
        }
    }
}

pub(super) const fn default_peer_availability() -> PeerAvailability {
    PeerAvailability::Online
}

#[derive(Debug, Clone)]
pub(super) struct DormantPeer {
    pub device: DeviceInfo,
    pub fingerprint: String,
    pub origin_mm: Option<(f32, f32)>,
    pub preferred_edge: Option<Edge>,
    pub portal_slot: Option<EdgePortalSlot>,
}

#[derive(Debug)]
pub(super) struct ActiveDisplayProfile {
    pub conn_gen: u64,
    pub guard: DisplayProfileGuard,
}

#[derive(Debug)]
pub(super) struct ActivePrivacyCurtain {
    pub peer_id: DeviceId,
    pub conn_gen: u64,
    pub guard: Option<PrivacyCurtainGuard>,
    pub lock_on_disconnect_armed: bool,
    pub locally_dismissed: bool,
}

impl DeskHubRuntime {
    pub(super) fn has_any_active_or_reachable_peer(&self) -> bool {
        !self.peers.is_empty() || !self.dormant_peers.is_empty()
    }

    pub(super) fn peer_display_name(&self, id: &DeviceId) -> String {
        if let Some(peer) = self.peers.get(id) {
            return peer.session.remote_device().name.clone();
        }
        if let Some(placed) = self.engine.layout().get(id) {
            return placed.info.name.clone();
        }
        if let Some(dormant) = self.dormant_peers.get(id) {
            return dormant.device.name.clone();
        }
        id.to_string()
    }

    pub(super) fn peer_fingerprint_for(&self, id: &DeviceId) -> Option<String> {
        if let Some(peer) = self.peers.get(id) {
            return Some(peer.session.peer_key().to_ascii_lowercase());
        }
        self.dormant_peers
            .get(id)
            .map(|d| d.fingerprint.to_ascii_lowercase())
            .filter(|fp| !fp.is_empty())
    }

    /// Computes the effective crossing mode for `id` matching `DeskEngine`'s runtime resolution:
    /// `Portable`, dormant WAN peers, non-physical-capable peers, and portal-slot peers always
    /// resolve to `SlideScreen` while `configured_crossing_mode` preserves the saved preference.
    pub(super) fn effective_peer_crossing_mode(&self, id: &DeviceId) -> CrossingMode {
        if *id == self.local_device.id {
            return CrossingMode::Physical;
        }
        let physical_capable = self
            .engine
            .peer_state(id)
            .is_some_and(|p| p.physical_capable);
        let is_dormant = self.engine.peer_availability(id) == PeerAvailability::Dormant;
        if self.engine.workspace_mode() == WorkspaceMode::Portable
            || is_dormant
            || !physical_capable
            || self.engine.peer_portal_slot(id).is_some()
        {
            return CrossingMode::SlideScreen;
        }
        self.engine.peer_crossing_mode(id)
    }

    /// Computes `(effective_seam_edge, is_bridged)` from the local host to `target_id`.
    pub(super) fn peer_seam_info(&self, target_id: &DeviceId) -> (Option<Edge>, bool) {
        let layout = self.engine.layout();
        let seam = layout.bridged_seam_edge(&self.local_device.id, target_id, |cand| {
            self.engine.is_peer_reachable(cand)
        });
        let Some(edge) = seam else {
            return (None, false);
        };
        if layout.has_portal_slot(&self.local_device.id, target_id) {
            return (Some(edge), false);
        }
        let (Some(local), Some(target)) =
            (layout.get(&self.local_device.id), layout.get(target_id))
        else {
            return (Some(edge), false);
        };
        let direct_gap = match edge {
            Edge::Right => (target.left_mm() - local.right_mm()).abs(),
            Edge::Left => (local.left_mm() - target.right_mm()).abs(),
            Edge::Bottom => (target.top_mm() - local.bottom_mm()).abs(),
            Edge::Top => (local.top_mm() - target.bottom_mm()).abs(),
        };
        (Some(edge), direct_gap > SEAM_EPSILON_MM)
    }

    pub(super) fn build_hub_snapshot(&self) -> HubSnapshot {
        let portal_slots = self
            .engine
            .layout()
            .portal_slots_for_host(&self.local_device.id);
        HubSnapshot {
            workspace_mode: self.engine.workspace_mode(),
            slide_override_modifier: self.config.engine_config.resistance.slide_override_modifier,
            slide_override_active: self.engine.is_slide_override_active(),
            allow_privacy_curtain: self.config.allow_privacy_curtain,
            lock_on_remote_disconnect: self.config.lock_on_remote_disconnect,
            local_privacy_curtain: self.local_privacy_curtain_state(),
            active_focus: self.engine.focus().active_device.clone(),
            active_slide: self
                .engine
                .active_slide()
                .map(|(id, edge)| (id.clone(), edge)),
            peers: self.build_peer_snapshots(),
            portal_slots,
        }
    }

    pub(super) fn local_privacy_curtain_state(&self) -> PrivacyCurtainState {
        let supported = cfg!(any(target_os = "macos", target_os = "windows"));
        if let Some(ref active) = self.active_privacy_curtain {
            let escaped = active.locally_dismissed
                || active
                    .guard
                    .as_ref()
                    .is_some_and(PrivacyCurtainGuard::was_escaped_by_user);
            let curtain_active = active
                .guard
                .as_ref()
                .is_some_and(PrivacyCurtainGuard::is_active);
            PrivacyCurtainState {
                curtain_active,
                lock_on_disconnect_armed: active.lock_on_disconnect_armed && !escaped,
                locally_dismissed: escaped,
                supported,
                error: None,
            }
        } else {
            PrivacyCurtainState {
                curtain_active: false,
                lock_on_disconnect_armed: self.config.lock_on_remote_disconnect,
                locally_dismissed: false,
                supported,
                error: None,
            }
        }
    }

    pub(super) fn set_workspace_mode(&mut self, mode: WorkspaceMode) {
        self.config.workspace_mode = mode;
        let prev = self.engine.workspace_mode();
        self.dispatch_engine(EngineInput::SetWorkspaceMode(mode));
        if prev != mode {
            self.log_store.record(
                "info",
                "hub",
                format!("workspace mode switched: {prev:?} -> {mode:?}"),
            );
            let _ = self
                .notify_tx
                .send(HubNotification::WorkspaceModeChanged(mode));
            let _ = self
                .notify_tx
                .send(HubNotification::LayoutChanged(self.build_peer_snapshots()));
        }
    }

    pub(super) fn set_slide_override_modifier(&mut self, modifier: Option<KeyCode>) {
        self.config.engine_config.resistance.slide_override_modifier = modifier;
        self.engine.set_slide_override_modifier(modifier);
        self.sync_auto_alt_slide_override();
    }

    pub(super) fn set_slide_override_active(&mut self, active: bool) {
        self.explicit_slide_override_active = active;
        let effective = self.explicit_slide_override_active || self.auto_alt_slide_override;
        self.dispatch_engine(EngineInput::SetSlideOverrideActive { active: effective });
    }

    /// Auto-tracks either `AltLeft` or `AltRight` on local keyboard input whenever
    /// `slide_override_modifier` is configured to an Alt/Option key, guaranteeing zero stuck keys.
    pub(super) fn sync_auto_alt_slide_override(&mut self) {
        let tracks_alt = matches!(
            self.config.engine_config.resistance.slide_override_modifier,
            Some(KeyCode::AltLeft | KeyCode::AltRight)
        );
        let alt_held = tracks_alt
            && !self.engine.focus().is_remote()
            && !self.engine.remote_window_keyboard_capture()
            && (self.local_modifier_mask & (MODIFIER_ALT_LEFT | MODIFIER_ALT_RIGHT)) != 0;
        if self.auto_alt_slide_override != alt_held {
            self.auto_alt_slide_override = alt_held;
            let effective = self.explicit_slide_override_active || self.auto_alt_slide_override;
            self.dispatch_engine(EngineInput::SetSlideOverrideActive { active: effective });
        }
    }

    /// Clears transient local modifier-override state when focus leaves local or emergency-escapes.
    pub(super) fn clear_transient_slide_override(&mut self) {
        self.auto_alt_slide_override = false;
        self.local_modifier_mask = 0;
        if !self.explicit_slide_override_active {
            self.dispatch_engine(EngineInput::SetSlideOverrideActive { active: false });
        }
    }

    pub(super) fn upsert_reachable_peer(
        &mut self,
        device: DeviceInfo,
        fingerprint: &str,
        origin_mm: Option<(f32, f32)>,
        preferred_edge: Option<Edge>,
        portal_slot: Option<EdgePortalSlot>,
    ) {
        let device_id = device.id.clone();
        if device_id == self.local_device.id {
            return;
        }
        let fp = fingerprint.trim().to_ascii_lowercase();
        let effective_slot = portal_slot
            .and_then(EdgePortalSlot::normalized)
            .or_else(|| self.remembered_portal_slots.get(&device_id).copied())
            .or_else(|| (!fp.is_empty()).then(|| self.personal_portal_slot_for(&fp)).flatten());
        if let Some(slot) = effective_slot {
            self.remembered_portal_slots.insert(device_id.clone(), slot);
        }

        self.dormant_peers.insert(
            device_id.clone(),
            DormantPeer {
                device: device.clone(),
                fingerprint: fp.clone(),
                origin_mm,
                preferred_edge,
                portal_slot: effective_slot,
            },
        );

        if self.peers.contains_key(&device_id) {
            self.dispatch_engine(EngineInput::SetPeerReachable {
                device: device_id.clone(),
                reachable: true,
            });
            if let Some(slot) = portal_slot.and_then(EdgePortalSlot::normalized) {
                self.dispatch_engine(EngineInput::SetPeerPortalSlot {
                    device: device_id,
                    slot: Some(slot),
                });
            }
            let _ = self
                .notify_tx
                .send(HubNotification::LayoutChanged(self.build_peer_snapshots()));
            return;
        }

        let (ox, oy) = self.resolve_dormant_peer_origin(&device, &fp, origin_mm, preferred_edge);
        if let Err(err) = self
            .engine
            .upsert_reachable_peer(PlacedDevice::new(device, ox, oy), effective_slot)
        {
            let _ = self.notify_tx.send(HubNotification::Warning(format!(
                "注册跨网可达设备 `{device_id}` 失败: {err}"
            )));
            return;
        }
        self.engine.set_peer_physical_capable(&device_id, false);
        if !self.explicit_crossing_modes.contains_key(&device_id) {
            self.dispatch_engine(EngineInput::SetPeerCrossingMode {
                device: device_id,
                mode: CrossingMode::SlideScreen,
            });
        }
        let _ = self
            .notify_tx
            .send(HubNotification::LayoutChanged(self.build_peer_snapshots()));
    }

    fn resolve_dormant_peer_origin(
        &self,
        device: &DeviceInfo,
        fp: &str,
        explicit_origin: Option<(f32, f32)>,
        preferred_edge: Option<Edge>,
    ) -> (f32, f32) {
        if let Some((ox, oy)) = explicit_origin
            && ox.is_finite()
            && oy.is_finite()
        {
            return (ox, oy);
        }
        if !fp.is_empty()
            && let Some(pos) = self.personal_projected_position_for(fp, device)
        {
            return pos;
        }
        if let Some(&pos) = self.remembered_positions.get(&device.id) {
            return pos;
        }
        if let Some(existing) = self.engine.layout().get(&device.id) {
            return (existing.origin_x_mm, existing.origin_y_mm);
        }
        let edge = self.choose_free_edge(preferred_edge.unwrap_or(self.config.default_edge));
        let align = default_alignment_for_edge(edge);
        let mut preview: SpaceLayout = self.engine.layout().clone();
        if let Ok(placed) =
            preview.place_or_move_relative(device.clone(), &self.local_device.id, edge, align)
        {
            return (placed.origin_x_mm, placed.origin_y_mm);
        }
        (self.local_device.display.physical_width_mm, 0.0)
    }

    pub(super) fn remove_reachable_peer(&mut self, device_id: &DeviceId) {
        self.dormant_peers.remove(device_id);
        self.pending_dormant_wakes.remove(device_id);
        self.pending_dormant_slide_display.remove(device_id);
        if self.peers.contains_key(device_id) {
            self.dispatch_engine(EngineInput::SetPeerReachable {
                device: device_id.clone(),
                reachable: false,
            });
        } else {
            let now_ms = self.now_ms();
            self.dispatch_engine(EngineInput::SetPeerReachable {
                device: device_id.clone(),
                reachable: false,
            });
            let effects = self.engine.remove_peer_device(device_id, now_ms);
            for effect in effects {
                self.execute_effect(effect);
            }
        }
        let _ = self
            .notify_tx
            .send(HubNotification::LayoutChanged(self.build_peer_snapshots()));
    }

    /// If a disconnected peer is still marked WAN-reachable via `UpsertReachablePeer`,
    /// re-registers it in `DeskEngine` as dormant so it remains on the 2D canvas.
    pub(super) fn restore_dormant_peer_if_reachable(&mut self, peer_id: &DeviceId) {
        let Some(dormant) = self.dormant_peers.get(peer_id).cloned() else {
            return;
        };
        let (ox, oy) = self.resolve_dormant_peer_origin(
            &dormant.device,
            &dormant.fingerprint,
            dormant.origin_mm,
            dormant.preferred_edge,
        );
        let slot = self
            .remembered_portal_slots
            .get(peer_id)
            .copied()
            .or(dormant.portal_slot);
        if self
            .engine
            .upsert_reachable_peer(PlacedDevice::new(dormant.device, ox, oy), slot)
            .is_ok()
        {
            self.engine.set_peer_physical_capable(peer_id, false);
        }
    }

    pub(super) fn set_peer_portal_slot(
        &mut self,
        device_id: &DeviceId,
        slot: Option<EdgePortalSlot>,
    ) {
        if *device_id == self.local_device.id {
            return;
        }
        let normalized = match slot {
            Some(s) => {
                if let Some(valid) = s.normalized() {
                    Some(valid)
                } else {
                    let _ = self.notify_tx.send(HubNotification::Warning(format!(
                        "门户边段比例无效，已忽略对 `{device_id}` 的更新"
                    )));
                    return;
                }
            }
            None => None,
        };
        if let Some(s) = normalized {
            self.remembered_portal_slots.insert(device_id.clone(), s);
        } else {
            self.remembered_portal_slots.remove(device_id);
        }
        if let Some(dormant) = self.dormant_peers.get_mut(device_id) {
            dormant.portal_slot = normalized;
        }

        if self.engine.layout().get(device_id).is_some() {
            self.dispatch_engine(EngineInput::SetPeerPortalSlot {
                device: device_id.clone(),
                slot: normalized,
            });
        }

        let updated_at_ms = now_epoch_ms().max(self.portal_sync_updated_at_ms.saturating_add(1));
        self.portal_sync_updated_at_ms = updated_at_ms;
        if let Some(fp) = self.peer_fingerprint_for(device_id) {
            self.persist_personal_portal_slot(&fp, normalized, updated_at_ms);
        }

        self.broadcast_portal_layout_sync();
        let _ = self
            .notify_tx
            .send(HubNotification::LayoutChanged(self.build_peer_snapshots()));
    }

    pub(super) fn build_portal_layout_sync(&self) -> PortalLayoutSync {
        let mut slots: Vec<(DeviceId, DeviceId, EdgePortalSlot)> = self
            .remembered_portal_slots
            .iter()
            .map(|(target, slot)| (self.local_device.id.clone(), target.clone(), *slot))
            .collect();
        for ((host, target), slot) in &self.remote_portal_slots {
            if *host != self.local_device.id {
                slots.push((host.clone(), target.clone(), *slot));
            }
        }
        slots.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
        PortalLayoutSync {
            updated_at_ms: self.portal_sync_updated_at_ms.max(now_epoch_ms()),
            slots,
        }
    }

    pub(super) fn send_portal_layout_sync_to(&self, peer_id: &DeviceId) {
        let Some(peer) = self.peers.get(peer_id) else {
            return;
        };
        if !peer.supports_workspace_v1
            || self.effective_peer_policy(peer_id).relation == PeerRelation::CircleMember
        {
            return;
        }
        if self.remembered_portal_slots.is_empty() && self.remote_portal_slots.is_empty() {
            return;
        }
        let payload = self.build_portal_layout_sync();
        let _ = self.enqueue_control(
            peer_id,
            ControlMessage::PortalLayoutSync(Box::new(payload)),
        );
    }

    pub(super) fn broadcast_portal_layout_sync(&self) {
        let payload = self.build_portal_layout_sync();
        let msg = ControlMessage::PortalLayoutSync(Box::new(payload));
        for (id, peer) in &self.peers {
            if peer.supports_workspace_v1
                && self.effective_peer_policy(id).relation != PeerRelation::CircleMember
            {
                let _ = self.enqueue_control(id, msg.clone());
            }
        }
    }

    #[allow(clippy::too_many_lines)]
    pub(super) fn handle_incoming_portal_layout_sync(
        &mut self,
        from: &DeviceId,
        payload: PortalLayoutSync,
    ) {
        if let Some(peer) = self.peers.get_mut(from) {
            peer.supports_workspace_v1 = true;
        }
        if self.effective_peer_policy(from).relation == PeerRelation::CircleMember {
            return;
        }
        if payload.updated_at_ms < self.portal_sync_updated_at_ms {
            return;
        }
        let is_strictly_newer = payload.updated_at_ms > self.portal_sync_updated_at_ms;
        self.portal_sync_updated_at_ms = payload.updated_at_ms;

        // Track known DeviceId -> fingerprint mappings for optional PersonalSpace persistence.
        let mut fp_by_id: HashMap<DeviceId, String> = HashMap::new();
        if let Some(ref desk) = self.personal_desk {
            fp_by_id.insert(
                self.local_device.id.clone(),
                desk.space().local_fingerprint().full_hex(),
            );
        } else if !self.config.local_fingerprint.trim().is_empty() {
            fp_by_id.insert(
                self.local_device.id.clone(),
                self.config.local_fingerprint.trim().to_ascii_lowercase(),
            );
        }
        for (id, peer) in &self.peers {
            fp_by_id.insert(id.clone(), peer.session.peer_key().to_ascii_lowercase());
        }
        for (id, dormant) in &self.dormant_peers {
            if !dormant.fingerprint.is_empty() {
                fp_by_id
                    .entry(id.clone())
                    .or_insert_with(|| dormant.fingerprint.to_ascii_lowercase());
            }
        }

        let mut incoming_local: HashMap<DeviceId, EdgePortalSlot> = HashMap::new();
        let mut persist_updates: Vec<(String, String, Option<EdgePortalSlot>)> = Vec::new();
        let mut seen_hosts: HashSet<DeviceId> = HashSet::new();

        for (host, target, raw_slot) in &payload.slots {
            if host == target {
                continue;
            }
            let Some(slot) = raw_slot.normalized() else {
                continue;
            };
            seen_hosts.insert(host.clone());
            if *host == self.local_device.id {
                incoming_local.insert(target.clone(), slot);
            } else {
                self.remote_portal_slots
                    .insert((host.clone(), target.clone()), slot);
            }
            if let (Some(h_fp), Some(t_fp)) = (fp_by_id.get(host), fp_by_id.get(target)) {
                persist_updates.push((h_fp.clone(), t_fp.clone(), Some(slot)));
            }
        }

        // Only replace our own host's local bindings when the remote sync explicitly carries
        // bindings for our local device (or clears them on a strictly newer timestamp).
        if seen_hosts.contains(&self.local_device.id) {
            let stale_targets: Vec<DeviceId> = self
                .remembered_portal_slots
                .keys()
                .filter(|t| !incoming_local.contains_key(*t))
                .cloned()
                .collect();
            for stale in stale_targets {
                if is_strictly_newer {
                    self.remembered_portal_slots.remove(&stale);
                    if let Some(d) = self.dormant_peers.get_mut(&stale) {
                        d.portal_slot = None;
                    }
                    if self.engine.layout().get(&stale).is_some() {
                        self.dispatch_engine(EngineInput::SetPeerPortalSlot {
                            device: stale.clone(),
                            slot: None,
                        });
                    }
                    if let (Some(h_fp), Some(t_fp)) =
                        (fp_by_id.get(&self.local_device.id), fp_by_id.get(&stale))
                    {
                        persist_updates.push((h_fp.clone(), t_fp.clone(), None));
                    }
                }
            }
            for (target, slot) in incoming_local {
                self.remembered_portal_slots.insert(target.clone(), slot);
                if let Some(d) = self.dormant_peers.get_mut(&target) {
                    d.portal_slot = Some(slot);
                }
                if self.engine.layout().get(&target).is_some() {
                    self.dispatch_engine(EngineInput::SetPeerPortalSlot {
                        device: target,
                        slot: Some(slot),
                    });
                }
            }
        }

        if !persist_updates.is_empty() {
            self.persist_personal_portal_updates(persist_updates, payload.updated_at_ms);
        }

        let _ = self.notify_tx.send(HubNotification::PortalLayoutSynced {
            from: from.clone(),
            payload: Box::new(payload),
        });
        let _ = self
            .notify_tx
            .send(HubNotification::LayoutChanged(self.build_peer_snapshots()));
    }

    pub(super) fn wake_remote_display(&mut self, device_id: DeviceId, slide_in: bool) {
        self.next_wake_req_id = self.next_wake_req_id.wrapping_add(1);
        let request_id = self.next_wake_req_id;

        if let Some(peer) = self.peers.get(&device_id) {
            if !peer.supports_workspace_v1 {
                let _ = self.notify_tx.send(HubNotification::WakeDisplayResult {
                    device_id,
                    result: WakeDisplayResult {
                        request_id,
                        awake: false,
                        screen_locked: false,
                        error: Some(
                            "platform_unsupported: 对端版本过旧，不支持远程唤醒屏幕".to_owned(),
                        ),
                    },
                });
                return;
            }
            let _ = self.notify_tx.send(HubNotification::WakeDisplayRequested {
                device_id: device_id.clone(),
                request_id,
                slide_in,
                needs_connect: false,
            });
            let _ = self.enqueue_control(
                &device_id,
                ControlMessage::WakeDisplay(Box::new(WakeDisplay {
                    request_id,
                    reason: Some(if slide_in { "slide_in" } else { "explicit_wake" }.to_owned()),
                })),
            );
            return;
        }

        if self.dormant_peers.contains_key(&device_id) {
            self.pending_dormant_wakes
                .insert(device_id.clone(), (request_id, slide_in));
            let _ = self.notify_tx.send(HubNotification::WakeDisplayRequested {
                device_id,
                request_id,
                slide_in,
                needs_connect: true,
            });
            return;
        }

        let _ = self.notify_tx.send(HubNotification::WakeDisplayResult {
            device_id,
            result: WakeDisplayResult {
                request_id,
                awake: false,
                screen_locked: false,
                error: Some("device_offline: 目标设备当前离线".to_owned()),
            },
        });
    }

    pub(super) fn flush_pending_dormant_wake(&mut self, peer_id: &DeviceId) {
        let Some((request_id, slide_in)) = self.pending_dormant_wakes.remove(peer_id) else {
            return;
        };
        if !self
            .peers
            .get(peer_id)
            .is_some_and(|p| p.supports_workspace_v1)
        {
            return;
        }
        let _ = self.enqueue_control(
            peer_id,
            ControlMessage::WakeDisplay(Box::new(WakeDisplay {
                request_id,
                reason: Some(if slide_in { "slide_in" } else { "explicit_wake" }.to_owned()),
            })),
        );
    }

    pub(super) fn handle_incoming_wake_display(
        &mut self,
        peer_id: &DeviceId,
        conn_gen: u64,
        req: &WakeDisplay,
    ) {
        if let Some(peer) = self.peers.get_mut(peer_id) {
            peer.supports_workspace_v1 = true;
        }
        if matches!(
            self.local_device.platform,
            Platform::Android | Platform::Ios
        ) {
            let _ = self.enqueue_control(
                peer_id,
                ControlMessage::WakeDisplayResult(Box::new(WakeDisplayResult {
                    request_id: req.request_id,
                    awake: false,
                    screen_locked: !self.screen_active,
                    error: Some(
                        "platform_unsupported: 移动设备息屏时不支持远程唤醒".to_owned(),
                    ),
                })),
            );
            return;
        }
        let allowed = self.effective_peer_policy(peer_id).input_control
            || (self.config.allow_agent && self.effective_agent_policy_for(peer_id).screenshot);
        if !allowed {
            let _ = self.enqueue_control(
                peer_id,
                ControlMessage::WakeDisplayResult(Box::new(WakeDisplayResult {
                    request_id: req.request_id,
                    awake: false,
                    screen_locked: false,
                    error: Some("user_denied: 远端控制或屏幕访问权限未开启".to_owned()),
                })),
            );
            return;
        }
        let wire_tx = self.wire_tx.clone();
        let peer_id = peer_id.clone();
        let request_id = req.request_id;
        tokio::spawn(async move {
            let result = tokio::task::spawn_blocking(unbezel_platform::wake_display)
                .await
                .unwrap_or_else(|e| Err(format!("wake_display task panicked: {e}")));
            let _ = wire_tx.send(PeerWireEvent::LocalDisplayWakeFinished {
                peer_id,
                conn_gen,
                request_id,
                result,
            });
        });
    }

    pub(super) fn finish_local_display_wake(
        &mut self,
        peer_id: &DeviceId,
        conn_gen: u64,
        request_id: u64,
        result: Result<(), String>,
    ) {
        if self
            .peers
            .get(peer_id)
            .is_none_or(|p| p.conn_gen != conn_gen)
        {
            return;
        }
        let ack = match result {
            Ok(()) => {
                self.set_screen_active(true);
                self.log_store.record(
                    "info",
                    "hub",
                    format!("woke local display on remote request from `{peer_id}` (req={request_id})"),
                );
                WakeDisplayResult {
                    request_id,
                    awake: true,
                    screen_locked: false,
                    error: None,
                }
            }
            Err(err) => {
                self.log_store.record(
                    "warn",
                    "hub",
                    format!("failed to wake local display for `{peer_id}` (req={request_id}): {err}"),
                );
                WakeDisplayResult {
                    request_id,
                    awake: false,
                    screen_locked: false,
                    error: Some(err),
                }
            }
        };
        let _ = self.enqueue_control(
            peer_id,
            ControlMessage::WakeDisplayResult(Box::new(ack)),
        );
    }

    pub(super) fn handle_incoming_wake_display_result(
        &mut self,
        peer_id: &DeviceId,
        result: WakeDisplayResult,
    ) {
        if let Some(peer) = self.peers.get_mut(peer_id) {
            peer.supports_workspace_v1 = true;
        }
        let now_ms = self.now_ms();
        let awake = result.awake;
        self.dispatch_engine(EngineInput::WakeDisplayResult {
            device: peer_id.clone(),
            result: result.clone(),
            now_ms,
        });
        if awake {
            let _ = self
                .notify_tx
                .send(HubNotification::LayoutChanged(self.build_peer_snapshots()));
        }
        let _ = self.notify_tx.send(HubNotification::WakeDisplayResult {
            device_id: peer_id.clone(),
            result,
        });
    }

    pub(super) fn set_remote_display_profile(
        &mut self,
        device_id: DeviceId,
        display_index: u32,
        width: u32,
        height: u32,
        scale_factor: f32,
        restore: bool,
    ) {
        self.next_display_profile_req_id = self.next_display_profile_req_id.wrapping_add(1);
        let request_id = self.next_display_profile_req_id;
        let req = if restore {
            DisplayProfileRequest::restore(request_id, display_index)
        } else {
            DisplayProfileRequest::adapt(request_id, display_index, width, height, scale_factor)
        };
        if !req.is_valid() {
            let _ = self.notify_tx.send(HubNotification::DisplayProfileChanged {
                device_id,
                is_local: false,
                ack: DisplayProfileAck {
                    request_id,
                    display_index,
                    applied: false,
                    restored: restore,
                    actual_width: 0,
                    actual_height: 0,
                    actual_scale_factor: 1.0,
                    error: Some("invalid_argument: 显示器分辨率或缩放比例无效".to_owned()),
                },
            });
            return;
        }
        let Some(peer) = self.peers.get(&device_id) else {
            let _ = self.notify_tx.send(HubNotification::DisplayProfileChanged {
                device_id,
                is_local: false,
                ack: DisplayProfileAck {
                    request_id,
                    display_index,
                    applied: false,
                    restored: restore,
                    actual_width: 0,
                    actual_height: 0,
                    actual_scale_factor: 1.0,
                    error: Some("device_offline: 目标设备未连接".to_owned()),
                },
            });
            return;
        };
        if !peer.supports_workspace_v1 {
            let _ = self.notify_tx.send(HubNotification::DisplayProfileChanged {
                device_id,
                is_local: false,
                ack: DisplayProfileAck {
                    request_id,
                    display_index,
                    applied: false,
                    restored: restore,
                    actual_width: 0,
                    actual_height: 0,
                    actual_scale_factor: 1.0,
                    error: Some(
                        "platform_unsupported: 对端版本过旧，不支持自适应分辨率".to_owned(),
                    ),
                },
            });
            return;
        }
        let _ = self.enqueue_control(
            &device_id,
            ControlMessage::DisplayProfileRequest(Box::new(req)),
        );
    }

    #[allow(clippy::too_many_lines)]
    pub(super) fn handle_incoming_display_profile_request(
        &mut self,
        peer_id: &DeviceId,
        conn_gen: u64,
        req: DisplayProfileRequest,
    ) {
        if let Some(peer) = self.peers.get_mut(peer_id) {
            peer.supports_workspace_v1 = true;
        }
        if matches!(
            self.local_device.platform,
            Platform::Android | Platform::Ios
        ) {
            let _ = self.enqueue_control(
                peer_id,
                ControlMessage::DisplayProfileAck(Box::new(DisplayProfileAck {
                    request_id: req.request_id,
                    display_index: req.display_index,
                    applied: false,
                    restored: req.restore,
                    actual_width: self.local_device.display.pixel_width,
                    actual_height: self.local_device.display.pixel_height,
                    actual_scale_factor: self.local_device.display.scale_factor,
                    error: Some(
                        "platform_unsupported: 移动设备不支持远程修改屏幕分辨率".to_owned(),
                    ),
                })),
            );
            return;
        }
        let peer_policy = self.effective_peer_policy(peer_id);
        let agent_policy = self.effective_agent_policy_for(peer_id);
        let allowed = peer_policy.relation != PeerRelation::CircleMember
            && peer_policy.input_control
            && self.config.allow_agent
            && agent_policy.screenshot;
        if !allowed || !req.is_valid() {
            let error = if allowed {
                "invalid_argument: 显示器分辨率参数无效".to_owned()
            } else {
                "user_denied: 对端未开放远程屏幕与控制权限".to_owned()
            };
            let _ = self.enqueue_control(
                peer_id,
                ControlMessage::DisplayProfileAck(Box::new(DisplayProfileAck {
                    request_id: req.request_id,
                    display_index: req.display_index,
                    applied: false,
                    restored: req.restore,
                    actual_width: self.local_device.display.pixel_width,
                    actual_height: self.local_device.display.pixel_height,
                    actual_scale_factor: self.local_device.display.scale_factor,
                    error: Some(error),
                })),
            );
            return;
        }

        if req.restore {
            let removed = self
                .active_display_profiles
                .remove(&(peer_id.clone(), req.display_index));
            let wire_tx = self.wire_tx.clone();
            let peer_id = peer_id.clone();
            let request_id = req.request_id;
            let display_index = req.display_index;
            let fallback_display = self.local_device.display;
            tokio::spawn(async move {
                let (actual_w, actual_h, actual_scale, error) = if let Some(entry) = removed {
                    let orig = entry.guard.change().original;
                    let res = tokio::task::spawn_blocking(move || entry.guard.restore())
                        .await
                        .unwrap_or_else(|e| Err(format!("restore task panicked: {e}")));
                    (
                        orig.logical_width,
                        orig.logical_height,
                        orig.scale_factor,
                        res.err(),
                    )
                } else {
                    (
                        fallback_display.pixel_width,
                        fallback_display.pixel_height,
                        fallback_display.scale_factor,
                        None,
                    )
                };
                let _ = wire_tx.send(PeerWireEvent::DisplayProfileRestored {
                    peer_id,
                    conn_gen,
                    request_id,
                    display_index,
                    actual_width: actual_w,
                    actual_height: actual_h,
                    actual_scale_factor: actual_scale,
                    error,
                });
            });
            return;
        }

        let wire_tx = self.wire_tx.clone();
        let peer_id = peer_id.clone();
        tokio::spawn(async move {
            let result = tokio::task::spawn_blocking(move || {
                unbezel_platform::negotiate_display_profile(
                    req.display_index,
                    req.width,
                    req.height,
                    req.scale_factor,
                )
            })
            .await
            .unwrap_or_else(|e| Err(format!("display profile task panicked: {e}")));
            let _ = wire_tx.send(PeerWireEvent::DisplayProfileNegotiated {
                peer_id,
                conn_gen,
                request_id: req.request_id,
                display_index: req.display_index,
                result,
            });
        });
    }

    pub(super) fn finish_display_profile_negotiated(
        &mut self,
        peer_id: &DeviceId,
        conn_gen: u64,
        request_id: u64,
        display_index: u32,
        result: Result<DisplayProfileGuard, String>,
    ) {
        let peer_still_current = self
            .peers
            .get(peer_id)
            .is_some_and(|p| p.conn_gen == conn_gen);
        match result {
            Ok(guard) => {
                if !peer_still_current {
                    // Peer disconnected mid-negotiation: unconditionally restore immediately!
                    tokio::task::spawn_blocking(move || {
                        let _ = guard.restore();
                    });
                    return;
                }
                let change = guard.change();
                self.active_display_profiles.insert(
                    (peer_id.clone(), display_index),
                    ActiveDisplayProfile { conn_gen, guard },
                );
                let _ = self.usp_streams.reconfigure_sender_resolution(
                    peer_id,
                    display_index,
                    change.applied.pixel_width,
                    change.applied.pixel_height,
                    Some(change.applied.scale_factor),
                );
                let ack = DisplayProfileAck {
                    request_id,
                    display_index,
                    applied: true,
                    restored: false,
                    actual_width: change.applied.logical_width,
                    actual_height: change.applied.logical_height,
                    actual_scale_factor: change.applied.scale_factor,
                    error: None,
                };
                self.log_store.record(
                    "info",
                    "hub",
                    format!(
                        "adapted display #{display_index} for `{peer_id}`: {}x{} @ {:.2}x (changed={})",
                        change.applied.logical_width,
                        change.applied.logical_height,
                        change.applied.scale_factor,
                        change.changed
                    ),
                );
                let _ = self.enqueue_control(
                    peer_id,
                    ControlMessage::DisplayProfileAck(Box::new(ack.clone())),
                );
                let _ = self.notify_tx.send(HubNotification::DisplayProfileChanged {
                    device_id: self.local_device.id.clone(),
                    is_local: true,
                    ack,
                });
            }
            Err(err) => {
                if !peer_still_current {
                    return;
                }
                let ack = DisplayProfileAck {
                    request_id,
                    display_index,
                    applied: false,
                    restored: false,
                    actual_width: self.local_device.display.pixel_width,
                    actual_height: self.local_device.display.pixel_height,
                    actual_scale_factor: self.local_device.display.scale_factor,
                    error: Some(err),
                };
                let _ = self.enqueue_control(
                    peer_id,
                    ControlMessage::DisplayProfileAck(Box::new(ack)),
                );
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn finish_display_profile_restored(
        &mut self,
        peer_id: &DeviceId,
        conn_gen: u64,
        request_id: u64,
        display_index: u32,
        actual_width: u32,
        actual_height: u32,
        actual_scale_factor: f32,
        error: Option<String>,
    ) {
        let pixel_w = ((actual_width as f32) * actual_scale_factor.max(1.0)).round() as u32;
        let pixel_h = ((actual_height as f32) * actual_scale_factor.max(1.0)).round() as u32;
        let _ = self.usp_streams.reconfigure_sender_resolution(
            peer_id,
            display_index,
            pixel_w.max(actual_width),
            pixel_h.max(actual_height),
            Some(actual_scale_factor),
        );
        let ack = DisplayProfileAck {
            request_id,
            display_index,
            applied: error.is_none(),
            restored: true,
            actual_width,
            actual_height,
            actual_scale_factor,
            error,
        };
        if self
            .peers
            .get(peer_id)
            .is_some_and(|p| p.conn_gen == conn_gen)
        {
            let _ = self.enqueue_control(
                peer_id,
                ControlMessage::DisplayProfileAck(Box::new(ack.clone())),
            );
        }
        let _ = self.notify_tx.send(HubNotification::DisplayProfileChanged {
            device_id: self.local_device.id.clone(),
            is_local: true,
            ack,
        });
    }

    pub(super) fn handle_incoming_display_profile_ack(
        &mut self,
        peer_id: &DeviceId,
        ack: DisplayProfileAck,
    ) {
        if let Some(peer) = self.peers.get_mut(peer_id) {
            peer.supports_workspace_v1 = true;
        }
        let _ = self.notify_tx.send(HubNotification::DisplayProfileChanged {
            device_id: peer_id.clone(),
            is_local: false,
            ack,
        });
    }

    /// Restores and drops all RAII `DisplayProfileGuard` entries owned by `peer_id` (or all if `None`).
    pub(super) fn restore_display_profiles_for_peer(&mut self, peer_id: Option<&DeviceId>) {
        let keys: Vec<(DeviceId, u32)> = self
            .active_display_profiles
            .keys()
            .filter(|(id, _)| peer_id.is_none_or(|p| p == id))
            .cloned()
            .collect();
        for key in keys {
            if let Some(entry) = self.active_display_profiles.remove(&key) {
                let display_index = key.1;
                let orig = entry.guard.change().original;
                // Drop restores synchronously; offload only if tokio runtime is available,
                // otherwise Drop restores inline.
                let _ = entry.guard.restore();
                let _ = self.notify_tx.send(HubNotification::DisplayProfileChanged {
                    device_id: self.local_device.id.clone(),
                    is_local: true,
                    ack: DisplayProfileAck {
                        request_id: 0,
                        display_index,
                        applied: true,
                        restored: true,
                        actual_width: orig.logical_width,
                        actual_height: orig.logical_height,
                        actual_scale_factor: orig.scale_factor,
                        error: None,
                    },
                });
            }
        }
    }

    pub(super) fn set_privacy_settings(
        &mut self,
        allow_privacy_curtain: bool,
        lock_on_remote_disconnect: bool,
    ) {
        self.config.allow_privacy_curtain = allow_privacy_curtain;
        self.config.lock_on_remote_disconnect = lock_on_remote_disconnect;

        if !allow_privacy_curtain
            && let Some(active) = self.active_privacy_curtain.as_mut()
            && let Some(guard) = active.guard.take()
        {
            guard.disable_without_lock();
            let peer_id = active.peer_id.clone();
            let state = self.local_privacy_curtain_state();
            let _ = self.enqueue_control(
                &peer_id,
                ControlMessage::PrivacyCurtainState(Box::new(state.clone())),
            );
            let _ = self.notify_tx.send(HubNotification::PrivacyCurtainChanged {
                device_id: self.local_device.id.clone(),
                is_local: true,
                state,
            });
        } else if let Some(active) = self.active_privacy_curtain.as_mut() {
            if lock_on_remote_disconnect {
                active.lock_on_disconnect_armed = true;
            }
            let state = self.local_privacy_curtain_state();
            let _ = self.notify_tx.send(HubNotification::PrivacyCurtainChanged {
                device_id: self.local_device.id.clone(),
                is_local: true,
                state,
            });
        }
    }

    pub(super) fn set_remote_privacy_curtain(
        &mut self,
        device_id: DeviceId,
        config: PrivacyCurtainConfig,
    ) {
        let Some(peer) = self.peers.get(&device_id) else {
            let _ = self.notify_tx.send(HubNotification::PrivacyCurtainChanged {
                device_id,
                is_local: false,
                state: PrivacyCurtainState {
                    curtain_active: false,
                    lock_on_disconnect_armed: false,
                    locally_dismissed: false,
                    supported: false,
                    error: Some("device_offline: 目标设备未连接".to_owned()),
                },
            });
            return;
        };
        if !peer.supports_workspace_v1 {
            let _ = self.notify_tx.send(HubNotification::PrivacyCurtainChanged {
                device_id,
                is_local: false,
                state: PrivacyCurtainState {
                    curtain_active: false,
                    lock_on_disconnect_armed: false,
                    locally_dismissed: false,
                    supported: false,
                    error: Some(
                        "platform_unsupported: 对端版本过旧，不支持隐私黑屏".to_owned(),
                    ),
                },
            });
            return;
        }
        let _ = self.enqueue_control(&device_id, ControlMessage::PrivacyCurtainRequest(config));
    }

    #[allow(clippy::too_many_lines)]
    pub(super) fn handle_incoming_privacy_curtain_request(
        &mut self,
        peer_id: &DeviceId,
        conn_gen: u64,
        config: PrivacyCurtainConfig,
    ) {
        if let Some(peer) = self.peers.get_mut(peer_id) {
            peer.supports_workspace_v1 = true;
        }
        if matches!(
            self.local_device.platform,
            Platform::Android | Platform::Ios
        ) {
            let _ = self.enqueue_control(
                peer_id,
                ControlMessage::PrivacyCurtainState(Box::new(PrivacyCurtainState {
                    curtain_active: false,
                    lock_on_disconnect_armed: false,
                    locally_dismissed: false,
                    supported: false,
                    error: Some(
                        "platform_unsupported: 移动设备不支持隐私黑屏遮罩".to_owned(),
                    ),
                })),
            );
            return;
        }
        let supported = cfg!(any(target_os = "macos", target_os = "windows"));
        let peer_policy = self.effective_peer_policy(peer_id);
        let allowed_peer = peer_policy.relation != PeerRelation::CircleMember
            && peer_policy.input_control;
        if !allowed_peer {
            let _ = self.enqueue_control(
                peer_id,
                ControlMessage::PrivacyCurtainState(Box::new(PrivacyCurtainState {
                    curtain_active: false,
                    lock_on_disconnect_armed: false,
                    locally_dismissed: false,
                    supported,
                    error: Some("user_denied: 对端未开放远程控制权限".to_owned()),
                })),
            );
            return;
        }

        let effective_lock = config.lock_on_disconnect || self.config.lock_on_remote_disconnect;

        if !config.mask_display {
            // Turning off privacy mask mid-session must NOT lock the screen.
            if let Some(mut active) = self.active_privacy_curtain.take() {
                if let Some(guard) = active.guard.take() {
                    guard.disable_without_lock();
                }
                if active.peer_id == *peer_id && effective_lock {
                    self.active_privacy_curtain = Some(ActivePrivacyCurtain {
                        peer_id: peer_id.clone(),
                        conn_gen,
                        guard: None,
                        lock_on_disconnect_armed: true,
                        locally_dismissed: active.locally_dismissed,
                    });
                }
            } else if effective_lock {
                self.active_privacy_curtain = Some(ActivePrivacyCurtain {
                    peer_id: peer_id.clone(),
                    conn_gen,
                    guard: None,
                    lock_on_disconnect_armed: true,
                    locally_dismissed: self.locally_escaped_peers.contains(peer_id),
                });
            }
            let state = self.local_privacy_curtain_state();
            let _ = self.enqueue_control(
                peer_id,
                ControlMessage::PrivacyCurtainState(Box::new(state.clone())),
            );
            let _ = self.notify_tx.send(HubNotification::PrivacyCurtainChanged {
                device_id: self.local_device.id.clone(),
                is_local: true,
                state,
            });
            return;
        }

        if !self.config.allow_privacy_curtain {
            if effective_lock {
                self.active_privacy_curtain = Some(ActivePrivacyCurtain {
                    peer_id: peer_id.clone(),
                    conn_gen,
                    guard: None,
                    lock_on_disconnect_armed: true,
                    locally_dismissed: self.locally_escaped_peers.contains(peer_id),
                });
            }
            let state = PrivacyCurtainState {
                curtain_active: false,
                lock_on_disconnect_armed: effective_lock,
                locally_dismissed: false,
                supported,
                error: Some("user_denied: 对端未开启「远控时开启隐私黑屏」".to_owned()),
            };
            let _ = self.enqueue_control(
                peer_id,
                ControlMessage::PrivacyCurtainState(Box::new(state.clone())),
            );
            let _ = self.notify_tx.send(HubNotification::PrivacyCurtainChanged {
                device_id: self.local_device.id.clone(),
                is_local: true,
                state,
            });
            return;
        }

        // Disable any prior curtain without locking before activating the new one.
        if let Some(mut prev) = self.active_privacy_curtain.take()
            && let Some(guard) = prev.guard.take()
        {
            guard.disable_without_lock();
        }
        self.locally_escaped_peers.remove(peer_id);

        let escape_tx = self.wire_tx.clone();
        let escape_peer = peer_id.clone();
        let on_local_escape = Arc::new(move || {
            let _ = escape_tx.send(PeerWireEvent::PrivacyCurtainLocallyEscaped {
                peer_id: escape_peer.clone(),
                conn_gen,
            });
        });

        let wire_tx = self.wire_tx.clone();
        let peer_id = peer_id.clone();
        tokio::spawn(async move {
            let cfg = PlatformPrivacyCurtainConfig {
                hint_text: PRIVACY_CURTAIN_HINT.to_owned(),
                on_local_escape: Some(on_local_escape),
                lock_on_drop: effective_lock,
            };
            let result =
                tokio::task::spawn_blocking(move || PrivacyCurtainGuard::enable_with_config(cfg))
                    .await
                    .unwrap_or_else(|e| Err(format!("privacy curtain task panicked: {e}")));
            let _ = wire_tx.send(PeerWireEvent::PrivacyCurtainActivated {
                peer_id,
                conn_gen,
                lock_on_disconnect_armed: effective_lock,
                result,
            });
        });
    }

    pub(super) fn finish_privacy_curtain_activated(
        &mut self,
        peer_id: &DeviceId,
        conn_gen: u64,
        lock_on_disconnect_armed: bool,
        result: Result<PrivacyCurtainGuard, String>,
    ) {
        let peer_still_current = self
            .peers
            .get(peer_id)
            .is_some_and(|p| p.conn_gen == conn_gen);
        match result {
            Ok(guard) => {
                if !peer_still_current || !self.config.allow_privacy_curtain {
                    guard.disable_without_lock();
                    return;
                }
                self.active_privacy_curtain = Some(ActivePrivacyCurtain {
                    peer_id: peer_id.clone(),
                    conn_gen,
                    guard: Some(guard),
                    lock_on_disconnect_armed,
                    locally_dismissed: false,
                });
                let state = self.local_privacy_curtain_state();
                self.log_store.record(
                    "info",
                    "hub",
                    format!(
                        "privacy curtain enabled for controller `{peer_id}` (lock_on_disconnect={lock_on_disconnect_armed})"
                    ),
                );
                let _ = self.enqueue_control(
                    peer_id,
                    ControlMessage::PrivacyCurtainState(Box::new(state.clone())),
                );
                let _ = self.notify_tx.send(HubNotification::PrivacyCurtainChanged {
                    device_id: self.local_device.id.clone(),
                    is_local: true,
                    state,
                });
            }
            Err(err) => {
                if !peer_still_current {
                    return;
                }
                if lock_on_disconnect_armed {
                    self.active_privacy_curtain = Some(ActivePrivacyCurtain {
                        peer_id: peer_id.clone(),
                        conn_gen,
                        guard: None,
                        lock_on_disconnect_armed: true,
                        locally_dismissed: false,
                    });
                }
                let state = PrivacyCurtainState {
                    curtain_active: false,
                    lock_on_disconnect_armed,
                    locally_dismissed: false,
                    supported: false,
                    error: Some(err),
                };
                let _ = self.enqueue_control(
                    peer_id,
                    ControlMessage::PrivacyCurtainState(Box::new(state.clone())),
                );
                let _ = self.notify_tx.send(HubNotification::PrivacyCurtainChanged {
                    device_id: self.local_device.id.clone(),
                    is_local: true,
                    state,
                });
            }
        }
    }

    pub(super) fn handle_privacy_curtain_locally_escaped(
        &mut self,
        peer_id: &DeviceId,
        conn_gen: u64,
    ) {
        self.locally_escaped_peers.insert(peer_id.clone());
        let matches_active = self
            .active_privacy_curtain
            .as_ref()
            .is_some_and(|c| c.peer_id == *peer_id && c.conn_gen == conn_gen);
        if matches_active && let Some(mut active) = self.active_privacy_curtain.take() {
            if let Some(guard) = active.guard.take() {
                guard.disable_without_lock();
            }
            active.locally_dismissed = true;
            active.lock_on_disconnect_armed = false;
        }
        let state = PrivacyCurtainState {
            curtain_active: false,
            lock_on_disconnect_armed: false,
            locally_dismissed: true,
            supported: cfg!(any(target_os = "macos", target_os = "windows")),
            error: None,
        };
        self.log_store.record(
            "info",
            "hub",
            format!("local physical user dismissed privacy curtain via Esc×3 (controller `{peer_id}`)"),
        );
        if self
            .peers
            .get(peer_id)
            .is_some_and(|p| p.conn_gen == conn_gen)
        {
            let _ = self.enqueue_control(
                peer_id,
                ControlMessage::PrivacyCurtainState(Box::new(state.clone())),
            );
        }
        let _ = self.notify_tx.send(HubNotification::PrivacyCurtainChanged {
            device_id: self.local_device.id.clone(),
            is_local: true,
            state,
        });
    }

    pub(super) fn handle_incoming_privacy_curtain_state(
        &mut self,
        peer_id: &DeviceId,
        state: PrivacyCurtainState,
    ) {
        if let Some(peer) = self.peers.get_mut(peer_id) {
            peer.supports_workspace_v1 = true;
        }
        self.remote_privacy_states
            .insert(peer_id.clone(), state.clone());
        let _ = self.notify_tx.send(HubNotification::PrivacyCurtainChanged {
            device_id: peer_id.clone(),
            is_local: false,
            state,
        });
    }

    /// Tears down any active privacy curtain owned by `peer_id` (or any peer when `None`) and,
    /// when `allow_lock_on_disconnect == true`, locks the local OS session if armed and not
    /// locally dismissed via `Esc×3`.
    pub(super) fn teardown_privacy_curtain_for_peer(
        &mut self,
        peer_id: Option<&DeviceId>,
        allow_lock_on_disconnect: bool,
    ) {
        let mut locked_already = false;
        let matching_curtain = self
            .active_privacy_curtain
            .as_ref()
            .is_some_and(|c| peer_id.is_none_or(|p| *p == c.peer_id));
        if matching_curtain && let Some(mut active) = self.active_privacy_curtain.take() {
            let escaped = active.locally_dismissed
                || self.locally_escaped_peers.contains(&active.peer_id)
                || active
                    .guard
                    .as_ref()
                    .is_some_and(PrivacyCurtainGuard::was_escaped_by_user);
            let should_lock = allow_lock_on_disconnect
                && (active.lock_on_disconnect_armed || self.config.lock_on_remote_disconnect)
                && !escaped;
            if let Some(guard) = active.guard.take() {
                if should_lock {
                    // `disable` tears down curtain and locks screen if `lock_on_drop` was set;
                    // if `lock_on_drop` was false (e.g. enabled later via host settings), trigger lock explicitly.
                    guard.disable_without_lock();
                    locked_already = true;
                    tokio::task::spawn_blocking(|| {
                        let _ = unbezel_platform::lock_screen();
                    });
                } else {
                    guard.disable_without_lock();
                }
            } else if should_lock {
                locked_already = true;
                tokio::task::spawn_blocking(|| {
                    let _ = unbezel_platform::lock_screen();
                });
            }
            let _ = self.notify_tx.send(HubNotification::PrivacyCurtainChanged {
                device_id: self.local_device.id.clone(),
                is_local: true,
                state: self.local_privacy_curtain_state(),
            });
        }

        if !locked_already
            && allow_lock_on_disconnect
            && self.config.lock_on_remote_disconnect
            && let Some(id) = peer_id
            && self.had_remote_control_peers.contains(id)
            && !self.locally_escaped_peers.contains(id)
        {
            tokio::task::spawn_blocking(|| {
                let _ = unbezel_platform::lock_screen();
            });
        }
    }

    pub(super) fn teardown_privacy_curtain_on_shutdown(&mut self) {
        if let Some(mut active) = self.active_privacy_curtain.take()
            && let Some(guard) = active.guard.take()
        {
            guard.disable_without_lock();
        }
    }

    pub(super) fn record_view_mode_handoff(
        &mut self,
        target: DeviceId,
        from: CrossingMode,
        to: CrossingMode,
    ) {
        let detail = format!("view mode handoff: {from:?} -> {to:?}");
        self.flight.record_event(
            self.now_ms(),
            FlightEventKind::FocusChanged,
            Some(target.as_str()),
            detail.clone(),
        );
        self.log_store
            .record("info", "focus", format!("peer `{target}` {detail}"));
        let _ = self
            .notify_tx
            .send(HubNotification::ViewModeHandoff { target, from, to });
        let _ = self
            .notify_tx
            .send(HubNotification::LayoutChanged(self.build_peer_snapshots()));
    }
}
