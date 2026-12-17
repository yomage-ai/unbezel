use std::{
    net::{Ipv4Addr, SocketAddr},
    time::{Duration, Instant},
};

use tokio::time::timeout;
use unbezel_proto::{
    ControlMessage, DatagramFrame, DeviceCapabilities, DeviceId, DeviceInfo, DeviceRole,
    DisplaySpec, KeyCode, KeyState, Platform,
};
use unbezel_transport::{
    LinkEvent, ManagedPeerLink, NodeIdentity, QuicConfig, QuicNode, ReconnectPolicy, TrustStore,
};

fn sample_device(id: &str, platform: Platform) -> DeviceInfo {
    DeviceInfo::new(
        DeviceId::new(id),
        format!("Device {id}"),
        platform,
        DeviceRole::Control,
        DisplaySpec::from_diagonal_inches(2560, 1440, 27.0, 1.5),
        DeviceCapabilities::desktop_full(),
    )
}

#[tokio::test]
async fn mutual_tls_pinned_trust_rejects_unknown_and_accepts_pinned() {
    let win_id = NodeIdentity::generate("win").unwrap();
    let mac_id = NodeIdentity::generate("mac").unwrap();

    let win_trust = TrustStore::pinned_only();
    let mac_trust = TrustStore::pinned_only();

    let win_node = QuicNode::bind(
        SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
        sample_device("win", Platform::Windows),
        win_id.clone(),
        win_trust.clone(),
        QuicConfig::default(),
    )
    .unwrap();
    let win_addr = win_node.local_addr().unwrap();

    let mac_node = QuicNode::bind(
        SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
        sample_device("mac", Platform::MacOs),
        mac_id.clone(),
        mac_trust.clone(),
        QuicConfig::default(),
    )
    .unwrap();

    // 1. Untrusted peer must be rejected during TLS handshake.
    let accept_task = tokio::spawn({
        let node = win_node.clone();
        async move { node.accept().await }
    });
    let rejected = timeout(Duration::from_secs(2), mac_node.connect(win_addr))
        .await
        .expect("connect attempt finishes");
    assert!(rejected.is_err(), "untrusted peer must be rejected");
    let _ = timeout(Duration::from_secs(1), accept_task).await;

    // 2. Pin each other's fingerprints -> mutual-TLS handshake & Hello succeed.
    win_trust.trust(mac_id.fingerprint());
    mac_trust.trust(win_id.fingerprint());

    let accept_task = tokio::spawn({
        let node = win_node.clone();
        async move { node.accept().await }
    });
    let mac_session = timeout(Duration::from_secs(2), mac_node.connect(win_addr))
        .await
        .expect("connect timeout")
        .expect("pinned peer connects");
    let win_session = timeout(Duration::from_secs(2), accept_task)
        .await
        .expect("accept timeout")
        .expect("join ok")
        .expect("accept ok")
        .expect("session present");

    assert_eq!(mac_session.remote_device().id, DeviceId::new("win"));
    assert_eq!(win_session.remote_device().id, DeviceId::new("mac"));
    assert_eq!(mac_session.remote_fingerprint(), win_id.fingerprint());
    assert_eq!(win_session.remote_fingerprint(), mac_id.fingerprint());

    win_node.close("test done");
    mac_node.close("test done");
}

#[tokio::test]
async fn three_lanes_datagram_control_and_bulk_operate_concurrently() {
    let win_id = NodeIdentity::generate("win").unwrap();
    let mac_id = NodeIdentity::generate("mac").unwrap();

    let win_node = QuicNode::bind(
        SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
        sample_device("win", Platform::Windows),
        win_id,
        TrustStore::allow_pairing_tofu(),
        QuicConfig::default(),
    )
    .unwrap();
    let win_addr = win_node.local_addr().unwrap();

    let mac_node = QuicNode::bind(
        SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
        sample_device("mac", Platform::MacOs),
        mac_id,
        TrustStore::allow_pairing_tofu(),
        QuicConfig::default(),
    )
    .unwrap();

    let accept_task = tokio::spawn({
        let node = win_node.clone();
        async move { node.accept().await.unwrap().unwrap() }
    });
    let mac_session = mac_node.connect(win_addr).await.unwrap();
    let win_session = accept_task.await.unwrap();

    // Lane 3: start a 4 MiB bulk stream transfer in background
    let bulk_recv = tokio::spawn({
        let s = win_session.clone();
        async move { s.accept_bulk_stream().await.unwrap() }
    });
    let bulk_send = tokio::spawn({
        let s = mac_session.clone();
        async move { s.send_bulk_stream(7, 4 * 1024 * 1024, 64 * 1024).await.unwrap() }
    });

    // Lane 1: send unreliable pointer datagram concurrently
    mac_session
        .send_datagram(&DatagramFrame::PointerDelta {
            seq: 99,
            dx: 14.5,
            dy: -3.5,
        })
        .unwrap();
    let recv_dg = timeout(Duration::from_secs(2), win_session.recv_datagram())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        recv_dg,
        DatagramFrame::PointerDelta {
            seq: 99,
            dx: 14.5,
            dy: -3.5,
        }
    );

    // Lane 2: send high-priority control key event concurrently
    mac_session
        .send_control(&ControlMessage::Key {
            code: KeyCode::MetaLeft,
            state: KeyState::Down,
        })
        .await
        .unwrap();
    let recv_ctrl = timeout(Duration::from_secs(2), win_session.recv_control())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(
        recv_ctrl,
        ControlMessage::Key {
            code: KeyCode::MetaLeft,
            state: KeyState::Down,
        }
    );

    let sent_stats = bulk_send.await.unwrap();
    let recv_stats = bulk_recv.await.unwrap();
    assert_eq!(sent_stats.payload_id, 7);
    assert_eq!(recv_stats.payload_id, 7);
    assert_eq!(recv_stats.bytes_transferred, 4 * 1024 * 1024);

    win_node.close("done");
    mac_node.close("done");
}

