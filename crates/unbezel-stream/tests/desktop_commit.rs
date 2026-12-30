//! Replay counterexamples from formal/usp/Desktop.tla through the actual
//! sender, FEC packetizer, receiver, compositor and feedback channel.
use std::{sync::Arc, time::Duration};
use unbezel_stream::{
    HybridFrameView, HybridPixelFormat, ReceivedFrame, ReceiverConfig, SenderConfig, StreamMode,
    UspReceiver, UspSender,
};
use unbezel_stream_proto::{
    FeedbackFlags, HEADER_LEN, PacketType, decode_feedback_ack, decode_header,
};
use unbezel_stream_transport::{
    InMemoryQuicDatagramPair as Mem, QuicDatagramBackend, QuicDatagramConfig,
    QuicDatagramFallback as Wire,
};

fn pipe() -> (Arc<Wire<Mem>>, Mem) {
    let (a, b) = Mem::connected(1024, 1500);
    (
        Arc::new(Wire::new(a, QuicDatagramConfig::default(), None)),
        b,
    )
}

fn pair(w: u32, h: u32, mode: StreamMode) -> (UspSender, Mem, Mem, UspReceiver) {
    let (tx, outgoing) = pipe();
    let (rx, incoming) = pipe();
    let mut cfg = ReceiverConfig::new(w, h, 60, mode);
    cfg.max_symbol_bytes = 1500;
    let receiver = UspReceiver::with_transport(cfg, rx, None).unwrap();
    let sender =
        UspSender::with_transport(SenderConfig::new(w, h, 60, mode), tx, None, None).unwrap();
    (sender, outgoing, incoming, receiver)
}

fn send(tx: &mut UspSender, pixels: &[u8], ts: u32) {
    let (w, h) = tx.resolution();
    let view = HybridFrameView::new(pixels, w, h, HybridPixelFormat::Bgra8).unwrap();
    assert!(tx.send_desktop_frame(view, &[], ts).unwrap().is_keyframe);
}

fn poll(rx: &mut UspReceiver) -> Option<u32> {
    match rx.poll_frame(Duration::ZERO).unwrap() {
        Some(ReceivedFrame::Desktop { frame_id, .. }) => Some(frame_id),
        None => None,
        other => panic!("{other:?}"),
    }
}

fn requested(wire: &Mem, forward: Option<&Mem>) -> bool {
    let mut found = false;
    while let Some(p) = wire.try_recv_datagram().unwrap() {
        let Ok(hdr) = decode_header(&p) else {
            continue;
        };
        if hdr.packet_type == PacketType::FeedbackAck
            && decode_feedback_ack(&p[HEADER_LEN..])
                .unwrap()
                .flags
                .contains(FeedbackFlags::REQUEST_KEYFRAME)
        {
            found = true;
            if let Some(out) = forward {
                out.send_datagram(p).unwrap();
            }
        }
    }
    found
}

#[test]
fn older_keyframe_cannot_rewind_a_newer_commit() {
    for mode in [StreamMode::SharpDesktop, StreamMode::HybridAdaptive] {
        let (mut tx, out, wire, mut rx) = pair(64, 64, mode);
        let green = [0, 255, 0, 255].repeat(64 * 64);
        send(&mut tx, &[0, 0, 255, 255].repeat(64 * 64), 1000);
        tx.request_keyframe();
        send(&mut tx, &green, 2000);
        let old = out.try_recv_datagram().unwrap().unwrap();
        let new = out.try_recv_datagram().unwrap().unwrap();
        assert!(out.try_recv_datagram().unwrap().is_none());
        wire.send_datagram(new).unwrap();
        assert_eq!(poll(&mut rx), Some(1));
        wire.send_datagram(old).unwrap();
        assert_eq!(poll(&mut rx), None, "late KEYFRAME in {mode:?}");
        assert!(rx.compositor().unwrap().framebuffer() == green);
    }
}

// A high-entropy desktop spans two FEC blocks even at the default K limit.
fn split_keyframe() -> (UspSender, Mem, Mem, UspReceiver, Vec<u8>) {
    let (mut tx, out, wire, rx) = pair(320, 240, StreamMode::SharpDesktop);
    let mut data = vec![0; 320 * 240 * 4];
    let mut state = 0x1234_5678_9abc_def0_u64;
    for pixel in data.as_chunks_mut::<4>().0 {
        state = state
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        pixel.copy_from_slice(&[
            (state >> 56) as u8,
            (state >> 48) as u8,
            (state >> 40) as u8,
            255,
        ]);
    }
    send(&mut tx, &data, 1000);
    (tx, out, wire, rx, data)
}

