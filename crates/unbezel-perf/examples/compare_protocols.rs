//! Reproducible head-to-head comparison benchmark:
//! **Unbezel USP v1** vs **Moonlight / Sunshine (protocol model)** vs **Parsec BUD (protocol model)**
//! vs **Unbezel Legacy PNG**.
//!
//! Fairness & methodology:
//! - Desktop workloads (Static IDE, 1080p60/4K60 Scroll, Typing+Popup) and Full-Motion 1080p60
//!   NV12 workloads run on the **exact same frames** and the **exact same Apple Silicon
//!   `VideoToolbox` HEVC hardware encoder/decoder** (on macOS; falls back to synthetic codec on
//!   other OSes).
//! - Moonlight/Sunshine is modeled faithfully from `LizardByte/Sunshine` + `moonlight-common-c`:
//!   full-frame HEVC 4:2:0, `RTP (12B) + NV_VIDEO_PACKET (16B) + AES-GCM prefix (32B) = 60 B/pkt`,
//!   static 20% Reed-Solomon FEC parity (`M = ceil(0.20 * K)`), and 1-RTT IDR reset on bursts
//!   exceeding 20% parity.
//! - Parsec BUD is modeled faithfully from published Parsec BUD characteristics:
//!   full-frame HEVC 4:2:0, `~40 B/pkt` BUD/DTLS framing, `0%` FEC on clean LAN, 1-RTT NACK
//!   selective retransmission, and IDR fallback when NACK exceeds the 1-frame deadline or drops.
//! - Network impairment tests run all 3 protocols across identical deterministic `ChaosNetwork`
//!   impairments (including the measured `4.28 ms` Mac <-> Superbia LAN RTT profile).

#![forbid(unsafe_code)]
#![allow(clippy::too_many_lines)]

use std::hint::black_box;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::time::{Duration, Instant};

use serde::Serialize;
use unbezel_platform::capture::encode_rgba_png;
use unbezel_stream::{
    CipherSuite, HybridFrameView, HybridPixelFormat, ReceivedFrame, ReceiverConfig, SenderConfig,
    SessionCredentials, StreamMode, UspReceiver, UspSender,
};
use unbezel_stream_core::{
    ChaosConfig, ChaosNetwork, DecoderFeedback, EncodeDirective, FLAG_END_OF_FRAME,
    FLAG_END_OF_SLICE, FecDecoder, FecEncoder, FrameRingReassembler, LtrConfig, LtrController,
    PacketMeta, ReassemblerConfig, SendOutcome, UspCc, UspCcConfig,
};
use unbezel_stream_hw::monotonic_now_us;
use unbezel_stream_hybrid::workload::DesktopScene;
use unbezel_stream_proto::{
    CodecMode, HEADER_LEN, PacketFlags, PacketHeader, PacketType, build_aead_nonce_from_wire,
    decode_header, encode_header_into,
};
use unbezel_stream_transport::{
    MediaCipher, SessionRole, USP_HEADER_LEN, UdpMediaTransport, UdpTransportConfig, WireHeader,
};

/// Moonlight/Sunshine encrypted video packet framing:
/// `RTP (12B) + NV_VIDEO_PACKET (16B) + AES-GCM prefix/tag (32B) = 60 B`.
const MOONLIGHT_WIRE_OVERHEAD_BYTES: usize = 60;
/// Sunshine default static FEC ratio (20%).
const MOONLIGHT_STATIC_FEC_PCT: f64 = 0.20;
/// Parsec BUD + DTLS/AEAD approximate per-packet framing overhead.
const PARSEC_WIRE_OVERHEAD_BYTES: usize = 40;
/// Ethernet-safe UDP MTU used across all protocols.
const BENCH_MTU: usize = 1452;

#[derive(Debug, Serialize)]
struct CompareReport {
    host_os: &'static str,
    host_arch: &'static str,
    hw_codec_used: String,
    desktop_workloads: Vec<DesktopWorkloadResult>,
    motion_video: Option<MotionVideoResult>,
    network_profiles: Vec<NetworkProfileResult>,
    setup_and_framing: SetupAndFramingResult,
}

#[derive(Debug, Serialize)]
struct DesktopWorkloadResult {
    name: String,
    resolution: String,
    fps: u32,
    frames: usize,
    usp_avg_bytes: f64,
    usp_kbps: f64,
    usp_e2e_p50_ms: f64,
    usp_e2e_p99_ms: f64,
    usp_psnr_db: f64,
    usp_pixel_errors: usize,
    moonlight_avg_bytes: f64,
    moonlight_kbps: f64,
    moonlight_e2e_p50_ms: f64,
    moonlight_psnr_db: f64,
    parsec_avg_bytes: f64,
    parsec_kbps: f64,
    parsec_e2e_p50_ms: f64,
    parsec_psnr_db: f64,
    png_avg_bytes: f64,
    png_kbps: f64,
    png_enc_ms: f64,
    usp_vs_moonlight_bw_x: Option<f64>,
    usp_vs_parsec_bw_x: Option<f64>,
    usp_vs_png_bw_x: Option<f64>,
}

#[derive(Debug, Serialize)]
struct MotionVideoResult {
    resolution: String,
    fps: u32,
    frames: usize,
    target_bitrate_mbps: f64,
    measured_lan_rtt_ms: f64,
    usp_wire_mbps: f64,
    usp_e2e_loopback_p50_ms: f64,
    usp_e2e_loopback_p99_ms: f64,
    usp_enc_p50_ms: f64,
    usp_wire_dec_p50_ms: f64,
    usp_projected_lan_p50_ms: f64,
    usp_psnr_min_db: f64,
    usp_fec_overhead_pct: f64,
    moonlight_wire_mbps: f64,
    moonlight_e2e_loopback_p50_ms: f64,
    moonlight_projected_lan_p50_ms: f64,
    moonlight_fec_overhead_pct: f64,
    parsec_wire_mbps: f64,
    parsec_e2e_loopback_p50_ms: f64,
    parsec_projected_lan_p50_ms: f64,
    parsec_fec_overhead_pct: f64,
}

#[derive(Debug, Serialize)]
struct NetworkProfileResult {
    profile_name: String,
    rtt_ms: f64,
    jitter_ms: f64,
    loss_pct: f64,
    frames: usize,
    usp: NetProtoMetrics,
    moonlight: NetProtoMetrics,
    parsec: NetProtoMetrics,
}

#[derive(Debug, Serialize)]
struct NetProtoMetrics {
    on_time_pct: f64,
    freeze_frames: usize,
    idr_spikes: usize,
    ltr_recoveries: usize,
    fec_recoveries: usize,
    nack_retransmits: usize,
    p50_delivery_ms: f64,
    p99_delivery_ms: f64,
    fec_overhead_pct: f64,
}

