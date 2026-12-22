#!/usr/bin/env python3
"""Cutline Configurable, Reproducible Benchmark Harness (`just benchmark`).

Subcommands:
  lock --config <toml>
      Resolves each configured repository's target PR `(base, head, label)` commits
      into a pinned lockfile (`benchmarks/locks/<suite>.lock.json`) so future upgrades
      of Cutline benchmark against the exact same PR set.

  run --config <toml> [--from-snapshot <prev.json>] [--out <path>] [--binary <path>]
      Runs `cutline matrix` across every configured repository and PR, capturing exact
      commands executed, full `2^k` ablation reports, Cutline git SHA/version, config &
      lockfile hashes, aggregate summary, and automatic trend diff vs the prior run.

  diff <old.json> <new.json> [--fail-on-regression]
      Prints aggregate and per-repo metric deltas between two saved benchmark snapshots,
      flagging any `config_hash` or `lockfile_hash` mismatch so apples-to-oranges runs
      are never mistaken for engine regressions or improvements.
"""

from __future__ import annotations

import argparse
import concurrent.futures
import datetime as dt
import fcntl
import hashlib
import json
import os
import platform
import statistics
import subprocess
import sys
import tempfile
import threading
import time
import tomllib
from pathlib import Path
from typing import Any

from live_ui import LiveProgressTracker

SCHEMA_VERSION = 2
REPO_ROOT = Path(__file__).resolve().parent.parent
CACHE_ROOT = REPO_ROOT / ".cutline-bench-cache"
DEFAULT_RUNS_DIR = REPO_ROOT / "benchmarks" / "results" / "runs"


def run_cmd(
    cmd: list[str],
    cwd: Path | None = None,
    check: bool = True,
) -> subprocess.CompletedProcess[str]:
    return subprocess.run(
        cmd,
        cwd=str(cwd) if cwd else None,
        check=check,
        text=True,
        capture_output=True,
    )


def canonical_sha256(obj: Any) -> str:
    payload = json.dumps(obj, sort_keys=True, separators=(",", ":")).encode("utf-8")
    return hashlib.sha256(payload).hexdigest()


def load_config(config_path: Path) -> tuple[dict[str, Any], str]:
    raw_bytes = config_path.read_bytes()
    cfg = tomllib.loads(raw_bytes.decode("utf-8"))
    if "suite" not in cfg or "name" not in cfg["suite"]:
        raise SystemExit(f"error: {config_path} missing [suite].name")
    if "repos" not in cfg or not cfg["repos"]:
        raise SystemExit(f"error: {config_path} must define at least one [[repos]] entry")
    seen_ids: set[str] = set()
    for rc in cfg["repos"]:
        rid = rc.get("id")
        if not rid or not isinstance(rid, str):
            raise SystemExit(f"error: every [[repos]] entry in {config_path} requires a string 'id'")
        if rid in seen_ids:
            raise SystemExit(f"error: duplicate repo id '{rid}' in {config_path}")
        seen_ids.add(rid)
    return cfg, canonical_sha256(cfg)


def get_cutline_metadata(binary_path: Path) -> dict[str, Any]:
    sha = run_cmd(["git", "rev-parse", "HEAD"], cwd=REPO_ROOT).stdout.strip()
    short_sha = sha[:10]
    dirty = bool(run_cmd(["git", "status", "--porcelain"], cwd=REPO_ROOT).stdout.strip())
    bin_ver = run_cmd([str(binary_path), "--version"]).stdout.strip()
    rustc_ver = run_cmd(["rustc", "--version"]).stdout.strip()
    return {
        "binary_path": str(binary_path.relative_to(REPO_ROOT))
        if binary_path.is_relative_to(REPO_ROOT)
        else str(binary_path),
        "binary_version": bin_ver,
        "git_sha": sha,
        "git_short_sha": short_sha,
        "git_dirty": dirty,
        "rustc_version": rustc_ver,
    }


def ensure_repo_checkout(repo_cfg: dict[str, Any], needed_prs: int) -> Path:
    if "local_path" in repo_cfg:
        local = Path(repo_cfg["local_path"])
        resolved = local if local.is_absolute() else (REPO_ROOT / local).resolve()
        if not resolved.exists():
            raise RuntimeError(f"local_path does not exist: {resolved}")
        return resolved

    github_slug = repo_cfg["github"]
    slug_key = github_slug.replace("/", "__")
    dest = CACHE_ROOT / "repos" / slug_key
    dest.parent.mkdir(parents=True, exist_ok=True)
    depth = max(needed_prs * 4 + 15, 60)
    expected_url = f"https://github.com/{github_slug}.git"

    if not (dest / ".git").exists():
        print(f"[bench] cloning {github_slug} (depth={depth}) -> {dest}", file=sys.stderr, flush=True)
        run_cmd(["git", "clone", "--depth", str(depth), "--no-tags", expected_url, str(dest)])
    else:
        remote_res = run_cmd(["git", "remote", "get-url", "origin"], cwd=dest, check=False)
        actual_url = remote_res.stdout.strip()
        if actual_url and github_slug not in actual_url:
            raise RuntimeError(
                f"cached repo at {dest} points to '{actual_url}', expected '{expected_url}'"
            )
        # Ensure we have enough commit history if config PR count grew.
        count_res = run_cmd(["git", "rev-list", "--count", "HEAD"], cwd=dest, check=False)
        have = int(count_res.stdout.strip()) if count_res.returncode == 0 else 0
        if have < needed_prs + 5:
            print(f"[bench] deepening {github_slug} to depth={depth}", file=sys.stderr)
            run_cmd(["git", "fetch", "--depth", str(depth), "origin"], cwd=dest)
    return dest


