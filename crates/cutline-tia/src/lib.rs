//! Standalone Test Impact Analysis (`cutline tia`) built on top of `cutline-graph`.
//!
//! Consumes `cutline_graph::analyse_graph` under `PropagationMode::RuntimeOnly` and builds
//! language-native test runner `ExecSpec`s via the `LanguageAdapter` trait.

pub use cutline_graph::{
    blast_radius, boundary_propagator, dependency_graph, fail_closed_guard, git_diff_reader,
    symbol_differ,
};

use cutline_core::adapter_contract::{
    AdapterError, AdapterMatch, CommandBuildOptions, ExecSpec, LanguageAdapter,
};
use cutline_core::cutline_config::CutlineConfig;
use cutline_core::graph_ir::{PropagationMode, TestUnit};
use cutline_core::identifiers::PackageId;
use cutline_core::selection_plan::{SELECTION_PLAN_SCHEMA_VERSION, SelectionMode, SelectionPlan};
use cutline_graph::{GraphAnalyseRequest, GraphError, GraphMode, analyse_graph};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum TiaError {
    #[error("graph engine error: {0}")]
    Graph(#[from] GraphError),
    #[error("adapter error: {0}")]
    Adapter(#[from] AdapterError),
}

pub struct AnalyseRequest<'a> {
    pub repo_root: &'a Path,
    pub base_rev: &'a str,
    pub head_rev: &'a str,
    pub cache_path: Option<PathBuf>,
    pub update_cache: bool,
    pub package_filter: Option<&'a str>,
    pub workflow_file: Option<&'a str>,
    pub config: &'a CutlineConfig,
    pub adapters: &'a [&'a dyn LanguageAdapter],
}

/// Runs symbol-level Test Impact Analysis between `base_rev` and `head_rev`.
pub fn analyse_impact(req: &AnalyseRequest<'_>) -> Result<SelectionPlan, TiaError> {
    let (plan, _) = analyse_impact_with_inventory(req)?;
    Ok(plan)
}

/// Runs TIA and also returns the full discovered workspace test inventory (`all_tests`),
/// allowing `cutline matrix` to share a single parse across `baseline`, `tia`, `shard`, and `tia+shard`.
pub fn analyse_impact_with_inventory(
    req: &AnalyseRequest<'_>,
) -> Result<(SelectionPlan, Vec<TestUnit>), TiaError> {
    let impact = analyse_graph(&GraphAnalyseRequest {
        repo_root: req.repo_root,
        base_rev: req.base_rev,
        head_rev: req.head_rev,
        cache_path: req.cache_path.clone(),
        update_cache: req.update_cache,
        package_filter: req.package_filter,
        workflow_file: req.workflow_file,
        propagation_mode: PropagationMode::RuntimeOnly,
        config: req.config,
        adapters: req.adapters,
    })?;

    let full_fallback = impact.mode == GraphMode::FullFallback;
    let mode = match impact.mode {
        GraphMode::Selected => SelectionMode::Selected,
        GraphMode::PackageFallback => SelectionMode::PackageFallback,
        GraphMode::FullFallback => SelectionMode::FullFallback,
    };

    let commands = build_commands_for_plan(
        req,
        &impact.workspaces,
        &impact.selected_tests,
        &impact.all_tests,
        &impact.fallback_packages,
        full_fallback,
    )?;

    let total_discovered_tests = impact.all_tests.len();
    let (skipped_tests, reduction_pct) =
        SelectionPlan::compute_reduction(impact.selected_tests.len(), total_discovered_tests);

    let plan = SelectionPlan {
        schema_version: SELECTION_PLAN_SCHEMA_VERSION,
        base_rev: impact.base_rev,
        head_rev: impact.head_rev,
        mode,
        fallback_reasons: impact.fallback_reasons,
        fallback_packages: impact.fallback_packages.into_iter().collect(),
        changed_files: impact.changed_files,
        no_op_files: impact.no_op_files,
        changed_symbols: impact.changed_symbols,
        selected_tests: impact.selected_tests,
        total_discovered_tests,
        skipped_tests,
        reduction_pct,
        analysis_ms: impact.analysis_ms,
        cache_hit: impact.cache_hit,
        cache_delta_files: impact.cache_delta_files,
        coverage_hits: impact.coverage_hits,
        traces: impact.traces,
        commands,
    };

    Ok((plan, impact.all_tests))
}

fn build_commands_for_plan(
    req: &AnalyseRequest<'_>,
    workspaces: &[AdapterMatch],
    selected_tests: &[TestUnit],
    all_tests: &[TestUnit],
    fallback_packages: &BTreeSet<PackageId>,
    full_fallback: bool,
) -> Result<Vec<ExecSpec>, TiaError> {
    let mut commands = Vec::new();
    for ws in workspaces {
        if ws.adapter_id == "generic" {
            continue;
        }
        let Some(&adapter) = req.adapters.iter().find(|a| a.id() == ws.adapter_id) else {
            continue;
        };
        let ws_all: Vec<TestUnit> = all_tests
            .iter()
            .filter(|t| t.adapter == ws.adapter_id && t.package == ws.package_id)
            .cloned()
            .collect();
        let ws_selected: Vec<TestUnit> = selected_tests
            .iter()
            .filter(|t| t.adapter == ws.adapter_id && t.package == ws.package_id)
            .cloned()
            .collect();

        let run_all = full_fallback || fallback_packages.contains(&ws.package_id);
        if !run_all && ws_selected.is_empty() {
            continue;
        }
        let opts = if run_all {
            CommandBuildOptions::full_suite()
        } else {
            CommandBuildOptions::subset()
        };
        let specs = adapter.build_run_command(ws, &ws_selected, &ws_all, &opts, req.config)?;
        commands.extend(specs);
    }
    Ok(commands)
}