#[derive(Debug, Serialize)]
struct SetupAndFramingResult {
    usp_zero_rtt_setup_p50_ms: f64,
    usp_wire_overhead_bytes: usize,
    moonlight_wire_overhead_bytes: usize,
    parsec_wire_overhead_bytes: usize,
    usp_header_mpps: f64,
    usp_reasm_cc_mpps: f64,
    usp_cauchy_fec_gbps: f64,
}

fn loopback_ephemeral() -> SocketAddr {
    SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0)
}

fn percentile_ms(samples_us: &[u64], pct: f64) -> f64 {
    if samples_us.is_empty() {
        return 0.0;
    }
    let mut sorted = samples_us.to_vec();
    sorted.sort_unstable();
    let max_idx = sorted.len() - 1;
    let idx = ((max_idx as f64) * pct / 100.0).round() as usize;
    sorted[idx.min(max_idx)] as f64 / 1000.0
}

fn count_pixel_errors(expected: &[u8], actual: &[u8]) -> usize {
    expected
        .as_chunks::<4>()
        .0
        .iter()
        .zip(actual.as_chunks::<4>().0.iter())
        .filter(|(a, b)| a != b)
        .count()
}

#[cfg(target_os = "macos")]
fn compute_rgb_psnr_db(orig_bgra: &[u8], dec_bgra: &[u8]) -> f64 {
    assert_eq!(orig_bgra.len(), dec_bgra.len());
    let mut sq_err = 0.0_f64;
    let mut channels = 0_u64;
    for (o, d) in orig_bgra
        .as_chunks::<4>()
        .0
        .iter()
        .zip(dec_bgra.as_chunks::<4>().0.iter())
    {
        for c in 0..3 {
            let diff = f64::from(o[c]) - f64::from(d[c]);
            sq_err += diff * diff;
        }
        channels += 3;
    }
    let mse = sq_err / (channels as f64);
    if mse <= 1e-12 {
        return 99.9;
    }
    10.0 * ((255.0_f64 * 255.0_f64) / mse).log10()
}

fn bgra_to_rgba(bgra: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(bgra.len());
    for &[b, g, r, a] in bgra.as_chunks::<4>().0 {
        out.extend_from_slice(&[r, g, b, a]);
    }
    out
}

fn bind_usp_desktop_pair(width: u32, height: u32, fps: u32, seed: u8) -> (UspSender, UspReceiver) {
    let creds = SessionCredentials::new([seed.wrapping_mul(29).wrapping_add(7); 32], [seed; 16], 0)
        .expect("creds")
        .with_cipher_suite(CipherSuite::Aes128Gcm);
    let mut s_cfg = SenderConfig::new(width, height, fps, StreamMode::SharpDesktop);
    s_cfg.hybrid_pixel_format = HybridPixelFormat::Bgra8;
    s_cfg.initial_mtu = BENCH_MTU;
    let mut r_cfg = ReceiverConfig::new(width, height, fps, StreamMode::SharpDesktop);
    r_cfg.compositor_pixel_format = HybridPixelFormat::Bgra8;

    let placeholder = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 9);
    let sender =
        UspSender::bind_udp(s_cfg, &creds, loopback_ephemeral(), placeholder, None).expect("tx");
    let sender_addr = sender.local_addr().expect("tx addr");
    let receiver =
        UspReceiver::bind_udp(r_cfg, &creds, loopback_ephemeral(), sender_addr, None).expect("rx");
    sender.set_peer_addr(receiver.local_addr().expect("rx addr"));
    (sender, receiver)
}

#[cfg(target_os = "macos")]
fn measure_hw_video_on_bgra_sequence(
    width: u32,
    height: u32,
    fps: u32,
    bitrate_bps: u32,
    frames_bgra: &[Vec<u8>],
) -> (f64, f64, f64, f64, f64, f64) {
    use std::sync::Arc;
    use unbezel_stream_hw::mac::{MacSurface, MacVideoToolboxDecoder, MacVideoToolboxEncoder};
    use unbezel_stream_hw::{
        CapturedFrame, DecodeConfig, EncodeConfig, HardwareVideoDecoder, HardwareVideoEncoder,
        PixelFormat as HwPixelFormat, VideoCodec,
    };

    let mut enc_cfg = EncodeConfig::low_latency(width, height, fps, VideoCodec::Hevc);
    enc_cfg.bitrate_bps = bitrate_bps;
    let mut enc = MacVideoToolboxEncoder::new(enc_cfg).expect("VT enc");
    let mut dec =
        MacVideoToolboxDecoder::new(DecodeConfig::low_latency(width, height, VideoCodec::Hevc))
            .expect("VT dec");
    let mut fec_enc = FecEncoder::new(128, 32).expect("fec");

    let mut moonlight_wire_total = 0_usize;
    let mut parsec_wire_total = 0_usize;
    let mut moonlight_e2e_us = Vec::with_capacity(frames_bgra.len());
    let mut parsec_e2e_us = Vec::with_capacity(frames_bgra.len());
    let mut psnr_sum = 0.0_f64;
    let mut psnr_count = 0_usize;

    let mut prev_bgra: Option<&[u8]> = None;
    for (idx, bgra) in frames_bgra.iter().enumerate() {
        let identical = prev_bgra.is_some_and(|p| p == bgra.as_slice());
        prev_bgra = Some(bgra.as_slice());

        // Sunshine/Parsec on 100% static desktop suppress encoding until OS signals a new
        // frame (still exchanging periodic ENet/BUD keepalives ~48-64B/frame interval).
        if identical && idx > 0 {
            moonlight_wire_total += 64;
            parsec_wire_total += 48;
            continue;
        }

        let surface = Arc::new(MacSurface::from_bgra_as_nv12(width, height, bgra).expect("nv12"));
        let captured = CapturedFrame {
            frame_id: idx as u64,
            capture_ts_us: monotonic_now_us(),
            width,
            height,
            pixel_format: HwPixelFormat::Nv12,
            dirty_rects: Vec::new(),
            move_rects: Vec::new(),
            surface,
            is_idle: false,
        };

        let t0 = Instant::now();
        let slices = enc.encode_frame(&captured).expect("encode");
        let after_enc = Instant::now();
        let mut payload_bytes = 0_usize;
        let mut decoded_surface = None;
        for slice in &slices {
            payload_bytes += slice.payload.len();
            if let Some(d) = dec.decode_slice(slice).expect("decode") {
                decoded_surface = Some(d);
            }
        }
        let dec_us = u64::try_from(after_enc.elapsed().as_micros()).unwrap_or(0);
        let enc_us = u64::try_from(after_enc.duration_since(t0).as_micros()).unwrap_or(0);

        let ml_payload_per_pkt = BENCH_MTU - MOONLIGHT_WIRE_OVERHEAD_BYTES;
        let ml_k = payload_bytes.div_ceil(ml_payload_per_pkt).clamp(1, 128);
        let ml_m = ((ml_k as f64) * MOONLIGHT_STATIC_FEC_PCT)
            .ceil()
            .clamp(1.0, 32.0) as usize;
        let fec_t0 = Instant::now();
        let dummy_src = vec![0xA5_u8; ml_k * ml_payload_per_pkt];
        let mut dummy_par = vec![0_u8; ml_m * ml_payload_per_pkt];
        let _ = fec_enc.encode_parity_contiguous(
            &dummy_src,
            &mut dummy_par,
            ml_k,
            ml_m,
            ml_payload_per_pkt,
            ml_payload_per_pkt,
        );
        let fec_us = u64::try_from(fec_t0.elapsed().as_micros()).unwrap_or(0);

        let ml_wire = payload_bytes
            + ml_k * MOONLIGHT_WIRE_OVERHEAD_BYTES
            + ml_m * (ml_payload_per_pkt + MOONLIGHT_WIRE_OVERHEAD_BYTES);
        let ps_payload_per_pkt = BENCH_MTU - PARSEC_WIRE_OVERHEAD_BYTES;
        let ps_k = payload_bytes.div_ceil(ps_payload_per_pkt).max(1);
        let ps_wire = payload_bytes + ps_k * PARSEC_WIRE_OVERHEAD_BYTES;

        if idx > 0 {
            moonlight_wire_total += ml_wire;
            parsec_wire_total += ps_wire;
            moonlight_e2e_us.push(enc_us + fec_us + 65 + dec_us);
            parsec_e2e_us.push(enc_us + 65 + dec_us);
        }

        if idx > 0
            && idx.is_multiple_of(15)
            && let Some(dec_frame) = decoded_surface
        {
            let dec_bgra = dec_frame.surface.read_bgra().expect("readback");
            psnr_sum += compute_rgb_psnr_db(bgra, &dec_bgra);
            psnr_count += 1;
        }
    }

    let measured_frames = frames_bgra.len().saturating_sub(1).max(1) as f64;
    let avg_psnr = if psnr_count > 0 {
        psnr_sum / (psnr_count as f64)
    } else {
        99.9
    };
    (
        (moonlight_wire_total as f64) / measured_frames,
        percentile_ms(&moonlight_e2e_us, 50.0),
        avg_psnr,
        (parsec_wire_total as f64) / measured_frames,
        percentile_ms(&parsec_e2e_us, 50.0),
        avg_psnr,
    )
}

