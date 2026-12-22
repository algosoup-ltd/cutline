pub mod cargo_command_builder;
pub mod cargo_workspace;
pub mod rust_ast_extractor;
pub mod rust_safety_rules;
pub mod rust_scope_and_lockfile;

use crate::cargo_command_builder::build_cargo_test_commands;
use crate::cargo_workspace::detect_cargo_workspaces;
use crate::rust_ast_extractor::extract_rust_fragment;
use crate::rust_scope_and_lockfile::{
    build_rust_scope_commands, diff_cargo_lock, extract_rust_workspace_deps,
};
use cutline_core::adapter_contract::{
    AdapterError, AdapterMatch, CommandBuildOptions, ExecSpec, LanguageAdapter, LockfileDiffOutcome,
};
use cutline_core::cutline_config::CutlineConfig;
use cutline_core::graph_ir::{FileFragment, TestUnit, WorkspacePackageDeps};
use cutline_core::identifiers::RepoRelPath;
use cutline_core::optimise_plan::ProbeInjectionPoint;
use cutline_core::scope_plan::ScopeTarget;
use std::path::Path;

pub struct RustAdapter;

impl LanguageAdapter for RustAdapter {
    fn id(&self) -> &'static str {
        "rust"
    }

    fn detect(&self, repo_root: &Path) -> Result<Vec<AdapterMatch>, AdapterError> {
        detect_cargo_workspaces(repo_root)
    }

    fn owns_file(&self, path: &RepoRelPath) -> bool {
        path.extension() == Some("rs") || path.file_name() == Some("Cargo.toml")
    }

    fn extract_fragment(
        &self,
        repo_root: &Path,
        workspace: &AdapterMatch,
        path: &RepoRelPath,
        source: &[u8],
    ) -> Result<FileFragment, AdapterError> {
        extract_rust_fragment(repo_root, workspace, path, source)
    }

    fn build_run_command(
        &self,
        workspace: &AdapterMatch,
        selected_tests: &[TestUnit],
        all_workspace_tests: &[TestUnit],
        options: &CommandBuildOptions,
        config: &CutlineConfig,
    ) -> Result<Vec<ExecSpec>, AdapterError> {
        build_cargo_test_commands(
            workspace,
            selected_tests,
            all_workspace_tests,
            options,
            config,
        )
    }

    fn extract_workspace_deps(
        &self,
        repo_root: &Path,
        workspaces: &[AdapterMatch],
    ) -> Result<Vec<WorkspacePackageDeps>, AdapterError> {
        extract_rust_workspace_deps(repo_root, workspaces)
    }

    fn diff_lockfile(
        &self,
        path: &RepoRelPath,
        base_bytes: Option<&[u8]>,
        head_bytes: Option<&[u8]>,
    ) -> LockfileDiffOutcome {
        diff_cargo_lock(path, base_bytes, head_bytes)
    }

    fn build_scope_commands(
        &self,
        workspace: &AdapterMatch,
        target: ScopeTarget,
        changed_files: &[RepoRelPath],
        affected_files: &[RepoRelPath],
        run_all: bool,
        config: &CutlineConfig,
    ) -> Result<Vec<ExecSpec>, AdapterError> {
        build_rust_scope_commands(
            workspace,
            target,
            changed_files,
            affected_files,
            run_all,
            config,
        )
    }

    fn probe_injection_points(
        &self,
        path: &RepoRelPath,
        source: &[u8],
    ) -> Vec<ProbeInjectionPoint> {
        let s = path.as_str();
        if s.contains("/tests/") || s.starts_with("tests/") || s.ends_with("_test.rs") {
            return Vec::new();
        }
        let mut parser = tree_sitter::Parser::new();
        if parser
            .set_language(&tree_sitter_rust::LANGUAGE.into())
            .is_err()
        {
            return Vec::new();
        }
        let Some(tree) = parser.parse(source, None) else {
            return Vec::new();
        };
        let mut out = Vec::new();
        let mut stack = vec![tree.root_node()];
        while let Some(node) = stack.pop() {
            // Skip `#[cfg(test)] mod ...` subtrees so we only probe production code.
            if node.kind() == "mod_item" && has_cfg_test_attr(node, source) {
                continue;
            }
            if node.kind() == "function_item"
                && !has_test_attr(node, source)
                && let Some(body) = node.child_by_field_name("body")
            {
                let start = body.start_byte();
                if source.get(start) == Some(&b'{') {
                    let sym = node
                        .child_by_field_name("name")
                        .and_then(|n| n.utf8_text(source).ok())
                        .unwrap_or("fn")
                        .to_owned();
                    out.push(ProbeInjectionPoint {
                        byte_offset: start + 1,
                        snippet: " panic!(\"cutline_probe\"); ".to_owned(),
                        symbol_name: sym,
                    });
                }
            }
            let mut cursor = node.walk();
            for child in node.children(&mut cursor) {
                stack.push(child);
            }
        }
        out
    }
}

