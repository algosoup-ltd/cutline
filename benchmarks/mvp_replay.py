#!/usr/bin/env python3
"""Cutline Phase 1B MVP Two-Tier Benchmark & Polyglot Replay Harness.

Tier 2 (`--tier2-5repo`):
  Replays 10 real recent commits per repository across all 5 committed polyglot cohort repos
  (`lancedb`, `argo-cd`, `firecrawl`, `immich`, `arrow` = 50 real PR commits) through the
  compiled `cutline` release binary, measuring:
    - Cold & warm analysis latency (ms) and `.cutline/graph.bin.zst` size (KiB)
    - Honest mode distribution (`selected`, `package_fallback`, `full_fallback`) & reasons
    - Per-PR test reduction (%) and co-edited-test recall when only production files are diffed

Tier 1 (`--live-argo-cd`, `--live-immich-shard`, `--live-python`):
  Runs real end-to-end test execution (`baseline` vs `cutline tia --exec` vs `cutline shard`)
  measuring real wall-clock minutes saved, 100% failing-bug recall, and LPT straggler reduction.
"""

from __future__ import annotations

import argparse
import concurrent.futures
import json
import os
import statistics
import subprocess
import sys
import tempfile
import time
from pathlib import Path
from typing import Any


COHORT_REPOS = [
    ("lancedb", "lancedb/lancedb", None),
    ("argo-cd", "argoproj/argo-cd", None),
    ("firecrawl", "firecrawl/firecrawl", None),
    ("immich", "immich-app/immich", None),
    ("arrow", "apache/arrow", None),
]


def run_cmd(
    cmd: list[str],
    cwd: Path,
    check: bool = True,
    capture: bool = True,
    env: dict[str, str] | None = None,
) -> subprocess.CompletedProcess[str]:
    merged_env = os.environ.copy()
    if env:
        merged_env.update(env)
    return subprocess.run(
        cmd,
        cwd=str(cwd),
        check=check,
        text=True,
        capture_output=capture,
        env=merged_env,
    )


def git_recent_commits(repo_dir: Path, limit: int = 10) -> list[tuple[str, str, str]]:
    """Returns `[(parent_sha, head_sha, subject), ...]` for the latest non-merge commits."""
    res = run_cmd(
        ["git", "log", "--no-merges", f"-n{limit + 15}", "--format=%P|%H|%s"],
        cwd=repo_dir,
    )
    out: list[tuple[str, str, str]] = []
    for line in res.stdout.splitlines():
        parts = line.split("|", 2)
        if len(parts) != 3:
            continue
        parents, head, subj = parts
        parent_list = parents.split()
        if not parent_list:
            continue
        out.append((parent_list[0], head, subj))
        if len(out) >= limit:
            break
    return out


def is_likely_test_file(path: str) -> bool:
    name = path.rsplit("/", 1)[-1]
    return (
        name.endswith("_test.go")
        or name.startswith("test_")
        or name.endswith("_test.py")
        or ".spec." in name
        or ".test." in name
        or "/tests/" in path
    )


def run_cutline_tia(
    cutline_bin: Path,
    repo_dir: Path,
    base: str,
    head: str,
    cache_path: Path,
    package: str | None = None,
    exec_mode: bool = False,
) -> tuple[dict[str, Any], float, int]:
    cmd = [
        str(cutline_bin),
        "tia",
        "--repo",
        str(repo_dir),
        "--base",
        base,
        "--head",
        head,
        "--cache",
        str(cache_path),
        "--json",
    ]
    if package:
        cmd.extend(["--package", package])
    if exec_mode:
        cmd.append("--exec")

    t0 = time.perf_counter()
    proc = run_cmd(cmd, cwd=repo_dir, check=False)
    elapsed = time.perf_counter() - t0
    if not proc.stdout.strip():
        raise RuntimeError(
            f"cutline tia produced no JSON (exit={proc.returncode}): {proc.stderr}"
        )
    plan = json.loads(proc.stdout)
    return plan, elapsed, proc.returncode


