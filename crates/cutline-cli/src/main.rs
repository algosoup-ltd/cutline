mod adapter_registry;
mod cli_router;
mod command_executor;
mod coverage_command;
mod matrix_command;
mod optimise_command;
mod scope_command;
mod shard_command;
mod tia_command;

use clap::Parser;
use cli_router::{CutlineCli, CutlineCommand};
use coverage_command::run_coverage_command;
use cutline_core::cutline_config::CutlineConfig;
use cutline_core::exit_codes::{EXIT_FAILURE, EXIT_OK, EXIT_USAGE};
use cutline_core::matrix_report::MatrixReport;
use cutline_core::optimise_plan::PrOptimisePlan;
use cutline_core::scope_plan::ScopePlan;
use cutline_core::selection_plan::SelectionPlan;
use cutline_core::shard_plan::ShardPlan;
use matrix_command::run_matrix_command;
use optimise_command::run_optimise_command;
use scope_command::run_scope_command;
use shard_command::{run_shard_command, run_timings_command};
use std::process::ExitCode;
use tia_command::run_tia_command;

fn main() -> ExitCode {
    let cli = match CutlineCli::try_parse() {
        Ok(parsed) => parsed,
        Err(err) => {
            let code = if err.use_stderr() {
                EXIT_USAGE
            } else {
                EXIT_OK
            };
            let _ = err.print();
            return ExitCode::from(code as u8);
        }
    };

    let code = match cli.command {
        CutlineCommand::Tia(args) => run_tia_command(&args),
        CutlineCommand::Scope(args) => run_scope_command(&args),
        CutlineCommand::Shard(args) => run_shard_command(&args),
        CutlineCommand::Timings(args) => run_timings_command(&args),
        CutlineCommand::Coverage(args) => run_coverage_command(&args),
        CutlineCommand::Optimise(args) => run_optimise_command(&args),
        CutlineCommand::Matrix(args) => run_matrix_command(&args),
        CutlineCommand::Schema(args) => run_schema_command(&args.target),
    };

    ExitCode::from(code as u8)
}

fn run_schema_command(target: &str) -> i32 {
    let schema = match target {
        "selection-plan" => schemars::schema_for!(SelectionPlan),
        "scope-plan" => schemars::schema_for!(ScopePlan),
        "shard-plan" => schemars::schema_for!(ShardPlan),
        "optimise-plan" => schemars::schema_for!(PrOptimisePlan),
        "matrix-report" => schemars::schema_for!(MatrixReport),
        "config" => schemars::schema_for!(CutlineConfig),
        other => {
            eprintln!(
                "error: unknown schema target '{other}' (expected 'selection-plan', 'scope-plan', 'shard-plan', 'optimise-plan', 'matrix-report', or 'config')"
            );
            return EXIT_USAGE;
        }
    };
    match serde_json::to_string_pretty(&schema) {
        Ok(json) => {
            println!("{json}");
            EXIT_OK
        }
        Err(err) => {
            eprintln!("error: failed rendering schema: {err}");
            EXIT_FAILURE
        }
    }
}
