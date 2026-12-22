use crate::timing_store::{TimingSource, TimingStore};
use cutline_core::cutline_config::{
    DEFAULT_SHARD_BOOT_SECONDS, DEFAULT_SHARD_BOULDER_RATIO, DEFAULT_SHARD_MIN_MARGINAL_GAIN_PCT,
};
use cutline_core::graph_ir::TestUnit;
use cutline_core::identifiers::RepoRelPath;
use cutline_core::shard_plan::{
    SHARD_PLAN_SCHEMA_VERSION, ShardAssignment, ShardPlan, ShardSkewMetrics,
};
use std::collections::{BTreeMap, BTreeSet};

const MIN_ABSOLUTE_GAIN_MS: u64 = 15_000;
const MAX_AUTO_EVAL_SHARDS: usize = 64;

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

/// Level 2 packing controls: automatic boulder splitting & boot-aware Amdahl curve sizing.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ShardPackOptions {
    pub boot_overhead_ms: u64,
    pub boulder_ratio: f64,
    pub min_marginal_gain_pct: f64,
}

impl Default for ShardPackOptions {
    fn default() -> Self {
        Self {
            boot_overhead_ms: DEFAULT_SHARD_BOOT_SECONDS * 1000,
            boulder_ratio: DEFAULT_SHARD_BOULDER_RATIO,
            min_marginal_gain_pct: DEFAULT_SHARD_MIN_MARGINAL_GAIN_PCT,
        }
    }
}

#[derive(Clone)]
struct PackUnit {
    key: String,
    estimated_ms: u64,
    tests: Vec<TestUnit>,
}

struct FileGroup {
    file_path: RepoRelPath,
    items: Vec<(TestUnit, u64)>,
    total_ms: u64,
}

struct PackedRun {
    shards: Vec<ShardAssignment>,
    loads: Vec<u64>,
    naive_max_shard_ms: u64,
    split_boulder_files: Vec<RepoRelPath>,
}

/// Deterministically packs `tests` across `K` shards using Level 2 LPT bin-packing with
/// default boot overhead (`45s`) and boulder splitting (`1.25x`).
pub fn pack_shards(tests: &[TestUnit], store: &TimingStore, sizing: ShardSizing) -> ShardPlan {
    pack_shards_with_options(tests, store, sizing, ShardPackOptions::default())
}

