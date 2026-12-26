//! USP (Unbezel Stream Protocol v1) deterministic, performance, isolation, and hardware gates.
//!
//! - **Deterministic USP Gates** (always enforced in `cargo test -p unbezel-perf` & `unbezel-perf`):
//!   - `usp.header_wire_bytes`: exact 16-byte Little-Endian wire header (`<= 16 B`)
//!   - `usp.zero_alloc_hot_path`: strict `0 allocs` across steady-state USP header/nonce,
//!     AES-128-GCM in-place seal/open, Cauchy RS FEC, `FrameRingReassembler` + `UspCc`,
//!     and `HybridEncoder` scroll/idle + `Compositor`
//! - **Release USP Performance & Comparative Gates** (enforced in `--release` via `cargo perf-gate`):
//!   - `usp.header_throughput_mpps`: header + deterministic AEAD nonce encode/decode rate (`M/s`)
//!   - `usp.fec_cauchy_k16_m4_gbps`: 4-erasure Cauchy RS FEC recovery throughput (`GB/s`)
//!   - `usp.reassembler_cc_mpps`: `FrameRingReassembler` + `UspCc` packet rate (`M/s`)
//!   - `usp.hybrid_scroll_vs_20mbps_x`: 1080p60 IDE scroll reduction vs 20 Mbps video (0 px err, 0 B idle)
//!   - `usp.hybrid_scroll_vs_png_x`: 1080p60 IDE scroll reduction vs Unbezel legacy `encode_rgba_png`
//!   - `usp.udp_zero_rtt_setup_ms`: 0-RTT HKDF + tuned UDP + first encrypted packet setup (`ms`)
//!   - `usp.udp_encrypted_rtt_p99_us`: encrypted AES-128-GCM UDP loopback RTT p99 (`us`)
//!   - `usp.chaos_5pct_freeze_frames`: 10,000-frame 5% loss + 5 ms jitter chaos sim vs NACK+PLI
//!   - `usp.concurrent_pointer_isolation_p99_us`: real QUIC `PointerDelta` RTT p99 under concurrent >= 200 Mbps encrypted USP UDP stream
//!   - `usp.e2e_hw_videotoolbox_p50_ms`: macOS hardware `VideoToolbox` HEVC 1080p60 NV12 -> AES-128-GCM UDP -> `IOSurface` E2E p50 (`ms`)

