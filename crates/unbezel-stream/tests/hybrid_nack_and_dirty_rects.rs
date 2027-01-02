//! Integration tests covering:
//! 1. Part A: `UspSender::send_captured_frame` dirty-rect partial readback (`read_bgra_rects_into`)
//!    and partial tile hashing wiring + safe full-frame fallbacks (initial frame, `move_rects`,
//!    empty `dirty_rects`, keyframe request, WAN backoff deferral).
//! 2. Part B: Hybrid desktop selective NACK retransmission (`ControlSync::Nack`) with FEC
//!    `parity_m = 0`:
//!    - Single-packet middle drop and tail-packet drop recovering without keyframe/desync.
//!    - Dropped 1-packet `BlitOp` recovering cleanly before its accompanying `DamageTile`.
//!    - `> 64`-packet hybrid frame (`data_k >= 73`) over REAL AES-128-GCM `MediaCipher` +
//!      64-packet `ReplayWindow`, verifying both `< 64` and `>= 64` NACK bitmaps, fresh monotonic
//!      `packet_seq` & unique deterministic AEAD nonces, zero replay rejects, and zero pixel errors.
//!    - Bounded receiver NACK retries falling back cleanly to `REQUEST_KEYFRAME` when retransmits
//!      are also lost.

use std::any::Any;
use std::collections::HashSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use unbezel_stream::{
    CapturedFrame, CipherSuite, FrameSurface, HybridFrameView, HybridPixelFormat, LinkProfile,
    MediaDatagramTransport, ReceivedFrame, ReceiverConfig, SenderConfig, SessionCredentials,
    StreamMode, UspReceiver, UspSender,
};
use unbezel_stream_hw::{DirtyRect, HwResult, MoveRect, NativeSurfaceHandle, PixelFormat};
use unbezel_stream_proto::{
    CONTROL_SYNC_LEN, CodecMode, ControlSync, FEEDBACK_ACK_LEN, FeedbackAck, FeedbackFlags,
    HEADER_LEN, PacketFlags, PacketHeader, PacketType, build_aead_nonce, decode_control_sync,
    decode_feedback_ack, decode_header, encode_control_sync_into, encode_feedback_ack_into,
    seq_is_newer,
};
use unbezel_stream_transport::{
    InMemoryQuicDatagramPair, PacketBuf, PacketPool, QuicDatagramBackend, QuicDatagramConfig,
    QuicDatagramFallback, ReceivedPacket, SessionRole, TelemetrySnapshot, TransportError,
    TransportKind, UdpMediaTransport, UdpTransportConfig,
};

fn test_creds(seed: u8) -> SessionCredentials {
    SessionCredentials::new(
        [seed.wrapping_mul(31).wrapping_add(7); 32],
        [seed.wrapping_mul(17).wrapping_add(3); 16],
        0,
    )
    .unwrap()
    .with_cipher_suite(CipherSuite::Aes128Gcm)
}

fn fill_high_entropy_pattern(buf: &mut [u8], seed: u32) {
    let mut x = seed;
    for px in buf.as_chunks_mut::<4>().0 {
        x = x.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        px.copy_from_slice(&x.to_le_bytes());
        px[3] = 255;
    }
}

/// Busy-waits for `dur` without invoking OS timer sleep (`thread::sleep` / `Condvar::wait_timeout`).
///
/// On Windows runners without `timeBeginPeriod(1)`, the default 15.625 ms OS timer tick can round
/// 2–5 ms sleeps past `UspReceiver`'s 15 ms LAN `hybrid_reorder_timeout()`, causing premature
/// desync/keyframe fallback before the 3 ms hybrid NACK stall/retry window finishes.
fn wait_precise(dur: Duration) {
    let start = Instant::now();
    while start.elapsed() < dur {
        std::hint::spin_loop();
    }
}

#[derive(Debug)]
struct CountingRectSurface {
    width: u32,
    height: u32,
    bgra: Vec<u8>,
    full_reads: Arc<AtomicUsize>,
    partial_reads: Arc<AtomicUsize>,
}

impl FrameSurface for CountingRectSurface {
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
        self.full_reads.fetch_add(1, Ordering::Relaxed);
        dst[..self.bgra.len()].copy_from_slice(&self.bgra);
        Ok(())
    }
    fn read_bgra_rects_into(&self, dst: &mut [u8], rects: &[DirtyRect]) -> HwResult<()> {
        self.partial_reads.fetch_add(1, Ordering::Relaxed);
        let stride = (self.width as usize) * 4;
        for rect in rects {
            let Some(clamped) = rect.clamp_to(self.width, self.height) else {
                continue;
            };
            let x_off = (clamped.x as usize) * 4;
            let row_bytes = (clamped.width as usize) * 4;
            for y in clamped.y..clamped.y + clamped.height {
                let off = (y as usize) * stride + x_off;
                dst[off..off + row_bytes].copy_from_slice(&self.bgra[off..off + row_bytes]);
            }
        }
        Ok(())
    }
    fn as_any(&self) -> &dyn Any {
        self
    }
}

#[derive(Debug)]
struct BackpressureMockTransport {
    inner: Arc<QuicDatagramFallback<InMemoryQuicDatagramPair>>,
    busy: AtomicBool,
}

impl MediaDatagramTransport for BackpressureMockTransport {
    fn kind(&self) -> TransportKind {
        TransportKind::EncryptedRelay
    }
    fn pool(&self) -> &PacketPool {
        self.inner.pool()
    }
    fn max_datagram_payload(&self) -> usize {
        self.inner.max_datagram_payload()
    }
    fn active_mtu(&self) -> usize {
        self.inner.active_mtu()
    }
    fn tx_queue_len(&self) -> usize {
        if self.busy.load(Ordering::Relaxed) {
            250
        } else {
            0
        }
    }
    fn send_packet(&self, packet: PacketBuf) -> Result<(), TransportError> {
        self.inner.send_packet(packet)
    }
    fn try_recv_packet(&self) -> Result<Option<ReceivedPacket>, TransportError> {
        self.inner.try_recv_packet()
    }
    fn recv_packet_timeout(
        &self,
        timeout: Duration,
    ) -> Result<Option<ReceivedPacket>, TransportError> {
        self.inner.recv_packet_timeout(timeout)
    }
    fn try_recv_batch(
        &self,
        out: &mut Vec<ReceivedPacket>,
        max: usize,
    ) -> Result<usize, TransportError> {
        self.inner.try_recv_batch(out, max)
    }
    fn telemetry(&self) -> TelemetrySnapshot {
        self.inner.telemetry()
    }
    fn shutdown(&self) {
        self.inner.shutdown();
    }
}

#[test]
#[allow(clippy::too_many_lines)]
fn sender_uses_partial_readback_for_sparse_dirty_rects_and_falls_back_safely() {
    let w = 256u32;
    let h = 192u32;
    let (tx_pair, rx_pair) = InMemoryQuicDatagramPair::connected(512, 1500);
    let inner_tx = Arc::new(QuicDatagramFallback::new(
        tx_pair,
        QuicDatagramConfig::default(),
        None,
    ));
    let tx_transport = Arc::new(BackpressureMockTransport {
        inner: inner_tx,
        busy: AtomicBool::new(false),
    });
    let rx_transport = Arc::new(QuicDatagramFallback::new(
        rx_pair,
        QuicDatagramConfig::default(),
        None,
    ));

    let mut scfg = SenderConfig::new(w, h, 60, StreamMode::SharpDesktop);
    scfg.cc.profile = LinkProfile::WanRelay;
    scfg.max_fec_parity_m = 0;
    let mut sender = UspSender::with_transport(
        scfg,
        Arc::clone(&tx_transport) as Arc<dyn MediaDatagramTransport>,
        None,
        None,
    )
    .unwrap();
    let mut rcfg = ReceiverConfig::new(w, h, 60, StreamMode::SharpDesktop);
    rcfg.max_symbol_bytes = 1500;
    let mut receiver = UspReceiver::with_transport(rcfg, rx_transport, None).unwrap();

    let full_reads = Arc::new(AtomicUsize::new(0));
    let partial_reads = Arc::new(AtomicUsize::new(0));
    let mut buf = vec![0x20u8; (w * h * 4) as usize];

    let make_captured = |fid: u64,
                         pixels: &[u8],
                         dirty_rects: Vec<DirtyRect>,
                         move_rects: Vec<MoveRect>| CapturedFrame {
        frame_id: fid,
        capture_ts_us: fid * 16_666,
        width: w,
        height: h,
        pixel_format: PixelFormat::Bgra8,
        dirty_rects,
        move_rects,
        surface: Arc::new(CountingRectSurface {
            width: w,
            height: h,
            bgra: pixels.to_vec(),
            full_reads: Arc::clone(&full_reads),
            partial_reads: Arc::clone(&partial_reads),
        }),
        is_idle: false,
    };

    // Frame 0: initial keyframe MUST use full `read_bgra_into`.
    let r0 = sender
        .send_captured_frame(&make_captured(
            0,
            &buf,
            vec![DirtyRect::new(0, 0, 32, 32)],
            vec![],
        ))
        .unwrap();
    assert!(r0.is_keyframe);
    assert_eq!(full_reads.load(Ordering::Relaxed), 1);
    assert_eq!(partial_reads.load(Ordering::Relaxed), 0);
    assert!(matches!(
        receiver.poll_frame(Duration::ZERO).unwrap(),
        Some(ReceivedFrame::Desktop { .. })
    ));
    assert_eq!(receiver.compositor().unwrap().framebuffer(), buf.as_slice());

    // Frames 1..=4: sparse edits with dirty_rects & empty move_rects MUST use `read_bgra_rects_into`!
    for step in 1u64..=4 {
        let dirty = DirtyRect::new((step as u32) * 32, 32, 24, 24);
        for y in dirty.y..dirty.y + dirty.height {
            for x in dirty.x..dirty.x + dirty.width {
                let off = ((y * w + x) * 4) as usize;
                buf[off] = (step as u8).wrapping_mul(41);
                buf[off + 1] = 0xCC;
                buf[off + 2] = 0x44;
                buf[off + 3] = 0xFF;
            }
        }
        let rep = sender
            .send_captured_frame(&make_captured(step, &buf, vec![dirty], vec![]))
            .unwrap();
        assert!(!rep.is_idle && !rep.is_keyframe);
        assert!(matches!(
            receiver.poll_frame(Duration::from_millis(5)).unwrap(),
            Some(ReceivedFrame::Desktop { .. })
        ));
        assert_eq!(
            receiver.compositor().unwrap().framebuffer(),
            buf.as_slice(),
            "step {step} compositor mismatch after partial readback + partial hash"
        );
    }
    assert_eq!(full_reads.load(Ordering::Relaxed), 1);
    assert_eq!(partial_reads.load(Ordering::Relaxed), 4);

    // Frame 5: non-empty `move_rects` MUST fall back to full `read_bgra_into`.
    let rep5 = sender
        .send_captured_frame(&make_captured(
            5,
            &buf,
            vec![DirtyRect::new(0, 0, 32, 32)],
            vec![MoveRect::new(0, 0, 0, 16, 64, 64)],
        ))
        .unwrap();
    let _ = rep5;
    assert_eq!(full_reads.load(Ordering::Relaxed), 2);
    assert_eq!(partial_reads.load(Ordering::Relaxed), 4);

    // Frame 6: empty `dirty_rects` MUST fall back to full `read_bgra_into`.
    let _ = sender
        .send_captured_frame(&make_captured(6, &buf, vec![], vec![]))
        .unwrap();
    assert_eq!(full_reads.load(Ordering::Relaxed), 3);

    // Frame 7: pending keyframe MUST fall back to full `read_bgra_into`.
    sender.request_keyframe();
    let rep7 = sender
        .send_captured_frame(&make_captured(
            7,
            &buf,
            vec![DirtyRect::new(0, 0, 16, 16)],
            vec![],
        ))
        .unwrap();
    assert!(rep7.is_keyframe);
    assert_eq!(full_reads.load(Ordering::Relaxed), 4);
    assert!(matches!(
        receiver.poll_frame(Duration::ZERO).unwrap(),
        Some(ReceivedFrame::Desktop { .. })
    ));

    // Frame 8 deferred under WAN backpressure with edit in R1; Frame 9 arrives with edit in R2
    // only in `dirty_rects`: sender MUST fall back to full readback+scan so R1 is NOT lost!
    let r1 = DirtyRect::new(16, 128, 16, 16);
    for y in r1.y..r1.y + r1.height {
        for x in r1.x..r1.x + r1.width {
            let off = ((y * w + x) * 4) as usize;
            buf[off..off + 4].copy_from_slice(&[0x11, 0xEE, 0x22, 0xFF]);
        }
    }
    tx_transport.busy.store(true, Ordering::Relaxed);
    let rep8 = sender
        .send_captured_frame(&make_captured(8, &buf, vec![r1], vec![]))
        .unwrap();
    assert!(rep8.is_idle);
    assert!(sender.has_deferred_capture());

    let r2 = DirtyRect::new(192, 128, 16, 16);
    for y in r2.y..r2.y + r2.height {
        for x in r2.x..r2.x + r2.width {
            let off = ((y * w + x) * 4) as usize;
            buf[off..off + 4].copy_from_slice(&[0xEE, 0x22, 0x11, 0xFF]);
        }
    }
    tx_transport.busy.store(false, Ordering::Relaxed);
    let full_before_f9 = full_reads.load(Ordering::Relaxed);
    let rep9 = sender
        .send_captured_frame(&make_captured(9, &buf, vec![r2], vec![]))
        .unwrap();
    assert!(!rep9.is_idle);
    assert_eq!(
        full_reads.load(Ordering::Relaxed),
        full_before_f9 + 1,
        "post-deferral frame must perform full readback + scan to avoid dropping R1"
    );
    assert!(matches!(
        receiver.poll_frame(Duration::ZERO).unwrap(),
        Some(ReceivedFrame::Desktop { .. })
    ));
    assert_eq!(
        receiver.compositor().unwrap().framebuffer(),
        buf.as_slice(),
        "both R1 (deferred) and R2 must be present on receiver compositor"
    );
}

