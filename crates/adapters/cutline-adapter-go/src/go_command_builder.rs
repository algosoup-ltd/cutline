use cutline_core::adapter_contract::{AdapterError, AdapterMatch, CommandBuildOptions, ExecSpec};
use cutline_core::cutline_config::CutlineConfig;
use cutline_core::graph_ir::TestUnit;
use std::collections::{BTreeMap, BTreeSet};

/// Builds `go test` commands scoped strictly to affected Go packages, preserving exact `-run`
/// filters (chunked under `ARG_MAX`) whenever a package contains a split boulder file.
pub fn build_go_test_commands(
    workspace: &AdapterMatch,
    selected_tests: &[TestUnit],
    all_workspace_tests: &[TestUnit],
    options: &CommandBuildOptions,
    config: &CutlineConfig,
) -> Result<Vec<ExecSpec>, AdapterError> {
    if options.run_all {
        return Ok(vec![ExecSpec {
            adapter_id: "go".to_owned(),
            package_id: workspace.package_id.clone(),
            working_dir: workspace.workspace_root.clone(),
            program: "go".to_owned(),
            args: vec!["test".to_owned(), "./...".to_owned()],
            env: BTreeMap::new(),
            selected_test_count: all_workspace_tests.len(),
            coalesced_to_files: true,
        }]);
    }

    if selected_tests.is_empty() {
        return Ok(Vec::new());
    }

    let ws_prefix = if workspace.workspace_root.is_root_marker() {
        String::new()
    } else {
        format!("{}/", workspace.workspace_root.as_str())
    };

    let mut total_per_pkg: BTreeMap<String, usize> = BTreeMap::new();
    for t in all_workspace_tests {
        *total_per_pkg
            .entry(go_pkg_spec(t.file.as_str(), &ws_prefix))
            .or_default() += 1;
    }

    let mut locked_pkgs: BTreeSet<String> = BTreeSet::new();
    let mut selected_per_pkg: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for t in selected_tests {
        let pkg = go_pkg_spec(t.file.as_str(), &ws_prefix);
        if options.no_coalesce_files.contains(&t.file) {
            locked_pkgs.insert(pkg.clone());
        }
        selected_per_pkg
            .entry(pkg)
            .or_default()
            .insert(t.filter_token.clone());
    }

    let mut coalesced_pkgs: Vec<String> = Vec::new();
    let mut coalesced_count = 0usize;
    let mut sparse_specs: Vec<ExecSpec> = Vec::new();

    for (pkg, test_names) in &selected_per_pkg {
        let total = total_per_pkg.get(pkg).copied().unwrap_or(test_names.len());
        let ratio = if total == 0 {
            1.0
        } else {
            test_names.len() as f64 / total as f64
        };
        let is_locked = options.disable_coalescing || locked_pkgs.contains(pkg);

        if !is_locked
            && (ratio >= config.coalesce_file_ratio || test_names.len() > config.coalesce_max_names)
        {
            coalesced_pkgs.push(pkg.clone());
            coalesced_count += test_names.len();
        } else {
            let escaped: Vec<String> = test_names.iter().map(|n| escape_go_regex(n)).collect();
            let budget = config
                .max_cli_arg_bytes
                .saturating_sub(pkg.len() + 64)
                .max(256);
            let mut current = Vec::new();
            let mut bytes = 0usize;
            for name in escaped {
                let add = name.len() + 1;
                if !current.is_empty() && bytes + add > budget {
                    let count = current.len();
                    let regex = format!("^({})$", current.join("|"));
                    sparse_specs.push(ExecSpec {
                        adapter_id: "go".to_owned(),
                        package_id: workspace.package_id.clone(),
                        working_dir: workspace.workspace_root.clone(),
                        program: "go".to_owned(),
                        args: vec!["test".to_owned(), "-run".to_owned(), regex, pkg.clone()],
                        env: BTreeMap::new(),
                        selected_test_count: count,
                        coalesced_to_files: false,
                    });
                    current = Vec::new();
                    bytes = 0;
                }
                bytes += add;
                current.push(name);
            }
            if !current.is_empty() {
                let count = current.len();
                let regex = format!("^({})$", current.join("|"));
                sparse_specs.push(ExecSpec {
                    adapter_id: "go".to_owned(),
                    package_id: workspace.package_id.clone(),
                    working_dir: workspace.workspace_root.clone(),
                    program: "go".to_owned(),
                    args: vec!["test".to_owned(), "-run".to_owned(), regex, pkg.clone()],
                    env: BTreeMap::new(),
                    selected_test_count: count,
                    coalesced_to_files: false,
                });
            }
        }
    }

    let mut specs = Vec::new();
    if !coalesced_pkgs.is_empty() {
        let pkg_arg_bytes: usize = coalesced_pkgs.iter().map(|p| p.len() + 1).sum();
        let mut args = vec!["test".to_owned()];
        if pkg_arg_bytes <= config.max_cli_arg_bytes {
            args.extend(coalesced_pkgs);
        } else {
            args.push("./...".to_owned());
        }
        specs.push(ExecSpec {
            adapter_id: "go".to_owned(),
            package_id: workspace.package_id.clone(),
            working_dir: workspace.workspace_root.clone(),
            program: "go".to_owned(),
            args,
            env: BTreeMap::new(),
            selected_test_count: coalesced_count,
            coalesced_to_files: true,
        });
    }
    specs.extend(sparse_specs);
    Ok(specs)
}

fn go_pkg_spec(file_path: &str, ws_prefix: &str) -> String {
    let rel = file_path.strip_prefix(ws_prefix).unwrap_or(file_path);
    match rel.rsplit_once('/') {
        Some((dir, _)) if !dir.is_empty() => format!("./{dir}"),
        _ => ".".to_owned(),
    }
}

fn escape_go_regex(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    for ch in name.chars() {
        if matches!(
            ch,
            '.' | '+' | '*' | '?' | '(' | ')' | '|' | '[' | ']' | '{' | '}' | '^' | '$' | '\\'
        ) {
            out.push('\\');
        }
        out.push(ch);
    }
    out
}
