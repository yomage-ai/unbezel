//! Executable witnesses from formal/usp/{Fec,Feedback,Ring}.tla.
use unbezel_stream::packetizer::{FramePacketizer, reconstruct_frame_payload};
use unbezel_stream_core::{
    FRAME_ID_MASK, FecDecoder, FecError, FrameRingReassembler, GilbertElliottConfig,
    GilbertElliottTracker, IngestEvent, PacketMeta, ReassemblerConfig,
};
use unbezel_stream_proto::{CodecMode, HEADER_LEN, PacketFlags, PacketType, decode_header};
use unbezel_stream_transport::{
    InMemoryQuicDatagramPair, QuicDatagramBackend, QuicDatagramConfig, QuicDatagramFallback,
};

fn slice_bytes(start: u8, len: usize) -> Vec<u8> {
    (0..len).map(|i| start.wrapping_add(i as u8)).collect()
}

fn packets(a: usize, b: usize, m: u8) -> Vec<Vec<u8>> {
    let (tx, rx) = InMemoryQuicDatagramPair::connected(16, 1500);
    let transport = QuicDatagramFallback::new(tx, QuicDatagramConfig::default(), None);
    let mut packetizer = FramePacketizer::new(4, 2, 64).unwrap();
    let mut seq = u16::MAX;
    packetizer
        .packetize_and_send(
            &transport,
            0,
            PacketType::VideoSlice,
            CodecMode::Hevc,
            PacketFlags::KEYFRAME | PacketFlags::END_OF_FRAME,
            0,
            123,
            &mut seq,
            &[&slice_bytes(0xAB, a), &slice_bytes(0xCD, b)],
            m,
        )
        .unwrap();
    let mut wire = Vec::new();
    while let Some(p) = rx.try_recv_datagram().unwrap() {
        wire.push(p.to_vec());
    }
    wire
}

fn ring() -> FrameRingReassembler {
    FrameRingReassembler::new(ReassemblerConfig {
        slot_count: 2,
        max_data_k: 4,
        max_parity_m: 2,
        max_symbol_bytes: 64,
    })
    .unwrap()
}

#[test]
fn one_uncoded_symbol_has_no_length_prefix_even_with_an_empty_slice() {
    let wire = packets(0, 1, 0);
    assert_eq!(wire.len(), 1);
    let header = decode_header(&wire[0]).unwrap();
    let mut rx = ring();
    let IngestEvent::FrameReady(done) = rx
        .ingest_packet((&header).into(), &wire[0][HEADER_LEN..], 1)
        .unwrap()
    else {
        panic!("expected a completed block")
    };
    let mut frame = vec![];
    reconstruct_frame_payload(&rx, done, &mut frame).unwrap();
    assert_eq!(frame, [0xCD]);
}

#[test]
fn leading_empty_slice_cannot_turn_a_standalone_block_into_a_continuation() {
    for m in 0..=2 {
        let wire = packets(0, 1, m);
        assert_eq!(decode_header(&wire[0]).unwrap().slice_id, 0);
    }
}

#[test]
fn insufficient_symbols_counts_parity_even_after_erasure_capacity_is_exceeded() {
    let mut decoder = FecDecoder::new(2, 1, 1).unwrap();
    let expected = Err(FecError::InsufficientSymbols {
        received: 1,
        required: 2,
    });
    assert_eq!(
        decoder.recover_missing_contiguous(&mut [0, 0, 3], 2, 1, 1, 1, &mut [false, false, true]),
        expected
    );
    assert_eq!(
        decoder.recover_missing(&mut [[0], [0]], &mut [false, false], &[[3]], &[true]),
        expected
    );
}

fn jump(w: u8, step: u16, limit: u8) -> GilbertElliottTracker {
    let mut tracker = GilbertElliottTracker::new(GilbertElliottConfig {
        reorder_window: w,
        max_parity_m: limit,
        ..GilbertElliottConfig::default()
    });
    tracker.on_packet_seq(65534);
    tracker.on_packet_seq(65534_u16.wrapping_add(step));
    tracker
}

