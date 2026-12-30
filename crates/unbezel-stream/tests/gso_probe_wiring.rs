//! End-to-end integration tests verifying that `UspSender` wires inbound `FeedbackAck`
//! `(stream_id, highest_packet_seq, sack_bitmap)` into `MediaDatagramTransport::on_gso_sack_feedback`,
//! driving `GsoProbeController` cleanly from `Probing -> Confirmed` on healthy links and
//! `Probing -> Disabled` on silent GSO blackholes.

use std::{
    collections::VecDeque,
    fmt,
    net::SocketAddr,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use unbezel_stream::{
    HybridFrameView, HybridPixelFormat, ReceivedFrame, ReceiverConfig, SenderConfig, StreamMode,
    UspReceiver, UspSender,
};
use unbezel_stream_proto::{
    CodecMode, FEEDBACK_ACK_LEN, FeedbackAck, HEADER_LEN, PacketFlags, PacketHeader, PacketType,
    decode_header, encode_feedback_ack_into, encode_header_into,
};
use unbezel_stream_transport::{
    InMemoryQuicDatagramPair, MediaDatagramTransport, PacketBuf, PacketPool, QuicDatagramConfig,
    QuicDatagramFallback, ReceivedPacket, TelemetrySnapshot, TransportError, TransportKind,
    udp::{GSO_PROBE_MAX_SEGMENTS, GSO_PROBE_RETRY_COOLDOWN, GsoProbeController, GsoProbeState},
};

/// Test transport wrapping an in-memory datagram channel and driving a real `GsoProbeController`.
///
/// When `GsoProbeController` is eligible to send a probe batch (`ready_for_probe_at`), the first
/// `2..=4` media packets queued via `send_packet` are grouped into a probe batch; if
/// `silent_blackhole` is `true`, that probe batch is silently dropped while returning `Ok(())`
/// (exactly simulating a broken NIC/VPN/WFP GSO blackhole) while all subsequent single packets
/// continue to be forwarded normally to `UspReceiver`.
struct GsoProbeTestTransport {
    inner: QuicDatagramFallback<InMemoryQuicDatagramPair>,
    probe: GsoProbeController,
    silent_blackhole: AtomicBool,
    now: Mutex<Instant>,
    staged_probe: Mutex<VecDeque<(u8, u16, PacketBuf)>>,
    probe_batches_sent: AtomicUsize,
    single_packets_sent: AtomicUsize,
    sack_calls: Mutex<Vec<(u8, u16, u64)>>,
}

impl fmt::Debug for GsoProbeTestTransport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GsoProbeTestTransport")
            .field("probe_state", &self.probe.state())
            .field(
                "silent_blackhole",
                &self.silent_blackhole.load(Ordering::Relaxed),
            )
            .finish_non_exhaustive()
    }
}

impl GsoProbeTestTransport {
    fn new(
        endpoint: InMemoryQuicDatagramPair,
        initial_max_gso: usize,
        silent_blackhole: bool,
        start: Instant,
    ) -> Self {
        Self {
            inner: QuicDatagramFallback::new(endpoint, QuicDatagramConfig::default(), None),
            probe: GsoProbeController::new(initial_max_gso),
            silent_blackhole: AtomicBool::new(silent_blackhole),
            now: Mutex::new(start),
            staged_probe: Mutex::new(VecDeque::with_capacity(GSO_PROBE_MAX_SEGMENTS)),
            probe_batches_sent: AtomicUsize::new(0),
            single_packets_sent: AtomicUsize::new(0),
            sack_calls: Mutex::new(Vec::new()),
        }
    }

    fn advance_clock(&self, delta: Duration) {
        *self.now.lock().unwrap() += delta;
    }

    fn probe_state(&self) -> GsoProbeState {
        self.probe.state()
    }

    fn probe_batches_sent(&self) -> usize {
        self.probe_batches_sent.load(Ordering::Relaxed)
    }

    fn recorded_sacks(&self) -> Vec<(u8, u16, u64)> {
        self.sack_calls.lock().unwrap().clone()
    }

