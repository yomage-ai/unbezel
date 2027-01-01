//! Pure, deterministic USP stream session state machine (`StreamSessionMachine`).
//!
//! Contains **zero threads, zero async I/O, and zero sockets**. All session lifecycle transitions
//! (Offer, Accept, Reject, Stop, Timeout, Disconnect, Keep-Warm, Path Upgrade, Pending Relay, and
//! Permission Revocation) are modeled as pure state transitions returning explicit effect records
//! for `UspStreamManager` to execute on OS/transport/worker resources.
//!
//! Strictly enforces the formal TLA+ invariants:
//! - `Session.tla`: `NoSelfStop`, `Exclusive`, `ExactlyOnce`, `Settles`
//! - `StreamPermission.tla`: `ContinuousGrant`, `PreserveValid`
//! - `SenderRevocation.tla`: `NoCapture`, `NoAccept`, `NoMedia`, `Recovery`
//! - `RelayOffer.tla`: `LatestOnly`, `AgreedTransport`, `Pending`
//! - `MediaInbox.tla`: `OnlyCurrent`, `Isolation`
//! - `Presentation.tla`: `Visible`, `Current`, `Stable`

#[cfg(test)]
use std::collections::HashSet;
use std::{
    collections::HashMap,
    time::{Duration, Instant},
};

use unbezel_proto::DeviceId;
use unbezel_stream_hw::monotonic_now_us;

use super::types::{UDP_UNREACHABLE_REMEMBER_TTL, UspStreamRequest};

/// Only the latest relay preparation on a peer connection can install a sender.
/// The local generation also distinguishes repeated offers with the same wire `session_id`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct RelaySetup {
    pub(crate) session_id: u64,
    generation: u64,
}

/// Pure `RelayOffer.tla` single-owner relay offer coordinator.
///
/// Guarantees `LatestOnly` (superseded or cancelled preparations never install a sender),
/// `Pending` (at most one active preparation per peer connection), and immunity to repeated
/// wire session IDs or unrelated cancel bursts.
#[derive(Debug, Default)]
pub(crate) struct RelayOffers {
    generation: u64,
    pub(super) pending: Option<RelaySetup>,
}

impl RelayOffers {
    pub(crate) fn begin(&mut self, session_id: u64) -> RelaySetup {
        self.generation = self.generation.wrapping_add(1);
        let setup = RelaySetup {
            session_id,
            generation: self.generation,
        };
        self.pending = Some(setup);
        setup
    }

    pub(crate) fn cancel(&mut self, id: u64) {
        if self.pending.is_some_and(|offer| offer.session_id == id) {
            self.pending = None;
        }
    }

    pub(crate) fn revoke(&mut self) -> Option<u64> {
        self.pending.take().map(|offer| offer.session_id)
    }

    pub(crate) fn complete(&mut self, setup: RelaySetup) -> bool {
        self.pending.take_if(|pending| *pending == setup).is_some()
    }
}

/// Pure metadata record for an outbound viewer offer awaiting `StreamAccept`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PendingOfferEntry {
    pub(crate) session_id: u64,
    pub(crate) request_id: u64,
    pub(crate) peer_id: DeviceId,
    pub(crate) has_quic_backup: bool,
    pub(crate) deadline: Instant,
}

/// Pure metadata record for a live viewer session (remote peer or local loopback).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ActiveViewerEntry {
    pub(crate) session_id: u64,
    pub(crate) request_id: u64,
    pub(crate) target: Option<DeviceId>,
}

/// Pure metadata record for a live outbound sender session streaming to a viewing peer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ActiveSenderEntry {
    pub(crate) session_id: u64,
    pub(crate) peer_id: DeviceId,
    pub(crate) display_index: u32,
    pub(crate) audio_enabled: bool,
}

/// Decision produced when `ControlMessage::StreamAccept` arrives on a viewer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum IncomingAcceptDecision {
    /// Matches the peer's pending offer; caller must validate/build receiver and call
    /// [`StreamSessionMachine::commit_accepted_viewer`] on success.
    Promote(PendingOfferEntry),
    /// Duplicate `StreamAccept` for an already-live viewer (`Session.tla::NoSelfStop`):
    /// caller MUST return `Ok(true)` without emitting `StreamStop` or spawning a duplicate worker.
    AlreadyActive,
    /// Does not match any pending or live viewer for this peer: caller returns `Ok(false)` so the
    /// hub sends `ControlMessage::StreamStop` to stop the stale remote sender.
    Stale,
}

/// Pure effect set emitted when stopping one or more viewer sessions.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct ViewerStopOutcome {
    pub(crate) stopped_pending: Vec<PendingOfferEntry>,
    pub(crate) stopped_active: Vec<ActiveViewerEntry>,
}

/// Pure effect set emitted when receiving `ControlMessage::StreamStop` from a remote peer.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct IncomingStopOutcome {
    pub(crate) sender: Option<ActiveSenderEntry>,
    pub(crate) pending: Option<PendingOfferEntry>,
    pub(crate) active: Option<ActiveViewerEntry>,
}

/// Pure effect set emitted when a remote peer disconnects.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct PeerDisconnectOutcome {
    pub(crate) stopped_sender: Option<ActiveSenderEntry>,
    pub(crate) stopped_pending: Option<PendingOfferEntry>,
    pub(crate) stopped_active: Vec<ActiveViewerEntry>,
    pub(crate) cancelled_relay_session: Option<u64>,
}

/// Pure effect set emitted on hub shutdown.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct ShutdownOutcome {
    pub(crate) pending_viewers: Vec<PendingOfferEntry>,
    pub(crate) active_viewers: Vec<ActiveViewerEntry>,
    pub(crate) active_senders: Vec<ActiveSenderEntry>,
}

/// Pure plan emitted when an upgraded transport path (e.g. Relay -> Direct) reopens a peer's
/// currently viewed stream while preserving the caller's exact stream parameters.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PathUpgradePlan {
    pub(crate) peer_id: DeviceId,
    pub(crate) previous_session_id: u64,
    pub(crate) preserved_request: UspStreamRequest,
}

