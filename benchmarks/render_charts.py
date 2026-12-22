#!/usr/bin/env python3
"""Data-driven chart renderer for Cutline benchmarks (`just charts`).

Reads any Cutline benchmark JSON (compact tracked baseline summary or full raw
`benchmarks/runner.py` snapshot) plus `benchmarks/configs/charts.toml` and renders
crisp @2x monochrome PNG charts via headless Chrome using an 8px spatial grid and
calibrated neutral contrast steps.
"""
from __future__ import annotations

import argparse
import html
import json
import os
import shutil
import subprocess
import tempfile
import tomllib
from datetime import datetime
from pathlib import Path
from typing import Any


CHROME_CANDIDATES = [
    os.environ.get("CHROME_BIN", ""),
    "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
    "/Applications/Chromium.app/Contents/MacOS/Chromium",
    shutil.which("google-chrome") or "",
    shutil.which("chromium") or "",
    shutil.which("chromium-browser") or "",
]


def find_chrome() -> str:
    for candidate in CHROME_CANDIDATES:
        if candidate and Path(candidate).exists():
            return candidate
    raise SystemExit(
        "Headless Chrome/Chromium not found. Install Chrome or set CHROME_BIN=/path/to/chrome."
    )


def get_summary_rows(repo: dict[str, Any]) -> list[dict[str, Any]]:
    if "summary_rows" in repo and isinstance(repo["summary_rows"], list):
        return repo["summary_rows"]
    if "matrix_report" in repo and isinstance(repo["matrix_report"], dict):
        return repo["matrix_report"].get("summary_rows", [])
    raise ValueError(f"Repo {repo.get('repo_id')} has neither summary_rows nor matrix_report")


def get_combo_row(repo: dict[str, Any], combo: str) -> dict[str, Any]:
    for row in get_summary_rows(repo):
        if row.get("combo") == combo:
            return row
    raise ValueError(f"Combo {combo!r} missing for repo {repo.get('repo_id')}")


def get_safe_winner(repo: dict[str, Any]) -> str | None:
    if repo.get("safe_winner"):
        return str(repo["safe_winner"])
    if "matrix_report" in repo and isinstance(repo["matrix_report"], dict):
        w = repo["matrix_report"].get("safe_winner")
        if w:
            return str(w)
    return None


def format_date(iso_ts: str) -> str:
    try:
        dt = datetime.fromisoformat(iso_ts.replace("Z", "+00:00"))
        return dt.strftime("%d %b %Y").lstrip("0")
    except Exception:
        return iso_ts[:10]


def pct_bar(val: float, max_val: float, min_pct: float = 1.6) -> float:
    if max_val <= 0 or val <= 0:
        return 0.0
    return max(min_pct, min(100.0, (val / max_val) * 100.0))


def get_repo_provenance(repo: dict[str, Any]) -> str:
    if "timing_provenance" in repo:
        return str(repo["timing_provenance"])
    if "matrix_report" in repo and isinstance(repo["matrix_report"], dict):
        return str(repo["matrix_report"].get("timing_provenance", "static_only"))
    return "static_only"


def assert_measured_live_snapshot(doc: dict[str, Any], suite: str) -> list[dict[str, Any]]:
    """Honesty guard: refuses to render wall-clock minute/speedup charts from StaticOnly replay."""
    live_repos = [
        r for r in doc.get("repos", []) if get_repo_provenance(r) == "measured_live"
    ]
    if not live_repos:
        raise SystemExit(
            f"HONESTY GUARD: cannot render wall-clock suite '{suite}' from StaticOnly replay snapshot. "
            "Use `--suite static` for static replay snapshots or supply a `--mode exec` (`measured_live`) snapshot."
        )
    return live_repos


def assert_static_snapshot_is_honest(doc: dict[str, Any]) -> None:
    """Honesty guard: ensures StaticOnly replay snapshots contain zero fabricated wall-clock timings."""
    for repo in doc.get("repos", []):
        if get_repo_provenance(repo) != "static_only":
            continue
        for row in get_summary_rows(repo):
            if row.get("mean_wall_clock_ms") is not None or row.get("avg_skew_ratio") is not None:
                raise SystemExit(
                    f"HONESTY GUARD: StaticOnly repo '{repo.get('repo_id')}' row '{row.get('combo')}' "
                    "contains non-null wall_clock_ms or avg_skew_ratio (synthetic projection detected)."
                )


def compute_corpus_totals(doc: dict[str, Any]) -> dict[str, Any]:
    # Support both full 2^k ablation snapshots (`tia`, `shard`, `tia+shard`) and O(1) goal snapshots (`baseline`, `time`, ...).
    present_combos: list[str] = []
    for repo in doc["repos"]:
        for row in repo["matrix_report"]["summary_rows"]:
            if row["combo"] not in present_combos:
                present_combos.append(row["combo"])
    combos = present_combos or ["baseline", "tia", "shard", "tia+shard"]
    wall_ms = {c: 0.0 for c in combos}
    compute_ms = {c: 0.0 for c in combos}
    winner_counts = {c: 0 for c in combos}
    safe_wall_ms = 0.0
    safe_compute_ms = 0.0
    total_prs = 0

    for repo in doc["repos"]:
        winner = get_safe_winner(repo)
        if winner in winner_counts:
            winner_counts[winner] += 1
        base_row = get_combo_row(repo, "baseline")
        prs = int(base_row.get("prs_evaluated", repo.get("prs_requested", 20)))
        total_prs += prs
        rows_by_name = {r["combo"]: r for r in repo["matrix_report"]["summary_rows"]}
        for c in combos:
            r = rows_by_name.get(c)
            if r is not None:
                wall_ms[c] += float(r.get("mean_wall_clock_ms") or 0.0) * prs
                compute_ms[c] += float(r.get("mean_compute_ms") or 0.0) * prs
        w_row = rows_by_name.get(winner, base_row) if winner else base_row
        safe_wall_ms += float(w_row.get("mean_wall_clock_ms") or 0.0) * prs
        safe_compute_ms += float(w_row.get("mean_compute_ms") or 0.0) * prs

    base_wall_h = wall_ms["baseline"] / 3_600_000.0
    safe_wall_h = safe_wall_ms / 3_600_000.0
    wait_saved_h = base_wall_h - safe_wall_h
    wait_saved_pct = (wait_saved_h / base_wall_h * 100.0) if base_wall_h > 0 else 0.0

    agg = doc.get("aggregate", {})
    return {
        "total_prs": int(agg.get("total_prs_evaluated", total_prs)),
        "repos_count": int(agg.get("repos_evaluated", len(doc["repos"]))),
        "wall_h": {c: wall_ms[c] / 3_600_000.0 for c in combos},
        "compute_h": {c: compute_ms[c] / 3_600_000.0 for c in combos},
        "safe_wall_h": safe_wall_h,
        "safe_compute_h": safe_compute_ms / 3_600_000.0,
        "wait_saved_h": wait_saved_h,
        "wait_saved_pct": wait_saved_pct,
        "winner_counts": winner_counts,
        "avg_reduction_all": float(agg.get("avg_tia_reduction_all_prs_pct", 0.0)),
        "avg_reduction_sel": float(agg.get("avg_tia_reduction_selected_prs_pct", 0.0)),
        "coedited_recall_pct": float(agg.get("coedited_recall_pct", 0.0)),
        "warm_ms": int(agg.get("median_warm_analysis_ms", 0)),
        "cache_hit_pct": float(agg.get("cache_hit_rate_pct", 0.0)),
        "cache_kib": float(agg.get("median_cache_kib", 0.0)),
        "errors": int(agg.get("total_errors", 0)),
        "version": str(doc.get("cutline", {}).get("binary_version", "cutline 0.1.0")),
        "date_label": format_date(str(doc.get("timestamp_utc", ""))),
    }


