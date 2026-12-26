//! Executable gate suites: wire/struct sizes, zero-allocation audit, latency percentiles, and throughput.

use std::{hint::black_box, mem::size_of, time::Instant};

use unbezel_core::{DeskEngine, EngineEffect, EngineInput};
use unbezel_proto::{
    ButtonState, ControlMessage, DatagramFrame, DeviceId, KeyCode, KeyState, MouseButton,
    PayloadId, PayloadKind, PayloadOffer, decode_frame, encode_frame_into,
};

use crate::{
    alloc_counter::{AllocStats, measure_allocations},
    budget::{GateCategory, GateCheckResult, GateStatus, GateValue, M0Budget},
    fixtures::build_standard_engine,
};

const ALLOC_ITERS: u64 = 1_000;
const TIMING_WARMUP: usize = 2_000;
const TIMING_SAMPLES: usize = 2_000;
const TIMING_BATCH: usize = 64;
const THROUGHPUT_EVENTS: u64 = 200_000;

/// Runs all deterministic wire-size and struct-size checks (safe in both debug & release).
pub fn run_wire_size_gates(budget: &M0Budget) -> Vec<GateCheckResult> {
    let mut buf = [0u8; 512];
    let cases = [
        (
            "wire.pointer_delta",
            encode_len(
                &DatagramFrame::PointerDelta {
                    seq: 1_000_000,
                    dx: 12.5,
                    dy: -8.25,
                },
                &mut buf,
            ),
            12,
            budget.max_pointer_delta_wire_bytes as u64,
            "postcard DatagramFrame::PointerDelta",
        ),
        (
            "wire.scroll",
            encode_len(
                &DatagramFrame::Scroll {
                    seq: 1_000_000,
                    dx: 0.0,
                    dy: -120.0,
                },
                &mut buf,
            ),
            12,
            budget.max_scroll_wire_bytes as u64,
            "postcard DatagramFrame::Scroll",
        ),
        (
            "wire.key",
            encode_len(
                &ControlMessage::Key {
                    code: KeyCode::ControlLeft,
                    state: KeyState::Down,
                },
                &mut buf,
            ),
            6,
            budget.max_key_wire_bytes as u64,
            "postcard ControlMessage::Key",
        ),
        (
            "wire.mouse_button",
            encode_len(
                &ControlMessage::MouseButton {
                    button: MouseButton::Left,
                    state: ButtonState::Down,
                },
                &mut buf,
            ),
            6,
            budget.max_mouse_button_wire_bytes as u64,
            "postcard ControlMessage::MouseButton",
        ),
        (
            "wire.heartbeat",
            encode_len(
                &ControlMessage::Heartbeat {
                    sent_at_ms: 1_765_000_000_000,
                },
                &mut buf,
            ),
            10,
            budget.max_heartbeat_wire_bytes as u64,
            "postcard ControlMessage::Heartbeat",
        ),
        (
            "wire.clipboard_offer_meta",
            encode_len(&sample_clipboard_offer(), &mut buf),
            96,
            budget.max_clipboard_offer_wire_bytes as u64,
            "3-MIME lazy ClipboardOffer (25MB body excluded)",
        ),
        (
            "mem.datagram_frame_size",
            size_of::<DatagramFrame>() as u64,
            16,
            budget.max_datagram_struct_bytes as u64,
            "std::mem::size_of::<DatagramFrame>()",
        ),
    ];

    cases
        .into_iter()
        .map(|(name, measured, target, hard, detail)| {
            eval_upper_bound(
                name,
                GateCategory::WireSize,
                measured,
                "B",
                target,
                hard,
                detail,
            )
        })
        .collect()
}

fn encode_len<T: serde::Serialize>(msg: &T, buf: &mut [u8]) -> u64 {
    encode_frame_into(msg, buf).expect("encode frame").len() as u64
}

fn sample_clipboard_offer() -> ControlMessage {
    ControlMessage::ClipboardOffer(PayloadOffer {
        id: PayloadId(42),
        source: DeviceId::new("win-workstation"),
        generation: 12,
        kind: PayloadKind::Clipboard {
            mime_types: vec![
                "image/png".to_owned(),
                "text/plain".to_owned(),
                "text/html".to_owned(),
            ],
        },
        total_bytes: 25 * 1024 * 1024,
        lazy: true,
    })
}

