use crate::dependency_graph::DependencyGraph;
use cutline_core::coverage_report::LineRange;
use cutline_core::graph_ir::{PropagationMode, TestUnit};
use cutline_core::identifiers::{PackageId, RepoRelPath, TestId};
use cutline_core::selection_plan::BlastTrace;
use cutline_core::snapshot_store::CoverageIndex;
use std::collections::{BTreeMap, BTreeSet, VecDeque};

/// Taint granularity attached to a file node during reverse-BFS propagation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FileTaint {
    /// Only these specific exported symbol names are affected (keeps barrel `index.ts` files precise).
    Symbols(BTreeSet<String>),
    /// Whole file is affected (top-level edit, deleted/added file, or wildcard non-reexport usage).
    WholeFile,
}

impl FileTaint {
    fn merge(&mut self, incoming: &Self) -> bool {
        match (&mut *self, incoming) {
            (Self::WholeFile, _) => false,
            (_, Self::WholeFile) => {
                *self = Self::WholeFile;
                true
            }
            (Self::Symbols(existing), Self::Symbols(new_names)) => {
                let mut changed = false;
                for name in new_names {
                    if existing.insert(name.clone()) {
                        changed = true;
                    }
                }
                changed
            }
        }
    }
}

/// Seed entry feeding reverse transitive closure.
#[derive(Debug, Clone)]
pub struct ImpactSeed {
    pub path: RepoRelPath,
    pub taint: FileTaint,
    /// When `Some`, selects only intra-file symbols inside `path` before deciding whether to
    /// propagate across importers (supports same-file `square()` vs `sqrt()` isolation).
    pub intra_file_only_symbols: Option<BTreeSet<String>>,
    /// Exact 1-based changed line ranges from `git diff -U0` (used for line-accurate Gen 2 coverage).
    /// `None` means whole-file match (e.g. file added/deleted/renamed).
    pub changed_lines: Option<Vec<LineRange>>,
    pub reason: String,
}

#[derive(Debug, Default)]
pub struct BlastRadiusResult {
    pub affected_files: BTreeMap<RepoRelPath, FileTaint>,
    pub affected_packages: BTreeSet<PackageId>,
    pub selected_tests: BTreeMap<TestId, TestUnit>,
    pub traces: BTreeMap<TestId, BlastTrace>,
    pub coverage_hits: usize,
}

/// Computes minimal safe affected files, packages, and tests under `PropagationMode::RuntimeOnly`.
pub fn compute_blast_radius(graph: &DependencyGraph, seeds: &[ImpactSeed]) -> BlastRadiusResult {
    compute_blast_radius_for_mode(graph, seeds, None, PropagationMode::RuntimeOnly)
}

/// Gen 2 hybrid entrypoint (`RuntimeOnly`): unions static reverse-BFS with optional dynamic coverage.
pub fn compute_blast_radius_with_coverage(
    graph: &DependencyGraph,
    seeds: &[ImpactSeed],
    coverage_index: Option<&CoverageIndex>,
) -> BlastRadiusResult {
    compute_blast_radius_for_mode(graph, seeds, coverage_index, PropagationMode::RuntimeOnly)
}

