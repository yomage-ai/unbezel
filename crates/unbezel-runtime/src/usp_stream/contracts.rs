//! Phase 4 checks use the production queues, control decisions and viewer manager.
use super::*;
use std::path::PathBuf;
use unbezel_stream_transport::InMemoryQuicDatagramPair;

#[test]
fn stale_reader_cannot_take_the_first_packet() {
    stale_read(false);
}

#[test]
fn stale_timed_reader_cannot_take_the_first_packet() {
    stale_read(true);
}

fn stale_read(timed: bool) {
    let inbox = PeerQuicMediaInbox::new();
    let old = inbox.activate();
    let current = inbox.activate();
    inbox.push(Bytes::from_static(b"first"));
    let result = if timed {
        inbox.pop_timeout(old, Duration::ZERO)
    } else {
        inbox.try_pop(old)
    };
    assert!(matches!(result, Err(TransportError::Closed)), "{result:?}");
    inbox.deactivate(old);
    assert_eq!(inbox.try_pop(current).unwrap().unwrap(), b"first"[..]);
}

#[test]
fn superseded_relay_completion_cannot_replace_new_sender() {
    let mut offers = RelayOffers::default();
    let first = offers.begin(1);
    let second = offers.begin(2);
    assert!(offers.complete(second));
    assert!(!offers.complete(first));
}

#[test]
fn unrelated_stops_cannot_resurrect_cancelled_relay() {
    let mut offers = RelayOffers::default();
    let first = offers.begin(1);
    offers.cancel(1);
    for other in 3..=18 {
        offers.cancel(other);
    }
    assert!(!offers.complete(first));
}

#[test]
fn failed_fallback_announcement_must_abort_negotiation() {
    let result = announce_quic_fallback(1, |_| Err("queue full".into()));
    assert!(result.is_err());
}

fn transport() -> Arc<dyn MediaDatagramTransport> {
    let (end, _) = InMemoryQuicDatagramPair::connected(8, 1200);
    Arc::new(QuicDatagramFallback::new(
        end,
        QuicDatagramConfig {
            pool_capacity: 8,
            pool_buf_size: 1500,
        },
        None,
    ))
}

fn viewer() -> UspStreamManager {
    let (tx, _) = mpsc::unbounded_channel();
    let mut mgr = UspStreamManager::new(tx);
    mgr.next_session_id = 1;
    mgr.set_use_null_audio_sink(true);
    mgr
}

fn offer(
    mgr: &mut UspStreamManager,
) -> (PreparedRemoteOffer, oneshot::Receiver<Result<u64, String>>) {
    let (reply, rx) = oneshot::channel();
    let prepared = mgr
        .start_remote_offer_with_transport(
            RemoteOfferParams {
                viewer_id: DeviceId::new("viewer"),
                target_peer: DeviceId::new("sender"),
                target_display: DisplaySpec::from_diagonal_inches(320, 180, 14.0, 1.0),
                target_monitors: vec![],
                target_is_phone: false,
                remote_addr: SocketAddr::from((Ipv4Addr::LOCALHOST, 54000)),
                remote_cert_fp: PeerFingerprint([0x77; 32]),
                initial_rtt_us: 1500,
                request: UspStreamRequest {
                    mode: StreamMode::SharpDesktop,
                    ..Default::default()
                },
                speculative_prewarm: false,
                reply,
            },
            UdpBindPolicy::QuicFallbackOnly,
            Some(transport()),
        )
        .unwrap();
    (prepared, rx)
}

fn accept_bytes(prepared: &PreparedRemoteOffer) -> Vec<u8> {
    let wire: WireStreamOfferPayload = decode_frame(&prepared.offer_bytes).unwrap();
    let accept = negotiate_stream_accept(&wire.offer, &local_usp_capabilities(), 0);
    assert!(accept.accepted);
    encode_frame(&WireStreamAcceptPayload {
        accept,
        logical_width: 320,
        logical_height: 180,
        hardware_accelerated: false,
    })
    .unwrap()
}