/// Runs deterministic zero-allocation hot-path checks.
/// Requires `CountingAlloc` to be registered as `#[global_allocator]` in the caller binary/test.
pub fn run_zero_alloc_gates(budget: &M0Budget) -> Vec<GateCheckResult> {
    let mut engine = build_standard_engine();
    let mut effects: Vec<EngineEffect> = Vec::with_capacity(16);
    let mut wire_buf = [0u8; 64];

    let local_stats = audit_local_pointer_allocs(&mut engine, &mut effects);
    engine.handle_into(
        EngineInput::FocusDevice {
            target: DeviceId::new("mac"),
            now_ms: 2_000,
        },
        &mut effects,
    );
    let remote_stats = audit_remote_pointer_allocs(&mut engine, &mut effects);
    let key_stats = audit_key_allocs(&mut engine, &mut effects);
    let btn_stats = audit_button_allocs(&mut engine, &mut effects);
    let wire_stats = audit_wire_allocs(&mut wire_buf);

    let hard = budget.max_hot_path_allocs as u64;
    vec![
        alloc_check("alloc.local_pointer_move", local_stats, hard, ALLOC_ITERS),
        alloc_check(
            "alloc.remote_pointer_delta",
            remote_stats,
            hard,
            ALLOC_ITERS,
        ),
        alloc_check("alloc.local_key_win_mac", key_stats, hard, ALLOC_ITERS * 4),
        alloc_check("alloc.local_mouse_button", btn_stats, hard, ALLOC_ITERS * 2),
        alloc_check(
            "alloc.wire_hot_roundtrip",
            wire_stats,
            hard,
            ALLOC_ITERS * 2,
        ),
    ]
}

fn alloc_check(name: &str, stats: AllocStats, hard: u64, ops: u64) -> GateCheckResult {
    eval_upper_bound(
        name,
        GateCategory::ZeroAlloc,
        stats.alloc_count as u64,
        "allocs",
        0,
        hard,
        format!("{ops} ops, {} bytes allocated", stats.alloc_bytes),
    )
}

fn audit_local_pointer_allocs(
    engine: &mut DeskEngine,
    effects: &mut Vec<EngineEffect>,
) -> AllocStats {
    let ((), stats) = measure_allocations(|| {
        for i in 0..ALLOC_ITERS {
            engine.handle_into(
                EngineInput::LocalPointerMove {
                    x_px: 1920.0 + (i % 50) as f32,
                    y_px: 1080.0,
                    dx_px: 2.0,
                    dy_px: 0.5,
                    now_ms: 100 + i,
                },
                effects,
            );
            black_box(effects.len());
        }
    });
    stats
}

fn audit_remote_pointer_allocs(
    engine: &mut DeskEngine,
    effects: &mut Vec<EngineEffect>,
) -> AllocStats {
    let ((), stats) = measure_allocations(|| {
        for i in 0..ALLOC_ITERS {
            let dir = if i % 2 == 0 { 4.0 } else { -4.0 };
            engine.handle_into(
                EngineInput::RemotePointerDelta {
                    dx_px: dir,
                    dy_px: 0.0,
                    now_ms: 2_010 + i,
                },
                effects,
            );
            black_box(effects.len());
        }
    });
    stats
}

fn audit_key_allocs(engine: &mut DeskEngine, effects: &mut Vec<EngineEffect>) -> AllocStats {
    let ((), stats) = measure_allocations(|| {
        for i in 0..ALLOC_ITERS {
            let base = 4_000 + i * 20;
            for (offset, code, state) in [
                (0, KeyCode::ControlLeft, KeyState::Down),
                (2, KeyCode::KeyC, KeyState::Down),
                (4, KeyCode::KeyC, KeyState::Up),
                (6, KeyCode::ControlLeft, KeyState::Up),
            ] {
                engine.handle_into(
                    EngineInput::LocalKey {
                        code,
                        state,
                        now_ms: base + offset,
                    },
                    effects,
                );
            }
            black_box(effects.len());
        }
    });
    stats
}

fn audit_button_allocs(engine: &mut DeskEngine, effects: &mut Vec<EngineEffect>) -> AllocStats {
    let ((), stats) = measure_allocations(|| {
        for _ in 0..ALLOC_ITERS {
            engine.handle_into(
                EngineInput::LocalMouseButton {
                    button: MouseButton::Left,
                    state: ButtonState::Down,
                },
                effects,
            );
            engine.handle_into(
                EngineInput::LocalMouseButton {
                    button: MouseButton::Left,
                    state: ButtonState::Up,
                },
                effects,
            );
            black_box(effects.len());
        }
    });
    stats
}

