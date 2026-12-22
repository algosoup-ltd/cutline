use crate::adapter_registry::AdapterRegistry;
use crate::cli_router::{CoverageAction, CoverageArgs, CoverageIngestArgs};
use cutline_core::adapter_contract::{AdapterMatch, LanguageAdapter};
use cutline_core::coverage_report::{
    RawCoverageHit, merge_into_coverage_index, parse_coverage_py_json, parse_go_coverprofile,
    parse_istanbul_per_test_json, parse_lcov,
};
use cutline_core::exit_codes::{EXIT_FAILURE, EXIT_OK, EXIT_USAGE};
use cutline_core::graph_ir::TestUnit;
use cutline_core::identifiers::RepoRelPath;
use cutline_core::snapshot_store::{
    CacheLoadOutcome, CoverageIndex, GraphSnapshot, SNAPSHOT_SCHEMA_VERSION, SnapshotStore,
};
use cutline_tia::git_diff_reader::GitDiffReader;
use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

pub fn run_coverage_command(args: &CoverageArgs) -> i32 {
    match &args.action {
        CoverageAction::Ingest(ingest) => run_coverage_ingest(ingest),
    }
}

fn run_coverage_ingest(args: &CoverageIngestArgs) -> i32 {
    let repo_root = match args.repo.canonicalize() {
        Ok(p) => p,
        Err(err) => {
            eprintln!(
                "error: invalid repository path '{}': {err}",
                args.repo.display()
            );
            return EXIT_USAGE;
        }
    };

    if args.lcov.is_empty()
        && args.coverage_py_json.is_empty()
        && args.istanbul_json.is_empty()
        && args.go_cover.is_empty()
    {
        eprintln!(
            "error: pass at least one coverage input (--lcov, --coverage-py-json, --istanbul-json, or --go-cover)"
        );
        return EXIT_USAGE;
    }

    let cache_path = args
        .cache
        .clone()
        .unwrap_or_else(|| repo_root.join(".cutline").join("graph.bin.zst"));

    let mut snapshot = match SnapshotStore::load(&cache_path) {
        CacheLoadOutcome::Loaded(snap) => snap,
        CacheLoadOutcome::Missing | CacheLoadOutcome::Invalidated { .. } => {
            match build_fresh_snapshot(&repo_root) {
                Ok(snap) => snap,
                Err(msg) => {
                    eprintln!("error: {msg}");
                    return EXIT_FAILURE;
                }
            }
        }
    };

    let mut all_hits: Vec<RawCoverageHit> = Vec::new();
    for path in &args.coverage_py_json {
        let Ok(raw) = fs::read_to_string(path) else {
            eprintln!("error: cannot read coverage.py JSON '{}'", path.display());
            return EXIT_FAILURE;
        };
        match parse_coverage_py_json(&raw) {
            Ok(hits) => all_hits.extend(hits),
            Err(err) => {
                eprintln!("error: {}: {err}", path.display());
                return EXIT_FAILURE;
            }
        }
    }
    for path in &args.lcov {
        let Ok(raw) = fs::read_to_string(path) else {
            eprintln!("error: cannot read LCOV report '{}'", path.display());
            return EXIT_FAILURE;
        };
        match parse_lcov(&raw, args.test_key.as_deref()) {
            Ok(hits) => all_hits.extend(hits),
            Err(err) => {
                eprintln!("error: {}: {err}", path.display());
                return EXIT_FAILURE;
            }
        }
    }
    for path in &args.istanbul_json {
        let Ok(raw) = fs::read_to_string(path) else {
            eprintln!(
                "error: cannot read Istanbul/Vitest JSON '{}'",
                path.display()
            );
            return EXIT_FAILURE;
        };
        match parse_istanbul_per_test_json(&raw) {
            Ok(hits) => all_hits.extend(hits),
            Err(err) => {
                eprintln!("error: {}: {err}", path.display());
                return EXIT_FAILURE;
            }
        }
    }
    for path in &args.go_cover {
        let Some(ref key) = args.test_key else {
            eprintln!("error: --go-cover requires --test-key <TestName|file::TestName>");
            return EXIT_USAGE;
        };
        let Ok(raw) = fs::read_to_string(path) else {
            eprintln!("error: cannot read Go coverprofile '{}'", path.display());
            return EXIT_FAILURE;
        };
        match parse_go_coverprofile(&raw, key, args.go_module.as_deref()) {
            Ok(hits) => all_hits.extend(hits),
            Err(err) => {
                eprintln!("error: {}: {err}", path.display());
                return EXIT_FAILURE;
            }
        }
    }

    let discovered_tests: Vec<TestUnit> = snapshot
        .fragments
        .values()
        .flat_map(|f| f.tests.iter().cloned())
        .collect();

    let mut cov_index = snapshot
        .coverage_index
        .take()
        .unwrap_or_else(CoverageIndex::default);
    cov_index.coverage_rev = Some(snapshot.git_rev.clone());
    let stats = merge_into_coverage_index(&mut cov_index, &all_hits, &discovered_tests);
    snapshot.coverage_index = Some(cov_index);

    match SnapshotStore::save(&cache_path, &snapshot) {
        Ok(bytes) => {
            println!(
                "cutline coverage ingest | raw_hits={} | matched={} | unmatched={} | files={} | spans={} | cache={} ({bytes} bytes)",
                stats.raw_hits,
                stats.matched_hits,
                stats.unmatched_hits,
                stats.files_indexed,
                stats.spans_stored,
                cache_path.display()
            );
            EXIT_OK
        }
        Err(err) => {
            eprintln!("error: {err}");
            EXIT_FAILURE
        }
    }
}