/// Unified reverse-BFS engine parameterised by `PropagationMode`:
/// - `RuntimeOnly` (`cutline tia`): skips `import type` edges; isolates leaf test files cleanly.
/// - `CompileAndRuntime` (`cutline scope`): follows `import type` edges and expands `affected_packages`
///   transitively across `DependencyGraph::reverse_package_deps`.
pub fn compute_blast_radius_for_mode(
    graph: &DependencyGraph,
    seeds: &[ImpactSeed],
    coverage_index: Option<&CoverageIndex>,
    mode: PropagationMode,
) -> BlastRadiusResult {
    let mut result = BlastRadiusResult::default();
    let mut taint_by_file: BTreeMap<RepoRelPath, FileTaint> = BTreeMap::new();
    let mut path_trace: BTreeMap<RepoRelPath, (String, Vec<String>)> = BTreeMap::new();
    let mut queue: VecDeque<RepoRelPath> = VecDeque::new();

    // Seed optional Gen 2 dynamic coverage union for directly modified lines (or full file when unknown).
    if let Some(cov) = coverage_index {
        let test_lookup: BTreeMap<TestId, TestUnit> = graph
            .all_tests()
            .into_iter()
            .map(|t| (t.id.clone(), t))
            .collect();
        let mut cov_selected: BTreeSet<TestId> = BTreeSet::new();
        for seed in seeds {
            if let Some(spans) = cov.spans_by_file.get(&seed.path) {
                for span in spans {
                    let span_range = LineRange::new(span.start_line, span.end_line);
                    let overlaps = match &seed.changed_lines {
                        Some(ranges) => ranges.iter().any(|r| r.overlaps(span_range)),
                        None => true,
                    };
                    if !overlaps {
                        continue;
                    }
                    for tid in &span.test_ids {
                        if let Some(unit) = test_lookup.get(tid) {
                            cov_selected.insert(tid.clone());
                            result.affected_packages.insert(unit.package.clone());
                            record_test(
                                unit,
                                "dynamic coverage line overlap (Gen 2)",
                                &[format!(
                                    "{}:{}-{}",
                                    seed.path.as_str(),
                                    span.start_line,
                                    span.end_line
                                )],
                                &mut result,
                            );
                        }
                    }
                }
            }
        }
        result.coverage_hits = cov_selected.len();
    }

    for seed in seeds {
        // Always record seeded file & owning package as affected.
        if let Some(frag) = graph.fragments.get(&seed.path) {
            result.affected_packages.insert(frag.package.clone());
        }
        result
            .affected_files
            .entry(seed.path.clone())
            .and_modify(|existing| {
                existing.merge(&seed.taint);
            })
            .or_insert_with(|| seed.taint.clone());

        if let Some(ref local_names) = seed.intra_file_only_symbols {
            let expanded_local = expand_method_names(local_names);
            let affected_ids = graph.intra_file_reverse_closure(&seed.path, &expanded_local);
            let mut affected_names = expanded_local;
            let mut exported_reached = BTreeSet::new();

            let is_test_file = graph
                .fragments
                .get(&seed.path)
                .is_some_and(|f| f.is_test_file);

            if let Some(fragment) = graph.fragments.get(&seed.path) {
                for sym in &fragment.symbols {
                    if affected_ids.contains(&sym.id) {
                        affected_names.insert(sym.name.clone());
                        if let Some((_, m)) = sym.name.rsplit_once("::") {
                            affected_names.insert(m.to_owned());
                        }
                        if sym.is_exported {
                            exported_reached.insert(sym.name.clone());
                        }
                    }
                }
            }

            // Select matching tests inside this file directly.
            let before = result.selected_tests.len();
            select_matching_tests_in_file(
                graph,
                &seed.path,
                &affected_names,
                &seed.reason,
                &[seed.path.as_str().to_owned()],
                &mut result,
            );

            // Fail-closed invariant (fixes vite e89f6490 & react-router 1fc3bcb3 bug class):
            // When a non-test helper function or constant inside a test file changes and no
            // individual `TestUnit` matched by `symbol_name` (e.g. anonymous Vitest/Jest `it(...)`
            // callbacks), select all tests in that test file instead of returning 0 tests.
            if is_test_file
                && result.selected_tests.len() == before
                && let Some(tests) = graph.tests_by_file.get(&seed.path)
            {
                for test in tests {
                    record_test(
                        test,
                        &seed.reason,
                        &[seed.path.as_str().to_owned()],
                        &mut result,
                    );
                }
            }

            // If an intra-file change reached an exported symbol, propagate outward across importers!
            if !exported_reached.is_empty() {
                enqueue_taint(
                    &seed.path,
                    FileTaint::Symbols(exported_reached),
                    &seed.reason,
                    vec![seed.path.as_str().to_owned()],
                    &mut taint_by_file,
                    &mut path_trace,
                    &mut queue,
                );
            }
            continue;
        }

        // For exported symbol seeds (e.g. `AlbumService::rename`), expand intra-file callers inside
        // the defining file FIRST so sibling methods calling `this.rename()` also taint outward.
        let seeded_taint = match &seed.taint {
            FileTaint::Symbols(names) => {
                let expanded = expand_method_names(names);
                let affected_ids = graph.intra_file_reverse_closure(&seed.path, &expanded);
                let mut combined = names.clone();
                if let Some(fragment) = graph.fragments.get(&seed.path) {
                    for sym in &fragment.symbols {
                        if affected_ids.contains(&sym.id) && (sym.is_exported || sym.is_test) {
                            combined.insert(sym.name.clone());
                        }
                    }
                }
                FileTaint::Symbols(combined)
            }
            FileTaint::WholeFile => FileTaint::WholeFile,
        };

        enqueue_taint(
            &seed.path,
            seeded_taint,
            &seed.reason,
            vec![seed.path.as_str().to_owned()],
            &mut taint_by_file,
            &mut path_trace,
            &mut queue,
        );
    }

    while let Some(current_path) = queue.pop_front() {
        let Some(current_taint) = taint_by_file.get(&current_path).cloned() else {
            continue;
        };
        let (seed_reason, hops) = path_trace.get(&current_path).cloned().unwrap_or_else(|| {
            (
                "dependency impacted".to_owned(),
                vec![current_path.as_str().to_owned()],
            )
        });

        result
            .affected_files
            .entry(current_path.clone())
            .and_modify(|existing| {
                existing.merge(&current_taint);
            })
            .or_insert_with(|| current_taint.clone());

        if let Some(frag) = graph.fragments.get(&current_path) {
            result.affected_packages.insert(frag.package.clone());
        }

        // Select tests located directly inside `current_path`.
        if let Some(tests) = graph.tests_by_file.get(&current_path) {
            match &current_taint {
                FileTaint::WholeFile => {
                    for test in tests {
                        record_test(test, &seed_reason, &hops, &mut result);
                    }
                }
                FileTaint::Symbols(names) => {
                    let expanded = expand_method_names(names);
                    let affected_ids = graph.intra_file_reverse_closure(&current_path, &expanded);
                    let mut affected_names = expanded;
                    if let Some(fragment) = graph.fragments.get(&current_path) {
                        for sym in &fragment.symbols {
                            if affected_ids.contains(&sym.id) {
                                affected_names.insert(sym.name.clone());
                            }
                        }
                    }
                    let before = result.selected_tests.len();
                    select_matching_tests_in_file(
                        graph,
                        &current_path,
                        &affected_names,
                        &seed_reason,
                        &hops,
                        &mut result,
                    );
                    // Fail-closed: if a test file imported a tainted symbol from another module
                    // and we couldn't match individual test names (e.g. Jest/Vitest `it(...)`
                    // uses an imported service inside `beforeEach`), select all tests in that test file.
                    if result.selected_tests.len() == before {
                        for test in tests {
                            record_test(test, &seed_reason, &hops, &mut result);
                        }
                    }
                }
            }
        }

        // Propagate along reverse import edges using cross-file symbol-level closure.
        if let Some(links) = graph.reverse_importers.get(&current_path) {
            for link in links {
                let propagated = propagate_across_edge(
                    graph,
                    &current_path,
                    &current_taint,
                    &link.importer_path,
                    &link.edge,
                    mode,
                );
                if let Some(next_taint) = propagated {
                    let mut next_hops = hops.clone();
                    next_hops.push(link.importer_path.as_str().to_owned());
                    enqueue_taint(
                        &link.importer_path,
                        next_taint,
                        &seed_reason,
                        next_hops,
                        &mut taint_by_file,
                        &mut path_trace,
                        &mut queue,
                    );
                }
            }
        }
    }

    // For CompileAndRuntime (`cutline scope`), also expand affected_packages transitively along
    // workspace manifest dependencies so downstream packages are always rebuilt/typechecked even
    // when cross-package imports weren't statically resolved at file granularity.
    if mode == PropagationMode::CompileAndRuntime && !result.affected_packages.is_empty() {
        let transitive = graph.transitive_dependent_packages(&result.affected_packages);
        result.affected_packages = transitive;
    }

    result
}

