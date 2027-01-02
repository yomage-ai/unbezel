//! Replay formal/usp/QuicPacing.tla against the real paced QUIC datagram transport,
//! real WAN queue-depth backpressure predicate, and real byte-budgeted `HybridEncoder` settle path.

use std::{
    collections::VecDeque,
    net::{IpAddr, Ipv4Addr, SocketAddr},
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use unbezel_stream::UspSender;
use unbezel_stream_core::LinkProfile;
use unbezel_stream_hybrid::{
    FramePlan, HybridConfig, HybridEncoder, apply_frame_plan,
    classifier::ClassifierConfig,
    compositor::Compositor,
    tile::{FrameView, PixelFormat},
};
use unbezel_stream_transport::{
    Bytes, MediaDatagramTransport, NoopPacer, QuicDatagramBackend, QuicDatagramConfig,
    QuicDatagramFallback, QuicPacedTxConfig, QuicTxPumpOutcome, TransportError, USP_HEADER_LEN,
    WireHeader,
};

const QUIC_CAP_PACKETS: usize = 3;
const QUEUE_CAP_PACKETS: usize = 4;
const PKT_WIRE_LEN: usize = 1000;
const SCENE_WIDTH: u32 = 192; // 3 x 64px tiles
const SCENE_HEIGHT: u32 = 64;

/// Deterministic QUIC datagram backend implementing Quinn's exact `make_space_for` silent
/// oldest-first eviction semantics when `buffered_bytes + data.len() > capacity_bytes`.
#[derive(Debug)]
struct BoundedEvictingQuicBackend {
    capacity_bytes: usize,
    queue: Mutex<VecDeque<Bytes>>,
    used_bytes: AtomicUsize,
    evicted: AtomicUsize,
}

impl BoundedEvictingQuicBackend {
    fn new(capacity_packets: usize, packet_len: usize) -> Self {
        Self {
            capacity_bytes: capacity_packets * packet_len,
            queue: Mutex::new(VecDeque::with_capacity(capacity_packets)),
            used_bytes: AtomicUsize::new(0),
            evicted: AtomicUsize::new(0),
        }
    }

    fn queued_packets(&self) -> usize {
        self.queue.lock().unwrap().len()
    }

    fn evicted_count(&self) -> usize {
        self.evicted.load(Ordering::Acquire)
    }

    fn drain_one(&self) -> bool {
        let mut guard = self.queue.lock().unwrap();
        if let Some(pkt) = guard.pop_front() {
            self.used_bytes.fetch_sub(pkt.len(), Ordering::Release);
            true
        } else {
            false
        }
    }
}

impl QuicDatagramBackend for BoundedEvictingQuicBackend {
    fn send_datagram(&self, data: Bytes) -> Result<(), TransportError> {
        let len = data.len();
        let mut guard = self.queue.lock().unwrap();
        let mut used = self.used_bytes.load(Ordering::Acquire);
        while used + len > self.capacity_bytes {
            let Some(old) = guard.pop_front() else {
                break;
            };
            used = used.saturating_sub(old.len());
            self.evicted.fetch_add(1, Ordering::Release);
        }
        guard.push_back(data);
        self.used_bytes.store(used + len, Ordering::Release);
        Ok(())
    }

    fn try_recv_datagram(&self) -> Result<Option<Bytes>, TransportError> {
        Ok(None)
    }

    fn recv_datagram_timeout(&self, _timeout: Duration) -> Result<Option<Bytes>, TransportError> {
        Ok(None)
    }

    fn max_datagram_size(&self) -> usize {
        1200
    }

    fn send_buffer_space(&self) -> Option<usize> {
        let used = self.used_bytes.load(Ordering::Acquire);
        Some(self.capacity_bytes.saturating_sub(used))
    }

    fn peer_addr(&self) -> SocketAddr {
        SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 19_001)
    }

    fn close(&self) {}
}

fn octal_ops(mut path: u64) -> Vec<u8> {
    let mut digits = Vec::new();
    while path > 0 {
        digits.push((path & 7) as u8);
        path >>= 3;
    }
    digits.reverse();
    digits
}

