mod config;
mod executor;
mod pipeline;
mod store;

use std::collections::HashSet;
use std::fmt::Display;
use std::path::Path;
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};

use crate::cancel;
use crate::github::{quote, AppCredentials, GitHub, Issue, PullRequest, RepoName};
use crate::labels::{DONE, NEEDS_HUMAN, READY, WORKING};
use crate::stages::{feedback, PullRequestRef, Stage, StageReport};
use crate::worktree::BRANCH_PREFIX;
use config::ControllerConfig;
use executor::{Executor, JobSpec, LocalProcess};
use pipeline::Next;
use store::{Advance, Conclusion, Job, JobState, Store};

const MAX_ATTEMPTS_PER_DAY: u32 = 3;
const DAY_SECS: i64 = 24 * 60 * 60;
const SHUTDOWN_POLL: Duration = Duration::from_millis(200);

pub fn run(config_path: &Path) -> Result<()> {
    let config = ControllerConfig::load(config_path)?;
    let credentials = AppCredentials::load(config.app_id, &config.private_key)?;
    let store = Store::open(&config.database)?;
    let executor = LocalProcess::new(
        std::env::current_exe().context("locating the agent-loop binary")?,
        config.app_id,
        config.private_key.clone(),
    );
    let mut controller = Controller {
        owner: format!("controller-{}", std::process::id()),
        bot: None,
        config,
        credentials,
        store,
        executor: Box::new(executor),
    };

    log(format!(
        "watching {} for `{READY}` every {}s, up to {} job(s) at a time",
        controller
            .config
            .repos
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join(", "),
        controller.config.poll_interval.as_secs(),
        controller.config.max_concurrent_jobs,
    ));

    while !cancel::requested() {
        if let Err(error) = controller.tick() {
            log(format!("tick failed: {error:#}"));
        }
        sleep_unless_cancelled(controller.config.poll_interval);
    }
    controller.shut_down()
}

struct Controller {
    owner: String,
    bot: Option<String>,
    config: ControllerConfig,
    credentials: AppCredentials,
    store: Store,
    executor: Box<dyn Executor>,
}

impl Controller {
    fn tick(&mut self) -> Result<()> {
        self.collect_finished()?;
        self.release_lost_jobs()?;
        for repo in self.config.repos.clone() {
            if let Err(error) = self.sync_repo(&repo) {
                log(format!("{repo}: {error:#}"));
            }
        }
        self.start_queued()?;
        self.renew_leases()
    }

    fn sync_repo(&mut self, repo: &RepoName) -> Result<()> {
        let github = self.github(repo)?;
        let ready = github.open_issues_labelled(READY)?;
        let ready_numbers: HashSet<u64> = ready.iter().map(|issue| issue.number).collect();
        let repo_name = repo.to_string();

        for job in self.store.active_jobs()? {
            if job.repo == repo_name && !ready_numbers.contains(&job.issue) {
                self.cancel(&job)?;
            }
        }

        let since = now() - DAY_SECS;
        let mut open_pulls: Option<Vec<PullRequest>> = None;
        for issue in ready.iter().filter(|issue| is_eligible(issue)) {
            if self.store.attempts_since(&repo_name, issue.number, since)? >= MAX_ATTEMPTS_PER_DAY {
                continue;
            }
            let pulls = match &mut open_pulls {
                Some(pulls) => pulls,
                None => open_pulls.insert(github.open_pull_requests()?),
            };
            let existing = pulls
                .iter()
                .find(|pull| pull.closes_issue(issue.number, BRANCH_PREFIX));
            let has_feedback = match existing {
                Some(pull) => {
                    let bot = self.bot_login(&github)?;
                    !feedback::human_reviews(&github, pull, &bot, true)?.is_empty()
                }
                None => false,
            };
            let existing = existing.map(PullRequestRef::from);
            let stage = first_stage(existing.as_ref(), has_feedback);
            if let Some(id) =
                self.store
                    .enqueue(&repo_name, issue.number, stage, existing.as_ref(), now())?
            {
                log(format!(
                    "job {id}: queued {repo_name}#{} for {stage}",
                    issue.number
                ));
            }
        }

        self.track_pull_requests(&github, &repo_name)
    }