fn propagate_across_edge(
    graph: &DependencyGraph,
    target_path: &RepoRelPath,
    target_taint: &FileTaint,
    importer_path: &RepoRelPath,
    edge: &cutline_core::graph_ir::ImportEdge,
    mode: PropagationMode,
) -> Option<FileTaint> {
    if edge.is_type_only && mode == PropagationMode::RuntimeOnly {
        return None;
    }

    match target_taint {
        FileTaint::WholeFile => {
            if edge.is_reexport {
                return Some(FileTaint::WholeFile);
            }
            if edge.is_wildcard || edge.imported_names.is_empty() {
                return Some(FileTaint::WholeFile);
            }
            let imported_set: BTreeSet<String> = edge.imported_names.iter().cloned().collect();
            narrow_importer_taint(
                graph,
                target_path,
                importer_path,
                &imported_set,
                &BTreeSet::new(),
                mode,
            )
        }
        FileTaint::Symbols(tainted_names) => {
            if edge.is_reexport {
                if edge.is_wildcard || edge.imported_names.is_empty() {
                    Some(FileTaint::Symbols(tainted_names.clone()))
                } else {
                    let mut overlap = BTreeSet::new();
                    for tainted in tainted_names {
                        let owner = tainted.split("::").next().unwrap_or(tainted);
                        if edge
                            .imported_names
                            .iter()
                            .any(|n| n == tainted || n == owner)
                        {
                            overlap.insert(tainted.clone());
                        }
                    }
                    if overlap.is_empty() {
                        None
                    } else {
                        Some(FileTaint::Symbols(overlap))
                    }
                }
            } else if edge.is_wildcard || edge.imported_names.is_empty() {
                Some(FileTaint::WholeFile)
            } else {
                let mut matched_whole_symbols = BTreeSet::new();
                let mut matched_method_leaves = BTreeSet::new();
                for tainted in tainted_names {
                    if let Some((owner, method)) = tainted.rsplit_once("::") {
                        if edge
                            .imported_names
                            .iter()
                            .any(|n| n == owner || n == tainted)
                        {
                            matched_method_leaves.insert(method.to_owned());
                            matched_whole_symbols.insert(owner.to_owned());
                        }
                    } else if edge.imported_names.iter().any(|n| n == tainted) {
                        matched_whole_symbols.insert(tainted.clone());
                    }
                }

                if matched_whole_symbols.is_empty() {
                    return None;
                }

                let all_taints_are_methods = tainted_names.iter().all(|t| t.contains("::"));
                if all_taints_are_methods && !matched_method_leaves.is_empty() {
                    narrow_importer_taint(
                        graph,
                        target_path,
                        importer_path,
                        &matched_whole_symbols,
                        &matched_method_leaves,
                        mode,
                    )
                } else {
                    narrow_importer_taint(
                        graph,
                        target_path,
                        importer_path,
                        &matched_whole_symbols,
                        &BTreeSet::new(),
                        mode,
                    )
                }
            }
        }
    }
}

