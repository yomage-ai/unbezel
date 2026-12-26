//! Real loopback UDP end-to-end integration tests and release performance benchmarks.

use std::{
    hint::black_box,
    net::UdpSocket,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use unbezel_stream_transport::{
    CipherSuite, JUMBO_MTU, LAN_JUMBO_MTU_BYTES, MediaCipher, MediaDatagramTransport,
    MicrosecondPacer, MtuAction, MtuProbe, MtuProbeKind, PollMode, RX_BURST_MAX,
    STANDARD_MTU_BYTES, SessionRole, USP_CRYPTO_OVERHEAD, USP_HEADER_LEN, UdpMediaTransport,
    UdpTransportConfig, WireHeader,
};

/// Serializes loopback latency/throughput benchmarks so concurrent 12+ Gbps floods do not
/// perturb microsecond RTT measurements under parallel `cargo test`.
static BENCH_LOCK: Mutex<()> = Mutex::new(());

fn build_loopback_pair(
    suite: CipherSuite,
    poll_mode: PollMode,
    pool_capacity: usize,
) -> (UdpMediaTransport, UdpMediaTransport) {
    let exporter = [0x5Au8; 32];
    let session_id = b"usp-loopback-bench-v1";
    let c_cipher =
        MediaCipher::from_exporter_secret(&exporter, session_id, SessionRole::Initiator, suite)
            .unwrap();
    let s_cipher =
        MediaCipher::from_exporter_secret(&exporter, session_id, SessionRole::Responder, suite)
            .unwrap();

    let mut s_cfg = UdpTransportConfig::new(
        "127.0.0.1:0".parse().unwrap(),
        "127.0.0.1:1".parse().unwrap(),
    );
    s_cfg.poll_mode = poll_mode;
    s_cfg.pool_capacity = pool_capacity;
    s_cfg.tx_queue_capacity = pool_capacity / 2;
    s_cfg.rx_queue_capacity = pool_capacity / 2;
    s_cfg.allow_peer_roaming = true;
    let server = UdpMediaTransport::bind(s_cfg, s_cipher).unwrap();

    let mut c_cfg = UdpTransportConfig::new("127.0.0.1:0".parse().unwrap(), server.local_addr());
    c_cfg.poll_mode = poll_mode;
    c_cfg.pool_capacity = pool_capacity;
    c_cfg.tx_queue_capacity = pool_capacity / 2;
    c_cfg.rx_queue_capacity = pool_capacity / 2;
    let client = UdpMediaTransport::bind(c_cfg, c_cipher).unwrap();
    server.set_peer_addr(client.local_addr());

    (client, server)
}

#[test]
fn bench_zero_rtt_session_setup_latency() {
    let _guard = BENCH_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let exporter = [0xC3u8; 32];
    let trials = 15usize;
    let mut setup_us = Vec::with_capacity(trials);

    for trial in 0..trials {
        let session_id = format!("usp-0rtt-trial-{trial}");
        let t0 = Instant::now();

        // Full 0-RTT setup: HKDF-SHA256 derivation on both peers + tuned UDP socket bind +
        // pool allocation + dedicated OS TX/RX thread spawn + first authenticated encrypted packet.
        let c_cipher = MediaCipher::from_exporter_secret(
            &exporter,
            session_id.as_bytes(),
            SessionRole::Initiator,
            CipherSuite::Aes128Gcm,
        )
        .unwrap();
        let s_cipher = MediaCipher::from_exporter_secret(
            &exporter,
            session_id.as_bytes(),
            SessionRole::Responder,
            CipherSuite::Aes128Gcm,
        )
        .unwrap();

        let mut s_cfg = UdpTransportConfig::new(
            "127.0.0.1:0".parse().unwrap(),
            "127.0.0.1:1".parse().unwrap(),
        );
        s_cfg.pool_capacity = 64;
        s_cfg.tx_queue_capacity = 32;
        s_cfg.rx_queue_capacity = 32;
        s_cfg.allow_peer_roaming = true;
        let server = UdpMediaTransport::bind(s_cfg, s_cipher).unwrap();

        let mut c_cfg =
            UdpTransportConfig::new("127.0.0.1:0".parse().unwrap(), server.local_addr());
        c_cfg.pool_capacity = 64;
        c_cfg.tx_queue_capacity = 32;
        c_cfg.rx_queue_capacity = 32;
        let client = UdpMediaTransport::bind(c_cfg, c_cipher).unwrap();

        let mut pkt = client.pool().try_acquire().unwrap();
        let hdr = WireHeader {
            packet_seq: 1,
            frame_id: 1,
            ..WireHeader::default()
        };
        hdr.encode_into(pkt.as_full_mut()).unwrap();
        let hello = b"0rtt-first-frame";
        pkt.as_full_mut()[USP_HEADER_LEN..USP_HEADER_LEN + hello.len()].copy_from_slice(hello);
        pkt.set_len(USP_HEADER_LEN + hello.len());
        client.send_packet(pkt).unwrap();

        let rx = server
            .recv_packet_timeout(Duration::from_secs(1))
            .unwrap()
            .expect("0-RTT first packet delivered");
        assert_eq!(rx.payload(), hello);

        let elapsed = t0.elapsed();
        setup_us.push(elapsed.as_micros() as u64);

        client.shutdown();
        server.shutdown();
    }

    setup_us.sort_unstable();
    let p50_ms = setup_us[setup_us.len() / 2] as f64 / 1_000.0;
    let p99_ms = setup_us[(setup_us.len() - 1) * 99 / 100] as f64 / 1_000.0;
    let min_ms = setup_us[0] as f64 / 1_000.0;
    println!(
        "[BENCH] 0-RTT Session Setup ({trials} trials, HKDF + tuned sockets + threads + 1st encrypted pkt): \
         min={min_ms:.3} ms | p50={p50_ms:.3} ms | p99={p99_ms:.3} ms (target <= 3.000 ms)"
    );
    #[cfg(not(debug_assertions))]
    assert!(
        p50_ms <= 3.0,
        "0-RTT session setup p50 {p50_ms:.3} ms exceeded 3.0 ms target"
    );
}

fn spawn_echo_responder(
    server: Arc<UdpMediaTransport>,
    stop: Arc<AtomicBool>,
) -> thread::JoinHandle<()> {
    thread::Builder::new()
        .name("usp-rtt-echo".to_owned())
        .spawn(move || {
            let mut reply_seq = 1u16;
            while !stop.load(Ordering::Acquire) {
                match server.try_recv_packet() {
                    Ok(Some(pkt)) => {
                        let Some(mut reply) = server.pool().try_acquire() else {
                            continue;
                        };
                        let payload = pkt.payload();
                        let hdr = WireHeader {
                            packet_type: 6, // FeedbackAck
                            stream_id: 0,
                            packet_seq: reply_seq,
                            frame_id: u32::from(reply_seq),
                            ..WireHeader::default()
                        };
                        reply_seq = reply_seq.wrapping_add(1).max(1);
                        hdr.encode_into(reply.as_full_mut()).unwrap();
                        reply.as_full_mut()[USP_HEADER_LEN..USP_HEADER_LEN + payload.len()]
                            .copy_from_slice(payload);
                        reply.set_len(USP_HEADER_LEN + payload.len());
                        let _ = server.send_packet(reply);
                    }
                    Ok(None) => std::hint::spin_loop(),
                    Err(_) => break,
                }
            }
        })
        .unwrap()
}

#[test]
fn bench_encrypted_udp_loopback_rtt_p50_p99() {
    let _guard = BENCH_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let mode = PollMode::SpinYield {
        spin_iters: 2048,
        yield_iters: 32,
        idle_sleep: Duration::from_micros(100),
    };
    let (client, server) = build_loopback_pair(CipherSuite::Aes128Gcm, mode, 256);
    let server = Arc::new(server);
    let stop_echo = Arc::new(AtomicBool::new(false));
    let echo_thread = spawn_echo_responder(Arc::clone(&server), Arc::clone(&stop_echo));

    let payload_len = 1200usize;
    let warmup = 200u16;
    let samples = 1000u16;
    let mut seq = 1u16;

    for i in 0..(warmup + samples) {
        let mut pkt = client.pool().try_acquire().unwrap();
        let hdr = WireHeader {
            packet_type: 0,
            stream_id: 0,
            packet_seq: seq,
            frame_id: u32::from(i),
            capture_ts_us: u32::from(i) * 100,
            ..WireHeader::default()
        };
        hdr.encode_into(pkt.as_full_mut()).unwrap();
        pkt.as_full_mut()[USP_HEADER_LEN..USP_HEADER_LEN + 2].copy_from_slice(&seq.to_le_bytes());
        pkt.as_full_mut()[USP_HEADER_LEN + 2..USP_HEADER_LEN + payload_len].fill(0xAB);
        pkt.set_len(USP_HEADER_LEN + payload_len);

        let t0 = Instant::now();
        client.send_packet(pkt).unwrap();

        let deadline = t0 + Duration::from_secs(1);
        let rx = loop {
            if let Some(p) = client.try_recv_packet().unwrap() {
                break p;
            }
            assert!(Instant::now() < deadline, "RTT echo timed out at iter {i}");
            std::hint::spin_loop();
        };
        let rtt = t0.elapsed();
        assert_eq!(rx.payload().len(), payload_len);
        assert_eq!(&rx.payload()[..2], &seq.to_le_bytes());
        black_box(rx.payload());

        if i >= warmup {
            client.telemetry_handle().record_rtt(rtt);
        }
        seq = seq.wrapping_add(1).max(1);
    }

    stop_echo.store(true, Ordering::Release);
    server.shutdown();
    echo_thread.join().unwrap();

    let snap = client.telemetry();
    let bufs = client.socket_buffers();
    println!(
        "[BENCH] Encrypted UDP Loopback RTT ({samples}x {payload_len}B AES-128-GCM, \
         SO_RCVBUF={:?} SO_SNDBUF={:?}): min={} us | p50={} us | p99={} us | max={} us (target p99 <= 300 us)",
        bufs.recv_bytes,
        bufs.send_bytes,
        snap.rtt.min_us,
        snap.rtt.p50_us,
        snap.rtt.p99_us,
        snap.rtt.max_us,
    );
    assert_eq!(snap.rx_decrypt_failures, 0);
    assert_eq!(snap.rx_replay_drops, 0);
    assert_eq!(snap.rtt.sample_count, usize::from(samples));
    #[cfg(not(debug_assertions))]
    assert!(
        snap.rtt.p99_us <= 300,
        "encrypted loopback RTT p99 {} us exceeded 300 us target",
        snap.rtt.p99_us
    );

    client.shutdown();
}

fn spawn_throughput_receiver(
    receiver: Arc<UdpMediaTransport>,
    packet_count: u64,
    received_packets: Arc<AtomicU64>,
    received_checksum: Arc<AtomicU64>,
    sender_done: Arc<AtomicBool>,
) -> thread::JoinHandle<()> {
    thread::Builder::new()
        .name("usp-tput-rx".to_owned())
        .spawn(move || {
            let mut batch = Vec::with_capacity(RX_BURST_MAX);
            let mut local_count = 0u64;
            let mut local_sum = 0u64;
            let mut quiet_since: Option<Instant> = None;
            while local_count < packet_count {
                batch.clear();
                match receiver.try_recv_batch(&mut batch, RX_BURST_MAX) {
                    Ok(n) if n > 0 => {
                        quiet_since = None;
                        for pkt in batch.drain(..) {
                            let p = pkt.payload();
                            if !p.is_empty() {
                                local_sum = local_sum
                                    .wrapping_add(u64::from(p[0]))
                                    .wrapping_add(u64::from(p[p.len() - 1]));
                            }
                            local_count += 1;
                        }
                        received_packets.store(local_count, Ordering::Relaxed);
                    }
                    Ok(_) => {
                        if sender_done.load(Ordering::Acquire) {
                            let q = *quiet_since.get_or_insert_with(Instant::now);
                            if q.elapsed() > Duration::from_millis(150) {
                                break;
                            }
                        }
                        std::hint::spin_loop();
                    }
                    Err(_) => break,
                }
            }
            received_packets.store(local_count, Ordering::Release);
            received_checksum.store(local_sum, Ordering::Release);
        })
        .unwrap()
}

fn run_throughput_trial(label: &str, wire_mtu: usize, packet_count: u64) {
    let mode = PollMode::SpinYield {
        spin_iters: 1024,
        yield_iters: 32,
        idle_sleep: Duration::from_micros(50),
    };
    let (sender, receiver) = build_loopback_pair(CipherSuite::Aes128Gcm, mode, 1024);
    let receiver = Arc::new(receiver);
    let payload_len = wire_mtu - USP_CRYPTO_OVERHEAD;
    let received_packets = Arc::new(AtomicU64::new(0));
    let received_checksum = Arc::new(AtomicU64::new(0));
    let sender_done = Arc::new(AtomicBool::new(false));
    let mut rx_thread = None;

    let seed_payload = vec![0x4Du8; payload_len];
    let t0 = Instant::now();
    let prime_burst = packet_count.min(8);
    for i in 0..packet_count {
        let mut pkt = loop {
            if let Some(b) = sender.pool().try_acquire() {
                break b;
            }
            std::hint::spin_loop();
        };
        let hdr = WireHeader {
            packet_type: 0,
            stream_id: 0,
            slice_id: (i % 8) as u8,
            packet_seq: ((i + 1) & 0xFFFF) as u16,
            frame_id: ((i / 32) & 0x00FF_FFFF) as u32,
            sym_idx: (i % 32) as u8,
            data_k: 32,
            parity_m: 0,
            capture_ts_us: (i as u32).wrapping_mul(10),
            ..WireHeader::default()
        };
        hdr.encode_into(pkt.as_full_mut()).unwrap();
        pkt.as_full_mut()[USP_HEADER_LEN..USP_HEADER_LEN + payload_len]
            .copy_from_slice(&seed_payload);
        pkt.as_full_mut()[USP_HEADER_LEN] = (i & 0xFF) as u8;
        pkt.set_len(USP_HEADER_LEN + payload_len);

        while i.saturating_sub(received_packets.load(Ordering::Relaxed)) >= 256 {
            std::hint::spin_loop();
        }
        sender.send_packet(pkt).unwrap();
        if i + 1 == prime_burst {
            rx_thread = Some(spawn_throughput_receiver(
                Arc::clone(&receiver),
                packet_count,
                Arc::clone(&received_packets),
                Arc::clone(&received_checksum),
                Arc::clone(&sender_done),
            ));
        }
    }
    sender_done.store(true, Ordering::Release);
    if let Some(handle) = rx_thread {
        handle.join().unwrap();
    }
    let elapsed = t0.elapsed();

    let rx_snap = receiver.telemetry();
    let tx_snap = sender.telemetry();
    let delivered = received_packets.load(Ordering::Acquire);
    black_box(received_checksum.load(Ordering::Acquire));

    let kpps = (delivered as f64 / elapsed.as_secs_f64()) / 1e3;
    let wire_gbps = (rx_snap.rx_bytes as f64 * 8.0) / elapsed.as_secs_f64() / 1e9;
    let plain_gbps = (rx_snap.rx_plaintext_bytes as f64 * 8.0) / elapsed.as_secs_f64() / 1e9;
    let delivery_pct = (delivered as f64 / packet_count as f64) * 100.0;

    println!(
        "[BENCH] Sustained Encrypted UDP ({label}): delivered={delivered}/{packet_count} ({delivery_pct:.2}%) \
         | tx_pkts={} | rx_batches={} max_burst={} | {kpps:.1} kpkt/s | {wire_gbps:.2} Gbps wire ({plain_gbps:.2} Gbps payload)",
        tx_snap.tx_packets, rx_snap.rx_batches, rx_snap.rx_max_batch_size
    );
    assert!(
        delivered > packet_count * 95 / 100,
        "expected >=95% delivery on paced loopback, got {delivered}/{packet_count}"
    );
    assert_eq!(rx_snap.rx_decrypt_failures, 0);
    assert!(
        rx_snap.rx_max_batch_size >= 2,
        "expected multi-packet burst drain on RX"
    );

    sender.shutdown();
    receiver.shutdown();
}

#[test]
fn bench_sustained_encrypted_udp_throughput() {
    let _guard = BENCH_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    for (label, wire_mtu, packet_count) in [
        ("Ethernet-1452B", STANDARD_MTU_BYTES, 40_000u64),
        ("Jumbo-8952B", LAN_JUMBO_MTU_BYTES, 25_000u64),
    ] {
        run_throughput_trial(label, wire_mtu, packet_count);
    }
}

#[test]
fn live_loopback_mtu_discovery_converges_to_jumbo() {
    let _guard = BENCH_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let (client, server) = build_loopback_pair(CipherSuite::Aes128Gcm, PollMode::default(), 64);
    let server = Arc::new(server);
    let stop = Arc::new(AtomicBool::new(false));

    let s_ref = Arc::clone(&server);
    let s_stop = Arc::clone(&stop);
    let responder = thread::spawn(move || {
        let mut ack_seq = 1u16;
        while !s_stop.load(Ordering::Acquire) {
            if let Ok(Some(pkt)) = s_ref.recv_packet_timeout(Duration::from_millis(5))
                && let Some(probe) = MtuProbe::decode_body(pkt.payload())
                && probe.kind == MtuProbeKind::Request
            {
                let mut reply = s_ref.pool().try_acquire().unwrap();
                let body_len = MtuProbe::encode_ack_packet(
                    probe.probe_id,
                    probe.target_mtu,
                    ack_seq,
                    0,
                    0,
                    reply.as_full_mut(),
                )
                .unwrap();
                ack_seq = ack_seq.wrapping_add(1).max(1);
                reply.set_len(USP_HEADER_LEN + body_len);
                s_ref.send_packet(reply).unwrap();
            }
        }
    });

    let start = Instant::now();
    let mut seq = 1u16;
    let mut action = client.with_mtu_mut(|m| m.poll(Instant::now())).unwrap();
    while let MtuAction::SendProbe {
        probe_id,
        target_mtu,
    } = action
    {
        let mut pkt = client.pool().try_acquire().unwrap();
        let payload_len =
            MtuProbe::encode_request_packet(probe_id, target_mtu, seq, 0, 0, pkt.as_full_mut())
                .unwrap();
        seq = seq.wrapping_add(1).max(1);
        pkt.set_len(USP_HEADER_LEN + payload_len);
        client.send_packet(pkt).unwrap();

        let ack = client
            .recv_packet_timeout(Duration::from_secs(1))
            .unwrap()
            .expect("received MTU probe ack");
        let decoded = MtuProbe::decode_body(ack.payload()).expect("valid ack body");
        assert_eq!(decoded.kind, MtuProbeKind::Ack);
        assert_eq!(decoded.probe_id, probe_id);
        assert_eq!(usize::from(decoded.target_mtu), target_mtu);

        action = client
            .with_mtu_mut(|m| {
                m.on_probe_ack(
                    decoded.probe_id,
                    usize::from(decoded.target_mtu),
                    Instant::now(),
                )
            })
            .unwrap();
    }
    let converged_in = start.elapsed();
    println!(
        "[TEST] Live Loopback Fast PMTUD converged to {}B in {:.3} ms",
        client.active_mtu(),
        converged_in.as_secs_f64() * 1000.0
    );
    assert_eq!(client.active_mtu(), JUMBO_MTU);

    stop.store(true, Ordering::Release);
    server.shutdown();
    responder.join().unwrap();
    client.shutdown();
}

#[test]
fn live_udp_epoch_rotation_and_rogue_tamper_rejection() {
    let _guard = BENCH_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let (client, server) =
        build_loopback_pair(CipherSuite::ChaCha20Poly1305, PollMode::default(), 64);

    // Send 5 packets under epoch 0.
    for seq in 1u16..=5 {
        let mut pkt = client.pool().try_acquire().unwrap();
        let hdr = WireHeader {
            packet_seq: seq,
            frame_id: u32::from(seq),
            ..WireHeader::default()
        };
        hdr.encode_into(pkt.as_full_mut()).unwrap();
        pkt.as_full_mut()[USP_HEADER_LEN..USP_HEADER_LEN + 8].copy_from_slice(b"epoch-0!");
        pkt.set_len(USP_HEADER_LEN + 8);
        client.send_packet(pkt).unwrap();

        let rx = server
            .recv_packet_timeout(Duration::from_secs(1))
            .unwrap()
            .expect("epoch 0 packet");
        assert_eq!(rx.payload(), b"epoch-0!");
        assert_eq!(rx.header_bytes()[2] & 0x0F, 0);
    }

    // Inject forged garbage UDP packets from a rogue socket -> must increment decrypt_failures.
    let rogue = UdpSocket::bind("127.0.0.1:0").unwrap();
    let mut forged = [0u8; 64];
    WireHeader {
        flags: unbezel_stream_transport::FLAG_ENCRYPTED,
        packet_seq: 99,
        ..WireHeader::default()
    }
    .encode_into(&mut forged)
    .unwrap();
    for _ in 0..3 {
        rogue.send_to(&forged, server.local_addr()).unwrap();
    }
    thread::sleep(Duration::from_millis(10));
    assert!(server.telemetry().rx_decrypt_failures >= 3);

    // Inject a valid sealed packet TWICE from raw socket -> first succeeds, second triggers live replay drop!
    let exporter = [0x5Au8; 32];
    let session_id = b"usp-loopback-bench-v1";
    let dup_cipher = MediaCipher::from_exporter_secret(
        &exporter,
        session_id,
        SessionRole::Initiator,
        CipherSuite::ChaCha20Poly1305,
    )
    .unwrap();
    let mut replay_pkt = [0u8; 64];
    WireHeader {
        packet_seq: 6,
        frame_id: 6,
        ..WireHeader::default()
    }
    .encode_into(&mut replay_pkt)
    .unwrap();
    replay_pkt[USP_HEADER_LEN..USP_HEADER_LEN + 8].copy_from_slice(b"onceonly");
    let replay_len = dup_cipher.seal_in_place(&mut replay_pkt, 8).unwrap();
    rogue
        .send_to(&replay_pkt[..replay_len], server.local_addr())
        .unwrap();
    let first = server
        .recv_packet_timeout(Duration::from_secs(1))
        .unwrap()
        .expect("first delivery accepted");
    assert_eq!(first.payload(), b"onceonly");
    rogue
        .send_to(&replay_pkt[..replay_len], server.local_addr())
        .unwrap();
    thread::sleep(Duration::from_millis(10));
    assert!(
        server.telemetry().rx_replay_drops >= 1,
        "expected live UDP replay drop counter to increment"
    );

    // Trigger live TX epoch rotation -> next packets arrive under epoch 1 seamlessly!
    client.request_tx_epoch_rotation();
    for seq in 10u16..=14 {
        let mut pkt = client.pool().try_acquire().unwrap();
        let hdr = WireHeader {
            packet_seq: seq,
            frame_id: u32::from(seq),
            ..WireHeader::default()
        };
        hdr.encode_into(pkt.as_full_mut()).unwrap();
        pkt.as_full_mut()[USP_HEADER_LEN..USP_HEADER_LEN + 8].copy_from_slice(b"epoch-1!");
        pkt.set_len(USP_HEADER_LEN + 8);
        client.send_packet(pkt).unwrap();

        let rx = server
            .recv_packet_timeout(Duration::from_secs(1))
            .unwrap()
            .expect("epoch 1 packet");
        assert_eq!(rx.payload(), b"epoch-1!");
        assert_eq!(rx.header_bytes()[2] & 0x0F, 1);
    }

    // Verify pacer integration on a paced transport doesn't block or panic.
    let pacer = Arc::new(MicrosecondPacer::new(100_000_000, 100));
    pacer.set_target_bps(500_000_000);
    assert_eq!(pacer.target_bps(), 500_000_000);

    // Verify trait dispatch via `MediaDatagramTransport`.
    let dyn_client: &dyn MediaDatagramTransport = &client;
    assert_eq!(dyn_client.active_mtu(), client.active_mtu());

    client.shutdown();
    server.shutdown();
}
