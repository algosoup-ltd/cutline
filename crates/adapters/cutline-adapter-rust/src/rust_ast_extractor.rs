use crate::cargo_workspace::parse_workspace_crates_map;
use crate::rust_safety_rules::evaluate_rust_safety_triggers;
use cutline_core::adapter_contract::{AdapterError, AdapterMatch};
use cutline_core::graph_ir::{
    FileFragment, ImportEdge, SymbolDecl, SymbolKind, SymbolRef, TestUnit,
};
use cutline_core::identifiers::{ContentHash, RepoRelPath, SymbolId, TestId};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use tree_sitter::{Node, Parser};

/// Parses a Rust source file via `tree-sitter-rust` into a language-agnostic `FileFragment`.
pub fn extract_rust_fragment(
    repo_root: &Path,
    workspace: &AdapterMatch,
    path: &RepoRelPath,
    source: &[u8],
) -> Result<FileFragment, AdapterError> {
    let file_hash = ContentHash::hash_bytes(source);
    let safety_triggers = evaluate_rust_safety_triggers(workspace, path);

    if path.extension() != Some("rs") {
        return Ok(FileFragment {
            path: path.clone(),
            package: workspace.package_id.clone(),
            language: "rust".to_owned(),
            file_hash: file_hash.clone(),
            top_level_hash: file_hash,
            is_test_file: false,
            symbols: Vec::new(),
            tests: Vec::new(),
            imports: Vec::new(),
            symbol_refs: Vec::new(),
            safety_triggers,
            parse_degraded: false,
            parse_error_in_imports: false,
        });
    }

    let mut parser = Parser::new();
    parser
        .set_language(&tree_sitter_rust::LANGUAGE.into())
        .map_err(|err| AdapterError::Config {
            adapter: "rust".to_owned(),
            message: format!("failed initialising tree-sitter-rust: {err}"),
        })?;

    let Some(tree) = parser.parse(source, None) else {
        return Ok(FileFragment {
            path: path.clone(),
            package: workspace.package_id.clone(),
            language: "rust".to_owned(),
            file_hash: file_hash.clone(),
            top_level_hash: file_hash,
            is_test_file: is_rust_integration_test_path(path),
            symbols: Vec::new(),
            tests: Vec::new(),
            imports: Vec::new(),
            symbol_refs: Vec::new(),
            safety_triggers,
            parse_degraded: true,
            parse_error_in_imports: true,
        });
    };

    let root = tree.root_node();
    let parse_degraded = root.has_error();
    let parse_error_in_imports = parse_degraded && rust_has_import_region_error(root);
    let crate_map = parse_workspace_crates_map(workspace);

    let mut ctx = ExtractContext {
        repo_root,
        workspace,
        path,
        source,
        crate_map: &crate_map,
        symbols: Vec::new(),
        tests: Vec::new(),
        imports: Vec::new(),
        symbol_refs: Vec::new(),
        top_level_tokens: Vec::new(),
    };

    extract_items_in_scope(root, &[], &mut ctx);

    // Register top-level `tests/<stem>.rs` compile-only or macro-generated integration test
    // targets so `cargo test --test <stem>` still catches regressions when they have 0 `#[test]`.
    if ctx.tests.is_empty()
        && let Some(stem) = top_level_rust_integration_test_stem(workspace, path)
    {
        ctx.tests.push(TestUnit {
            id: TestId::new("rust", path, "__compile__"),
            adapter: "rust".to_owned(),
            package: workspace.package_id.clone(),
            file: path.clone(),
            symbol_name: None,
            filter_token: format!("__test_target__:{stem}"),
        });
    }

    let top_level_hash = ContentHash::hash_tokens(ctx.top_level_tokens.iter().copied());
    let is_test_file = is_rust_integration_test_path(path)
        || (!ctx.tests.is_empty() && ctx.symbols.iter().all(|s| s.is_test));

    Ok(FileFragment {
        path: path.clone(),
        package: workspace.package_id.clone(),
        language: "rust".to_owned(),
        file_hash,
        top_level_hash,
        is_test_file,
        symbols: ctx.symbols,
        tests: ctx.tests,
        imports: ctx.imports,
        symbol_refs: ctx.symbol_refs,
        safety_triggers,
        parse_degraded,
        parse_error_in_imports,
    })
}

