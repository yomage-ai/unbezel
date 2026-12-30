//! Keep this workload in its own test process. RSS, open handles and thread
//! counts include every other test running in the same process.

use unbezel_perf::soak::{SoakConfig, SoakMode, run_soak_gate};

#[test]
fn brief_runtime_io_soak_runs_cleanly_without_fd_or_thread_leaks() {
    let report = run_soak_gate(SoakConfig {
        mode: SoakMode::Runtime,
        duration_secs: 1,
        max_rss_growth_kib: 64 * 1024,
        max_fd_growth: 16,
        max_thread_growth: 8,
    });
    assert!(
        report.passed,
        "brief runtime IO soak failed: {}",
        report.detail
    );
    assert!(
        report.iterations >= 1,
        "expected at least 1 runtime soak cycle"
    );
}
