use cutline_core::adapter_contract::{AdapterError, AdapterMatch, ExecSpec, LockfileDiffOutcome};
use cutline_core::cutline_config::CutlineConfig;
use cutline_core::graph_ir::WorkspacePackageDeps;
use cutline_core::identifiers::{PackageId, RepoRelPath};
use cutline_core::scope_plan::ScopeTarget;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;

/// Extracts Go module internal and external dependencies from `go.mod` `require` blocks.
pub fn extract_go_workspace_deps(
    repo_root: &Path,
    workspaces: &[AdapterMatch],
) -> Result<Vec<WorkspacePackageDeps>, AdapterError> {
    let mod_path_to_id: BTreeMap<String, PackageId> = workspaces
        .iter()
        .filter_map(|ws| {
            ws.metadata
                .get("module_path")
                .map(|m| (normalise_go_mod(m), ws.package_id.clone()))
        })
        .collect();

    let mut out = Vec::with_capacity(workspaces.len());
    for ws in workspaces {
        let go_mod = if ws.workspace_root.is_root_marker() {
            repo_root.join("go.mod")
        } else {
            repo_root
                .join(ws.workspace_root.to_path_buf())
                .join("go.mod")
        };
        let Ok(raw) = fs::read_to_string(&go_mod) else {
            continue;
        };
        let requires = parse_go_mod_requires(&raw);
        let mut internal_deps = Vec::new();
        let mut external_deps = BTreeSet::new();
        for req in requires {
            let norm = normalise_go_mod(&req);
            if let Some(pkg_id) = mod_path_to_id.get(&norm) {
                if pkg_id != &ws.package_id && !internal_deps.contains(pkg_id) {
                    internal_deps.push(pkg_id.clone());
                }
            } else {
                external_deps.insert(norm);
            }
        }
        out.push(WorkspacePackageDeps {
            package: ws.package_id.clone(),
            internal_deps,
            external_deps,
        });
    }
    Ok(out)
}

/// Diffs `go.sum` or `go.work.sum` entries (`<module> <version> <hash>`) between base and head.
pub fn diff_go_sum(
    path: &RepoRelPath,
    base_bytes: Option<&[u8]>,
    head_bytes: Option<&[u8]>,
) -> LockfileDiffOutcome {
    if !matches!(path.file_name().unwrap_or(""), "go.sum" | "go.work.sum") {
        return LockfileDiffOutcome::FailClosed {
            reason: format!("unsupported Go lockfile {}", path),
        };
    }
    let (Some(base_raw), Some(head_raw)) = (base_bytes, head_bytes) else {
        return LockfileDiffOutcome::FailClosed {
            reason: format!("{} added or deleted", path),
        };
    };
    let (Ok(base_str), Ok(head_str)) =
        (std::str::from_utf8(base_raw), std::str::from_utf8(head_raw))
    else {
        return LockfileDiffOutcome::FailClosed {
            reason: format!("{} is not valid UTF-8", path),
        };
    };

    let base_map = parse_go_sum_entries(base_str);
    let head_map = parse_go_sum_entries(head_str);
    if base_map.is_empty() && head_map.is_empty() {
        return if base_str == head_str {
            LockfileDiffOutcome::NoSemanticChange
        } else {
            LockfileDiffOutcome::FailClosed {
                reason: "go.sum changed without parseable module entries".to_owned(),
            }
        };
    }

    let mut changed = BTreeSet::new();
    for (mod_path, hv) in &head_map {
        if base_map.get(mod_path) != Some(hv) {
            changed.insert(mod_path.clone());
        }
    }
    for mod_path in base_map.keys() {
        if !head_map.contains_key(mod_path) {
            changed.insert(mod_path.clone());
        }
    }

    if changed.is_empty() {
        LockfileDiffOutcome::NoSemanticChange
    } else {
        LockfileDiffOutcome::ChangedDeps {
            deps: changed,
            includes_reverse_closure: false,
        }
    }
}

