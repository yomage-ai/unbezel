//! End-to-end integration and benchmark suite for `unbezel-stream` (USP v1):
//!
//! 1. **End-to-End Desktop Hybrid over Encrypted Loopback UDP** (`StreamMode::SharpDesktop` /
//!    `HybridAdaptive`): Synthetic 1080p IDE static + scroll + typing -> `HybridEncoder` ->
//!    16B USP packets -> `MediaCipher` AES-128-GCM UDP -> `FrameRingReassembler` + FEC ->
//!    `Compositor`, verifying 0 pixel errors, 0-byte idle, `>= 100x` bandwidth reduction, and
//!    sub-millisecond end-to-end latency.
//! 2. **End-to-End Real macOS Hardware `VideoToolbox` over Encrypted Loopback UDP**
//!    (`#[cfg(target_os = "macos")]`): 1080p60 NV12 zero-copy `IOSurface` ->
//!    `MacVideoToolboxEncoder` (HEVC) -> USP packetization + Cauchy RS FEC -> AES-128-GCM UDP ->
//!    `FrameRingReassembler` -> `MacVideoToolboxDecoder` -> zero-copy `IOSurface`, measuring real
//!    total Capture/Encode -> Wire -> Decode pipeline p50/p99 ms.
//! 3. **Cross-Platform Multi-Slice Video + 0-RTT Negotiation + `VSync` PLL over Encrypted UDP**.
//! 4. **End-to-End Loss Resilience**: In-process `ChaosTransport` dropping real encrypted USP
//!    packets over live loopback UDP, verifying 0-RTT Cauchy RS FEC recovery, autonomous
//!    `FeedbackAck`-driven adaptive FEC ramp, and clean unrecoverable burst recovery with 0 crashes.

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

static E2E_BENCH_LOCK: Mutex<()> = Mutex::new(());

use unbezel_stream::{
    ChaosDropConfig, ChaosTransport, CipherSuite, HybridPixelFormat, MediaDatagramTransport,
    ReceivedFrame, ReceiverConfig, SenderConfig, SessionCredentials, StreamCapabilities,
    StreamMode, UspReceiver, UspSender, VideoCodec, build_stream_offer, negotiate_stream_accept,
};
use unbezel_stream_hw::{
    DecodeConfig, EncodeConfig, HardwareVideoDecoder, HardwareVideoEncoder, SyntheticCaptureSource,
    SyntheticVideoDecoder, SyntheticVideoEncoder, VideoCaptureSource, monotonic_now_us,
};
use unbezel_stream_hybrid::workload::{BASELINE_VIDEO_BPS, DesktopScene};
use unbezel_stream_transport::{
    LAN_JUMBO_MTU_BYTES, MtuConfig, SessionRole, UdpMediaTransport, UdpTransportConfig,
};

fn loopback_ephemeral() -> SocketAddr {
    SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0)
}

fn test_credentials(seed: u8) -> SessionCredentials {
    let exporter_secret = [seed.wrapping_mul(37).wrapping_add(11); 32];
    let session_id = [seed.wrapping_mul(13).wrapping_add(5); 16];
    SessionCredentials::new(exporter_secret, session_id, 0)
        .expect("valid credentials")
        .with_cipher_suite(CipherSuite::Aes128Gcm)
}

fn percentile_ms(samples_us: &[u64], pct: f64) -> f64 {
    assert!(!samples_us.is_empty());
    let mut sorted = samples_us.to_vec();
    sorted.sort_unstable();
    let max_idx = sorted.len() - 1;
    let idx = ((max_idx as f64) * pct / 100.0).round() as usize;
    sorted[idx.min(max_idx)] as f64 / 1000.0
}

fn count_pixel_errors(expected: &[u8], actual: &[u8]) -> usize {
    assert_eq!(expected.len(), actual.len());
    expected
        .as_chunks::<4>()
        .0
        .iter()
        .zip(actual.as_chunks::<4>().0.iter())
        .filter(|(a, b)| a != b)
        .count()
}

fn bind_loopback_pair(
    sender_cfg: &SenderConfig,
    recv_cfg: &ReceiverConfig,
    creds: &SessionCredentials,
    encoder: Option<Box<dyn HardwareVideoEncoder>>,
    decoder: Option<Box<dyn HardwareVideoDecoder>>,
) -> (UspSender, UspReceiver) {
    let placeholder = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 9);
    let sender = UspSender::bind_udp(
        *sender_cfg,
        creds,
        loopback_ephemeral(),
        placeholder,
        encoder,
    )
    .expect("bind UspSender UDP");
    let sender_addr = sender.local_addr().expect("sender local addr");

    // Exercise RFC §6 0-RTT QUIC control-plane offer/accept validation alongside UDP bind.
    let offer = build_stream_offer(sender_cfg, creds, sender_addr.port(), None)
        .expect("build valid StreamOffer");
    let receiver =
        UspReceiver::bind_udp(*recv_cfg, creds, loopback_ephemeral(), sender_addr, decoder)
            .expect("bind UspReceiver UDP");
    let recv_addr = receiver.local_addr().expect("receiver local addr");

    let accept = negotiate_stream_accept(
        &offer,
        &StreamCapabilities::desktop_default(),
        recv_addr.port(),
    );
    assert!(accept.accepted, "StreamAccept must accept valid offer");
    accept.validate().expect("StreamAccept must validate");

    sender.set_peer_addr(recv_addr);
    (sender, receiver)
}

