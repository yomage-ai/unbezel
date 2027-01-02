//! Two hubs on real loopback connections moving to a new one while one controls the other.

use super::*;

struct Desk {
    hub: DeskHubHandle,
    peer: DeviceId,
    _dir: tempfile::TempDir,
}

impl Desk {
    fn new(info: &DeviceInfo, peer: &DeviceInfo) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let (_mock, bundle) = MockPlatform::create();
        let (services, rx) = split_platform_bundle(bundle).unwrap();
        let mut cfg = HubConfig::new(Edge::Right, dir.path().to_owned());
        cfg.poll_local_clipboard = false;
        Self {
            hub: DeskHubRuntime::spawn(info.clone(), services, rx, cfg).unwrap(),
            peer: peer.id.clone(),
            _dir: dir,
        }
    }

    async fn generation(&self) -> Option<u64> {
        let peers = self.hub.client().list_peers().await.unwrap();
        peers
            .iter()
            .find(|p| p.connected && p.device.id == self.peer)
            .map(|p| p.generation)
    }

    /// The result of the upgrade. Losing the peer on the way fails the test.
    async fn finished(&mut self) -> Result<(), String> {
        tokio::time::timeout(Duration::from_secs(8), async {
            loop {
                match self.hub.notifications.recv().await.unwrap() {
                    HubNotification::PathUpgradeFinished { result, .. } => return result,
                    lost @ HubNotification::PeerDisconnected { .. } => {
                        panic!("{} lost its peer: {lost:?}", self.peer)
                    }
                    _ => {}
                }
            }
        })
        .await
        .expect("the upgrade never ended")
    }
}

struct Pair {
    viewer: Desk,
    host: Desk,
    /// Viewer side, then host side.
    fresh: Option<(PeerSession, PeerSession)>,
    _nodes: [QuicNode; 2],
}

async fn connected_pair() -> Pair {
    let viewer = make_device("viewer", Platform::MacOs, 1728, 1117, 14.2);
    let host = make_device("host", Platform::Windows, 2560, 1440, 27.0);
    let node = |info: &DeviceInfo| {
        QuicNode::bind(
            SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
            info.clone(),
            NodeIdentity::generate(info.id.as_str()).unwrap(),
            TrustStore::allow_pairing_tofu(),
            QuicConfig::v4(),
        )
        .unwrap()
    };
    let (a, b) = (node(&viewer), node(&host));
    let addr = b.local_addr().unwrap();
    let mut links = Vec::new();
    for _ in 0..2 {
        let (ours, theirs) = tokio::join!(a.connect(addr), b.accept());
        links.push((ours.unwrap(), theirs.unwrap().unwrap()));
    }
    let pair = Pair {
        viewer: Desk::new(&viewer, &host),
        host: Desk::new(&host, &viewer),
        fresh: links.pop(),
        _nodes: [a, b],
    };
    let (ours, theirs) = links.pop().unwrap();
    for (desk, session) in [(&pair.viewer, ours), (&pair.host, theirs)] {
        desk.hub
            .send(HubCommand::AddPeer {
                session,
                preferred_edge: None,
                origin_mm: None,
            })
            .unwrap();
    }
    for desk in [&pair.viewer, &pair.host] {
        tokio::time::timeout(Duration::from_secs(4), async {
            while desk.generation().await.is_none() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("connect");
    }
    pair
}

fn press(desk: &Desk, state: ButtonState) {
    desk.hub
        .client()
        .remote_window_mouse_button(desk.peer.clone(), 100.0, 100.0, MouseButton::Left, state)
        .unwrap();
}

/// Either side may lead. Both wait while the viewer drags something, then move together.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_controlled_peer_moves_over_once_the_drag_ends() {
    for viewer_leads in [true, false] {
        let mut pair = connected_pair().await;
        let before = (pair.viewer.generation().await, pair.host.generation().await);
        let client = pair.viewer.hub.client();
        client
            .set_remote_window_control(Some(pair.viewer.peer.clone()), true)
            .unwrap();
        press(&pair.viewer, ButtonState::Down);

        let (ours, theirs) = pair.fresh.take().unwrap();
        let old_still_used = [ours.clone(), theirs.clone()];
        client.upgrade_path(ours, viewer_leads).unwrap();
        pair.host
            .hub
            .client()
            .upgrade_path(theirs, !viewer_leads)
            .unwrap();
        tokio::time::sleep(Duration::from_millis(1200)).await;
        assert_eq!(
            (pair.viewer.generation().await, pair.host.generation().await),
            before,
            "switched in the middle of a drag (viewer_leads={viewer_leads})"
        );
        assert!(old_still_used.iter().all(|s| !s.is_closed()));

        press(&pair.viewer, ButtonState::Up);
        assert_eq!(pair.viewer.finished().await, Ok(()));
        assert_eq!(pair.host.finished().await, Ok(()));
        let after = (pair.viewer.generation().await, pair.host.generation().await);
        assert!(
            after.0 > before.0 && after.1 > before.1,
            "{before:?} {after:?}"
        );

        // The new connection carries input in order, starting with the first message.
        press(&pair.viewer, ButtonState::Down);
        press(&pair.viewer, ButtonState::Up);
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(
            (pair.viewer.generation().await, pair.host.generation().await),
            after
        );
    }
}

/// One side never agrees. Both must keep the connection they have.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_refused_connection_leaves_the_current_one_alone() {
    for viewer_leads in [true, false] {
        let mut pair = connected_pair().await;
        let before = (pair.viewer.generation().await, pair.host.generation().await);
        let (ours, theirs) = pair.fresh.take().unwrap();
        pair.viewer
            .hub
            .client()
            .upgrade_path(ours, viewer_leads)
            .unwrap();
        tokio::time::sleep(Duration::from_millis(700)).await;
        theirs.close("busy");
        assert!(pair.viewer.finished().await.is_err());
        assert_eq!(
            (pair.viewer.generation().await, pair.host.generation().await),
            before
        );
    }
}
