//! End-to-end USP (`unbezel-stream`) integration tests over live mTLS 1.3 QUIC + encrypted UDP.
//!
//! Verifies:
//! 1. Strict screen-capture permission enforcement (`StreamRejected` when disabled).
//! 2. 0-RTT control-plane negotiation (`StreamOffer` / `StreamAccept`) and encrypted UDP delivery
//!    of decoded BGRA8 frames + live `StreamTelemetrySnapshot` across `HybridAdaptive`,
//!    `SharpDesktop`, and `UltraLowLatencyVideo` modes.
//! 3. Live permission revocation mid-stream tears down sender and notifies viewer immediately.
//! 4. Clean `StreamStop`, peer disconnect, and local loopback self-test teardown with zero leaked
//!    worker threads or sockets.
//! 5. Existing single-frame `CaptureScreen` PNG RPC remains 100% intact.

use std::{
    collections::HashSet,
    net::{Ipv4Addr, SocketAddr},
    time::Duration,
};

use tokio::time::timeout;
use unbezel_platform::MockPlatform;
use unbezel_proto::{
    DeviceCapabilities, DeviceId, DeviceInfo, DeviceRole, DisplaySpec, Edge, ImageFormat,
    PermissionPolicy, Platform, ScreenCaptureRequest,
};
use unbezel_runtime::{
    DeskHubHandle, DeskHubRuntime, HubCommand, HubConfig, HubNotification, UspCaptureMode,
    UspStreamMode, UspStreamRequest, split_platform_bundle,
};
use unbezel_transport::{NodeIdentity, QuicConfig, QuicNode, TrustStore};

fn make_dev(id: &str, platform: Platform) -> DeviceInfo {
    DeviceInfo::new(
        DeviceId::new(id),
        format!("Test {id}"),
        platform,
        DeviceRole::Control,
        DisplaySpec::from_diagonal_inches(640, 360, 14.0, 1.0),
        DeviceCapabilities::desktop_full(),
    )
}

fn scaled_timeout(base_secs: u64) -> Duration {
    let scale = std::env::var("UNBEZEL_TEST_TIMEOUT_SCALE")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(1)
        .clamp(1, 8);
    Duration::from_secs(base_secs.saturating_mul(scale))
}

