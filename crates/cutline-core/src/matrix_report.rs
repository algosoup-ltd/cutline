use crate::identifiers::RepoRelPath;
use crate::scope_plan::ScopeMode;
use crate::selection_plan::{FallbackReason, SelectionMode};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

pub const MATRIX_REPORT_SCHEMA_VERSION: u32 = 2;

/// Execution mode for `cutline matrix`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum MatrixMode {
    Replay,
    Exec,
}

/// Strict measurement provenance separating static graph replay from live subprocess execution.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum TimingProvenance {
    /// 100% live subprocess execution (`cutline matrix --mode exec`): wall-clock, compute, and
    /// shard skew are directly measured on real processes.
    MeasuredLive,
    /// Static graph replay (`cutline matrix --mode replay`): reports strictly directly measured
    /// static metrics (`tests skipped`, `packages skipped`, `fallback rate`, `recall`, `warm ms`,
    /// `cache bytes`). Wall-clock, compute, speedup, and cold shard skew are strictly `null`.
    StaticOnly,
}

/// Exact subprocess invocation recorded for reproducibility and auditability.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct RecordedCommand {
    pub adapter_id: String,
    pub package_id: String,
    pub working_dir: String,
    pub program: String,
    pub args: Vec<String>,
    pub exit_code: i32,
    pub duration_ms: u64,
}

/// Outcome for one module combination (`baseline`, `scope`, `tia`, `shard`, and combinations) on one PR.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct MatrixCellResult {
    pub combo: String,
    pub selected_tests: usize,
    pub total_tests: usize,
    pub reduction_pct: f64,
    pub selection_mode: Option<SelectionMode>,
    pub scope_mode: Option<ScopeMode>,
    pub affected_packages: Option<usize>,
    pub total_packages: usize,
    pub package_reduction_pct: Option<f64>,
    pub should_run_ci: Option<bool>,
    pub fallback_reasons: Vec<FallbackReason>,
    pub analysis_ms: u64,
    pub cache_hit: bool,
    pub cache_delta_files: usize,
    pub cache_bytes: Option<u64>,
    pub coverage_hits: usize,
    pub chosen_shards: usize,
    pub split_boulder_files: Vec<RepoRelPath>,
    /// Live measured shard skew (`MeasuredLive` only; strictly `None` on `StaticOnly` replay).
    pub predicted_skew_ratio: Option<f64>,
    /// Live measured wall-clock ms (`MeasuredLive` only; strictly `None` on `StaticOnly` replay).
    pub wall_clock_ms: Option<u64>,
    /// Live measured compute ms (`MeasuredLive` only; strictly `None` on `StaticOnly` replay).
    pub compute_ms: Option<u64>,
    pub baseline_failed: bool,
    pub combo_failed: bool,
    pub recall_pct: Option<f64>,
    /// Actual subprocess invocations executed in `exec` mode (empty in `replay` mode).
    pub commands_executed: Vec<RecordedCommand>,
    /// Planned command invocations emitted by Cutline in `replay` mode (for auditability).
    #[serde(default)]
    pub planned_commands: Vec<String>,
    /// Modules dynamically activated on this PR when evaluated via `--goals` (empty for static combos).
    #[serde(default)]
    pub active_modules: Vec<String>,
    /// Single plain-English line explaining why those modules fired on this PR.
    #[serde(default)]
    pub decision_summary: Option<String>,
    /// Layer 2 per-PR decision latency in milliseconds (target `< 1 ms`).
    #[serde(default)]
    pub decision_ms: Option<u64>,
    pub error: Option<String>,
}

/// Per-PR ablation record across all evaluated combinations in `2^k`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct PrMatrixRecord {
    pub base_sha: String,
    pub head_sha: String,
    pub label: String,
    pub changed_files_count: usize,
    pub cells: BTreeMap<String, MatrixCellResult>,
}

/// Aggregated metrics for one row of the `2^k` ablation table.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct MatrixRowSummary {
    pub combo: String,
    pub prs_evaluated: usize,
    pub failing_prs_total: usize,
    pub failing_prs_caught: usize,
    pub failing_pr_recall_pct: Option<f64>,
    pub coedited_recall_pct: Option<f64>,
    pub avg_reduction_pct: f64,
    pub selected_only_reduction_pct: f64,
    pub avg_package_reduction_pct: Option<f64>,
    pub skippable_pr_rate_pct: Option<f64>,
    pub scope_fallback_rate_pct: Option<f64>,
    pub full_fallback_rate_pct: f64,
    pub package_fallback_rate_pct: f64,
    pub median_analysis_ms: u64,
    pub median_wall_clock_ms: Option<u64>,
    pub mean_wall_clock_ms: Option<u64>,
    pub median_compute_ms: Option<u64>,
    pub mean_compute_ms: Option<u64>,
    pub wall_clock_speedup_vs_baseline: Option<f64>,
    pub compute_saved_pct: Option<f64>,
    pub avg_skew_ratio: Option<f64>,
    pub boulder_splits_total: usize,
    pub cache_hit_rate_pct: f64,
    pub error_count: usize,
    pub disqualified: bool,
    pub disqualification_reason: Option<String>,
}

