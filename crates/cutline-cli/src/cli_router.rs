use clap::{Args, Parser, Subcommand};
use std::path::PathBuf;

/// Cutline — zero-server, language-agnostic GitHub Actions CI accelerator.
#[derive(Debug, Parser)]
#[command(name = "cutline", version, about)]
pub struct CutlineCli {
    #[command(subcommand)]
    pub command: CutlineCommand,
}

#[derive(Debug, Subcommand)]
pub enum CutlineCommand {
    /// Compute symbol/file blast radius for `base..head` and select/run minimal safe tests.
    Tia(TiaArgs),
    /// Compute transitive affected packages/files and job-gating outputs for build, lint, and typecheck.
    Scope(ScopeArgs),
    /// Partition tests across parallel runners using historical EWMA timings (LPT bin-packing).
    Shard(ShardArgs),
    /// Ingest JUnit XML, CTRF JSON, or `go test -json` reports into `.cutline/timings.bin.zst`.
    Timings(TimingsArgs),
    /// Ingest dynamic per-test coverage reports into `.cutline/graph.bin.zst` (Gen 2 hybrid TIA).
    Coverage(CoverageArgs),
    /// Goal-driven two-layer CI optimiser (`--goal time|compute|safe`, per-PR `< 1ms` routing + repo calibration).
    Optimise(OptimiseArgs),
    /// Run empirical ablations (`--goals baseline,time` or `2^k` power set) on real PRs.
    Matrix(MatrixArgs),
    /// Emit JSON schemas for Cutline's public contracts (`selection-plan`, `scope-plan`, `shard-plan`, `optimise-plan`, `matrix-report`, `config`).
    Schema(SchemaArgs),
}

#[derive(Debug, Args)]
pub struct OptimiseArgs {
    #[command(subcommand)]
    pub subcommand: Option<OptimiseSubcommand>,

    /// Optimisation goal: `time` (min PR wait), `compute` (min CI bill), or `safe` (zero skipped tests).
    #[arg(long)]
    pub goal: Option<String>,

    /// Base git revision (e.g. `origin/main` or parent commit SHA; defaults to `HEAD~1`).
    #[arg(long)]
    pub base: Option<String>,

    /// Head git revision (default: `HEAD`).
    #[arg(long, default_value = "HEAD")]
    pub head: String,

    /// Path to target git repository (default: current directory).
    #[arg(long, default_value = ".")]
    pub repo: PathBuf,

    /// Scope check target when `scope` activates: `all`, `build`, `lint`, or `typecheck`.
    #[arg(long, default_value = "all")]
    pub scope_target: String,

    /// Restrict analysis/execution to a matching package or workspace prefix.
    #[arg(long)]
    pub package: Option<String>,

    /// Executing workflow ref (`$GITHUB_WORKFLOW_REF` or `.github/workflows/ci.yml`).
    #[arg(long)]
    pub workflow_file: Option<String>,

    /// Path to binary graph cache snapshot (default: `<repo>/.cutline/graph.bin.zst`).
    #[arg(long)]
    pub cache: Option<PathBuf>,

    /// Disable reading or writing the binary graph cache snapshot.
    #[arg(long)]
    pub no_cache: bool,

    /// Persist a refreshed graph snapshot after indexing.
    #[arg(long)]
    pub update_cache: bool,

    /// Path to compressed timing store (default: `<repo>/.cutline/timings.bin.zst`).
    #[arg(long)]
    pub timings: Option<PathBuf>,

    /// Target wall-clock seconds per shard when `shard` activates.
    #[arg(long)]
    pub target_seconds: Option<u64>,

    /// Minimum shard count when `shard` activates.
    #[arg(long)]
    pub min_shards: Option<usize>,

    /// Maximum shard count when `shard` activates.
    #[arg(long)]
    pub max_shards: Option<usize>,

