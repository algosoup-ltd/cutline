use crate::adapter_registry::AdapterRegistry;
use crate::cli_router::{ShardArgs, TimingsAction, TimingsArgs, TimingsIngestArgs};
use crate::command_executor::execute_specs;
use cutline_core::adapter_contract::{
    AdapterMatch, CommandBuildOptions, ExecSpec, LanguageAdapter,
};
use cutline_core::cutline_config::CutlineConfig;
use cutline_core::exit_codes::{EXIT_FAILURE, EXIT_OK, EXIT_USAGE};
use cutline_core::graph_ir::TestUnit;
use cutline_core::identifiers::RepoRelPath;
use cutline_core::selection_plan::{SelectionMode, SelectionPlan};
use cutline_core::step_summary::{render_shard_summary, write_shard_summary_if_enabled};
use cutline_core::timing_report::{parse_ctrf_json, parse_go_test_json, parse_junit_xml};
use cutline_shard::{
    ShardPackOptions, ShardSizing, TimingLoadOutcome, TimingStore, pack_shards_with_options,
    render_gha_matrix_json,
};
use ignore::WalkBuilder;
use std::fs;
use std::io::{self, Read};
use std::path::Path;

pub fn run_shard_command(args: &ShardArgs) -> i32 {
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

    let sizing = match parse_shard_sizing(args) {
        Ok(s) => s,
        Err(msg) => {
            eprintln!("error: {msg}");
            return EXIT_USAGE;
        }
    };

    let registry = AdapterRegistry::default_builtin();
    let adapters = registry.as_slice();
    let workspaces =
        match detect_filtered_workspaces(&repo_root, &adapters, args.package.as_deref()) {
            Ok(ws) => ws,
            Err(msg) => {
                eprintln!("error: {msg}");
                return EXIT_FAILURE;
            }
        };

    let (tests_to_pack, all_workspace_tests, passthrough_fallback_cmds) = match &args.from_plan {
        Some(plan_src) => match read_selection_plan(plan_src) {
            Ok(plan) => {
                // Fail-closed preservation: if TIA fell back globally without enumerating tests
                // (e.g. shallow clone), carry its full-suite commands onto Shard 1 instead of
                // silently exiting 0 with 0 tests!
                if plan.mode == SelectionMode::FullFallback
                    && plan.selected_tests.is_empty()
                    && !plan.commands.is_empty()
                {
                    (Vec::new(), Vec::new(), Some(plan.commands))
                } else {
                    let selected = plan.selected_tests.clone();
                    (selected.clone(), selected, None)
                }
            }
            Err(msg) => {
                eprintln!("error: {msg}");
                return EXIT_USAGE;
            }
        },
        None => {
            let discovered = discover_all_tests(&repo_root, &adapters, &workspaces);
            (discovered.clone(), discovered, None)
        }
    };

    let store_path = args
        .timings
        .clone()
        .unwrap_or_else(|| repo_root.join(".cutline").join("timings.bin.zst"));
    let store = match TimingStore::load(&store_path) {
        TimingLoadOutcome::Loaded(s) => s,
        TimingLoadOutcome::Missing => TimingStore::new(),
        TimingLoadOutcome::Invalidated { reason } => {
            eprintln!(
                "warning: timing cache invalidated ({reason}); falling back to cold estimates"
            );
            TimingStore::new()
        }
    };

    let pack_opts = ShardPackOptions {
        boot_overhead_ms: args
            .boot_seconds
            .unwrap_or(config.shard_boot_seconds)
            .saturating_mul(1000),
        boulder_ratio: args.boulder_ratio.unwrap_or(config.shard_boulder_ratio),
        min_marginal_gain_pct: args
            .min_marginal_gain_pct
            .unwrap_or(config.shard_min_marginal_gain_pct),
    };
    let mut plan = pack_shards_with_options(&tests_to_pack, &store, sizing, pack_opts);
    if let Some(fallback_cmds) = passthrough_fallback_cmds {
        if let Some(first_shard) = plan.shards.first_mut() {
            first_shard.commands = fallback_cmds;
        }
    } else {
        let build_opts = CommandBuildOptions::for_shard(
            plan.split_boulder_files.clone(),
            plan.chosen_shards > 1,
        );

        // Populate per-shard runner commands via owning adapters.
        for shard in &mut plan.shards {
            match build_shard_commands(
                &adapters,
                &workspaces,
                &shard.tests,
                &all_workspace_tests,
                &build_opts,
                &config,
            ) {
                Ok(cmds) => shard.commands = cmds,
                Err(msg) => {
                    eprintln!("error: {msg}");
                    return EXIT_FAILURE;
                }
            }
        }
    }

    if args.matrix {
        match render_gha_matrix_json(&plan) {
            Ok(json) => println!("{json}"),
            Err(err) => {
                eprintln!("error: failed rendering matrix JSON: {err}");
                return EXIT_FAILURE;
            }
        }
    } else if args.json {
        match serde_json::to_string_pretty(&plan) {
            Ok(json) => println!("{json}"),
            Err(err) => {
                eprintln!("error: failed serialising ShardPlan JSON: {err}");
                return EXIT_FAILURE;
            }
        }
    } else {
        println!(
            "cutline shard | shards={} (requested {}) | tests={} | max={:.1}s median={:.1}s skew={:.2}x | naive_max={:.1}s",
            plan.chosen_shards,
            plan.requested_shards,
            plan.total_tests,
            plan.metrics.max_shard_ms as f64 / 1000.0,
            plan.metrics.median_shard_ms as f64 / 1000.0,
            plan.metrics.skew_ratio,
            plan.metrics.naive_max_shard_ms as f64 / 1000.0
        );
    }

    if args.summary {
        match write_shard_summary_if_enabled(&plan) {
            Ok(true) => {}
            Ok(false) => eprintln!("\n{}", render_shard_summary(&plan)),
            Err(err) => eprintln!("warning: failed writing GITHUB_STEP_SUMMARY: {err}"),
        }
    }

    if args.exec {
        let target_index = match args.index {
            Some(idx) => idx,
            None if plan.chosen_shards == 1 => 1,
            None => {
                eprintln!("error: --exec with multiple shards requires --index <1..=N>");
                return EXIT_USAGE;
            }
        };
        let Some(shard) = plan.shards.iter().find(|s| s.index == target_index) else {
            eprintln!(
                "error: shard index {target_index} out of range (1..={})",
                plan.chosen_shards
            );
            return EXIT_USAGE;
        };
        if shard.commands.is_empty() {
            eprintln!("[cutline shard] shard {target_index} has 0 tests — skipping execution.");
            return EXIT_OK;
        }
        return match execute_specs(&repo_root, &shard.commands) {
            Ok(outcome) => {
                eprintln!(
                    "[cutline shard] shard {target_index}/{} finished in {}ms (exit {})",
                    plan.chosen_shards, outcome.duration_ms, outcome.exit_code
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

pub fn run_timings_command(args: &TimingsArgs) -> i32 {
    match &args.action {
        TimingsAction::Ingest(ingest) => run_timings_ingest(ingest),
    }
}

fn run_timings_ingest(args: &TimingsIngestArgs) -> i32 {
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
    let store_path = args
        .store
        .clone()
        .unwrap_or_else(|| repo_root.join(".cutline").join("timings.bin.zst"));

    let mut store = match TimingStore::load(&store_path) {
        TimingLoadOutcome::Loaded(s) => s,
        TimingLoadOutcome::Missing | TimingLoadOutcome::Invalidated { .. } => TimingStore::new(),
    };

    let mut total_ingested = 0usize;
    for path in &args.junit {
        let Ok(raw) = fs::read_to_string(path) else {
            eprintln!("error: cannot read JUnit report '{}'", path.display());
            return EXIT_FAILURE;
        };
        match parse_junit_xml(&raw) {
            Ok(recs) => {
                total_ingested += recs.len();
                store.ingest(&recs);
            }
            Err(err) => {
                eprintln!("error: {err}");
                return EXIT_FAILURE;
            }
        }
    }
    for path in &args.ctrf {
        let Ok(raw) = fs::read_to_string(path) else {
            eprintln!("error: cannot read CTRF report '{}'", path.display());
            return EXIT_FAILURE;
        };
        match parse_ctrf_json(&raw) {
            Ok(recs) => {
                total_ingested += recs.len();
                store.ingest(&recs);
            }
            Err(err) => {
                eprintln!("error: {err}");
                return EXIT_FAILURE;
            }
        }
    }
    for path in &args.go_json {
        let Ok(raw) = fs::read_to_string(path) else {
            eprintln!("error: cannot read Go JSON report '{}'", path.display());
            return EXIT_FAILURE;
        };
        match parse_go_test_json(&raw) {
            Ok(recs) => {
                total_ingested += recs.len();
                store.ingest(&recs);
            }
            Err(err) => {
                eprintln!("error: {err}");
                return EXIT_FAILURE;
            }
        }
    }

    match store.save(&store_path) {
        Ok(bytes) => {
            println!(
                "cutline timings ingest | records={total_ingested} | entries={} | store={} ({bytes} bytes)",
                store.entries.len(),
                store_path.display()
            );
            EXIT_OK
        }
        Err(err) => {
            eprintln!("error: {err}");
            EXIT_FAILURE
        }
    }
}

fn parse_shard_sizing(args: &ShardArgs) -> Result<ShardSizing, String> {
    if args.shards.eq_ignore_ascii_case("auto") {
        Ok(ShardSizing::Auto {
            target_seconds: args.target_seconds,
            min_shards: args.min_shards,
            max_shards: args.max_shards,
        })
    } else {
        let n: usize = args.shards.parse().map_err(|_| {
            format!(
                "invalid --shards value '{}' (expected integer or 'auto')",
                args.shards
            )
        })?;
        if n == 0 {
            return Err("--shards must be >= 1".to_owned());
        }
        Ok(ShardSizing::Fixed(n))
    }
}

fn read_selection_plan(source: &str) -> Result<SelectionPlan, String> {
    let raw = if source == "-" {
        let mut buf = String::new();
        io::stdin()
            .read_to_string(&mut buf)
            .map_err(|e| format!("failed reading SelectionPlan from stdin: {e}"))?;
        buf
    } else {
        fs::read_to_string(source)
            .map_err(|e| format!("failed reading SelectionPlan '{source}': {e}"))?
    };
    serde_json::from_str(&raw).map_err(|e| format!("invalid SelectionPlan JSON: {e}"))
}

fn detect_filtered_workspaces(
    repo_root: &Path,
    adapters: &[&dyn LanguageAdapter],
    package_filter: Option<&str>,
) -> Result<Vec<AdapterMatch>, String> {
    let mut workspaces = Vec::new();
    for adapter in adapters {
        if adapter.id() == "generic" {
            continue;
        }
        let mut found = adapter
            .detect(repo_root)
            .map_err(|e| format!("adapter '{}' detect failed: {e}", adapter.id()))?;
        if let Some(filter) = package_filter {
            found.retain(|m| {
                m.package_id.as_str() == filter
                    || m.workspace_root.as_str() == filter
                    || m.workspace_root.as_str().starts_with(filter)
            });
        }
        workspaces.extend(found);
    }
    Ok(workspaces)
}

fn discover_all_tests(
    repo_root: &Path,
    adapters: &[&dyn LanguageAdapter],
    workspaces: &[AdapterMatch],
) -> Vec<TestUnit> {
    let mut tests = Vec::new();
    let walker = WalkBuilder::new(repo_root)
        .hidden(false)
        .git_ignore(true)
        .build();
    for entry in walker.flatten() {
        if !entry.file_type().is_some_and(|ft| ft.is_file()) {
            continue;
        }
        let Ok(rel) = entry.path().strip_prefix(repo_root) else {
            continue;
        };
        let Ok(repo_rel) = RepoRelPath::parse(rel.to_string_lossy().replace('\\', "/")) else {
            continue;
        };
        for ws in workspaces {
            let inside = ws.workspace_root.is_root_marker()
                || repo_rel.as_str() == ws.workspace_root.as_str()
                || repo_rel
                    .as_str()
                    .starts_with(&format!("{}/", ws.workspace_root.as_str()));
            if !inside {
                continue;
            }
            let Some(&adapter) = adapters.iter().find(|a| a.id() == ws.adapter_id) else {
                continue;
            };
            if !adapter.owns_file(&repo_rel) {
                continue;
            }
            if let Ok(bytes) = fs::read(entry.path())
                && let Ok(frag) = adapter.extract_fragment(repo_root, ws, &repo_rel, &bytes)
            {
                tests.extend(frag.tests);
            }
            break;
        }
    }
    tests.sort();
    tests.dedup();
    tests
}

fn build_shard_commands(
    adapters: &[&dyn LanguageAdapter],
    workspaces: &[AdapterMatch],
    shard_tests: &[TestUnit],
    all_tests: &[TestUnit],
    options: &CommandBuildOptions,
    config: &CutlineConfig,
) -> Result<Vec<ExecSpec>, String> {
    let mut commands = Vec::new();
    for ws in workspaces {
        let Some(&adapter) = adapters.iter().find(|a| a.id() == ws.adapter_id) else {
            continue;
        };
        let ws_shard: Vec<TestUnit> = shard_tests
            .iter()
            .filter(|t| t.adapter == ws.adapter_id && t.package == ws.package_id)
            .cloned()
            .collect();
        if ws_shard.is_empty() {
            continue;
        }
        let ws_all: Vec<TestUnit> = all_tests
            .iter()
            .filter(|t| t.adapter == ws.adapter_id && t.package == ws.package_id)
            .cloned()
            .collect();
        let specs = adapter
            .build_run_command(ws, &ws_shard, &ws_all, options, config)
            .map_err(|e| format!("failed building shard command for {}: {e}", ws.package_id))?;
        commands.extend(specs);
    }
    Ok(commands)
}