fn narrow_importer_taint(
    graph: &DependencyGraph,
    target_path: &RepoRelPath,
    importer_path: &RepoRelPath,
    imported_tainted_names: &BTreeSet<String>,
    method_leaves: &BTreeSet<String>,
    mode: PropagationMode,
) -> Option<FileTaint> {
    let Some(frag) = graph.fragments.get(importer_path) else {
        return Some(FileTaint::WholeFile);
    };

    if frag.parse_degraded {
        return Some(FileTaint::WholeFile);
    }

    if mode == PropagationMode::RuntimeOnly && !method_leaves.is_empty() && frag.is_test_file {
        let has_importers = graph
            .reverse_importers
            .get(importer_path)
            .is_some_and(|v| !v.is_empty());
        if !has_importers {
            let mentions_tainted = frag
                .symbol_refs
                .iter()
                .any(|r| method_leaves.contains(&r.target_name));
            if !mentions_tainted {
                let untouched_siblings = collect_untouched_sibling_methods(
                    graph,
                    target_path,
                    imported_tainted_names,
                    method_leaves,
                );
                let mentions_untouched_sibling = !untouched_siblings.is_empty()
                    && frag
                        .symbol_refs
                        .iter()
                        .any(|r| untouched_siblings.contains(&r.target_name));
                if mentions_untouched_sibling {
                    return None;
                }
            }
        }
        return Some(FileTaint::WholeFile);
    }

    if frag.is_test_file || frag.symbols.is_empty() {
        return Some(FileTaint::WholeFile);
    }

    let touched_top_level = frag
        .symbol_refs
        .iter()
        .any(|r| r.from_symbol.is_none() && imported_tainted_names.contains(&r.target_name));
    if touched_top_level {
        return Some(FileTaint::WholeFile);
    }

    let lookup_names = if !method_leaves.is_empty() {
        let mut combined = imported_tainted_names.clone();
        combined.extend(method_leaves.iter().cloned());
        combined
    } else {
        imported_tainted_names.clone()
    };

    let affected_ids = graph.intra_file_reverse_closure(importer_path, &lookup_names);
    let mut affected_exported: BTreeSet<String> = BTreeSet::new();
    for sym in &frag.symbols {
        if affected_ids.contains(&sym.id) && (sym.is_exported || sym.is_test) {
            affected_exported.insert(sym.name.clone());
        }
    }

    if affected_exported.is_empty() {
        if !frag.tests.is_empty() || mode == PropagationMode::CompileAndRuntime {
            Some(FileTaint::Symbols(lookup_names))
        } else {
            None
        }
    } else {
        Some(FileTaint::Symbols(affected_exported))
    }
}

