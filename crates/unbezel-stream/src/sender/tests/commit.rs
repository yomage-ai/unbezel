//! Replay the sender commit models using the real packetizer and transport boundary.
use super::*;
use crate::{ReceivedFrame, ReceiverConfig, UspReceiver};
use std::sync::{
    Mutex,
    atomic::{AtomicBool, AtomicU32, Ordering::Relaxed},
};
use std::time::Duration;
use unbezel_stream_hw::{
    BitstreamFormat, DecodeConfig, DirtyRect, EncodeConfig, EncodedSlice, FrameSurface, HwError,
    HwResult, SyntheticVideoDecoder, SyntheticVideoEncoder, VideoCodec,
};
use unbezel_stream_transport::{
    PacketBuf, PacketPool, QuicDatagramBackend, TelemetrySnapshot, TransportError, TransportKind,
};

#[derive(Debug)]
pub(super) struct Wire {
    pool: PacketPool,
    pub(super) busy: AtomicBool,
    wait: AtomicU32,
    fail_tail: AtomicBool,
    packets: Mutex<Vec<Vec<u8>>>,
}

impl Wire {
    pub(super) fn new() -> Arc<Self> {
        Arc::new(Self {
            pool: PacketPool::new(8, 1500),
            busy: AtomicBool::new(false),
            wait: AtomicU32::new(0),
            fail_tail: AtomicBool::new(false),
            packets: Mutex::default(),
        })
    }

    pub(super) fn drain(&self) -> Vec<Vec<u8>> {
        std::mem::take(&mut self.packets.lock().unwrap())
    }
}

impl MediaDatagramTransport for Wire {
    fn tx_queue_wait_us(&self, _: u16) -> Option<u32> {
        Some(self.wait.load(Relaxed))
    }
    fn kind(&self) -> TransportKind {
        TransportKind::EncryptedRelay
    }
    fn pool(&self) -> &PacketPool {
        &self.pool
    }
    fn max_datagram_payload(&self) -> usize {
        1400
    }
    fn active_mtu(&self) -> usize {
        1452
    }
    fn tx_queue_len(&self) -> usize {
        if self.busy.load(Relaxed) { 250 } else { 0 }
    }
    fn send_packet(&self, packet: PacketBuf) -> Result<(), TransportError> {
        let mut packets = self.packets.lock().unwrap();
        if self.fail_tail.load(Relaxed) && !packets.is_empty() {
            return Err(TransportError::QuicDatagram("injected send failure".into()));
        }
        packets.push(packet.as_slice().to_vec());
        Ok(())
    }
    fn try_recv_packet(&self) -> Result<Option<ReceivedPacket>, TransportError> {
        Ok(None)
    }
    fn recv_packet_timeout(&self, _: Duration) -> Result<Option<ReceivedPacket>, TransportError> {
        Ok(None)
    }
    fn try_recv_batch(
        &self,
        _: &mut Vec<ReceivedPacket>,
        _: usize,
    ) -> Result<usize, TransportError> {
        Ok(0)
    }
    fn telemetry(&self) -> TelemetrySnapshot {
        TelemetrySnapshot::default()
    }
    fn shutdown(&self) {}
}

fn config(mode: StreamMode) -> SenderConfig {
    let mut cfg = SenderConfig::new(64, 64, 60, mode);
    cfg.cc.profile = LinkProfile::WanRelay;
    cfg.max_fec_data_k = 32;
    cfg.max_fec_parity_m = 0;
    // Isolate baseline selection from opportunistic settle and history hits.
    cfg.hybrid.enable_tile_history_cache = false;
    cfg.hybrid.enable_video_routing = false;
    cfg
}

fn pixels(image: u32) -> Vec<u8> {
    // Both images need multiple packets. A lost tail cannot be repaired by parity.
    let mut x = image;
    let mut bytes = vec![0; 64 * 64 * 4];
    for pixel in bytes.as_chunks_mut::<4>().0 {
        x = x.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        pixel.copy_from_slice(&x.to_le_bytes());
        pixel[3] = 255;
    }
    bytes
}

fn capture(image: u32, gpu: bool, idle: bool, ts: u64) -> CapturedFrame {
    let bgra = pixels(image);
    let surface: Arc<dyn FrameSurface> = if gpu {
        Arc::new(MockGpuSurface {
            width: 64,
            height: 64,
            bgra,
            read_calls: Arc::default(),
        })
    } else {
        Arc::new(CpuFrameSurface::from_bgra(64, 64, bgra).unwrap())
    };
    CapturedFrame {
        frame_id: ts,
        capture_ts_us: ts,
        width: 64,
        height: 64,
        pixel_format: HwPixelFormat::Bgra8,
        dirty_rects: vec![DirtyRect::new(0, 0, 64, 64)],
        move_rects: vec![],
        surface,
        is_idle: idle,
    }
}