use std::{
    hint::black_box,
    net::{Ipv4Addr, SocketAddr},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use tokio::time::timeout;
use unbezel_platform::capture::encode_rgba_png;
use unbezel_proto::{
    DatagramFrame, DeviceCapabilities, DeviceId, DeviceInfo, DeviceRole, DisplaySpec, Platform,
};
use unbezel_stream_core::{
    CcFeedback, ChaosConfig, ChaosNetwork, DecoderFeedback, FLAG_END_OF_FRAME, FLAG_END_OF_SLICE,
    FecDecoder, FecEncoder, FrameRingReassembler, IngestEvent, LinkProfile, LtrConfig,
    LtrController, PacketMeta, ReassemblerConfig, SlicePacer, UspCc, UspCcConfig, XorShift64Star,
};
use unbezel_stream_hybrid::{
    HybridConfig, HybridEncoder, apply_frame_plan,
    compositor::Compositor,
    tile::PixelFormat,
    workload::{BASELINE_VIDEO_BPS, DesktopScene},
};
use unbezel_stream_proto::{
    CodecMode, HEADER_LEN, MEDIA_OVERHEAD_LEN, PacketFlags, PacketHeader, PacketType,
    build_aead_nonce_from_wire, decode_header, encode_header_into, frame_id_wrapping_add,
};
use unbezel_stream_transport::{
    CipherSuite, MediaCipher, MicrosecondPacer, PacerHook, PacketPool, PollMode, RX_BURST_MAX,
    STANDARD_MTU_BYTES, SessionRole, USP_HEADER_LEN, UdpMediaTransport, UdpTransportConfig,
    WireHeader,
};
use unbezel_transport::{NodeIdentity, PeerSession, QuicConfig, QuicNode, TrustStore};

use crate::{
    alloc_counter::{AllocStats, measure_allocations},
    budget::{GateCategory, GateCheckResult, GateStatus, GateValue, M0Budget},
};

/// Runs deterministic USP wire-contract and zero-allocation hot-path gates.
///
/// Safe and exact in both debug and release builds. Requires `CountingAlloc`
/// installed as `#[global_allocator]` in the caller binary or test harness.
pub fn run_usp_deterministic_gates(budget: &M0Budget) -> Vec<GateCheckResult> {
    vec![
        check_usp_header_wire_bytes(budget),
        check_usp_zero_alloc_hot_path(budget),
    ]
}

/// Runs release-mode USP throughput, comparative compression, network, chaos,
/// cross-plane isolation, and macOS hardware pipeline gates.
pub fn run_usp_release_gates(budget: &M0Budget, enforce_in_debug: bool) -> Vec<GateCheckResult> {
    if cfg!(debug_assertions) && !enforce_in_debug {
        return vec![GateCheckResult {
            name: "usp.release_required".to_owned(),
            category: GateCategory::StreamUsp,
            measured: GateValue::ZERO,
            unit: "-".to_owned(),
            target: GateValue::ZERO,
            hard_gate: GateValue::ZERO,
            lower_is_better: true,
            detail: "run with `cargo perf-gate` (--release) to enforce USP performance gates"
                .to_owned(),
            status: GateStatus::SkippedDebug,
        }];
    }

    let hdr_tput = measure_header_throughput(budget);
    let fec_gbps = measure_fec_cauchy_k16_m4(budget);
    let reasm_cc = measure_reassembler_cc_mpps(budget);
    let [hybrid_vs_20m, hybrid_vs_png] = measure_hybrid_scroll_comparative(budget);
    let zero_rtt_ms = measure_udp_zero_rtt_setup(budget);
    let udp_rtt_us = measure_udp_encrypted_rtt(budget);
    let chaos_freezes = measure_chaos_5pct_freeze_frames(budget);
    let pointer_iso = measure_concurrent_pointer_isolation(budget);
    let hw_vt_e2e = measure_e2e_hw_videotoolbox(budget);

    vec![
        hdr_tput,
        fec_gbps,
        reasm_cc,
        hybrid_vs_20m,
        hybrid_vs_png,
        zero_rtt_ms,
        udp_rtt_us,
        chaos_freezes,
        pointer_iso,
        hw_vt_e2e,
    ]
}

// ---------------------------------------------------------------------------
// Deterministic Gate 1: usp.header_wire_bytes
// ---------------------------------------------------------------------------

fn check_usp_header_wire_bytes(budget: &M0Budget) -> GateCheckResult {
    let header = PacketHeader::new(
        PacketType::VideoSlice,
        PacketFlags::KEYFRAME | PacketFlags::ENCRYPTED | PacketFlags::END_OF_SLICE,
        3,
        2,
        1,
        CodecMode::Hevc,
        0x1234,
        0x00AB_CDEF,
        5,
        16,
        4,
        987_654,
    );
    let mut wire = [0u8; 64];
    let encoded_len = encode_header_into(&header, &mut wire).expect("encode USP header");
    let decoded = decode_header(&wire[..encoded_len]).expect("decode USP header");
    let roundtrip_ok =
        decoded == header && encoded_len == HEADER_LEN && MEDIA_OVERHEAD_LEN == HEADER_LEN + 16;

    let measured = if roundtrip_ok {
        encoded_len as u64
    } else {
        u64::MAX
    };
    let hard = budget.max_usp_header_wire_bytes as u64;

    eval_upper_u64(
        "usp.header_wire_bytes",
        GateCategory::WireSize,
        measured,
        "B",
        hard,
        hard,
        format!(
            "exact {HEADER_LEN}B LE header + 16B AEAD tag + 0B wire nonce ({MEDIA_OVERHEAD_LEN}B total, roundtrip_ok={roundtrip_ok})"
        ),
    )
}

// ---------------------------------------------------------------------------
// Deterministic Gate 2: usp.zero_alloc_hot_path
// ---------------------------------------------------------------------------

fn check_usp_zero_alloc_hot_path(budget: &M0Budget) -> GateCheckResult {
    let hdr_stats = audit_usp_header_allocs();
    let aead_stats = audit_usp_aead_allocs();
    let fec_stats = audit_usp_fec_allocs();
    let core_stats = audit_usp_reassembler_cc_allocs();
    let (hybrid_stats, hybrid_ok) = audit_usp_hybrid_allocs();

    let total_allocs = hdr_stats.alloc_count
        + aead_stats.alloc_count
        + fec_stats.alloc_count
        + core_stats.alloc_count
        + hybrid_stats.alloc_count;
    let total_bytes = hdr_stats.alloc_bytes
        + aead_stats.alloc_bytes
        + fec_stats.alloc_bytes
        + core_stats.alloc_bytes
        + hybrid_stats.alloc_bytes;

    let measured = if hybrid_ok {
        total_allocs as u64
    } else {
        u64::MAX
    };
    let hard = budget.max_usp_hot_path_allocs as u64;

    eval_upper_u64(
        "usp.zero_alloc_hot_path",
        GateCategory::ZeroAlloc,
        measured,
        "allocs",
        0,
        hard,
        format!(
            "hdr={} aead={} fec={} reasm+cc={} hybrid={} ({total_bytes} B, hybrid_bit_exact={hybrid_ok})",
            hdr_stats.alloc_count,
            aead_stats.alloc_count,
            fec_stats.alloc_count,
            core_stats.alloc_count,
            hybrid_stats.alloc_count,
        ),
    )
}

fn audit_usp_header_allocs() -> AllocStats {
    let mut header = PacketHeader::new(
        PacketType::VideoSlice,
        PacketFlags::ENCRYPTED | PacketFlags::END_OF_SLICE,
        1,
        0,
        2,
        CodecMode::Hevc,
        0,
        0,
        0,
        16,
        4,
        1_000,
    );
    let salt = [0x11, 0x22, 0x33, 0x44];
    let mut wire = [0u8; HEADER_LEN];

    let (acc, stats) = measure_allocations(|| {
        let mut acc = 0u64;
        for i in 0..500u64 {
            header.packet_seq = i as u16;
            header.frame_id = (i as u32) & 0x00FF_FFFF;
            header.sym_idx = (i & 0x0F) as u8;
            header.capture_ts_us = header.capture_ts_us.wrapping_add(16);
            let n = encode_header_into(black_box(&header), black_box(&mut wire))
                .expect("encode USP header");
            let nonce = build_aead_nonce_from_wire(black_box(&wire), salt);
            let dec = decode_header(black_box(&wire[..n])).expect("decode USP header");
            acc = acc
                .wrapping_add(u64::from(dec.frame_id))
                .wrapping_add(u64::from(nonce[11]));
        }
        black_box(acc)
    });
    assert_ne!(acc, 0);
    stats
}

fn audit_usp_aead_allocs() -> AllocStats {
    let exporter = [0x9Au8; 32];
    let session_id = b"usp-perf-zero-alloc";
    let pool = PacketPool::new(16, STANDARD_MTU_BYTES);
    let client = MediaCipher::from_exporter_secret(
        &exporter,
        session_id,
        SessionRole::Initiator,
        CipherSuite::Aes128Gcm,
    )
    .expect("client cipher");
    let mut server = MediaCipher::from_exporter_secret(
        &exporter,
        session_id,
        SessionRole::Responder,
        CipherSuite::Aes128Gcm,
    )
    .expect("server cipher");

    let payload_len = 1200usize;
    let payload_seed = vec![0x5Au8; payload_len];

    let ((), stats) = measure_allocations(|| {
        for i in 0..200u32 {
            let mut pkt = pool.try_acquire().expect("pool buffer");
            let hdr = WireHeader {
                packet_type: 0,
                stream_id: 0,
                slice_id: (i % 4) as u8,
                packet_seq: (i as u16).wrapping_add(1),
                frame_id: i / 16,
                sym_idx: (i % 16) as u8,
                data_k: 16,
                parity_m: 4,
                capture_ts_us: i * 100,
                ..WireHeader::default()
            };
            hdr.encode_into(pkt.as_full_mut()).expect("encode hdr");
            pkt.as_full_mut()[USP_HEADER_LEN..USP_HEADER_LEN + payload_len]
                .copy_from_slice(&payload_seed);
            let wire_len = client
                .seal_in_place(pkt.as_full_mut(), payload_len)
                .expect("seal in place");
            let opened_len = server
                .open_in_place(&mut pkt.as_full_mut()[..wire_len])
                .expect("open in place");
            assert_eq!(opened_len, payload_len);
            black_box(&pkt.as_full_mut()[USP_HEADER_LEN..USP_HEADER_LEN + opened_len]);
        }
    });
    stats
}

fn audit_usp_fec_allocs() -> AllocStats {
    let k = 16usize;
    let m = 4usize;
    let sym_len = 1200usize;
    let mut enc = FecEncoder::new(k, m).expect("fec encoder");
    let mut dec = FecDecoder::new(k, m, sym_len).expect("fec decoder");

    let original: Vec<Vec<u8>> = (0..k)
        .map(|j| {
            (0..sym_len)
                .map(|i| ((i * 13 + j * 37) & 0xFF) as u8)
                .collect()
        })
        .collect();
    let mut work_data = original.clone();
    let mut parity = vec![vec![0u8; sym_len]; m];
    let mut data_present = vec![true; k];
    let parity_present = vec![true; m];

    let ((), stats) = measure_allocations(|| {
        for round in 0..16usize {
            enc.encode_parity(&original, &mut parity).expect("encode");
            data_present.fill(true);
            let erasures: &[usize] = if round.is_multiple_of(2) {
                &[5]
            } else {
                &[0, 4, 8, 12]
            };
            for &e in erasures {
                work_data[e].fill(0);
                data_present[e] = false;
            }
            let recovered = dec
                .recover_missing(&mut work_data, &mut data_present, &parity, &parity_present)
                .expect("recover");
            assert_eq!(recovered, erasures.len());
        }
    });
    assert_eq!(work_data, original);
    stats
}

fn audit_usp_reassembler_cc_allocs() -> AllocStats {
    let k = 16usize;
    let m = 4usize;
    let sym_len = 1200usize;
    let mut enc = FecEncoder::new(k, m).expect("fec enc");
    let mut reasm = FrameRingReassembler::new(ReassemblerConfig {
        slot_count: 8,
        max_data_k: k,
        max_parity_m: m,
        max_symbol_bytes: sym_len,
    })
    .expect("reassembler");
    let mut cc = UspCc::new(UspCcConfig::default());
    let mut tx_cc = UspCc::new(UspCcConfig::default());

    let data: Vec<Vec<u8>> = (0..k)
        .map(|j| {
            (0..sym_len)
                .map(|i| ((i * 7 + j * 23) & 0xFF) as u8)
                .collect()
        })
        .collect();
    let mut parity = vec![vec![0u8; sym_len]; m];
    enc.encode_parity(&data, &mut parity).expect("encode");
    let mut out_frame = vec![0u8; k * sym_len];
    let mut seq = 0u16;

    let (completed, stats) = measure_allocations(|| {
        let mut completed = 0u32;
        for fid in 0..32u32 {
            let base_ts = u64::from(fid) * 16_667;
            let drop_two = !fid.is_multiple_of(2);
            for sym_idx in 0..(k + m) {
                if drop_two && (sym_idx == 2 || sym_idx == 11) {
                    seq = seq.wrapping_add(1);
                    continue;
                }
                let payload = if sym_idx < k {
                    &data[sym_idx]
                } else {
                    &parity[sym_idx - k]
                };
                let mut flags = 0;
                if sym_idx < k && sym_idx % 4 == 3 {
                    flags |= FLAG_END_OF_SLICE;
                }
                if sym_idx + 1 == k {
                    flags |= FLAG_END_OF_FRAME;
                }
                let meta = PacketMeta {
                    frame_id: fid,
                    slice_id: if sym_idx < k { (sym_idx / 4) as u8 } else { 0 },
                    sym_idx: sym_idx as u8,
                    data_k: k as u8,
                    parity_m: m as u8,
                    packet_seq: seq,
                    capture_ts_us: (base_ts + (sym_idx as u64) * 50) as u32,
                    flags,
                };
                seq = seq.wrapping_add(1);
                let rx_ts = base_ts + (sym_idx as u64) * 50 + 600;
                cc.on_packet_received(meta, rx_ts, payload.len());
                if let IngestEvent::FrameReady(done) =
                    reasm.ingest_packet(meta, payload, rx_ts).expect("ingest")
                {
                    let n = reasm
                        .copy_frame_into(done.slot_idx, &mut out_frame)
                        .expect("copy frame");
                    assert_eq!(n, k * sym_len);
                    completed += 1;
                }
            }
            let fb = cc.build_feedback(base_ts + 4_000);
            tx_cc.on_feedback(CcFeedback {
                recv_ts_us: fb.recv_ts_us,
                queue_delay_us: fb.queue_delay_us,
                delay_gradient: fb.delay_gradient,
                delivery_rate_bps: fb.delivery_rate_bps,
                loss_rate: fb.loss_rate,
                recent_max_burst: fb.recent_max_burst,
            });
            black_box(tx_cc.recommend_fec(k as u8));
        }
        completed
    });
    assert_eq!(completed, 32);
    stats
}

fn audit_usp_hybrid_allocs() -> (AllocStats, bool) {
    const W: u32 = 1920;
    const H: u32 = 1080;
    let fmt = PixelFormat::Rgba8;

    let mut scenes = Vec::with_capacity(6);
    for step in 0..6u32 {
        let mut s = DesktopScene::new(W, H, fmt);
        s.render_ide(step * 4, 0, false, None, None);
        scenes.push(s);
    }

    let mut encoder = HybridEncoder::new(W, H, fmt, HybridConfig::default()).expect("hybrid enc");
    let mut compositor = Compositor::new(W, H, fmt).expect("compositor");

    // Warmup initial keyframe + first scroll delta outside measurement window.
    let p0 = encoder.encode_frame(scenes[0].view(), &[]).expect("f0");
    apply_frame_plan(&mut compositor, p0).expect("apply f0");
    let p1 = encoder.encode_frame(scenes[1].view(), &[]).expect("f1");
    apply_frame_plan(&mut compositor, p1).expect("apply f1");

    let (all_ok, stats) = measure_allocations(|| {
        let mut blits_seen = 0usize;
        for scene in &scenes[2..6] {
            let plan = encoder
                .encode_frame(black_box(scene.view()), &[])
                .expect("scroll encode");
            black_box(plan.wire_bytes());
            if let unbezel_stream_hybrid::FramePlan::Update(u) = plan {
                blits_seen += u.blits().len();
            }
            apply_frame_plan(&mut compositor, black_box(plan)).expect("scroll apply");
        }
        let mut idle_ok = true;
        for _ in 0..3 {
            let plan = encoder
                .encode_frame(black_box(scenes[5].view()), &[])
                .expect("idle encode");
            idle_ok &= plan.is_idle() && plan.wire_bytes() == 0;
            apply_frame_plan(&mut compositor, black_box(plan)).expect("idle apply");
        }
        idle_ok && blits_seen >= 4
    });

    let bit_exact = all_ok && compositor.pixel_diff_count(scenes[5].pixels()) == 0;
    (stats, bit_exact)
}

// ---------------------------------------------------------------------------
// Release Gate 3: usp.header_throughput_mpps
// ---------------------------------------------------------------------------

fn measure_header_throughput(budget: &M0Budget) -> GateCheckResult {
    const WARMUP: u64 = 50_000;
    const ITERS: u64 = 5_000_000;

    let salt = black_box([0xA1, 0xB2, 0xC3, 0xD4]);
    let mut header = PacketHeader::new(
        PacketType::VideoSlice,
        PacketFlags::ENCRYPTED | PacketFlags::END_OF_SLICE,
        2,
        1,
        0,
        CodecMode::Hevc,
        0,
        0,
        0,
        16,
        2,
        1_000_000,
    );
    let mut wire = [0u8; HEADER_LEN];

    for i in 0..WARMUP {
        header.packet_seq = i as u16;
        header.frame_id = frame_id_wrapping_add(header.frame_id, 1);
        let n = encode_header_into(black_box(&header), black_box(&mut wire)).expect("warmup enc");
        let nonce = black_box(build_aead_nonce_from_wire(black_box(&wire), salt));
        let dec = decode_header(black_box(&wire[..n])).expect("warmup dec");
        black_box((nonce, dec));
    }

    let t0 = Instant::now();
    let mut acc = 0u64;
    for i in 0..ITERS {
        header.packet_seq = i as u16;
        header.frame_id = (i as u32) & 0x00FF_FFFF;
        header.sym_idx = (i & 0x0F) as u8;
        header.capture_ts_us = header.capture_ts_us.wrapping_add(8);

        let n = encode_header_into(black_box(&header), black_box(&mut wire)).expect("encode");
        let nonce = black_box(build_aead_nonce_from_wire(black_box(&wire), salt));
        let dec = decode_header(black_box(&wire[..n])).expect("decode");
        acc = acc
            .wrapping_add(u64::from(nonce[11]))
            .wrapping_add(u64::from(dec.frame_id))
            .wrapping_add(u64::from(dec.capture_ts_us));
    }
    let elapsed = t0.elapsed();
    assert_ne!(black_box(acc), 0);

    let secs = elapsed.as_secs_f64().max(1e-9);
    let mpps = (ITERS as f64) / secs / 1e6;
    let ns_per_op = (secs * 1e9) / (ITERS as f64);

    eval_lower_f64(
        "usp.header_throughput_mpps",
        GateCategory::StreamUsp,
        mpps,
        "M/s",
        budget.target_usp_header_throughput_mpps,
        budget.min_usp_header_throughput_mpps,
        format!(
            "{ITERS} hdr+nonce enc/dec ops in {:.1}ms ({ns_per_op:.2} ns/op)",
            secs * 1e3
        ),
    )
}

// ---------------------------------------------------------------------------
// Release Gate 4: usp.fec_cauchy_k16_m4_gbps
// ---------------------------------------------------------------------------

fn measure_fec_cauchy_k16_m4(budget: &M0Budget) -> GateCheckResult {
    const K: usize = 16;
    const M: usize = 4;
    const SYM_LEN: usize = 1452;
    const ITERS: usize = 6_000;
    const ERASED: [usize; 4] = [0, 3, 6, 9];

    let mut enc = FecEncoder::new(K, M).expect("fec encoder");
    let mut dec = FecDecoder::new(K, M, SYM_LEN).expect("fec decoder");

    let data: Vec<Vec<u8>> = (0..K)
        .map(|j| {
            (0..SYM_LEN)
                .map(|i| ((i * 31 + j * 17 + 5) & 0xFF) as u8)
                .collect()
        })
        .collect();
    let mut parity = vec![vec![0u8; SYM_LEN]; M];

    for _ in 0..30 {
        enc.encode_parity(&data, &mut parity).expect("warmup enc");
    }

    let source_bytes_total = (ITERS as f64) * (K as f64) * (SYM_LEN as f64);

    let t_enc = Instant::now();
    for _ in 0..ITERS {
        enc.encode_parity(black_box(&data), black_box(&mut parity))
            .expect("fec enc");
    }
    let enc_gbps = source_bytes_total / t_enc.elapsed().as_secs_f64().max(1e-9) / 1e9;

    let mut rx_data = data.clone();
    let mut data_present = vec![true; K];
    let parity_present = vec![true; M];

    for _ in 0..20 {
        data_present.fill(true);
        for &e in &ERASED {
            data_present[e] = false;
        }
        dec.recover_missing(&mut rx_data, &mut data_present, &parity, &parity_present)
            .expect("warmup dec");
    }

    for &e in &ERASED {
        rx_data[e].fill(0xDE);
    }

    let t_dec = Instant::now();
    for _ in 0..ITERS {
        data_present.fill(true);
        for &e in &ERASED {
            data_present[e] = false;
        }
        let recovered = dec
            .recover_missing(
                black_box(&mut rx_data),
                black_box(&mut data_present),
                black_box(&parity),
                black_box(&parity_present),
            )
            .expect("fec dec");
        black_box(recovered);
    }
    let dec_secs = t_dec.elapsed().as_secs_f64().max(1e-9);
    let bit_exact = rx_data == data;
    let dec_gbps = if bit_exact {
        source_bytes_total / dec_secs / 1e9
    } else {
        0.0
    };

    eval_lower_f64(
        "usp.fec_cauchy_k16_m4_gbps",
        GateCategory::StreamUsp,
        dec_gbps,
        "GB/s",
        budget.target_usp_fec_cauchy_k16_m4_gbps,
        budget.min_usp_fec_cauchy_k16_m4_gbps,
        format!(
            "K={K} M={M} 4-erasure dec={dec_gbps:.2} GB/s | enc={enc_gbps:.2} GB/s | {SYM_LEN}B sym, bit_exact={bit_exact}"
        ),
    )
}

// ---------------------------------------------------------------------------
// Release Gate 5: usp.reassembler_cc_mpps
// ---------------------------------------------------------------------------

fn measure_reassembler_cc_mpps(budget: &M0Budget) -> GateCheckResult {
    const K: usize = 16;
    const SYM_LEN: usize = 1200;
    const WARMUP_FRAMES: u32 = 1_000;
    const FRAMES: u32 = 50_000;

    let mut reasm = FrameRingReassembler::new(ReassemblerConfig {
        slot_count: 8,
        max_data_k: K,
        max_parity_m: 4,
        max_symbol_bytes: SYM_LEN,
    })
    .expect("reassembler");
    let mut cc = UspCc::new(UspCcConfig::default());
    let payload = [0x5Au8; SYM_LEN];
    let mut seq = 0u16;

    for fid in 0..WARMUP_FRAMES {
        let _ = feed_reassembler_frame(&mut reasm, &mut cc, fid, K, &payload, &mut seq);
    }

    let mut completed = 0u64;
    let t0 = Instant::now();
    for offset in 0..FRAMES {
        let fid = WARMUP_FRAMES + offset;
        if feed_reassembler_frame(&mut reasm, &mut cc, fid, K, &payload, &mut seq) {
            completed += 1;
        }
    }
    let elapsed = t0.elapsed();
    let total_packets = u64::from(FRAMES) * (K as u64);
    let secs = elapsed.as_secs_f64().max(1e-9);
    let all_ok = completed == u64::from(FRAMES);
    let mpps = if all_ok {
        (total_packets as f64) / secs / 1e6
    } else {
        0.0
    };
    let ns_per_pkt = (secs * 1e9) / (total_packets as f64);
    black_box((cc.target_bitrate_bps(), reasm.stats().frames_clean));

    eval_lower_f64(
        "usp.reassembler_cc_mpps",
        GateCategory::StreamUsp,
        mpps,
        "M/s",
        budget.target_usp_reassembler_cc_mpps,
        budget.min_usp_reassembler_cc_mpps,
        format!(
            "{total_packets} pkts ({completed}/{FRAMES} frames) in {:.1}ms ({ns_per_pkt:.1} ns/pkt)",
            secs * 1e3
        ),
    )
}

fn feed_reassembler_frame(
    reasm: &mut FrameRingReassembler,
    cc: &mut UspCc,
    fid: u32,
    k: usize,
    payload: &[u8],
    seq: &mut u16,
) -> bool {
    let base_ts = u64::from(fid) * 16_667;
    let mut ready = false;
    for sym in 0..k {
        let mut flags = 0;
        if sym % 4 == 3 {
            flags |= FLAG_END_OF_SLICE;
        }
        if sym + 1 == k {
            flags |= FLAG_END_OF_FRAME;
        }
        let meta = PacketMeta {
            frame_id: fid,
            slice_id: (sym / 4) as u8,
            sym_idx: sym as u8,
            data_k: k as u8,
            parity_m: 4,
            packet_seq: *seq,
            capture_ts_us: (base_ts + (sym as u64) * 50) as u32,
            flags,
        };
        *seq = seq.wrapping_add(1);
        let rx_ts = base_ts + (sym as u64) * 50 + 500;
        cc.on_packet_received(black_box(meta), black_box(rx_ts), payload.len());
        let ev = reasm
            .ingest_packet(black_box(meta), black_box(payload), black_box(rx_ts))
            .expect("ingest packet");
        if matches!(ev, IngestEvent::FrameReady(_)) {
            ready = true;
        }
    }
    ready
}

// ---------------------------------------------------------------------------
// Release Gates 6 & 7: usp.hybrid_scroll_vs_20mbps_x & usp.hybrid_scroll_vs_png_x
// ---------------------------------------------------------------------------

fn measure_hybrid_static_idle(
    encoder: &mut HybridEncoder,
    compositor: &mut Compositor,
    scene: &DesktopScene,
    idle_frames: usize,
) -> (usize, usize, usize) {
    let mut idle_wire_bytes = 0usize;
    let mut idle_count = 0usize;
    let mut pixel_errors = 0usize;
    for _ in 0..idle_frames {
        let plan = encoder
            .encode_frame(black_box(scene.view()), &[])
            .expect("idle");
        if plan.is_idle() {
            idle_count += 1;
        }
        idle_wire_bytes += plan.wire_bytes();
        apply_frame_plan(compositor, plan).expect("apply idle");
        pixel_errors += compositor.pixel_diff_count(scene.pixels());
    }
    (idle_count, idle_wire_bytes, pixel_errors)
}

fn measure_hybrid_scroll_comparative(budget: &M0Budget) -> [GateCheckResult; 2] {
    const W: u32 = 1920;
    const H: u32 = 1080;
    const FPS: u32 = 60;
    const SCROLL_FRAMES: usize = 60;
    const IDLE_FRAMES: usize = 10;
    const PNG_SAMPLE_STEPS: [usize; 4] = [1, 20, 40, 60];

    let fmt = PixelFormat::Rgba8;
    let mut scene = DesktopScene::new(W, H, fmt);
    let mut encoder = HybridEncoder::new(W, H, fmt, HybridConfig::default()).expect("hybrid enc");
    let mut compositor = Compositor::new(W, H, fmt).expect("compositor");

    // Frame 0: initial keyframe to establish persistent framebuffer.
    scene.render_ide(0, 0, false, None, None);
    let plan0 = encoder.encode_frame(scene.view(), &[]).expect("frame 0");
    apply_frame_plan(&mut compositor, plan0).expect("apply 0");
    let mut total_pixel_errors = compositor.pixel_diff_count(scene.pixels());

    // Static idle check: 10 consecutive identical frames must emit 0 wire bytes.
    let (idle_count, idle_wire_bytes, idle_px_err) =
        measure_hybrid_static_idle(&mut encoder, &mut compositor, &scene, IDLE_FRAMES);
    total_pixel_errors += idle_px_err;

    // 60 steady-state 1080p60 smooth IDE vertical scroll frames (4 px/frame = 240 px/s).
    let mut total_wire_bytes = 0usize;
    let mut total_blits = 0usize;
    let mut encode_secs = 0.0f64;
    let mut decode_secs = 0.0f64;
    let mut png_bytes_sum = 0usize;
    let mut png_secs_sum = 0.0f64;
    let mut png_magic_ok = true;

    for step in 1..=SCROLL_FRAMES {
        scene.render_ide((step as u32) * 4, 0, false, None, None);

        if PNG_SAMPLE_STEPS.contains(&step) {
            let t_png = Instant::now();
            let png = encode_rgba_png(W, H, black_box(scene.pixels()))
                .expect("legacy encode_rgba_png on exact scroll frame");
            png_secs_sum += t_png.elapsed().as_secs_f64();
            png_magic_ok &= png.starts_with(b"\x89PNG\r\n\x1a\n");
            png_bytes_sum += black_box(png.len());
        }

        let t_enc = Instant::now();
        let plan = encoder
            .encode_frame(black_box(scene.view()), &[])
            .expect("scroll encode");
        encode_secs += t_enc.elapsed().as_secs_f64();
        total_wire_bytes += black_box(plan.wire_bytes());
        if let unbezel_stream_hybrid::FramePlan::Update(u) = plan {
            total_blits += u.blits().len();
        }

        let t_dec = Instant::now();
        apply_frame_plan(&mut compositor, black_box(plan)).expect("scroll decode");
        decode_secs += t_dec.elapsed().as_secs_f64();

        total_pixel_errors += compositor.pixel_diff_count(scene.pixels());
    }

    let avg_wire = (total_wire_bytes as f64) / (SCROLL_FRAMES as f64);
    let avg_kbps = (avg_wire * 8.0 * f64::from(FPS)) / 1000.0;
    let video_baseline_bytes = (BASELINE_VIDEO_BPS as f64) / 8.0 / f64::from(FPS);
    let avg_png_bytes = (png_bytes_sum as f64) / (PNG_SAMPLE_STEPS.len() as f64);
    let avg_png_ms = (png_secs_sum * 1000.0) / (PNG_SAMPLE_STEPS.len() as f64);
    let avg_enc_ms = (encode_secs * 1000.0) / (SCROLL_FRAMES as f64);
    let avg_dec_ms = (decode_secs * 1000.0) / (SCROLL_FRAMES as f64);

    let invariants_ok = total_pixel_errors == 0
        && idle_wire_bytes == 0
        && idle_count == IDLE_FRAMES
        && total_blits >= SCROLL_FRAMES / 2
        && png_magic_ok
        && avg_wire > 0.0;
    let ratio_20mbps = if invariants_ok {
        video_baseline_bytes / avg_wire
    } else {
        0.0
    };
    let ratio_png = if invariants_ok {
        avg_png_bytes / avg_wire
    } else {
        0.0
    };

    [
        eval_lower_f64(
            "usp.hybrid_scroll_vs_20mbps_x",
            GateCategory::StreamUsp,
            ratio_20mbps,
            "x",
            budget.target_usp_hybrid_scroll_vs_20mbps_x,
            budget.min_usp_hybrid_scroll_vs_20mbps_x,
            format!(
                "avg={avg_wire:.1} B/f ({avg_kbps:.1} kbps) vs 41.7 KB/f | enc={avg_enc_ms:.2}ms dec={avg_dec_ms:.2}ms | idle={idle_wire_bytes}B ({idle_count}/{IDLE_FRAMES}) | px_err={total_pixel_errors}"
            ),
        ),
        eval_lower_f64(
            "usp.hybrid_scroll_vs_png_x",
            GateCategory::StreamUsp,
            ratio_png,
            "x",
            budget.target_usp_hybrid_scroll_vs_png_x,
            budget.min_usp_hybrid_scroll_vs_png_x,
            format!(
                "avg={avg_wire:.1} B/f vs legacy encode_rgba_png {:.1} KB/f (png_enc={avg_png_ms:.1}ms, 4 exact 1080p frames) | px_err={total_pixel_errors}",
                avg_png_bytes / 1024.0
            ),
        ),
    ]
}

// ---------------------------------------------------------------------------
// Release Gate 8: usp.udp_zero_rtt_setup_ms
// ---------------------------------------------------------------------------

fn measure_udp_zero_rtt_setup(budget: &M0Budget) -> GateCheckResult {
    const TRIALS: usize = 9;
    let exporter = [0xC3u8; 32];
    let mut setup_us = Vec::with_capacity(TRIALS);

    for trial in 0..TRIALS {
        let session_id = format!("usp-perf-0rtt-{trial}");
        let t0 = Instant::now();

        let c_cipher = MediaCipher::from_exporter_secret(
            &exporter,
            session_id.as_bytes(),
            SessionRole::Initiator,
            CipherSuite::Aes128Gcm,
        )
        .expect("client cipher");
        let s_cipher = MediaCipher::from_exporter_secret(
            &exporter,
            session_id.as_bytes(),
            SessionRole::Responder,
            CipherSuite::Aes128Gcm,
        )
        .expect("server cipher");

        let mut s_cfg = UdpTransportConfig::new(
            SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
            SocketAddr::from((Ipv4Addr::LOCALHOST, 9)),
        );
        s_cfg.pool_capacity = 64;
        s_cfg.tx_queue_capacity = 32;
        s_cfg.rx_queue_capacity = 32;
        s_cfg.allow_peer_roaming = true;
        let server = UdpMediaTransport::bind(s_cfg, s_cipher).expect("bind server udp");

        let mut c_cfg = UdpTransportConfig::new(
            SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
            server.local_addr(),
        );
        c_cfg.pool_capacity = 64;
        c_cfg.tx_queue_capacity = 32;
        c_cfg.rx_queue_capacity = 32;
        let client = UdpMediaTransport::bind(c_cfg, c_cipher).expect("bind client udp");

        let mut pkt = client.pool().try_acquire().expect("pool pkt");
        WireHeader {
            packet_seq: 1,
            frame_id: 1,
            ..WireHeader::default()
        }
        .encode_into(pkt.as_full_mut())
        .expect("encode hdr");
        let hello = b"0rtt-first-frame";
        pkt.as_full_mut()[USP_HEADER_LEN..USP_HEADER_LEN + hello.len()].copy_from_slice(hello);
        pkt.set_len(USP_HEADER_LEN + hello.len());
        client.send_packet(pkt).expect("send 0rtt");

        let rx = server
            .recv_packet_timeout(Duration::from_secs(1))
            .expect("recv 0rtt")
            .expect("0rtt packet delivered");
        assert_eq!(rx.payload(), hello);

        setup_us.push(t0.elapsed().as_micros() as u64);
        client.shutdown();
        server.shutdown();
    }

    setup_us.sort_unstable();
    let min_ms = setup_us[0] as f64 / 1_000.0;
    let p50_ms = setup_us[setup_us.len() / 2] as f64 / 1_000.0;
    let max_ms = *setup_us.last().unwrap_or(&0) as f64 / 1_000.0;

    eval_upper_f64(
        "usp.udp_zero_rtt_setup_ms",
        GateCategory::StreamUsp,
        p50_ms,
        "ms",
        budget.target_usp_udp_zero_rtt_setup_ms,
        budget.max_usp_udp_zero_rtt_setup_ms,
        format!(
            "min={min_ms:.3}ms p50={p50_ms:.3}ms max={max_ms:.3}ms ({TRIALS} trials: HKDF + tuned UDP + 1st AES-128-GCM pkt)"
        ),
    )
}

// ---------------------------------------------------------------------------
// Release Gate 9: usp.udp_encrypted_rtt_p99_us
// ---------------------------------------------------------------------------

fn build_udp_loopback_pair(
    poll_mode: PollMode,
    pool_capacity: usize,
    session_id: &[u8],
) -> (UdpMediaTransport, UdpMediaTransport) {
    let exporter = [0x5Au8; 32];
    let c_cipher = MediaCipher::from_exporter_secret(
        &exporter,
        session_id,
        SessionRole::Initiator,
        CipherSuite::Aes128Gcm,
    )
    .expect("client cipher");
    let s_cipher = MediaCipher::from_exporter_secret(
        &exporter,
        session_id,
        SessionRole::Responder,
        CipherSuite::Aes128Gcm,
    )
    .expect("server cipher");

    let mut s_cfg = UdpTransportConfig::new(
        SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
        SocketAddr::from((Ipv4Addr::LOCALHOST, 9)),
    );
    s_cfg.poll_mode = poll_mode;
    s_cfg.pool_capacity = pool_capacity;
    s_cfg.tx_queue_capacity = pool_capacity / 2;
    s_cfg.rx_queue_capacity = pool_capacity / 2;
    s_cfg.allow_peer_roaming = true;
    let server = UdpMediaTransport::bind(s_cfg, s_cipher).expect("bind server");

    let mut c_cfg = UdpTransportConfig::new(
        SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
        server.local_addr(),
    );
    c_cfg.poll_mode = poll_mode;
    c_cfg.pool_capacity = pool_capacity;
    c_cfg.tx_queue_capacity = pool_capacity / 2;
    c_cfg.rx_queue_capacity = pool_capacity / 2;
    let client = UdpMediaTransport::bind(c_cfg, c_cipher).expect("bind client");
    server.set_peer_addr(client.local_addr());

    (client, server)
}

fn spawn_usp_echo_thread(
    server: Arc<UdpMediaTransport>,
    stop: Arc<AtomicBool>,
) -> thread::JoinHandle<()> {
    thread::Builder::new()
        .name("usp-perf-echo".to_owned())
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
                            packet_type: 6,
                            stream_id: 0,
                            packet_seq: reply_seq,
                            frame_id: u32::from(reply_seq),
                            ..WireHeader::default()
                        };
                        reply_seq = reply_seq.wrapping_add(1).max(1);
                        let _ = hdr.encode_into(reply.as_full_mut());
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
        .expect("spawn usp echo thread")
}