/// Builds Go package-directory-scoped `go build` and `go vet` commands for `cutline scope`.
pub fn build_go_scope_commands(
    workspace: &AdapterMatch,
    target: ScopeTarget,
    _changed_files: &[RepoRelPath],
    affected_files: &[RepoRelPath],
    run_all: bool,
    _config: &CutlineConfig,
) -> Result<Vec<ExecSpec>, AdapterError> {
    let mut dirs: BTreeSet<String> = BTreeSet::new();
    if !run_all {
        for file in affected_files {
            if file.extension() != Some("go") {
                continue;
            }
            let rel = relative_to_workspace(&workspace.workspace_root, file);
            let dir = Path::new(&rel)
                .parent()
                .map(|p| p.to_string_lossy().replace('\\', "/"))
                .unwrap_or_default();
            if dir.is_empty() || dir == "." {
                dirs.insert(".".to_owned());
            } else {
                dirs.insert(format!("./{dir}"));
            }
        }
    }
    if dirs.is_empty() {
        dirs.insert("./...".to_owned());
    }

    let mut specs = Vec::new();
    match target {
        ScopeTarget::Build => {
            let mut args = vec!["build".to_owned()];
            args.extend(dirs);
            specs.push(ExecSpec {
                adapter_id: "go".to_owned(),
                package_id: workspace.package_id.clone(),
                working_dir: workspace.workspace_root.clone(),
                program: "go".to_owned(),
                args,
                env: BTreeMap::new(),
                selected_test_count: 0,
                coalesced_to_files: false,
            });
        }
        ScopeTarget::Lint | ScopeTarget::Typecheck => {
            let mut args = vec!["vet".to_owned()];
            args.extend(dirs);
            specs.push(ExecSpec {
                adapter_id: "go".to_owned(),
                package_id: workspace.package_id.clone(),
                working_dir: workspace.workspace_root.clone(),
                program: "go".to_owned(),
                args,
                env: BTreeMap::new(),
                selected_test_count: 0,
                coalesced_to_files: false,
            });
        }
        ScopeTarget::All => {}
    }
    Ok(specs)
}

fn parse_go_mod_requires(raw: &str) -> Vec<String> {
    let mut requires = Vec::new();
    let mut in_block = false;
    for line in raw.lines() {
        let clean = line.split("//").next().unwrap_or("").trim();
        if clean.is_empty() {
            continue;
        }
        if clean == "require (" {
            in_block = true;
            continue;
        }
        if in_block {
            if clean == ")" {
                in_block = false;
                continue;
            }
            if let Some(mod_path) = clean.split_whitespace().next() {
                requires.push(mod_path.trim_matches('"').to_owned());
            }
        } else if let Some(rest) = clean.strip_prefix("require ")
            && let Some(mod_path) = rest.split_whitespace().next()
        {
            requires.push(mod_path.trim_matches('"').to_owned());
        }
    }
    requires
}

fn parse_go_sum_entries(raw: &str) -> BTreeMap<String, BTreeSet<String>> {
    let mut map: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for line in raw.lines() {
        let mut parts = line.split_whitespace();
        let (Some(mod_path), Some(ver), Some(hash)) = (parts.next(), parts.next(), parts.next())
        else {
            continue;
        };
        map.entry(normalise_go_mod(mod_path))
            .or_default()
            .insert(format!("{ver} {hash}"));
    }
    map
}

fn relative_to_workspace(ws_root: &RepoRelPath, path: &RepoRelPath) -> String {
    if ws_root.is_root_marker() {
        return path.as_str().to_owned();
    }
    let prefix = format!("{}/", ws_root.as_str());
    path.as_str()
        .strip_prefix(&prefix)
        .unwrap_or(path.as_str())
        .to_owned()
}

fn normalise_go_mod(raw: &str) -> String {
    raw.trim().to_ascii_lowercase().replace('_', "-")
}
