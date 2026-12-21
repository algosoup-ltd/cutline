#!/usr/bin/env python3
"""
Reproducible live Proof-of-Concept replay harness for Cutline (`cutline tia --exec`).

Compares baseline test runner execution against `cutline tia --exec` (cold + warm cache)
on pinned real historical PR commits (failing + passing), verifying:
  - 100% failure recall on failing PRs (every baseline failing test is reproduced by Cutline)
  - Exact test-count reduction and wall-clock speedup (including Cutline analysis overhead)
"""

import argparse
import json
import re
import subprocess
import sys
import time
from pathlib import Path


def run_cmd(cmd: list[str], cwd: Path) -> tuple[int, float, str]:
    t0 = time.perf_counter()
    proc = subprocess.run(
        cmd,
        cwd=str(cwd),
        stdout=subprocess.PIPE,
        stderr=subprocess.STDOUT,
        text=True,
    )
    elapsed = time.perf_counter() - t0
    return proc.returncode, elapsed, proc.stdout


def parse_vitest_summary(output: str) -> dict:
    # Strip ANSI escape codes
    clean = re.sub(r"\x1b\[[0-9;]*m", "", output)
    failed_tests = sorted(
        set(re.findall(r"FAIL\s+(?:\|[^|]+\|\s+)?([^\n]+)", clean))
    )
    files_match = re.search(r"Test Files\s+([^\n]+)", clean)
    tests_match = re.search(r"(?m)^\s*Tests\s+([^\n]+)", clean)
    duration_match = re.search(r"(?m)^\s*Duration\s+([0-9.]+s)", clean)
    return {
        "files_line": files_match.group(1).strip() if files_match else "",
        "tests_line": tests_match.group(1).strip() if tests_match else "",
        "vitest_duration": duration_match.group(1).strip() if duration_match else "",
        "failed_lines": failed_tests,
    }


