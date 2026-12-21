use cutline_core::adapter_contract::AdapterMatch;
use cutline_core::identifiers::RepoRelPath;
use std::path::Path;

/// Outcome of resolving a Python `import` or `from ... import` statement.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PythonImportResolution {
    Resolved(RepoRelPath),
    External,
}

/// Resolves relative (`from ..pkg import x`) and absolute (`import pkg.sub.mod`) Python module
/// paths against the workspace root and configured `source_roots` (`src/`, `.`).
pub fn resolve_python_import(
    repo_root: &Path,
    workspace: &AdapterMatch,
    importer: &RepoRelPath,
    leading_dots: usize,
    module_path: &str,
) -> PythonImportResolution {
    if leading_dots > 0 {
        let Some(mut cur_dir) = importer.parent_dir() else {
            return PythonImportResolution::External;
        };
        // 1 dot = current package dir; 2 dots = parent package dir, etc.
        for _ in 1..leading_dots {
            match cur_dir.parent_dir() {
                Some(parent) => cur_dir = parent,
                None => {
                    cur_dir = RepoRelPath::repo_root_marker();
                    break;
                }
            }
        }
        let rel_segments = module_path.replace('.', "/");
        let base_str = if cur_dir.is_root_marker() {
            rel_segments
        } else if rel_segments.is_empty() {
            cur_dir.as_str().to_owned()
        } else {
            format!("{}/{rel_segments}", cur_dir.as_str())
        };
        if let Some(resolved) = probe_python_module(repo_root, &base_str) {
            return PythonImportResolution::Resolved(resolved);
        }
        return PythonImportResolution::External;
    }

    if module_path.is_empty() {
        return PythonImportResolution::External;
    }

    let mod_rel = module_path.replace('.', "/");
    let ws_prefix = if workspace.workspace_root.is_root_marker() {
        String::new()
    } else {
        format!("{}/", workspace.workspace_root.as_str())
    };

    let source_roots = workspace
        .metadata
        .get("source_roots")
        .map(String::as_str)
        .unwrap_or(".");

    for root in source_roots.split(';').filter(|r| !r.is_empty()) {
        let base = if root == "." {
            format!("{ws_prefix}{mod_rel}")
        } else {
            format!("{ws_prefix}{root}/{mod_rel}")
        };
        if let Some(resolved) = probe_python_module(repo_root, &base) {
            return PythonImportResolution::Resolved(resolved);
        }
    }

    // Also try directly relative to repo root (common in multi-package monorepos).
    if let Some(resolved) = probe_python_module(repo_root, &mod_rel) {
        return PythonImportResolution::Resolved(resolved);
    }

    PythonImportResolution::External
}

/// Probes `<base>.py` and `<base>/__init__.py` (plus parent module `<parent>.py` when importing a
/// symbol directly via dotted path).
fn probe_python_module(repo_root: &Path, base: &str) -> Option<RepoRelPath> {
    let trimmed = base.trim_matches('/');
    if trimmed.is_empty() {
        let root_init = "__init__.py";
        if repo_root.join(root_init).is_file() {
            return RepoRelPath::parse(root_init).ok();
        }
        return None;
    }

    let py_file = format!("{trimmed}.py");
    if repo_root.join(&py_file).is_file() {
        return RepoRelPath::parse(py_file).ok();
    }

    let init_file = format!("{trimmed}/__init__.py");
    if repo_root.join(&init_file).is_file() {
        return RepoRelPath::parse(init_file).ok();
    }

    None
}
