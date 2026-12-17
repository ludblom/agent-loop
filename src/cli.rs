use std::fs;
use std::path::PathBuf;

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};

use crate::github::RepoName;
use crate::paths;
use crate::settings::Overrides;
use crate::stages::{Stage, StageRequest};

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
    /// Plan a GitHub issue and post the plan as an issue comment.
    Plan(PlanArgs),
    /// Implement a GitHub issue: open a draft pull request, or with --pr address its review.
    Implement(ImplementArgs),
    /// Review an agent pull request for a GitHub issue and post the verdict as a PR review.
    Review(ReviewArgs),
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
pub struct PlanArgs {
    #[command(flatten)]
    issue: IssueArgs,
}

#[derive(clap::Args, Debug)]
pub struct ImplementArgs {
    #[command(flatten)]
    issue: IssueArgs,

    /// Agent pull request to continue: address its latest agent-loop review.
    #[arg(long)]
    pr: Option<u64>,
}

#[derive(clap::Args, Debug)]
pub struct ReviewArgs {
    #[command(flatten)]
    issue: IssueArgs,

    /// Agent pull request to review.
    #[arg(long)]
    pr: u64,
}

#[derive(clap::Args, Debug)]
struct IssueArgs {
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

    /// Start even if the checks already fail before any change, e.g. to fix a failing test.
    #[arg(long)]
    allow_failing_baseline: bool,
}

#[derive(Debug)]
pub struct Request {
    pub repo: PathBuf,
    pub task: String,
    pub plan: Option<String>,
    pub review: Option<String>,
    pub base: String,
    pub config_rev: String,
    pub target_dir: Option<PathBuf>,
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
            plan: None,
            review: None,
            config_rev: self.base.clone(),
            base: self.base,
            target_dir: None,
            overrides: self.overrides.into(),
        })
    }
}

impl PlanArgs {
    pub fn into_request(self) -> StageRequest {
        self.issue.into_request(Stage::Plan, None)
    }
}

impl ImplementArgs {
    pub fn into_request(self) -> StageRequest {
        self.issue.into_request(Stage::Implement, self.pr)
    }
}

impl ReviewArgs {
    pub fn into_request(self) -> StageRequest {
        self.issue.into_request(Stage::Review, Some(self.pr))
    }
}

impl IssueArgs {
    fn into_request(self, stage: Stage, pull_request: Option<u64>) -> StageRequest {
        StageRequest {
            stage,
            repo: self.repo,
            issue: self.number,
            pull_request,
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
            allow_failing_baseline: args.allow_failing_baseline,
            checks: args.checks,
            protect: args.protect,
            max_cost_usd: args.max_cost_usd,
            max_iterations: args.max_iterations,
        }
    }
}
