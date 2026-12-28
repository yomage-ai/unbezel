use std::process::ExitCode;

use unbezel_perf::{
    alloc_counter::CountingAlloc,
    budget::{GateReport, GateStatus, M0Budget},
    gates::{run_timing_and_throughput_gates, run_wire_size_gates, run_zero_alloc_gates},
    m1_gates::run_m1_transport_gates,
    m2_m3_gates::run_m2_m3_gates,
    relay_gates::{run_relay_deterministic_gates, run_relay_release_gates},
    stability_gates::run_stability_and_platform_gates,
    usp_gates::{run_usp_deterministic_gates, run_usp_release_gates},
    wave2_gates::run_wave2_gates,
};

#[global_allocator]
static ALLOC: CountingAlloc = CountingAlloc;

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mode = args.first().map_or("check", String::as_str);
    let allow_debug = args.iter().any(|a| a == "--allow-debug");

    if !matches!(mode, "check" | "report" | "json") {
        eprintln!("Usage: unbezel-perf [check|report|json] [--allow-debug]");
        return ExitCode::from(2);
    }

    if mode == "check" && cfg!(debug_assertions) && !allow_debug {
        eprintln!(
            "ERROR: `unbezel-perf check` must run in --release mode (use `cargo perf-gate` or pass `--allow-debug`)."
        );
        return ExitCode::from(2);
    }

    let budget = M0Budget::default();
    let mut checks = Vec::new();
    checks.extend(run_wire_size_gates(&budget));
    checks.extend(run_zero_alloc_gates(&budget));
    checks.extend(run_timing_and_throughput_gates(&budget, allow_debug));
    checks.extend(run_m1_transport_gates(&budget, allow_debug));
    checks.extend(run_m2_m3_gates(&budget, allow_debug));
    checks.extend(run_stability_and_platform_gates(&budget, allow_debug));
    checks.extend(run_wave2_gates(&budget, allow_debug));
    checks.extend(run_usp_deterministic_gates(&budget));
    checks.extend(run_usp_release_gates(&budget, allow_debug));
    checks.extend(run_relay_deterministic_gates(&budget));
    checks.extend(run_relay_release_gates(&budget, allow_debug));

    let profile = if cfg!(debug_assertions) {
        "debug"
    } else {
        "release"
    };
    let report = GateReport::build(profile, budget, checks);

    if mode == "json" {
        let json = serde_json::to_string_pretty(&report).expect("serialize gate report");
        println!("{json}");
    } else {
        print_table(&report);
    }

    if report.passed {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

fn print_table(report: &GateReport) {
    println!(
        "=== unbezel Performance & Stability Gate Report (profile={}) ===",
        report.profile
    );
    println!(
        "{:<40} {:>12} {:>12} {:>12} {:<10} Detail",
        "Metric", "Measured", "Target", "HardGate", "Status"
    );
    println!("{}", "-".repeat(112));

    for c in &report.checks {
        let op = if c.lower_is_better { "<=" } else { ">=" };
        let measured = format!("{} {}", c.measured, c.unit);
        let target = format!("{op}{} {}", c.target, c.unit);
        let hard = format!("{op}{} {}", c.hard_gate, c.unit);
        let status = match c.status {
            GateStatus::PassTarget => "PASS*",
            GateStatus::PassHardGate => "PASS",
            GateStatus::Fail => "FAIL",
            GateStatus::SkippedDebug => "SKIP(dbg)",
            GateStatus::SkippedUnavailable => "SKIP(n/a)",
        };
        println!(
            "{:<40} {:>12} {:>12} {:>12} {:<10} {}",
            c.name, measured, target, hard, status, c.detail
        );
    }

    println!("{}", "-".repeat(112));
    println!(
        "Verdict: {} (PASS* = beats engineering target, PASS = within hard gate)",
        if report.passed { "PASSED" } else { "FAILED" }
    );
}