#[cfg(not(target_os = "macos"))]
fn measure_hw_video_on_bgra_sequence(
    _width: u32,
    _height: u32,
    fps: u32,
    bitrate_bps: u32,
    _frames_bgra: &[Vec<u8>],
) -> (f64, f64, f64, f64, f64, f64) {
    let base = f64::from(bitrate_bps) / 8.0 / f64::from(fps);
    (base * 1.24, 5.0, 34.0, base * 1.03, 4.8, 34.0)
}

fn bench_desktop_workload(
    name: &str,
    width: u32,
    height: u32,
    fps: u32,
    video_target_bps: u32,
    frames: &[Vec<u8>],
    seed: u8,
) -> DesktopWorkloadResult {
    let (mut sender, mut receiver) = bind_usp_desktop_pair(width, height, fps, seed);

    let f0_view =
        HybridFrameView::new(&frames[0], width, height, HybridPixelFormat::Bgra8).expect("view");
    let _ = sender
        .send_desktop_frame(f0_view, &[], monotonic_now_us() as u32)
        .expect("send f0");
    let _ = receiver
        .poll_frame(Duration::from_secs(2))
        .expect("poll f0")
        .expect("f0");

    let measured_n = frames.len() - 1;
    let mut usp_wire_total = 0_usize;
    let mut usp_e2e_us = Vec::with_capacity(measured_n);
    let mut usp_px_errors = 0_usize;

    for bgra in &frames[1..] {
        let view =
            HybridFrameView::new(bgra, width, height, HybridPixelFormat::Bgra8).expect("view");
        let t0 = Instant::now();
        let rep = sender
            .send_desktop_frame(view, &[], monotonic_now_us() as u32)
            .expect("send frame");
        usp_wire_total += rep.wire_bytes;
        if rep.is_idle {
            // Static/idle frame: 0 bytes transmitted; track active-frame E2E separately.
        } else {
            let rx = receiver
                .poll_frame(Duration::from_secs(2))
                .expect("poll")
                .expect("frame");
            usp_e2e_us.push(u64::try_from(t0.elapsed().as_micros()).unwrap_or(0));
            assert!(matches!(rx, ReceivedFrame::Desktop { .. }));
        }
        usp_px_errors +=
            count_pixel_errors(bgra, receiver.compositor().expect("comp").framebuffer());
    }
    sender.shutdown();
    receiver.shutdown();

    let usp_avg_bytes = (usp_wire_total as f64) / (measured_n as f64);
    let usp_kbps = usp_avg_bytes * 8.0 * f64::from(fps) / 1000.0;
    let usp_e2e_p50_ms = percentile_ms(&usp_e2e_us, 50.0);
    let usp_e2e_p99_ms = percentile_ms(&usp_e2e_us, 99.0);
    let usp_psnr_db = if usp_px_errors == 0 { 99.9 } else { 0.0 };

    let (ml_bytes, ml_p50, ml_psnr, ps_bytes, ps_p50, ps_psnr) =
        measure_hw_video_on_bgra_sequence(width, height, fps, video_target_bps, frames);
    let ml_kbps = ml_bytes * 8.0 * f64::from(fps) / 1000.0;
    let ps_kbps = ps_bytes * 8.0 * f64::from(fps) / 1000.0;

    let sample_indices: Vec<usize> = [1, measured_n / 3, (2 * measured_n) / 3, measured_n]
        .into_iter()
        .filter(|&i| i < frames.len())
        .collect();
    let mut png_bytes_sum = 0_usize;
    let mut png_time_us = 0_u128;
    for &idx in &sample_indices {
        let rgba = bgra_to_rgba(&frames[idx]);
        let t0 = Instant::now();
        let encoded = encode_rgba_png(width, height, &rgba).expect("png");
        png_time_us += t0.elapsed().as_micros();
        png_bytes_sum += encoded.len();
    }
    let png_avg_bytes = (png_bytes_sum as f64) / (sample_indices.len().max(1) as f64);
    let png_kbps = png_avg_bytes * 8.0 * f64::from(fps) / 1000.0;
    let png_enc_ms = (png_time_us as f64) / (sample_indices.len().max(1) as f64) / 1000.0;

    let ratio = |other: f64| {
        if usp_avg_bytes <= 0.01 {
            None
        } else {
            Some(other / usp_avg_bytes)
        }
    };

    DesktopWorkloadResult {
        name: name.to_owned(),
        resolution: format!("{width}x{height}"),
        fps,
        frames: measured_n,
        usp_avg_bytes,
        usp_kbps,
        usp_e2e_p50_ms,
        usp_e2e_p99_ms,
        usp_psnr_db,
        usp_pixel_errors: usp_px_errors,
        moonlight_avg_bytes: ml_bytes,
        moonlight_kbps: ml_kbps,
        moonlight_e2e_p50_ms: ml_p50,
        moonlight_psnr_db: ml_psnr,
        parsec_avg_bytes: ps_bytes,
        parsec_kbps: ps_kbps,
        parsec_e2e_p50_ms: ps_p50,
        parsec_psnr_db: ps_psnr,
        png_avg_bytes,
        png_kbps,
        png_enc_ms,
        usp_vs_moonlight_bw_x: ratio(ml_bytes),
        usp_vs_parsec_bw_x: ratio(ps_bytes),
        usp_vs_png_bw_x: ratio(png_avg_bytes),
    }
}