    fn flush_staged_probe(&self, now: Instant) -> Result<(), TransportError> {
        let mut staged = self.staged_probe.lock().unwrap();
        if staged.len() < 2 {
            while let Some((_, _, pkt)) = staged.pop_front() {
                self.single_packets_sent.fetch_add(1, Ordering::Relaxed);
                self.inner.send_packet(pkt)?;
            }
            return Ok(());
        }
        let stream_id = staged[0].0;
        let seqs: Vec<u16> = staged.iter().map(|(_, seq, _)| *seq).collect();
        let started = self.probe.try_begin_probe(stream_id, &seqs, now).is_some();
        if started {
            self.probe_batches_sent.fetch_add(1, Ordering::Relaxed);
            if self.silent_blackhole.load(Ordering::Relaxed) {
                // Silently drop all segments of the GSO probe batch while returning Ok(()).
                staged.clear();
                return Ok(());
            }
        }
        while let Some((_, _, pkt)) = staged.pop_front() {
            self.inner.send_packet(pkt)?;
        }
        Ok(())
    }
}

impl MediaDatagramTransport for GsoProbeTestTransport {
    fn kind(&self) -> TransportKind {
        TransportKind::RawUdp
    }

    fn pool(&self) -> &PacketPool {
        self.inner.pool()
    }

    fn max_datagram_payload(&self) -> usize {
        self.inner.max_datagram_payload()
    }

    fn active_mtu(&self) -> usize {
        self.inner.active_mtu()
    }

    fn send_packet(&self, packet: PacketBuf) -> Result<(), TransportError> {
        let now = *self.now.lock().unwrap();
        if self.probe.ready_for_probe_at(now)
            && let Ok(hdr) = decode_header(packet.as_slice())
            && hdr.packet_type.as_u8() <= 5
        {
            let should_flush = {
                let mut staged = self.staged_probe.lock().unwrap();
                let same_stream = staged
                    .front()
                    .is_none_or(|(sid, _, _)| *sid == hdr.stream_id);
                if same_stream && staged.len() < GSO_PROBE_MAX_SEGMENTS {
                    staged.push_back((hdr.stream_id, hdr.packet_seq, packet));
                    staged.len() == GSO_PROBE_MAX_SEGMENTS
                } else {
                    drop(staged);
                    self.flush_staged_probe(now)?;
                    self.single_packets_sent.fetch_add(1, Ordering::Relaxed);
                    return self.inner.send_packet(packet);
                }
            };
            if should_flush {
                self.flush_staged_probe(now)?;
            }
            return Ok(());
        }

        // Flush any singleton held in `staged_probe` before single-send forwarding.
        self.flush_staged_probe(now)?;
        self.single_packets_sent.fetch_add(1, Ordering::Relaxed);
        self.inner.send_packet(packet)
    }

    fn on_gso_sack_feedback(&self, stream_id: u8, highest_packet_seq: u16, sack_bitmap: u64) {
        self.sack_calls
            .lock()
            .unwrap()
            .push((stream_id, highest_packet_seq, sack_bitmap));
        let now = *self.now.lock().unwrap();
        self.probe
            .on_sack_feedback_at(stream_id, highest_packet_seq, sack_bitmap, now);
    }

    fn try_recv_packet(&self) -> Result<Option<ReceivedPacket>, TransportError> {
        self.inner.try_recv_packet()
    }

    fn recv_packet_timeout(
        &self,
        timeout: Duration,
    ) -> Result<Option<ReceivedPacket>, TransportError> {
        self.inner.recv_packet_timeout(timeout)
    }

    fn try_recv_batch(
        &self,
        out: &mut Vec<ReceivedPacket>,
        max: usize,
    ) -> Result<usize, TransportError> {
        self.inner.try_recv_batch(out, max)
    }

    fn telemetry(&self) -> TelemetrySnapshot {
        self.inner.telemetry()
    }

    fn shutdown(&self) {
        self.inner.shutdown();
    }
}

fn make_high_entropy_frame(width: u32, height: u32, seed: u64) -> Vec<u8> {
    let mut pixels = vec![0u8; (width * height * 4) as usize];
    let mut state = seed;
    for px in pixels.as_chunks_mut::<4>().0 {
        state = state
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        px.copy_from_slice(&[
            (state >> 56) as u8,
            (state >> 48) as u8,
            (state >> 40) as u8,
            255,
        ]);
    }
    pixels
}

