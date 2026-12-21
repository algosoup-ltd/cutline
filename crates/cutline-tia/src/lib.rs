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
use crate::git_diff_reader::{ChangeKind, ChangedFile, GitDiffReader, GitError};
use crate::symbol_differ::{FileDiffOutcome, diff_fragments};
use cutline_core::adapter_contract::{AdapterError, AdapterMatch, ExecSpec, LanguageAdapter};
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
/// changes, parse errors, unadapted languages) fails closed to package or full-suite fallback with
/// explicit `fallback_reasons`.
pub fn analyse_impact(req: &AnalyseRequest<'_>) -> Result<SelectionPlan, TiaError> {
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
            return build_shallow_fallback(
                req,
                &workspaces,
                started,
                format!("cannot resolve base revision '{rev}': {detail}"),
            );
        }
        Err(err) => return Err(TiaError::Git(err)),
    };
    let resolved_head = match GitDiffReader::resolve_commit(req.repo_root, req.head_rev) {
        Ok(sha) => sha,
        Err(GitError::MissingRevision { rev, detail }) => {
            return build_shallow_fallback(
                req,
                &workspaces,
                started,
                format!("cannot resolve head revision '{rev}': {detail}"),
            );
        }
        Err(err) => return Err(TiaError::Git(err)),
    };
    let merge_base = match GitDiffReader::merge_base(req.repo_root, &resolved_base, &resolved_head)
    {
        Ok(mb) => mb,
        Err(GitError::MissingRevision { detail, .. }) => {
            return build_shallow_fallback(
                req,
                &workspaces,
                started,
                format!("missing merge-base (likely shallow clone): {detail}"),
            );
        }
        Err(err) => return Err(TiaError::Git(err)),
    };

    // Diff from `merge_base..head` (three-dot PR semantics) so unrelated commits that landed on
    // `base` after the PR branched never pollute the PR's blast radius or trigger false lockfile fallbacks.
    let diff_entries = GitDiffReader::diff_files(req.repo_root, &merge_base, &resolved_head)?;
    let changed_files: Vec<RepoRelPath> = diff_entries.iter().map(|c| c.path.clone()).collect();

    // 3. Load cached graph snapshot or index repository at `head` in parallel.
    let mut cache_warnings: Vec<FallbackReason> = Vec::new();
    let (mut graph, cache_was_hit, coverage_index) = load_or_build_graph(
        req,
        &workspaces,
        &merge_base,
        &resolved_head,
        &diff_entries,
        &mut cache_warnings,
    )?;

    let all_tests = graph.all_tests();
    let total_discovered_tests = all_tests.len();

    // Persist snapshot when requested (e.g. cold start or default-branch build).
    if req.update_cache
        && !cache_was_hit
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

    // 4. Evaluate global fail-closed triggers before fine-grained graph traversal.
    let mut global_reasons: Vec<FallbackReason> = Vec::new();
    for entry in &diff_entries {
        if let Some(reason) = guard.check_global_trigger(&entry.path) {
            global_reasons.push(reason);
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
        return Ok(SelectionPlan {
            schema_version: SELECTION_PLAN_SCHEMA_VERSION,
            base_rev: resolved_base,
            head_rev: resolved_head,
            mode: SelectionMode::FullFallback,
            fallback_reasons: global_reasons,
            fallback_packages: Vec::new(),
            changed_files,
            changed_symbols: Vec::new(),
            selected_tests: all_tests,
            total_discovered_tests,
            skipped_tests: skipped,
            reduction_pct,
            analysis_ms: started.elapsed().as_millis() as u64,
            traces: Vec::new(),
            commands,
        });
    }

    // 5. Diff each changed file's base vs head AST fragments & collect seeds/triggers.
    let mut seeds: Vec<ImpactSeed> = Vec::new();
    let mut changed_symbols: Vec<SymbolId> = Vec::new();
    let mut head_fragments_for_boundary: Vec<FileFragment> = Vec::new();
    let mut updated_fragments: Vec<FileFragment> = Vec::new();
    let mut deleted_paths: Vec<RepoRelPath> = Vec::new();

    for entry in &diff_entries {
        if guard.is_non_runtime_doc(&entry.path) {
            continue;
        }

        // If a package filter is active, ignore changes outside the filtered package unless
        // they hit a global trigger (already checked above).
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

        let base_path = match &entry.kind {
            ChangeKind::Renamed { from } => from,
            _ => &entry.path,
        };
        let base_bytes = GitDiffReader::read_blob(req.repo_root, &merge_base, base_path)?;
        let head_bytes = GitDiffReader::read_blob(req.repo_root, &resolved_head, &entry.path)?;

        let base_frag = match base_bytes {
            Some(ref bytes) => {
                Some(adapter.extract_fragment(req.repo_root, workspace, base_path, bytes)?)
            }
            None => None,
        };
        let head_frag = match head_bytes {
            Some(ref bytes) => {
                Some(adapter.extract_fragment(req.repo_root, workspace, &entry.path, bytes)?)
            }
            None => None,
        };

        if let Some(ref hf) = head_frag {
            head_fragments_for_boundary.push(hf.clone());
            updated_fragments.push(hf.clone());
        } else {
            deleted_paths.push(entry.path.clone());
        }
        if let ChangeKind::Renamed { ref from } = entry.kind {
            deleted_paths.push(from.clone());
        }

        match diff_fragments(base_frag.as_ref(), head_frag.as_ref()) {
            FileDiffOutcome::NoSemanticChange => {}
            FileDiffOutcome::WholeFileChanged { reason } => {
                seeds.push(ImpactSeed {
                    path: entry.path.clone(),
                    taint: FileTaint::WholeFile,
                    intra_file_only_symbols: None,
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
                        reason: format!("exported symbol(s) changed in {}", entry.path),
                    });
                } else {
                    seeds.push(ImpactSeed {
                        path: entry.path.clone(),
                        taint: FileTaint::Symbols(names.clone()),
                        intra_file_only_symbols: Some(names),
                        reason: format!("symbol(s) changed in {}", entry.path),
                    });
                }
            }
        }
    }

    // Apply head delta to cached graph so traversal sees new imports/tests accurately.
    if cache_was_hit && (!updated_fragments.is_empty() || !deleted_paths.is_empty()) {
        graph.apply_delta(updated_fragments, &deleted_paths);
        if req.update_cache
            && let Some(ref cache_path) = req.cache_path
        {
            let refreshed = GraphSnapshot {
                schema_version: SNAPSHOT_SCHEMA_VERSION,
                git_rev: resolved_head.clone(),
                workspaces: workspaces.clone(),
                fragments: graph.fragments.clone(),
                coverage_index: coverage_index.clone(),
            };
            let _ = SnapshotStore::save(cache_path, &refreshed);
        }
    }

    // 6. Evaluate adapter safety triggers & cross-language boundaries.
    let all_packages: Vec<PackageId> = workspaces.iter().map(|w| w.package_id.clone()).collect();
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
        return Ok(SelectionPlan {
            schema_version: SELECTION_PLAN_SCHEMA_VERSION,
            base_rev: resolved_base,
            head_rev: resolved_head,
            mode: SelectionMode::FullFallback,
            fallback_reasons: global_reasons,
            fallback_packages: Vec::new(),
            changed_files,
            changed_symbols,
            selected_tests: all_tests,
            total_discovered_tests: total,
            skipped_tests: skipped,
            reduction_pct,
            analysis_ms: started.elapsed().as_millis() as u64,
            traces: Vec::new(),
            commands,
        });
    }

    for extra_path in boundary.extra_tainted_files {
        seeds.push(ImpactSeed {
            path: extra_path,
            taint: FileTaint::WholeFile,
            intra_file_only_symbols: None,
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
                reason: format!("adapter directory-scope invalidation ({extra_dir})"),
            });
        }
    }

    // 7. Run symbol-aware reverse transitive closure (+ optional Gen 2 coverage union) + merge package fallbacks.
    let mut blast = compute_blast_radius_with_coverage(&graph, &seeds, coverage_index.as_ref());
    let fallback_packages = boundary.fallback_packages;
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
    fallback_reasons.extend(boundary.package_fallback_reasons);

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

    Ok(SelectionPlan {
        schema_version: SELECTION_PLAN_SCHEMA_VERSION,
        base_rev: resolved_base,
        head_rev: resolved_head,
        mode,
        fallback_reasons,
        fallback_packages: fallback_packages.into_iter().collect(),
        changed_files,
        changed_symbols,
        selected_tests,
        total_discovered_tests,
        skipped_tests,
        reduction_pct,
        analysis_ms: started.elapsed().as_millis() as u64,
        traces,
        commands,
    })
}