fn ops(path: u32) -> Vec<u32> {
    path.to_string()
        .bytes()
        .map(|b| u32::from(b - b'0'))
        .collect()
}

fn receiver() -> (UspReceiver, InMemoryQuicDatagramPair) {
    let (client, peer) = InMemoryQuicDatagramPair::connected(256, 1500);
    let wire = Arc::new(QuicDatagramFallback::new(
        client,
        QuicDatagramConfig {
            pool_capacity: 8,
            pool_buf_size: 1500,
        },
        None,
    ));
    let mut cfg = ReceiverConfig::new(64, 64, 60, StreamMode::HybridAdaptive);
    cfg.reassembler_slots = 16;
    cfg.max_symbol_bytes = 1500;
    let dec =
        SyntheticVideoDecoder::new(DecodeConfig::low_latency(64, 64, VideoCodec::Hevc)).unwrap();
    (
        UspReceiver::with_transport(cfg, wire, Some(Box::new(dec))).unwrap(),
        peer,
    )
}

fn deliver(
    rx: &mut UspReceiver,
    peer: &InMemoryQuicDatagramPair,
    packets: Vec<Vec<u8>>,
) -> Option<Vec<u8>> {
    let mut published = None;
    for p in packets {
        peer.send_datagram(p.into()).unwrap();
        if let Some(frame) = rx.poll_frame(Duration::ZERO).unwrap() {
            assert!(published.is_none());
            published = Some(match frame {
                ReceivedFrame::Desktop { .. } => rx.compositor().unwrap().framebuffer().to_vec(),
                ReceivedFrame::Video { decoded, .. } => {
                    let mut out = vec![0; 64 * 64 * 4];
                    decoded.surface.read_bgra_into(&mut out).unwrap();
                    out
                }
                _ => panic!("unexpected media"),
            });
        }
    }
    published
}

fn hybrid([path, source, base, screen, gpu, retry, emit, key, publish]: [u32; 9]) {
    let wire = Wire::new();
    let encoder =
        SyntheticVideoEncoder::new(EncodeConfig::low_latency(64, 64, 60, VideoCodec::Hevc))
            .unwrap();
    let mut tx = UspSender::with_transport(
        config(StreamMode::HybridAdaptive),
        wire.clone(),
        None,
        Some(Box::new(encoder)),
    )
    .unwrap();
    tx.next_frame_id = MAX_FRAME_ID;
    let (mut rx, peer) = receiver();
    let mut image = 1;
    let mut visible = vec![];
    let mut last_sent = 0;
    let mut flags = [false; 3];
    for (index, op) in ops(path).into_iter().enumerate() {
        let initial = index == 0;
        let fail = !initial && op == 5;
        wire.fail_tail.store(fail, Relaxed);
        wire.busy.store(matches!(op, 3 | 4), Relaxed);
        if initial || op <= 6 || op == 8 {
            if !initial {
                image = match op {
                    1 | 3 => 1,
                    2 | 4 => 2,
                    5 | 6 => {
                        if last_sent == 1 {
                            2
                        } else {
                            1
                        }
                    }
                    8 => image,
                    _ => unreachable!(),
                };
            }
            let f = capture(image, initial && op == 2, op == 8, index as u64 + 1);
            let result = tx.send_captured_frame(&f);
            assert_eq!(result.is_err(), fail, "{path} {result:?}");
        } else if op == 7 {
            tx.handle_feedback_ack(
                FeedbackAck {
                    flags: FeedbackFlags::REQUEST_KEYFRAME,
                    ..FeedbackAck::default()
                },
                100,
            );
        }
        let mut packets = wire.drain();
        let is_key = packets.first().is_some_and(|p| {
            decode_header(p)
                .unwrap()
                .flags
                .contains(PacketFlags::KEYFRAME)
        });
        if fail {
            assert_eq!(packets.len(), 1);
            last_sent = 0;
        }
        if op == 7 {
            last_sent = 0;
        }
        if !packets.is_empty() && !fail {
            last_sent = image;
        }
        if op == 6 {
            assert!(packets.len() > 1);
            packets.pop();
        }
        let sent = !packets.is_empty();
        let output = deliver(&mut rx, &peer, packets);
        flags = [sent, is_key, output.is_some()];
        if let Some(bytes) = output {
            visible = bytes;
        }
    }
    assert_eq!(image, source, "{path}");
    assert_eq!(flags, [emit != 0, key != 0, publish != 0], "{path}");
    assert!(
        visible == pixels(screen),
        "wrong displayed pixels after {path}"
    );
    assert_eq!(tx.has_pending_keyframe(), base == 0, "{path}");
    assert_eq!(tx.hybrid_prev_stale, gpu != 0, "{path}");
    assert_eq!(tx.has_deferred_capture(), retry != 0, "{path}");
    if gpu == 0 && base != 0 {
        let bgra = pixels(base);
        let view = HybridFrameView::new(&bgra, 64, 64, HybridPixelFormat::Bgra8).unwrap();
        assert!(
            tx.hybrid.as_ref().unwrap().is_frame_identical_to_prev(view),
            "wrong sender base after {path}"
        );
    }
}

