//! Relative baseline comparison engine for `unbezel-perf json` reports.
//!
//! Catches silent 2x-4x regressions that still stay below loose CI hard gates, while suppressing
//! sub-unit noise on metrics that remain well within engineering targets.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::budget::{GateCheckResult, GateReport, GateStatus, GateValue};

/// Verdict for a single metric compared against a saved baseline report.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum RegressionStatus {
    Improved,
    Unchanged,
    WithinBudgetNoise,
    Regressed,
    HardGateFailed,
    Skipped,
}

/// Per-metric comparison row between `baseline` and `current`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MetricDiff {
    pub name: String,
    pub unit: String,
    pub lower_is_better: bool,
    pub baseline: GateValue,
    pub current: GateValue,
    pub target: GateValue,
    pub hard_gate: GateValue,
    /// Positive percentage means *worse* performance; negative means *better*.
    pub regression_pct: f64,
    pub status: RegressionStatus,
}

/// Complete comparison report produced by [`compare_reports`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CompareReport {
    pub max_regression_pct: f64,
    pub passed: bool,
    pub regressed_count: usize,
    pub improved_count: usize,
    pub diffs: Vec<MetricDiff>,
}

fn is_skipped(status: GateStatus) -> bool {
    matches!(
        status,
        GateStatus::SkippedDebug | GateStatus::SkippedUnavailable
    )
}

fn evaluate_metric(
    base: &GateCheckResult,
    curr: &GateCheckResult,
    max_regression_pct: f64,
) -> MetricDiff {
    if curr.status.is_failure() {
        return MetricDiff {
            name: curr.name.clone(),
            unit: curr.unit.clone(),
            lower_is_better: curr.lower_is_better,
            baseline: base.measured,
            current: curr.measured,
            target: curr.target,
            hard_gate: curr.hard_gate,
            regression_pct: f64::INFINITY,
            status: RegressionStatus::HardGateFailed,
        };
    }

    if is_skipped(base.status) || is_skipped(curr.status) {
        return MetricDiff {
            name: curr.name.clone(),
            unit: curr.unit.clone(),
            lower_is_better: curr.lower_is_better,
            baseline: base.measured,
            current: curr.measured,
            target: curr.target,
            hard_gate: curr.hard_gate,
            regression_pct: 0.0,
            status: RegressionStatus::Skipped,
        };
    }

    let b = base.measured.as_f64();
    let c = curr.measured.as_f64();
    let abs_delta = (c - b).abs();

    let (regression_pct, zero_to_nonzero_worse) = if b.abs() < 1e-12 {
        if c.abs() < 1e-12 {
            (0.0, false)
        } else if curr.lower_is_better {
            (100.0, true)
        } else {
            (-100.0, false)
        }
    } else if curr.lower_is_better {
        (((c - b) / b) * 100.0, false)
    } else {
        (((b - c) / b) * 100.0, false)
    };

    let status = if zero_to_nonzero_worse {
        RegressionStatus::Regressed
    } else if regression_pct > max_regression_pct {
        // Ignore sub-unit measurement jitter (e.g., 1 us -> 2 us) if the metric still beats its
        // strict engineering target by a wide margin.
        let tiny_abs_jitter = abs_delta <= 1.0 && curr.status == GateStatus::PassTarget;
        if tiny_abs_jitter {
            RegressionStatus::WithinBudgetNoise
        } else {
            RegressionStatus::Regressed
        }
    } else if regression_pct < -5.0 {
        RegressionStatus::Improved
    } else {
        RegressionStatus::Unchanged
    };

    MetricDiff {
        name: curr.name.clone(),
        unit: curr.unit.clone(),
        lower_is_better: curr.lower_is_better,
        baseline: base.measured,
        current: curr.measured,
        target: curr.target,
        hard_gate: curr.hard_gate,
        regression_pct,
        status,
    }
}

/// Compares `current` against `baseline`, flagging any metric whose performance degraded by more
/// than `max_regression_pct` (or failed its hard gate).
pub fn compare_reports(
    baseline: &GateReport,
    current: &GateReport,
    max_regression_pct: f64,
) -> CompareReport {
    let base_map: BTreeMap<&str, &GateCheckResult> = baseline
        .checks
        .iter()
        .map(|c| (c.name.as_str(), c))
        .collect();

    let mut diffs = Vec::new();
    for curr in &current.checks {
        if let Some(base) = base_map.get(curr.name.as_str()) {
            diffs.push(evaluate_metric(base, curr, max_regression_pct));
        } else if curr.status.is_failure() {
            diffs.push(MetricDiff {
                name: curr.name.clone(),
                unit: curr.unit.clone(),
                lower_is_better: curr.lower_is_better,
                baseline: curr.measured,
                current: curr.measured,
                target: curr.target,
                hard_gate: curr.hard_gate,
                regression_pct: f64::INFINITY,
                status: RegressionStatus::HardGateFailed,
            });
        }
    }

    let regressed_count = diffs
        .iter()
        .filter(|d| {
            matches!(
                d.status,
                RegressionStatus::Regressed | RegressionStatus::HardGateFailed
            )
        })
        .count();
    let improved_count = diffs
        .iter()
        .filter(|d| d.status == RegressionStatus::Improved)
        .count();

    CompareReport {
        max_regression_pct,
        passed: regressed_count == 0 && current.passed,
        regressed_count,
        improved_count,
        diffs,
    }
}

