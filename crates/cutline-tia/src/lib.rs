pub mod blast_radius;
pub mod boundary_propagator;
pub mod dependency_graph;
pub mod fail_closed_guard;
pub mod git_diff_reader;
pub mod symbol_differ;

use crate::blast_radius::{FileTaint, ImpactSeed, compute_blast_radius_with_coverage};
use crate::boundary_propagator::evaluate_boundaries;
use crate::dependency_graph::DependencyGraph;
use crate::fail_closed_guard::FailClosedGuard;
use crate::git_diff_reader::{ChangeKind, GitDiffReader, GitError};
use crate::symbol_differ::{FileDiffOutcome, diff_fragments};
use cutline_core::adapter_contract::{
    AdapterError, AdapterMatch, CommandBuildOptions, ExecSpec, LanguageAdapter,
};
use cutline_core::coverage_report::LineRange;
use cutline_core::cutline_config::CutlineConfig;
use cutline_core::graph_ir::{FileFragment, TestUnit};
use cutline_core::identifiers::{PackageId, RepoRelPath, SymbolId};
use cutline_core::selection_plan::{
    FallbackReason, SELECTION_PLAN_SCHEMA_VERSION, SelectionMode, SelectionPlan,
};
use cutline_core::snapshot_store::{
    CacheLoadOutcome, CoverageIndex, GraphSnapshot, SNAPSHOT_SCHEMA_VERSION, SnapshotStore,
};
use rayon::prelude::*;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::time::Instant;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum TiaError {
    #[error("git error: {0}")]
    Git(#[from] GitError),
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
    pub config: &'a CutlineConfig,
    pub adapters: &'a [&'a dyn LanguageAdapter],
}

/// Runs standalone, language-agnostic Test Impact Analysis over `base_rev..head_rev`.
///
/// INVARIANT: Any ambiguity (shallow clone, corrupt cache that cannot be rebuilt, lockfile/config
/// changes, parse errors, unadapted FFI/root languages) fails closed to package or full-suite
/// fallback with explicit `fallback_reasons`.
pub fn analyse_impact(req: &AnalyseRequest<'_>) -> Result<SelectionPlan, TiaError> {
    analyse_impact_with_inventory(req).map(|(plan, _)| plan)
}

