//! Modular USP sender pipeline (`SenderPipeline` and `ExternalEncodedSenderPipeline`).
//!
//! Decomposes screen/audio/cursor capture setup, hardware vs hybrid encoding, external pre-encoded
//! mobile video ingestion, frame coalescing, WAN congestion/settle policy, keyframe recovery, and
//! 1 Hz diagnostics into focused, testable units.

use std::{
    collections::VecDeque,
    io::Cursor,
    net::{IpAddr, SocketAddr},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    thread::JoinHandle,
    time::{Duration, Instant},
};

use unbezel_platform::{
    EncodedVideoCodec, EncodedVideoStreamConfig, EncodedVideoStreamHandle, ScreenCapture,
};
use unbezel_proto::{
    ControlMessage, DeviceId, DisplaySpec, ImageFormat, MonitorRect, ScreenCaptureRequest,
    encode_frame,
};
use unbezel_stream::{
    BitDepth, ChromaFormat, CodecMode, CursorShape, LinkProfile, MediaDatagramTransport, PollMode,
    SenderConfig, SessionCredentials, StreamAccept, StreamMode, TransportMode, UspSender,
    VideoCodec, negotiate_stream_accept, video_codec_to_wire, wire_to_bit_depth, wire_to_chroma,
    wire_to_video_codec,
};
use unbezel_stream_hw::{
    AudioCaptureSource, CaptureConfig, CapturedFrame, CpuFrameSurface, CursorCaptureConfig,
    CursorCaptureSource, EncodeConfig, HardwareVideoDecoder, HardwareVideoEncoder, HwError,
    HwResult, PixelFormat, SyntheticAudioCaptureSource, SyntheticCaptureSource,
    SyntheticCursorSource, VideoCaptureSource, create_hardware_audio_capture,
    create_hardware_capture, create_hardware_cursor_capture, create_hardware_encoder_with_ltr,
    has_hardware_hevc_444_decoder, has_hardware_hevc_444_encoder, monotonic_now_us,
};
use unbezel_stream_transport::{MicrosecondPacer, SAFE_ETHERNET_MTU, TransportKind};

use crate::{
    log_store::UnbezelLogStore,
    telemetry::{
        TraceEventKind, UspDiagnosticsRegistry, UspSecondSample, UspStartupTiming,
        UspStreamDiagnostics,
    },
};

use super::{
    receiver_pipeline::build_receiver_decoder,
    transport_dialer::{MediaTransportDialer, PreboundUbr3Relay, SenderDialParams},
    types::{
        MAX_CONSECUTIVE_CAPTURE_ERRORS, MAX_CONSECUTIVE_STREAM_ERRORS, MAX_STREAM_HEIGHT,
        MAX_STREAM_WIDTH, MIN_STREAM_DIM, PRODUCTION_MAX_CONCURRENT_SETTLE_DIRTY_TILES,
        PRODUCTION_MAX_SETTLE_BYTES_PER_FRAME, PRODUCTION_MAX_SETTLE_TILES_PER_FRAME,
        PRODUCTION_SETTLE_DELAY_FRAMES, PRODUCTION_UDP_POOL_CAPACITY, PendingSenderResize,
        SENDER_FEEDBACK_SILENCE_MIN_FRAMES, SENDER_FEEDBACK_SILENCE_TIMEOUT,
        STATIC_IDLE_KEYFRAME_HOLD, STATIC_IDLE_KEYFRAME_RESEND_COOLDOWN,
        USP_PREWARM_SKIPPED_DISPLAY_ASLEEP, UdpBindPolicy, UspCaptureMode,
        WAN_RELAY_FEC_MAX_OVERHEAD_RATIO, WAN_RELAY_FEC_MAX_PARITY_M,
        WAN_RELAY_INITIAL_BITRATE_BPS, WAN_RELAY_LOW_RTT_INITIAL_BITRATE_BPS,
        WAN_RELAY_LOW_RTT_THRESHOLD_US, WAN_RELAY_MAX_BITRATE_BPS,
        WAN_RELAY_MAX_SETTLE_BYTES_PER_FRAME, WAN_RELAY_MAX_SETTLE_TILES_PER_FRAME,
        WAN_RELAY_MIN_BITRATE_BPS, WAN_RELAY_REORDER_WINDOW, WAN_RELAY_SETTLE_DELAY_FRAMES,
        WireStreamAcceptPayload, WireStreamOfferPayload, WorkerCountGuard, codec_mode_label,
        compute_external_encoded_dimensions, compute_resized_stream_dims,
        compute_stream_dimensions, derive_usp_exporter_secret, encoded_codec_to_hw,
        encoded_codec_to_wire, external_encoded_usp_capabilities, hw_bit_depth_to_wire,
        hw_chroma_to_wire, is_fatal_stream_error, local_usp_capabilities,
        local_viewer_usp_capabilities, negotiate_sender_stream_accept,
        recommended_lan_initial_bitrate_bps, resolve_display_selection, stream_mode_label,
        transport_kind_label,
    },
    worker_stop::WorkerStop,
};

#[cfg(target_os = "windows")]
use super::win_secure_capture;

/// Computes sender-side p99 RTT in microseconds, falling back to a bounded 60-sample rolling
/// window of 1 Hz congestion/QUIC RTT observations when the raw UDP transport histogram is empty
/// (e.g. `DirectWan` P2P QUIC datagram sessions).
pub(super) fn resolve_sender_rtt_p99_us(
    transport_p99_us: u64,
    observed_rtt_us: u64,
    rolling_samples: &mut VecDeque<u64>,
) -> u64 {
    if transport_p99_us > 0 {
        return transport_p99_us;
    }
    if observed_rtt_us > 0 {
        if rolling_samples.len() >= 60 {
            rolling_samples.pop_front();
        }
        rolling_samples.push_back(observed_rtt_us);
    }
    if rolling_samples.is_empty() {
        return 0;
    }
    let mut sorted: Vec<u64> = rolling_samples.iter().copied().collect();
    sorted.sort_unstable();
    let idx = ((sorted.len() * 99) / 100).min(sorted.len() - 1);
    sorted[idx]
}

pub(super) struct LoopbackCodecs {
    pub(super) mode: StreamMode,
    pub(super) codec: CodecMode,
    pub(super) chroma: ChromaFormat,
    pub(super) initial_bitrate_bps: u64,
    pub(super) encoder: Option<Box<dyn HardwareVideoEncoder>>,
    pub(super) decoder: Option<Box<dyn HardwareVideoDecoder>>,
}

pub(super) fn build_cursor_source(
    mode: UspCaptureMode,
    cfg: CursorCaptureConfig,
) -> Option<Box<dyn CursorCaptureSource>> {
    match mode {
        UspCaptureMode::Synthetic => Some(Box::new(SyntheticCursorSource::new(cfg))),
        UspCaptureMode::Native => create_hardware_cursor_capture(cfg).ok(),
        UspCaptureMode::PlatformScreenCapture => None,
    }
}

pub(super) fn build_and_start_audio_capture(
    stop: &WorkerStop,
    mode: UspCaptureMode,
    enable_audio: bool,
) -> Option<Box<dyn AudioCaptureSource>> {
    if !enable_audio || stop.stopped() {
        return None;
    }
    let mut src: Box<dyn AudioCaptureSource> = match mode {
        UspCaptureMode::Synthetic => Box::new(SyntheticAudioCaptureSource::new()),
        UspCaptureMode::Native => create_hardware_audio_capture().ok()?,
        UspCaptureMode::PlatformScreenCapture => return None,
    };
    if !stop.stopped() && src.start().is_ok() {
        Some(src)
    } else {
        None
    }
}

pub(super) fn select_encoder_candidates(
    preferred: CodecMode,
    offered: &[CodecMode],
) -> Vec<VideoCodec> {
    let raw: &[VideoCodec] = match preferred {
        CodecMode::H264 => &[VideoCodec::H264, VideoCodec::Hevc],
        CodecMode::Av1 => &[VideoCodec::Av1, VideoCodec::Hevc, VideoCodec::H264],
        _ => &[VideoCodec::Hevc, VideoCodec::H264],
    };
    if offered.is_empty() {
        return raw.to_vec();
    }
    raw.iter()
        .copied()
        .filter(|vc| offered.contains(&video_codec_to_wire(*vc)))
        .collect()
}

#[allow(clippy::too_many_arguments)]
pub(super) fn try_create_hw_encoder(
    preferred: CodecMode,
    offered_codecs: &[CodecMode],
    width: u32,
    height: u32,
    fps: u32,
    slice_count: u8,
    chroma: ChromaFormat,
    bit_depth: BitDepth,
    hdr: bool,
    initial_bitrate_bps: Option<u32>,
    enable_ltr: bool,
) -> Option<(
    CodecMode,
    ChromaFormat,
    BitDepth,
    Box<dyn HardwareVideoEncoder>,
)> {
    for codec in select_encoder_candidates(preferred, offered_codecs) {
        let want_chroma = if codec == VideoCodec::Hevc {
            chroma
        } else {
            ChromaFormat::Yuv420
        };
        let chroma_attempts: &[ChromaFormat] = if want_chroma == ChromaFormat::Yuv444 {
            &[ChromaFormat::Yuv444, ChromaFormat::Yuv420]
        } else {
            &[ChromaFormat::Yuv420]
        };
        for &attempt_chroma in chroma_attempts {
            let mut cfg = EncodeConfig::low_latency(width, height, fps, codec);
            cfg.slice_count = slice_count.clamp(1, 16);
            cfg.chroma_format = wire_to_chroma(attempt_chroma);
            cfg.bit_depth = wire_to_bit_depth(bit_depth);
            cfg.hdr = hdr;
            cfg.intra_refresh = true;
            if let Some(bps) = initial_bitrate_bps {
                cfg.bitrate_bps = bps.max(300_000);
            }
            if let Ok(enc) = create_hardware_encoder_with_ltr(cfg, enable_ltr) {
                let effective_chroma = hw_chroma_to_wire(enc.effective_chroma_format());
                let effective_bit_depth = hw_bit_depth_to_wire(enc.effective_bit_depth());
                return Some((
                    video_codec_to_wire(codec),
                    effective_chroma,
                    effective_bit_depth,
                    enc,
                ));
            }
        }
    }
    None
}

pub(super) fn build_loopback_codecs(
    requested_mode: StreamMode,
    width: u32,
    height: u32,
    fps: u32,
) -> LoopbackCodecs {
    if requested_mode == StreamMode::SharpDesktop {
        return LoopbackCodecs {
            mode: StreamMode::SharpDesktop,
            codec: CodecMode::YCoCgRLossless,
            chroma: ChromaFormat::Yuv420,
            initial_bitrate_bps: recommended_lan_initial_bitrate_bps(
                width,
                height,
                fps,
                ChromaFormat::Yuv420,
            ),
            encoder: None,
            decoder: None,
        };
    }
    let viewer_caps = local_viewer_usp_capabilities();
    let viewer_codecs = viewer_caps.supported_codecs;
    let preferred_loopback = viewer_codecs
        .iter()
        .copied()
        .find(|c| wire_to_video_codec(*c).is_some())
        .unwrap_or(CodecMode::Hevc);
    let loopback_chroma = if preferred_loopback == CodecMode::Hevc
        && has_hardware_hevc_444_encoder()
        && has_hardware_hevc_444_decoder()
    {
        ChromaFormat::Yuv444
    } else {
        ChromaFormat::Yuv420
    };
    let loopback_bps = u32::try_from(recommended_lan_initial_bitrate_bps(
        width,
        height,
        fps,
        loopback_chroma,
    ))
    .unwrap_or(u32::MAX);
    if let Some((wire_codec, eff_chroma, eff_bit_depth, enc)) = try_create_hw_encoder(
        preferred_loopback,
        &viewer_codecs,
        width,
        height,
        fps,
        1,
        loopback_chroma,
        BitDepth::Bit8,
        false,
        Some(loopback_bps),
        true,
    ) && let Ok(Some(dec)) = build_receiver_decoder(
        requested_mode,
        wire_codec,
        width,
        height,
        eff_chroma,
        eff_bit_depth,
        false,
    ) {
        let effective_initial_bps = u64::from(enc.config().bitrate_bps);
        return LoopbackCodecs {
            mode: requested_mode,
            codec: wire_codec,
            chroma: eff_chroma,
            initial_bitrate_bps: effective_initial_bps,
            encoder: Some(enc),
            decoder: Some(dec),
        };
    }
    // Graceful lossless hybrid fallback when no hardware codec is available (e.g. headless VM).
    let fallback_mode = if requested_mode == StreamMode::UltraLowLatencyVideo {
        StreamMode::HybridAdaptive
    } else {
        requested_mode
    };
    LoopbackCodecs {
        mode: fallback_mode,
        codec: CodecMode::YCoCgRLossless,
        chroma: ChromaFormat::Yuv420,
        initial_bitrate_bps: recommended_lan_initial_bitrate_bps(
            width,
            height,
            fps,
            ChromaFormat::Yuv420,
        ),
        encoder: None,
        decoder: None,
    }
}

/// Bridges Unbezel's existing [`ScreenCapture`] trait (PNG) into a [`VideoCaptureSource`] for
/// fallback on platforms without a native continuous GPU capture backend or mock tests.
struct PlatformScreenCaptureBridge {
    capture: Arc<dyn ScreenCapture>,
    width: u32,
    height: u32,
    running: bool,
    frame_id: u64,
}

impl std::fmt::Debug for PlatformScreenCaptureBridge {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PlatformScreenCaptureBridge")
            .field("width", &self.width)
            .field("height", &self.height)
            .field("running", &self.running)
            .field("frame_id", &self.frame_id)
            .finish_non_exhaustive()
    }
}

impl VideoCaptureSource for PlatformScreenCaptureBridge {
    fn start(&mut self) -> HwResult<()> {
        let req = ScreenCaptureRequest {
            request_id: 0,
            region: None,
            max_width: Some(self.width),
            format: ImageFormat::Png,
        };
        self.capture.capture_screen(&req).map_err(|e| {
            let msg = e.to_string();
            if msg.to_ascii_lowercase().contains("permission") || msg.contains("屏幕录制") {
                HwError::PermissionDenied(msg)
            } else {
                HwError::Capture(msg)
            }
        })?;
        self.running = true;
        Ok(())
    }

    fn stop(&mut self) -> HwResult<()> {
        self.running = false;
        Ok(())
    }

