//! `ControlLease.tla` drives the production receive paths, using two loopback
//! connections and the mock OS injector. No background hub loop races the replay.
use super::*;
use unbezel_proto::{ButtonState, MouseButton};

pub(super) struct Fixture {
    pub(super) hub: DeskHubRuntime,
    pub(super) ids: [DeviceId; 2],
    _nodes: Vec<QuicNode>,
    _dir: tempfile::TempDir,
}

impl Fixture {
    pub(super) async fn new() -> Self {
        let local = make_device("host", Platform::MacOs, 1920, 1080, 24.0);
        let mut nodes = vec![bind_test_node(&local)];
        let addr = nodes[0].local_addr().unwrap();
        let (_mock, bundle) = MockPlatform::create();
        let (services, _rx) = split_platform_bundle(bundle).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = HubConfig::new(Edge::Right, dir.path().to_owned());
        cfg.poll_local_clipboard = false;
        let (mut hub, _client, _cmd, _wire, _notify) =
            DeskHubRuntime::build(local, services, cfg).unwrap();
        let ids = [DeviceId::new("A"), DeviceId::new("B")];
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
            tokio::spawn(async move { while let Ok(Some(_)) = remote.recv_control().await {} });
            hub.add_peer(incoming.unwrap().unwrap(), Some(edge), None);
            nodes.push(node);
        }
        Self {
            hub,
            ids,
            _nodes: nodes,
            _dir: dir,
        }
    }

    // Per-peer codes are 13 apart. Two serials straddle the u32 wrap.
    async fn step(&mut self, code: u32) {
        if code == 27 || code == 28 {
            let hub = &mut self.hub;
            if code == 27 {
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
        let id = &self.ids[((code - 1) / 13) as usize];
        let op = (code - 1) % 13 + 1;
        let seq = if op % 2 == 1 { u32::MAX - 1 } else { 0 };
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
                    id,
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
                    id,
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
            _ => unreachable!(),
        };
        hub.handle_incoming_control(id, hub.peers[id].conn_gen, msg)
            .await;
    }

    async fn trace(&mut self, ops: &[u32]) {
        for &op in ops {
            self.step(op).await;
        }
    }

    fn check(&self, owner: u32, key: bool, button: bool, ops: &[u32]) {
        let expected = if owner == 0 {
            None
        } else {
            Some(&self.ids[(owner - 1) as usize])
        };
        let hub = &self.hub;
        assert_eq!(hub.controlling_peer.as_ref(), expected, "{ops:?}");
        assert_eq!(
            hub.controlling_peer_label.is_some(),
            expected.is_some(),
            "{ops:?}"
        );
        assert_eq!(
            hub.controlling_last_input_at.is_some(),
            expected.is_some(),
            "{ops:?}"
        );
        assert_eq!(
            hub.controlling_lease_acquired_ms != 0,
            expected.is_some(),
            "{ops:?}"
        );
        assert_eq!(!hub.injector.held_keys().is_empty(), key, "{ops:?}");
        assert_eq!(!hub.injector.held_buttons().is_empty(), button, "{ops:?}");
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
        f.check(0, false, false, &ops);
    }
}

#[tokio::test]
async fn release_inputs_keeps_handoff_lease() {
    let mut f = Fixture::new().await;
    let ops = [1, 7, 9, 12];
    f.trace(&ops).await;
    f.check(1, false, false, &ops);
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
    f.check(2, true, false, &ops);
}

#[tokio::test]
async fn revoked_motion_needs_a_new_generation() {
    let mut f = Fixture::new().await;
    let ops = [1, 13, 11];
    f.trace(&ops).await;
    f.check(0, false, false, &ops);
    f.step(2).await;
    f.check(1, false, false, &[2]);
}

#[tokio::test]
async fn silent_holder_loses_inputs_and_lease_metadata() {
    let mut f = Fixture::new().await;
    let ops = [1, 7, 9, 27];
    f.trace(&ops).await;
    f.check(0, false, false, &ops);
    f.step(11).await;
    f.check(0, false, false, &[11]);
}

#[tokio::test]
async fn busy_entry_cannot_activate_after_holder_leaves() {
    let mut f = Fixture::new().await;
    f.hub.config.device_mode = DeviceMode::Shared;
    let ops = [1, 16, 5, 14, 20];
    f.trace(&ops).await;
    f.check(0, false, false, &ops);
    f.step(15).await;
    f.check(2, false, false, &[15]);
}

#[tokio::test]
async fn legacy_input_can_start_control_but_cannot_steal_explicit_focus() {
    let mut f = Fixture::new().await;
    f.step(7).await;
    f.check(1, true, false, &[7]);
    let ops = [14, 7, 9, 11];
    f.trace(&ops).await;
    f.check(2, false, false, &ops);
}

#[tokio::test]
#[ignore = "run scripts/verify-usp.py to export TLC transitions"]
async fn tlc_control_lease() {
    let table = std::fs::read_to_string(std::env::var_os("USP_LEASE_TABLE").unwrap()).unwrap();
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
        f.hub.release_control_lease();
        f.hub.config.device_mode = if shared == 1 {
            DeviceMode::Shared
        } else {
            DeviceMode::Personal
        };
        for peer in f.hub.peers.values_mut() {
            peer.entry_warp = EntryWarpTracker::default();
            peer.last_activity = Instant::now();
            assert!(!peer.session.is_closed());
        }
        let (last, prefix) = ops.split_last().unwrap();
        f.trace(prefix).await;
        f.hub.injector.warp_absolute(100.0, 100.0).unwrap();
        f.step(*last).await;
        f.check(owner, key == 1, button == 1, &ops);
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
}