#[allow(clippy::too_many_lines)]
#[test]
fn e2e_desktop_hybrid_encrypted_loopback_udp() {
    let _guard = E2E_BENCH_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let width = 1920u32;
    let height = 1080u32;
    let fps = 60u32;
    let creds = test_credentials(1);

    let mut sender_cfg = SenderConfig::new(width, height, fps, StreamMode::SharpDesktop);
    sender_cfg.hybrid_pixel_format = HybridPixelFormat::Bgra8;
    sender_cfg.initial_mtu = 1452;

    let mut recv_cfg = ReceiverConfig::new(width, height, fps, StreamMode::SharpDesktop);
    recv_cfg.compositor_pixel_format = HybridPixelFormat::Bgra8;

    let (mut sender, mut receiver) = bind_loopback_pair(&sender_cfg, &recv_cfg, &creds, None, None);
    let mut scene = DesktopScene::new(width, height, HybridPixelFormat::Bgra8);

    // 1. Initial 1080p keyframe -> 0 pixel errors over AES-128-GCM loopback UDP.
    scene.render_ide(0, 0, false, None, None);
    let init_rep = sender
        .send_desktop_frame(scene.view(), &[], monotonic_now_us() as u32)
        .expect("send initial desktop keyframe");
    assert!(!init_rep.is_idle);
    assert!(init_rep.wire_bytes > 0);
    let init_rx = receiver
        .poll_frame(Duration::from_secs(2))
        .expect("recv initial frame")
        .expect("initial desktop frame must arrive");
    assert!(matches!(init_rx, ReceivedFrame::Desktop { .. }));
    assert_eq!(
        count_pixel_errors(scene.pixels(), receiver.compositor().unwrap().framebuffer()),
        0,
        "initial 1080p keyframe must be bit-exact (0 pixel errors)"
    );

    // 2. Static IDE idle (20 frames) -> STRICT 0 wire bytes!
    let wire_before_idle = sender.stats().wire_bytes_sent;
    for _ in 0..20 {
        let rep = sender
            .send_desktop_frame(scene.view(), &[], monotonic_now_us() as u32)
            .expect("send static frame");
        assert!(rep.is_idle, "static desktop frame must be Idle");
        assert_eq!(rep.wire_bytes, 0, "static idle must transmit 0 bytes");
        assert_eq!(rep.packets_sent, 0);
    }
    assert_eq!(sender.stats().wire_bytes_sent, wire_before_idle);
    assert_eq!(sender.stats().idle_frames, 20);

    // 3. Smooth IDE vertical scroll (60 frames @ 4 px/frame = 240 px/s @ 60fps).
    let scroll_frames = 60usize;
    let mut scroll_wire_bytes = 0usize;
    let mut scroll_e2e_us = Vec::with_capacity(scroll_frames);
    let mut scroll_pixel_errors = 0usize;
    let mut total_blits = 0usize;

    for i in 1..=scroll_frames {
        let scroll_y = (i as u32) * 4;
        scene.render_ide(scroll_y, 0, false, None, None);
        let t0 = Instant::now();
        let rep = sender
            .send_desktop_frame(scene.view(), &[], monotonic_now_us() as u32)
            .expect("send scroll frame");
        assert!(!rep.is_idle);
        scroll_wire_bytes += rep.wire_bytes;
        total_blits += rep.blit_count;

        let rx = receiver
            .poll_frame(Duration::from_secs(2))
            .expect("poll scroll frame")
            .expect("scroll desktop frame must arrive");
        scroll_e2e_us.push(u64::try_from(t0.elapsed().as_micros()).unwrap_or(u64::MAX));
        assert!(matches!(rx, ReceivedFrame::Desktop { .. }));
        scroll_pixel_errors +=
            count_pixel_errors(scene.pixels(), receiver.compositor().unwrap().framebuffer());
    }

    // Return viewport cleanly to scroll_y = 0 before measuring typing + caret + popup.
    scene.render_ide(0, 0, true, None, None);
    sender
        .send_desktop_frame(scene.view(), &[], monotonic_now_us() as u32)
        .expect("reset scroll_y = 0");
    let _ = receiver
        .poll_frame(Duration::from_secs(2))
        .expect("recv scroll_y = 0 reset")
        .expect("reset frame must arrive");

    // 4. Realistic typing (~20 chars/s) + blinking caret + autocomplete popup (60 frames @ 60fps).
    let typing_frames = 60usize;
    let mut typing_wire_bytes = 0usize;
    let mut typing_idle_frames = 0usize;
    let mut typing_e2e_us = Vec::with_capacity(typing_frames);
    let mut typing_pixel_errors = 0usize;

    for i in 1..=typing_frames {
        let typed = i / 3;
        let caret = (i / 15).is_multiple_of(2);
        let popup = if i >= 24 {
            Some((i - 24) / 10 % 5)
        } else {
            None
        };
        scene.render_ide(0, typed, caret, popup, None);
        let t0 = Instant::now();
        let rep = sender
            .send_desktop_frame(scene.view(), &[], monotonic_now_us() as u32)
            .expect("send typing frame");
        typing_wire_bytes += rep.wire_bytes;
        if rep.is_idle {
            typing_idle_frames += 1;
            typing_e2e_us.push(u64::try_from(t0.elapsed().as_micros()).unwrap_or(u64::MAX));
        } else {
            let rx = receiver
                .poll_frame(Duration::from_secs(2))
                .expect("poll typing frame")
                .expect("typing frame must arrive");
            typing_e2e_us.push(u64::try_from(t0.elapsed().as_micros()).unwrap_or(u64::MAX));
            assert!(matches!(rx, ReceivedFrame::Desktop { .. }));
        }
        typing_pixel_errors +=
            count_pixel_errors(scene.pixels(), receiver.compositor().unwrap().framebuffer());
    }

    // Drain final FeedbackAck packets on sender.
    std::thread::sleep(Duration::from_millis(5));
    let _ = sender.poll_feedback();

    let baseline_bytes_per_frame = (BASELINE_VIDEO_BPS as f64) / 8.0 / f64::from(fps);
    let avg_scroll_wire = (scroll_wire_bytes as f64) / (scroll_frames as f64);
    let avg_typing_wire = (typing_wire_bytes as f64) / (typing_frames as f64);
    let scroll_reduction = baseline_bytes_per_frame / avg_scroll_wire;
    let typing_reduction = baseline_bytes_per_frame / avg_typing_wire;
    let scroll_p50_ms = percentile_ms(&scroll_e2e_us, 50.0);
    let scroll_p99_ms = percentile_ms(&scroll_e2e_us, 99.0);
    let typing_p50_ms = percentile_ms(&typing_e2e_us, 50.0);

    let s_stats = sender.stats();
    let r_stats = receiver.stats();
    println!(
        "[E2E-BENCH] Desktop Hybrid 1080p60 over AES-128-GCM Loopback UDP:\n  \
         Static Idle: 20/20 frames = 0 B/frame (0 pkts)\n  \
         IDE Scroll (60f, {total_blits} BlitOps): avg={avg_scroll_wire:.1} B/f ({:.1} kbps) | \
         reduction={scroll_reduction:.1}x vs 20Mbps | E2E p50={scroll_p50_ms:.3} ms p99={scroll_p99_ms:.3} ms | \
         px_errors={scroll_pixel_errors}\n  \
         Typing+Popup (60f, {typing_idle_frames} idle): avg={avg_typing_wire:.1} B/f ({:.1} kbps) | \
         reduction={typing_reduction:.1}x vs 20Mbps | E2E p50={typing_p50_ms:.3} ms | \
         px_errors={typing_pixel_errors}\n  \
         FeedbackAck loop: rx_sent={} -> tx_recvd={} | fec_parity_pkts={}",
        avg_scroll_wire * 8.0 * f64::from(fps) / 1000.0,
        avg_typing_wire * 8.0 * f64::from(fps) / 1000.0,
        r_stats.feedback_acks_sent,
        s_stats.feedback_acks_received,
        s_stats.fec_parity_packets_sent
    );

    assert_eq!(
        scroll_pixel_errors, 0,
        "IDE scroll must have 0 pixel errors"
    );
    assert_eq!(typing_pixel_errors, 0, "typing must have 0 pixel errors");
    assert!(
        total_blits >= scroll_frames / 2,
        "expected BlitOp scroll ops"
    );
    assert!(
        scroll_reduction >= 100.0,
        "expected >= 100x scroll bandwidth reduction over encrypted UDP, got {scroll_reduction:.1}x"
    );
    assert!(
        typing_reduction >= 100.0,
        "expected >= 100x typing bandwidth reduction over encrypted UDP, got {typing_reduction:.1}x"
    );
    assert!(r_stats.feedback_acks_sent > 0);
    assert!(s_stats.feedback_acks_received > 0);

    #[cfg(not(debug_assertions))]
    {
        assert!(
            scroll_p50_ms < 1.0,
            "expected sub-millisecond E2E hybrid scroll p50 in release, got {scroll_p50_ms:.3} ms"
        );
        assert!(
            typing_p50_ms < 1.0,
            "expected sub-millisecond E2E typing p50 in release, got {typing_p50_ms:.3} ms"
        );
    }

    sender.shutdown();
    receiver.shutdown();
}

