//! Standalone, language-agnostic `2^k` empirical ablation harness (`cutline matrix`, Issue #8).
//!
//! Orchestrates any enabled subset of standalone Cutline modules (`tia`, `shard`, future `filter`)
//! across real pull requests in either `replay` (fast corpus evaluation) or `exec` (live isolated
//! git worktree execution), enforcing a strict `< 100%` recall safety disqualification invariant.

use cutline_core::adapter_contract::{
    AdapterMatch, CommandBuildOptions, ExecSpec, LanguageAdapter,
};
use cutline_core::cutline_config::CutlineConfig;
use cutline_core::graph_ir::TestUnit;
use cutline_core::identifiers::RepoRelPath;
use cutline_core::matrix_report::{
    MATRIX_REPORT_SCHEMA_VERSION, MatrixCellResult, MatrixMode, MatrixReport, MatrixRowSummary,
    PrMatrixRecord, RecordedCommand,
};
use cutline_core::selection_plan::{SelectionMode, SelectionPlan};
use cutline_shard::{
    ShardPackOptions, ShardSizing, TimingLoadOutcome, TimingStore, pack_shards_with_options,
};
use cutline_tia::git_diff_reader::GitDiffReader;
use cutline_tia::{AnalyseRequest, TiaError, analyse_impact_with_inventory};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Instant;
use thiserror::Error;

/// Default test-execution share of a CI job from the 50-repo empirical GHA study (Amdahl model).
const DEFAULT_AMDAHL_TEST_SHARE: f64 = 0.70;

#[derive(Debug, Error)]
pub enum MatrixError {
    #[error("no PR commits supplied to cutline matrix")]
    EmptyPrList,
    #[error("unknown matrix module '{0}' (supported: tia, shard)")]
    UnknownModule(String),
    #[error(
        "matrix run budget exceeded: {requested} cell runs ({prs} PRs x {combos} combos) exceeds --max-runs {max_runs}"
    )]
    BudgetExceeded {
        requested: usize,
        prs: usize,
        combos: usize,
        max_runs: usize,
    },
    #[error("TIA analysis error: {0}")]
    Tia(#[from] TiaError),
    #[error("git worktree error: {0}")]
    Worktree(String),
    #[error("adapter error: {0}")]
    Adapter(String),
}

/// Standalone modules currently composable inside `cutline matrix`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum MatrixModule {
    Tia,
    Shard,
}

impl MatrixModule {
    pub fn parse(raw: &str) -> Result<Self, MatrixError> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "tia" => Ok(Self::Tia),
            "shard" => Ok(Self::Shard),
            other => Err(MatrixError::UnknownModule(other.to_owned())),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Tia => "tia",
            Self::Shard => "shard",
        }
    }
}

/// One combination in the `2^k` power set.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModuleCombo {
    pub name: String,
    pub modules: BTreeSet<MatrixModule>,
}

impl ModuleCombo {
    pub fn has(&self, m: MatrixModule) -> bool {
        self.modules.contains(&m)
    }
}

/// One PR/commit range to evaluate in the matrix.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrSpec {
    pub base_rev: String,
    pub head_rev: String,
    pub label: String,
}

pub struct MatrixRequest<'a> {
    pub repo_root: &'a Path,
    pub repo_id: String,
    pub prs: Vec<PrSpec>,
    pub modules: Vec<MatrixModule>,
    pub mode: MatrixMode,
    pub package_filter: Option<&'a str>,
    pub cache_path: Option<PathBuf>,
    pub timings_path: Option<PathBuf>,
    pub shard_sizing: ShardSizing,
    pub shard_options: ShardPackOptions,
    pub baseline_wall_seconds: Option<f64>,
    pub max_runs: usize,
    pub config: &'a CutlineConfig,
    pub adapters: &'a [&'a dyn LanguageAdapter],
}

/// Generates the canonical `2^k` power set of `modules`, starting with `baseline`.
pub fn build_power_set(modules: &[MatrixModule]) -> Vec<ModuleCombo> {
    let unique: Vec<MatrixModule> = modules
        .iter()
        .copied()
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let count = 1usize << unique.len();
    let mut combos = Vec::with_capacity(count);
    for mask in 0..count {
        let mut set = BTreeSet::new();
        let mut names = Vec::new();
        for (bit, &m) in unique.iter().enumerate() {
            if (mask & (1 << bit)) != 0 {
                set.insert(m);
                names.push(m.as_str());
            }
        }
        let name = if names.is_empty() {
            "baseline".to_owned()
        } else {
            names.join("+")
        };
        combos.push(ModuleCombo { name, modules: set });
    }
    combos
}

