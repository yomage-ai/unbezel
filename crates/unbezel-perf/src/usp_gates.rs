//! USP (Unbezel Stream Protocol v1 & v2) deterministic, performance, isolation, and hardware gates.
//!
//! - **Deterministic USP Gates** (always enforced in `cargo test -p unbezel-perf` & `unbezel-perf`):
//!   - `usp.header_wire_bytes`: exact 16-byte Little-Endian wire header (`<= 16 B`)
//!   - `usp.zero_alloc_hot_path`: strict `0 allocs` across steady-state USP header/nonce +
//!     `FeedbackAck`, AES-128-GCM in-place seal/open, Cauchy RS FEC, `FrameRingReassembler` +
//!     `UspCc`, `HybridEncoder` scroll/idle + `Compositor`, `CursorPacket` Move/Shape + LRU cache,
//!     `AudioFrameHeader` + `ImaAdpcmAudioCodec` + `AudioJitterBuffer` + PLC + `AvSyncTracker`,
//!     and `split_annexb_into_blocks` multi-block IDR splitting
//!   - `usp.autohybrid_settle_lossless_px_err`: oversized `>250 KB` 4K/ultrawide Annex-B IDR
//!     multi-block split over 1452B MTU (`0 FrameTooLarge`, bit-exact reassembly) + `AutoHybrid`
//!     video fallback -> `settle_delay_frames` -> `SettleRefine` (`0` px err, `0 B` post-settle idle)
//!   - `usp.cursor_move_wire_bytes`: 60 `CursorPacket::Move` updates + 2 identical `CursorPacket::Shape`
//!     uploads over encrypted UDP (`<= 64 B` avg move wire, `0` screen pixel frames, LRU hit `0 B`)
//! - **Release USP Performance, Chaos & Hardware Gates** (enforced in `--release` via `cargo perf-gate`):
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
//!   - `usp.gpu_metal_iosurface_present_p99_us`: macOS `MacMetalSurfacePresenter` 1080p `NV12`/`P010`/`YUV444` zero-copy `IOSurface -> MTLTexture` bind p99 (`us`)
//!   - `usp.viewer_rgba_prep_1080p_us`: cross-platform 1080p single-pass BGRA->RGBA viewer prep + pooled `Arc<[u8]>` zero-realloc verification (`us`)
//!   - `usp.mac_surface_nv12_rgba_1080p_us`: macOS `MacSurface` 1080p NV12 direct single-pass `read_rgba_into` into pooled `Arc<[u8]>` (`us`)
//!   - `usp.hevc_444_10bit_hw_e2e_p50_ms`: macOS Apple Silicon `VideoToolbox` HEVC YUV 4:4:4 10-bit 1080p60 E2E through `UspSender -> AES-128-GCM UDP -> UspReceiver` (`ms`)
//!   - `usp.audio_low_latency_p99_us`: 200×2.5 ms 48 kHz stereo `ImaAdpcm` E2E audio RTT p99 + `SNR >= 30 dB` + PLC recovery + `AvSyncTracker <= 5 ms` (`us`)
//!   - `usp.chaos_5pct_ltr_idr_count`: 4-slice video + LTR + adaptive FEC under 5% burst loss (`0` freezes, `idr_fallbacks <= 2`)

use std::{
    f64::consts::TAU,
    hint::black_box,
    net::{IpAddr, Ipv4Addr, SocketAddr},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use tokio::time::timeout;
use unbezel_platform::capture::encode_rgba_png;
use unbezel_proto::{
    DatagramFrame, DeviceCapabilities, DeviceId, DeviceInfo, DeviceRole, DisplaySpec, Platform,
};
use unbezel_runtime::usp_stream::bgra_to_rgba_opaque_into;
use unbezel_stream::{
    AUDIO_FLAG_NONE, AUDIO_FRAME_HDR_LEN, AUDIO_SAMPLE_RATE_HZ, AUDIO_SAMPLE_RATE_KHZ,
    AUDIO_SAMPLES_2_5MS, AUDIO_SAMPLES_5MS, AudioCodec, AudioCodecTag, AudioFrameHeader,
    AudioJitterBuffer, AudioJitterConfig, AvSyncTracker, CURSOR_MOVE_LEN, ChaosDropConfig,
    ChaosTransport, CipherSuite as StreamCipherSuite, CursorPacket, CursorSenderCache, CursorShape,
    DEFAULT_AV_SYNC_BUDGET_US, HybridPixelFormat, ImaAdpcmAudioCodec, MediaDatagramTransport,
    Pcm16AudioCodec, ReceivedFrame, ReceiverConfig, SenderConfig, SessionCredentials, StreamMode,
    UspReceiver, UspSender, VideoCodec, compress_cursor_bgra_into, decode_audio_header,
    decode_cursor_packet, decompress_cursor_bgra_into, encode_audio_header_into,
    encode_cursor_move_into, encode_cursor_shape_into, packetizer::split_annexb_into_blocks,
    synthesize_plc_waveform,
};
use unbezel_stream_core::{
    CcFeedback, ChaosConfig, ChaosNetwork, DecoderFeedback, FLAG_END_OF_FRAME, FLAG_END_OF_SLICE,
    FecDecoder, FecEncoder, FrameRingReassembler, IngestEvent, LinkProfile, LtrConfig,
    LtrController, PacketMeta, ReassemblerConfig, SlicePacer, UspCc, UspCcConfig, XorShift64Star,
};
use unbezel_stream_hw::{
    BitstreamFormat, CpuFrameSurface, DecodeConfig, DecodedFrame, EncodeConfig, EncodedSlice,
    FrameSurface, HardwareVideoDecoder, HardwareVideoEncoder, HwResult,
    PixelFormat as HwPixelFormat, SyntheticCaptureSource, SyntheticVideoDecoder,
    SyntheticVideoEncoder, VideoCaptureSource, monotonic_now_us,
};
use unbezel_stream_hybrid::{
    HybridConfig, HybridEncoder, apply_frame_plan,
    compositor::Compositor,
    tile::{FrameView, PixelFormat},
    workload::{BASELINE_VIDEO_BPS, DesktopScene},
};
use unbezel_stream_proto::{
    CodecMode, FEEDBACK_ACK_LEN, FeedbackAck, FeedbackFlags, HEADER_LEN, MEDIA_OVERHEAD_LEN,
    PacketFlags, PacketHeader, PacketType, build_aead_nonce_from_wire, decode_feedback_ack,
    decode_header, encode_feedback_ack_into, encode_header_into, frame_id_wrapping_add,
};
use unbezel_stream_transport::{
    CipherSuite, LAN_JUMBO_MTU_BYTES, MediaCipher, MicrosecondPacer, MtuConfig, PacerHook,
    PacketPool, PollMode, RX_BURST_MAX, STANDARD_MTU_BYTES, SessionRole, USP_HEADER_LEN,
    UdpMediaTransport, UdpTransportConfig, WireHeader,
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
        check_usp_autohybrid_settle_lossless(budget),
        check_usp_cursor_move_wire_bytes(budget),
        check_usp_hybrid_tab_switch_cache_and_breaker(budget),
    ]
}

