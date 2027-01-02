use super::*;
use crate::HubNotification;
use std::time::Duration;
use tokio::time::timeout;
use unbezel_proto::{DeviceCapabilities, DeviceInfo, DeviceRole, DisplaySpec};
use unbezel_transport::{PeerSession, PersonalLink, QuicConfig, QuicNode, TrustStore};

/// Upper limit for something that must happen. Generous, because a loaded CI runner can stall a
/// test for seconds. Passing tests never wait this long.
const PATIENCE: Duration = Duration::from_secs(30);

struct Peer {
    space: PersonalSpace,
    info: DeviceInfo,
    node: QuicNode,
    dir: tempfile::TempDir,
}

impl Peer {
    fn new(name: &str, platform: Platform) -> Self {
        Self::with_config(name, platform, QuicConfig::app_listener())
    }

    fn new_legacy_v3(name: &str, platform: Platform) -> Self {
        Self::with_config(
            name,
            platform,
            QuicConfig {
                prefer_protocol_v4: false,
                ..QuicConfig::app_listener()
            },
        )
    }

    fn with_config(name: &str, platform: Platform, config: QuicConfig) -> Self {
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
            config,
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
        timeout(PATIENCE, async {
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
    timeout(PATIENCE, async {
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
    timeout(PATIENCE, async {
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

    let (received_offer_id, was_materialized) = timeout(PATIENCE, async {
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
    assert!(
        !was_materialized,
        "auto-sync disabled must not auto-write inline OTP"
    );
    assert_ne!(
        mock_b.get_clipboard_bytes("text/plain").as_deref(),
        Some(b"741852".as_slice())
    );

    // Inline clipboard payloads must be accounted symmetrically in sender TX and receiver RX.
    let tx_snap = hub_a.client().traffic_summary().await.unwrap();
    let rx_snap = hub_b.client().traffic_summary().await.unwrap();
    assert!(
        tx_snap.bulk_bytes_tx >= b"741852".len() as u64,
        "sender must account inline clipboard bytes in bulk_bytes_tx: {tx_snap:?}"
    );
    assert_eq!(
        tx_snap.bulk_bytes_tx, rx_snap.bulk_bytes_rx,
        "inline clipboard TX on sender must match RX on receiver"
    );

    // Manual retrieval materializes the retained inline OTP even after sender shuts down.
    let _ = hub_a.shutdown().await;
    tokio::time::sleep(Duration::from_millis(80)).await;
    hub_b
        .send(HubCommand::RequestRemoteClipboardPaste {
            mime_type: "text/plain".to_owned(),
        })
        .unwrap();
    let materialized_id = timeout(PATIENCE, async {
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
    let sender = Peer::new_legacy_v3("win-tx", Platform::Windows);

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
    timeout(PATIENCE, async {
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
    timeout(PATIENCE, async {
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
    let legacy_offer = timeout(PATIENCE, async {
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
    let bulk = timeout(PATIENCE, tx_sess.accept_typed_bulk(sender.dir.path()))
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
    let seq = clip_src.read_local_meta().unwrap().unwrap().sequence;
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
    timeout(PATIENCE, async {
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
    let gen1 = timeout(PATIENCE, async {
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
    let gen2 = timeout(PATIENCE, async {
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
    let confirmed_after_drop = timeout(PATIENCE, rx_drop).await.unwrap().unwrap();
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
    let hub_phone =
        DeskHubRuntime::spawn(phone.info.clone(), svc_phone, rx_phone, cfg_phone).unwrap();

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
        .send_control(&ControlMessage::ClipboardInline(Box::new(
            InlineClipboard {
                id: PayloadId(1_800_000_000_000),
                source: raw_sender.info.id.clone(),
                generation: 1_800_000_000_000,
                text: "123456".to_owned(),
                sensitive: true,
                label: None,
            },
        )))
        .await
        .unwrap();
    eventually(|| mock_mac.get_clipboard_bytes("text/plain").as_deref() == Some(b"123456")).await;

    // Replacement connection connects BEFORE disconnect of raw_s1 is processed, and sends gen=1.
    let (mac_s2, raw_s2) = mac
        .connect(&raw_sender, PersonalLink::Resume)
        .await
        .unwrap();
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
    timeout(PATIENCE, async {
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
    let confirmed = timeout(PATIENCE, rx_ack).await.unwrap().unwrap();
    let _ = hb_responder.await;
    assert!(
        !confirmed.iter().any(|fp| fp.eq_ignore_ascii_case(&fp_leg)),
        "legacy peer that never fetched ClipboardOffer must not confirm via HeartbeatAck"
    );

    let _ = hub_phone.shutdown().await;
    let _ = hub_mac.shutdown().await;
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn clipboard_echo_and_duplicate_auto_offers_are_suppressed_while_manual_pull_works() {
    let mac = Peer::new("mac-dedup", Platform::MacOs);
    let phone = Peer::new("android-dedup", Platform::Android);

    let mut cfg_mac = HubConfig::new(Edge::Right, mac.dir.path().to_owned());
    cfg_mac.personal_space = Some(mac.space.clone());
    cfg_mac.auto_materialize_clipboard_max_bytes = 4096;
    let (mock_mac, bundle_mac) = MockPlatform::create();
    let (svc_mac, rx_mac) = crate::split_platform_bundle(bundle_mac).unwrap();
    let mut hub_mac = DeskHubRuntime::spawn(mac.info.clone(), svc_mac, rx_mac, cfg_mac).unwrap();

    let mut cfg_phone = HubConfig::new(Edge::Left, phone.dir.path().to_owned());
    cfg_phone.personal_space = Some(phone.space.clone());
    cfg_phone.poll_local_clipboard = false;
    cfg_phone.auto_materialize_clipboard_max_bytes = 4096;
    let (mock_phone, bundle_phone) = MockPlatform::create();
    let (svc_phone, rx_phone) = crate::split_platform_bundle(bundle_phone).unwrap();
    let mut hub_phone =
        DeskHubRuntime::spawn(phone.info.clone(), svc_phone, rx_phone, cfg_phone).unwrap();

    let (mp, pm) = mac.connect(&phone, PersonalLink::Pair).await.unwrap();
    add(&hub_mac, mp);
    add(&hub_phone, pm);
    tokio::time::sleep(Duration::from_millis(450)).await;
    while hub_mac.notifications.try_recv().is_ok() {}
    while hub_phone.notifications.try_recv().is_ok() {}

    // 1. Desktop copies text -> Android auto-materializes once.
    mock_mac.set_local_clipboard("text/plain", b"hello-no-loop".to_vec());
    eventually(|| {
        mock_phone.get_clipboard_bytes("text/plain").as_deref() == Some(b"hello-no-loop")
    })
    .await;
    timeout(PATIENCE, async {
        loop {
            if let Some(HubNotification::ClipboardMaterialized { .. }) =
                hub_phone.notifications.recv().await
            {
                break;
            }
        }
    })
    .await
    .expect("mobile receives first ClipboardMaterialized");
    assert_eq!(mock_phone.clipboard_write_count(), 1);
    assert_eq!(mock_mac.clipboard_write_count(), 0);

    // 2. Pure 5s dedup branch (no intervening local publish on Android, so Android's served digest
    //    is empty): Desktop re-broadcasting identical text must NOT rewrite Android's OS clipboard,
    //    yet must still emit ClipboardMaterialized so UI state leaves the syncing spinner.
    while hub_phone.notifications.try_recv().is_ok() {}
    mock_mac.set_local_clipboard("text/plain", b"hello-no-loop".to_vec());
    eventually(|| mock_phone.remote_lazy_offers().len() == 2).await;
    timeout(PATIENCE, async {
        loop {
            if let Some(HubNotification::ClipboardMaterialized { .. }) =
                hub_phone.notifications.recv().await
            {
                break;
            }
        }
    })
    .await
    .expect("mobile receives ClipboardMaterialized completion for deduplicated offer");
    assert_eq!(
        mock_phone.clipboard_write_count(),
        1,
        "mobile must skip duplicate OS clipboard write for identical auto-synced text"
    );

    // 3. Explicit manual pull MUST still write to the mobile clipboard even for identical text.
    hub_phone
        .send(HubCommand::RequestRemoteClipboardPaste {
            mime_type: "text/plain".to_owned(),
        })
        .unwrap();
    eventually(|| mock_phone.clipboard_write_count() == 2).await;

    // 4. Simulate an older/OEM-broken Android echoing the exact same text back to Desktop.
    //    Desktop already served this exact content for its current sequence, so it must NOT
    //    overwrite its OS clipboard or emit a spurious ClipboardMaterialized toast.
    //    We wait for Android to serve the bulk bytes (`clipboard_read_count >= 1`) and then send
    //    a distinct sentinel text from Android so we deterministically verify Desktop wrote ONLY
    //    the sentinel (count == 1, not 2).
    let phone_reads_before = mock_phone.clipboard_read_count();
    hub_phone
        .send(HubCommand::PublishLocalClipboardNow)
        .unwrap();
    eventually(|| {
        !mock_mac.remote_lazy_offers().is_empty()
            && mock_phone.clipboard_read_count() > phone_reads_before
    })
    .await;
    tokio::time::sleep(Duration::from_millis(120)).await;
    assert_eq!(
        mock_mac.clipboard_write_count(),
        0,
        "desktop must not overwrite local OS clipboard on an echo of its own served content"
    );
    let mut mac_materialized = false;
    while let Ok(note) = hub_mac.notifications.try_recv() {
        if matches!(note, HubNotification::ClipboardMaterialized { .. }) {
            mac_materialized = true;
        }
    }
    assert!(
        !mac_materialized,
        "desktop must not emit ClipboardMaterialized toast on an ignored echo"
    );

    // Sentinel: genuinely different text from Android materializes on Desktop (write count becomes 1).
    mock_phone.set_local_clipboard("text/plain", b"sentinel-from-phone".to_vec());
    hub_phone
        .send(HubCommand::PublishLocalClipboardNow)
        .unwrap();
    eventually(|| {
        mock_mac.get_clipboard_bytes("text/plain").as_deref() == Some(b"sentinel-from-phone")
    })
    .await;
    assert_eq!(
        mock_mac.clipboard_write_count(),
        1,
        "desktop must only have written the sentinel, never the suppressed echo"
    );

    // 5. Genuinely different desktop text immediately materializes on mobile.
    mock_mac.set_local_clipboard("text/plain", b"fresh-text".to_vec());
    eventually(|| mock_phone.get_clipboard_bytes("text/plain").as_deref() == Some(b"fresh-text"))
        .await;
    assert_eq!(mock_phone.clipboard_write_count(), 3);

    let _ = hub_phone.shutdown().await;
    let _ = hub_mac.shutdown().await;
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn inflight_clipboard_poll_invalidated_by_remote_write_never_republishes_remote_text() {
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    use unbezel_core::{LockRank, OrderedMutex};
    use unbezel_platform::{ClipboardBackend, LocalClipboardMeta, PlatformError};
    use unbezel_proto::PayloadOffer;

    /// Mimics `MacClipboardBackend`/`WinClipboardBackend` echo suppression where
    /// `read_local_meta()` returns `Ok(None)` immediately after `write_local_bytes()`,
    /// while letting the test pause one in-flight `cb_tick` poll across a remote write.
    #[derive(Debug)]
    struct BlockingDesktopClipboard {
        state: OrderedMutex<(u64, Option<u64>, Vec<u8>)>, // (seq, suppressed_seq, bytes)
        arm_block: AtomicBool,
        poll_entered: AtomicBool,
        release_rx: OrderedMutex<std::sync::mpsc::Receiver<()>>,
        writes: AtomicU64,
    }

    impl BlockingDesktopClipboard {
        fn new() -> (Self, std::sync::mpsc::SyncSender<()>) {
            let (tx, rx) = std::sync::mpsc::sync_channel(1);
            (
                Self {
                    state: OrderedMutex::new(
                        (0, None, Vec::new()),
                        LockRank::LEAF,
                        "BlockingDesktopClipboard::state",
                    ),
                    arm_block: AtomicBool::new(false),
                    poll_entered: AtomicBool::new(false),
                    release_rx: OrderedMutex::new(
                        rx,
                        LockRank::LEAF,
                        "BlockingDesktopClipboard::release_rx",
                    ),
                    writes: AtomicU64::new(0),
                },
                tx,
            )
        }

        fn set_local(&self, bytes: &[u8]) {
            let mut g = self.state.lock().unwrap();
            g.0 += 1;
            g.1 = None;
            g.2 = bytes.to_vec();
        }
    }

    impl ClipboardBackend for BlockingDesktopClipboard {
        fn read_local_meta(
            &self,
        ) -> std::result::Result<Option<LocalClipboardMeta>, PlatformError> {
            let meta = {
                let g = self.state.lock().unwrap();
                if g.2.is_empty() || g.1 == Some(g.0) {
                    return Ok(None);
                }
                LocalClipboardMeta {
                    sequence: g.0,
                    mime_types: vec!["text/plain".to_owned()],
                    total_bytes: g.2.len() as u64,
                }
            };
            if self
                .arm_block
                .compare_exchange(true, false, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
            {
                self.poll_entered.store(true, Ordering::Release);
                let _ = self.release_rx.lock().unwrap().recv();
            }
            Ok(Some(meta))
        }

        fn read_local_bytes(&self, mime_type: &str) -> std::result::Result<Vec<u8>, PlatformError> {
            assert_eq!(mime_type, "text/plain");
            Ok(self.state.lock().unwrap().2.clone())
        }

        fn advertise_remote_lazy(
            &self,
            _offer: &PayloadOffer,
        ) -> std::result::Result<(), PlatformError> {
            Ok(())
        }

        fn write_local_bytes(
            &self,
            mime_type: &str,
            bytes: &[u8],
        ) -> std::result::Result<(), PlatformError> {
            assert_eq!(mime_type, "text/plain");
            let mut g = self.state.lock().unwrap();
            g.0 += 1;
            g.1 = Some(g.0);
            g.2 = bytes.to_vec();
            self.writes.fetch_add(1, Ordering::Release);
            Ok(())
        }
    }

    let mac = Peer::new("mac-race", Platform::MacOs);
    let phone = Peer::new("android-race", Platform::Android);

    let (custom_mac_cb, release_tx) = BlockingDesktopClipboard::new();
    let custom_mac_cb = Arc::new(custom_mac_cb);
    let mut cfg_mac = HubConfig::new(Edge::Right, mac.dir.path().to_owned());
    cfg_mac.personal_space = Some(mac.space.clone());
    cfg_mac.auto_materialize_clipboard_max_bytes = 4096;
    let (_mock_mac, bundle_mac) = MockPlatform::create();
    let (mut svc_mac, rx_mac) = crate::split_platform_bundle(bundle_mac).unwrap();
    svc_mac.clipboard = Arc::clone(&custom_mac_cb) as Arc<dyn ClipboardBackend>;
    let hub_mac = DeskHubRuntime::spawn(mac.info.clone(), svc_mac, rx_mac, cfg_mac).unwrap();

    let mut cfg_phone = HubConfig::new(Edge::Left, phone.dir.path().to_owned());
    cfg_phone.personal_space = Some(phone.space.clone());
    cfg_phone.poll_local_clipboard = false;
    cfg_phone.auto_materialize_clipboard_max_bytes = 4096;
    let (mock_phone, bundle_phone) = MockPlatform::create();
    let (svc_phone, rx_phone) = crate::split_platform_bundle(bundle_phone).unwrap();
    let hub_phone =
        DeskHubRuntime::spawn(phone.info.clone(), svc_phone, rx_phone, cfg_phone).unwrap();

    let (mp, pm) = mac.connect(&phone, PersonalLink::Pair).await.unwrap();
    add(&hub_mac, mp);
    add(&hub_phone, pm);
    tokio::time::sleep(Duration::from_millis(450)).await;

    // Arm a blocking desktop poll right as a local change appears, then deliver a remote write
    // from Android before that stale poll completes.
    custom_mac_cb.arm_block.store(true, Ordering::Release);
    custom_mac_cb.set_local(b"stale-local");
    eventually(|| custom_mac_cb.poll_entered.load(Ordering::Acquire)).await;

    mock_phone.set_local_clipboard("text/plain", b"from-android".to_vec());
    hub_phone
        .send(HubCommand::PublishLocalClipboardNow)
        .unwrap();
    eventually(|| custom_mac_cb.writes.load(Ordering::Acquire) == 1).await;
    assert_eq!(
        custom_mac_cb.read_local_bytes("text/plain").unwrap(),
        b"from-android"
    );

    // Release the stale poll; because a remote write happened while it was in flight,
    // Desktop must discard the stale sample and NEVER echo `from-android` back to Android.
    let _ = release_tx.send(());
    tokio::time::sleep(Duration::from_millis(450)).await;
    assert!(
        mock_phone.remote_lazy_offers().is_empty(),
        "stale in-flight desktop clipboard poll must not echo back a remote write"
    );

    let _ = hub_phone.shutdown().await;
    let _ = hub_mac.shutdown().await;
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn stale_windows_clipboard_changed_event_after_remote_write_never_publishes_or_echoes() {
    use std::sync::atomic::{AtomicU64, Ordering};
    use unbezel_core::{LockRank, OrderedMutex};
    use unbezel_platform::{ClipboardBackend, LocalClipboardMeta, PlatformError, PlatformEvent};
    use unbezel_proto::PayloadOffer;

    /// Echo-suppressing Windows-like clipboard where `write_local_bytes` makes `read_local_meta`
    /// return `Ok(None)`, leaving the hub's `last_clipboard_seq` unchanged.
    #[derive(Debug)]
    struct EchoSuppressedWinClipboard {
        state: OrderedMutex<(u64, Option<u64>, Vec<u8>)>,
        writes: AtomicU64,
    }

    impl EchoSuppressedWinClipboard {
        fn new() -> Self {
            Self {
                state: OrderedMutex::new(
                    (0, None, Vec::new()),
                    LockRank::LEAF,
                    "EchoSuppressedWinClipboard::state",
                ),
                writes: AtomicU64::new(0),
            }
        }

        fn set_local(&self, bytes: &[u8]) -> u64 {
            let mut g = self.state.lock().unwrap();
            g.0 += 1;
            g.1 = None;
            g.2 = bytes.to_vec();
            g.0
        }
    }

    impl ClipboardBackend for EchoSuppressedWinClipboard {
        fn read_local_meta(
            &self,
        ) -> std::result::Result<Option<LocalClipboardMeta>, PlatformError> {
            let g = self.state.lock().unwrap();
            if g.2.is_empty() || g.1 == Some(g.0) {
                return Ok(None);
            }
            Ok(Some(LocalClipboardMeta {
                sequence: g.0,
                mime_types: vec!["text/plain".to_owned()],
                total_bytes: g.2.len() as u64,
            }))
        }

        fn read_local_bytes(&self, mime_type: &str) -> std::result::Result<Vec<u8>, PlatformError> {
            assert_eq!(mime_type, "text/plain");
            Ok(self.state.lock().unwrap().2.clone())
        }

        fn advertise_remote_lazy(
            &self,
            _offer: &PayloadOffer,
        ) -> std::result::Result<(), PlatformError> {
            Ok(())
        }

        fn write_local_bytes(
            &self,
            mime_type: &str,
            bytes: &[u8],
        ) -> std::result::Result<(), PlatformError> {
            assert_eq!(mime_type, "text/plain");
            let mut g = self.state.lock().unwrap();
            g.0 += 1;
            g.1 = Some(g.0);
            g.2 = bytes.to_vec();
            self.writes.fetch_add(1, Ordering::Release);
            Ok(())
        }
    }

    let win = Peer::new("win-stale-ev", Platform::Windows);
    let phone = Peer::new("android-stale-ev", Platform::Android);

    let win_cb = Arc::new(EchoSuppressedWinClipboard::new());
    let mut cfg_win = HubConfig::new(Edge::Right, win.dir.path().to_owned());
    cfg_win.personal_space = Some(win.space.clone());
    cfg_win.poll_local_clipboard = false;
    cfg_win.auto_materialize_clipboard_max_bytes = 4096;
    let (mock_win, bundle_win) = MockPlatform::create();
    let (mut svc_win, rx_win) = crate::split_platform_bundle(bundle_win).unwrap();
    svc_win.clipboard = Arc::clone(&win_cb) as Arc<dyn ClipboardBackend>;
    let hub_win = DeskHubRuntime::spawn(win.info.clone(), svc_win, rx_win, cfg_win).unwrap();

    let mut cfg_phone = HubConfig::new(Edge::Left, phone.dir.path().to_owned());
    cfg_phone.personal_space = Some(phone.space.clone());
    cfg_phone.poll_local_clipboard = false;
    cfg_phone.auto_materialize_clipboard_max_bytes = 4096;
    let (mock_phone, bundle_phone) = MockPlatform::create();
    let (svc_phone, rx_phone) = crate::split_platform_bundle(bundle_phone).unwrap();
    let hub_phone =
        DeskHubRuntime::spawn(phone.info.clone(), svc_phone, rx_phone, cfg_phone).unwrap();

    let (wp, pw) = win.connect(&phone, PersonalLink::Pair).await.unwrap();
    add(&hub_win, wp);
    add(&hub_phone, pw);
    tokio::time::sleep(Duration::from_millis(300)).await;

    // Local copy A happens on Windows (captured by win.rs worker as stale_seq), then remote write B
    // arrives from Android and overwrites Windows clipboard BEFORE the queued event is consumed.
    let stale_seq = win_cb.set_local(b"local-A");
    mock_phone.set_local_clipboard("text/plain", b"remote-B".to_vec());
    hub_phone
        .send(HubCommand::PublishLocalClipboardNow)
        .unwrap();
    eventually(|| win_cb.writes.load(Ordering::Acquire) == 1).await;
    assert_eq!(win_cb.read_local_bytes("text/plain").unwrap(), b"remote-B");

    // Deliver the stale queued PlatformEvent::ClipboardChanged for local-A via MockPlatform::emit_event.
    mock_win.emit_event(PlatformEvent::ClipboardChanged {
        sequence: stale_seq,
        mime_types: vec!["text/plain".to_owned()],
        total_bytes: 7,
    });
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(
        mock_phone.remote_lazy_offers().is_empty(),
        "stale queued Windows ClipboardChanged event after remote write must not publish or echo"
    );

    // A genuine subsequent local copy C on Windows with a matching PlatformEvent still publishes.
    let fresh_seq = win_cb.set_local(b"local-C");
    mock_win.emit_event(PlatformEvent::ClipboardChanged {
        sequence: fresh_seq,
        mime_types: vec!["text/plain".to_owned()],
        total_bytes: 7,
    });
    eventually(|| mock_phone.get_clipboard_bytes("text/plain").as_deref() == Some(b"local-C"))
        .await;

    let _ = hub_phone.shutdown().await;
    let _ = hub_win.shutdown().await;
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn inflight_clipboard_fetch_aborted_on_remote_write_never_restores_stale_served_digest() {
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    use unbezel_core::{LockRank, OrderedMutex};
    use unbezel_platform::{ClipboardBackend, LocalClipboardMeta, PlatformError};
    use unbezel_proto::PayloadOffer;

    /// Echo-suppressing desktop clipboard that pauses `read_local_bytes` across an intervening
    /// remote clipboard write so we can verify an in-flight fetch worker neither serves replacement
    /// bytes nor resurrects a stale served digest.
    #[derive(Debug)]
    struct BlockingFetchClipboard {
        state: OrderedMutex<(u64, Option<u64>, Vec<u8>)>,
        arm_read_block: AtomicBool,
        read_entered: AtomicBool,
        release_rx: OrderedMutex<std::sync::mpsc::Receiver<()>>,
        writes: AtomicU64,
    }

    impl BlockingFetchClipboard {
        fn new() -> (Self, std::sync::mpsc::SyncSender<()>) {
            let (tx, rx) = std::sync::mpsc::sync_channel(1);
            (
                Self {
                    state: OrderedMutex::new(
                        (0, None, Vec::new()),
                        LockRank::LEAF,
                        "BlockingFetchClipboard::state",
                    ),
                    arm_read_block: AtomicBool::new(false),
                    read_entered: AtomicBool::new(false),
                    release_rx: OrderedMutex::new(
                        rx,
                        LockRank::LEAF,
                        "BlockingFetchClipboard::release_rx",
                    ),
                    writes: AtomicU64::new(0),
                },
                tx,
            )
        }

        fn set_local(&self, bytes: &[u8]) {
            let mut g = self.state.lock().unwrap();
            g.0 += 1;
            g.1 = None;
            g.2 = bytes.to_vec();
        }
    }

    impl ClipboardBackend for BlockingFetchClipboard {
        fn read_local_meta(
            &self,
        ) -> std::result::Result<Option<LocalClipboardMeta>, PlatformError> {
            let g = self.state.lock().unwrap();
            if g.2.is_empty() || g.1 == Some(g.0) {
                return Ok(None);
            }
            Ok(Some(LocalClipboardMeta {
                sequence: g.0,
                mime_types: vec!["text/plain".to_owned()],
                total_bytes: g.2.len() as u64,
            }))
        }

        fn read_local_bytes(&self, mime_type: &str) -> std::result::Result<Vec<u8>, PlatformError> {
            assert_eq!(mime_type, "text/plain");
            let snapshot = self.state.lock().unwrap().2.clone();
            if self
                .arm_read_block
                .compare_exchange(true, false, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
            {
                self.read_entered.store(true, Ordering::Release);
                let _ = self.release_rx.lock().unwrap().recv();
            }
            Ok(snapshot)
        }

        fn advertise_remote_lazy(
            &self,
            _offer: &PayloadOffer,
        ) -> std::result::Result<(), PlatformError> {
            Ok(())
        }

        fn write_local_bytes(
            &self,
            mime_type: &str,
            bytes: &[u8],
        ) -> std::result::Result<(), PlatformError> {
            assert_eq!(mime_type, "text/plain");
            let mut g = self.state.lock().unwrap();
            g.0 += 1;
            g.1 = Some(g.0);
            g.2 = bytes.to_vec();
            self.writes.fetch_add(1, Ordering::Release);
            Ok(())
        }
    }

    let mac = Peer::new("mac-fetch-race", Platform::MacOs);
    let phone = Peer::new("android-fetch-race", Platform::Android);

    let (mac_cb, release_tx) = BlockingFetchClipboard::new();
    let mac_cb = Arc::new(mac_cb);
    let mut cfg_mac = HubConfig::new(Edge::Right, mac.dir.path().to_owned());
    cfg_mac.personal_space = Some(mac.space.clone());
    cfg_mac.auto_materialize_clipboard_max_bytes = 4096;
    let (_mock_mac, bundle_mac) = MockPlatform::create();
    let (mut svc_mac, rx_mac) = crate::split_platform_bundle(bundle_mac).unwrap();
    svc_mac.clipboard = Arc::clone(&mac_cb) as Arc<dyn ClipboardBackend>;
    let hub_mac = DeskHubRuntime::spawn(mac.info.clone(), svc_mac, rx_mac, cfg_mac).unwrap();

    let mut cfg_phone = HubConfig::new(Edge::Left, phone.dir.path().to_owned());
    cfg_phone.personal_space = Some(phone.space.clone());
    cfg_phone.poll_local_clipboard = false;
    cfg_phone.auto_materialize_clipboard_max_bytes = 4096;
    let (mock_phone, bundle_phone) = MockPlatform::create();
    let (svc_phone, rx_phone) = crate::split_platform_bundle(bundle_phone).unwrap();
    let hub_phone =
        DeskHubRuntime::spawn(phone.info.clone(), svc_phone, rx_phone, cfg_phone).unwrap();

    let (mp, pm) = mac.connect(&phone, PersonalLink::Pair).await.unwrap();
    add(&hub_mac, mp);
    add(&hub_phone, pm);
    tokio::time::sleep(Duration::from_millis(450)).await;

    // 1. Desktop copies local-A; Android auto-fetches it and pauses inside Desktop's read_local_bytes.
    mac_cb.arm_read_block.store(true, Ordering::Release);
    mac_cb.set_local(b"text-A");
    eventually(|| mac_cb.read_entered.load(Ordering::Acquire)).await;

    // 2. Before Desktop's fetch worker finishes, Android sends remote text-B -> Desktop writes text-B.
    mock_phone.set_local_clipboard("text/plain", b"text-B".to_vec());
    hub_phone
        .send(HubCommand::PublishLocalClipboardNow)
        .unwrap();
    eventually(|| mac_cb.writes.load(Ordering::Acquire) == 1).await;
    assert_eq!(mac_cb.read_local_bytes("text/plain").unwrap(), b"text-B");

    // 3. Release Desktop's paused fetch worker for text-A: it must abort without sending bytes to
    //    Android and without resurrecting text-A in Desktop's served-digest cache.
    let _ = release_tx.send(());
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(
        mock_phone.clipboard_write_count(),
        0,
        "aborted fetch worker must not deliver stale bytes after intervening remote write"
    );

    // 4. Now Android legitimately copies text-A and publishes it: Desktop MUST accept and write
    //    text-A (write count == 2), proving text-A's aborted fetch did NOT restore a stale digest.
    mock_phone.set_local_clipboard("text/plain", b"text-A".to_vec());
    hub_phone
        .send(HubCommand::PublishLocalClipboardNow)
        .unwrap();
    eventually(|| mac_cb.writes.load(Ordering::Acquire) == 2).await;
    assert_eq!(mac_cb.read_local_bytes("text/plain").unwrap(), b"text-A");

    let _ = hub_phone.shutdown().await;
    let _ = hub_mac.shutdown().await;
}

mod screens;
mod updates;

const TEST_PIN_A: &str = "1111111111111111111111111111111111111111111111111111111111111111";
const TEST_PIN_B: &str = "2222222222222222222222222222222222222222222222222222222222222222";

fn sample_relay_input(addr: &str, pin: &str, name: &str, token: &str) -> WorkspaceRelayInput {
    WorkspaceRelayInput {
        enabled: true,
        mode: "custom".to_owned(),
        control_addr: addr.to_owned(),
        tls_sha256_pin: pin.to_owned(),
        node_name: name.to_owned(),
        enable_p2p: true,
        bearer_token: Some(token.to_owned()),
        clear_token: false,
    }
}

async fn wait_workspace_relay(peer: &Peer, expected_counter: u64, expected_token: Option<&str>) {
    let mut updates = peer.space.state.subscribe();
    timeout(PATIENCE, async {
        loop {
            let view_ok = peer.space.workspace_relay().is_some_and(|v| {
                v.counter == expected_counter && v.has_token == expected_token.is_some()
            });
            let secret_ok = peer.space.workspace_relay_secret().as_deref() == expected_token;
            if view_ok && secret_ok {
                return;
            }
            updates.changed().await.unwrap();
        }
    })
    .await
    .unwrap_or_else(|_| {
        panic!(
            "{} did not converge on workspace_relay(counter={expected_counter}): view={:?}",
            peer.info.id,
            peer.space.workspace_relay()
        )
    });
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn multi_hop_offline_gossip_a_to_c_to_b_forwards_signed_record_and_verified_0600_secret() {
    use PersonalLink::{Pair, Resume};

    let a = Peer::new("node-a", Platform::MacOs);
    let c = Peer::new("node-c", Platform::Windows);
    let b = Peer::new("node-b", Platform::Android);

    // Debug formatting of WorkspaceRelayInput must never leak raw bearer tokens.
    let raw_token = "multihop-secret-token-a-c-b-90210";
    let input = sample_relay_input(
        "relay-hop.example.com:44781",
        TEST_PIN_A,
        "Hop Relay",
        raw_token,
    );
    assert!(
        !format!("{input:?}").contains(raw_token),
        "WorkspaceRelayInput Debug must redact bearer_token"
    );

    // Unjoined space rejects relay configuration before first Pair.
    assert!(a.space.set_workspace_relay(input.clone()).is_err());
    assert!(
        a.space
            .seed_workspace_relay_if_absent(input.clone())
            .is_err()
    );

    // Pair A <-> C and C <-> B, then disconnect both links so B is completely offline while A edits.
    let (ac1, ca1) = a.connect(&c, Pair).await.unwrap();
    let (cb1, bc1) = c.connect(&b, Pair).await.unwrap();
    a.wait(2).await;
    b.wait(2).await;
    ac1.close("disconnect A-C");
    ca1.close("disconnect C-A");
    cb1.close("disconnect C-B");
    bc1.close("disconnect B-C");

    // Reconnect ONLY A <-> C while B stays offline; seed once, then update on A.
    let (ac2, ca2) = a.connect(&c, Resume).await.unwrap();
    assert!(
        a.space
            .seed_workspace_relay_if_absent(sample_relay_input(
                "seed.example.com:44781",
                TEST_PIN_A,
                "Seed",
                "seed-tok-1"
            ))
            .unwrap()
    );
    assert!(
        !a.space
            .seed_workspace_relay_if_absent(input.clone())
            .unwrap(),
        "seed_workspace_relay_if_absent must not overwrite existing WorkspaceRelayRecord"
    );
    wait_workspace_relay(&c, 1, Some("seed-tok-1")).await;

    // Now A updates workspace relay to counter = 2; wait for C to ingest AND ack published revision.
    let prev_relay_rev = a.space.relay_revision();
    a.space.set_workspace_relay(input).unwrap();
    assert!(a.space.relay_revision() > prev_relay_rev);
    wait_workspace_relay(&c, 2, Some(raw_token)).await;
    eventually(|| {
        a.space.peer_published_revision(&c.space.owner) == Some(a.space.workspace_revision())
    })
    .await;

    // Disconnect A completely! C reloads from disk and connects to B (`A -> C -> B` offline relay).
    ac2.close("A goes offline");
    ca2.close("A offline from C");
    let c_reloaded_space = c.reload();
    assert_eq!(
        c_reloaded_space.workspace_relay_secret().as_deref(),
        Some(raw_token)
    );

    let (cb2, bc2) = c.connect(&b, Resume).await.unwrap();
    wait_workspace_relay(&b, 2, Some(raw_token)).await;

    let view_b = b
        .space
        .workspace_relay()
        .expect("B received workspace relay");
    assert_eq!(view_b.writer, a.space.owner);
    assert_eq!(view_b.counter, 2);
    assert_eq!(view_b.control_addr, "relay-hop.example.com:44781");
    assert_eq!(view_b.tls_sha256_pin, TEST_PIN_A);
    assert_eq!(view_b.node_name, "Hop Relay");
    assert!(view_b.has_token);
    assert_eq!(view_b.token_blake3, Some(relay_token_blake3(raw_token)));

    let ep_b = b
        .space
        .workspace_relay_endpoint()
        .expect("B endpoint ready");
    assert_eq!(ep_b.control_addr, "relay-hop.example.com:44781");
    assert_eq!(ep_b.bearer_token, raw_token);

    // Ensure zero plaintext token in roster files and 0600 permissions on secret files across A, C, B.
    for peer in [&a, &c, &b] {
        let roster_raw = std::fs::read_to_string(&peer.space.path).unwrap();
        assert!(
            !roster_raw.contains(raw_token) && !roster_raw.contains("seed-tok-1"),
            "roster JSON on {} must contain zero plaintext bearer tokens",
            peer.info.id
        );
        let secret_file = peer
            .space
            .path
            .with_file_name("workspace-relay-secret.json");
        assert!(secret_file.is_file());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&secret_file)
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600);
        }
    }

    cb2.close("done");
    bc2.close("done");
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn lamport_conflict_resolution_tamper_rejection_removed_writer_and_leave_cleanup() {
    use PersonalLink::{Pair, Resume};

    let a = Peer::new("lamport-a", Platform::MacOs);
    let b = Peer::new("lamport-b", Platform::Windows);
    let r = Peer::new("removed-r", Platform::Linux);

    let (ab, ba) = a.connect(&b, Pair).await.unwrap();
    let (ar, ra) = a.connect(&r, Pair).await.unwrap();
    b.wait(2).await;
    r.wait(2).await;
    ab.close("partition");
    ba.close("partition");
    ar.close("partition");
    ra.close("partition");

    // 1. Concurrent counter = 1 edits on partitioned A and B converge deterministically to higher `(1, writer)`.
    a.space
        .set_workspace_relay(sample_relay_input(
            "a-node.example.com:44781",
            TEST_PIN_A,
            "From A",
            "token-from-a",
        ))
        .unwrap();
    b.space
        .set_workspace_relay(sample_relay_input(
            "b-node.example.com:44781",
            TEST_PIN_B,
            "From B",
            "token-from-b",
        ))
        .unwrap();

    let (expected_addr, expected_tok, expected_writer) = if a.space.owner > b.space.owner {
        (
            "a-node.example.com:44781",
            "token-from-a",
            a.space.owner.clone(),
        )
    } else {
        (
            "b-node.example.com:44781",
            "token-from-b",
            b.space.owner.clone(),
        )
    };

    let (ab2, ba2) = a.connect(&b, Resume).await.unwrap();
    wait_workspace_relay(&a, 1, Some(expected_tok)).await;
    wait_workspace_relay(&b, 1, Some(expected_tok)).await;
    assert_eq!(
        a.space.workspace_relay().unwrap().control_addr,
        expected_addr
    );
    assert_eq!(
        b.space.workspace_relay().unwrap().control_addr,
        expected_addr
    );
    assert_eq!(a.space.workspace_relay().unwrap().writer, expected_writer);
    assert_eq!(b.space.workspace_relay().unwrap().writer, expected_writer);

    // 2. Subsequent edit increments counter to 2 and wins regardless of writer fingerprint order.
    let loser = if a.space.owner < b.space.owner {
        &a
    } else {
        &b
    };
    loser
        .space
        .set_workspace_relay(sample_relay_input(
            "v2-winner.example.com:44781",
            TEST_PIN_A,
            "Counter 2",
            "token-counter-2",
        ))
        .unwrap();
    wait_workspace_relay(&a, 2, Some("token-counter-2")).await;
    wait_workspace_relay(&b, 2, Some("token-counter-2")).await;

    // 3. Tampered token digest (mismatched token with valid record OR standalone wrong token) is rejected.
    let valid_rec = a.space.state.borrow().workspace_relay.clone().unwrap();
    assert!(
        a.space
            .commit(|s| {
                s.apply_workspace_relay(Some(valid_rec.clone()), Some("forged-token-xyz".into()))
            })
            .is_err(),
        "mismatched token digest paired with signed record must be rejected"
    );
    assert!(
        a.space
            .commit(|s| s.apply_workspace_relay(None, Some("forged-token-xyz".into())))
            .is_err(),
        "standalone token failing active token_blake3 check must be rejected"
    );
    assert_eq!(
        a.space.workspace_relay_secret().as_deref(),
        Some("token-counter-2")
    );

    // 4. Tampered signed body field (`counter` bumped without valid signature) is rejected.
    let mut forged_val = serde_json::to_value(&valid_rec).unwrap();
    forged_val["body"]["counter"] = serde_json::json!(99);
    let forged_rec: WorkspaceRelayRecord = serde_json::from_value(forged_val).unwrap();
    assert!(
        a.space
            .commit(|s| s.apply_workspace_relay(Some(forged_rec), None))
            .is_err(),
        "tampered WorkspaceRelayRecord body must fail Ed25519 verification"
    );

    // 5. Removed member `R` signing a higher-counter record on its stale partition is strictly rejected!
    for _ in 0..3 {
        r.space
            .set_workspace_relay(sample_relay_input(
                "hijack.example.com:44781",
                TEST_PIN_B,
                "Hijack",
                &format!("hijack-tok-{}", r.space.relay_revision()),
            ))
            .unwrap();
    }
    let removed_rec = r.space.state.borrow().workspace_relay.clone().unwrap();
    assert!(removed_rec.body.counter > a.space.workspace_relay().unwrap().counter);

    a.space.remove(&r.space.owner).unwrap();
    b.wait(1).await;
    assert!(
        a.space
            .commit(|s| {
                s.apply_workspace_relay(Some(removed_rec.clone()), r.space.workspace_relay_secret())
            })
            .is_err(),
        "removed member signature must be rejected even with higher Lamport counter"
    );
    assert_eq!(
        a.space.workspace_relay().unwrap().control_addr,
        "v2-winner.example.com:44781"
    );

    // Even if R is re-admitted via a fresh Pair (new admission ID), its old pre-removal record stays rejected.
    let (ar_re, ra_re) = a.connect(&r, Pair).await.unwrap();
    assert!(
        a.space
            .commit(|s| s.apply_workspace_relay(Some(removed_rec), None))
            .is_err(),
        "record signed under pre-removal writer_admission must remain rejected after re-admission"
    );
    ar_re.close("done");
    ra_re.close("done");
    ab2.close("done");
    ba2.close("done");

    // 6. `leave()` clears in-memory workspace_relay + secret AND deletes `workspace-relay-secret.json`.
    let b_secret_path = b.space.path.with_file_name("workspace-relay-secret.json");
    assert!(b_secret_path.is_file());
    b.space.leave().unwrap();
    assert!(b.space.workspace_relay().is_none());
    assert!(b.space.workspace_relay_secret().is_none());
    assert!(b.space.workspace_relay_endpoint().is_none());
    assert!(
        !b_secret_path.exists(),
        "leave() must purge workspace-relay-secret.json from disk"
    );
    let b_reloaded = b.reload();
    assert!(b_reloaded.workspace_relay().is_none());
    assert!(b_reloaded.workspace_relay_secret().is_none());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[allow(clippy::too_many_lines)]
async fn five_plus_one_topology_single_relay_import_gossips_and_connects_all_members_to_remote_x() {
    use PersonalLink::Pair;
    use std::net::{Ipv4Addr, SocketAddr};
    use unbezel_relay::{DynamicConfig, RelayServer, ServerConfig, TlsMode};

    let relay_token = "five-plus-one-overlay-token-0123456789abcdef";
    let server = RelayServer::start(ServerConfig {
        udp_listen: SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
        public_host: Some("127.0.0.1".to_owned()),
        control_listen: SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
        metrics_listen: None,
        workers: 1,
        dynamic: DynamicConfig::default(),
        default_ttl_secs: 180,
        admin_token: None,
        account_tokens: vec![(1, relay_token.to_owned())],
        tls: TlsMode::SelfSignedEphemeral {
            sans: vec!["127.0.0.1".to_owned(), "localhost".to_owned()],
        },
    })
    .await
    .expect("start in-process RelayServer");

    let control_addr = server.control_addr().to_string();
    let tls_pin = server.tls_sha256_hex().to_owned();

    // 5 LAN nodes {A, B, C, D, E} chained across multiple hops + 1 remote WAN node X.
    let lan_a = Peer::new("lan-a", Platform::MacOs);
    let lan_b = Peer::new("lan-b", Platform::Windows);
    let lan_c = Peer::new("lan-c", Platform::Linux);
    let lan_d = Peer::new("lan-d", Platform::Android);
    let lan_e = Peer::new("lan-e", Platform::Ios);
    let wan_x = Peer::new("wan-x", Platform::Windows);

    // Pair X with A first, then sever direct A <-> X link so X is isolated on WAN (connected only to relay).
    let (ax, xa) = lan_a.connect(&wan_x, Pair).await.unwrap();
    wan_x
        .space
        .set_workspace_relay(sample_relay_input(
            &control_addr,
            &tls_pin,
            "Overlay Relay",
            relay_token,
        ))
        .unwrap();
    wait_workspace_relay(&lan_a, 1, Some(relay_token)).await;
    ax.close("X moves to external WAN");
    xa.close("X moves to external WAN");

    // Now build the 5-node LAN chain A - B - C - D - E and rotate/re-save relay config ONLY ONCE on A!
    let _ab = lan_a.connect(&lan_b, Pair).await.unwrap();
    let _bc = lan_b.connect(&lan_c, Pair).await.unwrap();
    let _cd = lan_c.connect(&lan_d, Pair).await.unwrap();
    let _de = lan_d.connect(&lan_e, Pair).await.unwrap();

    for peer in [&lan_a, &lan_b, &lan_c, &lan_d, &lan_e] {
        peer.wait(5).await;
    }

    // Configure updated relay settings ONLY on A (counter = 2); verify B, C, D, E all converge automatically!
    lan_a
        .space
        .set_workspace_relay(sample_relay_input(
            &control_addr,
            &tls_pin,
            "Workspace Shared Relay",
            relay_token,
        ))
        .unwrap();

    for peer in [&lan_b, &lan_c, &lan_d, &lan_e] {
        wait_workspace_relay(peer, 2, Some(relay_token)).await;
        let view = peer.space.workspace_relay().unwrap();
        assert_eq!(view.node_name, "Workspace Shared Relay");
        assert_eq!(view.writer, lan_a.space.owner);
    }

    // Sync X's roster via A over the relay first so X knows B..E's admissions, then prove EVERY
    // LAN peer B, C, D, E (which never had manual relay config!) can connect directly to WAN X
    // over the real RelayServer using its gossiped `workspace_relay_endpoint()`!
    let make_relayed_node = |peer: &Peer| {
        let trust = TrustStore::pinned_only();
        trust.sync_approved_codes(peer.space.devices().into_iter().map(|d| d.fingerprint));
        let mut cfg = crate::relay_node_quic_config();
        cfg.heartbeat_interval = Duration::from_millis(300);
        cfg.idle_timeout = Duration::from_secs(6);
        (
            QuicNode::bind(
                SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
                peer.info.clone(),
                (*peer.space.identity).clone(),
                trust,
                cfg,
            )
            .unwrap(),
            peer.space
                .workspace_relay_endpoint()
                .expect("gossiped relay endpoint"),
        )
    };

    for lan_peer in [&lan_a, &lan_b, &lan_c, &lan_d, &lan_e] {
        // Refresh X's approved pins as X learns new members from the space gossip.
        let (node_lan, ep_lan) = make_relayed_node(lan_peer);
        let (node_x, ep_x) = make_relayed_node(&wan_x);
        let ((sess_lan, _), (sess_x, _)) = tokio::try_join!(
            node_lan.resume_via_public_relay(
                &ep_lan,
                wan_x.space.local_fingerprint(),
                Some(60),
                false,
                Duration::from_secs(10),
            ),
            node_x.resume_via_public_relay(
                &ep_x,
                lan_peer.space.local_fingerprint(),
                Some(60),
                false,
                Duration::from_secs(10),
            ),
        )
        .unwrap_or_else(|e| {
            panic!(
                "relayed Resume between {} and X failed: {e}",
                lan_peer.info.id
            )
        });

        tokio::try_join!(
            lan_peer.space.admit(&sess_lan, &lan_peer.info),
            wan_x.space.admit(&sess_x, &wan_x.info),
        )
        .expect("relayed PersonalSpace admit");

        // After A <-> X syncs, X immediately knows all 5 LAN members {A, B, C, D, E} + updated relay record!
        wan_x.wait(5).await;
        wait_workspace_relay(&wan_x, 2, Some(relay_token)).await;

        sess_lan.close("verified relayed link");
        sess_x.close("verified relayed link");
        node_lan.close("done");
        node_x.close("done");
    }

    server.shutdown().await;
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn mid_handshake_revocation_during_layout_exchange_blocks_initial_relay_sync_token_leak() {
    use super::{
        Receipts,
        layout::Position,
        link::{Delta, Hello, RelaySync, Saved, read, send},
        roster::{Device, Ids},
    };
    use PersonalLink::{Pair, Resume};

    let a = Peer::new("rev-guard-a", Platform::MacOs);
    let b = Peer::new("rev-guard-b", Platform::Windows);
    let (ab, ba) = a.connect(&b, Pair).await.unwrap();
    a.space
        .set_workspace_relay(sample_relay_input(
            "secret-relay.example.com:44781",
            TEST_PIN_A,
            "Protected Relay",
            "top-secret-relay-token-must-not-leak",
        ))
        .unwrap();
    ab.close("setup done");
    ba.close("setup done");

    // Clear B's local copy by reloading A & opening a raw QUIC Resume session where B speaks the
    // roster wire stream step-by-step and A revokes B right inside the `layouts` exchange!
    let (sess_b, sess_a) = tokio::join!(
        b.node
            .connect_personal(a.node.local_addr().unwrap(), Resume),
        a.node.accept(),
    );
    let sess_b = sess_b.expect("b connect");
    let sess_a = sess_a.expect("a accept").expect("session");

    let a_space_for_admit = a.space.clone();
    let a_info = a.info.clone();
    let sess_a_clone = sess_a.clone();
    let admit_task =
        tokio::spawn(async move { a_space_for_admit.admit(&sess_a_clone, &a_info).await });

    let (mut b_tx, mut b_rx) = sess_b.roster_stream().await.expect("b roster stream");
    let b_space_id = b.space.state.borrow().roster.space.clone();
    let b_hello = Hello {
        device: Device::local(&b.space.identity, &b.info),
        space: b_space_id,
    };
    send(&mut b_tx, &b_hello).await.unwrap();
    let _a_hello: Hello = read(&mut b_rx).await.unwrap();

    // `synchronize()` step: exchange known IDs, empty Delta, and Saved negotiating layouts + relay_config.
    let b_ids: Option<Ids> = Some(
        b.space
            .state
            .borrow()
            .roster
            .records
            .keys()
            .cloned()
            .collect(),
    );
    send(&mut b_tx, &b_ids).await.unwrap();
    let _a_ids: Option<Ids> = read(&mut b_rx).await.unwrap();
    send(&mut b_tx, &Delta::default()).await.unwrap();
    let _a_delta: Delta = read(&mut b_rx).await.unwrap();

    let saved = Saved {
        layouts: true,
        reports: true,
        acks: true,
        relay_config: true,
        accepted: true,
        receipts: Receipts::new(),
    };
    send(&mut b_tx, &saved).await.unwrap();
    let a_saved: Saved = read(&mut b_rx).await.unwrap();
    assert!(a_saved.accepted && a_saved.relay_config);

    // `synchronize()` succeeded! Now A is inside `if layouts` waiting for B's positions.
    let _a_positions: Vec<Position> = read(&mut b_rx).await.unwrap();

    // CRITICAL RACE WINDOW: Another local action revokes B right before `layouts` completes!
    a.space.remove(&b.space.owner).unwrap();

    // Unblock A's `layouts` read; A MUST immediately abort with `成员资格已变化` BEFORE sending RelaySync!
    let _ = send(&mut b_tx, &Vec::<Position>::new()).await;
    let admit_res = timeout(PATIENCE, admit_task).await.unwrap().unwrap();
    let err = admit_res.expect_err("admit must fail when peer admission was revoked mid-handshake");
    assert!(
        err.contains("成员资格已变化"),
        "expected 成员资格已变化, got: {err}"
    );

    let leaked_relay = read::<RelaySync>(&mut b_rx).await;
    assert!(
        leaked_relay.is_err(),
        "revoked peer must NEVER receive RelaySync after mid-handshake removal"
    );
}

#[tokio::test]
async fn offline_removed_member_with_higher_counter_stale_relay_does_not_overwrite_surviving_workspace_on_readmission()
 {
    use PersonalLink::Pair;

    let a = Peer::new("surviving-a", Platform::MacOs);
    let b = Peer::new("readmit-b", Platform::Windows);

    let (ab, ba) = a.connect(&b, Pair).await.unwrap();
    a.space
        .set_workspace_relay(sample_relay_input(
            "init.example.com:44781",
            TEST_PIN_A,
            "Initial",
            "tok-initial-1",
        ))
        .unwrap();
    wait_workspace_relay(&b, 1, Some("tok-initial-1")).await;
    ab.close("b goes offline");
    ba.close("b goes offline");

    // While offline (unaware of removal), B edits relay 5 times -> counter = 6 under old admission!
    for idx in 0..5 {
        b.space
            .set_workspace_relay(sample_relay_input(
                "stale-offline-b.example.com:44781",
                TEST_PIN_B,
                "Stale Offline B",
                &format!("tok-stale-b-{idx}"),
            ))
            .unwrap();
    }
    assert_eq!(b.space.workspace_relay().unwrap().counter, 6);

    // Meanwhile on surviving workspace A, A removes B and updates relay once -> counter = 2.
    a.space.remove(&b.space.owner).unwrap();
    a.space
        .set_workspace_relay(sample_relay_input(
            "surviving-a.example.com:44781",
            TEST_PIN_A,
            "Surviving Workspace",
            "tok-surviving-2",
        ))
        .unwrap();
    assert_eq!(a.space.workspace_relay().unwrap().counter, 2);

    // Re-admit B via `Pair` (new admission ID for B). B MUST discard its pre-removal counter=6
    // cached relay record rather than re-signing it at counter=7, preserving A's counter=2 config!
    let (ab_re, ba_re) = a.connect(&b, Pair).await.unwrap();
    wait_workspace_relay(&a, 2, Some("tok-surviving-2")).await;
    wait_workspace_relay(&b, 2, Some("tok-surviving-2")).await;

    let view_a = a.space.workspace_relay().unwrap();
    let view_b = b.space.workspace_relay().unwrap();
    assert_eq!(view_a.control_addr, "surviving-a.example.com:44781");
    assert_eq!(view_b.control_addr, "surviving-a.example.com:44781");
    assert_eq!(view_a.counter, 2);
    assert_eq!(view_b.counter, 2);
    assert_eq!(
        a.space.workspace_relay_secret().as_deref(),
        Some("tok-surviving-2")
    );
    assert_eq!(
        b.space.workspace_relay_secret().as_deref(),
        Some("tok-surviving-2")
    );

    ab_re.close("done");
    ba_re.close("done");
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn crash_restart_between_pair_and_relay_sync_preserves_pending_barrier_and_adopts_existing_relay()
 {
    use super::{
        link::{Hello, read, send},
        roster::{Device, Record, Records},
    };
    use PersonalLink::{Pair, Resume};

    // Pick two peers so `newcomer` has a lexicographically GREATER fingerprint than `founder`
    // (would win any counter=1 writer tie if allowed to seed prematurely on restart!).
    let mut p1 = Peer::new("crash-p1", Platform::MacOs);
    let mut p2 = Peer::new("crash-p2", Platform::Windows);
    if p1.space.owner > p2.space.owner {
        std::mem::swap(&mut p1, &mut p2);
    }
    let founder = p1;
    let newcomer = p2;
    assert!(newcomer.space.owner > founder.space.owner);

    let helper = Peer::new("crash-helper", Platform::Linux);
    let (fh, hf) = founder.connect(&helper, Pair).await.unwrap();
    let long_jwt_token = format!("eyJhbGciOiJFZERTQSJ9.{}.sig", "a".repeat(700));
    assert!(
        long_jwt_token.len() > 512,
        "must accept >512B JWT bearer tokens"
    );
    founder
        .space
        .set_workspace_relay(sample_relay_input(
            "founder-r1.example.com:44781",
            TEST_PIN_A,
            "Founder R1",
            &long_jwt_token,
        ))
        .unwrap();
    fh.close("setup");
    hf.close("setup");
    assert_eq!(founder.space.workspace_relay().unwrap().counter, 1);

    // Simulate a QUIC `Pair` session that drops/crashes right after `pair()` commits membership on
    // `newcomer`, BEFORE `synchronize()` / `RelaySync` runs!
    let (s_new, s_raw_founder) = tokio::join!(
        newcomer
            .node
            .connect_personal(founder.node.local_addr().unwrap(), Pair),
        founder.node.accept(),
    );
    let s_new = s_new.expect("newcomer connect");
    let s_raw_founder = s_raw_founder.expect("founder accept").expect("session");
    let founder_id = (*founder.space.identity).clone();
    let founder_info = founder.info.clone();
    let founder_roster = founder.space.state.borrow().roster.clone();
    let raw_peer_task = tokio::spawn(async move {
        let (mut tx, mut rx) = s_raw_founder.roster_stream().await.unwrap();
        let their_hello: Hello = read(&mut rx).await.unwrap();
        let my_dev = Device::local(&founder_id, &founder_info);
        send(
            &mut tx,
            &Hello {
                space: founder_roster.space.clone(),
                device: my_dev.clone(),
            },
        )
        .await
        .unwrap();
        let _peer_records: Records = read(&mut rx).await.unwrap();
        send(&mut tx, &founder_roster.records).await.unwrap();
        let mut base = founder_roster;
        let proposal = base
            .proposal(&founder_id, my_dev, their_hello.device)
            .unwrap();
        send(&mut tx, &proposal).await.unwrap();
        let signed: Record = read(&mut rx).await.unwrap();
        base.merge([(signed.id().unwrap(), signed)].into()).unwrap();
        // Crash/drop connection immediately after `pair()` finishes, before `synchronize`/`RelaySync`!
        drop(tx);
        drop(rx);
        s_raw_founder.close("simulated crash mid-handshake");
        base.records
    });

    let admit_err = newcomer.space.admit(&s_new, &newcomer.info).await;
    assert!(
        admit_err.is_err(),
        "mid-handshake drop must fail admit before RelaySync"
    );
    let merged_records = raw_peer_task.await.unwrap();
    founder
        .space
        .commit(|st| st.roster.merge(merged_records))
        .unwrap();

    // `newcomer` already committed membership in `pair()`, AND `is_initial_relay_sync_pending()` MUST
    // remain `true` both in memory and after reloading from disk!
    assert!(newcomer.space.joined());
    assert!(newcomer.space.is_initial_relay_sync_pending());
    let reloaded_newcomer = newcomer.reload();
    assert!(reloaded_newcomer.joined());
    assert!(
        reloaded_newcomer.is_initial_relay_sync_pending(),
        "relay_initial_sync_pending must survive process restart"
    );
    assert!(
        !reloaded_newcomer
            .seed_workspace_relay_if_absent(sample_relay_input(
                "newcomer-r2.example.com:44781",
                TEST_PIN_B,
                "Newcomer R2",
                "stale-bootstrap-r2",
            ))
            .unwrap(),
        "startup migration after mid-pair crash must NOT seed newcomer's R2 while RelaySync is pending"
    );
    assert!(reloaded_newcomer.workspace_relay().is_none());

    // Now `newcomer` reconnects via `Resume` -> `RelaySync` delivers `founder`'s R1 and clears the pending flag!
    let (sn2, sf2) = newcomer.connect(&founder, Resume).await.unwrap();
    let (r1, r2) = tokio::join!(
        reloaded_newcomer.admit(&sn2, &newcomer.info),
        founder.space.admit(&sf2, &founder.info),
    );
    r1.unwrap();
    r2.unwrap();

    assert!(!reloaded_newcomer.is_initial_relay_sync_pending());
    let ws = reloaded_newcomer.workspace_relay().unwrap();
    assert_eq!(ws.control_addr, "founder-r1.example.com:44781");
    assert_eq!(ws.counter, 1);
    assert_eq!(
        reloaded_newcomer.workspace_relay_secret().as_deref(),
        Some(long_jwt_token.as_str())
    );
    sn2.close("done");
    sf2.close("done");
}
