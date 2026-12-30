//! Functional tests for `FrameRingReassembler`, `UspCc`, `GilbertElliottTracker`,
//! `SlicePacer`, `LtrController`, `VsyncPll`, and `ChaosNetwork`.

use unbezel_stream_core::{
    BandwidthState, BandwidthStep, ChaosConfig, ChaosNetwork, DecoderFeedback, EncodeDirective,
    FLAG_END_OF_FRAME, FLAG_END_OF_SLICE, FLAG_KEYFRAME, FRAME_ID_MASK, FecEncoder,
    FrameRingReassembler, GilbertElliottConfig, GilbertElliottTracker, IngestEvent, LinkProfile,
    LtrConfig, LtrController, LtrSlotState, PacketMeta, ReassemblerConfig, SendOutcome,
    SendTimestampTracker, SlicePacer, UspCc, UspCcConfig, VsyncPll, VsyncPllConfig,
    VsyncPllSample, frame_id_wrapping_add,
};

#[test]
#[allow(clippy::too_many_lines)]
fn reassembler_incremental_slice_emission_and_fec_recovery() {
    let mut enc = FecEncoder::new(16, 4).unwrap();
    let mut reasm = FrameRingReassembler::new(ReassemblerConfig {
        slot_count: 8,
        max_data_k: 16,
        max_parity_m: 4,
        max_symbol_bytes: 512,
    })
    .unwrap();

    // 12 data symbols across 3 slices of 4 symbols each: [0..=3], [4..=7], [8..=11].
    let k = 12usize;
    let m = 3usize;
    let sym_len = 200usize;
    let data: Vec<Vec<u8>> = (0..k)
        .map(|j| vec![(j as u8).wrapping_mul(19).wrapping_add(5); sym_len])
        .collect();
    let mut parity = vec![vec![0u8; sym_len]; m];
    enc.encode_parity(&data, &mut parity).unwrap();

    let mk_meta = |sym_idx: usize| -> PacketMeta {
        let slice_id = if sym_idx < k { (sym_idx / 4) as u8 } else { 0 };
        let mut flags = 0;
        if sym_idx == 3 || sym_idx == 7 || sym_idx == 11 {
            flags |= FLAG_END_OF_SLICE;
        }
        if sym_idx == 11 {
            flags |= FLAG_END_OF_FRAME;
        }
        PacketMeta {
            frame_id: 42,
            slice_id,
            sym_idx: sym_idx as u8,
            data_k: k as u8,
            parity_m: m as u8,
            packet_seq: sym_idx as u16,
            capture_ts_us: 10_000,
            flags,
        }
    };

    // Deliver slice 0 out of order: 0, 2, 3, then 1 -> must emit SliceReady(0) immediately on sym 1!
    assert!(matches!(
        reasm.ingest_packet(mk_meta(0), &data[0], 11_000).unwrap(),
        IngestEvent::Buffered { .. }
    ));
    assert!(matches!(
        reasm.ingest_packet(mk_meta(2), &data[2], 11_010).unwrap(),
        IngestEvent::Buffered { .. }
    ));
    assert!(matches!(
        reasm.ingest_packet(mk_meta(3), &data[3], 11_020).unwrap(),
        IngestEvent::Buffered { .. }
    ));
    let ev_s0 = reasm.ingest_packet(mk_meta(1), &data[1], 11_030).unwrap();
    let IngestEvent::SliceReady(span0) = ev_s0 else {
        panic!("expected SliceReady(0), got {ev_s0:?}");
    };
    assert_eq!(span0.slice_id, 0);
    assert_eq!(span0.sym_start, 0);
    assert_eq!(span0.sym_end, 3);
    assert_eq!(span0.byte_len, 4 * sym_len);
    let mut slice_buf = vec![0u8; 4 * sym_len];
    assert_eq!(
        reasm.copy_slice_into(span0, &mut slice_buf),
        Some(4 * sym_len)
    );
    assert_eq!(&slice_buf[0..sym_len], data[0].as_slice());
    assert_eq!(&slice_buf[3 * sym_len..4 * sym_len], data[3].as_slice());

    // Drop sym 5 from slice 1; deliver 4, 6, 7 -> slice 1 stays buffered, but boundary 7 is recorded.
    for sym in [4, 6, 7] {
        assert!(matches!(
            reasm
                .ingest_packet(mk_meta(sym), &data[sym], 11_100 + sym as u64)
                .unwrap(),
            IngestEvent::Buffered { .. }
        ));
    }

    // Deliver all of slice 2 (8, 9, 10, 11) -> slice 2 emits SliceReady(2) even while slice 1 is missing sym 5!
    for sym in [8, 9, 10] {
        assert!(matches!(
            reasm
                .ingest_packet(mk_meta(sym), &data[sym], 11_200 + sym as u64)
                .unwrap(),
            IngestEvent::Buffered { .. }
        ));
    }
    let ev_s2 = reasm.ingest_packet(mk_meta(11), &data[11], 11_250).unwrap();
    let IngestEvent::SliceReady(span2) = ev_s2 else {
        panic!("expected SliceReady(2), got {ev_s2:?}");
    };
    assert_eq!(span2.slice_id, 2);
    assert_eq!(span2.sym_start, 8);
    assert_eq!(span2.sym_end, 11);

    // Now deliver a single parity packet (sym 12) -> 0-RTT FEC recovers missing sym 5 and emits FrameReady!
    let ev_frame = reasm
        .ingest_packet(mk_meta(12), &parity[0], 11_300)
        .unwrap();
    let IngestEvent::FrameReady(done) = ev_frame else {
        panic!("expected FrameReady via FEC, got {ev_frame:?}");
    };
    assert_eq!(done.recovered_symbols, 1);
    assert_eq!(done.frame_id, 42);
    assert_eq!(
        reasm.symbol_slice(done.slot_idx, 5),
        Some(data[5].as_slice())
    );

    // Trailing parity packet for already-completed frame is suppressed as Duplicate.
    assert_eq!(
        reasm
            .ingest_packet(mk_meta(13), &parity[1], 11_310)
            .unwrap(),
        IngestEvent::Duplicate
    );
}

