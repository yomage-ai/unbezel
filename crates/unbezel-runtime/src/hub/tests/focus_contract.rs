//! `ControlLease.tla` drives the production receive paths, using two loopback
//! connections and the mock OS injector. No background hub loop races the replay.
//!
//! Covers both base (`fixed`, 2,706 edges) and extended Personal-mode preemption,
//! lease-gated `InputText`, and synchronous permission revocation (`extended`, 4,616 edges).
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::AtomicUsize;

use super::*;
use unbezel_platform::mock::InjectedAction;
use unbezel_proto::{ButtonState, MouseButton};

#[derive(Debug)]
struct CountingInjector {
    inner: Arc<dyn InputInjector>,
    type_text_calls: Arc<AtomicUsize>,
}

impl InputInjector for CountingInjector {
    fn warp_absolute(&self, x: f32, y: f32) -> Result<(), PlatformError> {
        self.inner.warp_absolute(x, y)
    }
    fn move_delta(&self, dx: f32, dy: f32) -> Result<(), PlatformError> {
        self.inner.move_delta(dx, dy)
    }
    fn mouse_button(&self, button: MouseButton, state: ButtonState) -> Result<(), PlatformError> {
        self.inner.mouse_button(button, state)
    }
    fn scroll(&self, dx: f32, dy: f32) -> Result<(), PlatformError> {
        self.inner.scroll(dx, dy)
    }
    fn key(&self, code: KeyCode, state: KeyState) -> Result<(), PlatformError> {
        self.inner.key(code, state)
    }
    fn send_sas(&self) -> Result<(), PlatformError> {
        self.inner.send_sas()
    }
    fn type_text(&self, text: &str) -> Result<(), PlatformError> {
        self.type_text_calls.fetch_add(1, Ordering::AcqRel);
        self.inner.type_text(text)
    }
    fn release_all(&self) -> Result<(), PlatformError> {
        self.inner.release_all()
    }
    fn cursor_position(&self) -> (f32, f32) {
        self.inner.cursor_position()
    }
    fn held_keys(&self) -> Vec<KeyCode> {
        self.inner.held_keys()
    }
    fn held_buttons(&self) -> Vec<MouseButton> {
        self.inner.held_buttons()
    }
}

pub(super) struct Fixture {
    pub(super) hub: DeskHubRuntime,
    pub(super) ids: [DeviceId; 2],
    pub(super) type_text_calls: Arc<AtomicUsize>,
    pub(super) busy_rxs: [mpsc::UnboundedReceiver<DeviceId>; 2],
    pub(super) mock: MockPlatform,
    _nodes: Vec<QuicNode>,
    _dir: tempfile::TempDir,
}

impl Fixture {
    pub(super) async fn new() -> Self {
        let local = make_device("host", Platform::MacOs, 1920, 1080, 24.0);
        let mut nodes = vec![bind_test_node(&local)];
        let addr = nodes[0].local_addr().unwrap();
        let (mock, bundle) = MockPlatform::create();
        let (mut services, _rx) = split_platform_bundle(bundle).unwrap();
        let type_text_calls = Arc::new(AtomicUsize::new(0));
        services.injector = Arc::new(CountingInjector {
            inner: services.injector,
            type_text_calls: Arc::clone(&type_text_calls),
        });
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = HubConfig::new(Edge::Right, dir.path().to_owned());
        cfg.poll_local_clipboard = false;
        let (mut hub, _client, _cmd, _wire, _notify) =
            DeskHubRuntime::build(local, services, cfg).unwrap();
        let ids = [DeviceId::new("A"), DeviceId::new("B")];
        let mut busy_rxs = Vec::with_capacity(2);
        for (id, edge) in ids.iter().zip([Edge::Right, Edge::Left]) {
            let node = bind_test_node(&make_device(
                id.as_str(),
                Platform::Windows,
                1920,
                1080,
                24.0,
            ));
            let (incoming, remote) = tokio::join!(nodes[0].accept(), node.connect(addr));
            let remote = remote.unwrap();
            let (busy_tx, busy_rx) = mpsc::unbounded_channel();
            tokio::spawn(async move {
                while let Ok(Some(msg)) = remote.recv_control().await {
                    if let ControlMessage::ControlBusy { holder, .. } = msg {
                        let _ = busy_tx.send(holder);
                    }
                }
            });
            busy_rxs.push(busy_rx);
            hub.add_peer(incoming.unwrap().unwrap(), Some(edge), None);
            nodes.push(node);
        }
        Self {
            hub,
            ids,
            type_text_calls,
            busy_rxs: busy_rxs.try_into().unwrap(),
            mock,
            _nodes: nodes,
            _dir: dir,
        }
    }

