//! End-to-end integration tests proving `DeskHubRuntime` USP live streaming over a real
//! in-process production `unbezel-relay` (`UBR3`) server:
//! 1. `HubPeerSnapshot.connection_path` & `via_relay()` in `PeerConnected` and `get_peers()`.
//! 2. Dynamic `HubCommand::UpdateRelayEndpoint(...)` updates live relay config without restart.
//! 3. Relayed peers default away from accidental physical-edge cursor crossing (`SlideScreen`).
//! 4. Strict screen-capture permission enforcement (`user_denied` + mid-stream revocation).
//! 5. Real `UBR3` `"media"` circuit streaming (`relay_active == true`) concurrent with remote input.
//! 6. Graceful `QuicDatagramFallback` over the existing relayed `PeerSession` (both symmetric and
//!    asymmetric `wan_relay_control` configs) with zero leaked USP workers.
//! 7. Explicit `CrossingMode::Physical` override + `Physical ⇄ SlideScreen` handoff over Relay while
//!    keeping the safe `SlideScreen` default for unconfigured relayed peers.
//! 8. Native cross-screen `file_drag` and lazy `file_clipboard` (`PayloadKind::Files` + bulk fetch)
//!    over Relay even when `PeerAccessPolicy.shared_table == false` (`unbezel-app` personal policy).

use std::{
    net::{Ipv4Addr, SocketAddr},
    time::Duration,
};

use tempfile::TempDir;
use tokio::time::timeout;
use unbezel_platform::{MockPlatform, PlatformEvent, mock::InjectedAction};
use unbezel_proto::{
    AgentAction, AgentKeyboardAction, AgentPointerAction, DeviceCapabilities, DeviceId, DeviceInfo,
    DeviceRole, DisplaySpec, Edge, MouseButton, PayloadKind, PeerAccessPolicy, PeerRelation,
    PermissionPolicy, Platform,
};
use unbezel_relay::{DynamicConfig, RelayServer, ServerConfig, TlsMode};
use unbezel_runtime::{
    Alignment, CrossingMode, DeskHubHandle, DeskHubRuntime, HubCommand, HubConfig, HubNotification,
    HubPeerSnapshot, UspCaptureMode, UspDecodedFrame, UspStreamMode, UspStreamRequest,
    personal::PersonalSpace, split_platform_bundle,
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
        self.spawn_hub_with(edge, session, allow_agent, policy, |_| {})
    }

    fn spawn_hub_with(
        &self,
        edge: Edge,
        session: PeerSession,
        allow_agent: bool,
        policy: PermissionPolicy,
        customize: impl FnOnce(&mut HubConfig),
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
        customize(&mut cfg);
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
    assert!(
        queried_snap.physical_capable,
        "relayed desktop peer with input_control must report physical_capable == true"
    );
    assert_eq!(
        queried_snap.crossing_mode,
        CrossingMode::SlideScreen,
        "unconfigured relayed peer must still default to SlideScreen"
    );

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
    assert!(
        stats.total.forwarded > 0,
        "expected forwarded relay packets"
    );
}

async fn eventually_cond(label: &str, mut pred: impl FnMut() -> bool) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(6);
    while !pred() {
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for {label}"
        );
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn wan_relay_explicit_physical_crossing_and_personal_file_clipboard_and_drag() {
    timeout(
        Duration::from_secs(40),
        Box::pin(run_wan_relay_unify_features_e2e()),
    )
    .await
    .expect("WAN relay unified features e2e timed out");
}

