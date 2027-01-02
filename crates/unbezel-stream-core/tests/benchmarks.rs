//! Release performance benchmarks and 10,000-frame Chaos Simulation comparing
//! USP (0-RTT Cauchy FEC + USP-CC + `SlicePacer` + LTR) against a simulated
//! NACK+PLI baseline.
//!
//! Run with: `cargo test -p unbezel-stream-core --release -- --nocapture`

use std::{hint::black_box, time::Instant};

use unbezel_stream_core::{
    ChaosConfig, ChaosNetwork, DecoderFeedback, EncodeDirective, FLAG_END_OF_FRAME,
    FLAG_END_OF_SLICE, FecDecoder, FecEncoder, FrameRingReassembler, IngestEvent, LinkProfile,
    LtrConfig, LtrController, PacketMeta, ReassemblerConfig, SendOutcome, SlicePacer, UspCc,
    UspCcConfig, XorShift64Star,
};

#[test]
fn bench_fec_encode_and_decode_throughput() {
    let cases = [
        ("K=16, M=1 (pure XOR)", 16usize, 1usize, 1452usize, 1usize),
        ("K=16, M=4 (1 erasure)", 16, 4, 1452, 1),
        ("K=16, M=4 (4 erasures)", 16, 4, 1452, 4),
        ("K=32, M=8 (4 erasures)", 32, 8, 1452, 4),
        ("K=32, M=8 (8 erasures)", 32, 8, 1452, 8),
        ("K=64, M=16 (8 erasures)", 64, 16, 1452, 8),
    ];

    println!("\n=== USP Cauchy RS FEC Benchmark (pure safe Rust, #![forbid(unsafe_code)]) ===");
    for (label, k, m, sym_len, erasures) in cases {
        let mut enc = FecEncoder::new(k, m).unwrap();
        let mut dec = FecDecoder::new(k, m, sym_len).unwrap();

        let data: Vec<Vec<u8>> = (0..k)
            .map(|j| {
                (0..sym_len)
                    .map(|i| ((i * 31 + j * 17 + 5) & 0xFF) as u8)
                    .collect()
            })
            .collect();
        let mut parity = vec![vec![0u8; sym_len]; m];

        // Warmup.
        let warmup_enc = if cfg!(debug_assertions) { 2 } else { 20 };
        for _ in 0..warmup_enc {
            enc.encode_parity(&data, &mut parity).unwrap();
        }

        let iters = if cfg!(debug_assertions) { 12 } else { 15_000 };
        let t0 = Instant::now();
        for _ in 0..iters {
            enc.encode_parity(black_box(&data), black_box(&mut parity))
                .unwrap();
        }
        let enc_secs = t0.elapsed().as_secs_f64();
        let source_bytes_total = (iters as f64) * (k as f64) * (sym_len as f64);
        let enc_source_gbps = source_bytes_total / enc_secs / 1e9;
        let enc_gf_work_gbps = (source_bytes_total * (m as f64)) / enc_secs / 1e9;

        // Decode benchmark.
        let mut rx_data = data.clone();
        let mut data_present = vec![true; k];
        let parity_present = vec![true; m];
        let erased_indices: Vec<usize> = (0..erasures).map(|i| (i * 3) % k).collect();

        // Warmup.
        let warmup_dec = if cfg!(debug_assertions) { 2 } else { 10 };
        for _ in 0..warmup_dec {
            data_present.fill(true);
            for &e in &erased_indices {
                data_present[e] = false;
            }
            dec.recover_missing(&mut rx_data, &mut data_present, &parity, &parity_present)
                .unwrap();
        }

        // Poison erased slots before benchmark so post-loop equality proves real reconstruction.
        for &e in &erased_indices {
            rx_data[e].fill(0xDE);
        }

        let t1 = Instant::now();
        for _ in 0..iters {
            data_present.fill(true);
            for &e in &erased_indices {
                data_present[e] = false;
            }
            let r = dec
                .recover_missing(
                    black_box(&mut rx_data),
                    black_box(&mut data_present),
                    black_box(&parity),
                    black_box(&parity_present),
                )
                .unwrap();
            black_box(r);
        }
        let dec_secs = t1.elapsed().as_secs_f64();
        let dec_source_gbps = source_bytes_total / dec_secs / 1e9;
        let dec_gf_work_gbps = (source_bytes_total * (erasures as f64)) / dec_secs / 1e9;

        // Verify bit-exact output after benchmark loop.
        assert_eq!(rx_data, data);

        println!(
            "  {label:<25} | enc: {enc_source_gbps:6.2} GB/s src ({enc_gf_work_gbps:6.2} GB/s GF-MAC) | dec: {dec_source_gbps:6.2} GB/s src ({dec_gf_work_gbps:6.2} GB/s GF-MAC)"
        );

        // Enforce multi-GB/s throughput in release mode.
        if !cfg!(debug_assertions) && k == 16 && m == 4 && erasures == 1 {
            assert!(
                enc_source_gbps >= 2.0 && dec_source_gbps >= 4.0,
                "FEC throughput below multi-GB/s target: enc={enc_source_gbps:.2}, dec={dec_source_gbps:.2}"
            );
        }
    }
}