/// Self-contained JSON output emitted by `cutline matrix`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct MatrixReport {
    pub schema_version: u32,
    pub cutline_version: String,
    pub mode: MatrixMode,
    pub timing_provenance: TimingProvenance,
    pub repo_id: String,
    pub modules_evaluated: Vec<String>,
    pub prs: Vec<PrMatrixRecord>,
    pub summary_rows: Vec<MatrixRowSummary>,
    /// Wall-clock winner (`Some` ONLY for `MeasuredLive` exec runs; strictly `None` on `StaticOnly` replay).
    pub safe_winner: Option<String>,
    pub disqualified_combos: Vec<String>,
}

/// Renders a copy-ready Markdown ablation table suitable for `README.md` or `$GITHUB_STEP_SUMMARY`.
pub fn render_matrix_markdown(report: &MatrixReport) -> String {
    let mut out = String::new();
    let mode_label = match report.mode {
        MatrixMode::Replay => "replay (static_only)",
        MatrixMode::Exec => "exec (measured_live)",
    };
    out.push_str(&format!(
        "## Cutline Matrix Ablation — `{}` (`{mode_label}`, {} PRs)\n\n",
        report.repo_id,
        report.prs.len()
    ));

    if report.timing_provenance == TimingProvenance::StaticOnly {
        out.push_str("| Matrix Row | Recall | Test Skip | Pkg Skip | Full Fallback | Warm Analysis | Verdict |\n");
        out.push_str("|---|---:|---:|---:|---:|---:|---|\n");
        for row in &report.summary_rows {
            let recall_str = match row.coedited_recall_pct {
                Some(v) => format!("{v:.1}%"),
                None => "n/a".to_owned(),
            };
            let pkg_skip = match row.avg_package_reduction_pct {
                Some(v) => format!("{v:.1}%"),
                None => "—".to_owned(),
            };
            let verdict = if row.combo == "baseline" {
                "Reference".to_owned()
            } else if row.disqualified {
                format!(
                    "DISQUALIFIED ({})",
                    row.disqualification_reason.as_deref().unwrap_or("safety")
                )
            } else {
                "Safe (static)".to_owned()
            };
            out.push_str(&format!(
                "| `{}` | `{}` | `{:.1}%` | `{}` | `{:.1}%` | `{}ms` | {} |\n",
                row.combo,
                recall_str,
                row.avg_reduction_pct,
                pkg_skip,
                row.full_fallback_rate_pct,
                row.median_analysis_ms,
                verdict
            ));
        }
        return out;
    }

    out.push_str("| Matrix Row | Recall | Test Skip | Pkg Skip | Full Fallback | Median Wall | Speedup | Compute Saved | Avg Skew | Verdict |\n");
    out.push_str("|---|---:|---:|---:|---:|---:|---:|---:|---:|---|\n");
    for row in &report.summary_rows {
        let recall_str = match row.failing_pr_recall_pct.or(row.coedited_recall_pct) {
            Some(v) => format!("{v:.1}%"),
            None => "n/a".to_owned(),
        };
        let pkg_skip = match row.avg_package_reduction_pct {
            Some(v) => format!("{v:.1}%"),
            None => "—".to_owned(),
        };
        let wall_str = match row.median_wall_clock_ms {
            Some(ms) => format!("{:.2}s", ms as f64 / 1000.0),
            None => "—".to_owned(),
        };
        let speedup_str = match row.wall_clock_speedup_vs_baseline {
            Some(s) => format!("{s:.2}x"),
            None => "—".to_owned(),
        };
        let comp_str = match row.compute_saved_pct {
            Some(c) => format!("{c:.1}%"),
            None => "—".to_owned(),
        };
        let skew_str = match row.avg_skew_ratio {
            Some(s) => format!("{s:.2}x"),
            None => "—".to_owned(),
        };
        let verdict = if row.combo == "baseline" {
            "Reference".to_owned()
        } else if row.disqualified {
            format!(
                "DISQUALIFIED ({})",
                row.disqualification_reason.as_deref().unwrap_or("safety")
            )
        } else if report.safe_winner.as_deref() == Some(row.combo.as_str()) {
            "**Winner**".to_owned()
        } else {
            "Safe".to_owned()
        };
        out.push_str(&format!(
            "| `{}` | `{}` | `{:.1}%` | `{}` | `{:.1}%` | `{}` | `{}` | `{}` | `{}` | {} |\n",
            row.combo,
            recall_str,
            row.avg_reduction_pct,
            pkg_skip,
            row.full_fallback_rate_pct,
            wall_str,
            speedup_str,
            comp_str,
            skew_str,
            verdict
        ));
    }
    out
}
