use crate::dependency_graph::DependencyGraph;
use cutline_core::coverage_report::LineRange;
use cutline_core::graph_ir::TestUnit;
use cutline_core::identifiers::{RepoRelPath, TestId};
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
    pub selected_tests: BTreeMap<TestId, TestUnit>,
    pub traces: BTreeMap<TestId, BlastTrace>,
    pub coverage_hits: usize,
}

/// Computes the minimal safe set of affected tests via symbol-aware reverse BFS over `graph`.
///
/// Key properties:
/// - Barrel re-export files (`export * from './a'` or `export { Foo } from './a'`) preserve
///   `FileTaint::Symbols` so editing `AlbumService` does not pull in `UserService` specs.
/// - Qualified method taints (`ClassName::methodName`) match importers of `ClassName` and isolate
///   leaf test files that never invoke `methodName` while still propagating through factories.
pub fn compute_blast_radius(graph: &DependencyGraph, seeds: &[ImpactSeed]) -> BlastRadiusResult {
    compute_blast_radius_with_coverage(graph, seeds, None)
}

/// Gen 2 hybrid entrypoint: unions static reverse-BFS hits with optional dynamic per-test coverage.
pub fn compute_blast_radius_with_coverage(
    graph: &DependencyGraph,
    seeds: &[ImpactSeed],
    coverage_index: Option<&CoverageIndex>,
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
        if let Some(ref local_names) = seed.intra_file_only_symbols {
            let expanded_local = expand_method_names(local_names);
            let affected_ids = graph.intra_file_reverse_closure(&seed.path, &expanded_local);
            let mut affected_names = expanded_local;
            let mut exported_reached = BTreeSet::new();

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
            select_matching_tests_in_file(
                graph,
                &seed.path,
                &affected_names,
                &seed.reason,
                &[seed.path.as_str().to_owned()],
                &mut result,
            );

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

    result
}

fn propagate_across_edge(
    graph: &DependencyGraph,
    _target_path: &RepoRelPath,
    target_taint: &FileTaint,
    importer_path: &RepoRelPath,
    edge: &cutline_core::graph_ir::ImportEdge,
) -> Option<FileTaint> {
    if edge.is_type_only {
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
                _target_path,
                importer_path,
                &imported_set,
                &BTreeSet::new(),
            )
        }
        FileTaint::Symbols(tainted_names) => {
            if edge.is_reexport {
                if edge.is_wildcard || edge.imported_names.is_empty() {
                    // Barrel `export * from './service'` preserves exact tainted symbol/method names!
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
                // Non-reexport wildcard or side-effect import conservatively taints importer.
                Some(FileTaint::WholeFile)
            } else {
                // Match exact symbol imports AND class/type imports when only a method
                // (`ClassName::methodName`) was modified.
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

                // Pure method-level taint: every matched taint in this edge is a specific method
                // (not the whole class header/constructor).
                let all_taints_are_methods = tainted_names.iter().all(|t| t.contains("::"));
                if all_taints_are_methods && !matched_method_leaves.is_empty() {
                    narrow_importer_taint(
                        graph,
                        _target_path,
                        importer_path,
                        &matched_whole_symbols,
                        &matched_method_leaves,
                    )
                } else {
                    narrow_importer_taint(
                        graph,
                        _target_path,
                        importer_path,
                        &matched_whole_symbols,
                        &BTreeSet::new(),
                    )
                }
            }
        }
    }
}