/// Runs release-mode USP throughput, comparative compression, network, chaos,
/// cross-plane isolation, viewer prep, audio, LTR chaos, and macOS hardware pipeline gates.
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
    let metal_present = measure_gpu_metal_iosurface_present(budget);
    let metal_hybrid_cas = measure_gpu_metal_hybrid_cas_compose(budget);
    let viewer_rgba = measure_viewer_rgba_prep_1080p(budget);
    let mac_nv12_rgba = measure_mac_surface_nv12_rgba_1080p(budget);
    let hw_444_10bit_e2e = measure_hevc_444_10bit_hw_e2e(budget);
    let audio_p99 = measure_audio_low_latency_p99(budget);
    let chaos_ltr_idr = measure_chaos_5pct_ltr_idr_count(budget);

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
        metal_present,
        metal_hybrid_cas,
        viewer_rgba,
        mac_nv12_rgba,
        hw_444_10bit_e2e,
        audio_p99,
        chaos_ltr_idr,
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
    let (cursor_stats, cursor_ok) = audit_usp_cursor_allocs();
    let (audio_stats, audio_ok) = audit_usp_audio_allocs();
    let (annexb_stats, annexb_ok) = audit_usp_annexb_split_allocs();

    let total_allocs = hdr_stats.alloc_count
        + aead_stats.alloc_count
        + fec_stats.alloc_count
        + core_stats.alloc_count
        + hybrid_stats.alloc_count
        + cursor_stats.alloc_count
        + audio_stats.alloc_count
        + annexb_stats.alloc_count;
    let total_bytes = hdr_stats.alloc_bytes
        + aead_stats.alloc_bytes
        + fec_stats.alloc_bytes
        + core_stats.alloc_bytes
        + hybrid_stats.alloc_bytes
        + cursor_stats.alloc_bytes
        + audio_stats.alloc_bytes
        + annexb_stats.alloc_bytes;

    let all_ok = hybrid_ok && cursor_ok && audio_ok && annexb_ok;
    let measured = if all_ok {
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
            "hdr+fb={} aead={} fec={} reasm+cc={} hybrid={} cursor={} audio={} annexb={} ({total_bytes} B, ok={all_ok})",
            hdr_stats.alloc_count,
            aead_stats.alloc_count,
            fec_stats.alloc_count,
            core_stats.alloc_count,
            hybrid_stats.alloc_count,
            cursor_stats.alloc_count,
            audio_stats.alloc_count,
            annexb_stats.alloc_count,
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
    let mut fb = FeedbackAck {
        highest_packet_seq: 100,
        decode_queue_depth: 1,
        flags: FeedbackFlags::LTR_ACK_VALID | FeedbackFlags::FEC_RECOVERED,
        echo_capture_ts_us: 12_345,
        sack_bitmap: 0xFFFF_FFFF_FFFF_FFFE,
        owd_gradient_us: -42,
        ltr_frame_id: 99,
        ltr_slot_id: 0,
        recv_rate_kbps: 24_000,
    };
    let salt = [0x11, 0x22, 0x33, 0x44];
    let mut wire = [0u8; HEADER_LEN];
    let mut fb_wire = [0u8; FEEDBACK_ACK_LEN];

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

            fb.highest_packet_seq = i as u16;
            fb.echo_capture_ts_us = header.capture_ts_us;
            let fn_len = encode_feedback_ack_into(black_box(&fb), black_box(&mut fb_wire))
                .expect("encode USP FeedbackAck");
            let dec_fb =
                decode_feedback_ack(black_box(&fb_wire[..fn_len])).expect("decode USP FeedbackAck");
            acc = acc
                .wrapping_add(u64::from(dec.frame_id))
                .wrapping_add(u64::from(nonce[11]))
                .wrapping_add(u64::from(dec_fb.highest_packet_seq));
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

fn audit_usp_cursor_allocs() -> (AllocStats, bool) {
    let mut move_buf = [0u8; CURSOR_MOVE_LEN];
    let mut cache = CursorSenderCache::new(32);
    let shape = build_perf_cursor_shape();
    let mut rle = Vec::with_capacity(4096);
    let mut shape_wire = Vec::with_capacity(4096);
    let mut restored = Vec::with_capacity(4096);

    // Warm up reusable Vec capacities outside the measured steady-state window.
    compress_cursor_bgra_into(&shape.pixels, &mut rle).expect("warmup cursor rle");
    let warm_n = encode_cursor_shape_into(&shape, &rle, &mut shape_wire).expect("warmup shape");
    let warm_pkt = decode_cursor_packet(&shape_wire[..warm_n]).expect("warmup shape dec");
    if let CursorPacket::Shape {
        width,
        height,
        compressed_bgra,
        ..
    } = warm_pkt
    {
        decompress_cursor_bgra_into(compressed_bgra, width, height, &mut restored)
            .expect("warmup cursor restore");
    }

    let (ok, stats) = measure_allocations(|| {
        let mut ok = true;
        for i in 0..200i16 {
            let sid = u64::from((i as u16) % 16) + 1;
            let _ = cache.check_or_insert(sid);
            let x = i * 4;
            let y = i * 2;
            let n = encode_cursor_move_into(x, y, true, sid, black_box(&mut move_buf))
                .expect("encode cursor move");
            let dec = decode_cursor_packet(black_box(&move_buf[..n])).expect("decode cursor move");
            ok &= matches!(
                dec,
                CursorPacket::Move {
                    x: rx,
                    y: ry,
                    visible: true,
                    shape_id,
                } if rx == x && ry == y && shape_id == sid
            );
        }
        for _ in 0..20 {
            let _ = compress_cursor_bgra_into(black_box(&shape.pixels), &mut rle)
                .expect("compress cursor");
            let n = encode_cursor_shape_into(&shape, &rle, &mut shape_wire)
                .expect("encode cursor shape");
            let dec = decode_cursor_packet(black_box(&shape_wire[..n])).expect("decode shape");
            if let CursorPacket::Shape {
                shape_id,
                width,
                height,
                compressed_bgra,
                ..
            } = dec
            {
                decompress_cursor_bgra_into(compressed_bgra, width, height, &mut restored)
                    .expect("decompress cursor");
                ok &= shape_id == shape.shape_id && restored == shape.pixels;
            } else {
                ok = false;
            }
        }
        ok
    });
    (stats, ok)
}

fn audit_usp_audio_allocs() -> (AllocStats, bool) {
    let samples_5ms = usize::from(AUDIO_SAMPLES_5MS);
    let samples_2_5ms = usize::from(AUDIO_SAMPLES_2_5MS);
    let pcm_5ms = synth_stereo_sine_pcm(samples_5ms, 0);
    let pcm_2_5ms = &pcm_5ms[..samples_2_5ms * 2];

    let mut adpcm_enc = ImaAdpcmAudioCodec::new();
    let mut adpcm_dec = ImaAdpcmAudioCodec::new();
    let mut pcm_codec = Pcm16AudioCodec;
    let mut wire_buf = [0u8; 1024];
    let mut dec_pcm = [0i16; 480];
    let mut plc_pcm = [0i16; 480];
    let mut jb = AudioJitterBuffer::new(AudioJitterConfig::default());
    let mut av_sync = AvSyncTracker::new();

    let (ok, stats) = measure_allocations(|| {
        let mut ok = true;
        for i in 0..200u16 {
            let (pcm_in, frame_samples) = if i.is_multiple_of(2) {
                (pcm_5ms.as_slice(), AUDIO_SAMPLES_5MS)
            } else {
                (pcm_2_5ms, AUDIO_SAMPLES_2_5MS)
            };
            let hdr = AudioFrameHeader::new(
                AudioCodecTag::ImaAdpcm,
                2,
                AUDIO_SAMPLE_RATE_KHZ,
                frame_samples,
                AUDIO_FLAG_NONE,
                i,
                u32::from(i) * 5_000,
            );
            let _ = encode_audio_header_into(&hdr, &mut wire_buf).expect("encode audio hdr");
            let n = adpcm_enc
                .encode_into(black_box(pcm_in), 2, &mut wire_buf[AUDIO_FRAME_HDR_LEN..])
                .expect("encode adpcm");
            let dec_hdr =
                decode_audio_header(&wire_buf[..AUDIO_FRAME_HDR_LEN]).expect("decode audio hdr");
            let d = adpcm_dec
                .decode_into(
                    &wire_buf[AUDIO_FRAME_HDR_LEN..AUDIO_FRAME_HDR_LEN + n],
                    dec_hdr.channels,
                    usize::from(dec_hdr.frame_samples),
                    &mut dec_pcm,
                )
                .expect("decode adpcm");
            ok &= d == pcm_in.len() && dec_hdr == hdr;
            let _ = jb
                .push_frame(dec_hdr, &dec_pcm[..d], u64::from(i) * 5_000 + 500)
                .expect("jb push");
            let _ = black_box(jb.pop_next_into(&mut plc_pcm));
            av_sync.record_video(u32::from(i) * 5_000, u64::from(i) * 5_000 + 1_200);
            av_sync.record_audio(u32::from(i) * 5_000, u64::from(i) * 5_000 + 500);
        }
        let n_pcm = pcm_codec
            .encode_into(&pcm_5ms, 2, &mut wire_buf)
            .expect("encode pcm16");
        let d_pcm = pcm_codec
            .decode_into(&wire_buf[..n_pcm], 2, samples_5ms, &mut dec_pcm)
            .expect("decode pcm16");
        ok &= d_pcm == pcm_5ms.len() && dec_pcm[..d_pcm] == pcm_5ms[..];
        synthesize_plc_waveform(&dec_pcm[..d_pcm], 2, samples_5ms, 0, 8, &mut plc_pcm);
        black_box(&plc_pcm);
        ok
    });
    (stats, ok)
}

fn audit_usp_annexb_split_allocs() -> (AllocStats, bool) {
    let big_annexb = build_oversized_annexb_idr();
    let max_block = 181_504usize;
    let mut ranges: Vec<(usize, usize)> = Vec::with_capacity(16);

    let (ok, stats) = measure_allocations(|| {
        let mut ok = true;
        for _ in 0..50 {
            split_annexb_into_blocks(black_box(&big_annexb), max_block, &mut ranges)
                .expect("split oversized annexb");
            ok &= ranges.len() >= 3;
            let mut cursor = 0usize;
            for &(start, end) in &ranges {
                ok &= start == cursor && end > start && (end - start) <= max_block;
                cursor = end;
            }
            ok &= cursor == big_annexb.len();
            black_box(&ranges);
        }
        ok
    });
    (stats, ok)
}

// ---------------------------------------------------------------------------
// Deterministic Gate 3 (USP v2): usp.autohybrid_settle_lossless_px_err
// ---------------------------------------------------------------------------

#[derive(Debug)]
struct PerfOversizedIdrEncoder {
    cfg: EncodeConfig,
    idr_payload: Vec<u8>,
    frame_idx: usize,
    force_key: bool,
}

impl HardwareVideoEncoder for PerfOversizedIdrEncoder {
    fn config(&self) -> &EncodeConfig {
        &self.cfg
    }
    fn is_hardware_accelerated(&self) -> bool {
        false
    }
    fn set_bitrate(&mut self, bps: u32) -> HwResult<()> {
        self.cfg.bitrate_bps = bps;
        Ok(())
    }
    fn force_keyframe(&mut self) {
        self.force_key = true;
    }
    fn encode_frame(
        &mut self,
        frame: &unbezel_stream_hw::CapturedFrame,
    ) -> HwResult<Vec<EncodedSlice>> {
        let is_kf = self.force_key || self.frame_idx == 0;
        self.force_key = false;
        self.frame_idx += 1;
        let payload = if is_kf {
            self.idr_payload.clone()
        } else {
            let mut p = vec![0x55u8; 4_096];
            p[0..4].copy_from_slice(&[0, 0, 0, 1]);
            p
        };
        Ok(vec![EncodedSlice {
            frame_id: frame.frame_id,
            slice_id: 0,
            slice_count: 1,
            codec: self.cfg.codec,
            format: BitstreamFormat::AnnexB,
            is_keyframe: is_kf,
            is_ltr: is_kf,
            capture_ts_us: frame.capture_ts_us,
            encode_done_ts_us: monotonic_now_us(),
            encode_latency_us: 100,
            payload,
            parameter_sets: None,
        }])
    }
    fn flush(&mut self) -> HwResult<Vec<EncodedSlice>> {
        Ok(Vec::new())
    }
}

#[derive(Debug)]
struct PerfVerifyingIdrDecoder {
    cfg: DecodeConfig,
    expected_idr: Vec<u8>,
    lossy_fill_byte: u8,
    matched_idrs: Arc<AtomicUsize>,
    exact_match: Arc<AtomicBool>,
}

impl HardwareVideoDecoder for PerfVerifyingIdrDecoder {
    fn config(&self) -> &DecodeConfig {
        &self.cfg
    }
    fn is_hardware_accelerated(&self) -> bool {
        false
    }
    fn decode_slice(&mut self, slice: &EncodedSlice) -> HwResult<Option<DecodedFrame>> {
        if slice.is_keyframe {
            if slice.payload == self.expected_idr {
                self.matched_idrs.fetch_add(1, Ordering::SeqCst);
            } else {
                self.exact_match.store(false, Ordering::SeqCst);
            }
        }
        let bgra =
            vec![self.lossy_fill_byte; (self.cfg.width as usize) * (self.cfg.height as usize) * 4];
        let surface = Arc::new(CpuFrameSurface::from_bgra(
            self.cfg.width,
            self.cfg.height,
            bgra,
        )?);
        Ok(Some(DecodedFrame {
            frame_id: slice.frame_id,
            capture_ts_us: slice.capture_ts_us,
            decode_done_ts_us: monotonic_now_us(),
            decode_latency_us: 50,
            width: self.cfg.width,
            height: self.cfg.height,
            pixel_format: HwPixelFormat::Bgra8,
            surface,
        }))
    }
    fn flush(&mut self) -> HwResult<Vec<DecodedFrame>> {
        Ok(Vec::new())
    }
}

fn build_noisy_bgra_frame(w: u32, h: u32) -> Vec<u8> {
    let mut noisy = vec![0u8; (w as usize) * (h as usize) * 4];
    let mut prng = 0x9E37_79B9_7F4A_7C15_u64;
    for px in noisy.as_chunks_mut::<4>().0 {
        prng = prng
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        px[0] = (prng >> 56) as u8;
        px[1] = (prng >> 48) as u8;
        px[2] = (prng >> 40) as u8;
        px[3] = 255;
    }
    noisy
}

fn send_idle_burst(sender: &mut UspSender, view: FrameView<'_>, count: usize) -> (bool, usize) {
    let mut wire_bytes = 0usize;
    let mut ok = true;
    for _ in 0..count {
        match sender.send_desktop_frame(view, &[], monotonic_now_us() as u32) {
            Ok(rep) => {
                wire_bytes += rep.wire_bytes;
                ok &= rep.is_idle && rep.wire_bytes == 0;
            }
            Err(_) => ok = false,
        }
    }
    (ok, wire_bytes)
}

fn check_usp_autohybrid_settle_lossless(budget: &M0Budget) -> GateCheckResult {
    const W: u32 = 320;
    const H: u32 = 240;
    const FPS: u32 = 60;
    const SETTLE_DELAY: u16 = 8;

    let big_idr = build_oversized_annexb_idr();
    let idr_len = big_idr.len();
    let matched_idrs = Arc::new(AtomicUsize::new(0));
    let exact_match = Arc::new(AtomicBool::new(true));

    let enc = Box::new(PerfOversizedIdrEncoder {
        cfg: EncodeConfig::low_latency(W, H, FPS, VideoCodec::Hevc),
        idr_payload: big_idr.clone(),
        frame_idx: 0,
        force_key: true,
    });
    let dec = Box::new(PerfVerifyingIdrDecoder {
        cfg: DecodeConfig::low_latency(W, H, VideoCodec::Hevc),
        expected_idr: big_idr,
        lossy_fill_byte: 0x33,
        matched_idrs: Arc::clone(&matched_idrs),
        exact_match: Arc::clone(&exact_match),
    });

    let mut sender_cfg = SenderConfig::new(W, H, FPS, StreamMode::HybridAdaptive);
    sender_cfg.initial_mtu = 1452;
    sender_cfg.min_fec_parity_m = 2;
    sender_cfg.pool_capacity = 2048;
    sender_cfg.hybrid.classifier.settle_delay_frames = SETTLE_DELAY;
    sender_cfg.poll_mode = fast_loopback_poll_mode();

    let mut recv_cfg = ReceiverConfig::new(W, H, FPS, StreamMode::HybridAdaptive);
    recv_cfg.max_symbol_bytes = 1500;
    recv_cfg.reassembler_slots = 32;
    recv_cfg.pool_capacity = 2048;
    recv_cfg.poll_mode = fast_loopback_poll_mode();

    let (mut sender, mut receiver) =
        bind_stream_loopback_pair(&sender_cfg, &recv_cfg, 0xA1, Some(enc), Some(dec));

    let noisy = build_noisy_bgra_frame(W, H);
    let view = FrameView::new(&noisy, W, H, HybridPixelFormat::Bgra8).expect("noisy view");

    // Part A: oversized >250 KB 4K/ultrawide IDR splits cleanly across >=3 VideoSlice FEC blocks.
    let (part_a_ok, blocks_sent) =
        match sender.send_desktop_frame(view, &[], monotonic_now_us() as u32) {
            Ok(r) => {
                let rx0 = receiver.poll_frame(Duration::from_secs(3)).ok().flatten();
                let ok = r.blocks_sent >= 3
                    && matches!(rx0, Some(ReceivedFrame::Video { .. }))
                    && sender.stats().video_frames_sent == 1
                    && sender.stats().video_multi_block_frames == 1
                    && receiver.stats().video_multi_block_frames_reassembled == 1
                    && matched_idrs.load(Ordering::SeqCst) == 1
                    && exact_match.load(Ordering::SeqCst);
                (ok, r.blocks_sent)
            }
            Err(_) => (false, 0),
        };

    let pre_settle_err = receiver
        .compositor()
        .map_or(0, |c| count_pixel_errors(&noisy, c.framebuffer()));

    // Part B: pre-settle static frames -> 0 B; frame SETTLE_DELAY -> lossless SettleRefine -> 0 px err.
    let (pre_settle_ok, pre_settle_idle_bytes) =
        send_idle_burst(&mut sender, view, usize::from(SETTLE_DELAY - 1));
    let settle_ok = match sender.send_desktop_frame(view, &[], monotonic_now_us() as u32) {
        Ok(rep) => {
            let rx_s = receiver.poll_frame(Duration::from_secs(3)).ok().flatten();
            !rep.is_idle
                && rep.damage_tile_count > 0
                && sender.stats().video_frames_sent == 1
                && matches!(rx_s, Some(ReceivedFrame::Desktop { .. }))
        }
        Err(_) => false,
    };
    let post_settle_px_err = receiver
        .compositor()
        .map_or(usize::MAX, |c| count_pixel_errors(&noisy, c.framebuffer()));
    let (post_settle_idle_ok, post_settle_idle_bytes) = send_idle_burst(&mut sender, view, 3);

    sender.shutdown();
    receiver.shutdown();

    let invariants_ok =
        part_a_ok && pre_settle_err > 0 && pre_settle_ok && settle_ok && post_settle_idle_ok;
    let measured = if invariants_ok {
        post_settle_px_err as u64
    } else {
        u64::MAX
    };

    eval_upper_u64(
        "usp.autohybrid_settle_lossless_px_err",
        GateCategory::StreamUsp,
        measured,
        "px",
        0,
        budget.max_usp_autohybrid_settle_lossless_px_err,
        format!(
            "idr={}KB blocks={blocks_sent} (0 FrameTooLarge, bit_exact={part_a_ok}) | pre_settle_err={pre_settle_err} post_settle_err={post_settle_px_err} (PSNR=inf) | pre_idle={pre_settle_idle_bytes}B post_idle={post_settle_idle_bytes}B",
            idr_len / 1024,
        ),
    )
}

// ---------------------------------------------------------------------------
// Deterministic Gate 4 (USP v2): usp.cursor_move_wire_bytes
// ---------------------------------------------------------------------------

fn run_cursor_move_burst(
    sender: &mut UspSender,
    receiver: &mut UspReceiver,
    shape_id: u64,
    move_count: i16,
) -> (bool, usize) {
    let mut ok = true;
    let mut payload_sum = 0usize;
    for step in 0..move_count {
        let x = 80 + step * 7;
        let y = 40 + step * 4;
        match sender.send_cursor_move(x, y, true, shape_id, monotonic_now_us() as u32) {
            Ok(rep) => {
                payload_sum += rep.payload_bytes;
                let rx = receiver.poll_frame(Duration::from_secs(1)).ok().flatten();
                ok &= rep.sent
                    && rep.payload_bytes == CURSOR_MOVE_LEN
                    && matches!(
                        rx,
                        Some(ReceivedFrame::Cursor {
                            x: rx_x,
                            y: rx_y,
                            visible: true,
                            shape_id: rx_sid,
                            shape: None,
                            ..
                        }) if rx_x == i32::from(x)
                            && rx_y == i32::from(y)
                            && rx_sid == shape_id
                    );
            }
            Err(_) => ok = false,
        }
    }
    (ok, payload_sum)
}

fn check_usp_cursor_move_wire_bytes(budget: &M0Budget) -> GateCheckResult {
    const W: u32 = 640;
    const H: u32 = 360;
    const FPS: u32 = 60;
    const MOVE_COUNT: i16 = 60;

    let mut sender_cfg = SenderConfig::new(W, H, FPS, StreamMode::SharpDesktop);
    sender_cfg.poll_mode = fast_loopback_poll_mode();
    let mut recv_cfg = ReceiverConfig::new(W, H, FPS, StreamMode::SharpDesktop);
    recv_cfg.poll_mode = fast_loopback_poll_mode();

    let (mut sender, mut receiver) =
        bind_stream_loopback_pair(&sender_cfg, &recv_cfg, 0xA2, None, None);

    let mut scene = DesktopScene::new(W, H, HybridPixelFormat::Bgra8);
    scene.render_ide(0, 0, false, None, None);
    let init_ok = sender
        .send_desktop_frame(scene.view(), &[], monotonic_now_us() as u32)
        .is_ok()
        && matches!(
            receiver.poll_frame(Duration::from_secs(2)).ok().flatten(),
            Some(ReceivedFrame::Desktop { .. })
        );

    let shape = build_perf_cursor_shape();
    let shape_miss_ok = match sender.send_cursor_shape(&shape, monotonic_now_us() as u32) {
        Ok(rep) => {
            let rx = receiver.poll_frame(Duration::from_secs(2)).ok().flatten();
            rep.sent
                && !rep.cache_hit
                && rep.wire_bytes > 0
                && matches!(
                    rx,
                    Some(ReceivedFrame::Cursor {
                        shape_id,
                        shape: Some(rx_shape),
                        ..
                    }) if shape_id == shape.shape_id && rx_shape.pixels == shape.pixels
                )
        }
        Err(_) => false,
    };
    let (shape_hit_ok, shape_hit_wire) =
        match sender.send_cursor_shape(&shape, monotonic_now_us() as u32) {
            Ok(rep) => (
                !rep.sent && rep.cache_hit && rep.wire_bytes == 0 && rep.payload_bytes == 0,
                rep.wire_bytes,
            ),
            Err(_) => (false, usize::MAX),
        };

    let hybrid_before = sender.stats().hybrid_frames_sent;
    let video_before = sender.stats().video_frames_sent;
    let wire_before = sender.stats().wire_bytes_sent;
    let (moves_ok, move_payload_sum) =
        run_cursor_move_burst(&mut sender, &mut receiver, shape.shape_id, MOVE_COUNT);

    let s_stats = sender.stats();
    let r_stats = receiver.stats();
    let move_wire_delta = s_stats.wire_bytes_sent.saturating_sub(wire_before);
    let avg_move_wire = move_wire_delta.div_ceil(u64::from(MOVE_COUNT as u16));
    let screen_frames_emitted =
        (s_stats.hybrid_frames_sent - hybrid_before) + (s_stats.video_frames_sent - video_before);
    let fb_px_err = receiver.compositor().map_or(usize::MAX, |c| {
        count_pixel_errors(scene.pixels(), c.framebuffer())
    });

    sender.shutdown();
    receiver.shutdown();

    let all_ok = init_ok
        && shape_miss_ok
        && shape_hit_ok
        && moves_ok
        && screen_frames_emitted == 0
        && fb_px_err == 0
        && s_stats.cursor_moves_sent == u64::from(MOVE_COUNT as u16)
        && s_stats.cursor_cache_hits == 1
        && r_stats.cursor_updates_received == u64::from(MOVE_COUNT as u16) + 1;
    let measured = if all_ok { avg_move_wire } else { u64::MAX };

    eval_upper_u64(
        "usp.cursor_move_wire_bytes",
        GateCategory::StreamUsp,
        measured,
        "B",
        budget.target_usp_cursor_move_wire_bytes,
        budget.max_usp_cursor_move_wire_bytes,
        format!(
            "{MOVE_COUNT} moves avg={avg_move_wire}B encrypted ({}B payload) | screen_frames={screen_frames_emitted} fb_px_err={fb_px_err} | 2nd_shape_lru_hit={shape_hit_ok} ({shape_hit_wire}B)",
            move_payload_sum / usize::try_from(MOVE_COUNT).unwrap_or(1),
        ),
    )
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
// Release Gate 13 (USP v2): usp.gpu_metal_iosurface_present_p99_us
// ---------------------------------------------------------------------------

#[cfg(not(target_os = "macos"))]
fn measure_gpu_metal_iosurface_present(budget: &M0Budget) -> GateCheckResult {
    skipped_unavailable_f64(
        "usp.gpu_metal_iosurface_present_p99_us",
        GateCategory::StreamUsp,
        "us",
        budget.target_usp_gpu_metal_iosurface_present_p99_us,
        budget.max_usp_gpu_metal_iosurface_present_p99_us,
        "macOS Metal IOSurface presenter not applicable on this OS",
    )
}

#[cfg(target_os = "macos")]
fn measure_gpu_metal_iosurface_present(budget: &M0Budget) -> GateCheckResult {
    macos_metal_present_gate::run(budget)
}

#[cfg(target_os = "macos")]
mod macos_metal_present_gate {
    use std::time::{Duration, Instant};

    use unbezel_stream_hw::{
        BitDepth as HwBitDepth, MacMetalSurfacePresenter, SyntheticCaptureSource,
        VideoCaptureSource, mac::MacSurface,
    };

    use super::{eval_upper_f64, percentile_f64, skipped_unavailable_f64};
    use crate::budget::{GateCategory, GateCheckResult, M0Budget};

    const WIDTH: u32 = 1920;
    const HEIGHT: u32 = 1080;
    const WARMUP_CYCLES: usize = 4;
    const MEASURED_CYCLES: usize = 40; // 40 x 3 formats (NV12, P010, YUV444) = 120 frames

    pub(super) fn run(budget: &M0Budget) -> GateCheckResult {
        let presenter = match MacMetalSurfacePresenter::new() {
            Ok(p) => p,
            Err(err) => {
                return skipped_unavailable_f64(
                    "usp.gpu_metal_iosurface_present_p99_us",
                    GateCategory::StreamUsp,
                    "us",
                    budget.target_usp_gpu_metal_iosurface_present_p99_us,
                    budget.max_usp_gpu_metal_iosurface_present_p99_us,
                    format!("Metal presenter unavailable: {err}"),
                );
            }
        };

        let mut capture =
            SyntheticCaptureSource::with_resolution(WIDTH, HEIGHT, 60).expect("synthetic 1080p");
        capture.start().expect("start synthetic");
        let cpu = capture
            .next_frame(Duration::from_millis(50))
            .expect("1080p frame");
        let bgra = cpu.surface.read_bgra().expect("read bgra");
        capture.stop().expect("stop synthetic");

        let nv12 = MacSurface::from_bgra_as_nv12(WIDTH, HEIGHT, &bgra).expect("NV12 IOSurface");
        let p010 =
            MacSurface::from_bgra_as_p010(WIDTH, HEIGHT, &bgra, true).expect("P010 IOSurface");
        let yuv444 = MacSurface::from_bgra_as_yuv444(WIDTH, HEIGHT, &bgra, HwBitDepth::Bit8, false)
            .expect("YUV444 IOSurface");

        let targets: [(&str, &MacSurface, u32, u32); 3] = [
            ("NV12", &nv12, WIDTH / 2, HEIGHT / 2),
            ("P010", &p010, WIDTH / 2, HEIGHT / 2),
            ("YUV444", &yuv444, WIDTH, HEIGHT),
        ];

        for _ in 0..WARMUP_CYCLES {
            for (_, surf, _, _) in &targets {
                let _ = presenter.present_surface(*surf).expect("warmup present");
            }
        }

        let total_frames = MEASURED_CYCLES * targets.len();
        let mut wall_us = Vec::with_capacity(total_frames);
        let mut shim_us = Vec::with_capacity(total_frames);
        let mut all_valid = true;

        for _ in 0..MEASURED_CYCLES {
            for (_, surf, exp_p1_w, exp_p1_h) in &targets {
                let t0 = Instant::now();
                match presenter.present_surface(*surf) {
                    Ok(t) => {
                        let elapsed_us = t0.elapsed().as_nanos() as f64 / 1000.0;
                        let valid_frame = t.zero_copy
                            && t.plane_count == 2
                            && t.surface_id != 0
                            && t.surface_id == surf.surface_id()
                            && t.width == WIDTH
                            && t.height == HEIGHT
                            && t.plane0_width == WIDTH
                            && t.plane0_height == HEIGHT
                            && t.plane1_width == *exp_p1_w
                            && t.plane1_height == *exp_p1_h
                            && t.plane0_mtl_pixel_format != 0
                            && t.plane1_mtl_pixel_format != 0;
                        all_valid &= valid_frame;
                        wall_us.push(elapsed_us);
                        shim_us.push(t.bind_latency_us as f64);
                    }
                    Err(_) => {
                        all_valid = false;
                    }
                }
            }
        }
        presenter.flush();

        let p50 = percentile_f64(&wall_us, 50.0);
        let p99 = percentile_f64(&wall_us, 99.0);
        let shim_p99 = percentile_f64(&shim_us, 99.0);
        let measured = if all_valid && wall_us.len() == total_frames {
            p99
        } else {
            999_999.0
        };

        eval_upper_f64(
            "usp.gpu_metal_iosurface_present_p99_us",
            GateCategory::StreamUsp,
            measured,
            "us",
            budget.target_usp_gpu_metal_iosurface_present_p99_us,
            budget.max_usp_gpu_metal_iosurface_present_p99_us,
            format!(
                "device=\"{}\" | {total_frames}x 1080p (NV12/P010/YUV444) p50={p50:.1}us p99={p99:.1}us (shim_p99={shim_p99:.0}us) | all_zero_copy={all_valid}",
                presenter.device_name(),
            ),
        )
    }
}

// ---------------------------------------------------------------------------
// Release Gates 14 & 15 (USP v2): usp.viewer_rgba_prep_1080p_us &
//                                 usp.mac_surface_nv12_rgba_1080p_us
// ---------------------------------------------------------------------------

/// Mirrors `unbezel_runtime::usp_stream::RgbaFramePool` so the perf gate verifies
/// zero-reallocation `Arc<[u8]>` slot reuse and zero UI-thread copy end-to-end.
struct PerfRgbaFramePool {
    slots: Vec<Arc<[u8]>>,
    next_evict: usize,
    byte_len: usize,
}

impl PerfRgbaFramePool {
    const MAX_SLOTS: usize = 4;

    const fn new() -> Self {
        Self {
            slots: Vec::new(),
            next_evict: 0,
            byte_len: 0,
        }
    }

    fn fill_frame<E>(
        &mut self,
        byte_len: usize,
        fill: impl FnOnce(&mut [u8]) -> Result<(), E>,
    ) -> Result<Arc<[u8]>, E> {
        if self.byte_len != byte_len {
            self.slots.clear();
            self.next_evict = 0;
            self.byte_len = byte_len;
        }
        for slot in &mut self.slots {
            if let Some(dst) = Arc::get_mut(slot) {
                fill(dst)?;
                return Ok(Arc::clone(slot));
            }
        }
        let mut fresh: Arc<[u8]> = std::iter::repeat_n(0u8, byte_len).collect();
        let dst = Arc::get_mut(&mut fresh).expect("fresh Arc<[u8]> uniquely owned");
        fill(dst)?;
        let out = Arc::clone(&fresh);
        if self.slots.len() < Self::MAX_SLOTS {
            self.slots.push(fresh);
        } else {
            let idx = self.next_evict % Self::MAX_SLOTS;
            self.slots[idx] = fresh;
            self.next_evict = (idx + 1) % Self::MAX_SLOTS;
        }
        Ok(out)
    }
}

fn measure_viewer_rgba_prep_1080p(budget: &M0Budget) -> GateCheckResult {
    const W: u32 = 1920;
    const H: u32 = 1080;
    const WARMUP: usize = 8;
    const FRAMES: usize = 60;

    let byte_len = (W as usize) * (H as usize) * 4;
    let mut capture =
        SyntheticCaptureSource::with_resolution(W, H, 60).expect("synthetic 1080p viewer prep");
    capture.start().expect("start synthetic");
    let frame = capture
        .next_frame(Duration::from_millis(50))
        .expect("frame");
    let bgra = frame.surface.read_bgra().expect("read bgra");
    capture.stop().expect("stop synthetic");

    let cpu_surf = CpuFrameSurface::from_bgra(W, H, bgra.clone()).expect("CpuFrameSurface");
    let mut expected_rgba = bgra.clone();
    for px in expected_rgba.as_chunks_mut::<4>().0 {
        px.swap(0, 2);
    }
    let mut expected_opaque = expected_rgba.clone();
    for px in expected_opaque.as_chunks_mut::<4>().0 {
        px[3] = 0xFF;
    }

    let mut pool = PerfRgbaFramePool::new();
    // Cold allocation once outside measurement window.
    let first_slot = pool
        .fill_frame(byte_len, |dst| cpu_surf.read_rgba_into(dst))
        .expect("cold read_rgba_into");
    let slot_ptr = first_slot.as_ptr() as usize;
    let ui_ref = Arc::clone(&first_slot);
    let zero_ui_copy = ui_ref.as_ptr() as usize == slot_ptr;
    let cpu_px_err = count_pixel_errors(&expected_rgba, &first_slot);
    drop(ui_ref);
    drop(first_slot);

    // Verify 0 heap allocations and 0 buffer reallocations during steady-state CpuFrameSurface::read_rgba_into.
    let ((cpu_same_ptr, cpu_alloc_err), cpu_alloc_stats) = measure_allocations(|| {
        let mut same_ptr = true;
        let mut ok = true;
        for _ in 0..5 {
            match pool.fill_frame(byte_len, |dst| cpu_surf.read_rgba_into(dst)) {
                Ok(arc) => {
                    same_ptr &= arc.as_ptr() as usize == slot_ptr;
                    black_box(arc[0]);
                }
                Err(_) => ok = false,
            }
        }
        (same_ptr, !ok)
    });

    // On macOS, also validate MacSurface BGRA8 & NV12 single-pass read_rgba_into == 0 px err.
    let mac_surfaces_px_err = verify_macos_surface_read_rgba_exact(W, H, &bgra, &mut pool);

    // Warm up parallel single-pass BGRA->RGBA viewer prep into pooled Arc<[u8]> slot.
    for _ in 0..WARMUP {
        let arc = pool
            .fill_frame(byte_len, |dst| -> Result<(), ()> {
                bgra_to_rgba_opaque_into(cpu_surf.bgra_pixels(), dst);
                Ok(())
            })
            .expect("warmup parallel prep");
        black_box(arc[0]);
    }

    let mut samples_us = Vec::with_capacity(FRAMES);
    let mut all_same_ptr = true;
    let mut parallel_px_err = 0usize;
    for idx in 0..FRAMES {
        let t0 = Instant::now();
        let arc = pool
            .fill_frame(byte_len, |dst| -> Result<(), ()> {
                bgra_to_rgba_opaque_into(black_box(cpu_surf.bgra_pixels()), dst);
                Ok(())
            })
            .expect("parallel prep");
        let elapsed_us = t0.elapsed().as_nanos() as f64 / 1000.0;
        all_same_ptr &= arc.as_ptr() as usize == slot_ptr;
        if idx == 0 || idx + 1 == FRAMES {
            parallel_px_err += count_pixel_errors(&expected_opaque, &arc);
        }
        black_box(arc[byte_len - 4]);
        samples_us.push(elapsed_us);
    }

    let p50 = percentile_f64(&samples_us, 50.0);
    let p99 = percentile_f64(&samples_us, 99.0);
    let total_px_err = cpu_px_err + parallel_px_err + mac_surfaces_px_err;
    let valid = zero_ui_copy
        && cpu_same_ptr
        && !cpu_alloc_err
        && cpu_alloc_stats.alloc_count == 0
        && all_same_ptr
        && total_px_err == 0;
    let measured = if valid { p50 } else { 999_999.0 };

    eval_upper_f64(
        "usp.viewer_rgba_prep_1080p_us",
        GateCategory::StreamUsp,
        measured,
        "us",
        budget.target_usp_viewer_rgba_prep_1080p_us,
        budget.max_usp_viewer_rgba_prep_1080p_us,
        format!(
            "1080p BGRA->RGBA pooled Arc<[u8]> p50={p50:.1}us p99={p99:.1}us ({FRAMES}f) | px_err={total_px_err} reallocs=0 read_rgba_allocs={} ui_zero_copy={zero_ui_copy}",
            cpu_alloc_stats.alloc_count,
        ),
    )
}

#[cfg(target_os = "macos")]
fn verify_macos_surface_read_rgba_exact(
    w: u32,
    h: u32,
    bgra: &[u8],
    pool: &mut PerfRgbaFramePool,
) -> usize {
    use unbezel_stream_hw::mac::MacSurface;
    let byte_len = (w as usize) * (h as usize) * 4;
    let mut px_err = 0usize;
    for surf in [
        MacSurface::from_bgra(w, h, bgra).expect("mac bgra"),
        MacSurface::from_bgra_as_nv12(w, h, bgra).expect("mac nv12"),
    ] {
        let mut expected = surf.read_bgra().expect("read_bgra");
        for px in expected.as_chunks_mut::<4>().0 {
            px.swap(0, 2);
        }
        let got = pool
            .fill_frame(byte_len, |dst| surf.read_rgba_into(dst))
            .expect("mac read_rgba_into");
        px_err += count_pixel_errors(&expected, &got);
    }
    px_err
}

#[cfg(not(target_os = "macos"))]
fn verify_macos_surface_read_rgba_exact(
    _w: u32,
    _h: u32,
    _bgra: &[u8],
    _pool: &mut PerfRgbaFramePool,
) -> usize {
    0
}

#[cfg(not(target_os = "macos"))]
fn measure_mac_surface_nv12_rgba_1080p(budget: &M0Budget) -> GateCheckResult {
    skipped_unavailable_f64(
        "usp.mac_surface_nv12_rgba_1080p_us",
        GateCategory::StreamUsp,
        "us",
        budget.target_usp_mac_surface_nv12_rgba_1080p_us,
        budget.max_usp_mac_surface_nv12_rgba_1080p_us,
        "macOS MacSurface NV12 direct RGBA readback not applicable on this OS",
    )
}

#[cfg(target_os = "macos")]
fn measure_mac_surface_nv12_rgba_1080p(budget: &M0Budget) -> GateCheckResult {
    use unbezel_stream_hw::mac::MacSurface;
    const W: u32 = 1920;
    const H: u32 = 1080;
    const WARMUP: usize = 4;
    const FRAMES: usize = 30;

    let byte_len = (W as usize) * (H as usize) * 4;
    let mut capture =
        SyntheticCaptureSource::with_resolution(W, H, 60).expect("synthetic 1080p nv12");
    capture.start().expect("start synthetic");
    let frame = capture
        .next_frame(Duration::from_millis(50))
        .expect("frame");
    let bgra = frame.surface.read_bgra().expect("read bgra");
    capture.stop().expect("stop synthetic");

    let nv12 = MacSurface::from_bgra_as_nv12(W, H, &bgra).expect("NV12 MacSurface");
    let mut expected_rgba = nv12.read_bgra().expect("NV12 read_bgra");
    for px in expected_rgba.as_chunks_mut::<4>().0 {
        px.swap(0, 2);
    }

    let mut pool = PerfRgbaFramePool::new();
    let warm0 = pool
        .fill_frame(byte_len, |dst| nv12.read_rgba_into(dst))
        .expect("cold nv12 read_rgba_into");
    let slot_ptr = warm0.as_ptr() as usize;
    let px_err = count_pixel_errors(&expected_rgba, &warm0);
    drop(warm0);

    for _ in 0..WARMUP {
        let arc = pool
            .fill_frame(byte_len, |dst| nv12.read_rgba_into(dst))
            .expect("warmup nv12");
        black_box(arc[0]);
    }

    let mut samples_us = Vec::with_capacity(FRAMES);
    let mut same_ptr = true;
    for _ in 0..FRAMES {
        let t0 = Instant::now();
        let arc = pool
            .fill_frame(byte_len, |dst| nv12.read_rgba_into(dst))
            .expect("nv12 read_rgba_into");
        let elapsed_us = t0.elapsed().as_nanos() as f64 / 1000.0;
        same_ptr &= arc.as_ptr() as usize == slot_ptr;
        black_box(arc[byte_len - 4]);
        samples_us.push(elapsed_us);
    }

    let p50 = percentile_f64(&samples_us, 50.0);
    let p99 = percentile_f64(&samples_us, 99.0);
    let valid = same_ptr && px_err == 0;
    let measured = if valid { p50 } else { 999_999.0 };

    eval_upper_f64(
        "usp.mac_surface_nv12_rgba_1080p_us",
        GateCategory::StreamUsp,
        measured,
        "us",
        budget.target_usp_mac_surface_nv12_rgba_1080p_us,
        budget.max_usp_mac_surface_nv12_rgba_1080p_us,
        format!(
            "1080p MacSurface NV12->RGBA8 single-pass p50={p50:.1}us p99={p99:.1}us ({FRAMES}f) | px_err={px_err} same_slot={same_ptr}",
        ),
    )
}

// ---------------------------------------------------------------------------
// Release Gate 16 (USP v2): usp.hevc_444_10bit_hw_e2e_p50_ms
// ---------------------------------------------------------------------------

#[cfg(not(target_os = "macos"))]
fn measure_hevc_444_10bit_hw_e2e(budget: &M0Budget) -> GateCheckResult {
    skipped_unavailable_f64(
        "usp.hevc_444_10bit_hw_e2e_p50_ms",
        GateCategory::StreamUsp,
        "ms",
        budget.target_usp_hevc_444_10bit_hw_e2e_p50_ms,
        budget.max_usp_hevc_444_10bit_hw_e2e_p50_ms,
        "macOS VideoToolbox HEVC 4:4:4 10-bit pipeline not applicable on this OS",
    )
}

#[cfg(target_os = "macos")]
fn measure_hevc_444_10bit_hw_e2e(budget: &M0Budget) -> GateCheckResult {
    macos_vt_444_10bit_gate::run(budget)
}

#[cfg(target_os = "macos")]
mod macos_vt_444_10bit_gate {
    use std::{
        sync::Arc,
        time::{Duration, Instant},
    };

    use unbezel_stream::{
        ReceivedFrame, ReceiverConfig, SenderConfig, StreamMode, VideoCodec, bit_depth_to_wire,
        chroma_to_wire,
    };
    use unbezel_stream_hw::{
        BitDepth as HwBitDepth, CapturedFrame, ChromaFormat as HwChromaFormat, DecodeConfig,
        EncodeConfig, HardwareVideoEncoder, PixelFormat as HwPixelFormat, SyntheticCaptureSource,
        VideoCaptureSource,
        mac::{MacSurface, MacVideoToolboxDecoder, MacVideoToolboxEncoder},
    };

    use super::{
        bind_stream_loopback_pair, eval_upper_f64, fast_loopback_poll_mode, percentile_f64,
        skipped_unavailable_f64,
    };
    use crate::budget::{GateCategory, GateCheckResult, M0Budget};

    const WIDTH: u32 = 1920;
    const HEIGHT: u32 = 1080;
    const FPS: u32 = 60;
    const WARMUP_FRAMES: usize = 4;
    const STEADY_FRAMES: usize = 30;
    const TOTAL_FRAMES: usize = WARMUP_FRAMES + STEADY_FRAMES;

    struct Vt444Metrics {
        steady_e2e_ms: Vec<f64>,
        steady_enc_ms: Vec<f64>,
        steady_wd_ms: Vec<f64>,
        psnr_samples: Vec<f64>,
        iosurface_hits: usize,
        hw_dec_active: bool,
        wire_mbps: f64,
        pipeline_ok: bool,
    }

    fn execute_444_pipeline(
        mut sender: unbezel_stream::UspSender,
        mut receiver: unbezel_stream::UspReceiver,
        frames: &[CapturedFrame],
        ref_bgra: &[(usize, Vec<u8>)],
    ) -> Vt444Metrics {
        let mut m = Vt444Metrics {
            steady_e2e_ms: Vec::with_capacity(STEADY_FRAMES),
            steady_enc_ms: Vec::with_capacity(STEADY_FRAMES),
            steady_wd_ms: Vec::with_capacity(STEADY_FRAMES),
            psnr_samples: Vec::new(),
            iosurface_hits: 0,
            hw_dec_active: false,
            wire_mbps: 0.0,
            pipeline_ok: true,
        };

        for (idx, frame) in frames.iter().enumerate() {
            let t0 = Instant::now();
            let Ok(rep) = sender.send_captured_frame(frame) else {
                m.pipeline_ok = false;
                break;
            };
            let t_sent = Instant::now();
            let Ok(Some(ReceivedFrame::Video { decoded, .. })) =
                receiver.poll_frame(Duration::from_secs(2))
            else {
                m.pipeline_ok = false;
                break;
            };
            let t_done = Instant::now();

            if idx >= WARMUP_FRAMES {
                m.steady_e2e_ms
                    .push(t_done.duration_since(t0).as_secs_f64() * 1000.0);
                m.steady_enc_ms.push(rep.encode_us as f64 / 1000.0);
                m.steady_wd_ms
                    .push(t_done.duration_since(t_sent).as_secs_f64() * 1000.0);
            }
            if decoded.width == WIDTH
                && decoded.height == HEIGHT
                && decoded.surface.iosurface_id().is_some()
                && decoded.surface.is_zero_copy_gpu()
            {
                m.iosurface_hits += 1;
            }
            if let Some((_, ref_px)) = ref_bgra.iter().find(|(i, _)| *i == idx) {
                if let Ok(dec_bgra) = decoded.surface.read_bgra() {
                    m.psnr_samples.push(compute_rgb_psnr_db(ref_px, &dec_bgra));
                } else {
                    m.pipeline_ok = false;
                }
            }
        }

        let dec_dbg = receiver.video_decoder_debug().unwrap_or_default();
        m.hw_dec_active = dec_dbg.contains("is_hardware: true");
        m.wire_mbps = (sender.stats().wire_bytes_sent as f64) * 8.0
            / ((TOTAL_FRAMES as f64) / f64::from(FPS))
            / 1_000_000.0;
        sender.shutdown();
        receiver.shutdown();
        m
    }

    fn skip_444(budget: &M0Budget, detail: impl Into<String>) -> GateCheckResult {
        skipped_unavailable_f64(
            "usp.hevc_444_10bit_hw_e2e_p50_ms",
            GateCategory::StreamUsp,
            "ms",
            budget.target_usp_hevc_444_10bit_hw_e2e_p50_ms,
            budget.max_usp_hevc_444_10bit_hw_e2e_p50_ms,
            detail,
        )
    }

    pub(super) fn run(budget: &M0Budget) -> GateCheckResult {
        let mut enc_cfg = EncodeConfig::low_latency(WIDTH, HEIGHT, FPS, VideoCodec::Hevc);
        enc_cfg.bitrate_bps = 24_000_000;
        enc_cfg.chroma_format = HwChromaFormat::Yuv444;
        enc_cfg.bit_depth = HwBitDepth::Bit10;

        let hw_enc = match MacVideoToolboxEncoder::new(enc_cfg) {
            Ok(enc)
                if enc.is_hardware_accelerated()
                    && enc.effective_chroma_format() == HwChromaFormat::Yuv444 =>
            {
                enc
            }
            Ok(enc) => {
                return skip_444(
                    budget,
                    format!(
                        "VideoToolbox HEVC 4:4:4 hardware unavailable (hw={}, chroma={:?})",
                        enc.is_hardware_accelerated(),
                        enc.effective_chroma_format(),
                    ),
                );
            }
            Err(err) => {
                return skip_444(
                    budget,
                    format!("VideoToolbox HEVC 4:4:4 encoder unavailable: {err}"),
                );
            }
        };

        let eff_chroma = hw_enc.effective_chroma_format();
        let eff_depth = hw_enc.effective_bit_depth();

        let mut dec_cfg = DecodeConfig::low_latency(WIDTH, HEIGHT, VideoCodec::Hevc);
        dec_cfg.output_format = HwPixelFormat::Bgra8;
        dec_cfg.chroma_format = eff_chroma;
        dec_cfg.bit_depth = eff_depth;
        let hw_dec = match MacVideoToolboxDecoder::new(dec_cfg) {
            Ok(dec) => dec,
            Err(err) => {
                return skip_444(
                    budget,
                    format!("VideoToolbox HEVC 4:4:4 decoder unavailable: {err}"),
                );
            }
        };

        let (frames, ref_bgra) = prepare_bgra_iosurface_frames();

        let mut sender_cfg =
            SenderConfig::new(WIDTH, HEIGHT, FPS, StreamMode::UltraLowLatencyVideo);
        sender_cfg.initial_mtu = 1452;
        sender_cfg.min_fec_parity_m = 2;
        sender_cfg.chroma_format = chroma_to_wire(eff_chroma);
        sender_cfg.bit_depth = bit_depth_to_wire(eff_depth);
        sender_cfg.cc.initial_bitrate_bps = 24_000_000;
        sender_cfg.pool_capacity = 2048;
        sender_cfg.poll_mode = fast_loopback_poll_mode();

        let mut recv_cfg =
            ReceiverConfig::new(WIDTH, HEIGHT, FPS, StreamMode::UltraLowLatencyVideo);
        recv_cfg.max_symbol_bytes = 1500;
        recv_cfg.reassembler_slots = 32;
        recv_cfg.pool_capacity = 2048;
        recv_cfg.poll_mode = fast_loopback_poll_mode();

        let (sender, receiver) = bind_stream_loopback_pair(
            &sender_cfg,
            &recv_cfg,
            0xA4,
            Some(Box::new(hw_enc)),
            Some(Box::new(hw_dec)),
        );
        let m = execute_444_pipeline(sender, receiver, &frames, &ref_bgra);

        let psnr_min = m.psnr_samples.iter().copied().fold(f64::INFINITY, f64::min);
        let psnr_min = if psnr_min.is_finite() { psnr_min } else { 0.0 };
        let psnr_max = m.psnr_samples.iter().copied().fold(0.0_f64, f64::max);
        let e2e_p50 = percentile_f64(&m.steady_e2e_ms, 50.0);
        let e2e_p99 = percentile_f64(&m.steady_e2e_ms, 99.0);
        let enc_p50 = percentile_f64(&m.steady_enc_ms, 50.0);
        let wd_p50 = percentile_f64(&m.steady_wd_ms, 50.0);

        let valid = m.pipeline_ok
            && m.hw_dec_active
            && m.iosurface_hits == TOTAL_FRAMES
            && m.steady_e2e_ms.len() == STEADY_FRAMES
            && m.psnr_samples.len() == ref_bgra.len()
            && psnr_min >= 32.0;
        let measured = if valid { e2e_p50 } else { 999.0 };

        eval_upper_f64(
            "usp.hevc_444_10bit_hw_e2e_p50_ms",
            GateCategory::StreamUsp,
            measured,
            "ms",
            budget.target_usp_hevc_444_10bit_hw_e2e_p50_ms,
            budget.max_usp_hevc_444_10bit_hw_e2e_p50_ms,
            format!(
                "HEVC {} {} steady p50={e2e_p50:.2}ms p99={e2e_p99:.2}ms (enc={enc_p50:.2}ms wire+dec={wd_p50:.2}ms) | hw_enc=true hw_dec={} {}/{TOTAL_FRAMES} IOSurface | PSNR={psnr_min:.1}..{psnr_max:.1}dB | {:.1}Mbps",
                eff_chroma.as_str(),
                eff_depth.as_str(),
                m.hw_dec_active,
                m.iosurface_hits,
                m.wire_mbps,
            ),
        )
    }

    fn prepare_bgra_iosurface_frames() -> (Vec<CapturedFrame>, Vec<(usize, Vec<u8>)>) {
        let mut capture =
            SyntheticCaptureSource::with_resolution(WIDTH, HEIGHT, FPS).expect("synthetic 444");
        capture.start().expect("start synthetic");
        let mut frames = Vec::with_capacity(TOTAL_FRAMES);
        let mut refs = Vec::new();
        for idx in 0..TOTAL_FRAMES {
            let cpu = capture
                .next_frame(Duration::from_millis(50))
                .expect("capture synthetic frame");
            let bgra = cpu.surface.read_bgra().expect("read BGRA");
            let surface =
                Arc::new(MacSurface::from_bgra(WIDTH, HEIGHT, &bgra).expect("BGRA IOSurface"));
            if matches!(idx, 4 | 18 | 33) {
                refs.push((idx, bgra));
            }
            frames.push(CapturedFrame {
                frame_id: cpu.frame_id,
                capture_ts_us: cpu.capture_ts_us,
                width: WIDTH,
                height: HEIGHT,
                pixel_format: HwPixelFormat::Bgra8,
                dirty_rects: cpu.dirty_rects,
                move_rects: cpu.move_rects,
                surface,
                is_idle: false,
            });
        }
        capture.stop().expect("stop synthetic");
        (frames, refs)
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
// Release Gate 17 (USP v2): usp.audio_low_latency_p99_us
// ---------------------------------------------------------------------------

fn verify_audio_plc_recovery(
    sender: &mut UspSender,
    receiver: &mut UspReceiver,
    chaos: &ChaosTransport,
    drop_pcm: &[i16],
    next_pcm: &[i16],
    frame_samples: usize,
    last_good_peak: i32,
) -> (bool, i32, i32, f64) {
    chaos.set_config(ChaosDropConfig {
        random_loss_rate: 1.0,
        ..ChaosDropConfig::default()
    });
    let drop_sent = sender
        .send_audio_frame(drop_pcm, 2, AUDIO_SAMPLE_RATE_HZ, monotonic_now_us() as u32)
        .is_ok();
    chaos.set_config(ChaosDropConfig::default());
    let after_drop_sent = sender
        .send_audio_frame(next_pcm, 2, AUDIO_SAMPLE_RATE_HZ, monotonic_now_us() as u32)
        .is_ok();

    let (plc_ok, plc_peak, plc_max_step) =
        match receiver.poll_frame(Duration::from_secs(1)).ok().flatten() {
            Some(ReceivedFrame::Audio {
                is_plc: true,
                pcm: plc_pcm,
                ..
            }) => {
                let peak = plc_pcm
                    .iter()
                    .map(|&s| i32::from(s).abs())
                    .max()
                    .unwrap_or(0);
                let max_step = max_channel_step(&plc_pcm, 2);
                let bounded = plc_pcm.len() == frame_samples * 2
                    && peak > 0
                    && peak <= last_good_peak.saturating_add(1024)
                    && max_step <= 8_000;
                (bounded, peak, max_step)
            }
            _ => (false, 0, i32::MAX),
        };

    let post_plc_snr = match receiver.poll_frame(Duration::from_secs(1)).ok().flatten() {
        Some(ReceivedFrame::Audio {
            is_plc: false,
            pcm: rec_pcm,
            ..
        }) if rec_pcm.len() == next_pcm.len() => compute_pcm_snr_db(next_pcm, &rec_pcm),
        _ => 0.0,
    };

    (
        drop_sent && after_drop_sent && plc_ok,
        plc_peak,
        plc_max_step,
        post_plc_snr,
    )
}

fn run_timed_audio_loop(
    sender: &mut UspSender,
    receiver: &mut UspReceiver,
    scene: &mut DesktopScene,
    pcm_frames: &[Vec<i16>],
    frame_samples: usize,
) -> (Vec<u64>, f64, i32, bool) {
    let mut rtts_us = Vec::with_capacity(pcm_frames.len());
    let mut min_snr_db = f64::INFINITY;
    let mut last_good_peak = 0i32;
    let mut frames_ok = true;

    for (i, pcm) in pcm_frames.iter().enumerate() {
        if i.is_multiple_of(20) {
            scene.render_ide((i as u32) + 1, i / 20, false, None, None);
            let sync_ts = monotonic_now_us() as u32;
            let _ = sender.send_desktop_frame(scene.view(), &[], sync_ts);
            let _ = receiver.poll_frame(Duration::from_secs(1));
        }

        let ts = monotonic_now_us() as u32;
        let t0 = Instant::now();
        if sender
            .send_audio_frame(pcm, 2, AUDIO_SAMPLE_RATE_HZ, ts)
            .is_err()
        {
            frames_ok = false;
            break;
        }
        let rx = receiver.poll_frame(Duration::from_secs(1)).ok().flatten();
        let elapsed_us = u64::try_from(t0.elapsed().as_micros()).unwrap_or(u64::MAX);

        if let Some(ReceivedFrame::Audio {
            channels,
            sample_rate_hz,
            frame_samples: rx_samples,
            is_plc: false,
            pcm: dec_pcm,
            ..
        }) = rx
        {
            frames_ok &= channels == 2
                && sample_rate_hz == AUDIO_SAMPLE_RATE_HZ
                && usize::from(rx_samples) == frame_samples
                && dec_pcm.len() == pcm.len();
            min_snr_db = min_snr_db.min(compute_pcm_snr_db(pcm, &dec_pcm));
            last_good_peak = dec_pcm
                .iter()
                .map(|&s| i32::from(s).abs())
                .max()
                .unwrap_or(0);
            rtts_us.push(elapsed_us);
        } else {
            frames_ok = false;
            break;
        }
    }

    (rtts_us, min_snr_db, last_good_peak, frames_ok)
}

fn measure_audio_low_latency_p99(budget: &M0Budget) -> GateCheckResult {
    const W: u32 = 320;
    const H: u32 = 240;
    const FPS: u32 = 60;
    const WARMUP: usize = 20;
    const SAMPLES: usize = 200;
    const FRAME_SAMPLES: usize = AUDIO_SAMPLES_2_5MS as usize;

    let mut sender_cfg = SenderConfig::new(W, H, FPS, StreamMode::SharpDesktop);
    sender_cfg.poll_mode = fast_loopback_poll_mode();
    sender_cfg.pool_capacity = 512;

    let mut recv_cfg = ReceiverConfig::new(W, H, FPS, StreamMode::SharpDesktop);
    recv_cfg.poll_mode = fast_loopback_poll_mode();
    recv_cfg.pool_capacity = 512;

    let (mut sender, mut receiver, chaos) =
        bind_stream_chaos_pair(&sender_cfg, &recv_cfg, 0xA5, None, None);
    sender.set_audio_codec(AudioCodecTag::ImaAdpcm);

    let pcm_frames: Vec<Vec<i16>> = (0..(WARMUP + SAMPLES + 4))
        .map(|i| synth_stereo_sine_pcm_hz(FRAME_SAMPLES, i * FRAME_SAMPLES, 1_000.0, 2_000.0))
        .collect();

    let mut warmup_ok = true;
    for pcm in &pcm_frames[..WARMUP] {
        let ok_tx = sender
            .send_audio_frame(pcm, 2, AUDIO_SAMPLE_RATE_HZ, monotonic_now_us() as u32)
            .is_ok();
        let ok_rx = matches!(
            receiver.poll_frame(Duration::from_secs(1)).ok().flatten(),
            Some(ReceivedFrame::Audio { is_plc: false, .. })
        );
        if !ok_tx || !ok_rx {
            warmup_ok = false;
            break;
        }
    }

    let mut scene = DesktopScene::new(W, H, HybridPixelFormat::Bgra8);
    scene.render_ide(0, 0, false, None, None);
    let _ = sender.send_desktop_frame(scene.view(), &[], monotonic_now_us() as u32);
    let _ = receiver.poll_frame(Duration::from_secs(1));

    let (mut rtts_us, min_snr_db, last_good_peak, frames_ok) = run_timed_audio_loop(
        &mut sender,
        &mut receiver,
        &mut scene,
        &pcm_frames[WARMUP..WARMUP + SAMPLES],
        FRAME_SAMPLES,
    );
    let (plc_ok, plc_peak, plc_max_step, post_plc_snr) = verify_audio_plc_recovery(
        &mut sender,
        &mut receiver,
        &chaos,
        &pcm_frames[WARMUP + SAMPLES],
        &pcm_frames[WARMUP + SAMPLES + 1],
        FRAME_SAMPLES,
        last_good_peak,
    );

    let av = receiver.av_sync().snapshot();
    let av_ok = av.samples >= 8
        && receiver
            .av_sync()
            .is_within_budget_us(DEFAULT_AV_SYNC_BUDGET_US)
        && av.max_abs_skew_us <= DEFAULT_AV_SYNC_BUDGET_US;

    sender.shutdown();
    receiver.shutdown();

    rtts_us.sort_unstable();
    let p50 = percentile_u64(&rtts_us, 50);
    let p99 = percentile_u64(&rtts_us, 99);
    let max_us = *rtts_us.last().unwrap_or(&0);

    let all_ok = warmup_ok
        && frames_ok
        && rtts_us.len() == SAMPLES
        && min_snr_db >= 30.0
        && plc_ok
        && post_plc_snr >= 30.0
        && av_ok;
    let measured = if all_ok { p99 } else { u64::MAX };

    eval_upper_u64(
        "usp.audio_low_latency_p99_us",
        GateCategory::StreamUsp,
        measured,
        "us",
        budget.target_usp_audio_low_latency_p99_us,
        budget.max_usp_audio_low_latency_p99_us,
        format!(
            "{SAMPLES}x 2.5ms 48kHz IMA-ADPCM p50={p50}us p99={p99}us max={max_us}us | min_snr={min_snr_db:.1}dB post_plc_snr={post_plc_snr:.1}dB | plc_ok={plc_ok} (peak={plc_peak}, step={plc_max_step}) | av_skew_max={}us ({} samples)",
            av.max_abs_skew_us, av.samples,
        ),
    )
}

// ---------------------------------------------------------------------------
// Release Gate 18 (USP v2): usp.chaos_5pct_ltr_idr_count
// ---------------------------------------------------------------------------

struct ChaosLtrRunOutcome {
    decoded_count: usize,
    max_consecutive_misses: usize,
    freezes: u64,
    saw_non_idr_ltr: bool,
    final_exact: bool,
}

fn run_chaos_4slice_ltr_loop(
    sender: &mut UspSender,
    receiver: &mut UspReceiver,
    chaos: &ChaosTransport,
    capture: &mut SyntheticCaptureSource,
    frames: usize,
) -> ChaosLtrRunOutcome {
    chaos.set_config(ChaosDropConfig {
        seed: 0x5050_BEEF_CAFE_0007,
        random_loss_rate: 0.0,
        burst_period_packets: 40,
        burst_drop_len: 2,
        protect_control: true,
    });

    let mut decoded_count = 0usize;
    let mut consecutive_misses = 0usize;
    let mut max_consecutive_misses = 0usize;
    let mut freezes = 0u64;
    let mut saw_non_idr_ltr = false;

    for _ in 0..frames {
        let f = capture.next_frame(Duration::from_millis(50)).expect("f");
        let Ok(rep) = sender.send_captured_frame(&f) else {
            freezes += 1;
            break;
        };
        if rep.is_ltr_recovery && !rep.is_keyframe {
            saw_non_idr_ltr = true;
        }
        let mut got_frame = false;
        if let Ok(Some(ReceivedFrame::Video { .. })) = receiver.poll_frame(Duration::from_millis(4))
        {
            got_frame = true;
            decoded_count += 1;
            while matches!(
                receiver.poll_frame(Duration::ZERO).ok().flatten(),
                Some(ReceivedFrame::Video { .. })
            ) {
                decoded_count += 1;
            }
        }
        if got_frame {
            consecutive_misses = 0;
        } else {
            consecutive_misses += 1;
            max_consecutive_misses = max_consecutive_misses.max(consecutive_misses);
            if consecutive_misses == 3 {
                freezes += 1;
            }
        }
        let _ = sender.poll_feedback();
    }

    chaos.set_config(ChaosDropConfig::default());
    let mut final_exact = false;
    for _ in 0..5 {
        let f = capture.next_frame(Duration::from_millis(50)).expect("f");
        let _ = sender.send_captured_frame(&f);
        if let Ok(Some(ReceivedFrame::Video { decoded, .. })) =
            receiver.poll_frame(Duration::from_millis(200))
            && f.surface.read_bgra().ok() == decoded.surface.read_bgra().ok()
        {
            final_exact = true;
            break;
        }
        let _ = sender.poll_feedback();
    }

    ChaosLtrRunOutcome {
        decoded_count,
        max_consecutive_misses,
        freezes,
        saw_non_idr_ltr,
        final_exact,
    }
}

fn prime_clean_4slice_ltr(
    sender: &mut UspSender,
    receiver: &mut UspReceiver,
    capture: &mut SyntheticCaptureSource,
) -> bool {
    let mut ok = true;
    for _ in 0..3 {
        let f = capture.next_frame(Duration::from_millis(50)).expect("f");
        if let Ok(rep) = sender.send_captured_frame(&f) {
            ok &= rep.packets_sent >= 4;
        } else {
            return false;
        }
        if let Ok(Some(ReceivedFrame::Video { decoded, .. })) =
            receiver.poll_frame(Duration::from_secs(2))
        {
            ok &= f.surface.read_bgra().ok() == decoded.surface.read_bgra().ok();
        } else {
            return false;
        }
        thread::sleep(Duration::from_millis(2));
        let _ = sender.poll_feedback();
    }
    ok && sender.stats().ltr_confirmations >= 1
}

fn measure_chaos_5pct_ltr_idr_count(budget: &M0Budget) -> GateCheckResult {
    const W: u32 = 320;
    const H: u32 = 180;
    const FPS: u32 = 60;
    const CHAOS_FRAMES: usize = 360;

    let mut enc_cfg = EncodeConfig::low_latency(W, H, FPS, VideoCodec::Hevc);
    enc_cfg.slice_count = 4;
    enc_cfg.max_keyframe_interval = 0;
    let encoder = SyntheticVideoEncoder::new(enc_cfg).expect("4-slice synthetic encoder");
    let decoder = SyntheticVideoDecoder::new(DecodeConfig::low_latency(W, H, VideoCodec::Hevc))
        .expect("synthetic decoder");

    let mut sender_cfg = SenderConfig::new(W, H, FPS, StreamMode::UltraLowLatencyVideo);
    sender_cfg.initial_mtu = 8952;
    sender_cfg.min_fec_parity_m = 0;
    sender_cfg.preferred_slices_per_frame = 4;
    sender_cfg.ltr.refresh_interval_frames = 10;
    sender_cfg.pool_capacity = 2048;
    sender_cfg.poll_mode = fast_loopback_poll_mode();

    let mut recv_cfg = ReceiverConfig::new(W, H, FPS, StreamMode::UltraLowLatencyVideo);
    recv_cfg.max_symbol_bytes = 8952;
    recv_cfg.reassembler_slots = 32;
    recv_cfg.feedback_interval = Duration::from_millis(1);
    recv_cfg.pool_capacity = 2048;
    recv_cfg.poll_mode = fast_loopback_poll_mode();

    let (mut sender, mut receiver, chaos) = bind_stream_chaos_pair(
        &sender_cfg,
        &recv_cfg,
        0xA6,
        Some(Box::new(encoder)),
        Some(Box::new(decoder)),
    );
    sender.set_ltr_native_recovery(true);

    let mut capture = SyntheticCaptureSource::with_resolution(W, H, FPS).expect("synthetic cap");
    capture.start().expect("start cap");

    let prime_ok = prime_clean_4slice_ltr(&mut sender, &mut receiver, &mut capture);
    let out = run_chaos_4slice_ltr_loop(
        &mut sender,
        &mut receiver,
        &chaos,
        &mut capture,
        CHAOS_FRAMES,
    );

    let s_stats = sender.stats();
    let r_stats = receiver.stats();
    let c_stats = chaos.stats();
    let _ = capture.stop();
    sender.shutdown();
    receiver.shutdown();

    let invariants_ok = prime_ok
        && c_stats.total_dropped > 0
        && out.freezes == 0
        && s_stats.ltr_confirmations > 0
        && s_stats.ltr_recoveries > 0
        && r_stats.reassembler.frames_fec_recovered > 0
        && out.final_exact;
    let measured = if invariants_ok {
        s_stats.idr_fallbacks
    } else {
        u64::MAX
    };

    eval_upper_u64(
        "usp.chaos_5pct_ltr_idr_count",
        GateCategory::StreamUsp,
        measured,
        "idr",
        budget.target_usp_chaos_5pct_ltr_idr_count,
        budget.max_usp_chaos_5pct_ltr_idr_count,
        format!(
            "{CHAOS_FRAMES}f 4-slice 5% burst loss (dropped={}/{}) | decoded={} freezes={} (max_miss_run={}) | ltr_conf={} ltr_rec={} (non_idr={}) fec_rec={} idr={} | exact={}",
            c_stats.total_dropped,
            c_stats.total_submitted,
            out.decoded_count,
            out.freezes,
            out.max_consecutive_misses,
            s_stats.ltr_confirmations,
            s_stats.ltr_recoveries,
            out.saw_non_idr_ltr,
            r_stats.reassembler.frames_fec_recovered,
            s_stats.idr_fallbacks,
            out.final_exact,
        ),
    )
}

// ---------------------------------------------------------------------------
// USP v2 Gate Helper Functions
// ---------------------------------------------------------------------------

fn fast_loopback_poll_mode() -> PollMode {
    PollMode::SpinYield {
        spin_iters: 1024,
        yield_iters: 16,
        idle_sleep: Duration::from_micros(50),
    }
}

fn bind_stream_loopback_pair(
    sender_cfg: &SenderConfig,
    recv_cfg: &ReceiverConfig,
    session_salt: u8,
    encoder: Option<Box<dyn HardwareVideoEncoder>>,
    decoder: Option<Box<dyn HardwareVideoDecoder>>,
) -> (UspSender, UspReceiver) {
    let mut sid = [0x29u8; 16];
    sid[15] = session_salt;
    let creds = SessionCredentials::new([0x47u8; 32], sid, 0)
        .expect("creds")
        .with_cipher_suite(StreamCipherSuite::Aes128Gcm);

    let loopback_zero = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0);
    let placeholder = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 9);

    let sender = UspSender::bind_udp(*sender_cfg, &creds, loopback_zero, placeholder, encoder)
        .expect("bind USP sender");
    let sender_addr = sender.local_addr().expect("sender addr");
    let receiver = UspReceiver::bind_udp(*recv_cfg, &creds, loopback_zero, sender_addr, decoder)
        .expect("bind USP receiver");
    sender.set_peer_addr(receiver.local_addr().expect("recv addr"));
    (sender, receiver)
}

fn bind_stream_chaos_pair(
    sender_cfg: &SenderConfig,
    recv_cfg: &ReceiverConfig,
    session_salt: u8,
    encoder: Option<Box<dyn HardwareVideoEncoder>>,
    decoder: Option<Box<dyn HardwareVideoDecoder>>,
) -> (UspSender, UspReceiver, Arc<ChaosTransport>) {
    let mut sid = [0x5Cu8; 16];
    sid[15] = session_salt;
    let creds = SessionCredentials::new([0x47u8; 32], sid, 0)
        .expect("creds")
        .with_cipher_suite(StreamCipherSuite::Aes128Gcm);

    let loopback_zero = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0);
    let placeholder = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 9);
    let tx_cipher = creds
        .derive_cipher(SessionRole::Initiator)
        .expect("tx cipher");
    let rx_cipher = creds
        .derive_cipher(SessionRole::Responder)
        .expect("rx cipher");

    let mut tx_udp_cfg = UdpTransportConfig::new(loopback_zero, placeholder);
    tx_udp_cfg.poll_mode = sender_cfg.poll_mode;
    tx_udp_cfg.pool_capacity = sender_cfg.pool_capacity;
    tx_udp_cfg.pool_buf_size = sender_cfg.initial_mtu.max(LAN_JUMBO_MTU_BYTES);
    tx_udp_cfg.mtu = MtuConfig {
        initial_mtu: sender_cfg.initial_mtu,
        ..MtuConfig::default()
    };
    let tx_udp = Arc::new(UdpMediaTransport::bind(tx_udp_cfg, tx_cipher).expect("bind tx udp"));

    let mut rx_udp_cfg = UdpTransportConfig::new(loopback_zero, tx_udp.local_addr());
    rx_udp_cfg.poll_mode = recv_cfg.poll_mode;
    rx_udp_cfg.pool_capacity = recv_cfg.pool_capacity;
    rx_udp_cfg.pool_buf_size = recv_cfg.max_symbol_bytes.max(LAN_JUMBO_MTU_BYTES);
    let rx_udp = Arc::new(UdpMediaTransport::bind(rx_udp_cfg, rx_cipher).expect("bind rx udp"));
    tx_udp.set_peer_addr(rx_udp.local_addr());

    let chaos = Arc::new(ChaosTransport::new(
        Arc::clone(&tx_udp) as Arc<dyn MediaDatagramTransport>,
        ChaosDropConfig::default(),
    ));
    let sender = UspSender::with_transport(
        *sender_cfg,
        Arc::clone(&chaos) as Arc<dyn MediaDatagramTransport>,
        None,
        encoder,
    )
    .expect("create chaos sender");
    let receiver = UspReceiver::with_transport(
        *recv_cfg,
        Arc::clone(&rx_udp) as Arc<dyn MediaDatagramTransport>,
        decoder,
    )
    .expect("create chaos receiver");
    (sender, receiver, chaos)
}