fn measure_udp_encrypted_rtt(budget: &M0Budget) -> GateCheckResult {
    const PAYLOAD_LEN: usize = 1200;
    const WARMUP: u16 = 100;
    const SAMPLES: u16 = 500;

    let mode = PollMode::SpinYield {
        spin_iters: 2048,
        yield_iters: 32,
        idle_sleep: Duration::from_micros(100),
    };
    let (client, server) = build_udp_loopback_pair(mode, 256, b"usp-perf-rtt-v1");
    let server = Arc::new(server);
    let stop = Arc::new(AtomicBool::new(false));
    let echo = spawn_usp_echo_thread(Arc::clone(&server), Arc::clone(&stop));

    let mut seq = 1u16;
    let mut timed_out = false;
    for i in 0..(WARMUP + SAMPLES) {
        let mut pkt = client.pool().try_acquire().expect("pool pkt");
        WireHeader {
            packet_type: 0,
            stream_id: 0,
            packet_seq: seq,
            frame_id: u32::from(i),
            capture_ts_us: u32::from(i) * 100,
            ..WireHeader::default()
        }
        .encode_into(pkt.as_full_mut())
        .expect("encode hdr");
        pkt.as_full_mut()[USP_HEADER_LEN..USP_HEADER_LEN + 2].copy_from_slice(&seq.to_le_bytes());
        pkt.as_full_mut()[USP_HEADER_LEN + 2..USP_HEADER_LEN + PAYLOAD_LEN].fill(0xAB);
        pkt.set_len(USP_HEADER_LEN + PAYLOAD_LEN);

        let t0 = Instant::now();
        client.send_packet(pkt).expect("send rtt probe");

        let deadline = t0 + Duration::from_secs(1);
        let maybe_rx = loop {
            if let Ok(Some(p)) = client.try_recv_packet() {
                break Some(p);
            }
            if Instant::now() >= deadline {
                break None;
            }
            std::hint::spin_loop();
        };
        let Some(rx) = maybe_rx else {
            timed_out = true;
            break;
        };
        let rtt = t0.elapsed();
        assert_eq!(rx.payload().len(), PAYLOAD_LEN);
        assert_eq!(&rx.payload()[..2], &seq.to_le_bytes());
        black_box(rx.payload());

        if i >= WARMUP {
            client.telemetry_handle().record_rtt(rtt);
        }
        seq = seq.wrapping_add(1).max(1);
    }

    stop.store(true, Ordering::Release);
    server.shutdown();
    let _ = echo.join();

    let snap = client.telemetry();
    client.shutdown();

    let ok = !timed_out
        && snap.rx_decrypt_failures == 0
        && snap.rx_replay_drops == 0
        && snap.rtt.sample_count == usize::from(SAMPLES);
    let measured = if ok {
        u64::from(snap.rtt.p99_us)
    } else {
        u64::MAX
    };

    eval_upper_u64(
        "usp.udp_encrypted_rtt_p99_us",
        GateCategory::StreamUsp,
        measured,
        "us",
        budget.target_usp_udp_encrypted_rtt_p99_us,
        budget.max_usp_udp_encrypted_rtt_p99_us,
        format!(
            "min={}us p50={}us p99={}us max={}us ({SAMPLES}x {PAYLOAD_LEN}B AES-128-GCM, decrypt_err={}, replay_drop={})",
            snap.rtt.min_us,
            snap.rtt.p50_us,
            snap.rtt.p99_us,
            snap.rtt.max_us,
            snap.rx_decrypt_failures,
            snap.rx_replay_drops,
        ),
    )
}

