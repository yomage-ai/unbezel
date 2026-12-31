use unbezel_core::{
    Alignment, CrossingMode, DeskEngine, EngineConfig, EngineEffect, EngineInput, PlacedDevice,
    SpaceLayout,
};
use unbezel_proto::{
    ButtonState, ChannelClass, ControlMessage, DatagramFrame, DeviceCapabilities, DeviceId,
    DeviceInfo, DeviceRole, DisplaySpec, Edge, FileEntry, FocusReason, KeyCode, KeyState,
    MouseButton, Platform, StreamKind, StreamRoute,
};

fn build_win_mac_engine() -> DeskEngine {
    let win = DeviceInfo::new(
        DeviceId::new("win"),
        "Windows 27 4K",
        Platform::Windows,
        DeviceRole::Control,
        DisplaySpec::from_diagonal_inches(3840, 2160, 27.0, 1.5),
        DeviceCapabilities::desktop_full(),
    );
    let mac = DeviceInfo::new(
        DeviceId::new("mac"),
        "MacBook Pro 14",
        Platform::MacOs,
        DeviceRole::Control,
        DisplaySpec::from_diagonal_inches(3024, 1964, 14.2, 2.0),
        DeviceCapabilities::desktop_full(),
    );
    let phone = DeviceInfo::new(
        DeviceId::new("phone"),
        "Android Pocket",
        Platform::Android,
        DeviceRole::Pocket,
        DisplaySpec::from_diagonal_inches(1080, 2400, 6.4, 3.0),
        DeviceCapabilities::mobile_pocket(),
    );

    let mut layout = SpaceLayout::new();
    layout.add_device(PlacedDevice::new(win, 0.0, 0.0)).unwrap();
    layout
        .place_relative(mac, &DeviceId::new("win"), Edge::Right, Alignment::End)
        .unwrap();
    layout
        .place_relative(phone, &DeviceId::new("win"), Edge::Bottom, Alignment::Center)
        .unwrap();

    let mut engine = DeskEngine::new(DeviceId::new("win"), layout, EngineConfig::default()).unwrap();
    engine.handle(EngineInput::PeerConnected {
        device: DeviceId::new("mac"),
        now_ms: 0,
    });
    engine.handle(EngineInput::PeerConnected {
        device: DeviceId::new("phone"),
        now_ms: 0,
    });
    engine
}

/// Replay 100 Windows clamped-edge sequences on the mixed-DPI layout.
/// No cursor injection. Test both silence and zero-delta packets after the hit.
#[test]
fn windows_edge_replay_enters_mac_once_per_push() {
    for i in 0..100_u32 {
        let mut engine = build_win_mac_engine();
        let win = DeviceId::new("win");
        let mac = DeviceId::new("mac");
        let edge = |dx_px, now_ms| EngineInput::LocalPointerMove {
            x_px: 3839.0,
            y_px: 1200.0 + 9.0 * i as f32,
            dx_px,
            dy_px: 0.0,
            now_ms,
        };
        let mut effects = engine.handle(edge((i % 7 + 1) as f32, 100));
        if i.is_multiple_of(2) {
            effects.extend(engine.handle(edge(0.0, 107 + u64::from(i))));
        }
        effects.extend(engine.handle(EngineInput::Tick { now_ms: 219 }));
        assert_eq!(engine.focus().active_device, win, "premature crossing {i}");
        effects.extend(engine.handle(EngineInput::Tick { now_ms: 220 }));
        effects.extend(engine.handle(EngineInput::Tick { now_ms: 260 }));
        assert_eq!(engine.focus().active_device, mac, "missed crossing {i}");
        let entries = effects
            .iter()
            .filter(|effect| {
                matches!(
                    effect, EngineEffect::SendControl {
                        target, message: ControlMessage::FocusEnter { .. }
                    } if target == &mac
                )
            })
            .count();
        assert_eq!(entries, 1, "focus enter count {i}");
    }
}

