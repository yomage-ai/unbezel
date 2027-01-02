use super::*;
use crate::replay;

fn receiver() -> UspReceiver {
    let (rx, _peer) = InMemoryQuicDatagramPair::connected(64, 1500);
    UspReceiver::with_transport(
        ReceiverConfig::new(128, 64, 60, StreamMode::HybridAdaptive),
        Arc::new(QuicDatagramFallback::new(
            rx,
            QuicDatagramConfig::default(),
            None,
        )),
        None,
    )
    .unwrap()
}

fn halves(rx: &UspReceiver) -> [u64; 2] {
    let fb = rx.compositor().unwrap().framebuffer();
    let sides = [u64::from(fb[0]), u64::from(fb[64 * 4])];
    for row in fb.as_chunks::<{ 128 * 4 }>().0 {
        for (half, value) in row.as_chunks::<{ 64 * 4 }>().0.iter().zip(sides) {
            assert!(
                half.as_chunks::<4>()
                    .0
                    .iter()
                    .all(|px| px[..3] == [value as u8; 3])
            );
        }
    }
    sides
}

fn roi([path, mask, sharp, pending, left, right, shown_l, shown_r]: [u64; 8]) {
    // Replay every trace both normally and across the 24-bit frame wrap.
    for origin in [0, 0xFF_FFFE] {
        let mut rx = receiver();
        rx.desktop.decoded(origin, 0, true, true);
        rx.compositor_has_base = true;
        rx.compositor_sharp_valid = true;
        let fid = |n: u32| (origin + n) & 0xFF_FFFF;
        let mut latest = 0;
        for op in path.to_string().bytes().map(|b| u32::from(b - b'0')) {
            match op {
                9 if latest >= 2 => {}
                9 => rx.stage_video_region_rect(
                    fid(latest + 1),
                    true,
                    false,
                    if latest == 1 { 64 } else { 0 },
                    0,
                    64,
                    64,
                    64,
                    2,
                ),
                1..=3 | 7 => rx.stage_video_region_rect(
                    fid(if op == 7 { 0 } else { op }),
                    true,
                    op >= 3,
                    if op == 2 { 64 } else { 0 },
                    0,
                    64,
                    64,
                    64,
                    u8::from(op < 3),
                ),
                4..=6 => {
                    latest = op - 3;
                    let id = fid(latest);
                    let color = (op - 3) as u8;
                    let pixels = [color, color, color, 255].repeat(128 * 64);
                    rx.finish_decoded_video_frame(
                        VideoMeta {
                            frame_id: id,
                            end_fid: id,
                            capture_ts_us: op,
                            recovered_symbols: 0,
                            is_keyframe: true,
                            is_resync: true,
                            is_ltr_anchor: false,
                        },
                        DecodedFrame {
                            frame_id: u64::from(id),
                            width: 128,
                            height: 64,
                            pixel_format: unbezel_stream_hw::PixelFormat::Bgra8,
                            capture_ts_us: op.into(),
                            decode_done_ts_us: 0,
                            decode_latency_us: 0,
                            surface: Arc::new(CpuFrameSurface::from_bgra(128, 64, pixels).unwrap()),
                        },
                    );
                }
                8 => rx.flush_deferred_video_to_compositor(),
                _ => unreachable!(),
            }
        }
        let active = rx
            .hybrid_video_regions()
            .first()
            .map_or(0, |r| 1 + u64::from(r.x / 64));
        assert_eq!(active, mask, "ROI for {path}");
        assert_eq!(rx.hybrid_roi_mask().is_some(), mask != 0, "mask {path}");
        assert_eq!(rx.compositor_sharp_valid, sharp != 0, "sharp {path}");
        assert_eq!(
            rx.deferred_video_surface.is_some(),
            pending != 0,
            "pending {path}"
        );
        assert_eq!(halves(&rx), [left, right], "base {path}");
        rx.flush_deferred_video_to_compositor();
        assert_eq!(halves(&rx), [shown_l, shown_r], "visible {path}");
    }
}

#[test]
fn delayed_clear_cannot_erase_newer_active_roi() {
    roi([147, 1, 1, 1, 0, 0, 1, 0]);
}

#[test]
fn a_lost_region_message_shows_the_whole_video_frame() {
    roi([94, 0, 0, 1, 0, 0, 1, 1]);
    // The repeated message completes the set.
    roi([914, 1, 1, 1, 0, 0, 1, 0]);
}

#[test]
#[ignore = "scripts/verify-usp.py supplies the TLC table"]
fn tlc_hybrid_roi() {
    replay::check("HybridRoi", roi);
}

