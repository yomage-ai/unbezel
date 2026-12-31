//! Quantify the *transition* from video to lossless desktop. All frames
//! contain the same source rows, so a moving brightness boundary is measurable.
use unbezel_stream_hybrid::{
    HybridConfig, HybridEncoder, apply_frame_plan,
    classifier::ClassifierConfig,
    compositor::Compositor,
    tile::{FrameView, PixelFormat, Rect},
};

const W: usize = 512;
const H: usize = 256;
const STRIDE: usize = W * 4;
const TEXT: usize = 384;

fn chart() -> Vec<u8> {
    const GREYS: [u8; 4] = [30, 64, 128, 200];
    const COLORS: [[u8; 3]; 2] = [[245, 78, 40], [60, 80, 220]];
    // Repeat a high-contrast H and I every 16 rows to expose stale glyph edges.
    let mut pixels = Vec::with_capacity(H * STRIDE);
    for y in 0..H {
        for x in 0..W {
            let rgb = match x {
                0..256 => [GREYS[x / 64]; 3],
                256..320 => COLORS[(x - 256) / 32],
                320..384 => [((x - 320) * 4) as u8; 3],
                _ => {
                    let (u, v) = (x % 16, y % 16);
                    let ink = (2..14).contains(&v)
                        && (matches!(u, 2 | 7 | 12) || (v == 7 && (2..=7).contains(&u)));
                    [if ink { 20 } else { 235 }; 3]
                }
            };
            pixels.extend(rgb);
            pixels.push(255);
        }
    }
    pixels
}

#[derive(Debug, Default)]
struct Quality {
    swatch: i32,
    row_step: i32,
    gradient_mae: u64,
    text_mae: u64,
    steps: usize,
}

fn measure(original: &[u8], shown: &[u8], q: &mut Quality) {
    let mut prev: Option<i32> = None;
    let mut gradient = 0;
    let mut text = 0;
    for (src, dst) in original
        .as_chunks::<STRIDE>()
        .0
        .iter()
        .zip(shown.as_chunks::<STRIDE>().0)
    {
        let mut sum = 0;
        for x in 0..W {
            for channel in 0..3 {
                let idx = 4 * x + channel;
                let delta = i32::from(dst[idx]) - i32::from(src[idx]);
                if x < 320 && (6..26).contains(&(x % 32)) {
                    q.swatch = q.swatch.max(delta.abs());
                    sum += delta;
                } else if (320..TEXT).contains(&x) {
                    gradient += u64::from(delta.unsigned_abs());
                } else if x >= TEXT {
                    text += u64::from(delta.unsigned_abs());
                }
            }
        }
        // Compare adjacent rows of *errors*, not adjacent source scanlines.
        if let Some(previous) = prev {
            q.row_step = q.row_step.max((sum - previous).abs().div_euclid(600));
        }
        prev = Some(sum);
    }
    q.gradient_mae = q.gradient_mae.max(gradient / (H * 64 * 3) as u64);
    q.text_mae = q.text_mae.max(text / (H * (W - TEXT) * 3) as u64);
}

fn refine(video: &[u8]) -> Quality {
    let original = chart();
    let (w, h) = (W as u32, H as u32);
    let format = PixelFormat::Bgra8;
    let mut tx = HybridEncoder::new(
        w,
        h,
        format,
        HybridConfig {
            classifier: ClassifierConfig {
                settle_delay_frames: 1,
                max_settle_tiles_per_frame: 4,
                ..Default::default()
            },
            ..Default::default()
        },
    )
    .unwrap();
    let mut rx = Compositor::new(w, h, format).unwrap();
    let frame = FrameView::new(&original, w, h, format).unwrap();
    apply_frame_plan(&mut rx, tx.encode_frame(frame, &[]).unwrap()).unwrap();
    tx.mark_video_fallback_for_settle();
    rx.apply_raw_rect(Rect::new(0, 0, w, h), video, STRIDE)
        .unwrap();
    let mut quality = Quality::default();
    measure(&original, rx.framebuffer(), &mut quality);
    for _ in 0..16 {
        if !tx.has_pending_settle() {
            break;
        }
        apply_frame_plan(&mut rx, tx.encode_frame(frame, &[]).unwrap()).unwrap();
        measure(&original, rx.framebuffer(), &mut quality);
        quality.steps += 1;
    }
    assert!(
        quality.steps >= 2 && !tx.has_pending_settle(),
        "{quality:?}"
    );
    assert_eq!(rx.pixel_diff_count(&original), 0);
    quality
}

