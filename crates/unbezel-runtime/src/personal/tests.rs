use super::*;
use crate::HubNotification;
use std::time::Duration;
use tokio::time::timeout;
use unbezel_proto::{DeviceCapabilities, DeviceInfo, DeviceRole, DisplaySpec};
use unbezel_transport::{PeerSession, PersonalLink, QuicConfig, QuicNode, TrustStore};

struct Peer {
    space: PersonalSpace,
    info: DeviceInfo,
    node: QuicNode,
    dir: tempfile::TempDir,
}

impl Peer {
    fn new(name: &str, platform: Platform) -> Self {
        let info = DeviceInfo::new(
            name.into(),
            name,
            platform,
            DeviceRole::Control,
            DisplaySpec::from_diagonal_inches(1080, 1920, 7., 1.),
            DeviceCapabilities::desktop_full(),
        );
        let identity = NodeIdentity::generate(name).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let space = PersonalSpace::open(dir.path().join("roster.json"), identity.clone()).unwrap();
        let node = QuicNode::bind(
            "127.0.0.1:0".parse().unwrap(),
            info.clone(),
            identity,
            TrustStore::allow_pairing_tofu(),
            QuicConfig::app_listener(),
        )
        .unwrap();
        Self {
            space,
            info,
            node,
            dir,
        }
    }

    async fn connect(
        &self,
        other: &Self,
        mode: PersonalLink,
    ) -> Result<(PeerSession, PeerSession)> {
        let (a, b) = tokio::join!(
            self.node
                .connect_personal(other.node.local_addr().unwrap(), mode),
            other.node.accept()
        );
        let a = a.unwrap();
        let b = b.unwrap().unwrap();
        let (ours, theirs) = tokio::join!(
            self.space.admit(&a, &self.info),
            other.space.admit(&b, &other.info)
        );
        ours?;
        theirs?;
        Ok((a, b))
    }

    fn reload(&self) -> PersonalSpace {
        PersonalSpace::open(self.space.path.clone(), (*self.space.identity).clone()).unwrap()
    }

    async fn wait(&self, expected: usize) {
        let mut updates = self.space.state.subscribe();
        timeout(Duration::from_secs(4), async {
            while self.space.devices().len() != expected {
                updates.changed().await.unwrap();
            }
        })
        .await
        .unwrap_or_else(|_| panic!("{}: {:?}", self.info.id, self.space.devices()));
    }
}

#[tokio::test]
async fn old_connections_are_rejected_and_each_device_joins_once() {
    use PersonalLink::{Pair, Resume};
    let win = Peer::new("windows", Platform::Windows);
    let mac = Peer::new("mac", Platform::MacOs);
    let phone = Peer::new("android", Platform::Android);
    let win_code = win.node.fingerprint().short_code();
    let phone_code = phone.node.fingerprint().short_code();
    let addr = mac.node.local_addr().unwrap();
    for client in [&win, &phone] {
        assert!(client.node.connect(addr).await.is_err());
    }
    assert!(mac.space.devices().is_empty());
    assert!(win.space.reconnect_candidate(&phone_code).is_none());

    let _desktop = win.connect(&mac, Pair).await.unwrap();
    assert!(mac.space.has_code(&win_code));
    assert!(!mac.space.has_code(&phone_code));
    assert_eq!(win.space.devices().len(), 1);

    let _mobile = mac.connect(&phone, Pair).await.unwrap();
    win.wait(2).await;
    assert!(mac.space.has_code(&phone_code));
    assert_eq!(
        win.space.reconnect_candidate(&phone_code),
        Some(phone.space.owner.clone())
    );
    assert_eq!(win.reload().devices().len(), 2);
    let _automatic = win.connect(&phone, Resume).await.unwrap();
}

