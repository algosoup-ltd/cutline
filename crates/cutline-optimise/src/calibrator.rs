//! Layer 1 repository calibration (`cutline optimise calibrate`).
//!
//! Runs static triage across recent commits, optionally executes live offline fault-injection
//! probes (`--probe`) and GitHub failed-PR checks (`--from-github`), builds the repo's
//! `RepoOptimiseProfile`, persists `.cutline/profile.json`, and optionally writes `[optimise]`
//! into `cutline.toml` (`--apply`).

use crate::OptimiseError;
use crate::fault_probe::{FaultProbeOutcome, run_fault_probes};
use crate::github_history::{GitHubHistoryOutcome, inspect_github_failed_prs};
use crate::profile_store::{apply_optimise_config_to_toml, save_profile};
use cutline_core::adapter_contract::LanguageAdapter;
use cutline_core::cutline_config::CutlineConfig;
use cutline_core::optimise_plan::{
    ModuleId, OPTIMISE_PROFILE_SCHEMA_VERSION, OptimiseGoal, RepoOptimiseProfile, TiaTrustStatus,
    modules_for_goal,
};
use cutline_core::scope_plan::ScopeTarget;
use cutline_core::selection_plan::SelectionMode;
use cutline_graph::git_diff_reader::GitDiffReader;
use cutline_scope::{ScopeRequest, analyse_scope};
use cutline_tia::{AnalyseRequest, analyse_impact_with_inventory};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::Command;

pub struct CalibrateRequest<'a> {
    pub repo_root: &'a Path,
    pub goal: OptimiseGoal,
    pub latest_commits: usize,
    pub probe_count: usize,
    pub from_github: bool,
    pub apply_config: bool,
    pub package_filter: Option<&'a str>,
    pub cache_path: Option<PathBuf>,
    pub config: &'a CutlineConfig,
    pub adapters: &'a [&'a dyn LanguageAdapter],
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CalibrationReport {
    pub profile: RepoOptimiseProfile,
    pub commits_analysed: usize,
    pub avg_tia_skip_pct: f64,
    pub avg_scope_package_skip_pct: f64,
    pub coedited_recall_pct: Option<f64>,
    pub fallback_rate_pct: f64,
    pub fault_probe: Option<FaultProbeOutcome>,
    pub github_history: Option<GitHubHistoryOutcome>,
    pub applied_config_path: Option<String>,
}

