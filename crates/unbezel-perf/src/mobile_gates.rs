//! Mobile authoritative UI projection, zero-copy presentation, lock-free 48 kHz audio,
//! and 120 Hz UU-style gesture hot-path performance gates.

use std::{hint::black_box, sync::Arc, time::Instant};

use serde_json::json;
use unbezel_core::mobile_gesture::{
    DISAMBIG_WINDOW_MS, GestureInterrupt, GestureMode, GestureState, MAX_VIEWPORT_ZOOM,
    MIN_VIEWPORT_ZOOM, MobileGestureMachine,
};
use unbezel_mobile::{MobileUiConfig, MobileUiStore};
use unbezel_proto::{KeyCode, MouseButton};
use unbezel_stream_hw::{
    AudioSpscRing, DirtyRect, HardwareCursorOverlay, HeadlessMobilePresenter, MobileNativeSurface,
    MobileSurfacePresenter, ViewportTransform,
};

use crate::{
    alloc_counter::measure_allocations,
    budget::{GateCategory, GateCheckResult, GateStatus, GateValue, M0Budget},
};

const ZERO_ALLOC_VIEWPORT_ITERS: usize = 1_000;
const ZERO_ALLOC_CURSOR_ITERS: usize = 1_200;
const ZERO_ALLOC_AUDIO_FRAMES: usize = 1_000;
const AUDIO_FRAME_SAMPLES_5MS: usize = 480; // 5 ms @ 48 kHz interleaved stereo (240 * 2)

const VIEWPORT_CURSOR_WARMUP: usize = 20;
const VIEWPORT_CURSOR_CYCLES: usize = 500;
const TICKS_PER_BATCH_120HZ: usize = 1_200; // 10 s @ 120 Hz (eliminates 1 us timer quantization)

const DIRTY_PRESENT_W: u32 = 1_920;
const DIRTY_PRESENT_H: u32 = 1_080;
const DIRTY_PRESENT_WARMUP: usize = 5;
const DIRTY_PRESENT_FRAMES: usize = 60;

const AUDIO_THROUGHPUT_ROUNDS: usize = 3;
const AUDIO_THROUGHPUT_FRAMES_PER_ROUND: usize = 4_000;

const GESTURE_WARMUP: usize = 20;
const GESTURE_CYCLES: usize = 400;
const GESTURE_SECONDS_PER_SAMPLE: usize = 10; // 10 s @ 120 Hz = 1,200 mixed gesture events/sample

fn build_typical_mobile_store() -> MobileUiStore {
    let mut store = MobileUiStore::new(MobileUiConfig::ios(), "SELF-FP-0001".to_owned());
    store.apply_runtime_event(&json!({
        "type": "personal",
        "event": "roster",
        "joined": true,
        "blocked": false,
        "pairing": false,
        "remaining": 0,
        "pending": null,
        "updates": null,
        "members": [
            {
                "fingerprint": "FP-MAC-0001",
                "name": "Unbezel (Mac Studio)",
                "platform": "macos",
                "code": "AAAA-1111",
                "paused": false,
                "input": true,
                "route": "route-mac",
                "id": "mac-studio",
                "connection_path": "lan",
                "rtt_ms": 1.2,
                "wan_reachable": true,
                "screen_off": false,
                "monitor_count": 2
            },
            {
                "fingerprint": "FP-WIN-0002",
                "name": "Unbezel (Workstation PC)",
                "platform": "windows",
                "code": "BBBB-2222",
                "paused": false,
                "input": true,
                "route": "route-win",
                "id": "win-pc",
                "connection_path": "p2p",
                "rtt_ms": 14.5,
                "wan_reachable": true,
                "screen_off": false,
                "monitor_count": 1
            }
        ],
        "relay": {
            "enabled": true,
            "mode": "custom",
            "control_addr": "relay.example.com:44781",
            "tls_sha256_pin": "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
            "node_name": "Home Relay",
            "has_token": true,
            "on_demand_only": true,
            "sync_clipboard_over_wan": false,
            "auto_upgrade_lan": true,
            "enable_p2p": true,
            "state": "ready",
            "tls_rtt_ms": 12.0,
            "udp_rtt_ms": 18.0,
            "error": null,
            "online_peer_count": 2,
            "last_probe": null
        }
    }));
    store
}

fn build_attached_presenter_with_cached_cursor() -> HeadlessMobilePresenter {
    let mut presenter = HeadlessMobilePresenter::new();
    presenter
        .attach_surface(
            MobileNativeSurface::IosMetalLayer { layer_ptr: 0x1000 },
            1_179,
            2_556,
            3.0,
        )
        .expect("attach headless mobile surface");
    let cursor_rgba: Arc<[u8]> = Arc::from(vec![0xFFu8; 32 * 32 * 4]);
    presenter.update_cursor(HardwareCursorOverlay {
        visible: true,
        x: 960.0,
        y: 540.0,
        shape_id: 42,
        hotspot_x: 2,
        hotspot_y: 2,
        width: 32,
        height: 32,
        rgba: Some(cursor_rgba),
    });
    assert_eq!(
        presenter.cursor_upload_count(),
        1,
        "initial cursor shape must upload once"
    );
    presenter
}