#[test]
fn e2e_synthetic_multi_slice_video_and_vsync_pll_over_encrypted_udp() {
    let _guard = E2E_BENCH_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let width = 640u32;
    let height = 360u32;
    let fps = 60u32;
    let creds = test_credentials(2);

    let mut enc_cfg = EncodeConfig::low_latency(width, height, fps, VideoCodec::Hevc);
    enc_cfg.slice_count = 4;
    let encoder = SyntheticVideoEncoder::new(enc_cfg).expect("synthetic encoder");
    let decoder =
        SyntheticVideoDecoder::new(DecodeConfig::low_latency(width, height, VideoCodec::Hevc))
            .expect("synthetic decoder");

    let mut sender_cfg = SenderConfig::new(width, height, fps, StreamMode::UltraLowLatencyVideo);
    sender_cfg.initial_mtu = 8952;
    sender_cfg.min_fec_parity_m = 2;
    sender_cfg.enable_pacer = true;

    let mut recv_cfg = ReceiverConfig::new(width, height, fps, StreamMode::UltraLowLatencyVideo);
    recv_cfg.max_symbol_bytes = 8952;

    let (mut sender, mut receiver) = bind_loopback_pair(
        &sender_cfg,
        &recv_cfg,
        &creds,
        Some(Box::new(encoder)),
        Some(Box::new(decoder)),
    );

    let mut capture =
        SyntheticCaptureSource::with_resolution(width, height, fps).expect("synthetic capture");
    capture.start().expect("start synthetic capture");

    let mut vblank_us = 1_000_000u64;
    for idx in 0..20usize {
        let captured = capture
            .next_frame(Duration::from_millis(100))
            .expect("capture synthetic frame");
        let rep = sender
            .send_captured_frame(&captured)
            .expect("send video frame");
        assert!(rep.packets_sent >= 4, "expected 4-slice packetization");
        assert_eq!(rep.parity_packets_sent, 2);

        let rx = receiver
            .poll_frame(Duration::from_secs(2))
            .expect("poll decoded video frame")
            .expect("video frame must arrive");
        let ReceivedFrame::Video { decoded, .. } = rx else {
            panic!("expected Video frame");
        };
        assert_eq!(decoded.width, width);
        assert_eq!(decoded.height, height);
        assert_eq!(
            captured.surface.read_bgra().unwrap(),
            decoded.surface.read_bgra().unwrap(),
            "4-slice synthetic video frame {idx} must roundtrip bit-exact over AES-128-GCM UDP"
        );

        // Drive receiver -> sender ControlSync::VsyncPhase closed loop.
        vblank_us += 16_667;
        let _ = receiver
            .report_vblank(vblank_us - 500, vblank_us)
            .expect("send VsyncPhase");
    }

    std::thread::sleep(Duration::from_millis(5));
    let _ = sender.poll_feedback();
    let s_stats = sender.stats();
    let r_stats = receiver.stats();
    assert_eq!(r_stats.video_frames_decoded, 20);
    assert!(s_stats.feedback_acks_received > 0);
    assert!(s_stats.control_syncs_received > 0);
    assert!(r_stats.vsync_locked, "receiver VsyncPll should lock");

    capture.stop().expect("stop capture");
    sender.shutdown();
    receiver.shutdown();
}

#[test]
fn e2e_hybrid_adaptive_video_routing_settle_refinement_and_idle() {
    let _guard = E2E_BENCH_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    // 640x416 keeps uncompressed SyntheticVideoEncoder keyframes (~1.06 MB) inside the
    // 128-symbol Jumbo FEC block ceiling while comfortably hosting DesktopScene's video pane.
    let width = 640u32;
    let height = 416u32;
    let fps = 60u32;
    let creds = test_credentials(4);

    let enc_cfg = EncodeConfig::low_latency(width, height, fps, VideoCodec::Hevc);
    let encoder = SyntheticVideoEncoder::new(enc_cfg).expect("synthetic encoder");
    let decoder =
        SyntheticVideoDecoder::new(DecodeConfig::low_latency(width, height, VideoCodec::Hevc))
            .expect("synthetic decoder");

    let mut sender_cfg = SenderConfig::new(width, height, fps, StreamMode::HybridAdaptive);
    sender_cfg.initial_mtu = 8952;
    let mut recv_cfg = ReceiverConfig::new(width, height, fps, StreamMode::HybridAdaptive);
    recv_cfg.max_symbol_bytes = 8952;

    let (mut sender, mut receiver) = bind_loopback_pair(
        &sender_cfg,
        &recv_cfg,
        &creds,
        Some(Box::new(encoder)),
        Some(Box::new(decoder)),
    );

    let mut scene = DesktopScene::new(width, height, HybridPixelFormat::Bgra8);
    let mut video_frames_rx = 0usize;
    let mut settle_desktop_rx = 0usize;
    let mut idle_frames_tx = 0usize;

    // Frames 0..=15: embedded animated video plays in IDE pane -> MotionVideo routed to VideoSlice.
    // Frames 16..=22: video pauses -> 1-frame 4:4:4 SettleRefine DamageTile -> 0-byte Idle.
    for step in 0..=22u32 {
        let vf = step.min(15);
        scene.render_ide(0, 0, false, None, Some(vf));
        let rep = sender
            .send_desktop_frame(scene.view(), &[], monotonic_now_us() as u32)
            .expect("send HybridAdaptive frame");
        if rep.is_idle {
            idle_frames_tx += 1;
            continue;
        }
        // Drain all frames emitted for this step (Desktop and/or Video).
        let mut got_any = false;
        while let Some(rx) = receiver
            .poll_frame(Duration::from_millis(if got_any { 5 } else { 500 }))
            .expect("poll HybridAdaptive frame")
        {
            got_any = true;
            match rx {
                ReceivedFrame::Video { .. } => video_frames_rx += 1,
                ReceivedFrame::Desktop { tiles_applied, .. } => {
                    if step >= 16 && tiles_applied > 0 {
                        settle_desktop_rx += 1;
                    }
                }
            }
        }
        assert!(got_any, "non-idle step {step} must deliver frame");
    }

    assert!(
        video_frames_rx > 0,
        "expected MotionVideo routed to VideoSlice"
    );
    assert!(
        settle_desktop_rx >= 1,
        "expected 4:4:4 SettleRefine DamageTile after video paused"
    );
    assert!(
        idle_frames_tx >= 3,
        "expected 0-byte Idle frames after settle"
    );
    assert_eq!(
        count_pixel_errors(scene.pixels(), receiver.compositor().unwrap().framebuffer()),
        0,
        "post-settle HybridAdaptive compositor must be 100% bit-exact (0 pixel errors)"
    );

    sender.shutdown();
    receiver.shutdown();
}