fn expand_method_names(names: &BTreeSet<String>) -> BTreeSet<String> {
    let mut out = names.clone();
    for name in names {
        if let Some((_, leaf)) = name.rsplit_once("::") {
            out.insert(leaf.to_owned());
        }
    }
    out
}

fn collect_untouched_sibling_methods(
    graph: &DependencyGraph,
    target_path: &RepoRelPath,
    owners: &BTreeSet<String>,
    tainted_leaves: &BTreeSet<String>,
) -> BTreeSet<String> {
    let mut siblings = BTreeSet::new();
    let mut visited = BTreeSet::new();
    let mut stack = vec![target_path.clone()];

    while let Some(path) = stack.pop() {
        if !visited.insert(path.clone()) {
            continue;
        }
        let Some(frag) = graph.fragments.get(&path) else {
            continue;
        };
        for sym in &frag.symbols {
            if let Some((owner, leaf)) = sym.name.rsplit_once("::")
                && owners.contains(owner)
                && !tainted_leaves.contains(leaf)
            {
                siblings.insert(leaf.to_owned());
            }
        }
        for edge in &frag.imports {
            if edge.is_reexport
                && let Some(ref reexport_target) = edge.target_path
            {
                stack.push(reexport_target.clone());
            }
        }
    }
    siblings
}