#[test]
fn repeated_wan_repairs_wait_for_one_rtt_and_retry_on_idle() {
    let wire = Wire::new();
    let cfg = config(StreamMode::HybridAdaptive);
    let mut tx = UspSender::with_transport(cfg, wire.clone(), None, None).unwrap();
    let ack = FeedbackAck {
        flags: FeedbackFlags::REQUEST_KEYFRAME,
        ..FeedbackAck::default()
    };
    assert!(
        tx.send_captured_frame(&capture(1, false, false, 1))
            .unwrap()
            .is_keyframe
    );
    tx.handle_feedback_ack(ack, 1);
    assert!(
        tx.send_captured_frame(&capture(2, false, true, 2))
            .unwrap()
            .is_keyframe
    );
    assert!(tx.repair_retry_us > 0);
    wire.drain();
    tx.repair_retry_us = u64::MAX;
    for n in 3..6 {
        tx.handle_feedback_ack(ack, n);
        assert!(
            tx.send_captured_frame(&capture(2, false, true, n))
                .unwrap()
                .is_idle
        );
        assert!(tx.has_pending_keyframe() && tx.has_deferred_capture());
        assert_eq!(tx.repair_retry_us, u64::MAX);
        assert!(wire.drain().is_empty());
    }
    tx.repair_retry_us = 0;
    assert!(
        tx.send_captured_frame(&capture(2, false, true, 6))
            .unwrap()
            .is_keyframe
    );
    assert!(!tx.has_pending_keyframe());
    tx.repair_retry_us = u64::MAX;
    tx.request_keyframe();
    assert!(
        tx.send_captured_frame(&capture(2, false, true, 7))
            .unwrap()
            .is_keyframe
    );
}

#[test]
fn deferred_cpu_capture_precedes_settle_with_default_routing() {
    let wire = Wire::new();
    let encoder =
        SyntheticVideoEncoder::new(EncodeConfig::low_latency(64, 64, 60, VideoCodec::Hevc))
            .unwrap();
    let mut cfg = SenderConfig::new(64, 64, 60, StreamMode::HybridAdaptive);
    cfg.cc.profile = LinkProfile::WanRelay;
    cfg.max_fec_parity_m = 0;
    let mut tx =
        UspSender::with_transport(cfg, wire.clone(), None, Some(Box::new(encoder))).unwrap();
    let (mut rx, peer) = receiver();
    tx.send_captured_frame(&capture(1, true, false, 1)).unwrap();
    assert_eq!(deliver(&mut rx, &peer, wire.drain()), Some(pixels(1)));
    assert!(tx.has_pending_settle());
    wire.busy.store(true, Relaxed);
    let mut last = capture(2, false, false, 2);
    assert!(tx.send_captured_frame(&last).unwrap().is_idle);
    wire.busy.store(false, Relaxed);
    assert!(tx.tick_pending_settle(&last).unwrap().is_none());
    assert!(tx.has_deferred_capture());
    assert!(wire.drain().is_empty());
    last.is_idle = true;
    assert!(tx.send_captured_frame(&last).unwrap().is_keyframe);
    assert_eq!(deliver(&mut rx, &peer, wire.drain()), Some(pixels(2)));
    assert!(!tx.has_deferred_capture());
}