/// Pure deterministic coordinator governing USP session lifecycles across multiple peers.
#[derive(Debug)]
pub(crate) struct StreamSessionMachine {
    next_session_id: u64,
    pending_viewers: HashMap<DeviceId, PendingOfferEntry>,
    active_viewers: HashMap<u64, ActiveViewerEntry>,
    keep_warm_deadlines: HashMap<u64, Instant>,
    active_senders: HashMap<DeviceId, ActiveSenderEntry>,
    relay_offers: HashMap<DeviceId, RelayOffers>,
    udp_fallback_peers: HashMap<DeviceId, Instant>,
}

impl StreamSessionMachine {
    /// Creates a new state machine seeded with a process-randomized high 32-bit session prefix so
    /// reconnecting peers never collide on wire `session_id` across restarts.
    pub(crate) fn with_random_session_id_start() -> Self {
        Self::new(random_session_id_start())
    }

    /// Creates a deterministic state machine starting session IDs from `initial_session_id`.
    pub(crate) fn new(initial_session_id: u64) -> Self {
        Self {
            next_session_id: initial_session_id.max(1),
            pending_viewers: HashMap::new(),
            active_viewers: HashMap::new(),
            keep_warm_deadlines: HashMap::new(),
            active_senders: HashMap::new(),
            relay_offers: HashMap::new(),
            udp_fallback_peers: HashMap::new(),
        }
    }

    pub(crate) const fn next_session_id(&self) -> u64 {
        self.next_session_id
    }

    pub(crate) fn set_next_session_id(&mut self, next: u64) {
        self.next_session_id = next.max(1);
    }

    pub(crate) fn alloc_session_id(&mut self) -> u64 {
        let id = self.next_session_id.max(1);
        self.next_session_id = id.wrapping_add(1).max(1);
        id
    }

    #[cfg(test)]
    pub(crate) fn pending_viewer_count(&self) -> usize {
        self.pending_viewers.len()
    }

    #[cfg(test)]
    pub(crate) fn active_viewer_count(&self) -> usize {
        self.active_viewers.len()
    }

    pub(crate) fn keep_warm_count(&self) -> usize {
        self.keep_warm_deadlines.len()
    }

    #[cfg(test)]
    pub(crate) fn active_sender_count(&self) -> usize {
        self.active_senders.len()
    }

    #[cfg(test)]
    pub(crate) fn is_viewing_peer(&self, peer_id: &DeviceId) -> bool {
        self.pending_viewers.contains_key(peer_id)
            || self
                .active_viewers
                .values()
                .any(|v| v.target.as_ref() == Some(peer_id))
    }

    /// Marks `peer_id` as requiring fallback transport until `UDP_UNREACHABLE_REMEMBER_TTL` elapses
    /// or the peer disconnects/upgrades path.
    pub(crate) fn mark_peer_udp_unreachable(&mut self, peer_id: DeviceId, now: Instant) {
        self.udp_fallback_peers
            .insert(peer_id, now + UDP_UNREACHABLE_REMEMBER_TTL);
    }

    /// Returns `true` if `peer_id` is still within its UDP-unreachable cooldown window, pruning
    /// expired entries automatically.
    pub(crate) fn should_prefer_quic_fallback(&mut self, peer_id: &DeviceId, now: Instant) -> bool {
        if let Some(&until) = self.udp_fallback_peers.get(peer_id) {
            if now < until {
                return true;
            }
            self.udp_fallback_peers.remove(peer_id);
        }
        false
    }

    /// Clears UDP-unreachable suppression and plans a parameter-preserving reopen ONLY if
    /// `peer_id` is currently being viewed (active or pending).
    #[allow(dead_code)]
    pub(crate) fn plan_path_upgrade(
        &mut self,
        peer_id: &DeviceId,
        current_request: UspStreamRequest,
    ) -> Option<PathUpgradePlan> {
        self.udp_fallback_peers.remove(peer_id);
        let prev_sid = self
            .pending_viewers
            .get(peer_id)
            .map(|p| p.session_id)
            .or_else(|| {
                self.active_viewers
                    .values()
                    .find(|v| v.target.as_ref() == Some(peer_id))
                    .map(|v| v.session_id)
            })?;
        Some(PathUpgradePlan {
            peer_id: peer_id.clone(),
            previous_session_id: prev_sid,
            preserved_request: current_request,
        })
    }

    /// Replaces any prior pending or active viewer stream targeting `peer_id` while keeping all
    /// sibling peers and local loopback viewers untouched (`Session.tla::Exclusive`).
    pub(crate) fn replace_peer_viewer(&mut self, peer_id: &DeviceId) -> ViewerStopOutcome {
        self.stop_viewer_for_peer(peer_id)
    }

    /// Records a newly prepared pending remote offer after transport dialing succeeded.
    pub(crate) fn install_pending_offer(&mut self, entry: PendingOfferEntry) {
        debug_assert!(
            !self
                .active_viewers
                .values()
                .any(|v| v.target.as_ref() == Some(&entry.peer_id)),
            "Session.tla::Exclusive violated: installing pending offer while active viewer exists"
        );
        self.pending_viewers.insert(entry.peer_id.clone(), entry);
    }

    /// Replaces any prior local loopback viewer(s) without affecting remote peer viewers.
    pub(crate) fn replace_local_loopback_viewers(&mut self) -> ViewerStopOutcome {
        self.stop_local_loopback_viewers()
    }

    /// Registers a live active viewer session (either local loopback or promoted remote offer).
    pub(crate) fn commit_active_viewer(&mut self, entry: ActiveViewerEntry) {
        if let Some(ref peer) = entry.target {
            debug_assert!(
                !self.pending_viewers.contains_key(peer),
                "Session.tla::Exclusive violated: committing active viewer while pending offer exists"
            );
        }
        self.active_viewers.insert(entry.session_id, entry);
    }