/// Formats a GitHub-flavored Markdown summary suitable for `$GITHUB_STEP_SUMMARY`.
pub fn format_markdown(report: &CompareReport) -> String {
    use std::fmt::Write as _;

    let mut out = String::new();
    let verdict = if report.passed { "PASSED" } else { "REGRESSION DETECTED" };
    let _ = writeln!(
        out,
        "## Unbezel Performance Baseline Comparison ({verdict})\n"
    );
    let _ = writeln!(
        out,
        "Threshold: max `{:.1}%` relative regression · Regressed: `{}` · Improved: `{}`\n",
        report.max_regression_pct, report.regressed_count, report.improved_count
    );
    out.push_str("| Metric | Baseline | Current | Delta | Target | Status |\n");
    out.push_str("| :--- | :---: | :---: | :---: | :---: | :---: |\n");

    for d in &report.diffs {
        let label = match d.status {
            RegressionStatus::Improved => "IMPROVED",
            RegressionStatus::Unchanged => "OK",
            RegressionStatus::WithinBudgetNoise => "OK (noise)",
            RegressionStatus::Regressed => "REGRESSED",
            RegressionStatus::HardGateFailed => "FAIL (hard gate)",
            RegressionStatus::Skipped => "SKIP",
        };
        let delta = if d.regression_pct.is_infinite() {
            "FAIL".to_owned()
        } else {
            format!("{:+.1}%", d.regression_pct)
        };
        let _ = writeln!(
            out,
            "| `{}` | {} {} | {} {} | {} | {} {} | **{}** |",
            d.name, d.baseline, d.unit, d.current, d.unit, delta, d.target, d.unit, label
        );
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::budget::{GateCategory, M0Budget};

    fn sample_check(
        name: &str,
        measured: GateValue,
        target: GateValue,
        hard_gate: GateValue,
        lower_is_better: bool,
        status: GateStatus,
    ) -> GateCheckResult {
        GateCheckResult {
            name: name.to_owned(),
            category: GateCategory::LatencyP99,
            measured,
            unit: "us".to_owned(),
            target,
            hard_gate,
            lower_is_better,
            detail: String::new(),
            status,
        }
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn compare_detects_latency_throughput_and_zero_alloc_regressions() {
        let budget = M0Budget::default();
        let baseline = GateReport::build(
            "release",
            budget,
            vec![
                sample_check(
                    "lat.hot",
                    GateValue::Float(100.0),
                    GateValue::Float(200.0),
                    GateValue::Float(1000.0),
                    true,
                    GateStatus::PassTarget,
                ),
                sample_check(
                    "tput.hot",
                    GateValue::Float(2.0),
                    GateValue::Float(1.5),
                    GateValue::Float(0.8),
                    false,
                    GateStatus::PassTarget,
                ),
                sample_check(
                    "alloc.hot",
                    GateValue::Int(0),
                    GateValue::Int(0),
                    GateValue::Int(0),
                    true,
                    GateStatus::PassTarget,
                ),
                sample_check(
                    "hw.skipped",
                    GateValue::Int(0),
                    GateValue::Int(10),
                    GateValue::Int(20),
                    true,
                    GateStatus::SkippedUnavailable,
                ),
            ],
        );

        // 1. Clean run with slight improvement passes.
        let clean = GateReport::build(
            "release",
            budget,
            vec![
                sample_check(
                    "lat.hot",
                    GateValue::Float(90.0),
                    GateValue::Float(200.0),
                    GateValue::Float(1000.0),
                    true,
                    GateStatus::PassTarget,
                ),
                sample_check(
                    "tput.hot",
                    GateValue::Float(2.2),
                    GateValue::Float(1.5),
                    GateValue::Float(0.8),
                    false,
                    GateStatus::PassTarget,
                ),
                sample_check(
                    "alloc.hot",
                    GateValue::Int(0),
                    GateValue::Int(0),
                    GateValue::Int(0),
                    true,
                    GateStatus::PassTarget,
                ),
                sample_check(
                    "hw.skipped",
                    GateValue::Int(0),
                    GateValue::Int(10),
                    GateValue::Int(20),
                    true,
                    GateStatus::SkippedUnavailable,
                ),
            ],
        );
        let ok_cmp = compare_reports(&baseline, &clean, 15.0);
        assert!(ok_cmp.passed);
        assert_eq!(ok_cmp.regressed_count, 0);
        assert_eq!(ok_cmp.improved_count, 2);

        // 2. Silent 50% latency regression (still well below 1000us hard gate!) must be caught.
        let regressed = GateReport::build(
            "release",
            budget,
            vec![
                sample_check(
                    "lat.hot",
                    GateValue::Float(150.0),
                    GateValue::Float(200.0),
                    GateValue::Float(1000.0),
                    true,
                    GateStatus::PassTarget,
                ),
                sample_check(
                    "tput.hot",
                    GateValue::Float(1.4),
                    GateValue::Float(1.5),
                    GateValue::Float(0.8),
                    false,
                    GateStatus::PassHardGate,
                ),
                sample_check(
                    "alloc.hot",
                    GateValue::Int(1),
                    GateValue::Int(0),
                    GateValue::Int(1),
                    true,
                    GateStatus::PassHardGate,
                ),
            ],
        );
        let bad_cmp = compare_reports(&baseline, &regressed, 15.0);
        assert!(!bad_cmp.passed);
        assert_eq!(bad_cmp.regressed_count, 3);
        let md = format_markdown(&bad_cmp);
        assert!(md.contains("REGRESSION DETECTED"));
        assert!(md.contains("`lat.hot`"));
    }
}