fn high_entropy_three_tile_scene() -> Vec<u8> {
    // 3 tiles of 64x64 filled with identical-entropy non-solid deterministic noise so every tile
    // compresses to a consistent non-trivial wire size and never collapses into a 4-byte SolidFill.
    let mut pixels = vec![0u8; (SCENE_WIDTH as usize) * (SCENE_HEIGHT as usize) * 4];
    let mut state: u32 = 0x1234_5678;
    for px in pixels.as_chunks_mut::<4>().0 {
        state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        px[0] = (state >> 24) as u8;
        px[1] = (state >> 16) as u8;
        px[2] = (state >> 8) as u8;
        px[3] = 255;
    }
    pixels
}

fn measure_two_tile_settle_budget(pixels: &[u8]) -> usize {
    let view = FrameView::new(pixels, SCENE_WIDTH, SCENE_HEIGHT, PixelFormat::Bgra8).unwrap();
    let cfg = HybridConfig {
        enable_scroll_detection: false,
        enable_tile_history_cache: false,
        max_tile_merge_width: 64,
        max_tile_merge_area: 4096,
        classifier: ClassifierConfig {
            settle_delay_frames: 1,
            max_settle_tiles_per_frame: 2,
            ..ClassifierConfig::default()
        },
        ..HybridConfig::default()
    };
    let mut enc = HybridEncoder::new(SCENE_WIDTH, SCENE_HEIGHT, PixelFormat::Bgra8, cfg).unwrap();
    let _ = enc.encode_frame(view, &[]).unwrap();
    enc.mark_video_fallback_for_settle();
    let FramePlan::Update(u) = enc.encode_frame(view, &[]).unwrap() else {
        panic!("expected settle update");
    };
    assert_eq!(u.settle_refine_count(), 2);
    // Exact wire size of 2 tiles (each 12B header + payload), allowing 2 tiles but strictly < 3.
    u.damage_tiles()
        .map(|(_, payload, _)| 12 + payload.len())
        .sum()
}

fn enqueue_bulk_packets(
    transport: &QuicDatagramFallback<BoundedEvictingQuicBackend>,
    count: usize,
    seq: &mut u16,
) {
    for _ in 0..count {
        let mut pkt = transport.pool().try_acquire().expect("pool buffer");
        let hdr = WireHeader {
            packet_type: 0, // VideoSlice -> TxPriority::Bulk
            stream_id: 1,
            packet_seq: *seq,
            frame_id: 1,
            ..WireHeader::default()
        };
        *seq = seq.wrapping_add(1);
        hdr.encode_into(pkt.as_full_mut()).unwrap();
        pkt.as_full_mut()[USP_HEADER_LEN..PKT_WIRE_LEN].fill(0x5A);
        pkt.set_len(PKT_WIRE_LEN);
        transport
            .send_packet(pkt)
            .expect("admitted frame must never overflow paced TX queue");
    }
}