fn enqueue_taint(
    path: &RepoRelPath,
    taint: FileTaint,
    reason: &str,
    hops: Vec<String>,
    taint_by_file: &mut BTreeMap<RepoRelPath, FileTaint>,
    path_trace: &mut BTreeMap<RepoRelPath, (String, Vec<String>)>,
    queue: &mut VecDeque<RepoRelPath>,
) {
    let changed = match taint_by_file.get_mut(path) {
        Some(existing) => existing.merge(&taint),
        None => {
            taint_by_file.insert(path.clone(), taint);
            true
        }
    };
    if changed {
        path_trace
            .entry(path.clone())
            .or_insert_with(|| (reason.to_owned(), hops));
        queue.push_back(path.clone());
    }
}

fn select_matching_tests_in_file(
    graph: &DependencyGraph,
    path: &RepoRelPath,
    affected_names: &BTreeSet<String>,
    reason: &str,
    hops: &[String],
    result: &mut BlastRadiusResult,
) {
    let Some(tests) = graph.tests_by_file.get(path) else {
        return;
    };
    for test in tests {
        let matched = test
            .symbol_name
            .as_ref()
            .is_some_and(|name| affected_names.contains(name))
            || affected_names.contains(&test.filter_token);
        if matched {
            record_test(test, reason, hops, result);
        }
    }
}

fn record_test(test: &TestUnit, reason: &str, hops: &[String], result: &mut BlastRadiusResult) {
    result
        .selected_tests
        .entry(test.id.clone())
        .or_insert_with(|| test.clone());
    result
        .traces
        .entry(test.id.clone())
        .or_insert_with(|| BlastTrace {
            test_id: test.id.clone(),
            file: test.file.clone(),
            reason: reason.to_owned(),
            hops: hops.to_vec(),
        });
}

#[cfg(test)]
mod tests {
    use super::*;
    use cutline_core::graph_ir::{FileFragment, ImportEdge, SymbolDecl, SymbolKind};
    use cutline_core::identifiers::{ContentHash, SymbolId};

    /// Guarded invariant (vite e89f6490 & react-router 1fc3bcb3 regression class):
    /// Editing a non-test helper function or constant inside a test file whose tests have
    /// `symbol_name: None` (Vitest/Jest anonymous callbacks) MUST fail closed and select all
    /// tests in that test file rather than returning 0 tests.
    #[test]
    fn test_file_helper_edit_fails_closed_to_file_tests() {
        let spec =
            RepoRelPath::parse("playground/js-sourcemap/__tests__/js-sourcemap.spec.ts").unwrap();
        let pkg = PackageId::new("playground");
        let helper_id = SymbolId::new(&spec, "getServedEntryChunk");

        let mut fragments = BTreeMap::new();
        fragments.insert(
            spec.clone(),
            FileFragment {
                path: spec.clone(),
                package: pkg.clone(),
                language: "ts".to_owned(),
                file_hash: ContentHash::hash_bytes(b"spec"),
                top_level_hash: ContentHash::hash_bytes(b""),
                is_test_file: true,
                symbols: vec![SymbolDecl {
                    id: helper_id,
                    name: "getServedEntryChunk".to_owned(),
                    kind: SymbolKind::Function,
                    ast_body_hash: ContentHash::hash_bytes(b"v2"),
                    is_exported: false,
                    is_test: false,
                    start_line: 1,
                    end_line: 5,
                }],
                tests: vec![TestUnit {
                    id: TestId::new("ts", &spec, "sourcemaps work"),
                    adapter: "ts".to_owned(),
                    package: pkg,
                    file: spec.clone(),
                    symbol_name: None,
                    filter_token: "sourcemaps work".to_owned(),
                }],
                imports: Vec::new(),
                symbol_refs: Vec::new(),
                safety_triggers: Vec::new(),
                parse_degraded: false,
                parse_error_in_imports: false,
            },
        );

        let graph = DependencyGraph::from_fragments(fragments);
        let seeds = vec![ImpactSeed {
            path: spec.clone(),
            taint: FileTaint::Symbols(BTreeSet::from(["getServedEntryChunk".to_owned()])),
            intra_file_only_symbols: Some(BTreeSet::from(["getServedEntryChunk".to_owned()])),
            changed_lines: None,
            reason: "helper changed inside test file".to_owned(),
        }];

        let res = compute_blast_radius(&graph, &seeds);
        assert_eq!(res.selected_tests.len(), 1);
        assert!(res.selected_tests.values().any(|t| t.file == spec));
    }