fn deterministic_stereo_frame(seed: i16) -> [i16; AUDIO_FRAME_SAMPLES_5MS] {
    let mut buf = [0i16; AUDIO_FRAME_SAMPLES_5MS];
    for (idx, slot) in buf.iter_mut().enumerate() {
        let phase = i32::from(idx as u16) * 37 + i32::from(seed);
        *slot = ((phase % 3_000) - 1_500) as i16;
    }
    buf
}

fn sample_dirty_rects_1080p() -> [DirtyRect; 4] {
    [
        DirtyRect::new(64, 64, 256, 64),
        DirtyRect::new(400, 200, 128, 128),
        DirtyRect::new(1_600, 24, 280, 48),
        DirtyRect::new(900, 500, 64, 64),
    ]
}

fn run_single_gesture_cycle_120hz(machine: &mut MobileGestureMachine, base_ms: u64) -> usize {
    let mut emitted = 0usize;

    // 1. 60 ticks of single-finger UU relative pointer moves.
    for tick in 0..60u32 {
        let sign = if tick.is_multiple_of(2) { 1.0 } else { -1.0 };
        emitted += machine.start_pointer_move(sign * 3.5, sign * 1.25).len();
    }
    emitted += machine.gesture_lift().len();

    // 2. 15 ticks: 80 ms two-finger disambiguation resolving into PinchZoom (1.0x..=4.0x).
    emitted += machine
        .begin_two_finger_disambig((400.0, 600.0), (500.0, 600.0), base_ms)
        .len();
    emitted += machine
        .update_two_finger_disambig((390.0, 600.0), (512.0, 600.0), base_ms + 24)
        .len();
    debug_assert_eq!(machine.state(), GestureState::PinchZoom);
    for step in 0..12u32 {
        let zoom = MIN_VIEWPORT_ZOOM + (step as f32) * 0.25;
        emitted += machine.update_pinch_zoom(zoom, 0.5, 0.5).len();
    }
    emitted += machine.gesture_lift().len();

    // 3. 15 ticks: 80 ms two-finger disambiguation resolving into TwoFingerScroll.
    let scroll_t0 = base_ms + DISAMBIG_WINDOW_MS + 16;
    emitted += machine
        .begin_two_finger_disambig((400.0, 600.0), (500.0, 600.0), scroll_t0)
        .len();
    emitted += machine
        .update_two_finger_disambig((400.0, 584.0), (500.0, 584.0), scroll_t0 + 24)
        .len();
    debug_assert_eq!(machine.state(), GestureState::TwoFingerScroll);
    for _ in 0..12u32 {
        emitted += machine.update_two_finger_scroll(0.0, -18.0).len();
    }
    emitted += machine.gesture_lift().len();

    // 4. 15 ticks: paired LeftDrag -> DragLocked -> end_drag.
    emitted += machine.start_left_drag().len();
    for step in 0..6u32 {
        emitted += machine.update_drag_motion(2.0 + step as f32, 1.5).len();
    }
    emitted += machine.lock_drag().len();
    for step in 0..6u32 {
        emitted += machine.update_drag_motion(-2.0, 1.0 + step as f32).len();
    }
    emitted += machine.end_drag().len();

    // 5. 15 ticks: sticky modifiers + view-only mutation block + external interrupt cleanup.
    emitted += machine.toggle_sticky_modifier(KeyCode::ControlLeft).len();
    emitted += machine.toggle_sticky_modifier(KeyCode::ShiftLeft).len();
    emitted += machine.start_left_drag().len();
    let mut interrupted = machine.interrupt(GestureInterrupt::AppBackground);
    emitted += interrupted.len();
    interrupted.clear();

    emitted += machine.set_view_only(true).len();
    let blocked = machine.tap_click(MouseButton::Left);
    debug_assert!(blocked.is_empty());
    emitted += machine.start_pointer_move(6.0, -4.0).len();
    emitted += machine.gesture_lift().len();
    emitted += machine.set_view_only(false).len();

    for _ in 0..6u32 {
        emitted += machine.tap_click(MouseButton::Left).len();
    }

    debug_assert_eq!(machine.mode(), GestureMode::Pointer);
    debug_assert_eq!(machine.state(), GestureState::Idle);
    debug_assert!(!machine.left_down());
    debug_assert!(!machine.right_down());
    debug_assert!(!machine.drag_open());
    debug_assert!(!machine.has_sticky_modifiers());
    debug_assert!(
        (MIN_VIEWPORT_ZOOM..=MAX_VIEWPORT_ZOOM).contains(&machine.viewport_zoom()),
        "viewport zoom must remain clamped"
    );

    emitted
}

