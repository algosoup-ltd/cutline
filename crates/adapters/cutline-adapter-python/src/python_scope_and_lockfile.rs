use cutline_core::adapter_contract::{AdapterError, AdapterMatch, ExecSpec, LockfileDiffOutcome};
use cutline_core::cutline_config::CutlineConfig;
use cutline_core::graph_ir::WorkspacePackageDeps;
use cutline_core::identifiers::{PackageId, RepoRelPath};
use cutline_core::scope_plan::ScopeTarget;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fs;
use std::path::Path;

/// Extracts intra-workspace Python package dependencies and direct external dependencies from
/// `pyproject.toml`.
pub fn extract_python_workspace_deps(
    repo_root: &Path,
    workspaces: &[AdapterMatch],
) -> Result<Vec<WorkspacePackageDeps>, AdapterError> {
    let known_pkgs: BTreeMap<String, PackageId> = workspaces
        .iter()
        .map(|ws| {
            let raw_name = ws
                .package_id
                .as_str()
                .strip_prefix("py:")
                .unwrap_or(ws.package_id.as_str());
            (normalise_py_name(raw_name), ws.package_id.clone())
        })
        .collect();

    let mut out = Vec::with_capacity(workspaces.len());
    for ws in workspaces {
        let pyproject = if ws.workspace_root.is_root_marker() {
            repo_root.join("pyproject.toml")
        } else {
            repo_root
                .join(ws.workspace_root.to_path_buf())
                .join("pyproject.toml")
        };
        let Ok(raw) = fs::read_to_string(&pyproject) else {
            continue;
        };
        let Ok(val) = toml::from_str::<toml::Value>(&raw) else {
            continue;
        };

        let mut dep_names = BTreeSet::new();
        if let Some(deps) = val
            .get("project")
            .and_then(|p| p.get("dependencies"))
            .and_then(|d| d.as_array())
        {
            for item in deps {
                if let Some(spec) = item.as_str()
                    && let Some(name) = parse_pep508_name(spec)
                {
                    dep_names.insert(name);
                }
            }
        }
        if let Some(opt_tbl) = val
            .get("project")
            .and_then(|p| p.get("optional-dependencies"))
            .and_then(|d| d.as_table())
        {
            for group in opt_tbl.values() {
                if let Some(arr) = group.as_array() {
                    for item in arr {
                        if let Some(spec) = item.as_str()
                            && let Some(name) = parse_pep508_name(spec)
                        {
                            dep_names.insert(name);
                        }
                    }
                }
            }
        }
        if let Some(groups) = val.get("dependency-groups").and_then(|d| d.as_table()) {
            for group in groups.values() {
                if let Some(arr) = group.as_array() {
                    for item in arr {
                        if let Some(spec) = item.as_str()
                            && let Some(name) = parse_pep508_name(spec)
                        {
                            dep_names.insert(name);
                        }
                    }
                }
            }
        }

        let mut internal_deps = Vec::new();
        let mut external_deps = BTreeSet::new();
        for name in dep_names {
            if let Some(pkg_id) = known_pkgs.get(&name) {
                if pkg_id != &ws.package_id && !internal_deps.contains(pkg_id) {
                    internal_deps.push(pkg_id.clone());
                }
            } else {
                external_deps.insert(name);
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

/// Diffs `uv.lock` or `poetry.lock` TOML lockfiles with reverse dependency propagation.
pub fn diff_python_lockfile(
    path: &RepoRelPath,
    base_bytes: Option<&[u8]>,
    head_bytes: Option<&[u8]>,
) -> LockfileDiffOutcome {
    if !matches!(path.file_name().unwrap_or(""), "uv.lock" | "poetry.lock") {
        return LockfileDiffOutcome::FailClosed {
            reason: format!("unsupported Python lockfile {}", path),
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

    let (Some(base_pkgs), Some(head_pkgs)) = (
        parse_toml_lock_packages(base_str),
        parse_toml_lock_packages(head_str),
    ) else {
        return LockfileDiffOutcome::FailClosed {
            reason: format!("failed parsing {}", path),
        };
    };

    let mut directly_changed = BTreeSet::new();
    for (k, hv) in &head_pkgs {
        if base_pkgs.get(k) != Some(hv) {
            directly_changed.insert(hv.name.clone());
        }
    }
    for (k, bv) in &base_pkgs {
        if !head_pkgs.contains_key(k) {
            directly_changed.insert(bv.name.clone());
        }
    }

    if directly_changed.is_empty() {
        return LockfileDiffOutcome::NoSemanticChange;
    }

    let mut reverse_deps: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for pkg in base_pkgs.values().chain(head_pkgs.values()) {
        for dep in &pkg.deps {
            reverse_deps
                .entry(dep.clone())
                .or_default()
                .insert(pkg.name.clone());
        }
    }

    let mut affected = BTreeSet::new();
    let mut queue = VecDeque::new();
    for name in directly_changed {
        if affected.insert(name.clone()) {
            queue.push_back(name);
        }
    }
    while let Some(curr) = queue.pop_front() {
        if let Some(parents) = reverse_deps.get(&curr) {
            for parent in parents {
                if affected.insert(parent.clone()) {
                    queue.push_back(parent.clone());
                }
            }
        }
    }

    LockfileDiffOutcome::ChangedDeps {
        deps: affected,
        includes_reverse_closure: true,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct PyLockPkg {
    name: String,
    version: String,
    deps: BTreeSet<String>,
}

fn parse_toml_lock_packages(raw: &str) -> Option<BTreeMap<(String, String), PyLockPkg>> {
    let val: toml::Value = toml::from_str(raw).ok()?;
    let packages = val.get("package")?.as_array()?;
    let mut out = BTreeMap::new();
    for pkg in packages {
        let name = normalise_py_name(pkg.get("name")?.as_str()?);
        let version = pkg
            .get("version")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_owned();
        let mut deps = BTreeSet::new();
        if let Some(arr) = pkg.get("dependencies").and_then(|v| v.as_array()) {
            for d in arr {
                if let Some(dn) = d.get("name").and_then(|v| v.as_str()) {
                    deps.insert(normalise_py_name(dn));
                }
            }
        } else if let Some(tbl) = pkg.get("dependencies").and_then(|v| v.as_table()) {
            for key in tbl.keys() {
                deps.insert(normalise_py_name(key));
            }
        }
        out.insert(
            (name.clone(), version.clone()),
            PyLockPkg {
                name,
                version,
                deps,
            },
        );
    }
    Some(out)
}

/// Builds file-local `ruff check` and `mypy` commands for `cutline scope`.
pub fn build_python_scope_commands(
    workspace: &AdapterMatch,
    target: ScopeTarget,
    changed_files: &[RepoRelPath],
    affected_files: &[RepoRelPath],
    run_all: bool,
    _config: &CutlineConfig,
) -> Result<Vec<ExecSpec>, AdapterError> {
    let mut specs = Vec::new();
    match target {
        ScopeTarget::Lint => {
            if run_all {
                specs.push(ExecSpec {
                    adapter_id: "python".to_owned(),
                    package_id: workspace.package_id.clone(),
                    working_dir: workspace.workspace_root.clone(),
                    program: "ruff".to_owned(),
                    args: vec!["check".to_owned(), ".".to_owned()],
                    env: BTreeMap::new(),
                    selected_test_count: 0,
                    coalesced_to_files: false,
                });
            } else {
                let py_files: Vec<String> = changed_files
                    .iter()
                    .filter(|p| p.extension() == Some("py"))
                    .map(|p| relative_to_workspace(&workspace.workspace_root, p))
                    .collect();
                if !py_files.is_empty() {
                    let mut args = vec!["check".to_owned()];
                    args.extend(py_files);
                    specs.push(ExecSpec {
                        adapter_id: "python".to_owned(),
                        package_id: workspace.package_id.clone(),
                        working_dir: workspace.workspace_root.clone(),
                        program: "ruff".to_owned(),
                        args,
                        env: BTreeMap::new(),
                        selected_test_count: 0,
                        coalesced_to_files: true,
                    });
                }
            }
        }
        ScopeTarget::Typecheck => {
            if run_all {
                specs.push(ExecSpec {
                    adapter_id: "python".to_owned(),
                    package_id: workspace.package_id.clone(),
                    working_dir: workspace.workspace_root.clone(),
                    program: "mypy".to_owned(),
                    args: vec![".".to_owned()],
                    env: BTreeMap::new(),
                    selected_test_count: 0,
                    coalesced_to_files: false,
                });
            } else {
                let py_files: Vec<String> = affected_files
                    .iter()
                    .filter(|p| p.extension() == Some("py"))
                    .map(|p| relative_to_workspace(&workspace.workspace_root, p))
                    .collect();
                if !py_files.is_empty() {
                    specs.push(ExecSpec {
                        adapter_id: "python".to_owned(),
                        package_id: workspace.package_id.clone(),
                        working_dir: workspace.workspace_root.clone(),
                        program: "mypy".to_owned(),
                        args: py_files,
                        env: BTreeMap::new(),
                        selected_test_count: 0,
                        coalesced_to_files: true,
                    });
                }
            }
        }
        ScopeTarget::Build | ScopeTarget::All => {}
    }
    Ok(specs)
}

fn parse_pep508_name(spec: &str) -> Option<String> {
    let trimmed = spec.trim();
    if trimmed.is_empty() || trimmed.starts_with('#') {
        return None;
    }
    let name: String = trimmed
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_' || *c == '.')
        .collect();
    if name.is_empty() {
        None
    } else {
        Some(normalise_py_name(&name))
    }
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

fn normalise_py_name(raw: &str) -> String {
    raw.trim().to_ascii_lowercase().replace(['_', '.'], "-")
}