struct ExtractContext<'a> {
    repo_root: &'a Path,
    workspace: &'a AdapterMatch,
    path: &'a RepoRelPath,
    source: &'a [u8],
    crate_map: &'a BTreeMap<String, String>,
    symbols: Vec<SymbolDecl>,
    tests: Vec<TestUnit>,
    imports: Vec<ImportEdge>,
    symbol_refs: Vec<SymbolRef>,
    top_level_tokens: Vec<&'a [u8]>,
}

fn extract_items_in_scope<'a>(
    container: Node<'a>,
    mod_prefix: &[String],
    ctx: &mut ExtractContext<'a>,
) {
    let mut cursor = container.walk();
    let children: Vec<Node<'a>> = container.children(&mut cursor).collect();
    let mut pending_attrs: Vec<Node<'a>> = Vec::new();

    for node in children {
        if is_comment_or_trivia(node.kind()) {
            continue;
        }
        if node.kind() == "attribute_item" {
            pending_attrs.push(node);
            continue;
        }

        let attrs = std::mem::take(&mut pending_attrs);
        let attr_texts: Vec<String> = attrs
            .iter()
            .map(|a| node_text(*a, ctx.source).to_owned())
            .collect();
        let is_test_attr = attr_texts.iter().any(|t| is_rust_test_attribute(t));

        match node.kind() {
            "function_item" => {
                if let Some(name_node) = node.child_by_field_name("name") {
                    let raw_name = node_text(name_node, ctx.source).to_owned();
                    let full_name = qualify_name(mod_prefix, &raw_name);
                    let id = SymbolId::new(ctx.path, &full_name);
                    let hash = hash_node_with_attrs(&attrs, node, ctx.source);
                    let is_exported = has_pub_visibility(node, ctx.source);

                    ctx.symbols.push(SymbolDecl {
                        id: id.clone(),
                        name: raw_name.clone(),
                        kind: if is_test_attr {
                            SymbolKind::Test
                        } else {
                            SymbolKind::Function
                        },
                        ast_body_hash: hash,
                        is_exported,
                        is_test: is_test_attr,
                        start_line: node.start_position().row as u32 + 1,
                        end_line: node.end_position().row as u32 + 1,
                    });

                    if is_test_attr {
                        ctx.tests.push(TestUnit {
                            id: TestId::new("rust", ctx.path, &full_name),
                            adapter: "rust".to_owned(),
                            package: ctx.workspace.package_id.clone(),
                            file: ctx.path.clone(),
                            symbol_name: Some(raw_name.clone()),
                            filter_token: full_name,
                        });
                    }

                    collect_identifier_refs(node, &id, &raw_name, ctx);
                }
            }
            "struct_item" | "enum_item" | "trait_item" | "type_item" | "const_item"
            | "static_item" => {
                if let Some(name_node) = node.child_by_field_name("name") {
                    let raw_name = node_text(name_node, ctx.source).to_owned();
                    let full_name = qualify_name(mod_prefix, &raw_name);
                    let id = SymbolId::new(ctx.path, &full_name);
                    let kind = match node.kind() {
                        "struct_item" => SymbolKind::Struct,
                        "enum_item" => SymbolKind::Enum,
                        "trait_item" => SymbolKind::Trait,
                        "type_item" => SymbolKind::TypeAlias,
                        _ => SymbolKind::Constant,
                    };
                    ctx.symbols.push(SymbolDecl {
                        id: id.clone(),
                        name: raw_name.clone(),
                        kind,
                        ast_body_hash: hash_node_with_attrs(&attrs, node, ctx.source),
                        is_exported: has_pub_visibility(node, ctx.source),
                        is_test: false,
                        start_line: node.start_position().row as u32 + 1,
                        end_line: node.end_position().row as u32 + 1,
                    });
                    collect_identifier_refs(node, &id, &raw_name, ctx);
                }
            }
            "impl_item" => {
                let type_name = node
                    .child_by_field_name("type")
                    .map(|n| clean_type_ident(node_text(n, ctx.source)))
                    .unwrap_or_else(|| "impl".to_owned());
                let is_trait_impl = node.child_by_field_name("trait").is_some();

                if let Some(body) = node.child_by_field_name("body") {
                    // Hash the impl header (attributes, trait, type, generics, where clause, non-fn items)
                    // separately from individual method bodies so editing `Foo::a` isolates `Foo::b`.
                    let mut header_tokens = Vec::new();
                    for attr in &attrs {
                        collect_non_comment_tokens(*attr, ctx.source, &mut header_tokens);
                    }
                    collect_impl_header_tokens(node, body, ctx.source, &mut header_tokens);
                    let header_full = qualify_name(mod_prefix, &format!("impl::{type_name}"));
                    let header_id = SymbolId::new(ctx.path, &header_full);
                    ctx.symbols.push(SymbolDecl {
                        id: header_id.clone(),
                        name: type_name.clone(),
                        kind: SymbolKind::Struct,
                        ast_body_hash: ContentHash::hash_tokens(header_tokens),
                        is_exported: true,
                        is_test: false,
                        start_line: node.start_position().row as u32 + 1,
                        end_line: node.end_position().row as u32 + 1,
                    });

                    let mut body_cursor = body.walk();
                    let body_children: Vec<Node<'a>> = body.children(&mut body_cursor).collect();
                    let mut m_attrs: Vec<Node<'a>> = Vec::new();
                    for child in body_children {
                        if is_comment_or_trivia(child.kind()) {
                            continue;
                        }
                        if child.kind() == "attribute_item" {
                            m_attrs.push(child);
                            continue;
                        }
                        let cur_attrs = std::mem::take(&mut m_attrs);
                        if child.kind() == "function_item"
                            && let Some(m_name_node) = child.child_by_field_name("name")
                        {
                            let m_name = node_text(m_name_node, ctx.source).to_owned();
                            let qualified = format!("{type_name}::{m_name}");
                            let full_name = qualify_name(mod_prefix, &qualified);
                            let m_id = SymbolId::new(ctx.path, &full_name);
                            let is_exported =
                                is_trait_impl || has_pub_visibility(child, ctx.source);
                            ctx.symbols.push(SymbolDecl {
                                id: m_id.clone(),
                                name: qualified,
                                kind: SymbolKind::Method,
                                ast_body_hash: hash_node_with_attrs(&cur_attrs, child, ctx.source),
                                is_exported,
                                is_test: false,
                                start_line: child.start_position().row as u32 + 1,
                                end_line: child.end_position().row as u32 + 1,
                            });
                            collect_identifier_refs(child, &m_id, &m_name, ctx);
                        } else {
                            collect_identifier_refs(child, &header_id, &type_name, ctx);
                        }
                    }
                } else {
                    let full_name = qualify_name(mod_prefix, &format!("impl::{type_name}"));
                    let id = SymbolId::new(ctx.path, &full_name);
                    ctx.symbols.push(SymbolDecl {
                        id: id.clone(),
                        name: type_name.clone(),
                        kind: SymbolKind::Method,
                        ast_body_hash: hash_node_with_attrs(&attrs, node, ctx.source),
                        is_exported: true,
                        is_test: false,
                        start_line: node.start_position().row as u32 + 1,
                        end_line: node.end_position().row as u32 + 1,
                    });
                    collect_identifier_refs(node, &id, &type_name, ctx);
                }
            }
            "mod_item" => {
                if let Some(name_node) = node.child_by_field_name("name") {
                    let mod_name = node_text(name_node, ctx.source).to_owned();
                    if let Some(body) = node.child_by_field_name("body") {
                        // Inline module (e.g. `#[cfg(test)] mod tests { ... }`) — recurse!
                        let mut next_prefix = mod_prefix.to_vec();
                        next_prefix.push(mod_name);
                        extract_items_in_scope(body, &next_prefix, ctx);
                    } else {
                        // External module declaration `mod foo;` -> file import edge!
                        let target = resolve_mod_file(ctx.repo_root, ctx.path, &mod_name);
                        let is_reexport = has_pub_visibility(node, ctx.source);
                        ctx.imports.push(ImportEdge {
                            target_path: target.clone(),
                            raw_specifier: format!("mod {mod_name}"),
                            imported_names: vec![mod_name],
                            is_wildcard: true,
                            is_reexport,
                            is_unresolved: target.is_none(),
                            is_type_only: false,
                        });
                    }
                }
            }
            "use_declaration" => {
                let is_reexport = has_pub_visibility(node, ctx.source);
                let raw_use = node_text(node, ctx.source);
                extract_rust_use_edges(raw_use, mod_prefix, is_reexport, ctx);
            }
            "inner_attribute_item" | "macro_invocation" | "extern_crate_declaration" => {
                for a in &attrs {
                    collect_non_comment_tokens(*a, ctx.source, &mut ctx.top_level_tokens);
                }
                collect_non_comment_tokens(node, ctx.source, &mut ctx.top_level_tokens);
            }
            _ => {
                // Fail-closed: any other top-level node (e.g. `expression_statement` wrapping a
                // macro call like `rgtest!(...);`, `macro_definition`, `union_item`, `foreign_mod_item`)
                // MUST contribute to `top_level_tokens` so edits are never silently marked no-op.
                for a in &attrs {
                    collect_non_comment_tokens(*a, ctx.source, &mut ctx.top_level_tokens);
                }
                collect_non_comment_tokens(node, ctx.source, &mut ctx.top_level_tokens);
            }
        }
    }

    for leftover in pending_attrs {
        collect_non_comment_tokens(leftover, ctx.source, &mut ctx.top_level_tokens);
    }
}

