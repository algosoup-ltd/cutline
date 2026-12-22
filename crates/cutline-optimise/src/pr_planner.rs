//! Layer 2 per-PR dynamic planner (`< 1 ms` routing overhead on top of shared graph + timings).
//!
//! Evaluates the exact PR diff once and activates only the modules (`scope`, `tia`, `shard`)
//! that actually help *this* PR under the requested `OptimiseGoal`:
//! - Docs/metadata-only PR -> `scope` short-circuits CI (`0` builds, `0` tests, `0` shards).
//! - Small code PR (TIA leaves a few fast tests) -> `scope + tia`, `shard` turned OFF (`1` runner).
//! - Full-fallback PR (lockfile/workflow/config) -> `tia` steps aside safely, `shard` turns ON.
//! - Heavy multi-package code PR -> `scope + tia + shard` all fire together.

use crate::OptimiseError;
use crate::capability::{CandidatePool, resolve_candidate_pool};
use crate::profile_store::load_profile;
use cutline_core::adapter_contract::LanguageAdapter;
use cutline_core::cutline_config::CutlineConfig;
use cutline_core::graph_ir::TestUnit;
use cutline_core::optimise_plan::{
    ModuleDecision, ModuleId, OPTIMISE_PLAN_SCHEMA_VERSION, OptimiseGoal, PrOptimisePlan,
    RepoOptimiseProfile,
};
use cutline_core::scope_plan::{ScopeMode, ScopePlan, ScopeTarget};
use cutline_core::selection_plan::{SelectionMode, SelectionPlan};
use cutline_core::shard_plan::ShardPlan;
use cutline_graph::git_diff_reader::GitDiffReader;
use cutline_scope::{ScopeRequest, analyse_scope};
use cutline_shard::{
    ShardPackOptions, ShardSizing, TimingLoadOutcome, TimingStore, pack_shards_with_options,
};
use cutline_tia::{AnalyseRequest, analyse_impact_with_inventory};
use std::path::{Path, PathBuf};
use std::time::Instant;

pub struct PrOptimiseRequest<'a> {
    pub repo_root: &'a Path,
    pub base_rev: &'a str,
    pub head_rev: &'a str,
    pub goal: OptimiseGoal,
    pub scope_target: ScopeTarget,
    pub cache_path: Option<PathBuf>,
    pub update_cache: bool,
    pub timings_path: Option<PathBuf>,
    pub package_filter: Option<&'a str>,
    pub workflow_file: Option<&'a str>,
    pub target_seconds: Option<u64>,
    pub min_shards: Option<usize>,
    pub max_shards: Option<usize>,
    pub boot_seconds: Option<u64>,
    pub profile_override: Option<&'a RepoOptimiseProfile>,
    pub config: &'a CutlineConfig,
    pub adapters: &'a [&'a dyn LanguageAdapter],
}