/// Runs the `2^k` ablation across all `req.prs`, returning a self-contained `MatrixReport`.
pub fn run_matrix(req: &MatrixRequest<'_>) -> Result<MatrixReport, MatrixError> {
    if req.prs.is_empty() {
        return Err(MatrixError::EmptyPrList);
    }

    let combos = build_power_set(&req.modules);
    let requested_runs = req.prs.len().saturating_mul(combos.len());
    if requested_runs > req.max_runs {
        return Err(MatrixError::BudgetExceeded {
            requested: requested_runs,
            prs: req.prs.len(),
            combos: combos.len(),
            max_runs: req.max_runs,
        });
    }

    let timing_store = match &req.timings_path {
        Some(path) => match TimingStore::load(path) {
            TimingLoadOutcome::Loaded(s) => s,
            TimingLoadOutcome::Missing | TimingLoadOutcome::Invalidated { .. } => {
                TimingStore::new()
            }
        },
        None => {
            let default_path = req.repo_root.join(".cutline").join("timings.bin.zst");
            match TimingStore::load(&default_path) {
                TimingLoadOutcome::Loaded(s) => s,
                TimingLoadOutcome::Missing | TimingLoadOutcome::Invalidated { .. } => {
                    TimingStore::new()
                }
            }
        }
    };

    let mut pr_records = Vec::with_capacity(req.prs.len());

    for pr in &req.prs {
        let record = match req.mode {
            MatrixMode::Replay => evaluate_pr_replay(req, pr, &combos, &timing_store)?,
            MatrixMode::Exec => evaluate_pr_exec(req, pr, &combos, &timing_store)?,
        };
        pr_records.push(record);
    }

    let summary_rows = aggregate_summaries(&combos, &pr_records, req.mode);
    let disqualified_combos: Vec<String> = summary_rows
        .iter()
        .filter(|r| r.disqualified)
        .map(|r| r.combo.clone())
        .collect();

    // Withhold safety certification if baseline itself errored (missing runner / broken checkout).
    let baseline_errored = summary_rows
        .iter()
        .any(|r| r.combo == "baseline" && r.error_count > 0);
    let safe_winner = if baseline_errored {
        None
    } else {
        summary_rows
            .iter()
            .filter(|r| !r.disqualified)
            .min_by(|a, b| {
                a.mean_wall_clock_ms
                    .cmp(&b.mean_wall_clock_ms)
                    .then_with(|| a.mean_compute_ms.cmp(&b.mean_compute_ms))
            })
            .map(|r| r.combo.clone())
    };

    Ok(MatrixReport {
        schema_version: MATRIX_REPORT_SCHEMA_VERSION,
        cutline_version: env!("CARGO_PKG_VERSION").to_owned(),
        mode: req.mode,
        repo_id: req.repo_id.clone(),
        modules_evaluated: req
            .modules
            .iter()
            .map(|m| m.as_str().to_owned())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect(),
        baseline_wall_seconds: req.baseline_wall_seconds,
        prs: pr_records,
        summary_rows,
        safe_winner,
        disqualified_combos,
    })
}

fn evaluate_pr_replay(
    req: &MatrixRequest<'_>,
    pr: &PrSpec,
    combos: &[ModuleCombo],
    timing_store: &TimingStore,
) -> Result<PrMatrixRecord, MatrixError> {
    let (tia_plan, all_tests) = analyse_impact_with_inventory(&AnalyseRequest {
        repo_root: req.repo_root,
        base_rev: &pr.base_rev,
        head_rev: &pr.head_rev,
        cache_path: req.cache_path.clone(),
        update_cache: req.cache_path.is_some(),
        package_filter: req.package_filter,
        config: req.config,
        adapters: req.adapters,
    })?;

    let cache_bytes = req
        .cache_path
        .as_ref()
        .and_then(|p| fs::metadata(p).ok())
        .map(|m| m.len());

    let total_tests = tia_plan.total_discovered_tests.max(all_tests.len());
    let coedited_recall = compute_coedited_test_recall(&tia_plan, &all_tests);

    // Estimate baseline wall-clock (preferring real GHA baseline when configured).
    let baseline_shard = pack_shards_with_options(
        &all_tests,
        timing_store,
        ShardSizing::Fixed(1),
        req.shard_options,
    );
    let baseline_wall_ms = req
        .baseline_wall_seconds
        .map(|s| (s * 1000.0).round() as u64)
        .unwrap_or(baseline_shard.metrics.predicted_wall_clock_ms.max(1));

    let mut cells: BTreeMap<String, MatrixCellResult> = BTreeMap::new();

    for combo in combos {
        let use_tia = combo.has(MatrixModule::Tia);
        let use_shard = combo.has(MatrixModule::Shard);

        let selected_count = if use_tia {
            tia_plan.selected_tests.len()
        } else {
            total_tests
        };
        let (_, reduction_pct) = SelectionPlan::compute_reduction(selected_count, total_tests);

        let tests_for_packing = if use_tia {
            &tia_plan.selected_tests
        } else {
            &all_tests
        };

        let shard_plan = if use_shard {
            Some(pack_shards_with_options(
                tests_for_packing,
                timing_store,
                req.shard_sizing,
                req.shard_options,
            ))
        } else {
            None
        };

        // Project realistic Amdahl wall-clock & compute time with one consistent fixed-cost model
        // across baseline, tia, shard, and tia+shard.
        let (wall_clock_ms, compute_ms, chosen_shards, split_boulders, skew) =
            if let Some(ref sp) = shard_plan {
                let (wall, comp) = if let Some(gha_s) = req.baseline_wall_seconds {
                    project_amdahl_wall_and_compute_ms(
                        gha_s,
                        reduction_pct,
                        sp.chosen_shards,
                        sp.metrics.skew_ratio,
                        req.shard_options.boot_overhead_ms,
                    )
                } else {
                    (
                        sp.metrics.predicted_wall_clock_ms,
                        sp.metrics.total_estimated_ms.saturating_add(
                            req.shard_options.boot_overhead_ms * sp.chosen_shards as u64,
                        ),
                    )
                };
                (
                    wall,
                    comp,
                    sp.chosen_shards,
                    sp.split_boulder_files.clone(),
                    sp.metrics.skew_ratio,
                )
            } else {
                let (wall, comp) = if let Some(gha_s) = req.baseline_wall_seconds {
                    project_amdahl_wall_and_compute_ms(
                        gha_s,
                        reduction_pct,
                        1,
                        1.0,
                        req.shard_options.boot_overhead_ms,
                    )
                } else if use_tia {
                    let single = pack_shards_with_options(
                        tests_for_packing,
                        timing_store,
                        ShardSizing::Fixed(1),
                        req.shard_options,
                    );
                    (
                        single.metrics.predicted_wall_clock_ms,
                        single.metrics.predicted_wall_clock_ms,
                    )
                } else {
                    (baseline_wall_ms, baseline_wall_ms)
                };
                (wall, comp, 1, Vec::new(), 1.0)
            };

        let planned_cmds: Vec<String> = if use_tia {
            tia_plan
                .commands
                .iter()
                .map(|c| format!("{} {}", c.program, c.args.join(" ")))
                .collect()
        } else {
            Vec::new()
        };

        cells.insert(
            combo.name.clone(),
            MatrixCellResult {
                combo: combo.name.clone(),
                selected_tests: selected_count,
                total_tests,
                reduction_pct,
                selection_mode: if use_tia { Some(tia_plan.mode) } else { None },
                fallback_reasons: if use_tia {
                    tia_plan.fallback_reasons.clone()
                } else {
                    Vec::new()
                },
                analysis_ms: if use_tia { tia_plan.analysis_ms } else { 0 },
                cache_hit: use_tia && tia_plan.cache_hit,
                cache_delta_files: if use_tia {
                    tia_plan.cache_delta_files
                } else {
                    0
                },
                cache_bytes: if use_tia { cache_bytes } else { None },
                coverage_hits: if use_tia { tia_plan.coverage_hits } else { 0 },
                chosen_shards,
                split_boulder_files: split_boulders,
                predicted_skew_ratio: skew,
                wall_clock_ms,
                compute_ms,
                baseline_failed: false,
                combo_failed: false,
                recall_pct: if use_tia {
                    coedited_recall
                } else {
                    Some(100.0)
                },
                commands_executed: Vec::new(),
                planned_commands: planned_cmds,
                error: None,
            },
        );
    }

    Ok(PrMatrixRecord {
        base_sha: tia_plan.base_rev,
        head_sha: tia_plan.head_rev,
        label: pr.label.clone(),
        changed_files_count: tia_plan.changed_files.len(),
        cells,
    })
}

