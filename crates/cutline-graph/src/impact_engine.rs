use crate::blast_radius::{FileTaint, ImpactSeed, compute_blast_radius_for_mode};
use crate::boundary_propagator::evaluate_boundaries;
use crate::dependency_graph::DependencyGraph;
use crate::fail_closed_guard::{FailClosedGuard, WorkflowCheckOutcome};
use crate::git_diff_reader::{ChangeKind, GitDiffReader, GitError};
use crate::symbol_differ::{FileDiffOutcome, diff_fragments_for_mode};
use cutline_core::adapter_contract::{
    AdapterError, AdapterMatch, LanguageAdapter, LockfileDiffOutcome,
};
use cutline_core::cutline_config::CutlineConfig;
use cutline_core::graph_ir::{FileFragment, PropagationMode, TestUnit, WorkspacePackageDeps};
use cutline_core::identifiers::{PackageId, RepoRelPath, SymbolId};
use cutline_core::selection_plan::{BlastTrace, FallbackReason};
use cutline_core::snapshot_store::{
    CacheLoadOutcome, CoverageIndex, GraphSnapshot, SNAPSHOT_SCHEMA_VERSION, SnapshotStore,
};
use rayon::prelude::*;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::time::Instant;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum GraphError {
    #[error("git error: {0}")]
    Git(#[from] GitError),
    #[error("adapter error: {0}")]
    Adapter(#[from] AdapterError),
}

/// Unified mode emitted by `cutline-graph` before consumer projection (`tia` or `scope`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GraphMode {
    Selected,
    PackageFallback,
    FullFallback,
}

/// Request parameters for the unified `cutline-graph` impact analysis engine.
pub struct GraphAnalyseRequest<'a> {
    pub repo_root: &'a Path,
    pub base_rev: &'a str,
    pub head_rev: &'a str,
    pub cache_path: Option<PathBuf>,
    pub update_cache: bool,
    pub package_filter: Option<&'a str>,
    /// Optional executing workflow ref (`$GITHUB_WORKFLOW_REF` or `.github/workflows/ci.yml`).
    pub workflow_file: Option<&'a str>,
    pub propagation_mode: PropagationMode,
    pub config: &'a CutlineConfig,
    pub adapters: &'a [&'a dyn LanguageAdapter],
}

/// Unified impact result computed once per diff and consumed by `cutline-tia` and `cutline-scope`.
pub struct GraphImpact {
    pub base_rev: String,
    pub head_rev: String,
    pub mode: GraphMode,
    pub workspaces: Vec<AdapterMatch>,
    pub fallback_reasons: Vec<FallbackReason>,
    pub fallback_packages: BTreeSet<PackageId>,
    pub changed_files: Vec<RepoRelPath>,
    pub changed_adapted_files: Vec<RepoRelPath>,
    pub affected_files: Vec<RepoRelPath>,
    pub affected_packages: BTreeSet<PackageId>,
    pub no_op_files: Vec<RepoRelPath>,
    pub changed_symbols: Vec<SymbolId>,
    pub selected_tests: Vec<TestUnit>,
    pub all_tests: Vec<TestUnit>,
    pub traces: Vec<BlastTrace>,
    pub analysis_ms: u64,
    pub cache_hit: bool,
    pub cache_delta_files: usize,
    pub coverage_hits: usize,
    /// True when at least one non-doc, non-no-op, active-CI-relevant file changed.
    pub should_run_ci: bool,
}