#[test]
fn a_long_burst_counts_every_finalized_packet_across_wrap() {
    let tracker = jump(0, 258, 0);
    assert_eq!(tracker.total_delivered(), 1);
    assert_eq!(tracker.total_lost(), 257);
    assert_eq!(tracker.recent_max_burst(), 257);
}

#[test]
fn disabled_parity_remains_zero_when_loss_begins() {
    assert_eq!(jump(0, 2, 0).recommend_fec(4).parity_m, 0);
}

fn wire_id(i: u32) -> u32 {
    (FRAME_ID_MASK - 1 + i) & FRAME_ID_MASK
}

fn receive(rx: &mut FrameRingReassembler, i: u32) -> IngestEvent {
    rx.ingest_packet(
        PacketMeta {
            frame_id: wire_id(i),
            data_k: 1,
            ..PacketMeta::default()
        },
        &i.to_le_bytes(),
        1,
    )
    .unwrap()
}

#[test]
fn skipping_a_slot_retires_it_as_soon_as_it_leaves_the_window() {
    let mut rx = ring();
    receive(&mut rx, 0);
    receive(&mut rx, 3);
    assert_eq!(rx.symbol_slice(0, 0), None);
}

#[test]
fn current_block_cannot_be_rejected_by_an_ancient_slot() {
    let mut rx = ring();
    receive(&mut rx, 0);
    receive(&mut rx, 1);
    assert!(matches!(
        receive(&mut rx, 1 << 23),
        IngestEvent::FrameReady(_)
    ));
}

#[test]
fn one_jump_reports_each_incomplete_eviction_once() {
    let mut rx = ring();
    for i in 0..2 {
        let meta = PacketMeta {
            frame_id: wire_id(i),
            data_k: 2,
            ..PacketMeta::default()
        };
        rx.ingest_packet(meta, &[1], 1).unwrap();
    }
    receive(&mut rx, 5);
    assert_eq!(rx.stats().frames_evicted_incomplete, 2);
    assert_eq!(rx.take_last_evicted_incomplete(), Some(wire_id(1)));
    assert_eq!(rx.take_last_evicted_incomplete(), Some(wire_id(0)));
    assert_eq!(rx.take_last_evicted_incomplete(), None);
}

#[test]
fn bulk_gap_matches_scalar_loss_updates_after_the_window_refills() {
    let mut bulk = jump(8, 1000, 64);
    let mut scalar = GilbertElliottTracker::default();
    scalar.observe_finalized(false);
    for _ in 0..991 {
        scalar.observe_finalized(true);
    }
    for i in 0..300 {
        let lost = i % 17 == 0;
        bulk.observe_finalized(lost);
        scalar.observe_finalized(lost);
        assert_eq!(bulk.total_lost(), scalar.total_lost());
        assert_eq!(bulk.total_delivered(), scalar.total_delivered());
        assert_eq!(bulk.recent_max_burst(), scalar.recent_max_burst());
        assert!((bulk.window_loss_rate() - scalar.window_loss_rate()).abs() < 1e-12);
        assert!((bulk.estimated_loss_rate() - scalar.estimated_loss_rate()).abs() < 1e-12);
        assert!((bulk.p_bad_to_good() - scalar.p_bad_to_good()).abs() < 1e-12);
    }
}

