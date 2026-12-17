pub mod feedback;
mod implement;
mod plan;
mod review;

use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{anyhow, bail, ensure, Context as _, Result};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use crate::cancel;
use crate::claude::{ClaudeCode, Role, Verdict};
use crate::git;
use crate::github::{AppCredentials, GitHub, Issue, PullRequest, RepoName};
use crate::paths;
use crate::report::{Outcome, Report};
use crate::settings::{Overrides, Settings};
use crate::worktree::{unique_run_id, BRANCH_PREFIX};

const PLAN_MARKER: &str = "<!-- agent-loop:plan -->";
const REVIEW_MARKER: &str = "<!-- agent-loop:review";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Stage {
    Plan,
    Implement,
    Review,
}

impl Stage {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Plan => "plan",
            Self::Implement => "implement",
            Self::Review => "review",
        }
    }

    pub fn parse(text: &str) -> Result<Self> {
        Ok(match text {
            "plan" => Self::Plan,
            "implement" => Self::Implement,
            "review" => Self::Review,
            other => bail!("unknown stage `{other}`"),
        })
    }
}

impl fmt::Display for Stage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

pub struct StageRequest {
    pub stage: Stage,
    pub repo: RepoName,
    pub issue: u64,
    pub pull_request: Option<u64>,
    pub app_id: u64,
    pub private_key: PathBuf,
    pub overrides: Overrides,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PullRequestRef {
    pub number: u64,
    pub url: String,
}

impl From<&PullRequest> for PullRequestRef {
    fn from(pull: &PullRequest) -> Self {
        Self {
            number: pull.number,
            url: pull.html_url.clone(),
        }
    }
}

#[derive(Debug, Serialize, Deserialize)]
pub struct StageReport {
    pub stage: Stage,
    pub repository: String,
    pub issue: u64,
    pub outcome: Outcome,
    pub detail: String,
    pub cost_usd: f64,
    pub pull_request: Option<PullRequestRef>,
    pub verdict: Option<Verdict>,
    pub max_review_rounds: Option<u32>,
    #[serde(skip_deserializing)]
    pub run: Option<Report>,
}

impl StageReport {
    pub fn succeeded(&self) -> bool {
        self.outcome == Outcome::Success
    }
}

struct Context {
    github: GitHub,
    issue: Issue,
    bot: String,
    overrides: Overrides,
}

pub fn run(request: StageRequest) -> StageReport {
    let mut report = StageReport {
        stage: request.stage,
        repository: request.repo.to_string(),
        issue: request.issue,
        outcome: Outcome::Error,
        detail: String::new(),
        cost_usd: 0.0,
        pull_request: None,
        verdict: None,
        max_review_rounds: None,
        run: None,
    };
    if let Err(error) = work(request, &mut report) {
        report.outcome = if cancel::requested() {
            Outcome::Cancelled
        } else {
            Outcome::Error
        };
        report.detail = format!("{error:#}");
    }
    report
}

fn work(request: StageRequest, report: &mut StageReport) -> Result<()> {
    let credentials = AppCredentials::load(request.app_id, &request.private_key)?;
    let github = GitHub::connect(&credentials, request.repo)?;
    let issue = github.issue(request.issue)?;
    ensure!(
        !issue.is_pull_request(),
        "#{} is a pull request",
        issue.number
    );
    ensure!(
        issue.state == "open",
        "issue #{} is {}",
        issue.number,
        issue.state
    );
    let context = Context {
        bot: github.bot_login(&credentials)?,
        github,
        issue,
        overrides: request.overrides,
    };

    match (request.stage, request.pull_request) {
        (Stage::Plan, _) => plan::run(&context, report),
        (Stage::Implement, pull) => implement::run(&context, pull, report),
        (Stage::Review, Some(pull)) => review::run(&context, pull, report),
        (Stage::Review, None) => bail!("the review stage needs a pull request"),
    }
}

impl Context {
    fn clone_repo(&self) -> Result<PathBuf> {
        let checkout = std::env::temp_dir()
            .join("agent-loop")
            .join("clones")
            .join(format!("issue-{}-{}", self.issue.number, unique_run_id()));
        git::clone(&self.github.clone_url(), &checkout, self.github.token())?;
        Ok(checkout)
    }

    fn target_dir(&self) -> PathBuf {
        let repo = self.github.repo();
        paths::target_dir(&repo.owner, &repo.name)
    }

    fn task(&self) -> String {
        format!(
            "{}\n\n{}",
            self.issue.title,
            self.issue.body.as_deref().unwrap_or_default()
        )
    }

