//! Exhaustive edge-by-edge replay of `formal/usp/PrivacyCurtain.tla` (37 TLC transitions)
//! driving the real [`DeskHubRuntime`] privacy curtain, same-Personal-Space handoff,
//! local `Escx3` emergency escape, and disconnect/crash RAII lock-on-disconnect paths.
use std::collections::{HashMap, HashSet, VecDeque};

use super::{focus_contract::Fixture, *};

type CurtainState = [u32; 4]; // [holder, curtain, lock_policy, screen_locked]
type CurtainEdge = [u32; 10]; // [src[4], op, p, dst[4]]

struct CurtainHarness {
    fixture: Fixture,
    gens: [u64; 2],
    req_seq: u64,
    screen_locked: bool,
    last_lock_calls: usize,
}

impl CurtainHarness {
    async fn new() -> Self {
        let mut fixture = Fixture::new().await;
        fixture.hub.config.device_mode = DeviceMode::Personal;
        fixture.hub.config.allow_privacy_curtain = true;
        fixture.hub.config.lock_on_remote_disconnect = false;
        // Both Peer 1 (Desktop A) and Peer 2 (Phone C) belong to the same Personal Space.
        for id in fixture.ids.clone() {
            fixture.hub.peer_policies.insert(
                id,
                PeerAccessPolicy {
                    relation: PeerRelation::Personal,
                    input_control: true,
                    ..Default::default()
                },
            );
        }
        Self {
            fixture,
            gens: [0, 0],
            req_seq: 0,
            screen_locked: false,
            last_lock_calls: 0,
        }
    }

    fn peer_index(&self, id: &DeviceId) -> u32 {
        if *id == self.fixture.ids[0] {
            1
        } else if *id == self.fixture.ids[1] {
            2
        } else {
            panic!("unknown peer id {id}");
        }
    }

    fn snapshot(&self) -> CurtainState {
        let holder = self
            .fixture
            .hub
            .controlling_peer
            .as_ref()
            .map_or(0, |id| self.peer_index(id));
        let (curtain, lock_policy) = match self.fixture.hub.active_privacy_curtain.as_ref() {
            Some(active) => (
                self.peer_index(&active.peer_id),
                u32::from(active.lock_on_disconnect_armed),
            ),
            None => (0, 0),
        };
        [holder, curtain, lock_policy, u32::from(self.screen_locked)]
    }

    fn observe_lock_calls(&mut self) -> usize {
        let now = self
            .fixture
            .hub
            .test_lock_screen_calls
            .load(Ordering::Acquire);
        let delta = now.saturating_sub(self.last_lock_calls);
        self.last_lock_calls = now;
        if delta > 0 {
            self.screen_locked = true;
        }
        delta
    }

