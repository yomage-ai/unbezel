//! End-to-end integration tests proving `DeskHubRuntime` USP live streaming over a real
//! in-process production `unbezel-relay` (`UBR3`) server:
//! 1. `HubPeerSnapshot.connection_path` & `via_relay()` in `PeerConnected` and `get_peers()`.
//! 2. Dynamic `HubCommand::UpdateRelayEndpoint(...)` updates live relay config without restart.
//! 3. Relayed peers default away from accidental physical-edge cursor crossing (`SlideScreen`).
//! 4. Strict screen-capture permission enforcement (`user_denied` + mid-stream revocation).
//! 5. Real `UBR3` `"media"` circuit streaming (`relay_active == true`) concurrent with remote input.
//! 6. Graceful `QuicDatagramFallback` over the existing relayed `PeerSession` (both symmetric and
//!    asymmetric `wan_relay_control` configs) with zero leaked USP workers.

use std::{
    net::{Ipv4Addr, SocketAddr},
    time::Duration,
};

use tempfile::TempDir;
use tokio::time::timeout;
use unbezel_platform::{MockPlatform, PlatformEvent, mock::InjectedAction};
use unbezel_proto::{
    AgentAction, AgentKeyboardAction, AgentPointerAction, DeviceCapabilities, DeviceId, DeviceInfo,
    DeviceRole, DisplaySpec, Edge, MouseButton, PermissionPolicy, Platform,
};
use unbezel_relay::{DynamicConfig, RelayServer, ServerConfig, TlsMode};
use unbezel_runtime::{
    DeskHubHandle, DeskHubRuntime, HubCommand, HubConfig, HubNotification, HubPeerSnapshot,
    UspCaptureMode, UspDecodedFrame, UspStreamMode, UspStreamRequest, personal::PersonalSpace,
    split_platform_bundle,
};
use unbezel_transport::{
    ConnectionPath, NodeIdentity, PeerSession, PersonalLink, QuicConfig, QuicNode,
    RelayControlEndpoint, TrustStore,
};

struct RelayTestDevice {
    dir: TempDir,
    node: QuicNode,
    space: PersonalSpace,
    trust: TrustStore,
}

impl RelayTestDevice {
    fn new(name: &str, platform: Platform) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let id = NodeIdentity::generate(name).unwrap();
        let info = DeviceInfo::new(
            DeviceId::new(name),
            name,
            platform,
            DeviceRole::Control,
            DisplaySpec::from_diagonal_inches(640, 360, 14.0, 1.0),
            DeviceCapabilities::desktop_full(),
        );
        let space = PersonalSpace::open(dir.path().join("space.json"), id.clone()).unwrap();
        let trust = TrustStore::allow_pairing_tofu();
        let config = QuicConfig {
            heartbeat_interval: Duration::from_millis(300),
            idle_timeout: Duration::from_secs(6),
            ..QuicConfig::app_listener()
        };
        let node = QuicNode::bind(
            SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
            info,
            id,
            trust.clone(),
            config,
        )
        .unwrap();
        Self {
            dir,
            node,
            space,
            trust,
        }
    }

    async fn pair_pair() -> [Self; 2] {
        let a = Self::new("mac-wan-viewer", Platform::MacOs);
        let b = Self::new("win-wan-sender", Platform::Windows);
        let (left, right) = tokio::join!(
            a.node
                .connect_personal(b.node.local_addr().unwrap(), PersonalLink::Pair),
            b.node.accept()
        );
        let (left, right) = (left.unwrap(), right.unwrap().unwrap());
        tokio::try_join!(a.admit(&left), b.admit(&right)).unwrap();
        left.close("retire LAN");
        right.close("retire LAN");
        a.node.close("LAN disabled");
        b.node.close("LAN disabled");
        a.trust
            .sync_approved_codes(a.space.devices().into_iter().map(|p| p.fingerprint));
        b.trust
            .sync_approved_codes(b.space.devices().into_iter().map(|p| p.fingerprint));
        [a, b]
    }

    async fn admit(&self, session: &PeerSession) -> Result<(), String> {
        self.space.admit(session, self.node.local_device()).await
    }

    fn spawn_hub(
        &self,
        edge: Edge,
        session: PeerSession,
        allow_agent: bool,
        policy: PermissionPolicy,
    ) -> (DeskHubHandle, MockPlatform) {
        let (mock, bundle) = MockPlatform::create();
        let (services, rx) = split_platform_bundle(bundle).unwrap();
        let mut cfg = HubConfig::new(edge, self.dir.path().to_owned());
        cfg.personal_space = Some(self.space.clone());
        cfg.poll_local_clipboard = false;
        cfg.allow_agent = allow_agent;
        cfg.permission_policy = policy;
        cfg.local_fingerprint = self.node.fingerprint().full_hex();
        cfg.usp_capture_mode = UspCaptureMode::Synthetic;
        let hub =
            DeskHubRuntime::spawn(self.node.local_device().clone(), services, rx, cfg).unwrap();
        hub.send(HubCommand::AddPeer {
            session,
            preferred_edge: Some(edge),
            origin_mm: None,
        })
        .unwrap();
        (hub, mock)
    }
}

