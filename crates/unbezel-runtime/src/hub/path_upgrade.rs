//! Moves a live peer onto a better connection at a moment that suits both sides.
//!
//! Each side used to decide alone once the new connection was up. When one side closed it
//! because it was busy, the other had already dropped the old connection and lost the peer. So
//! upgrades were refused outright while a screen was being viewed, and a stream that had started
//! over the relay stayed there.
//!
//! The new connection now carries the agreement itself. The follower sends `Ready` once its side
//! is quiet, and from then on only the leader decides. When the leader is quiet too it switches,
//! and its own `Ready` is the first message on the new connection. A side that gives up closes
//! the new connection, which the other side sees while it still has the old one.

use std::{
    collections::HashMap,
    time::{Duration, Instant},
};

use unbezel_proto::{ControlMessage, DeviceId, WanP2pSignal};
use unbezel_transport::PeerSession;

use super::{DeskHubRuntime, HubNotification, PATH_UPGRADE_CLOSE, PeerWireEvent, PendingPeerRpc};

/// How long nothing may have been exchanged with the peer. Long enough for the last message to
/// be acknowledged over a slow relay, short enough to fit between two sentences.
const QUIET: Duration = Duration::from_millis(400);
/// Keeping a spare connection is cheap. Opening another one is not.
const MAX_WAIT: Duration = Duration::from_secs(60);
pub(super) const POLL_INTERVAL: Duration = Duration::from_millis(100);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Step {
    Wait,
    Vote,
    Switch,
    GiveUp,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct Agreement {
    leader: bool,
    voted: bool,
    peer_ready: bool,
}

impl Agreement {
    const fn new(leader: bool) -> Self {
        Self {
            leader,
            voted: false,
            peer_ready: false,
        }
    }

    fn poll(&mut self, quiet: bool, expired: bool) -> Step {
        if quiet && self.leader && self.peer_ready {
            return Step::Switch;
        }
        if quiet && !self.leader && !self.voted {
            self.voted = true;
            return Step::Vote;
        }
        // The leader may already have switched once the follower has voted.
        if expired && (self.leader || !self.voted) {
            return Step::GiveUp;
        }
        Step::Wait
    }

    fn on_peer_ready(&mut self) -> Step {
        if self.leader {
            self.peer_ready = true;
            Step::Wait
        } else if self.voted {
            Step::Switch
        } else {
            Step::GiveUp
        }
    }
}

pub(super) struct PathUpgrade {
    id: u64,
    session: PeerSession,
    agreement: Agreement,
    started: Instant,
    quiet_since: Option<Instant>,
}

impl DeskHubRuntime {
    /// Holds `session` until both sides are ready, then replaces the current connection with it.
    /// Both sides must support `PATH_HANDOFF`, and exactly one of them must lead.
    pub(super) fn begin_path_upgrade(&mut self, session: PeerSession, leader: bool) {
        let peer_id = session.remote_device().id.clone();
        self.end_path_upgrade(&peer_id, "superseded by a newer connection");
        self.next_path_upgrade_id = self.next_path_upgrade_id.wrapping_add(1);
        let id = self.next_path_upgrade_id;
        let reader = session.clone();
        let wire = self.wire_tx.clone();
        let from = peer_id.clone();
        // Reads exactly one message. Everything after it belongs to the installed peer.
        tokio::spawn(async move {
            let ready = matches!(
                reader.recv_control().await,
                Ok(Some(ControlMessage::WanP2pSignal(signal))) if *signal == WanP2pSignal::Ready
            );
            let _ = wire.send(PeerWireEvent::PathUpgradeReady {
                peer_id: from,
                id,
                ready,
            });
        });
        self.path_upgrades.insert(
            peer_id,
            PathUpgrade {
                id,
                session,
                agreement: Agreement::new(leader),
                started: Instant::now(),
                quiet_since: None,
            },
        );
    }

    pub(super) fn poll_path_upgrades(&mut self) {
        let now = Instant::now();
        let peers: Vec<DeviceId> = self.path_upgrades.keys().cloned().collect();
        for peer_id in peers {
            let busy = self.is_exchanging_with(&peer_id, now);
            let Some(upgrade) = self.path_upgrades.get_mut(&peer_id) else {
                continue;
            };
            if upgrade.session.is_closed() {
                self.end_path_upgrade(&peer_id, "the new connection closed");
                continue;
            }
            if busy {
                upgrade.quiet_since = None;
            } else {
                upgrade.quiet_since.get_or_insert(now);
            }
            let quiet = upgrade
                .quiet_since
                .is_some_and(|since| now.saturating_duration_since(since) >= QUIET);
            let expired = now.saturating_duration_since(upgrade.started) >= MAX_WAIT;
            let step = upgrade.agreement.poll(quiet, expired);
            self.take_path_upgrade_step(&peer_id, step);
        }
    }

    pub(super) fn on_path_upgrade_ready(&mut self, peer_id: &DeviceId, id: u64, ready: bool) {
        let Some(upgrade) = self.path_upgrades.get_mut(peer_id).filter(|u| u.id == id) else {
            return;
        };
        let step = if ready {
            upgrade.agreement.on_peer_ready()
        } else {
            Step::GiveUp
        };
        self.take_path_upgrade_step(peer_id, step);
    }

    fn take_path_upgrade_step(&mut self, peer_id: &DeviceId, step: Step) {
        match step {
            Step::Wait => {}
            Step::Vote => {
                if let Some(upgrade) = self.path_upgrades.get(peer_id) {
                    let session = upgrade.session.clone();
                    tokio::spawn(async move {
                        let ready = ControlMessage::WanP2pSignal(Box::new(WanP2pSignal::Ready));
                        if session.send_control(&ready).await.is_err() {
                            session.close("path upgrade failed");
                        }
                    });
                }
            }
            Step::Switch => self.switch_path(peer_id),
            Step::GiveUp => self.end_path_upgrade(peer_id, "the peer stayed busy"),
        }
    }

    fn switch_path(&mut self, peer_id: &DeviceId) {
        let new_is_wan = |u: &PathUpgrade| u.session.connection_path().is_wan();
        if self.path_upgrades.get(peer_id).is_some_and(new_is_wan)
            && self
                .peers
                .get(peer_id)
                .is_some_and(|p| !p.session.connection_path().is_wan())
        {
            self.end_path_upgrade(peer_id, "already on the local network");
            return;
        }
        let Some(upgrade) = self.path_upgrades.remove(peer_id) else {
            return;
        };
        let now_ms = self.now_ms();
        self.replace_existing_peer(peer_id, now_ms, PATH_UPGRADE_CLOSE, false);
        let first = upgrade
            .agreement
            .leader
            .then(|| ControlMessage::WanP2pSignal(Box::new(WanP2pSignal::Ready)));
        self.install_peer(upgrade.session, None, None, first);
        let result = if self.peers.contains_key(peer_id) {
            Ok(())
        } else {
            Err("the new connection was refused".to_owned())
        };
        let _ = self.notify_tx.send(HubNotification::PathUpgradeFinished {
            peer_id: peer_id.clone(),
            result,
        });
    }

    /// Drops a pending upgrade. The current connection stays as it is.
    pub(super) fn end_path_upgrade(&mut self, peer_id: &DeviceId, reason: &str) {
        if let Some(upgrade) = self.path_upgrades.remove(peer_id) {
            upgrade.session.close(reason);
            let _ = self.notify_tx.send(HubNotification::PathUpgradeFinished {
                peer_id: peer_id.clone(),
                result: Err(reason.to_owned()),
            });
        }
    }

    /// Something is under way with `peer_id` that would break, or lose its last message, if the
    /// connection changed now. Viewing a screen is not: the viewer asks for the stream again.
    fn is_exchanging_with(&self, peer_id: &DeviceId, now: Instant) -> bool {
        fn waits_for<T>(map: &HashMap<u64, PendingPeerRpc<T>>, id: &DeviceId) -> bool {
            map.values().any(|p| p.peer_id == *id)
        }
        let Some(peer) = self.peers.get(peer_id) else {
            return false;
        };
        let holds_input = (self.controlling_peer.as_ref() == Some(peer_id)
            && !(self.injector.held_keys().is_empty() && self.injector.held_buttons().is_empty()))
            || (self.engine.remote_window_target() == Some(peer_id)
                && !(self.engine.remote_window_held_keys().is_empty()
                    && self.engine.remote_window_held_buttons().is_empty()));
        peer.exchanged_within(QUIET, now)
            || holds_input
            || self.engine.focus().active_device == *peer_id
            || peer.session.bulk_transfers() > 0
            || self.in_flight_relayed_offers.contains_key(peer_id)
            || self.pending_usp_cap_starts.contains_key(peer_id)
            || waits_for(&self.pending_captures, peer_id)
            || waits_for(&self.pending_actions, peer_id)
            || waits_for(&self.pending_ui_trees, peer_id)
            || waits_for(&self.pending_states, peer_id)
            || waits_for(&self.pending_tasks, peer_id)
            || waits_for(&self.pending_caps, peer_id)
            || waits_for(&self.pending_cmds, peer_id)
            || waits_for(&self.pending_file_prepares, peer_id)
            || waits_for(&self.pending_file_pushes, peer_id)
            || waits_for(&self.pending_wol, peer_id)
            || self
                .pending_file_pulls
                .values()
                .any(|p| p.peer_id == *peer_id)
            || self
                .pending_diagnostics
                .values()
                .any(|p| p.peer_id == *peer_id)
            || self
                .active_cmd_cancels
                .lock()
                .is_ok_and(|running| !running.is_empty())
    }
}

#[cfg(test)]
mod tests {
    use std::collections::{HashSet, VecDeque};

    use super::*;

    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
    enum Path {
        Old,
        New,
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
    struct Side {
        agreement: Agreement,
        pending: bool,
        path: Path,
    }

    /// Leader first. `ready` is a message on its way to that side.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
    struct World {
        sides: [Side; 2],
        ready: [bool; 2],
        new_closed: bool,
    }

    impl World {
        fn apply(mut self, who: usize, step: Step) -> Self {
            match step {
                Step::Wait => {}
                Step::Vote => self.ready[1 - who] = true,
                Step::Switch => {
                    self.sides[who].path = Path::New;
                    self.sides[who].pending = false;
                    if self.sides[who].agreement.leader {
                        self.ready[1 - who] = true;
                    }
                }
                Step::GiveUp => {
                    self.sides[who].pending = false;
                    self.new_closed = true;
                }
            }
            self
        }

        fn next(self) -> Vec<Self> {
            let mut out = Vec::new();
            for who in 0..2 {
                if !self.sides[who].pending {
                    continue;
                }
                // Messages sent before the close are still delivered first.
                if self.ready[who] {
                    let mut w = self;
                    w.ready[who] = false;
                    let step = w.sides[who].agreement.on_peer_ready();
                    out.push(w.apply(who, step));
                } else if self.new_closed {
                    out.push(self.apply(who, Step::GiveUp));
                    continue;
                }
                for (quiet, expired) in [(false, false), (true, false), (false, true), (true, true)]
                {
                    let mut w = self;
                    let step = w.sides[who].agreement.poll(quiet, expired);
                    out.push(w.apply(who, step));
                }
            }
            out
        }
    }

    /// Every order of polls, messages, interruptions and timeouts.
    #[test]
    fn both_sides_always_end_on_the_same_connection() {
        let side = |leader| Side {
            agreement: Agreement::new(leader),
            pending: true,
            path: Path::Old,
        };
        let start = World {
            sides: [side(true), side(false)],
            ready: [false; 2],
            new_closed: false,
        };
        let mut seen = HashSet::from([start]);
        let mut queue = VecDeque::from([start]);
        let (mut switched, mut stayed) = (0, 0);
        while let Some(world) = queue.pop_front() {
            let [leader, follower] = world.sides;
            assert!(
                follower.path == Path::Old || leader.path == Path::New,
                "the follower switched alone: {world:?}"
            );
            if leader.path == Path::New {
                assert!(
                    !world.new_closed,
                    "the new connection closed under the leader: {world:?}"
                );
            }
            if !leader.pending && !follower.pending {
                assert_eq!(leader.path, follower.path, "{world:?}");
                match leader.path {
                    Path::New => switched += 1,
                    Path::Old => stayed += 1,
                }
            }
            for next in world.next() {
                if seen.insert(next) {
                    queue.push_back(next);
                }
            }
        }
        assert!(switched > 0 && stayed > 0, "{switched} {stayed}");
    }
}