    fn track_pull_requests(&self, github: &GitHub, repo: &str) -> Result<()> {
        for job in self.store.awaiting_merge(repo)? {
            let Some(number) = job.pr_number else {
                continue;
            };
            let pull = github.pull_request(number)?;
            let state = match (pull.merged_at.is_some(), pull.state.as_str()) {
                (true, _) => JobState::Merged,
                (false, "closed") => JobState::Closed,
                _ => continue,
            };
            self.store.finish(
                job.id,
                &conclusion(state, format!("pull request #{number}")),
                now(),
            )?;
            log(format!(
                "job {}: pull request #{number} {}",
                job.id,
                state.as_str()
            ));
        }
        Ok(())
    }

    fn cancel(&mut self, job: &Job) -> Result<()> {
        log(format!(
            "job {}: `{READY}` removed from {}#{}, cancelling",
            job.id, job.repo, job.issue
        ));
        if self.executor.running().contains(&job.id) {
            self.executor.cancel(job.id)
        } else {
            self.store.finish(
                job.id,
                &conclusion(JobState::Cancelled, format!("`{READY}` was removed")),
                now(),
            )?;
            self.github(&job.repo.parse()?)?
                .remove_label(job.issue, WORKING)
        }
    }

    fn start_queued(&mut self) -> Result<()> {
        let free = self
            .config
            .max_concurrent_jobs
            .saturating_sub(self.executor.running().len());
        let queued = self
            .store
            .active_jobs()?
            .into_iter()
            .filter(|job| job.state == JobState::Queued)
            .take(free);

        for job in queued {
            if !self
                .store
                .claim(job.id, &self.owner, self.lease_until(), now())?
            {
                continue;
            }
            if let Err(error) = self.mark_working(&job) {
                log(format!("job {}: could not label: {error:#}", job.id));
            }
            let spec = JobSpec {
                id: job.id,
                repo: &job.repo,
                issue: job.issue,
                stage: job.stage,
                pull_request: job.pr_number,
            };
            match self.executor.start(&spec) {
                Ok(()) => log(format!(
                    "job {}: started {} on {}#{}",
                    job.id, job.stage, job.repo, job.issue
                )),
                Err(error) => {
                    let reason = format!("could not start: {error:#}");
                    self.store.finish(
                        job.id,
                        &conclusion(JobState::Failed, reason.clone()),
                        now(),
                    )?;
                    self.hand_to_human(&job, &reason)?;
                }
            }
        }
        Ok(())
    }

    fn collect_finished(&mut self) -> Result<()> {
        for finished in self.executor.collect_finished()? {
            let job = self.store.job(finished.id)?;
            let report = serde_json::from_str::<StageReport>(&finished.report).ok();
            let cost_usd = report.as_ref().map_or(0.0, |report| report.cost_usd);
            let next = pipeline::next(&job, report.as_ref());
            log(format!(
                "job {}: {} finished, ${cost_usd:.2}, next: {next:?}",
                job.id, job.stage
            ));
            if let Err(error) = self.apply(&job, next, cost_usd, report.as_ref()) {
                log(format!("job {}: {error:#}", job.id));
            }
        }
        Ok(())
    }