fn eval_upper_u64(
    name: &str,
    measured: u64,
    unit: &str,
    target: u64,
    hard_gate: u64,
    detail: impl Into<String>,
) -> GateCheckResult {
    let status = if measured <= target {
        GateStatus::PassTarget
    } else if measured <= hard_gate {
        GateStatus::PassHardGate
    } else {
        GateStatus::Fail
    };
    GateCheckResult {
        name: name.to_owned(),
        category: GateCategory::Mobile,
        measured: GateValue::Int(measured),
        unit: unit.to_owned(),
        target: GateValue::Int(target),
        hard_gate: GateValue::Int(hard_gate),
        lower_is_better: true,
        detail: detail.into(),
        status,
    }
}

fn eval_lower_f64(
    name: &str,
    measured: f64,
    unit: &str,
    target: f64,
    hard_gate: f64,
    detail: impl Into<String>,
) -> GateCheckResult {
    let status = if measured >= target {
        GateStatus::PassTarget
    } else if measured >= hard_gate {
        GateStatus::PassHardGate
    } else {
        GateStatus::Fail
    };
    GateCheckResult {
        name: name.to_owned(),
        category: GateCategory::Mobile,
        measured: GateValue::Float(measured),
        unit: unit.to_owned(),
        target: GateValue::Float(target),
        hard_gate: GateValue::Float(hard_gate),
        lower_is_better: false,
        detail: detail.into(),
        status,
    }
}

fn skipped_debug_u64(name: &str, unit: &str, target: u64, hard_gate: u64) -> GateCheckResult {
    GateCheckResult {
        name: name.to_owned(),
        category: GateCategory::Mobile,
        measured: GateValue::ZERO,
        unit: unit.to_owned(),
        target: GateValue::Int(target),
        hard_gate: GateValue::Int(hard_gate),
        lower_is_better: true,
        detail: "skipped in debug profile (run with --release)".to_owned(),
        status: GateStatus::SkippedDebug,
    }
}

/// Deterministic gates ensuring `MobileUiSnapshot` JSON payload stays compact across JNI / C-ABI
/// and steady-state viewport projection, 120 Hz cursor updates, and 48 kHz lock-free `AudioSpscRing`
/// incur zero heap allocations.
pub fn run_mobile_deterministic_gates(budget: &M0Budget) -> Vec<GateCheckResult> {
    let mut store = build_typical_mobile_store();
    let snap = store.next_snapshot();
    let json_bytes = serde_json::to_vec(&snap)
        .expect("serialize MobileUiSnapshot")
        .len() as u64;

    let snapshot_gate = eval_upper_u64(
        "mobile.snapshot_json_bytes",
        json_bytes,
        "B",
        budget.target_mobile_snapshot_json_bytes,
        budget.max_mobile_snapshot_json_bytes,
        "typical 2-peer + relay MobileUiSnapshot compact JSON size across JNI/C-ABI",
    );

    let mut presenter = build_attached_presenter_with_cached_cursor();
    let ring = AudioSpscRing::new();
    let pcm_in = deterministic_stereo_frame(11);
    let mut pcm_out = [0i16; AUDIO_FRAME_SAMPLES_5MS];

    let ((), alloc_stats) = measure_allocations(|| {
        // 1. ViewportTransform::compute_projection + roundtrip UV mapping across 1.0x..=4.0x zoom.
        for i in 0..ZERO_ALLOC_VIEWPORT_ITERS {
            let t = (i % 100) as f32 / 99.0;
            let xf = ViewportTransform {
                zoom: 1.0 + t * 3.0,
                pan_x: t,
                pan_y: 1.0 - t,
                magnifier_active: i.is_multiple_of(4),
                magnifier_x: 0.25 + 0.5 * t,
                magnifier_y: 0.75 - 0.5 * t,
                magnifier_zoom: 2.2,
            };
            let proj = xf.compute_projection(1_920, 1_080, 1_179, 2_556);
            let mapped = proj.screen_to_source_uv(0.5, 0.5);
            let back = mapped.map(|(su, sv)| proj.source_to_screen_uv(su, sv));
            black_box((proj, back));
        }

        // 2. 120 Hz hardware cursor updates with cached shape_id (zero GPU texture uploads).
        for i in 0..ZERO_ALLOC_CURSOR_ITERS {
            presenter.update_cursor(HardwareCursorOverlay {
                visible: true,
                x: (i % 1_920) as f32,
                y: ((i * 3) % 1_080) as f32,
                shape_id: 42,
                hotspot_x: 2,
                hotspot_y: 2,
                width: 32,
                height: 32,
                rgba: None,
            });
        }

        // 3. 48 kHz stereo lock-free AudioSpscRing steady-state roundtrip + 45 ms backlog trim.
        for _ in 0..ZERO_ALLOC_AUDIO_FRAMES {
            let pushed = ring.push_pcm(&pcm_in);
            let popped = ring.pop_pcm(&mut pcm_out);
            debug_assert_eq!(pushed, AUDIO_FRAME_SAMPLES_5MS);
            debug_assert_eq!(popped, AUDIO_FRAME_SAMPLES_5MS);
            debug_assert_eq!(pcm_out[0], pcm_in[0]);
            black_box(pcm_out[AUDIO_FRAME_SAMPLES_5MS - 1]);
        }
        for _ in 0..12 {
            let _ = ring.push_pcm(&pcm_in);
        }
        let popped_after_trim = ring.pop_pcm(&mut pcm_out);
        debug_assert_eq!(popped_after_trim, AUDIO_FRAME_SAMPLES_5MS);
        debug_assert!(ring.dropped_samples() > 0);
        debug_assert_eq!(ring.dropped_samples() % 2, 0);
        ring.reset_consumer();
    });

    assert_eq!(
        presenter.cursor_upload_count(),
        1,
        "120 Hz steady-state cursor motion must not re-upload unchanged cursor shape"
    );

    let total_ops = ZERO_ALLOC_VIEWPORT_ITERS + ZERO_ALLOC_CURSOR_ITERS + ZERO_ALLOC_AUDIO_FRAMES;
    let zero_alloc_gate = eval_upper_u64(
        "mobile.zero_alloc_hot_path",
        alloc_stats.alloc_count as u64,
        "allocs",
        0,
        budget.max_mobile_hot_path_allocs as u64,
        format!(
            "{total_ops} ops (viewport+120Hz cursor+48kHz AudioSpscRing), {} B allocated, cursor_uploads={}",
            alloc_stats.alloc_bytes,
            presenter.cursor_upload_count(),
        ),
    );

    vec![snapshot_gate, zero_alloc_gate]
}

