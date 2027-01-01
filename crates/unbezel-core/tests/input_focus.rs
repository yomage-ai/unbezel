//! Replay the shortest prefix to every `InputFocus` state and every outgoing edge
//! across both base (`fixed`, 310 edges) and mobile/Personal-Space (`extended`, 366 edges) tables.
use std::collections::{HashMap, HashSet, VecDeque};

use unbezel_core::{
    Alignment, DeskEngine, EngineConfig, EngineEffect, EngineInput, PlacedDevice, SpaceLayout,
};
use unbezel_proto::{
    ButtonState, ControlMessage, DatagramFrame, DeviceCapabilities, DeviceId, DeviceInfo,
    DeviceRole, DisplaySpec, Edge, KeyCode, KeyState, MouseButton, Platform,
};

fn engine() -> DeskEngine {
    let device = |id: &str| {
        DeviceInfo::new(
            DeviceId::new(id),
            id,
            Platform::Windows,
            DeviceRole::Control,
            DisplaySpec::from_diagonal_inches(1920, 1080, 24.0, 1.0),
            DeviceCapabilities::desktop_full(),
        )
    };
    let mut layout = SpaceLayout::new();
    layout
        .add_device(PlacedDevice::new(device("local"), 0.0, 0.0))
        .unwrap();
    let mut engine =
        DeskEngine::new(DeviceId::new("local"), layout, EngineConfig::default()).unwrap();
    engine
        .place_or_move_peer_relative(device("peer"), Edge::Right, Alignment::Center, 0)
        .unwrap();
    engine.handle(EngineInput::PeerConnected {
        device: DeviceId::new("peer"),
        now_ms: 0,
    });
    engine
}

#[allow(clippy::too_many_lines)]
fn inputs_for_op(op: u32, now_ms: u64, engine: &DeskEngine) -> Vec<EngineInput> {
    let target = DeviceId::new("peer");
    match op {
        1 => vec![EngineInput::FocusDevice { target, now_ms }],
        2 | 3 => vec![EngineInput::SetRemoteWindowControl {
            target: Some(target),
            keyboard_capture: op == 2,
            now_ms,
        }],
        4 | 5 => vec![EngineInput::SetRemoteWindowRelativeLock {
            target: Some(target),
            locked: op == 4,
            now_ms,
        }],
        6 => vec![EngineInput::PromotePhysicalToSlide {
            edge: Some(Edge::Right),
            now_ms,
        }],
        7 | 17 => vec![EngineInput::DemoteTargetToPhysical {
            target,
            entry_x_px: None,
            entry_y_px: None,
            now_ms,
        }],
        8 => vec![EngineInput::SyncSlideViewportTarget {
            target,
            monitor_index: 0,
            edge: Some(Edge::Right),
            now_ms,
        }],
        9 | 10 => vec![EngineInput::LocalKey {
            code: KeyCode::KeyA,
            state: if op == 9 {
                KeyState::Down
            } else {
                KeyState::Up
            },
            now_ms,
        }],
        11 | 12 => {
            let button = MouseButton::Left;
            let state = if op == 11 {
                ButtonState::Down
            } else {
                ButtonState::Up
            };
            if engine.focus().is_remote() || engine.remote_window_relative_lock() {
                vec![EngineInput::LocalMouseButton { button, state }]
            } else {
                vec![EngineInput::RemoteWindowMouseButton {
                    target,
                    x_px: 100.0,
                    y_px: 200.0,
                    button,
                    state,
                }]
            }
        }
        13 => vec![EngineInput::FocusDevice {
            target: DeviceId::new("local"),
            now_ms,
        }],
        14 => vec![EngineInput::EmergencyEscape { now_ms }],
        15 => vec![EngineInput::PeerDisconnected {
            device: target,
            now_ms,
        }],
        16 => vec![EngineInput::Tick { now_ms: 100_000 }],
        // Extended op 18: AppDidEnterBackground while controlling RemoteWindow/Slide.
        18 => {
            let mut seq = Vec::new();
            if engine.active_slide().is_some() {
                seq.push(EngineInput::ExitSlideMonitor {
                    monitor_index: 0,
                    now_ms,
                });
            }
            seq.push(EngineInput::SetRemoteWindowControl {
                target: None,
                keyboard_capture: false,
                now_ms,
            });
            seq
        }
        // Extended op 19: Host ControlBusy eviction (mirrors hub::revoke_local_control_of_peer).
        19 => {
            let mut seq = Vec::new();
            if engine.active_slide().is_some() {
                seq.push(EngineInput::ExitSlideMonitor {
                    monitor_index: 0,
                    now_ms,
                });
            }
            if engine.remote_window_target().is_some() {
                seq.push(EngineInput::SetRemoteWindowControl {
                    target: None,
                    keyboard_capture: false,
                    now_ms,
                });
            }
            if engine.focus().is_remote() {
                seq.push(EngineInput::FocusDevice {
                    target: DeviceId::new("local"),
                    now_ms,
                });
            }
            seq
        }
        // Extended op 20: UU-style RelativePointerDelta motion.
        20 => vec![EngineInput::RemotePointerDelta {
            dx_px: 8.0,
            dy_px: -4.0,
            now_ms,
        }],
        _ => panic!("unknown focus operation {op}"),
    }
}