    fn next_frame(&mut self, _timeout: Duration) -> HwResult<CapturedFrame> {
        if !self.running {
            return Err(HwError::Capture(
                "PlatformScreenCaptureBridge is not running".to_owned(),
            ));
        }
        let req = ScreenCaptureRequest {
            request_id: self.frame_id,
            region: None,
            max_width: Some(self.width),
            format: ImageFormat::Png,
        };
        let captured = self.capture.capture_screen(&req).map_err(|e| {
            let msg = e.to_string();
            if msg.to_ascii_lowercase().contains("permission") || msg.contains("屏幕录制") {
                HwError::PermissionDenied(msg)
            } else {
                HwError::Capture(msg)
            }
        })?;
        let (src_w, src_h, bgra) = decode_png_to_bgra(&captured.bytes)?;
        let fitted = if src_w == self.width && src_h == self.height {
            bgra
        } else {
            scale_bgra_nearest(&bgra, src_w, src_h, self.width, self.height)
        };
        let surface = Arc::new(CpuFrameSurface::from_bgra(self.width, self.height, fitted)?);
        let fid = self.frame_id;
        self.frame_id = self.frame_id.saturating_add(1);
        Ok(CapturedFrame {
            frame_id: fid,
            capture_ts_us: monotonic_now_us(),
            width: self.width,
            height: self.height,
            pixel_format: PixelFormat::Bgra8,
            dirty_rects: Vec::new(),
            move_rects: Vec::new(),
            surface,
            is_idle: false,
        })
    }

    fn is_running(&self) -> bool {
        self.running
    }
}

fn decode_png_to_bgra(png_bytes: &[u8]) -> HwResult<(u32, u32, Vec<u8>)> {
    let mut decoder = png::Decoder::new(Cursor::new(png_bytes));
    decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
    let mut reader = decoder
        .read_info()
        .map_err(|e| HwError::Capture(format!("decode PNG header failed: {e}")))?;
    let mut raw = vec![0u8; reader.output_buffer_size()];
    let info = reader
        .next_frame(&mut raw)
        .map_err(|e| HwError::Capture(format!("decode PNG frame failed: {e}")))?;
    let bytes = &raw[..info.buffer_size()];
    let pixel_count = (info.width as usize) * (info.height as usize);
    let mut bgra = vec![0u8; pixel_count * 4];
    let (bgra_chunks, _) = bgra.as_chunks_mut::<4>();
    match info.color_type {
        png::ColorType::Rgba => {
            let (src_chunks, _) = bytes.as_chunks::<4>();
            for (src, dst) in src_chunks.iter().zip(bgra_chunks.iter_mut()) {
                dst[0] = src[2];
                dst[1] = src[1];
                dst[2] = src[0];
                dst[3] = src[3];
            }
        }
        png::ColorType::Rgb => {
            let (src_chunks, _) = bytes.as_chunks::<3>();
            for (src, dst) in src_chunks.iter().zip(bgra_chunks.iter_mut()) {
                dst[0] = src[2];
                dst[1] = src[1];
                dst[2] = src[0];
                dst[3] = 0xFF;
            }
        }
        png::ColorType::GrayscaleAlpha => {
            let (src_chunks, _) = bytes.as_chunks::<2>();
            for (src, dst) in src_chunks.iter().zip(bgra_chunks.iter_mut()) {
                dst[0] = src[0];
                dst[1] = src[0];
                dst[2] = src[0];
                dst[3] = src[1];
            }
        }
        png::ColorType::Grayscale => {
            for (&g, dst) in bytes.iter().zip(bgra_chunks.iter_mut()) {
                dst[0] = g;
                dst[1] = g;
                dst[2] = g;
                dst[3] = 0xFF;
            }
        }
        other @ png::ColorType::Indexed => {
            return Err(HwError::Capture(format!(
                "unsupported PNG color type: {other:?}"
            )));
        }
    }
    Ok((info.width, info.height, bgra))
}

fn scale_bgra_nearest(src: &[u8], src_w: u32, src_h: u32, dst_w: u32, dst_h: u32) -> Vec<u8> {
    let sw = src_w.max(1) as usize;
    let sh = src_h.max(1) as usize;
    let dw = dst_w.max(1) as usize;
    let dh = dst_h.max(1) as usize;
    let mut out = vec![0u8; dw * dh * 4];
    for dy in 0..dh {
        let sy = (dy * sh) / dh;
        let src_row = sy * sw * 4;
        let dst_row = dy * dw * 4;
        for dx in 0..dw {
            let sx = (dx * sw) / dw;
            let si = src_row + sx * 4;
            let di = dst_row + dx * 4;
            if si + 4 <= src.len() && di + 4 <= out.len() {
                out[di..di + 4].copy_from_slice(&src[si..si + 4]);
            }
        }
    }
    out
}

fn normalize_captured_frame(
    frame: CapturedFrame,
    target_w: u32,
    target_h: u32,
) -> HwResult<CapturedFrame> {
    if frame.width == target_w && frame.height == target_h {
        return Ok(frame);
    }
    let src_bgra = frame.surface.read_bgra()?;
    let scaled = scale_bgra_nearest(&src_bgra, frame.width, frame.height, target_w, target_h);
    let surface = Arc::new(CpuFrameSurface::from_bgra(target_w, target_h, scaled)?);
    Ok(CapturedFrame {
        frame_id: frame.frame_id,
        capture_ts_us: frame.capture_ts_us,
        width: target_w,
        height: target_h,
        pixel_format: PixelFormat::Bgra8,
        dirty_rects: Vec::new(),
        move_rects: Vec::new(),
        surface,
        is_idle: frame.is_idle,
    })
}

fn start_platform_capture_bridge(
    stop: &WorkerStop,
    screen_capture: Arc<dyn ScreenCapture>,
    width: u32,
    height: u32,
    context: &str,
) -> Result<(Box<dyn VideoCaptureSource>, UspCaptureMode), String> {
    let mut bridge = PlatformScreenCaptureBridge {
        capture: screen_capture,
        width,
        height,
        running: false,
        frame_id: 0,
    };
    stop.admit_capture()?;
    bridge.start().map_err(|e| match e {
        HwError::PermissionDenied(msg) => {
            format!("missing_os_permission: 缺少屏幕录制权限（{msg}）")
        }
        other => format!("{context}: {other}"),
    })?;
    Ok((Box::new(bridge), UspCaptureMode::PlatformScreenCapture))
}

#[allow(clippy::too_many_arguments)]
pub(super) fn build_and_start_capture(
    stop: &Arc<WorkerStop>,
    mode: UspCaptureMode,
    screen_capture: Arc<dyn ScreenCapture>,
    display_index: u32,
    width: u32,
    height: u32,
    fps: u32,
    show_cursor: bool,
    capture_audio: bool,
) -> Result<(Box<dyn VideoCaptureSource>, UspCaptureMode), String> {
    stop.admit_capture()?;
    let cap_cfg = CaptureConfig {
        display_index,
        width: Some(width),
        height: Some(height),
        fps,
        pixel_format: PixelFormat::Bgra8,
        show_cursor,
        capture_audio,
        queue_depth: 2,
    };

    match mode {
        UspCaptureMode::Synthetic => {
            let mut src = SyntheticCaptureSource::new(&cap_cfg)
                .map_err(|e| format!("synthetic capture init failed: {e}"))?;
            #[cfg(feature = "verify-stream")]
            if std::env::var("UNBEZEL_SYNTHETIC_CAPTURE").as_deref() == Ok("mixed") {
                src.exercise_transitions();
                if crate::verify_stream::enabled() {
                    src.set_input_marker(crate::verify_stream::marker);
                }
            }
            stop.admit_capture()?;
            src.start()
                .map_err(|e| format!("synthetic capture start failed: {e}"))?;
            Ok((Box::new(src), mode))
        }
        UspCaptureMode::PlatformScreenCapture => start_platform_capture_bridge(
            stop,
            screen_capture,
            width,
            height,
            "capture start failed",
        ),
        UspCaptureMode::Native => match create_hardware_capture(cap_cfg) {
            Ok(hw) => {
                #[cfg(target_os = "windows")]
                let mut hw: Box<dyn VideoCaptureSource> =
                    win_secure_capture::wrap_windows_capture(hw, display_index, width);
                #[cfg(not(target_os = "windows"))]
                let mut hw = hw;
                stop.admit_capture()?;
                let stop_for_cancel = Arc::clone(stop);
                let start_res = unbezel_stream_hw::with_capture_cancel_hook(
                    Arc::new(move || stop_for_cancel.stopped()),
                    || hw.start(),
                );
                match start_res {
                    Ok(()) => Ok((hw, mode)),
                    Err(HwError::PermissionDenied(msg)) => Err(format!(
                        "missing_os_permission: 缺少系统屏幕录制权限（{msg}）"
                    )),
                    Err(HwError::Capture(msg)) if msg.starts_with("secure_desktop_blocked:") => {
                        Err(msg)
                    }
                    Err(HwError::Unsupported(_)) => start_platform_capture_bridge(
                        stop,
                        screen_capture,
                        width,
                        height,
                        "fallback capture start failed",
                    ),
                    Err(other) => Err(format!("hardware capture start failed: {other}")),
                }
            }
            Err(HwError::PermissionDenied(msg)) => Err(format!(
                "missing_os_permission: 缺少系统屏幕录制权限（{msg}）"
            )),
            Err(HwError::Unsupported(_)) => start_platform_capture_bridge(
                stop,
                screen_capture,
                width,
                height,
                "fallback capture start failed",
            ),
            Err(other) => Err(format!("hardware capture init failed: {other}")),
        },
    }
}

pub(super) fn configure_production_sender(cfg: &mut SenderConfig) {
    cfg.pool_capacity = PRODUCTION_UDP_POOL_CAPACITY;
    cfg.enable_audio_red = true;
    cfg.preferred_slices_per_frame = 1;
    if cfg.mode == StreamMode::HybridAdaptive {
        cfg.hybrid.classifier.settle_delay_frames = PRODUCTION_SETTLE_DELAY_FRAMES;
        cfg.hybrid.classifier.max_settle_tiles_per_frame = PRODUCTION_MAX_SETTLE_TILES_PER_FRAME;
        cfg.hybrid.classifier.max_settle_bytes_per_frame = PRODUCTION_MAX_SETTLE_BYTES_PER_FRAME;
        cfg.hybrid.classifier.defer_settle_during_motion = true;
        cfg.hybrid.classifier.max_concurrent_settle_dirty_tiles =
            PRODUCTION_MAX_CONCURRENT_SETTLE_DIRTY_TILES;
    }
}

/// Finalizes sender chroma, CC profile, pacer rate, and initial bitrate from the resolved
/// transport so late UDP->QUIC or UDP->Relay fallback never retains LAN HEVC 4:4:4 or LAN CC.
#[allow(clippy::too_many_arguments)]
pub(super) fn apply_resolved_sender_transport_policy(
    accept: &mut StreamAccept,
    sender_cfg: &mut SenderConfig,
    effective_is_relayed: bool,
    width: u32,
    height: u32,
    fps: u32,
    offered_initial_kbps: u32,
    pacer: Option<&MicrosecondPacer>,
) -> u64 {
    if effective_is_relayed {
        accept.selected_chroma = ChromaFormat::Yuv420;
        configure_wan_relay_sender(sender_cfg, 0, Some(offered_initial_kbps));
        if let Some(p) = pacer {
            p.set_target_bps((sender_cfg.cc.initial_bitrate_bps * 125) / 100);
        }
        sender_cfg.cc.initial_bitrate_bps
    } else {
        if accept.selected_video_codec != CodecMode::Hevc {
            accept.selected_chroma = ChromaFormat::Yuv420;
        }
        let lan_bps =
            recommended_lan_initial_bitrate_bps(width, height, fps, accept.selected_chroma);
        sender_cfg.cc.initial_bitrate_bps = lan_bps;
        // Lossless tiles finish the picture. More video than this only loads the viewer's decoder
        // and the Wi-Fi it shares.
        sender_cfg.cc.max_bitrate_bps = lan_bps * 2;
        lan_bps
    }
}

/// Tunes congestion control, FEC overhead ceiling, and trickle `SettleRefine` for high-RTT WAN
/// relay circuits so normal WAN/proxy jitter never collapses bitrate and static text stays sharp.
pub(super) fn configure_wan_relay_sender(
    cfg: &mut SenderConfig,
    initial_rtt_us: u64,
    offered_initial_kbps: Option<u32>,
) {
    cfg.enable_pacer = true;
    cfg.cc.profile = LinkProfile::WanRelay;
    cfg.cc.min_bitrate_bps = WAN_RELAY_MIN_BITRATE_BPS;
    cfg.cc.max_bitrate_bps = WAN_RELAY_MAX_BITRATE_BPS;
    let default_initial_bps =
        if initial_rtt_us > 0 && initial_rtt_us < WAN_RELAY_LOW_RTT_THRESHOLD_US {
            WAN_RELAY_LOW_RTT_INITIAL_BITRATE_BPS
        } else {
            WAN_RELAY_INITIAL_BITRATE_BPS
        };
    let initial_bps =
        offered_initial_kbps
            .filter(|&kbps| kbps > 0)
            .map_or(default_initial_bps, |kbps| {
                u64::from(kbps)
                    .saturating_mul(1_000)
                    .clamp(WAN_RELAY_MIN_BITRATE_BPS, WAN_RELAY_MAX_BITRATE_BPS)
            });
    cfg.cc.initial_bitrate_bps = initial_bps;
    cfg.cc.control_interval_us = if initial_rtt_us > 0 {
        (initial_rtt_us / 2).clamp(150_000, 400_000)
    } else {
        250_000
    };
    cfg.cc.overuse_beta = 0.88;
    cfg.cc.probe_gain_per_sec = 0.35;
    cfg.cc.loss_tracker.reorder_window = WAN_RELAY_REORDER_WINDOW;
    cfg.cc.loss_tracker.max_overhead_ratio = WAN_RELAY_FEC_MAX_OVERHEAD_RATIO;
    cfg.cc.loss_tracker.max_parity_m = WAN_RELAY_FEC_MAX_PARITY_M;
    cfg.max_fec_parity_m = usize::from(WAN_RELAY_FEC_MAX_PARITY_M);
    if cfg.mode == StreamMode::HybridAdaptive {
        cfg.hybrid.classifier.settle_delay_frames = WAN_RELAY_SETTLE_DELAY_FRAMES;
        cfg.hybrid.classifier.max_settle_tiles_per_frame = WAN_RELAY_MAX_SETTLE_TILES_PER_FRAME;
        cfg.hybrid.classifier.max_settle_bytes_per_frame = WAN_RELAY_MAX_SETTLE_BYTES_PER_FRAME;
    }
}

