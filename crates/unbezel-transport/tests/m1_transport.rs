use std::{
    net::{Ipv4Addr, SocketAddr},
    time::{Duration, Instant},
};

use tokio::time::timeout;
use unbezel_proto::{
    CapturedScreen, ControlMessage, DatagramFrame, DeviceCapabilities, DeviceId, DeviceInfo,
    DeviceRole, DisplaySpec, KeyCode, KeyState, PayloadId, Platform,
};
use unbezel_transport::{
    LinkEvent, ManagedPeerLink, NodeIdentity, PeerFingerprint, QuicConfig, QuicNode,
    ReceivedBulkPayload, ReconnectPolicy, TransportError, TrustMode, TrustStore,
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

#[tokio::test]
async fn dual_connection_isolation_separates_bulk_from_interactive_datagrams() {
    let win_node = QuicNode::bind(
        SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
        sample_device("win-dual", Platform::Windows),
        NodeIdentity::generate("win-dual").unwrap(),
        TrustStore::allow_pairing_tofu(),
        QuicConfig::default(),
    )
    .unwrap();
    let win_addr = win_node.local_addr().unwrap();

    let mac_node = QuicNode::bind(
        SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
        sample_device("mac-dual", Platform::MacOs),
        NodeIdentity::generate("mac-dual").unwrap(),
        TrustStore::allow_pairing_tofu(),
        QuicConfig::default(),
    )
    .unwrap();

    let (mac_session, win_session) = tokio::join!(mac_node.connect(win_addr), win_node.accept());
    let mac_session = mac_session.expect("mac connects");
    let win_session = win_session.expect("win accept ok").expect("win session");

    assert!(
        mac_session.has_dedicated_bulk_connection(),
        "client must establish dedicated bulk connection"
    );
    assert!(
        win_session.has_dedicated_bulk_connection(),
        "server must pair dedicated bulk connection before Hello reply"
    );

    let responder = win_session.clone().spawn_responder();

    let bulk_task = tokio::spawn({
        let s = mac_session.clone();
        async move {
            s.send_bulk_stream(42, 8 * 1024 * 1024, 256 * 1024)
                .await
                .expect("8 MiB bulk transfer")
        }
    });

    for seq in 0..80u32 {
        mac_session
            .send_datagram(&DatagramFrame::Ping {
                seq,
                sent_at_us: seq,
            })
            .expect("send ping");
        let pong = timeout(Duration::from_secs(1), async {
            loop {
                if let Ok(DatagramFrame::Pong { seq: r_seq, .. }) =
                    mac_session.recv_datagram().await
                    && r_seq == seq
                {
                    return r_seq;
                }
            }
        })
        .await
        .expect("pong within 1s under 8 MiB bulk flood");
        assert_eq!(pong, seq);
    }

    let stats = bulk_task.await.expect("bulk join");
    assert_eq!(stats.payload_id, 42);
    assert_eq!(stats.bytes_transferred, 8 * 1024 * 1024);

    // Closing the session must close both interactive and bulk connections cleanly.
    mac_session.close("isolation test done");
    let closed_err = timeout(Duration::from_secs(2), win_session.recv_datagram())
        .await
        .expect("close propagates promptly")
        .expect_err("datagram recv must fail after peer close");
    assert!(
        closed_err.is_connection_closed(),
        "expected connection-closed error, got {closed_err:?}"
    );

    responder.abort();
    win_node.close("done");
    mac_node.close("done");
    win_node.wait_idle().await;
    mac_node.wait_idle().await;
}

fn unique_test_dir(prefix: &str) -> std::path::PathBuf {
    std::env::temp_dir().join(format!(
        "unbezel-{prefix}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos())
    ))
}

#[tokio::test]
async fn node_identity_load_or_generate_and_pinned_only_with_from_hex() {
    let dir = unique_test_dir("id-persist");
    let id_path = dir.join("identity.pem");

    let win_id_1 = NodeIdentity::load_or_generate(&id_path, "win-host").expect("generate identity");
    let win_id_2 =
        NodeIdentity::load_or_generate(&id_path, "win-host-renamed").expect("reload identity");
    assert_eq!(win_id_1.fingerprint(), win_id_2.fingerprint());

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = std::fs::metadata(&id_path)
            .expect("identity metadata")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600, "identity file must be restricted to 0600");
    }

    let hex_lower = win_id_1.fingerprint().full_hex();
    let hex_upper = hex_lower.to_ascii_uppercase();
    assert_eq!(
        PeerFingerprint::from_hex(&hex_lower),
        Some(win_id_1.fingerprint())
    );
    assert_eq!(
        PeerFingerprint::from_hex(&format!("  {hex_upper}\n")),
        Some(win_id_1.fingerprint())
    );
    assert_eq!(PeerFingerprint::from_hex("deadbeef"), None);
    assert_eq!(PeerFingerprint::from_hex(&"z".repeat(64)), None);

    // Switch trust stores from TOFU to PinnedOnly via `set_mode` and verify pinning via `from_hex`.
    let mac_id = NodeIdentity::generate("mac-client").expect("mac identity");
    let win_trust = TrustStore::allow_pairing_tofu();
    let mac_trust = TrustStore::allow_pairing_tofu();
    win_trust.set_mode(TrustMode::PinnedOnly);
    mac_trust.set_mode(TrustMode::PinnedOnly);

    let win_node = QuicNode::bind(
        SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
        sample_device("win-host", Platform::Windows),
        win_id_2.clone(),
        win_trust.clone(),
        QuicConfig::default(),
    )
    .unwrap();
    let win_addr = win_node.local_addr().unwrap();

    let mac_node = QuicNode::bind(
        SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
        sample_device("mac-client", Platform::MacOs),
        mac_id.clone(),
        mac_trust.clone(),
        QuicConfig::default(),
    )
    .unwrap();

    // Unpinned peer rejected in PinnedOnly mode.
    let accept_reject = tokio::spawn({
        let n = win_node.clone();
        async move { n.accept().await }
    });
    let rejected = timeout(Duration::from_secs(2), mac_node.connect(win_addr))
        .await
        .expect("reject attempt completes");
    assert!(rejected.is_err(), "unpinned peer must be rejected");
    let _ = timeout(Duration::from_secs(1), accept_reject).await;

    // Pin using `PeerFingerprint::from_hex` and verify dual-connection handshake succeeds.
    let parsed_win_fp = PeerFingerprint::from_hex(&win_id_1.fingerprint().full_hex()).unwrap();
    let parsed_mac_fp = PeerFingerprint::from_hex(&mac_id.fingerprint().full_hex()).unwrap();
    mac_trust.trust(parsed_win_fp);
    win_trust.trust(parsed_mac_fp);

    let (mac_s, win_s) = timeout(
        Duration::from_secs(2),
        async { tokio::join!(mac_node.connect(win_addr), win_node.accept()) },
    )
    .await
    .expect("pinned connect completes");
    let mac_s = mac_s.expect("pinned client connects");
    let win_s = win_s.expect("pinned server accepts").expect("session");
    assert_eq!(mac_s.remote_fingerprint(), parsed_win_fp);
    assert_eq!(win_s.remote_fingerprint(), parsed_mac_fp);
    assert!(mac_s.has_dedicated_bulk_connection());
    assert!(win_s.has_dedicated_bulk_connection());

    win_node.close("done");
    mac_node.close("done");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn transport_error_is_connection_closed_classifies_variants() {
    assert!(TransportError::Disconnected.is_connection_closed());
    assert!(!TransportError::Handshake("bad tag".to_owned()).is_connection_closed());
    assert!(!TransportError::Tls("cert err".to_owned()).is_connection_closed());
    assert!(
        !TransportError::Io(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "disk err"
        ))
        .is_connection_closed()
    );
}