#[test]
fn reassembler_handles_24bit_wrap_stale_and_out_of_order_short_tail() {
    let mut enc = FecEncoder::new(8, 2).unwrap();
    let mut reasm = FrameRingReassembler::new(ReassemblerConfig {
        slot_count: 8,
        max_data_k: 8,
        max_parity_m: 2,
        max_symbol_bytes: 256,
    })
    .unwrap();

    // Frame at 0x00FF_FFFF with short final symbol (50 bytes vs 128 bytes), sent tail-first!
    let mut padded_data = vec![vec![0u8; 128]; 4];
    padded_data[0].fill(0x11);
    padded_data[1].fill(0x22);
    padded_data[2].fill(0x33);
    padded_data[3][..50].fill(0x44);
    let mut parity = vec![vec![0u8; 128]; 2];
    enc.encode_parity(&padded_data, &mut parity).unwrap();

    let fid_wrap = FRAME_ID_MASK;
    let meta = |sym_idx: u8| PacketMeta {
        frame_id: fid_wrap,
        slice_id: 0,
        sym_idx,
        data_k: 4,
        parity_m: 2,
        packet_seq: u16::from(sym_idx),
        capture_ts_us: 1_000,
        flags: 0,
    };

    // Short tail symbol 3 arrives FIRST (only 50 bytes), drop sym 1, arrive 0, 2, parity 0.
    reasm
        .ingest_packet(meta(3), &padded_data[3][..50], 2_000)
        .unwrap();
    reasm
        .ingest_packet(meta(0), &padded_data[0], 2_010)
        .unwrap();
    reasm
        .ingest_packet(meta(2), &padded_data[2], 2_020)
        .unwrap();
    let ev = reasm.ingest_packet(meta(4), &parity[0], 2_030).unwrap();
    let IngestEvent::FrameReady(done) = ev else {
        panic!("expected FrameReady, got {ev:?}");
    };
    assert_eq!(done.recovered_symbols, 1);
    assert_eq!(
        reasm.symbol_slice(done.slot_idx, 1),
        Some(padded_data[1].as_slice())
    );
    assert_eq!(
        reasm.symbol_slice(done.slot_idx, 3),
        Some(&padded_data[3][..50])
    );

    // Advance 10 frames past wrap-around into 0..10.
    for step in 1u32..=10 {
        let fid = frame_id_wrapping_add(fid_wrap, step);
        let m = PacketMeta {
            frame_id: fid,
            slice_id: 0,
            sym_idx: 0,
            data_k: 1,
            parity_m: 0,
            packet_seq: 100 + step as u16,
            capture_ts_us: 3_000 + step * 16_000,
            flags: FLAG_END_OF_FRAME,
        };
        let ev = reasm
            .ingest_packet(m, &[step as u8; 32], 4_000 + u64::from(step) * 16_000)
            .unwrap();
        assert!(matches!(ev, IngestEvent::FrameReady(_)));
    }

    // Now a late packet for `fid_wrap` (10 frames behind slot_count=8) is ignored as stale.
    let stale_ev = reasm.ingest_packet(meta(5), &parity[1], 200_000).unwrap();
    assert_eq!(stale_ev, IngestEvent::IgnoredStale);
}

#[test]
fn gilbert_elliott_adaptive_fec_clean_zero_and_instant_burst_ramp() {
    let mut tracker = GilbertElliottTracker::new(GilbertElliottConfig::default());

    // 1. Clean link -> 0 parity!
    for seq in 0u16..300 {
        tracker.on_packet_seq(seq);
    }
    let clean_rec = tracker.recommend_fec(16);
    assert_eq!(clean_rec.parity_m, 0, "clean link must emit 0 parity");

    // 2. Mild packet reordering within reorder_window (8) must NOT trigger false loss!
    let reordered = [300u16, 302, 301, 305, 303, 304, 306, 307, 308, 309, 310];
    for seq in reordered {
        tracker.on_packet_seq(seq);
    }
    assert_eq!(tracker.total_lost(), 0);
    assert_eq!(tracker.recommend_fec(16).parity_m, 0);

    // 3. Inject a 4-packet consecutive burst loss (drop seq 311, 312, 313, 314).
    for seq in 315u16..360 {
        tracker.on_packet_seq(seq);
    }
    let burst_rec = tracker.recommend_fec(16);
    assert!(
        burst_rec.parity_m >= 5,
        "must immediately ramp parity >= 5 after 4-pkt burst, got {}",
        burst_rec.parity_m
    );
    assert!(tracker.recent_max_burst() >= 4);

    // 4. After sustained clean delivery (> clean_hold_packets), parity decays back to 0!
    for seq in 360u16..1_500 {
        tracker.on_packet_seq(seq);
    }
    let recovered_clean = tracker.recommend_fec(16);
    assert_eq!(
        recovered_clean.parity_m, 0,
        "parity must return to 0 after link stays clean, got {recovered_clean:?}"
    );
}