/// Merges an earlier skipped/coalesced capture's damage rects (and DXGI move destinations) into
/// a fresher capture so rate-capping a high-refresh display (e.g. 120 Hz -> 60 fps) never drops
/// dirty regions, moved pixel destinations, or turns a real frame update into an idle frame.
pub(super) fn merge_coalesced_frame(
    prev: CapturedFrame,
    mut newer: CapturedFrame,
) -> CapturedFrame {
    let merged_idle = prev.is_idle && newer.is_idle;
    if prev.width != newer.width || prev.height != newer.height {
        newer.dirty_rects.clear();
        newer.move_rects.clear();
        newer.is_idle = false;
        return newer;
    }
    let prev_full_damage =
        !prev.is_idle && prev.dirty_rects.is_empty() && prev.move_rects.is_empty();
    let newer_full_damage =
        !newer.is_idle && newer.dirty_rects.is_empty() && newer.move_rects.is_empty();
    if prev_full_damage || newer_full_damage {
        newer.dirty_rects.clear();
        newer.move_rects.clear();
        newer.is_idle = false;
        return newer;
    }
    let mut push_rect = |rect: unbezel_stream_hw::DirtyRect| {
        if let Some(clamped) = rect.clamp_to(newer.width, newer.height)
            && !newer.dirty_rects.contains(&clamped)
        {
            newer.dirty_rects.push(clamped);
        }
    };
    for mv in std::mem::take(&mut newer.move_rects) {
        if !mv.is_empty() {
            push_rect(unbezel_stream_hw::DirtyRect::new(
                mv.dst_x, mv.dst_y, mv.width, mv.height,
            ));
        }
    }
    for mv in prev.move_rects {
        if !mv.is_empty() {
            push_rect(unbezel_stream_hw::DirtyRect::new(
                mv.dst_x, mv.dst_y, mv.width, mv.height,
            ));
        }
    }
    for rect in prev.dirty_rects {
        push_rect(rect);
    }
    newer.is_idle = merged_idle;
    newer
}

fn poll_and_send_cursor(
    cursor_source: &mut Option<Box<dyn CursorCaptureSource>>,
    sender: &mut UspSender,
    last_cursor: &mut Option<(i32, i32, bool, u64)>,
    last_source_shape_id: &mut u64,
    last_wire_shape_id: &mut u64,
) {
    let Some(src) = cursor_source.as_mut() else {
        return;
    };
    let Some(snap) = src.capture(*last_source_shape_id) else {
        return;
    };
    let ts_us = monotonic_now_us() as u32;
    let effective_shape_id = if let Some(pixels) = snap.bgra_pixels
        && snap.width > 0
        && snap.height > 0
        && let Ok(shape) = CursorShape::new(
            snap.width,
            snap.height,
            snap.hotspot_x,
            snap.hotspot_y,
            pixels,
        ) {
        let _ = sender.send_cursor_shape(&shape, ts_us);
        *last_source_shape_id = snap.shape_id;
        *last_wire_shape_id = shape.shape_id;
        shape.shape_id
    } else if snap.shape_id == 0 {
        0
    } else if snap.shape_id == *last_source_shape_id && *last_wire_shape_id != 0 {
        *last_wire_shape_id
    } else {
        snap.shape_id
    };
    let state = (snap.x, snap.y, snap.visible, effective_shape_id);
    if *last_cursor != Some(state) {
        *last_cursor = Some(state);
        let cx = snap.x.clamp(i32::from(i16::MIN), i32::from(i16::MAX)) as i16;
        let cy = snap.y.clamp(i32::from(i16::MIN), i32::from(i16::MAX)) as i16;
        let _ = sender.send_cursor_move(cx, cy, snap.visible, effective_shape_id, ts_us);
    }
}

fn drain_and_send_audio(
    capture: &mut dyn VideoCaptureSource,
    audio_capture: &mut Option<Box<dyn AudioCaptureSource>>,
    audio_pending: &mut Vec<i16>,
    sender: &mut UspSender,
) {
    const FRAME_SAMPLES_STEREO: usize = 240 * 2; // 5 ms @ 48 kHz stereo
    const MAX_PENDING_SAMPLES: usize = 4_800; // 50 ms cap

    let _ = capture.drain_audio_pcm(audio_pending);
    if let Some(src) = audio_capture.as_mut() {
        let _ = src.drain_pcm(audio_pending);
    }
    if audio_pending.len() > MAX_PENDING_SAMPLES {
        let drop = (audio_pending.len() - MAX_PENDING_SAMPLES) & !1;
        audio_pending.drain(..drop);
    }
    let mut offset = 0usize;
    while offset + FRAME_SAMPLES_STEREO <= audio_pending.len() {
        let ts_us = monotonic_now_us() as u32;
        let chunk = &audio_pending[offset..offset + FRAME_SAMPLES_STEREO];
        if sender.send_audio_frame(chunk, 2, 48_000, ts_us).is_err() {
            break;
        }
        offset += FRAME_SAMPLES_STEREO;
    }
    if offset > 0 {
        audio_pending.drain(..offset);
    }
}

pub(super) struct SenderLifecycleParams {
    pub(super) viewer_peer: DeviceId,
    pub(super) viewer_ip: IpAddr,
    pub(super) viewer_udp_port: u16,
    pub(super) session_id: u64,
    pub(super) local_device_id: DeviceId,
    pub(super) local_display: DisplaySpec,
    pub(super) local_monitors: Vec<MonitorRect>,
    pub(super) capture_mode: UspCaptureMode,
    pub(super) screen_capture: Arc<dyn ScreenCapture>,
    pub(super) wan_relay_server: Option<SocketAddr>,
    pub(super) prebound_ubr3: Option<PreboundUbr3Relay>,
    pub(super) peer_relayed: bool,
    pub(super) speculative_prewarm: bool,
    pub(super) pending_resize: PendingSenderResize,
    pub(super) retiring_sender_exits: Vec<Arc<super::types::WorkerExitSignal>>,
    pub(super) diag: Arc<UspDiagnosticsRegistry>,
    pub(super) log_store: Option<Arc<UnbezelLogStore>>,
}

/// Durations of one stage over the frames of a one-second window.
#[derive(Default)]
struct StageWindow {
    total_us: u64,
    max_us: u64,
    frames: u64,
}

impl StageWindow {
    fn record(&mut self, us: u64) {
        self.total_us = self.total_us.saturating_add(us);
        self.max_us = self.max_us.max(us);
        self.frames += 1;
    }

    fn mean_us(&self) -> u64 {
        self.total_us.checked_div(self.frames).unwrap_or(0)
    }
}

impl std::fmt::Display for StageWindow {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let ms = |us: u64| us as f64 / 1_000.0;
        write!(f, "{:.1}/{:.1}ms", ms(self.mean_us()), ms(self.max_us))
    }
}

/// Where the time of each sent frame went, so a slow sender can be told from a slow network.
#[derive(Default)]
struct StageWindows {
    /// Capture to encoder.
    wait: StageWindow,
    /// GPU copy and encode, including the time both queue behind a game.
    encode: StageWindow,
    /// Packetize, encrypt and hand over to the network.
    send: StageWindow,
}

struct SenderDiagnosticsTracker<'a> {
    diag: &'a UspDiagnosticsRegistry,
    session_id: u64,
    peer_id: &'a str,
    log_store: Option<&'a UnbezelLogStore>,
    window_start: Instant,
    prev_wire_bytes: u64,
    prev_frames: u64,
    prev_acks: u64,
    prev_video_keys: u64,
    peak_cc_bps: u64,
    seconds: u64,
    rtt_samples_us: VecDeque<u64>,
    last_tx_frame_at: Option<Instant>,
    stages: StageWindows,
}

impl<'a> SenderDiagnosticsTracker<'a> {
    fn new(
        diag: &'a UspDiagnosticsRegistry,
        session_id: u64,
        peer_id: &'a str,
        log_store: Option<&'a UnbezelLogStore>,
    ) -> Self {
        Self {
            diag,
            session_id,
            peer_id,
            log_store,
            window_start: Instant::now(),
            prev_wire_bytes: 0,
            prev_frames: 0,
            prev_acks: 0,
            prev_video_keys: 0,
            peak_cc_bps: 0,
            seconds: 0,
            rtt_samples_us: VecDeque::with_capacity(64),
            last_tx_frame_at: None,
            stages: StageWindows::default(),
        }
    }

    /// `submitted_for_us` is how long the whole submission took, encoding included.
    fn record_tx_frame(
        &mut self,
        report: &unbezel_stream::SendFrameReport,
        wait_us: u64,
        submitted_for_us: u64,
        rtt_us: u64,
    ) {
        let send_us = submitted_for_us.saturating_sub(report.encode_us);
        self.stages.wait.record(wait_us);
        self.stages.encode.record(report.encode_us);
        self.stages.send.record(send_us);
        let tx_now = Instant::now();
        let tx_interval_us = self.last_tx_frame_at.map_or(0, |prev| {
            u64::try_from(tx_now.saturating_duration_since(prev).as_micros()).unwrap_or(u64::MAX)
        });
        self.last_tx_frame_at = Some(tx_now);
        self.diag.trace().record_fast(
            TraceEventKind::VideoTx,
            self.session_id,
            Some(self.peer_id),
            report.frame_id.unwrap_or(0),
            u32::try_from(report.wire_bytes).unwrap_or(u32::MAX),
            report.is_keyframe,
            report.encode_us,
            send_us,
            tx_interval_us,
            rtt_us,
            None,
        );
    }

    fn maybe_emit_sample(&mut self, sender: &UspSender) {
        if self.window_start.elapsed() < Duration::from_secs(1) {
            return;
        }
        let secs = self.window_start.elapsed().as_secs_f32().max(0.001);
        let s_stats = sender.stats();
        let total_frames = s_stats
            .video_frames_sent
            .saturating_add(s_stats.hybrid_frames_sent);
        let delta_frames = total_frames.saturating_sub(self.prev_frames);
        let delta_bytes = s_stats.wire_bytes_sent.saturating_sub(self.prev_wire_bytes);
        let delta_acks = s_stats
            .feedback_acks_received
            .saturating_sub(self.prev_acks);
        let delta_idr = s_stats
            .video_keyframes_sent
            .saturating_sub(self.prev_video_keys);
        let fps_1s = (delta_frames as f32) / secs;
        let kbps_1s = (((delta_bytes as f64) * 8.0) / (f64::from(secs) * 1000.0)).round() as u32;
        let rtt_us = sender
            .last_twcc_rtt_us()
            .unwrap_or(u64::from(s_stats.transport.rtt.p50_us));
        let loss_pct = ((s_stats.cc.loss_rate * 100.0) as f32).clamp(0.0, 100.0);
        let cur_cc_bps = s_stats.target_bitrate_bps;
        self.peak_cc_bps = self.peak_cc_bps.max(cur_cc_bps);
        let (raw_owd_us, cal_owd_us, jit_us, rx_rate_kbps, warn) = sender.last_feedback_diag();
        self.check_anomalies(
            sender,
            delta_frames,
            delta_idr,
            loss_pct,
            rtt_us,
            cur_cc_bps,
            cal_owd_us,
            jit_us,
            rx_rate_kbps,
            warn,
        );
        let rtt_p99_us = resolve_sender_rtt_p99_us(
            u64::from(s_stats.transport.rtt.p99_us),
            rtt_us,
            &mut self.rtt_samples_us,
        );
        let stages = std::mem::take(&mut self.stages);
        self.diag.update_stream_sample(
            "sender",
            self.session_id,
            UspSecondSample {
                ts_ms: 0,
                fps: fps_1s,
                bitrate_kbps: kbps_1s,
                rtt_us,
                rtt_p99_us,
                loss_pct,
                fec_recovered: 0,
                frames_dropped: s_stats.transport.tx_queue_drops,
                decode_us: 0,
                frame_prep_us: 0,
                frame_interval_us: 0,
                encode_wait_us: stages.encode.mean_us(),
                send_us: stages.send.mean_us(),
                keyframes: s_stats.video_keyframes_sent + s_stats.desktop_keyframes_sent,
            },
            total_frames,
            s_stats.transport.tx_queue_drops,
            s_stats.video_keyframes_sent + s_stats.desktop_keyframes_sent,
            s_stats.transport.rx_bytes,
            s_stats.transport.tx_bytes,
            true,
        );
        self.seconds = self.seconds.saturating_add(1);
        if self.seconds == 1
            && let Some(store) = self.log_store
            && let Some(gpu) = unbezel_stream_hw::capture_gpu_summary()
        {
            store.record(
                "info",
                "usp",
                format!("tx gpu sid={} {gpu}", self.session_id),
            );
        }
        self.log_tx_diag_if_due(
            sender,
            &s_stats,
            &stages,
            fps_1s,
            kbps_1s,
            cur_cc_bps,
            raw_owd_us,
            cal_owd_us,
            jit_us,
            rx_rate_kbps,
            warn,
            delta_bytes,
            delta_acks,
        );
        self.prev_wire_bytes = s_stats.wire_bytes_sent;
        self.prev_frames = total_frames;
        self.prev_acks = s_stats.feedback_acks_received;
        self.prev_video_keys = s_stats.video_keyframes_sent;
        self.window_start = Instant::now();
    }