fn measure_projection_update(budget: &M0Budget) -> GateCheckResult {
    let mut store = build_typical_mobile_store();
    let mut samples_ns = Vec::with_capacity(500);
    for seq in 0..500u64 {
        let ev = json!({
            "type": "usp_stream_stats",
            "active": true,
            "session_id": 7,
            "width": 1920,
            "height": 1080,
            "fps": 60.0,
            "rtt_ms": 12.0 + (seq % 5) as f64,
            "bitrate_kbps": 8500 + (seq % 100),
            "transport": "udp",
            "codec": "HEVC"
        });
        let t0 = Instant::now();
        store.apply_runtime_event(&ev);
        let snap = store.next_snapshot();
        let encoded = serde_json::to_vec(&snap).expect("encode snapshot");
        black_box(encoded.len());
        samples_ns.push(t0.elapsed().as_nanos() as u64);
    }

    samples_ns.sort_unstable();
    let p99_us = samples_ns[(samples_ns.len() * 99) / 100].div_ceil(1_000);
    let p50_us = samples_ns[samples_ns.len() / 2].div_ceil(1_000);

    eval_upper_u64(
        "mobile.projection_update_p99_us",
        p99_us,
        "us",
        budget.target_mobile_projection_p99_us,
        budget.max_mobile_projection_p99_us,
        format!("500 incremental MobileUiStore event+JSON projections (p50={p50_us} us)"),
    )
}

