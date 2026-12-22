# Cutline

[![CI](https://github.com/algosoup-ltd/cutline/actions/workflows/ci.yml/badge.svg)](https://github.com/algosoup-ltd/cutline/actions/workflows/ci.yml)
[![License: Apache-2.0](https://img.shields.io/badge/License-Apache_2.0-blue.svg)](LICENSE)

**Drop-in GitHub Actions test acceleration in a single Rust binary.** Cutline runs symbol-level Test Impact Analysis and timing-aware Amdahl sharding directly inside your existing GitHub Actions workflows, with zero external servers, zero hosted SaaS control planes, and zero build-system rewrites.

Built by [Algosoup](https://www.algosoup.ai) and licensed under Apache 2.0.

![Cutline 50-repo 1,000-PR benchmark](assets/benchmark-50x20.png)

---

## Quick Start

### 1. Drop into GitHub Actions

Add Cutline as a planning job in `.github/workflows/ci.yml`. Enable `tia`, `shard`, or `tia+shard` independently; state lives in `actions/cache` (~1.4 MiB median) and reports write to `$GITHUB_STEP_SUMMARY`.

```yaml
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
        uses: algosoup-ltd/cutline@v0.1.0
        with:
          mode: tia+shard
          shards: auto
```

### 2. Measure savings on your own repo first (zero CI edits)

Before changing a line of CI, run `cutline matrix` locally across your last 10 commits to measure exact test selection, fallback rate, recall, and projected wall-clock impact:

```bash
cargo install --git https://github.com/algosoup-ltd/cutline cutline-cli
cutline matrix --repo . --latest 10 --mode replay
```

Want ground-truth execution? Pass `--mode exec` to run `baseline`, `tia`, `shard`, and `tia+shard` in isolated detached git worktrees (`cutline matrix` automatically disqualifies any module combination that misses a real failing PR).

---

## Empirical Benchmarks

We separate **live test execution** (actual runner wall-clock time and bug recall) from our **50-repository × 20-PR replay corpus** (`1,000` real consecutive commits, pinned in git for strict version-over-version diffs).

### Live End-to-End Execution (`--exec` & `cutline shard`)

Every run executed the repository's real test runner on passing and zero-test-file regression commits:

| Language | Repository & Target | Baseline | Cutline (`tia` / `shard`) | Measured Speedup | Failure Recall |
|---|---|---:|---:|---:|---:|
| **Go** | `argoproj/argo-cd` (`223` packages, `11,911` tests) | `319.6 s` (`5.33m`) | `50.5 s` pass · `44.8 s` regression (`339 ms` warm) | **`6.33×` / `7.13×`** | **`100%`** |
| **Python** | `pydantic/pydantic` (`10,108` tests) | `10.16 s` | `2.03 s` (`283 ms` warm, `90.3%` AST reduction) | **`5.00×`** | **`100%`** |
| **TypeScript** | `immich-app/immich` (`web:unit` localized · broad 4-shard LPT) | `21.36 s` · `138.4 s` naive 4-shard | `2.55 s` · `57.2 s` LPT 4-shard (`1.07×` live skew) | **`8.37×`** · **`2.42×`** vs naive split | **`100%`** |
| **Rust** | `algosoup-ltd/cutline` (`--mode exec` worktree ablation) | `43` tests | `2/22` localized (`119 ms` warm) | **`-90.9%`** tests | **`100%`** |

### 50 Repositories × 20 Consecutive PRs (`1,000` Real PRs)

Tested against the **20 most recent consecutive non-merge commits** on `main` across 50 active open-source repositories (`0` cherry-picking, `0` errors). Test reduction, fallback rates, cache hit rate, analysis latency, and co-edited test recall are **directly measured** on all `1,000` real git diffs; PR wait times are **Amdahl-projected** from each repository's live GitHub Actions `p75` pull-request workflow duration (`45s` fixed runner boot).

- **Directly measured (`1,000` PRs):** **`50.8%`** average test reduction across all PRs (**`76.8%`** on selected non-fallback PRs) · `26.6%` full fallback · `13.0%` package fallback · **`99.7%`** co-edited test recall (`47/50` repos certified 100% safe) · **`76.1%`** incremental cache hit rate · **`812 ms`** median warm analysis · **`1.38 MiB`** median zstd cache · **`1.01×`** avg LPT shard skew (`29` automatic boulder splits)
- **Projected GHA wall-clock (`1,000` PRs, `145.2` baseline hours):**
  - `tia` alone (zero extra runners): `145.2h → 98.5h` (**`-32.1%` wait time and `-32.1%` runner compute**)
  - `shard` alone: `145.2h → 59.4h` (`-59.1%` wait time, `436.4h` total runner compute)
  - `tia + shard` (safe winner on `44/50` repos): `145.2h → 53.4h` (**`-63.2%` wait time**, **`91.7 hours` saved**, using **`36.1%` less compute** than sharding alone)

| Language Group | Repos / PRs | TIA Reduction (All / Selected) | Full / Pkg Fallback | Cache Hit | Projected Wait (`base → tia+shard`) |
|---|---:|---:|---:|---:|---:|
| **Rust** | `12` / `240` | `46.8% / 70.2%` | `32.9% / 13.3%` | `75.8%` | `2,800m → 1,018m` (`-63.7%`) |
| **Python** | `12` / `240` | `59.0% / 76.0%` | `18.8% / 6.7%` | `77.1%` | `1,482m → 563m` (`-62.0%`) |
| **TypeScript / JS** | `12` / `240` | `50.3% / 84.8%` | `24.2% / 21.2%` | `79.2%` | `907m → 358m` (`-60.5%`) |
| **Go** | `10` / `200` | `46.1% / 71.7%` | `31.5% / 7.0%` | `72.5%` | `2,996m → 1,086m` (`-63.8%`) |
| **Polyglot** (`immich`, `lancedb`, `firecrawl`, `polars`) | `4` / `80` | `51.6% / 90.7%` | `26.2% / 21.2%` | `73.8%` | `525m → 176m` (`-66.5%`) |

> **Honest safety boundary:** On `3/50` repositories (`ripgrep`, `vite`, `react-router`), at least one PR modified a test outside static import reach; `cutline matrix` refused to certify static TIA on those repos and selected standalone sharding or baseline automatically. For HTTP/DI/browser E2E suites without static import edges, pair TIA with `cutline coverage ingest` (Gen 2 hybrid coverage).

**Reproduce locally:** Every repository, baseline duration, and exact commit pair is pinned in [scale-50x20.toml](benchmarks/configs/scale-50x20.toml) and [scale-50x20-v1.lock.json](benchmarks/locks/scale-50x20-v1.lock.json) (summary metrics in [scale-50x20-v1-summary.json](benchmarks/results/baselines/scale-50x20-v1-summary.json)):

```bash
just benchmark benchmarks/configs/scale-50x20.toml
just benchmark-diff <old-snapshot.json> <new-snapshot.json>
```

---

## Modular CLI & Architecture

Every Cutline module is **100% language-agnostic** and works completely standalone (zero requirement to combine modules). Language parsing, test discovery, and runner command construction live strictly behind a narrow `LanguageAdapter` trait enforced in CI by `just arch-check`.

| Command | Standalone Purpose | Status |
|---|---|---|
| `cutline tia` | Symbol/file-level Tree-sitter TIA with ancestor incremental cache, Gen 2 line coverage union, and fail-closed safety rules | Shipped (`v0.1.0`) |
| `cutline shard` | EWMA timing-aware LPT bin-packing, Level 2 automatic single-file straggler splitting ("break the boulder"), and boot-aware `--shards auto` Amdahl solver | Shipped (`v0.1.0`) |
| `cutline coverage ingest` | Ingest `coverage.py` JSON (`--show-contexts`), LCOV (`TN:`), Vitest/Istanbul per-test JSON, or Go `coverprofile` into the cached graph | Shipped (`v0.1.0`) |
| `cutline timings ingest` | Ingest JUnit XML, CTRF JSON, or `go test -json` reports into `.cutline/timings.bin.zst` | Shipped (`v0.1.0`) |
| `cutline matrix` | `2^k` empirical ablation harness (`baseline`, `tia`, `shard`, `tia+shard`) in `--mode replay` or isolated worktree `--mode exec` | Shipped (`v0.1.0`) |
| `cutline filter` | Fail-first test ordering and flake quarantine (`#7`) | Planned |
| `cutline optimise` | Telemetry-driven automatic module selector (`#9`) | Planned |

```mermaid
flowchart LR
    DIFF["PR Diff (merge-base..head)"] --> CACHE["actions/cache Graph + Timings (~1.4 MiB)"]
    CACHE --> MOD["Standalone Module(s): tia | shard | matrix"]
    MOD --> ADAP["Thin Adapters: Rust · Python · TS/JS · Go"]
    ADAP --> RUN["Native Runner Commands (cargo / pytest / vitest / jest / node --test / go test)"]
    RUN --> SUM["$GITHUB_STEP_SUMMARY + Updated Cache"]
```

### Fail-Closed Safety Invariants

Zero missed regressions outranks maximum speedup:

- **Symbol-level isolation with safe widening:** Editing `square()` skips `test_sqrt()` even inside the same file, while comment/whitespace/type-only diffs are verified by AST hashing before skipping.
- **Unconditional global fallbacks:** Editing `.github/workflows/`, `.github/actions/`, repo-root lockfiles (`Cargo.lock`, `pnpm-lock.yaml`, `package-lock.json`, `yarn.lock`, `uv.lock`, `poetry.lock`, `go.sum`), database migrations, `cutline.toml`, or shallow clones fails closed to the full suite.
- **Workspace-scoped boundaries:** Nested workspace lockfiles scope to their enclosing package unless that crate crosses an FFI (`pyo3`/`napi`/`wasm-bindgen`) or `proc-macro` boundary; Python `conftest.py` taints its directory subtree; Go `init()`/`TestMain` and Rust `build.rs` fail closed at package scope; unadapted directories fail closed safely.

---

## Supported Languages & Roadmap

- **Supported today:** Rust (`cargo test`), Python (`pytest`), TypeScript / JavaScript (`vitest`, `jest`, `node --test`, `.svelte`), and Go (`go test`)
- **Tracked next:**
  - `#7` `cutline filter` — fail-first ordering and flake guard
  - `#9` `cutline optimise` — telemetry-driven auto-selection
  - `#10` Extended adapters — C/C++, Java/Kotlin, Dart/Flutter, Ruby, PHP
  - `#11` Code-first `docs/` + machine-generated `llms.txt`

## Development

```bash
just verify    # fmt --check + clippy -D warnings + workspace tests + arch DAG check
just build     # optimized release binary (target/release/cutline)
just benchmark benchmarks/configs/smoke.toml
just charts    # regenerate benchmark visuals from any saved JSON snapshot
```

## License

Licensed under the [Apache License, Version 2.0](LICENSE).
