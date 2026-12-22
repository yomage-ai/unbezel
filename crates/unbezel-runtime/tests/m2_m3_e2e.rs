use std::{
    net::{Ipv4Addr, SocketAddr},
    path::PathBuf,
    time::Duration,
};

use tokio::time::timeout;
use unbezel_platform::{
    MockPlatform, PlatformEvent, mock::InjectedAction,
};
use unbezel_proto::{
    AgentAction, AgentKeyboardAction, AgentPointerAction, DeviceCapabilities, DeviceId, DeviceInfo,
    DeviceRole, DisplaySpec, Edge, ImageFormat, KeyCode, KeyState, MouseButton, Platform,
    ScreenCaptureRequest, ScreenRegion,
};
use unbezel_runtime::{
    LivePeerHandle, LivePeerRuntime, RuntimeCommand, RuntimeConfig, RuntimeNotification,
};
use unbezel_transport::{
    NodeIdentity, QuicConfig, QuicNode, TrustStore, sanitize_relative_path,
};

struct TwoNodeHarness {
    win_mock: MockPlatform,
    mac_mock: MockPlatform,
    win_handle: LivePeerHandle,
    mac_handle: LivePeerHandle,
    win_node: QuicNode,
    mac_node: QuicNode,
    temp_dir: PathBuf,
}

impl TwoNodeHarness {
    async fn start(test_name: &str) -> Self {
        Self::start_with_agent(test_name, false).await
    }

    async fn start_with_agent(test_name: &str, allow_agent: bool) -> Self {
        let temp_dir = std::env::temp_dir().join(format!(
            "unbezel-test-{test_name}-{}",
            std::process::id()
        ));
        let win_inbox = temp_dir.join("win-inbox");
        let mac_inbox = temp_dir.join("mac-inbox");
        let _ = tokio::fs::remove_dir_all(&temp_dir).await;
        tokio::fs::create_dir_all(&win_inbox).await.unwrap();
        tokio::fs::create_dir_all(&mac_inbox).await.unwrap();

        let win_dev = DeviceInfo::new(
            DeviceId::new("win"),
            "Windows 27 4K",
            Platform::Windows,
            DeviceRole::Control,
            DisplaySpec::from_diagonal_inches(3840, 2160, 27.0, 1.5),
            DeviceCapabilities::desktop_full(),
        );
        let mac_dev = DeviceInfo::new(
            DeviceId::new("mac"),
            "MacBook Pro 14",
            Platform::MacOs,
            DeviceRole::Control,
            DisplaySpec::from_diagonal_inches(3024, 1964, 14.2, 2.0),
            DeviceCapabilities::desktop_full(),
        );

        let win_node = QuicNode::bind(
            SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
            win_dev.clone(),
            NodeIdentity::generate("win").unwrap(),
            TrustStore::allow_pairing_tofu(),
            QuicConfig::default(),
        )
        .unwrap();
        let win_addr = win_node.local_addr().unwrap();

        let mac_node = QuicNode::bind(
            SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
            mac_dev.clone(),
            NodeIdentity::generate("mac").unwrap(),
            TrustStore::allow_pairing_tofu(),
            QuicConfig::default(),
        )
        .unwrap();

        let accept_task = tokio::spawn({
            let n = win_node.clone();
            async move { n.accept().await.unwrap().unwrap() }
        });
        let mac_session = mac_node.connect(win_addr).await.unwrap();
        let win_session = accept_task.await.unwrap();

        let (win_mock, win_bundle) = MockPlatform::create();
        let (mac_mock, mac_bundle) = MockPlatform::create();

        let mut win_cfg = RuntimeConfig::new(Edge::Right, win_inbox);
        win_cfg.poll_local_clipboard = false;
        win_cfg.allow_agent = allow_agent;
        let mut mac_cfg = RuntimeConfig::new(Edge::Left, mac_inbox);
        mac_cfg.poll_local_clipboard = false;
        mac_cfg.allow_agent = allow_agent;

        let win_handle =
            LivePeerRuntime::spawn(win_dev, win_session, win_bundle, win_cfg).unwrap();
        let mac_handle =
            LivePeerRuntime::spawn(mac_dev, mac_session, mac_bundle, mac_cfg).unwrap();

        Self {
            win_mock,
            mac_mock,
            win_handle,
            mac_handle,
            win_node,
            mac_node,
            temp_dir,
        }
    }