// ---------------------------------------------------------------------------
// Release Gate 10: usp.chaos_5pct_freeze_frames
// ---------------------------------------------------------------------------

struct NackPliSummary {
    on_time: u32,
    freeze_frames: u32,
    pli_idr_spikes: u32,
    p99_latency_us: u64,
}

struct ChaosChannelParams {
    total_frames: u32,
    data_k: usize,
    frame_period_us: u64,
    base_rtt_us: u64,
    loss_rate: f64,
    jitter_us: u64,
    deadline_budget_us: u64,
    seed: u64,
}

fn simulate_nack_pli_baseline(p: &ChaosChannelParams) -> NackPliSummary {
    let mut rng = XorShift64Star::new(p.seed);
    let one_way = p.base_rtt_us / 2;
    let mut on_time = 0u32;
    let mut freeze_frames = 0u32;
    let mut pli_idr_spikes = 0u32;
    let mut latencies = Vec::with_capacity(p.total_frames as usize);
    let mut frozen_until = 0u32;

    for fid in 0..p.total_frames {
        if fid < frozen_until {
            freeze_frames += 1;
            latencies.push(p.deadline_budget_us + p.base_rtt_us);
            continue;
        }
        let mut max_arr = 0u64;
        let mut lost = 0usize;
        for _ in 0..p.data_k {
            if rng.chance(p.loss_rate) {
                lost += 1;
            } else {
                max_arr = max_arr.max(one_way + rng.next_bound(p.jitter_us + 1));
            }
        }
        if lost > 0 {
            let mut rounds = 1u64;
            let mut rem = lost;
            while rem > 0 && rounds <= 3 {
                let mut still_lost = 0;
                for _ in 0..rem {
                    if rng.chance(p.loss_rate) {
                        still_lost += 1;
                    }
                }
                if still_lost == 0 {
                    break;
                }
                rem = still_lost;
                rounds += 1;
            }
            let rtx_arr = one_way + rounds * p.base_rtt_us + rng.next_bound(p.jitter_us + 1);
            max_arr = max_arr.max(rtx_arr);
        }
        latencies.push(max_arr);
        if max_arr <= p.deadline_budget_us {
            on_time += 1;
        } else {
            freeze_frames += 1;
            pli_idr_spikes += 1;
            let stall = ((p.base_rtt_us + p.jitter_us) / p.frame_period_us).max(1) as u32;
            frozen_until = fid + 1 + stall;
        }
    }

    latencies.sort_unstable();
    NackPliSummary {
        on_time,
        freeze_frames,
        pli_idr_spikes,
        p99_latency_us: latencies[(latencies.len() * 99) / 100],
    }
}