    #[allow(clippy::too_many_arguments)]
    fn log_tx_diag_if_due(
        &self,
        sender: &UspSender,
        s_stats: &unbezel_stream::SenderStats,
        stages: &StageWindows,
        fps_1s: f32,
        kbps_1s: u32,
        cur_cc_bps: u64,
        raw_owd_us: i32,
        cal_owd_us: u32,
        jit_us: u32,
        rx_rate_kbps: u32,
        warn: bool,
        delta_bytes: u64,
        delta_acks: u64,
    ) {
        if let Some(store) = self.log_store
            && self.seconds.is_multiple_of(2)
            && (delta_bytes > 0 || delta_acks > 0)
        {
            let pacer_kbps = sender.pacer_target_bps().unwrap_or(0) / 1_000;
            store.record(
                "info",
                "usp",
                format!(
                    "tx_diag sid={} fps={fps_1s:.1} wire={kbps_1s}kbps cc={}kbps pacer={pacer_kbps}kbps tx_q={} raw_owd={}ms cal_owd={}ms jit={}ms rx_rate={rx_rate_kbps}kbps warn={warn} vid={} hyb={} idle={} submitted={} video_keys={} desktop_keys={} encode_kbps={} wan_defer={} vbv_skip={} decode_skip={}",
                    self.session_id,
                    cur_cc_bps / 1_000,
                    sender.transport().tx_queue_len(),
                    raw_owd_us / 1_000,
                    cal_owd_us / 1_000,
                    jit_us / 1_000,
                    s_stats.video_frames_sent,
                    s_stats.hybrid_frames_sent,
                    s_stats.idle_frames,
                    s_stats.frames_submitted,
                    s_stats.video_keyframes_sent,
                    s_stats.desktop_keyframes_sent,
                    s_stats.encoder_bitrate_bps / 1_000,
                    s_stats.wan_queue_skips,
                    s_stats.clean_encoder_skips,
                    s_stats.decode_backpressure_skips,
                ) + &format!(
                    " wait={} enc={} send={}",
                    stages.wait, stages.encode, stages.send
                ),
            );
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn check_anomalies(
        &mut self,
        sender: &UspSender,
        delta_frames: u64,
        delta_idr: u64,
        loss_pct: f32,
        rtt_us: u64,
        cur_cc_bps: u64,
        cal_owd_us: u32,
        jit_us: u32,
        rx_rate_kbps: u32,
        warn: bool,
    ) {
        if delta_frames == 0 {
            return;
        }
        if delta_idr >= 3 {
            let _ = self.diag.trace().trigger_anomaly(
                "tx_idr_storm",
                format!(
                    "peer={} sid={} video_keyframes=+{delta_idr}/s loss={loss_pct:.1}% rtt={}ms",
                    self.peer_id,
                    self.session_id,
                    rtt_us / 1_000,
                ),
                false,
            );
        } else if loss_pct >= 2.0 {
            let _ = self.diag.trace().trigger_anomaly(
                "tx_packet_loss",
                format!(
                    "peer={} sid={} loss={loss_pct:.1}% rtt={}ms tx_q={} cc={}kbps",
                    self.peer_id,
                    self.session_id,
                    rtt_us / 1_000,
                    sender.transport().tx_queue_len(),
                    cur_cc_bps / 1_000,
                ),
                false,
            );
        } else if warn
            && self.peak_cc_bps >= 6_000_000
            && cur_cc_bps.saturating_mul(10) <= self.peak_cc_bps.saturating_mul(5)
            && self.diag.trace().trigger_anomaly(
                "tx_congestion_drop",
                format!(
                    "peer={} sid={} cc={}kbps (peak={}kbps) cal_owd={}ms jit={}ms rx_rate={rx_rate_kbps}kbps",
                    self.peer_id,
                    self.session_id,
                    cur_cc_bps / 1_000,
                    self.peak_cc_bps / 1_000,
                    cal_owd_us / 1_000,
                    jit_us / 1_000,
                ),
                false,
            )
        {
            self.peak_cc_bps = cur_cc_bps;
        }
    }

    fn commit_final_bytes(&self, sender: &UspSender) {
        let final_stats = sender.stats();
        self.diag.update_stream_bytes(
            "sender",
            self.session_id,
            final_stats.transport.rx_bytes,
            final_stats.transport.tx_bytes,
        );
    }
}

/// Bounded schedule for nudging a sleeping/stalled OS display when capture keeps timing out before
/// frame 0 is produced (e.g., Windows DPMS display-off or static DXGI Desktop Duplication).
const FIRST_FRAME_WAKE_SCHEDULE: [Duration; 3] = [
    Duration::from_millis(250),
    Duration::from_millis(750),
    Duration::from_millis(1_500),
];

/// Bounded, one-shot recovery state that triggers display wake nudges if capture times out
/// repeatedly before the first frame of a native stream is delivered.
pub(super) struct FirstFrameWakeRecovery {
    started_at: Instant,
    schedule: &'static [Duration],
    attempts: usize,
    on_wake: Box<dyn FnMut(u8, Duration) + Send>,
}

impl FirstFrameWakeRecovery {
    pub(super) fn new_with_schedule(
        started_at: Instant,
        schedule: &'static [Duration],
        on_wake: impl FnMut(u8, Duration) + Send + 'static,
    ) -> Self {
        Self {
            started_at,
            schedule,
            attempts: 0,
            on_wake: Box::new(on_wake),
        }
    }

    fn for_native_stream(session_id: u64, log_store: Option<Arc<UnbezelLogStore>>) -> Self {
        Self::new_with_schedule(
            Instant::now(),
            &FIRST_FRAME_WAKE_SCHEDULE,
            move |attempt, elapsed| {
                let res = unbezel_platform::wake_display_detailed();
                if let Some(ref store) = log_store {
                    let elapsed_ms = u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX);
                    match res {
                        Ok(unbezel_platform::WakeDisplayOutcome::Woken) => store.record(
                            "info",
                            "usp",
                            format!(
                                "tx first-frame stall wake nudge sid={session_id} attempt={attempt} elapsed={elapsed_ms}ms"
                            ),
                        ),
                        Ok(unbezel_platform::WakeDisplayOutcome::PowerTimerOnly {
                            ref nudge_error,
                        }) => store.record(
                            "warn",
                            "usp",
                            format!(
                                "tx first-frame stall wake nudge degraded (power timer only) sid={session_id} attempt={attempt} elapsed={elapsed_ms}ms: {nudge_error}"
                            ),
                        ),
                        Err(ref err) => store.record(
                            "warn",
                            "usp",
                            format!(
                                "tx first-frame stall wake nudge failed sid={session_id} attempt={attempt} elapsed={elapsed_ms}ms: {err}"
                            ),
                        ),
                    }
                }
            },
        )
    }

    pub(super) fn maybe_trigger(&mut self, now: Instant) -> bool {
        let Some(&threshold) = self.schedule.get(self.attempts) else {
            return false;
        };
        let elapsed = now.saturating_duration_since(self.started_at);
        if elapsed < threshold {
            return false;
        }
        self.attempts = self.attempts.saturating_add(1);
        let attempt = u8::try_from(self.attempts).unwrap_or(u8::MAX);
        (self.on_wake)(attempt, elapsed);
        true
    }
}

/// Focused runner for the standard capture -> encode/hybrid -> transport USP sender loop.
pub(super) struct SenderPipeline<'a> {
    target_width: u32,
    target_height: u32,
    max_width: u32,
    nominal_interval_us: f64,
    capture_timeout: Duration,
    capture: Box<dyn VideoCaptureSource>,
    cursor_source: Option<Box<dyn CursorCaptureSource>>,
    audio_capture: Option<Box<dyn AudioCaptureSource>>,
    sender: UspSender,
    stop: &'a AtomicBool,
    pending_resize: Option<&'a PendingSenderResize>,
    diag: Option<SenderDiagnosticsTracker<'a>>,
    on_fatal_error: Option<&'a (dyn Fn(String) + Send)>,
    fatal_reason: Option<String>,
    consecutive_errors: u32,
    consecutive_send_errors: u32,
    first_frame_delivered: bool,
    first_frame_wake: Option<FirstFrameWakeRecovery>,
    abort_prewarm_if_display_asleep: bool,
    last_captured_frame: Option<(CapturedFrame, Instant)>,
    pending_coalesced: Option<CapturedFrame>,
    next_submit_deadline: Option<Instant>,
    demand_driven: bool,
    pace_capture: bool,
    last_settle_tick_at: Instant,
    last_idle_retry: Option<Instant>,
    last_cursor: Option<(i32, i32, bool, u64)>,
    last_cursor_source_shape_id: u64,
    last_cursor_wire_shape_id: u64,
    audio_pending: Vec<i16>,
    unacked_since: Option<Instant>,
    frames_since_feedback: u32,
}

impl<'a> SenderPipeline<'a> {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn new(
        target_width: u32,
        target_height: u32,
        max_width: u32,
        fps: u32,
        capture: Box<dyn VideoCaptureSource>,
        cursor_source: Option<Box<dyn CursorCaptureSource>>,
        audio_capture: Option<Box<dyn AudioCaptureSource>>,
        sender: UspSender,
        stop: &'a AtomicBool,
        pending_resize: Option<&'a PendingSenderResize>,
        tx_diag: Option<(
            &'a UspDiagnosticsRegistry,
            u64,
            &'a str,
            Option<&'a UnbezelLogStore>,
        )>,
        on_fatal_error: Option<&'a (dyn Fn(String) + Send)>,
    ) -> Self {
        let demand_driven = capture.is_demand_driven();
        Self {
            target_width,
            target_height,
            max_width,
            nominal_interval_us: 1_000_000.0 / f64::from(fps.max(1)),
            capture_timeout: Duration::from_millis(4),
            capture,
            cursor_source,
            audio_capture,
            sender,
            stop,
            pending_resize,
            diag: tx_diag
                .map(|(d, sid, peer, store)| SenderDiagnosticsTracker::new(d, sid, peer, store)),
            on_fatal_error,
            fatal_reason: None,
            consecutive_errors: 0,
            consecutive_send_errors: 0,
            first_frame_delivered: false,
            first_frame_wake: None,
            abort_prewarm_if_display_asleep: false,
            last_captured_frame: None,
            pending_coalesced: None,
            next_submit_deadline: None,
            demand_driven,
            pace_capture: demand_driven,
            last_settle_tick_at: Instant::now(),
            last_idle_retry: None,
            last_cursor: None,
            last_cursor_source_shape_id: 0,
            last_cursor_wire_shape_id: 0,
            audio_pending: Vec::with_capacity(4_800),
            unacked_since: None,
            frames_since_feedback: 0,
        }
    }

    pub(super) fn with_first_frame_wake(mut self, wake: FirstFrameWakeRecovery) -> Self {
        self.first_frame_wake = Some(wake);
        self
    }

    pub(super) fn with_abort_prewarm_if_display_asleep(mut self, abort: bool) -> Self {
        self.abort_prewarm_if_display_asleep = abort;
        self
    }

    pub(super) fn run(mut self) -> Option<String> {
        while !self.stop.load(Ordering::Acquire) {
            let frame_interval = self.current_frame_interval();
            self.apply_pending_resize();
            if self.poll_feedback_and_check_silence() || self.stop.load(Ordering::Acquire) {
                break;
            }
            self.service_auxiliary_channels();
            if self.stop.load(Ordering::Acquire) {
                break;
            }
            if !self.wait_for_demand_driven_deadline() {
                break;
            }
            let Ok(frame_to_submit) = self.acquire_next_or_coalesced_frame(frame_interval) else {
                break;
            };
            if let Some(raw_frame) = frame_to_submit
                && !self.submit_captured_frame(raw_frame, frame_interval)
            {
                break;
            }
            if self.stop.load(Ordering::Acquire) {
                break;
            }
            self.service_auxiliary_channels();
            if let Some(ref mut diag) = self.diag {
                diag.maybe_emit_sample(&self.sender);
            }
        }
        self.finish()
    }

    fn current_frame_interval(&self) -> Duration {
        let pll_us = self.sender.vsync_capture_interval_us();
        let target_interval_us = if pll_us.is_finite() && pll_us > 0.0 {
            pll_us.clamp(
                self.nominal_interval_us * 0.85,
                self.nominal_interval_us * 1.15,
            )
        } else {
            self.nominal_interval_us
        };
        Duration::from_micros(target_interval_us.round().max(1_000.0) as u64)
    }

    fn record_fatal(&mut self, reason: String) {
        self.fatal_reason = Some(reason.clone());
        if let Some(cb) = self.on_fatal_error {
            cb(reason);
        }
    }

    fn apply_pending_resize(&mut self) {
        if let Some((req_w, req_h, req_scale)) = self
            .pending_resize
            .and_then(|slot| slot.lock().ok().and_then(|mut guard| guard.take()))
        {
            let (new_w, new_h) = compute_resized_stream_dims(req_w, req_h, self.max_width);
            if self
                .sender
                .reconfigure_resolution(new_w, new_h, req_scale)
                .is_ok()
            {
                self.target_width = new_w;
                self.target_height = new_h;
                self.last_captured_frame = None;
                self.pending_coalesced = None;
            }
        }
    }

    fn poll_feedback(&mut self) {
        if let Ok(fb) = self.sender.poll_feedback()
            && fb > 0
        {
            self.unacked_since = None;
            self.frames_since_feedback = 0;
        }
    }

    fn poll_feedback_and_check_silence(&mut self) -> bool {
        self.poll_feedback();
        if self.frames_since_feedback >= SENDER_FEEDBACK_SILENCE_MIN_FRAMES
            && self
                .unacked_since
                .is_some_and(|since| since.elapsed() >= SENDER_FEEDBACK_SILENCE_TIMEOUT)
        {
            self.record_fatal("receiver_feedback_timeout: viewer stopped responding".to_owned());
            return true;
        }
        false
    }

    fn service_auxiliary_channels(&mut self) {
        poll_and_send_cursor(
            &mut self.cursor_source,
            &mut self.sender,
            &mut self.last_cursor,
            &mut self.last_cursor_source_shape_id,
            &mut self.last_cursor_wire_shape_id,
        );
        drain_and_send_audio(
            self.capture.as_mut(),
            &mut self.audio_capture,
            &mut self.audio_pending,
            &mut self.sender,
        );
    }

