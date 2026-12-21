use crate::dependency_graph::DependencyGraph;
use cutline_core::graph_ir::TestUnit;
use cutline_core::identifiers::{RepoRelPath, TestId};
use cutline_core::selection_plan::BlastTrace;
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
    pub reason: String,
}

#[derive(Debug, Default)]
pub struct BlastRadiusResult {
    pub selected_tests: BTreeMap<TestId, TestUnit>,
    pub traces: BTreeMap<TestId, BlastTrace>,
}

/// Computes the minimal safe set of affected tests via symbol-aware reverse BFS over `graph`.
///
/// Key property: barrel re-export files (`export * from './a'` or `export { Foo } from './a'`)
/// preserve `FileTaint::Symbols` so editing `AlbumService` in a shared `services/index.ts` barrel
/// does not pull in tests that only import `UserService`.
pub fn compute_blast_radius(graph: &DependencyGraph, seeds: &[ImpactSeed]) -> BlastRadiusResult {
    let mut result = BlastRadiusResult::default();
    let mut taint_by_file: BTreeMap<RepoRelPath, FileTaint> = BTreeMap::new();
    let mut path_trace: BTreeMap<RepoRelPath, (String, Vec<String>)> = BTreeMap::new();
    let mut queue: VecDeque<RepoRelPath> = VecDeque::new();

    for seed in seeds {
        if let Some(ref local_names) = seed.intra_file_only_symbols {
            let affected_ids = graph.intra_file_reverse_closure(&seed.path, local_names);
            let mut affected_names = local_names.clone();
            let mut exported_reached = BTreeSet::new();

            if let Some(fragment) = graph.fragments.get(&seed.path) {
                for sym in &fragment.symbols {
                    if affected_ids.contains(&sym.id) {
                        affected_names.insert(sym.name.clone());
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

        enqueue_taint(
            &seed.path,
            seed.taint.clone(),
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
                    let affected_ids = graph.intra_file_reverse_closure(&current_path, names);
                    let mut affected_names = names.clone();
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

        // Propagate along reverse import edges.
        if let Some(links) = graph.reverse_importers.get(&current_path) {
            for link in links {
                let propagated = propagate_across_edge(&current_taint, &link.edge);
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
    target_taint: &FileTaint,
    edge: &cutline_core::graph_ir::ImportEdge,
) -> Option<FileTaint> {
    match target_taint {
        FileTaint::WholeFile => Some(FileTaint::WholeFile),
        FileTaint::Symbols(tainted_names) => {
            if edge.is_reexport {
                if edge.is_wildcard || edge.imported_names.is_empty() {
                    // Barrel `export * from './service'` preserves exact tainted symbol names!
                    Some(FileTaint::Symbols(tainted_names.clone()))
                } else {
                    let overlap: BTreeSet<String> = edge
                        .imported_names
                        .iter()
                        .filter(|n| tainted_names.contains(*n))
                        .cloned()
                        .collect();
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
                let matches = edge
                    .imported_names
                    .iter()
                    .any(|n| tainted_names.contains(n));
                if matches {
                    // Importer uses the modified symbol; conservatively taint importer's exports.
                    Some(FileTaint::WholeFile)
                } else {
                    None
                }
            }
        }
    }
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
                    },
                    ImportEdge {
                        target_path: Some(user_svc.clone()),
                        raw_specifier: "./user.service".to_owned(),
                        imported_names: vec![],
                        is_wildcard: true,
                        is_reexport: true,
                        is_unresolved: false,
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
            reason: "symbol square modified".to_owned(),
        }];
        let res = compute_blast_radius(&graph, &seeds);
        assert_eq!(res.selected_tests.len(), 1);
        assert_eq!(
            res.selected_tests.values().next().unwrap().filter_token,
            "test_square"
        );
    }
}