#[test]
fn gpu_to_cpu_must_not_diff_against_the_new_capture() {
    hybrid([22, 2, 2, 2, 0, 0, 1, 1, 1]);
}
#[test]
fn gpu_to_cpu_deferral_does_not_install_unsent_pixels() {
    hybrid([24, 2, 1, 1, 1, 1, 0, 0, 0]);
}
#[test]
fn idle_after_backpressure_retries_the_final_change() {
    hybrid([12398, 1, 1, 1, 0, 0, 1, 0, 1]);
}
#[test]
fn a_partial_send_forces_a_clean_retry() {
    hybrid([158, 2, 2, 2, 0, 0, 1, 1, 1]);
}
#[test]
fn gap_freezes_the_last_image_until_feedback_and_repair() {
    hybrid([161, 1, 1, 1, 0, 0, 1, 0, 0]);
    hybrid([16178, 1, 1, 1, 0, 0, 1, 1, 1]);
}

// The input frame_id selects an encoder outcome. In particular, force_keyframe
// is a request, so the mock may still return a queued P-frame.
#[derive(Debug)]
struct Encoder {
    config: EncodeConfig,
    clean: bool,
    force: bool,
}

impl Encoder {
    fn new() -> Self {
        Self {
            config: EncodeConfig::low_latency(64, 64, 60, VideoCodec::Hevc),
            clean: false,
            force: false,
        }
    }
}

impl HardwareVideoEncoder for Encoder {
    fn config(&self) -> &EncodeConfig {
        &self.config
    }
    fn is_hardware_accelerated(&self) -> bool {
        false
    }
    fn set_bitrate(&mut self, _: u32) -> HwResult<()> {
        Ok(())
    }
    fn force_keyframe(&mut self) {
        self.force = true;
    }
    fn last_encode_dropped_cleanly(&self) -> bool {
        self.clean
    }
    fn flush(&mut self) -> HwResult<Vec<EncodedSlice>> {
        Ok(vec![])
    }
    fn encode_frame(&mut self, frame: &CapturedFrame) -> HwResult<Vec<EncodedSlice>> {
        let op = frame.frame_id;
        // Opcodes 1..9 inject the exact VideoCommit output. 10 obeys the
        // real LTR/IDR directive, 11 skips only a clean non-recovery P.
        let forced = std::mem::take(&mut self.force);
        self.clean = op == 11 && !forced;
        match op {
            3 | 11 => return Ok(vec![]),
            4 => return Err(HwError::Codec("injected encode error".into())),
            _ => {}
        }
        Ok(vec![EncodedSlice {
            frame_id: op,
            slice_id: 0,
            slice_count: 1,
            codec: VideoCodec::Hevc,
            format: BitstreamFormat::AnnexB,
            is_keyframe: matches!(op, 1 | 5 | 9) || (op == 10 && forced),
            is_ltr: false,
            capture_ts_us: op,
            encode_done_ts_us: op,
            encode_latency_us: 0,
            payload: if op == 9 { vec![] } else { vec![7; 2000] },
            parameter_sets: None,
        }])
    }
}

