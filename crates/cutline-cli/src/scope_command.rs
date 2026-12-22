use crate::adapter_registry::AdapterRegistry;
use crate::cli_router::ScopeArgs;
use crate::command_executor::execute_specs;
use cutline_core::cutline_config::CutlineConfig;
use cutline_core::exit_codes::{EXIT_FAILURE, EXIT_OK, EXIT_USAGE};
use cutline_core::scope_plan::{ScopePlan, ScopeTarget};
use cutline_scope::{ScopeRequest, analyse_scope};

pub fn run_scope_command(args: &ScopeArgs) -> i32 {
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

    let Some(target) = ScopeTarget::parse(&args.target) else {
        eprintln!(
            "error: invalid --target '{}' (expected 'all', 'build', 'lint', or 'typecheck')",
            args.target
        );
        return EXIT_USAGE;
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

    let env_workflow = std::env::var("GITHUB_WORKFLOW_REF").ok();
    let workflow_file = args.workflow_file.as_deref().or(env_workflow.as_deref());

    let registry = AdapterRegistry::default_builtin();
    let adapters = registry.as_slice();

    let request = ScopeRequest {
        repo_root: &repo_root,
        base_rev: &args.base,
        head_rev: &args.head,
        target,
        cache_path,
        update_cache: args.update_cache || !args.no_cache,
        package_filter: args.package.as_deref(),
        workflow_file,
        config: &config,
        adapters: &adapters,
    };

    let plan = match analyse_scope(&request) {
        Ok(plan) => plan,
        Err(err) => {
            eprintln!("error: cutline scope failed: {err}");
            return EXIT_FAILURE;
        }
    };

    if args.json {
        match serde_json::to_string_pretty(&plan) {
            Ok(json) => println!("{json}"),
            Err(err) => {
                eprintln!("error: failed serialising ScopePlan JSON: {err}");
                return EXIT_FAILURE;
            }
        }
    } else {
        println!(
            "cutline scope | mode={:?} | should_run_ci={} | packages={}/{} ({:.1}% skipped) | files={} changed / {} affected | analysis={}ms",
            plan.mode,
            plan.should_run_ci,
            plan.affected_packages.len(),
            plan.total_packages,
            plan.package_reduction_pct,
            plan.changed_files.len(),
            plan.affected_files.len(),
            plan.analysis_ms
        );
        if !plan.affected_packages.is_empty() {
            let names: Vec<&str> = plan.affected_packages.iter().map(|p| p.as_str()).collect();
            println!("  affected packages: {}", names.join(", "));
        }
        if !plan.fallback_reasons.is_empty() {
            for reason in &plan.fallback_reasons {
                println!("  fallback: {reason:?}");
            }
        }
    }

    if args.summary {
        let md = render_scope_summary(&plan);
        if let Ok(summary_path) = std::env::var("GITHUB_STEP_SUMMARY")
            && !summary_path.trim().is_empty()
        {
            use std::io::Write;
            if let Ok(mut fh) = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(summary_path)
            {
                let _ = writeln!(fh, "{md}");
            }
        } else {
            eprintln!("\n{md}");
        }
    }

    if args.exec {
        if !plan.should_run_ci {
            eprintln!("[cutline scope] 0 affected runtime packages/files — skipping CI checks.");
            return EXIT_OK;
        }
        let mut all_specs = Vec::new();
        all_specs.extend(plan.build_commands.iter().cloned());
        all_specs.extend(plan.typecheck_commands.iter().cloned());
        all_specs.extend(plan.lint_commands.iter().cloned());
        if all_specs.is_empty() {
            eprintln!(
                "[cutline scope] 0 scoped commands emitted for target '{:?}'.",
                target
            );
            return EXIT_OK;
        }
        return match execute_specs(&repo_root, &all_specs) {
            Ok(outcome) => {
                eprintln!(
                    "[cutline scope] checks finished in {}ms (exit {})",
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

fn render_scope_summary(plan: &ScopePlan) -> String {
    format!(
        "### Cutline Scope\n\n| Mode | Run CI | Affected Packages | Package Reduction | Changed / Affected Files | Analysis |\n|---|---|---:|---:|---:|---:|\n| `{:?}` | `{}` | `{}/{}` | `{:.1}%` | `{}/{}` | `{}ms` |\n",
        plan.mode,
        plan.should_run_ci,
        plan.affected_packages.len(),
        plan.total_packages,
        plan.package_reduction_pct,
        plan.changed_files.len(),
        plan.affected_files.len(),
        plan.analysis_ms
    )
}