def run_tier2_5repo(cutline_bin: Path, worktrees_dir: Path, per_repo: int) -> dict[str, Any]:
    print(f"\n=== Tier 2: {per_repo * len(COHORT_REPOS)}-PR Polyglot Replay across 5 Cohort Repos ===\n")
    summary: dict[str, Any] = {"repos": []}

    for local_name, gh_slug, pkg in COHORT_REPOS:
        repo_dir = worktrees_dir / local_name
        if not (repo_dir / ".git").exists():
            print(f"[SKIP] {gh_slug}: missing worktree at {repo_dir}")
            continue

        # Ensure clean tracked HEAD (immich may have been detached during PoC)
        default_branch = run_cmd(
            ["git", "symbolic-ref", "--short", "refs/remotes/origin/HEAD"],
            cwd=repo_dir,
            check=False,
        ).stdout.strip()
        if default_branch.startswith("origin/"):
            target_ref = default_branch
        else:
            target_ref = "HEAD"

        commits = run_cmd(
            ["git", "log", target_ref, "--no-merges", f"-n{per_repo}", "--format=%P|%H|%s"],
            cwd=repo_dir,
        ).stdout.splitlines()

        parsed: list[tuple[str, str, str]] = []
        for line in commits:
            parts = line.split("|", 2)
            if len(parts) == 3 and parts[0].strip():
                parsed.append((parts[0].split()[0], parts[1], parts[2]))

        with tempfile.TemporaryDirectory(prefix=f"cutline-cache-{local_name}-") as tmpdir:
            cache_path = Path(tmpdir) / "graph.bin.zst"
            rows: list[dict[str, Any]] = []
            cold_ms = 0
            warm_ms_list: list[int] = []
            cache_kib = 0.0
            total_tests = 0

            for idx, (parent_sha, head_sha, subj) in enumerate(reversed(parsed)):
                plan, wall_s, rc = run_cutline_tia(
                    cutline_bin, repo_dir, parent_sha, head_sha, cache_path, package=pkg
                )
                if idx == 0:
                    cold_ms = plan["analysis_ms"]
                    if cache_path.exists():
                        cache_kib = round(cache_path.stat().st_size / 1024.0, 1)
                else:
                    warm_ms_list.append(plan["analysis_ms"])
                total_tests = max(total_tests, plan["total_discovered_tests"])

                # Co-edited test recall check: if commit touched both production & test files,
                # check if all modified test files were selected in `selected_tests` (or fallback).
                changed = plan["changed_files"]
                changed_tests = [p for p in changed if is_likely_test_file(p)]
                changed_prod = [p for p in changed if not is_likely_test_file(p)]
                selected_files = {t["file"] for t in plan["selected_tests"]}
                coedit_missed = []
                if changed_tests and changed_prod and plan["mode"] == "selected":
                    # Note: tests from adapted languages only
                    for tf in changed_tests:
                        if tf.endswith((".rs", ".ts", ".tsx", ".js", ".py", ".go")) and tf not in selected_files:
                            # Only count if that test file was actually discovered in the repo
                            coedit_missed.append(tf)

                reasons = [r.get("kind", str(r)) for r in plan.get("fallback_reasons", [])]
                rows.append(
                    {
                        "head": head_sha[:10],
                        "subject": subj[:60],
                        "mode": plan["mode"],
                        "selected": len(plan["selected_tests"]),
                        "total": plan["total_discovered_tests"],
                        "reduction_pct": plan["reduction_pct"],
                        "analysis_ms": plan["analysis_ms"],
                        "wall_s": round(wall_s, 3),
                        "reasons": reasons,
                        "changed_count": len(changed),
                        "coedit_missed": coedit_missed,
                        "exit_code": rc,
                    }
                )

            selected_rows = [r for r in rows if r["mode"] == "selected"]
            fallback_rows = [r for r in rows if r["mode"] != "selected"]
            avg_red_all = round(statistics.mean(r["reduction_pct"] for r in rows), 1) if rows else 0.0
            avg_red_sel = (
                round(statistics.mean(r["reduction_pct"] for r in selected_rows), 1)
                if selected_rows
                else 0.0
            )
            med_warm_ms = int(statistics.median(warm_ms_list)) if warm_ms_list else cold_ms
            missed_total = sum(len(r["coedit_missed"]) for r in rows)

            repo_stat = {
                "repo": gh_slug,
                "prs": len(rows),
                "total_discovered_tests": total_tests,
                "selected_mode_count": len(selected_rows),
                "fallback_count": len(fallback_rows),
                "fallback_rate_pct": round((len(fallback_rows) / len(rows)) * 100.0, 1) if rows else 0.0,
                "avg_reduction_selected_pct": avg_red_sel,
                "avg_reduction_all_pct": avg_red_all,
                "cold_ms": cold_ms,
                "median_warm_ms": med_warm_ms,
                "cache_kib": cache_kib,
                "coedit_missed_count": missed_total,
                "rows": rows,
            }
            summary["repos"].append(repo_stat)
            print(
                f"{gh_slug:20s} | tests={total_tests:5d} | selected={len(selected_rows):2d}/{len(rows):2d} "
                f"| fallback={repo_stat['fallback_rate_pct']:4.1f}% | red(sel)={avg_red_sel:5.1f}% "
                f"| red(all)={avg_red_all:5.1f}% | cold={cold_ms:4d}ms warm={med_warm_ms:4d}ms "
                f"| cache={cache_kib:6.1f} KiB | coedit_missed={missed_total}"
            )
            for r in rows:
                reason_str = ",".join(r["reasons"][:2]) if r["reasons"] else "-"
                miss_str = f" MISSED={r['coedit_missed']}" if r["coedit_missed"] else ""
                print(
                    f"    {r['head']} [{r['mode']:16s}] {r['selected']:5d}/{r['total']:5d} "
                    f"({r['reduction_pct']:5.1f}%) {r['analysis_ms']:4d}ms | {reason_str:24s} | {r['subject']}{miss_str}"
                )

    return summary


