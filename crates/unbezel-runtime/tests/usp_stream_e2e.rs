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

async fn wait_for_zero_workers(hub: &DeskHubHandle, label: &str) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    loop {
        let count = hub.client().usp_active_workers().await.unwrap_or(0);
        if count == 0 {
            return;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "{label} still has {count} active USP workers after teardown"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

async fn wait_for_frames(
    hub: &mut DeskHubHandle,
    expected_session: u64,
    min_frames: usize,
) -> (usize, unbezel_runtime::UspDecodedFrame) {
    let mut seen = 0usize;
    let mut last_frame = None;
    let res = timeout(Duration::from_secs(6), async {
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

        // Stop cleanly via StreamStop and verify ZERO leaked workers on both hubs.
        viewer_hub
            .client()
            .stop_usp_stream(Some(sid), Some("test stop".to_owned()))
            .unwrap();
        wait_for_zero_workers(&viewer_hub, "viewer after StreamStop").await;
        wait_for_zero_workers(&sender_hub, "sender after StreamStop").await;
    }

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
