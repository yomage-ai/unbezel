//! Desktop drag handoff. Only the local OS supplies source paths. The peer
//! sees relative names and can fetch a committed offer once, on this connection.
use super::{
    Arc, ButtonState, ControlMessage, CrossingMode, DeskHubRuntime, DeviceId, DeviceMode,
    DropReply, Duration, Edge, EngineInput, FileBatch, FileEntry, HashMap, HubNotification,
    Instant, KeyCode, KeyState, MouseButton, OnceLock, PathBuf, PayloadId, PeerWireEvent,
    SharedTableKind, collect_transfer_files, file_clipboard,
};
use unbezel_platform::DragControl;
use unbezel_proto::{
    FocusReason, PeerRelation,
    payload::{DragTarget, FileDrag},
};

pub(super) const PROBE: &str = "__unbezel_cap_native_drag_v1__";
const TTL: Duration = Duration::from_secs(120);

pub(super) fn cancel(id: PayloadId) -> ControlMessage {
    ControlMessage::FileDrag(Box::new(FileDrag::Cancel { id }))
}

#[derive(Default)]
pub(super) struct State {
    sequence: u64,
    edge: Option<(u64, f32, f32)>,
    press_epoch: u64,
    probing: bool,
    probe_point: Option<(f32, f32, f32, f32)>,
    edge_paths: Vec<PathBuf>,
    physical: Option<PayloadId>,
    physical_press: Option<DeviceId>,
    pull: Option<(DeviceId, u64, Instant)>,
    injected_press: Option<(DeviceId, Option<u64>)>,
    sending: HashMap<PayloadId, Outgoing>,
    receiving: HashMap<(DeviceId, PayloadId), Incoming>,
}

#[cfg(test)]
impl State {
    pub(super) fn set_injected_press_for_test(&mut self, peer: DeviceId, baseline: Option<u64>) {
        self.injected_press = Some((peer, baseline));
    }

    pub(super) fn has_sending_for_test(&self) -> bool {
        !self.sending.is_empty()
    }
}

struct Outgoing {
    peer: DeviceId,
    generation: u64,
    started: Instant,
    target: DragTarget,
    files: Option<Vec<(String, PathBuf)>>,
}

struct Incoming {
    control: DragControl,
    target: DragTarget,
    entries: Vec<FileEntry>,
    started: Instant,
}

impl Incoming {
    fn tracking(&self) -> bool {
        !self.control.cancelled() && !self.control.released()
    }
}

impl Drop for Incoming {
    fn drop(&mut self) {
        if self.tracking() {
            self.control.cancel();
        }
    }
}

// The OS can discard a drag without ever requesting contents. Release
// both inventories as soon as the last native provider disappears.
struct ProviderLifetime {
    tx: tokio::sync::mpsc::UnboundedSender<PeerWireEvent>,
    source: DeviceId,
    generation: u64,
    id: PayloadId,
}

impl Drop for ProviderLifetime {
    fn drop(&mut self) {
        let _ = self.tx.send(PeerWireEvent::FileDrag(Event::Ended(
            self.source.clone(),
            self.generation,
            self.id,
        )));
    }
}

pub(super) enum Event {
    Ended(DeviceId, u64, PayloadId),
    Probe(u64, Vec<PathBuf>),
    Manifest(PayloadId, Result<FileBatch, String>),
    Fetch(DeviceId, u64, PayloadId, DropReply),
}

impl DeskHubRuntime {
    pub(super) fn drag_allowed(&self, id: &DeviceId) -> bool {
        let policy = self.effective_peer_policy(id);
        self.config.device_mode == DeviceMode::Personal
            && policy.relation == PeerRelation::Personal
            && policy.input_control
            && policy.shared_table
            && !self.engine.layout().is_blocked(id)
            && !self.engine.layout().is_blocked(&self.local_device.id)
            && self.peers.get(id).is_some_and(|p| {
                p.supports_drag
                    && !p.session.table_only()
                    && !p.session.is_closed()
                    && !p.session.connection_path().is_wan()
                    && (p.session.personal_link().is_some() || self.peer_policies.contains_key(id))
            })
    }

