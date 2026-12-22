use cutline_core::graph_ir::{FileFragment, ImportEdge, PropagationMode, SymbolDecl, SymbolKind};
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

/// Compares `base` and `head` AST fragments under `PropagationMode::RuntimeOnly` (for `cutline tia`).
pub fn diff_fragments(base: Option<&FileFragment>, head: Option<&FileFragment>) -> FileDiffOutcome {
    diff_fragments_for_mode(base, head, PropagationMode::RuntimeOnly)
}

/// Compares `base` and `head` AST fragments using trivia-stripped `ast_body_hash` digests,
/// respecting `mode` for compile-time-only TypeScript `interface`/`type` edits and `import type`.
pub fn diff_fragments_for_mode(
    base: Option<&FileFragment>,
    head: Option<&FileFragment>,
    mode: PropagationMode,
) -> FileDiffOutcome {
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

    let imports_changed = match mode {
        PropagationMode::RuntimeOnly => {
            let base_runtime: Vec<&ImportEdge> =
                base.imports.iter().filter(|e| !e.is_type_only).collect();
            let head_runtime: Vec<&ImportEdge> =
                head.imports.iter().filter(|e| !e.is_type_only).collect();
            base_runtime != head_runtime
        }
        PropagationMode::CompileAndRuntime => base.imports != head.imports,
    };
    if imports_changed {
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
    // and is SymbolKind::Enum, so it stays runtime-tainting). Under `RuntimeOnly` (TIA), skip
    // pure type edits outside `.test-d.ts`; under `CompileAndRuntime` (Scope), keep them so
    // `tsc` and type-aware linters always check downstream consumers.
    if mode == PropagationMode::RuntimeOnly {
        let is_ts_type_test = head.path.as_str().ends_with(".test-d.ts")
            || head.path.as_str().ends_with(".test-d.tsx");
        if head.language == "ts"
            && !is_ts_type_test
            && changed
                .iter()
                .all(|s| matches!(s.kind, SymbolKind::Interface | SymbolKind::TypeAlias))
        {
            return FileDiffOutcome::NoSemanticChange;
        }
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
        path_str: &str,
        language: &str,
        file_bytes: &[u8],
        symbols: Vec<SymbolDecl>,
    ) -> FileFragment {
        let path = RepoRelPath::parse(path_str).unwrap();
        FileFragment {
            path,
            package: PackageId::new("pkg"),
            language: language.to_owned(),
            file_hash: ContentHash::hash_bytes(file_bytes),
            top_level_hash: ContentHash::hash_bytes(b"top"),
            is_test_file: false,
            symbols,
            tests: Vec::new(),
            imports: Vec::new(),
            symbol_refs: Vec::new(),
            safety_triggers: Vec::new(),
            parse_degraded: false,
            parse_error_in_imports: false,
        }
    }

    #[test]
    fn comment_only_edit_reports_no_semantic_change() {
        let path = RepoRelPath::parse("src/math.rs").unwrap();
        let sym = SymbolDecl {
            id: SymbolId::new(&path, "square"),
            name: "square".to_owned(),
            kind: SymbolKind::Function,
            ast_body_hash: ContentHash::hash_bytes(b"sq"),
            is_exported: true,
            is_test: false,
            start_line: 1,
            end_line: 3,
        };
        let base = make_fragment("src/math.rs", "rust", b"fn square() {}", vec![sym.clone()]);
        let head = make_fragment("src/math.rs", "rust", b"// doc\nfn square() {}", vec![sym]);
        assert_eq!(
            diff_fragments(Some(&base), Some(&head)),
            FileDiffOutcome::NoSemanticChange
        );
    }

    /// Guarded invariant: TypeScript interface edits are ignored for runtime tests (`RuntimeOnly`)
    /// yet propagate for build/typecheck (`CompileAndRuntime`).
    #[test]
    fn ts_interface_edit_diverges_between_runtime_and_compile_modes() {
        let path = RepoRelPath::parse("src/types.ts").unwrap();
        let iface_v1 = SymbolDecl {
            id: SymbolId::new(&path, "UserDto"),
            name: "UserDto".to_owned(),
            kind: SymbolKind::Interface,
            ast_body_hash: ContentHash::hash_bytes(b"id:string"),
            is_exported: true,
            is_test: false,
            start_line: 1,
            end_line: 3,
        };
        let iface_v2 = SymbolDecl {
            ast_body_hash: ContentHash::hash_bytes(b"id:number"),
            ..iface_v1.clone()
        };
        let base = make_fragment("src/types.ts", "ts", b"v1", vec![iface_v1]);
        let head = make_fragment("src/types.ts", "ts", b"v2", vec![iface_v2]);

        assert_eq!(
            diff_fragments_for_mode(Some(&base), Some(&head), PropagationMode::RuntimeOnly),
            FileDiffOutcome::NoSemanticChange
        );
        assert!(matches!(
            diff_fragments_for_mode(Some(&base), Some(&head), PropagationMode::CompileAndRuntime),
            FileDiffOutcome::SymbolsChanged {
                has_exported_change: true,
                ..
            }
        ));
    }
}