#[test]
#[allow(clippy::too_many_lines)]
fn hybrid_desktop_single_packet_loss_with_zero_fec_recovers_via_nack_without_keyframe() {
    let w = 192u32;
    let h = 128u32;
    let (tx_a, tx_out) = InMemoryQuicDatagramPair::connected(512, 1452);
    let (rx_a, rx_in) = InMemoryQuicDatagramPair::connected(512, 1452);

    let mut scfg = SenderConfig::new(w, h, 60, StreamMode::SharpDesktop);
    scfg.max_fec_parity_m = 0; // Explicitly parity_m == 0 (post clean-streak LAN/Wi-Fi state)
    let mut sender = UspSender::with_transport(
        scfg,
        Arc::new(QuicDatagramFallback::new(
            tx_a,
            QuicDatagramConfig::default(),
            None,
        )),
        None,
        None,
    )
    .unwrap();
    let mut rcfg = ReceiverConfig::new(w, h, 60, StreamMode::SharpDesktop);
    rcfg.max_symbol_bytes = 1452;
    let mut receiver = UspReceiver::with_transport(
        rcfg,
        Arc::new(QuicDatagramFallback::new(
            rx_a,
            QuicDatagramConfig::default(),
            None,
        )),
        None,
    )
    .unwrap();

    // Frame 0: initial keyframe delivered cleanly.
    let mut frame0 = vec![0x30u8; (w * h * 4) as usize];
    for y in 0..h {
        for x in 0..w {
            let off = ((y * w + x) * 4) as usize;
            frame0[off] = (x & 0xFF) as u8;
            frame0[off + 1] = (y & 0xFF) as u8;
            frame0[off + 2] = 0x55;
            frame0[off + 3] = 0xFF;
        }
    }
    sender
        .send_desktop_frame(
            HybridFrameView::new(&frame0, w, h, HybridPixelFormat::Bgra8).unwrap(),
            &[],
            1_000,
        )
        .unwrap();
    while let Some(pkt) = tx_out.try_recv_datagram().unwrap() {
        rx_in.send_datagram(pkt).unwrap();
    }
    assert!(matches!(
        receiver.poll_frame(Duration::ZERO).unwrap(),
        Some(ReceivedFrame::Desktop { .. })
    ));
    assert_eq!(
        receiver.compositor().unwrap().framebuffer(),
        frame0.as_slice()
    );
    // Drain initial FeedbackAck back to sender.
    while let Some(fb) = rx_in.try_recv_datagram().unwrap() {
        tx_out.send_datagram(fb).unwrap();
    }
    sender.poll_feedback().unwrap();

    // Frame 1: multi-packet high-entropy desktop delta with parity_m == 0; drop middle sym 3!
    let mut frame1 = frame0.clone();
    fill_high_entropy_pattern(&mut frame1[..((w * 64 * 4) as usize)], 0xDEAD_BEEF);
    let rep1 = sender
        .send_desktop_frame(
            HybridFrameView::new(&frame1, w, h, HybridPixelFormat::Bgra8).unwrap(),
            &[],
            17_000,
        )
        .unwrap();
    assert!(!rep1.is_keyframe);
    assert_eq!(rep1.parity_packets_sent, 0);
    assert!(rep1.packets_sent >= 6, "need multi-packet delta");

    let mut dropped_fid = None;
    let mut max_orig_seq = 0u16;
    while let Some(pkt) = tx_out.try_recv_datagram().unwrap() {
        let hdr = decode_header(&pkt).unwrap();
        assert_eq!(hdr.parity_m, 0);
        max_orig_seq = hdr.packet_seq;
        if hdr.sym_idx == 3 {
            dropped_fid = Some(hdr.frame_id);
            continue; // DROP sym_idx 3!
        }
        rx_in.send_datagram(pkt).unwrap();
    }
    let dropped_fid = dropped_fid.expect("sym_idx 3 must exist");

    // Receiver ingests remaining packets, detects the gap, and MUST emit ControlSync::Nack!
    assert!(receiver.poll_frame(Duration::ZERO).unwrap().is_none());
    assert!(receiver.nack_requests_sent() >= 1);

    let mut saw_exact_nack = false;
    while let Some(fb) = rx_in.try_recv_datagram().unwrap() {
        let hdr = decode_header(&fb).unwrap();
        if hdr.packet_type == PacketType::FeedbackAck {
            let ack = decode_feedback_ack(&fb[HEADER_LEN..]).unwrap();
            assert!(
                !ack.flags.contains(FeedbackFlags::REQUEST_KEYFRAME),
                "single-packet loss must recover via NACK without REQUEST_KEYFRAME"
            );
        } else if hdr.packet_type == PacketType::ControlSync
            && let Ok(ctrl) = decode_control_sync(&fb[HEADER_LEN..])
            && ctrl == ControlSync::nack(dropped_fid, 0, 1u64 << 3)
        {
            saw_exact_nack = true;
        }
        tx_out.send_datagram(fb).unwrap();
    }
    assert!(
        saw_exact_nack,
        "receiver must emit exact ControlSync::Nack for sym 3"
    );

    // Sender polls NACK and retransmits sym 3 with a fresh packet_seq and RETRANSMIT_HINT!
    sender.poll_feedback().unwrap();
    assert!(!sender.has_pending_keyframe());
    assert_eq!(sender.nack_retransmits_sent(), 1);

    let retx = tx_out
        .try_recv_datagram()
        .unwrap()
        .expect("sender must emit retransmitted symbol");
    let retx_hdr = decode_header(&retx).unwrap();
    assert_eq!(retx_hdr.frame_id, dropped_fid);
    assert_eq!(retx_hdr.sym_idx, 3);
    assert!(retx_hdr.flags.contains(PacketFlags::RETRANSMIT_HINT));
    assert!(
        seq_is_newer(retx_hdr.packet_seq, max_orig_seq),
        "retransmit packet_seq {} must be strictly fresher than original {}",
        retx_hdr.packet_seq,
        max_orig_seq
    );
    assert!(tx_out.try_recv_datagram().unwrap().is_none());

    // Deliver retransmitted packet -> receiver completes Frame 1 bit-exact with 0 keyframe fallback!
    rx_in.send_datagram(retx).unwrap();
    let completed = receiver
        .poll_frame(Duration::from_millis(5))
        .unwrap()
        .expect("Frame 1 must complete immediately upon NACK retransmit");
    assert!(matches!(
        completed,
        ReceivedFrame::Desktop {
            recovered_symbols: 0,
            ..
        }
    ));
    assert_eq!(
        receiver.compositor().unwrap().framebuffer(),
        frame1.as_slice()
    );

    // Frame 2: drop the FINAL tail packet (sym_idx == data_k - 1) -> recovers via 3 ms stall NACK!
    let mut frame2 = frame1.clone();
    fill_high_entropy_pattern(&mut frame2[((w * 64 * 4) as usize)..], 0xCAFE_BABE);
    sender
        .send_desktop_frame(
            HybridFrameView::new(&frame2, w, h, HybridPixelFormat::Bgra8).unwrap(),
            &[],
            33_000,
        )
        .unwrap();
    let mut f2_pkts = Vec::new();
    while let Some(pkt) = tx_out.try_recv_datagram().unwrap() {
        f2_pkts.push(pkt);
    }
    assert!(f2_pkts.len() >= 4);
    let dropped_tail = f2_pkts.pop().unwrap();
    let tail_hdr = decode_header(&dropped_tail).unwrap();
    for pkt in f2_pkts {
        rx_in.send_datagram(pkt).unwrap();
    }
    // Ingest all non-tail packets first, then wait 4 ms (> 3 ms stall timer, < 15 ms LAN desync
    // timeout) with a precise busy-wait so Windows' 15.625 ms timer tick cannot overshoot 15 ms.
    assert!(receiver.poll_frame(Duration::ZERO).unwrap().is_none());
    wait_precise(Duration::from_millis(4));
    assert!(receiver.poll_frame(Duration::ZERO).unwrap().is_none());
    let mut saw_tail_nack = false;
    while let Some(fb) = rx_in.try_recv_datagram().unwrap() {
        let hdr = decode_header(&fb).unwrap();
        if hdr.packet_type == PacketType::FeedbackAck {
            assert!(
                !decode_feedback_ack(&fb[HEADER_LEN..])
                    .unwrap()
                    .flags
                    .contains(FeedbackFlags::REQUEST_KEYFRAME)
            );
        } else if hdr.packet_type == PacketType::ControlSync
            && decode_control_sync(&fb[HEADER_LEN..]).ok()
                == Some(ControlSync::nack(
                    tail_hdr.frame_id,
                    0,
                    1u64 << tail_hdr.sym_idx,
                ))
        {
            saw_tail_nack = true;
        }
        tx_out.send_datagram(fb).unwrap();
    }
    assert!(saw_tail_nack, "tail drop must trigger 3 ms stall NACK");
    sender.poll_feedback().unwrap();
    while let Some(pkt) = tx_out.try_recv_datagram().unwrap() {
        rx_in.send_datagram(pkt).unwrap();
    }
    assert!(matches!(
        receiver.poll_frame(Duration::ZERO).unwrap(),
        Some(ReceivedFrame::Desktop { .. })
    ));
    assert_eq!(
        receiver.compositor().unwrap().framebuffer(),
        frame2.as_slice()
    );
    assert!(!sender.has_pending_keyframe());
}