/// Runs Layer 2 per-PR optimisation end-to-end against `repo_root` (`base_rev..head_rev`),
/// sharing the binary graph cache across `tia` and `scope` so Tree-sitter never parses twice.
pub fn plan_pr_optimise(req: &PrOptimiseRequest<'_>) -> Result<PrOptimisePlan, OptimiseError> {
    let loaded_profile = match req.profile_override {
        Some(p) => Some(p.clone()),
        None => load_profile(req.repo_root)?,
    };
    let pool = resolve_candidate_pool(req.goal, req.config, loaded_profile.as_ref());

    let timing_store = load_timing_store(req.repo_root, req.timings_path.as_deref());

    let effective_cache = req
        .cache_path
        .clone()
        .or_else(|| Some(req.repo_root.join(".cutline").join("graph.bin.zst")));

    let analysis_started = Instant::now();

    // Resolve base and head commits ONCE so TIA and Scope always evaluate the exact same SHAs.
    let resolved_base = GitDiffReader::resolve_commit(req.repo_root, req.base_rev)
        .unwrap_or_else(|_| req.base_rev.to_owned());
    let resolved_head = GitDiffReader::resolve_commit(req.repo_root, req.head_rev)
        .unwrap_or_else(|_| req.head_rev.to_owned());

    // Shared graph pass: run TIA first (updating cache if requested) when TIA is allowed or when
    // we need the test inventory for sharding; then Scope reuses the exact warm snapshot at head.
    let mut tia_plan: Option<SelectionPlan> = None;
    let mut all_tests: Vec<TestUnit> = Vec::new();

    if pool.allows(ModuleId::Tia) {
        let (plan, inventory) = analyse_impact_with_inventory(&AnalyseRequest {
            repo_root: req.repo_root,
            base_rev: &resolved_base,
            head_rev: &resolved_head,
            cache_path: effective_cache.clone(),
            update_cache: req.update_cache,
            package_filter: req.package_filter,
            workflow_file: req.workflow_file,
            config: req.config,
            adapters: req.adapters,
        })?;
        all_tests = inventory;
        tia_plan = Some(plan);
    } else if pool.allows(ModuleId::Shard) {
        // Need full test inventory for `safe` goal or when TIA is disabled by repo profile.
        let (_plan, inventory) = analyse_impact_with_inventory(&AnalyseRequest {
            repo_root: req.repo_root,
            base_rev: &resolved_base,
            head_rev: &resolved_head,
            cache_path: effective_cache.clone(),
            update_cache: req.update_cache,
            package_filter: req.package_filter,
            workflow_file: req.workflow_file,
            config: req.config,
            adapters: req.adapters,
        })?;
        all_tests = inventory;
    }

    let scope_plan: Option<ScopePlan> = if pool.allows(ModuleId::Scope) {
        let sp = analyse_scope(&ScopeRequest {
            repo_root: req.repo_root,
            base_rev: &resolved_base,
            head_rev: &resolved_head,
            target: req.scope_target,
            cache_path: effective_cache,
            // Only update cache here if TIA didn't already persist it above.
            update_cache: req.update_cache && tia_plan.is_none() && all_tests.is_empty(),
            package_filter: req.package_filter,
            workflow_file: req.workflow_file,
            config: req.config,
            adapters: req.adapters,
        })?;
        Some(sp)
    } else {
        None
    };

    let analysis_ms = analysis_started.elapsed().as_millis() as u64;

    let target_seconds = req
        .target_seconds
        .unwrap_or(req.config.optimise.target_seconds);
    let min_shards = req.min_shards.unwrap_or(req.config.optimise.min_shards);
    let max_shards = req.max_shards.unwrap_or(req.config.optimise.max_shards);
    let boot_seconds = req.boot_seconds.unwrap_or(req.config.shard_boot_seconds);
    let shard_options = ShardPackOptions {
        boot_overhead_ms: boot_seconds.saturating_mul(1000),
        boulder_ratio: req.config.shard_boulder_ratio,
        min_marginal_gain_pct: req.config.shard_min_marginal_gain_pct,
    };

    Ok(plan_pr_optimise_from_inputs(
        &resolved_base,
        &resolved_head,
        &pool,
        scope_plan,
        tia_plan,
        &all_tests,
        &timing_store,
        ShardSizing::Auto {
            target_seconds,
            min_shards,
            max_shards,
        },
        shard_options,
        analysis_ms,
    ))
}