#[test]
fn duplicate_accept_does_not_request_stop_for_the_live_viewer() {
    let mut mgr = viewer();
    let peer = DeviceId::new("sender");
    let (prepared, mut reply) = offer(&mut mgr);
    let bytes = accept_bytes(&prepared);
    let sid = prepared.session_id;
    assert!(mgr.handle_incoming_accept(&peer, sid, 0, &bytes).unwrap());
    assert_eq!(reply.try_recv().unwrap(), Ok(sid));
    let stop = Arc::clone(&mgr.active_viewers.get(&sid).unwrap().worker.stop);
    assert!(
        mgr.handle_incoming_accept(&peer, sid, 0, &bytes).unwrap(),
        "Ok(false) makes the hub send StreamStop for the running session"
    );
    assert!(Arc::ptr_eq(
        &stop,
        &mgr.active_viewers.get(&sid).unwrap().worker.stop
    ));
    mgr.shutdown_all();
    assert_eq!(mgr.active_worker_count(), 0);
}

#[test]
fn wait_and_reactivate_are_serialized_even_with_an_old_reader() {
    let inbox = PeerQuicMediaInbox::new();
    let old = inbox.activate();
    let reader = inbox.clone();
    let (tx, rx) = std::sync::mpsc::channel();
    let task = std::thread::spawn(move || {
        tx.send(()).unwrap();
        reader.pop_timeout(old, Duration::from_secs(3))
    });
    rx.recv_timeout(Duration::from_secs(3)).unwrap();
    let new = inbox.activate();
    inbox.push(Bytes::from_static(b"next"));
    assert!(matches!(task.join().unwrap(), Err(TransportError::Closed)));
    assert_eq!(inbox.try_pop(new).unwrap().unwrap(), b"next"[..]);
}

#[test]
fn relay_setup_is_single_use_even_when_wire_id_is_repeated() {
    let mut offers = RelayOffers::default();
    let old = offers.begin(77);
    let new = offers.begin(77);
    assert!(!offers.complete(old));
    assert!(offers.complete(new));
    assert!(!offers.complete(new));
}

#[test]
fn wrong_peer_cannot_complete_or_cancel_an_offer_with_the_same_id() {
    let mut mgr = viewer();
    let (prep, mut reply) = offer(&mut mgr);
    let wrong = DeviceId::new("other");
    let sid = prep.session_id;
    assert!(
        !mgr.handle_incoming_accept(&wrong, sid, 0, &accept_bytes(&prep))
            .unwrap()
    );
    assert!(!mgr.handle_incoming_rejected(&wrong, sid, "late".into()));
    mgr.handle_incoming_stop(&wrong, sid, None);
    mgr.stop_all_for_peer(&wrong, "disconnect");
    assert_eq!(reply.try_recv(), Err(oneshot::error::TryRecvError::Empty));
    assert_eq!(
        mgr.pending_viewers
            .get(&DeviceId::new("sender"))
            .unwrap()
            .session_id,
        sid
    );
    mgr.shutdown_all();
    assert!(reply.try_recv().unwrap().is_err());
}

#[test]
fn full_inbox_discards_only_the_oldest_and_close_is_permanent() {
    let inbox = PeerQuicMediaInbox::new();
    let current = inbox.activate();
    inbox.push(Bytes::from_static(b"evict"));
    for _ in 0..PEER_QUIC_MEDIA_QUEUE_CAPACITY {
        inbox.push(Bytes::from_static(b"current"));
    }
    for _ in 0..PEER_QUIC_MEDIA_QUEUE_CAPACITY {
        assert_eq!(inbox.try_pop(current).unwrap().unwrap(), b"current"[..]);
    }
    assert!(inbox.try_pop(current).unwrap().is_none());
    inbox.close_permanently();
    let next = inbox.activate();
    inbox.push(Bytes::from_static(b"never"));
    assert!(matches!(inbox.try_pop(next), Err(TransportError::Closed)));
}

fn rows<const N: usize>(name: &str) -> Vec<[u64; N]> {
    let dir = PathBuf::from(std::env::var_os("USP_SESSION_DIR").unwrap());
    std::fs::read_to_string(dir.join(format!("{name}.txt")))
        .unwrap()
        .lines()
        .map(|line| {
            line.split(',')
                .map(|v| v.parse().unwrap())
                .collect::<Vec<_>>()
                .try_into()
                .unwrap()
        })
        .collect()
}