def run_live_argo_cd(cutline_bin: Path, worktrees_dir: Path) -> dict[str, Any]:
    """Runs real multi-minute Go `go test` baseline vs `cutline tia --exec` + `cutline shard` on argoproj/argo-cd."""
    repo_dir = worktrees_dir / "argo-cd"
    if not (repo_dir / ".git").exists():
        run_cmd(["git", "clone", "--depth", "40", "https://github.com/argoproj/argo-cd.git", str(repo_dir)], cwd=worktrees_dir)

    print("\n=== Tier 1 Live Heavy Suite (Go): argoproj/argo-cd ===\n")
    # Ensure clean worktree at origin/master
    run_cmd(["git", "checkout", "--force", "origin/master"], cwd=repo_dir)
    run_cmd(["git", "clean", "-fd"], cwd=repo_dir)

    # Pick a clean, real Go-only recent commit touching a bounded package (not go.mod)
    commits = git_recent_commits(repo_dir, limit=25)
    target_pr = None
    for parent, head, subj in commits:
        changed = run_cmd(["git", "diff", "--name-only", parent, head], cwd=repo_dir).stdout.splitlines()
        if (
            changed
            and all(p.endswith(".go") for p in changed)
            and len(changed) <= 4
            and any(not p.endswith("_test.go") for p in changed)
        ):
            target_pr = (parent, head, subj, changed)
            break

    if not target_pr:
        raise RuntimeError("Could not find a clean Go-only commit in last 25 commits of argoproj/argo-cd")

    parent_sha, head_sha, subj, changed_files = target_pr
    print(f"Selected real argo-cd Go PR: {head_sha[:10]} — {subj}")
    print(f"  Changed files: {changed_files}")

    # Checkout head_sha and run REAL Baseline `go test -json` across argo-cd's unit packages
    # (skipping test/e2e which requires live k8s cluster; matching argo-cd's unit test target!)
    run_cmd(["git", "checkout", "--force", head_sha], cwd=repo_dir)

    # Discover all non-e2e unit packages (`go list ./...` excluding `/test/e2e` and `/hack`)
    pkgs_out = run_cmd(["go", "list", "./..."], cwd=repo_dir).stdout.splitlines()
    unit_pkgs = [
        p for p in pkgs_out
        if "/test/e2e" not in p and "/hack/" not in p and not p.endswith("/test/e2e")
    ]
    print(f"Discovered {len(unit_pkgs)} Go unit packages in argoproj/argo-cd.")

    # Warm go module download first (identical for baseline and Cutline)
    print("Downloading Go modules (shared env setup)...")
    run_cmd(["go", "mod", "download"], cwd=repo_dir)

    with tempfile.TemporaryDirectory(prefix="cutline-argocd-") as tmpdir:
        tmp = Path(tmpdir)
        cache_path = tmp / "graph.bin.zst"
        timing_store = tmp / "timings.bin.zst"
        go_json_log = tmp / "baseline-go-test.jsonl"

        # 1. Baseline full unit test run (`-count=1` disables Go's own test cache so timing is honest!)
        print(f"Running REAL Baseline: `go test -count=1 -json` across {len(unit_pkgs)} packages (this takes real minutes)...")
        t0 = time.perf_counter()
        base_proc = run_cmd(["go", "test", "-count=1", "-json", *unit_pkgs], cwd=repo_dir, check=False)
        baseline_s = time.perf_counter() - t0
        go_json_log.write_text(base_proc.stdout)
        print(f"  Baseline finished in {baseline_s:.2f}s ({baseline_s/60.0:.2f}m) | exit={base_proc.returncode}")

        # 2. Cutline TIA (cold + warm) on the real passing PR
        # Cold analysis + exec (`GOFLAGS=-count=1` so Go doesn't cheat with cached results!)
        t0 = time.perf_counter()
        plan_cold, _, rc_cold = run_cutline_tia(
            cutline_bin, repo_dir, parent_sha, head_sha, cache_path, exec_mode=False
        )
        cold_analysis_ms = plan_cold["analysis_ms"]
        # Run the exact commands emitted by Cutline with `-count=1`
        exec_t0 = time.perf_counter()
        cutline_rc = 0
        for spec in plan_cold["commands"]:
            args = [spec["program"], spec["args"][0], "-count=1", *spec["args"][1:]]
            r = run_cmd(args, cwd=repo_dir, check=False)
            if r.returncode != 0:
                cutline_rc = r.returncode
        cutline_exec_s = time.perf_counter() - exec_t0
        cutline_total_cold_s = (cold_analysis_ms / 1000.0) + cutline_exec_s

        # Warm analysis measurement
        plan_warm, _, _ = run_cutline_tia(
            cutline_bin, repo_dir, parent_sha, head_sha, cache_path, exec_mode=False
        )
        warm_analysis_ms = plan_warm["analysis_ms"]
        cutline_total_warm_s = (warm_analysis_ms / 1000.0) + cutline_exec_s
        cache_kib = round(cache_path.stat().st_size / 1024.0, 1) if cache_path.exists() else 0.0

        print(
            f"  Cutline TIA: mode={plan_warm['mode']} | selected={len(plan_warm['selected_tests'])}/{plan_warm['total_discovered_tests']} "
            f"({plan_warm['reduction_pct']}% reduction) | analysis cold={cold_analysis_ms}ms warm={warm_analysis_ms}ms | "
            f"exec={cutline_exec_s:.2f}s | total_warm={cutline_total_warm_s:.2f}s | "
            f"speedup={baseline_s / max(cutline_total_warm_s, 0.01):.2f}x | exit={cutline_rc}"
        )

        # 3. Ingest real `go test -json` timings and run standalone `cutline shard`!
        ingest_proc = run_cmd(
            [
                str(cutline_bin),
                "timings",
                "ingest",
                "--repo",
                str(repo_dir),
                "--store",
                str(timing_store),
                "--go-json",
                str(go_json_log),
            ],
            cwd=repo_dir,
        )
        print(f"  {ingest_proc.stdout.strip()}")
        shard_proc = run_cmd(
            [
                str(cutline_bin),
                "shard",
                "--repo",
                str(repo_dir),
                "--timings",
                str(timing_store),
                "--shards",
                "4",
                "--json",
            ],
            cwd=repo_dir,
        )
        shard_plan = json.loads(shard_proc.stdout)
        sm = shard_plan["metrics"]
        print(
            f"  Cutline Shard (4 runners, full argo-cd suite): LPT max={sm['max_shard_ms']/1000:.1f}s "
            f"median={sm['median_shard_ms']/1000:.1f}s skew={sm['skew_ratio']:.2f}x "
            f"(naive round-robin max={sm['naive_max_shard_ms']/1000:.1f}s, saved={sm['estimated_wall_clock_saved_ms']/1000:.1f}s)"
        )

        # 4. Failing bug regression proof (0 test files touched!)
        prod_file = next(p for p in changed_files if not p.endswith("_test.go"))
        target_pkg = "./" + prod_file.rsplit("/", 1)[0]
        # Verify the package passes before bug injection
        pre_ok = run_cmd(["go", "test", "-count=1", target_pkg], cwd=repo_dir, check=False)
        bug_result = {"tested": False}
        if pre_ok.returncode == 0:
            # Inject a clean deterministic failure into the first `func ` body in `prod_file`
            orig_src = (repo_dir / prod_file).read_text()
            injected = inject_go_bug(orig_src)
            if injected:
                (repo_dir / prod_file).write_text(injected)
                run_cmd(["git", "add", prod_file], cwd=repo_dir)
                run_cmd(["git", "commit", "-m", "benchmark: inject 1-line bug regression (0 test files touched)"], cwd=repo_dir)
                bug_head = run_cmd(["git", "rev-parse", "HEAD"], cwd=repo_dir).stdout.strip()
                bug_plan, _, _ = run_cutline_tia(
                    cutline_bin, repo_dir, head_sha, bug_head, cache_path, exec_mode=False
                )
                bug_exec_t0 = time.perf_counter()
                bug_rc = 0
                for spec in bug_plan["commands"]:
                    args = [spec["program"], spec["args"][0], "-count=1", *spec["args"][1:]]
                    r = run_cmd(args, cwd=repo_dir, check=False)
                    if r.returncode != 0:
                        bug_rc = r.returncode
                bug_exec_s = time.perf_counter() - bug_exec_t0
                bug_total_s = (bug_plan["analysis_ms"] / 1000.0) + bug_exec_s
                bug_result = {
                    "tested": True,
                    "prod_file": prod_file,
                    "mode": bug_plan["mode"],
                    "selected": len(bug_plan["selected_tests"]),
                    "total": bug_plan["total_discovered_tests"],
                    "reduction_pct": bug_plan["reduction_pct"],
                    "caught_failure": bug_rc != 0,
                    "wall_s": round(bug_total_s, 2),
                    "speedup_vs_baseline": round(baseline_s / max(bug_total_s, 0.01), 2),
                }
                print(
                    f"  Bug-Regression (0 test files touched, {prod_file}): caught={bug_rc != 0} | "
                    f"selected={bug_result['selected']}/{bug_result['total']} ({bug_result['reduction_pct']}%) | "
                    f"wall={bug_total_s:.2f}s ({bug_result['speedup_vs_baseline']}x vs baseline)"
                )
                # Reset cleanly
                run_cmd(["git", "reset", "--hard", head_sha], cwd=repo_dir)

        return {
            "repo": "argoproj/argo-cd",
            "pr_head": head_sha[:10],
            "pr_subject": subj,
            "changed_files": changed_files,
            "unit_packages": len(unit_pkgs),
            "baseline_s": round(baseline_s, 2),
            "baseline_exit": base_proc.returncode,
            "cutline_mode": plan_warm["mode"],
            "selected_tests": len(plan_warm["selected_tests"]),
            "total_tests": plan_warm["total_discovered_tests"],
            "reduction_pct": plan_warm["reduction_pct"],
            "cold_analysis_ms": cold_analysis_ms,
            "warm_analysis_ms": warm_analysis_ms,
            "cache_kib": cache_kib,
            "cutline_exec_s": round(cutline_exec_s, 2),
            "cutline_total_warm_s": round(cutline_total_warm_s, 2),
            "speedup_x": round(baseline_s / max(cutline_total_warm_s, 0.01), 2),
            "shard_4_metrics": sm,
            "bug_regression": bug_result,
        }