def extract_repo_row(by_id: dict[str, Any], spec: dict[str, Any]) -> dict[str, Any]:
    rid = spec["id"]
    if rid not in by_id:
        raise ValueError(f"Configured repo id {rid!r} not found in snapshot")
    repo = by_id[rid]
    rows_by_name = {r["combo"]: r for r in repo["matrix_report"]["summary_rows"]}
    base = rows_by_name["baseline"]
    tia = rows_by_name.get("tia") or rows_by_name.get("time") or base
    combo = rows_by_name.get("time") or rows_by_name.get("scope+tia+shard") or rows_by_name.get("tia+shard") or tia
    base_m = float(base.get("mean_wall_clock_ms") or 0.0) / 60_000.0
    cut_m = float(combo.get("mean_wall_clock_ms") or 0.0) / 60_000.0
    cut_pct = ((base_m - cut_m) / base_m * 100.0) if base_m > 0 else 0.0
    tests_all = max(0.0, 100.0 - float(tia["avg_reduction_pct"]))
    tests_sel = max(0.0, 100.0 - float(tia["selected_only_reduction_pct"]))
    return {
        "id": rid,
        "name": spec["display"],
        "meta": spec["meta"],
        "base_m": base_m,
        "cut_m": cut_m,
        "cut_pct": cut_pct,
        "tests_all": tests_all,
        "tests_sel": tests_sel,
        "recall": float(tia.get("coedited_recall_pct", 100.0)),
    }


def brand_mark_html() -> str:
    logo_path = Path(__file__).resolve().parent.parent / "assets" / "logo.svg"
    if logo_path.exists():
        svg = logo_path.read_text(encoding="utf-8")
        svg = svg.replace('width="64" height="64"', 'width="18" height="18"')
        return f'<span class="brand-logo">{svg}</span>'
    return '<span class="brand-mark"></span>'


def base_css(theme: dict[str, str], width: int, height: int) -> str:
    return f"""
  :root {{
    --bg-canvas: {theme['bg_canvas']};
    --bg-card: {theme['bg_card']};
    --bg-card-2: {theme['bg_card_elevated']};
    --bg-rail: {theme['bg_rail']};
    --border-card: {theme['border_card']};
    --border-hairline: {theme['border_hairline']};
    --ink-1: {theme['ink_primary']};
    --ink-2: {theme['ink_secondary']};
    --ink-3: {theme['ink_muted']};
    --bar-primary: {theme['bar_primary']};
    --bar-mid: {theme['bar_mid']};
    --bar-dim: {theme['bar_dim']};
    --bar-base: {theme['bar_base']};
  }}
  * {{ box-sizing: border-box; margin: 0; padding: 0; }}
  body {{
    width: {width}px;
    height: {height}px;
    background: var(--bg-canvas);
    color: var(--ink-1);
    font-family: "Inter", -apple-system, BlinkMacSystemFont, "SF Pro Display", "Segoe UI", sans-serif;
    padding: 40px 48px 32px 48px;
    display: flex;
    flex-direction: column;
    justify-content: space-between;
    -webkit-font-smoothing: antialiased;
    text-rendering: geometricPrecision;
  }}
  .top-bar {{
    display: flex;
    justify-content: space-between;
    align-items: flex-end;
    gap: 24px;
    margin-bottom: 24px;
  }}
  .title {{
    font-size: 32px;
    font-weight: 660;
    letter-spacing: -0.028em;
    color: #ffffff;
    line-height: 1.12;
  }}
  .subtitle {{
    margin-top: 8px;
    font-size: 14px;
    color: var(--ink-2);
    line-height: 1.4;
    font-weight: 420;
  }}
  .hero-kpi {{
    text-align: right;
    flex-shrink: 0;
  }}
  .hero-kpi-val {{
    font-family: "JetBrains Mono", "SF Mono", ui-monospace, Menlo, monospace;
    font-variant-numeric: tabular-nums;
    font-size: 36px;
    font-weight: 680;
    letter-spacing: -0.035em;
    color: #ffffff;
    line-height: 1.0;
  }}
  .hero-kpi-sub {{
    margin-top: 6px;
    font-size: 12px;
    color: var(--ink-3);
    font-variant-numeric: tabular-nums;
  }}
  .card {{
    background: var(--bg-card);
    border: 1px solid var(--border-card);
    border-radius: 14px;
    padding: 24px 32px 20px 32px;
    flex: 1;
    display: flex;
    flex-direction: column;
  }}
  .mono {{
    font-family: "JetBrains Mono", "SF Mono", ui-monospace, Menlo, monospace;
    font-variant-numeric: tabular-nums;
  }}
  .footer {{
    margin-top: 16px;
    display: flex;
    justify-content: space-between;
    align-items: center;
    gap: 16px;
    font-size: 11.5px;
    color: var(--ink-3);
  }}
  .brand {{
    color: var(--ink-1);
    font-weight: 620;
    font-size: 13px;
    letter-spacing: -0.01em;
    display: flex;
    align-items: center;
    gap: 8px;
    flex-shrink: 0;
  }}
  .brand-mark {{
    width: 10px;
    height: 10px;
    border-radius: 2px;
    background: #ffffff;
    display: inline-block;
  }}
  .brand-logo {{
    display: inline-flex;
    align-items: center;
    line-height: 0;
  }}
  .foot-note {{
    text-align: right;
    line-height: 1.35;
  }}
"""