struct UspChaosSim {
    net: ChaosNetwork<(PacketMeta, Vec<u8>)>,
    enc: FecEncoder,
    reasm: FrameRingReassembler,
    cc: UspCc,
    pacer: SlicePacer,
    ltr: LtrController,
    parity_buf: Vec<Vec<u8>>,
    pacing_times: [u64; 48],
    check_buf: Vec<u8>,
    seq: u16,
    data_k: usize,
    sym_len: usize,
}

impl UspChaosSim {
    fn new(p: &ChaosChannelParams, sym_len: usize) -> Self {
        Self {
            net: ChaosNetwork::new(ChaosConfig {
                seed: p.seed,
                base_one_way_delay_us: p.base_rtt_us / 2,
                bandwidth_bps: 150_000_000,
                max_queue_bytes: 0,
                random_loss_rate: p.loss_rate,
                gilbert_p_good_to_bad: 0.0,
                gilbert_p_bad_to_good: 1.0,
                gilbert_bad_loss_rate: 0.0,
                jitter_us: p.jitter_us,
                reorder_prob: 0.05,
                reorder_max_delay_us: 1_500,
                bandwidth_steps: Vec::new(),
            }),
            enc: FecEncoder::new(p.data_k, 32).expect("fec enc"),
            reasm: FrameRingReassembler::new(ReassemblerConfig {
                slot_count: 16,
                max_data_k: p.data_k,
                max_parity_m: 32,
                max_symbol_bytes: sym_len,
            })
            .expect("reasm"),
            cc: UspCc::new(UspCcConfig {
                profile: LinkProfile::Wifi,
                initial_bitrate_bps: 40_000_000,
                min_bitrate_bps: 4_000_000,
                max_bitrate_bps: 120_000_000,
                ..UspCcConfig::default()
            }),
            pacer: SlicePacer::new(60_000_000, 3_000, sym_len as u32),
            ltr: LtrController::new(LtrConfig::default()),
            parity_buf: vec![vec![0u8; sym_len]; 32],
            pacing_times: [0u64; 48],
            check_buf: vec![0u8; p.data_k * sym_len],
            seq: 0,
            data_k: p.data_k,
            sym_len,
        }
    }

    fn prime_probe_burst(&mut self) {
        // 0-RTT initial probe burst so USP-CC observes baseline 5% loss before frame 0.
        for i in 0..128u64 {
            let probe_meta = PacketMeta {
                frame_id: 0,
                slice_id: 0,
                sym_idx: 0,
                data_k: 1,
                parity_m: 0,
                packet_seq: self.seq,
                capture_ts_us: (i * 40) as u32,
                flags: 0,
            };
            self.seq = self.seq.wrapping_add(1);
            let _ = self.net.send(i * 40, 64, (probe_meta, Vec::new()));
        }
        while let Some(pkt) = self.net.pop_next() {
            self.cc
                .on_packet_received(pkt.payload.0, pkt.arrival_ts_us, pkt.size_bytes);
        }
    }

    fn send_frame(&mut self, fid: u32, frame_start_us: u64, src_frame: &[Vec<u8>]) {
        let _ = self.ltr.on_encode_frame(fid, frame_start_us, false);
        let parity_m = self.cc.recommend_fec(self.data_k as u8).parity_m as usize;
        self.enc
            .encode_parity(src_frame, &mut self.parity_buf[..parity_m])
            .expect("fec parity");

        let total_pkts = self.data_k + parity_m;
        self.pacer.set_pacing_rate_bps(self.cc.target_bitrate_bps());
        self.pacer.reset(frame_start_us);
        self.pacer.schedule_slice_burst(
            frame_start_us,
            total_pkts,
            self.sym_len,
            &mut self.pacing_times,
        );

        for sym in 0..total_pkts {
            let is_data = sym < self.data_k;
            let mut flags = 0;
            if is_data && sym % 4 == 3 {
                flags |= FLAG_END_OF_SLICE;
            }
            if sym + 1 == self.data_k {
                flags |= FLAG_END_OF_FRAME;
            }
            let meta = PacketMeta {
                frame_id: fid,
                slice_id: if is_data { (sym / 4) as u8 } else { 0 },
                sym_idx: sym as u8,
                data_k: self.data_k as u8,
                parity_m: parity_m as u8,
                packet_seq: self.seq,
                capture_ts_us: self.pacing_times[sym] as u32,
                flags,
            };
            self.seq = self.seq.wrapping_add(1);
            let payload = if is_data {
                src_frame[sym].clone()
            } else {
                self.parity_buf[sym - self.data_k].clone()
            };
            let _ = self
                .net
                .send(self.pacing_times[sym], self.sym_len + 32, (meta, payload));
        }
    }

    fn drain_frame(&mut self, fid: u32, deadline_us: u64, src_frame: &[Vec<u8>]) -> Option<u64> {
        let mut completed_ts = None;
        while let Some(pkt) = self.net.pop_ready(deadline_us) {
            let (meta, payload) = pkt.payload;
            self.cc
                .on_packet_received(meta, pkt.arrival_ts_us, pkt.size_bytes);
            if let IngestEvent::FrameReady(done) = self
                .reasm
                .ingest_packet(meta, &payload, pkt.arrival_ts_us)
                .expect("ingest")
                && done.frame_id == fid
            {
                let n = self
                    .reasm
                    .copy_frame_into(done.slot_idx, &mut self.check_buf)
                    .expect("copy frame");
                let exact = n == src_frame.len() * self.sym_len
                    && src_frame.iter().enumerate().all(|(j, orig)| {
                        &self.check_buf[j * self.sym_len..(j + 1) * self.sym_len] == orig.as_slice()
                    });
                if exact {
                    completed_ts = Some(done.complete_rx_ts_us);
                }
            }
        }
        completed_ts
    }
}