#[test]
fn m0_edge_resistance_and_roundtrip_crossing_win_to_mac_and_back() {
    let mut engine = build_win_mac_engine();

    // 1. Brief brush against Win right edge at y=1800 (physically overlaps MacBook): holds, does not cross.
    let effects = engine.handle(EngineInput::LocalPointerMove {
        x_px: 3839.0,
        y_px: 1800.0,
        dx_px: 8.0,
        dy_px: 0.0,
        now_ms: 100,
    });
    assert!(effects.is_empty());
    assert_eq!(engine.focus().active_device, DeviceId::new("win"));

    // 2. Sustained push reaching 120ms dwell crosses into Mac.
    let effects = engine.handle(EngineInput::LocalPointerMove {
        x_px: 3839.0,
        y_px: 1800.0,
        dx_px: 6.0,
        dy_px: 0.0,
        now_ms: 225,
    });
    assert_eq!(engine.focus().active_device, DeviceId::new("mac"));
    assert_eq!(engine.focus().reason, FocusReason::EdgeCross(Edge::Right));
    assert!(effects.contains(&EngineEffect::CaptureLocalInput { lock_cursor: true }));
    assert!(effects.iter().any(|e| matches!(
        e,
        EngineEffect::SendControl {
            target,
            message: ControlMessage::FocusEnter { .. }
        } if target == &DeviceId::new("mac")
    )));

    // 3. Moving right on Mac emits unreliable pointer datagram.
    let effects = engine.handle(EngineInput::RemotePointerDelta {
        dx_px: 40.0,
        dy_px: -10.0,
        now_ms: 240,
    });
    assert!(effects.iter().any(|e| matches!(
        e,
        EngineEffect::SendDatagram {
            target,
            frame: DatagramFrame::PointerDelta { dx, dy, .. }
        } if target == &DeviceId::new("mac") && (*dx - 40.0).abs() < 0.01 && (*dy + 10.0).abs() < 0.01
    )));

    // 4. Reverse push right after crossing (280ms < 550ms reverse cooldown) stays on Mac
    //    so post-crossing disorientation does not bounce back immediately.
    let _ = engine.handle(EngineInput::RemotePointerDelta {
        dx_px: -260.0,
        dy_px: 0.0,
        now_ms: 500,
    });
    assert_eq!(engine.focus().active_device, DeviceId::new("mac"));

    // 5. Pushing back left after reverse reentry cooldown (>550ms) returns smoothly to Win.
    //    Deliberate push >18mm (~18 * 10 = 180px on 14" Retina).
    let effects = engine.handle(EngineInput::RemotePointerDelta {
        dx_px: -260.0,
        dy_px: 0.0,
        now_ms: 820,
    });
    assert_eq!(engine.focus().active_device, DeviceId::new("win"));
    assert_eq!(engine.focus().reason, FocusReason::EdgeCross(Edge::Left));
    assert!(effects.iter().any(|e| matches!(
        e,
        EngineEffect::ReleaseLocalInput { warp_x_px, .. } if *warp_x_px > 3800.0
    )));
}

#[test]
fn m0_fullscreen_edge_lock_and_alt_bypass() {
    let mut engine = build_win_mac_engine();
    engine.handle(EngineInput::SetFullscreen {
        device: DeviceId::new("win"),
        fullscreen: true,
    });

    // Even a huge push is blocked while fullscreen is active.
    let effects = engine.handle(EngineInput::LocalPointerMove {
        x_px: 3839.0,
        y_px: 1800.0,
        dx_px: 500.0,
        dy_px: 0.0,
        now_ms: 100,
    });
    assert!(effects.is_empty());
    assert_eq!(engine.focus().active_device, DeviceId::new("win"));

    // Holding AltLeft bypasses fullscreen edge lock immediately.
    engine.handle(EngineInput::LocalKey {
        code: KeyCode::AltLeft,
        state: KeyState::Down,
        now_ms: 110,
    });
    engine.handle(EngineInput::LocalPointerMove {
        x_px: 3839.0,
        y_px: 1800.0,
        dx_px: 10.0,
        dy_px: 0.0,
        now_ms: 115,
    });
    assert_eq!(engine.focus().active_device, DeviceId::new("mac"));
}