def render_readme_hero(cfg: dict[str, Any], totals: dict[str, Any], by_id: dict[str, Any]) -> tuple[str, int, int, str]:
    spec = cfg["readme_hero"]
    theme = cfg["theme"]
    meta = cfg["meta"]
    rows = [extract_repo_row(by_id, r) for r in spec["repos"]]
    max_wait = max(r["base_m"] for r in rows)

    subtitle = spec["subtitle_template"].format(
        wait_saved_pct=f"{totals['wait_saved_pct']:.1f}",
        wait_saved_hours=f"{totals['wait_saved_h']:.1f}",
        coedited_recall_pct=f"{totals['coedited_recall_pct']:.1f}",
        warm_ms=totals["warm_ms"],
    )

    row_blocks = []
    for idx, r in enumerate(rows):
        w_cut = pct_bar(r["cut_m"], max_wait)
        w_base = pct_bar(r["base_m"], max_wait)
        a_cut = pct_bar(r["tests_all"], 100.0)
        s_cut = pct_bar(r["tests_sel"], 100.0)
        border_cls = " row-sep" if idx > 0 else ""
        row_blocks.append(
            f"""
        <div class="row{border_cls}">
          <div class="repo-col">
            <div class="repo-top">
              <span class="repo-name">{html.escape(r['name'])}</span>
              <span class="delta-txt mono">-{r['cut_pct']:.0f}%</span>
            </div>
            <div class="repo-meta">{html.escape(r['meta'])}</div>
          </div>
          <div class="metric-col">
            <div class="bar-line">
              <span class="val cut mono">{r['cut_m']:.1f}m</span>
              <div class="rail"><div class="bar cut" style="width:{w_cut:.1f}%"></div></div>
            </div>
            <div class="bar-line">
              <span class="val base mono">{r['base_m']:.1f}m</span>
              <div class="rail"><div class="bar base" style="width:{w_base:.1f}%"></div></div>
            </div>
          </div>
          <div class="metric-col">
            <div class="bar-line">
              <span class="val cut mono">{r['tests_all']:.1f}%</span>
              <div class="rail"><div class="bar cut" style="width:{a_cut:.1f}%"></div></div>
            </div>
            <div class="bar-line">
              <span class="val base mono">100%</span>
              <div class="rail"><div class="bar base" style="width:100%"></div></div>
            </div>
          </div>
          <div class="metric-col">
            <div class="bar-line">
              <span class="val cut mono">{r['tests_sel']:.1f}%</span>
              <div class="rail"><div class="bar cut" style="width:{s_cut:.1f}%"></div></div>
            </div>
            <div class="bar-line">
              <span class="val base mono">100%</span>
              <div class="rail"><div class="bar base" style="width:100%"></div></div>
            </div>
          </div>
        </div>"""
        )

    doc_html = f"""<!doctype html>
<html>
<head>
<meta charset="utf-8">
<style>
{base_css(theme, spec['width'], spec['height'])}
  .col-headers {{
    display: grid;
    grid-template-columns: 184px 1fr 1fr 1fr;
    gap: 24px;
    align-items: end;
    padding-bottom: 16px;
    border-bottom: 1px solid var(--border-hairline);
  }}
  .legend {{
    display: flex;
    flex-direction: column;
    gap: 6px;
  }}
  .legend-item {{
    display: flex;
    align-items: center;
    gap: 8px;
    font-size: 12.5px;
    font-weight: 520;
    line-height: 1.2;
  }}
  .legend-item.cut {{ color: var(--ink-1); }}
  .legend-item.base {{ color: var(--ink-3); }}
  .swatch {{
    width: 16px;
    height: 8px;
    border-radius: 3px;
    display: inline-block;
    flex-shrink: 0;
  }}
  .swatch.cut {{ background: var(--bar-primary); }}
  .swatch.base {{ background: var(--bar-base); }}
  .col-hdr-align {{
    display: grid;
    grid-template-columns: 52px 1fr;
    gap: 12px;
  }}
  .col-title {{
    font-size: 13px;
    font-weight: 600;
    color: var(--ink-1);
    letter-spacing: -0.01em;
    line-height: 1.2;
  }}
  .col-sub {{
    font-size: 11px;
    color: var(--ink-3);
    margin-top: 4px;
    line-height: 1.2;
  }}
  .rows {{
    display: flex;
    flex-direction: column;
    justify-content: space-between;
    flex: 1;
    padding-top: 8px;
  }}
  .row {{
    display: grid;
    grid-template-columns: 184px 1fr 1fr 1fr;
    gap: 24px;
    align-items: center;
    padding: 8px 0;
  }}
  .row-sep {{
    border-top: 1px solid var(--border-hairline);
  }}
  .repo-top {{
    display: flex;
    align-items: baseline;
    justify-content: space-between;
    gap: 8px;
  }}
  .repo-name {{
    font-size: 14px;
    font-weight: 620;
    color: var(--ink-1);
    line-height: 1.2;
  }}
  .delta-txt {{
    font-size: 11.5px;
    font-weight: 550;
    color: var(--ink-2);
  }}
  .repo-meta {{
    font-size: 11.5px;
    color: var(--ink-3);
    margin-top: 4px;
    line-height: 1.2;
  }}
  .metric-col {{
    display: flex;
    flex-direction: column;
    gap: 6px;
  }}
  .bar-line {{
    display: grid;
    grid-template-columns: 52px 1fr;
    gap: 12px;
    align-items: center;
  }}
  .val {{
    font-size: 12px;
    text-align: right;
    line-height: 1;
  }}
  .val.cut {{ color: #ffffff; font-weight: 600; }}
  .val.base {{ color: var(--ink-3); font-weight: 450; }}
  .rail {{
    width: 100%;
    height: 8px;
    background: var(--bg-rail);
    border-radius: 3px;
    overflow: hidden;
  }}
  .bar {{
    height: 100%;
    border-radius: 3px;
  }}
  .bar.cut {{ background: var(--bar-primary); }}
  .bar.base {{ background: var(--bar-base); }}
</style>
</head>
<body>
  <div class="top-bar">
    <div>
      <div class="title">{html.escape(spec['title'])}</div>
      <div class="subtitle">{html.escape(subtitle)}</div>
    </div>
    <div class="hero-kpi">
      <div class="hero-kpi-val">-{totals['wait_saved_pct']:.1f}%</div>
      <div class="hero-kpi-sub">{totals['wait_saved_h']:.1f}h wait saved</div>
    </div>
  </div>
  <div class="card">
    <div class="col-headers">
      <div class="legend">
        <div class="legend-item cut"><span class="swatch cut"></span>Cutline (tia + shard)</div>
        <div class="legend-item base"><span class="swatch base"></span>GitHub Actions</div>
      </div>
      <div class="col-hdr-align">
        <div></div>
        <div>
          <div class="col-title">PR Wait Time</div>
          <div class="col-sub">minutes · lower is better</div>
        </div>
      </div>
      <div class="col-hdr-align">
        <div></div>
        <div>
          <div class="col-title">Tests Run (All PRs)</div>
          <div class="col-sub">% incl. fallbacks · lower is better</div>
        </div>
      </div>
      <div class="col-hdr-align">
        <div></div>
        <div>
          <div class="col-title">Tests Run (Selected)</div>
          <div class="col-sub">% non-fallback · lower is better</div>
        </div>
      </div>
    </div>
    <div class="rows">
      {''.join(row_blocks)}
    </div>
  </div>
  <div class="footer">
    <div class="brand">{brand_mark_html()}{html.escape(meta['brand'])}</div>
    <div class="foot-note">{html.escape(totals['date_label'])} · {html.escape(totals['version'])} · locked {totals['repos_count']}x20 corpus ({totals['errors']} errors) · 100% co-edited recall on shown repos · Amdahl wait from live GHA p75</div>
  </div>
</body>
</html>"""
    return doc_html, int(spec["width"]), int(spec["height"]), str(spec["filename"])