fn measure_viewport_cursor_120hz(budget: &M0Budget) -> GateCheckResult {
    let mut presenter = build_attached_presenter_with_cached_cursor();
    let run_cycle = |presenter: &mut HeadlessMobilePresenter, base: usize| {
        for tick in 0..TICKS_PER_BATCH_120HZ {
            let idx = base + tick;
            let t = (idx % 120) as f32 / 119.0;
            let xf = ViewportTransform {
                zoom: 1.0 + t * 3.0,
                pan_x: t,
                pan_y: 1.0 - t,
                magnifier_active: idx.is_multiple_of(8),
                magnifier_x: 0.2 + 0.6 * t,
                magnifier_y: 0.8 - 0.6 * t,
                magnifier_zoom: 2.2,
            };
            let proj = xf.compute_projection(1_920, 1_080, 1_179, 2_556);
            let mapped = proj.screen_to_source_uv(0.45 + 0.1 * t, 0.5);
            let roundtrip = mapped.map(|(su, sv)| proj.source_to_screen_uv(su, sv));
            presenter.update_cursor(HardwareCursorOverlay {
                visible: true,
                x: 100.0 + 1_600.0 * t,
                y: 80.0 + 900.0 * (1.0 - t),
                shape_id: 42,
                hotspot_x: 2,
                hotspot_y: 2,
                width: 32,
                height: 32,
                rgba: None,
            });
            black_box((proj, roundtrip));
        }
    };

    for w in 0..VIEWPORT_CURSOR_WARMUP {
        run_cycle(&mut presenter, w * TICKS_PER_BATCH_120HZ);
    }

    let mut samples_ns = Vec::with_capacity(VIEWPORT_CURSOR_CYCLES);
    for c in 0..VIEWPORT_CURSOR_CYCLES {
        let t0 = Instant::now();
        run_cycle(
            &mut presenter,
            (VIEWPORT_CURSOR_WARMUP + c) * TICKS_PER_BATCH_120HZ,
        );
        samples_ns.push(t0.elapsed().as_nanos() as u64);
    }

    assert_eq!(
        presenter.cursor_upload_count(),
        1,
        "120 Hz cursor updates must keep 0 redundant GPU uploads"
    );

    samples_ns.sort_unstable();
    let p99_us = samples_ns[(samples_ns.len() * 99) / 100].div_ceil(1_000);
    let p50_us = samples_ns[samples_ns.len() / 2].div_ceil(1_000);

    eval_upper_u64(
        "mobile.viewport_cursor_120hz_p99_us",
        p99_us,
        "us",
        budget.target_mobile_viewport_cursor_120hz_p99_us,
        budget.max_mobile_viewport_cursor_120hz_p99_us,
        format!(
            "{TICKS_PER_BATCH_120HZ}-tick (10 s @ 120 Hz) ViewportTransform + cursor overlay batch (p50={p50_us} us, uploads=1)"
        ),
    )
}

fn measure_dirty_present_1080p(budget: &M0Budget) -> GateCheckResult {
    let mut presenter = build_attached_presenter_with_cached_cursor();
    let dirty_rects = sample_dirty_rects_1080p();
    let mut rgba = vec![0x7Fu8; (DIRTY_PRESENT_W * DIRTY_PRESENT_H * 4) as usize];
    for (idx, chunk) in rgba.as_chunks_mut::<4>().0.iter_mut().enumerate() {
        chunk[0] = (idx & 0xFF) as u8;
        chunk[1] = ((idx >> 4) & 0xFF) as u8;
        chunk[2] = ((idx >> 8) & 0xFF) as u8;
        chunk[3] = 0xFF;
    }

    for _ in 0..DIRTY_PRESENT_WARMUP {
        let timing = presenter
            .present_rgba_dirty(&rgba, DIRTY_PRESENT_W, DIRTY_PRESENT_H, &dirty_rects)
            .expect("warmup present_rgba_dirty");
        black_box(timing);
    }

    let mut samples_ns = Vec::with_capacity(DIRTY_PRESENT_FRAMES);
    for _ in 0..DIRTY_PRESENT_FRAMES {
        let t0 = Instant::now();
        let timing = presenter
            .present_rgba_dirty(&rgba, DIRTY_PRESENT_W, DIRTY_PRESENT_H, &dirty_rects)
            .expect("present_rgba_dirty");
        black_box(timing);
        samples_ns.push(t0.elapsed().as_nanos() as u64);
    }

    assert!(
        presenter.last_upload_was_partial(),
        "4 small dirty rects on 1080p must select partial sub-rect upload plan"
    );
    assert_eq!(
        presenter.submitted_frames(),
        (DIRTY_PRESENT_WARMUP + DIRTY_PRESENT_FRAMES) as u64
    );

    // Enforce MobileLifecycle.tla::NoGpuSubmitAfterDetach on teardown.
    presenter.detach_sync();
    assert!(!presenter.is_attached());
    assert!(
        presenter
            .present_rgba_dirty(&rgba, DIRTY_PRESENT_W, DIRTY_PRESENT_H, &dirty_rects)
            .is_err(),
        "detached presenter must reject GPU submissions"
    );

    samples_ns.sort_unstable();
    let p99_us = samples_ns[(samples_ns.len() * 99) / 100].div_ceil(1_000);
    let p50_us = samples_ns[samples_ns.len() / 2].div_ceil(1_000);

    eval_upper_u64(
        "mobile.dirty_present_1080p_p50_us",
        p50_us,
        "us",
        budget.target_mobile_dirty_present_1080p_p50_us,
        budget.max_mobile_dirty_present_1080p_p50_us,
        format!(
            "{DIRTY_PRESENT_FRAMES} x 1080p HeadlessMobilePresenter::present_rgba_dirty (4 dirty rects, p99={p99_us} us)"
        ),
    )
}

