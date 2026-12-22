use crate::python_import_resolver::{PythonImportResolution, resolve_python_import};
use crate::python_safety_rules::evaluate_python_safety_triggers;
use cutline_core::adapter_contract::{AdapterError, AdapterMatch};
use cutline_core::graph_ir::{
    FileFragment, ImportEdge, SymbolDecl, SymbolKind, SymbolRef, TestUnit,
};
use cutline_core::identifiers::{ContentHash, RepoRelPath, SymbolId, TestId};
use std::collections::BTreeSet;
use std::path::Path;
use tree_sitter::{Node, Parser};

/// Parses a Python `.py` file via `tree-sitter-python` into a language-agnostic `FileFragment`.
pub fn extract_python_fragment(
    repo_root: &Path,
    workspace: &AdapterMatch,
    path: &RepoRelPath,
    source: &[u8],
) -> Result<FileFragment, AdapterError> {
    let file_hash = ContentHash::hash_bytes(source);
    let safety_triggers = evaluate_python_safety_triggers(workspace, path, source);
    let is_test_file = is_python_test_path_for_workspace(workspace, path);

    if path.extension() != Some("py") {
        return Ok(FileFragment {
            path: path.clone(),
            package: workspace.package_id.clone(),
            language: "python".to_owned(),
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
        .set_language(&tree_sitter_python::LANGUAGE.into())
        .map_err(|err| AdapterError::Config {
            adapter: "python".to_owned(),
            message: format!("failed initialising tree-sitter-python: {err}"),
        })?;

    let Some(tree) = parser.parse(source, None) else {
        return Ok(FileFragment {
            path: path.clone(),
            package: workspace.package_id.clone(),
            language: "python".to_owned(),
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
    let parse_error_in_imports = parse_degraded && py_has_import_region_error(root);
    let is_init_barrel = path.file_name() == Some("__init__.py");

    let mut ctx = PyExtractCtx {
        repo_root,
        workspace,
        path,
        source,
        is_test_file,
        is_init_barrel,
        symbols: Vec::new(),
        tests: Vec::new(),
        imports: Vec::new(),
        symbol_refs: Vec::new(),
        top_level_tokens: Vec::new(),
    };

    walk_top_level(root, &mut ctx);

    // Fail-closed: if a test file defines tests dynamically (e.g. parametrized wrappers with no
    // literal `def test_*`), still register a file-level TestUnit so it is never invisible.
    if is_test_file && ctx.tests.is_empty() {
        ctx.tests.push(TestUnit {
            id: TestId::new("python", path, "__file__"),
            adapter: "python".to_owned(),
            package: workspace.package_id.clone(),
            file: path.clone(),
            symbol_name: None,
            filter_token: path.as_str().to_owned(),
        });
    }

    let top_level_hash = ContentHash::hash_tokens(ctx.top_level_tokens.iter().copied());

    Ok(FileFragment {
        path: path.clone(),
        package: workspace.package_id.clone(),
        language: "python".to_owned(),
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

fn py_has_import_region_error(root: Node<'_>) -> bool {
    let mut cursor = root.walk();
    for child in root.children(&mut cursor) {
        if child.is_error() || child.is_missing() {
            return true;
        }
        if matches!(
            child.kind(),
            "import_statement" | "import_from_statement" | "future_import_statement"
        ) && child.has_error()
        {
            return true;
        }
    }
    false
}

struct PyExtractCtx<'a> {
    repo_root: &'a Path,
    workspace: &'a AdapterMatch,
    path: &'a RepoRelPath,
    source: &'a [u8],
    is_test_file: bool,
    is_init_barrel: bool,
    symbols: Vec<SymbolDecl>,
    tests: Vec<TestUnit>,
    imports: Vec<ImportEdge>,
    symbol_refs: Vec<SymbolRef>,
    top_level_tokens: Vec<&'a [u8]>,
}

fn walk_top_level<'a>(root: Node<'a>, ctx: &mut PyExtractCtx<'a>) {
    let mut cursor = root.walk();
    for node in root.children(&mut cursor) {
        if is_comment_or_docstring(node) {
            continue;
        }
        match node.kind() {
            "import_statement" => extract_import_statement(node, ctx),
            "import_from_statement" => extract_import_from_statement(node, ctx),
            "function_definition" => extract_function(node, node, None, ctx),
            "class_definition" => extract_class(node, node, ctx),
            "decorated_definition" => {
                if let Some(def) = node.child_by_field_name("definition") {
                    match def.kind() {
                        "function_definition" => extract_function(node, def, None, ctx),
                        "class_definition" => extract_class(node, def, ctx),
                        _ => record_top_level(node, ctx),
                    }
                } else {
                    record_top_level(node, ctx);
                }
            }
            "expression_statement" => {
                if !try_extract_assignment(node, ctx) {
                    record_top_level(node, ctx);
                }
            }
            _ => record_top_level(node, ctx),
        }
    }
}

fn record_top_level<'a>(node: Node<'a>, ctx: &mut PyExtractCtx<'a>) {
    collect_non_comment_tokens(node, ctx.source, &mut ctx.top_level_tokens);
    let mut seen = BTreeSet::new();
    collect_py_idents_walk(node, ctx.source, &mut seen);
    for target_name in seen {
        ctx.symbol_refs.push(SymbolRef {
            from_symbol: None,
            target_name,
        });
    }
}

fn try_extract_assignment<'a>(stmt: Node<'a>, ctx: &mut PyExtractCtx<'a>) -> bool {
    let mut cursor = stmt.walk();
    for child in stmt.children(&mut cursor) {
        if child.kind() == "assignment"
            && let Some(left) = child.child_by_field_name("left")
            && left.kind() == "identifier"
        {
            let name = node_text(left, ctx.source).to_owned();
            // `__all__` or `pytest_plugins` changes affect module exports/discovery globally.
            if name == "__all__" || name == "pytest_plugins" {
                return false;
            }
            let id = SymbolId::new(ctx.path, &name);
            let is_exported = !name.starts_with('_');
            ctx.symbols.push(SymbolDecl {
                id: id.clone(),
                name: name.clone(),
                kind: SymbolKind::Constant,
                ast_body_hash: hash_node(stmt, ctx.source),
                is_exported,
                is_test: false,
                start_line: stmt.start_position().row as u32 + 1,
                end_line: stmt.end_position().row as u32 + 1,
            });
            collect_py_ident_refs(child, &id, &name, ctx);
            return true;
        }
    }
    false
}

fn extract_function<'a>(
    outer_node: Node<'a>,
    fn_node: Node<'a>,
    class_name: Option<&str>,
    ctx: &mut PyExtractCtx<'a>,
) {
    let Some(name_node) = fn_node.child_by_field_name("name") else {
        record_top_level(outer_node, ctx);
        return;
    };
    let raw_name = node_text(name_node, ctx.source).to_owned();
    let full_name = match class_name {
        Some(cls) => format!("{cls}::{raw_name}"),
        None => raw_name.clone(),
    };
    let is_test = ctx.is_test_file
        && raw_name.starts_with("test_")
        && class_name.is_none_or(|c| c.starts_with("Test"));
    let is_exported = !raw_name.starts_with('_');
    let id = SymbolId::new(ctx.path, &full_name);

    ctx.symbols.push(SymbolDecl {
        id: id.clone(),
        name: full_name.clone(),
        kind: if is_test {
            SymbolKind::Test
        } else if class_name.is_some() {
            SymbolKind::Method
        } else {
            SymbolKind::Function
        },
        ast_body_hash: hash_node(outer_node, ctx.source),
        is_exported,
        is_test,
        start_line: outer_node.start_position().row as u32 + 1,
        end_line: outer_node.end_position().row as u32 + 1,
    });

    if is_test {
        let pytest_node_id = match class_name {
            Some(cls) => format!("{}::{cls}::{raw_name}", ctx.path.as_str()),
            None => format!("{}::{raw_name}", ctx.path.as_str()),
        };
        ctx.tests.push(TestUnit {
            id: TestId::new("python", ctx.path, &full_name),
            adapter: "python".to_owned(),
            package: ctx.workspace.package_id.clone(),
            file: ctx.path.clone(),
            symbol_name: Some(full_name),
            filter_token: pytest_node_id,
        });
    }

    collect_py_ident_refs(outer_node, &id, &raw_name, ctx);
}

fn extract_class<'a>(outer_node: Node<'a>, class_node: Node<'a>, ctx: &mut PyExtractCtx<'a>) {
    let Some(name_node) = class_node.child_by_field_name("name") else {
        record_top_level(outer_node, ctx);
        return;
    };
    let class_name = node_text(name_node, ctx.source).to_owned();
    let id = SymbolId::new(ctx.path, &class_name);
    let is_exported = !class_name.starts_with('_');

    if let Some(body) = class_node.child_by_field_name("body") {
        let mut header_tokens = Vec::new();
        collect_class_header_tokens(outer_node, body, ctx.source, &mut header_tokens);
        ctx.symbols.push(SymbolDecl {
            id: id.clone(),
            name: class_name.clone(),
            kind: SymbolKind::Class,
            ast_body_hash: ContentHash::hash_tokens(header_tokens),
            is_exported,
            is_test: false,
            start_line: outer_node.start_position().row as u32 + 1,
            end_line: outer_node.end_position().row as u32 + 1,
        });

        let mut cursor = body.walk();
        for member in body.children(&mut cursor) {
            if is_comment_or_docstring(member) {
                continue;
            }
            match member.kind() {
                "function_definition" => extract_function(member, member, Some(&class_name), ctx),
                "decorated_definition" => {
                    if let Some(def) = member.child_by_field_name("definition")
                        && def.kind() == "function_definition"
                    {
                        extract_function(member, def, Some(&class_name), ctx);
                    } else {
                        collect_py_ident_refs(member, &id, &class_name, ctx);
                    }
                }
                _ => collect_py_ident_refs(member, &id, &class_name, ctx),
            }
        }
    } else {
        ctx.symbols.push(SymbolDecl {
            id: id.clone(),
            name: class_name.clone(),
            kind: SymbolKind::Class,
            ast_body_hash: hash_node(outer_node, ctx.source),
            is_exported,
            is_test: false,
            start_line: outer_node.start_position().row as u32 + 1,
            end_line: outer_node.end_position().row as u32 + 1,
        });
        collect_py_ident_refs(outer_node, &id, &class_name, ctx);
    }
}

fn collect_class_header_tokens<'a>(
    node: Node<'a>,
    class_body: Node<'a>,
    source: &'a [u8],
    out: &mut Vec<&'a [u8]>,
) {
    if is_comment_or_docstring(node) {
        return;
    }
    if node.id() == class_body.id() {
        let mut cursor = node.walk();
        for member in node.children(&mut cursor) {
            let fn_node = match member.kind() {
                "function_definition" => Some(member),
                "decorated_definition" => member
                    .child_by_field_name("definition")
                    .filter(|d| d.kind() == "function_definition"),
                _ => None,
            };
            if let Some(fn_n) = fn_node
                && let Some(m_name) = fn_n.child_by_field_name("name")
                && node_text(m_name, source) != "__init__"
            {
                continue;
            }
            collect_non_comment_tokens(member, source, out);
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
        collect_class_header_tokens(child, class_body, source, out);
    }
}

fn extract_import_statement<'a>(node: Node<'a>, ctx: &mut PyExtractCtx<'a>) {
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        let mod_name = match child.kind() {
            "dotted_name" => node_text(child, ctx.source).trim(),
            "aliased_import" => child
                .child_by_field_name("name")
                .map(|n| node_text(n, ctx.source).trim())
                .unwrap_or(""),
            _ => continue,
        };
        if mod_name.is_empty() {
            continue;
        }
        match resolve_python_import(ctx.repo_root, ctx.workspace, ctx.path, 0, mod_name) {
            PythonImportResolution::Resolved(target) => {
                ctx.imports.push(ImportEdge {
                    target_path: Some(target),
                    raw_specifier: mod_name.to_owned(),
                    imported_names: Vec::new(),
                    is_wildcard: true,
                    is_reexport: ctx.is_init_barrel,
                    is_unresolved: false,
                    is_type_only: false,
                });
            }
            PythonImportResolution::External => {
                ctx.imports.push(ImportEdge {
                    target_path: None,
                    raw_specifier: mod_name.to_owned(),
                    imported_names: Vec::new(),
                    is_wildcard: true,
                    is_reexport: ctx.is_init_barrel,
                    is_unresolved: false,
                    is_type_only: false,
                });
            }
        }
    }
}

fn extract_import_from_statement<'a>(node: Node<'a>, ctx: &mut PyExtractCtx<'a>) {
    let mut leading_dots = 0usize;
    let mut module_path = String::new();
    let mut imported_names: Vec<String> = Vec::new();
    let mut is_wildcard = false;

    if let Some(mod_node) = node.child_by_field_name("module_name") {
        let raw = node_text(mod_node, ctx.source).trim();
        leading_dots = raw.chars().take_while(|c| *c == '.').count();
        module_path = raw[leading_dots..].to_owned();
    }

    let mut cursor = node.walk();
    let mut past_import_kw = false;
    for child in node.children(&mut cursor) {
        if child.kind() == "import" {
            past_import_kw = true;
            continue;
        }
        if !past_import_kw {
            continue;
        }
        match child.kind() {
            "wildcard_import" => is_wildcard = true,
            "dotted_name" | "identifier" => {
                imported_names.push(node_text(child, ctx.source).trim().to_owned());
            }
            "aliased_import" => {
                if let Some(n) = child.child_by_field_name("name") {
                    imported_names.push(node_text(n, ctx.source).trim().to_owned());
                }
                if let Some(a) = child.child_by_field_name("alias") {
                    imported_names.push(node_text(a, ctx.source).trim().to_owned());
                }
            }
            _ => {}
        }
    }

    // 1. Check whether any imported item is itself a submodule (`from pkg import submod`).
    let mut remaining_symbols = Vec::new();
    for name in &imported_names {
        let sub_mod = if module_path.is_empty() {
            name.clone()
        } else {
            format!("{module_path}.{name}")
        };
        if let PythonImportResolution::Resolved(sub_target) = resolve_python_import(
            ctx.repo_root,
            ctx.workspace,
            ctx.path,
            leading_dots,
            &sub_mod,
        ) {
            ctx.imports.push(ImportEdge {
                target_path: Some(sub_target),
                raw_specifier: format!("{}{sub_mod}", ".".repeat(leading_dots)),
                imported_names: Vec::new(),
                is_wildcard: true,
                is_reexport: ctx.is_init_barrel,
                is_unresolved: false,
                is_type_only: false,
            });
        } else {
            remaining_symbols.push(name.clone());
        }
    }

    // 2. Resolve the base module itself for symbol imports (or wildcard imports), preserving
    //    external/renamed imports with `target_path: None` so import edits never diff as no-ops.
    if is_wildcard || !remaining_symbols.is_empty() {
        let target_path = match resolve_python_import(
            ctx.repo_root,
            ctx.workspace,
            ctx.path,
            leading_dots,
            &module_path,
        ) {
            PythonImportResolution::Resolved(target) => Some(target),
            PythonImportResolution::External => None,
        };
        ctx.imports.push(ImportEdge {
            target_path,
            raw_specifier: format!("{}{module_path}", ".".repeat(leading_dots)),
            imported_names: remaining_symbols,
            is_wildcard,
            is_reexport: ctx.is_init_barrel,
            is_unresolved: false,
            is_type_only: false,
        });
    }
}