#[test]
fn usp_cc_handles_1gbps_to_20mbps_step_down_without_bufferbloat() {
    let mut cc = UspCc::new(UspCcConfig {
        profile: LinkProfile::Lan,
        initial_bitrate_bps: 80_000_000,
        min_bitrate_bps: 2_000_000,
        max_bitrate_bps: 200_000_000,
        control_interval_us: 8_000,
        ..UspCcConfig::default()
    });
    let mut pacer = SlicePacer::new(80_000_000, 4_000, 1500);

    let mut net: ChaosNetwork<PacketMeta> = ChaosNetwork::new(ChaosConfig {
        seed: 777,
        base_one_way_delay_us: 500,
        bandwidth_bps: 1_000_000_000, // 1 Gbps initially
        bandwidth_steps: vec![BandwidthStep {
            at_ts_us: 1_000_000, // At t = 1.0s, drop 1 Gbps -> 20 Mbps!
            bandwidth_bps: 20_000_000,
        }],
        ..ChaosConfig::default()
    });

    let mut seq = 0u16;
    let mut queue_after_settle_samples = Vec::new();
    let frame_period_us = 16_667u64;

    // Simulate 180 frames (3.0 seconds at 60 fps).
    for frame_id in 0u32..180 {
        let frame_ts = u64::from(frame_id) * frame_period_us;
        let target_bps = cc.target_bitrate_bps();
        pacer.set_pacing_rate_bps(target_bps);

        // Compute frame size matching controller's current target bitrate.
        let frame_bytes = ((target_bps as u128 * u128::from(frame_period_us)) / 8_000_000) as usize;
        let pkt_bytes = 1_200usize;
        let pkts = (frame_bytes / pkt_bytes).clamp(2, 128);

        for sym in 0..pkts {
            let dec = pacer.schedule_packet(frame_ts, pkt_bytes);
            let meta = PacketMeta {
                frame_id,
                slice_id: 0,
                sym_idx: sym as u8,
                data_k: pkts as u8,
                parity_m: 0,
                packet_seq: seq,
                capture_ts_us: dec.send_at_us as u32,
                flags: if sym + 1 == pkts {
                    FLAG_END_OF_FRAME
                } else {
                    0
                },
            };
            seq = seq.wrapping_add(1);
            let _ = net.send(dec.send_at_us, pkt_bytes, meta);
        }

        // Drain arrived packets up to next frame start.
        while let Some(pkt) = net.pop_ready(frame_ts + frame_period_us) {
            cc.on_packet_received(pkt.payload, pkt.arrival_ts_us, pkt.size_bytes);
            if pkt.arrival_ts_us >= 1_800_000 {
                queue_after_settle_samples.push(pkt.queue_delay_us);
            }
        }
    }

    let snap = cc.snapshot();
    assert_eq!(net.current_bandwidth_bps(), 20_000_000);
    assert!(
        snap.target_bitrate_bps <= 22_000_000,
        "CC must adapt down to ~20 Mbps after 1Gbps->20Mbps step-down, got {} bps",
        snap.target_bitrate_bps
    );
    assert!(
        snap.target_bitrate_bps >= 8_000_000,
        "CC must not collapse bitrate excessively, got {} bps",
        snap.target_bitrate_bps
    );

    // After settling (t >= 1.8s), median queueing delay must stay tiny (< 0.5 ms on LAN — zero Bufferbloat!).
    queue_after_settle_samples.sort_unstable();
    let p50_q = queue_after_settle_samples[queue_after_settle_samples.len() / 2];
    let p95_q = queue_after_settle_samples[(queue_after_settle_samples.len() * 95) / 100];
    assert!(
        p50_q < 500,
        "settled LAN median queue must stay < 0.5 ms (500 us), got p50={p50_q} us, p95={p95_q} us, bps={}",
        snap.target_bitrate_bps
    );
    assert!(
        p95_q < 2_000,
        "settled LAN p95 queue must avoid Bufferbloat (< 2 ms), got {p95_q} us"
    );
}