    async fn cleanup(self) {
        self.win_handle.shutdown().await;
        self.mac_handle.shutdown().await;
        self.win_node.close("done");
        self.mac_node.close("done");
        let _ = tokio::fs::remove_dir_all(&self.temp_dir).await;
    }
}

/// Upper limit for something that must happen. Generous, because a loaded CI runner can stall a
/// test for seconds. Passing tests never wait this long.
const PATIENCE: Duration = Duration::from_secs(30);

#[tokio::test]
async fn m2_live_kvm_crossing_keymap_and_disconnect_stuck_key_immunity() {
    let mut h = TwoNodeHarness::start("m2_kvm").await;

    // 1. Cross Win right edge after 120ms dwell at y=1800px (physical overlap with 14" Mac).
    h.win_mock.emit_event(PlatformEvent::PointerMove {
        x_px: 3839.0,
        y_px: 1800.0,
        dx_px: 6.0,
        dy_px: 0.0,
        now_ms: 100,
    });
    h.win_mock.emit_event(PlatformEvent::PointerMove {
        x_px: 3839.0,
        y_px: 1800.0,
        dx_px: 6.0,
        dy_px: 0.0,
        now_ms: 230,
    });

    timeout(PATIENCE, async {
        while let Some(n) = h.win_handle.notifications.recv().await {
            if let RuntimeNotification::FocusChanged(s) = n
                && s.active_device == DeviceId::new("mac")
            {
                break;
            }
        }
    })
    .await
    .expect("win should cross focus onto mac");
    assert!(h.win_mock.is_capture_locked());

    // 2. Send pointer delta & Ctrl+C (Mac foreground app = Finder -> translates to MetaLeft+C).
    h.mac_mock.emit_event(PlatformEvent::ForegroundApp {
        app_name: Some("Finder".to_owned()),
        fullscreen: false,
    });
    tokio::time::sleep(Duration::from_millis(40)).await;

    h.win_mock.emit_event(PlatformEvent::PointerDelta {
        dx_px: 24.0,
        dy_px: -12.0,
        now_ms: 250,
    });
    h.win_mock.emit_event(PlatformEvent::Key {
        code: KeyCode::ControlLeft,
        state: KeyState::Down,
        now_ms: 260,
    });
    h.win_mock.emit_event(PlatformEvent::Key {
        code: KeyCode::KeyC,
        state: KeyState::Down,
        now_ms: 265,
    });

    // Wait until Mac receives synthetic MetaLeft + KeyC down.
    timeout(PATIENCE, async {
        loop {
            let actions = h.mac_mock.injected_actions();
            if actions.contains(&InjectedAction::Key(KeyCode::MetaLeft, KeyState::Down))
                && actions.contains(&InjectedAction::Key(KeyCode::KeyC, KeyState::Down))
                && actions.contains(&InjectedAction::MoveDelta(24.0, -12.0))
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("mac receives delta + translated Cmd+C");

    // 3. Abruptly drop Win QUIC endpoint while keys are still held -> Mac MUST auto-release all keys!
    assert_eq!(h.mac_mock.held_keys().len(), 2);
    h.win_node.close("cable yanked");

    timeout(PATIENCE, async {
        while let Some(n) = h.mac_handle.notifications.recv().await {
            if matches!(n, RuntimeNotification::Disconnected(_)) {
                break;
            }
        }
    })
    .await
    .expect("mac detects disconnect");

    assert!(
        h.mac_mock.held_keys().is_empty(),
        "receiver must release all synthetic held keys on disconnect"
    );
    assert!(
        h.mac_mock
            .injected_actions()
            .contains(&InjectedAction::ReleaseAll)
    );

    h.cleanup().await;
}

#[tokio::test]
async fn m3_lazy_clipboard_zero_eager_transfer_then_blake3_verified_paste() {
    let mut h = TwoNodeHarness::start("m3_clipboard").await;

    // 1. Place a 4 MiB PNG payload on Win clipboard and publish lazy offer.
    let png_bytes: Vec<u8> = (0..(4 * 1024 * 1024)).map(|i| (i % 251) as u8).collect();
    let expected_hash = blake3::hash(&png_bytes).to_hex().to_string();
    h.win_mock.set_local_clipboard("image/png", png_bytes.clone());
    h.win_handle
        .send(RuntimeCommand::PublishLocalClipboardNow)
        .unwrap();

    // 2. Mac receives lazy offer; Win clipboard body MUST NOT have been read yet!
    let offer = timeout(PATIENCE, async {
        while let Some(n) = h.mac_handle.notifications.recv().await {
            if let RuntimeNotification::ClipboardOfferReceived(o) = n {
                return o;
            }
        }
        panic!("mac stream ended before ClipboardOfferReceived");
    })
    .await
    .expect("mac receives lazy clipboard offer");

    assert!(offer.lazy);
    assert_eq!(offer.total_bytes, png_bytes.len() as u64);
    assert_eq!(
        h.win_mock.clipboard_read_count(),
        0,
        "lazy clipboard must not read or transmit payload bytes before paste"
    );

    // 3. Mac triggers on-demand paste -> streams over Lane 3 with BLAKE3 check!
    h.mac_handle
        .send(RuntimeCommand::RequestRemoteClipboardPaste {
            mime_type: "image/png".to_owned(),
        })
        .unwrap();

    let (got_len, got_hash) = timeout(PATIENCE, async {
        while let Some(n) = h.mac_handle.notifications.recv().await {
            if let RuntimeNotification::ClipboardMaterialized {
                bytes_len,
                blake3_hex,
                ..
            } = n
            {
                return (bytes_len, blake3_hex);
            }
        }
        panic!("mac stream ended before ClipboardMaterialized");
    })
    .await
    .expect("mac materializes pasted clipboard");

    assert_eq!(got_len, png_bytes.len());
    assert_eq!(got_hash, expected_hash);
    assert_eq!(h.win_mock.clipboard_read_count(), 1);
    assert_eq!(
        h.mac_mock.get_clipboard_bytes("image/png").as_deref(),
        Some(png_bytes.as_slice())
    );

    h.cleanup().await;
}

#[tokio::test]
async fn m3_spatial_shelf_file_drop_take_blake3_and_path_traversal_guard() {
    assert!(sanitize_relative_path("../escape.txt").is_err());
    assert!(sanitize_relative_path("/etc/passwd").is_err());
    assert!(sanitize_relative_path(r"C:\Windows\evil.dll").is_err());
    assert!(sanitize_relative_path("clips/demo.mp4").is_ok());

    let mut h = TwoNodeHarness::start("m3_shelf").await;
    let src_file = h.temp_dir.join("footage_sample.bin");
    let content: Vec<u8> = (0..(2 * 1024 * 1024)).map(|i| ((i * 31) % 256) as u8).collect();
    let expected_hash = blake3::hash(&content).to_hex().to_string();
    tokio::fs::write(&src_file, &content).await.unwrap();

    // 1. Win drops file onto right screen edge -> parks on Spatial Shelf.
    h.win_handle
        .send(RuntimeCommand::DropFilesToEdge {
            edge: Edge::Right,
            paths: vec![src_file],
        })
        .unwrap();

    let parked = timeout(PATIENCE, async {
        while let Some(n) = h.mac_handle.notifications.recv().await {
            if let RuntimeNotification::ShelfParked(item) = n {
                return item;
            }
        }
        panic!("mac ended before ShelfParked");
    })
    .await
    .expect("mac sees parked shelf item");
    assert_eq!(h.mac_mock.shelf_badge_count(), 1);

    // 2. Mac takes item from shelf -> streams over QUIC Lane 3 + atomic write + BLAKE3 verify.
    h.mac_handle
        .send(RuntimeCommand::TakeShelfItem {
            payload_id: parked.offer.id,
        })
        .unwrap();

    let (saved_path, received_hash) = timeout(PATIENCE, async {
        while let Some(n) = h.mac_handle.notifications.recv().await {
            if let RuntimeNotification::ShelfFileReceived {
                saved_path,
                blake3_hex,
                ..
            } = n
            {
                return (saved_path, blake3_hex);
            }
        }
        panic!("mac ended before ShelfFileReceived");
    })
    .await
    .expect("mac receives shelf file");

    assert_eq!(received_hash, expected_hash);
    let landed = tokio::fs::read(&saved_path).await.unwrap();
    assert_eq!(landed.len(), content.len());
    assert_eq!(blake3::hash(&landed).to_hex().to_string(), expected_hash);
    assert_eq!(h.mac_mock.shelf_badge_count(), 0);

    h.cleanup().await;
}

#[tokio::test]
async fn agent_remote_screenshot_actions_and_state_snapshot() {
    let h = TwoNodeHarness::start_with_agent("agent_e2e", true).await;

    // 1. Mac requests remote screenshot from Windows over QUIC Lane-3 Bulk with downscale.
    let shot = h
        .mac_handle
        .capture_remote_screen(ScreenCaptureRequest {
            request_id: 0,
            region: Some(ScreenRegion {
                x: 0,
                y: 0,
                width: 320,
                height: 180,
            }),
            max_width: Some(160),
            format: ImageFormat::Png,
        })
        .await
        .expect("remote screenshot succeeds");
    assert_eq!(shot.width, 160);
    assert_eq!(shot.height, 90);
    assert_eq!(shot.logical_width, 320);
    assert_eq!(shot.logical_height, 180);
    assert_eq!(shot.mime_type, "image/png");
    assert_eq!(&shot.bytes[..8], b"\x89PNG\r\n\x1a\n");

    // 2. Mac drives Windows pointer click + drag + Unicode typing + clipboard write/read.
    let click_res = h
        .mac_handle
        .exec_remote_action(AgentAction::Pointer(AgentPointerAction::Click {
            x_px: 512.0,
            y_px: 256.0,
            button: MouseButton::Left,
            count: 2,
        }))
        .await
        .expect("remote click");
    assert!(click_res.ok, "click failed: {:?}", click_res.error);

    let type_res = h
        .mac_handle
        .exec_remote_action(AgentAction::Keyboard(AgentKeyboardAction::TypeText {
            text: "你好 unbezel!".to_owned(),
        }))
        .await
        .expect("remote type");
    assert!(type_res.ok);

    let cb_write = h
        .mac_handle
        .exec_remote_action(AgentAction::ClipboardWrite {
            mime_type: "text/plain".to_owned(),
            bytes: b"cross-machine-ok".to_vec(),
        })
        .await
        .expect("remote clipboard write");
    assert!(cb_write.ok);

    let cb_read = h
        .mac_handle
        .exec_remote_action(AgentAction::ClipboardRead {
            mime_type: "text/plain".to_owned(),
        })
        .await
        .expect("remote clipboard read");
    assert!(cb_read.ok);
    assert_eq!(
        cb_read.clipboard_bytes.as_deref(),
        Some(b"cross-machine-ok".as_slice())
    );

    // 3. Mac inspects Windows live state snapshot for deterministic assertions.
    let state = h.mac_handle.remote_state().await.expect("remote state");
    assert_eq!(state.device.id.as_str(), "win");
    assert!(state.agent_enabled);
    assert_eq!((state.cursor_x_px, state.cursor_y_px), (512.0, 256.0));
    assert!(state.held_keys.is_empty());
    assert!(state.held_buttons.is_empty());

    let actions = h.win_mock.injected_actions();
    assert!(actions.contains(&InjectedAction::WarpAbsolute(512.0, 256.0)));
    assert!(actions.contains(&InjectedAction::TypeText("你好 unbezel!".to_owned())));

    h.cleanup().await;
}

#[tokio::test]
async fn agent_remote_control_denied_unless_explicitly_enabled() {
    let h = TwoNodeHarness::start_with_agent("agent_denied", false).await;

    let cap_err = h
        .mac_handle
        .capture_remote_screen(ScreenCaptureRequest {
            request_id: 0,
            region: None,
            max_width: Some(160),
            format: ImageFormat::Png,
        })
        .await
        .expect_err("capture must be denied when allow_agent is false");
    assert!(cap_err.contains("--allow-agent"));

    let act_res = h
        .mac_handle
        .exec_remote_action(AgentAction::Keyboard(AgentKeyboardAction::TypeText {
            text: "blocked".to_owned(),
        }))
        .await
        .expect("action response arrives");
    assert!(!act_res.ok);
    assert!(
        act_res
            .error
            .as_deref()
            .unwrap_or_default()
            .contains("--allow-agent")
    );
    assert!(h.win_mock.injected_actions().is_empty());

    h.cleanup().await;
}