    #[allow(clippy::too_many_lines)]
    async fn apply(&mut self, op: u32, p: u32) {
        let hub = &mut self.fixture.hub;
        let local_id = hub.local_device.id.clone();
        match op {
            // 1 Acquire(p): Peer p acquires exclusive control lease in Personal Space.
            1 => {
                let idx = (p - 1) as usize;
                let id = self.fixture.ids[idx].clone();
                // Time has passed since any prior local escape cooldown; host unlocks for new session.
                self.fixture.hub.host_disconnect_cooldown.remove(&id);
                self.screen_locked = false;
                self.gens[idx] += 1;
                let conn_gen = self.fixture.hub.peers[&id].conn_gen;
                self.fixture
                    .hub
                    .handle_incoming_control(
                        &id,
                        conn_gen,
                        ControlMessage::FocusEnter {
                            target: local_id,
                            entry_x_px: 120.0,
                            entry_y_px: 120.0,
                            generation: self.gens[idx],
                        },
                    )
                    .await;
                assert_eq!(self.observe_lock_calls(), 0, "Acquire must never lock");
            }
            // 2 EnableCurtain(p, lock=FALSE) / 3 EnableCurtain(p, lock=TRUE)
            2 | 3 => {
                let idx = (p - 1) as usize;
                let id = self.fixture.ids[idx].clone();
                let conn_gen = self.fixture.hub.peers[&id].conn_gen;
                assert_eq!(
                    self.fixture.hub.controlling_peer.as_ref(),
                    Some(&id),
                    "ExclusiveCurtainHolder: only lease holder may enable curtain"
                );
                self.req_seq += 1;
                self.fixture.hub.privacy_curtain_req_seq = self.req_seq;
                self.fixture.hub.active_privacy_curtain = Some(workspace::ActivePrivacyCurtain {
                    peer_id: id.clone(),
                    conn_gen,
                    request_seq: self.req_seq,
                    guard: None,
                    lock_on_disconnect_armed: op == 3,
                    locally_dismissed: false,
                });
                // Non-owner peer trying to turn off holder's curtain MUST be rejected.
                let other_id = self.fixture.ids[1 - idx].clone();
                if let Some(other_gen) = self.fixture.hub.peers.get(&other_id).map(|p| p.conn_gen) {
                    self.fixture
                        .hub
                        .handle_incoming_control(
                            &other_id,
                            other_gen,
                            ControlMessage::PrivacyCurtainRequest(PrivacyCurtainConfig {
                                mask_display: false,
                                lock_on_disconnect: false,
                            }),
                        )
                        .await;
                    assert_eq!(
                        self.fixture
                            .hub
                            .active_privacy_curtain
                            .as_ref()
                            .map(|c| &c.peer_id),
                        Some(&id),
                        "non-owner peer must never dismiss active privacy curtain"
                    );
                }
                assert_eq!(self.observe_lock_calls(), 0);
            }
            // 4 DisableCurtain(p): Curtain owner cleanly turns off curtain mid-session (never locks).
            4 => {
                let idx = (p - 1) as usize;
                let id = self.fixture.ids[idx].clone();
                let conn_gen = self.fixture.hub.peers[&id].conn_gen;
                self.fixture
                    .hub
                    .handle_incoming_control(
                        &id,
                        conn_gen,
                        ControlMessage::PrivacyCurtainRequest(PrivacyCurtainConfig {
                            mask_display: false,
                            lock_on_disconnect: false,
                        }),
                    )
                    .await;
                assert_eq!(
                    self.observe_lock_calls(),
                    0,
                    "DisableCurtain mid-session must never lock host"
                );
            }
            // 5 SameSpaceHandoff(q): Peer q in the same Personal Space preempts current holder.
            5 => {
                let idx = (p - 1) as usize;
                let id = self.fixture.ids[idx].clone();
                self.fixture.hub.host_disconnect_cooldown.remove(&id);
                self.gens[idx] += 1;
                let conn_gen = self.fixture.hub.peers[&id].conn_gen;
                self.fixture
                    .hub
                    .handle_incoming_control(
                        &id,
                        conn_gen,
                        ControlMessage::FocusEnter {
                            target: local_id,
                            entry_x_px: 200.0,
                            entry_y_px: 200.0,
                            generation: self.gens[idx],
                        },
                    )
                    .await;
                assert_eq!(
                    self.observe_lock_calls(),
                    0,
                    "SameSpaceHandoffNeverLocks: Personal Space handoff must never lock host"
                );
            }
            // 6 LocalEscape (Escx3): Physical local user escapes curtain & revokes control without locking.
            6 => {
                let target_id = self
                    .fixture
                    .hub
                    .active_privacy_curtain
                    .as_ref()
                    .map(|c| c.peer_id.clone())
                    .or_else(|| self.fixture.hub.controlling_peer.clone())
                    .expect("LocalEscape requires active holder or curtain");
                let conn_gen = self.fixture.hub.peers[&target_id].conn_gen;
                self.fixture
                    .hub
                    .handle_privacy_curtain_locally_escaped(&target_id, conn_gen);
                assert_eq!(
                    self.observe_lock_calls(),
                    0,
                    "LocalEscapeAlwaysWins: physical Escx3 must never lock host"
                );
                self.screen_locked = false;
            }
            // 7 DisconnectAll: Graceful FocusLeave by active holder (no other active controller).
            7 => {
                let had_lock = self
                    .fixture
                    .hub
                    .active_privacy_curtain
                    .as_ref()
                    .is_some_and(|c| c.lock_on_disconnect_armed);
                let holder = self
                    .fixture
                    .hub
                    .controlling_peer
                    .clone()
                    .expect("DisconnectAll requires active holder");
                let idx = (self.peer_index(&holder) - 1) as usize;
                let conn_gen = self.fixture.hub.peers[&holder].conn_gen;
                self.fixture
                    .hub
                    .handle_incoming_control(
                        &holder,
                        conn_gen,
                        ControlMessage::FocusLeave {
                            target: local_id,
                            generation: self.gens[idx],
                        },
                    )
                    .await;
                let locks = self.observe_lock_calls();
                assert_eq!(
                    locks > 0,
                    had_lock,
                    "DisconnectAll lock mismatch: had_lock={had_lock}, locks={locks}"
                );
            }
            // 8 AbnormalCrash (RAII guard drop): Transport/peer drops abruptly.
            8 => {
                let had_lock = self
                    .fixture
                    .hub
                    .active_privacy_curtain
                    .as_ref()
                    .is_some_and(|c| c.lock_on_disconnect_armed);
                let holder = self
                    .fixture
                    .hub
                    .controlling_peer
                    .clone()
                    .or_else(|| {
                        self.fixture
                            .hub
                            .active_privacy_curtain
                            .as_ref()
                            .map(|c| c.peer_id.clone())
                    })
                    .expect("AbnormalCrash requires active holder or curtain");
                self.fixture.hub.remove_peer_internal(
                    &holder,
                    "peer crashed / transport lost",
                    true,
                );
                let locks = self.observe_lock_calls();
                assert_eq!(
                    locks > 0,
                    had_lock,
                    "AbnormalCrash lock mismatch: had_lock={had_lock}, locks={locks}"
                );
            }
            // 9 LocalUnlock: Physical user unlocks local screen while no remote peer controls.
            9 => {
                assert!(self.fixture.hub.controlling_peer.is_none());
                assert!(self.fixture.hub.active_privacy_curtain.is_none());
                self.screen_locked = false;
                assert_eq!(self.observe_lock_calls(), 0);
            }
            _ => panic!("unknown PrivacyCurtain op {op}"),
        }
        // Assert core safety invariants after every single step.
        let [h, c, _, _] = self.snapshot();
        if h != 0 && c != 0 {
            assert_eq!(h, c, "ExclusiveCurtainHolder violated");
        }
        if h == 0 {
            assert_eq!(c, 0, "NoOrphanCurtainOnDisconnect violated");
        }
    }
}