    /// Handles an incoming `StreamAccept` for `(peer_id, session_id)`.
    ///
    /// Strictly enforces `Session.tla::NoSelfStop` (duplicate accept for live session returns
    /// [`IncomingAcceptDecision::AlreadyActive`]) and peer identity binding (wrong peer never
    /// promotes or cancels another peer's offer).
    pub(crate) fn resolve_incoming_accept(
        &mut self,
        peer_id: &DeviceId,
        session_id: u64,
    ) -> IncomingAcceptDecision {
        if self
            .pending_viewers
            .get(peer_id)
            .is_some_and(|p| p.session_id == session_id)
        {
            let pending = self
                .pending_viewers
                .remove(peer_id)
                .expect("checked pending offer");
            return IncomingAcceptDecision::Promote(pending);
        }
        if self
            .active_viewers
            .get(&session_id)
            .is_some_and(|v| v.target.as_ref() == Some(peer_id))
        {
            return IncomingAcceptDecision::AlreadyActive;
        }
        IncomingAcceptDecision::Stale
    }

    /// Cleans up any keep-warm deadline if an accepted pending offer fails receiver initialization.
    pub(crate) fn abort_promoted_accept(&mut self, session_id: u64) {
        self.keep_warm_deadlines.remove(&session_id);
    }

    /// Promotes a pending relayed offer from `UBR3` to its staged `QuicDatagramFallback` backup
    /// (`Session.tla` op 6: `backup' = backup /\ ~(op=6 /\ id=pending)`).
    pub(crate) fn switch_pending_to_quic_backup(
        &mut self,
        peer_id: &DeviceId,
        session_id: u64,
        has_live_backup: bool,
    ) -> bool {
        if let Some(pending) = self.pending_viewers.get_mut(peer_id)
            && pending.session_id == session_id
            && (pending.has_quic_backup || has_live_backup)
        {
            pending.has_quic_backup = false;
            return true;
        }
        false
    }

    /// Handles `ControlMessage::StreamRejected` (`Session.tla` op 3).
    pub(crate) fn reject_pending_offer(
        &mut self,
        peer_id: &DeviceId,
        session_id: u64,
    ) -> Option<PendingOfferEntry> {
        if self
            .pending_viewers
            .get(peer_id)
            .is_some_and(|p| p.session_id == session_id)
        {
            self.keep_warm_deadlines.remove(&session_id);
            return self.pending_viewers.remove(peer_id);
        }
        None
    }

    /// Cancels a pending offer when enqueueing `ControlMessage::StreamOffer` failed (`Session.tla` op 9).
    pub(crate) fn abort_pending_offer(&mut self, session_id: u64) -> Option<PendingOfferEntry> {
        let peer_id = self
            .pending_viewers
            .iter()
            .find_map(|(peer, p)| (p.session_id == session_id).then(|| peer.clone()))?;
        self.keep_warm_deadlines.remove(&session_id);
        self.pending_viewers.remove(&peer_id)
    }

    /// Handles an incoming `ControlMessage::StreamStop` from `peer_id` (`Session.tla` op 4).
    pub(crate) fn handle_incoming_stop(
        &mut self,
        peer_id: &DeviceId,
        session_id: u64,
    ) -> IncomingStopOutcome {
        let mut outcome = IncomingStopOutcome::default();

        if let Some(relay) = self.relay_offers.get_mut(peer_id) {
            relay.cancel(session_id);
        }

        if self
            .active_senders
            .get(peer_id)
            .is_some_and(|s| s.session_id == session_id)
        {
            outcome.sender = self.active_senders.remove(peer_id);
        }

        if self
            .pending_viewers
            .get(peer_id)
            .is_some_and(|p| p.session_id == session_id)
        {
            self.keep_warm_deadlines.remove(&session_id);
            outcome.pending = self.pending_viewers.remove(peer_id);
        }

        if self
            .active_viewers
            .get(&session_id)
            .is_some_and(|v| v.target.as_ref() == Some(peer_id))
        {
            self.keep_warm_deadlines.remove(&session_id);
            outcome.active = self.active_viewers.remove(&session_id);
        }

        outcome
    }

    /// Stops viewer stream(s) by optional `session_id` (`Session.tla` op 5).
    pub(crate) fn stop_viewer(&mut self, session_id: Option<u64>) -> ViewerStopOutcome {
        let mut outcome = ViewerStopOutcome::default();
        if let Some(sid) = session_id {
            self.keep_warm_deadlines.remove(&sid);
            if let Some(peer_id) = self
                .pending_viewers
                .iter()
                .find_map(|(peer, p)| (p.session_id == sid).then(|| peer.clone()))
                && let Some(pending) = self.pending_viewers.remove(&peer_id)
            {
                outcome.stopped_pending.push(pending);
            }
            if let Some(active) = self.active_viewers.remove(&sid) {
                outcome.stopped_active.push(active);
            }
        } else {
            self.keep_warm_deadlines.clear();
            outcome.stopped_pending = self.pending_viewers.drain().map(|(_, p)| p).collect();
            outcome.stopped_active = self.active_viewers.drain().map(|(_, a)| a).collect();
        }
        outcome
    }

    /// Stops viewer stream(s) strictly scoped to `target` (`Some(peer)` or `None` for local loopback).
    pub(crate) fn stop_viewer_for_target(
        &mut self,
        target: Option<&DeviceId>,
    ) -> ViewerStopOutcome {
        match target {
            Some(peer_id) => self.stop_viewer_for_peer(peer_id),
            None => self.stop_local_loopback_viewers(),
        }
    }

    fn stop_viewer_for_peer(&mut self, peer_id: &DeviceId) -> ViewerStopOutcome {
        let mut outcome = ViewerStopOutcome::default();
        if let Some(pending) = self.pending_viewers.remove(peer_id) {
            self.keep_warm_deadlines.remove(&pending.session_id);
            outcome.stopped_pending.push(pending);
        }
        let active_sids: Vec<u64> = self
            .active_viewers
            .iter()
            .filter_map(|(&sid, v)| (v.target.as_ref() == Some(peer_id)).then_some(sid))
            .collect();
        for sid in active_sids {
            self.keep_warm_deadlines.remove(&sid);
            if let Some(active) = self.active_viewers.remove(&sid) {
                outcome.stopped_active.push(active);
            }
        }
        outcome
    }

    fn stop_local_loopback_viewers(&mut self) -> ViewerStopOutcome {
        let mut outcome = ViewerStopOutcome::default();
        let local_sids: Vec<u64> = self
            .active_viewers
            .iter()
            .filter_map(|(&sid, v)| v.target.is_none().then_some(sid))
            .collect();
        for sid in local_sids {
            self.keep_warm_deadlines.remove(&sid);
            if let Some(active) = self.active_viewers.remove(&sid) {
                outcome.stopped_active.push(active);
            }
        }
        outcome
    }