#[test]
#[allow(clippy::too_many_lines)]
fn large_over_64_packet_frame_nack_with_real_aead_and_replay_window() {
    // 320x200 high-entropy desktop produces ~100+ packets at ~1420B payload MTU (> 64 packets!).
    // Encrypt EVERY packet with real AES-128-GCM MediaCipher + 64-packet ReplayWindow!
    let w = 320u32;
    let h = 200u32;
    let creds = test_creds(91);
    let tx_cipher = creds.derive_cipher(SessionRole::Initiator).unwrap();
    let rx_cipher = creds.derive_cipher(SessionRole::Responder).unwrap();
    let c2s_salt = tx_cipher.tx().session_salt();

    let (tx_a, tx_out) = InMemoryQuicDatagramPair::connected(512, 1452);
    let (rx_a, rx_in) = InMemoryQuicDatagramPair::connected(512, 1452);

    let tx_transport = Arc::new(QuicDatagramFallback::new(
        tx_a,
        QuicDatagramConfig {
            pool_capacity: 512,
            pool_buf_size: 1500,
        },
        Some(tx_cipher),
    ));
    let rx_transport = Arc::new(QuicDatagramFallback::new(
        rx_a,
        QuicDatagramConfig {
            pool_capacity: 512,
            pool_buf_size: 1500,
        },
        Some(rx_cipher),
    ));

    let mut scfg = SenderConfig::new(w, h, 60, StreamMode::SharpDesktop);
    scfg.max_fec_parity_m = 0;
    scfg.initial_mtu = 1452;
    scfg.hybrid.enable_tile_history_cache = false;
    let mut sender = UspSender::with_transport(
        scfg,
        Arc::clone(&tx_transport) as Arc<dyn MediaDatagramTransport>,
        None,
        None,
    )
    .unwrap();
    let mut rcfg = ReceiverConfig::new(w, h, 60, StreamMode::SharpDesktop);
    rcfg.max_symbol_bytes = 1500;
    let mut receiver = UspReceiver::with_transport(
        rcfg,
        Arc::clone(&rx_transport) as Arc<dyn MediaDatagramTransport>,
        None,
    )
    .unwrap();

    // High-entropy frame producing a single DamageTile block with data_k > 72 (exceeding 64 bits!).
    let mut pixels = vec![0u8; (w * h * 4) as usize];
    fill_high_entropy_pattern(&mut pixels, 0x55AA_1234);
    let rep = sender
        .send_desktop_frame(
            HybridFrameView::new(&pixels, w, h, HybridPixelFormat::Bgra8).unwrap(),
            &[],
            5_000,
        )
        .unwrap();
    assert!(rep.is_keyframe);
    assert_eq!(rep.parity_packets_sent, 0);

    // Collect all encrypted wire datagrams for the first block and verify `data_k >= 73`.
    let mut wire_pkts = Vec::new();
    while let Some(pkt) = tx_out.try_recv_datagram().unwrap() {
        wire_pkts.push(pkt);
    }
    let first_hdr = decode_header(&wire_pkts[0]).unwrap();
    assert!(
        first_hdr.flags.contains(PacketFlags::ENCRYPTED),
        "wire packets must be AEAD encrypted"
    );
    let block_fid = first_hdr.frame_id;
    let block_k = first_hdr.data_k;
    assert!(
        block_k >= 73,
        "expected >64-packet block (data_k >= 73), got data_k={block_k}"
    );

    // Drop sym_idx = 3 (strictly outside 64-pkt ReplayWindow once sym 72 arrives!)
    // AND drop sym_idx = 70 (requires the 2nd 16B NACK with base_sym_idx = 64!).
    let mut seen_nonces: HashSet<[u8; 12]> = HashSet::new();
    let mut dropped_orig_nonces: Vec<[u8; 12]> = Vec::new();
    let mut max_orig_seq = 0u16;

    for pkt in wire_pkts {
        let hdr = decode_header(&pkt).unwrap();
        let nonce = build_aead_nonce(&hdr, c2s_salt);
        assert!(seen_nonces.insert(nonce), "duplicate original AEAD nonce");
        max_orig_seq = hdr.packet_seq;
        if hdr.frame_id == block_fid && (hdr.sym_idx == 3 || hdr.sym_idx == 70) {
            dropped_orig_nonces.push(nonce);
            continue;
        }
        rx_in.send_datagram(pkt).unwrap();
    }
    assert_eq!(dropped_orig_nonces.len(), 2);

    // Receiver decrypts all remaining packets (advancing ReplayWindow > 64 past orig sym 3!),
    // detects BOTH holes (sym 3 in 0..64 and sym 70 in 64..128), and emits encrypted NACKs!
    assert!(receiver.poll_frame(Duration::ZERO).unwrap().is_none());
    assert!(
        receiver.nack_requests_sent() >= 2,
        "must emit at least 2 NACKs covering symbols <64 and >=64, got {}",
        receiver.nack_requests_sent()
    );

    // Forward encrypted receiver->sender ControlSync::Nack / FeedbackAck packets to sender.
    while let Some(fb) = rx_in.try_recv_datagram().unwrap() {
        let hdr = decode_header(&fb).unwrap();
        assert!(hdr.flags.contains(PacketFlags::ENCRYPTED));
        tx_out.send_datagram(fb).unwrap();
    }

    // Sender decrypts NACKs and retransmits plaintext sym 3 & sym 70 with BRAND-NEW seq & AEAD nonces!
    sender.poll_feedback().unwrap();
    assert!(!sender.has_pending_keyframe());
    assert_eq!(sender.nack_retransmits_sent(), 2);

    let mut retx_syms = Vec::new();
    while let Some(pkt) = tx_out.try_recv_datagram().unwrap() {
        let hdr = decode_header(&pkt).unwrap();
        assert!(hdr.flags.contains(PacketFlags::ENCRYPTED));
        assert!(hdr.flags.contains(PacketFlags::RETRANSMIT_HINT));
        assert!(
            seq_is_newer(hdr.packet_seq, max_orig_seq),
            "retransmit must advance past ReplayWindow (got seq {}, orig max {})",
            hdr.packet_seq,
            max_orig_seq
        );
        let retx_nonce = build_aead_nonce(&hdr, c2s_salt);
        assert!(
            seen_nonces.insert(retx_nonce),
            "RFC §3.3 violation: AEAD nonce reused on retransmit!"
        );
        assert!(!dropped_orig_nonces.contains(&retx_nonce));
        max_orig_seq = hdr.packet_seq;
        retx_syms.push(hdr.sym_idx);
        rx_in.send_datagram(pkt).unwrap();
    }
    retx_syms.sort_unstable();
    assert_eq!(retx_syms, vec![3, 70]);

    // Receiver decrypts both retransmitted packets cleanly past its 64-packet ReplayWindow
    // and completes the entire >64-packet desktop frame bit-exact!
    let completed = receiver
        .poll_frame(Duration::ZERO)
        .unwrap()
        .expect(">64-packet frame must complete via NACK");
    assert!(matches!(
        completed,
        ReceivedFrame::Desktop {
            recovered_symbols: 0,
            ..
        }
    ));
    assert_eq!(
        receiver.compositor().unwrap().framebuffer(),
        pixels.as_slice()
    );

    let rx_telem = rx_transport.telemetry();
    assert_eq!(
        rx_telem.rx_replay_drops, 0,
        "fresh packet_seq retransmit must NEVER be rejected by ReplayWindow"
    );
    assert_eq!(
        rx_telem.rx_decrypt_failures, 0,
        "re-encrypted plaintext retransmit must authenticate with 0 AEAD failures"
    );
    assert!(!sender.has_pending_keyframe());
}

