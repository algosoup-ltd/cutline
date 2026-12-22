use cutline_core::adapter_contract::{AdapterError, AdapterMatch, CommandBuildOptions, ExecSpec};
use cutline_core::cutline_config::CutlineConfig;
use cutline_core::graph_ir::TestUnit;
use std::collections::{BTreeMap, BTreeSet};

/// Builds `pytest` execution commands with per-file coalescing, `ARG_MAX` protection, and
/// exact nodeid preservation for split boulder files (`options.no_coalesce_files`).
pub fn build_pytest_commands(
    workspace: &AdapterMatch,
    selected_tests: &[TestUnit],
    all_workspace_tests: &[TestUnit],
    options: &CommandBuildOptions,
    config: &CutlineConfig,
) -> Result<Vec<ExecSpec>, AdapterError> {
    let runner_bin = workspace
        .metadata
        .get("runner_bin")
        .map(String::as_str)
        .unwrap_or("pytest");

    let (program, base_args) = if runner_bin == "uv" {
        ("uv".to_owned(), vec!["run".to_owned(), "pytest".to_owned()])
    } else {
        (runner_bin.to_owned(), Vec::new())
    };

    if options.run_all {
        return Ok(vec![ExecSpec {
            adapter_id: "python".to_owned(),
            package_id: workspace.package_id.clone(),
            working_dir: workspace.workspace_root.clone(),
            program,
            args: base_args,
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

    let mut total_per_file: BTreeMap<&str, usize> = BTreeMap::new();
    for t in all_workspace_tests {
        *total_per_file.entry(t.file.as_str()).or_default() += 1;
    }

    let mut selected_per_file: BTreeMap<&str, Vec<&TestUnit>> = BTreeMap::new();
    for t in selected_tests {
        selected_per_file
            .entry(t.file.as_str())
            .or_default()
            .push(t);
    }

    let mut node_args: Vec<String> = Vec::new();
    let mut file_args: BTreeSet<String> = BTreeSet::new();
    let mut coalesced_any = false;
    let mut has_no_coalesce = false;

    for (file_str, tests) in &selected_per_file {
        let rel_file = file_str.strip_prefix(&ws_prefix).unwrap_or(file_str);
        file_args.insert(rel_file.to_owned());

        let is_boulder_split = tests
            .first()
            .is_some_and(|t| options.no_coalesce_files.contains(&t.file));
        let total = total_per_file.get(file_str).copied().unwrap_or(tests.len());
        let owns_entire_file = !is_boulder_split && total > 0 && tests.len() >= total;
        let is_locked_exact = is_boulder_split || (options.disable_coalescing && !owns_entire_file);
        if is_locked_exact {
            has_no_coalesce = true;
        }

        let ratio = if total == 0 {
            1.0
        } else {
            tests.len() as f64 / total as f64
        };
        let has_file_fallback = tests.iter().any(|t| t.symbol_name.is_none());

        if !is_locked_exact
            && (owns_entire_file
                || has_file_fallback
                || ratio >= config.coalesce_file_ratio
                || tests.len() > config.coalesce_max_names)
        {
            coalesced_any = true;
            node_args.push(rel_file.to_owned());
        } else {
            for t in tests {
                let rel_token = t
                    .filter_token
                    .strip_prefix(&ws_prefix)
                    .unwrap_or(&t.filter_token);
                node_args.push(rel_token.to_owned());
            }
        }
    }

    let node_arg_bytes: usize = node_args.iter().map(|s| s.len() + 1).sum();
    if node_arg_bytes <= config.max_cli_arg_bytes {
        let mut args = base_args;
        args.extend(node_args);
        return Ok(vec![ExecSpec {
            adapter_id: "python".to_owned(),
            package_id: workspace.package_id.clone(),
            working_dir: workspace.workspace_root.clone(),
            program,
            args,
            env: BTreeMap::new(),
            selected_test_count: selected_tests.len(),
            coalesced_to_files: coalesced_any,
        }]);
    }

    // If boulder-split files are present, chunk exact nodeids into multiple commands rather than
    // collapsing back to whole files (which would duplicate work across shards).
    if has_no_coalesce {
        let mut specs = Vec::new();
        let mut current = Vec::new();
        let mut bytes = 0usize;
        for arg in node_args {
            let add = arg.len() + 1;
            if !current.is_empty() && bytes + add > config.max_cli_arg_bytes {
                let mut args = base_args.clone();
                let count = current.len();
                args.extend(current);
                specs.push(ExecSpec {
                    adapter_id: "python".to_owned(),
                    package_id: workspace.package_id.clone(),
                    working_dir: workspace.workspace_root.clone(),
                    program: program.clone(),
                    args,
                    env: BTreeMap::new(),
                    selected_test_count: count,
                    coalesced_to_files: false,
                });
                current = Vec::new();
                bytes = 0;
            }
            bytes += add;
            current.push(arg);
        }
        if !current.is_empty() {
            let mut args = base_args;
            let count = current.len();
            args.extend(current);
            specs.push(ExecSpec {
                adapter_id: "python".to_owned(),
                package_id: workspace.package_id.clone(),
                working_dir: workspace.workspace_root.clone(),
                program,
                args,
                env: BTreeMap::new(),
                selected_test_count: count,
                coalesced_to_files: false,
            });
        }
        return Ok(specs);
    }

    let file_arg_bytes: usize = file_args.iter().map(|s| s.len() + 1).sum();
    let mut args = base_args;
    if file_arg_bytes <= config.max_cli_arg_bytes {
        args.extend(file_args);
    }
    Ok(vec![ExecSpec {
        adapter_id: "python".to_owned(),
        package_id: workspace.package_id.clone(),
        working_dir: workspace.workspace_root.clone(),
        program,
        args,
        env: BTreeMap::new(),
        selected_test_count: selected_tests.len(),
        coalesced_to_files: true,
    }])
}