fn collect_py_ident_refs<'a>(
    node: Node<'a>,
    from_symbol: &SymbolId,
    self_name: &str,
    ctx: &mut PyExtractCtx<'a>,
) {
    let mut seen = BTreeSet::new();
    collect_py_idents_walk(node, ctx.source, &mut seen);
    seen.remove(self_name);
    for target_name in seen {
        ctx.symbol_refs.push(SymbolRef {
            from_symbol: Some(from_symbol.clone()),
            target_name,
        });
    }
}

fn collect_py_idents_walk(node: Node<'_>, source: &[u8], out: &mut BTreeSet<String>) {
    if node.kind() == "identifier" {
        let text = node_text(node, source);
        if text.len() > 1 {
            out.insert(text.to_owned());
        }
        return;
    }
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        if !is_comment_or_docstring(child) {
            collect_py_idents_walk(child, source, out);
        }
    }
}

fn hash_node(node: Node<'_>, source: &[u8]) -> ContentHash {
    let mut tokens = Vec::new();
    collect_non_comment_tokens(node, source, &mut tokens);
    ContentHash::hash_tokens(tokens)
}

fn collect_non_comment_tokens<'a>(node: Node<'a>, source: &'a [u8], out: &mut Vec<&'a [u8]>) {
    if is_comment_or_docstring(node) {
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

fn is_comment_or_docstring(node: Node<'_>) -> bool {
    if node.kind() == "comment" {
        return true;
    }
    // Standalone expression statement containing only a string literal is a Python docstring.
    if node.kind() == "expression_statement"
        && node.named_child_count() == 1
        && node.named_child(0).is_some_and(|c| c.kind() == "string")
    {
        return true;
    }
    false
}

pub fn is_python_test_path(path: &RepoRelPath) -> bool {
    if path.extension() != Some("py") {
        return false;
    }
    let name = path.file_name().unwrap_or("");
    if name == "conftest.py" || name == "__init__.py" {
        return false;
    }
    name.starts_with("test_") || name.ends_with("_test.py")
}

/// Checks whether `path` is a discoverable pytest file inside `workspace`, honouring
/// `pyproject.toml` `testpaths`, `--ignore=<path>`, and `norecursedirs` metadata.
pub fn is_python_test_path_for_workspace(workspace: &AdapterMatch, path: &RepoRelPath) -> bool {
    if !is_python_test_path(path) {
        return false;
    }
    let rel = if workspace.workspace_root.is_root_marker() {
        path.as_str()
    } else {
        let prefix = format!("{}/", workspace.workspace_root.as_str());
        path.as_str().strip_prefix(&prefix).unwrap_or(path.as_str())
    };

    if let Some(raw_ignored) = workspace.metadata.get("ignore_paths") {
        for ig in raw_ignored.split(';').filter(|s| !s.is_empty()) {
            let norm = ig.trim_matches('/');
            if rel == norm
                || rel.starts_with(&format!("{norm}/"))
                || rel.split('/').any(|seg| seg == norm)
            {
                return false;
            }
        }
    }

    if let Some(raw_tp) = workspace.metadata.get("testpaths") {
        let tps: Vec<&str> = raw_tp.split(';').filter(|s| !s.is_empty()).collect();
        if !tps.is_empty() {
            return tps.iter().any(|tp| {
                let norm = tp.trim_matches('/');
                rel == norm || rel.starts_with(&format!("{norm}/"))
            });
        }
    }

    true
}

fn node_text<'a>(node: Node<'a>, source: &'a [u8]) -> &'a str {
    std::str::from_utf8(&source[node.byte_range()]).unwrap_or("")
}
