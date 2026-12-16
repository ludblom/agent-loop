mod config;
mod executor;
mod store;

use std::collections::HashSet;
use std::fmt::Display;
use std::path::Path;
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use serde::Deserialize;

use crate::cancel;
use crate::github::{AppCredentials, GitHub, Issue, RepoName};
use crate::issue::failure_comment;
use crate::labels::{DONE, NEEDS_HUMAN, READY, WORKING};
use config::ControllerConfig;
use executor::{Executor, JobSpec, LocalProcess};
use store::{Conclusion, Job, JobState, Store};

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
        let github = GitHub::connect(&self.credentials, repo.clone())?;
        let ready = github.open_issues_labelled(READY)?;
        let ready_numbers: HashSet<u64> = ready.iter().map(|issue| issue.number).collect();
        let repo_name = repo.to_string();

        for job in self.store.active_jobs()? {
            if job.repo == repo_name && !ready_numbers.contains(&job.issue) {
                self.cancel(&job)?;
            }
        }

        let since = now() - DAY_SECS;
        for issue in ready.iter().filter(|issue| is_eligible(issue)) {
            if self.store.attempts_since(&repo_name, issue.number, since)? >= MAX_ATTEMPTS_PER_DAY {
                continue;
            }
            if let Some(id) = self.store.enqueue(&repo_name, issue.number, now())? {
                log(format!("job {id}: queued {repo_name}#{}", issue.number));
            }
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
                &Conclusion {
                    state: JobState::Cancelled,
                    detail: format!("`{READY}` was removed"),
                    pull_request: None,
                    cost_usd: 0.0,
                },
                now(),
            )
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
            let spec = JobSpec {
                id: job.id,
                repo: &job.repo,
                issue: job.issue,
            };
            match self.executor.start(&spec) {
                Ok(()) => log(format!(
                    "job {}: started {}#{}",
                    job.id, job.repo, job.issue
                )),
                Err(error) => self.store.finish(
                    job.id,
                    &failed(format!("could not start: {error:#}")),
                    now(),
                )?,
            }
        }
        Ok(())
    }

    fn collect_finished(&mut self) -> Result<()> {
        let active = self.store.active_jobs()?;
        for finished in self.executor.collect_finished()? {
            let conclusion = conclude(&finished.report);
            self.store.finish(finished.id, &conclusion, now())?;
            log(format!(
                "job {}: {} ({}) ${:.2}",
                finished.id,
                conclusion.state.as_str(),
                conclusion
                    .pull_request
                    .as_deref()
                    .unwrap_or(&conclusion.detail),
                conclusion.cost_usd
            ));
            if conclusion.state == JobState::Failed {
                if let Some(job) = active.iter().find(|job| job.id == finished.id) {
                    self.hand_to_human(job, &conclusion.detail)?;
                }
            }
        }
        Ok(())
    }

    fn release_lost_jobs(&mut self) -> Result<()> {
        let running = self.executor.running();
        for job in self.store.expired_jobs(now())? {
            if running.contains(&job.id) {
                continue;
            }
            let reason = "the controller lost track of this job, for example after a restart";
            self.store.finish(job.id, &lost(reason), now())?;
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

    fn hand_to_human(&self, job: &Job, reason: &str) -> Result<()> {
        let github = GitHub::connect(&self.credentials, job.repo.parse()?)?;
        github.remove_label(job.issue, WORKING)?;
        github.add_label(job.issue, NEEDS_HUMAN)?;
        github.comment(job.issue, &failure_comment(reason))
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

#[derive(Deserialize)]
struct JobReport {
    pull_request: Option<String>,
    #[serde(default)]
    cancelled: bool,
    error: Option<String>,
    run: Option<RunSummary>,
}

#[derive(Deserialize)]
struct RunSummary {
    total_cost_usd: f64,
}

fn conclude(report: &str) -> Conclusion {
    let Ok(report) = serde_json::from_str::<JobReport>(report) else {
        return failed("the job ended without a report".to_owned());
    };
    let cost_usd = report.run.map_or(0.0, |run| run.total_cost_usd);
    let (state, detail) = match (report.pull_request.clone(), report.cancelled) {
        (Some(_), _) => (JobState::PrOpen, String::new()),
        (None, true) => (JobState::Cancelled, "cancelled".to_owned()),
        (None, false) => (JobState::NeedsHuman, report.error.unwrap_or_default()),
    };
    Conclusion {
        state,
        detail,
        pull_request: report.pull_request,
        cost_usd,
    }
}

fn failed(detail: String) -> Conclusion {
    Conclusion {
        state: JobState::Failed,
        detail,
        pull_request: None,
        cost_usd: 0.0,
    }
}

fn lost(detail: &str) -> Conclusion {
    Conclusion {
        state: JobState::Lost,
        detail: detail.to_owned(),
        pull_request: None,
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
    fn concludes_from_job_reports() {
        let pr = conclude(
            r#"{"pull_request": "https://x/pull/5", "cancelled": false, "error": null,
                "run": {"total_cost_usd": 0.5}}"#,
        );
        assert_eq!(pr.state, JobState::PrOpen);
        assert_eq!(pr.pull_request.as_deref(), Some("https://x/pull/5"));
        assert_eq!(pr.cost_usd, 0.5);

        let blocked = conclude(r#"{"pull_request": null, "error": "`blocked`: why", "run": null}"#);
        assert_eq!(blocked.state, JobState::NeedsHuman);
        assert_eq!(blocked.detail, "`blocked`: why");

        let cancelled = conclude(r#"{"pull_request": null, "cancelled": true, "error": "x"}"#);
        assert_eq!(cancelled.state, JobState::Cancelled);

        assert_eq!(conclude("").state, JobState::Failed);
    }
}
