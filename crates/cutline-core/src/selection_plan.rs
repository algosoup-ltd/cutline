use crate::adapter_contract::ExecSpec;
use crate::graph_ir::TestUnit;
use crate::identifiers::{PackageId, RepoRelPath, SymbolId, TestId};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

pub const SELECTION_PLAN_SCHEMA_VERSION: u32 = 1;

/// Execution mode chosen by `cutline tia`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum SelectionMode {
    Selected,
    PackageFallback,
    FullFallback,
}

/// Machine-readable reason explaining why Cutline widened scope fail-closed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum FallbackReason {
    GlobalConfigChanged {
        path: RepoRelPath,
    },
    LockfileChanged {
        path: RepoRelPath,
    },
    LockfileScoped {
        path: RepoRelPath,
        changed_deps: Vec<String>,
    },
    WorkflowChanged {
        path: RepoRelPath,
    },
    UnrelatedWorkflow {
        path: RepoRelPath,
    },
    MigrationChanged {
        path: RepoRelPath,
    },
    BuildScriptChanged {
        path: RepoRelPath,
    },
    RunnerConfigChanged {
        path: RepoRelPath,
    },
    UnadaptedLanguage {
        path: RepoRelPath,
    },
    UnadaptedDirectory {
        path: RepoRelPath,
    },
    ParseDegraded {
        path: RepoRelPath,
    },
    ShallowHistory {
        detail: String,
    },
    CacheCorrupted {
        detail: String,
    },
    AdapterTrigger {
        package: Option<PackageId>,
        detail: String,
    },
}

/// Shortest reverse-dependency trace explaining why one test was selected.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct BlastTrace {
    pub test_id: TestId,
    pub file: RepoRelPath,
    pub reason: String,
    pub hops: Vec<String>,
}

/// Self-contained JSON output contract emitted by `cutline tia` and consumable by downstream
/// standalone modules (`cutline shard`, `cutline filter`, GitHub Actions outputs).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct SelectionPlan {
    pub schema_version: u32,
    pub base_rev: String,
    pub head_rev: String,
    pub mode: SelectionMode,
    pub fallback_reasons: Vec<FallbackReason>,
    pub fallback_packages: Vec<PackageId>,
    pub changed_files: Vec<RepoRelPath>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub no_op_files: Vec<RepoRelPath>,
    pub changed_symbols: Vec<SymbolId>,
    pub selected_tests: Vec<TestUnit>,
    pub total_discovered_tests: usize,
    pub skipped_tests: usize,
    pub reduction_pct: f64,
    pub analysis_ms: u64,
    #[serde(default)]
    pub cache_hit: bool,
    #[serde(default)]
    pub cache_delta_files: usize,
    #[serde(default)]
    pub coverage_hits: usize,
    pub traces: Vec<BlastTrace>,
    pub commands: Vec<ExecSpec>,
}

impl SelectionPlan {
    /// Computes skipped count and percentage reduction cleanly, handling 0-test repos without NaN.
    pub fn compute_reduction(selected: usize, total: usize) -> (usize, f64) {
        if total == 0 {
            return (0, 0.0);
        }
        let clamped_selected = selected.min(total);
        let skipped = total - clamped_selected;
        let pct = (skipped as f64 / total as f64) * 100.0;
        (skipped, (pct * 10.0).round() / 10.0)
    }
}