#[test]
fn m0_smart_keymap_and_disconnect_releases_all_held_keys() {
    let mut engine = build_win_mac_engine();
    engine.handle(EngineInput::SetForegroundApp {
        device: DeviceId::new("mac"),
        app_name: Some("Finder".to_owned()),
    });
    engine.handle(EngineInput::FocusDevice {
        target: DeviceId::new("mac"),
        now_ms: 100,
    });
    assert_eq!(engine.focus().active_device, DeviceId::new("mac"));

    // Press Win Ctrl+C in Mac Finder -> translates to Cmd (MetaLeft) + C.
    let down_ctrl = engine.handle(EngineInput::LocalKey {
        code: KeyCode::ControlLeft,
        state: KeyState::Down,
        now_ms: 110,
    });
    assert!(down_ctrl.contains(&EngineEffect::SendControl {
        target: DeviceId::new("mac"),
        message: ControlMessage::Key {
            code: KeyCode::MetaLeft,
            state: KeyState::Down,
        },
    }));

    // Also press KeyA and hold left mouse button while heartbeat dies!
    engine.handle(EngineInput::LocalKey {
        code: KeyCode::KeyA,
        state: KeyState::Down,
        now_ms: 120,
    });
    engine.handle(EngineInput::LocalMouseButton {
        button: MouseButton::Left,
        state: ButtonState::Down,
    });
    assert_eq!(engine.remote_held_keys().len(), 2);
    assert_eq!(engine.remote_held_buttons().len(), 1);

    // Heartbeat timeout at t=350ms (> 300ms since last heartbeat at t=0).
    let timeout_effects = engine.handle(EngineInput::Tick { now_ms: 350 });

    assert_eq!(engine.focus().active_device, DeviceId::new("win"));
    assert_eq!(engine.focus().reason, FocusReason::HeartbeatTimeout);
    assert!(engine.remote_held_keys().is_empty());
    assert!(engine.remote_held_buttons().is_empty());

    // Must explicitly emit synthetic KeyUp for MetaLeft & KeyA, MouseButton Up, ReleaseAllInputs, ReleaseLocalInput.
    assert!(timeout_effects.contains(&EngineEffect::SendControl {
        target: DeviceId::new("mac"),
        message: ControlMessage::Key {
            code: KeyCode::MetaLeft,
            state: KeyState::Up,
        },
    }));
    assert!(timeout_effects.contains(&EngineEffect::SendControl {
        target: DeviceId::new("mac"),
        message: ControlMessage::Key {
            code: KeyCode::KeyA,
            state: KeyState::Up,
        },
    }));
    assert!(timeout_effects.contains(&EngineEffect::SendControl {
        target: DeviceId::new("mac"),
        message: ControlMessage::MouseButton {
            button: MouseButton::Left,
            state: ButtonState::Up,
        },
    }));
    assert!(timeout_effects.contains(&EngineEffect::SendControl {
        target: DeviceId::new("mac"),
        message: ControlMessage::ReleaseAllInputs,
    }));
    assert!(timeout_effects
        .iter()
        .any(|e| matches!(e, EngineEffect::ReleaseLocalInput { .. })));
}

#[test]
fn m0_emergency_escape_double_tap_and_combo() {
    let mut engine = build_win_mac_engine();
    engine.handle(EngineInput::FocusDevice {
        target: DeviceId::new("mac"),
        now_ms: 50,
    });

    // Hold Shift on Mac, then double-tap Escape within 350ms.
    engine.handle(EngineInput::LocalKey {
        code: KeyCode::ShiftLeft,
        state: KeyState::Down,
        now_ms: 60,
    });
    engine.handle(EngineInput::LocalKey {
        code: KeyCode::Escape,
        state: KeyState::Down,
        now_ms: 70,
    });
    engine.handle(EngineInput::LocalKey {
        code: KeyCode::Escape,
        state: KeyState::Up,
        now_ms: 90,
    });
    let esc_effects = engine.handle(EngineInput::LocalKey {
        code: KeyCode::Escape,
        state: KeyState::Down,
        now_ms: 200,
    });

    assert_eq!(engine.focus().active_device, DeviceId::new("win"));
    assert_eq!(engine.focus().reason, FocusReason::EmergencyEscape);
    assert!(engine.remote_held_keys().is_empty());
    assert!(esc_effects.contains(&EngineEffect::SendControl {
        target: DeviceId::new("mac"),
        message: ControlMessage::Key {
            code: KeyCode::ShiftLeft,
            state: KeyState::Up,
        },
    }));

    // Re-focus Mac and test hard combo Ctrl+Alt+Shift+Backspace.
    engine.handle(EngineInput::FocusDevice {
        target: DeviceId::new("mac"),
        now_ms: 300,
    });
    engine.handle(EngineInput::LocalKey {
        code: KeyCode::ControlLeft,
        state: KeyState::Down,
        now_ms: 310,
    });
    engine.handle(EngineInput::LocalKey {
        code: KeyCode::AltLeft,
        state: KeyState::Down,
        now_ms: 315,
    });
    engine.handle(EngineInput::LocalKey {
        code: KeyCode::ShiftLeft,
        state: KeyState::Down,
        now_ms: 320,
    });
    engine.handle(EngineInput::LocalKey {
        code: KeyCode::Backspace,
        state: KeyState::Down,
        now_ms: 325,
    });
    assert_eq!(engine.focus().active_device, DeviceId::new("win"));
    assert_eq!(engine.focus().reason, FocusReason::EmergencyEscape);
    assert!(engine.remote_held_keys().is_empty());
}