fn video(
    [
        path,
        pending,
        notify,
        sent,
        partial,
        key,
        started,
        completed,
    ]: [u32; 8],
    external: bool,
    split: bool,
) {
    let wire = Wire::new();
    let mut cfg = config(if external {
        StreamMode::UltraLowLatencyVideo
    } else {
        StreamMode::HybridAdaptive
    });
    cfg.external_video_encoder = external;
    if split {
        cfg.max_fec_data_k = 1;
    }
    let enc = Encoder::new();
    let mut tx = UspSender::with_transport(
        cfg,
        wire.clone(),
        None,
        if external { None } else { Some(Box::new(enc)) },
    )
    .unwrap();
    tx.next_frame_id = MAX_FRAME_ID;
    let mut before = 0;
    let mut count = 0;
    let mut taken = false;
    let mut packets = vec![];
    let mut flags = false;
    for op in ops(path) {
        before = tx.next_frame_id;
        count = tx.video_frames_sent;
        taken = false;
        flags = false;
        wire.fail_tail.store(matches!(op, 5 | 6), Relaxed);
        match op {
            7 => tx.request_keyframe(),
            8 => taken = tx.take_keyframe_request(),
            _ => {
                let result = if external {
                    tx.send_preencoded_video_frame(
                        VideoCodec::Hevc,
                        if op == 9 { &[] } else { &[7; 2000] },
                        matches!(op, 1 | 5 | 9),
                        op,
                    )
                } else {
                    tx.send_captured_frame(&capture(1, true, false, op.into()))
                };
                assert_eq!(result.is_err(), matches!(op, 4..=6), "{path} {result:?}");
                if let Ok(report) = result {
                    flags = report.is_keyframe;
                    if report.packets_sent == 0 {
                        assert!(
                            report.frame_id.is_none(),
                            "unemitted ID in {path}: {report:?}"
                        );
                    }
                }
            }
        }
        packets = wire.drain();
    }
    assert_eq!(
        tx.has_pending_keyframe(),
        pending != 0,
        "keyframe obligation {path}"
    );
    assert_eq!(taken, notify != 0, "notification {path}");
    assert_eq!(packets.len(), (2 * sent + partial) as usize, "wire {path}");
    assert_eq!(flags, key != 0, "key bit {path}");
    assert_eq!(
        tx.video_frames_sent,
        count + u64::from(sent),
        "stats {path}"
    );
    assert_eq!(
        tx.ltr.stats().frames_encoded,
        tx.video_frames_sent,
        "unsent LTR {path}"
    );
    let blocks = if split { 2 } else { 1 };
    assert_eq!(
        tx.next_frame_id,
        frame_id_wrapping_add(before, blocks * (sent + partial)),
        "reservation {path}"
    );
    let consumed = frame_id_wrapping_sub(tx.next_frame_id, MAX_FRAME_ID);
    assert_eq!((consumed / blocks) % 3, started, "started {path}");
    assert_eq!(
        tx.video_frames_sent % 3,
        u64::from(completed),
        "completed {path}"
    );
    for (i, p) in packets.iter().enumerate() {
        let h = decode_header(p).unwrap();
        assert_eq!(
            h.frame_id,
            frame_id_wrapping_add(before, if split { i as u32 } else { 0 })
        );
        if sent != 0 {
            assert_eq!(h.flags.contains(PacketFlags::KEYFRAME), key != 0);
        }
    }
}

#[test]
fn desktop_repair_cannot_restore_a_broken_video_chain() {
    let wire = Wire::new();
    let enc = Encoder::new();
    let mut cfg = SenderConfig::new(64, 64, 60, StreamMode::HybridAdaptive);
    cfg.max_fec_parity_m = 0;
    let mut tx = UspSender::with_transport(cfg, wire.clone(), None, Some(Box::new(enc))).unwrap();
    tx.send_captured_frame(&capture(1, true, false, 1)).unwrap();
    wire.drain();
    wire.fail_tail.store(true, Relaxed);
    assert!(tx.send_captured_frame(&capture(2, true, false, 6)).is_err());
    assert_eq!(wire.drain().len(), 1);
    wire.fail_tail.store(false, Relaxed);
    let desktop = tx
        .send_captured_frame(&capture(2, false, false, 7))
        .unwrap();
    assert!(desktop.is_keyframe && desktop.damage_tile_count > 0);
    wire.drain();
    assert!(!tx.has_pending_keyframe());
    // The desktop was repaired, but the encoder's queued P-frame still
    // depends on the incomplete video access unit.
    let queued = tx.send_captured_frame(&capture(1, true, false, 2)).unwrap();
    assert_eq!(queued.packets_sent, 0);
    assert!(wire.drain().is_empty());
    assert!(tx.has_pending_keyframe());
    assert!(
        tx.send_captured_frame(&capture(1, true, false, 1))
            .unwrap()
            .is_keyframe
    );
    assert!(!tx.has_pending_keyframe());
}

#[test]
fn empty_encoder_output_cannot_reserve_a_wire_id() {
    video([3, 1, 0, 0, 0, 0, 0, 0], false, false);
}
#[test]
fn empty_slice_is_not_a_keyframe() {
    video([9, 1, 0, 0, 0, 0, 0, 0], false, false);
}
#[test]
fn a_p_frame_cannot_discharge_an_idr_request() {
    video([2, 1, 0, 0, 0, 0, 0, 0], false, false);
}
#[test]
fn partial_idr_must_be_retried() {
    video([5, 1, 0, 0, 1, 0, 1, 0], true, true);
}
#[test]
fn partial_p_frame_invalidates_reference_chain() {
    video([16, 1, 0, 0, 1, 0, 2, 1], false, true);
}
#[test]
fn encoder_failure_after_a_clean_frame_needs_recovery() {
    video([14, 1, 0, 0, 0, 0, 1, 1], false, false);
}
#[test]
fn reading_the_external_request_is_not_a_commit() {
    video([8, 1, 1, 0, 0, 0, 0, 0], true, false);
}

