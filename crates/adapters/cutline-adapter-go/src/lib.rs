pub mod go_ast_extractor;
pub mod go_command_builder;
pub mod go_import_resolver;
pub mod go_safety_rules;
pub mod go_scope_and_lockfile;
pub mod go_workspace;

use crate::go_ast_extractor::extract_go_fragment;
use crate::go_command_builder::build_go_test_commands;
use crate::go_scope_and_lockfile::{
    build_go_scope_commands, diff_go_sum, extract_go_workspace_deps,
};
use crate::go_workspace::detect_go_workspaces;
use cutline_core::adapter_contract::{
    AdapterError, AdapterMatch, CommandBuildOptions, ExecSpec, LanguageAdapter, LockfileDiffOutcome,
};
use cutline_core::cutline_config::CutlineConfig;
use cutline_core::graph_ir::{FileFragment, TestUnit, WorkspacePackageDeps};
use cutline_core::identifiers::RepoRelPath;
use cutline_core::optimise_plan::ProbeInjectionPoint;
use cutline_core::scope_plan::ScopeTarget;
use std::path::Path;

pub struct GoAdapter;

impl LanguageAdapter for GoAdapter {
    fn id(&self) -> &'static str {
        "go"
    }

    fn detect(&self, repo_root: &Path) -> Result<Vec<AdapterMatch>, AdapterError> {
        detect_go_workspaces(repo_root)
    }

    fn owns_file(&self, path: &RepoRelPath) -> bool {
        let name = path.file_name().unwrap_or("");
        path.extension() == Some("go")
            || matches!(name, "go.mod" | "go.sum" | "go.work" | "go.work.sum")
    }

    fn extract_fragment(
        &self,
        repo_root: &Path,
        workspace: &AdapterMatch,
        path: &RepoRelPath,
        source: &[u8],
    ) -> Result<FileFragment, AdapterError> {
        extract_go_fragment(repo_root, workspace, path, source)
    }

    fn build_run_command(
        &self,
        workspace: &AdapterMatch,
        selected_tests: &[TestUnit],
        all_workspace_tests: &[TestUnit],
        options: &CommandBuildOptions,
        config: &CutlineConfig,
    ) -> Result<Vec<ExecSpec>, AdapterError> {
        build_go_test_commands(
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
        extract_go_workspace_deps(repo_root, workspaces)
    }

    fn diff_lockfile(
        &self,
        path: &RepoRelPath,
        base_bytes: Option<&[u8]>,
        head_bytes: Option<&[u8]>,
    ) -> LockfileDiffOutcome {
        diff_go_sum(path, base_bytes, head_bytes)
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
        build_go_scope_commands(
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
        if s.ends_with("_test.go") {
            return Vec::new();
        }
        let mut parser = tree_sitter::Parser::new();
        if parser
            .set_language(&tree_sitter_go::LANGUAGE.into())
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
            if matches!(node.kind(), "function_declaration" | "method_declaration")
                && let Some(body) = node.child_by_field_name("body")
                && source.get(body.start_byte()) == Some(&b'{')
            {
                let sym = node
                    .child_by_field_name("name")
                    .and_then(|n| n.utf8_text(source).ok())
                    .unwrap_or("func")
                    .to_owned();
                if sym != "init" {
                    out.push(ProbeInjectionPoint {
                        byte_offset: body.start_byte() + 1,
                        snippet: " panic(\"cutline_probe\"); ".to_owned(),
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

#[cfg(test)]
mod tests {
    use super::*;
    use cutline_core::graph_ir::SafetyTrigger;
    use std::fs;
    use tempfile::tempdir;

    #[test]
    fn resolves_go_module_packages_and_init_safety() {
        let dir = tempdir().unwrap();
        fs::create_dir_all(dir.path().join("pkg/math")).unwrap();
        fs::create_dir_all(dir.path().join("pkg/api")).unwrap();
        fs::write(
            dir.path().join("go.mod"),
            "module example.com/demo\n\ngo 1.24\n",
        )
        .unwrap();
        fs::write(
            dir.path().join("pkg/math/math.go"),
            "package math\n\nfunc Square(x int) int { return x * x }\n",
        )
        .unwrap();
        let api_src = b"package api\n\nimport \"example.com/demo/pkg/math\"\n\nfunc Compute(x int) int { return math.Square(x) }\n";
        fs::write(dir.path().join("pkg/api/api.go"), api_src).unwrap();
        let init_src = b"package api\n\nfunc init() {}\n";
        fs::write(dir.path().join("pkg/api/init.go"), init_src).unwrap();

        let adapter = GoAdapter;
        let matches = adapter.detect(dir.path()).unwrap();
        assert_eq!(matches.len(), 1);
        assert_eq!(
            matches[0].metadata.get("module_path").map(String::as_str),
            Some("example.com/demo")
        );

        let api_path = RepoRelPath::parse("pkg/api/api.go").unwrap();
        let api_frag = adapter
            .extract_fragment(dir.path(), &matches[0], &api_path, api_src)
            .unwrap();
        assert!(api_frag.imports.iter().any(|e| {
            e.target_path
                .as_ref()
                .is_some_and(|p| p.as_str() == "pkg/math/math.go")
        }));

        let init_path = RepoRelPath::parse("pkg/api/init.go").unwrap();
        let init_frag = adapter
            .extract_fragment(dir.path(), &matches[0], &init_path, init_src)
            .unwrap();
        assert!(matches!(
            init_frag.safety_triggers.first(),
            Some(SafetyTrigger::DirectoryInvalidation { directory, .. }) if directory.as_str() == "pkg/api"
        ));
    }
}
