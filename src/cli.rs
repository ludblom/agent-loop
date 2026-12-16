use std::fs;
use std::path::PathBuf;

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};

use crate::github::RepoName;
use crate::issue::IssueRequest;
use crate::paths;
use crate::settings::Overrides;

#[derive(Parser, Debug)]
#[command(
    version,
    about = "Runs Claude Code in an edit/test loop until independently verified checks pass"
)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Command,
}

#[derive(Subcommand, Debug)]
pub enum Command {
    /// Work on a task in a local repository and commit the result to a new branch.
    Run(RunArgs),
    /// Work on a GitHub issue as the GitHub App and open a draft pull request.
    Issue(IssueArgs),
    /// Watch repositories for issues labelled `agent:ready` and work on them.
    Controller(ControllerArgs),
}

#[derive(clap::Args, Debug)]
pub struct ControllerArgs {
    /// Controller configuration [default: ~/.config/agent-loop/config.toml].
    #[arg(long, env = "AGENT_LOOP_CONFIG")]
    config: Option<PathBuf>,
}

impl ControllerArgs {
    pub fn config_path(self) -> PathBuf {
        self.config.unwrap_or_else(paths::default_controller_config)
    }
}

#[derive(clap::Args, Debug)]
pub struct RunArgs {
    /// Git repository to work on.
    #[arg(long, default_value = ".")]
    repo: PathBuf,

    /// Task description, treated as untrusted data.
    #[arg(
        long,
        required_unless_present = "task_file",
        conflicts_with = "task_file"
    )]
    task: Option<String>,

    /// File containing the task description.
    #[arg(long)]
    task_file: Option<PathBuf>,

    /// Commit or branch the worktree starts from. The repo config is read from here.
    #[arg(long, default_value = "HEAD")]
    base: String,

    #[command(flatten)]
    overrides: OverrideArgs,
}

#[derive(clap::Args, Debug)]
pub struct IssueArgs {
    /// Repository as owner/name.
    repo: RepoName,

    /// Issue number.
    number: u64,

    #[arg(long, env = "AGENT_LOOP_APP_ID")]
    app_id: u64,

    /// GitHub App private key [default: ~/.config/agent-loop/app.pem].
    #[arg(long, env = "AGENT_LOOP_PRIVATE_KEY")]
    private_key: Option<PathBuf>,

    #[command(flatten)]
    overrides: OverrideArgs,
}

#[derive(clap::Args, Debug)]
struct OverrideArgs {
    /// Shell command that must succeed; repeat for several. Replaces the repo config checks.
    #[arg(long = "check")]
    checks: Vec<String>,

    /// Path the agent must not change; repeat for several. Added to the repo config list.
    #[arg(long = "protect")]
    protect: Vec<String>,

    /// Agent runs before giving up [repo config, else 5].
    #[arg(long)]
    max_iterations: Option<u32>,

    /// Total spend across all agent runs [repo config, else 5.0].
    #[arg(long)]
    max_cost_usd: Option<f64>,

    /// Model passed to Claude Code, e.g. `sonnet` or `opus`.
    #[arg(long)]
    model: Option<String>,
}

#[derive(Debug)]
pub struct Request {
    pub repo: PathBuf,
    pub task: String,
    pub base: String,
    pub overrides: Overrides,
}

impl RunArgs {
    pub fn into_request(self) -> Result<Request> {
        let task = match (self.task, self.task_file) {
            (Some(task), _) => task,
            (None, Some(path)) => fs::read_to_string(&path)
                .with_context(|| format!("reading task file {}", path.display()))?,
            (None, None) => unreachable!("clap requires --task or --task-file"),
        };
        let repo = self
            .repo
            .canonicalize()
            .with_context(|| format!("resolving repo path {}", self.repo.display()))?;

        Ok(Request {
            repo,
            task,
            base: self.base,
            overrides: self.overrides.into(),
        })
    }
}

impl IssueArgs {
    pub fn into_request(self) -> IssueRequest {
        IssueRequest {
            repo: self.repo,
            number: self.number,
            app_id: self.app_id,
            private_key: self.private_key.unwrap_or_else(paths::default_private_key),
            overrides: self.overrides.into(),
        }
    }
}

impl From<OverrideArgs> for Overrides {
    fn from(args: OverrideArgs) -> Self {
        Self {
            model: args.model,
            checks: args.checks,
            protect: args.protect,
            max_cost_usd: args.max_cost_usd,
            max_iterations: args.max_iterations,
        }
    }
}