fn evaluate_pr_exec(
    req: &MatrixRequest<'_>,
    pr: &PrSpec,
    combos: &[ModuleCombo],
    timing_store: &TimingStore,
) -> Result<PrMatrixRecord, MatrixError> {
    let resolved_head = GitDiffReader::resolve_commit(req.repo_root, &pr.head_rev)
        .map_err(|e| MatrixError::Worktree(format!("failed resolving {}: {e}", pr.head_rev)))?;

    // Isolated detached worktree with RAII cleanup so live execution never mutates the repo.
    let wt_guard = WorktreeGuard::create(req.repo_root, &resolved_head)?;
    let wt_root = wt_guard.path();

    let (tia_plan, all_tests) = analyse_impact_with_inventory(&AnalyseRequest {
        repo_root: wt_root,
        base_rev: &pr.base_rev,
        head_rev: &resolved_head,
        cache_path: req.cache_path.clone(),
        update_cache: req.cache_path.is_some(),
        package_filter: req.package_filter,
        config: req.config,
        adapters: req.adapters,
    })?;

    let cache_bytes = req
        .cache_path
        .as_ref()
        .and_then(|p| fs::metadata(p).ok())
        .map(|m| m.len());

    let workspaces = detect_workspaces(wt_root, req.adapters, req.package_filter)?;
    let total_tests = tia_plan.total_discovered_tests.max(all_tests.len());

    // Always run `baseline` first so we know ground-truth pass/fail status for recall checking.
    let baseline_specs = build_workspace_specs(
        req.adapters,
        &workspaces,
        &all_tests,
        &all_tests,
        &CommandBuildOptions::full_suite(),
        req.config,
    )?;
    let (base_cmds, base_test_failed, base_wall_ms, base_err) =
        run_specs_recorded(req.repo_root, wt_root, &baseline_specs);
    let base_failed = base_test_failed && base_err.is_none();

    let mut cells: BTreeMap<String, MatrixCellResult> = BTreeMap::new();
    for combo in combos {
        let use_tia = combo.has(MatrixModule::Tia);
        let use_shard = combo.has(MatrixModule::Shard);

        if !use_tia && !use_shard {
            cells.insert(
                combo.name.clone(),
                MatrixCellResult {
                    combo: combo.name.clone(),
                    selected_tests: total_tests,
                    total_tests,
                    reduction_pct: 0.0,
                    selection_mode: None,
                    fallback_reasons: Vec::new(),
                    analysis_ms: 0,
                    cache_hit: false,
                    cache_delta_files: 0,
                    cache_bytes: None,
                    coverage_hits: 0,
                    chosen_shards: 1,
                    split_boulder_files: Vec::new(),
                    predicted_skew_ratio: 1.0,
                    wall_clock_ms: base_wall_ms,
                    compute_ms: base_wall_ms,
                    baseline_failed: base_failed,
                    combo_failed: base_failed,
                    recall_pct: Some(100.0),
                    commands_executed: base_cmds.clone(),
                    planned_commands: Vec::new(),
                    error: base_err.clone(),
                },
            );
            continue;
        }

        let selected_tests = if use_tia {
            &tia_plan.selected_tests
        } else {
            &all_tests
        };
        let (_, reduction_pct) =
            SelectionPlan::compute_reduction(selected_tests.len(), total_tests);

        if use_shard {
            if use_tia
                && tia_plan.mode == SelectionMode::FullFallback
                && tia_plan.selected_tests.is_empty()
                && !tia_plan.commands.is_empty()
            {
                let (cmds, failed, dur, err) =
                    run_specs_recorded(req.repo_root, wt_root, &tia_plan.commands);
                let combo_failed = failed && err.is_none();
                let recall_pct = if base_err.is_some() {
                    None
                } else if base_failed {
                    Some(if combo_failed { 100.0 } else { 0.0 })
                } else {
                    Some(100.0)
                };
                cells.insert(
                    combo.name.clone(),
                    MatrixCellResult {
                        combo: combo.name.clone(),
                        selected_tests: 0,
                        total_tests,
                        reduction_pct: 0.0,
                        selection_mode: Some(tia_plan.mode),
                        fallback_reasons: tia_plan.fallback_reasons.clone(),
                        analysis_ms: tia_plan.analysis_ms,
                        cache_hit: tia_plan.cache_hit,
                        cache_delta_files: tia_plan.cache_delta_files,
                        cache_bytes,
                        coverage_hits: tia_plan.coverage_hits,
                        chosen_shards: 1,
                        split_boulder_files: Vec::new(),
                        predicted_skew_ratio: 1.0,
                        wall_clock_ms: dur.saturating_add(tia_plan.analysis_ms),
                        compute_ms: dur,
                        baseline_failed: base_failed,
                        combo_failed,
                        recall_pct,
                        commands_executed: cmds,
                        planned_commands: Vec::new(),
                        error: err,
                    },
                );
                continue;
            }

            let shard_plan = pack_shards_with_options(
                selected_tests,
                timing_store,
                req.shard_sizing,
                req.shard_options,
            );
            let build_opts = CommandBuildOptions::for_shard(
                shard_plan.split_boulder_files.clone(),
                shard_plan.chosen_shards > 1,
            );
            let mut all_recorded = Vec::new();
            let mut shard_durations = Vec::new();
            let mut any_failed = false;
            let mut first_err: Option<String> = None;

            for shard in &shard_plan.shards {
                if shard.tests.is_empty() {
                    shard_durations.push(0);
                    continue;
                }
                let specs = build_workspace_specs(
                    req.adapters,
                    &workspaces,
                    &shard.tests,
                    &all_tests,
                    &build_opts,
                    req.config,
                )?;
                let (cmds, failed, dur, err) = run_specs_recorded(req.repo_root, wt_root, &specs);
                all_recorded.extend(cmds);
                shard_durations.push(dur);
                if failed && err.is_none() {
                    any_failed = true;
                }
                if first_err.is_none() {
                    first_err = err;
                }
            }

            let max_shard_ms = shard_durations.iter().copied().max().unwrap_or(0);
            let sum_shard_ms: u64 = shard_durations.iter().copied().sum();
            let live_skew = compute_live_skew(&shard_durations);
            let recall_pct = if base_err.is_some() {
                None
            } else if base_failed {
                Some(if any_failed { 100.0 } else { 0.0 })
            } else {
                Some(100.0)
            };

            cells.insert(
                combo.name.clone(),
                MatrixCellResult {
                    combo: combo.name.clone(),
                    selected_tests: selected_tests.len(),
                    total_tests,
                    reduction_pct,
                    selection_mode: if use_tia { Some(tia_plan.mode) } else { None },
                    fallback_reasons: if use_tia {
                        tia_plan.fallback_reasons.clone()
                    } else {
                        Vec::new()
                    },
                    analysis_ms: if use_tia { tia_plan.analysis_ms } else { 0 },
                    cache_hit: use_tia && tia_plan.cache_hit,
                    cache_delta_files: if use_tia {
                        tia_plan.cache_delta_files
                    } else {
                        0
                    },
                    cache_bytes: if use_tia { cache_bytes } else { None },
                    coverage_hits: if use_tia { tia_plan.coverage_hits } else { 0 },
                    chosen_shards: shard_plan.chosen_shards,
                    split_boulder_files: shard_plan.split_boulder_files,
                    predicted_skew_ratio: live_skew,
                    wall_clock_ms: max_shard_ms.saturating_add(if use_tia {
                        tia_plan.analysis_ms
                    } else {
                        0
                    }),
                    compute_ms: sum_shard_ms,
                    baseline_failed: base_failed,
                    combo_failed: any_failed,
                    recall_pct,
                    commands_executed: all_recorded,
                    planned_commands: Vec::new(),
                    error: first_err,
                },
            );
        } else {
            // `tia` alone
            let (cmds, failed, dur, err) =
                run_specs_recorded(req.repo_root, wt_root, &tia_plan.commands);
            let combo_failed = failed && err.is_none();
            let recall_pct = if base_err.is_some() {
                None
            } else if base_failed {
                Some(if combo_failed { 100.0 } else { 0.0 })
            } else {
                Some(100.0)
            };
            cells.insert(
                combo.name.clone(),
                MatrixCellResult {
                    combo: combo.name.clone(),
                    selected_tests: selected_tests.len(),
                    total_tests,
                    reduction_pct,
                    selection_mode: Some(tia_plan.mode),
                    fallback_reasons: tia_plan.fallback_reasons.clone(),
                    analysis_ms: tia_plan.analysis_ms,
                    cache_hit: tia_plan.cache_hit,
                    cache_delta_files: tia_plan.cache_delta_files,
                    cache_bytes,
                    coverage_hits: tia_plan.coverage_hits,
                    chosen_shards: 1,
                    split_boulder_files: Vec::new(),
                    predicted_skew_ratio: 1.0,
                    wall_clock_ms: dur.saturating_add(tia_plan.analysis_ms),
                    compute_ms: dur,
                    baseline_failed: base_failed,
                    combo_failed,
                    recall_pct,
                    commands_executed: cmds,
                    planned_commands: Vec::new(),
                    error: err,
                },
            );
        }
    }

    Ok(PrMatrixRecord {
        base_sha: tia_plan.base_rev,
        head_sha: tia_plan.head_rev,
        label: pr.label.clone(),
        changed_files_count: tia_plan.changed_files.len(),
        cells,
    })
}