/// Maps a set of tainted imported names inside `importer_path` to ONLY the symbols in
/// `importer_path` that transitively reference them (preventing unrelated sibling exports in
/// shared utility files like `asset-utils.ts` from fanning out to the whole repository).
///
/// When `method_leaves` is non-empty, only specific methods on an imported class/type changed:
/// - In a leaf test file (nothing imports it), if the file never references any modified method
///   name and has no parse degradation, it is safely skipped.
/// - In non-test files, factories/DI wrappers that reference the class still propagate safely
///   so downstream consumers calling the method are never missed.
fn narrow_importer_taint(
    graph: &DependencyGraph,
    target_path: &RepoRelPath,
    importer_path: &RepoRelPath,
    imported_tainted_names: &BTreeSet<String>,
    method_leaves: &BTreeSet<String>,
) -> Option<FileTaint> {
    let Some(frag) = graph.fragments.get(importer_path) else {
        return Some(FileTaint::WholeFile);
    };

    if frag.parse_degraded {
        return Some(FileTaint::WholeFile);
    }

    // Positive-evidence method-level isolation inside leaf test files:
    // Only skip a leaf test file when (a) nothing imports it, (b) it mentions ZERO tainted method
    // names, AND (c) it positively references at least one UNTOUCHED sibling method of the same
    // class/type (e.g. `delete.spec.ts` calls `svc.delete()` while only `rename()` changed).
    // If a test file imports `AlbumService` without directly invoking any known method (e.g. DI
    // container / `TestingModule`), fail closed and select it.
    if !method_leaves.is_empty() && frag.is_test_file {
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

    // If top-level non-symbol code references a tainted import (e.g. module-level side effects
    // or decorators outside declarations), fail closed to WholeFile.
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
        // Importer imported the symbol (e.g. type-only or unused in exported functions).
        // Still check if the file itself contains inline unit tests that reference it.
        if !frag.tests.is_empty() {
            Some(FileTaint::Symbols(lookup_names))
        } else {
            None
        }
    } else {
        Some(FileTaint::Symbols(affected_exported))
    }
}

/// Expands qualified method names (`ClassName::method`) to also include their bare method leaf
/// (`method`) for intra-file identifier/property reference matching.
fn expand_method_names(names: &BTreeSet<String>) -> BTreeSet<String> {
    let mut out = names.clone();
    for name in names {
        if let Some((_, leaf)) = name.rsplit_once("::") {
            out.insert(leaf.to_owned());
        }
    }
    out
}

