mod adapter_registry;
mod cli_router;
mod command_executor;
mod tia_command;

use clap::Parser;
use cli_router::{CutlineCli, CutlineCommand};
use cutline_core::cutline_config::CutlineConfig;
use cutline_core::exit_codes::{EXIT_FAILURE, EXIT_OK, EXIT_USAGE};
use cutline_core::selection_plan::SelectionPlan;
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
        CutlineCommand::Schema(args) => run_schema_command(&args.target),
    };

    ExitCode::from(code as u8)
}

fn run_schema_command(target: &str) -> i32 {
    let schema = match target {
        "selection-plan" => schemars::schema_for!(SelectionPlan),
        "config" => schemars::schema_for!(CutlineConfig),
        other => {
            eprintln!(
                "error: unknown schema target '{other}' (expected 'selection-plan' or 'config')"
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