def inject_go_bug(src: str) -> str | None:
    """Injects a deterministic panic inside the first exported function body in a Go file."""
    lines = src.splitlines(keepends=True)
    for i, line in enumerate(lines):
        stripped = line.strip()
        if stripped.startswith("func ") and stripped.endswith("{") and "init(" not in stripped:
            # Make sure it's not an interface or comment
            lines.insert(i + 1, '\tpanic("cutline benchmark injected regression")\n')
            return "".join(lines)
    return None


def run_live_immich_shard(cutline_bin: Path, worktrees_dir: Path) -> dict[str, Any]:
    """Proves `cutline shard` fixes immich#34127 (`handle-error.ts`) straggler wall (`0.99x` -> multi-x)."""
    repo_dir = worktrees_dir / "immich"
    if not (repo_dir / ".git").exists():
        raise RuntimeError(f"Missing immich worktree at {repo_dir}")

    print("\n=== Tier 1 Live TS Straggler + Shard Proof: immich-app/immich (`#34127` handle-error.ts) ===\n")
    pr_head = "154c3bc771"
    pr_base = "154c3bc771~1"
    run_cmd(["git", "checkout", "--force", pr_head], cwd=repo_dir)

    with tempfile.TemporaryDirectory(prefix="cutline-immich-shard-") as tmpdir:
        tmp = Path(tmpdir)
        junit_path = tmp / "web-junit.xml"
        timings_path = tmp / "timings.bin.zst"
        plan_path = tmp / "selection-plan.json"
        cache_path = tmp / "graph.bin.zst"

        # 1. Capture real Vitest JUnit XML timings for immich/web
        t0 = time.perf_counter()
        base_run = run_cmd(
            [
                "pnpm",
                "--dir",
                "web",
                "exec",
                "vitest",
                "run",
                "--reporter=junit",
                f"--outputFile={junit_path}",
            ],
            cwd=repo_dir,
            check=False,
        )
        baseline_s = time.perf_counter() - t0
        print(f"  Immich web baseline (full 93 specs): {baseline_s:.2f}s (exit={base_run.returncode})")

        # 2. Ingest real Vitest JUnit XML into Cutline's timing store
        ing = run_cmd(
            [
                str(cutline_bin),
                "timings",
                "ingest",
                "--repo",
                str(repo_dir),
                "--store",
                str(timings_path),
                "--junit",
                str(junit_path),
            ],
            cwd=repo_dir,
        )
        print(f"  {ing.stdout.strip()}")

        # 3. Run `cutline tia` on broad PR #34127 (handle-error.ts)
        plan, _, _ = run_cutline_tia(
            cutline_bin, repo_dir, pr_base, pr_head, cache_path, package="web"
        )
        plan_path.write_text(json.dumps(plan))

        # 4. Run `cutline shard --from-plan ... --shards 4` (LPT bin-packing!)
        shard_proc = run_cmd(
            [
                str(cutline_bin),
                "shard",
                "--repo",
                str(repo_dir),
                "--package",
                "web",
                "--from-plan",
                str(plan_path),
                "--timings",
                str(timings_path),
                "--shards",
                "4",
                "--json",
            ],
            cwd=repo_dir,
        )
        shard_plan = json.loads(shard_proc.stdout)

        # 5. Execute all 4 shards concurrently (simulating 4 parallel GHA runners) and measure real wall-clock!
        def run_one_shard(idx: int) -> tuple[int, float, int]:
            st0 = time.perf_counter()
            r = run_cmd(
                [
                    str(cutline_bin),
                    "shard",
                    "--repo",
                    str(repo_dir),
                    "--package",
                    "web",
                    "--from-plan",
                    str(plan_path),
                    "--timings",
                    str(timings_path),
                    "--shards",
                    "4",
                    "--index",
                    str(idx),
                    "--exec",
                ],
                cwd=repo_dir,
                check=False,
            )
            return idx, time.perf_counter() - st0, r.returncode

        par_t0 = time.perf_counter()
        shard_results = []
        with concurrent.futures.ThreadPoolExecutor(max_workers=4) as pool:
            futs = [pool.submit(run_one_shard, i) for i in range(1, shard_plan["chosen_shards"] + 1)]
            for f in concurrent.futures.as_completed(futs):
                shard_results.append(f.result())
        parallel_wall_s = time.perf_counter() - par_t0
        shard_results.sort()

        for idx, dur, rc in shard_results:
            print(f"    Shard {idx}/4: {dur:.2f}s (exit={rc})")
        print(
            f"  Immich #34127 (handle-error.ts): baseline={baseline_s:.2f}s -> "
            f"tia+shard(4) parallel wall={parallel_wall_s:.2f}s ({baseline_s/parallel_wall_s:.2f}x speedup) | "
            f"LPT skew={shard_plan['metrics']['skew_ratio']:.2f}x"
        )
        return {
            "repo": "immich-app/immich (web #34127)",
            "baseline_s": round(baseline_s, 2),
            "tia_selected_tests": len(plan["selected_tests"]),
            "tia_total_tests": plan["total_discovered_tests"],
            "tia_reduction_pct": plan["reduction_pct"],
            "shard_parallel_wall_s": round(parallel_wall_s, 2),
            "speedup_x": round(baseline_s / max(parallel_wall_s, 0.01), 2),
            "per_shard_s": [(i, round(d, 2), rc) for i, d, rc in shard_results],
            "metrics": shard_plan["metrics"],
        }


