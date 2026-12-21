use crate::ts_import_resolver::{TsImportResolution, resolve_ts_import};
use crate::ts_safety_rules::evaluate_ts_safety_triggers;
use cutline_core::adapter_contract::{AdapterError, AdapterMatch};
use cutline_core::graph_ir::{
    FileFragment, ImportEdge, SymbolDecl, SymbolKind, SymbolRef, TestUnit,
};
use cutline_core::identifiers::{ContentHash, RepoRelPath, SymbolId, TestId};
use std::collections::BTreeSet;
use std::path::Path;
use tree_sitter::{Node, Parser};

/// Parses a TypeScript/JavaScript/TSX file via `tree-sitter-typescript` into a `FileFragment`.
pub fn extract_ts_fragment(
    repo_root: &Path,
    workspace: &AdapterMatch,
    path: &RepoRelPath,
    source: &[u8],
) -> Result<FileFragment, AdapterError> {
    let file_hash = ContentHash::hash_bytes(source);
    let safety_triggers = evaluate_ts_safety_triggers(workspace, path);
    let is_test_file = is_ts_test_path_for_workspace(workspace, path);

    if !is_ts_source_ext(path) {
        return Ok(FileFragment {
            path: path.clone(),
            package: workspace.package_id.clone(),
            language: "ts".to_owned(),
            file_hash: file_hash.clone(),
            top_level_hash: file_hash,
            is_test_file,
            symbols: Vec::new(),
            tests: Vec::new(),
            imports: Vec::new(),
            symbol_refs: Vec::new(),
            safety_triggers,
            parse_degraded: false,
        });
    }

    let mut parser = Parser::new();
    let language = match path.extension() {
        Some("tsx" | "jsx") => tree_sitter_typescript::LANGUAGE_TSX.into(),
        _ => tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into(),
    };
    parser
        .set_language(&language)
        .map_err(|err| AdapterError::Config {
            adapter: "ts".to_owned(),
            message: format!("failed initialising tree-sitter-typescript: {err}"),
        })?;

    let Some(tree) = parser.parse(source, None) else {
        return Ok(FileFragment {
            path: path.clone(),
            package: workspace.package_id.clone(),
            language: "ts".to_owned(),
            file_hash: file_hash.clone(),
            top_level_hash: file_hash,
            is_test_file,
            symbols: Vec::new(),
            tests: Vec::new(),
            imports: Vec::new(),
            symbol_refs: Vec::new(),
            safety_triggers,
            parse_degraded: true,
        });
    };

    let root = tree.root_node();
    let parse_degraded = root.has_error();

    let mut ctx = TsExtractCtx {
        repo_root,
        workspace,
        path,
        source,
        symbols: Vec::new(),
        tests: Vec::new(),
        imports: Vec::new(),
        symbol_refs: Vec::new(),
        top_level_tokens: Vec::new(),
    };

    walk_top_level(root, &mut ctx);

    if is_test_file {
        discover_vitest_jest_tests(root, &[], &mut ctx);
        // Fail-closed: ensure dynamically generated spec files (0 static literal `it(...)` calls)
        // still register a file-level TestUnit so they are never invisible.
        if ctx.tests.is_empty() {
            ctx.tests.push(TestUnit {
                id: TestId::new("ts", path, "__file__"),
                adapter: "ts".to_owned(),
                package: workspace.package_id.clone(),
                file: path.clone(),
                symbol_name: None,
                filter_token: path.as_str().to_owned(),
            });
        }
    }

    // Catch dynamic `import('./x')` and `require('./x')` anywhere in the file.
    collect_dynamic_imports(root, &mut ctx);

    let top_level_hash = ContentHash::hash_tokens(ctx.top_level_tokens.iter().copied());

    Ok(FileFragment {
        path: path.clone(),
        package: workspace.package_id.clone(),
        language: "ts".to_owned(),
        file_hash,
        top_level_hash,
        is_test_file,
        symbols: ctx.symbols,
        tests: ctx.tests,
        imports: ctx.imports,
        symbol_refs: ctx.symbol_refs,
        safety_triggers,
        parse_degraded,
    })
}

struct TsExtractCtx<'a> {
    repo_root: &'a Path,
    workspace: &'a AdapterMatch,
    path: &'a RepoRelPath,
    source: &'a [u8],
    symbols: Vec<SymbolDecl>,
    tests: Vec<TestUnit>,
    imports: Vec<ImportEdge>,
    symbol_refs: Vec<SymbolRef>,
    top_level_tokens: Vec<&'a [u8]>,
}