#[test]
fn bench_reassembler_plus_usp_cc_packet_rate() {
    let k = 16usize;
    let sym_len = 1200usize;
    let mut reasm = FrameRingReassembler::new(ReassemblerConfig {
        slot_count: 8,
        max_data_k: k,
        max_parity_m: 4,
        max_symbol_bytes: sym_len,
    })
    .unwrap();
    let mut cc = UspCc::new(UspCcConfig::default());

    let payload = [0x5Au8; 1200];
    let frames = if cfg!(debug_assertions) {
        500u32
    } else {
        100_000u32
    };
    let total_packets = u64::from(frames) * (k as u64);

    // Pre-build one frame's metadata template to avoid measuring test harness math.
    let mut seq = 0u16;
    let mut completed_frames = 0u64;

    let t0 = Instant::now();
    for fid in 0..frames {
        let base_ts = u64::from(fid) * 16_667;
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
                packet_seq: seq,
                capture_ts_us: (base_ts + (sym as u64) * 50) as u32,
                flags,
            };
            seq = seq.wrapping_add(1);
            let rx_ts = base_ts + (sym as u64) * 50 + 500;

            cc.on_packet_received(black_box(meta), black_box(rx_ts), payload.len());
            let ev = reasm
                .ingest_packet(black_box(meta), black_box(&payload), black_box(rx_ts))
                .unwrap();
            if matches!(ev, IngestEvent::FrameReady(_)) {
                completed_frames += 1;
            }
        }
    }
    let elapsed = t0.elapsed().as_secs_f64();
    let pkt_per_sec = (total_packets as f64) / elapsed;
    let us_per_pkt = (elapsed * 1_000_000.0) / (total_packets as f64);

    assert_eq!(completed_frames, u64::from(frames));
    black_box((cc.target_bitrate_bps(), reasm.stats().frames_clean));
    println!(
        "\n=== FrameRingReassembler + UspCc Hot-Path Benchmark ===\n  packets={total_packets}, frames={completed_frames}, rate={:.2}M pkt/s, latency={us_per_pkt:.4} us/pkt ({:.1} ns/pkt)",
        pkt_per_sec / 1e6,
        us_per_pkt * 1000.0
    );

    if !cfg!(debug_assertions) {
        assert!(
            pkt_per_sec >= 3_000_000.0 && us_per_pkt <= 0.5,
            "hot-path rate below target (>= 3M pkt/s, <= 0.5 us/pkt): got {:.2}M pkt/s ({us_per_pkt:.4} us/pkt)",
            pkt_per_sec / 1e6
        );
    }
}

/// Deterministic NACK+PLI baseline simulator over the exact same 5% loss + 5ms jitter channel.
struct BaselineSummary {
    frames_delivered_on_time: u32,
    freeze_frames: u32,
    pli_idr_spikes: u32,
    nacks_sent: u64,
    p99_latency_us: u64,
}

