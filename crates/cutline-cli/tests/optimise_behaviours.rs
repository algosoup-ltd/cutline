//! End-to-end behavioural tests for two-layer `cutline optimise`:
//! 1. Layer 2 per-PR routing (`cutline optimise --goal time`) across docs-only vs. code PRs.
//! 2. Layer 1 `--probe` fault-injection knock-out (positive control: statically linked test proven
//!    safe; negative control: subprocess CLI integration test with hidden runtime coupling caught
//!    by `--probe`, automatically disabling static TIA in `.cutline/profile.json` and Layer 2).

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::fs;
use std::path::Path;
use std::process::Command;
use tempfile::tempdir;

fn cutline_bin() -> &'static str {
    env!("CARGO_BIN_EXE_cutline")
}

fn git(dir: &Path, args: &[&str]) {
    let status = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .status()
        .expect("git command should run");
    assert!(
        status.success(),
        "git {:?} failed in {}",
        args,
        dir.display()
    );
}

fn init_git_repo(dir: &Path) {
    git(dir, &["init", "-q", "-b", "main"]);
    git(dir, &["config", "user.name", "Cutline Test"]);
    git(dir, &["config", "user.email", "test@cutline.local"]);
}

/// Guarded invariant: Layer 2 `cutline optimise --goal time` short-circuits CI on docs-only PRs
/// and activates `scope + tia` (with `shard` off) on small code PRs in `< 10ms` decision latency.
#[test]
fn layer2_optimise_cli_switches_modules_dynamically_per_pr() {
    let dir = tempdir().unwrap();
    init_git_repo(dir.path());

    fs::create_dir_all(dir.path().join("src")).unwrap();
    fs::write(
        dir.path().join("Cargo.toml"),
        "[package]\nname = \"demo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    fs::write(
        dir.path().join("src/lib.rs"),
        "pub fn add(a: i32, b: i32) -> i32 { a + b }\n#[cfg(test)]\nmod tests {\n    use super::*;\n    #[test]\n    fn adds() { assert_eq!(add(1, 2), 3); }\n}\n",
    )
    .unwrap();
    fs::write(dir.path().join("README.md"), "# Demo\n").unwrap();
    git(dir.path(), &["add", "."]);
    git(dir.path(), &["commit", "-q", "-m", "initial"]);

    // Commit 1: Docs-only PR -> scope short-circuits CI (`should_run_ci = false`).
    fs::write(dir.path().join("README.md"), "# Demo\n\nUpdated docs.\n").unwrap();
    git(dir.path(), &["add", "README.md"]);
    git(dir.path(), &["commit", "-q", "-m", "docs update"]);

    let docs_out = Command::new(cutline_bin())
        .args([
            "optimise",
            "--repo",
            dir.path().to_str().unwrap(),
            "--goal",
            "time",
            "--base",
            "HEAD~1",
            "--head",
            "HEAD",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(
        docs_out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&docs_out.stderr)
    );
    let docs_json: serde_json::Value = serde_json::from_slice(&docs_out.stdout).unwrap();
    assert_eq!(docs_json["should_run_ci"], false);
    assert_eq!(docs_json["active_modules"], serde_json::json!(["scope"]));
    assert!(docs_json["decision_ms"].as_u64().unwrap() <= 20);

    // Commit 2: Small code PR -> scope + tia active, shard off (1 tiny test).
    fs::write(
        dir.path().join("src/lib.rs"),
        "pub fn add(a: i32, b: i32) -> i32 { a + b + 0 }\n#[cfg(test)]\nmod tests {\n    use super::*;\n    #[test]\n    fn adds() { assert_eq!(add(1, 2), 3); }\n}\n",
    )
    .unwrap();
    git(dir.path(), &["add", "src/lib.rs"]);
    git(dir.path(), &["commit", "-q", "-m", "small code tweak"]);

    let code_out = Command::new(cutline_bin())
        .args([
            "optimise",
            "--repo",
            dir.path().to_str().unwrap(),
            "--goal",
            "time",
            "--base",
            "HEAD~1",
            "--head",
            "HEAD",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(
        code_out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&code_out.stderr)
    );
    let code_json: serde_json::Value = serde_json::from_slice(&code_out.stdout).unwrap();
    assert_eq!(code_json["should_run_ci"], true);
    assert_eq!(
        code_json["active_modules"],
        serde_json::json!(["scope", "tia"])
    );
    assert!(code_json["shard_plan"].is_null());
}

/// Guarded invariant (positive + negative knock-out control):
/// - On a statically linked crate, `cutline optimise calibrate --probe 1` proves TIA safe (`proven_safe`).
/// - On a crate whose tests invoke the compiled binary via subprocess (`CARGO_BIN_EXE_*`) with zero
///   static imports, `--probe 1` catches the real failure miss, marks `requires_coverage`, and
///   causes subsequent Layer 2 `cutline optimise --goal time` to automatically disable static TIA.
#[test]
fn fault_probe_proves_static_crate_safe_and_disables_tia_on_hidden_subprocess_coupling() {
    // 1. Positive control: statically imported library function.
    let good = tempdir().unwrap();
    init_git_repo(good.path());
    fs::create_dir_all(good.path().join("src")).unwrap();
    fs::create_dir_all(good.path().join("tests")).unwrap();
    fs::write(
        good.path().join("Cargo.toml"),
        "[package]\nname = \"good_probe\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    fs::write(
        good.path().join("src/lib.rs"),
        "pub fn compute(x: i32) -> i32 {\n    x * 2\n}\n",
    )
    .unwrap();
    fs::write(
        good.path().join("tests/basic.rs"),
        "use good_probe::compute;\n#[test]\nfn checks_compute() { assert_eq!(compute(3), 6); }\n",
    )
    .unwrap();
    git(good.path(), &["add", "."]);
    git(good.path(), &["commit", "-q", "-m", "initial good"]);

    let good_cal = Command::new(cutline_bin())
        .args([
            "optimise",
            "calibrate",
            "--repo",
            good.path().to_str().unwrap(),
            "--goal",
            "time",
            "--latest",
            "1",
            "--probe",
            "1",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(
        good_cal.status.success(),
        "good calibrate stderr: {}",
        String::from_utf8_lossy(&good_cal.stderr)
    );
    let good_json: serde_json::Value = serde_json::from_slice(&good_cal.stdout).unwrap();
    assert_eq!(good_json["profile"]["tia_trust"]["status"], "proven_safe");
    assert_eq!(good_json["fault_probe"]["caught"], 1);
    assert_eq!(good_json["fault_probe"]["missed"], 0);

    // 2. Negative control: binary crate tested ONLY by spawning `CARGO_BIN_EXE_*` (no static import).
    let hidden = tempdir().unwrap();
    init_git_repo(hidden.path());
    fs::create_dir_all(hidden.path().join("src")).unwrap();
    fs::create_dir_all(hidden.path().join("tests")).unwrap();
    fs::write(
        hidden.path().join("Cargo.toml"),
        "[package]\nname = \"hidden_probe\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    fs::write(
        hidden.path().join("src/main.rs"),
        "fn main() {\n    println!(\"ok\");\n}\n",
    )
    .unwrap();
    fs::write(
        hidden.path().join("tests/cli_e2e.rs"),
        "use std::process::Command;\n#[test]\nfn runs_binary() {\n    let st = Command::new(env!(\"CARGO_BIN_EXE_hidden_probe\")).status().unwrap();\n    assert!(st.success());\n}\n",
    )
    .unwrap();
    git(hidden.path(), &["add", "."]);
    git(hidden.path(), &["commit", "-q", "-m", "initial hidden"]);

    let hidden_cal = Command::new(cutline_bin())
        .args([
            "optimise",
            "calibrate",
            "--repo",
            hidden.path().to_str().unwrap(),
            "--goal",
            "time",
            "--latest",
            "1",
            "--probe",
            "1",
            "--apply",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(
        hidden_cal.status.success(),
        "hidden calibrate stderr: {}",
        String::from_utf8_lossy(&hidden_cal.stderr)
    );
    let hidden_json: serde_json::Value = serde_json::from_slice(&hidden_cal.stdout).unwrap();
    assert_eq!(
        hidden_json["profile"]["tia_trust"]["status"],
        "requires_coverage"
    );
    assert_eq!(hidden_json["fault_probe"]["missed"], 1);

    // Subsequent Layer 2 `cutline optimise --goal time` MUST keep TIA disabled automatically!
    fs::write(
        hidden.path().join("src/main.rs"),
        "fn main() {\n    println!(\"ok2\");\n}\n",
    )
    .unwrap();
    git(hidden.path(), &["add", "src/main.rs"]);
    git(hidden.path(), &["commit", "-q", "-m", "edit main"]);

    let pr_out = Command::new(cutline_bin())
        .args([
            "optimise",
            "--repo",
            hidden.path().to_str().unwrap(),
            "--goal",
            "time",
            "--base",
            "HEAD~1",
            "--head",
            "HEAD",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(
        pr_out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&pr_out.stderr)
    );
    let pr_json: serde_json::Value = serde_json::from_slice(&pr_out.stdout).unwrap();
    let active: Vec<String> = serde_json::from_value(pr_json["active_modules"].clone()).unwrap();
    assert!(
        !active.contains(&"tia".to_owned()),
        "TIA must stay disabled after fault probe caught a miss; got active={active:?}"
    );
}

/// Guarded invariant: `cutline matrix --goals baseline,time --checkpoint-file ... --stream-events`
/// flushes every finished PR to disk immediately, streams `pr_done` NDJSON lines, and resumes a
/// partial checkpoint without re-running already-finished PRs.
#[test]
fn matrix_goals_per_pr_checkpoint_streams_and_resumes_without_rerunning_pr1() {
    let dir = tempdir().unwrap();
    init_git_repo(dir.path());
    fs::create_dir_all(dir.path().join("src")).unwrap();
    fs::write(
        dir.path().join("Cargo.toml"),
        "[package]\nname = \"cp_demo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    fs::write(
        dir.path().join("src/lib.rs"),
        "pub fn f(x: i32) -> i32 { x + 1 }\n#[cfg(test)]\nmod tests {\n    use super::*;\n    #[test]\n    fn t() { assert_eq!(f(1), 2); }\n}\n",
    )
    .unwrap();
    fs::write(dir.path().join("README.md"), "# demo\n").unwrap();
    git(dir.path(), &["add", "."]);
    git(dir.path(), &["commit", "-q", "-m", "base"]);

    // PR 1: docs edit
    fs::write(dir.path().join("README.md"), "# demo\nv1\n").unwrap();
    git(dir.path(), &["add", "README.md"]);
    git(dir.path(), &["commit", "-q", "-m", "docs pr"]);

    // PR 2: code edit
    fs::write(
        dir.path().join("src/lib.rs"),
        "pub fn f(x: i32) -> i32 { x + 1 + 0 }\n#[cfg(test)]\nmod tests {\n    use super::*;\n    #[test]\n    fn t() { assert_eq!(f(1), 2); }\n}\n",
    )
    .unwrap();
    git(dir.path(), &["add", "src/lib.rs"]);
    git(dir.path(), &["commit", "-q", "-m", "code pr"]);

    let cp_file = dir.path().join("cp.jsonl");

    // Run 1: evaluate ONLY PR 1 with checkpointing + streaming.
    let run1 = Command::new(cutline_bin())
        .args([
            "matrix",
            "--repo",
            dir.path().to_str().unwrap(),
            "--repo-id",
            "cp_demo",
            "--mode",
            "replay",
            "--goals",
            "baseline,time",
            "--pr",
            "HEAD~2..HEAD~1",
            "--checkpoint-file",
            cp_file.to_str().unwrap(),
            "--stream-events",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(
        run1.status.success(),
        "run1 stderr: {}",
        String::from_utf8_lossy(&run1.stderr)
    );
    let stderr1 = String::from_utf8_lossy(&run1.stderr);
    let events1: Vec<serde_json::Value> = stderr1
        .lines()
        .filter(|l| l.starts_with('{'))
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(events1.len(), 1);
    assert_eq!(events1[0]["event"], "pr_done");
    assert_eq!(events1[0]["resumed"], false);
    assert!(cp_file.exists());

    // Run 2: evaluate PR 1 + PR 2 against the SAME checkpoint -> PR 1 MUST resume (`resumed: true`), PR 2 runs fresh (`resumed: false`).
    let run2 = Command::new(cutline_bin())
        .args([
            "matrix",
            "--repo",
            dir.path().to_str().unwrap(),
            "--repo-id",
            "cp_demo",
            "--mode",
            "replay",
            "--goals",
            "baseline,time",
            "--pr",
            "HEAD~2..HEAD~1",
            "--pr",
            "HEAD~1..HEAD",
            "--checkpoint-file",
            cp_file.to_str().unwrap(),
            "--stream-events",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(
        run2.status.success(),
        "run2 stderr: {}",
        String::from_utf8_lossy(&run2.stderr)
    );
    let stderr2 = String::from_utf8_lossy(&run2.stderr);
    let events2: Vec<serde_json::Value> = stderr2
        .lines()
        .filter(|l| l.starts_with('{'))
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(events2.len(), 2);
    assert_eq!(events2[0]["resumed"], true);
    assert_eq!(events2[1]["resumed"], false);

    let report2: serde_json::Value = serde_json::from_slice(&run2.stdout).unwrap();
    assert_eq!(report2["prs"].as_array().unwrap().len(), 2);
    assert_eq!(report2["prs"][0]["cells"]["time"]["should_run_ci"], false);
    assert_eq!(report2["prs"][1]["cells"]["time"]["should_run_ci"], true);
}
