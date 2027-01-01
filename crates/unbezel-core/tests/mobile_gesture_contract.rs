//! Exhaustive edge-by-edge replay of `formal/usp/MobileGesture.tla` (840 TLC transitions)
//! and unit regression suite for [`MobileGestureMachine`].

use std::collections::{HashMap, HashSet, VecDeque};

use unbezel_core::mobile_gesture::{
    DISAMBIG_WINDOW_MS, GestureAction, GestureInterrupt, GestureMode, GestureState,
    MAX_VIEWPORT_ZOOM, MIN_VIEWPORT_ZOOM, MobileGestureMachine, MonitorSwitchDirection,
    StickyModifiers,
};
use unbezel_proto::{KeyCode, MouseButton};

type GestureTuple = [u8; 8];
type GestureEdge = [u8; 17];

fn snapshot(m: &MobileGestureMachine) -> GestureTuple {
    [
        m.mode().tlc_code(),
        u8::from(m.view_only()),
        m.state().tlc_code(),
        u8::from(m.left_down()),
        u8::from(m.right_down()),
        u8::from(m.has_sticky_modifiers()),
        u8::from(m.drag_open()),
        u8::from(m.is_zoomed()),
    ]
}

fn assert_invariants(m: &MobileGestureMachine, ctx: &str) {
    // DragAlwaysPaired
    let in_drag = matches!(m.state(), GestureState::LeftDrag | GestureState::DragLocked);
    assert_eq!(m.drag_open(), in_drag, "drag_open mismatch: {ctx}");
    if m.drag_open() {
        assert!(m.left_down(), "drag_open must hold left_down: {ctx}");
    }
    if m.state() == GestureState::Idle {
        assert!(
            !m.left_down() && !m.right_down() && !m.drag_open(),
            "Idle must have zero held buttons/drag: {ctx}"
        );
    }

    // ViewOnlyBlocksMutation
    if m.view_only() {
        assert!(
            !m.left_down() && !m.right_down() && !m.has_sticky_modifiers() && !m.drag_open(),
            "view_only must hold zero remote buttons/sticky mods/drag: {ctx}"
        );
        assert!(
            matches!(
                m.state(),
                GestureState::Idle
                    | GestureState::PendingDisambig
                    | GestureState::PointerMove
                    | GestureState::PinchZoom
                    | GestureState::ThreeFingerSwitch
            ),
            "disallowed gesture {:?} in view_only: {ctx}",
            m.state()
        );
    }
}

