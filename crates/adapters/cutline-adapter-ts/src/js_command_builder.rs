use cutline_core::adapter_contract::{AdapterError, AdapterMatch, ExecSpec};
use cutline_core::cutline_config::CutlineConfig;
use cutline_core::graph_ir::TestUnit;
use std::collections::{BTreeMap, BTreeSet};

/// Builds `vitest run` or `jest` commands scoped to affected spec files with `ARG_MAX` protection.
pub fn build_js_test_commands(
    workspace: &AdapterMatch,
    selected_tests: &[TestUnit],
    all_workspace_tests: &[TestUnit],
    run_all: bool,
    config: &CutlineConfig,
) -> Result<Vec<ExecSpec>, AdapterError> {
    let pkg_manager = workspace
        .metadata
        .get("package_manager")
        .map(String::as_str)
        .unwrap_or("pnpm");

    let mut base_args: Vec<String> = match pkg_manager {
        "pnpm" => vec!["exec".to_owned()],
        "yarn" => Vec::new(),
        _ => vec!["exec".to_owned(), "--".to_owned()],
    };

    if workspace.runner == "vitest" {
        base_args.push("vitest".to_owned());
        base_args.push("run".to_owned());
        if let Some(cfg) = workspace.metadata.get("runner_config") {
            base_args.push("--config".to_owned());
            base_args.push(cfg.clone());
        }
    } else {
        base_args.push("jest".to_owned());
        if let Some(cfg) = workspace.metadata.get("runner_config") {
            base_args.push("--config".to_owned());
            base_args.push(cfg.clone());
        }
    }

    if run_all {
        return Ok(vec![ExecSpec {
            adapter_id: "ts".to_owned(),
            package_id: workspace.package_id.clone(),
            working_dir: workspace.workspace_root.clone(),
            program: pkg_manager.to_owned(),
            args: base_args,
            env: BTreeMap::new(),
            selected_test_count: all_workspace_tests.len(),
            coalesced_to_files: true,
        }]);
    }

    if selected_tests.is_empty() {
        return Ok(Vec::new());
    }

    // Collect deduplicated spec file paths relative to `workspace.workspace_root`.
    let ws_prefix = if workspace.workspace_root.is_root_marker() {
        String::new()
    } else {
        format!("{}/", workspace.workspace_root.as_str())
    };
    let spec_files: Vec<String> = selected_tests
        .iter()
        .map(|t| {
            t.file
                .as_str()
                .strip_prefix(&ws_prefix)
                .unwrap_or(t.file.as_str())
                .to_owned()
        })
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();

    let total_spec_files: usize = all_workspace_tests
        .iter()
        .map(|t| t.file.as_str())
        .collect::<BTreeSet<_>>()
        .len();

    let approx_arg_bytes: usize = spec_files.iter().map(|f| f.len() + 1).sum();
    let ratio = if total_spec_files == 0 {
        1.0
    } else {
        spec_files.len() as f64 / total_spec_files as f64
    };

    if approx_arg_bytes >= config.max_cli_arg_bytes
        || (total_spec_files >= 5 && ratio >= config.coalesce_file_ratio)
    {
        return Ok(vec![ExecSpec {
            adapter_id: "ts".to_owned(),
            package_id: workspace.package_id.clone(),
            working_dir: workspace.workspace_root.clone(),
            program: pkg_manager.to_owned(),
            args: base_args,
            env: BTreeMap::new(),
            selected_test_count: selected_tests.len(),
            coalesced_to_files: true,
        }]);
    }

    let mut args = base_args;
    args.extend(spec_files);

    Ok(vec![ExecSpec {
        adapter_id: "ts".to_owned(),
        package_id: workspace.package_id.clone(),
        working_dir: workspace.workspace_root.clone(),
        program: pkg_manager.to_owned(),
        args,
        env: BTreeMap::new(),
        selected_test_count: selected_tests.len(),
        coalesced_to_files: true,
    }])
}