/// Pure in-memory Layer 2 routing decision (`< 1 ms`), shared directly by both `cutline optimise`
/// and `cutline matrix --goals` so benchmark evaluations and production CLI make identical calls
/// with zero duplicate parsing.
#[allow(clippy::too_many_arguments)]
pub fn plan_pr_optimise_from_inputs(
    base_rev: &str,
    head_rev: &str,
    pool: &CandidatePool,
    scope_plan: Option<ScopePlan>,
    tia_plan: Option<SelectionPlan>,
    all_tests: &[TestUnit],
    timing_store: &TimingStore,
    shard_sizing: ShardSizing,
    shard_options: ShardPackOptions,
    analysis_ms: u64,
) -> PrOptimisePlan {
    let decision_started = Instant::now();
    let mut decisions = pool.pre_pr_exclusions.clone();
    let mut active_modules: Vec<ModuleId> = Vec::new();

    // Rule A: Non-runtime / docs-only short-circuit via `scope`.
    if pool.allows(ModuleId::Scope)
        && let Some(ref sp) = scope_plan
        && !sp.should_run_ci
    {
        active_modules.push(ModuleId::Scope);
        decisions.push(ModuleDecision {
            module: ModuleId::Scope,
            enabled: true,
            reason: "docs/metadata-only PR -> skipped builds and tests".to_owned(),
        });
        if pool.allows(ModuleId::Tia) {
            decisions.push(ModuleDecision {
                module: ModuleId::Tia,
                enabled: false,
                reason: "skipped: docs/metadata-only PR needs 0 tests".to_owned(),
            });
        }
        if pool.allows(ModuleId::Shard) {
            decisions.push(ModuleDecision {
                module: ModuleId::Shard,
                enabled: false,
                reason: "skipped: 0 tests to shard".to_owned(),
            });
        }
        let decision_ms = decision_started.elapsed().as_millis() as u64;
        return PrOptimisePlan {
            schema_version: OPTIMISE_PLAN_SCHEMA_VERSION,
            goal: pool.goal,
            base_rev: base_rev.to_owned(),
            head_rev: head_rev.to_owned(),
            should_run_ci: false,
            active_modules,
            decisions,
            decision_summary: "scope only (docs-only PR -> skipped build & tests)".to_owned(),
            scope_plan,
            selection_plan: None,
            shard_plan: None,
            analysis_ms,
            decision_ms,
        };
    }

    // Rule B: `scope` on code PRs.
    let mut scope_note: Option<String> = None;
    if pool.allows(ModuleId::Scope)
        && let Some(ref sp) = scope_plan
    {
        active_modules.push(ModuleId::Scope);
        let reason = match sp.mode {
            ScopeMode::FullFallback => {
                "active (safety fallback -> checking all packages)".to_owned()
            }
            ScopeMode::Scoped if sp.skipped_packages > 0 => format!(
                "active ({}/{} packages affected, {:.0}% skipped)",
                sp.affected_packages.len(),
                sp.total_packages,
                sp.package_reduction_pct
            ),
            ScopeMode::Scoped => format!(
                "active (all {}/{} packages touched on this PR)",
                sp.affected_packages.len(),
                sp.total_packages
            ),
        };
        scope_note = Some(reason.clone());
        decisions.push(ModuleDecision {
            module: ModuleId::Scope,
            enabled: true,
            reason,
        });
    }

    // Rule C: `tia` on code PRs (falls back cleanly without hiding full-suite runs).
    let mut tia_fallback_note: Option<String> = None;
    let tests_for_sharding: &[TestUnit] = if pool.allows(ModuleId::Tia)
        && let Some(ref tp) = tia_plan
    {
        if tp.mode == SelectionMode::FullFallback {
            let reason = format!(
                "safety fallback ({} -> running full suite of {} tests)",
                summarise_fallback_reasons(&tp.fallback_reasons),
                tp.total_discovered_tests
            );
            tia_fallback_note = Some(reason.clone());
            decisions.push(ModuleDecision {
                module: ModuleId::Tia,
                enabled: false,
                reason,
            });
            all_tests
        } else {
            active_modules.push(ModuleId::Tia);
            decisions.push(ModuleDecision {
                module: ModuleId::Tia,
                enabled: true,
                reason: format!(
                    "selected {}/{} tests ({:.1}% skipped)",
                    tp.selected_tests.len(),
                    tp.total_discovered_tests,
                    tp.reduction_pct
                ),
            });
            &tp.selected_tests
        }
    } else {
        all_tests
    };

    // Rule D: Boot-aware per-PR `shard` gate (`< 0.2 ms` in-memory LPT packing).
    let mut final_shard_plan: Option<ShardPlan> = None;
    let mut shard_note: Option<String> = None;
    if pool.allows(ModuleId::Shard) {
        if tests_for_sharding.is_empty() {
            let msg = "shard turned off: 0 tests selected".to_owned();
            shard_note = Some(msg.clone());
            decisions.push(ModuleDecision {
                module: ModuleId::Shard,
                enabled: false,
                reason: msg,
            });
        } else {
            let sp = pack_shards_with_options(
                tests_for_sharding,
                timing_store,
                shard_sizing,
                shard_options,
            );
            if sp.chosen_shards <= 1 {
                let est_s = sp.metrics.total_estimated_ms as f64 / 1000.0;
                let boot_s = shard_options.boot_overhead_ms as f64 / 1000.0;
                let msg = format!(
                    "shard turned off: {} tests (~{est_s:.1}s) does not beat {boot_s:.0}s boot",
                    tests_for_sharding.len()
                );
                shard_note = Some(msg.clone());
                decisions.push(ModuleDecision {
                    module: ModuleId::Shard,
                    enabled: false,
                    reason: msg,
                });
            } else {
                active_modules.push(ModuleId::Shard);
                let msg = format!(
                    "active ({} shards, est max {:.1}s/shard)",
                    sp.chosen_shards,
                    sp.metrics.max_shard_ms as f64 / 1000.0
                );
                shard_note = Some(format!("{} shards", sp.chosen_shards));
                decisions.push(ModuleDecision {
                    module: ModuleId::Shard,
                    enabled: true,
                    reason: msg,
                });
                final_shard_plan = Some(sp);
            }
        }
    }

    let decision_summary = build_decision_summary(
        &active_modules,
        tia_fallback_note.as_deref(),
        shard_note.as_deref(),
        scope_note.as_deref(),
    );
    let decision_ms = decision_started.elapsed().as_millis() as u64;

    PrOptimisePlan {
        schema_version: OPTIMISE_PLAN_SCHEMA_VERSION,
        goal: pool.goal,
        base_rev: base_rev.to_owned(),
        head_rev: head_rev.to_owned(),
        should_run_ci: true,
        active_modules,
        decisions,
        decision_summary,
        scope_plan,
        selection_plan: if pool.allows(ModuleId::Tia) {
            tia_plan
        } else {
            None
        },
        shard_plan: final_shard_plan,
        analysis_ms,
        decision_ms,
    }
}