fn verify_concurrent_bulk_results(
    results: Vec<Result<ReceivedBulkPayload, TransportError>>,
    expected_file_hash: &str,
    clip_bytes: &[u8],
) {
    let mut saw_stream_err = false;
    let mut saw_file = false;
    let mut saw_shot = false;
    let mut saw_clip = false;

    for res in results {
        match res {
            Err(e) => {
                assert!(
                    !e.is_connection_closed(),
                    "per-stream traversal error must not be classified as connection closed: {e:?}"
                );
                saw_stream_err = true;
            }
            Ok(ReceivedBulkPayload::ShelfFile {
                payload_id,
                blake3_hex,
                saved_path,
                bytes_transferred,
                ..
            }) => {
                assert_eq!(payload_id, PayloadId(2));
                assert_eq!(bytes_transferred, 4 * 1024 * 1024);
                assert_eq!(blake3_hex, expected_file_hash);
                assert!(saved_path.exists());
                saw_file = true;
            }
            Ok(ReceivedBulkPayload::Screenshot {
                request_id, bytes, ..
            }) => {
                assert_eq!(request_id, 77);
                assert_eq!(bytes.len(), 32 * 1024);
                saw_shot = true;
            }
            Ok(ReceivedBulkPayload::Clipboard {
                offer_id, bytes, ..
            }) => {
                assert_eq!(offer_id, PayloadId(3));
                assert_eq!(bytes, clip_bytes);
                saw_clip = true;
            }
            Ok(other) => panic!("unexpected payload: {other:?}"),
        }
    }

    assert!(saw_stream_err, "expected path traversal stream error");
    assert!(saw_file, "expected 4 MiB shelf file");
    assert!(saw_shot, "expected screenshot payload");
    assert!(saw_clip, "expected clipboard payload");
}