#[test]
fn m0_lazy_clipboard_spatial_shelf_and_stream_lanes() {
    let mut engine = build_win_mac_engine();

    // 1. Copy a 25MB screenshot on Win -> broadcasts metadata offer only (lazy=true).
    let copy_effects = engine.handle(EngineInput::LocalClipboardChanged {
        mime_types: vec!["image/png".to_owned(), "text/plain".to_owned()],
        total_bytes: 25 * 1024 * 1024,
    });
    let offer_id = copy_effects
        .iter()
        .find_map(|e| match e {
            EngineEffect::BroadcastControl {
                message: ControlMessage::ClipboardOffer(offer),
            } => {
                assert!(offer.lazy);
                Some(offer.id)
            }
            _ => None,
        })
        .expect("clipboard offer broadcast");

    // 2. Only when Mac pastes does FetchClipboardPayload trigger.
    let paste_effects = engine.handle(EngineInput::RequestClipboardPaste {
        requester: DeviceId::new("mac"),
        mime_type: "image/png".to_owned(),
    });
    assert_eq!(
        paste_effects,
        vec![EngineEffect::FetchClipboardPayload {
            from: DeviceId::new("win"),
            to: DeviceId::new("mac"),
            offer_id,
            mime_type: "image/png".to_owned(),
        }]
    );

    // 3. A local drop belongs to Windows even while the mouse is on the Mac.
    let _ = engine.handle(EngineInput::FocusDevice {
        target: DeviceId::new("mac"),
        now_ms: 450,
    });
    assert!(engine.focus().is_remote());
    let drop_effects = engine.handle(EngineInput::EdgeShelfDrop {
        edge: Edge::Right,
        entries: vec![FileEntry {
            relative_path: "footage_4k.mov".to_owned(),
            size_bytes: 2_147_483_648,
            is_dir: false,
        }],
        now_ms: 500,
    });
    let shelf_id = drop_effects
        .iter()
        .find_map(|e| match e {
            EngineEffect::BroadcastControl {
                message: ControlMessage::ShelfPark(item),
            } => {
                assert_eq!(item.offer.source, DeviceId::new("win"));
                Some(item.offer.id)
            }
            _ => None,
        })
        .expect("shelf item parked");
    assert_eq!(engine.shelf().items().len(), 1);

    let take_effects = engine.handle(EngineInput::ShelfTake {
        payload_id: shelf_id,
        target: DeviceId::new("mac"),
    });
    assert_eq!(engine.shelf().items().len(), 0);
    assert!(take_effects.contains(&EngineEffect::ShelfUpdated { count: 0 }));

    // 4. Modular capability stream lane verification.
    let audio_route = StreamRoute {
        id: 1,
        kind: StreamKind::Audio,
        source: DeviceId::new("mac"),
        target: DeviceId::new("win"),
        active: true,
    };
    assert_eq!(
        audio_route.kind.channel_class(),
        ChannelClass::UnreliableDatagram
    );
    assert_eq!(
        StreamKind::PayloadTransfer.channel_class(),
        ChannelClass::ReliableBulk
    );
    let route_effects = engine.handle(EngineInput::SetStreamRoute(audio_route));
    assert_eq!(route_effects.len(), 1);
}

#[test]
fn idle_timeout_is_per_peer_and_focus_rearms_the_fast_watchdog_once() {
    let mut engine = build_win_mac_engine();
    let mac = DeviceId::new("mac");
    engine.set_idle_timeout(&mac, Some(35_000));
    engine.handle(EngineInput::Tick { now_ms: 14_000 });
    assert!(engine.peer_state(&mac).unwrap().connected);
    assert!(!engine.peer_state(&DeviceId::new("phone")).unwrap().connected);
    engine.handle(EngineInput::FocusDevice {
        target: mac.clone(),
        now_ms: 14_001,
    });
    engine.handle(EngineInput::Tick { now_ms: 14_200 });
    assert_eq!(engine.focus().active_device, mac);
    engine.handle(EngineInput::FocusDevice {
        target: mac,
        now_ms: 14_250,
    });
    engine.handle(EngineInput::Tick { now_ms: 14_302 });
    assert_eq!(engine.focus().reason, FocusReason::HeartbeatTimeout);
    assert!(!engine.focus().is_remote());
}

