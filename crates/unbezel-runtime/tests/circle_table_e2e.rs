//! End-to-end tests for multi-person clipboard isolation, shared-device control leases,
//! Pocket-role enforcement for circle members, and Shared Coffee Table (共享茶几) multi-copy
//! file/folder/text exchange with late-join synchronization.

use std::{
    net::{Ipv4Addr, SocketAddr},
    time::Duration,
};

use tokio::time::timeout;
use unbezel_platform::{MockPlatform, PlatformEvent, mock::InjectedAction};
use unbezel_proto::{
    CircleInviteOffer, CircleInviteReply, CirclePreset, DeviceCapabilities, DeviceId, DeviceInfo,
    DeviceMode, DeviceRole, DisplaySpec, Edge, KeyCode, KeyState, PeerAccessPolicy, PeerRelation,
    Platform, SharedTableKind, TableContent, TableLayout,
};
use unbezel_runtime::{
    DeskHubHandle, DeskHubRuntime, HubCommand, HubConfig, HubNotification, split_platform_bundle,
};
use unbezel_transport::{NodeIdentity, QuicConfig, QuicNode, TrustStore};

/// Upper limit for something that must happen. Generous, because a loaded CI runner can stall a
/// test for seconds. Passing tests never wait this long.
const PATIENCE: Duration = Duration::from_secs(30);

fn make_dev(id: &str, platform: Platform) -> DeviceInfo {
    DeviceInfo::new(
        DeviceId::new(id),
        format!("Device {id}"),
        platform,
        DeviceRole::Control,
        DisplaySpec::from_diagonal_inches(1920, 1080, 24.0, 1.0),
        DeviceCapabilities::desktop_full(),
    )
}

fn bind_node(dev: &DeviceInfo) -> QuicNode {
    let id = NodeIdentity::generate(dev.id.as_str()).expect("generate node identity");
    QuicNode::bind(
        SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
        dev.clone(),
        id,
        TrustStore::allow_pairing_tofu(),
        QuicConfig::default(),
    )
    .expect("bind quic node")
}

async fn connect_pair(
    client_node: &QuicNode,
    server_node: &QuicNode,
) -> (
    unbezel_transport::PeerSession,
    unbezel_transport::PeerSession,
) {
    let addr = server_node.local_addr().expect("server addr");
    let (c, s) = tokio::join!(client_node.connect(addr), server_node.accept());
    (
        c.expect("client connect"),
        s.expect("server accept").expect("accepted session"),
    )
}