#[allow(clippy::too_many_lines)]
async fn run_wan_relay_unify_features_e2e() {
    let token = "wan-unify-e2e-token-0123456789abcdef";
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
    let ((viewer_sess, _), (sender_sess, _)) = tokio::try_join!(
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
    tokio::try_join!(
        viewer_dev.admit(&viewer_sess),
        sender_dev.admit(&sender_sess),
    )
    .unwrap();

    let full_perms = PermissionPolicy::from_allow_agent(true);
    let (mut viewer_hub, viewer_mock) =
        viewer_dev.spawn_hub_with(Edge::Right, viewer_sess, true, full_perms.clone(), |cfg| {
            cfg.poll_local_clipboard = true;
            cfg.auto_materialize_clipboard_max_bytes = 256 * 1024;
        });
    let (mut sender_hub, sender_mock) =
        sender_dev.spawn_hub_with(Edge::Left, sender_sess, true, full_perms, |cfg| {
            cfg.poll_local_clipboard = true;
            cfg.auto_materialize_clipboard_max_bytes = 256 * 1024;
        });

    let viewer_id = DeviceId::new("mac-wan-viewer");
    let sender_id = DeviceId::new("win-wan-sender");
    let viewer_connected = wait_for_peer_connected(&mut viewer_hub, &sender_id).await;
    assert!(viewer_connected.via_relay());
    let sender_connected = wait_for_peer_connected(&mut sender_hub, &viewer_id).await;
    assert!(sender_connected.via_relay());

    // Apply `unbezel-app`'s exact personal-peer policy (`shared_table: false`) on both hubs.
    let personal_policy = PeerAccessPolicy {
        shared_table: false,
        ..PeerAccessPolicy::for_relation(PeerRelation::Personal)
    };
    viewer_hub
        .client()
        .set_peer_policy(sender_id.clone(), personal_policy.clone())
        .unwrap();
    sender_hub
        .client()
        .set_peer_policy(viewer_id.clone(), personal_policy.clone())
        .unwrap();

    // Place `win-wan-sender` on `mac-wan-viewer`'s Right edge and wait for PersonalSpace layout
    // projection to settle on BOTH hubs (`!layout_conflict` + matching seam edges).
    viewer_hub
        .send(HubCommand::PlacePeerRelative {
            device_id: sender_id.clone(),
            edge: Edge::Right,
            alignment: Alignment::Center,
        })
        .unwrap();
    timeout(Duration::from_secs(6), async {
        loop {
            let v_snap = viewer_hub.client().snapshot().await.unwrap();
            let s_snap = sender_hub.client().snapshot().await.unwrap();
            let v_ready = v_snap.peers.iter().any(|p| {
                p.device.id == sender_id
                    && p.connected
                    && !p.layout_conflict
                    && p.seam_edge == Some(Edge::Right)
                    && p.native_file_drag
            });
            let s_ready = s_snap.peers.iter().any(|p| {
                p.device.id == viewer_id
                    && p.connected
                    && !p.layout_conflict
                    && p.seam_edge == Some(Edge::Left)
                    && p.native_file_drag
            });
            if v_ready && s_ready {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("timed out waiting for relayed layout projection and native_file_drag");

    // Verify initial unconfigured WAN defaults: physical_capable + native_file_drag are true,
    // while crossing_mode safely defaults to SlideScreen and can_demote_to_physical is false.
    let initial_peers = viewer_hub.client().list_peers().await.unwrap();
    let queried_snap = initial_peers
        .iter()
        .find(|p| p.device.id == sender_id)
        .expect("sender peer present");
    assert!(queried_snap.via_relay());
    assert!(queried_snap.physical_capable);
    assert!(
        !queried_snap.can_demote_to_physical,
        "unconfigured WAN peer must not expose can_demote_to_physical"
    );
    assert!(
        queried_snap.native_file_drag,
        "signed personal peer over Relay must enable native_file_drag even with shared_table=false"
    );
    assert_eq!(queried_snap.crossing_mode, CrossingMode::SlideScreen);
    assert_eq!(
        queried_snap.configured_crossing_mode,
        CrossingMode::SlideScreen
    );

    // 1. Default SlideScreen prevents casual 1-step physical edge crossing (uses 200ms slide dwell).
    viewer_mock.emit_event(PlatformEvent::PointerMove {
        x_px: 639.0,
        y_px: 180.0,
        dx_px: 20.0,
        dy_px: 0.0,
        now_ms: 100_000,
    });
    assert_eq!(
        viewer_hub.client().snapshot().await.unwrap().active_focus,
        viewer_id,
        "unconfigured relayed peer must not warp physical focus on 1-step edge touch"
    );
    // Retract pointer from the edge so background periodic ticks cannot complete the 200ms slide dwell
    // under heavy CI runner CPU scheduling jitter.
    viewer_mock.emit_event(PlatformEvent::PointerMove {
        x_px: 320.0,
        y_px: 180.0,
        dx_px: -40.0,
        dy_px: 0.0,
        now_ms: 100_020,
    });
    let _ = viewer_hub.client().snapshot().await.unwrap();

    // 2. Explicitly configuring `CrossingMode::Physical` on the relayed desktop peer enables
    //    seamless physical edge crossing, `PromotePhysicalToSlide` ("拉入画面"),
    //    `DemoteTargetToPhysical` ("放回原屏"), and switching back to `SlideScreen`.
    viewer_hub
        .client()
        .set_peer_crossing_mode(sender_id.clone(), CrossingMode::Physical)
        .unwrap();
    let phys_snap = viewer_hub.client().snapshot().await.unwrap();
    let phys_peer = phys_snap
        .peers
        .iter()
        .find(|p| p.device.id == sender_id)
        .unwrap();
    assert_eq!(phys_peer.crossing_mode, CrossingMode::Physical);
    assert_eq!(phys_peer.configured_crossing_mode, CrossingMode::Physical);
    assert!(phys_peer.physical_capable);
    assert!(phys_peer.can_demote_to_physical);

    viewer_mock.emit_event(PlatformEvent::PointerMove {
        x_px: 639.0,
        y_px: 180.0,
        dx_px: 25.0,
        dy_px: 0.0,
        now_ms: 100_500,
    });
    timeout(Duration::from_secs(4), async {
        loop {
            let s = viewer_hub.client().snapshot().await.unwrap();
            if s.active_focus == sender_id && viewer_mock.is_capture_locked() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
    })
    .await
    .expect("physical edge crossing should enter relayed desktop peer once set to Physical");

    // Promote Physical -> SlideScreen ("拉入画面").
    viewer_hub
        .client()
        .promote_physical_to_slide(Some(Edge::Right))
        .unwrap();
    timeout(Duration::from_secs(4), async {
        loop {
            let s = viewer_hub.client().snapshot().await.unwrap();
            if s.active_focus == viewer_id
                && s.active_slide == Some((sender_id.clone(), Edge::Right))
            {
                let p = s.peers.iter().find(|p| p.device.id == sender_id).unwrap();
                assert!(p.physical_capable);
                assert!(p.can_demote_to_physical);
                break;
            }
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
    })
    .await
    .expect("PromotePhysicalToSlide should transition relayed peer into SlideScreen");

    // Demote SlideScreen -> Physical ("放回原屏").
    viewer_hub
        .client()
        .demote_target_to_physical(sender_id.clone())
        .unwrap();
    timeout(Duration::from_secs(4), async {
        loop {
            let s = viewer_hub.client().snapshot().await.unwrap();
            if s.active_focus == sender_id && s.active_slide.is_none() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
    })
    .await
    .expect("DemoteTargetToPhysical should return relayed peer to Physical focus");

    // Return focus locally and switch crossing mode back to SlideScreen.
    viewer_hub.send(HubCommand::FocusLocal).unwrap();
    viewer_hub
        .client()
        .set_peer_crossing_mode(sender_id.clone(), CrossingMode::SlideScreen)
        .unwrap();
    timeout(Duration::from_secs(4), async {
        loop {
            let s = viewer_hub.client().snapshot().await.unwrap();
            let p = s.peers.iter().find(|p| p.device.id == sender_id).unwrap();
            if s.active_focus == viewer_id && p.crossing_mode == CrossingMode::SlideScreen {
                assert!(!p.can_demote_to_physical);
                break;
            }
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
    })
    .await
    .expect("focus should return local and crossing_mode should switch back to SlideScreen");

    viewer_mock.emit_event(PlatformEvent::PointerMove {
        x_px: 639.0,
        y_px: 180.0,
        dx_px: 25.0,
        dy_px: 0.0,
        now_ms: 900,
    });
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(
        viewer_hub.client().snapshot().await.unwrap().active_focus,
        viewer_id,
        "switching back to SlideScreen must prevent 1-step physical edge warp again"
    );

    // Verify SetPeerPolicy input_control revocation/re-grant updates physical_capable on Relay too.
    viewer_hub
        .client()
        .set_peer_policy(
            sender_id.clone(),
            PeerAccessPolicy {
                input_control: false,
                ..personal_policy.clone()
            },
        )
        .unwrap();
    let view_only_peers = viewer_hub.client().list_peers().await.unwrap();
    let view_only_snap = view_only_peers
        .iter()
        .find(|p| p.device.id == sender_id)
        .unwrap();
    assert!(!view_only_snap.physical_capable);
    assert!(!view_only_snap.can_demote_to_physical);
    assert!(!view_only_snap.native_file_drag);

    viewer_hub
        .client()
        .set_peer_policy(sender_id.clone(), personal_policy)
        .unwrap();
    let restored_peers = viewer_hub.client().list_peers().await.unwrap();
    let restored_snap = restored_peers
        .iter()
        .find(|p| p.device.id == sender_id)
        .unwrap();
    assert!(restored_snap.physical_capable);
    assert!(!restored_snap.can_demote_to_physical);
    assert!(restored_snap.native_file_drag);

    // 3. End-to-end native file drag (`DropOnViewer` + bulk fetch) over Relay with shared_table=false.
    let drag_root = viewer_dev.dir.path().join("relayed-drag-bundle");
    std::fs::create_dir_all(drag_root.join("nested")).unwrap();
    std::fs::create_dir_all(drag_root.join("empty-sub")).unwrap();
    std::fs::write(
        drag_root.join("nested/hello.txt"),
        b"relayed-native-drag-ok",
    )
    .unwrap();

    viewer_hub
        .send(HubCommand::DropOnViewer {
            target: sender_id.clone(),
            paths: vec![drag_root],
            x_px: 220.0,
            y_px: 140.0,
        })
        .unwrap();
    eventually_cond("relayed DropOnViewer received on sender", || {
        sender_mock.peer_drag().is_some()
    })
    .await;
    let (prepare_drag, drag_ctrl, local_mouse) = sender_mock.peer_drag().unwrap();
    assert!(!local_mouse && drag_ctrl.released());
    assert!(
        sender_mock
            .injected_actions()
            .contains(&InjectedAction::WarpAbsolute(220.0, 140.0))
    );
    let dragged_dir =
        tokio::task::spawn_blocking(move || prepare_drag("relayed-drag-bundle".as_ref()))
            .await
            .unwrap()
            .expect("relayed file drag bulk fetch should succeed");
    assert_eq!(
        std::fs::read(dragged_dir.join("nested/hello.txt")).unwrap(),
        b"relayed-native-drag-ok"
    );
    assert!(dragged_dir.join("empty-sub").is_dir());
    viewer_hub.send(HubCommand::FocusLocal).unwrap();
    let _ = viewer_hub.client().list_peers().await.unwrap();

    // 4. End-to-end file clipboard copy/paste (`ClipboardOffer` with `PayloadKind::Files` + lazy
    //    bulk fetch) over Relay with `shared_table == false`.
    eventually_cond("relayed file clipboard baseline", || {
        viewer_mock.file_poll_count() >= 4 && sender_mock.file_poll_count() >= 4
    })
    .await;

    let clip_root = sender_dev.dir.path().join("relayed-clip-files");
    std::fs::create_dir_all(clip_root.join("empty-dir")).unwrap();
    std::fs::write(clip_root.join("report.txt"), b"relayed-file-clipboard-ok").unwrap();
    sender_mock.copy_files(vec![clip_root]);

    let offer = timeout(Duration::from_secs(6), async {
        while let Some(note) = viewer_hub.notifications.recv().await {
            if let HubNotification::ClipboardOfferReceived(offer) = note
                && offer.source == sender_id
                && matches!(offer.kind, PayloadKind::Files { .. })
            {
                return offer;
            }
        }
        panic!("viewer notifications closed before relayed file ClipboardOfferReceived");
    })
    .await
    .expect("timed out waiting for relayed file ClipboardOfferReceived");
    let PayloadKind::Files { ref entries } = offer.kind else {
        unreachable!("checked PayloadKind::Files above");
    };
    assert!(
        entries
            .iter()
            .any(|e| e.relative_path == "relayed-clip-files/report.txt" && !e.is_dir),
        "expected relayed-clip-files/report.txt in offer entries: {entries:?}"
    );

    eventually_cond("viewer file clipboard provider installed", || {
        viewer_mock.file_provider().is_some()
    })
    .await;
    let paste_provider = viewer_mock.file_provider().unwrap();
    let pasted_dir =
        tokio::task::spawn_blocking(move || paste_provider("relayed-clip-files".as_ref()))
            .await
            .unwrap()
            .expect("relayed file clipboard lazy bulk fetch should succeed");
    assert_eq!(
        std::fs::read(pasted_dir.join("report.txt")).unwrap(),
        b"relayed-file-clipboard-ok"
    );
    assert!(pasted_dir.join("empty-dir").is_dir());

    viewer_hub.shutdown().await.unwrap();
    sender_hub.shutdown().await.unwrap();
    let stats = server.shutdown().await;
    assert!(
        stats.total.forwarded > 0,
        "expected forwarded relay packets"
    );
}
