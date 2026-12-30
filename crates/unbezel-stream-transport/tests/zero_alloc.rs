//! Verifies mathematically (via a custom `GlobalAlloc` counting wrapper) that steady-state
//! USP encryption, decryption, buffer pooling, pacing, RTT tracking, and MTU transitions
//! perform ZERO heap allocations.
//!
//! Note: `#![forbid(unsafe_code)]` remains strictly enforced across the entire library crate;
//! `#[allow(unsafe_code)]` is scoped exclusively to this test binary's `GlobalAlloc` counter.

#![allow(unsafe_code)]

use std::{
    alloc::{GlobalAlloc, Layout, System},
    hint::black_box,
    net::{Ipv4Addr, UdpSocket},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use unbezel_relay_proto::{Circuit, MAX_PACKET, Packet as Ubr3Packet, Ticket};
use unbezel_stream_transport::{
    CipherSuite, LAN_JUMBO_MTU_BYTES, MediaCipher, MediaDatagramTransport, MicrosecondPacer,
    MtuAction, MtuConfig, MtuDiscovery, PacerHook, PacketPool, PollMode, RttTracker, SessionRole,
    UBR3_SAFE_INNER_MTU, USP_CRYPTO_OVERHEAD, USP_HEADER_LEN, Ubr3MediaTransport,
    Ubr3TransportConfig, UdpMediaTransport, UdpTransportConfig, WireHeader,
    udp::{GsoProbeController, GsoProbeState},
};

struct CountingAllocator;

static COUNTING_ENABLED: AtomicBool = AtomicBool::new(false);
static ALLOC_COUNT: AtomicUsize = AtomicUsize::new(0);
static ALLOC_BYTES: AtomicUsize = AtomicUsize::new(0);

unsafe impl GlobalAlloc for CountingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        if COUNTING_ENABLED.load(Ordering::Relaxed) {
            ALLOC_COUNT.fetch_add(1, Ordering::Relaxed);
            ALLOC_BYTES.fetch_add(layout.size(), Ordering::Relaxed);
        }
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        if COUNTING_ENABLED.load(Ordering::Relaxed) {
            ALLOC_COUNT.fetch_add(1, Ordering::Relaxed);
            ALLOC_BYTES.fetch_add(new_size, Ordering::Relaxed);
        }
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

#[global_allocator]
static GLOBAL: CountingAllocator = CountingAllocator;

fn measure_allocs<F: FnOnce()>(f: F) -> (usize, usize) {
    ALLOC_COUNT.store(0, Ordering::SeqCst);
    ALLOC_BYTES.store(0, Ordering::SeqCst);
    COUNTING_ENABLED.store(true, Ordering::SeqCst);
    f();
    COUNTING_ENABLED.store(false, Ordering::SeqCst);
    (
        ALLOC_COUNT.load(Ordering::SeqCst),
        ALLOC_BYTES.load(Ordering::SeqCst),
    )
}

fn run_suite_zero_alloc_check(
    exporter: &[u8; 32],
    session_id: &[u8],
    pool: &PacketPool,
    pacer: &MicrosecondPacer,
    rtt: &RttTracker,
    mtu: &mut MtuDiscovery,
    suite: CipherSuite,
) {
    let client =
        MediaCipher::from_exporter_secret(exporter, session_id, SessionRole::Initiator, suite)
            .unwrap();
    let mut server =
        MediaCipher::from_exporter_secret(exporter, session_id, SessionRole::Responder, suite)
            .unwrap();

    let payload_len = 1400usize;
    let iterations = 20_000u32;
    let payload_seed = vec![0x5Au8; payload_len];
    let mut batch_bufs = Vec::with_capacity(16);

    let start = Instant::now();
    let (allocs, bytes) = measure_allocs(|| {
        for i in 0..iterations {
            let mut pkt = pool.try_acquire().expect("pool has buffers");
            let hdr = WireHeader {
                packet_type: 0,
                stream_id: (i % 4) as u8,
                slice_id: (i % 8) as u8,
                packet_seq: (i as u16).wrapping_add(1),
                frame_id: i / 16,
                sym_idx: (i % 16) as u8,
                data_k: 16,
                parity_m: 2,
                capture_ts_us: i * 100,
                ..WireHeader::default()
            };
            hdr.encode_into(pkt.as_full_mut()).unwrap();
            pkt.as_full_mut()[USP_HEADER_LEN..USP_HEADER_LEN + payload_len]
                .copy_from_slice(&payload_seed);

            let wire_len = client
                .seal_in_place(pkt.as_full_mut(), payload_len)
                .unwrap();
            black_box(wire_len);
            let _ = black_box(pacer.pace_delay(wire_len, start));

            let opened_len = server
                .open_in_place(&mut pkt.as_full_mut()[..wire_len])
                .unwrap();
            debug_assert_eq!(opened_len, payload_len);
            black_box(&pkt.as_full_mut()[USP_HEADER_LEN..USP_HEADER_LEN + opened_len]);

            if i % 64 == 0 {
                rtt.record_us(120 + (i % 50));
            }
            drop(pkt);
        }

        let got = pool.try_acquire_batch(&mut batch_bufs, 16);
        debug_assert_eq!(got, 16);
        pool.release_batch(&mut batch_bufs);
        let stats = black_box(rtt.stats());
        debug_assert!(stats.sample_count > 0);

        if let MtuAction::SendProbe {
            probe_id,
            target_mtu,
        } = mtu.poll(start)
        {
            let _ = black_box(mtu.on_probe_ack(
                probe_id,
                target_mtu,
                start + Duration::from_micros(100),
            ));
        }
    });
    let elapsed = start.elapsed();

    assert_eq!(
        allocs, 0,
        "{suite:?} steady-state hot path allocated {allocs} times ({bytes} bytes)!"
    );
    assert_eq!(bytes, 0);

    let encrypt_plus_decrypt_bytes = u64::from(iterations) * (payload_len as u64) * 2;
    let gbps = (encrypt_plus_decrypt_bytes as f64 * 8.0) / elapsed.as_secs_f64() / 1e9;
    let kpps = (f64::from(iterations) / elapsed.as_secs_f64()) / 1e3;
    println!(
        "[ZERO-ALLOC] {suite:?} {iterations}x {payload_len}B (pool+seal+open+drop): \
         allocs={allocs} bytes={bytes} | {kpps:.1} kpkt/s | {gbps:.2} Gbps combined AEAD"
    );
}

#[test]
fn steady_state_crypto_pool_pacer_rtt_mtu_zero_alloc() {
    // Positive canary: prove `CountingAllocator` genuinely detects real heap allocations in release mode.
    let (canary_allocs, canary_bytes) = measure_allocs(|| {
        let mut canary = Vec::<u8>::with_capacity(64);
        canary.push(black_box(0xA5));
        black_box(canary.as_ptr());
    });
    assert!(
        canary_allocs >= 1 && canary_bytes >= 64,
        "CountingAllocator canary failed: allocs={canary_allocs}, bytes={canary_bytes}"
    );

    let exporter = [0x99u8; 32];
    let session_id = b"zero-alloc-session-001";
    let pool = PacketPool::jumbo(64);
    let pacer = MicrosecondPacer::new(10_000_000_000, 50);
    let rtt = RttTracker::new();
    let mut mtu = MtuDiscovery::new(MtuConfig::default());

    for suite in [CipherSuite::Aes128Gcm, CipherSuite::ChaCha20Poly1305] {
        run_suite_zero_alloc_check(&exporter, session_id, &pool, &pacer, &rtt, &mut mtu, suite);
    }

    // Verify LAN Jumbo (8952B) in-place AEAD throughput with zero allocations.
    let client = MediaCipher::from_exporter_secret(
        &exporter,
        session_id,
        SessionRole::Initiator,
        CipherSuite::Aes128Gcm,
    )
    .unwrap();
    let mut server = MediaCipher::from_exporter_secret(
        &exporter,
        session_id,
        SessionRole::Responder,
        CipherSuite::Aes128Gcm,
    )
    .unwrap();
    let jumbo_payload = LAN_JUMBO_MTU_BYTES - USP_CRYPTO_OVERHEAD;
    let iters = 10_000u32;
    let mut pkt = pool.try_acquire().unwrap();
    pkt.as_full_mut()[USP_HEADER_LEN..USP_HEADER_LEN + jumbo_payload].fill(0x3C);

    let t0 = Instant::now();
    let (allocs, bytes) = measure_allocs(|| {
        for i in 0..iters {
            let hdr = WireHeader {
                stream_id: 0,
                packet_seq: (i as u16).wrapping_add(1),
                frame_id: i,
                ..WireHeader::default()
            };
            hdr.encode_into(pkt.as_full_mut()).unwrap();
            let wire_len = client
                .seal_in_place(pkt.as_full_mut(), jumbo_payload)
                .unwrap();
            let out_len = server
                .open_in_place(&mut pkt.as_full_mut()[..wire_len])
                .unwrap();
            black_box(out_len);
        }
    });
    let dt = t0.elapsed();
    assert_eq!(allocs, 0);
    assert_eq!(bytes, 0);
    let combined_gbps =
        (f64::from(iters) * (jumbo_payload as f64) * 2.0 * 8.0) / dt.as_secs_f64() / 1e9;
    println!(
        "[ZERO-ALLOC] Aes128Gcm Jumbo {iters}x {jumbo_payload}B: allocs=0 | {combined_gbps:.2} Gbps combined AEAD"
    );

    verify_live_udp_loopback_zero_alloc(&exporter, session_id);
    verify_live_ubr3_loopback_zero_alloc(&exporter, session_id);
    verify_gso_probe_controller_zero_alloc();
}

fn verify_gso_probe_controller_zero_alloc() {
    let probe_confirm = GsoProbeController::new(64);
    let probe_blackhole = GsoProbeController::new(64);
    let probe_disabled = GsoProbeController::new(1);
    let t0 = Instant::now();

    let (allocs, bytes) = measure_allocs(|| {
        // 1. Probing -> Confirmed + steady-state Confirmed fast-path checks.
        let tok = probe_confirm.try_begin_probe(1, &[10, 11, 12, 13], t0);
        debug_assert!(tok.is_some());
        probe_confirm.on_sack_feedback_at(1, 13, 0b111, t0 + Duration::from_millis(5));
        debug_assert_eq!(probe_confirm.state(), GsoProbeState::Confirmed);
        for i in 0u16..10_000 {
            probe_confirm.on_sack_feedback(1, i, u64::MAX);
            black_box(probe_confirm.state());
        }

        // 2. Probing -> Attempt 1 fail -> Attempt 2 fail -> Disabled + steady-state Disabled fast-path.
        let tok1 = probe_blackhole.try_begin_probe(2, &[1, 2, 3, 4], t0);
        debug_assert!(tok1.is_some());
        probe_blackhole.on_sack_feedback_at(2, 12, 0b111_1111, t0 + Duration::from_millis(5));
        let t2 = t0 + Duration::from_millis(260);
        let tok2 = probe_blackhole.try_begin_probe(2, &[20, 21, 22, 23], t2);
        debug_assert!(tok2.is_some());
        probe_blackhole.on_sack_feedback_at(2, 31, 0b111_1111, t2 + Duration::from_millis(5));
        debug_assert_eq!(probe_blackhole.state(), GsoProbeState::Disabled);
        for i in 0u16..10_000 {
            probe_blackhole.on_sack_feedback(2, i, u64::MAX);
            probe_disabled.on_sack_feedback(0, i, u64::MAX);
            black_box(probe_disabled.state());
        }
    });

    assert_eq!(
        allocs, 0,
        "GsoProbeController transitions & steady-state fast path allocated {allocs} times ({bytes} bytes)!"
    );
    assert_eq!(bytes, 0);
    println!("[ZERO-ALLOC] GsoProbeController (probing + confirmed + disabled): allocs=0 bytes=0");
}

#[allow(clippy::too_many_lines)]
fn verify_live_ubr3_loopback_zero_alloc(exporter: &[u8; 32], session_id: &[u8]) {
    let circuit = Circuit {
        id: 0x4242,
        generation: 1,
    };
    let secret_a = [0x17u8; 32];
    let secret_b = [0x29u8; 32];
    let sock_a = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let sock_b = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let addr_a = sock_a.local_addr().unwrap();
    let addr_b = sock_b.local_addr().unwrap();

    let relay_sock = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let relay_addr = relay_sock.local_addr().unwrap();
    relay_sock
        .set_read_timeout(Some(Duration::from_millis(20)))
        .unwrap();
    let stop_relay = Arc::new(AtomicBool::new(false));
    let stop_relay_bg = Arc::clone(&stop_relay);
    let relay_thread = thread::spawn(move || {
        let ticket_a = Ticket::new(circuit, &secret_a);
        let ticket_b = Ticket::new(circuit, &secret_b);
        let mut buf = [0u8; MAX_PACKET + 64];
        while !stop_relay_bg.load(Ordering::Acquire) {
            let Ok((n, src)) = relay_sock.recv_from(&mut buf) else {
                continue;
            };
            let (ticket, dest) = if src == addr_a {
                (&ticket_a, addr_b)
            } else if src == addr_b {
                (&ticket_b, addr_a)
            } else {
                continue;
            };
            if let Some((_seq, inner)) = Ubr3Packet::parse(&buf[..n]).and_then(|p| p.verify(ticket))
            {
                let _ = relay_sock.send_to(inner, dest);
            }
        }
    });

    let c_cipher = MediaCipher::from_exporter_secret(
        exporter,
        session_id,
        SessionRole::Initiator,
        CipherSuite::Aes128Gcm,
    )
    .unwrap();
    let s_cipher = MediaCipher::from_exporter_secret(
        exporter,
        session_id,
        SessionRole::Responder,
        CipherSuite::Aes128Gcm,
    )
    .unwrap();

    let mut cfg_a = Ubr3TransportConfig::new(relay_addr, 0);
    cfg_a.pool_capacity = 128;
    cfg_a.tx_queue_capacity = 128;
    cfg_a.rx_queue_capacity = 128;
    let mut cfg_b = Ubr3TransportConfig::new(relay_addr, 1);
    cfg_b.pool_capacity = 128;
    cfg_b.tx_queue_capacity = 128;
    cfg_b.rx_queue_capacity = 128;

    let sender = Ubr3MediaTransport::from_validated_socket(
        sock_a,
        cfg_a,
        Ticket::new(circuit, &secret_a),
        c_cipher,
    )
    .unwrap();
    let viewer = Ubr3MediaTransport::from_validated_socket(
        sock_b,
        cfg_b,
        Ticket::new(circuit, &secret_b),
        s_cipher,
    )
    .unwrap();

    // Warm up BOTH directions so all 4 OS threads (sender TX/RX + viewer TX/RX) and the relay
    // thread finish OS startup/TLS initialization before enabling CountingAllocator.
    let mut warm = sender.pool().try_acquire().unwrap();
    WireHeader {
        packet_seq: 1,
        frame_id: 1,
        ..WireHeader::default()
    }
    .encode_into(warm.as_full_mut())
    .unwrap();
    warm.set_len(USP_HEADER_LEN + 64);
    sender.send_packet(warm).unwrap();
    let _ = viewer
        .recv_packet_timeout(Duration::from_secs(2))
        .unwrap()
        .expect("warmup UBR3 packet delivered");

    let mut warm_rev = viewer.pool().try_acquire().unwrap();
    WireHeader {
        packet_seq: 1,
        frame_id: 1,
        ..WireHeader::default()
    }
    .encode_into(warm_rev.as_full_mut())
    .unwrap();
    warm_rev.set_len(USP_HEADER_LEN + 64);
    viewer.send_packet(warm_rev).unwrap();
    let _ = sender
        .recv_packet_timeout(Duration::from_secs(2))
        .unwrap()
        .expect("reverse warmup UBR3 packet delivered");

    let payload_len = UBR3_SAFE_INNER_MTU - USP_CRYPTO_OVERHEAD;
    let count = 300u16;
    let (allocs, bytes) = measure_allocs(|| {
        for i in 0..count {
            let seq = i + 2;
            let mut pkt = sender.pool().try_acquire().expect("pool ready");
            WireHeader {
                stream_id: 0,
                packet_seq: seq,
                frame_id: u32::from(seq),
                ..WireHeader::default()
            }
            .encode_into(pkt.as_full_mut())
            .unwrap();
            pkt.as_full_mut()[USP_HEADER_LEN..USP_HEADER_LEN + payload_len].fill(0x4C);
            pkt.set_len(USP_HEADER_LEN + payload_len);
            sender.send_packet(pkt).unwrap();

            let rx = loop {
                if let Some(p) = viewer.try_recv_packet().unwrap() {
                    break p;
                }
                std::hint::spin_loop();
            };
            debug_assert_eq!(rx.payload().len(), payload_len);
            black_box(rx.payload());
            drop(rx);
        }
    });

    sender.shutdown();
    viewer.shutdown();
    stop_relay.store(true, Ordering::Release);
    let _ = relay_thread.join();

    assert_eq!(
        allocs, 0,
        "live UBR3 media relay allocated {allocs} times ({bytes} bytes) across {count} packets!"
    );
    assert_eq!(bytes, 0);
    println!(
        "[ZERO-ALLOC] Live UBR3 Media Relay ({count}x {payload_len}B across OS TX/relay/RX threads): allocs=0 bytes=0"
    );
}

#[allow(clippy::too_many_lines)]
fn verify_live_udp_loopback_zero_alloc(exporter: &[u8; 32], session_id: &[u8]) {
    let mode = PollMode::SpinYield {
        spin_iters: 1024,
        yield_iters: 16,
        idle_sleep: Duration::from_micros(100),
    };
    let c_cipher = MediaCipher::from_exporter_secret(
        exporter,
        session_id,
        SessionRole::Initiator,
        CipherSuite::Aes128Gcm,
    )
    .unwrap();
    let s_cipher = MediaCipher::from_exporter_secret(
        exporter,
        session_id,
        SessionRole::Responder,
        CipherSuite::Aes128Gcm,
    )
    .unwrap();

    let mut s_cfg = UdpTransportConfig::new(
        "127.0.0.1:0".parse().unwrap(),
        "127.0.0.1:1".parse().unwrap(),
    );
    s_cfg.poll_mode = mode;
    s_cfg.pool_capacity = 128;
    let server = UdpMediaTransport::bind(s_cfg, s_cipher).unwrap();

    let mut c_cfg = UdpTransportConfig::new("127.0.0.1:0".parse().unwrap(), server.local_addr());
    c_cfg.poll_mode = mode;
    c_cfg.pool_capacity = 128;
    let client = UdpMediaTransport::bind(c_cfg, c_cipher).unwrap();
    server.set_peer_addr(client.local_addr());

    // Warm up BOTH directions so all 4 OS threads (client TX/RX + server TX/RX) finish startup
    // and enter steady-state loops before enabling the global CountingAllocator.
    let mut warm = client.pool().try_acquire().unwrap();
    WireHeader {
        packet_seq: 1,
        frame_id: 1,
        ..WireHeader::default()
    }
    .encode_into(warm.as_full_mut())
    .unwrap();
    warm.set_len(USP_HEADER_LEN + 64);
    client.send_packet(warm).unwrap();
    let _ = server
        .recv_packet_timeout(Duration::from_secs(1))
        .unwrap()
        .expect("warmup packet delivered");

    let mut warm_rev = server.pool().try_acquire().unwrap();
    WireHeader {
        packet_seq: 1,
        frame_id: 1,
        ..WireHeader::default()
    }
    .encode_into(warm_rev.as_full_mut())
    .unwrap();
    warm_rev.set_len(USP_HEADER_LEN + 64);
    server.send_packet(warm_rev).unwrap();
    let _ = client
        .recv_packet_timeout(Duration::from_secs(1))
        .unwrap()
        .expect("reverse warmup packet delivered");

    // Measure 500 live encrypted UDP packets end-to-end across TX thread + kernel + RX thread.
    let payload_len = 1200usize;
    let count = 500u16;
    let (allocs, bytes) = measure_allocs(|| {
        for i in 0..count {
            let seq = i + 2;
            let mut pkt = client.pool().try_acquire().expect("pool ready");
            WireHeader {
                stream_id: 0,
                packet_seq: seq,
                frame_id: u32::from(seq),
                ..WireHeader::default()
            }
            .encode_into(pkt.as_full_mut())
            .unwrap();
            pkt.as_full_mut()[USP_HEADER_LEN..USP_HEADER_LEN + payload_len].fill(0x2A);
            pkt.set_len(USP_HEADER_LEN + payload_len);
            client.send_packet(pkt).unwrap();

            let rx = loop {
                if let Some(p) = server.try_recv_packet().unwrap() {
                    break p;
                }
                std::hint::spin_loop();
            };
            debug_assert_eq!(rx.payload().len(), payload_len);
            black_box(rx.payload());
            drop(rx);
        }

        // Also send a 16-packet uniform burst back-to-back to exercise live TX GSO batching
        // and RX 64 KiB GRO scratch unpacking with zero steady-state allocations.
        let burst = 16u16;
        for j in 0..burst {
            let seq = count + j + 2;
            let mut pkt = client.pool().try_acquire().expect("pool ready");
            WireHeader {
                stream_id: 0,
                packet_seq: seq,
                frame_id: u32::from(seq),
                ..WireHeader::default()
            }
            .encode_into(pkt.as_full_mut())
            .unwrap();
            pkt.as_full_mut()[USP_HEADER_LEN..USP_HEADER_LEN + payload_len].fill(0x5B);
            pkt.set_len(USP_HEADER_LEN + payload_len);
            client.send_packet(pkt).unwrap();
        }
        let mut burst_rx = 0u16;
        let deadline = Instant::now() + Duration::from_secs(2);
        while burst_rx < burst {
            if let Some(rx) = server.try_recv_packet().unwrap() {
                debug_assert_eq!(rx.payload().len(), payload_len);
                black_box(rx.payload());
                drop(rx);
                burst_rx += 1;
                client.on_gso_sack_feedback(0, count + burst_rx + 1, u64::MAX);
            } else {
                assert!(Instant::now() < deadline, "zero-alloc burst timed out");
                std::hint::spin_loop();
            }
        }
    });

    client.shutdown();
    server.shutdown();

    assert_eq!(
        allocs, 0,
        "live encrypted UDP loopback allocated {allocs} times ({bytes} bytes) across {count} packets!"
    );
    assert_eq!(bytes, 0);
    println!(
        "[ZERO-ALLOC] Live Encrypted UDP Loopback ({count}x {payload_len}B across OS TX/RX threads): allocs=0 bytes=0"
    );
}