fn walk_top_level<'a>(root: Node<'a>, ctx: &mut TsExtractCtx<'a>) {
    let mut cursor = root.walk();
    for node in root.children(&mut cursor) {
        if is_comment(node.kind()) {
            continue;
        }
        match node.kind() {
            "import_statement" => extract_import_statement(node, ctx),
            "export_statement" => extract_export_statement(node, ctx),
            "function_declaration"
            | "generator_function_declaration"
            | "class_declaration"
            | "abstract_class_declaration"
            | "interface_declaration"
            | "type_alias_declaration"
            | "enum_declaration" => extract_named_declaration(node, node, false, ctx),
            "lexical_declaration" | "variable_declaration" => {
                extract_variable_declarations(node, node, false, ctx);
            }
            _ => {
                // Any non-declaration top-level statement (side-effects, `describe(...)`, etc.)
                // goes into `top_level_hash` AND records `from_symbol: None` identifier refs so
                // top-level side effects using an imported symbol fail closed to WholeFile.
                collect_non_comment_tokens(node, ctx.source, &mut ctx.top_level_tokens);
                let mut seen = BTreeSet::new();
                collect_ts_idents_walk(node, ctx.source, &mut seen);
                for target_name in seen {
                    ctx.symbol_refs.push(SymbolRef {
                        from_symbol: None,
                        target_name,
                    });
                }
            }
        }
    }
}

fn extract_import_statement<'a>(node: Node<'a>, ctx: &mut TsExtractCtx<'a>) {
    let Some(source_node) = node.child_by_field_name("source") else {
        return;
    };
    let specifier = unquote_string(node_text(source_node, ctx.source));
    let mut imported_names = Vec::new();
    let mut is_wildcard = false;

    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        if child.kind() == "import_clause" {
            collect_import_clause_names(child, ctx.source, &mut imported_names, &mut is_wildcard);
        }
    }

    match resolve_ts_import(ctx.repo_root, ctx.workspace, ctx.path, &specifier) {
        TsImportResolution::Resolved(target_path) => {
            ctx.imports.push(ImportEdge {
                target_path: Some(target_path),
                raw_specifier: specifier,
                imported_names,
                is_wildcard,
                is_reexport: false,
                is_unresolved: false,
            });
        }
        TsImportResolution::External => {}
        TsImportResolution::UnresolvedLocal => {
            ctx.imports.push(ImportEdge {
                target_path: None,
                raw_specifier: specifier,
                imported_names,
                is_wildcard,
                is_reexport: false,
                is_unresolved: true,
            });
        }
    }
}

fn collect_import_clause_names(
    node: Node<'_>,
    source: &[u8],
    names: &mut Vec<String>,
    is_wildcard: &mut bool,
) {
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        match child.kind() {
            "identifier" => {
                // Default import `import Foo from './x'`
                names.push("default".to_owned());
                names.push(node_text(child, source).to_owned());
            }
            "namespace_import" => {
                *is_wildcard = true;
            }
            "named_imports" => {
                let mut inner = child.walk();
                for spec in child.children(&mut inner) {
                    if spec.kind() == "import_specifier"
                        && let Some(name_node) = spec.child_by_field_name("name")
                    {
                        names.push(node_text(name_node, source).to_owned());
                        // Also record local alias (`import { Foo as Bar }`) so intra-file refs match.
                        if let Some(alias_node) = spec.child_by_field_name("alias") {
                            names.push(node_text(alias_node, source).to_owned());
                        }
                    }
                }
            }
            _ => {}
        }
    }
}

fn extract_export_statement<'a>(node: Node<'a>, ctx: &mut TsExtractCtx<'a>) {
    // Re-export: `export * from './x'` or `export { A, B } from './x'`
    if let Some(source_node) = node.child_by_field_name("source") {
        let specifier = unquote_string(node_text(source_node, ctx.source));
        let raw_text = node_text(node, ctx.source);
        let is_wildcard = raw_text.contains('*');
        let mut exported_names = Vec::new();

        let mut cursor = node.walk();
        for child in node.children(&mut cursor) {
            if child.kind() == "export_clause" {
                let mut inner = child.walk();
                for spec in child.children(&mut inner) {
                    if spec.kind() == "export_specifier"
                        && let Some(name_node) = spec.child_by_field_name("name")
                    {
                        exported_names.push(node_text(name_node, source_bytes(ctx)).to_owned());
                    }
                }
            }
        }

        match resolve_ts_import(ctx.repo_root, ctx.workspace, ctx.path, &specifier) {
            TsImportResolution::Resolved(target_path) => {
                ctx.imports.push(ImportEdge {
                    target_path: Some(target_path),
                    raw_specifier: specifier,
                    imported_names: exported_names,
                    is_wildcard,
                    is_reexport: true,
                    is_unresolved: false,
                });
            }
            TsImportResolution::External => {}
            TsImportResolution::UnresolvedLocal => {
                ctx.imports.push(ImportEdge {
                    target_path: None,
                    raw_specifier: specifier,
                    imported_names: exported_names,
                    is_wildcard,
                    is_reexport: true,
                    is_unresolved: true,
                });
            }
        }
        return;
    }

    // Exported declaration: `export class Foo {}`, `export const bar = ...`, `export default ...`
    let is_default = node_text(node, ctx.source).starts_with("export default");
    if let Some(decl) = node.child_by_field_name("declaration") {
        match decl.kind() {
            "lexical_declaration" | "variable_declaration" => {
                extract_variable_declarations(node, decl, true, ctx);
            }
            _ => extract_named_declaration(node, decl, true, ctx),
        }
        if is_default {
            // Also register `"default"` symbol alias so `import AnyName from './file'` matches.
            let id = SymbolId::new(ctx.path, "default");
            ctx.symbols.push(SymbolDecl {
                id,
                name: "default".to_owned(),
                kind: SymbolKind::Constant,
                ast_body_hash: hash_node(node, ctx.source),
                is_exported: true,
                is_test: false,
                start_line: node.start_position().row as u32 + 1,
                end_line: node.end_position().row as u32 + 1,
            });
        }
    } else {
        collect_non_comment_tokens(node, ctx.source, &mut ctx.top_level_tokens);
    }
}