#[allow(clippy::too_many_lines)]
fn replay_row(
    scene: &[u8],
    two_tile_budget: usize,
    [
        path,
        expected_txq,
        expected_qbuf,
        expected_settle,
        expected_add_pkts,
        expected_can_pump,
    ]: [u64; 6],
) {
    let view = FrameView::new(scene, SCENE_WIDTH, SCENE_HEIGHT, PixelFormat::Bgra8).unwrap();
    let backend = BoundedEvictingQuicBackend::new(QUIC_CAP_PACKETS, PKT_WIRE_LEN);
    let transport = QuicDatagramFallback::new_paced(
        backend,
        QuicDatagramConfig {
            pool_capacity: 64,
            pool_buf_size: 2048,
        },
        None,
        QuicPacedTxConfig {
            tx_queue_capacity: QUEUE_CAP_PACKETS,
            pacer: Arc::new(NoopPacer),
            pacer_controller: None,
            headroom_reserve_bytes: 0,
            max_quinn_buffered_bytes: 0,
            spawn_tx_thread: false,
        },
    );

    let hybrid_cfg = HybridConfig {
        enable_scroll_detection: false,
        enable_tile_history_cache: false,
        classifier: ClassifierConfig {
            settle_delay_frames: 1,
            max_settle_tiles_per_frame: 0,
            max_settle_bytes_per_frame: two_tile_budget,
            ..ClassifierConfig::default()
        },
        ..HybridConfig::default()
    };
    let mut hybrid =
        HybridEncoder::new(SCENE_WIDTH, SCENE_HEIGHT, PixelFormat::Bgra8, hybrid_cfg).unwrap();
    let mut compositor = Compositor::new(SCENE_WIDTH, SCENE_HEIGHT, PixelFormat::Bgra8).unwrap();
    apply_frame_plan(&mut compositor, hybrid.encode_frame(view, &[]).unwrap()).unwrap();

    let mut remaining_settle = 0usize;
    let mut seq = 1u16;
    let mut last_add_pkts = 0usize;
    let mut last_can_pump = false;

    for op in octal_ops(path) {
        last_add_pkts = 0;
        last_can_pump = false;
        match op {
            1 => {
                // Non-keyframe delta (2 packets) guarded by real UspSender WAN backpressure.
                if !UspSender::should_defer_wan_frame(
                    LinkProfile::WanRelay,
                    false,
                    false,
                    transport.tx_queue_len(),
                    transport.tx_queue_capacity(),
                ) {
                    enqueue_bulk_packets(&transport, 2, &mut seq);
                    last_add_pkts = 2;
                }
            }
            2 => {
                // Keyframe (4 packets > QUIC buffer capacity 3).
                enqueue_bulk_packets(&transport, 4, &mut seq);
                last_add_pkts = 4;
            }
            3 => {
                // SettleRefine tick guarded by real WAN backpressure + real byte budget.
                let deferred = UspSender::should_defer_wan_frame(
                    LinkProfile::WanRelay,
                    false,
                    true,
                    transport.tx_queue_len(),
                    transport.tx_queue_capacity(),
                );
                if !deferred && hybrid.has_pending_settle() {
                    let plan = hybrid.encode_frame(view, &[]).unwrap();
                    if let FramePlan::Update(u) = plan {
                        let count = u.settle_refine_count();
                        let wire_bytes: usize =
                            u.damage_tiles().map(|(_, p, _)| 12 + p.len()).sum();
                        assert!(
                            wire_bytes <= two_tile_budget,
                            "settle byte budget violated after {path:o}: {wire_bytes} > {two_tile_budget}"
                        );
                        assert!(count <= 2, "settle emitted {count} tiles after {path:o}");
                        enqueue_bulk_packets(&transport, count, &mut seq);
                        remaining_settle = remaining_settle.saturating_sub(count);
                        last_add_pkts = count;
                    }
                    apply_frame_plan(&mut compositor, plan).unwrap();
                }
            }
            4 => {
                // Paced TX worker step checking real `send_buffer_space()` headroom.
                let outcome = transport.try_pump_one_tx_packet();
                last_can_pump = outcome == QuicTxPumpOutcome::Sent;
            }
            5 => {
                // Underlying QUIC connection drains one datagram onto the wire.
                let _ = transport.backend().drain_one();
            }
            6 => {
                // Full-frame lossy video arms all 3 tiles for SettleRefine.
                hybrid.mark_video_fallback_for_settle();
                compositor
                    .apply_raw_rect(
                        unbezel_stream_hybrid::tile::Rect::new(0, 0, SCENE_WIDTH, SCENE_HEIGHT),
                        &vec![0x77; scene.len()],
                        (SCENE_WIDTH as usize) * 4,
                    )
                    .unwrap();
                remaining_settle = 3;
            }
            7 => {}
            _ => unreachable!("unexpected QuicPacing op {op}"),
        }
    }

    assert_eq!(
        transport.backend().evicted_count(),
        0,
        "silent QUIC datagram self-eviction occurred on path {path:o}"
    );
    assert_eq!(
        transport.telemetry().tx_queue_drops,
        0,
        "TX queue overflow occurred on path {path:o}"
    );
    assert_eq!(
        transport.tx_queue_len(),
        expected_txq as usize,
        "txq mismatch on path {path:o}"
    );
    assert_eq!(
        transport.backend().queued_packets(),
        expected_qbuf as usize,
        "qbuf mismatch on path {path:o}"
    );
    assert_eq!(
        remaining_settle, expected_settle as usize,
        "settle mismatch on path {path:o}"
    );
    assert_eq!(
        hybrid.has_pending_settle(),
        remaining_settle > 0,
        "HybridEncoder pending_settle mismatch on path {path:o}"
    );
    assert_eq!(
        last_add_pkts, expected_add_pkts as usize,
        "addPkts mismatch on path {path:o}"
    );
    assert_eq!(
        last_can_pump,
        expected_can_pump != 0,
        "canPump mismatch on path {path:o}"
    );

    // Drain to quiescence and confirm Recovery (zero queued packets, zero lossy pixels, zero evictions).
    for _ in 0..16 {
        while transport.backend().drain_one() {}
        while transport.try_pump_one_tx_packet() == QuicTxPumpOutcome::Sent {}
        while transport.backend().drain_one() {}
        if hybrid.has_pending_settle()
            && !UspSender::should_defer_wan_frame(
                LinkProfile::WanRelay,
                false,
                true,
                transport.tx_queue_len(),
                transport.tx_queue_capacity(),
            )
        {
            let plan = hybrid.encode_frame(view, &[]).unwrap();
            if let FramePlan::Update(u) = plan {
                enqueue_bulk_packets(&transport, u.settle_refine_count(), &mut seq);
            }
            apply_frame_plan(&mut compositor, plan).unwrap();
        }
    }
    assert_eq!(transport.tx_queue_len(), 0);
    assert_eq!(transport.backend().queued_packets(), 0);
    assert_eq!(transport.backend().evicted_count(), 0);
    assert!(!hybrid.has_pending_settle());
    assert_eq!(compositor.pixel_diff_count(scene), 0);
}