    fn drain_busy(&mut self) {
        for rx in &mut self.busy_rxs {
            while rx.try_recv().is_ok() {}
        }
    }

    // Per-peer codes are 13 apart. Two serials straddle the u32 wrap.
    async fn step(&mut self, code: u32) {
        if code == 27 || code == 28 {
            let op = if code == 27 { 14 } else { 15 };
            self.step_pair(1, op).await;
            return;
        }
        let p = (code - 1) / 13 + 1;
        let op = (code - 1) % 13 + 1;
        self.step_pair(p, op).await;
    }

    /// Executes one `(peer: 1..=2, op: 1..=19)` step from `ControlLease.tla`.
    #[allow(clippy::too_many_lines)]
    async fn step_pair(&mut self, p: u32, op: u32) {
        if op == 14 || op == 15 {
            let hub = &mut self.hub;
            if op == 14 {
                let id = hub.controlling_peer.as_ref().unwrap();
                let timeout = hub.config.engine_config.heartbeat_timeout_ms;
                hub.peers.get_mut(id).unwrap().last_activity = Instant::now()
                    .checked_sub(Duration::from_millis(timeout + 10))
                    .unwrap();
            } else {
                hub.controlling_last_input_at =
                    Instant::now().checked_sub(hub.config.control_lease_idle_timeout);
            }
            hub.handle_heartbeat_tick();
            return;
        }
        if op == 18 || op == 19 {
            let allow = op == 19;
            self.hub
                .handle_command(HubCommand::SetAllowRemoteAccess { allow: Some(allow) })
                .await;
            for id in self.ids.clone() {
                let policy = if allow {
                    PeerAccessPolicy::default()
                } else {
                    PeerAccessPolicy {
                        input_control: false,
                        ..Default::default()
                    }
                };
                self.hub
                    .handle_command(HubCommand::SetPeerPolicy {
                        device_id: id,
                        policy,
                    })
                    .await;
            }
            return;
        }
        let id = self.ids[(p - 1) as usize].clone();
        let gen_idx = if op == 16 || op == 17 {
            op - 15
        } else {
            1 + ((op - 1) % 2)
        };
        let seq = if gen_idx == 1 { u32::MAX - 1 } else { 0 };
        let hub = &mut self.hub;
        let target = hub.local_device.id.clone();
        let msg = match op {
            1 | 2 => ControlMessage::FocusEnter {
                target,
                entry_x_px: 10.0,
                entry_y_px: 10.0,
                generation: u64::from(seq),
            },
            3 | 4 => {
                return hub.handle_incoming_datagram(
                    &id,
                    DatagramFrame::PointerWarp {
                        seq,
                        x_px: 10.0,
                        y_px: 10.0,
                    },
                );
            }
            5 | 6 => ControlMessage::FocusLeave {
                target,
                generation: u64::from(seq),
            },
            7 | 8 => ControlMessage::Key {
                code: KeyCode::KeyA,
                state: if op == 7 {
                    KeyState::Down
                } else {
                    KeyState::Up
                },
            },
            9 | 10 => ControlMessage::MouseButton {
                button: MouseButton::Left,
                state: if op == 9 {
                    ButtonState::Down
                } else {
                    ButtonState::Up
                },
            },
            11 => {
                return hub.handle_incoming_datagram(
                    &id,
                    DatagramFrame::PointerDelta {
                        seq,
                        dx: 1.0,
                        dy: 0.0,
                    },
                );
            }
            12 => ControlMessage::ReleaseAllInputs,
            13 => {
                hub.handle_command(HubCommand::ReleaseControlLease).await;
                return;
            }
            16 | 17 => ControlMessage::InputText {
                generation: u64::from(seq),
                text: "t".to_owned(),
            },
            _ => unreachable!("unknown ControlLease op {op}"),
        };
        hub.handle_incoming_control(&id, hub.peers[&id].conn_gen, msg)
            .await;
    }