async fn wait_for_peer_connected(
    hub: &mut DeskHubHandle,
    expected_id: &DeviceId,
) -> HubPeerSnapshot {
    timeout(Duration::from_secs(5), async {
        while let Some(note) = hub.notifications.recv().await {
            if let HubNotification::PeerConnected(snap) = note
                && snap.device.id == *expected_id
            {
                return snap;
            }
        }
        panic!("hub notification channel closed before PeerConnected");
    })
    .await
    .expect("timed out waiting for PeerConnected")
}

async fn wait_for_usp_frames(
    hub: &mut DeskHubHandle,
    expected_session: u64,
    min_frames: usize,
) -> (usize, UspDecodedFrame) {
    let mut seen = 0usize;
    let mut last_frame = None;
    let res = timeout(Duration::from_secs(8), async {
        while let Some(note) = hub.notifications.recv().await {
            if let HubNotification::UspStreamFrame(frame) = note
                && frame.session_id == expected_session
            {
                let expected_bytes = (frame.width as usize) * (frame.height as usize) * 4;
                assert_eq!(frame.rgba.len(), expected_bytes);
                assert!(
                    frame.rgba.iter().any(|&b| b != 0),
                    "decoded RGBA frame must contain non-zero pixel data"
                );
                assert_eq!(frame.telemetry.session_id, expected_session);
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

async fn wait_for_zero_workers(hub: &DeskHubHandle, label: &str) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(4);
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

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn wan_relay_ubr3_usp_streaming_permissions_input_and_quic_fallback() {
    timeout(Duration::from_secs(40), Box::pin(run_wan_relay_usp_e2e()))
        .await
        .expect("WAN relay USP e2e timed out");
}

#[allow(clippy::too_many_lines)]
async fn run_wan_relay_usp_e2e() {
    let token = "wan-usp-e2e-token-0123456789abcdef";
    let server = RelayServer::start(ServerConfig {
        udp_listen: SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
        public_host: Some("127.0.0.1".to_owned()),
        control_listen: SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
        metrics_listen: None,
        workers: 1,
        dynamic: DynamicConfig::default(),
        default_ttl_secs: 300,
        admin_token: None,
        account_tokens: vec![(1, token.to_owned())],
        tls: TlsMode::SelfSignedEphemeral {
            sans: vec!["127.0.0.1".to_owned(), "localhost".to_owned()],
        },
    })
    .await
    .unwrap();

    let endpoint = RelayControlEndpoint {
        control_addr: server.control_addr().to_string(),
        bearer_token: token.to_owned(),
        tls_sha256_pin: server.tls_sha256_hex().to_owned(),
    };

    let [viewer_dev, sender_dev] = RelayTestDevice::pair_pair().await;
    let ((viewer_sess, viewer_info), (sender_sess, sender_info)) = tokio::try_join!(
        viewer_dev.node.resume_via_public_relay(
            &endpoint,
            sender_dev.node.fingerprint(),
            Some(120),
            false,
            Duration::from_secs(10),
        ),
        sender_dev.node.resume_via_public_relay(
            &endpoint,
            viewer_dev.node.fingerprint(),
            Some(120),
            false,
            Duration::from_secs(10),
        ),
    )
    .unwrap();
    assert_eq!(viewer_info.circuit, sender_info.circuit);
    tokio::try_join!(
        viewer_dev.admit(&viewer_sess),
        sender_dev.admit(&sender_sess),
    )
    .unwrap();

    // Start sender with screenshot permission DISABLED to prove strict enforcement on relayed peers.
    let (mut viewer_hub, viewer_mock) =
        viewer_dev.spawn_hub(Edge::Right, viewer_sess, true, PermissionPolicy::default());
    let (sender_hub, sender_mock) =
        sender_dev.spawn_hub(Edge::Left, sender_sess, false, PermissionPolicy::default());

    let sender_id = DeviceId::new("win-wan-sender");
    let connected_snap = wait_for_peer_connected(&mut viewer_hub, &sender_id).await;
    assert!(connected_snap.via_relay());
    assert_eq!(
        connected_snap.connection_path,
        ConnectionPath::Relay {
            udp_addr: viewer_info.udp_addr,
            circuit_id: viewer_info.circuit.id,
        }
    );

    // Wait briefly for USP_STREAM_CAP_PROBE to exchange over the relayed control stream.
    tokio::time::sleep(Duration::from_millis(120)).await;

    let peers = viewer_hub.client().list_peers().await.unwrap();
    let queried_snap = peers
        .iter()
        .find(|p| p.device.id == sender_id)
        .expect("sender peer present in snapshot");
    assert!(queried_snap.via_relay());
    assert_eq!(queried_snap.connection_path, connected_snap.connection_path);

    // Relayed peers default to SlideScreen so a casual 1-step touch of the physical monitor edge
    // does NOT steal focus onto an absent remote screen.
    viewer_mock.emit_event(PlatformEvent::PointerMove {
        x_px: 639.0,
        y_px: 180.0,
        dx_px: 20.0,
        dy_px: 0.0,
        now_ms: 100,
    });
    tokio::time::sleep(Duration::from_millis(60)).await;
    let viewer_state = viewer_hub.client().local_state().await.unwrap();
    assert_eq!(
        viewer_state.focus.active_device,
        DeviceId::new("mac-wan-viewer"),
        "casual physical edge touch must not warp focus onto relayed peer"
    );

    // 1. Strict permission check on relayed peer: screenshot disabled -> user_denied.
    let denied = viewer_hub
        .client()
        .start_usp_stream(
            Some(sender_id.clone()),
            UspStreamRequest {
                request_id: 1,
                mode: UspStreamMode::SharpDesktop,
                max_width: 320,
                target_fps: 30,
                display_index: 0,
                enable_audio: false,
            },
        )
        .await
        .expect_err("relayed USP stream must be denied when screenshot permission is off");
    assert!(
        denied.contains("user_denied"),
        "expected user_denied, got: {denied}"
    );
    wait_for_zero_workers(&viewer_hub, "viewer after permission denial").await;
    wait_for_zero_workers(&sender_hub, "sender after permission denial").await;

    // 2. Enable screenshot + input on sender and push live relay control endpoint via UpdateRelayEndpoint.
    sender_hub
        .client()
        .send(HubCommand::SetAllowAgent { allow: true })
        .unwrap();
    sender_hub
        .client()
        .send(HubCommand::SetPermissionPolicy {
            policy: PermissionPolicy {
                screenshot: true,
                input: true,
                ..PermissionPolicy::default()
            },
        })
        .unwrap();
    viewer_hub
        .client()
        .update_relay_endpoint(Some(endpoint.clone()))
        .unwrap();
    sender_hub
        .client()
        .update_relay_endpoint(Some(endpoint.clone()))
        .unwrap();
    tokio::time::sleep(Duration::from_millis(60)).await;

    // 3. Stream synthetic USP frames over a real UBR3 `"media"` circuit on `RelayServer`!
    let sid_ubr3 = viewer_hub
        .client()
        .start_usp_stream(
            Some(sender_id.clone()),
            UspStreamRequest {
                request_id: 2,
                mode: UspStreamMode::SharpDesktop,
                max_width: 320,
                target_fps: 30,
                display_index: 0,
                enable_audio: false,
            },
        )
        .await
        .expect("relayed UBR3 USP stream should start cleanly");
    assert!(sid_ubr3 > 0);

    let (count_ubr3, last_ubr3) = wait_for_usp_frames(&mut viewer_hub, sid_ubr3, 3).await;
    assert!(count_ubr3 >= 3);
    assert!(
        last_ubr3.telemetry.relay_active,
        "expected relay_active == true on UBR3 media circuit, got: {:?}",
        last_ubr3.telemetry
    );
    assert!(!last_ubr3.telemetry.quic_fallback);
    assert_eq!(last_ubr3.telemetry.transport_label(), "Relay");

    // Verify remote pointer & keyboard actions continue working concurrently with UBR3 streaming!
    let click = viewer_hub
        .client()
        .exec_remote_action(
            sender_id.clone(),
            AgentAction::Pointer(AgentPointerAction::Click {
                x_px: 140.0,
                y_px: 90.0,
                button: MouseButton::Left,
                count: 1,
            }),
        )
        .await
        .unwrap();
    assert!(click.ok);
    let typing = viewer_hub
        .client()
        .exec_remote_action(
            sender_id.clone(),
            AgentAction::Keyboard(AgentKeyboardAction::TypeText {
                text: "ubr3-live-ok".to_owned(),
            }),
        )
        .await
        .unwrap();
    assert!(typing.ok);
    assert!(
        sender_mock
            .injected_actions()
            .contains(&InjectedAction::WarpAbsolute(140.0, 90.0))
    );

    // 4. Mid-stream permission revocation tears down the UBR3 stream immediately.
    sender_hub
        .client()
        .send(HubCommand::SetPermissionPolicy {
            policy: PermissionPolicy {
                screenshot: false,
                input: true,
                ..PermissionPolicy::default()
            },
        })
        .unwrap();
    let revoked_reason = timeout(Duration::from_secs(5), async {
        while let Some(note) = viewer_hub.notifications.recv().await {
            if let HubNotification::UspStreamStopped {
                session_id, reason, ..
            } = note
                && session_id == sid_ubr3
            {
                return reason;
            }
        }
        panic!("notifications closed before UspStreamStopped");
    })
    .await
    .expect("timed out waiting for permission revocation stop");
    assert!(
        revoked_reason.contains("permission_revoked"),
        "expected permission_revoked, got: {revoked_reason}"
    );
    wait_for_zero_workers(&viewer_hub, "viewer after UBR3 revoke").await;
    wait_for_zero_workers(&sender_hub, "sender after UBR3 revoke").await;

    // 5. Asymmetric fallback: viewer still has `Some(endpoint)` while sender clears `wan_relay_control`
    //    -> sender falls back to `QuicDatagramFallback`, viewer seamlessly switches to QUIC backup!
    sender_hub
        .client()
        .send(HubCommand::SetPermissionPolicy {
            policy: PermissionPolicy {
                screenshot: true,
                input: true,
                ..PermissionPolicy::default()
            },
        })
        .unwrap();
    sender_hub.client().update_relay_endpoint(None).unwrap();
    tokio::time::sleep(Duration::from_millis(60)).await;

    let sid_asym = viewer_hub
        .client()
        .start_usp_stream(
            Some(sender_id.clone()),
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
        .expect("asymmetric relay fallback to QUIC datagrams should succeed");
    let (count_asym, last_asym) = wait_for_usp_frames(&mut viewer_hub, sid_asym, 3).await;
    assert!(count_asym >= 3);
    assert!(
        last_asym.telemetry.quic_fallback,
        "expected quic_fallback == true on asymmetric fallback, got: {:?}",
        last_asym.telemetry
    );
    assert!(!last_asym.telemetry.relay_active);
    assert_eq!(last_asym.telemetry.transport_label(), "QUIC");

    viewer_hub
        .client()
        .stop_usp_stream(Some(sid_asym), Some("done asymmetric".to_owned()))
        .unwrap();
    wait_for_zero_workers(&viewer_hub, "viewer after asymmetric QUIC fallback").await;
    wait_for_zero_workers(&sender_hub, "sender after asymmetric QUIC fallback").await;

    // 6. Symmetric `wan_relay_control = None` fallback: viewer & sender both use `QuicDatagramFallback`
    //    over the existing relayed `PeerSession` (never raw UDP to relay IP) with input intact.
    viewer_hub.client().update_relay_endpoint(None).unwrap();
    tokio::time::sleep(Duration::from_millis(40)).await;

    let sid_quic = viewer_hub
        .client()
        .start_usp_stream(
            Some(sender_id.clone()),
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
        .expect("symmetric QUIC fallback over relayed session should succeed");
    let (count_quic, last_quic) = wait_for_usp_frames(&mut viewer_hub, sid_quic, 3).await;
    assert!(count_quic >= 3);
    assert!(last_quic.telemetry.quic_fallback);
    assert!(!last_quic.telemetry.relay_active);

    // Input remains responsive alongside QUIC fallback media on the same relayed PeerSession.
    let click2 = viewer_hub
        .client()
        .exec_remote_action(
            sender_id.clone(),
            AgentAction::Pointer(AgentPointerAction::Click {
                x_px: 200.0,
                y_px: 110.0,
                button: MouseButton::Left,
                count: 1,
            }),
        )
        .await
        .unwrap();
    assert!(click2.ok);

    viewer_hub
        .client()
        .stop_usp_stream(Some(sid_quic), Some("done quic fallback".to_owned()))
        .unwrap();
    wait_for_zero_workers(&viewer_hub, "viewer after QUIC fallback").await;
    wait_for_zero_workers(&sender_hub, "sender after QUIC fallback").await;

    viewer_hub.shutdown().await.unwrap();
    sender_hub.shutdown().await.unwrap();

    // Verify RelayServer processed both the control circuit AND the dedicated UBR3 media circuit!
    let stats = server.shutdown().await;
    assert!(
        stats.total.grants_installed >= 2,
        "expected >= 2 relay grants (control + media), got: {stats:?}"
    );
    assert!(
        stats.total.bindings_completed >= 4,
        "expected >= 4 UBRC bindings (2 control + 2 media), got: {stats:?}"
    );
    assert!(stats.total.forwarded > 0, "expected forwarded relay packets");
}
