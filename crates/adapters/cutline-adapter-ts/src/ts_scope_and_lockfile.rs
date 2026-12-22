use cutline_core::adapter_contract::{AdapterError, AdapterMatch, ExecSpec, LockfileDiffOutcome};
use cutline_core::cutline_config::CutlineConfig;
use cutline_core::graph_ir::WorkspacePackageDeps;
use cutline_core::identifiers::{PackageId, RepoRelPath};
use cutline_core::scope_plan::ScopeTarget;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;

/// Extracts intra-workspace JS/TS package dependencies and direct external npm dependencies
/// from each workspace's `package.json`.
pub fn extract_ts_workspace_deps(
    repo_root: &Path,
    workspaces: &[AdapterMatch],
) -> Result<Vec<WorkspacePackageDeps>, AdapterError> {
    let mut pkg_name_to_id: BTreeMap<String, PackageId> = BTreeMap::new();
    let mut raw_manifests: Vec<(&AdapterMatch, serde_json::Value)> = Vec::new();

    for ws in workspaces {
        let pkg_path = if ws.workspace_root.is_root_marker() {
            repo_root.join("package.json")
        } else {
            repo_root
                .join(ws.workspace_root.to_path_buf())
                .join("package.json")
        };
        let Ok(raw) = fs::read_to_string(&pkg_path) else {
            continue;
        };
        let Ok(val) = serde_json::from_str::<serde_json::Value>(&raw) else {
            continue;
        };
        if let Some(name) = val.get("name").and_then(|v| v.as_str()) {
            pkg_name_to_id.insert(normalise_npm_name(name), ws.package_id.clone());
        }
        pkg_name_to_id.insert(
            normalise_npm_name(ws.package_id.as_str()),
            ws.package_id.clone(),
        );
        raw_manifests.push((ws, val));
    }

    let mut out = Vec::with_capacity(raw_manifests.len());
    for (ws, val) in raw_manifests {
        let mut internal_deps = Vec::new();
        let mut external_deps = BTreeSet::new();

        for section in [
            "dependencies",
            "devDependencies",
            "peerDependencies",
            "optionalDependencies",
        ] {
            if let Some(obj) = val.get(section).and_then(|v| v.as_object()) {
                for key in obj.keys() {
                    let norm = normalise_npm_name(key);
                    if let Some(pkg_id) = pkg_name_to_id.get(&norm) {
                        if pkg_id != &ws.package_id && !internal_deps.contains(pkg_id) {
                            internal_deps.push(pkg_id.clone());
                        }
                    } else {
                        external_deps.insert(norm);
                    }
                }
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

/// Diffs `package-lock.json`, `pnpm-lock.yaml`, or `yarn.lock` between `base` and `head` to
/// return exact changed npm package names. Fails closed on unsupported/corrupt lockfiles.
pub fn diff_js_lockfile(
    path: &RepoRelPath,
    base_bytes: Option<&[u8]>,
    head_bytes: Option<&[u8]>,
) -> LockfileDiffOutcome {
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

    match path.file_name().unwrap_or("") {
        "package-lock.json" => diff_package_lock_json(base_str, head_str),
        "pnpm-lock.yaml" => diff_pnpm_lock_yaml(base_str, head_str),
        "yarn.lock" => diff_yarn_lock(base_str, head_str),
        other => LockfileDiffOutcome::FailClosed {
            reason: format!("unsupported JS lockfile format '{other}'"),
        },
    }
}

fn diff_package_lock_json(base_str: &str, head_str: &str) -> LockfileDiffOutcome {
    let (Ok(base_val), Ok(head_val)) = (
        serde_json::from_str::<serde_json::Value>(base_str),
        serde_json::from_str::<serde_json::Value>(head_str),
    ) else {
        return LockfileDiffOutcome::FailClosed {
            reason: "failed parsing package-lock.json".to_owned(),
        };
    };

    let (Some(base_pkgs), Some(head_pkgs)) = (
        base_val.get("packages").and_then(|v| v.as_object()),
        head_val.get("packages").and_then(|v| v.as_object()),
    ) else {
        return LockfileDiffOutcome::FailClosed {
            reason: "package-lock.json missing v2/v3 'packages' map".to_owned(),
        };
    };

    let mut changed = BTreeSet::new();
    for (k, hv) in head_pkgs {
        if base_pkgs.get(k) != Some(hv) {
            if let Some(pkg_name) = extract_npm_name_from_lock_key(k, hv) {
                changed.insert(pkg_name);
            } else {
                return LockfileDiffOutcome::FailClosed {
                    reason: format!("root or unattributed package-lock entry '{k}' changed"),
                };
            }
        }
    }
    for (k, bv) in base_pkgs {
        if !head_pkgs.contains_key(k) {
            if let Some(pkg_name) = extract_npm_name_from_lock_key(k, bv) {
                changed.insert(pkg_name);
            } else {
                return LockfileDiffOutcome::FailClosed {
                    reason: format!("root or unattributed package-lock entry '{k}' removed"),
                };
            }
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

fn extract_npm_name_from_lock_key(key: &str, val: &serde_json::Value) -> Option<String> {
    if key.is_empty() {
        // Root `""` entry in package-lock.json: check if only workspace metadata changed vs root deps.
        return val
            .get("name")
            .and_then(|v| v.as_str())
            .map(normalise_npm_name);
    }
    if let Some((_, pkg)) = key.rsplit_once("node_modules/")
        && !pkg.is_empty()
    {
        return Some(normalise_npm_name(pkg));
    }
    val.get("name")
        .and_then(|v| v.as_str())
        .map(normalise_npm_name)
}

fn diff_pnpm_lock_yaml(base_str: &str, head_str: &str) -> LockfileDiffOutcome {
    let Some(base_entries) = parse_pnpm_lock_entries(base_str) else {
        return LockfileDiffOutcome::FailClosed {
            reason: "failed parsing base pnpm-lock.yaml".to_owned(),
        };
    };
    let Some(head_entries) = parse_pnpm_lock_entries(head_str) else {
        return LockfileDiffOutcome::FailClosed {
            reason: "failed parsing head pnpm-lock.yaml".to_owned(),
        };
    };

    if base_entries.is_empty() && head_entries.is_empty() {
        return if base_str == head_str {
            LockfileDiffOutcome::NoSemanticChange
        } else {
            LockfileDiffOutcome::FailClosed {
                reason: "pnpm-lock.yaml changed outside parsed packages/snapshots sections"
                    .to_owned(),
            }
        };
    }

    let mut changed = BTreeSet::new();
    for (k, hv) in &head_entries {
        if base_entries.get(k) != Some(hv) {
            changed.insert(k.clone());
        }
    }
    for k in base_entries.keys() {
        if !head_entries.contains_key(k) {
            changed.insert(k.clone());
        }
    }

    if changed.is_empty() {
        if base_str == head_str {
            LockfileDiffOutcome::NoSemanticChange
        } else {
            LockfileDiffOutcome::FailClosed {
                reason: "pnpm-lock.yaml changed outside parsed packages/snapshots sections"
                    .to_owned(),
            }
        }
    } else {
        LockfileDiffOutcome::ChangedDeps {
            deps: changed,
            includes_reverse_closure: false,
        }
    }
}

/// Parses `pnpm-lock.yaml` v6/v9 `packages:` and `snapshots:` blocks into `package_name -> canonical block`.
fn parse_pnpm_lock_entries(raw: &str) -> Option<BTreeMap<String, Vec<String>>> {
    let mut section = "";
    let mut entries: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut current_pkg: Option<String> = None;
    let mut saw_lock_header = false;

    for line in raw.lines() {
        if line.starts_with("lockfileVersion:") {
            saw_lock_header = true;
            continue;
        }
        if !line.starts_with(' ') && !line.is_empty() && !line.starts_with('#') {
            section = line.trim_end_matches(':').trim();
            current_pkg = None;
            continue;
        }
        if !matches!(section, "packages" | "snapshots") {
            continue;
        }
        let indent = line.bytes().take_while(|&b| b == b' ').count();
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if indent == 2 && trimmed.ends_with(':') {
            let key = trimmed
                .trim_end_matches(':')
                .trim_matches('\'')
                .trim_matches('"')
                .trim_start_matches('/');
            let pkg_name = parse_pnpm_package_name(key);
            current_pkg = Some(pkg_name.clone());
            entries
                .entry(pkg_name)
                .or_default()
                .push(trimmed.to_owned());
        } else if indent > 2
            && let Some(ref pkg) = current_pkg
        {
            entries
                .entry(pkg.clone())
                .or_default()
                .push(trimmed.to_owned());
        }
    }

    if !saw_lock_header {
        return None;
    }
    Some(entries)
}

fn parse_pnpm_package_name(key: &str) -> String {
    // Handles both `@scope/pkg@1.2.3(...)` and `pkg@1.2.3(...)` and `/pkg/1.2.3`
    let before_paren = key.split('(').next().unwrap_or(key);
    if let Some(rest) = before_paren.strip_prefix('@') {
        if let Some(at_idx) = rest.find('@') {
            return normalise_npm_name(&before_paren[..at_idx + 1]);
        }
        if let Some(slash1) = rest.find('/') {
            let after_scope = &rest[slash1 + 1..];
            if let Some(slash2) = after_scope.find('/') {
                return normalise_npm_name(&before_paren[..1 + slash1 + 1 + slash2]);
            }
        }
    } else {
        if let Some(at_idx) = before_paren.find('@') {
            return normalise_npm_name(&before_paren[..at_idx]);
        }
        if let Some(slash) = before_paren.find('/') {
            return normalise_npm_name(&before_paren[..slash]);
        }
    }
    normalise_npm_name(before_paren)
}

fn diff_yarn_lock(base_str: &str, head_str: &str) -> LockfileDiffOutcome {
    let base_blocks = parse_yarn_blocks(base_str);
    let head_blocks = parse_yarn_blocks(head_str);
    if base_blocks.is_empty() || head_blocks.is_empty() {
        return LockfileDiffOutcome::FailClosed {
            reason: "failed parsing yarn.lock blocks".to_owned(),
        };
    }

    let mut changed = BTreeSet::new();
    for (k, hv) in &head_blocks {
        if base_blocks.get(k) != Some(hv) {
            changed.insert(k.clone());
        }
    }
    for k in base_blocks.keys() {
        if !head_blocks.contains_key(k) {
            changed.insert(k.clone());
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

fn parse_yarn_blocks(raw: &str) -> BTreeMap<String, Vec<String>> {
    let mut blocks: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut current: Option<String> = None;

    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if !line.starts_with(' ') && trimmed.ends_with(':') && !trimmed.starts_with("__metadata") {
            let first_spec = trimmed
                .trim_end_matches(':')
                .split(',')
                .next()
                .unwrap_or("")
                .trim()
                .trim_matches('"')
                .trim_matches('\'');
            let pkg = parse_pnpm_package_name(first_spec);
            current = Some(pkg.clone());
            blocks.entry(pkg).or_default().push(trimmed.to_owned());
        } else if line.starts_with(' ')
            && let Some(ref pkg) = current
        {
            blocks
                .entry(pkg.clone())
                .or_default()
                .push(trimmed.to_owned());
        }
    }
    blocks
}

/// Builds native build/lint/typecheck `ExecSpec`s for one affected JS/TS workspace.
pub fn build_ts_scope_commands(
    workspace: &AdapterMatch,
    target: ScopeTarget,
    changed_files: &[RepoRelPath],
    _affected_files: &[RepoRelPath],
    run_all: bool,
    _config: &CutlineConfig,
) -> Result<Vec<ExecSpec>, AdapterError> {
    let pm = workspace
        .metadata
        .get("package_manager")
        .map(String::as_str)
        .unwrap_or("npm");
    let mut specs = Vec::new();

    match target {
        ScopeTarget::Build => {
            specs.push(ExecSpec {
                adapter_id: "ts".to_owned(),
                package_id: workspace.package_id.clone(),
                working_dir: workspace.workspace_root.clone(),
                program: pm.to_owned(),
                args: vec!["run".to_owned(), "build".to_owned()],
                env: BTreeMap::new(),
                selected_test_count: 0,
                coalesced_to_files: false,
            });
        }
        ScopeTarget::Typecheck => {
            specs.push(ExecSpec {
                adapter_id: "ts".to_owned(),
                package_id: workspace.package_id.clone(),
                working_dir: workspace.workspace_root.clone(),
                program: "npx".to_owned(),
                args: vec!["tsc".to_owned(), "--noEmit".to_owned()],
                env: BTreeMap::new(),
                selected_test_count: 0,
                coalesced_to_files: false,
            });
        }
        ScopeTarget::Lint => {
            if run_all {
                specs.push(ExecSpec {
                    adapter_id: "ts".to_owned(),
                    package_id: workspace.package_id.clone(),
                    working_dir: workspace.workspace_root.clone(),
                    program: pm.to_owned(),
                    args: vec!["run".to_owned(), "lint".to_owned()],
                    env: BTreeMap::new(),
                    selected_test_count: 0,
                    coalesced_to_files: false,
                });
            } else {
                let lint_files: Vec<String> = changed_files
                    .iter()
                    .filter(|p| {
                        matches!(
                            p.extension(),
                            Some("ts" | "tsx" | "mts" | "cts" | "js" | "jsx" | "mjs" | "cjs")
                        )
                    })
                    .map(|p| relative_to_workspace(&workspace.workspace_root, p))
                    .collect();
                if !lint_files.is_empty() {
                    let mut args = vec!["eslint".to_owned()];
                    args.extend(lint_files);
                    specs.push(ExecSpec {
                        adapter_id: "ts".to_owned(),
                        package_id: workspace.package_id.clone(),
                        working_dir: workspace.workspace_root.clone(),
                        program: "npx".to_owned(),
                        args,
                        env: BTreeMap::new(),
                        selected_test_count: 0,
                        coalesced_to_files: true,
                    });
                }
            }
        }
        ScopeTarget::All => {}
    }

    Ok(specs)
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

fn normalise_npm_name(raw: &str) -> String {
    raw.trim().to_ascii_lowercase().replace('_', "-")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pnpm_lock_diff_identifies_changed_package_and_fails_closed_on_invalid_input() {
        let base = b"lockfileVersion: '9.0'\npackages:\n  zod@3.23.0:\n    resolution: {integrity: sha512-aaa}\n  vitest@2.0.0:\n    resolution: {integrity: sha512-bbb}\n";
        let head = b"lockfileVersion: '9.0'\npackages:\n  zod@3.24.0:\n    resolution: {integrity: sha512-ccc}\n  vitest@2.0.0:\n    resolution: {integrity: sha512-bbb}\n";
        let path = RepoRelPath::parse("pnpm-lock.yaml").unwrap();
        match diff_js_lockfile(&path, Some(base), Some(head)) {
            LockfileDiffOutcome::ChangedDeps { deps, .. } => {
                assert!(deps.contains("zod"));
                assert!(!deps.contains("vitest"));
            }
            other => panic!("expected ChangedDeps, got {other:?}"),
        }

        assert!(matches!(
            diff_js_lockfile(&path, Some(base), Some(b"not a lockfile")),
            LockfileDiffOutcome::FailClosed { .. }
        ));
    }
}
