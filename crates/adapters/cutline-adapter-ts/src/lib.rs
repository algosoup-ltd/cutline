pub mod js_command_builder;
pub mod js_workspace;
pub mod ts_ast_extractor;
pub mod ts_import_resolver;
pub mod ts_safety_rules;
pub mod ts_scope_and_lockfile;

use crate::js_command_builder::build_js_test_commands;
use crate::js_workspace::detect_js_workspaces;
use crate::ts_ast_extractor::extract_ts_fragment;
use crate::ts_scope_and_lockfile::{
    build_ts_scope_commands, diff_js_lockfile, extract_ts_workspace_deps,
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

pub struct TypeScriptAdapter;

impl LanguageAdapter for TypeScriptAdapter {
    fn id(&self) -> &'static str {
        "ts"
    }

    fn detect(&self, repo_root: &Path) -> Result<Vec<AdapterMatch>, AdapterError> {
        detect_js_workspaces(repo_root)
    }

    fn owns_file(&self, path: &RepoRelPath) -> bool {
        let name = path.file_name().unwrap_or("");
        matches!(
            path.extension(),
            Some("ts" | "tsx" | "mts" | "cts" | "js" | "jsx" | "mjs" | "cjs" | "svelte")
        ) || matches!(
            name,
            "package.json" | "tsconfig.json" | "tsconfig.build.json" | "tsconfig.spec.json"
        ) || name.starts_with("vitest.config.")
            || name.starts_with("vite.config.")
            || name.starts_with("jest.config.")
    }

    fn extract_fragment(
        &self,
        repo_root: &Path,
        workspace: &AdapterMatch,
        path: &RepoRelPath,
        source: &[u8],
    ) -> Result<FileFragment, AdapterError> {
        extract_ts_fragment(repo_root, workspace, path, source)
    }

    fn build_run_command(
        &self,
        workspace: &AdapterMatch,
        selected_tests: &[TestUnit],
        all_workspace_tests: &[TestUnit],
        options: &CommandBuildOptions,
        config: &CutlineConfig,
    ) -> Result<Vec<ExecSpec>, AdapterError> {
        build_js_test_commands(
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
        extract_ts_workspace_deps(repo_root, workspaces)
    }

    fn diff_lockfile(
        &self,
        path: &RepoRelPath,
        base_bytes: Option<&[u8]>,
        head_bytes: Option<&[u8]>,
    ) -> LockfileDiffOutcome {
        diff_js_lockfile(path, base_bytes, head_bytes)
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
        build_ts_scope_commands(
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
        if s.contains(".test.")
            || s.contains(".spec.")
            || s.contains("/__tests__/")
            || s.starts_with("tests/")
            || s.contains("/tests/")
            || s.ends_with(".d.ts")
        {
            return Vec::new();
        }
        let mut parser = tree_sitter::Parser::new();
        let lang = if s.ends_with(".tsx") || s.ends_with(".jsx") {
            tree_sitter_typescript::LANGUAGE_TSX.into()
        } else {
            tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into()
        };
        if parser.set_language(&lang).is_err() {
            return Vec::new();
        }
        let Some(tree) = parser.parse(source, None) else {
            return Vec::new();
        };
        let mut out = Vec::new();
        let mut stack = vec![tree.root_node()];
        while let Some(node) = stack.pop() {
            if matches!(node.kind(), "function_declaration" | "method_definition")
                && let Some(body) = node.child_by_field_name("body")
                && source.get(body.start_byte()) == Some(&b'{')
            {
                let sym = node
                    .child_by_field_name("name")
                    .and_then(|n| n.utf8_text(source).ok())
                    .unwrap_or("fn")
                    .to_owned();
                if sym != "constructor" {
                    out.push(ProbeInjectionPoint {
                        byte_offset: body.start_byte() + 1,
                        snippet: " throw new Error(\"cutline_probe\"); ".to_owned(),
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
    use std::fs;
    use tempfile::tempdir;

    #[test]
    fn resolves_tsconfig_aliases_and_barrel_reexports() {
        let dir = tempdir().unwrap();
        fs::create_dir_all(dir.path().join("src/services")).unwrap();
        fs::write(
            dir.path().join("package.json"),
            r#"{"name":"demo","devDependencies":{"vitest":"^2.0.0"},"scripts":{"test":"vitest --config test/vitest.config.mjs"}}"#,
        )
        .unwrap();
        fs::write(
            dir.path().join("tsconfig.json"),
            r#"{"compilerOptions":{"baseUrl":".","paths":{"@/*":["src/*"]}}}"#,
        )
        .unwrap();
        fs::write(
            dir.path().join("src/services/album.service.ts"),
            "export class AlbumService { rename() { return 1; } }\n",
        )
        .unwrap();
        fs::write(
            dir.path().join("src/services/index.ts"),
            "export * from './album.service';\n",
        )
        .unwrap();
        let spec_src = br#"
import { AlbumService } from '@/services';
describe('AlbumService', () => {
  it('renames album', () => {
    expect(new AlbumService().rename()).toBe(1);
  });
});
"#;
        fs::write(
            dir.path().join("src/services/album.service.spec.ts"),
            spec_src,
        )
        .unwrap();

        let adapter = TypeScriptAdapter;
        let matches = adapter.detect(dir.path()).unwrap();
        assert_eq!(matches.len(), 1);
        assert_eq!(
            matches[0].metadata.get("runner_config").map(String::as_str),
            Some("test/vitest.config.mjs")
        );

        let barrel_path = RepoRelPath::parse("src/services/index.ts").unwrap();
        let barrel = adapter
            .extract_fragment(
                dir.path(),
                &matches[0],
                &barrel_path,
                b"export * from './album.service';\n",
            )
            .unwrap();
        assert_eq!(barrel.imports.len(), 1);
        assert!(barrel.imports[0].is_reexport);
        assert_eq!(
            barrel.imports[0].target_path.as_ref().unwrap().as_str(),
            "src/services/album.service.ts"
        );

        let spec_path = RepoRelPath::parse("src/services/album.service.spec.ts").unwrap();
        let spec = adapter
            .extract_fragment(dir.path(), &matches[0], &spec_path, spec_src)
            .unwrap();
        assert_eq!(spec.tests.len(), 1);
        assert_eq!(spec.tests[0].filter_token, "AlbumService > renames album");
        assert_eq!(
            spec.imports[0].target_path.as_ref().unwrap().as_str(),
            "src/services/index.ts"
        );
        assert_eq!(spec.imports[0].imported_names, vec!["AlbumService"]);
    }
}