fn has_cfg_test_attr(node: tree_sitter::Node<'_>, source: &[u8]) -> bool {
    let mut prev = node.prev_sibling();
    while let Some(sib) = prev {
        if sib.kind() == "attribute_item" {
            if let Ok(text) = sib.utf8_text(source)
                && text.contains("cfg(test)")
            {
                return true;
            }
            prev = sib.prev_sibling();
        } else {
            break;
        }
    }
    false
}

fn has_test_attr(node: tree_sitter::Node<'_>, source: &[u8]) -> bool {
    let mut prev = node.prev_sibling();
    while let Some(sib) = prev {
        if sib.kind() == "attribute_item" {
            if let Ok(text) = sib.utf8_text(source)
                && (text.contains("test") || text.contains("bench"))
            {
                return true;
            }
            prev = sib.prev_sibling();
        } else {
            break;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use cutline_core::identifiers::PackageId;
    use std::collections::BTreeMap;
    use tempfile::tempdir;

    #[test]
    fn extracts_same_file_symbols_and_ignores_comments() {
        let dir = tempdir().unwrap();
        let ws = AdapterMatch {
            adapter_id: "rust".to_owned(),
            workspace_root: RepoRelPath::repo_root_marker(),
            package_id: PackageId::new("math"),
            runner: "cargo-test".to_owned(),
            metadata: BTreeMap::new(),
        };
        let path = RepoRelPath::parse("src/lib.rs").unwrap();
        let src_v1 = br#"
fn square(x: i32) -> i32 { x * x }
fn sqrt_int(x: i32) -> i32 { x / 2 }

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn test_square() { assert_eq!(square(3), 9); }
    #[test]
    fn test_sqrt() { assert_eq!(sqrt_int(4), 2); }
}
"#;
        let src_comment = br#"
// Added doc comment
fn square(x: i32) -> i32 {
    /* inline comment */
    x * x
}
fn sqrt_int(x: i32) -> i32 { x / 2 }

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn test_square() { assert_eq!(square(3), 9); }
    #[test]
    fn test_sqrt() { assert_eq!(sqrt_int(4), 2); }
}
"#;
        let adapter = RustAdapter;
        let f1 = adapter
            .extract_fragment(dir.path(), &ws, &path, src_v1)
            .unwrap();
        let f2 = adapter
            .extract_fragment(dir.path(), &ws, &path, src_comment)
            .unwrap();
        assert_eq!(f1.tests.len(), 2);
        assert_eq!(f1.symbols.len(), 4);
        assert_eq!(f1.symbols[0].ast_body_hash, f2.symbols[0].ast_body_hash);
        assert_eq!(f1.top_level_hash, f2.top_level_hash);
        assert!(f1.symbol_refs.iter().any(|r| {
            r.target_name == "square"
                && r.from_symbol
                    .as_ref()
                    .unwrap()
                    .as_str()
                    .contains("test_square")
        }));
        assert!(f1.imports.is_empty());
    }
}