#[test]
fn a_queued_delta_after_a_failed_prefix_waits_for_a_fresh_idr() {
    for external in [false, true] {
        for split in [false, true] {
            video([1682, 1, 0, 0, 0, 0, 2, 1], external, split);
            video([16821, 0, 0, 1, 0, 1, 0, 2], external, split);
        }
    }
}

#[test]
#[ignore = "scripts/verify-usp.py supplies the TLC transition tables"]
fn tlc_sender_commit() {
    let dir = std::path::PathBuf::from(std::env::var_os("USP_SENDER_DIR").unwrap());
    for model in ["HybridCommit", "VideoCommit"] {
        let table = std::fs::read_to_string(dir.join(format!("{model}.txt"))).unwrap();
        for row in table.lines() {
            let fields: Vec<u32> = row.split(',').map(|v| v.parse().unwrap()).collect();
            if model == "HybridCommit" {
                hybrid(fields.try_into().unwrap());
            } else {
                let row = fields.try_into().unwrap();
                for split in [false, true] {
                    video(row, false, split);
                    if !ops(row[0]).iter().any(|op| matches!(op, 3 | 4)) {
                        video(row, true, split);
                    }
                }
            }
        }
        println!("Checked {} TLC cases for {model}", table.lines().count());
    }
}

use crate::replay;

#[test]
#[ignore = "scripts/verify-usp.py supplies the TLC table"]
fn tlc_encoder_recovery() {
    replay::check("EncoderRecovery", |[path, idr, sent, key, skipped]| {
        let wire = Wire::new();
        let mut tx = UspSender::with_transport(
            config(StreamMode::UltraLowLatencyVideo),
            wire.clone(),
            None,
            Some(Box::new(Encoder::new())),
        )
        .unwrap();
        let mut last = (false, false);
        // The viewer has a complete canvas, and the capture changes one corner.
        tx.video_regions.tiles_sent();
        let mut partial = true;
        for op in path.to_string().bytes() {
            last = (false, false);
            let before = tx.video_frames_sent;
            let keys_before = tx.stats().video_keyframes_sent;
            let skips_before = tx.stats().clean_encoder_skips;
            match op {
                b'4' => tx.request_keyframe(),
                b'5' => (),
                _ => {
                    let outcome = match op {
                        b'1' => 10,
                        b'2' => 11,
                        b'3' => 3,
                        _ => unreachable!(),
                    };
                    let report = tx
                        .send_captured_frame(&capture(1, true, false, outcome))
                        .unwrap();
                    last = (report.packets_sent > 0, report.is_keyframe);
                    assert_eq!(last.0, !wire.drain().is_empty());
                }
            }
            assert_eq!(tx.video_frames_sent, before + u64::from(last.0));
            // This mode always sends the whole screen, so only a recovery matters here.
            assert!(!tx.active_hybrid_roi_sent);
            partial &= !matches!(op, b'3' | b'4');
            tx.video_regions
                .set_exact([unbezel_stream_hybrid::tile::Rect::new(0, 0, 8, 8)].into_iter());
            assert_eq!(
                !tx.video_regions.plan(128, 64, 16).is_empty(),
                partial,
                "only a failed encode or a request ends partial video at {path}"
            );
            let stats = tx.stats();
            assert_eq!(
                stats.video_keyframes_sent,
                keys_before + u64::from(last.0 && last.1),
                "only a committed IDR counts at {path}"
            );
            assert_eq!(stats.desktop_keyframes_sent, 0);
            assert_eq!(
                stats.clean_encoder_skips,
                skips_before + u64::from(op == b'2')
            );
            assert_eq!(tx.video_frames_sent, tx.ltr.stats().frames_encoded);
        }
        assert_eq!(tx.has_pending_keyframe(), idr != 0, "recovery {path}");
        assert_eq!(last, (sent != 0, key != 0), "encoder {path}");
        if skipped != 0 {
            assert!(tx.has_deferred_capture());
        }
        // Remove faults and require a usable inter frame within at most two captures.
        for _ in 0..2 {
            let report = tx
                .send_captured_frame(&capture(1, true, false, 10))
                .unwrap();
            assert!(report.packets_sent > 0 && !wire.drain().is_empty());
            last.1 = report.is_keyframe;
        }
        assert!(!last.1 && !tx.has_pending_keyframe() && !tx.has_deferred_capture());
    });
}