#[allow(clippy::too_many_lines)]
#[test]
fn e2e_loss_resilience_fec_recovery_and_feedback_loop() {
    let _guard = E2E_BENCH_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let width = 1280u32;
    let height = 720u32;
    let fps = 60u32;
    let creds = test_credentials(3);

    // Bind live encrypted AES-128-GCM UDP transports, wrapping sender's transport in ChaosTransport.
    let placeholder = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 9);
    let tx_cipher = creds
        .derive_cipher(SessionRole::Initiator)
        .expect("tx cipher");
    let rx_cipher = creds
        .derive_cipher(SessionRole::Responder)
        .expect("rx cipher");

    let mut tx_udp_cfg = UdpTransportConfig::new(loopback_ephemeral(), placeholder);
    tx_udp_cfg.pool_capacity = 1024;
    tx_udp_cfg.pool_buf_size = LAN_JUMBO_MTU_BYTES;
    tx_udp_cfg.mtu = MtuConfig {
        initial_mtu: 1452,
        ..MtuConfig::default()
    };
    let tx_udp = Arc::new(UdpMediaTransport::bind(tx_udp_cfg, tx_cipher).expect("bind tx udp"));

    let mut rx_udp_cfg = UdpTransportConfig::new(loopback_ephemeral(), tx_udp.local_addr());
    rx_udp_cfg.pool_capacity = 1024;
    rx_udp_cfg.pool_buf_size = LAN_JUMBO_MTU_BYTES;
    let rx_udp = Arc::new(UdpMediaTransport::bind(rx_udp_cfg, rx_cipher).expect("bind rx udp"));
    tx_udp.set_peer_addr(rx_udp.local_addr());

    // Start with deterministic 2-packet periodic burst drops every 10 packets + 6% random loss.
    let chaos = Arc::new(ChaosTransport::new(
        Arc::clone(&tx_udp) as Arc<dyn MediaDatagramTransport>,
        ChaosDropConfig {
            seed: 0xC0DE_CAFE_1234_5678,
            random_loss_rate: 0.06,
            burst_period_packets: 10,
            burst_drop_len: 2,
            protect_control: true,
        },
    ));

    let mut sender_cfg = SenderConfig::new(width, height, fps, StreamMode::SharpDesktop);
    sender_cfg.initial_mtu = 1452;
    // Start with proactive M=4 to verify immediate 0-RTT Cauchy RS recovery, then verify dynamic ramp.
    sender_cfg.min_fec_parity_m = 4;

    let recv_cfg = ReceiverConfig::new(width, height, fps, StreamMode::SharpDesktop);

    let mut sender = UspSender::with_transport(
        sender_cfg,
        Arc::clone(&chaos) as Arc<dyn MediaDatagramTransport>,
        None,
        None,
    )
    .expect("create chaos sender");
    let mut receiver = UspReceiver::with_transport(
        recv_cfg,
        Arc::clone(&rx_udp) as Arc<dyn MediaDatagramTransport>,
        None,
    )
    .expect("create chaos receiver");

    let mut scene = DesktopScene::new(width, height, HybridPixelFormat::Bgra8);

    // Phase 1: Initial keyframe (clean) so receiver has exact baseline framebuffer.
    chaos.set_config(ChaosDropConfig::default());
    scene.render_ide(0, 0, true, None, None);
    sender
        .send_desktop_frame(scene.view(), &[], monotonic_now_us() as u32)
        .expect("send clean baseline");
    let _ = receiver
        .poll_frame(Duration::from_secs(2))
        .expect("poll baseline")
        .expect("baseline must arrive");
    assert_eq!(
        count_pixel_errors(scene.pixels(), receiver.compositor().unwrap().framebuffer()),
        0
    );

    // Phase 2: Multi-packet frames under real packet drops -> 0-RTT Cauchy RS FEC recovers 100%!
    // Drop 2 consecutive packets in every 10-packet window (always <= M=4 parity symbols).
    chaos.set_config(ChaosDropConfig {
        seed: 0xBEEF_0001,
        random_loss_rate: 0.0,
        burst_period_packets: 10,
        burst_drop_len: 2,
        protect_control: true,
    });

    let mut recovered_frames_verified = 0usize;
    for i in 1..=25u32 {
        // Large fast scroll + popup creates multi-packet frames so burst drops hit data symbols.
        scene.render_ide(
            i * 48,
            i as usize,
            (i % 2) == 0,
            Some((i % 5) as usize),
            None,
        );
        let rep = sender
            .send_desktop_frame(scene.view(), &[], monotonic_now_us() as u32)
            .expect("send frame under loss");
        assert!(rep.parity_packets_sent >= 4);

        let rx = receiver
            .poll_frame(Duration::from_secs(2))
            .expect("poll frame under loss")
            .expect("0-RTT FEC must recover dropped packets cleanly");
        if let ReceivedFrame::Desktop { .. } = rx {
            assert_eq!(
                count_pixel_errors(scene.pixels(), receiver.compositor().unwrap().framebuffer()),
                0,
                "FEC-recovered frame {i} must be 100% bit-exact"
            );
            recovered_frames_verified += 1;
        }
        let _ = sender.poll_feedback();
    }

    let c_stats_mid = chaos.stats();
    let r_stats_mid = receiver.stats();
    let s_stats_mid = sender.stats();
    assert!(
        c_stats_mid.total_dropped > 0,
        "ChaosTransport must actually drop packets"
    );
    assert!(
        r_stats_mid.reassembler.frames_fec_recovered > 0
            && r_stats_mid.reassembler.symbols_fec_recovered > 0,
        "expected 0-RTT Cauchy RS FEC recovery, stats={:?}",
        r_stats_mid.reassembler
    );
    assert!(
        s_stats_mid.feedback_acks_received > 0,
        "sender must receive continuous FeedbackAck packets"
    );
    assert!(
        s_stats_mid.cc.loss_rate > 0.0,
        "sender UspCc loss tracker must observe real packet drops via FeedbackAck SACK"
    );
    assert!(
        sender.cc().recommend_fec(16).parity_m > 0,
        "sender UspCc must autonomously recommend dynamic Cauchy FEC parity_m > 0 on loss"
    );

    // Phase 3: Severe blackout exceeding parity_m -> clean recovery after link restores (0 crashes).
    chaos.set_config(ChaosDropConfig {
        seed: 0xDEAD_0002,
        random_loss_rate: 1.0,
        burst_period_packets: 0,
        burst_drop_len: 0,
        protect_control: true,
    });
    for i in 26..=30u32 {
        scene.render_ide(i * 48, i as usize, true, None, None);
        let _ = sender
            .send_desktop_frame(scene.view(), &[], monotonic_now_us() as u32)
            .expect("send during blackout must not panic");
    }

    // Restore clean link and trigger a fresh keyframe reset; verify instant recovery with 0 crashes!
    chaos.set_config(ChaosDropConfig::default());
    sender.request_keyframe();
    scene.render_ide(31 * 48, 31, true, None, None);
    sender
        .send_desktop_frame(scene.view(), &[], monotonic_now_us() as u32)
        .expect("send post-blackout recovery keyframe");

    let mut recovered_clean = false;
    for _ in 0..8 {
        if let Some(ReceivedFrame::Desktop { .. }) = receiver
            .poll_frame(Duration::from_millis(250))
            .expect("poll post-blackout frame")
            && count_pixel_errors(scene.pixels(), receiver.compositor().unwrap().framebuffer()) == 0
        {
            recovered_clean = true;
            break;
        }
    }
    assert!(
        recovered_clean,
        "receiver must recover bit-exact framebuffer after severe blackout with 0 crashes"
    );

    let c_stats = chaos.stats();
    let r_stats = receiver.stats();
    let s_stats = sender.stats();
    println!(
        "[E2E-BENCH] Loss Resilience (ChaosTransport over AES-128-GCM UDP):\n  \
         Packets: submitted={} dropped={} forwarded={}\n  \
         0-RTT FEC: recovered_frames={} recovered_symbols={} bit_exact_verified={recovered_frames_verified}\n  \
         Feedback Loop: rx_acks={} -> tx_acks={} | sender_observed_loss={:.2}% | post_blackout_recovery=OK (0 crashes)",
        c_stats.total_submitted,
        c_stats.total_dropped,
        c_stats.total_forwarded,
        r_stats.reassembler.frames_fec_recovered,
        r_stats.reassembler.symbols_fec_recovered,
        r_stats.feedback_acks_sent,
        s_stats.feedback_acks_received,
        s_stats.cc.loss_rate * 100.0,
    );

    sender.shutdown();
    receiver.shutdown();
}