fn extract_rust_use_edges(
    raw_use: &str,
    mod_prefix: &[String],
    is_reexport: bool,
    ctx: &mut ExtractContext<'_>,
) {
    let trimmed = raw_use
        .trim()
        .trim_start_matches("pub")
        .trim_start_matches("(crate)")
        .trim_start_matches("(super)")
        .trim()
        .trim_start_matches("use")
        .trim()
        .trim_end_matches(';')
        .trim();

    let mut segments = trimmed.split("::");
    let Some(first) = segments.next().map(str::trim) else {
        return;
    };
    let second = segments.next().map(str::trim);

    // Inside an inline module (e.g. `#[cfg(test)] mod tests { use super::*; }`), `super` refers
    // to the enclosing file itself rather than the crate's parent `lib.rs`.
    if first == "super" && !mod_prefix.is_empty() {
        return;
    }

    let (base_dir, lookup_mod) = match first {
        "crate" => (crate_src_dir(ctx.workspace), second),
        "super" => (
            ctx.path
                .parent_dir()
                .map(|p| p.as_str().to_owned())
                .unwrap_or_else(|| crate_src_dir(ctx.workspace)),
            second,
        ),
        "self" => (
            ctx.path
                .parent_dir()
                .map(|p| p.as_str().to_owned())
                .unwrap_or_else(|| ".".to_owned()),
            second,
        ),
        other => {
            if let Some(crate_root) = ctx.crate_map.get(other) {
                let src = if crate_root == "." {
                    "src".to_owned()
                } else {
                    format!("{crate_root}/src")
                };
                (src, second)
            } else {
                // External crate or `std` import: preserve with `target_path: None` so changes to
                // external imports still trigger semantic file diffs.
                ctx.imports.push(ImportEdge {
                    target_path: None,
                    raw_specifier: trimmed.to_owned(),
                    imported_names: extract_imported_idents_from_use(trimmed),
                    is_wildcard: trimmed.contains('*'),
                    is_reexport,
                    is_unresolved: false,
                    is_type_only: false,
                });
                return;
            }
        }
    };

    let target = resolve_rust_module_target(ctx.repo_root, &base_dir, lookup_mod);
    let is_wildcard = trimmed.contains('*');
    let imported_names = extract_imported_idents_from_use(trimmed);

    if let Some(target_path) = target {
        ctx.imports.push(ImportEdge {
            target_path: Some(target_path),
            raw_specifier: trimmed.to_owned(),
            imported_names,
            is_wildcard,
            is_reexport,
            is_unresolved: false,
            is_type_only: false,
        });
    }
}

