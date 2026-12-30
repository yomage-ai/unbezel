//! Replay the shortest prefix to every `InputFocus` state and every outgoing edge.
use unbezel_core::{
    Alignment, DeskEngine, EngineConfig, EngineEffect, EngineInput, PlacedDevice, SpaceLayout,
};
use unbezel_proto::{
    ButtonState, ControlMessage, DeviceCapabilities, DeviceId, DeviceInfo, DeviceRole, DisplaySpec,
    Edge, KeyCode, KeyState, MouseButton, Platform,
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

fn event(op: u32, now_ms: u64, engine: &DeskEngine) -> EngineInput {
    let target = DeviceId::new("peer");
    match op {
        1 => EngineInput::FocusDevice { target, now_ms },
        2 | 3 => EngineInput::SetRemoteWindowControl {
            target: Some(target),
            keyboard_capture: op == 2,
            now_ms,
        },
        4 | 5 => EngineInput::SetRemoteWindowRelativeLock {
            target: Some(target),
            locked: op == 4,
            now_ms,
        },
        6 => EngineInput::PromotePhysicalToSlide {
            edge: Some(Edge::Right),
            now_ms,
        },
        7 | 17 => EngineInput::DemoteTargetToPhysical {
            target,
            entry_x_px: None,
            entry_y_px: None,
            now_ms,
        },
        8 => EngineInput::SyncSlideViewportTarget {
            target,
            monitor_index: 0,
            edge: Some(Edge::Right),
            now_ms,
        },
        9 | 10 => EngineInput::LocalKey {
            code: KeyCode::KeyA,
            state: if op == 9 {
                KeyState::Down
            } else {
                KeyState::Up
            },
            now_ms,
        },
        11 | 12 => {
            let button = MouseButton::Left;
            let state = if op == 11 {
                ButtonState::Down
            } else {
                ButtonState::Up
            };
            if engine.focus().is_remote() || engine.remote_window_relative_lock() {
                EngineInput::LocalMouseButton { button, state }
            } else {
                EngineInput::RemoteWindowMouseButton {
                    target,
                    x_px: 100.0,
                    y_px: 200.0,
                    button,
                    state,
                }
            }
        }
        13 => EngineInput::FocusDevice {
            target: DeviceId::new("local"),
            now_ms,
        },
        14 => EngineInput::EmergencyEscape { now_ms },
        15 => EngineInput::PeerDisconnected {
            device: target,
            now_ms,
        },
        16 => EngineInput::Tick { now_ms: 100_000 },
        _ => panic!("unknown focus operation {op}"),
    }
}

fn check(ops: &[u32], [focus, kb, lock, key, button]: [u32; 5]) {
    let mut e = engine();
    let mut wire_focus = false;
    let (mut wire_key, mut wire_button, mut captured, mut passthrough) =
        (false, false, false, false);
    for (i, &op) in ops.iter().enumerate() {
        if op == 17 {
            e.set_peer_physical_capable(&DeviceId::new("peer"), false);
        }
        let input = event(op, i as u64 + 1, &e);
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
                EngineEffect::CaptureLocalInput { lock_cursor } => captured = lock_cursor,
                EngineEffect::ReleaseLocalInput { .. } => captured = false,
                EngineEffect::SetKeyboardPassthrough { enabled } => passthrough = enabled,
                _ => {}
            }
        }
    }
    assert_eq!(wire_focus, focus != 0, "{ops:?}");
    assert_eq!(e.focus().is_remote(), focus == 1, "{ops:?}");
    assert_eq!(e.active_slide().is_some(), focus == 3, "{ops:?}");
    assert_eq!(e.remote_window_target().is_some(), focus >= 2, "{ops:?}");
    assert_eq!(e.remote_window_keyboard_capture(), kb == 1, "{ops:?}");
    assert_eq!(e.remote_window_relative_lock(), lock == 1, "{ops:?}");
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
#[ignore = "run scripts/verify-usp.py to export TLC transitions"]
fn tlc_input_focus() {
    let table = std::fs::read_to_string(std::env::var_os("USP_FOCUS_TABLE").unwrap()).unwrap();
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
}