/// Runs unified Tree-sitter fragment diffing, smart fail-closed scoping (lockfiles, workflows,
/// non-runtime doc hygiene), workspace dependency propagation, and incremental `.cutline/graph.bin.zst`
/// caching in one pass.
pub fn analyse_graph(req: &GraphAnalyseRequest<'_>) -> Result<GraphImpact, GraphError> {
    let started = Instant::now();
    let guard = FailClosedGuard::from_config(req.config);

    // 1. Discover runnable workspaces/packages via registered adapters.
    let mut workspaces: Vec<AdapterMatch> = Vec::new();
    for adapter in req.adapters {
        let mut found = adapter.detect(req.repo_root)?;
        if let Some(filter) = req.package_filter {
            found.retain(|m| {
                m.adapter_id == "generic"
                    || m.package_id.as_str() == filter
                    || m.workspace_root.as_str() == filter
                    || m.workspace_root.as_str().starts_with(filter)
            });
        }
        workspaces.extend(found);
    }

    let all_packages: Vec<PackageId> = workspaces
        .iter()
        .filter(|w| w.adapter_id != "generic")
        .map(|w| w.package_id.clone())
        .collect();

    // 2. Resolve base/head commits and merge-base; fail closed on shallow/missing history.
    let resolved_base = match GitDiffReader::resolve_commit(req.repo_root, req.base_rev) {
        Ok(sha) => sha,
        Err(GitError::MissingRevision { detail, .. }) => {
            return Ok(build_shallow_impact(req, workspaces, started, detail));
        }
        Err(err) => return Err(err.into()),
    };
    let resolved_head = match GitDiffReader::resolve_commit(req.repo_root, req.head_rev) {
        Ok(sha) => sha,
        Err(GitError::MissingRevision { detail, .. }) => {
            return Ok(build_shallow_impact(req, workspaces, started, detail));
        }
        Err(err) => return Err(err.into()),
    };
    let merge_base = match GitDiffReader::merge_base(req.repo_root, &resolved_base, &resolved_head)
    {
        Ok(mb) => mb,
        Err(GitError::MissingRevision { detail, .. }) => {
            return Ok(build_shallow_impact(req, workspaces, started, detail));
        }
        Err(err) => return Err(err.into()),
    };

    let diff_entries = GitDiffReader::diff_files(req.repo_root, &merge_base, &resolved_head)?;
    let changed_lines_by_file =
        GitDiffReader::diff_changed_lines(req.repo_root, &merge_base, &resolved_head)
            .unwrap_or_default();
    let changed_files: Vec<RepoRelPath> = diff_entries.iter().map(|e| e.path.clone()).collect();

    // 3. Load cached DependencyGraph (with incremental delta sync on added/modified/deleted/renamed
    //    files) or cold-index tracked files in parallel.
    let mut cache_warnings: Vec<FallbackReason> = Vec::new();
    let (graph, cache_was_hit, cache_delta_files, coverage_index) = load_or_build_graph(
        req,
        &guard,
        &workspaces,
        &resolved_head,
        &mut cache_warnings,
    )?;

    if req.update_cache
        && let Some(ref cache_path) = req.cache_path
    {
        let snapshot = GraphSnapshot {
            schema_version: SNAPSHOT_SCHEMA_VERSION,
            git_rev: resolved_head.clone(),
            workspaces: workspaces.clone(),
            fragments: graph.fragments.clone(),
            package_deps: graph.package_deps.clone(),
            coverage_index: coverage_index.clone(),
        };
        let _ = SnapshotStore::save(cache_path, &snapshot);
    }

    let all_tests = graph.all_tests();

    // 4. Evaluate global fail-closed triggers, active-workflow scoping, and smart lockfile scoping.
    let mut global_reasons: Vec<FallbackReason> = Vec::new();
    let mut pre_fallback_packages: BTreeSet<PackageId> = BTreeSet::new();
    let mut pre_package_reasons: Vec<FallbackReason> = Vec::new();
    let mut informational_reasons: Vec<FallbackReason> = Vec::new();
    let mut no_op_files: Vec<RepoRelPath> = Vec::new();

    for entry in &diff_entries {
        if let Some(reason) = guard.check_global_trigger(&entry.path) {
            global_reasons.push(reason);
            continue;
        }

        match guard.check_workflow_change(
            req.repo_root,
            &merge_base,
            &resolved_head,
            &entry.path,
            req.workflow_file,
        ) {
            WorkflowCheckOutcome::NotWorkflow => {}
            WorkflowCheckOutcome::Unrelated(reason) => {
                informational_reasons.push(reason);
                no_op_files.push(entry.path.clone());
                continue;
            }
            WorkflowCheckOutcome::FailClosed(reason) => {
                global_reasons.push(reason);
                continue;
            }
        }

        if guard.is_lockfile(&entry.path) {
            evaluate_lockfile_change(
                req,
                &graph,
                &workspaces,
                &merge_base,
                &resolved_head,
                &entry.path,
                &mut global_reasons,
                &mut pre_fallback_packages,
                &mut pre_package_reasons,
                &mut no_op_files,
            )?;
        }
    }

    if !global_reasons.is_empty() {
        return Ok(GraphImpact {
            base_rev: resolved_base,
            head_rev: resolved_head,
            mode: GraphMode::FullFallback,
            workspaces,
            fallback_reasons: global_reasons,
            fallback_packages: BTreeSet::new(),
            changed_files,
            changed_adapted_files: Vec::new(),
            affected_files: graph.fragments.keys().cloned().collect(),
            affected_packages: all_packages.into_iter().collect(),
            no_op_files,
            changed_symbols: Vec::new(),
            selected_tests: all_tests.clone(),
            all_tests,
            traces: Vec::new(),
            analysis_ms: started.elapsed().as_millis() as u64,
            cache_hit: cache_was_hit,
            cache_delta_files,
            coverage_hits: 0,
            should_run_ci: true,
        });
    }

    let coverage_aligned_to_base = coverage_index
        .as_ref()
        .and_then(|c| c.coverage_rev.as_deref())
        .is_some_and(|rev| rev == merge_base);

    // 5. Diff each changed file's base vs head AST fragments & collect seeds/triggers.
    let mut seeds: Vec<ImpactSeed> = Vec::new();
    let mut changed_symbols: Vec<SymbolId> = Vec::new();
    let mut changed_adapted_files: Vec<RepoRelPath> = Vec::new();
    let mut head_fragments_for_boundary: Vec<FileFragment> = Vec::new();
    let has_adapted_workspaces = workspaces.iter().any(|w| w.adapter_id != "generic");

    for entry in &diff_entries {
        if guard.is_non_runtime_doc(&entry.path) || guard.is_lockfile(&entry.path) {
            continue;
        }
        if entry.path.as_str().starts_with(".github/workflows/")
            || entry.path.as_str().starts_with(".github/actions/")
        {
            continue;
        }

        let Some((adapter, workspace)) =
            select_adapter_for_path(req.adapters, &workspaces, &entry.path)
        else {
            if req.package_filter.is_none() {
                global_reasons.push(FallbackReason::UnadaptedLanguage {
                    path: entry.path.clone(),
                });
            }
            continue;
        };

        let effective_workspace: AdapterMatch = if adapter.id() == "generic" {
            if let Some(enclosing) = find_enclosing_subdir_workspace(&workspaces, &entry.path) {
                AdapterMatch {
                    adapter_id: "generic".to_owned(),
                    workspace_root: enclosing.workspace_root.clone(),
                    package_id: enclosing.package_id.clone(),
                    runner: "none".to_owned(),
                    metadata: BTreeMap::new(),
                }
            } else if has_adapted_workspaces
                && is_isolated_foreign_subproject(req.repo_root, &entry.path, &workspaces)
            {
                informational_reasons.push(FallbackReason::UnadaptedDirectory {
                    path: entry.path.clone(),
                });
                continue;
            } else {
                workspace.clone()
            }
        } else {
            workspace.clone()
        };

        let base_path = match &entry.kind {
            ChangeKind::Renamed { from } => from,
            _ => &entry.path,
        };
        let base_bytes = GitDiffReader::read_blob(req.repo_root, &merge_base, base_path)?;
        let head_bytes = GitDiffReader::read_blob(req.repo_root, &resolved_head, &entry.path)?;

        let base_frag = match base_bytes {
            Some(ref bytes) => Some(adapter.extract_fragment(
                req.repo_root,
                &effective_workspace,
                base_path,
                bytes,
            )?),
            None => None,
        };
        let head_frag = match head_bytes {
            Some(ref bytes) => Some(adapter.extract_fragment(
                req.repo_root,
                &effective_workspace,
                &entry.path,
                bytes,
            )?),
            None => None,
        };

        if let Some(ref hf) = head_frag {
            head_fragments_for_boundary.push(hf.clone());
        }

        if adapter.id() != "generic" {
            changed_adapted_files.push(entry.path.clone());
        }

        let file_lines = match entry.kind {
            ChangeKind::Modified if coverage_aligned_to_base => {
                changed_lines_by_file.get(&entry.path).cloned()
            }
            _ => None,
        };

        match diff_fragments_for_mode(base_frag.as_ref(), head_frag.as_ref(), req.propagation_mode)
        {
            FileDiffOutcome::NoSemanticChange => {
                no_op_files.push(entry.path.clone());
            }
            FileDiffOutcome::WholeFileChanged { reason } => {
                seeds.push(ImpactSeed {
                    path: entry.path.clone(),
                    taint: FileTaint::WholeFile,
                    intra_file_only_symbols: None,
                    changed_lines: file_lines,
                    reason,
                });
            }
            FileDiffOutcome::SymbolsChanged {
                changed_symbols: syms,
                has_exported_change,
            } => {
                let mut names = BTreeSet::new();
                for sym in &syms {
                    changed_symbols.push(sym.id.clone());
                    names.insert(sym.name.clone());
                }
                let is_test_file = head_frag
                    .as_ref()
                    .or(base_frag.as_ref())
                    .is_some_and(|f| f.is_test_file);

                if has_exported_change && !is_test_file {
                    seeds.push(ImpactSeed {
                        path: entry.path.clone(),
                        taint: FileTaint::Symbols(names),
                        intra_file_only_symbols: None,
                        changed_lines: file_lines,
                        reason: format!("exported symbol(s) changed in {}", entry.path),
                    });
                } else {
                    seeds.push(ImpactSeed {
                        path: entry.path.clone(),
                        taint: FileTaint::Symbols(names.clone()),
                        intra_file_only_symbols: Some(names),
                        changed_lines: file_lines,
                        reason: format!("symbol(s) changed in {}", entry.path),
                    });
                }
            }
        }
    }

    // 6. Evaluate adapter safety triggers & cross-language boundaries.
    let boundary_refs: Vec<&FileFragment> = head_fragments_for_boundary.iter().collect();
    let boundary = evaluate_boundaries(&boundary_refs, &all_packages);

    global_reasons.extend(boundary.full_fallback_reasons);
    if !global_reasons.is_empty() {
        return Ok(GraphImpact {
            base_rev: resolved_base,
            head_rev: resolved_head,
            mode: GraphMode::FullFallback,
            workspaces,
            fallback_reasons: global_reasons,
            fallback_packages: BTreeSet::new(),
            changed_files,
            changed_adapted_files,
            affected_files: graph.fragments.keys().cloned().collect(),
            affected_packages: all_packages.into_iter().collect(),
            no_op_files,
            changed_symbols,
            selected_tests: all_tests.clone(),
            all_tests,
            traces: Vec::new(),
            analysis_ms: started.elapsed().as_millis() as u64,
            cache_hit: cache_was_hit,
            cache_delta_files,
            coverage_hits: 0,
            should_run_ci: true,
        });
    }

    for extra_path in boundary.extra_tainted_files {
        seeds.push(ImpactSeed {
            path: extra_path,
            taint: FileTaint::WholeFile,
            intra_file_only_symbols: None,
            changed_lines: None,
            reason: "adapter file-scope invalidation".to_owned(),
        });
    }

    for extra_dir in boundary.extra_tainted_directories {
        let dir_prefix = if extra_dir.is_root_marker() {
            String::new()
        } else {
            format!("{}/", extra_dir.as_str())
        };
        let matching_paths: Vec<RepoRelPath> = graph
            .fragments
            .keys()
            .filter(|p| {
                dir_prefix.is_empty()
                    || p.as_str() == extra_dir.as_str()
                    || p.as_str().starts_with(&dir_prefix)
            })
            .cloned()
            .collect();
        for path in matching_paths {
            seeds.push(ImpactSeed {
                path,
                taint: FileTaint::WholeFile,
                intra_file_only_symbols: None,
                changed_lines: None,
                reason: format!("adapter directory-scope invalidation ({extra_dir})"),
            });
        }
    }

    // 7. Run symbol-aware reverse transitive closure (+ optional Gen 2 line coverage union)
    //    and merge workspace/package fallbacks.
    let mut blast = compute_blast_radius_for_mode(
        &graph,
        &seeds,
        coverage_index.as_ref(),
        req.propagation_mode,
    );

    // For RuntimeOnly, propagate across dependent crates' black-box binary integration tests
    // (e.g. ripgrep's root `tests/` invoking the compiled binary after a `crates/printer` edit).
    if req.propagation_mode == PropagationMode::RuntimeOnly && !blast.affected_packages.is_empty() {
        let dependent_pkgs = graph.transitive_dependent_packages(&blast.affected_packages);
        for dep_pkg in &dependent_pkgs {
            if blast.affected_packages.contains(dep_pkg) {
                continue;
            }
            for path in graph.files_in_package(dep_pkg) {
                let Some(frag) = graph.fragments.get(&path) else {
                    continue;
                };
                if frag.language == "rust" && frag.is_test_file && !frag.tests.is_empty() {
                    // Only pull in black-box integration tests that don't import workspace crates
                    // explicitly (tests with explicit `use` edges are already handled by symbol BFS).
                    let has_explicit_crate_import = frag
                        .imports
                        .iter()
                        .any(|e| e.target_path.is_some() && !e.raw_specifier.starts_with("mod "));
                    if !has_explicit_crate_import {
                        for test in &frag.tests {
                            blast
                                .selected_tests
                                .entry(test.id.clone())
                                .or_insert_with(|| test.clone());
                        }
                    }
                }
            }
        }
    }

    let mut fallback_packages = boundary.fallback_packages;
    fallback_packages.extend(pre_fallback_packages);
    for pkg in &fallback_packages {
        blast.affected_packages.insert(pkg.clone());
        for path in graph.files_in_package(pkg) {
            blast
                .affected_files
                .entry(path)
                .or_insert(FileTaint::WholeFile);
        }
        for test in graph.tests_in_package(pkg) {
            blast.selected_tests.entry(test.id.clone()).or_insert(test);
        }
    }

    // Under CompileAndRuntime (`cutline scope`), also expand fallback_packages transitively!
    if req.propagation_mode == PropagationMode::CompileAndRuntime && !fallback_packages.is_empty() {
        let transitive = graph.transitive_dependent_packages(&blast.affected_packages);
        blast.affected_packages = transitive;
    }

    let selected_tests: Vec<TestUnit> = blast.selected_tests.into_values().collect();
    let traces = blast.traces.into_values().collect();
    let affected_files: Vec<RepoRelPath> = blast.affected_files.into_keys().collect();
    let affected_packages = blast.affected_packages;

    let mode = if !fallback_packages.is_empty() {
        GraphMode::PackageFallback
    } else {
        GraphMode::Selected
    };

    let mut fallback_reasons = cache_warnings;
    fallback_reasons.extend(pre_package_reasons);
    fallback_reasons.extend(boundary.package_fallback_reasons);
    fallback_reasons.extend(informational_reasons);

    let should_run_ci = !affected_packages.is_empty()
        || !affected_files.is_empty()
        || !selected_tests.is_empty()
        || !fallback_packages.is_empty();

    Ok(GraphImpact {
        base_rev: resolved_base,
        head_rev: resolved_head,
        mode,
        workspaces,
        fallback_reasons,
        fallback_packages,
        changed_files,
        changed_adapted_files,
        affected_files,
        affected_packages,
        no_op_files,
        changed_symbols,
        selected_tests,
        all_tests,
        traces,
        analysis_ms: started.elapsed().as_millis() as u64,
        cache_hit: cache_was_hit,
        cache_delta_files,
        coverage_hits: blast.coverage_hits,
        should_run_ci,
    })
}