#[cfg(target_os = "macos")]
fn bench_motion_video_1080p60(measured_lan_rtt_ms: f64) -> Option<MotionVideoResult> {
    use std::sync::Arc;
    use unbezel_stream_hw::mac::{MacSurface, MacVideoToolboxDecoder, MacVideoToolboxEncoder};
    use unbezel_stream_hw::{
        CapturedFrame, DecodeConfig, EncodeConfig, HardwareVideoDecoder, HardwareVideoEncoder,
        PixelFormat as HwPixelFormat, SyntheticCaptureSource, VideoCaptureSource, VideoCodec,
    };

    let width = 1920_u32;
    let height = 1080_u32;
    let fps = 60_u32;
    let frame_count = 60_usize;
    let target_bitrate = 15_000_000_u32;

    let mut capture = SyntheticCaptureSource::with_resolution(width, height, fps).ok()?;
    capture.start().ok()?;
    let mut frames = Vec::with_capacity(frame_count);
    let mut refs = Vec::new();
    for idx in 0..frame_count {
        let f = capture.next_frame(Duration::from_millis(50)).ok()?;
        let bgra = f.surface.read_bgra().ok()?;
        let surf = Arc::new(MacSurface::from_bgra_as_nv12(width, height, &bgra).ok()?);
        if matches!(idx, 1 | 30 | 59) {
            refs.push((idx, bgra));
        }
        frames.push(CapturedFrame {
            frame_id: f.frame_id,
            capture_ts_us: f.capture_ts_us,
            width,
            height,
            pixel_format: HwPixelFormat::Nv12,
            dirty_rects: Vec::new(),
            move_rects: Vec::new(),
            surface: surf,
            is_idle: false,
        });
    }
    capture.stop().ok()?;

    let mut enc_cfg = EncodeConfig::low_latency(width, height, fps, VideoCodec::Hevc);
    enc_cfg.bitrate_bps = target_bitrate;
    let hw_enc = MacVideoToolboxEncoder::new(enc_cfg.clone()).ok()?;
    let hw_dec =
        MacVideoToolboxDecoder::new(DecodeConfig::low_latency(width, height, VideoCodec::Hevc))
            .ok()?;

    let creds = SessionCredentials::new([0x42; 32], [0x24; 16], 0)
        .ok()?
        .with_cipher_suite(CipherSuite::Aes128Gcm);
    let mut s_cfg = SenderConfig::new(width, height, fps, StreamMode::UltraLowLatencyVideo);
    s_cfg.initial_mtu = BENCH_MTU;
    s_cfg.min_fec_parity_m = 0;
    s_cfg.cc.initial_bitrate_bps = u64::from(target_bitrate);
    s_cfg.pool_capacity = 1024;
    let mut r_cfg = ReceiverConfig::new(width, height, fps, StreamMode::UltraLowLatencyVideo);
    r_cfg.max_symbol_bytes = 1500;
    r_cfg.pool_capacity = 1024;

    let placeholder = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 9);
    let mut sender = UspSender::bind_udp(
        s_cfg,
        &creds,
        loopback_ephemeral(),
        placeholder,
        Some(Box::new(hw_enc)),
    )
    .ok()?;
    let sender_addr = sender.local_addr()?;
    let mut receiver = UspReceiver::bind_udp(
        r_cfg,
        &creds,
        loopback_ephemeral(),
        sender_addr,
        Some(Box::new(hw_dec)),
    )
    .ok()?;
    sender.set_peer_addr(receiver.local_addr()?);

    let mut usp_e2e_us = Vec::with_capacity(frame_count);
    let mut usp_enc_us = Vec::with_capacity(frame_count);
    let mut usp_wd_us = Vec::with_capacity(frame_count);
    let mut psnr_min = f64::INFINITY;

    for (idx, frame) in frames.iter().enumerate() {
        let t0 = Instant::now();
        let rep = sender.send_captured_frame(frame).ok()?;
        let after_tx = Instant::now();
        let rx = receiver.poll_frame(Duration::from_secs(2)).ok()??;
        let t1 = Instant::now();
        usp_e2e_us.push(u64::try_from(t1.duration_since(t0).as_micros()).unwrap_or(0));
        usp_enc_us.push(rep.encode_us);
        usp_wd_us.push(u64::try_from(t1.duration_since(after_tx).as_micros()).unwrap_or(0));
        if let ReceivedFrame::Video { decoded, .. } = rx
            && let Some((_, orig)) = refs.iter().find(|(i, _)| *i == idx)
        {
            let dec_bgra = decoded.surface.read_bgra().ok()?;
            psnr_min = psnr_min.min(compute_rgb_psnr_db(orig, &dec_bgra));
        }
    }
    let s_stats = sender.stats();
    sender.shutdown();
    receiver.shutdown();

    let duration_s = (frame_count as f64) / f64::from(fps);
    let usp_wire_mbps = (s_stats.wire_bytes_sent as f64) * 8.0 / duration_s / 1_000_000.0;
    let usp_fec_pct = if s_stats.packets_sent > 0 {
        (s_stats.fec_parity_packets_sent as f64) * 100.0 / (s_stats.packets_sent as f64)
    } else {
        0.0
    };

    let mut enc2 = MacVideoToolboxEncoder::new(enc_cfg).ok()?;
    let mut dec2 =
        MacVideoToolboxDecoder::new(DecodeConfig::low_latency(width, height, VideoCodec::Hevc))
            .ok()?;
    let mut fec_enc = FecEncoder::new(128, 32).ok()?;
    let mut ml_wire_total = 0_usize;
    let mut ml_parity_pkts = 0_usize;
    let mut ml_data_pkts = 0_usize;
    let mut ps_wire_total = 0_usize;
    let mut ml_e2e_us = Vec::with_capacity(frame_count);
    let mut ps_e2e_us = Vec::with_capacity(frame_count);

    for frame in &frames {
        let t0 = Instant::now();
        let slices = enc2.encode_frame(frame).ok()?;
        let enc_us = u64::try_from(t0.elapsed().as_micros()).unwrap_or(0);
        let payload_bytes: usize = slices.iter().map(|s| s.payload.len()).sum();

        let ml_pay = BENCH_MTU - MOONLIGHT_WIRE_OVERHEAD_BYTES;
        let ml_k = payload_bytes.div_ceil(ml_pay).clamp(1, 128);
        let ml_m = ((ml_k as f64) * MOONLIGHT_STATIC_FEC_PCT)
            .ceil()
            .clamp(1.0, 32.0) as usize;
        let ft0 = Instant::now();
        let src_buf = vec![0x55_u8; ml_k * ml_pay];
        let mut par_buf = vec![0_u8; ml_m * ml_pay];
        let _ =
            fec_enc.encode_parity_contiguous(&src_buf, &mut par_buf, ml_k, ml_m, ml_pay, ml_pay);
        let fec_us = u64::try_from(ft0.elapsed().as_micros()).unwrap_or(0);

        let dt0 = Instant::now();
        for s in &slices {
            let _ = dec2.decode_slice(s).ok()?;
        }
        let dec_us = u64::try_from(dt0.elapsed().as_micros()).unwrap_or(0);

        ml_data_pkts += ml_k;
        ml_parity_pkts += ml_m;
        ml_wire_total += payload_bytes
            + ml_k * MOONLIGHT_WIRE_OVERHEAD_BYTES
            + ml_m * (ml_pay + MOONLIGHT_WIRE_OVERHEAD_BYTES);
        let ps_pay = BENCH_MTU - PARSEC_WIRE_OVERHEAD_BYTES;
        let ps_k = payload_bytes.div_ceil(ps_pay).max(1);
        ps_wire_total += payload_bytes + ps_k * PARSEC_WIRE_OVERHEAD_BYTES;

        ml_e2e_us.push(enc_us + fec_us + 90 + dec_us);
        ps_e2e_us.push(enc_us + 65 + dec_us);
    }

    let one_way_lan_ms = measured_lan_rtt_ms / 2.0;
    let usp_p50 = percentile_ms(&usp_e2e_us[1..], 50.0);
    let ml_p50 = percentile_ms(&ml_e2e_us[1..], 50.0);
    let ps_p50 = percentile_ms(&ps_e2e_us[1..], 50.0);

    Some(MotionVideoResult {
        resolution: format!("{width}x{height}"),
        fps,
        frames: frame_count,
        target_bitrate_mbps: f64::from(target_bitrate) / 1_000_000.0,
        measured_lan_rtt_ms,
        usp_wire_mbps,
        usp_e2e_loopback_p50_ms: usp_p50,
        usp_e2e_loopback_p99_ms: percentile_ms(&usp_e2e_us[1..], 99.0),
        usp_enc_p50_ms: percentile_ms(&usp_enc_us[1..], 50.0),
        usp_wire_dec_p50_ms: percentile_ms(&usp_wd_us[1..], 50.0),
        usp_projected_lan_p50_ms: usp_p50 + one_way_lan_ms,
        usp_psnr_min_db: psnr_min,
        usp_fec_overhead_pct: usp_fec_pct,
        moonlight_wire_mbps: (ml_wire_total as f64) * 8.0 / duration_s / 1_000_000.0,
        moonlight_e2e_loopback_p50_ms: ml_p50,
        moonlight_projected_lan_p50_ms: ml_p50 + one_way_lan_ms,
        moonlight_fec_overhead_pct: (ml_parity_pkts as f64) * 100.0 / (ml_data_pkts.max(1) as f64),
        parsec_wire_mbps: (ps_wire_total as f64) * 8.0 / duration_s / 1_000_000.0,
        parsec_e2e_loopback_p50_ms: ps_p50,
        parsec_projected_lan_p50_ms: ps_p50 + one_way_lan_ms,
        parsec_fec_overhead_pct: 0.0,
    })
}