fn source_bytes<'a>(ctx: &TsExtractCtx<'a>) -> &'a [u8] {
    ctx.source
}

fn extract_named_declaration<'a>(
    outer_node: Node<'a>,
    decl_node: Node<'a>,
    is_exported: bool,
    ctx: &mut TsExtractCtx<'a>,
) {
    let Some(name_node) = decl_node.child_by_field_name("name") else {
        collect_non_comment_tokens(outer_node, ctx.source, &mut ctx.top_level_tokens);
        return;
    };
    let name = node_text(name_node, ctx.source).to_owned();
    let id = SymbolId::new(ctx.path, &name);
    let kind = match decl_node.kind() {
        "class_declaration" | "abstract_class_declaration" => SymbolKind::Class,
        "interface_declaration" => SymbolKind::Interface,
        "type_alias_declaration" => SymbolKind::TypeAlias,
        "enum_declaration" => SymbolKind::Enum,
        _ => SymbolKind::Function,
    };

    ctx.symbols.push(SymbolDecl {
        id: id.clone(),
        name: name.clone(),
        kind,
        ast_body_hash: hash_node(outer_node, ctx.source),
        is_exported,
        is_test: false,
        start_line: outer_node.start_position().row as u32 + 1,
        end_line: outer_node.end_position().row as u32 + 1,
    });
    collect_ts_ident_refs(decl_node, &id, &name, ctx);
}

fn extract_variable_declarations<'a>(
    outer_node: Node<'a>,
    decl_node: Node<'a>,
    is_exported: bool,
    ctx: &mut TsExtractCtx<'a>,
) {
    let mut cursor = decl_node.walk();
    let mut found_any = false;
    for child in decl_node.children(&mut cursor) {
        if child.kind() == "variable_declarator"
            && let Some(name_node) = child.child_by_field_name("name")
            && name_node.kind() == "identifier"
        {
            found_any = true;
            let name = node_text(name_node, ctx.source).to_owned();
            let id = SymbolId::new(ctx.path, &name);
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
            collect_ts_ident_refs(child, &id, &name, ctx);
        }
    }
    if !found_any {
        collect_non_comment_tokens(outer_node, ctx.source, &mut ctx.top_level_tokens);
    }
}

fn discover_vitest_jest_tests<'a>(
    node: Node<'a>,
    describe_stack: &[String],
    ctx: &mut TsExtractCtx<'a>,
) {
    if node.kind() == "call_expression"
        && let Some(func) = node.child_by_field_name("function")
    {
        let callee = node_text(func, ctx.source);
        let root_callee = callee.split(['.', '(']).next().unwrap_or("");
        if matches!(root_callee, "describe" | "it" | "test")
            && let Some(args) = node.child_by_field_name("arguments")
            && let Some(title) = first_string_argument(args, ctx.source)
        {
            if root_callee == "describe" {
                let mut next_stack = describe_stack.to_vec();
                next_stack.push(title);
                let mut cursor = args.walk();
                for child in args.children(&mut cursor) {
                    discover_vitest_jest_tests(child, &next_stack, ctx);
                }
                return;
            }
            let full_name = if describe_stack.is_empty() {
                title.clone()
            } else {
                format!("{} > {title}", describe_stack.join(" > "))
            };
            ctx.tests.push(TestUnit {
                id: TestId::new("ts", ctx.path, &full_name),
                adapter: "ts".to_owned(),
                package: ctx.workspace.package_id.clone(),
                file: ctx.path.clone(),
                symbol_name: Some(title),
                filter_token: full_name,
            });
            return;
        }
    }

    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        if !is_comment(child.kind()) {
            discover_vitest_jest_tests(child, describe_stack, ctx);
        }
    }
}