    /// Runner boot overhead in seconds (defaults to cutline.toml / 45s).
    #[arg(long)]
    pub boot_seconds: Option<u64>,

    /// 1-based shard index to execute when running inside a CI matrix job (`--exec`).
    #[arg(long)]
    pub shard_index: Option<usize>,

    /// Optional file path to write `PrOptimisePlan` JSON cleanly (never mixed with `--exec` stdout).
    #[arg(long)]
    pub plan_out: Option<PathBuf>,

    /// Execute the active scoped builds and tests directly.
    #[arg(long)]
    pub exec: bool,

    /// Emit machine-readable `PrOptimisePlan` JSON to stdout.
    #[arg(long)]
    pub json: bool,

    /// Emit GitHub Actions `strategy.matrix` JSON to stdout.
    #[arg(long)]
    pub matrix: bool,

    /// Write Markdown summary table to `$GITHUB_STEP_SUMMARY` (when set) or stderr.
    #[arg(long)]
    pub summary: bool,
}

#[derive(Debug, Subcommand)]
pub enum OptimiseSubcommand {
    /// Calibrate repo-level module eligibility once (static triage + optional `--probe` failing-test proof).
    Calibrate(OptimiseCalibrateArgs),
}

#[derive(Debug, Args)]
pub struct OptimiseCalibrateArgs {
    /// Optimisation goal to calibrate: `time`, `compute`, or `safe`.
    #[arg(long, default_value = "time")]
    pub goal: String,

    /// Path to target git repository (default: current directory).
    #[arg(long, default_value = ".")]
    pub repo: PathBuf,

    /// Number of recent commits for static triage (default: `15`).
    #[arg(long, default_value_t = 15)]
    pub latest: usize,

    /// Run `N` offline fault-injection probes in an isolated worktree to verify real failing-test TIA recall (0 disables probing).
    #[arg(long, default_value_t = 0)]
    pub probe: usize,

    /// Also inspect recent failed GitHub Actions PR runs via `gh` CLI when available.
    #[arg(long)]
    pub from_github: bool,

    /// Write the calibrated `[optimise]` section into `cutline.toml` (in addition to `.cutline/profile.json`).
    #[arg(long)]
    pub apply: bool,

    /// Restrict calibration to a matching package or workspace prefix.
    #[arg(long)]
    pub package: Option<String>,

    /// Path to binary graph cache snapshot.
    #[arg(long)]
    pub cache: Option<PathBuf>,

    /// Emit machine-readable `CalibrationReport` JSON to stdout.
    #[arg(long)]
    pub json: bool,
}

#[derive(Debug, Args)]
pub struct TiaArgs {
    /// Base git revision (e.g. `origin/main` or parent commit SHA).
    #[arg(long)]
    pub base: String,

    /// Head git revision (default: `HEAD`).
    #[arg(long, default_value = "HEAD")]
    pub head: String,

    /// Path to target git repository (default: current directory).
    #[arg(long, default_value = ".")]
    pub repo: PathBuf,

    /// Restrict analysis/execution to a matching package or workspace directory prefix (e.g. `server`).
    #[arg(long)]
    pub package: Option<String>,

    /// Executing workflow ref (e.g. `$GITHUB_WORKFLOW_REF` or `.github/workflows/ci.yml`) for active-workflow scoping.
    #[arg(long)]
    pub workflow_file: Option<String>,

    /// Path to binary graph cache snapshot (default: `<repo>/.cutline/graph.bin.zst`).
    #[arg(long)]
    pub cache: Option<PathBuf>,

    /// Disable reading or writing the binary graph cache snapshot.
    #[arg(long)]
    pub no_cache: bool,

    /// Persist a refreshed graph snapshot after indexing.
    #[arg(long)]
    pub update_cache: bool,

    /// Execute the selected test commands directly via their detected language runner.
    #[arg(long)]
    pub exec: bool,