fn measure_audio_spsc_48khz(budget: &M0Budget) -> GateCheckResult {
    let ring = AudioSpscRing::new();
    let pcm_in = deterministic_stereo_frame(23);
    let mut pcm_out = [0i16; AUDIO_FRAME_SAMPLES_5MS];
    let samples_per_round = (AUDIO_THROUGHPUT_FRAMES_PER_ROUND * AUDIO_FRAME_SAMPLES_5MS) as f64;

    // Warmup
    for _ in 0..100 {
        let _ = ring.push_pcm(&pcm_in);
        let _ = ring.pop_pcm(&mut pcm_out);
    }

    let mut round_msps = Vec::with_capacity(AUDIO_THROUGHPUT_ROUNDS);
    let mut checksum = 0i64;
    for _ in 0..AUDIO_THROUGHPUT_ROUNDS {
        let t0 = Instant::now();
        for _ in 0..AUDIO_THROUGHPUT_FRAMES_PER_ROUND {
            let pushed = ring.push_pcm(&pcm_in);
            let popped = ring.pop_pcm(&mut pcm_out);
            debug_assert_eq!(pushed, AUDIO_FRAME_SAMPLES_5MS);
            debug_assert_eq!(popped, AUDIO_FRAME_SAMPLES_5MS);
            checksum = checksum.wrapping_add(i64::from(pcm_out[0]));
        }
        let secs = t0.elapsed().as_secs_f64().max(1e-9);
        round_msps.push((samples_per_round / secs) / 1_000_000.0);
    }
    black_box(checksum);
    assert_eq!(
        ring.dropped_samples(),
        0,
        "steady-state 48 kHz AudioSpscRing roundtrip must drop 0 samples"
    );

    round_msps.sort_by(f64::total_cmp);
    let median_msps = round_msps[round_msps.len() / 2];
    let realtime_x = median_msps / 0.096; // 48 kHz * 2 ch = 0.096 Msps

    eval_lower_f64(
        "mobile.audio_spsc_48khz_msps",
        median_msps,
        "Msps",
        budget.target_mobile_audio_spsc_48khz_msps,
        budget.min_mobile_audio_spsc_48khz_msps,
        format!(
            "AudioSpscRing 48 kHz stereo push+pop ({AUDIO_THROUGHPUT_ROUNDS}-round median, {realtime_x:.0}x real-time, 0 drops)"
        ),
    )
}

fn measure_gesture_120hz(budget: &M0Budget) -> GateCheckResult {
    let mut machine = MobileGestureMachine::new();
    for w in 0..GESTURE_WARMUP {
        for sec in 0..GESTURE_SECONDS_PER_SAMPLE {
            let base_ms = ((w * GESTURE_SECONDS_PER_SAMPLE + sec) as u64) * 1_000;
            let emitted = run_single_gesture_cycle_120hz(&mut machine, base_ms);
            black_box(emitted);
        }
    }

    let mut samples_ns = Vec::with_capacity(GESTURE_CYCLES);
    let mut total_actions = 0usize;
    for c in 0..GESTURE_CYCLES {
        let t0 = Instant::now();
        for sec in 0..GESTURE_SECONDS_PER_SAMPLE {
            let base_ms =
                (((GESTURE_WARMUP + c) * GESTURE_SECONDS_PER_SAMPLE + sec) as u64) * 1_000;
            total_actions += run_single_gesture_cycle_120hz(&mut machine, base_ms);
        }
        samples_ns.push(t0.elapsed().as_nanos() as u64);
    }
    black_box(total_actions);

    samples_ns.sort_unstable();
    let p99_us = samples_ns[(samples_ns.len() * 99) / 100].div_ceil(1_000);
    let p50_us = samples_ns[samples_ns.len() / 2].div_ceil(1_000);

    eval_upper_u64(
        "mobile.gesture_120hz_p99_us",
        p99_us,
        "us",
        budget.target_mobile_gesture_120hz_p99_us,
        budget.max_mobile_gesture_120hz_p99_us,
        format!(
            "1200-event (10 s @ 120 Hz) MobileGestureMachine + 80 ms disambig batch (p50={p50_us} us)"
        ),
    )
}

