use anyhow::Result;

use super::{consult, plan_body, remove_checkout, Context, StageReport};
use crate::claude::{PlanReply, PlanStatus, PLANNER};
use crate::prompts;
use crate::report::Outcome;
use crate::settings;

pub fn run(context: &Context, report: &mut StageReport) -> Result<()> {
    let checkout = context.clone_repo()?;
    let settings = settings::load(&checkout, "HEAD", context.overrides.clone())?;
    let prompt = prompts::plan_prompt(&context.task(), &settings.checks);
    let reply: PlanReply = consult(&checkout, &settings, &PLANNER, &prompt, report)?;
    remove_checkout(&checkout)?;

    match reply.status {
        PlanStatus::Blocked => {
            report.outcome = Outcome::Blocked;
            report.detail = reply.plan.trim().to_owned();
        }
        PlanStatus::Ready => {
            context
                .github
                .comment(context.issue.number, &plan_body(&reply.plan))?;
            report.outcome = Outcome::Success;
            report.detail = "posted a plan on the issue".to_owned();
        }
    }
    Ok(())
}
