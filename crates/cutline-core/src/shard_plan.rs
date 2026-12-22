use crate::adapter_contract::ExecSpec;
use crate::graph_ir::TestUnit;
use crate::identifiers::RepoRelPath;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

pub const SHARD_PLAN_SCHEMA_VERSION: u32 = 2;

/// One runner shard's assigned test subset and estimated duration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ShardAssignment {
    /// 1-based shard index (`1..=total_shards`) matching GitHub Actions matrix conventions.
    pub index: usize,
    pub total_shards: usize,
    pub estimated_ms: u64,
    pub tests: Vec<TestUnit>,
    pub commands: Vec<ExecSpec>,
}

/// Balance and straggler-reduction telemetry comparing LPT packing against naive round-robin splitting.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ShardSkewMetrics {
    pub total_estimated_ms: u64,
    pub max_shard_ms: u64,
    pub median_shard_ms: u64,
    pub min_shard_ms: u64,
    pub skew_ratio: f64,
    pub naive_max_shard_ms: u64,
    pub estimated_wall_clock_saved_ms: u64,
    #[serde(default)]
    pub boot_overhead_ms: u64,
    #[serde(default)]
    pub predicted_wall_clock_ms: u64,
}

/// Self-contained JSON plan emitted by standalone `cutline shard` (with or without `cutline tia`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ShardPlan {
    pub schema_version: u32,
    pub requested_shards: String,
    pub chosen_shards: usize,
    pub total_tests: usize,
    pub timing_hits: usize,
    #[serde(default)]
    pub timing_exact_hits: usize,
    #[serde(default)]
    pub timing_interpolated_hits: usize,
    pub timing_misses: usize,
    #[serde(default)]
    pub split_boulder_files: Vec<RepoRelPath>,
    pub metrics: ShardSkewMetrics,
    pub shards: Vec<ShardAssignment>,
}