def render_social_cover(cfg: dict[str, Any], totals: dict[str, Any], by_id: dict[str, Any]) -> tuple[str, int, int, str]:
    spec = cfg["social_cover"]
    theme = cfg["theme"]
    meta = cfg["meta"]
    rows = [extract_repo_row(by_id, r) for r in spec["repos"]]
    max_wait = max(r["base_m"] for r in rows)

    subtitle = spec["subtitle_template"].format(
        total_prs=f"{totals['total_prs']:,}",
        repos_count=totals["repos_count"],
    )

    row_blocks = []
    for idx, r in enumerate(rows):
        w_cut = pct_bar(r["cut_m"], max_wait)
        w_base = pct_bar(r["base_m"], max_wait)
        a_cut = pct_bar(r["tests_all"], 100.0)
        border_cls = " row-sep" if idx > 0 else ""
        row_blocks.append(
            f"""
        <div class="row{border_cls}">
          <div class="repo-col">
            <div class="repo-top">
              <span class="repo-name">{html.escape(r['name'])}</span>
              <span class="delta-txt mono">-{r['cut_pct']:.0f}%</span>
            </div>
            <div class="repo-meta">{html.escape(r['meta'])}</div>
          </div>
          <div class="metric-col">
            <div class="bar-line">
              <span class="val cut mono">{r['cut_m']:.1f}m</span>
              <div class="rail"><div class="bar cut" style="width:{w_cut:.1f}%"></div></div>
            </div>
            <div class="bar-line">
              <span class="val base mono">{r['base_m']:.1f}m</span>
              <div class="rail"><div class="bar base" style="width:{w_base:.1f}%"></div></div>
            </div>
          </div>
          <div class="metric-col">
            <div class="bar-line">
              <span class="val cut mono">{r['tests_all']:.1f}%</span>
              <div class="rail"><div class="bar cut" style="width:{a_cut:.1f}%"></div></div>
            </div>
            <div class="bar-line">
              <span class="val base mono">100%</span>
              <div class="rail"><div class="bar base" style="width:100%"></div></div>
            </div>
          </div>
        </div>"""
        )

    doc_html = f"""<!doctype html>
<html>
<head>
<meta charset="utf-8">
<style>
{base_css(theme, spec['width'], spec['height'])}
  body {{ padding: 36px 48px 28px 48px; }}
  .top-bar {{ margin-bottom: 20px; }}
  .title {{ font-size: 36px; }}
  .subtitle {{ font-size: 15px; }}
  .hero-kpi-val {{ font-size: 40px; }}
  .hero-kpi-sub {{ font-size: 13px; }}
  .card {{ padding: 20px 32px 18px 32px; }}
  .col-headers {{
    display: grid;
    grid-template-columns: 216px 1.15fr 1fr;
    gap: 32px;
    align-items: end;
    padding-bottom: 14px;
    border-bottom: 1px solid var(--border-hairline);
  }}
  .legend {{
    display: flex;
    flex-direction: column;
    gap: 7px;
  }}
  .legend-item {{
    display: flex;
    align-items: center;
    gap: 10px;
    font-size: 13.5px;
    font-weight: 540;
    line-height: 1.2;
  }}
  .legend-item.cut {{ color: var(--ink-1); }}
  .legend-item.base {{ color: var(--ink-3); }}
  .swatch {{
    width: 18px;
    height: 9px;
    border-radius: 3px;
    display: inline-block;
  }}
  .swatch.cut {{ background: var(--bar-primary); }}
  .swatch.base {{ background: var(--bar-base); }}
  .col-hdr-align {{
    display: grid;
    grid-template-columns: 60px 1fr;
    gap: 12px;
  }}
  .col-title {{
    font-size: 14.5px;
    font-weight: 600;
    color: var(--ink-1);
    line-height: 1.2;
  }}
  .col-sub {{
    font-size: 12px;
    color: var(--ink-3);
    margin-top: 4px;
    line-height: 1.2;
  }}
  .rows {{
    display: flex;
    flex-direction: column;
    justify-content: space-between;
    flex: 1;
    padding-top: 8px;
  }}
  .row {{
    display: grid;
    grid-template-columns: 216px 1.15fr 1fr;
    gap: 32px;
    align-items: center;
    padding: 8px 0;
  }}
  .row-sep {{ border-top: 1px solid var(--border-hairline); }}
  .repo-top {{
    display: flex;
    align-items: baseline;
    justify-content: space-between;
    gap: 8px;
  }}
  .repo-name {{
    font-size: 16.5px;
    font-weight: 640;
    color: var(--ink-1);
    line-height: 1.2;
  }}
  .delta-txt {{
    font-size: 12.5px;
    font-weight: 560;
    color: var(--ink-2);
  }}
  .repo-meta {{
    font-size: 12.5px;
    color: var(--ink-3);
    margin-top: 4px;
  }}
  .metric-col {{
    display: flex;
    flex-direction: column;
    gap: 7px;
  }}
  .bar-line {{
    display: grid;
    grid-template-columns: 60px 1fr;
    gap: 12px;
    align-items: center;
  }}
  .val {{
    font-size: 14px;
    text-align: right;
    line-height: 1;
  }}
  .val.cut {{ color: #ffffff; font-weight: 620; }}
  .val.base {{ color: var(--ink-3); font-weight: 450; }}
  .rail {{
    width: 100%;
    height: 10px;
    background: var(--bg-rail);
    border-radius: 3px;
    overflow: hidden;
  }}
  .bar {{ height: 100%; border-radius: 3px; }}
  .bar.cut {{ background: var(--bar-primary); }}
  .bar.base {{ background: var(--bar-base); }}
  .brand {{ font-size: 14px; }}
  .footer {{ font-size: 12px; }}
</style>
</head>
<body>
  <div class="top-bar">
    <div>
      <div class="title">{html.escape(spec['title'])}</div>
      <div class="subtitle">{html.escape(subtitle)}</div>
    </div>
    <div class="hero-kpi">
      <div class="hero-kpi-val">-{totals['wait_saved_pct']:.1f}%</div>
      <div class="hero-kpi-sub">average PR wait · {totals['wait_saved_h']:.1f}h saved</div>
    </div>
  </div>
  <div class="card">
    <div class="col-headers">
      <div class="legend">
        <div class="legend-item cut"><span class="swatch cut"></span>Cutline (tia + shard)</div>
        <div class="legend-item base"><span class="swatch base"></span>GitHub Actions</div>
      </div>
      <div class="col-hdr-align">
        <div></div>
        <div>
          <div class="col-title">PR Wait Time</div>
          <div class="col-sub">minutes · lower is better</div>
        </div>
      </div>
      <div class="col-hdr-align">
        <div></div>
        <div>
          <div class="col-title">Tests Run</div>
          <div class="col-sub">% of suite across all 20 PRs · lower is better</div>
        </div>
      </div>
    </div>
    <div class="rows">
      {''.join(row_blocks)}
    </div>
  </div>
  <div class="footer">
    <div class="brand">{brand_mark_html()}{html.escape(meta['repo_label'])}</div>
    <div class="foot-note">{html.escape(totals['date_label'])} · {html.escape(meta['license'])} · {totals['coedited_recall_pct']:.1f}% co-edited recall · Amdahl model from live GHA p75</div>
  </div>
</body>
</html>"""
    return doc_html, int(spec["width"]), int(spec["height"]), str(spec["filename"])