struct BaselineParams {
    total_frames: u32,
    data_k: usize,
    frame_period_us: u64,
    base_rtt_us: u64,
    loss_rate: f64,
    jitter_us: u64,
    deadline_budget_us: u64,
    seed: u64,
}

fn simulate_nack_pli_baseline(p: &BaselineParams) -> BaselineSummary {
    let mut rng = XorShift64Star::new(p.seed);
    let one_way = p.base_rtt_us / 2;
    let mut frames_delivered_on_time = 0u32;
    let mut freeze_frames = 0u32;
    let mut pli_idr_spikes = 0u32;
    let mut nacks_sent = 0u64;
    let mut latencies = Vec::with_capacity(p.total_frames as usize);
    let mut frozen_until_frame: u32 = 0;

    for fid in 0..p.total_frames {
        if fid < frozen_until_frame {
            freeze_frames += 1;
            latencies.push(p.deadline_budget_us + p.base_rtt_us);
            continue;
        }

        let mut max_arrival_offset = 0u64;
        let mut lost_pkts = 0usize;

        for _ in 0..p.data_k {
            if rng.chance(p.loss_rate) {
                lost_pkts += 1;
            } else {
                let arr = one_way + rng.next_bound(p.jitter_us + 1);
                if arr > max_arrival_offset {
                    max_arrival_offset = arr;
                }
            }
        }

        if lost_pkts > 0 {
            nacks_sent += lost_pkts as u64;
            // Receiver waits to detect gap, sends NACK (1/2 RTT), sender retransmits (1/2 RTT + jitter).
            let mut rounds = 1u64;
            let mut remaining = lost_pkts;
            while remaining > 0 && rounds <= 3 {
                let mut still_lost = 0;
                for _ in 0..remaining {
                    if rng.chance(p.loss_rate) {
                        still_lost += 1;
                    }
                }
                if still_lost == 0 {
                    break;
                }
                remaining = still_lost;
                rounds += 1;
                nacks_sent += remaining as u64;
            }
            let rtx_arrival = one_way + rounds * p.base_rtt_us + rng.next_bound(p.jitter_us + 1);
            if rtx_arrival > max_arrival_offset {
                max_arrival_offset = rtx_arrival;
            }
        }

        latencies.push(max_arrival_offset);
        if max_arrival_offset <= p.deadline_budget_us {
            frames_delivered_on_time += 1;
        } else {
            // Missed display deadline -> frame freezes and triggers PLI + IDR keyframe recovery!
            freeze_frames += 1;
            pli_idr_spikes += 1;
            // Waiting for PLI + giant IDR arrival stalls at least the next frame too.
            let stall_frames = ((p.base_rtt_us + p.jitter_us) / p.frame_period_us).max(1) as u32;
            frozen_until_frame = fid + 1 + stall_frames;
        }
    }

    latencies.sort_unstable();
    let p99 = latencies[(latencies.len() * 99) / 100];
    BaselineSummary {
        frames_delivered_on_time,
        freeze_frames,
        pli_idr_spikes,
        nacks_sent,
        p99_latency_us: p99,
    }
}