async fn eventually(what: &str, test: impl Fn() -> bool) {
    timeout(PATIENCE, async {
        while !test() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("{what}"));
}

/// Waits until a hub has taken in all of its peers. Anything published earlier would miss them.
async fn peers(hub: &DeskHubHandle, count: usize) {
    timeout(PATIENCE, async {
        while hub.client().list_peers().await.unwrap().len() != count {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("all peers join the hub");
}

async fn recv_until<F>(
    hub: &mut DeskHubHandle,
    wait: Duration,
    mut pred: F,
) -> Option<HubNotification>
where
    F: FnMut(&HubNotification) -> bool,
{
    timeout(wait, async {
        while let Some(note) = hub.notifications.recv().await {
            if pred(&note) {
                return Some(note);
            }
        }
        None
    })
    .await
    .ok()
    .flatten()
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn clipboard_isolation_between_personal_family_and_shared_devices() {
    let base = std::env::temp_dir().join(format!(
        "unbezel-clip-iso-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos())
    ));
    for name in ["me-mac", "me-win", "family-pc", "shared-mini"] {
        std::fs::create_dir_all(base.join(name)).unwrap();
    }

    let me_mac_dev = make_dev("me-mac", Platform::MacOs);
    let me_win_dev = make_dev("me-win", Platform::Windows);
    let family_dev = make_dev("family-pc", Platform::MacOs);
    let shared_dev = make_dev("shared-mini", Platform::MacOs);

    let me_mac_node = bind_node(&me_mac_dev);
    let me_win_node = bind_node(&me_win_dev);
    let family_node = bind_node(&family_dev);
    let shared_node = bind_node(&shared_dev);

    let (mac_mock, mac_bundle) = MockPlatform::create();
    let (win_mock, win_bundle) = MockPlatform::create();
    let (fam_mock, fam_bundle) = MockPlatform::create();
    let (shr_mock, shr_bundle) = MockPlatform::create();

    let (mac_svcs, mac_rx) = split_platform_bundle(mac_bundle).unwrap();
    let (win_svcs, win_rx) = split_platform_bundle(win_bundle).unwrap();
    let (fam_svcs, fam_rx) = split_platform_bundle(fam_bundle).unwrap();
    let (shr_svcs, shr_rx) = split_platform_bundle(shr_bundle).unwrap();

    let mut mac_cfg = HubConfig::new(Edge::Right, base.join("me-mac"));
    mac_cfg.poll_local_clipboard = false;
    let mut win_cfg = HubConfig::new(Edge::Left, base.join("me-win"));
    win_cfg.poll_local_clipboard = false;
    let mut fam_cfg = HubConfig::new(Edge::Left, base.join("family-pc"));
    fam_cfg.poll_local_clipboard = false;
    let mut shr_cfg = HubConfig::new(Edge::Left, base.join("shared-mini"));
    shr_cfg.poll_local_clipboard = false;
    shr_cfg.device_mode = DeviceMode::Shared;

    let mut mac_hub = DeskHubRuntime::spawn(me_mac_dev.clone(), mac_svcs, mac_rx, mac_cfg).unwrap();
    let mut win_hub = DeskHubRuntime::spawn(me_win_dev.clone(), win_svcs, win_rx, win_cfg).unwrap();
    let mut fam_hub = DeskHubRuntime::spawn(family_dev.clone(), fam_svcs, fam_rx, fam_cfg).unwrap();
    let mut shr_hub = DeskHubRuntime::spawn(shared_dev.clone(), shr_svcs, shr_rx, shr_cfg).unwrap();

    // Configure per-peer policies BEFORE connecting:
    // me-mac <-> me-win: Personal (clipboard AutoSync)
    // me-mac <-> family-pc: CircleMember (clipboard Isolated)
    // me-mac <-> shared-mini: SharedDevice (clipboard Isolated)
    mac_hub
        .client()
        .set_peer_policy(
            DeviceId::new("me-win"),
            PeerAccessPolicy::for_relation(PeerRelation::Personal),
        )
        .unwrap();
    mac_hub
        .client()
        .set_peer_policy(
            DeviceId::new("family-pc"),
            PeerAccessPolicy::for_relation(PeerRelation::CircleMember),
        )
        .unwrap();
    mac_hub
        .client()
        .set_peer_policy(
            DeviceId::new("shared-mini"),
            PeerAccessPolicy::for_relation(PeerRelation::SharedDevice),
        )
        .unwrap();

    fam_hub
        .client()
        .set_peer_policy(
            DeviceId::new("me-mac"),
            PeerAccessPolicy::for_relation(PeerRelation::CircleMember),
        )
        .unwrap();
    shr_hub
        .client()
        .set_peer_policy(
            DeviceId::new("me-mac"),
            PeerAccessPolicy::for_relation(PeerRelation::SharedDevice),
        )
        .unwrap();

    let (mac_to_win, win_from_mac) = connect_pair(&me_mac_node, &me_win_node).await;
    let (mac_to_fam, fam_from_mac) = connect_pair(&me_mac_node, &family_node).await;
    let (mac_to_shr, shr_from_mac) = connect_pair(&me_mac_node, &shared_node).await;

    for (hub, sess) in [
        (&mac_hub, mac_to_win),
        (&win_hub, win_from_mac),
        (&mac_hub, mac_to_fam),
        (&fam_hub, fam_from_mac),
        (&mac_hub, mac_to_shr),
        (&shr_hub, shr_from_mac),
    ] {
        hub.client()
            .send(HubCommand::AddPeer {
                session: sess,
                preferred_edge: None,
                origin_mm: None,
            })
            .unwrap();
    }

    tokio::time::sleep(Duration::from_millis(80)).await;

    // 1) me-mac publishes a private secret clipboard item.
    mac_mock.set_local_clipboard("text/plain", b"secret-dev-token-999".to_vec());
    mac_hub
        .client()
        .send(HubCommand::PublishLocalClipboardNow)
        .unwrap();

    // me-win (Personal) MUST receive the offer and be able to materialize it.
    let win_offer = recv_until(&mut win_hub, PATIENCE, |n| {
        matches!(n, HubNotification::ClipboardOfferReceived(_))
    })
    .await;
    assert!(
        win_offer.is_some(),
        "personal device me-win must receive clipboard offer"
    );

    win_hub
        .client()
        .send(HubCommand::RequestRemoteClipboardPaste {
            mime_type: "text/plain".to_owned(),
        })
        .unwrap();
    let win_mat = recv_until(&mut win_hub, PATIENCE, |n| {
        matches!(n, HubNotification::ClipboardMaterialized { .. })
    })
    .await;
    assert!(win_mat.is_some(), "me-win must materialize clipboard bytes");
    assert_eq!(
        win_mock.get_clipboard_bytes("text/plain").as_deref(),
        Some(b"secret-dev-token-999".as_slice())
    );

    // family-pc & shared-mini MUST NOT receive any clipboard offer!
    let fam_offer = recv_until(&mut fam_hub, Duration::from_millis(200), |n| {
        matches!(n, HubNotification::ClipboardOfferReceived(_))
    })
    .await;
    assert!(
        fam_offer.is_none(),
        "family-pc must NOT receive me-mac clipboard offers"
    );
    assert!(fam_mock.get_clipboard_bytes("text/plain").is_none());
    assert!(fam_mock.remote_lazy_offers().is_empty());

    let shr_offer = recv_until(&mut shr_hub, Duration::from_millis(200), |n| {
        matches!(n, HubNotification::ClipboardOfferReceived(_))
    })
    .await;
    assert!(
        shr_offer.is_none(),
        "shared-mini must NOT receive me-mac clipboard offers"
    );
    assert!(shr_mock.get_clipboard_bytes("text/plain").is_none());
    assert!(shr_mock.remote_lazy_offers().is_empty());

    // 2) Reverse direction: family-pc & shared-mini clipboard changes must NOT leak into me-mac.
    fam_mock.set_local_clipboard("text/plain", b"family-private-text".to_vec());
    fam_hub
        .client()
        .send(HubCommand::PublishLocalClipboardNow)
        .unwrap();
    shr_mock.set_local_clipboard("text/plain", b"shared-host-text".to_vec());
    shr_hub
        .client()
        .send(HubCommand::PublishLocalClipboardNow)
        .unwrap();

    let mac_leaked = recv_until(&mut mac_hub, Duration::from_millis(250), |n| {
        matches!(n, HubNotification::ClipboardOfferReceived(_))
    })
    .await;
    assert!(
        mac_leaked.is_none(),
        "me-mac must remain isolated from family-pc and shared-mini clipboards"
    );

    let _ = mac_hub.shutdown().await;
    let _ = win_hub.shutdown().await;
    let _ = fam_hub.shutdown().await;
    let _ = shr_hub.shutdown().await;
    let _ = std::fs::remove_dir_all(&base);
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn auto_clipboard_and_inline_otp_strictly_isolated_from_circle_and_shared_devices() {
    let base = std::env::temp_dir().join(format!(
        "unbezel-inline-iso-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos())
    ));
    for name in ["me-mac", "me-win", "family-pc", "shared-mini"] {
        std::fs::create_dir_all(base.join(name)).unwrap();
    }

    let me_mac_info = make_dev("me-mac", Platform::MacOs);
    let me_win_info = make_dev("me-win", Platform::Windows);
    let family_info = make_dev("family-pc", Platform::Windows);
    let shared_info = make_dev("shared-mini", Platform::MacOs);

    let me_mac_node = bind_node(&me_mac_info);
    let me_win_node = bind_node(&me_win_info);
    let family_node = bind_node(&family_info);
    let shared_node = bind_node(&shared_info);

    let (mac_mock, mac_bundle) = MockPlatform::create();
    let (win_mock, win_bundle) = MockPlatform::create();
    let (fam_mock, fam_bundle) = MockPlatform::create();
    let (shr_mock, shr_bundle) = MockPlatform::create();

    let (mac_svcs, mac_rx) = split_platform_bundle(mac_bundle).unwrap();
    let (win_svcs, win_rx) = split_platform_bundle(win_bundle).unwrap();
    let (fam_svcs, fam_rx) = split_platform_bundle(fam_bundle).unwrap();
    let (shr_svcs, shr_rx) = split_platform_bundle(shr_bundle).unwrap();

    let mut mac_cfg = HubConfig::new(Edge::Right, base.join("me-mac"));
    mac_cfg.poll_local_clipboard = false;
    mac_cfg.auto_materialize_clipboard_max_bytes =
        unbezel_runtime::DEFAULT_DESKTOP_AUTO_CLIPBOARD_MAX_BYTES;
    let mut win_cfg = HubConfig::new(Edge::Left, base.join("me-win"));
    win_cfg.poll_local_clipboard = false;
    win_cfg.auto_materialize_clipboard_max_bytes =
        unbezel_runtime::DEFAULT_DESKTOP_AUTO_CLIPBOARD_MAX_BYTES;
    let mut fam_cfg = HubConfig::new(Edge::Left, base.join("family-pc"));
    fam_cfg.poll_local_clipboard = false;
    fam_cfg.auto_materialize_clipboard_max_bytes =
        unbezel_runtime::DEFAULT_DESKTOP_AUTO_CLIPBOARD_MAX_BYTES;
    let mut shr_cfg = HubConfig::new(Edge::Left, base.join("shared-mini"));
    shr_cfg.poll_local_clipboard = false;
    shr_cfg.device_mode = DeviceMode::Shared;
    shr_cfg.auto_materialize_clipboard_max_bytes =
        unbezel_runtime::DEFAULT_DESKTOP_AUTO_CLIPBOARD_MAX_BYTES;

    let mut mac_hub = DeskHubRuntime::spawn(me_mac_info.clone(), mac_svcs, mac_rx, mac_cfg).unwrap();
    let mut win_hub = DeskHubRuntime::spawn(me_win_info.clone(), win_svcs, win_rx, win_cfg).unwrap();
    let mut fam_hub = DeskHubRuntime::spawn(family_info.clone(), fam_svcs, fam_rx, fam_cfg).unwrap();
    let mut shr_hub = DeskHubRuntime::spawn(shared_info.clone(), shr_svcs, shr_rx, shr_cfg).unwrap();

    mac_hub
        .client()
        .set_peer_policy(
            DeviceId::new("me-win"),
            PeerAccessPolicy::for_relation(PeerRelation::Personal),
        )
        .unwrap();
    mac_hub
        .client()
        .set_peer_policy(
            DeviceId::new("family-pc"),
            PeerAccessPolicy::for_relation(PeerRelation::CircleMember),
        )
        .unwrap();
    mac_hub
        .client()
        .set_peer_policy(
            DeviceId::new("shared-mini"),
            PeerAccessPolicy::for_relation(PeerRelation::SharedDevice),
        )
        .unwrap();
    win_hub
        .client()
        .set_peer_policy(
            DeviceId::new("me-mac"),
            PeerAccessPolicy::for_relation(PeerRelation::Personal),
        )
        .unwrap();
    fam_hub
        .client()
        .set_peer_policy(
            DeviceId::new("me-mac"),
            PeerAccessPolicy::for_relation(PeerRelation::CircleMember),
        )
        .unwrap();
    shr_hub
        .client()
        .set_peer_policy(
            DeviceId::new("me-mac"),
            PeerAccessPolicy::for_relation(PeerRelation::SharedDevice),
        )
        .unwrap();

    let (mac_to_win, win_from_mac) = connect_pair(&me_mac_node, &me_win_node).await;
    let (mac_to_fam, fam_from_mac) = connect_pair(&me_mac_node, &family_node).await;
    let (mac_to_shr, shr_from_mac) = connect_pair(&me_mac_node, &shared_node).await;

    for (hub, sess) in [
        (&mac_hub, mac_to_win),
        (&win_hub, win_from_mac),
        (&mac_hub, mac_to_fam),
        (&fam_hub, fam_from_mac),
        (&mac_hub, mac_to_shr),
        (&shr_hub, shr_from_mac),
    ] {
        hub.client()
            .send(HubCommand::AddPeer {
                session: sess,
                preferred_edge: None,
                origin_mm: None,
            })
            .unwrap();
    }

    peers(&mac_hub, 3).await;
    for hub in [&win_hub, &fam_hub, &shr_hub] {
        peers(hub, 1).await;
    }
    tokio::time::sleep(Duration::from_millis(120)).await;

    // 1. Personal inline OTP from me-mac auto-materializes on me-win ONLY; never leaks to family/shared.
    mac_hub
        .client()
        .send(HubCommand::PublishInlineClipboard {
            text: "731905".to_owned(),
            sensitive: true,
            label: Some("招商银行".to_owned()),
            targets: None,
            expires_at: None,
            ack_reply: None,
        })
        .unwrap();

    let win_inline = recv_until(&mut win_hub, PATIENCE, |n| {
        matches!(
            n,
            HubNotification::ClipboardInlineReceived {
                sensitive: true,
                materialized: true,
                ..
            }
        )
    })
    .await;
    assert!(win_inline.is_some(), "me-win must receive and materialize personal inline OTP");
    assert_eq!(
        win_mock.get_clipboard_bytes("text/plain").as_deref(),
        Some(b"731905".as_slice())
    );

    let fam_leaked = recv_until(&mut fam_hub, Duration::from_millis(200), |n| {
        matches!(
            n,
            HubNotification::ClipboardInlineReceived { .. }
                | HubNotification::ClipboardOfferReceived(_)
        )
    })
    .await;
    assert!(fam_leaked.is_none(), "family-pc must never receive inline OTP");
    assert!(fam_mock.get_clipboard_bytes("text/plain").is_none());

    let shr_leaked = recv_until(&mut shr_hub, Duration::from_millis(200), |n| {
        matches!(
            n,
            HubNotification::ClipboardInlineReceived { .. }
                | HubNotification::ClipboardOfferReceived(_)
        )
    })
    .await;
    assert!(shr_leaked.is_none(), "shared-mini must never receive inline OTP");
    assert!(shr_mock.get_clipboard_bytes("text/plain").is_none());

    // 2. Reverse direction: inline OTP published by family-pc or shared-mini must never enter me-mac.
    fam_hub
        .client()
        .send(HubCommand::PublishInlineClipboard {
            text: "999888".to_owned(),
            sensitive: true,
            label: Some("family".to_owned()),
            targets: None,
            expires_at: None,
            ack_reply: None,
        })
        .unwrap();
    shr_hub
        .client()
        .send(HubCommand::PublishInlineClipboard {
            text: "777666".to_owned(),
            sensitive: true,
            label: Some("shared".to_owned()),
            targets: None,
            expires_at: None,
            ack_reply: None,
        })
        .unwrap();
    let mac_leaked = recv_until(&mut mac_hub, Duration::from_millis(250), |n| {
        matches!(
            n,
            HubNotification::ClipboardInlineReceived { .. }
                | HubNotification::ClipboardOfferReceived(_)
        )
    })
    .await;
    assert!(mac_leaked.is_none(), "me-mac must reject inline clipboards from circle/shared peers");
    assert!(mac_mock.get_clipboard_bytes("text/plain").is_none());

    let _ = mac_hub.shutdown().await;
    let _ = win_hub.shutdown().await;
    let _ = fam_hub.shutdown().await;
    let _ = shr_hub.shutdown().await;
    let _ = std::fs::remove_dir_all(&base);
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn shared_device_control_lease_and_circle_member_pocket_isolation() {
    let base = std::env::temp_dir().join(format!(
        "unbezel-lease-e2e-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos())
    ));
    for name in ["me-mac", "family-pc", "shared-mini"] {
        std::fs::create_dir_all(base.join(name)).unwrap();
    }

    let me_mac_dev = make_dev("me-mac", Platform::MacOs);
    let family_dev = make_dev("family-pc", Platform::MacOs);
    let shared_dev = make_dev("shared-mini", Platform::MacOs);

    let me_mac_node = bind_node(&me_mac_dev);
    let family_node = bind_node(&family_dev);
    let shared_node = bind_node(&shared_dev);

    let (mac_mock, mac_bundle) = MockPlatform::create();
    let (fam_mock, fam_bundle) = MockPlatform::create();
    let (shr_mock, shr_bundle) = MockPlatform::create();

    let (mac_svcs, mac_rx) = split_platform_bundle(mac_bundle).unwrap();
    let (fam_svcs, fam_rx) = split_platform_bundle(fam_bundle).unwrap();
    let (shr_svcs, shr_rx) = split_platform_bundle(shr_bundle).unwrap();

    let mut mac_cfg = HubConfig::new(Edge::Right, base.join("me-mac"));
    mac_cfg.poll_local_clipboard = false;
    let mut fam_cfg = HubConfig::new(Edge::Right, base.join("family-pc"));
    fam_cfg.poll_local_clipboard = false;
    let mut shr_cfg = HubConfig::new(Edge::Left, base.join("shared-mini"));
    shr_cfg.poll_local_clipboard = false;
    shr_cfg.device_mode = DeviceMode::Shared;
    shr_cfg.control_lease_idle_timeout = Duration::from_secs(5);

    let mac_hub = DeskHubRuntime::spawn(me_mac_dev.clone(), mac_svcs, mac_rx, mac_cfg).unwrap();
    let mut fam_hub = DeskHubRuntime::spawn(family_dev.clone(), fam_svcs, fam_rx, fam_cfg).unwrap();
    let mut shr_hub = DeskHubRuntime::spawn(shared_dev.clone(), shr_svcs, shr_rx, shr_cfg).unwrap();

    // Configure policies:
    // me-mac <-> family-pc: CircleMember (input_control = false -> Pocket role!)
    // me-mac <-> shared-mini: SharedDevice (input_control = true)
    // family-pc <-> shared-mini: SharedDevice (input_control = true)
    mac_hub
        .client()
        .set_peer_policy(
            DeviceId::new("family-pc"),
            PeerAccessPolicy::for_relation(PeerRelation::CircleMember),
        )
        .unwrap();
    mac_hub
        .client()
        .set_peer_policy(
            DeviceId::new("shared-mini"),
            PeerAccessPolicy::for_relation(PeerRelation::SharedDevice),
        )
        .unwrap();
    fam_hub
        .client()
        .set_peer_policy(
            DeviceId::new("me-mac"),
            PeerAccessPolicy::for_relation(PeerRelation::CircleMember),
        )
        .unwrap();
    fam_hub
        .client()
        .set_peer_policy(
            DeviceId::new("shared-mini"),
            PeerAccessPolicy::for_relation(PeerRelation::SharedDevice),
        )
        .unwrap();
    shr_hub
        .client()
        .set_peer_policy(
            DeviceId::new("me-mac"),
            PeerAccessPolicy::for_relation(PeerRelation::SharedDevice),
        )
        .unwrap();
    shr_hub
        .client()
        .set_peer_policy(
            DeviceId::new("family-pc"),
            PeerAccessPolicy::for_relation(PeerRelation::SharedDevice),
        )
        .unwrap();

    let (mac_to_shr, shr_from_mac) = connect_pair(&me_mac_node, &shared_node).await;
    let (fam_to_shr, shr_from_fam) = connect_pair(&family_node, &shared_node).await;
    let (mac_to_fam, fam_from_mac) = connect_pair(&me_mac_node, &family_node).await;

    for (hub, sess) in [
        (&mac_hub, mac_to_shr),
        (&shr_hub, shr_from_mac),
        (&fam_hub, fam_to_shr),
        (&shr_hub, shr_from_fam),
        (&mac_hub, mac_to_fam),
        (&fam_hub, fam_from_mac),
    ] {
        hub.client()
            .send(HubCommand::AddPeer {
                session: sess,
                preferred_edge: None,
                origin_mm: None,
            })
            .unwrap();
    }

    for hub in [&mac_hub, &shr_hub, &fam_hub] {
        peers(hub, 2).await;
    }

    // 1) Verify family-pc is registered as DeviceRole::Pocket on me-mac (cannot edge-cross).
    let mac_peers = mac_hub.client().list_peers().await.unwrap();
    let fam_snap = mac_peers
        .iter()
        .find(|p| p.device.id.as_str() == "family-pc")
        .expect("family-pc connected");
    assert_eq!(
        fam_snap.device.role,
        DeviceRole::Pocket,
        "CircleMember peer must be enforced as DeviceRole::Pocket"
    );

    // 2) me-mac acquires control of shared-mini and injects KeyA.
    mac_hub
        .client()
        .send(HubCommand::FocusDevice {
            target: DeviceId::new("shared-mini"),
        })
        .unwrap();
    let lease_acquired = recv_until(&mut shr_hub, PATIENCE, |n| {
        matches!(
            n,
            HubNotification::ControlLeaseChanged(info)
                if info.holder.as_ref().map(DeviceId::as_str) == Some("me-mac")
        )
    })
    .await;
    assert!(
        lease_acquired.is_some(),
        "shared-mini must grant lease to me-mac"
    );

    mac_mock.emit_event(PlatformEvent::Key {
        code: KeyCode::KeyA,
        state: KeyState::Down,
        now_ms: 10,
    });
    mac_mock.emit_event(PlatformEvent::Key {
        code: KeyCode::KeyA,
        state: KeyState::Up,
        now_ms: 20,
    });
    eventually("shared-mini must receive KeyA from lease holder me-mac", || {
        shr_mock
            .injected_actions()
            .iter()
            .any(|e| matches!(e, InjectedAction::Key(KeyCode::KeyA, _)))
    })
    .await;

    // 3) While me-mac holds the lease, family-pc tries to take focus & inject KeyB -> MUST be blocked with ControlBusy!
    fam_hub
        .client()
        .send(HubCommand::FocusDevice {
            target: DeviceId::new("shared-mini"),
        })
        .unwrap();
    let busy = recv_until(&mut fam_hub, PATIENCE, |n| {
        matches!(
            n,
            HubNotification::ControlBusy { target, holder, .. }
                if target.as_str() == "shared-mini" && holder.as_str() == "me-mac"
        )
    })
    .await;
    assert!(
        busy.is_some(),
        "family-pc must receive ControlBusy while me-mac holds shared-mini"
    );

    fam_mock.emit_event(PlatformEvent::Key {
        code: KeyCode::KeyB,
        state: KeyState::Down,
        now_ms: 30,
    });
    fam_mock.emit_event(PlatformEvent::Key {
        code: KeyCode::KeyB,
        state: KeyState::Up,
        now_ms: 40,
    });
    tokio::time::sleep(Duration::from_millis(60)).await;
    assert!(
        !shr_mock
            .injected_actions()
            .iter()
            .any(|e| matches!(e, InjectedAction::Key(KeyCode::KeyB, _))),
        "shared-mini must drop KeyB from blocked peer family-pc"
    );

    // 4) me-mac leaves shared-mini -> lease frees -> family-pc can now take control and type KeyB!
    mac_hub.client().send(HubCommand::FocusLocal).unwrap();
    let lease_freed = recv_until(
        &mut shr_hub,
        PATIENCE,
        |n| matches!(n, HubNotification::ControlLeaseChanged(info) if info.holder.is_none()),
    )
    .await;
    assert!(
        lease_freed.is_some(),
        "shared-mini lease must become free after FocusLeave"
    );

    fam_hub
        .client()
        .send(HubCommand::FocusDevice {
            target: DeviceId::new("shared-mini"),
        })
        .unwrap();
    let lease_fam = recv_until(&mut shr_hub, PATIENCE, |n| {
        matches!(
            n,
            HubNotification::ControlLeaseChanged(info)
                if info.holder.as_ref().map(DeviceId::as_str) == Some("family-pc")
        )
    })
    .await;
    assert!(
        lease_fam.is_some(),
        "family-pc must acquire lease once shared-mini is free"
    );

    fam_mock.emit_event(PlatformEvent::Key {
        code: KeyCode::KeyB,
        state: KeyState::Down,
        now_ms: 50,
    });
    fam_mock.emit_event(PlatformEvent::Key {
        code: KeyCode::KeyB,
        state: KeyState::Up,
        now_ms: 60,
    });
    eventually("shared-mini must receive KeyB after family-pc acquires lease", || {
        shr_mock
            .injected_actions()
            .iter()
            .any(|e| matches!(e, InjectedAction::Key(KeyCode::KeyB, _)))
    })
    .await;

    let _ = mac_hub.shutdown().await;
    let _ = fam_hub.shutdown().await;
    let _ = shr_hub.shutdown().await;
    let _ = std::fs::remove_dir_all(&base);
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn shared_coffee_table_multi_copy_folders_text_and_late_join_sync() {
    let base = std::env::temp_dir().join(format!(
        "unbezel-table-e2e-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos())
    ));
    let mac_inbox = base.join("me-mac");
    let fam_inbox = base.join("family-pc");
    let shr_inbox = base.join("shared-mini");
    let out_inbox = base.join("outsider-pc");
    let album_dir = base.join("src-album").join("weekend");
    std::fs::create_dir_all(&mac_inbox).unwrap();
    std::fs::create_dir_all(&fam_inbox).unwrap();
    std::fs::create_dir_all(&shr_inbox).unwrap();
    std::fs::create_dir_all(&out_inbox).unwrap();
    std::fs::create_dir_all(album_dir.join("day2")).unwrap();

    std::fs::write(album_dir.join("photo1.txt"), b"hello-photo-1").unwrap();
    std::fs::write(
        album_dir.join("day2").join("photo2.txt"),
        b"hello-photo-2-nested",
    )
    .unwrap();

    let circle_id = "CR-HOME-0001".to_owned();

    let me_mac_dev = make_dev("me-mac", Platform::MacOs);
    let family_dev = make_dev("family-pc", Platform::MacOs);
    let shared_dev = make_dev("shared-mini", Platform::MacOs);
    let outsider_dev = make_dev("outsider-pc", Platform::Windows);

    let me_mac_node = bind_node(&me_mac_dev);
    let family_node = bind_node(&family_dev);
    let shared_node = bind_node(&shared_dev);
    let outsider_node = bind_node(&outsider_dev);

    let (_m1, mac_bundle) = MockPlatform::create();
    let (_m2, fam_bundle) = MockPlatform::create();
    let (_m3, shr_bundle) = MockPlatform::create();
    let (_m4, out_bundle) = MockPlatform::create();

    let (mac_svcs, mac_rx) = split_platform_bundle(mac_bundle).unwrap();
    let (fam_svcs, fam_rx) = split_platform_bundle(fam_bundle).unwrap();
    let (shr_svcs, shr_rx) = split_platform_bundle(shr_bundle).unwrap();
    let (out_svcs, out_rx) = split_platform_bundle(out_bundle).unwrap();

    let mut mac_cfg = HubConfig::new(Edge::Right, mac_inbox);
    mac_cfg.poll_local_clipboard = false;
    mac_cfg.owner_label = "我".to_owned();
    mac_cfg.circle_ids = vec![circle_id.clone()];

    let mut fam_cfg = HubConfig::new(Edge::Left, fam_inbox.clone());
    fam_cfg.poll_local_clipboard = false;
    fam_cfg.owner_label = "家人".to_owned();
    fam_cfg.circle_ids = vec![circle_id.clone()];

    let mut shr_cfg = HubConfig::new(Edge::Left, shr_inbox.clone());
    shr_cfg.poll_local_clipboard = false;
    shr_cfg.device_mode = DeviceMode::Shared;
    shr_cfg.circle_ids = vec![circle_id.clone()];

    let mut out_cfg = HubConfig::new(Edge::Left, out_inbox);
    out_cfg.poll_local_clipboard = false;
    out_cfg.circle_ids = vec!["CR-OTHER-9999".to_owned()];

    let mut mac_hub = DeskHubRuntime::spawn(me_mac_dev.clone(), mac_svcs, mac_rx, mac_cfg).unwrap();
    let mut fam_hub = DeskHubRuntime::spawn(family_dev.clone(), fam_svcs, fam_rx, fam_cfg).unwrap();
    let mut shr_hub = DeskHubRuntime::spawn(shared_dev.clone(), shr_svcs, shr_rx, shr_cfg).unwrap();
    let mut out_hub =
        DeskHubRuntime::spawn(outsider_dev.clone(), out_svcs, out_rx, out_cfg).unwrap();

    // Set circle-scoped policies
    let mut fam_pol = PeerAccessPolicy::for_relation(PeerRelation::CircleMember);
    fam_pol.circle_ids = vec![circle_id.clone()];
    let mut shr_pol = PeerAccessPolicy::for_relation(PeerRelation::SharedDevice);
    shr_pol.circle_ids = vec![circle_id.clone()];
    let out_pol = PeerAccessPolicy::for_relation(PeerRelation::CircleMember); // no shared circle!

    mac_hub
        .client()
        .set_peer_policy(DeviceId::new("family-pc"), fam_pol.clone())
        .unwrap();
    mac_hub
        .client()
        .set_peer_policy(DeviceId::new("shared-mini"), shr_pol.clone())
        .unwrap();
    mac_hub
        .client()
        .set_peer_policy(DeviceId::new("outsider-pc"), out_pol.clone())
        .unwrap();
    fam_hub
        .client()
        .set_peer_policy(DeviceId::new("me-mac"), fam_pol)
        .unwrap();
    shr_hub
        .client()
        .set_peer_policy(DeviceId::new("me-mac"), shr_pol)
        .unwrap();
    out_hub
        .client()
        .set_peer_policy(DeviceId::new("me-mac"), out_pol)
        .unwrap();

    // Connect family-pc and outsider-pc FIRST (shared-mini will join LATE!)
    let (mac_to_fam, fam_from_mac) = connect_pair(&me_mac_node, &family_node).await;
    let (mac_to_out, out_from_mac) = connect_pair(&me_mac_node, &outsider_node).await;
    for (hub, sess) in [
        (&mac_hub, mac_to_fam),
        (&fam_hub, fam_from_mac),
        (&mac_hub, mac_to_out),
        (&out_hub, out_from_mac),
    ] {
        hub.client()
            .send(HubCommand::AddPeer {
                session: sess,
                preferred_edge: None,
                origin_mm: None,
            })
            .unwrap();
    }
    tokio::time::sleep(Duration::from_millis(80)).await;

    // 1) me-mac places a nested folder AND a text snippet onto the "CR-HOME-0001" coffee table.
    let folder_item = mac_hub
        .client()
        .publish_table_files(
            circle_id.clone(),
            vec![album_dir.clone()],
            Some("周末出游照片".to_owned()),
            Some(3_600_000),
        )
        .await
        .expect("publish folder to table");
    assert_eq!(folder_item.file_count(), 2);

    let text_item = mac_hub
        .client()
        .publish_table_text(
            circle_id.clone(),
            "快递取件码 8-2-19".to_owned(),
            Some("菜鸟驿站".to_owned()),
            Some(3_600_000),
        )
        .await
        .expect("publish text to table");
    assert!(matches!(
        text_item.kind,
        SharedTableKind::TextSnippet { .. }
    ));

    // family-pc immediately sees both items!
    let mut fam_seen_folder = false;
    let mut fam_seen_text = false;
    for _ in 0..10 {
        if fam_seen_folder && fam_seen_text {
            break;
        }
        if let Some(HubNotification::TableItemAdded(it)) =
            recv_until(&mut fam_hub, PATIENCE, |n| {
                matches!(n, HubNotification::TableItemAdded(_))
            })
            .await
        {
            if it.id == folder_item.id {
                fam_seen_folder = true;
            }
            if it.id == text_item.id {
                fam_seen_text = true;
            }
        }
    }
    assert!(
        fam_seen_folder && fam_seen_text,
        "family-pc must receive both table items"
    );

    let placement = folder_item.metadata(TableContent::Layout(TableLayout {
        position: Some([0.25, 0.75]),
        slot: 3,
        revision: 10,
        editor: DeviceId::new("me-mac"),
    }));
    let preview = folder_item.metadata(TableContent::Preview {
        width: 1,
        height: 1,
        rgba: vec![1, 2, 3, 255],
    });
    for meta in [&placement, &preview] {
        mac_hub
            .client()
            .send(HubCommand::TableMetadata(meta.clone()))
            .unwrap();
        assert!(
            recv_until(&mut fam_hub, PATIENCE, |n| {
                matches!(n, HubNotification::TableMetadata(got) if got == meta)
            })
            .await
            .is_some(),
            "live metadata missing"
        );
    }
    let moved = folder_item.metadata(TableContent::Layout(TableLayout {
        position: Some([0.75, 1.5]),
        slot: 3,
        revision: 11,
        editor: DeviceId::new("family-pc"),
    }));
    fam_hub
        .client()
        .send(HubCommand::TableMetadata(moved.clone()))
        .unwrap();
    assert!(
        recv_until(&mut mac_hub, PATIENCE, |n| {
            matches!(n, HubNotification::TableMetadata(got) if got == &moved)
        })
        .await
        .is_some(),
        "publisher must see a member's edit"
    );
    mac_hub
        .client()
        .send(HubCommand::TableMetadata(placement))
        .unwrap();

    // outsider-pc (not in CR-HOME-0001) MUST NOT see anything!
    let out_seen = recv_until(&mut out_hub, Duration::from_millis(200), |n| {
        matches!(
            n,
            HubNotification::TableItemAdded(_)
                | HubNotification::TableSnapshotUpdated { .. }
                | HubNotification::TableMetadata(_)
        )
    })
    .await;
    assert!(
        out_seen.is_none(),
        "outsider-pc must NOT see CR-HOME-0001 table items"
    );

    // 2) shared-mini connects LATE -> automatically receives TableSyncSnapshot with both items!
    let (mac_to_shr, shr_from_mac) = connect_pair(&me_mac_node, &shared_node).await;
    mac_hub
        .client()
        .send(HubCommand::AddPeer {
            session: mac_to_shr,
            preferred_edge: None,
            origin_mm: None,
        })
        .unwrap();
    shr_hub
        .client()
        .send(HubCommand::AddPeer {
            session: shr_from_mac,
            preferred_edge: None,
            origin_mm: None,
        })
        .unwrap();

    let shr_sync = recv_until(&mut shr_hub, PATIENCE, |n| {
        matches!(
            n,
            HubNotification::TableSnapshotUpdated { circle_id: cid, items, .. }
                if cid == &circle_id && items.len() == 2
        )
    })
    .await;
    assert!(
        shr_sync.is_some(),
        "late-joining shared-mini must receive full TableSyncSnapshot"
    );

    let mut received = vec![];
    for _ in 0..2 {
        if let Some(HubNotification::TableMetadata(meta)) =
            recv_until(&mut shr_hub, PATIENCE, |n| {
                matches!(n, HubNotification::TableMetadata(_))
            })
            .await
        {
            received.push(meta);
        }
    }
    assert!(
        received.contains(&moved) && received.contains(&preview),
        "late join must see the latest placement and thumbnail"
    );

    // 3) Multi-copy pull: FIRST family-pc pulls the folder, THEN shared-mini pulls the SAME folder!
    fam_hub
        .client()
        .take_table_item(circle_id.clone(), folder_item.id, DeviceId::new("me-mac"))
        .unwrap();
    let mut fam_received = 0usize;
    while fam_received < 2 {
        let got = recv_until(&mut fam_hub, PATIENCE, |n| {
            matches!(n, HubNotification::ShelfFileReceived { payload_id, .. } if *payload_id == folder_item.id)
        })
        .await;
        assert!(got.is_some(), "family-pc must receive both nested files");
        fam_received += 1;
    }
    assert_eq!(
        std::fs::read(fam_inbox.join("weekend/photo1.txt")).unwrap(),
        b"hello-photo-1"
    );
    assert_eq!(
        std::fs::read(fam_inbox.join("weekend/day2/photo2.txt")).unwrap(),
        b"hello-photo-2-nested"
    );

    // Now shared-mini pulls its own independent copy of the exact same item!
    shr_hub
        .client()
        .take_table_item(circle_id.clone(), folder_item.id, DeviceId::new("me-mac"))
        .unwrap();
    let mut shr_received = 0usize;
    while shr_received < 2 {
        let got = recv_until(&mut shr_hub, PATIENCE, |n| {
            matches!(n, HubNotification::ShelfFileReceived { payload_id, .. } if *payload_id == folder_item.id)
        })
        .await;
        assert!(
            got.is_some(),
            "shared-mini must ALSO receive its own copy of both files"
        );
        shr_received += 1;
    }
    assert_eq!(
        std::fs::read(shr_inbox.join("weekend/photo1.txt")).unwrap(),
        b"hello-photo-1"
    );
    assert_eq!(
        std::fs::read(shr_inbox.join("weekend/day2/photo2.txt")).unwrap(),
        b"hello-photo-2-nested"
    );

    // A native drop must stage the complete directory without touching existing inbox files.
    std::fs::write(fam_inbox.join("weekend/photo1.txt"), b"local edit").unwrap();
    let meter = std::sync::Arc::new(unbezel_runtime::TableMeter::default());
    fam_hub
        .client()
        .send(HubCommand::TrackTableTransfer {
            from: folder_item.source.clone(),
            id: folder_item.id,
            meter: meter.clone(),
        })
        .unwrap();
    let (reply, staged) = std::sync::mpsc::channel();
    fam_hub
        .client()
        .send(HubCommand::StageTableItem {
            item: Box::new(folder_item.clone()),
            reply,
        })
        .unwrap();
    let dir = tokio::task::spawn_blocking(move || staged.recv_timeout(PATIENCE))
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(
        meter.bytes.load(std::sync::atomic::Ordering::Acquire),
        folder_item.total_bytes
    );
    assert_eq!(
        meter.completed.load(std::sync::atomic::Ordering::Acquire),
        2
    );
    let root = dir.path().to_owned();
    assert_eq!(
        std::fs::read(root.join("weekend/photo1.txt")).unwrap(),
        b"hello-photo-1"
    );
    assert_eq!(
        std::fs::read(root.join("weekend/day2/photo2.txt")).unwrap(),
        b"hello-photo-2-nested"
    );
    assert_eq!(
        std::fs::read(fam_inbox.join("weekend/photo1.txt")).unwrap(),
        b"local edit"
    );
    drop(dir);
    assert!(!root.exists());

    // 4) Removal propagates to circle members.
    mac_hub
        .client()
        .remove_table_item(circle_id.clone(), folder_item.id)
        .unwrap();
    let fam_removed = recv_until(&mut fam_hub, PATIENCE, |n| {
        matches!(n, HubNotification::TableItemRemoved { source, payload_id, .. } if *payload_id == folder_item.id && *source == folder_item.source)
    })
    .await;
    assert!(
        fam_removed.is_some(),
        "family-pc must receive TableItemRemoved"
    );

    let _ = mac_hub.shutdown().await;
    let _ = fam_hub.shutdown().await;
    let _ = shr_hub.shutdown().await;
    let _ = out_hub.shutdown().await;
    let _ = std::fs::remove_dir_all(&base);
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn live_hub_direct_circle_invite_offer_and_reply_roundtrip() {
    let base = std::env::temp_dir().join(format!(
        "unbezel-circle-invite-e2e-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis()
    ));
    let _ = std::fs::create_dir_all(&base);

    let inviter_dev = make_dev("inviter-mac", Platform::MacOs);
    let invitee_dev = make_dev("invitee-win", Platform::Windows);
    let inviter_node = bind_node(&inviter_dev);
    let invitee_node = bind_node(&invitee_dev);

    let (_inviter_mock, inviter_bundle) = MockPlatform::create();
    let (_invitee_mock, invitee_bundle) = MockPlatform::create();
    let (inviter_services, inviter_rx) = split_platform_bundle(inviter_bundle).unwrap();
    let (invitee_services, invitee_rx) = split_platform_bundle(invitee_bundle).unwrap();

    let mut inviter_hub = DeskHubRuntime::spawn(
        inviter_dev.clone(),
        inviter_services,
        inviter_rx,
        HubConfig::new(Edge::Right, base.join("inviter")),
    )
    .expect("spawn inviter hub");
    let mut invitee_hub = DeskHubRuntime::spawn(
        invitee_dev.clone(),
        invitee_services,
        invitee_rx,
        HubConfig::new(Edge::Left, base.join("invitee")),
    )
    .expect("spawn invitee hub");

    let (c_sess, s_sess) = connect_pair(&inviter_node, &invitee_node).await;
    inviter_hub
        .client()
        .send(HubCommand::AddPeer {
            session: c_sess,
            preferred_edge: None,
            origin_mm: None,
        })
        .unwrap();
    invitee_hub
        .client()
        .send(HubCommand::AddPeer {
            session: s_sess,
            preferred_edge: None,
            origin_mm: None,
        })
        .unwrap();

    assert!(
        recv_until(&mut inviter_hub, PATIENCE, |n| {
            matches!(n, HubNotification::PeerConnected(_))
        })
        .await
        .is_some()
    );
    assert!(
        recv_until(&mut invitee_hub, PATIENCE, |n| {
            matches!(n, HubNotification::PeerConnected(_))
        })
        .await
        .is_some()
    );

    let offer = CircleInviteOffer {
        invite_id: 77,
        circle_id: "CR-TEAM-7777".to_owned(),
        name: "开发团队".to_owned(),
        preset: CirclePreset::Team,
        inviter_owner: "Alice".to_owned(),
        expires_at_ms: None,
    };
    inviter_hub
        .client()
        .send_circle_invite(DeviceId::new("invitee-win"), offer.clone())
        .expect("send circle invite");

    let received = recv_until(&mut invitee_hub, PATIENCE, |n| {
        matches!(n, HubNotification::CircleInviteReceived { .. })
    })
    .await
    .expect("invitee should receive circle invite");
    match received {
        HubNotification::CircleInviteReceived { from, offer: got } => {
            assert_eq!(from, DeviceId::new("inviter-mac"));
            assert_eq!(got, offer);
        }
        other => panic!("unexpected notification: {other:?}"),
    }

    let reply = CircleInviteReply {
        invite_id: 77,
        circle_id: "CR-TEAM-7777".to_owned(),
        accepted: true,
        as_shared_device: false,
    };
    invitee_hub
        .client()
        .send_circle_invite_reply(DeviceId::new("inviter-mac"), reply.clone())
        .expect("send circle invite reply");

    let replied = recv_until(&mut inviter_hub, PATIENCE, |n| {
        matches!(n, HubNotification::CircleInviteReplied { .. })
    })
    .await
    .expect("inviter should receive circle invite reply");
    match replied {
        HubNotification::CircleInviteReplied { from, reply: got } => {
            assert_eq!(from, DeviceId::new("invitee-win"));
            assert_eq!(got, reply);
        }
        other => panic!("unexpected notification: {other:?}"),
    }

    let _ = inviter_hub.shutdown().await;
    let _ = invitee_hub.shutdown().await;
    let _ = std::fs::remove_dir_all(&base);
}

async fn mobile_event(
    phone: &mut unbezel_runtime::LivePeerHandle,
    event: &str,
    predicate: impl Fn(&serde_json::Value) -> bool,
) -> serde_json::Value {
    timeout(Duration::from_secs(6), async {
        while let Some(note) = phone.notifications.recv().await {
            match note {
                unbezel_runtime::RuntimeNotification::MobileTable(v)
                    if v["event"] == event && predicate(&v) =>
                {
                    return v;
                }
                unbezel_runtime::RuntimeNotification::Warning(w) => panic!("{w}"),
                unbezel_runtime::RuntimeNotification::MobileTable(v) if v["event"] == "failed" => {
                    panic!("{v}")
                }
                _ => {}
            }
        }
        panic!("phone disconnected")
    })
    .await
    .unwrap_or_else(|_| panic!("timeout waiting for {event}"))
}

fn grant_common_table(hub: &DeskHubHandle, other: &DeskHubHandle) -> PeerAccessPolicy {
    let mut pol = PeerAccessPolicy::for_relation(PeerRelation::CircleMember);
    pol.circle_ids = vec!["shared".into()];
    for id in ["ios", "android", "other"] {
        hub.client()
            .set_peer_policy(DeviceId::new(id), pol.clone())
            .unwrap();
    }
    other
        .client()
        .set_peer_policy(DeviceId::new("gateway"), pol.clone())
        .unwrap();
    pol
}

async fn attach_table_clients(
    hub: &DeskHubHandle,
    other: &DeskHubHandle,
    [mac_node, other_node, ios_node, android_node]: [&QuicNode; 4],
    [(ios, iphone), (android, droid)]: [(DeviceInfo, unbezel_platform::PlatformBundle); 2],
    root: &std::path::Path,
) -> (
    unbezel_runtime::LivePeerHandle,
    unbezel_runtime::LivePeerHandle,
) {
    use unbezel_runtime::{LivePeerRuntime, RuntimeConfig};
    let (to_other, to_mac) = connect_pair(mac_node, other_node).await;
    let (to_ios, from_ios) = connect_pair(mac_node, ios_node).await;
    let (to_android, from_android) = connect_pair(mac_node, android_node).await;
    for (server, session) in [
        (hub, to_other),
        (other, to_mac),
        (hub, to_ios),
        (hub, to_android),
    ] {
        server
            .send(HubCommand::AddPeer {
                session,
                preferred_edge: None,
                origin_mm: None,
            })
            .unwrap();
    }
    let ios = LivePeerRuntime::spawn(
        ios,
        from_ios,
        iphone,
        RuntimeConfig::new(Edge::Left, root.join("ios")),
    )
    .unwrap();
    let android = LivePeerRuntime::spawn(
        android,
        from_android,
        droid,
        RuntimeConfig::new(Edge::Left, root.join("android")),
    )
    .unwrap();
    (ios, android)
}

async fn assert_private_table_hidden(
    hub: &DeskHubHandle,
    phones: [&mut unbezel_runtime::LivePeerHandle; 2],
) {
    use serde_json::json;
    hub.client()
        .publish_table_text("private".into(), "secret".into(), None, None)
        .await
        .unwrap();
    for phone in phones {
        let cat = mobile_event(phone, "catalog", |x| x["gateway"] == true).await;
        assert_eq!(cat["circles"], json!([["shared", "家人"]]));
    }
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn phone_gateway_download_post_relay_and_revoke() {
    use serde_json::json;
    use unbezel_runtime::RuntimeCommand;
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let computer = make_dev("gateway", Platform::MacOs);
    let source = make_dev("other", Platform::Windows);
    let ios = make_dev("ios", Platform::Ios);
    let android = make_dev("android", Platform::Android);
    let mac_node = bind_node(&computer);
    let other_node = bind_node(&source);
    let ios_node = bind_node(&ios);
    let android_node = bind_node(&android);
    let (mac_platform, mac) = MockPlatform::create();
    let (other_platform, other) = MockPlatform::create();
    let (ios_platform, iphone) = MockPlatform::create();
    let (android_platform, droid) = MockPlatform::create();
    let (svcs, rx) = split_platform_bundle(mac).unwrap();
    let mut cfg = HubConfig::new(Edge::Right, root.join("pc"));
    cfg.circle_ids = vec!["shared".into(), "private".into()];
    cfg.circle_names.insert("shared".into(), "家人".into());
    let hub = DeskHubRuntime::spawn(computer, svcs, rx, cfg).unwrap();
    let (svcs, rx) = split_platform_bundle(other).unwrap();
    let mut cfg = HubConfig::new(Edge::Left, root.join("other"));
    cfg.circle_ids = vec!["shared".into()];
    let other = DeskHubRuntime::spawn(source, svcs, rx, cfg).unwrap();
    let mut pol = grant_common_table(&hub, &other);
    let (mut ios, mut android) = attach_table_clients(
        &hub,
        &other,
        [&mac_node, &other_node, &ios_node, &android_node],
        [(ios, iphone), (android, droid)],
        root,
    )
    .await;
    assert_private_table_hidden(&hub, [&mut ios, &mut android]).await;
    let file = root.join("photo.txt");
    std::fs::write(&file, b"hello third party").unwrap();
    let shared = other
        .client()
        .publish_table_files("shared".into(), vec![file.clone()], None, None)
        .await
        .unwrap();
    other
        .client()
        .send(HubCommand::TableMetadata(shared.metadata(
            unbezel_proto::TableContent::Preview {
                width: 1,
                height: 1,
                rgba: vec![1, 2, 3, 255],
            },
        )))
        .unwrap();
    let cat = mobile_event(&mut ios, "catalog", |x| {
        x["cards"][0]["name"] == "photo.txt"
    })
    .await;
    let key = &cat["cards"][0]["key"];
    mobile_event(&mut ios, "image", |x| x["key"] == *key).await;
    ios.send(RuntimeCommand::MobileTable(
        json!({"action":"take","key":key}).to_string(),
    ))
    .unwrap();
    let saved = mobile_event(&mut ios, "saved", |_| true).await;
    assert_eq!(
        std::fs::read(saved["paths"][0].as_str().unwrap()).unwrap(),
        b"hello third party"
    );
    let phone_file = root.join("uploaded.txt");
    std::fs::write(&phone_file, b"from android").unwrap();
    android
        .send(RuntimeCommand::MobileTable(
            json!({"action":"post","circle":"shared","path":phone_file}).to_string(),
        ))
        .unwrap();
    let cat = mobile_event(&mut ios, "catalog", |x| {
        x["cards"][0]["name"] == "uploaded.txt"
    })
    .await;
    ios.send(RuntimeCommand::MobileTable(
        json!({"action":"take","key":cat["cards"][0]["key"]}).to_string(),
    ))
    .unwrap();
    let saved = mobile_event(&mut ios, "saved", |_| true).await;
    assert_eq!(
        std::fs::read(saved["paths"][0].as_str().unwrap()).unwrap(),
        b"from android"
    );
    // Verify both staged table downloads (other -> hub) and desktop-to-phone table sends
    // (hub -> ios) are accounted in lifetime bulk traffic totals and diagnostics.
    let expected_photo = b"hello third party".len() as u64;
    let expected_uploaded = b"from android".len() as u64;
    let hub_traffic = hub.client().traffic_summary().await.unwrap();
    assert!(
        hub_traffic.bulk_bytes_rx >= expected_photo + expected_uploaded,
        "staged table receives must increment bulk_bytes_rx: got {} expected >= {}",
        hub_traffic.bulk_bytes_rx,
        expected_photo + expected_uploaded
    );
    assert!(
        hub_traffic.bulk_bytes_tx >= expected_photo + expected_uploaded,
        "desktop-to-mobile table sends must increment bulk_bytes_tx: got {} expected >= {}",
        hub_traffic.bulk_bytes_tx,
        expected_photo + expected_uploaded
    );
    let hub_diag = hub.client().diagnostics().await.unwrap();
    assert_eq!(hub_diag.counters.bulk_bytes_rx, hub_traffic.bulk_bytes_rx);
    assert_eq!(hub_diag.counters.bulk_bytes_tx, hub_traffic.bulk_bytes_tx);
    pol.shared_table = false;
    hub.client()
        .set_peer_policy(DeviceId::new("ios"), pol)
        .unwrap();
    let cat = mobile_event(&mut ios, "catalog", |x| x["circles"] == json!([])).await;
    assert_eq!(cat["cards"], json!([]));
    drop((mac_platform, other_platform, ios_platform, android_platform));
    let _ = hub.shutdown().await;
    let _ = other.shutdown().await;
}

#[tokio::test]
async fn mobile_reconnect_follows_verified_computer_to_new_port() {
    use unbezel_runtime::mobile_link::{self, DialError};

    let phone = make_dev("phone", Platform::Ios);
    let phone_key = NodeIdentity::generate("phone").unwrap();
    let mac_key = NodeIdentity::generate("mac").unwrap();
    let bind = |id: &str, key: NodeIdentity| {
        QuicNode::bind(
            SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
            make_dev(id, Platform::MacOs),
            key,
            TrustStore::allow_pairing_tofu(),
            QuicConfig::default(),
        ).unwrap()
    };
    let first = bind("mac", mac_key.clone());
    let second = bind("mac", mac_key.clone());
    let renamed = bind("wrong-id", mac_key);
    let replacement = bind("mac", NodeIdentity::generate("mac").unwrap());
    assert_ne!(first.local_addr().unwrap(), second.local_addr().unwrap());

    let pin = first.fingerprint().full_hex();
    for (node, expected, should_connect) in [
        (&first, first.fingerprint().short_code(), true),
        (&second, pin.clone(), true),
        (&renamed, pin.clone(), false),
        (&replacement, pin.clone(), false),
    ] {
        let result = mobile_link::dial(
            phone.clone(), phone_key.clone(), node.local_addr().unwrap(), "mac", &expected,
        );
        let (result, _) = tokio::join!(result, timeout(Duration::from_secs(1), node.accept()));
        if should_connect {
            assert_eq!(result.unwrap().1.remote_fingerprint().full_hex(), pin);
        } else {
            assert!(
                matches!(result, Err(DialError::IdentityChanged)),
                "{:?}",
                result.err()
            );
        }
    }
}

#[tokio::test]
async fn granting_input_does_not_promote_a_pocket_peer() {
    let desktop = make_dev("desktop", Platform::MacOs);
    let mut phone = make_dev("phone", Platform::Ios);
    phone.role = DeviceRole::Pocket;
    let desktop_node = bind_node(&desktop);
    let phone_node = bind_node(&phone);
    let (session, _phone_session) = connect_pair(&desktop_node, &phone_node).await;
    let dir = tempfile::tempdir().unwrap();
    let (_mock, bundle) = MockPlatform::create();
    let (svcs, rx) = split_platform_bundle(bundle).unwrap();
    let cfg = HubConfig::new(Edge::Right, dir.path().join("desktop"));
    let hub = DeskHubRuntime::spawn(desktop, svcs, rx, cfg).unwrap();
    let client = hub.client();
    client.send(HubCommand::AddPeer {
        session,
        preferred_edge: None,
        origin_mm: None,
    }).unwrap();
    for relation in [PeerRelation::CircleMember, PeerRelation::Personal] {
        client.set_peer_policy(phone.id.clone(), PeerAccessPolicy::for_relation(relation)).unwrap();
        let peers = client.list_peers().await.unwrap();
        assert_eq!(peers[0].device.role, DeviceRole::Pocket);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[allow(clippy::too_many_lines)]
async fn clipboard_files_are_lazy_private_repeatable_and_scoped_to_personal_peers() {
    let dir = tempfile::tempdir().unwrap();
    let make = |name: &str, platform| {
        let dev = make_dev(name, platform);
        let node = bind_node(&dev);
        let (mock, bundle) = MockPlatform::create();
        let (svcs, rx) = split_platform_bundle(bundle).unwrap();
        let mut cfg = HubConfig::new(Edge::Right, dir.path().join(name));
        cfg.auto_materialize_clipboard_max_bytes = 8 * 1024 * 1024;
        (
            node,
            DeskHubRuntime::spawn(dev, svcs, rx, cfg).unwrap(),
            mock,
        )
    };
    let (a, ha, ma) = make("sender", Platform::MacOs);
    let (b, mut hb, mb) = make("receiver", Platform::Windows);
    let (c, hc, mc) = make("third", Platform::MacOs);
    let root = dir.path().join("资料");
    std::fs::create_dir_all(root.join("empty")).unwrap();
    std::fs::write(root.join("note.txt"), b"hello").unwrap();
    ma.copy_files(vec![root.clone()]);
    for (node, hub, name) in [(&b, &hb, "receiver"), (&c, &hc, "third")] {
        ha.client()
            .set_peer_policy(name.into(), PeerAccessPolicy::default())
            .unwrap();
        hub.client()
            .set_peer_policy("sender".into(), PeerAccessPolicy::default())
            .unwrap();
        let (out, incoming) = connect_pair(&a, node).await;
        for (target, session) in [(&ha, out), (hub, incoming)] {
            target
                .client()
                .send(HubCommand::AddPeer {
                    session,
                    preferred_edge: None,
                    origin_mm: None,
                })
                .unwrap();
        }
    }
    peers(&ha, 2).await;
    eventually("clipboard capability baseline", || {
        ma.file_poll_count() >= 6 && mb.file_poll_count() >= 4 && mc.file_poll_count() >= 4
    })
    .await;
    assert!(mb.file_provider().is_none() && mc.file_provider().is_none());
    ma.copy_files(vec![root.clone()]);
    eventually("both peers see file manifest", || {
        mb.file_provider().is_some() && mc.file_provider().is_some()
    })
    .await;
    assert!(!dir.path().join("receiver/资料/note.txt").exists());
    let paste = mb.file_provider().unwrap();
    let first = tokio::task::spawn_blocking(move || paste("资料".as_ref()))
        .await
        .unwrap()
        .unwrap();
    let HubNotification::FilePasteStarted(paste_progress) = recv_until(&mut hb, PATIENCE, |n| {
        matches!(n, HubNotification::FilePasteStarted(_))
    })
    .await
    .unwrap() else {
        unreachable!()
    };
    assert_eq!(paste_progress.total, 5);
    assert_eq!(
        paste_progress
            .meter
            .bytes
            .load(std::sync::atomic::Ordering::Acquire),
        5
    );
    assert_eq!(
        paste_progress.outcome.get(),
        Some(&unbezel_platform::traits::FilePasteOutcome::Delivered)
    );
    assert_eq!(std::fs::read(first.join("note.txt")).unwrap(), b"hello");
    assert!(first.join("empty").is_dir());
    assert!(!first.starts_with(dir.path().join("receiver")));
    assert_eq!(mb.file_provider().unwrap()("资料".as_ref()).unwrap(), first);
    let other = mc.file_provider().unwrap();
    let second = tokio::task::spawn_blocking(move || other("资料".as_ref()))
        .await
        .unwrap()
        .unwrap();
    assert_ne!(first, second);
    assert_eq!(std::fs::read(second.join("note.txt")).unwrap(), b"hello");
    assert!(ma.file_provider().is_none());
    ha.client()
        .send_files_to_peer("receiver".into(), Edge::Left, vec![root])
        .await
        .unwrap();
    let HubNotification::ShelfParked(item) = recv_until(&mut hb, PATIENCE, |n| {
        matches!(n, HubNotification::ShelfParked(_))
    })
    .await
    .unwrap() else {
        unreachable!()
    };
    hb.client()
        .send(HubCommand::TakeShelfItem {
            payload_id: item.offer.id,
            from: Some("sender".into()),
        })
        .unwrap();
    eventually("direct folder transfer", || {
        dir.path().join("receiver/资料/note.txt").is_file()
    })
    .await;
    assert!(dir.path().join("receiver/资料/empty").is_dir());
    let old = mb.file_provider().unwrap();
    ha.client()
        .set_peer_policy(
            "third".into(),
            PeerAccessPolicy::for_relation(PeerRelation::CircleMember),
        )
        .unwrap();
    ha.client().list_peers().await.unwrap();
    let old_third = mc.file_provider().unwrap();
    ma.copy_files(vec![dir.path().join("资料/note.txt")]);
    eventually("new copy", || {
        mb.file_provider()
            .is_some_and(|p| !std::sync::Arc::ptr_eq(&p, &old))
    })
    .await;
    hb.client()
        .set_peer_policy(
            "sender".into(),
            PeerAccessPolicy::for_relation(PeerRelation::CircleMember),
        )
        .unwrap();
    hb.client().list_peers().await.unwrap();
    let revoked = mb.file_provider().unwrap();
    assert!(
        tokio::task::spawn_blocking(move || revoked("note.txt".as_ref()))
            .await
            .unwrap()
            .is_err()
    );
    assert!(std::sync::Arc::ptr_eq(
        &mc.file_provider().unwrap(),
        &old_third
    ));
    // Reverse direction, multi-root and disabled receiver.
    hc.client()
        .send(HubCommand::SetFileClipboard { enabled: false })
        .unwrap();
    hc.client().list_peers().await.unwrap();
    hb.client()
        .set_peer_policy("sender".into(), PeerAccessPolicy::default())
        .unwrap();
    let baseline = mb.file_poll_count();
    eventually("fresh baseline after reauthorization", || {
        mb.file_poll_count() >= baseline + 4
    })
    .await;
    let large = dir.path().join("large.bin");
    std::fs::write(&large, vec![0x4b; 17 * 1024 * 1024]).unwrap();
    mb.copy_files(vec![large, dir.path().join("资料")]);
    eventually("reverse copy", || ma.file_provider().is_some()).await;
    let reverse = ma.file_provider().unwrap();
    let (big, folder) = tokio::task::spawn_blocking(move || {
        (
            reverse("large.bin".as_ref()).unwrap(),
            reverse("资料".as_ref()).unwrap(),
        )
    })
    .await
    .unwrap();
    assert_eq!(std::fs::metadata(big).unwrap().len(), 17 * 1024 * 1024);
    assert!(folder.join("empty").is_dir());
    assert_eq!(std::fs::read(folder.join("note.txt")).unwrap(), b"hello");
    let old_reverse = ma.file_provider().unwrap();
    mb.copy_files(vec![dir.path().join("资料/note.txt")]);
    eventually("next file offer", || {
        ma.file_provider()
            .is_some_and(|p| !std::sync::Arc::ptr_eq(&p, &old_reverse))
    })
    .await;
    let stale = ma.file_provider().unwrap();
    mb.set_local_clipboard("text/plain", b"replacement".to_vec());
    assert!(
        tokio::task::spawn_blocking(move || stale("note.txt".as_ref()))
            .await
            .unwrap()
            .is_err()
    );
    ha.shutdown().await.unwrap();
    hb.shutdown().await.unwrap();
    hc.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[allow(clippy::too_many_lines)]
async fn native_file_drag_viewer_return_and_physical_handoff() {
    use unbezel_proto::{ButtonState, MouseButton};
    let dir = tempfile::tempdir().unwrap();
    let make = |name: &str, platform| {
        let dev = make_dev(name, platform);
        let node = bind_node(&dev);
        let (mock, bundle) = MockPlatform::create();
        if platform == Platform::Windows {
            mock.set_drag_pasteboard_supported(false);
        }
        let (svcs, rx) = split_platform_bundle(bundle).unwrap();
        let mut cfg = HubConfig::new(Edge::Right, dir.path().join(name));
        cfg.poll_local_clipboard = false;
        (
            node,
            DeskHubRuntime::spawn(dev, svcs, rx, cfg).unwrap(),
            mock,
        )
    };
    let (a, mut ha, ma) = make("local", Platform::Windows);
    let (b, hb, mb) = make("remote", Platform::MacOs);
    let root = dir.path().join("资料");
    std::fs::create_dir_all(root.join("empty")).unwrap();
    std::fs::write(root.join("note.txt"), b"hello").unwrap();
    let (out, incoming) = connect_pair(&a, &b).await;
    for (hub, session, name, edge) in [
        (&ha, out, "remote", Edge::Right),
        (&hb, incoming, "local", Edge::Left),
    ] {
        hub.client()
            .set_peer_policy(name.into(), PeerAccessPolicy::default())
            .unwrap();
        hub.client()
            .send(HubCommand::AddPeer {
                session,
                preferred_edge: Some(edge),
                origin_mm: None,
            })
            .unwrap();
    }
    for hub in [&ha, &hb] {
        timeout(PATIENCE, async {
            while !hub
                .client()
                .list_peers()
                .await
                .unwrap()
                .iter()
                .any(|p| p.native_file_drag)
            {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("negotiated drag");
    }
    let client = ha.client();
    let target: DeviceId = "remote".into();
    client
        .send(HubCommand::DropOnViewer {
            target: target.clone(),
            paths: vec![root.clone()],
            x_px: 555.,
            y_px: 343.,
        })
        .unwrap();
    eventually("viewer drop", || mb.peer_drag().is_some()).await;
    let (prepare, ctrl, local_mouse) = mb.peer_drag().unwrap();
    assert!(!local_mouse && ctrl.released());
    assert!(
        mb.injected_actions()
            .contains(&InjectedAction::WarpAbsolute(555., 343.))
    );
    assert!(!dir.path().join("remote/资料").exists());
    let copy = tokio::task::spawn_blocking(move || prepare("资料".as_ref()))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(std::fs::read(copy.join("note.txt")).unwrap(), b"hello");
    assert!(copy.join("empty").is_dir());
    assert!(!copy.starts_with(dir.path().join("remote")));
    client
        .remote_window_mouse_button(
            target.clone(),
            300.,
            340.,
            MouseButton::Left,
            ButtonState::Down,
        )
        .unwrap();
    eventually("remote press", || {
        mb.injected_actions().contains(&InjectedAction::MouseButton(
            MouseButton::Left,
            ButtonState::Down,
        ))
    })
    .await;
    mb.begin_file_drag(vec![root.clone()]);
    client
        .send(HubCommand::DragOutOfViewer {
            target: target.clone(),
        })
        .unwrap();
    eventually("return to controller", || ma.peer_drag().is_some()).await;
    let (take, _, local_mouse) = ma.peer_drag().unwrap();
    assert!(local_mouse);
    assert!(
        mb.injected_actions()
            .contains(&InjectedAction::Key(KeyCode::Escape, KeyState::Down))
    );
    client
        .remote_window_mouse_button(
            target.clone(),
            300.,
            340.,
            MouseButton::Left,
            ButtonState::Up,
        )
        .unwrap();
    let returned = tokio::task::spawn_blocking(move || take("资料".as_ref()))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(std::fs::read(returned.join("note.txt")).unwrap(), b"hello");
    client.send(HubCommand::FocusLocal).unwrap();
    client
        .set_peer_crossing_mode(target.clone(), unbezel_runtime::CrossingMode::Physical)
        .unwrap();
    let _ = client.list_peers().await.unwrap();
    let button = |state| {
        ma.emit_event(PlatformEvent::MouseButton {
            button: MouseButton::Left,
            state,
        });
    };
    for commit in [false, true] {
        // OLE source without a drag pasteboard or drawer on the crossing edge.
        ma.set_external_drag_candidate(true);
        button(ButtonState::Down);
        ma.emit_event(PlatformEvent::PointerMove {
            x_px: 1050.,
            y_px: 540.,
            dx_px: 10.,
            dy_px: 0.,
            now_ms: 10,
        });
        tokio::time::sleep(Duration::from_millis(70)).await;
        ma.begin_file_drag(vec![root.clone()]);
        ma.emit_event(PlatformEvent::PointerMove {
            x_px: 1919.,
            y_px: 540.,
            dx_px: 60.,
            dy_px: 0.,
            now_ms: 100,
        });
        recv_until(&mut ha, Duration::from_secs(3), |n| {
            matches!(
                n,
                HubNotification::EdgeApproach {
                    file_drag: true,
                    ..
                }
            )
        })
        .await
        .expect("confirmed drag on seam");
        client
            .send(HubCommand::DragEdge {
                target: target.clone(),
                edge: Edge::Right,
            })
            .unwrap();
        eventually("physical drag", || {
            mb.peer_drag()
                .is_some_and(|(_, c, _)| !c.released() && !c.cancelled())
        })
        .await;
        let (provide, control, _) = mb.peer_drag().unwrap();
        if !commit {
            ma.emit_event(PlatformEvent::Key {
                code: KeyCode::Escape,
                state: KeyState::Down,
                now_ms: 150,
            });
            ma.emit_event(PlatformEvent::Key {
                code: KeyCode::Escape,
                state: KeyState::Up,
                now_ms: 160,
            });
            eventually("drag cancelled", || control.cancelled()).await;
        }
        button(ButtonState::Up);
        if commit {
            eventually("physical release", || control.released()).await;
        }
        let result = tokio::task::spawn_blocking(move || provide("资料".as_ref()))
            .await
            .unwrap();
        if commit {
            assert_eq!(
                std::fs::read(result.unwrap().join("note.txt")).unwrap(),
                b"hello"
            );
        } else {
            assert!(result.is_err());
        }
        client.send(HubCommand::FocusLocal).unwrap();
        let _ = client.list_peers().await.unwrap();
    }
    // Returning over a physical seam sends Pull before the ordinary Up/FocusLeave.
    let old = ma.peer_drag().unwrap().0;
    let presses = || {
        mb.injected_actions()
            .iter()
            .filter(|action| {
                **action == InjectedAction::MouseButton(MouseButton::Left, ButtonState::Down)
            })
            .count()
    };
    let before = presses();
    client
        .send(HubCommand::FocusDevice {
            target: target.clone(),
        })
        .unwrap();
    eventually("physical control", || ma.is_capture_locked()).await;
    button(ButtonState::Down);
    eventually("physical remote press", || presses() > before).await;
    mb.begin_file_drag(vec![root.clone()]);
    for now_ms in [10_000, 10_300, 10_600] {
        ma.emit_event(PlatformEvent::PointerDelta {
            dx_px: -2300.,
            dy_px: 0.,
            now_ms,
        });
    }
    eventually("physical return", || {
        ma.peer_drag()
            .is_some_and(|(p, _, local)| local && !std::sync::Arc::ptr_eq(&old, &p))
    })
    .await;
    assert!(!ma.is_capture_locked());
    button(ButtonState::Up);
    let (expired, _, _) = ma.peer_drag().unwrap();
    client
        .set_peer_policy(
            target,
            PeerAccessPolicy::for_relation(PeerRelation::CircleMember),
        )
        .unwrap();
    assert!(!client.list_peers().await.unwrap()[0].native_file_drag);
    assert!(
        tokio::task::spawn_blocking(move || expired("资料".as_ref()))
            .await
            .unwrap()
            .is_err()
    );
    assert!(ma.file_provider().is_none() && mb.file_provider().is_none());
    assert!(root.join("note.txt").is_file());
    ha.shutdown().await.unwrap();
    hb.shutdown().await.unwrap();
}
