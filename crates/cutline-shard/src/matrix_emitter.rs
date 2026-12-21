use cutline_core::shard_plan::ShardPlan;
use serde::Serialize;

#[derive(Debug, Serialize)]
struct GhaMatrix {
    include: Vec<GhaMatrixEntry>,
}

#[derive(Debug, Serialize)]
struct GhaMatrixEntry {
    shard: usize,
    total: usize,
    tests: usize,
    estimated_ms: u64,
}

/// Renders a compact GitHub Actions `strategy.matrix` JSON object from a `ShardPlan`.
pub fn render_gha_matrix_json(plan: &ShardPlan) -> Result<String, serde_json::Error> {
    let include = plan
        .shards
        .iter()
        .map(|s| GhaMatrixEntry {
            shard: s.index,
            total: s.total_shards,
            tests: s.tests.len(),
            estimated_ms: s.estimated_ms,
        })
        .collect();
    serde_json::to_string(&GhaMatrix { include })
}