#[test]
fn usp_cc_wifi_profile_keeps_queueing_under_3ms() {
    let mut cc = UspCc::new(UspCcConfig {
        profile: LinkProfile::Wifi,
        initial_bitrate_bps: 40_000_000,
        min_bitrate_bps: 2_000_000,
        max_bitrate_bps: 100_000_000,
        control_interval_us: 8_000,
        ..UspCcConfig::default()
    });
    let mut pacer = SlicePacer::new(40_000_000, 4_000, 1200);
    let mut net: ChaosNetwork<PacketMeta> = ChaosNetwork::new(ChaosConfig {
        seed: 909,
        base_one_way_delay_us: 4_000,
        bandwidth_bps: 25_000_000,
        jitter_us: 1_500,
        ..ChaosConfig::default()
    });

    let mut seq = 0u16;
    let frame_period_us = 16_667u64;
    let mut settled_queues = Vec::new();

    for frame_id in 0u32..180 {
        let frame_ts = u64::from(frame_id) * frame_period_us;
        let target_bps = cc.target_bitrate_bps();
        pacer.set_pacing_rate_bps(target_bps);
        let frame_bytes = ((target_bps as u128 * u128::from(frame_period_us)) / 8_000_000) as usize;
        let pkt_bytes = 1_200usize;
        let pkts = (frame_bytes / pkt_bytes).clamp(2, 64);

        for sym in 0..pkts {
            let dec = pacer.schedule_packet(frame_ts, pkt_bytes);
            let meta = PacketMeta {
                frame_id,
                slice_id: 0,
                sym_idx: sym as u8,
                data_k: pkts as u8,
                parity_m: 0,
                packet_seq: seq,
                capture_ts_us: dec.send_at_us as u32,
                flags: if sym + 1 == pkts {
                    FLAG_END_OF_FRAME
                } else {
                    0
                },
            };
            seq = seq.wrapping_add(1);
            let _ = net.send(dec.send_at_us, pkt_bytes, meta);
        }

        while let Some(pkt) = net.pop_ready(frame_ts + frame_period_us) {
            cc.on_packet_received(pkt.payload, pkt.arrival_ts_us, pkt.size_bytes);
            if pkt.arrival_ts_us >= 1_500_000 {
                settled_queues.push(pkt.queue_delay_us);
            }
        }
    }

    settled_queues.sort_unstable();
    let p50_q = settled_queues[settled_queues.len() / 2];
    let p95_q = settled_queues[(settled_queues.len() * 95) / 100];
    assert!(
        p50_q < 3_000 && p95_q < 3_000,
        "Wi-Fi settled queueing must stay < 3 ms (3000 us), got p50={p50_q} us, p95={p95_q} us, bps={}",
        cc.target_bitrate_bps()
    );
}

#[test]
fn slice_pacer_accuracy_and_burst_smoothing() {
    let mut pacer = SlicePacer::new(100_000_000, 4_000, 1200);
    let mut times = [0u64; 10];
    let n = pacer.schedule_slice_burst(10_000, 10, 1200, &mut times);
    assert_eq!(n, 10);
    assert_eq!(times[0], 10_000);
    // Spread across ~85% of 4000 us slice interval -> ~340 us spacing per packet!
    for w in times.windows(2) {
        let gap = w[1] - w[0];
        assert!((330..=350).contains(&gap), "unexpected pacing gap {gap} us");
    }

    // High-bitrate fractional nanosecond precision test at 1 Gbps (1200B = 9.6 us exact) with strict pacing.
    let mut fast_pacer = SlicePacer::new(1_000_000_000, 1_000, 0);
    let mut last_ts = 0;
    for _ in 0..1_000 {
        last_ts = fast_pacer.schedule_packet(0, 1200).send_at_us;
    }
    // 999 * 9.6 us = 9590.4 us -> must be within 2 us of exact analytical time!
    assert!(
        (9_588..=9_592).contains(&last_ts),
        "1Gbps pacing drifted: expected ~9590 us, got {last_ts} us"
    );

    // Verify `max_burst_bytes` is actively honored via GCRA earliest-departure-time pacing.
    let mut burst_pacer = SlicePacer::new(100_000_000, 1_000, 2_400);
    let d0 = burst_pacer.schedule_packet(1_000, 1_200);
    let d1 = burst_pacer.schedule_packet(1_000, 1_200);
    let d2 = burst_pacer.schedule_packet(1_000, 1_200);
    let d3 = burst_pacer.schedule_packet(1_000, 1_200);
    // 2400 B burst allowance at 100 Mbps = 192 us -> first 3 packets (tat = 0, 96, 192 us) depart immediately!
    assert_eq!(d0.delay_us, 0);
    assert_eq!(d1.delay_us, 0);
    assert_eq!(d2.delay_us, 0);
    // 4th packet exceeds burst budget and is paced by 96 us (1200B @ 100 Mbps).
    assert_eq!(d3.delay_us, 96);
}

#[test]
fn gilbert_elliott_early_large_seq_jump_finalizes_all_missing_slots() {
    let mut tracker = GilbertElliottTracker::new(GilbertElliottConfig {
        reorder_window: 8,
        ..GilbertElliottConfig::default()
    });

    // Packet 0 arrives while `seq_advance_count == 1 <= reorder_window (8)`.
    tracker.on_packet_seq(0);
    assert_eq!(tracker.total_delivered(), 0);
    assert_eq!(tracker.total_lost(), 0);

    // Jump directly to seq 200 (step = 200 >= 128):
    // - slot 0 (1 packet) is finalized as delivered,
    // - slots 1..=191 (191 packets) fell past reorder_window=8 and finalize immediately as lost,
    // - slots 192..=199 (8 packets) sit unfinalized in rx_bitmap[1..=8].
    tracker.on_packet_seq(200);
    assert_eq!(tracker.total_delivered(), 1);
    assert_eq!(tracker.total_lost(), 191);

    // Advancing 8 more packets (201..=208) MUST finalize slots 192..=199 as lost (total 199 lost)!
    for seq in 201u16..=208 {
        tracker.on_packet_seq(seq);
    }
    assert_eq!(tracker.total_delivered(), 1);
    assert_eq!(
        tracker.total_lost(),
        199,
        "all 8 post-jump slots in reorder_window must finalize as lost"
    );

    // Packet 209 finalizes packet 200 as delivered.
    tracker.on_packet_seq(209);
    assert_eq!(tracker.total_delivered(), 2);
    assert_eq!(tracker.total_lost(), 199);
}

