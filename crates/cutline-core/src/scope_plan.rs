use crate::adapter_contract::ExecSpec;
use crate::identifiers::{PackageId, RepoRelPath};
use crate::selection_plan::FallbackReason;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

pub const SCOPE_PLAN_SCHEMA_VERSION: u32 = 1;

/// Execution mode chosen by `cutline scope`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ScopeMode {
    Scoped,
    FullFallback,
}

/// Target check class requested from `cutline scope`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ScopeTarget {
    All,
    Build,
    Lint,
    Typecheck,
}

impl ScopeTarget {
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "all" => Some(Self::All),
            "build" => Some(Self::Build),
            "lint" => Some(Self::Lint),
            "typecheck" | "types" => Some(Self::Typecheck),
            _ => None,
        }
    }

    pub fn includes_build(self) -> bool {
        matches!(self, Self::All | Self::Build)
    }

    pub fn includes_lint(self) -> bool {
        matches!(self, Self::All | Self::Lint)
    }

    pub fn includes_typecheck(self) -> bool {
        matches!(self, Self::All | Self::Typecheck)
    }
}

/// Self-contained JSON output contract emitted by standalone `cutline scope`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ScopePlan {
    pub schema_version: u32,
    pub base_rev: String,
    pub head_rev: String,
    pub mode: ScopeMode,
    pub fallback_reasons: Vec<FallbackReason>,
    /// False when zero runtime/code/active-workflow files were affected (enables CI job gating).
    pub should_run_ci: bool,
    /// Transitively affected workspace packages (via compile+runtime graph and manifest deps).
    pub affected_packages: Vec<PackageId>,
    pub total_packages: usize,
    pub skipped_packages: usize,
    pub package_reduction_pct: f64,
    /// Directly modified adapted code files (ideal for file-local linters and formatters).
    pub changed_files: Vec<RepoRelPath>,
    /// Transitively affected adapted code files (ideal for typecheckers and cross-file lint).
    pub affected_files: Vec<RepoRelPath>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub no_op_files: Vec<RepoRelPath>,
    pub analysis_ms: u64,
    #[serde(default)]
    pub cache_hit: bool,
    #[serde(default)]
    pub cache_delta_files: usize,
    pub build_commands: Vec<ExecSpec>,
    pub lint_commands: Vec<ExecSpec>,
    pub typecheck_commands: Vec<ExecSpec>,
}

impl ScopePlan {
    /// Computes skipped package count and percentage reduction cleanly, handling 0-package repos without NaN.
    pub fn compute_reduction(affected: usize, total: usize) -> (usize, f64) {
        if total == 0 {
            return (0, 0.0);
        }
        let clamped = affected.min(total);
        let skipped = total - clamped;
        let pct = (skipped as f64 / total as f64) * 100.0;
        (skipped, (pct * 10.0).round() / 10.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compute_reduction_handles_zero_and_partial_packages() {
        assert_eq!(ScopePlan::compute_reduction(0, 0), (0, 0.0));
        assert_eq!(ScopePlan::compute_reduction(1, 4), (3, 75.0));
        assert_eq!(ScopePlan::compute_reduction(4, 4), (0, 0.0));
        assert_eq!(ScopePlan::compute_reduction(0, 4), (4, 100.0));
    }
}