    fn drag_send(&self, peer: &DeviceId, msg: FileDrag) -> Result<(), String> {
        self.enqueue_control(peer, ControlMessage::FileDrag(Box::new(msg)))
    }

    fn drag_warning(&self, error: &str) {
        let _ = self
            .notify_tx
            .send(HubNotification::Warning(format!("跨屏拖放失败：{error}")));
    }

    // A Windows OLE capture can also be a text drag. Confirm CF_HDROP on a
    // private STA before showing a seam or switching focus. A press epoch
    // prevents a delayed probe from ever arming a later mouse gesture.
    pub(super) fn probe_drag_edge(&mut self, x: f32, y: f32, dx: f32, dy: f32) {
        if self.drawer_gesture.cancelled || unbezel_platform::os_outbound_drag_active() {
            return;
        }
        if self.capture.supports_drag_pasteboard() || !self.drag.edge_paths.is_empty() {
            if self.drag_confirmed_os_drag {
                self.update_drag_edge_approach(x, y, dx, dy);
            }
            return;
        }
        self.drag.probe_point = self
            .engine
            .probe_local_drag_edge_target(
                x + self.primary_offset.0,
                y + self.primary_offset.1,
                dx,
                dy,
            )
            .map(|_| (x, y, dx, dy));
        self.probe_ole_seam();
    }

    pub(super) fn probe_ole_seam(&mut self) {
        if self.drag.probe_point.is_none()
            || self.drag.probing
            || !self.local_left_down
            || self.drawer_gesture.cancelled
            || self.capture.supports_drag_pasteboard()
            || !self.capture.external_drag_candidate()
        {
            return;
        }
        self.drag.probing = true;
        let epoch = self.drag.press_epoch;
        let capture = self.capture.clone();
        let tx = self.wire_tx.clone();
        tokio::task::spawn_blocking(move || {
            let _ = tx.send(PeerWireEvent::FileDrag(Event::Probe(
                epoch,
                capture.drag_paths(),
            )));
        });
    }

    fn reset_drag_probe(&mut self) {
        self.drag.press_epoch = self.drag.press_epoch.wrapping_add(1);
        self.drag.probing = false;
        self.drag.probe_point = None;
        self.drag.edge_paths.clear();
    }

    pub(super) fn remember_edge(&mut self, target: &DeviceId, x: f32, y: f32) {
        self.drag.edge = self.peers.get(target).map(|p| (p.conn_gen, x, y));
    }

    pub(super) fn drag_edge(&mut self, target: DeviceId, edge: Edge) {
        if !self.local_left_down
            || !self.drag_confirmed_os_drag
            || self.drawer_gesture.cancelled
            || !self
                .active_drag_edge_approach
                .as_ref()
                .is_some_and(|a| a.0 == target && a.1 == edge)
        {
            return;
        }
        let Some((generation, x, y)) = self.drag.edge.take() else {
            return;
        };
        if self
            .peers
            .get(&target)
            .is_none_or(|p| p.conn_gen != generation)
        {
            return;
        }
        let now_ms = self.now_ms();
        if self.drag_allowed(&target)
            && !self.engine.is_slide_override_active()
            && self.effective_peer_crossing_mode(&target) == CrossingMode::Physical
        {
            let (new_token, paths) = if self.capture.supports_drag_pasteboard() {
                let Some(base) = self.drag_baseline_token else {
                    return;
                };
                let Some((token, paths)) = self.capture.read_drag_if_changed(base) else {
                    return;
                };
                (Some(token), paths)
            } else if self.capture.external_drag_candidate() {
                (None, std::mem::take(&mut self.drag.edge_paths))
            } else {
                return;
            };
            if !paths.is_empty() {
                let effects = self.engine.cross_drag_edge(&target, edge, (x, y), now_ms);
                if self.engine.focus().active_device != target {
                    return;
                }
                if let Some(token) = new_token {
                    self.drag_baseline_token = Some(token);
                }
                self.escape_source_drag();
                for effect in effects {
                    self.execute_effect(effect);
                }
                self.offer_drag(target, paths, DragTarget::Physical);
                return;
            }
        }
        // Retain the existing slide path when no local file URLs are available.
        let previous = self.explicit_slide_override_active;
        self.set_slide_override_active(true);
        self.dispatch_engine(EngineInput::FocusDevice { target, now_ms });
        self.set_slide_override_active(previous);
    }