#[allow(clippy::too_many_arguments)]
fn evaluate_lockfile_change(
    req: &GraphAnalyseRequest<'_>,
    graph: &DependencyGraph,
    workspaces: &[AdapterMatch],
    merge_base: &str,
    resolved_head: &str,
    lockfile_path: &RepoRelPath,
    global_reasons: &mut Vec<FallbackReason>,
    pre_fallback_packages: &mut BTreeSet<PackageId>,
    pre_package_reasons: &mut Vec<FallbackReason>,
    no_op_files: &mut Vec<RepoRelPath>,
) -> Result<(), GraphError> {
    let base_bytes = GitDiffReader::read_blob(req.repo_root, merge_base, lockfile_path)?;
    let head_bytes = GitDiffReader::read_blob(req.repo_root, resolved_head, lockfile_path)?;

    // Route lockfile to the owning language adapter (`Cargo.lock` -> rust, `pnpm-lock.yaml` -> ts, etc.).
    let owner_adapter_id = lockfile_owner_adapter(lockfile_path);
    if let Some(aid) = owner_adapter_id
        && let Some(&adapter) = req.adapters.iter().find(|a| a.id() == aid)
    {
        match adapter.diff_lockfile(lockfile_path, base_bytes.as_deref(), head_bytes.as_deref()) {
            LockfileDiffOutcome::NoSemanticChange => {
                no_op_files.push(lockfile_path.clone());
                return Ok(());
            }
            LockfileDiffOutcome::ChangedDeps {
                deps: changed_deps,
                includes_reverse_closure,
            } if !changed_deps.is_empty() => {
                // Fail closed if a lockfile parser did not walk transitive reverse deps and any
                // changed dependency has zero direct workspace consumers.
                let require_all_matched = !includes_reverse_closure;
                if let Some(affected) =
                    graph.packages_affected_by_external_deps(&changed_deps, require_all_matched)
                {
                    let has_global_boundary = affected.iter().any(|pkg| {
                        workspaces.iter().any(|ws| {
                            &ws.package_id == pkg
                                && (ws.metadata.contains_key("ffi_boundary")
                                    || ws.metadata.get("proc_macro").is_some_and(|v| v == "true"))
                        })
                    });
                    if !affected.is_empty() && !has_global_boundary {
                        for pkg in affected {
                            pre_fallback_packages.insert(pkg);
                        }
                        pre_package_reasons.push(FallbackReason::LockfileScoped {
                            path: lockfile_path.clone(),
                            changed_deps: changed_deps.into_iter().take(20).collect(),
                        });
                        return Ok(());
                    }
                }
            }
            LockfileDiffOutcome::ChangedDeps { .. } | LockfileDiffOutcome::FailClosed { .. } => {}
        }
    }

    // Fallback tier 2: nested subdirectory lockfile (e.g. `native/Cargo.lock`) scopes to enclosing workspaces.
    let scoped = find_workspaces_for_nested_lockfile(workspaces, lockfile_path);
    if !scoped.is_empty() {
        for pkg_id in scoped {
            pre_fallback_packages.insert(pkg_id);
        }
        pre_package_reasons.push(FallbackReason::LockfileChanged {
            path: lockfile_path.clone(),
        });
    } else {
        global_reasons.push(FallbackReason::LockfileChanged {
            path: lockfile_path.clone(),
        });
    }
    Ok(())
}

