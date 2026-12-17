use anyhow::Result;

use super::{
    consult, feedback, remove_checkout, review_body, Context, PullRequestRef, StageReport,
};
use crate::claude::{ReviewReply, REVIEWER};
use crate::git;
use crate::harness::brief;
use crate::prompts;
use crate::report::Outcome;
use crate::settings;

pub fn run(context: &Context, number: u64, report: &mut StageReport) -> Result<()> {
    let pull = context.agent_pull_request(number)?;
    report.pull_request = Some(PullRequestRef::from(&pull));

    let checkout = context.clone_repo()?;
    let settings = settings::load(&checkout, "HEAD", context.overrides.clone())?;
    report.max_review_rounds = Some(settings.max_review_rounds);

    let head = &pull.head.sha;
    let diff = git::run(
        &checkout,
        &["diff", &format!("origin/{}...{head}", pull.base.name)],
    )?;
    git::run(&checkout, &["checkout", "--quiet", "--detach", head])?;

    let plan = context.latest_plan()?;
    let humans = feedback::human_reviews(&context.github, &pull, &context.bot, false)?;
    let prompt = prompts::review_prompt(
        &context.task(),
        plan.as_deref(),
        feedback::describe_all(&humans).as_deref(),
        &diff,
        &settings.checks,
    );
    let reply: ReviewReply = consult(&checkout, &settings, &REVIEWER, &prompt, report)?;
    remove_checkout(&checkout)?;

    context
        .github
        .post_review(number, head, &review_body(reply.verdict, &reply.summary))?;
    report.verdict = Some(reply.verdict);
    report.outcome = Outcome::Success;
    report.detail = brief(&reply.summary);
    Ok(())
}