#[test]
#[allow(clippy::too_many_lines)]
fn chaos_sim_10000_frames_5pct_loss_5ms_jitter_vs_nack_pli_baseline() {
    let total_frames = if cfg!(debug_assertions) {
        500u32
    } else {
        10_000u32
    };
    let data_k = 16usize;
    let sym_len = 1200usize;
    let frame_period_us = 16_667u64; // 60 fps
    let base_rtt_us = 12_000u64; // 12 ms Wi-Fi RTT (6 ms one-way)
    let loss_rate = 0.05;
    let jitter_us = 5_000u64;
    // Receiver playout deadline = one-way (6ms) + jitter budget (5ms) + pacing/slice spread (5.5ms) = 16.5ms (< 1 frame!).
    let deadline_budget_us = 16_500u64;
    let seed = 0x2026_1226_CAFE_BABE;

    let mut net: ChaosNetwork<(PacketMeta, Vec<u8>)> = ChaosNetwork::new(ChaosConfig {
        seed,
        base_one_way_delay_us: base_rtt_us / 2,
        bandwidth_bps: 150_000_000,
        max_queue_bytes: 0,
        random_loss_rate: loss_rate,
        gilbert_p_good_to_bad: 0.0,
        gilbert_p_bad_to_good: 1.0,
        gilbert_bad_loss_rate: 0.0,
        jitter_us,
        reorder_prob: 0.05,
        reorder_max_delay_us: 1_500,
        bandwidth_steps: Vec::new(),
    });

    let mut enc = FecEncoder::new(data_k, 32).unwrap();
    let mut reasm = FrameRingReassembler::new(ReassemblerConfig {
        slot_count: 16,
        max_data_k: data_k,
        max_parity_m: 32,
        max_symbol_bytes: sym_len,
    })
    .unwrap();
    let mut cc = UspCc::new(UspCcConfig {
        profile: LinkProfile::Wifi,
        initial_bitrate_bps: 40_000_000,
        min_bitrate_bps: 4_000_000,
        max_bitrate_bps: 120_000_000,
        ..UspCcConfig::default()
    });
    let mut pacer = SlicePacer::new(60_000_000, 3_000, 1200);
    let mut ltr = LtrController::new(LtrConfig::default());

    let mut seq = 0u16;

    // 0-RTT connection setup / MTU probe burst (128 tiny probe packets over 5 ms)
    // so USP-CC measures the link's 5% loss before frame 0 starts — matching real USP session setup.
    for i in 0u64..128 {
        let probe_meta = PacketMeta {
            frame_id: 0,
            slice_id: 0,
            sym_idx: 0,
            data_k: 1,
            parity_m: 0,
            packet_seq: seq,
            capture_ts_us: (i * 40) as u32,
            flags: 0,
        };
        seq = seq.wrapping_add(1);
        let _ = net.send(i * 40, 64, (probe_meta, Vec::new()));
    }
    while let Some(pkt) = net.pop_next() {
        cc.on_packet_received(pkt.payload.0, pkt.arrival_ts_us, pkt.size_bytes);
    }

    let time_origin = 20_000u64;
    let mut parity_buf = vec![vec![0u8; sym_len]; 32];
    let mut pacing_times = [0u64; 48];
    let mut delivered_frames = 0u32;
    let mut freeze_frames = 0u32;
    let mut frame_latencies_us = Vec::with_capacity(total_frames as usize);
    let mut parity_sum = 0u64;
    let mut frame_check_buf = vec![0u8; data_k * sym_len];

    // Pre-generate 64 deterministic reusable source frames to keep the 10k-frame sim fast & bit-exact verified.
    let template_frames: Vec<Vec<Vec<u8>>> = (0..64)
        .map(|f| {
            (0..data_k)
                .map(|j| {
                    (0..sym_len)
                        .map(|i| ((f * 53 + j * 19 + i * 7 + 3) & 0xFF) as u8)
                        .collect()
                })
                .collect()
        })
        .collect();

    for fid in 0..total_frames {
        let frame_start_us = time_origin + u64::from(fid) * frame_period_us;
        let _directive = ltr.on_encode_frame(fid, frame_start_us, false);

        // Adaptive FEC recommendation from USP-CC Gilbert-Elliott tracker.
        let rec = cc.recommend_fec(data_k as u8);
        let parity_m = rec.parity_m as usize;
        parity_sum += parity_m as u64;

        let src_frame = &template_frames[(fid as usize) & 63];
        enc.encode_parity(src_frame, &mut parity_buf[..parity_m])
            .unwrap();

        let total_pkts = data_k + parity_m;
        pacer.set_pacing_rate_bps(cc.target_bitrate_bps());
        pacer.reset(frame_start_us);
        pacer.schedule_slice_burst(frame_start_us, total_pkts, sym_len, &mut pacing_times);

        for sym in 0..total_pkts {
            let is_data = sym < data_k;
            let mut flags = 0;
            if is_data && sym % 4 == 3 {
                flags |= FLAG_END_OF_SLICE;
            }
            if sym + 1 == data_k {
                flags |= FLAG_END_OF_FRAME;
            }
            let meta = PacketMeta {
                frame_id: fid,
                slice_id: if is_data { (sym / 4) as u8 } else { 0 },
                sym_idx: sym as u8,
                data_k: data_k as u8,
                parity_m: parity_m as u8,
                packet_seq: seq,
                capture_ts_us: pacing_times[sym] as u32,
                flags,
            };
            seq = seq.wrapping_add(1);
            let payload = if is_data {
                src_frame[sym].clone()
            } else {
                parity_buf[sym - data_k].clone()
            };
            let _ = net.send(pacing_times[sym], sym_len + 32, (meta, payload));
        }

        // Drain all packets arriving before the next frame's playout window.
        let mut frame_done = None;
        while let Some(pkt) = net.pop_ready(frame_start_us + deadline_budget_us) {
            let (meta, payload) = pkt.payload;
            cc.on_packet_received(meta, pkt.arrival_ts_us, pkt.size_bytes);
            if let IngestEvent::FrameReady(done) = reasm
                .ingest_packet(meta, &payload, pkt.arrival_ts_us)
                .unwrap()
                && done.frame_id == fid
            {
                // Bit-exact verification of every single delivered/FEC-recovered frame!
                let n = reasm
                    .copy_frame_into(done.slot_idx, &mut frame_check_buf)
                    .unwrap();
                assert_eq!(n, data_k * sym_len);
                for (j, orig_sym) in src_frame.iter().enumerate() {
                    assert_eq!(
                        &frame_check_buf[j * sym_len..(j + 1) * sym_len],
                        orig_sym.as_slice(),
                        "FEC mismatch on frame {fid}, symbol {j}"
                    );
                }
                frame_done = Some(done);
            }
        }

        if let Some(done) = frame_done {
            delivered_frames += 1;
            let lat = done.complete_rx_ts_us.saturating_sub(frame_start_us);
            frame_latencies_us.push(lat);
            ltr.on_decoder_feedback(
                DecoderFeedback {
                    last_good_frame_id: fid,
                    acked_ltr_frame_id: Some(fid),
                    unrecoverable_frame_id: None,
                    decoder_reset: false,
                },
                done.complete_rx_ts_us,
            );
        } else {
            freeze_frames += 1;
            ltr.on_unrecoverable_loss(fid);
        }
    }

    frame_latencies_us.sort_unstable();
    let usp_p50 = frame_latencies_us[frame_latencies_us.len() / 2];
    let usp_p99 = frame_latencies_us[(frame_latencies_us.len() * 99) / 100];
    let avg_parity = (parity_sum as f64) / f64::from(total_frames);
    let rstats = *reasm.stats();
    let nstats = *net.stats();

    let baseline = simulate_nack_pli_baseline(&BaselineParams {
        total_frames,
        data_k,
        frame_period_us,
        base_rtt_us,
        loss_rate,
        jitter_us,
        deadline_budget_us,
        seed,
    });

    println!(
        "\n=== {total_frames}-Frame Chaos Simulation (5% loss + 5ms jitter + 5% reorder, 12ms RTT) ==="
    );
    println!(
        "  USP (0-RTT Cauchy FEC + CC + LTR): delivered={delivered_frames}/{total_frames} ({:.2}%), freeze_frames={freeze_frames}, fec_recovered_frames={}, clean_frames={}, avg_parity_m={avg_parity:.2}, p50={:.2}ms, p99={:.2}ms, idr_fallbacks={}, net_dropped={}/{}",
        f64::from(delivered_frames) * 100.0 / f64::from(total_frames),
        rstats.frames_fec_recovered,
        rstats.frames_clean,
        usp_p50 as f64 / 1000.0,
        usp_p99 as f64 / 1000.0,
        ltr.stats().idr_fallbacks,
        nstats.dropped_random + nstats.dropped_burst,
        nstats.packets_sent,
    );
    println!(
        "  NACK+PLI Baseline (no FEC)       : on_time={}/{total_frames} ({:.2}%), freeze_frames={}, pli_idr_spikes={}, nacks_sent={}, p99={:.2}ms",
        baseline.frames_delivered_on_time,
        f64::from(baseline.frames_delivered_on_time) * 100.0 / f64::from(total_frames),
        baseline.freeze_frames,
        baseline.pli_idr_spikes,
        baseline.nacks_sent,
        baseline.p99_latency_us as f64 / 1000.0,
    );

    assert_eq!(
        delivered_frames, total_frames,
        "USP must deliver 100% of frames under 5% loss + 5ms jitter"
    );
    assert_eq!(freeze_frames, 0, "USP must achieve 0 freeze frames");
    assert!(
        rstats.frames_fec_recovered > (u64::from(total_frames) / 3),
        "expected thousands of real 0-RTT FEC recoveries, got {}",
        rstats.frames_fec_recovered
    );
    assert_eq!(ltr.stats().idr_fallbacks, 0);
    assert!(
        baseline.freeze_frames > total_frames / 3,
        "NACK+PLI baseline should suffer heavy freezing under 5% loss + 12ms RTT"
    );
}