fn build_chaos_templates(data_k: usize, sym_len: usize) -> Vec<Vec<Vec<u8>>> {
    (0..64)
        .map(|f| {
            (0..data_k)
                .map(|j| {
                    (0..sym_len)
                        .map(|i| ((f * 53 + j * 19 + i * 7 + 3) & 0xFF) as u8)
                        .collect()
                })
                .collect()
        })
        .collect()
}

fn run_usp_chaos_sim(p: &ChaosChannelParams) -> (u64, u64, u64, u64, u64) {
    const SYM_LEN: usize = 1200;
    let mut sim = UspChaosSim::new(p, SYM_LEN);
    sim.prime_probe_burst();

    let templates = build_chaos_templates(p.data_k, SYM_LEN);
    let mut latencies = Vec::with_capacity(p.total_frames as usize);
    let mut freeze_frames = 0u64;
    let time_origin = 20_000u64;

    for fid in 0..p.total_frames {
        let frame_start_us = time_origin + u64::from(fid) * p.frame_period_us;
        let src_frame = &templates[(fid as usize) & 63];
        sim.send_frame(fid, frame_start_us, src_frame);

        if let Some(done_ts) =
            sim.drain_frame(fid, frame_start_us + p.deadline_budget_us, src_frame)
        {
            latencies.push(done_ts.saturating_sub(frame_start_us));
            sim.ltr.on_decoder_feedback(
                DecoderFeedback {
                    last_good_frame_id: fid,
                    acked_ltr_frame_id: Some(fid),
                    unrecoverable_frame_id: None,
                    decoder_reset: false,
                },
                done_ts,
            );
        } else {
            freeze_frames += 1;
            sim.ltr.on_unrecoverable_loss(fid);
        }
    }

    latencies.sort_unstable();
    let usp_p99 = if latencies.is_empty() {
        0
    } else {
        latencies[(latencies.len() * 99) / 100]
    };
    let rstats = *sim.reasm.stats();
    let nstats = *sim.net.stats();
    (
        freeze_frames,
        rstats.frames_fec_recovered,
        sim.ltr.stats().idr_fallbacks,
        usp_p99,
        nstats.dropped_random + nstats.dropped_burst,
    )
}

fn measure_chaos_5pct_freeze_frames(budget: &M0Budget) -> GateCheckResult {
    let params = ChaosChannelParams {
        total_frames: 10_000,
        data_k: 16,
        frame_period_us: 16_667,
        base_rtt_us: 12_000,
        loss_rate: 0.05,
        jitter_us: 5_000,
        deadline_budget_us: 16_500,
        seed: 0x2026_1226_CAFE_BABE,
    };

    let (freezes, fec_rec, idr_fallbacks, usp_p99_us, net_dropped) = run_usp_chaos_sim(&params);
    let baseline = simulate_nack_pli_baseline(&params);
    // Ensure the chaos channel genuinely dropped packets and triggered real 0-RTT FEC recoveries.
    let sim_valid = net_dropped >= 5_000 && fec_rec >= 3_000 && baseline.freeze_frames >= 3_000;
    let total_anomalies = if sim_valid {
        freezes + idr_fallbacks
    } else {
        u64::from(params.total_frames)
    };

    eval_upper_u64(
        "usp.chaos_5pct_freeze_frames",
        GateCategory::StreamUsp,
        total_anomalies,
        "frz",
        budget.target_usp_chaos_5pct_freeze_frames,
        budget.max_usp_chaos_5pct_freeze_frames,
        format!(
            "USP: {freezes}/{} freezes (fec_rec={fec_rec}, idr={idr_fallbacks}, dropped={net_dropped}, p99={:.1}ms) vs NACK+PLI: {}/{} freezes (on_time={}, {} PLI/IDR, p99={:.1}ms)",
            params.total_frames,
            usp_p99_us as f64 / 1000.0,
            baseline.freeze_frames,
            params.total_frames,
            baseline.on_time,
            baseline.pli_idr_spikes,
            baseline.p99_latency_us as f64 / 1000.0,
        ),
    )
}

// ---------------------------------------------------------------------------
// Release Gate 11: usp.concurrent_pointer_isolation_p99_us
// ---------------------------------------------------------------------------

struct UspFloodHandle {
    stop: Arc<AtomicBool>,
    rx_bytes: Arc<AtomicU64>,
    rx_packets: Arc<AtomicU64>,
    tx_thread: thread::JoinHandle<()>,
    rx_thread: thread::JoinHandle<()>,
    sender: Arc<UdpMediaTransport>,
    receiver: Arc<UdpMediaTransport>,
}

impl UspFloodHandle {
    fn start(target_bps: u64) -> Self {
        let mode = PollMode::SpinYield {
            spin_iters: 256,
            yield_iters: 8,
            idle_sleep: Duration::from_micros(50),
        };
        let (sender, receiver) = build_udp_loopback_pair(mode, 512, b"usp-perf-iso-flood-v1");
        let sender = Arc::new(sender);
        let receiver = Arc::new(receiver);
        let stop = Arc::new(AtomicBool::new(false));
        let rx_bytes = Arc::new(AtomicU64::new(0));
        let rx_packets = Arc::new(AtomicU64::new(0));

        let rx_thread = Self::spawn_rx(
            Arc::clone(&receiver),
            Arc::clone(&stop),
            Arc::clone(&rx_bytes),
            Arc::clone(&rx_packets),
        );
        let tx_thread = Self::spawn_tx(
            Arc::clone(&sender),
            Arc::clone(&stop),
            Arc::clone(&rx_packets),
            target_bps,
        );

        Self {
            stop,
            rx_bytes,
            rx_packets,
            tx_thread,
            rx_thread,
            sender,
            receiver,
        }
    }

    fn spawn_rx(
        rx: Arc<UdpMediaTransport>,
        stop_rx: Arc<AtomicBool>,
        bytes_ctr: Arc<AtomicU64>,
        pkts_ctr: Arc<AtomicU64>,
    ) -> thread::JoinHandle<()> {
        thread::Builder::new()
            .name("usp-iso-rx".to_owned())
            .spawn(move || {
                let mut batch = Vec::with_capacity(RX_BURST_MAX);
                while !stop_rx.load(Ordering::Acquire) {
                    batch.clear();
                    match rx.try_recv_batch(&mut batch, RX_BURST_MAX) {
                        Ok(n) if n > 0 => {
                            let mut b = 0u64;
                            for pkt in batch.drain(..) {
                                b += (pkt.payload().len() + USP_HEADER_LEN + 16) as u64;
                            }
                            bytes_ctr.fetch_add(b, Ordering::Relaxed);
                            pkts_ctr.fetch_add(n as u64, Ordering::Relaxed);
                        }
                        Ok(_) => thread::yield_now(),
                        Err(_) => break,
                    }
                }
            })
            .expect("spawn usp iso rx")
    }

    fn spawn_tx(
        tx: Arc<UdpMediaTransport>,
        stop_tx: Arc<AtomicBool>,
        pkts_rx: Arc<AtomicU64>,
        target_bps: u64,
    ) -> thread::JoinHandle<()> {
        thread::Builder::new()
            .name("usp-iso-tx".to_owned())
            .spawn(move || {
                const PAYLOAD_LEN: usize = 1400;
                let seed = vec![0x3Du8; PAYLOAD_LEN];
                let pacer = MicrosecondPacer::new(target_bps, 200);
                let mut i = 0u64;
                while !stop_tx.load(Ordering::Acquire) {
                    if i.saturating_sub(pkts_rx.load(Ordering::Relaxed)) >= 256 {
                        thread::yield_now();
                        continue;
                    }
                    let Some(mut pkt) = tx.pool().try_acquire() else {
                        thread::yield_now();
                        continue;
                    };
                    let hdr = WireHeader {
                        packet_type: 0,
                        stream_id: 0,
                        slice_id: (i % 8) as u8,
                        packet_seq: ((i + 1) & 0xFFFF) as u16,
                        frame_id: ((i / 16) & 0x00FF_FFFF) as u32,
                        sym_idx: (i % 16) as u8,
                        data_k: 16,
                        parity_m: 0,
                        capture_ts_us: (i as u32).wrapping_mul(10),
                        ..WireHeader::default()
                    };
                    let _ = hdr.encode_into(pkt.as_full_mut());
                    pkt.as_full_mut()[USP_HEADER_LEN..USP_HEADER_LEN + PAYLOAD_LEN]
                        .copy_from_slice(&seed);
                    pkt.set_len(USP_HEADER_LEN + PAYLOAD_LEN);
                    if tx.send_packet(pkt).is_err() {
                        break;
                    }
                    if i.is_multiple_of(8) {
                        let now = Instant::now();
                        let delay = pacer.pace_delay((PAYLOAD_LEN + 32) * 8, now);
                        if !delay.is_zero() {
                            // Yield-pace short sub-2ms intervals so Windows' 15.6ms timer
                            // granularity cannot throttle the >=200 Mbps media flood.
                            let wake_at = now + delay;
                            while Instant::now() < wake_at && !stop_tx.load(Ordering::Relaxed) {
                                thread::yield_now();
                            }
                        }
                    }
                    i += 1;
                }
            })
            .expect("spawn usp iso tx")
    }

    fn wait_active(&self, min_packets: u64, limit: Duration) -> bool {
        let deadline = Instant::now() + limit;
        while Instant::now() < deadline {
            if self.rx_packets.load(Ordering::Relaxed) >= min_packets {
                return true;
            }
            thread::sleep(Duration::from_millis(1));
        }
        false
    }

    fn snapshot_counters(&self) -> (u64, u64) {
        (
            self.rx_bytes.load(Ordering::Relaxed),
            self.rx_packets.load(Ordering::Relaxed),
        )
    }

    fn shutdown(self) -> u64 {
        self.stop.store(true, Ordering::Release);
        self.sender.shutdown();
        self.receiver.shutdown();
        let _ = self.tx_thread.join();
        let _ = self.rx_thread.join();
        self.receiver.telemetry().rx_decrypt_failures
    }
}

