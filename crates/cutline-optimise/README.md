# `cutline-optimise`

Two-layer, goal-driven CI optimiser (`cutline optimise`, British spelling).

## Hubs & Boundary

- **Owns:**
  - `capability.rs`: goal-to-module capability resolution (`time`, `compute`, `safe`) intersected with repo calibration & `cutline.toml` overrides.
  - `pr_planner.rs` (**Layer 2**): `< 1 ms` per-PR dynamic module activation on top of the shared graph + timing store (short-circuiting docs PRs, turning `shard` off when selected tests are shorter than runner boot overhead, turning `shard` on when TIA falls back).
  - `profile_store.rs`: atomic `.cutline/profile.json` persistence and safe `[optimise]` merging into `cutline.toml` (`--apply`).
  - `calibrator.rs` / `fault_probe.rs` / `github_history.rs` (**Layer 1**, Wave 2): repo-level static triage, offline worktree runtime fault-injection proving real failing-test TIA recall, and optional GitHub failed-PR checks.
- **Does NOT own:** Tree-sitter grammars, language adapters (received strictly via `&[&dyn LanguageAdapter]`), or `cutline-matrix` ablation reporting.

## Invariants

- Strict DAG: zero Tree-sitter or `cutline-adapter-*` dependencies; never imported by `cutline-graph`, `cutline-scope`, `cutline-tia`, or `cutline-shard` (enforced by `just arch-check`).
- Layer 2 (`plan_pr_optimise`) performs zero extra subprocesses and zero duplicate graph parses — `decision_ms` stays under a few milliseconds on every PR.

## Fast Test Target

```bash
cargo test -p cutline-optimise
```
