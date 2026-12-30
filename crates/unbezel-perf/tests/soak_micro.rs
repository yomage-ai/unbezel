//! Keep this workload in its own test process. RSS, open handles and thread
//! counts include every other test running in the same process.

use unbezel_perf::soak::{SoakConfig, SoakMode, run_soak_gate};

#[test]
fn brief_soak_gate_runs_cleanly_without_rss_or_fd_leaks() {
    let report = run_soak_gate(SoakConfig {
        mode: SoakMode::Micro,
        duration_secs: 1,
        max_rss_growth_kib: 64 * 1024,
        max_fd_growth: 8,
        max_thread_growth: 8,
    });
    assert!(report.passed, "brief micro soak failed: {}", report.detail);
    assert!(
        report.iterations >= 10,
        "too few soak iterations: {}",
        report.iterations
    );
}