#[test]
fn orphan_tail_waits_for_the_missing_first_symbol_then_commits_once() {
    let (_tx, out, wire, mut rx, pixels) = split_keyframe();
    let first = out.try_recv_datagram().unwrap().unwrap();
    let mut last = 0;
    while let Some(p) = out.try_recv_datagram().unwrap() {
        let header = decode_header(&p).unwrap();
        assert_eq!(header.parity_m, 0);
        last = header.frame_id;
        wire.send_datagram(p).unwrap();
        assert_eq!(poll(&mut rx), None, "orphan END_OF_FRAME was published");
    }
    assert!(last > 0);
    wire.send_datagram(first).unwrap();
    assert_eq!(poll(&mut rx), Some(last));
    assert!(rx.compositor().unwrap().framebuffer() == pixels);
    assert_eq!(poll(&mut rx), None);
}

#[test]
fn missing_final_symbol_recovers_without_more_traffic() {
    let (mut tx, out, wire, mut rx, pixels) = split_keyframe();
    let mut last = None;
    while let Some(p) = out.try_recv_datagram().unwrap() {
        if let Some(prev) = last.replace(p) {
            wire.send_datagram(prev).unwrap();
            assert_eq!(poll(&mut rx), None);
        }
    }
    assert!(decode_header(&last.unwrap()).unwrap().frame_id > 0);
    // No subsequent media. Lose the first request as well.
    assert!(rx.poll_frame(Duration::from_millis(80)).unwrap().is_none());
    assert!(requested(&wire, None), "missing EOF must trigger recovery");
    assert!(rx.poll_frame(Duration::from_millis(200)).unwrap().is_none());
    assert!(
        requested(&wire, Some(&out)),
        "retry even on a static desktop"
    );
    // The retry travels back through real FeedbackAck decoding and resets
    // the sender. The cached, unchanged frame must now produce a keyframe.
    tx.poll_feedback().unwrap();
    assert!(tx.has_pending_keyframe());
    send(&mut tx, &pixels, 2000);
    let mut commits = 0;
    while let Some(p) = out.try_recv_datagram().unwrap() {
        wire.send_datagram(p).unwrap();
        commits += usize::from(poll(&mut rx).is_some());
    }
    assert_eq!(commits, 1);
    assert!(rx.compositor().unwrap().framebuffer() == pixels);
    let _ = requested(&wire, None);
    assert!(rx.poll_frame(Duration::from_millis(180)).unwrap().is_none());
    assert!(
        !requested(&wire, None),
        "a committed recovery must disarm the timer"
    );
}

#[test]
fn unfinished_frame_keeps_the_previous_canvas() {
    let (_tx, out, wire, mut rx, _pixels) = split_keyframe();
    while let Some(p) = out.try_recv_datagram().unwrap() {
        if decode_header(&p).unwrap().frame_id != 0 {
            break;
        }
        wire.send_datagram(p).unwrap();
        assert_eq!(poll(&mut rx), None);
    }
    assert_eq!(rx.stats().frames_completed, 1);
    assert!(
        rx.compositor()
            .unwrap()
            .framebuffer()
            .iter()
            .all(|&v| v == 0),
        "uncommitted pixels leaked"
    );
    // The entire second block is absent, so no partially filled FEC slot
    // can signal the loss. The open image itself must time out.
    assert!(rx.poll_frame(Duration::from_millis(80)).unwrap().is_none());
    assert!(requested(&wire, None));
}

#[test]
fn incomplete_first_block_also_requests_recovery_on_a_static_desktop() {
    let (_tx, out, wire, mut rx, _pixels) = split_keyframe();
    let first = out.try_recv_datagram().unwrap().unwrap();
    assert!(decode_header(&first).unwrap().data_k > 1);
    wire.send_datagram(first).unwrap();
    assert!(rx.poll_frame(Duration::from_millis(80)).unwrap().is_none());
    assert_eq!(rx.stats().frames_completed, 0);
    assert!(requested(&wire, None));
}