fn measure_concurrent_pointer_isolation(budget: &M0Budget) -> GateCheckResult {
    const MIN_FLOOD_MBPS: f64 = 200.0;
    const TARGET_FLOOD_BPS: u64 = 500_000_000;
    const WARMUP_PROBES: u32 = 30;
    const TIMED_PROBES: u32 = 400;

    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("build tokio runtime for USP isolation gate");

    let (rtts, usp_mbps, usp_pkts, decrypt_err, flood_ready) = rt.block_on(async {
        let win_node = QuicNode::bind(
            SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
            perf_device("usp-iso-win", Platform::Windows),
            NodeIdentity::generate("usp-iso-win").expect("win id"),
            TrustStore::allow_pairing_tofu(),
            QuicConfig::default(),
        )
        .expect("bind win quic");
        let win_addr = win_node.local_addr().expect("win addr");

        let mac_node = QuicNode::bind(
            SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
            perf_device("usp-iso-mac", Platform::MacOs),
            NodeIdentity::generate("usp-iso-mac").expect("mac id"),
            TrustStore::allow_pairing_tofu(),
            QuicConfig::default(),
        )
        .expect("bind mac quic");

        let responder = tokio::spawn({
            let n = win_node.clone();
            async move {
                if let Ok(Some(session)) = n.accept().await {
                    while let Ok(frame) = session.recv_datagram().await {
                        if let DatagramFrame::PointerDelta { seq, dx, dy } = frame {
                            let _ =
                                session.send_datagram(&DatagramFrame::PointerDelta { seq, dx, dy });
                        }
                    }
                }
            }
        });

        let mac_session = mac_node.connect(win_addr).await.expect("connect quic");

        // Start continuous >= 200 Mbps encrypted AES-128-GCM USP UDP stream on loopback.
        let flood = UspFloodHandle::start(TARGET_FLOOD_BPS);
        let flood_ready = flood.wait_active(200, Duration::from_secs(2));

        let _ = run_pointer_delta_probes(&mac_session, 1, WARMUP_PROBES).await;
        let (bytes_0, pkts_0) = flood.snapshot_counters();
        let t_win = Instant::now();
        let rtts = run_pointer_delta_probes(&mac_session, 1_000, TIMED_PROBES).await;
        let win_secs = t_win.elapsed().as_secs_f64().max(1e-9);
        let (bytes_1, pkts_1) = flood.snapshot_counters();

        let decrypt_err = flood.shutdown();
        mac_session.close("done");
        win_node.close("done");
        mac_node.close("done");
        responder.abort();

        let usp_mbps = ((bytes_1.saturating_sub(bytes_0)) as f64 * 8.0) / win_secs / 1e6;
        let usp_pkts = pkts_1.saturating_sub(pkts_0);
        (rtts, usp_mbps, usp_pkts, decrypt_err, flood_ready)
    });

    let p50 = percentile_u64(&rtts, 50);
    let p95 = percentile_u64(&rtts, 95);
    let p99 = percentile_u64(&rtts, 99);
    let max = *rtts.last().unwrap_or(&0);
    let valid = flood_ready
        && usp_mbps >= MIN_FLOOD_MBPS
        && decrypt_err == 0
        && rtts.len() == TIMED_PROBES as usize;
    let measured = if valid { p99 } else { u64::MAX };

    eval_upper_u64(
        "usp.concurrent_pointer_isolation_p99_us",
        GateCategory::StreamUsp,
        measured,
        "us",
        budget.target_usp_concurrent_pointer_isolation_p99_us,
        budget.max_usp_concurrent_pointer_isolation_p99_us,
        format!(
            "p50={p50}us p95={p95}us p99={p99}us max={max}us | concurrent USP AES-128-GCM={usp_mbps:.0} Mbps ({usp_pkts} pkts, decrypt_err={decrypt_err})"
        ),
    )
}

async fn run_pointer_delta_probes(session: &PeerSession, start_seq: u32, count: u32) -> Vec<u64> {
    let mut samples = Vec::with_capacity(count as usize);
    for offset in 0..count {
        let seq = start_seq + offset;
        let dx = if offset.is_multiple_of(2) { 4.0 } else { -4.0 };
        let t0 = Instant::now();
        session
            .send_datagram(&DatagramFrame::PointerDelta { seq, dx, dy: 1.5 })
            .expect("send PointerDelta");

        let rtt_us = timeout(Duration::from_millis(500), async {
            loop {
                if let Ok(DatagramFrame::PointerDelta { seq: r_seq, .. }) =
                    session.recv_datagram().await
                    && r_seq == seq
                {
                    return t0.elapsed().as_micros() as u64;
                }
            }
        })
        .await
        .expect("PointerDelta echo timeout");
        samples.push(rtt_us);
    }
    samples.sort_unstable();
    samples
}

// ---------------------------------------------------------------------------
// Release Gate 12: usp.e2e_hw_videotoolbox_p50_ms
// ---------------------------------------------------------------------------

#[cfg(not(target_os = "macos"))]
fn measure_e2e_hw_videotoolbox(budget: &M0Budget) -> GateCheckResult {
    skipped_unavailable_f64(
        "usp.e2e_hw_videotoolbox_p50_ms",
        GateCategory::StreamUsp,
        "ms",
        budget.target_usp_e2e_hw_videotoolbox_p50_ms,
        budget.max_usp_e2e_hw_videotoolbox_p50_ms,
        "macOS VideoToolbox hardware pipeline not applicable on this OS",
    )
}

#[cfg(target_os = "macos")]
fn measure_e2e_hw_videotoolbox(budget: &M0Budget) -> GateCheckResult {
    macos_vt_gate::run(budget)
}

#[cfg(target_os = "macos")]
mod macos_vt_gate {
    use std::{
        net::{IpAddr, Ipv4Addr, SocketAddr},
        sync::Arc,
        time::{Duration, Instant},
    };

    use unbezel_stream::{
        CipherSuite, ReceivedFrame, ReceiverConfig, SenderConfig, SessionCredentials, StreamMode,
        UspReceiver, UspSender, VideoCodec,
    };
    use unbezel_stream_hw::{
        CapturedFrame, DecodeConfig, EncodeConfig, HardwareVideoEncoder,
        PixelFormat as HwPixelFormat, SyntheticCaptureSource, VideoCaptureSource,
        mac::{MacSurface, MacVideoToolboxDecoder, MacVideoToolboxEncoder},
    };

    use super::{eval_upper_f64, skipped_unavailable_f64};
    use crate::budget::{GateCategory, GateCheckResult, M0Budget};

    const WIDTH: u32 = 1920;
    const HEIGHT: u32 = 1080;
    const FPS: u32 = 60;
    const FRAMES: usize = 36;

    struct VtRunMetrics {
        e2e_us: Vec<u64>,
        enc_us: Vec<u64>,
        wire_dec_us: Vec<u64>,
        psnr_samples: Vec<f64>,
        iosurface_hits: usize,
        wire_mbps: f64,
        pipeline_ok: bool,
    }

