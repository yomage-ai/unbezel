//! Cross-machine real LAN benchmark for Unbezel USP v2 (`Superbia` Windows RTX 4070 SUPER
//! <-> `Mac` Apple M4 Pro).
//!
//! Modes:
//! - `rtt`: Real cross-machine 0-RTT HKDF + AES-128-GCM encrypted UDP ping-pong RTT (300 pkts)
//!   + sustained encrypted LAN throughput burst (3,000 x MTU pkts).
//! - `desktop-hybrid`: Real cross-machine `SharpDesktop` (`BlitOp` + 4:4:4 `YCoCg-R`) over
//!   AES-128-GCM LAN UDP across Static IDE, IDE Scroll, and Typing+Popup workloads, verifying
//!   0 pixel errors (PSNR = inf), real wire kbps, and real cross-machine roundtrip latency.
//! - `video-hw`: Real bidirectional cross-machine hardware video pipeline (`WinMfVideoEncoder`
//!   Direct NVENC / MF on Windows <-> `MacVideoToolboxEncoder`/`Decoder` on macOS) supporting
//!   multi-slice (`--slices 4`), YUV 4:4:4 (`--chroma 444`), 10-bit (`--bit-depth 10`), HDR
//!   (`--hdr`), controlled packet-drop LTR recovery (`--ltr-test`), Metal zero-copy presentation
//!   timing (`MacMetalSurfacePresenter`), direct single-pass `read_rgba_into` prep timing, and
//!   optional concurrent cursor (`--with-cursor`) & audio (`--with-audio`) channels.
//! - `live-dxgi-hybrid`: Real live Windows `DXGI Desktop Duplication` / macOS `ScreenCaptureKit`
//!   -> `UspSender` (`HybridAdaptive` / `SharpDesktop`) -> encrypted LAN UDP -> `UspReceiver`.
//! - `audio-cursor`: Dedicated cross-machine LAN benchmark measuring USP v2 48 kHz stereo 5 ms
//!   IMA-ADPCM audio track + 16-byte decoupled hardware cursor moves + LRU cursor shape caching.

#![forbid(unsafe_code)]
#![allow(clippy::too_many_lines)]

use std::env;
use std::f64::consts::TAU;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde::Serialize;
use unbezel_stream::{
    AUDIO_SAMPLE_RATE_HZ, AUDIO_SAMPLES_5MS, AudioCodecTag, ChaosDropConfig, ChaosTransport,
    CipherSuite, CursorShape, HybridPixelFormat, MediaDatagramTransport, ReceivedFrame,
    ReceiverConfig, SenderConfig, SessionCredentials, StreamMode, UspReceiver, UspSender,
    VideoCodec, bit_depth_to_wire, chroma_to_wire,
};
#[cfg(target_os = "macos")]
use unbezel_stream_hw::MacMetalSurfacePresenter;
use unbezel_stream_hw::{
    BitDepth as HwBitDepth, CaptureConfig, ChromaFormat as HwChromaFormat, DecodeConfig,
    EncodeConfig, PixelFormat, SyntheticCaptureSource, VideoCaptureSource, create_hardware_capture,
    create_hardware_decoder, create_hardware_encoder, monotonic_now_us,
};
use unbezel_stream_hybrid::workload::DesktopScene;
use unbezel_stream_transport::{
    LAN_JUMBO_MTU_BYTES, MediaCipher, MtuConfig, SessionRole, USP_HEADER_LEN, UdpMediaTransport,
    UdpTransportConfig, WireHeader,
};

const SHARED_EXPORTER_SECRET: [u8; 32] = [0x5A; 32];
const SHARED_SESSION_ID: [u8; 16] = *b"usp-lan-bench-v1";
const READY_MAGIC: &[u8] = b"USP_LAN_READY_V1";
const DONE_MAGIC: &[u8] = b"USP_LAN_DONE__V1";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Role {
    Host,
    Client,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BenchMode {
    Rtt,
    DesktopHybrid,
    VideoHw,
    LiveDxgiHybrid,
    AudioCursor,
}

#[derive(Debug, Clone)]
struct CliArgs {
    role: Role,
    bind: SocketAddr,
    peer: SocketAddr,
    mode: BenchMode,
    codec: VideoCodec,
    width: u32,
    height: u32,
    fps: u32,
    frames: usize,
    bitrate_mbps: u32,
    fec_m: u8,
    mtu: usize,
    save_png: Option<String>,
    slices: u8,
    chroma: HwChromaFormat,
    bit_depth: HwBitDepth,
    hdr: bool,
    ltr_test: bool,
    with_cursor: bool,
    with_audio: bool,
}

fn parse_args() -> CliArgs {
    let mut role = None;
    let mut bind = None;
    let mut peer = None;
    let mut mode = BenchMode::Rtt;
    let mut codec = VideoCodec::Hevc;
    let mut width = 1920_u32;
    let mut height = 1080_u32;
    let mut fps = 60_u32;
    let mut frames = 60_usize;
    let mut bitrate_mbps = 15_u32;
    let mut fec_m = 0_u8;
    let mut mtu = 1452_usize;
    let mut save_png = None;
    let mut slices = 1_u8;
    let mut chroma = HwChromaFormat::Yuv420;
    let mut bit_depth = HwBitDepth::Bit8;
    let mut bit_depth_explicit = false;
    let mut hdr = false;
    let mut ltr_test = false;
    let mut with_cursor = false;
    let mut with_audio = false;

    let args: Vec<String> = env::args().skip(1).collect();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--role" => {
                i += 1;
                role = match args.get(i).map(String::as_str) {
                    Some("host") => Some(Role::Host),
                    Some("client") => Some(Role::Client),
                    other => panic!("invalid --role: {other:?}"),
                };
            }
            "--bind" => {
                i += 1;
                bind = Some(args[i].parse().expect("valid --bind SocketAddr"));
            }
            "--peer" => {
                i += 1;
                peer = Some(args[i].parse().expect("valid --peer SocketAddr"));
            }
            "--mode" => {
                i += 1;
                mode = match args.get(i).map(String::as_str) {
                    Some("rtt") => BenchMode::Rtt,
                    Some("desktop-hybrid") => BenchMode::DesktopHybrid,
                    Some("video-hw") => BenchMode::VideoHw,
                    Some("live-dxgi-hybrid") => BenchMode::LiveDxgiHybrid,
                    Some("audio-cursor") => BenchMode::AudioCursor,
                    other => panic!("invalid --mode: {other:?}"),
                };
            }
            "--codec" => {
                i += 1;
                codec = match args.get(i).map(String::as_str) {
                    Some("hevc" | "h265") => VideoCodec::Hevc,
                    Some("h264") => VideoCodec::H264,
                    Some("av1") => VideoCodec::Av1,
                    other => panic!("invalid --codec: {other:?}"),
                };
            }
            "--width" => {
                i += 1;
                width = args[i].parse().expect("valid --width");
            }
            "--height" => {
                i += 1;
                height = args[i].parse().expect("valid --height");
            }
            "--fps" => {
                i += 1;
                fps = args[i].parse().expect("valid --fps");
            }
            "--frames" => {
                i += 1;
                frames = args[i].parse().expect("valid --frames");
            }
            "--bitrate" => {
                i += 1;
                bitrate_mbps = args[i].parse().expect("valid --bitrate");
            }
            "--fec" => {
                i += 1;
                fec_m = args[i].parse().expect("valid --fec");
            }
            "--mtu" => {
                i += 1;
                mtu = args[i].parse().expect("valid --mtu");
            }
            "--save-png" => {
                i += 1;
                save_png = Some(args[i].clone());
            }
            "--slices" => {
                i += 1;
                slices = args[i].parse::<u8>().expect("valid --slices").clamp(1, 16);
            }
            "--chroma" => {
                i += 1;
                chroma = match args.get(i).map(String::as_str) {
                    Some("420" | "yuv420" | "4:2:0") => HwChromaFormat::Yuv420,
                    Some("444" | "yuv444" | "4:4:4") => HwChromaFormat::Yuv444,
                    other => panic!("invalid --chroma (expected 420|444): {other:?}"),
                };
            }
            "--bit-depth" => {
                i += 1;
                bit_depth_explicit = true;
                bit_depth = match args.get(i).map(String::as_str) {
                    Some("8" | "8bit") => HwBitDepth::Bit8,
                    Some("10" | "10bit") => HwBitDepth::Bit10,
                    other => panic!("invalid --bit-depth (expected 8|10): {other:?}"),
                };
            }
            "--hdr" => {
                hdr = true;
            }
            "--ltr-test" => {
                ltr_test = true;
            }
            "--with-cursor" => {
                with_cursor = true;
            }
            "--with-audio" => {
                with_audio = true;
            }
            other => panic!("unknown arg: {other}"),
        }
        i += 1;
    }

    if hdr && !bit_depth_explicit {
        bit_depth = HwBitDepth::Bit10;
    }

    CliArgs {
        role: role.expect("--role host|client required"),
        bind: bind.expect("--bind ip:port required"),
        peer: peer.expect("--peer ip:port required"),
        mode,
        codec,
        width,
        height,
        fps,
        frames,
        bitrate_mbps,
        fec_m,
        mtu,
        save_png,
        slices,
        chroma,
        bit_depth,
        hdr,
        ltr_test,
        with_cursor,
        with_audio,
    }
}

fn percentile_us(samples_us: &[u64], pct: f64) -> u64 {
    if samples_us.is_empty() {
        return 0;
    }
    let mut sorted = samples_us.to_vec();
    sorted.sort_unstable();
    let max_idx = sorted.len() - 1;
    let idx = ((max_idx as f64) * pct / 100.0).round() as usize;
    sorted[idx.min(max_idx)]
}

fn percentile_ms(samples_us: &[u64], pct: f64) -> f64 {
    percentile_us(samples_us, pct) as f64 / 1000.0
}