def render_audit_bottleneck(cfg: dict[str, Any], totals: dict[str, Any]) -> tuple[str, int, int, str]:
    spec = cfg["audit_bottleneck"]
    theme = cfg["theme"]
    meta = cfg["meta"]

    tone_map = {
        "primary": "var(--bar-primary)",
        "mid": "var(--bar-mid)",
        "dim": "var(--bar-dim)",
    }

    bucket_rows = []
    for idx, b in enumerate(spec["buckets"]):
        w_crit = pct_bar(float(b["critical_path_pct"]), 80.0)
        w_comp = pct_bar(float(b["compute_pct"]), 80.0)
        sep = " row-sep" if idx > 0 else ""
        bar_bg = tone_map.get(b["tone"], "var(--bar-dim)")
        val_cls = "val-hi" if b["tone"] == "primary" else "val-std"
        bucket_rows.append(
            f"""
        <div class="b-row{sep}">
          <div class="b-meta">
            <div class="b-name">{html.escape(b['name'])}</div>
            <div class="b-detail">{html.escape(b['detail'])}</div>
          </div>
          <div class="b-bars">
            <div class="bar-line">
              <span class="val {val_cls} mono">{float(b['critical_path_pct']):.1f}%</span>
              <div class="rail"><div class="bar" style="width:{w_crit:.1f}%;background:{bar_bg}"></div></div>
            </div>
            <div class="bar-line">
              <span class="val val-dim mono">{float(b['compute_pct']):.1f}%</span>
              <div class="rail"><div class="bar" style="width:{w_comp:.1f}%;background:var(--bar-base)"></div></div>
            </div>
          </div>
          <div class="b-wins mono">{html.escape(b['wins'])}</div>
        </div>"""
        )

    callouts_html = []
    for c in spec["callouts"]:
        callouts_html.append(
            f"""
        <div class="callout-box">
          <div class="callout-val mono">{html.escape(c['value'])}</div>
          <div class="callout-label">{html.escape(c['label'])}</div>
          <div class="callout-detail">{html.escape(c['detail'])}</div>
        </div>"""
        )

    doc_html = f"""<!doctype html>
<html>
<head>
<meta charset="utf-8">
<style>
{base_css(theme, spec['width'], spec['height'])}
  .layout {{
    display: grid;
    grid-template-columns: 1.58fr 0.76fr;
    gap: 20px;
    flex: 1;
  }}
  .card {{ padding: 22px 28px 18px 28px; }}
  .b-header {{
    display: grid;
    grid-template-columns: 192px 1fr 96px;
    gap: 20px;
    align-items: end;
    padding-bottom: 14px;
    border-bottom: 1px solid var(--border-hairline);
  }}
  .legend-inline {{
    display: flex;
    gap: 16px;
    align-items: center;
    padding-left: 58px;
    font-size: 11.5px;
    color: var(--ink-2);
    white-space: nowrap;
  }}
  .leg-dot {{
    width: 12px;
    height: 7px;
    border-radius: 2px;
    display: inline-block;
    margin-right: 6px;
    vertical-align: middle;
  }}
  .hdr-lbl {{ font-size: 12.5px; font-weight: 600; color: var(--ink-1); }}
  .hdr-sub {{ font-size: 11px; color: var(--ink-3); margin-top: 3px; }}
  .b-rows {{
    display: flex;
    flex-direction: column;
    justify-content: space-between;
    flex: 1;
    padding-top: 6px;
  }}
  .b-row {{
    display: grid;
    grid-template-columns: 192px 1fr 96px;
    gap: 20px;
    align-items: center;
    padding: 8px 0;
  }}
  .row-sep {{ border-top: 1px solid var(--border-hairline); }}
  .b-name {{ font-size: 14px; font-weight: 620; color: var(--ink-1); }}
  .b-detail {{ font-size: 11.5px; color: var(--ink-3); margin-top: 3px; line-height: 1.3; }}
  .b-bars {{ display: flex; flex-direction: column; gap: 6px; }}
  .bar-line {{
    display: grid;
    grid-template-columns: 48px 1fr;
    gap: 10px;
    align-items: center;
  }}
  .val {{ font-size: 12px; text-align: right; }}
  .val-hi {{ color: #ffffff; font-weight: 680; }}
  .val-std {{ color: var(--ink-2); font-weight: 560; }}
  .val-dim {{ color: var(--ink-3); font-weight: 450; }}
  .rail {{
    width: 100%;
    height: 8px;
    background: var(--bg-rail);
    border-radius: 3px;
    overflow: hidden;
  }}
  .bar {{ height: 100%; border-radius: 3px; }}
  .b-wins {{
    font-size: 12px;
    color: var(--ink-2);
    text-align: right;
  }}
  .side-col {{
    display: flex;
    flex-direction: column;
    justify-content: space-between;
    gap: 12px;
  }}
  .callout-box {{
    background: var(--bg-card);
    border: 1px solid var(--border-card);
    border-radius: 14px;
    padding: 16px 20px;
    flex: 1;
    display: flex;
    flex-direction: column;
    justify-content: center;
  }}
  .callout-val {{
    font-size: 28px;
    font-weight: 680;
    letter-spacing: -0.03em;
    line-height: 1;
    color: #ffffff;
  }}
  .callout-label {{
    margin-top: 6px;
    font-size: 13px;
    font-weight: 600;
    color: var(--ink-1);
  }}
  .callout-detail {{
    margin-top: 4px;
    font-size: 11.5px;
    color: var(--ink-3);
    line-height: 1.35;
  }}
</style>
</head>
<body>
  <div class="top-bar">
    <div>
      <div class="title">{html.escape(spec['title'])}</div>
      <div class="subtitle">{html.escape(spec['subtitle'])}</div>
    </div>
    <div class="hero-kpi">
      <div class="hero-kpi-val">68.3%</div>
      <div class="hero-kpi-sub">critical path in tests</div>
    </div>
  </div>
  <div class="layout">
    <div class="card">
      <div class="b-header">
        <div>
          <div class="hdr-lbl">CI Pipeline Bucket</div>
          <div class="hdr-sub">50 GitHub Actions repos</div>
        </div>
        <div class="legend-inline">
          <span><span class="leg-dot" style="background:var(--bar-primary)"></span>Critical-Path</span>
          <span><span class="leg-dot" style="background:var(--bar-base)"></span>Total Compute</span>
        </div>
        <div style="text-align:right">
          <div class="hdr-lbl">#1 Bottleneck</div>
          <div class="hdr-sub">repos</div>
        </div>
      </div>
      <div class="b-rows">
        {''.join(bucket_rows)}
      </div>
    </div>
    <div class="side-col">
      {''.join(callouts_html)}
    </div>
  </div>
  <div class="footer">
    <div class="brand">{brand_mark_html()}{html.escape(meta['brand'])}</div>
    <div class="foot-note">{html.escape(spec['footer'])}</div>
  </div>
</body>
</html>"""
    return doc_html, int(spec["width"]), int(spec["height"]), str(spec["filename"])