    fn wait_for_demand_driven_deadline(&mut self) -> bool {
        if !self.pace_capture || self.pending_coalesced.is_some() {
            return true;
        }
        let Some(deadline) = self.next_submit_deadline else {
            return true;
        };
        while !self.stop.load(Ordering::Acquire) {
            let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                break;
            };
            std::thread::sleep(remaining.min(Duration::from_millis(2)));
            if !self.stop.load(Ordering::Acquire) {
                self.poll_feedback();
                self.service_auxiliary_channels();
            }
        }
        !self.stop.load(Ordering::Acquire)
    }

    fn acquire_next_or_coalesced_frame(
        &mut self,
        frame_interval: Duration,
    ) -> Result<Option<CapturedFrame>, ()> {
        if self.pending_coalesced.is_some()
            && self
                .next_submit_deadline
                .is_none_or(|d| Instant::now() >= d)
        {
            return Ok(self.pending_coalesced.take());
        }
        let poll_wait = if self.pending_coalesced.is_some()
            && let Some(deadline) = self.next_submit_deadline
        {
            deadline
                .checked_duration_since(Instant::now())
                .unwrap_or(Duration::ZERO)
                .min(self.capture_timeout)
        } else {
            self.capture_timeout
        };
        let cap_start = Instant::now();
        match self.capture.next_frame(poll_wait) {
            Ok(raw_frame) => {
                let cap_wait = cap_start.elapsed();
                let captured_at = Instant::now();
                self.pace_capture = self.demand_driven || cap_wait < Duration::from_millis(1);
                self.consecutive_errors = 0;
                if self.stop.load(Ordering::Acquire) {
                    return Err(());
                }
                Ok(self.coalesce_or_release(raw_frame, captured_at, frame_interval))
            }
            Err(HwError::Timeout(_)) => {
                if self.stop.load(Ordering::Acquire) {
                    return Err(());
                }
                self.handle_capture_timeout(frame_interval)
            }
            Err(HwError::PermissionDenied(msg)) => {
                self.record_fatal(format!(
                    "missing_os_permission: 屏幕录制权限已失效（{msg}）"
                ));
                Err(())
            }
            Err(e) => {
                self.consecutive_errors = self.consecutive_errors.saturating_add(1);
                if self.consecutive_errors >= MAX_CONSECUTIVE_CAPTURE_ERRORS {
                    self.record_fatal(format!("stream_capture_error: {e}"));
                    return Err(());
                }
                Ok(None)
            }
        }
    }

    fn coalesce_or_release(
        &mut self,
        raw_frame: CapturedFrame,
        captured_at: Instant,
        frame_interval: Duration,
    ) -> Option<CapturedFrame> {
        let early_tolerance = frame_interval
            .mul_f64(0.12)
            .max(Duration::from_micros(1_500));
        let is_early = self.next_submit_deadline.is_some_and(|deadline| {
            deadline
                .checked_duration_since(captured_at)
                .is_some_and(|early_by| {
                    self.pending_coalesced.is_some()
                        || self.pace_capture
                        || early_by > early_tolerance
                })
        });
        let merged = match self.pending_coalesced.take() {
            Some(prev) => merge_coalesced_frame(prev, raw_frame),
            None => raw_frame,
        };
        if is_early {
            self.pending_coalesced = Some(merged);
            if self
                .next_submit_deadline
                .is_none_or(|d| Instant::now() >= d)
            {
                return self.pending_coalesced.take();
            }
            None
        } else {
            Some(merged)
        }
    }

    fn handle_capture_timeout(
        &mut self,
        frame_interval: Duration,
    ) -> Result<Option<CapturedFrame>, ()> {
        if self.pending_coalesced.is_some() {
            return Ok(self
                .next_submit_deadline
                .is_none_or(|d| Instant::now() >= d)
                .then(|| self.pending_coalesced.take())
                .flatten());
        }
        self.consecutive_errors = 0;
        if !self.first_frame_delivered {
            if self.abort_prewarm_if_display_asleep && unbezel_platform::is_display_asleep() {
                self.record_fatal(USP_PREWARM_SKIPPED_DISPLAY_ASLEEP.to_owned());
                return Err(());
            }
            if let Some(ref mut wake) = self.first_frame_wake {
                wake.maybe_trigger(Instant::now());
            }
        }
        let retry = self.sender.has_pending_keyframe() || self.sender.has_deferred_capture();
        if retry
            && self
                .last_idle_retry
                .is_none_or(|t| t.elapsed() >= STATIC_IDLE_KEYFRAME_RESEND_COOLDOWN)
            && let Some((ref cached_frame, _)) = self.last_captured_frame
        {
            let send_start = Instant::now();
            match self.sender.send_captured_frame(cached_frame) {
                Ok(report) => {
                    let send_us =
                        u64::try_from(send_start.elapsed().as_micros()).unwrap_or(u64::MAX);
                    self.consecutive_send_errors = 0;
                    self.last_idle_retry = Some(Instant::now());
                    if report.packets_sent > 0 {
                        if let Some(ref mut diag) = self.diag {
                            // A retry of an old capture: its age is not a wait for the encoder.
                            diag.record_tx_frame(
                                &report,
                                0,
                                send_us,
                                self.sender.last_twcc_rtt_us().unwrap_or(0),
                            );
                        }
                        self.frames_since_feedback = self.frames_since_feedback.saturating_add(1);
                        self.unacked_since.get_or_insert_with(Instant::now);
                    }
                }
                Err(e) => return self.handle_send_error(&e).map(|()| None),
            }
        } else if !retry
            && self.sender.has_pending_settle()
            && self.last_settle_tick_at.elapsed() >= frame_interval
            && let Some((ref settled_frame, _)) = self.last_captured_frame
        {
            self.last_settle_tick_at = Instant::now();
            match self.sender.tick_pending_settle(settled_frame) {
                Ok(_) => self.consecutive_send_errors = 0,
                Err(e) => return self.handle_send_error(&e).map(|()| None),
            }
        } else if !retry
            && !self.sender.has_pending_settle()
            && self
                .last_captured_frame
                .as_ref()
                .is_some_and(|(_, ts)| ts.elapsed() >= STATIC_IDLE_KEYFRAME_HOLD)
        {
            self.last_captured_frame = None;
        }
        Ok(None)
    }

    fn handle_send_error(&mut self, err: &unbezel_stream::StreamError) -> Result<(), ()> {
        if self.stop.load(Ordering::Acquire) {
            return Err(());
        }
        if is_fatal_stream_error(err) {
            self.record_fatal(format!("stream_send_error: {err}"));
            return Err(());
        }
        self.consecutive_send_errors = self.consecutive_send_errors.saturating_add(1);
        if self.consecutive_send_errors >= MAX_CONSECUTIVE_STREAM_ERRORS {
            self.record_fatal(format!("stream_send_error: {err}"));
            return Err(());
        }
        std::thread::sleep(Duration::from_millis(5));
        Ok(())
    }

    fn submit_captured_frame(
        &mut self,
        raw_frame: CapturedFrame,
        frame_interval: Duration,
    ) -> bool {
        let submit_start = Instant::now();
        self.last_settle_tick_at = submit_start;
        self.next_submit_deadline = Some(match self.next_submit_deadline {
            Some(prev) if prev + frame_interval > submit_start => prev + frame_interval,
            _ => submit_start + frame_interval,
        });
        let frame = match normalize_captured_frame(raw_frame, self.target_width, self.target_height)
        {
            Ok(f) => f,
            Err(e) => {
                self.consecutive_errors = self.consecutive_errors.saturating_add(1);
                if self.consecutive_errors >= MAX_CONSECUTIVE_CAPTURE_ERRORS {
                    self.record_fatal(format!("stream_capture_error: {e}"));
                    return false;
                }
                return true;
            }
        };
        // Only disarm first-frame wake recovery once frame 0 has normalized cleanly into a usable
        // frame (so a transient initial surface readback failure never leaves static timeouts
        // permanently stuck without either a cached frame or a wake recovery schedule).
        if !self.first_frame_delivered {
            self.first_frame_delivered = true;
            self.first_frame_wake = None;
        }
        if self.sender.should_skip_frame_for_decode_backpressure() {
            if !frame.is_idle {
                self.sender.on_capture_skipped(&frame);
            }
            self.last_captured_frame = Some((frame, Instant::now()));
            return true;
        }
        let wait_us = monotonic_now_us().saturating_sub(frame.capture_ts_us);
        let send_start = Instant::now();
        match self.sender.send_captured_frame(&frame) {
            Ok(report) => {
                let send_us = u64::try_from(send_start.elapsed().as_micros()).unwrap_or(u64::MAX);
                self.consecutive_send_errors = 0;
                if report.packets_sent > 0
                    && !report.is_idle
                    && let Some(ref mut diag) = self.diag
                {
                    diag.record_tx_frame(
                        &report,
                        wait_us,
                        send_us,
                        self.sender.last_twcc_rtt_us().unwrap_or(0),
                    );
                }
                if !report.is_idle {
                    self.frames_since_feedback = self.frames_since_feedback.saturating_add(1);
                    if self.unacked_since.is_none() {
                        self.unacked_since = Some(Instant::now());
                    }
                }
                self.last_captured_frame = Some((frame, Instant::now()));
                true
            }
            Err(e) => {
                if self.handle_send_error(&e).is_err() {
                    return false;
                }
                // A static compositor may never produce another frame: keep the failed capture
                // so a timeout can retry it in full as a keyframe (`HybridCommit.tla` / `VideoCommit.tla`).
                self.sender.request_keyframe();
                self.last_captured_frame = Some((frame, Instant::now()));
                true
            }
        }
    }

    fn finish(mut self) -> Option<String> {
        if let Some(mut src) = self.audio_capture {
            let _ = src.stop();
        }
        let _ = self.capture.stop();
        self.sender.shutdown();
        if let Some(ref diag) = self.diag {
            diag.commit_final_bytes(&self.sender);
        }
        self.fatal_reason
    }
}

struct StandardCaptureBundle {
    capture: Box<dyn VideoCaptureSource>,
    actual_capture: UspCaptureMode,
    cursor_source: Option<Box<dyn CursorCaptureSource>>,
    audio_capture: Option<Box<dyn AudioCaptureSource>>,
    _awake_guard: Option<unbezel_platform::DisplaySleepAssertionGuard>,
}

struct FinalizedStandardSender {
    sender: UspSender,
    accept_bytes: Vec<u8>,
    hardware_accelerated: bool,
    tx_transport_kind: TransportKind,
    sender_udp_port: u16,
    setup_ms: u64,
}

#[allow(clippy::too_many_arguments)]
fn setup_standard_sender_capture(
    params: &SenderLifecycleParams,
    stop: &Arc<WorkerStop>,
    accept: &StreamAccept,
    eff_display_index: u32,
    width: u32,
    height: u32,
    fps: u32,
    logical_width: u32,
    logical_height: u32,
    logical_origin_x: f32,
    logical_origin_y: f32,
) -> Result<StandardCaptureBundle, String> {
    let audio_enabled = accept.audio.is_some();
    let cursor_source = accept
        .cursor_channel_enabled
        .then(|| !stop.stopped())
        .filter(|&ok| ok)
        .and_then(|_| {
            build_cursor_source(
                params.capture_mode,
                CursorCaptureConfig {
                    display_origin_x: logical_origin_x,
                    display_origin_y: logical_origin_y,
                    logical_width,
                    logical_height,
                    stream_width: width,
                    stream_height: height,
                },
            )
        });
    let awake_guard =
        acquire_stream_awake_guard(params.capture_mode, params.speculative_prewarm, stop)?;
    let (capture, actual_capture) = build_and_start_capture(
        stop,
        params.capture_mode,
        Arc::clone(&params.screen_capture),
        eff_display_index,
        width,
        height,
        fps,
        cursor_source.is_none(),
        audio_enabled,
    )?;
    let audio_capture = build_and_start_audio_capture(stop, params.capture_mode, audio_enabled);
    Ok(StandardCaptureBundle {
        capture,
        actual_capture,
        cursor_source,
        audio_capture,
        _awake_guard: awake_guard,
    })
}

struct PreparedStandardSender {
    accept: StreamAccept,
    width: u32,
    height: u32,
    fps: u32,
    bundle: StandardCaptureBundle,
    finalized: FinalizedStandardSender,
}

#[allow(clippy::too_many_arguments)]
fn prepare_standard_sender_session(
    params: &mut SenderLifecycleParams,
    selected_display: DisplaySpec,
    eff_display_index: u32,
    logical_origin_x: f32,
    logical_origin_y: f32,
    payload: &WireStreamOfferPayload,
    stop: &Arc<WorkerStop>,
    bind_policy: UdpBindPolicy,
    quic_fallback: Option<Arc<dyn MediaDatagramTransport>>,
    send_control: &(dyn Fn(ControlMessage) -> Result<(), String> + Send + Sync),
    offer_rx_at: Instant,
) -> Result<Option<PreparedStandardSender>, String> {
    let (mut accept, width, height, fps, logical_width, logical_height) =
        match negotiate_standard_sender_accept(selected_display, params, payload, bind_policy) {
            Ok(v) => v,
            Err(reason) => {
                if let Some(q) = quic_fallback {
                    q.shutdown();
                }
                return Err(reason);
            }
        };

    let mut bundle = match setup_standard_sender_capture(
        params,
        stop,
        &accept,
        eff_display_index,
        width,
        height,
        fps,
        logical_width,
        logical_height,
        logical_origin_x,
        logical_origin_y,
    ) {
        Ok(b) => b,
        Err(reason) => {
            if let Some(q) = quic_fallback {
                q.shutdown();
            }
            return Err(reason);
        }
    };
    if stop.stopped() {
        let _ = bundle.capture.stop();
        if let Some(q) = quic_fallback {
            q.shutdown();
        }
        return Ok(None);
    }

    let finalized = match dial_and_finalize_standard_sender(
        params,
        &mut accept,
        payload,
        stop,
        bind_policy,
        quic_fallback,
        send_control,
        width,
        height,
        fps,
        logical_width,
        logical_height,
        offer_rx_at,
    ) {
        Ok(f) => f,
        Err(reason) => {
            let _ = bundle.capture.stop();
            if stop.stopped() {
                return Ok(None);
            }
            return Err(reason);
        }
    };

    Ok(Some(PreparedStandardSender {
        accept,
        width,
        height,
        fps,
        bundle,
        finalized,
    }))
}

pub(super) fn run_remote_sender_lifecycle<F>(
    mut params: SenderLifecycleParams,
    payload: &WireStreamOfferPayload,
    stop: &Arc<WorkerStop>,
    bind_policy: UdpBindPolicy,
    quic_fallback: Option<Arc<dyn MediaDatagramTransport>>,
    send_control: F,
) where
    F: Fn(ControlMessage) -> Result<(), String> + Send + Sync + 'static,
{
    let offer_rx_at = Instant::now();
    let session_id = params.session_id;
    let send_control = stop.guard_control(send_control);

    if stop.stopped() {
        if let Some(q) = quic_fallback {
            q.shutdown();
        }
        return;
    }

    let handover_deadline = Instant::now() + super::types::SENDER_CAPTURE_HANDOVER_TIMEOUT;
    for retiring in params.retiring_sender_exits.drain(..) {
        let remaining = handover_deadline.saturating_duration_since(Instant::now());
        if !retiring.wait_until_exited_or_stopped(stop, remaining) && stop.stopped() {
            if let Some(q) = quic_fallback {
                q.shutdown();
            }
            return;
        }
    }

    let (eff_display_index, selected_display, logical_origin_x, logical_origin_y) =
        resolve_display_selection(
            params.local_display,
            &params.local_monitors,
            u32::from(payload.offer.stream_id),
        );

    if params.capture_mode == UspCaptureMode::Native
        && params.screen_capture.supports_encoded_video_stream()
    {
        let prebound_ubr3 = params.prebound_ubr3.take();
        run_external_encoded_sender_lifecycle(
            &params,
            selected_display,
            payload,
            stop,
            bind_policy,
            quic_fallback,
            prebound_ubr3,
            send_control,
        );
        return;
    }

    let prepared = match prepare_standard_sender_session(
        &mut params,
        selected_display,
        eff_display_index,
        logical_origin_x,
        logical_origin_y,
        payload,
        stop,
        bind_policy,
        quic_fallback,
        &*send_control,
        offer_rx_at,
    ) {
        Ok(Some(p)) => p,
        Ok(None) => return,
        Err(reason) => {
            let _ = send_control(ControlMessage::StreamRejected { session_id, reason });
            return;
        }
    };

    run_prepared_standard_sender(&params, prepared, stop, offer_rx_at, &send_control);
}