    fn apply(
        &self,
        job: &Job,
        next: Next,
        cost_usd: f64,
        report: Option<&StageReport>,
    ) -> Result<()> {
        let detail = report
            .map(|report| report.detail.clone())
            .unwrap_or_default();
        match next {
            Next::Queue {
                stage,
                pull_request,
                review_rounds,
            } => self.store.advance(
                job.id,
                &Advance {
                    stage,
                    pull_request,
                    review_rounds,
                    detail,
                    cost_usd,
                },
                now(),
            ),
            Next::Done => {
                self.store.finish(
                    job.id,
                    &Conclusion {
                        state: JobState::Done,
                        detail,
                        cost_usd,
                    },
                    now(),
                )?;
                self.mark_done(job)
            }
            Next::NeedsHuman(reason) => {
                self.store.finish(
                    job.id,
                    &Conclusion {
                        state: JobState::NeedsHuman,
                        detail: reason.clone(),
                        cost_usd,
                    },
                    now(),
                )?;
                self.hand_to_human(job, &reason)
            }
            Next::Cancelled => {
                self.store.finish(
                    job.id,
                    &Conclusion {
                        state: JobState::Cancelled,
                        detail: "cancelled".to_owned(),
                        cost_usd,
                    },
                    now(),
                )?;
                self.github(&job.repo.parse()?)?
                    .remove_label(job.issue, WORKING)
            }
            Next::Failed(reason) => {
                self.store.finish(
                    job.id,
                    &Conclusion {
                        state: JobState::Failed,
                        detail: reason.clone(),
                        cost_usd,
                    },
                    now(),
                )?;
                self.hand_to_human(job, &reason)
            }
        }
    }

    fn release_lost_jobs(&mut self) -> Result<()> {
        let running = self.executor.running();
        for job in self.store.expired_jobs(now())? {
            if running.contains(&job.id) {
                continue;
            }
            let reason = "the controller lost track of this job, for example after a restart";
            self.store.finish(
                job.id,
                &conclusion(JobState::Lost, reason.to_owned()),
                now(),
            )?;
            log(format!("job {}: lost", job.id));
            self.hand_to_human(&job, reason)?;
        }
        Ok(())
    }

    fn renew_leases(&self) -> Result<()> {
        for id in self.executor.running() {
            self.store
                .renew_lease(id, &self.owner, self.lease_until())?;
        }
        Ok(())
    }

    fn mark_working(&self, job: &Job) -> Result<()> {
        self.github(&job.repo.parse()?)?
            .add_label(job.issue, WORKING)
    }

    fn mark_done(&self, job: &Job) -> Result<()> {
        let github = self.github(&job.repo.parse()?)?;
        github.remove_label(job.issue, WORKING)?;
        github.add_label(job.issue, DONE)?;
        github.comment(job.issue, &done_comment(job))
    }

    fn hand_to_human(&self, job: &Job, reason: &str) -> Result<()> {
        let github = self.github(&job.repo.parse()?)?;
        github.remove_label(job.issue, WORKING)?;
        github.add_label(job.issue, NEEDS_HUMAN)?;
        github.comment(job.issue, &failure_comment(reason, job.pr_number))
    }

    fn bot_login(&mut self, github: &GitHub) -> Result<String> {
        if let Some(bot) = &self.bot {
            return Ok(bot.clone());
        }
        let bot = github.bot_login(&self.credentials)?;
        self.bot = Some(bot.clone());
        Ok(bot)
    }

    fn github(&self, repo: &RepoName) -> Result<GitHub> {
        GitHub::connect(&self.credentials, repo.clone())
    }

    fn lease_until(&self) -> i64 {
        let lease = self.config.poll_interval.as_secs() * 3 + 60;
        now() + i64::try_from(lease).unwrap_or(i64::MAX / 2)
    }

    fn shut_down(&mut self) -> Result<()> {
        let running = self.executor.running();
        log(format!(
            "shutting down, cancelling {} running job(s)",
            running.len()
        ));
        for id in running {
            self.executor.cancel(id)?;
        }
        while !self.executor.running().is_empty() {
            thread::sleep(SHUTDOWN_POLL);
            self.collect_finished()?;
        }
        Ok(())
    }
}

fn is_eligible(issue: &Issue) -> bool {
    ![WORKING, NEEDS_HUMAN, DONE]
        .iter()
        .any(|label| issue.has_label(label))
}

