use super::*;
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

mod screens;
mod updates;