fn build_decision_summary(
    active: &[ModuleId],
    tia_fallback_note: Option<&str>,
    shard_note: Option<&str>,
    _scope_note: Option<&str>,
) -> String {
    let head = if active.is_empty() {
        "full suite (1 runner)".to_owned()
    } else {
        active
            .iter()
            .map(|m| m.as_str())
            .collect::<Vec<_>>()
            .join(" + ")
    };

    let mut notes = Vec::new();
    if let Some(fb) = tia_fallback_note {
        notes.push(fb.to_owned());
    }
    if let Some(sn) = shard_note {
        notes.push(sn.to_owned());
    }
    if notes.is_empty() {
        head
    } else {
        format!("{head} ({})", notes.join("; "))
    }
}

fn summarise_fallback_reasons(reasons: &[cutline_core::selection_plan::FallbackReason]) -> String {
    if reasons.is_empty() {
        return "global trigger".to_owned();
    }
    let first = &reasons[0];
    match first {
        cutline_core::selection_plan::FallbackReason::WorkflowChanged { .. } => {
            "CI workflow changed".to_owned()
        }
        cutline_core::selection_plan::FallbackReason::LockfileChanged { .. } => {
            "lockfile changed".to_owned()
        }
        cutline_core::selection_plan::FallbackReason::GlobalConfigChanged { .. } => {
            "global config changed".to_owned()
        }
        cutline_core::selection_plan::FallbackReason::MigrationChanged { .. } => {
            "database migration changed".to_owned()
        }
        _ => "safety trigger".to_owned(),
    }
}