fn inbox_step(row: [u64; 11]) {
    let [
        epoch,
        active,
        closed,
        count,
        op,
        reader,
        next,
        live,
        permanent,
        remaining,
        result,
    ] = row;
    let inbox = PeerQuicMediaInbox::new();
    for _ in 0..epoch {
        inbox.activate();
    }
    if closed != 0 {
        inbox.close_permanently();
    } else if active == 0 {
        inbox.deactivate(epoch);
    }
    for _ in 0..count {
        inbox.push(Bytes::from_static(b"oldest"));
    }
    let mut read = Ok(None);
    match op {
        1 => assert_eq!(inbox.activate(), next),
        2 => inbox.push(Bytes::from_static(b"tail")),
        3 => inbox.deactivate(reader),
        4 => read = inbox.try_pop(reader),
        5 => read = inbox.pop_timeout(reader, Duration::ZERO),
        6 => inbox.close_permanently(),
        _ => unreachable!(),
    }
    let code = match read {
        Ok(None) => 0,
        Err(TransportError::Closed) => 1,
        Ok(Some(bytes)) => {
            assert_eq!(bytes, b"oldest"[..]);
            2
        }
        Err(err) => panic!("{err}"),
    };
    let guard = inbox.state.lock().unwrap();
    assert_eq!(
        [
            guard.epoch,
            u64::from(guard.active),
            u64::from(guard.closed_permanently),
            guard.queue.len() as u64,
            code
        ],
        [next, live, permanent, remaining, result],
        "{row:?}"
    );
}

fn relay_path([path, owner, start]: [u64; 3]) {
    let mut offers = RelayOffers::default();
    let mut tickets = Vec::new();
    let mut started = false;
    for digit in format!("{path:x}").chars() {
        let op = digit.to_digit(16).unwrap();
        started = false;
        match op {
            1 => tickets.push(offers.begin(tickets.len() as u64 + 1)),
            2 | 3 => offers.cancel(u64::from(op - 1)),
            4 => {
                for id in 3..=18 {
                    offers.cancel(id);
                }
            }
            5..=10 => {
                let ticket = tickets[((op - 5) % 2) as usize];
                if offers.complete(ticket) {
                    started = op <= 6
                        || announce_quic_fallback(ticket.session_id, |msg| {
                            let ControlMessage::TableSyncRequest { circle_id } = msg else {
                                panic!()
                            };
                            assert_eq!(
                                circle_id,
                                format!("{USP_RELAY_QUIC_FALLBACK_PREFIX}{}", ticket.session_id)
                            );
                            if op >= 9 {
                                Err("queue full".into())
                            } else {
                                Ok(())
                            }
                        })
                        .is_ok();
                }
            }
            11 => offers = RelayOffers::default(),
            _ => unreachable!(),
        }
    }
    assert_eq!(
        offers.pending.map_or(0, |t| t.session_id),
        owner,
        "{path:x}"
    );
    assert_eq!(u64::from(started), start, "{path:x}");
}

// Build a shortest witness to each source state from TLC's own edges. Each
// replay starts with a fresh viewer, including real replies and receiver threads.
type Edge = [u64; 13];
fn session_paths(edges: &[Edge]) {
    let mut queue = VecDeque::from([([0; 5], Vec::<Edge>::new())]);
    let mut seen = std::collections::HashSet::from([[0; 5]]);
    let mut checked = 0;
    while let Some((state, prefix)) = queue.pop_front() {
        for &edge in edges.iter().filter(|row| row[..5] == state) {
            let mut path = prefix.clone();
            path.push(edge);
            session_path(&path);
            checked += 1;
            let next = [
                edge[0] + u64::from(edge[5] == 1),
                edge[7],
                edge[8],
                edge[9],
                edge[10],
            ];
            if seen.insert(next) {
                queue.push_back((next, path));
            }
        }
    }
    assert_eq!(checked, edges.len());
}

