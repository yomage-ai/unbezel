//! Replays the wire ordering and decoder ownership models against the receiver.
use super::*;
use std::sync::Mutex;

fn receiver(
    decoder: Option<Box<dyn HardwareVideoDecoder>>,
) -> (UspReceiver, InMemoryQuicDatagramPair) {
    let (client, peer) = InMemoryQuicDatagramPair::connected(64, 1500);
    let wire = Arc::new(QuicDatagramFallback::new(
        client,
        QuicDatagramConfig::default(),
        None,
    ));
    let mut cfg = ReceiverConfig::new(64, 64, 60, StreamMode::HybridAdaptive);
    cfg.max_symbol_bytes = 1500;
    cfg.reassembler_slots = 8;
    (
        UspReceiver::with_transport(cfg, wire, decoder).unwrap(),
        peer,
    )
}

fn deliver(rx: &mut UspReceiver, version: u32) {
    let (width, height, scale_factor_x100, seq, fid) = match version {
        1 => (64, 64, 125, 65534, 0xff_ffff),
        2 => (128, 96, 150, 65535, 0xff_ffff),
        3 => (128, 96, 200, 0, 0xff_ffff),
        4 => (96, 64, 175, 1, 0),
        _ => unreachable!(),
    };
    let header = PacketHeader::new(
        PacketType::ControlSync,
        PacketFlags::END_OF_FRAME,
        0,
        0,
        0,
        CodecMode::RawControl,
        seq,
        fid,
        0,
        1,
        0,
        42,
    );
    let mut payload = [0; CONTROL_SYNC_LEN];
    encode_control_sync_into(
        &ControlSync::ResolutionChange {
            width,
            height,
            scale_factor_x100,
            effective_frame_id: fid,
        },
        &mut payload,
    )
    .unwrap();
    rx.process_received_packet(&make_raw_packet(&header, &payload))
        .unwrap();
}

fn resolution(ops: &[u32], size: u32, scale: u32, changes: u32) -> u32 {
    let (mut rx, _peer) = receiver(None);
    for &version in ops {
        deliver(&mut rx, version);
    }
    let expected = [(64, 64), (128, 96), (96, 64)][size as usize];
    assert_eq!(rx.resolution(), expected, "{ops:?}");
    assert_eq!(u32::from(rx.source_scale_x100), scale, "{ops:?}");
    assert_eq!(
        rx.resolution_changes_applied(),
        u64::from(changes),
        "{ops:?}"
    );
    let comp = rx.compositor().unwrap();
    assert_eq!((comp.width(), comp.height()), expected, "{ops:?}");
    if rx.can_reuse_pixels(0) {
        u32::from(rx.source_scale_x100)
    } else {
        0
    }
}

#[test]
fn same_frame_older_size_cannot_overwrite_newer_size() {
    resolution(&[2, 1], 1, 150, 1);
}

#[test]
fn same_frame_older_dpi_cannot_rewind_after_packet_wrap() {
    resolution(&[3, 2], 1, 200, 1);
}

#[test]
fn dpi_only_change_is_visible_to_the_viewer_once() {
    assert_eq!(resolution(&[1, 1], 0, 125, 1), 125);
}

#[test]
fn returning_to_the_original_size_does_not_revive_old_pixels() {
    let (mut rx, _peer) = receiver(None);
    deliver(&mut rx, 2);
    rx.reconfigure_resolution(64, 64, None).unwrap();
    assert!(!rx.can_reuse_pixels(0));
    assert!(rx.can_reuse_pixels(rx.resolution_changes_applied()));
}

// Preserve submitted IDs over flush to simulate callbacks already in transit.
#[derive(Debug)]
struct Delayed {
    config: DecodeConfig,
    tickets: Arc<Mutex<Vec<u64>>>,
}

impl HardwareVideoDecoder for Delayed {
    fn config(&self) -> &DecodeConfig {
        &self.config
    }
    fn is_hardware_accelerated(&self) -> bool {
        false
    }
    fn decode_slice(
        &mut self,
        slice: &EncodedSlice,
    ) -> unbezel_stream_hw::HwResult<Option<DecodedFrame>> {
        self.tickets.lock().unwrap().push(slice.frame_id);
        Ok(None)
    }
    fn flush(&mut self) -> unbezel_stream_hw::HwResult<Vec<DecodedFrame>> {
        Ok(vec![])
    }
}

fn submit_keyframe(
    rx: &mut UspReceiver,
    cfg: &DecodeConfig,
    tickets: &Mutex<Vec<u64>>,
    width: u32,
    epoch: u8,
) -> DecodedFrame {
    rx.decode_video_block_chain(&[PendingVideoBlock {
        frame_id: 7,
        codec_mode: CodecMode::Hevc,
        capture_ts_us: 42,
        complete_ts_us: 43,
        min_slice_id: 0,
        is_keyframe: true,
        is_ltr: false,
        is_retransmit_hint: false,
        end_of_slice: true,
        end_of_frame: true,
        recovered_symbols: 0,
        payload: vec![1],
    }])
    .unwrap();
    let mock = PaddedOrAsyncMockDecoder {
        cfg: cfg.clone(),
        out_width: width,
        out_height: 64,
        fill_bgra: [epoch, 0, 0, 255],
        async_queue: VecDeque::new(),
        delay_to_poll: true,
    };
    let ticket = *tickets.lock().unwrap().last().unwrap();
    mock.build_frame(ticket, 42)
}