#[test]
fn usp_cc_split_rx_to_tx_feedback_propagates_loss_burst_and_clean_recovery() {
    let mut rx_cc = UspCc::new(UspCcConfig::default());
    let mut tx_cc = UspCc::new(UspCcConfig::default());

    let mk_meta = |seq: u16, ts: u64| PacketMeta {
        frame_id: u32::from(seq / 16),
        slice_id: 0,
        sym_idx: (seq % 16) as u8,
        data_k: 16,
        parity_m: 0,
        packet_seq: seq,
        capture_ts_us: ts as u32,
        flags: if seq % 16 == 15 { FLAG_END_OF_FRAME } else { 0 },
    };

    // 1. Clean phase on receiver -> FeedbackAck -> sender recommends 0 parity.
    for seq in 0u16..200 {
        let ts = u64::from(seq) * 500;
        rx_cc.on_packet_received(mk_meta(seq, ts), ts + 1_000, 1200);
    }
    let fb_clean = rx_cc.build_feedback(101_000);
    tx_cc.on_feedback(fb_clean);
    assert_eq!(tx_cc.recommend_fec(16).parity_m, 0);
    assert_eq!(tx_cc.snapshot().loss_rate, 0.0);

    // 2. Burst loss on receiver (drop seq 200..=204, deliver 205..280) -> sender ramps parity!
    for seq in 205u16..280 {
        let ts = u64::from(seq) * 500;
        rx_cc.on_packet_received(mk_meta(seq, ts), ts + 1_000, 1200);
    }
    let fb_loss = rx_cc.build_feedback(141_000);
    assert!(fb_loss.loss_rate > 0.0 && fb_loss.recent_max_burst >= 5);
    tx_cc.on_feedback(fb_loss);
    let tx_rec = tx_cc.recommend_fec(16);
    assert!(
        tx_rec.parity_m >= 6,
        "sender must ramp FEC parity >= 6 after FeedbackAck burst report, got {tx_rec:?}"
    );
    assert!(tx_cc.snapshot().loss_rate >= fb_loss.loss_rate * 0.95);

    // 3. Sustained clean delivery on receiver -> FeedbackAck -> sender decays back to 0 parity!
    for seq in 280u16..1_500 {
        let ts = u64::from(seq) * 500;
        rx_cc.on_packet_received(mk_meta(seq, ts), ts + 1_000, 1200);
    }
    let fb_recovered = rx_cc.build_feedback(751_000);
    assert_eq!(fb_recovered.recent_max_burst, 0);
    assert!(fb_recovered.loss_rate < 0.0005);
    tx_cc.on_feedback(fb_recovered);
    assert_eq!(tx_cc.recommend_fec(16).parity_m, 0);
    assert_eq!(tx_cc.snapshot().loss_rate, 0.0);
}

#[test]
fn ltr_controller_recovers_from_confirmed_anchor_and_preserves_invariant() {
    let mut ltr = LtrController::new(LtrConfig {
        slot_count: 4,
        refresh_interval_frames: 15,
        pending_timeout_us: 100_000,
        max_reference_age_frames: 0,
    });

    // Frame 0: initial IDR marked into slot 0.
    let d0 = ltr.on_encode_frame(0, 0, false);
    assert_eq!(
        d0,
        EncodeDirective::ForceIdr {
            mark_as_ltr_slot: Some(0)
        }
    );
    assert_eq!(ltr.slots()[0].state, LtrSlotState::PendingAck);

    // Decoder confirms frame 0!
    ltr.on_decoder_ack(0, Some(0), 10_000);
    assert_eq!(ltr.confirmed_count(), 1);
    assert_eq!(ltr.last_good_frame_id(), Some(0));

    // Advance 60 frames with ACKs; verify safety invariant on every frame.
    let mut last_confirmed_ltr = 0u32;
    for fid in 1u32..=60 {
        let ts = u64::from(fid) * 16_667;
        let dir = ltr.on_encode_frame(fid, ts, false);
        assert!(
            ltr.confirmed_count() >= 1,
            "safety invariant violated at frame {fid}: sole confirmed LTR evicted!"
        );
        if let EncodeDirective::NormalPFrame {
            mark_as_ltr_slot: Some(_),
        } = dir
        {
            // Simulate ACK arriving for most LTR candidates, dropping one candidate.
            if fid != 30 {
                ltr.on_decoder_ack(fid, Some(fid), ts + 5_000);
                last_confirmed_ltr = fid;
            }
        } else {
            ltr.on_decoder_ack(fid, None, ts + 5_000);
        }
    }

    // Severe burst wipes out frames 61, 62 beyond FEC -> decoder reports unrecoverable loss on 61!
    let _ = ltr.on_encode_frame(61, 61 * 16_667, false);
    let _ = ltr.on_encode_frame(62, 62 * 16_667, false);
    ltr.on_decoder_feedback(
        DecoderFeedback {
            last_good_frame_id: 60,
            acked_ltr_frame_id: Some(last_confirmed_ltr),
            unrecoverable_frame_id: Some(61),
            decoder_reset: false,
        },
        62 * 16_667 + 4_000,
    );

    // Frame 63 MUST emit RecoverFromLtr referencing the newest confirmed LTR (NO IDR spike!).
    let d63 = ltr.on_encode_frame(63, 63 * 16_667, false);
    match d63 {
        EncodeDirective::RecoverFromLtr {
            reference_frame_id, ..
        } => {
            assert_eq!(reference_frame_id, last_confirmed_ltr);
        }
        other => panic!("expected RecoverFromLtr, got {other:?}"),
    }
    assert_eq!(ltr.stats().ltr_recoveries, 1);
    assert_eq!(ltr.stats().idr_fallbacks, 0);

    // Decoder reset invalidates DPB -> next frame emits ForceIdr cleanly.
    ltr.on_decoder_feedback(
        DecoderFeedback {
            last_good_frame_id: 60,
            acked_ltr_frame_id: None,
            unrecoverable_frame_id: None,
            decoder_reset: true,
        },
        64 * 16_667,
    );
    let d64 = ltr.on_encode_frame(64, 64 * 16_667, false);
    assert!(matches!(d64, EncodeDirective::ForceIdr { .. }));
}

