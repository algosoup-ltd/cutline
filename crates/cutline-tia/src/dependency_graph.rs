use cutline_core::graph_ir::{FileFragment, ImportEdge, TestUnit};
use cutline_core::identifiers::{PackageId, RepoRelPath, SymbolId};
use std::collections::{BTreeMap, BTreeSet, VecDeque};

/// Reverse import edge pointing from a target file back to an importing file.
#[derive(Debug, Clone)]
pub struct ReverseImportLink {
    pub importer_path: RepoRelPath,
    pub edge: ImportEdge,
}

/// In-memory reverse-dependency graph built exclusively from language-agnostic `FileFragment`s.
#[derive(Debug, Default)]
pub struct DependencyGraph {
    pub fragments: BTreeMap<RepoRelPath, FileFragment>,
    pub reverse_importers: BTreeMap<RepoRelPath, Vec<ReverseImportLink>>,
    pub tests_by_file: BTreeMap<RepoRelPath, Vec<TestUnit>>,
    pub tests_by_package: BTreeMap<PackageId, Vec<TestUnit>>,
}

impl DependencyGraph {
    pub fn from_fragments(fragments: BTreeMap<RepoRelPath, FileFragment>) -> Self {
        let mut graph = Self {
            fragments,
            reverse_importers: BTreeMap::new(),
            tests_by_file: BTreeMap::new(),
            tests_by_package: BTreeMap::new(),
        };
        graph.rebuild_indices();
        graph
    }

    /// Applies updated and deleted file fragments, refreshing reverse lookup indices.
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
                        && seen_names.insert((*caller_name).to_owned())
                    {
                        queue.push_back((*caller_name).to_owned());
                    }
                }
            }
        }

        affected_ids
    }

    fn rebuild_indices(&mut self) {
        self.reverse_importers.clear();
        self.tests_by_file.clear();
        self.tests_by_package.clear();

        for (path, fragment) in &self.fragments {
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
    }
}
