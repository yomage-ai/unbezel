use std::time::Duration;

use unbezel_stream_hw::{
    CaptureConfig, DecodeConfig, EncodeConfig, HardwareVideoDecoder, HardwareVideoEncoder,
    SyntheticCaptureSource, SyntheticVideoDecoder, SyntheticVideoEncoder, VideoCaptureSource,
    VideoCodec,
};

#[test]
fn synthetic_capture_encode_decode_roundtrip_single_and_multi_slice() {
    for slice_count in [1u8, 4u8] {
        let mut capture =
            SyntheticCaptureSource::with_resolution(640, 360, 60).expect("synthetic capture");
        capture.start().expect("start capture");
        assert!(capture.is_running());

        let mut enc_cfg = EncodeConfig::low_latency(640, 360, 60, VideoCodec::Hevc);
        enc_cfg.slice_count = slice_count;
        enc_cfg.max_keyframe_interval = 20;
        let mut encoder = SyntheticVideoEncoder::new(enc_cfg).expect("synthetic encoder");
        let mut decoder =
            SyntheticVideoDecoder::new(DecodeConfig::low_latency(640, 360, VideoCodec::Hevc))
                .expect("synthetic decoder");

        let mut saw_move_rect = false;
        let mut saw_forced_keyframe = false;

        for idx in 0..15u64 {
            let frame = capture
                .next_frame(Duration::from_millis(100))
                .expect("capture synthetic frame");
            assert_eq!(frame.frame_id, idx);
            assert!(!frame.dirty_rects.is_empty());
            if idx > 0 && !frame.move_rects.is_empty() {
                saw_move_rect = true;
            }

            if idx == 5 {
                encoder.set_bitrate(8_000_000).expect("set bitrate");
                assert_eq!(encoder.config().bitrate_bps, 8_000_000);
            }
            if idx == 8 {
                encoder.force_keyframe();
            }

            let slices = encoder
                .encode_frame(&frame)
                .expect("encode synthetic frame");
            assert_eq!(slices.len(), usize::from(slice_count));

            if idx == 0 || idx == 8 {
                assert!(slices[0].is_keyframe);
                assert!(slices[0].parameter_sets.is_some());
                if idx == 8 {
                    saw_forced_keyframe = true;
                }
            } else {
                assert!(!slices[0].is_keyframe);
            }

            let mut decoded = None;
            for (s_idx, slice) in slices.iter().enumerate() {
                assert_eq!(slice.slice_id, s_idx as u8);
                assert_eq!(slice.slice_count, slice_count);
                let out = decoder.decode_slice(slice).expect("decode synthetic slice");
                if s_idx + 1 < usize::from(slice_count) {
                    assert!(out.is_none());
                } else {
                    decoded = out;
                }
            }

            let decoded = decoded.expect("final slice must emit decoded frame");
            assert_eq!(decoded.frame_id, idx);
            assert_eq!(decoded.width, 640);
            assert_eq!(decoded.height, 360);

            let src_bgra = frame.surface.read_bgra().expect("read source BGRA");
            let dst_bgra = decoded.surface.read_bgra().expect("read decoded BGRA");
            assert_eq!(
                src_bgra, dst_bgra,
                "synthetic roundtrip must be bit-exact on frame {idx} (slices={slice_count})"
            );
        }

        assert!(
            saw_move_rect,
            "expected MoveRect on scrolled synthetic frames"
        );
        assert!(saw_forced_keyframe, "expected forced keyframe on frame 8");

        capture.stop().expect("stop capture");
        assert!(!capture.is_running());
    }
}

#[test]
fn config_validation_rejects_invalid_inputs() {
    let bad_enc = EncodeConfig::low_latency(1919, 1080, 60, VideoCodec::Hevc);
    assert!(SyntheticVideoEncoder::new(bad_enc).is_err());

    let bad_cap = CaptureConfig {
        fps: 0,
        ..CaptureConfig::default()
    };
    assert!(SyntheticCaptureSource::new(&bad_cap).is_err());

    let bad_dec = DecodeConfig::low_latency(8, 8, VideoCodec::H264);
    assert!(SyntheticVideoDecoder::new(bad_dec).is_err());
}