fn extract_imported_idents_from_use(trimmed: &str) -> Vec<String> {
    if trimmed.contains('*') {
        return Vec::new();
    }
    if let (Some(open), Some(close)) = (trimmed.find('{'), trimmed.rfind('}'))
        && open < close
    {
        return trimmed[open + 1..close]
            .split(',')
            .filter_map(|part| {
                let name = part.split(" as ").next()?.trim();
                let leaf = name.rsplit("::").next()?.trim();
                if leaf.is_empty() || leaf == "self" || leaf == "*" {
                    None
                } else {
                    Some(leaf.to_owned())
                }
            })
            .collect();
    }
    trimmed
        .split(" as ")
        .next()
        .and_then(|s| s.rsplit("::").next())
        .map(|s| vec![s.trim().to_owned()])
        .unwrap_or_default()
}

fn resolve_rust_module_target(
    repo_root: &Path,
    src_dir: &str,
    submod: Option<&str>,
) -> Option<RepoRelPath> {
    if let Some(raw_sub) = submod {
        let clean = raw_sub.split(['{', ' ']).next().unwrap_or(raw_sub).trim();
        if !clean.is_empty() && clean != "*" {
            let candidates = [
                format!("{src_dir}/{clean}.rs"),
                format!("{src_dir}/{clean}/mod.rs"),
            ];
            for cand in candidates {
                if repo_root.join(&cand).exists() {
                    return RepoRelPath::parse(cand).ok();
                }
            }
        }
    }
    let lib_rs = format!("{src_dir}/lib.rs");
    if repo_root.join(&lib_rs).exists() {
        return RepoRelPath::parse(lib_rs).ok();
    }
    let main_rs = format!("{src_dir}/main.rs");
    if repo_root.join(&main_rs).exists() {
        return RepoRelPath::parse(main_rs).ok();
    }
    None
}