/// Calibrates a repository once (Layer 1) and saves `<repo>/.cutline/profile.json`.
pub fn calibrate_repo(req: &CalibrateRequest<'_>) -> Result<CalibrationReport, OptimiseError> {
    let head_sha = GitDiffReader::resolve_commit(req.repo_root, "HEAD")
        .map_err(|e| OptimiseError::Probe(format!("failed resolving HEAD: {e}")))?;

    let commits = resolve_recent_commit_pairs(req.repo_root, req.latest_commits);
    let cache_path = req
        .cache_path
        .clone()
        .or_else(|| Some(req.repo_root.join(".cutline").join("graph.bin.zst")));

    let mut total_tia_skip = 0.0f64;
    let mut total_pkg_skip = 0.0f64;
    let mut full_fallbacks = 0usize;
    let mut skippable_prs = 0usize;
    let mut coedited_hits = 0usize;
    let mut coedited_total = 0usize;
    let mut total_packages = 0usize;
    let mut commits_analysed = 0usize;

    for (base, head) in &commits {
        let Ok((tia_plan, all_tests)) = analyse_impact_with_inventory(&AnalyseRequest {
            repo_root: req.repo_root,
            base_rev: base,
            head_rev: head,
            cache_path: cache_path.clone(),
            update_cache: true,
            package_filter: req.package_filter,
            workflow_file: None,
            config: req.config,
            adapters: req.adapters,
        }) else {
            continue;
        };

        let Ok(scope_plan) = analyse_scope(&ScopeRequest {
            repo_root: req.repo_root,
            base_rev: base,
            head_rev: head,
            target: ScopeTarget::Build,
            cache_path: cache_path.clone(),
            update_cache: false,
            package_filter: req.package_filter,
            workflow_file: None,
            config: req.config,
            adapters: req.adapters,
        }) else {
            continue;
        };

        commits_analysed += 1;
        total_packages = total_packages.max(scope_plan.total_packages);
        total_tia_skip += tia_plan.reduction_pct;
        total_pkg_skip += scope_plan.package_reduction_pct;
        if tia_plan.mode == SelectionMode::FullFallback {
            full_fallbacks += 1;
        }
        if !scope_plan.should_run_ci {
            skippable_prs += 1;
        }

        // Compute co-edited test recall on this commit.
        let known_test_files: BTreeSet<&str> = all_tests.iter().map(|t| t.file.as_str()).collect();
        let selected_files: BTreeSet<&str> = tia_plan
            .selected_tests
            .iter()
            .map(|t| t.file.as_str())
            .collect();
        for changed in &tia_plan.changed_files {
            if known_test_files.contains(changed.as_str()) {
                coedited_total += 1;
                if selected_files.contains(changed.as_str()) {
                    coedited_hits += 1;
                }
            }
        }
    }

    let denom = commits_analysed.max(1) as f64;
    let avg_tia_skip_pct = round1(total_tia_skip / denom);
    let avg_scope_package_skip_pct = round1(total_pkg_skip / denom);
    let fallback_rate_pct = round1((full_fallbacks as f64 / denom) * 100.0);
    let skippable_pr_rate_pct = round1((skippable_prs as f64 / denom) * 100.0);
    let coedited_recall_pct = if coedited_total > 0 {
        Some(round1(
            (coedited_hits as f64 / coedited_total as f64) * 100.0,
        ))
    } else {
        None
    };

    // Baseline static triage verdict on TIA.
    let mut tia_trust = if let Some(recall) = coedited_recall_pct
        && recall < 100.0
    {
        TiaTrustStatus::RequiresCoverage {
            reason: format!(
                "static history co-edited recall was {recall:.1}% (< 100%) across {commits_analysed} commits"
            ),
        }
    } else if commits_analysed >= 3 && fallback_rate_pct > 80.0 {
        TiaTrustStatus::Disabled {
            reason: format!(
                "fallback rate {fallback_rate_pct:.1}% (> 80%) means static TIA rarely skips tests"
            ),
        }
    } else {
        TiaTrustStatus::UnverifiedStatic {
            coedited_recall_pct,
            fallback_rate_pct,
        }
    };

    // Optional live failing-test safety probe (`--probe`).
    let fault_probe = if req.probe_count > 0 && tia_trust.allows_static_tia() {
        let outcome = run_fault_probes(
            req.repo_root,
            req.probe_count,
            req.package_filter,
            req.config,
            req.adapters,
        )?;
        match &outcome.trust_status {
            TiaTrustStatus::ProvenSafe { .. } | TiaTrustStatus::RequiresCoverage { .. } => {
                tia_trust = outcome.trust_status.clone();
            }
            _ => {}
        }
        Some(outcome)
    } else {
        None
    };

    let github_history = if req.from_github {
        Some(inspect_github_failed_prs(req.repo_root, 10))
    } else {
        None
    };

    // Scope is useful on multi-package repos OR whenever docs-only PRs can skip CI outright.
    let scope_useful = total_packages > 1 || skippable_pr_rate_pct > 0.0 || commits_analysed == 0;

    let mut allowed_modules: BTreeMap<OptimiseGoal, Vec<ModuleId>> = BTreeMap::new();
    for &g in OptimiseGoal::all() {
        let filtered: Vec<ModuleId> = modules_for_goal(g)
            .into_iter()
            .filter(|&m| match m {
                ModuleId::Tia => tia_trust.allows_static_tia(),
                ModuleId::Scope => scope_useful,
                ModuleId::Shard => true,
            })
            .collect();
        allowed_modules.insert(g, filtered);
    }

    let profile = RepoOptimiseProfile {
        schema_version: OPTIMISE_PROFILE_SCHEMA_VERSION,
        calibrated_at_utc: current_utc_iso8601(),
        calibrated_rev: head_sha,
        default_goal: req.goal,
        tia_trust,
        scope_useful,
        total_packages,
        skippable_pr_rate_pct,
        boot_overhead_ms: req.config.shard_boot_seconds.saturating_mul(1000),
        target_shard_ms: req.config.optimise.target_seconds.saturating_mul(1000),
        allowed_modules,
    };

    save_profile(req.repo_root, &profile)?;

    let applied_config_path = if req.apply_config {
        let path = apply_optimise_config_to_toml(req.repo_root, req.goal, &profile)?;
        Some(path.display().to_string())
    } else {
        None
    };

    Ok(CalibrationReport {
        profile,
        commits_analysed,
        avg_tia_skip_pct,
        avg_scope_package_skip_pct,
        coedited_recall_pct,
        fallback_rate_pct,
        fault_probe,
        github_history,
        applied_config_path,
    })
}

fn resolve_recent_commit_pairs(repo_root: &Path, limit: usize) -> Vec<(String, String)> {
    if limit == 0 {
        return Vec::new();
    }
    let out = Command::new("git")
        .arg("-C")
        .arg(repo_root)
        .args([
            "log",
            "--first-parent",
            "--no-merges",
            "--format=%P|%H",
            &format!("-n{limit}"),
            "HEAD",
        ])
        .output();
    let Ok(out) = out else {
        return Vec::new();
    };
    if !out.status.success() {
        return Vec::new();
    }
    let mut pairs = Vec::new();
    for line in String::from_utf8_lossy(&out.stdout).lines() {
        let Some((parents, head)) = line.split_once('|') else {
            continue;
        };
        let Some(first_parent) = parents.split_whitespace().next() else {
            continue;
        };
        if !first_parent.is_empty() && !head.is_empty() {
            pairs.push((first_parent.to_owned(), head.to_owned()));
        }
    }
    pairs.reverse(); // chronological order so incremental graph cache hits warm!
    pairs
}

fn current_utc_iso8601() -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    format!("unix:{secs}")
}

fn round1(v: f64) -> f64 {
    (v * 10.0).round() / 10.0
}