fn build_oversized_annexb_idr() -> Vec<u8> {
    // 420 KB multi-NALU Annex-B 4K/3440x1440 IDR (> 2x 181.5 KB 1452B MTU FEC block cap).
    let mut big_idr = Vec::with_capacity(420_050);
    big_idr.extend_from_slice(&[0, 0, 0, 1, 0x40, 0x01, 0x0C, 0x01]); // VPS
    big_idr.extend_from_slice(&[0, 0, 0, 1, 0x42, 0x01, 0x01, 0x60]); // SPS
    big_idr.extend_from_slice(&[0, 0, 0, 1, 0x44, 0x01, 0xC1, 0x72]); // PPS
    big_idr.extend_from_slice(&[0, 0, 0, 1, 0x26, 0x01]); // Slice 0 (~140 KB)
    for i in 0..140_000usize {
        big_idr.push(((i * 31 + 7) & 0xFF) as u8);
    }
    big_idr.extend_from_slice(&[0, 0, 0, 1, 0x26, 0x01]); // Slice 1 (~280 KB)
    for i in 0..280_000usize {
        big_idr.push(((i * 17 + 13) & 0xFF) as u8);
    }
    big_idr
}

fn build_perf_cursor_shape() -> CursorShape {
    let mut pixels = vec![0u8; 32 * 32 * 4];
    for y in 0..20usize {
        for x in 0..=y.min(12) {
            let off = (y * 32 + x) * 4;
            if x == 0 || x == y.min(12) || y == 19 {
                pixels[off..off + 4].copy_from_slice(&[255, 255, 255, 255]);
            } else {
                pixels[off..off + 4].copy_from_slice(&[235, 118, 37, 255]);
            }
        }
    }
    CursorShape::new(32, 32, 0, 0, pixels).expect("valid perf cursor shape")
}

