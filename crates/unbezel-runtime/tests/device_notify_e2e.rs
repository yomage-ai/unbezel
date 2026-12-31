//! End-to-end integration tests for privacy-first, metadata-only cross-device notifications:
//! 1. Capability gating (`DEVICE_NOTIFY_CAP_PROBE`): legacy peers never receive unknown variants.
//! 2. Strict `PeerRelation::Personal` + `DeviceMode::Personal` enforcement on both send and receive
//!    (rejecting `SharedDevice`, `CircleMember`, and `DeviceMode::Shared` hosts).
//! 3. Malformed wire payload rejection, per-peer flood rate limiting & dedup, and zero-log /
//!    zero-persistence privacy guarantees.
//! 4. Local IPC `IpcCommand::Notify` end-to-end delivery and privacy-safe audit redaction.

#![allow(clippy::too_many_lines)]

use std::{
    net::{Ipv4Addr, SocketAddr},
    sync::Arc,
    time::Duration,
};

use tokio::time::timeout;
use unbezel_platform::MockPlatform;
use unbezel_proto::{
    CallerIdentity, CallerKind, ControlMessage, DEVICE_NOTIFY_CAP_PROBE, DeviceCapabilities,
    DeviceId, DeviceInfo, DeviceMode, DeviceNotification, DeviceNotificationDismiss, DeviceRole,
    DisplaySpec, Edge, NotificationKind, PeerAccessPolicy, PeerRelation, Platform,
};
use unbezel_runtime::{
    DaemonControlState, DeskHubHandle, DeskHubRuntime, HubCommand, HubConfig, HubNotification,
    IpcCommand, call_daemon_as, split_platform_bundle, start_ipc_server,
};
use unbezel_transport::{NodeIdentity, PeerSession, QuicConfig, QuicNode, TrustStore};

fn make_device(id: &str, name: &str, platform: Platform) -> DeviceInfo {
    DeviceInfo::new(
        DeviceId::new(id),
        name,
        platform,
        DeviceRole::Control,
        DisplaySpec::from_diagonal_inches(1920, 1080, 24.0, 1.0),
        DeviceCapabilities::desktop_full(),
    )
}

fn bind_node(device: &DeviceInfo) -> QuicNode {
    let identity = NodeIdentity::generate(device.id.as_str()).expect("generate identity");
    QuicNode::bind(
        SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
        device.clone(),
        identity,
        TrustStore::allow_pairing_tofu(),
        QuicConfig::default(),
    )
    .expect("bind quic node")
}

fn spawn_hub(
    device: DeviceInfo,
    dir: &std::path::Path,
    mode: DeviceMode,
) -> (DeskHubHandle, MockPlatform) {
    let (mock, bundle) = MockPlatform::create();
    let (services, rx) = split_platform_bundle(bundle).expect("split platform");
    let mut cfg = HubConfig::new(Edge::Right, dir.to_path_buf());
    cfg.poll_local_clipboard = false;
    cfg.device_mode = mode;
    let hub = DeskHubRuntime::spawn(device, services, rx, cfg).expect("spawn hub");
    (hub, mock)
}

async fn connect_pair(a: &QuicNode, b: &QuicNode) -> (PeerSession, PeerSession) {
    let (sa, sb) = tokio::join!(a.connect(b.local_addr().unwrap()), b.accept());
    (sa.expect("connect"), sb.expect("accept").expect("session"))
}