    async fn trace(&mut self, ops: &[u32]) {
        for &op in ops {
            self.step(op).await;
        }
    }

    fn reset_state(&mut self, shared: bool) {
        self.hub.release_control_lease();
        self.hub.config.device_mode = if shared {
            DeviceMode::Shared
        } else {
            DeviceMode::Personal
        };
        self.hub.config.allow_remote_access = Some(true);
        self.hub.peer_policies.clear();
        self.hub.host_disconnect_cooldown.clear();
        self.hub.last_busy_sent_at.clear();
        for peer in self.hub.peers.values_mut() {
            peer.entry_warp = EntryWarpTracker::default();
            peer.last_activity = Instant::now();
            assert!(!peer.session.is_closed());
        }
        self.drain_busy();
    }

    fn check(&self, owner: u32, key: bool, button: bool, ctx: &str) {
        let expected = if owner == 0 {
            None
        } else {
            Some(&self.ids[(owner - 1) as usize])
        };
        let hub = &self.hub;
        assert_eq!(hub.controlling_peer.as_ref(), expected, "{ctx}");
        assert_eq!(
            hub.controlling_peer_label.is_some(),
            expected.is_some(),
            "{ctx}"
        );
        assert_eq!(
            hub.controlling_last_input_at.is_some(),
            expected.is_some(),
            "{ctx}"
        );
        assert_eq!(
            hub.controlling_lease_acquired_ms != 0,
            expected.is_some(),
            "{ctx}"
        );
        assert_eq!(!hub.injector.held_keys().is_empty(), key, "{ctx}");
        assert_eq!(!hub.injector.held_buttons().is_empty(), button, "{ctx}");
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.hub.shutdown_all_peers();
    }
}

#[tokio::test]
async fn late_down_cannot_reopen_a_completed_generation() {
    for op in [7, 9] {
        let mut f = Fixture::new().await;
        let ops = [1, 5, op];
        f.trace(&ops).await;
        f.check(0, false, false, &format!("{ops:?}"));
    }
}

#[tokio::test]
async fn release_inputs_keeps_handoff_lease() {
    let mut f = Fixture::new().await;
    let ops = [1, 7, 9, 12];
    f.trace(&ops).await;
    f.check(1, false, false, &format!("{ops:?}"));
}

#[tokio::test]
async fn shared_handoff_has_no_gap_for_another_controller() {
    let mut f = Fixture::new().await;
    f.hub.config.device_mode = DeviceMode::Shared;
    let controller = f.ids[0].clone();
    let host = f.hub.local_device.id.clone();
    let conn = f.hub.peers[&controller].conn_gen;
    let mut sender = DeskEngine::new(
        controller.clone(),
        f.hub.engine.layout().clone(),
        EngineConfig::default(),
    )
    .unwrap();
    sender.handle(EngineInput::PeerConnected {
        device: host.clone(),
        now_ms: 0,
    });
    let mut contested = false;
    for input in [
        EngineInput::FocusDevice {
            target: host,
            now_ms: 1,
        },
        EngineInput::LocalKey {
            code: KeyCode::KeyA,
            state: KeyState::Down,
            now_ms: 2,
        },
        EngineInput::PromotePhysicalToSlide {
            edge: None,
            now_ms: 3,
        },
    ] {
        for effect in sender.handle(input) {
            match effect {
                EngineEffect::SendControl { message, .. } => {
                    let clear = matches!(message, ControlMessage::ReleaseAllInputs);
                    f.hub
                        .handle_incoming_control(&controller, conn, message)
                        .await;
                    if clear {
                        // B races the next FocusEnter after A released its keys.
                        f.step(14).await;
                        contested = true;
                    }
                }
                EngineEffect::SendDatagram { frame, .. } => {
                    f.hub.handle_incoming_datagram(&controller, frame);
                }
                _ => continue,
            }
            assert_eq!(f.hub.controlling_peer.as_ref(), Some(&controller));
        }
    }
    assert!(contested);
    assert!(f.hub.injector.held_keys().is_empty());
}