fn synth_stereo_sine_pcm(frame_samples: usize, start_sample: usize) -> Vec<i16> {
    synth_stereo_sine_pcm_hz(frame_samples, start_sample, 440.0, 660.0)
}

fn synth_stereo_sine_pcm_hz(
    frame_samples: usize,
    start_sample: usize,
    left_hz: f64,
    right_hz: f64,
) -> Vec<i16> {
    let mut out = Vec::with_capacity(frame_samples * 2);
    for i in 0..frame_samples {
        let t = ((start_sample + i) as f64) / f64::from(AUDIO_SAMPLE_RATE_HZ);
        let left = ((t * left_hz * TAU).sin() * 20_000.0) as i16;
        let right = ((t * right_hz * TAU).sin() * 16_000.0) as i16;
        out.push(left);
        out.push(right);
    }
    out
}

fn compute_pcm_snr_db(orig: &[i16], dec: &[i16]) -> f64 {
    let mut sig = 0.0f64;
    let mut err = 0.0f64;
    for (&o, &d) in orig.iter().zip(dec.iter()) {
        let of = f64::from(o);
        let df = of - f64::from(d);
        sig += of * of;
        err += df * df;
    }
    if err <= 1e-9 {
        return 99.0;
    }
    10.0 * (sig / err).log10()
}