#[allow(clippy::too_many_lines)]
fn check_state(ops: &[u32], [focus, kb, lock, key, button]: [u32; 5], expected_fast: Option<u32>) {
    let mut e = engine();
    let mut wire_focus = false;
    let (mut wire_key, mut wire_button, mut captured, mut passthrough) =
        (false, false, false, false);
    for (i, &op) in ops.iter().enumerate() {
        if op == 17 {
            e.set_peer_physical_capable(&DeviceId::new("peer"), false);
        }
        let mut saw_pointer_delta = false;
        let was_delta_allowed = e.focus().is_remote() || e.remote_window_relative_lock();
        let batch = inputs_for_op(op, i as u64 + 1, &e);
        for input in batch {
            for effect in e.handle(input) {
                match effect {
                    EngineEffect::SendControl { target, message } => {
                        assert_eq!(target, DeviceId::new("peer"));
                        match message {
                            ControlMessage::Key {
                                code: KeyCode::KeyA,
                                state,
                            } => wire_key = state == KeyState::Down,
                            ControlMessage::MouseButton {
                                button: MouseButton::Left,
                                state,
                            } => wire_button = state == ButtonState::Down,
                            ControlMessage::FocusEnter { .. } => wire_focus = true,
                            ControlMessage::FocusLeave { .. } => {
                                assert!(wire_focus, "duplicate leave {ops:?}");
                                wire_focus = false;
                                assert!(op >= 13, "lease dropped during handoff {ops:?}");
                                assert!(!wire_key && !wire_button, "leave before up {ops:?}");
                            }
                            ControlMessage::ReleaseAllInputs => {
                                assert!(!wire_key && !wire_button, "missing explicit up {ops:?}");
                            }
                            _ => {}
                        }
                    }
                    EngineEffect::SendDatagram {
                        target,
                        frame: DatagramFrame::PointerDelta { .. },
                    } => {
                        assert_eq!(target, DeviceId::new("peer"));
                        saw_pointer_delta = true;
                    }
                    EngineEffect::CaptureLocalInput { lock_cursor } => captured = lock_cursor,
                    EngineEffect::ReleaseLocalInput { .. } => captured = false,
                    EngineEffect::SetKeyboardPassthrough { enabled } => passthrough = enabled,
                    _ => {}
                }
            }
        }
        if op == 20 {
            assert_eq!(
                saw_pointer_delta, was_delta_allowed,
                "NoStaleDelta violated on op 20: {ops:?}"
            );
        }
    }
    assert_eq!(wire_focus, focus != 0, "{ops:?}");
    assert_eq!(e.focus().is_remote(), focus == 1, "{ops:?}");
    assert_eq!(e.active_slide().is_some(), focus == 3, "{ops:?}");
    assert_eq!(e.remote_window_target().is_some(), focus >= 2, "{ops:?}");
    assert_eq!(e.remote_window_keyboard_capture(), kb == 1, "{ops:?}");
    assert_eq!(e.remote_window_relative_lock(), lock == 1, "{ops:?}");
    if let Some(fast) = expected_fast {
        assert_eq!(e.remote_window_target().is_some(), fast == 1, "{ops:?}");
    }
    assert_eq!(
        (captured, passthrough),
        (focus == 1 || lock == 1, kb == 1),
        "{ops:?}"
    );
    assert_eq!((wire_key, wire_button), (key == 1, button == 1), "{ops:?}");
    assert_eq!(
        !e.remote_held_keys().is_empty(),
        key == 1 && focus == 1,
        "{ops:?}"
    );
    assert_eq!(
        !e.remote_held_buttons().is_empty(),
        button == 1 && focus == 1,
        "{ops:?}"
    );
    assert_eq!(
        !e.remote_window_held_keys().is_empty(),
        key == 1 && focus >= 2,
        "{ops:?}"
    );
    assert_eq!(
        !e.remote_window_held_buttons().is_empty(),
        button == 1 && focus >= 2,
        "{ops:?}"
    );

    // NoStaleDelta negative guard: whenever neither physical focus nor relative lock is active,
    // RelativePointerDelta MUST emit zero DatagramFrame::PointerDelta effects.
    if focus != 1 && lock == 0 {
        let stale = e.handle(EngineInput::RemotePointerDelta {
            dx_px: 12.0,
            dy_px: 6.0,
            now_ms: ops.len() as u64 + 100,
        });
        assert!(
            stale.iter().all(|eff| !matches!(
                eff,
                EngineEffect::SendDatagram {
                    frame: DatagramFrame::PointerDelta { .. },
                    ..
                }
            )),
            "stale relative delta emitted when focus={focus}, lock={lock}: {ops:?} -> {stale:?}"
        );
    }
}