fn run_prepared_standard_sender<G>(
    params: &SenderLifecycleParams,
    mut prepared: PreparedStandardSender,
    stop: &Arc<WorkerStop>,
    offer_rx_at: Instant,
    send_control: &Arc<G>,
) where
    G: Fn(ControlMessage) -> Result<(), String> + Send + Sync + 'static,
{
    let session_id = params.session_id;
    if send_control(ControlMessage::StreamAccept {
        session_id,
        udp_port: prepared.finalized.sender_udp_port,
        accept_bytes: prepared.finalized.accept_bytes,
    })
    .is_err()
    {
        let _ = prepared.bundle.capture.stop();
        prepared.finalized.sender.shutdown();
        return;
    }

    register_standard_sender_diag(
        params,
        &prepared.accept,
        prepared.finalized.tx_transport_kind,
        prepared.width,
        prepared.height,
        prepared.finalized.setup_ms,
        offer_rx_at,
        prepared.bundle.actual_capture,
        prepared.finalized.hardware_accelerated,
    );

    let send_err = Arc::clone(send_control);
    let on_fatal = move |err_reason: String| {
        let _ = send_err(ControlMessage::StreamStop {
            session_id,
            reason: Some(err_reason),
        });
    };
    let mut pipeline = SenderPipeline::new(
        prepared.width,
        prepared.height,
        MAX_STREAM_WIDTH,
        prepared.fps,
        prepared.bundle.capture,
        prepared.bundle.cursor_source,
        prepared.bundle.audio_capture,
        prepared.finalized.sender,
        &stop.flag,
        Some(&params.pending_resize),
        Some((
            &params.diag,
            session_id,
            params.viewer_peer.as_str(),
            params.log_store.as_deref(),
        )),
        Some(&on_fatal),
    );
    if prepared.bundle.actual_capture == UspCaptureMode::Native {
        if params.speculative_prewarm {
            pipeline = pipeline.with_abort_prewarm_if_display_asleep(true);
        } else {
            pipeline = pipeline.with_first_frame_wake(FirstFrameWakeRecovery::for_native_stream(
                session_id,
                params.log_store.clone(),
            ));
        }
    }
    let stop_reason = pipeline.run();
    params
        .diag
        .mark_stream_stopped("sender", session_id, stop_reason);
}

#[allow(clippy::too_many_arguments)]
fn dial_and_finalize_standard_sender(
    params: &mut SenderLifecycleParams,
    accept: &mut StreamAccept,
    payload: &WireStreamOfferPayload,
    stop: &Arc<WorkerStop>,
    bind_policy: UdpBindPolicy,
    quic_fallback: Option<Arc<dyn MediaDatagramTransport>>,
    send_control: &(dyn Fn(ControlMessage) -> Result<(), String> + Send + Sync),
    width: u32,
    height: u32,
    fps: u32,
    logical_width: u32,
    logical_height: u32,
    offer_rx_at: Instant,
) -> Result<FinalizedStandardSender, String> {
    let creds = match build_sender_credentials(params, payload, accept) {
        Ok(c) => c,
        Err(reason) => {
            if let Some(q) = quic_fallback {
                q.shutdown();
            }
            return Err(reason);
        }
    };
    let is_relayed_tx = bind_policy != UdpBindPolicy::PreferRawUdp
        || params.prebound_ubr3.is_some()
        || accept.selected_transport == TransportMode::QuicDatagramFallback;
    let mut sender_cfg =
        build_base_sender_config(width, height, fps, accept, payload, is_relayed_tx);
    let dialer = MediaTransportDialer::new(None, params.wan_relay_server);
    let resolved_tx = dialer.dial_sender_transport(
        SenderDialParams {
            session_id: params.session_id,
            viewer_ip: params.viewer_ip,
            viewer_udp_port: params.viewer_udp_port,
            creds: &creds,
            accept,
            sender_cfg: &mut sender_cfg,
            bind_policy,
            prebound_ubr3: params.prebound_ubr3.take(),
            quic_fallback,
            offered_initial_kbps: payload.offer.initial_bitrate_kbps,
            allow_late_wan_relay_fallback: true,
        },
        configure_wan_relay_sender,
        send_control,
    )?;
    finalize_standard_sender(
        accept,
        &mut sender_cfg,
        resolved_tx,
        payload,
        stop,
        is_relayed_tx,
        width,
        height,
        fps,
        logical_width,
        logical_height,
        offer_rx_at,
    )
}

fn negotiate_standard_sender_accept(
    selected_display: DisplaySpec,
    params: &SenderLifecycleParams,
    payload: &WireStreamOfferPayload,
    bind_policy: UdpBindPolicy,
) -> Result<(StreamAccept, u32, u32, u32, u32, u32), String> {
    let (local_w, local_h, logical_width, logical_height) =
        compute_stream_dimensions(selected_display, u32::from(payload.offer.width));
    let mut local_caps = local_usp_capabilities();
    local_caps.max_width = local_w.min(u32::from(u16::MAX)) as u16;
    local_caps.max_height = local_h.min(u32::from(u16::MAX)) as u16;

    let provisional_port = u16::from(
        payload.offer.preferred_transport == TransportMode::RawUdp
            && params.viewer_udp_port != 0
            && bind_policy == UdpBindPolicy::PreferRawUdp,
    );
    let mut accept = negotiate_sender_stream_accept(&payload.offer, &local_caps, provisional_port);
    if !accept.accepted {
        return Err(format!("negotiation_rejected: {:?}", accept.reject_reason));
    }
    let width = (u32::from(accept.negotiated_width) & !1).max(MIN_STREAM_DIM);
    let height = (u32::from(accept.negotiated_height) & !1).max(MIN_STREAM_DIM);
    let fps = u32::from(accept.negotiated_fps).clamp(1, 240);
    accept.negotiated_width = width as u16;
    accept.negotiated_height = height as u16;
    accept.negotiated_fps = fps as u16;
    Ok((accept, width, height, fps, logical_width, logical_height))
}

fn acquire_stream_awake_guard(
    capture_mode: UspCaptureMode,
    speculative_prewarm: bool,
    stop: &WorkerStop,
) -> Result<Option<unbezel_platform::DisplaySleepAssertionGuard>, String> {
    if capture_mode != UspCaptureMode::Native || stop.stopped() {
        return Ok(None);
    }
    if speculative_prewarm {
        if unbezel_platform::is_display_asleep() {
            return Err(USP_PREWARM_SKIPPED_DISPLAY_ASLEEP.to_owned());
        }
        return Ok(unbezel_platform::DisplaySleepAssertionGuard::acquire(
            "Unbezel Active Remote Screen Stream",
        )
        .ok());
    }
    let guard = unbezel_platform::DisplaySleepAssertionGuard::acquire(
        "Unbezel Active Remote Screen Stream",
    )
    .ok();
    if unbezel_platform::is_display_asleep() {
        let _ = unbezel_platform::wake_display_and_wait(Duration::from_millis(1500));
    }
    Ok(guard)
}

fn build_sender_credentials(
    params: &SenderLifecycleParams,
    payload: &WireStreamOfferPayload,
    accept: &StreamAccept,
) -> Result<SessionCredentials, String> {
    let exporter_secret = derive_usp_exporter_secret(
        params.viewer_peer.as_str(),
        params.local_device_id.as_str(),
        &payload.sender_cert_fp,
        params.session_id,
        &payload.offer.session_id,
        &payload.session_nonce,
    );
    SessionCredentials::new(
        exporter_secret,
        payload.offer.session_id,
        payload.offer.stream_id,
    )
    .map(|c| c.with_cipher_suite(accept.selected_cipher))
    .map_err(|e| format!("invalid_credentials: {e}"))
}

fn build_base_sender_config(
    width: u32,
    height: u32,
    fps: u32,
    accept: &StreamAccept,
    payload: &WireStreamOfferPayload,
    is_relayed_tx: bool,
) -> SenderConfig {
    let mut sender_cfg = SenderConfig::new(width, height, fps, accept.selected_mode);
    sender_cfg.stream_id = payload.offer.stream_id;
    sender_cfg.initial_mtu = usize::from(accept.negotiated_mtu).clamp(512, SAFE_ETHERNET_MTU);
    sender_cfg.poll_mode = PollMode::Blocking {
        poll_timeout: Duration::from_millis(2),
    };
    configure_production_sender(&mut sender_cfg);
    if is_relayed_tx {
        configure_wan_relay_sender(&mut sender_cfg, 0, Some(payload.offer.initial_bitrate_kbps));
    }
    sender_cfg
}

#[allow(clippy::too_many_arguments)]
fn finalize_standard_sender(
    accept: &mut StreamAccept,
    sender_cfg: &mut SenderConfig,
    resolved_tx: super::transport_dialer::ResolvedSenderTransport,
    payload: &WireStreamOfferPayload,
    stop: &Arc<WorkerStop>,
    is_relayed_tx: bool,
    width: u32,
    height: u32,
    fps: u32,
    logical_width: u32,
    logical_height: u32,
    offer_rx_at: Instant,
) -> Result<FinalizedStandardSender, String> {
    accept.selected_transport = resolved_tx.selected_transport;
    accept.receiver_udp_port = resolved_tx.sender_udp_port;
    accept.negotiated_mtu = resolved_tx.effective_mtu as u16;
    let sender_udp_port = resolved_tx.sender_udp_port;
    sender_cfg.initial_mtu = resolved_tx.effective_mtu;

    let resolved_pacer = resolved_tx
        .pacer
        .or_else(|| resolved_tx.transport.pacing_controller());
    let effective_is_relayed = is_relayed_tx
        || resolved_tx.selected_transport == TransportMode::QuicDatagramFallback
        || resolved_tx.transport.kind() != TransportKind::RawUdp;
    let initial_target_bitrate_bps = apply_resolved_sender_transport_policy(
        accept,
        sender_cfg,
        effective_is_relayed,
        width,
        height,
        fps,
        payload.offer.initial_bitrate_kbps,
        resolved_pacer.as_deref(),
    );
    #[cfg(feature = "verify-stream")]
    let initial_target_bitrate_bps = if std::env::var_os("UNBEZEL_HOME").is_some()
        && std::env::var("UNBEZEL_TEST_NET").as_deref() == Ok("low")
    {
        sender_cfg.cc.min_bitrate_bps = 2_000_000;
        sender_cfg.cc.max_bitrate_bps = 2_000_000;
        sender_cfg.cc.initial_bitrate_bps = 2_000_000;
        if let Some(p) = resolved_pacer.as_deref() {
            p.set_target_bps(2_500_000);
        }
        2_000_000
    } else {
        initial_target_bitrate_bps
    };

    let (video_encoder, hardware_accelerated) = build_sender_hw_encoder(
        accept,
        sender_cfg,
        &payload.offer.capabilities.supported_codecs,
        width,
        height,
        fps,
        initial_target_bitrate_bps,
        effective_is_relayed,
        payload.offer.initial_bitrate_kbps,
    );
    if let Some(codec) = wire_to_video_codec(accept.selected_video_codec) {
        sender_cfg.video_codec = codec;
    }
    if stop.stopped() {
        resolved_tx.transport.shutdown();
        return Err("sender stopped".to_owned());
    }

    let sender_encoder_setup_ms =
        u64::try_from(offer_rx_at.elapsed().as_millis()).unwrap_or(u64::MAX);
    let tx_transport_kind = resolved_tx.transport.kind();
    let tx_for_err = Arc::clone(&resolved_tx.transport);
    let mut sender = match UspSender::with_transport(
        *sender_cfg,
        stop.guard_transport(resolved_tx.transport),
        resolved_pacer,
        video_encoder,
    ) {
        Ok(s) => s,
        Err(e) => {
            tx_for_err.shutdown();
            return Err(format!("sender_init_failed: {e}"));
        }
    };
    if !accept.ltr_enabled {
        sender.set_ltr_native_recovery(false);
    }

    let accept_bytes = encode_frame(&WireStreamAcceptPayload {
        accept: accept.clone(),
        logical_width,
        logical_height,
        hardware_accelerated,
    })
    .map_err(|e| {
        sender.shutdown();
        format!("encode_accept_failed: {e}")
    })?;

    Ok(FinalizedStandardSender {
        sender,
        accept_bytes,
        hardware_accelerated,
        tx_transport_kind,
        sender_udp_port,
        setup_ms: sender_encoder_setup_ms,
    })
}

#[allow(clippy::too_many_arguments)]
fn build_sender_hw_encoder(
    accept: &mut StreamAccept,
    sender_cfg: &mut SenderConfig,
    offered_codecs: &[CodecMode],
    width: u32,
    height: u32,
    fps: u32,
    initial_target_bitrate_bps: u64,
    effective_is_relayed: bool,
    offered_initial_kbps: u32,
) -> (Option<Box<dyn HardwareVideoEncoder>>, bool) {
    if accept.selected_mode == StreamMode::SharpDesktop {
        accept.selected_video_codec = CodecMode::YCoCgRLossless;
        return (None, false);
    }
    let initial_encoder_bitrate_bps =
        Some(u32::try_from(initial_target_bitrate_bps).unwrap_or(u32::MAX));
    if let Some((wire_codec, effective_chroma, effective_bit_depth, enc)) = try_create_hw_encoder(
        accept.selected_video_codec,
        offered_codecs,
        width,
        height,
        fps,
        accept.negotiated_slices_per_frame,
        accept.selected_chroma,
        accept.selected_bit_depth,
        accept.hdr_enabled,
        initial_encoder_bitrate_bps,
        accept.ltr_enabled,
    ) {
        let hw = enc.is_hardware_accelerated();
        accept.selected_video_codec = wire_codec;
        accept.selected_chroma = effective_chroma;
        accept.selected_bit_depth = effective_bit_depth;
        if effective_bit_depth != BitDepth::Bit10 {
            accept.hdr_enabled = false;
        }
        return (Some(enc), hw);
    }
    if accept.selected_mode == StreamMode::UltraLowLatencyVideo {
        accept.selected_mode = StreamMode::HybridAdaptive;
        sender_cfg.mode = StreamMode::HybridAdaptive;
        if effective_is_relayed {
            configure_wan_relay_sender(sender_cfg, 0, Some(offered_initial_kbps));
        }
    }
    accept.selected_video_codec = CodecMode::YCoCgRLossless;
    (None, false)
}

#[allow(clippy::too_many_arguments)]
fn register_standard_sender_diag(
    params: &SenderLifecycleParams,
    accept: &StreamAccept,
    tx_transport_kind: TransportKind,
    width: u32,
    height: u32,
    sender_encoder_setup_ms: u64,
    offer_rx_at: Instant,
    actual_capture: UspCaptureMode,
    hardware_accelerated: bool,
) {
    let sender_offer_to_accept_ms =
        u64::try_from(offer_rx_at.elapsed().as_millis()).unwrap_or(u64::MAX);
    let selected_mode_label = stream_mode_label(accept.selected_mode).to_owned();
    let selected_codec_label = codec_mode_label(accept.selected_video_codec).to_owned();
    let tx_transport_label = transport_kind_label(tx_transport_kind).to_owned();
    params.diag.register_stream(UspStreamDiagnostics {
        role: "sender".to_owned(),
        peer_id: params.viewer_peer.as_str().to_owned(),
        session_id: params.session_id,
        transport: tx_transport_label.clone(),
        mode: selected_mode_label.clone(),
        codec: selected_codec_label.clone(),
        width,
        height,
        relayed: params.peer_relayed || tx_transport_kind == TransportKind::EncryptedRelay,
        startup: UspStartupTiming {
            sender_encoder_setup_ms,
            sender_offer_to_accept_ms,
            ..UspStartupTiming::default()
        },
        ..UspStreamDiagnostics::default()
    });
    if let Some(ref store) = params.log_store {
        store.record(
            "info",
            "usp",
            format!(
                "tx accepted peer={} sid={} {}x{} {} {} setup={}ms offer_to_accept={}ms capture={actual_capture:?} hw={hardware_accelerated} mode={selected_mode_label}",
                params.viewer_peer.as_str(),
                params.session_id,
                width,
                height,
                selected_codec_label,
                tx_transport_label,
                sender_encoder_setup_ms,
                sender_offer_to_accept_ms
            ),
        );
    }
}