fn aggregate_summaries(
    combos: &[ModuleCombo],
    prs: &[PrMatrixRecord],
    mode: MatrixMode,
) -> Vec<MatrixRowSummary> {
    let baseline_walls: Vec<u64> = prs
        .iter()
        .filter_map(|p| p.cells.get("baseline").map(|c| c.wall_clock_ms))
        .collect();
    let baseline_computes: Vec<u64> = prs
        .iter()
        .filter_map(|p| p.cells.get("baseline").map(|c| c.compute_ms))
        .collect();
    let base_med_wall = median_u64(&baseline_walls);
    let base_mean_wall = mean_u64(&baseline_walls);
    let base_mean_compute = mean_u64(&baseline_computes);

    let mut rows = Vec::with_capacity(combos.len());
    for combo in combos {
        let cells: Vec<&MatrixCellResult> = prs
            .iter()
            .filter_map(|p| p.cells.get(&combo.name))
            .collect();
        let n = cells.len();
        if n == 0 {
            continue;
        }

        let avg_reduction = cells.iter().map(|c| c.reduction_pct).sum::<f64>() / n as f64;
        let selected_cells: Vec<&MatrixCellResult> = cells
            .iter()
            .copied()
            .filter(|c| c.selection_mode == Some(SelectionMode::Selected))
            .collect();
        let selected_only_reduction = if selected_cells.is_empty() {
            avg_reduction
        } else {
            selected_cells.iter().map(|c| c.reduction_pct).sum::<f64>()
                / selected_cells.len() as f64
        };
        let full_fb_count = cells
            .iter()
            .filter(|c| c.selection_mode == Some(SelectionMode::FullFallback))
            .count();
        let pkg_fb_count = cells
            .iter()
            .filter(|c| c.selection_mode == Some(SelectionMode::PackageFallback))
            .count();
        let cache_hits = cells.iter().filter(|c| c.cache_hit).count();
        let boulder_splits_total: usize = cells.iter().map(|c| c.split_boulder_files.len()).sum();
        let error_count = cells.iter().filter(|c| c.error.is_some()).count();

        let analysis_vals: Vec<u64> = cells.iter().map(|c| c.analysis_ms).collect();
        let wall_vals: Vec<u64> = cells.iter().map(|c| c.wall_clock_ms).collect();
        let compute_vals: Vec<u64> = cells.iter().map(|c| c.compute_ms).collect();
        let med_analysis = median_u64(&analysis_vals);
        let med_wall = median_u64(&wall_vals);
        let avg_wall = mean_u64(&wall_vals);
        let med_compute = median_u64(&compute_vals);
        let avg_compute = mean_u64(&compute_vals);

        let wall_speedup = if avg_wall == 0 || base_mean_wall == 0 {
            if med_wall == 0 || base_med_wall == 0 {
                1.0
            } else {
                round2(base_med_wall as f64 / med_wall as f64)
            }
        } else {
            round2(base_mean_wall as f64 / avg_wall as f64)
        };
        let compute_saved = if base_mean_compute == 0 {
            0.0
        } else {
            round1(
                ((base_mean_compute as f64 - avg_compute as f64) / base_mean_compute as f64)
                    * 100.0,
            )
        };
        let avg_skew = round2(cells.iter().map(|c| c.predicted_skew_ratio).sum::<f64>() / n as f64);

        let failing_total = cells.iter().filter(|c| c.baseline_failed).count();
        let failing_caught = cells
            .iter()
            .filter(|c| c.baseline_failed && c.combo_failed)
            .count();
        let failing_pr_recall_pct = if mode == MatrixMode::Exec && failing_total > 0 {
            Some(round1(
                (failing_caught as f64 / failing_total as f64) * 100.0,
            ))
        } else if mode == MatrixMode::Exec {
            Some(100.0)
        } else {
            None
        };

        let coedited_samples: Vec<f64> = cells.iter().filter_map(|c| c.recall_pct).collect();
        let coedited_recall_pct = if mode == MatrixMode::Replay && !coedited_samples.is_empty() {
            Some(round1(
                coedited_samples.iter().sum::<f64>() / coedited_samples.len() as f64,
            ))
        } else {
            None
        };

        // Strict safety disqualification invariant: <100% live failure recall, <100% replay
        // co-edited test recall, or any runner/adapter error immediately disqualifies a combo.
        let mut disqualified = false;
        let mut disqualification_reason = None;
        if combo.name != "baseline" {
            if let Some(recall) = failing_pr_recall_pct
                && recall < 100.0
            {
                disqualified = true;
                disqualification_reason = Some(format!(
                    "missed failing PR(s): {failing_caught}/{failing_total} caught ({recall:.1}%)"
                ));
            } else if let Some(coed) = coedited_recall_pct
                && coed < 100.0
            {
                disqualified = true;
                disqualification_reason =
                    Some(format!("co-edited test recall {coed:.1}% < 100.0%"));
            } else if error_count > 0 {
                disqualified = true;
                disqualification_reason = Some(format!("{error_count} runner/adapter error(s)"));
            }
        }

        rows.push(MatrixRowSummary {
            combo: combo.name.clone(),
            prs_evaluated: n,
            failing_prs_total: failing_total,
            failing_prs_caught: failing_caught,
            failing_pr_recall_pct,
            coedited_recall_pct,
            avg_reduction_pct: round1(avg_reduction),
            selected_only_reduction_pct: round1(selected_only_reduction),
            full_fallback_rate_pct: round1((full_fb_count as f64 / n as f64) * 100.0),
            package_fallback_rate_pct: round1((pkg_fb_count as f64 / n as f64) * 100.0),
            median_analysis_ms: med_analysis,
            median_wall_clock_ms: med_wall,
            mean_wall_clock_ms: avg_wall,
            median_compute_ms: med_compute,
            mean_compute_ms: avg_compute,
            wall_clock_speedup_vs_baseline: wall_speedup,
            compute_saved_pct: compute_saved,
            avg_skew_ratio: avg_skew,
            boulder_splits_total,
            cache_hit_rate_pct: round1((cache_hits as f64 / n as f64) * 100.0),
            error_count,
            disqualified,
            disqualification_reason,
        });
    }
    rows
}