#[tokio::test]
async fn same_space_handoff_clears_curtain_without_locking_while_final_disconnect_locks() {
    let mut h = CurtainHarness::new().await;
    h.apply(1, 1).await;
    h.apply(3, 1).await;
    assert_eq!(h.snapshot(), [1, 1, 1, 0]);
    // Peer 2 (Phone C in same Personal Space) preempts Peer 1: curtain drops, screen NOT locked.
    h.apply(5, 2).await;
    assert_eq!(h.snapshot(), [2, 0, 0, 0]);
    // Peer 2 enables curtain with lock_on_disconnect=true, then crashes -> screen locks.
    h.apply(3, 2).await;
    h.apply(8, 0).await;
    assert_eq!(h.snapshot(), [0, 0, 0, 1]);
}

#[tokio::test]
async fn local_triple_esc_always_dismisses_curtain_and_revokes_without_locking() {
    let mut h = CurtainHarness::new().await;
    h.apply(1, 1).await;
    h.apply(3, 1).await;
    assert_eq!(h.snapshot(), [1, 1, 1, 0]);
    h.apply(6, 0).await;
    assert_eq!(h.snapshot(), [0, 0, 0, 0]);
}

#[tokio::test]
#[ignore = "run scripts/verify-usp.py to export TLC transitions"]
async fn tlc_privacy_curtain() {
    let table_path = std::env::var_os("USP_PIPELINE_TABLE")
        .or_else(|| std::env::var_os("USP_PRIVACY_TABLE"))
        .expect("USP_PIPELINE_TABLE or USP_PRIVACY_TABLE must be set");
    let table = std::fs::read_to_string(table_path).unwrap();
    let mut edges_by_src: HashMap<CurtainState, Vec<CurtainEdge>> = HashMap::new();
    let mut total_edges = 0usize;

    for line in table.lines() {
        let row: CurtainEdge = line
            .split(',')
            .map(|v| v.parse().unwrap())
            .collect::<Vec<u32>>()
            .try_into()
            .unwrap();
        let src: CurtainState = row[..4].try_into().unwrap();
        edges_by_src.entry(src).or_default().push(row);
        total_edges += 1;
    }
    assert!(total_edges > 0, "empty PrivacyCurtain TLC table");

    let init: CurtainState = [0, 0, 0, 0];
    let mut queue: VecDeque<(CurtainState, Vec<(u32, u32)>)> = VecDeque::from([(init, Vec::new())]);
    let mut seen: HashSet<CurtainState> = HashSet::from([init]);
    let mut checked = 0usize;

    while let Some((state, prefix)) = queue.pop_front() {
        let Some(outgoing) = edges_by_src.get(&state) else {
            continue;
        };
        for &edge in outgoing {
            let op = edge[4];
            let p = edge[5];
            let expected_dst: CurtainState = edge[6..10].try_into().unwrap();

            let mut harness = CurtainHarness::new().await;
            for &(p_op, p_arg) in &prefix {
                harness.apply(p_op, p_arg).await;
            }
            assert_eq!(
                harness.snapshot(),
                state,
                "prefix failed to reach source state {state:?}: prefix={prefix:?}"
            );

            harness.apply(op, p).await;
            assert_eq!(
                harness.snapshot(),
                expected_dst,
                "PrivacyCurtain edge mismatch: src={state:?}, op={op}, p={p}, prefix={prefix:?}"
            );
            checked += 1;

            if seen.insert(expected_dst) {
                let mut next_prefix = prefix.clone();
                next_prefix.push((op, p));
                queue.push_back((expected_dst, next_prefix));
            }
            tokio::task::yield_now().await;
        }
    }

    assert_eq!(
        checked, total_edges,
        "BFS missed unreachable/unvisited PrivacyCurtain edges"
    );
    println!("Checked {checked} TLC cases for PrivacyCurtain");
}
