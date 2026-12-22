use cutline_core::adapter_contract::{AdapterError, AdapterMatch};
use cutline_core::identifiers::{PackageId, RepoRelPath};
use globset::Glob;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

/// Discovers Cargo workspaces and crates under `repo_root` (both at repository root and inside
/// nested polyglot subdirectories such as `native/Cargo.toml` or `pydantic-core/Cargo.toml`),
/// recording sibling crate maps and FFI boundary tags (`pyo3`/`napi`/`wasm-bindgen`) in metadata.
pub fn detect_cargo_workspaces(repo_root: &Path) -> Result<Vec<AdapterMatch>, AdapterError> {
    let manifest_dirs = find_cargo_workspace_roots(repo_root);
    let mut all_matches = Vec::new();
    let mut seen_ws_roots: BTreeSet<String> = BTreeSet::new();

    for ws_dir in manifest_dirs {
        let mut ws_matches = detect_single_cargo_workspace(repo_root, &ws_dir)?;
        ws_matches.retain(|m| seen_ws_roots.insert(m.workspace_root.as_str().to_owned()));
        all_matches.extend(ws_matches);
    }

    Ok(all_matches)
}

fn find_cargo_workspace_roots(repo_root: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    if repo_root.join("Cargo.toml").is_file() {
        found.push(repo_root.to_path_buf());
    }
    // Also discover nested Cargo workspaces up to depth 2 (e.g. `native/Cargo.toml`, `rust/Cargo.toml`).
    collect_nested_cargo_manifests(repo_root, repo_root, 0, &mut found);
    found.sort();
    found.dedup();
    found
}

fn collect_nested_cargo_manifests(
    repo_root: &Path,
    current: &Path,
    depth: usize,
    out: &mut Vec<PathBuf>,
) {
    if depth >= 2 {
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
        if name_str.starts_with('.')
            || matches!(
                name_str.as_ref(),
                "target" | "node_modules" | "fixtures" | "testdata" | "benchmarks" | "vendor"
            )
        {
            continue;
        }
        if path.join("Cargo.toml").is_file() {
            // Only treat as a top-level nested workspace root if it is not already covered
            // by an ancestor Cargo.toml in `out` (member crates are expanded by their parent).
            let covered_by_parent = out.iter().any(|root| {
                root != repo_root && path.starts_with(root)
                    || (root == repo_root && path != repo_root)
            });
            if !covered_by_parent {
                out.push(path.clone());
                // Don't recurse inside a discovered Cargo workspace; its `[workspace].members` handles children.
                continue;
            }
        }
        collect_nested_cargo_manifests(repo_root, &path, depth + 1, out);
    }
}