    /// Audit mode: compute and log selection plan while still running the full test suite when `--exec` is set.
    #[arg(long)]
    pub shadow: bool,

    /// Emit machine-readable `SelectionPlan` JSON to stdout.
    #[arg(long)]
    pub json: bool,

    /// Write Markdown summary table to `$GITHUB_STEP_SUMMARY` (when set) or stderr.
    #[arg(long)]
    pub summary: bool,
}

#[derive(Debug, Args)]
pub struct ScopeArgs {
    /// Base git revision (e.g. `origin/main` or parent commit SHA).
    #[arg(long)]
    pub base: String,

    /// Head git revision (default: `HEAD`).
    #[arg(long, default_value = "HEAD")]
    pub head: String,

    /// Path to target git repository (default: current directory).
    #[arg(long, default_value = ".")]
    pub repo: PathBuf,

    /// Scope check target: `all`, `build`, `lint`, or `typecheck`.
    #[arg(long, default_value = "all")]
    pub target: String,

    /// Restrict analysis/execution to a matching package or workspace directory prefix.
    #[arg(long)]
    pub package: Option<String>,

    /// Executing workflow ref (`$GITHUB_WORKFLOW_REF` or `.github/workflows/ci.yml`) for active-workflow scoping.
    #[arg(long)]
    pub workflow_file: Option<String>,

    /// Path to binary graph cache snapshot (default: `<repo>/.cutline/graph.bin.zst`).
    #[arg(long)]
    pub cache: Option<PathBuf>,

    /// Disable reading or writing the binary graph cache snapshot.
    #[arg(long)]
    pub no_cache: bool,

    /// Persist a refreshed graph snapshot after indexing.
    #[arg(long)]
    pub update_cache: bool,

    /// Execute the scoped build/lint/typecheck commands directly.
    #[arg(long)]
    pub exec: bool,

    /// Emit machine-readable `ScopePlan` JSON to stdout.
    #[arg(long)]
    pub json: bool,

    /// Write Markdown summary table to `$GITHUB_STEP_SUMMARY` (when set) or stderr.
    #[arg(long)]
    pub summary: bool,
}

#[derive(Debug, Args)]
pub struct ShardArgs {
    /// Path to target repository (default: current directory).
    #[arg(long, default_value = ".")]
    pub repo: PathBuf,

    /// Optional `SelectionPlan` JSON file from `cutline tia --json` (`-` for stdin). When omitted,
    /// discovers all workspace tests standalone without running TIA.
    #[arg(long)]
    pub from_plan: Option<String>,

    /// Restrict standalone discovery/execution to a matching package or workspace prefix.
    #[arg(long)]
    pub package: Option<String>,

    /// Fixed shard count (e.g. `4`) or `auto` for dynamic duration-based scaling.
    #[arg(long, default_value = "auto")]
    pub shards: String,

    /// Target wall-clock seconds per shard when `--shards auto` is active.
    #[arg(long, default_value_t = 180)]
    pub target_seconds: u64,

    /// Minimum shard count when `--shards auto` is active.
    #[arg(long, default_value_t = 1)]
    pub min_shards: usize,

    /// Maximum shard count when `--shards auto` is active.
    #[arg(long, default_value_t = 8)]
    pub max_shards: usize,

    /// Fixed runner boot/setup overhead in seconds for boot-aware `--shards auto` (defaults to cutline.toml / 45s).
    #[arg(long)]
    pub boot_seconds: Option<u64>,

    /// Boulder-splitting threshold multiplier (`file_duration > ratio * budget` splits file to per-test units).
    #[arg(long)]
    pub boulder_ratio: Option<f64>,

    /// Minimum marginal wall-clock gain (%) required to add another shard under `--shards auto`.
    #[arg(long)]
    pub min_marginal_gain_pct: Option<f64>,

    /// 1-based shard index to execute or inspect (`1..=N`).
    #[arg(long)]
    pub index: Option<usize>,