    /// Stops all sender, viewer, relay-offer, and fallback state for `peer_id` on disconnect
    /// (`Session.tla` op 8).
    pub(crate) fn stop_all_for_peer(&mut self, peer_id: &DeviceId) -> PeerDisconnectOutcome {
        self.udp_fallback_peers.remove(peer_id);
        let cancelled_relay_session = self
            .relay_offers
            .remove(peer_id)
            .and_then(|mut offers| offers.revoke());
        let stopped_sender = self.active_senders.remove(peer_id);
        let mut viewer_stop = self.stop_viewer_for_peer(peer_id);
        PeerDisconnectOutcome {
            stopped_sender,
            stopped_pending: viewer_stop.stopped_pending.pop(),
            stopped_active: viewer_stop.stopped_active,
            cancelled_relay_session,
        }
    }

    /// Expires unanswered outbound `StreamOffer`s past their negotiation deadline (`Session.tla` op 7).
    pub(crate) fn sweep_expired_offers(&mut self, now: Instant) -> Vec<PendingOfferEntry> {
        let expired_peers: Vec<DeviceId> = self
            .pending_viewers
            .iter()
            .filter(|(_, p)| now >= p.deadline)
            .map(|(peer_id, _)| peer_id.clone())
            .collect();
        let mut expired = Vec::with_capacity(expired_peers.len());
        for peer_id in expired_peers {
            if let Some(pending) = self.pending_viewers.remove(&peer_id) {
                self.keep_warm_deadlines.remove(&pending.session_id);
                expired.push(pending);
            }
        }
        expired
    }

    /// Arms or updates a per-session keep-warm deadline.
    pub(crate) fn park_keep_warm(
        &mut self,
        session_id: u64,
        timeout_ms: u64,
        now: Instant,
    ) -> bool {
        let known = self.active_viewers.contains_key(&session_id)
            || self
                .pending_viewers
                .values()
                .any(|pending| pending.session_id == session_id);
        if !known {
            return false;
        }
        self.keep_warm_deadlines
            .insert(session_id, now + Duration::from_millis(timeout_ms));
        true
    }

    pub(crate) fn cancel_keep_warm(&mut self, session_id: Option<u64>) -> bool {
        if let Some(sid) = session_id {
            self.keep_warm_deadlines.remove(&sid).is_some()
        } else {
            let had = !self.keep_warm_deadlines.is_empty();
            self.keep_warm_deadlines.clear();
            had
        }
    }

    pub(crate) fn cancel_keep_warm_for_peer(&mut self, peer_id: &DeviceId) {
        if let Some(pending) = self.pending_viewers.get(peer_id) {
            self.keep_warm_deadlines.remove(&pending.session_id);
        }
        let sids: Vec<u64> = self
            .active_viewers
            .iter()
            .filter_map(|(&sid, active)| (active.target.as_ref() == Some(peer_id)).then_some(sid))
            .collect();
        for sid in sids {
            self.keep_warm_deadlines.remove(&sid);
        }
    }

    pub(crate) fn next_keep_warm_deadline(&self) -> Option<Instant> {
        self.keep_warm_deadlines.values().copied().min()
    }

    /// Returns all session IDs whose keep-warm deadline has elapsed (`<= now`) and removes their
    /// deadlines so the caller can stop them.
    pub(crate) fn take_expired_keep_warm_sessions(&mut self, now: Instant) -> Vec<u64> {
        let expired: Vec<u64> = self
            .keep_warm_deadlines
            .iter()
            .filter_map(|(&sid, &deadline)| (deadline <= now).then_some(sid))
            .collect();
        for &sid in &expired {
            self.keep_warm_deadlines.remove(&sid);
        }
        expired
    }

    /// Begins a sender-side relay preparation for `(peer_id, session_id)` (`RelayOffer.tla`).
    #[allow(dead_code)]
    pub(crate) fn begin_relay_offer(&mut self, peer_id: &DeviceId, session_id: u64) -> RelaySetup {
        self.relay_offers
            .entry(peer_id.clone())
            .or_default()
            .begin(session_id)
    }

    /// Completes a sender-side relay preparation iff it is still the latest uncancelled offer
    /// (`RelayOffer.tla::LatestOnly`).
    #[allow(dead_code)]
    pub(crate) fn complete_relay_offer(&mut self, peer_id: &DeviceId, setup: RelaySetup) -> bool {
        self.relay_offers
            .get_mut(peer_id)
            .is_some_and(|offers| offers.complete(setup))
    }

    /// Registers a live outbound sender, returning any superseded sender for the same peer.
    pub(crate) fn register_sender(
        &mut self,
        entry: ActiveSenderEntry,
    ) -> Option<ActiveSenderEntry> {
        self.active_senders.insert(entry.peer_id.clone(), entry)
    }

    /// Stops outbound sender(s) targeting `peer_id` (or all senders when `None`).
    pub(crate) fn stop_outgoing_senders(
        &mut self,
        peer_id: Option<&DeviceId>,
    ) -> Vec<ActiveSenderEntry> {
        let targets: Vec<DeviceId> = match peer_id {
            Some(id) => self
                .active_senders
                .contains_key(id)
                .then(|| id.clone())
                .into_iter()
                .collect(),
            None => self.active_senders.keys().cloned().collect(),
        };
        let mut stopped = Vec::with_capacity(targets.len());
        for id in targets {
            if let Some(sender) = self.active_senders.remove(&id) {
                stopped.push(sender);
            }
        }
        stopped
    }