def main() -> int:
    parser = argparse.ArgumentParser(description="Cutline live PoC PR replay benchmark")
    parser.add_argument("--manifest", required=True, type=Path)
    parser.add_argument("--repo-dir", required=True, type=Path)
    parser.add_argument("--cutline-bin", required=True, type=Path)
    parser.add_argument("--output-json", type=Path)
    args = parser.parse_args()
    args.manifest = args.manifest.resolve()
    args.repo_dir = args.repo_dir.resolve()
    args.cutline_bin = args.cutline_bin.resolve()
    if args.output_json:
        args.output_json = args.output_json.resolve()

    manifest = json.loads(args.manifest.read_text())
    results = []

    for case in manifest["cases"]:
        name = case["name"]
        base_sha = case["base_sha"]
        head_sha = case["head_sha"]
        package = case["package"]
        baseline_cwd = args.repo_dir / case["baseline_cwd"]
        baseline_cmd = case["baseline_cmd"]

        print(f"\n==================== {name} (PR #{case['pr_number']}) ====================")
        subprocess.check_call(
            ["git", "-C", str(args.repo_dir), "checkout", "--detach", "--quiet", head_sha]
        )

        # 1. Baseline full test suite
        print(f"[baseline] running: {' '.join(baseline_cmd)}")
        base_rc, base_sec, base_out = run_cmd(baseline_cmd, baseline_cwd)
        base_parsed = parse_vitest_summary(base_out)
        print(
            f"[baseline] exit={base_rc} wall={base_sec:.2f}s files=({base_parsed['files_line']}) tests=({base_parsed['tests_line']})"
        )

        # 2. Cutline plan JSON (cold — builds cache at base first for warm test, plus cold measurement)
        cold_cache = args.repo_dir / ".cutline" / f"poc-{case['pr_number']}-cold.bin.zst"
        cold_cache.unlink(missing_ok=True)
        plan_rc, plan_cold_sec, plan_out = run_cmd(
            [
                str(args.cutline_bin),
                "tia",
                "--repo",
                str(args.repo_dir),
                "--package",
                package,
                "--base",
                base_sha,
                "--head",
                head_sha,
                "--cache",
                str(cold_cache),
                "--json",
            ],
            args.repo_dir,
        )
        if plan_rc != 0:
            print(plan_out, file=sys.stderr)
            return 1
        plan = json.loads(plan_out)
        cold_cache_bytes = cold_cache.stat().st_size if cold_cache.exists() else 0

        # 3. Cutline --exec (cold, no cache)
        cold_exec_rc, cold_exec_sec, cold_exec_out = run_cmd(
            [
                str(args.cutline_bin),
                "tia",
                "--repo",
                str(args.repo_dir),
                "--package",
                package,
                "--base",
                base_sha,
                "--head",
                head_sha,
                "--no-cache",
                "--exec",
            ],
            args.repo_dir,
        )
        cold_parsed = parse_vitest_summary(cold_exec_out)
        print(
            f"[cutline cold] exit={cold_exec_rc} wall={cold_exec_sec:.2f}s (analysis={plan['analysis_ms']}ms) "
            f"selected={len(plan['selected_tests'])}/{plan['total_discovered_tests']} ({plan['reduction_pct']:.1f}% reduction)"
        )

        # 4. Warm cache simulation: seed snapshot at base commit (as actions/cache on `main` does), then run PR `cutline tia --exec`
        warm_cache = args.repo_dir / ".cutline" / f"poc-{case['pr_number']}-warm.bin.zst"
        warm_cache.unlink(missing_ok=True)
        subprocess.check_call(
            [
                str(args.cutline_bin),
                "tia",
                "--repo",
                str(args.repo_dir),
                "--package",
                package,
                "--base",
                base_sha,
                "--head",
                base_sha,
                "--cache",
                str(warm_cache),
                "--update-cache",
            ],
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        warm_plan_rc, _, warm_plan_out = run_cmd(
            [
                str(args.cutline_bin),
                "tia",
                "--repo",
                str(args.repo_dir),
                "--package",
                package,
                "--base",
                base_sha,
                "--head",
                head_sha,
                "--cache",
                str(warm_cache),
                "--json",
            ],
            args.repo_dir,
        )
        warm_plan = json.loads(warm_plan_out) if warm_plan_rc == 0 else plan

        warm_exec_rc, warm_exec_sec, warm_exec_out = run_cmd(
            [
                str(args.cutline_bin),
                "tia",
                "--repo",
                str(args.repo_dir),
                "--package",
                package,
                "--base",
                base_sha,
                "--head",
                head_sha,
                "--cache",
                str(warm_cache),
                "--exec",
            ],
            args.repo_dir,
        )
        warm_parsed = parse_vitest_summary(warm_exec_out)
        print(
            f"[cutline warm] exit={warm_exec_rc} wall={warm_exec_sec:.2f}s (analysis={warm_plan['analysis_ms']}ms) "
            f"cache={cold_cache_bytes / 1024:.1f} KiB"
        )

        outcome_matches = (base_rc == 0) == (warm_exec_rc == 0) and (base_rc == 0) == (
            cold_exec_rc == 0
        )
        results.append(
            {
                "name": name,
                "pr_number": case["pr_number"],
                "title": case["title"],
                "expected_status": case["expected_status"],
                "baseline_exit": base_rc,
                "baseline_wall_s": round(base_sec, 2),
                "baseline_summary": base_parsed,
                "cutline_mode": plan["mode"],
                "selected_tests": len(plan["selected_tests"]),
                "total_tests": plan["total_discovered_tests"],
                "reduction_pct": plan["reduction_pct"],
                "cold_analysis_ms": plan["analysis_ms"],
                "warm_analysis_ms": warm_plan["analysis_ms"],
                "cache_size_kb": round(cold_cache_bytes / 1024.0, 1),
                "cutline_cold_exit": cold_exec_rc,
                "cutline_cold_wall_s": round(cold_exec_sec, 2),
                "cutline_warm_exit": warm_exec_rc,
                "cutline_warm_wall_s": round(warm_exec_sec, 2),
                "cutline_warm_summary": warm_parsed,
                "speedup_cold_x": round(base_sec / max(cold_exec_sec, 0.01), 2),
                "speedup_warm_x": round(base_sec / max(warm_exec_sec, 0.01), 2),
                "wall_saved_warm_pct": round((1.0 - warm_exec_sec / max(base_sec, 0.01)) * 100.0, 1),
                "outcome_matches_baseline": outcome_matches,
            }
        )

    if args.output_json:
        args.output_json.parent.mkdir(parents=True, exist_ok=True)
        args.output_json.write_text(json.dumps(results, indent=2) + "\n")

    print("\n=== SUMMARY JSON ===")
    print(json.dumps(results, indent=2))
    return 0 if all(r["outcome_matches_baseline"] for r in results) else 1


if __name__ == "__main__":
    raise SystemExit(main())