    /// Path to compressed timing store (default: `<repo>/.cutline/timings.bin.zst`).
    #[arg(long)]
    pub timings: Option<PathBuf>,

    /// Execute the selected shard's test commands (requires `--index` or single shard).
    #[arg(long)]
    pub exec: bool,

    /// Emit full `ShardPlan` JSON to stdout.
    #[arg(long)]
    pub json: bool,

    /// Emit GitHub Actions `strategy.matrix` JSON to stdout.
    #[arg(long)]
    pub matrix: bool,

    /// Write Markdown shard summary table to `$GITHUB_STEP_SUMMARY` (when set) or stderr.
    #[arg(long)]
    pub summary: bool,
}

#[derive(Debug, Args)]
pub struct TimingsArgs {
    #[command(subcommand)]
    pub action: TimingsAction,
}

#[derive(Debug, Subcommand)]
pub enum TimingsAction {
    /// Merge one or more test timing reports into `.cutline/timings.bin.zst`.
    Ingest(TimingsIngestArgs),
}

#[derive(Debug, Args)]
pub struct TimingsIngestArgs {
    /// Path to target repository (default: current directory).
    #[arg(long, default_value = ".")]
    pub repo: PathBuf,

    /// Path to compressed timing store (default: `<repo>/.cutline/timings.bin.zst`).
    #[arg(long)]
    pub store: Option<PathBuf>,

    /// JUnit XML report file path(s).
    #[arg(long)]
    pub junit: Vec<PathBuf>,

    /// CTRF JSON report file path(s).
    #[arg(long)]
    pub ctrf: Vec<PathBuf>,

    /// `go test -json` NDJSON report file path(s).
    #[arg(long)]
    pub go_json: Vec<PathBuf>,
}

#[derive(Debug, Args)]
pub struct CoverageArgs {
    #[command(subcommand)]
    pub action: CoverageAction,
}

#[derive(Debug, Subcommand)]
pub enum CoverageAction {
    /// Merge per-test coverage reports into `.cutline/graph.bin.zst` for Gen 2 hybrid TIA.
    Ingest(CoverageIngestArgs),
}

#[derive(Debug, Args)]
pub struct CoverageIngestArgs {
    /// Path to target repository (default: current directory).
    #[arg(long, default_value = ".")]
    pub repo: PathBuf,

    /// Path to binary graph cache snapshot (default: `<repo>/.cutline/graph.bin.zst`).
    #[arg(long)]
    pub cache: Option<PathBuf>,

    /// `coverage json --show-contexts` report file path(s) (Python pytest-cov).
    #[arg(long)]
    pub coverage_py_json: Vec<PathBuf>,

    /// LCOV `.info` report file path(s) (with `TN:` test names or `--test-key`).
    #[arg(long)]
    pub lcov: Vec<PathBuf>,

    /// Per-test Vitest/Istanbul JSON report file path(s).
    #[arg(long)]
    pub istanbul_json: Vec<PathBuf>,

    /// `go test -coverprofile` file path(s) (requires `--test-key`).
    #[arg(long)]
    pub go_cover: Vec<PathBuf>,

    /// Default test key for single-test `--lcov` or `--go-cover` profiles.
    #[arg(long)]
    pub test_key: Option<String>,

    /// Go module path prefix to strip from `--go-cover` file paths (e.g. `example.com/demo`).
    #[arg(long)]
    pub go_module: Option<String>,
}

#[derive(Debug, Args)]
pub struct MatrixArgs {
    /// Path to target git repository (default: current directory).
    #[arg(long, default_value = ".")]
    pub repo: PathBuf,

    /// Optional human-readable repository identifier recorded in the MatrixReport.
    #[arg(long)]
    pub repo_id: Option<String>,

    /// Explicit PR commit range `<base>..<head>` (repeatable).
    #[arg(long)]
    pub pr: Vec<String>,