pub(super) struct SenderWorkerArgs {
    pub(super) session_id: u64,
    pub(super) target_width: u32,
    pub(super) target_height: u32,
    pub(super) fps: u32,
    pub(super) capture: Box<dyn VideoCaptureSource>,
    pub(super) cursor_source: Option<Box<dyn CursorCaptureSource>>,
    pub(super) audio_capture: Option<Box<dyn AudioCaptureSource>>,
    pub(super) sender: UspSender,
    pub(super) stop: Arc<WorkerStop>,
    pub(super) exit_signal: Arc<super::types::WorkerExitSignal>,
    pub(super) active_workers: Arc<AtomicUsize>,
    pub(super) on_fatal_error: Option<Box<dyn Fn(String) + Send>>,
}

pub(super) fn spawn_sender_worker(args: SenderWorkerArgs) -> Result<JoinHandle<()>, String> {
    args.active_workers.fetch_add(1, Ordering::AcqRel);
    let active_workers = Arc::clone(&args.active_workers);
    std::thread::Builder::new()
        .name(format!("unbezel-usp-tx-{}", args.session_id))
        .spawn(move || {
            let _guard = WorkerCountGuard::new(active_workers);
            let _exit = super::types::WorkerExitGuard(args.exit_signal);
            let _ = run_sender_loop(
                args.target_width,
                args.target_height,
                args.target_width,
                args.fps,
                args.capture,
                args.cursor_source,
                args.audio_capture,
                args.sender,
                &args.stop.flag,
                None,
                None,
                args.on_fatal_error.as_deref(),
            );
        })
        .map_err(|e| {
            args.active_workers.fetch_sub(1, Ordering::AcqRel);
            format!("failed to spawn USP sender thread: {e}")
        })
}

#[allow(clippy::too_many_arguments)]
pub(super) fn run_sender_loop(
    target_width: u32,
    target_height: u32,
    max_width: u32,
    fps: u32,
    capture: Box<dyn VideoCaptureSource>,
    cursor_source: Option<Box<dyn CursorCaptureSource>>,
    audio_capture: Option<Box<dyn AudioCaptureSource>>,
    sender: UspSender,
    stop: &AtomicBool,
    pending_resize: Option<&PendingSenderResize>,
    tx_diag: Option<(&UspDiagnosticsRegistry, u64, &str, Option<&UnbezelLogStore>)>,
    on_fatal_error: Option<&(dyn Fn(String) + Send)>,
) -> Option<String> {
    SenderPipeline::new(
        target_width,
        target_height,
        max_width,
        fps,
        capture,
        cursor_source,
        audio_capture,
        sender,
        stop,
        pending_resize,
        tx_diag,
        on_fatal_error,
    )
    .run()
}

struct StartedExternalVideo {
    accept: StreamAccept,
    stream_handle: Box<dyn EncodedVideoStreamHandle>,
    stream_info: Option<unbezel_platform::EncodedVideoStreamInfo>,
    negotiated_codec: EncodedVideoCodec,
    width: u32,
    height: u32,
    fps: u32,
    logical_width: u32,
    logical_height: u32,
    initial_bitrate_bps: u32,
    setup_ms: u64,
}

fn negotiate_and_start_external_video(
    params: &SenderLifecycleParams,
    selected_display: DisplaySpec,
    payload: &WireStreamOfferPayload,
    stop: &WorkerStop,
    bind_policy: UdpBindPolicy,
    offer_rx_at: Instant,
) -> Result<Option<StartedExternalVideo>, String> {
    let offer_max_dim = u32::from(payload.offer.width).max(u32::from(payload.offer.height));
    let (req_w, req_h, logical_width, logical_height) =
        compute_external_encoded_dimensions(selected_display, offer_max_dim);
    let mut local_caps = external_encoded_usp_capabilities(&payload.offer);
    local_caps.max_width = req_w.min(u32::from(u16::MAX)) as u16;
    local_caps.max_height = req_h.min(u32::from(u16::MAX)) as u16;

    let provisional_port = u16::from(
        payload.offer.preferred_transport == TransportMode::RawUdp
            && params.viewer_udp_port != 0
            && bind_policy == UdpBindPolicy::PreferRawUdp,
    );
    let mut accept = negotiate_stream_accept(&payload.offer, &local_caps, provisional_port);
    if !accept.accepted {
        return Err(format!("negotiation_rejected: {:?}", accept.reject_reason));
    }

    let fps = u32::from(accept.negotiated_fps).clamp(15, 60);
    let requested_codec = match accept.selected_video_codec {
        CodecMode::Hevc => EncodedVideoCodec::Hevc,
        _ => EncodedVideoCodec::H264,
    };
    let initial_bitrate_bps = payload
        .offer
        .initial_bitrate_kbps
        .clamp(2_000, 12_000)
        .saturating_mul(1_000);

    if stop.admit_capture().is_err() {
        return Ok(None);
    }
    let mut stream_handle = params
        .screen_capture
        .start_encoded_video_stream(EncodedVideoStreamConfig {
            codec: requested_codec,
            width: req_w,
            height: req_h,
            fps,
            bitrate_bps: initial_bitrate_bps,
        })
        .map_err(|err| format!("external_video_start_failed: {err}"))?;

    let setup_ms = u64::try_from(offer_rx_at.elapsed().as_millis()).unwrap_or(u64::MAX);
    if stop.stopped() {
        stream_handle.stop();
        return Ok(None);
    }
    let stream_info = stream_handle.stream_info();
    let (actual_w, actual_h) = stream_handle.negotiated_dimensions();
    let width = (actual_w & !1).clamp(MIN_STREAM_DIM, MAX_STREAM_WIDTH);
    let height = (actual_h & !1).clamp(MIN_STREAM_DIM, MAX_STREAM_HEIGHT);
    let negotiated_codec = stream_handle.negotiated_codec();
    apply_external_accept_fields(&mut accept, negotiated_codec, width, height, fps);

    Ok(Some(StartedExternalVideo {
        accept,
        stream_handle,
        stream_info,
        negotiated_codec,
        width,
        height,
        fps,
        logical_width,
        logical_height,
        initial_bitrate_bps,
        setup_ms,
    }))
}

#[allow(clippy::too_many_arguments)]
fn dial_and_finalize_external_sender(
    params: &SenderLifecycleParams,
    started: &mut StartedExternalVideo,
    payload: &WireStreamOfferPayload,
    stop: &Arc<WorkerStop>,
    bind_policy: UdpBindPolicy,
    quic_fallback: Option<Arc<dyn MediaDatagramTransport>>,
    prebound_ubr3: Option<PreboundUbr3Relay>,
    send_control: &(dyn Fn(ControlMessage) -> Result<(), String> + Send + Sync),
) -> Result<(UspSender, Vec<u8>, TransportKind, u16), String> {
    let creds = match build_sender_credentials(params, payload, &started.accept) {
        Ok(c) => c,
        Err(reason) => {
            if let Some(q) = quic_fallback {
                q.shutdown();
            }
            return Err(reason);
        }
    };
    let is_relayed_ext = bind_policy != UdpBindPolicy::PreferRawUdp
        || prebound_ubr3.is_some()
        || started.accept.selected_transport == TransportMode::QuicDatagramFallback;
    let mut sender_cfg = build_external_sender_config(
        started.width,
        started.height,
        started.fps,
        started.negotiated_codec,
        started.initial_bitrate_bps,
        &started.accept,
        payload,
        is_relayed_ext,
    );

    let dialer = MediaTransportDialer::new(None, params.wan_relay_server);
    let resolved_tx = dialer.dial_sender_transport(
        SenderDialParams {
            session_id: params.session_id,
            viewer_ip: params.viewer_ip,
            viewer_udp_port: params.viewer_udp_port,
            creds: &creds,
            accept: &started.accept,
            sender_cfg: &mut sender_cfg,
            bind_policy,
            prebound_ubr3,
            quic_fallback,
            offered_initial_kbps: payload.offer.initial_bitrate_kbps,
            allow_late_wan_relay_fallback: false,
        },
        configure_wan_relay_sender,
        send_control,
    )?;

    started.accept.selected_transport = resolved_tx.selected_transport;
    started.accept.receiver_udp_port = resolved_tx.sender_udp_port;
    started.accept.negotiated_mtu = resolved_tx.effective_mtu as u16;
    let sender_udp_port = resolved_tx.sender_udp_port;
    sender_cfg.initial_mtu = resolved_tx.effective_mtu;

    let resolved_pacer = resolved_tx
        .pacer
        .or_else(|| resolved_tx.transport.pacing_controller());
    let effective_is_relayed_ext = is_relayed_ext
        || resolved_tx.selected_transport == TransportMode::QuicDatagramFallback
        || resolved_tx.transport.kind() != TransportKind::RawUdp;
    if effective_is_relayed_ext && !is_relayed_ext {
        let wan_bps = apply_resolved_sender_transport_policy(
            &mut started.accept,
            &mut sender_cfg,
            true,
            started.width,
            started.height,
            started.fps,
            payload.offer.initial_bitrate_kbps,
            resolved_pacer.as_deref(),
        );
        started
            .stream_handle
            .set_bitrate(u32::try_from(wan_bps).unwrap_or(u32::MAX));
    }

    let tx_transport_kind = resolved_tx.transport.kind();
    let tx_for_err = Arc::clone(&resolved_tx.transport);
    let mut sender = UspSender::with_transport(
        sender_cfg,
        stop.guard_transport(resolved_tx.transport),
        resolved_pacer,
        None,
    )
    .map_err(|e| {
        tx_for_err.shutdown();
        format!("sender_init_failed: {e}")
    })?;

    let accept_bytes = encode_frame(&WireStreamAcceptPayload {
        accept: started.accept.clone(),
        logical_width: started.logical_width,
        logical_height: started.logical_height,
        hardware_accelerated: true,
    })
    .map_err(|e| {
        sender.shutdown();
        format!("encode_accept_failed: {e}")
    })?;

    Ok((sender, accept_bytes, tx_transport_kind, sender_udp_port))
}

/// Lifecycle for external hardware-encoded Annex-B video streams (such as Android Enhanced Mode
/// `MediaCodec` daemon), bypassing CPU pixel readbacks and in-process software/hybrid tiling.
#[allow(clippy::too_many_arguments)]
pub(super) fn run_external_encoded_sender_lifecycle(
    params: &SenderLifecycleParams,
    selected_display: DisplaySpec,
    payload: &WireStreamOfferPayload,
    stop: &Arc<WorkerStop>,
    bind_policy: UdpBindPolicy,
    quic_fallback: Option<Arc<dyn MediaDatagramTransport>>,
    prebound_ubr3: Option<PreboundUbr3Relay>,
    send_control: Arc<dyn Fn(ControlMessage) -> Result<(), String> + Send + Sync>,
) {
    let offer_rx_at = Instant::now();
    let session_id = params.session_id;
    let reject = |reason: String| {
        let _ = send_control(ControlMessage::StreamRejected { session_id, reason });
    };

    let mut started = match negotiate_and_start_external_video(
        params,
        selected_display,
        payload,
        stop,
        bind_policy,
        offer_rx_at,
    ) {
        Ok(Some(s)) => s,
        Ok(None) => {
            if let Some(q) = quic_fallback {
                q.shutdown();
            }
            return;
        }
        Err(reason) => {
            if let Some(q) = quic_fallback {
                q.shutdown();
            }
            reject(reason);
            return;
        }
    };

    let (mut sender, accept_bytes, tx_transport_kind, sender_udp_port) =
        match dial_and_finalize_external_sender(
            params,
            &mut started,
            payload,
            stop,
            bind_policy,
            quic_fallback,
            prebound_ubr3,
            &*send_control,
        ) {
            Ok(v) => v,
            Err(reason) => {
                started.stream_handle.stop();
                reject(reason);
                return;
            }
        };

    if send_control(ControlMessage::StreamAccept {
        session_id,
        udp_port: sender_udp_port,
        accept_bytes,
    })
    .is_err()
    {
        started.stream_handle.stop();
        sender.shutdown();
        return;
    }

    register_external_sender_diag(
        params,
        started.stream_info.as_ref(),
        started.negotiated_codec,
        tx_transport_kind,
        started.width,
        started.height,
        started.setup_ms,
        offer_rx_at,
    );

    let stop_reason = run_external_encoded_sender_loop(
        session_id,
        params.viewer_peer.as_str(),
        started.width,
        started.height,
        started.stream_handle,
        sender,
        &stop.flag,
        offer_rx_at,
        &params.diag,
        params.log_store.as_deref(),
        &move |reason: String| {
            let _ = send_control(ControlMessage::StreamStop {
                session_id,
                reason: Some(reason),
            });
        },
    );
    params
        .diag
        .mark_stream_stopped("sender", session_id, stop_reason);
}

fn apply_external_accept_fields(
    accept: &mut StreamAccept,
    negotiated_codec: EncodedVideoCodec,
    width: u32,
    height: u32,
    fps: u32,
) {
    accept.selected_mode = StreamMode::UltraLowLatencyVideo;
    accept.selected_video_codec = encoded_codec_to_wire(negotiated_codec);
    accept.negotiated_width = width as u16;
    accept.negotiated_height = height as u16;
    accept.negotiated_fps = fps as u16;
    accept.negotiated_slices_per_frame = 1;
    accept.audio = None;
    accept.cursor_channel_enabled = false;
    accept.ltr_enabled = false;
    accept.hdr_enabled = false;
    accept.selected_chroma = ChromaFormat::Yuv420;
    accept.selected_bit_depth = BitDepth::Bit8;
}

