use cutline_core::graph_ir::{FileFragment, ImportEdge, TestUnit, WorkspacePackageDeps};
use cutline_core::identifiers::{PackageId, RepoRelPath, SymbolId};
use std::collections::{BTreeMap, BTreeSet, VecDeque};

/// Reverse import edge pointing from a target file back to an importing file.
#[derive(Debug, Clone)]
pub struct ReverseImportLink {
    pub importer_path: RepoRelPath,
    pub edge: ImportEdge,
}

/// In-memory reverse-dependency graph built exclusively from language-agnostic `FileFragment`s
/// and workspace manifest `WorkspacePackageDeps`.
#[derive(Debug, Default)]
pub struct DependencyGraph {
    pub fragments: BTreeMap<RepoRelPath, FileFragment>,
    pub package_deps: Vec<WorkspacePackageDeps>,
    pub reverse_importers: BTreeMap<RepoRelPath, Vec<ReverseImportLink>>,
    pub reverse_package_deps: BTreeMap<PackageId, BTreeSet<PackageId>>,
    pub external_dep_consumers: BTreeMap<String, BTreeSet<PackageId>>,
    pub tests_by_file: BTreeMap<RepoRelPath, Vec<TestUnit>>,
    pub tests_by_package: BTreeMap<PackageId, Vec<TestUnit>>,
    pub files_by_package: BTreeMap<PackageId, Vec<RepoRelPath>>,
}

impl DependencyGraph {
    pub fn from_fragments(fragments: BTreeMap<RepoRelPath, FileFragment>) -> Self {
        Self::from_fragments_and_deps(fragments, Vec::new())
    }

    pub fn from_fragments_and_deps(
        fragments: BTreeMap<RepoRelPath, FileFragment>,
        package_deps: Vec<WorkspacePackageDeps>,
    ) -> Self {
        let mut graph = Self {
            fragments,
            package_deps,
            reverse_importers: BTreeMap::new(),
            reverse_package_deps: BTreeMap::new(),
            external_dep_consumers: BTreeMap::new(),
            tests_by_file: BTreeMap::new(),
            tests_by_package: BTreeMap::new(),
            files_by_package: BTreeMap::new(),
        };
        graph.rebuild_indices();
        graph
    }

    /// Applies updated and deleted file fragments directly to `fragments` and builds indices once.
    pub fn apply_delta(&mut self, updated: Vec<FileFragment>, deleted: &[RepoRelPath]) {
        for path in deleted {
            self.fragments.remove(path);
        }
        for fragment in updated {
            self.fragments.insert(fragment.path.clone(), fragment);
        }
        self.rebuild_indices();
    }

    pub fn total_tests(&self) -> usize {
        self.tests_by_file.values().map(Vec::len).sum()
    }

    pub fn all_tests(&self) -> Vec<TestUnit> {
        let mut out = Vec::with_capacity(self.total_tests());
        for tests in self.tests_by_file.values() {
            out.extend(tests.iter().cloned());
        }
        out.sort();
        out.dedup();
        out
    }

    pub fn tests_in_package(&self, package: &PackageId) -> Vec<TestUnit> {
        self.tests_by_package
            .get(package)
            .cloned()
            .unwrap_or_default()
    }

    pub fn files_in_package(&self, package: &PackageId) -> Vec<RepoRelPath> {
        self.files_by_package
            .get(package)
            .cloned()
            .unwrap_or_default()
    }

    /// Computes transitive reverse-dependent workspace packages starting from `seed_packages`.
    pub fn transitive_dependent_packages(
        &self,
        seed_packages: &BTreeSet<PackageId>,
    ) -> BTreeSet<PackageId> {
        let mut affected = BTreeSet::new();
        let mut queue = VecDeque::new();
        for pkg in seed_packages {
            if affected.insert(pkg.clone()) {
                queue.push_back(pkg.clone());
            }
        }
        while let Some(current) = queue.pop_front() {
            if let Some(dependents) = self.reverse_package_deps.get(&current) {
                for dep in dependents {
                    if affected.insert(dep.clone()) {
                        queue.push_back(dep.clone());
                    }
                }
            }
        }
        affected
    }

    /// Maps a set of modified external dependency names (normalised lowercase) to all directly
    /// declaring workspace packages plus their transitive internal dependents.
    ///
    /// When `require_all_matched` is true (for lockfiles without full lock-graph reverse closure),
    /// returns `None` if ANY changed dependency has zero known workspace consumers so the caller
    /// fails closed instead of silently skipping an unattributed transitive consumer.
    pub fn packages_affected_by_external_deps(
        &self,
        changed_external_deps: &BTreeSet<String>,
        require_all_matched: bool,
    ) -> Option<BTreeSet<PackageId>> {
        let mut direct = BTreeSet::new();
        for dep in changed_external_deps {
            let norm = normalise_dep_name(dep);
            let mut matched_this_dep = false;
            if let Some(consumers) = self.external_dep_consumers.get(&norm) {
                direct.extend(consumers.iter().cloned());
                matched_this_dep = true;
            }
            for pkg_dep in &self.package_deps {
                if normalise_dep_name(pkg_dep.package.as_str()) == norm {
                    direct.insert(pkg_dep.package.clone());
                    matched_this_dep = true;
                }
            }
            if require_all_matched && !matched_this_dep {
                return None;
            }
        }
        Some(self.transitive_dependent_packages(&direct))
    }