#[test]
#[allow(clippy::too_many_lines)]
fn dropped_single_packet_blit_recovers_via_unseen_block_nack_before_damage_tile() {
    let w = 256u32;
    let h = 256u32;
    let (tx_a, tx_out) = InMemoryQuicDatagramPair::connected(512, 1452);
    let (rx_a, rx_in) = InMemoryQuicDatagramPair::connected(512, 1452);

    let mut scfg = SenderConfig::new(w, h, 60, StreamMode::SharpDesktop);
    scfg.max_fec_parity_m = 0;
    let mut sender = UspSender::with_transport(
        scfg,
        Arc::new(QuicDatagramFallback::new(
            tx_a,
            QuicDatagramConfig::default(),
            None,
        )),
        None,
        None,
    )
    .unwrap();
    let mut rcfg = ReceiverConfig::new(w, h, 60, StreamMode::SharpDesktop);
    rcfg.max_symbol_bytes = 1452;
    let mut receiver = UspReceiver::with_transport(
        rcfg,
        Arc::new(QuicDatagramFallback::new(
            rx_a,
            QuicDatagramConfig::default(),
            None,
        )),
        None,
    )
    .unwrap();

    // Create a scrollable striped scene.
    let make_scroll = |scroll_y: u32| -> Vec<u8> {
        let mut buf = vec![0u8; (w * h * 4) as usize];
        for y in 0..h {
            let r = y + scroll_y;
            for x in 0..w {
                let off = ((y * w + x) * 4) as usize;
                let stripe = if ((x / 8) ^ (r / 4)) & 1 == 0 {
                    0xDC
                } else {
                    0x28
                };
                buf[off] = (r.wrapping_mul(9) & 0xFF) as u8;
                buf[off + 1] = stripe;
                buf[off + 2] = (x.wrapping_mul(13) & 0xFF) as u8;
                buf[off + 3] = 0xFF;
            }
        }
        buf
    };

    let f0 = make_scroll(0);
    sender
        .send_desktop_frame(
            HybridFrameView::new(&f0, w, h, HybridPixelFormat::Bgra8).unwrap(),
            &[],
            1_000,
        )
        .unwrap();
    while let Some(p) = tx_out.try_recv_datagram().unwrap() {
        rx_in.send_datagram(p).unwrap();
    }
    assert!(matches!(
        receiver.poll_frame(Duration::ZERO).unwrap(),
        Some(ReceivedFrame::Desktop { .. })
    ));
    assert_eq!(receiver.compositor().unwrap().framebuffer(), f0.as_slice());
    while rx_in.try_recv_datagram().unwrap().is_some() {}

    // Scroll by 32 px: emits a 1-packet BlitOp block followed by a DamageTile block.
    let f1 = make_scroll(32);
    let rep1 = sender
        .send_desktop_frame(
            HybridFrameView::new(&f1, w, h, HybridPixelFormat::Bgra8).unwrap(),
            &[],
            17_000,
        )
        .unwrap();
    assert!(rep1.blit_count >= 1 && rep1.damage_tile_count >= 1);

    let mut dropped_blit = false;
    while let Some(pkt) = tx_out.try_recv_datagram().unwrap() {
        let hdr = decode_header(&pkt).unwrap();
        if hdr.packet_type == PacketType::BlitOp {
            dropped_blit = true;
            continue; // Drop the entire 1-packet BlitOp block!
        }
        rx_in.send_datagram(pkt).unwrap();
    }
    assert!(dropped_blit);

    // Receiver buffers the DamageTile waiting on the missing BlitOp and emits a NACK for it!
    assert!(receiver.poll_frame(Duration::ZERO).unwrap().is_none());
    assert!(receiver.nack_requests_sent() >= 1);
    while let Some(fb) = rx_in.try_recv_datagram().unwrap() {
        tx_out.send_datagram(fb).unwrap();
    }
    sender.poll_feedback().unwrap();
    assert!(!sender.has_pending_keyframe());
    assert_eq!(sender.nack_retransmits_sent(), 1);

    // Deliver retransmitted BlitOp -> receiver applies BlitOp THEN DamageTile in exact order!
    while let Some(p) = tx_out.try_recv_datagram().unwrap() {
        rx_in.send_datagram(p).unwrap();
    }
    let done = receiver
        .poll_frame(Duration::from_millis(5))
        .unwrap()
        .expect("scroll frame must complete cleanly after BlitOp NACK");
    assert!(matches!(done, ReceivedFrame::Desktop { .. }));
    assert_eq!(receiver.compositor().unwrap().framebuffer(), f1.as_slice());
}

#[test]
fn unrecoverable_nack_retries_are_bounded_and_fall_back_to_keyframe() {
    let w = 192u32;
    let h = 128u32;
    let (tx_a, tx_out) = InMemoryQuicDatagramPair::connected(256, 1452);
    let (rx_a, rx_in) = InMemoryQuicDatagramPair::connected(256, 1452);

    let mut scfg = SenderConfig::new(w, h, 60, StreamMode::SharpDesktop);
    scfg.max_fec_parity_m = 0;
    let mut sender = UspSender::with_transport(
        scfg,
        Arc::new(QuicDatagramFallback::new(
            tx_a,
            QuicDatagramConfig::default(),
            None,
        )),
        None,
        None,
    )
    .unwrap();
    let mut rcfg = ReceiverConfig::new(w, h, 60, StreamMode::SharpDesktop);
    rcfg.max_symbol_bytes = 1452;
    let mut receiver = UspReceiver::with_transport(
        rcfg,
        Arc::new(QuicDatagramFallback::new(
            rx_a,
            QuicDatagramConfig::default(),
            None,
        )),
        None,
    )
    .unwrap();

    let mut pixels = vec![0u8; (w * h * 4) as usize];
    fill_high_entropy_pattern(&mut pixels, 0x9988_7766);
    sender
        .send_desktop_frame(
            HybridFrameView::new(&pixels, w, h, HybridPixelFormat::Bgra8).unwrap(),
            &[],
            1_000,
        )
        .unwrap();

    // Deliver all packets except sym 2, and drop EVERY NACK / retransmit (blackhole).
    while let Some(pkt) = tx_out.try_recv_datagram().unwrap() {
        let hdr = decode_header(&pkt).unwrap();
        if hdr.sym_idx == 2 {
            continue;
        }
        rx_in.send_datagram(pkt).unwrap();
    }

    let start = Instant::now();
    let mut saw_keyframe_req = false;
    while start.elapsed() < Duration::from_millis(200) {
        let _ = receiver.poll_frame(Duration::from_millis(2)).unwrap();
        while let Some(fb) = rx_in.try_recv_datagram().unwrap() {
            let hdr = decode_header(&fb).unwrap();
            if hdr.packet_type == PacketType::FeedbackAck
                && decode_feedback_ack(&fb[HEADER_LEN..])
                    .unwrap()
                    .flags
                    .contains(FeedbackFlags::REQUEST_KEYFRAME)
            {
                saw_keyframe_req = true;
            }
        }
        if saw_keyframe_req {
            break;
        }
    }
    assert!(
        saw_keyframe_req,
        "must fall back to REQUEST_KEYFRAME after bounded NACK retries fail"
    );
    assert!(
        (1..=2).contains(&receiver.nack_requests_sent()),
        "NACK attempts for a single-word block must be bounded to <= 2, got {}",
        receiver.nack_requests_sent()
    );
}

#[test]
#[allow(clippy::too_many_lines)]
fn on_capture_skipped_recovers_disjoint_dirty_edits_and_static_idle_followup() {
    let w = 256u32;
    let h = 192u32;
    let (tx_pair, rx_pair) = InMemoryQuicDatagramPair::connected(512, 1500);
    let tx_transport = Arc::new(QuicDatagramFallback::new(
        tx_pair,
        QuicDatagramConfig::default(),
        None,
    ));
    let rx_transport = Arc::new(QuicDatagramFallback::new(
        rx_pair,
        QuicDatagramConfig::default(),
        None,
    ));

    let mut scfg = SenderConfig::new(w, h, 60, StreamMode::SharpDesktop);
    scfg.max_fec_parity_m = 0;
    let mut sender = UspSender::with_transport(scfg, tx_transport, None, None).unwrap();
    let mut rcfg = ReceiverConfig::new(w, h, 60, StreamMode::SharpDesktop);
    rcfg.max_symbol_bytes = 1500;
    let mut receiver = UspReceiver::with_transport(rcfg, rx_transport, None).unwrap();

    let full_reads = Arc::new(AtomicUsize::new(0));
    let partial_reads = Arc::new(AtomicUsize::new(0));
    let mut buf = vec![0x30u8; (w * h * 4) as usize];

    let make_frame =
        |fid: u64, pixels: &[u8], dirty_rects: Vec<DirtyRect>, is_idle: bool| CapturedFrame {
            frame_id: fid,
            capture_ts_us: fid * 16_666,
            width: w,
            height: h,
            pixel_format: PixelFormat::Bgra8,
            dirty_rects,
            move_rects: Vec::new(),
            surface: Arc::new(CountingRectSurface {
                width: w,
                height: h,
                bgra: pixels.to_vec(),
                full_reads: Arc::clone(&full_reads),
                partial_reads: Arc::clone(&partial_reads),
            }),
            is_idle,
        };

    // Frame 0: initial keyframe (full read).
    let r0 = sender
        .send_captured_frame(&make_frame(
            0,
            &buf,
            vec![DirtyRect::new(0, 0, 16, 16)],
            false,
        ))
        .unwrap();
    assert!(r0.is_keyframe);
    assert_eq!(full_reads.load(Ordering::Relaxed), 1);
    assert!(matches!(
        receiver.poll_frame(Duration::ZERO).unwrap(),
        Some(ReceivedFrame::Desktop { .. })
    ));
    assert_eq!(receiver.compositor().unwrap().framebuffer(), buf.as_slice());

    // Subcase 1: Edit R1 occurs on frame 1, which is SKIPPED due to decode backpressure;
    // Frame 2 arrives with disjoint edit R2 only in `dirty_rects`. `on_capture_skipped()` MUST
    // force a full readback/hash so BOTH R1 and R2 reach the receiver bit-exact!
    let r1 = DirtyRect::new(16, 32, 24, 24);
    for y in r1.y..r1.y + r1.height {
        for x in r1.x..r1.x + r1.width {
            let off = ((y * w + x) * 4) as usize;
            buf[off..off + 4].copy_from_slice(&[0x11, 0xCC, 0x22, 0xFF]);
        }
    }
    sender.on_capture_skipped(&make_frame(1, &buf, vec![r1], false));
    assert!(sender.has_deferred_capture());

    let r2 = DirtyRect::new(192, 128, 24, 24);
    for y in r2.y..r2.y + r2.height {
        for x in r2.x..r2.x + r2.width {
            let off = ((y * w + x) * 4) as usize;
            buf[off..off + 4].copy_from_slice(&[0xDD, 0x33, 0xAA, 0xFF]);
        }
    }
    let full_before = full_reads.load(Ordering::Relaxed);
    let rep2 = sender
        .send_captured_frame(&make_frame(2, &buf, vec![r2], false))
        .unwrap();
    assert!(!rep2.is_idle);
    assert_eq!(full_reads.load(Ordering::Relaxed), full_before + 1);
    assert!(matches!(
        receiver.poll_frame(Duration::ZERO).unwrap(),
        Some(ReceivedFrame::Desktop { .. })
    ));
    assert_eq!(
        receiver.compositor().unwrap().framebuffer(),
        buf.as_slice(),
        "both skipped R1 and new R2 must be recovered on frame 2"
    );

    // Subcase 2: Edit R3 occurs on frame 3, which is SKIPPED; frame 4 is a static `is_idle = true`
    // capture with empty `dirty_rects`. `on_capture_skipped()` MUST prevent idle short-circuit and
    // transmit R3 cleanly!
    let r3 = DirtyRect::new(96, 64, 32, 32);
    for y in r3.y..r3.y + r3.height {
        for x in r3.x..r3.x + r3.width {
            let off = ((y * w + x) * 4) as usize;
            buf[off..off + 4].copy_from_slice(&[0x55, 0xEE, 0x77, 0xFF]);
        }
    }
    sender.on_capture_skipped(&make_frame(3, &buf, vec![r3], false));
    let full_before_idle = full_reads.load(Ordering::Relaxed);
    let rep4 = sender
        .send_captured_frame(&make_frame(4, &buf, vec![], true))
        .unwrap();
    assert!(
        !rep4.is_idle,
        "static idle follow-up after on_capture_skipped() must emit the skipped edit"
    );
    assert_eq!(full_reads.load(Ordering::Relaxed), full_before_idle + 1);
    assert!(matches!(
        receiver.poll_frame(Duration::ZERO).unwrap(),
        Some(ReceivedFrame::Desktop { .. })
    ));
    assert_eq!(
        receiver.compositor().unwrap().framebuffer(),
        buf.as_slice(),
        "skipped R3 must converge even when followed only by static idle captures"
    );
}

#[derive(Debug)]
struct SaturatedQueueTransport {
    inner: Arc<QuicDatagramFallback<InMemoryQuicDatagramPair>>,
    reject_sends: AtomicBool,
}