/// Release latency and throughput gates for mobile UI projection, zero-copy presentation math,
/// dirty-rect headless presenter, lock-free 48 kHz audio ring, and 120 Hz UU gesture state machine.
pub fn run_mobile_release_gates(budget: &M0Budget, allow_debug: bool) -> Vec<GateCheckResult> {
    if cfg!(debug_assertions) && !allow_debug {
        return vec![
            skipped_debug_u64(
                "mobile.projection_update_p99_us",
                "us",
                budget.target_mobile_projection_p99_us,
                budget.max_mobile_projection_p99_us,
            ),
            skipped_debug_u64(
                "mobile.viewport_cursor_120hz_p99_us",
                "us",
                budget.target_mobile_viewport_cursor_120hz_p99_us,
                budget.max_mobile_viewport_cursor_120hz_p99_us,
            ),
            skipped_debug_u64(
                "mobile.dirty_present_1080p_p50_us",
                "us",
                budget.target_mobile_dirty_present_1080p_p50_us,
                budget.max_mobile_dirty_present_1080p_p50_us,
            ),
            GateCheckResult {
                name: "mobile.audio_spsc_48khz_msps".to_owned(),
                category: GateCategory::Mobile,
                measured: GateValue::ZERO,
                unit: "Msps".to_owned(),
                target: GateValue::Float(budget.target_mobile_audio_spsc_48khz_msps),
                hard_gate: GateValue::Float(budget.min_mobile_audio_spsc_48khz_msps),
                lower_is_better: false,
                detail: "skipped in debug profile (run with --release)".to_owned(),
                status: GateStatus::SkippedDebug,
            },
            skipped_debug_u64(
                "mobile.gesture_120hz_p99_us",
                "us",
                budget.target_mobile_gesture_120hz_p99_us,
                budget.max_mobile_gesture_120hz_p99_us,
            ),
        ];
    }

    vec![
        measure_projection_update(budget),
        measure_viewport_cursor_120hz(budget),
        measure_dirty_present_1080p(budget),
        measure_audio_spsc_48khz(budget),
        measure_gesture_120hz(budget),
    ]
}

#[cfg(test)]
mod tests {
    use unbezel_core::mobile_gesture::GestureAction;
    use unbezel_stream_hw::AUDIO_MAX_QUEUED_SAMPLES;

    use super::*;
    use crate::{
        budget::GateReport,
        compare::{compare_reports_with_anchor, format_dual_markdown},
    };

    #[test]
    fn viewport_transform_projection_roundtrips_and_clamps_zoom() {
        let xf = ViewportTransform {
            zoom: 6.5, // exceeds 4.0x ceiling
            pan_x: 0.75,
            pan_y: 0.25,
            magnifier_active: true,
            magnifier_x: 0.5,
            magnifier_y: 0.5,
            magnifier_zoom: 2.2,
        };
        let sanitized = xf.sanitized();
        assert!((sanitized.zoom - 4.0).abs() < 1e-4);
        let proj = xf.compute_projection(1_920, 1_080, 1_179, 2_556);
        let (su, sv) = proj
            .screen_to_source_uv(0.5, 0.5)
            .expect("center pixel maps onto desktop");
        let (sx, sy) = proj.source_to_screen_uv(su, sv);
        assert!((sx - 0.5).abs() < 1e-4);
        assert!((sy - 0.5).abs() < 1e-4);
    }

    #[test]
    fn headless_presenter_tracks_partial_dirty_rects_cursor_dedup_and_detach_fence() {
        let mut presenter = build_attached_presenter_with_cached_cursor();
        let rgba = vec![0xAAu8; 320 * 180 * 4];
        let dirty = [DirtyRect::new(16, 16, 64, 32)];

        // First frame allocates framebuffer -> full-frame upload.
        presenter
            .present_rgba_dirty(&rgba, 320, 180, &dirty)
            .expect("first present");
        assert!(!presenter.last_upload_was_partial());

        // Second frame with small dirty rect -> partial sub-rect upload.
        presenter
            .present_rgba_dirty(&rgba, 320, 180, &dirty)
            .expect("second present");
        assert!(presenter.last_upload_was_partial());

        // Cursor moves with unchanged shape_id must not trigger re-upload.
        for step in 0..120u32 {
            presenter.update_cursor(HardwareCursorOverlay {
                visible: true,
                x: step as f32,
                y: step as f32,
                shape_id: 42,
                hotspot_x: 2,
                hotspot_y: 2,
                width: 32,
                height: 32,
                rgba: None,
            });
        }
        assert_eq!(presenter.cursor_upload_count(), 1);

        // Synchronous detach blocks all further GPU submissions.
        presenter.detach_sync();
        assert!(!presenter.is_attached());
        assert!(
            presenter
                .present_rgba_dirty(&rgba, 320, 180, &dirty)
                .is_err()
        );
        assert_eq!(presenter.submitted_frames(), 2);
    }