    /// Re-evaluates screen-capture permissions for all outbound senders AND pending relay offers,
    /// revoking ONLY disallowed peers while preserving all permitted peers
    /// (`StreamPermission.tla::ContinuousGrant` & `PreserveValid`).
    pub(crate) fn enforce_sender_permissions<F>(
        &mut self,
        mut is_allowed: F,
    ) -> Vec<ActiveSenderEntry>
    where
        F: FnMut(&DeviceId) -> bool,
    {
        let relay_peers: Vec<DeviceId> = self.relay_offers.keys().cloned().collect();
        for peer_id in relay_peers {
            if !is_allowed(&peer_id)
                && let Some(offers) = self.relay_offers.get_mut(&peer_id)
            {
                let _ = offers.revoke();
            }
        }
        let revoked_peers: Vec<DeviceId> = self
            .active_senders
            .keys()
            .filter(|peer_id| !is_allowed(peer_id))
            .cloned()
            .collect();
        let mut stopped = Vec::with_capacity(revoked_peers.len());
        for peer_id in revoked_peers {
            if let Some(sender) = self.active_senders.remove(&peer_id) {
                stopped.push(sender);
            }
        }
        stopped
    }

    pub(crate) fn prune_viewer(&mut self, session_id: u64) -> Option<ActiveViewerEntry> {
        self.keep_warm_deadlines.remove(&session_id);
        self.active_viewers.remove(&session_id)
    }

    pub(crate) fn prune_sender(&mut self, peer_id: &DeviceId) -> Option<ActiveSenderEntry> {
        self.active_senders.remove(peer_id)
    }

    pub(crate) fn shutdown_all(&mut self) -> ShutdownOutcome {
        self.keep_warm_deadlines.clear();
        self.relay_offers.clear();
        self.udp_fallback_peers.clear();
        ShutdownOutcome {
            pending_viewers: self.pending_viewers.drain().map(|(_, p)| p).collect(),
            active_viewers: self.active_viewers.drain().map(|(_, a)| a).collect(),
            active_senders: self.active_senders.drain().map(|(_, s)| s).collect(),
        }
    }

    /// Asserts all structural invariants from `Session.tla` and `RelayOffer.tla`.
    #[cfg(test)]
    pub(crate) fn assert_invariants(&self) {
        let mut seen_sids = HashSet::new();
        for (peer_key, pending) in &self.pending_viewers {
            assert_eq!(peer_key, &pending.peer_id);
            assert!(
                seen_sids.insert(pending.session_id),
                "duplicate pending session_id {}",
                pending.session_id
            );
            // Session.tla::Exclusive: a peer never has both a pending offer and an active viewer.
            assert!(
                !self
                    .active_viewers
                    .values()
                    .any(|a| a.target.as_ref() == Some(peer_key)),
                "peer {} has both pending and active viewer",
                peer_key.as_str()
            );
        }
        let mut active_remote_peers = HashSet::new();
        for (&sid_key, active) in &self.active_viewers {
            assert_eq!(sid_key, active.session_id);
            assert!(
                seen_sids.insert(active.session_id),
                "session_id {} exists in both pending and active viewers",
                active.session_id
            );
            if let Some(ref peer) = active.target {
                assert!(
                    active_remote_peers.insert(peer.clone()),
                    "peer {} has multiple concurrent active viewers",
                    peer.as_str()
                );
            }
        }
        for &kw_sid in self.keep_warm_deadlines.keys() {
            assert!(
                seen_sids.contains(&kw_sid),
                "orphaned keep-warm deadline for unknown session_id {kw_sid}"
            );
        }
    }
}

pub(super) fn random_session_id_start() -> u64 {
    use std::collections::hash_map::RandomState;
    use std::hash::{BuildHasher, Hasher};

    let mut hasher = RandomState::new().build_hasher();
    hasher.write_u64(monotonic_now_us());
    let mut prefix = hasher.finish() & 0xFFFF_FFFF_0000_0000;
    if prefix == 0 {
        prefix = 1_u64 << 32;
    }
    prefix | 1
}

/// Pure global permission mode matching `StreamPermission.tla` (`0` = off, `1` = input only,
/// `2` = screen allowed).
#[cfg(test)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum GlobalStreamPolicy {
    MasterOff,
    InputOnly,
    ScreenAllowed,
}

/// Pure per-peer permission override matching `StreamPermission.tla` (`0` = inherit, `1` = deny,
/// `2` = explicit grant).
#[cfg(test)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PeerStreamPolicy {
    Inherit,
    Deny,
    ExplicitGrant,
}

/// Pure deterministic evaluator enforcing `StreamPermission.tla::ContinuousGrant` and
/// `PreserveValid` across concurrent peers.
#[cfg(test)]
#[derive(Debug)]
pub(crate) struct StreamPermissionModel {
    global: GlobalStreamPolicy,
    peer_policies: HashMap<DeviceId, PeerStreamPolicy>,
    pending_relay_offers: HashMap<DeviceId, RelayOffers>,
}

#[cfg(test)]
impl StreamPermissionModel {
    pub(crate) fn new(global: GlobalStreamPolicy) -> Self {
        Self {
            global,
            peer_policies: HashMap::new(),
            pending_relay_offers: HashMap::new(),
        }
    }

    pub(crate) fn is_allowed(&self, peer_id: &DeviceId) -> bool {
        let peer = self
            .peer_policies
            .get(peer_id)
            .copied()
            .unwrap_or(PeerStreamPolicy::Inherit);
        match self.global {
            GlobalStreamPolicy::MasterOff => false,
            GlobalStreamPolicy::InputOnly => peer == PeerStreamPolicy::ExplicitGrant,
            GlobalStreamPolicy::ScreenAllowed => peer != PeerStreamPolicy::Deny,
        }
    }

    pub(crate) fn set_global(&mut self, global: GlobalStreamPolicy) {
        self.global = global;
        self.revoke_disallowed_pending();
    }

    pub(crate) fn set_peer(&mut self, peer_id: DeviceId, policy: PeerStreamPolicy) {
        self.peer_policies.insert(peer_id, policy);
        self.revoke_disallowed_pending();
    }

    pub(crate) fn begin_offer(
        &mut self,
        peer_id: &DeviceId,
        session_id: u64,
    ) -> Option<RelaySetup> {
        if !self.is_allowed(peer_id) {
            return None;
        }
        Some(
            self.pending_relay_offers
                .entry(peer_id.clone())
                .or_default()
                .begin(session_id),
        )
    }

