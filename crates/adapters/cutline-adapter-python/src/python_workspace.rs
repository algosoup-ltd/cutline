use cutline_core::adapter_contract::{AdapterError, AdapterMatch};
use cutline_core::identifiers::{PackageId, RepoRelPath};
use ignore::WalkBuilder;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;

const IGNORED_DIRS: &[&str] = &[
    ".git",
    ".venv",
    "venv",
    "__pycache__",
    ".pytest_cache",
    ".tox",
    ".mypy_cache",
    ".ruff_cache",
    "node_modules",
    "target",
    "dist",
    "build",
    ".cutline",
];

/// Discovers Python/pytest workspaces (`pyproject.toml`, `pytest.ini`, `setup.cfg`, `setup.py`)
/// across a repository, recording `src/` layouts, test roots, and preferred runner (`pytest` / `uv`).
pub fn detect_python_workspaces(repo_root: &Path) -> Result<Vec<AdapterMatch>, AdapterError> {
    let mut candidate_dirs: BTreeSet<String> = BTreeSet::new();

    let walker = WalkBuilder::new(repo_root)
        .hidden(false)
        .git_ignore(true)
        .filter_entry(|entry| {
            if entry.depth() == 0 {
                return true;
            }
            let name = entry.file_name().to_str().unwrap_or("");
            if entry.file_type().is_some_and(|ft| ft.is_dir()) {
                return !IGNORED_DIRS.contains(&name);
            }
            true
        })
        .build();

    for entry in walker.flatten() {
        if !entry.file_type().is_some_and(|ft| ft.is_file()) {
            continue;
        }
        let name = entry.file_name().to_str().unwrap_or("");
        if !matches!(
            name,
            "pyproject.toml" | "pytest.ini" | "setup.cfg" | "setup.py"
        ) {
            continue;
        }
        let Some(parent) = entry.path().parent() else {
            continue;
        };
        let rel = parent
            .strip_prefix(repo_root)
            .unwrap_or(parent)
            .to_string_lossy()
            .replace('\\', "/");
        let norm = if rel.is_empty() {
            ".".to_owned()
        } else {
            rel.trim_matches('/').to_owned()
        };
        candidate_dirs.insert(norm);
    }

    let mut matches = Vec::new();
    for dir_str in candidate_dirs {
        let abs_dir = if dir_str == "." {
            repo_root.to_path_buf()
        } else {
            repo_root.join(&dir_str)
        };

        // Only register directories that look like real Python projects/packages (contain .py files,
        // pytest config, or `[project]` / `[tool.pytest]` / `[tool.poetry]` in pyproject.toml).
        if !looks_like_python_project(&abs_dir) {
            continue;
        }

        let workspace_root = if dir_str == "." {
            RepoRelPath::repo_root_marker()
        } else {
            RepoRelPath::parse(&dir_str).map_err(|err| AdapterError::Config {
                adapter: "python".to_owned(),
                message: err.to_string(),
            })?
        };

        let package_id = infer_python_package_id(&abs_dir, &dir_str);
        let mut metadata = BTreeMap::new();

        let mut source_roots = Vec::new();
        if abs_dir.join("src").is_dir() {
            source_roots.push("src".to_owned());
        }
        if abs_dir.join("python").is_dir() && abs_dir.join("python").join("__init__.py").exists() {
            source_roots.push("python".to_owned());
        }
        source_roots.push(".".to_owned());
        metadata.insert("source_roots".to_owned(), source_roots.join(";"));

        if let Some(testpaths) = extract_pytest_testpaths(&abs_dir) {
            metadata.insert("testpaths".to_owned(), testpaths.join(";"));
        }

        let runner = detect_python_runner(&abs_dir);
        metadata.insert("runner_bin".to_owned(), runner.clone());

        matches.push(AdapterMatch {
            adapter_id: "python".to_owned(),
            workspace_root,
            package_id,
            runner,
            metadata,
        });
    }

    Ok(matches)
}

fn looks_like_python_project(dir: &Path) -> bool {
    if dir.join("pytest.ini").is_file() || dir.join("setup.py").is_file() {
        return true;
    }
    if let Ok(raw) = fs::read_to_string(dir.join("pyproject.toml"))
        && (raw.contains("[project]")
            || raw.contains("[tool.pytest")
            || raw.contains("[tool.poetry")
            || raw.contains("[tool.hatch")
            || raw.contains("[tool.maturin")
            || raw.contains("[build-system]"))
    {
        return true;
    }
    if let Ok(raw) = fs::read_to_string(dir.join("setup.cfg"))
        && (raw.contains("[tool:pytest]") || raw.contains("[metadata]"))
    {
        return true;
    }
    false
}

fn infer_python_package_id(dir: &Path, dir_str: &str) -> PackageId {
    if let Ok(raw) = fs::read_to_string(dir.join("pyproject.toml"))
        && let Ok(val) = raw.parse::<toml::Value>()
    {
        if let Some(name) = val
            .get("project")
            .and_then(|p| p.get("name"))
            .and_then(|n| n.as_str())
        {
            return PackageId::new(format!("py:{name}"));
        }
        if let Some(name) = val
            .get("tool")
            .and_then(|t| t.get("poetry"))
            .and_then(|p| p.get("name"))
            .and_then(|n| n.as_str())
        {
            return PackageId::new(format!("py:{name}"));
        }
    }
    if dir_str == "." {
        PackageId::new("py:root")
    } else {
        PackageId::new(format!("py:{dir_str}"))
    }
}

fn extract_pytest_testpaths(dir: &Path) -> Option<Vec<String>> {
    if let Ok(raw) = fs::read_to_string(dir.join("pyproject.toml"))
        && let Ok(val) = raw.parse::<toml::Value>()
        && let Some(arr) = val
            .get("tool")
            .and_then(|t| t.get("pytest"))
            .and_then(|p| p.get("ini_options"))
            .and_then(|o| o.get("testpaths"))
            .and_then(|tp| tp.as_array())
    {
        let paths: Vec<String> = arr
            .iter()
            .filter_map(|v| v.as_str().map(str::to_owned))
            .collect();
        if !paths.is_empty() {
            return Some(paths);
        }
    }
    None
}

fn detect_python_runner(dir: &Path) -> String {
    if dir.join(".venv/bin/pytest").is_file() {
        ".venv/bin/pytest".to_owned()
    } else if dir.join("uv.lock").is_file() {
        "uv".to_owned()
    } else {
        "pytest".to_owned()
    }
}
