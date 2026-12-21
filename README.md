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

## Empirical Validation Cohort (Phase 1 MVP)

A single friendly repository can produce misleadingly high "100% recall" results. Cutline's Phase 1 MVP (`cutline tia` + core adapters) will be validated against **5 genuinely diverse polyglot repositories (3–5 languages each)** using real historical PRs covering **all-passing PRs**, **single-test-failing PRs**, and **multi-test-failing PRs**:

| Repository | Languages | Why It Stress-Tests Cutline |
|---|---|---|
| `lancedb/lancedb` | Rust (`50%`), Python (`37%`), TypeScript (`11%`) | Cross-language FFI bindings (Rust core ↔ Python/TS SDKs) |
| `argoproj/argo-cd` | Go (`81%`), TypeScript (`16%`), Lua (`3%`) | Go Kubernetes controller + React UI + embedded Lua scripts |
| `firecrawl/firecrawl` | TypeScript (`57%`), Python (`16%`), Rust (`11%`), Java (`4%`), PHP (`3%`) | 5-language monorepo combining backend services and multi-language SDKs |
| `immich-app/immich` | TypeScript (`56%`), Dart (`27%`), Svelte (`11%`), Python (`2%`), Rust (`2%`) | NestJS API + Flutter mobile + Svelte web + Python ML + Docker/DB tests |
| `apache/arrow` | C++ (`79%`), Python (`10%`), Ruby (`6%`), R (`4%`), C (`2%`) | Large native C++/C core with multi-language bindings and heavy CI matrices |

**Phase 1 Exit Gate:** Across all 5 repositories, `cutline tia` must achieve **`100%` failure recall** (catching every real failing PR) alongside reproducible per-PR test-count and wall-clock reductions. Any missed failure triggers a root-cause fix in the core engine or adapter contract — never per-repository hardcoding.

---

## Roadmap & Modular Issues

Every major component is tracked as an independently implementable issue on this repository:

- **Phase 1 (MVP):** `#1` Core CLI & Adapter Contract · `#2` `cutline tia` · `#3` Core Adapters (`Rust`, `Python`, `TS/JS`, `Go`) · `#4` 5-Repo Polyglot Replay Benchmark · `#5` Drop-In GitHub Action Wrapper
- **Phase 2 (Sharding & Ablation):** `#6` `cutline shard` · `#8` `cutline matrix` (`2² = 4` empirical proof table) · `#11` Code-First Docs, Generated `llms.txt` & CI Drift Gate
- **Phase 3 (Expansion & Auto-Optimisation):** `#7` `cutline filter` · `#9` `cutline optimise` · `#10` Extended Language Adapters (`C/C++`, `Java/Kotlin`, `Dart/Flutter`, `Ruby`, `PHP`)
