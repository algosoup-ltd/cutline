use cutline_core::adapter_contract::{AdapterError, AdapterMatch};
use cutline_core::identifiers::{PackageId, RepoRelPath};
use globset::Glob;
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

/// Discovers Cargo workspaces and crates under `repo_root`, recording crate-to-crate dependency
/// roots in `AdapterMatch::metadata` so cross-crate Rust imports resolve cleanly.
pub fn detect_cargo_workspaces(repo_root: &Path) -> Result<Vec<AdapterMatch>, AdapterError> {
    let root_manifest = repo_root.join("Cargo.toml");
    if !root_manifest.exists() {
        return Ok(Vec::new());
    }

    let raw = fs::read_to_string(&root_manifest).map_err(|err| AdapterError::Io {
        adapter: "rust".to_owned(),
        message: format!("failed reading {}: {err}", root_manifest.display()),
    })?;
    let parsed: toml::Value = toml::from_str(&raw).map_err(|err| AdapterError::Config {
        adapter: "rust".to_owned(),
        message: format!("invalid {}: {err}", root_manifest.display()),
    })?;

    let mut matches = Vec::new();
    let mut crate_roots: BTreeMap<String, String> = BTreeMap::new();

    if let Some(members) = parsed
        .get("workspace")
        .and_then(|w| w.get("members"))
        .and_then(|m| m.as_array())
    {
        let member_dirs = expand_workspace_members(repo_root, members);
        for dir in &member_dirs {
            if let Some((pkg_name, is_proc_macro)) = read_package_info(dir)
                && let Ok(rel_dir) = RepoRelPath::from_fs_path(repo_root, dir)
            {
                crate_roots.insert(pkg_name.replace('-', "_"), rel_dir.as_str().to_owned());
                let mut metadata = BTreeMap::new();
                metadata.insert("crate_name".to_owned(), pkg_name.clone());
                metadata.insert("cargo_workspace_root".to_owned(), ".".to_owned());
                if is_proc_macro {
                    metadata.insert("proc_macro".to_owned(), "true".to_owned());
                }
                matches.push(AdapterMatch {
                    adapter_id: "rust".to_owned(),
                    workspace_root: rel_dir,
                    package_id: PackageId::new(pkg_name),
                    runner: "cargo-test".to_owned(),
                    metadata,
                });
            }
        }
    }

    // Also handle standalone root package (or virtual + root package).
    if let Some((pkg_name, is_proc_macro)) = read_package_info(repo_root) {
        crate_roots.insert(pkg_name.replace('-', "_"), ".".to_owned());
        let mut metadata = BTreeMap::new();
        metadata.insert("crate_name".to_owned(), pkg_name.clone());
        metadata.insert("cargo_workspace_root".to_owned(), ".".to_owned());
        if is_proc_macro {
            metadata.insert("proc_macro".to_owned(), "true".to_owned());
        }
        matches.push(AdapterMatch {
            adapter_id: "rust".to_owned(),
            workspace_root: RepoRelPath::repo_root_marker(),
            package_id: PackageId::new(pkg_name),
            runner: "cargo-test".to_owned(),
            metadata,
        });
    }

    // Attach serialised sibling crate map to every matched crate so `use sibling_crate::...` resolves.
    let encoded_map = crate_roots
        .iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect::<Vec<_>>()
        .join(";");
    for m in &mut matches {
        m.metadata
            .insert("workspace_crates".to_owned(), encoded_map.clone());
    }

    Ok(matches)
}

/// Parses the `workspace_crates` metadata entry back into `ident -> crate_root_rel_path`.
pub fn parse_workspace_crates_map(workspace: &AdapterMatch) -> BTreeMap<String, String> {
    let mut map = BTreeMap::new();
    if let Some(encoded) = workspace.metadata.get("workspace_crates") {
        for pair in encoded.split(';').filter(|p| !p.is_empty()) {
            if let Some((k, v)) = pair.split_once('=') {
                map.insert(k.to_owned(), v.to_owned());
            }
        }
    }
    map
}

fn expand_workspace_members(repo_root: &Path, members: &[toml::Value]) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    for entry in members {
        let Some(pattern) = entry.as_str() else {
            continue;
        };
        if !pattern.contains('*') {
            let candidate = repo_root.join(pattern);
            if candidate.join("Cargo.toml").exists() {
                dirs.push(candidate);
            }
            continue;
        }
        if let Ok(glob) = Glob::new(pattern) {
            let matcher = glob.compile_matcher();
            collect_matching_crate_dirs(repo_root, repo_root, &matcher, &mut dirs, 0);
        }
    }
    dirs.sort();
    dirs.dedup();
    dirs
}

fn collect_matching_crate_dirs(
    repo_root: &Path,
    current: &Path,
    matcher: &globset::GlobMatcher,
    out: &mut Vec<PathBuf>,
    depth: usize,
) {
    if depth > 4 {
        return;
    }
    let Ok(entries) = fs::read_dir(current) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if matches!(
            name_str.as_ref(),
            "target" | ".git" | "node_modules" | ".cutline" | "fixtures" | "benchmarks"
        ) {
            continue;
        }
        if let Ok(rel) = path.strip_prefix(repo_root) {
            let rel_posix = rel.to_string_lossy().replace('\\', "/");
            if matcher.is_match(&rel_posix) && path.join("Cargo.toml").exists() {
                out.push(path.clone());
            }
        }
        collect_matching_crate_dirs(repo_root, &path, matcher, out, depth + 1);
    }
}

fn read_package_info(dir: &Path) -> Option<(String, bool)> {
    let raw = fs::read_to_string(dir.join("Cargo.toml")).ok()?;
    let val: toml::Value = toml::from_str(&raw).ok()?;
    let name = val.get("package")?.get("name")?.as_str()?.to_owned();
    let is_proc_macro = val
        .get("lib")
        .and_then(|l| l.get("proc-macro"))
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    Some((name, is_proc_macro))
}
