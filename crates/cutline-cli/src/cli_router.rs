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
    /// Emit JSON schemas for Cutline's public contracts (`SelectionPlan`, `CutlineConfig`).
    Schema(SchemaArgs),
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
pub struct SchemaArgs {
    /// Target schema to emit (`selection-plan` or `config`).
    #[arg(long, default_value = "selection-plan")]
    pub target: String,
}