impl MediaDatagramTransport for SaturatedQueueTransport {
    fn kind(&self) -> TransportKind {
        self.inner.kind()
    }
    fn pool(&self) -> &PacketPool {
        self.inner.pool()
    }
    fn active_mtu(&self) -> usize {
        self.inner.active_mtu()
    }
    fn max_datagram_payload(&self) -> usize {
        self.inner.max_datagram_payload()
    }
    fn send_packet(&self, buf: PacketBuf) -> Result<(), TransportError> {
        if self.reject_sends.load(Ordering::Relaxed) {
            return Err(TransportError::QueueFull);
        }
        self.inner.send_packet(buf)
    }
    fn try_recv_packet(&self) -> Result<Option<ReceivedPacket>, TransportError> {
        self.inner.try_recv_packet()
    }
    fn try_recv_batch(
        &self,
        out: &mut Vec<ReceivedPacket>,
        max_packets: usize,
    ) -> Result<usize, TransportError> {
        self.inner.try_recv_batch(out, max_packets)
    }
    fn recv_packet_timeout(
        &self,
        timeout: Duration,
    ) -> Result<Option<ReceivedPacket>, TransportError> {
        self.inner.recv_packet_timeout(timeout)
    }
    fn telemetry(&self) -> TelemetrySnapshot {
        self.inner.telemetry()
    }
    fn shutdown(&self) {
        self.inner.shutdown();
    }
}

#[test]
#[allow(clippy::too_many_lines)]
fn nack_emit_and_retransmit_stay_bounded_under_saturated_queue_and_exhausted_pool() {
    // Keep all source symbols in a single 64-bit NACK mask. Otherwise
    // crossing the stall deadline adds a second mask for the unseen tail.
    let w = 128u32;
    let h = 128u32;
    let (tx_a, tx_out) = InMemoryQuicDatagramPair::connected(512, 1452);
    let (rx_a, rx_in) = InMemoryQuicDatagramPair::connected(512, 1452);

    let tx_inner = Arc::new(QuicDatagramFallback::new(
        tx_a,
        QuicDatagramConfig {
            pool_capacity: 64,
            pool_buf_size: 1500,
        },
        None,
    ));
    let rx_inner = Arc::new(QuicDatagramFallback::new(
        rx_a,
        QuicDatagramConfig {
            pool_capacity: 64,
            pool_buf_size: 1500,
        },
        None,
    ));
    let tx_wrap = Arc::new(SaturatedQueueTransport {
        inner: Arc::clone(&tx_inner),
        reject_sends: AtomicBool::new(false),
    });
    let rx_wrap = Arc::new(SaturatedQueueTransport {
        inner: Arc::clone(&rx_inner),
        reject_sends: AtomicBool::new(false),
    });

    let mut scfg = SenderConfig::new(w, h, 60, StreamMode::SharpDesktop);
    scfg.max_fec_parity_m = 0;
    let mut sender = UspSender::with_transport(
        scfg,
        Arc::clone(&tx_wrap) as Arc<dyn MediaDatagramTransport>,
        None,
        None,
    )
    .unwrap();
    let mut rcfg = ReceiverConfig::new(w, h, 60, StreamMode::SharpDesktop);
    rcfg.max_symbol_bytes = 1500;
    let mut receiver = UspReceiver::with_transport(
        rcfg,
        Arc::clone(&rx_wrap) as Arc<dyn MediaDatagramTransport>,
        None,
    )
    .unwrap();

    // Send a multi-packet hybrid keyframe and collect wire datagrams.
    let mut pixels = vec![0u8; (w * h * 4) as usize];
    fill_high_entropy_pattern(&mut pixels, 0xCAFE_0009);
    sender
        .send_desktop_frame(
            HybridFrameView::new(&pixels, w, h, HybridPixelFormat::Bgra8).unwrap(),
            &[],
            1_000,
        )
        .unwrap();
    let mut wire = Vec::new();
    while let Some(pkt) = tx_out.try_recv_datagram().unwrap() {
        wire.push(pkt);
    }
    assert!((8..=64).contains(&wire.len()));
    let fid = decode_header(&wire[0]).unwrap().frame_id;

    // 1. Saturated TX queue on RECEIVER during NACK emit MUST return within bounded budget (<< 200ms).
    // Deliver 4 packets `[0, 1, 3, 4]` (hole at sym 2, below FeedbackAck cadence) so only
    // `maybe_send_hybrid_nacks` attempts to transmit.
    rx_wrap.reject_sends.store(true, Ordering::Relaxed);
    for pkt in &wire {
        let hdr = decode_header(pkt).unwrap();
        if matches!(hdr.sym_idx, 0 | 1 | 3 | 4) {
            rx_in.send_datagram(pkt.clone()).unwrap();
        }
    }
    let t0 = Instant::now();
    assert!(receiver.poll_frame(Duration::ZERO).unwrap().is_none());
    let rx_sat_elapsed = t0.elapsed();
    assert!(
        rx_sat_elapsed < Duration::from_millis(25),
        "receiver NACK under saturated TX queue took {rx_sat_elapsed:?} (must not stall 200ms)"
    );
    assert_eq!(receiver.nack_requests_sent(), 0);
    rx_wrap.reject_sends.store(false, Ordering::Relaxed);

    // 2. Exhausted PacketPool on RECEIVER during NACK emit MUST also stay strictly bounded.
    let mut held_rx_bufs = Vec::new();
    while let Some(buf) = rx_inner.pool().try_acquire() {
        held_rx_bufs.push(buf);
    }
    let t1 = Instant::now();
    assert!(receiver.poll_frame(Duration::ZERO).unwrap().is_none());
    let rx_pool_elapsed = t1.elapsed();
    assert!(
        rx_pool_elapsed < Duration::from_millis(25),
        "receiver NACK under exhausted PacketPool took {rx_pool_elapsed:?}"
    );
    assert_eq!(receiver.nack_requests_sent(), 0);
    drop(held_rx_bufs);
    // Keep the block live while preserving the hole at symbol 2. A scheduling
    // pause during either pressure phase can consume the LAN reorder window.
    // The receiver unit test covers recovery without any new symbol and expiry.
    let next = wire
        .iter()
        .find(|p| decode_header(p).unwrap().sym_idx == 5)
        .unwrap();
    rx_in.send_datagram(next.clone()).unwrap();
    assert!(receiver.poll_frame(Duration::ZERO).unwrap().is_none());
    assert_eq!(receiver.nack_requests_sent(), 1);
    let packet = rx_in.try_recv_datagram().unwrap().expect("pending NACK");
    assert_eq!(
        decode_header(&packet).unwrap().packet_type,
        PacketType::ControlSync
    );

    let nack = decode_control_sync(&packet[HEADER_LEN..]).unwrap();
    let mask = nack.nack_missing_mask().expect("NACK after pool recovery");
    assert_eq!(nack, ControlSync::nack(fid, 0, mask));
    assert_eq!(mask & 0b11_1111, 1 << 2, "only symbol 2 is missing in 0..6");

    // Helper to enqueue 6 `ControlSync::Nack` packets into sender's feedback inbox.
    let push_nacks_to_sender = |count: usize| {
        for i in 0..count {
            let sync = ControlSync::nack(fid, 0, 0x00FF);
            let mut body = [0u8; CONTROL_SYNC_LEN];
            encode_control_sync_into(&sync, &mut body).unwrap();
            let hdr = PacketHeader::new(
                PacketType::ControlSync,
                PacketFlags::END_OF_SLICE | PacketFlags::END_OF_FRAME,
                0,
                0,
                0,
                CodecMode::RawControl,
                i as u16,
                i as u32,
                0,
                1,
                0,
                10_000 + i as u32,
            );
            let mut datagram = vec![0u8; HEADER_LEN + CONTROL_SYNC_LEN];
            hdr.encode_into(&mut datagram[..HEADER_LEN]).unwrap();
            datagram[HEADER_LEN..].copy_from_slice(&body);
            tx_out.send_datagram(datagram.into()).unwrap();
        }
    };

    // 3. Saturated TX queue on SENDER across a batch of 6 NACKs MUST share a single ~2 ms budget!
    push_nacks_to_sender(6);
    tx_wrap.reject_sends.store(true, Ordering::Relaxed);
    let t2 = Instant::now();
    assert_eq!(sender.poll_feedback().unwrap(), 6);
    let tx_sat_elapsed = t2.elapsed();
    assert!(
        tx_sat_elapsed < Duration::from_millis(25),
        "sender NACK retransmit under saturated TX queue took {tx_sat_elapsed:?} (must share ~2ms budget)"
    );
    tx_wrap.reject_sends.store(false, Ordering::Relaxed);

    // 4. Exhausted PacketPool on SENDER across a batch of 6 NACKs MUST also share the ~2 ms budget!
    // Leave exactly 6 PacketBufs free so `try_recv_batch` can dequeue the 6 inbound NACKs into
    // `drained` (leaving 0 buffers available when `handle_hybrid_nack` attempts to retransmit!).
    push_nacks_to_sender(6);
    let mut held_tx_bufs = Vec::new();
    while let Some(buf) = tx_inner.pool().try_acquire() {
        held_tx_bufs.push(buf);
    }
    for _ in 0..6 {
        let _ = held_tx_bufs.pop();
    }
    let t3 = Instant::now();
    assert_eq!(sender.poll_feedback().unwrap(), 6);
    let tx_pool_elapsed = t3.elapsed();
    assert!(
        tx_pool_elapsed < Duration::from_millis(25),
        "sender NACK retransmit under exhausted PacketPool took {tx_pool_elapsed:?}"
    );
    assert_eq!(sender.nack_retransmits_sent(), 0);
    drop(held_tx_bufs);
}