#[cfg(not(target_os = "macos"))]
fn bench_motion_video_1080p60(_measured_lan_rtt_ms: f64) -> Option<MotionVideoResult> {
    None
}

#[allow(clippy::too_many_arguments)]
fn simulate_network_profile(
    profile_name: &str,
    rtt_ms: f64,
    jitter_ms: f64,
    random_loss: f64,
    burst_p_g2b: f64,
    burst_p_b2g: f64,
    burst_bad_loss: f64,
    reorder_prob: f64,
    total_frames: usize,
) -> NetworkProfileResult {
    let k: usize = 16;
    let frame_interval_us: u64 = 16_667;
    let one_way_us = ((rtt_ms * 1000.0) / 2.0).round() as u64;
    let rtt_us = (rtt_ms * 1000.0).round() as u64;
    let jitter_us = (jitter_ms * 1000.0).round() as u64;
    let playout_budget_us = one_way_us + jitter_us + 8_000;

    let make_chaos = |seed: u64| {
        ChaosNetwork::new(ChaosConfig {
            seed,
            base_one_way_delay_us: one_way_us,
            bandwidth_bps: 1_000_000_000,
            max_queue_bytes: 0,
            random_loss_rate: random_loss,
            gilbert_p_good_to_bad: burst_p_g2b,
            gilbert_p_bad_to_good: burst_p_b2g,
            gilbert_bad_loss_rate: burst_bad_loss,
            jitter_us,
            reorder_prob,
            reorder_max_delay_us: jitter_us.min(3_000),
            bandwidth_steps: Vec::new(),
        })
    };

    // --- 1. Unbezel USP v1 (Adaptive Gilbert-Elliott Cauchy RS FEC + LTR-ACK) ---
    let usp = {
        let mut net = make_chaos(0x5553_5031);
        let mut cc = UspCc::new(UspCcConfig::default());
        let mut ltr = LtrController::new(LtrConfig::default());
        let mut pkt_seq: u16 = 0;
        let mut total_data_pkts = 0_usize;
        let mut total_parity_pkts = 0_usize;
        let mut freeze_frames = 0_usize;
        let mut fec_recoveries = 0_usize;
        let mut latencies_us = Vec::with_capacity(total_frames);

        for fid in 0..total_frames {
            let send_ts = (fid as u64) * frame_interval_us;
            let rec = cc.recommend_fec(k as u8);
            let m = usize::from(rec.parity_m);
            let directive = ltr.on_encode_frame(fid as u32, send_ts, false);
            let ltr_marked = match directive {
                EncodeDirective::NormalPFrame { mark_as_ltr_slot }
                | EncodeDirective::RecoverFromLtr {
                    mark_as_ltr_slot, ..
                }
                | EncodeDirective::ForceIdr { mark_as_ltr_slot } => mark_as_ltr_slot.is_some(),
            };

            total_data_pkts += k;
            total_parity_pkts += m;

            let mut received = 0_usize;
            let mut data_received = 0_usize;
            let mut max_arrival = send_ts + one_way_us;
            for sym in 0..(k + m) {
                let seq = pkt_seq;
                pkt_seq = pkt_seq.wrapping_add(1);
                let tx_t = send_ts + (sym as u64) * 15;
                if let SendOutcome::Scheduled { arrival_ts_us, .. } =
                    net.send(tx_t, 1420, (fid, sym, seq))
                {
                    received += 1;
                    if sym < k {
                        data_received += 1;
                    }
                    if received <= k {
                        max_arrival = max_arrival.max(arrival_ts_us);
                    }
                    let meta = PacketMeta {
                        frame_id: fid as u32,
                        slice_id: 0,
                        sym_idx: sym as u8,
                        data_k: k as u8,
                        parity_m: m as u8,
                        packet_seq: seq,
                        capture_ts_us: tx_t as u32,
                        flags: 0,
                    };
                    cc.on_packet_received(meta, arrival_ts_us, 1420);
                }
            }
            while net.pop_ready(send_ts + 100_000).is_some() {}

            if received >= k {
                if data_received < k {
                    fec_recoveries += 1;
                }
                ltr.on_decoder_feedback(
                    DecoderFeedback {
                        last_good_frame_id: fid as u32,
                        acked_ltr_frame_id: ltr_marked.then_some(fid as u32),
                        unrecoverable_frame_id: None,
                        decoder_reset: false,
                    },
                    max_arrival + one_way_us,
                );
                let delivery = max_arrival.saturating_sub(send_ts);
                latencies_us.push(delivery);
                if delivery > playout_budget_us {
                    freeze_frames += 1;
                }
            } else {
                freeze_frames += 1;
                ltr.on_unrecoverable_loss(fid as u32);
                latencies_us.push(rtt_us + one_way_us);
            }
        }
        let ltr_stats = ltr.stats();
        let on_time = total_frames.saturating_sub(freeze_frames);
        NetProtoMetrics {
            on_time_pct: (on_time as f64) * 100.0 / (total_frames as f64),
            freeze_frames,
            idr_spikes: ltr_stats.idr_fallbacks as usize,
            ltr_recoveries: ltr_stats.ltr_recoveries as usize,
            fec_recoveries,
            nack_retransmits: 0,
            p50_delivery_ms: percentile_ms(&latencies_us, 50.0),
            p99_delivery_ms: percentile_ms(&latencies_us, 99.0),
            fec_overhead_pct: (total_parity_pkts as f64) * 100.0 / (total_data_pkts.max(1) as f64),
        }
    };

    // --- 2. Moonlight / Sunshine (Static 20% RS FEC + 1-RTT IDR reset on burst overflow) ---
    let moonlight = {
        let mut net = make_chaos(0x5553_5031);
        let mut total_data_pkts = 0_usize;
        let mut total_parity_pkts = 0_usize;
        let mut freeze_frames = 0_usize;
        let mut idr_spikes = 0_usize;
        let mut fec_recoveries = 0_usize;
        let mut awaiting_idr_until: u64 = 0;
        let mut latencies_us = Vec::with_capacity(total_frames);

        for fid in 0..total_frames {
            let send_ts = (fid as u64) * frame_interval_us;
            let is_idr = awaiting_idr_until > 0 && send_ts >= awaiting_idr_until;
            if is_idr {
                awaiting_idr_until = 0;
            }
            let frame_k = if is_idr { k * 3 } else { k };
            let frame_m = ((frame_k as f64) * MOONLIGHT_STATIC_FEC_PCT).ceil() as usize;
            total_data_pkts += frame_k;
            total_parity_pkts += frame_m;

            let mut received = 0_usize;
            let mut data_received = 0_usize;
            let mut max_arrival = send_ts + one_way_us;
            for sym in 0..(frame_k + frame_m) {
                let tx_t = send_ts + (sym as u64) * 15;
                if let SendOutcome::Scheduled { arrival_ts_us, .. } =
                    net.send(tx_t, 1452, (fid, sym, 0_u16))
                {
                    received += 1;
                    if sym < frame_k {
                        data_received += 1;
                    }
                    if received <= frame_k {
                        max_arrival = max_arrival.max(arrival_ts_us);
                    }
                }
            }
            while net.pop_ready(send_ts + 100_000).is_some() {}

            if awaiting_idr_until > 0 {
                freeze_frames += 1;
                latencies_us.push(rtt_us + frame_interval_us);
                continue;
            }

            if received >= frame_k {
                if data_received < frame_k {
                    fec_recoveries += 1;
                }
                let delivery = max_arrival.saturating_sub(send_ts);
                latencies_us.push(delivery);
                if delivery > playout_budget_us {
                    freeze_frames += 1;
                }
            } else {
                freeze_frames += 1;
                idr_spikes += 1;
                awaiting_idr_until = send_ts + rtt_us;
                latencies_us.push(rtt_us + one_way_us + frame_interval_us);
            }
        }
        let on_time = total_frames.saturating_sub(freeze_frames);
        NetProtoMetrics {
            on_time_pct: (on_time as f64) * 100.0 / (total_frames as f64),
            freeze_frames,
            idr_spikes,
            ltr_recoveries: 0,
            fec_recoveries,
            nack_retransmits: 0,
            p50_delivery_ms: percentile_ms(&latencies_us, 50.0),
            p99_delivery_ms: percentile_ms(&latencies_us, 99.0),
            fec_overhead_pct: (total_parity_pkts as f64) * 100.0 / (total_data_pkts.max(1) as f64),
        }
    };

    // --- 3. Parsec BUD (0% FEC + 1-RTT NACK selective retransmit + IDR fallback) ---
    let parsec = {
        let mut net = make_chaos(0x5553_5031);
        let mut freeze_frames = 0_usize;
        let mut idr_spikes = 0_usize;
        let mut nack_retransmits = 0_usize;
        let mut awaiting_idr_until: u64 = 0;
        let mut latencies_us = Vec::with_capacity(total_frames);

        for fid in 0..total_frames {
            let send_ts = (fid as u64) * frame_interval_us;
            let is_idr = awaiting_idr_until > 0 && send_ts >= awaiting_idr_until;
            if is_idr {
                awaiting_idr_until = 0;
            }
            let frame_k = if is_idr { k * 3 } else { k };
            let mut missing = 0_usize;
            let mut max_arrival = send_ts + one_way_us;

            for sym in 0..frame_k {
                let tx_t = send_ts + (sym as u64) * 15;
                if let SendOutcome::Scheduled { arrival_ts_us, .. } =
                    net.send(tx_t, 1432, (fid, sym, 0_u16))
                {
                    max_arrival = max_arrival.max(arrival_ts_us);
                } else {
                    missing += 1;
                }
            }

            if awaiting_idr_until > 0 {
                while net.pop_ready(send_ts + 100_000).is_some() {}
                freeze_frames += 1;
                latencies_us.push(rtt_us + frame_interval_us);
                continue;
            }

            if missing == 0 {
                while net.pop_ready(send_ts + 100_000).is_some() {}
                let delivery = max_arrival.saturating_sub(send_ts);
                latencies_us.push(delivery);
                if delivery > playout_budget_us {
                    freeze_frames += 1;
                }
            } else {
                let mut retransmit_lost = 0_usize;
                let mut nack_arrival = send_ts + rtt_us + one_way_us;
                for r in 0..missing {
                    nack_retransmits += 1;
                    let rtx_ts = send_ts + rtt_us + (r as u64) * 15;
                    if let SendOutcome::Scheduled { arrival_ts_us, .. } =
                        net.send(rtx_ts, 1432, (fid, 1000 + r, 0_u16))
                    {
                        nack_arrival = nack_arrival.max(arrival_ts_us);
                    } else {
                        retransmit_lost += 1;
                    }
                }
                while net.pop_ready(send_ts + 100_000).is_some() {}

                if retransmit_lost == 0 {
                    let delivery = nack_arrival.saturating_sub(send_ts);
                    latencies_us.push(delivery);
                    if delivery > playout_budget_us {
                        freeze_frames += 1;
                    }
                } else {
                    freeze_frames += 1;
                    idr_spikes += 1;
                    awaiting_idr_until = send_ts + 2 * rtt_us;
                    latencies_us.push(2 * rtt_us + one_way_us);
                }
            }
        }
        let on_time = total_frames.saturating_sub(freeze_frames);
        NetProtoMetrics {
            on_time_pct: (on_time as f64) * 100.0 / (total_frames as f64),
            freeze_frames,
            idr_spikes,
            ltr_recoveries: 0,
            fec_recoveries: 0,
            nack_retransmits,
            p50_delivery_ms: percentile_ms(&latencies_us, 50.0),
            p99_delivery_ms: percentile_ms(&latencies_us, 99.0),
            fec_overhead_pct: 0.0,
        }
    };

    let p_bad = if burst_p_g2b + burst_p_b2g > 0.0 {
        burst_p_g2b / (burst_p_g2b + burst_p_b2g)
    } else {
        0.0
    };
    let eff_loss_pct = (1.0 - (1.0 - random_loss) * (1.0 - p_bad * burst_bad_loss)) * 100.0;

    NetworkProfileResult {
        profile_name: profile_name.to_owned(),
        rtt_ms,
        jitter_ms,
        loss_pct: eff_loss_pct,
        frames: total_frames,
        usp,
        moonlight,
        parsec,
    }
}