fn replay_fec([a, b, m, mask, k, emitted]: [u32; 6]) {
    let wire = packets(a as usize, b as usize, m as u8);
    assert_eq!(wire.len(), (k + m) as usize);
    let mut rx = ring();
    let mut completed = 0;
    let mut distinct = 0;
    // Parity first exercises a short final symbol recovered at padded length.
    // Source-only masks also exercise the reverse order of the short and long rows.
    for (i, packet) in wire.iter().enumerate().rev() {
        let header = decode_header(packet).unwrap();
        assert_eq!(u32::from(header.data_k), k);
        assert_eq!(u32::from(header.parity_m), m);
        assert_eq!(usize::from(header.sym_idx), i);
        assert_eq!(header.packet_seq, u16::MAX.wrapping_add(i as u16));
        if i == 0 {
            assert_eq!(header.slice_id, 0);
        }
        if mask & (1 << i) == 0 {
            continue;
        }
        let meta = PacketMeta::from(&header);
        let payload = &packet[HEADER_LEN..];
        assert!(payload.len() <= 64);
        let event = rx.ingest_packet(meta, payload, 1).unwrap();
        distinct += 1;
        assert_eq!(matches!(event, IngestEvent::FrameReady(_)), distinct == k);
        assert!(matches!(
            rx.ingest_packet(meta, payload, 2).unwrap(),
            IngestEvent::Duplicate
        ));
        if let IngestEvent::FrameReady(done) = event {
            completed += 1;
            let mut image = vec![];
            reconstruct_frame_payload(&rx, done, &mut image).unwrap();
            assert_eq!(
                image,
                [slice_bytes(0xAB, a as usize), slice_bytes(0xCD, b as usize)].concat()
            );
            assert_eq!(
                done.recovered_symbols,
                (mask >> k).count_ones().min(k) as usize
            );
        }
    }
    if emitted == 0 {
        let mut present: Vec<bool> = (0..k + m).map(|i| mask & (1 << i) != 0).collect();
        let mut decoder = FecDecoder::new(k as usize, m as usize, 1).unwrap();
        let error = decoder
            .recover_missing_contiguous(&mut [0; 6], k as usize, m as usize, 1, 1, &mut present)
            .unwrap_err();
        assert_eq!(
            error,
            FecError::InsufficientSymbols {
                received: mask.count_ones() as usize,
                required: k as usize,
            }
        );
    }
    assert_eq!(completed, emitted, "a={a} b={b} m={m} seen={mask:b}");
}

fn replay_feedback([w, step, limit, delivered, lost]: [u32; 5]) {
    let tracker = jump(w as u8, step as u16, limit as u8);
    assert_eq!(tracker.total_delivered(), u64::from(delivered));
    assert_eq!(tracker.total_lost(), u64::from(lost));
    assert_eq!(tracker.recent_max_burst(), lost);
    let sack = if step <= 64 { 1_u64 << (step - 1) } else { 0 };
    assert_eq!(
        tracker.sack_snapshot(),
        (65534_u16.wrapping_add(step as u16), sack)
    );
    let parity = u32::from(tracker.recommend_fec(4).parity_m);
    assert!(parity <= limit);
    assert_eq!(parity == 0, limit == 0 || lost == 0);
}

fn replay_ring([high, even, odd, next, expected]: [u32; 5]) {
    let mut rx = ring();
    let mut live = [even, odd];
    live.sort_unstable();
    for pos in live.into_iter().filter(|&x| x > 0) {
        receive(&mut rx, pos - 1);
    }
    assert_eq!(rx.latest_frame_id(), Some(wire_id(high)));
    let decision = match receive(&mut rx, next) {
        IngestEvent::IgnoredStale => 0,
        IngestEvent::Duplicate => 1,
        IngestEvent::FrameReady(_) => 2,
        other => panic!("unexpected decision {other:?}"),
    };
    assert_eq!(decision, expected);
    let top = high.max(next);
    assert_eq!(rx.latest_frame_id(), Some(wire_id(top)));
    for (idx, prior) in [even, odd].into_iter().enumerate() {
        let occupant = if next as usize % 2 == idx && expected == 2 {
            Some(next)
        } else {
            prior.checked_sub(1).filter(|&i| i + 1 >= top)
        };
        assert_eq!(rx.slot_frame_id(idx), occupant.map(wire_id));
    }
}

fn replay<const N: usize>(name: &str, run: fn([u32; N])) {
    let dir = std::path::PathBuf::from(std::env::var_os("USP_TLC_DIR").unwrap());
    let table = std::fs::read_to_string(dir.join(format!("{name}.txt"))).unwrap();
    assert!(!table.is_empty());
    for row in table.lines() {
        let fields: Vec<u32> = row.split(',').map(|x| x.parse().unwrap()).collect();
        run(fields.try_into().unwrap());
    }
    println!("Checked {} TLC cases for {name}", table.lines().count());
}

#[test]
#[ignore = "scripts/verify-usp.py generates the TLC case tables"]
fn tlc_fec_contracts() {
    replay("Fec", replay_fec);
    replay("Feedback", replay_feedback);
    replay("Ring", replay_ring);
}
