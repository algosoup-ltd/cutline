//! `O(1)` goal-driven evaluation (`--goals baseline,time[,compute,safe]`) using Layer 2
//! `cutline_optimise::plan_pr_optimise_from_inputs` dynamically per PR.

use crate::exec_worktree::{clone_target_dir_cow, run_specs_recorded};
use crate::{
    MatrixError, MatrixRequest, build_workspace_specs, compute_coedited_test_recall,
    compute_live_skew,
};
use cutline_core::adapter_contract::{AdapterMatch, CommandBuildOptions, ExecSpec};
use cutline_core::graph_ir::TestUnit;
use cutline_core::matrix_report::MatrixCellResult;
use cutline_core::optimise_plan::{ModuleId, OptimiseGoal, RepoOptimiseProfile};
use cutline_core::scope_plan::ScopePlan;
use cutline_core::selection_plan::{SelectionMode, SelectionPlan};
use cutline_optimise::{plan_pr_optimise_from_inputs, resolve_candidate_pool};
use cutline_shard::TimingStore;
use std::fs;
use std::path::Path;

/// Evaluates one dynamic `OptimiseGoal` (`time`, `compute`, or `safe`) on a PR in `StaticOnly`
/// replay mode using the already-computed `scope_plan`, `tia_plan`, and `all_tests`.
#[allow(clippy::too_many_arguments)]
pub(crate) fn evaluate_goal_replay_cell(
    goal: OptimiseGoal,
    req: &MatrixRequest<'_>,
    profile: Option<&RepoOptimiseProfile>,
    scope_plan: Option<&ScopePlan>,
    tia_plan: &SelectionPlan,
    all_tests: &[TestUnit],
    total_tests: usize,
    total_packages: usize,
    cache_bytes: Option<u64>,
    timing_store: &TimingStore,
) -> MatrixCellResult {
    let pool = resolve_candidate_pool(goal, req.config, profile);
    let opt = plan_pr_optimise_from_inputs(
        &tia_plan.base_rev,
        &tia_plan.head_rev,
        &pool,
        scope_plan.cloned(),
        Some(tia_plan.clone()),
        all_tests,
        timing_store,
        req.shard_sizing,
        req.shard_options,
        tia_plan.analysis_ms,
    );

    let active_modules: Vec<String> = opt
        .active_modules
        .iter()
        .map(|m| m.as_str().to_owned())
        .collect();
    let use_tia = opt.active_modules.contains(&ModuleId::Tia);
    let use_scope = opt.active_modules.contains(&ModuleId::Scope);

    let selected_count = if !opt.should_run_ci {
        0
    } else if use_tia {
        tia_plan.selected_tests.len()
    } else {
        total_tests
    };
    let (_, reduction_pct) = SelectionPlan::compute_reduction(selected_count, total_tests);

    let (chosen_shards, split_boulders) = match &opt.shard_plan {
        Some(sp) => (sp.chosen_shards, sp.split_boulder_files.clone()),
        None => (1, Vec::new()),
    };

    let (scope_mode, affected_packages, package_reduction_pct, should_run_ci) =
        if use_scope && let Some(ref sp) = opt.scope_plan {
            (
                Some(sp.mode),
                Some(sp.affected_packages.len()),
                Some(sp.package_reduction_pct),
                Some(sp.should_run_ci),
            )
        } else {
            (None, None, None, Some(opt.should_run_ci))
        };

    let mut planned_cmds = Vec::new();
    if opt.should_run_ci {
        if use_scope && let Some(ref sp) = opt.scope_plan {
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
    }

    let coedited_recall = if use_tia || !opt.should_run_ci {
        compute_coedited_test_recall(tia_plan, all_tests)
    } else {
        Some(100.0)
    };

    MatrixCellResult {
        combo: goal.as_str().to_owned(),
        selected_tests: selected_count,
        total_tests,
        reduction_pct,
        selection_mode: if pool.allows(ModuleId::Tia) {
            Some(tia_plan.mode)
        } else {
            None
        },
        scope_mode,
        affected_packages,
        total_packages,
        package_reduction_pct,
        should_run_ci,
        fallback_reasons: if pool.allows(ModuleId::Tia) {
            tia_plan.fallback_reasons.clone()
        } else {
            Vec::new()
        },
        analysis_ms: opt.analysis_ms,
        cache_hit: tia_plan.cache_hit,
        cache_delta_files: tia_plan.cache_delta_files,
        cache_bytes,
        coverage_hits: if use_tia { tia_plan.coverage_hits } else { 0 },
        chosen_shards,
        split_boulder_files: split_boulders,
        predicted_skew_ratio: None,
        wall_clock_ms: None,
        compute_ms: None,
        baseline_failed: false,
        combo_failed: false,
        recall_pct: coedited_recall,
        commands_executed: Vec::new(),
        planned_commands: planned_cmds,
        active_modules,
        decision_summary: Some(opt.decision_summary),
        decision_ms: Some(opt.decision_ms),
        error: None,
    }
}

/// Evaluates one dynamic `OptimiseGoal` (`time`, `compute`, or `safe`) on a PR in `MeasuredLive`
/// `--mode exec` — executing ONLY the modules Layer 2 activated on THIS PR.
#[allow(clippy::too_many_arguments)]
pub(crate) fn evaluate_goal_exec_cell(
    goal: OptimiseGoal,
    req: &MatrixRequest<'_>,
    wt_root: &Path,
    scratch_root: &Path,
    workspaces: &[AdapterMatch],
    profile: Option<&RepoOptimiseProfile>,
    scope_plan: Option<&ScopePlan>,
    tia_plan: &SelectionPlan,
    all_tests: &[TestUnit],
    full_build_specs: &[ExecSpec],
    base_cargo_target: Option<&Path>,
    base_failed: bool,
    total_tests: usize,
    total_packages: usize,
    cache_bytes: Option<u64>,
    live_timing_store: &TimingStore,
) -> Result<MatrixCellResult, MatrixError> {
    let pool = resolve_candidate_pool(goal, req.config, profile);
    let opt = plan_pr_optimise_from_inputs(
        &tia_plan.base_rev,
        &tia_plan.head_rev,
        &pool,
        scope_plan.cloned(),
        Some(tia_plan.clone()),
        all_tests,
        live_timing_store,
        req.shard_sizing,
        req.shard_options,
        tia_plan.analysis_ms,
    );

    let active_modules: Vec<String> = opt
        .active_modules
        .iter()
        .map(|m| m.as_str().to_owned())
        .collect();
    let use_scope = opt.active_modules.contains(&ModuleId::Scope);
    let use_tia = opt.active_modules.contains(&ModuleId::Tia);

    // Non-runtime / docs-only PR short-circuit: 0 builds, 0 tests, 0 compute!
    if !opt.should_run_ci {
        let total_wall = opt.analysis_ms.saturating_add(opt.decision_ms);
        let (scope_mode, affected_packages, package_reduction_pct) = match &opt.scope_plan {
            Some(sp) => (
                Some(sp.mode),
                Some(sp.affected_packages.len()),
                Some(sp.package_reduction_pct),
            ),
            None => (None, Some(0), Some(100.0)),
        };
        return Ok(MatrixCellResult {
            combo: goal.as_str().to_owned(),
            selected_tests: 0,
            total_tests,
            reduction_pct: 100.0,
            selection_mode: Some(tia_plan.mode),
            scope_mode,
            affected_packages,
            total_packages,
            package_reduction_pct,
            should_run_ci: Some(false),
            fallback_reasons: Vec::new(),
            analysis_ms: opt.analysis_ms,
            cache_hit: tia_plan.cache_hit,
            cache_delta_files: tia_plan.cache_delta_files,
            cache_bytes,
            coverage_hits: 0,
            chosen_shards: 1,
            split_boulder_files: Vec::new(),
            predicted_skew_ratio: Some(1.0),
            wall_clock_ms: Some(total_wall),
            compute_ms: Some(0),
            baseline_failed: base_failed,
            combo_failed: false,
            recall_pct: Some(if base_failed { 0.0 } else { 100.0 }),
            commands_executed: Vec::new(),
            planned_commands: Vec::new(),
            active_modules,
            decision_summary: Some(opt.decision_summary),
            decision_ms: Some(opt.decision_ms),
            error: None,
        });
    }

    let combo_target =
        base_cargo_target.and_then(|base| clone_target_dir_cow(base, scratch_root, goal.as_str()));

    let mut cell_recorded = Vec::new();
    let mut build_wall_ms = 0u64;
    let mut build_failed = false;
    let mut cell_err: Option<String> = None;

    // Phase A: Scoped build if `Scope` is active, else full workspace build (e.g. `safe` goal).
    let build_specs: &[ExecSpec] = if use_scope {
        opt.scope_plan
            .as_ref()
            .map(|sp| sp.build_commands.as_slice())
            .unwrap_or(&[])
    } else {
        full_build_specs
    };
    if !build_specs.is_empty() {
        let (b_cmds, b_failed, b_dur, b_err) =
            run_specs_recorded(wt_root, build_specs, combo_target.as_deref());
        cell_recorded.extend(b_cmds);
        build_wall_ms = b_dur;
        build_failed = b_failed && b_err.is_none();
        cell_err = b_err;
    }

    let selected_tests: &[TestUnit] = if use_tia {
        &tia_plan.selected_tests
    } else {
        all_tests
    };
    let (_, reduction_pct) = SelectionPlan::compute_reduction(selected_tests.len(), total_tests);

    // Phase B: Test execution — sharded if Layer 2 activated >= 2 shards, else 1 runner.
    // Safety invariant for `safe` goal: Rust filtered `cargo test -- <filter>` omits doctests,
    // so `safe` runs full-suite commands on Rust workspaces rather than dropping doctests.
    let rust_safe_guard =
        goal == OptimiseGoal::Safe && workspaces.iter().any(|w| w.adapter_id == "rust");
    let (chosen_shards, split_boulders, live_skew, test_wall_ms, test_compute_ms, test_failed) =
        if !rust_safe_guard
            && let Some(ref shard_plan) = opt.shard_plan
            && shard_plan.chosen_shards > 1
        {
            let build_opts =
                CommandBuildOptions::for_shard(shard_plan.split_boulder_files.clone(), true);
            let mut shard_durations = Vec::new();
            let mut any_failed = false;

            for shard in &shard_plan.shards {
                if shard.tests.is_empty() {
                    shard_durations.push(0);
                    continue;
                }
                let specs = build_workspace_specs(
                    req.adapters,
                    workspaces,
                    &shard.tests,
                    all_tests,
                    &build_opts,
                    req.config,
                )?;
                let shard_tag = format!("{}-s{}", goal.as_str(), shard.index);
                let shard_target = base_cargo_target
                    .and_then(|base| clone_target_dir_cow(base, scratch_root, &shard_tag));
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
            let max_shard = shard_durations.iter().copied().max().unwrap_or(0);
            let sum_shards: u64 = shard_durations.iter().copied().sum();
            let skew = compute_live_skew(&shard_durations);
            (
                shard_plan.chosen_shards,
                shard_plan.split_boulder_files.clone(),
                skew,
                max_shard,
                sum_shards,
                any_failed,
            )
        } else {
            let run_all = !use_tia || tia_plan.mode == SelectionMode::FullFallback;
            let opts = if run_all {
                CommandBuildOptions::full_suite()
            } else {
                CommandBuildOptions::subset()
            };
            let specs = if !run_all && selected_tests.is_empty() {
                Vec::new()
            } else {
                build_workspace_specs(
                    req.adapters,
                    workspaces,
                    selected_tests,
                    all_tests,
                    &opts,
                    req.config,
                )?
            };
            if specs.is_empty() {
                (1, Vec::new(), 1.0, 0, 0, false)
            } else {
                let (cmds, failed, dur, err) =
                    run_specs_recorded(wt_root, &specs, combo_target.as_deref());
                cell_recorded.extend(cmds);
                if cell_err.is_none() {
                    cell_err = err;
                }
                (1, Vec::new(), 1.0, dur, dur, failed && cell_err.is_none())
            }
        };

    if let Some(ref ct) = combo_target {
        let _ = fs::remove_dir_all(ct);
    }

    let combo_failed = (build_failed || test_failed) && cell_err.is_none();
    let recall_pct = if base_failed {
        Some(if combo_failed { 100.0 } else { 0.0 })
    } else {
        Some(100.0)
    };

    let (scope_mode, affected_packages, package_reduction_pct) =
        if use_scope && let Some(ref sp) = opt.scope_plan {
            (
                Some(sp.mode),
                Some(sp.affected_packages.len()),
                Some(sp.package_reduction_pct),
            )
        } else {
            (None, None, None)
        };

    let total_wall = build_wall_ms
        .saturating_add(test_wall_ms)
        .saturating_add(opt.analysis_ms)
        .saturating_add(opt.decision_ms);
    let total_compute = build_wall_ms.saturating_add(test_compute_ms);

    Ok(MatrixCellResult {
        combo: goal.as_str().to_owned(),
        selected_tests: selected_tests.len(),
        total_tests,
        reduction_pct,
        selection_mode: if pool.allows(ModuleId::Tia) {
            Some(tia_plan.mode)
        } else {
            None
        },
        scope_mode,
        affected_packages,
        total_packages,
        package_reduction_pct,
        should_run_ci: Some(true),
        fallback_reasons: if pool.allows(ModuleId::Tia) {
            tia_plan.fallback_reasons.clone()
        } else {
            Vec::new()
        },
        analysis_ms: opt.analysis_ms,
        cache_hit: tia_plan.cache_hit,
        cache_delta_files: tia_plan.cache_delta_files,
        cache_bytes,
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
        active_modules,
        decision_summary: Some(opt.decision_summary),
        decision_ms: Some(opt.decision_ms),
        error: cell_err,
    })
}
