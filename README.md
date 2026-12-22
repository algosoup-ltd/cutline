<div align="center">

<br />

<img src="assets/logo.svg" alt="Cutline" width="64" height="64" />

<h1>Cutline</h1>

<p>
  <strong>Drop-in GitHub Actions test acceleration in a single Rust binary.</strong><br />
  Cut PR wait time by 63% with symbol-level Test Impact Analysis and Amdahl-calibrated sharding.<br />
  Zero external servers. Zero hosted SaaS. Zero build-system rewrites.
</p>

<p>
  <a href="https://github.com/algosoup-ltd/cutline/actions/workflows/ci.yml"><img src="https://img.shields.io/github/actions/workflow/status/algosoup-ltd/cutline/ci.yml?branch=main&style=flat-square&label=CI&labelColor=0c0c0e" alt="CI" /></a>
  <a href="https://github.com/algosoup-ltd/cutline/releases"><img src="https://img.shields.io/github/v/release/algosoup-ltd/cutline?style=flat-square&label=Release&color=f4f4f5&labelColor=0c0c0e" alt="Release" /></a>
  <a href="LICENSE"><img src="https://img.shields.io/badge/License-Apache_2.0-f4f4f5?style=flat-square&labelColor=0c0c0e" alt="Apache-2.0 License" /></a>
  <a href="#benchmarks"><img src="https://img.shields.io/badge/Benchmarked-1%2C000_Real_PRs-f4f4f5?style=flat-square&labelColor=0c0c0e" alt="1,000 Real PRs Benchmarked" /></a>
  <a href="action.yml"><img src="https://img.shields.io/badge/GitHub_Action-Drop--in-f4f4f5?style=flat-square&labelColor=0c0c0e" alt="GitHub Action" /></a>
</p>

<p>
  <a href="#quick-start">Quick Start</a> &nbsp;·&nbsp;
  <a href="#why-cutline">Why Cutline</a> &nbsp;·&nbsp;
  <a href="#how-it-works">How It Works</a> &nbsp;·&nbsp;
  <a href="#benchmarks">Benchmarks</a> &nbsp;·&nbsp;
  <a href="#safety-guarantees">Safety</a> &nbsp;·&nbsp;
  <a href="#cli--roadmap">CLI &amp; Roadmap</a>
</p>

<br />

<img src="assets/benchmark-50x20.png" alt="Cutline 50-repository 1,000-PR benchmark" width="100%" />

</div>

<br />

| **-63.2% PR Wait** | **99.7% Recall** | **812 ms Warm** | **0 External Servers** |
| :---: | :---: | :---: | :---: |
| `91.7 hours` saved across `1,000` locked PRs on `50` OSS repos | Certified `100%` safe on `47/50` repos; fails closed automatically | Tree-sitter incremental AST graph stored in `1.38 MiB` `actions/cache` | Single static Rust binary &amp; GitHub Action (`Apache-2.0`) |

---

## Why Cutline

Before writing a line of code, we audited **50 active open-source GitHub Actions pipelines** spanning 15 languages (`1,891` active jobs, `171` runner-hours classified at `99.4%` coverage).

