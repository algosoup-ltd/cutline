//! Optional GitHub Actions failed-PR history inspection (`cutline optimise calibrate --from-github`).
//!
//! Queries recent failed pull-request workflow runs via `gh` when installed and authenticated,
//! failing cleanly with an informational status when offline or unauthenticated.

use serde::{Deserialize, Serialize};
use std::path::Path;
use std::process::Command;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GitHubHistoryOutcome {
    pub available: bool,
    pub failed_pr_runs_found: usize,
    pub note: String,
}

/// Checks recent failed PR workflow runs via `gh run list`. Never fails the overall calibration
/// when `gh` is absent, offline, or unauthenticated.
pub fn inspect_github_failed_prs(repo_root: &Path, limit: usize) -> GitHubHistoryOutcome {
    let out = Command::new("gh")
        .current_dir(repo_root)
        .args([
            "run",
            "list",
            "--status",
            "failure",
            "--event",
            "pull_request",
            "--limit",
            &limit.to_string(),
            "--json",
            "databaseId,headSha,workflowName",
        ])
        .output();

    let Ok(out) = out else {
        return GitHubHistoryOutcome {
            available: false,
            failed_pr_runs_found: 0,
            note: "gh CLI not found on PATH (use --probe for offline failing-test verification)"
                .to_owned(),
        };
    };

    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_owned();
        return GitHubHistoryOutcome {
            available: false,
            failed_pr_runs_found: 0,
            note: format!(
                "gh CLI unavailable or unauthenticated ({}); use --probe for offline verification",
                if stderr.is_empty() {
                    "exit non-zero"
                } else {
                    stderr.lines().next().unwrap_or("error")
                }
            ),
        };
    }

    let parsed: Result<Vec<serde_json::Value>, _> = serde_json::from_slice(&out.stdout);
    match parsed {
        Ok(runs) => GitHubHistoryOutcome {
            available: true,
            failed_pr_runs_found: runs.len(),
            note: format!(
                "discovered {} recent failed GitHub Actions PR run(s)",
                runs.len()
            ),
        },
        Err(err) => GitHubHistoryOutcome {
            available: false,
            failed_pr_runs_found: 0,
            note: format!("failed parsing gh output: {err}"),
        },
    }
}