fn lockfile_owner_adapter(path: &RepoRelPath) -> Option<&'static str> {
    match path.file_name().unwrap_or("") {
        "Cargo.lock" => Some("rust"),
        "pnpm-lock.yaml" | "package-lock.json" | "yarn.lock" | "bun.lock" => Some("ts"),
        "go.sum" | "go.work.sum" => Some("go"),
        "uv.lock" | "poetry.lock" | "Pipfile.lock" => Some("python"),
        _ => None,
    }
}

fn extract_all_workspace_deps(
    req: &GraphAnalyseRequest<'_>,
    workspaces: &[AdapterMatch],
) -> Result<Vec<WorkspacePackageDeps>, GraphError> {
    let mut deps = Vec::new();
    for adapter in req.adapters {
        if adapter.id() == "generic" {
            continue;
        }
        let owned: Vec<AdapterMatch> = workspaces
            .iter()
            .filter(|w| w.adapter_id == adapter.id())
            .cloned()
            .collect();
        if owned.is_empty() {
            continue;
        }
        deps.extend(adapter.extract_workspace_deps(req.repo_root, &owned)?);
    }
    Ok(deps)
}

fn load_or_build_graph(
    req: &GraphAnalyseRequest<'_>,
    guard: &FailClosedGuard,
    workspaces: &[AdapterMatch],
    resolved_head: &str,
    cache_warnings: &mut Vec<FallbackReason>,
) -> Result<(DependencyGraph, bool, usize, Option<CoverageIndex>), GraphError> {
    let mut preserved_coverage: Option<CoverageIndex> = None;

    if let Some(ref cache_path) = req.cache_path {
        match SnapshotStore::load(cache_path) {
            CacheLoadOutcome::Loaded(mut snapshot) => {
                preserved_coverage = snapshot.coverage_index.clone();
                if snapshot.git_rev == resolved_head && snapshot.workspaces == workspaces {
                    let graph = DependencyGraph::from_fragments_and_deps(
                        snapshot.fragments,
                        snapshot.package_deps,
                    );
                    return Ok((graph, true, 0, snapshot.coverage_index));
                }

                // True incremental delta sync: supports Added, Modified, Deleted, and Renamed
                // files in-place on `snapshot.fragments` and builds DependencyGraph indices ONCE
                // (avoiding both full cold rebuilds on file additions and double index builds).
                if snapshot.workspaces == workspaces
                    && GitDiffReader::resolve_commit(req.repo_root, &snapshot.git_rev).is_ok()
                    && let Ok(delta) =
                        GitDiffReader::diff_files(req.repo_root, &snapshot.git_rev, resolved_head)
                    && delta.len() <= req.config.cache_max_delta_files
                    && !delta.iter().any(|c| is_workspace_manifest(&c.path))
                {
                    let delta_count = delta.len();
                    let mut extract_targets: Vec<(
                        &dyn LanguageAdapter,
                        &AdapterMatch,
                        RepoRelPath,
                    )> = Vec::new();
                    let mut added_paths: BTreeSet<RepoRelPath> = BTreeSet::new();

                    for change in &delta {
                        if is_non_graph_path(guard, req.adapters, workspaces, &change.path) {
                            if let ChangeKind::Renamed { from } = &change.kind {
                                snapshot.fragments.remove(from);
                            }
                            continue;
                        }
                        match &change.kind {
                            ChangeKind::Deleted => {
                                snapshot.fragments.remove(&change.path);
                            }
                            ChangeKind::Renamed { from } => {
                                snapshot.fragments.remove(from);
                                added_paths.insert(change.path.clone());
                                if let Some((adapter, ws)) =
                                    select_adapter_for_path(req.adapters, workspaces, &change.path)
                                    && adapter.id() != "generic"
                                {
                                    extract_targets.push((adapter, ws, change.path.clone()));
                                }
                            }
                            ChangeKind::Added => {
                                added_paths.insert(change.path.clone());
                                if let Some((adapter, ws)) =
                                    select_adapter_for_path(req.adapters, workspaces, &change.path)
                                    && adapter.id() != "generic"
                                {
                                    extract_targets.push((adapter, ws, change.path.clone()));
                                }
                            }
                            ChangeKind::Modified => {
                                if let Some((adapter, ws)) =
                                    select_adapter_for_path(req.adapters, workspaces, &change.path)
                                    && adapter.id() != "generic"
                                {
                                    extract_targets.push((adapter, ws, change.path.clone()));
                                }
                            }
                        }
                    }

                    // If a new file was added/renamed, also re-extract any cached fragment in the
                    // same package that previously had an unresolved import (or same-dir Go package
                    // sibling) so its import edges can resolve to the newly added file.
                    if !added_paths.is_empty() {
                        let added_dirs: BTreeSet<String> = added_paths
                            .iter()
                            .filter_map(|p| p.parent_dir().map(|d| d.as_str().to_owned()))
                            .collect();
                        let already_queued: BTreeSet<RepoRelPath> =
                            extract_targets.iter().map(|(_, _, p)| p.clone()).collect();
                        let mut refresh_paths = Vec::new();
                        for (path, frag) in &snapshot.fragments {
                            if already_queued.contains(path) {
                                continue;
                            }
                            let same_go_dir = frag.language == "go"
                                && path
                                    .parent_dir()
                                    .is_some_and(|d| added_dirs.contains(d.as_str()));
                            let has_unresolved = frag.imports.iter().any(|e| e.is_unresolved);
                            if same_go_dir || has_unresolved {
                                refresh_paths.push(path.clone());
                            }
                        }
                        for path in refresh_paths {
                            if let Some((adapter, ws)) =
                                select_adapter_for_path(req.adapters, workspaces, &path)
                                && adapter.id() != "generic"
                            {
                                extract_targets.push((adapter, ws, path));
                            }
                        }
                    }

                    let extracted: Result<Vec<Option<FileFragment>>, GraphError> = extract_targets
                        .par_iter()
                        .map(|(adapter, ws, path)| {
                            let Some(bytes) =
                                GitDiffReader::read_blob(req.repo_root, resolved_head, path)?
                            else {
                                return Ok(None);
                            };
                            let frag = adapter.extract_fragment(req.repo_root, ws, path, &bytes)?;
                            Ok(Some(frag))
                        })
                        .collect();

                    for frag in extracted?.into_iter().flatten() {
                        snapshot.fragments.insert(frag.path.clone(), frag);
                    }

                    let graph = DependencyGraph::from_fragments_and_deps(
                        snapshot.fragments,
                        snapshot.package_deps,
                    );
                    return Ok((graph, true, delta_count, snapshot.coverage_index));
                }
            }
            CacheLoadOutcome::Invalidated { reason } => {
                cache_warnings.push(FallbackReason::CacheCorrupted { detail: reason });
            }
            CacheLoadOutcome::Missing => {}
        }
    }

    // Cold build: index tracked files belonging to detected workspaces in parallel using rayon.
    let package_deps = extract_all_workspace_deps(req, workspaces)?;
    let tracked = GitDiffReader::list_tracked_files(req.repo_root, resolved_head)?;
    let extract_targets: Vec<(&dyn LanguageAdapter, &AdapterMatch, RepoRelPath)> = tracked
        .into_iter()
        .filter_map(|path| {
            let (adapter, ws) = select_adapter_for_path(req.adapters, workspaces, &path)?;
            if adapter.id() == "generic" {
                return None;
            }
            Some((adapter, ws, path))
        })
        .collect();

    let extracted: Result<Vec<Option<FileFragment>>, GraphError> = extract_targets
        .par_iter()
        .map(|(adapter, ws, path)| {
            let Some(bytes) = GitDiffReader::read_blob(req.repo_root, resolved_head, path)? else {
                return Ok(None);
            };
            let frag = adapter.extract_fragment(req.repo_root, ws, path, &bytes)?;
            Ok(Some(frag))
        })
        .collect();

    let mut fragments = BTreeMap::new();
    for frag in extracted?.into_iter().flatten() {
        fragments.insert(frag.path.clone(), frag);
    }

    Ok((
        DependencyGraph::from_fragments_and_deps(fragments, package_deps),
        false,
        0,
        preserved_coverage,
    ))
}