    fn bind_vt_loopback_pair(
        hw_enc: MacVideoToolboxEncoder,
        hw_dec: MacVideoToolboxDecoder,
    ) -> (UspSender, UspReceiver) {
        let creds = SessionCredentials::new([0x47u8; 32], [0x29u8; 16], 0)
            .expect("creds")
            .with_cipher_suite(CipherSuite::Aes128Gcm);

        let mut sender_cfg =
            SenderConfig::new(WIDTH, HEIGHT, FPS, StreamMode::UltraLowLatencyVideo);
        sender_cfg.initial_mtu = 1452;
        sender_cfg.min_fec_parity_m = 2;
        sender_cfg.cc.initial_bitrate_bps = 10_000_000;
        sender_cfg.pool_capacity = 1024;

        let mut recv_cfg =
            ReceiverConfig::new(WIDTH, HEIGHT, FPS, StreamMode::UltraLowLatencyVideo);
        recv_cfg.max_symbol_bytes = 1500;
        recv_cfg.pool_capacity = 1024;

        let loopback_zero = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0);
        let placeholder = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 9);

        let sender = UspSender::bind_udp(
            sender_cfg,
            &creds,
            loopback_zero,
            placeholder,
            Some(Box::new(hw_enc)),
        )
        .expect("bind VT sender");
        let sender_addr = sender.local_addr().expect("sender addr");
        let receiver = UspReceiver::bind_udp(
            recv_cfg,
            &creds,
            loopback_zero,
            sender_addr,
            Some(Box::new(hw_dec)),
        )
        .expect("bind VT receiver");
        sender.set_peer_addr(receiver.local_addr().expect("recv addr"));
        (sender, receiver)
    }

    fn execute_vt_pipeline(
        mut sender: UspSender,
        mut receiver: UspReceiver,
        frames: &[CapturedFrame],
        ref_bgra: &[(usize, Vec<u8>)],
    ) -> VtRunMetrics {
        let mut metrics = VtRunMetrics {
            e2e_us: Vec::with_capacity(frames.len()),
            enc_us: Vec::with_capacity(frames.len()),
            wire_dec_us: Vec::with_capacity(frames.len()),
            psnr_samples: Vec::new(),
            iosurface_hits: 0,
            wire_mbps: 0.0,
            pipeline_ok: true,
        };

        for (idx, frame) in frames.iter().enumerate() {
            let t0 = Instant::now();
            let Ok(rep) = sender.send_captured_frame(frame) else {
                metrics.pipeline_ok = false;
                break;
            };
            let t_sent = Instant::now();
            let Ok(Some(ReceivedFrame::Video { decoded, .. })) =
                receiver.poll_frame(Duration::from_secs(2))
            else {
                metrics.pipeline_ok = false;
                break;
            };
            let t_done = Instant::now();

            metrics
                .e2e_us
                .push(t_done.duration_since(t0).as_micros() as u64);
            metrics.enc_us.push(rep.encode_us);
            metrics
                .wire_dec_us
                .push(t_done.duration_since(t_sent).as_micros() as u64);

            if decoded.width == WIDTH
                && decoded.height == HEIGHT
                && decoded.surface.iosurface_id().is_some()
                && decoded.surface.is_zero_copy_gpu()
            {
                metrics.iosurface_hits += 1;
            }
            if let Some((_, ref_px)) = ref_bgra.iter().find(|(i, _)| *i == idx) {
                if let Ok(dec_bgra) = decoded.surface.read_bgra() {
                    metrics
                        .psnr_samples
                        .push(compute_rgb_psnr_db(ref_px, &dec_bgra));
                } else {
                    metrics.pipeline_ok = false;
                }
            }
        }

        metrics.wire_mbps = (sender.stats().wire_bytes_sent as f64) * 8.0
            / ((frames.len() as f64) / f64::from(FPS))
            / 1_000_000.0;
        sender.shutdown();
        receiver.shutdown();
        metrics
    }

    pub(super) fn run(budget: &M0Budget) -> GateCheckResult {
        let mut enc_cfg = EncodeConfig::low_latency(WIDTH, HEIGHT, FPS, VideoCodec::Hevc);
        enc_cfg.bitrate_bps = 10_000_000;
        let hw_enc = match MacVideoToolboxEncoder::new(enc_cfg) {
            Ok(enc) if enc.is_hardware_accelerated() => enc,
            Ok(_) => {
                return skipped_unavailable_f64(
                    "usp.e2e_hw_videotoolbox_p50_ms",
                    GateCategory::StreamUsp,
                    "ms",
                    budget.target_usp_e2e_hw_videotoolbox_p50_ms,
                    budget.max_usp_e2e_hw_videotoolbox_p50_ms,
                    "VideoToolbox HEVC encoder is software-only on this host",
                );
            }
            Err(err) => {
                return skipped_unavailable_f64(
                    "usp.e2e_hw_videotoolbox_p50_ms",
                    GateCategory::StreamUsp,
                    "ms",
                    budget.target_usp_e2e_hw_videotoolbox_p50_ms,
                    budget.max_usp_e2e_hw_videotoolbox_p50_ms,
                    format!("VideoToolbox HEVC encoder unavailable: {err}"),
                );
            }
        };

        let dec_cfg = DecodeConfig::low_latency(WIDTH, HEIGHT, VideoCodec::Hevc);
        let hw_dec = match MacVideoToolboxDecoder::new(dec_cfg) {
            Ok(dec) => dec,
            Err(err) => {
                return skipped_unavailable_f64(
                    "usp.e2e_hw_videotoolbox_p50_ms",
                    GateCategory::StreamUsp,
                    "ms",
                    budget.target_usp_e2e_hw_videotoolbox_p50_ms,
                    budget.max_usp_e2e_hw_videotoolbox_p50_ms,
                    format!("VideoToolbox HEVC decoder unavailable: {err}"),
                );
            }
        };

        let (frames, ref_bgra) = prepare_nv12_frames();
        let (sender, receiver) = bind_vt_loopback_pair(hw_enc, hw_dec);
        let m = execute_vt_pipeline(sender, receiver, &frames, &ref_bgra);

        let psnr_min = if m.psnr_samples.is_empty() {
            0.0
        } else {
            m.psnr_samples.iter().copied().fold(f64::INFINITY, f64::min)
        };
        let psnr_max = m.psnr_samples.iter().copied().fold(0.0_f64, f64::max);
        let valid = m.pipeline_ok
            && m.iosurface_hits == FRAMES
            && m.e2e_us.len() == FRAMES
            && !m.psnr_samples.is_empty()
            && m.psnr_samples.len() == ref_bgra.len()
            && psnr_min >= 26.0;

        let steady_e2e = if m.e2e_us.len() > 1 {
            &m.e2e_us[1..]
        } else {
            &m.e2e_us
        };
        let steady_enc = if m.enc_us.len() > 1 {
            &m.enc_us[1..]
        } else {
            &m.enc_us
        };
        let steady_wd = if m.wire_dec_us.len() > 1 {
            &m.wire_dec_us[1..]
        } else {
            &m.wire_dec_us
        };

        let e2e_p50 = percentile_ms(steady_e2e, 50.0);
        let e2e_p99 = percentile_ms(steady_e2e, 99.0);
        let enc_p50 = percentile_ms(steady_enc, 50.0);
        let wd_p50 = percentile_ms(steady_wd, 50.0);

        let measured = if valid { e2e_p50 } else { 999.0 };
        eval_upper_f64(
            "usp.e2e_hw_videotoolbox_p50_ms",
            GateCategory::StreamUsp,
            measured,
            "ms",
            budget.target_usp_e2e_hw_videotoolbox_p50_ms,
            budget.max_usp_e2e_hw_videotoolbox_p50_ms,
            format!(
                "steady p50={e2e_p50:.2}ms p99={e2e_p99:.2}ms (enc={enc_p50:.2}ms wire+dec={wd_p50:.2}ms) | {}/{FRAMES} IOSurface | PSNR={psnr_min:.1}..{psnr_max:.1}dB | {:.1}Mbps",
                m.iosurface_hits, m.wire_mbps
            ),
        )
    }

    fn prepare_nv12_frames() -> (Vec<CapturedFrame>, Vec<(usize, Vec<u8>)>) {
        let mut capture =
            SyntheticCaptureSource::with_resolution(WIDTH, HEIGHT, FPS).expect("synthetic src");
        capture.start().expect("start synthetic");
        let mut frames = Vec::with_capacity(FRAMES);
        let mut refs = Vec::new();
        for idx in 0..FRAMES {
            let cpu = capture
                .next_frame(Duration::from_millis(50))
                .expect("capture synthetic frame");
            let bgra = cpu.surface.read_bgra().expect("read BGRA");
            let surface = Arc::new(
                MacSurface::from_bgra_as_nv12(WIDTH, HEIGHT, &bgra).expect("NV12 IOSurface"),
            );
            if matches!(idx, 0 | 18 | 35) {
                refs.push((idx, bgra));
            }
            frames.push(CapturedFrame {
                frame_id: cpu.frame_id,
                capture_ts_us: cpu.capture_ts_us,
                width: WIDTH,
                height: HEIGHT,
                pixel_format: HwPixelFormat::Nv12,
                dirty_rects: cpu.dirty_rects,
                move_rects: cpu.move_rects,
                surface,
                is_idle: false,
            });
        }
        capture.stop().expect("stop synthetic");
        (frames, refs)
    }

    fn percentile_ms(samples_us: &[u64], pct: f64) -> f64 {
        if samples_us.is_empty() {
            return 0.0;
        }
        let mut sorted = samples_us.to_vec();
        sorted.sort_unstable();
        let max_idx = sorted.len() - 1;
        let idx = ((max_idx as f64) * pct / 100.0).round() as usize;
        sorted[idx.min(max_idx)] as f64 / 1000.0
    }

    fn compute_rgb_psnr_db(orig_bgra: &[u8], dec_bgra: &[u8]) -> f64 {
        let mut sq_err = 0.0f64;
        let mut channels = 0u64;
        for (o, d) in orig_bgra
            .as_chunks::<4>()
            .0
            .iter()
            .zip(dec_bgra.as_chunks::<4>().0.iter())
        {
            for c in 0..3 {
                let diff = f64::from(o[c]) - f64::from(d[c]);
                sq_err += diff * diff;
            }
            channels += 3;
        }
        let mse = sq_err / (channels.max(1) as f64);
        if mse <= 1e-9 {
            return 99.0;
        }
        10.0 * ((255.0_f64 * 255.0_f64) / mse).log10()
    }
}

// ---------------------------------------------------------------------------
// Shared evaluation & helper functions
// ---------------------------------------------------------------------------

fn percentile_u64(sorted: &[u64], pct: usize) -> u64 {
    if sorted.is_empty() {
        return 0;
    }
    sorted[((sorted.len() - 1) * pct) / 100]
}

fn eval_upper_u64(
    name: &str,
    category: GateCategory,
    measured: u64,
    unit: &str,
    target: u64,
    hard_gate: u64,
    detail: impl Into<String>,
) -> GateCheckResult {
    let status = if measured <= target {
        GateStatus::PassTarget
    } else if measured <= hard_gate {
        GateStatus::PassHardGate
    } else {
        GateStatus::Fail
    };
    GateCheckResult {
        name: name.to_owned(),
        category,
        measured: GateValue::Int(measured),
        unit: unit.to_owned(),
        target: GateValue::Int(target),
        hard_gate: GateValue::Int(hard_gate),
        lower_is_better: true,
        detail: detail.into(),
        status,
    }
}

fn eval_upper_f64(
    name: &str,
    category: GateCategory,
    measured: f64,
    unit: &str,
    target: f64,
    hard_gate: f64,
    detail: impl Into<String>,
) -> GateCheckResult {
    let safe_measured = if measured.is_finite() { measured } else { 0.0 };
    let status = if !measured.is_finite() {
        GateStatus::Fail
    } else if measured <= target {
        GateStatus::PassTarget
    } else if measured <= hard_gate {
        GateStatus::PassHardGate
    } else {
        GateStatus::Fail
    };
    GateCheckResult {
        name: name.to_owned(),
        category,
        measured: GateValue::Float(safe_measured),
        unit: unit.to_owned(),
        target: GateValue::Float(target),
        hard_gate: GateValue::Float(hard_gate),
        lower_is_better: true,
        detail: detail.into(),
        status,
    }
}

fn eval_lower_f64(
    name: &str,
    category: GateCategory,
    measured: f64,
    unit: &str,
    target: f64,
    hard_gate: f64,
    detail: impl Into<String>,
) -> GateCheckResult {
    let safe_measured = if measured.is_finite() { measured } else { 0.0 };
    let status = if !measured.is_finite() {
        GateStatus::Fail
    } else if measured >= target {
        GateStatus::PassTarget
    } else if measured >= hard_gate {
        GateStatus::PassHardGate
    } else {
        GateStatus::Fail
    };
    GateCheckResult {
        name: name.to_owned(),
        category,
        measured: GateValue::Float(safe_measured),
        unit: unit.to_owned(),
        target: GateValue::Float(target),
        hard_gate: GateValue::Float(hard_gate),
        lower_is_better: false,
        detail: detail.into(),
        status,
    }
}

fn skipped_unavailable_f64(
    name: &str,
    category: GateCategory,
    unit: &str,
    target: f64,
    hard_gate: f64,
    detail: impl Into<String>,
) -> GateCheckResult {
    GateCheckResult {
        name: name.to_owned(),
        category,
        measured: GateValue::Float(0.0),
        unit: unit.to_owned(),
        target: GateValue::Float(target),
        hard_gate: GateValue::Float(hard_gate),
        lower_is_better: true,
        detail: detail.into(),
        status: GateStatus::SkippedUnavailable,
    }
}

fn perf_device(id: &str, platform: Platform) -> DeviceInfo {
    DeviceInfo::new(
        DeviceId::new(id),
        id,
        platform,
        DeviceRole::Control,
        DisplaySpec::from_diagonal_inches(2560, 1440, 27.0, 1.5),
        DeviceCapabilities::desktop_full(),
    )
}