/// Runs TIA and returns both the `SelectionPlan` and the exact deduplicated full test inventory
/// discovered for `head_rev` (so callers like `cutline matrix` never re-read a mutable cache).
pub fn analyse_impact_with_inventory(
    req: &AnalyseRequest<'_>,
) -> Result<(SelectionPlan, Vec<TestUnit>), TiaError> {
    let started = Instant::now();
    let guard = FailClosedGuard::from_config(req.config);

    // 1. Detect all active workspaces across registered adapters.
    let mut workspaces: Vec<AdapterMatch> = Vec::new();
    for adapter in req.adapters {
        let mut found = adapter.detect(req.repo_root)?;
        if let Some(filter) = req.package_filter {
            found.retain(|m| {
                m.package_id.as_str() == filter
                    || m.workspace_root.as_str() == filter
                    || m.workspace_root.as_str().starts_with(filter)
            });
        }
        workspaces.extend(found);
    }

    // 2. Verify git history completeness; fail closed on shallow clones rather than running 0 tests.
    let resolved_base = match GitDiffReader::resolve_commit(req.repo_root, req.base_rev) {
        Ok(sha) => sha,
        Err(GitError::MissingRevision { rev, detail }) => {
            return Ok((
                build_shallow_fallback(
                    req,
                    &workspaces,
                    started,
                    format!("cannot resolve base revision '{rev}': {detail}"),
                )?,
                Vec::new(),
            ));
        }
        Err(err) => return Err(TiaError::Git(err)),
    };
    let resolved_head = match GitDiffReader::resolve_commit(req.repo_root, req.head_rev) {
        Ok(sha) => sha,
        Err(GitError::MissingRevision { rev, detail }) => {
            return Ok((
                build_shallow_fallback(
                    req,
                    &workspaces,
                    started,
                    format!("cannot resolve head revision '{rev}': {detail}"),
                )?,
                Vec::new(),
            ));
        }
        Err(err) => return Err(TiaError::Git(err)),
    };
    let merge_base = match GitDiffReader::merge_base(req.repo_root, &resolved_base, &resolved_head)
    {
        Ok(mb) => mb,
        Err(GitError::MissingRevision { detail, .. }) => {
            return Ok((
                build_shallow_fallback(
                    req,
                    &workspaces,
                    started,
                    format!("missing merge-base (likely shallow clone): {detail}"),
                )?,
                Vec::new(),
            ));
        }
        Err(err) => return Err(TiaError::Git(err)),
    };

    // Diff from `merge_base..head` (three-dot PR semantics) so unrelated commits that landed on
    // `base` after the PR branched never pollute the PR's blast radius or trigger false fallbacks.
    let diff_entries = GitDiffReader::diff_files(req.repo_root, &merge_base, &resolved_head)?;
    let changed_files: Vec<RepoRelPath> = diff_entries.iter().map(|c| c.path.clone()).collect();
    let changed_lines_by_file: BTreeMap<RepoRelPath, Vec<LineRange>> =
        GitDiffReader::diff_changed_lines(req.repo_root, &merge_base, &resolved_head)
            .unwrap_or_default();

    // 3. Load cached graph snapshot (with ancestor incremental delta sync) or index cold at `head`.
    let mut cache_warnings: Vec<FallbackReason> = Vec::new();
    let (graph, cache_was_hit, cache_delta_files, coverage_index) = load_or_build_graph(
        req,
        &guard,
        &workspaces,
        &resolved_head,
        &mut cache_warnings,
    )?;

    let all_tests = graph.all_tests();
    let total_discovered_tests = all_tests.len();

    // Persist refreshed snapshot at `resolved_head` when requested so subsequent PRs hit warm.
    if req.update_cache
        && (!cache_was_hit || cache_delta_files > 0)
        && let Some(ref cache_path) = req.cache_path
    {
        let snapshot = GraphSnapshot {
            schema_version: SNAPSHOT_SCHEMA_VERSION,
            git_rev: resolved_head.clone(),
            workspaces: workspaces.clone(),
            fragments: graph.fragments.clone(),
            coverage_index: coverage_index.clone(),
        };
        let _ = SnapshotStore::save(cache_path, &snapshot);
    }

    // 4. Evaluate global fail-closed triggers and workspace-scoped lockfiles before graph traversal.
    let mut global_reasons: Vec<FallbackReason> = Vec::new();
    let mut pre_fallback_packages: BTreeSet<PackageId> = BTreeSet::new();
    let mut pre_package_reasons: Vec<FallbackReason> = Vec::new();

    for entry in &diff_entries {
        if let Some(reason) = guard.check_global_trigger(&entry.path) {
            global_reasons.push(reason);
            continue;
        }
        if guard.is_lockfile(&entry.path) {
            let scoped = find_workspaces_for_nested_lockfile(&workspaces, &entry.path);
            if !scoped.is_empty() {
                for pkg_id in scoped {
                    pre_fallback_packages.insert(pkg_id);
                }
                pre_package_reasons.push(FallbackReason::LockfileChanged {
                    path: entry.path.clone(),
                });
            } else {
                global_reasons.push(FallbackReason::LockfileChanged {
                    path: entry.path.clone(),
                });
            }
        }
    }

    if !global_reasons.is_empty() {
        let commands = build_commands_for_plan(
            req,
            &workspaces,
            &all_tests,
            &all_tests,
            &BTreeSet::new(),
            true,
        )?;
        let (skipped, reduction_pct) =
            SelectionPlan::compute_reduction(all_tests.len(), total_discovered_tests);
        return Ok((
            SelectionPlan {
                schema_version: SELECTION_PLAN_SCHEMA_VERSION,
                base_rev: resolved_base,
                head_rev: resolved_head,
                mode: SelectionMode::FullFallback,
                fallback_reasons: global_reasons,
                fallback_packages: Vec::new(),
                changed_files,
                no_op_files: Vec::new(),
                changed_symbols: Vec::new(),
                selected_tests: all_tests.clone(),
                total_discovered_tests,
                skipped_tests: skipped,
                reduction_pct,
                analysis_ms: started.elapsed().as_millis() as u64,
                cache_hit: cache_was_hit,
                cache_delta_files,
                coverage_hits: 0,
                traces: Vec::new(),
                commands,
            },
            all_tests,
        ));
    }

    // Only intersect exact line hunks against Gen 2 coverage when the coverage report was
    // collected at `merge_base`; otherwise fail closed to file-level coverage so shifted lines
    // can never silently miss a covered test.
    let coverage_aligned_to_base = coverage_index
        .as_ref()
        .and_then(|c| c.coverage_rev.as_deref())
        .is_some_and(|rev| rev == merge_base);

    // 5. Diff each changed file's base vs head AST fragments & collect seeds/triggers.
    let mut seeds: Vec<ImpactSeed> = Vec::new();
    let mut no_op_files: Vec<RepoRelPath> = Vec::new();
    let mut changed_symbols: Vec<SymbolId> = Vec::new();
    let mut head_fragments_for_boundary: Vec<FileFragment> = Vec::new();
    let mut informational_reasons: Vec<FallbackReason> = Vec::new();
    let has_adapted_workspaces = workspaces.iter().any(|w| w.adapter_id != "generic");

    for entry in &diff_entries {
        if guard.is_non_runtime_doc(&entry.path) || guard.is_lockfile(&entry.path) {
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

        // When falling through to `"generic"`, scope the fallback to the narrowest enclosing
        // subdirectory adapted workspace (if one exists) rather than blowing up the whole repo.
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

        let file_lines = match entry.kind {
            ChangeKind::Modified if coverage_aligned_to_base => {
                changed_lines_by_file.get(&entry.path).cloned()
            }
            _ => None,
        };

        match diff_fragments(base_frag.as_ref(), head_frag.as_ref()) {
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
    let all_packages: Vec<PackageId> = workspaces
        .iter()
        .filter(|w| w.adapter_id != "generic")
        .map(|w| w.package_id.clone())
        .collect();
    let boundary_refs: Vec<&FileFragment> = head_fragments_for_boundary.iter().collect();
    let boundary = evaluate_boundaries(&boundary_refs, &all_packages);

    global_reasons.extend(boundary.full_fallback_reasons);
    if !global_reasons.is_empty() {
        let all_tests = graph.all_tests();
        let total = all_tests.len();
        let commands = build_commands_for_plan(
            req,
            &workspaces,
            &all_tests,
            &all_tests,
            &BTreeSet::new(),
            true,
        )?;
        let (skipped, reduction_pct) = SelectionPlan::compute_reduction(total, total);
        return Ok((
            SelectionPlan {
                schema_version: SELECTION_PLAN_SCHEMA_VERSION,
                base_rev: resolved_base,
                head_rev: resolved_head,
                mode: SelectionMode::FullFallback,
                fallback_reasons: global_reasons,
                fallback_packages: Vec::new(),
                changed_files,
                no_op_files,
                changed_symbols,
                selected_tests: all_tests.clone(),
                total_discovered_tests: total,
                skipped_tests: skipped,
                reduction_pct,
                analysis_ms: started.elapsed().as_millis() as u64,
                cache_hit: cache_was_hit,
                cache_delta_files,
                coverage_hits: 0,
                traces: Vec::new(),
                commands,
            },
            all_tests,
        ));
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
    let mut blast = compute_blast_radius_with_coverage(&graph, &seeds, coverage_index.as_ref());
    let mut fallback_packages = boundary.fallback_packages;
    fallback_packages.extend(pre_fallback_packages);
    for pkg in &fallback_packages {
        for test in graph.tests_in_package(pkg) {
            blast.selected_tests.entry(test.id.clone()).or_insert(test);
        }
    }

    let selected_tests: Vec<TestUnit> = blast.selected_tests.into_values().collect();
    let traces = blast.traces.into_values().collect();
    let all_tests = graph.all_tests();
    let total_discovered_tests = all_tests.len();

    let mode = if !fallback_packages.is_empty() {
        SelectionMode::PackageFallback
    } else {
        SelectionMode::Selected
    };

    let mut fallback_reasons = cache_warnings;
    fallback_reasons.extend(pre_package_reasons);
    fallback_reasons.extend(boundary.package_fallback_reasons);
    fallback_reasons.extend(informational_reasons);

    let commands = build_commands_for_plan(
        req,
        &workspaces,
        &selected_tests,
        &all_tests,
        &fallback_packages,
        false,
    )?;

    let (skipped_tests, reduction_pct) =
        SelectionPlan::compute_reduction(selected_tests.len(), total_discovered_tests);

    Ok((
        SelectionPlan {
            schema_version: SELECTION_PLAN_SCHEMA_VERSION,
            base_rev: resolved_base,
            head_rev: resolved_head,
            mode,
            fallback_reasons,
            fallback_packages: fallback_packages.into_iter().collect(),
            changed_files,
            no_op_files,
            changed_symbols,
            selected_tests,
            total_discovered_tests,
            skipped_tests,
            reduction_pct,
            analysis_ms: started.elapsed().as_millis() as u64,
            cache_hit: cache_was_hit,
            cache_delta_files,
            coverage_hits: blast.coverage_hits,
            traces,
            commands,
        },
        all_tests,
    ))
}

fn load_or_build_graph(
    req: &AnalyseRequest<'_>,
    guard: &FailClosedGuard,
    workspaces: &[AdapterMatch],
    resolved_head: &str,
    cache_warnings: &mut Vec<FallbackReason>,
) -> Result<(DependencyGraph, bool, usize, Option<CoverageIndex>), TiaError> {
    let mut preserved_coverage: Option<CoverageIndex> = None;

    if let Some(ref cache_path) = req.cache_path {
        match SnapshotStore::load(cache_path) {
            CacheLoadOutcome::Loaded(snapshot) => {
                preserved_coverage = snapshot.coverage_index.clone();
                if snapshot.git_rev == resolved_head && snapshot.workspaces == workspaces {
                    let graph = DependencyGraph::from_fragments(snapshot.fragments);
                    return Ok((graph, true, 0, snapshot.coverage_index));
                }

                // Ancestor-aware incremental delta sync: patch the cached graph from any known
                // commit `snapshot.git_rev..resolved_head` when every adapted-code change is an
                // in-place modification (ignoring added/deleted/renamed non-graph docs, changelogs,
                // or unadapted assets that are never stored in `graph.fragments`) and no workspace
                // manifests changed.
                if snapshot.workspaces == workspaces
                    && GitDiffReader::resolve_commit(req.repo_root, &snapshot.git_rev).is_ok()
                    && let Ok(delta) =
                        GitDiffReader::diff_files(req.repo_root, &snapshot.git_rev, resolved_head)
                    && delta.len() <= req.config.cache_max_delta_files
                    && delta.iter().all(|c| match &c.kind {
                        ChangeKind::Modified => true,
                        ChangeKind::Added | ChangeKind::Deleted => {
                            is_non_graph_path(guard, req.adapters, workspaces, &c.path)
                        }
                        ChangeKind::Renamed { from } => {
                            is_non_graph_path(guard, req.adapters, workspaces, &c.path)
                                && is_non_graph_path(guard, req.adapters, workspaces, from)
                        }
                    })
                    && !delta.iter().any(|c| is_workspace_manifest(&c.path))
                {
                    let delta_count = delta.len();
                    let mut graph = DependencyGraph::from_fragments(snapshot.fragments);
                    let mut deleted_paths: Vec<RepoRelPath> = Vec::new();
                    let mut extract_targets: Vec<(
                        &dyn LanguageAdapter,
                        &AdapterMatch,
                        RepoRelPath,
                    )> = Vec::new();

                    for change in &delta {
                        if is_non_graph_path(guard, req.adapters, workspaces, &change.path) {
                            continue;
                        }
                        match &change.kind {
                            ChangeKind::Deleted => {
                                deleted_paths.push(change.path.clone());
                            }
                            ChangeKind::Renamed { from } => {
                                deleted_paths.push(from.clone());
                                if let Some((adapter, ws)) =
                                    select_adapter_for_path(req.adapters, workspaces, &change.path)
                                    && adapter.id() != "generic"
                                {
                                    extract_targets.push((adapter, ws, change.path.clone()));
                                }
                            }
                            ChangeKind::Added | ChangeKind::Modified => {
                                if let Some((adapter, ws)) =
                                    select_adapter_for_path(req.adapters, workspaces, &change.path)
                                    && adapter.id() != "generic"
                                {
                                    extract_targets.push((adapter, ws, change.path.clone()));
                                }
                            }
                        }
                    }

                    let extracted: Result<Vec<Option<FileFragment>>, TiaError> = extract_targets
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

                    let updated: Vec<FileFragment> = extracted?.into_iter().flatten().collect();
                    graph.apply_delta(updated, &deleted_paths);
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
    let tracked = GitDiffReader::list_tracked_files(req.repo_root, resolved_head)?;
    let extract_targets: Vec<(&dyn LanguageAdapter, &AdapterMatch, RepoRelPath)> = tracked
        .into_iter()
        .filter_map(|path| {
            let (adapter, ws) = select_adapter_for_path(req.adapters, workspaces, &path)?;
            // Skip generic fallback adapter during full-repo cold scan (it only matters on changed files).
            if adapter.id() == "generic" {
                return None;
            }
            Some((adapter, ws, path))
        })
        .collect();

    let extracted: Result<Vec<Option<FileFragment>>, TiaError> = extract_targets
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
        DependencyGraph::from_fragments(fragments),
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
            | "tsconfig.json"
            | "pyproject.toml"
            | "setup.py"
            | "setup.cfg"
            | "pytest.ini"
            | "cutline.toml"
    ) || name.starts_with("tsconfig.")
        || name.starts_with("vitest.config.")
        || name.starts_with("jest.config.")
}

/// Finds all non-generic subdirectory workspaces owned by a nested lockfile's directory
/// (e.g. `native/Cargo.lock` matches every crate under `native/`).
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
            // If any crate in this nested workspace crosses a language boundary (PyO3/N-API/WASM)
            // or is a proc-macro, fail closed globally so downstream language suites never miss
            // dependency-driven regressions.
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

/// Finds the narrowest non-generic, non-root adapted workspace enclosing `path`.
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

/// Returns true only when `path` clearly lives inside an independent foreign-ecosystem subproject
/// (e.g. `mobile/pubspec.yaml` for Flutter/Dart) that is neither native/FFI/schema nor overlapping
/// with any adapted workspace. Native C/C++/Lua/IDL/build files ALWAYS return false (fail closed).
fn is_isolated_foreign_subproject(
    repo_root: &Path,
    path: &RepoRelPath,
    workspaces: &[AdapterMatch],
) -> bool {
    let ext = path.extension().unwrap_or("");
    let file_name = path.file_name().unwrap_or("");

    // Never isolate native/FFI/embedded/schema/infrastructure files.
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

    // Walk up ancestor directories strictly below repo_root looking for a foreign manifest.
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
            // Confirm no adapted non-root workspace overlaps with this foreign subproject dir.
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

fn select_adapter_for_path<'a>(
    adapters: &'a [&'a dyn LanguageAdapter],
    workspaces: &'a [AdapterMatch],
    path: &RepoRelPath,
) -> Option<(&'a dyn LanguageAdapter, &'a AdapterMatch)> {
    // Prefer specific language adapters over `"generic"`, matching longest workspace_root prefix.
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

fn build_shallow_fallback(
    req: &AnalyseRequest<'_>,
    workspaces: &[AdapterMatch],
    started: Instant,
    detail: String,
) -> Result<SelectionPlan, TiaError> {
    let commands = build_commands_for_plan(req, workspaces, &[], &[], &BTreeSet::new(), true)?;
    Ok(SelectionPlan {
        schema_version: SELECTION_PLAN_SCHEMA_VERSION,
        base_rev: req.base_rev.to_owned(),
        head_rev: req.head_rev.to_owned(),
        mode: SelectionMode::FullFallback,
        fallback_reasons: vec![FallbackReason::ShallowHistory { detail }],
        fallback_packages: Vec::new(),
        changed_files: Vec::new(),
        no_op_files: Vec::new(),
        changed_symbols: Vec::new(),
        selected_tests: Vec::new(),
        total_discovered_tests: 0,
        skipped_tests: 0,
        reduction_pct: 0.0,
        analysis_ms: started.elapsed().as_millis() as u64,
        cache_hit: false,
        cache_delta_files: 0,
        coverage_hits: 0,
        traces: Vec::new(),
        commands,
    })
}