#[allow(clippy::too_many_arguments)]
fn build_external_sender_config(
    width: u32,
    height: u32,
    fps: u32,
    negotiated_codec: EncodedVideoCodec,
    initial_bitrate_bps: u32,
    accept: &StreamAccept,
    payload: &WireStreamOfferPayload,
    is_relayed_ext: bool,
) -> SenderConfig {
    let mut sender_cfg = SenderConfig::new(width, height, fps, StreamMode::UltraLowLatencyVideo);
    sender_cfg.stream_id = payload.offer.stream_id;
    sender_cfg.initial_mtu = usize::from(accept.negotiated_mtu).clamp(512, SAFE_ETHERNET_MTU);
    sender_cfg.poll_mode = PollMode::Blocking {
        poll_timeout: Duration::from_millis(2),
    };
    sender_cfg.video_codec = encoded_codec_to_hw(negotiated_codec);
    sender_cfg.external_video_encoder = true;
    sender_cfg.cc.initial_bitrate_bps = u64::from(initial_bitrate_bps);
    sender_cfg.cc.min_bitrate_bps = 800_000;
    sender_cfg.cc.max_bitrate_bps = 16_000_000;
    configure_production_sender(&mut sender_cfg);
    if is_relayed_ext {
        configure_wan_relay_sender(&mut sender_cfg, 0, Some(payload.offer.initial_bitrate_kbps));
    }
    sender_cfg
}

#[allow(clippy::too_many_arguments)]
fn register_external_sender_diag(
    params: &SenderLifecycleParams,
    stream_info: Option<&unbezel_platform::EncodedVideoStreamInfo>,
    negotiated_codec: EncodedVideoCodec,
    tx_transport_kind: TransportKind,
    width: u32,
    height: u32,
    sender_encoder_setup_ms: u64,
    offer_rx_at: Instant,
) {
    let sender_offer_to_accept_ms =
        u64::try_from(offer_rx_at.elapsed().as_millis()).unwrap_or(u64::MAX);
    let codec_str = codec_mode_label(encoded_codec_to_wire(negotiated_codec)).to_owned();
    let transport_str = transport_kind_label(tx_transport_kind).to_owned();
    let daemon_codec_setup_ms = stream_info.map_or(0, |i| i.codec_setup_ms);
    let daemon_mirror_setup_ms = stream_info.map_or(0, |i| i.mirror_setup_ms);
    let encoder_name = stream_info
        .filter(|i| !i.encoder_name.is_empty())
        .map(|i| i.encoder_name.clone());
    let mirror_backend = stream_info
        .filter(|i| !i.mirror_backend.is_empty())
        .map(|i| i.mirror_backend.clone());
    let low_latency_active = stream_info.map(|i| i.low_latency_active);
    params.diag.register_stream(UspStreamDiagnostics {
        role: "sender".to_owned(),
        peer_id: params.viewer_peer.as_str().to_owned(),
        session_id: params.session_id,
        transport: transport_str.clone(),
        mode: stream_mode_label(StreamMode::UltraLowLatencyVideo).to_owned(),
        codec: codec_str.clone(),
        encoder_name: encoder_name.clone(),
        mirror_backend: mirror_backend.clone(),
        low_latency_active,
        width,
        height,
        relayed: params.peer_relayed || tx_transport_kind == TransportKind::EncryptedRelay,
        startup: UspStartupTiming {
            sender_encoder_setup_ms,
            sender_offer_to_accept_ms,
            daemon_codec_setup_ms,
            daemon_mirror_setup_ms,
            ..UspStartupTiming::default()
        },
        ..UspStreamDiagnostics::default()
    });
    if let Some(ref store) = params.log_store {
        store.record(
            "info",
            "usp",
            format!(
                "external tx started peer={} sid={} {}x{} {} {} enc={} mirror={} ll={:?} setup={}ms(codec={}ms,mirror={}ms) accept={}ms",
                params.viewer_peer.as_str(),
                params.session_id,
                width,
                height,
                codec_str,
                transport_str,
                encoder_name.as_deref().unwrap_or("unknown"),
                mirror_backend.as_deref().unwrap_or("unknown"),
                low_latency_active,
                sender_encoder_setup_ms,
                daemon_codec_setup_ms,
                daemon_mirror_setup_ms,
                sender_offer_to_accept_ms
            ),
        );
    }
}

struct ExternalEncodedSenderPipeline<'a> {
    session_id: u64,
    peer_id: &'a str,
    stream_w: u32,
    stream_h: u32,
    handle: Box<dyn EncodedVideoStreamHandle>,
    sender: UspSender,
    stop: &'a AtomicBool,
    offer_rx_at: Instant,
    diag: &'a UspDiagnosticsRegistry,
    log_store: Option<&'a UnbezelLogStore>,
    on_stop_reason: &'a (dyn Fn(String) + Send),
    stop_reason: Option<String>,
    consecutive_send_errors: u32,
    last_keyframe_req: Option<Instant>,
    first_frame_sent: bool,
    last_frame_at: Option<Instant>,
    window_start: Instant,
    window_frames: u32,
    window_bytes: u64,
    total_frames_sent: u64,
    total_keyframes_sent: u64,
    last_encode_wait_us: u64,
    last_send_us: u64,
    last_interval_us: u64,
    unacked_since: Option<Instant>,
    frames_since_feedback: u32,
}

impl ExternalEncodedSenderPipeline<'_> {
    fn run(mut self) -> Option<String> {
        let poll_timeout = Duration::from_millis(20);
        while !self.stop.load(Ordering::Acquire) {
            if self.service_control_and_feedback() || self.stop.load(Ordering::Acquire) {
                break;
            }
            if !self.poll_and_send_frame(poll_timeout) {
                break;
            }
            self.maybe_emit_window_sample();
        }
        self.finish()
    }

    fn service_control_and_feedback(&mut self) -> bool {
        if let Ok(fb) = self.sender.poll_feedback()
            && fb > 0
        {
            self.unacked_since = None;
            self.frames_since_feedback = 0;
        }
        if self.frames_since_feedback >= SENDER_FEEDBACK_SILENCE_MIN_FRAMES
            && self
                .unacked_since
                .is_some_and(|since| since.elapsed() >= SENDER_FEEDBACK_SILENCE_TIMEOUT)
        {
            let reason = "receiver_feedback_timeout: viewer stopped responding".to_owned();
            self.stop_reason = Some(reason.clone());
            (self.on_stop_reason)(reason);
            return true;
        }
        if self.sender.has_pending_keyframe()
            && self
                .last_keyframe_req
                .is_none_or(|t| t.elapsed() >= STATIC_IDLE_KEYFRAME_RESEND_COOLDOWN)
        {
            self.handle.request_keyframe();
            self.last_keyframe_req = Some(Instant::now());
        }
        if let Some(bitrate_bps) = self.sender.take_bitrate_update() {
            self.handle.set_bitrate(bitrate_bps);
        }
        false
    }

    fn poll_and_send_frame(&mut self, poll_timeout: Duration) -> bool {
        let wait_start = Instant::now();
        match self.handle.next_frame(poll_timeout) {
            Ok(Some(frame)) => {
                if self.stop.load(Ordering::Acquire) {
                    return false;
                }
                if frame.width != self.stream_w || frame.height != self.stream_h {
                    let reason = "orientation_changed".to_owned();
                    self.stop_reason = Some(reason.clone());
                    (self.on_stop_reason)(reason);
                    return false;
                }
                let encode_wait_us =
                    u64::try_from(wait_start.elapsed().as_micros()).unwrap_or(u64::MAX);
                let frame_interval_us = self.last_frame_at.map_or(0, |prev| {
                    u64::try_from(prev.elapsed().as_micros()).unwrap_or(u64::MAX)
                });
                self.last_frame_at = Some(Instant::now());
                let hw_codec = encoded_codec_to_hw(frame.codec);
                let ts_us = if frame.pts_us > 0 {
                    frame.pts_us as u32
                } else {
                    monotonic_now_us() as u32
                };
                let payload_len = frame.annex_b.len();
                let send_start = Instant::now();
                match self.sender.send_preencoded_video_frame(
                    hw_codec,
                    &frame.annex_b,
                    frame.is_keyframe,
                    ts_us,
                ) {
                    Ok(report) if report.packets_sent == 0 => true,
                    Ok(report) => {
                        let send_us =
                            u64::try_from(send_start.elapsed().as_micros()).unwrap_or(u64::MAX);
                        self.record_sent_frame(
                            report.frame_id,
                            payload_len,
                            frame.is_keyframe,
                            encode_wait_us,
                            send_us,
                            frame_interval_us,
                        );
                        true
                    }
                    Err(e) => self.handle_send_error(&e),
                }
            }
            Ok(None) => true,
            Err(err) => {
                if !self.stop.load(Ordering::Acquire) {
                    let msg = err.to_string();
                    let reason = if msg.contains("orientation_changed") {
                        "orientation_changed".to_owned()
                    } else {
                        format!("external_video_error: {msg}")
                    };
                    self.stop_reason = Some(reason.clone());
                    (self.on_stop_reason)(reason);
                }
                false
            }
        }
    }

    fn record_sent_frame(
        &mut self,
        frame_id: Option<u32>,
        payload_len: usize,
        is_keyframe: bool,
        encode_wait_us: u64,
        send_us: u64,
        frame_interval_us: u64,
    ) {
        self.consecutive_send_errors = 0;
        self.frames_since_feedback = self.frames_since_feedback.saturating_add(1);
        if self.unacked_since.is_none() {
            self.unacked_since = Some(Instant::now());
        }
        self.total_frames_sent = self.total_frames_sent.saturating_add(1);
        if is_keyframe {
            self.total_keyframes_sent = self.total_keyframes_sent.saturating_add(1);
        }
        self.window_frames = self.window_frames.saturating_add(1);
        self.window_bytes = self.window_bytes.saturating_add(payload_len as u64);
        self.last_encode_wait_us = encode_wait_us;
        self.last_send_us = send_us;
        self.last_interval_us = frame_interval_us;

        if !self.first_frame_sent {
            self.first_frame_sent = true;
            let first_ms =
                u64::try_from(self.offer_rx_at.elapsed().as_millis()).unwrap_or(u64::MAX);
            self.diag
                .update_startup_timing("sender", self.session_id, |s| {
                    s.sender_first_frame_ms = first_ms;
                });
            if let Some(store) = self.log_store {
                store.record(
                    "info",
                    "usp",
                    format!(
                        "external tx first frame peer={} sid={} first_frame={first_ms}ms bytes={payload_len} key={is_keyframe} send_us={send_us}",
                        self.peer_id, self.session_id
                    ),
                );
            }
        }

        let rtt_us = self
            .sender
            .last_twcc_rtt_us()
            .unwrap_or_else(|| u64::from(self.sender.stats().transport.rtt.p50_us));
        self.diag.trace().record_fast(
            TraceEventKind::VideoTx,
            self.session_id,
            Some(self.peer_id),
            frame_id.unwrap_or(self.total_frames_sent as u32),
            u32::try_from(payload_len).unwrap_or(u32::MAX),
            is_keyframe,
            encode_wait_us,
            send_us,
            frame_interval_us,
            rtt_us,
            None,
        );
    }

    fn handle_send_error(&mut self, err: &unbezel_stream::StreamError) -> bool {
        if self.stop.load(Ordering::Acquire) {
            return false;
        }
        if is_fatal_stream_error(err) {
            let reason = format!("stream_send_error: {err}");
            self.stop_reason = Some(reason.clone());
            (self.on_stop_reason)(reason);
            return false;
        }
        self.consecutive_send_errors = self.consecutive_send_errors.saturating_add(1);
        if self.consecutive_send_errors >= MAX_CONSECUTIVE_STREAM_ERRORS {
            let reason = format!("stream_send_error: {err}");
            self.stop_reason = Some(reason.clone());
            (self.on_stop_reason)(reason);
            return false;
        }
        self.sender.request_keyframe();
        std::thread::sleep(Duration::from_millis(5));
        true
    }

    fn maybe_emit_window_sample(&mut self) {
        let win_dt = self.window_start.elapsed();
        if win_dt < Duration::from_secs(1) {
            return;
        }
        let secs = win_dt.as_secs_f32().max(0.001);
        let fps = (self.window_frames as f32) / secs;
        let kbps = (((self.window_bytes as f64) * 8.0) / (f64::from(secs) * 1000.0)).round() as u32;
        let s_stats = self.sender.stats();
        let loss_pct = ((s_stats.cc.loss_rate * 100.0) as f32).clamp(0.0, 100.0);
        self.diag.update_stream_sample(
            "sender",
            self.session_id,
            UspSecondSample {
                ts_ms: 0,
                fps,
                bitrate_kbps: kbps,
                rtt_us: u64::from(s_stats.transport.rtt.p50_us),
                rtt_p99_us: u64::from(s_stats.transport.rtt.p99_us),
                loss_pct,
                fec_recovered: 0,
                frames_dropped: s_stats.transport.tx_queue_drops,
                decode_us: 0,
                frame_prep_us: 0,
                frame_interval_us: self.last_interval_us,
                encode_wait_us: self.last_encode_wait_us,
                send_us: self.last_send_us,
                keyframes: self.total_keyframes_sent,
            },
            self.total_frames_sent,
            s_stats.transport.tx_queue_drops,
            self.total_keyframes_sent,
            s_stats.transport.rx_bytes,
            s_stats.transport.tx_bytes,
            true,
        );
        self.window_frames = 0;
        self.window_bytes = 0;
        self.window_start = Instant::now();
    }

    fn finish(mut self) -> Option<String> {
        self.handle.stop();
        self.sender.shutdown();
        let final_stats = self.sender.stats();
        self.diag.update_stream_bytes(
            "sender",
            self.session_id,
            final_stats.transport.rx_bytes,
            final_stats.transport.tx_bytes,
        );
        self.stop_reason
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn run_external_encoded_sender_loop(
    session_id: u64,
    peer_id: &str,
    stream_w: u32,
    stream_h: u32,
    handle: Box<dyn EncodedVideoStreamHandle>,
    sender: UspSender,
    stop: &AtomicBool,
    offer_rx_at: Instant,
    diag: &UspDiagnosticsRegistry,
    log_store: Option<&UnbezelLogStore>,
    on_stop_reason: &(dyn Fn(String) + Send),
) -> Option<String> {
    ExternalEncodedSenderPipeline {
        session_id,
        peer_id,
        stream_w,
        stream_h,
        handle,
        sender,
        stop,
        offer_rx_at,
        diag,
        log_store,
        on_stop_reason,
        stop_reason: None,
        consecutive_send_errors: 0,
        last_keyframe_req: None,
        first_frame_sent: false,
        last_frame_at: None,
        window_start: Instant::now(),
        window_frames: 0,
        window_bytes: 0,
        total_frames_sent: 0,
        total_keyframes_sent: 0,
        last_encode_wait_us: 0,
        last_send_us: 0,
        last_interval_us: 0,
        unacked_since: None,
        frames_since_feedback: 0,
    }
    .run()
}