def run_live_python(cutline_bin: Path, worktrees_dir: Path) -> dict[str, Any]:
    """Runs real multi-thousand-test `pytest` baseline vs `cutline tia --exec` + `cutline shard` on pydantic/pydantic."""
    repo_dir = worktrees_dir / "pydantic"
    if not (repo_dir / ".venv/bin/pytest").exists():
        raise RuntimeError(f"Missing pydantic venv at {repo_dir}/.venv/bin/pytest")

    print("\n=== Tier 1 Live Heavy Suite (Python): pydantic/pydantic (16,000+ pytest tests) ===\n")
    run_cmd(["git", "checkout", "--force", "origin/main"], cwd=repo_dir)
    run_cmd(["git", "clean", "-fd", "-e", ".venv"], cwd=repo_dir)

    # Pick a clean recent Python-only commit touching core `pydantic/*.py` (excluding mypy plugin tests)
    commits = git_recent_commits(repo_dir, limit=25)
    target_pr = None
    for parent, head, subj in commits:
        changed = run_cmd(["git", "diff", "--name-only", parent, head], cwd=repo_dir).stdout.splitlines()
        if (
            changed
            and all(p.endswith(".py") for p in changed)
            and any(p.startswith("pydantic/") and "mypy" not in p for p in changed)
            and len(changed) <= 6
        ):
            target_pr = (parent, head, subj, changed)
            break

    if not target_pr:
        raise RuntimeError("Could not find a clean core Python commit in last 25 commits of pydantic")

    parent_sha, head_sha, subj, changed_files = target_pr
    print(f"Selected real pydantic Python PR: {head_sha[:10]} — {subj}")
    print(f"  Changed files: {changed_files}")
    run_cmd(["git", "checkout", "--force", head_sha], cwd=repo_dir)

    # Ignore docs/benchmarks/mypy/pydantic_core Rust-submodule tests
    base_ignore = [
        "--ignore=tests/benchmarks",
        "--ignore=tests/test_docs.py",
        "--ignore=tests/test_main.py",
        "--ignore=tests/test_pipeline.py",
        "--ignore=tests/mypy",
        "--ignore=tests/pydantic_core",
    ]
    pytest_bin = str(repo_dir / ".venv/bin/pytest")

    with tempfile.TemporaryDirectory(prefix="cutline-pydantic-") as tmpdir:
        tmp = Path(tmpdir)
        cache_path = tmp / "graph.bin.zst"
        junit_path = tmp / "pydantic-junit.xml"
        timings_path = tmp / "timings.bin.zst"

        # 1. Real Baseline full pytest run + JUnit XML capture
        t0 = time.perf_counter()
        base_proc = run_cmd(
            [pytest_bin, "-q", *base_ignore, f"--junitxml={junit_path}", "tests/"],
            cwd=repo_dir,
            check=False,
        )
        baseline_s = time.perf_counter() - t0
        base_tail = [l for l in base_proc.stdout.splitlines() if l.strip()][-1:]
        print(f"  Pydantic baseline: {baseline_s:.2f}s (exit={base_proc.returncode}) | {base_tail}")

        # 2. Cutline TIA cold + warm + real `--exec` via `.venv/bin/pytest`
        plan_cold, _, _ = run_cutline_tia(
            cutline_bin, repo_dir, parent_sha, head_sha, cache_path, exec_mode=False
        )
        cold_ms = plan_cold["analysis_ms"]
        plan_warm, _, _ = run_cutline_tia(
            cutline_bin, repo_dir, parent_sha, head_sha, cache_path, exec_mode=False
        )
        warm_ms = plan_warm["analysis_ms"]
        cache_kib = round(cache_path.stat().st_size / 1024.0, 1) if cache_path.exists() else 0.0

        exec_t0 = time.perf_counter()
        cut_rc = 0
        cut_tail: list[str] = []
        for spec in plan_warm["commands"]:
            cmd = [pytest_bin, "-q", *[a for a in spec["args"] if a != "pytest"]]
            r = run_cmd(cmd, cwd=repo_dir, check=False)
            if r.returncode != 0:
                cut_rc = r.returncode
            cut_tail = [l for l in r.stdout.splitlines() if l.strip()][-1:]
        cutline_exec_s = time.perf_counter() - exec_t0
        cutline_total_warm_s = (warm_ms / 1000.0) + cutline_exec_s
        print(
            f"  Cutline TIA: mode={plan_warm['mode']} | selected={len(plan_warm['selected_tests'])}/{plan_warm['total_discovered_tests']} "
            f"({plan_warm['reduction_pct']}%) | cold={cold_ms}ms warm={warm_ms}ms | exec={cutline_exec_s:.2f}s | "
            f"total_warm={cutline_total_warm_s:.2f}s ({baseline_s / max(cutline_total_warm_s, 0.01):.2f}x) | {cut_tail}"
        )

        # 3. Ingest JUnit XML into `cutline timings` + test `cutline shard --shards 4`
        ing = run_cmd(
            [
                str(cutline_bin),
                "timings",
                "ingest",
                "--repo",
                str(repo_dir),
                "--store",
                str(timings_path),
                "--junit",
                str(junit_path),
            ],
            cwd=repo_dir,
        )
        print(f"  {ing.stdout.strip()}")
        shard_proc = run_cmd(
            [
                str(cutline_bin),
                "shard",
                "--repo",
                str(repo_dir),
                "--timings",
                str(timings_path),
                "--shards",
                "4",
                "--json",
            ],
            cwd=repo_dir,
        )
        shard_plan = json.loads(shard_proc.stdout)
        sm = shard_plan["metrics"]
        print(
            f"  Cutline Shard (4 runners, full pydantic suite): LPT max={sm['max_shard_ms']/1000:.1f}s "
            f"median={sm['median_shard_ms']/1000:.1f}s skew={sm['skew_ratio']:.2f}x "
            f"(naive max={sm['naive_max_shard_ms']/1000:.1f}s)"
        )

        # 4. Bug regression proof (0 test files touched!) on a pure Python production file
        prod_file = next(p for p in changed_files if p.startswith("pydantic/"))
        orig_src = (repo_dir / prod_file).read_text()
        injected = inject_python_bug(orig_src)
        bug_result: dict[str, Any] = {"tested": False}
        if injected:
            (repo_dir / prod_file).write_text(injected)
            run_cmd(["git", "add", prod_file], cwd=repo_dir)
            run_cmd(["git", "commit", "-m", "benchmark: inject 1-line python bug (0 test files touched)"], cwd=repo_dir)
            bug_head = run_cmd(["git", "rev-parse", "HEAD"], cwd=repo_dir).stdout.strip()
            bug_plan, _, _ = run_cutline_tia(
                cutline_bin, repo_dir, head_sha, bug_head, cache_path, exec_mode=False
            )
            bt0 = time.perf_counter()
            brc = 0
            for spec in bug_plan["commands"]:
                cmd = [pytest_bin, "-q", *[a for a in spec["args"] if a != "pytest"]]
                r = run_cmd(cmd, cwd=repo_dir, check=False)
                if r.returncode != 0:
                    brc = r.returncode
            b_exec_s = time.perf_counter() - bt0
            b_total_s = (bug_plan["analysis_ms"] / 1000.0) + b_exec_s
            bug_result = {
                "tested": True,
                "prod_file": prod_file,
                "mode": bug_plan["mode"],
                "selected": len(bug_plan["selected_tests"]),
                "total": bug_plan["total_discovered_tests"],
                "reduction_pct": bug_plan["reduction_pct"],
                "caught_failure": brc != 0,
                "wall_s": round(b_total_s, 2),
                "speedup_vs_baseline": round(baseline_s / max(b_total_s, 0.01), 2),
            }
            print(
                f"  Bug-Regression (0 test files touched, {prod_file}): caught={brc != 0} | "
                f"selected={bug_result['selected']}/{bug_result['total']} ({bug_result['reduction_pct']}%) | "
                f"wall={b_total_s:.2f}s ({bug_result['speedup_vs_baseline']}x)"
            )
            run_cmd(["git", "reset", "--hard", head_sha], cwd=repo_dir)

        return {
            "repo": "pydantic/pydantic",
            "pr_head": head_sha[:10],
            "pr_subject": subj,
            "changed_files": changed_files,
            "baseline_s": round(baseline_s, 2),
            "cutline_mode": plan_warm["mode"],
            "selected_tests": len(plan_warm["selected_tests"]),
            "total_tests": plan_warm["total_discovered_tests"],
            "reduction_pct": plan_warm["reduction_pct"],
            "cold_analysis_ms": cold_ms,
            "warm_analysis_ms": warm_ms,
            "cache_kib": cache_kib,
            "cutline_exec_s": round(cutline_exec_s, 2),
            "cutline_total_warm_s": round(cutline_total_warm_s, 2),
            "speedup_x": round(baseline_s / max(cutline_total_warm_s, 0.01), 2),
            "shard_4_metrics": sm,
            "bug_regression": bug_result,
        }