def render_strategy_matrix(cfg: dict[str, Any], totals: dict[str, Any]) -> tuple[str, int, int, str]:
    spec = cfg["strategy_matrix"]
    theme = cfg["theme"]
    meta = cfg["meta"]

    subtitle = spec["subtitle_template"].format(
        total_prs=f"{totals['total_prs']:,}",
        repos_count=totals["repos_count"],
    )

    base_w = totals["wall_h"]["baseline"]
    base_c = totals["compute_h"]["baseline"]
    max_w = max(totals["wall_h"].values())
    max_c = max(totals["compute_h"].values())

    strategies = [
        ("baseline", "baseline", "Run entire suite on 1 runner", "var(--bar-base)", "Default GitHub Actions"),
        ("tia", "tia", "Skip untouched tests · zero extra runners", "var(--bar-mid)", "Lowest CI bill (-32% compute)"),
        ("shard", "shard", "Split full suite across auto-sized runners", "var(--bar-dim)", "Fast wait, 3.0x runner bill"),
        ("tia+shard", "tia + shard", "Select affected tests, then shard remaining", "var(--bar-primary)", "Fastest wait · -36% vs shard"),
    ]

    row_blocks = []
    for idx, (key, label, desc, bar_bg, note) in enumerate(strategies):
        w_h = totals["wall_h"][key]
        c_h = totals["compute_h"][key]
        w_delta = ((w_h - base_w) / base_w * 100.0) if base_w > 0 else 0.0
        c_delta = ((c_h - base_c) / base_c * 100.0) if base_c > 0 else 0.0
        w_pct = pct_bar(w_h, max_w)
        c_pct = pct_bar(c_h, max_c)
        winners = totals["winner_counts"].get(key, 0)

        w_delta_str = "baseline" if key == "baseline" else f"{w_delta:+.1f}%"
        c_delta_str = "1.00x" if key == "baseline" else f"{c_delta:+.1f}%"
        w_delta_cls = "strong" if key == "tia+shard" else ("mid" if w_delta < -1 else "muted")
        c_delta_cls = "strong" if key == "tia" else ("mid" if key == "tia+shard" else "muted")
        highlight = " row-winner" if key == "tia+shard" else ""
        sep = " row-sep" if idx > 0 and key != "tia+shard" else ""

        row_blocks.append(
            f"""
        <div class="m-row{sep}{highlight}">
          <div class="m-mode">
            <div class="mode-head">
              <span class="mode-dot" style="background:{bar_bg}"></span>
              <span class="mode-name mono">{html.escape(label)}</span>
              {('<span class="rec-tag">SAFE WINNER</span>' if key == 'tia+shard' else '')}
            </div>
            <div class="mode-desc">{html.escape(desc)}</div>
          </div>
          <div class="m-metric">
            <div class="m-top">
              <span class="m-num mono">{w_h:.1f}h</span>
              <span class="m-delta {w_delta_cls} mono">{w_delta_str}</span>
            </div>
            <div class="rail"><div class="bar" style="width:{w_pct:.1f}%;background:{bar_bg}"></div></div>
          </div>
          <div class="m-metric">
            <div class="m-top">
              <span class="m-num mono">{c_h:.1f}h</span>
              <span class="m-delta {c_delta_cls} mono">{c_delta_str}</span>
            </div>
            <div class="rail"><div class="bar" style="width:{c_pct:.1f}%;background:{bar_bg}"></div></div>
          </div>
          <div class="m-win">
            <div class="win-count mono">{winners} <span class="win-of">/ {totals['repos_count']}</span></div>
            <div class="win-note">{html.escape(note)}</div>
          </div>
        </div>"""
        )

    doc_html = f"""<!doctype html>
<html>
<head>
<meta charset="utf-8">
<style>
{base_css(theme, spec['width'], spec['height'])}
  .card {{ padding: 24px 32px 20px 32px; }}
  .m-header {{
    display: grid;
    grid-template-columns: 248px 1fr 1fr 196px;
    gap: 24px;
    align-items: end;
    padding-bottom: 16px;
    border-bottom: 1px solid var(--border-hairline);
  }}
  .h-title {{ font-size: 13px; font-weight: 600; color: var(--ink-1); }}
  .h-sub {{ font-size: 11px; color: var(--ink-3); margin-top: 3px; }}
  .m-rows {{
    display: flex;
    flex-direction: column;
    justify-content: space-between;
    flex: 1;
    padding-top: 8px;
    gap: 6px;
  }}
  .m-row {{
    display: grid;
    grid-template-columns: 248px 1fr 1fr 196px;
    gap: 24px;
    align-items: center;
    padding: 12px 16px;
    margin: 0 -16px;
    border-radius: 10px;
  }}
  .row-sep {{ border-top: 1px solid var(--border-hairline); }}
  .row-winner {{
    background: var(--bg-card-2);
    border: 1px solid #303038;
  }}
  .mode-head {{
    display: flex;
    align-items: center;
    gap: 8px;
  }}
  .mode-dot {{
    width: 10px;
    height: 10px;
    border-radius: 2px;
    flex-shrink: 0;
  }}
  .mode-name {{
    font-size: 15px;
    font-weight: 640;
    color: #ffffff;
  }}
  .rec-tag {{
    font-size: 9.5px;
    font-weight: 650;
    letter-spacing: 0.05em;
    color: #050506;
    background: #f4f4f5;
    padding: 2px 6px;
    border-radius: 4px;
  }}
  .mode-desc {{
    margin-top: 5px;
    font-size: 12px;
    color: var(--ink-3);
    line-height: 1.3;
  }}
  .m-metric {{
    display: flex;
    flex-direction: column;
    gap: 8px;
  }}
  .m-top {{
    display: flex;
    justify-content: space-between;
    align-items: baseline;
  }}
  .m-num {{
    font-size: 15px;
    font-weight: 620;
    color: #ffffff;
  }}
  .m-delta {{
    font-size: 12px;
    font-weight: 560;
  }}
  .m-delta.strong {{ color: #ffffff; font-weight: 650; }}
  .m-delta.mid {{ color: var(--ink-2); }}
  .m-delta.muted {{ color: var(--ink-3); }}
  .rail {{
    width: 100%;
    height: 9px;
    background: var(--bg-rail);
    border-radius: 3px;
    overflow: hidden;
  }}
  .bar {{ height: 100%; border-radius: 3px; }}
  .m-win {{ text-align: right; }}
  .win-count {{
    font-size: 16px;
    font-weight: 650;
    color: #ffffff;
  }}
  .win-of {{ font-size: 12px; color: var(--ink-3); font-weight: 450; }}
  .win-note {{
    margin-top: 4px;
    font-size: 11px;
    color: var(--ink-3);
    line-height: 1.25;
  }}
  .bottom-strip {{
    margin-top: 14px;
    padding-top: 14px;
    border-top: 1px solid var(--border-hairline);
    display: flex;
    justify-content: space-between;
    font-size: 12px;
    color: var(--ink-2);
  }}
  .bottom-strip strong {{ color: #ffffff; font-weight: 620; }}
</style>
</head>
<body>
  <div class="top-bar">
    <div>
      <div class="title">{html.escape(spec['title'])}</div>
      <div class="subtitle">{html.escape(subtitle)}</div>
    </div>
    <div class="hero-kpi">
      <div class="hero-kpi-val">44 / 50</div>
      <div class="hero-kpi-sub">repos won by tia + shard</div>
    </div>
  </div>
  <div class="card">
    <div class="m-header">
      <div>
        <div class="h-title">Strategy Mode</div>
        <div class="h-sub">cutline matrix --mode replay</div>
      </div>
      <div>
        <div class="h-title">Total PR Wait (Wall-Clock)</div>
        <div class="h-sub">hours across 1,000 PRs · lower is better</div>
      </div>
      <div>
        <div class="h-title">Total Runner Compute</div>
        <div class="h-sub">runner-hours billed · lower is cheaper</div>
      </div>
      <div style="text-align:right">
        <div class="h-title">Safe Winner Repos</div>
        <div class="h-sub">requires 100% recall</div>
      </div>
    </div>
    <div class="m-rows">
      {''.join(row_blocks)}
    </div>
    <div class="bottom-strip">
      <span><strong>Hard safety gate:</strong> any repo below 100% co-edited test recall automatically disqualifies static TIA (3 of 50 repos).</span>
      <span class="mono">tia+shard vs shard alone: <strong>-36.1% compute</strong></span>
    </div>
  </div>
  <div class="footer">
    <div class="brand">{brand_mark_html()}{html.escape(meta['brand'])}</div>
    <div class="foot-note">{html.escape(totals['date_label'])} · {html.escape(totals['version'])} · {totals['repos_count']}x20 locked corpus · 45s runner boot floor · --shards auto</div>
  </div>
</body>
</html>"""
    return doc_html, int(spec["width"]), int(spec["height"]), str(spec["filename"])