fn compute_coedited_test_recall(plan: &SelectionPlan, all_tests: &[TestUnit]) -> Option<f64> {
    if plan.mode == SelectionMode::FullFallback {
        return Some(100.0);
    }
    let no_op_set: BTreeSet<&str> = plan.no_op_files.iter().map(|p| p.as_str()).collect();
    let known_test_files: BTreeSet<&str> = all_tests.iter().map(|t| t.file.as_str()).collect();

    // If the repo discovered zero tests at all, fall back to filename heuristics so a broken
    // adapter discovery gap is loudly caught and disqualified rather than silently skipped.
    let edited_test_files: Vec<&RepoRelPath> = if known_test_files.is_empty() {
        plan.changed_files
            .iter()
            .filter(|p| is_likely_test_path(p.as_str()) && !no_op_set.contains(p.as_str()))
            .collect()
    } else {
        // Intersect strictly with actual runnable test files present at `head_rev` (excluding
        // deleted files, snapshots, fixtures, release `package.json` bumps, Go benchmark/helper-
        // only `*_test.go` files, and AST-verified comment/whitespace-only no-op edits).
        plan.changed_files
            .iter()
            .filter(|p| known_test_files.contains(p.as_str()) && !no_op_set.contains(p.as_str()))
            .collect()
    };
    if edited_test_files.is_empty() {
        return None;
    }
    let selected_files: BTreeSet<&str> = plan
        .selected_tests
        .iter()
        .map(|t| t.file.as_str())
        .collect();
    let hits = edited_test_files
        .iter()
        .filter(|p| selected_files.contains(p.as_str()))
        .count();
    Some(round1(
        (hits as f64 / edited_test_files.len() as f64) * 100.0,
    ))
}