    fn escape_source_drag(&self) {
        for state in [KeyState::Down, KeyState::Up] {
            let _ = self.injector.key(KeyCode::Escape, state);
        }
    }

    pub(super) fn viewer_drop(
        &mut self,
        target: DeviceId,
        paths: Vec<PathBuf>,
        x_px: f32,
        y_px: f32,
    ) {
        if !x_px.is_finite() || !y_px.is_finite() || !self.drag_allowed(&target) {
            return;
        }
        self.dispatch_engine(EngineInput::RemoteWindowPointerMove {
            target: target.clone(),
            x_px,
            y_px,
        });
        if self.engine.remote_window_target() == Some(&target) {
            self.offer_drag(target, paths, DragTarget::Viewer { x_px, y_px });
        }
    }

    fn offer_drag(&mut self, peer: DeviceId, paths: Vec<PathBuf>, target: DragTarget) {
        let Some(p) = self.peers.get(&peer) else {
            return;
        };
        if self.drag.sending.len() >= 16 {
            self.drag_warning("待接收文件过多");
            return;
        }
        self.drag.sequence = self.drag.sequence.wrapping_add(1);
        // Allocate disjoint IDs for simultaneous opposite-direction drags.
        let direction = u64::from(peer > self.local_device.id);
        let id = PayloadId::drag_files((self.drag.sequence << 1) | direction);
        if target == DragTarget::Physical {
            self.drag.physical = Some(id);
        }
        self.drag.sending.insert(
            id,
            Outgoing {
                peer,
                generation: p.conn_gen,
                started: Instant::now(),
                target,
                files: None,
            },
        );
        let tx = self.wire_tx.clone();
        tokio::spawn(async move {
            let batch = collect_transfer_files(&paths, true).await;
            let _ = tx.send(PeerWireEvent::FileDrag(Event::Manifest(id, batch)));
        });
    }

    pub(super) fn on_drag_event(&mut self, event: Event) {
        match event {
            Event::Ended(source, generation, id) => {
                if self
                    .peers
                    .get(&source)
                    .is_some_and(|p| p.conn_gen == generation)
                    && self.drag.receiving.remove(&(source.clone(), id)).is_some()
                {
                    let _ = self.enqueue_control(&source, cancel(id));
                }
            }
            Event::Probe(epoch, paths) => {
                if self.drag.press_epoch != epoch {
                    return;
                }
                self.drag.probing = false;
                if self.local_left_down
                    && !self.drawer_gesture.cancelled
                    && !paths.is_empty()
                    && let Some((x, y, dx, dy)) = self.drag.probe_point.take()
                {
                    self.drag.edge_paths = paths;
                    self.drag_confirmed_os_drag = true;
                    self.update_drag_edge_approach(x, y, dx, dy);
                }
            }
            Event::Manifest(id, batch) => {
                let Some(mut offer) = self.drag.sending.remove(&id) else {
                    return;
                };
                let peer = &offer.peer;
                let (entries, files) = match batch {
                    Ok(batch) => batch,
                    Err(e) => {
                        self.drag_warning(&e);
                        return;
                    }
                };
                if !self.drag_allowed(peer)
                    || self.peers[peer].conn_gen != offer.generation
                    || (matches!(offer.target, DragTarget::Viewer { .. })
                        && self.engine.remote_window_target() != Some(peer)
                        && self.engine.focus().active_device != *peer)
                {
                    return;
                }
                if let Err(e) = self.drag_send(
                    peer,
                    FileDrag::Begin {
                        id,
                        entries,
                        target: offer.target,
                    },
                ) {
                    self.drag_warning(&e);
                    return;
                }
                offer.files = Some(files);
                self.drag.sending.insert(id, offer);
            }
            Event::Fetch(peer, generation, id, reply) => {
                if let Err(e) = self.fetch_drag(&peer, generation, id, reply.clone()) {
                    let _ = reply.send(Err(e));
                }
            }
        }
    }

