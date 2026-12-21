use crate::selection_plan::{SelectionMode, SelectionPlan};
use crate::shard_plan::ShardPlan;
use std::env;
use std::fs::OpenOptions;
use std::io::Write;

/// Renders a concise GitHub-Flavoured Markdown summary for `$GITHUB_STEP_SUMMARY`.
pub fn render_selection_summary(plan: &SelectionPlan) -> String {
    let mut out = String::new();
    let mode_label = match plan.mode {
        SelectionMode::Selected => "Selected Subset",
        SelectionMode::PackageFallback => "Package Fallback (Fail-Closed)",
        SelectionMode::FullFallback => "Full Suite Fallback (Fail-Closed)",
    };

    out.push_str("## Cutline TIA Summary\n\n");
    out.push_str("| Metric | Value |\n");
    out.push_str("|---|---:|\n");
    out.push_str(&format!("| Mode | `{mode_label}` |\n"));
    out.push_str(&format!(
        "| Diff Range | `{}..{}` |\n",
        plan.base_rev, plan.head_rev
    ));
    out.push_str(&format!(
        "| Changed Files | `{}` |\n",
        plan.changed_files.len()
    ));
    out.push_str(&format!(
        "| Selected / Total Tests | `{} / {}` |\n",
        plan.selected_tests.len(),
        plan.total_discovered_tests
    ));
    out.push_str(&format!(
        "| Test Reduction | `{:.1}%` (`{}` skipped) |\n",
        plan.reduction_pct, plan.skipped_tests
    ));
    out.push_str(&format!("| Analysis Time | `{} ms` |\n", plan.analysis_ms));

    if !plan.fallback_reasons.is_empty() {
        out.push_str("\n### Fail-Closed Triggers\n\n");
        for reason in &plan.fallback_reasons {
            out.push_str(&format!("- `{reason:?}`\n"));
        }
    }

    if !plan.traces.is_empty() {
        out.push_str("\n### Sample Blast-Radius Traces\n\n");
        for trace in plan.traces.iter().take(10) {
            out.push_str(&format!(
                "- `{}` — {} (`{}`)\n",
                trace.test_id,
                trace.reason,
                trace.hops.join(" -> ")
            ));
        }
    }

    out
}

/// Appends the Markdown summary to `$GITHUB_STEP_SUMMARY` when running inside GitHub Actions.
pub fn write_step_summary_if_enabled(plan: &SelectionPlan) -> std::io::Result<bool> {
    write_markdown_to_step_summary(&render_selection_summary(plan))
}

/// Renders a GitHub-Flavoured Markdown balance summary for `cutline shard`.
pub fn render_shard_summary(plan: &ShardPlan) -> String {
    let mut out = String::new();
    out.push_str("## Cutline Shard Summary\n\n");
    out.push_str("| Metric | Value |\n");
    out.push_str("|---|---:|\n");
    out.push_str(&format!(
        "| Shards (Requested -> Chosen) | `{}` -> `{}` |\n",
        plan.requested_shards, plan.chosen_shards
    ));
    out.push_str(&format!(
        "| Total Tests Packed | `{}` |\n",
        plan.total_tests
    ));
    out.push_str(&format!(
        "| Timing Cache Hits / Misses | `{} / {}` |\n",
        plan.timing_hits, plan.timing_misses
    ));
    out.push_str(&format!(
        "| Slowest / Median Shard | `{:.1}s / {:.1}s` (`{:.2}x` skew) |\n",
        plan.metrics.max_shard_ms as f64 / 1000.0,
        plan.metrics.median_shard_ms as f64 / 1000.0,
        plan.metrics.skew_ratio
    ));
    out.push_str(&format!(
        "| Naive Split Slowest Shard | `{:.1}s` (est. `{:.1}s` saved) |\n",
        plan.metrics.naive_max_shard_ms as f64 / 1000.0,
        plan.metrics.estimated_wall_clock_saved_ms as f64 / 1000.0
    ));
    out
}

pub fn write_shard_summary_if_enabled(plan: &ShardPlan) -> std::io::Result<bool> {
    write_markdown_to_step_summary(&render_shard_summary(plan))
}

fn write_markdown_to_step_summary(markdown: &str) -> std::io::Result<bool> {
    let Ok(summary_path) = env::var("GITHUB_STEP_SUMMARY") else {
        return Ok(false);
    };
    if summary_path.trim().is_empty() {
        return Ok(false);
    }
    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(summary_path)?;
    file.write_all(markdown.as_bytes())?;
    Ok(true)
}
