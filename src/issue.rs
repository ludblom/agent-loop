use std::fs;
use std::path::PathBuf;

use anyhow::{anyhow, ensure, Context, Result};
use serde::Serialize;

use crate::cancel;
use crate::cli::Request;
use crate::git;
use crate::github::{AppCredentials, GitHub, Issue, NewPullRequest, PullRequest, RepoName};
use crate::harness;
use crate::labels::{DONE, NEEDS_HUMAN, WORKING};
use crate::report::Report;
use crate::settings::Overrides;
use crate::worktree::{unique_run_id, BRANCH_PREFIX};

pub struct IssueRequest {
    pub repo: RepoName,
    pub number: u64,
    pub app_id: u64,
    pub private_key: PathBuf,
    pub overrides: Overrides,
}

#[derive(Debug, Serialize)]
pub struct IssueReport {
    pub repository: String,
    pub issue: u64,
    pub pull_request: Option<String>,
    pub cancelled: bool,
    pub error: Option<String>,
    pub run: Option<Report>,
}

impl IssueReport {
    pub fn succeeded(&self) -> bool {
        self.error.is_none() && self.pull_request.is_some()
    }
}

pub fn run(request: IssueRequest) -> IssueReport {
    let mut report = IssueReport {
        repository: request.repo.to_string(),
        issue: request.number,
        pull_request: None,
        cancelled: false,
        error: None,
        run: None,
    };
    if let Err(error) = work(request, &mut report) {
        report.error = Some(format!("{error:#}"));
    }
    report
}

fn work(request: IssueRequest, report: &mut IssueReport) -> Result<()> {
    let credentials = AppCredentials::load(request.app_id, &request.private_key)?;
    let github = GitHub::connect(&credentials, request.repo)?;
    let issue = github.issue(request.number)?;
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

    if let Some(pull) = existing_pull_request(&github, issue.number)? {
        report.pull_request = Some(pull.html_url);
        github.remove_label(issue.number, NEEDS_HUMAN)?;
        return github.add_label(issue.number, DONE);
    }

    github.remove_label(issue.number, NEEDS_HUMAN)?;
    github.remove_label(issue.number, DONE)?;
    github.add_label(issue.number, WORKING)?;

    let attempt = attempt(&github, &issue, request.overrides, report);
    github.remove_label(issue.number, WORKING)?;

    match attempt {
        Err(error) if cancel::requested() => {
            report.cancelled = true;
            Err(error)
        }
        Ok(pull) => {
            report.pull_request = Some(pull.html_url.clone());
            github.add_label(issue.number, DONE)?;
            github.comment(issue.number, &success_comment(&pull))
        }
        Err(error) => {
            github.add_label(issue.number, NEEDS_HUMAN)?;
            github.comment(issue.number, &failure_comment(&format!("{error:#}")))?;
            Err(error)
        }
    }
}

fn existing_pull_request(github: &GitHub, issue: u64) -> Result<Option<PullRequest>> {
    Ok(github
        .open_pull_requests()?
        .into_iter()
        .find(|pull| pull.closes_issue(issue, BRANCH_PREFIX)))
}

fn attempt(
    github: &GitHub,
    issue: &Issue,
    overrides: Overrides,
    report: &mut IssueReport,
) -> Result<PullRequest> {
    let checkout = std::env::temp_dir()
        .join("agent-loop")
        .join("clones")
        .join(format!("issue-{}-{}", issue.number, unique_run_id()));
    git::clone(&github.clone_url(), &checkout, github.token())?;
    let base_branch = git::current_branch(&checkout)?;

    let run = report.run.insert(harness::run(&Request {
        repo: checkout.clone(),
        task: task_text(issue),
        base: "HEAD".to_owned(),
        overrides,
    }));
    if !run.succeeded() {
        return Err(anyhow!("`{}`: {}", run.outcome.as_str(), run.detail));
    }

    let branch = run
        .branch
        .as_deref()
        .context("successful run has no branch")?;
    git::push(&checkout, branch, github.token())?;
    let pull = github.open_draft_pull_request(&NewPullRequest {
        title: &issue.title,
        head: branch,
        base: &base_branch,
        body: &pull_request_body(issue.number, run),
    })?;

    fs::remove_dir_all(&checkout).with_context(|| format!("removing {}", checkout.display()))?;
    Ok(pull)
}

fn task_text(issue: &Issue) -> String {
    format!(
        "{}\n\n{}",
        issue.title,
        issue.body.as_deref().unwrap_or_default()
    )
}

fn pull_request_body(issue: u64, run: &Report) -> String {
    let checks = run
        .settings
        .iter()
        .flat_map(|settings| &settings.checks)
        .map(|check| format!("- `{check}`"))
        .collect::<Vec<_>>()
        .join("\n");
    let tests_before = run.baseline_tests.map(|tests| tests.executed());
    let tests_after = run
        .iterations
        .last()
        .and_then(|iteration| iteration.tests)
        .map(|tests| tests.executed());

    format!(
        "Closes #{issue}\n\n\
         ## Summary\n\n{summary}\n\n\
         ## Verification\n\n\
         agent-loop ran these checks itself after the agent finished:\n\n{checks}\n\n\
         Tests: {before} before, {after} after · Iterations: {iterations} · Cost: ${cost:.2}\n",
        summary = quote(&run.detail),
        before = count_or_unknown(tests_before),
        after = count_or_unknown(tests_after),
        iterations = run.iterations.len(),
        cost = run.total_cost_usd,
    )
}

fn success_comment(pull: &PullRequest) -> String {
    format!(
        "agent-loop opened draft pull request #{} for this issue.",
        pull.number
    )
}

pub fn failure_comment(reason: &str) -> String {
    format!(
        "agent-loop stopped without finishing this issue, so a person needs to take a look.\n\n{}\n",
        quote(reason)
    )
}

fn quote(text: &str) -> String {
    text.replace('@', "@\u{200B}")
        .lines()
        .map(|line| format!("> {line}"))
        .collect::<Vec<_>>()
        .join("\n")
}

fn count_or_unknown(count: Option<u32>) -> String {
    count.map_or_else(|| "?".to_owned(), |count| count.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::checks::TestCounts;
    use crate::report::{IterationRecord, Outcome};

    fn tests(passed: u32) -> TestCounts {
        TestCounts {
            passed,
            ..TestCounts::default()
        }
    }

    #[test]
    fn quote_prefixes_lines_and_defuses_mentions() {
        assert_eq!(
            quote("ping @ludblom\nbye"),
            "> ping @\u{200B}ludblom\n> bye"
        );
    }

    #[test]
    fn pull_request_body_links_issue_and_shows_verification() {
        let run = Report {
            outcome: Outcome::Success,
            detail: "Stripped inline comments".to_owned(),
            baseline_tests: Some(tests(4)),
            total_cost_usd: 0.0123,
            iterations: vec![IterationRecord {
                number: 1,
                cost_usd: 0.0123,
                agent_status: None,
                agent_summary: String::new(),
                checks_passed: Some(true),
                tests: Some(tests(5)),
                violations: Vec::new(),
            }],
            ..Report::default()
        };

        let body = pull_request_body(1, &run);

        assert!(body.starts_with("Closes #1\n"));
        assert!(body.contains("> Stripped inline comments"));
        assert!(body.contains("Tests: 4 before, 5 after · Iterations: 1 · Cost: $0.01"));
    }

    #[test]
    fn failure_comment_quotes_reason() {
        let comment = failure_comment("`blocked`: needs a decision");
        assert!(comment.contains("\n\n> `blocked`: needs a decision"));
    }
}
