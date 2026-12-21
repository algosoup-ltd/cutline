use cutline_core::graph_ir::{FileFragment, ImportEdge, SymbolDecl, SymbolKind};
use cutline_core::identifiers::SymbolId;
use std::collections::BTreeMap;

/// Semantic difference between a file's `base` and `head` `FileFragment`s.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FileDiffOutcome {
    /// Comments, formatting, or blank lines changed only — zero semantic impact.
    NoSemanticChange,
    /// Specific named symbols were added, modified, or removed while top-level structure stayed intact.
    SymbolsChanged {
        changed_symbols: Vec<SymbolDecl>,
        has_exported_change: bool,
    },
    /// Whole-file impact (new/deleted file, top-level code/decorators changed, imports changed, or parse degraded).
    WholeFileChanged { reason: String },
}

/// Compares `base` and `head` AST fragments using trivia-stripped `ast_body_hash` digests.
pub fn diff_fragments(base: Option<&FileFragment>, head: Option<&FileFragment>) -> FileDiffOutcome {
    let (Some(base), Some(head)) = (base, head) else {
        let reason = match (base, head) {
            (None, Some(_)) => "file added",
            (Some(_), None) => "file deleted",
            (None, None) => "file missing at both revisions",
            _ => unreachable!(),
        };
        return FileDiffOutcome::WholeFileChanged {
            reason: reason.to_owned(),
        };
    };

    if base.parse_degraded || head.parse_degraded {
        return FileDiffOutcome::WholeFileChanged {
            reason: "syntax parse degraded; failing closed to file scope".to_owned(),
        };
    }

    if base.file_hash == head.file_hash {
        return FileDiffOutcome::NoSemanticChange;
    }

    if base.top_level_hash != head.top_level_hash {
        return FileDiffOutcome::WholeFileChanged {
            reason: "top-level non-symbol code changed".to_owned(),
        };
    }

    let base_runtime_imports: Vec<&ImportEdge> =
        base.imports.iter().filter(|e| !e.is_type_only).collect();
    let head_runtime_imports: Vec<&ImportEdge> =
        head.imports.iter().filter(|e| !e.is_type_only).collect();
    if base_runtime_imports != head_runtime_imports {
        return FileDiffOutcome::WholeFileChanged {
            reason: "module imports or re-exports changed".to_owned(),
        };
    }

    let base_map: BTreeMap<&SymbolId, &SymbolDecl> =
        base.symbols.iter().map(|s| (&s.id, s)).collect();
    let head_map: BTreeMap<&SymbolId, &SymbolDecl> =
        head.symbols.iter().map(|s| (&s.id, s)).collect();

    let mut changed = Vec::new();
    let mut has_exported_change = false;

    for (id, head_sym) in &head_map {
        match base_map.get(id) {
            Some(base_sym)
                if base_sym.ast_body_hash == head_sym.ast_body_hash
                    && base_sym.is_exported == head_sym.is_exported
                    && base_sym.is_test == head_sym.is_test => {}
            Some(base_sym) => {
                if base_sym.is_exported || head_sym.is_exported {
                    has_exported_change = true;
                }
                changed.push((*head_sym).clone());
            }
            None => {
                if head_sym.is_exported {
                    has_exported_change = true;
                }
                changed.push((*head_sym).clone());
            }
        }
    }

    for (id, base_sym) in &base_map {
        if !head_map.contains_key(id) {
            if base_sym.is_exported {
                has_exported_change = true;
            }
            changed.push((*base_sym).clone());
        }
    }

    if changed.is_empty() {
        return FileDiffOutcome::NoSemanticChange;
    }

    // TypeScript erases `interface` and `type` aliases completely at runtime (`enum` emits JS
    // and is SymbolKind::Enum, so it stays runtime-tainting). Only `.test-d.ts` type-test files
    // care about pure type-only edits.
    let is_ts_type_test =
        head.path.as_str().ends_with(".test-d.ts") || head.path.as_str().ends_with(".test-d.tsx");
    if head.language == "ts"
        && !is_ts_type_test
        && changed
            .iter()
            .all(|s| matches!(s.kind, SymbolKind::Interface | SymbolKind::TypeAlias))
    {
        return FileDiffOutcome::NoSemanticChange;
    }

    FileDiffOutcome::SymbolsChanged {
        changed_symbols: changed,
        has_exported_change,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cutline_core::graph_ir::SymbolKind;
    use cutline_core::identifiers::{ContentHash, PackageId, RepoRelPath};

    fn make_fragment(
        file_bytes: &[u8],
        top_hash: &[u8],
        square_hash: &[u8],
        sqrt_hash: &[u8],
    ) -> FileFragment {
        let path = RepoRelPath::parse("src/math.rs").unwrap();
        FileFragment {
            path: path.clone(),
            package: PackageId::new("math"),
            language: "rust".to_owned(),
            file_hash: ContentHash::hash_bytes(file_bytes),
            top_level_hash: ContentHash::hash_bytes(top_hash),
            is_test_file: false,
            symbols: vec![
                SymbolDecl {
                    id: SymbolId::new(&path, "square"),
                    name: "square".to_owned(),
                    kind: SymbolKind::Function,
                    ast_body_hash: ContentHash::hash_bytes(square_hash),
                    is_exported: true,
                    is_test: false,
                    start_line: 1,
                    end_line: 3,
                },
                SymbolDecl {
                    id: SymbolId::new(&path, "sqrt"),
                    name: "sqrt".to_owned(),
                    kind: SymbolKind::Function,
                    ast_body_hash: ContentHash::hash_bytes(sqrt_hash),
                    is_exported: true,
                    is_test: false,
                    start_line: 5,
                    end_line: 7,
                },
            ],
            tests: Vec::new(),
            imports: Vec::new(),
            symbol_refs: Vec::new(),
            safety_triggers: Vec::new(),
            parse_degraded: false,
        }
    }

    #[test]
    fn comment_only_edit_reports_no_semantic_change() {
        let base = make_fragment(b"fn square() {}", b"top", b"sq", b"rt");
        let head = make_fragment(b"// comment\nfn square() {}", b"top", b"sq", b"rt");
        assert_eq!(
            diff_fragments(Some(&base), Some(&head)),
            FileDiffOutcome::NoSemanticChange
        );
    }

    #[test]
    fn single_symbol_edit_isolates_only_changed_symbol() {
        let base = make_fragment(b"v1", b"top", b"x*x", b"x.sqrt()");
        let head = make_fragment(b"v2", b"top", b"x*x+1", b"x.sqrt()");
        match diff_fragments(Some(&base), Some(&head)) {
            FileDiffOutcome::SymbolsChanged {
                changed_symbols,
                has_exported_change,
            } => {
                assert_eq!(changed_symbols.len(), 1);
                assert_eq!(changed_symbols[0].name, "square");
                assert!(has_exported_change);
            }
            other => panic!("expected SymbolsChanged, got {other:?}"),
        }
    }
}