fn await_workers(mgr: &UspStreamManager, expected: usize) {
    let deadline = Instant::now() + Duration::from_secs(3);
    while mgr.active_worker_count() != expected {
        assert!(
            Instant::now() < deadline,
            "worker count did not reach {expected}"
        );
        std::thread::sleep(Duration::from_millis(1));
    }
}

fn check_viewer(
    mgr: &UspStreamManager,
    peer: &DeviceId,
    p: u64,
    a: u64,
    backup: u64,
    fallback: Option<&Arc<dyn MediaDatagramTransport>>,
) {
    assert_eq!(mgr.pending_viewers.get(peer).map_or(0, |v| v.session_id), p);
    assert_eq!(
        mgr.active_viewers
            .values()
            .find(|v| v.target.as_ref() == Some(peer))
            .map_or(0, |v| v.session_id),
        a
    );
    if let Some(v) = mgr.pending_viewers.get(peer) {
        assert_eq!(v.quic_backup.is_some(), backup != 0);
        assert_eq!(
            Arc::ptr_eq(v.quic_fallback.as_ref().unwrap(), fallback.unwrap()),
            backup == 0
        );
    }
}

fn session_path(path: &[Edge]) {
    let mut mgr = viewer();
    let peer = DeviceId::new("sender");
    let mut reply = None;
    let mut accept = Vec::new();
    let mut retiring = 0;
    let mut fallback = None;
    for &edge in path {
        let [
            _,
            pending,
            active,
            _,
            _,
            op,
            id,
            p,
            a,
            backup,
            retired,
            answer,
            stop,
        ] = edge;
        let old_stop = mgr
            .active_viewers
            .values()
            .find(|v| v.target.as_ref() == Some(&peer))
            .map(|v| Arc::clone(&v.worker.stop));
        let mut next_reply = None;
        let mut remote_stop = None;
        match op {
            1 => {
                let (prep, rx) = offer(&mut mgr);
                // Distinct in-memory transports stand in for UBR3 and its QUIC backup.
                let quic = transport();
                mgr.pending_viewers.get_mut(&peer).unwrap().quic_backup = Some(quic.clone());
                fallback = Some(quic);
                next_reply = Some(rx);
                accept = accept_bytes(&prep);
                remote_stop = prep.prev_remote_stop;
            }
            2 => {
                if !mgr.handle_incoming_accept(&peer, id, 0, &accept).unwrap() {
                    remote_stop = Some((peer.clone(), id));
                }
            }
            3 => assert_eq!(
                mgr.handle_incoming_rejected(&peer, id, "reject".into()),
                pending == id
            ),
            4 => mgr.handle_incoming_stop(&peer, id, None),
            5 => remote_stop = mgr.stop_viewer_stream(Some(id), "cancel").pop(),
            6 => mgr.switch_pending_viewer_to_quic_backup(&peer, id),
            7 => {
                let deadline = mgr.pending_viewers.get(&peer).unwrap().deadline;
                remote_stop = mgr.sweep_expired_offers(deadline).pop();
            }
            8 => mgr.stop_all_for_peer(&peer, "disconnect"),
            9 => mgr.abort_pending_offer(pending, "queue full".into()),
            10 => {
                await_workers(&mgr, usize::from(active != 0));
                retiring = 0;
            }
            _ => unreachable!(),
        }
        assert_eq!(
            remote_stop,
            (stop != 0).then(|| (peer.clone(), stop)),
            "{path:?}"
        );
        if let Some(flag) = old_stop {
            let stopped = flag.stopped();
            assert_eq!(stopped, active != a, "{path:?}");
            retiring += u64::from(stopped);
        }
        assert_eq!(retiring, retired);
        check_viewer(&mgr, &peer, p, a, backup, fallback.as_ref());
        if answer != 0 {
            let mut rx: oneshot::Receiver<Result<u64, String>> = reply.take().unwrap();
            let result = rx
                .try_recv()
                .expect("resolved request must receive a reply");
            assert_eq!(result.ok(), (answer == 2).then_some(pending));
        }
        if let Some(rx) = next_reply {
            assert!(reply.replace(rx).is_none());
        }
        if let Some(rx) = reply.as_mut() {
            assert_eq!(rx.try_recv(), Err(oneshot::error::TryRecvError::Empty));
        }
    }
    mgr.shutdown_all();
    if let Some(mut rx) = reply {
        assert!(rx.try_recv().unwrap().is_err());
    }
    await_workers(&mgr, 0);
}

