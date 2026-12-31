use std::time::Duration;

use unbezel_stream_hw::{
    CaptureConfig, CpuFrameSurface, DecodeConfig, DirtyRect, EncodeConfig, FrameSurface,
    HardwareVideoDecoder, HardwareVideoEncoder, HwError, HwResult, NativeSurfaceHandle,
    PixelFormat, SyntheticCaptureSource, SyntheticVideoDecoder, SyntheticVideoEncoder,
    VideoCaptureSource, VideoCodec,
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

#[test]
fn synthetic_ltr_marking_and_recovery_survives_dropped_pframes() {
    for slice_count in [1u8, 4u8] {
        let mut capture =
            SyntheticCaptureSource::with_resolution(320, 180, 60).expect("synthetic capture");
        capture.start().expect("start capture");

        let mut enc_cfg = EncodeConfig::low_latency(320, 180, 60, VideoCodec::Hevc);
        enc_cfg.slice_count = slice_count;
        enc_cfg.max_keyframe_interval = 120;
        let mut encoder = SyntheticVideoEncoder::new(enc_cfg).expect("synthetic encoder");
        let mut decoder =
            SyntheticVideoDecoder::new(DecodeConfig::low_latency(320, 180, VideoCodec::Hevc))
                .expect("synthetic decoder");

        // Frame 0: initial keyframe marked in LTR slot 2.
        let f0 = capture.next_frame(Duration::from_millis(50)).expect("f0");
        let s0 = encoder
            .encode_frame_with_ltr(&f0, Some(2), None)
            .expect("encode f0");
        assert!(s0.iter().all(|s| s.is_keyframe && s.is_ltr));
        let mut d0 = None;
        for slice in &s0 {
            d0 = decoder.decode_slice(slice).expect("decode f0");
        }
        assert_eq!(
            d0.expect("decoded f0").surface.read_bgra().expect("bgra"),
            f0.surface.read_bgra().expect("src bgra")
        );

        // Frames 1 & 2: encoded as normal P-frames and dropped in transit!
        for _ in 0..2 {
            let dropped_frame = capture.next_frame(Duration::from_millis(50)).expect("drop");
            let dropped_slices = encoder
                .encode_frame(&dropped_frame)
                .expect("encode dropped");
            assert!(dropped_slices.iter().all(|s| !s.is_keyframe));
        }

        // Frame 3: recover directly from LTR slot 2 WITHOUT emitting an IDR keyframe!
        let f3 = capture.next_frame(Duration::from_millis(50)).expect("f3");
        let s3 = encoder
            .encode_frame_with_ltr(&f3, None, Some(2))
            .expect("encode LTR recovery f3");
        assert!(
            s3.iter().all(|s| !s.is_keyframe),
            "expected non-IDR LTR recovery when slot 2 was marked (slices={slice_count})"
        );
        let mut d3 = None;
        for slice in &s3 {
            d3 = decoder.decode_slice(slice).expect("decode f3");
        }
        let d3 = d3.expect("decoded f3");
        assert_eq!(
            d3.surface.read_bgra().expect("d3 bgra"),
            f3.surface.read_bgra().expect("f3 bgra"),
            "LTR recovery must reconstruct frame 3 bit-exact despite dropped P-frames"
        );

        // Frame 4: recovery against unmarked slot 6 falls back to IDR keyframe.
        let f4 = capture.next_frame(Duration::from_millis(50)).expect("f4");
        let s4 = encoder
            .encode_frame_with_ltr(&f4, None, Some(6))
            .expect("encode unmarked LTR fallback f4");
        assert!(
            s4.iter().all(|s| s.is_keyframe),
            "expected IDR fallback for unmarked LTR slot"
        );
        capture.stop().expect("stop capture");
    }
}

#[test]
fn cpu_surface_read_rgba_matches_bgra_swap() {
    let bgra = vec![
        10, 20, 30, 255, // pixel 0: B=10, G=20, R=30, A=255
        40, 50, 60, 128, // pixel 1
        70, 80, 90, 200, // pixel 2
        100, 110, 120, 0, // pixel 3
    ];
    let surf = CpuFrameSurface::from_bgra(2, 2, bgra.clone()).expect("cpu surface");
    let rgba = surf.read_rgba().expect("read_rgba");
    assert_eq!(
        rgba,
        vec![
            30, 20, 10, 255, //
            60, 50, 40, 128, //
            90, 80, 70, 200, //
            120, 110, 100, 0, //
        ]
    );
    let mut small = vec![0u8; 8];
    assert!(surf.read_rgba_into(&mut small).is_err());
}

#[cfg(target_os = "macos")]
mod macos_hw_tests {
    use std::sync::Arc;
    use std::thread;
    use std::time::{Duration, Instant};

    use unbezel_stream_hw::mac::{
        MacMetalSurfacePresenter, MacSckCaptureSource, MacSurface, MacVideoToolboxDecoder,
        MacVideoToolboxEncoder,
    };
    use unbezel_stream_hw::{
        BitDepth, CaptureConfig, CapturedFrame, ChromaFormat, CpuFrameSurface, DecodeConfig,
        EncodeConfig, FrameSurface, HardwareVideoDecoder, HardwareVideoEncoder, HwError,
        PixelFormat, SyntheticCaptureSource, VideoCaptureSource, VideoCodec,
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

        let mut dec_cfg = DecodeConfig::low_latency(WIDTH, HEIGHT, codec);
        dec_cfg.output_format = output_format;
        let mut decoder = MacVideoToolboxDecoder::new(dec_cfg).expect("create VT decoder");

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
            capture_audio: false,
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

    fn fourcc_to_string(fourcc: u32) -> String {
        let bytes = fourcc.to_be_bytes();
        if bytes.iter().all(|b| b.is_ascii_graphic() || *b == b' ') {
            String::from_utf8_lossy(&bytes).into_owned()
        } else {
            format!("0x{fourcc:08x}")
        }
    }

    #[derive(Debug, Clone, Copy)]
    struct HevcSpsInfo {
        profile_idc: u8,
        chroma_format_idc: u32,
        bit_depth_luma: u8,
        bit_depth_chroma: u8,
    }

    struct BitReader<'a> {
        bytes: &'a [u8],
        bit_pos: usize,
    }

    impl BitReader<'_> {
        fn read_bits(&mut self, n: usize) -> Option<u32> {
            let mut val = 0u32;
            for _ in 0..n {
                let byte_idx = self.bit_pos / 8;
                let bit_idx = 7 - (self.bit_pos % 8);
                let bit = u32::from((*self.bytes.get(byte_idx)? >> bit_idx) & 1);
                val = (val << 1) | bit;
                self.bit_pos += 1;
            }
            Some(val)
        }

        fn skip_bits(&mut self, n: usize) -> Option<()> {
            let new_pos = self.bit_pos.checked_add(n)?;
            if new_pos > self.bytes.len() * 8 {
                return None;
            }
            self.bit_pos = new_pos;
            Some(())
        }

        fn read_ue(&mut self) -> Option<u32> {
            let mut zeros = 0usize;
            while self.read_bits(1)? == 0 {
                zeros += 1;
                if zeros > 31 {
                    return None;
                }
            }
            let suffix = if zeros > 0 { self.read_bits(zeros)? } else { 0 };
            Some(((1u32 << zeros) - 1) + suffix)
        }
    }

    fn parse_hevc_sps_info(sps_nalu: &[u8]) -> Option<HevcSpsInfo> {
        if sps_nalu.len() < 16 {
            return None;
        }
        // Strip emulation prevention 0x03 bytes after the 2-byte HEVC NAL header.
        let mut rbsp = Vec::with_capacity(sps_nalu.len());
        let body = &sps_nalu[2..];
        let mut i = 0usize;
        while i < body.len() {
            if i + 2 < body.len() && body[i] == 0 && body[i + 1] == 0 && body[i + 2] == 3 {
                rbsp.push(0);
                rbsp.push(0);
                i += 3;
            } else {
                rbsp.push(body[i]);
                i += 1;
            }
        }
        let mut br = BitReader {
            bytes: &rbsp,
            bit_pos: 0,
        };
        let _vps_id = br.read_bits(4)?;
        let max_sub_layers_minus1 = br.read_bits(3)? as usize;
        let _nesting = br.read_bits(1)?;
        // profile_tier_level(1, max_sub_layers_minus1)
        let _profile_space = br.read_bits(2)?;
        let _tier_flag = br.read_bits(1)?;
        let profile_idc = br.read_bits(5)? as u8;
        br.skip_bits(32 + 48 + 8)?; // compat flags + constraint flags + general_level_idc
        let mut sub_prof = [false; 8];
        let mut sub_lvl = [false; 8];
        for idx in 0..max_sub_layers_minus1.min(8) {
            sub_prof[idx] = br.read_bits(1)? != 0;
            sub_lvl[idx] = br.read_bits(1)? != 0;
        }
        if max_sub_layers_minus1 > 0 {
            for _ in max_sub_layers_minus1..8 {
                br.skip_bits(2)?;
            }
        }
        for idx in 0..max_sub_layers_minus1.min(8) {
            if sub_prof[idx] {
                br.skip_bits(88)?;
            }
            if sub_lvl[idx] {
                br.skip_bits(8)?;
            }
        }
        let _sps_id = br.read_ue()?;
        let chroma_format_idc = br.read_ue()?;
        if chroma_format_idc == 3 {
            let _separate_colour_plane_flag = br.read_bits(1)?;
        }
        let _pic_w = br.read_ue()?;
        let _pic_h = br.read_ue()?;
        if br.read_bits(1)? != 0 {
            for _ in 0..4 {
                let _ = br.read_ue()?;
            }
        }
        let bit_depth_luma = (br.read_ue()? as u8).saturating_add(8);
        let bit_depth_chroma = (br.read_ue()? as u8).saturating_add(8);
        Some(HevcSpsInfo {
            profile_idc,
            chroma_format_idc,
            bit_depth_luma,
            bit_depth_chroma,
        })
    }

    #[test]
    fn macos_metal_presenter_zero_copy_iosurface_bind_latency_and_correctness() {
        const WIDTH: u32 = 1920;
        const HEIGHT: u32 = 1080;

        let presenter = MacMetalSurfacePresenter::new().expect("create live Metal presenter");
        assert!(
            !presenter.device_name().is_empty(),
            "expected live Apple Metal GPU device name"
        );

        let mut capture =
            SyntheticCaptureSource::with_resolution(WIDTH, HEIGHT, 60).expect("synthetic");
        capture.start().expect("start synthetic");
        let cpu_frame = capture
            .next_frame(Duration::from_millis(50))
            .expect("synthetic frame");
        let bgra = cpu_frame.surface.read_bgra().expect("read bgra");
        capture.stop().expect("stop synthetic");

        // CPU-backed surface must be rejected honestly (never fake zero-copy).
        let cpu_surf = CpuFrameSurface::from_bgra(WIDTH, HEIGHT, bgra.clone()).expect("cpu surf");
        assert!(matches!(
            presenter.present_surface(&cpu_surf),
            Err(HwError::Unsupported(_))
        ));

        // 1. BGRA8 IOSurface -> 1 plane MTLPixelFormatBGRA8Unorm (80).
        let bgra_surf = MacSurface::from_bgra(WIDTH, HEIGHT, &bgra).expect("bgra MacSurface");
        let t_bgra = presenter
            .present_surface(&bgra_surf)
            .expect("present BGRA8 IOSurface");
        assert!(t_bgra.zero_copy, "BGRA8 Metal bind must be true zero-copy");
        assert_eq!(t_bgra.plane_count, 1);
        assert_eq!(t_bgra.surface_id, bgra_surf.surface_id());
        assert_eq!((t_bgra.plane0_width, t_bgra.plane0_height), (WIDTH, HEIGHT));
        assert_eq!(t_bgra.plane0_mtl_pixel_format, 80); // MTLPixelFormatBGRA8Unorm

        // 2. NV12 IOSurface -> 2 planes: R8Unorm (10) + RG8Unorm (30).
        let nv12_surf =
            MacSurface::from_bgra_as_nv12(WIDTH, HEIGHT, &bgra).expect("nv12 MacSurface");
        let t_nv12 = presenter
            .present_surface(&nv12_surf)
            .expect("present NV12 IOSurface");
        assert!(t_nv12.zero_copy, "NV12 Metal bind must be true zero-copy");
        assert_eq!(t_nv12.plane_count, 2);
        assert_eq!(t_nv12.surface_id, nv12_surf.surface_id());
        assert_eq!((t_nv12.plane0_width, t_nv12.plane0_height), (WIDTH, HEIGHT));
        assert_eq!(
            (t_nv12.plane1_width, t_nv12.plane1_height),
            (WIDTH / 2, HEIGHT / 2)
        );
        assert_eq!(t_nv12.plane0_mtl_pixel_format, 10); // MTLPixelFormatR8Unorm
        assert_eq!(t_nv12.plane1_mtl_pixel_format, 30); // MTLPixelFormatRG8Unorm

        // 3. P010 HDR IOSurface -> 2 planes: R16Unorm (20) + RG16Unorm (60).
        let p010_surf =
            MacSurface::from_bgra_as_p010(WIDTH, HEIGHT, &bgra, true).expect("p010 MacSurface");
        let t_p010 = presenter
            .present_surface(&p010_surf)
            .expect("present P010 IOSurface");
        assert!(t_p010.zero_copy, "P010 Metal bind must be true zero-copy");
        assert_eq!(t_p010.plane_count, 2);
        assert_eq!(t_p010.surface_id, p010_surf.surface_id());
        assert_eq!(t_p010.plane0_mtl_pixel_format, 20); // MTLPixelFormatR16Unorm
        assert_eq!(t_p010.plane1_mtl_pixel_format, 60); // MTLPixelFormatRG16Unorm

        // 4. YUV 4:4:4 8-bit IOSurface -> 2 full-res planes: R8Unorm + RG8Unorm at WIDTHxHEIGHT.
        let yuv444_surf =
            MacSurface::from_bgra_as_yuv444(WIDTH, HEIGHT, &bgra, BitDepth::Bit8, false)
                .expect("yuv444 MacSurface");
        let t_444 = presenter
            .present_surface(&yuv444_surf)
            .expect("present YUV444 IOSurface");
        assert!(t_444.zero_copy, "YUV444 Metal bind must be true zero-copy");
        assert_eq!(t_444.plane_count, 2);
        assert_eq!((t_444.plane0_width, t_444.plane0_height), (WIDTH, HEIGHT));
        assert_eq!((t_444.plane1_width, t_444.plane1_height), (WIDTH, HEIGHT));

        // 5. Steady-state 60-frame bind latency benchmark on live Metal device.
        let mut latencies_us = Vec::with_capacity(60);
        for _ in 0..60 {
            let t = presenter
                .present_surface(&nv12_surf)
                .expect("steady-state NV12 bind");
            assert!(t.zero_copy);
            latencies_us.push(t.bind_latency_us);
        }
        latencies_us.sort_unstable();
        let p50_ms = percentile_us(&latencies_us, 50.0);
        let p99_ms = percentile_us(&latencies_us, 99.0);
        let max_us = *latencies_us.last().unwrap_or(&0);
        assert_eq!(presenter.presented_frames(), 64);
        presenter.flush();

        println!(
            "[macOS Metal Zero-Copy Presenter device=\"{}\"] 1080p NV12 bind p50={:.3}ms p99={:.3}ms max={}us | \
             BGRA(1pl,fmt={}) NV12(2pl,{}/{}) P010(2pl,{}/{}) YUV444(2pl,{}x{}) | all zero_copy=true",
            presenter.device_name(),
            p50_ms,
            p99_ms,
            max_us,
            t_bgra.plane0_mtl_pixel_format,
            t_nv12.plane0_mtl_pixel_format,
            t_nv12.plane1_mtl_pixel_format,
            t_p010.plane0_mtl_pixel_format,
            t_p010.plane1_mtl_pixel_format,
            t_444.plane1_width,
            t_444.plane1_height,
        );
    }

    #[test]
    fn macos_surface_direct_read_rgba_matches_read_bgra_across_formats() {
        const WIDTH: u32 = 640;
        const HEIGHT: u32 = 360;

        let mut capture =
            SyntheticCaptureSource::with_resolution(WIDTH, HEIGHT, 60).expect("synthetic");
        capture.start().expect("start synthetic");
        let frame = capture
            .next_frame(Duration::from_millis(50))
            .expect("frame");
        let bgra = frame.surface.read_bgra().expect("bgra");
        capture.stop().expect("stop synthetic");

        let surfaces: Vec<(&str, MacSurface)> = vec![
            (
                "BGRA8",
                MacSurface::from_bgra(WIDTH, HEIGHT, &bgra).expect("bgra"),
            ),
            (
                "NV12",
                MacSurface::from_bgra_as_nv12(WIDTH, HEIGHT, &bgra).expect("nv12"),
            ),
            (
                "P010-SDR",
                MacSurface::from_bgra_as_p010(WIDTH, HEIGHT, &bgra, false).expect("p010 sdr"),
            ),
            (
                "P010-HDR",
                MacSurface::from_bgra_as_p010(WIDTH, HEIGHT, &bgra, true).expect("p010 hdr"),
            ),
            (
                "YUV444-8",
                MacSurface::from_bgra_as_yuv444(WIDTH, HEIGHT, &bgra, BitDepth::Bit8, false)
                    .expect("yuv444 8"),
            ),
            (
                "YUV444-10",
                MacSurface::from_bgra_as_yuv444(WIDTH, HEIGHT, &bgra, BitDepth::Bit10, true)
                    .expect("yuv444 10"),
            ),
        ];

        for (label, surf) in &surfaces {
            let mut got_bgra = vec![0u8; (WIDTH * HEIGHT * 4) as usize];
            let mut got_rgba = vec![0u8; (WIDTH * HEIGHT * 4) as usize];
            surf.read_bgra_into(&mut got_bgra).expect("read_bgra_into");
            surf.read_rgba_into(&mut got_rgba).expect("read_rgba_into");

            let mut expected_rgba = got_bgra;
            let (pxs, _) = expected_rgba.as_chunks_mut::<4>();
            for px in pxs {
                px.swap(0, 2);
            }
            assert_eq!(
                got_rgba, expected_rgba,
                "direct MacSurface::read_rgba_into must match B/R-swapped read_bgra_into bit-exact for {label}"
            );

            // Buffer-too-small error path check.
            let mut too_small = vec![0u8; 64];
            assert!(surf.read_rgba_into(&mut too_small).is_err());
        }

        // Measure 1080p NV12 direct single-pass read_rgba_into latency.
        let mut cap1080 =
            SyntheticCaptureSource::with_resolution(1920, 1080, 60).expect("1080p synthetic");
        cap1080.start().expect("start");
        let f1080 = cap1080
            .next_frame(Duration::from_millis(50))
            .expect("f1080");
        let bgra1080 = f1080.surface.read_bgra().expect("bgra 1080");
        cap1080.stop().expect("stop");
        let nv12_1080 = MacSurface::from_bgra_as_nv12(1920, 1080, &bgra1080).expect("nv12 1080");
        let mut dst_rgba = vec![0u8; 1920 * 1080 * 4];
        let t0 = Instant::now();
        for _ in 0..10 {
            nv12_1080
                .read_rgba_into(&mut dst_rgba)
                .expect("1080p direct read_rgba_into");
        }
        let avg_ms = t0.elapsed().as_secs_f64() * 1000.0 / 10.0;
        println!(
            "[macOS Direct Single-Pass read_rgba_into] all 6 formats bit-exact (0 px err) | 1080p NV12->RGBA8 avg={avg_ms:.2}ms"
        );
    }

    fn assert_rgba_matches_bgra(surface: &dyn FrameSurface, label: &str) -> Vec<u8> {
        let dec_bgra = surface.read_bgra().expect("read_bgra");
        let dec_rgba = surface.read_rgba().expect("read_rgba");
        let mut expected_rgba = dec_bgra.clone();
        let (pxs, _) = expected_rgba.as_chunks_mut::<4>();
        for px in pxs {
            px.swap(0, 2);
        }
        assert_eq!(
            dec_rgba, expected_rgba,
            "direct read_rgba must match B/R-swapped read_bgra bit-exact for {label}"
        );
        dec_bgra
    }

    fn run_hevc_10bit_case(presenter: &MacMetalSurfacePresenter, hdr: bool) {
        const WIDTH: u32 = 1280;
        const HEIGHT: u32 = 720;
        const FPS: u32 = 60;
        const FRAMES: usize = 16;

        let mut capture =
            SyntheticCaptureSource::with_resolution(WIDTH, HEIGHT, FPS).expect("synthetic");
        capture.start().expect("start");

        let mut enc_cfg = EncodeConfig::low_latency(WIDTH, HEIGHT, FPS, VideoCodec::Hevc);
        enc_cfg.bitrate_bps = 16_000_000;
        enc_cfg.chroma_format = ChromaFormat::Yuv420;
        enc_cfg.bit_depth = BitDepth::Bit10;
        enc_cfg.hdr = hdr;

        let mut encoder = MacVideoToolboxEncoder::new(enc_cfg).expect("HEVC 10-bit encoder");
        assert_eq!(
            encoder.effective_bit_depth(),
            BitDepth::Bit10,
            "expected Apple Silicon VideoToolbox to activate 10-bit Main10 (hdr={hdr})"
        );

        let mut dec_cfg = DecodeConfig::low_latency(WIDTH, HEIGHT, VideoCodec::Hevc);
        dec_cfg.output_format = PixelFormat::P010;
        dec_cfg.bit_depth = BitDepth::Bit10;
        dec_cfg.hdr = hdr;
        let mut decoder = MacVideoToolboxDecoder::new(dec_cfg).expect("HEVC 10-bit decoder");

        let mut enc_us = Vec::with_capacity(FRAMES);
        let mut dec_us = Vec::with_capacity(FRAMES);
        let mut bind_us = Vec::with_capacity(FRAMES);
        let mut psnrs = Vec::new();
        let mut dec_fourcc = 0u32;

        for idx in 0..FRAMES {
            let cpu = capture
                .next_frame(Duration::from_millis(50))
                .expect("frame");
            let bgra = cpu.surface.read_bgra().expect("bgra");
            let p010 = Arc::new(
                MacSurface::from_bgra_as_p010(WIDTH, HEIGHT, &bgra, hdr).expect("P010 MacSurface"),
            );
            let frame = CapturedFrame {
                pixel_format: PixelFormat::P010,
                surface: p010,
                ..cpu
            };

            let slices = encoder.encode_frame(&frame).expect("encode 10-bit");
            assert_eq!(slices.len(), 1);
            if idx == 0 {
                let ps = slices[0].parameter_sets.as_ref().expect("keyframe ps");
                let sps = parse_hevc_sps_info(&ps.sps).expect("parse HEVC 10-bit SPS");
                assert_eq!((sps.profile_idc, sps.chroma_format_idc), (2, 1));
                assert_eq!((sps.bit_depth_luma, sps.bit_depth_chroma), (10, 10));
            }
            enc_us.push(slices[0].encode_latency_us);

            let decoded = decoder
                .decode_slice(&slices[0])
                .expect("decode 10-bit")
                .expect("decoded 10-bit frame");
            dec_us.push(decoded.decode_latency_us);
            assert_eq!((decoded.width, decoded.height), (WIDTH, HEIGHT));
            assert!(decoded.surface.iosurface_id().is_some());

            dec_fourcc = decoded
                .surface
                .as_any()
                .downcast_ref::<MacSurface>()
                .expect("MacSurface")
                .cv_pixel_format_fourcc();

            let present = presenter
                .present_surface(decoded.surface.as_ref())
                .expect("Metal bind decoded 10-bit IOSurface");
            assert!(present.zero_copy);
            bind_us.push(present.bind_latency_us);

            if idx == 0 || idx == FRAMES - 1 {
                let dec_bgra = assert_rgba_matches_bgra(decoded.surface.as_ref(), "HEVC-10bit");
                let psnr = compute_rgb_psnr_db(&bgra, &dec_bgra);
                assert!(
                    psnr >= 26.0,
                    "HEVC 10-bit (hdr={hdr}) frame {idx}: PSNR {psnr:.2} dB too low"
                );
                psnrs.push(psnr);
            }
        }
        capture.stop().expect("stop");

        enc_us.sort_unstable();
        dec_us.sort_unstable();
        bind_us.sort_unstable();
        println!(
            "[macOS VideoToolbox HEVC 10-bit hdr={hdr} 1280x720] hw_enc={} hw_dec={} eff_depth={:?} \
             dec_fourcc={} | ENC p50={:.3}ms DEC p50={:.3}ms MetalBind p50={:.3}ms | PSNR={:.2}..{:.2} dB",
            encoder.is_hardware_accelerated(),
            decoder.is_hardware_accelerated(),
            encoder.effective_bit_depth(),
            fourcc_to_string(dec_fourcc),
            percentile_us(&enc_us, 50.0),
            percentile_us(&dec_us, 50.0),
            percentile_us(&bind_us, 50.0),
            psnrs.iter().copied().fold(f64::INFINITY, f64::min),
            psnrs.iter().copied().fold(0.0_f64, f64::max),
        );
    }

    #[test]
    fn macos_videotoolbox_hevc_10bit_and_hdr_roundtrip() {
        let presenter = MacMetalSurfacePresenter::new().expect("Metal presenter");
        run_hevc_10bit_case(&presenter, false);
        run_hevc_10bit_case(&presenter, true);
    }

    fn run_hevc_444_case(presenter: &MacMetalSurfacePresenter, bit_depth: BitDepth) {
        const WIDTH: u32 = 1280;
        const HEIGHT: u32 = 720;
        const FPS: u32 = 60;
        const FRAMES: usize = 12;

        let mut capture =
            SyntheticCaptureSource::with_resolution(WIDTH, HEIGHT, FPS).expect("synthetic");
        capture.start().expect("start");

        let mut enc_cfg = EncodeConfig::low_latency(WIDTH, HEIGHT, FPS, VideoCodec::Hevc);
        enc_cfg.bitrate_bps = 24_000_000;
        enc_cfg.chroma_format = ChromaFormat::Yuv444;
        enc_cfg.bit_depth = bit_depth;

        let mut encoder = MacVideoToolboxEncoder::new(enc_cfg).expect("HEVC 4:4:4 encoder");
        let mut dec_cfg = DecodeConfig::low_latency(WIDTH, HEIGHT, VideoCodec::Hevc);
        dec_cfg.output_format = PixelFormat::Bgra8;
        dec_cfg.chroma_format = encoder.effective_chroma_format();
        dec_cfg.bit_depth = encoder.effective_bit_depth();
        let mut decoder = MacVideoToolboxDecoder::new(dec_cfg).expect("HEVC 4:4:4 decoder");

        let mut enc_us = Vec::with_capacity(FRAMES);
        let mut dec_us = Vec::with_capacity(FRAMES);
        let mut psnrs = Vec::new();
        let mut dec_fourcc = 0u32;
        let mut sps_info = None;

        for idx in 0..FRAMES {
            let cpu = capture
                .next_frame(Duration::from_millis(50))
                .expect("frame");
            let bgra = cpu.surface.read_bgra().expect("bgra");
            let surface =
                Arc::new(MacSurface::from_bgra(WIDTH, HEIGHT, &bgra).expect("BGRA MacSurface"));
            let frame = CapturedFrame {
                pixel_format: PixelFormat::Bgra8,
                surface,
                ..cpu
            };

            let slices = encoder.encode_frame(&frame).expect("encode HEVC 4:4:4");
            assert_eq!(slices.len(), 1);
            if idx == 0
                && let Some(ps) = slices[0].parameter_sets.as_ref()
            {
                let parsed = parse_hevc_sps_info(&ps.sps).expect("parse HEVC 4:4:4 SPS");
                if encoder.effective_chroma_format() == ChromaFormat::Yuv444 {
                    assert_eq!(
                        parsed.chroma_format_idc, 3,
                        "effective Yuv444 must emit chroma_format_idc=3 in HEVC SPS: {parsed:?}"
                    );
                    assert_eq!(
                        parsed.profile_idc, 4,
                        "effective Yuv444 must emit HEVC RExt profile_idc=4: {parsed:?}"
                    );
                }
                assert_eq!(parsed.bit_depth_luma, encoder.effective_bit_depth().bits());
                sps_info = Some(parsed);
            }
            enc_us.push(slices[0].encode_latency_us);

            let decoded = decoder
                .decode_slice(&slices[0])
                .expect("decode HEVC 4:4:4")
                .expect("decoded 4:4:4 frame");
            dec_us.push(decoded.decode_latency_us);
            assert_eq!((decoded.width, decoded.height), (WIDTH, HEIGHT));
            assert!(decoded.surface.iosurface_id().is_some());

            dec_fourcc = decoded
                .surface
                .as_any()
                .downcast_ref::<MacSurface>()
                .expect("MacSurface")
                .cv_pixel_format_fourcc();

            let present = presenter
                .present_surface(decoded.surface.as_ref())
                .expect("Metal bind decoded 4:4:4 IOSurface");
            assert!(present.zero_copy);

            if idx == 0 || idx == FRAMES - 1 {
                let dec_bgra = assert_rgba_matches_bgra(decoded.surface.as_ref(), "HEVC-444");
                let psnr = compute_rgb_psnr_db(&bgra, &dec_bgra);
                assert!(
                    psnr >= 26.0,
                    "HEVC 4:4:4 ({bit_depth:?}) frame {idx}: PSNR {psnr:.2} dB too low"
                );
                psnrs.push(psnr);
            }
        }
        capture.stop().expect("stop");

        enc_us.sort_unstable();
        dec_us.sort_unstable();
        println!(
            "[macOS VideoToolbox HEVC 4:4:4 req={bit_depth:?}] hw_enc={} hw_dec={} eff_chroma={:?} \
             eff_depth={:?} sps={sps_info:?} dec_fourcc={} | ENC p50={:.3}ms DEC p50={:.3}ms | PSNR={:.2}..{:.2} dB",
            encoder.is_hardware_accelerated(),
            decoder.is_hardware_accelerated(),
            encoder.effective_chroma_format(),
            encoder.effective_bit_depth(),
            fourcc_to_string(dec_fourcc),
            percentile_us(&enc_us, 50.0),
            percentile_us(&dec_us, 50.0),
            psnrs.iter().copied().fold(f64::INFINITY, f64::min),
            psnrs.iter().copied().fold(0.0_f64, f64::max),
        );
    }

    #[test]
    fn macos_videotoolbox_hevc_444_roundtrip() {
        // H.264 4:4:4 / 10-bit must cleanly return Unsupported.
        let mut h264_444 = EncodeConfig::low_latency(1280, 720, 60, VideoCodec::H264);
        h264_444.chroma_format = ChromaFormat::Yuv444;
        assert!(matches!(
            MacVideoToolboxEncoder::new(h264_444),
            Err(HwError::Unsupported(_))
        ));

        let presenter = MacMetalSurfacePresenter::new().expect("Metal presenter");
        run_hevc_444_case(&presenter, BitDepth::Bit8);
        run_hevc_444_case(&presenter, BitDepth::Bit10);
    }

    #[test]
    fn macos_videotoolbox_ltr_hardware_recovery() {
        const WIDTH: u32 = 1280;
        const HEIGHT: u32 = 720;
        const FPS: u32 = 60;

        let (frames, _) = prepare_zero_copy_frames(WIDTH, HEIGHT, FPS, 8, PixelFormat::Nv12);

        let mut enc_cfg = EncodeConfig::low_latency(WIDTH, HEIGHT, FPS, VideoCodec::Hevc);
        enc_cfg.bitrate_bps = 12_000_000;
        let mut encoder = MacVideoToolboxEncoder::new(enc_cfg).expect("HEVC LTR encoder");
        let mut decoder =
            MacVideoToolboxDecoder::new(DecodeConfig::low_latency(WIDTH, HEIGHT, VideoCodec::Hevc))
                .expect("HEVC LTR decoder");

        // Frame 0: mark LTR slot 0 (auto-upgrades session to Apple Silicon hardware LTR).
        let s0 = encoder
            .encode_frame_with_ltr(&frames[0], Some(0), None)
            .expect("encode LTR frame 0");
        assert!(s0[0].is_keyframe && s0[0].is_ltr);
        let _ = decoder
            .decode_slice(&s0[0])
            .expect("decode f0")
            .expect("d0");

        // Frame 1 decoded; frames 2..4 simulated dropped in transit!
        let s1 = encoder.encode_frame(&frames[1]).expect("encode f1");
        let _ = decoder
            .decode_slice(&s1[0])
            .expect("decode f1")
            .expect("d1");
        for frame in &frames[2..5] {
            let _dropped = encoder.encode_frame(frame).expect("encode dropped");
        }

        // Frame 5: recover from LTR slot 0!
        let s5 = encoder
            .encode_frame_with_ltr(&frames[5], None, Some(0))
            .expect("encode LTR recovery f5");
        let d5 = decoder
            .decode_slice(&s5[0])
            .expect("decode LTR recovery f5")
            .expect("d5");
        let ref5 = frames[5].surface.read_bgra().expect("ref5");
        let dec5 = d5.surface.read_bgra().expect("dec5");
        let psnr5 = compute_rgb_psnr_db(&ref5, &dec5);
        assert!(
            psnr5 >= 25.0,
            "VideoToolbox LTR recovery frame PSNR {psnr5:.2} dB too low"
        );
        if encoder.is_ltr_enabled() {
            assert!(
                !s5[0].is_keyframe,
                "hardware LTR recovery with acknowledged slot 0 should emit non-IDR P-frame"
            );
        }

        // Also verify explicit up-front LTR constructor works cleanly.
        let ltr_enc = MacVideoToolboxEncoder::new_with_hardware_ltr(EncodeConfig::low_latency(
            WIDTH,
            HEIGHT,
            FPS,
            VideoCodec::Hevc,
        ))
        .expect("new_with_hardware_ltr");
        assert!(ltr_enc.is_hardware_accelerated());

        println!(
            "[macOS VideoToolbox LTR Recovery] vt_ltr_enabled={} recovery_is_idr={} recovery_bytes={} recovery_psnr={:.2}dB",
            encoder.is_ltr_enabled(),
            s5[0].is_keyframe,
            s5[0].payload.len(),
            psnr5,
        );
    }

    #[test]
    fn macos_videotoolbox_multislice_encode_and_decoder_reassembly() {
        const WIDTH: u32 = 1280;
        const HEIGHT: u32 = 720;
        const FPS: u32 = 60;

        let (frames, _) = prepare_zero_copy_frames(WIDTH, HEIGHT, FPS, 5, PixelFormat::Nv12);

        // 1. Multi-slice H.264 encode + MacVideoToolboxDecoder slice reassembly roundtrip.
        let mut h264_cfg = EncodeConfig::low_latency(WIDTH, HEIGHT, FPS, VideoCodec::H264);
        h264_cfg.bitrate_bps = 12_000_000;
        h264_cfg.slice_count = 4;
        let mut h264_enc = MacVideoToolboxEncoder::new(h264_cfg).expect("H264 multi-slice enc");
        let mut h264_dec =
            MacVideoToolboxDecoder::new(DecodeConfig::low_latency(WIDTH, HEIGHT, VideoCodec::H264))
                .expect("H264 multi-slice dec");

        let mut max_slices_seen = 0usize;
        for frame in &frames {
            let slices = h264_enc.encode_frame(frame).expect("encode h264 slices");
            assert!(!slices.is_empty());
            max_slices_seen = max_slices_seen.max(slices.len());
            let mut decoded = None;
            for (i, sl) in slices.iter().enumerate() {
                assert_eq!(sl.slice_id, i as u8);
                assert_eq!(sl.slice_count, slices.len() as u8);
                let out = h264_dec.decode_slice(sl).expect("decode slice");
                if i + 1 < slices.len() {
                    assert!(out.is_none());
                } else {
                    decoded = out;
                }
            }
            let d = decoded.expect("final slice must emit decoded frame");
            assert_eq!((d.width, d.height), (WIDTH, HEIGHT));
        }

        // 2. Verify MacVideoToolboxDecoder multi-slice reassembly across split Annex-B slices
        // (matching multi-slice streams from Windows Direct NVENC).
        let mut hevc_enc = MacVideoToolboxEncoder::new(EncodeConfig::low_latency(
            WIDTH,
            HEIGHT,
            FPS,
            VideoCodec::Hevc,
        ))
        .expect("hevc enc");
        let s0 = hevc_enc.encode_frame(&frames[0]).expect("encode hevc f0");
        let mut reasm_dec =
            MacVideoToolboxDecoder::new(DecodeConfig::low_latency(WIDTH, HEIGHT, VideoCodec::Hevc))
                .expect("reasm HEVC dec");
        let ps0 = s0[0].parameter_sets.as_ref().expect("ps0");
        let mut sl_ps = s0[0].clone();
        sl_ps.slice_id = 0;
        sl_ps.slice_count = 2;
        sl_ps.payload = ps0.to_annex_b();
        let mut sl_vcl = s0[0].clone();
        sl_vcl.slice_id = 1;
        sl_vcl.slice_count = 2;
        sl_vcl.parameter_sets = None;
        sl_vcl.payload = s0[0].payload[sl_ps.payload.len()..].to_vec();
        assert!(
            reasm_dec
                .decode_slice(&sl_ps)
                .expect("decode slice 0/2")
                .is_none()
        );
        let reasm_out = reasm_dec
            .decode_slice(&sl_vcl)
            .expect("decode slice 1/2")
            .expect("slice 1/2 must emit decoded frame");
        assert_eq!((reasm_out.width, reasm_out.height), (WIDTH, HEIGHT));

        println!(
            "[macOS VideoToolbox Multi-Slice] h264_max_slices={max_slices_seen} multi_slice_reasm=ok"
        );
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn macos_metal_gpu_hybrid_mask_and_cas_compose() {
        const WIDTH: u32 = 1920;
        const HEIGHT: u32 = 1080;
        const TILE: u32 = 64;

        let presenter = MacMetalSurfacePresenter::new().expect("Metal presenter");

        // Build a synthetic NV12 IOSurface with crisp high-contrast edges for video tiles.
        let mut video_bgra = vec![0u8; (WIDTH * HEIGHT * 4) as usize];
        for y in 0..HEIGHT {
            for x in 0..WIDTH {
                let o = ((y * WIDTH + x) * 4) as usize;
                let stripe = ((x / 8) ^ (y / 8)) & 1;
                let v = if stripe == 0 { 60u8 } else { 200u8 };
                video_bgra[o] = v; // B
                video_bgra[o + 1] = 120; // G
                video_bgra[o + 2] = 255 - v; // R
                video_bgra[o + 3] = 255;
            }
        }
        let nv12_surf =
            MacSurface::from_bgra_as_nv12(WIDTH, HEIGHT, &video_bgra).expect("NV12 IOSurface");

        // Build crisp lossless RGBA overlay with a distinct unmistakable pattern.
        let mut lossless_rgba = vec![0u8; (WIDTH * HEIGHT * 4) as usize];
        for y in 0..HEIGHT {
            for x in 0..WIDTH {
                let o = ((y * WIDTH + x) * 4) as usize;
                lossless_rgba[o] = (x & 0xFF) as u8;
                lossless_rgba[o + 1] = (y & 0xFF) as u8;
                lossless_rgba[o + 2] = 0x5A;
                lossless_rgba[o + 3] = 0xFF;
            }
        }

        // R8UI hybrid tile mask: left half sharp lossless (0), right half hardware video (1).
        let cols = WIDTH.div_ceil(TILE);
        let rows = HEIGHT.div_ceil(TILE);
        let mut mask = vec![0u8; (cols * rows) as usize];
        for ty in 0..rows {
            for tx in 0..cols {
                mask[(ty * cols + tx) as usize] = u8::from(tx >= cols / 2);
            }
        }

        // Warm up GPU pipeline once.
        let mut out_rgba = vec![0u8; (WIDTH * HEIGHT * 4) as usize];
        let warm = presenter
            .compose_hybrid_cas(
                &nv12_surf,
                Some(&lossless_rgba),
                Some((&mask, cols, rows, TILE)),
                0.35,
                Some(&mut out_rgba),
            )
            .expect("warmup GPU hybrid CAS compose");
        assert!(warm.zero_copy);
        assert!(warm.cas_applied);
        assert!(warm.hybrid_mask_applied);
        assert_eq!(warm.sharp_tiles, (cols / 2) * rows);
        assert_eq!(warm.video_tiles, (cols - cols / 2) * rows);

        // Verify exact 0 pixel error on EVERY pixel in sharp lossless tiles (left half).
        let split_x = (cols / 2) * TILE;
        let mut sharp_err = 0usize;
        for y in 0..HEIGHT {
            for x in 0..split_x {
                let o = ((y * WIDTH + x) * 4) as usize;
                if out_rgba[o..o + 4] != lossless_rgba[o..o + 4] {
                    sharp_err += 1;
                }
            }
        }
        assert_eq!(
            sharp_err, 0,
            "Metal R8UI mask=0 lossless tiles must be bit-exact (got {sharp_err} pixel errors)"
        );

        // Verify CAS actually sharpens video edges vs cas_sharpness=0.0 on the right half.
        let mut out_no_cas = vec![0u8; (WIDTH * HEIGHT * 4) as usize];
        let no_cas = presenter
            .compose_hybrid_cas(
                &nv12_surf,
                Some(&lossless_rgba),
                Some((&mask, cols, rows, TILE)),
                0.0,
                Some(&mut out_no_cas),
            )
            .expect("compose without CAS");
        assert!(!no_cas.cas_applied);
        let mut cas_changed_video_px = 0usize;
        for y in 0..HEIGHT {
            for x in split_x..WIDTH {
                let o = ((y * WIDTH + x) * 4) as usize;
                if out_rgba[o..o + 3] != out_no_cas[o..o + 3] {
                    cas_changed_video_px += 1;
                }
            }
        }
        assert!(
            cas_changed_video_px > 10_000,
            "CAS must sharpen high-contrast video edges (changed={cas_changed_video_px})"
        );

        // Measure 30 steady-state GPU-only frames (no CPU readback) + NEON read_rgba_into timing.
        let mut gpu_us = Vec::with_capacity(30);
        for _ in 0..30 {
            let t = presenter
                .compose_hybrid_cas(
                    &nv12_surf,
                    Some(&lossless_rgba),
                    Some((&mask, cols, rows, TILE)),
                    0.35,
                    None,
                )
                .expect("steady GPU compose");
            assert!(t.zero_copy);
            gpu_us.push(t.gpu_compose_us);
        }
        gpu_us.sort_unstable();
        println!(
            "[macOS Metal Hybrid Mask + CAS 1920x1080] device=\"{}\" zero_copy=true \
             sharp_tiles={} video_tiles={} sharp_px_err=0 cas_changed_px={} \
             gpu_p50={}us gpu_p99={}us",
            presenter.device_name(),
            warm.sharp_tiles,
            warm.video_tiles,
            cas_changed_video_px,
            gpu_us[gpu_us.len() / 2],
            gpu_us[(gpu_us.len() * 99) / 100],
        );
    }

    #[test]
    fn macos_p010_neon_rgba_and_bgra_exact_match_and_metal_cas() {
        // Non-multiple-of-16 width (338 = 21*16 + 2) exercises both the 16-pixel ARM64 NEON body
        // and the scalar tail on every scanline!
        const WIDTH: u32 = 338;
        const HEIGHT: u32 = 180;
        let mut src_bgra = vec![0u8; (WIDTH * HEIGHT * 4) as usize];
        for y in 0..HEIGHT {
            for x in 0..WIDTH {
                let off = ((y * WIDTH + x) * 4) as usize;
                let band = (x * 4) / WIDTH;
                let px: [u8; 4] = match band {
                    0 => [24, 32, 232, 255],  // Red
                    1 => [32, 224, 28, 255],  // Green
                    2 => [236, 40, 24, 255],  // Blue
                    _ => [240, 240, 240, 255], // Near-white
                };
                src_bgra[off..off + 4].copy_from_slice(&px);
            }
        }

        let p010 =
            MacSurface::from_bgra_as_p010(WIDTH, HEIGHT, &src_bgra, false).expect("create P010");
        assert!(p010.is_zero_copy_gpu());
        assert!(p010.iosurface_id().is_some());

        let mut rgba = vec![0u8; src_bgra.len()];
        let mut bgra = vec![0u8; src_bgra.len()];
        p010.read_rgba_into(&mut rgba).expect("P010 NEON read_rgba_into");
        p010.read_bgra_into(&mut bgra).expect("P010 NEON read_bgra_into");

        // RGBA and BGRA must be exact channel-swapped mirrors with alpha == 255 across NEON + tail.
        for px in 0..(WIDTH * HEIGHT) as usize {
            let o = px * 4;
            assert_eq!(rgba[o], bgra[o + 2], "R channel mismatch at px {px}");
            assert_eq!(rgba[o + 1], bgra[o + 1], "G channel mismatch at px {px}");
            assert_eq!(rgba[o + 2], bgra[o], "B channel mismatch at px {px}");
            assert_eq!(rgba[o + 3], 255);
            assert_eq!(bgra[o + 3], 255);
        }

        // Verify accurate color reproduction on all 4 vertical color bands (including right tail).
        let sample_px = |x: u32, y: u32| -> [u8; 4] {
            let o = ((y * WIDTH + x) * 4) as usize;
            [rgba[o], rgba[o + 1], rgba[o + 2], rgba[o + 3]]
        };
        let red = sample_px(20, 90);
        let green = sample_px(110, 90);
        let blue = sample_px(200, 90);
        let white_tail = sample_px(WIDTH - 1, 90);
        assert!(red[0] > 200 && red[1] < 60 && red[2] < 60, "bad red: {red:?}");
        assert!(green[1] > 195 && green[0] < 60 && green[2] < 60, "bad green: {green:?}");
        assert!(blue[2] > 200 && blue[0] < 60 && blue[1] < 70, "bad blue: {blue:?}");
        assert!(
            white_tail[0] > 220 && white_tail[1] > 220 && white_tail[2] > 220,
            "bad white tail: {white_tail:?}"
        );

        // Verify Metal GPU CAS directly over the zero-copy P010 IOSurface!
        let presenter = MacMetalSurfacePresenter::new().expect("Metal presenter");
        let mut metal_rgba = vec![0u8; src_bgra.len()];
        let timing = presenter
            .compose_hybrid_cas(&p010, None, None, 0.3, Some(&mut metal_rgba))
            .expect("Metal P010 CAS compose");
        assert!(timing.zero_copy);
        assert!(timing.cas_applied);
        assert_eq!(metal_rgba.len(), src_bgra.len());
    }

    #[test]
    fn mac_videotoolbox_encoder_reconfigure_resolution_grow_and_shrink_roundtrip() {
        let make_frame = |w: u32, h: u32, fill: [u8; 4], fid: u64| -> CapturedFrame {
            let mut bgra = vec![0u8; (w * h * 4) as usize];
            for px in bgra.as_chunks_mut::<4>().0 {
                *px = fill;
            }
            let surf = MacSurface::from_bgra(w, h, &bgra).expect("create MacSurface");
            CapturedFrame {
                frame_id: fid,
                capture_ts_us: fid * 16_667,
                width: w,
                height: h,
                pixel_format: PixelFormat::Bgra8,
                dirty_rects: Vec::new(),
                move_rects: Vec::new(),
                surface: Arc::new(surf),
                is_idle: false,
            }
        };

        let mut enc = MacVideoToolboxEncoder::new(EncodeConfig::low_latency(
            320,
            240,
            60,
            VideoCodec::Hevc,
        ))
        .expect("create VideoToolbox HEVC encoder");
        let mut dec = MacVideoToolboxDecoder::new(DecodeConfig::low_latency(
            320,
            240,
            VideoCodec::Hevc,
        ))
        .expect("create VideoToolbox HEVC decoder");

        // 1. Encode + decode at 320x240.
        let s0 = enc
            .encode_frame(&make_frame(320, 240, [0x20, 0xA0, 0x40, 0xFF], 1))
            .expect("encode 320x240");
        assert!(!s0.is_empty());
        assert!(s0[0].is_keyframe);
        let d0 = dec.decode_slice(&s0[0]).expect("decode 320x240").expect("frame 0");
        assert_eq!((d0.width, d0.height), (320, 240));

        // 2. Grow mid-stream to 640x360 -> must recreate VTCompressionSession and emit IDR.
        enc.reconfigure_resolution(640, 360)
            .expect("reconfigure_resolution grow 640x360");
        assert_eq!((enc.config().width, enc.config().height), (640, 360));
        let s1 = enc
            .encode_frame(&make_frame(640, 360, [0xE0, 0x30, 0x20, 0xFF], 2))
            .expect("encode 640x360");
        assert!(!s1.is_empty());
        assert!(s1[0].is_keyframe, "first frame after resize must be a keyframe");
        let d1 = dec.decode_slice(&s1[0]).expect("decode 640x360").expect("frame 1");
        assert_eq!((d1.width, d1.height), (640, 360));

        // 3. Shrink mid-stream to 256x192 -> must emit IDR and decode cleanly at 256x192.
        enc.reconfigure_resolution(256, 192)
            .expect("reconfigure_resolution shrink 256x192");
        assert_eq!((enc.config().width, enc.config().height), (256, 192));
        let enc_dyn: &dyn HardwareVideoEncoder = &enc;
        assert_eq!(enc_dyn.effective_chroma_format(), enc.config().chroma_format);
        assert_eq!(enc_dyn.effective_bit_depth(), enc.config().bit_depth);
        let s2 = enc
            .encode_frame(&make_frame(256, 192, [0x20, 0x40, 0xE0, 0xFF], 3))
            .expect("encode 256x192");
        assert!(!s2.is_empty());
        assert!(s2[0].is_keyframe, "first frame after shrink must be a keyframe");
        let d2 = dec.decode_slice(&s2[0]).expect("decode 256x192").expect("frame 2");
        assert_eq!((d2.width, d2.height), (256, 192));

        // 4. Requesting 4:4:4 on H.264 is rejected cleanly, while HEVC 4:4:4 keeps
        //    `HardwareVideoEncoder::effective_chroma_format()` synchronized with `config()` both
        //    at creation and across `reconfigure_resolution` (never falsely advertising 4:4:4).
        let mut h264_444_req = EncodeConfig::low_latency(320, 240, 60, VideoCodec::H264);
        h264_444_req.chroma_format = ChromaFormat::Yuv444;
        assert!(matches!(
            MacVideoToolboxEncoder::new(h264_444_req),
            Err(HwError::Unsupported(_))
        ));

        let mut hevc_444_req = EncodeConfig::low_latency(320, 240, 60, VideoCodec::Hevc);
        hevc_444_req.chroma_format = ChromaFormat::Yuv444;
        let mut hevc_444_enc =
            MacVideoToolboxEncoder::new(hevc_444_req).expect("HEVC 4:4:4 or 4:2:0 fallback");
        let initial_eff_chroma = {
            let dyn_enc: &dyn HardwareVideoEncoder = &hevc_444_enc;
            assert_eq!(
                dyn_enc.effective_chroma_format(),
                hevc_444_enc.config().chroma_format
            );
            assert_eq!(
                dyn_enc.effective_bit_depth(),
                hevc_444_enc.config().bit_depth
            );
            dyn_enc.effective_chroma_format()
        };
        if hevc_444_enc.reconfigure_resolution(640, 360).is_ok() {
            let dyn_enc: &dyn HardwareVideoEncoder = &hevc_444_enc;
            assert_eq!(dyn_enc.effective_chroma_format(), initial_eff_chroma);
            assert_eq!(hevc_444_enc.config().chroma_format, initial_eff_chroma);
        }
        let _ = hevc_444_enc.data_rate_limits_applied();
        let _ = enc.data_rate_limits_applied();
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn macos_metal_zero_copy_iosurface_output_ring_and_display_link_vblank() {
        const WIDTH: u32 = 640;
        const HEIGHT: u32 = 360;
        const TILE: u32 = 32;
        let cols = WIDTH.div_ceil(TILE);
        let rows = HEIGHT.div_ceil(TILE);

        let presenter = MacMetalSurfacePresenter::new().expect("Metal presenter");
        let mut video_bgra = vec![0u8; (WIDTH * HEIGHT * 4) as usize];
        for px in video_bgra.as_chunks_mut::<4>().0 {
            *px = [0x30, 0x80, 0xD0, 0xFF];
        }
        let nv12 = MacSurface::from_bgra_as_nv12(WIDTH, HEIGHT, &video_bgra).expect("nv12 surface");

        let mut sharp_rgba = vec![0u8; (WIDTH * HEIGHT * 4) as usize];
        for px in sharp_rgba.as_chunks_mut::<4>().0 {
            *px = [0xFA, 0x22, 0x44, 0xFF];
        }
        let mut mask = vec![1u8; (cols * rows) as usize];
        // Mark top-left tile as bit-exact lossless sharp text tile (mask == 0).
        mask[0] = 0;

        let (out_surface, timing) = presenter
            .compose_hybrid_cas_to_surface(
                &nv12,
                Some(&sharp_rgba),
                Some((&mask, cols, rows, TILE)),
                0.18,
            )
            .expect("zero-copy IOSurface output compose");
        assert!(timing.zero_copy);
        assert_eq!(timing.readback_us, 0, "GPU surface output must avoid CPU readback");
        assert!(timing.cas_applied);
        assert!(timing.hybrid_mask_applied);
        assert_eq!((out_surface.width(), out_surface.height()), (WIDTH, HEIGHT));
        assert_eq!(out_surface.pixel_format(), PixelFormat::Bgra8);
        assert!(out_surface.is_zero_copy_gpu());
        assert!(out_surface.iosurface_id().is_some());

        // Spot-check bit-exact lossless tile preservation when explicitly read back.
        let readback_rgba = out_surface.read_rgba().expect("readback out_surface");
        assert_eq!(&readback_rgba[0..4], &[0xFA, 0x22, 0x44, 0xFF]);

        // Lease-safety regression: retaining all 6 ring outputs simultaneously must cause the 7th
        // compose to return Err without overwriting any retained frame's pixels; dropping 1 slot
        // must immediately restore zero-copy composition.
        let mut retained = vec![out_surface];
        let mut expected_first_px = vec![[0xFAu8, 0x22, 0x44, 0xFF]];
        for step in 1u8..6 {
            let color = [0x20u8 + step * 30, 0x40 + step * 20, 0x90, 0xFF];
            for px in sharp_rgba.as_chunks_mut::<4>().0 {
                *px = color;
            }
            let (surf, t) = presenter
                .compose_hybrid_cas_to_surface(
                    &nv12,
                    Some(&sharp_rgba),
                    Some((&mask, cols, rows, TILE)),
                    0.0,
                )
                .expect("acquire free ring slot");
            assert_eq!(t.readback_us, 0);
            retained.push(surf);
            expected_first_px.push(color);
        }
        // All 6 slots are leased -> 7th compose (and desktop BGRA upload) must refuse to overwrite!
        for px in sharp_rgba.as_chunks_mut::<4>().0 {
            *px = [0x11, 0x22, 0x33, 0xFF];
        }
        assert!(
            presenter
                .compose_hybrid_cas_to_surface(
                    &nv12,
                    Some(&sharp_rgba),
                    Some((&mask, cols, rows, TILE)),
                    0.0,
                )
                .is_err(),
            "presenter must refuse to overwrite leased Metal output ring surfaces"
        );
        assert!(
            presenter
                .present_bgra_to_surface(&video_bgra, WIDTH, HEIGHT)
                .is_err(),
            "desktop BGRA upload must respect active Metal output ring leases"
        );
        // Regression for failed resolution switch (A -> B invalid mask -> A): a failed compose
        // attempt at a different size must NEVER reset the active ring's lease generation.
        let size_b_bgra = vec![0x55u8; 320 * 180 * 4];
        let nv12_b = MacSurface::from_bgra_as_nv12(320, 180, &size_b_bgra).expect("size B nv12");
        assert!(
            presenter
                .compose_hybrid_cas_to_surface(
                    &nv12_b,
                    Some(&size_b_bgra),
                    Some((&[], 10, 6, TILE)), // invalid mask length -> fails before ring realloc
                    0.0,
                )
                .is_err(),
            "invalid mask on size B must fail"
        );
        assert!(
            presenter
                .compose_hybrid_cas_to_surface(
                    &nv12,
                    Some(&sharp_rgba),
                    Some((&mask, cols, rows, TILE)),
                    0.0,
                )
                .is_err(),
            "returning to size A after failed size B must preserve all 6 size-A leases"
        );
        // Verify all 6 previously retained surfaces are completely intact.
        for (surf, expected) in retained.iter().zip(expected_first_px.iter()) {
            let px = surf.read_rgba().expect("read retained surface");
            assert_eq!(&px[0..4], expected);
        }
        // Drop one leased surface -> next compose succeeds cleanly.
        let _ = retained.pop();
        let (reused, _) = presenter
            .compose_hybrid_cas_to_surface(
                &nv12,
                Some(&sharp_rgba),
                Some((&mask, cols, rows, TILE)),
                0.0,
            )
            .expect("freed ring slot must be reusable");
        assert_eq!(&reused.read_rgba().expect("reused px")[0..4], &[0x11, 0x22, 0x33, 0xFF]);

        // Refresh rate & hardware 4:4:4 capability probes must complete cleanly.
        let hz = unbezel_stream_hw::local_display_refresh_hz();
        assert!((24..=240).contains(&hz), "unexpected refresh hz: {hz}");
        let _ = unbezel_stream_hw::has_hardware_hevc_444_encoder();
        let _ = unbezel_stream_hw::has_hardware_hevc_444_decoder();

        // Hardware CVDisplayLink VBlank tracker should report sane display period when display is active.
        if let Ok(dl) = unbezel_stream_hw::MacDisplayLinkVblank::new() {
            let (_live, next_vb, period_us) = dl.predict_next_vblank_us();
            assert!(next_vb > 0);
            assert!(
                (2_000..=100_000).contains(&period_us),
                "unexpected CVDisplayLink period_us={period_us}"
            );
        }
    }
}

#[test]
fn p0_p1_encode_and_capture_defaults_use_infinite_gop_and_low_queue_depth() {
    let enc = EncodeConfig::low_latency(1920, 1080, 60, VideoCodec::Hevc);
    assert_eq!(
        enc.max_keyframe_interval, 0,
        "low-latency streaming must use Infinite GOP (IDR on demand) to eliminate periodic blur"
    );
    let cap = CaptureConfig::default();
    assert_eq!(
        cap.queue_depth, 2,
        "capture queue_depth should stay at 2 to avoid stale frame buffering"
    );
    let hz = unbezel_stream_hw::local_display_refresh_hz();
    assert!((24..=240).contains(&hz));
}

fn make_unique_bgra_pattern(width: u32, height: u32) -> Vec<u8> {
    let mut out = vec![0u8; (width as usize) * (height as usize) * 4];
    for y in 0..height {
        for x in 0..width {
            let off = ((y * width + x) as usize) * 4;
            out[off] = ((x * 7 + y * 3) & 0xFF) as u8;
            out[off + 1] = ((x * 5 + y * 11 + 17) & 0xFF) as u8;
            out[off + 2] = ((x * 13 + y * 2 + 53) & 0xFF) as u8;
            out[off + 3] = 0xFF;
        }
    }
    out
}

fn pixel_inside_any(x: u32, y: u32, width: u32, height: u32, rects: &[DirtyRect]) -> bool {
    rects.iter().any(|r| {
        r.clamp_to(width, height).is_some_and(|c| {
            x >= c.x && x < c.x + c.width && y >= c.y && y < c.y + c.height
        })
    })
}

#[derive(Debug)]
struct MinimalDefaultSurface {
    width: u32,
    height: u32,
    bgra: Vec<u8>,
}

impl FrameSurface for MinimalDefaultSurface {
    fn width(&self) -> u32 {
        self.width
    }

    fn height(&self) -> u32 {
        self.height
    }

    fn pixel_format(&self) -> PixelFormat {
        PixelFormat::Bgra8
    }

    fn native_handle(&self) -> NativeSurfaceHandle {
        NativeSurfaceHandle::CpuBuffer
    }

    fn read_bgra_into(&self, dst: &mut [u8]) -> HwResult<()> {
        if dst.len() < self.bgra.len() {
            return Err(HwError::InvalidInput("dst too small".to_owned()));
        }
        dst[..self.bgra.len()].copy_from_slice(&self.bgra);
        Ok(())
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

#[test]
fn cpu_surface_read_bgra_rects_updates_only_clamped_regions() {
    const W: u32 = 64;
    const H: u32 = 48;
    const SENTINEL: [u8; 4] = [0xA5, 0x5A, 0x3C, 0xC3];

    let src_bgra = make_unique_bgra_pattern(W, H);
    let surface = CpuFrameSurface::from_bgra(W, H, src_bgra.clone()).expect("cpu surface");

    // Undersized destination must always fail, even with empty rects.
    let mut tiny = vec![0u8; (W * H * 4) as usize - 1];
    assert!(matches!(
        surface.read_bgra_rects_into(&mut tiny, &[]),
        Err(HwError::InvalidInput(_))
    ));

    // Empty rects and purely empty/OOB rects must leave destination untouched.
    let mut dst = vec![0u8; (W * H * 4) as usize];
    for px in dst.as_chunks_mut::<4>().0 {
        *px = SENTINEL;
    }
    surface.read_bgra_rects_into(&mut dst, &[]).expect("empty rects");
    assert!(dst.as_chunks::<4>().0.iter().all(|px| *px == SENTINEL));

    let noop_rects = [
        DirtyRect::new(0, 0, 0, 10),
        DirtyRect::new(5, 5, 10, 0),
        DirtyRect::new(W, 0, 8, 8),
        DirtyRect::new(0, H, 8, 8),
        DirtyRect::new(u32::MAX, u32::MAX, 16, 16),
    ];
    surface
        .read_bgra_rects_into(&mut dst, &noop_rects)
        .expect("noop rects");
    assert!(dst.as_chunks::<4>().0.iter().all(|px| *px == SENTINEL));

    // Mixed valid, overlapping, empty, OOB, and boundary-clamped rects.
    let rects = [
        DirtyRect::new(4, 6, 12, 8),
        DirtyRect::new(10, 10, 10, 6),       // overlaps first rect
        DirtyRect::new(W - 5, H - 4, 20, 9), // clamped to (59..64, 44..48)
        DirtyRect::new(20, 20, 0, 5),        // empty
        DirtyRect::new(W + 4, 2, 10, 10),    // completely OOB
    ];
    surface
        .read_bgra_rects_into(&mut dst, &rects)
        .expect("partial dirty-rect read");

    for y in 0..H {
        for x in 0..W {
            let off = ((y * W + x) as usize) * 4;
            if pixel_inside_any(x, y, W, H, &rects) {
                assert_eq!(
                    &dst[off..off + 4],
                    &src_bgra[off..off + 4],
                    "dirty pixel ({x},{y}) mismatch"
                );
            } else {
                assert_eq!(
                    &dst[off..off + 4],
                    &SENTINEL,
                    "clean pixel ({x},{y}) was unexpectedly modified"
                );
            }
        }
    }
}

#[test]
fn frame_surface_default_rects_and_scaled_readback_contract() {
    const W: u32 = 32;
    const H: u32 = 24;
    let src_bgra = make_unique_bgra_pattern(W, H);
    let surface = MinimalDefaultSurface {
        width: W,
        height: H,
        bgra: src_bgra.clone(),
    };

    // Default `read_bgra_rects_into` falls back to full `read_bgra_into`.
    let mut dst = vec![0xEEu8; (W * H * 4) as usize];
    surface
        .read_bgra_rects_into(&mut dst, &[DirtyRect::new(2, 2, 4, 4)])
        .expect("default read_bgra_rects_into");
    assert_eq!(dst, src_bgra);

    // Default `read_rgba_scaled_into` validates arguments and returns `Ok(false)`.
    let mut scaled_buf = vec![0x77u8; 16 * 12 * 4];
    let handled = surface
        .read_rgba_scaled_into(16, 12, &mut scaled_buf)
        .expect("default read_rgba_scaled_into");
    assert!(!handled, "default impl must signal fallback with Ok(false)");
    assert!(
        scaled_buf.iter().all(|&b| b == 0x77),
        "default fallback must not overwrite caller buffer"
    );

    assert!(matches!(
        surface.read_rgba_scaled_into(0, 12, &mut scaled_buf),
        Err(HwError::InvalidInput(_))
    ));
    assert!(matches!(
        surface.read_rgba_scaled_into(16, 0, &mut scaled_buf),
        Err(HwError::InvalidInput(_))
    ));
    let mut short_buf = vec![0u8; 16 * 12 * 4 - 1];
    assert!(matches!(
        surface.read_rgba_scaled_into(16, 12, &mut short_buf),
        Err(HwError::InvalidInput(_))
    ));

    // `CpuFrameSurface` inherits the `Ok(false)` fallback contract for hardware scaling.
    let cpu = CpuFrameSurface::from_bgra(W, H, src_bgra).expect("cpu surface");
    assert!(
        !cpu.read_rgba_scaled_into(16, 12, &mut scaled_buf)
            .expect("cpu scaled fallback")
    );
}

#[cfg(target_os = "macos")]
#[test]
fn macos_surface_read_bgra_rects_partial_strided_and_fallbacks() {
    use unbezel_stream_hw::mac::MacSurface;

    // Odd non-16-aligned width forces CoreVideo `bytesPerRow > width * 4`, verifying strided copy.
    const W: u32 = 67;
    const H: u32 = 43;
    const SENTINEL: [u8; 4] = [0x11, 0x22, 0x33, 0x44];

    let src_bgra = make_unique_bgra_pattern(W, H);
    let mac_bgra = MacSurface::from_bgra(W, H, &src_bgra).expect("MacSurface BGRA");

    // Undersized buffer rejected even when rects is empty.
    let mut short = vec![0u8; (W * H * 4) as usize - 4];
    assert!(matches!(
        mac_bgra.read_bgra_rects_into(&mut short, &[]),
        Err(HwError::InvalidInput(_))
    ));

    // Empty and completely OOB rects leave dst untouched.
    let mut dst = vec![0u8; (W * H * 4) as usize];
    for px in dst.as_chunks_mut::<4>().0 {
        *px = SENTINEL;
    }
    mac_bgra
        .read_bgra_rects_into(&mut dst, &[])
        .expect("empty rects");
    assert!(dst.as_chunks::<4>().0.iter().all(|px| *px == SENTINEL));

    // Small + boundary-clamped dirty rects (< 75% area) copy ONLY dirty regions.
    let partial_rects = [
        DirtyRect::new(3, 5, 11, 7),
        DirtyRect::new(W - 6, H - 5, 30, 20), // clamped to right/bottom border
        DirtyRect::new(10, 10, 0, 8),         // empty
        DirtyRect::new(W, 0, 12, 12),         // OOB
    ];
    mac_bgra
        .read_bgra_rects_into(&mut dst, &partial_rects)
        .expect("mac partial dirty-rect read");

    for y in 0..H {
        for x in 0..W {
            let off = ((y * W + x) as usize) * 4;
            if pixel_inside_any(x, y, W, H, &partial_rects) {
                assert_eq!(
                    &dst[off..off + 4],
                    &src_bgra[off..off + 4],
                    "mac dirty pixel ({x},{y}) mismatch"
                );
            } else {
                assert_eq!(
                    &dst[off..off + 4],
                    &SENTINEL,
                    "mac clean pixel ({x},{y}) was modified"
                );
            }
        }
    }

    // Large coverage (>= 75% area) falls back cleanly to full readback.
    let mut full_dst = vec![0u8; (W * H * 4) as usize];
    mac_bgra
        .read_bgra_rects_into(&mut full_dst, &[DirtyRect::new(0, 0, W, H)])
        .expect("mac full-coverage fallback");
    assert_eq!(full_dst, src_bgra);

    // Non-BGRA (NV12) surface falls back cleanly to full NV12->BGRA readback.
    let nv12_src = make_unique_bgra_pattern(64, 48);
    let mac_nv12 = MacSurface::from_bgra_as_nv12(64, 48, &nv12_src).expect("MacSurface NV12");
    let expected_nv12_bgra = mac_nv12.read_bgra().expect("nv12 full read_bgra");
    let mut nv12_rects_dst = vec![0x99u8; 64 * 48 * 4];
    mac_nv12
        .read_bgra_rects_into(&mut nv12_rects_dst, &[DirtyRect::new(0, 0, 8, 8)])
        .expect("nv12 fallback read_bgra_rects_into");
    assert_eq!(nv12_rects_dst, expected_nv12_bgra);

    // `MacSurface::read_rgba_scaled_into` follows the `Ok(false)` fallback contract.
    let mut scaled = vec![0u8; 32 * 24 * 4];
    assert!(
        !mac_bgra
            .read_rgba_scaled_into(32, 24, &mut scaled)
            .expect("mac scaled fallback")
    );
    assert!(matches!(
        mac_bgra.read_rgba_scaled_into(0, 24, &mut scaled),
        Err(HwError::InvalidInput(_))
    ));
}

#[test]
fn encoder_max_ltr_slots_enforces_physical_caps_without_modulo_aliasing() {
    let mut capture =
        SyntheticCaptureSource::with_resolution(160, 120, 60).expect("synthetic capture");
    capture.start().expect("start capture");

    let enc_cfg = EncodeConfig::low_latency(160, 120, 60, VideoCodec::Hevc);

    // Default `SyntheticVideoEncoder::new` keeps native LTR disabled (`0` slots).
    let default_enc = SyntheticVideoEncoder::new(enc_cfg.clone()).expect("default synth enc");
    assert!(!default_enc.supports_native_ltr());
    assert_eq!(default_enc.max_ltr_slots(), 0);

    // 1-slot physical cap: slot 0 works; slot 1 MUST NOT alias slot 0.
    let mut enc1 =
        SyntheticVideoEncoder::with_native_ltr_slots(enc_cfg.clone(), 1).expect("1-slot enc");
    let mut dec1 =
        SyntheticVideoDecoder::new(DecodeConfig::low_latency(160, 120, VideoCodec::Hevc))
            .expect("dec1");
    assert!(enc1.supports_native_ltr());
    assert_eq!(enc1.max_ltr_slots(), 1);

    let f0 = capture.next_frame(Duration::from_millis(50)).expect("f0");
    let s0 = enc1
        .encode_frame_with_ltr(&f0, Some(0), None)
        .expect("encode f0 slot 0");
    assert!(s0[0].is_keyframe && s0[0].is_ltr);
    let _ = dec1.decode_slice(&s0[0]).expect("decode f0");

    // Attempt to mark out-of-range slot 1 on a dropped P-frame: must NOT mark or overwrite slot 0!
    let f1 = capture.next_frame(Duration::from_millis(50)).expect("f1");
    let s1 = enc1
        .encode_frame_with_ltr(&f1, Some(1), None)
        .expect("encode f1 oob slot 1");
    assert!(!s1[0].is_keyframe);
    assert!(
        !s1[0].is_ltr,
        "out-of-range mark_ltr_slot=1 on 1-slot encoder must not claim LTR"
    );

    // Recovering from confirmed slot 0 must still decode bit-exact against f0 (proving f1 did NOT
    // alias/overwrite slot 0!).
    let f2 = capture.next_frame(Duration::from_millis(50)).expect("f2");
    let s2 = enc1
        .encode_frame_with_ltr(&f2, None, Some(0))
        .expect("recover slot 0");
    assert!(
        !s2[0].is_keyframe,
        "confirmed slot 0 must survive rejected out-of-range mark on slot 1"
    );
    let d2 = dec1
        .decode_slice(&s2[0])
        .expect("decode f2")
        .expect("decoded f2");
    assert_eq!(
        d2.surface.read_bgra().expect("d2 bgra"),
        f2.surface.read_bgra().expect("f2 bgra")
    );

    // Recovering from out-of-range slot 1 MUST fall back to IDR instead of aliasing slot 0.
    let f3 = capture.next_frame(Duration::from_millis(50)).expect("f3");
    let s3 = enc1
        .encode_frame_with_ltr(&f3, None, Some(1))
        .expect("recover oob slot 1");
    assert!(
        s3[0].is_keyframe,
        "out-of-range recover_ltr_slot=1 on 1-slot encoder must force IDR"
    );

    // 2-slot physical cap: slots 0 & 1 work independently; slot 2 is rejected without aliasing slot 0.
    let mut enc2 =
        SyntheticVideoEncoder::with_native_ltr_slots(enc_cfg, 2).expect("2-slot enc");
    let mut dec2 =
        SyntheticVideoDecoder::new(DecodeConfig::low_latency(160, 120, VideoCodec::Hevc))
            .expect("dec2");
    assert!(enc2.supports_native_ltr());
    assert_eq!(enc2.max_ltr_slots(), 2);

    let g0 = capture.next_frame(Duration::from_millis(50)).expect("g0");
    let gs0 = enc2
        .encode_frame_with_ltr(&g0, Some(0), None)
        .expect("g0 slot 0");
    assert!(gs0[0].is_keyframe && gs0[0].is_ltr);
    let _ = dec2.decode_slice(&gs0[0]).expect("decode g0");

    let g1 = capture.next_frame(Duration::from_millis(50)).expect("g1");
    let gs1 = enc2
        .encode_frame_with_ltr(&g1, Some(1), None)
        .expect("g1 slot 1");
    assert!(!gs1[0].is_keyframe && gs1[0].is_ltr);
    let _ = dec2.decode_slice(&gs1[0]).expect("decode g1");

    // Out-of-range mark slot 2 (dropped) must NOT overwrite slot 0.
    let g2 = capture.next_frame(Duration::from_millis(50)).expect("g2");
    let gs2 = enc2
        .encode_frame_with_ltr(&g2, Some(2), None)
        .expect("g2 oob slot 2");
    assert!(!gs2[0].is_ltr);

    // Recover from slot 0 (non-IDR, bit-exact) and then verify out-of-range slot 2 forces IDR.
    let g3 = capture.next_frame(Duration::from_millis(50)).expect("g3");
    let gs3 = enc2
        .encode_frame_with_ltr(&g3, None, Some(0))
        .expect("recover g3 from slot 0");
    assert!(!gs3[0].is_keyframe);
    let gd3 = dec2
        .decode_slice(&gs3[0])
        .expect("decode g3")
        .expect("decoded g3");
    assert_eq!(
        gd3.surface.read_bgra().expect("gd3 bgra"),
        g3.surface.read_bgra().expect("g3 bgra")
    );

    let g4 = capture.next_frame(Duration::from_millis(50)).expect("g4");
    let gs4 = enc2
        .encode_frame_with_ltr(&g4, None, Some(2))
        .expect("recover oob slot 2");
    assert!(gs4[0].is_keyframe);

    capture.stop().expect("stop capture");
}

#[cfg(target_os = "macos")]
#[test]
fn macos_encoder_max_ltr_slots_matches_ltr_capability() {
    use unbezel_stream_hw::mac::MacVideoToolboxEncoder;

    let cfg = EncodeConfig::low_latency(320, 180, 60, VideoCodec::Hevc);
    let non_ltr = MacVideoToolboxEncoder::new(cfg.clone()).expect("non-ltr vt encoder");
    if non_ltr.supports_native_ltr() {
        assert!(non_ltr.max_ltr_slots() > 0);
    } else {
        assert_eq!(non_ltr.max_ltr_slots(), 0);
    }

    let ltr =
        MacVideoToolboxEncoder::new_with_hardware_ltr(cfg).expect("hardware-ltr vt encoder");
    if ltr.supports_native_ltr() {
        assert_eq!(ltr.max_ltr_slots(), 16);
    } else {
        assert_eq!(ltr.max_ltr_slots(), 0);
    }
}

/// Guards against Apple `ColorSync`'s sRGB(2.2) <-> Rec.709(1.96) transfer mismatch (-12 / +12 RGB
/// mid-gray shift) that would otherwise appear as a faint color-difference scanline when lossless
/// `SettleRefine` tiles progressively overwrite hardware-encoded video frames.
#[cfg(target_os = "macos")]
#[test]
fn macos_srgb_bgra_and_nv12_video_roundtrip_match_lossless_without_gamma_shift() {
    use std::sync::Arc;
    use unbezel_stream_hw::{
        CapturedFrame,
        mac::{MacSurface, MacVideoToolboxDecoder, MacVideoToolboxEncoder},
    };

    const W: u32 = 256;
    const H: u32 = 128;
    const SWATCHES: [[u8; 3]; 8] = [
        [30, 30, 30],
        [64, 64, 64],
        [128, 128, 128],
        [200, 200, 200],
        [245, 246, 250],
        [40, 78, 245],
        [220, 80, 60],
        [60, 180, 90],
    ];

    let mut bgra = vec![0u8; (W * H * 4) as usize];
    for y in 0..H {
        for x in 0..W {
            let s = ((x / 32) as usize) % SWATCHES.len();
            let [r, g, b] = SWATCHES[s];
            let off = ((y * W + x) * 4) as usize;
            bgra[off] = b;
            bgra[off + 1] = g;
            bgra[off + 2] = r;
            bgra[off + 3] = 255;
        }
    }

    for (label, surface) in [
        (
            "sRGB BGRA8",
            Arc::new(MacSurface::from_bgra(W, H, &bgra).expect("sRGB BGRA MacSurface"))
                as Arc<dyn FrameSurface>,
        ),
        (
            "sRGB NV12",
            Arc::new(MacSurface::from_bgra_as_nv12(W, H, &bgra).expect("sRGB NV12 MacSurface"))
                as Arc<dyn FrameSurface>,
        ),
    ] {
        let mut enc_cfg = EncodeConfig::low_latency(W, H, 60, VideoCodec::H264);
        enc_cfg.bitrate_bps = 12_000_000;
        let mut encoder = MacVideoToolboxEncoder::new(enc_cfg).expect("create VT H.264 encoder");
        let mut decoder =
            MacVideoToolboxDecoder::new(DecodeConfig::low_latency(W, H, VideoCodec::H264))
                .expect("create VT H.264 decoder");

        let frame = CapturedFrame {
            frame_id: 1,
            capture_ts_us: 16_667,
            width: W,
            height: H,
            pixel_format: surface.pixel_format(),
            dirty_rects: Vec::new(),
            move_rects: Vec::new(),
            surface,
            is_idle: false,
        };
        let slices = encoder
            .encode_frame(&frame)
            .expect("encode calibration frame");
        assert!(!slices.is_empty());

        let mut decoded = None;
        for slice in &slices {
            if let Some(d) = decoder.decode_slice(slice).expect("decode slice") {
                decoded = Some(d);
            }
        }
        let decoded = decoded.expect("expected decoded frame");
        let dec_bgra = decoded
            .surface
            .read_bgra()
            .expect("read decoded BT.709 NV12 -> BGRA");

        for (s_idx, &[sr, sg, sb]) in SWATCHES.iter().enumerate() {
            let x = (s_idx as u32) * 32 + 16;
            let y = H / 2;
            let off = ((y * W + x) * 4) as usize;
            let db = dec_bgra[off];
            let dg = dec_bgra[off + 1];
            let dr = dec_bgra[off + 2];
            let err_r = i32::from(dr) - i32::from(sr);
            let err_g = i32::from(dg) - i32::from(sg);
            let err_b = i32::from(db) - i32::from(sb);
            assert!(
                err_r.abs() <= 3 && err_g.abs() <= 3 && err_b.abs() <= 3,
                "{label} swatch {s_idx} rgb=({sr},{sg},{sb}) drifted to ({dr},{dg},{db}) delta=({err_r:+},{err_g:+},{err_b:+}); sRGB/BT.709 transfer mismatch!"
            );
        }
    }
}