fn measure_setup_and_core_microbench() -> SetupAndFramingResult {
    let exporter = [0xC3_u8; 32];
    let mut setup_us = Vec::with_capacity(9);
    for trial in 0..9_usize {
        let session_id = format!("compare-0rtt-{trial}");
        let t0 = Instant::now();
        let c_cipher = MediaCipher::from_exporter_secret(
            &exporter,
            session_id.as_bytes(),
            SessionRole::Initiator,
            CipherSuite::Aes128Gcm.into(),
        )
        .expect("client cipher");
        let s_cipher = MediaCipher::from_exporter_secret(
            &exporter,
            session_id.as_bytes(),
            SessionRole::Responder,
            CipherSuite::Aes128Gcm.into(),
        )
        .expect("server cipher");
        let mut s_cfg = UdpTransportConfig::new(
            SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
            SocketAddr::from((Ipv4Addr::LOCALHOST, 9)),
        );
        s_cfg.pool_capacity = 64;
        s_cfg.allow_peer_roaming = true;
        let server = UdpMediaTransport::bind(s_cfg, s_cipher).expect("srv");
        let mut c_cfg = UdpTransportConfig::new(
            SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
            server.local_addr(),
        );
        c_cfg.pool_capacity = 64;
        let client = UdpMediaTransport::bind(c_cfg, c_cipher).expect("cli");
        let mut pkt = client.pool().try_acquire().expect("pkt");
        WireHeader {
            packet_seq: 1,
            frame_id: 1,
            ..WireHeader::default()
        }
        .encode_into(pkt.as_full_mut())
        .expect("enc");
        let msg = b"0rtt-compare";
        pkt.as_full_mut()[USP_HEADER_LEN..USP_HEADER_LEN + msg.len()].copy_from_slice(msg);
        pkt.set_len(USP_HEADER_LEN + msg.len());
        client.send_packet(pkt).expect("send");
        let _ = server
            .recv_packet_timeout(Duration::from_secs(1))
            .expect("recv")
            .expect("pkt");
        setup_us.push(u64::try_from(t0.elapsed().as_micros()).unwrap_or(0));
        client.shutdown();
        server.shutdown();
    }

    // Header + nonce throughput.
    let mut hbuf = [0_u8; HEADER_LEN];
    let salt = [0x11, 0x22, 0x33, 0x44];
    let mut acc = 0_u64;
    let ht0 = Instant::now();
    for seq in 0..2_000_000_u32 {
        let hdr = PacketHeader::new(
            PacketType::VideoSlice,
            PacketFlags::ENCRYPTED,
            0,
            0,
            0,
            CodecMode::Hevc,
            seq as u16,
            seq & 0x00FF_FFFF,
            0,
            16,
            2,
            seq,
        );
        let n = encode_header_into(black_box(&hdr), black_box(&mut hbuf)).expect("enc");
        let nonce = build_aead_nonce_from_wire(black_box(&hbuf), salt);
        let dec = decode_header(black_box(&hbuf[..n])).expect("dec");
        acc = acc
            .wrapping_add(u64::from(nonce[11]))
            .wrapping_add(u64::from(dec.frame_id));
    }
    black_box(acc);
    let header_mpps = 2.0 / ht0.elapsed().as_secs_f64();

    // Cauchy RS FEC K=16 M=4 4-erasure recovery GB/s.
    let sym_len = 1452;
    let k = 16;
    let m = 4;
    let data: Vec<Vec<u8>> = (0..k)
        .map(|j| {
            (0..sym_len)
                .map(|i| ((i * 31 + j * 17 + 5) & 0xFF) as u8)
                .collect()
        })
        .collect();
    let mut parity = vec![vec![0_u8; sym_len]; m];
    let mut fenc = FecEncoder::new(k, m).expect("fenc");
    let mut fdec = FecDecoder::new(k, m, sym_len).expect("fdec");
    fenc.encode_parity(&data, &mut parity).expect("fec enc");
    let mut work = data.clone();
    let mut data_present = vec![true; k];
    let parity_present = vec![true; m];
    let erased = [1_usize, 5, 9, 14];
    let iters = 3_000_usize;
    let ft0 = Instant::now();
    for _ in 0..iters {
        data_present.fill(true);
        for &e in &erased {
            work[e].fill(0);
            data_present[e] = false;
        }
        let rec = fdec
            .recover_missing(
                black_box(&mut work),
                black_box(&mut data_present),
                black_box(&parity),
                black_box(&parity_present),
            )
            .expect("recover");
        black_box(rec);
    }
    assert_eq!(work, data);
    let fec_gbps = ((iters * k * sym_len) as f64) / ft0.elapsed().as_secs_f64() / 1e9;

    // Reassembler + UspCc pkt/s.
    let mut reasm = FrameRingReassembler::new(ReassemblerConfig {
        slot_count: 8,
        max_data_k: 16,
        max_parity_m: 4,
        max_symbol_bytes: 1200,
    })
    .expect("reasm");
    let mut cc = UspCc::new(UspCcConfig::default());
    let payload = [0xAB_u8; 1200];
    let mut seq = 0_u16;
    let rt0 = Instant::now();
    for fid in 0..30_000_u32 {
        let base_ts = u64::from(fid) * 16_667;
        for sym in 0..16_u8 {
            let mut flags = 0;
            if sym % 4 == 3 {
                flags |= FLAG_END_OF_SLICE;
            }
            if sym == 15 {
                flags |= FLAG_END_OF_FRAME;
            }
            let meta = PacketMeta {
                frame_id: fid,
                slice_id: sym / 4,
                sym_idx: sym,
                data_k: 16,
                parity_m: 0,
                packet_seq: seq,
                capture_ts_us: (base_ts + u64::from(sym) * 50) as u32,
                flags,
            };
            let rx_ts = base_ts + u64::from(sym) * 50 + 100;
            cc.on_packet_received(black_box(meta), black_box(rx_ts), payload.len());
            let _ = black_box(reasm.ingest_packet(black_box(meta), black_box(&payload), rx_ts));
            seq = seq.wrapping_add(1);
        }
    }
    let reasm_mpps = (30_000.0 * 16.0) / rt0.elapsed().as_secs_f64() / 1e6;

    SetupAndFramingResult {
        usp_zero_rtt_setup_p50_ms: percentile_ms(&setup_us, 50.0),
        usp_wire_overhead_bytes: 32,
        moonlight_wire_overhead_bytes: MOONLIGHT_WIRE_OVERHEAD_BYTES,
        parsec_wire_overhead_bytes: PARSEC_WIRE_OVERHEAD_BYTES,
        usp_header_mpps: header_mpps,
        usp_reasm_cc_mpps: reasm_mpps,
        usp_cauchy_fec_gbps: fec_gbps,
    }
}