    pub(super) fn drag_button(&mut self, state: ButtonState) -> bool {
        self.reset_drag_probe();
        self.drag.pull = None;
        self.drag.physical_press = None;
        if state == ButtonState::Down && self.engine.focus().is_remote() {
            self.drag.physical_press = Some(self.engine.focus().active_device.clone());
        }
        let Some(id) = self.drag.physical.take() else {
            return false;
        };
        let Some(offer) = self.drag.sending.get_mut(&id) else {
            return true;
        };
        if state == ButtonState::Up && self.engine.focus().active_device == offer.peer {
            let (x_px, y_px) = self.engine.cursor_px();
            offer.target = DragTarget::Viewer { x_px, y_px };
            if offer.files.is_some() {
                let peer = offer.peer.clone();
                if let Err(e) = self.drag_send(&peer, FileDrag::Drop { id, x_px, y_px }) {
                    self.drag.sending.remove(&id);
                    self.drag_warning(&e);
                }
            }
        } else {
            self.cancel_outgoing(id);
        }
        true
    }

    fn cancel_outgoing(&mut self, id: PayloadId) {
        if let Some(offer) = self.drag.sending.remove(&id)
            && offer.files.is_some()
        {
            let _ = self.enqueue_control(&offer.peer, cancel(id));
        }
    }

    pub(super) fn drag_focus_changed(&mut self, active: &DeviceId) {
        if let Some(id) = self.drag.physical
            && self
                .drag
                .sending
                .get(&id)
                .is_some_and(|o| o.peer != *active)
        {
            self.drag.physical = None;
            self.cancel_outgoing(id);
        }
    }

    pub(super) fn cancel_drag_gesture(&mut self) {
        self.reset_drag_probe();
        self.drag.pull = None;
        self.drag.physical_press = None;
        if let Some(id) = self.drag.physical.take() {
            self.cancel_outgoing(id);
        }
        self.drag
            .receiving
            .retain(|_, incoming| !incoming.tracking());
    }

    pub(super) fn before_drag_release(&mut self, peer: &DeviceId, message: &ControlMessage) {
        if matches!(
            message,
            ControlMessage::MouseButton {
                button: MouseButton::Left,
                state: ButtonState::Up
            }
        ) && self.drag.physical_press.as_ref() == Some(peer)
            && !self.engine.focus().is_remote()
            && matches!(self.engine.focus().reason, FocusReason::EdgeCross(_))
        {
            self.drag.physical_press = None;
            self.pull_drag(peer);
        }
    }

    pub(super) fn pull_drag(&mut self, peer: &DeviceId) {
        if !self.drag_allowed(peer) {
            return;
        }
        self.drag.sequence = self.drag.sequence.wrapping_add(1);
        let request = self.drag.sequence;
        self.drag.pull = Some((peer.clone(), request, Instant::now()));
        let _ = self.drag_send(peer, FileDrag::Pull { request });
    }

    pub(super) fn observe_drag_button(
        &mut self,
        peer: &DeviceId,
        button: MouseButton,
        state: ButtonState,
    ) {
        if button == MouseButton::Left {
            if state == ButtonState::Up && self.capture.supports_drag_pasteboard() {
                self.capture.invalidate_drag_pasteboard_baseline();
                self.drag_baseline_token = self.capture.drag_pasteboard_token();
            }
            self.drag.injected_press = (state == ButtonState::Down && self.drag_allowed(peer))
                .then(|| {
                    self.capture.prepare_drag_probe();
                    (peer.clone(), self.capture.drag_pasteboard_token())
                });
        }
    }