fn collect_dynamic_imports<'a>(node: Node<'a>, ctx: &mut TsExtractCtx<'a>) {
    if node.kind() == "call_expression"
        && let Some(func) = node.child_by_field_name("function")
    {
        let callee = node_text(func, ctx.source);
        if matches!(callee, "require" | "import")
            && let Some(args) = node.child_by_field_name("arguments")
            && let Some(specifier) = first_string_argument(args, ctx.source)
            && let TsImportResolution::Resolved(target_path) =
                resolve_ts_import(ctx.repo_root, ctx.workspace, ctx.path, &specifier)
        {
            ctx.imports.push(ImportEdge {
                target_path: Some(target_path),
                raw_specifier: specifier,
                imported_names: Vec::new(),
                is_wildcard: true,
                is_reexport: false,
                is_unresolved: false,
            });
        }
    }

    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        if !is_comment(child.kind()) {
            collect_dynamic_imports(child, ctx);
        }
    }
}

fn first_string_argument(args: Node<'_>, source: &[u8]) -> Option<String> {
    let mut cursor = args.walk();
    for child in args.children(&mut cursor) {
        if matches!(child.kind(), "string" | "template_string") {
            let text = unquote_string(node_text(child, source));
            if !text.is_empty() {
                return Some(text);
            }
        }
    }
    None
}

fn collect_ts_ident_refs<'a>(
    node: Node<'a>,
    from_symbol: &SymbolId,
    self_name: &str,
    ctx: &mut TsExtractCtx<'a>,
) {
    let mut seen = BTreeSet::new();
    collect_ts_idents_walk(node, ctx.source, &mut seen);
    seen.remove(self_name);
    for target_name in seen {
        ctx.symbol_refs.push(SymbolRef {
            from_symbol: Some(from_symbol.clone()),
            target_name,
        });
    }
}

fn collect_ts_idents_walk(node: Node<'_>, source: &[u8], out: &mut BTreeSet<String>) {
    if matches!(node.kind(), "identifier" | "type_identifier") {
        let text = node_text(node, source);
        if text.len() > 1 {
            out.insert(text.to_owned());
        }
        return;
    }
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        if !is_comment(child.kind()) {
            collect_ts_idents_walk(child, source, out);
        }
    }
}

fn hash_node(node: Node<'_>, source: &[u8]) -> ContentHash {
    let mut tokens = Vec::new();
    collect_non_comment_tokens(node, source, &mut tokens);
    ContentHash::hash_tokens(tokens)
}

fn collect_non_comment_tokens<'a>(node: Node<'a>, source: &'a [u8], out: &mut Vec<&'a [u8]>) {
    if is_comment(node.kind()) {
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

fn is_comment(kind: &str) -> bool {
    kind == "comment"
}

fn is_ts_source_ext(path: &RepoRelPath) -> bool {
    matches!(
        path.extension(),
        Some("ts" | "tsx" | "mts" | "cts" | "js" | "jsx" | "mjs" | "cjs")
    )
}

pub fn is_ts_test_path(path: &RepoRelPath) -> bool {
    let s = path.as_str();
    let name = path.file_name().unwrap_or("");
    name.contains(".spec.")
        || name.contains(".test.")
        || (s.contains("/__tests__/") && is_ts_source_ext(path))
}

fn is_ts_test_path_for_workspace(workspace: &AdapterMatch, path: &RepoRelPath) -> bool {
    if let Some(encoded_globs) = workspace.metadata.get("test_include_globs") {
        let ws_prefix = if workspace.workspace_root.is_root_marker() {
            String::new()
        } else {
            format!("{}/", workspace.workspace_root.as_str())
        };
        let rel = path
            .as_str()
            .strip_prefix(&ws_prefix)
            .unwrap_or(path.as_str());
        for pat in encoded_globs.split(';').filter(|p| !p.is_empty()) {
            if let Ok(glob) = globset::Glob::new(pat)
                && glob.compile_matcher().is_match(rel)
            {
                return true;
            }
        }
        return false;
    }
    is_ts_test_path(path)
}

fn unquote_string(raw: &str) -> String {
    raw.trim()
        .trim_matches(|c| matches!(c, '\'' | '"' | '`'))
        .to_owned()
}

fn node_text<'a>(node: Node<'a>, source: &'a [u8]) -> &'a str {
    std::str::from_utf8(&source[node.byte_range()]).unwrap_or("")
}
