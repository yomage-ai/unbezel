//! Large changes go out as video. The rest of the screen must stay lossless, and nothing the
//! viewer shows may lag behind the frame it belongs to, whatever gets skipped or lost.
use super::{commit::Wire, *};
use crate::{ReceivedFrame, ReceiverConfig, UspReceiver};
use std::time::Duration;
use unbezel_stream_hw::{
    DecodeConfig, DirtyRect, EncodeConfig, FrameSurface, SyntheticVideoDecoder,
    SyntheticVideoEncoder, VideoCodec,
};

use unbezel_stream_transport::QuicDatagramBackend;

const W: u32 = 768;
const H: u32 = 512;

struct Rng(u32);
impl Rng {
    fn below(&mut self, n: u32) -> u32 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 17;
        self.0 ^= self.0 << 5;
        self.0 % n
    }
}

struct Link {
    tx: UspSender,
    wire: Arc<Wire>,
    rx: UspReceiver,
    peer: InMemoryQuicDatagramPair,
    screen: Vec<u8>,
    sent: std::collections::HashMap<u32, Vec<u8>>,
    ts: u64,
    rng: Rng,
}

/// What one frame looked like at the viewer.
struct Shown {
    fid: u32,
    pixels: Vec<u8>,
    /// Cells of the tile grid that showed video.
    video_cells: usize,
}

impl Link {
    fn new(seed: u32) -> Self {
        let wire = Wire::new();
        let mut cfg = SenderConfig::new(W, H, 60, StreamMode::HybridAdaptive);
        cfg.cc.profile = LinkProfile::WanRelay;
        cfg.max_fec_parity_m = 0;
        cfg.hybrid.classifier.settle_delay_frames = 2;
        cfg.hybrid.classifier.max_settle_bytes_per_frame = 16 * 1024;
        let codec = EncodeConfig::low_latency(W, H, 60, VideoCodec::Hevc);
        let tx = UspSender::with_transport(
            cfg,
            wire.clone(),
            None,
            Some(Box::new(SyntheticVideoEncoder::new(codec).unwrap())),
        )
        .unwrap();
        let (client, peer) = InMemoryQuicDatagramPair::connected(4096, 1500);
        let transport = QuicDatagramFallback::new(client, QuicDatagramConfig::default(), None);
        let mut cfg = ReceiverConfig::new(W, H, 60, StreamMode::HybridAdaptive);
        cfg.max_symbol_bytes = 1500;
        let dec = DecodeConfig::low_latency(W, H, VideoCodec::Hevc);
        let dec = Box::new(SyntheticVideoDecoder::new(dec).unwrap());
        Self {
            tx,
            wire,
            rx: UspReceiver::with_transport(cfg, Arc::new(transport), Some(dec)).unwrap(),
            peer,
            screen: [0x40, 0x50, 0x60, 255].repeat((W * H) as usize),
            sent: std::collections::HashMap::new(),
            ts: 0,
            rng: Rng(seed),
        }
    }

    /// Fills `r` with noise that tiles cannot carry within one frame's budget.
    fn draw(&mut self, r: DirtyRect) {
        for y in r.y..r.y + r.height {
            for x in r.x..r.x + r.width {
                let at = ((y * W + x) * 4) as usize;
                let px = self.rng.below(u32::MAX).to_le_bytes();
                self.screen[at..at + 3].copy_from_slice(&px[..3]);
            }
        }
    }

    fn capture(&mut self, dirty: Vec<DirtyRect>, gpu: bool) -> CapturedFrame {
        self.ts += 16_667;
        let bgra = self.screen.clone();
        let surface: Arc<dyn FrameSurface> = if gpu {
            Arc::new(MockGpuSurface {
                width: W,
                height: H,
                bgra,
                read_calls: Arc::default(),
            })
        } else {
            Arc::new(CpuFrameSurface::from_bgra(W, H, bgra).unwrap())
        };
        CapturedFrame {
            frame_id: self.ts,
            capture_ts_us: self.ts,
            width: W,
            height: H,
            pixel_format: HwPixelFormat::Bgra8,
            is_idle: dirty.is_empty(),
            dirty_rects: dirty,
            move_rects: vec![],
            surface,
        }
    }

    /// Submits a frame and returns what the viewer ends up with. `lost` drops region messages.
    /// A capture may take two wire frames, tiles first and then video for the rest.
    fn send(&mut self, frame: &CapturedFrame, mut lost: impl FnMut() -> bool) -> Option<Shown> {
        let first = self.tx.next_frame_id;
        self.tx.send_captured_frame(frame).unwrap();
        for fid in first..self.tx.next_frame_id {
            self.sent.insert(fid, self.screen.clone());
        }
        let mut shown = None;
        for packet in self.wire.drain() {
            let control = decode_header(&packet).unwrap().packet_type == PacketType::ControlSync;
            if control && lost() {
                continue;
            }
            self.peer.send_datagram(packet.into()).unwrap();
            while let Some(event) = self.rx.poll_frame(Duration::ZERO).unwrap() {
                shown = self.present(event).or(shown);
            }
        }
        shown
    }