#[test]
#[ignore = "requires TLC tables from scripts/verify-usp.py"]
fn tlc_session_transitions() {
    let inbox = rows("MediaInbox");
    for &row in &inbox {
        inbox_step(row);
    }
    println!("Checked {} TLC cases for MediaInbox", inbox.len());
    let relay = rows("RelayOffer");
    for &row in &relay {
        relay_path(row);
    }
    println!("Checked {} TLC cases for RelayOffer", relay.len());
    let sessions = rows("Session");
    session_paths(&sessions);
    println!("Checked {} TLC cases for Session", sessions.len());
}

fn offer_for_peer(
    mgr: &mut UspStreamManager,
    peer_id: &str,
    display_index: u32,
) -> (PreparedRemoteOffer, oneshot::Receiver<Result<u64, String>>) {
    let (reply, rx) = oneshot::channel();
    let prepared = mgr
        .start_remote_offer_with_transport(
            RemoteOfferParams {
                viewer_id: DeviceId::new("viewer"),
                target_peer: DeviceId::new(peer_id),
                target_display: DisplaySpec::from_diagonal_inches(320, 180, 14.0, 1.0),
                target_monitors: vec![],
                target_is_phone: false,
                remote_addr: SocketAddr::from((Ipv4Addr::LOCALHOST, 54000)),
                remote_cert_fp: PeerFingerprint([0x77; 32]),
                initial_rtt_us: 1500,
                request: UspStreamRequest {
                    mode: StreamMode::SharpDesktop,
                    display_index,
                    ..Default::default()
                },
                speculative_prewarm: false,
                reply,
            },
            UdpBindPolicy::QuicFallbackOnly,
            Some(transport()),
        )
        .unwrap();
    (prepared, rx)
}