fn audit_wire_allocs(wire_buf: &mut [u8]) -> AllocStats {
    let ((), stats) = measure_allocations(|| {
        for i in 0..ALLOC_ITERS {
            let frame = DatagramFrame::PointerDelta {
                seq: i as u32,
                dx: 3.5,
                dy: -1.5,
            };
            let encoded = encode_frame_into(&frame, wire_buf).expect("encode");
            let decoded: DatagramFrame = decode_frame(encoded).expect("decode");
            black_box(decoded);

            let msg = ControlMessage::Key {
                code: KeyCode::KeyA,
                state: KeyState::Down,
            };
            let encoded_key = encode_frame_into(&msg, wire_buf).expect("encode key");
            let decoded_key: ControlMessage = decode_frame(encoded_key).expect("decode key");
            black_box(decoded_key);
        }
    });
    stats
}

/// Runs release-mode latency percentile and sustained throughput gates.
/// When `enforce_in_debug` is false and compiled with `debug_assertions`, marks timing checks as `SkippedDebug`.
pub fn run_timing_and_throughput_gates(
    budget: &M0Budget,
    enforce_in_debug: bool,
) -> Vec<GateCheckResult> {
    if cfg!(debug_assertions) && !enforce_in_debug {
        return vec![skipped_debug(
            "timing.release_required",
            GateCategory::LatencyP99,
            "run with `cargo perf-gate` (--release) to enforce timing & throughput gates",
        )];
    }

    let mut engine = build_standard_engine();
    let mut effects: Vec<EngineEffect> = Vec::with_capacity(16);
    let mut wire_buf = [0u8; 64];

    let local_lat = measure_local_pointer_latency(&mut engine, &mut effects);
    engine.handle_into(
        EngineInput::FocusDevice {
            target: DeviceId::new("mac"),
            now_ms: 10_000_000,
        },
        &mut effects,
    );
    let remote_lat = measure_remote_delta_latency(&mut engine, &mut effects);
    let key_lat = measure_key_latency(&mut engine, &mut effects);
    let wire_lat = measure_wire_latency(&mut wire_buf);
    let (eps, elapsed_ms) = measure_pointer_pipeline_eps(&mut engine, &mut effects, &mut wire_buf);

    vec![
        eval_upper_bound(
            "latency.local_pointer_move_p99",
            GateCategory::LatencyP99,
            local_lat.p99,
            "ns",
            budget.target_local_pointer_p99_ns,
            budget.max_local_pointer_p99_ns,
            local_lat.format_summary(),
        ),
        eval_upper_bound(
            "latency.remote_pointer_delta_p99",
            GateCategory::LatencyP99,
            remote_lat.p99,
            "ns",
            budget.target_remote_delta_p99_ns,
            budget.max_remote_delta_p99_ns,
            remote_lat.format_summary(),
        ),
        eval_upper_bound(
            "latency.local_key_translate_p99",
            GateCategory::LatencyP99,
            key_lat.p99,
            "ns",
            budget.target_key_translate_p99_ns,
            budget.max_key_translate_p99_ns,
            key_lat.format_summary(),
        ),
        eval_upper_bound(
            "latency.wire_pointer_roundtrip_p99",
            GateCategory::LatencyP99,
            wire_lat.p99,
            "ns",
            budget.target_wire_roundtrip_p99_ns,
            budget.max_wire_roundtrip_p99_ns,
            wire_lat.format_summary(),
        ),
        eval_lower_bound(
            "throughput.pointer_pipeline",
            GateCategory::Throughput,
            eps,
            "ev/s",
            budget.target_pointer_pipeline_eps,
            budget.min_pointer_pipeline_eps,
            format!("{THROUGHPUT_EVENTS} events in {elapsed_ms:.2} ms"),
        ),
    ]
}

fn measure_local_pointer_latency(
    engine: &mut DeskEngine,
    effects: &mut Vec<EngineEffect>,
) -> LatencyNs {
    measure_batched_ns(TIMING_WARMUP, TIMING_SAMPLES, TIMING_BATCH, |step| {
        engine.handle_into(
            EngineInput::LocalPointerMove {
                x_px: 1920.0 + (step % 64) as f32,
                y_px: 1080.0,
                dx_px: 1.5,
                dy_px: 0.0,
                now_ms: step as u64,
            },
            effects,
        );
        black_box(effects.len());
    })
}

fn measure_remote_delta_latency(
    engine: &mut DeskEngine,
    effects: &mut Vec<EngineEffect>,
) -> LatencyNs {
    measure_batched_ns(TIMING_WARMUP, TIMING_SAMPLES, TIMING_BATCH, |step| {
        let dx = if step % 2 == 0 { 4.0 } else { -4.0 };
        engine.handle_into(
            EngineInput::RemotePointerDelta {
                dx_px: dx,
                dy_px: 0.0,
                now_ms: 10_000_010 + step as u64,
            },
            effects,
        );
        black_box(effects.len());
    })
}