    #[test]
    fn audio_spsc_ring_trims_backlog_above_45ms_and_preserves_stereo_alignment() {
        let ring = AudioSpscRing::new();
        let frame = deterministic_stereo_frame(7);
        let mut out = [0i16; AUDIO_FRAME_SAMPLES_5MS];

        // Steady-state roundtrip preserves exact samples with zero drops.
        assert_eq!(ring.push_pcm(&frame), AUDIO_FRAME_SAMPLES_5MS);
        assert_eq!(ring.pop_pcm(&mut out), AUDIO_FRAME_SAMPLES_5MS);
        assert_eq!(out, frame);
        assert_eq!(ring.dropped_samples(), 0);

        // Push 12 x 5 ms = 60 ms (> 45 ms cap) and confirm trim preserves even stereo count.
        for _ in 0..12 {
            let _ = ring.push_pcm(&frame);
        }
        assert!(ring.queued_samples() > AUDIO_MAX_QUEUED_SAMPLES);
        assert_eq!(ring.pop_pcm(&mut out), AUDIO_FRAME_SAMPLES_5MS);
        assert!(ring.dropped_samples() > 0);
        assert_eq!(ring.dropped_samples() % 2, 0);
        assert!(ring.queued_samples() <= AUDIO_MAX_QUEUED_SAMPLES);
    }

    #[test]
    fn mobile_gesture_cycle_exercises_disambig_drag_view_only_and_zero_stuck_interrupts() {
        let mut machine = MobileGestureMachine::new();
        let emitted = run_single_gesture_cycle_120hz(&mut machine, 1_000);
        assert!(emitted > 80, "expected full 120 Hz gesture cycle actions");
        assert_eq!(machine.state(), GestureState::Idle);
        assert!(!machine.left_down());
        assert!(!machine.right_down());
        assert!(!machine.drag_open());
        assert!(!machine.has_sticky_modifiers());

        // Verify 80 ms disambiguation deadline deterministically resolves subtle pinch vs scroll.
        let _ = machine.begin_two_finger_disambig((100.0, 100.0), (200.0, 100.0), 5_000);
        let actions = machine.update_two_finger_disambig(
            (100.0, 104.0),
            (200.0, 104.0),
            5_000 + DISAMBIG_WINDOW_MS,
        );
        assert!(
            actions
                .iter()
                .any(|a| matches!(a, GestureAction::Scroll { .. })),
            "80 ms tie-break with pure centroid travel must resolve to TwoFingerScroll"
        );
        assert_eq!(machine.state(), GestureState::TwoFingerScroll);
        let _ = machine.gesture_lift();
        assert_eq!(machine.state(), GestureState::Idle);
    }

    #[test]
    fn new_mobile_gates_remain_compatible_with_legacy_anchor_and_baseline_reports() {
        // Simulate a legacy baseline/anchor JSON predating the new M3 mobile budget fields & checks.
        let legacy_json = json!({
            "profile": "release",
            "passed": true,
            "budget": {
                "target_mobile_snapshot_json_bytes": 8192,
                "max_mobile_snapshot_json_bytes": 16384,
                "target_mobile_projection_p99_us": 150,
                "max_mobile_projection_p99_us": 500
            },
            "checks": [
                {
                    "name": "mobile.snapshot_json_bytes",
                    "category": "Mobile",
                    "measured": 2048,
                    "unit": "B",
                    "target": 8192,
                    "hard_gate": 16384,
                    "lower_is_better": true,
                    "detail": "legacy snapshot",
                    "status": "PassTarget"
                },
                {
                    "name": "mobile.projection_update_p99_us",
                    "category": "Mobile",
                    "measured": 40,
                    "unit": "us",
                    "target": 150,
                    "hard_gate": 500,
                    "lower_is_better": true,
                    "detail": "legacy projection",
                    "status": "PassTarget"
                }
            ]
        });
        let legacy: GateReport =
            serde_json::from_value(legacy_json).expect("deserialize legacy GateReport");

        let budget = M0Budget::default();
        let current = GateReport::build(
            "release",
            budget,
            vec![
                eval_upper_u64("mobile.snapshot_json_bytes", 2_048, "B", 8_192, 16_384, ""),
                eval_upper_u64("mobile.zero_alloc_hot_path", 0, "allocs", 0, 0, ""),
                eval_upper_u64("mobile.projection_update_p99_us", 38, "us", 150, 500, ""),
                eval_upper_u64(
                    "mobile.viewport_cursor_120hz_p99_us",
                    18,
                    "us",
                    100,
                    1_000,
                    "",
                ),
                eval_upper_u64(
                    "mobile.dirty_present_1080p_p50_us",
                    290,
                    "us",
                    800,
                    4_000,
                    "",
                ),
                eval_lower_f64(
                    "mobile.audio_spsc_48khz_msps",
                    1_400.0,
                    "Msps",
                    200.0,
                    50.0,
                    "",
                ),
                eval_upper_u64("mobile.gesture_120hz_p99_us", 28, "us", 150, 1_500, ""),
            ],
        );

        let dual = compare_reports_with_anchor(&legacy, &legacy, &current, 20.0, 30.0);
        assert!(
            dual.passed,
            "new mobile metrics must not break legacy compare --anchor"
        );
        let md = format_dual_markdown(&dual);
        assert!(md.contains("PASSED"));
        assert!(md.contains("`mobile.projection_update_p99_us`"));
    }
}