#[test]
fn large_keyframe_paced_through_smaller_quic_buffer_never_self_evicts() {
    let scene = high_entropy_three_tile_scene();
    let budget = measure_two_tile_settle_budget(&scene);
    // Path (octal): 2 (4-pkt keyframe), 4,4,4 (fill 3-pkt QUIC buffer), 4 (blocked by headroom!),
    // 5 (wire drains 1), 4 (4th pkt moves cleanly into QUIC buffer with 0 evictions!).
    replay_row(&scene, budget, [0o24_444, 1, 3, 0, 0, 0]);
    replay_row(&scene, budget, [0o2_444_454, 0, 3, 0, 0, 1]);
}

#[test]
fn settle_byte_budget_bounds_burst_and_defers_under_tx_backpressure() {
    let scene = high_entropy_three_tile_scene();
    let budget = measure_two_tile_settle_budget(&scene);
    // Arm 3 settle tiles (6), emit first settle tick (3) -> capped at 2 tiles (1 left),
    // second settle tick immediately deferred (txq=2 >= Backpressure=2) -> 0 added!
    replay_row(&scene, budget, [0o63, 2, 0, 1, 2, 0]);
    replay_row(&scene, budget, [0o633, 2, 0, 1, 0, 0]);
    // Pump 1 packet (4 -> txq=1 < 2), now final settle tile emits cleanly (3 -> txq=2, settle=0).
    replay_row(&scene, budget, [0o6343, 2, 1, 0, 1, 0]);
}

#[test]
#[ignore = "scripts/verify-usp.py supplies the TLC transition tables"]
fn tlc_quic_pacing() {
    let dir = std::path::PathBuf::from(std::env::var_os("USP_PACING_DIR").unwrap());
    let table = std::fs::read_to_string(dir.join("QuicPacing.txt")).unwrap();
    let scene = high_entropy_three_tile_scene();
    let budget = measure_two_tile_settle_budget(&scene);
    let mut count = 0usize;
    for row in table.lines() {
        let fields: Vec<u64> = row.split(',').map(|v| v.parse().unwrap()).collect();
        replay_row(&scene, budget, fields.try_into().unwrap());
        count += 1;
    }
    println!("Checked {count} TLC cases for QuicPacing");
}
