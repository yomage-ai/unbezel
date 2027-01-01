//! Exhaustive replay of `StreamPermission.tla` (`fixed` 168 + `extended` 576 edges) and
//! `SenderRevocation.tla` (`fixed` 38 + `extended` 140 edges) against `DeskHubRuntime`
//! and `usp_stream::revocation`.
use std::collections::{HashMap, HashSet, VecDeque};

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

#[tokio::test]
async fn remote_access_decoupled_from_allow_agent_and_revocation_clears_lease_synchronously() {
    let mut fixture = Fixture::new().await;
    let hub = &mut fixture.hub;
    hub.config.usp_capture_mode = UspCaptureMode::Synthetic;
    let [id, other] = fixture.ids.clone();
    let local_id = hub.local_device.id.clone();
    let conn = hub.peers[&id].conn_gen;

    hub.handle_command(HubCommand::SetAllowRemoteAccess { allow: Some(true) })
        .await;
    hub.handle_command(HubCommand::SetAllowAgent { allow: false })
        .await;
    assert!(
        DeskHubRuntime::allows_usp_sender(&hub.config, &hub.peer_policies, &id),
        "DecoupledAccess: Personal Space remote access must remain allowed when allow_agent=false"
    );

    // Acquire control lease + begin pending relay offer.
    hub.handle_incoming_control(
        &id,
        conn,
        ControlMessage::FocusEnter {
            target: local_id,
            entry_x_px: 50.0,
            entry_y_px: 50.0,
            generation: 1,
        },
    )
    .await;
    let _token = hub.peers.get_mut(&id).unwrap().relay_offers.begin(9);
    assert_eq!(hub.controlling_peer.as_ref(), Some(&id));

    // Revoking another peer in the same space leaves this peer's offer and lease untouched.
    hub.handle_command(peer_policy(&other, Some(false))).await;
    assert_eq!(hub.controlling_peer.as_ref(), Some(&id));

    // Disabling allow_remote_access synchronously revokes pending offer AND clears control lease.
    hub.handle_command(HubCommand::SetAllowRemoteAccess { allow: Some(false) })
        .await;
    assert_eq!(hub.controlling_peer, None);
    assert!(
        hub.peers
            .get_mut(&id)
            .unwrap()
            .relay_offers
            .revoke()
            .is_none()
    );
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

fn extended_peer_policy(id: &DeviceId, global: u64, peer: u64) -> HubCommand {
    let relation = if global == 1 {
        PeerRelation::SharedDevice
    } else {
        PeerRelation::Personal
    };
    let agent_override = match peer {
        0 => None,
        1 => Some(PermissionPolicy::from_allow_agent(false)),
        2 => Some(PermissionPolicy::from_allow_agent(true)),
        _ => unreachable!(),
    };
    HubCommand::SetPeerPolicy {
        device_id: id.clone(),
        policy: PeerAccessPolicy {
            relation,
            input_control: true,
            agent_override,
            ..Default::default()
        },
    }
}

async fn permission_path(fixture: &mut Fixture, [path, allowed, pending, start]: [u64; 4]) {
    let hub = &mut fixture.hub;
    let [id, other] = &fixture.ids;
    hub.config.allow_remote_access = None;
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

#[allow(clippy::too_many_lines)]
async fn replay_extended_stream_permission(
    fixture: &mut Fixture,
    table_path: &std::path::Path,
) -> usize {
    type PermState = [u64; 6]; // [global, peer, agent_auto, task, pending, lease]
    type PermEdge = [u64; 11]; // [src[6], op, allowed, nextPending, nextLease, start]

    let rows = std::fs::read_to_string(table_path).unwrap();
    let mut edges_by_src: HashMap<PermState, Vec<PermEdge>> = HashMap::new();
    let mut total = 0usize;
    for line in rows.lines() {
        let row: PermEdge = line
            .split(',')
            .map(|v| v.parse().unwrap())
            .collect::<Vec<u64>>()
            .try_into()
            .unwrap();
        let src: PermState = row[..6].try_into().unwrap();
        edges_by_src.entry(src).or_default().push(row);
        total += 1;
    }
    assert!(total > 0, "empty StreamPermission extended table");

    let init: PermState = [2, 0, 1, 0, 0, 0];
    let mut queue: VecDeque<(PermState, Vec<u64>)> = VecDeque::from([(init, Vec::new())]);
    let mut seen: HashSet<PermState> = HashSet::from([init]);
    let mut checked = 0usize;

    while let Some((state, prefix)) = queue.pop_front() {
        let Some(outgoing) = edges_by_src.get(&state) else {
            continue;
        };
        for &row in outgoing {
            let [
                g,
                p,
                ag,
                task_flag,
                _pend,
                _lease,
                op,
                exp_allowed,
                exp_pending,
                exp_lease,
                exp_start,
            ] = row;
            let next_g = if op <= 3 { op - 1 } else { g };
            let next_p = if (4..=6).contains(&op) { op - 4 } else { p };
            let next_ag = if op == 10 { 1 - ag } else { ag };
            let allowed_before = g != 0 && (p == 2 || (p == 0 && g == 2));
            let launch = op == 7 && allowed_before;
            let next_task = u64::from(launch || (task_flag == 1 && op != 8));
            let dst: PermState = [next_g, next_p, next_ag, next_task, exp_pending, exp_lease];

            let mut ops = prefix.clone();
            ops.push(op);

            // Reset hub to Init = [global=2, peer=0, agent_auto=1, task=0, pending=0, lease=0].
            let [id, other] = fixture.ids.clone();
            let hub = &mut fixture.hub;
            let local_id = hub.local_device.id.clone();
            hub.release_control_lease();
            hub.usp_streams.shutdown_all();
            hub.peer_policies.clear();
            hub.host_disconnect_cooldown.clear();
            for peer in hub.peers.values_mut() {
                peer.entry_warp = EntryWarpTracker::default();
                peer.relay_offers = crate::usp_stream::RelayOffers::default();
            }
            hub.handle_command(HubCommand::SetAllowRemoteAccess { allow: Some(true) })
                .await;
            hub.handle_command(HubCommand::SetAllowAgent { allow: true })
                .await;
            hub.handle_command(extended_peer_policy(&id, 2, 0)).await;
            hub.handle_command(extended_peer_policy(&other, 2, 0)).await;

            let conn = hub.peers[&id].conn_gen;
            let mut cur_g = 2u64;
            let mut cur_p = 0u64;
            let mut cur_ag = true;
            let mut next_gen = 0u64;
            let mut task = None;
            let mut started = false;

            for &step_op in &ops {
                started = false;
                match step_op {
                    1..=3 => {
                        cur_g = step_op - 1;
                        if cur_g == 0 {
                            hub.handle_command(HubCommand::SetAllowRemoteAccess {
                                allow: Some(false),
                            })
                            .await;
                        } else {
                            hub.handle_command(HubCommand::SetAllowRemoteAccess {
                                allow: Some(true),
                            })
                            .await;
                            hub.handle_command(extended_peer_policy(&id, cur_g, cur_p))
                                .await;
                        }
                    }
                    4..=6 => {
                        cur_p = step_op - 4;
                        hub.handle_command(extended_peer_policy(&id, cur_g, cur_p))
                            .await;
                    }
                    7 => {
                        if DeskHubRuntime::allows_usp_sender(&hub.config, &hub.peer_policies, &id) {
                            task = Some(hub.peers.get_mut(&id).unwrap().relay_offers.begin(7));
                        }
                    }
                    8 => {
                        hub.finish_relayed_sender_offer(
                            &id,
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
                    }
                    9 => {
                        hub.handle_command(peer_policy(&other, Some(false))).await;
                    }
                    10 => {
                        cur_ag = !cur_ag;
                        hub.handle_command(HubCommand::SetAllowAgent { allow: cur_ag })
                            .await;
                    }
                    11 => {
                        next_gen += 1;
                        hub.handle_incoming_control(
                            &id,
                            conn,
                            ControlMessage::FocusEnter {
                                target: local_id.clone(),
                                entry_x_px: 50.0,
                                entry_y_px: 50.0,
                                generation: next_gen,
                            },
                        )
                        .await;
                    }
                    12 => {
                        hub.handle_command(HubCommand::ReleaseControlLease).await;
                    }
                    _ => unreachable!("unknown StreamPermission op {step_op}"),
                }
            }

            let actual_allowed =
                DeskHubRuntime::allows_usp_sender(&hub.config, &hub.peer_policies, &id);
            let actual_pending = hub
                .peers
                .get_mut(&id)
                .unwrap()
                .relay_offers
                .revoke()
                .is_some();
            let actual_lease = hub.controlling_peer.as_ref() == Some(&id);

            assert_eq!(
                u64::from(actual_allowed),
                exp_allowed,
                "DecoupledAccess mismatch on {ops:?}"
            );
            assert_eq!(
                u64::from(actual_pending),
                exp_pending,
                "PreserveValid/pending mismatch on {ops:?}"
            );
            assert_eq!(
                u64::from(actual_lease),
                exp_lease,
                "LeaseRevokedWithPermission mismatch on {ops:?}"
            );
            assert_eq!(
                u64::from(started),
                exp_start,
                "ContinuousGrant/start mismatch on {ops:?}"
            );
            checked += 1;

            if seen.insert(dst) {
                queue.push_back((dst, ops));
            }
            tokio::task::yield_now().await;
        }
    }
    assert_eq!(checked, total, "BFS missed extended StreamPermission edges");
    checked
}

#[allow(clippy::too_many_lines)]
async fn replay_extended_sender_revocation(
    fixture: &mut Fixture,
    table_path: &std::path::Path,
) -> usize {
    type RevState = [u64; 6]; // [stage, revoked, allowed, closed, lease_held, agent_auto]
    type RevEdge = [u64; 11]; // [src[6], op, closed', submit, exited, lease_held']

    let rows = std::fs::read_to_string(table_path).unwrap();
    let mut edges_by_src: HashMap<RevState, Vec<RevEdge>> = HashMap::new();
    let mut total = 0usize;
    for line in rows.lines() {
        let row: RevEdge = line
            .split(',')
            .map(|v| v.parse().unwrap())
            .collect::<Vec<u64>>()
            .try_into()
            .unwrap();
        let src: RevState = row[..6].try_into().unwrap();
        edges_by_src.entry(src).or_default().push(row);
        total += 1;
    }
    assert!(total > 0, "empty SenderRevocation extended table");

    let init: RevState = [0, 0, 1, 0, 1, 1];
    let mut queue: VecDeque<(RevState, Vec<u64>)> = VecDeque::from([(init, Vec::new())]);
    let mut seen: HashSet<RevState> = HashSet::from([init]);
    let mut checked = 0usize;

    while let Some((state, prefix)) = queue.pop_front() {
        let Some(outgoing) = edges_by_src.get(&state) else {
            continue;
        };
        for &row in outgoing {
            let [
                stage,
                revoked,
                allowed,
                _closed,
                _lease,
                ag,
                op,
                exp_closed,
                exp_submit,
                exp_exited,
                exp_lease,
            ] = row;
            let next_stage = if op == 6 {
                4
            } else if exp_submit == 1 {
                op
            } else if (1..=3).contains(&op) {
                5
            } else {
                stage
            };
            let next_revoked = u64::from(revoked == 1 || op == 4);
            let next_allowed = if op == 4 {
                0
            } else {
                u64::from(allowed == 1 || op == 5)
            };
            let next_ag = if op == 7 { 1 - ag } else { ag };
            let dst: RevState = [
                next_stage,
                next_revoked,
                next_allowed,
                exp_closed,
                exp_lease,
                next_ag,
            ];

            let mut ops = prefix.clone();
            ops.push(op);

            // 1. Drive real DeskHubRuntime: live outgoing USP sender + held control lease +
            //    independent `allow_agent` (op 7) & other-peer revocation (op 8).
            let [id, other] = fixture.ids.clone();
            let hub = &mut fixture.hub;
            let local_id = hub.local_device.id.clone();
            hub.release_control_lease();
            hub.usp_streams.shutdown_all();
            hub.peer_policies.clear();
            hub.host_disconnect_cooldown.clear();
            for peer in hub.peers.values_mut() {
                peer.entry_warp = EntryWarpTracker::default();
                peer.relay_offers = crate::usp_stream::RelayOffers::default();
            }
            hub.handle_command(HubCommand::SetAllowRemoteAccess { allow: Some(true) })
                .await;
            hub.handle_command(HubCommand::SetAllowAgent { allow: true })
                .await;
            let conn = hub.peers[&id].conn_gen;
            hub.handle_incoming_control(
                &id,
                conn,
                ControlMessage::FocusEnter {
                    target: local_id,
                    entry_x_px: 80.0,
                    entry_y_px: 80.0,
                    generation: 1,
                },
            )
            .await;
            let setup = hub.peers.get_mut(&id).unwrap().relay_offers.begin(7);
            hub.finish_relayed_sender_offer(
                &id,
                conn,
                setup,
                0,
                crate::usp_stream::revocation::offer_bytes(),
                None,
                None,
                None,
            );
            assert_eq!(hub.controlling_peer.as_ref(), Some(&id));
            assert_eq!(
                hub.usp_streams.active_outgoing_viewers(),
                [(id.clone(), false)]
            );

            let mut cur_ag = true;
            for &step_op in &ops {
                match step_op {
                    1..=3 => {}
                    4 => {
                        hub.handle_command(HubCommand::SetAllowRemoteAccess { allow: Some(false) })
                            .await;
                    }
                    5 => {
                        hub.handle_command(HubCommand::SetAllowRemoteAccess { allow: Some(true) })
                            .await;
                    }
                    6 => {
                        hub.usp_streams.shutdown_all();
                    }
                    7 => {
                        cur_ag = !cur_ag;
                        hub.handle_command(HubCommand::SetAllowAgent { allow: cur_ag })
                            .await;
                    }
                    8 => {
                        hub.handle_command(peer_policy(&other, Some(false))).await;
                    }
                    _ => unreachable!("unknown SenderRevocation op {step_op}"),
                }
            }

            let actual_lease = hub.controlling_peer.as_ref() == Some(&id);
            let actual_sender_live = !hub.usp_streams.active_outgoing_viewers().is_empty();
            assert_eq!(
                u64::from(actual_lease),
                exp_lease,
                "LeaseClearedOnRevoke mismatch on {ops:?}"
            );
            assert_eq!(
                actual_sender_live,
                exp_closed == 0 && exp_exited == 0,
                "OtherPeerIsolated / sender liveness mismatch on {ops:?}"
            );
            hub.usp_streams.shutdown_all();
            let deadline = Instant::now() + Duration::from_secs(3);
            while hub.usp_streams.active_worker_count() != 0 {
                assert!(
                    Instant::now() < deadline,
                    "SenderRevocation::Recovery timed out waiting for worker exit on {ops:?}"
                );
                std::thread::yield_now();
            }

            // 2. Project ops 1..=6 through the real `WorkerStop` / `guard_transport` /
            //    `guard_control` / `WorkerCountGuard` replay whenever a worker-gate op exists.
            let mut proj_path = 0u64;
            let mut proj_closed = false;
            let mut proj_last_submit = false;
            for &step_op in &ops {
                if step_op <= 6 {
                    proj_path = proj_path * 10 + step_op;
                    proj_last_submit = (1..=3).contains(&step_op) && !proj_closed;
                    if step_op == 4 {
                        proj_closed = true;
                    }
                }
            }
            if proj_path > 0 {
                if op <= 6 {
                    assert_eq!(u64::from(proj_last_submit), exp_submit, "{ops:?}");
                }
                crate::usp_stream::revocation::worker_path([
                    proj_path,
                    exp_closed,
                    u64::from(proj_last_submit),
                    exp_exited,
                ]);
            }

            checked += 1;
            if seen.insert(dst) {
                queue.push_back((dst, ops));
            }
            tokio::task::yield_now().await;
        }
    }
    assert_eq!(checked, total, "BFS missed extended SenderRevocation edges");
    checked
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

        let ext_path = dir.join(format!("{model}-extended.txt"));
        if ext_path.is_file() {
            let ext_checked = if model == "StreamPermission" {
                replay_extended_stream_permission(&mut fixture, &ext_path).await
            } else {
                replay_extended_sender_revocation(&mut fixture, &ext_path).await
            };
            println!("Checked {ext_checked} TLC cases for {model} (extended)");
        }
    }
}
