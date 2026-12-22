use cutline_core::adapter_contract::{AdapterError, AdapterMatch, CommandBuildOptions, ExecSpec};
use cutline_core::cutline_config::CutlineConfig;
use cutline_core::graph_ir::TestUnit;
use std::collections::{BTreeMap, BTreeSet};

/// Builds `vitest run` or `jest` commands scoped to affected spec files with `ARG_MAX` protection.
///
/// INVARIANT: Any spec file present in `options.no_coalesce_files` (split boulder file) emits
/// exact `-t "<escaped-regex>"` commands chunked under `config.max_cli_arg_bytes` so sibling
/// shards never duplicate the entire boulder file.
pub fn build_js_test_commands(
    workspace: &AdapterMatch,
    selected_tests: &[TestUnit],
    all_workspace_tests: &[TestUnit],
    options: &CommandBuildOptions,
    config: &CutlineConfig,
) -> Result<Vec<ExecSpec>, AdapterError> {
    let pkg_manager = workspace
        .metadata
        .get("package_manager")
        .map(String::as_str)
        .unwrap_or("pnpm");

    let (program, base_args): (String, Vec<String>) = if workspace.runner == "node-test" {
        ("node".to_owned(), vec!["--test".to_owned()])
    } else {
        let mut args: Vec<String> = match pkg_manager {
            "pnpm" => vec!["exec".to_owned()],
            "yarn" => Vec::new(),
            _ => vec!["exec".to_owned(), "--".to_owned()],
        };
        if workspace.runner == "vitest" {
            args.push("vitest".to_owned());
            args.push("run".to_owned());
            if let Some(cfg) = workspace.metadata.get("runner_config") {
                args.push("--config".to_owned());
                args.push(cfg.clone());
            }
        } else {
            args.push("jest".to_owned());
            if let Some(cfg) = workspace.metadata.get("runner_config") {
                args.push("--config".to_owned());
                args.push(cfg.clone());
            }
        }
        (pkg_manager.to_owned(), args)
    };

    if options.run_all {
        return Ok(vec![ExecSpec {
            adapter_id: "ts".to_owned(),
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

    // Separate split boulder files (requiring exact `-t` per-test filtering) from normal files.
    let mut split_by_file: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut normal_files: BTreeSet<String> = BTreeSet::new();
    let mut normal_test_count = 0usize;

    for t in selected_tests {
        let rel_file = t
            .file
            .as_str()
            .strip_prefix(&ws_prefix)
            .unwrap_or(t.file.as_str())
            .to_owned();
        if options.no_coalesce_files.contains(&t.file) {
            split_by_file
                .entry(rel_file)
                .or_default()
                .push(t.filter_token.clone());
        } else {
            normal_files.insert(rel_file);
            normal_test_count += 1;
        }
    }

    let mut specs: Vec<ExecSpec> = Vec::new();

    if !normal_files.is_empty() {
        let spec_files: Vec<String> = normal_files.into_iter().collect();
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

        if !options.disable_coalescing
            && options.no_coalesce_files.is_empty()
            && (approx_arg_bytes >= config.max_cli_arg_bytes
                || (total_spec_files >= 5 && ratio >= config.coalesce_file_ratio))
        {
            specs.push(ExecSpec {
                adapter_id: "ts".to_owned(),
                package_id: workspace.package_id.clone(),
                working_dir: workspace.workspace_root.clone(),
                program: program.clone(),
                args: base_args.clone(),
                env: BTreeMap::new(),
                selected_test_count: normal_test_count,
                coalesced_to_files: true,
            });
        } else {
            // Chunk file args under `max_cli_arg_bytes` so split shards never escalate to whole-suite.
            for chunk in chunk_strings(&spec_files, config.max_cli_arg_bytes) {
                let mut args = base_args.clone();
                args.extend(chunk);
                specs.push(ExecSpec {
                    adapter_id: "ts".to_owned(),
                    package_id: workspace.package_id.clone(),
                    working_dir: workspace.workspace_root.clone(),
                    program: program.clone(),
                    args,
                    env: BTreeMap::new(),
                    selected_test_count: normal_test_count,
                    coalesced_to_files: true,
                });
            }
        }
    }

    // Emit exact `-t` (Vitest/Jest) or `--test-name-pattern` (node --test) regex commands for each
    // split boulder file, chunked under `max_cli_arg_bytes`.
    for (rel_file, mut tokens) in split_by_file {
        tokens.sort();
        tokens.dedup();
        let escaped: Vec<String> = tokens.iter().map(|t| escape_js_test_pattern(t)).collect();
        let budget = config
            .max_cli_arg_bytes
            .saturating_sub(rel_file.len() + 64)
            .max(256);
        let filter_flag = if workspace.runner == "node-test" {
            "--test-name-pattern"
        } else {
            "-t"
        };
        for chunk in chunk_strings(&escaped, budget) {
            let count = chunk.len();
            let pattern = format!("^({})$", chunk.join("|"));
            let mut args = base_args.clone();
            if workspace.runner == "node-test" {
                args.push(filter_flag.to_owned());
                args.push(pattern);
                args.push(rel_file.clone());
            } else {
                args.push(rel_file.clone());
                args.push(filter_flag.to_owned());
                args.push(pattern);
            }
            specs.push(ExecSpec {
                adapter_id: "ts".to_owned(),
                package_id: workspace.package_id.clone(),
                working_dir: workspace.workspace_root.clone(),
                program: program.clone(),
                args,
                env: BTreeMap::new(),
                selected_test_count: count,
                coalesced_to_files: false,
            });
        }
    }

    Ok(specs)
}

fn chunk_strings(items: &[String], max_bytes: usize) -> Vec<Vec<String>> {
    let mut chunks = Vec::new();
    let mut current = Vec::new();
    let mut current_bytes = 0usize;
    for item in items {
        let add = item.len() + 1;
        if !current.is_empty() && current_bytes + add > max_bytes {
            chunks.push(current);
            current = Vec::new();
            current_bytes = 0;
        }
        current_bytes += add;
        current.push(item.clone());
    }
    if !current.is_empty() {
        chunks.push(current);
    }
    chunks
}

fn escape_js_test_pattern(input: &str) -> String {
    input
        .split(" > ")
        .map(escape_js_regex)
        .collect::<Vec<_>>()
        .join(r"\s+(?:>\s+)?")
}

fn escape_js_regex(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        if matches!(
            ch,
            '.' | '+' | '*' | '?' | '^' | '$' | '(' | ')' | '[' | ']' | '{' | '}' | '|' | '\\'
        ) {
            out.push('\\');
        }
        out.push(ch);
    }
    out
}