#[test]
fn vsync_pll_locks_under_0_8ms_and_tracks_crystal_drift() {
    for refresh_hz in [60.0, 120.0] {
        let cfg = VsyncPllConfig::for_refresh_hz(refresh_hz);
        let period = cfg.nominal_period_us;
        let mut pll = VsyncPll::new(cfg);

        // Simulate receiver display clock running +50 ppm slower than nominal AND
        // starting with a huge +3,500 us phase offset (way too early before VBlank).
        let rx_drift_ppm = 50.0;
        let rx_period = period * (1.0 + rx_drift_ppm * 1e-6);

        let mut tx_decode_done = 100_000.0;
        let mut rx_vblank = 103_500.0; // initial margin = +3,500 us
        let mut last_snap = pll.snapshot();

        for frame in 0..400 {
            // Inject an isolated +2,000 us jitter spike on frame 250 to verify spike rejection.
            let spike = if frame == 250 { 2_000.0 } else { 0.0 };
            let sample = VsyncPllSample {
                decode_done_ts_us: (tx_decode_done + spike) as u64,
                vblank_ts_us: rx_vblank as u64,
            };
            last_snap = pll.update(sample);
            assert!(
                last_snap.freq_offset_ppm.abs() <= cfg.max_ppm + 1e-9,
                "PLL exceeded ppm bound: {}",
                last_snap.freq_offset_ppm
            );
            tx_decode_done += last_snap.capture_interval_us;
            rx_vblank += rx_period;
        }

        assert!(
            last_snap.locked,
            "PLL failed to lock at {refresh_hz}Hz: {last_snap:?}"
        );
        assert!(
            last_snap.measured_margin_us > 200.0 && last_snap.measured_margin_us < 800.0,
            "PLL margin must settle strictly < 0.8ms around 500us at {refresh_hz}Hz, got {:.1} us",
            last_snap.measured_margin_us
        );
        assert!(
            (last_snap.clock_drift_ppm - rx_drift_ppm).abs() < 5.0,
            "PLL integrator must track +{rx_drift_ppm} ppm crystal drift, got {:.2} ppm",
            last_snap.clock_drift_ppm
        );
    }
}

#[test]
fn chaos_network_is_deterministic_and_models_all_impairments() {
    let cfg = ChaosConfig {
        seed: 0xDEAD_BEEF_1234_5678,
        base_one_way_delay_us: 3_000,
        bandwidth_bps: 100_000_000,
        max_queue_bytes: 0,
        random_loss_rate: 0.05,
        gilbert_p_good_to_bad: 0.02,
        gilbert_p_bad_to_good: 0.25,
        gilbert_bad_loss_rate: 0.90,
        jitter_us: 5_000,
        reorder_prob: 0.10,
        reorder_max_delay_us: 2_000,
        bandwidth_steps: vec![BandwidthStep {
            at_ts_us: 500_000,
            bandwidth_bps: 20_000_000,
        }],
    };

    let run = |c: ChaosConfig| {
        let mut net: ChaosNetwork<u32> = ChaosNetwork::new(c);
        let mut delivered = Vec::new();
        for i in 0u32..2_000 {
            let t = u64::from(i) * 500;
            let _ = net.send(t, 1200, i);
        }
        while let Some(p) = net.pop_next() {
            delivered.push((p.payload, p.arrival_ts_us));
        }
        (delivered, *net.stats())
    };

    let (d1, s1) = run(cfg.clone());
    let (d2, s2) = run(cfg);
    assert_eq!(
        d1, d2,
        "ChaosNetwork must be 100% deterministic for the same seed"
    );
    assert_eq!(s1, s2);
    assert!(s1.dropped_random > 50);
    assert!(s1.dropped_burst > 20);
    assert!(s1.packets_reordered > 100);
    assert_eq!(s1.current_bandwidth_bps, 20_000_000);
    assert_eq!(
        s1.packets_delivered + s1.dropped_random + s1.dropped_burst + s1.dropped_queue_overflow,
        s1.packets_sent
    );

    // Ensure keyframe flag constant is cleanly usable with PacketMeta.
    let meta = PacketMeta {
        flags: FLAG_KEYFRAME,
        ..PacketMeta::default()
    };
    assert!(meta.is_keyframe());
    let _ = SendOutcome::Scheduled {
        arrival_ts_us: 0,
        queue_delay_us: 0,
    };
    let _ = BandwidthState::Normal;
}

