use cutline_core::adapter_contract::{AdapterError, AdapterMatch, CommandBuildOptions, ExecSpec};
use cutline_core::cutline_config::CutlineConfig;
use cutline_core::graph_ir::TestUnit;
use cutline_core::identifiers::RepoRelPath;
use std::collections::{BTreeMap, BTreeSet};

/// Builds `cargo test` commands for a Rust crate with automatic coalescing and exact per-test
/// chunking whenever `options.no_coalesce_files` contains any split boulder file.
pub fn build_cargo_test_commands(
    workspace: &AdapterMatch,
    selected_tests: &[TestUnit],
    all_workspace_tests: &[TestUnit],
    options: &CommandBuildOptions,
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

    if options.run_all {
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

    let mut test_targets: Vec<String> = Vec::new();
    let mut filters_set: BTreeSet<String> = BTreeSet::new();
    for t in selected_tests {
        if let Some(stem) = t.filter_token.strip_prefix("__test_target__:") {
            test_targets.push(stem.to_owned());
        } else {
            filters_set.insert(t.filter_token.clone());
        }
    }
    test_targets.sort();
    test_targets.dedup();
    let filters: Vec<String> = filters_set.into_iter().collect();

    let is_locked_exact = options.disable_coalescing
        || selected_tests
            .iter()
            .any(|t| options.no_coalesce_files.contains(&t.file));

    let ratio = if all_workspace_tests.is_empty() {
        1.0
    } else {
        selected_tests.len() as f64 / all_workspace_tests.len() as f64
    };
    let approx_arg_bytes: usize = filters.iter().map(|f| f.len() + 1).sum();

    let should_coalesce = !is_locked_exact
        && (filters.len() > config.coalesce_max_names
            || approx_arg_bytes >= config.max_cli_arg_bytes
            || (all_workspace_tests.len() >= 4 && ratio >= config.coalesce_file_ratio));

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

    // Emit dedicated `--test <stem>` commands for compile-only / macro integration test targets.
    let mut specs = Vec::new();
    for stem in test_targets {
        specs.push(ExecSpec {
            adapter_id: "rust".to_owned(),
            package_id: workspace.package_id.clone(),
            working_dir: working_dir.clone(),
            program: "cargo".to_owned(),
            args: vec![
                "test".to_owned(),
                "-p".to_owned(),
                crate_name.clone(),
                "--test".to_owned(),
                stem,
            ],
            env: BTreeMap::new(),
            selected_test_count: 1,
            coalesced_to_files: true,
        });
    }

    // Chunk filters under `max_cli_arg_bytes` so exact boulder splits never overflow ARG_MAX.
    let mut current = Vec::new();
    let mut bytes = 0usize;
    let budget = config.max_cli_arg_bytes.saturating_sub(64).max(256);
    for filter in filters {
        let add = filter.len() + 1;
        if !current.is_empty() && bytes + add > budget {
            let count = current.len();
            let mut args = vec![
                "test".to_owned(),
                "-p".to_owned(),
                crate_name.clone(),
                "--".to_owned(),
            ];
            args.extend(current);
            specs.push(ExecSpec {
                adapter_id: "rust".to_owned(),
                package_id: workspace.package_id.clone(),
                working_dir: working_dir.clone(),
                program: "cargo".to_owned(),
                args,
                env: BTreeMap::new(),
                selected_test_count: count,
                coalesced_to_files: false,
            });
            current = Vec::new();
            bytes = 0;
        }
        bytes += add;
        current.push(filter);
    }
    if !current.is_empty() {
        let count = current.len();
        let mut args = vec![
            "test".to_owned(),
            "-p".to_owned(),
            crate_name,
            "--".to_owned(),
        ];
        args.extend(current);
        specs.push(ExecSpec {
            adapter_id: "rust".to_owned(),
            package_id: workspace.package_id.clone(),
            working_dir,
            program: "cargo".to_owned(),
            args,
            env: BTreeMap::new(),
            selected_test_count: count,
            coalesced_to_files: false,
        });
    }

    Ok(specs)
}