#[test]
fn usp_sender_feedback_ack_promotes_gso_probe_end_to_end_and_filters_stream_id() {
    let stream_id = 5u8;
    let width = 320u32;
    let height = 240u32;
    let t0 = Instant::now();

    let (tx_ep, rx_ep) = InMemoryQuicDatagramPair::connected(1024, 1452);
    let tx_transport = Arc::new(GsoProbeTestTransport::new(tx_ep, 64, false, t0));
    let rx_transport = Arc::new(QuicDatagramFallback::new(
        rx_ep,
        QuicDatagramConfig::default(),
        None,
    ));

    let mut s_cfg = SenderConfig::new(width, height, 60, StreamMode::SharpDesktop);
    s_cfg.stream_id = stream_id;
    s_cfg.initial_mtu = 1452;
    let mut sender = UspSender::with_transport(
        s_cfg,
        Arc::clone(&tx_transport) as Arc<dyn MediaDatagramTransport>,
        None,
        None,
    )
    .unwrap();

    let mut r_cfg = ReceiverConfig::new(width, height, 60, StreamMode::SharpDesktop);
    r_cfg.stream_id = stream_id;
    r_cfg.max_symbol_bytes = 1452;
    let mut receiver = UspReceiver::with_transport(
        r_cfg,
        Arc::clone(&rx_transport) as Arc<dyn MediaDatagramTransport>,
        None,
    )
    .unwrap();

    assert_eq!(tx_transport.probe_state(), GsoProbeState::Probing);

    // Send a multi-packet high-entropy keyframe (> 4 packets) so a 4-segment GSO probe launches.
    let frame1 = make_high_entropy_frame(width, height, 0x1111_2222_3333_4444);
    let view1 = HybridFrameView::new(&frame1, width, height, HybridPixelFormat::Bgra8).unwrap();
    let rep1 = sender.send_desktop_frame(view1, &[], 1_000).unwrap();
    assert!(
        rep1.packets_sent >= 8,
        "keyframe should span >= 8 packets to exercise probe + single tail; got {}",
        rep1.packets_sent
    );
    assert_eq!(tx_transport.probe_batches_sent(), 1);
    assert_eq!(tx_transport.probe_state(), GsoProbeState::Probing);

    // Inject a forged FeedbackAck carrying a DIFFERENT stream_id (2 != 5) before receiver drains.
    let wrong_ack = FeedbackAck {
        highest_packet_seq: 100,
        sack_bitmap: u64::MAX,
        ..FeedbackAck::default()
    };
    let mut wrong_pkt = rx_transport.pool().try_acquire().unwrap();
    let wrong_hdr = PacketHeader::new(
        PacketType::FeedbackAck,
        PacketFlags::EMPTY,
        2, // mismatched stream_id
        0,
        0,
        CodecMode::RawControl,
        1,
        1,
        0,
        1,
        0,
        1_000,
    );
    encode_header_into(&wrong_hdr, wrong_pkt.as_full_mut()).unwrap();
    encode_feedback_ack_into(
        &wrong_ack,
        &mut wrong_pkt.as_full_mut()[HEADER_LEN..HEADER_LEN + FEEDBACK_ACK_LEN],
    )
    .unwrap();
    wrong_pkt.set_len(HEADER_LEN + FEEDBACK_ACK_LEN);
    rx_transport.send_packet(wrong_pkt).unwrap();

    // Sender polls wrong-stream FeedbackAck: must ignore it completely.
    assert_eq!(sender.poll_feedback().unwrap(), 0);
    assert!(tx_transport.recorded_sacks().is_empty());
    assert_eq!(tx_transport.probe_state(), GsoProbeState::Probing);

    // Receiver ingests all media packets and emits a real wire FeedbackAck with hdr.stream_id == 5.
    let mut completed = false;
    for _ in 0..8 {
        if let Some(ReceivedFrame::Desktop { .. }) = receiver.poll_frame(Duration::ZERO).unwrap() {
            completed = true;
            break;
        }
    }
    assert!(completed, "receiver must complete the desktop keyframe");

    // Sender polls real FeedbackAck -> forwards `(stream_id=5, high, sack)` -> Confirmed!
    tx_transport.advance_clock(Duration::from_millis(5));
    let processed = sender.poll_feedback().unwrap();
    assert!(
        processed >= 1,
        "sender must process real FeedbackAck from receiver"
    );
    assert_eq!(
        tx_transport.probe_state(),
        GsoProbeState::Confirmed,
        "real UspReceiver FeedbackAck must promote GsoProbeController to Confirmed"
    );
    let sacks = tx_transport.recorded_sacks();
    assert!(!sacks.is_empty());
    assert!(
        sacks.iter().all(|(sid, _, _)| *sid == stream_id),
        "every forwarded SACK must carry exact media stream_id={stream_id}"
    );
}

