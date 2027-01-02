//! End-to-end production relay node integration tests:
//! - Multi-worker Share-Nothing `RelayServer` (2 workers, TLS 1.3 pinned SHA-256)
//! - Account-scoped `/v1/rendezvous`, 1-RTT `UBRC` return-routability validation
//! - Two independent accounts with identical device names completing `PersonalLink::Resume`,
//!   `PersonalSpace::admit`, `DeskHub` remote actions, PNG screenshot, and 256 KiB file transfer
//! - Cross-account isolation, wrong TLS pin rejection, live circuit revocation, Prometheus `/metrics`.

use std::{
    net::{Ipv4Addr, SocketAddr},
    time::Duration,
};

use ring::rand::{SecureRandom, SystemRandom};
use tempfile::TempDir;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpStream,
    time::timeout,
};
use unbezel_platform::{MockPlatform, mock::InjectedAction};
use unbezel_proto::{
    AgentAction, AgentKeyboardAction, AgentPointerAction, DatagramFrame, DeviceCapabilities,
    DeviceId, DeviceInfo, DeviceRole, DisplaySpec, Edge, ImageFormat, MouseButton, OverwritePolicy,
    Platform, ScreenCaptureRequest, ScreenRegion,
};
use unbezel_relay::{DynamicConfig, RelayServer, ServerConfig, TlsMode};
use unbezel_runtime::{
    DeskHubHandle, DeskHubRuntime, HubCommand, HubConfig, personal::PersonalSpace,
    split_platform_bundle,
};
use unbezel_transport::{
    ConnectionPath, NodeIdentity, PeerFingerprint, PeerSession, PersonalLink, QuicConfig, QuicNode,
    RelayControlEndpoint, RelayDiscoveryCard, RelayPresenceClient, RelayPresenceEvent,
    RelayPresencePeer, TrustStore, probe_relay_endpoint, rendezvous_pair_via_relay,
    rendezvous_via_relay_purpose, renew_relay_circuit, revoke_relay_circuit, validate_relay_path,
};

struct TestDevice {
    dir: TempDir,
    node: QuicNode,
    space: PersonalSpace,
    trust: TrustStore,
}

impl TestDevice {
    fn new(name: &str, platform: Platform) -> Self {
        Self::new_with_trust(name, platform, TrustStore::allow_pairing_tofu())
    }

    fn new_pinned_only(name: &str, platform: Platform) -> Self {
        Self::new_with_trust(name, platform, TrustStore::pinned_only())
    }

