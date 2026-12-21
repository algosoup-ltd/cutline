use cutline_core::adapter_contract::AdapterMatch;
use cutline_core::identifiers::RepoRelPath;
use std::fs;
use std::path::Path;

/// Resolves a Go import path (`"github.com/org/repo/pkg/foo"`) to all non-test `.go` files inside
/// that package directory within the current Go module workspace.
pub fn resolve_go_import_files(
    repo_root: &Path,
    workspace: &AdapterMatch,
    import_path: &str,
) -> Vec<RepoRelPath> {
    let Some(module_path) = workspace.metadata.get("module_path") else {
        return Vec::new();
    };

    let sub_pkg = if import_path == module_path {
        ""
    } else if let Some(rest) = import_path.strip_prefix(&format!("{module_path}/")) {
        rest
    } else {
        return Vec::new(); // External / stdlib package
    };

    let pkg_rel = if workspace.workspace_root.is_root_marker() {
        sub_pkg.to_owned()
    } else if sub_pkg.is_empty() {
        workspace.workspace_root.as_str().to_owned()
    } else {
        format!("{}/{sub_pkg}", workspace.workspace_root.as_str())
    };

    list_non_test_go_files_in_dir(repo_root, &pkg_rel)
}

/// Lists all non-test `.go` files inside a repo-relative directory (empty string = repo root).
pub fn list_non_test_go_files_in_dir(repo_root: &Path, rel_dir: &str) -> Vec<RepoRelPath> {
    let abs_dir = if rel_dir.is_empty() || rel_dir == "." {
        repo_root.to_path_buf()
    } else {
        repo_root.join(rel_dir)
    };
    let Ok(entries) = fs::read_dir(&abs_dir) else {
        return Vec::new();
    };
    let mut files = Vec::new();
    for entry in entries.flatten() {
        if !entry.file_type().is_ok_and(|ft| ft.is_file()) {
            continue;
        }
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        if !name.ends_with(".go") || name.ends_with("_test.go") {
            continue;
        }
        let rel = if rel_dir.is_empty() || rel_dir == "." {
            name
        } else {
            format!("{rel_dir}/{name}")
        };
        if let Ok(parsed) = RepoRelPath::parse(rel) {
            files.push(parsed);
        }
    }
    files.sort();
    files
}