/// Applies one `MobileGesture.tla` operation (1..=17) and asserts paired remote button/key
/// emission plus `ViewOnlyBlocksMutation` and `ZeroStuckButtonsOnInterrupt`.
#[allow(clippy::too_many_lines)]
fn apply_op(
    m: &mut MobileGestureMachine,
    op: u8,
    wire_left: &mut bool,
    wire_right: &mut bool,
    wire_sticky: &mut bool,
    step_idx: usize,
) {
    let was_view_only = m.view_only();
    let was_left = m.left_down();
    let was_right = m.right_down();
    let was_sticky = m.has_sticky_modifiers();
    let now_ms = (step_idx as u64 + 1) * 100;

    let actions = match op {
        1 => m.start_pointer_move(6.0, -4.0),
        2 => m.start_two_finger_disambig(now_ms),
        3 => m.resolve_two_finger_scroll(0.0, 12.0),
        4 => {
            let next_zoom = if m.is_zoomed() {
                MIN_VIEWPORT_ZOOM
            } else {
                2.0
            };
            m.resolve_pinch_zoom(next_zoom, 0.5, 0.5)
        }
        5 => m.resolve_right_click(),
        6 => m.start_left_drag(),
        7 => m.lock_drag(),
        8 => m.end_drag(),
        9 => m.start_three_finger_switch(Some(MonitorSwitchDirection::Next)),
        10 => m.gesture_lift(),
        11 => m.toggle_sticky_modifier(KeyCode::ControlLeft),
        12 => m.toggle_view_only(),
        13 => m.interrupt(GestureInterrupt::SwitchMode),
        14 => m.interrupt(GestureInterrupt::AppBackground),
        15 => m.interrupt(GestureInterrupt::ControlEvicted),
        16 => m.interrupt(GestureInterrupt::TargetSwitch),
        17 => m.interrupt(GestureInterrupt::KeyboardToggle),
        _ => panic!("unknown MobileGesture op {op}"),
    };

    for action in &actions {
        if was_view_only {
            assert!(
                !action.is_remote_input(),
                "view_only emitted remote input {action:?} on op {op}"
            );
        }
        if op == 12 && !was_view_only {
            assert!(
                !action.is_remote_mutation(),
                "entering view_only emitted remote mutation {action:?}"
            );
        }
        match *action {
            GestureAction::MouseButton {
                button: MouseButton::Left,
                down,
            } => {
                assert_ne!(*wire_left, down, "unpaired Left button {down} on op {op}");
                *wire_left = down;
            }
            GestureAction::MouseButton {
                button: MouseButton::Right,
                down,
            } => {
                assert_ne!(*wire_right, down, "unpaired Right button {down} on op {op}");
                *wire_right = down;
            }
            GestureAction::Key {
                code: KeyCode::ControlLeft,
                down,
            } => {
                assert_ne!(*wire_sticky, down, "unpaired sticky key {down} on op {op}");
                *wire_sticky = down;
            }
            _ => {}
        }
    }

    // ZeroStuckButtonsOnInterrupt: ops 13..=17 and entering view_only must emit paired Ups.
    let is_interrupt = (13..=17).contains(&op);
    let entering_view_only = op == 12 && !was_view_only;
    if is_interrupt || entering_view_only {
        if was_left {
            assert!(
                actions.contains(&GestureAction::MouseButton {
                    button: MouseButton::Left,
                    down: false,
                }),
                "missing Left Up on op {op}"
            );
        }
        if was_right {
            assert!(
                actions.contains(&GestureAction::MouseButton {
                    button: MouseButton::Right,
                    down: false,
                }),
                "missing Right Up on op {op}"
            );
        }
        if was_sticky {
            assert!(
                actions.contains(&GestureAction::Key {
                    code: KeyCode::ControlLeft,
                    down: false,
                }),
                "missing sticky mod Up on op {op}"
            );
        }
        assert!(
            !*wire_left && !*wire_right && !*wire_sticky,
            "wire buttons/mods stuck after op {op}"
        );
    }

    assert_eq!(
        *wire_left,
        m.left_down(),
        "wire/state Left diverged on op {op}"
    );
    assert_eq!(
        *wire_right,
        m.right_down(),
        "wire/state Right diverged on op {op}"
    );
    assert_eq!(
        *wire_sticky,
        m.has_sticky_modifiers(),
        "wire/state sticky diverged on op {op}"
    );
    assert_invariants(m, &format!("after op {op}"));
}

#[test]
fn disambig_80ms_separates_pinch_scroll_and_right_click() {
    // 1. High inter-finger spread ratio -> PinchZoom (clamped to 1.0x..=4.0x)
    let mut m = MobileGestureMachine::new();
    assert!(
        m.begin_two_finger_disambig((100.0, 200.0), (200.0, 200.0), 1000)
            .is_empty()
    );
    assert_eq!(m.state(), GestureState::PendingDisambig);
    let actions = m.update_two_finger_disambig((50.0, 200.0), (250.0, 200.0), 1030);
    assert_eq!(m.state(), GestureState::PinchZoom);
    assert!(m.is_zoomed());
    assert!(matches!(
        actions.as_slice(),
        [GestureAction::ViewportZoom { zoom, .. }] if (*zoom - 2.0).abs() < 0.01
    ));
    let clamped = m.update_pinch_zoom(9.5, 0.5, 0.5);
    assert!(matches!(
        clamped.as_slice(),
        [GestureAction::ViewportZoom { zoom, .. }] if (*zoom - MAX_VIEWPORT_ZOOM).abs() < 0.001
    ));
    assert!(m.gesture_lift().is_empty());
    assert_eq!(m.state(), GestureState::Idle);

    // 2. Stable spread + centroid travel -> TwoFingerScroll
    let mut m = MobileGestureMachine::new();
    m.begin_two_finger_disambig((100.0, 200.0), (200.0, 200.0), 2000);
    let actions = m.update_two_finger_disambig((100.0, 220.0), (200.0, 220.0), 2035);
    assert_eq!(m.state(), GestureState::TwoFingerScroll);
    assert_eq!(actions, vec![GestureAction::Scroll { dx: 0.0, dy: 20.0 }]);

    // 3. Minimal motion within 80ms remains pending until right-click resolution on lift
    let mut m = MobileGestureMachine::new();
    m.begin_two_finger_disambig((100.0, 200.0), (200.0, 200.0), 3000);
    assert!(
        m.update_two_finger_disambig((101.0, 201.0), (201.0, 201.0), 3000 + DISAMBIG_WINDOW_MS)
            .is_empty()
    );
    assert_eq!(m.state(), GestureState::PendingDisambig);
    assert_eq!(
        m.resolve_right_click(),
        vec![GestureAction::MouseButton {
            button: MouseButton::Right,
            down: true,
        }]
    );
    assert_eq!(
        m.gesture_lift(),
        vec![GestureAction::MouseButton {
            button: MouseButton::Right,
            down: false,
        }]
    );
    assert_eq!(m.state(), GestureState::Idle);
}

