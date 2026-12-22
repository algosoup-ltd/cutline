use crate::adapter_registry::AdapterRegistry;
use crate::cli_router::MatrixArgs;
use cutline_core::cutline_config::CutlineConfig;
use cutline_core::exit_codes::{EXIT_FAILURE, EXIT_OK, EXIT_USAGE};
use cutline_core::matrix_report::{MatrixMode, render_matrix_markdown};
use cutline_core::optimise_plan::OptimiseGoal;
use cutline_matrix::{
    MatrixModule, MatrixRequest, MatrixTarget, MatrixTargetSpec, ModuleCombo, PrSpec, run_matrix,
};
use cutline_shard::{ShardPackOptions, ShardSizing};
use serde::Deserialize;
use std::collections::BTreeSet;
use std::fs;
use std::path::Path;
use std::process::Command;
use std::str::FromStr;

#[derive(Debug, Deserialize)]
struct CommitEntryJson {
    base: String,
    head: String,
    #[serde(default)]
    label: Option<String>,
}

pub fn run_matrix_command(args: &MatrixArgs) -> i32 {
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

    let mode = match args.mode.to_ascii_lowercase().as_str() {
        "replay" => MatrixMode::Replay,
        "exec" => MatrixMode::Exec,
        other => {
            eprintln!("error: invalid --mode '{other}' (expected 'replay' or 'exec')");
            return EXIT_USAGE;
        }
    };

    let mut modules = Vec::new();
    for raw in args.modules.split(',') {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        match MatrixModule::parse(trimmed) {
            Ok(m) => modules.push(m),
            Err(err) => {
                eprintln!("error: {err}");
                return EXIT_USAGE;
            }
        }
    }
    if modules.is_empty() {
        eprintln!("error: --modules must specify at least one module (e.g. 'tia,shard')");
        return EXIT_USAGE;
    }

    let prs = match resolve_pr_specs(&repo_root, args) {
        Ok(list) => list,
        Err(msg) => {
            eprintln!("error: {msg}");
            return EXIT_USAGE;
        }
    };

    let shard_sizing = if args.shards.eq_ignore_ascii_case("auto") {
        ShardSizing::Auto {
            target_seconds: args.target_seconds,
            min_shards: args.min_shards,
            max_shards: args.max_shards,
        }
    } else {
        match args.shards.parse::<usize>() {
            Ok(n) if n >= 1 => ShardSizing::Fixed(n),
            _ => {
                eprintln!(
                    "error: invalid --shards '{}' (expected integer >= 1 or 'auto')",
                    args.shards
                );
                return EXIT_USAGE;
            }
        }
    };

    let shard_options = ShardPackOptions {
        boot_overhead_ms: args
            .boot_seconds
            .unwrap_or(config.shard_boot_seconds)
            .saturating_mul(1000),
        boulder_ratio: args.boulder_ratio.unwrap_or(config.shard_boulder_ratio),
        min_marginal_gain_pct: config.shard_min_marginal_gain_pct,
    };

    let repo_id = args.repo_id.clone().unwrap_or_else(|| {
        repo_root
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("repo")
            .to_owned()
    });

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

    let target_spec = match resolve_target_spec(args, mode) {
        Ok(spec) => spec,
        Err(msg) => {
            eprintln!("error: {msg}");
            return EXIT_USAGE;
        }
    };

    let report = match run_matrix(&MatrixRequest {
        repo_root: &repo_root,
        repo_id,
        prs,
        modules,
        target_spec,
        mode,
        package_filter: args.package.as_deref(),
        cache_path,
        timings_path: args.timings.clone(),
        checkpoint_path: args.checkpoint_file.clone(),
        stream_events: args.stream_events,
        shard_sizing,
        shard_options,
        max_runs: args.max_runs,
        config: &config,
        adapters: &adapters,
    }) {
        Ok(r) => r,
        Err(err) => {
            eprintln!("error: cutline matrix failed: {err}");
            return EXIT_FAILURE;
        }
    };

    if let Some(ref out_path) = args.output {
        if let Some(parent) = out_path.parent()
            && !parent.as_os_str().is_empty()
        {
            let _ = fs::create_dir_all(parent);
        }
        match serde_json::to_string_pretty(&report) {
            Ok(json) => {
                if let Err(err) = fs::write(out_path, json) {
                    eprintln!("error: failed writing '{}': {err}", out_path.display());
                    return EXIT_FAILURE;
                }
            }
            Err(err) => {
                eprintln!("error: failed serialising MatrixReport: {err}");
                return EXIT_FAILURE;
            }
        }
    }

    if args.json {
        match serde_json::to_string_pretty(&report) {
            Ok(json) => println!("{json}"),
            Err(err) => {
                eprintln!("error: failed serialising MatrixReport JSON: {err}");
                return EXIT_FAILURE;
            }
        }
    } else {
        println!("{}", render_matrix_markdown(&report));
    }

    if args.summary
        && let Ok(summary_path) = std::env::var("GITHUB_STEP_SUMMARY")
        && !summary_path.trim().is_empty()
    {
        use std::io::Write;
        if let Ok(mut f) = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(summary_path)
        {
            let _ = f.write_all(render_matrix_markdown(&report).as_bytes());
        }
    }

    EXIT_OK
}