/// Finds bare method names belonging to `owners` in `target_path` (or transitively re-exported
/// through a barrel) that were NOT tainted.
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
    use cutline_core::graph_ir::{FileFragment, ImportEdge, SymbolDecl, SymbolKind, SymbolRef};
    use cutline_core::identifiers::{ContentHash, PackageId, SymbolId};

    #[test]
    fn barrel_reexport_keeps_sibling_services_isolated() {
        let album_svc = RepoRelPath::parse("src/services/album.service.ts").unwrap();
        let user_svc = RepoRelPath::parse("src/services/user.service.ts").unwrap();
        let barrel = RepoRelPath::parse("src/services/index.ts").unwrap();
        let album_spec = RepoRelPath::parse("src/services/album.service.spec.ts").unwrap();
        let user_spec = RepoRelPath::parse("src/services/user.service.spec.ts").unwrap();
        let pkg = PackageId::new("server");

        let mut fragments = BTreeMap::new();
        fragments.insert(
            album_svc.clone(),
            FileFragment {
                path: album_svc.clone(),
                package: pkg.clone(),
                language: "ts".to_owned(),
                file_hash: ContentHash::hash_bytes(b"album"),
                top_level_hash: ContentHash::hash_bytes(b""),
                is_test_file: false,
                symbols: vec![SymbolDecl {
                    id: SymbolId::new(&album_svc, "AlbumService"),
                    name: "AlbumService".to_owned(),
                    kind: SymbolKind::Class,
                    ast_body_hash: ContentHash::hash_bytes(b"v2"),
                    is_exported: true,
                    is_test: false,
                    start_line: 1,
                    end_line: 10,
                }],
                tests: Vec::new(),
                imports: Vec::new(),
                symbol_refs: Vec::new(),
                safety_triggers: Vec::new(),
                parse_degraded: false,
            },
        );
        fragments.insert(
            user_svc.clone(),
            FileFragment {
                path: user_svc.clone(),
                package: pkg.clone(),
                language: "ts".to_owned(),
                file_hash: ContentHash::hash_bytes(b"user"),
                top_level_hash: ContentHash::hash_bytes(b""),
                is_test_file: false,
                symbols: vec![],
                tests: Vec::new(),
                imports: Vec::new(),
                symbol_refs: Vec::new(),
                safety_triggers: Vec::new(),
                parse_degraded: false,
            },
        );
        fragments.insert(
            barrel.clone(),
            FileFragment {
                path: barrel.clone(),
                package: pkg.clone(),
                language: "ts".to_owned(),
                file_hash: ContentHash::hash_bytes(b"barrel"),
                top_level_hash: ContentHash::hash_bytes(b""),
                is_test_file: false,
                symbols: vec![],
                tests: Vec::new(),
                imports: vec![
                    ImportEdge {
                        target_path: Some(album_svc.clone()),
                        raw_specifier: "./album.service".to_owned(),
                        imported_names: vec![],
                        is_wildcard: true,
                        is_reexport: true,
                        is_unresolved: false,
                        is_type_only: false,
                    },
                    ImportEdge {
                        target_path: Some(user_svc.clone()),
                        raw_specifier: "./user.service".to_owned(),
                        imported_names: vec![],
                        is_wildcard: true,
                        is_reexport: true,
                        is_unresolved: false,
                        is_type_only: false,
                    },
                ],
                symbol_refs: Vec::new(),
                safety_triggers: Vec::new(),
                parse_degraded: false,
            },
        );
        fragments.insert(
            album_spec.clone(),
            FileFragment {
                path: album_spec.clone(),
                package: pkg.clone(),
                language: "ts".to_owned(),
                file_hash: ContentHash::hash_bytes(b"album_spec"),
                top_level_hash: ContentHash::hash_bytes(b""),
                is_test_file: true,
                symbols: vec![],
                tests: vec![TestUnit {
                    id: TestId::new("ts", &album_spec, "AlbumService works"),
                    adapter: "ts".to_owned(),
                    package: pkg.clone(),
                    file: album_spec.clone(),
                    symbol_name: None,
                    filter_token: "AlbumService works".to_owned(),
                }],
                imports: vec![ImportEdge {
                    target_path: Some(barrel.clone()),
                    raw_specifier: "./index".to_owned(),
                    imported_names: vec!["AlbumService".to_owned()],
                    is_wildcard: false,
                    is_reexport: false,
                    is_unresolved: false,
                    is_type_only: false,
                }],
                symbol_refs: Vec::new(),
                safety_triggers: Vec::new(),
                parse_degraded: false,
            },
        );
        fragments.insert(
            user_spec.clone(),
            FileFragment {
                path: user_spec.clone(),
                package: pkg.clone(),
                language: "ts".to_owned(),
                file_hash: ContentHash::hash_bytes(b"user_spec"),
                top_level_hash: ContentHash::hash_bytes(b""),
                is_test_file: true,
                symbols: vec![],
                tests: vec![TestUnit {
                    id: TestId::new("ts", &user_spec, "UserService works"),
                    adapter: "ts".to_owned(),
                    package: pkg,
                    file: user_spec.clone(),
                    symbol_name: None,
                    filter_token: "UserService works".to_owned(),
                }],
                imports: vec![ImportEdge {
                    target_path: Some(barrel),
                    raw_specifier: "./index".to_owned(),
                    imported_names: vec!["UserService".to_owned()],
                    is_wildcard: false,
                    is_reexport: false,
                    is_unresolved: false,
                    is_type_only: false,
                }],
                symbol_refs: Vec::new(),
                safety_triggers: Vec::new(),
                parse_degraded: false,
            },
        );

        let graph = DependencyGraph::from_fragments(fragments);
        let seeds = vec![ImpactSeed {
            path: album_svc,
            taint: FileTaint::Symbols(BTreeSet::from(["AlbumService".to_owned()])),
            intra_file_only_symbols: None,
            changed_lines: None,
            reason: "symbol AlbumService modified".to_owned(),
        }];
        let res = compute_blast_radius(&graph, &seeds);
        assert_eq!(res.selected_tests.len(), 1);
        assert!(res.selected_tests.values().any(|t| t.file == album_spec));
    }

    #[test]
    fn same_file_private_symbol_isolates_sibling_tests() {
        let math = RepoRelPath::parse("src/math.rs").unwrap();
        let pkg = PackageId::new("math");
        let sq_id = SymbolId::new(&math, "square");
        let rt_id = SymbolId::new(&math, "sqrt");
        let t_sq_id = SymbolId::new(&math, "test_square");
        let t_rt_id = SymbolId::new(&math, "test_sqrt");

        let mut fragments = BTreeMap::new();
        fragments.insert(
            math.clone(),
            FileFragment {
                path: math.clone(),
                package: pkg.clone(),
                language: "rust".to_owned(),
                file_hash: ContentHash::hash_bytes(b"math"),
                top_level_hash: ContentHash::hash_bytes(b""),
                is_test_file: false,
                symbols: vec![
                    SymbolDecl {
                        id: sq_id,
                        name: "square".to_owned(),
                        kind: SymbolKind::Function,
                        ast_body_hash: ContentHash::hash_bytes(b"1"),
                        is_exported: false,
                        is_test: false,
                        start_line: 1,
                        end_line: 3,
                    },
                    SymbolDecl {
                        id: rt_id,
                        name: "sqrt".to_owned(),
                        kind: SymbolKind::Function,
                        ast_body_hash: ContentHash::hash_bytes(b"2"),
                        is_exported: false,
                        is_test: false,
                        start_line: 4,
                        end_line: 6,
                    },
                    SymbolDecl {
                        id: t_sq_id.clone(),
                        name: "test_square".to_owned(),
                        kind: SymbolKind::Test,
                        ast_body_hash: ContentHash::hash_bytes(b"3"),
                        is_exported: false,
                        is_test: true,
                        start_line: 8,
                        end_line: 10,
                    },
                    SymbolDecl {
                        id: t_rt_id.clone(),
                        name: "test_sqrt".to_owned(),
                        kind: SymbolKind::Test,
                        ast_body_hash: ContentHash::hash_bytes(b"4"),
                        is_exported: false,
                        is_test: true,
                        start_line: 11,
                        end_line: 13,
                    },
                ],
                tests: vec![
                    TestUnit {
                        id: TestId::new("rust", &math, "test_square"),
                        adapter: "rust".to_owned(),
                        package: pkg.clone(),
                        file: math.clone(),
                        symbol_name: Some("test_square".to_owned()),
                        filter_token: "test_square".to_owned(),
                    },
                    TestUnit {
                        id: TestId::new("rust", &math, "test_sqrt"),
                        adapter: "rust".to_owned(),
                        package: pkg,
                        file: math.clone(),
                        symbol_name: Some("test_sqrt".to_owned()),
                        filter_token: "test_sqrt".to_owned(),
                    },
                ],
                imports: vec![],
                symbol_refs: vec![
                    SymbolRef {
                        from_symbol: Some(t_sq_id),
                        target_name: "square".to_owned(),
                    },
                    SymbolRef {
                        from_symbol: Some(t_rt_id),
                        target_name: "sqrt".to_owned(),
                    },
                ],
                safety_triggers: vec![],
                parse_degraded: false,
            },
        );

        let graph = DependencyGraph::from_fragments(fragments);
        let seeds = vec![ImpactSeed {
            path: math,
            taint: FileTaint::Symbols(BTreeSet::from(["square".to_owned()])),
            intra_file_only_symbols: Some(BTreeSet::from(["square".to_owned()])),
            changed_lines: None,
            reason: "symbol square modified".to_owned(),
        }];
        let res = compute_blast_radius(&graph, &seeds);
        assert_eq!(res.selected_tests.len(), 1);
        assert_eq!(
            res.selected_tests.values().next().unwrap().filter_token,
            "test_square"
        );
    }

    #[test]
    fn cross_file_symbol_propagation_stops_at_unrelated_sibling_exports() {
        // Mirrors real Immich web topology:
        // `layout.ts` (updateGeometry) -> `utils.ts` (usesManager vs getRatio) -> `ratio.spec.ts` (imports only getRatio)
        // Editing `updateGeometry` must select `manager.spec.ts` and NOT `ratio.spec.ts`.
        let layout = RepoRelPath::parse("src/layout.ts").unwrap();
        let utils = RepoRelPath::parse("src/utils.ts").unwrap();
        let mgr_spec = RepoRelPath::parse("src/manager.spec.ts").unwrap();
        let ratio_spec = RepoRelPath::parse("src/ratio.spec.ts").unwrap();
        let pkg = PackageId::new("web");

        let uses_mgr_id = SymbolId::new(&utils, "usesManager");
        let get_ratio_id = SymbolId::new(&utils, "getRatio");

        let mut fragments = BTreeMap::new();
        fragments.insert(
            layout.clone(),
            FileFragment {
                path: layout.clone(),
                package: pkg.clone(),
                language: "ts".to_owned(),
                file_hash: ContentHash::hash_bytes(b"layout"),
                top_level_hash: ContentHash::hash_bytes(b""),
                is_test_file: false,
                symbols: vec![SymbolDecl {
                    id: SymbolId::new(&layout, "updateGeometry"),
                    name: "updateGeometry".to_owned(),
                    kind: SymbolKind::Function,
                    ast_body_hash: ContentHash::hash_bytes(b"v2"),
                    is_exported: true,
                    is_test: false,
                    start_line: 1,
                    end_line: 5,
                }],
                tests: vec![],
                imports: vec![],
                symbol_refs: vec![],
                safety_triggers: vec![],
                parse_degraded: false,
            },
        );
        fragments.insert(
            utils.clone(),
            FileFragment {
                path: utils.clone(),
                package: pkg.clone(),
                language: "ts".to_owned(),
                file_hash: ContentHash::hash_bytes(b"utils"),
                top_level_hash: ContentHash::hash_bytes(b""),
                is_test_file: false,
                symbols: vec![
                    SymbolDecl {
                        id: uses_mgr_id.clone(),
                        name: "usesManager".to_owned(),
                        kind: SymbolKind::Function,
                        ast_body_hash: ContentHash::hash_bytes(b"u1"),
                        is_exported: true,
                        is_test: false,
                        start_line: 1,
                        end_line: 3,
                    },
                    SymbolDecl {
                        id: get_ratio_id,
                        name: "getRatio".to_owned(),
                        kind: SymbolKind::Function,
                        ast_body_hash: ContentHash::hash_bytes(b"u2"),
                        is_exported: true,
                        is_test: false,
                        start_line: 5,
                        end_line: 7,
                    },
                ],
                tests: vec![],
                imports: vec![ImportEdge {
                    target_path: Some(layout.clone()),
                    raw_specifier: "./layout".to_owned(),
                    imported_names: vec!["updateGeometry".to_owned()],
                    is_wildcard: false,
                    is_reexport: false,
                    is_unresolved: false,
                    is_type_only: false,
                }],
                symbol_refs: vec![SymbolRef {
                    from_symbol: Some(uses_mgr_id),
                    target_name: "updateGeometry".to_owned(),
                }],
                safety_triggers: vec![],
                parse_degraded: false,
            },
        );
        fragments.insert(
            mgr_spec.clone(),
            FileFragment {
                path: mgr_spec.clone(),
                package: pkg.clone(),
                language: "ts".to_owned(),
                file_hash: ContentHash::hash_bytes(b"ms"),
                top_level_hash: ContentHash::hash_bytes(b""),
                is_test_file: true,
                symbols: vec![],
                tests: vec![TestUnit {
                    id: TestId::new("ts", &mgr_spec, "usesManager works"),
                    adapter: "ts".to_owned(),
                    package: pkg.clone(),
                    file: mgr_spec.clone(),
                    symbol_name: None,
                    filter_token: "usesManager works".to_owned(),
                }],
                imports: vec![ImportEdge {
                    target_path: Some(utils.clone()),
                    raw_specifier: "./utils".to_owned(),
                    imported_names: vec!["usesManager".to_owned()],
                    is_wildcard: false,
                    is_reexport: false,
                    is_unresolved: false,
                    is_type_only: false,
                }],
                symbol_refs: vec![],
                safety_triggers: vec![],
                parse_degraded: false,
            },
        );
        fragments.insert(
            ratio_spec.clone(),
            FileFragment {
                path: ratio_spec.clone(),
                package: pkg.clone(),
                language: "ts".to_owned(),
                file_hash: ContentHash::hash_bytes(b"rs"),
                top_level_hash: ContentHash::hash_bytes(b""),
                is_test_file: true,
                symbols: vec![],
                tests: vec![TestUnit {
                    id: TestId::new("ts", &ratio_spec, "getRatio works"),
                    adapter: "ts".to_owned(),
                    package: pkg,
                    file: ratio_spec.clone(),
                    symbol_name: None,
                    filter_token: "getRatio works".to_owned(),
                }],
                imports: vec![ImportEdge {
                    target_path: Some(utils),
                    raw_specifier: "./utils".to_owned(),
                    imported_names: vec!["getRatio".to_owned()],
                    is_wildcard: false,
                    is_reexport: false,
                    is_unresolved: false,
                    is_type_only: false,
                }],
                symbol_refs: vec![],
                safety_triggers: vec![],
                parse_degraded: false,
            },
        );

        let graph = DependencyGraph::from_fragments(fragments);
        let seeds = vec![ImpactSeed {
            path: layout,
            taint: FileTaint::Symbols(BTreeSet::from(["updateGeometry".to_owned()])),
            intra_file_only_symbols: None,
            changed_lines: None,
            reason: "updateGeometry modified".to_owned(),
        }];
        let res = compute_blast_radius(&graph, &seeds);
        assert_eq!(res.selected_tests.len(), 1);
        assert!(res.selected_tests.values().any(|t| t.file == mgr_spec));
    }

    #[test]
    fn gen2_coverage_intersects_only_modified_line_ranges() {
        use cutline_core::snapshot_store::{CoverageIndex, LineCoverageSpan};

        let route = RepoRelPath::parse("server/src/routes.ts").unwrap();
        let e2e = RepoRelPath::parse("web/e2e/albums.spec.ts").unwrap();
        let pkg = PackageId::new("web");
        let e2e_tid = TestId::new("ts", &e2e, "creates album via HTTP");

        let mut fragments = BTreeMap::new();
        fragments.insert(
            route.clone(),
            FileFragment {
                path: route.clone(),
                package: PackageId::new("server"),
                language: "ts".to_owned(),
                file_hash: ContentHash::hash_bytes(b"routes"),
                top_level_hash: ContentHash::hash_bytes(b""),
                is_test_file: false,
                symbols: vec![],
                tests: vec![],
                imports: vec![],
                symbol_refs: vec![],
                safety_triggers: vec![],
                parse_degraded: false,
            },
        );
        // Zero static import between `web/e2e/albums.spec.ts` and `server/src/routes.ts`!
        fragments.insert(
            e2e.clone(),
            FileFragment {
                path: e2e.clone(),
                package: pkg.clone(),
                language: "ts".to_owned(),
                file_hash: ContentHash::hash_bytes(b"e2e"),
                top_level_hash: ContentHash::hash_bytes(b""),
                is_test_file: true,
                symbols: vec![],
                tests: vec![TestUnit {
                    id: e2e_tid.clone(),
                    adapter: "ts".to_owned(),
                    package: pkg,
                    file: e2e,
                    symbol_name: Some("creates album via HTTP".to_owned()),
                    filter_token: "creates album via HTTP".to_owned(),
                }],
                imports: vec![],
                symbol_refs: vec![],
                safety_triggers: vec![],
                parse_degraded: false,
            },
        );

        let graph = DependencyGraph::from_fragments(fragments);
        let cov = CoverageIndex {
            coverage_rev: None,
            spans_by_file: BTreeMap::from([(
                route.clone(),
                vec![LineCoverageSpan {
                    start_line: 10,
                    end_line: 15,
                    test_ids: vec![e2e_tid.clone()],
                }],
            )]),
        };

        // Modifying uncovered lines 40..=42 must NOT pull the E2E test.
        let miss_seed = vec![ImpactSeed {
            path: route.clone(),
            taint: FileTaint::WholeFile,
            intra_file_only_symbols: None,
            changed_lines: Some(vec![LineRange::new(40, 42)]),
            reason: "uncovered route edited".to_owned(),
        }];
        let miss = compute_blast_radius_with_coverage(&graph, &miss_seed, Some(&cov));
        assert!(miss.selected_tests.is_empty());
        assert_eq!(miss.coverage_hits, 0);

        // Modifying covered line 12 MUST pull the E2E test despite zero static import edge.
        let hit_seed = vec![ImpactSeed {
            path: route,
            taint: FileTaint::WholeFile,
            intra_file_only_symbols: None,
            changed_lines: Some(vec![LineRange::new(12, 12)]),
            reason: "covered route edited".to_owned(),
        }];
        let hit = compute_blast_radius_with_coverage(&graph, &hit_seed, Some(&cov));
        assert_eq!(hit.selected_tests.len(), 1);
        assert_eq!(hit.coverage_hits, 1);
        assert!(hit.selected_tests.contains_key(&e2e_tid));
    }
}