#[cfg(target_os = "macos")]
mod macos_hw_tests {
    use std::sync::Arc;
    use std::thread;
    use std::time::{Duration, Instant};

    use unbezel_stream_hw::mac::{
        MacSckCaptureSource, MacSurface, MacVideoToolboxDecoder, MacVideoToolboxEncoder,
    };
    use unbezel_stream_hw::{
        CaptureConfig, CapturedFrame, DecodeConfig, EncodeConfig, FrameSurface,
        HardwareVideoDecoder, HardwareVideoEncoder, HwError, PixelFormat, SyntheticCaptureSource,
        VideoCaptureSource, VideoCodec,
    };

    fn percentile_us(sorted_us: &[u64], pct: f64) -> f64 {
        assert!(!sorted_us.is_empty());
        let max_idx = sorted_us.len() - 1;
        let idx = ((max_idx as f64) * pct / 100.0).round() as usize;
        sorted_us[idx.min(max_idx)] as f64 / 1000.0
    }

    fn compute_rgb_psnr_db(orig_bgra: &[u8], dec_bgra: &[u8]) -> f64 {
        assert_eq!(orig_bgra.len(), dec_bgra.len());
        let mut sq_err: f64 = 0.0;
        let mut channel_count: u64 = 0;
        let (orig_px, _) = orig_bgra.as_chunks::<4>();
        let (dec_px, _) = dec_bgra.as_chunks::<4>();
        for (o, d) in orig_px.iter().zip(dec_px.iter()) {
            for c in 0..3 {
                let diff = f64::from(o[c]) - f64::from(d[c]);
                sq_err += diff * diff;
            }
            channel_count += 3;
        }
        let mse = sq_err / (channel_count as f64);
        if mse <= 1e-9 {
            return 99.0;
        }
        10.0 * ((255.0_f64 * 255.0_f64) / mse).log10()
    }

    fn sample_pixel(bgra: &[u8], width: u32, x: u32, y: u32) -> [u8; 4] {
        let off = ((y as usize) * (width as usize) + (x as usize)) * 4;
        [bgra[off], bgra[off + 1], bgra[off + 2], bgra[off + 3]]
    }

    fn prepare_zero_copy_frames(
        width: u32,
        height: u32,
        fps: u32,
        frames: usize,
        input_format: PixelFormat,
    ) -> (Vec<CapturedFrame>, Vec<(usize, Vec<u8>)>) {
        let mut capture =
            SyntheticCaptureSource::with_resolution(width, height, fps).expect("synthetic source");
        capture.start().expect("start synthetic source");

        let mut zero_copy_frames = Vec::with_capacity(frames);
        let mut reference_bgra: Vec<(usize, Vec<u8>)> = Vec::new();
        for idx in 0..frames {
            let cpu_frame = capture
                .next_frame(Duration::from_millis(50))
                .expect("generate 1080p synthetic frame");
            let bgra = cpu_frame.surface.read_bgra().expect("read synthetic BGRA");
            let mac_surface = match input_format {
                PixelFormat::Nv12 => Arc::new(
                    MacSurface::from_bgra_as_nv12(width, height, &bgra)
                        .expect("create NV12 MacSurface"),
                ),
                _ => Arc::new(
                    MacSurface::from_bgra(width, height, &bgra).expect("create BGRA MacSurface"),
                ),
            };
            assert!(
                mac_surface.iosurface_id().is_some(),
                "MacSurface must be backed by a live IOSurface"
            );
            assert!(mac_surface.is_zero_copy_gpu());
            if matches!(idx, 0 | 15 | 30 | 59) {
                reference_bgra.push((idx, bgra));
            }
            zero_copy_frames.push(CapturedFrame {
                frame_id: cpu_frame.frame_id,
                capture_ts_us: cpu_frame.capture_ts_us,
                width,
                height,
                pixel_format: mac_surface.pixel_format(),
                dirty_rects: cpu_frame.dirty_rects,
                move_rects: cpu_frame.move_rects,
                surface: mac_surface,
                is_idle: false,
            });
        }
        capture.stop().expect("stop synthetic source");
        (zero_copy_frames, reference_bgra)
    }