async fn rebind_node(addr: SocketAddr, id: NodeIdentity) -> QuicNode {
    for _ in 0..40 {
        if let Ok(node) = QuicNode::bind(
            addr,
            sample_device("win", Platform::Windows),
            id.clone(),
            TrustStore::allow_pairing_tofu(),
            QuicConfig::default(),
        ) {
            return node;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    panic!("failed to rebind node on {addr}");
}

async fn wait_until(
    events: &mut tokio::sync::mpsc::UnboundedReceiver<LinkEvent>,
    limit: Duration,
    mut pred: impl FnMut(&LinkEvent) -> bool,
) {
    timeout(limit, async {
        while let Some(ev) = events.recv().await {
            if pred(&ev) {
                return;
            }
        }
        panic!("event channel closed before expected event");
    })
    .await
    .expect("timed out waiting for expected LinkEvent");
}

#[tokio::test]
async fn managed_peer_link_self_heals_after_peer_restart() {
    let win_id = NodeIdentity::generate("win").unwrap();
    let mac_id = NodeIdentity::generate("mac").unwrap();

    let win_node_1 = QuicNode::bind(
        SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
        sample_device("win", Platform::Windows),
        win_id.clone(),
        TrustStore::allow_pairing_tofu(),
        QuicConfig::default(),
    )
    .unwrap();
    let win_addr = win_node_1.local_addr().unwrap();

    let mac_node = QuicNode::bind(
        SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
        sample_device("mac", Platform::MacOs),
        mac_id,
        TrustStore::allow_pairing_tofu(),
        QuicConfig::default(),
    )
    .unwrap();

    let responder_1 = tokio::spawn({
        let n = win_node_1.clone();
        async move {
            let accepted = n.accept().await;
            drop(n);
            if let Ok(Some(s)) = accepted {
                let _ = s.spawn_responder().await;
            }
        }
    });

    let (link, mut events) =
        ManagedPeerLink::spawn(mac_node.clone(), win_addr, ReconnectPolicy::default());

    wait_until(&mut events, Duration::from_secs(2), |ev| {
        matches!(ev, LinkEvent::Connected { .. })
    })
    .await;

    // Force-close server endpoint (simulates crash / Wi-Fi drop / sleep).
    win_node_1.close("simulated sleep");
    let _ = timeout(Duration::from_millis(500), win_node_1.wait_idle()).await;
    let _ = timeout(Duration::from_millis(500), responder_1).await;
    drop(win_node_1);

    wait_until(&mut events, Duration::from_secs(2), |ev| {
        matches!(ev, LinkEvent::Disconnected { .. })
    })
    .await;

    let win_node_2 = rebind_node(win_addr, win_id).await;
    let recovery_start = Instant::now();
    let responder_2 = tokio::spawn({
        let n = win_node_2.clone();
        async move {
            if let Ok(Some(s)) = n.accept().await {
                let _ = s.spawn_responder().await;
            }
        }
    });

    wait_until(&mut events, Duration::from_secs(2), |ev| {
        matches!(ev, LinkEvent::Connected { .. })
    })
    .await;

    link.send_datagram(&DatagramFrame::Ping {
        seq: 1,
        sent_at_us: 1234,
    })
    .await
    .unwrap();

    wait_until(&mut events, Duration::from_secs(1), |ev| {
        matches!(
            ev,
            LinkEvent::Datagram(DatagramFrame::Pong {
                seq: 1,
                sent_at_us: 1234
            })
        )
    })
    .await;

    let recovery_ms = recovery_start.elapsed().as_millis();
    assert!(
        recovery_ms < 1500,
        "expected fast self-heal reconnect, took {recovery_ms}ms"
    );

    link.shutdown().await;
    win_node_2.close("done");
    mac_node.close("done");
    responder_2.abort();
}
