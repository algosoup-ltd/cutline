use cutline_core::adapter_contract::{AdapterError, AdapterMatch};
use cutline_core::identifiers::{PackageId, RepoRelPath};
use ignore::WalkBuilder;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;

const IGNORED_DIRS: &[&str] = &[
    ".git",
    "vendor",
    "node_modules",
    "target",
    ".venv",
    "venv",
    "dist",
    "build",
    ".cutline",
];

/// Detects Go modules (`go.mod`) across a repository and extracts each module's canonical import path.
pub fn detect_go_workspaces(repo_root: &Path) -> Result<Vec<AdapterMatch>, AdapterError> {
    let mut mod_dirs: BTreeSet<String> = BTreeSet::new();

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
        if entry.file_type().is_some_and(|ft| ft.is_file())
            && entry.file_name().to_str() == Some("go.mod")
            && let Some(parent) = entry.path().parent()
        {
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
            mod_dirs.insert(norm);
        }
    }

    let mut matches = Vec::new();
    for dir_str in mod_dirs {
        let abs_dir = if dir_str == "." {
            repo_root.to_path_buf()
        } else {
            repo_root.join(&dir_str)
        };
        let Ok(raw_mod) = fs::read_to_string(abs_dir.join("go.mod")) else {
            continue;
        };
        let Some(module_path) = parse_go_module_path(&raw_mod) else {
            continue;
        };

        let workspace_root = if dir_str == "." {
            RepoRelPath::repo_root_marker()
        } else {
            RepoRelPath::parse(&dir_str).map_err(|err| AdapterError::Config {
                adapter: "go".to_owned(),
                message: err.to_string(),
            })?
        };

        let package_id = if dir_str == "." {
            PackageId::new(format!("go:{module_path}"))
        } else {
            PackageId::new(format!("go:{dir_str}"))
        };

        let mut metadata = BTreeMap::new();
        metadata.insert("module_path".to_owned(), module_path);

        matches.push(AdapterMatch {
            adapter_id: "go".to_owned(),
            workspace_root,
            package_id,
            runner: "go".to_owned(),
            metadata,
        });
    }

    Ok(matches)
}

/// Extracts `module <import/path>` from a `go.mod` file.
pub fn parse_go_module_path(go_mod: &str) -> Option<String> {
    for line in go_mod.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("module ") {
            let clean = rest
                .split("//")
                .next()
                .unwrap_or(rest)
                .trim()
                .trim_matches('"');
            if !clean.is_empty() {
                return Some(clean.to_owned());
            }
        }
    }
    None
}