def resolve_recent_commits(repo_dir: Path, limit: int) -> list[dict[str, str]]:
    res = run_cmd(
        ["git", "log", "--no-merges", f"-n{limit + 20}", "--format=%P|%H|%s"],
        cwd=repo_dir,
    )
    commits: list[dict[str, str]] = []
    for line in res.stdout.splitlines():
        parts = line.split("|", 2)
        if len(parts) != 3:
            continue
        parents, head, subj = parts
        parent_list = parents.split()
        if not parent_list:
            continue
        commits.append(
            {
                "base": parent_list[0],
                "head": head,
                "label": subj.strip(),
            }
        )
        if len(commits) >= limit:
            break
    # Order chronologically oldest -> newest so incremental ancestor cache walks forward naturally!
    commits.reverse()
    return commits


def ensure_commits_present(repo_dir: Path, commits: list[dict[str, str]], github_slug: str | None) -> None:
    missing: list[str] = []
    for entry in commits:
        for sha in (entry["base"], entry["head"]):
            res = run_cmd(["git", "cat-file", "-e", f"{sha}^{{commit}}"], cwd=repo_dir, check=False)
            if res.returncode != 0:
                missing.append(sha)
    if missing and github_slug:
        print(
            f"[bench] fetching {len(missing)} pinned commit(s) for {github_slug}...",
            file=sys.stderr,
        )
        run_cmd(["git", "fetch", "--depth=200", "origin"], cwd=repo_dir, check=False)
        for sha in set(missing):
            run_cmd(["git", "fetch", "--depth=2", "origin", sha], cwd=repo_dir, check=False)