fn measure_key_latency(engine: &mut DeskEngine, effects: &mut Vec<EngineEffect>) -> LatencyNs {
    measure_batched_ns(TIMING_WARMUP, TIMING_SAMPLES, TIMING_BATCH, |step| {
        let state = if step % 2 == 0 {
            KeyState::Down
        } else {
            KeyState::Up
        };
        engine.handle_into(
            EngineInput::LocalKey {
                code: KeyCode::ControlLeft,
                state,
                now_ms: 20_000_000 + step as u64 * 5,
            },
            effects,
        );
        black_box(effects.len());
    })
}

fn measure_wire_latency(wire_buf: &mut [u8]) -> LatencyNs {
    measure_batched_ns(TIMING_WARMUP, TIMING_SAMPLES, TIMING_BATCH, |step| {
        let frame = DatagramFrame::PointerDelta {
            seq: step as u32,
            dx: 6.25,
            dy: -2.75,
        };
        let bytes = encode_frame_into(&frame, wire_buf).expect("encode");
        let decoded: DatagramFrame = decode_frame(bytes).expect("decode");
        black_box(decoded);
    })
}

fn measure_pointer_pipeline_eps(
    engine: &mut DeskEngine,
    effects: &mut Vec<EngineEffect>,
    wire_buf: &mut [u8],
) -> (u64, f64) {
    let t0 = Instant::now();
    for i in 0..THROUGHPUT_EVENTS {
        let dx = if i % 2 == 0 { 3.0 } else { -3.0 };
        engine.handle_into(
            EngineInput::RemotePointerDelta {
                dx_px: dx,
                dy_px: 0.0,
                now_ms: 30_000_000 + i,
            },
            effects,
        );
        if let Some(EngineEffect::SendDatagram { frame, .. }) = effects.first() {
            let bytes = encode_frame_into(frame, wire_buf).expect("encode");
            black_box(bytes.len());
        }
    }
    let elapsed = t0.elapsed();
    let eps = ((THROUGHPUT_EVENTS as f64) / elapsed.as_secs_f64().max(1e-9)) as u64;
    (eps, elapsed.as_secs_f64() * 1000.0)
}

#[derive(Debug, Clone, Copy)]
struct LatencyNs {
    p50: u64,
    p95: u64,
    p99: u64,
    max: u64,
}

impl LatencyNs {
    fn format_summary(self) -> String {
        format!(
            "p50={}ns p95={}ns p99={}ns max={}ns",
            self.p50, self.p95, self.p99, self.max
        )
    }
}

fn measure_batched_ns(
    warmup: usize,
    samples: usize,
    batch: usize,
    mut f: impl FnMut(usize),
) -> LatencyNs {
    for i in 0..warmup {
        f(i);
    }

    let mut per_op_ns = Vec::with_capacity(samples);
    let mut step = warmup;
    for _ in 0..samples {
        let start = Instant::now();
        for _ in 0..batch {
            f(step);
            step += 1;
        }
        let elapsed_ns = start.elapsed().as_nanos() as u64;
        per_op_ns.push(elapsed_ns / batch as u64);
    }
    per_op_ns.sort_unstable();

    let p = |num: usize, den: usize| -> u64 {
        let idx = ((per_op_ns.len() - 1) * num) / den;
        per_op_ns[idx]
    };

    LatencyNs {
        p50: p(50, 100),
        p95: p(95, 100),
        p99: p(99, 100),
        max: *per_op_ns.last().unwrap_or(&0),
    }
}

fn eval_upper_bound(
    name: &str,
    category: GateCategory,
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
        category,
        measured: GateValue::Int(measured),
        unit: unit.to_owned(),
        target: GateValue::Int(target),
        hard_gate: GateValue::Int(hard_gate),
        lower_is_better: true,
        detail: detail.into(),
        status,
    }
}

fn eval_lower_bound(
    name: &str,
    category: GateCategory,
    measured: u64,
    unit: &str,
    target: u64,
    hard_gate: u64,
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
        category,
        measured: GateValue::Int(measured),
        unit: unit.to_owned(),
        target: GateValue::Int(target),
        hard_gate: GateValue::Int(hard_gate),
        lower_is_better: false,
        detail: detail.into(),
        status,
    }
}

fn skipped_debug(name: &str, category: GateCategory, detail: &str) -> GateCheckResult {
    GateCheckResult {
        name: name.to_owned(),
        category,
        measured: GateValue::ZERO,
        unit: "-".to_owned(),
        target: GateValue::ZERO,
        hard_gate: GateValue::ZERO,
        lower_is_better: true,
        detail: detail.into(),
        status: GateStatus::SkippedDebug,
    }
}