#[test]
#[allow(clippy::too_many_lines)]
fn slide_screen_edge_approach_retreat_enter_and_all_exit_paths() {
    let mut cfg = EngineConfig::default();
    // Simulate live desktop 0ms physical dwell; SlideScreen must still enforce firmer resistance.
    cfg.resistance.dwell_ms = 0;
    let win = DeviceInfo::new(
        DeviceId::new("win"),
        "Windows 27 4K",
        Platform::Windows,
        DeviceRole::Control,
        DisplaySpec::from_diagonal_inches(3840, 2160, 27.0, 1.5),
        DeviceCapabilities::desktop_full(),
    );
    let mac = DeviceInfo::new(
        DeviceId::new("mac"),
        "MacBook Pro 14",
        Platform::MacOs,
        DeviceRole::Control,
        DisplaySpec::from_diagonal_inches(3024, 1964, 14.2, 2.0),
        DeviceCapabilities::desktop_full(),
    );
    let mut layout = SpaceLayout::new();
    layout.add_device(PlacedDevice::new(win, 0.0, 0.0)).unwrap();
    layout
        .place_relative(mac, &DeviceId::new("win"), Edge::Right, Alignment::End)
        .unwrap();

    let mut engine = DeskEngine::new(DeviceId::new("win"), layout, cfg).unwrap();
    engine.handle(EngineInput::PeerConnected {
        device: DeviceId::new("mac"),
        now_ms: 0,
    });
    engine.handle(EngineInput::SetPeerCrossingMode {
        device: DeviceId::new("mac"),
        mode: CrossingMode::SlideScreen,
    });
    assert_eq!(
        engine.peer_crossing_mode(&DeviceId::new("mac")),
        CrossingMode::SlideScreen
    );

    // 1. Gentle scrollbar hit against Right edge holds and emits EdgeApproach > 0.
    let eff1 = engine.handle(EngineInput::LocalPointerMove {
        x_px: 3839.0,
        y_px: 1800.0,
        dx_px: 8.0,
        dy_px: 0.0,
        now_ms: 100,
    });
    assert_eq!(engine.focus().active_device, DeviceId::new("win"));
    assert!(eff1.iter().any(|e| matches!(
        e,
        EngineEffect::EdgeApproach { target, edge: Edge::Right, progress, start_ratio, end_ratio, monitor_index: 0 }
            if target == &DeviceId::new("mac")
                && *progress > 0.0
                && *progress < 1.0
                && (*start_ratio - 0.0).abs() < f32::EPSILON
                && (*end_ratio - 1.0).abs() < f32::EPSILON
    )));

    // 2. Retreating from edge emits EdgeApproach { progress: 0.0 }.
    let eff_retreat = engine.handle(EngineInput::LocalPointerMove {
        x_px: 3700.0,
        y_px: 1800.0,
        dx_px: -139.0,
        dy_px: 0.0,
        now_ms: 130,
    });
    assert!(eff_retreat.contains(&EngineEffect::EdgeApproach {
        target: DeviceId::new("mac"),
        edge: Edge::Right,
        progress: 0.0,
        start_ratio: 0.0,
        end_ratio: 1.0,
        monitor_index: 0,
    }));

    // 3. Sustained push reaches >= 0.25 approach and crosses at >= 200ms dwell -> SlideFocusEntered.
    let _ = engine.handle(EngineInput::LocalPointerMove {
        x_px: 3839.0,
        y_px: 1800.0,
        dx_px: 4.0,
        dy_px: 0.0,
        now_ms: 200,
    });
    let eff_mid = engine.handle(EngineInput::LocalPointerMove {
        x_px: 3839.0,
        y_px: 1800.0,
        dx_px: 4.0,
        dy_px: 0.0,
        now_ms: 260,
    });
    assert!(eff_mid.iter().any(|e| matches!(
        e,
        EngineEffect::EdgeApproach { target, edge: Edge::Right, progress, .. }
            if target == &DeviceId::new("mac") && *progress >= 0.25 && *progress < 1.0
    )));
    let eff_enter = engine.handle(EngineInput::LocalPointerMove {
        x_px: 3839.0,
        y_px: 1800.0,
        dx_px: 2.0,
        dy_px: 0.0,
        now_ms: 410,
    });
    // Option B: SlideScreen keeps edge focus local without CaptureLocalInput cursor lock so the
    // borderless viewport can natively receive HUD hover, pointer mapping, IME, and file drops.
    assert_eq!(engine.focus().active_device, DeviceId::new("win"));
    assert_eq!(
        engine.active_slide(),
        Some((&DeviceId::new("mac"), Edge::Right))
    );
    assert!(
        !eff_enter
            .iter()
            .any(|e| matches!(e, EngineEffect::CaptureLocalInput { lock_cursor: true })),
        "SlideScreen entry must not lock local cursor via CaptureLocalInput"
    );
    assert!(eff_enter.contains(&EngineEffect::EdgeApproach {
        target: DeviceId::new("mac"),
        edge: Edge::Right,
        progress: 0.0,
        start_ratio: 0.0,
        end_ratio: 1.0,
        monitor_index: 0,
    }));
    assert!(eff_enter.contains(&EngineEffect::SlideFocusEntered {
        target: DeviceId::new("mac"),
        edge: Edge::Right,
        travel_edge: Edge::Right,
        entry_display_index: 0,
        has_chained_parent: false,
        monitor_index: 0,
        return_edge_occupied: false,
        needs_connect: false,
    }));
    // Entry cursor warps cleanly onto the entry side (Left = Right.opposite()) of the monitor.
    assert!(
        engine.cursor_px().0 <= 16.0,
        "expected entry cursor near Left side, got {:?}",
        engine.cursor_px()
    );

    // 4. Active SlideScreen accepts SetRemoteWindowControl + keyboard passthrough and releases all
    //    held keys cleanly when returning to local via FocusDevice(local).
    let eff_rw = engine.handle(EngineInput::SetRemoteWindowControl {
        target: Some(DeviceId::new("mac")),
        keyboard_capture: true,
        now_ms: 325,
    });
    assert_eq!(engine.remote_window_target(), Some(&DeviceId::new("mac")));
    assert!(engine.remote_window_keyboard_capture());
    assert!(eff_rw.contains(&EngineEffect::SetKeyboardPassthrough { enabled: true }));
    engine.handle(EngineInput::LocalKey {
        code: KeyCode::ShiftLeft,
        state: KeyState::Down,
        now_ms: 330,
    });
    assert!(!engine.remote_window_held_keys().is_empty());

    let eff_return = engine.handle(EngineInput::FocusDevice {
        target: DeviceId::new("win"),
        now_ms: 600,
    });
    assert_eq!(engine.focus().active_device, DeviceId::new("win"));
    assert!(engine.active_slide().is_none());
    assert!(engine.remote_window_held_keys().is_empty());
    assert!(!engine.remote_window_keyboard_capture());
    assert!(eff_return.contains(&EngineEffect::SetKeyboardPassthrough { enabled: false }));
    assert!(eff_return.iter().any(|e| matches!(
        e,
        EngineEffect::SlideFocusExited {
            target,
            edge: Edge::Right,
            ..
        } if *target == DeviceId::new("mac")
    )));

    // 5. Explicit FocusDevice while touching seam emits SlideFocusEntered; EmergencyEscape releases
    //    held remote-window keys and emits SlideFocusExited.
    let eff_explicit = engine.handle(EngineInput::FocusDevice {
        target: DeviceId::new("mac"),
        now_ms: 650,
    });
    assert!(eff_explicit.contains(&EngineEffect::SlideFocusEntered {
        target: DeviceId::new("mac"),
        edge: Edge::Right,
        travel_edge: Edge::Right,
        entry_display_index: 0,
        has_chained_parent: false,
        monitor_index: 0,
        return_edge_occupied: false,
        needs_connect: false,
    }));
    assert!(
        !eff_explicit
            .iter()
            .any(|e| matches!(e, EngineEffect::CaptureLocalInput { lock_cursor: true }))
    );
    engine.handle(EngineInput::SetRemoteWindowControl {
        target: Some(DeviceId::new("mac")),
        keyboard_capture: true,
        now_ms: 652,
    });
    engine.handle(EngineInput::LocalKey {
        code: KeyCode::KeyA,
        state: KeyState::Down,
        now_ms: 655,
    });
    let eff_esc = engine.handle(EngineInput::EmergencyEscape { now_ms: 660 });
    assert!(engine.active_slide().is_none());
    assert!(engine.remote_window_held_keys().is_empty());
    assert!(eff_esc.contains(&EngineEffect::SlideFocusExited {
        target: DeviceId::new("mac"),
        edge: Edge::Right,
        monitor_index: 0,
        warp_px: None,
    }));

    // 6. Heartbeat timeout while in SlideScreen releases held keys and emits SlideFocusExited.
    engine.handle(EngineInput::HeartbeatReceived {
        device: DeviceId::new("mac"),
        now_ms: 700,
    });
    engine.handle(EngineInput::FocusDevice {
        target: DeviceId::new("mac"),
        now_ms: 710,
    });
    engine.handle(EngineInput::SetRemoteWindowControl {
        target: Some(DeviceId::new("mac")),
        keyboard_capture: true,
        now_ms: 712,
    });
    engine.handle(EngineInput::LocalKey {
        code: KeyCode::KeyB,
        state: KeyState::Down,
        now_ms: 715,
    });
    let eff_timeout = engine.handle(EngineInput::Tick { now_ms: 1100 });
    assert_eq!(engine.focus().active_device, DeviceId::new("win"));
    assert!(engine.active_slide().is_none());
    assert!(engine.remote_window_held_keys().is_empty());
    assert!(eff_timeout.contains(&EngineEffect::SlideFocusExited {
        target: DeviceId::new("mac"),
        edge: Edge::Right,
        monitor_index: 0,
        warp_px: None,
    }));

    // 7. PeerDisconnected while in SlideScreen releases held keys and emits SlideFocusExited.
    engine.handle(EngineInput::PeerConnected {
        device: DeviceId::new("mac"),
        now_ms: 1150,
    });
    engine.handle(EngineInput::FocusDevice {
        target: DeviceId::new("mac"),
        now_ms: 1155,
    });
    engine.handle(EngineInput::SetRemoteWindowControl {
        target: Some(DeviceId::new("mac")),
        keyboard_capture: true,
        now_ms: 1156,
    });
    engine.handle(EngineInput::LocalKey {
        code: KeyCode::KeyC,
        state: KeyState::Down,
        now_ms: 1158,
    });
    let eff_disc = engine.handle(EngineInput::PeerDisconnected {
        device: DeviceId::new("mac"),
        now_ms: 1160,
    });
    assert!(engine.active_slide().is_none());
    assert!(engine.remote_window_held_keys().is_empty());
    assert!(eff_disc.contains(&EngineEffect::SlideFocusExited {
        target: DeviceId::new("mac"),
        edge: Edge::Right,
        monitor_index: 0,
        warp_px: None,
    }));

    // 8. Detached `SlideScreen` peer infers its slide edge cleanly on explicit `FocusDevice`
    //    (e.g. Space Switcher / tray quick-enter in Desk mode), whereas switching it back to
    //    `Physical` performs direct physical focus transfer.
    engine.handle(EngineInput::PeerConnected {
        device: DeviceId::new("mac"),
        now_ms: 1200,
    });
    engine
        .update_device_position(&DeviceId::new("mac"), 2000.0, 2000.0)
        .unwrap();
    let eff_detached = engine.handle(EngineInput::FocusDevice {
        target: DeviceId::new("mac"),
        now_ms: 1210,
    });
    assert_eq!(engine.focus().active_device, DeviceId::new("win"));
    assert!(eff_detached.iter().any(|e| matches!(
        e,
        EngineEffect::SlideFocusEntered { target, edge: Edge::Bottom, .. }
            if *target == DeviceId::new("mac")
    )));
    assert!(
        !eff_detached
            .iter()
            .any(|e| matches!(e, EngineEffect::CaptureLocalInput { lock_cursor: true }))
    );

    engine.handle(EngineInput::SetPeerCrossingMode {
        device: DeviceId::new("mac"),
        mode: CrossingMode::Physical,
    });
    let eff_physical = engine.handle(EngineInput::FocusDevice {
        target: DeviceId::new("mac"),
        now_ms: 1220,
    });
    assert_eq!(engine.focus().active_device, DeviceId::new("mac"));
    assert!(
        !eff_physical
            .iter()
            .any(|e| matches!(e, EngineEffect::SlideFocusEntered { .. }))
    );
}