#[test]
fn usp_sender_feedback_ack_disables_gso_probe_on_silent_blackhole_end_to_end() {
    let stream_id = 3u8;
    let width = 320u32;
    let height = 240u32;
    let t0 = Instant::now();

    let (tx_ep, rx_ep) = InMemoryQuicDatagramPair::connected(2048, 1452);
    let tx_transport = Arc::new(GsoProbeTestTransport::new(tx_ep, 64, true, t0));
    let rx_transport = Arc::new(QuicDatagramFallback::new(
        rx_ep,
        QuicDatagramConfig::default(),
        None,
    ));

    let mut s_cfg = SenderConfig::new(width, height, 60, StreamMode::SharpDesktop);
    s_cfg.stream_id = stream_id;
    s_cfg.initial_mtu = 1452;
    let mut sender = UspSender::with_transport(
        s_cfg,
        Arc::clone(&tx_transport) as Arc<dyn MediaDatagramTransport>,
        None,
        None,
    )
    .unwrap();

    let mut r_cfg = ReceiverConfig::new(width, height, 60, StreamMode::SharpDesktop);
    r_cfg.stream_id = stream_id;
    r_cfg.max_symbol_bytes = 1452;
    let mut receiver = UspReceiver::with_transport(
        r_cfg,
        Arc::clone(&rx_transport) as Arc<dyn MediaDatagramTransport>,
        None,
    )
    .unwrap();

    // Attempt 1: send a large keyframe (> 12 packets). First 4 packets are silently dropped by GSO,
    // remaining packets arrive via single sends -> receiver sends FeedbackAck past max_probe_seq + 8.
    let frame1 = make_high_entropy_frame(width, height, 0xAAAA_BBBB_CCCC_DDDD);
    let view1 = HybridFrameView::new(&frame1, width, height, HybridPixelFormat::Bgra8).unwrap();
    let rep1 = sender.send_desktop_frame(view1, &[], 10_000).unwrap();
    assert!(rep1.packets_sent >= 12);
    assert_eq!(tx_transport.probe_batches_sent(), 1);

    // Receiver ingests the single-sent packets that survived the GSO blackhole and emits FeedbackAck.
    let _ = receiver.poll_frame(Duration::ZERO).unwrap();
    receiver.send_feedback_ack().unwrap();

    tx_transport.advance_clock(Duration::from_millis(5));
    assert!(sender.poll_feedback().unwrap() >= 1);
    assert_eq!(
        tx_transport.probe_state(),
        GsoProbeState::Probing,
        "Attempt 1 silent blackhole must enter retry cooldown before disabling"
    );

    // Advance past 250ms retry cooldown and send Attempt 2 frame (also blackholed on its 4-seg probe).
    tx_transport.advance_clock(GSO_PROBE_RETRY_COOLDOWN);
    sender.request_keyframe();
    let frame2 = make_high_entropy_frame(width, height, 0x5555_6666_7777_8888);
    let view2 = HybridFrameView::new(&frame2, width, height, HybridPixelFormat::Bgra8).unwrap();
    let rep2 = sender.send_desktop_frame(view2, &[], 300_000).unwrap();
    assert!(rep2.packets_sent >= 12);
    assert_eq!(tx_transport.probe_batches_sent(), 2);

    let _ = receiver.poll_frame(Duration::ZERO).unwrap();
    receiver.send_feedback_ack().unwrap();

    tx_transport.advance_clock(Duration::from_millis(5));
    assert!(sender.poll_feedback().unwrap() >= 1);
    assert_eq!(
        tx_transport.probe_state(),
        GsoProbeState::Disabled,
        "Attempt 2 silent blackhole must permanently lock GSO Disabled"
    );

    // Frame 3 after GSO disabled: ALL packets send singly, zero further GSO probes, frame completes cleanly!
    tx_transport.advance_clock(Duration::from_secs(5));
    sender.request_keyframe();
    let frame3 = make_high_entropy_frame(width, height, 0x9999_AAAA_BBBB_CCCC);
    let view3 = HybridFrameView::new(&frame3, width, height, HybridPixelFormat::Bgra8).unwrap();
    sender.send_desktop_frame(view3, &[], 600_000).unwrap();
    assert_eq!(
        tx_transport.probe_batches_sent(),
        2,
        "no further GSO probe attempts after permanent disable"
    );

    let mut recovered = false;
    for _ in 0..8 {
        if let Some(ReceivedFrame::Desktop { .. }) = receiver.poll_frame(Duration::ZERO).unwrap() {
            recovered = true;
            break;
        }
    }
    assert!(
        recovered,
        "desktop stream must recover cleanly via single-packet sends after GSO blackhole disable"
    );
    assert_eq!(receiver.compositor().unwrap().framebuffer(), frame3);
}