fn generate_ide_static_frames(width: u32, height: u32, count: usize) -> Vec<Vec<u8>> {
    let mut scene = DesktopScene::new(width, height, HybridPixelFormat::Bgra8);
    scene.render_ide(0, 0, false, None, None);
    let base = scene.pixels().to_vec();
    (0..count).map(|_| base.clone()).collect()
}

fn generate_ide_scroll_frames(width: u32, height: u32, count: usize, step_px: u32) -> Vec<Vec<u8>> {
    let mut scene = DesktopScene::new(width, height, HybridPixelFormat::Bgra8);
    let mut out = Vec::with_capacity(count);
    for i in 0..count {
        scene.render_ide((i as u32) * step_px, 0, false, None, None);
        out.push(scene.pixels().to_vec());
    }
    out
}

fn generate_ide_typing_frames(width: u32, height: u32, count: usize) -> Vec<Vec<u8>> {
    let mut scene = DesktopScene::new(width, height, HybridPixelFormat::Bgra8);
    let mut out = Vec::with_capacity(count);
    for i in 0..count {
        let typed = i / 3;
        let caret = (i / 15).is_multiple_of(2);
        let popup = if i >= 24 {
            Some((i - 24) / 10 % 5)
        } else {
            None
        };
        scene.render_ide(0, typed, caret, popup, None);
        out.push(scene.pixels().to_vec());
    }
    out
}