#[test]
fn usp_cc_wan_relay_profile_tolerates_wan_jitter_and_handles_real_congestion() {
    let mut cc = UspCc::new(UspCcConfig {
        profile: LinkProfile::WanRelay,
        initial_bitrate_bps: 6_000_000,
        min_bitrate_bps: 1_500_000,
        max_bitrate_bps: 16_000_000,
        control_interval_us: 250_000,
        overuse_beta: 0.88,
        probe_gain_per_sec: 0.25,
        ..UspCcConfig::default()
    });

    // Normal 12–24 ms WAN/proxy jitter must NOT trip Overusing or collapse bitrate.
    for step in 1u64..=20 {
        let now_us = step * 100_000;
        let jitter_us = if step % 2 == 0 { 22_000.0 } else { 12_000.0 };
        cc.on_rate_feedback(now_us, jitter_us, 0.0, 4_500_000);
    }
    let after_jitter = cc.snapshot();
    assert_ne!(
        after_jitter.state,
        BandwidthState::Overusing,
        "22 ms WAN jitter must stay inside 30 ms WanRelay budget"
    );
    assert!(
        after_jitter.target_bitrate_bps >= 5_500_000,
        "WAN jitter must not crush healthy bitrate, got {} bps",
        after_jitter.target_bitrate_bps
    );

    // Sparse desktop idle delivery rate (300 kbps) + moderate 45 ms spike must NOT anchor bitrate
    // straight down to 400 kbps; it should step down gently by overuse_beta with RTT cooldown.
    cc.on_rate_feedback(2_500_000, 45_000.0, 0.12, 300_000);
    cc.on_rate_feedback(2_550_000, 48_000.0, 0.12, 300_000);
    let after_spike = cc.snapshot();
    assert_eq!(after_spike.state, BandwidthState::Overusing);
    assert!(
        after_spike.target_bitrate_bps >= 4_500_000,
        "single RTT spike with sparse idle delivery rate must only step gently, got {} bps",
        after_spike.target_bitrate_bps
    );
    assert!(
        after_spike.suggested_qp_delta <= 6,
        "WanRelay QP delta must stay bounded <= 6 to prevent smeared text, got {}",
        after_spike.suggested_qp_delta
    );
}

#[test]
fn twcc_send_timestamp_tracker_removes_idr_encode_spike_from_owd() {
    let mut twcc = SendTimestampTracker::new();
    // Steady-state P-frames: 1.5 ms encode delay (capture -> tx).
    twcc.record_send(10, 100_000, 101_500);
    twcc.record_send(11, 116_000, 117_500);
    // Heavy IDR frame: 7.5 ms encode delay (6.0 ms spike above 1.5 ms baseline).
    twcc.record_send(12, 132_000, 139_500);

    // Receiver measured 6.2 ms raw OWD jump (6.0 ms encode spike + 0.2 ms real network queue).
    let cal = twcc.calibrate_feedback(12, 132_000, 6_200.0, 141_000);
    assert_eq!(cal.encode_jitter_us, 6_000);
    assert!((cal.calibrated_queue_delay_us - 200.0).abs() < 1.0);
    assert_eq!(cal.tx_rtt_us, Some(1_500));

    // Unmatched sequence/capture_ts passes raw OWD through unchanged.
    let miss = twcc.calibrate_feedback(99, 132_000, 4_000.0, 141_000);
    assert_eq!(miss.encode_jitter_us, 0);
    assert_eq!(miss.tx_rtt_us, None);
    assert!((miss.calibrated_queue_delay_us - 4_000.0).abs() < 1.0);
}

#[test]
fn usp_cc_decode_queue_depth_backpressure_throttles_and_recovers() {
    let mut cc = UspCc::new(UspCcConfig {
        profile: LinkProfile::Lan,
        initial_bitrate_bps: 20_000_000,
        min_bitrate_bps: 2_000_000,
        max_bitrate_bps: 100_000_000,
        ..UspCcConfig::default()
    });
    assert_eq!(cc.recommended_fps_divisor(), 1);
    assert!(!cc.decode_backpressure_active());

    // Sustained receiver decode backlog (depth = 4 for 3 ticks) ramps fps divisor -> 2.
    for _ in 0..3 {
        cc.on_decode_queue_depth(4);
    }
    assert_eq!(cc.recommended_fps_divisor(), 2);
    assert!(cc.decode_backpressure_active());

    // While decode backpressure is active, zero network queue must NOT probe bitrate upward.
    let bps_before = cc.target_bitrate_bps();
    cc.on_rate_feedback(500_000, 50.0, 0.0, 50_000_000);
    assert_eq!(cc.target_bitrate_bps(), bps_before);

    // Severe backlog (depth = 6) ramps higher.
    cc.on_decode_queue_depth(6);
    cc.on_decode_queue_depth(6);
    assert_eq!(cc.recommended_fps_divisor(), 3);

    // Clean decode queue (depth <= 1) smoothly steps back down to 1 with hysteresis.
    for _ in 0..16 {
        cc.on_decode_queue_depth(0);
    }
    assert_eq!(cc.recommended_fps_divisor(), 1);
    assert!(!cc.decode_backpressure_active());
}