#[tokio::test]
async fn accept_bulk_stream_handle_runs_concurrent_readers_and_classifies_errors() {
    let dir = unique_test_dir("bulk-handle");
    let inbox = dir.join("inbox");
    tokio::fs::create_dir_all(&inbox).await.unwrap();

    let src_file = dir.join("sample_4mb.bin");
    let file_bytes: Vec<u8> = (0..(4 * 1024 * 1024)).map(|i| (i % 251) as u8).collect();
    let expected_file_hash = blake3::hash(&file_bytes).to_hex().to_string();
    tokio::fs::write(&src_file, &file_bytes).await.unwrap();

    let tiny_file = dir.join("tiny.txt");
    tokio::fs::write(&tiny_file, b"traversal-check")
        .await
        .unwrap();

    let win_node = QuicNode::bind(
        SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
        sample_device("win-bulk", Platform::Windows),
        NodeIdentity::generate("win-bulk").unwrap(),
        TrustStore::allow_pairing_tofu(),
        QuicConfig::default(),
    )
    .unwrap();
    let win_addr = win_node.local_addr().unwrap();

    let mac_node = QuicNode::bind(
        SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
        sample_device("mac-bulk", Platform::MacOs),
        NodeIdentity::generate("mac-bulk").unwrap(),
        TrustStore::allow_pairing_tofu(),
        QuicConfig::default(),
    )
    .unwrap();

    let (mac_session, win_session) = tokio::join!(mac_node.connect(win_addr), win_node.accept());
    let mac_session = mac_session.unwrap();
    let win_session = win_session.unwrap().unwrap();

    let receiver_loop = tokio::spawn({
        let s = win_session.clone();
        let inbox = inbox.clone();
        async move {
            let mut tasks = Vec::new();
            for _ in 0..4 {
                let handle = s.accept_bulk_stream_handle().await.expect("accept handle");
                let dir = inbox.clone();
                tasks.push(tokio::spawn(async move { handle.receive(&dir).await }));
            }
            let mut results = Vec::new();
            for t in tasks {
                results.push(t.await.expect("reader task join"));
            }
            results
        }
    });

    // 1. Path-traversal stream must fail stream-only, NOT close the session.
    let _ = mac_session
        .send_shelf_file_bulk(PayloadId(1), "../escape.txt".to_owned(), &tiny_file)
        .await;

    // 2. Concurrent 4 MiB file + screenshot + clipboard on the same session.
    let shot = CapturedScreen {
        request_id: 77,
        width: 320,
        height: 180,
        logical_width: 320,
        logical_height: 180,
        scale_factor: 1.0,
        mime_type: "image/png".to_owned(),
        bytes: vec![0x89u8; 32 * 1024],
    };
    let clip_bytes = b"concurrent-clipboard-ok".to_vec();

    let (f_res, s_res, c_res) = tokio::join!(
        mac_session.send_shelf_file_bulk(
            PayloadId(2),
            "nested/sample_4mb.bin".to_owned(),
            &src_file,
        ),
        mac_session.send_screenshot_bulk(&shot),
        mac_session.send_clipboard_bulk(PayloadId(3), "text/plain".to_owned(), &clip_bytes),
    );
    assert_eq!(f_res.expect("file send ok").blake3_hex, expected_file_hash);
    s_res.expect("screenshot send ok");
    c_res.expect("clipboard send ok");

    let results = timeout(Duration::from_secs(5), receiver_loop)
        .await
        .expect("concurrent readers finish")
        .expect("loop join ok");
    verify_concurrent_bulk_results(results, &expected_file_hash, &clip_bytes);
    assert!(
        !dir.join("escape.txt").exists(),
        "path traversal must never escape inbox_dir"
    );

    // After closing session, `accept_bulk_stream_handle` must report `is_connection_closed() == true`.
    mac_session.close("finished");
    let closed_err = timeout(Duration::from_secs(2), win_session.accept_bulk_stream_handle())
        .await
        .expect("accept wakes on close")
        .expect_err("accept must fail after close");
    assert!(
        closed_err.is_connection_closed(),
        "expected connection closed error, got {closed_err:?}"
    );

    win_node.close("done");
    mac_node.close("done");
    let _ = tokio::fs::remove_dir_all(&dir).await;
}

