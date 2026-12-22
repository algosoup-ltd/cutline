"""Thread-safe real-time terminal PR progress cards and per-PR atomic `progress.json` persistence.

Eliminates cryptic abbreviations (`All / Sel`, `Pkg Skip`, `Full FB`, `Pkg FB`) from live terminal
output so anyone watching a benchmark can read every single PR's exact wall-clock comparison,
active modules, and running averages as soon as that PR completes.
"""

from __future__ import annotations

import datetime as dt
import json
import os
import sys
import tempfile
import threading
from pathlib import Path
from typing import Any


def _fmt_sec(ms: int | None) -> str:
    if ms is None:
        return "n/a"
    return f"{ms / 1000.0:.2f}s"


def _fmt_speedup(base_ms: int | None, cand_ms: int | None) -> str:
    if base_ms is None or cand_ms is None or base_ms <= 0:
        return "—"
    if cand_ms <= 0:
        return "instant"
    ratio = base_ms / cand_ms
    saved_pct = ((base_ms - cand_ms) / base_ms) * 100.0
    if ratio >= 1.0:
        return f"{ratio:.2f}x faster ({saved_pct:+.1f}% wait)"
    return f"{1.0 / ratio:.2f}x slower ({saved_pct:+.1f}% wait)"


def _atomic_write_json(path: Path, doc: dict[str, Any]) -> None:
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