#[cfg(target_os = "macos")]
mod macos_videotoolbox_e2e {
    use super::*;
    use unbezel_stream_hw::mac::{MacSurface, MacVideoToolboxDecoder, MacVideoToolboxEncoder};
    use unbezel_stream_hw::{CapturedFrame, FrameSurface, PixelFormat as HwPixelFormat};

    fn compute_rgb_psnr_db(orig_bgra: &[u8], dec_bgra: &[u8]) -> f64 {
        assert_eq!(orig_bgra.len(), dec_bgra.len());
        let mut sq_err = 0.0f64;
        let mut channels = 0u64;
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
        if mse <= 1e-9 {
            return 99.0;
        }
        10.0 * ((255.0_f64 * 255.0_f64) / mse).log10()
    }

    fn prepare_nv12_iosurface_frames(
        width: u32,
        height: u32,
        fps: u32,
        count: usize,
    ) -> (Vec<CapturedFrame>, Vec<(usize, Vec<u8>)>) {
        let mut capture =
            SyntheticCaptureSource::with_resolution(width, height, fps).expect("synthetic source");
        capture.start().expect("start synthetic source");

        let mut frames = Vec::with_capacity(count);
        let mut refs = Vec::new();
        for idx in 0..count {
            let cpu_frame = capture
                .next_frame(Duration::from_millis(50))
                .expect("capture synthetic 1080p frame");
            let bgra = cpu_frame.surface.read_bgra().expect("read synthetic BGRA");
            let surface = Arc::new(
                MacSurface::from_bgra_as_nv12(width, height, &bgra)
                    .expect("allocate zero-copy NV12 IOSurface"),
            );
            assert!(surface.iosurface_id().is_some());
            assert!(surface.is_zero_copy_gpu());
            if matches!(idx, 0 | 29 | 59) {
                refs.push((idx, bgra));
            }
            frames.push(CapturedFrame {
                frame_id: cpu_frame.frame_id,
                capture_ts_us: cpu_frame.capture_ts_us,
                width,
                height,
                pixel_format: HwPixelFormat::Nv12,
                dirty_rects: cpu_frame.dirty_rects,
                move_rects: cpu_frame.move_rects,
                surface,
                is_idle: false,
            });
        }
        capture.stop().expect("stop synthetic source");
        (frames, refs)
    }

