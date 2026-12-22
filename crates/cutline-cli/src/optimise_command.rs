use crate::adapter_registry::AdapterRegistry;
use crate::cli_router::{OptimiseArgs, OptimiseCalibrateArgs, OptimiseSubcommand};
use crate::command_executor::execute_specs;
use cutline_core::adapter_contract::CommandBuildOptions;
use cutline_core::cutline_config::CutlineConfig;
use cutline_core::exit_codes::{EXIT_FAILURE, EXIT_OK, EXIT_USAGE};
use cutline_core::optimise_plan::{ModuleId, OptimiseGoal, PrOptimisePlan};
use cutline_core::scope_plan::ScopeTarget;
use cutline_optimise::{CalibrateRequest, PrOptimiseRequest, calibrate_repo, plan_pr_optimise};
use cutline_shard::render_gha_matrix_json;
use cutline_tia::git_diff_reader::GitDiffReader;
use std::str::FromStr;

pub fn run_optimise_command(args: &OptimiseArgs) -> i32 {
    if let Some(OptimiseSubcommand::Calibrate(cal)) = &args.subcommand {
        return run_calibrate_command(cal);
    }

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

    let goal = match &args.goal {
        Some(raw) => match OptimiseGoal::from_str(raw) {
            Ok(g) => g,
            Err(err) => {
                eprintln!("error: {err}");
                return EXIT_USAGE;
            }
        },
        None => config.optimise.goal,
    };

    let Some(scope_target) = ScopeTarget::parse(&args.scope_target) else {
        eprintln!(
            "error: invalid --scope-target '{}' (expected 'all', 'build', 'lint', or 'typecheck')",
            args.scope_target
        );
        return EXIT_USAGE;
    };

    let base_rev = match &args.base {
        Some(b) => b.clone(),
        None => "HEAD~1".to_owned(),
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

    let plan = match plan_pr_optimise(&PrOptimiseRequest {
        repo_root: &repo_root,
        base_rev: &base_rev,
        head_rev: &args.head,
        goal,
        scope_target,
        cache_path,
        update_cache: args.update_cache || !args.no_cache,
        timings_path: args.timings.clone(),
        package_filter: args.package.as_deref(),
        workflow_file,
        target_seconds: args.target_seconds,
        min_shards: args.min_shards,
        max_shards: args.max_shards,
        boot_seconds: args.boot_seconds,
        profile_override: None,
        config: &config,
        adapters: &adapters,
    }) {
        Ok(p) => p,
        Err(err) => {
            eprintln!("error: cutline optimise failed: {err}");
            return EXIT_FAILURE;
        }
    };

    if let Some(ref out_path) = args.plan_out {
        if let Some(parent) = out_path.parent()
            && !parent.as_os_str().is_empty()
        {
            let _ = std::fs::create_dir_all(parent);
        }
        match serde_json::to_string_pretty(&plan) {
            Ok(json) => {
                if let Err(err) = std::fs::write(out_path, format!("{json}\n")) {
                    eprintln!("error: failed writing '{}': {err}", out_path.display());
                    return EXIT_FAILURE;
                }
            }
            Err(err) => {
                eprintln!("error: failed serialising PrOptimisePlan JSON: {err}");
                return EXIT_FAILURE;
            }
        }
    }

    if args.json {
        match serde_json::to_string_pretty(&plan) {
            Ok(json) => println!("{json}"),
            Err(err) => {
                eprintln!("error: failed serialising PrOptimisePlan JSON: {err}");
                return EXIT_FAILURE;
            }
        }
    } else if args.matrix {
        if let Some(ref sp) = plan.shard_plan {
            match render_gha_matrix_json(sp) {
                Ok(json) => println!("{json}"),
                Err(err) => {
                    eprintln!("error: failed rendering matrix JSON: {err}");
                    return EXIT_FAILURE;
                }
            }
        } else {
            println!("{{\"include\":[{{\"shard\":1,\"total\":1}}]}}");
        }
    } else {
        let active: Vec<&str> = plan.active_modules.iter().map(|m| m.as_str()).collect();
        println!(
            "cutline optimise | goal={} | should_run_ci={} | active=[{}] | analysis={}ms | decision={}ms",
            plan.goal.as_str(),
            plan.should_run_ci,
            active.join(", "),
            plan.analysis_ms,
            plan.decision_ms
        );
        println!("  plan: {}", plan.decision_summary);
        for d in &plan.decisions {
            let state = if d.enabled { "ON " } else { "OFF" };
            println!("  [{state}] {:6} — {}", d.module.as_str(), d.reason);
        }
    }

    if args.summary {
        let md = render_optimise_summary(&plan);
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
        // Safety gate: never execute working-tree code if `--head` points to a different commit.
        if let Ok(checked_out_head) = GitDiffReader::resolve_commit(&repo_root, "HEAD")
            && checked_out_head != plan.head_rev
        {
            eprintln!(
                "error: --exec refuses to run working-tree checkout ({checked_out_head}) because --head resolved to {}",
                plan.head_rev
            );
            return EXIT_USAGE;
        }

        if !plan.should_run_ci {
            eprintln!("[cutline optimise] non-runtime PR — skipping CI builds and tests.");
            return EXIT_OK;
        }
        let mut specs = Vec::new();
        if let Some(ref sp) = plan.scope_plan {
            specs.extend(sp.build_commands.iter().cloned());
            specs.extend(sp.typecheck_commands.iter().cloned());
            specs.extend(sp.lint_commands.iter().cloned());
        }

        // If a multi-shard plan is active, dispatch the requested `--shard-index` cleanly
        // (or reject missing/out-of-range index rather than silently duplicating all tests).
        if let Some(ref shard_plan) = plan.shard_plan
            && shard_plan.chosen_shards > 1
        {
            let Some(idx) = args.shard_index else {
                eprintln!(
                    "error: plan activated {} shards; pass --shard-index 1..={} when running with --exec",
                    shard_plan.chosen_shards, shard_plan.chosen_shards
                );
                return EXIT_USAGE;
            };
            let Some(shard) = shard_plan.shards.iter().find(|s| s.index == idx) else {
                eprintln!(
                    "error: --shard-index {idx} out of range (plan has {} shards)",
                    shard_plan.chosen_shards
                );
                return EXIT_USAGE;
            };
            let build_opts =
                CommandBuildOptions::for_shard(shard_plan.split_boulder_files.clone(), true);
            for adapter in &adapters {
                if adapter.id() == "generic" {
                    continue;
                }
                if let Ok(workspaces) = adapter.detect(&repo_root) {
                    for ws in &workspaces {
                        let ws_tests: Vec<_> = shard
                            .tests
                            .iter()
                            .filter(|t| t.adapter == ws.adapter_id && t.package == ws.package_id)
                            .cloned()
                            .collect();
                        if ws_tests.is_empty() {
                            continue;
                        }
                        if let Ok(built) = adapter.build_run_command(
                            ws,
                            &ws_tests,
                            &ws_tests,
                            &build_opts,
                            &config,
                        ) {
                            specs.extend(built);
                        }
                    }
                }
            }
        } else if plan.active_modules.contains(&ModuleId::Tia)
            && let Some(ref tp) = plan.selection_plan
        {
            specs.extend(tp.commands.iter().cloned());
        } else {
            // Run full workspace tests when TIA is off or in safe goal.
            for adapter in &adapters {
                if adapter.id() == "generic" {
                    continue;
                }
                if let Ok(workspaces) = adapter.detect(&repo_root) {
                    for ws in &workspaces {
                        if let Ok(built) = adapter.build_run_command(
                            ws,
                            &[],
                            &[],
                            &CommandBuildOptions::full_suite(),
                            &config,
                        ) {
                            specs.extend(built);
                        }
                    }
                }
            }
        }

        if specs.is_empty() {
            return EXIT_OK;
        }
        return match execute_specs(&repo_root, &specs) {
            Ok(outcome) => {
                eprintln!(
                    "[cutline optimise] finished in {}ms (exit {})",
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

fn run_calibrate_command(args: &OptimiseCalibrateArgs) -> i32 {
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

    let goal = match OptimiseGoal::from_str(&args.goal) {
        Ok(g) => g,
        Err(err) => {
            eprintln!("error: {err}");
            return EXIT_USAGE;
        }
    };

    let registry = AdapterRegistry::default_builtin();
    let adapters = registry.as_slice();

    let report = match calibrate_repo(&CalibrateRequest {
        repo_root: &repo_root,
        goal,
        latest_commits: args.latest,
        probe_count: args.probe,
        from_github: args.from_github,
        apply_config: args.apply,
        package_filter: args.package.as_deref(),
        cache_path: args.cache.clone(),
        config: &config,
        adapters: &adapters,
    }) {
        Ok(r) => r,
        Err(err) => {
            eprintln!("error: cutline optimise calibrate failed: {err}");
            return EXIT_FAILURE;
        }
    };

    if args.json {
        match serde_json::to_string_pretty(&report) {
            Ok(json) => println!("{json}"),
            Err(err) => {
                eprintln!("error: failed serialising CalibrationReport JSON: {err}");
                return EXIT_FAILURE;
            }
        }
    } else {
        let allowed = report
            .profile
            .allowed_modules
            .get(&goal)
            .map(|mods| {
                mods.iter()
                    .map(|m| m.as_str())
                    .collect::<Vec<_>>()
                    .join(" + ")
            })
            .unwrap_or_default();
        println!(
            "cutline optimise calibrate | goal={} | commits={} | allowed=[{}]",
            goal.as_str(),
            report.commits_analysed,
            allowed
        );
        println!("  TIA trust:        {:?}", report.profile.tia_trust);
        println!(
            "  Static summary:   avg test skip {:.1}% | avg package skip {:.1}% | fallback rate {:.1}% | docs-skippable {:.1}%",
            report.avg_tia_skip_pct,
            report.avg_scope_package_skip_pct,
            report.fallback_rate_pct,
            report.profile.skippable_pr_rate_pct
        );
        if let Some(ref probe) = report.fault_probe {
            println!(
                "  Fault probe:      caught {}/{} real injected failures (attempted {})",
                probe.caught, probe.effective_probes, probe.attempted
            );
        }
        if let Some(ref gh) = report.github_history {
            println!("  GitHub history:   {}", gh.note);
        }
        println!("  Saved profile ->  .cutline/profile.json");
        if let Some(ref applied) = report.applied_config_path {
            println!("  Updated config -> {applied}");
        }
    }

    EXIT_OK
}

fn render_optimise_summary(plan: &PrOptimisePlan) -> String {
    let active: Vec<&str> = plan.active_modules.iter().map(|m| m.as_str()).collect();
    let mut out = format!(
        "### Cutline Optimise (`{}`)\n\n- **Decision:** {}\n- **Active modules:** `{}` (decision overhead `{}ms`, analysis `{}ms`)\n\n| Module | State | Reason |\n|---|---|---|\n",
        plan.goal.as_str(),
        plan.decision_summary,
        if active.is_empty() {
            "none".to_owned()
        } else {
            active.join(" + ")
        },
        plan.decision_ms,
        plan.analysis_ms
    );
    for d in &plan.decisions {
        out.push_str(&format!(
            "| `{}` | `{}` | {} |\n",
            d.module.as_str(),
            if d.enabled { "active" } else { "off" },
            d.reason
        ));
    }
    out
}