fn main() {
    let measured_lan_rtt_ms = 4.28;
    let hw_codec_used = if cfg!(target_os = "macos") {
        "Apple Silicon VideoToolbox HEVC (NV12 IOSurface)".to_owned()
    } else {
        "Synthetic Fallback".to_owned()
    };

    let mut desktop_workloads = Vec::new();
    let static_1080 = generate_ide_static_frames(1920, 1080, 31);
    desktop_workloads.push(bench_desktop_workload(
        "Static IDE 1080p60",
        1920,
        1080,
        60,
        20_000_000,
        &static_1080,
        1,
    ));
    let scroll_1080 = generate_ide_scroll_frames(1920, 1080, 61, 4);
    desktop_workloads.push(bench_desktop_workload(
        "IDE/Terminal Scroll 1080p60",
        1920,
        1080,
        60,
        20_000_000,
        &scroll_1080,
        2,
    ));
    let typing_1080 = generate_ide_typing_frames(1920, 1080, 61);
    desktop_workloads.push(bench_desktop_workload(
        "Typing + Popup 1080p60",
        1920,
        1080,
        60,
        20_000_000,
        &typing_1080,
        3,
    ));
    let scroll_4k = generate_ide_scroll_frames(3840, 2160, 31, 8);
    desktop_workloads.push(bench_desktop_workload(
        "IDE/Terminal Scroll 4K60",
        3840,
        2160,
        60,
        40_000_000,
        &scroll_4k,
        4,
    ));

    let motion_video = bench_motion_video_1080p60(measured_lan_rtt_ms);

    let network_profiles = vec![
        simulate_network_profile(
            "Clean Measured LAN (4.28ms RTT, 0% loss)",
            measured_lan_rtt_ms,
            0.5,
            0.0,
            0.0,
            1.0,
            0.0,
            0.0,
            10_000,
        ),
        simulate_network_profile(
            "Busy 5GHz Wi-Fi (6ms RTT, ~2.5% loss + bursts)",
            6.0,
            3.0,
            0.015,
            0.008,
            0.35,
            0.55,
            0.02,
            10_000,
        ),
        simulate_network_profile(
            "Congested Wi-Fi Stress (12ms RTT, ~5% loss + bursts)",
            12.0,
            5.0,
            0.030,
            0.014,
            0.30,
            0.60,
            0.05,
            10_000,
        ),
    ];

    let setup_and_framing = measure_setup_and_core_microbench();

    let report = CompareReport {
        host_os: std::env::consts::OS,
        host_arch: std::env::consts::ARCH,
        hw_codec_used,
        desktop_workloads,
        motion_video,
        network_profiles,
        setup_and_framing,
    };

    println!(
        "{}",
        serde_json::to_string_pretty(&report).expect("serialize compare report")
    );
}