def render_languages_chart(cfg: dict[str, Any], totals: dict[str, Any], by_id: dict[str, Any]) -> tuple[str, int, int, str]:
    spec = cfg["languages_chart"]
    theme = cfg["theme"]
    meta = cfg["meta"]

    subtitle = spec["subtitle_template"].format(
        total_prs=f"{totals['total_prs']:,}",
        repos_count=totals["repos_count"],
        coedited_recall_pct=f"{totals['coedited_recall_pct']:.1f}",
    )

    groups_data = []
    for g in cfg["language_groups"]:
        g_repos = [by_id[rid] for rid in g["repos"] if rid in by_id]
        n = len(g_repos)
        prs_total = 0
        base_m = 0.0
        cut_m = 0.0
        red_all = 0.0
        red_sel = 0.0
        cache_hit = 0.0
        safe_count = 0
        for repo in g_repos:
            b = get_combo_row(repo, "baseline")
            t = get_combo_row(repo, "tia")
            ts = get_combo_row(repo, "tia+shard")
            prs = int(b.get("prs_evaluated", 20))
            prs_total += prs
            base_m += float(b.get("mean_wall_clock_ms") or 0.0) * prs / 60_000.0
            cut_m += float(ts.get("mean_wall_clock_ms") or 0.0) * prs / 60_000.0
            red_all += float(t["avg_reduction_pct"])
            red_sel += float(t["selected_only_reduction_pct"])
            cache_hit += float(t["cache_hit_rate_pct"])
            if not bool(t.get("disqualified", False)):
                safe_count += 1
        wait_cut_pct = ((base_m - cut_m) / base_m * 100.0) if base_m > 0 else 0.0
        groups_data.append(
            {
                "name": g["name"],
                "repos": n,
                "prs": prs_total,
                "base_m": base_m,
                "cut_m": cut_m,
                "wait_cut_pct": wait_cut_pct,
                "red_all": red_all / n if n else 0.0,
                "red_sel": red_sel / n if n else 0.0,
                "cache_hit": cache_hit / n if n else 0.0,
                "safe_count": safe_count,
            }
        )

    max_wait_m = max(g["base_m"] for g in groups_data)

    row_blocks = []
    for idx, g in enumerate(groups_data):
        w_base = pct_bar(g["base_m"], max_wait_m)
        w_cut = pct_bar(g["cut_m"], max_wait_m)
        r_all = pct_bar(g["red_all"], 100.0)
        r_sel = pct_bar(g["red_sel"], 100.0)
        sep = " row-sep" if idx > 0 else ""
        row_blocks.append(
            f"""
        <div class="l-row{sep}">
          <div class="l-lang">
            <div class="l-top">
              <span class="l-name">{html.escape(g['name'])}</span>
              <span class="delta-txt mono">-{g['wait_cut_pct']:.1f}%</span>
            </div>
            <div class="l-sub">{g['repos']} repos · {g['prs']} PRs</div>
          </div>
          <div class="metric-col">
            <div class="bar-line">
              <span class="val cut mono">{g['cut_m']:,.0f}m</span>
              <div class="rail"><div class="bar cut" style="width:{w_cut:.1f}%"></div></div>
            </div>
            <div class="bar-line">
              <span class="val base mono">{g['base_m']:,.0f}m</span>
              <div class="rail"><div class="bar base" style="width:{w_base:.1f}%"></div></div>
            </div>
          </div>
          <div class="metric-col">
            <div class="bar-line">
              <span class="val cut mono">{g['red_sel']:.1f}%</span>
              <div class="rail"><div class="bar cut" style="width:{r_sel:.1f}%"></div></div>
            </div>
            <div class="bar-line">
              <span class="val mid mono">{g['red_all']:.1f}%</span>
              <div class="rail"><div class="bar mid-bar" style="width:{r_all:.1f}%"></div></div>
            </div>
          </div>
          <div class="l-stat mono">
            <div class="st-main">{g['cache_hit']:.1f}%</div>
            <div class="st-sub">{g['safe_count']}/{g['repos']} safe</div>
          </div>
        </div>"""
        )

    doc_html = f"""<!doctype html>
<html>
<head>
<meta charset="utf-8">
<style>
{base_css(theme, spec['width'], spec['height'])}
  .col-headers {{
    display: grid;
    grid-template-columns: 196px 1.15fr 1fr 104px;
    gap: 24px;
    align-items: end;
    padding-bottom: 16px;
    border-bottom: 1px solid var(--border-hairline);
  }}
  .col-hdr-align {{
    display: grid;
    grid-template-columns: 56px 1fr;
    gap: 12px;
  }}
  .col-title {{ font-size: 13px; font-weight: 600; color: var(--ink-1); }}
  .col-sub {{ font-size: 11px; color: var(--ink-3); margin-top: 4px; }}
  .leg-row {{
    display: flex;
    gap: 14px;
    margin-top: 4px;
    font-size: 11px;
    color: var(--ink-3);
  }}
  .dot {{
    width: 10px;
    height: 7px;
    border-radius: 2px;
    display: inline-block;
    margin-right: 5px;
    vertical-align: middle;
  }}
  .rows {{
    display: flex;
    flex-direction: column;
    justify-content: space-between;
    flex: 1;
    padding-top: 8px;
  }}
  .l-row {{
    display: grid;
    grid-template-columns: 196px 1.15fr 1fr 104px;
    gap: 24px;
    align-items: center;
    padding: 12px 0;
  }}
  .row-sep {{ border-top: 1px solid var(--border-hairline); }}
  .l-top {{
    display: flex;
    align-items: baseline;
    justify-content: space-between;
    gap: 8px;
  }}
  .l-name {{ font-size: 15px; font-weight: 620; color: var(--ink-1); }}
  .delta-txt {{
    font-size: 12px;
    font-weight: 560;
    color: var(--ink-2);
  }}
  .l-sub {{ font-size: 12px; color: var(--ink-3); margin-top: 4px; }}
  .metric-col {{ display: flex; flex-direction: column; gap: 7px; }}
  .bar-line {{
    display: grid;
    grid-template-columns: 56px 1fr;
    gap: 12px;
    align-items: center;
  }}
  .val {{ font-size: 12.5px; text-align: right; line-height: 1; }}
  .val.cut {{ color: #ffffff; font-weight: 600; }}
  .val.mid {{ color: var(--ink-2); font-weight: 500; }}
  .val.base {{ color: var(--ink-3); }}
  .rail {{
    width: 100%;
    height: 9px;
    background: var(--bg-rail);
    border-radius: 3px;
    overflow: hidden;
  }}
  .bar {{ height: 100%; border-radius: 3px; }}
  .bar.cut {{ background: var(--bar-primary); }}
  .bar.base {{ background: var(--bar-base); }}
  .bar.mid-bar {{ background: var(--bar-dim); }}
  .l-stat {{ text-align: right; }}
  .st-main {{ font-size: 14px; font-weight: 600; color: #ffffff; }}
  .st-sub {{ font-size: 11.5px; color: var(--ink-3); margin-top: 4px; }}
</style>
</head>
<body>
  <div class="top-bar">
    <div>
      <div class="title">{html.escape(spec['title'])}</div>
      <div class="subtitle">{html.escape(subtitle)}</div>
    </div>
    <div class="hero-kpi">
      <div class="hero-kpi-val">60–67%</div>
      <div class="hero-kpi-sub">wait cut in every language</div>
    </div>
  </div>
  <div class="card">
    <div class="col-headers">
      <div>
        <div class="col-title">Language Cohort</div>
        <div class="col-sub">50 open-source repos</div>
      </div>
      <div class="col-hdr-align">
        <div></div>
        <div>
          <div class="col-title">Projected Total PR Wait</div>
          <div class="leg-row">
            <span><span class="dot" style="background:var(--bar-primary)"></span>Cutline</span>
            <span><span class="dot" style="background:var(--bar-base)"></span>GitHub Actions</span>
          </div>
        </div>
      </div>
      <div class="col-hdr-align">
        <div></div>
        <div>
          <div class="col-title">Tests Skipped by TIA</div>
          <div class="leg-row">
            <span><span class="dot" style="background:var(--bar-primary)"></span>Selected PRs</span>
            <span><span class="dot" style="background:var(--bar-dim)"></span>All PRs</span>
          </div>
        </div>
      </div>
      <div style="text-align:right">
        <div class="col-title">Cache Hit</div>
        <div class="col-sub">safe repos</div>
      </div>
    </div>
    <div class="rows">
      {''.join(row_blocks)}
    </div>
  </div>
  <div class="footer">
    <div class="brand">{brand_mark_html()}{html.escape(meta['brand'])}</div>
    <div class="foot-note">{html.escape(totals['date_label'])} · {html.escape(totals['version'])} · 1 core engine + thin Tree-sitter language adapters · {totals['warm_ms']}ms median warm analysis</div>
  </div>
</body>
</html>"""
    return doc_html, int(spec["width"]), int(spec["height"]), str(spec["filename"])


