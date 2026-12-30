use std::{fs, path::PathBuf, process::ExitCode};

use unbezel_perf::{
    alloc_counter::CountingAlloc,
    budget::{GateReport, GateStatus, M0Budget},
    compare::{
        CompareReport, RegressionStatus, compare_reports, compare_reports_with_anchor,
        format_dual_markdown, format_markdown,
    },
    gates::{run_timing_and_throughput_gates, run_wire_size_gates, run_zero_alloc_gates},
    m1_gates::run_m1_transport_gates,
    m2_m3_gates::run_m2_m3_gates,
    mobile_gates::{run_mobile_deterministic_gates, run_mobile_release_gates},
    relay_gates::{run_relay_deterministic_gates, run_relay_release_gates},
    soak::{SoakConfig, SoakMode, run_soak_gate},
    stability_gates::run_stability_and_platform_gates,
    usp_gates::{run_usp_deterministic_gates, run_usp_release_gates},
    wave2_gates::run_wave2_gates,
};

#[global_allocator]
static ALLOC: CountingAlloc = CountingAlloc;

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mode = args.first().map_or("check", String::as_str);

    match mode {
        "check" | "report" | "json" => run_gate_mode(mode, &args[1..]),
        "compare" => run_compare_mode(&args[1..]),
        "soak" => run_soak_mode(&args[1..]),
        _ => {
            eprintln!(
                "Usage:\n  unbezel-perf [check|report|json] [--allow-debug]\n  unbezel-perf compare <baseline.json> <current.json> [--max-regression-pct 15] [--anchor <anchor.json>] [--max-anchor-regression-pct 30] [--markdown <path>]\n  unbezel-perf soak [--mode micro|runtime|all] [--duration-secs 30] [--max-rss-growth-kib 32768] [--max-fd-growth 8] [--max-thread-growth 8] [--json]"
            );
            ExitCode::from(2)
        }
    }
}