fn is_likely_test_path(path: &str) -> bool {
    let name = path.rsplit('/').next().unwrap_or(path);
    name.ends_with("_test.go")
        || name.starts_with("test_")
        || name.ends_with("_test.py")
        || name.contains(".spec.")
        || name.contains(".test.")
        || path.contains("/tests/")
}

fn project_amdahl_wall_and_compute_ms(
    baseline_wall_seconds: f64,
    reduction_pct: f64,
    shards: usize,
    skew_ratio: f64,
    boot_overhead_ms: u64,
) -> (u64, u64) {
    let total_ms = baseline_wall_seconds * 1000.0;
    let fixed_ms = (total_ms * (1.0 - DEFAULT_AMDAHL_TEST_SHARE)).max(boot_overhead_ms as f64);
    let test_ms = (total_ms - fixed_ms).max(0.0);
    let kept_frac = (1.0 - (reduction_pct / 100.0)).clamp(0.0, 1.0);
    let total_kept_test_ms = test_ms * kept_frac;
    let per_shard_test_ms = (total_kept_test_ms / shards.max(1) as f64) * skew_ratio.max(1.0);
    let wall_ms = (fixed_ms + per_shard_test_ms).round() as u64;
    let compute_ms = (fixed_ms * shards.max(1) as f64 + total_kept_test_ms).round() as u64;
    (wall_ms, compute_ms)
}

fn detect_workspaces(
    repo_root: &Path,
    adapters: &[&dyn LanguageAdapter],
    package_filter: Option<&str>,
) -> Result<Vec<AdapterMatch>, MatrixError> {
    let mut workspaces = Vec::new();
    for adapter in adapters {
        if adapter.id() == "generic" {
            continue;
        }
        let mut found = adapter.detect(repo_root).map_err(|e| {
            MatrixError::Adapter(format!("adapter '{}' detect failed: {e}", adapter.id()))
        })?;
        if let Some(filter) = package_filter {
            found.retain(|m| {
                m.package_id.as_str() == filter
                    || m.workspace_root.as_str() == filter
                    || m.workspace_root.as_str().starts_with(filter)
            });
        }
        workspaces.extend(found);
    }
    Ok(workspaces)
}

