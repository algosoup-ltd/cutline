use crate::adapter_registry::AdapterRegistry;
use crate::cli_router::TiaArgs;
use crate::command_executor::execute_specs;
use cutline_core::adapter_contract::CommandBuildOptions;
use cutline_core::cutline_config::CutlineConfig;
use cutline_core::exit_codes::{EXIT_FAILURE, EXIT_OK, EXIT_USAGE};
use cutline_core::selection_plan::SelectionMode;
use cutline_core::step_summary::{render_selection_summary, write_step_summary_if_enabled};
use cutline_tia::{AnalyseRequest, analyse_impact};

pub fn run_tia_command(args: &TiaArgs) -> i32 {
    let repo_root = match args.repo.canonicalize() {
        Ok(p) => p,
        Err(err) => {
            eprintln!(
                "error: invalid repository path '{}': {err}",
                args.repo.display()
            );
            return EXIT_USAGE;
        }
    };

    let config = match CutlineConfig::load_or_default(&repo_root) {
        Ok(cfg) => cfg,
        Err(err) => {
            eprintln!("error: {err}");
            return EXIT_USAGE;
        }
    };

    let cache_path = if args.no_cache {
        None
    } else {
        Some(
            args.cache
                .clone()
                .unwrap_or_else(|| repo_root.join(".cutline").join("graph.bin.zst")),
        )
    };

    let registry = AdapterRegistry::default_builtin();
    let adapters = registry.as_slice();

    let env_workflow = std::env::var("GITHUB_WORKFLOW_REF").ok();
    let workflow_file = args.workflow_file.as_deref().or(env_workflow.as_deref());

    let request = AnalyseRequest {
        repo_root: &repo_root,
        base_rev: &args.base,
        head_rev: &args.head,
        cache_path,
        update_cache: args.update_cache || !args.no_cache,
        package_filter: args.package.as_deref(),
        workflow_file,
        config: &config,
        adapters: &adapters,
    };

    let plan = match analyse_impact(&request) {
        Ok(plan) => plan,
        Err(err) => {
            eprintln!("error: cutline tia failed: {err}");
            return EXIT_FAILURE;
        }
    };

    if args.json {
        match serde_json::to_string_pretty(&plan) {
            Ok(json) => println!("{json}"),
            Err(err) => {
                eprintln!("error: failed serialising SelectionPlan JSON: {err}");
                return EXIT_FAILURE;
            }
        }
    } else {
        println!(
            "cutline tia | mode={:?} | selected={}/{} ({:.1}% reduction, {} skipped) | analysis={}ms",
            plan.mode,
            plan.selected_tests.len(),
            plan.total_discovered_tests,
            plan.reduction_pct,
            plan.skipped_tests,
            plan.analysis_ms
        );
        if !plan.fallback_reasons.is_empty() {
            for reason in &plan.fallback_reasons {
                println!("  fallback: {reason:?}");
            }
        }
        for cmd in &plan.commands {
            println!(
                "  exec ({}/{}): {} {}",
                cmd.adapter_id,
                cmd.package_id,
                cmd.program,
                cmd.args.join(" ")
            );
        }
    }

    if args.summary {
        match write_step_summary_if_enabled(&plan) {
            Ok(true) => {}
            Ok(false) => eprintln!("\n{}", render_selection_summary(&plan)),
            Err(err) => eprintln!("warning: failed writing GITHUB_STEP_SUMMARY: {err}"),
        }
    }

    if args.exec {
        if args.shadow && plan.mode == SelectionMode::Selected {
            eprintln!(
                "[cutline] --shadow active: selection logged ({}/{} tests), running full suite",
                plan.selected_tests.len(),
                plan.total_discovered_tests
            );
            // In shadow mode, ask adapters for full run commands.
            let mut full_specs = Vec::new();
            for adapter in &adapters {
                if adapter.id() == "generic" {
                    continue;
                }
                if let Ok(workspaces) = adapter.detect(&repo_root) {
                    for ws in workspaces {
                        if let Some(filter) = args.package.as_deref()
                            && ws.package_id.as_str() != filter
                            && ws.workspace_root.as_str() != filter
                            && !ws.workspace_root.as_str().starts_with(filter)
                        {
                            continue;
                        }
                        if let Ok(specs) = adapter.build_run_command(
                            &ws,
                            &[],
                            &[],
                            &CommandBuildOptions::full_suite(),
                            &config,
                        ) {
                            full_specs.extend(specs);
                        }
                    }
                }
            }
            return match execute_specs(&repo_root, &full_specs) {
                Ok(outcome) => {
                    eprintln!(
                        "[cutline] shadow run finished in {}ms (exit {})",
                        outcome.duration_ms, outcome.exit_code
                    );
                    outcome.exit_code
                }
                Err(err) => {
                    eprintln!("error: {err}");
                    EXIT_FAILURE
                }
            };
        }

        if plan.commands.is_empty() {
            eprintln!("[cutline] 0 affected tests — skipping test runner execution.");
            return EXIT_OK;
        }
        return match execute_specs(&repo_root, &plan.commands) {
            Ok(outcome) => {
                eprintln!(
                    "[cutline] runner finished in {}ms (exit {})",
                    outcome.duration_ms, outcome.exit_code
                );
                outcome.exit_code
            }
            Err(err) => {
                eprintln!("error: {err}");
                EXIT_FAILURE
            }
        };
    }

    EXIT_OK
}