#[tokio::test]
async fn late_reliable_entry_cannot_evict_new_holder() {
    let mut f = Fixture::new().await;
    let ops = [3, 14, 20, 1];
    f.trace(&ops).await;
    f.check(2, true, false, &format!("{ops:?}"));
}

#[tokio::test]
async fn revoked_motion_needs_a_new_generation() {
    let mut f = Fixture::new().await;
    let ops = [1, 13, 11];
    f.trace(&ops).await;
    f.check(0, false, false, &format!("{ops:?}"));
    f.step(2).await;
    f.check(1, false, false, "[2]");
}

#[tokio::test]
async fn silent_holder_loses_inputs_and_lease_metadata() {
    let mut f = Fixture::new().await;
    let ops = [1, 7, 9, 27];
    f.trace(&ops).await;
    f.check(0, false, false, &format!("{ops:?}"));
    f.step(11).await;
    f.check(0, false, false, "[11]");
}

#[tokio::test]
async fn busy_entry_cannot_activate_after_holder_leaves() {
    let mut f = Fixture::new().await;
    f.hub.config.device_mode = DeviceMode::Shared;
    let ops = [1, 16, 5, 14, 20];
    f.trace(&ops).await;
    f.check(0, false, false, &format!("{ops:?}"));
    f.step(15).await;
    f.check(2, false, false, "[15]");
}

#[tokio::test]
async fn legacy_input_can_start_control_but_cannot_steal_explicit_focus() {
    let mut f = Fixture::new().await;
    f.step(7).await;
    f.check(1, true, false, "[7]");
    let ops = [14, 7, 9, 11];
    f.trace(&ops).await;
    f.check(2, false, false, &format!("{ops:?}"));
}

#[tokio::test]
async fn input_text_cannot_open_fresh_generation_or_accept_stale_generation() {
    let mut f = Fixture::new().await;
    // Peer A acquires gen 1, then leaves.
    f.step_pair(1, 1).await;
    f.step_pair(1, 5).await;
    f.check(0, false, false, "after leave");
    // Unopened gen 2 InputText MUST NOT hijack the lease or inject text (ControlLease.tla::bad_text).
    let before = f.type_text_calls.load(Ordering::Acquire);
    f.step_pair(1, 17).await;
    f.check(0, false, false, "after unopened gen-2 InputText");
    assert_eq!(f.type_text_calls.load(Ordering::Acquire), before);

    // Peer A opens gen 2 properly -> gen 2 InputText succeeds, stale gen 1 InputText is rejected.
    f.step_pair(1, 2).await;
    f.step_pair(1, 16).await;
    assert_eq!(
        f.type_text_calls.load(Ordering::Acquire),
        before,
        "stale gen-1 InputText during active gen-2 must be rejected"
    );
    f.step_pair(1, 17).await;
    assert_eq!(f.type_text_calls.load(Ordering::Acquire), before + 1);
    assert!(
        f.mock
            .injected_actions()
            .contains(&InjectedAction::TypeText("t".to_owned()))
    );
}

#[tokio::test]
async fn personal_preemption_delivers_control_busy_and_blocks_ping_pong() {
    let mut f = Fixture::new().await;
    f.reset_state(false);
    // Peer A acquires gen 1 and holds a key; Peer B preempts in Personal mode.
    f.step_pair(1, 1).await;
    f.step_pair(1, 7).await;
    f.drain_busy();
    f.step_pair(2, 1).await;
    f.check(2, false, false, "after B preempts A");
    let busy = tokio::time::timeout(Duration::from_secs(2), f.busy_rxs[0].recv())
        .await
        .expect("evicted peer A must receive ControlBusy")
        .unwrap();
    assert_eq!(busy, f.ids[1]);
    // Stale duplicate gen-1 FocusEnter from evicted A must never ping-pong control back.
    f.step_pair(1, 1).await;
    f.check(2, false, false, "after evicted A echoes gen 1");
    // Revoking permission clears B's lease immediately.
    f.step_pair(1, 18).await;
    f.check(0, false, false, "after RevokePermission");
}