    pub(super) fn return_drag(&mut self, peer: &DeviceId, request: u64) {
        if self.controlling_peer.as_ref() != Some(peer)
            || !self.injector.held_buttons().contains(&MouseButton::Left)
        {
            return;
        }
        let Some((owner, baseline)) = self.drag.injected_press.take() else {
            return;
        };
        if owner != *peer || self.local_left_down {
            return;
        }
        let (new_token, paths) = if self.capture.supports_drag_pasteboard() {
            let Some(b) = baseline else {
                return;
            };
            let Some((token, paths)) = self.capture.read_drag_if_changed(b) else {
                return;
            };
            (Some(token), paths)
        } else if self.capture.external_drag_candidate() {
            (None, self.capture.drag_paths())
        } else {
            return;
        };
        if paths.is_empty() {
            return;
        }
        if let Some(token) = new_token {
            self.drag_baseline_token = Some(token);
        }
        self.escape_source_drag();
        // A local native drag may consume the controller window's mouse-up.
        let _ = self
            .injector
            .mouse_button(MouseButton::Left, ButtonState::Up);
        self.offer_drag(peer.clone(), paths, DragTarget::Return { request });
    }

    pub(super) fn end_control_drag(&mut self) {
        self.drag.injected_press = None;
        self.drag
            .receiving
            .retain(|_, r| !r.tracking() || matches!(r.target, DragTarget::Return { .. }));
    }

    pub(super) fn revoke_drag(&mut self, peer: &DeviceId) {
        if self.drag.pull.as_ref().is_some_and(|(p, ..)| p == peer) {
            self.drag.pull = None;
        }
        if let Some(p) = self.peers.get(peer) {
            p.table_drops.revoke_drags();
            for (id, offer) in &self.drag.sending {
                if offer.peer == *peer && offer.files.is_some() {
                    let _ = self.enqueue_control(peer, cancel(*id));
                }
            }
        }
        self.drag.sending.retain(|_, o| o.peer != *peer);
        self.drag.receiving.retain(|(p, _), _| p != peer);
    }

    pub(super) fn sweep_drags(&mut self) {
        self.drag.sending.retain(|_, o| o.started.elapsed() < TTL);
        self.drag
            .receiving
            .retain(|_, r| r.started.elapsed() < TTL && !r.control.cancelled());
    }

    pub(super) fn on_drag_message(&mut self, peer: &DeviceId, generation: u64, msg: FileDrag) {
        if !self.drag_allowed(peer) || self.peers[peer].conn_gen != generation {
            return;
        }
        match msg {
            FileDrag::Begin {
                id,
                entries,
                target,
            } => {
                if !id.is_drag_files() || id.0 & 1 != u64::from(*peer < self.local_device.id) {
                    return;
                }
                if let Err(e) = self.begin_drag(peer, generation, id, entries, target) {
                    let _ = self.enqueue_control(peer, cancel(id));
                    self.drag_warning(&e);
                }
            }
            FileDrag::Pull { request } => self.return_drag(peer, request),
            FileDrag::Drop { id, x_px, y_px } => {
                if self.controlling_peer.as_ref() == Some(peer)
                    && x_px.is_finite()
                    && y_px.is_finite()
                    && let Some(r) = self.drag.receiving.get(&(peer.clone(), id))
                    && r.target == DragTarget::Physical
                    && r.tracking()
                {
                    self.warp_desktop(x_px, y_px);
                    r.control.release();
                }
            }
            FileDrag::Cancel { id } if id.is_drag_files() => {
                self.drag.receiving.remove(&(peer.clone(), id));
                self.peers[peer].table_drops.fail(id, "拖放已取消".into());
                if self.drag.sending.get(&id).is_some_and(|o| o.peer == *peer) {
                    self.drag.sending.remove(&id);
                    self.drag_warning("对端未接受文件");
                }
            }
            FileDrag::Fetch { id } if id.is_drag_files() => {
                if self.drag.sending.get(&id).is_some_and(|offer| {
                    offer.peer == *peer
                        && offer.generation == generation
                        && offer.target != DragTarget::Physical
                        && offer.files.is_some()
                        && offer.started.elapsed() < TTL
                }) && let Some(files) = self.drag.sending.remove(&id).and_then(|o| o.files)
                {
                    self.send_file_batch(peer, id, files);
                } else {
                    let _ = self.enqueue_control(peer, cancel(id));
                }
            }
            _ => {}
        }
    }