/// Deterministically packs `tests` across `K` shards using Level 2 LPT bin-packing:
/// - **Automatic boulder splitting:** Files exceeding `options.boulder_ratio * shard_budget`
///   with `>= 2` uniquely named tests split down to per-test granularity across shards while fast
///   files stay grouped at file granularity.
/// - **Boot-aware `--shards auto`:** Models `boot_overhead_ms + makespan(K)` and stops at the
///   Amdahl knee once adding runner `K + 1` saves less than `min_marginal_gain_pct` (and `< 15s`).
///
/// INVARIANT: Every input `TestUnit` appears in exactly one shard (`⋃ shards == input`, 0 drops).
pub fn pack_shards_with_options(
    tests: &[TestUnit],
    store: &TimingStore,
    sizing: ShardSizing,
    options: ShardPackOptions,
) -> ShardPlan {
    let global_p75 = store.p75_duration_ms();
    let mut exact_hits = 0usize;
    let mut interpolated_hits = 0usize;
    let mut misses = 0usize;

    let mut per_test_ms: Vec<(TestUnit, u64)> = Vec::with_capacity(tests.len());
    let mut total_estimated_ms = 0u64;

    for t in tests {
        let est = store.estimate_test(t, global_p75);
        match est.source {
            TimingSource::Exact => exact_hits += 1,
            TimingSource::FileMedian | TimingSource::DirectoryMedian => interpolated_hits += 1,
            TimingSource::GlobalP75 | TimingSource::ColdDefault => misses += 1,
        }
        total_estimated_ms = total_estimated_ms.saturating_add(est.duration_ms);
        per_test_ms.push((t.clone(), est.duration_ms));
    }

    let (effective_shards, run) = if tests.is_empty() {
        (
            1,
            PackedRun {
                shards: vec![ShardAssignment {
                    index: 1,
                    total_shards: 1,
                    estimated_ms: 0,
                    tests: Vec::new(),
                    commands: Vec::new(),
                }],
                loads: vec![0],
                naive_max_shard_ms: 0,
                split_boulder_files: Vec::new(),
            },
        )
    } else {
        match sizing {
            ShardSizing::Fixed(n) => {
                let k = n.max(1).min(tests.len());
                let budget_ms = total_estimated_ms.div_ceil(k as u64);
                (
                    k,
                    pack_for_k(&per_test_ms, k, budget_ms, options.boulder_ratio),
                )
            }
            ShardSizing::Auto {
                target_seconds,
                min_shards,
                max_shards,
            } => {
                let target_ms = target_seconds.max(1).saturating_mul(1000);
                let upper = max_shards.max(1).min(tests.len()).min(MAX_AUTO_EVAL_SHARDS);
                let lower = min_shards.max(1).min(upper);

                let mut best_k = lower;
                let mut best_run = pack_for_k(
                    &per_test_ms,
                    lower,
                    target_ms.max(total_estimated_ms.div_ceil(lower as u64)),
                    options.boulder_ratio,
                );

                for k in lower..upper {
                    let curr_makespan = best_run.loads.iter().copied().max().unwrap_or(0);
                    let curr_wall = options.boot_overhead_ms.saturating_add(curr_makespan);
                    if curr_wall <= target_ms {
                        break;
                    }

                    let next_k = k + 1;
                    let next_budget = target_ms.max(total_estimated_ms.div_ceil(next_k as u64));
                    let next_run =
                        pack_for_k(&per_test_ms, next_k, next_budget, options.boulder_ratio);
                    let next_makespan = next_run.loads.iter().copied().max().unwrap_or(0);
                    let next_wall = options.boot_overhead_ms.saturating_add(next_makespan);

                    let gain_ms = curr_wall.saturating_sub(next_wall);
                    let pct_floor_ms = ((curr_wall as f64)
                        * (options.min_marginal_gain_pct / 100.0))
                        .round() as u64;
                    let required_gain_ms = MIN_ABSOLUTE_GAIN_MS.max(pct_floor_ms);

                    if gain_ms < required_gain_ms {
                        // Amdahl knee reached: adding runner `next_k` does not justify boot overhead.
                        break;
                    }

                    best_k = next_k;
                    best_run = next_run;
                }

                (best_k, best_run)
            }
        }
    };

    let metrics = compute_skew_metrics(
        &run.loads,
        total_estimated_ms,
        run.naive_max_shard_ms,
        options.boot_overhead_ms,
    );

    ShardPlan {
        schema_version: SHARD_PLAN_SCHEMA_VERSION,
        requested_shards: sizing.label(),
        chosen_shards: effective_shards,
        total_tests: tests.len(),
        timing_hits: exact_hits + interpolated_hits,
        timing_exact_hits: exact_hits,
        timing_interpolated_hits: interpolated_hits,
        timing_misses: misses,
        split_boulder_files: run.split_boulder_files,
        metrics,
        shards: run.shards,
    }
}