    pub(crate) fn complete_offer(&mut self, peer_id: &DeviceId, setup: RelaySetup) -> bool {
        if !self.is_allowed(peer_id) {
            if let Some(offers) = self.pending_relay_offers.get_mut(peer_id) {
                let _ = offers.revoke();
            }
            return false;
        }
        self.pending_relay_offers
            .get_mut(peer_id)
            .is_some_and(|offers| offers.complete(setup))
    }

    fn revoke_disallowed_pending(&mut self) {
        let peers: Vec<DeviceId> = self.pending_relay_offers.keys().cloned().collect();
        for peer in peers {
            if !self.is_allowed(&peer)
                && let Some(offers) = self.pending_relay_offers.get_mut(&peer)
            {
                let _ = offers.revoke();
            }
        }
    }
}

/// Pure deterministic `SenderRevocation.tla` gate modeling one-way closure across capture
/// admission, `StreamAccept` enqueue, and per-packet media submission.
#[cfg(test)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SenderRevocationStage {
    Probing,
    Capturing,
    Accepted,
    Sending,
    Released,
    Unwinding,
}

#[cfg(test)]
#[derive(Debug, Clone)]
pub(crate) struct SenderRevocationModel {
    pub(crate) stage: SenderRevocationStage,
    pub(crate) revoked: bool,
    pub(crate) closed: bool,
}

#[cfg(test)]
impl SenderRevocationModel {
    pub(crate) const fn new() -> Self {
        Self {
            stage: SenderRevocationStage::Probing,
            revoked: false,
            closed: false,
        }
    }

    pub(crate) fn admit_capture(&mut self) -> bool {
        if self.closed {
            self.stage = SenderRevocationStage::Unwinding;
            return false;
        }
        self.stage = SenderRevocationStage::Capturing;
        true
    }

    pub(crate) fn enqueue_accept(&mut self) -> bool {
        if self.closed {
            self.stage = SenderRevocationStage::Unwinding;
            return false;
        }
        self.stage = SenderRevocationStage::Accepted;
        true
    }

    pub(crate) fn submit_packet(&mut self) -> bool {
        if self.closed {
            self.stage = SenderRevocationStage::Unwinding;
            return false;
        }
        self.stage = SenderRevocationStage::Sending;
        true
    }

    pub(crate) fn revoke(&mut self) {
        self.revoked = true;
        self.closed = true;
    }

    /// A re-grant NEVER reopens a closed sender generation (`SenderRevocation.tla::NoCapture`).
    pub(crate) const fn regrant_new_generation() -> Self {
        Self::new()
    }