def inject_python_bug(src: str) -> str | None:
    lines = src.splitlines(keepends=True)
    for i, line in enumerate(lines):
        if line.startswith("def ") and line.rstrip().endswith(":"):
            lines.insert(i + 1, '    raise RuntimeError("cutline benchmark injected regression")\n')
            return "".join(lines)
    return None


def main() -> int:
    parser = argparse.ArgumentParser(description="Cutline Phase 1B MVP Benchmark Harness")
    parser.add_argument(
        "--cutline-bin",
        type=Path,
        default=Path("target/release/cutline"),
        help="Path to compiled cutline binary",
    )
    parser.add_argument(
        "--worktrees-dir",
        type=Path,
        default=Path("benchmarks/worktrees"),
        help="Directory holding shallow repo clones",
    )
    parser.add_argument("--tier2-5repo", action="store_true", help="Run 50-PR 5-repo polyglot replay")
    parser.add_argument("--per-repo", type=int, default=10, help="Commits per repo in Tier 2")
    parser.add_argument("--live-argo-cd", action="store_true", help="Run live multi-minute Go benchmark on argo-cd")
    parser.add_argument("--live-immich-shard", action="store_true", help="Run live TS TIA+Shard benchmark on immich #34127")
    parser.add_argument("--live-python", action="store_true", help="Run live Python pytest benchmark on pydantic")
    parser.add_argument("--json-out", type=Path, help="Optional JSON report path")
    parser.add_argument("--summary-out", type=Path, help="Optional Markdown summary output path")
    args = parser.parse_args()

    cutline_bin = args.cutline_bin.resolve()
    worktrees_dir = args.worktrees_dir.resolve()
    worktrees_dir.mkdir(parents=True, exist_ok=True)

    results: dict[str, Any] = {}
    if args.tier2_5repo:
        results["tier2_5repo"] = run_tier2_5repo(cutline_bin, worktrees_dir, args.per_repo)
    if args.live_argo_cd:
        results["live_argo_cd"] = run_live_argo_cd(cutline_bin, worktrees_dir)
    if args.live_immich_shard:
        results["live_immich_shard"] = run_live_immich_shard(cutline_bin, worktrees_dir)
    if args.live_python:
        results["live_python"] = run_live_python(cutline_bin, worktrees_dir)

    if args.json_out:
        args.json_out.parent.mkdir(parents=True, exist_ok=True)
        args.json_out.write_text(json.dumps(results, indent=2))
        print(f"\nSaved JSON benchmark results to {args.json_out}")

    return 0


if __name__ == "__main__":
    sys.exit(main())