fn load_timing_store(repo_root: &Path, timings_path: Option<&Path>) -> TimingStore {
    let path = timings_path
        .map(Path::to_path_buf)
        .unwrap_or_else(|| repo_root.join(".cutline").join("timings.bin.zst"));
    match TimingStore::load(&path) {
        TimingLoadOutcome::Loaded(store) => store,
        TimingLoadOutcome::Missing | TimingLoadOutcome::Invalidated { .. } => TimingStore::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cutline_core::identifiers::{PackageId, RepoRelPath, TestId};
    use cutline_core::scope_plan::SCOPE_PLAN_SCHEMA_VERSION;
    use cutline_core::selection_plan::{FallbackReason, SELECTION_PLAN_SCHEMA_VERSION};
    use cutline_core::timing_report::TimingRecord;

    fn make_tests(count: usize, duration_ms: u64) -> (Vec<TestUnit>, TimingStore) {
        let mut units = Vec::with_capacity(count);
        let mut records = Vec::with_capacity(count);
        for i in 0..count {
            let file = RepoRelPath::parse(format!("tests/test_{i:03}.py")).unwrap();
            let name = format!("test_case_{i}");
            units.push(TestUnit {
                id: TestId::new("python", &file, &name),
                adapter: "python".to_owned(),
                package: PackageId::new("app"),
                file: file.clone(),
                symbol_name: Some(name.clone()),
                filter_token: name.clone(),
            });
            records.push(TimingRecord {
                test_name: name,
                classname: Some(file.as_str().to_owned()),
                duration_ms,
                failed: false,
            });
        }
        let mut store = TimingStore::new();
        store.ingest(&records);
        (units, store)
    }

    fn base_scope_plan(should_run_ci: bool, affected: usize, total: usize) -> ScopePlan {
        let (skipped, pct) = ScopePlan::compute_reduction(affected, total);
        ScopePlan {
            schema_version: SCOPE_PLAN_SCHEMA_VERSION,
            base_rev: "base".to_owned(),
            head_rev: "head".to_owned(),
            mode: ScopeMode::Scoped,
            fallback_reasons: Vec::new(),
            should_run_ci,
            affected_packages: (0..affected)
                .map(|i| PackageId::new(format!("pkg-{i}")))
                .collect(),
            total_packages: total,
            skipped_packages: skipped,
            package_reduction_pct: pct,
            changed_files: Vec::new(),
            affected_files: Vec::new(),
            no_op_files: Vec::new(),
            analysis_ms: 10,
            cache_hit: true,
            cache_delta_files: 1,
            build_commands: Vec::new(),
            lint_commands: Vec::new(),
            typecheck_commands: Vec::new(),
        }
    }

    fn base_tia_plan(
        mode: SelectionMode,
        selected: Vec<TestUnit>,
        total: usize,
        reasons: Vec<FallbackReason>,
    ) -> SelectionPlan {
        let (skipped, pct) = SelectionPlan::compute_reduction(selected.len(), total);
        SelectionPlan {
            schema_version: SELECTION_PLAN_SCHEMA_VERSION,
            base_rev: "base".to_owned(),
            head_rev: "head".to_owned(),
            mode,
            fallback_reasons: reasons,
            fallback_packages: Vec::new(),
            changed_files: Vec::new(),
            no_op_files: Vec::new(),
            changed_symbols: Vec::new(),
            selected_tests: selected,
            total_discovered_tests: total,
            skipped_tests: skipped,
            reduction_pct: pct,
            analysis_ms: 12,
            cache_hit: true,
            cache_delta_files: 1,
            coverage_hits: 0,
            traces: Vec::new(),
            commands: Vec::new(),
        }
    }

    /// Guarded invariant: Layer 2 per-PR routing handles all 4 real-world PR regimes under
    /// `--goal time` in `< 5 ms`: (1) docs short-circuit, (2) small PR disabling shard,
    /// (3) fallback PR turning shard ON, (4) large PR enabling all three modules.
    #[test]
    fn layer2_routes_all_four_pr_regimes_accurately_and_sub_millisecond() {
        let cfg = CutlineConfig::default();
        let pool = resolve_candidate_pool(OptimiseGoal::Time, &cfg, None);
        let (all_tests, store) = make_tests(40, 10_000); // 400s full suite
        let sizing = ShardSizing::Auto {
            target_seconds: 60,
            min_shards: 1,
            max_shards: 8,
        };
        let opts = ShardPackOptions {
            boot_overhead_ms: 45_000,
            boulder_ratio: 1.25,
            min_marginal_gain_pct: 10.0,
        };

        // Regime 1: Docs-only PR -> scope short-circuits CI completely.
        let docs = plan_pr_optimise_from_inputs(
            "a",
            "b",
            &pool,
            Some(base_scope_plan(false, 0, 4)),
            Some(base_tia_plan(
                SelectionMode::Selected,
                Vec::new(),
                40,
                Vec::new(),
            )),
            &all_tests,
            &store,
            sizing,
            opts,
            10,
        );
        assert!(!docs.should_run_ci);
        assert_eq!(docs.active_modules, vec![ModuleId::Scope]);
        assert!(docs.shard_plan.is_none());
        assert!(docs.decision_ms <= 5);

        // Regime 2: Small PR (2 tests x 10s = 20s < 45s boot) -> scope + tia, shard OFF.
        let small = plan_pr_optimise_from_inputs(
            "a",
            "b",
            &pool,
            Some(base_scope_plan(true, 1, 4)),
            Some(base_tia_plan(
                SelectionMode::Selected,
                all_tests[..2].to_vec(),
                40,
                Vec::new(),
            )),
            &all_tests,
            &store,
            sizing,
            opts,
            10,
        );
        assert!(small.should_run_ci);
        assert_eq!(small.active_modules, vec![ModuleId::Scope, ModuleId::Tia]);
        assert!(small.shard_plan.is_none());
        assert!(small.decision_ms <= 5);

        // Regime 3: Full-fallback PR (workflow changed, 400s suite) -> tia steps aside, shard ON.
        let fallback = plan_pr_optimise_from_inputs(
            "a",
            "b",
            &pool,
            Some(base_scope_plan(true, 4, 4)),
            Some(base_tia_plan(
                SelectionMode::FullFallback,
                all_tests.clone(),
                40,
                vec![FallbackReason::WorkflowChanged {
                    path: RepoRelPath::parse(".github/workflows/ci.yml").unwrap(),
                }],
            )),
            &all_tests,
            &store,
            sizing,
            opts,
            10,
        );
        assert!(fallback.should_run_ci);
        assert_eq!(
            fallback.active_modules,
            vec![ModuleId::Scope, ModuleId::Shard]
        );
        assert!(fallback.shard_plan.as_ref().unwrap().chosen_shards >= 2);

        // Regime 4: Large multi-package PR (24 tests x 10s = 240s) -> scope + tia + shard ALL ON.
        let large = plan_pr_optimise_from_inputs(
            "a",
            "b",
            &pool,
            Some(base_scope_plan(true, 2, 4)),
            Some(base_tia_plan(
                SelectionMode::Selected,
                all_tests[..24].to_vec(),
                40,
                Vec::new(),
            )),
            &all_tests,
            &store,
            sizing,
            opts,
            10,
        );
        assert_eq!(
            large.active_modules,
            vec![ModuleId::Scope, ModuleId::Tia, ModuleId::Shard]
        );
        assert!(large.shard_plan.as_ref().unwrap().chosen_shards >= 2);
    }
}
