mod checks;
mod claude;
mod cli;
mod git;
mod github;
mod guardrails;
mod harness;
mod issue;
mod process;
mod prompts;
mod report;
mod settings;
mod worktree;

use std::process::ExitCode;

use clap::Parser;
use serde::Serialize;

use cli::{Cli, Command};
use report::Report;

fn main() -> ExitCode {
    match Cli::parse().command {
        Command::Run(args) => {
            let report = match args.into_request() {
                Ok(request) => harness::run(&request),
                Err(error) => Report::failed_to_start(&error),
            };
            emit(&report, report.succeeded())
        }
        Command::Issue(args) => {
            let report = issue::run(args.into_request());
            emit(&report, report.succeeded())
        }
    }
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
