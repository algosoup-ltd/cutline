use crate::go_import_resolver::{list_non_test_go_files_in_dir, resolve_go_import_files};
use crate::go_safety_rules::evaluate_go_safety_triggers;
use cutline_core::adapter_contract::{AdapterError, AdapterMatch};
use cutline_core::graph_ir::{
    FileFragment, ImportEdge, SymbolDecl, SymbolKind, SymbolRef, TestUnit,
};
use cutline_core::identifiers::{ContentHash, RepoRelPath, SymbolId, TestId};
use std::collections::BTreeSet;
use std::path::Path;
use tree_sitter::{Node, Parser};

/// Parses a Go `.go` file via `tree-sitter-go` into a language-agnostic `FileFragment`.
pub fn extract_go_fragment(
    repo_root: &Path,
    workspace: &AdapterMatch,
    path: &RepoRelPath,
    source: &[u8],
) -> Result<FileFragment, AdapterError> {
    let file_hash = ContentHash::hash_bytes(source);
    let safety_triggers = evaluate_go_safety_triggers(workspace, path, source);
    let is_test_file = path.as_str().ends_with("_test.go");

    if path.extension() != Some("go") {
        return Ok(FileFragment {
            path: path.clone(),
            package: workspace.package_id.clone(),
            language: "go".to_owned(),
            file_hash: file_hash.clone(),
            top_level_hash: file_hash,
            is_test_file,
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
        .set_language(&tree_sitter_go::LANGUAGE.into())
        .map_err(|err| AdapterError::Config {
            adapter: "go".to_owned(),
            message: format!("failed initialising tree-sitter-go: {err}"),
        })?;

    let Some(tree) = parser.parse(source, None) else {
        return Ok(FileFragment {
            path: path.clone(),
            package: workspace.package_id.clone(),
            language: "go".to_owned(),
            file_hash: file_hash.clone(),
            top_level_hash: file_hash,
            is_test_file,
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
    let parse_error_in_imports = parse_degraded && go_has_import_region_error(root);

    let mut ctx = GoExtractCtx {
        repo_root,
        workspace,
        path,
        source,
        is_test_file,
        package_name: String::new(),
        symbols: Vec::new(),
        tests: Vec::new(),
        imports: Vec::new(),
        symbol_refs: Vec::new(),
        top_level_tokens: Vec::new(),
    };

    walk_top_level(root, &mut ctx);

    // Go package unity: all files in the same Go package directory share one namespace without
    // explicit `import` statements. Link every file (except external `package foo_test` files,
    // which import the package explicitly) to sibling non-test `.go` files in the same directory
    // so editing any file in a Go package reaches all intra-package callers and unit tests.
    let is_external_test_pkg = is_test_file && ctx.package_name.ends_with("_test");
    if !is_external_test_pkg {
        let dir_str = path
            .parent_dir()
            .map(|d| d.as_str().to_owned())
            .unwrap_or_default();
        for sibling in list_non_test_go_files_in_dir(repo_root, &dir_str) {
            if &sibling == path {
                continue;
            }
            ctx.imports.push(ImportEdge {
                target_path: Some(sibling),
                raw_specifier: format!("package:{}", ctx.package_name),
                imported_names: Vec::new(),
                is_wildcard: true,
                is_reexport: false,
                is_unresolved: false,
                is_type_only: false,
            });
        }
    }

    let top_level_hash = ContentHash::hash_tokens(ctx.top_level_tokens.iter().copied());

    Ok(FileFragment {
        path: path.clone(),
        package: workspace.package_id.clone(),
        language: "go".to_owned(),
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

fn go_has_import_region_error(root: Node<'_>) -> bool {
    let mut cursor = root.walk();
    for child in root.children(&mut cursor) {
        if child.is_error() || child.is_missing() {
            return true;
        }
        if matches!(child.kind(), "package_clause" | "import_declaration") && child.has_error() {
            return true;
        }
    }
    false
}

struct GoExtractCtx<'a> {
    repo_root: &'a Path,
    workspace: &'a AdapterMatch,
    path: &'a RepoRelPath,
    source: &'a [u8],
    is_test_file: bool,
    package_name: String,
    symbols: Vec<SymbolDecl>,
    tests: Vec<TestUnit>,
    imports: Vec<ImportEdge>,
    symbol_refs: Vec<SymbolRef>,
    top_level_tokens: Vec<&'a [u8]>,
}

fn walk_top_level<'a>(root: Node<'a>, ctx: &mut GoExtractCtx<'a>) {
    let mut cursor = root.walk();
    for node in root.children(&mut cursor) {
        if node.kind() == "comment" {
            continue;
        }
        match node.kind() {
            "package_clause" => {
                let mut inner = node.walk();
                for child in node.children(&mut inner) {
                    if child.kind() == "package_identifier" {
                        ctx.package_name = node_text(child, ctx.source).to_owned();
                    }
                }
            }
            "import_declaration" => extract_import_declaration(node, ctx),
            "function_declaration" => extract_function_declaration(node, ctx),
            "method_declaration" => extract_method_declaration(node, ctx),
            "type_declaration" => extract_type_declaration(node, ctx),
            "const_declaration" | "var_declaration" => extract_value_declaration(node, ctx),
            _ => {
                collect_non_comment_tokens(node, ctx.source, &mut ctx.top_level_tokens);
            }
        }
    }
}

fn extract_import_declaration<'a>(node: Node<'a>, ctx: &mut GoExtractCtx<'a>) {
    let mut stack = vec![node];
    while let Some(cur) = stack.pop() {
        if cur.kind() == "import_spec" {
            if let Some(path_node) = cur.child_by_field_name("path") {
                let import_path = node_text(path_node, ctx.source)
                    .trim()
                    .trim_matches('"')
                    .trim_matches('`')
                    .to_owned();
                let resolved = resolve_go_import_files(ctx.repo_root, ctx.workspace, &import_path);
                if resolved.is_empty() {
                    ctx.imports.push(ImportEdge {
                        target_path: None,
                        raw_specifier: import_path,
                        imported_names: Vec::new(),
                        is_wildcard: true,
                        is_reexport: false,
                        is_unresolved: false,
                        is_type_only: false,
                    });
                } else {
                    for target_file in resolved {
                        ctx.imports.push(ImportEdge {
                            target_path: Some(target_file),
                            raw_specifier: import_path.clone(),
                            imported_names: Vec::new(),
                            is_wildcard: true,
                            is_reexport: false,
                            is_unresolved: false,
                            is_type_only: false,
                        });
                    }
                }
            }
            continue;
        }
        let mut cursor = cur.walk();
        for child in cur.children(&mut cursor) {
            if child.kind() != "comment" {
                stack.push(child);
            }
        }
    }
}

fn extract_function_declaration<'a>(node: Node<'a>, ctx: &mut GoExtractCtx<'a>) {
    let Some(name_node) = node.child_by_field_name("name") else {
        return;
    };
    let name = node_text(name_node, ctx.source).to_owned();
    let is_test = ctx.is_test_file
        && (name.starts_with("Test") || name.starts_with("Fuzz") || name.starts_with("Example"))
        && name != "TestMain";
    let is_exported = name.chars().next().is_some_and(char::is_uppercase);
    let id = SymbolId::new(ctx.path, &name);

    ctx.symbols.push(SymbolDecl {
        id: id.clone(),
        name: name.clone(),
        kind: if is_test {
            SymbolKind::Test
        } else {
            SymbolKind::Function
        },
        ast_body_hash: hash_node(node, ctx.source),
        is_exported,
        is_test,
        start_line: node.start_position().row as u32 + 1,
        end_line: node.end_position().row as u32 + 1,
    });

    if is_test {
        ctx.tests.push(TestUnit {
            id: TestId::new("go", ctx.path, &name),
            adapter: "go".to_owned(),
            package: ctx.workspace.package_id.clone(),
            file: ctx.path.clone(),
            symbol_name: Some(name.clone()),
            filter_token: name.clone(),
        });
    }

    collect_go_ident_refs(node, &id, &name, ctx);
}

fn extract_method_declaration<'a>(node: Node<'a>, ctx: &mut GoExtractCtx<'a>) {
    let Some(name_node) = node.child_by_field_name("name") else {
        return;
    };
    let m_name = node_text(name_node, ctx.source).to_owned();
    let receiver_type = node
        .child_by_field_name("receiver")
        .and_then(|r| extract_receiver_type_name(r, ctx.source))
        .unwrap_or_else(|| "recv".to_owned());
    let qualified = format!("{receiver_type}::{m_name}");
    let is_exported = m_name.chars().next().is_some_and(char::is_uppercase);
    let id = SymbolId::new(ctx.path, &qualified);

    ctx.symbols.push(SymbolDecl {
        id: id.clone(),
        name: qualified,
        kind: SymbolKind::Method,
        ast_body_hash: hash_node(node, ctx.source),
        is_exported,
        is_test: false,
        start_line: node.start_position().row as u32 + 1,
        end_line: node.end_position().row as u32 + 1,
    });
    collect_go_ident_refs(node, &id, &m_name, ctx);
}

fn extract_receiver_type_name(receiver: Node<'_>, source: &[u8]) -> Option<String> {
    let mut stack = vec![receiver];
    while let Some(cur) = stack.pop() {
        if cur.kind() == "type_identifier" {
            return Some(node_text(cur, source).to_owned());
        }
        let mut cursor = cur.walk();
        for child in cur.children(&mut cursor) {
            stack.push(child);
        }
    }
    None
}

fn extract_type_declaration<'a>(node: Node<'a>, ctx: &mut GoExtractCtx<'a>) {
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        if child.kind() == "type_spec"
            && let Some(name_node) = child.child_by_field_name("name")
        {
            let name = node_text(name_node, ctx.source).to_owned();
            let id = SymbolId::new(ctx.path, &name);
            let is_exported = name.chars().next().is_some_and(char::is_uppercase);
            ctx.symbols.push(SymbolDecl {
                id: id.clone(),
                name: name.clone(),
                kind: SymbolKind::Struct,
                ast_body_hash: hash_node(child, ctx.source),
                is_exported,
                is_test: false,
                start_line: child.start_position().row as u32 + 1,
                end_line: child.end_position().row as u32 + 1,
            });
            collect_go_ident_refs(child, &id, &name, ctx);
        }
    }
}

fn extract_value_declaration<'a>(node: Node<'a>, ctx: &mut GoExtractCtx<'a>) {
    let mut cursor = node.walk();
    let mut found = false;
    for child in node.children(&mut cursor) {
        if matches!(child.kind(), "const_spec" | "var_spec")
            && let Some(name_node) = child.child_by_field_name("name")
        {
            found = true;
            let name = node_text(name_node, ctx.source).to_owned();
            let id = SymbolId::new(ctx.path, &name);
            let is_exported = name.chars().next().is_some_and(char::is_uppercase);
            ctx.symbols.push(SymbolDecl {
                id: id.clone(),
                name: name.clone(),
                kind: SymbolKind::Constant,
                ast_body_hash: hash_node(child, ctx.source),
                is_exported,
                is_test: false,
                start_line: child.start_position().row as u32 + 1,
                end_line: child.end_position().row as u32 + 1,
            });
            collect_go_ident_refs(child, &id, &name, ctx);
        }
    }
    if !found {
        collect_non_comment_tokens(node, ctx.source, &mut ctx.top_level_tokens);
    }
}

fn collect_go_ident_refs<'a>(
    node: Node<'a>,
    from_symbol: &SymbolId,
    self_name: &str,
    ctx: &mut GoExtractCtx<'a>,
) {
    let mut seen = BTreeSet::new();
    collect_go_idents_walk(node, ctx.source, &mut seen);
    seen.remove(self_name);
    for target_name in seen {
        ctx.symbol_refs.push(SymbolRef {
            from_symbol: Some(from_symbol.clone()),
            target_name,
        });
    }
}

fn collect_go_idents_walk(node: Node<'_>, source: &[u8], out: &mut BTreeSet<String>) {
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
        if child.kind() != "comment" {
            collect_go_idents_walk(child, source, out);
        }
    }
}

fn hash_node(node: Node<'_>, source: &[u8]) -> ContentHash {
    let mut tokens = Vec::new();
    collect_non_comment_tokens(node, source, &mut tokens);
    ContentHash::hash_tokens(tokens)
}

fn collect_non_comment_tokens<'a>(node: Node<'a>, source: &'a [u8], out: &mut Vec<&'a [u8]>) {
    if node.kind() == "comment" {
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

fn node_text<'a>(node: Node<'a>, source: &'a [u8]) -> &'a str {
    std::str::from_utf8(&source[node.byte_range()]).unwrap_or("")
}
