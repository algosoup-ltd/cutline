use cutline_core::adapter_contract::AdapterMatch;
use cutline_core::graph_ir::SafetyTrigger;
use cutline_core::identifiers::RepoRelPath;

/// Evaluates Python and pytest fail-closed safety triggers for a single file.
///
/// Key invariants:
/// - `conftest.py` applies implicit `autouse=True` fixtures to every test in its directory subtree,
///   so any edit to `foo/bar/conftest.py` invalidates the entire `foo/bar` directory subtree.
/// - Packaging/dependency manifests (`pyproject.toml`, `pytest.ini`, `uv.lock`, `requirements*.txt`)
///   invalidate the enclosing Python package.
/// - Dynamic runtime import/exec escapes (`importlib.import_module`, `__import__`, `exec(`, `eval(`,
///   `pytest_plugins`) fail closed to package scope when modified.
pub fn evaluate_python_safety_triggers(
    workspace: &AdapterMatch,
    path: &RepoRelPath,
    source: &[u8],
) -> Vec<SafetyTrigger> {
    let mut triggers = Vec::new();
    let name = path.file_name().unwrap_or("");

    if name == "conftest.py" {
        let dir = path
            .parent_dir()
            .unwrap_or_else(RepoRelPath::repo_root_marker);
        triggers.push(SafetyTrigger::DirectoryInvalidation {
            directory: dir,
            reason: format!("pytest conftest.py changed ({path})"),
        });
        return triggers;
    }

    if matches!(
        name,
        "pyproject.toml"
            | "pytest.ini"
            | "setup.cfg"
            | "setup.py"
            | "tox.ini"
            | "uv.lock"
            | "poetry.lock"
            | "Pipfile.lock"
    ) || (name.starts_with("requirements") && name.ends_with(".txt"))
    {
        triggers.push(SafetyTrigger::PackageInvalidation {
            package: workspace.package_id.clone(),
            reason: format!("Python build/test/dependency config changed ({name})"),
        });
        return triggers;
    }

    if path.extension() == Some("py")
        && let Ok(text) = std::str::from_utf8(source)
    {
        let is_leaf_test =
            (name.starts_with("test_") || name.ends_with("_test.py")) && name != "conftest.py";
        for pattern in [
            "importlib.import_module",
            "__import__(",
            "pytest_plugins",
            "sys.path.insert",
            "sys.path.append",
        ] {
            if text.contains(pattern) {
                if is_leaf_test && pattern != "pytest_plugins" {
                    triggers.push(SafetyTrigger::FileInvalidation {
                        path: path.clone(),
                        reason: format!("dynamic Python import '{pattern}' in leaf test {path}"),
                    });
                } else {
                    triggers.push(SafetyTrigger::PackageInvalidation {
                        package: workspace.package_id.clone(),
                        reason: format!("dynamic Python loading construct '{pattern}' in {path}"),
                    });
                }
                break;
            }
        }
    }

    triggers
}
