//! Standalone Affected Build, Lint, Typecheck & CI Job-Gating Module (`cutline scope`).
//!
//! Consumes `cutline_graph::analyse_graph` under `PropagationMode::CompileAndRuntime` so
//! TypeScript `interface`/`type` edits, `import type` edges, and workspace manifest dependencies
//! propagate transitively to downstream packages — with ZERO sideways imports from `cutline-tia`
//! or `cutline-shard` (enforced by `just arch-check`).

use cutline_core::adapter_contract::{
    AdapterError, AdapterMatch, LanguageAdapter, coalesce_scope_specs,
};
use cutline_core::cutline_config::CutlineConfig;
use cutline_core::graph_ir::PropagationMode;
use cutline_core::identifiers::{PackageId, RepoRelPath};
use cutline_core::scope_plan::{SCOPE_PLAN_SCHEMA_VERSION, ScopeMode, ScopePlan, ScopeTarget};
use cutline_graph::{GraphAnalyseRequest, GraphError, GraphMode, analyse_graph};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum ScopeError {
    #[error("graph engine error: {0}")]
    Graph(#[from] GraphError),
    #[error("adapter error: {0}")]
    Adapter(#[from] AdapterError),
}

pub struct ScopeRequest<'a> {
    pub repo_root: &'a Path,
    pub base_rev: &'a str,
    pub head_rev: &'a str,
    pub target: ScopeTarget,
    pub cache_path: Option<PathBuf>,
    pub update_cache: bool,
    pub package_filter: Option<&'a str>,
    pub workflow_file: Option<&'a str>,
    pub config: &'a CutlineConfig,
    pub adapters: &'a [&'a dyn LanguageAdapter],
}

/// Computes transitive affected packages, directly changed files, job-gating `should_run_ci`,
/// and native build/lint/typecheck `ExecSpec`s between `base_rev` and `head_rev`.
pub fn analyse_scope(req: &ScopeRequest<'_>) -> Result<ScopePlan, ScopeError> {
    let impact = analyse_graph(&GraphAnalyseRequest {
        repo_root: req.repo_root,
        base_rev: req.base_rev,
        head_rev: req.head_rev,
        cache_path: req.cache_path.clone(),
        update_cache: req.update_cache,
        package_filter: req.package_filter,
        workflow_file: req.workflow_file,
        propagation_mode: PropagationMode::CompileAndRuntime,
        config: req.config,
        adapters: req.adapters,
    })?;

    let concrete_workspaces: Vec<&AdapterMatch> = impact
        .workspaces
        .iter()
        .filter(|w| w.adapter_id != "generic")
        .collect();
    let total_packages = concrete_workspaces.len();

    let (mode, affected_packages) = match impact.mode {
        GraphMode::FullFallback => (
            ScopeMode::FullFallback,
            concrete_workspaces
                .iter()
                .map(|w| w.package_id.clone())
                .collect::<BTreeSet<_>>(),
        ),
        GraphMode::Selected | GraphMode::PackageFallback => {
            (ScopeMode::Scoped, impact.affected_packages)
        }
    };

    let (skipped_packages, package_reduction_pct) =
        ScopePlan::compute_reduction(affected_packages.len(), total_packages);

    let mut build_commands = Vec::new();
    let mut lint_commands = Vec::new();
    let mut typecheck_commands = Vec::new();

    let run_all = mode == ScopeMode::FullFallback;
    if impact.should_run_ci {
        for ws in &concrete_workspaces {
            if !affected_packages.contains(&ws.package_id) {
                continue;
            }
            let Some(&adapter) = req.adapters.iter().find(|a| a.id() == ws.adapter_id) else {
                continue;
            };
            let ws_changed: Vec<RepoRelPath> = impact
                .changed_adapted_files
                .iter()
                .filter(|p| path_belongs_to_workspace(ws, p))
                .cloned()
                .collect();
            let ws_affected: Vec<RepoRelPath> = impact
                .affected_files
                .iter()
                .filter(|p| path_belongs_to_workspace(ws, p))
                .cloned()
                .collect();

            if req.target.includes_build() {
                build_commands.extend(adapter.build_scope_commands(
                    ws,
                    ScopeTarget::Build,
                    &ws_changed,
                    &ws_affected,
                    run_all,
                    req.config,
                )?);
            }
            if req.target.includes_lint() {
                lint_commands.extend(adapter.build_scope_commands(
                    ws,
                    ScopeTarget::Lint,
                    &ws_changed,
                    &ws_affected,
                    run_all,
                    req.config,
                )?);
            }
            if req.target.includes_typecheck() {
                typecheck_commands.extend(adapter.build_scope_commands(
                    ws,
                    ScopeTarget::Typecheck,
                    &ws_changed,
                    &ws_affected,
                    run_all,
                    req.config,
                )?);
            }
        }
    }

    let affected_packages_vec: Vec<PackageId> = affected_packages.into_iter().collect();
    let build_commands = coalesce_scope_specs(build_commands);
    let lint_commands = coalesce_scope_specs(lint_commands);
    let typecheck_commands = coalesce_scope_specs(typecheck_commands);

    Ok(ScopePlan {
        schema_version: SCOPE_PLAN_SCHEMA_VERSION,
        base_rev: impact.base_rev,
        head_rev: impact.head_rev,
        mode,
        fallback_reasons: impact.fallback_reasons,
        should_run_ci: impact.should_run_ci,
        affected_packages: affected_packages_vec,
        total_packages,
        skipped_packages,
        package_reduction_pct,
        changed_files: impact.changed_adapted_files,
        affected_files: impact.affected_files,
        no_op_files: impact.no_op_files,
        analysis_ms: impact.analysis_ms,
        cache_hit: impact.cache_hit,
        cache_delta_files: impact.cache_delta_files,
        build_commands,
        lint_commands,
        typecheck_commands,
    })
}

fn path_belongs_to_workspace(ws: &AdapterMatch, path: &RepoRelPath) -> bool {
    ws.workspace_root.is_root_marker()
        || path.as_str() == ws.workspace_root.as_str()
        || path
            .as_str()
            .starts_with(&format!("{}/", ws.workspace_root.as_str()))
}
