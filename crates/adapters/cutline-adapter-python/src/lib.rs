pub mod pytest_command_builder;
pub mod python_ast_extractor;
pub mod python_import_resolver;
pub mod python_safety_rules;
pub mod python_scope_and_lockfile;
pub mod python_workspace;

use crate::pytest_command_builder::build_pytest_commands;
use crate::python_ast_extractor::extract_python_fragment;
use crate::python_scope_and_lockfile::{
    build_python_scope_commands, diff_python_lockfile, extract_python_workspace_deps,
};
use crate::python_workspace::detect_python_workspaces;
use cutline_core::adapter_contract::{
    AdapterError, AdapterMatch, CommandBuildOptions, ExecSpec, LanguageAdapter, LockfileDiffOutcome,
};
use cutline_core::cutline_config::CutlineConfig;
use cutline_core::graph_ir::{FileFragment, TestUnit, WorkspacePackageDeps};
use cutline_core::identifiers::RepoRelPath;
use cutline_core::optimise_plan::ProbeInjectionPoint;
use cutline_core::scope_plan::ScopeTarget;
use std::path::Path;

pub struct PythonAdapter;

impl LanguageAdapter for PythonAdapter {
    fn id(&self) -> &'static str {
        "python"
    }

    fn detect(&self, repo_root: &Path) -> Result<Vec<AdapterMatch>, AdapterError> {
        detect_python_workspaces(repo_root)
    }

    fn owns_file(&self, path: &RepoRelPath) -> bool {
        let name = path.file_name().unwrap_or("");
        path.extension() == Some("py")
            || matches!(
                name,
                "pyproject.toml"
                    | "pytest.ini"
                    | "setup.cfg"
                    | "setup.py"
                    | "tox.ini"
                    | "uv.lock"
                    | "poetry.lock"
                    | "Pipfile.lock"
            )
            || (name.starts_with("requirements") && name.ends_with(".txt"))
    }

    fn extract_fragment(
        &self,
        repo_root: &Path,
        workspace: &AdapterMatch,
        path: &RepoRelPath,
        source: &[u8],
    ) -> Result<FileFragment, AdapterError> {
        extract_python_fragment(repo_root, workspace, path, source)
    }

    fn build_run_command(
        &self,
        workspace: &AdapterMatch,
        selected_tests: &[TestUnit],
        all_workspace_tests: &[TestUnit],
        options: &CommandBuildOptions,
        config: &CutlineConfig,
    ) -> Result<Vec<ExecSpec>, AdapterError> {
        build_pytest_commands(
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
        extract_python_workspace_deps(repo_root, workspaces)
    }

    fn diff_lockfile(
        &self,
        path: &RepoRelPath,
        base_bytes: Option<&[u8]>,
        head_bytes: Option<&[u8]>,
    ) -> LockfileDiffOutcome {
        diff_python_lockfile(path, base_bytes, head_bytes)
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
        build_python_scope_commands(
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
        let fname = path.file_name().unwrap_or("");
        if fname.starts_with("test_")
            || fname.ends_with("_test.py")
            || fname == "conftest.py"
            || s.starts_with("tests/")
            || s.contains("/tests/")
        {
            return Vec::new();
        }
        let mut parser = tree_sitter::Parser::new();
        if parser
            .set_language(&tree_sitter_python::LANGUAGE.into())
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
            if node.kind() == "function_definition"
                && let Some(body) = node.child_by_field_name("body")
                && body.start_position().row > node.start_position().row
            {
                let sym = node
                    .child_by_field_name("name")
                    .and_then(|n| n.utf8_text(source).ok())
                    .unwrap_or("func")
                    .to_owned();
                if !sym.starts_with("test_") {
                    let indent = " ".repeat(body.start_position().column);
                    out.push(ProbeInjectionPoint {
                        byte_offset: body.start_byte(),
                        snippet: format!("raise RuntimeError(\"cutline_probe\")\n{indent}"),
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
    fn resolves_python_packages_init_barrel_and_conftest_safety() {
        let dir = tempdir().unwrap();
        fs::create_dir_all(dir.path().join("src/app")).unwrap();
        fs::create_dir_all(dir.path().join("tests/sub")).unwrap();
        fs::write(
            dir.path().join("pyproject.toml"),
            "[project]\nname = \"demo\"\nversion = \"0.1.0\"\n",
        )
        .unwrap();
        fs::write(
            dir.path().join("src/app/__init__.py"),
            "from .math_ops import square, cube\n",
        )
        .unwrap();
        fs::write(
            dir.path().join("src/app/math_ops.py"),
            "def square(x):\n    return x * x\n\ndef cube(x):\n    return x * x * x\n",
        )
        .unwrap();
        let test_src = b"from app import square\n\ndef test_square():\n    assert square(3) == 9\n";
        fs::write(dir.path().join("tests/sub/test_math.py"), test_src).unwrap();
        let conftest_src =
            b"import pytest\n\n@pytest.fixture(autouse=True)\ndef env():\n    return 1\n";
        fs::write(dir.path().join("tests/sub/conftest.py"), conftest_src).unwrap();

        let adapter = PythonAdapter;
        let matches = adapter.detect(dir.path()).unwrap();
        assert_eq!(matches.len(), 1);
        assert_eq!(matches[0].package_id.as_str(), "py:demo");

        let init_path = RepoRelPath::parse("src/app/__init__.py").unwrap();
        let init_frag = adapter
            .extract_fragment(
                dir.path(),
                &matches[0],
                &init_path,
                b"from .math_ops import square, cube\n",
            )
            .unwrap();
        assert_eq!(init_frag.imports.len(), 1);
        assert!(init_frag.imports[0].is_reexport);
        assert_eq!(
            init_frag.imports[0].target_path.as_ref().unwrap().as_str(),
            "src/app/math_ops.py"
        );

        let test_path = RepoRelPath::parse("tests/sub/test_math.py").unwrap();
        let test_frag = adapter
            .extract_fragment(dir.path(), &matches[0], &test_path, test_src)
            .unwrap();
        assert_eq!(test_frag.tests.len(), 1);
        assert_eq!(
            test_frag.tests[0].filter_token,
            "tests/sub/test_math.py::test_square"
        );
        assert_eq!(
            test_frag.imports[0].target_path.as_ref().unwrap().as_str(),
            "src/app/__init__.py"
        );

        let conftest_path = RepoRelPath::parse("tests/sub/conftest.py").unwrap();
        let conftest_frag = adapter
            .extract_fragment(dir.path(), &matches[0], &conftest_path, conftest_src)
            .unwrap();
        assert!(matches!(
            conftest_frag.safety_triggers.first(),
            Some(SafetyTrigger::DirectoryInvalidation { directory, .. }) if directory.as_str() == "tests/sub"
        ));
    }

    /// Guarded invariant: pytest 9 `[tool.pytest]` `--ignore=` flags and `[tool.pytest.ini_options]`
    /// `testpaths` exclude tutorial/example test files (e.g. FastAPI `docs_src/`) from test discovery.
    #[test]
    fn respects_pyproject_pytest_ignore_and_testpaths() {
        let dir = tempdir().unwrap();
        fs::create_dir_all(dir.path().join("docs_src/app")).unwrap();
        fs::create_dir_all(dir.path().join("tests")).unwrap();
        fs::write(
            dir.path().join("pyproject.toml"),
            "[project]\nname = \"demo\"\n[tool.pytest]\naddopts = [\"--strict-config\", \"--ignore=docs_src\"]\n",
        )
        .unwrap();
        let adapter = PythonAdapter;
        let matches = adapter.detect(dir.path()).unwrap();
        let ws = &matches[0];
        let src = b"def test_ok():\n    assert True\n";

        let ignored = RepoRelPath::parse("docs_src/app/test_main.py").unwrap();
        let ig_frag = adapter
            .extract_fragment(dir.path(), ws, &ignored, src)
            .unwrap();
        assert!(!ig_frag.is_test_file);
        assert!(ig_frag.tests.is_empty());

        let kept = RepoRelPath::parse("tests/test_ok.py").unwrap();
        let kept_frag = adapter
            .extract_fragment(dir.path(), ws, &kept, src)
            .unwrap();
        assert!(kept_frag.is_test_file);
        assert_eq!(kept_frag.tests.len(), 1);
    }
}
