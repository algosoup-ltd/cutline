//! Offline fault-injection safety probe (`cutline optimise calibrate --probe N`).
//!
//! Because `main` is almost always 100% green, co-edited test recall cannot catch hidden runtime
//! coupling (dynamic imports, DI containers, HTTP route reflection, global registries). This
//! module spawns an isolated detached worktree at `HEAD`, injects syntax-valid runtime panics/
//! throws into `N` real non-test functions one at a time, confirms the full suite fails, and
//! verifies that `cutline tia`'s selected subset also fails. Any miss immediately flags
//! `TiaTrustStatus::RequiresCoverage` and disables static TIA.

use crate::OptimiseError;
use cutline_core::adapter_contract::{
    AdapterMatch, CommandBuildOptions, ExecSpec, LanguageAdapter,
};
use cutline_core::cutline_config::CutlineConfig;
use cutline_core::identifiers::RepoRelPath;
use cutline_core::optimise_plan::TiaTrustStatus;
use cutline_graph::git_diff_reader::GitDiffReader;
use cutline_tia::{AnalyseRequest, analyse_impact_with_inventory};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FaultProbeFinding {
    pub file: String,
    pub symbol: String,
    pub baseline_failed: bool,
    pub tia_selected_tests: usize,
    pub tia_caught_failure: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FaultProbeOutcome {
    pub attempted: usize,
    pub effective_probes: usize,
    pub caught: usize,
    pub missed: usize,
    pub findings: Vec<FaultProbeFinding>,
    pub trust_status: TiaTrustStatus,
}

/// Runs up to `target_probes` live fault-injection probes in an isolated detached worktree.
pub fn run_fault_probes(
    repo_root: &Path,
    target_probes: usize,
    package_filter: Option<&str>,
    config: &CutlineConfig,
    adapters: &[&dyn LanguageAdapter],
) -> Result<FaultProbeOutcome, OptimiseError> {
    if target_probes == 0 {
        return Err(OptimiseError::Probe(
            "target_probes must be >= 1 when invoking run_fault_probes".to_owned(),
        ));
    }

    let head_sha = GitDiffReader::resolve_commit(repo_root, "HEAD")
        .map_err(|e| OptimiseError::Probe(format!("failed resolving HEAD: {e}")))?;

    let wt = ProbeWorktreeGuard::create(repo_root, &head_sha)?;
    let wt_root = wt.path();

    let workspaces = detect_concrete_workspaces(wt_root, adapters, package_filter)?;
    if workspaces.is_empty() {
        return Err(OptimiseError::Probe(
            "no supported language workspace detected for fault probing".to_owned(),
        ));
    }

    // Build full baseline test commands and verify HEAD is green first (so we never confuse
    // a broken local environment with a probe failure).
    let (_, all_tests) = analyse_impact_with_inventory(&AnalyseRequest {
        repo_root: wt_root,
        base_rev: &head_sha,
        head_rev: &head_sha,
        cache_path: None,
        update_cache: false,
        package_filter,
        workflow_file: None,
        config,
        adapters,
    })?;

    let baseline_specs = build_full_test_specs(adapters, &workspaces, &all_tests, config)?;
    if baseline_specs.is_empty() {
        return Err(OptimiseError::Probe(
            "no runnable test commands discovered for fault probing".to_owned(),
        ));
    }

    let baseline_ok = execute_specs_all_pass(wt_root, &baseline_specs)?;
    if !baseline_ok {
        return Err(OptimiseError::Probe(
            "baseline test suite already fails at HEAD; fix local test environment before running --probe".to_owned(),
        ));
    }

    let candidates = collect_probe_candidates(wt_root, &workspaces, adapters);
    if candidates.is_empty() {
        return Ok(FaultProbeOutcome {
            attempted: 0,
            effective_probes: 0,
            caught: 0,
            missed: 0,
            findings: Vec::new(),
            trust_status: TiaTrustStatus::UnverifiedStatic {
                coedited_recall_pct: None,
                fallback_rate_pct: 0.0,
            },
        });
    }

    let max_attempts = target_probes.saturating_mul(4).max(target_probes);
    let mut attempted = 0usize;
    let mut effective_probes = 0usize;
    let mut caught = 0usize;
    let mut missed = 0usize;
    let mut findings = Vec::new();
    let mut first_miss_reason: Option<String> = None;

    for (rel_path, point) in candidates.into_iter().take(max_attempts) {
        if effective_probes >= target_probes {
            break;
        }
        attempted += 1;

        let abs_path = wt_root.join(rel_path.to_path_buf());
        // Strict symlink safety: NEVER read or mutate through a symlink that could point outside the worktree.
        let Ok(meta) = fs::symlink_metadata(&abs_path) else {
            continue;
        };
        if !meta.file_type().is_file() {
            continue;
        }
        let Ok(original) = fs::read(&abs_path) else {
            continue;
        };
        if point.byte_offset > original.len() {
            continue;
        }

        let mut mutated = Vec::with_capacity(original.len() + point.snippet.len());
        mutated.extend_from_slice(&original[..point.byte_offset]);
        mutated.extend_from_slice(point.snippet.as_bytes());
        mutated.extend_from_slice(&original[point.byte_offset..]);

        if fs::write(&abs_path, &mutated).is_err() {
            continue;
        }

        let probe_sha = match commit_temp_mutation(wt_root, &rel_path, &point.symbol_name) {
            Ok(sha) => sha,
            Err(_) => {
                let _ = reset_worktree(wt_root, &head_sha);
                continue;
            }
        };

        // Step 1: Confirm the injected runtime fault actually fails the full baseline test suite.
        let full_passed = match execute_specs_all_pass(wt_root, &baseline_specs) {
            Ok(passed) => passed,
            Err(err) => {
                let _ = reset_worktree(wt_root, &head_sha);
                return Err(err);
            }
        };
        if full_passed {
            // Uncovered / dead function path: reset cleanly and try the next candidate.
            let _ = reset_worktree(wt_root, &head_sha);
            continue;
        }

        effective_probes += 1;

        // Step 2: Run TIA on `head_sha..probe_sha` and verify TIA's selected subset ALSO fails.
        // Runner/spawn errors MUST propagate and NEVER count as a caught failure.
        let tia_plan = analyse_impact_with_inventory(&AnalyseRequest {
            repo_root: wt_root,
            base_rev: &head_sha,
            head_rev: &probe_sha,
            cache_path: None,
            update_cache: false,
            package_filter,
            workflow_file: None,
            config,
            adapters,
        })
        .map(|(p, _)| p)?;

        let selected_count = tia_plan.selected_tests.len();
        let tia_caught = if tia_plan.commands.is_empty() {
            false
        } else {
            match execute_specs_all_pass(wt_root, &tia_plan.commands) {
                Ok(tia_passed) => !tia_passed,
                Err(err) => {
                    let _ = reset_worktree(wt_root, &head_sha);
                    return Err(err);
                }
            }
        };

        let _ = reset_worktree(wt_root, &head_sha);

        if tia_caught {
            caught += 1;
        } else {
            missed += 1;
            if first_miss_reason.is_none() {
                first_miss_reason = Some(format!(
                    "injected fault in {}::{} broke the full test suite, but TIA's {} selected test(s) passed (hidden runtime coupling)",
                    rel_path.as_str(),
                    point.symbol_name,
                    selected_count
                ));
            }
        }

        findings.push(FaultProbeFinding {
            file: rel_path.as_str().to_owned(),
            symbol: point.symbol_name,
            baseline_failed: true,
            tia_selected_tests: selected_count,
            tia_caught_failure: tia_caught,
        });

        // Early stop once a real miss is proven — no need to keep burning probe runs.
        if missed > 0 {
            break;
        }
    }

    let trust_status = if let Some(reason) = first_miss_reason {
        TiaTrustStatus::RequiresCoverage { reason }
    } else if effective_probes > 0 && caught == effective_probes {
        TiaTrustStatus::ProvenSafe {
            method: "fault_probe".to_owned(),
            caught_failures: caught,
            total_failures: effective_probes,
        }
    } else {
        TiaTrustStatus::UnverifiedStatic {
            coedited_recall_pct: None,
            fallback_rate_pct: 0.0,
        }
    };

    Ok(FaultProbeOutcome {
        attempted,
        effective_probes,
        caught,
        missed,
        findings,
        trust_status,
    })
}

fn detect_concrete_workspaces(
    repo_root: &Path,
    adapters: &[&dyn LanguageAdapter],
    package_filter: Option<&str>,
) -> Result<Vec<AdapterMatch>, OptimiseError> {
    let mut workspaces = Vec::new();
    for adapter in adapters {
        if adapter.id() == "generic" {
            continue;
        }
        let mut found = adapter.detect(repo_root)?;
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

fn build_full_test_specs(
    adapters: &[&dyn LanguageAdapter],
    workspaces: &[AdapterMatch],
    all_tests: &[cutline_core::graph_ir::TestUnit],
    config: &CutlineConfig,
) -> Result<Vec<ExecSpec>, OptimiseError> {
    let mut specs = Vec::new();
    for ws in workspaces {
        let Some(&adapter) = adapters.iter().find(|a| a.id() == ws.adapter_id) else {
            continue;
        };
        let ws_all: Vec<_> = all_tests
            .iter()
            .filter(|t| t.adapter == ws.adapter_id && t.package == ws.package_id)
            .cloned()
            .collect();
        let built = adapter.build_run_command(
            ws,
            &ws_all,
            &ws_all,
            &CommandBuildOptions::full_suite(),
            config,
        )?;
        specs.extend(built);
    }
    Ok(specs)
}

fn collect_probe_candidates(
    wt_root: &Path,
    workspaces: &[AdapterMatch],
    adapters: &[&dyn LanguageAdapter],
) -> Vec<(
    RepoRelPath,
    cutline_core::optimise_plan::ProbeInjectionPoint,
)> {
    let out = Command::new("git")
        .arg("-C")
        .arg(wt_root)
        .args(["ls-files", "-z"])
        .output();
    let Ok(out) = out else {
        return Vec::new();
    };
    if !out.status.success() {
        return Vec::new();
    }

    let mut seen_dirs: BTreeSet<String> = BTreeSet::new();
    let mut spread = Vec::new();
    let mut extras = Vec::new();

    for raw in out.stdout.split(|&b| b == 0) {
        if raw.is_empty() {
            continue;
        }
        let Ok(s) = std::str::from_utf8(raw) else {
            continue;
        };
        let Ok(rel) = RepoRelPath::parse(s) else {
            continue;
        };
        let Some(ws) = workspaces.iter().find(|w| {
            w.workspace_root.is_root_marker()
                || rel.as_str() == w.workspace_root.as_str()
                || rel
                    .as_str()
                    .starts_with(&format!("{}/", w.workspace_root.as_str()))
        }) else {
            continue;
        };
        let Some(&adapter) = adapters.iter().find(|a| a.id() == ws.adapter_id) else {
            continue;
        };
        if !adapter.owns_file(&rel) {
            continue;
        }
        let abs_path = wt_root.join(rel.to_path_buf());
        let Ok(meta) = fs::symlink_metadata(&abs_path) else {
            continue;
        };
        if !meta.file_type().is_file() {
            continue;
        }
        let Ok(bytes) = fs::read(&abs_path) else {
            continue;
        };
        let points = adapter.probe_injection_points(&rel, &bytes);
        if let Some(first) = points.into_iter().next() {
            let parent = rel
                .as_str()
                .rsplit_once('/')
                .map(|(d, _)| d.to_owned())
                .unwrap_or_default();
            if seen_dirs.insert(parent) {
                spread.push((rel, first));
            } else {
                extras.push((rel, first));
            }
        }
    }

    spread.extend(extras);
    spread
}

fn commit_temp_mutation(
    wt_root: &Path,
    rel: &RepoRelPath,
    symbol: &str,
) -> Result<String, OptimiseError> {
    let add = Command::new("git")
        .arg("-C")
        .arg(wt_root)
        .args(["add", rel.as_str()])
        .status()?;
    if !add.success() {
        return Err(OptimiseError::Probe(
            "git add failed in probe worktree".to_owned(),
        ));
    }
    let commit = Command::new("git")
        .arg("-C")
        .arg(wt_root)
        .args([
            "-c",
            "user.name=cutline-probe",
            "-c",
            "user.email=probe@cutline.local",
            "commit",
            "--no-gpg-sign",
            "--no-verify",
            "-m",
            &format!("cutline probe: {symbol}"),
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()?;
    if !commit.success() {
        return Err(OptimiseError::Probe(
            "git commit failed in probe worktree".to_owned(),
        ));
    }
    GitDiffReader::resolve_commit(wt_root, "HEAD")
        .map_err(|e| OptimiseError::Probe(format!("failed resolving probe HEAD: {e}")))
}

fn reset_worktree(wt_root: &Path, head_sha: &str) -> Result<(), OptimiseError> {
    let status = Command::new("git")
        .arg("-C")
        .arg(wt_root)
        .args(["reset", "--hard", head_sha])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()?;
    if !status.success() {
        return Err(OptimiseError::Probe("git reset --hard failed".to_owned()));
    }
    Ok(())
}

fn execute_specs_all_pass(worktree_root: &Path, specs: &[ExecSpec]) -> Result<bool, OptimiseError> {
    for spec in specs {
        let cwd = if spec.working_dir.is_root_marker() {
            worktree_root.to_path_buf()
        } else {
            worktree_root.join(spec.working_dir.to_path_buf())
        };
        let mut effective_args = spec.args.clone();
        if spec.program == "go"
            && effective_args.first().is_some_and(|a| a == "test")
            && !effective_args.iter().any(|a| a.starts_with("-count="))
        {
            effective_args.insert(1, "-count=1".to_owned());
        }
        let mut cmd = Command::new(&spec.program);
        cmd.current_dir(&cwd)
            .args(&effective_args)
            .envs(&spec.env)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());

        let mut extra_bins: Vec<PathBuf> = Vec::new();
        let venv_bin = worktree_root.join(".venv").join("bin");
        if venv_bin.is_dir() {
            extra_bins.push(venv_bin);
        }
        let nm_bin = worktree_root.join("node_modules").join(".bin");
        if nm_bin.is_dir() {
            extra_bins.push(nm_bin);
        }
        if !extra_bins.is_empty() {
            let mut paths = extra_bins;
            if let Some(existing) = std::env::var_os("PATH") {
                paths.extend(std::env::split_paths(&existing));
            }
            if let Ok(joined) = std::env::join_paths(paths) {
                cmd.env("PATH", joined);
            }
        }

        let status = cmd.status().map_err(|e| {
            OptimiseError::Probe(format!(
                "failed running '{}' in {}: {e}",
                spec.program,
                cwd.display()
            ))
        })?;
        if !status.success() {
            return Ok(false);
        }
    }
    Ok(true)
}

/// RAII detached worktree guard for offline fault probing (cleaned up automatically on Drop).
struct ProbeWorktreeGuard {
    repo_root: PathBuf,
    _tempdir: tempfile::TempDir,
    wt_path: PathBuf,
}

impl ProbeWorktreeGuard {
    fn create(repo_root: &Path, commit_sha: &str) -> Result<Self, OptimiseError> {
        let tempdir = tempfile::tempdir()?;
        let wt_path = tempdir.path().join("probe-wt");
        let out = Command::new("git")
            .arg("-C")
            .arg(repo_root)
            .args(["worktree", "add", "--detach"])
            .arg(&wt_path)
            .arg(commit_sha)
            .output()?;
        if !out.status.success() {
            return Err(OptimiseError::Probe(format!(
                "git worktree add failed: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            )));
        }
        #[cfg(unix)]
        {
            let nm_src = repo_root.join("node_modules");
            let nm_dst = wt_path.join("node_modules");
            if nm_src.is_dir() && !nm_dst.exists() {
                #[cfg(target_os = "macos")]
                let copied = Command::new("cp")
                    .args(["-cR"])
                    .arg(&nm_src)
                    .arg(&nm_dst)
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status()
                    .is_ok_and(|s| s.success());
                #[cfg(not(target_os = "macos"))]
                let copied = Command::new("cp")
                    .args(["-a", "--reflink=auto"])
                    .arg(&nm_src)
                    .arg(&nm_dst)
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status()
                    .is_ok_and(|s| s.success());
                if !copied {
                    let _ = std::os::unix::fs::symlink(&nm_src, &nm_dst);
                }
            }
            let venv_src = repo_root.join(".venv");
            let venv_dst = wt_path.join(".venv");
            if venv_src.is_dir() && !venv_dst.exists() {
                let _ = std::os::unix::fs::symlink(&venv_src, &venv_dst);
            }
        }
        Ok(Self {
            repo_root: repo_root.to_path_buf(),
            _tempdir: tempdir,
            wt_path,
        })
    }

    fn path(&self) -> &Path {
        &self.wt_path
    }
}

impl Drop for ProbeWorktreeGuard {
    fn drop(&mut self) {
        let _ = Command::new("git")
            .arg("-C")
            .arg(&self.repo_root)
            .args(["worktree", "remove", "--force"])
            .arg(&self.wt_path)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
}