    fn verify_decoded_frame_quality(
        codec: VideoCodec,
        idx: usize,
        width: u32,
        height: u32,
        ref_bgra: &[u8],
        surface: &dyn FrameSurface,
    ) -> f64 {
        let dec_bgra = surface
            .read_bgra()
            .expect("readback decoded CVPixelBuffer to BGRA");
        let psnr = compute_rgb_psnr_db(ref_bgra, &dec_bgra);

        // Verify calibration color bars in bottom-right quadrant are non-black and
        // preserve dominant RGB color channels.
        let bar_y = height - 40;
        let right_w = width / 2;
        let bar_w = right_w / 6;
        let red_px = sample_pixel(&dec_bgra, width, width / 2 + bar_w / 2, bar_y);
        let green_px = sample_pixel(&dec_bgra, width, width / 2 + bar_w + bar_w / 2, bar_y);
        let blue_px = sample_pixel(&dec_bgra, width, width / 2 + 2 * bar_w + bar_w / 2, bar_y);
        let white_px = sample_pixel(&dec_bgra, width, width / 2 + 5 * bar_w + bar_w / 2, bar_y);

        assert!(
            red_px[2] > red_px[1].saturating_add(70) && red_px[2] > red_px[0].saturating_add(70),
            "{} frame {idx}: red bar color mismatch: BGRA={red_px:?}",
            codec.as_str()
        );
        assert!(
            green_px[1] > green_px[2].saturating_add(70)
                && green_px[1] > green_px[0].saturating_add(70),
            "{} frame {idx}: green bar color mismatch: BGRA={green_px:?}",
            codec.as_str()
        );
        assert!(
            blue_px[0] > blue_px[2].saturating_add(70)
                && blue_px[0] > blue_px[1].saturating_add(70),
            "{} frame {idx}: blue bar color mismatch: BGRA={blue_px:?}",
            codec.as_str()
        );
        assert!(
            white_px[0] > 180 && white_px[1] > 180 && white_px[2] > 180,
            "{} frame {idx}: white bar too dark: BGRA={white_px:?}",
            codec.as_str()
        );
        assert!(
            psnr >= 26.0,
            "{} frame {idx}: PSNR {psnr:.2} dB below threshold",
            codec.as_str()
        );
        psnr
    }

    struct BenchReport {
        codec: VideoCodec,
        fps: u32,
        output_format: PixelFormat,
        frames: usize,
        wall_elapsed: Duration,
        enc_latencies_us: Vec<u64>,
        dec_latencies_us: Vec<u64>,
        total_bytes: usize,
        keyframe_bytes: usize,
        keyframe_count: usize,
        pframe_bytes: usize,
        pframe_count: usize,
        psnr_samples: Vec<f64>,
        hw_enc: bool,
        hw_dec: bool,
    }

    impl BenchReport {
        fn new(
            codec: VideoCodec,
            fps: u32,
            output_format: PixelFormat,
            frames: usize,
            hw_enc: bool,
        ) -> Self {
            Self {
                codec,
                fps,
                output_format,
                frames,
                wall_elapsed: Duration::ZERO,
                enc_latencies_us: Vec::with_capacity(frames),
                dec_latencies_us: Vec::with_capacity(frames),
                total_bytes: 0,
                keyframe_bytes: 0,
                keyframe_count: 0,
                pframe_bytes: 0,
                pframe_count: 0,
                psnr_samples: Vec::new(),
                hw_enc,
                hw_dec: false,
            }
        }
    }