    #[allow(clippy::too_many_lines)]
    #[test]
    fn e2e_macos_hardware_videotoolbox_hevc_encrypted_loopback_udp() {
        let _guard = E2E_BENCH_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let width = 1920u32;
        let height = 1080u32;
        let fps = 60u32;
        let frame_count = 60usize;
        let creds = test_credentials(9);

        let (frames, ref_bgra) = prepare_nv12_iosurface_frames(width, height, fps, frame_count);

        let mut enc_cfg = EncodeConfig::low_latency(width, height, fps, VideoCodec::Hevc);
        enc_cfg.bitrate_bps = 10_000_000;
        let hw_enc = MacVideoToolboxEncoder::new(enc_cfg).expect("init MacVideoToolboxEncoder");
        let is_hw_enc = hw_enc.is_hardware_accelerated();

        let dec_cfg = DecodeConfig::low_latency(width, height, VideoCodec::Hevc);
        let hw_dec = MacVideoToolboxDecoder::new(dec_cfg).expect("init MacVideoToolboxDecoder");

        let mut sender_cfg =
            SenderConfig::new(width, height, fps, StreamMode::UltraLowLatencyVideo);
        sender_cfg.initial_mtu = 1452;
        sender_cfg.min_fec_parity_m = 2;
        sender_cfg.cc.initial_bitrate_bps = 10_000_000;
        sender_cfg.pool_capacity = 1024;

        let mut recv_cfg =
            ReceiverConfig::new(width, height, fps, StreamMode::UltraLowLatencyVideo);
        recv_cfg.max_symbol_bytes = 1500;
        recv_cfg.pool_capacity = 1024;

        let (mut sender, mut receiver) = bind_loopback_pair(
            &sender_cfg,
            &recv_cfg,
            &creds,
            Some(Box::new(hw_enc)),
            Some(Box::new(hw_dec)),
        );

        let mut total_e2e_us = Vec::with_capacity(frame_count);
        let mut enc_only_us = Vec::with_capacity(frame_count);
        let mut wire_and_dec_us = Vec::with_capacity(frame_count);
        let mut psnr_samples = Vec::new();
        let mut iosurface_hits = 0usize;
        let wall_start = Instant::now();

        for (idx, frame) in frames.iter().enumerate() {
            let t0 = Instant::now();
            let rep = sender
                .send_captured_frame(frame)
                .expect("encode + FEC + encrypt + send VideoToolbox frame");
            let after_send = Instant::now();
            assert!(rep.packets_sent > 0);
            assert!(
                rep.parity_packets_sent >= 2,
                "expected at least min_fec_parity_m=2 parity packets"
            );

            let rx = receiver
                .poll_frame(Duration::from_secs(2))
                .expect("receive + reassemble + decode VideoToolbox frame")
                .expect("VideoToolbox frame must arrive and decode");
            let t_done = Instant::now();

            let e2e = u64::try_from(t_done.duration_since(t0).as_micros()).unwrap_or(u64::MAX);
            let w_dec =
                u64::try_from(t_done.duration_since(after_send).as_micros()).unwrap_or(u64::MAX);
            total_e2e_us.push(e2e);
            enc_only_us.push(rep.encode_us);
            wire_and_dec_us.push(w_dec);

            let ReceivedFrame::Video { decoded, .. } = rx else {
                panic!("expected Video frame");
            };
            assert_eq!(decoded.width, width);
            assert_eq!(decoded.height, height);
            if decoded.surface.iosurface_id().is_some() && decoded.surface.is_zero_copy_gpu() {
                iosurface_hits += 1;
            }

            if let Some((_, ref_pixels)) = ref_bgra.iter().find(|(i, _)| *i == idx) {
                let dec_bgra = decoded
                    .surface
                    .read_bgra()
                    .expect("readback decoded IOSurface");
                let psnr = compute_rgb_psnr_db(ref_pixels, &dec_bgra);
                assert!(
                    psnr >= 26.0,
                    "VideoToolbox E2E frame {idx} PSNR {psnr:.2} dB below 26 dB"
                );
                psnr_samples.push(psnr);
            }
        }

        let wall_ms = wall_start.elapsed().as_secs_f64() * 1000.0;
        std::thread::sleep(Duration::from_millis(5));
        let _ = sender.poll_feedback();

        let s_stats = sender.stats();
        let r_stats = receiver.stats();
        let wire_mbps = (s_stats.wire_bytes_sent as f64) * 8.0
            / ((frame_count as f64) / f64::from(fps))
            / 1_000_000.0;

        // Exclude frame 0 cold VT session warmup for steady-state percentiles, and report full too.
        let steady_e2e = &total_e2e_us[1..];
        let e2e_p50 = percentile_ms(steady_e2e, 50.0);
        let e2e_p99 = percentile_ms(steady_e2e, 99.0);
        let enc_p50 = percentile_ms(&enc_only_us[1..], 50.0);
        let enc_p99 = percentile_ms(&enc_only_us[1..], 99.0);
        let wd_p50 = percentile_ms(&wire_and_dec_us[1..], 50.0);
        let wd_p99 = percentile_ms(&wire_and_dec_us[1..], 99.0);
        let psnr_min = psnr_samples.iter().copied().fold(f64::INFINITY, f64::min);
        let psnr_max = psnr_samples.iter().copied().fold(0.0_f64, f64::max);

        println!(
            "[E2E-BENCH] macOS Hardware VideoToolbox HEVC 1080p60 NV12 (IOSurface -> AES-128-GCM UDP 1452B MTU + Cauchy FEC M=2 -> IOSurface, {frame_count}f):\n  \
             wall={wall_ms:.1} ms ({:.1} fps) | hw_enc={is_hw_enc} | zero_copy_iosurface_out={iosurface_hits}/{frame_count}\n  \
             TOTAL E2E (Enc+FEC+AEAD+UDP+Reasm+Dec) steady: p50={e2e_p50:.3} ms | p99={e2e_p99:.3} ms (incl. f0: p50={:.3} ms, p99={:.3} ms)\n  \
             Breakdown: ENC p50={enc_p50:.3} ms p99={enc_p99:.3} ms | Wire+Reasm+DEC p50={wd_p50:.3} ms p99={wd_p99:.3} ms\n  \
             Wire={wire_mbps:.2} Mbps ({} pkts, {} parity) | PSNR={psnr_min:.2}..{psnr_max:.2} dB | FeedbackAck: rx={} -> tx={}",
            (frame_count as f64) * 1000.0 / wall_ms,
            percentile_ms(&total_e2e_us, 50.0),
            percentile_ms(&total_e2e_us, 99.0),
            s_stats.packets_sent,
            s_stats.fec_parity_packets_sent,
            r_stats.feedback_acks_sent,
            s_stats.feedback_acks_received
        );

        assert_eq!(r_stats.video_frames_decoded, frame_count as u64);
        assert_eq!(
            iosurface_hits, frame_count,
            "all decoded frames must be IOSurface-backed"
        );
        assert!(r_stats.feedback_acks_sent > 0);
        assert!(s_stats.feedback_acks_received > 0);

        sender.shutdown();
        receiver.shutdown();
    }
}