fn build_workspace_specs(
    adapters: &[&dyn LanguageAdapter],
    workspaces: &[AdapterMatch],
    selected_tests: &[TestUnit],
    all_tests: &[TestUnit],
    options: &CommandBuildOptions,
    config: &CutlineConfig,
) -> Result<Vec<ExecSpec>, MatrixError> {
    let mut specs = Vec::new();
    for ws in workspaces {
        let Some(&adapter) = adapters.iter().find(|a| a.id() == ws.adapter_id) else {
            continue;
        };
        let ws_selected: Vec<TestUnit> = selected_tests
            .iter()
            .filter(|t| t.adapter == ws.adapter_id && t.package == ws.package_id)
            .cloned()
            .collect();
        if !options.run_all && ws_selected.is_empty() {
            continue;
        }
        let ws_all: Vec<TestUnit> = all_tests
            .iter()
            .filter(|t| t.adapter == ws.adapter_id && t.package == ws.package_id)
            .cloned()
            .collect();
        let built = adapter
            .build_run_command(ws, &ws_selected, &ws_all, options, config)
            .map_err(|e| {
                MatrixError::Adapter(format!("command build for {}: {e}", ws.package_id))
            })?;
        specs.extend(built);
    }
    Ok(specs)
}

fn run_specs_recorded(
    origin_repo_root: &Path,
    worktree_root: &Path,
    specs: &[ExecSpec],
) -> (Vec<RecordedCommand>, bool, u64, Option<String>) {
    let mut recorded = Vec::with_capacity(specs.len());
    let mut total_ms = 0u64;
    let mut any_failed = false;
    let shared_cargo_target = if std::env::var_os("CARGO_TARGET_DIR").is_none()
        && origin_repo_root.join("target").is_dir()
    {
        Some(origin_repo_root.join("target"))
    } else {
        None
    };

    for spec in specs {
        let cwd = if spec.working_dir.is_root_marker() {
            worktree_root.to_path_buf()
        } else {
            worktree_root.join(spec.working_dir.to_path_buf())
        };
        let started = Instant::now();
        let mut cmd = Command::new(&spec.program);
        cmd.current_dir(&cwd)
            .args(&spec.args)
            .envs(&spec.env)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        if spec.program == "cargo"
            && let Some(ref target_dir) = shared_cargo_target
        {
            cmd.env("CARGO_TARGET_DIR", target_dir);
        }
        let status = cmd.status();
        let dur_ms = started.elapsed().as_millis() as u64;
        total_ms = total_ms.saturating_add(dur_ms);

        match status {
            Ok(st) => {
                let code = st.code().unwrap_or(1);
                if !st.success() {
                    any_failed = true;
                }
                recorded.push(RecordedCommand {
                    adapter_id: spec.adapter_id.clone(),
                    package_id: spec.package_id.as_str().to_owned(),
                    working_dir: spec.working_dir.as_str().to_owned(),
                    program: spec.program.clone(),
                    args: spec.args.clone(),
                    exit_code: code,
                    duration_ms: dur_ms,
                });
            }
            Err(err) => {
                return (
                    recorded,
                    true,
                    total_ms,
                    Some(format!(
                        "failed spawning '{}' in {}: {err}",
                        spec.program,
                        cwd.display()
                    )),
                );
            }
        }
    }

    (recorded, any_failed, total_ms, None)
}

fn compute_live_skew(durations: &[u64]) -> f64 {
    let mut vals: Vec<u64> = durations.iter().copied().filter(|&d| d > 0).collect();
    if vals.len() <= 1 {
        return 1.0;
    }
    vals.sort_unstable();
    let max = *vals.last().unwrap_or(&1) as f64;
    let med = vals[vals.len() / 2].max(1) as f64;
    round2(max / med)
}

fn median_u64(vals: &[u64]) -> u64 {
    if vals.is_empty() {
        return 0;
    }
    let mut sorted = vals.to_vec();
    sorted.sort_unstable();
    sorted[sorted.len() / 2]
}

fn mean_u64(vals: &[u64]) -> u64 {
    if vals.is_empty() {
        return 0;
    }
    let sum: u128 = vals.iter().map(|&v| u128::from(v)).sum();
    (sum / vals.len() as u128) as u64
}

fn round1(v: f64) -> f64 {
    (v * 10.0).round() / 10.0
}

fn round2(v: f64) -> f64 {
    (v * 100.0).round() / 100.0
}

/// RAII guard for an isolated detached git worktree used by `--mode exec`.
struct WorktreeGuard {
    repo_root: PathBuf,
    _tempdir: tempfile::TempDir,
    wt_path: PathBuf,
}