#[tokio::test]
async fn four_nodes_split_merge_and_remove_concurrent_introduction() {
    use PersonalLink::{Pair, Resume};
    let win = Peer::new("windows", Platform::Windows);
    let mac = Peer::new("mac", Platform::MacOs);
    let phone = Peer::new("android", Platform::Android);
    let ipad = Peer::new("ipad", Platform::Ios);
    let extra = Peer::new("newphone", Platform::Android);
    let (between, _) = mac.connect(&win, Pair).await.unwrap();
    let _away = phone.connect(&mac, Pair).await.unwrap();
    win.wait(2).await;
    let _home = win.connect(&ipad, Pair).await.unwrap();
    phone.wait(3).await;
    assert_eq!(ipad.reload().devices().len(), 3);
    between.close("leave home");
    win.space.remove(&phone.space.owner).unwrap();
    ipad.wait(2).await;
    assert!(win.space.pending_receipts().contains(&mac.space.owner));
    let _new = phone.connect(&extra, Pair).await.unwrap();
    mac.wait(4).await;
    let _back = mac.connect(&win, Resume).await.unwrap();
    mac.wait(2).await;
    assert!(mac.space.allows(&ipad.space.owner));
    assert!(!mac.space.allows(&phone.space.owner));
    assert!(!mac.space.allows(&extra.space.owner));
    let keys = |peer: &Peer| {
        peer.reload()
            .state
            .borrow()
            .roster
            .members
            .keys()
            .cloned()
            .collect::<Ids>()
    };
    assert_eq!(keys(&win), keys(&mac));
    timeout(Duration::from_secs(3), async {
        while !win.space.pending_receipts().is_empty() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert!(win.reload().pending_receipts().is_empty());
    assert!(phone.connect(&win, Resume).await.is_err());
    assert!(extra.connect(&win, Resume).await.is_err());
    let _confirmed = win.connect(&extra, Pair).await.unwrap();
    ipad.wait(3).await;
    assert!(ipad.reload().allows(&extra.space.owner));
    assert!(!ipad.reload().allows(&phone.space.owner));
}

#[tokio::test]
async fn pause_survives_restart_and_first_pair_can_leave() {
    use PersonalLink::{Pair, Resume};
    let a = Peer::new("one", Platform::Android);
    let b = Peer::new("two", Platform::Ios);
    let c = Peer::new("three", Platform::Windows);
    let d = Peer::new("four", Platform::MacOs);
    let _ab = a.connect(&b, Pair).await.unwrap();
    let _bc = b.connect(&c, Pair).await.unwrap();
    a.wait(2).await;
    let pause = &c.space.owner;
    a.space.set_paused(pause, true).unwrap();
    assert!(!a.reload().allows(pause));
    assert!(c.connect(&a, Resume).await.is_err());
    a.space.set_paused(pause, false).unwrap();
    let _ac = c.connect(&a, Resume).await.unwrap();
    a.space.leave().unwrap();
    c.wait(1).await;
    b.space.leave().unwrap();
    c.wait(0).await;
    let _cd = c.connect(&d, Pair).await.unwrap();
    assert!(d.space.allows(&c.space.owner));
    assert!(!d.space.allows(&a.space.owner));
    assert!(!d.space.allows(&b.space.owner));
}

#[tokio::test]
async fn no_silent_merge_replacement_or_private_key_in_storage() {
    let a = Peer::new("one", Platform::Ios);
    let b = Peer::new("two", Platform::Android);
    let c = Peer::new("two", Platform::Android);
    let d = Peer::new("four", Platform::MacOs);
    let _ab = a.connect(&b, PersonalLink::Pair).await.unwrap();
    let _cd = c.connect(&d, PersonalLink::Pair).await.unwrap();
    assert!(c.connect(&a, PersonalLink::Pair).await.is_err());
    assert!(c.connect(&a, PersonalLink::Resume).await.is_err());
    let raw = std::fs::read_to_string(&a.space.path).unwrap();
    assert!(!raw.contains("key_der"));
    assert!(PersonalSpace::open(a.space.path.clone(), (*b.space.identity).clone()).is_err());
    std::fs::write(&a.space.path, raw.replace("two", "other")).unwrap();
    assert!(PersonalSpace::open(a.space.path.clone(), (*a.space.identity).clone()).is_err());
}

#[tokio::test]
async fn offline_exit_ack_and_explicit_readmission_do_not_revive_stale_grants() {
    use PersonalLink::{Pair, Resume};
    let a = Peer::new("one", Platform::Android);
    let b = Peer::new("two", Platform::Ios);
    let (link, _) = a.connect(&b, Pair).await.unwrap();
    link.close("offline");
    let old = a.space.state.borrow().roster.records.clone();
    let old_id = a.space.state.borrow().roster.members[&b.space.owner]
        .admission
        .clone();
    b.space.leave().unwrap();
    assert!(!b.reload().joined());
    assert!(b.space.pending_receipts().contains(&a.space.owner));
    assert!(b.connect(&a, Resume).await.is_err());
    assert!(!a.reload().allows(&b.space.owner));
    assert!(b.reload().pending_receipts().is_empty());
    a.space.commit(|state| state.roster.merge(old)).unwrap();
    assert!(!a.space.allows(&b.space.owner));
    let (link, _) = a.connect(&b, Pair).await.unwrap();
    let new_id = a.space.state.borrow().roster.members[&b.space.owner]
        .admission
        .clone();
    assert_ne!(old_id, new_id);
    link.close("offline again");
    a.space.remove(&b.space.owner).unwrap();
    assert!(b.connect(&a, Resume).await.is_err());
    let _new = b.connect(&a, Pair).await.unwrap();
    assert!(a.reload().allows(&b.space.owner));
    assert!(b.reload().allows(&a.space.owner));
}

#[tokio::test]
async fn retry_after_local_write_failure_preserves_the_blocked_removal() {
    let a = Peer::new("one", Platform::Android);
    let b = Peer::new("two", Platform::Ios);
    let _pair = a.connect(&b, PersonalLink::Pair).await.unwrap();
    let file = &a.space.path;
    std::fs::remove_file(file).unwrap();
    std::fs::create_dir(file).unwrap();
    assert!(a.space.remove(&b.space.owner).is_err());
    assert!(a.space.is_blocked());
    assert!(!a.space.allows(&b.space.owner));
    assert!(a.space.commit(|_| Ok(())).is_err());
    std::fs::remove_dir(file).unwrap();
    a.space.retry_save().unwrap();
    assert!(!a.space.is_blocked());
    assert!(a.reload().devices().is_empty());
    assert!(
        a.reload()
            .has_code(&b.space.identity.fingerprint().short_code())
    );
}

/// Virus scanners and indexers briefly hold freshly written files open.
#[cfg(windows)]
#[tokio::test]
async fn briefly_locked_roster_file_does_not_block_the_space() {
    use std::os::windows::fs::OpenOptionsExt;
    const FILE_SHARE_READ: u32 = 1;
    let a = Peer::new("one", Platform::Windows);
    let b = Peer::new("two", Platform::MacOs);
    let _pair = a.connect(&b, PersonalLink::Pair).await.unwrap();
    let scanner = std::fs::OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ)
        .open(&a.space.path)
        .unwrap();
    let release = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(30));
        drop(scanner);
    });
    a.space.set_paused(&b.space.owner, true).unwrap();
    release.join().unwrap();
    assert!(!a.space.is_blocked());
    assert!(a.reload().devices()[0].paused);
}