// One packet per feedback interval. Alternate urgent ACKs and media ACKs across
// both sequence and timestamp wrap. The production sender drives its own pacer.
#[test]
#[ignore = "scripts/verify-usp.py supplies the TLC table"]
fn tlc_congestion_loop() {
    replay::check("CongestionLoop", |[path, rate, pacing, _, wan]| {
        let wire = Wire::new();
        let pacer = Arc::new(MicrosecondPacer::new(4_000_000, 4000));
        let mut cfg = config(StreamMode::HybridAdaptive);
        cfg.cc.min_bitrate_bps = 2_000_000;
        cfg.cc.initial_bitrate_bps = 3_200_000;
        cfg.cc.max_bitrate_bps = 3_200_000;
        cfg.cc.probe_gain_per_sec = 0.0;
        cfg.cc.overuse_beta = 0.5;
        cfg.cc.control_interval_us = 250_000;
        let mut sender =
            UspSender::with_transport(cfg, wire.clone(), Some(pacer.clone()), None).unwrap();
        let mut local_ewma = 0.0;
        for (step, op) in path.to_string().bytes().enumerate() {
            if op == b'5' {
                continue;
            }
            let seq = u16::MAX.wrapping_add(2 * step as u16);
            let tx = (1u64 << 32) - 50_000 + step as u64 * 500_000;
            let capture = (tx - 2000) as u32;
            let wait = if matches!(op, b'2' | b'4') {
                120_000
            } else {
                0
            };
            let network = if matches!(op, b'3' | b'4') {
                100_000u32
            } else {
                0
            };
            local_ewma += 0.30 * (f64::from(wait) - local_ewma);
            wire.wait.store(wait, Relaxed);
            sender.twcc.record_send(seq, capture, tx);
            let raw = local_ewma.round() as i32 + i32::try_from(network).unwrap();
            sender.handle_feedback_ack(
                FeedbackAck {
                    highest_packet_seq: seq.wrapping_add((step % 2) as u16),
                    echo_capture_ts_us: capture,
                    sack_bitmap: u64::MAX,
                    owd_gradient_us: raw,
                    flags: if raw > 30_000 {
                        FeedbackFlags::CONGESTION_WARNING
                    } else {
                        FeedbackFlags::NONE
                    },
                    ..FeedbackAck::default()
                },
                tx + u64::from(wait) + 12_000 + u64::from(network),
            );
            assert_eq!(sender.last_twcc_rtt_us(), Some(12_000 + u64::from(network)));
            assert!(
                sender.last_cal_owd_us.abs_diff(network) <= 1,
                "calibration {path}"
            );
        }
        // A sustained local backlog may constrain source production. The
        // path rate, drain rate and TWCC state must remain network-derived.
        let target = rate * 1000;
        let budget = &mut sender.media_budget;
        let steady = |delivered_bps| crate::path_budget::PathSample {
            delivered_bps,
            overfed: false,
            queue_us: 0,
        };
        let now = 1_u64 << 34;
        budget.begin_capture(30);
        budget.observe(now, steady(2_100_000), target, 2_000_000);
        assert_eq!(budget.apply(target), target);
        budget.begin_capture(30);
        budget.observe(now + 250_000, steady(2_100_000), target, 2_000_000);
        let limited = budget.apply(target);
        assert!((2_000_000..=target).contains(&limited));
        if target > 2_800_000 {
            assert!(limited < target, "sustained backlog {path}");
        }
        budget.begin_capture(0);
        budget.observe(now + 1_500_000, steady(target), target, 2_000_000);
        assert_eq!(budget.apply(target), target);
        assert_eq!(sender.cc.target_bitrate_bps(), rate * 1000, "rate {path}");
        assert_eq!(pacer.target_bps(), pacing * 1000, "pacer {path}");
        if path % 10 != 5 {
            assert_eq!(
                sender.cc.snapshot().state == unbezel_stream_core::BandwidthState::Overusing,
                wan != 0,
                "overuse {path}"
            );
        }
        local_link_replay(path);
    });
}