fn resolve_pr_specs(repo_root: &Path, args: &MatrixArgs) -> Result<Vec<PrSpec>, String> {
    let mut specs = Vec::new();

    for raw in &args.pr {
        let Some((base, head)) = raw.split_once("..") else {
            return Err(format!("invalid --pr '{raw}' (expected '<base>..<head>')"));
        };
        let base_s = base.trim();
        let head_s = head.trim();
        if base_s.is_empty() || head_s.is_empty() {
            return Err(format!("invalid --pr '{raw}' (empty base or head)"));
        }
        specs.push(PrSpec {
            base_rev: base_s.to_owned(),
            head_rev: head_s.to_owned(),
            label: raw.clone(),
        });
    }

    if let Some(ref commits_path) = args.commits_file {
        let raw = fs::read_to_string(commits_path).map_err(|e| {
            format!(
                "failed reading --commits-file '{}': {e}",
                commits_path.display()
            )
        })?;
        let entries: Vec<CommitEntryJson> = serde_json::from_str(&raw)
            .map_err(|e| format!("invalid commits JSON '{}': {e}", commits_path.display()))?;
        for entry in entries {
            let label = entry
                .label
                .unwrap_or_else(|| format!("{}..{}", entry.base, entry.head));
            specs.push(PrSpec {
                base_rev: entry.base,
                head_rev: entry.head,
                label,
            });
        }
    }

    if specs.is_empty()
        && let Some(limit) = args.latest
    {
        let out = Command::new("git")
            .arg("-C")
            .arg(repo_root)
            .args([
                "log",
                "--no-merges",
                &format!("-n{}", limit + 10),
                "--format=%P|%H|%s",
            ])
            .output()
            .map_err(|e| format!("failed running git log: {e}"))?;
        if !out.status.success() {
            return Err(format!(
                "git log failed: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            ));
        }
        for line in String::from_utf8_lossy(&out.stdout).lines() {
            let mut parts = line.splitn(3, '|');
            let (Some(parents), Some(head), Some(subj)) =
                (parts.next(), parts.next(), parts.next())
            else {
                continue;
            };
            let Some(parent) = parents.split_whitespace().next() else {
                continue;
            };
            specs.push(PrSpec {
                base_rev: parent.to_owned(),
                head_rev: head.to_owned(),
                label: subj.trim().to_owned(),
            });
            if specs.len() >= limit {
                break;
            }
        }
    }

    if specs.is_empty() {
        return Err(
            "no commits specified: pass --pr <base>..<head>, --commits-file <json>, or --latest <N>"
                .to_owned(),
        );
    }

    Ok(specs)
}

fn resolve_target_spec(args: &MatrixArgs, mode: MatrixMode) -> Result<MatrixTargetSpec, String> {
    let chosen_modes = usize::from(args.goals.is_some())
        + usize::from(args.combos.is_some())
        + usize::from(args.all_combos);
    if chosen_modes > 1 {
        return Err(
            "cannot combine --goals, --combos, and --all-combos; pick at most one target selector"
                .to_owned(),
        );
    }

    if let Some(ref raw_goals) = args.goals {
        let mut targets = Vec::new();
        for tok in raw_goals.split(',') {
            let trimmed = tok.trim();
            if trimmed.is_empty() {
                continue;
            }
            if trimmed.eq_ignore_ascii_case("baseline") {
                if !targets.contains(&MatrixTarget::Baseline) {
                    targets.push(MatrixTarget::Baseline);
                }
            } else {
                let goal = OptimiseGoal::from_str(trimmed)?;
                let t = MatrixTarget::Goal(goal);
                if !targets.contains(&t) {
                    targets.push(t);
                }
            }
        }
        if targets.is_empty() {
            return Err("--goals must specify at least one target (e.g. baseline,time)".to_owned());
        }
        return Ok(MatrixTargetSpec::Goals(targets));
    }

    if let Some(ref raw_combos) = args.combos {
        let mut combos = Vec::new();
        for tok in raw_combos.split(',') {
            let trimmed = tok.trim();
            if trimmed.is_empty() {
                continue;
            }
            if trimmed.eq_ignore_ascii_case("baseline") {
                combos.push(ModuleCombo {
                    name: "baseline".to_owned(),
                    modules: BTreeSet::new(),
                });
                continue;
            }
            let mut mods = BTreeSet::new();
            for part in trimmed.split('+') {
                let m = MatrixModule::parse(part).map_err(|e| e.to_string())?;
                mods.insert(m);
            }
            let name = mods
                .iter()
                .map(|m| m.as_str())
                .collect::<Vec<_>>()
                .join("+");
            combos.push(ModuleCombo {
                name,
                modules: mods,
            });
        }
        if combos.is_empty() {
            return Err(
                "--combos must specify at least one combination (e.g. baseline,scope+tia)"
                    .to_owned(),
            );
        }
        return Ok(MatrixTargetSpec::Combos(combos));
    }

    if args.all_combos || mode == MatrixMode::Replay {
        Ok(MatrixTargetSpec::PowerSet)
    } else {
        // Default for live `--mode exec`: O(1) `baseline,time` (2 runs/PR instead of 2^k).
        Ok(MatrixTargetSpec::Goals(vec![
            MatrixTarget::Baseline,
            MatrixTarget::Goal(OptimiseGoal::Time),
        ]))
    }
}
