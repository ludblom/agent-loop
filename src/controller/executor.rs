use std::collections::HashMap;
use std::io::Read;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::thread::{self, JoinHandle};

use anyhow::{Context, Result};

use crate::stages::Stage;

pub struct JobSpec<'a> {
    pub id: i64,
    pub repo: &'a str,
    pub issue: u64,
    pub stage: Stage,
    pub pull_request: Option<u64>,
}

pub struct FinishedJob {
    pub id: i64,
    pub report: String,
}

pub trait Executor {
    fn start(&mut self, job: &JobSpec) -> Result<()>;
    fn cancel(&mut self, job_id: i64) -> Result<()>;
    fn collect_finished(&mut self) -> Result<Vec<FinishedJob>>;
    fn running(&self) -> Vec<i64>;
}

pub struct LocalProcess {
    program: PathBuf,
    app_id: u64,
    private_key: PathBuf,
    jobs: HashMap<i64, RunningJob>,
}

struct RunningJob {
    child: Child,
    report: JoinHandle<String>,
}

impl LocalProcess {
    pub fn new(program: PathBuf, app_id: u64, private_key: PathBuf) -> Self {
        Self {
            program,
            app_id,
            private_key,
            jobs: HashMap::new(),
        }
    }
}

impl Executor for LocalProcess {
    fn start(&mut self, job: &JobSpec) -> Result<()> {
        let mut command = Command::new(&self.program);
        command
            .arg(job.stage.as_str())
            .arg(job.repo)
            .arg(job.issue.to_string());
        if let Some(pull) = job.pull_request {
            command.arg("--pr").arg(pull.to_string());
        }
        let mut child = command
            .arg("--app-id")
            .arg(self.app_id.to_string())
            .arg("--private-key")
            .arg(&self.private_key)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .with_context(|| format!("starting job {}", job.id))?;

        let mut stdout = child.stdout.take().context("job stdout unavailable")?;
        let report = thread::spawn(move || {
            let mut text = String::new();
            let _ = stdout.read_to_string(&mut text);
            text
        });
        self.jobs.insert(job.id, RunningJob { child, report });
        Ok(())
    }

    fn cancel(&mut self, job_id: i64) -> Result<()> {
        if let Some(job) = self.jobs.get(&job_id) {
            Command::new("kill")
                .args(["-TERM", &job.child.id().to_string()])
                .status()
                .context("sending SIGTERM to job")?;
        }
        Ok(())
    }

    fn collect_finished(&mut self) -> Result<Vec<FinishedJob>> {
        let mut done = Vec::new();
        for (&id, job) in &mut self.jobs {
            if job
                .child
                .try_wait()
                .context("checking job process")?
                .is_some()
            {
                done.push(id);
            }
        }
        Ok(done
            .into_iter()
            .filter_map(|id| self.jobs.remove(&id).map(|job| (id, job)))
            .map(|(id, job)| FinishedJob {
                id,
                report: job.report.join().unwrap_or_default(),
            })
            .collect())
    }

    fn running(&self) -> Vec<i64> {
        self.jobs.keys().copied().collect()
    }
}