fn is_non_graph_path(
    guard: &FailClosedGuard,
    adapters: &[&dyn LanguageAdapter],
    workspaces: &[AdapterMatch],
    path: &RepoRelPath,
) -> bool {
    if guard.is_non_runtime_doc(path) {
        return true;
    }
    select_adapter_for_path(adapters, workspaces, path).is_none_or(|(a, _)| a.id() == "generic")
}

fn is_workspace_manifest(path: &RepoRelPath) -> bool {
    let name = path.file_name().unwrap_or("");
    matches!(
        name,
        "Cargo.toml"
            | "package.json"
            | "pnpm-workspace.yaml"
            | "tsconfig.json"
            | "pyproject.toml"
            | "setup.py"
            | "setup.cfg"
            | "pytest.ini"
            | "go.mod"
            | "go.work"
            | "cutline.toml"
    ) || name.starts_with("tsconfig.")
        || name.starts_with("vitest.config.")
        || name.starts_with("jest.config.")
}

fn find_workspaces_for_nested_lockfile(
    workspaces: &[AdapterMatch],
    lockfile_path: &RepoRelPath,
) -> Vec<PackageId> {
    let Some(lock_dir) = lockfile_path.parent_dir() else {
        return Vec::new();
    };
    if lock_dir.is_root_marker() {
        return Vec::new();
    }
    let dir_str = lock_dir.as_str();
    let dir_prefix = format!("{dir_str}/");
    let mut matched = Vec::new();
    for ws in workspaces {
        if ws.adapter_id == "generic" || ws.workspace_root.is_root_marker() {
            continue;
        }
        let ws_root = ws.workspace_root.as_str();
        let cargo_root = ws
            .metadata
            .get("cargo_workspace_root")
            .map(String::as_str)
            .unwrap_or("");
        if ws_root == dir_str
            || ws_root.starts_with(&dir_prefix)
            || cargo_root == dir_str
            || dir_str.starts_with(&format!("{ws_root}/"))
        {
            if ws.metadata.contains_key("ffi_boundary")
                || ws.metadata.get("proc_macro").is_some_and(|v| v == "true")
            {
                return Vec::new();
            }
            matched.push(ws.package_id.clone());
        }
    }
    matched
}