#[test]
fn usp_cc_sparse_desktop_idle_does_not_collapse_bitrate_on_transient_burst() {
    let mut cc = UspCc::new(UspCcConfig {
        profile: LinkProfile::Lan,
        initial_bitrate_bps: 20_000_000,
        min_bitrate_bps: 2_000_000,
        max_bitrate_bps: 100_000_000,
        ..UspCcConfig::default()
    });

    // Establish 20 Mbps healthy baseline, then let the screen sit mostly idle (~500 kbps sparse
    // updates for 2 s), followed by a single transient 1.2 ms burst when a window starts scrolling.
    for step in 1u64..=10 {
        cc.on_rate_feedback(step * 50_000, 120.0, 0.0, 20_000_000);
    }
    for step in 11u64..=30 {
        cc.on_rate_feedback(step * 50_000, 150.0, 0.0, 500_000);
    }
    let before_burst = cc.target_bitrate_bps();
    cc.on_rate_feedback(1_600_000, 1_200.0, 0.0, 500_000);
    let after_burst = cc.snapshot();
    assert!(
        after_burst.target_bitrate_bps >= (before_burst * 70) / 100,
        "transient LAN burst after sparse desktop idle must not collapse bitrate to floor: before={before_burst} after={}",
        after_burst.target_bitrate_bps
    );
    assert!(
        after_burst.suggested_qp_delta <= 8,
        "LAN QP delta must stay bounded <= 8 to avoid abrupt blurriness, got {}",
        after_burst.suggested_qp_delta
    );

    // Also verify the 36 Mbps -> 4.1 Mbps sparse boundary (just above 2*min_bitrate_bps) and
    // WAN single-spike protection when delivery_rate >= min_bitrate_bps.
    let mut cc_4k = UspCc::new(UspCcConfig {
        profile: LinkProfile::Lan,
        initial_bitrate_bps: 36_000_000,
        min_bitrate_bps: 2_000_000,
        max_bitrate_bps: 100_000_000,
        ..UspCcConfig::default()
    });
    cc_4k.on_rate_feedback(50_000, 120.0, 0.0, 4_100_000);
    cc_4k.on_rate_feedback(100_000, 1_200.0, 0.0, 4_100_000);
    assert!(
        cc_4k.target_bitrate_bps() >= 28_000_000,
        "single 1.2ms burst at 4.1 Mbps sparse delivery on 36 Mbps LAN must not anchor to 3.6 Mbps, got {}",
        cc_4k.target_bitrate_bps()
    );

    // Packet-driven sparse EWMA check: 10 idle 50ms windows with 2 tiny packets each must decay
    // gently rather than crashing delivery_rate_bps to ~300 kbps.
    let mut cc_pkt = UspCc::new(UspCcConfig {
        profile: LinkProfile::Lan,
        initial_bitrate_bps: 20_000_000,
        min_bitrate_bps: 2_000_000,
        max_bitrate_bps: 100_000_000,
        ..UspCcConfig::default()
    });
    for w in 0u64..10 {
        let base_ts = 100_000 + w * 60_000;
        for j in 0u16..2 {
            let meta = PacketMeta {
                packet_seq: (w as u16) * 2 + j,
                frame_id: w as u32,
                capture_ts_us: (base_ts + u64::from(j) * 1_000) as u32,
                flags: if j == 1 { FLAG_END_OF_FRAME } else { 0 },
                ..PacketMeta::default()
            };
            cc_pkt.on_packet_received(meta, base_ts + u64::from(j) * 1_000 + 200, 1_000);
        }
    }
    assert!(
        cc_pkt.snapshot().delivery_rate_bps >= 10_000_000,
        "packet-driven sparse desktop windows must decay delivery_rate_bps gently, got {}",
        cc_pkt.snapshot().delivery_rate_bps
    );

    // WAN Relay single deep spike with delivery_rate >= min_bitrate_bps must require streak >= 2
    // before anchoring aggressively down to delivery_rate * 0.88.
    let mut cc_wan = UspCc::new(UspCcConfig {
        profile: LinkProfile::WanRelay,
        initial_bitrate_bps: 12_000_000,
        min_bitrate_bps: 1_500_000,
        max_bitrate_bps: 24_000_000,
        control_interval_us: 250_000,
        overuse_beta: 0.88,
        probe_gain_per_sec: 0.35,
        ..UspCcConfig::default()
    });
    cc_wan.on_rate_feedback(500_000, 80_000.0, 0.12, 2_000_000);
    // Rapid 5 ms duplicate ACKs within the same WAN control window must NOT advance overuse_streak
    // to >= 2 or trigger aggressive anchoring.
    for dup in 1u64..=10 {
        cc_wan.on_rate_feedback(500_000 + dup * 5_000, 80_000.0, 0.12, 2_000_000);
    }
    assert!(
        cc_wan.target_bitrate_bps() >= 9_000_000,
        "single WAN spike + rapid duplicate ACKs must not collapse to 1.76 Mbps, got {}",
        cc_wan.target_bitrate_bps()
    );

    // Frequent 5 ms clean WAN ACKs must integrate real elapsed time (5 ms), NOT 250 ms per ACK.
    let before_probe = cc_wan.target_bitrate_bps();
    for step in 1u64..=20 {
        cc_wan.on_rate_feedback(1_000_000 + step * 5_000, 1_000.0, 0.0, 20_000_000);
    }
    let after_100ms_probe = cc_wan.target_bitrate_bps();
    assert!(
        after_100ms_probe > before_probe && after_100ms_probe <= before_probe + 2_500_000,
        "100ms of 5ms WAN ACKs must not amplify recovery gain by control_interval_us: before={before_probe} after={after_100ms_probe}"
    );
}