fn pack_for_k(
    per_test_ms: &[(TestUnit, u64)],
    effective_shards: usize,
    budget_ms: u64,
    boulder_ratio: f64,
) -> PackedRun {
    // Group tests by `(adapter, package, file)`.
    let mut by_file: BTreeMap<String, FileGroup> = BTreeMap::new();
    for (unit, ms) in per_test_ms {
        let key = format!("{}::{}::{}", unit.adapter, unit.package, unit.file);
        by_file
            .entry(key)
            .and_modify(|grp| {
                grp.total_ms = grp.total_ms.saturating_add(*ms);
                grp.items.push((unit.clone(), *ms));
            })
            .or_insert_with(|| FileGroup {
                file_path: unit.file.clone(),
                items: vec![(unit.clone(), *ms)],
                total_ms: *ms,
            });
    }

    // Naive baseline before boulder splitting (alphabetical round-robin over files, or tests when few files).
    let baseline_file_units: Vec<PackUnit> = by_file
        .iter()
        .map(|(key, grp)| PackUnit {
            key: key.clone(),
            estimated_ms: grp.total_ms,
            tests: grp.items.iter().map(|(u, _)| u.clone()).collect(),
        })
        .collect();
    let naive_max_shard_ms = compute_naive_max_ms(&baseline_file_units, effective_shards);

    let boulder_threshold_ms = ((budget_ms.max(1) as f64) * boulder_ratio.max(1.01)).round() as u64;
    let force_per_test = by_file.len() < effective_shards;
    let mut split_boulder_files: BTreeSet<RepoRelPath> = BTreeSet::new();
    let mut units: Vec<PackUnit> = Vec::new();

    for (key, grp) in by_file {
        let is_boulder = effective_shards > 1 && grp.total_ms > boulder_threshold_ms;
        let can_split_cleanly = has_distinct_filterable_tests(&grp.items);

        if (force_per_test || is_boulder) && grp.items.len() >= 2 && can_split_cleanly {
            split_boulder_files.insert(grp.file_path);
            for (u, ms) in grp.items {
                units.push(PackUnit {
                    key: u.id.as_str().to_owned(),
                    estimated_ms: ms,
                    tests: vec![u],
                });
            }
        } else {
            units.push(PackUnit {
                key,
                estimated_ms: grp.total_ms,
                tests: grp.items.into_iter().map(|(u, _)| u).collect(),
            });
        }
    }

    // LPT: sort descending by duration, deterministic tie-break by canonical key.
    units.sort_by(|a, b| {
        b.estimated_ms
            .cmp(&a.estimated_ms)
            .then_with(|| a.key.cmp(&b.key))
    });

    let mut loads: Vec<u64> = vec![0; effective_shards];
    let mut buckets: Vec<Vec<TestUnit>> = vec![Vec::new(); effective_shards];

    for unit in units {
        let (target_idx, _) = loads
            .iter()
            .enumerate()
            .min_by_key(|(idx, load)| (**load, *idx))
            .unwrap_or((0, &0));
        loads[target_idx] = loads[target_idx].saturating_add(unit.estimated_ms);
        buckets[target_idx].extend(unit.tests);
    }

    // Keep split_boulder_files strictly to files actually distributed across >1 shard!
    let mut file_shard_counts: BTreeMap<RepoRelPath, BTreeSet<usize>> = BTreeMap::new();
    for (idx, bucket) in buckets.iter().enumerate() {
        for t in bucket {
            file_shard_counts
                .entry(t.file.clone())
                .or_default()
                .insert(idx);
        }
    }
    let actually_split: Vec<RepoRelPath> = split_boulder_files
        .into_iter()
        .filter(|f| file_shard_counts.get(f).is_some_and(|s| s.len() > 1))
        .collect();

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

    PackedRun {
        shards,
        loads,
        naive_max_shard_ms,
        split_boulder_files: actually_split,
    }
}

fn has_distinct_filterable_tests(items: &[(TestUnit, u64)]) -> bool {
    let mut tokens: BTreeSet<&str> = BTreeSet::new();
    for (u, _) in items {
        let Some(ref sym) = u.symbol_name else {
            return false;
        };
        if sym.trim().is_empty() || u.filter_token.trim().is_empty() {
            return false;
        }
        if !tokens.insert(u.filter_token.as_str()) {
            return false;
        }
    }
    true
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
    boot_overhead_ms: u64,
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
    let predicted_wall_clock_ms = boot_overhead_ms.saturating_add(max_shard_ms);

    ShardSkewMetrics {
        total_estimated_ms,
        max_shard_ms,
        median_shard_ms,
        min_shard_ms,
        skew_ratio,
        naive_max_shard_ms,
        estimated_wall_clock_saved_ms,
        boot_overhead_ms,
        predicted_wall_clock_ms,
    }
}
