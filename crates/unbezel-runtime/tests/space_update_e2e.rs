//! End-to-end QUIC `DeskHubRuntime` test verifying space-wide self-update coordination:
//! status queries, remote update trigger delivery, progress broadcast, and peer-ID binding.

use std::{
    net::{Ipv4Addr, SocketAddr},
    time::Duration,
};

use tokio::time::timeout;
use unbezel_platform::MockPlatform;
use unbezel_proto::{
    DeviceCapabilities, DeviceId, DeviceInfo, DeviceRole, DeviceUpdateStatus, DisplaySpec, Edge,
    Platform, UpdateStage, UpdateTriggerRequest,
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
) -> (unbezel_transport::PeerSession, unbezel_transport::PeerSession) {
    let addr = server_node.local_addr().expect("server addr");
    let (c, s) = tokio::join!(client_node.connect(addr), server_node.accept());
    (
        c.expect("client connect"),
        s.expect("server accept").expect("accepted session"),
    )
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
async fn controller_triggers_remote_space_update_and_receives_live_progress() {
    let base = std::env::temp_dir().join(format!(
        "unbezel-space-update-e2e-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos())
    ));

    let mac_dev = make_dev("mac-ctrl", Platform::MacOs);
    let win_dev = make_dev("win-peer", Platform::Windows);
    let mac_node = bind_node(&mac_dev);
    let win_node = bind_node(&win_dev);

    let (_mac_mock, mac_bundle) = MockPlatform::create();
    let (_win_mock, win_bundle) = MockPlatform::create();
    let (mac_srv, mac_rx) = split_platform_bundle(mac_bundle).expect("mac bundle");
    let (win_srv, win_rx) = split_platform_bundle(win_bundle).expect("win bundle");

    let mut mac_cfg = HubConfig::new(Edge::Right, base.join("mac"));
    mac_cfg.poll_local_clipboard = false;
    let mut win_cfg = HubConfig::new(Edge::Left, base.join("win"));
    win_cfg.poll_local_clipboard = false;

    let mut mac_hub =
        DeskHubRuntime::spawn(mac_dev.clone(), mac_srv, mac_rx, mac_cfg).expect("spawn mac hub");
    let mut win_hub =
        DeskHubRuntime::spawn(win_dev.clone(), win_srv, win_rx, win_cfg).expect("spawn win hub");

    let mac_client = mac_hub.client();
    let win_client = win_hub.client();

    let (mac_sess, win_sess) = connect_pair(&mac_node, &win_node).await;
    mac_client
        .send(HubCommand::AddPeer {
            session: mac_sess,
            preferred_edge: Some(Edge::Right),
            origin_mm: None,
        })
        .expect("mac add peer");
    win_client
        .send(HubCommand::AddPeer {
            session: win_sess,
            preferred_edge: Some(Edge::Left),
            origin_mm: None,
        })
        .expect("win add peer");

    assert!(
        recv_until(&mut mac_hub, PATIENCE, |n| {
            matches!(n, HubNotification::PeerConnected(_))
        })
        .await
        .is_some(),
        "mac should connect to win"
    );
    assert!(
        recv_until(&mut win_hub, PATIENCE, |n| {
            matches!(n, HubNotification::PeerConnected(_))
        })
        .await
        .is_some(),
        "win should connect to mac"
    );

    // 1. Controller queries peer version/update status.
    mac_client
        .query_peer_update_status(Some(DeviceId::new("win-peer")))
        .expect("query peer update");
    let got_query = recv_until(&mut win_hub, PATIENCE, |n| {
        matches!(n, HubNotification::RemoteUpdateQuery { from } if from.as_str() == "mac-ctrl")
    })
    .await;
    assert!(got_query.is_some(), "win should receive update status query");

    // 2. Controller triggers remote self-update on win-peer.
    let req_id = mac_client
        .trigger_remote_update(
            DeviceId::new("win-peer"),
            UpdateTriggerRequest {
                request_id: 0,
                target_version: Some("0.3.0".to_owned()),
                channel: "stable".to_owned(),
                manifest_url: Some("http://127.0.0.1:9000/latest.json".to_owned()),
                check_only: false,
            },
        )
        .expect("trigger remote update");

    let received_trigger = recv_until(&mut win_hub, PATIENCE, |n| {
        matches!(
            n,
            HubNotification::RemoteUpdateRequested { from, request }
                if from.as_str() == "mac-ctrl"
                    && request.request_id == req_id
                    && request.target_version.as_deref() == Some("0.3.0")
                    && !request.check_only
        )
    })
    .await;
    assert!(
        received_trigger.is_some(),
        "win should receive controller's update trigger"
    );

    // 3. Peer broadcasts download progress (even with spoofed device ID, hub binds authenticated peer ID).
    win_client
        .broadcast_update_status(DeviceUpdateStatus {
            device: DeviceId::new("spoofed-id"),
            platform: Platform::Windows,
            target_arch: "windows-x86_64".to_owned(),
            current_version: "0.2.0".to_owned(),
            available_version: Some("0.3.0".to_owned()),
            release_notes: Some("Fleet update test".to_owned()),
            stage: UpdateStage::Downloading,
            downloaded_bytes: 512_000,
            total_bytes: 1_024_000,
            message: None,
            self_update_supported: true,
            updated_at_ms: 1234,
        })
        .expect("broadcast status");

    let status_note = recv_until(&mut mac_hub, PATIENCE, |n| {
        matches!(
            n,
            HubNotification::PeerUpdateStatus(st)
                if st.device.as_str() == "win-peer"
                    && st.stage == UpdateStage::Downloading
                    && st.downloaded_bytes == 512_000
        )
    })
    .await;
    assert!(
        status_note.is_some(),
        "mac controller should receive peer download progress bound to authenticated peer ID"
    );

    let _ = mac_client.send(HubCommand::Shutdown);
    let _ = win_client.send(HubCommand::Shutdown);
    let _ = std::fs::remove_dir_all(&base);
}
