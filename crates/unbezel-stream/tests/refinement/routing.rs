//! A region classifier selects video, but the encoder and decoder operate
//! on the entire surface. Inject a visible color error in both halves.
use super::*;
use std::{sync::Arc, time::Duration};
use unbezel_stream::{
    ReceivedFrame, ReceiverConfig, SenderConfig, StreamMode, UspReceiver, UspSender,
};
use unbezel_stream_hw::{
    CapturedFrame, CpuFrameSurface, DecodeConfig, EncodeConfig, EncodedSlice, HardwareVideoEncoder,
    HwResult, SyntheticVideoDecoder, SyntheticVideoEncoder, VideoCodec,
};
use unbezel_stream_transport::{
    InMemoryQuicDatagramPair, QuicDatagramConfig, QuicDatagramFallback,
};

#[derive(Debug)]
struct Lossy(SyntheticVideoEncoder);

impl HardwareVideoEncoder for Lossy {
    fn config(&self) -> &EncodeConfig {
        self.0.config()
    }
    fn is_hardware_accelerated(&self) -> bool {
        false
    }
    fn set_bitrate(&mut self, bps: u32) -> HwResult<()> {
        self.0.set_bitrate(bps)
    }
    fn force_keyframe(&mut self) {
        self.0.force_keyframe();
    }
    fn flush(&mut self) -> HwResult<Vec<EncodedSlice>> {
        self.0.flush()
    }
    fn encode_frame(&mut self, frame: &CapturedFrame) -> HwResult<Vec<EncodedSlice>> {
        let mut pixels = vec![0; ROW * HEIGHT as usize];
        frame.surface.read_bgra_into(&mut pixels)?;
        for px in pixels.as_chunks_mut::<4>().0 {
            px[0] ^= 1;
        }
        let mut lossy = frame.clone();
        lossy.surface = Arc::new(CpuFrameSurface::from_bgra(WIDTH, HEIGHT, pixels)?);
        self.0.encode_frame(&lossy)
    }
}

pub(super) fn full_video([_, pending, lossy, _, _]: [u32; 5]) {
    let (a, b) = InMemoryQuicDatagramPair::connected(256, 1500);
    let link = |side| {
        Arc::new(QuicDatagramFallback::new(
            side,
            QuicDatagramConfig {
                pool_capacity: 128,
                pool_buf_size: 2048,
            },
            None,
        ))
    };
    let mode = StreamMode::HybridAdaptive;
    let mut cfg = SenderConfig::new(WIDTH, HEIGHT, 60, mode);
    cfg.hybrid = HybridConfig {
        tile_history_arena_bytes: cfg.hybrid.tile_history_arena_bytes,
        ..config()
    };
    cfg.hybrid.classifier.motion_streak_threshold = 1;
    cfg.max_fec_parity_m = 0;
    let enc = Lossy(
        SyntheticVideoEncoder::new(EncodeConfig::low_latency(
            WIDTH,
            HEIGHT,
            60,
            VideoCodec::Hevc,
        ))
        .unwrap(),
    );
    let mut tx = UspSender::with_transport(cfg, link(a), None, Some(Box::new(enc))).unwrap();
    let dec =
        SyntheticVideoDecoder::new(DecodeConfig::low_latency(WIDTH, HEIGHT, VideoCodec::Hevc))
            .unwrap();
    let mut rcfg = ReceiverConfig::new(WIDTH, HEIGHT, 60, mode);
    rcfg.reassembler_slots = 16;
    rcfg.max_symbol_bytes = 1500;
    let mut rx = UspReceiver::with_transport(rcfg, link(b), Some(Box::new(dec))).unwrap();
    let mut pixels = scene();
    let poll = |r: &mut UspReceiver| r.poll_frame(Duration::from_millis(50)).unwrap().unwrap();
    tx.send_desktop_frame(view(&pixels), &[], 1).unwrap();
    assert!(matches!(poll(&mut rx), ReceivedFrame::Desktop { .. }));
    // Motion is confined to the left tile. The right tile is unchanged.
    for row in pixels.as_chunks_mut::<ROW>().0 {
        for (x, px) in row[..ROW / 2].as_chunks_mut::<4>().0.iter_mut().enumerate() {
            px.copy_from_slice(&[x as u8 * 4, x as u8 * 2, 80, 255]);
        }
    }
    tx.send_desktop_frame(view(&pixels), &[], 2).unwrap();
    let ReceivedFrame::Video { decoded, .. } = poll(&mut rx) else {
        panic!("expected video")
    };
    let mut shown = vec![0; pixels.len()];
    decoded.surface.read_bgra_into(&mut shown).unwrap();
    assert_eq!(differences(&pixels, &shown), lossy);
    assert_eq!(tx.has_pending_settle(), pending != 0);
    for tick in 3..=6 {
        let rep = tx.send_desktop_frame(view(&pixels), &[], tick).unwrap();
        if !rep.is_idle {
            assert!(matches!(poll(&mut rx), ReceivedFrame::Desktop { .. }));
        }
    }
    assert_eq!(
        differences(&pixels, rx.compositor().unwrap().framebuffer()),
        0,
        "unrepaired tiles after whole-surface video"
    );
    assert!(!tx.has_pending_settle());
}

#[test]
fn regional_motion_must_repair_the_whole_encoded_surface() {
    full_video([8, 3, 3, 0, 0]);
}