fn find_enclosing_subdir_workspace<'a>(
    workspaces: &'a [AdapterMatch],
    path: &RepoRelPath,
) -> Option<&'a AdapterMatch> {
    let mut best: Option<(&'a AdapterMatch, usize)> = None;
    for ws in workspaces {
        if ws.adapter_id == "generic" || ws.workspace_root.is_root_marker() {
            continue;
        }
        let ws_root = ws.workspace_root.as_str();
        let inside = path.as_str() == ws_root || path.as_str().starts_with(&format!("{ws_root}/"));
        if !inside {
            continue;
        }
        let len = ws_root.len();
        if best.is_none_or(|(_, best_len)| len > best_len) {
            best = Some((ws, len));
        }
    }
    best.map(|(ws, _)| ws)
}

fn is_isolated_foreign_subproject(
    repo_root: &Path,
    path: &RepoRelPath,
    workspaces: &[AdapterMatch],
) -> bool {
    let ext = path.extension().unwrap_or("");
    let file_name = path.file_name().unwrap_or("");

    if matches!(
        ext,
        "c" | "cc"
            | "cpp"
            | "cxx"
            | "h"
            | "hpp"
            | "proto"
            | "sql"
            | "graphql"
            | "gql"
            | "fbs"
            | "thrift"
            | "lua"
    ) || matches!(
        file_name,
        "Dockerfile"
            | "docker-compose.yml"
            | "docker-compose.yaml"
            | "Makefile"
            | "CMakeLists.txt"
            | "justfile"
    ) {
        return false;
    }

    const FOREIGN_MANIFESTS: &[&str] = &[
        "pubspec.yaml",
        "Gemfile",
        "composer.json",
        "pom.xml",
        "build.gradle",
        "build.gradle.kts",
        "Package.swift",
    ];

    let mut cursor = path.parent_dir();
    while let Some(dir) = cursor {
        if dir.is_root_marker() {
            break;
        }
        let dir_abs = repo_root.join(dir.to_path_buf());
        let has_foreign = FOREIGN_MANIFESTS
            .iter()
            .any(|manifest| dir_abs.join(manifest).is_file());
        if has_foreign {
            let dir_str = dir.as_str();
            let dir_prefix = format!("{dir_str}/");
            let overlaps_adapted = workspaces.iter().any(|ws| {
                if ws.adapter_id == "generic" || ws.workspace_root.is_root_marker() {
                    return false;
                }
                let ws_str = ws.workspace_root.as_str();
                ws_str == dir_str
                    || ws_str.starts_with(&dir_prefix)
                    || dir_str.starts_with(&format!("{ws_str}/"))
            });
            return !overlaps_adapted;
        }
        cursor = dir.parent_dir();
    }

    false
}

