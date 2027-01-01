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
    AUDIO_SAMPLE_RATE_HZ, AUDIO_SAMPLES_2_5MS, AUDIO_SAMPLES_5MS, AudioCodecTag, CURSOR_MOVE_LEN,
    ChaosDropConfig, ChaosTransport, CipherSuite, CursorShape, DEFAULT_AV_SYNC_BUDGET_US,
    HybridPixelFormat, LinkProfile, MediaDatagramTransport, ReceivedFrame, ReceiverConfig,
    SenderConfig, SessionCredentials, StreamCapabilities, StreamMode, UspReceiver, UspSender,
    VideoCodec, build_stream_offer, negotiate_stream_accept,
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

// Both endpoints share a test thread. A blocking receive can sleep through
// the NACK window on Windows, leaving the sender unable to service feedback.
fn try_poll_desktop(
    sender: &mut UspSender,
    receiver: &mut UspReceiver,
    report: unbezel_stream::SendFrameReport,
    timeout: Duration,
) -> Option<ReceivedFrame> {
    let deadline = Instant::now() + timeout;
    loop {
        let frame = receiver.poll_frame(Duration::ZERO).expect("poll desktop");
        sender.poll_feedback().expect("process feedback");
        if let Some(frame) = frame {
            assert!(
                matches!(frame, ReceivedFrame::Desktop { frame_id, .. }
                if Some(frame_id) == report.frame_id),
                "unexpected frame {frame:?}, sent {report:?}"
            );
            return Some(frame);
        }
        if Instant::now() >= deadline {
            return None;
        }
        std::thread::yield_now();
    }
}

fn poll_desktop(
    sender: &mut UspSender,
    receiver: &mut UspReceiver,
    report: unbezel_stream::SendFrameReport,
    batch: usize,
) -> ReceivedFrame {
    try_poll_desktop(sender, receiver, report, Duration::from_secs(2)).unwrap_or_else(|| {
        panic!(
            "batch={batch} sent={report:?} nacks={} retransmits={} tx_queue={} tx_pool={:?} rx_pool={:?} tx={:?} rx={:?}",
            receiver.nack_requests_sent(),
            sender.nack_retransmits_sent(),
            sender.transport().tx_queue_len(),
            sender.transport().pool().stats(),
            receiver.transport().pool().stats(),
            sender.stats(),
            receiver.stats(),
        )
    })
}