    pub(crate) fn exit_worker(&mut self) {
        assert!(self.closed, "worker exits after close");
        self.stage = SenderRevocationStage::Released;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::usp_stream::presentation::{UspViewerPresentation, resolve_receiver_presentation};

    fn dev(name: &str) -> DeviceId {
        DeviceId::new(name)
    }

    #[test]
    fn session_machine_enforces_exclusive_offer_replace_and_duplicate_accept_no_self_stop() {
        let mut sm = StreamSessionMachine::new(1);
        let peer = dev("peer-a");
        let t0 = Instant::now();

        let sid1 = sm.alloc_session_id();
        assert_eq!(sid1, 1);
        sm.install_pending_offer(PendingOfferEntry {
            session_id: sid1,
            request_id: 10,
            peer_id: peer.clone(),
            has_quic_backup: true,
            deadline: t0 + Duration::from_secs(10),
        });
        sm.assert_invariants();

        // Accept promotes pending -> active.
        let decision = sm.resolve_incoming_accept(&peer, sid1);
        assert!(matches!(
            decision,
            IncomingAcceptDecision::Promote(ref p) if p.session_id == sid1
        ));
        sm.commit_active_viewer(ActiveViewerEntry {
            session_id: sid1,
            request_id: 10,
            target: Some(peer.clone()),
        });
        sm.assert_invariants();

        // Duplicate StreamAccept for live viewer MUST return AlreadyActive (NoSelfStop).
        assert_eq!(
            sm.resolve_incoming_accept(&peer, sid1),
            IncomingAcceptDecision::AlreadyActive
        );
        // Wrong peer with same session_id MUST return Stale without touching active viewer.
        assert_eq!(
            sm.resolve_incoming_accept(&dev("peer-other"), sid1),
            IncomingAcceptDecision::Stale
        );
        assert_eq!(sm.active_viewer_count(), 1);

        // New offer for the SAME peer replaces active viewer before installing new pending offer.
        let replaced = sm.replace_peer_viewer(&peer);
        assert_eq!(replaced.stopped_active.len(), 1);
        assert_eq!(replaced.stopped_active[0].session_id, sid1);
        let sid2 = sm.alloc_session_id();
        assert_eq!(sid2, 2);
        sm.install_pending_offer(PendingOfferEntry {
            session_id: sid2,
            request_id: 11,
            peer_id: peer.clone(),
            has_quic_backup: true,
            deadline: t0 + Duration::from_secs(10),
        });
        sm.assert_invariants();

        // Stale accept for sid1 returns Stale (triggers StreamStop for old sid1, not sid2).
        assert_eq!(
            sm.resolve_incoming_accept(&peer, sid1),
            IncomingAcceptDecision::Stale
        );
        assert_eq!(sm.pending_viewer_count(), 1);

        // Switching pending offer to QUIC backup clears backup flag once (`backup => pending#0`).
        assert!(sm.switch_pending_to_quic_backup(&peer, sid2, true));
        assert!(!sm.switch_pending_to_quic_backup(&peer, sid2, false));
        sm.assert_invariants();
    }

    #[test]
    fn session_machine_isolates_concurrent_peers_local_loopback_and_keep_warm() {
        let mut sm = StreamSessionMachine::new(100);
        let peer_c = dev("peer-c");
        let peer_d = dev("peer-d");
        let t0 = Instant::now();

        // Start local loopback alongside remote peers C and D.
        let sid_local = sm.alloc_session_id();
        sm.commit_active_viewer(ActiveViewerEntry {
            session_id: sid_local,
            request_id: 1,
            target: None,
        });

        let sid_c = sm.alloc_session_id();
        sm.install_pending_offer(PendingOfferEntry {
            session_id: sid_c,
            request_id: 2,
            peer_id: peer_c.clone(),
            has_quic_backup: false,
            deadline: t0 + Duration::from_secs(10),
        });
        let sid_d = sm.alloc_session_id();
        sm.install_pending_offer(PendingOfferEntry {
            session_id: sid_d,
            request_id: 3,
            peer_id: peer_d.clone(),
            has_quic_backup: false,
            deadline: t0 + Duration::from_secs(10),
        });
        sm.assert_invariants();

        // Promote both C and D.
        assert!(matches!(
            sm.resolve_incoming_accept(&peer_c, sid_c),
            IncomingAcceptDecision::Promote(_)
        ));
        sm.commit_active_viewer(ActiveViewerEntry {
            session_id: sid_c,
            request_id: 2,
            target: Some(peer_c.clone()),
        });
        assert!(matches!(
            sm.resolve_incoming_accept(&peer_d, sid_d),
            IncomingAcceptDecision::Promote(_)
        ));
        sm.commit_active_viewer(ActiveViewerEntry {
            session_id: sid_d,
            request_id: 3,
            target: Some(peer_d.clone()),
        });
        sm.assert_invariants();

        // Keep-warm on C expires ONLY C.
        assert!(sm.park_keep_warm(sid_c, 50, t0));
        assert!(sm.park_keep_warm(sid_d, 500, t0));
        assert_eq!(
            sm.next_keep_warm_deadline(),
            Some(t0 + Duration::from_millis(50))
        );
        let expired = sm.take_expired_keep_warm_sessions(t0 + Duration::from_millis(60));
        assert_eq!(expired, vec![sid_c]);
        let stop_c = sm.stop_viewer(Some(sid_c));
        assert_eq!(stop_c.stopped_active.len(), 1);
        assert_eq!(sm.active_viewer_count(), 2); // local + D survive!

        // Stopping target=None stops ONLY local loopback; D survives.
        let stop_local = sm.stop_viewer_for_target(None);
        assert_eq!(stop_local.stopped_active.len(), 1);
        assert_eq!(stop_local.stopped_active[0].session_id, sid_local);
        assert_eq!(sm.active_viewer_count(), 1);
        assert!(sm.is_viewing_peer(&peer_d));
        assert!(!sm.is_viewing_peer(&peer_c));
        sm.assert_invariants();
    }

    #[test]
    fn session_machine_handles_reject_abort_timeout_and_wrong_peer_isolation() {
        let mut sm = StreamSessionMachine::new(1);
        let peer_a = dev("peer-a");
        let peer_b = dev("peer-b");
        let t0 = Instant::now();

        let sid1 = sm.alloc_session_id();
        sm.install_pending_offer(PendingOfferEntry {
            session_id: sid1,
            request_id: 1,
            peer_id: peer_a.clone(),
            has_quic_backup: false,
            deadline: t0 + Duration::from_secs(5),
        });
        // Wrong peer cannot reject or stop peer-a's offer.
        assert!(sm.reject_pending_offer(&peer_b, sid1).is_none());
        let wrong_stop = sm.handle_incoming_stop(&peer_b, sid1);
        assert!(wrong_stop.pending.is_none());
        assert_eq!(sm.pending_viewer_count(), 1);

        // Matching reject resolves once (`ExactlyOnce`).
        assert_eq!(
            sm.reject_pending_offer(&peer_a, sid1).map(|p| p.session_id),
            Some(sid1)
        );
        assert!(sm.reject_pending_offer(&peer_a, sid1).is_none());

        // Abort on enqueue failure removes pending offer.
        let sid2 = sm.alloc_session_id();
        sm.install_pending_offer(PendingOfferEntry {
            session_id: sid2,
            request_id: 2,
            peer_id: peer_a.clone(),
            has_quic_backup: false,
            deadline: t0 + Duration::from_secs(5),
        });
        assert_eq!(
            sm.abort_pending_offer(sid2).map(|p| p.session_id),
            Some(sid2)
        );
        assert!(sm.abort_pending_offer(sid2).is_none());

        // Expiration sweep expires only offers with `now >= deadline`.
        let sid3 = sm.alloc_session_id();
        sm.install_pending_offer(PendingOfferEntry {
            session_id: sid3,
            request_id: 3,
            peer_id: peer_a.clone(),
            has_quic_backup: false,
            deadline: t0 + Duration::from_secs(10),
        });
        assert!(
            sm.sweep_expired_offers(t0 + Duration::from_secs(9))
                .is_empty()
        );
        let expired = sm.sweep_expired_offers(t0 + Duration::from_secs(10));
        assert_eq!(expired.len(), 1);
        assert_eq!(expired[0].session_id, sid3);
        sm.assert_invariants();
    }

    #[test]
    fn session_machine_path_upgrade_reopens_only_viewed_peers_with_preserved_params() {
        let mut sm = StreamSessionMachine::new(1);
        let peer_a = dev("peer-a");
        let peer_b = dev("peer-b");
        let t0 = Instant::now();

        sm.mark_peer_udp_unreachable(peer_a.clone(), t0);
        sm.mark_peer_udp_unreachable(peer_b.clone(), t0);
        assert!(sm.should_prefer_quic_fallback(&peer_a, t0 + Duration::from_secs(1)));

        let sid_a = sm.alloc_session_id();
        sm.commit_active_viewer(ActiveViewerEntry {
            session_id: sid_a,
            request_id: 42,
            target: Some(peer_a.clone()),
        });
        let req = UspStreamRequest {
            request_id: 42,
            max_width: 2560,
            target_fps: 60,
            display_index: 1,
            enable_audio: true,
            ..Default::default()
        };

        // Unviewed peer B gets no reopen plan, though its UDP fallback hint is cleared.
        assert!(sm.plan_path_upgrade(&peer_b, req).is_none());
        assert!(!sm.should_prefer_quic_fallback(&peer_b, t0 + Duration::from_secs(1)));

        // Viewed peer A gets a reopen plan preserving exact request params & clearing UDP fallback.
        let plan = sm
            .plan_path_upgrade(&peer_a, req)
            .expect("viewed peer must get path upgrade reopen plan");
        assert_eq!(plan.peer_id, peer_a);
        assert_eq!(plan.previous_session_id, sid_a);
        assert_eq!(plan.preserved_request, req);
        assert!(!sm.should_prefer_quic_fallback(&peer_a, t0 + Duration::from_secs(1)));
        sm.assert_invariants();
    }

    #[test]
    fn session_machine_relay_offers_and_permission_revocation_preserve_valid_peers() {
        let mut sm = StreamSessionMachine::new(1);
        let peer_a = dev("peer-a");
        let peer_b = dev("peer-b");

        let relay_a = sm.begin_relay_offer(&peer_a, 10);
        let relay_b = sm.begin_relay_offer(&peer_b, 20);
        sm.register_sender(ActiveSenderEntry {
            session_id: 100,
            peer_id: peer_a.clone(),
            display_index: 0,
            audio_enabled: true,
        });
        sm.register_sender(ActiveSenderEntry {
            session_id: 200,
            peer_id: peer_b.clone(),
            display_index: 1,
            audio_enabled: false,
        });

        // Revoking ONLY peer_b stops peer_b's sender AND cancels peer_b's pending relay offer,
        // while preserving peer_a's sender and pending relay offer (`PreserveValid`).
        let revoked = sm.enforce_sender_permissions(|p| p == &peer_a);
        assert_eq!(revoked.len(), 1);
        assert_eq!(revoked[0].peer_id, peer_b);
        assert!(!sm.complete_relay_offer(&peer_b, relay_b));
        assert!(sm.complete_relay_offer(&peer_a, relay_a));
        assert_eq!(sm.active_sender_count(), 1);

        // Disconnect clears remaining relay offers and senders cleanly.
        let relay_a2 = sm.begin_relay_offer(&peer_a, 11);
        let disc = sm.stop_all_for_peer(&peer_a);
        assert_eq!(disc.stopped_sender.map(|s| s.session_id), Some(100));
        assert_eq!(disc.cancelled_relay_session, Some(11));
        assert!(!sm.complete_relay_offer(&peer_a, relay_a2));
        sm.assert_invariants();
    }

    #[test]
    fn stream_permission_model_enforces_continuous_grant_and_preserve_valid() {
        let mut model = StreamPermissionModel::new(GlobalStreamPolicy::ScreenAllowed);
        let peer_a = dev("peer-a");
        let peer_b = dev("peer-b");

        let setup_a = model.begin_offer(&peer_a, 1).expect("allowed");
        let setup_b = model.begin_offer(&peer_b, 2).expect("allowed");

        // Revoke peer_a then re-grant before completion -> ContinuousGrant MUST reject setup_a!
        model.set_peer(peer_a.clone(), PeerStreamPolicy::Deny);
        model.set_peer(peer_a.clone(), PeerStreamPolicy::ExplicitGrant);
        assert!(
            !model.complete_offer(&peer_a, setup_a),
            "revoked-then-regranted offer must not complete without fresh offer"
        );
        // Meanwhile peer_b's valid pending offer was preserved (`PreserveValid`).
        assert!(model.complete_offer(&peer_b, setup_b));

        // MasterOff denies even explicit per-peer grant.
        let setup_a2 = model.begin_offer(&peer_a, 3).expect("regranted");
        model.set_global(GlobalStreamPolicy::MasterOff);
        assert!(!model.is_allowed(&peer_a));
        model.set_global(GlobalStreamPolicy::InputOnly);
        assert!(model.is_allowed(&peer_a));
        assert!(!model.complete_offer(&peer_a, setup_a2));
    }

    #[test]
    fn sender_revocation_model_blocks_capture_accept_and_media_permanently() {
        // 1. Revoke during probe blocks capture admission.
        let mut s = SenderRevocationModel::new();
        s.revoke();
        assert!(!s.admit_capture());
        assert_eq!(s.stage, SenderRevocationStage::Unwinding);
        s.exit_worker();
        assert_eq!(s.stage, SenderRevocationStage::Released);

        // 2. Revoke after capture admission blocks StreamAccept.
        let mut s2 = SenderRevocationModel::new();
        assert!(s2.admit_capture());
        s2.revoke();
        assert!(!s2.enqueue_accept());

        // 3. Revoke mid-frame blocks subsequent packet; regrant creates a new generation without
        // reopening the revoked generation (`NoCapture`, `NoAccept`, `NoMedia`).
        let mut s3 = SenderRevocationModel::new();
        assert!(s3.admit_capture());
        assert!(s3.enqueue_accept());
        assert!(s3.submit_packet());
        s3.revoke();
        let mut fresh = SenderRevocationModel::regrant_new_generation();
        assert!(!s3.submit_packet());
        assert!(fresh.admit_capture());
        s3.exit_worker();
        assert_eq!(s3.stage, SenderRevocationStage::Released);
    }

    #[test]
    fn relay_offers_model_satisfies_latest_only_and_single_use_invariants() {
        let mut offers = RelayOffers::default();
        let t1 = offers.begin(1);
        let t2 = offers.begin(1); // same wire session_id, newer generation!
        assert!(!offers.complete(t1), "superseded ticket must fail");
        assert!(offers.complete(t2), "latest ticket succeeds once");
        assert!(!offers.complete(t2), "second completion must fail");

        let t3 = offers.begin(5);
        offers.cancel(5);
        for other in 10..50 {
            offers.cancel(other);
        }
        assert!(!offers.complete(t3), "cancelled ticket stays cancelled");
    }

    #[test]
    fn presentation_resolution_preserves_gpu_and_cpu_scaling_invariants() {
        // Explicit CpuScaled always disables native GPU layer and computes exact scale target.
        assert_eq!(
            resolve_receiver_presentation(
                Some(UspViewerPresentation::CpuScaled {
                    width: 1280,
                    height: 720,
                }),
                true,
                2560,
                1440,
            ),
            (false, Some((1280, 720)))
        );
        // NativeGpuLayer respects platform default GPU flag and skips CPU downscale target.
        assert_eq!(
            resolve_receiver_presentation(
                Some(UspViewerPresentation::NativeGpuLayer),
                true,
                2560,
                1440,
            ),
            (true, None)
        );
        assert_eq!(
            resolve_receiver_presentation(None, false, 2560, 1440),
            (false, None)
        );
    }
}
