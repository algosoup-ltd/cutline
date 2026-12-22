use crate::identifiers::RepoRelPath;
use crate::selection_plan::{FallbackReason, SelectionMode};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

pub const MATRIX_REPORT_SCHEMA_VERSION: u32 = 1;

/// Execution mode for `cutline matrix`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum MatrixMode {
    Replay,
    Exec,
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

/// Outcome for one module combination (`baseline`, `tia`, `shard`, `tia+shard`) on one PR.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct MatrixCellResult {
    pub combo: String,
    pub selected_tests: usize,
    pub total_tests: usize,
    pub reduction_pct: f64,
    pub selection_mode: Option<SelectionMode>,
    pub fallback_reasons: Vec<FallbackReason>,
    pub analysis_ms: u64,
    pub cache_hit: bool,
    pub cache_delta_files: usize,
    pub cache_bytes: Option<u64>,
    pub coverage_hits: usize,
    pub chosen_shards: usize,
    pub split_boulder_files: Vec<RepoRelPath>,
    pub predicted_skew_ratio: f64,
    pub wall_clock_ms: u64,
    pub compute_ms: u64,
    pub baseline_failed: bool,
    pub combo_failed: bool,
    pub recall_pct: Option<f64>,
    /// Actual subprocess invocations executed in `exec` mode (empty in `replay` mode).
    pub commands_executed: Vec<RecordedCommand>,
    /// Planned command invocations emitted by Cutline in `replay` mode (for auditability).
    #[serde(default)]
    pub planned_commands: Vec<String>,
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
    pub full_fallback_rate_pct: f64,
    pub package_fallback_rate_pct: f64,
    pub median_analysis_ms: u64,
    pub median_wall_clock_ms: u64,
    #[serde(default)]
    pub mean_wall_clock_ms: u64,
    pub median_compute_ms: u64,
    #[serde(default)]
    pub mean_compute_ms: u64,
    pub wall_clock_speedup_vs_baseline: f64,
    pub compute_saved_pct: f64,
    pub avg_skew_ratio: f64,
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
    pub repo_id: String,
    pub modules_evaluated: Vec<String>,
    pub baseline_wall_seconds: Option<f64>,
    pub prs: Vec<PrMatrixRecord>,
    pub summary_rows: Vec<MatrixRowSummary>,
    pub safe_winner: Option<String>,
    pub disqualified_combos: Vec<String>,
}

/// Renders a copy-ready Markdown ablation table suitable for `README.md` or `$GITHUB_STEP_SUMMARY`.
pub fn render_matrix_markdown(report: &MatrixReport) -> String {
    let mut out = String::new();
    let mode_label = match report.mode {
        MatrixMode::Replay => "replay",
        MatrixMode::Exec => "exec",
    };
    out.push_str(&format!(
        "## Cutline Matrix Ablation — `{}` (`{mode_label}`, {} PRs)\n\n",
        report.repo_id,
        report.prs.len()
    ));
    out.push_str("| Matrix Row | Recall | Avg Reduction | Full Fallback | Median Wall | Speedup | Compute Saved | Avg Skew | Verdict |\n");
    out.push_str("|---|---:|---:|---:|---:|---:|---:|---:|---|\n");
    for row in &report.summary_rows {
        let recall_str = match row.failing_pr_recall_pct.or(row.coedited_recall_pct) {
            Some(v) => format!("{v:.1}%"),
            None => "n/a".to_owned(),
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
            "| `{}` | `{}` | `{:.1}%` | `{:.1}%` | `{:.2}s` | `{:.2}x` | `{:.1}%` | `{:.2}x` | {} |\n",
            row.combo,
            recall_str,
            row.avg_reduction_pct,
            row.full_fallback_rate_pct,
            row.median_wall_clock_ms as f64 / 1000.0,
            row.wall_clock_speedup_vs_baseline,
            row.compute_saved_pct,
            row.avg_skew_ratio,
            verdict
        ));
    }
    out
}