#[test]
#[allow(clippy::too_many_lines)]
fn split_recovery_keyframe_repairs_partial_and_completely_lost_continuation_blocks() {
    // Use max_fec_data_k=12 at 1452B MTU (~17 KB/block) so a 128x128 high-entropy desktop
    // keyframe splits into 4..=6 sequential `DamageTile` blocks (well inside 16 reassembler
    // slots and 8 pending_hybrid depth; Block 0 has KEYFRAME, Blocks 1..N are continuations).
    let w = 128u32;
    let h = 128u32;
    let (tx_a, tx_out) = InMemoryQuicDatagramPair::connected(1024, 1452);
    let (rx_a, rx_in) = InMemoryQuicDatagramPair::connected(1024, 1452);

    let mut scfg = SenderConfig::new(w, h, 60, StreamMode::SharpDesktop);
    scfg.initial_mtu = 1452;
    scfg.max_fec_data_k = 12;
    scfg.max_fec_parity_m = 0;
    scfg.hybrid.enable_tile_history_cache = false;
    let mut sender = UspSender::with_transport(
        scfg,
        Arc::new(QuicDatagramFallback::new(
            tx_a,
            QuicDatagramConfig {
                pool_capacity: 1024,
                pool_buf_size: 1500,
            },
            None,
        )),
        None,
        None,
    )
    .unwrap();
    let mut rcfg = ReceiverConfig::new(w, h, 60, StreamMode::SharpDesktop);
    rcfg.max_symbol_bytes = 1500;
    let mut receiver = UspReceiver::with_transport(
        rcfg,
        Arc::new(QuicDatagramFallback::new(
            rx_a,
            QuicDatagramConfig {
                pool_capacity: 1024,
                pool_buf_size: 1500,
            },
            None,
        )),
        None,
    )
    .unwrap();

    // Helper: drain all packets produced by a split keyframe grouped by `frame_id`.
    let collect_blocks = |out: &InMemoryQuicDatagramPair| {
        let mut blocks: Vec<(u32, Vec<_>)> = Vec::new();
        while let Some(pkt) = out.try_recv_datagram().unwrap() {
            let hdr = decode_header(&pkt).unwrap();
            if hdr.packet_type == PacketType::ControlSync {
                if let Some((fid, pkts)) = blocks.last_mut()
                    && *fid == u32::MAX
                {
                    pkts.push(pkt);
                } else {
                    blocks.push((u32::MAX, vec![pkt]));
                }
                continue;
            }
            if let Some((_, pkts)) = blocks.iter_mut().find(|(fid, _)| *fid == hdr.frame_id) {
                pkts.push(pkt);
            } else {
                blocks.push((hdr.frame_id, vec![pkt]));
            }
        }
        blocks
    };

    // --- Subcase A: Desync recovery (`hybrid_desynced == true`) with PARTIAL continuation loss ---
    // Start in desynced state (no base yet + force desync via an unrecoverable partial delta).
    let mut kf1 = vec![0u8; (w * h * 4) as usize];
    fill_high_entropy_pattern(&mut kf1, 0x1010_2020);
    let rep1 = sender
        .send_desktop_frame(
            HybridFrameView::new(&kf1, w, h, HybridPixelFormat::Bgra8).unwrap(),
            &[],
            10_000,
        )
        .unwrap();
    assert!(rep1.is_keyframe);
    let blocks1 = collect_blocks(&tx_out);
    assert!(
        blocks1.len() >= 3,
        "expected >= 3 split keyframe blocks, got {}",
        blocks1.len()
    );
    // Verify Block 0 has KEYFRAME and Block 1 does NOT (continuation block).
    assert!(
        decode_header(&blocks1[0].1[0])
            .unwrap()
            .flags
            .contains(PacketFlags::KEYFRAME)
    );
    assert!(
        !decode_header(&blocks1[1].1[0])
            .unwrap()
            .flags
            .contains(PacketFlags::KEYFRAME)
    );

    // Drop kf1 block 0 and ingest block 1 -> receiver waits, then expires past 15 ms -> desync!
    for pkt in &blocks1[1].1 {
        rx_in.send_datagram(pkt.clone()).unwrap();
    }
    let _ = receiver.poll_frame(Duration::ZERO).unwrap();
    std::thread::sleep(Duration::from_millis(18));
    let _ = receiver.poll_frame(Duration::ZERO).unwrap();
    // Forward receiver FeedbackAck(REQUEST_KEYFRAME) to sender so sender emits recovery keyframe!
    while let Some(fb) = rx_in.try_recv_datagram().unwrap() {
        tx_out.send_datagram(fb).unwrap();
    }
    sender.poll_feedback().unwrap();
    assert!(
        sender.has_pending_keyframe(),
        "desynced receiver must request recovery keyframe"
    );

    let mut kf2 = vec![0u8; (w * h * 4) as usize];
    fill_high_entropy_pattern(&mut kf2, 0x3030_4040);
    let rep2 = sender
        .send_desktop_frame(
            HybridFrameView::new(&kf2, w, h, HybridPixelFormat::Bgra8).unwrap(),
            &[],
            20_000,
        )
        .unwrap();
    assert!(rep2.is_keyframe);
    let blocks2 = collect_blocks(&tx_out);
    assert!(blocks2.len() >= 3);
    let cont_fid_a = blocks2[1].0;
    assert!(blocks2[1].1.len() >= 4);

    // Deliver ALL of Block 0 (KEYFRAME), ALL of Blocks 2..N, and drop sym 1 from continuation Block 1!
    for (b_idx, (_, pkts)) in blocks2.iter().enumerate() {
        for pkt in pkts {
            let hdr = decode_header(pkt).unwrap();
            if b_idx == 1 && hdr.sym_idx == 1 {
                continue;
            }
            rx_in.send_datagram(pkt.clone()).unwrap();
        }
    }
    assert!(receiver.poll_frame(Duration::ZERO).unwrap().is_none());
    let mut saw_cont_nack_a = false;
    while let Some(fb) = rx_in.try_recv_datagram().unwrap() {
        let hdr = decode_header(&fb).unwrap();
        if hdr.packet_type == PacketType::ControlSync
            && let ControlSync::Nack {
                frame_id,
                base_sym_idx: 0,
                ..
            } = decode_control_sync(&fb[HEADER_LEN..]).unwrap()
            && frame_id == cont_fid_a
        {
            saw_cont_nack_a = true;
        }
        tx_out.send_datagram(fb).unwrap();
    }
    assert!(
        saw_cont_nack_a,
        "desynced receiver MUST NACK partial continuation block {cont_fid_a} after admitting KEYFRAME block 0"
    );
    sender.poll_feedback().unwrap();
    assert!(!sender.has_pending_keyframe());
    while let Some(pkt) = tx_out.try_recv_datagram().unwrap() {
        rx_in.send_datagram(pkt).unwrap();
    }
    let completed_a = receiver
        .poll_frame(Duration::ZERO)
        .unwrap()
        .expect("split recovery keyframe must commit after partial continuation NACK repair");
    assert!(matches!(completed_a, ReceivedFrame::Desktop { .. }));
    assert_eq!(receiver.compositor().unwrap().framebuffer(), kf2.as_slice());

    // Drain any feedback before Subcase B.
    while let Some(fb) = rx_in.try_recv_datagram().unwrap() {
        tx_out.send_datagram(fb).unwrap();
    }
    sender.poll_feedback().unwrap();

    // --- Subcase B: Resolution-change recovery (`awaiting_resolution_keyframe == true`) with a ---
    // --- COMPLETELY LOST continuation block (0 packets received for Block 1)! ---
    let w2 = 160u32;
    let h2 = 128u32;
    sender.reconfigure_resolution(w2, h2, Some(1.5)).unwrap();
    let mut kf3 = vec![0u8; (w2 * h2 * 4) as usize];
    fill_high_entropy_pattern(&mut kf3, 0x5050_6060);
    let rep3 = sender
        .send_desktop_frame(
            HybridFrameView::new(&kf3, w2, h2, HybridPixelFormat::Bgra8).unwrap(),
            &[],
            30_000,
        )
        .unwrap();
    assert!(rep3.is_keyframe);
    let blocks3 = collect_blocks(&tx_out);
    // Forward ControlSync::ResolutionChange + Block 0 + Blocks 2..N, dropping 100% of Block 1!
    let mut media_blocks = Vec::new();
    for (fid, pkts) in blocks3 {
        if fid == u32::MAX {
            for pkt in pkts {
                rx_in.send_datagram(pkt).unwrap();
            }
        } else {
            media_blocks.push((fid, pkts));
        }
    }
    assert!(media_blocks.len() >= 3);
    let dropped_cont_fid = media_blocks[1].0;
    for (b_idx, (_, pkts)) in media_blocks.iter().enumerate() {
        if b_idx == 1 {
            continue; // Drop 100% of continuation Block 1!
        }
        for pkt in pkts {
            rx_in.send_datagram(pkt.clone()).unwrap();
        }
    }

    assert!(receiver.poll_frame(Duration::ZERO).unwrap().is_none());
    let mut saw_missing_cont_nack = false;
    while let Some(fb) = rx_in.try_recv_datagram().unwrap() {
        let hdr = decode_header(&fb).unwrap();
        if hdr.packet_type == PacketType::ControlSync
            && let ControlSync::Nack { frame_id, .. } =
                decode_control_sync(&fb[HEADER_LEN..]).unwrap()
            && frame_id == dropped_cont_fid
        {
            saw_missing_cont_nack = true;
        }
        tx_out.send_datagram(fb).unwrap();
    }
    assert!(
        saw_missing_cont_nack,
        "resolution-recovery receiver MUST emit unseen-block NACK for completely dropped continuation block {dropped_cont_fid}"
    );
    sender.poll_feedback().unwrap();
    assert!(!sender.has_pending_keyframe());
    while let Some(pkt) = tx_out.try_recv_datagram().unwrap() {
        rx_in.send_datagram(pkt).unwrap();
    }
    let completed_b = receiver
        .poll_frame(Duration::ZERO)
        .unwrap()
        .expect("post-resize recovery keyframe must commit after missing continuation NACK repair");
    assert!(matches!(completed_b, ReceivedFrame::Desktop { .. }));
    assert_eq!(receiver.resolution(), (w2, h2));
    assert_eq!(receiver.compositor().unwrap().framebuffer(), kf3.as_slice());
}

