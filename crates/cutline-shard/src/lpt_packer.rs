use crate::timing_store::TimingStore;
use cutline_core::graph_ir::TestUnit;
use cutline_core::shard_plan::{
    SHARD_PLAN_SCHEMA_VERSION, ShardAssignment, ShardPlan, ShardSkewMetrics,
};
use std::collections::BTreeMap;

/// Controls fixed shard count (`--shards 4`) vs dynamic duration-driven sizing (`--shards auto`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShardSizing {
    Fixed(usize),
    Auto {
        target_seconds: u64,
        min_shards: usize,
        max_shards: usize,
    },
}

impl ShardSizing {
    pub fn label(&self) -> String {
        match self {
            Self::Fixed(n) => n.to_string(),
            Self::Auto {
                target_seconds,
                max_shards,
                ..
            } => format!("auto(target={target_seconds}s,max={max_shards})"),
        }
    }
}

struct PackUnit {
    key: String,
    estimated_ms: u64,
    tests: Vec<TestUnit>,
}

/// Deterministically packs `tests` across `K` shards using Longest Processing Time first (LPT)
/// bin-packing over historical EWMA durations.
///
/// Grouping policy: packs by `(adapter, package, file)` when there are at least as many distinct
/// files as shards so file-scoped runners (Vitest/pytest/Go) pay setup cost once per file; drops
/// to per-test granularity automatically when fewer files than shards exist so all runners stay busy.
///
/// INVARIANT: Every input `TestUnit` appears in exactly one shard (`⋃ shards == input`, 0 drops).
pub fn pack_shards(tests: &[TestUnit], store: &TimingStore, sizing: ShardSizing) -> ShardPlan {
    let fallback_ms = store.p75_duration_ms();
    let mut hits = 0usize;
    let mut misses = 0usize;

    let mut per_test_ms: Vec<(TestUnit, u64)> = Vec::with_capacity(tests.len());
    let mut total_estimated_ms = 0u64;

    for t in tests {
        let (ms, hit) = store.estimate_test_ms(t, fallback_ms);
        if hit {
            hits += 1;
        } else {
            misses += 1;
        }
        total_estimated_ms = total_estimated_ms.saturating_add(ms);
        per_test_ms.push((t.clone(), ms));
    }

    let chosen_shards = match sizing {
        ShardSizing::Fixed(n) => n.max(1),
        ShardSizing::Auto {
            target_seconds,
            min_shards,
            max_shards,
        } => {
            if tests.is_empty() {
                1
            } else {
                let target_ms = target_seconds.max(1).saturating_mul(1000);
                let needed = total_estimated_ms.div_ceil(target_ms) as usize;
                needed.clamp(min_shards.max(1), max_shards.max(1))
            }
        }
    };
    let effective_shards = if tests.is_empty() {
        1
    } else {
        chosen_shards.min(tests.len()).max(1)
    };

    // Group by file when enough distinct files exist to keep all shards fed; otherwise pack per test.
    let mut by_file: BTreeMap<String, PackUnit> = BTreeMap::new();
    for (unit, ms) in &per_test_ms {
        let key = format!("{}::{}::{}", unit.adapter, unit.package, unit.file);
        by_file
            .entry(key.clone())
            .and_modify(|grp| {
                grp.estimated_ms = grp.estimated_ms.saturating_add(*ms);
                grp.tests.push(unit.clone());
            })
            .or_insert_with(|| PackUnit {
                key,
                estimated_ms: *ms,
                tests: vec![unit.clone()],
            });
    }

    let mut units: Vec<PackUnit> = if by_file.len() >= effective_shards {
        by_file.into_values().collect()
    } else {
        per_test_ms
            .into_iter()
            .map(|(u, ms)| PackUnit {
                key: u.id.as_str().to_owned(),
                estimated_ms: ms,
                tests: vec![u],
            })
            .collect()
    };

    // Compute naive alphabetical round-robin max shard duration as baseline before sorting by duration.
    let naive_max_shard_ms = compute_naive_max_ms(&units, effective_shards);

    // LPT: sort descending by duration, deterministic tie-break by canonical key.
    units.sort_by(|a, b| {
        b.estimated_ms
            .cmp(&a.estimated_ms)
            .then_with(|| a.key.cmp(&b.key))
    });

    let mut loads: Vec<u64> = vec![0; effective_shards];
    let mut buckets: Vec<Vec<TestUnit>> = vec![Vec::new(); effective_shards];

    for unit in units {
        // Assign to the shard with minimum current load (deterministic lowest-index tie-break).
        let (target_idx, _) = loads
            .iter()
            .enumerate()
            .min_by_key(|(idx, load)| (**load, *idx))
            .unwrap_or((0, &0));
        loads[target_idx] = loads[target_idx].saturating_add(unit.estimated_ms);
        buckets[target_idx].extend(unit.tests);
    }

    let shards: Vec<ShardAssignment> = buckets
        .into_iter()
        .enumerate()
        .map(|(i, shard_tests)| ShardAssignment {
            index: i + 1,
            total_shards: effective_shards,
            estimated_ms: loads[i],
            tests: shard_tests,
            commands: Vec::new(),
        })
        .collect();

    let metrics = compute_skew_metrics(&loads, total_estimated_ms, naive_max_shard_ms);

    ShardPlan {
        schema_version: SHARD_PLAN_SCHEMA_VERSION,
        requested_shards: sizing.label(),
        chosen_shards: effective_shards,
        total_tests: tests.len(),
        timing_hits: hits,
        timing_misses: misses,
        metrics,
        shards,
    }
}

fn compute_naive_max_ms(units: &[PackUnit], shard_count: usize) -> u64 {
    let mut naive = vec![0u64; shard_count.max(1)];
    for (idx, u) in units.iter().enumerate() {
        let bucket = idx % shard_count.max(1);
        naive[bucket] = naive[bucket].saturating_add(u.estimated_ms);
    }
    naive.into_iter().max().unwrap_or(0)
}

fn compute_skew_metrics(
    loads: &[u64],
    total_estimated_ms: u64,
    naive_max_shard_ms: u64,
) -> ShardSkewMetrics {
    let mut sorted = loads.to_vec();
    sorted.sort_unstable();
    let min_shard_ms = sorted.first().copied().unwrap_or(0);
    let max_shard_ms = sorted.last().copied().unwrap_or(0);
    let median_shard_ms = if sorted.is_empty() {
        0
    } else {
        sorted[sorted.len() / 2]
    };
    let skew_ratio = if median_shard_ms == 0 {
        1.0
    } else {
        ((max_shard_ms as f64 / median_shard_ms as f64) * 100.0).round() / 100.0
    };
    let estimated_wall_clock_saved_ms = naive_max_shard_ms.saturating_sub(max_shard_ms);

    ShardSkewMetrics {
        total_estimated_ms,
        max_shard_ms,
        median_shard_ms,
        min_shard_ms,
        skew_ratio,
        naive_max_shard_ms,
        estimated_wall_clock_saved_ms,
    }
}
