//! Deterministic performance gates executed automatically during `cargo test --workspace`.
//!
//! Because wire sizes, struct sizes, and hot-path heap allocations are 100% deterministic
//! and independent of host CPU load, these checks run on every single test invocation
//! without flakiness.

use std::hint::black_box;

use unbezel_perf::{
    alloc_counter::{CountingAlloc, measure_allocations},
    budget::{GateCategory, GateCheckResult, GateReport, GateStatus, GateValue, M0Budget},
    gates::{run_wire_size_gates, run_zero_alloc_gates},
    mobile_gates::run_mobile_deterministic_gates,
    relay_gates::run_relay_deterministic_gates,
    usp_gates::run_usp_deterministic_gates,
};

#[global_allocator]
static ALLOC: CountingAlloc = CountingAlloc;

#[test]
fn m0_deterministic_wire_and_struct_size_gates() {
    let budget = M0Budget::default();
    let results = run_wire_size_gates(&budget);
    for r in results {
        assert!(
            !r.status.is_failure(),
            "wire/memory budget failed for `{}`: measured={} {} (hard gate <= {} {}, detail: {})",
            r.name,
            r.measured,
            r.unit,
            r.hard_gate,
            r.unit,
            r.detail
        );
    }
}

#[test]
fn m0_deterministic_zero_allocation_hot_path_gates() {
    let budget = M0Budget::default();
    let results = run_zero_alloc_gates(&budget);
    for r in results {
        assert!(
            !r.status.is_failure(),
            "zero-allocation hot path regression in `{}`: measured={} allocs (hard gate <= {}, detail: {})",
            r.name,
            r.measured,
            r.hard_gate,
            r.detail
        );
    }
}

#[test]
fn counting_alloc_positive_canary_detects_heap_allocations() {
    let (buf, stats) = measure_allocations(|| {
        let mut v = Vec::<u8>::with_capacity(black_box(128));
        v.push(black_box(0xA5));
        black_box(v)
    });
    assert_eq!(buf.len(), 1);
    assert!(
        stats.alloc_count >= 1 && stats.alloc_bytes >= 128,
        "CountingAlloc positive canary failed to detect real heap allocation: {stats:?}"
    );
}

#[test]
fn usp_deterministic_wire_and_zero_allocation_gates() {
    let budget = M0Budget::default();
    let results = run_usp_deterministic_gates(&budget);
    for required in [
        "usp.header_wire_bytes",
        "usp.zero_alloc_hot_path",
        "usp.autohybrid_settle_lossless_px_err",
        "usp.cursor_move_wire_bytes",
        "usp.hybrid_tab_switch_cache_hit_pct",
    ] {
        assert!(
            results.iter().any(|r| r.name == required),
            "missing {required} deterministic gate"
        );
    }
    for r in results {
        assert!(
            !r.status.is_failure(),
            "USP deterministic gate failed for `{}`: measured={} {} (hard gate <= {} {}, detail: {})",
            r.name,
            r.measured,
            r.unit,
            r.hard_gate,
            r.unit,
            r.detail
        );
    }
}

#[cfg(debug_assertions)]
#[test]
fn usp_release_gates_skip_gracefully_in_debug_profile() {
    let budget = M0Budget::default();
    let results = unbezel_perf::usp_gates::run_usp_release_gates(&budget, false);
    assert_eq!(results.len(), 1);
    assert_eq!(results[0].status, GateStatus::SkippedDebug);
}

#[test]
fn relay_deterministic_wire_memory_and_zero_allocation_gates() {
    let budget = M0Budget::default();
    let results = run_relay_deterministic_gates(&budget);
    for required in [
        "relay.wire_overhead_bytes",
        "relay.route_struct_bytes",
        "relay.zero_alloc_hot_path",
        "relay.full_table_bytes_per_grant",
    ] {
        assert!(
            results.iter().any(|r| r.name == required),
            "missing {required} deterministic gate"
        );
    }
    for r in results {
        assert!(
            !r.status.is_failure(),
            "Relay deterministic gate failed for `{}`: measured={} {} (hard gate <= {} {}, detail: {})",
            r.name,
            r.measured,
            r.unit,
            r.hard_gate,
            r.unit,
            r.detail
        );
    }
}