    fn new_with_trust(name: &str, platform: Platform, trust: TrustStore) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let id = NodeIdentity::generate(name).unwrap();
        let info = DeviceInfo::new(
            DeviceId::new(name),
            name,
            platform,
            DeviceRole::Control,
            DisplaySpec::from_diagonal_inches(1920, 1080, 24.0, 1.0),
            DeviceCapabilities::desktop_full(),
        );
        let space = PersonalSpace::open(dir.path().join("space.json"), id.clone()).unwrap();
        let config = QuicConfig {
            heartbeat_interval: Duration::from_millis(300),
            idle_timeout: Duration::from_secs(4),
            ..QuicConfig::app_listener()
        };
        let node = QuicNode::bind(
            (Ipv4Addr::LOCALHOST, 0).into(),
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
        let a = Self::new("mac", Platform::MacOs);
        let b = Self::new("win", Platform::Windows);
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

    fn hub(&self, session: PeerSession) -> (DeskHubHandle, MockPlatform) {
        let (mock, bundle) = MockPlatform::create();
        let (services, rx) = split_platform_bundle(bundle).unwrap();
        let mut cfg = HubConfig::new(Edge::Right, self.dir.path().to_owned());
        cfg.personal_space = Some(self.space.clone());
        cfg.poll_local_clipboard = false;
        cfg.local_fingerprint = self.node.fingerprint().full_hex();
        cfg.permission_policy.file_write = true;
        cfg.permission_policy.allowed_file_roots = vec![self.dir.path().display().to_string()];
        let hub =
            DeskHubRuntime::spawn(self.node.local_device().clone(), services, rx, cfg).unwrap();
        hub.send(HubCommand::AddPeer {
            session,
            preferred_edge: None,
            origin_mm: None,
        })
        .unwrap();
        (hub, mock)
    }

    async fn admit(&self, session: &PeerSession) -> Result<(), String> {
        self.space.admit(session, self.node.local_device()).await
    }
}

async fn fetch_plain_http(addr: SocketAddr, path: &str) -> String {
    let mut tcp = TcpStream::connect(addr).await.unwrap();
    let req = format!("GET {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n");
    tcp.write_all(req.as_bytes()).await.unwrap();
    let mut resp = String::new();
    tcp.read_to_string(&mut resp).await.unwrap();
    resp
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn production_multi_worker_node_e2e_isolation_revocation_and_metrics() {
    timeout(Duration::from_secs(30), Box::pin(run_production_e2e()))
        .await
        .expect("production node e2e timeout");
}

#[allow(clippy::too_many_lines)]
async fn run_production_e2e() {
    let token_acc1 = "acct1-secret-token-0123456789abcdef";
    let token_acc2 = "acct2-secret-token-fedcba9876543210";
    let token_admin = "admin-secret-token-9999888877776666";

    let server = RelayServer::start(ServerConfig {
        udp_listen: SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
        public_host: Some("127.0.0.1".to_owned()),
        control_listen: SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
        metrics_listen: Some(SocketAddr::from((Ipv4Addr::LOCALHOST, 0))),
        workers: 2,
        dynamic: DynamicConfig::default(),
        default_ttl_secs: 300,
        admin_token: Some(token_admin.to_owned()),
        account_tokens: vec![(1, token_acc1.to_owned()), (2, token_acc2.to_owned())],
        tls: TlsMode::SelfSignedEphemeral {
            sans: vec!["127.0.0.1".to_owned(), "localhost".to_owned()],
        },
    })
    .await
    .unwrap();
    assert_eq!(server.udp_addrs().len(), 2);
    assert_eq!(server.tls_sha256_hex().len(), 64);

    let ep_acc1 = RelayControlEndpoint {
        control_addr: server.control_addr().to_string(),
        bearer_token: token_acc1.to_owned(),
        tls_sha256_pin: server.tls_sha256_hex().to_owned(),
    };
    let ep_acc2 = RelayControlEndpoint {
        control_addr: server.control_addr().to_string(),
        bearer_token: token_acc2.to_owned(),
        tls_sha256_pin: server.tls_sha256_hex().to_owned(),
    };
    let ep_wrong_pin = RelayControlEndpoint {
        control_addr: server.control_addr().to_string(),
        bearer_token: token_acc1.to_owned(),
        tls_sha256_pin: "0".repeat(64),
    };
    let ep_wrong_tok = RelayControlEndpoint {
        control_addr: server.control_addr().to_string(),
        bearer_token: "wrong-token-1234567890123456".to_owned(),
        tls_sha256_pin: server.tls_sha256_hex().to_owned(),
    };

    let (pair1, pair2) = tokio::join!(TestDevice::pair_pair(), TestDevice::pair_pair());

    // Wrong TLS pin and wrong bearer token must be rejected before UDP is ever touched.
    assert!(
        pair1[0]
            .node
            .resume_via_public_relay(
                &ep_wrong_pin,
                pair1[1].node.fingerprint(),
                Some(60),
                false,
                Duration::from_secs(3),
            )
            .await
            .is_err()
    );
    assert!(
        pair1[0]
            .node
            .resume_via_public_relay(
                &ep_wrong_tok,
                pair1[1].node.fingerprint(),
                Some(60),
                false,
                Duration::from_secs(3),
            )
            .await
            .is_err()
    );

    // Connect both independent accounts concurrently across the 2 Share-Nothing worker shards!
    let ((s1a, info1a), (s1b, info1b), (s2a, info2a), (s2b, info2b)) = tokio::try_join!(
        pair1[0].node.resume_via_public_relay(
            &ep_acc1,
            pair1[1].node.fingerprint(),
            Some(120),
            false,
            Duration::from_secs(10),
        ),
        pair1[1].node.resume_via_public_relay(
            &ep_acc1,
            pair1[0].node.fingerprint(),
            Some(120),
            false,
            Duration::from_secs(10),
        ),
        pair2[0].node.resume_via_public_relay(
            &ep_acc2,
            pair2[1].node.fingerprint(),
            Some(120),
            false,
            Duration::from_secs(10),
        ),
        pair2[1].node.resume_via_public_relay(
            &ep_acc2,
            pair2[0].node.fingerprint(),
            Some(120),
            false,
            Duration::from_secs(10),
        ),
    )
    .unwrap();

    // Account 1 -> shard 0, Account 2 -> shard 1 (different UDP ports, zero cross-core locks!).
    assert_eq!(info1a.circuit, info1b.circuit);
    assert_eq!(info1a.udp_addr, server.udp_addrs()[0]);
    assert_eq!(info2a.circuit, info2b.circuit);
    assert_eq!(info2a.udp_addr, server.udp_addrs()[1]);
    assert_ne!(info1a.udp_addr, info2a.udp_addr);
    assert_ne!(info1a.side, info1b.side);
    assert!(s1a.via_relay());
    assert_eq!(
        s1a.connection_path(),
        ConnectionPath::Relay {
            udp_addr: info1a.udp_addr,
            circuit_id: info1a.circuit.id,
        }
    );
    assert_eq!(s1a.connection_path().label_zh(), "中继转发");

    // Full admission + DeskHub + input + screenshot + 256 KiB file transfer on Account 1.
    tokio::try_join!(
        pair1[0].admit(&s1a),
        pair1[1].admit(&s1b),
        pair2[0].admit(&s2a),
        pair2[1].admit(&s2b),
    )
    .unwrap();

    let ping = DatagramFrame::Ping {
        seq: 7,
        sent_at_us: 0,
    };
    s2a.send_datagram(&ping).unwrap();
    assert_eq!(s2b.recv_datagram().await.unwrap(), ping);

    let (hub_a, _mock_a) = pair1[0].hub(s1a.clone());
    let (hub_b, mock_b) = pair1[1].hub(s1b);
    let mac = hub_a.client();
    let click = mac
        .exec_remote_action(
            DeviceId::new("win"),
            AgentAction::Pointer(AgentPointerAction::Click {
                x_px: 120.0,
                y_px: 240.0,
                button: MouseButton::Left,
                count: 1,
            }),
        )
        .await
        .unwrap();
    assert!(click.ok);
    assert!(
        mock_b
            .injected_actions()
            .contains(&InjectedAction::WarpAbsolute(120.0, 240.0))
    );

    let typing = mac
        .exec_remote_action(
            DeviceId::new("win"),
            AgentAction::Keyboard(AgentKeyboardAction::TypeText {
                text: "wan-relay-ok".to_owned(),
            }),
        )
        .await
        .unwrap();
    assert!(typing.ok);

    let shot = mac
        .capture_remote_screen(
            DeviceId::new("win"),
            ScreenCaptureRequest {
                request_id: 0,
                region: Some(ScreenRegion {
                    x: 0,
                    y: 0,
                    width: 320,
                    height: 180,
                }),
                max_width: Some(160),
                format: ImageFormat::Png,
            },
        )
        .await
        .unwrap();
    assert!(shot.bytes.starts_with(b"\x89PNG\r\n\x1a\n"));

    let src = pair1[0].dir.path().join("payload.bin");
    let dst = pair1[1].dir.path().join("received.bin");
    let mut data = vec![0_u8; 256 * 1024];
    SystemRandom::new().fill(&mut data).unwrap();
    std::fs::write(&src, &data).unwrap();
    let push = mac
        .push_file(
            DeviceId::new("win"),
            src,
            dst.display().to_string(),
            OverwritePolicy::FailIfExists,
        )
        .await
        .unwrap();
    assert!(push.ok, "{:?}", push.error);
    assert_eq!(std::fs::read(&dst).unwrap(), data);

    // Cross-account revocation isolation: Account 2 CANNOT revoke Account 1's circuit!
    assert!(
        !revoke_relay_circuit(&ep_acc2, info1a.circuit.id)
            .await
            .unwrap()
    );

    // Account 1 revokes its own circuit -> session breaks immediately while Account 2 stays alive!
    assert!(
        revoke_relay_circuit(&ep_acc1, info1a.circuit.id)
            .await
            .unwrap()
    );
    timeout(Duration::from_secs(6), s1a.closed()).await.unwrap();

    // Account 2 is completely unaffected!
    let ping2 = DatagramFrame::Ping {
        seq: 8,
        sent_at_us: 0,
    };
    s2a.send_datagram(&ping2).unwrap();
    assert_eq!(s2b.recv_datagram().await.unwrap(), ping2);

    // Verify loopback Prometheus `/metrics` & `/healthz`.
    let metrics_addr = server.metrics_addr().unwrap();
    let health = fetch_plain_http(metrics_addr, "/healthz").await;
    assert!(health.contains("\"status\":\"ok\""), "{health}");
    let metrics = fetch_plain_http(metrics_addr, "/metrics").await;
    assert!(
        metrics.contains("unbezel_relay_forwarded_packets_total"),
        "{metrics}"
    );
    assert!(
        metrics.contains("unbezel_relay_bindings_completed_total 4"),
        "{metrics}"
    );
    assert!(
        metrics.contains("shard=\"0\"") && metrics.contains("shard=\"1\""),
        "{metrics}"
    );

    hub_a.shutdown().await.unwrap();
    hub_b.shutdown().await.unwrap();
    s2a.close("done");
    s2b.close("done");
    let final_stats = server.shutdown().await;
    assert!(final_stats.total.bytes >= 256 * 1024, "{final_stats:?}");
    assert_eq!(final_stats.total.bindings_completed, 4);
    assert_eq!(final_stats.total.circuits_revoked, 1);
}

async fn recv_presence_matching<F>(
    rx: &mut tokio::sync::mpsc::UnboundedReceiver<RelayPresenceEvent>,
    mut pred: F,
) -> RelayPresenceEvent
where
    F: FnMut(&RelayPresenceEvent) -> bool,
{
    timeout(Duration::from_secs(6), async {
        loop {
            let ev = rx.recv().await.expect("presence channel closed early");
            if pred(&ev) {
                return ev;
            }
        }
    })
    .await
    .expect("timed out waiting for expected RelayPresenceEvent")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sse_presence_isolation_incoming_rendezvous_dual_purpose_and_probe() {
    timeout(
        Duration::from_secs(30),
        Box::pin(run_sse_presence_and_probe_e2e()),
    )
    .await
    .expect("sse/presence/probe e2e timeout");
}

#[allow(clippy::too_many_lines)]
async fn run_sse_presence_and_probe_e2e() {
    let token_acc1 = "acct1-sse-secret-token-0123456789ab";
    let token_acc2 = "acct2-sse-secret-token-fedcba987654";

    let server = RelayServer::start(ServerConfig {
        udp_listen: SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
        public_host: Some("127.0.0.1".to_owned()),
        control_listen: SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
        metrics_listen: None,
        workers: 2,
        dynamic: DynamicConfig::default(),
        default_ttl_secs: 300,
        admin_token: None,
        account_tokens: vec![(1, token_acc1.to_owned()), (2, token_acc2.to_owned())],
        tls: TlsMode::SelfSignedEphemeral {
            sans: vec!["127.0.0.1".to_owned(), "localhost".to_owned()],
        },
    })
    .await
    .unwrap();

    let ep_acc1 = RelayControlEndpoint {
        control_addr: server.control_addr().to_string(),
        bearer_token: token_acc1.to_owned(),
        tls_sha256_pin: server.tls_sha256_hex().to_owned(),
    };
    let ep_acc2 = RelayControlEndpoint {
        control_addr: server.control_addr().to_string(),
        bearer_token: token_acc2.to_owned(),
        tls_sha256_pin: server.tls_sha256_hex().to_owned(),
    };

    // 1. End-to-end `/v1/probe` checks: success, wrong pin, wrong token.
    let ok_report = probe_relay_endpoint(&ep_acc1, Duration::from_secs(5)).await;
    assert!(ok_report.tls_ok, "{ok_report:?}");
    assert!(ok_report.auth_ok, "{ok_report:?}");
    assert!(ok_report.udp_ok, "{ok_report:?}");
    assert!(ok_report.tls_rtt_ms.is_some());
    assert!(ok_report.udp_rtt_ms.is_some());
    assert_eq!(
        ok_report.udp_addr.as_deref(),
        Some(server.udp_addrs()[0].to_string().as_str())
    );
    assert!(ok_report.error.is_none(), "{ok_report:?}");

    let wrong_pin_report = probe_relay_endpoint(
        &RelayControlEndpoint {
            tls_sha256_pin: "0".repeat(64),
            ..ep_acc1.clone()
        },
        Duration::from_secs(5),
    )
    .await;
    assert!(!wrong_pin_report.tls_ok);
    assert!(!wrong_pin_report.auth_ok);
    assert!(!wrong_pin_report.udp_ok);
    assert!(wrong_pin_report.error.is_some());

    let wrong_tok_secret = "wrong-probe-secret-token-9999999999";
    let wrong_tok_report = probe_relay_endpoint(
        &RelayControlEndpoint {
            bearer_token: wrong_tok_secret.to_owned(),
            ..ep_acc1.clone()
        },
        Duration::from_secs(5),
    )
    .await;
    assert!(wrong_tok_report.tls_ok);
    assert!(!wrong_tok_report.auth_ok);
    assert!(!wrong_tok_report.udp_ok);
    assert!(wrong_tok_report.tls_rtt_ms.is_some());
    let err_msg = wrong_tok_report.error.as_deref().unwrap_or("");
    assert!(!err_msg.is_empty());
    assert!(
        !err_msg.contains(wrong_tok_secret),
        "probe error leaked bearer token: {err_msg}"
    );

    // 2. Two-account SSE presence isolation + connection replacement + leave cleanup.
    let (pair1, pair2) = tokio::join!(TestDevice::pair_pair(), TestDevice::pair_pair());
    let fp1a = pair1[0].node.fingerprint();
    let fp1b = pair1[1].node.fingerprint();
    let fp2a = pair2[0].node.fingerprint();

    let (h1a, mut rx1a) = RelayPresenceClient::spawn(ep_acc1.clone(), fp1a);
    let _ = recv_presence_matching(&mut rx1a, |e| {
        matches!(e, RelayPresenceEvent::Connected { .. })
    })
    .await;
    let ev = recv_presence_matching(&mut rx1a, |e| {
        matches!(e, RelayPresenceEvent::OnlinePeers(_))
    })
    .await;
    assert!(matches!(ev, RelayPresenceEvent::OnlinePeers(ref list) if list.is_empty()));

    // Account 2 device joins: MUST NOT leak into Account 1.
    let (h2a, mut rx2a) = RelayPresenceClient::spawn(ep_acc2.clone(), fp2a);
    let _ = recv_presence_matching(&mut rx2a, |e| {
        matches!(e, RelayPresenceEvent::Connected { .. })
    })
    .await;
    let ev2 = recv_presence_matching(&mut rx2a, |e| {
        matches!(e, RelayPresenceEvent::OnlinePeers(_))
    })
    .await;
    assert!(matches!(ev2, RelayPresenceEvent::OnlinePeers(ref list) if list.is_empty()));

    // Account 1 second device joins: both Account 1 peers see each other, Account 2 sees nothing.
    let (h1b_old, mut rx1b_old) = RelayPresenceClient::spawn(ep_acc1.clone(), fp1b);
    let _ = recv_presence_matching(&mut rx1b_old, |e| {
        matches!(e, RelayPresenceEvent::Connected { .. })
    })
    .await;
    let ev1b = recv_presence_matching(
        &mut rx1b_old,
        |e| matches!(e, RelayPresenceEvent::OnlinePeers(list) if list == &[fp1a.full_hex()]),
    )
    .await;
    assert!(matches!(ev1b, RelayPresenceEvent::OnlinePeers(_)));

    let ev1a_join = recv_presence_matching(
        &mut rx1a,
        |e| matches!(e, RelayPresenceEvent::OnlinePeers(list) if list == &[fp1b.full_hex()]),
    )
    .await;
    assert!(matches!(ev1a_join, RelayPresenceEvent::OnlinePeers(_)));

    // Verify Account 2 received ZERO cross-account presence events.
    assert!(
        timeout(Duration::from_millis(150), rx2a.recv())
            .await
            .is_err(),
        "Account 2 must not receive Account 1 presence events"
    );

    // Connection replacement for same `(account_id, fp1b)`: newer connection replaces older.
    let (h1b, mut rx1b) = RelayPresenceClient::spawn(ep_acc1.clone(), fp1b);
    let _ = recv_presence_matching(&mut rx1b, |e| {
        matches!(e, RelayPresenceEvent::Connected { .. })
    })
    .await;
    let _ = recv_presence_matching(
        &mut rx1b,
        |e| matches!(e, RelayPresenceEvent::OnlinePeers(list) if list == &[fp1a.full_hex()]),
    )
    .await;
    // Older connection should have been closed by the server and emit Disconnected.
    let _ = recv_presence_matching(&mut rx1b_old, |e| {
        matches!(e, RelayPresenceEvent::Disconnected(_))
    })
    .await;
    h1b_old.stop();

    // 3. `incoming_rendezvous` SSE push + automatic `resume_via_relay_lease` -> `PersonalSpace::admit`.
    // Only `pair1[0]` initiates via HTTPS; `pair1[1]` answers solely from the SSE push!
    let dial_fut = pair1[0].node.resume_via_public_relay(
        &ep_acc1,
        fp1b,
        Some(120),
        false,
        Duration::from_secs(10),
    );
    let answer_fut = async {
        let ev = recv_presence_matching(&mut rx1b, |e| {
            matches!(
                e,
                RelayPresenceEvent::IncomingRendezvous { purpose, .. } if purpose == "control"
            )
        })
        .await;
        let RelayPresenceEvent::IncomingRendezvous {
            peer_fp,
            purpose,
            lease,
        } = ev
        else {
            unreachable!()
        };
        assert_eq!(peer_fp, fp1a.full_hex());
        assert_eq!(purpose, "control");
        let parsed_fp = PeerFingerprint::from_hex(&peer_fp).unwrap();
        pair1[1]
            .node
            .resume_via_relay_lease(&lease, parsed_fp, Duration::from_secs(10))
            .await
    };

    let ((sa, info_a), (sb, info_b)) = tokio::try_join!(dial_fut, answer_fut).unwrap();
    assert_eq!(info_a.circuit, info_b.circuit);
    assert_ne!(info_a.side, info_b.side);
    assert_eq!(
        sb.connection_path(),
        ConnectionPath::Relay {
            udp_addr: info_b.udp_addr,
            circuit_id: info_b.circuit.id,
        }
    );
    tokio::try_join!(pair1[0].admit(&sa), pair1[1].admit(&sb)).unwrap();

    // Verify Account 2 received ZERO incoming_rendezvous leaks.
    assert!(
        timeout(Duration::from_millis(150), rx2a.recv())
            .await
            .is_err(),
        "Account 2 must not receive Account 1 incoming_rendezvous events"
    );

    let ping = DatagramFrame::Ping {
        seq: 99,
        sent_at_us: 123,
    };
    sa.send_datagram(&ping).unwrap();
    assert_eq!(sb.recv_datagram().await.unwrap(), ping);

    // 4. Concurrent `"control"` + `"media"` circuits for the same pair + reject unknown purpose.
    // Note: `"control"` already completed a 2-sided session on `info_a.circuit`, so requesting a
    // `"media"` circuit must coexist cleanly without disturbing `"control"`, and `"media"`'s two
    // opposite-side initial dials with `replace = false` must still coalesce.
    let media_lease_a =
        rendezvous_via_relay_purpose(&ep_acc1, fp1a, fp1b, "media", Some(120), false)
            .await
            .unwrap();
    let media_lease_b =
        rendezvous_via_relay_purpose(&ep_acc1, fp1b, fp1a, "media", Some(120), false)
            .await
            .unwrap();

    assert_ne!(
        media_lease_a.circuit.id, info_a.circuit.id,
        "media and control circuits must coexist independently for the same pair"
    );
    assert_eq!(media_lease_a.circuit, media_lease_b.circuit);
    assert_ne!(media_lease_a.side, media_lease_b.side);

    // 4a. In-place TTL renewal (`POST /v1/renew`): cross-account renewal is rejected while owner
    //     renewal extends the live control circuit without dropping packets.
    assert_eq!(
        renew_relay_circuit(&ep_acc2, info_a.circuit.id, Some(300))
            .await
            .unwrap(),
        None,
        "Account 2 must never renew Account 1's circuit"
    );
    assert_eq!(
        renew_relay_circuit(&ep_acc1, info_a.circuit.id, Some(300))
            .await
            .unwrap(),
        Some(300),
        "Account 1 must renew its own active circuit in place"
    );
    let shorter_rem = renew_relay_circuit(&ep_acc1, info_a.circuit.id, Some(60))
        .await
        .unwrap()
        .expect("shorter renewal must preserve longer remaining deadline");
    assert!(
        shorter_rem >= 250,
        "shorter renewal must report effective remaining TTL (~300s), got {shorter_rem}s"
    );

    // Unknown purpose must be rejected with HTTP 400.
    let bad_purpose =
        rendezvous_via_relay_purpose(&ep_acc1, fp1a, fp1b, "unknown_lane", Some(60), false).await;
    assert!(bad_purpose.is_err());
    assert!(bad_purpose.unwrap_err().to_string().contains("400"));

    // Prove the concurrent `"media"` circuit binds cleanly on UDP while `"control"` QUIC stays live!
    let sock_ma = std::net::UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let sock_mb = std::net::UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let ticket_ma = unbezel_relay_proto::Ticket::new(media_lease_a.circuit, &media_lease_a.secret);
    let ticket_mb = unbezel_relay_proto::Ticket::new(media_lease_b.circuit, &media_lease_b.secret);
    let (st_ma, st_mb) = tokio::try_join!(
        validate_relay_path(
            &sock_ma,
            media_lease_a.udp_addr,
            &ticket_ma,
            media_lease_a.side,
            Duration::from_secs(5),
            true,
        ),
        validate_relay_path(
            &sock_mb,
            media_lease_b.udp_addr,
            &ticket_mb,
            media_lease_b.side,
            Duration::from_secs(5),
            true,
        ),
    )
    .unwrap();
    assert!(st_ma.peer_bound && st_mb.peer_bound);

    // Control session is still alive concurrently!
    let ping_after = DatagramFrame::Ping {
        seq: 100,
        sent_at_us: 456,
    };
    sb.send_datagram(&ping_after).unwrap();
    assert_eq!(sa.recv_datagram().await.unwrap(), ping_after);

    // 4b. Reconnecting after a prior session closed WITHOUT `/v1/revoke` — even with
    //     `replace = false` (simulating an older client or background reconnect) — MUST NOT reuse
    //     the spent replay window; the server rotates to a fresh `generation + 1` circuit so the
    //     new `RelaySocket` (`seq = 0`) handshakes cleanly in reverse initiator direction (`side = 1`).
    sa.close("rotate");
    sb.close("rotate");
    let rev_dial_fut = pair1[1].node.resume_via_public_relay(
        &ep_acc1,
        fp1a,
        Some(120),
        false,
        Duration::from_secs(10),
    );
    let rev_answer_fut = async {
        let ev = recv_presence_matching(&mut rx1a, |e| {
            matches!(
                e,
                RelayPresenceEvent::IncomingRendezvous { purpose, lease, .. }
                    if purpose == "control" && lease.circuit.id != info_a.circuit.id
            )
        })
        .await;
        let RelayPresenceEvent::IncomingRendezvous { peer_fp, lease, .. } = ev else {
            unreachable!()
        };
        assert_eq!(peer_fp, fp1b.full_hex());
        let parsed_fp = PeerFingerprint::from_hex(&peer_fp).unwrap();
        pair1[0]
            .node
            .resume_via_relay_lease(&lease, parsed_fp, Duration::from_secs(10))
            .await
    };
    let ((sb2, info_b2), (sa2, info_a2)) = tokio::try_join!(rev_dial_fut, rev_answer_fut).unwrap();
    assert_eq!(info_b2.circuit, info_a2.circuit);
    assert_ne!(info_b2.side, info_a2.side);
    tokio::try_join!(pair1[0].admit(&sa2), pair1[1].admit(&sb2)).unwrap();
    let ping_rev = DatagramFrame::Ping {
        seq: 101,
        sent_at_us: 789,
    };
    sb2.send_datagram(&ping_rev).unwrap();
    assert_eq!(sa2.recv_datagram().await.unwrap(), ping_rev);
    sa2.close("done");
    sb2.close("done");

    // 5. Disconnect cleanup: stopping `h1b` immediately notifies `rx1a` that `fp1b` left.
    h1b.stop();
    let _ = recv_presence_matching(
        &mut rx1a,
        |e| matches!(e, RelayPresenceEvent::OnlinePeers(list) if list.is_empty()),
    )
    .await;

    h1a.stop();
    h2a.stop();
    let _ = server.shutdown().await;

    // 6. Restart-unique circuit IDs: a fresh RelayServer instance allocates a distinct epoch
    //    prefix so a delayed `/v1/revoke` from the prior server lifetime cannot revoke a new circuit.
    let server2 = RelayServer::start(ServerConfig {
        udp_listen: SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
        public_host: Some("127.0.0.1".to_owned()),
        control_listen: SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
        metrics_listen: None,
        workers: 1,
        dynamic: DynamicConfig::default(),
        default_ttl_secs: 300,
        admin_token: Some("adm_sse_2".to_owned()),
        account_tokens: vec![(1, "tok_sse_acc1".to_owned())],
        tls: TlsMode::SelfSignedEphemeral {
            sans: vec!["127.0.0.1".to_owned()],
        },
    })
    .await
    .unwrap();
    let ep2 = RelayControlEndpoint {
        control_addr: server2.control_addr().to_string(),
        bearer_token: "tok_sse_acc1".to_owned(),
        tls_sha256_pin: server2.tls_sha256_hex().to_owned(),
    };
    let lease_after_restart =
        rendezvous_via_relay_purpose(&ep2, fp1a, fp1b, "control", Some(120), false)
            .await
            .unwrap();
    assert_ne!(
        lease_after_restart.circuit.id, info_a.circuit.id,
        "circuit IDs after relay restart must not collide with prior boot"
    );
    assert!(
        !revoke_relay_circuit(&ep2, info_a.circuit.id).await.unwrap(),
        "stale revoke from prior relay server boot must not match newly allocated circuit"
    );
    assert!(
        renew_relay_circuit(&ep2, lease_after_restart.circuit.id, Some(180))
            .await
            .unwrap()
            .is_some(),
        "live circuit on restarted server must remain intact after stale revoke"
    );
    let _ = server2.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn same_relay_discovery_cards_cross_relay_initial_pair_and_rate_limit() {
    timeout(
        Duration::from_secs(30),
        Box::pin(run_same_relay_discovery_and_pair_e2e()),
    )
    .await
    .expect("same-relay discovery & initial pair e2e timeout");
}

#[allow(clippy::too_many_lines)]
async fn run_same_relay_discovery_and_pair_e2e() {
    let token_acc1 = "acct1-pair-secret-token-0123456789ab";
    let token_acc2 = "acct2-pair-secret-token-fedcba987654";
    let token_acc3 = "acct3-rate-secret-token-112233445566";

    let server = RelayServer::start(ServerConfig {
        udp_listen: SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
        public_host: Some("127.0.0.1".to_owned()),
        control_listen: SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
        metrics_listen: None,
        workers: 2,
        dynamic: DynamicConfig::default(),
        default_ttl_secs: 300,
        admin_token: None,
        account_tokens: vec![
            (1, token_acc1.to_owned()),
            (2, token_acc2.to_owned()),
            (3, token_acc3.to_owned()),
        ],
        tls: TlsMode::SelfSignedEphemeral {
            sans: vec!["127.0.0.1".to_owned(), "localhost".to_owned()],
        },
    })
    .await
    .unwrap();

    let make_ep = |token: &str| RelayControlEndpoint {
        control_addr: server.control_addr().to_string(),
        bearer_token: token.to_owned(),
        tls_sha256_pin: server.tls_sha256_hex().to_owned(),
    };
    let ep_acc1 = make_ep(token_acc1);
    let ep_acc2 = make_ep(token_acc2);
    let ep_acc3 = make_ep(token_acc3);

    // Brand-new devices that have NEVER seen each other on LAN, running with strict `PinnedOnly`
    // trust stores (zero global TOFU).
    let dev_a = TestDevice::new_pinned_only("office-mac", Platform::MacOs);
    let dev_b = TestDevice::new_pinned_only("cloud-win", Platform::Windows);
    let dev_acc2 = TestDevice::new_pinned_only("stranger-linux", Platform::Linux);
    dev_a.node.close("no direct LAN");
    dev_b.node.close("no direct LAN");
    dev_acc2.node.close("no direct LAN");

    let fp_a = dev_a.node.fingerprint();
    let fp_b = dev_b.node.fingerprint();
    let fp_acc2 = dev_acc2.node.fingerprint();
    assert!(!dev_a.space.joined() && !dev_b.space.joined());
    assert!(!dev_a.trust.is_trusted(fp_b) && !dev_b.trust.is_trusted(fp_a));

    // Before pairing, `PersonalLink::Resume` over relay MUST be rejected immediately.
    assert!(
        dev_a
            .node
            .resume_via_public_relay(&ep_acc1, fp_b, Some(60), false, Duration::from_secs(2))
            .await
            .is_err()
    );

    // 1. Same-account discovery metadata via `spawn_with_card` + `online_peers_meta()`,
    //    and strict cross-account isolation against Account 2.
    let card_a = RelayDiscoveryCard {
        device_id: "office-mac".to_owned(),
        name: "办公室 MacBook Pro".to_owned(),
        platform: "macOS".to_owned(),
        protocol_version: 4,
        app_version: "0.4.0".to_owned(),
        supports_tables: true,
        discoverable: true,
    };
    let card_b = RelayDiscoveryCard {
        device_id: "cloud-win".to_owned(),
        name: "云端工作站 Windows".to_owned(),
        platform: "Windows".to_owned(),
        protocol_version: 4,
        app_version: "0.4.0".to_owned(),
        supports_tables: false,
        discoverable: true,
    };
    let card_acc2 = RelayDiscoveryCard {
        device_id: "stranger-linux".to_owned(),
        name: "Other Tenant Box".to_owned(),
        platform: "Linux".to_owned(),
        protocol_version: 4,
        app_version: "0.4.0".to_owned(),
        supports_tables: true,
        discoverable: true,
    };

    let (h_a, mut rx_a) =
        RelayPresenceClient::spawn_with_card(ep_acc1.clone(), fp_a, Some(card_a.clone()));
    let _ = recv_presence_matching(
        &mut rx_a,
        |e| matches!(e, RelayPresenceEvent::OnlinePeers(list) if list.is_empty()),
    )
    .await;
    assert!(h_a.online_peers_meta().is_empty());

    let (h_acc2, mut rx_acc2) =
        RelayPresenceClient::spawn_with_card(ep_acc2.clone(), fp_acc2, Some(card_acc2));
    let _ = recv_presence_matching(
        &mut rx_acc2,
        |e| matches!(e, RelayPresenceEvent::OnlinePeers(list) if list.is_empty()),
    )
    .await;
    assert!(h_acc2.online_peers_meta().is_empty());

    let (h_b_disc, mut rx_b_disc) =
        RelayPresenceClient::spawn_with_card(ep_acc1.clone(), fp_b, Some(card_b.clone()));
    let _ = recv_presence_matching(
        &mut rx_b_disc,
        |e| matches!(e, RelayPresenceEvent::OnlinePeers(list) if list == &[fp_a.full_hex()]),
    )
    .await;
    assert_eq!(
        h_b_disc.online_peers_meta(),
        vec![RelayPresencePeer {
            fingerprint: fp_a.full_hex(),
            card: Some(card_a.clone()),
        }]
    );

    let _ = recv_presence_matching(
        &mut rx_a,
        |e| matches!(e, RelayPresenceEvent::OnlinePeers(list) if list == &[fp_b.full_hex()]),
    )
    .await;
    assert_eq!(
        h_a.online_peers_meta(),
        vec![RelayPresencePeer {
            fingerprint: fp_b.full_hex(),
            card: Some(card_b.clone()),
        }]
    );

    // Account 2 sees ZERO peers and ZERO cards from Account 1.
    assert!(
        timeout(Duration::from_millis(150), rx_acc2.recv())
            .await
            .is_err(),
        "Account 2 must not receive Account 1 discovery events"
    );
    assert!(h_acc2.online_peers_meta().is_empty());

    // 2. `discoverable: false` hides card metadata AND re-registering an existing `fp` notifies
    //    other online peers in the same account immediately.
    let hidden_card_b = RelayDiscoveryCard {
        discoverable: false,
        name: "Private Workstation Do Not Expose".to_owned(),
        device_id: "private-id".to_owned(),
        ..card_b.clone()
    };
    let (h_b_hidden, mut rx_b_hidden) =
        RelayPresenceClient::spawn_with_card(ep_acc1.clone(), fp_b, Some(hidden_card_b));
    let _ = recv_presence_matching(&mut rx_b_hidden, |e| {
        matches!(e, RelayPresenceEvent::Connected { .. })
    })
    .await;
    let _ = recv_presence_matching(
        &mut rx_a,
        |e| matches!(e, RelayPresenceEvent::OnlinePeers(list) if list == &[fp_b.full_hex()]),
    )
    .await;
    assert_eq!(
        h_a.online_peers_meta(),
        vec![RelayPresencePeer {
            fingerprint: fp_b.full_hex(),
            card: None,
        }],
        "discoverable: false must hide card metadata while keeping fp online for Resume"
    );
    h_b_disc.stop();

    // Re-enable discoverability on `dev_b` -> `dev_a` immediately sees `card_b` restored.
    let (h_b, mut rx_b) =
        RelayPresenceClient::spawn_with_card(ep_acc1.clone(), fp_b, Some(card_b.clone()));
    let _ = recv_presence_matching(
        &mut rx_b,
        |e| matches!(e, RelayPresenceEvent::OnlinePeers(list) if list == &[fp_a.full_hex()]),
    )
    .await;
    let _ = recv_presence_matching(
        &mut rx_a,
        |e| matches!(e, RelayPresenceEvent::OnlinePeers(list) if list == &[fp_b.full_hex()]),
    )
    .await;
    assert_eq!(
        h_a.online_peers_meta(),
        vec![RelayPresencePeer {
            fingerprint: fp_b.full_hex(),
            card: Some(card_b),
        }]
    );
    h_b_hidden.stop();

    // 3. Cross-account pairing isolation: Account 2 cannot signal or bridge a `"pair"` circuit
    //    into Account 1 even if Account 2 knows `fp_a`.
    let acc2_lease = rendezvous_pair_via_relay(&ep_acc2, fp_acc2, fp_a, Some(60), false)
        .await
        .unwrap();
    assert!(
        timeout(Duration::from_millis(150), rx_a.recv())
            .await
            .is_err(),
        "cross-account pair rendezvous must never signal Account 1"
    );
    let acc1_lease_vs_acc2 = rendezvous_pair_via_relay(&ep_acc1, fp_a, fp_acc2, Some(60), false)
        .await
        .unwrap();
    assert_ne!(
        acc2_lease.circuit.id, acc1_lease_vs_acc2.circuit.id,
        "different accounts must never coalesce onto the same pair circuit"
    );
    assert!(
        dev_acc2
            .node
            .connect_via_relay_lease(
                &acc2_lease,
                fp_a,
                PersonalLink::Pair,
                Duration::from_millis(350),
            )
            .await
            .is_err(),
        "cross-account pair lease must never bind with another tenant's peer"
    );

    // 4. Complete initial pairing over relay (`purpose = "pair"` + `PersonalLink::Pair` + `admit`),
    //    verifying `self.inner.trust` is not mutated by `Pair`, then reconnect via `Resume`!
    let pair_initiator = async {
        let lease_a = rendezvous_pair_via_relay(&ep_acc1, fp_a, fp_b, Some(120), true)
            .await
            .unwrap();
        dev_a
            .node
            .connect_via_relay_lease(&lease_a, fp_b, PersonalLink::Pair, Duration::from_secs(10))
            .await
            .unwrap()
    };
    let pair_responder = async {
        let ev = recv_presence_matching(&mut rx_b, |e| {
            matches!(
                e,
                RelayPresenceEvent::IncomingRendezvous { purpose, .. } if purpose == "pair"
            )
        })
        .await;
        let RelayPresenceEvent::IncomingRendezvous {
            peer_fp,
            purpose,
            lease,
        } = ev
        else {
            unreachable!()
        };
        assert_eq!(peer_fp, fp_a.full_hex());
        assert_eq!(purpose, "pair");
        let parsed_fp = PeerFingerprint::from_hex(&peer_fp).unwrap();
        dev_b
            .node
            .connect_via_relay_lease(
                &lease,
                parsed_fp,
                PersonalLink::Pair,
                Duration::from_secs(10),
            )
            .await
            .unwrap()
    };

    let ((pair_sa, pair_info_a), (pair_sb, pair_info_b)) =
        tokio::join!(pair_initiator, pair_responder);
    assert_eq!(pair_info_a.circuit, pair_info_b.circuit);
    assert_ne!(pair_info_a.side, pair_info_b.side);
    assert_eq!(pair_sa.personal_link(), Some(PersonalLink::Pair));
    assert_eq!(pair_sb.personal_link(), Some(PersonalLink::Pair));
    assert_ne!(pair_sa.is_outbound(), pair_sb.is_outbound());

    // `PersonalLink::Pair` MUST NOT pollute global `TrustStore` before user approval!
    assert!(!dev_a.trust.is_trusted(fp_b));
    assert!(!dev_b.trust.is_trusted(fp_a));

    // Both users confirm pairing codes -> mutual signed PersonalSpace admission succeeds over relay!
    tokio::try_join!(dev_a.admit(&pair_sa), dev_b.admit(&pair_sb)).unwrap();
    assert!(dev_a.space.joined() && dev_b.space.joined());
    assert_eq!(dev_a.space.devices().len(), 1);
    assert_eq!(dev_b.space.devices().len(), 1);
    assert_eq!(dev_a.space.devices()[0].fingerprint, fp_b.full_hex());
    assert_eq!(dev_b.space.devices()[0].fingerprint, fp_a.full_hex());
    assert!(dev_a.space.allows(&fp_b.full_hex()));
    assert!(dev_b.space.allows(&fp_a.full_hex()));

    // Sync approved roster fingerprints into `TrustStore` (mirroring app runtime), retire the
    // initial `Pair` session, and reconnect cleanly via `PersonalLink::Resume`.
    dev_a
        .trust
        .sync_approved_codes(dev_a.space.devices().into_iter().map(|p| p.fingerprint));
    dev_b
        .trust
        .sync_approved_codes(dev_b.space.devices().into_iter().map(|p| p.fingerprint));
    pair_sa.close("initial pair complete");
    pair_sb.close("initial pair complete");

    let resume_dial = dev_a.node.resume_via_public_relay(
        &ep_acc1,
        fp_b,
        Some(120),
        true,
        Duration::from_secs(10),
    );
    let resume_answer = async {
        let ev = recv_presence_matching(&mut rx_b, |e| {
            matches!(
                e,
                RelayPresenceEvent::IncomingRendezvous { purpose, .. } if purpose == "control"
            )
        })
        .await;
        let RelayPresenceEvent::IncomingRendezvous { peer_fp, lease, .. } = ev else {
            unreachable!()
        };
        let parsed_fp = PeerFingerprint::from_hex(&peer_fp).unwrap();
        dev_b
            .node
            .resume_via_relay_lease(&lease, parsed_fp, Duration::from_secs(10))
            .await
    };
    let ((res_sa, _), (res_sb, _)) = tokio::try_join!(resume_dial, resume_answer).unwrap();
    assert_eq!(res_sa.personal_link(), Some(PersonalLink::Resume));
    assert_eq!(res_sb.personal_link(), Some(PersonalLink::Resume));
    tokio::try_join!(dev_a.admit(&res_sa), dev_b.admit(&res_sb)).unwrap();
    let ping = DatagramFrame::Ping {
        seq: 42,
        sent_at_us: 777,
    };
    res_sa.send_datagram(&ping).unwrap();
    assert_eq!(res_sb.recv_datagram().await.unwrap(), ping);
    res_sa.close("done");
    res_sb.close("done");

    // 5. Per-account `"pair"` rate limiting (max 12 allocations per 60s window -> HTTP 429),
    //    without blocking `"control"` on the same account or `"pair"` on other accounts.
    //    First allocation also verifies opposite-side coalescing (`replace = false`) shares one slot.
    let first_a = rendezvous_pair_via_relay(&ep_acc3, fp_a, fp_b, Some(60), false)
        .await
        .unwrap();
    let first_b = rendezvous_pair_via_relay(&ep_acc3, fp_b, fp_a, Some(60), false)
        .await
        .unwrap();
    assert_eq!(first_a.circuit, first_b.circuit);
    for _ in 1..12 {
        rendezvous_pair_via_relay(&ep_acc3, fp_a, fp_b, Some(60), true)
            .await
            .expect("within 12 pair allocations/60s");
    }
    let limited_err = rendezvous_pair_via_relay(&ep_acc3, fp_a, fp_b, Some(60), true)
        .await
        .expect_err("13th pair allocation in 60s window must return HTTP 429")
        .to_string();
    assert!(
        limited_err.contains("429"),
        "expected HTTP 429 on 13th pair allocation, got: {limited_err}"
    );
    assert!(!limited_err.contains(token_acc3));

    // `"control"` on Account 3 and `"pair"` on Account 2 remain unaffected!
    rendezvous_via_relay_purpose(&ep_acc3, fp_a, fp_b, "control", Some(60), true)
        .await
        .expect("control purpose must still succeed when pair window is saturated");
    rendezvous_pair_via_relay(&ep_acc2, fp_acc2, fp_b, Some(60), true)
        .await
        .expect("other tenant account pair window must be independent");

    h_a.stop();
    h_b.stop();
    h_acc2.stop();
    let _ = server.shutdown().await;
}