fn resolve_mod_file(
    repo_root: &Path,
    declaring_file: &RepoRelPath,
    mod_name: &str,
) -> Option<RepoRelPath> {
    let parent = declaring_file
        .parent_dir()
        .map(|p| p.as_str().to_owned())
        .unwrap_or_default();
    let stem = Path::new(declaring_file.as_str())
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("");

    let mut candidates = Vec::new();
    let prefix = if parent.is_empty() || parent == "." {
        String::new()
    } else {
        format!("{parent}/")
    };

    if matches!(stem, "lib" | "main" | "mod") {
        candidates.push(format!("{prefix}{mod_name}.rs"));
        candidates.push(format!("{prefix}{mod_name}/mod.rs"));
    } else {
        candidates.push(format!("{prefix}{stem}/{mod_name}.rs"));
        candidates.push(format!("{prefix}{stem}/{mod_name}/mod.rs"));
        candidates.push(format!("{prefix}{mod_name}.rs"));
    }

    for cand in candidates {
        if repo_root.join(&cand).exists() {
            return RepoRelPath::parse(cand).ok();
        }
    }
    None
}

fn crate_src_dir(workspace: &AdapterMatch) -> String {
    if workspace.workspace_root.is_root_marker() {
        "src".to_owned()
    } else {
        format!("{}/src", workspace.workspace_root.as_str())
    }
}

fn collect_identifier_refs<'a>(
    node: Node<'a>,
    from_symbol: &SymbolId,
    self_name: &str,
    ctx: &mut ExtractContext<'a>,
) {
    let mut seen = BTreeSet::new();
    collect_idents_walk(node, ctx.source, &mut seen);
    seen.remove(self_name);
    for target_name in seen {
        ctx.symbol_refs.push(SymbolRef {
            from_symbol: Some(from_symbol.clone()),
            target_name,
        });
    }
}

fn collect_impl_header_tokens<'a>(
    node: Node<'a>,
    impl_body: Node<'a>,
    source: &'a [u8],
    out: &mut Vec<&'a [u8]>,
) {
    if is_comment_or_trivia(node.kind()) {
        return;
    }
    if node.id() == impl_body.id() {
        let mut cursor = node.walk();
        for child in node.children(&mut cursor) {
            if child.kind() == "function_item" || child.kind() == "attribute_item" {
                continue;
            }
            collect_non_comment_tokens(child, source, out);
        }
        return;
    }
    if node.child_count() == 0 {
        let bytes = &source[node.byte_range()];
        if !bytes.iter().all(|b| b.is_ascii_whitespace()) {
            out.push(bytes);
        }
        return;
    }
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        collect_impl_header_tokens(child, impl_body, source, out);
    }
}

