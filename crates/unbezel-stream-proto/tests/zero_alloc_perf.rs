//! Zero-allocation deterministic proof and release throughput benchmark for `unbezel-stream-proto`.
//!
//! Note on `unsafe`: The library crate (`src/lib.rs`) strictly enforces `#![forbid(unsafe_code)]`.
//! `#[allow(unsafe_code)]` below is strictly limited to the `GlobalAlloc` test instrumentation
//! wrapper (mirroring `crates/unbezel-perf/src/alloc_counter.rs`) so heap allocations are
//! deterministically counted at runtime.

use std::{
    alloc::{GlobalAlloc, Layout, System},
    cell::Cell,
    hint::black_box,
    sync::{
        Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::Instant,
};

use unbezel_stream_proto::{
    AUDIO_FLAG_NONE, AUDIO_FRAME_HDR_LEN, AudioCodecTag, AudioFrameHeader, BLIT_OP_LEN, BlitFlags,
    BlitOp, BlitOpIter, CONTROL_SYNC_LEN, CURSOR_MOVE_LEN, CURSOR_SHAPE_HDR_LEN,
    CURSOR_SHAPE_HEADER_LEN, CodecMode, ControlSync, CursorFlags, CursorPacket, CursorPixelFormat,
    CursorShapeHeader, DAMAGE_TILE_HEADER_LEN, DamageTileHeader, FEEDBACK_ACK_LEN, FeedbackAck,
    FeedbackFlags, HEADER_LEN, PacketFlags, PacketHeader, PacketType, TileEncoding, TileFlags,
    build_aead_nonce, build_aead_nonce_from_wire, decode_audio_frame_header, decode_blit_op,
    decode_control_sync, decode_cursor_packet, decode_cursor_shape_header,
    decode_damage_tile_header, decode_fec_symbol_len, decode_feedback_ack, decode_header,
    encode_audio_frame_header_into, encode_blit_op_into, encode_blit_ops_into,
    encode_control_sync_into, encode_cursor_packet_into, encode_cursor_shape_header_into,
    encode_damage_tile_header_into, encode_fec_symbol_len_into, encode_feedback_ack_into,
    encode_header_into, frame_id_wrapping_add,
};

static ANY_TRACKING: AtomicBool = AtomicBool::new(false);
static ALLOC_COUNT: AtomicUsize = AtomicUsize::new(0);
static ALLOC_BYTES: AtomicUsize = AtomicUsize::new(0);
static MEASURE_LOCK: Mutex<()> = Mutex::new(());

thread_local! {
    static TRACK_THIS_THREAD: Cell<bool> = const { Cell::new(false) };
}

#[derive(Debug, Default)]
struct CountingAlloc;

#[global_allocator]
static ALLOC: CountingAlloc = CountingAlloc;

#[allow(unsafe_code)]
// SAFETY: Delegates directly to `std::alloc::System` with identical layouts and pointers;
// atomic and thread-local counters perform no heap allocations and do not alias.
unsafe impl GlobalAlloc for CountingAlloc {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        if ANY_TRACKING.load(Ordering::Relaxed)
            && TRACK_THIS_THREAD.try_with(Cell::get).unwrap_or(false)
        {
            ALLOC_COUNT.fetch_add(1, Ordering::Relaxed);
            ALLOC_BYTES.fetch_add(layout.size(), Ordering::Relaxed);
        }
        // SAFETY: Forwards unchanged layout to `System`.
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: Forwards matching pointer and layout to `System`.
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        if ANY_TRACKING.load(Ordering::Relaxed)
            && TRACK_THIS_THREAD.try_with(Cell::get).unwrap_or(false)
        {
            ALLOC_COUNT.fetch_add(1, Ordering::Relaxed);
            ALLOC_BYTES.fetch_add(layout.size(), Ordering::Relaxed);
        }
        // SAFETY: Forwards unchanged layout to `System`.
        unsafe { System.alloc_zeroed(layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        if ANY_TRACKING.load(Ordering::Relaxed)
            && TRACK_THIS_THREAD.try_with(Cell::get).unwrap_or(false)
        {
            ALLOC_COUNT.fetch_add(1, Ordering::Relaxed);
            ALLOC_BYTES.fetch_add(new_size, Ordering::Relaxed);
        }
        // SAFETY: Forwards matching pointer, layout, and new_size to `System`.
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct AllocStats {
    count: usize,
    bytes: usize,
}

fn measure_allocs<R>(f: impl FnOnce() -> R) -> (R, AllocStats) {
    let _guard = MEASURE_LOCK.lock().expect("measure lock poisoned");
    ALLOC_COUNT.store(0, Ordering::SeqCst);
    ALLOC_BYTES.store(0, Ordering::SeqCst);

    TRACK_THIS_THREAD.with(|flag| flag.set(true));
    ANY_TRACKING.store(true, Ordering::SeqCst);

    let out = f();

    ANY_TRACKING.store(false, Ordering::SeqCst);
    TRACK_THIS_THREAD.with(|flag| flag.set(false));

    let stats = AllocStats {
        count: ALLOC_COUNT.load(Ordering::SeqCst),
        bytes: ALLOC_BYTES.load(Ordering::SeqCst),
    };
    (out, stats)
}

#[test]
fn counting_allocator_canary_detects_heap_allocations() {
    let (v, stats) = measure_allocs(|| {
        let mut buf = Vec::<u8>::with_capacity(black_box(128));
        buf.push(black_box(0xAB));
        black_box(buf)
    });
    assert_eq!(v[0], 0xAB);
    assert!(
        stats.count >= 1 && stats.bytes >= 128,
        "canary allocation was not observed: {stats:?}"
    );
}

fn sample_control_syncs() -> [ControlSync; 9] {
    [
        ControlSync::MtuProbe {
            probe_id: 1,
            probe_mtu: 8952,
            is_jumbo: true,
        },
        ControlSync::MtuProbeReply {
            probe_id: 1,
            acked_mtu: 1452,
            rx_ts_us: 456,
        },
        ControlSync::VsyncPhase {
            phase_error_us: -120,
            refresh_interval_us: 8333,
            vblank_seq: 99,
        },
        ControlSync::LtrRequest {
            base_ltr_frame_id: 120,
            ltr_slot_id: 1,
            force_idr: false,
            target_bitrate_kbps: 20_000,
        },
        ControlSync::Pause { reason_code: 0 },
        ControlSync::Resume {
            request_keyframe: true,
            resume_epoch: 3,
        },
        ControlSync::KeyEpochRotate {
            next_epoch: 4,
            effective_frame_id: 1000,
        },
        ControlSync::ResolutionChange {
            width: 1920,
            height: 1080,
            scale_factor_x100: 150,
            effective_frame_id: 2000,
        },
        ControlSync::nack(2001, 64, 0x8000_0000_0000_0009),
    ]
}

struct HotPlaneSamples {
    header: PacketHeader,
    salt: [u8; 4],
    ops: [BlitOp; 2],
    tile: DamageTileHeader,
    ack: FeedbackAck,
    cursor: CursorShapeHeader,
    controls: [ControlSync; 9],
}

fn build_hot_plane_samples() -> HotPlaneSamples {
    HotPlaneSamples {
        header: PacketHeader::new(
            PacketType::VideoSlice,
            PacketFlags::KEYFRAME | PacketFlags::ENCRYPTED,
            1,
            2,
            3,
            CodecMode::Hevc,
            42,
            123_456,
            0,
            12,
            3,
            987_654,
        ),
        salt: [0x11, 0x22, 0x33, 0x44],
        ops: [
            BlitOp {
                src_x: 0,
                src_y: 32,
                dst_x: 0,
                dst_y: 0,
                width: 1920,
                height: 1048,
                surface_id: 0,
                flags: BlitFlags::VERTICAL_SCROLL,
            },
            BlitOp::new(10, 20, 30, 40, 200, 100),
        ],
        tile: DamageTileHeader {
            x: 64,
            y: 64,
            width: 64,
            height: 64,
            payload_len: 512,
            encoding: TileEncoding::YCoCgRLossless,
            flags: TileFlags::ALPHA_OPAQUE,
        },
        ack: FeedbackAck {
            sack_bitmap: 0xFFFF_0000_AAAA_5555,
            echo_capture_ts_us: 123_456,
            owd_gradient_us: 150,
            ltr_frame_id: 9_999,
            recv_rate_kbps: 45_000,
            highest_packet_seq: 500,
            decode_queue_depth: 1,
            flags: FeedbackFlags::LTR_ACK_VALID,
            ltr_slot_id: 0,
        },
        cursor: CursorShapeHeader {
            shape_hash: 0xABCD_EF01_2345_6789,
            width: 32,
            height: 32,
            hotspot_x: 2,
            hotspot_y: 2,
            payload_len: 0,
            format: CursorPixelFormat::CachedReference,
            flags: CursorFlags::VISIBLE,
        },
        controls: sample_control_syncs(),
    }
}

#[test]
fn all_hot_plane_codecs_perform_zero_heap_allocations() {
    let s = build_hot_plane_samples();
    let mut hdr_buf = [0u8; HEADER_LEN];
    let mut blit_buf = [0u8; BLIT_OP_LEN * 2];
    let mut tile_buf = [0u8; DAMAGE_TILE_HEADER_LEN];
    let mut ack_buf = [0u8; FEEDBACK_ACK_LEN];
    let mut cur_buf = [0u8; CURSOR_SHAPE_HEADER_LEN];
    let mut cur_move_buf = [0u8; CURSOR_MOVE_LEN];
    let mut cur_shape_buf = [0u8; CURSOR_SHAPE_HDR_LEN + 64];
    let mut audio_buf = [0u8; AUDIO_FRAME_HDR_LEN];
    let mut ctrl_buf = [0u8; CONTROL_SYNC_LEN];
    let mut sym_buf = [0u8; 32];
    let cursor_bitmap = [0x5Au8; 64];
    let cursor_move = CursorPacket::Move {
        x: 1920,
        y: 1080,
        visible: true,
        shape_id: 0xABCD_EF01_2345_6789,
    };
    let cursor_shape = CursorPacket::Shape {
        shape_id: 0xABCD_EF01_2345_6789,
        width: 4,
        height: 4,
        hotspot_x: 1,
        hotspot_y: 1,
        compressed_bgra: &cursor_bitmap,
    };
    let audio_hdr = AudioFrameHeader::new(
        AudioCodecTag::ImaAdpcm,
        2,
        48,
        120,
        AUDIO_FLAG_NONE,
        42,
        9_999,
    );

    let (checksum, stats) = measure_allocs(|| {
        let mut acc: u64 = 0;

        encode_header_into(black_box(&s.header), &mut hdr_buf).expect("encode header");
        let h_dec = decode_header(black_box(&hdr_buf)).expect("decode header");
        let n1 = build_aead_nonce(&h_dec, s.salt);
        let n2 = build_aead_nonce_from_wire(&hdr_buf, s.salt);
        assert_eq!(n1, n2);
        acc ^= u64::from(h_dec.capture_ts_us) ^ u64::from(n1[11]);

        encode_blit_op_into(&s.ops[0], &mut blit_buf[..BLIT_OP_LEN]).expect("encode blit");
        let b0 = decode_blit_op(&blit_buf[..BLIT_OP_LEN]).expect("decode blit");
        acc ^= u64::from(b0.width);
        encode_blit_ops_into(&s.ops, &mut blit_buf).expect("encode blits");
        for op in BlitOpIter::new(&blit_buf).expect("iter blits") {
            acc = acc.wrapping_add(u64::from(op.height));
        }

        encode_damage_tile_header_into(&s.tile, &mut tile_buf).expect("encode tile");
        let t_dec = decode_damage_tile_header(&tile_buf).expect("decode tile");
        acc ^= u64::from(t_dec.payload_len);

        encode_feedback_ack_into(&s.ack, &mut ack_buf).expect("encode ack");
        let a_dec = decode_feedback_ack(&ack_buf).expect("decode ack");
        acc ^= a_dec.sack_bitmap;

        encode_cursor_shape_header_into(&s.cursor, &mut cur_buf).expect("encode cursor");
        let c_dec = decode_cursor_shape_header(&cur_buf).expect("decode cursor");
        acc ^= c_dec.shape_hash;

        let mv_len =
            encode_cursor_packet_into(&cursor_move, &mut cur_move_buf).expect("encode cursor move");
        let mv_dec = decode_cursor_packet(&cur_move_buf[..mv_len]).expect("decode cursor move");
        assert_eq!(mv_dec, cursor_move);
        acc ^= u64::from(mv_len as u32);

        let sh_len = encode_cursor_packet_into(&cursor_shape, &mut cur_shape_buf)
            .expect("encode cursor shape");
        let sh_dec = decode_cursor_packet(&cur_shape_buf[..sh_len]).expect("decode cursor shape");
        assert_eq!(sh_dec, cursor_shape);
        acc ^= u64::from(sh_len as u32);

        encode_audio_frame_header_into(&audio_hdr, &mut audio_buf).expect("encode audio hdr");
        let aud_dec = decode_audio_frame_header(&audio_buf).expect("decode audio hdr");
        assert_eq!(aud_dec, audio_hdr);
        acc ^= u64::from(aud_dec.capture_ts_us);

        for msg in &s.controls {
            encode_control_sync_into(msg, &mut ctrl_buf).expect("encode ctrl");
            let d = decode_control_sync(&ctrl_buf).expect("decode ctrl");
            assert_eq!(&d, msg);
            acc ^= u64::from(d.kind().as_u8());
        }

        encode_fec_symbol_len_into(20, &mut sym_buf).expect("encode fec len");
        let sl = decode_fec_symbol_len(&sym_buf).expect("decode fec len");
        acc ^= u64::from(sl);

        black_box(acc)
    });

    assert_ne!(checksum, 0);
    assert_eq!(
        stats,
        AllocStats { count: 0, bytes: 0 },
        "hot-plane codecs must perform 0 heap allocations, observed: {stats:?}"
    );
}

#[test]
fn header_encode_decode_release_throughput_and_zero_alloc() {
    let iters: u64 = if cfg!(debug_assertions) {
        200_000
    } else {
        20_000_000
    };

    let salt = black_box([0xA1, 0xB2, 0xC3, 0xD4]);
    let mut header = PacketHeader::new(
        PacketType::VideoSlice,
        PacketFlags::ENCRYPTED | PacketFlags::END_OF_SLICE,
        2,
        1,
        0,
        CodecMode::Hevc,
        0,
        0,
        0,
        16,
        2,
        1_000_000,
    );
    let mut wire = [0u8; HEADER_LEN];

    // Warmup
    for i in 0..10_000u64 {
        header.packet_seq = i as u16;
        header.frame_id = frame_id_wrapping_add(header.frame_id, 1);
        encode_header_into(black_box(&header), black_box(&mut wire)).expect("warmup encode");
        let dec = decode_header(black_box(&wire)).expect("warmup decode");
        black_box(dec);
    }

    let ((checksum, elapsed), stats) = measure_allocs(|| {
        let start = Instant::now();
        let mut acc: u64 = 0;

        for i in 0..iters {
            header.packet_seq = i as u16;
            header.frame_id = (i as u32) & 0x00FF_FFFF;
            header.sym_idx = (i & 0x0F) as u8;
            header.capture_ts_us = header.capture_ts_us.wrapping_add(8);

            let n = encode_header_into(black_box(&header), black_box(&mut wire))
                .expect("encode header");
            let dec = decode_header(black_box(&wire[..n])).expect("decode header");

            acc = acc
                .wrapping_add(u64::from(dec.packet_seq))
                .wrapping_add(u64::from(dec.frame_id))
                .wrapping_add(u64::from(dec.capture_ts_us));
        }

        let elapsed = start.elapsed();
        (black_box(acc), elapsed)
    });

    assert_ne!(checksum, 0);
    assert_eq!(
        stats,
        AllocStats { count: 0, bytes: 0 },
        "header encode+decode loop allocated on heap: {stats:?}"
    );

    let secs = elapsed.as_secs_f64();
    let ops_per_sec = (iters as f64) / secs;
    let ns_per_pair = (secs * 1e9) / (iters as f64);

    // Also measure combined header encode + deterministic AEAD nonce + decode
    let nonce_iters = iters / 2;
    let ((nonce_checksum, nonce_elapsed), nonce_stats) = measure_allocs(|| {
        let start = Instant::now();
        let mut acc: u64 = 0;
        for i in 0..nonce_iters {
            header.packet_seq = i as u16;
            header.frame_id = (i as u32) & 0x00FF_FFFF;
            header.sym_idx = (i & 0x0F) as u8;
            header.capture_ts_us = header.capture_ts_us.wrapping_add(8);
            let n = encode_header_into(black_box(&header), black_box(&mut wire)).expect("encode");
            let nonce = black_box(build_aead_nonce_from_wire(black_box(&wire), salt));
            let dec = decode_header(black_box(&wire[..n])).expect("decode");
            acc = acc
                .wrapping_add(u64::from(nonce[11]))
                .wrapping_add(u64::from(dec.frame_id))
                .wrapping_add(u64::from(dec.capture_ts_us));
        }
        (black_box(acc), start.elapsed())
    });
    assert_ne!(nonce_checksum, 0);
    assert_eq!(nonce_stats, AllocStats { count: 0, bytes: 0 });
    let nonce_ops_per_sec = (nonce_iters as f64) / nonce_elapsed.as_secs_f64();

    println!(
        "[usp-proto bench] profile={} iters={} elapsed={:.3}ms throughput={:.2}M header encode+decode/s ({:.2} ns/pair) allocs={} | +nonce={:.2}M/s",
        if cfg!(debug_assertions) {
            "debug"
        } else {
            "release"
        },
        iters,
        secs * 1e3,
        ops_per_sec / 1e6,
        ns_per_pair,
        stats.count,
        nonce_ops_per_sec / 1e6,
    );

    if !cfg!(debug_assertions) {
        assert!(
            ops_per_sec > 10_000_000.0,
            "release throughput gate failed: {:.2}M ops/s <= 10.00M ops/s",
            ops_per_sec / 1e6
        );
    }
}