    /// Walks intra-file `SymbolRef` reverse edges starting from `seed_names` and returns all
    /// transitively affected `SymbolId`s inside `path`.
    pub fn intra_file_reverse_closure(
        &self,
        path: &RepoRelPath,
        seed_names: &BTreeSet<String>,
    ) -> BTreeSet<SymbolId> {
        let Some(fragment) = self.fragments.get(path) else {
            return BTreeSet::new();
        };

        let mut sym_name_by_id: BTreeMap<&SymbolId, &str> = BTreeMap::new();
        let mut sym_id_by_name: BTreeMap<&str, Vec<&SymbolId>> = BTreeMap::new();
        for sym in &fragment.symbols {
            sym_name_by_id.insert(&sym.id, sym.name.as_str());
            sym_id_by_name
                .entry(sym.name.as_str())
                .or_default()
                .push(&sym.id);
        }

        // target_name -> referencing symbol IDs inside this file
        let mut reverse_refs: BTreeMap<&str, Vec<&SymbolId>> = BTreeMap::new();
        for sym_ref in &fragment.symbol_refs {
            if let Some(ref caller_id) = sym_ref.from_symbol {
                reverse_refs
                    .entry(sym_ref.target_name.as_str())
                    .or_default()
                    .push(caller_id);
            }
        }

        let mut affected_ids: BTreeSet<SymbolId> = BTreeSet::new();
        let mut queue: VecDeque<String> = VecDeque::new();
        let mut seen_names: BTreeSet<String> = BTreeSet::new();

        for seed in seed_names {
            if seen_names.insert(seed.clone()) {
                queue.push_back(seed.clone());
                if let Some(ids) = sym_id_by_name.get(seed.as_str()) {
                    for id in ids {
                        affected_ids.insert((*id).clone());
                    }
                }
            }
        }

        while let Some(target_name) = queue.pop_front() {
            if let Some(callers) = reverse_refs.get(target_name.as_str()) {
                for caller_id in callers {
                    if affected_ids.insert((*caller_id).clone())
                        && let Some(caller_name) = sym_name_by_id.get(caller_id)
                    {
                        if seen_names.insert((*caller_name).to_owned()) {
                            queue.push_back((*caller_name).to_owned());
                        }
                        // Also enqueue the bare method leaf (`Class::method` -> `method`) so
                        // multi-hop intra-file method call chains (`a -> b -> c`) never stall at hop 2.
                        if let Some((_, leaf)) = caller_name.rsplit_once("::")
                            && seen_names.insert(leaf.to_owned())
                        {
                            queue.push_back(leaf.to_owned());
                        }
                    }
                }
            }
        }

        affected_ids
    }

    fn rebuild_indices(&mut self) {
        self.reverse_importers.clear();
        self.reverse_package_deps.clear();
        self.external_dep_consumers.clear();
        self.tests_by_file.clear();
        self.tests_by_package.clear();
        self.files_by_package.clear();

        for (path, fragment) in &self.fragments {
            self.files_by_package
                .entry(fragment.package.clone())
                .or_default()
                .push(path.clone());

            for edge in &fragment.imports {
                if let Some(ref target) = edge.target_path {
                    self.reverse_importers
                        .entry(target.clone())
                        .or_default()
                        .push(ReverseImportLink {
                            importer_path: path.clone(),
                            edge: edge.clone(),
                        });
                }
            }

            if !fragment.tests.is_empty() {
                let mut sorted_tests = fragment.tests.clone();
                sorted_tests.sort();
                sorted_tests.dedup();
                self.tests_by_package
                    .entry(fragment.package.clone())
                    .or_default()
                    .extend(sorted_tests.iter().cloned());
                self.tests_by_file.insert(path.clone(), sorted_tests);
            }
        }

        for tests in self.tests_by_package.values_mut() {
            tests.sort();
            tests.dedup();
        }

        for dep in &self.package_deps {
            for internal in &dep.internal_deps {
                self.reverse_package_deps
                    .entry(internal.clone())
                    .or_default()
                    .insert(dep.package.clone());
            }
            for ext in &dep.external_deps {
                self.external_dep_consumers
                    .entry(normalise_dep_name(ext))
                    .or_default()
                    .insert(dep.package.clone());
            }
        }
    }
}