    fn print_benchmark_summary(mut r: BenchReport) {
        r.enc_latencies_us.sort_unstable();
        r.dec_latencies_us.sort_unstable();
        let enc_avg_ms = (r.enc_latencies_us.iter().sum::<u64>() as f64)
            / (r.enc_latencies_us.len() as f64)
            / 1000.0;
        let dec_avg_ms = (r.dec_latencies_us.iter().sum::<u64>() as f64)
            / (r.dec_latencies_us.len() as f64)
            / 1000.0;
        let bitrate_mbps =
            ((r.total_bytes as f64) * 8.0) / ((r.frames as f64) / f64::from(r.fps)) / 1_000_000.0;
        let avg_kf_kb = (r.keyframe_bytes as f64) / (r.keyframe_count.max(1) as f64) / 1024.0;
        let avg_pf_kb = (r.pframe_bytes as f64) / (r.pframe_count.max(1) as f64) / 1024.0;
        let min_psnr = r.psnr_samples.iter().copied().fold(f64::INFINITY, f64::min);
        let max_psnr = r.psnr_samples.iter().copied().fold(0.0_f64, f64::max);

        println!(
            "[macOS VideoToolbox {} 1920x1080@{}fps fmt={:?}] frames={} wall={:.1}ms ({:.0} fps) | \
             ENC p50={:.3}ms p99={:.3}ms avg={:.3}ms | \
             DEC p50={:.3}ms p99={:.3}ms avg={:.3}ms | \
             bitrate={:.2} Mbps (IDR={:.1} KB x{}, P={:.1} KB x{}) | \
             PSNR={:.2}..{:.2} dB | hw_enc={} hw_dec={}",
            r.codec.as_str(),
            r.fps,
            r.output_format,
            r.frames,
            r.wall_elapsed.as_secs_f64() * 1000.0,
            (r.frames as f64) / r.wall_elapsed.as_secs_f64(),
            percentile_us(&r.enc_latencies_us, 50.0),
            percentile_us(&r.enc_latencies_us, 99.0),
            enc_avg_ms,
            percentile_us(&r.dec_latencies_us, 50.0),
            percentile_us(&r.dec_latencies_us, 99.0),
            dec_avg_ms,
            bitrate_mbps,
            avg_kf_kb,
            r.keyframe_count,
            avg_pf_kb,
            r.pframe_count,
            min_psnr,
            max_psnr,
            r.hw_enc,
            r.hw_dec,
        );
    }

    fn run_videotoolbox_1080p_benchmark(
        codec: VideoCodec,
        input_format: PixelFormat,
        output_format: PixelFormat,
    ) {
        const WIDTH: u32 = 1920;
        const HEIGHT: u32 = 1080;
        const FPS: u32 = 60;
        const FRAMES: usize = 60;

        let (zero_copy_frames, reference_bgra) =
            prepare_zero_copy_frames(WIDTH, HEIGHT, FPS, FRAMES, input_format);

        let mut enc_cfg = EncodeConfig::low_latency(WIDTH, HEIGHT, FPS, codec);
        enc_cfg.bitrate_bps = 16_000_000;
        enc_cfg.max_keyframe_interval = 120;
        let mut encoder = MacVideoToolboxEncoder::new(enc_cfg).expect("create VT encoder");
        assert!(
            encoder.is_hardware_accelerated(),
            "expected Apple Silicon hardware VideoToolbox {} encoder",
            codec.as_str()
        );

        let mut decoder = MacVideoToolboxDecoder::new(DecodeConfig {
            codec,
            output_format,
            low_latency: true,
            width: WIDTH,
            height: HEIGHT,
        })
        .expect("create VT decoder");

        let mut report = BenchReport::new(
            codec,
            FPS,
            output_format,
            FRAMES,
            encoder.is_hardware_accelerated(),
        );

        let wall_start = Instant::now();
        for (idx, frame) in zero_copy_frames.iter().enumerate() {
            if idx == 20 {
                encoder
                    .set_bitrate(20_000_000)
                    .expect("dynamic bitrate update");
            }
            if idx == 30 {
                encoder.force_keyframe();
            }

            let slices = encoder.encode_frame(frame).expect("VT hardware encode");
            assert_eq!(slices.len(), 1, "expected 1 encoded slice for frame {idx}");
            let slice = &slices[0];
            assert!(!slice.payload.is_empty());

            if idx == 0 || idx == 30 {
                assert!(slice.is_keyframe, "expected keyframe on frame {idx}");
                let ps = slice
                    .parameter_sets
                    .as_ref()
                    .expect("keyframe must carry parameter sets");
                assert!(!ps.sps.is_empty() && !ps.pps.is_empty());
                if codec == VideoCodec::Hevc {
                    assert!(ps.vps.as_ref().is_some_and(|v| !v.is_empty()));
                }
            }

            report.total_bytes += slice.payload.len();
            if slice.is_keyframe {
                report.keyframe_bytes += slice.payload.len();
                report.keyframe_count += 1;
            } else {
                report.pframe_bytes += slice.payload.len();
                report.pframe_count += 1;
            }
            report.enc_latencies_us.push(slice.encode_latency_us);

            let decoded = decoder
                .decode_slice(slice)
                .expect("VT hardware decode")
                .expect("synchronous VT decoder must emit frame");
            assert_eq!(
                (decoded.frame_id, decoded.width, decoded.height),
                (frame.frame_id, WIDTH, HEIGHT)
            );
            assert!(decoded.surface.is_zero_copy_gpu());
            assert!(decoded.surface.iosurface_id().is_some());
            report.dec_latencies_us.push(decoded.decode_latency_us);

            if let Some((_, ref_bgra)) = reference_bgra.iter().find(|(i, _)| *i == idx) {
                report.psnr_samples.push(verify_decoded_frame_quality(
                    codec,
                    idx,
                    WIDTH,
                    HEIGHT,
                    ref_bgra,
                    decoded.surface.as_ref(),
                ));
            }
        }
        report.wall_elapsed = wall_start.elapsed();
        report.hw_dec = decoder.is_hardware_accelerated();
        assert!(report.hw_dec);
        let _ = encoder.flush();
        let _ = decoder.flush();

        print_benchmark_summary(report);
    }