#[test]
#[ignore = "scripts/verify-usp.py supplies the TLC table"]
fn tlc_video_recovery() {
    replay::check("VideoRecovery", |[path, synced, asked]| {
        for blocks in [1, 2] {
            let (mut rx, pictures) = reference_receiver();
            rx.decode_video_block_chain(&video_frame(1, KEYFRAME, blocks))
                .unwrap();
            for (n, op) in (1u32..).zip(path.to_string().bytes().map(|b| b - b'0')) {
                match op {
                    ORDINARY | RECOVERY | KEYFRAME => {
                        // The request was sent; this frame may be its answer.
                        rx.unrecoverable_pending = false;
                        rx.keyframe_requested_pending = false;
                        rx.decode_video_block_chain(&video_frame(1 + n * 2, op, blocks))
                            .unwrap();
                    }
                    4 => {
                        pictures.lock().unwrap().synced = false;
                        rx.request_video_recovery();
                    }
                    5 => *pictures.lock().unwrap() = Pictures::default(),
                    6 => {}
                    _ => unreachable!(),
                }
            }
            let request = if rx.keyframe_requested_pending {
                2
            } else {
                u64::from(rx.unrecoverable_pending)
            };
            assert_eq!(request, asked, "request {path} in {blocks} blocks");
            assert_eq!(
                pictures.lock().unwrap().synced,
                synced != 0,
                "picture {path} in {blocks} blocks"
            );
        }
    });
}

#[test]
#[ignore = "scripts/verify-usp.py supplies the TLC table"]
fn tlc_priority_reorder() {
    replay::check("PriorityReorder", |[path, high, parked, gap]| {
        for origin in [0u16, 65500] {
            let mut rx = receiver();
            let seq = |n| origin.wrapping_add(n);
            rx.cc.loss_tracker_mut().on_packet_seq(origin);
            for op in path.to_string().bytes().map(|b| u16::from(b - b'0')) {
                match op {
                    1 | 2 => {
                        for i in ((op - 1) * 96 + 1)..=op * 96 {
                            rx.replay_deferred_seqs_before(seq(i), 30_000);
                            rx.cc.loss_tracker_mut().on_packet_seq(seq(i));
                            rx.flush_deferred_urgent_seqs(30_000);
                        }
                    }
                    3 | 4 => {
                        rx.record_urgent_packet_seq(seq(190 + op), 30_000);
                    }
                    5 => rx.flush_deferred_urgent_seqs(1_530_001),
                    _ => unreachable!(),
                }
            }
            let (highest, sack) = rx.cc.loss_tracker().sack_snapshot();
            assert_eq!(
                highest,
                seq([0, 96, 192, 193, 194][high as usize]),
                "high {path}"
            );
            assert_eq!(rx.deferred_urgent_len, parked as usize, "parked {path}");
            assert_eq!(
                rx.cc.loss_tracker().total_lost(),
                0,
                "in-flight burst {path}"
            );
            if high == 4 {
                assert_eq!(sack & 1 == 0, gap != 0, "SACK {path}");
            }
        }
    });
}

#[test]
fn pending_nack_after_pool_recovery_respects_reorder_expiry() {
    use unbezel_stream_transport::QuicDatagramBackend;

    let (local, peer) = InMemoryQuicDatagramPair::connected(16, 1500);
    let transport = Arc::new(QuicDatagramFallback::new(
        local,
        QuicDatagramConfig::default(),
        None,
    ));
    let mut rx = UspReceiver::with_transport(
        ReceiverConfig::new(128, 64, 60, StreamMode::SharpDesktop),
        transport.clone(),
        None,
    )
    .unwrap();
    let mut symbol = [0; 6];
    encode_fec_symbol_len_into(4, &mut symbol).unwrap();
    for idx in [0, 2] {
        let hdr = PacketHeader::new(
            PacketType::DamageTile,
            PacketFlags::KEYFRAME,
            0,
            0,
            0,
            CodecMode::YCoCgRLossless,
            u16::from(idx),
            1,
            idx,
            3,
            0,
            1000,
        );
        rx.process_received_packet(&make_raw_packet(&hdr, &symbol))
            .unwrap();
    }

    // Drive NACK emission separately from expiry so preemption cannot decide
    // which branch is exercised. No new packet arrives after the failed send.
    let held: Vec<_> = std::iter::from_fn(|| transport.pool().try_acquire()).collect();
    rx.maybe_send_hybrid_nacks();
    assert_eq!(rx.nack_requests_sent(), 0);
    assert!(peer.try_recv_datagram().unwrap().is_none());
    drop(held);
    rx.maybe_send_hybrid_nacks();
    assert_eq!(rx.nack_requests_sent(), 1);
    let packet = peer.try_recv_datagram().unwrap().unwrap();
    assert_eq!(
        unbezel_stream_proto::decode_control_sync(&packet[HEADER_LEN..]).unwrap(),
        ControlSync::nack(1, 0, 1 << 1)
    );

    // With the same hole still open, expiry must request a clean keyframe.
    let expired = Instant::now()
        .checked_sub(rx.hybrid_reorder_timeout())
        .unwrap();
    rx.slot_meta
        .iter_mut()
        .find(|slot| slot.partial_since.is_some())
        .unwrap()
        .partial_since = Some(expired);
    assert!(rx.poll_frame(Duration::ZERO).unwrap().is_none());
    let packet = peer.try_recv_datagram().unwrap().unwrap();
    let ack = unbezel_stream_proto::decode_feedback_ack(&packet[HEADER_LEN..]).unwrap();
    assert!(ack.flags.contains(FeedbackFlags::REQUEST_KEYFRAME));
    assert_eq!(rx.nack_requests_sent(), 1);
}