#[cfg(debug_assertions)]
#[test]
fn relay_release_gates_skip_gracefully_in_debug_profile() {
    let budget = M0Budget::default();
    let results = unbezel_perf::relay_gates::run_relay_release_gates(&budget, false);
    assert_eq!(results.len(), 1);
    assert_eq!(results[0].status, GateStatus::SkippedDebug);
}

#[test]
fn gate_report_json_roundtrip_preserves_int_and_float_values() {
    let budget = M0Budget::default();
    let mut checks = run_usp_deterministic_gates(&budget);
    checks.extend(run_relay_deterministic_gates(&budget));
    checks.push(GateCheckResult {
        name: "relay.router_forward_1200b_mpps".to_owned(),
        category: GateCategory::Relay,
        measured: GateValue::Float(2.21),
        unit: "Mpps".to_owned(),
        target: GateValue::Float(2.1),
        hard_gate: GateValue::Float(1.4),
        lower_is_better: false,
        detail: "synthetic relay json roundtrip sample".to_owned(),
        status: GateStatus::PassTarget,
    });
    checks.push(GateCheckResult {
        name: "usp.fec_cauchy_k16_m4_gbps".to_owned(),
        category: GateCategory::StreamUsp,
        measured: GateValue::Float(3.46),
        unit: "GB/s".to_owned(),
        target: GateValue::Float(2.0),
        hard_gate: GateValue::Float(0.8),
        lower_is_better: false,
        detail: "synthetic json roundtrip sample".to_owned(),
        status: GateStatus::PassTarget,
    });
    let report = GateReport::build("test", budget, checks);
    let expected_len = report.checks.len();
    let json = serde_json::to_string(&report).expect("serialize GateReport");
    let decoded: GateReport = serde_json::from_str(&json).expect("deserialize GateReport");
    assert!(decoded.passed);
    assert_eq!(decoded.checks.len(), expected_len);
    assert_eq!(decoded.checks[0].measured, GateValue::Int(16));
    let last = decoded.checks.last().expect("pushed float gate");
    assert_eq!(last.measured, GateValue::Float(3.46));
    assert_eq!(last.hard_gate, GateValue::Float(0.8));
}

#[test]
fn mobile_deterministic_snapshot_size_and_zero_alloc_hot_path_gates() {
    let budget = M0Budget::default();
    let results = run_mobile_deterministic_gates(&budget);
    for required in ["mobile.snapshot_json_bytes", "mobile.zero_alloc_hot_path"] {
        assert!(
            results.iter().any(|r| r.name == required),
            "missing {required} deterministic gate"
        );
    }
    for r in results {
        assert!(
            !r.status.is_failure(),
            "Mobile deterministic gate failed for `{}`: measured={} {} (hard gate <= {} {}, detail: {})",
            r.name,
            r.measured,
            r.unit,
            r.hard_gate,
            r.unit,
            r.detail
        );
    }
}

#[cfg(debug_assertions)]
#[test]
fn mobile_release_gates_skip_gracefully_in_debug_profile() {
    let budget = M0Budget::default();
    let results = unbezel_perf::mobile_gates::run_mobile_release_gates(&budget, false);
    assert_eq!(results.len(), 5);
    assert!(results.iter().all(|r| r.status == GateStatus::SkippedDebug));
}

#[cfg(not(debug_assertions))]
#[test]
fn mobile_release_gates_pass_in_release_profile() {
    let budget = M0Budget::default();
    let results = unbezel_perf::mobile_gates::run_mobile_release_gates(&budget, false);
    for required in [
        "mobile.projection_update_p99_us",
        "mobile.viewport_cursor_120hz_p99_us",
        "mobile.dirty_present_1080p_p50_us",
        "mobile.audio_spsc_48khz_msps",
        "mobile.gesture_120hz_p99_us",
    ] {
        assert!(
            results.iter().any(|r| r.name == required),
            "missing {required} release gate"
        );
    }
    for r in results {
        assert!(
            !r.status.is_failure(),
            "Mobile release gate failed for `{}`: measured={} {} (hard gate {} {}, detail: {})",
            r.name,
            r.measured,
            r.unit,
            r.hard_gate,
            r.unit,
            r.detail
        );
    }
}