#[test]
fn concurrent_viewers_isolate_replace_mute_keep_warm_stop_and_disconnect() {
    let mut mgr = viewer();
    let peer_c = DeviceId::new("peer-c");
    let peer_d = DeviceId::new("peer-d");

    // 1. Concurrent offers for distinct peers C and D must NOT stop each other.
    let (prep_c1, mut rx_c1) = offer_for_peer(&mut mgr, "peer-c", 0);
    assert!(prep_c1.prev_remote_stop.is_none());
    let (prep_d, mut rx_d) = offer_for_peer(&mut mgr, "peer-d", 0);
    assert!(
        prep_d.prev_remote_stop.is_none(),
        "starting Peer D must not stop Peer C's pending offer"
    );
    assert_eq!(mgr.pending_viewers.len(), 2);

    // Accept both -> two concurrent active viewers.
    let sid_c1 = prep_c1.session_id;
    let sid_d = prep_d.session_id;
    assert!(
        mgr.handle_incoming_accept(&peer_c, sid_c1, 0, &accept_bytes(&prep_c1))
            .unwrap()
    );
    assert!(
        mgr.handle_incoming_accept(&peer_d, sid_d, 0, &accept_bytes(&prep_d))
            .unwrap()
    );
    assert_eq!(rx_c1.try_recv().unwrap(), Ok(sid_c1));
    assert_eq!(rx_d.try_recv().unwrap(), Ok(sid_d));
    assert_eq!(mgr.active_viewers.len(), 2);
    await_workers(&mgr, 2);

    // 2. Starting a new stream for the SAME peer C (e.g. display_index switch) replaces ONLY C.
    let stop_d = Arc::clone(&mgr.active_viewers.get(&sid_d).unwrap().worker.stop);
    let (prep_c2, mut rx_c2) = offer_for_peer(&mut mgr, "peer-c", 1);
    assert_eq!(prep_c2.prev_remote_stop, Some((peer_c.clone(), sid_c1)));
    assert!(!stop_d.stopped(), "replacing Peer C must never stop Peer D");
    assert!(mgr.active_viewers.contains_key(&sid_d));
    let sid_c2 = prep_c2.session_id;
    assert!(
        mgr.handle_incoming_accept(&peer_c, sid_c2, 0, &accept_bytes(&prep_c2))
            .unwrap()
    );
    assert_eq!(rx_c2.try_recv().unwrap(), Ok(sid_c2));
    await_workers(&mgr, 2);

    // 3. Per-session audio muting targets ONLY the requested session.
    assert!(mgr.set_viewer_audio_muted(Some(sid_c2), true));
    assert_eq!(mgr.viewer_audio_muted(sid_c2), Some(true));
    assert_eq!(mgr.viewer_audio_muted(sid_d), Some(false));
    assert!(mgr.set_viewer_audio_muted(None, true));
    assert_eq!(mgr.viewer_audio_muted(sid_c2), Some(true));
    assert_eq!(mgr.viewer_audio_muted(sid_d), Some(true));
    assert!(mgr.set_viewer_audio_muted(Some(sid_d), false));
    assert_eq!(mgr.viewer_audio_muted(sid_c2), Some(true));
    assert_eq!(mgr.viewer_audio_muted(sid_d), Some(false));

    // 4. Parking/expiring keep-warm on C stops ONLY C, never D.
    let t0 = Instant::now();
    assert!(mgr.park_viewer_stream_keep_warm(sid_c2, 50, t0));
    assert!(
        mgr.sweep_expired_keep_warms(t0 + Duration::from_millis(20))
            .is_empty()
    );
    let expired = mgr.sweep_expired_keep_warms(t0 + Duration::from_millis(60));
    assert_eq!(expired, vec![(peer_c.clone(), sid_c2)]);
    assert!(!mgr.active_viewers.contains_key(&sid_c2));
    assert!(mgr.active_viewers.contains_key(&sid_d));
    assert!(!stop_d.stopped());
    await_workers(&mgr, 1);

    // 5. Re-open C, then disconnect ONLY C -> D survives; stop_viewer_stream(None) stops all.
    let (prep_c3, mut rx_c3) = offer_for_peer(&mut mgr, "peer-c", 0);
    assert!(prep_c3.prev_remote_stop.is_none());
    let sid_c3 = prep_c3.session_id;
    assert!(
        mgr.handle_incoming_accept(&peer_c, sid_c3, 0, &accept_bytes(&prep_c3))
            .unwrap()
    );
    assert_eq!(rx_c3.try_recv().unwrap(), Ok(sid_c3));
    await_workers(&mgr, 2);

    mgr.stop_all_for_peer(&peer_c, "peer-c disconnected");
    assert!(!mgr.active_viewers.contains_key(&sid_c3));
    assert!(mgr.active_viewers.contains_key(&sid_d));
    assert!(!stop_d.stopped());
    await_workers(&mgr, 1);

    let (prep_c4, mut rx_c4) = offer_for_peer(&mut mgr, "peer-c", 0);
    let sid_c4 = prep_c4.session_id;
    assert!(
        mgr.handle_incoming_accept(&peer_c, sid_c4, 0, &accept_bytes(&prep_c4))
            .unwrap()
    );
    assert_eq!(rx_c4.try_recv().unwrap(), Ok(sid_c4));
    await_workers(&mgr, 2);

    let mut stopped_all = mgr.stop_viewer_stream(None, "stop all");
    stopped_all.sort_by_key(|(_, sid)| *sid);
    assert_eq!(stopped_all, vec![(peer_d, sid_d), (peer_c, sid_c4)]);
    assert!(mgr.active_viewers.is_empty());
    assert!(mgr.pending_viewers.is_empty());
    await_workers(&mgr, 0);
}

