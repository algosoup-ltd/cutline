//! Standalone, language-agnostic `2^k` empirical ablation harness (`cutline matrix`).
//!
//! Enforces the 2-Piece Benchmark Honesty Architecture:
//! - `MatrixMode::Replay` (`TimingProvenance::StaticOnly`): measures strictly real static graph
//!   metrics (`% tests skipped`, `% packages skipped`, fallback rates, co-edited recall, warm
//!   analysis ms, cache bytes). Wall-clock, compute, speedup, and cold shard skew are strictly
//!   `None` (`null`) — ZERO synthetic Amdahl projections or uniform 1,000ms cold-start skew.
//! - `MatrixMode::Exec` (`TimingProvenance::MeasuredLive`): runs every enabled combination in
//!   isolated git worktrees, auto-captures real baseline per-package durations into the PR's
//!   timing store when no external store is loaded, and reports 100% measured wall-clock, compute,
//!   live shard skew, and pass/fail recall.

use cutline_core::adapter_contract::{
    AdapterMatch, CommandBuildOptions, ExecSpec, LanguageAdapter, coalesce_scope_specs,
};
use cutline_core::cutline_config::CutlineConfig;
use cutline_core::graph_ir::TestUnit;
use cutline_core::identifiers::RepoRelPath;
use cutline_core::matrix_report::{
    MATRIX_REPORT_SCHEMA_VERSION, MatrixCellResult, MatrixMode, MatrixReport, MatrixRowSummary,
    PrMatrixRecord, RecordedCommand, TimingProvenance,
};
use cutline_core::scope_plan::{ScopeMode, ScopePlan, ScopeTarget};
use cutline_core::selection_plan::{SelectionMode, SelectionPlan};
use cutline_core::timing_report::TimingRecord;
use cutline_graph::git_diff_reader::GitDiffReader;
use cutline_scope::{ScopeError, ScopeRequest, analyse_scope};
use cutline_shard::{
    ShardPackOptions, ShardSizing, TimingLoadOutcome, TimingStore, pack_shards_with_options,
};
use cutline_tia::{AnalyseRequest, TiaError, analyse_impact_with_inventory};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Instant;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum MatrixError {
    #[error("no PR commits supplied to cutline matrix")]
    EmptyPrList,
    #[error("unknown matrix module '{0}' (supported: scope, tia, shard)")]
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
    #[error("Scope analysis error: {0}")]
    Scope(#[from] ScopeError),
    #[error("git worktree error: {0}")]
    Worktree(String),
    #[error("adapter error: {0}")]
    Adapter(String),
}

/// Standalone orthogonal modules composable inside `cutline matrix` (`2^3 = 8` power set).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum MatrixModule {
    Scope,
    Tia,
    Shard,
}

impl MatrixModule {
    pub fn parse(raw: &str) -> Result<Self, MatrixError> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "scope" => Ok(Self::Scope),
            "tia" => Ok(Self::Tia),
            "shard" => Ok(Self::Shard),
            other => Err(MatrixError::UnknownModule(other.to_owned())),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Scope => "scope",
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