#[test]
#[allow(clippy::too_many_lines)]
fn receiver_nack_enforces_strict_round_cap_and_coalesces_progressive_holes_across_both_halves() {
    // 320x200 high-entropy desktop produces data_k >= 73 (spanning both 0..64 and 64..128 halves).
    let w = 320u32;
    let h = 200u32;
    let (tx_a, tx_out) = InMemoryQuicDatagramPair::connected(512, 1452);
    let (rx_a, rx_in) = InMemoryQuicDatagramPair::connected(512, 1452);

    let mut scfg = SenderConfig::new(w, h, 60, StreamMode::SharpDesktop);
    scfg.max_fec_parity_m = 0;
    scfg.initial_mtu = 1452;
    scfg.hybrid.enable_tile_history_cache = false;
    let mut sender = UspSender::with_transport(
        scfg,
        Arc::new(QuicDatagramFallback::new(
            tx_a,
            QuicDatagramConfig {
                pool_capacity: 512,
                pool_buf_size: 1500,
            },
            None,
        )),
        None,
        None,
    )
    .unwrap();
    let mut rcfg = ReceiverConfig::new(w, h, 60, StreamMode::SharpDesktop);
    rcfg.max_symbol_bytes = 1500;
    let mut receiver = UspReceiver::with_transport(
        rcfg,
        Arc::new(QuicDatagramFallback::new(
            rx_a,
            QuicDatagramConfig {
                pool_capacity: 512,
                pool_buf_size: 1500,
            },
            None,
        )),
        None,
    )
    .unwrap();

    let mut pixels = vec![0u8; (w * h * 4) as usize];
    fill_high_entropy_pattern(&mut pixels, 0x7777_8888);
    sender
        .send_desktop_frame(
            HybridFrameView::new(&pixels, w, h, HybridPixelFormat::Bgra8).unwrap(),
            &[],
            1_000,
        )
        .unwrap();

    let mut pkts = Vec::new();
    while let Some(pkt) = tx_out.try_recv_datagram().unwrap() {
        pkts.push(pkt);
    }
    let first_hdr = decode_header(&pkts[0]).unwrap();
    let fid = first_hdr.frame_id;
    let data_k = first_hdr.data_k;
    assert!(data_k >= 73, "expected data_k >= 73, got {data_k}");

    let send_sym = |sym: u8| {
        let p = pkts
            .iter()
            .find(|p| {
                let h = decode_header(p).unwrap();
                h.frame_id == fid && h.sym_idx == sym
            })
            .unwrap()
            .clone();
        rx_in.send_datagram(p).unwrap();
    };

    // Round 1 (t = 0): arrive sym 0, 1, 3 -> exposes hole sym 2 in low half -> 1 NACK packet!
    for s in [0u8, 1, 3] {
        send_sym(s);
    }
    assert!(receiver.poll_frame(Duration::ZERO).unwrap().is_none());
    let after_round1 = receiver.nack_requests_sent();
    assert_eq!(
        after_round1, 1,
        "Round 1 must emit exactly 1 NACK for lo hole"
    );

    // Incremental out-of-order arrivals within the < 3 ms pacing window exposing new holes in BOTH
    // lo (sym 4..10) and hi (sym 64..69) MUST be coalesced — ZERO unpaced NACK spam!
    for s in [10u8, 15, 66, 70] {
        send_sym(s);
        assert!(receiver.poll_frame(Duration::ZERO).unwrap().is_none());
    }
    assert_eq!(
        receiver.nack_requests_sent(),
        after_round1,
        "progressive out-of-order holes within retry interval must coalesce (zero extra NACKs)"
    );

    // Wait past HYBRID_NACK_RETRY_INTERVAL (3 ms) -> Round 2 fires ONCE covering BOTH halves
    // (lo + hi = 2 NACK packets; total for block = 3 packets across 2 rounds).
    wait_precise(Duration::from_millis(4));
    assert!(receiver.poll_frame(Duration::ZERO).unwrap().is_none());
    let after_round2 = receiver.nack_requests_sent();
    assert_eq!(
        after_round2,
        after_round1 + 2,
        "Round 2 must coalesce missing holes across BOTH lo and hi halves in 2 NACK packets"
    );

    // Even after another >= 4 ms AND another brand-new hole exposed in hi (sym 72 exposing sym 71),
    // the strict 2-round / 4-packet cap MUST suppress any 3rd round!
    wait_precise(Duration::from_millis(4));
    send_sym(72);
    assert!(receiver.poll_frame(Duration::ZERO).unwrap().is_none());
    assert_eq!(
        receiver.nack_requests_sent(),
        after_round2,
        "block must NEVER emit a 3rd NACK round even when new out-of-order holes appear"
    );
}

#[test]
#[allow(clippy::too_many_lines)]
fn saturated_poll_handles_32pkt_intermediate_ack_and_mixed_mtu_probe_nack_without_200ms_stall() {
    // 320x200 high-entropy desktop produces >= 73 packets (>= 32 packets triggers intermediate
    // FeedbackAck inside `process_received_packet` while sym 2 is missing!).
    let w = 320u32;
    let h = 200u32;
    let (tx_a, tx_out) = InMemoryQuicDatagramPair::connected(512, 1452);
    let (rx_a, rx_in) = InMemoryQuicDatagramPair::connected(512, 1452);

    let tx_inner = Arc::new(QuicDatagramFallback::new(
        tx_a,
        QuicDatagramConfig {
            pool_capacity: 256,
            pool_buf_size: 1500,
        },
        None,
    ));
    let rx_inner = Arc::new(QuicDatagramFallback::new(
        rx_a,
        QuicDatagramConfig {
            pool_capacity: 256,
            pool_buf_size: 1500,
        },
        None,
    ));
    let tx_wrap = Arc::new(SaturatedQueueTransport {
        inner: Arc::clone(&tx_inner),
        reject_sends: AtomicBool::new(false),
    });
    let rx_wrap = Arc::new(SaturatedQueueTransport {
        inner: Arc::clone(&rx_inner),
        reject_sends: AtomicBool::new(false),
    });

    let mut scfg = SenderConfig::new(w, h, 60, StreamMode::SharpDesktop);
    scfg.max_fec_parity_m = 0;
    scfg.initial_mtu = 1452;
    scfg.hybrid.enable_tile_history_cache = false;
    let mut sender = UspSender::with_transport(
        scfg,
        Arc::clone(&tx_wrap) as Arc<dyn MediaDatagramTransport>,
        None,
        None,
    )
    .unwrap();
    let mut rcfg = ReceiverConfig::new(w, h, 60, StreamMode::SharpDesktop);
    rcfg.max_symbol_bytes = 1500;
    let mut receiver = UspReceiver::with_transport(
        rcfg,
        Arc::clone(&rx_wrap) as Arc<dyn MediaDatagramTransport>,
        None,
    )
    .unwrap();

    let mut pixels = vec![0u8; (w * h * 4) as usize];
    fill_high_entropy_pattern(&mut pixels, 0xABCD_0005);
    sender
        .send_desktop_frame(
            HybridFrameView::new(&pixels, w, h, HybridPixelFormat::Bgra8).unwrap(),
            &[],
            1_000,
        )
        .unwrap();
    let mut wire = Vec::new();
    while let Some(pkt) = tx_out.try_recv_datagram().unwrap() {
        wire.push(pkt);
    }
    let fid = decode_header(&wire[0]).unwrap().frame_id;
    assert!(
        wire.len() >= 40,
        "need >= 40 packets to trigger 32-pkt intermediate ACK"
    );

    // 1. Deliver >= 36 packets with sym 2 missing + an inbound MtuProbe while receiver TX queue is
    // saturated: intermediate FeedbackAck + MtuProbeReply + NACK MUST share <= 2 ms budget (never
    // stall 200 ms or return Err(QueueFull)!) and still ingest all 36 packets cleanly.
    rx_wrap.reject_sends.store(true, Ordering::Relaxed);
    let probe = ControlSync::MtuProbe {
        probe_id: 7,
        probe_mtu: 1452,
        is_jumbo: false,
    };
    let mut probe_body = [0u8; CONTROL_SYNC_LEN];
    encode_control_sync_into(&probe, &mut probe_body).unwrap();
    let probe_hdr = PacketHeader::new(
        PacketType::ControlSync,
        PacketFlags::END_OF_SLICE | PacketFlags::END_OF_FRAME,
        0,
        0,
        0,
        CodecMode::RawControl,
        500,
        99,
        0,
        1,
        0,
        1_500,
    );
    let mut probe_dgram = vec![0u8; HEADER_LEN + CONTROL_SYNC_LEN];
    probe_hdr
        .encode_into(&mut probe_dgram[..HEADER_LEN])
        .unwrap();
    probe_dgram[HEADER_LEN..].copy_from_slice(&probe_body);
    rx_in.send_datagram(probe_dgram.into()).unwrap();

    for pkt in wire.iter().take(40) {
        let hdr = decode_header(pkt).unwrap();
        if hdr.sym_idx == 2 {
            continue;
        }
        rx_in.send_datagram(pkt.clone()).unwrap();
    }
    let t_rx = Instant::now();
    assert!(receiver.poll_frame(Duration::ZERO).unwrap().is_none());
    let rx_elapsed = t_rx.elapsed();
    assert!(
        rx_elapsed < Duration::from_millis(25),
        "receiver >=32-pkt intermediate ACK + MtuProbe + NACK under saturation took {rx_elapsed:?}"
    );
    rx_wrap.reject_sends.store(false, Ordering::Relaxed);
    // Once queue clears, pending NACK fires immediately without losing packet state!
    assert!(receiver.poll_frame(Duration::ZERO).unwrap().is_none());
    assert!(receiver.nack_requests_sent() >= 1);

    // 2. Sender receives mixed `[MtuProbe, Nack, MtuProbe, Nack, FeedbackAck(REQUEST_KEYFRAME)]`
    // while TX queue is saturated: MUST stay within shared ~2 ms budget, NOT stall 200 ms on
    // MtuProbeReply, and STILL process the trailing FeedbackAck(REQUEST_KEYFRAME)!
    let make_ctrl_dgram = |sync: ControlSync, seq: u16| {
        let mut body = [0u8; CONTROL_SYNC_LEN];
        encode_control_sync_into(&sync, &mut body).unwrap();
        let hdr = PacketHeader::new(
            PacketType::ControlSync,
            PacketFlags::END_OF_SLICE | PacketFlags::END_OF_FRAME,
            0,
            0,
            0,
            CodecMode::RawControl,
            seq,
            u32::from(seq),
            0,
            1,
            0,
            10_000 + u32::from(seq),
        );
        let mut dgram = vec![0u8; HEADER_LEN + CONTROL_SYNC_LEN];
        hdr.encode_into(&mut dgram[..HEADER_LEN]).unwrap();
        dgram[HEADER_LEN..].copy_from_slice(&body);
        dgram
    };
    tx_out
        .send_datagram(make_ctrl_dgram(probe, 1).into())
        .unwrap();
    tx_out
        .send_datagram(make_ctrl_dgram(ControlSync::nack(fid, 0, 0x00FF), 2).into())
        .unwrap();
    tx_out
        .send_datagram(make_ctrl_dgram(probe, 3).into())
        .unwrap();
    tx_out
        .send_datagram(make_ctrl_dgram(ControlSync::nack(fid, 0, 0xFF00), 4).into())
        .unwrap();

    let ack = FeedbackAck {
        highest_packet_seq: 10,
        flags: FeedbackFlags::REQUEST_KEYFRAME,
        ..FeedbackAck::default()
    };
    let mut ack_body = [0u8; FEEDBACK_ACK_LEN];
    encode_feedback_ack_into(&ack, &mut ack_body).unwrap();
    let ack_hdr = PacketHeader::new(
        PacketType::FeedbackAck,
        PacketFlags::EMPTY,
        0,
        0,
        0,
        CodecMode::RawControl,
        5,
        5,
        0,
        1,
        0,
        10_005,
    );
    let mut ack_dgram = vec![0u8; HEADER_LEN + FEEDBACK_ACK_LEN];
    ack_hdr.encode_into(&mut ack_dgram[..HEADER_LEN]).unwrap();
    ack_dgram[HEADER_LEN..].copy_from_slice(&ack_body);
    tx_out.send_datagram(ack_dgram.into()).unwrap();

    assert!(!sender.has_pending_keyframe());
    tx_wrap.reject_sends.store(true, Ordering::Relaxed);
    let t_tx = Instant::now();
    assert_eq!(sender.poll_feedback().unwrap(), 5);
    let tx_elapsed = t_tx.elapsed();
    assert!(
        tx_elapsed < Duration::from_millis(25),
        "sender mixed MtuProbe + NACK + FeedbackAck under saturation took {tx_elapsed:?}"
    );
    assert!(
        sender.has_pending_keyframe(),
        "saturated MtuProbeReply must NOT abort batch before processing trailing FeedbackAck"
    );
}