#[test]
fn per_session_viewer_presentation_isolates_concurrent_streams() {
    let sid_a = 900_001;
    let sid_b = 900_002;
    let pres_a = UspViewerPresentation::CpuScaled {
        width: 540,
        height: 1200,
    };
    let pres_a_handoff = UspViewerPresentation::CpuScaled {
        width: 1280,
        height: 720,
    };
    let pres_b = UspViewerPresentation::NativeGpuLayer;

    // Simulate a live receiver worker holding the shared per-session atomic Arc.
    let worker_slot_a = get_or_create_session_presentation_slot(sid_a);

    set_usp_viewer_presentation_for_session(sid_a, pres_a);
    set_usp_viewer_presentation_for_session(sid_b, pres_b);
    assert_eq!(usp_viewer_presentation_for_session(sid_a), Some(pres_a));
    assert_eq!(usp_viewer_presentation_for_session(sid_b), Some(pres_b));
    assert_eq!(
        unpack_viewer_presentation(worker_slot_a.load(Ordering::Acquire)),
        Some(pres_a)
    );

    // Public clear zeroes the live slot WITHOUT detaching the worker's Arc so keep-warm reopen
    // or Slide<->Window handoff updates remain visible to the already-running receiver worker!
    clear_usp_viewer_presentation_for_session(sid_a);
    assert_eq!(usp_viewer_presentation_for_session(sid_a), None);
    assert_eq!(worker_slot_a.load(Ordering::Acquire), 0);
    assert_eq!(usp_viewer_presentation_for_session(sid_b), Some(pres_b));

    set_usp_viewer_presentation_for_session(sid_a, pres_a_handoff);
    assert_eq!(
        unpack_viewer_presentation(worker_slot_a.load(Ordering::Acquire)),
        Some(pres_a_handoff),
        "re-setting presentation after clear must write through the same Arc polled by the live worker"
    );
    let slot_after_reopen = get_or_create_session_presentation_slot(sid_a);
    assert!(Arc::ptr_eq(&worker_slot_a, &slot_after_reopen));

    // Final removal frees the map entry and zeroes the detached slot.
    remove_usp_viewer_presentation_slot(sid_a);
    assert_eq!(worker_slot_a.load(Ordering::Acquire), 0);
    let fresh_slot = get_or_create_session_presentation_slot(sid_a);
    assert!(!Arc::ptr_eq(&worker_slot_a, &fresh_slot));
    remove_usp_viewer_presentation_slot(sid_a);
    remove_usp_viewer_presentation_slot(sid_b);
    assert_eq!(usp_viewer_presentation_for_session(sid_b), None);
}

#[test]
fn stop_viewer_stream_for_target_isolates_peer_and_local_loopback() {
    let mut mgr = viewer();
    let peer_c = DeviceId::new("peer-c");
    let peer_d = DeviceId::new("peer-d");

    // Peer C is active; Peer D is still pending negotiation (no session_id known by caller yet).
    let (prep_c, mut rx_c) = offer_for_peer(&mut mgr, "peer-c", 0);
    let sid_c = prep_c.session_id;
    assert!(
        mgr.handle_incoming_accept(&peer_c, sid_c, 0, &accept_bytes(&prep_c))
            .unwrap()
    );
    assert_eq!(rx_c.try_recv().unwrap(), Ok(sid_c));
    let (prep_d, mut rx_d) = offer_for_peer(&mut mgr, "peer-d", 0);
    let sid_d = prep_d.session_id;
    await_workers(&mgr, 1);

    // Stopping Peer D by target cancels ONLY Peer D's pending offer; Peer C stays live!
    let stop_c = Arc::clone(&mgr.active_viewers.get(&sid_c).unwrap().worker.stop);
    let stopped_d = mgr.stop_viewer_stream_for_target(Some(&peer_d), "cancel peer d");
    assert_eq!(stopped_d, vec![(peer_d, sid_d)]);
    assert!(rx_d.try_recv().unwrap().is_err());
    assert!(mgr.pending_viewers.is_empty());
    assert!(mgr.active_viewers.contains_key(&sid_c));
    assert!(!stop_c.stopped());

    // Stopping target=None stops ONLY local loopback viewers, never remote Peer C!
    let stopped_local = mgr.stop_viewer_stream_for_target(None, "stop local");
    assert!(stopped_local.is_empty());
    assert!(mgr.active_viewers.contains_key(&sid_c));
    assert!(!stop_c.stopped());

    // Stopping Peer C by target tears down Peer C cleanly.
    let stopped_c = mgr.stop_viewer_stream_for_target(Some(&peer_c), "stop peer c");
    assert_eq!(stopped_c, vec![(peer_c, sid_c)]);
    assert!(stop_c.stopped());
    await_workers(&mgr, 0);
}