    let loaded_timing_store = match &req.timings_path {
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

    let provenance = match req.mode {
        MatrixMode::Replay => TimingProvenance::StaticOnly,
        MatrixMode::Exec => TimingProvenance::MeasuredLive,
    };

    let mut pr_records = Vec::with_capacity(req.prs.len());

    for pr in &req.prs {
        let record = match req.mode {
            MatrixMode::Replay => evaluate_pr_replay(req, pr, &combos, &loaded_timing_store)?,
            MatrixMode::Exec => evaluate_pr_exec(req, pr, &combos, &loaded_timing_store)?,
        };
        pr_records.push(record);
    }

    let summary_rows = aggregate_summaries(&combos, &pr_records, req.mode);
    let disqualified_combos: Vec<String> = summary_rows
        .iter()
        .filter(|r| r.disqualified)
        .map(|r| r.combo.clone())
        .collect();

    // Honesty invariant: `safe_winner` is ONLY emitted when real wall-clock execution occurred
    // (`MeasuredLive`) and baseline did not error. On `StaticOnly` replay, `safe_winner` is `None`.
    let baseline_errored = summary_rows
        .iter()
        .any(|r| r.combo == "baseline" && r.error_count > 0);
    let safe_winner = if provenance != TimingProvenance::MeasuredLive || baseline_errored {
        None
    } else {
        summary_rows
            .iter()
            .filter(|r| !r.disqualified && r.mean_wall_clock_ms.is_some())
            .min_by(|a, b| {
                a.mean_wall_clock_ms
                    .unwrap_or(u64::MAX)
                    .cmp(&b.mean_wall_clock_ms.unwrap_or(u64::MAX))
                    .then_with(|| {
                        a.mean_compute_ms
                            .unwrap_or(u64::MAX)
                            .cmp(&b.mean_compute_ms.unwrap_or(u64::MAX))
                    })
            })
            .map(|r| r.combo.clone())
    };

    Ok(MatrixReport {
        schema_version: MATRIX_REPORT_SCHEMA_VERSION,
        cutline_version: env!("CARGO_PKG_VERSION").to_owned(),
        mode: req.mode,
        timing_provenance: provenance,
        repo_id: req.repo_id.clone(),
        modules_evaluated: req
            .modules
            .iter()
            .map(|m| m.as_str().to_owned())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect(),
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
    let any_scope = req.modules.contains(&MatrixModule::Scope);

    // Run TIA first (updates cache snapshot on disk if configured); then Scope reuses the exact
    // same warm snapshot at `resolved_head` with zero double Tree-sitter parsing!
    let (tia_plan, all_tests) = analyse_impact_with_inventory(&AnalyseRequest {
        repo_root: req.repo_root,
        base_rev: &pr.base_rev,
        head_rev: &pr.head_rev,
        cache_path: req.cache_path.clone(),
        update_cache: req.cache_path.is_some(),
        package_filter: req.package_filter,
        workflow_file: None,
        config: req.config,
        adapters: req.adapters,
    })?;

    let scope_plan: Option<ScopePlan> = if any_scope {
        Some(analyse_scope(&ScopeRequest {
            repo_root: req.repo_root,
            base_rev: &pr.base_rev,
            head_rev: &pr.head_rev,
            target: ScopeTarget::Build,
            cache_path: req.cache_path.clone(),
            update_cache: false,
            package_filter: req.package_filter,
            workflow_file: None,
            config: req.config,
            adapters: req.adapters,
        })?)
    } else {
        None
    };

    let cache_bytes = req
        .cache_path
        .as_ref()
        .and_then(|p| fs::metadata(p).ok())
        .map(|m| m.len());

    let total_tests = tia_plan.total_discovered_tests.max(all_tests.len());
    let total_packages = scope_plan
        .as_ref()
        .map(|sp| sp.total_packages)
        .unwrap_or_else(|| {
            detect_workspaces(req.repo_root, req.adapters, req.package_filter)
                .map(|w| w.len())
                .unwrap_or(0)
        });
    let coedited_recall = compute_coedited_test_recall(&tia_plan, &all_tests);

    let mut cells: BTreeMap<String, MatrixCellResult> = BTreeMap::new();

    for combo in combos {
        let use_scope = combo.has(MatrixModule::Scope);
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

        let (chosen_shards, split_boulders) = if use_shard {
            let sp = pack_shards_with_options(
                tests_for_packing,
                timing_store,
                req.shard_sizing,
                req.shard_options,
            );
            (sp.chosen_shards, sp.split_boulder_files)
        } else {
            (1, Vec::new())
        };

        let (scope_mode, affected_packages, package_reduction_pct, should_run_ci) =
            if use_scope && let Some(ref sp) = scope_plan {
                (
                    Some(sp.mode),
                    Some(sp.affected_packages.len()),
                    Some(sp.package_reduction_pct),
                    Some(sp.should_run_ci),
                )
            } else {
                (None, None, None, None)
            };

        let mut planned_cmds: Vec<String> = Vec::new();
        if use_scope && let Some(ref sp) = scope_plan {
            planned_cmds.extend(
                sp.build_commands
                    .iter()
                    .map(|c| format!("{} {}", c.program, c.args.join(" "))),
            );
        }
        if use_tia {
            planned_cmds.extend(
                tia_plan
                    .commands
                    .iter()
                    .map(|c| format!("{} {}", c.program, c.args.join(" "))),
            );
        }

        let analysis_ms = match (use_tia, use_scope) {
            (true, _) => tia_plan.analysis_ms,
            (false, true) => scope_plan.as_ref().map(|s| s.analysis_ms).unwrap_or(0),
            (false, false) => 0,
        };

        let mut fallback_reasons = Vec::new();
        if use_tia {
            fallback_reasons = tia_plan.fallback_reasons.clone();
        } else if use_scope && let Some(ref sp) = scope_plan {
            fallback_reasons = sp.fallback_reasons.clone();
        }

        // Strict Honesty Invariant: StaticOnly replay NEVER emits synthetic wall_clock_ms,
        // compute_ms, or cold-start uniform skew_ratio.
        cells.insert(
            combo.name.clone(),
            MatrixCellResult {
                combo: combo.name.clone(),
                selected_tests: selected_count,
                total_tests,
                reduction_pct,
                selection_mode: if use_tia { Some(tia_plan.mode) } else { None },
                scope_mode,
                affected_packages,
                total_packages,
                package_reduction_pct,
                should_run_ci,
                fallback_reasons,
                analysis_ms,
                cache_hit: (use_tia && tia_plan.cache_hit)
                    || (!use_tia && use_scope && scope_plan.as_ref().is_some_and(|s| s.cache_hit)),
                cache_delta_files: if use_tia {
                    tia_plan.cache_delta_files
                } else if use_scope {
                    scope_plan
                        .as_ref()
                        .map(|s| s.cache_delta_files)
                        .unwrap_or(0)
                } else {
                    0
                },
                cache_bytes: if use_tia || use_scope {
                    cache_bytes
                } else {
                    None
                },
                coverage_hits: if use_tia { tia_plan.coverage_hits } else { 0 },
                chosen_shards,
                split_boulder_files: split_boulders,
                predicted_skew_ratio: None,
                wall_clock_ms: None,
                compute_ms: None,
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
    base_timing_store: &TimingStore,
) -> Result<PrMatrixRecord, MatrixError> {
    let resolved_head = GitDiffReader::resolve_commit(req.repo_root, &pr.head_rev)
        .map_err(|e| MatrixError::Worktree(format!("failed resolving {}: {e}", pr.head_rev)))?;

    let wt_guard = WorktreeGuard::create(req.repo_root, &resolved_head)?;
    let wt_root = wt_guard.path();

    let any_scope = req.modules.contains(&MatrixModule::Scope);

    let (tia_plan, all_tests) = analyse_impact_with_inventory(&AnalyseRequest {
        repo_root: wt_root,
        base_rev: &pr.base_rev,
        head_rev: &resolved_head,
        cache_path: req.cache_path.clone(),
        update_cache: req.cache_path.is_some(),
        package_filter: req.package_filter,
        workflow_file: None,
        config: req.config,
        adapters: req.adapters,
    })?;

    let scope_plan: Option<ScopePlan> = if any_scope {
        Some(analyse_scope(&ScopeRequest {
            repo_root: wt_root,
            base_rev: &pr.base_rev,
            head_rev: &resolved_head,
            target: ScopeTarget::Build,
            cache_path: req.cache_path.clone(),
            update_cache: false,
            package_filter: req.package_filter,
            workflow_file: None,
            config: req.config,
            adapters: req.adapters,
        })?)
    } else {
        None
    };

    let cache_bytes = req
        .cache_path
        .as_ref()
        .and_then(|p| fs::metadata(p).ok())
        .map(|m| m.len());

    let workspaces = detect_workspaces(wt_root, req.adapters, req.package_filter)?;
    let total_tests = tia_plan.total_discovered_tests.max(all_tests.len());
    let total_packages = workspaces.len();

    // When `scope` is part of the ablation, measure full workspace build commands on non-scope
    // combos vs scoped build commands on `scope` combos so build+test wall-clock is 100% apples-to-apples.
    let full_build_specs = if any_scope {
        build_all_workspace_scope_specs(req.adapters, &workspaces, ScopeTarget::Build, req.config)?
    } else {
        Vec::new()
    };

    let baseline_test_specs = build_workspace_specs(
        req.adapters,
        &workspaces,
        &all_tests,
        &all_tests,
        &CommandBuildOptions::full_suite(),
        req.config,
    )?;

    let mut baseline_all_specs = full_build_specs.clone();
    baseline_all_specs.extend(baseline_test_specs.clone());

    // Prepare an immutable `base_rev` Cargo compile cache (simulating CI's warm cache from `main`)
    // so every combo in `2^k` starts from the EXACT same compile state — eliminating warm-up bias
    // where `baseline` would otherwise pre-compile `head_rev` for subsequent combos.
    let uses_cargo = baseline_all_specs.iter().any(|s| s.program == "cargo");
    let base_cargo_target = if uses_cargo && std::env::var_os("CARGO_TARGET_DIR").is_none() {
        Some(prepare_base_cargo_target(
            req.repo_root,
            &tia_plan.base_rev,
            &workspaces,
        ))
    } else {
        None
    };

    let baseline_target = base_cargo_target
        .as_deref()
        .and_then(|base| clone_target_dir_cow(base, wt_guard.scratch_root(), "baseline"));
    let (base_cmds, base_test_failed, base_wall_ms, base_err) =
        run_specs_recorded(wt_root, &baseline_all_specs, baseline_target.as_deref());
    if let Some(ref dir) = baseline_target {
        let _ = fs::remove_dir_all(dir);
    }
    let base_failed = base_test_failed && base_err.is_none();

    // Auto-seed an in-memory TimingStore from real measured baseline per-package test durations
    // when no pre-ingested timing store exists, so live LPT sharding packs real heavy vs fast packages.
    let mut live_timing_store = base_timing_store.clone();
    if live_timing_store.entries.is_empty() {
        seed_timings_from_baseline(&mut live_timing_store, &base_cmds, &all_tests);
    }

    let mut cells: BTreeMap<String, MatrixCellResult> = BTreeMap::new();
    for combo in combos {
        let use_scope = combo.has(MatrixModule::Scope);
        let use_tia = combo.has(MatrixModule::Tia);
        let use_shard = combo.has(MatrixModule::Shard);

        if !use_scope && !use_tia && !use_shard {
            cells.insert(
                combo.name.clone(),
                MatrixCellResult {
                    combo: combo.name.clone(),
                    selected_tests: total_tests,
                    total_tests,
                    reduction_pct: 0.0,
                    selection_mode: None,
                    scope_mode: None,
                    affected_packages: None,
                    total_packages,
                    package_reduction_pct: None,
                    should_run_ci: None,
                    fallback_reasons: Vec::new(),
                    analysis_ms: 0,
                    cache_hit: false,
                    cache_delta_files: 0,
                    cache_bytes: None,
                    coverage_hits: 0,
                    chosen_shards: 1,
                    split_boulder_files: Vec::new(),
                    predicted_skew_ratio: Some(1.0),
                    wall_clock_ms: Some(base_wall_ms),
                    compute_ms: Some(base_wall_ms),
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

        // Phase A (if `scope` is in the matrix): run either scoped build commands or full build commands.
        let combo_target = base_cargo_target
            .as_deref()
            .and_then(|base| clone_target_dir_cow(base, wt_guard.scratch_root(), &combo.name));
        let mut cell_recorded = Vec::new();
        let mut build_wall_ms = 0u64;
        let mut build_failed = false;
        let mut cell_err: Option<String> = None;

        if any_scope {
            let build_specs = if use_scope {
                scope_plan
                    .as_ref()
                    .map(|sp| sp.build_commands.clone())
                    .unwrap_or_default()
            } else {
                full_build_specs.clone()
            };
            if !build_specs.is_empty() {
                let (b_cmds, b_failed, b_dur, b_err) =
                    run_specs_recorded(wt_root, &build_specs, combo_target.as_deref());
                cell_recorded.extend(b_cmds);
                build_wall_ms = b_dur;
                build_failed = b_failed && b_err.is_none();
                cell_err = b_err;
            }
        }

        let selected_tests = if use_tia {
            &tia_plan.selected_tests
        } else {
            &all_tests
        };
        let (_, reduction_pct) =
            SelectionPlan::compute_reduction(selected_tests.len(), total_tests);

        let (scope_mode, affected_packages, package_reduction_pct, should_run_ci) =
            if use_scope && let Some(ref sp) = scope_plan {
                (
                    Some(sp.mode),
                    Some(sp.affected_packages.len()),
                    Some(sp.package_reduction_pct),
                    Some(sp.should_run_ci),
                )
            } else {
                (None, None, None, None)
            };

        let analysis_ms = match (use_tia, use_scope) {
            (true, _) => tia_plan.analysis_ms,
            (false, true) => scope_plan.as_ref().map(|s| s.analysis_ms).unwrap_or(0),
            (false, false) => 0,
        };

        // Phase B: execute test suite (sharded or single runner).
        let (chosen_shards, split_boulders, live_skew, test_wall_ms, test_compute_ms, test_failed) =
            if use_shard {
                let shard_plan = pack_shards_with_options(
                    selected_tests,
                    &live_timing_store,
                    req.shard_sizing,
                    req.shard_options,
                );
                let build_opts = CommandBuildOptions::for_shard(
                    shard_plan.split_boulder_files.clone(),
                    shard_plan.chosen_shards > 1,
                );
                let mut shard_durations = Vec::new();
                let mut any_failed = false;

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
                    let shard_target = if shard_plan.chosen_shards > 1 {
                        // In multi-shard execution, each shard simulates an independent CI runner
                        // starting from the same `base_rev` cache (never sharing head builds across shards).
                        let shard_tag = format!("{}-s{}", combo.name, shard.index);
                        base_cargo_target.as_deref().and_then(|base| {
                            clone_target_dir_cow(base, wt_guard.scratch_root(), &shard_tag)
                        })
                    } else {
                        None
                    };
                    let effective_target = shard_target.as_deref().or(combo_target.as_deref());
                    let (cmds, failed, dur, err) =
                        run_specs_recorded(wt_root, &specs, effective_target);
                    if let Some(ref st) = shard_target {
                        let _ = fs::remove_dir_all(st);
                    }
                    cell_recorded.extend(cmds);
                    shard_durations.push(dur);
                    if failed && err.is_none() {
                        any_failed = true;
                    }
                    if cell_err.is_none() {
                        cell_err = err;
                    }
                }

                let max_shard_ms = shard_durations.iter().copied().max().unwrap_or(0);
                let sum_shard_ms: u64 = shard_durations.iter().copied().sum();
                let skew = compute_live_skew(&shard_durations);
                (
                    shard_plan.chosen_shards,
                    shard_plan.split_boulder_files,
                    skew,
                    max_shard_ms,
                    sum_shard_ms,
                    any_failed,
                )
            } else {
                let test_specs = if use_tia {
                    tia_plan.commands.clone()
                } else {
                    baseline_test_specs.clone()
                };
                let (cmds, failed, dur, err) =
                    run_specs_recorded(wt_root, &test_specs, combo_target.as_deref());
                cell_recorded.extend(cmds);
                if cell_err.is_none() {
                    cell_err = err;
                }
                (1, Vec::new(), 1.0, dur, dur, failed && cell_err.is_none())
            };

        if let Some(ref dir) = combo_target {
            let _ = fs::remove_dir_all(dir);
        }

        let combo_failed = build_failed || test_failed;
        let recall_pct = if base_err.is_some() {
            None
        } else if base_failed {
            Some(if combo_failed { 100.0 } else { 0.0 })
        } else {
            Some(100.0)
        };

        let total_wall = build_wall_ms
            .saturating_add(test_wall_ms)
            .saturating_add(analysis_ms);
        let total_compute = build_wall_ms.saturating_add(test_compute_ms);

        let fallback_reasons = if use_tia {
            tia_plan.fallback_reasons.clone()
        } else if use_scope && let Some(ref sp) = scope_plan {
            sp.fallback_reasons.clone()
        } else {
            Vec::new()
        };

        cells.insert(
            combo.name.clone(),
            MatrixCellResult {
                combo: combo.name.clone(),
                selected_tests: selected_tests.len(),
                total_tests,
                reduction_pct,
                selection_mode: if use_tia { Some(tia_plan.mode) } else { None },
                scope_mode,
                affected_packages,
                total_packages,
                package_reduction_pct,
                should_run_ci,
                fallback_reasons,
                analysis_ms,
                cache_hit: (use_tia && tia_plan.cache_hit)
                    || (!use_tia && use_scope && scope_plan.as_ref().is_some_and(|s| s.cache_hit)),
                cache_delta_files: if use_tia {
                    tia_plan.cache_delta_files
                } else if use_scope {
                    scope_plan
                        .as_ref()
                        .map(|s| s.cache_delta_files)
                        .unwrap_or(0)
                } else {
                    0
                },
                cache_bytes: if use_tia || use_scope {
                    cache_bytes
                } else {
                    None
                },
                coverage_hits: if use_tia { tia_plan.coverage_hits } else { 0 },
                chosen_shards,
                split_boulder_files: split_boulders,
                predicted_skew_ratio: Some(live_skew),
                wall_clock_ms: Some(total_wall),
                compute_ms: Some(total_compute),
                baseline_failed: base_failed,
                combo_failed,
                recall_pct,
                commands_executed: cell_recorded,
                planned_commands: Vec::new(),
                error: cell_err,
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

/// Seeds per-test durations in `store` from real measured baseline command durations per package
/// so `--mode exec` sharding packs real heavy vs lightweight packages instead of uniform defaults.
fn seed_timings_from_baseline(
    store: &mut TimingStore,
    base_cmds: &[RecordedCommand],
    all_tests: &[TestUnit],
) {
    let mut pkg_ms: BTreeMap<(&str, &str), u64> = BTreeMap::new();
    for cmd in base_cmds {
        // Skip build-only `cargo check` / `go build` commands when seeding test durations.
        let is_build_cmd = cmd
            .args
            .first()
            .is_some_and(|a| a == "check" || a == "build");
        if is_build_cmd {
            continue;
        }
        *pkg_ms
            .entry((cmd.adapter_id.as_str(), cmd.package_id.as_str()))
            .or_insert(0) += cmd.duration_ms;
    }

    let mut tests_per_pkg: BTreeMap<(&str, &str), Vec<&TestUnit>> = BTreeMap::new();
    for t in all_tests {
        tests_per_pkg
            .entry((t.adapter.as_str(), t.package.as_str()))
            .or_default()
            .push(t);
    }

    let mut obs = Vec::new();
    for ((adapter, pkg), dur_ms) in pkg_ms {
        if let Some(tests) = tests_per_pkg.get(&(adapter, pkg))
            && !tests.is_empty()
        {
            let per_test = (dur_ms / tests.len() as u64).max(10);
            for t in tests {
                obs.push(TimingRecord {
                    test_name: t.id.as_str().to_owned(),
                    classname: Some(t.file.as_str().to_owned()),
                    duration_ms: per_test,
                    failed: false,
                });
            }
        }
    }
    if !obs.is_empty() {
        store.ingest(&obs);
    }
}

fn aggregate_summaries(
    combos: &[ModuleCombo],
    prs: &[PrMatrixRecord],
    mode: MatrixMode,
) -> Vec<MatrixRowSummary> {
    let baseline_walls: Vec<u64> = prs
        .iter()
        .filter_map(|p| p.cells.get("baseline").and_then(|c| c.wall_clock_ms))
        .collect();
    let baseline_computes: Vec<u64> = prs
        .iter()
        .filter_map(|p| p.cells.get("baseline").and_then(|c| c.compute_ms))
        .collect();
    let base_med_wall = (!baseline_walls.is_empty()).then(|| median_u64(&baseline_walls));
    let base_mean_wall = (!baseline_walls.is_empty()).then(|| mean_u64(&baseline_walls));
    let base_mean_compute = (!baseline_computes.is_empty()).then(|| mean_u64(&baseline_computes));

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

        let pkg_red_vals: Vec<f64> = cells
            .iter()
            .filter_map(|c| c.package_reduction_pct)
            .collect();
        let avg_package_reduction_pct = if pkg_red_vals.is_empty() {
            None
        } else {
            Some(round1(
                pkg_red_vals.iter().sum::<f64>() / pkg_red_vals.len() as f64,
            ))
        };

        let run_ci_vals: Vec<bool> = cells.iter().filter_map(|c| c.should_run_ci).collect();
        let skippable_pr_rate_pct = if run_ci_vals.is_empty() {
            None
        } else {
            let skippable = run_ci_vals.iter().filter(|&&r| !r).count();
            Some(round1(
                (skippable as f64 / run_ci_vals.len() as f64) * 100.0,
            ))
        };

        let scope_mode_vals: Vec<ScopeMode> = cells.iter().filter_map(|c| c.scope_mode).collect();
        let scope_fallback_rate_pct = if scope_mode_vals.is_empty() {
            None
        } else {
            let fb = scope_mode_vals
                .iter()
                .filter(|&&m| m == ScopeMode::FullFallback)
                .count();
            Some(round1((fb as f64 / scope_mode_vals.len() as f64) * 100.0))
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
        let med_analysis = median_u64(&analysis_vals);

        let wall_vals: Vec<u64> = cells.iter().filter_map(|c| c.wall_clock_ms).collect();
        let compute_vals: Vec<u64> = cells.iter().filter_map(|c| c.compute_ms).collect();
        let skew_vals: Vec<f64> = cells
            .iter()
            .filter_map(|c| c.predicted_skew_ratio)
            .collect();

        let med_wall = (!wall_vals.is_empty()).then(|| median_u64(&wall_vals));
        let avg_wall = (!wall_vals.is_empty()).then(|| mean_u64(&wall_vals));
        let med_compute = (!compute_vals.is_empty()).then(|| median_u64(&compute_vals));
        let avg_compute = (!compute_vals.is_empty()).then(|| mean_u64(&compute_vals));

        let wall_speedup = match (avg_wall, base_mean_wall, med_wall, base_med_wall) {
            (Some(aw), Some(bw), _, _) if aw > 0 && bw > 0 => Some(round2(bw as f64 / aw as f64)),
            (_, _, Some(mw), Some(bmw)) if mw > 0 && bmw > 0 => {
                Some(round2(bmw as f64 / mw as f64))
            }
            (Some(_), Some(_), _, _) => Some(1.0),
            _ => None,
        };
        let compute_saved = match (avg_compute, base_mean_compute) {
            (Some(ac), Some(bc)) if bc > 0 => {
                Some(round1(((bc as f64 - ac as f64) / bc as f64) * 100.0))
            }
            (Some(_), Some(_)) => Some(0.0),
            _ => None,
        };
        let avg_skew = if skew_vals.is_empty() {
            None
        } else {
            Some(round2(
                skew_vals.iter().sum::<f64>() / skew_vals.len() as f64,
            ))
        };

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

        let unexpected_failures = cells
            .iter()
            .filter(|c| !c.baseline_failed && c.combo_failed)
            .count();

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
            } else if mode == MatrixMode::Exec && unexpected_failures > 0 {
                disqualified = true;
                disqualification_reason = Some(format!(
                    "failed {unexpected_failures} PR(s) that baseline passed"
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
            avg_package_reduction_pct,
            skippable_pr_rate_pct,
            scope_fallback_rate_pct,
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

    let edited_test_files: Vec<&RepoRelPath> = if known_test_files.is_empty() {
        plan.changed_files
            .iter()
            .filter(|p| is_likely_test_path(p.as_str()) && !no_op_set.contains(p.as_str()))
            .collect()
    } else {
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

fn build_all_workspace_scope_specs(
    adapters: &[&dyn LanguageAdapter],
    workspaces: &[AdapterMatch],
    target: ScopeTarget,
    config: &CutlineConfig,
) -> Result<Vec<ExecSpec>, MatrixError> {
    let mut specs = Vec::new();
    for ws in workspaces {
        let Some(&adapter) = adapters.iter().find(|a| a.id() == ws.adapter_id) else {
            continue;
        };
        let built = adapter
            .build_scope_commands(ws, target, &[], &[], true, config)
            .map_err(|e| {
                MatrixError::Adapter(format!("scope command build for {}: {e}", ws.package_id))
            })?;
        specs.extend(built);
    }
    Ok(coalesce_scope_specs(specs))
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
    Ok(coalesce_scope_specs(specs))
}

fn prepare_base_cargo_target(
    repo_root: &Path,
    base_rev: &str,
    workspaces: &[AdapterMatch],
) -> PathBuf {
    let base_target = repo_root.join(".cutline").join("exec-base-target");
    let stamp_file = base_target.join(".cutline-base-rev");
    if let Ok(existing) = fs::read_to_string(&stamp_file)
        && existing.trim() == base_rev
    {
        return base_target;
    }

    // Warm-compile `base_rev` once in an isolated worktree so every combo starts from an
    // identical pre-PR cache (matching GitHub Actions `actions/cache` from `main`).
    let _ = fs::create_dir_all(&base_target);
    if let Ok(base_wt) = WorktreeGuard::create(repo_root, base_rev) {
        let mut cargo_roots: BTreeSet<String> = BTreeSet::new();
        for ws in workspaces {
            if ws.adapter_id == "rust" {
                let root = ws
                    .metadata
                    .get("cargo_workspace_root")
                    .cloned()
                    .unwrap_or_else(|| ".".to_owned());
                cargo_roots.insert(root);
            }
        }
        if cargo_roots.is_empty() {
            cargo_roots.insert(".".to_owned());
        }
        for rel_root in cargo_roots {
            let cwd = if rel_root == "." {
                base_wt.path().to_path_buf()
            } else {
                base_wt.path().join(rel_root)
            };
            let _ = Command::new("cargo")
                .current_dir(&cwd)
                .args(["test", "--workspace", "--no-run"])
                .env("CARGO_TARGET_DIR", &base_target)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        }
        let _ = fs::write(&stamp_file, base_rev);
    }
    base_target
}

fn clone_target_dir_cow(base_target: &Path, scratch_root: &Path, label: &str) -> Option<PathBuf> {
    let safe_label: String = label
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect();
    let dest = scratch_root.join(format!("target-{safe_label}"));
    if dest.exists() {
        let _ = fs::remove_dir_all(&dest);
    }
    if !base_target.exists() {
        let _ = fs::create_dir_all(&dest);
        return Some(dest);
    }
    // Use copy-on-write clone on macOS APFS (`cp -cR`) or Linux reflink (`cp -a --reflink=auto`)
    // so per-combo target isolation is near-instant with zero duplicate disk blocks.
    #[cfg(target_os = "macos")]
    let status = Command::new("cp")
        .args(["-cR"])
        .arg(base_target)
        .arg(&dest)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    #[cfg(not(target_os = "macos"))]
    let status = Command::new("cp")
        .args(["-a", "--reflink=auto"])
        .arg(base_target)
        .arg(&dest)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();

    match status {
        Ok(st) if st.success() => Some(dest),
        _ => {
            let _ = fs::create_dir_all(&dest);
            Some(dest)
        }
    }
}

fn run_specs_recorded(
    worktree_root: &Path,
    specs: &[ExecSpec],
    cargo_target_override: Option<&Path>,
) -> (Vec<RecordedCommand>, bool, u64, Option<String>) {
    let mut recorded = Vec::with_capacity(specs.len());
    let mut total_ms = 0u64;
    let mut any_failed = false;

    for spec in specs {
        let cwd = if spec.working_dir.is_root_marker() {
            worktree_root.to_path_buf()
        } else {
            worktree_root.join(spec.working_dir.to_path_buf())
        };
        let mut effective_args = spec.args.clone();
        // Disable Go's test-result cache in live benchmarks so subsequent combos never get fake
        // `(cached)` 0ms timings after baseline runs.
        if spec.program == "go"
            && effective_args.first().is_some_and(|a| a == "test")
            && !effective_args.iter().any(|a| a.starts_with("-count="))
        {
            effective_args.insert(1, "-count=1".to_owned());
        }
        let started = Instant::now();
        let mut cmd = Command::new(&spec.program);
        cmd.current_dir(&cwd)
            .args(&effective_args)
            .envs(&spec.env)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        // Prepend worktree-local `.venv/bin` and `node_modules/.bin` to PATH when present so
        // `pytest`, `vitest`, `jest`, and `ruff` resolve inside isolated worktrees.
        let mut extra_bins: Vec<PathBuf> = Vec::new();
        let venv_bin = worktree_root.join(".venv").join("bin");
        if venv_bin.is_dir() {
            extra_bins.push(venv_bin);
        }
        let nm_bin = worktree_root.join("node_modules").join(".bin");
        if nm_bin.is_dir() {
            extra_bins.push(nm_bin);
        }
        if !extra_bins.is_empty() {
            let mut paths = extra_bins;
            if let Some(existing) = std::env::var_os("PATH") {
                paths.extend(std::env::split_paths(&existing));
            }
            if let Ok(joined) = std::env::join_paths(paths) {
                cmd.env("PATH", joined);
            }
        }
        if spec.program == "cargo"
            && let Some(target_dir) = cargo_target_override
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
                    args: effective_args,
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
        // Populate untracked local dependency environments (`node_modules`, `.venv`) into the
        // detached worktree so JS/TS and Python test runners execute cleanly.
        // - `node_modules` uses CoW clone (`cp -cR` on macOS / `--reflink=auto` on Linux) because
        //   `pnpm` rejects symlinked `node_modules` ("workspace hoist directory is not a real directory").
        // - `.venv` uses a symlink because Python venvs embed absolute script paths and work cleanly via symlink.
        #[cfg(unix)]
        {
            let nm_src = repo_root.join("node_modules");
            let nm_dst = wt_path.join("node_modules");
            if nm_src.is_dir() && !nm_dst.exists() {
                #[cfg(target_os = "macos")]
                let copied = Command::new("cp")
                    .args(["-cR"])
                    .arg(&nm_src)
                    .arg(&nm_dst)
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status()
                    .is_ok_and(|s| s.success());
                #[cfg(not(target_os = "macos"))]
                let copied = Command::new("cp")
                    .args(["-a", "--reflink=auto"])
                    .arg(&nm_src)
                    .arg(&nm_dst)
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status()
                    .is_ok_and(|s| s.success());
                if !copied {
                    let _ = std::os::unix::fs::symlink(&nm_src, &nm_dst);
                }
            }
            let venv_src = repo_root.join(".venv");
            let venv_dst = wt_path.join(".venv");
            if venv_src.is_dir() && !venv_dst.exists() {
                let _ = std::os::unix::fs::symlink(&venv_src, &venv_dst);
            }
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

    fn scratch_root(&self) -> &Path {
        self._tempdir.path()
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
    fn builds_canonical_2_cubed_power_set() {
        let combos =
            build_power_set(&[MatrixModule::Shard, MatrixModule::Tia, MatrixModule::Scope]);
        let names: Vec<&str> = combos.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(
            names,
            vec![
                "baseline",
                "scope",
                "tia",
                "scope+tia",
                "shard",
                "scope+shard",
                "tia+shard",
                "scope+tia+shard"
            ]
        );
    }

    /// Guarded Honesty Invariant: StaticOnly replay summaries MUST emit `None` for wall-clock,
    /// compute, speedup, and shard skew (never fabricating synthetic Amdahl timings or 1.00x skew).
    #[test]
    fn replay_summary_keeps_all_wall_clock_and_skew_fields_strictly_none() {
        let combos = build_power_set(&[MatrixModule::Scope, MatrixModule::Tia]);
        let mut cells = BTreeMap::new();
        for combo in &combos {
            cells.insert(
                combo.name.clone(),
                MatrixCellResult {
                    combo: combo.name.clone(),
                    selected_tests: if combo.has(MatrixModule::Tia) { 2 } else { 10 },
                    total_tests: 10,
                    reduction_pct: if combo.has(MatrixModule::Tia) {
                        80.0
                    } else {
                        0.0
                    },
                    selection_mode: combo
                        .has(MatrixModule::Tia)
                        .then_some(SelectionMode::Selected),
                    scope_mode: combo.has(MatrixModule::Scope).then_some(ScopeMode::Scoped),
                    affected_packages: combo.has(MatrixModule::Scope).then_some(1),
                    total_packages: 4,
                    package_reduction_pct: combo.has(MatrixModule::Scope).then_some(75.0),
                    should_run_ci: combo.has(MatrixModule::Scope).then_some(true),
                    fallback_reasons: Vec::new(),
                    analysis_ms: 40,
                    cache_hit: true,
                    cache_delta_files: 1,
                    cache_bytes: Some(2048),
                    coverage_hits: 0,
                    chosen_shards: 1,
                    split_boulder_files: Vec::new(),
                    predicted_skew_ratio: None,
                    wall_clock_ms: None,
                    compute_ms: None,
                    baseline_failed: false,
                    combo_failed: false,
                    recall_pct: Some(100.0),
                    commands_executed: Vec::new(),
                    planned_commands: Vec::new(),
                    error: None,
                },
            );
        }
        let prs = vec![PrMatrixRecord {
            base_sha: "aaa".to_owned(),
            head_sha: "bbb".to_owned(),
            label: "replay PR".to_owned(),
            changed_files_count: 1,
            cells,
        }];
        let summaries = aggregate_summaries(&combos, &prs, MatrixMode::Replay);
        for row in &summaries {
            assert_eq!(row.median_wall_clock_ms, None);
            assert_eq!(row.mean_wall_clock_ms, None);
            assert_eq!(row.median_compute_ms, None);
            assert_eq!(row.mean_compute_ms, None);
            assert_eq!(row.wall_clock_speedup_vs_baseline, None);
            assert_eq!(row.compute_saved_pct, None);
            assert_eq!(row.avg_skew_ratio, None);
        }
        let scope_row = summaries.iter().find(|r| r.combo == "scope").unwrap();
        assert_eq!(scope_row.avg_package_reduction_pct, Some(75.0));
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
                scope_mode: None,
                affected_packages: None,
                total_packages: 1,
                package_reduction_pct: None,
                should_run_ci: None,
                fallback_reasons: Vec::new(),
                analysis_ms: 0,
                cache_hit: false,
                cache_delta_files: 0,
                cache_bytes: None,
                coverage_hits: 0,
                chosen_shards: 1,
                split_boulder_files: Vec::new(),
                predicted_skew_ratio: Some(1.0),
                wall_clock_ms: Some(10_000),
                compute_ms: Some(10_000),
                baseline_failed: true,
                combo_failed: true,
                recall_pct: Some(100.0),
                commands_executed: Vec::new(),
                planned_commands: Vec::new(),
                error: None,
            },
        );
        cells.insert(
            "tia".to_owned(),
            MatrixCellResult {
                combo: "tia".to_owned(),
                selected_tests: 1,
                total_tests: 10,
                reduction_pct: 90.0,
                selection_mode: Some(SelectionMode::Selected),
                scope_mode: None,
                affected_packages: None,
                total_packages: 1,
                package_reduction_pct: None,
                should_run_ci: None,
                fallback_reasons: Vec::new(),
                analysis_ms: 50,
                cache_hit: true,
                cache_delta_files: 1,
                cache_bytes: Some(1024),
                coverage_hits: 0,
                chosen_shards: 1,
                split_boulder_files: Vec::new(),
                predicted_skew_ratio: Some(1.0),
                wall_clock_ms: Some(500),
                compute_ms: Some(500),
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

    /// Guarded invariant: a combo that fails a PR the baseline passed MUST be disqualified
    /// (preventing a fast-failing broken strategy from winning `safe_winner`).
    #[test]
    fn disqualifies_combo_that_fails_a_passing_baseline_pr() {
        let combos = build_power_set(&[MatrixModule::Scope]);
        let mut cells = BTreeMap::new();
        cells.insert(
            "baseline".to_owned(),
            MatrixCellResult {
                combo: "baseline".to_owned(),
                selected_tests: 10,
                total_tests: 10,
                reduction_pct: 0.0,
                selection_mode: None,
                scope_mode: None,
                affected_packages: None,
                total_packages: 2,
                package_reduction_pct: None,
                should_run_ci: None,
                fallback_reasons: Vec::new(),
                analysis_ms: 0,
                cache_hit: false,
                cache_delta_files: 0,
                cache_bytes: None,
                coverage_hits: 0,
                chosen_shards: 1,
                split_boulder_files: Vec::new(),
                predicted_skew_ratio: Some(1.0),
                wall_clock_ms: Some(10_000),
                compute_ms: Some(10_000),
                baseline_failed: false,
                combo_failed: false,
                recall_pct: Some(100.0),
                commands_executed: Vec::new(),
                planned_commands: Vec::new(),
                error: None,
            },
        );
        cells.insert(
            "scope".to_owned(),
            MatrixCellResult {
                combo: "scope".to_owned(),
                selected_tests: 10,
                total_tests: 10,
                reduction_pct: 0.0,
                selection_mode: None,
                scope_mode: Some(ScopeMode::Scoped),
                affected_packages: Some(1),
                total_packages: 2,
                package_reduction_pct: Some(50.0),
                should_run_ci: Some(true),
                fallback_reasons: Vec::new(),
                analysis_ms: 20,
                cache_hit: true,
                cache_delta_files: 1,
                cache_bytes: Some(1024),
                coverage_hits: 0,
                chosen_shards: 1,
                split_boulder_files: Vec::new(),
                predicted_skew_ratio: Some(1.0),
                wall_clock_ms: Some(50),
                compute_ms: Some(50),
                baseline_failed: false,
                combo_failed: true,
                recall_pct: Some(100.0),
                commands_executed: Vec::new(),
                planned_commands: Vec::new(),
                error: None,
            },
        );
        let prs = vec![PrMatrixRecord {
            base_sha: "aaa".to_owned(),
            head_sha: "bbb".to_owned(),
            label: "passing PR".to_owned(),
            changed_files_count: 1,
            cells,
        }];
        let summaries = aggregate_summaries(&combos, &prs, MatrixMode::Exec);
        let scope_row = summaries.iter().find(|r| r.combo == "scope").unwrap();
        assert!(scope_row.disqualified);
        assert!(
            scope_row
                .disqualification_reason
                .as_deref()
                .unwrap_or("")
                .contains("baseline passed")
        );
    }
}