class LiveProgressTracker:
    """Receives `pr_done` events from concurrent `cutline matrix` subprocesses, persists every
    completed PR atomically into `<runs_dir>/progress.json`, and prints scannable PR cards."""

    def __init__(
        self,
        suite_name: str,
        runs_dir: Path,
        repo_order: list[str],
        totals_by_repo: dict[str, int],
        quiet: bool = False,
    ) -> None:
        self.suite_name = suite_name
        # Keep progress.json inside checkpoints/ so it never collides with versioned snapshots in runs_dir/*.json.
        self.progress_path = runs_dir / "checkpoints" / "progress.json"
        self.repo_order = repo_order
        self.totals_by_repo = totals_by_repo
        self.quiet = quiet
        self._lock = threading.Lock()
        self._prs_by_repo: dict[str, list[dict[str, Any]]] = {r: [] for r in repo_order}

    def on_pr_done(
        self,
        repo_id: str,
        index: int,
        total: int,
        resumed: bool,
        record: dict[str, Any],
    ) -> None:
        with self._lock:
            repo_prs = self._prs_by_repo.setdefault(repo_id, [])
            repo_prs.append(record)
            self._persist_progress_locked()
            if not self.quiet:
                self._print_pr_card_locked(repo_id, index, total, resumed, record, repo_prs)

    def _persist_progress_locked(self) -> None:
        completed_total = sum(len(v) for v in self._prs_by_repo.values())
        requested_total = sum(self.totals_by_repo.values())
        doc = {
            "suite_name": self.suite_name,
            "updated_at_utc": dt.datetime.now(dt.timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ"),
            "completed_prs": completed_total,
            "total_prs": requested_total,
            "repos": {
                rid: {
                    "completed_prs": len(self._prs_by_repo.get(rid, [])),
                    "total_prs": self.totals_by_repo.get(rid, 0),
                    "prs": self._prs_by_repo.get(rid, []),
                }
                for rid in self.repo_order
            },
        }
        _atomic_write_json(self.progress_path, doc)

    def _print_pr_card_locked(
        self,
        repo_id: str,
        index: int,
        total: int,
        resumed: bool,
        record: dict[str, Any],
        repo_prs: list[dict[str, Any]],
    ) -> None:
        repo_idx = (self.repo_order.index(repo_id) + 1) if repo_id in self.repo_order else 1
        repo_total = len(self.repo_order)
        short_sha = record.get("head_sha", "")[:8]
        title = (record.get("label") or "").strip()
        if len(title) > 74:
            title = title[:71] + "..."
        tag = " [resumed from checkpoint]" if resumed else ""

        cells: dict[str, dict[str, Any]] = record.get("cells") or {}
        base = cells.get("baseline")

        lines = [
            f"\n━━━ [{repo_idx}/{repo_total}] {repo_id} — PR {index}/{total}{tag} ━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━",
            f"PR {short_sha}  \"{title}\"",
        ]

        if base is not None:
            base_wall = base.get("wall_clock_ms")
            base_status = "FAIL" if base.get("combo_failed") else "PASS"
            if base_wall is not None:
                lines.append(
                    f"  Baseline:       {_fmt_sec(base_wall):>8s}   "
                    f"({base.get('total_tests', 0)} tests, 1 runner)  [{base_status}]"
                )
            else:
                lines.append(
                    f"  Baseline:       static     ({base.get('total_tests', 0)} tests)"
                )

        # Prefer goal targets first (`time`, `compute`, `safe`), then any other evaluated rows.
        ordered_keys = [k for k in ("time", "compute", "safe") if k in cells]
        if not ordered_keys:
            ordered_keys = [k for k in cells if k != "baseline"]

        for key in ordered_keys:
            c = cells[key]
            summary = c.get("decision_summary")
            dec_ms = c.get("decision_ms")
            if summary:
                dec_tag = f"  [decision: {dec_ms}ms]" if dec_ms is not None else ""
                lines.append(f"  Active ({key}): {summary}{dec_tag}")

            cand_wall = c.get("wall_clock_ms")
            cand_comp = c.get("compute_ms")
            base_wall = base.get("wall_clock_ms") if base else None
            base_comp = base.get("compute_ms") if base else None
            status = "FAIL" if c.get("combo_failed") else "PASS"
            shards = c.get("chosen_shards", 1)
            sel = c.get("selected_tests", 0)
            tot = c.get("total_tests", 0)
            skip_pct = c.get("reduction_pct", 0.0)

            if cand_wall is not None:
                comp_note = ""
                if base_comp and cand_comp is not None and base_comp > 0:
                    comp_saved = ((base_comp - cand_comp) / base_comp) * 100.0
                    comp_note = f", {comp_saved:+.1f}% compute"
                shard_note = f", {shards} shards (est. parallel wall)" if shards > 1 else ""
                lines.append(
                    f"  Cutline ({key}): {_fmt_sec(cand_wall):>8s}   "
                    f"({sel}/{tot} tests, {skip_pct:.0f}% skipped{shard_note})  -> "
                    f"{_fmt_speedup(base_wall, cand_wall)}{comp_note}  [{status}]"
                )
            else:
                pkg_skip = c.get("package_reduction_pct")
                pkg_note = f", {pkg_skip:.0f}% packages skipped" if pkg_skip is not None else ""
                lines.append(
                    f"  Cutline ({key}): {sel}/{tot} tests ({skip_pct:.0f}% skipped{pkg_note})  "
                    f"[warm analysis: {c.get('analysis_ms', 0)}ms]"
                )

        # Running average across completed PRs for this repo (for primary target: `time` or first non-baseline).
        primary = "time" if "time" in cells else (ordered_keys[0] if ordered_keys else None)
        if primary and base is not None and base.get("wall_clock_ms") is not None:
            b_vals = [
                p["cells"]["baseline"]["wall_clock_ms"]
                for p in repo_prs
                if "baseline" in p.get("cells", {})
                and p["cells"]["baseline"].get("wall_clock_ms") is not None
            ]
            p_vals = [
                p["cells"][primary]["wall_clock_ms"]
                for p in repo_prs
                if primary in p.get("cells", {})
                and p["cells"][primary].get("wall_clock_ms") is not None
            ]
            if b_vals and p_vals:
                b_avg = sum(b_vals) / len(b_vals)
                p_avg = sum(p_vals) / len(p_vals)
                lines.append(
                    f"  Running avg ({repo_id}, {len(p_vals)}/{total} PRs): "
                    f"baseline {b_avg/1000.0:.2f}s -> {primary} {p_avg/1000.0:.2f}s "
                    f"({_fmt_speedup(round(b_avg), round(p_avg))})"
                )

        sys.stderr.write("\n".join(lines) + "\n")
        sys.stderr.flush()