#[test]
fn sharp_desktop_large_frame_chunks_across_blocks_losslessly() {
    let width = 320u32;
    let height = 240u32;
    let fps = 60u32;
    let creds = test_credentials(91);

    // Constrain single FEC block to K=16 (~22.7 KB) so a full-frame high-entropy SharpDesktop
    // keyframe (~280 KB) MUST span 12+ consecutive DamageTile FEC blocks without FrameTooLarge.
    let mut r_cfg = ReceiverConfig::new(width, height, fps, StreamMode::SharpDesktop);
    r_cfg.compositor_pixel_format = HybridPixelFormat::Rgba8;
    r_cfg.max_fec_data_k = 16;
    r_cfg.reassembler_slots = 64;
    r_cfg.pool_capacity = 2048;

    let mut receiver = UspReceiver::bind_udp(
        r_cfg,
        &creds,
        loopback_ephemeral(),
        loopback_ephemeral(),
        None,
    )
    .expect("bind receiver");
    let rx_addr = receiver.local_addr().expect("rx addr");

    let mut s_cfg = SenderConfig::new(width, height, fps, StreamMode::SharpDesktop);
    s_cfg.hybrid_pixel_format = HybridPixelFormat::Rgba8;
    s_cfg.max_fec_data_k = 16;
    s_cfg.pool_capacity = 2048;

    let mut sender = UspSender::bind_udp(s_cfg, &creds, loopback_ephemeral(), rx_addr, None)
        .expect("bind sender");
    let tx_addr = sender.local_addr().expect("tx addr");
    receiver.set_peer_addr(tx_addr);

    // Deterministic high-entropy RGBA8 pattern guaranteed to produce >20 KB of lossless tiles.
    let mut pixels = vec![0u8; (width as usize) * (height as usize) * 4];
    let mut state = 0x1234_5678_9ABC_DEF0_u64;
    for chunk in pixels.as_chunks_mut::<4>().0 {
        state = state
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        chunk[0] = (state >> 56) as u8;
        chunk[1] = (state >> 48) as u8;
        chunk[2] = (state >> 40) as u8;
        chunk[3] = 255;
    }

    let view = unbezel_stream_hybrid::tile::FrameView::new(
        &pixels,
        width,
        height,
        HybridPixelFormat::Rgba8,
    )
    .expect("frame view");
    let rep = sender
        .send_desktop_frame(view, &[], 1_000)
        .expect("chunked SharpDesktop frame must succeed without FrameTooLarge");
    assert!(
        rep.payload_bytes > 4 * 1400,
        "test frame should exceed single K=4 FEC block (got {} bytes)",
        rep.payload_bytes
    );

    let received = receiver
        .poll_frame(Duration::from_secs(3))
        .expect("poll chunked desktop frame")
        .expect("expected assembled desktop frame");
    match received {
        ReceivedFrame::Desktop { tiles_applied, .. } => {
            assert!(tiles_applied > 0);
        }
        other @ ReceivedFrame::Video { .. } => panic!("expected Desktop frame, got {other:?}"),
    }
    assert_eq!(
        receiver.compositor().expect("compositor").framebuffer(),
        pixels.as_slice(),
        "multi-block chunked SharpDesktop must reconstruct pixel-identically"
    );

    sender.shutdown();
    receiver.shutdown();
}

#[derive(Debug)]
struct CompactMockVideoEncoder {
    cfg: EncodeConfig,
    next_key: bool,
}

impl HardwareVideoEncoder for CompactMockVideoEncoder {
    fn config(&self) -> &EncodeConfig {
        &self.cfg
    }
    fn is_hardware_accelerated(&self) -> bool {
        false
    }
    fn set_bitrate(&mut self, bps: u32) -> unbezel_stream_hw::HwResult<()> {
        self.cfg.bitrate_bps = bps;
        Ok(())
    }
    fn force_keyframe(&mut self) {
        self.next_key = true;
    }
    fn encode_frame(
        &mut self,
        frame: &unbezel_stream_hw::CapturedFrame,
    ) -> unbezel_stream_hw::HwResult<Vec<unbezel_stream_hw::EncodedSlice>> {
        let kf = self.next_key;
        self.next_key = false;
        Ok(vec![unbezel_stream_hw::EncodedSlice {
            frame_id: frame.frame_id,
            slice_id: 0,
            slice_count: 1,
            codec: self.cfg.codec,
            format: unbezel_stream_hw::BitstreamFormat::AnnexB,
            is_keyframe: kf,
            is_ltr: kf,
            capture_ts_us: frame.capture_ts_us,
            encode_done_ts_us: monotonic_now_us(),
            encode_latency_us: 100,
            payload: vec![0xAB; 64],
            parameter_sets: None,
        }])
    }
    fn flush(&mut self) -> unbezel_stream_hw::HwResult<Vec<unbezel_stream_hw::EncodedSlice>> {
        Ok(Vec::new())
    }
}

#[derive(Debug)]
struct CompactMockVideoDecoder {
    cfg: DecodeConfig,
}

impl HardwareVideoDecoder for CompactMockVideoDecoder {
    fn config(&self) -> &DecodeConfig {
        &self.cfg
    }
    fn is_hardware_accelerated(&self) -> bool {
        false
    }
    fn decode_slice(
        &mut self,
        slice: &unbezel_stream_hw::EncodedSlice,
    ) -> unbezel_stream_hw::HwResult<Option<unbezel_stream_hw::DecodedFrame>> {
        let bgra = vec![42u8; (self.cfg.width as usize) * (self.cfg.height as usize) * 4];
        let surface = Arc::new(unbezel_stream_hw::CpuFrameSurface::from_bgra(
            self.cfg.width,
            self.cfg.height,
            bgra,
        )?);
        Ok(Some(unbezel_stream_hw::DecodedFrame {
            frame_id: slice.frame_id,
            capture_ts_us: slice.capture_ts_us,
            decode_done_ts_us: monotonic_now_us(),
            decode_latency_us: 50,
            width: self.cfg.width,
            height: self.cfg.height,
            pixel_format: unbezel_stream_hw::PixelFormat::Bgra8,
            surface,
        }))
    }
    fn flush(&mut self) -> unbezel_stream_hw::HwResult<Vec<unbezel_stream_hw::DecodedFrame>> {
        Ok(Vec::new())
    }
}

