//! Regressions and transition replay for formal/usp/Ltr.tla.
use std::sync::Arc;
use unbezel_stream::{SenderConfig, StreamMode, UspSender};
use unbezel_stream_core::{EncodeDirective, FRAME_ID_MASK, LtrConfig, LtrController, LtrSlotState};
use unbezel_stream_hw::VideoCodec;
use unbezel_stream_transport::{
    InMemoryQuicDatagramPair, QuicDatagramConfig, QuicDatagramFallback,
};

fn config(limit: u32) -> LtrConfig {
    LtrConfig {
        slot_count: 2,
        refresh_interval_frames: 1,
        pending_timeout_us: 0,
        max_reference_age_frames: limit,
    }
}

#[test]
fn decode_ack_alone_cannot_authorize_a_reference() {
    let mut ltr = LtrController::new(config(0));
    ltr.on_encode_frame(FRAME_ID_MASK, 1, false);
    ltr.on_decoder_ack(FRAME_ID_MASK, None, 2);
    assert_eq!(ltr.last_good_frame_id(), Some(FRAME_ID_MASK));
    assert_eq!(ltr.confirmed_count(), 0);
    ltr.on_encode_frame(0, 3, false);
    ltr.on_unrecoverable_loss(0);
    assert!(matches!(
        ltr.on_encode_frame(1, 4, false),
        EncodeDirective::ForceIdr { .. }
    ));
}

#[test]
fn scene_cut_drops_old_anchors_even_if_their_ack_is_delayed() {
    for delayed in [true, false] {
        let mut ltr = LtrController::new(config(0));
        ltr.on_encode_frame(FRAME_ID_MASK, 1, false);
        if !delayed {
            ltr.on_decoder_ack(FRAME_ID_MASK, Some(FRAME_ID_MASK), 2);
        }
        ltr.on_encode_frame(0, 3, true);
        if delayed {
            ltr.on_decoder_ack(FRAME_ID_MASK, Some(FRAME_ID_MASK), 4);
        }
        ltr.on_unrecoverable_loss(0);
        assert!(matches!(
            ltr.on_encode_frame(1, 5, false),
            EncodeDirective::ForceIdr { .. }
        ));
    }
}

#[test]
fn fallback_idr_cannot_leave_an_old_candidate_for_a_late_ack() {
    let mut ltr = LtrController::new(config(0));
    ltr.on_encode_frame(FRAME_ID_MASK, 1, false);
    ltr.on_encode_frame(0, 2, false);
    ltr.on_unrecoverable_loss(0);
    assert!(matches!(
        ltr.on_encode_frame(1, 3, false),
        EncodeDirective::ForceIdr { .. }
    ));
    ltr.on_decoder_ack(FRAME_ID_MASK, Some(FRAME_ID_MASK), 4);
    assert_eq!(ltr.confirmed_count(), 0);
}

#[test]
fn external_encoder_idr_starts_a_fresh_reference_pool() {
    let (out, _peer) = InMemoryQuicDatagramPair::connected(16, 1500);
    let wire = Arc::new(QuicDatagramFallback::new(
        out,
        QuicDatagramConfig::default(),
        None,
    ));
    let mut cfg = SenderConfig::new(32, 32, 30, StreamMode::UltraLowLatencyVideo);
    cfg.external_video_encoder = true;
    cfg.ltr = config(0);
    let mut sender = UspSender::with_transport(cfg, wire, None, None).unwrap();
    for ts in [1, 2] {
        let report = sender
            .send_preencoded_video_frame(VideoCodec::H264, &[0, 0, 0, 1, 0x65, 1], true, ts)
            .unwrap();
        assert!(report.is_keyframe);
    }
    let live: Vec<_> = sender
        .ltr()
        .slots()
        .iter()
        .filter(|s| s.state != LtrSlotState::Empty)
        .map(|s| s.frame_id)
        .collect();
    assert_eq!(live, [1]);
}