pub fn select_adapter_for_path<'a>(
    adapters: &'a [&'a dyn LanguageAdapter],
    workspaces: &'a [AdapterMatch],
    path: &RepoRelPath,
) -> Option<(&'a dyn LanguageAdapter, &'a AdapterMatch)> {
    let mut best: Option<(&'a dyn LanguageAdapter, &'a AdapterMatch, usize, bool)> = None;
    for ws in workspaces {
        let is_inside = ws.workspace_root.is_root_marker()
            || path.as_str() == ws.workspace_root.as_str()
            || path
                .as_str()
                .starts_with(&format!("{}/", ws.workspace_root.as_str()));
        if !is_inside {
            continue;
        }
        let Some(&adapter) = adapters.iter().find(|a| a.id() == ws.adapter_id) else {
            continue;
        };
        if !adapter.owns_file(path) {
            continue;
        }
        let is_specific = adapter.id() != "generic";
        let prefix_len = if ws.workspace_root.is_root_marker() {
            0
        } else {
            ws.workspace_root.as_str().len()
        };
        let replace = match best {
            None => true,
            Some((_, _, best_len, best_specific)) => {
                (is_specific && !best_specific)
                    || (is_specific == best_specific && prefix_len > best_len)
            }
        };
        if replace {
            best = Some((adapter, ws, prefix_len, is_specific));
        }
    }
    best.map(|(a, w, _, _)| (a, w))
}

fn build_shallow_impact(
    req: &GraphAnalyseRequest<'_>,
    workspaces: Vec<AdapterMatch>,
    started: Instant,
    detail: String,
) -> GraphImpact {
    let all_packages: BTreeSet<PackageId> = workspaces
        .iter()
        .filter(|w| w.adapter_id != "generic")
        .map(|w| w.package_id.clone())
        .collect();
    GraphImpact {
        base_rev: req.base_rev.to_owned(),
        head_rev: req.head_rev.to_owned(),
        mode: GraphMode::FullFallback,
        workspaces,
        fallback_reasons: vec![FallbackReason::ShallowHistory { detail }],
        fallback_packages: BTreeSet::new(),
        changed_files: Vec::new(),
        changed_adapted_files: Vec::new(),
        affected_files: Vec::new(),
        affected_packages: all_packages,
        no_op_files: Vec::new(),
        changed_symbols: Vec::new(),
        selected_tests: Vec::new(),
        all_tests: Vec::new(),
        traces: Vec::new(),
        analysis_ms: started.elapsed().as_millis() as u64,
        cache_hit: false,
        cache_delta_files: 0,
        coverage_hits: 0,
        should_run_ci: true,
    }
}