#[tokio::test]
async fn interrupted_first_admission_recovers_the_same_countersigned_record() {
    let mut a = Peer::new("one", Platform::Android);
    let b = Peer::new("two", Platform::Ios);
    let (link, _) = a.connect(&b, PersonalLink::Pair).await.unwrap();
    link.close("interrupt");
    let original = b.space.state.borrow().roster.space.clone();
    // One of the two writes was lost. Reconfirm with the same TLS identities.
    std::fs::remove_file(&a.space.path).unwrap();
    a.space = a.reload();
    assert!(a.connect(&b, PersonalLink::Resume).await.is_err());
    let _pair = b.connect(&a, PersonalLink::Pair).await.unwrap();
    assert_eq!(a.reload().state.borrow().roster.space, original);
    assert_eq!(a.space.state.borrow().roster.records.len(), 1);
}

use crate::{DeskHubHandle, DeskHubRuntime, HubCommand, HubConfig, split_platform_bundle};
use unbezel_platform::MockPlatform;
use unbezel_proto::{ControlMessage, Edge, KeyCode, KeyState};

impl Peer {
    fn hub(&self) -> (MockPlatform, DeskHubHandle) {
        let (mock, bundle) = MockPlatform::create();
        let (services, rx) = split_platform_bundle(bundle).unwrap();
        let config = HubConfig::new(Edge::Right, self.dir.path().to_owned());
        let hub = DeskHubRuntime::spawn(self.info.clone(), services, rx, config).unwrap();
        (mock, hub)
    }
}

fn add(hub: &DeskHubHandle, session: PeerSession) {
    hub.send(HubCommand::AddPeer {
        session,
        preferred_edge: None,
        origin_mm: None,
    })
    .unwrap();
}