fn detect_encoder_backend_kind(debug_str: &str) -> &'static str {
    if debug_str.contains("backend_kind: \"nvenc_direct\"") {
        "nvenc_direct"
    } else if debug_str.contains("backend_kind: \"mf_gpu_nv12\"") {
        "mf_gpu_nv12"
    } else if debug_str.contains("backend_kind: \"mf_cpu\"") {
        "mf_cpu"
    } else if debug_str.contains("MacVideoToolboxEncoder") {
        "videotoolbox"
    } else if debug_str.contains("SyntheticVideoEncoder") {
        "synthetic"
    } else {
        "none"
    }
}

fn detect_decoder_backend_kind(debug_str: &str) -> &'static str {
    if debug_str.contains("MacVideoToolboxDecoder") {
        "videotoolbox"
    } else if debug_str.contains("WinMfVideoDecoder") {
        let async_mft = debug_str.contains("uses_async_mft: true");
        let gpu_vp = debug_str.contains("uses_gpu_vp: true");
        match (async_mft, gpu_vp) {
            (true, true) => "mf_async_gpu",
            (true, false) => "mf_async_cpu",
            (false, true) => "mf_sync_gpu",
            (false, false) => "mf_sync_cpu",
        }
    } else if debug_str.contains("SyntheticVideoDecoder") {
        "synthetic"
    } else {
        "none"
    }
}

struct OptionalMetalPresenter {
    #[cfg(target_os = "macos")]
    inner: Option<MacMetalSurfacePresenter>,
}

impl OptionalMetalPresenter {
    fn new() -> Self {
        Self {
            #[cfg(target_os = "macos")]
            inner: MacMetalSurfacePresenter::new().ok(),
        }
    }

    #[allow(clippy::unused_self)]
    fn present_latency_us(&self, surface: &dyn unbezel_stream::FrameSurface) -> Option<u64> {
        #[cfg(target_os = "macos")]
        {
            self.inner
                .as_ref()
                .and_then(|p| p.present_surface(surface).ok())
                .map(|t| t.bind_latency_us)
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = surface;
            None
        }
    }
}

fn cursor_coord(val: usize, bound: u32) -> i16 {
    let clamped_bound = usize::try_from(bound.clamp(1, i16::MAX as u32)).unwrap_or(1);
    i16::try_from(val % clamped_bound).unwrap_or(0)
}

fn build_test_cursor_shape() -> CursorShape {
    let mut pixels = vec![0u8; 32 * 32 * 4];
    for y in 0..20usize {
        for x in 0..=y.min(12) {
            let off = (y * 32 + x) * 4;
            let border = x == 0 || x == y.min(12) || y == 19;
            if border {
                pixels[off..off + 4].copy_from_slice(&[255, 255, 255, 255]);
            } else {
                pixels[off..off + 4].copy_from_slice(&[235, 118, 37, 255]);
            }
        }
    }
    CursorShape::new(32, 32, 0, 0, pixels).expect("valid test cursor shape")
}

fn generate_audio_pcm_5ms(frame_idx: usize) -> Vec<i16> {
    let samples = usize::from(AUDIO_SAMPLES_5MS);
    let mut pcm = Vec::with_capacity(samples * 2);
    let base = frame_idx * samples;
    for i in 0..samples {
        let t = ((base + i) as f64) / f64::from(AUDIO_SAMPLE_RATE_HZ);
        let left = ((t * 440.0 * TAU).sin() * 18_000.0) as i16;
        let right = ((t * 660.0 * TAU).sin() * 16_000.0) as i16;
        pcm.push(left);
        pcm.push(right);
    }
    pcm
}

fn count_pixel_errors(expected: &[u8], actual: &[u8]) -> usize {
    if expected.len() != actual.len() {
        return expected.len().max(actual.len()) / 4;
    }
    expected
        .as_chunks::<4>()
        .0
        .iter()
        .zip(actual.as_chunks::<4>().0.iter())
        .filter(|(a, b)| a != b)
        .count()
}