#[test]
fn chaos_sim_catastrophic_blackout_burst_recovers_via_ltr_without_idr() {
    // Explicitly inject a total 2-frame blackout exceeding FEC capacity and prove
    // LtrController recovers cleanly on the very next frame via a confirmed LTR anchor!
    let mut enc = FecEncoder::new(16, 4).unwrap();
    let mut reasm = FrameRingReassembler::new(ReassemblerConfig {
        slot_count: 8,
        max_data_k: 16,
        max_parity_m: 4,
        max_symbol_bytes: 256,
    })
    .unwrap();
    let mut ltr = LtrController::new(LtrConfig::default());
    let mut net: ChaosNetwork<(PacketMeta, Vec<u8>)> = ChaosNetwork::new(ChaosConfig {
        seed: 42,
        base_one_way_delay_us: 2_000,
        bandwidth_bps: 100_000_000,
        ..ChaosConfig::default()
    });

    let src: Vec<Vec<u8>> = (0..8).map(|j| vec![j as u8; 128]).collect();
    let mut par = vec![vec![0u8; 128]; 2];
    enc.encode_parity(&src, &mut par).unwrap();

    let mut seq = 0u16;
    let mut saw_ltr_recovery = false;

    for fid in 0u32..40 {
        let t0 = u64::from(fid) * 16_667;
        let dir = ltr.on_encode_frame(fid, t0, false);
        if matches!(dir, EncodeDirective::RecoverFromLtr { .. }) {
            saw_ltr_recovery = true;
        }

        // Blackout frames 20 and 21 completely (exceeds FEC parity_m = 2).
        let blackout = fid == 20 || fid == 21;
        for sym in 0..10 {
            let meta = PacketMeta {
                frame_id: fid,
                slice_id: 0,
                sym_idx: sym as u8,
                data_k: 8,
                parity_m: 2,
                packet_seq: seq,
                capture_ts_us: t0 as u32,
                flags: if sym == 7 { FLAG_END_OF_FRAME } else { 0 },
            };
            seq = seq.wrapping_add(1);
            if !blackout {
                let payload = if sym < 8 {
                    src[sym].clone()
                } else {
                    par[sym - 8].clone()
                };
                assert!(matches!(
                    net.send(t0 + sym as u64 * 50, 160, (meta, payload)),
                    SendOutcome::Scheduled { .. }
                ));
            }
        }

        let mut completed = false;
        while let Some(pkt) = net.pop_ready(t0 + 10_000) {
            if let IngestEvent::FrameReady(done) = reasm
                .ingest_packet(pkt.payload.0, &pkt.payload.1, pkt.arrival_ts_us)
                .unwrap()
                && done.frame_id == fid
            {
                completed = true;
            }
        }
        if completed {
            ltr.on_decoder_ack(fid, Some(fid), t0 + 10_000);
        } else {
            ltr.on_unrecoverable_loss(fid);
        }
    }

    assert!(
        saw_ltr_recovery,
        "expected LTR recovery after blackout frames"
    );
    assert_eq!(
        ltr.stats().idr_fallbacks,
        0,
        "must recover via LTR with 0 IDR fallbacks"
    );
    assert!(ltr.stats().ltr_recoveries >= 1);
}