    #[test]
    fn macos_videotoolbox_hevc_1080p_hardware_roundtrip_benchmark() {
        run_videotoolbox_1080p_benchmark(VideoCodec::Hevc, PixelFormat::Nv12, PixelFormat::Nv12);
    }

    #[test]
    fn macos_videotoolbox_h264_1080p_hardware_roundtrip_benchmark() {
        run_videotoolbox_1080p_benchmark(VideoCodec::H264, PixelFormat::Nv12, PixelFormat::Nv12);
    }

    #[test]
    fn macos_videotoolbox_hevc_bgra_roundtrip() {
        run_videotoolbox_1080p_benchmark(VideoCodec::Hevc, PixelFormat::Bgra8, PixelFormat::Bgra8);
    }

    #[test]
    fn macos_surface_iosurface_thread_safe_retain_release_stress() {
        let width = 320u32;
        let height = 180u32;
        let mut src = vec![0u8; (width * height * 4) as usize];
        for (i, b) in src.iter_mut().enumerate() {
            *b = (i.wrapping_mul(37) & 0xFF) as u8;
        }

        // Error path validation.
        assert!(MacSurface::from_bgra(0, height, &src).is_err());
        assert!(MacSurface::from_bgra(width, height, &src[..16]).is_err());

        // Stress test 128 IOSurface allocations, clones, cross-thread sends, readbacks, and drops.
        for iter in 0..128usize {
            src[0] = (iter & 0xFF) as u8;
            let surface = MacSurface::from_bgra(width, height, &src).expect("create MacSurface");
            let id = surface.surface_id();
            assert_ne!(id, 0, "expected valid IOSurfaceID");
            assert_eq!(surface.iosurface_id(), Some(id));

            let cloned = surface.clone();
            let expected_head = src[0];
            let handle = thread::spawn(move || {
                let read = cloned.read_bgra().expect("cross-thread readback");
                assert_eq!(read[0], expected_head);
                read
            });
            let read_back = handle.join().expect("join thread");
            assert_eq!(read_back, src);
        }
    }