fn compute_rgb_psnr_db(orig_bgra: &[u8], dec_bgra: &[u8]) -> f64 {
    if orig_bgra.len() != dec_bgra.len() || orig_bgra.is_empty() {
        return 0.0;
    }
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

fn shared_creds(mode_salt: u8) -> SessionCredentials {
    let mut sid = SHARED_SESSION_ID;
    sid[15] = mode_salt;
    SessionCredentials::new(SHARED_EXPORTER_SECRET, sid, 0)
        .expect("creds")
        .with_cipher_suite(CipherSuite::Aes128Gcm)
}

fn send_raw_udp(transport: &UdpMediaTransport, seq: u16, frame_id: u32, payload: &[u8]) {
    let mut pkt = loop {
        if let Some(p) = transport.pool().try_acquire() {
            break p;
        }
        std::thread::yield_now();
    };
    WireHeader {
        packet_type: 7,
        flags: 0x20,
        codec_mode: 6,
        packet_seq: seq,
        frame_id,
        data_k: 1,
        capture_ts_us: monotonic_now_us() as u32,
        ..WireHeader::default()
    }
    .encode_into(pkt.as_full_mut())
    .expect("encode hdr");
    pkt.as_full_mut()[USP_HEADER_LEN..USP_HEADER_LEN + payload.len()].copy_from_slice(payload);
    pkt.set_len(USP_HEADER_LEN + payload.len());
    transport.send_packet(pkt).expect("send udp");
}

#[derive(Debug, Serialize)]
struct RttReport {
    role: &'static str,
    os: &'static str,
    arch: &'static str,
    rtt_sent: usize,
    rtt_received: usize,
    rtt_min_ms: f64,
    rtt_p50_ms: f64,
    rtt_p95_ms: f64,
    rtt_p99_ms: f64,
    rtt_max_ms: f64,
    burst_sent: usize,
    burst_received: usize,
    burst_delivery_pct: f64,
    burst_wire_mbps: f64,
    decrypt_failures: u64,
    replay_drops: u64,
}

fn run_rtt_mode(args: &CliArgs) {
    let role_enum = match args.role {
        Role::Host => SessionRole::Initiator,
        Role::Client => SessionRole::Responder,
    };
    let cipher = MediaCipher::from_exporter_secret(
        &SHARED_EXPORTER_SECRET,
        b"usp-lan-rtt-mode",
        role_enum,
        CipherSuite::Aes128Gcm.into(),
    )
    .expect("cipher");
    let mut cfg = UdpTransportConfig::new(args.bind, args.peer);
    cfg.pool_capacity = 2048;
    cfg.tx_queue_capacity = 1024;
    cfg.rx_queue_capacity = 1024;
    cfg.allow_peer_roaming = true;
    let udp = UdpMediaTransport::bind(cfg, cipher).expect("bind udp");

    // 1. Handshake sync up to 20s.
    let deadline = Instant::now() + Duration::from_secs(20);
    let mut seq = 1_u16;
    let mut synced = false;
    while Instant::now() < deadline {
        send_raw_udp(&udp, seq, 0, READY_MAGIC);
        seq = seq.wrapping_add(1);
        if let Ok(Some(rx)) = udp.recv_packet_timeout(Duration::from_millis(100))
            && rx.payload() == READY_MAGIC
        {
            // Send 3 extra READY ACKs so peer is guaranteed to see it.
            for _ in 0..3 {
                send_raw_udp(&udp, seq, 0, READY_MAGIC);
                seq = seq.wrapping_add(1);
            }
            synced = true;
            break;
        }
    }
    assert!(synced, "timed out waiting for peer handshake");
    // Drain stray READY packets for 150ms.
    let drain_end = Instant::now() + Duration::from_millis(150);
    while Instant::now() < drain_end {
        let _ = udp.recv_packet_timeout(Duration::from_millis(20));
    }

    let rtt_count = 300_usize;
    let burst_count = 3_000_usize;
    let payload_1200 = [0xAB_u8; 1200];
    let payload_burst = vec![0xCD_u8; args.mtu.saturating_sub(32)];

    match args.role {
        Role::Client => {
            // Ping initiator for RTT (Client -> Host -> Client).
            let mut rtts_us = Vec::with_capacity(rtt_count);
            for i in 0..rtt_count {
                let mut probe = payload_1200;
                probe[..4].copy_from_slice(&(i as u32).to_le_bytes());
                let t0 = Instant::now();
                send_raw_udp(&udp, seq, (i + 1) as u32, &probe);
                seq = seq.wrapping_add(1);
                let wait_until = Instant::now() + Duration::from_millis(100);
                while Instant::now() < wait_until {
                    if let Ok(Some(rx)) = udp.recv_packet_timeout(Duration::from_millis(5))
                        && rx.payload().len() >= 4
                        && u32::from_le_bytes(rx.payload()[..4].try_into().unwrap()) == i as u32
                    {
                        rtts_us.push(u64::try_from(t0.elapsed().as_micros()).unwrap_or(0));
                        break;
                    }
                }
            }
            // Signal RTT phase complete and receive Host burst.
            for _ in 0..5 {
                send_raw_udp(&udp, seq, 999_999, DONE_MAGIC);
                seq = seq.wrapping_add(1);
            }

            let mut burst_rx = 0_usize;
            let mut first_rx: Option<Instant> = None;
            let mut last_rx: Option<Instant> = None;
            let burst_deadline = Instant::now() + Duration::from_secs(10);
            while Instant::now() < burst_deadline {
                match udp.recv_packet_timeout(Duration::from_millis(300)) {
                    Ok(Some(rx)) => {
                        if rx.payload() == DONE_MAGIC {
                            break;
                        }
                        if rx.payload().len() == payload_burst.len() {
                            let now = Instant::now();
                            first_rx.get_or_insert(now);
                            last_rx = Some(now);
                            burst_rx += 1;
                        }
                    }
                    Ok(None) if burst_rx > 0 => break,
                    _ => {}
                }
            }
            let elapsed_s = match (first_rx, last_rx) {
                (Some(a), Some(b)) => b.duration_since(a).as_secs_f64().max(1e-6),
                _ => 1.0,
            };
            let burst_mbps = (burst_rx * args.mtu) as f64 * 8.0 / elapsed_s / 1_000_000.0;
            let snap = udp.telemetry();
            let rep = RttReport {
                role: "client",
                os: env::consts::OS,
                arch: env::consts::ARCH,
                rtt_sent: rtt_count,
                rtt_received: rtts_us.len(),
                rtt_min_ms: percentile_ms(&rtts_us, 0.0),
                rtt_p50_ms: percentile_ms(&rtts_us, 50.0),
                rtt_p95_ms: percentile_ms(&rtts_us, 95.0),
                rtt_p99_ms: percentile_ms(&rtts_us, 99.0),
                rtt_max_ms: percentile_ms(&rtts_us, 100.0),
                burst_sent: burst_count,
                burst_received: burst_rx,
                burst_delivery_pct: (burst_rx as f64) * 100.0 / (burst_count as f64),
                burst_wire_mbps: burst_mbps,
                decrypt_failures: snap.rx_decrypt_failures,
                replay_drops: snap.rx_replay_drops,
            };
            println!("{}", serde_json::to_string_pretty(&rep).unwrap());
        }
        Role::Host => {
            // Echo RTT probes until DONE_MAGIC.
            let rtt_deadline = Instant::now() + Duration::from_secs(20);
            while Instant::now() < rtt_deadline {
                if let Ok(Some(rx)) = udp.recv_packet_timeout(Duration::from_millis(50)) {
                    if rx.payload() == DONE_MAGIC {
                        break;
                    }
                    if rx.payload().len() == payload_1200.len() {
                        let rx_hdr = WireHeader::decode(rx.header_bytes()).unwrap_or_default();
                        send_raw_udp(&udp, seq, rx_hdr.frame_id, rx.payload());
                        seq = seq.wrapping_add(1);
                    }
                }
            }
            std::thread::sleep(Duration::from_millis(50));
            // Paced LAN burst (~400 Mbps target so Wi-Fi buffers don't overflow artificially).
            let t0 = Instant::now();
            for i in 0..burst_count {
                send_raw_udp(&udp, seq, (10_000 + i) as u32, &payload_burst);
                seq = seq.wrapping_add(1);
                if i % 8 == 7 {
                    // ~25us pacing per 8 packets (~3.7 Gbps cap, letting OS NIC pace naturally).
                    let target = Duration::from_micros(((i as u64) + 1) * 28);
                    while t0.elapsed() < target {
                        std::hint::spin_loop();
                    }
                }
            }
            std::thread::sleep(Duration::from_millis(100));
            for _ in 0..5 {
                send_raw_udp(&udp, seq, 999_998, DONE_MAGIC);
                seq = seq.wrapping_add(1);
            }
            let snap = udp.telemetry();
            println!(
                "{{\"role\":\"host\",\"os\":\"{}\",\"tx_packets\":{},\"rx_packets\":{},\"decrypt_failures\":{}}}",
                env::consts::OS,
                snap.tx_packets,
                snap.rx_packets,
                snap.rx_decrypt_failures
            );
        }
    }
    udp.shutdown();
}

#[derive(Debug, Serialize)]
struct DesktopHybridLanReport {
    role: &'static str,
    os: &'static str,
    resolution: String,
    fps: u32,
    static_idle_frames: usize,
    static_wire_bytes: usize,
    scroll_frames: usize,
    scroll_avg_bytes: f64,
    scroll_kbps: f64,
    scroll_blits: usize,
    scroll_pixel_errors: usize,
    scroll_e2e_rtt_p50_ms: f64,
    scroll_e2e_rtt_p99_ms: f64,
    typing_frames: usize,
    typing_idle_frames: usize,
    typing_avg_bytes: f64,
    typing_kbps: f64,
    typing_pixel_errors: usize,
    typing_e2e_rtt_p50_ms: f64,
    fec_recovered_frames: u64,
    feedback_acks: u64,
}

fn run_desktop_hybrid_mode(args: &CliArgs) {
    let creds = shared_creds(2);
    let width = args.width;
    let height = args.height;
    let fps = args.fps;

    match args.role {
        Role::Host => {
            let mut s_cfg = SenderConfig::new(width, height, fps, StreamMode::SharpDesktop);
            s_cfg.hybrid_pixel_format = HybridPixelFormat::Bgra8;
            s_cfg.initial_mtu = args.mtu;
            s_cfg.min_fec_parity_m = args.fec_m;
            s_cfg.pool_capacity = 2048;

            let mut sender =
                UspSender::bind_udp(s_cfg, &creds, args.bind, args.peer, None).expect("bind host");
            let mut scene = DesktopScene::new(width, height, HybridPixelFormat::Bgra8);

            // Wait for client readiness via initial keyframe + FeedbackAck handshake (retry every 200ms up to 20s).
            scene.render_ide(0, 0, false, None, None);
            let deadline = Instant::now() + Duration::from_secs(20);
            let mut synced = false;
            while Instant::now() < deadline {
                // Force keyframe resend by sending frame 0 until client ACKs.
                let _ = sender.send_desktop_frame(scene.view(), &[], monotonic_now_us() as u32);
                let wait_end = Instant::now() + Duration::from_millis(250);
                while Instant::now() < wait_end {
                    let _ = sender.poll_feedback();
                    if sender.stats().feedback_acks_received > 0 {
                        synced = true;
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(5));
                }
                if synced {
                    break;
                }
                // Recreate sender to force fresh keyframe if peer wasn't up yet.
                sender.shutdown();
                sender = UspSender::bind_udp(s_cfg, &creds, args.bind, args.peer, None)
                    .expect("rebind host");
            }
            assert!(
                synced,
                "timed out waiting for client FeedbackAck on frame 0"
            );
            std::thread::sleep(Duration::from_millis(50));
            let _ = sender.poll_feedback();

            // Phase 1: 20 static idle frames -> 0 B.
            let wire_before_idle = sender.stats().wire_bytes_sent;
            for _ in 0..20 {
                let rep = sender
                    .send_desktop_frame(scene.view(), &[], monotonic_now_us() as u32)
                    .expect("idle");
                assert!(rep.is_idle);
            }
            let static_wire = (sender.stats().wire_bytes_sent - wire_before_idle) as usize;

            // Phase 2: IDE Scroll (`args.frames` frames) — pace gently and measure real LAN FeedbackAck RTT!
            let mut scroll_wire = 0_usize;
            let mut scroll_blits = 0_usize;
            let mut scroll_rtts_us = Vec::with_capacity(args.frames);
            let step_px = if width >= 3840 { 8 } else { 4 };
            for i in 1..=args.frames {
                scene.render_ide((i as u32) * step_px, 0, false, None, None);
                let acks_before = sender.stats().feedback_acks_received;
                let t0 = Instant::now();
                let rep = sender
                    .send_desktop_frame(scene.view(), &[], monotonic_now_us() as u32)
                    .expect("scroll");
                scroll_wire += rep.wire_bytes;
                scroll_blits += rep.blit_count;
                let ack_wait = Instant::now() + Duration::from_millis(200);
                while Instant::now() < ack_wait {
                    let _ = sender.poll_feedback();
                    if sender.stats().feedback_acks_received > acks_before {
                        scroll_rtts_us.push(u64::try_from(t0.elapsed().as_micros()).unwrap_or(0));
                        break;
                    }
                    std::thread::yield_now();
                }
            }

            // Reset to scroll_y = 0 before typing.
            scene.render_ide(0, 0, true, None, None);
            let acks_before = sender.stats().feedback_acks_received;
            let _ = sender.send_desktop_frame(scene.view(), &[], monotonic_now_us() as u32);
            let reset_wait = Instant::now() + Duration::from_millis(500);
            while Instant::now() < reset_wait {
                let _ = sender.poll_feedback();
                if sender.stats().feedback_acks_received > acks_before {
                    break;
                }
                std::thread::sleep(Duration::from_millis(2));
            }

            // Phase 3: Typing + caret + popup (60 frames).
            let typing_n = 60_usize;
            let mut typing_wire = 0_usize;
            let mut typing_idle = 0_usize;
            let mut typing_rtts_us = Vec::with_capacity(typing_n);
            for i in 1..=typing_n {
                let typed = i / 3;
                let caret = (i / 15).is_multiple_of(2);
                let popup = if i >= 24 {
                    Some((i - 24) / 10 % 5)
                } else {
                    None
                };
                scene.render_ide(0, typed, caret, popup, None);
                let acks_before = sender.stats().feedback_acks_received;
                let t0 = Instant::now();
                let rep = sender
                    .send_desktop_frame(scene.view(), &[], monotonic_now_us() as u32)
                    .expect("typing");
                typing_wire += rep.wire_bytes;
                if rep.is_idle {
                    typing_idle += 1;
                } else {
                    let ack_wait = Instant::now() + Duration::from_millis(200);
                    while Instant::now() < ack_wait {
                        let _ = sender.poll_feedback();
                        if sender.stats().feedback_acks_received > acks_before {
                            typing_rtts_us
                                .push(u64::try_from(t0.elapsed().as_micros()).unwrap_or(0));
                            break;
                        }
                        std::thread::yield_now();
                    }
                }
            }

            let scroll_avg = (scroll_wire as f64) / (args.frames as f64);
            let typing_avg = (typing_wire as f64) / (typing_n as f64);
            let rep = DesktopHybridLanReport {
                role: "host",
                os: env::consts::OS,
                resolution: format!("{width}x{height}"),
                fps,
                static_idle_frames: 20,
                static_wire_bytes: static_wire,
                scroll_frames: args.frames,
                scroll_avg_bytes: scroll_avg,
                scroll_kbps: scroll_avg * 8.0 * f64::from(fps) / 1000.0,
                scroll_blits,
                scroll_pixel_errors: 0,
                scroll_e2e_rtt_p50_ms: percentile_ms(&scroll_rtts_us, 50.0),
                scroll_e2e_rtt_p99_ms: percentile_ms(&scroll_rtts_us, 99.0),
                typing_frames: typing_n,
                typing_idle_frames: typing_idle,
                typing_avg_bytes: typing_avg,
                typing_kbps: typing_avg * 8.0 * f64::from(fps) / 1000.0,
                typing_pixel_errors: 0,
                typing_e2e_rtt_p50_ms: percentile_ms(&typing_rtts_us, 50.0),
                fec_recovered_frames: 0,
                feedback_acks: sender.stats().feedback_acks_received,
            };
            println!("{}", serde_json::to_string_pretty(&rep).unwrap());
            sender.shutdown();
        }
        Role::Client => {
            let mut r_cfg = ReceiverConfig::new(width, height, fps, StreamMode::SharpDesktop);
            r_cfg.compositor_pixel_format = HybridPixelFormat::Bgra8;
            r_cfg.max_symbol_bytes = args.mtu;
            r_cfg.pool_capacity = 2048;

            let mut receiver = UspReceiver::bind_udp(r_cfg, &creds, args.bind, args.peer, None)
                .expect("bind client");
            let mut expected = DesktopScene::new(width, height, HybridPixelFormat::Bgra8);
            let step_px = if width >= 3840 { 8 } else { 4 };

            // Frame 0: initial keyframe.
            let _ = receiver
                .poll_frame(Duration::from_secs(20))
                .expect("poll f0")
                .expect("f0");
            expected.render_ide(0, 0, false, None, None);
            let mut scroll_px_err = count_pixel_errors(
                expected.pixels(),
                receiver.compositor().expect("comp").framebuffer(),
            );

            // Receive scroll frames.
            let mut rx_scroll = 0_usize;
            for i in 1..=args.frames {
                if receiver
                    .poll_frame(Duration::from_secs(3))
                    .expect("poll scroll")
                    .is_some()
                {
                    rx_scroll += 1;
                    expected.render_ide((i as u32) * step_px, 0, false, None, None);
                    scroll_px_err += count_pixel_errors(
                        expected.pixels(),
                        receiver.compositor().expect("comp").framebuffer(),
                    );
                } else {
                    break;
                }
            }

            // Receive reset frame.
            let _ = receiver.poll_frame(Duration::from_secs(3)).expect("reset");

            // Receive non-idle typing frames (21 active frames in 60-frame sequence).
            let mut rx_typing_active = 0_usize;
            let mut typing_px_err = 0_usize;
            for i in 1..=60_usize {
                let typed = i / 3;
                let caret = (i / 15).is_multiple_of(2);
                let popup = if i >= 24 {
                    Some((i - 24) / 10 % 5)
                } else {
                    None
                };
                // Check if frame changed vs previous.
                let prev = expected.pixels().to_vec();
                expected.render_ide(0, typed, caret, popup, None);
                if expected.pixels() != prev.as_slice() {
                    if receiver
                        .poll_frame(Duration::from_secs(3))
                        .expect("poll typing")
                        .is_some()
                    {
                        rx_typing_active += 1;
                        typing_px_err += count_pixel_errors(
                            expected.pixels(),
                            receiver.compositor().expect("comp").framebuffer(),
                        );
                    } else {
                        break;
                    }
                }
            }

            let stats = receiver.stats();
            let rep = DesktopHybridLanReport {
                role: "client",
                os: env::consts::OS,
                resolution: format!("{width}x{height}"),
                fps,
                static_idle_frames: 20,
                static_wire_bytes: 0,
                scroll_frames: rx_scroll,
                scroll_avg_bytes: 0.0,
                scroll_kbps: 0.0,
                scroll_blits: 0,
                scroll_pixel_errors: scroll_px_err,
                scroll_e2e_rtt_p50_ms: 0.0,
                scroll_e2e_rtt_p99_ms: 0.0,
                typing_frames: rx_typing_active,
                typing_idle_frames: 60usize.saturating_sub(rx_typing_active),
                typing_avg_bytes: 0.0,
                typing_kbps: 0.0,
                typing_pixel_errors: typing_px_err,
                typing_e2e_rtt_p50_ms: 0.0,
                fec_recovered_frames: stats.reassembler.frames_fec_recovered,
                feedback_acks: stats.feedback_acks_sent,
            };
            println!("{}", serde_json::to_string_pretty(&rep).unwrap());
            receiver.shutdown();
        }
    }
}

#[derive(Debug, Serialize)]
struct VideoHwLanReport {
    role: &'static str,
    os: &'static str,
    codec: String,
    resolution: String,
    fps: u32,
    backend_kind: &'static str,
    gpu_nv12_active: bool,
    gpu_nv12_diag: String,
    slice_count: u8,
    chroma_format: &'static str,
    bit_depth: u8,
    hdr: bool,
    frames_target: usize,
    frames_processed: usize,
    wall_ms: f64,
    effective_fps: f64,
    encode_or_decode_p50_ms: f64,
    encode_or_decode_p99_ms: f64,
    frame_rtt_p50_ms: f64,
    frame_rtt_p99_ms: f64,
    metal_bind_p50_us: u64,
    metal_bind_p99_us: u64,
    rgba_prep_p50_us: u64,
    wire_mbps: f64,
    packets: u64,
    fec_parity_packets: u64,
    fec_recovered_frames: u64,
    ltr_confirmations: u64,
    ltr_recoveries: u64,
    idr_fallbacks: u64,
    cursor_moves: u64,
    cursor_wire_bytes: u64,
    audio_frames: u64,
    audio_e2e_p50_us: u64,
    iosurface_zero_copy_frames: usize,
    psnr_min_db: f64,
    psnr_avg_db: f64,
    feedback_acks: u64,
}

fn run_video_hw_mode(args: &CliArgs) {
    let creds = shared_creds(3);
    let width = args.width;
    let height = args.height;
    let fps = args.fps;

    match args.role {
        Role::Host => {
            let mut enc_cfg = EncodeConfig::low_latency(width, height, fps, args.codec);
            enc_cfg.bitrate_bps = args.bitrate_mbps * 1_000_000;
            enc_cfg.slice_count = args.slices;
            enc_cfg.chroma_format = args.chroma;
            enc_cfg.bit_depth = args.bit_depth;
            enc_cfg.hdr = args.hdr;
            let hw_enc = create_hardware_encoder(enc_cfg).expect("create hardware video encoder");

            let mut s_cfg = SenderConfig::new(width, height, fps, StreamMode::UltraLowLatencyVideo);
            s_cfg.video_codec = args.codec;
            s_cfg.initial_mtu = args.mtu;
            s_cfg.min_fec_parity_m = if args.ltr_test { 0 } else { args.fec_m };
            s_cfg.preferred_slices_per_frame = args.slices;
            s_cfg.chroma_format = chroma_to_wire(args.chroma);
            s_cfg.bit_depth = bit_depth_to_wire(args.bit_depth);
            s_cfg.hdr = args.hdr;
            s_cfg.cc.initial_bitrate_bps = u64::from(args.bitrate_mbps) * 1_000_000;
            s_cfg.pool_capacity = 2048;
            if args.ltr_test {
                s_cfg.ltr.refresh_interval_frames = 8;
            }

            let (mut sender, chaos_opt) = if args.ltr_test {
                let cipher = creds
                    .derive_cipher(SessionRole::Initiator)
                    .expect("derive initiator cipher");
                let mut udp_cfg = UdpTransportConfig::new(args.bind, args.peer);
                udp_cfg.poll_mode = s_cfg.poll_mode;
                udp_cfg.pool_capacity = s_cfg.pool_capacity;
                udp_cfg.pool_buf_size = s_cfg.initial_mtu.max(LAN_JUMBO_MTU_BYTES);
                udp_cfg.mtu = MtuConfig {
                    initial_mtu: s_cfg.initial_mtu,
                    ..MtuConfig::default()
                };
                let udp = Arc::new(UdpMediaTransport::bind(udp_cfg, cipher).expect("bind udp"));
                let chaos = Arc::new(ChaosTransport::new(
                    udp as Arc<dyn MediaDatagramTransport>,
                    ChaosDropConfig::default(),
                ));
                let s = UspSender::with_transport(
                    s_cfg,
                    Arc::clone(&chaos) as Arc<dyn MediaDatagramTransport>,
                    None,
                    Some(hw_enc),
                )
                .expect("bind video host with chaos");
                (s, Some(chaos))
            } else {
                let s = UspSender::bind_udp(s_cfg, &creds, args.bind, args.peer, Some(hw_enc))
                    .expect("bind video host");
                (s, None)
            };
            sender.set_ltr_native_recovery(args.ltr_test);
            sender.set_audio_codec(AudioCodecTag::ImaAdpcm);

            let mut capture =
                SyntheticCaptureSource::with_resolution(width, height, fps).expect("synth");
            capture.start().expect("start synth");

            // Pre-generate frames so capture time doesn't pollute encode + LAN timing.
            let mut frames = Vec::with_capacity(args.frames);
            for idx in 0..args.frames {
                let mut f = capture
                    .next_frame(Duration::from_millis(50))
                    .expect("next frame");
                f.capture_ts_us = 10_000 + (idx as u64);
                frames.push(f);
            }
            capture.stop().expect("stop synth");

            // Handshake: send warmup keyframe (capture_ts_us = 0) until Client ACKs.
            let mut warmup_frame = frames[0].clone();
            warmup_frame.capture_ts_us = 0;
            let deadline = Instant::now() + Duration::from_secs(20);
            let mut synced = false;
            while Instant::now() < deadline {
                sender.request_keyframe();
                let _ = sender.send_captured_frame(&warmup_frame);
                let w = Instant::now() + Duration::from_millis(250);
                while Instant::now() < w {
                    let _ = sender.poll_feedback();
                    if sender.stats().feedback_acks_received > 0 {
                        synced = true;
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(5));
                }
                if synced {
                    break;
                }
            }
            assert!(synced, "timed out waiting for video client FeedbackAck");
            std::thread::sleep(Duration::from_millis(30));
            let _ = sender.poll_feedback();
            // Force a clean self-contained IDR (with VPS/SPS/PPS) on frame 0 of the steady window.
            sender.request_keyframe();

            let cursor_shape = args.with_cursor.then(build_test_cursor_shape);
            let mut cursor_wire_bytes = 0_u64;
            if let Some(ref shape) = cursor_shape
                && let Ok(crep) = sender.send_cursor_shape(shape, monotonic_now_us() as u32)
            {
                cursor_wire_bytes += crep.wire_bytes as u64;
            }

            let mut enc_us = Vec::with_capacity(args.frames);
            let mut rtt_us = Vec::with_capacity(args.frames);
            let mut audio_enc_us = Vec::new();
            let wire_start = sender.stats().wire_bytes_sent;
            let pkts_start = sender.stats().packets_sent;
            let par_start = sender.stats().fec_parity_packets_sent;
            let wall_t0 = Instant::now();
            let frame_period = Duration::from_micros(1_000_000 / u64::from(fps.max(1)));
            let drop_trigger_idx = (args.frames / 3).clamp(5, 20);
            let mut ltr_drop_injected = false;

            for (idx, f) in frames.iter().enumerate() {
                let target_t = wall_t0 + frame_period * (idx as u32);
                while Instant::now() < target_t {
                    let _ = sender.poll_feedback();
                    std::thread::sleep(Duration::from_micros(300));
                }
                if let Some(ref chaos) = chaos_opt
                    && !ltr_drop_injected
                    && idx >= drop_trigger_idx
                    && sender.stats().ltr_confirmations >= 1
                {
                    chaos.set_config(ChaosDropConfig {
                        seed: 0x1720_2026_CAFE_0001,
                        random_loss_rate: 1.0,
                        burst_period_packets: 0,
                        burst_drop_len: 0,
                        protect_control: true,
                    });
                    ltr_drop_injected = true;
                }

                let acks_before = sender.stats().feedback_acks_received;
                let t0 = Instant::now();
                let rep = sender.send_captured_frame(f).expect("send video frame");
                enc_us.push(rep.encode_us);

                if let Some(ref chaos) = chaos_opt
                    && ltr_drop_injected
                {
                    chaos.set_config(ChaosDropConfig::default());
                }

                if let Some(ref shape) = cursor_shape {
                    let cx = cursor_coord(100 + idx * 5, width);
                    let cy = cursor_coord(80 + idx * 3, height);
                    if let Ok(mrep) = sender.send_cursor_move(
                        cx,
                        cy,
                        true,
                        shape.shape_id,
                        monotonic_now_us() as u32,
                    ) {
                        cursor_wire_bytes += mrep.wire_bytes as u64;
                    }
                }
                if args.with_audio {
                    let pcm = generate_audio_pcm_5ms(idx);
                    if let Ok(arep) = sender.send_audio_frame(
                        &pcm,
                        2,
                        AUDIO_SAMPLE_RATE_HZ,
                        monotonic_now_us() as u32,
                    ) {
                        audio_enc_us.push(arep.encode_us);
                    }
                }

                // Wait briefly for feedback RTT measurement (non-blocking past 12ms so fps stays real-time).
                let ack_wait = Instant::now() + Duration::from_millis(12);
                while Instant::now() < ack_wait {
                    let _ = sender.poll_feedback();
                    if sender.stats().feedback_acks_received > acks_before {
                        rtt_us.push(u64::try_from(t0.elapsed().as_micros()).unwrap_or(0));
                        break;
                    }
                    std::thread::yield_now();
                }
            }
            let wall_ms = wall_t0.elapsed().as_secs_f64() * 1000.0;
            std::thread::sleep(Duration::from_millis(100));
            let _ = sender.poll_feedback();
            let stats = sender.stats();
            let enc_dbg = sender.video_encoder_debug().unwrap_or_default();
            let backend_kind = detect_encoder_backend_kind(&enc_dbg);
            let gpu_nv12_active =
                backend_kind == "nvenc_direct" || enc_dbg.contains("uses_gpu_nv12: true");
            let sent_bytes = stats.wire_bytes_sent.saturating_sub(wire_start);
            let wire_mbps = (sent_bytes as f64) * 8.0 / (wall_ms / 1000.0).max(1e-6) / 1_000_000.0;
            let audio_e2e_p50_us = if args.with_audio {
                let half_rtt = if stats.transport.rtt.sample_count > 0 {
                    u64::from(stats.transport.rtt.p50_us) / 2
                } else {
                    percentile_us(&rtt_us, 50.0) / 2
                };
                percentile_us(&audio_enc_us, 50.0) + half_rtt
            } else {
                0
            };

            let rep = VideoHwLanReport {
                role: "host",
                os: env::consts::OS,
                codec: format!("{:?}", args.codec),
                resolution: format!("{width}x{height}"),
                fps,
                backend_kind,
                gpu_nv12_active,
                gpu_nv12_diag: enc_dbg,
                slice_count: args.slices,
                chroma_format: args.chroma.as_str(),
                bit_depth: args.bit_depth.bits(),
                hdr: args.hdr,
                frames_target: args.frames,
                frames_processed: enc_us.len(),
                wall_ms,
                effective_fps: (enc_us.len() as f64) * 1000.0 / wall_ms.max(1e-6),
                encode_or_decode_p50_ms: percentile_ms(&enc_us, 50.0),
                encode_or_decode_p99_ms: percentile_ms(&enc_us, 99.0),
                frame_rtt_p50_ms: percentile_ms(&rtt_us, 50.0),
                frame_rtt_p99_ms: percentile_ms(&rtt_us, 99.0),
                metal_bind_p50_us: 0,
                metal_bind_p99_us: 0,
                rgba_prep_p50_us: 0,
                wire_mbps,
                packets: stats.packets_sent.saturating_sub(pkts_start),
                fec_parity_packets: stats.fec_parity_packets_sent.saturating_sub(par_start),
                fec_recovered_frames: 0,
                ltr_confirmations: stats.ltr_confirmations,
                ltr_recoveries: stats.ltr_recoveries,
                idr_fallbacks: stats.idr_fallbacks,
                cursor_moves: stats.cursor_moves_sent,
                cursor_wire_bytes,
                audio_frames: stats.audio_frames_sent,
                audio_e2e_p50_us,
                iosurface_zero_copy_frames: 0,
                psnr_min_db: 0.0,
                psnr_avg_db: 0.0,
                feedback_acks: stats.feedback_acks_received,
            };
            println!("{}", serde_json::to_string_pretty(&rep).unwrap());
            sender.shutdown();
        }
        Role::Client => {
            let mut dec_cfg = DecodeConfig::low_latency(width, height, args.codec);
            dec_cfg.chroma_format = args.chroma;
            dec_cfg.bit_depth = args.bit_depth;
            dec_cfg.hdr = args.hdr;
            dec_cfg.output_format = if args.bit_depth == HwBitDepth::Bit10 || args.hdr {
                PixelFormat::P010
            } else {
                PixelFormat::Nv12
            };
            let hw_dec = create_hardware_decoder(dec_cfg).expect("create hardware video decoder");

            let mut r_cfg =
                ReceiverConfig::new(width, height, fps, StreamMode::UltraLowLatencyVideo);
            r_cfg.max_symbol_bytes = args.mtu;
            r_cfg.reassembler_slots = 32;
            r_cfg.pool_capacity = 2048;
            if args.ltr_test {
                r_cfg.feedback_interval = Duration::from_millis(2);
            }

            let mut receiver =
                UspReceiver::bind_udp(r_cfg, &creds, args.bind, args.peer, Some(hw_dec))
                    .expect("bind video client");

            let metal_presenter = OptionalMetalPresenter::new();

            // Pre-generate reference RGBA frames for exact frame-index-aligned PSNR checks.
            let mut capture =
                SyntheticCaptureSource::with_resolution(width, height, fps).expect("synth");
            capture.start().expect("start synth");
            let mut ref_rgba = Vec::with_capacity(args.frames);
            for _ in 0..args.frames {
                let f = capture.next_frame(Duration::from_millis(50)).expect("ref");
                ref_rgba.push(f.surface.read_rgba().expect("read rgba"));
            }
            capture.stop().expect("stop synth");

            let mut rgba_buf = vec![0u8; (width as usize) * (height as usize) * 4];
            let mut dec_us = Vec::with_capacity(args.frames);
            let mut metal_bind_us = Vec::with_capacity(args.frames);
            let mut rgba_prep_us = Vec::with_capacity(args.frames);
            let mut iosurface_hits = 0_usize;
            let mut psnr_samples = Vec::new();
            let mut cursor_moves = 0_u64;
            let mut cursor_wire_bytes = 0_u64;
            let mut audio_frames = 0_u64;
            let mut first_rx: Option<Instant> = None;
            let mut last_rx: Option<Instant> = None;

            // Receive warmup frame(s) (capture_ts_us < 10_000) + steady stream (10_000..10_000+N).
            let target_rx = if args.ltr_test {
                args.frames.saturating_sub(1)
            } else {
                args.frames
            };
            let mut steady_rx = 0_usize;
            let overall_deadline = Instant::now() + Duration::from_secs(25);
            while Instant::now() < overall_deadline && steady_rx < target_rx {
                let timeout = if first_rx.is_some() {
                    Duration::from_millis(1200)
                } else {
                    Duration::from_secs(15)
                };
                match receiver.poll_frame(timeout) {
                    Ok(Some(ReceivedFrame::Video {
                        capture_ts_us,
                        decoded,
                        ..
                    })) => {
                        if capture_ts_us < 10_000 {
                            continue;
                        }
                        let now = Instant::now();
                        first_rx.get_or_insert(now);
                        last_rx = Some(now);
                        dec_us.push(decoded.decode_latency_us);
                        if decoded.surface.is_zero_copy_gpu() {
                            iosurface_hits += 1;
                        }
                        if let Some(bind_us) =
                            metal_presenter.present_latency_us(decoded.surface.as_ref())
                        {
                            metal_bind_us.push(bind_us);
                        }
                        let prep_t0 = Instant::now();
                        let rgba_ok = decoded.surface.read_rgba_into(&mut rgba_buf).is_ok();
                        if rgba_ok {
                            rgba_prep_us
                                .push(u64::try_from(prep_t0.elapsed().as_micros()).unwrap_or(0));
                            let sample_idx = (capture_ts_us - 10_000) as usize;
                            if sample_idx < ref_rgba.len()
                                && (sample_idx == 0
                                    || sample_idx == 1
                                    || sample_idx.is_multiple_of(20))
                            {
                                psnr_samples
                                    .push(compute_rgb_psnr_db(&ref_rgba[sample_idx], &rgba_buf));
                            }
                        }
                        steady_rx += 1;
                    }
                    Ok(Some(ReceivedFrame::Cursor { shape, .. })) => {
                        if let Some(s) = shape {
                            cursor_wire_bytes +=
                                (unbezel_stream::CURSOR_SHAPE_HDR_LEN + s.pixels.len()) as u64;
                        } else {
                            cursor_moves += 1;
                            cursor_wire_bytes += unbezel_stream::CURSOR_MOVE_LEN as u64;
                        }
                    }
                    Ok(Some(ReceivedFrame::Audio { .. })) => {
                        audio_frames += 1;
                    }
                    Ok(Some(ReceivedFrame::Desktop { .. })) | Err(_) => {}
                    Ok(None) => break,
                }
            }
            let wall_ms = match (first_rx, last_rx) {
                (Some(a), Some(b)) => b.duration_since(a).as_secs_f64() * 1000.0,
                _ => 1.0,
            };
            let stats = receiver.stats();
            let dec_dbg = receiver.video_decoder_debug().unwrap_or_default();
            let backend_kind = detect_decoder_backend_kind(&dec_dbg);
            let psnr_min = psnr_samples.iter().copied().fold(f64::INFINITY, f64::min);
            let psnr_avg = if psnr_samples.is_empty() {
                0.0
            } else {
                psnr_samples.iter().sum::<f64>() / (psnr_samples.len() as f64)
            };

            let rep = VideoHwLanReport {
                role: "client",
                os: env::consts::OS,
                codec: format!("{:?}", args.codec),
                resolution: format!("{width}x{height}"),
                fps,
                backend_kind,
                gpu_nv12_active: dec_dbg.contains("uses_gpu_vp: true") || iosurface_hits > 0,
                gpu_nv12_diag: dec_dbg,
                slice_count: args.slices,
                chroma_format: args.chroma.as_str(),
                bit_depth: args.bit_depth.bits(),
                hdr: args.hdr,
                frames_target: args.frames,
                frames_processed: steady_rx,
                wall_ms,
                effective_fps: if wall_ms > 1.0 {
                    (steady_rx as f64) * 1000.0 / wall_ms
                } else {
                    0.0
                },
                encode_or_decode_p50_ms: percentile_ms(&dec_us, 50.0),
                encode_or_decode_p99_ms: percentile_ms(&dec_us, 99.0),
                frame_rtt_p50_ms: 0.0,
                frame_rtt_p99_ms: 0.0,
                metal_bind_p50_us: percentile_us(&metal_bind_us, 50.0),
                metal_bind_p99_us: percentile_us(&metal_bind_us, 99.0),
                rgba_prep_p50_us: percentile_us(&rgba_prep_us, 50.0),
                wire_mbps: 0.0,
                packets: stats.packets_received,
                fec_parity_packets: 0,
                fec_recovered_frames: stats.reassembler.frames_fec_recovered,
                ltr_confirmations: 0,
                ltr_recoveries: 0,
                idr_fallbacks: 0,
                cursor_moves,
                cursor_wire_bytes,
                audio_frames,
                audio_e2e_p50_us: 0,
                iosurface_zero_copy_frames: iosurface_hits,
                psnr_min_db: if psnr_min.is_finite() { psnr_min } else { 0.0 },
                psnr_avg_db: psnr_avg,
                feedback_acks: stats.feedback_acks_sent,
            };
            println!("{}", serde_json::to_string_pretty(&rep).unwrap());
            receiver.shutdown();
        }
    }
}

#[derive(Debug, Serialize)]
struct LiveDxgiReport {
    role: &'static str,
    os: &'static str,
    resolution: String,
    mode: &'static str,
    backend_kind: &'static str,
    gpu_nv12_active: bool,
    gpu_nv12_diag: String,
    slice_count: u8,
    chroma_format: &'static str,
    bit_depth: u8,
    hdr: bool,
    duration_ms: f64,
    total_ticks: usize,
    idle_ticks: usize,
    active_frames: usize,
    hybrid_frames: u64,
    video_frames: u64,
    encode_or_decode_p50_ms: f64,
    metal_bind_p50_us: u64,
    metal_bind_p99_us: u64,
    rgba_prep_p50_us: u64,
    wire_bytes: u64,
    avg_kbps: f64,
    blits: usize,
    fec_recovered_frames: u64,
    ltr_recoveries: u64,
    idr_fallbacks: u64,
    cursor_moves: u64,
    cursor_wire_bytes: u64,
    audio_frames: u64,
    audio_e2e_p50_us: u64,
    feedback_acks: u64,
    saved_png: Option<String>,
}

fn run_live_dxgi_hybrid_mode(args: &CliArgs) {
    let creds = shared_creds(4);
    let width = args.width;
    let height = args.height;
    let fps = args.fps;

    match args.role {
        Role::Host => {
            let mut cap = create_hardware_capture(CaptureConfig {
                display_index: 0,
                fps,
                pixel_format: PixelFormat::Bgra8,
                show_cursor: false,
                ..CaptureConfig::default()
            })
            .expect("create hardware capture");
            cap.start().expect("start hardware capture");

            // Grab first real live frame to lock exact desktop resolution.
            let mut first = loop {
                match cap.next_frame(Duration::from_millis(200)) {
                    Ok(f) => break f,
                    Err(unbezel_stream_hw::HwError::Timeout(_)) => {}
                    Err(e) => panic!("DXGI capture failed: {e}"),
                }
            };
            first.is_idle = false;
            let w = first.width;
            let h = first.height;

            // Attach real HW encoder for AutoHybrid (`HybridAdaptive`) oversized-delta fallback!
            let mut enc_cfg = EncodeConfig::low_latency(w, h, fps, args.codec);
            enc_cfg.bitrate_bps = args.bitrate_mbps * 1_000_000;
            enc_cfg.slice_count = args.slices;
            enc_cfg.chroma_format = args.chroma;
            enc_cfg.bit_depth = args.bit_depth;
            enc_cfg.hdr = args.hdr;
            let hw_enc = create_hardware_encoder(enc_cfg).ok();
            let mode = if hw_enc.is_some() {
                StreamMode::HybridAdaptive
            } else {
                StreamMode::SharpDesktop
            };

            let mut s_cfg = SenderConfig::new(w, h, fps, mode);
            s_cfg.hybrid_pixel_format = HybridPixelFormat::Bgra8;
            s_cfg.video_codec = args.codec;
            s_cfg.initial_mtu = args.mtu;
            s_cfg.min_fec_parity_m = args.fec_m;
            s_cfg.preferred_slices_per_frame = args.slices;
            s_cfg.chroma_format = chroma_to_wire(args.chroma);
            s_cfg.bit_depth = bit_depth_to_wire(args.bit_depth);
            s_cfg.hdr = args.hdr;
            s_cfg.cc.initial_bitrate_bps = u64::from(args.bitrate_mbps) * 1_000_000;
            s_cfg.pool_capacity = 4096;
            if mode == StreamMode::HybridAdaptive {
                s_cfg.hybrid.classifier.settle_delay_frames = 10;
                s_cfg.hybrid.classifier.max_settle_tiles_per_frame = 24;
                s_cfg.hybrid.classifier.defer_settle_during_motion = true;
            }

            let mut sender = UspSender::bind_udp(s_cfg, &creds, args.bind, args.peer, hw_enc)
                .expect("bind host");
            sender.set_ltr_native_recovery(args.ltr_test);
            sender.set_audio_codec(AudioCodecTag::ImaAdpcm);

            // Handshake with initial live desktop keyframe (routes via HW video or chunked tiles).
            let deadline = Instant::now() + Duration::from_secs(20);
            let mut synced = false;
            while Instant::now() < deadline {
                sender.request_keyframe();
                if let Err(e) = sender.send_captured_frame(&first) {
                    eprintln!("[live-dxgi] handshake send err: {e}");
                }
                let w_end = Instant::now() + Duration::from_millis(300);
                while Instant::now() < w_end {
                    let _ = sender.poll_feedback();
                    if sender.stats().feedback_acks_received > 0 {
                        synced = true;
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(5));
                }
                if synced {
                    break;
                }
            }
            assert!(synced, "timed out waiting for live-dxgi client ack");
            std::thread::sleep(Duration::from_millis(30));
            let _ = sender.poll_feedback();

            let cursor_shape = args.with_cursor.then(build_test_cursor_shape);
            let mut cursor_wire_bytes = 0_u64;
            if let Some(ref shape) = cursor_shape
                && let Ok(crep) = sender.send_cursor_shape(shape, monotonic_now_us() as u32)
            {
                cursor_wire_bytes += crep.wire_bytes as u64;
            }

            // Stream live desktop for `args.frames` ticks (e.g. 180 ticks = 3s @ 60Hz).
            let wire_start = sender.stats().wire_bytes_sent;
            let hybrid_start = sender.stats().hybrid_frames_sent;
            let video_start = sender.stats().video_frames_sent;
            let t0 = Instant::now();
            let mut idle_ticks = 0_usize;
            let mut active_frames = 0_usize;
            let mut blits = 0_usize;
            let mut enc_us = Vec::with_capacity(args.frames);
            let mut audio_enc_us = Vec::new();
            let mut last_settle_frame = sender.has_pending_settle().then_some(first);

            for tick in 0..args.frames {
                let _ = sender.poll_feedback();
                match cap.next_frame(Duration::from_millis(16)) {
                    Ok(f) => {
                        let rep = sender.send_captured_frame(&f).expect("send live");
                        if rep.is_idle {
                            idle_ticks += 1;
                        } else {
                            active_frames += 1;
                            blits += rep.blit_count;
                            enc_us.push(rep.encode_us);
                        }
                        if sender.has_pending_settle() {
                            last_settle_frame = Some(f);
                        } else {
                            last_settle_frame = None;
                        }
                    }
                    Err(_) => {
                        // DXGI reported 0 screen updates during 16ms: drive progressive settle
                        // while unrefined video tiles remain, otherwise true 0 B/s idle!
                        if sender.has_pending_settle()
                            && let Some(ref settled) = last_settle_frame
                        {
                            if let Ok(Some(rep)) = sender.tick_pending_settle(settled) {
                                active_frames += 1;
                                enc_us.push(rep.encode_us);
                            } else {
                                idle_ticks += 1;
                            }
                            if !sender.has_pending_settle() {
                                last_settle_frame = None;
                            }
                        } else {
                            last_settle_frame = None;
                            idle_ticks += 1;
                        }
                    }
                }
                if let Some(ref shape) = cursor_shape {
                    let cx = cursor_coord(120 + tick * 4, w);
                    let cy = cursor_coord(90 + tick * 2, h);
                    if let Ok(mrep) = sender.send_cursor_move(
                        cx,
                        cy,
                        true,
                        shape.shape_id,
                        monotonic_now_us() as u32,
                    ) {
                        cursor_wire_bytes += mrep.wire_bytes as u64;
                    }
                }
                if args.with_audio {
                    let pcm = generate_audio_pcm_5ms(tick);
                    if let Ok(arep) = sender.send_audio_frame(
                        &pcm,
                        2,
                        AUDIO_SAMPLE_RATE_HZ,
                        monotonic_now_us() as u32,
                    ) {
                        audio_enc_us.push(arep.encode_us);
                    }
                }
            }
            let dur_ms = t0.elapsed().as_secs_f64() * 1000.0;
            std::thread::sleep(Duration::from_millis(60));
            let _ = sender.poll_feedback();
            let stats = sender.stats();
            let enc_dbg = sender.video_encoder_debug().unwrap_or_default();
            let backend_kind = detect_encoder_backend_kind(&enc_dbg);
            let gpu_nv12_active =
                backend_kind == "nvenc_direct" || enc_dbg.contains("uses_gpu_nv12: true");
            let sent = stats.wire_bytes_sent.saturating_sub(wire_start);
            let avg_kbps = (sent as f64) * 8.0 / (dur_ms / 1000.0).max(1e-6) / 1000.0;
            let audio_e2e_p50_us = if args.with_audio {
                percentile_us(&audio_enc_us, 50.0) + u64::from(stats.transport.rtt.p50_us) / 2
            } else {
                0
            };
            let rep = LiveDxgiReport {
                role: "host",
                os: env::consts::OS,
                resolution: format!("{w}x{h}"),
                mode: if mode == StreamMode::HybridAdaptive {
                    "HybridAdaptive"
                } else {
                    "SharpDesktop"
                },
                backend_kind,
                gpu_nv12_active,
                gpu_nv12_diag: enc_dbg,
                slice_count: args.slices,
                chroma_format: args.chroma.as_str(),
                bit_depth: args.bit_depth.bits(),
                hdr: args.hdr,
                duration_ms: dur_ms,
                total_ticks: args.frames,
                idle_ticks,
                active_frames,
                hybrid_frames: stats.hybrid_frames_sent.saturating_sub(hybrid_start),
                video_frames: stats.video_frames_sent.saturating_sub(video_start),
                encode_or_decode_p50_ms: percentile_ms(&enc_us, 50.0),
                metal_bind_p50_us: 0,
                metal_bind_p99_us: 0,
                rgba_prep_p50_us: 0,
                wire_bytes: sent,
                avg_kbps,
                blits,
                fec_recovered_frames: 0,
                ltr_recoveries: stats.ltr_recoveries,
                idr_fallbacks: stats.idr_fallbacks,
                cursor_moves: stats.cursor_moves_sent,
                cursor_wire_bytes,
                audio_frames: stats.audio_frames_sent,
                audio_e2e_p50_us,
                feedback_acks: stats.feedback_acks_received,
                saved_png: None,
            };
            println!("{}", serde_json::to_string_pretty(&rep).unwrap());
            let _ = cap.stop();
            sender.shutdown();
        }
        Role::Client => {
            let mut dec_cfg = DecodeConfig::low_latency(width, height, args.codec);
            dec_cfg.chroma_format = args.chroma;
            dec_cfg.bit_depth = args.bit_depth;
            dec_cfg.hdr = args.hdr;
            dec_cfg.output_format = if args.bit_depth == HwBitDepth::Bit10 || args.hdr {
                PixelFormat::P010
            } else {
                PixelFormat::Nv12
            };
            let hw_dec = create_hardware_decoder(dec_cfg).ok();
            let mode = if hw_dec.is_some() {
                StreamMode::HybridAdaptive
            } else {
                StreamMode::SharpDesktop
            };
            let mut r_cfg = ReceiverConfig::new(width, height, fps, mode);
            r_cfg.compositor_pixel_format = HybridPixelFormat::Bgra8;
            r_cfg.max_symbol_bytes = args.mtu;
            r_cfg.reassembler_slots = 64;
            r_cfg.pool_capacity = 4096;

            let mut receiver = UspReceiver::bind_udp(r_cfg, &creds, args.bind, args.peer, hw_dec)
                .expect("bind live client");

            let metal_presenter = OptionalMetalPresenter::new();

            let mut rgba_buf = vec![0u8; (width as usize) * (height as usize) * 4];
            let mut active_frames = 0_usize;
            let mut dec_us = Vec::new();
            let mut metal_bind_us = Vec::new();
            let mut rgba_prep_us = Vec::new();
            let mut cursor_moves = 0_u64;
            let mut cursor_wire_bytes = 0_u64;
            let mut audio_frames = 0_u64;
            let mut first_received: Option<Instant> = None;
            let mut saved = None;
            let overall = Instant::now() + Duration::from_secs(20);
            while Instant::now() < overall {
                let wait = if first_received.is_some() {
                    Duration::from_millis(1500)
                } else {
                    Duration::from_secs(15)
                };
                match receiver.poll_frame(wait) {
                    Ok(Some(ReceivedFrame::Desktop { .. })) => {
                        first_received.get_or_insert_with(Instant::now);
                        active_frames += 1;
                        if saved.is_none()
                            && let Some(ref path) = args.save_png
                            && let Some(comp) = receiver.compositor()
                        {
                            let bgra = comp.framebuffer();
                            let mut rgba = Vec::with_capacity(bgra.len());
                            for &[b, g, r, a] in bgra.as_chunks::<4>().0 {
                                rgba.extend_from_slice(&[r, g, b, a]);
                            }
                            if let Ok(png) =
                                unbezel_platform::capture::encode_rgba_png(width, height, &rgba)
                                && std::fs::write(path, png).is_ok()
                            {
                                saved = Some(path.clone());
                            }
                        }
                    }
                    Ok(Some(ReceivedFrame::Video { decoded, .. })) => {
                        first_received.get_or_insert_with(Instant::now);
                        active_frames += 1;
                        dec_us.push(decoded.decode_latency_us);
                        if let Some(bind_us) =
                            metal_presenter.present_latency_us(decoded.surface.as_ref())
                        {
                            metal_bind_us.push(bind_us);
                        }
                        let needed = (decoded.width as usize) * (decoded.height as usize) * 4;
                        if rgba_buf.len() != needed {
                            rgba_buf.resize(needed, 0);
                        }
                        let prep_t0 = Instant::now();
                        if decoded.surface.read_rgba_into(&mut rgba_buf).is_ok() {
                            rgba_prep_us
                                .push(u64::try_from(prep_t0.elapsed().as_micros()).unwrap_or(0));
                            if saved.is_none()
                                && let Some(ref path) = args.save_png
                                && let Ok(png) = unbezel_platform::capture::encode_rgba_png(
                                    decoded.width,
                                    decoded.height,
                                    &rgba_buf,
                                )
                                && std::fs::write(path, png).is_ok()
                            {
                                saved = Some(path.clone());
                            }
                        }
                    }
                    Ok(Some(ReceivedFrame::Cursor { shape, .. })) => {
                        if let Some(s) = shape {
                            cursor_wire_bytes +=
                                (unbezel_stream::CURSOR_SHAPE_HDR_LEN + s.pixels.len()) as u64;
                        } else {
                            cursor_moves += 1;
                            cursor_wire_bytes += unbezel_stream::CURSOR_MOVE_LEN as u64;
                        }
                    }
                    Ok(Some(ReceivedFrame::Audio { .. })) => {
                        audio_frames += 1;
                    }
                    Err(_) => {}
                    Ok(None) => break,
                }
            }
            let dur_ms = first_received.map_or(0.0, |s| s.elapsed().as_secs_f64() * 1000.0);
            let stats = receiver.stats();
            let dec_dbg = receiver.video_decoder_debug().unwrap_or_default();
            let backend_kind = detect_decoder_backend_kind(&dec_dbg);
            let rep = LiveDxgiReport {
                role: "client",
                os: env::consts::OS,
                resolution: format!("{width}x{height}"),
                mode: if mode == StreamMode::HybridAdaptive {
                    "HybridAdaptive"
                } else {
                    "SharpDesktop"
                },
                backend_kind,
                gpu_nv12_active: dec_dbg.contains("uses_gpu_vp: true"),
                gpu_nv12_diag: dec_dbg,
                slice_count: args.slices,
                chroma_format: args.chroma.as_str(),
                bit_depth: args.bit_depth.bits(),
                hdr: args.hdr,
                duration_ms: dur_ms,
                total_ticks: args.frames,
                idle_ticks: 0,
                active_frames,
                hybrid_frames: stats.hybrid_frames_applied,
                video_frames: stats.video_frames_decoded,
                encode_or_decode_p50_ms: percentile_ms(&dec_us, 50.0),
                metal_bind_p50_us: percentile_us(&metal_bind_us, 50.0),
                metal_bind_p99_us: percentile_us(&metal_bind_us, 99.0),
                rgba_prep_p50_us: percentile_us(&rgba_prep_us, 50.0),
                wire_bytes: 0,
                avg_kbps: 0.0,
                blits: 0,
                fec_recovered_frames: stats.reassembler.frames_fec_recovered,
                ltr_recoveries: 0,
                idr_fallbacks: 0,
                cursor_moves,
                cursor_wire_bytes,
                audio_frames,
                audio_e2e_p50_us: stats.audio_frames_received.min(1)
                    * (stats.av_sync_skew_us.abs() as u64),
                feedback_acks: stats.feedback_acks_sent,
                saved_png: saved,
            };
            println!("{}", serde_json::to_string_pretty(&rep).unwrap());
            receiver.shutdown();
        }
    }
}

#[derive(Debug, Serialize)]
struct AudioCursorLanReport {
    role: &'static str,
    os: &'static str,
    audio_frames: u64,
    audio_wire_bytes: u64,
    audio_kbps: f64,
    audio_encode_p50_us: u64,
    audio_e2e_p50_us: u64,
    audio_plc_frames: u64,
    av_sync_skew_us: f64,
    cursor_moves: u64,
    cursor_shapes: u64,
    cursor_cache_hits: u64,
    cursor_wire_bytes: u64,
    rtt_p50_us: u64,
    rtt_p99_us: u64,
    feedback_acks: u64,
}

fn run_audio_cursor_mode(args: &CliArgs) {
    let creds = shared_creds(5);
    let count = args.frames.max(60);

    match args.role {
        Role::Host => {
            let mut s_cfg = SenderConfig::new(640, 360, 60, StreamMode::SharpDesktop);
            s_cfg.initial_mtu = args.mtu;
            s_cfg.pool_capacity = 2048;

            let mut sender =
                UspSender::bind_udp(s_cfg, &creds, args.bind, args.peer, None).expect("bind host");
            sender.set_audio_codec(AudioCodecTag::ImaAdpcm);

            let cursor_shape = build_test_cursor_shape();
            let warmup_pcm = generate_audio_pcm_5ms(0);
            // Handshake: send warmup cursor move + audio frame until Client returns FeedbackAck.
            let deadline = Instant::now() + Duration::from_secs(20);
            let mut synced = false;
            while Instant::now() < deadline {
                let _ = sender.send_cursor_move(0, 0, true, 0, monotonic_now_us() as u32);
                let _ = sender.send_audio_frame(
                    &warmup_pcm,
                    2,
                    AUDIO_SAMPLE_RATE_HZ,
                    monotonic_now_us() as u32,
                );
                let wait_end = Instant::now() + Duration::from_millis(200);
                while Instant::now() < wait_end {
                    let _ = sender.poll_feedback();
                    if sender.stats().feedback_acks_received > 0 {
                        synced = true;
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(2));
                }
                if synced {
                    break;
                }
            }
            assert!(
                synced,
                "timed out waiting for audio-cursor client FeedbackAck"
            );
            std::thread::sleep(Duration::from_millis(30));
            let _ = sender.poll_feedback();

            // Upload shape twice: first is a miss, second proves sender LRU cache hit (0 wire bytes).
            let mut cursor_wire_bytes = 0_u64;
            let s1 = sender
                .send_cursor_shape(&cursor_shape, monotonic_now_us() as u32)
                .expect("send cursor shape 1");
            cursor_wire_bytes += s1.wire_bytes as u64;
            let s2 = sender
                .send_cursor_shape(&cursor_shape, monotonic_now_us() as u32)
                .expect("send cursor shape 2");
            assert!(s2.cache_hit && s2.wire_bytes == 0);

            let mut audio_enc_us = Vec::with_capacity(count);
            let mut rtt_us = Vec::with_capacity(count);
            let mut audio_wire_bytes = 0_u64;
            let audio_sent_before = sender.stats().audio_frames_sent;
            let cursor_moves_before = sender.stats().cursor_moves_sent;
            let wall_t0 = Instant::now();
            let audio_period = Duration::from_millis(5);

            for idx in 0..count {
                let target_t = wall_t0 + audio_period * (idx as u32);
                while Instant::now() < target_t {
                    let _ = sender.poll_feedback();
                    std::thread::sleep(Duration::from_micros(200));
                }
                let acks_before = sender.stats().feedback_acks_received;
                let t0 = Instant::now();
                let pcm = generate_audio_pcm_5ms(idx + 1);
                let arep = sender
                    .send_audio_frame(&pcm, 2, AUDIO_SAMPLE_RATE_HZ, monotonic_now_us() as u32)
                    .expect("send audio frame");
                audio_enc_us.push(arep.encode_us);
                audio_wire_bytes += arep.wire_bytes as u64;

                let cx = cursor_coord(100 + idx * 4, 1920);
                let cy = cursor_coord(80 + idx * 2, 1080);
                let mrep = sender
                    .send_cursor_move(
                        cx,
                        cy,
                        true,
                        cursor_shape.shape_id,
                        monotonic_now_us() as u32,
                    )
                    .expect("send cursor move");
                cursor_wire_bytes += mrep.wire_bytes as u64;

                let ack_wait = Instant::now() + Duration::from_millis(4);
                while Instant::now() < ack_wait {
                    let _ = sender.poll_feedback();
                    if sender.stats().feedback_acks_received > acks_before {
                        rtt_us.push(u64::try_from(t0.elapsed().as_micros()).unwrap_or(0));
                        break;
                    }
                    std::thread::yield_now();
                }
            }
            let elapsed_s = wall_t0.elapsed().as_secs_f64().max(1e-6);
            std::thread::sleep(Duration::from_millis(80));
            let _ = sender.poll_feedback();
            let stats = sender.stats();
            let rtt_p50_us = if stats.transport.rtt.sample_count > 0 {
                u64::from(stats.transport.rtt.p50_us)
            } else {
                percentile_us(&rtt_us, 50.0)
            };
            let rtt_p99_us = if stats.transport.rtt.sample_count > 0 {
                u64::from(stats.transport.rtt.p99_us)
            } else {
                percentile_us(&rtt_us, 99.0)
            };
            let audio_encode_p50_us = percentile_us(&audio_enc_us, 50.0);
            let rep = AudioCursorLanReport {
                role: "host",
                os: env::consts::OS,
                audio_frames: stats.audio_frames_sent.saturating_sub(audio_sent_before),
                audio_wire_bytes,
                audio_kbps: (audio_wire_bytes as f64) * 8.0 / elapsed_s / 1000.0,
                audio_encode_p50_us,
                audio_e2e_p50_us: audio_encode_p50_us + (rtt_p50_us / 2),
                audio_plc_frames: 0,
                av_sync_skew_us: 0.0,
                cursor_moves: stats.cursor_moves_sent.saturating_sub(cursor_moves_before),
                cursor_shapes: stats.cursor_shapes_sent,
                cursor_cache_hits: stats.cursor_cache_hits,
                cursor_wire_bytes,
                rtt_p50_us,
                rtt_p99_us,
                feedback_acks: stats.feedback_acks_received,
            };
            println!("{}", serde_json::to_string_pretty(&rep).unwrap());
            sender.shutdown();
        }
        Role::Client => {
            let mut r_cfg = ReceiverConfig::new(640, 360, 60, StreamMode::SharpDesktop);
            r_cfg.max_symbol_bytes = args.mtu;
            r_cfg.feedback_interval = Duration::from_millis(2);
            r_cfg.pool_capacity = 2048;

            let mut receiver = UspReceiver::bind_udp(r_cfg, &creds, args.bind, args.peer, None)
                .expect("bind audio-cursor client");

            let mut audio_frames = 0_u64;
            let mut cursor_moves = 0_u64;
            let mut cursor_shapes = 0_u64;
            let mut cursor_wire_bytes = 0_u64;
            let mut first_rx: Option<Instant> = None;
            let deadline = Instant::now() + Duration::from_secs(20);
            while Instant::now() < deadline {
                let wait = if first_rx.is_some() {
                    Duration::from_millis(600)
                } else {
                    Duration::from_secs(15)
                };
                match receiver.poll_frame(wait) {
                    Ok(Some(ReceivedFrame::Audio { .. })) => {
                        first_rx.get_or_insert_with(Instant::now);
                        audio_frames += 1;
                    }
                    Ok(Some(ReceivedFrame::Cursor { shape, .. })) => {
                        first_rx.get_or_insert_with(Instant::now);
                        if let Some(s) = shape {
                            cursor_shapes += 1;
                            cursor_wire_bytes +=
                                (unbezel_stream::CURSOR_SHAPE_HDR_LEN + s.pixels.len()) as u64;
                        } else {
                            cursor_moves += 1;
                            cursor_wire_bytes += unbezel_stream::CURSOR_MOVE_LEN as u64;
                        }
                    }
                    Ok(Some(_)) | Err(_) => {}
                    Ok(None) => break,
                }
            }
            let stats = receiver.stats();
            let rep = AudioCursorLanReport {
                role: "client",
                os: env::consts::OS,
                audio_frames,
                audio_wire_bytes: 0,
                audio_kbps: 0.0,
                audio_encode_p50_us: 0,
                audio_e2e_p50_us: 0,
                audio_plc_frames: stats.audio_plc_frames,
                av_sync_skew_us: stats.av_sync_skew_us,
                cursor_moves,
                cursor_shapes,
                cursor_cache_hits: receiver.cursor_cache().hits(),
                cursor_wire_bytes,
                rtt_p50_us: u64::from(stats.transport.rtt.p50_us),
                rtt_p99_us: u64::from(stats.transport.rtt.p99_us),
                feedback_acks: stats.feedback_acks_sent,
            };
            println!("{}", serde_json::to_string_pretty(&rep).unwrap());
            receiver.shutdown();
        }
    }
}

fn main() {
    let args = parse_args();
    match args.mode {
        BenchMode::Rtt => run_rtt_mode(&args),
        BenchMode::DesktopHybrid => run_desktop_hybrid_mode(&args),
        BenchMode::VideoHw => run_video_hw_mode(&args),
        BenchMode::LiveDxgiHybrid => run_live_dxgi_hybrid_mode(&args),
        BenchMode::AudioCursor => run_audio_cursor_mode(&args),
    }
}