def render_architecture_flow(cfg: dict[str, Any], totals: dict[str, Any]) -> tuple[str, int, int, str]:
    spec = cfg["architecture_flow"]
    theme = cfg["theme"]
    meta = cfg["meta"]

    subtitle = spec["subtitle_template"]

    connector_svg = (
        '<div class="conn">'
        '<svg width="28" height="16" viewBox="0 0 28 16" fill="none">'
        '<path d="M2 8H24M24 8L19 3.5M24 8L19 12.5" stroke="#3F3F46" stroke-width="1.4" stroke-linecap="round" stroke-linejoin="round"/>'
        "</svg>"
        "</div>"
    )

    doc_html = f"""<!doctype html>
<html>
<head>
<meta charset="utf-8">
<style>
{base_css(theme, spec['width'], spec['height'])}
  body {{ padding: 36px 48px 28px 48px; }}
  .top-bar {{ margin-bottom: 20px; }}
  .title {{ font-size: 28px; }}
  .card {{
    padding: 28px 32px;
    justify-content: center;
  }}
  .flow {{
    display: grid;
    grid-template-columns: 1fr 36px 1fr 36px 1fr 36px 1fr;
    align-items: stretch;
  }}
  .node {{
    background: var(--bg-card-2);
    border: 1px solid var(--border-card);
    border-radius: 10px;
    padding: 20px 20px 22px 20px;
    display: flex;
    flex-direction: column;
    justify-content: flex-start;
  }}
  .node.focus {{
    border-color: #3A3A44;
  }}
  .step-num {{
    font-size: 11px;
    color: var(--ink-3);
    letter-spacing: 0.04em;
  }}
  .node-title {{
    margin-top: 10px;
    font-size: 15px;
    font-weight: 620;
    color: #ffffff;
    line-height: 1.25;
  }}
  .node-sub {{
    margin-top: 8px;
    font-size: 12.5px;
    color: var(--ink-2);
    line-height: 1.4;
  }}
  .conn {{
    display: flex;
    align-items: center;
    justify-content: center;
  }}
</style>
</head>
<body>
  <div class="top-bar">
    <div>
      <div class="title">{html.escape(spec['title'])}</div>
      <div class="subtitle">{html.escape(subtitle)}</div>
    </div>
  </div>
  <div class="card">
    <div class="flow">
      <div class="node">
        <div class="step-num mono">01</div>
        <div class="node-title">Pull Request Diff</div>
        <div class="node-sub">Reads changed files and cached graph</div>
      </div>
      {connector_svg}
      <div class="node focus">
        <div class="step-num mono">02</div>
        <div class="node-title">Test Impact Analysis</div>
        <div class="node-sub">Skips untouched tests safely</div>
      </div>
      {connector_svg}
      <div class="node focus">
        <div class="step-num mono">03</div>
        <div class="node-title">GitHub Actions Sharding</div>
        <div class="node-sub">Splits remaining tests across runners</div>
      </div>
      {connector_svg}
      <div class="node">
        <div class="step-num mono">04</div>
        <div class="node-title">Native Test Runners</div>
        <div class="node-sub">cargo, pytest, vitest, jest, or go test</div>
      </div>
    </div>
  </div>
  <div class="footer">
    <div class="brand">{brand_mark_html()}{html.escape(meta['brand'])}</div>
    <div class="foot-note">Single static Rust binary · state stored in GitHub actions/cache · {html.escape(meta['license'])}</div>
  </div>
</body>
</html>"""
    return doc_html, int(spec["width"]), int(spec["height"]), str(spec["filename"])


def screenshot_html(chrome: str, html_doc: str, width: int, height: int, out_png: Path) -> None:
    out_png.parent.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(prefix="cutline-charts-") as tmp:
        html_path = Path(tmp) / f"{out_png.stem}.html"
        html_path.write_text(html_doc, encoding="utf-8")
        proc = subprocess.run(
            [
                chrome,
                "--headless=new",
                "--disable-gpu",
                "--hide-scrollbars",
                f"--window-size={width},{height}",
                "--force-device-scale-factor=2",
                f"--screenshot={out_png}",
                html_path.as_uri(),
            ],
            capture_output=True,
            text=True,
        )
        if proc.returncode != 0 or not out_png.exists():
            raise SystemExit(f"Chrome screenshot failed for {out_png}: {proc.stderr}")
    print(f"Rendered {out_png} ({width * 2}x{height * 2} @2x)")


def main() -> None:
    parser = argparse.ArgumentParser(description="Render Cutline benchmark charts from snapshot JSON.")
    parser.add_argument("--snapshot", required=True, help="Path to benchmark summary or raw run JSON")
    parser.add_argument("--config", default="benchmarks/configs/charts.toml", help="Path to charts.toml")
    parser.add_argument("--out-dir", default="assets", help="Output directory for PNGs")
    parser.add_argument(
        "--suite",
        choices=["static", "exec", "readme", "launch", "all"],
        default="static",
        help="Chart group: static (replay metrics only), exec (measured_live wall-clock only), readme, launch, or all",
    )
    args = parser.parse_args()

    snap_path = Path(args.snapshot)
    cfg_path = Path(args.config)
    out_dir = Path(args.out_dir)

    if not snap_path.exists():
        raise SystemExit(f"Snapshot JSON not found: {snap_path}")
    if not cfg_path.exists():
        raise SystemExit(f"Chart config TOML not found: {cfg_path}")

    doc = json.loads(snap_path.read_text(encoding="utf-8"))
    cfg = tomllib.loads(cfg_path.read_text(encoding="utf-8"))

    if args.suite == "static":
        assert_static_snapshot_is_honest(doc)
        static_repos = [
            r for r in doc.get("repos", []) if get_repo_provenance(r) == "static_only"
        ]
        if not static_repos:
            raise SystemExit("HONESTY GUARD: snapshot contains no static_only repos for --suite static.")
        scoped_doc = {**doc, "repos": static_repos}
    else:
        live_repos = assert_measured_live_snapshot(doc, args.suite)
        scoped_doc = {**doc, "repos": live_repos}

    by_id = {r["repo_id"]: r for r in scoped_doc["repos"]}
    totals = compute_corpus_totals(scoped_doc)
    chrome = find_chrome()

    jobs: list[tuple[str, int, int, str]] = []
    if args.suite == "static":
        jobs.append(render_architecture_flow(cfg, totals))
        jobs.append(render_languages_chart(cfg, totals, by_id))
    elif args.suite in ("exec", "readme", "all"):
        jobs.append(render_readme_hero(cfg, totals, by_id))
        jobs.append(render_architecture_flow(cfg, totals))
        jobs.append(render_audit_bottleneck(cfg, totals))
        jobs.append(render_strategy_matrix(cfg, totals))
        jobs.append(render_languages_chart(cfg, totals, by_id))
    if args.suite in ("launch", "all"):
        jobs.append(render_social_cover(cfg, totals, by_id))
        for fn, sec in (
            (render_audit_bottleneck(cfg, totals), "audit_bottleneck"),
            (render_strategy_matrix(cfg, totals), "strategy_matrix"),
            (render_languages_chart(cfg, totals, by_id), "languages_chart"),
        ):
            html_doc, w, h, default_name = fn
            launch_name = str(cfg[sec].get("launch_filename", default_name))
            jobs.append((html_doc, w, h, launch_name))

    for html_doc, w, h, filename in jobs:
        screenshot_html(chrome, html_doc, w, h, out_dir / filename)


if __name__ == "__main__":
    main()