fn first_stage(existing_pull: Option<&PullRequestRef>, has_human_feedback: bool) -> Stage {
    match (existing_pull, has_human_feedback) {
        (Some(_), true) => Stage::Implement,
        (Some(_), false) => Stage::Review,
        (None, _) => Stage::Plan,
    }
}

fn done_comment(job: &Job) -> String {
    let pull = job.pr_number.map_or_else(
        || "The pull request".to_owned(),
        |n| format!("Draft pull request #{n}"),
    );
    format!(
        "agent-loop's reviewer approved the change. {pull} is ready for a person to review: \
         mark it ready for review and merge it if it looks right."
    )
}

fn failure_comment(reason: &str, pull: Option<u64>) -> String {
    let mut comment = format!(
        "agent-loop stopped without finishing this issue, so a person needs to take a look.\n\n{}\n",
        quote(reason)
    );
    if let Some(pull) = pull {
        comment.push_str(&format!(
            "\nThe work so far is in draft pull request #{pull}.\n"
        ));
    }
    comment
}

fn conclusion(state: JobState, detail: String) -> Conclusion {
    Conclusion {
        state,
        detail,
        cost_usd: 0.0,
    }
}

fn sleep_unless_cancelled(duration: Duration) {
    let deadline = Instant::now() + duration;
    while Instant::now() < deadline && !cancel::requested() {
        thread::sleep(SHUTDOWN_POLL);
    }
}

fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs() as i64)
        .unwrap_or_default()
}

fn log(message: impl Display) {
    let seconds_today = now().rem_euclid(DAY_SECS);
    eprintln!(
        "{:02}:{:02}:{:02} {message}",
        seconds_today / 3600,
        seconds_today / 60 % 60,
        seconds_today % 60
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    fn issue_with_labels(labels: &[&str]) -> Issue {
        let labels: Vec<_> = labels
            .iter()
            .map(|name| serde_json::json!({ "name": name }))
            .collect();
        serde_json::from_value(serde_json::json!({
            "number": 1, "title": "t", "body": null, "state": "open", "labels": labels
        }))
        .unwrap()
    }

    #[test]
    fn eligible_only_without_agent_state_labels() {
        assert!(is_eligible(&issue_with_labels(&[READY, "bug"])));
        assert!(!is_eligible(&issue_with_labels(&[READY, WORKING])));
        assert!(!is_eligible(&issue_with_labels(&[READY, NEEDS_HUMAN])));
        assert!(!is_eligible(&issue_with_labels(&[READY, DONE])));
    }

    #[test]
    fn existing_agent_pull_request_starts_at_review_or_at_a_fix() {
        let pull = PullRequestRef {
            number: 4,
            url: "u".to_owned(),
        };
        assert_eq!(first_stage(Some(&pull), false), Stage::Review);
        assert_eq!(first_stage(Some(&pull), true), Stage::Implement);
        assert_eq!(first_stage(None, false), Stage::Plan);
    }

    #[test]
    fn failure_comment_quotes_reason_and_links_the_pull_request() {
        let comment = failure_comment("`blocked`: ask @owner", Some(9));
        assert!(comment.contains("\n\n> `blocked`: ask @\u{200B}owner"));
        assert!(comment.ends_with("draft pull request #9.\n"));
        assert!(!failure_comment("x", None).contains("pull request"));
    }

    #[test]
    fn reports_round_trip_through_json() {
        let text = r#"{"stage": "review", "repository": "o/r", "issue": 3,
            "outcome": "success", "detail": "ok", "cost_usd": 0.2,
            "pull_request": {"number": 7, "url": "u"}, "verdict": "approve",
            "max_review_rounds": 2, "run": null}"#;
        let report: StageReport = serde_json::from_str(text).unwrap();
        assert_eq!(report.stage, Stage::Review);
        assert_eq!(report.pull_request.unwrap().number, 7);
    }
}