#[test]
fn hybrid_adaptive_oversized_frame_falls_back_to_video_then_returns_to_lossless() {
    let width = 320u32;
    let height = 240u32;
    let fps = 60u32;
    let creds = test_credentials(92);

    let enc = Box::new(CompactMockVideoEncoder {
        cfg: EncodeConfig::low_latency(width, height, fps, VideoCodec::Hevc),
        next_key: true,
    });
    let dec = Box::new(CompactMockVideoDecoder {
        cfg: DecodeConfig::low_latency(width, height, VideoCodec::Hevc),
    });

    let mut r_cfg = ReceiverConfig::new(width, height, fps, StreamMode::HybridAdaptive);
    r_cfg.compositor_pixel_format = HybridPixelFormat::Bgra8;
    r_cfg.max_fec_data_k = 4;
    r_cfg.reassembler_slots = 64;
    r_cfg.pool_capacity = 2048;

    let mut receiver = UspReceiver::bind_udp(
        r_cfg,
        &creds,
        loopback_ephemeral(),
        loopback_ephemeral(),
        Some(dec),
    )
    .expect("bind receiver");
    let rx_addr = receiver.local_addr().expect("rx addr");

    let mut s_cfg = SenderConfig::new(width, height, fps, StreamMode::HybridAdaptive);
    s_cfg.hybrid_pixel_format = HybridPixelFormat::Bgra8;
    s_cfg.max_fec_data_k = 4;
    s_cfg.pool_capacity = 2048;

    let mut sender = UspSender::bind_udp(s_cfg, &creds, loopback_ephemeral(), rx_addr, Some(enc))
        .expect("bind sender");
    let tx_addr = sender.local_addr().expect("tx addr");
    receiver.set_peer_addr(tx_addr);

    // Frame 0: noisy burst whose lossless tiles exceed K=4 -> automatically routes to video track!
    let mut pixels = vec![0u8; (width as usize) * (height as usize) * 4];
    let mut state = 0xCAFE_BABE_1234_5678_u64;
    for chunk in pixels.as_chunks_mut::<4>().0 {
        state = state
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        chunk[0] = (state >> 56) as u8;
        chunk[1] = (state >> 48) as u8;
        chunk[2] = (state >> 40) as u8;
        chunk[3] = 255;
    }

    let view0 = unbezel_stream_hybrid::tile::FrameView::new(
        &pixels,
        width,
        height,
        HybridPixelFormat::Bgra8,
    )
    .expect("view0");
    let _ = sender
        .send_desktop_frame(view0, &[], 1_000)
        .expect("AutoHybrid fallback to video must succeed");
    assert_eq!(sender.stats().video_frames_sent, 1);

    let rx0 = receiver
        .poll_frame(Duration::from_secs(2))
        .expect("poll fallback video")
        .expect("expected Video frame");
    assert!(matches!(rx0, ReceivedFrame::Video { .. }));

    // Frame 1: tiny 8x8 UI edit -> cleanly returns to lossless DamageTile track!
    for y in 10..18 {
        for x in 10..18 {
            let off = (y * (width as usize) + x) * 4;
            pixels[off..off + 4].copy_from_slice(&[255, 255, 0, 255]);
        }
    }
    let view1 = unbezel_stream_hybrid::tile::FrameView::new(
        &pixels,
        width,
        height,
        HybridPixelFormat::Bgra8,
    )
    .expect("view1");
    let _ = sender
        .send_desktop_frame(view1, &[], 2_000)
        .expect("small delta should use lossless desktop track");
    assert_eq!(sender.stats().hybrid_frames_sent, 1);

    let rx1 = receiver
        .poll_frame(Duration::from_secs(2))
        .expect("poll lossless delta")
        .expect("expected Desktop frame");
    assert!(matches!(rx1, ReceivedFrame::Desktop { .. }));

    sender.shutdown();
    receiver.shutdown();
}

#[test]
fn receiver_requests_keyframe_when_decoder_awaits_parameter_sets() {
    use unbezel_stream_hw::{DecodedFrame, EncodedSlice, HwError, HwResult};

    #[derive(Debug)]
    struct WaitForKeyframeDecoder {
        cfg: DecodeConfig,
        inner: SyntheticVideoDecoder,
        has_keyframe: bool,
    }

    impl HardwareVideoDecoder for WaitForKeyframeDecoder {
        fn config(&self) -> &DecodeConfig {
            &self.cfg
        }
        fn is_hardware_accelerated(&self) -> bool {
            false
        }
        fn decode_slice(&mut self, slice: &EncodedSlice) -> HwResult<Option<DecodedFrame>> {
            if slice.is_keyframe {
                self.has_keyframe = true;
            }
            if !self.has_keyframe {
                return Err(HwError::Codec(
                    "cannot decode frame before receiving parameter sets (VPS/SPS/PPS)".into(),
                ));
            }
            self.inner.decode_slice(slice)
        }
        fn flush(&mut self) -> HwResult<Vec<DecodedFrame>> {
            self.inner.flush()
        }
    }

    let width = 160u32;
    let height = 120u32;
    let fps = 60u32;
    let creds = test_credentials(93);

    let enc = Box::new(
        SyntheticVideoEncoder::new(EncodeConfig::low_latency(width, height, fps, VideoCodec::Hevc))
            .expect("enc"),
    );
    let dec_cfg = DecodeConfig::low_latency(width, height, VideoCodec::Hevc);
    let dec = Box::new(WaitForKeyframeDecoder {
        cfg: dec_cfg.clone(),
        inner: SyntheticVideoDecoder::new(dec_cfg).expect("dec"),
        has_keyframe: false,
    });

    let mut r_cfg = ReceiverConfig::new(width, height, fps, StreamMode::UltraLowLatencyVideo);
    r_cfg.feedback_interval = Duration::from_millis(1);
    let mut receiver = UspReceiver::bind_udp(
        r_cfg,
        &creds,
        loopback_ephemeral(),
        loopback_ephemeral(),
        Some(dec),
    )
    .expect("rx");
    let rx_addr = receiver.local_addr().expect("rx addr");

    let s_cfg = SenderConfig::new(width, height, fps, StreamMode::UltraLowLatencyVideo);
    // Point sender initially at an unused port so frame 0 (initial IDR) is missed by receiver.
    let mut sender = UspSender::bind_udp(
        s_cfg,
        &creds,
        loopback_ephemeral(),
        loopback_ephemeral(),
        Some(enc),
    )
    .expect("tx");
    let tx_addr = sender.local_addr().expect("tx addr");
    receiver.set_peer_addr(tx_addr);

    let mut cap = SyntheticCaptureSource::with_resolution(width, height, fps).expect("cap");
    cap.start().expect("start");
    let f0 = cap.next_frame(Duration::from_millis(20)).expect("f0");
    let _ = sender.send_captured_frame(&f0).expect("dropped f0");

    // Now connect sender to receiver: frame 1 is a P-frame -> receiver must NOT error, must send
    // REQUEST_KEYFRAME, and sender must immediately emit an IDR that receiver decodes!
    sender.set_peer_addr(rx_addr);
    let mut decoded_ok = false;
    for _ in 0..8 {
        let f = cap.next_frame(Duration::from_millis(20)).expect("f");
        let _ = sender.send_captured_frame(&f).expect("send");
        if let Some(ReceivedFrame::Video { .. }) = receiver
            .poll_frame(Duration::from_millis(30))
            .expect("poll must recover gracefully without returning HwError::Codec")
        {
            decoded_ok = true;
            break;
        }
        let _ = sender.poll_feedback();
    }
    assert!(
        decoded_ok,
        "receiver should auto-request keyframe and lock on within a few frames"
    );

    let _ = cap.stop();
    sender.shutdown();
    receiver.shutdown();
}