#[test]
fn live_udp_sender_receiver_loopback_gso_probe_state_is_clean() {
    use unbezel_stream_transport::{
        CipherSuite, MediaCipher, SessionRole, UdpMediaTransport, UdpTransportConfig,
    };

    let width = 320u32;
    let height = 240u32;
    let exporter = [0x7Cu8; 32];
    let session_id = b"live-udp-gso-probe-e2e";
    let any_local: SocketAddr = "127.0.0.1:0".parse().unwrap();
    let dummy_peer: SocketAddr = "127.0.0.1:1".parse().unwrap();

    let rx_cipher = MediaCipher::from_exporter_secret(
        &exporter,
        session_id,
        SessionRole::Responder,
        CipherSuite::Aes128Gcm,
    )
    .unwrap();
    let tx_cipher = MediaCipher::from_exporter_secret(
        &exporter,
        session_id,
        SessionRole::Initiator,
        CipherSuite::Aes128Gcm,
    )
    .unwrap();

    let udp_rx = Arc::new(
        UdpMediaTransport::bind(UdpTransportConfig::new(any_local, dummy_peer), rx_cipher).unwrap(),
    );
    let udp_tx = Arc::new(
        UdpMediaTransport::bind(
            UdpTransportConfig::new(any_local, udp_rx.local_addr()),
            tx_cipher,
        )
        .unwrap(),
    );
    udp_rx.set_peer_addr(udp_tx.local_addr());

    let initial_state = udp_tx.gso_probe_state();
    assert!(
        matches!(
            initial_state,
            GsoProbeState::Disabled | GsoProbeState::Probing
        ),
        "fresh UdpMediaTransport starts Disabled (max_gso<=1) or Probing (max_gso>1); got {initial_state:?}"
    );

    let mut r_cfg = ReceiverConfig::new(width, height, 60, StreamMode::SharpDesktop);
    r_cfg.stream_id = 2;
    let mut receiver = UspReceiver::with_transport(
        r_cfg,
        Arc::clone(&udp_rx) as Arc<dyn MediaDatagramTransport>,
        None,
    )
    .unwrap();

    let mut s_cfg = SenderConfig::new(width, height, 60, StreamMode::SharpDesktop);
    s_cfg.stream_id = 2;
    let mut sender = UspSender::with_transport(
        s_cfg,
        Arc::clone(&udp_tx) as Arc<dyn MediaDatagramTransport>,
        None,
        None,
    )
    .unwrap();

    let frame = make_high_entropy_frame(width, height, 0xCAFE_BABE_1234_5678);
    let view = HybridFrameView::new(&frame, width, height, HybridPixelFormat::Bgra8).unwrap();
    sender.send_desktop_frame(view, &[], 5_000).unwrap();

    let deadline = Instant::now() + Duration::from_secs(3);
    let mut got_frame = false;
    while Instant::now() < deadline {
        if let Some(ReceivedFrame::Desktop { .. }) =
            receiver.poll_frame(Duration::from_millis(20)).unwrap()
        {
            got_frame = true;
            break;
        }
    }
    assert!(got_frame, "live UDP loopback must deliver desktop frame");

    let mut acks = 0usize;
    let fb_deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < fb_deadline {
        acks += sender.poll_feedback().unwrap();
        let done = if initial_state == GsoProbeState::Disabled {
            acks >= 1
        } else {
            acks >= 1 && udp_tx.gso_probe_state() == GsoProbeState::Confirmed
        };
        if done {
            break;
        }
        let _ = receiver.poll_frame(Duration::from_millis(5)).unwrap();
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(acks >= 1, "sender must receive live FeedbackAck");

    if initial_state == GsoProbeState::Disabled {
        assert_eq!(udp_tx.gso_probe_state(), GsoProbeState::Disabled);
    } else {
        assert_eq!(
            udp_tx.gso_probe_state(),
            GsoProbeState::Confirmed,
            "live UDP loopback with OS GSO support must confirm via real FeedbackAck"
        );
    }

    sender.shutdown();
    receiver.shutdown();
}