    /// Guarded invariant: `import type` edges are skipped in `RuntimeOnly` (TIA) and followed
    /// in `CompileAndRuntime` (Scope) so `tsc` / typecheckers always validate downstream packages.
    #[test]
    fn type_only_import_edge_diverges_between_runtime_and_compile_modes() {
        let types_file = RepoRelPath::parse("packages/core/src/types.ts").unwrap();
        let consumer_file = RepoRelPath::parse("packages/web/src/app.ts").unwrap();
        let pkg_core = PackageId::new("core");
        let pkg_web = PackageId::new("web");

        let mut fragments = BTreeMap::new();
        fragments.insert(
            types_file.clone(),
            FileFragment {
                path: types_file.clone(),
                package: pkg_core.clone(),
                language: "ts".to_owned(),
                file_hash: ContentHash::hash_bytes(b"types"),
                top_level_hash: ContentHash::hash_bytes(b""),
                is_test_file: false,
                symbols: vec![SymbolDecl {
                    id: SymbolId::new(&types_file, "UserDto"),
                    name: "UserDto".to_owned(),
                    kind: SymbolKind::Interface,
                    ast_body_hash: ContentHash::hash_bytes(b"v2"),
                    is_exported: true,
                    is_test: false,
                    start_line: 1,
                    end_line: 3,
                }],
                tests: Vec::new(),
                imports: Vec::new(),
                symbol_refs: Vec::new(),
                safety_triggers: Vec::new(),
                parse_degraded: false,
                parse_error_in_imports: false,
            },
        );
        fragments.insert(
            consumer_file.clone(),
            FileFragment {
                path: consumer_file.clone(),
                package: pkg_web.clone(),
                language: "ts".to_owned(),
                file_hash: ContentHash::hash_bytes(b"web"),
                top_level_hash: ContentHash::hash_bytes(b""),
                is_test_file: false,
                symbols: vec![SymbolDecl {
                    id: SymbolId::new(&consumer_file, "render"),
                    name: "render".to_owned(),
                    kind: SymbolKind::Function,
                    ast_body_hash: ContentHash::hash_bytes(b"r"),
                    is_exported: true,
                    is_test: false,
                    start_line: 1,
                    end_line: 3,
                }],
                tests: Vec::new(),
                imports: vec![ImportEdge {
                    target_path: Some(types_file.clone()),
                    raw_specifier: "@core/types".to_owned(),
                    imported_names: vec!["UserDto".to_owned()],
                    is_wildcard: false,
                    is_reexport: false,
                    is_unresolved: false,
                    is_type_only: true,
                }],
                symbol_refs: Vec::new(),
                safety_triggers: Vec::new(),
                parse_degraded: false,
                parse_error_in_imports: false,
            },
        );

        let graph = DependencyGraph::from_fragments(fragments);
        let seeds = vec![ImpactSeed {
            path: types_file,
            taint: FileTaint::Symbols(BTreeSet::from(["UserDto".to_owned()])),
            intra_file_only_symbols: None,
            changed_lines: None,
            reason: "interface changed".to_owned(),
        }];

        let runtime =
            compute_blast_radius_for_mode(&graph, &seeds, None, PropagationMode::RuntimeOnly);
        assert!(!runtime.affected_packages.contains(&pkg_web));

        let compile =
            compute_blast_radius_for_mode(&graph, &seeds, None, PropagationMode::CompileAndRuntime);
        assert!(compile.affected_packages.contains(&pkg_core));
        assert!(compile.affected_packages.contains(&pkg_web));
        assert!(compile.affected_files.contains_key(&consumer_file));
    }
}