async fn eventually(test: impl Fn() -> bool) {
    timeout(Duration::from_secs(3), async {
        while !test() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn clipboard_skips_offline_contents_and_materializes_once_without_echo() {
    let a = Peer::new("one", Platform::MacOs);
    let b = Peer::new("two", Platform::Windows);
    let (src, hub_a) = a.hub();
    let (dst, hub_b) = b.hub();
    src.set_local_clipboard("text/plain", b"old".to_vec());
    let (ab, ba) = a.connect(&b, PersonalLink::Pair).await.unwrap();
    add(&hub_a, ab);
    add(&hub_b, ba);
    let peers = hub_a.client().list_peers().await.unwrap();
    assert_eq!(peers[0].fingerprint, b.space.owner);
    tokio::time::sleep(Duration::from_millis(650)).await;
    assert!(dst.remote_lazy_offers().is_empty());
    src.set_local_clipboard("text/plain", b"new".to_vec());
    eventually(|| !dst.remote_lazy_offers().is_empty()).await;
    assert_eq!(src.clipboard_read_count(), 0);
    hub_b
        .send(HubCommand::RequestRemoteClipboardPaste {
            mime_type: "text/plain".into(),
        })
        .unwrap();
    eventually(|| dst.get_clipboard_bytes("text/plain").as_deref() == Some(b"new")).await;
    tokio::time::sleep(Duration::from_millis(600)).await;
    assert!(src.remote_lazy_offers().is_empty());
    assert_eq!(dst.remote_lazy_offers().len(), 1);
    assert_eq!(src.clipboard_read_count(), 1);
    let _ = hub_a.shutdown().await;
    let _ = hub_b.shutdown().await;
}

#[tokio::test]
async fn desktop_auto_clipboard_syncs_under_limit_skips_oversized_and_never_echoes() {
    let a = Peer::new("mac", Platform::MacOs);
    let b = Peer::new("win", Platform::Windows);

    let mut cfg_a = HubConfig::new(Edge::Right, a.dir.path().to_owned());
    cfg_a.personal_space = Some(a.space.clone());
    cfg_a.auto_materialize_clipboard_max_bytes = 64;
    let (mock_a, bundle_a) = MockPlatform::create();
    let (svc_a, rx_a) = crate::split_platform_bundle(bundle_a).unwrap();
    let hub_a = DeskHubRuntime::spawn(a.info.clone(), svc_a, rx_a, cfg_a).unwrap();

    let mut cfg_b = HubConfig::new(Edge::Left, b.dir.path().to_owned());
    cfg_b.personal_space = Some(b.space.clone());
    cfg_b.auto_materialize_clipboard_max_bytes = 64;
    let (mock_b, bundle_b) = MockPlatform::create();
    let (svc_b, rx_b) = crate::split_platform_bundle(bundle_b).unwrap();
    let hub_b = DeskHubRuntime::spawn(b.info.clone(), svc_b, rx_b, cfg_b).unwrap();

    let (ab, ba) = a.connect(&b, PersonalLink::Pair).await.unwrap();
    add(&hub_a, ab);
    add(&hub_b, ba);
    eventually(|| hub_a.client().local_device().id == a.info.id).await;
    tokio::time::sleep(Duration::from_millis(450)).await;

    // 1. Small text automatically materializes on B without manual paste and without echoing to A.
    mock_a.set_local_clipboard("text/plain", b"hello-auto".to_vec());
    eventually(|| mock_b.get_clipboard_bytes("text/plain").as_deref() == Some(b"hello-auto")).await;
    tokio::time::sleep(Duration::from_millis(450)).await;
    assert!(mock_a.remote_lazy_offers().is_empty());
    assert_eq!(mock_a.clipboard_read_count(), 1);

    // 2. Oversized image (> 64B cap) stays lazy until explicitly requested.
    let big = vec![0xAB; 128];
    mock_a.set_local_clipboard("image/png", big.clone());
    eventually(|| mock_b.remote_lazy_offers().len() == 2).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(mock_a.clipboard_read_count(), 1);
    assert!(mock_b.get_clipboard_bytes("image/png").is_none());

    // 3. Inline sensitive OTP sync arrives in 1 RTT without reading local clipboard bytes.
    hub_a
        .send(HubCommand::PublishInlineClipboard {
            text: "559102".to_owned(),
            sensitive: true,
            label: Some("测试银行".to_owned()),
            targets: None,
            expires_at: None,
            ack_reply: None,
        })
        .unwrap();
    eventually(|| mock_b.get_clipboard_bytes("text/plain").as_deref() == Some(b"559102")).await;
    assert_eq!(mock_a.clipboard_read_count(), 1);

    let _ = hub_a.shutdown().await;
    let _ = hub_b.shutdown().await;
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn clipboard_exact_threshold_oversized_png_manual_pull_and_inline_manual_fallback() {
    let a = Peer::new("mac", Platform::MacOs);
    let b = Peer::new("win", Platform::Windows);

    let mut cfg_a = HubConfig::new(Edge::Right, a.dir.path().to_owned());
    cfg_a.personal_space = Some(a.space.clone());
    cfg_a.auto_materialize_clipboard_max_bytes = 64;
    let (mock_a, bundle_a) = MockPlatform::create();
    let (svc_a, rx_a) = crate::split_platform_bundle(bundle_a).unwrap();
    let hub_a = DeskHubRuntime::spawn(a.info.clone(), svc_a, rx_a, cfg_a).unwrap();

    let mut cfg_b = HubConfig::new(Edge::Left, b.dir.path().to_owned());
    cfg_b.personal_space = Some(b.space.clone());
    cfg_b.auto_materialize_clipboard_max_bytes = 64;
    let (mock_b, bundle_b) = MockPlatform::create();
    let (svc_b, rx_b) = crate::split_platform_bundle(bundle_b).unwrap();
    let mut hub_b = DeskHubRuntime::spawn(b.info.clone(), svc_b, rx_b, cfg_b).unwrap();

    let (ab, ba) = a.connect(&b, PersonalLink::Pair).await.unwrap();
    add(&hub_a, ab);
    add(&hub_b, ba);
    tokio::time::sleep(Duration::from_millis(450)).await;

    // 1. Exact threshold: 64 bytes auto-syncs; 65 bytes stays lazy.
    let exact = vec![b'x'; 64];
    mock_a.set_local_clipboard("text/plain", exact.clone());
    eventually(|| mock_b.get_clipboard_bytes("text/plain").as_deref() == Some(exact.as_slice()))
        .await;

    let over_one = vec![b'y'; 65];
    mock_a.set_local_clipboard("text/plain", over_one.clone());
    eventually(|| mock_b.remote_lazy_offers().len() == 2).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(
        mock_b.get_clipboard_bytes("text/plain").as_deref(),
        Some(exact.as_slice()),
        "bytes == limit + 1 must remain lazy"
    );

    // 2. Oversized PNG (> 64 B) stays lazy, then manual pull for `image/png` succeeds.
    let big_png = vec![0x89; 128];
    mock_a.set_local_clipboard("image/png", big_png.clone());
    eventually(|| mock_b.remote_lazy_offers().len() == 3).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(mock_b.get_clipboard_bytes("image/png").is_none());
    hub_b
        .send(HubCommand::RequestRemoteClipboardPaste {
            mime_type: "image/png".to_owned(),
        })
        .unwrap();
    eventually(|| mock_b.get_clipboard_bytes("image/png").as_deref() == Some(big_png.as_slice()))
        .await;

    // 3. When receiver disables auto-sync, inline OTP is retained in memory (not written yet)
    //    and manual retrieval succeeds with original offer_id even after auto-sync is off.
    hub_b
        .send(HubCommand::SetAutoMaterializeClipboard { max_bytes: 0 })
        .unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;
    while hub_b.notifications.try_recv().is_ok() {}

    hub_a
        .send(HubCommand::PublishInlineClipboard {
            text: "741852".to_owned(),
            sensitive: true,
            label: Some("招商银行".to_owned()),
            targets: None,
            expires_at: None,
            ack_reply: None,
        })
        .unwrap();

    let (received_offer_id, was_materialized) = timeout(Duration::from_secs(2), async {
        while let Some(note) = hub_b.notifications.recv().await {
            if let HubNotification::ClipboardInlineReceived {
                offer_id,
                materialized,
                ..
            } = note
            {
                return (offer_id, materialized);
            }
        }
        panic!("expected ClipboardInlineReceived");
    })
    .await
    .unwrap();
    assert!(!was_materialized, "auto-sync disabled must not auto-write inline OTP");
    assert_ne!(
        mock_b.get_clipboard_bytes("text/plain").as_deref(),
        Some(b"741852".as_slice())
    );

    // Manual retrieval materializes the retained inline OTP even after sender shuts down.
    let _ = hub_a.shutdown().await;
    tokio::time::sleep(Duration::from_millis(80)).await;
    hub_b
        .send(HubCommand::RequestRemoteClipboardPaste {
            mime_type: "text/plain".to_owned(),
        })
        .unwrap();
    let materialized_id = timeout(Duration::from_secs(2), async {
        while let Some(note) = hub_b.notifications.recv().await {
            if let HubNotification::ClipboardMaterialized { offer_id, .. } = note {
                return offer_id;
            }
        }
        panic!("expected ClipboardMaterialized for manual inline retrieval");
    })
    .await
    .unwrap();
    assert_eq!(materialized_id, received_offer_id);
    assert_eq!(
        mock_b.get_clipboard_bytes("text/plain").as_deref(),
        Some(b"741852".as_slice())
    );
    let _ = hub_b.shutdown().await;
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn auto_fetch_revalidates_actual_payload_size_and_live_disable_and_legacy_inline_fallback() {
    use unbezel_proto::{PayloadId, PayloadKind, PayloadOffer};

    let receiver = Peer::new("mac-rx", Platform::MacOs);
    let sender = Peer::new("win-tx", Platform::Windows);

    let mut cfg_rx = HubConfig::new(Edge::Left, receiver.dir.path().to_owned());
    cfg_rx.personal_space = Some(receiver.space.clone());
    cfg_rx.auto_materialize_clipboard_max_bytes = 64;
    let (mock_rx, bundle_rx) = MockPlatform::create();
    let (svc_rx, rx_plat) = crate::split_platform_bundle(bundle_rx).unwrap();
    let hub_rx = DeskHubRuntime::spawn(receiver.info.clone(), svc_rx, rx_plat, cfg_rx).unwrap();

    let (rx_sess, tx_sess) = receiver.connect(&sender, PersonalLink::Pair).await.unwrap();
    add(&hub_rx, rx_sess);
    tokio::time::sleep(Duration::from_millis(120)).await;

    // 1. Under-advertised offer (advertises 16B <= 64B cap, sends 100B actual payload) must be dropped.
    tx_sess
        .send_control(&ControlMessage::ClipboardOffer(PayloadOffer {
            id: PayloadId(501),
            source: sender.info.id.clone(),
            generation: 1,
            kind: PayloadKind::Clipboard {
                mime_types: vec!["text/plain".to_owned()],
            },
            total_bytes: 16,
            lazy: true,
        }))
        .await
        .unwrap();
    timeout(Duration::from_secs(2), async {
        loop {
            if let Some(ControlMessage::ClipboardFetchRequest { offer_id, .. }) =
                tx_sess.recv_control().await.unwrap()
                && offer_id == PayloadId(501)
            {
                break;
            }
        }
    })
    .await
    .expect("receiver auto-fetches offer 501");
    tx_sess
        .send_clipboard_bulk(PayloadId(501), "text/plain".to_owned(), &[b'Z'; 100])
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert!(
        mock_rx.get_clipboard_bytes("text/plain").is_none(),
        "actual payload exceeding auto cap must not be written"
    );

    // 2. Live-disabling auto-sync while an auto-fetch is in-flight drops the incoming auto write.
    tx_sess
        .send_control(&ControlMessage::ClipboardOffer(PayloadOffer {
            id: PayloadId(502),
            source: sender.info.id.clone(),
            generation: 2,
            kind: PayloadKind::Clipboard {
                mime_types: vec!["text/plain".to_owned()],
            },
            total_bytes: 12,
            lazy: true,
        }))
        .await
        .unwrap();
    timeout(Duration::from_secs(2), async {
        loop {
            if let Some(ControlMessage::ClipboardFetchRequest { offer_id, .. }) =
                tx_sess.recv_control().await.unwrap()
                && offer_id == PayloadId(502)
            {
                break;
            }
        }
    })
    .await
    .expect("receiver auto-fetches offer 502");
    hub_rx
        .send(HubCommand::SetAutoMaterializeClipboard { max_bytes: 0 })
        .unwrap();
    tokio::time::sleep(Duration::from_millis(60)).await;
    tx_sess
        .send_clipboard_bulk(PayloadId(502), "text/plain".to_owned(), b"should-drop!")
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert!(
        mock_rx.get_clipboard_bytes("text/plain").is_none(),
        "live-disabled auto-sync must drop in-flight auto fetch"
    );

    // 3. Legacy v3 peer fallback: tx_sess never echoed CLIPBOARD_INLINE_CAP_PROBE, so publishing
    //    an inline OTP from hub_rx falls back to ClipboardOffer + ClipboardFetchRequest served
    //    directly from local_inline_offers.
    hub_rx
        .send(HubCommand::PublishInlineClipboard {
            text: "904118".to_owned(),
            sensitive: true,
            label: Some("测试".to_owned()),
            targets: None,
            expires_at: None,
            ack_reply: None,
        })
        .unwrap();
    let legacy_offer = timeout(Duration::from_secs(2), async {
        loop {
            match tx_sess.recv_control().await.unwrap() {
                Some(ControlMessage::ClipboardOffer(offer)) => return offer,
                Some(ControlMessage::ClipboardInline(_)) => {
                    panic!("legacy peer without capability probe must not receive ClipboardInline")
                }
                _ => {}
            }
        }
    })
    .await
    .expect("legacy peer receives fallback ClipboardOffer");
    tx_sess
        .send_control(&ControlMessage::ClipboardFetchRequest {
            offer_id: legacy_offer.id,
            mime_type: "text/plain".to_owned(),
        })
        .await
        .unwrap();
    let bulk = timeout(
        Duration::from_secs(2),
        tx_sess.accept_typed_bulk(sender.dir.path()),
    )
    .await
    .unwrap()
    .expect("legacy bulk stream");
    match bulk {
        unbezel_transport::ReceivedBulkPayload::Clipboard {
            offer_id, bytes, ..
        } => {
            assert_eq!(offer_id, legacy_offer.id);
            assert_eq!(bytes, b"904118");
        }
        other => panic!("expected Clipboard bulk payload, got {other:?}"),
    }

    let _ = hub_rx.shutdown().await;
}

#[tokio::test]
async fn windows_clipboard_event_and_poll_deduplicate_by_sequence() {
    use unbezel_platform::PlatformEvent;

    let sender = Peer::new("win-src", Platform::Windows);
    let receiver = Peer::new("mac-dst", Platform::MacOs);

    let mut cfg_src = HubConfig::new(Edge::Right, sender.dir.path().to_owned());
    cfg_src.personal_space = Some(sender.space.clone());
    let (mock_src, bundle_src) = MockPlatform::create();
    let (svc_src, _) = crate::split_platform_bundle(bundle_src).unwrap();
    let clip_src = Arc::clone(&svc_src.clipboard);
    let (plat_tx, plat_rx) = tokio::sync::mpsc::unbounded_channel();
    let hub_src = DeskHubRuntime::spawn(sender.info.clone(), svc_src, plat_rx, cfg_src).unwrap();

    let mut cfg_dst = HubConfig::new(Edge::Left, receiver.dir.path().to_owned());
    cfg_dst.personal_space = Some(receiver.space.clone());
    cfg_dst.auto_materialize_clipboard_max_bytes = 1024;
    let (mock_dst, bundle_dst) = MockPlatform::create();
    let (svc_dst, dst_plat) = crate::split_platform_bundle(bundle_dst).unwrap();
    let hub_dst = DeskHubRuntime::spawn(receiver.info.clone(), svc_dst, dst_plat, cfg_dst).unwrap();

    let (sd, ds) = sender.connect(&receiver, PersonalLink::Pair).await.unwrap();
    add(&hub_src, sd);
    add(&hub_dst, ds);
    tokio::time::sleep(Duration::from_millis(450)).await;

    mock_src.set_local_clipboard("text/plain", b"win-once".to_vec());
    let seq = clip_src
        .read_local_meta()
        .unwrap()
        .unwrap()
        .sequence;
    plat_tx
        .send(PlatformEvent::ClipboardChanged {
            sequence: seq,
            mime_types: vec!["text/plain".to_owned()],
            total_bytes: 8,
        })
        .unwrap();
    // Duplicate notification with same sequence + subsequent 300ms poll must not double-publish.
    plat_tx
        .send(PlatformEvent::ClipboardChanged {
            sequence: seq,
            mime_types: vec!["text/plain".to_owned()],
            total_bytes: 8,
        })
        .unwrap();

    eventually(|| mock_dst.get_clipboard_bytes("text/plain").as_deref() == Some(b"win-once")).await;
    tokio::time::sleep(Duration::from_millis(450)).await;
    assert_eq!(
        mock_dst.remote_lazy_offers().len(),
        1,
        "ClipboardChanged + poller must emit exactly one offer per native sequence"
    );

    let _ = hub_src.shutdown().await;
    let _ = hub_dst.shutdown().await;
}

#[tokio::test]
async fn signed_input_needs_entry_and_ignores_stale_controller_and_bystander_loss() {
    let target = Peer::new("target", Platform::Android);
    let one = Peer::new("one", Platform::Windows);
    let two = Peer::new("two", Platform::MacOs);
    let (to_one, first) = target.connect(&one, PersonalLink::Pair).await.unwrap();
    let (to_two, second) = target.connect(&two, PersonalLink::Pair).await.unwrap();
    let (mock, hub) = target.hub();
    add(&hub, to_one);
    add(&hub, to_two);
    assert_eq!(hub.client().list_peers().await.unwrap().len(), 2);
    let enter = ControlMessage::FocusEnter {
        target: target.info.id.clone(),
        entry_x_px: 1.,
        entry_y_px: 10.,
        generation: 1,
    };
    let down = |code| ControlMessage::Key {
        code,
        state: KeyState::Down,
    };
    first.send_control(&down(KeyCode::KeyA)).await.unwrap();
    tokio::time::sleep(Duration::from_millis(40)).await;
    assert!(mock.held_keys().is_empty());
    first.send_control(&enter).await.unwrap();
    first.send_control(&down(KeyCode::KeyA)).await.unwrap();
    eventually(|| mock.held_keys() == vec![KeyCode::KeyA]).await;
    second.send_control(&enter).await.unwrap();
    second
        .send_control(&down(KeyCode::ShiftLeft))
        .await
        .unwrap();
    eventually(|| mock.held_keys() == vec![KeyCode::ShiftLeft]).await;
    first.send_control(&down(KeyCode::KeyA)).await.unwrap();
    first
        .send_control(&ControlMessage::ReleaseAllInputs)
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(40)).await;
    assert_eq!(mock.held_keys(), vec![KeyCode::ShiftLeft]);
    first.close("bystander disconnected");
    timeout(Duration::from_secs(2), async {
        while hub.client().list_peers().await.unwrap().len() != 1 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(mock.held_keys(), vec![KeyCode::ShiftLeft]);
    target.space.remove(&two.space.owner).unwrap();
    eventually(|| mock.held_keys().is_empty()).await;
    let _ = hub.shutdown().await;
}

#[tokio::test]
async fn pinned_inline_otp_excludes_replacement_connection_drops_expired_and_requires_ack() {
    let a = Peer::new("phone-a", Platform::Ios);
    let b = Peer::new("mac-b", Platform::MacOs);

    let mut cfg_a = HubConfig::new(Edge::Right, a.dir.path().to_owned());
    cfg_a.personal_space = Some(a.space.clone());
    let (_mock_a, bundle_a) = MockPlatform::create();
    let (svc_a, rx_a) = crate::split_platform_bundle(bundle_a).unwrap();
    let mut hub_a = DeskHubRuntime::spawn(a.info.clone(), svc_a, rx_a, cfg_a).unwrap();

    let (ab1, ba1) = a.connect(&b, PersonalLink::Pair).await.unwrap();
    add(&hub_a, ab1);
    let gen1 = timeout(Duration::from_secs(2), async {
        while let Some(note) = hub_a.notifications.recv().await {
            if let HubNotification::PersonalConnected { generation, .. } = note {
                return generation;
            }
        }
        panic!("expected PersonalConnected");
    })
    .await
    .unwrap();
    let fp_b = b.space.owner.clone();

    // 1. Expired inline request must be dropped without sending anything.
    let (tx_exp, rx_exp) = tokio::sync::oneshot::channel();
    hub_a
        .send(HubCommand::PublishInlineClipboard {
            text: "111111".to_owned(),
            sensitive: true,
            label: None,
            targets: Some(vec![(b.info.id.clone(), gen1, fp_b.clone())]),
            expires_at: Some(
                std::time::Instant::now()
                    .checked_sub(Duration::from_secs(1))
                    .unwrap_or_else(std::time::Instant::now),
            ),
            ack_reply: Some(tx_exp),
        })
        .unwrap();
    assert!(rx_exp.await.unwrap().is_empty());

    // 2. Replace connection (gen1 -> gen2); an OTP pinned to gen1 MUST NOT reach gen2.
    ba1.close("replaced");
    let (ab2, ba2) = a.connect(&b, PersonalLink::Resume).await.unwrap();
    add(&hub_a, ab2);
    let gen2 = timeout(Duration::from_secs(2), async {
        while let Some(note) = hub_a.notifications.recv().await {
            if let HubNotification::PersonalConnected { generation, .. } = note
                && generation != gen1
            {
                return generation;
            }
        }
        panic!("expected second PersonalConnected");
    })
    .await
    .unwrap();
    assert_ne!(gen1, gen2);

    let (tx_stale, rx_stale) = tokio::sync::oneshot::channel();
    hub_a
        .send(HubCommand::PublishInlineClipboard {
            text: "222222".to_owned(),
            sensitive: true,
            label: None,
            targets: Some(vec![(b.info.id.clone(), gen1, fp_b.clone())]),
            expires_at: Some(std::time::Instant::now() + Duration::from_secs(3)),
            ack_reply: Some(tx_stale),
        })
        .unwrap();
    assert!(
        rx_stale.await.unwrap().is_empty(),
        "stale conn_gen target must be excluded from replacement connection"
    );

    // 3. Stalled / abruptly disconnected peer during delivery must NOT confirm receipt.
    let (tx_drop, rx_drop) = tokio::sync::oneshot::channel();
    hub_a
        .send(HubCommand::PublishInlineClipboard {
            text: "333333".to_owned(),
            sensitive: true,
            label: None,
            targets: Some(vec![(b.info.id.clone(), gen2, fp_b.clone())]),
            expires_at: Some(std::time::Instant::now() + Duration::from_millis(600)),
            ack_reply: Some(tx_drop),
        })
        .unwrap();
    ba2.close("forced disconnect mid-delivery");
    let confirmed_after_drop = timeout(Duration::from_secs(2), rx_drop)
        .await
        .unwrap()
        .unwrap();
    assert!(
        confirmed_after_drop.is_empty(),
        "disconnected peer without application-level ACK must not report confirmed delivery"
    );

    let _ = hub_a.shutdown().await;
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn sequence_bound_publish_legacy_ack_and_replacement_freshness_reset() {
    use unbezel_proto::{InlineClipboard, PayloadId, PayloadKind, PayloadOffer};

    // Part 1 (B3): Stale PublishLocalClipboardIfSequence must NOT rebroadcast newer/remote content.
    let phone = Peer::new("phone-seq", Platform::Android);
    let mac = Peer::new("mac-seq", Platform::MacOs);

    let mut cfg_phone = HubConfig::new(Edge::Right, phone.dir.path().to_owned());
    cfg_phone.personal_space = Some(phone.space.clone());
    cfg_phone.poll_local_clipboard = false;
    cfg_phone.auto_materialize_clipboard_max_bytes = 1024;
    let (mock_phone, bundle_phone) = MockPlatform::create();
    let (svc_phone, rx_phone) = crate::split_platform_bundle(bundle_phone).unwrap();
    let clip_phone = Arc::clone(&svc_phone.clipboard);
    let hub_phone = DeskHubRuntime::spawn(phone.info.clone(), svc_phone, rx_phone, cfg_phone).unwrap();

    let mut cfg_mac = HubConfig::new(Edge::Left, mac.dir.path().to_owned());
    cfg_mac.personal_space = Some(mac.space.clone());
    cfg_mac.poll_local_clipboard = false;
    cfg_mac.auto_materialize_clipboard_max_bytes = 1024;
    let (mock_mac, bundle_mac) = MockPlatform::create();
    let (svc_mac, rx_mac) = crate::split_platform_bundle(bundle_mac).unwrap();
    let hub_mac = DeskHubRuntime::spawn(mac.info.clone(), svc_mac, rx_mac, cfg_mac).unwrap();

    let (pm, mp) = phone.connect(&mac, PersonalLink::Pair).await.unwrap();
    add(&hub_phone, pm);
    add(&hub_mac, mp);
    tokio::time::sleep(Duration::from_millis(120)).await;

    mock_phone.set_local_clipboard("text/plain", b"first-copy".to_vec());
    let seq1 = clip_phone.read_local_meta().unwrap().unwrap().sequence;
    // Before the queued publish runs, another write (e.g. remote sync) replaces the clipboard.
    mock_phone.set_local_clipboard("text/plain", b"remote-write".to_vec());
    hub_phone
        .send(HubCommand::PublishLocalClipboardIfSequence { sequence: seq1 })
        .unwrap();
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert!(
        mock_mac.remote_lazy_offers().is_empty(),
        "stale PublishLocalClipboardIfSequence must be discarded when sequence changed"
    );

    // Part 2 (M6): Replacing a peer connection resets clipboard freshness so an earlier
    // epoch-ms one-shot generation never blocks subsequent low-counter live offers.
    let raw_sender = Peer::new("ios-oneshot-replace", Platform::Ios);
    let (mac_s1, raw_s1) = mac.connect(&raw_sender, PersonalLink::Pair).await.unwrap();
    add(&hub_mac, mac_s1);
    tokio::time::sleep(Duration::from_millis(80)).await;

    // One-shot sends an epoch-ms generation (e.g. 1_800_000_000_000).
    raw_s1
        .send_control(&ControlMessage::ClipboardInline(Box::new(InlineClipboard {
            id: PayloadId(1_800_000_000_000),
            source: raw_sender.info.id.clone(),
            generation: 1_800_000_000_000,
            text: "123456".to_owned(),
            sensitive: true,
            label: None,
        })))
        .await
        .unwrap();
    eventually(|| mock_mac.get_clipboard_bytes("text/plain").as_deref() == Some(b"123456")).await;

    // Replacement connection connects BEFORE disconnect of raw_s1 is processed, and sends gen=1.
    let (mac_s2, raw_s2) = mac.connect(&raw_sender, PersonalLink::Resume).await.unwrap();
    add(&hub_mac, mac_s2);
    tokio::time::sleep(Duration::from_millis(80)).await;
    raw_s2
        .send_control(&ControlMessage::ClipboardOffer(PayloadOffer {
            id: PayloadId(1),
            source: raw_sender.info.id.clone(),
            generation: 1,
            kind: PayloadKind::Clipboard {
                mime_types: vec!["text/plain".to_owned()],
            },
            total_bytes: 5,
            lazy: true,
        }))
        .await
        .unwrap();
    timeout(Duration::from_secs(2), async {
        loop {
            if let Some(ControlMessage::ClipboardFetchRequest { offer_id, .. }) =
                raw_s2.recv_control().await.unwrap()
                && offer_id == PayloadId(1)
            {
                break;
            }
        }
    })
    .await
    .expect("replacement connection must reset clipboard freshness and accept generation 1");

    // Part 3 (M2): A legacy peer that answers HeartbeatAck but never fetches the offer MUST NOT
    // confirm OTP delivery in `ack_reply`.
    let legacy = Peer::new("legacy-no-fetch", Platform::MacOs);
    let (p_leg, leg_p) = phone.connect(&legacy, PersonalLink::Pair).await.unwrap();
    add(&hub_phone, p_leg);
    tokio::time::sleep(Duration::from_millis(80)).await;
    let fp_leg = legacy.space.owner.clone();

    let (tx_ack, rx_ack) = tokio::sync::oneshot::channel();
    hub_phone
        .send(HubCommand::PublishInlineClipboard {
            text: "888999".to_owned(),
            sensitive: true,
            label: None,
            targets: None,
            expires_at: Some(std::time::Instant::now() + Duration::from_millis(400)),
            ack_reply: Some(tx_ack),
        })
        .unwrap();
    // Legacy peer answers any heartbeats but intentionally never sends ClipboardFetchRequest.
    let hb_responder = tokio::spawn(async move {
        let deadline = tokio::time::Instant::now() + Duration::from_millis(500);
        while tokio::time::Instant::now() < deadline {
            if let Ok(Ok(Some(ControlMessage::Heartbeat { sent_at_ms }))) =
                timeout(Duration::from_millis(50), leg_p.recv_control()).await
            {
                let _ = leg_p
                    .send_control(&ControlMessage::HeartbeatAck { sent_at_ms })
                    .await;
            }
        }
    });
    let confirmed = timeout(Duration::from_secs(2), rx_ack)
        .await
        .unwrap()
        .unwrap();
    let _ = hb_responder.await;
    assert!(
        !confirmed.iter().any(|fp| fp.eq_ignore_ascii_case(&fp_leg)),
        "legacy peer that never fetched ClipboardOffer must not confirm via HeartbeatAck"
    );

    let _ = hub_phone.shutdown().await;
    let _ = hub_mac.shutdown().await;
}

mod screens;
mod updates;