async fn wait_for_hub_event<T>(
    hub: &mut DeskHubHandle,
    label: &str,
    mut pred: impl FnMut(&HubNotification) -> Option<T>,
) -> T {
    timeout(Duration::from_secs(5), async {
        loop {
            let ev = hub.notifications.recv().await.expect("hub channel open");
            if let Some(val) = pred(&ev) {
                return val;
            }
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out waiting for {label}"))
}

async fn wait_for_notify_capability_ready(hub: &DeskHubHandle, target: &DeviceId) {
    let probe = DeviceNotificationDismiss::by_id("probe-cap-check", None, 1);
    timeout(Duration::from_secs(5), async {
        loop {
            if hub
                .client()
                .dismiss_device_notification_checked(probe.clone(), Some(target.clone()))
                .await
                .is_ok()
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("capability probe must complete between capable hubs");
}

#[tokio::test]
async fn capability_gating_prevents_sending_notifications_to_legacy_peers() {
    let dir_host = tempfile::tempdir().unwrap();
    let dir_modern = tempfile::tempdir().unwrap();

    let host_dev = make_device("host-mac", "Host Mac", Platform::MacOs);
    let modern_dev = make_device("modern-win", "Modern Win", Platform::Windows);
    let legacy_dev = make_device("legacy-win", "Legacy Win", Platform::Windows);

    let host_node = bind_node(&host_dev);
    let modern_node = bind_node(&modern_dev);
    let legacy_node = bind_node(&legacy_dev);

    let (host_hub, _mock_host) = spawn_hub(host_dev.clone(), dir_host.path(), DeviceMode::Personal);
    let (mut modern_hub, _mock_modern) =
        spawn_hub(modern_dev.clone(), dir_modern.path(), DeviceMode::Personal);

    let (host_to_modern, modern_to_host) = connect_pair(&host_node, &modern_node).await;
    let (host_to_legacy, legacy_peer) = connect_pair(&host_node, &legacy_node).await;

    host_hub
        .send(HubCommand::AddPeer {
            session: host_to_modern,
            preferred_edge: Some(Edge::Right),
            origin_mm: None,
        })
        .unwrap();
    modern_hub
        .send(HubCommand::AddPeer {
            session: modern_to_host,
            preferred_edge: Some(Edge::Left),
            origin_mm: None,
        })
        .unwrap();
    host_hub
        .send(HubCommand::AddPeer {
            session: host_to_legacy,
            preferred_edge: Some(Edge::Bottom),
            origin_mm: None,
        })
        .unwrap();

    // Verify legacy peer receives DEVICE_NOTIFY_CAP_PROBE over TableSyncRequest, and deliberately
    // NEVER echoes it back so the host treats it as a legacy v3 peer.
    let mut saw_notify_probe = false;
    timeout(Duration::from_secs(3), async {
        while let Ok(Some(msg)) = legacy_peer.recv_control().await {
            if matches!(
                msg,
                ControlMessage::TableSyncRequest { ref circle_id }
                    if circle_id == DEVICE_NOTIFY_CAP_PROBE
            ) {
                saw_notify_probe = true;
                break;
            }
        }
    })
    .await
    .expect("host must advertise DEVICE_NOTIFY_CAP_PROBE on connect");
    assert!(saw_notify_probe);

    // Wait for modern peer capability negotiation to complete, then drain that probe dismiss.
    wait_for_notify_capability_ready(&host_hub, &modern_dev.id).await;
    wait_for_hub_event(&mut modern_hub, "probe dismiss", |ev| match ev {
        HubNotification::PeerNotificationDismissed { dismiss, .. }
            if dismiss.notification_id.as_deref() == Some("probe-cap-check") =>
        {
            Some(())
        }
        _ => None,
    })
    .await;

    let notif = DeviceNotification {
        notification_id: "cap-test-1".to_owned(),
        app_id: "com.tencent.xin".to_owned(),
        app_name: "微信".to_owned(),
        unread_count: Some(3),
        summary: Some("3 条新消息".to_owned()),
        kind: NotificationKind::AppBadge,
        timestamp_ms: 1_765_000_000_111,
    };

    // Targeted send to legacy peer must fail with platform_unsupported and never write frame.
    let legacy_err = host_hub
        .client()
        .publish_device_notification_checked(notif.clone(), Some(legacy_dev.id.clone()))
        .await
        .expect_err("legacy peer without capability probe must be rejected");
    assert!(
        legacy_err.contains("platform_unsupported"),
        "expected platform_unsupported, got: {legacy_err}"
    );

    // Broadcast sends ONLY to modern_win and skips legacy_win.
    let sent = host_hub
        .client()
        .publish_device_notification_checked(notif.clone(), None)
        .await
        .expect("broadcast notification");
    assert_eq!(sent, vec![modern_dev.id.clone()]);

    let received = wait_for_hub_event(&mut modern_hub, "modern peer notification", |ev| match ev {
        HubNotification::PeerNotificationReceived { from, notification }
            if *from == host_dev.id && notification.notification_id == "cap-test-1" =>
        {
            Some(notification.clone())
        }
        _ => None,
    })
    .await;
    assert_eq!(received, notif);

    // Send a Heartbeat barrier through legacy_peer to verify NO DeviceNotification arrived before it.
    legacy_peer
        .send_control(&ControlMessage::Heartbeat { sent_at_ms: 999 })
        .await
        .unwrap();
    timeout(Duration::from_secs(3), async {
        loop {
            match legacy_peer.recv_control().await.unwrap().unwrap() {
                ControlMessage::DeviceNotification(_)
                | ControlMessage::DeviceNotificationDismiss(_) => {
                    panic!("legacy peer without DEVICE_NOTIFY_CAP_PROBE must never receive notification frames");
                }
                ControlMessage::HeartbeatAck { sent_at_ms: 999 } => break,
                _ => {}
            }
        }
    })
    .await
    .expect("heartbeat barrier on legacy peer");

    host_node.close("done");
    modern_node.close("done");
    legacy_node.close("done");
    let _ = host_hub.shutdown().await;
    let _ = modern_hub.shutdown().await;
}

#[tokio::test]
async fn personal_only_enforcement_blocks_shared_device_circle_member_and_shared_host() {
    let dir_host = tempfile::tempdir().unwrap();
    let dir_shared_host = tempfile::tempdir().unwrap();

    let host_dev = make_device("personal-mac", "Personal Mac", Platform::MacOs);
    let shared_dev = make_device("shared-tv", "Living Room PC", Platform::Windows);
    let circle_dev = make_device("family-pc", "Family PC", Platform::Windows);
    let shared_host_dev = make_device("studio-shared", "Studio Shared", Platform::Windows);

    let host_node = bind_node(&host_dev);
    let shared_node = bind_node(&shared_dev);
    let circle_node = bind_node(&circle_dev);
    let shared_host_node = bind_node(&shared_host_dev);

    let (mut host_hub, _mock_host) =
        spawn_hub(host_dev.clone(), dir_host.path(), DeviceMode::Personal);
    let (mut shared_host_hub, _mock_shared_host) = spawn_hub(
        shared_host_dev.clone(),
        dir_shared_host.path(),
        DeviceMode::Shared,
    );

    let (h_to_s, s_raw) = connect_pair(&host_node, &shared_node).await;
    let (h_to_c, c_raw) = connect_pair(&host_node, &circle_node).await;
    let (sh_to_h, h_from_sh) = connect_pair(&shared_host_node, &host_node).await;

    // Pre-register strict peer policies BEFORE AddPeer.
    host_hub
        .client()
        .set_peer_policy(
            shared_dev.id.clone(),
            PeerAccessPolicy::for_relation(PeerRelation::SharedDevice),
        )
        .unwrap();
    host_hub
        .client()
        .set_peer_policy(
            circle_dev.id.clone(),
            PeerAccessPolicy::for_relation(PeerRelation::CircleMember),
        )
        .unwrap();

    host_hub
        .send(HubCommand::AddPeer {
            session: h_to_s,
            preferred_edge: Some(Edge::Right),
            origin_mm: None,
        })
        .unwrap();
    host_hub
        .send(HubCommand::AddPeer {
            session: h_to_c,
            preferred_edge: Some(Edge::Left),
            origin_mm: None,
        })
        .unwrap();
    shared_host_hub
        .send(HubCommand::AddPeer {
            session: sh_to_h,
            preferred_edge: Some(Edge::Right),
            origin_mm: None,
        })
        .unwrap();

    // Even if SharedDevice & CircleMember echo DEVICE_NOTIFY_CAP_PROBE, Personal-only enforcement
    // must block BOTH outbound AND inbound notifications.
    let probe_msg = ControlMessage::TableSyncRequest {
        circle_id: DEVICE_NOTIFY_CAP_PROBE.to_owned(),
    };
    s_raw.send_control(&probe_msg).await.unwrap();
    c_raw.send_control(&probe_msg).await.unwrap();
    h_from_sh.send_control(&probe_msg).await.unwrap();

    // Sync barrier so probes have been processed.
    for raw in [&s_raw, &c_raw, &h_from_sh] {
        raw.send_control(&ControlMessage::Heartbeat { sent_at_ms: 111 })
            .await
            .unwrap();
        timeout(Duration::from_secs(3), async {
            while !matches!(
                raw.recv_control().await.unwrap(),
                Some(ControlMessage::HeartbeatAck { sent_at_ms: 111 })
            ) {}
        })
        .await
        .expect("probe barrier");
    }

    let notif = DeviceNotification {
        notification_id: "private-1".to_owned(),
        app_id: "com.slack.Slack".to_owned(),
        app_name: "Slack".to_owned(),
        unread_count: Some(2),
        summary: Some("2 条新消息".to_owned()),
        kind: NotificationKind::AppAlert,
        timestamp_ms: 1_765_000_000_222,
    };

    // 1. Outbound broadcast from personal-mac sends to NEITHER SharedDevice NOR CircleMember.
    let sent = host_hub
        .client()
        .publish_device_notification_checked(notif.clone(), None)
        .await
        .expect("broadcast succeeds with empty target set");
    assert!(
        sent.is_empty(),
        "SharedDevice and CircleMember must never receive broadcast notifications: {sent:?}"
    );

    // 2. Targeted sends to SharedDevice and CircleMember explicitly return user_denied.
    for denied_target in [&shared_dev.id, &circle_dev.id] {
        let err = host_hub
            .client()
            .publish_device_notification_checked(notif.clone(), Some(denied_target.clone()))
            .await
            .expect_err("non-personal target must be denied");
        assert!(err.contains("user_denied"), "got: {err}");
    }

    // 3. Inbound spoofed notifications & dismissals from SharedDevice and CircleMember are dropped.
    let dismiss = DeviceNotificationDismiss::by_app("com.slack.Slack", 1_765_000_000_333);
    for raw in [&s_raw, &c_raw] {
        raw.send_control(&ControlMessage::DeviceNotification(Box::new(notif.clone())))
            .await
            .unwrap();
        raw.send_control(&ControlMessage::DeviceNotificationDismiss(Box::new(
            dismiss.clone(),
        )))
        .await
        .unwrap();
        raw.send_control(&ControlMessage::Heartbeat { sent_at_ms: 222 })
            .await
            .unwrap();
        timeout(Duration::from_secs(3), async {
            while !matches!(
                raw.recv_control().await.unwrap(),
                Some(ControlMessage::HeartbeatAck { sent_at_ms: 222 })
            ) {}
        })
        .await
        .expect("inbound drop barrier");
    }
    while let Ok(ev) = host_hub.notifications.try_recv() {
        assert!(
            !matches!(
                ev,
                HubNotification::PeerNotificationReceived { .. }
                    | HubNotification::PeerNotificationDismissed { .. }
            ),
            "personal host must drop notifications from SharedDevice/CircleMember, got: {ev:?}"
        );
    }

    // 4. DeviceMode::Shared host refuses both sending and receiving notifications.
    let shared_host_err = shared_host_hub
        .client()
        .publish_device_notification_checked(notif.clone(), None)
        .await
        .expect_err("DeviceMode::Shared host must refuse sending notifications");
    assert!(
        shared_host_err.contains("user_denied"),
        "got: {shared_host_err}"
    );

    h_from_sh
        .send_control(&ControlMessage::DeviceNotification(Box::new(notif)))
        .await
        .unwrap();
    h_from_sh
        .send_control(&ControlMessage::Heartbeat { sent_at_ms: 333 })
        .await
        .unwrap();
    timeout(Duration::from_secs(3), async {
        while !matches!(
            h_from_sh.recv_control().await.unwrap(),
            Some(ControlMessage::HeartbeatAck { sent_at_ms: 333 })
        ) {}
    })
    .await
    .expect("shared host inbound drop barrier");
    while let Ok(ev) = shared_host_hub.notifications.try_recv() {
        assert!(
            !matches!(
                ev,
                HubNotification::PeerNotificationReceived { .. }
                    | HubNotification::PeerNotificationDismissed { .. }
            ),
            "DeviceMode::Shared host must drop inbound notifications, got: {ev:?}"
        );
    }

    host_node.close("done");
    shared_node.close("done");
    circle_node.close("done");
    shared_host_node.close("done");
    let _ = host_hub.shutdown().await;
    let _ = shared_host_hub.shutdown().await;
}

#[tokio::test]
async fn malformed_inbound_payloads_and_floods_are_rejected_without_logging_or_persistence() {
    let dir_rx = tempfile::tempdir().unwrap();

    let rx_dev = make_device("rx-mac", "RX Mac", Platform::MacOs);
    let tx_dev = make_device("tx-phone", "TX Phone", Platform::Android);

    let rx_node = bind_node(&rx_dev);
    let tx_node = bind_node(&tx_dev);
    let (mut rx_hub, _mock_rx) = spawn_hub(rx_dev.clone(), dir_rx.path(), DeviceMode::Personal);

    let (rx_sess, tx_raw) = connect_pair(&rx_node, &tx_node).await;
    rx_hub
        .send(HubCommand::AddPeer {
            session: rx_sess,
            preferred_edge: Some(Edge::Right),
            origin_mm: None,
        })
        .unwrap();

    // Send malformed payloads over the wire from an authenticated Personal peer:
    // oversized summary (>128 B), newline control char, empty app_name, empty dismiss target.
    let malformed = [
        ControlMessage::DeviceNotification(Box::new(DeviceNotification {
            notification_id: "bad-len".to_owned(),
            app_id: "com.example.bad".to_owned(),
            app_name: "Bad".to_owned(),
            unread_count: Some(1),
            summary: Some("A".repeat(200)),
            kind: NotificationKind::AppAlert,
            timestamp_ms: 10,
        })),
        ControlMessage::DeviceNotification(Box::new(DeviceNotification {
            notification_id: "bad-ctrl".to_owned(),
            app_id: "com.example.bad".to_owned(),
            app_name: "Bad".to_owned(),
            unread_count: None,
            summary: Some("line1\nline2".to_owned()),
            kind: NotificationKind::AppAlert,
            timestamp_ms: 11,
        })),
        ControlMessage::DeviceNotification(Box::new(DeviceNotification {
            notification_id: "bad-empty".to_owned(),
            app_id: "com.example.bad".to_owned(),
            app_name: "   ".to_owned(),
            unread_count: None,
            summary: None,
            kind: NotificationKind::AppAlert,
            timestamp_ms: 12,
        })),
        ControlMessage::DeviceNotificationDismiss(Box::default()),
    ];
    for msg in malformed {
        tx_raw.send_control(&msg).await.unwrap();
    }

    // Send 1 valid notification with a canary summary twice (2nd must be deduped), followed by
    // 20 distinct rapid notifications (burst cap 16 total including the 1st valid one -> 16 total).
    let canary_summary = "CANARY_NO_LOG_SUMMARY_98765";
    let canary_app = "CanaryAppName98765";
    let valid_first = DeviceNotification {
        notification_id: "valid-0".to_owned(),
        app_id: "com.example.canary".to_owned(),
        app_name: canary_app.to_owned(),
        unread_count: Some(1),
        summary: Some(canary_summary.to_owned()),
        kind: NotificationKind::AppAlert,
        timestamp_ms: 100,
    };
    tx_raw
        .send_control(&ControlMessage::DeviceNotification(Box::new(
            valid_first.clone(),
        )))
        .await
        .unwrap();
    // Exact duplicate within 2s must be deduped.
    tx_raw
        .send_control(&ControlMessage::DeviceNotification(Box::new(valid_first)))
        .await
        .unwrap();
    // 20 more distinct IDs to trigger per-peer burst rate limit (16 total accepted).
    for i in 1..=20u32 {
        tx_raw
            .send_control(&ControlMessage::DeviceNotification(Box::new(
                DeviceNotification {
                    notification_id: format!("valid-{i}"),
                    app_id: "com.example.canary".to_owned(),
                    app_name: canary_app.to_owned(),
                    unread_count: Some(i + 1),
                    summary: Some(format!("{canary_summary}-{i}")),
                    kind: NotificationKind::AppAlert,
                    timestamp_ms: 100 + u64::from(i),
                },
            )))
            .await
            .unwrap();
    }

    // Barrier heartbeat ensures every preceding control frame has been handled by rx_hub.
    tx_raw
        .send_control(&ControlMessage::Heartbeat { sent_at_ms: 777 })
        .await
        .unwrap();
    timeout(Duration::from_secs(3), async {
        while !matches!(
            tx_raw.recv_control().await.unwrap(),
            Some(ControlMessage::HeartbeatAck { sent_at_ms: 777 })
        ) {}
    })
    .await
    .expect("barrier ack");

    // Collect every received notification emitted by rx_hub.
    let mut received_ids = Vec::new();
    while let Ok(ev) = rx_hub.notifications.try_recv() {
        if let HubNotification::PeerNotificationReceived { notification, .. } = ev {
            received_ids.push(notification.notification_id);
        }
    }
    // None of the malformed frames passed, the exact duplicate of valid-0 was dropped, and
    // the burst cap strictly limited total accepted notifications to 16.
    assert!(
        received_ids.iter().all(|id| id.starts_with("valid-")),
        "malformed notification slipped through: {received_ids:?}"
    );
    assert_eq!(
        received_ids
            .iter()
            .filter(|id| id.as_str() == "valid-0")
            .count(),
        1,
        "exact duplicate within dedup window must be suppressed: {received_ids:?}"
    );
    assert_eq!(
        received_ids.len(),
        16,
        "inbound per-peer burst cap must hold at 16: {received_ids:?}"
    );

    // Privacy check: local logs must contain ZERO occurrences of raw summary or app name,
    // and nothing was persisted to disk in dir_rx.
    let logs = rx_hub.client().local_logs(500).await.unwrap();
    for entry in &logs {
        assert!(
            !entry.message.contains(canary_summary) && !entry.message.contains(canary_app),
            "notification text leaked into logs: {entry:?}"
        );
    }
    assert_eq!(
        std::fs::read_dir(dir_rx.path()).unwrap().count(),
        0,
        "notifications must stay strictly in-memory with zero disk persistence"
    );

    rx_node.close("done");
    tx_node.close("done");
    let _ = rx_hub.shutdown().await;
}

#[tokio::test]
async fn ipc_notify_delivers_to_personal_peers_enforces_relation_and_redacts_audit() {
    let dir_a = tempfile::tempdir().unwrap();
    let dir_b = tempfile::tempdir().unwrap();
    let dir_c = tempfile::tempdir().unwrap();

    let dev_a = make_device("dev-a", "Mac A", Platform::MacOs);
    let dev_b = make_device("dev-b", "Win B", Platform::Windows);
    let dev_c = make_device("dev-c", "Circle C", Platform::Windows);

    let node_a = bind_node(&dev_a);
    let node_b = bind_node(&dev_b);
    let node_c = bind_node(&dev_c);

    let (hub_a, _mock_a) = spawn_hub(dev_a.clone(), dir_a.path(), DeviceMode::Personal);
    let (mut hub_b, _mock_b) = spawn_hub(dev_b.clone(), dir_b.path(), DeviceMode::Personal);
    let (mut hub_c, _mock_c) = spawn_hub(dev_c.clone(), dir_c.path(), DeviceMode::Personal);

    // Mark dev-c as CircleMember on hub_a.
    hub_a
        .client()
        .set_peer_policy(
            dev_c.id.clone(),
            PeerAccessPolicy::for_relation(PeerRelation::CircleMember),
        )
        .unwrap();

    let (ab, ba) = connect_pair(&node_a, &node_b).await;
    let (ac, ca) = connect_pair(&node_a, &node_c).await;
    hub_a
        .send(HubCommand::AddPeer {
            session: ab,
            preferred_edge: Some(Edge::Right),
            origin_mm: None,
        })
        .unwrap();
    hub_b
        .send(HubCommand::AddPeer {
            session: ba,
            preferred_edge: Some(Edge::Left),
            origin_mm: None,
        })
        .unwrap();
    hub_a
        .send(HubCommand::AddPeer {
            session: ac,
            preferred_edge: Some(Edge::Bottom),
            origin_mm: None,
        })
        .unwrap();
    hub_c
        .send(HubCommand::AddPeer {
            session: ca,
            preferred_edge: Some(Edge::Top),
            origin_mm: None,
        })
        .unwrap();

    wait_for_notify_capability_ready(&hub_a, &dev_b.id).await;

    let state = Arc::new(DaemonControlState::new(dev_a.clone(), false, None));
    *state.active_hub.write().await = Some(hub_a.client());
    let ctl_path = dir_a.path().join("control.json");
    let guard = start_ipc_server(Arc::clone(&state), 0, ctl_path.clone())
        .await
        .expect("start ipc server");

    let caller = CallerIdentity {
        caller_id: "cli:test".to_owned(),
        kind: CallerKind::Cli,
        label: Some("unbezel-cli".to_owned()),
    };

    // 1. Broadcast via IPC Notify reaches Personal peer dev-b and skips CircleMember dev-c.
    let secret_summary = "PRIVATE_BUILD_SUMMARY_XYZ";
    let resp = call_daemon_as(
        IpcCommand::Notify {
            app_name: "Cargo Build".to_owned(),
            app_id: None,
            notification_id: Some("job-101".to_owned()),
            summary: Some(secret_summary.to_owned()),
            unread_count: Some(1),
            kind: None,
            target: None,
        },
        caller.clone(),
        Some(&ctl_path),
    )
    .await
    .expect("ipc notify broadcast");
    assert_eq!(resp["ok"], true);
    assert_eq!(resp["notification_id"], "job-101");
    assert_eq!(resp["sent_count"], 1);
    assert_eq!(resp["sent_to"], serde_json::json!(["dev-b"]));

    let got = wait_for_hub_event(&mut hub_b, "IPC notify on dev-b", |ev| match ev {
        HubNotification::PeerNotificationReceived { from, notification }
            if *from == dev_a.id && notification.notification_id == "job-101" =>
        {
            Some(notification.clone())
        }
        _ => None,
    })
    .await;
    assert_eq!(got.app_id, "cli.cargo-build");
    assert_eq!(got.app_name, "Cargo Build");
    assert_eq!(got.summary.as_deref(), Some(secret_summary));
    assert_eq!(got.unread_count, Some(1));
    assert_eq!(got.kind, NotificationKind::TaskEvent);

    // 2. Targeted IPC Notify to CircleMember dev-c is rejected with user_denied.
    let denied = call_daemon_as(
        IpcCommand::Notify {
            app_name: "Cargo Build".to_owned(),
            app_id: Some("cli.build".to_owned()),
            notification_id: Some("job-102".to_owned()),
            summary: Some("blocked".to_owned()),
            unread_count: None,
            kind: Some(NotificationKind::TaskEvent),
            target: Some("dev-c".to_owned()),
        },
        caller.clone(),
        Some(&ctl_path),
    )
    .await
    .expect_err("CircleMember target must be rejected");
    assert!(denied.contains("user_denied"), "got: {denied}");

    // 3. Malformed IPC Notify with control character is rejected.
    let malformed = call_daemon_as(
        IpcCommand::Notify {
            app_name: "Build".to_owned(),
            app_id: None,
            notification_id: None,
            summary: Some("line1\nline2".to_owned()),
            unread_count: None,
            kind: None,
            target: None,
        },
        caller,
        Some(&ctl_path),
    )
    .await
    .expect_err("control char summary must be rejected");
    assert!(
        malformed.contains("invalid_notification"),
        "got: {malformed}"
    );

    // Verify dev-c never received any notification.
    while let Ok(ev) = hub_c.notifications.try_recv() {
        assert!(
            !matches!(ev, HubNotification::PeerNotificationReceived { .. }),
            "CircleMember must never receive IPC notify: {ev:?}"
        );
    }

    // Verify audit activity recorded operation == "notify" with ZERO raw summary or app_name.
    let records = state.audit.recent_activity(20);
    let notify_rec = records
        .iter()
        .find(|r| r.operation == "notify" && r.ok)
        .expect("notify audit entry");
    assert!(
        !notify_rec.summary.contains(secret_summary) && !notify_rec.summary.contains("Cargo Build"),
        "audit summary leaked raw notification text: {:?}",
        notify_rec.summary
    );

    guard.shutdown();
    node_a.close("done");
    node_b.close("done");
    node_c.close("done");
    let _ = hub_a.shutdown().await;
    let _ = hub_b.shutdown().await;
    let _ = hub_c.shutdown().await;
}