fn detect_single_cargo_workspace(
    repo_root: &Path,
    ws_dir: &Path,
) -> Result<Vec<AdapterMatch>, AdapterError> {
    let manifest_path = ws_dir.join("Cargo.toml");
    let raw = fs::read_to_string(&manifest_path).map_err(|err| AdapterError::Io {
        adapter: "rust".to_owned(),
        message: format!("failed reading {}: {err}", manifest_path.display()),
    })?;
    let Ok(parsed) = toml::from_str::<toml::Value>(&raw) else {
        // Ignore unparseable/template Cargo.toml files inside nested dirs gracefully.
        return Ok(Vec::new());
    };

    let ws_root_rel = if ws_dir == repo_root {
        ".".to_owned()
    } else {
        match RepoRelPath::from_fs_path(repo_root, ws_dir) {
            Ok(rel) => rel.as_str().to_owned(),
            Err(_) => return Ok(Vec::new()),
        }
    };

    let mut matches = Vec::new();
    let mut crate_roots: BTreeMap<String, String> = BTreeMap::new();

    if let Some(members) = parsed
        .get("workspace")
        .and_then(|w| w.get("members"))
        .and_then(|m| m.as_array())
    {
        let member_dirs = expand_workspace_members(ws_dir, members);
        for dir in &member_dirs {
            if let Some(info) = read_package_info(dir)
                && let Ok(rel_dir) = RepoRelPath::from_fs_path(repo_root, dir)
            {
                crate_roots.insert(info.name.replace('-', "_"), rel_dir.as_str().to_owned());
                let mut metadata = BTreeMap::new();
                metadata.insert("crate_name".to_owned(), info.name.clone());
                metadata.insert("cargo_workspace_root".to_owned(), ws_root_rel.clone());
                if info.is_proc_macro {
                    metadata.insert("proc_macro".to_owned(), "true".to_owned());
                }
                if let Some(ffi) = info.ffi_boundary {
                    metadata.insert("ffi_boundary".to_owned(), ffi);
                }
                matches.push(AdapterMatch {
                    adapter_id: "rust".to_owned(),
                    workspace_root: rel_dir,
                    package_id: PackageId::new(info.name),
                    runner: "cargo-test".to_owned(),
                    metadata,
                });
            }
        }
    }

    // Also handle standalone package at `ws_dir` (or virtual + root package).
    if let Some(info) = read_package_info(ws_dir) {
        let rel_dir = if ws_dir == repo_root {
            RepoRelPath::repo_root_marker()
        } else {
            match RepoRelPath::from_fs_path(repo_root, ws_dir) {
                Ok(r) => r,
                Err(_) => return Ok(matches),
            }
        };
        crate_roots.insert(info.name.replace('-', "_"), rel_dir.as_str().to_owned());
        let mut metadata = BTreeMap::new();
        metadata.insert("crate_name".to_owned(), info.name.clone());
        metadata.insert("cargo_workspace_root".to_owned(), ws_root_rel);
        if info.is_proc_macro {
            metadata.insert("proc_macro".to_owned(), "true".to_owned());
        }
        if let Some(ffi) = info.ffi_boundary {
            metadata.insert("ffi_boundary".to_owned(), ffi);
        }
        matches.push(AdapterMatch {
            adapter_id: "rust".to_owned(),
            workspace_root: rel_dir,
            package_id: PackageId::new(info.name),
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

fn expand_workspace_members(ws_root: &Path, members: &[toml::Value]) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    for entry in members {
        let Some(pattern) = entry.as_str() else {
            continue;
        };
        if !pattern.contains('*') {
            let candidate = ws_root.join(pattern);
            if candidate.join("Cargo.toml").exists() {
                dirs.push(candidate);
            }
            continue;
        }
        if let Ok(glob) = Glob::new(pattern) {
            let matcher = glob.compile_matcher();
            collect_matching_crate_dirs(ws_root, ws_root, &matcher, &mut dirs, 0);
        }
    }
    dirs.sort();
    dirs.dedup();
    dirs
}

fn collect_matching_crate_dirs(
    ws_root: &Path,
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
        if let Ok(rel) = path.strip_prefix(ws_root) {
            let rel_posix = rel.to_string_lossy().replace('\\', "/");
            if matcher.is_match(&rel_posix) && path.join("Cargo.toml").exists() {
                out.push(path.clone());
            }
        }
        collect_matching_crate_dirs(ws_root, &path, matcher, out, depth + 1);
    }
}

struct CrateManifestInfo {
    name: String,
    is_proc_macro: bool,
    ffi_boundary: Option<String>,
}

fn read_package_info(dir: &Path) -> Option<CrateManifestInfo> {
    let raw = fs::read_to_string(dir.join("Cargo.toml")).ok()?;
    let val: toml::Value = toml::from_str(&raw).ok()?;
    let name = val.get("package")?.get("name")?.as_str()?.to_owned();
    let is_proc_macro = val
        .get("lib")
        .and_then(|l| l.get("proc-macro"))
        .and_then(|v| v.as_bool())
        .unwrap_or(false);

    let deps = val.get("dependencies").and_then(|d| d.as_table());
    let ffi_boundary = deps.and_then(|tbl| {
        if tbl.contains_key("pyo3") {
            Some("rust-pyo3".to_owned())
        } else if tbl.contains_key("napi") || tbl.contains_key("neon") {
            Some("rust-napi".to_owned())
        } else if tbl.contains_key("wasm-bindgen") {
            Some("rust-wasm".to_owned())
        } else {
            None
        }
    });

    Some(CrateManifestInfo {
        name,
        is_proc_macro,
        ffi_boundary,
    })
}
