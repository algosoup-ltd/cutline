use cutline_core::adapter_contract::{AdapterError, AdapterMatch, ExecSpec, LockfileDiffOutcome};
use cutline_core::cutline_config::CutlineConfig;
use cutline_core::graph_ir::WorkspacePackageDeps;
use cutline_core::identifiers::{PackageId, RepoRelPath};
use cutline_core::scope_plan::ScopeTarget;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fs;
use std::path::Path;

/// Extracts intra-workspace crate dependencies and direct external dependencies from each crate's
/// `Cargo.toml` (`[dependencies]`, `[dev-dependencies]`, `[build-dependencies]`, and target deps).
pub fn extract_rust_workspace_deps(
    repo_root: &Path,
    workspaces: &[AdapterMatch],
) -> Result<Vec<WorkspacePackageDeps>, AdapterError> {
    let known_pkgs: BTreeMap<String, PackageId> = workspaces
        .iter()
        .map(|ws| {
            let crate_name = ws
                .metadata
                .get("crate_name")
                .cloned()
                .unwrap_or_else(|| ws.package_id.as_str().to_owned());
            (normalise_crate_name(&crate_name), ws.package_id.clone())
        })
        .collect();

    let mut out = Vec::with_capacity(workspaces.len());
    for ws in workspaces {
        let manifest_path = if ws.workspace_root.is_root_marker() {
            repo_root.join("Cargo.toml")
        } else {
            repo_root
                .join(ws.workspace_root.to_path_buf())
                .join("Cargo.toml")
        };
        let Ok(raw) = fs::read_to_string(&manifest_path) else {
            continue;
        };
        let Ok(val) = toml::from_str::<toml::Value>(&raw) else {
            continue;
        };

        let mut raw_dep_names: BTreeSet<String> = BTreeSet::new();
        collect_cargo_dep_keys(&val, &mut raw_dep_names);

        let mut internal_deps: Vec<PackageId> = Vec::new();
        let mut external_deps: BTreeSet<String> = BTreeSet::new();
        for dep_name in raw_dep_names {
            let norm = normalise_crate_name(&dep_name);
            if let Some(pkg_id) = known_pkgs.get(&norm) {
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

fn collect_cargo_dep_keys(val: &toml::Value, out: &mut BTreeSet<String>) {
    for section in ["dependencies", "dev-dependencies", "build-dependencies"] {
        if let Some(tbl) = val.get(section).and_then(|v| v.as_table()) {
            for (key, entry) in tbl {
                let pkg = entry
                    .as_table()
                    .and_then(|t| t.get("package"))
                    .and_then(|p| p.as_str())
                    .unwrap_or(key.as_str());
                out.insert(pkg.to_owned());
            }
        }
    }
    if let Some(targets) = val.get("target").and_then(|v| v.as_table()) {
        for target_cfg in targets.values() {
            for section in ["dependencies", "dev-dependencies", "build-dependencies"] {
                if let Some(tbl) = target_cfg.get(section).and_then(|v| v.as_table()) {
                    for (key, entry) in tbl {
                        let pkg = entry
                            .as_table()
                            .and_then(|t| t.get("package"))
                            .and_then(|p| p.as_str())
                            .unwrap_or(key.as_str());
                        out.insert(pkg.to_owned());
                    }
                }
            }
        }
    }
}

/// Parses `base` vs `head` `Cargo.lock` TOML blobs and walks reverse lockfile dependencies to
/// return every changed package AND every package in the lockfile that transitively depends on it.
///
/// Any unparseable or missing lockfile fails closed (`LockfileDiffOutcome::FailClosed`).
pub fn diff_cargo_lock(
    path: &RepoRelPath,
    base_bytes: Option<&[u8]>,
    head_bytes: Option<&[u8]>,
) -> LockfileDiffOutcome {
    if path.file_name() != Some("Cargo.lock") {
        return LockfileDiffOutcome::FailClosed {
            reason: format!("unsupported Rust lockfile {}", path),
        };
    }
    let (Some(base_raw), Some(head_raw)) = (base_bytes, head_bytes) else {
        return LockfileDiffOutcome::FailClosed {
            reason: "Cargo.lock added or deleted".to_owned(),
        };
    };
    let (Ok(base_str), Ok(head_str)) =
        (std::str::from_utf8(base_raw), std::str::from_utf8(head_raw))
    else {
        return LockfileDiffOutcome::FailClosed {
            reason: "Cargo.lock is not valid UTF-8".to_owned(),
        };
    };

    let (Some(base_pkgs), Some(head_pkgs)) = (
        parse_cargo_lock_packages(base_str),
        parse_cargo_lock_packages(head_str),
    ) else {
        return LockfileDiffOutcome::FailClosed {
            reason: "failed parsing Cargo.lock TOML".to_owned(),
        };
    };

    let mut directly_changed: BTreeSet<String> = BTreeSet::new();
    for (key, head_entry) in &head_pkgs {
        if base_pkgs.get(key) != Some(head_entry) {
            directly_changed.insert(head_entry.name.clone());
        }
    }
    for (key, base_entry) in &base_pkgs {
        if !head_pkgs.contains_key(key) {
            directly_changed.insert(base_entry.name.clone());
        }
    }

    if directly_changed.is_empty() {
        return LockfileDiffOutcome::NoSemanticChange;
    }

    // Walk reverse dependencies across both base and head lockfiles so transitive crate updates
    // propagate cleanly to their direct/workspace parent crates.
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
struct CargoLockEntry {
    name: String,
    version: String,
    source: Option<String>,
    checksum: Option<String>,
    deps: BTreeSet<String>,
}

fn parse_cargo_lock_packages(raw: &str) -> Option<BTreeMap<(String, String), CargoLockEntry>> {
    let val: toml::Value = toml::from_str(raw).ok()?;
    let packages = val.get("package")?.as_array()?;
    let mut out = BTreeMap::new();
    for pkg in packages {
        let name = normalise_crate_name(pkg.get("name")?.as_str()?);
        let version = pkg.get("version")?.as_str()?.to_owned();
        let source = pkg
            .get("source")
            .and_then(|v| v.as_str())
            .map(ToOwned::to_owned);
        let checksum = pkg
            .get("checksum")
            .and_then(|v| v.as_str())
            .map(ToOwned::to_owned);
        let mut deps = BTreeSet::new();
        if let Some(dep_list) = pkg.get("dependencies").and_then(|v| v.as_array()) {
            for item in dep_list {
                if let Some(dep_spec) = item.as_str()
                    && let Some(dep_name) = dep_spec.split_whitespace().next()
                {
                    deps.insert(normalise_crate_name(dep_name));
                }
            }
        }
        out.insert(
            (name.clone(), version.clone()),
            CargoLockEntry {
                name,
                version,
                source,
                checksum,
                deps,
            },
        );
    }
    Some(out)
}

/// Builds native `cargo check` / `cargo clippy` commands scoped to one affected Rust crate.
pub fn build_rust_scope_commands(
    workspace: &AdapterMatch,
    target: ScopeTarget,
    _changed_files: &[RepoRelPath],
    _affected_files: &[RepoRelPath],
    _run_all: bool,
    _config: &CutlineConfig,
) -> Result<Vec<ExecSpec>, AdapterError> {
    let crate_name = workspace
        .metadata
        .get("crate_name")
        .cloned()
        .unwrap_or_else(|| workspace.package_id.as_str().to_owned());
    let working_dir = workspace
        .metadata
        .get("cargo_workspace_root")
        .and_then(|s| {
            if s == "." {
                Some(RepoRelPath::repo_root_marker())
            } else {
                RepoRelPath::parse(s).ok()
            }
        })
        .unwrap_or_else(RepoRelPath::repo_root_marker);

    let mut specs = Vec::new();
    match target {
        ScopeTarget::Build | ScopeTarget::Typecheck => {
            specs.push(ExecSpec {
                adapter_id: "rust".to_owned(),
                package_id: workspace.package_id.clone(),
                working_dir,
                program: "cargo".to_owned(),
                args: vec![
                    "check".to_owned(),
                    "-p".to_owned(),
                    crate_name,
                    "--all-targets".to_owned(),
                ],
                env: BTreeMap::new(),
                selected_test_count: 0,
                coalesced_to_files: false,
            });
        }
        ScopeTarget::Lint => {
            specs.push(ExecSpec {
                adapter_id: "rust".to_owned(),
                package_id: workspace.package_id.clone(),
                working_dir,
                program: "cargo".to_owned(),
                args: vec![
                    "clippy".to_owned(),
                    "-p".to_owned(),
                    crate_name,
                    "--all-targets".to_owned(),
                    "--".to_owned(),
                    "-D".to_owned(),
                    "warnings".to_owned(),
                ],
                env: BTreeMap::new(),
                selected_test_count: 0,
                coalesced_to_files: false,
            });
        }
        ScopeTarget::All => {}
    }
    Ok(specs)
}

fn normalise_crate_name(raw: &str) -> String {
    raw.trim().to_ascii_lowercase().replace('_', "-")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Guarded invariant: bumping a transitive leaf dependency in Cargo.lock propagates up to the
    /// exact workspace crate depending on it without pulling in unrelated workspace crates, and
    /// corrupt Cargo.lock fails closed.
    #[test]
    fn cargo_lock_diff_scopes_transitive_bumps_and_fails_closed_on_corrupt_toml() {
        let base = br#"
version = 3

[[package]]
name = "app-a"
version = "0.1.0"
dependencies = ["mid-dep 1.0.0"]

[[package]]
name = "app-b"
version = "0.1.0"
dependencies = ["other-dep 1.0.0"]

[[package]]
name = "mid-dep"
version = "1.0.0"
dependencies = ["leaf-dep 1.0.0"]

[[package]]
name = "leaf-dep"
version = "1.0.0"

[[package]]
name = "other-dep"
version = "1.0.0"
"#;
        let head = br#"
version = 3

[[package]]
name = "app-a"
version = "0.1.0"
dependencies = ["mid-dep 1.0.0"]

[[package]]
name = "app-b"
version = "0.1.0"
dependencies = ["other-dep 1.0.0"]

[[package]]
name = "mid-dep"
version = "1.0.0"
dependencies = ["leaf-dep 1.0.1"]

[[package]]
name = "leaf-dep"
version = "1.0.1"

[[package]]
name = "other-dep"
version = "1.0.0"
"#;
        let path = RepoRelPath::parse("Cargo.lock").unwrap();
        match diff_cargo_lock(&path, Some(base), Some(head)) {
            LockfileDiffOutcome::ChangedDeps {
                deps,
                includes_reverse_closure,
            } => {
                assert!(includes_reverse_closure);
                assert!(deps.contains("leaf-dep"));
                assert!(deps.contains("mid-dep"));
                assert!(deps.contains("app-a"));
                assert!(!deps.contains("app-b"));
                assert!(!deps.contains("other-dep"));
            }
            other => panic!("expected ChangedDeps, got {other:?}"),
        }

        // Corrupt Cargo.lock MUST fail closed.
        assert!(matches!(
            diff_cargo_lock(&path, Some(base), Some(b"not = [valid toml")),
            LockfileDiffOutcome::FailClosed { .. }
        ));
    }
}