#[test]
#[allow(clippy::too_many_lines)]
fn real_udp_tx_epoch_rotation_invalidates_cached_hybrid_symbols_for_nack() {
    use std::net::{IpAddr, Ipv4Addr, SocketAddr};

    let w = 128u32;
    let h = 128u32;
    let creds = test_creds(117);
    let tx_cipher = creds.derive_cipher(SessionRole::Initiator).unwrap();
    let rx_cipher = creds.derive_cipher(SessionRole::Responder).unwrap();

    let ephemeral = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0);
    let placeholder = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 9);

    let mut tx_cfg = UdpTransportConfig::new(ephemeral, placeholder);
    tx_cfg.pool_capacity = 256;
    tx_cfg.pool_buf_size = 1500;
    let tx_udp = Arc::new(UdpMediaTransport::bind(tx_cfg, tx_cipher).unwrap());

    let mut rx_cfg = UdpTransportConfig::new(ephemeral, tx_udp.local_addr());
    rx_cfg.pool_capacity = 256;
    rx_cfg.pool_buf_size = 1500;
    let rx_udp = Arc::new(UdpMediaTransport::bind(rx_cfg, rx_cipher).unwrap());
    tx_udp.set_peer_addr(rx_udp.local_addr());

    let mut scfg = SenderConfig::new(w, h, 60, StreamMode::SharpDesktop);
    scfg.max_fec_parity_m = 0;
    scfg.initial_mtu = 1452;
    let mut sender = UspSender::with_transport(
        scfg,
        Arc::clone(&tx_udp) as Arc<dyn MediaDatagramTransport>,
        None,
        None,
    )
    .unwrap();

    // Frame 0 sent under transport epoch generation 0.
    let mut f0 = vec![0u8; (w * h * 4) as usize];
    fill_high_entropy_pattern(&mut f0, 0x1111_2222);
    let r0 = sender
        .send_desktop_frame(
            HybridFrameView::new(&f0, w, h, HybridPixelFormat::Bgra8).unwrap(),
            &[],
            1_000,
        )
        .unwrap();
    let fid0 = r0.frame_id.unwrap();
    assert_eq!(tx_udp.tx_key_epoch_generation(), 0);

    // Wait briefly and drain Frame 0 datagrams on rx_udp.
    std::thread::sleep(Duration::from_millis(10));
    let mut rx_batch = Vec::new();
    while rx_udp.try_recv_batch(&mut rx_batch, 64).unwrap() > 0 {
        rx_batch.clear();
    }

    // Trigger REAL transport key-epoch rotation!
    tx_udp.request_tx_epoch_rotation();
    assert_eq!(tx_udp.tx_key_epoch_generation(), 1);

    // Helper to send a real AEAD-encrypted `ControlSync::Nack` from rx_udp -> tx_udp.
    let send_udp_nack = |target_fid: u32, seq: u16| {
        let sync = ControlSync::nack(target_fid, 0, 1);
        let mut body = [0u8; CONTROL_SYNC_LEN];
        encode_control_sync_into(&sync, &mut body).unwrap();
        let hdr = PacketHeader::new(
            PacketType::ControlSync,
            PacketFlags::END_OF_SLICE | PacketFlags::END_OF_FRAME,
            0,
            0,
            0,
            CodecMode::RawControl,
            seq,
            u32::from(seq),
            0,
            1,
            0,
            5_000 + u32::from(seq),
        );
        let mut buf = rx_udp.pool().try_acquire().unwrap();
        hdr.encode_into(&mut buf.as_full_mut()[..HEADER_LEN])
            .unwrap();
        buf.as_full_mut()[HEADER_LEN..HEADER_LEN + CONTROL_SYNC_LEN].copy_from_slice(&body);
        buf.set_len(HEADER_LEN + CONTROL_SYNC_LEN);
        rx_udp.send_packet(buf).unwrap();
    };

    // 1. NACK for pre-rotation Frame 0 MUST be rejected & invalidated -> 0 retransmits!
    send_udp_nack(fid0, 1);
    let wait_start = Instant::now();
    let mut got_nack0 = false;
    while wait_start.elapsed() < Duration::from_millis(200) {
        if sender.poll_feedback().unwrap() > 0 {
            got_nack0 = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    assert!(got_nack0, "sender must receive encrypted NACK over UDP");
    assert_eq!(
        sender.nack_retransmits_sent(),
        0,
        "pre-rotation hybrid symbol MUST NEVER be retransmitted after request_tx_epoch_rotation()"
    );

    // 2. Frame 1 sent AFTER rotation (epoch gen 1) MUST still retransmit cleanly via NACK!
    let mut f1 = f0.clone();
    fill_high_entropy_pattern(&mut f1, 0x3333_4444);
    let r1 = sender
        .send_desktop_frame(
            HybridFrameView::new(&f1, w, h, HybridPixelFormat::Bgra8).unwrap(),
            &[],
            2_000,
        )
        .unwrap();
    let fid1 = r1.frame_id.unwrap();
    send_udp_nack(fid1, 2);
    let wait_start2 = Instant::now();
    while wait_start2.elapsed() < Duration::from_millis(200) {
        let _ = sender.poll_feedback().unwrap();
        if sender.nack_retransmits_sent() >= 1 {
            break;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    assert_eq!(
        sender.nack_retransmits_sent(),
        1,
        "post-rotation hybrid symbol under current epoch generation must retransmit cleanly"
    );

    sender.shutdown();
    tx_udp.shutdown();
    rx_udp.shutdown();
}

#[test]
#[allow(clippy::too_many_lines)]
fn missing_block_nack_budget_carries_over_on_transition_to_partial() {
    // Split a 128x128 high-entropy keyframe into >= 3 blocks (`Block 0`, `Block 1` with k>=4,
    // `Block 2..N`) and test BOTH missing->partial transition scenarios (Codex m2).
    let w = 128u32;
    let h = 128u32;
    let (tx_a, tx_out) = InMemoryQuicDatagramPair::connected(1024, 1452);
    let mut scfg = SenderConfig::new(w, h, 60, StreamMode::SharpDesktop);
    scfg.initial_mtu = 1452;
    scfg.max_fec_data_k = 12;
    scfg.max_fec_parity_m = 0;
    scfg.hybrid.enable_tile_history_cache = false;
    let mut sender = UspSender::with_transport(
        scfg,
        Arc::new(QuicDatagramFallback::new(
            tx_a,
            QuicDatagramConfig {
                pool_capacity: 1024,
                pool_buf_size: 1500,
            },
            None,
        )),
        None,
        None,
    )
    .unwrap();

    let mut pixels = vec![0u8; (w * h * 4) as usize];
    fill_high_entropy_pattern(&mut pixels, 0xDEAD_0002);
    sender
        .send_desktop_frame(
            HybridFrameView::new(&pixels, w, h, HybridPixelFormat::Bgra8).unwrap(),
            &[],
            5_000,
        )
        .unwrap();

    let mut blocks: Vec<(u32, Vec<_>)> = Vec::new();
    while let Some(pkt) = tx_out.try_recv_datagram().unwrap() {
        let hdr = decode_header(&pkt).unwrap();
        if let Some((_, pkts)) = blocks.iter_mut().find(|(fid, _)| *fid == hdr.frame_id) {
            pkts.push(pkt);
        } else {
            blocks.push((hdr.frame_id, vec![pkt]));
        }
    }
    assert!(blocks.len() >= 3);
    assert!(blocks[1].1.len() >= 4);

    let make_rx = || {
        let (rx_a, rx_in) = InMemoryQuicDatagramPair::connected(1024, 1452);
        let mut rcfg = ReceiverConfig::new(w, h, 60, StreamMode::SharpDesktop);
        rcfg.max_symbol_bytes = 1500;
        let rx = UspReceiver::with_transport(
            rcfg,
            Arc::new(QuicDatagramFallback::new(
                rx_a,
                QuicDatagramConfig {
                    pool_capacity: 1024,
                    pool_buf_size: 1500,
                },
                None,
            )),
            None,
        )
        .unwrap();
        (rx, rx_in)
    };

    // Subcase A: Block 1 exhausts BOTH unseen-block NACK attempts (2/2), THEN its first symbols
    // arrive (sym 0 and sym 2, missing sym 1 -> transitions to partial): MUST emit ZERO new NACKs!
    {
        let (mut rx, rx_in) = make_rx();
        for pkt in &blocks[0].1 {
            rx_in.send_datagram(pkt.clone()).unwrap();
        }
        for pkt in &blocks[2].1 {
            rx_in.send_datagram(pkt.clone()).unwrap();
        }
        assert!(rx.poll_frame(Duration::ZERO).unwrap().is_none());
        assert_eq!(rx.nack_requests_sent(), 1);
        wait_precise(Duration::from_millis(4));
        assert!(rx.poll_frame(Duration::ZERO).unwrap().is_none());
        assert_eq!(rx.nack_requests_sent(), 2);

        // Transition Block 1 from completely missing to partial (deliver sym 0 & sym 2, omit sym 1).
        for pkt in &blocks[1].1 {
            let hdr = decode_header(pkt).unwrap();
            if matches!(hdr.sym_idx, 0 | 2) {
                rx_in.send_datagram(pkt.clone()).unwrap();
            }
        }
        assert!(rx.poll_frame(Duration::ZERO).unwrap().is_none());
        assert_eq!(
            rx.nack_requests_sent(),
            2,
            "exhausted unseen-block budget must carry over when block transitions to partial"
        );
        wait_precise(Duration::from_millis(4));
        assert!(rx.poll_frame(Duration::ZERO).unwrap().is_none());
        assert_eq!(
            rx.nack_requests_sent(),
            2,
            "partial block must NOT regain a fresh NACK budget after missing-block retries"
        );
    }

    // Subcase B: Block 1 sends 1 unseen-block NACK (t0), then IMMEDIATELY (< 3 ms) transitions to
    // partial (sym 0 & sym 2, missing sym 1): pacing interval MUST hold (0 extra NACKs before 3 ms),
    // Round 2 fires ONCE at >= 3 ms, and Round 3+ is suppressed!
    {
        let (mut rx, rx_in) = make_rx();
        for pkt in &blocks[0].1 {
            rx_in.send_datagram(pkt.clone()).unwrap();
        }
        for pkt in &blocks[2].1 {
            rx_in.send_datagram(pkt.clone()).unwrap();
        }
        assert!(rx.poll_frame(Duration::ZERO).unwrap().is_none());
        assert_eq!(rx.nack_requests_sent(), 1);

        // Immediately transition to partial within < 3 ms -> carried-over `last_nack_at` paces it!
        for pkt in &blocks[1].1 {
            let hdr = decode_header(pkt).unwrap();
            if matches!(hdr.sym_idx, 0 | 2) {
                rx_in.send_datagram(pkt.clone()).unwrap();
            }
        }
        assert!(rx.poll_frame(Duration::ZERO).unwrap().is_none());
        assert_eq!(
            rx.nack_requests_sent(),
            1,
            "carried-over last_nack_at must enforce >= 3 ms pacing across missing->partial"
        );

        // After >= 3 ms, Round 2 fires ONCE for the partial block -> total 2!
        wait_precise(Duration::from_millis(4));
        assert!(rx.poll_frame(Duration::ZERO).unwrap().is_none());
        assert_eq!(rx.nack_requests_sent(), 2);

        // After another >= 3 ms, cap holds at 2!
        wait_precise(Duration::from_millis(4));
        assert!(rx.poll_frame(Duration::ZERO).unwrap().is_none());
        assert_eq!(rx.nack_requests_sent(), 2);
    }
}