Everyone blames Docker image pulls or slow GitHub runners. The data showed something completely different: **test execution consumes `68.3%` of critical-path PR wait time**, while Docker takes **`0.9%`** (and was the #1 bottleneck in `0` of `50` repositories).

<img src="assets/ci-bottleneck.png" alt="Where GitHub Actions PR time actually goes across 50 repos" width="100%" />

<br />

### How Cutline compares

| Approach | Setup Time | External Server / SaaS | Keeps Native Runners (`cargo`, `pytest`, `vitest`, `go test`) | Skips Untouched Tests | Kills Shard Skew | Cost |
|---|---:|:---:|:---:|:---:|:---:|---|
| **Standard GitHub Actions** | — | No | Yes | No (`100%` every push) | Manual | Runner minutes |
| **Bigger / 3P Runners** | 5 min | Vendor fleet | Yes | No (`100%` every push) | No | Scales linearly with suite |
| **Hosted CI Intelligence SaaS** | Hours | Required | Partial | Yes | Partial | Per-seat / per-minute |
| **Bazel / Buck2** | Months | Remote cache | Rewritten | Yes | Yes | Dedicated build team |
| **Cutline** | **2 min** | **None (`actions/cache`)** | **Yes** | **Yes (fail-closed)** | **Yes (LPT + Boulder)** | **Free (Apache 2.0)** |

---

## Quick Start

Cutline ships as both a **drop-in GitHub Action** (`algosoup-ltd/cutline@v0.1.0`) and a **standalone Rust CLI** (`cutline`). Every module is opt-in: run `tia` alone, `shard` alone, or `tia+shard` together.

### 1. Drop into `.github/workflows/ci.yml`

```yaml
name: CI
on: [pull_request]

jobs:
  plan:
    runs-on: ubuntu-latest
    outputs:
      matrix: ${{ steps.cutline.outputs.matrix }}
    steps:
      - uses: actions/checkout@v4
        with:
          fetch-depth: 0
      - id: cutline
        uses: algosoup-ltd/cutline@v0.1.1
        with:
          mode: tia+shard     # 'tia', 'shard', or 'tia+shard'
          shards: auto        # Amdahl knee solver (45s default runner boot)

  test:
    needs: plan
    runs-on: ubuntu-latest
    strategy:
      fail-fast: false
      matrix: ${{ fromJson(needs.plan.outputs.matrix) }}
    steps:
      - uses: actions/checkout@v4
        with:
          fetch-depth: 0
      - uses: algosoup-ltd/cutline@v0.1.1
        with:
          mode: tia+shard
          shard_index: ${{ matrix.shard }}
          exec: "true"        # runs native cargo / pytest / vitest / jest / go test
```

> **Shadow mode first:** pass `shadow: "true"` to compute exact selection savings and print `$GITHUB_STEP_SUMMARY` reports on every PR while continuing to execute 100% of your suite until you trust the numbers.

### 2. Benchmark your own git history locally (zero CI edits)

Install the CLI and run `cutline matrix` against your last 10 commits before touching a single line of YAML:

```bash
# Install from source (or grab a prebuilt tarball from GitHub Releases)
cargo install --git https://github.com/algosoup-ltd/cutline cutline-cli

# Dry-run 2^k ablation (baseline vs tia vs shard vs tia+shard) on your last 10 commits
cutline matrix --repo . --latest 10 --mode replay
```

```text
cutline matrix — 10 commits (mode: replay, boot: 45s, shards: auto)

COMBO        RECALL   TESTS SKIPPED   FALLBACK   WARM MS   AVG WAIT    COMPUTE   VERDICT
baseline     100.0%            0.0%       0.0%       0ms     16.9m      16.9m    baseline
tia          100.0%           66.3%      20.0%     412ms      7.8m       7.8m    safe (-53.8% compute)
shard        100.0%            0.0%       0.0%       0ms      6.4m      38.4m    safe (+127% compute)
tia+shard    100.0%           66.3%      20.0%     412ms      5.6m      18.2m    SAFE WINNER (-67.0% wait)
```

Want ground-truth execution? Pass `--mode exec` to run every combination inside isolated detached git worktrees (`cutline matrix` automatically disqualifies any mode that misses a failing commit).

---

## How It Works

Cutline keeps all core acceleration logic (`cutline-tia`, `cutline-shard`, `cutline-matrix`) **100% language-agnostic**. Language parsing, test discovery, and native command construction live behind a strict `LanguageAdapter` trait enforced in CI by `just arch-check`.

<img src="assets/architecture-flow.png" alt="Cutline PR execution architecture and LanguageAdapter seam" width="100%" />

<br />

### Module 1: `cutline tia` (Symbol-Level Test Impact Analysis)
- Parses repositories in parallel with **Tree-sitter** into a zstd-compressed symbol, import, barrel re-export, and test graph (`1.38 MiB` median in `actions/cache`).
- Hashes AST bodies with comments, whitespace, and TypeScript type-only syntax stripped, so editing `square()` skips `test_sqrt()` even inside the same file.
- Supports **Gen 2 hybrid coverage** (`cutline coverage ingest`): feed standard `coverage.py` JSON, LCOV, Vitest/Istanbul JSON, or Go coverprofiles from nightly `main` runs to union exact dynamic line coverage directly into the static graph for HTTP/DI/browser E2E suites.

### Module 2: `cutline shard` (Timing-Aware LPT + Boulder Splitting + Amdahl Auto)
- Ingests standard **JUnit XML**, **CTRF JSON**, or **`go test -json`** reports into an EWMA timing store with hierarchical cold-start fallbacks (`exact test → file median → directory median → global median`).
- Packs shards via **Longest Processing Time (LPT)** bin-packing (`1.01×` average skew across 50 repos).
- **Level 2 Boulder Splitting:** whenever a single heavy test file exceeds `1.25×` the average shard budget, Cutline automatically splits that file down to individual test filters (`pytest nodeid`, `vitest -t`, `cargo test`, `go test -run`) across multiple runners.
- **Boot-aware `--shards auto`:** models total wall-clock time via Amdahl's law (`T(n) = boot + T_work / n`) and stops adding runners the moment an extra runner improves wall-clock time by less than 10%.

---

## Benchmarks

We keep **directly measured replay metrics**, **Amdahl wall-clock/compute projections**, and **live test-runner executions** strictly separated.

### Pick your tradeoff: `cutline matrix` across 1,000 locked PRs

Evaluated across the **20 most recent consecutive non-merge commits** on `main` across **50 open-source repositories** (`1,000` unmodified PRs, `0` cherry-picking, `0` errors). Projected PR wait and runner compute are anchored to each repository's live `p75` GitHub Actions `pull_request` duration (`45s` fixed runner boot).

<img src="assets/cutline-matrix.png" alt="cutline matrix 4-mode PR wait vs runner compute tradeoff across 1,000 PRs" width="100%" />

<br />

- **`tia` alone (zero extra runners):** cuts both PR wait time and GitHub Actions compute spend by **`32.1%`** (`145.2h → 98.5h`).
- **`shard` alone:** cuts PR wait by `59.1%` (`145.2h → 59.4h`), while tripling runner compute (`436.4h`, `+200.6%`).
- **`tia + shard` (safe winner on `44/50` repos):** cuts PR wait by **`63.2%`** (`145.2h → 53.3h`, **`91.7 hours` saved** across the safe-winner cohort) while burning **`36.1%` less compute** than sharding alone.

### Consistent gains across all four languages and polyglot monorepos

<img src="assets/languages-50x20.png" alt="Cutline benchmark results across Rust, Python, TypeScript/JS, Go, and Polyglot" width="100%" />

<br />

### Live End-to-End Execution (`--exec` &amp; `cutline shard`)

To ground the replay model against real test runners and real bug catching, we executed actual test suites on passing and zero-test-file regression commits across all four languages:

| Language | Repository &amp; Target | Baseline | Cutline (`tia` / `shard`) | Measured Speedup | Live Bug Recall |
|---|---|---:|---:|---:|---:|
| **Go** | `argoproj/argo-cd` (`223` packages, `11,911` tests) | `319.6 s` (`5.33m`) | `50.5 s` pass · `44.8 s` regression (`339 ms` warm) | **`6.33×` / `7.13×`** | **`100%`** |
| **Python** | `pydantic/pydantic` (`10,108` tests) | `10.16 s` | `2.03 s` (`283 ms` warm, `90.3%` AST reduction) | **`5.00×`** | **`100%`** |
| **TypeScript** | `immich-app/immich` (`web:unit` localized · 4-shard LPT) | `21.36 s` · `138.4 s` naive | `2.55 s` · `57.2 s` LPT (`1.07×` live skew) | **`8.37×`** · **`2.42×`** vs naive | **`100%`** |
| **Rust** | `algosoup-ltd/cutline` (`--mode exec` worktree ablation) | `43` tests | `2/22` localized (`119 ms` warm) | **`-90.9%`** tests | **`100%`** |

<details>
<summary><strong>Reproduce the locked 50 × 20 benchmark and regenerate all README charts</strong></summary>

<br />

Every repository, live GitHub Actions `p75` baseline, and 40-character commit SHA pair is pinned in version control:
- Corpus config: [benchmarks/configs/scale-50x20.toml](benchmarks/configs/scale-50x20.toml)
- Locked 1,000-PR SHAs: [benchmarks/locks/scale-50x20-v1.lock.json](benchmarks/locks/scale-50x20-v1.lock.json)
- Tracked summary baseline: [benchmarks/results/baselines/scale-50x20-v1-summary.json](benchmarks/results/baselines/scale-50x20-v1-summary.json)
- Chart definitions: [benchmarks/configs/charts.toml](benchmarks/configs/charts.toml)

```bash
# Re-run the locked 1,000-PR benchmark corpus
just benchmark benchmarks/configs/scale-50x20.toml

# Diff two benchmark runs apples-to-apples
just benchmark-diff <old-snapshot.json> <new-snapshot.json>

# Regenerate all 5 README PNGs directly from any saved snapshot JSON
just charts
```

</details>

---

## Safety Guarantees

Zero missed regressions outranks maximum speedup. Whenever static analysis cannot guarantee completeness, Cutline widens automatically rather than guessing:

| Diff Surface | Automatic Behaviour | Why |
|---|---|---|
| `.github/workflows/`, `.github/actions/`, `cutline.toml` | **Full-suite fallback** | CI wiring or Cutline config itself changed |
| Root lockfiles (`Cargo.lock`, `pnpm-lock.yaml`, `uv.lock`, `go.sum`, etc.) | **Full-suite fallback** | Transitive dependency versions changed workspace-wide |
| Database migrations (`migrations/`, `prisma/`, `alembic/`) | **Full-suite fallback** | Schema changes affect tests without static imports |
| Shallow clone / missing `merge-base` | **Full-suite fallback** | Incomplete git history cannot be safely diffed |
| Nested package lockfile / `Cargo.toml` / `package.json` | **Package fallback** | Scoped to enclosing workspace package unless crossing FFI |
| Rust `build.rs`, `proc-macro`, `pyo3` / `napi` / `wasm-bindgen` | **Package / workspace fallback** | Compile-time codegen or cross-language boundary |
| Python `conftest.py`, `importlib` dynamic loading | **Subtree / package fallback** | Fixture injection or runtime dynamic imports |
| Go `init()` / `TestMain` / `go:embed` | **Package fallback** | Implicit package-level side effects |
| HTTP / DI / browser E2E suites without static edges | **`cutline coverage ingest`** | Unions exact dynamic line coverage from nightly `main` runs |

> **Empirical honesty:** Across our 50-repo corpus, `47/50` repositories certified at `100%` co-edited test recall (`99.7%` aggregate). On `3/50` repositories (`ripgrep`, `vite`, `react-router`), at least one PR edited a test outside static import reach; `cutline matrix` automatically disqualified static TIA on those three and selected standalone `shard` or `baseline` as the safe winner.

---

## CLI &amp; Roadmap

| Command | Standalone Purpose | Status |
|---|---|---|
| `cutline tia` | Symbol/file-level Tree-sitter TIA with ancestor cache, Gen 2 coverage union, and fail-closed safety | Shipped (`v0.1.0`) |
| `cutline shard` | EWMA timing-aware LPT bin-packing, Level 2 boulder splitting, and Amdahl `--shards auto` | Shipped (`v0.1.0`) |
| `cutline matrix` | `2^k` empirical ablation harness (`--mode replay` or isolated worktree `--mode exec`) | Shipped (`v0.1.0`) |
| `cutline coverage ingest` | Ingest `coverage.py` JSON, LCOV, Vitest/Istanbul JSON, or Go `coverprofile` into the graph | Shipped (`v0.1.0`) |
| `cutline timings ingest` | Ingest JUnit XML, CTRF JSON, or `go test -json` reports into `.cutline/timings.bin.zst` | Shipped (`v0.1.0`) |
| `cutline filter` | Fail-first test ordering and flake quarantine ([#7](https://github.com/algosoup-ltd/cutline/issues/7)) | Planned |
| `cutline optimise` | Telemetry-driven automatic module selector ([#9](https://github.com/algosoup-ltd/cutline/issues/9)) | Planned |

**Supported languages today:** Rust (`cargo test`), Python (`pytest`), TypeScript / JavaScript (`vitest`, `jest`, `node --test`, `.svelte`), and Go (`go test`).  
**Tracked next:** Extended adapters for C/C++, Java/Kotlin, Dart/Flutter, Ruby, and PHP ([#10](https://github.com/algosoup-ltd/cutline/issues/10)) · Code-first `docs/` &amp; `llms.txt` ([#11](https://github.com/algosoup-ltd/cutline/issues/11)) · `crates.io` &amp; GitHub Actions Marketplace ([#15](https://github.com/algosoup-ltd/cutline/issues/15)).

<details>
<summary><strong>Optional configuration (<code>cutline.toml</code>) &amp; local development commands</strong></summary>

<br />

Cutline works with zero configuration. Add an optional `cutline.toml` at your repo root only when overriding defaults (unknown keys are rejected strictly):

```toml
# Extra paths that always force a full test run
global_fail_closed_globs = ["config/production/**", "schema/**"]
ignore_globs = ["docs/**", "fixtures/generated/**"]

# Amdahl --shards auto & Level 2 boulder splitting
shard_boot_seconds = 45
shard_boulder_ratio = 1.25
shard_min_marginal_gain_pct = 10.0
cache_max_delta_files = 500
```

**Local development:**

```bash
just verify    # fmt --check + clippy -D warnings + workspace tests + arch DAG check
just build     # optimized release binary (target/release/cutline)
just benchmark benchmarks/configs/smoke.toml
just charts    # regenerate all README visuals from benchmarks/results/baselines/scale-50x20-v1-summary.json
```

</details>

---

<div align="center">

Built by <a href="https://www.algosoup.ai"><strong>Algosoup</strong></a> · Licensed under <a href="LICENSE"><strong>Apache 2.0</strong></a>

</div>