#[allow(clippy::too_many_lines)]
async fn replay_extended_lease_table(f: &mut Fixture, table_path: &std::path::Path) -> usize {
    type ExtState = [u32; 11]; // [shared, h1, h2, a1, a2, ev1, ev2, owner, key, btn, perm]
    type ExtEdge = [u32; 19];

    let table = std::fs::read_to_string(table_path).unwrap();
    let mut edges_by_src: HashMap<ExtState, Vec<ExtEdge>> = HashMap::new();
    let mut total = 0usize;
    for line in table.lines() {
        let row: ExtEdge = line
            .split(',')
            .map(|v| v.parse().unwrap())
            .collect::<Vec<u32>>()
            .try_into()
            .unwrap();
        let src: ExtState = row[..11].try_into().unwrap();
        edges_by_src.entry(src).or_default().push(row);
        total += 1;
    }
    assert!(total > 0, "empty ControlLease extended table");

    let init0: ExtState = [0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1];
    let init1: ExtState = [1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1];
    let mut queue: VecDeque<(ExtState, Vec<(u32, u32)>)> =
        VecDeque::from([(init0, Vec::new()), (init1, Vec::new())]);
    let mut seen: HashSet<ExtState> = HashSet::from([init0, init1]);
    let mut checked = 0usize;

    while let Some((state, prefix)) = queue.pop_front() {
        let Some(outgoing) = edges_by_src.get(&state) else {
            continue;
        };
        for &row in outgoing {
            let [
                shared,
                h1,
                h2,
                a1,
                a2,
                _ev1,
                _ev2,
                owner,
                _key,
                _btn,
                perm,
                p,
                op,
                next_owner,
                next_key,
                next_btn,
                next_perm,
                next_ev1,
                next_ev2,
            ] = row;
            let gen_idx = if op == 16 || op == 17 {
                op - 15
            } else {
                1 + ((op - 1) % 2)
            };
            let cur_high_p = if p == 1 { h1 } else { h2 };
            let fresh = perm == 1 && op <= 4 && gen_idx > cur_high_p;
            let leave = (op == 5 || op == 6) && gen_idx >= cur_high_p;
            let available = perm == 1 && (shared == 0 || owner == 0 || owner == p);
            let take = available && fresh;
            let preempt = shared == 0 && take && owner != 0 && owner != p;
            let revoke_perm = op == 18 && perm == 1;
            let drop_lease = matches!(op, 13..=15) || revoke_perm || (leave && owner == p);
            let retire = if drop_lease || (take && owner != p) {
                owner
            } else {
                0
            };
            let text_valid = perm == 1
                && (op == 16 || op == 17)
                && owner == p
                && (if p == 1 { a1 } else { a2 }) == 1
                && gen_idx == cur_high_p;

            let mut next_h = [h1, h2];
            if fresh || leave {
                next_h[(p - 1) as usize] = gen_idx;
            }
            let mut next_a = [a1 == 1, a2 == 1];
            if leave {
                next_a[(p - 1) as usize] = false;
            } else if retire != 0 {
                next_a[(retire - 1) as usize] = false;
            }
            if fresh && available {
                next_a[(p - 1) as usize] = true;
            }
            let dst: ExtState = [
                shared,
                next_h[0],
                next_h[1],
                u32::from(next_a[0]),
                u32::from(next_a[1]),
                next_ev1,
                next_ev2,
                next_owner,
                next_key,
                next_btn,
                next_perm,
            ];

            f.reset_state(shared == 1);
            for &(pp, pop) in &prefix {
                f.step_pair(pp, pop).await;
            }
            f.drain_busy();
            let text_before = f.type_text_calls.load(Ordering::Acquire);
            f.step_pair(p, op).await;

            let ctx = format!("shared={shared}, prefix={prefix:?}, step=({p},{op})");
            f.check(next_owner, next_key == 1, next_btn == 1, &ctx);
            assert_eq!(
                f.hub.config.allow_remote_access == Some(true),
                next_perm == 1,
                "perm mismatch: {ctx}"
            );
            for (idx, id) in f.ids.iter().enumerate() {
                let expected_allows = next_a[idx] || next_h[idx] == 0;
                assert_eq!(
                    f.hub.peers[id].entry_warp.allows_input(),
                    expected_allows,
                    "entry_warp mismatch for peer {}: {ctx}",
                    idx + 1
                );
            }
            let text_delta = f.type_text_calls.load(Ordering::Acquire) - text_before;
            assert_eq!(
                text_delta,
                usize::from(text_valid),
                "InputText FreshGrant/OnlyHolder mismatch: {ctx}"
            );
            if preempt {
                let evicted_idx = (owner - 1) as usize;
                let expected_evicted_flag = if owner == 1 { next_ev1 } else { next_ev2 };
                assert_eq!(
                    expected_evicted_flag, 1,
                    "model evicted bit mismatch: {ctx}"
                );
                let expected_holder = f.ids[(p - 1) as usize].clone();
                let rx = &mut f.busy_rxs[evicted_idx];
                tokio::time::timeout(Duration::from_secs(2), async {
                    while let Some(busy_holder) = rx.recv().await {
                        if busy_holder == expected_holder {
                            return;
                        }
                    }
                    panic!("ControlBusy channel closed before delivery: {ctx}");
                })
                .await
                .unwrap_or_else(|_| panic!("EvictionDelivered timeout: {ctx}"));
            }
            checked += 1;

            if seen.insert(dst) {
                let mut next_prefix = prefix.clone();
                next_prefix.push((p, op));
                queue.push_back((dst, next_prefix));
            }
            tokio::task::yield_now().await;
        }
    }
    assert_eq!(checked, total, "BFS missed extended ControlLease edges");
    checked
}