/// The same trace on an unpaced local link. Delay inside the viewer, which its one-way delay and
/// warning include, must not lower the rate. Packets waiting on the path must.
fn local_link_replay(path: u64) {
    let wire = Wire::new();
    let mut cfg = config(StreamMode::HybridAdaptive);
    cfg.cc.profile = unbezel_stream_core::LinkProfile::Auto;
    cfg.cc.min_bitrate_bps = 2_000_000;
    cfg.cc.initial_bitrate_bps = 3_200_000;
    cfg.cc.max_bitrate_bps = 6_400_000;
    let mut sender = UspSender::with_transport(cfg, wire, None, None).unwrap();
    let (mut now, mut seq) = (1_u64 << 33, 0_u16);
    let mut step = |sender: &mut UspSender, viewer_us: i32, path_us: u64, load_pct: u64| {
        for _ in 0..12 {
            let bytes = sender.cc.target_bitrate_bps() / 8 / 20 * load_pct / 100;
            sender.delivery.record(seq, 4, bytes as usize, now);
            sender.handle_feedback_ack(
                FeedbackAck {
                    highest_packet_seq: seq.wrapping_add(3),
                    echo_capture_ts_us: now as u32,
                    sack_bitmap: u64::MAX,
                    owd_gradient_us: viewer_us,
                    recv_rate_kbps: 1_000,
                    flags: if viewer_us > 0 {
                        FeedbackFlags::CONGESTION_WARNING
                    } else {
                        FeedbackFlags::NONE
                    },
                    ..FeedbackAck::default()
                },
                now + 1_000 + path_us,
            );
            seq = seq.wrapping_add(4);
            now += 50_000;
        }
        sender.cc.target_bitrate_bps()
    };
    step(&mut sender, 0, 0, 95);
    for op in path.to_string().bytes() {
        let before = sender.cc.target_bitrate_bps();
        let (viewer, waiting) = match op {
            b'2' => (120_000, 0),
            b'3' => (0, 100_000),
            b'4' => (120_000, 100_000),
            _ => (0, 0),
        };
        let after = step(&mut sender, viewer, waiting, 95);
        if waiting == 0 {
            assert!(after >= before, "local {path}: {before} fell to {after}");
        } else {
            assert!(
                after < before || after == 2_000_000,
                "local {path}: {before} stayed at {after}"
            );
        }
    }
    // Light traffic is enough to recover, even while the viewer is busy.
    for _ in 0..4 {
        step(&mut sender, 120_000, 0, 20);
    }
    assert!(
        sender.cc.target_bitrate_bps() >= 3_200_000,
        "local {path} stuck"
    );
}

#[test]
fn bandwidth_step_and_vbv_skips_recover_without_keyframe_spiral() {
    let wire = Wire::new();
    let pacer = Arc::new(MicrosecondPacer::new(15_000_000, 4000));
    let mut cfg = config(StreamMode::UltraLowLatencyVideo);
    cfg.cc.min_bitrate_bps = 2_000_000;
    cfg.cc.initial_bitrate_bps = 12_000_000;
    cfg.cc.max_bitrate_bps = 32_000_000;
    let mut tx = UspSender::with_transport(
        cfg,
        wire.clone(),
        Some(pacer.clone()),
        Some(Box::new(Encoder::new())),
    )
    .unwrap();
    let mut keys = 0;
    let mut floor = u64::MAX;
    let mut recovery_ms = None;
    for tick in 0..40u32 {
        // Five seconds of persistent WAN backlog, then 15 seconds of headroom.
        let blocked = tick < 10;
        let ts = 1_000_000 + tick * 500_000;
        tx.handle_feedback_ack(
            FeedbackAck {
                echo_capture_ts_us: ts,
                highest_packet_seq: tick as u16,
                recv_rate_kbps: if blocked { 2250 } else { 24_000 },
                owd_gradient_us: if blocked { 120_000 } else { 0 },
                flags: if blocked {
                    FeedbackFlags::CONGESTION_WARNING
                } else {
                    FeedbackFlags::NONE
                },
                ..FeedbackAck::default()
            },
            u64::from(ts) + 12_000,
        );
        let rate = tx.cc.target_bitrate_bps();
        floor = floor.min(rate);
        assert_eq!(pacer.target_bps(), rate * 125 / 100);
        if !blocked && rate >= 8_000_000 {
            recovery_ms.get_or_insert((tick - 9) * 500);
        }
        let mut frames = 0;
        for i in 0..30 {
            let skip = blocked && i % 3 == 1;
            let report = tx
                .send_captured_frame(&capture(1, true, false, if skip { 11 } else { 10 }))
                .unwrap();
            frames += u32::from(report.packets_sent > 0);
            keys += u32::from(report.is_keyframe);
            wire.drain();
        }
        assert!(frames >= 20, "below 40 logical fps at {tick}");
    }
    assert_eq!(keys, 1);
    assert!(
        floor <= 2_100_000 && recovery_ms.is_some_and(|t| t <= 10_000),
        "floor={floor} recovery={recovery_ms:?}"
    );
    println!("WAN floor={floor} bps, recovery to 8 Mbps={recovery_ms:?} ms, IDRs={keys}");
}
