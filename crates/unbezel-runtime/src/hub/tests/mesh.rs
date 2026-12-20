use super::*;
use crate::personal::PersonalSpace;
use unbezel_transport::PersonalLink;

/// Real QUIC links, no physical devices. Measure only primary STREAM
/// frames (both directions, counted once per pair), excluding handshakes.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "30 loopback nodes, 435 pairs and over a minute of quiet time"]
async fn idle_mesh_loopback() {
    let dir = tempfile::tempdir().unwrap();
    let mut members = Vec::new();
    let mut nodes = Vec::new();
    let mut hubs = Vec::new();
    let mut links = Vec::new();
    for i in 0..30 {
        let name = format!("mesh-{i}");
        let info = make_device(&name, Platform::Windows, 1920, 1080, 24.0);
        let identity = NodeIdentity::generate(&name).unwrap();
        let space = PersonalSpace::open(dir.path().join(&name), identity.clone()).unwrap();
        members.push((info.clone(), space.clone()));
        let node = QuicNode::bind(
            SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
            info.clone(),
            identity,
            TrustStore::allow_pairing_tofu(),
            QuicConfig::app_listener(),
        )
        .unwrap();
        let (_, bundle) = MockPlatform::create();
        let (services, _) = split_platform_bundle(bundle).unwrap();
        let mut cfg = HubConfig::new(Edge::Right, std::env::temp_dir());
        cfg.poll_local_clipboard = false;
        cfg.personal_space = Some(space);
        let hub = DeskHubRuntime::spawn(info, services, mpsc::unbounded_channel().1, cfg).unwrap();
        nodes.push(node);
        hubs.push(hub);
        for j in 0..i {
            let mode = if j == 0 {
                PersonalLink::Pair
            } else {
                PersonalLink::Resume
            };
            let (a, b) = tokio::join!(
                nodes[i].connect_personal(nodes[j].local_addr().unwrap(), mode),
                nodes[j].accept()
            );
            let (a, b) = (a.unwrap(), b.unwrap().unwrap());
            let (left, right) = tokio::join!(
                members[i].1.admit(&a, &members[i].0),
                members[j].1.admit(&b, &members[j].0)
            );
            left.unwrap();
            right.unwrap();
            links.push(a.clone());
            for (host, session) in [(i, a), (j, b)] {
                hubs[host]
                    .send(HubCommand::AddPeer {
                        session,
                        preferred_edge: None,
                        origin_mm: None,
                    })
                    .unwrap();
            }
        }
        if i == 9 || i == 29 {
            time::sleep(Duration::from_secs(if i == 9 { 2 } else { 65 })).await;
            let frames = || links.iter().map(PeerSession::stream_frames).sum::<u64>();
            let before = frames();
            let seconds = if i == 9 { 9 } else { 17 };
            time::sleep(Duration::from_secs(seconds)).await;
            let count = frames() - before;
            eprintln!(
                "{} nodes, {} pairs, {count} primary STREAM frames in {seconds}s",
                i + 1,
                links.len()
            );
            assert!(members.iter().all(|(_, space)| space.devices().len() == i));
            for hub in &hubs {
                assert_eq!(hub.client().list_peers().await.unwrap().len(), i);
            }
            assert!(links.iter().all(|s| !s.is_closed()));
            assert!(count > 0 && count < links.len() as u64 * 10);
        }
    }
    for node in nodes {
        node.close("done");
    }
    for hub in hubs {
        let _ = hub.shutdown().await;
    }
}

#[tokio::test]
async fn mixed_peers_negotiate_independently_and_focus_resumes_fast_probes() {
    let local = make_device("local", Platform::Windows, 1920, 1080, 24.0);
    let new = make_device("new", Platform::MacOs, 1920, 1080, 24.0);
    let old = make_device("old", Platform::Android, 1080, 1920, 6.0);
    let host = bind_test_node(&local);
    let newer = bind_test_node(&new);
    let legacy = bind_test_node(&old);
    let (_, bundle) = MockPlatform::create();
    let (services, _) = split_platform_bundle(bundle).unwrap();
    let mut cfg = HubConfig::new(Edge::Right, std::env::temp_dir());
    cfg.poll_local_clipboard = false;
    let hub = DeskHubRuntime::spawn(local, services, mpsc::unbounded_channel().1, cfg).unwrap();
    let connect = |node: QuicNode, edge| {
        let host = &host;
        let hub = &hub;
        async move {
            let (a, b) = tokio::join!(host.connect(node.local_addr().unwrap()), node.accept());
            hub.send(HubCommand::AddPeer {
                session: a.unwrap(),
                preferred_edge: Some(edge),
                origin_mm: None,
            })
            .unwrap();
            b.unwrap().unwrap()
        }
    };
    let a = connect(newer.clone(), Edge::Right).await;
    let b = connect(legacy.clone(), Edge::Bottom).await;
    let probe = ControlMessage::TableSyncRequest {
        circle_id: heartbeat::PROBE.into(),
    };
    time::timeout(Duration::from_secs(2), async {
        // Use a ping as a barrier for the capability message on this stream.
        while a.recv_control().await.unwrap().unwrap() != probe {}
        a.send_control(&probe).await.unwrap();
        a.send_control(&ControlMessage::Heartbeat { sent_at_ms: 77 })
            .await
            .unwrap();
        while !matches!(
            a.recv_control().await.unwrap(),
            Some(ControlMessage::HeartbeatAck { sent_at_ms: 77 })
        ) {}
        for _ in 0..3 {
            while !matches!(
                b.recv_control().await.unwrap(),
                Some(ControlMessage::Heartbeat { .. })
            ) {}
        }
        a.send_control(&ControlMessage::Heartbeat { sent_at_ms: 88 })
            .await
            .unwrap();
        loop {
            match a.recv_control().await.unwrap().unwrap() {
                ControlMessage::HeartbeatAck { sent_at_ms: 88 } => break,
                ControlMessage::Heartbeat { .. } => panic!("idle peer received a fast probe"),
                _ => {}
            }
        }
        hub.send(HubCommand::FocusDevice { target: new.id })
            .unwrap();
        while !matches!(
            a.recv_control().await.unwrap(),
            Some(ControlMessage::Heartbeat { .. })
        ) {}
    })
    .await
    .unwrap();
    let _ = hub.shutdown().await;
}