#[tokio::test]
#[ignore = "run scripts/verify-usp.py to export TLC transitions"]
async fn tlc_control_lease() {
    let base_path = std::path::PathBuf::from(std::env::var_os("USP_LEASE_TABLE").unwrap());
    let table = std::fs::read_to_string(&base_path).unwrap();
    let mut f = Fixture::new().await;
    for line in table.lines() {
        let row: Vec<u32> = line.split(',').map(|v| v.parse().unwrap()).collect();
        let [shared, mut path, owner, key, button, warp, delta, a, b]: [u32; 9] =
            row.try_into().unwrap();
        let mut ops = Vec::new();
        while path > 0 {
            ops.push(path % 32);
            path /= 32;
        }
        ops.reverse();
        f.reset_state(shared == 1);
        let (last, prefix) = ops.split_last().unwrap();
        f.trace(prefix).await;
        f.hub.injector.warp_absolute(100.0, 100.0).unwrap();
        f.step(*last).await;
        f.check(owner, key == 1, button == 1, &format!("{ops:?}"));
        for (id, allowed) in f.ids.iter().zip([a, b]) {
            assert_eq!(
                f.hub.peers[id].entry_warp.allows_input(),
                allowed == 1,
                "{ops:?}"
            );
        }
        let expected = if warp == 1 {
            10.0
        } else if delta == 1 {
            101.0
        } else {
            100.0
        };
        assert!(
            (f.hub.injector.cursor_position().0 - expected).abs() < 0.01,
            "{ops:?}"
        );
        tokio::task::yield_now().await;
    }
    println!(
        "Checked {} TLC cases for ControlLease",
        table.lines().count()
    );

    let ext_path = std::env::var_os("USP_LEASE_EXTENDED_TABLE")
        .map(std::path::PathBuf::from)
        .or_else(|| {
            let sibling = base_path.with_file_name("ControlLease-extended.txt");
            sibling.is_file().then_some(sibling)
        });
    if let Some(ext_path) = ext_path {
        let ext_checked = replay_extended_lease_table(&mut f, &ext_path).await;
        println!("Checked {ext_checked} TLC cases for ControlLease (extended)");
    }
}
