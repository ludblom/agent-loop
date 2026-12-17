mod cancel;
mod checks;
mod claude;
mod cli;
mod controller;
mod git;
mod github;
mod guardrails;
mod harness;
mod labels;
mod paths;
mod process;
mod prompts;
mod report;
mod settings;
mod stages;
mod worktree;

use std::process::ExitCode;

use clap::Parser;
use serde::Serialize;

use cli::{Cli, Command};
use report::Report;

fn main() -> ExitCode {
    let command = Cli::parse().command;
    if let Err(error) = cancel::listen_for_signals() {
        eprintln!("{error:#}");
        return ExitCode::FAILURE;
    }

    match command {
        Command::Run(args) => {
            let report = match args.into_request() {
                Ok(request) => harness::run(&request),
                Err(error) => Report::failed_to_start(&error),
            };
            emit(&report, report.succeeded())
        }
        Command::Plan(args) => stage(args.into_request()),
        Command::Implement(args) => stage(args.into_request()),
        Command::Review(args) => stage(args.into_request()),
        Command::Controller(args) => match controller::run(&args.config_path()) {
            Ok(()) => ExitCode::SUCCESS,
            Err(error) => {
                eprintln!("{error:#}");
                ExitCode::FAILURE
            }
        },
    }
}

fn stage(request: stages::StageRequest) -> ExitCode {
    let report = stages::run(request);
    emit(&report, report.succeeded())
}

fn emit(report: &impl Serialize, succeeded: bool) -> ExitCode {
    println!(
        "{}",
        serde_json::to_string_pretty(report).expect("report is serializable")
    );
    if succeeded {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}
