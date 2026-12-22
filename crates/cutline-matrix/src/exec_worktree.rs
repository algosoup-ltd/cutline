//! Isolated worktree lifecycle, APFS/reflink CoW target/dependency cloning, and recorded subprocess
//! execution for `cutline matrix --mode exec`.

use crate::MatrixError;
use cutline_core::adapter_contract::{AdapterMatch, ExecSpec};
use cutline_core::matrix_report::RecordedCommand;
use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Instant;

/// RAII guard for an isolated detached git worktree used by `--mode exec`.
pub(crate) struct WorktreeGuard {
    repo_root: PathBuf,
    _tempdir: tempfile::TempDir,
    wt_path: PathBuf,
}

impl WorktreeGuard {
    pub(crate) fn create(repo_root: &Path, commit_sha: &str) -> Result<Self, MatrixError> {
        let tempdir = tempfile::tempdir()
            .map_err(|e| MatrixError::Worktree(format!("failed creating tempdir: {e}")))?;
        let wt_path = tempdir.path().join("wt");
        let out = Command::new("git")
            .arg("-C")
            .arg(repo_root)
            .args(["worktree", "add", "--detach"])
            .arg(&wt_path)
            .arg(commit_sha)
            .output()
            .map_err(|e| MatrixError::Worktree(format!("failed running git worktree add: {e}")))?;
        if !out.status.success() {
            return Err(MatrixError::Worktree(format!(
                "git worktree add failed for {commit_sha}: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            )));
        }
        // Populate untracked local dependency environments (`node_modules`, `.venv`) into the
        // detached worktree so JS/TS and Python test runners execute cleanly.
        // - `node_modules` uses CoW clone (`cp -cR` on macOS / `--reflink=auto` on Linux) because
        //   `pnpm` rejects symlinked `node_modules` ("workspace hoist directory is not a real directory").
        // - `.venv` uses a symlink because Python venvs embed absolute script paths.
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

    pub(crate) fn path(&self) -> &Path {
        &self.wt_path
    }

    pub(crate) fn scratch_root(&self) -> &Path {
        self._tempdir.path()
    }
}

impl Drop for WorktreeGuard {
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

pub(crate) fn prepare_base_cargo_target(
    repo_root: &Path,
    base_rev: &str,
    workspaces: &[AdapterMatch],
) -> PathBuf {
    let base_target = repo_root.join(".cutline").join("exec-base-target");
    let stamp_file = base_target.join(".cutline-base-rev");
    if let Ok(existing) = fs::read_to_string(&stamp_file)
        && existing.trim() == base_rev
    {
        return base_target;
    }

    // Warm-compile `base_rev` once in an isolated worktree so every target starts from an
    // identical pre-PR compile cache (matching GitHub Actions `actions/cache` from `main`).
    let _ = fs::create_dir_all(&base_target);
    if let Ok(base_wt) = WorktreeGuard::create(repo_root, base_rev) {
        let mut cargo_roots: BTreeSet<String> = BTreeSet::new();
        for ws in workspaces {
            if ws.adapter_id == "rust" {
                let root = ws
                    .metadata
                    .get("cargo_workspace_root")
                    .cloned()
                    .unwrap_or_else(|| ".".to_owned());
                cargo_roots.insert(root);
            }
        }
        if cargo_roots.is_empty() {
            cargo_roots.insert(".".to_owned());
        }
        for rel_root in cargo_roots {
            let cwd = if rel_root == "." {
                base_wt.path().to_path_buf()
            } else {
                base_wt.path().join(rel_root)
            };
            let _ = Command::new("cargo")
                .current_dir(&cwd)
                .args(["test", "--workspace", "--no-run"])
                .env("CARGO_TARGET_DIR", &base_target)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        }
        let _ = fs::write(&stamp_file, base_rev);
    }
    base_target
}

pub(crate) fn clone_target_dir_cow(
    base_target: &Path,
    scratch_root: &Path,
    label: &str,
) -> Option<PathBuf> {
    let safe_label: String = label
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect();
    let dest = scratch_root.join(format!("target-{safe_label}"));
    if dest.exists() {
        let _ = fs::remove_dir_all(&dest);
    }
    if !base_target.exists() {
        let _ = fs::create_dir_all(&dest);
        return Some(dest);
    }
    #[cfg(target_os = "macos")]
    let status = Command::new("cp")
        .args(["-cR"])
        .arg(base_target)
        .arg(&dest)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    #[cfg(not(target_os = "macos"))]
    let status = Command::new("cp")
        .args(["-a", "--reflink=auto"])
        .arg(base_target)
        .arg(&dest)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();

    match status {
        Ok(st) if st.success() => Some(dest),
        _ => {
            let _ = fs::create_dir_all(&dest);
            Some(dest)
        }
    }
}

pub(crate) fn run_specs_recorded(
    worktree_root: &Path,
    specs: &[ExecSpec],
    cargo_target_override: Option<&Path>,
) -> (Vec<RecordedCommand>, bool, u64, Option<String>) {
    let mut recorded = Vec::with_capacity(specs.len());
    let mut total_ms = 0u64;
    let mut any_failed = false;

    for spec in specs {
        let cwd = if spec.working_dir.is_root_marker() {
            worktree_root.to_path_buf()
        } else {
            worktree_root.join(spec.working_dir.to_path_buf())
        };
        let mut effective_args = spec.args.clone();
        // Disable Go's test-result cache in live benchmarks so subsequent runs never get fake 0ms.
        if spec.program == "go"
            && effective_args.first().is_some_and(|a| a == "test")
            && !effective_args.iter().any(|a| a.starts_with("-count="))
        {
            effective_args.insert(1, "-count=1".to_owned());
        }
        let started = Instant::now();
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
        if spec.program == "cargo"
            && let Some(target_dir) = cargo_target_override
        {
            cmd.env("CARGO_TARGET_DIR", target_dir);
        }
        let status = cmd.status();
        let dur_ms = started.elapsed().as_millis() as u64;
        total_ms = total_ms.saturating_add(dur_ms);

        match status {
            Ok(st) => {
                let code = st.code().unwrap_or(1);
                if !st.success() {
                    any_failed = true;
                }
                recorded.push(RecordedCommand {
                    adapter_id: spec.adapter_id.clone(),
                    package_id: spec.package_id.as_str().to_owned(),
                    working_dir: spec.working_dir.as_str().to_owned(),
                    program: spec.program.clone(),
                    args: effective_args,
                    exit_code: code,
                    duration_ms: dur_ms,
                });
            }
            Err(err) => {
                return (
                    recorded,
                    true,
                    total_ms,
                    Some(format!(
                        "failed spawning '{}' in {}: {err}",
                        spec.program,
                        cwd.display()
                    )),
                );
            }
        }
    }

    (recorded, any_failed, total_ms, None)
}
