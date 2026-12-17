use std::time::Duration;

use anyhow::Result;

use crate::cancel;
use crate::checks::{self, CheckRun, TestCounts};
use crate::claude::{AgentReply, AgentStatus, ClaudeCode, IMPLEMENTER};
use crate::cli::Request;
use crate::guardrails::{guardrail_violations, Evidence, Violation};
use crate::prompts::{self, Assignment};
use crate::report::{IterationRecord, Outcome, Report};
use crate::settings::{self, Settings};
use crate::worktree::Worktree;

const MIN_BUDGET_USD: f64 = 0.01;
const MAX_REASON_CHARS: usize = 300;

struct Stop {
    outcome: Outcome,
    detail: String,
}

impl Stop {
    fn new(outcome: Outcome, detail: impl Into<String>) -> Self {
        Self {
            outcome,
            detail: detail.into(),
        }
    }
}

struct Verification {
    checks: CheckRun,
    diff: String,
    violations: Vec<Violation>,
}

impl Verification {
    fn accepted(&self) -> bool {
        self.checks.passed() && self.violations.is_empty()
    }
}

pub fn run(request: &Request) -> Report {
    let mut report = Report::default();
    let stop = drive(request, &mut report).unwrap_or_else(|error| {
        if cancel::requested() {
            Stop::new(Outcome::Cancelled, "cancelled by a signal")
        } else {
            Stop::new(Outcome::Error, format!("{error:#}"))
        }
    });
    report.outcome = stop.outcome;
    report.detail = stop.detail;
    report
}

fn drive(request: &Request, report: &mut Report) -> Result<Stop> {
    let worktree = Worktree::create(&request.repo, &request.base)?;
    report.branch = Some(worktree.branch.clone());
    report.worktree = Some(worktree.path.clone());

    let settings = settings::load(
        &request.repo,
        &request.config_rev,
        request.overrides.clone(),
    )?;
    report.settings = Some(settings.clone());

    let baseline =
        checks::run_all(&worktree.path, &settings.checks, check_timeout(&settings))?.tests;
    report.baseline_tests = Some(baseline);

    let assignment = Assignment {
        task: &request.task,
        plan: request.plan.as_deref(),
        review: request.review.as_deref(),
    };
    let stop = iterate(&assignment, &settings, &worktree, baseline, report)?;
    if stop.outcome == Outcome::Success {
        worktree.remove()?;
        report.worktree = None;
    }
    Ok(stop)
}

fn iterate(
    assignment: &Assignment,
    settings: &Settings,
    worktree: &Worktree,
    baseline: TestCounts,
    report: &mut Report,
) -> Result<Stop> {
    let claude = ClaudeCode::new(
        settings.model.clone(),
        Duration::from_secs(settings.agent_timeout_secs),
    );
    let mut session: Option<String> = None;
    let mut prompt =
        prompts::initial_prompt(assignment, &settings.checks, &settings.protected_paths);
    let mut previous_diff = String::new();

    for number in 1..=settings.max_iterations {
        let budget = settings.max_cost_usd - report.total_cost_usd;
        if budget < MIN_BUDGET_USD {
            return Ok(cost_cap(settings));
        }

        let invocation = claude.run::<AgentReply>(
            &worktree.path,
            &IMPLEMENTER,
            &prompt,
            session.as_deref(),
            budget,
        )?;
        report.total_cost_usd += invocation.cost_usd;
        session = Some(invocation.session_id);

        let reply = match invocation.reply {
            Ok(reply) => reply,
            Err(reason) => {
                report
                    .iterations
                    .push(record(number, invocation.cost_usd, None, None));
                if report.total_cost_usd + MIN_BUDGET_USD > settings.max_cost_usd {
                    return Ok(cost_cap(settings));
                }
                return Ok(Stop::new(Outcome::Error, reason));
            }
        };

        if reply.status == AgentStatus::Blocked {
            report
                .iterations
                .push(record(number, invocation.cost_usd, Some(&reply), None));
            return Ok(Stop::new(Outcome::Blocked, reply.summary));
        }

        let verification = verify(settings, worktree, baseline)?;
        report.iterations.push(record(
            number,
            invocation.cost_usd,
            Some(&reply),
            Some(&verification),
        ));

        if verification.diff.is_empty() {
            return Ok(Stop::new(
                Outcome::NoProgress,
                format!(
                    "the agent made no changes. Its reason: {}",
                    brief(&reply.summary)
                ),
            ));
        }
        if verification.accepted() {
            report.commit = Some(worktree.commit(&commit_message(&reply.summary))?);
            return Ok(Stop::new(Outcome::Success, reply.summary));
        }
        if verification.diff == previous_diff {
            return Ok(Stop::new(
                Outcome::NoProgress,
                "the diff did not change since the previous iteration",
            ));
        }

        prompt = prompts::fix_prompt(&verification.checks, &verification.violations);
        previous_diff = verification.diff;
    }

    Ok(Stop::new(
        Outcome::IterationCap,
        format!(
            "checks still failing after {} iterations",
            settings.max_iterations
        ),
    ))
}