#[test]
fn unplanned_idr_cannot_claim_an_unmarked_native_slot() {
    let mut ltr = LtrController::new(config(0));
    ltr.on_encode_frame(100, 1, false);
    ltr.on_decoder_ack(100, Some(100), 2);
    ltr.on_encode_frame(101, 3, false);
    ltr.on_unplanned_idr(101, None, 4);
    ltr.on_decoder_ack(101, Some(101), 5);
    assert!(ltr.slots().iter().all(|s| s.state == LtrSlotState::Empty));
    ltr.on_unrecoverable_loss(102);
    assert!(matches!(
        ltr.on_encode_frame(103, 6, false),
        EncodeDirective::ForceIdr { .. }
    ));
}

fn wire(ordinal: u32) -> u32 {
    (FRAME_ID_MASK - 1 + ordinal) & FRAME_ID_MASK
}

fn ordinal(fid: u32) -> u32 {
    let i = (fid + 2) & FRAME_ID_MASK;
    assert!((1..=4).contains(&i));
    i
}

fn encode(ltr: &mut LtrController, op: u32, fid: u32, now: u64) -> u32 {
    let directive = ltr.on_encode_frame(fid, now, op == 2);
    if op == 15 && !matches!(directive, EncodeDirective::ForceIdr { .. }) {
        let marked = match directive {
            EncodeDirective::NormalPFrame { mark_as_ltr_slot }
            | EncodeDirective::RecoverFromLtr {
                mark_as_ltr_slot, ..
            } => mark_as_ltr_slot,
            EncodeDirective::ForceIdr { .. } => unreachable!(),
        };
        ltr.on_unplanned_idr(fid, marked, now);
        return 2;
    }
    match directive {
        EncodeDirective::NormalPFrame { .. } => 1,
        EncodeDirective::ForceIdr { .. } => 2,
        EncodeDirective::RecoverFromLtr {
            reference_frame_id,
            reference_slot,
            ..
        } => {
            let source = ltr.slots()[usize::from(reference_slot)];
            assert_eq!(source.state, LtrSlotState::Confirmed);
            assert_eq!(source.frame_id, reference_frame_id);
            2 + ordinal(reference_frame_id)
        }
    }
}

fn replay([limit, path, pending, confirmed, need, decision]: [u32; 6]) {
    let mut ltr = LtrController::new(config(limit));
    let mut sent = 0;
    let mut actual = 0;
    for (offset, digit) in format!("{path:x}").chars().enumerate() {
        let now = offset as u64 + 1;
        let op = digit.to_digit(16).unwrap();
        actual = 0;
        match op {
            1 | 2 | 15 => {
                sent += 1;
                actual = encode(&mut ltr, op, wire(sent), now);
            }
            3 => ltr.on_unrecoverable_loss(wire(sent)),
            4 => ltr.on_decoder_feedback(
                unbezel_stream_core::DecoderFeedback {
                    decoder_reset: true,
                    ..Default::default()
                },
                now,
            ),
            5..=8 => ltr.on_decoder_ack(wire(op - 4), None, now),
            9..=12 => ltr.on_decoder_ack(wire(op - 8), Some(wire(op - 8)), now),
            _ => panic!("unknown operation {op}"),
        }
    }
    let mask = |state| {
        ltr.slots()
            .iter()
            .filter(|s| s.state == state)
            .fold(0_u32, |bits, s| bits | (1 << (ordinal(s.frame_id) - 1)))
    };
    let got = (
        mask(LtrSlotState::PendingAck),
        mask(LtrSlotState::Confirmed),
        u32::from(ltr.recovery_pending()),
        actual,
    );
    assert_eq!(
        got,
        (pending, confirmed, need, decision),
        "limit={limit} path={path:x}"
    );
}

#[test]
#[ignore = "scripts/verify-usp.py supplies the LTR witness paths"]
fn tlc_ltr_transitions() {
    let table = std::fs::read_to_string(std::env::var_os("USP_LTR_TABLE").unwrap()).unwrap();
    assert!(!table.is_empty());
    for row in table.lines() {
        let values: Vec<u32> = row.split(',').map(|v| v.parse().unwrap()).collect();
        replay(values.try_into().unwrap());
    }
    println!("Checked {} TLC cases for Ltr", table.lines().count());
}