fn check(ops: &[u32], expected: [u32; 5]) {
    check_state(ops, expected, None);
}

#[test]
fn explicit_local_focus_releases_standalone_viewer() {
    check(&[2, 9, 11, 13], [0; 5]);
}

#[test]
fn disabling_keyboard_also_releases_relative_drag() {
    check(&[4, 11, 3], [2, 0, 0, 0, 0]);
}

#[test]
fn failed_demotion_reclaims_capture_and_focus() {
    check(&[4, 8, 9, 11, 17], [0; 5]);
}

#[test]
fn mobile_background_and_control_busy_eviction_leave_zero_stuck_inputs() {
    check_state(&[4, 9, 11, 18], [0; 5], Some(0));
    check_state(&[4, 8, 9, 11, 18], [0; 5], Some(0));
    check_state(&[1, 9, 11, 19], [0; 5], Some(0));
    check_state(&[4, 8, 9, 11, 19], [0; 5], Some(0));
}

#[test]
fn relative_pointer_delta_requires_physical_focus_or_relative_lock() {
    check_state(&[1, 20], [1, 0, 0, 0, 0], Some(0));
    check_state(&[4, 20], [2, 1, 1, 0, 0], Some(1));
    check_state(&[2], [2, 1, 0, 0, 0], Some(1));
}

fn replay_extended_table(table_path: &std::path::Path) -> usize {
    type ExtState = [u32; 6];
    type ExtEdge = [u32; 13];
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
        let src: ExtState = row[..6].try_into().unwrap();
        edges_by_src.entry(src).or_default().push(row);
        total += 1;
    }
    assert!(total > 0, "empty InputFocus extended table");

    let init: ExtState = [0; 6];
    let mut queue: VecDeque<(ExtState, Vec<u32>)> = VecDeque::from([(init, Vec::new())]);
    let mut seen: HashSet<ExtState> = HashSet::from([init]);
    let mut checked = 0usize;

    while let Some((state, prefix)) = queue.pop_front() {
        let Some(outgoing) = edges_by_src.get(&state) else {
            continue;
        };
        for &edge in outgoing {
            let op = edge[6];
            let dst: ExtState = edge[7..13].try_into().unwrap();
            let mut ops = prefix.clone();
            ops.push(op);
            check_state(&ops, dst[..5].try_into().unwrap(), Some(dst[5]));
            checked += 1;
            if seen.insert(dst) {
                queue.push_back((dst, ops));
            }
        }
    }
    assert_eq!(checked, total, "BFS missed extended InputFocus edges");
    checked
}

#[test]
#[ignore = "run scripts/verify-usp.py to export TLC transitions"]
fn tlc_input_focus() {
    let base_path = std::path::PathBuf::from(std::env::var_os("USP_FOCUS_TABLE").unwrap());
    let table = std::fs::read_to_string(&base_path).unwrap();
    for line in table.lines() {
        let row: Vec<u32> = line.split(',').map(|v| v.parse().unwrap()).collect();
        let mut path = row[0];
        let mut ops = Vec::new();
        while path > 0 {
            ops.push(path % 18);
            path /= 18;
        }
        ops.reverse();
        check(&ops, row[1..].try_into().unwrap());
    }
    println!("Checked {} TLC cases for InputFocus", table.lines().count());

    let ext_path = std::env::var_os("USP_FOCUS_EXTENDED_TABLE")
        .map(std::path::PathBuf::from)
        .or_else(|| {
            let sibling = base_path.with_file_name("InputFocus-extended.txt");
            sibling.is_file().then_some(sibling)
        });
    if let Some(ext_path) = ext_path {
        let ext_checked = replay_extended_table(&ext_path);
        println!("Checked {ext_checked} TLC cases for InputFocus (extended)");
    }
}
