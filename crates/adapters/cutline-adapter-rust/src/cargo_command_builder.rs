use cutline_core::adapter_contract::{AdapterError, AdapterMatch, ExecSpec};
use cutline_core::cutline_config::CutlineConfig;
use cutline_core::graph_ir::TestUnit;
use cutline_core::identifiers::RepoRelPath;
use std::collections::{BTreeMap, BTreeSet};

/// Builds `cargo test` commands for a Rust crate with automatic coalescing to protect `ARG_MAX`.
pub fn build_cargo_test_commands(
    workspace: &AdapterMatch,
    selected_tests: &[TestUnit],
    all_workspace_tests: &[TestUnit],
    run_all: bool,
    config: &CutlineConfig,
) -> Result<Vec<ExecSpec>, AdapterError> {
    let crate_name = workspace
        .metadata
        .get("crate_name")
        .cloned()
        .unwrap_or_else(|| workspace.package_id.as_str().to_owned());
    let working_dir = workspace
        .metadata
        .get("cargo_workspace_root")
        .and_then(|s| RepoRelPath::parse(s).ok())
        .unwrap_or_else(RepoRelPath::repo_root_marker);

    if run_all {
        return Ok(vec![ExecSpec {
            adapter_id: "rust".to_owned(),
            package_id: workspace.package_id.clone(),
            working_dir,
            program: "cargo".to_owned(),
            args: vec!["test".to_owned(), "-p".to_owned(), crate_name],
            env: BTreeMap::new(),
            selected_test_count: all_workspace_tests.len(),
            coalesced_to_files: true,
        }]);
    }

    if selected_tests.is_empty() {
        return Ok(Vec::new());
    }

    let filters: Vec<String> = selected_tests
        .iter()
        .map(|t| t.filter_token.clone())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();

    let ratio = if all_workspace_tests.is_empty() {
        1.0
    } else {
        selected_tests.len() as f64 / all_workspace_tests.len() as f64
    };
    let approx_arg_bytes: usize = filters.iter().map(|f| f.len() + 1).sum();

    let should_coalesce = filters.len() > config.coalesce_max_names
        || approx_arg_bytes >= config.max_cli_arg_bytes
        || (all_workspace_tests.len() >= 4 && ratio >= config.coalesce_file_ratio);

    if should_coalesce {
        return Ok(vec![ExecSpec {
            adapter_id: "rust".to_owned(),
            package_id: workspace.package_id.clone(),
            working_dir,
            program: "cargo".to_owned(),
            args: vec!["test".to_owned(), "-p".to_owned(), crate_name],
            env: BTreeMap::new(),
            selected_test_count: selected_tests.len(),
            coalesced_to_files: true,
        }]);
    }

    let mut args = vec![
        "test".to_owned(),
        "-p".to_owned(),
        crate_name,
        "--".to_owned(),
    ];
    args.extend(filters);

    Ok(vec![ExecSpec {
        adapter_id: "rust".to_owned(),
        package_id: workspace.package_id.clone(),
        working_dir,
        program: "cargo".to_owned(),
        args,
        env: BTreeMap::new(),
        selected_test_count: selected_tests.len(),
        coalesced_to_files: false,
    }])
}