fn collect_idents_walk(node: Node<'_>, source: &[u8], out: &mut BTreeSet<String>) {
    if matches!(
        node.kind(),
        "identifier" | "type_identifier" | "field_identifier"
    ) {
        let text = node_text(node, source);
        if text.len() > 1 {
            out.insert(text.to_owned());
        }
        return;
    }
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        if !is_comment_or_trivia(child.kind()) {
            collect_idents_walk(child, source, out);
        }
    }
}

fn hash_node_with_attrs(attrs: &[Node<'_>], node: Node<'_>, source: &[u8]) -> ContentHash {
    let mut tokens = Vec::new();
    for attr in attrs {
        collect_non_comment_tokens(*attr, source, &mut tokens);
    }
    collect_non_comment_tokens(node, source, &mut tokens);
    ContentHash::hash_tokens(tokens)
}

fn collect_non_comment_tokens<'a>(node: Node<'a>, source: &'a [u8], out: &mut Vec<&'a [u8]>) {
    if is_comment_or_trivia(node.kind()) {
        return;
    }
    if node.child_count() == 0 {
        let bytes = &source[node.byte_range()];
        if !bytes.iter().all(|b| b.is_ascii_whitespace()) {
            out.push(bytes);
        }
        return;
    }
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        collect_non_comment_tokens(child, source, out);
    }
}

fn is_comment_or_trivia(kind: &str) -> bool {
    matches!(kind, "line_comment" | "block_comment")
}

fn is_rust_test_attribute(text: &str) -> bool {
    let compact: String = text.chars().filter(|c| !c.is_whitespace()).collect();
    compact == "#[test]"
        || compact.contains("::test]")
        || compact.contains("::test(")
        || compact.starts_with("#[rstest")
}

fn has_pub_visibility(node: Node<'_>, source: &[u8]) -> bool {
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        if child.kind() == "visibility_modifier" {
            let text = node_text(child, source);
            return text.starts_with("pub");
        }
    }
    false
}

fn qualify_name(prefix: &[String], name: &str) -> String {
    if prefix.is_empty() {
        name.to_owned()
    } else {
        format!("{}::{name}", prefix.join("::"))
    }
}

fn clean_type_ident(raw: &str) -> String {
    raw.split('<').next().unwrap_or(raw).trim().to_owned()
}

fn is_rust_integration_test_path(path: &RepoRelPath) -> bool {
    path.as_str().starts_with("tests/") || path.as_str().contains("/tests/")
}

/// Returns the Cargo integration test target stem when `path` is directly `<crate_root>/tests/<stem>.rs`
/// (excluding nested helper modules like `tests/common/mod.rs` or `tests/support/helpers.rs`).
fn top_level_rust_integration_test_stem(
    workspace: &AdapterMatch,
    path: &RepoRelPath,
) -> Option<String> {
    let ws_prefix = if workspace.workspace_root.is_root_marker() {
        String::new()
    } else {
        format!("{}/", workspace.workspace_root.as_str())
    };
    let rel = path.as_str().strip_prefix(&ws_prefix)?;
    let rest = rel.strip_prefix("tests/")?;
    if rest.contains('/') {
        return None;
    }
    let stem = rest.strip_suffix(".rs")?;
    if stem.is_empty() || stem == "mod" {
        return None;
    }
    Some(stem.to_owned())
}

fn rust_has_import_region_error(root: Node<'_>) -> bool {
    let mut cursor = root.walk();
    for child in root.children(&mut cursor) {
        if child.is_error() || child.is_missing() {
            return true;
        }
        if matches!(
            child.kind(),
            "use_declaration" | "mod_item" | "extern_crate_declaration"
        ) && child.has_error()
        {
            return true;
        }
    }
    false
}

fn node_text<'a>(node: Node<'a>, source: &'a [u8]) -> &'a str {
    std::str::from_utf8(&source[node.byte_range()]).unwrap_or("")
}