fn build_fresh_snapshot(repo_root: &Path) -> Result<GraphSnapshot, String> {
    let head = GitDiffReader::resolve_commit(repo_root, "HEAD")
        .map_err(|e| format!("failed resolving HEAD for snapshot init: {e}"))?;
    let registry = AdapterRegistry::default_builtin();
    let adapters = registry.as_slice();
    let mut workspaces: Vec<AdapterMatch> = Vec::new();
    for adapter in &adapters {
        let found = adapter
            .detect(repo_root)
            .map_err(|e| format!("adapter '{}' detect failed: {e}", adapter.id()))?;
        workspaces.extend(found);
    }

    let tracked = GitDiffReader::list_tracked_files(repo_root, &head)
        .map_err(|e| format!("failed listing tracked files: {e}"))?;
    let mut fragments = BTreeMap::new();
    for path in tracked {
        let Some((adapter, ws)) = pick_specific_adapter(&adapters, &workspaces, &path) else {
            continue;
        };
        if let Ok(Some(bytes)) = GitDiffReader::read_blob(repo_root, &head, &path)
            && let Ok(frag) = adapter.extract_fragment(repo_root, ws, &path, &bytes)
        {
            fragments.insert(frag.path.clone(), frag);
        }
    }

    Ok(GraphSnapshot {
        schema_version: SNAPSHOT_SCHEMA_VERSION,
        git_rev: head,
        workspaces,
        fragments,
        package_deps: Vec::new(),
        coverage_index: None,
    })
}

fn pick_specific_adapter<'a>(
    adapters: &'a [&'a dyn LanguageAdapter],
    workspaces: &'a [AdapterMatch],
    path: &RepoRelPath,
) -> Option<(&'a dyn LanguageAdapter, &'a AdapterMatch)> {
    let mut best: Option<(&'a dyn LanguageAdapter, &'a AdapterMatch, usize)> = None;
    for ws in workspaces {
        if ws.adapter_id == "generic" {
            continue;
        }
        let inside = ws.workspace_root.is_root_marker()
            || path.as_str() == ws.workspace_root.as_str()
            || path
                .as_str()
                .starts_with(&format!("{}/", ws.workspace_root.as_str()));
        if !inside {
            continue;
        }
        let Some(&adapter) = adapters.iter().find(|a| a.id() == ws.adapter_id) else {
            continue;
        };
        if !adapter.owns_file(path) {
            continue;
        }
        let prefix_len = if ws.workspace_root.is_root_marker() {
            0
        } else {
            ws.workspace_root.as_str().len()
        };
        if best.is_none_or(|(_, _, b)| prefix_len > b) {
            best = Some((adapter, ws, prefix_len));
        }
    }
    best.map(|(a, w, _)| (a, w))
}
