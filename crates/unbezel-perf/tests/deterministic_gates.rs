//! Deterministic performance gates executed automatically during `cargo test --workspace`.
//!
//! Because wire sizes, struct sizes, and hot-path heap allocations are 100% deterministic
//! and independent of host CPU load, these checks run on every single test invocation
//! without flakiness.

use unbezel_perf::{
    alloc_counter::CountingAlloc,
    budget::M0Budget,
    gates::{run_wire_size_gates, run_zero_alloc_gates},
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