    fn present(&self, event: ReceivedFrame) -> Option<Shown> {
        let canvas = self.rx.compositor().unwrap().framebuffer();
        match event {
            ReceivedFrame::Desktop { frame_id, .. } => Some(Shown {
                fid: frame_id,
                pixels: canvas.to_vec(),
                video_cells: 0,
            }),
            ReceivedFrame::Video {
                frame_id, decoded, ..
            } => {
                let mut pixels = vec![0; canvas.len()];
                decoded.surface.read_bgra_into(&mut pixels).unwrap();
                let (cols, rows) = (W.div_ceil(64), H.div_ceil(64));
                let mut video_cells = (cols * rows) as usize;
                if let Some((mask, cols, _, size)) = self.rx.hybrid_roi_mask() {
                    video_cells = mask.iter().filter(|m| **m != 0).count();
                    for y in 0..H {
                        for x in 0..W {
                            if mask[(y / size * cols + x / size) as usize] == 0 {
                                let at = ((y * W + x) * 4) as usize;
                                pixels[at..at + 4].copy_from_slice(&canvas[at..at + 4]);
                            }
                        }
                    }
                }
                Some(Shown {
                    fid: frame_id,
                    pixels,
                    video_cells,
                })
            }
            _ => None,
        }
    }

    fn start(seed: u32) -> Self {
        let mut link = Self::new(seed);
        let first = link.capture(vec![DirtyRect::new(0, 0, W, H)], false);
        assert!(link.send(&first, || false).is_some());
        link
    }
}

/// A scrolling window used to turn the whole desktop blurry.
#[test]
fn only_the_changed_window_turns_into_video() {
    let window = DirtyRect::new(140, 130, 300, 200);
    // 128..512 by 128..384 in 64-pixel cells.
    let window_cells = 6 * 4;
    for gpu in [false, true] {
        let mut link = Link::start(7);
        let mut video_frames = 0;
        for _ in 0..30 {
            link.draw(window);
            let frame = link.capture(vec![window], gpu);
            if let Some(shown) = link.send(&frame, || false) {
                assert!(shown.video_cells <= window_cells, "{}", shown.video_cells);
                assert!(shown.pixels == link.sent[&shown.fid], "stale, gpu={gpu}");
                video_frames += usize::from(shown.video_cells > 0);
            }
        }
        assert!(video_frames >= 20, "the change never needed video");

        // Everything sharpens again, the blurred window first.
        let mut batches = vec![];
        let still = link.capture(vec![], gpu);
        for _ in 0..400 {
            let before = link.tx.hybrid.as_ref().unwrap().has_pending_settle();
            if !before {
                break;
            }
            batches.extend(link.send(&still, || false));
        }
        assert!(!link.tx.hybrid.as_ref().unwrap().has_pending_settle());
        assert!(batches.last().unwrap().pixels == link.screen);
    }
}

/// Exact codec, random traffic: every presented pixel belongs to the presented frame.
#[test]
fn partial_video_never_shows_old_pixels() {
    for seed in 1..=24u32 {
        let mut link = Link::start(seed.wrapping_mul(0x9E37_79B9));
        let gpu = seed % 2 == 0;
        let mut partial = 0;
        for step in 0..70 {
            let mut dirty = vec![];
            for _ in 0..link.rng.below(4) {
                let large = link.rng.below(3) == 0;
                let max = if large { 300 } else { 24 };
                let (w, h) = (1 + link.rng.below(max), 1 + link.rng.below(max));
                let rect = DirtyRect::new(link.rng.below(W - w), link.rng.below(H - h), w, h);
                link.draw(rect);
                dirty.push(rect);
            }
            let frame = link.capture(dirty, gpu);
            if link.rng.below(6) == 0 && !frame.is_idle {
                link.tx.on_capture_skipped(&frame);
                continue;
            }
            link.wire
                .busy
                .store(link.rng.below(8) == 0, std::sync::atomic::Ordering::Relaxed);
            let mut loss = Rng(link.rng.below(u32::MAX) | 1);
            let lossy = seed % 3 == 0;
            if let Some(shown) = link.send(&frame, || lossy && loss.below(3) == 0) {
                assert!(
                    shown.pixels == link.sent[&shown.fid],
                    "old pixels: seed {seed}, step {step}, frame {}, {} video cells",
                    shown.fid,
                    shown.video_cells
                );
                partial += usize::from((1..96).contains(&shown.video_cells));
            }
        }
        assert!(partial > 0, "seed {seed} never sent a partial video frame");
    }
}