fn verify(settings: &Settings, worktree: &Worktree, baseline: TestCounts) -> Result<Verification> {
    let checks = checks::run_all(&worktree.path, &settings.checks, check_timeout(settings))?;
    worktree.stage_all()?;
    let diff = worktree.staged_diff()?;
    let changed_files = worktree.changed_files()?;

    let violations = guardrail_violations(&Evidence {
        baseline_tests: baseline,
        tests: checks.tests,
        diff: &diff,
        changed_files: &changed_files,
        protected_paths: &settings.protected_paths,
        head_moved: worktree.head_moved()?,
    });

    Ok(Verification {
        checks,
        diff,
        violations,
    })
}

fn record(
    number: u32,
    cost_usd: f64,
    reply: Option<&AgentReply>,
    verification: Option<&Verification>,
) -> IterationRecord {
    IterationRecord {
        number,
        cost_usd,
        agent_status: reply.map(|reply| reply.status),
        agent_summary: reply.map(|reply| reply.summary.clone()).unwrap_or_default(),
        checks_passed: verification.map(|v| v.checks.passed()),
        tests: verification.map(|v| v.checks.tests),
        violations: verification
            .map(|v| v.violations.clone())
            .unwrap_or_default(),
    }
}

fn check_timeout(settings: &Settings) -> Duration {
    Duration::from_secs(settings.check_timeout_secs)
}

fn cost_cap(settings: &Settings) -> Stop {
    Stop::new(
        Outcome::CostCap,
        format!("spent the ${:.2} budget", settings.max_cost_usd),
    )
}

fn commit_message(summary: &str) -> String {
    let subject = summary.lines().next().unwrap_or_default();
    format!("agent-loop: {subject}\n\n{summary}")
}

pub fn brief(text: &str) -> String {
    let paragraph = text.trim().split("\n\n").next().unwrap_or_default();
    let words = paragraph.split_whitespace().collect::<Vec<_>>().join(" ");
    if words.chars().count() <= MAX_REASON_CHARS {
        return words;
    }
    let cut: String = words.chars().take(MAX_REASON_CHARS).collect();
    match cut.rfind(". ") {
        Some(end) => cut[..=end].to_owned(),
        None => format!("{}…", cut.trim_end()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn brief_keeps_first_paragraph_on_one_line() {
        assert_eq!(
            brief("Already trimmed in\nparse().\n\nDetails follow."),
            "Already trimmed in parse()."
        );
    }

    #[test]
    fn brief_ends_at_last_full_sentence_when_capped() {
        let reason = brief(&format!("No change needed. {}", "detail ".repeat(60)));
        assert_eq!(reason, "No change needed.");
    }

    #[test]
    fn brief_caps_long_reasons() {
        let reason = brief(&"word ".repeat(200));
        assert!(reason.ends_with('…'));
        assert!(reason.chars().count() <= MAX_REASON_CHARS + 1);
    }
}