async fn wait_for_workers(hub: &DeskHubHandle, expected: usize, label: &str) {
    let deadline = tokio::time::Instant::now() + scaled_timeout(3);
    loop {
        let count = hub
            .client()
            .usp_active_workers()
            .await
            .unwrap_or(usize::MAX);
        if count == expected {
            return;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "{label} still has {count} active USP workers (expected {expected})"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

async fn wait_for_zero_workers(hub: &DeskHubHandle, label: &str) {
    wait_for_workers(hub, 0, label).await;
}

async fn wait_for_frames(
    hub: &mut DeskHubHandle,
    expected_session: u64,
    min_frames: usize,
) -> (usize, unbezel_runtime::UspDecodedFrame) {
    let mut seen = 0usize;
    let mut last_frame = None;
    let res = timeout(scaled_timeout(6), async {
        while let Some(note) = hub.notifications.recv().await {
            if let HubNotification::UspStreamFrame(frame) = note
                && frame.session_id == expected_session
            {
                let expected_bytes = (frame.width as usize) * (frame.height as usize) * 4;
                assert_eq!(frame.bgra.len(), expected_bytes);
                assert!(
                    frame.bgra.iter().any(|&b| b != 0),
                    "decoded BGRA frame must contain non-zero pixel data"
                );
                assert_eq!(frame.telemetry.session_id, expected_session);
                assert!(!frame.telemetry.mode_label.is_empty());
                seen += 1;
                last_frame = Some(frame);
                if seen >= min_frames {
                    return;
                }
            }
        }
    })
    .await;
    assert!(
        res.is_ok(),
        "timed out waiting for {min_frames} USP frames (received {seen})"
    );
    (seen, last_frame.expect("at least one frame"))
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn usp_stream_negotiation_permissions_encrypted_udp_and_clean_teardown() {
    let base = std::env::temp_dir().join(format!(
        "unbezel-usp-e2e-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos())
    ));
    let viewer_inbox = base.join("viewer-inbox");
    let sender_inbox = base.join("sender-inbox");
    std::fs::create_dir_all(&viewer_inbox).unwrap();
    std::fs::create_dir_all(&sender_inbox).unwrap();

    let viewer_dev = make_dev("mac-viewer", Platform::MacOs);
    let sender_dev = make_dev("win-sender", Platform::Windows);
    let viewer_id = NodeIdentity::generate("mac-viewer").unwrap();
    let sender_id = NodeIdentity::generate("win-sender").unwrap();

    let sender_node = QuicNode::bind(
        SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
        sender_dev.clone(),
        sender_id.clone(),
        TrustStore::allow_pairing_tofu(),
        QuicConfig::default(),
    )
    .unwrap();
    let sender_addr = sender_node.local_addr().unwrap();

    let viewer_node = QuicNode::bind(
        SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
        viewer_dev.clone(),
        viewer_id.clone(),
        TrustStore::allow_pairing_tofu(),
        QuicConfig::default(),
    )
    .unwrap();

    let (viewer_sess, sender_sess) =
        tokio::join!(viewer_node.connect(sender_addr), sender_node.accept());
    let viewer_sess = viewer_sess.expect("viewer connect");
    let sender_sess = sender_sess.expect("sender accept").expect("some session");

    let (_v_mock, v_bundle) = MockPlatform::create();
    let (_s_mock, s_bundle) = MockPlatform::create();
    let (v_svcs, v_rx) = split_platform_bundle(v_bundle).unwrap();
    let (s_svcs, s_rx) = split_platform_bundle(s_bundle).unwrap();

    let mut viewer_cfg = HubConfig::new(Edge::Right, viewer_inbox);
    viewer_cfg.poll_local_clipboard = false;
    viewer_cfg.local_fingerprint = viewer_id.fingerprint().short_code();
    viewer_cfg.usp_capture_mode = UspCaptureMode::Synthetic;
    let mut viewer_hub =
        DeskHubRuntime::spawn(viewer_dev.clone(), v_svcs, v_rx, viewer_cfg).unwrap();

    // Start sender with remote screen viewing DISABLED (strict permission gate!).
    let mut sender_cfg = HubConfig::new(Edge::Left, sender_inbox);
    sender_cfg.poll_local_clipboard = false;
    sender_cfg.allow_agent = false;
    sender_cfg.permission_policy = PermissionPolicy::default();
    sender_cfg.local_fingerprint = sender_id.fingerprint().short_code();
    sender_cfg.usp_capture_mode = UspCaptureMode::Synthetic;
    let sender_hub = DeskHubRuntime::spawn(sender_dev.clone(), s_svcs, s_rx, sender_cfg).unwrap();

    viewer_hub
        .client()
        .send(HubCommand::AddPeer {
            session: viewer_sess,
            preferred_edge: Some(Edge::Right),
            origin_mm: None,
        })
        .unwrap();
    sender_hub
        .client()
        .send(HubCommand::AddPeer {
            session: sender_sess,
            preferred_edge: Some(Edge::Left),
            origin_mm: None,
        })
        .unwrap();
    tokio::time::sleep(Duration::from_millis(80)).await;

    let sender_peer_id = DeviceId::new("win-sender");

    // 1. Permission denial MUST reject USP StreamOffer (same policy as CaptureScreen).
    let denied = viewer_hub
        .client()
        .start_usp_stream(
            Some(sender_peer_id.clone()),
            UspStreamRequest {
                request_id: 1,
                mode: UspStreamMode::HybridAdaptive,
                max_width: 320,
                target_fps: 30,
                display_index: 0,
                enable_audio: false,
            },
        )
        .await
        .expect_err("stream must be rejected when screenshot permission is disabled");
    assert!(
        denied.contains("user_denied"),
        "expected user_denied rejection, got: {denied}"
    );
    wait_for_zero_workers(&viewer_hub, "viewer after rejection").await;
    wait_for_zero_workers(&sender_hub, "sender after rejection").await;

    // 2. Enable screenshot permission on sender and stream across SharpDesktop & HybridAdaptive!
    sender_hub
        .client()
        .send(HubCommand::SetPermissionPolicy {
            policy: PermissionPolicy {
                screenshot: true,
                ..PermissionPolicy::default()
            },
        })
        .unwrap();
    tokio::time::sleep(Duration::from_millis(40)).await;

    for mode in [
        UspStreamMode::SharpDesktop,
        UspStreamMode::HybridAdaptive,
        UspStreamMode::UltraLowLatencyVideo,
    ] {
        let sid = viewer_hub
            .client()
            .start_usp_stream(
                Some(sender_peer_id.clone()),
                UspStreamRequest {
                    request_id: 2,
                    mode,
                    max_width: 320,
                    target_fps: 30,
                    display_index: 0,
                    enable_audio: false,
                },
            )
            .await
            .unwrap_or_else(|e| panic!("start USP stream in {mode:?} failed: {e}"));
        assert!(sid > 0);

        let (count, last) = wait_for_frames(&mut viewer_hub, sid, 3).await;
        assert!(count >= 3);
        assert_eq!(last.source.as_ref(), Some(&sender_peer_id));
        assert_eq!(last.logical_width, 640);
        assert_eq!(last.logical_height, 360);
        assert!(last.width >= 64 && last.width % 2 == 0);
        assert!(last.height >= 64 && last.height % 2 == 0);
        assert!(
            last.telemetry.rx_bytes > 0,
            "live USP telemetry must report non-zero cumulative rx_bytes"
        );

        // Stop cleanly via StreamStop and verify ZERO leaked workers on both hubs.
        viewer_hub
            .client()
            .stop_usp_stream(Some(sid), Some("test stop".to_owned()))
            .unwrap();
        wait_for_zero_workers(&viewer_hub, "viewer after StreamStop").await;
        wait_for_zero_workers(&sender_hub, "sender after StreamStop").await;

        let final_bytes = timeout(Duration::from_secs(3), async {
            while let Some(note) = viewer_hub.notifications.recv().await {
                if let HubNotification::UspStreamFinalBytes {
                    session_id,
                    rx_bytes,
                    tx_bytes,
                    ..
                } = note
                    && session_id == sid
                {
                    return (rx_bytes, tx_bytes);
                }
            }
            panic!("notifications closed before UspStreamFinalBytes for sid={sid}");
        })
        .await
        .expect("viewer must emit UspStreamFinalBytes after stream teardown");
        let diag_after = viewer_hub
            .client()
            .diagnostics()
            .await
            .expect("viewer diagnostics after stop");
        let stream_diag = diag_after
            .usp_streams
            .iter()
            .find(|s| s.role == "receiver" && s.session_id == sid)
            .expect("stopped receiver stream entry in diagnostics");
        assert_eq!(
            final_bytes,
            (stream_diag.rx_bytes, stream_diag.tx_bytes),
            "stopped CLI/backend final bytes must match final diagnostics registry counters"
        );
    }

    let viewer_traffic = viewer_hub
        .client()
        .traffic_summary()
        .await
        .expect("viewer traffic_summary");
    assert!(viewer_traffic.usp.total.sessions >= 2);
    assert!(viewer_traffic.usp.total.rx_bytes > 0);
    assert!(viewer_traffic.usp.total.direct_bytes > 0);
    assert_eq!(viewer_traffic.usp.total.relay_bytes, 0);
    assert!(
        viewer_traffic
            .usp
            .peers
            .iter()
            .any(|p| p.peer_id == sender_peer_id.as_str() && p.totals.rx_bytes > 0),
        "viewer per-peer traffic must attribute bytes to sender: {:?}",
        viewer_traffic.usp.peers
    );
    let viewer_diag = viewer_hub
        .client()
        .diagnostics()
        .await
        .expect("viewer diagnostics");
    assert_eq!(viewer_diag.usp_traffic, viewer_traffic.usp);
    let sender_traffic = sender_hub
        .client()
        .traffic_summary()
        .await
        .expect("sender traffic_summary");
    assert!(sender_traffic.usp.total.tx_bytes > 0);
    assert!(sender_traffic.usp.total.direct_bytes > 0);

    // 3. Live permission revocation mid-stream tears down sender & notifies viewer immediately.
    let sid_revoke = viewer_hub
        .client()
        .start_usp_stream(
            Some(sender_peer_id.clone()),
            UspStreamRequest {
                request_id: 3,
                mode: UspStreamMode::SharpDesktop,
                max_width: 320,
                target_fps: 30,
                display_index: 0,
                enable_audio: false,
            },
        )
        .await
        .expect("start stream before revocation");
    let _ = wait_for_frames(&mut viewer_hub, sid_revoke, 2).await;

    sender_hub
        .client()
        .send(HubCommand::SetPermissionPolicy {
            policy: PermissionPolicy {
                screenshot: false,
                ..PermissionPolicy::default()
            },
        })
        .unwrap();

    let revoked_notice = timeout(Duration::from_secs(3), async {
        while let Some(note) = viewer_hub.notifications.recv().await {
            if let HubNotification::UspStreamStopped {
                session_id,
                reason,
                is_error,
                ..
            } = note
                && session_id == sid_revoke
            {
                return (reason, is_error);
            }
        }
        panic!("notifications closed before revocation stop");
    })
    .await
    .expect("viewer must observe UspStreamStopped on live permission revocation");
    assert!(
        revoked_notice.0.contains("permission_revoked"),
        "expected permission_revoked reason, got: {}",
        revoked_notice.0
    );
    assert!(revoked_notice.1);
    wait_for_zero_workers(&viewer_hub, "viewer after revocation").await;
    wait_for_zero_workers(&sender_hub, "sender after revocation").await;

    // 4. Re-enable permission, verify legacy CaptureScreen PNG RPC still works 100% intact.
    sender_hub
        .client()
        .send(HubCommand::SetPermissionPolicy {
            policy: PermissionPolicy {
                screenshot: true,
                ..PermissionPolicy::default()
            },
        })
        .unwrap();
    tokio::time::sleep(Duration::from_millis(40)).await;

    let png_cap = viewer_hub
        .client()
        .capture_remote_screen(
            sender_peer_id.clone(),
            ScreenCaptureRequest {
                request_id: 0,
                region: None,
                max_width: Some(320),
                format: ImageFormat::Png,
            },
        )
        .await
        .expect("legacy PNG CaptureScreen must remain 100% intact");
    assert_eq!(png_cap.mime_type, "image/png");
    assert!(!png_cap.bytes.is_empty());

    // 5. Disconnect while streaming cleans up both peers with zero leaked workers.
    let sid_disc = viewer_hub
        .client()
        .start_usp_stream(
            Some(sender_peer_id.clone()),
            UspStreamRequest {
                request_id: 4,
                mode: UspStreamMode::SharpDesktop,
                max_width: 320,
                target_fps: 30,
                display_index: 0,
                enable_audio: false,
            },
        )
        .await
        .expect("start stream before disconnect");
    let _ = wait_for_frames(&mut viewer_hub, sid_disc, 2).await;

    viewer_hub
        .client()
        .send(HubCommand::RemovePeer {
            device_id: sender_peer_id,
        })
        .unwrap();
    wait_for_zero_workers(&viewer_hub, "viewer after disconnect").await;
    wait_for_zero_workers(&sender_hub, "sender after disconnect").await;

    // 6. Local encrypted UDP loopback self-test (`target = None`).
    let local_sid = viewer_hub
        .client()
        .start_usp_stream(
            None,
            UspStreamRequest {
                request_id: 5,
                mode: UspStreamMode::HybridAdaptive,
                max_width: 320,
                target_fps: 30,
                display_index: 0,
                enable_audio: false,
            },
        )
        .await
        .expect("start local loopback USP stream");
    let (local_frames, local_last) = wait_for_frames(&mut viewer_hub, local_sid, 3).await;
    assert!(local_frames >= 3);
    assert!(local_last.source.is_none());
    viewer_hub
        .client()
        .stop_usp_stream(Some(local_sid), Some("loopback done".to_owned()))
        .unwrap();
    wait_for_zero_workers(&viewer_hub, "viewer after local loopback stop").await;

    let _ = viewer_hub.shutdown().await;
    let _ = sender_hub.shutdown().await;
    let _ = std::fs::remove_dir_all(&base);
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn usp_stream_enforces_peer_access_policy_and_supports_platform_capture_bridge() {
    let base = std::env::temp_dir().join(format!(
        "unbezel-usp-policy-e2e-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos())
    ));
    std::fs::create_dir_all(&base).unwrap();

    let viewer_dev = make_dev("viewer-peer", Platform::MacOs);
    let sender_dev = make_dev("sender-peer", Platform::MacOs);
    let viewer_id = NodeIdentity::generate("viewer-peer").unwrap();
    let sender_id = NodeIdentity::generate("sender-peer").unwrap();

    let sender_node = QuicNode::bind(
        SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
        sender_dev.clone(),
        sender_id.clone(),
        TrustStore::allow_pairing_tofu(),
        QuicConfig::default(),
    )
    .unwrap();
    let viewer_node = QuicNode::bind(
        SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
        viewer_dev.clone(),
        viewer_id.clone(),
        TrustStore::allow_pairing_tofu(),
        QuicConfig::default(),
    )
    .unwrap();

    let (viewer_sess, sender_sess) = tokio::join!(
        viewer_node.connect(sender_node.local_addr().unwrap()),
        sender_node.accept()
    );
    let viewer_sess = viewer_sess.unwrap();
    let sender_sess = sender_sess.unwrap().unwrap();

    let (_v_mock, v_bundle) = MockPlatform::create();
    let (_s_mock, s_bundle) = MockPlatform::create();
    let (v_svcs, v_rx) = split_platform_bundle(v_bundle).unwrap();
    let (s_svcs, s_rx) = split_platform_bundle(s_bundle).unwrap();

    let mut viewer_cfg = HubConfig::new(Edge::Right, base.join("v"));
    viewer_cfg.poll_local_clipboard = false;
    viewer_cfg.local_fingerprint = viewer_id.fingerprint().short_code();
    let mut viewer_hub = DeskHubRuntime::spawn(viewer_dev, v_svcs, v_rx, viewer_cfg).unwrap();

    // Sender enables local screenshot globally, uses PlatformScreenCapture bridge (MockPlatform PNG->BGRA).
    let mut sender_cfg = HubConfig::new(Edge::Left, base.join("s"));
    sender_cfg.poll_local_clipboard = false;
    sender_cfg.allow_agent = true;
    sender_cfg.permission_policy.screenshot = true;
    sender_cfg.local_fingerprint = sender_id.fingerprint().short_code();
    sender_cfg.usp_capture_mode = UspCaptureMode::PlatformScreenCapture;
    let sender_hub = DeskHubRuntime::spawn(sender_dev, s_svcs, s_rx, sender_cfg).unwrap();

    // Restrict `viewer-peer` to CircleMember (which must NOT have remote screen viewing!).
    sender_hub
        .client()
        .set_peer_policy(
            DeviceId::new("viewer-peer"),
            unbezel_proto::PeerAccessPolicy::for_relation(
                unbezel_proto::PeerRelation::CircleMember,
            ),
        )
        .unwrap();

    viewer_hub
        .client()
        .send(HubCommand::AddPeer {
            session: viewer_sess,
            preferred_edge: Some(Edge::Right),
            origin_mm: None,
        })
        .unwrap();
    sender_hub
        .client()
        .send(HubCommand::AddPeer {
            session: sender_sess,
            preferred_edge: Some(Edge::Left),
            origin_mm: None,
        })
        .unwrap();
    tokio::time::sleep(Duration::from_millis(80)).await;

    let sender_peer_id = DeviceId::new("sender-peer");

    // CircleMember peer MUST be denied even though global screenshot=true!
    let err = viewer_hub
        .client()
        .start_usp_stream(
            Some(sender_peer_id.clone()),
            UspStreamRequest {
                request_id: 10,
                mode: UspStreamMode::SharpDesktop,
                max_width: 320,
                target_fps: 20,
                display_index: 0,
                enable_audio: false,
            },
        )
        .await
        .expect_err("CircleMember peer must be rejected from USP streaming");
    assert!(err.contains("user_denied"), "unexpected error: {err}");

    // Upgrading peer relation to Personal permits streaming via PlatformScreenCapture bridge.
    sender_hub
        .client()
        .set_peer_policy(
            DeviceId::new("viewer-peer"),
            unbezel_proto::PeerAccessPolicy::for_relation(unbezel_proto::PeerRelation::Personal),
        )
        .unwrap();
    tokio::time::sleep(Duration::from_millis(40)).await;

    let sid = viewer_hub
        .client()
        .start_usp_stream(
            Some(sender_peer_id),
            UspStreamRequest {
                request_id: 11,
                mode: UspStreamMode::SharpDesktop,
                max_width: 320,
                target_fps: 20,
                display_index: 0,
                enable_audio: false,
            },
        )
        .await
        .expect("Personal peer stream via PlatformScreenCapture bridge");
    // MockPlatform produces a static identical image every tick: USP sends the initial full frame
    // and then suppresses identical frames (0 wire bytes) while emitting periodic telemetry!
    let (frames, _) = wait_for_frames(&mut viewer_hub, sid, 1).await;
    assert_eq!(frames, 1);

    let telemetry = timeout(Duration::from_secs(2), async {
        while let Some(note) = viewer_hub.notifications.recv().await {
            if let HubNotification::UspStreamTelemetry { telemetry, .. } = note
                && telemetry.session_id == sid
            {
                return telemetry;
            }
        }
        panic!("notifications closed before idle telemetry");
    })
    .await
    .expect("periodic telemetry must arrive during static-idle periods");
    assert_eq!(telemetry.mode_label, "锐利办公");

    viewer_hub
        .client()
        .stop_usp_stream(Some(sid), None)
        .unwrap();
    wait_for_zero_workers(&viewer_hub, "viewer after bridge stop").await;
    wait_for_zero_workers(&sender_hub, "sender after bridge stop").await;

    let _ = viewer_hub.shutdown().await;
    let _ = sender_hub.shutdown().await;
    let _ = std::fs::remove_dir_all(&base);
}

#[tokio::test]
async fn usp_stream_rejects_legacy_peer_without_probe_without_dropping_quic() {
    let base = std::env::temp_dir().join(format!(
        "unbezel-usp-legacy-e2e-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos())
    ));
    std::fs::create_dir_all(&base).unwrap();

    let viewer_dev = make_dev("modern-viewer", Platform::MacOs);
    let legacy_dev = make_dev("legacy-peer", Platform::Windows);
    let viewer_id = NodeIdentity::generate("modern-viewer").unwrap();
    let legacy_id = NodeIdentity::generate("legacy-peer").unwrap();

    let legacy_node = QuicNode::bind(
        SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
        legacy_dev.clone(),
        legacy_id,
        TrustStore::allow_pairing_tofu(),
        QuicConfig::default(),
    )
    .unwrap();
    let viewer_node = QuicNode::bind(
        SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
        viewer_dev.clone(),
        viewer_id.clone(),
        TrustStore::allow_pairing_tofu(),
        QuicConfig::default(),
    )
    .unwrap();

    let (viewer_sess, legacy_sess) = tokio::join!(
        viewer_node.connect(legacy_node.local_addr().unwrap()),
        legacy_node.accept()
    );
    let viewer_sess = viewer_sess.unwrap();
    let legacy_sess = legacy_sess.unwrap().unwrap();

    // Simulate a legacy v3 peer that ignores unknown TableSyncRequest probes and never advertises
    // USP capability; if a modern hub ever sent `StreamOffer` to it, decoding would fail.
    let legacy_task = tokio::spawn(async move {
        let mut saw_stream_offer = false;
        while let Ok(Some(msg)) = legacy_sess.recv_control().await {
            if matches!(msg, unbezel_proto::ControlMessage::StreamOffer { .. }) {
                saw_stream_offer = true;
                break;
            }
            if let unbezel_proto::ControlMessage::Heartbeat { sent_at_ms } = msg {
                let _ = legacy_sess
                    .send_control(&unbezel_proto::ControlMessage::HeartbeatAck { sent_at_ms })
                    .await;
            }
        }
        saw_stream_offer
    });

    let (_v_mock, v_bundle) = MockPlatform::create();
    let (v_svcs, v_rx) = split_platform_bundle(v_bundle).unwrap();
    let mut viewer_cfg = HubConfig::new(Edge::Right, base.join("v"));
    viewer_cfg.poll_local_clipboard = false;
    viewer_cfg.local_fingerprint = viewer_id.fingerprint().short_code();
    let viewer_hub = DeskHubRuntime::spawn(viewer_dev, v_svcs, v_rx, viewer_cfg).unwrap();

    viewer_hub
        .client()
        .send(HubCommand::AddPeer {
            session: viewer_sess,
            preferred_edge: Some(Edge::Right),
            origin_mm: None,
        })
        .unwrap();
    tokio::time::sleep(Duration::from_millis(80)).await;

    let err = viewer_hub
        .client()
        .start_usp_stream(
            Some(DeviceId::new("legacy-peer")),
            UspStreamRequest {
                request_id: 99,
                mode: UspStreamMode::HybridAdaptive,
                max_width: 320,
                target_fps: 30,
                display_index: 0,
                enable_audio: false,
            },
        )
        .await
        .expect_err("legacy peer without USP probe must fail gracefully");
    assert!(
        err.contains("platform_unsupported"),
        "expected platform_unsupported error, got: {err}"
    );

    // QUIC session must stay connected!
    let peers = viewer_hub.client().list_peers().await.unwrap();
    assert_eq!(peers.len(), 1);
    assert!(peers[0].connected);

    let _ = viewer_hub.shutdown().await;
    let saw_offer = timeout(Duration::from_secs(2), legacy_task)
        .await
        .expect("legacy task exits on hub shutdown")
        .unwrap();
    assert!(
        !saw_offer,
        "modern hub must NEVER send StreamOffer to an older peer that did not advertise USP support"
    );
    let _ = std::fs::remove_dir_all(&base);
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn usp_phase2_cursor_plane_5ms_audio_mute_and_host_one_click_disconnect() {
    let base = std::env::temp_dir().join(format!(
        "unbezel-usp-phase2-e2e-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos())
    ));
    let viewer_inbox = base.join("viewer-inbox");
    let sender_inbox = base.join("sender-inbox");
    std::fs::create_dir_all(&viewer_inbox).unwrap();
    std::fs::create_dir_all(&sender_inbox).unwrap();

    let viewer_dev = make_dev("mac-phase2-viewer", Platform::MacOs);
    let sender_dev = make_dev("win-phase2-host", Platform::Windows);
    let viewer_id = NodeIdentity::generate("mac-phase2-viewer").unwrap();
    let sender_id = NodeIdentity::generate("win-phase2-host").unwrap();

    let sender_node = QuicNode::bind(
        SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
        sender_dev.clone(),
        sender_id.clone(),
        TrustStore::allow_pairing_tofu(),
        QuicConfig::default(),
    )
    .unwrap();
    let viewer_node = QuicNode::bind(
        SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
        viewer_dev.clone(),
        viewer_id.clone(),
        TrustStore::allow_pairing_tofu(),
        QuicConfig::default(),
    )
    .unwrap();

    let (viewer_sess, sender_sess) = tokio::join!(
        viewer_node.connect(sender_node.local_addr().unwrap()),
        sender_node.accept()
    );
    let viewer_sess = viewer_sess.expect("viewer connect");
    let sender_sess = sender_sess.expect("sender accept").expect("some session");

    let (v_mock, v_bundle) = MockPlatform::create();
    let (s_mock, s_bundle) = MockPlatform::create();
    let (v_svcs, v_rx) = split_platform_bundle(v_bundle).unwrap();
    let (s_svcs, s_rx) = split_platform_bundle(s_bundle).unwrap();

    let mut viewer_cfg = HubConfig::new(Edge::Right, viewer_inbox);
    viewer_cfg.poll_local_clipboard = false;
    viewer_cfg.local_fingerprint = viewer_id.fingerprint().short_code();
    viewer_cfg.usp_capture_mode = UspCaptureMode::Synthetic;
    let mut viewer_hub =
        DeskHubRuntime::spawn(viewer_dev.clone(), v_svcs, v_rx, viewer_cfg).unwrap();

    let mut sender_cfg = HubConfig::new(Edge::Left, sender_inbox);
    sender_cfg.poll_local_clipboard = false;
    sender_cfg.allow_agent = true;
    sender_cfg.permission_policy = PermissionPolicy {
        screenshot: true,
        ..PermissionPolicy::default()
    };
    sender_cfg.local_fingerprint = sender_id.fingerprint().short_code();
    sender_cfg.usp_capture_mode = UspCaptureMode::Synthetic;
    let mut sender_hub =
        DeskHubRuntime::spawn(sender_dev.clone(), s_svcs, s_rx, sender_cfg).unwrap();

    viewer_hub
        .client()
        .send(HubCommand::AddPeer {
            session: viewer_sess,
            preferred_edge: Some(Edge::Right),
            origin_mm: None,
        })
        .unwrap();
    sender_hub
        .client()
        .send(HubCommand::AddPeer {
            session: sender_sess,
            preferred_edge: Some(Edge::Left),
            origin_mm: None,
        })
        .unwrap();
    tokio::time::sleep(Duration::from_millis(80)).await;

    let sender_peer_id = DeviceId::new("win-phase2-host");
    let viewer_peer_id = DeviceId::new("mac-phase2-viewer");

    // 1. Start stream with 5 ms audio + decoupled hardware cursor plane enabled.
    let sid = viewer_hub
        .client()
        .start_usp_stream(
            Some(sender_peer_id.clone()),
            UspStreamRequest {
                request_id: 21,
                mode: UspStreamMode::HybridAdaptive,
                max_width: 320,
                target_fps: 30,
                display_index: 0,
                enable_audio: true,
            },
        )
        .await
        .expect("start Phase 2 USP stream with audio + cursor");
    assert!(sid > 0);

    // 2. Host observes `HostControlStateChanged(Some(...))` immediately when stream starts.
    let host_viewing = timeout(Duration::from_secs(3), async {
        while let Some(note) = sender_hub.notifications.recv().await {
            if let HubNotification::HostControlStateChanged(Some(status)) = note {
                return status;
            }
        }
        panic!("sender notifications closed before HostControlStateChanged(Some)");
    })
    .await
    .expect("host must receive HostControlStateChanged when streaming starts");
    assert_eq!(host_viewing.peer_id, viewer_peer_id.as_str());
    assert!(host_viewing.streaming);
    assert!(host_viewing.audio_streaming);
    assert!(!host_viewing.input_active);

    // 3. Viewer receives video frames, decoupled cursor shape + LRU-cached move updates, AND active audio telemetry.
    let mut saw_frames = 0usize;
    let mut cached_cursor_shape_ids: HashSet<u64> = HashSet::new();
    let mut saw_visible_lru_moves = 0usize;
    let mut saw_audio_telemetry = false;
    let phase2_rx = timeout(scaled_timeout(6), async {
        while let Some(note) = viewer_hub.notifications.recv().await {
            match note {
                HubNotification::UspStreamFrame(frame) if frame.session_id == sid => {
                    saw_frames += 1;
                    if frame.telemetry.audio_active && frame.telemetry.audio_frames_rx > 0 {
                        saw_audio_telemetry = true;
                    }
                }
                HubNotification::UspStreamCursor(cur) if cur.session_id == sid => {
                    assert_ne!(cur.shape_id, 0);
                    if let Some(shape) = cur.shape {
                        assert!(shape.width > 0 && shape.height > 0);
                        assert_eq!(
                            shape.rgba.len(),
                            usize::from(shape.width) * usize::from(shape.height) * 4
                        );
                        cached_cursor_shape_ids.insert(cur.shape_id);
                    } else {
                        assert!(
                            cur.visible,
                            "synthetic move update must report cursor visible"
                        );
                        if !cached_cursor_shape_ids.is_empty() {
                            assert!(
                                cached_cursor_shape_ids.contains(&cur.shape_id),
                                "16-byte CursorMove shape_id {} must reference a wire shape_id cached from CursorShape ({:?})",
                                cur.shape_id,
                                cached_cursor_shape_ids
                            );
                            saw_visible_lru_moves += 1;
                        }
                    }
                }
                HubNotification::UspStreamTelemetry { telemetry, .. }
                    if telemetry.session_id == sid
                        && telemetry.audio_active
                        && telemetry.audio_frames_rx > 0 =>
                {
                    saw_audio_telemetry = true;
                }
                _ => {}
            }
            if saw_frames >= 2
                && !cached_cursor_shape_ids.is_empty()
                && saw_visible_lru_moves >= 2
                && saw_audio_telemetry
            {
                return;
            }
        }
        panic!("viewer notifications closed before Phase 2 cursor/audio delivery completed");
    })
    .await;
    assert!(
        phase2_rx.is_ok(),
        "expected frames={saw_frames}, cursor_shapes={cached_cursor_shape_ids:?}, lru_moves={saw_visible_lru_moves}, audio={saw_audio_telemetry}"
    );

    // 4. Instant 0 ms viewer-side audio mute & unmute MUST NOT restart or interrupt the stream.
    viewer_hub
        .client()
        .set_usp_audio_muted(Some(sid), true)
        .unwrap();
    let _ = wait_for_frames(&mut viewer_hub, sid, 1).await;
    viewer_hub
        .client()
        .set_usp_audio_muted(Some(sid), false)
        .unwrap();
    let _ = wait_for_frames(&mut viewer_hub, sid, 1).await;

    // 5. Viewer engages real-time remote control -> host banner upgrades to `input_active: true`.
    viewer_hub
        .client()
        .set_remote_window_control(Some(sender_peer_id.clone()), true)
        .unwrap();
    viewer_hub
        .client()
        .remote_window_pointer_move(sender_peer_id.clone(), 180.0, 120.0)
        .unwrap();

    let host_controlling = timeout(Duration::from_secs(3), async {
        while let Some(note) = sender_hub.notifications.recv().await {
            if let HubNotification::HostControlStateChanged(Some(status)) = note
                && status.input_active
            {
                return status;
            }
        }
        panic!("sender notifications closed before input_active=true");
    })
    .await
    .expect("host banner must transition to input_active=true when remote input arrives");
    assert!(host_controlling.streaming);
    assert!(host_controlling.audio_streaming);
    assert!(host_controlling.input_active);

    // 6. Host clicks one-click `断开控制` -> stops outgoing stream, clears host banner, notifies viewer.
    sender_hub
        .client()
        .disconnect_remote_controller(Some(viewer_peer_id))
        .unwrap();

    let host_cleared = timeout(Duration::from_secs(3), async {
        while let Some(note) = sender_hub.notifications.recv().await {
            if matches!(note, HubNotification::HostControlStateChanged(None)) {
                return true;
            }
        }
        false
    })
    .await
    .unwrap_or(false);
    assert!(
        host_cleared,
        "host must emit HostControlStateChanged(None) after one-click disconnect"
    );

    let (viewer_stopped, saw_host_busy) = timeout(Duration::from_secs(3), async {
        let mut stopped = None;
        let mut saw_busy = false;
        while let Some(note) = viewer_hub.notifications.recv().await {
            match note {
                HubNotification::UspStreamStopped {
                    session_id,
                    reason,
                    is_error,
                    ..
                } if session_id == sid => {
                    stopped = Some((reason, is_error));
                }
                HubNotification::ControlBusy { target, holder, .. }
                    if target == sender_peer_id && holder == sender_peer_id =>
                {
                    saw_busy = true;
                }
                _ => {}
            }
            if saw_busy && let Some(s) = stopped {
                return (s, true);
            }
        }
        panic!("viewer notifications closed before host-initiated stop + ControlBusy");
    })
    .await
    .expect("viewer must receive UspStreamStopped + ControlBusy after host one-click disconnect");
    assert!(
        viewer_stopped.0.contains("stopped_by_host"),
        "expected stopped_by_host reason, got: {}",
        viewer_stopped.0
    );
    assert!(viewer_stopped.1);
    assert!(saw_host_busy);
    assert!(
        !v_mock.is_keyboard_passthrough(),
        "viewer OS keyboard passthrough must be released immediately after host disconnect"
    );

    // 7. In-flight or late remote pointer warps / clicks arriving right after host disconnect
    //    MUST NOT move the host's cursor, click, or re-acquire the control lease.
    let actions_after_disconnect = s_mock.injected_actions().len();
    viewer_hub
        .client()
        .remote_window_pointer_move(sender_peer_id.clone(), 310.0, 220.0)
        .unwrap();
    viewer_hub
        .client()
        .remote_window_mouse_button(
            sender_peer_id.clone(),
            310.0,
            220.0,
            unbezel_proto::MouseButton::Left,
            unbezel_proto::ButtonState::Down,
        )
        .unwrap();
    tokio::time::sleep(Duration::from_millis(120)).await;
    assert_eq!(
        s_mock.injected_actions().len(),
        actions_after_disconnect,
        "host must drop remote pointer warps and clicks during disconnect cooldown: {:?}",
        &s_mock.injected_actions()[actions_after_disconnect..]
    );
    while let Ok(note) = sender_hub.notifications.try_recv() {
        assert!(
            !matches!(note, HubNotification::HostControlStateChanged(Some(_))),
            "stray post-disconnect input must not re-acquire host control state: {note:?}"
        );
    }

    wait_for_zero_workers(&viewer_hub, "viewer after host one-click disconnect").await;
    wait_for_zero_workers(&sender_hub, "sender after host one-click disconnect").await;

    // 8. An explicit reconnect (new USP StreamOffer) lifts the cooldown immediately so deliberate
    //    re-entry works without waiting for the 1.8 s grace window.
    let sid2 = viewer_hub
        .client()
        .start_usp_stream(
            Some(sender_peer_id.clone()),
            UspStreamRequest {
                request_id: 22,
                mode: UspStreamMode::HybridAdaptive,
                max_width: 320,
                target_fps: 30,
                display_index: 0,
                enable_audio: false,
            },
        )
        .await
        .expect("explicit reconnect after host disconnect must succeed immediately");
    assert!(sid2 > 0);
    viewer_hub
        .client()
        .remote_window_pointer_move(sender_peer_id, 240.0, 160.0)
        .unwrap();
    let host_reacquired = timeout(Duration::from_secs(3), async {
        while let Some(note) = sender_hub.notifications.recv().await {
            if let HubNotification::HostControlStateChanged(Some(status)) = note
                && status.input_active
            {
                return true;
            }
        }
        false
    })
    .await
    .unwrap_or(false);
    assert!(
        host_reacquired,
        "explicit reconnect after host disconnect must restore remote control immediately"
    );
    viewer_hub
        .client()
        .stop_usp_stream(Some(sid2), None)
        .unwrap();
    wait_for_zero_workers(&viewer_hub, "viewer after reconnect cleanup").await;
    wait_for_zero_workers(&sender_hub, "sender after reconnect cleanup").await;

    let _ = viewer_hub.shutdown().await;
    let _ = sender_hub.shutdown().await;
    let _ = std::fs::remove_dir_all(&base);
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn concurrent_multi_peer_usp_viewer_streams_isolate_mute_keep_warm_stop_and_disconnect() {
    let base = std::env::temp_dir().join(format!(
        "unbezel-usp-multi-viewer-e2e-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos())
    ));
    let viewer_inbox = base.join("viewer");
    let sender_c_inbox = base.join("sender-c");
    let sender_d_inbox = base.join("sender-d");
    std::fs::create_dir_all(&viewer_inbox).unwrap();
    std::fs::create_dir_all(&sender_c_inbox).unwrap();
    std::fs::create_dir_all(&sender_d_inbox).unwrap();

    let viewer_dev = make_dev("win-dual-viewer", Platform::Windows);
    let sender_c_dev = make_dev("mac-peer-c", Platform::MacOs);
    let sender_d_dev = make_dev("linux-peer-d", Platform::Linux);
    let viewer_id = NodeIdentity::generate("win-dual-viewer").unwrap();
    let sender_c_id = NodeIdentity::generate("mac-peer-c").unwrap();
    let sender_d_id = NodeIdentity::generate("linux-peer-d").unwrap();

    let viewer_node = QuicNode::bind(
        SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
        viewer_dev.clone(),
        viewer_id.clone(),
        TrustStore::allow_pairing_tofu(),
        QuicConfig::default(),
    )
    .unwrap();
    let sender_c_node = QuicNode::bind(
        SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
        sender_c_dev.clone(),
        sender_c_id.clone(),
        TrustStore::allow_pairing_tofu(),
        QuicConfig::default(),
    )
    .unwrap();
    let sender_d_node = QuicNode::bind(
        SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
        sender_d_dev.clone(),
        sender_d_id.clone(),
        TrustStore::allow_pairing_tofu(),
        QuicConfig::default(),
    )
    .unwrap();

    let ((vc_sess, cv_sess), (vd_sess, dv_sess)) = tokio::join!(
        async {
            let (a, b) = tokio::join!(
                viewer_node.connect(sender_c_node.local_addr().unwrap()),
                sender_c_node.accept()
            );
            (a.unwrap(), b.unwrap().unwrap())
        },
        async {
            let (a, b) = tokio::join!(
                viewer_node.connect(sender_d_node.local_addr().unwrap()),
                sender_d_node.accept()
            );
            (a.unwrap(), b.unwrap().unwrap())
        }
    );

    let (_vm, vb) = MockPlatform::create();
    let (_cm, cb) = MockPlatform::create();
    let (_dm, db) = MockPlatform::create();
    let (v_svcs, v_rx) = split_platform_bundle(vb).unwrap();
    let (c_svcs, c_rx) = split_platform_bundle(cb).unwrap();
    let (d_svcs, d_rx) = split_platform_bundle(db).unwrap();

    let mut viewer_cfg = HubConfig::new(Edge::Right, viewer_inbox);
    viewer_cfg.poll_local_clipboard = false;
    viewer_cfg.local_fingerprint = viewer_id.fingerprint().short_code();
    viewer_cfg.usp_capture_mode = UspCaptureMode::Synthetic;
    let mut viewer_hub = DeskHubRuntime::spawn(viewer_dev, v_svcs, v_rx, viewer_cfg).unwrap();

    let make_sender_cfg = |edge, inbox, fp| {
        let mut cfg = HubConfig::new(edge, inbox);
        cfg.poll_local_clipboard = false;
        cfg.allow_agent = true;
        cfg.permission_policy.screenshot = true;
        cfg.local_fingerprint = fp;
        cfg.usp_capture_mode = UspCaptureMode::Synthetic;
        cfg
    };
    let sender_c_hub = DeskHubRuntime::spawn(
        sender_c_dev,
        c_svcs,
        c_rx,
        make_sender_cfg(Edge::Left, sender_c_inbox, sender_c_id.fingerprint().short_code()),
    )
    .unwrap();
    let sender_d_hub = DeskHubRuntime::spawn(
        sender_d_dev,
        d_svcs,
        d_rx,
        make_sender_cfg(Edge::Right, sender_d_inbox, sender_d_id.fingerprint().short_code()),
    )
    .unwrap();

    viewer_hub
        .client()
        .send(HubCommand::AddPeer {
            session: vc_sess,
            preferred_edge: Some(Edge::Right),
            origin_mm: None,
        })
        .unwrap();
    viewer_hub
        .client()
        .send(HubCommand::AddPeer {
            session: vd_sess,
            preferred_edge: Some(Edge::Left),
            origin_mm: None,
        })
        .unwrap();
    sender_c_hub
        .client()
        .send(HubCommand::AddPeer {
            session: cv_sess,
            preferred_edge: Some(Edge::Left),
            origin_mm: None,
        })
        .unwrap();
    sender_d_hub
        .client()
        .send(HubCommand::AddPeer {
            session: dv_sess,
            preferred_edge: Some(Edge::Right),
            origin_mm: None,
        })
        .unwrap();
    tokio::time::sleep(Duration::from_millis(120)).await;

    let peer_c = DeviceId::new("mac-peer-c");
    let peer_d = DeviceId::new("linux-peer-d");

    // 1. Start concurrent USP viewer streams to BOTH Peer C and Peer D.
    let viewer_client = viewer_hub.client();
    let (sid_c, sid_d) = tokio::join!(
        viewer_client.start_usp_stream(
            Some(peer_c.clone()),
            UspStreamRequest {
                request_id: 101,
                mode: UspStreamMode::SharpDesktop,
                max_width: 320,
                target_fps: 30,
                display_index: 0,
                enable_audio: true,
            },
        ),
        viewer_client.start_usp_stream(
            Some(peer_d.clone()),
            UspStreamRequest {
                request_id: 102,
                mode: UspStreamMode::SharpDesktop,
                max_width: 320,
                target_fps: 30,
                display_index: 0,
                enable_audio: true,
            },
        )
    );
    let sid_c = sid_c.expect("Peer C stream must start");
    let sid_d = sid_d.expect("Peer D stream must start concurrently");
    assert_ne!(sid_c, sid_d);

    // Wait until BOTH sessions deliver multiple live decoded frames concurrently.
    let mut frames_c = 0usize;
    let mut frames_d = 0usize;
    let both_live = timeout(scaled_timeout(6), async {
        while let Some(note) = viewer_hub.notifications.recv().await {
            if let HubNotification::UspStreamFrame(frame) = note {
                if frame.session_id == sid_c {
                    assert_eq!(frame.source.as_ref(), Some(&peer_c));
                    frames_c += 1;
                } else if frame.session_id == sid_d {
                    assert_eq!(frame.source.as_ref(), Some(&peer_d));
                    frames_d += 1;
                }
                if frames_c >= 3 && frames_d >= 3 {
                    return;
                }
            }
        }
    })
    .await;
    assert!(
        both_live.is_ok(),
        "both concurrent streams must deliver frames (c={frames_c}, d={frames_d})"
    );
    assert_eq!(viewer_hub.client().usp_active_workers().await.unwrap(), 2);

    // 2. Muting ONLY Peer C's session does not disturb Peer D.
    viewer_hub
        .client()
        .set_usp_audio_muted(Some(sid_c), true)
        .unwrap();
    let _ = wait_for_frames(&mut viewer_hub, sid_d, 2).await;

    // 3. Park Peer C with a short keep-warm timeout: ONLY Peer C expires while Peer D stays live!
    viewer_hub
        .client()
        .park_usp_stream_keep_warm(sid_c, 80)
        .unwrap();
    let expired_c = timeout(scaled_timeout(3), async {
        while let Some(note) = viewer_hub.notifications.recv().await {
            if let HubNotification::UspStreamStopped {
                session_id,
                target,
                reason,
                ..
            } = note
            {
                assert_ne!(
                    session_id, sid_d,
                    "expiring Peer C keep-warm must NEVER stop Peer D"
                );
                if session_id == sid_c {
                    assert_eq!(target.as_ref(), Some(&peer_c));
                    assert!(reason.contains("keep-warm"), "unexpected reason: {reason}");
                    return true;
                }
            }
        }
        false
    })
    .await
    .unwrap_or(false);
    assert!(expired_c, "expected Peer C keep-warm expiration notification");
    wait_for_zero_workers(&sender_c_hub, "sender C after keep-warm expiry").await;
    let _ = wait_for_frames(&mut viewer_hub, sid_d, 2).await;

    // 4. Re-start Peer C, then disconnect Peer C -> Peer D continues delivering frames!
    let sid_c2 = viewer_hub
        .client()
        .start_usp_stream(
            Some(peer_c.clone()),
            UspStreamRequest {
                request_id: 103,
                mode: UspStreamMode::SharpDesktop,
                max_width: 320,
                target_fps: 30,
                display_index: 0,
                enable_audio: false,
            },
        )
        .await
        .expect("re-start Peer C while Peer D is streaming");
    let _ = wait_for_frames(&mut viewer_hub, sid_c2, 2).await;

    viewer_hub
        .client()
        .send(HubCommand::RemovePeer { device_id: peer_c })
        .unwrap();
    wait_for_zero_workers(&sender_c_hub, "sender C after disconnect").await;
    let _ = wait_for_frames(&mut viewer_hub, sid_d, 3).await;
    wait_for_workers(&viewer_hub, 1, "viewer after disconnecting Peer C").await;

    // 5. Stop Peer D and verify zero leaked workers everywhere.
    viewer_hub
        .client()
        .stop_usp_stream(Some(sid_d), Some("done".to_owned()))
        .unwrap();
    wait_for_zero_workers(&viewer_hub, "viewer after stopping Peer D").await;
    wait_for_zero_workers(&sender_d_hub, "sender D after stop").await;

    let _ = viewer_hub.shutdown().await;
    let _ = sender_c_hub.shutdown().await;
    let _ = sender_d_hub.shutdown().await;
    let _ = std::fs::remove_dir_all(&base);
}