impl Quality {
    fn passes(&self) -> bool {
        self.swatch <= 4 && self.row_step <= 3 && self.gradient_mae <= 4 && self.text_mae <= 8
    }
}

#[test]
fn scanline_gate_distinguishes_gamma_shift_from_quantization() {
    for shift in [1u8, 12] {
        let mut video = chart();
        for px in video.as_chunks_mut::<4>().0 {
            for c in &mut px[..3] {
                *c = c.saturating_sub(shift);
            }
        }
        let q = refine(&video);
        assert_eq!(q.row_step, i32::from(shift), "{q:?}");
        assert_eq!(q.passes(), shift == 1, "{q:?}");
    }
}

#[cfg(any(target_os = "macos", target_os = "windows"))]
#[test]
#[cfg_attr(
    target_os = "windows",
    ignore = "requires physical Windows hardware encoder and decoder"
)]
fn native_video_to_lossless_has_no_moving_color_boundary() {
    use std::{
        sync::Arc,
        time::{Duration, Instant},
    };
    use unbezel_stream_hw::{
        CapturedFrame, DecodeConfig, EncodeConfig, FrameSurface, VideoCodec,
        create_hardware_decoder, create_hardware_encoder,
    };
    let (w, h) = (W as u32, H as u32);
    let mut config = EncodeConfig::low_latency(w, h, 60, VideoCodec::H264);
    config.bitrate_bps = 12_000_000;
    let mut encoder = create_hardware_encoder(config).unwrap();
    let mut decoder =
        create_hardware_decoder(DecodeConfig::low_latency(w, h, VideoCodec::H264)).unwrap();
    #[cfg(target_os = "macos")]
    let surface: Arc<dyn FrameSurface> =
        Arc::new(unbezel_stream_hw::mac::MacSurface::from_bgra(w, h, &chart()).unwrap());
    #[cfg(target_os = "windows")]
    let surface: Arc<dyn FrameSurface> =
        Arc::new(unbezel_stream_hw::CpuFrameSurface::from_bgra(w, h, chart()).unwrap());
    let mut frame = CapturedFrame {
        frame_id: 1,
        capture_ts_us: 16667,
        width: w,
        height: h,
        pixel_format: surface.pixel_format(),
        dirty_rects: vec![],
        move_rects: vec![],
        surface,
        is_idle: false,
    };
    let mut output = None;
    for id in 1..=8 {
        frame.frame_id = id;
        frame.capture_ts_us = id * 16667;
        for slice in encoder.encode_frame(&frame).unwrap() {
            if let Some(decoded) = decoder.decode_slice(&slice).unwrap() {
                output = Some(decoded);
            }
        }
        if output.is_some() {
            break;
        }
    }
    let deadline = Instant::now() + Duration::from_secs(2);
    while output.is_none() && Instant::now() < deadline {
        output = decoder.poll_output().unwrap();
        std::thread::yield_now();
    }
    let bgra = output
        .expect("no hardware decode")
        .surface
        .read_bgra()
        .unwrap();
    assert!(encoder.is_hardware_accelerated(), "software encoder");
    assert!(decoder.is_hardware_accelerated(), "software decoder");
    let q = refine(&bgra);
    println!("hardware H.264 -> SettleRefine {q:?}");
    assert!(q.passes(), "{q:?}");
}