#[test]
fn interrupts_and_view_only_atomically_release_drag_lock_and_sticky_mods() {
    let mut m = MobileGestureMachine::new();
    assert_eq!(
        m.toggle_sticky_modifier(KeyCode::ControlLeft),
        vec![
            GestureAction::Key {
                code: KeyCode::ControlLeft,
                down: true,
            },
            GestureAction::ModifierSync {
                mask: StickyModifiers::CTRL,
            },
        ]
    );
    assert_eq!(
        m.toggle_sticky_modifier(KeyCode::ShiftRight),
        vec![
            GestureAction::Key {
                code: KeyCode::ShiftLeft,
                down: true,
            },
            GestureAction::ModifierSync {
                mask: StickyModifiers::CTRL | StickyModifiers::SHIFT,
            },
        ]
    );
    assert_eq!(
        m.start_left_drag(),
        vec![GestureAction::MouseButton {
            button: MouseButton::Left,
            down: true,
        }]
    );
    assert!(m.lock_drag().is_empty());
    assert_eq!(m.state(), GestureState::DragLocked);
    // Finger lift must NOT drop a locked drag.
    assert!(m.gesture_lift().is_empty());
    assert!(m.drag_open() && m.left_down());

    // Any external interrupt must atomically release Left + all sticky modifiers.
    let actions = m.interrupt(GestureInterrupt::ControlEvicted);
    assert_eq!(
        actions,
        vec![
            GestureAction::MouseButton {
                button: MouseButton::Left,
                down: false,
            },
            GestureAction::Key {
                code: KeyCode::ControlLeft,
                down: false,
            },
            GestureAction::Key {
                code: KeyCode::ShiftLeft,
                down: false,
            },
            GestureAction::ModifierSync { mask: 0 },
            GestureAction::InterruptCleared {
                interrupt: GestureInterrupt::ControlEvicted,
            },
        ]
    );
    assert_eq!(m.state(), GestureState::Idle);
    assert!(!m.left_down() && !m.drag_open() && !m.has_sticky_modifiers());
    assert!(m.held_buttons().is_empty());

    // ViewOnly allows local PinchZoom & ViewportPan while blocking every remote mutation.
    assert_eq!(
        m.set_view_only(true),
        vec![GestureAction::ViewOnlyChanged { view_only: true }]
    );
    assert!(m.start_left_drag().is_empty());
    assert!(m.toggle_sticky_modifier(KeyCode::MetaLeft).is_empty());
    assert!(m.tap_click(MouseButton::Left).is_empty());
    assert_eq!(
        m.start_pointer_move(10.0, -5.0),
        vec![GestureAction::ViewportPan { dx: 10.0, dy: -5.0 }]
    );
    m.start_two_finger_disambig(100);
    assert!(m.resolve_two_finger_scroll(0.0, 10.0).is_empty());
    assert!(m.resolve_right_click().is_empty());
    let zoom_actions = m.resolve_pinch_zoom(2.5, 0.5, 0.5);
    assert!(zoom_actions.iter().all(|a| !a.is_remote_input()));
    assert_eq!(m.state(), GestureState::PinchZoom);
    assert!(m.is_zoomed());
}