#[tokio::test]
async fn concurrent_shelf_files_with_the_same_name_are_both_kept() {
    let dir = unique_test_dir("same-name-bulk");
    let inbox = dir.join("inbox");
    tokio::fs::create_dir_all(&inbox).await.unwrap();

    let src_a = dir.join("src_a.bin");
    let src_b = dir.join("src_b.bin");
    let bytes_a = vec![0xAAu8; 2 * 1024 * 1024];
    let bytes_b = vec![0x55u8; 2 * 1024 * 1024];
    let hash_a = blake3::hash(&bytes_a).to_hex().to_string();
    let hash_b = blake3::hash(&bytes_b).to_hex().to_string();
    tokio::fs::write(&src_a, &bytes_a).await.unwrap();
    tokio::fs::write(&src_b, &bytes_b).await.unwrap();

    let win_node = QuicNode::bind(
        SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
        sample_device("win-same", Platform::Windows),
        NodeIdentity::generate("win-same").unwrap(),
        TrustStore::allow_pairing_tofu(),
        QuicConfig::default(),
    )
    .unwrap();
    let win_addr = win_node.local_addr().unwrap();

    let mac_node = QuicNode::bind(
        SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
        sample_device("mac-same", Platform::MacOs),
        NodeIdentity::generate("mac-same").unwrap(),
        TrustStore::allow_pairing_tofu(),
        QuicConfig::default(),
    )
    .unwrap();

    let (mac_session, win_session) = tokio::join!(mac_node.connect(win_addr), win_node.accept());
    let mac_session = mac_session.unwrap();
    let win_session = win_session.unwrap().unwrap();

    let recv_loop = tokio::spawn({
        let s = win_session.clone();
        let inbox = inbox.clone();
        async move {
            let h1 = s.accept_bulk_stream_handle().await.unwrap();
            let h2 = s.accept_bulk_stream_handle().await.unwrap();
            let d1 = inbox.clone();
            let t1 = tokio::spawn(async move { h1.receive(&d1).await });
            let t2 = tokio::spawn(async move { h2.receive(&inbox).await });
            (t1.await.unwrap(), t2.await.unwrap())
        }
    });

    let (send_a, send_b) = tokio::join!(
        mac_session.send_shelf_file_bulk(PayloadId(101), "shared/report.bin".to_owned(), &src_a),
        mac_session.send_shelf_file_bulk(PayloadId(102), "shared/report.bin".to_owned(), &src_b),
    );
    assert_eq!(send_a.unwrap().blake3_hex, hash_a);
    assert_eq!(send_b.unwrap().blake3_hex, hash_b);

    let (r1, r2) = timeout(Duration::from_secs(5), recv_loop)
        .await
        .expect("both concurrent same-name transfers finish")
        .unwrap();

    let mut landed = Vec::new();
    for res in [r1, r2] {
        match res.expect("same-name shelf stream must not fail due to .part collision") {
            ReceivedBulkPayload::ShelfFile {
                saved_path,
                blake3_hex,
                ..
            } => {
                let on_disk = tokio::fs::read(&saved_path).await.unwrap();
                assert_eq!(blake3::hash(&on_disk).to_hex().to_string(), blake3_hex);
                landed.push(blake3_hex);
            }
            other => panic!("unexpected payload: {other:?}"),
        }
    }
    landed.sort();
    let mut expected = vec![hash_a, hash_b];
    expected.sort();
    assert_eq!(landed, expected);

    // Nothing else may remain, such as a `.part` file.
    let mut names = Vec::new();
    let mut entries = tokio::fs::read_dir(inbox.join("shared")).await.unwrap();
    while let Some(entry) = entries.next_entry().await.unwrap() {
        names.push(entry.file_name().into_string().unwrap());
    }
    names.sort();
    assert_eq!(names, ["report (2).bin", "report.bin"]);

    win_node.close("done");
    mac_node.close("done");
    let _ = tokio::fs::remove_dir_all(&dir).await;
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn zero_rtt_warm_reconnect_succeeds_and_rejects_revoked_peer_with_cached_ticket() {
    let srv_id = NodeIdentity::generate("srv-0rtt").unwrap();
    let cli_id = NodeIdentity::generate("cli-0rtt").unwrap();
    let srv_trust = TrustStore::allow_pairing_tofu();
    let cli_trust = TrustStore::allow_pairing_tofu();

    let srv_node = QuicNode::bind(
        SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
        sample_device("srv-0rtt", Platform::Windows),
        srv_id.clone(),
        srv_trust.clone(),
        QuicConfig::default(),
    )
    .unwrap();
    let srv_addr = srv_node.local_addr().unwrap();

    let cli_node = QuicNode::bind(
        SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
        sample_device("cli-0rtt", Platform::MacOs),
        cli_id.clone(),
        cli_trust.clone(),
        QuicConfig::default(),
    )
    .unwrap();

    // 1. Cold handshake: 1-RTT, is_outbound distinguishes client vs server.
    let (cli_s1, srv_s1) = tokio::join!(cli_node.connect(srv_addr), srv_node.accept());
    let cli_s1 = cli_s1.expect("cold connect succeeds");
    let srv_s1 = srv_s1.expect("cold accept ok").expect("cold session");
    assert!(cli_s1.is_outbound());
    assert!(!srv_s1.is_outbound());
    assert!(!cli_s1.used_zero_rtt(), "first cold connect cannot use 0-RTT");
    assert!(cli_s1.has_dedicated_bulk_connection());
    assert!(srv_s1.has_dedicated_bulk_connection());

    // Wait briefly for post-handshake TLS 1.3 NewSessionTickets to arrive.
    tokio::time::sleep(Duration::from_millis(15)).await;
    cli_s1.close("warm drop");
    srv_s1.close("warm drop");

    // 2. Warm reconnect to the same server: must achieve true 0-RTT!
    let t0 = Instant::now();
    let (cli_s2, srv_s2) = tokio::join!(cli_node.connect(srv_addr), srv_node.accept());
    let warm_ms = t0.elapsed().as_secs_f64() * 1000.0;
    let cli_s2 = cli_s2.expect("warm reconnect succeeds");
    let srv_s2 = srv_s2.expect("warm accept ok").expect("warm session");
    assert!(
        cli_s2.used_zero_rtt(),
        "warm reconnect with cached ticket must achieve used_zero_rtt() == true (took {warm_ms:.2}ms)"
    );
    assert!(cli_s2.is_outbound());
    assert!(!srv_s2.is_outbound());
    assert!(cli_s2.has_dedicated_bulk_connection());
    assert!(srv_s2.has_dedicated_bulk_connection());

    tokio::time::sleep(Duration::from_millis(15)).await;
    cli_s2.close("rebind drop");
    srv_s2.close("rebind drop");
    drop(srv_s1);
    drop(srv_s2);
    srv_node.close("rebind");
    let _ = timeout(Duration::from_millis(500), srv_node.wait_idle()).await;
    drop(srv_node);

    // 3. Rebind server with SAME NodeIdentity -> warm 0-RTT still succeeds across rebind!
    let mut srv_node_2 = None;
    for _ in 0..40 {
        if let Ok(n) = QuicNode::bind(
            srv_addr,
            sample_device("srv-0rtt", Platform::Windows),
            srv_id.clone(),
            srv_trust.clone(),
            QuicConfig::default(),
        ) {
            srv_node_2 = Some(n);
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let srv_node_2 = srv_node_2.expect("rebind server on same addr");
    let t1 = Instant::now();
    let (cli_s3, srv_s3) = tokio::join!(cli_node.connect(srv_addr), srv_node_2.accept());
    let rebind_ms = t1.elapsed().as_secs_f64() * 1000.0;
    let cli_s3 = cli_s3.expect("rebind 0-RTT reconnect succeeds");
    let srv_s3 = srv_s3.expect("rebind accept ok").expect("rebind session");
    assert!(
        cli_s3.used_zero_rtt(),
        "rebind with same NodeIdentity must achieve used_zero_rtt() == true (took {rebind_ms:.2}ms)"
    );

    tokio::time::sleep(Duration::from_millis(15)).await;
    cli_s3.close("pre-revoke");
    srv_s3.close("pre-revoke");

    // 4. Server revokes client while client STILL holds a cached 0-RTT ticket -> MUST be rejected!
    srv_trust.revoke(cli_id.fingerprint());
    let srv_accept_revoked = tokio::spawn({
        let n = srv_node_2.clone();
        async move { n.accept().await }
    });
    let revoked_res = timeout(Duration::from_secs(2), cli_node.connect(srv_addr))
        .await
        .expect("revoked connect attempt finishes");
    assert!(
        revoked_res.is_err(),
        "server-revoked peer must be rejected even with a cached 0-RTT ticket"
    );
    let _ = timeout(Duration::from_secs(1), srv_accept_revoked).await;

    // 5. Re-trust client, acquire fresh ticket, then CLIENT revokes SERVER -> MUST be rejected!
    srv_trust.trust(cli_id.fingerprint());
    let (cli_s4, srv_s4) = tokio::join!(cli_node.connect(srv_addr), srv_node_2.accept());
    let cli_s4 = cli_s4.expect("re-trusted connect ok");
    let srv_s4 = srv_s4.expect("re-trusted accept ok").expect("session");
    tokio::time::sleep(Duration::from_millis(15)).await;
    cli_s4.close("pre-client-revoke");
    srv_s4.close("pre-client-revoke");

    cli_trust.revoke(srv_id.fingerprint());
    let srv_accept_2 = tokio::spawn({
        let n = srv_node_2.clone();
        async move { n.accept().await }
    });
    let client_revoked_res = timeout(Duration::from_secs(2), cli_node.connect(srv_addr))
        .await
        .expect("client-revoked attempt finishes");
    assert!(
        client_revoked_res.is_err(),
        "client-revoked server must be rejected post-handshake even with cached 0-RTT ticket"
    );
    let _ = timeout(Duration::from_millis(500), srv_accept_2).await;

    srv_node_2.close("done");
    cli_node.close("done");
}

#[tokio::test]
async fn happy_eyeballs_connect_best_skips_blackhole_and_races_candidates() {
    // Bind a silent UDP blackhole socket that never replies to QUIC Initial packets.
    let blackhole = std::net::UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let blackhole_addr = blackhole.local_addr().unwrap();

    let srv_node = QuicNode::bind(
        SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
        sample_device("he-srv", Platform::Windows),
        NodeIdentity::generate("he-srv").unwrap(),
        TrustStore::allow_pairing_tofu(),
        QuicConfig::default(),
    )
    .unwrap();
    let srv_addr = srv_node.local_addr().unwrap();

    let cli_node = QuicNode::bind(
        SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
        sample_device("he-cli", Platform::MacOs),
        NodeIdentity::generate("he-cli").unwrap(),
        TrustStore::allow_pairing_tofu(),
        QuicConfig::default(),
    )
    .unwrap();

    // Empty slice must fail fast.
    assert!(cli_node.connect_best(&[]).await.is_err());

    // Blackhole first, live server second -> Happy Eyeballs 25ms stagger must win promptly!
    let accept_task = tokio::spawn({
        let n = srv_node.clone();
        async move { n.accept().await.unwrap().unwrap() }
    });
    let started = Instant::now();
    let cli_session = timeout(
        Duration::from_secs(2),
        cli_node.connect_best(&[blackhole_addr, srv_addr, blackhole_addr]),
    )
    .await
    .expect("connect_best did not hang on blackhole")
    .expect("connect_best connected to live candidate");
    let elapsed_ms = started.elapsed().as_millis();
    let srv_session = timeout(Duration::from_secs(2), accept_task)
        .await
        .expect("server accept finished")
        .expect("accept join");

    assert_eq!(cli_session.remote_addr(), srv_addr);
    assert!(cli_session.is_outbound());
    assert!(!srv_session.is_outbound());
    assert!(
        elapsed_ms < 500,
        "expected fast Happy Eyeballs failover over blackhole, took {elapsed_ms}ms"
    );

    cli_session.close("done");
    srv_session.close("done");

    // Racing two live endpoints: fastest wins and slower runner is cleanly closed/cancelled.
    let srv_node_2 = QuicNode::bind(
        SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
        sample_device("he-srv-2", Platform::Windows),
        NodeIdentity::generate("he-srv-2").unwrap(),
        TrustStore::allow_pairing_tofu(),
        QuicConfig::default(),
    )
    .unwrap();
    let srv_addr_2 = srv_node_2.local_addr().unwrap();

    let a1 = tokio::spawn({
        let n = srv_node.clone();
        async move { n.accept().await }
    });
    let a2 = tokio::spawn({
        let n = srv_node_2.clone();
        async move { n.accept().await }
    });
    let raced = timeout(
        Duration::from_secs(2),
        cli_node.connect_best(&[srv_addr, srv_addr_2]),
    )
    .await
    .expect("two-live race completes")
    .expect("two-live race succeeds");
    assert!(raced.remote_addr() == srv_addr || raced.remote_addr() == srv_addr_2);
    raced.close("done");
    let _ = timeout(Duration::from_millis(200), a1).await;
    let _ = timeout(Duration::from_millis(200), a2).await;

    srv_node_2.close("done");
    srv_node.close("done");
    cli_node.close("done");
    drop(blackhole);
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn striped_large_file_and_adaptive_lz4_bulk_verify_blake3() {
    let dir = unique_test_dir("w2-striped-lz4");
    let inbox = dir.join("inbox");
    tokio::fs::create_dir_all(&inbox).await.unwrap();

    // 1. 16 MiB + 137 bytes incompressible (odd size!) triggers 4-stream striping with raw bypass.
    let odd_len = 16 * 1024 * 1024 + 137;
    let mut state: u64 = 0xD1B5_4A32_D192_ED03;
    let mut incomp = vec![0u8; odd_len];
    for chunk in incomp.chunks_mut(8) {
        state ^= state >> 12;
        state ^= state << 25;
        state ^= state >> 27;
        let bytes = state.wrapping_mul(0x2545_F491_4F6C_DD1D).to_le_bytes();
        chunk.copy_from_slice(&bytes[..chunk.len()]);
    }
    let expected_incomp_hash = blake3::hash(&incomp).to_hex().to_string();
    let incomp_path = dir.join("incomp_16mb_odd.bin");
    tokio::fs::write(&incomp_path, &incomp).await.unwrap();

    // 2. 16 MiB compressible structured JSONL triggers 4-stream striping + adaptive LZ4 V2.
    let mut comp = Vec::with_capacity(16 * 1024 * 1024);
    let mut seq = 0u64;
    while comp.len() < 16 * 1024 * 1024 {
        use std::io::Write as _;
        let mut line = Vec::with_capacity(192);
        let _ = writeln!(
            line,
            "{{\"ts\":\"2026-12-19T09:00:{:02}.{:03}Z\",\"level\":\"INFO\",\"req_id\":{seq},\"event\":\"pointer_sync\",\"status\":\"ok\",\"msg\":\"dispatched frame\"}}",
            seq % 60,
            (seq * 13) % 1000
        );
        let take = line.len().min(16 * 1024 * 1024 - comp.len());
        comp.extend_from_slice(&line[..take]);
        seq += 1;
    }
    let expected_comp_hash = blake3::hash(&comp).to_hex().to_string();
    let comp_path = dir.join("comp_16mb.jsonl");
    tokio::fs::write(&comp_path, &comp).await.unwrap();

    let win_node = QuicNode::bind(
        SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
        sample_device("win-stripe", Platform::Windows),
        NodeIdentity::generate("win-stripe").unwrap(),
        TrustStore::allow_pairing_tofu(),
        QuicConfig::default(),
    )
    .unwrap();
    let win_addr = win_node.local_addr().unwrap();
    let mac_node = QuicNode::bind(
        SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
        sample_device("mac-stripe", Platform::MacOs),
        NodeIdentity::generate("mac-stripe").unwrap(),
        TrustStore::allow_pairing_tofu(),
        QuicConfig::default(),
    )
    .unwrap();

    let (mac_s, win_s) = tokio::join!(mac_node.connect(win_addr), win_node.accept());
    let mac_s = mac_s.unwrap();
    let win_s = win_s.unwrap().unwrap();

    // Test A: `accept_typed_bulk` cancel-safety with concurrent 16 MiB + 137 striped file AND
    // unrelated clipboard payload arriving concurrently — neither payload may be dropped.
    let side_clip = b"concurrent-side-clipboard-must-never-be-lost".to_vec();
    let side_clip_hash = blake3::hash(&side_clip).to_hex().to_string();
    let recv_a = tokio::spawn({
        let s = win_s.clone();
        let inbox = inbox.clone();
        async move {
            let p1 = s.accept_typed_bulk(&inbox).await?;
            let p2 = s.accept_typed_bulk(&inbox).await?;
            Ok::<(ReceivedBulkPayload, ReceivedBulkPayload), TransportError>((p1, p2))
        }
    });
    let (sent_a, sent_side) = tokio::join!(
        mac_s.send_shelf_file_bulk(PayloadId(501), "striped/odd.bin".to_owned(), &incomp_path),
        mac_s.send_clipboard_bulk(PayloadId(505), "text/plain".to_owned(), &side_clip),
    );
    let sent_a = sent_a.expect("send odd striped file");
    assert_eq!(sent_a.blake3_hex, expected_incomp_hash);
    assert_eq!(sent_a.bytes_transferred, odd_len as u64);
    assert_eq!(sent_side.expect("send side clip").blake3_hex, side_clip_hash);

    let (p1, p2) = timeout(Duration::from_secs(10), recv_a)
        .await
        .expect("recv odd striped + side clip timeout")
        .unwrap()
        .expect("recv odd striped + side clip ok");
    let mut saw_odd_file = false;
    let mut saw_side_clip = false;
    for payload in [p1, p2] {
        match payload {
            ReceivedBulkPayload::ShelfFile {
                payload_id,
                saved_path,
                bytes_transferred,
                blake3_hex,
                ..
            } => {
                assert_eq!(payload_id, PayloadId(501));
                assert_eq!(bytes_transferred, odd_len as u64);
                assert_eq!(blake3_hex, expected_incomp_hash);
                let disk_bytes = tokio::fs::read(&saved_path).await.unwrap();
                assert_eq!(
                    blake3::hash(&disk_bytes).to_hex().as_str(),
                    expected_incomp_hash
                );
                saw_odd_file = true;
            }
            ReceivedBulkPayload::Clipboard {
                offer_id,
                bytes,
                blake3_hex,
                ..
            } => {
                assert_eq!(offer_id, PayloadId(505));
                assert_eq!(bytes, side_clip);
                assert_eq!(blake3_hex, side_clip_hash);
                saw_side_clip = true;
            }
            other => panic!("unexpected payload: {other:?}"),
        }
    }
    assert!(saw_odd_file && saw_side_clip);

    // Test B: `accept_bulk_stream_handle` loop with 16 MiB compressible JSONL + traversal fault + compressible clipboard.
    let recv_b = tokio::spawn({
        let s = win_s.clone();
        let inbox = inbox.clone();
        async move {
            let mut tasks = Vec::new();
            for _ in 0..3 {
                let handle = s.accept_bulk_stream_handle().await.unwrap();
                let d = inbox.clone();
                tasks.push(tokio::spawn(async move { handle.receive(&d).await }));
            }
            let mut out = Vec::new();
            for t in tasks {
                out.push(t.await.unwrap());
            }
            out
        }
    });

    // Traversal on 16 MiB striped file must fail cleanly without killing session or leaking files!
    let _ = mac_s
        .send_shelf_file_bulk(PayloadId(502), "../escape_big.bin".to_owned(), &comp_path)
        .await;
    let sent_comp = mac_s
        .send_shelf_file_bulk(
            PayloadId(503),
            "logs/comp_16mb.jsonl".to_owned(),
            &comp_path,
        )
        .await
        .expect("send compressible striped file");
    assert_eq!(sent_comp.blake3_hex, expected_comp_hash);

    let big_clip = comp[..128 * 1024].to_vec();
    let expected_clip_hash = blake3::hash(&big_clip).to_hex().to_string();
    let sent_clip = mac_s
        .send_clipboard_bulk(PayloadId(504), "application/json".to_owned(), &big_clip)
        .await
        .expect("send compressible clipboard V2");
    assert_eq!(sent_clip.blake3_hex, expected_clip_hash);

    let results = timeout(Duration::from_secs(10), recv_b)
        .await
        .expect("recv_b timeout")
        .unwrap();
    let mut saw_err = false;
    let mut saw_comp = false;
    let mut saw_clip = false;
    for res in results {
        match res {
            Err(e) => {
                assert!(!e.is_connection_closed());
                saw_err = true;
            }
            Ok(ReceivedBulkPayload::ShelfFile {
                payload_id,
                saved_path,
                blake3_hex,
                bytes_transferred,
                ..
            }) => {
                assert_eq!(payload_id, PayloadId(503));
                assert_eq!(bytes_transferred, 16 * 1024 * 1024);
                assert_eq!(blake3_hex, expected_comp_hash);
                let disk = tokio::fs::read(&saved_path).await.unwrap();
                assert_eq!(blake3::hash(&disk).to_hex().as_str(), expected_comp_hash);
                saw_comp = true;
            }
            Ok(ReceivedBulkPayload::Clipboard {
                offer_id,
                bytes,
                blake3_hex,
                ..
            }) => {
                assert_eq!(offer_id, PayloadId(504));
                assert_eq!(blake3_hex, expected_clip_hash);
                assert_eq!(bytes, big_clip);
                saw_clip = true;
            }
            Ok(other) => panic!("unexpected payload: {other:?}"),
        }
    }
    assert!(saw_err && saw_comp && saw_clip);
    assert!(!dir.join("escape_big.bin").exists());

    win_node.close("done");
    mac_node.close("done");
    let _ = tokio::fs::remove_dir_all(&dir).await;
}

/// A write that fails after the peer closed also closes our side. The reason the peer gave must
/// survive that: it tells an upgrade to a better path from a lost connection.
#[tokio::test]
async fn closing_again_keeps_the_reason_the_peer_gave() {
    let node = |id: &str| {
        QuicNode::bind(
            SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
            sample_device(id, Platform::Windows),
            NodeIdentity::generate(id).unwrap(),
            TrustStore::allow_pairing_tofu(),
            QuicConfig::default(),
        )
        .unwrap()
    };
    let (a, b) = (node("a"), node("b"));
    let (ours, theirs) = tokio::join!(a.connect(b.local_addr().unwrap()), b.accept());
    let (ours, theirs) = (ours.unwrap(), theirs.unwrap().unwrap());
    theirs.close("moved");
    timeout(Duration::from_secs(4), ours.closed())
        .await
        .expect("the close arrives");
    ours.close("write failed");
    assert!(ours.remote_closed_with(b"moved"));
}
