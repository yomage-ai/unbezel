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
    sync::atomic::{AtomicBool, AtomicUsize, Ordering},
    time::{Duration, Instant},
};

use unbezel_stream_transport::{
    CipherSuite, LAN_JUMBO_MTU_BYTES, MediaCipher, MicrosecondPacer, MtuAction, MtuConfig,
    MtuDiscovery, PacerHook, PacketPool, PollMode, RttTracker, SessionRole, USP_CRYPTO_OVERHEAD,
    USP_HEADER_LEN, UdpMediaTransport, UdpTransportConfig, WireHeader,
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
}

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

    // Send 1 warmup packet so both dedicated OS threads finish startup and enter steady-state loops.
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