    #[test]
    fn macos_videotoolbox_cpu_surface_upload_and_error_paths() {
        // Exercises factory constructors + CPU -> CVPixelBuffer upload path + error guards.
        let mut capture =
            SyntheticCaptureSource::with_resolution(640, 360, 60).expect("synthetic source");
        capture.start().expect("start synthetic source");

        let mut encoder = unbezel_stream_hw::create_hardware_encoder(EncodeConfig::low_latency(
            640,
            360,
            60,
            VideoCodec::Hevc,
        ))
        .expect("factory hardware encoder");
        let mut decoder = unbezel_stream_hw::create_hardware_decoder(DecodeConfig::low_latency(
            640,
            360,
            VideoCodec::Hevc,
        ))
        .expect("factory hardware decoder");

        // AV1 encode/decode should cleanly return Unsupported on VideoToolbox wrapper.
        assert!(matches!(
            unbezel_stream_hw::create_hardware_encoder(EncodeConfig::low_latency(
                640,
                360,
                60,
                VideoCodec::Av1
            )),
            Err(HwError::Unsupported(_))
        ));

        // Mismatched surface vs CapturedFrame dimensions must be rejected cleanly.
        let small_surface = Arc::new(
            MacSurface::from_bgra(320, 180, &vec![0u8; 320 * 180 * 4]).expect("small surface"),
        );
        let mismatched = CapturedFrame {
            frame_id: 999,
            capture_ts_us: 0,
            width: 640,
            height: 360,
            pixel_format: PixelFormat::Bgra8,
            dirty_rects: Vec::new(),
            move_rects: Vec::new(),
            surface: small_surface,
            is_idle: false,
        };
        assert!(matches!(
            encoder.encode_frame(&mismatched),
            Err(HwError::InvalidInput(_))
        ));

        for _ in 0..5 {
            let cpu_frame = capture
                .next_frame(Duration::from_millis(50))
                .expect("capture CPU frame");
            let slices = encoder
                .encode_frame(&cpu_frame)
                .expect("encode CPU frame via VT upload");
            assert_eq!(slices.len(), 1);
            let decoded = decoder
                .decode_slice(&slices[0])
                .expect("decode uploaded frame")
                .expect("decoded frame");
            assert_eq!((decoded.width, decoded.height), (640, 360));
            assert!(decoded.surface.iosurface_id().is_some());
        }
        capture.stop().expect("stop synthetic source");
    }

    #[test]
    fn macos_sck_live_capture_optional() {
        let cfg = CaptureConfig {
            display_index: 0,
            width: Some(1280),
            height: Some(720),
            fps: 60,
            pixel_format: PixelFormat::Bgra8,
            show_cursor: false,
            queue_depth: 3,
        };
        let mut sck = MacSckCaptureSource::new(cfg).expect("construct MacSckCaptureSource");
        let preflight = MacSckCaptureSource::has_screen_recording_permission();
        match sck.start() {
            Err(HwError::PermissionDenied(msg)) => {
                println!(
                    "[macOS SCK live capture] gracefully skipped (preflight={preflight}): {msg}"
                );
                assert!(!sck.is_running());
            }
            Err(HwError::Unsupported(msg)) => {
                println!("[macOS SCK live capture] gracefully skipped (unsupported): {msg}");
                assert!(!sck.is_running());
            }
            Err(other) => {
                panic!("unexpected MacSckCaptureSource::start error: {other}");
            }
            Ok(()) => {
                assert!(sck.is_running());
                let mut captured = 0usize;
                for _ in 0..5 {
                    match sck.next_frame(Duration::from_millis(400)) {
                        Ok(frame) => {
                            assert!(frame.width > 0 && frame.height > 0);
                            assert!(frame.surface.iosurface_id().is_some());
                            captured += 1;
                            println!(
                                "[macOS SCK live capture] frame={} {}x{} fmt={:?} iosurface={:?} dirty_rects={}",
                                frame.frame_id,
                                frame.width,
                                frame.height,
                                frame.pixel_format,
                                frame.surface.iosurface_id(),
                                frame.dirty_rects.len(),
                            );
                        }
                        Err(HwError::Timeout(_)) => break,
                        Err(e) => panic!("unexpected SCK next_frame error: {e}"),
                    }
                }
                sck.stop().expect("stop SCK stream");
                assert!(!sck.is_running());
                println!("[macOS SCK live capture] stopped cleanly after {captured} frames");
            }
        }
    }
}