pub fn normalise_dep_name(raw: &str) -> String {
    raw.trim().to_ascii_lowercase().replace('_', "-")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transitive_package_and_external_dep_lookup_walks_dag() {
        let pkg_core = PackageId::new("core");
        let pkg_api = PackageId::new("api");
        let pkg_cli = PackageId::new("cli");
        let pkg_docs = PackageId::new("docs-site");

        let deps = vec![
            WorkspacePackageDeps {
                package: pkg_core.clone(),
                internal_deps: vec![],
                external_deps: BTreeSet::from(["serde".to_owned()]),
            },
            WorkspacePackageDeps {
                package: pkg_api.clone(),
                internal_deps: vec![pkg_core.clone()],
                external_deps: BTreeSet::from(["axum".to_owned()]),
            },
            WorkspacePackageDeps {
                package: pkg_cli.clone(),
                internal_deps: vec![pkg_api.clone()],
                external_deps: BTreeSet::from(["clap".to_owned()]),
            },
            WorkspacePackageDeps {
                package: pkg_docs.clone(),
                internal_deps: vec![],
                external_deps: BTreeSet::from(["mdbook".to_owned()]),
            },
        ];

        let graph = DependencyGraph::from_fragments_and_deps(BTreeMap::new(), deps);
        let affected = graph
            .packages_affected_by_external_deps(&BTreeSet::from(["serde".to_owned()]), true)
            .unwrap();
        assert_eq!(affected, BTreeSet::from([pkg_core, pkg_api, pkg_cli]));
        assert!(!affected.contains(&pkg_docs));
        assert!(
            graph
                .packages_affected_by_external_deps(
                    &BTreeSet::from(["serde".to_owned(), "unknown-transitive".to_owned()]),
                    true,
                )
                .is_none()
        );
    }

    /// Guarded invariant (ripgrep 3e85c6c1 multi-hop method chain):
    /// Editing `StandardImpl::leaf` called by `StandardImpl::middle` called by `test_standard`
    /// MUST walk through bare method leaves across 2+ hops and reach `test_standard`.
    #[test]
    fn intra_file_reverse_closure_walks_multi_hop_qualified_methods() {
        use cutline_core::graph_ir::{SymbolDecl, SymbolKind, SymbolRef};
        use cutline_core::identifiers::ContentHash;

        let path = RepoRelPath::parse("src/standard.rs").unwrap();
        let leaf_id = SymbolId::new(&path, "StandardImpl::leaf");
        let mid_id = SymbolId::new(&path, "StandardImpl::middle");
        let test_id = SymbolId::new(&path, "test_standard");

        let frag = FileFragment {
            path: path.clone(),
            package: PackageId::new("printer"),
            language: "rust".to_owned(),
            file_hash: ContentHash::hash_bytes(b"v1"),
            top_level_hash: ContentHash::hash_bytes(b""),
            is_test_file: false,
            symbols: vec![
                SymbolDecl {
                    id: leaf_id.clone(),
                    name: "StandardImpl::leaf".to_owned(),
                    kind: SymbolKind::Method,
                    ast_body_hash: ContentHash::hash_bytes(b"l"),
                    is_exported: false,
                    is_test: false,
                    start_line: 1,
                    end_line: 2,
                },
                SymbolDecl {
                    id: mid_id.clone(),
                    name: "StandardImpl::middle".to_owned(),
                    kind: SymbolKind::Method,
                    ast_body_hash: ContentHash::hash_bytes(b"m"),
                    is_exported: true,
                    is_test: false,
                    start_line: 3,
                    end_line: 4,
                },
                SymbolDecl {
                    id: test_id.clone(),
                    name: "test_standard".to_owned(),
                    kind: SymbolKind::Test,
                    ast_body_hash: ContentHash::hash_bytes(b"t"),
                    is_exported: false,
                    is_test: true,
                    start_line: 5,
                    end_line: 6,
                },
            ],
            tests: Vec::new(),
            imports: Vec::new(),
            symbol_refs: vec![
                SymbolRef {
                    from_symbol: Some(mid_id.clone()),
                    target_name: "leaf".to_owned(),
                },
                SymbolRef {
                    from_symbol: Some(test_id.clone()),
                    target_name: "middle".to_owned(),
                },
            ],
            safety_triggers: Vec::new(),
            parse_degraded: false,
            parse_error_in_imports: false,
        };

        let graph = DependencyGraph::from_fragments(BTreeMap::from([(path.clone(), frag)]));
        let reached = graph.intra_file_reverse_closure(
            &path,
            &BTreeSet::from(["StandardImpl::leaf".to_owned(), "leaf".to_owned()]),
        );
        assert!(reached.contains(&mid_id));
        assert!(reached.contains(&test_id));
    }
}
