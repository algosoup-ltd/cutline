# Cutline

**Drop-in, language-agnostic GitHub Actions CI accelerator** built by [Algosoup](https://www.algosoup.ai).

Cutline is a single-binary Rust CLI (`cutline`) and thin GitHub Action that cuts pull-request CI time **inside standard GitHub Actions** with zero external servers, zero hosted SaaS billing, and zero build-system rewrites. Every capability ships as an **independently toggleable, language-agnostic module** backed by thin pluggable language adapters and cached repository state in `actions/cache`.

> **Status:** Phase 1B MVP implemented and empirically verified on `feat/poc-tia-engine` (PR `#12`): `cutline tia`, standalone `cutline shard`, `cutline timings ingest`, all 4 core adapters (`rust`, `ts`, `python`, `go` + `generic`), drop-in `action.yml` (verified live on GitHub Actions `ubuntu-latest`), 50-PR 5-repo polyglot replay, and live multi-minute execution across Go (`argoproj/argo-cd`), Python (`pydantic/pydantic`), TypeScript (`immich-app/immich`), and Rust (`cutline`).

---

## Why Cutline Exists

An empirical audit of **50 live open-source GitHub Actions PR pipelines** across 15 primary languages (`1,891` active jobs, `171.13` runner-hours, `99.4%` step coverage, median PR wall-clock `15.4m`, p90 `55.4m`) showed where PR CI time actually goes:

| Macro Bucket | Total Compute | Critical-Path Bottleneck Jobs | `#1` Bottleneck Wins |
|---|---:|---:|---:|
| **Test Execution** (Unit, Integration/DB, Browser E2E, Bundled) | `63.0%` | `68.3%` | `35/50` (`70%`) |
| **Compile & Build** | `15.9%` | `17.9%` | `8/50` (`16%`) |
| **CI & Env Overhead** (Setup, Deps, Cache, Docker, Git, Lifecycle) | `15.9%` | `9.8%` | `1/50` (`2%`) |
| **Lint, Typecheck, Benchmarks & Docs** | `5.2%` | `4.0%` | `6/50` (`12%`) |

Three structural gaps drive almost all avoidable PR wait time:

1. **`45/50` (`90%`) run zero Test Impact Analysis.** Changing one helper function re-runs the entire test suite across every language and package in the repository (`27/50` rely only on coarse YAML `paths:` filters).
2. **`16/50` (`32%`) suffer `3.4×–20.8×` matrix and shard straggler skew.** Static test splits leave one slow runner burning wall-clock time while sibling runners sit idle (`bevy` `20.8×`, `deno` `16.5×`, `kafka` `15.5×`, `symfony` `11.1×`, `duckdb` `9.7×`, `valkey` `7.9×`, `docker/compose` `7.5×`).
3. **Existing solutions either require paid infrastructure or lock you into one stack.** Drop-in faster runners (Blacksmith, Depot, Namespace) are a capital-heavy hardware race (`8/50` already use them), while hosted test intelligence (Launchable, Trunk, Knapsack Pro, Buildkite Test Engine) requires external SaaS control planes. Docker setup/ops, often assumed to be the culprit, accounts for only `0.9%` of critical-path time (`0/50` `#1` bottlenecks).

Cutline targets the highest-leverage open gap: **zero-server, language-agnostic CI acceleration that drops straight into existing GitHub Actions workflows** and proves every speedup empirically without missing real failures.

---

## Architecture & Modularity Contract

Cutline enforces a hard separation between **language-agnostic acceleration modules** and **thin per-language adapters**. Every module must compile, test, and run **completely on its own** without requiring any other module to be enabled.

```text
Cutline (Rust binary `cutline` + GitHub Action · zero external server · state in actions/cache)
├─ Modules (100% language-agnostic, independently toggleable)
│  ├─ cutline tia        Symbol/file-level Test Impact Analysis (Tree-sitter + fail-closed fallback)
│  ├─ cutline shard      Timing-aware LPT bin-packer + dynamic shard-count scaling
│  ├─ cutline filter     Fail-first test ordering & flake guard
│  ├─ cutline matrix     Empirical 2^k module ablation harness (baseline vs combos on real PRs)
│  └─ cutline optimise   Telemetry-driven selector predicting the winning combo without 2^k runs
├─ Language Adapters (thin plug-ins: discover · graph · run subset · parse timings)
│  ├─ Phase 1 Core       Rust (cargo/nextest) · Python (pytest) · TS/JS (vitest/jest/playwright) · Go (go test)
│  └─ Phase 2+           C/C++ · Java/Kotlin · Dart/Flutter · Ruby · PHP · custom adapter interface
└─ Code-First Documentation
   ├─ docs/              In-repo Markdown guides (versioned in PRs, published via GHA on push to main)
   ├─ llms.txt           Single-fetch agent integration spec generated from Rust clap/schemars
   └─ CI doc-drift gate  Fails PRs if CLI flags or config schemas diverge from generated docs / llms.txt
```

```mermaid
flowchart LR
    PR["PR Git Diff (base..head)"] --> PLAN["plan Job (~5s): cutline binary + actions/cache state"]
    PLAN --> MOD["Enabled Standalone Module(s): tia | shard | filter"]
    MOD --> ADAP["Language Adapter(s): Rust · Python · TS/JS · Go"]
    ADAP --> RUN["Downstream GHA Job(s) / Dynamic Matrix"]
    RUN --> SUM["$GITHUB_STEP_SUMMARY + Updated Timing/Graph State"]
```

### Non-Negotiable Design Laws

1. **Standalone modularity:** Enabling `cutline tia` never requires `cutline shard`; enabling `cutline shard` never requires `cutline tia`; enabling `cutline filter` works on full or narrowed suites. Every module owns a clean JSON stdin/stdout seam so modules compose without hard coupling.
2. **Language-agnostic modules, thin adapters:** Graph traversal, blast-radius computation, LPT bin-packing, flake scoring, and ablation reporting live exclusively in core modules. Language-specific parsing, test discovery, subset execution flags, and timing formats live strictly behind a narrow `LanguageAdapter` trait.
3. **Symbol-level precision with fail-closed safety:** Editing `square()` must not re-run `test_sqrt()` even inside the same file. Whenever a PR touches lockfiles, build/CI configs, database migrations, shared FFI/IDL schemas, or unresolvable dynamic boundaries, Cutline fails closed to a safe broader scope or full suite — **zero missed regressions is a harder invariant than maximum speedup**.
4. **Zero external server, zero PR-comment spam:** Authoritative graph and timing state lives in `actions/cache` (updated on default-branch pushes, read with PR deltas on pull requests; target `< 5 MB`). Summaries write to GitHub's native `$GITHUB_STEP_SUMMARY` tab by default rather than posting noisy PR comments.
5. **No invasive build-system rewrites:** Users keep `cargo test`, `pytest`, `vitest`, `go test`, and their existing `.github/workflows/*.yml` structure. Adoption is a drop-in step/job, not a migration to Bazel, Buck2, or a custom build tool.
6. **Code-first docs & exact technical naming:** Subcommands keep standard engineering terms (`tia`, `shard`, `filter`, `matrix`, `optimise`) paired with in-repo `docs/` and a machine-generated root `llms.txt` checked in CI against Rust `clap`/`schemars` definitions so humans and coding agents never hallucinate flags.

---

## Target CLI Surface

| Command | Standalone Purpose | Status |
|---|---|---|
| `cutline tia` | Compute symbol/file blast radius for `merge-base..head` and emit/run the minimal safe affected test set | Implemented & Verified (Phase 1B MVP) |
| `cutline shard` | Partition a test set across `N` (or `auto`) parallel runners using historical EWMA timings via LPT bin-packing | Implemented & Verified (Phase 1B MVP) |
| `cutline timings ingest` | Ingest JUnit XML, CTRF JSON, or `go test -json` reports into `.cutline/timings.bin.zst` | Implemented & Verified (Phase 1B MVP) |
| `cutline matrix` | Run `2^k` empirical ablations (`baseline`, `tia`, `shard`, `tia + shard`) on historical PRs to measure recall & speedup | Planned (Phase 2) |
| `cutline filter` | Reorder tests fail-first by historical failure rate/recency/duration and guard known flakes | Planned (Phase 3) |
| `cutline optimise` | Inspect repo telemetry (skew, test share, language mix, diff radius) to auto-enable the winning module subset | Planned (Phase 3) |

---

## Empirical Validation Results (Phase 1 MVP)

Cutline's MVP was validated across **all 5 committed polyglot repositories** (`benchmarks/mvp_replay.py --tier2-5repo`, 10 real recent commits per repo with zero cherry-picking) plus live end-to-end execution across Go, Python, TypeScript, and Rust:

### Live End-to-End Execution (`--exec` & `cutline shard`)

| Language | Live Target | Baseline | Cutline TIA / Shard | Speedup / Balance | 0-Test-File Bug Recall |
|---|---|---:|---:|---:|---:|
| **Go** | `argoproj/argo-cd` (`223` packages, `11,911` runtime tests, `2dafec84b0`) | `319.6 s` (`5.33m`) | `50.5 s` passing / `44.8 s` bug regression (`339 ms` warm) | **`6.33×` / `7.13×`** (`-84.2%` / `-86.0%`) | **`100%`** |
| **Python** | `pydantic/pydantic` (`10,108` runtime tests, `4cf5bb6cd8`) | `10.16 s` | `2.03 s` (`283 ms` warm, `90.3%` AST reduction) | **`5.00×`** (`-80.0%`) | **`100%`** |
| **TS/JS** | `immich-app/immich` `web:unit` (`#34168` localised · `#34127` broad 4-shard LPT) | `21.36 s` (`#34168`) · `138.4 s` naive 4-shard max (`#34127`) | `2.55 s` (`#34168`) · `57.2 s` LPT 4-shard max (`1.00×` pred / `1.07×` live skew) | **`8.37×`** (`#34168`) · **`2.42×`** vs naive split (`#34127`) | **`100%`** |
| **Rust** | `cutline` workspace self-dogfood (`timing_report.rs`) | `22` tests | `2/22` tests (`119 ms` warm) | `-90.9%` tests | **`100%`** |

### 50-PR Polyglot Replay (`benchmarks/mvp_replay.py --tier2-5repo`)

| Repository | Languages | Discovered Tests | Selected / Fallback | Avg Reduction (Selected / All PRs) | Warm Analysis | Cache Size |
|---|---|---:|---:|---:|---:|---:|
| `lancedb/lancedb` | Rust, Python, TypeScript | `8,975` | `8/10` (`20%` fallback) | `99.5%` / `79.6%` | `233 ms` | `4.69 MiB` |
| `firecrawl/firecrawl` | TS, Python, Rust, Java, PHP | `3,133` | `8/10` (`20%` fallback) | `86.7%` / `76.7%` | `314 ms` | `1.27 MiB` |
| `argoproj/argo-cd` | Go, TypeScript, Lua | `5,076` | `5/10` (`50%` fallback) | `96.2%` / `50.6%` | `323 ms` | `4.39 MiB` |
| `immich-app/immich` | TS, Svelte, Dart, Python, Rust | `3,538` | `5/10` (`50%` fallback) | `84.8%` / `42.4%` | `205 ms` | `1.87 MiB` |
| `apache/arrow` | C++, Python, Ruby, R, C | `2,644` | `2/10` (`80%` fallback — C++/R unadapted) | `100.0%` / `20.0%` | `171 ms` | `938.7 KiB` |

---

## Roadmap & Modular Issues

Every major component is tracked as an independently implementable issue on this repository:

- **Phase 1 MVP (Landed on `main`, PR `#12`):** `#1` Core CLI & Adapter Contract · `#2` `cutline tia` (Gen 1) · `#3` Core Adapters (`Rust`, `Python`, `TS/JS`, `Go`) · `#4` 5-Repo Polyglot Replay Benchmark · `#5` Drop-In GitHub Action (`action.yml`) · `#6` `cutline shard` (Level 1 LPT & `--shards auto`)
- **Phase 1.5 / 2 (High-ROI Next):** `#14` `cutline shard` Level 2 (automatic straggler splitting & boot-aware `--shards auto`) · `#13` `cutline tia` Gen 2 Hybrid Static + Dynamic Coverage · `#8` `cutline matrix` (`2² = 4` empirical proof table) · `#11` Code-First Docs, Generated `llms.txt` & CI Drift Gate · `#15` Public Launch Readiness (`crates.io`, GitHub Actions Marketplace, public `README.md`)
- **Phase 3 (Expansion & Auto-Optimisation):** `#7` `cutline filter` · `#9` `cutline optimise` · `#10` Extended Language Adapters (`C/C++`, `Java/Kotlin`, `Dart/Flutter`, `Ruby`, `PHP`)