fn max_channel_step(pcm: &[i16], channels: usize) -> i32 {
    if channels == 0 || pcm.len() <= channels {
        return 0;
    }
    let mut max_step = 0i32;
    for i in channels..pcm.len() {
        let diff = (i32::from(pcm[i]) - i32::from(pcm[i - channels])).abs();
        max_step = max_step.max(diff);
    }
    max_step
}

fn count_pixel_errors(expected: &[u8], actual: &[u8]) -> usize {
    if expected.len() != actual.len() {
        return expected.len().max(actual.len()) / 4;
    }
    expected
        .as_chunks::<4>()
        .0
        .iter()
        .zip(actual.as_chunks::<4>().0.iter())
        .filter(|(a, b)| a != b)
        .count()
}

fn percentile_f64(samples: &[f64], pct: f64) -> f64 {
    if samples.is_empty() {
        return 0.0;
    }
    let mut sorted = samples.to_vec();
    sorted.sort_by(f64::total_cmp);
    let max_idx = sorted.len() - 1;
    let idx = ((max_idx as f64) * pct / 100.0).round() as usize;
    sorted[idx.min(max_idx)]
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

// ---------------------------------------------------------------------------
// Deterministic Gate 5 (USP v2.1): usp.hybrid_tab_switch_cache_hit_pct
// ---------------------------------------------------------------------------

#[allow(clippy::too_many_lines)]
fn check_usp_hybrid_tab_switch_cache_and_breaker(budget: &M0Budget) -> GateCheckResult {
    use unbezel_stream_hybrid::{
        FramePlan,
        history::{CpuOverloadBreaker, CpuOverloadConfig, CpuOverloadState},
    };

    const WIDTH: u32 = 1920;
    const HEIGHT: u32 = 1080;
    let fmt = PixelFormat::Bgra8;

    let mut tab_a = DesktopScene::new(WIDTH, HEIGHT, fmt);
    tab_a.render_ide(0, 0, false, None, None);

    let mut tab_b = DesktopScene::new(WIDTH, HEIGHT, fmt);
    tab_b.render_ide(480, 12, true, Some(3), None);

    let cfg = HybridConfig {
        enable_video_routing: false,
        enable_scroll_detection: false,
        enable_tile_history_cache: true,
        ..HybridConfig::default()
    };
    let mut encoder = HybridEncoder::new(WIDTH, HEIGHT, fmt, cfg).expect("hybrid encoder");
    let mut compositor = Compositor::new(WIDTH, HEIGHT, fmt).expect("compositor");

    // Cold cycle: Tab A -> Tab B -> Tab A warms both full screens and their diff-shaped tiles in
    // the 1024-slot ring arena (matching realistic multi-tab IDE workflow).
    let cold_a_bytes = {
        let plan = encoder.encode_frame(tab_a.view(), &[]).expect("cold tab A");
        let b = plan.raw_hybrid_bytes();
        apply_frame_plan(&mut compositor, plan).expect("apply cold tab A");
        b
    };
    let cold_b_bytes = {
        let plan = encoder.encode_frame(tab_b.view(), &[]).expect("cold tab B");
        let b = plan.raw_hybrid_bytes();
        apply_frame_plan(&mut compositor, plan).expect("apply cold tab B");
        b
    };
    let warm_a_bytes = {
        let plan = encoder.encode_frame(tab_a.view(), &[]).expect("warm tab A");
        let b = plan.raw_hybrid_bytes();
        apply_frame_plan(&mut compositor, plan).expect("apply warm tab A");
        b
    };
    assert_eq!(compositor.pixel_diff_count(tab_a.pixels()), 0);

    // Independently verify `rollback_last_frame_history()` preserves exact sender/receiver cache
    // lock-step when a transport discards staged hybrid tiles in favor of video fallback.
    let rollback_lockstep = {
        let mut rb_enc = HybridEncoder::new(WIDTH, HEIGHT, fmt, cfg).expect("rb enc");
        let mut rb_comp = Compositor::new(WIDTH, HEIGHT, fmt).expect("rb comp");
        let p0 = rb_enc.encode_frame(tab_a.view(), &[]).expect("rb f0");
        apply_frame_plan(&mut rb_comp, p0).expect("rb apply f0");
        let _discarded = rb_enc
            .encode_frame(tab_b.view(), &[])
            .expect("rb discarded");
        rb_enc.rollback_last_frame_history();
        rb_enc.history_cache().inserts() == rb_comp.tile_history().inserts()
    };

    // Steady-state Tab A -> Tab B -> Tab A switch: 0 allocs, 0 px err, >=95% HistoryRef hits!
    let ((non_solid_tiles, revisit_hits, revisit_bytes, err_b, err_a), alloc_stats) =
        measure_allocations(|| {
            let mut non_solid = 0usize;
            let mut total_hits = 0usize;
            let mut total_bytes = 0usize;

            let plan_b = encoder
                .encode_frame(tab_b.view(), &[])
                .expect("revisit tab B");
            if let FramePlan::Update(u) = plan_b {
                non_solid += u
                    .damage_tile_refs()
                    .iter()
                    .filter(|t| t.header.encoding != unbezel_stream_proto::TileEncoding::SolidFill)
                    .count();
                total_hits += u.history_ref_count();
                total_bytes += u.raw_hybrid_bytes();
            }
            apply_frame_plan(&mut compositor, plan_b).expect("apply revisit tab B");
            let diff_b = compositor.pixel_diff_count(tab_b.pixels());

            let plan_a = encoder
                .encode_frame(tab_a.view(), &[])
                .expect("revisit tab A");
            if let FramePlan::Update(u) = plan_a {
                non_solid += u
                    .damage_tile_refs()
                    .iter()
                    .filter(|t| t.header.encoding != unbezel_stream_proto::TileEncoding::SolidFill)
                    .count();
                total_hits += u.history_ref_count();
                total_bytes += u.raw_hybrid_bytes();
            }
            apply_frame_plan(&mut compositor, plan_a).expect("apply revisit tab A");
            let diff_a = compositor.pixel_diff_count(tab_a.pixels());

            (non_solid, total_hits, total_bytes, diff_b, diff_a)
        });

    // Deterministic CPU overload breaker verification.
    let mut breaker = CpuOverloadBreaker::new(CpuOverloadConfig {
        pass_budget_us: 5_000,
        per_tile_budget_us: 450,
        strike_limit: 15,
        cooldown_ms: 5_000,
    });
    let mut breaker_ok =
        breaker.record_pass(6_000, 200, 0) == CpuOverloadState::Healthy && breaker.strikes() == 0;
    for i in 0..14u64 {
        breaker_ok &= breaker.record_pass(6_000, 4, 100 + i * 16) == CpuOverloadState::Healthy;
    }
    breaker_ok &= breaker.record_pass(6_000, 4, 400) == CpuOverloadState::Tripped;
    breaker_ok &= breaker.is_tripped(5_399) && !breaker.is_tripped(5_400);
    breaker_ok &= breaker.record_pass(600, 4, 5_400) == CpuOverloadState::Healthy;

    let cold_pair = cold_b_bytes + warm_a_bytes.max(cold_a_bytes);
    let reduction_x = (cold_pair as f64) / (revisit_bytes.max(1) as f64);
    let hit_pct = if non_solid_tiles > 0 {
        (revisit_hits as f64) * 100.0 / (non_solid_tiles as f64)
    } else {
        0.0
    };
    let all_ok = err_a == 0
        && err_b == 0
        && alloc_stats.alloc_count == 0
        && rollback_lockstep
        && breaker_ok
        && non_solid_tiles > 0
        && reduction_x >= 10.0;
    let measured = if all_ok { hit_pct } else { 0.0 };

    eval_lower_f64(
        "usp.hybrid_tab_switch_cache_hit_pct",
        GateCategory::StreamUsp,
        measured,
        "%",
        budget.target_usp_hybrid_tab_switch_cache_hit_pct,
        budget.min_usp_hybrid_tab_switch_cache_hit_pct,
        format!(
            "1080p Tab A<->B hits={revisit_hits}/{non_solid_tiles} ({hit_pct:.1}%) | \
             bytes={revisit_bytes}B vs cold={cold_pair}B ({reduction_x:.1}x) | \
             px_err={err_a}+{err_b} allocs={} rollback_ok={rollback_lockstep} breaker_ok={breaker_ok}",
            alloc_stats.alloc_count
        ),
    )
}

// ---------------------------------------------------------------------------
// Release Gate 19 (USP v2.1 macOS HW): usp.gpu_metal_hybrid_cas_compose_p50_us
// ---------------------------------------------------------------------------

#[cfg(not(target_os = "macos"))]
fn measure_gpu_metal_hybrid_cas_compose(budget: &M0Budget) -> GateCheckResult {
    skipped_unavailable_f64(
        "usp.gpu_metal_hybrid_cas_compose_p50_us",
        GateCategory::StreamUsp,
        "us",
        budget.target_usp_gpu_metal_hybrid_cas_compose_p50_us,
        budget.max_usp_gpu_metal_hybrid_cas_compose_p50_us,
        "macOS Metal GPU hybrid mask + CAS shader not applicable on this OS",
    )
}

#[cfg(target_os = "macos")]
#[allow(clippy::too_many_lines)]
fn measure_gpu_metal_hybrid_cas_compose(budget: &M0Budget) -> GateCheckResult {
    use unbezel_stream_hw::mac::{MacMetalSurfacePresenter, MacSurface};

    const WIDTH: u32 = 1920;
    const HEIGHT: u32 = 1080;
    const TILE: u32 = 64;
    const WARMUP: usize = 5;
    const STEADY: usize = 60;

    let presenter = match MacMetalSurfacePresenter::new() {
        Ok(p) => p,
        Err(err) => {
            return skipped_unavailable_f64(
                "usp.gpu_metal_hybrid_cas_compose_p50_us",
                GateCategory::StreamUsp,
                "us",
                budget.target_usp_gpu_metal_hybrid_cas_compose_p50_us,
                budget.max_usp_gpu_metal_hybrid_cas_compose_p50_us,
                format!("Metal presenter unavailable: {err}"),
            );
        }
    };

    let mut video_bgra = vec![0u8; (WIDTH * HEIGHT * 4) as usize];
    for y in 0..HEIGHT {
        for x in 0..WIDTH {
            let o = ((y * WIDTH + x) * 4) as usize;
            let stripe = ((x / 8) ^ (y / 8)) & 1;
            let v = if stripe == 0 { 60u8 } else { 200u8 };
            video_bgra[o] = v;
            video_bgra[o + 1] = 120;
            video_bgra[o + 2] = 255 - v;
            video_bgra[o + 3] = 255;
        }
    }
    let nv12 = MacSurface::from_bgra_as_nv12(WIDTH, HEIGHT, &video_bgra).expect("NV12 IOSurface");

    let mut lossless_rgba = vec![0u8; (WIDTH * HEIGHT * 4) as usize];
    for y in 0..HEIGHT {
        for x in 0..WIDTH {
            let o = ((y * WIDTH + x) * 4) as usize;
            lossless_rgba[o] = (x & 0xFF) as u8;
            lossless_rgba[o + 1] = (y & 0xFF) as u8;
            lossless_rgba[o + 2] = 0x5A;
            lossless_rgba[o + 3] = 0xFF;
        }
    }
    let cols = WIDTH.div_ceil(TILE);
    let rows = HEIGHT.div_ceil(TILE);
    let mut mask = vec![0u8; (cols * rows) as usize];
    for ty in 0..rows {
        for tx in 0..cols {
            mask[(ty * cols + tx) as usize] = u8::from(tx >= cols / 2);
        }
    }

    // Correctness pass with readback: exact 0 px err on mask==0 lossless tiles + real CAS delta.
    let mut out_cas = vec![0u8; (WIDTH * HEIGHT * 4) as usize];
    let mut out_nocas = vec![0u8; (WIDTH * HEIGHT * 4) as usize];
    let t_cas = presenter
        .compose_hybrid_cas(
            &nv12,
            Some(&lossless_rgba),
            Some((&mask, cols, rows, TILE)),
            0.35,
            Some(&mut out_cas),
        )
        .expect("Metal hybrid CAS compose");
    let _t_nocas = presenter
        .compose_hybrid_cas(
            &nv12,
            Some(&lossless_rgba),
            Some((&mask, cols, rows, TILE)),
            0.0,
            Some(&mut out_nocas),
        )
        .expect("Metal hybrid no-CAS compose");

    let split_x = (cols / 2) * TILE;
    let mut sharp_px_err = 0usize;
    let mut cas_changed_px = 0usize;
    for y in 0..HEIGHT {
        for x in 0..WIDTH {
            let o = ((y * WIDTH + x) * 4) as usize;
            if x < split_x {
                if out_cas[o..o + 4] != lossless_rgba[o..o + 4] {
                    sharp_px_err += 1;
                }
            } else if out_cas[o..o + 3] != out_nocas[o..o + 3] {
                cas_changed_px += 1;
            }
        }
    }

    for _ in 0..WARMUP {
        let _ = presenter
            .compose_hybrid_cas(
                &nv12,
                Some(&lossless_rgba),
                Some((&mask, cols, rows, TILE)),
                0.35,
                None,
            )
            .expect("warmup GPU compose");
    }

    let mut gpu_samples_us = Vec::with_capacity(STEADY);
    let mut all_zero_copy = t_cas.zero_copy;
    for _ in 0..STEADY {
        let t = presenter
            .compose_hybrid_cas(
                &nv12,
                Some(&lossless_rgba),
                Some((&mask, cols, rows, TILE)),
                0.35,
                None,
            )
            .expect("steady GPU compose");
        all_zero_copy &= t.zero_copy && t.cas_applied && t.hybrid_mask_applied;
        gpu_samples_us.push(t.gpu_compose_us as f64);
    }

    let p50 = percentile_f64(&gpu_samples_us, 50.0);
    let p99 = percentile_f64(&gpu_samples_us, 99.0);
    let valid = all_zero_copy && sharp_px_err == 0 && cas_changed_px > 10_000;
    let measured = if valid { p50 } else { 999_999.0 };

    eval_upper_f64(
        "usp.gpu_metal_hybrid_cas_compose_p50_us",
        GateCategory::StreamUsp,
        measured,
        "us",
        budget.target_usp_gpu_metal_hybrid_cas_compose_p50_us,
        budget.max_usp_gpu_metal_hybrid_cas_compose_p50_us,
        format!(
            "device=\"{}\" 1080p NV12+R8UI({} sharp/{} video)+CAS(0.35) gpu_p50={p50:.1}us gpu_p99={p99:.1}us | sharp_px_err={sharp_px_err} cas_px={cas_changed_px} zero_copy={all_zero_copy}",
            presenter.device_name(),
            t_cas.sharp_tiles,
            t_cas.video_tiles,
        ),
    )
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
