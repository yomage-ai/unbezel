use super::{focus_contract::Fixture, *};

#[tokio::test]
async fn regrant_does_not_resurrect_a_relay_offer() {
    let mut fixture = Fixture::new().await;
    let hub = &mut fixture.hub;
    hub.config.usp_capture_mode = UspCaptureMode::Synthetic;
    let id = &fixture.ids[0];
    let peer = hub.peers.get_mut(id).unwrap();
    let conn = peer.conn_gen;
    let old = peer.relay_offers.begin(7);
    for allow in [false, true] {
        hub.handle_command(HubCommand::SetAllowAgent { allow })
            .await;
    }
    let bytes = crate::usp_stream::revocation::offer_bytes();
    hub.finish_relayed_sender_offer(id, conn, old, 0, bytes.clone(), None, None, None);
    let stale = hub.usp_streams.active_outgoing_viewers();
    let fresh = hub.peers.get_mut(id).unwrap().relay_offers.begin(7);
    hub.finish_relayed_sender_offer(id, conn, fresh, 0, bytes, None, None, None);
    let current = hub.usp_streams.active_outgoing_viewers();
    hub.usp_streams.shutdown_all();
    assert!(stale.is_empty(), "old offer installed sender {stale:?}");
    assert_eq!(current, [(id.clone(), false)]);
}

fn peer_policy(id: &DeviceId, grant: Option<bool>) -> HubCommand {
    HubCommand::SetPeerPolicy {
        device_id: id.clone(),
        policy: PeerAccessPolicy {
            agent_override: grant.map(PermissionPolicy::from_allow_agent),
            ..Default::default()
        },
    }
}

async fn permission_path(fixture: &mut Fixture, [path, allowed, pending, start]: [u64; 4]) {
    let hub = &mut fixture.hub;
    let [id, other] = &fixture.ids;
    hub.handle_command(HubCommand::SetAllowAgent { allow: true })
        .await;
    hub.handle_command(peer_policy(id, None)).await;
    let conn = hub.peers[id].conn_gen;
    let mut task = None;
    let mut started = false;
    let granted = |hub: &DeskHubRuntime| {
        DeskHubRuntime::allows_usp_sender(&hub.config, &hub.peer_policies, id)
    };
    for op in path.to_string().bytes() {
        started = false;
        let cmd = match op {
            b'1' | b'3' => HubCommand::SetAllowAgent { allow: op == b'3' },
            b'2' => HubCommand::SetPermissionPolicy {
                policy: PermissionPolicy {
                    input: true,
                    ..Default::default()
                },
            },
            b'4' => peer_policy(id, None),
            b'5' | b'6' => peer_policy(id, Some(op == b'6')),
            b'7' => {
                if granted(hub) {
                    task = Some(hub.peers.get_mut(id).unwrap().relay_offers.begin(7));
                }
                continue;
            }
            b'8' => {
                hub.finish_relayed_sender_offer(
                    id,
                    conn,
                    task.take().unwrap(),
                    0,
                    crate::usp_stream::revocation::offer_bytes(),
                    None,
                    None,
                    None,
                );
                started = !hub.usp_streams.active_outgoing_viewers().is_empty();
                hub.usp_streams.shutdown_all();
                assert_eq!(hub.usp_streams.active_worker_count(), 0);
                continue;
            }
            b'9' => peer_policy(other, Some(false)),
            _ => unreachable!(),
        };
        hub.handle_command(cmd).await;
    }
    // Consume any surviving token so paths share only the loopback connections.
    let owner = hub.peers.get_mut(id).unwrap().relay_offers.revoke();
    assert_eq!(u64::from(granted(hub)), allowed, "{path}");
    assert_eq!(u64::from(owner.is_some()), pending, "{path}");
    assert_eq!(u64::from(started), start, "{path}");
}

#[tokio::test]
#[ignore = "requires TLC exports from scripts/verify-usp.py"]
async fn tlc_permissions() {
    let dir = std::path::PathBuf::from(std::env::var_os("USP_PERMISSION_DIR").unwrap());
    let mut fixture = Fixture::new().await;
    fixture.hub.config.usp_capture_mode = UspCaptureMode::Synthetic;
    for model in ["StreamPermission", "SenderRevocation"] {
        let rows = std::fs::read_to_string(dir.join(format!("{model}.txt"))).unwrap();
        let mut checked = 0;
        for line in rows.lines() {
            let row = line
                .split(',')
                .map(|v| v.parse().unwrap())
                .collect::<Vec<u64>>()
                .try_into()
                .unwrap();
            if model == "StreamPermission" {
                permission_path(&mut fixture, row).await;
                tokio::task::yield_now().await;
            } else {
                crate::usp_stream::revocation::worker_path(row);
            }
            checked += 1;
        }
        assert!(checked > 0);
        println!("Checked {checked} TLC cases for {model}");
    }
}
