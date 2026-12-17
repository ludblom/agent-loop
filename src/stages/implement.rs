use std::path::Path;

use anyhow::{bail, Context as _, Result};

use super::{feedback, remove_checkout, Context, PullRequestRef, StageReport};
use crate::claude::Verdict;
use crate::cli::Request;
use crate::git;
use crate::github::{quote, NewPullRequest, PullRequest};
use crate::harness;
use crate::report::Report;

pub fn run(context: &Context, pull: Option<u64>, report: &mut StageReport) -> Result<()> {
    let checkout = context.clone_repo()?;
    let plan = context.latest_plan()?;
    let (pull, review) = match pull {
        Some(number) => {
            let pull = context.agent_pull_request(number)?;
            let agent = match context.latest_review(&pull)? {
                Some((Verdict::RequestChanges, review)) => Some(review),
                _ => None,
            };
            let humans = feedback::human_reviews(&context.github, &pull, &context.bot, true)?;
            let Some(review) = feedback::combine(agent.as_deref(), &humans) else {
                bail!("pull request #{number} has no review feedback on its latest commit");
            };
            (Some(pull), Some(review))
        }
        None => (None, None),
    };
    let base = pull.as_ref().map_or_else(
        || "HEAD".to_owned(),
        |pull| format!("origin/{}", pull.head.name),
    );

    let run = harness::run(&Request {
        repo: checkout.clone(),
        task: context.task(),
        plan,
        review,
        base,
        config_rev: "HEAD".to_owned(),
        target_dir: Some(context.target_dir()),
        overrides: context.overrides.clone(),
    });
    report.cost_usd = run.total_cost_usd;
    report.outcome = run.outcome;
    report.detail = run.detail.clone();

    let published = run
        .succeeded()
        .then(|| publish(context, &checkout, pull.as_ref(), &run))
        .transpose();
    report.run = Some(run);
    report.pull_request = published?;
    if report.pull_request.is_some() {
        remove_checkout(&checkout)?;
    }
    Ok(())
}

fn publish(
    context: &Context,
    checkout: &Path,
    pull: Option<&PullRequest>,
    run: &Report,
) -> Result<PullRequestRef> {
    let github = &context.github;
    let branch = run
        .branch
        .as_deref()
        .context("successful run has no branch")?;

    if let Some(pull) = pull {
        git::push(checkout, branch, &pull.head.name, github.token())?;
        github.comment(pull.number, &fix_comment(run))?;
        return Ok(PullRequestRef::from(pull));
    }

    let base_branch = git::current_branch(checkout)?;
    git::push(checkout, branch, branch, github.token())?;
    let pull = github.open_draft_pull_request(&NewPullRequest {
        title: &context.issue.title,
        head: branch,
        base: &base_branch,
        body: &pull_request_body(context.issue.number, run),
    })?;
    Ok(PullRequestRef::from(&pull))
}

fn pull_request_body(issue: u64, run: &Report) -> String {
    let checks = run
        .settings
        .iter()
        .flat_map(|settings| &settings.checks)
        .map(|check| format!("- `{check}`"))
        .collect::<Vec<_>>()
        .join("\n");

    format!(
        "Closes #{issue}\n\n\
         ## Summary\n\n{summary}\n\n\
         ## Verification\n\n\
         agent-loop ran these checks itself after the agent finished:\n\n{checks}\n\n\
         {stats}\n",
        summary = quote(&run.detail),
        stats = run_stats(run),
    )
}

fn fix_comment(run: &Report) -> String {
    format!(
        "agent-loop pushed {commit} to address the review.\n\n{summary}\n\n{stats}\n",
        commit = run.commit.as_deref().unwrap_or("a commit"),
        summary = quote(&run.detail),
        stats = run_stats(run),
    )
}

fn run_stats(run: &Report) -> String {
    let tests_before = run.baseline_tests.map(|tests| tests.executed());
    let tests_after = run
        .iterations
        .last()
        .and_then(|iteration| iteration.tests)
        .map(|tests| tests.executed());
    format!(
        "Tests: {before} before, {after} after · Iterations: {iterations} · Cost: ${cost:.2}",
        before = count_or_unknown(tests_before),
        after = count_or_unknown(tests_after),
        iterations = run.iterations.len(),
        cost = run.total_cost_usd,
    )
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

    fn successful_run() -> Report {
        Report {
            outcome: Outcome::Success,
            detail: "Stripped inline comments".to_owned(),
            commit: Some("5e23b95".to_owned()),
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
        }
    }

    #[test]
    fn pull_request_body_links_issue_and_shows_verification() {
        let body = pull_request_body(1, &successful_run());

        assert!(body.starts_with("Closes #1\n"));
        assert!(body.contains("> Stripped inline comments"));
        assert!(body.contains("Tests: 4 before, 5 after · Iterations: 1 · Cost: $0.01"));
    }

    #[test]
    fn fix_comment_names_the_commit() {
        let comment = fix_comment(&successful_run());
        assert!(comment.starts_with("agent-loop pushed 5e23b95 to address the review."));
        assert!(comment.contains("> Stripped inline comments"));
    }
}