#[test]
fn direct_touch_and_three_finger_gestures_work_deterministically() {
    let mut m = MobileGestureMachine::new();
    let switched = m.set_mode(GestureMode::DirectTouch);
    assert_eq!(m.mode(), GestureMode::DirectTouch);
    assert!(switched.contains(&GestureAction::ModeChanged {
        mode: GestureMode::DirectTouch,
    }));
    assert_eq!(
        m.update_direct_touch(320.0, 240.0),
        vec![GestureAction::PointerMoveAbsolute {
            x_px: 320.0,
            y_px: 240.0,
        }]
    );
    assert!(m.direct_touch_long_press_right_click(200).is_empty());
    assert_eq!(
        m.direct_touch_long_press_right_click(450),
        vec![GestureAction::MouseButton {
            button: MouseButton::Right,
            down: true,
        }]
    );
    assert_eq!(
        m.gesture_lift(),
        vec![GestureAction::MouseButton {
            button: MouseButton::Right,
            down: false,
        }]
    );
    assert_eq!(
        m.three_finger_swipe_monitor(-60.0),
        vec![GestureAction::SwitchMonitor {
            direction: MonitorSwitchDirection::Previous,
        }]
    );
    assert_eq!(
        m.three_finger_tap_toggle_keyboard(),
        vec![GestureAction::ToggleSoftKeyboard]
    );
}

#[test]
#[ignore = "run scripts/verify-usp.py to export TLC transitions"]
fn tlc_mobile_gesture() {
    let table_path = std::env::var_os("USP_PIPELINE_TABLE")
        .or_else(|| std::env::var_os("USP_GESTURE_TABLE"))
        .expect("USP_PIPELINE_TABLE or USP_GESTURE_TABLE must be set");
    let table = std::fs::read_to_string(table_path).unwrap();
    let mut edges_by_src: HashMap<GestureTuple, Vec<GestureEdge>> = HashMap::new();
    let mut total_edges = 0usize;

    for line in table.lines() {
        let row: GestureEdge = line
            .split(',')
            .map(|v| v.parse().unwrap())
            .collect::<Vec<u8>>()
            .try_into()
            .unwrap();
        let src: GestureTuple = row[..8].try_into().unwrap();
        edges_by_src.entry(src).or_default().push(row);
        total_edges += 1;
    }
    assert!(total_edges > 0, "empty MobileGesture TLC table");

    // BFS shortest witness paths from Init to every reachable state, replaying every outgoing edge.
    let init: GestureTuple = [0, 0, 0, 0, 0, 0, 0, 0];
    let mut queue: VecDeque<(GestureTuple, Vec<u8>)> = VecDeque::from([(init, Vec::new())]);
    let mut seen: HashSet<GestureTuple> = HashSet::from([init]);
    let mut checked = 0usize;

    while let Some((state, prefix)) = queue.pop_front() {
        let Some(outgoing) = edges_by_src.get(&state) else {
            continue;
        };
        for &edge in outgoing {
            let op = edge[8];
            let expected_dst: GestureTuple = edge[9..17].try_into().unwrap();

            let mut machine = MobileGestureMachine::new();
            let (mut wire_left, mut wire_right, mut wire_sticky) = (false, false, false);
            for (idx, &p_op) in prefix.iter().enumerate() {
                apply_op(
                    &mut machine,
                    p_op,
                    &mut wire_left,
                    &mut wire_right,
                    &mut wire_sticky,
                    idx,
                );
            }
            assert_eq!(
                snapshot(&machine),
                state,
                "prefix failed to reach source state {state:?}: prefix={prefix:?}"
            );

            apply_op(
                &mut machine,
                op,
                &mut wire_left,
                &mut wire_right,
                &mut wire_sticky,
                prefix.len(),
            );
            assert_eq!(
                snapshot(&machine),
                expected_dst,
                "edge mismatch: src={state:?}, op={op}, prefix={prefix:?}"
            );
            checked += 1;

            if seen.insert(expected_dst) {
                let mut next_prefix = prefix.clone();
                next_prefix.push(op);
                queue.push_back((expected_dst, next_prefix));
            }
        }
    }

    assert_eq!(
        checked, total_edges,
        "BFS missed unreachable/unvisited MobileGesture edges"
    );
    println!("Checked {checked} TLC cases for MobileGesture");
}