impl WorktreeGuard {
    fn create(repo_root: &Path, commit_sha: &str) -> Result<Self, MatrixError> {
        let tempdir = tempfile::tempdir()
            .map_err(|e| MatrixError::Worktree(format!("failed creating tempdir: {e}")))?;
        let wt_path = tempdir.path().join("wt");
        let out = Command::new("git")
            .arg("-C")
            .arg(repo_root)
            .args(["worktree", "add", "--detach"])
            .arg(&wt_path)
            .arg(commit_sha)
            .output()
            .map_err(|e| MatrixError::Worktree(format!("failed running git worktree add: {e}")))?;
        if !out.status.success() {
            return Err(MatrixError::Worktree(format!(
                "git worktree add failed for {commit_sha}: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            )));
        }
        Ok(Self {
            repo_root: repo_root.to_path_buf(),
            _tempdir: tempdir,
            wt_path,
        })
    }

    fn path(&self) -> &Path {
        &self.wt_path
    }
}

impl Drop for WorktreeGuard {
    fn drop(&mut self) {
        let _ = Command::new("git")
            .arg("-C")
            .arg(&self.repo_root)
            .args(["worktree", "remove", "--force"])
            .arg(&self.wt_path)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_canonical_2k_power_set() {
        let combos = build_power_set(&[MatrixModule::Shard, MatrixModule::Tia]);
        let names: Vec<&str> = combos.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, vec!["baseline", "tia", "shard", "tia+shard"]);
    }

    #[test]
    fn disqualifies_any_combo_that_misses_a_baseline_failure() {
        let combos = build_power_set(&[MatrixModule::Tia]);
        let mut cells = BTreeMap::new();
        cells.insert(
            "baseline".to_owned(),
            MatrixCellResult {
                combo: "baseline".to_owned(),
                selected_tests: 10,
                total_tests: 10,
                reduction_pct: 0.0,
                selection_mode: None,
                fallback_reasons: Vec::new(),
                analysis_ms: 0,
                cache_hit: false,
                cache_delta_files: 0,
                cache_bytes: None,
                coverage_hits: 0,
                chosen_shards: 1,
                split_boulder_files: Vec::new(),
                predicted_skew_ratio: 1.0,
                wall_clock_ms: 10_000,
                compute_ms: 10_000,
                baseline_failed: true,
                combo_failed: true,
                recall_pct: Some(100.0),
                commands_executed: Vec::new(),
                planned_commands: Vec::new(),
                error: None,
            },
        );
        // Buggy TIA exited 0 (combo_failed = false) even though baseline failed!
        cells.insert(
            "tia".to_owned(),
            MatrixCellResult {
                combo: "tia".to_owned(),
                selected_tests: 1,
                total_tests: 10,
                reduction_pct: 90.0,
                selection_mode: Some(SelectionMode::Selected),
                fallback_reasons: Vec::new(),
                analysis_ms: 50,
                cache_hit: true,
                cache_delta_files: 1,
                cache_bytes: Some(1024),
                coverage_hits: 0,
                chosen_shards: 1,
                split_boulder_files: Vec::new(),
                predicted_skew_ratio: 1.0,
                wall_clock_ms: 500,
                compute_ms: 500,
                baseline_failed: true,
                combo_failed: false,
                recall_pct: Some(0.0),
                commands_executed: Vec::new(),
                planned_commands: Vec::new(),
                error: None,
            },
        );
        let prs = vec![PrMatrixRecord {
            base_sha: "aaa".to_owned(),
            head_sha: "bbb".to_owned(),
            label: "failing PR".to_owned(),
            changed_files_count: 1,
            cells,
        }];
        let summaries = aggregate_summaries(&combos, &prs, MatrixMode::Exec);
        let tia_row = summaries.iter().find(|r| r.combo == "tia").unwrap();
        assert!(tia_row.disqualified);
        assert_eq!(tia_row.failing_pr_recall_pct, Some(0.0));
    }

    // Guards against false co-edited recall disqualifications on snapshots, release manifests,
    // and comment-only test edits while still catching real missed runnable tests.
    #[test]
    fn coedited_recall_filters_non_runnable_and_noop_files_while_catching_real_misses() {
        use cutline_core::identifiers::{PackageId, TestId};

        let real_test_file = RepoRelPath::parse("tests/auth.spec.ts").unwrap();
        let noop_test_file = RepoRelPath::parse("tests/noop.spec.ts").unwrap();
        let snap_file = RepoRelPath::parse("tests/snapshots/a.snap").unwrap();
        let pkg_file = RepoRelPath::parse("packages/tests/package.json").unwrap();

        let all_tests = vec![
            TestUnit {
                id: TestId::new("ts", &real_test_file, "logs in"),
                adapter: "ts".to_owned(),
                package: PackageId::new("app"),
                file: real_test_file.clone(),
                symbol_name: None,
                filter_token: "logs in".to_owned(),
            },
            TestUnit {
                id: TestId::new("ts", &noop_test_file, "noop"),
                adapter: "ts".to_owned(),
                package: PackageId::new("app"),
                file: noop_test_file.clone(),
                symbol_name: None,
                filter_token: "noop".to_owned(),
            },
        ];

        let plan = SelectionPlan {
            schema_version: 1,
            base_rev: "a".to_owned(),
            head_rev: "b".to_owned(),
            mode: SelectionMode::Selected,
            fallback_reasons: Vec::new(),
            fallback_packages: Vec::new(),
            changed_files: vec![
                real_test_file.clone(),
                noop_test_file.clone(),
                snap_file,
                pkg_file,
            ],
            no_op_files: vec![noop_test_file],
            changed_symbols: Vec::new(),
            selected_tests: vec![all_tests[0].clone()],
            total_discovered_tests: 2,
            skipped_tests: 1,
            reduction_pct: 50.0,
            analysis_ms: 10,
            cache_hit: true,
            cache_delta_files: 1,
            coverage_hits: 0,
            traces: Vec::new(),
            commands: Vec::new(),
        };
        assert_eq!(compute_coedited_test_recall(&plan, &all_tests), Some(100.0));

        // Missing the real semantically modified runnable test still scores 0.0%.
        let mut missed_plan = plan;
        missed_plan.selected_tests.clear();
        assert_eq!(
            compute_coedited_test_recall(&missed_plan, &all_tests),
            Some(0.0)
        );
    }
}