fn load_or_build_graph(
    req: &AnalyseRequest<'_>,
    workspaces: &[AdapterMatch],
    resolved_base: &str,
    resolved_head: &str,
    diff_entries: &[ChangedFile],
    cache_warnings: &mut Vec<FallbackReason>,
) -> Result<(DependencyGraph, bool, Option<CoverageIndex>), TiaError> {
    if let Some(ref cache_path) = req.cache_path {
        match SnapshotStore::load(cache_path) {
            CacheLoadOutcome::Loaded(snapshot)
                if snapshot.git_rev == resolved_base || snapshot.git_rev == resolved_head =>
            {
                // Warm cache hit! If cached at `base`, caller applies `diff_entries` delta to reach `head`.
                let graph = DependencyGraph::from_fragments(snapshot.fragments);
                if snapshot.git_rev == resolved_base && diff_entries.is_empty() {
                    return Ok((graph, true, snapshot.coverage_index));
                }
                // Keep graph ready for delta application in step 5.
                return Ok((graph, true, snapshot.coverage_index));
            }
            CacheLoadOutcome::Invalidated { reason } => {
                cache_warnings.push(FallbackReason::CacheCorrupted { detail: reason });
            }
            CacheLoadOutcome::Loaded(_) | CacheLoadOutcome::Missing => {}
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

    Ok((DependencyGraph::from_fragments(fragments), false, None))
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
        let specs = adapter.build_run_command(ws, &ws_selected, &ws_all, run_all, req.config)?;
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
        changed_symbols: Vec::new(),
        selected_tests: Vec::new(),
        total_discovered_tests: 0,
        skipped_tests: 0,
        reduction_pct: 0.0,
        analysis_ms: started.elapsed().as_millis() as u64,
        traces: Vec::new(),
        commands,
    })
}