    fn begin_drag(
        &mut self,
        peer: &DeviceId,
        generation: u64,
        id: PayloadId,
        entries: Vec<FileEntry>,
        target: DragTarget,
    ) -> Result<(), String> {
        let invalid = "文件拖放请求已过期或无效";
        let total = entries
            .iter()
            .try_fold(0u64, |n, e| n.checked_add(e.size_bytes))
            .ok_or(invalid)?;
        let paths = file_clipboard::validate(&entries, total).ok_or(invalid)?;
        let key = (peer.clone(), id);
        if self.drag.receiving.len() >= 16 || self.drag.receiving.contains_key(&key) {
            return Err(invalid.into());
        }
        let control = DragControl::default();
        let local = matches!(target, DragTarget::Return { .. });
        if let DragTarget::Return { request } = target {
            if !self.drag.pull.as_ref().is_some_and(|(p, seq, start)| {
                p == peer && *seq == request && start.elapsed() < Duration::from_secs(5)
            }) {
                return Err(invalid.into());
            }
            self.drag.pull = None;
        } else {
            if self.controlling_peer.as_ref() != Some(peer)
                || !self.peers[peer].entry_warp.allows_input()
            {
                return Err(invalid.into());
            }
            if let DragTarget::Viewer { x_px, y_px } = target {
                if !x_px.is_finite() || !y_px.is_finite() {
                    return Err(invalid.into());
                }
                self.warp_desktop(x_px, y_px);
                control.release();
            }
        }
        let provider = ProviderLifetime {
            tx: self.wire_tx.clone(),
            source: peer.clone(),
            generation,
            id,
        };
        let cache = OnceLock::new();
        let prepare: unbezel_platform::PrepareDroppedFile = Arc::new(move |path| {
            let result: &Result<crate::table_drop::StagedTableFiles, String> =
                cache.get_or_init(|| {
                    let (reply, rx) = std::sync::mpsc::channel();
                    provider
                        .tx
                        .send(PeerWireEvent::FileDrag(Event::Fetch(
                            provider.source.clone(),
                            generation,
                            id,
                            reply,
                        )))
                        .map_err(|_| "来源已断开".to_owned())?;
                    rx.recv_timeout(Duration::from_secs(3600))
                        .unwrap_or_else(|_| Err("跨屏接收超时".into()))
                });
            result
                .as_ref()
                .map(|dir| dir.path().join(path))
                .map_err(Clone::clone)
        });
        self.capture
            .start_peer_drag(paths, prepare, control.clone(), local)
            .map_err(|e| e.to_string())?;
        self.drag.receiving.insert(
            key,
            Incoming {
                control,
                entries,
                target,
                started: Instant::now(),
            },
        );
        Ok(())
    }

    fn fetch_drag(
        &mut self,
        source: &DeviceId,
        generation: u64,
        id: PayloadId,
        reply: DropReply,
    ) -> Result<(), String> {
        let stale = "文件拖放已取消，请重新拖出";
        if !self.drag_allowed(source) || self.peers[source].conn_gen != generation {
            return Err(stale.into());
        }
        let r = self
            .drag
            .receiving
            .remove(&(source.clone(), id))
            .ok_or(stale)?;
        if r.control.cancelled() || (r.target == DragTarget::Physical && !r.control.released()) {
            return Err(stale.into());
        }
        r.control.release();
        let peer = &self.peers[source];
        peer.table_drops.begin(
            id,
            &SharedTableKind::Files {
                entries: r.entries.clone(),
            },
            reply,
        )?;
        if let Err(e) = self.drag_send(source, FileDrag::Fetch { id }) {
            peer.table_drops.fail(id, e);
        }
        Ok(())
    }
}