def cmd_lock(args: argparse.Namespace) -> int:
    config_path = Path(args.config).resolve()
    cfg, cfg_hash = load_config(config_path)
    suite = cfg["suite"]
    defaults = cfg.get("defaults", {})
    lock_rel = suite.get("lockfile", f"benchmarks/locks/{suite['name']}.lock.json")
    lock_path = REPO_ROOT / lock_rel

    locked_repos: dict[str, list[dict[str, str]]] = {}

    def lock_one(repo_cfg: dict[str, Any]) -> tuple[str, list[dict[str, str]]]:
        repo_id = repo_cfg["id"]
        prs = int(repo_cfg.get("prs", defaults.get("prs_per_repo", 10)))
        repo_dir = ensure_repo_checkout(repo_cfg, prs)
        if "commits" in repo_cfg and repo_cfg["commits"]:
            resolved_explicit = []
            for c in repo_cfg["commits"]:
                base_sha = run_cmd(
                    ["git", "rev-parse", "--verify", f"{c['base']}^{{commit}}"], cwd=repo_dir
                ).stdout.strip()
                head_sha = run_cmd(
                    ["git", "rev-parse", "--verify", f"{c['head']}^{{commit}}"], cwd=repo_dir
                ).stdout.strip()
                resolved_explicit.append(
                    {
                        "base": base_sha,
                        "head": head_sha,
                        "label": c.get("label", f"{base_sha[:8]}..{head_sha[:8]}"),
                    }
                )
            return repo_id, resolved_explicit

        commits = resolve_recent_commits(repo_dir, prs)
        if not commits:
            raise RuntimeError(f"failed resolving commits for {repo_id}")
        return repo_id, commits

    clone_workers = min(6, max(1, len(cfg["repos"])))
    done_count = 0
    total_repos = len(cfg["repos"])
    with concurrent.futures.ThreadPoolExecutor(max_workers=clone_workers) as pool:
        futures = {pool.submit(lock_one, rc): rc["id"] for rc in cfg["repos"]}
        for fut in concurrent.futures.as_completed(futures):
            repo_id, commits = fut.result()
            locked_repos[repo_id] = commits
            done_count += 1
            print(
                f"[bench lock {done_count}/{total_repos}] {repo_id}: locked {len(commits)} commits",
                file=sys.stderr,
                flush=True,
            )
    # Preserve config ordering deterministically in lockfile.
    locked_repos = {rc["id"]: locked_repos[rc["id"]] for rc in cfg["repos"]}

    lock_doc = {
        "schema_version": SCHEMA_VERSION,
        "suite_name": suite["name"],
        "config_path": str(config_path.relative_to(REPO_ROOT))
        if config_path.is_relative_to(REPO_ROOT)
        else str(config_path),
        "config_hash": cfg_hash,
        "locked_at_utc": dt.datetime.now(dt.timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ"),
        "repos": locked_repos,
    }
    lock_path.parent.mkdir(parents=True, exist_ok=True)
    lock_path.write_text(json.dumps(lock_doc, indent=2) + "\n", encoding="utf-8")
    print(f"Wrote commit lockfile -> {lock_path} ({sum(len(v) for v in locked_repos.values())} total PRs)")
    return 0


def run_single_repo(
    binary_path: Path,
    suite_name: str,
    runs_dir: Path,
    defaults: dict[str, Any],
    repo_cfg: dict[str, Any],
    pinned_commits: list[dict[str, str]] | None,
    goals_override: list[str] | None = None,
    resume: bool = False,
    tracker: LiveProgressTracker | None = None,
) -> dict[str, Any]:
    repo_id = repo_cfg["id"]
    prs = int(repo_cfg.get("prs", defaults.get("prs_per_repo", 10)))
    mode = repo_cfg.get("mode", defaults.get("mode", "replay"))
    modules = repo_cfg.get("modules", defaults.get("modules", ["scope", "tia", "shard"]))
    goals = goals_override if goals_override is not None else repo_cfg.get("goals", defaults.get("goals"))
    combos = repo_cfg.get("combos", defaults.get("combos"))
    all_combos = bool(repo_cfg.get("all_combos", defaults.get("all_combos", False)))
    shards = str(repo_cfg.get("shards", defaults.get("shards", "auto")))
    target_seconds = int(repo_cfg.get("target_seconds", defaults.get("target_seconds", 180)))
    boot_seconds = int(repo_cfg.get("boot_seconds", defaults.get("boot_seconds", 45)))
    boulder_ratio = float(repo_cfg.get("boulder_ratio", defaults.get("boulder_ratio", 1.25)))
    max_runs = int(repo_cfg.get("max_runs", defaults.get("max_runs", 500)))
    package = repo_cfg.get("package")
    timings_file = repo_cfg.get("timings_file")

    repo_dir = ensure_repo_checkout(repo_cfg, prs)
    if pinned_commits is not None:
        commits = pinned_commits
        ensure_commits_present(repo_dir, commits, repo_cfg.get("github"))
    elif "commits" in repo_cfg and repo_cfg["commits"]:
        commits = repo_cfg["commits"]
        ensure_commits_present(repo_dir, commits, repo_cfg.get("github"))
    else:
        commits = resolve_recent_commits(repo_dir, prs)

    # Fresh per-run graph cache in `.cutline-bench-cache/graphs` so PR 1 measures true cold build
    # and PRs 2..N measure real ancestor incremental cache hits without mutating the target repo!
    graph_cache = CACHE_ROOT / "graphs" / f"{suite_name}_{repo_id}_{os.getpid()}.bin.zst"
    graph_cache.parent.mkdir(parents=True, exist_ok=True)
    if graph_cache.exists():
        graph_cache.unlink()

    checkpoint_path = runs_dir / "checkpoints" / f"{repo_id}.jsonl"
    checkpoint_path.parent.mkdir(parents=True, exist_ok=True)
    if not resume and checkpoint_path.exists():
        checkpoint_path.unlink()

    with tempfile.NamedTemporaryFile(mode="w", suffix=".json", delete=False, encoding="utf-8") as tf:
        json.dump(commits, tf, indent=2)
        commits_file = Path(tf.name)

    cmd = [
        str(binary_path),
        "matrix",
        "--repo",
        str(repo_dir),
        "--repo-id",
        repo_id,
        "--commits-file",
        str(commits_file),
        "--modules",
        ",".join(modules),
        "--mode",
        mode,
        "--shards",
        shards,
        "--target-seconds",
        str(target_seconds),
        "--boot-seconds",
        str(boot_seconds),
        "--boulder-ratio",
        str(boulder_ratio),
        "--cache",
        str(graph_cache),
        "--checkpoint-file",
        str(checkpoint_path),
        "--stream-events",
        "--max-runs",
        str(max_runs),
        "--json",
    ]
    if goals:
        cmd.extend(["--goals", ",".join(goals)])
    elif combos:
        cmd.extend(["--combos", ",".join(combos)])
    elif all_combos:
        cmd.append("--all-combos")
    if package:
        cmd.extend(["--package", str(package)])
    if timings_file:
        t_path = Path(timings_file)
        if not t_path.is_absolute():
            t_path = REPO_ROOT / t_path
        cmd.extend(["--timings", str(t_path)])

    started = time.perf_counter()
    stderr_lines: list[str] = []
    stdout_chunks: list[str] = []
    try:
        proc = subprocess.Popen(
            cmd,
            cwd=str(REPO_ROOT),
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            bufsize=1,
        )

        def _drain_stdout() -> None:
            assert proc.stdout is not None
            stdout_chunks.append(proc.stdout.read())

        stdout_thread = threading.Thread(target=_drain_stdout, daemon=True)
        stdout_thread.start()

        assert proc.stderr is not None
        for raw_line in proc.stderr:
            stripped = raw_line.strip()
            if stripped.startswith("{") and "\"event\":\"pr_done\"" in stripped:
                try:
                    evt = json.loads(stripped)
                    if tracker is not None:
                        tracker.on_pr_done(
                            repo_id=evt.get("repo_id", repo_id),
                            index=int(evt.get("index", 0)),
                            total=int(evt.get("total", len(commits))),
                            resumed=bool(evt.get("resumed", False)),
                            record=evt.get("record", {}),
                        )
                    continue
                except json.JSONDecodeError:
                    pass
            stderr_lines.append(raw_line)

        proc.wait()
        stdout_thread.join()
        returncode = proc.returncode
        stdout_text = "".join(stdout_chunks)
        stderr_text = "".join(stderr_lines)
    finally:
        commits_file.unlink(missing_ok=True)
        if graph_cache.exists():
            cache_final_bytes = graph_cache.stat().st_size
            graph_cache.unlink(missing_ok=True)
        else:
            cache_final_bytes = None
    elapsed_ms = round((time.perf_counter() - started) * 1000)

    if returncode != 0:
        raise RuntimeError(
            f"cutline matrix failed for '{repo_id}' (exit {returncode}):\n{stderr_text}"
        )

    matrix_report = json.loads(stdout_text)
    return {
        "repo_id": repo_id,
        "source": repo_cfg.get("github") or repo_cfg.get("local_path"),
        "mode": mode,
        "prs_requested": len(commits),
        "matrix_cli_command": cmd,
        "invocation_duration_ms": elapsed_ms,
        "final_cache_bytes": cache_final_bytes,
        "matrix_report": matrix_report,
    }


def compute_aggregate(repo_results: list[dict[str, Any]]) -> dict[str, Any]:
    total_prs = 0
    total_commands = 0
    tia_reductions: list[float] = []
    tia_selected_reductions: list[float] = []
    scope_pkg_reductions: list[float] = []
    scope_skippable_prs = 0
    scope_cells = 0
    scope_fallbacks = 0
    full_fallbacks = 0
    pkg_fallbacks = 0
    warm_analysis_ms: list[int] = []
    cache_kib_vals: list[float] = []
    live_shard_skews: list[float] = []
    boulder_splits = 0
    cache_hits = 0
    tia_cells = 0
    live_failing_total = 0
    live_failing_caught = 0
    coedited_recalls: list[float] = []
    disqualified_repos: list[str] = []
    total_errors = 0
    measured_live_repos = 0
    static_only_repos = 0

    for rr in repo_results:
        rep = rr["matrix_report"]
        prov = rep.get("timing_provenance", "static_only")
        if prov == "measured_live":
            measured_live_repos += 1
        else:
            static_only_repos += 1
        if rep.get("disqualified_combos"):
            disqualified_repos.append(rr["repo_id"])
        if rr.get("final_cache_bytes") is not None:
            cache_kib_vals.append(round(rr["final_cache_bytes"] / 1024.0, 2))
        for pr in rep["prs"]:
            total_prs += 1
            cells = pr["cells"]
            for cell in cells.values():
                total_commands += len(cell.get("commands_executed", []))
                if cell.get("error"):
                    total_errors += 1
            scope_cell = cells.get("scope") or cells.get("time")
            if scope_cell is not None:
                sc = scope_cell
                scope_cells += 1
                if sc.get("package_reduction_pct") is not None:
                    scope_pkg_reductions.append(sc["package_reduction_pct"])
                if sc.get("should_run_ci") is False:
                    scope_skippable_prs += 1
                if sc.get("scope_mode") == "full_fallback":
                    scope_fallbacks += 1
            tia_cell = cells.get("tia") or cells.get("time")
            if tia_cell is not None:
                c = tia_cell
                tia_cells += 1
                tia_reductions.append(c["reduction_pct"])
                mode_s = c.get("selection_mode")
                if mode_s == "selected":
                    tia_selected_reductions.append(c["reduction_pct"])
                elif mode_s == "full_fallback":
                    full_fallbacks += 1
                elif mode_s == "package_fallback":
                    pkg_fallbacks += 1
                if c.get("cache_hit"):
                    cache_hits += 1
                    warm_analysis_ms.append(c["analysis_ms"])
                if c.get("baseline_failed"):
                    live_failing_total += 1
                    if c.get("combo_failed"):
                        live_failing_caught += 1
                elif rep["mode"] == "replay" and c.get("recall_pct") is not None:
                    coedited_recalls.append(c["recall_pct"])
            shard_cell = (
                cells.get("scope+tia+shard")
                or cells.get("tia+shard")
                or cells.get("shard")
            )
            if shard_cell:
                if shard_cell.get("predicted_skew_ratio") is not None:
                    live_shard_skews.append(shard_cell["predicted_skew_ratio"])
                boulder_splits += len(shard_cell.get("split_boulder_files", []))

    def avg(vals: list[float]) -> float:
        return round(sum(vals) / len(vals), 1) if vals else 0.0

    return {
        "repos_evaluated": len(repo_results),
        "static_only_repos": static_only_repos,
        "measured_live_repos": measured_live_repos,
        "total_prs_evaluated": total_prs,
        "total_commands_recorded": total_commands,
        "avg_tia_reduction_all_prs_pct": avg(tia_reductions),
        "avg_tia_reduction_selected_prs_pct": avg(tia_selected_reductions),
        "avg_scope_package_reduction_pct": avg(scope_pkg_reductions) if scope_pkg_reductions else None,
        "scope_skippable_pr_rate_pct": round((scope_skippable_prs / scope_cells) * 100.0, 1)
        if scope_cells
        else None,
        "scope_fallback_rate_pct": round((scope_fallbacks / scope_cells) * 100.0, 1)
        if scope_cells
        else None,
        "full_fallback_rate_pct": round((full_fallbacks / tia_cells) * 100.0, 1) if tia_cells else 0.0,
        "package_fallback_rate_pct": round((pkg_fallbacks / tia_cells) * 100.0, 1) if tia_cells else 0.0,
        "cache_hit_rate_pct": round((cache_hits / tia_cells) * 100.0, 1) if tia_cells else 0.0,
        "median_warm_analysis_ms": int(statistics.median(warm_analysis_ms)) if warm_analysis_ms else 0,
        "median_cache_kib": round(statistics.median(cache_kib_vals), 1) if cache_kib_vals else 0.0,
        "avg_live_shard_skew_ratio": round(sum(live_shard_skews) / len(live_shard_skews), 2)
        if live_shard_skews
        else None,
        "total_boulder_splits": boulder_splits,
        "live_failing_prs_total": live_failing_total,
        "live_failing_prs_caught": live_failing_caught,
        "live_failing_recall_pct": round((live_failing_caught / live_failing_total) * 100.0, 1)
        if live_failing_total
        else None,
        "coedited_recall_pct": avg(coedited_recalls) if coedited_recalls else None,
        "total_errors": total_errors,
        "disqualified_repos": disqualified_repos,
    }


def find_previous_snapshot(runs_dir: Path, exclude_path: Path | None = None) -> Path | None:
    if not runs_dir.exists():
        return None
    candidates = sorted(
        p
        for p in runs_dir.glob("*.json")
        if p.name not in ("latest.json", "progress.json")
        and (exclude_path is None or p.resolve() != exclude_path.resolve())
    )
    for cand in reversed(candidates):
        try:
            doc = json.loads(cand.read_text(encoding="utf-8"))
            if isinstance(doc, dict) and "config" in doc and "repos" in doc and "aggregate" in doc:
                return cand
        except Exception:
            continue
    return None


def evaluated_corpus_hash(doc: dict[str, Any]) -> str:
    """Computes a canonical hash over the exact evaluated (repo_id, source, mode, base_sha, head_sha) tuples."""
    corpus: list[dict[str, Any]] = []
    for rr in sorted(doc.get("repos", []), key=lambda r: r["repo_id"]):
        prs = [
            {"base": p["base_sha"], "head": p["head_sha"]}
            for p in rr["matrix_report"]["prs"]
        ]
        corpus.append(
            {
                "repo_id": rr["repo_id"],
                "source": rr.get("source"),
                "mode": rr.get("mode"),
                "prs": prs,
            }
        )
    return canonical_sha256(corpus)


def atomic_write_json(path: Path, doc: dict[str, Any]) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    payload = json.dumps(doc, indent=2) + "\n"
    fd, tmp_name = tempfile.mkstemp(prefix=f".{path.name}.", suffix=".tmp", dir=str(path.parent))
    try:
        with os.fdopen(fd, "w", encoding="utf-8") as fh:
            fh.write(payload)
            fh.flush()
            os.fsync(fh.fileno())
        os.replace(tmp_name, path)
    except Exception:
        Path(tmp_name).unlink(missing_ok=True)
        raise


def compute_diff_report(old_doc: dict[str, Any], new_doc: dict[str, Any]) -> dict[str, Any]:
    same_config = old_doc["config"]["config_hash"] == new_doc["config"]["config_hash"]
    old_corpus = old_doc["config"].get("evaluated_corpus_hash") or evaluated_corpus_hash(old_doc)
    new_corpus = new_doc["config"].get("evaluated_corpus_hash") or evaluated_corpus_hash(new_doc)
    same_corpus = old_corpus == new_corpus
    old_lock = old_doc["config"].get("lockfile_hash")
    new_lock = new_doc["config"].get("lockfile_hash")
    same_lock = same_corpus and (old_lock is not None and old_lock == new_lock)

    oa = old_doc["aggregate"]
    na = new_doc["aggregate"]
    metric_keys = [
        ("avg_tia_reduction_all_prs_pct", "%"),
        ("avg_tia_reduction_selected_prs_pct", "%"),
        ("avg_scope_package_reduction_pct", "%"),
        ("full_fallback_rate_pct", "%"),
        ("package_fallback_rate_pct", "%"),
        ("cache_hit_rate_pct", "%"),
        ("median_warm_analysis_ms", "ms"),
        ("median_cache_kib", "KiB"),
        ("avg_live_shard_skew_ratio", "x"),
        ("total_errors", ""),
    ]
    agg_deltas: dict[str, dict[str, Any]] = {}
    for key, unit in metric_keys:
        ov = oa.get(key, 0)
        nv = na.get(key, 0)
        delta = round(nv - ov, 2) if isinstance(ov, (int, float)) and isinstance(nv, (int, float)) else None
        agg_deltas[key] = {"old": ov, "new": nv, "delta": delta, "unit": unit}

    old_repos = {r["repo_id"]: r for r in old_doc["repos"]}
    new_repos = {r["repo_id"]: r for r in new_doc["repos"]}
    per_repo_deltas: dict[str, dict[str, Any]] = {}
    for rid in sorted(set(old_repos) | set(new_repos)):
        if rid not in old_repos or rid not in new_repos:
            per_repo_deltas[rid] = {"status": "added" if rid in new_repos else "removed"}
            continue
        o_tia = next((row for row in old_repos[rid]["matrix_report"]["summary_rows"] if row["combo"] == "tia"), None)
        n_tia = next((row for row in new_repos[rid]["matrix_report"]["summary_rows"] if row["combo"] == "tia"), None)
        if o_tia and n_tia:
            per_repo_deltas[rid] = {
                "status": "compared",
                "avg_reduction_pct": {
                    "old": o_tia["avg_reduction_pct"],
                    "new": n_tia["avg_reduction_pct"],
                    "delta": round(n_tia["avg_reduction_pct"] - o_tia["avg_reduction_pct"], 1),
                },
                "full_fallback_rate_pct": {
                    "old": o_tia["full_fallback_rate_pct"],
                    "new": n_tia["full_fallback_rate_pct"],
                    "delta": round(n_tia["full_fallback_rate_pct"] - o_tia["full_fallback_rate_pct"], 1),
                },
                "median_analysis_ms": {
                    "old": o_tia["median_analysis_ms"],
                    "new": n_tia["median_analysis_ms"],
                    "delta": n_tia["median_analysis_ms"] - o_tia["median_analysis_ms"],
                },
            }

    return {
        "old_run_id": old_doc["run_id"],
        "new_run_id": new_doc["run_id"],
        "old_cutline_sha": old_doc["cutline"]["git_short_sha"],
        "new_cutline_sha": new_doc["cutline"]["git_short_sha"],
        "config_hash_match": same_config,
        "corpus_hash_match": same_corpus,
        "lockfile_hash_match": same_lock,
        "aggregate_deltas": agg_deltas,
        "per_repo_deltas": per_repo_deltas,
    }


def print_run_summary(doc: dict[str, Any], out_path: Path) -> None:
    agg = doc["aggregate"]
    print(f"\n=== Cutline Benchmark Snapshot: {doc['suite_name']} ({doc['run_id']}) ===")
    print(
        f"Cutline: {doc['cutline']['binary_version']} @ {doc['cutline']['git_short_sha']}"
        f"{' (dirty)' if doc['cutline']['git_dirty'] else ''} | "
        f"config_hash={doc['config']['config_hash'][:12]} | "
        f"lock_hash={(doc['config']['lockfile_hash'] or 'UNLOCKED')[:12]}"
    )
    pkg_skip_s = (
        f"{agg['avg_scope_package_reduction_pct']:.1f}%"
        if agg.get("avg_scope_package_reduction_pct") is not None
        else "—"
    )
    skew_s = (
        f"{agg['avg_live_shard_skew_ratio']:.2f}x (live)"
        if agg.get("avg_live_shard_skew_ratio") is not None
        else "— (static_only)"
    )
    recall_s = (
        f"{agg['coedited_recall_pct']:.1f}%"
        if agg.get("coedited_recall_pct") is not None
        else "n/a"
    )
    print(
        f"Overall: {agg['repos_evaluated']} repos ({agg.get('static_only_repos', 0)} static, {agg.get('measured_live_repos', 0)} live exec), "
        f"{agg['total_prs_evaluated']} PRs | "
        f"TIA Skip={agg['avg_tia_reduction_all_prs_pct']:.1f}% (sel {agg['avg_tia_reduction_selected_prs_pct']:.1f}%) | "
        f"Scope Pkg Skip={pkg_skip_s} | "
        f"FullFB={agg['full_fallback_rate_pct']:.1f}% PkgFB={agg['package_fallback_rate_pct']:.1f}% | "
        f"Recall={recall_s} | CacheHit={agg['cache_hit_rate_pct']:.1f}% WarmMed={agg['median_warm_analysis_ms']}ms | "
        f"Skew={skew_s} | Errors={agg['total_errors']}"
    )
    print("\n| Repo | Provenance | PRs | Primary Target | Baseline Avg | Cutline Avg | Speedup | Compute Saved | Tests Skipped | Packages Skipped | Warm Analysis |")
    print("|---|---|---:|---|---:|---:|---:|---:|---:|---:|---:|")
    for rr in doc["repos"]:
        rep = rr["matrix_report"]
        prov = rep.get("timing_provenance", "static_only")
        rows_by_name = {r["combo"]: r for r in rep["summary_rows"]}
        base_row = rows_by_name.get("baseline")
        primary_name = (
            "time"
            if "time" in rows_by_name
            else (rep.get("safe_winner") or ("tia" if "tia" in rows_by_name else next((k for k in rows_by_name if k != "baseline"), "baseline")))
        )
        prim = rows_by_name.get(primary_name)
        scope_row = rows_by_name.get("scope") or prim
        if prim:
            b_wall = (
                f"{base_row['mean_wall_clock_ms']/1000.0:.2f}s"
                if base_row and base_row.get("mean_wall_clock_ms") is not None
                else "—"
            )
            p_wall = (
                f"{prim['mean_wall_clock_ms']/1000.0:.2f}s"
                if prim.get("mean_wall_clock_ms") is not None
                else "—"
            )
            spd = (
                f"{prim['wall_clock_speedup_vs_baseline']:.2f}x"
                if prim.get("wall_clock_speedup_vs_baseline") is not None
                else "—"
            )
            comp = (
                f"{prim['compute_saved_pct']:+.1f}%"
                if prim.get("compute_saved_pct") is not None
                else "—"
            )
            pkg_s = (
                f"{scope_row['avg_package_reduction_pct']:.1f}%"
                if scope_row and scope_row.get("avg_package_reduction_pct") is not None
                else "—"
            )
            print(
                f"| `{rr['repo_id']}` | `{prov}` | `{prim['prs_evaluated']}` | `{primary_name}` | "
                f"`{b_wall}` | `{p_wall}` | `{spd}` | `{comp}` | "
                f"`{prim['avg_reduction_pct']:.1f}%` | `{pkg_s}` | `{prim['median_analysis_ms']}ms` |"
            )
    print(f"\nSaved versioned JSON snapshot -> {out_path}")


def print_diff_summary(diff: dict[str, Any]) -> None:
    print(
        f"\n=== Benchmark Trend Diff: {diff['old_run_id']} ({diff['old_cutline_sha']}) "
        f"-> {diff['new_run_id']} ({diff['new_cutline_sha']}) ==="
    )
    if not diff["config_hash_match"] or not diff.get("corpus_hash_match", diff["lockfile_hash_match"]):
        print(
            "WARNING: config or evaluated PR corpus changed between runs! "
            f"(config_match={diff['config_hash_match']}, corpus_match={diff.get('corpus_hash_match')}, lock_match={diff['lockfile_hash_match']})"
        )
    print("\n| Metric | Old | New | Delta |")
    print("|---|---:|---:|---:|")
    for key, entry in diff["aggregate_deltas"].items():
        u = entry["unit"]
        d = entry["delta"]
        sign = "+" if isinstance(d, (int, float)) and d > 0 else ""
        print(f"| `{key}` | `{entry['old']}{u}` | `{entry['new']}{u}` | `{sign}{d}{u}` |")

    if diff["per_repo_deltas"]:
        print("\n| Repo | Reduction Delta | Full FB Delta | Median Analysis Delta |")
        print("|---|---:|---:|---:|")
        for rid, entry in diff["per_repo_deltas"].items():
            if entry.get("status") != "compared":
                print(f"| `{rid}` | `{entry.get('status')}` | — | — |")
                continue
            r_d = entry["avg_reduction_pct"]["delta"]
            f_d = entry["full_fallback_rate_pct"]["delta"]
            a_d = entry["median_analysis_ms"]["delta"]
            print(
                f"| `{rid}` | `{r_d:+.1f}%` | `{f_d:+.1f}%` | `{a_d:+d}ms` |"
            )


def cmd_run(args: argparse.Namespace) -> int:
    config_path = Path(args.config).resolve()
    cfg, cfg_hash = load_config(config_path)
    suite = cfg["suite"]
    suite_name = suite["name"]
    defaults = cfg.get("defaults", {})

    binary_path = Path(args.binary).resolve() if args.binary else (REPO_ROOT / "target" / "release" / "cutline")
    if not binary_path.exists():
        raise SystemExit(
            f"error: release binary not found at {binary_path}; run `just build` first"
        )

    # Resolve pinned commits from --from-snapshot OR lockfile (if present).
    pinned_by_repo: dict[str, list[dict[str, str]]] = {}
    lockfile_hash: str | None = None
    lock_rel = suite.get("lockfile", f"benchmarks/locks/{suite_name}.lock.json")
    lock_path = REPO_ROOT / lock_rel

    if args.from_snapshot:
        prev_doc = json.loads(Path(args.from_snapshot).read_text(encoding="utf-8"))
        for rr in prev_doc["repos"]:
            pinned_by_repo[rr["repo_id"]] = [
                {"base": p["base_sha"], "head": p["head_sha"], "label": p["label"]}
                for p in rr["matrix_report"]["prs"]
            ]
        missing_from_snap = [rc["id"] for rc in cfg["repos"] if rc["id"] not in pinned_by_repo]
        if missing_from_snap:
            raise SystemExit(
                f"error: --from-snapshot missing pinned commits for configured repo(s): {', '.join(missing_from_snap)}"
            )
        lockfile_hash = canonical_sha256(
            {rc["id"]: pinned_by_repo[rc["id"]] for rc in cfg["repos"]}
        )
    elif lock_path.exists():
        lock_doc = json.loads(lock_path.read_text(encoding="utf-8"))
        pinned_by_repo = lock_doc.get("repos", {})
        lockfile_hash = canonical_sha256(pinned_by_repo)
        if lock_doc.get("config_hash") != cfg_hash:
            print(
                f"WARNING: lockfile {lock_path.name} config_hash differs from {config_path.name}; "
                "re-run `just benchmark-lock` if you changed repo lists.",
                file=sys.stderr,
            )
    else:
        print(
            f"NOTE: no lockfile at {lock_rel}; resolving latest commits dynamically. "
            "Run `just benchmark-lock` to pin commits for strict version-over-version diffs.",
            file=sys.stderr,
        )

    max_workers = max(1, int(defaults.get("max_parallel_repos", 2)))
    repo_cfgs = cfg["repos"]
    results_map: dict[str, dict[str, Any]] = {}

    # Pre-clone/ensure repos in parallel (capped at 6 workers), then run `cutline matrix` in parallel.
    clone_workers = min(6, max(1, len(repo_cfgs)))
    with concurrent.futures.ThreadPoolExecutor(max_workers=clone_workers) as clone_pool:
        clone_futs = [
            clone_pool.submit(
                ensure_repo_checkout,
                rc,
                int(rc.get("prs", defaults.get("prs_per_repo", 10))),
            )
            for rc in repo_cfgs
        ]
        for fut in concurrent.futures.as_completed(clone_futs):
            fut.result()

    runs_dir = DEFAULT_RUNS_DIR / suite_name
    runs_dir.mkdir(parents=True, exist_ok=True)
    lock_dir = runs_dir / "checkpoints"
    lock_dir.mkdir(parents=True, exist_ok=True)
    run_lock_fh = open(lock_dir / ".run.lock", "w", encoding="utf-8")
    try:
        fcntl.flock(run_lock_fh.fileno(), fcntl.LOCK_EX | fcntl.LOCK_NB)
    except BlockingIOError:
        run_lock_fh.close()
        raise SystemExit(
            f"error: another benchmark run for suite '{suite_name}' is already active (lock held at {lock_dir / '.run.lock'})"
        )
    goals_override = (
        [g.strip() for g in args.goals.split(",") if g.strip()]
        if getattr(args, "goals", None)
        else None
    )
    resume = bool(getattr(args, "resume", False))
    repo_order = [rc["id"] for rc in repo_cfgs]
    totals_by_repo = {
        rc["id"]: len(pinned_by_repo[rc["id"]])
        if rc["id"] in pinned_by_repo
        else int(rc.get("prs", defaults.get("prs_per_repo", 10)))
        for rc in repo_cfgs
    }
    is_live_mode = any(
        rc.get("mode", defaults.get("mode", "replay")) == "exec" for rc in repo_cfgs
    )
    tracker = LiveProgressTracker(
        suite_name=suite_name,
        runs_dir=runs_dir,
        repo_order=repo_order,
        totals_by_repo=totals_by_repo,
        quiet=not is_live_mode and not bool(getattr(args, "stream", False)),
    )

    total_repos = len(repo_cfgs)
    completed = 0
    with concurrent.futures.ThreadPoolExecutor(max_workers=max_workers) as pool:
        futures = {
            pool.submit(
                run_single_repo,
                binary_path,
                suite_name,
                runs_dir,
                defaults,
                rc,
                pinned_by_repo.get(rc["id"]),
                goals_override,
                resume,
                tracker,
            ): rc["id"]
            for rc in repo_cfgs
        }
        for fut in concurrent.futures.as_completed(futures):
            rid = futures[fut]
            res = fut.result()
            results_map[rid] = res
            completed += 1
            print(
                f"\n[repo complete {completed}/{total_repos}] {rid} ({res['prs_requested']} PRs, "
                f"{res['invocation_duration_ms']/1000:.1f}s total)",
                file=sys.stderr,
                flush=True,
            )

    # Preserve config ordering deterministically in output JSON.
    ordered_results = [results_map[rc["id"]] for rc in repo_cfgs]
    cutline_meta = get_cutline_metadata(binary_path)
    now_utc = dt.datetime.now(dt.timezone.utc)
    ts_iso = now_utc.strftime("%Y-%m-%dT%H:%M:%SZ")
    ts_slug = now_utc.strftime("%Y%m%dT%H%M%S") + f"{now_utc.microsecond // 1000:03d}Z"
    run_id = f"{ts_slug}_{cutline_meta['git_short_sha']}"

    out_path = Path(args.out).resolve() if args.out else (runs_dir / f"{run_id}.json")
    prev_path = find_previous_snapshot(runs_dir, exclude_path=out_path)

    doc: dict[str, Any] = {
        "schema_version": SCHEMA_VERSION,
        "suite_name": suite_name,
        "run_id": run_id,
        "timestamp_utc": ts_iso,
        "host": {
            "os": platform.system(),
            "release": platform.release(),
            "arch": platform.machine(),
            "cpu_count": os.cpu_count(),
        },
        "cutline": cutline_meta,
        "config": {
            "path": str(config_path.relative_to(REPO_ROOT))
            if config_path.is_relative_to(REPO_ROOT)
            else str(config_path),
            "config_hash": cfg_hash,
            "lockfile_hash": lockfile_hash,
            "raw": cfg,
        },
        "aggregate": compute_aggregate(ordered_results),
        "repos": ordered_results,
    }
    doc["config"]["evaluated_corpus_hash"] = evaluated_corpus_hash(doc)

    if prev_path is not None:
        prev_doc = json.loads(prev_path.read_text(encoding="utf-8"))
        doc["trend_vs_previous"] = compute_diff_report(prev_doc, doc)

    atomic_write_json(out_path, doc)
    if not args.out:
        atomic_write_json(runs_dir / "latest.json", doc)

    print_run_summary(doc, out_path)
    if "trend_vs_previous" in doc:
        print_diff_summary(doc["trend_vs_previous"])

    return 0


def cmd_diff(args: argparse.Namespace) -> int:
    old_doc = json.loads(Path(args.old).read_text(encoding="utf-8"))
    new_doc = json.loads(Path(args.new).read_text(encoding="utf-8"))
    diff = compute_diff_report(old_doc, new_doc)
    print_diff_summary(diff)

    if args.fail_on_regression:
        err_delta = diff["aggregate_deltas"]["total_errors"]["delta"] or 0
        if err_delta > 0:
            print(f"ERROR: benchmark errors increased by +{err_delta}", file=sys.stderr)
            return 1
        old_recall = old_doc["aggregate"].get("live_failing_recall_pct")
        new_recall = new_doc["aggregate"].get("live_failing_recall_pct")
        if old_recall is not None and new_recall is not None and new_recall < old_recall:
            print(f"ERROR: live failure recall regressed {old_recall}% -> {new_recall}%", file=sys.stderr)
            return 1
        old_coed = old_doc["aggregate"].get("coedited_recall_pct")
        new_coed = new_doc["aggregate"].get("coedited_recall_pct")
        if old_coed is not None and new_coed is not None and new_coed < old_coed:
            print(f"ERROR: co-edited recall regressed {old_coed}% -> {new_coed}%", file=sys.stderr)
            return 1
    return 0


def main() -> int:
    parser = argparse.ArgumentParser(description="Cutline configurable benchmark runner")
    sub = parser.add_subparsers(dest="command", required=True)

    p_lock = sub.add_parser("lock", help="Pin repo PR commits into a reproducible lockfile")
    p_lock.add_argument("--config", required=True, help="Path to TOML benchmark config")
    p_lock.set_defaults(func=cmd_lock)

    p_run = sub.add_parser("run", help="Run cutline matrix across configured repos and save versioned JSON")
    p_run.add_argument("--config", required=True, help="Path to TOML benchmark config")
    p_run.add_argument("--from-snapshot", help="Replay exact commits recorded in an earlier snapshot JSON")
    p_run.add_argument("--out", help="Optional explicit output JSON path")
    p_run.add_argument("--binary", help="Optional path to cutline binary (default: target/release/cutline)")
    p_run.add_argument("--goals", help="Override goal targets (e.g. baseline,time or baseline,time,compute,safe)")
    p_run.add_argument("--resume", action="store_true", help="Resume from per-PR JSONL checkpoints, skipping already-completed PRs")
    p_run.add_argument("--stream", action="store_true", help="Print live per-PR visual cards even on static replay runs")
    p_run.set_defaults(func=cmd_run)

    p_diff = sub.add_parser("diff", help="Compare two saved benchmark JSON snapshots")
    p_diff.add_argument("old", help="Baseline benchmark snapshot JSON")
    p_diff.add_argument("new", help="Candidate benchmark snapshot JSON")
    p_diff.add_argument("--fail-on-regression", action="store_true")
    p_diff.set_defaults(func=cmd_diff)

    args = parser.parse_args()
    return args.func(args)


if __name__ == "__main__":
    raise SystemExit(main())