fn decode_epoch(ops: &[u32], [pending, visible, expected_width, watermark, ltr]: [u32; 5]) {
    let tickets = Arc::new(Mutex::new(Vec::new()));
    let cfg = DecodeConfig::low_latency(64, 64, VideoCodec::Hevc);
    let (mut rx, mut peer) = receiver(Some(Box::new(Delayed {
        config: cfg.clone(),
        tickets: tickets.clone(),
    })));
    let mut epoch = 1u8;
    let mut frames = [None, None];
    let mut width = 64;
    for &op in ops {
        match op {
            1 => {
                frames[usize::from(epoch - 1)] =
                    Some(submit_keyframe(&mut rx, &cfg, &tickets, width, epoch));
            }
            2 => {
                epoch = 2;
                width = 128;
                rx.reconfigure_resolution(width, 64, None).unwrap();
            }
            3 => {
                epoch = 2;
                rx.recover_from_video_decode_error(
                    true,
                    false,
                    &HwError::InvalidInput("reset".into()),
                );
            }
            4 => {
                epoch = 2;
                (rx, peer) = receiver(rx.into_decoder());
            }
            5 | 6 => rx.accept_video_output(frames[(op - 5) as usize].clone().unwrap()),
            7 => {
                let mock = PaddedOrAsyncMockDecoder {
                    cfg: cfg.clone(),
                    out_width: 192,
                    out_height: 128,
                    fill_bgra: [7, 0, 0, 255],
                    async_queue: VecDeque::new(),
                    delay_to_poll: false,
                };
                rx.finish_decoded_video_frame(
                    VideoMeta {
                        frame_id: 8,
                        end_fid: 8,
                        capture_ts_us: 43,
                        recovered_symbols: 0,
                        is_ltr_anchor: true,
                        is_keyframe: false,
                        is_resync: false,
                    },
                    mock.build_frame(8, 43),
                );
                assert_eq!(
                    rx.resolution(),
                    (width, 64),
                    "delta changed geometry {ops:?}"
                );
            }
            _ => unreachable!(),
        }
    }
    drop(peer);
    assert_eq!(width, expected_width, "{ops:?}");
    assert_eq!(rx.resolution(), (width, 64), "{ops:?}");
    assert_eq!(
        rx.pending_video_meta.len(),
        usize::from(pending != 0),
        "{ops:?}"
    );
    assert_eq!(rx.ready_frames.len(), usize::from(visible != 0), "{ops:?}");
    assert_eq!(rx.last_ltr_frame_id, (ltr != 0).then_some(ltr), "{ops:?}");
    assert_eq!(
        rx.desktop.next,
        (watermark != 0).then_some(watermark),
        "{ops:?}"
    );
    if visible != 0 {
        let Some(ReceivedFrame::Video {
            frame_id, decoded, ..
        }) = rx.ready_frames.front()
        else {
            panic!("{ops:?}")
        };
        assert_eq!(
            (*frame_id, decoded.frame_id, decoded.capture_ts_us),
            (7, 7, 42)
        );
        let surface = decoded
            .surface
            .as_any()
            .downcast_ref::<CpuFrameSurface>()
            .unwrap();
        assert_eq!(u32::from(surface.bgra_pixels()[0]), visible, "{ops:?}");
    }
}

#[test]
fn old_output_after_resize_cannot_claim_a_reused_frame_number() {
    decode_epoch(&[1, 2, 1, 5], [2, 0, 128, 0, 0]);
}
#[test]
fn old_output_after_decoder_error_cannot_claim_a_reused_frame_number() {
    decode_epoch(&[1, 3, 1, 5], [2, 0, 64, 0, 0]);
}
#[test]
fn old_output_after_warm_reuse_cannot_claim_a_reused_frame_number() {
    decode_epoch(&[1, 4, 1, 5], [2, 0, 64, 0, 0]);
}

#[test]
fn a_mismatched_delta_cannot_resize_or_acknowledge_an_ltr() {
    decode_epoch(&[1, 5, 7], [0, 1, 64, 8, 0]);
}

#[test]
#[ignore = "scripts/verify-usp.py supplies the TLC transition tables"]
fn tlc_display() {
    let dir = std::path::PathBuf::from(std::env::var_os("USP_DISPLAY_DIR").unwrap());
    for (model, base) in [("Resolution", 5), ("DecodeEpoch", 8)] {
        let table = std::fs::read_to_string(dir.join(format!("{model}.txt"))).unwrap();
        for row in table.lines() {
            let fields: Vec<u32> = row.split(',').map(|s| s.parse().unwrap()).collect();
            let mut path = fields[0];
            let mut ops = Vec::new();
            while path > 0 {
                ops.push(path % base);
                path /= base;
            }
            ops.reverse();
            match fields[1..] {
                [size, scale, changes, cached] => {
                    assert_eq!(resolution(&ops, size, scale, changes), cached, "{ops:?}");
                }
                [_, _, _, _, _] => decode_epoch(&ops, fields[1..].try_into().unwrap()),
                _ => panic!("invalid {model} row {row}"),
            }
        }
        println!("Checked {} TLC cases for {model}", table.lines().count());
    }
}