fn is_os_loopback_single_packet_drop(
    sender: &UspSender,
    receiver: &UspReceiver,
    report: &unbezel_stream::SendFrameReport,
) -> bool {
    let tx_tel = sender.stats().transport;
    let rx_tel = receiver.stats().transport;
    report.packets_sent == 1
        && sender.transport().tx_queue_len() == 0
        && receiver.nack_requests_sent() == 0
        && tx_tel.tx_errors == 0
        && tx_tel.tx_queue_drops == 0
        && rx_tel.rx_queue_drops == 0
        && rx_tel.rx_decrypt_failures == 0
        && rx_tel.rx_replay_drops == 0
        && tx_tel.tx_packets > rx_tel.rx_packets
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
            let rx = poll_desktop(&mut sender, &mut receiver, rep, i);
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
        assert!(
            rep.parity_packets_sent >= 2,
            "expected at least min_fec_parity_m=2 parity packets, got {}",
            rep.parity_packets_sent
        );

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

    let fb_deadline = Instant::now() + Duration::from_millis(500);
    while Instant::now() < fb_deadline {
        let _ = sender.poll_feedback();
        let st = sender.stats();
        if st.feedback_acks_received > 0 && st.control_syncs_received > 0 {
            break;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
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
                ReceivedFrame::Audio { .. } | ReceivedFrame::Cursor { .. } => {}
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

    #[test]
    fn e2e_macos_ultrawide_3440x1440_hevc_idr_multi_block_over_1452b_mtu() {
        let _guard = E2E_BENCH_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let width = 3440u32;
        let height = 1440u32;
        let fps = 60u32;
        let creds = test_credentials(94);

        let (frames, ref_bgra) = prepare_nv12_iosurface_frames(width, height, fps, 6);

        let mut enc_cfg = EncodeConfig::low_latency(width, height, fps, VideoCodec::Hevc);
        enc_cfg.bitrate_bps = 25_000_000;
        let hw_enc = MacVideoToolboxEncoder::new(enc_cfg).expect("init 3440x1440 VT encoder");
        let dec_cfg = DecodeConfig::low_latency(width, height, VideoCodec::Hevc);
        let hw_dec = MacVideoToolboxDecoder::new(dec_cfg).expect("init 3440x1440 VT decoder");

        // Cap FEC block at K=32 (~45 KB) on 1452B MTU so a real Apple Silicon 3440x1440 HEVC IDR
        // is guaranteed to span multiple VideoSlice FEC blocks and prove ZERO FrameTooLarge!
        let mut sender_cfg =
            SenderConfig::new(width, height, fps, StreamMode::UltraLowLatencyVideo);
        sender_cfg.initial_mtu = 1452;
        sender_cfg.max_fec_data_k = 32;
        sender_cfg.min_fec_parity_m = 2;
        sender_cfg.cc.initial_bitrate_bps = 25_000_000;
        sender_cfg.pool_capacity = 2048;

        let mut recv_cfg =
            ReceiverConfig::new(width, height, fps, StreamMode::UltraLowLatencyVideo);
        recv_cfg.max_symbol_bytes = 1500;
        recv_cfg.max_fec_data_k = 32;
        recv_cfg.reassembler_slots = 32;
        recv_cfg.pool_capacity = 2048;

        let (mut sender, mut receiver) = bind_loopback_pair(
            &sender_cfg,
            &recv_cfg,
            &creds,
            Some(Box::new(hw_enc)),
            Some(Box::new(hw_dec)),
        );

        let mut multi_block_seen = false;
        for (idx, frame) in frames.iter().enumerate() {
            let rep = sender
                .send_captured_frame(frame)
                .expect("3440x1440 HEVC over 1452B MTU must never return FrameTooLarge");
            if rep.blocks_sent >= 2 {
                multi_block_seen = true;
            }
            let rx = receiver
                .poll_frame(Duration::from_secs(3))
                .expect("poll 3440x1440 frame")
                .expect("3440x1440 frame must arrive and decode");
            let ReceivedFrame::Video { decoded, .. } = rx else {
                panic!("expected Video");
            };
            assert_eq!((decoded.width, decoded.height), (width, height));
            assert!(decoded.surface.iosurface_id().is_some());
            if idx == 0 {
                let dec_bgra = decoded.surface.read_bgra().expect("readback 3440x1440");
                let psnr = compute_rgb_psnr_db(&ref_bgra[0].1, &dec_bgra);
                assert!(
                    psnr >= 26.0,
                    "3440x1440 multi-block IDR PSNR too low: {psnr:.2} dB"
                );
                println!(
                    "[E2E-BENCH] macOS 3440x1440 HEVC IDR over 1452B MTU: payload={} B, blocks={}, PSNR={psnr:.2} dB",
                    rep.payload_bytes, rep.blocks_sent
                );
            }
        }
        assert!(
            multi_block_seen,
            "3440x1440 HEVC IDR should exercise multi-block Annex-B splitting"
        );
        assert!(receiver.stats().video_multi_block_frames_reassembled >= 1);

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
        other => panic!("expected Desktop frame, got {other:?}"),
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
        SyntheticVideoEncoder::new(EncodeConfig::low_latency(
            width,
            height,
            fps,
            VideoCodec::Hevc,
        ))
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

fn synth_stereo_sine_pcm(frame_samples: usize, start_sample: usize) -> Vec<i16> {
    let mut out = Vec::with_capacity(frame_samples * 2);
    for i in 0..frame_samples {
        let t = ((start_sample + i) as f64) / f64::from(AUDIO_SAMPLE_RATE_HZ);
        let l = ((t * 440.0 * std::f64::consts::TAU).sin() * 20_000.0) as i16;
        let r = ((t * 660.0 * std::f64::consts::TAU).sin() * 16_000.0) as i16;
        out.push(l);
        out.push(r);
    }
    out
}

fn compute_pcm_snr_db(orig: &[i16], dec: &[i16]) -> f64 {
    assert_eq!(orig.len(), dec.len());
    let mut sig = 0.0f64;
    let mut err = 0.0f64;
    for (&o, &d) in orig.iter().zip(dec.iter()) {
        let of = f64::from(o);
        let df = f64::from(o) - f64::from(d);
        sig += of * of;
        err += df * df;
    }
    if err <= 1e-9 {
        return 99.0;
    }
    10.0 * (sig / err).log10()
}

#[allow(clippy::too_many_lines)]
#[test]
fn e2e_low_latency_audio_track_pcm_adpcm_plc_and_av_sync() {
    let _guard = E2E_BENCH_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let width = 320u32;
    let height = 240u32;
    let fps = 60u32;
    let creds = test_credentials(41);

    // Wire real AES-128-GCM UDP with ChaosTransport on sender so we can inject exact audio drops.
    let placeholder = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 9);
    let tx_cipher = creds.derive_cipher(SessionRole::Initiator).unwrap();
    let rx_cipher = creds.derive_cipher(SessionRole::Responder).unwrap();

    let mut tx_udp_cfg = UdpTransportConfig::new(loopback_ephemeral(), placeholder);
    tx_udp_cfg.pool_capacity = 512;
    tx_udp_cfg.pool_buf_size = LAN_JUMBO_MTU_BYTES;
    let tx_udp = Arc::new(UdpMediaTransport::bind(tx_udp_cfg, tx_cipher).unwrap());

    let mut rx_udp_cfg = UdpTransportConfig::new(loopback_ephemeral(), tx_udp.local_addr());
    rx_udp_cfg.pool_capacity = 512;
    rx_udp_cfg.pool_buf_size = LAN_JUMBO_MTU_BYTES;
    let rx_udp = Arc::new(UdpMediaTransport::bind(rx_udp_cfg, rx_cipher).unwrap());
    tx_udp.set_peer_addr(rx_udp.local_addr());

    let chaos = Arc::new(ChaosTransport::new(
        Arc::clone(&tx_udp) as Arc<dyn MediaDatagramTransport>,
        ChaosDropConfig::default(),
    ));

    let sender_cfg = SenderConfig::new(width, height, fps, StreamMode::SharpDesktop);
    let recv_cfg = ReceiverConfig::new(width, height, fps, StreamMode::SharpDesktop);
    let mut sender = UspSender::with_transport(
        sender_cfg,
        Arc::clone(&chaos) as Arc<dyn MediaDatagramTransport>,
        None,
        None,
    )
    .unwrap();
    let mut receiver = UspReceiver::with_transport(
        recv_cfg,
        Arc::clone(&rx_udp) as Arc<dyn MediaDatagramTransport>,
        None,
    )
    .unwrap();

    // 1. Test 2.5 ms (120 samples) + 5 ms (240 samples) 48 kHz stereo with ImaAdpcm (~4:1).
    sender.set_audio_codec(AudioCodecTag::ImaAdpcm);
    let mut sample_cursor = 0usize;
    for &(samples, expected_max_payload) in &[
        (AUDIO_SAMPLES_2_5MS as usize, 150usize),
        (AUDIO_SAMPLES_5MS as usize, 270usize),
    ] {
        let pcm = synth_stereo_sine_pcm(samples, sample_cursor);
        sample_cursor += samples;
        let ts = monotonic_now_us() as u32;
        let rep = sender
            .send_audio_frame(&pcm, 2, AUDIO_SAMPLE_RATE_HZ, ts)
            .expect("send ImaAdpcm audio frame");
        assert_eq!(rep.codec, AudioCodecTag::ImaAdpcm);
        assert!(
            rep.payload_bytes <= expected_max_payload,
            "expected ~4:1 ADPCM payload <= {expected_max_payload} B, got {} B",
            rep.payload_bytes
        );

        let rx = receiver
            .poll_frame(Duration::from_secs(1))
            .expect("poll audio")
            .expect("audio frame must arrive");
        let ReceivedFrame::Audio {
            channels,
            sample_rate_hz,
            frame_samples,
            is_plc,
            pcm: dec_pcm,
            ..
        } = rx
        else {
            panic!("expected ReceivedFrame::Audio");
        };
        assert!(!is_plc);
        assert_eq!(channels, 2);
        assert_eq!(sample_rate_hz, AUDIO_SAMPLE_RATE_HZ);
        assert_eq!(usize::from(frame_samples), samples);
        let snr = compute_pcm_snr_db(&pcm, &dec_pcm);
        assert!(snr >= 30.0, "ADPCM E2E SNR {snr:.2} dB below 30 dB");
    }

    // 2. Test Pcm16 lossless bit-exact roundtrip.
    sender.set_audio_codec(AudioCodecTag::Pcm16);
    let pcm_exact = synth_stereo_sine_pcm(AUDIO_SAMPLES_5MS as usize, sample_cursor);
    sample_cursor += AUDIO_SAMPLES_5MS as usize;
    let _ = sender
        .send_audio_frame(
            &pcm_exact,
            2,
            AUDIO_SAMPLE_RATE_HZ,
            monotonic_now_us() as u32,
        )
        .expect("send Pcm16 audio");
    let rx_pcm = receiver
        .poll_frame(Duration::from_secs(1))
        .unwrap()
        .expect("Pcm16 frame must arrive");
    let ReceivedFrame::Audio {
        is_plc,
        pcm: dec_exact,
        ..
    } = rx_pcm
    else {
        panic!("expected Audio");
    };
    assert!(!is_plc);
    assert_eq!(dec_exact, pcm_exact, "Pcm16 must roundtrip bit-exact");

    // 3. Drop one audio packet via ChaosTransport -> verify deterministic PLC fires automatically!
    sender.set_audio_codec(AudioCodecTag::ImaAdpcm);
    chaos.set_config(ChaosDropConfig {
        random_loss_rate: 1.0,
        ..ChaosDropConfig::default()
    });
    let dropped_pcm = synth_stereo_sine_pcm(AUDIO_SAMPLES_5MS as usize, sample_cursor);
    sample_cursor += AUDIO_SAMPLES_5MS as usize;
    let _ = sender
        .send_audio_frame(
            &dropped_pcm,
            2,
            AUDIO_SAMPLE_RATE_HZ,
            monotonic_now_us() as u32,
        )
        .expect("send dropped audio");

    // Restore link and send next audio frame -> receiver emits PLC for dropped seq, then real frame!
    chaos.set_config(ChaosDropConfig::default());
    let next_pcm = synth_stereo_sine_pcm(AUDIO_SAMPLES_5MS as usize, sample_cursor);
    sample_cursor += AUDIO_SAMPLES_5MS as usize;
    let _ = sender
        .send_audio_frame(
            &next_pcm,
            2,
            AUDIO_SAMPLE_RATE_HZ,
            monotonic_now_us() as u32,
        )
        .expect("send post-drop audio");

    let plc_rx = receiver
        .poll_frame(Duration::from_secs(1))
        .unwrap()
        .expect("expected PLC concealed frame");
    let ReceivedFrame::Audio {
        is_plc,
        pcm: plc_pcm,
        ..
    } = plc_rx
    else {
        panic!("expected PLC Audio frame");
    };
    assert!(
        is_plc,
        "missing audio packet must trigger deterministic PLC"
    );
    assert_eq!(plc_pcm.len(), (AUDIO_SAMPLES_5MS as usize) * 2);
    assert!(
        plc_pcm.iter().any(|&s| s != 0),
        "PLC frame must extrapolate non-zero smooth waveform"
    );

    let recovered_rx = receiver
        .poll_frame(Duration::from_secs(1))
        .unwrap()
        .expect("expected real audio frame after PLC");
    let ReceivedFrame::Audio {
        is_plc,
        pcm: rec_pcm,
        ..
    } = recovered_rx
    else {
        panic!("expected recovered Audio frame");
    };
    assert!(!is_plc);
    assert!(
        compute_pcm_snr_db(&next_pcm, &rec_pcm) >= 30.0,
        "self-contained ADPCM must recover cleanly with 0 predictor drift after packet drop"
    );

    // 4. Interleave Desktop + Audio frames with real capture_ts_us -> verify A/V sync skew <= 5 ms!
    let mut scene = DesktopScene::new(width, height, HybridPixelFormat::Bgra8);
    for step in 0..8u32 {
        scene.render_ide(step * 4, step as usize, false, None, None);
        let ts_v = monotonic_now_us() as u32;
        let _ = sender
            .send_desktop_frame(scene.view(), &[], ts_v)
            .expect("send desktop");
        let pcm = synth_stereo_sine_pcm(AUDIO_SAMPLES_5MS as usize, sample_cursor);
        sample_cursor += AUDIO_SAMPLES_5MS as usize;
        let ts_a = monotonic_now_us() as u32;
        let _ = sender
            .send_audio_frame(&pcm, 2, AUDIO_SAMPLE_RATE_HZ, ts_a)
            .expect("send synced audio");

        let mut got_video = false;
        let mut got_audio = false;
        while !(got_video && got_audio) {
            let rx = receiver
                .poll_frame(Duration::from_secs(1))
                .unwrap()
                .expect("expected synced desktop + audio frames");
            match rx {
                ReceivedFrame::Desktop { .. } => got_video = true,
                ReceivedFrame::Audio { .. } => got_audio = true,
                _ => {}
            }
        }
    }

    let av = receiver.av_sync().snapshot();
    assert!(av.samples >= 8);
    assert!(
        receiver
            .av_sync()
            .is_within_budget_us(DEFAULT_AV_SYNC_BUDGET_US),
        "A/V sync skew exceeded 5 ms budget: smoothed={:.1} us, max={} us",
        av.smoothed_skew_us,
        av.max_abs_skew_us
    );
    let r_stats = receiver.stats();
    let s_stats = sender.stats();
    assert!(s_stats.audio_frames_sent >= 13);
    assert!(r_stats.audio_frames_received >= 12);
    assert_eq!(r_stats.audio_plc_frames, 1);

    sender.shutdown();
    receiver.shutdown();
}

#[allow(clippy::too_many_lines)]
#[test]
fn e2e_hardware_cursor_separation_16b_move_and_lru_shape_cache() {
    let _guard = E2E_BENCH_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let width = 640u32;
    let height = 360u32;
    let fps = 60u32;
    let creds = test_credentials(42);

    let sender_cfg = SenderConfig::new(width, height, fps, StreamMode::SharpDesktop);
    let recv_cfg = ReceiverConfig::new(width, height, fps, StreamMode::SharpDesktop);
    let (mut sender, mut receiver) = bind_loopback_pair(&sender_cfg, &recv_cfg, &creds, None, None);

    // Deliver initial desktop frame so we can verify cursor updates touch ZERO screen pixels!
    let mut scene = DesktopScene::new(width, height, HybridPixelFormat::Bgra8);
    scene.render_ide(0, 0, false, None, None);
    let _ = sender
        .send_desktop_frame(scene.view(), &[], monotonic_now_us() as u32)
        .expect("send initial desktop");
    let init = receiver
        .poll_frame(Duration::from_secs(1))
        .unwrap()
        .expect("initial desktop");
    assert!(matches!(init, ReceivedFrame::Desktop { .. }));
    assert_eq!(
        count_pixel_errors(scene.pixels(), receiver.compositor().unwrap().framebuffer()),
        0
    );

    // Construct two distinct cursor shapes (32x32 arrow & 16x32 I-beam).
    let mut arrow_px = vec![0u8; 32 * 32 * 4];
    for y in 0..18usize {
        for x in 0..=y.min(10) {
            let off = (y * 32 + x) * 4;
            arrow_px[off..off + 4].copy_from_slice(&[255, 255, 255, 255]);
        }
    }
    let arrow = CursorShape::new(32, 32, 0, 0, arrow_px).unwrap();
    let mut ibeam_px = vec![0u8; 16 * 32 * 4];
    for y in 0..32usize {
        let off = (y * 16 + 8) * 4;
        ibeam_px[off..off + 4].copy_from_slice(&[200, 220, 255, 255]);
    }
    let ibeam = CursorShape::new(16, 32, 8, 16, ibeam_px).unwrap();

    // 1. First upload of `arrow` -> LRU cache MISS -> transmitted on wire.
    let rep_a1 = sender
        .send_cursor_shape(&arrow, monotonic_now_us() as u32)
        .expect("send arrow shape");
    assert!(rep_a1.sent && !rep_a1.cache_hit);
    assert!(rep_a1.payload_bytes > 0);
    let rx_a = receiver
        .poll_frame(Duration::from_secs(1))
        .unwrap()
        .expect("arrow shape must arrive");
    match rx_a {
        ReceivedFrame::Cursor {
            shape_id, shape, ..
        } => {
            assert_eq!(shape_id, arrow.shape_id);
            let received_shape = shape.expect("shape payload must be decoded");
            assert_eq!(received_shape.pixels, arrow.pixels);
            assert_eq!((received_shape.width, received_shape.height), (32, 32));
        }
        other => panic!("expected Cursor shape, got {other:?}"),
    }

    // 2. Second upload of `arrow` -> LRU cache HIT -> 0 wire bytes!
    let rep_a2 = sender
        .send_cursor_shape(&arrow, monotonic_now_us() as u32)
        .expect("cached arrow hit");
    assert!(!rep_a2.sent && rep_a2.cache_hit);
    assert_eq!(rep_a2.payload_bytes, 0);
    assert_eq!(rep_a2.wire_bytes, 0);

    // 3. Upload `ibeam` -> cache miss -> arrives cleanly.
    let rep_i = sender
        .send_cursor_shape(&ibeam, monotonic_now_us() as u32)
        .expect("send ibeam shape");
    assert!(rep_i.sent && !rep_i.cache_hit);
    let rx_i = receiver
        .poll_frame(Duration::from_secs(1))
        .unwrap()
        .expect("ibeam shape must arrive");
    assert!(matches!(rx_i, ReceivedFrame::Cursor { shape: Some(_), .. }));

    // 4. Send 50 rapid hardware cursor moves (alternating shapes by ID) -> fixed 16B payload each,
    //    0 screen bytes, compositor framebuffer 100% untouched!
    let hybrid_frames_before = sender.stats().hybrid_frames_sent;
    for step in 0..50i16 {
        let shape_id = if step % 2 == 0 {
            arrow.shape_id
        } else {
            ibeam.shape_id
        };
        let x = 100 + step * 5;
        let y = 50 + step * 3;
        let mrep = sender
            .send_cursor_move(x, y, true, shape_id, monotonic_now_us() as u32)
            .expect("send 16B cursor move");
        assert_eq!(mrep.payload_bytes, CURSOR_MOVE_LEN);
        assert!(mrep.sent);

        let rx = receiver
            .poll_frame(Duration::from_secs(1))
            .unwrap()
            .expect("cursor move must arrive");
        match rx {
            ReceivedFrame::Cursor {
                x: rx_x,
                y: rx_y,
                visible,
                shape_id: rx_sid,
                shape,
                ..
            } => {
                assert_eq!((rx_x, rx_y), (i32::from(x), i32::from(y)));
                assert!(visible);
                assert_eq!(rx_sid, shape_id);
                assert!(shape.is_none());
            }
            other => panic!("expected Cursor move, got {other:?}"),
        }
    }

    assert_eq!(sender.stats().hybrid_frames_sent, hybrid_frames_before);
    assert_eq!(sender.stats().cursor_moves_sent, 50);
    assert_eq!(sender.stats().cursor_shapes_sent, 2);
    assert_eq!(sender.stats().cursor_cache_hits, 1);
    assert_eq!(receiver.stats().cursor_updates_received, 52);
    assert_eq!(receiver.cursor_state().x, 100 + 49 * 5);
    assert_eq!(receiver.cursor_state().y, 50 + 49 * 3);
    assert_eq!(
        receiver.cursor_state().active_shape_id,
        Some(ibeam.shape_id)
    );
    assert!(
        receiver.cursor_cache().hits() >= 50,
        "receiver LRU cursor cache must serve shape switches from cache"
    );
    assert_eq!(
        count_pixel_errors(scene.pixels(), receiver.compositor().unwrap().framebuffer()),
        0,
        "hardware cursor updates must never alter desktop framebuffer pixels"
    );

    sender.shutdown();
    receiver.shutdown();
}

#[derive(Debug)]
struct OversizedAnnexBMockEncoder {
    cfg: EncodeConfig,
    idr_payload: Vec<u8>,
    frame_idx: usize,
    force_key: bool,
}

impl HardwareVideoEncoder for OversizedAnnexBMockEncoder {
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
        self.force_key = true;
    }
    fn encode_frame(
        &mut self,
        frame: &unbezel_stream_hw::CapturedFrame,
    ) -> unbezel_stream_hw::HwResult<Vec<unbezel_stream_hw::EncodedSlice>> {
        let is_kf = self.force_key || self.frame_idx == 0;
        self.force_key = false;
        self.frame_idx += 1;
        let payload = if is_kf {
            self.idr_payload.clone()
        } else {
            let mut p = vec![0x55u8; 4_096];
            p[0..4].copy_from_slice(&[0, 0, 0, 1]);
            p
        };
        Ok(vec![unbezel_stream_hw::EncodedSlice {
            frame_id: frame.frame_id,
            slice_id: 0,
            slice_count: 1,
            codec: self.cfg.codec,
            format: unbezel_stream_hw::BitstreamFormat::AnnexB,
            is_keyframe: is_kf,
            is_ltr: is_kf,
            capture_ts_us: frame.capture_ts_us,
            encode_done_ts_us: monotonic_now_us(),
            encode_latency_us: 100,
            payload,
            parameter_sets: None,
        }])
    }
    fn flush(&mut self) -> unbezel_stream_hw::HwResult<Vec<unbezel_stream_hw::EncodedSlice>> {
        Ok(Vec::new())
    }
}

#[derive(Debug)]
struct VerifyingAnnexBMockDecoder {
    cfg: DecodeConfig,
    expected_idr: Vec<u8>,
    lossy_fill_byte: u8,
    matched_idrs: Arc<std::sync::atomic::AtomicUsize>,
}

impl HardwareVideoDecoder for VerifyingAnnexBMockDecoder {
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
        if slice.is_keyframe {
            assert_eq!(
                slice.payload.len(),
                self.expected_idr.len(),
                "reassembled oversized Annex-B IDR length must match exactly"
            );
            assert_eq!(
                slice.payload, self.expected_idr,
                "reassembled oversized Annex-B IDR bytes must match bit-exact"
            );
            self.matched_idrs
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
        // Output intentionally lossy pixels (`lossy_fill_byte`) to verify HybridAdaptive
        // SettleRefine restores exact `0` pixel errors (`PSNR = inf`) after video fallback!
        let bgra =
            vec![self.lossy_fill_byte; (self.cfg.width as usize) * (self.cfg.height as usize) * 4];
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

#[allow(clippy::too_many_lines)]
#[test]
fn e2e_oversized_4k_idr_multi_block_split_and_hybrid_settle_to_lossless() {
    let _guard = E2E_BENCH_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let width = 320u32;
    let height = 240u32;
    let fps = 60u32;
    let creds = test_credentials(43);

    // Build a realistic 420 KB multi-NALU Annex-B 4K/3440x1440 IDR (> 2x 181.5 KB 1452B MTU cap!).
    let mut big_idr = Vec::with_capacity(420_000);
    big_idr.extend_from_slice(&[0, 0, 0, 1, 0x40, 0x01, 0x0C, 0x01]); // VPS
    big_idr.extend_from_slice(&[0, 0, 0, 1, 0x42, 0x01, 0x01, 0x60]); // SPS
    big_idr.extend_from_slice(&[0, 0, 0, 1, 0x44, 0x01, 0xC1, 0x72]); // PPS
    // Slice 0 (~140 KB)
    big_idr.extend_from_slice(&[0, 0, 0, 1, 0x26, 0x01]);
    for i in 0..140_000usize {
        big_idr.push(((i * 31 + 7) & 0xFF) as u8);
    }
    // Slice 1 (~280 KB, itself > 181.5 KB -> exercises BOTH NALU split AND chunk split across 3 blocks!)
    big_idr.extend_from_slice(&[0, 0, 0, 1, 0x26, 0x01]);
    for i in 0..280_000usize {
        big_idr.push(((i * 17 + 13) & 0xFF) as u8);
    }

    let matched_idrs = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let enc = Box::new(OversizedAnnexBMockEncoder {
        cfg: EncodeConfig::low_latency(width, height, fps, VideoCodec::Hevc),
        idr_payload: big_idr.clone(),
        frame_idx: 0,
        force_key: true,
    });
    let dec = Box::new(VerifyingAnnexBMockDecoder {
        cfg: DecodeConfig::low_latency(width, height, VideoCodec::Hevc),
        expected_idr: big_idr,
        lossy_fill_byte: 0x33,
        matched_idrs: Arc::clone(&matched_idrs),
    });

    // Standard 1452B Ethernet MTU (`max_frame_payload_bytes == 181_504 B`), HybridAdaptive with
    // `settle_delay_frames = 8` (~133 ms @ 60 Hz)!
    let mut sender_cfg = SenderConfig::new(width, height, fps, StreamMode::HybridAdaptive);
    sender_cfg.initial_mtu = 1452;
    sender_cfg.min_fec_parity_m = 2;
    sender_cfg.pool_capacity = 2048;
    sender_cfg.hybrid.classifier.settle_delay_frames = 8;

    let mut recv_cfg = ReceiverConfig::new(width, height, fps, StreamMode::HybridAdaptive);
    recv_cfg.max_symbol_bytes = 1500;
    recv_cfg.reassembler_slots = 32;
    recv_cfg.pool_capacity = 2048;

    let (mut sender, mut receiver) =
        bind_loopback_pair(&sender_cfg, &recv_cfg, &creds, Some(enc), Some(dec));

    // Build a high-entropy desktop frame whose lossless tiles exceed a small K cap — wait: on
    // 320x240 raw is 307 KB so a noisy frame easily exceeds 181.5 KB (triggering AutoHybrid video
    // fallback with our 360 KB oversized IDR -> multi-block split, ZERO FrameTooLarge!).
    let mut noisy = vec![0u8; (width as usize) * (height as usize) * 4];
    let mut prng = 0x9E37_79B9_7F4A_7C15_u64;
    for px in noisy.as_chunks_mut::<4>().0 {
        prng = prng
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        px[0] = (prng >> 56) as u8;
        px[1] = (prng >> 48) as u8;
        px[2] = (prng >> 40) as u8;
        px[3] = 255;
    }
    let view = unbezel_stream_hybrid::tile::FrameView::new(
        &noisy,
        width,
        height,
        HybridPixelFormat::Bgra8,
    )
    .unwrap();

    // Frame 0: AutoHybrid falls back to video -> 360 KB IDR splits cleanly across 3 FEC blocks!
    let rep0 = sender
        .send_desktop_frame(view, &[], monotonic_now_us() as u32)
        .expect("360 KB oversized IDR over 1452B MTU must succeed with ZERO FrameTooLarge");
    assert!(
        rep0.blocks_sent >= 3,
        "expected >= 3 VideoSlice FEC blocks for 360 KB IDR over 1452B MTU, got {}",
        rep0.blocks_sent
    );
    assert_eq!(sender.stats().video_frames_sent, 1);
    assert_eq!(sender.stats().video_multi_block_frames, 1);
    assert_eq!(
        sender.stats().hybrid_frames_sent,
        0,
        "must NOT fall back to lossless tiles on oversized video IDR"
    );

    let rx0 = receiver
        .poll_frame(Duration::from_secs(3))
        .expect("poll multi-block video IDR")
        .expect("reassembled 360 KB IDR must arrive and decode");
    assert!(matches!(rx0, ReceivedFrame::Video { .. }));
    assert_eq!(
        matched_idrs.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "decoder must receive bit-exact reassembled 360 KB Annex-B IDR"
    );
    assert_eq!(receiver.stats().video_multi_block_frames_reassembled, 1);

    // Compositor currently holds lossy video fill (`0x33`) -> pixel errors > 0 before settle!
    assert!(
        count_pixel_errors(&noisy, receiver.compositor().unwrap().framebuffer()) > 0,
        "expected lossy video pixels before SettleRefine"
    );

    // Static frames 1..=7 (< settle_delay_frames = 8): ZERO wire bytes while waiting!
    for step in 1..=7 {
        let rep = sender
            .send_desktop_frame(view, &[], monotonic_now_us() as u32)
            .expect("send pre-settle static frame");
        assert!(
            rep.is_idle && rep.wire_bytes == 0,
            "step {step} before settle_delay_frames=8 must emit 0 bytes"
        );
    }

    // Static frame 8 (== settle_delay_frames): emits lossless 4:4:4 SettleRefine DamageTiles!
    let rep_settle = sender
        .send_desktop_frame(view, &[], monotonic_now_us() as u32)
        .expect("send SettleRefine frame");
    assert!(!rep_settle.is_idle);
    assert!(rep_settle.damage_tile_count > 0);
    assert_eq!(
        sender.stats().video_frames_sent,
        1,
        "SettleRefine must NOT re-trigger lossy video fallback"
    );

    let rx_settle = receiver
        .poll_frame(Duration::from_secs(3))
        .expect("poll SettleRefine desktop frame")
        .expect("SettleRefine frame must arrive");
    assert!(matches!(rx_settle, ReceivedFrame::Desktop { .. }));
    assert_eq!(
        count_pixel_errors(&noisy, receiver.compositor().unwrap().framebuffer()),
        0,
        "post-SettleRefine compositor MUST converge to exact 0 pixel errors (PSNR = inf)!"
    );

    // Static frame 9: settled -> returns cleanly to 0-byte Idle!
    let rep_idle = sender
        .send_desktop_frame(view, &[], monotonic_now_us() as u32)
        .expect("post-settle idle");
    assert!(rep_idle.is_idle && rep_idle.wire_bytes == 0);

    sender.shutdown();
    receiver.shutdown();
}

#[allow(clippy::too_many_lines)]
#[test]
fn e2e_four_slice_subframe_and_5pct_burst_loss_ltr_adaptive_fec_recovery() {
    let _guard = E2E_BENCH_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let width = 640u32;
    let height = 360u32;
    let fps = 60u32;
    let creds = test_credentials(44);

    let mut enc_cfg = EncodeConfig::low_latency(width, height, fps, VideoCodec::Hevc);
    enc_cfg.slice_count = 4;
    let encoder = SyntheticVideoEncoder::new(enc_cfg).expect("4-slice encoder");
    let decoder =
        SyntheticVideoDecoder::new(DecodeConfig::low_latency(width, height, VideoCodec::Hevc))
            .expect("decoder");

    // Live encrypted AES-128-GCM loopback UDP wrapped in ChaosTransport.
    let placeholder = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 9);
    let tx_cipher = creds.derive_cipher(SessionRole::Initiator).unwrap();
    let rx_cipher = creds.derive_cipher(SessionRole::Responder).unwrap();

    let mut tx_udp_cfg = UdpTransportConfig::new(loopback_ephemeral(), placeholder);
    tx_udp_cfg.pool_capacity = 2048;
    tx_udp_cfg.pool_buf_size = LAN_JUMBO_MTU_BYTES;
    tx_udp_cfg.mtu = MtuConfig {
        initial_mtu: 8952,
        ..MtuConfig::default()
    };
    let tx_udp = Arc::new(UdpMediaTransport::bind(tx_udp_cfg, tx_cipher).unwrap());

    let mut rx_udp_cfg = UdpTransportConfig::new(loopback_ephemeral(), tx_udp.local_addr());
    rx_udp_cfg.pool_capacity = 2048;
    rx_udp_cfg.pool_buf_size = LAN_JUMBO_MTU_BYTES;
    let rx_udp = Arc::new(UdpMediaTransport::bind(rx_udp_cfg, rx_cipher).unwrap());
    tx_udp.set_peer_addr(rx_udp.local_addr());

    let chaos = Arc::new(ChaosTransport::new(
        Arc::clone(&tx_udp) as Arc<dyn MediaDatagramTransport>,
        ChaosDropConfig::default(),
    ));

    let mut sender_cfg = SenderConfig::new(width, height, fps, StreamMode::UltraLowLatencyVideo);
    sender_cfg.initial_mtu = 8952;
    sender_cfg.min_fec_parity_m = 0; // Start at 0 parity so adaptive FEC + LTR both prove themselves!
    sender_cfg.ltr.refresh_interval_frames = 10;
    sender_cfg.pool_capacity = 2048;

    let mut recv_cfg = ReceiverConfig::new(width, height, fps, StreamMode::UltraLowLatencyVideo);
    recv_cfg.max_symbol_bytes = 8952;
    recv_cfg.feedback_interval = Duration::from_millis(1);
    recv_cfg.pool_capacity = 2048;

    let mut sender = UspSender::with_transport(
        sender_cfg,
        Arc::clone(&chaos) as Arc<dyn MediaDatagramTransport>,
        None,
        Some(Box::new(encoder)),
    )
    .unwrap();
    let mut receiver = UspReceiver::with_transport(
        recv_cfg,
        Arc::clone(&rx_udp) as Arc<dyn MediaDatagramTransport>,
        Some(Box::new(decoder)),
    )
    .unwrap();

    let mut capture = SyntheticCaptureSource::with_resolution(width, height, fps).unwrap();
    capture.start().unwrap();

    // Phase 1: Deliver initial 4-slice IDR + 2 clean frames so LTR slot 0 is confirmed via FeedbackAck!
    for _ in 0..3 {
        let f = capture.next_frame(Duration::from_millis(50)).unwrap();
        let rep = sender.send_captured_frame(&f).expect("send clean 4-slice");
        assert!(rep.packets_sent >= 4, "expected 4-slice packetization");
        let rx = receiver
            .poll_frame(Duration::from_secs(2))
            .unwrap()
            .expect("clean 4-slice frame must arrive");
        let ReceivedFrame::Video { decoded, .. } = rx else {
            panic!("expected Video");
        };
        assert_eq!(
            f.surface.read_bgra().unwrap(),
            decoded.surface.read_bgra().unwrap()
        );
        std::thread::sleep(Duration::from_millis(3));
        let _ = sender.poll_feedback();
    }
    assert!(
        sender.stats().ltr_confirmations >= 1,
        "initial LTR anchor must be confirmed via FeedbackAck before loss injection"
    );

    // Phase 2: Inject 5% burst loss (2-packet burst every 40 packets = 5% burst loss).
    // First burst hits while parity_m == 0 -> unrecoverable frame triggers 1-RTT LTR recovery
    // (`ltr_recoveries >= 1`, `idr_fallbacks == 0`) AND ramps adaptive Cauchy RS FEC (`parity_m > 0`)!
    chaos.set_config(ChaosDropConfig {
        seed: 0x5050_BEEF_CAFE_0007,
        random_loss_rate: 0.0,
        burst_period_packets: 40,
        burst_drop_len: 2,
        protect_control: true,
    });

    let mut saw_ltr_recovery = false;
    let mut saw_adaptive_fec_parity = false;
    for _ in 0..45 {
        let f = capture.next_frame(Duration::from_millis(50)).unwrap();
        let rep = sender
            .send_captured_frame(&f)
            .expect("send 4-slice under 5% burst loss");
        if rep.is_ltr_recovery {
            saw_ltr_recovery = true;
        }
        if rep.parity_packets_sent > 0 {
            saw_adaptive_fec_parity = true;
        }
        let _ = receiver.poll_frame(Duration::from_millis(15)).unwrap();
        let _ = sender.poll_feedback();
    }

    // Phase 3: Restore clean link, drain any in-flight Phase 2 frames, and verify next 4-slice
    // frame decodes 100% bit-exact (matching by `frame_id` so CPU contention during parallel test
    // runs cannot compare a newly sent frame against a queued older frame).
    chaos.set_config(ChaosDropConfig::default());
    while receiver
        .poll_frame(Duration::from_millis(5))
        .unwrap()
        .is_some()
    {}
    let _ = sender.poll_feedback();
    let mut final_exact = false;
    for _ in 0..8 {
        let f = capture.next_frame(Duration::from_millis(50)).unwrap();
        let rep = sender.send_captured_frame(&f).unwrap();
        let expected_bgra = f.surface.read_bgra().unwrap();
        let deadline = std::time::Instant::now() + Duration::from_millis(500);
        while std::time::Instant::now() < deadline {
            let Some(rx) = receiver.poll_frame(Duration::from_millis(100)).unwrap() else {
                break;
            };
            if let ReceivedFrame::Video {
                frame_id, decoded, ..
            } = rx
                && Some(frame_id) == rep.frame_id
            {
                if expected_bgra == decoded.surface.read_bgra().unwrap() {
                    final_exact = true;
                }
                break;
            }
        }
        if final_exact {
            break;
        }
        let _ = sender.poll_feedback();
    }

    let s_stats = sender.stats();
    let r_stats = receiver.stats();
    let c_stats = chaos.stats();
    println!(
        "[E2E-BENCH] 4-Slice Video + 5% Burst-Loss ChaosTransport (LTR + Adaptive FEC):\n  \
         dropped={}/{} | ltr_confirmations={} ltr_recoveries={} idr_fallbacks={} | \
         fec_parity_tx={} fec_frames_recovered={} fec_syms_recovered={} | final_exact={final_exact}",
        c_stats.total_dropped,
        c_stats.total_submitted,
        s_stats.ltr_confirmations,
        s_stats.ltr_recoveries,
        s_stats.idr_fallbacks,
        s_stats.fec_parity_packets_sent,
        r_stats.reassembler.frames_fec_recovered,
        r_stats.reassembler.symbols_fec_recovered,
    );

    assert!(
        c_stats.total_dropped > 0,
        "ChaosTransport must drop packets"
    );
    assert!(
        saw_ltr_recovery && s_stats.ltr_recoveries >= 1,
        "expected UspSender to honor EncodeDirective::RecoverFromLtr cleanly (stats={s_stats:?})"
    );
    assert_eq!(
        s_stats.idr_fallbacks, 0,
        "confirmed LTR anchor should prevent IDR fallback"
    );
    assert!(
        sender.last_ltr_recovery().is_some(),
        "last_ltr_recovery should record the confirmed LTR anchor slot"
    );
    assert!(
        saw_adaptive_fec_parity && s_stats.fec_parity_packets_sent > 0,
        "UspCc must autonomously ramp adaptive Cauchy RS FEC parity under 5% burst loss"
    );
    assert!(
        r_stats.reassembler.frames_fec_recovered > 0,
        "adaptive FEC must recover subsequent 5% burst drops at 0-RTT"
    );
    assert!(
        final_exact,
        "4-slice stream must converge bit-exact post-loss"
    );

    capture.stop().unwrap();
    sender.shutdown();
    receiver.shutdown();
}

#[test]
fn v2_negotiation_chroma_bitdepth_hdr_slices_and_v1_compat() {
    let creds = test_credentials(45);

    // 1. V2 sender requests 4-slice HEVC 4:4:4 10-bit HDR.
    let mut cfg = SenderConfig::new(3840, 2160, 60, StreamMode::UltraLowLatencyVideo);
    cfg.preferred_slices_per_frame = 4;
    cfg.chroma_format = unbezel_stream::ChromaFormat::Yuv444;
    cfg.bit_depth = unbezel_stream::BitDepth::Bit10;
    cfg.hdr = true;

    let offer = build_stream_offer(&cfg, &creds, 55_100, None).expect("build v2 offer");
    assert_eq!(offer.preferred_slices_per_frame, 4);

    let mut v2_caps = StreamCapabilities::desktop_default();
    v2_caps.supports_hdr = true;
    let accept_v2 = negotiate_stream_accept(&offer, &v2_caps, 55_101);
    assert!(accept_v2.accepted);
    accept_v2.validate().expect("v2 accept valid");
    assert_eq!(accept_v2.negotiated_slices_per_frame, 4);
    assert_eq!(
        accept_v2.selected_chroma,
        unbezel_stream::ChromaFormat::Yuv444
    );
    assert_eq!(
        accept_v2.selected_bit_depth,
        unbezel_stream::BitDepth::Bit10
    );
    assert!(accept_v2.hdr_enabled);
    assert!(accept_v2.cursor_channel_enabled);
    assert!(accept_v2.ltr_enabled);

    // 2. V1 peer with legacy capabilities cleanly negotiates 4:2:0 8-bit SDR without v2 extensions.
    let mut v1_caps = StreamCapabilities::desktop_default();
    v1_caps.max_slices_per_frame = 1;
    v1_caps.supported_chroma_formats = vec![unbezel_stream::ChromaFormat::Yuv420];
    v1_caps.supported_bit_depths = vec![unbezel_stream::BitDepth::Bit8];
    v1_caps.supports_hdr = false;
    v1_caps.supports_hardware_cursor = false;
    v1_caps.supports_ltr_recovery = false;
    let accept_v1 = negotiate_stream_accept(&offer, &v1_caps, 55_102);
    assert!(accept_v1.accepted);
    accept_v1.validate().expect("v1 fallback accept valid");
    assert_eq!(accept_v1.negotiated_slices_per_frame, 1);
    assert_eq!(
        accept_v1.selected_chroma,
        unbezel_stream::ChromaFormat::Yuv420
    );
    assert_eq!(accept_v1.selected_bit_depth, unbezel_stream::BitDepth::Bit8);
    assert!(!accept_v1.hdr_enabled);
    assert!(!accept_v1.cursor_channel_enabled);
    assert!(!accept_v1.ltr_enabled);
}

#[test]
fn v2_non_idr_ltr_recovery_via_encode_frame_with_ltr() {
    let _guard = E2E_BENCH_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let creds = test_credentials(46);

    // Verify `UspSender` emits true non-IDR LTR recovery (`is_ltr_recovery && !is_keyframe`)
    // via `HardwareVideoEncoder::encode_frame_with_ltr`.
    let width = 320u32;
    let height = 180u32;
    let fps = 60u32;
    let enc = SyntheticVideoEncoder::new(EncodeConfig::low_latency(
        width,
        height,
        fps,
        VideoCodec::Hevc,
    ))
    .unwrap();
    let dec =
        SyntheticVideoDecoder::new(DecodeConfig::low_latency(width, height, VideoCodec::Hevc))
            .unwrap();

    let placeholder = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 9);
    let tx_cipher = creds.derive_cipher(SessionRole::Initiator).unwrap();
    let rx_cipher = creds.derive_cipher(SessionRole::Responder).unwrap();
    let mut tx_udp_cfg = UdpTransportConfig::new(loopback_ephemeral(), placeholder);
    tx_udp_cfg.pool_capacity = 512;
    tx_udp_cfg.pool_buf_size = LAN_JUMBO_MTU_BYTES;
    let tx_udp = Arc::new(UdpMediaTransport::bind(tx_udp_cfg, tx_cipher).unwrap());
    let mut rx_udp_cfg = UdpTransportConfig::new(loopback_ephemeral(), tx_udp.local_addr());
    rx_udp_cfg.pool_capacity = 512;
    rx_udp_cfg.pool_buf_size = LAN_JUMBO_MTU_BYTES;
    let rx_udp = Arc::new(UdpMediaTransport::bind(rx_udp_cfg, rx_cipher).unwrap());
    tx_udp.set_peer_addr(rx_udp.local_addr());

    let chaos = Arc::new(ChaosTransport::new(
        Arc::clone(&tx_udp) as Arc<dyn MediaDatagramTransport>,
        ChaosDropConfig::default(),
    ));
    let mut s_cfg = SenderConfig::new(width, height, fps, StreamMode::UltraLowLatencyVideo);
    s_cfg.initial_mtu = 8952;
    s_cfg.min_fec_parity_m = 0;
    s_cfg.ltr.refresh_interval_frames = 8;
    let mut r_cfg = ReceiverConfig::new(width, height, fps, StreamMode::UltraLowLatencyVideo);
    r_cfg.max_symbol_bytes = 8952;
    r_cfg.feedback_interval = Duration::from_millis(1);

    let mut sender = UspSender::with_transport(
        s_cfg,
        Arc::clone(&chaos) as Arc<dyn MediaDatagramTransport>,
        None,
        Some(Box::new(enc)),
    )
    .unwrap();
    sender.set_ltr_native_recovery(true);
    let mut receiver = UspReceiver::with_transport(
        r_cfg,
        Arc::clone(&rx_udp) as Arc<dyn MediaDatagramTransport>,
        Some(Box::new(dec)),
    )
    .unwrap();

    let mut cap = SyntheticCaptureSource::with_resolution(width, height, fps).unwrap();
    cap.start().unwrap();

    // Prime and confirm LTR slot 0.
    for _ in 0..3 {
        let f = cap.next_frame(Duration::from_millis(50)).unwrap();
        let _ = sender.send_captured_frame(&f).unwrap();
        let _ = receiver.poll_frame(Duration::from_secs(1)).unwrap();
        std::thread::sleep(Duration::from_millis(3));
        let _ = sender.poll_feedback();
    }
    assert!(sender.stats().ltr_confirmations >= 1);

    // Drop one frame completely, then restore clean link and verify non-IDR LTR recovery!
    chaos.set_config(ChaosDropConfig {
        seed: 0xABCD_1234,
        random_loss_rate: 1.0,
        burst_period_packets: 0,
        burst_drop_len: 0,
        protect_control: true,
    });
    let dropped_f = cap.next_frame(Duration::from_millis(50)).unwrap();
    let _ = sender.send_captured_frame(&dropped_f).unwrap();
    chaos.set_config(ChaosDropConfig::default());

    let mut saw_non_idr_ltr = false;
    for _ in 0..10 {
        let f = cap.next_frame(Duration::from_millis(50)).unwrap();
        let rep = sender.send_captured_frame(&f).unwrap();
        if rep.is_ltr_recovery && !rep.is_keyframe {
            saw_non_idr_ltr = true;
        }
        let _ = receiver.poll_frame(Duration::from_millis(50)).unwrap();
        std::thread::sleep(Duration::from_millis(2));
        let _ = sender.poll_feedback();
        if saw_non_idr_ltr {
            break;
        }
    }
    assert!(
        saw_non_idr_ltr,
        "expected UspSender to emit true non-IDR LTR recovery via encode_frame_with_ltr"
    );
    assert_eq!(sender.stats().idr_fallbacks, 0);

    cap.stop().unwrap();
    sender.shutdown();
    receiver.shutdown();
}

#[allow(clippy::too_many_lines)]
#[test]
fn e2e_usp_full_pipeline_over_wan_encrypted_relay() {
    use unbezel_stream_transport::{
        CipherSuite as TransportCipherSuite, MediaCipher, RelayMediaTransport, RelayServerConfig,
        RelayTransportConfig, TransportKind, UdpRelayServer, derive_relay_session_id,
    };

    let _guard = E2E_BENCH_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let width = 640u32;
    let height = 360u32;
    let fps = 60u32;

    let mut relay_server = UdpRelayServer::bind(RelayServerConfig {
        bind_addr: loopback_ephemeral(),
        max_sessions: 32,
        session_ttl: Duration::from_secs(30),
    })
    .expect("bind zero-trust UDP relay server");

    let exporter = [0x4Eu8; 32];
    let session_label = b"usp-e2e-wan-relay-p3";
    let relay_id = derive_relay_session_id(&exporter, session_label);

    let host_cipher = MediaCipher::from_exporter_secret(
        &exporter,
        session_label,
        SessionRole::Responder,
        TransportCipherSuite::Aes128Gcm,
    )
    .unwrap();
    let client_cipher = MediaCipher::from_exporter_secret(
        &exporter,
        session_label,
        SessionRole::Initiator,
        TransportCipherSuite::Aes128Gcm,
    )
    .unwrap();

    let mut host_rcfg =
        RelayTransportConfig::new(relay_server.local_addr(), relay_id, SessionRole::Responder);
    host_rcfg.local_bind = loopback_ephemeral();
    let mut client_rcfg =
        RelayTransportConfig::new(relay_server.local_addr(), relay_id, SessionRole::Initiator);
    client_rcfg.local_bind = loopback_ephemeral();

    let host_transport = Arc::new(RelayMediaTransport::connect(host_rcfg, host_cipher).unwrap());
    let client_transport =
        Arc::new(RelayMediaTransport::connect(client_rcfg, client_cipher).unwrap());
    assert_eq!(host_transport.kind(), TransportKind::EncryptedRelay);
    assert_eq!(client_transport.kind(), TransportKind::EncryptedRelay);

    let reg_deadline = Instant::now() + Duration::from_secs(2);
    while relay_server.stats().registrations < 2 && Instant::now() < reg_deadline {
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(
        relay_server.stats().registrations >= 2,
        "both relay peers must register before streaming"
    );

    let sender_cfg = SenderConfig::new(width, height, fps, StreamMode::SharpDesktop);
    let recv_cfg = ReceiverConfig::new(width, height, fps, StreamMode::SharpDesktop);
    let mut sender = UspSender::with_transport(
        sender_cfg,
        Arc::clone(&host_transport) as Arc<dyn MediaDatagramTransport>,
        None,
        None,
    )
    .unwrap();
    let mut receiver = UspReceiver::with_transport(
        recv_cfg,
        Arc::clone(&client_transport) as Arc<dyn MediaDatagramTransport>,
        None,
    )
    .unwrap();

    // 1. Lossless desktop frame over WAN encrypted relay.
    let mut scene = DesktopScene::new(width, height, HybridPixelFormat::Bgra8);
    scene.render_ide(12, 3, false, None, None);
    let _ = sender
        .send_desktop_frame(scene.view(), &[], monotonic_now_us() as u32)
        .expect("send desktop over relay");
    let desk_rx = receiver
        .poll_frame(Duration::from_secs(2))
        .unwrap()
        .expect("desktop frame must arrive over relay");
    assert!(matches!(desk_rx, ReceivedFrame::Desktop { .. }));
    assert_eq!(
        count_pixel_errors(scene.pixels(), receiver.compositor().unwrap().framebuffer()),
        0,
        "lossless desktop frame must reconstruct bit-exact over E2E encrypted relay"
    );

    // 2. 16-byte hardware cursor move over WAN encrypted relay.
    let _ = sender
        .send_cursor_move(
            320,
            180,
            true,
            0x1122_3344_5566_7788,
            monotonic_now_us() as u32,
        )
        .expect("send cursor move over relay");
    let cur_rx = receiver
        .poll_frame(Duration::from_secs(2))
        .unwrap()
        .expect("cursor move must arrive over relay");
    assert!(matches!(
        cur_rx,
        ReceivedFrame::Cursor {
            x: 320,
            y: 180,
            visible: true,
            ..
        }
    ));

    // 3. 5ms low-latency audio frame over WAN encrypted relay.
    let pcm = synth_stereo_sine_pcm(AUDIO_SAMPLES_5MS as usize, 0);
    let _ = sender
        .send_audio_frame(&pcm, 2, AUDIO_SAMPLE_RATE_HZ, monotonic_now_us() as u32)
        .expect("send audio over relay");
    let aud_rx = receiver
        .poll_frame(Duration::from_secs(2))
        .unwrap()
        .expect("audio frame must arrive over relay");
    assert!(matches!(
        aud_rx,
        ReceivedFrame::Audio {
            is_plc: false,
            channels: 2,
            ..
        }
    ));

    let relay_stats = relay_server.stats();
    assert!(relay_stats.packets_forwarded >= 3);
    assert_eq!(client_transport.telemetry().rx_decrypt_failures, 0);

    sender.shutdown();
    receiver.shutdown();
    relay_server.shutdown();
}

#[test]
fn cpu_overload_breaker_still_settles_to_lossless_and_emits_zero_byte_idle() {
    let _guard = E2E_BENCH_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let width = 640u32;
    let height = 416u32;
    let fps = 60u32;
    let creds = test_credentials(97);

    let enc_cfg = EncodeConfig::low_latency(width, height, fps, VideoCodec::Hevc);
    let encoder = SyntheticVideoEncoder::new(enc_cfg).expect("synthetic encoder");
    let decoder =
        SyntheticVideoDecoder::new(DecodeConfig::low_latency(width, height, VideoCodec::Hevc))
            .expect("synthetic decoder");

    let mut sender_cfg = SenderConfig::new(width, height, fps, StreamMode::HybridAdaptive);
    sender_cfg.initial_mtu = 8952;
    // Deliberately aggressive breaker config (1 strike, 0 us budget) so the breaker trips
    // deterministically on the first motion frame even on fast release machines.
    sender_cfg.hybrid.cpu_overload.pass_budget_us = 0;
    sender_cfg.hybrid.cpu_overload.per_tile_budget_us = 0;
    sender_cfg.hybrid.cpu_overload.strike_limit = 1;
    sender_cfg.hybrid.cpu_overload.cooldown_ms = 60_000;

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
    // Frame 0: initial desktop frame -> trips breaker immediately.
    scene.render_ide(0, 0, false, None, Some(0));
    let _ = sender
        .send_desktop_frame(scene.view(), &[], monotonic_now_us() as u32)
        .unwrap();
    let _ = receiver.poll_frame(Duration::from_secs(1)).unwrap();

    // Frame 1: changed frame while breaker is tripped -> routes via HW video bypass and arms settle.
    scene.render_ide(0, 0, false, None, Some(1));
    let rep1 = sender
        .send_desktop_frame(scene.view(), &[], monotonic_now_us() as u32)
        .unwrap();
    assert!(!rep1.is_idle);
    let rx1 = receiver
        .poll_frame(Duration::from_secs(1))
        .unwrap()
        .expect("video bypass frame must arrive");
    assert!(matches!(rx1, ReceivedFrame::Video { .. }));

    // Frame 2: static frame -> runs lossless SettleRefine cleanly (0 pixel errors).
    let rep2 = sender
        .send_desktop_frame(scene.view(), &[], monotonic_now_us() as u32)
        .unwrap();
    assert!(!rep2.is_idle);
    let rx2 = receiver
        .poll_frame(Duration::from_secs(1))
        .unwrap()
        .expect("settle frame must arrive");
    assert!(matches!(rx2, ReceivedFrame::Desktop { .. }));
    assert_eq!(
        count_pixel_errors(scene.pixels(), receiver.compositor().unwrap().framebuffer()),
        0
    );

    // Frames 3..=6: still static while breaker is STILL tripped -> must emit 0-byte Idle frames
    // and NEVER ping-pong back to video/settle!
    for step in 3..=6 {
        let rep = sender
            .send_desktop_frame(scene.view(), &[], monotonic_now_us() as u32)
            .unwrap();
        assert!(
            rep.is_idle && rep.wire_bytes == 0,
            "step {step} static screen while CPU breaker is cooling down must emit 0-byte Idle"
        );
    }

    sender.shutdown();
    receiver.shutdown();
}

#[derive(Debug)]
struct CountingMockGpuSurface {
    width: u32,
    height: u32,
    bgra: Arc<Vec<u8>>,
    readbacks: Arc<std::sync::atomic::AtomicUsize>,
}

impl unbezel_stream_hw::FrameSurface for CountingMockGpuSurface {
    fn width(&self) -> u32 {
        self.width
    }

    fn height(&self) -> u32 {
        self.height
    }

    fn pixel_format(&self) -> unbezel_stream_hw::PixelFormat {
        unbezel_stream_hw::PixelFormat::Bgra8
    }

    fn native_handle(&self) -> unbezel_stream_hw::NativeSurfaceHandle {
        unbezel_stream_hw::NativeSurfaceHandle::WindowsDxgi {
            adapter_luid: 1,
            shared_handle: 1,
        }
    }

    fn read_bgra_into(&self, dst: &mut [u8]) -> unbezel_stream_hw::HwResult<()> {
        self.readbacks
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        dst[..self.bgra.len()].copy_from_slice(&self.bgra);
        Ok(())
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

#[derive(Debug)]
struct FastGpuMockVideoEncoder {
    cfg: EncodeConfig,
    frame_idx: u64,
    force_key: bool,
}

impl HardwareVideoEncoder for FastGpuMockVideoEncoder {
    fn config(&self) -> &EncodeConfig {
        &self.cfg
    }

    fn encode_frame(
        &mut self,
        frame: &unbezel_stream_hw::CapturedFrame,
    ) -> unbezel_stream_hw::HwResult<Vec<unbezel_stream_hw::EncodedSlice>> {
        let is_keyframe = self.force_key || self.frame_idx == 0;
        self.force_key = false;
        self.frame_idx += 1;
        // Compact synthetic Annex-B payload embedding frame_idx (~4 KB like real NVENC P-frame).
        let mut payload = vec![0u8; 4096];
        payload[0..4].copy_from_slice(&[0, 0, 0, 1]);
        payload[4..12].copy_from_slice(&self.frame_idx.to_le_bytes());
        Ok(vec![unbezel_stream_hw::EncodedSlice {
            frame_id: frame.frame_id,
            slice_id: 0,
            slice_count: 1,
            codec: self.cfg.codec,
            format: unbezel_stream_hw::BitstreamFormat::AnnexB,
            is_keyframe,
            is_ltr: is_keyframe,
            capture_ts_us: frame.capture_ts_us,
            encode_done_ts_us: monotonic_now_us(),
            encode_latency_us: 1_500,
            payload,
            parameter_sets: None,
        }])
    }

    fn force_keyframe(&mut self) {
        self.force_key = true;
    }

    fn set_bitrate(&mut self, bitrate_bps: u32) -> unbezel_stream_hw::HwResult<()> {
        self.cfg.bitrate_bps = bitrate_bps;
        Ok(())
    }

    fn flush(&mut self) -> unbezel_stream_hw::HwResult<Vec<unbezel_stream_hw::EncodedSlice>> {
        Ok(Vec::new())
    }

    fn is_hardware_accelerated(&self) -> bool {
        true
    }
}

#[derive(Debug)]
struct FastGpuMockVideoDecoder {
    cfg: DecodeConfig,
    readbacks: Arc<std::sync::atomic::AtomicUsize>,
    lossy_fill: Arc<Vec<u8>>,
}

impl HardwareVideoDecoder for FastGpuMockVideoDecoder {
    fn config(&self) -> &DecodeConfig {
        &self.cfg
    }

    fn decode_slice(
        &mut self,
        slice: &unbezel_stream_hw::EncodedSlice,
    ) -> unbezel_stream_hw::HwResult<Option<unbezel_stream_hw::DecodedFrame>> {
        let surface = Arc::new(CountingMockGpuSurface {
            width: self.cfg.width,
            height: self.cfg.height,
            bgra: Arc::clone(&self.lossy_fill),
            readbacks: Arc::clone(&self.readbacks),
        });
        Ok(Some(unbezel_stream_hw::DecodedFrame {
            frame_id: slice.frame_id,
            capture_ts_us: slice.capture_ts_us,
            decode_done_ts_us: monotonic_now_us(),
            decode_latency_us: 800,
            width: self.cfg.width,
            height: self.cfg.height,
            pixel_format: unbezel_stream_hw::PixelFormat::Bgra8,
            surface,
        }))
    }

    fn flush(&mut self) -> unbezel_stream_hw::HwResult<Vec<unbezel_stream_hw::DecodedFrame>> {
        Ok(Vec::new())
    }

    fn is_hardware_accelerated(&self) -> bool {
        true
    }
}

#[test]
fn ultrawide_3440x1440_hybrid_drag_and_progressive_settle_never_exhausts_pool() {
    run_ultrawide_settle(false);
}

#[test]
fn ultrawide_settle_in_memory() {
    run_ultrawide_settle(true);
}

#[allow(clippy::too_many_lines)]
fn run_ultrawide_settle(in_memory: bool) {
    use unbezel_stream_transport::{
        InMemoryQuicDatagramPair, QuicDatagramConfig, QuicDatagramFallback,
    };

    let _guard = E2E_BENCH_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let width = 3440u32;
    let height = 1440u32;
    let fps = 60u32;
    let creds = test_credentials(109);

    let sender_readbacks = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let receiver_readbacks = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let lossy_fill = Arc::new(vec![0x2Au8; (width as usize) * (height as usize) * 4]);

    let enc = Box::new(FastGpuMockVideoEncoder {
        cfg: EncodeConfig::low_latency(width, height, fps, VideoCodec::Hevc),
        frame_idx: 0,
        force_key: true,
    });
    let dec = Box::new(FastGpuMockVideoDecoder {
        cfg: DecodeConfig::low_latency(width, height, VideoCodec::Hevc),
        readbacks: Arc::clone(&receiver_readbacks),
        lossy_fill,
    });

    // Production-representative config (default pool_capacity=2048, reassembler_slots=64,
    // 1452B Ethernet MTU, progressive budgeted settle).
    let mut sender_cfg = SenderConfig::new(width, height, fps, StreamMode::HybridAdaptive);
    sender_cfg.initial_mtu = 1452;
    sender_cfg.hybrid.classifier.settle_delay_frames = 4;
    sender_cfg.hybrid.classifier.max_settle_tiles_per_frame = 24;
    sender_cfg.hybrid.classifier.defer_settle_during_motion = true;

    let mut recv_cfg = ReceiverConfig::new(width, height, fps, StreamMode::HybridAdaptive);
    recv_cfg.max_symbol_bytes = 1500;
    // On Windows runners without `timeBeginPeriod(1)`, the 15.625 ms OS timer tick exceeds LAN's
    // 15 ms `hybrid_reorder_timeout()`. Keep sender on `LinkProfile::Lan` while using `WanRelay`'s
    // 40 ms receiver reorder budget so transient CI timer ticks or loopback NACK round-trips do
    // not force spurious desync across 52 sequential settle batches.
    recv_cfg.cc.profile = LinkProfile::WanRelay;

    let (mut sender, mut receiver) = if in_memory {
        let (tx, rx) = InMemoryQuicDatagramPair::connected(2048, 1452);
        let transport = |side| {
            Arc::new(QuicDatagramFallback::new(
                side,
                QuicDatagramConfig {
                    pool_capacity: 2048,
                    pool_buf_size: 1500,
                },
                None,
            )) as Arc<dyn MediaDatagramTransport>
        };
        (
            UspSender::with_transport(sender_cfg, transport(tx), None, Some(enc)).unwrap(),
            UspReceiver::with_transport(recv_cfg, transport(rx), Some(dec)).unwrap(),
        )
    } else {
        bind_loopback_pair(&sender_cfg, &recv_cfg, &creds, Some(enc), Some(dec))
    };

    // Synthesize a realistic 3440x1440 desktop frame with crisp text/window regions.
    let mut desktop_bgra = vec![0u8; (width as usize) * (height as usize) * 4];
    for y in 0..height {
        let row_off = (y as usize) * (width as usize) * 4;
        for x in 0..width {
            let off = row_off + (x as usize) * 4;
            let in_window = (400..2200).contains(&x) && (160..1260).contains(&y);
            let px = if in_window {
                if (x % 13 == 0) && (y % 18 < 10) {
                    [235, 225, 215, 255]
                } else {
                    [34, 38, 48, 255]
                }
            } else {
                [245, 240, 232, 255]
            };
            desktop_bgra[off..off + 4].copy_from_slice(&px);
        }
    }
    let desktop_arc = Arc::new(desktop_bgra);

    let make_gpu_frame = |fid: u64, dirty_rects: Vec<unbezel_stream_hw::DirtyRect>| {
        unbezel_stream_hw::CapturedFrame {
            frame_id: fid,
            capture_ts_us: monotonic_now_us(),
            width,
            height,
            pixel_format: unbezel_stream_hw::PixelFormat::Bgra8,
            dirty_rects,
            move_rects: Vec::new(),
            surface: Arc::new(CountingMockGpuSurface {
                width,
                height,
                bgra: Arc::clone(&desktop_arc),
                readbacks: Arc::clone(&sender_readbacks),
            }),
            is_idle: false,
        }
    };

    // Frame 0 (initial 3440x1440 frame): must take zero-copy GPU fast path (0 readbacks!).
    let f0 = make_gpu_frame(0, Vec::new());
    let rep0 = sender
        .send_captured_frame(&f0)
        .expect("initial 3440x1440 frame must succeed");
    assert!(rep0.is_keyframe);
    assert_eq!(
        sender_readbacks.load(std::sync::atomic::Ordering::SeqCst),
        0
    );
    let rx0 = receiver
        .poll_frame(Duration::from_secs(2))
        .expect("poll initial video frame")
        .expect("initial video frame must arrive");
    assert!(matches!(rx0, ReceivedFrame::Video { .. }));
    // Lazy compositor sync: 0 receiver GPU->CPU readbacks during pure video motion!
    assert_eq!(
        receiver_readbacks.load(std::sync::atomic::Ordering::SeqCst),
        0
    );

    // Frames 1..=12 (window drag covering 35% of screen): 0 readbacks, 0 errors, 0 settle storm!
    let drag_rect = vec![unbezel_stream_hw::DirtyRect::new(400, 160, 1800, 1000)];
    let mut last_frame = f0;
    for fid in 1u64..=12 {
        let f = make_gpu_frame(fid, drag_rect.clone());
        let rep = sender
            .send_captured_frame(&f)
            .expect("window drag frame must never exhaust pool or fail");
        assert!(!rep.is_idle);
        assert_eq!(
            rep.damage_tile_count, 0,
            "drag frame must route via GPU video"
        );
        let rx = receiver
            .poll_frame(Duration::from_secs(2))
            .expect("poll drag video frame")
            .expect("drag video frame must arrive");
        assert!(matches!(rx, ReceivedFrame::Video { .. }));
        last_frame = f;
    }
    assert_eq!(
        sender_readbacks.load(std::sync::atomic::Ordering::SeqCst),
        0,
        "window dragging must perform ZERO GPU->CPU readbacks"
    );
    assert_eq!(
        receiver_readbacks.load(std::sync::atomic::Ordering::SeqCst),
        0,
        "receiver must perform ZERO eager compositor sync readbacks during video drag"
    );
    assert!(sender.has_pending_settle());

    // Drag stops: first 3 idle ticks (< settle_delay_frames=4) emit 0 bytes & 0 readbacks!
    for step in 1..=3 {
        let opt = sender
            .tick_pending_settle(&last_frame)
            .expect("debounce tick");
        assert!(opt.is_none(), "debounce tick {step} must emit 0 bytes");
        assert_eq!(
            sender_readbacks.load(std::sync::atomic::Ordering::SeqCst),
            0
        );
    }

    // Subsequent stationary ticks perform ONE single sender GPU readback, then progressively emit
    // small <= 24-tile chunks (1 FEC block each!) until all 54x23=1242 tiles settle losslessly!
    let mut settle_batches = 0usize;
    let mut max_blocks_per_tick = 0usize;
    let mut os_single_pkt_drops = 0usize;
    let mut needs_keyframe_recovery = false;
    while sender.has_pending_settle() {
        let rep = sender
            .tick_pending_settle(&last_frame)
            .expect("progressive settle tick must succeed")
            .expect("settle tick must emit budgeted chunk");
        assert!(rep.damage_tile_count > 0);
        if !needs_keyframe_recovery {
            max_blocks_per_tick = max_blocks_per_tick.max(rep.blocks_sent);
        }
        settle_batches += 1;

        if in_memory {
            poll_desktop(&mut sender, &mut receiver, rep, settle_batches);
        } else if needs_keyframe_recovery {
            // After an OS loopback drop of a 1-packet settle batch, advance real USP gap-detection
            // + REQUEST_KEYFRAME recovery until the receiver commits a clean keyframe.
            if try_poll_desktop(&mut sender, &mut receiver, rep, Duration::from_millis(250))
                .is_some()
            {
                needs_keyframe_recovery = false;
            }
        } else if try_poll_desktop(&mut sender, &mut receiver, rep, Duration::from_millis(400))
            .is_none()
        {
            if is_os_loopback_single_packet_drop(&sender, &receiver, &rep)
                && os_single_pkt_drops < 2
            {
                os_single_pkt_drops += 1;
                needs_keyframe_recovery = true;
            } else {
                poll_desktop(&mut sender, &mut receiver, rep, settle_batches);
            }
        }
        assert!(settle_batches <= 80, "progressive settle failed to finish");
    }

    if needs_keyframe_recovery {
        // Complete real USP keyframe recovery if the OS dropped a 1-packet settle chunk right
        // before settle finished. Uses the already-cached desktop buffer (0 extra GPU readbacks).
        sender.request_keyframe();
        let view = unbezel_stream::HybridFrameView::new(
            &desktop_arc,
            width,
            height,
            HybridPixelFormat::Bgra8,
        )
        .expect("recovery desktop view");
        let rep = sender
            .send_desktop_frame(view, &[], monotonic_now_us() as u32)
            .expect("send recovery desktop keyframe");
        assert!(rep.is_keyframe);
        poll_desktop(&mut sender, &mut receiver, rep, settle_batches + 1);
    }

    assert_eq!(
        sender.transport().pool().stats().exhausted_count,
        0,
        "sender packet pool must never exhaust during 3440x1440 progressive settle"
    );
    assert_eq!(
        receiver.transport().pool().stats().exhausted_count,
        0,
        "receiver packet pool must never exhaust during 3440x1440 progressive settle"
    );
    assert_eq!(
        sender_readbacks.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "progressive settle over 1242 tiles must perform ONLY 1 GPU->CPU readback total"
    );
    assert_eq!(
        receiver_readbacks.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "receiver lazy compositor sync must materialize deferred video surface ONLY ONCE"
    );
    if os_single_pkt_drops == 0 {
        assert_eq!(
            max_blocks_per_tick, 1,
            "every progressive desktop settle chunk must fit in 1 single FEC block"
        );
    }
    assert_eq!(
        count_pixel_errors(&desktop_arc, receiver.compositor().unwrap().framebuffer()),
        0,
        "3440x1440 progressive SettleRefine must converge to exact 0 pixel errors"
    );

    sender.shutdown();
    receiver.shutdown();
}

#[test]
fn opus_audio_red_recovers_single_packet_drop_in_zero_rtt_without_plc() {
    let _guard = E2E_BENCH_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let creds = test_credentials(241);
    let placeholder = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 9);
    let tx_cipher = creds.derive_cipher(SessionRole::Initiator).unwrap();
    let rx_cipher = creds.derive_cipher(SessionRole::Responder).unwrap();

    let mut tx_udp_cfg = UdpTransportConfig::new(loopback_ephemeral(), placeholder);
    tx_udp_cfg.pool_capacity = 256;
    tx_udp_cfg.pool_buf_size = LAN_JUMBO_MTU_BYTES;
    let tx_udp = Arc::new(UdpMediaTransport::bind(tx_udp_cfg, tx_cipher).unwrap());

    let mut rx_udp_cfg = UdpTransportConfig::new(loopback_ephemeral(), tx_udp.local_addr());
    rx_udp_cfg.pool_capacity = 256;
    rx_udp_cfg.pool_buf_size = LAN_JUMBO_MTU_BYTES;
    let rx_udp = Arc::new(UdpMediaTransport::bind(rx_udp_cfg, rx_cipher).unwrap());
    tx_udp.set_peer_addr(rx_udp.local_addr());

    let chaos = Arc::new(ChaosTransport::new(
        Arc::clone(&tx_udp) as Arc<dyn MediaDatagramTransport>,
        ChaosDropConfig::default(),
    ));

    let mut tx_cfg = SenderConfig::new(64, 64, 60, StreamMode::SharpDesktop);
    tx_cfg.enable_audio_red = true;
    let rx_cfg = ReceiverConfig::new(64, 64, 60, StreamMode::SharpDesktop);

    let mut sender = UspSender::with_transport(
        tx_cfg,
        Arc::clone(&chaos) as Arc<dyn MediaDatagramTransport>,
        None,
        None,
    )
    .unwrap();
    let mut receiver = UspReceiver::with_transport(
        rx_cfg,
        Arc::clone(&rx_udp) as Arc<dyn MediaDatagramTransport>,
        None,
    )
    .unwrap();

    assert_eq!(sender.audio_codec(), AudioCodecTag::Opus);
    assert!(sender.audio_red_enabled());

    let frames = AUDIO_SAMPLES_5MS as usize;
    let mut cursor = 0usize;

    // Warm up 2 clean frames (seq 0, 1).
    for i in 0..2u32 {
        let pcm = synth_stereo_sine_pcm(frames, cursor);
        cursor += frames;
        let rep = sender
            .send_audio_frame(&pcm, 2, AUDIO_SAMPLE_RATE_HZ, 10_000 + i * 5_000)
            .expect("send clean opus frame");
        assert_eq!(rep.codec, AudioCodecTag::Opus);
        let rx = receiver
            .poll_frame(Duration::from_secs(1))
            .unwrap()
            .expect("clean audio frame");
        assert!(matches!(rx, ReceivedFrame::Audio { is_plc: false, .. }));
    }

    // Drop seq 2 completely on the wire.
    chaos.set_config(ChaosDropConfig {
        random_loss_rate: 1.0,
        ..ChaosDropConfig::default()
    });
    let dropped_pcm = synth_stereo_sine_pcm(frames, cursor);
    cursor += frames;
    let _ = sender
        .send_audio_frame(&dropped_pcm, 2, AUDIO_SAMPLE_RATE_HZ, 20_000)
        .expect("send dropped opus frame");

    // Restore link and send seq 3 (which embeds seq 2 via Audio RED).
    chaos.set_config(ChaosDropConfig::default());
    let next_pcm = synth_stereo_sine_pcm(frames, cursor);
    let _ = sender
        .send_audio_frame(&next_pcm, 2, AUDIO_SAMPLE_RATE_HZ, 25_000)
        .expect("send RED-bearing opus frame");

    // Receiver must emit BOTH seq 2 (recovered via RED, is_plc == false!) and seq 3!
    let f2 = receiver
        .poll_frame(Duration::from_secs(1))
        .unwrap()
        .expect("seq 2 recovered via Audio RED");
    let f3 = receiver
        .poll_frame(Duration::from_secs(1))
        .unwrap()
        .expect("seq 3 decoded");

    assert!(
        matches!(
            f2,
            ReceivedFrame::Audio {
                seq: 2,
                is_plc: false,
                ..
            }
        ),
        "dropped seq 2 must recover cleanly via Audio RED without PLC, got {f2:?}"
    );
    assert!(
        matches!(
            f3,
            ReceivedFrame::Audio {
                seq: 3,
                is_plc: false,
                ..
            }
        ),
        "seq 3 must decode cleanly after RED recovery, got {f3:?}"
    );
    assert_eq!(receiver.audio_red_recovered(), 1);

    sender.shutdown();
    receiver.shutdown();
}

#[test]
fn hybrid_roi_video_compositing_preserves_static_sharp_tiles_during_partial_motion() {
    let _guard = E2E_BENCH_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let width = 640u32;
    let height = 416u32;
    let fps = 60u32;
    let creds = test_credentials(242);

    let enc = Box::new(
        SyntheticVideoEncoder::new(EncodeConfig::low_latency(
            width,
            height,
            fps,
            VideoCodec::Hevc,
        ))
        .unwrap(),
    );
    let dec = Box::new(
        SyntheticVideoDecoder::new(DecodeConfig::low_latency(width, height, VideoCodec::Hevc))
            .unwrap(),
    );

    let mut tx_cfg = SenderConfig::new(width, height, fps, StreamMode::HybridAdaptive);
    tx_cfg.initial_mtu = 8952;
    let mut rx_cfg = ReceiverConfig::new(width, height, fps, StreamMode::HybridAdaptive);
    rx_cfg.max_symbol_bytes = 8952;

    let (mut sender, mut receiver) =
        bind_loopback_pair(&tx_cfg, &rx_cfg, &creds, Some(enc), Some(dec));

    let mut scene = DesktopScene::new(width, height, HybridPixelFormat::Bgra8);
    let mut saw_roi_video = false;
    let mut saw_roi_cleared_after_settle = false;

    for step in 0..=22u32 {
        let vf = step.min(12);
        scene.render_ide(0, 0, false, None, Some(vf));
        let rep = sender
            .send_desktop_frame(scene.view(), &[], 10_000 + step * 16_667)
            .expect("send HybridAdaptive frame");
        if rep.is_idle {
            continue;
        }
        let mut got_any = false;
        while let Some(ev) = receiver
            .poll_frame(Duration::from_millis(if got_any { 10 } else { 400 }))
            .unwrap()
        {
            got_any = true;
            if matches!(ev, ReceivedFrame::Video { .. })
                && let Some((mask, cols, rows, tile_size)) = receiver.hybrid_roi_mask()
            {
                assert_eq!(tile_size, 64);
                let total_tiles = (cols * rows) as usize;
                let video_tiles = mask.iter().filter(|&&m| m != 0).count();
                let sharp_tiles = total_tiles - video_tiles;
                assert!(
                    video_tiles > 0 && sharp_tiles > 0,
                    "partial video pane must keep surrounding IDE text tiles sharp (video={video_tiles}, sharp={sharp_tiles})"
                );
                saw_roi_video = true;
            }
            if step >= 13
                && matches!(ev, ReceivedFrame::Desktop { .. })
                && receiver.hybrid_roi_mask().is_none()
            {
                saw_roi_cleared_after_settle = true;
            }
        }
    }
    assert!(
        saw_roi_video,
        "partial-screen video pane in IDE must advertise a sub-screen hybrid ROI mask while preserving sharp UI tiles"
    );
    assert!(
        saw_roi_cleared_after_settle,
        "returning to static desktop settle must clear active hybrid ROI mask"
    );

    sender.shutdown();
    receiver.shutdown();
}

#[test]
#[allow(clippy::too_many_lines)]
fn hybrid_roi_to_fullscreen_video_and_back_to_desktop_has_zero_pixel_errors() {
    let _guard = E2E_BENCH_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let width = 640u32;
    let height = 416u32;
    let fps = 60u32;
    let creds = test_credentials(243);

    let enc = Box::new(
        SyntheticVideoEncoder::new(EncodeConfig::low_latency(
            width,
            height,
            fps,
            VideoCodec::Hevc,
        ))
        .unwrap(),
    );
    let dec = Box::new(
        SyntheticVideoDecoder::new(DecodeConfig::low_latency(width, height, VideoCodec::Hevc))
            .unwrap(),
    );

    let mut tx_cfg = SenderConfig::new(width, height, fps, StreamMode::HybridAdaptive);
    tx_cfg.initial_mtu = 8952;
    let mut rx_cfg = ReceiverConfig::new(width, height, fps, StreamMode::HybridAdaptive);
    rx_cfg.max_symbol_bytes = 8952;

    let (mut sender, mut receiver) =
        bind_loopback_pair(&tx_cfg, &rx_cfg, &creds, Some(enc), Some(dec));

    let mut scene = DesktopScene::new(width, height, HybridPixelFormat::Bgra8);
    let mut saw_roi_video = false;
    let mut saw_fullscreen_video_cleared_roi = false;

    // Phase 1 (steps 0..=8): partial-screen video pane triggers Hybrid ROI mask.
    for step in 0..=8u32 {
        scene.render_ide(0, 0, false, None, Some(step));
        let rep = sender
            .send_desktop_frame(scene.view(), &[], 10_000 + step * 16_667)
            .unwrap();
        if rep.is_idle {
            continue;
        }
        let mut got_any = false;
        while let Some(ev) = receiver
            .poll_frame(Duration::from_millis(if got_any { 10 } else { 400 }))
            .unwrap()
        {
            got_any = true;
            if matches!(ev, ReceivedFrame::Video { .. }) && receiver.hybrid_roi_mask().is_some() {
                saw_roi_video = true;
            }
        }
    }
    assert!(saw_roi_video, "phase 1 must engage partial hybrid ROI");

    // Phase 2 (steps 9..=11): full-screen high-entropy motion forces full-screen video (no ROI).
    // Receiver MUST clear `hybrid_roi_mask()` immediately on the full-screen video frame!
    let mut full_motion = vec![0u8; (width * height * 4) as usize];
    for step in 9..=11u32 {
        for y in 0..height as usize {
            for x in 0..width as usize {
                let off = (y * width as usize + x) * 4;
                let seed = ((x as u32).wrapping_mul(2_654_435_761)
                    ^ (y as u32).wrapping_mul(2_246_822_519)
                    ^ step.wrapping_mul(3_266_489_917))
                .rotate_left(7);
                full_motion[off] = (seed & 0xFF) as u8;
                full_motion[off + 1] = ((seed >> 8) & 0xFF) as u8;
                full_motion[off + 2] = ((seed >> 16) & 0xFF) as u8;
                full_motion[off + 3] = 255;
            }
        }
        let view = unbezel_stream::HybridFrameView {
            pixels: &full_motion,
            width,
            height,
            stride: (width as usize) * 4,
            format: HybridPixelFormat::Bgra8,
        };
        let rep = sender
            .send_desktop_frame(view, &[], 10_000 + step * 16_667)
            .unwrap();
        if rep.is_idle {
            continue;
        }
        let mut got_any = false;
        while let Some(ev) = receiver
            .poll_frame(Duration::from_millis(if got_any { 10 } else { 400 }))
            .unwrap()
        {
            got_any = true;
            if matches!(ev, ReceivedFrame::Video { .. }) && receiver.hybrid_roi_mask().is_none() {
                saw_fullscreen_video_cleared_roi = true;
            }
        }
    }
    assert!(
        saw_fullscreen_video_cleared_roi,
        "full-screen motion after ROI must clear hybrid_roi_mask immediately"
    );

    // Phase 3 (steps 12..=26): stop motion and let SettleRefine + sparse edits return to Desktop.
    // Final receiver compositor framebuffer MUST match sender pixels with 0 pixel errors!
    scene.render_ide(80, 6, false, None, Some(11));
    for step in 12..=26u32 {
        let rep = sender
            .send_desktop_frame(scene.view(), &[], 10_000 + step * 16_667)
            .unwrap();
        if rep.is_idle {
            continue;
        }
        let mut got_any = false;
        while let Some(_ev) = receiver
            .poll_frame(Duration::from_millis(if got_any { 10 } else { 400 }))
            .unwrap()
        {
            got_any = true;
        }
    }
    let rx_fb = receiver.compositor().unwrap().framebuffer();
    assert_eq!(
        rx_fb,
        scene.pixels(),
        "compositor after ROI -> full-screen video -> desktop settle must match ground truth bit-for-bit"
    );

    sender.shutdown();
    receiver.shutdown();
}