    fn agent_pull_request(&self, number: u64) -> Result<PullRequest> {
        let pull = self.github.pull_request(number)?;
        ensure!(
            pull.is_from_agent(BRANCH_PREFIX),
            "pull request #{number} is not an agent-loop branch in this repository"
        );
        ensure!(
            pull.state == "open",
            "pull request #{number} is {}",
            pull.state
        );
        Ok(pull)
    }

    fn latest_plan(&self) -> Result<Option<String>> {
        Ok(self
            .github
            .issue_comments(self.issue.number)?
            .iter()
            .rev()
            .filter(|comment| comment.is_by(&self.bot))
            .find_map(|comment| plan_text(comment.body.as_deref()?))
            .map(str::to_owned))
    }

    fn latest_review(&self, pull: &PullRequest) -> Result<Option<(Verdict, String)>> {
        Ok(self
            .github
            .reviews(pull.number)?
            .iter()
            .rev()
            .filter(|review| review.is_by(&self.bot))
            .find_map(|review| {
                let (verdict, text) = parse_review(review.body.as_deref()?)?;
                let current = review.commit_id.as_deref() == Some(pull.head.sha.as_str());
                Some((verdict, text.to_owned(), current))
            })
            .filter(|(_, _, current)| *current)
            .map(|(verdict, text, _)| (verdict, text)))
    }
}

fn plan_body(plan: &str) -> String {
    format!(
        "{PLAN_MARKER}\n{}",
        crate::github::defuse_mentions(plan.trim())
    )
}

fn plan_text(body: &str) -> Option<&str> {
    let (first, rest) = body.split_once('\n')?;
    (first.trim() == PLAN_MARKER).then(|| rest.trim())
}

fn review_body(verdict: Verdict, summary: &str) -> String {
    let heading = match verdict {
        Verdict::Approve => "agent-loop review: approved",
        Verdict::RequestChanges => "agent-loop review: changes requested",
    };
    format!(
        "{REVIEW_MARKER} {} -->\n**{heading}**\n\n{}",
        verdict.as_str(),
        crate::github::defuse_mentions(summary.trim())
    )
}

fn parse_review(body: &str) -> Option<(Verdict, &str)> {
    let (first, rest) = body.split_once('\n')?;
    let verdict = first
        .trim()
        .strip_prefix(REVIEW_MARKER)?
        .strip_suffix("-->")?
        .trim();
    Some((Verdict::parse(verdict)?, rest.trim()))
}

fn consult<T: DeserializeOwned>(
    dir: &Path,
    settings: &Settings,
    role: &Role,
    prompt: &str,
    report: &mut StageReport,
) -> Result<T> {
    let head = git::run(dir, &["rev-parse", "HEAD"])?;
    let claude = ClaudeCode::new(
        settings.model.clone(),
        Duration::from_secs(settings.agent_timeout_secs),
    );
    let invocation = claude.run::<T>(dir, role, prompt, None, settings.max_cost_usd)?;
    report.cost_usd += invocation.cost_usd;
    ensure!(
        git::is_clean(dir)? && git::run(dir, &["rev-parse", "HEAD"])? == head,
        "the read-only {} agent changed the checkout",
        report.stage
    );
    invocation.reply.map_err(|reason| anyhow!(reason))
}

fn remove_checkout(checkout: &Path) -> Result<()> {
    fs::remove_dir_all(checkout).with_context(|| format!("removing {}", checkout.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plan_round_trips_through_its_comment() {
        let body = plan_body("1. Change src/lib.rs\n2. Ping @someone\n");
        assert!(body.starts_with(PLAN_MARKER));
        assert_eq!(
            plan_text(&body),
            Some("1. Change src/lib.rs\n2. Ping @\u{200B}someone")
        );
        assert_eq!(plan_text("A person's comment\nwith two lines"), None);
    }

    #[test]
    fn review_verdict_round_trips_through_its_body() {
        let body = review_body(Verdict::RequestChanges, "Add a test for `a=`.");
        let (verdict, text) = parse_review(&body).unwrap();
        assert_eq!(verdict, Verdict::RequestChanges);
        assert!(text.ends_with("Add a test for `a=`."));

        let approved = review_body(Verdict::Approve, "Looks right.");
        assert_eq!(parse_review(&approved).unwrap().0, Verdict::Approve);
        assert_eq!(parse_review("<!-- agent-loop:review maybe -->\nx"), None);
        assert_eq!(parse_review("LGTM"), None);
    }

    #[test]
    fn stage_names_round_trip() {
        for stage in [Stage::Plan, Stage::Implement, Stage::Review] {
            assert_eq!(Stage::parse(stage.as_str()).unwrap(), stage);
        }
        assert!(Stage::parse("deploy").is_err());
    }
}