    /// Path to JSON array of `{ "base": "...", "head": "...", "label": "..." }` commit specs.
    #[arg(long)]
    pub commits_file: Option<PathBuf>,

    /// Automatically pick the latest `N` non-merge commits when `--pr` and `--commits-file` are omitted.
    #[arg(long)]
    pub latest: Option<usize>,

    /// Comma-separated standalone modules for `2^k` power-set ablations (default: `scope,tia,shard`).
    #[arg(long, default_value = "scope,tia,shard")]
    pub modules: String,

    /// Comma-separated `O(1)` goal targets (e.g. `baseline,time` or `baseline,time,compute,safe`).
    /// Defaults to `baseline,time` automatically in `--mode exec` unless `--combos` or `--all-combos` is set.
    #[arg(long)]
    pub goals: Option<String>,

    /// Explicit comma-separated module combinations to run (e.g. `baseline,scope+tia,scope+tia+shard`).
    #[arg(long)]
    pub combos: Option<String>,

    /// Opt into the full `2^k` power set in `--mode exec` (default for `--mode replay`).
    #[arg(long)]
    pub all_combos: bool,

    /// Execution mode: `replay` (fast corpus evaluation) or `exec` (live isolated worktree execution).
    #[arg(long, default_value = "replay")]
    pub mode: String,

    /// Optional per-PR durable JSONL checkpoint file (flushed after every PR; auto-resumes matching runs).
    #[arg(long)]
    pub checkpoint_file: Option<PathBuf>,

    /// Emit one live NDJSON `pr_done` event line to stderr as soon as each PR completes.
    #[arg(long)]
    pub stream_events: bool,

    /// Restrict analysis/execution to a matching package or workspace prefix.
    #[arg(long)]
    pub package: Option<String>,

    /// Fixed shard count (e.g. `4`) or `auto` for boot-aware dynamic scaling.
    #[arg(long, default_value = "auto")]
    pub shards: String,

    /// Target wall-clock seconds per shard when `--shards auto` is active.
    #[arg(long, default_value_t = 180)]
    pub target_seconds: u64,

    /// Minimum shard count when `--shards auto` is active.
    #[arg(long, default_value_t = 1)]
    pub min_shards: usize,

    /// Maximum shard count when `--shards auto` is active.
    #[arg(long, default_value_t = 8)]
    pub max_shards: usize,

    /// Fixed runner boot overhead in seconds for boot-aware `--shards auto`.
    #[arg(long)]
    pub boot_seconds: Option<u64>,

    /// Boulder-splitting threshold multiplier (`file_duration > ratio * budget`).
    #[arg(long)]
    pub boulder_ratio: Option<f64>,

    /// Path to graph snapshot cache (default: `<repo>/.cutline/graph.bin.zst`).
    #[arg(long)]
    pub cache: Option<PathBuf>,

    /// Disable graph caching across PRs.
    #[arg(long)]
    pub no_cache: bool,

    /// Path to compressed timing store (default: `<repo>/.cutline/timings.bin.zst`).
    #[arg(long)]
    pub timings: Option<PathBuf>,

    /// Maximum allowed `PRs x combos` cell runs before aborting (budget guard).
    #[arg(long, default_value_t = 200)]
    pub max_runs: usize,

    /// Optional file path to save the `MatrixReport` JSON.
    #[arg(long)]
    pub output: Option<PathBuf>,

    /// Emit `MatrixReport` JSON to stdout instead of Markdown table.
    #[arg(long)]
    pub json: bool,

    /// Append Markdown comparison table to `$GITHUB_STEP_SUMMARY` when set.
    #[arg(long)]
    pub summary: bool,
}

#[derive(Debug, Args)]
pub struct SchemaArgs {
    /// Target schema to emit (`selection-plan`, `shard-plan`, `matrix-report`, or `config`).
    #[arg(long, default_value = "selection-plan")]
    pub target: String,
}