fn run_gate_mode(mode: &str, rest: &[String]) -> ExitCode {
    let allow_debug = rest.iter().any(|a| a == "--allow-debug");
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
    checks.extend(run_mobile_deterministic_gates(&budget));
    checks.extend(run_mobile_release_gates(&budget, allow_debug));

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

#[allow(clippy::too_many_lines)]
fn run_compare_mode(args: &[String]) -> ExitCode {
    if args.len() < 2 {
        eprintln!(
            "Usage: unbezel-perf compare <baseline.json> <current.json> [--max-regression-pct 15] [--markdown <path>]"
        );
        return ExitCode::from(2);
    }
    let baseline_path = PathBuf::from(&args[0]);
    let current_path = PathBuf::from(&args[1]);
    let mut max_regression_pct = 15.0_f64;
    let mut anchor_path: Option<PathBuf> = None;
    let mut max_anchor_regression_pct = 30.0_f64;
    let mut markdown_out: Option<PathBuf> = None;

    let mut i = 2usize;
    while i < args.len() {
        match args[i].as_str() {
            "--max-regression-pct" if i + 1 < args.len() => {
                let Ok(v) = args[i + 1].parse::<f64>() else {
                    eprintln!("Invalid --max-regression-pct: {}", args[i + 1]);
                    return ExitCode::from(2);
                };
                max_regression_pct = v;
                i += 2;
            }
            "--anchor" if i + 1 < args.len() => {
                anchor_path = Some(PathBuf::from(&args[i + 1]));
                i += 2;
            }
            "--max-anchor-regression-pct" if i + 1 < args.len() => {
                let Ok(v) = args[i + 1].parse::<f64>() else {
                    eprintln!("Invalid --max-anchor-regression-pct: {}", args[i + 1]);
                    return ExitCode::from(2);
                };
                max_anchor_regression_pct = v;
                i += 2;
            }
            "--markdown" if i + 1 < args.len() => {
                markdown_out = Some(PathBuf::from(&args[i + 1]));
                i += 2;
            }
            other => {
                eprintln!("Unknown compare flag: {other}");
                return ExitCode::from(2);
            }
        }
    }

    let Ok(base_raw) = fs::read_to_string(&baseline_path) else {
        eprintln!("Failed to read baseline JSON: {}", baseline_path.display());
        return ExitCode::from(2);
    };
    let Ok(curr_raw) = fs::read_to_string(&current_path) else {
        eprintln!("Failed to read current JSON: {}", current_path.display());
        return ExitCode::from(2);
    };
    let Ok(baseline) = serde_json::from_str::<GateReport>(&base_raw) else {
        eprintln!("Invalid baseline GateReport JSON: {}", baseline_path.display());
        return ExitCode::from(2);
    };
    let Ok(current) = serde_json::from_str::<GateReport>(&curr_raw) else {
        eprintln!("Invalid current GateReport JSON: {}", current_path.display());
        return ExitCode::from(2);
    };

    if let Some(ref ap) = anchor_path {
        let Ok(anchor_raw) = fs::read_to_string(ap) else {
            eprintln!("Failed to read anchor JSON: {}", ap.display());
            return ExitCode::from(2);
        };
        let Ok(anchor) = serde_json::from_str::<GateReport>(&anchor_raw) else {
            eprintln!("Invalid anchor GateReport JSON: {}", ap.display());
            return ExitCode::from(2);
        };
        let dual = compare_reports_with_anchor(
            &baseline,
            &anchor,
            &current,
            max_regression_pct,
            max_anchor_regression_pct,
        );
        print_compare_table(&dual.rolling);
        println!();
        println!("--- Fixed Release Anchor Check ---");
        print_compare_table(&dual.anchor);
        if let Some(md_path) = markdown_out {
            let md = format_dual_markdown(&dual);
            if let Err(e) = fs::write(&md_path, md) {
                eprintln!(
                    "Failed to write markdown summary {}: {e}",
                    md_path.display()
                );
                return ExitCode::FAILURE;
            }
        }
        return if dual.passed {
            ExitCode::SUCCESS
        } else {
            ExitCode::FAILURE
        };
    }

    let cmp = compare_reports(&baseline, &current, max_regression_pct);
    print_compare_table(&cmp);

    if let Some(md_path) = markdown_out {
        let md = format_markdown(&cmp);
        if let Err(e) = fs::write(&md_path, md) {
            eprintln!("Failed to write markdown summary {}: {e}", md_path.display());
            return ExitCode::FAILURE;
        }
    }

    if cmp.passed {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

fn run_soak_mode(args: &[String]) -> ExitCode {
    let mut cfg = SoakConfig::default();
    let mut as_json = false;
    let mut i = 0usize;
    while i < args.len() {
        match args[i].as_str() {
            "--mode" if i + 1 < args.len() => {
                let Some(mode) = SoakMode::parse(&args[i + 1]) else {
                    eprintln!(
                        "Invalid --mode (expected micro|runtime|all): {}",
                        args[i + 1]
                    );
                    return ExitCode::from(2);
                };
                cfg.mode = mode;
                i += 2;
            }
            "--duration-secs" if i + 1 < args.len() => {
                let Ok(v) = args[i + 1].parse::<u64>() else {
                    eprintln!("Invalid --duration-secs: {}", args[i + 1]);
                    return ExitCode::from(2);
                };
                cfg.duration_secs = v;
                i += 2;
            }
            "--max-rss-growth-kib" if i + 1 < args.len() => {
                let Ok(v) = args[i + 1].parse::<u64>() else {
                    eprintln!("Invalid --max-rss-growth-kib: {}", args[i + 1]);
                    return ExitCode::from(2);
                };
                cfg.max_rss_growth_kib = v;
                i += 2;
            }
            "--max-fd-growth" if i + 1 < args.len() => {
                let Ok(v) = args[i + 1].parse::<u64>() else {
                    eprintln!("Invalid --max-fd-growth: {}", args[i + 1]);
                    return ExitCode::from(2);
                };
                cfg.max_fd_growth = v;
                i += 2;
            }
            "--max-thread-growth" if i + 1 < args.len() => {
                let Ok(v) = args[i + 1].parse::<u64>() else {
                    eprintln!("Invalid --max-thread-growth: {}", args[i + 1]);
                    return ExitCode::from(2);
                };
                cfg.max_thread_growth = v;
                i += 2;
            }
            "--json" => {
                as_json = true;
                i += 1;
            }
            other => {
                eprintln!("Unknown soak flag: {other}");
                return ExitCode::from(2);
            }
        }
    }

    let report = run_soak_gate(cfg);
    if as_json {
        println!(
            "{}",
            serde_json::to_string_pretty(&report).expect("serialize SoakReport")
        );
    } else {
        println!("=== unbezel Soak & Resource-Leak Gate ===");
        println!("  {}", report.detail);
        println!(
            "  Verdict: {}",
            if report.passed { "PASSED" } else { "FAILED" }
        );
    }

    if report.passed {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

fn print_compare_table(report: &CompareReport) {
    println!(
        "=== unbezel Baseline Comparison (max_regression={:.1}%) ===",
        report.max_regression_pct
    );
    println!(
        "{:<42} {:>14} {:>14} {:>10} {:<14}",
        "Metric", "Baseline", "Current", "Delta", "Status"
    );
    println!("{}", "-".repeat(100));
    for d in &report.diffs {
        let base_s = format!("{} {}", d.baseline, d.unit);
        let curr_s = format!("{} {}", d.current, d.unit);
        let delta_s = if d.regression_pct.is_infinite() {
            "FAIL".to_owned()
        } else {
            format!("{:+.1}%", d.regression_pct)
        };
        let st = match d.status {
            RegressionStatus::Improved => "IMPROVED",
            RegressionStatus::Unchanged => "OK",
            RegressionStatus::WithinBudgetNoise => "OK(noise)",
            RegressionStatus::Regressed => "REGRESSED",
            RegressionStatus::HardGateFailed => "FAIL(hard)",
            RegressionStatus::Skipped => "SKIP",
        };
        println!("{:<42} {:>14} {:>14} {:>10} {:<14}", d.name, base_s, curr_s, delta_s, st);
    }
    println!("{}", "-".repeat(100));
    println!(
        "Verdict: {} (regressed={}, improved={})",
        if report.passed { "PASSED" } else { "FAILED" },
        report.regressed_count,
        report.improved_count
    );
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
