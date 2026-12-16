use std::fs;
use std::path::Path;

use anyhow::{bail, Context, Result};
use rusqlite::{params, Connection};

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS jobs (
    id               INTEGER PRIMARY KEY,
    repo             TEXT    NOT NULL,
    issue            INTEGER NOT NULL,
    state            TEXT    NOT NULL,
    detail           TEXT,
    pull_request     TEXT,
    cost_usd         REAL    NOT NULL DEFAULT 0,
    lease_owner      TEXT,
    lease_expires_at INTEGER,
    created_at       INTEGER NOT NULL,
    updated_at       INTEGER NOT NULL
);
CREATE UNIQUE INDEX IF NOT EXISTS one_active_job_per_issue
    ON jobs (repo, issue) WHERE state IN ('queued', 'working');
CREATE TABLE IF NOT EXISTS events (
    id     INTEGER PRIMARY KEY,
    job_id INTEGER NOT NULL REFERENCES jobs (id),
    at     INTEGER NOT NULL,
    kind   TEXT    NOT NULL,
    detail TEXT
);
";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JobState {
    Queued,
    Working,
    PrOpen,
    NeedsHuman,
    Cancelled,
    Failed,
    Lost,
}

impl JobState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Working => "working",
            Self::PrOpen => "pr_open",
            Self::NeedsHuman => "needs_human",
            Self::Cancelled => "cancelled",
            Self::Failed => "failed",
            Self::Lost => "lost",
        }
    }

    fn parse(text: &str) -> Result<Self> {
        Ok(match text {
            "queued" => Self::Queued,
            "working" => Self::Working,
            "pr_open" => Self::PrOpen,
            "needs_human" => Self::NeedsHuman,
            "cancelled" => Self::Cancelled,
            "failed" => Self::Failed,
            "lost" => Self::Lost,
            other => bail!("unknown job state `{other}`"),
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Job {
    pub id: i64,
    pub repo: String,
    pub issue: u64,
    pub state: JobState,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Conclusion {
    pub state: JobState,
    pub detail: String,
    pub pull_request: Option<String>,
    pub cost_usd: f64,
}

pub struct Store {
    conn: Connection,
}

impl Store {
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).with_context(|| format!("creating {}", parent.display()))?;
        }
        let conn = Connection::open(path)
            .with_context(|| format!("opening database {}", path.display()))?;
        Self::with_connection(conn)
    }

    fn with_connection(conn: Connection) -> Result<Self> {
        conn.execute_batch(SCHEMA)
            .context("creating database schema")?;
        Ok(Self { conn })
    }

    pub fn enqueue(&self, repo: &str, issue: u64, now: i64) -> Result<Option<i64>> {
        let issue = i64::try_from(issue)?;
        let inserted = self.conn.execute(
            "INSERT OR IGNORE INTO jobs (repo, issue, state, created_at, updated_at)
             VALUES (?1, ?2, 'queued', ?3, ?3)",
            params![repo, issue, now],
        )?;
        if inserted == 0 {
            return Ok(None);
        }
        let id = self.conn.last_insert_rowid();
        self.record_event(id, "queued", "", now)?;
        Ok(Some(id))
    }

    pub fn active_jobs(&self) -> Result<Vec<Job>> {
        self.jobs_where("state IN ('queued', 'working') ORDER BY id", params![])
    }

    pub fn expired_jobs(&self, now: i64) -> Result<Vec<Job>> {
        self.jobs_where(
            "state = 'working' AND lease_expires_at < ?1 ORDER BY id",
            params![now],
        )
    }

    pub fn attempts_since(&self, repo: &str, issue: u64, since: i64) -> Result<u32> {
        let issue = i64::try_from(issue)?;
        let count = self.conn.query_row(
            "SELECT COUNT(*) FROM jobs WHERE repo = ?1 AND issue = ?2 AND created_at >= ?3",
            params![repo, issue, since],
            |row| row.get(0),
        )?;
        Ok(count)
    }

    pub fn claim(&self, id: i64, owner: &str, lease_until: i64, now: i64) -> Result<bool> {
        let claimed = self.conn.execute(
            "UPDATE jobs SET state = 'working', lease_owner = ?2, lease_expires_at = ?3,
                             updated_at = ?4
             WHERE id = ?1 AND state = 'queued'",
            params![id, owner, lease_until, now],
        )? == 1;
        if claimed {
            self.record_event(id, "claimed", owner, now)?;
        }
        Ok(claimed)
    }

    pub fn renew_lease(&self, id: i64, owner: &str, lease_until: i64) -> Result<()> {
        self.conn.execute(
            "UPDATE jobs SET lease_expires_at = ?3
             WHERE id = ?1 AND lease_owner = ?2 AND state = 'working'",
            params![id, owner, lease_until],
        )?;
        Ok(())
    }

    pub fn finish(&self, id: i64, conclusion: &Conclusion, now: i64) -> Result<()> {
        self.conn.execute(
            "UPDATE jobs SET state = ?2, detail = ?3, pull_request = ?4,
                             cost_usd = cost_usd + ?5, lease_owner = NULL,
                             lease_expires_at = NULL, updated_at = ?6
             WHERE id = ?1",
            params![
                id,
                conclusion.state.as_str(),
                conclusion.detail,
                conclusion.pull_request,
                conclusion.cost_usd,
                now
            ],
        )?;
        self.record_event(id, conclusion.state.as_str(), &conclusion.detail, now)
    }

    fn record_event(&self, job_id: i64, kind: &str, detail: &str, now: i64) -> Result<()> {
        self.conn.execute(
            "INSERT INTO events (job_id, at, kind, detail) VALUES (?1, ?2, ?3, ?4)",
            params![job_id, now, kind, detail],
        )?;
        Ok(())
    }

    fn jobs_where(&self, condition: &str, params: impl rusqlite::Params) -> Result<Vec<Job>> {
        let mut statement = self.conn.prepare(&format!(
            "SELECT id, repo, issue, state FROM jobs WHERE {condition}"
        ))?;
        let rows = statement.query_map(params, |row| {
            Ok((
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get::<_, String>(3)?,
            ))
        })?;
        rows.map(|row| {
            let (id, repo, issue, state): (i64, String, i64, String) = row?;
            Ok(Job {
                id,
                repo,
                issue: u64::try_from(issue)?,
                state: JobState::parse(&state)?,
            })
        })
        .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const REPO: &str = "ludblom/agent-loop-sandbox";

    fn store() -> Store {
        Store::with_connection(Connection::open_in_memory().unwrap()).unwrap()
    }

    fn conclusion(state: JobState) -> Conclusion {
        Conclusion {
            state,
            detail: String::new(),
            pull_request: None,
            cost_usd: 0.25,
        }
    }

    #[test]
    fn only_one_active_job_per_issue() {
        let store = store();
        let first = store.enqueue(REPO, 1, 100).unwrap();
        assert!(first.is_some());
        assert_eq!(store.enqueue(REPO, 1, 101).unwrap(), None);
        assert!(store.enqueue(REPO, 2, 101).unwrap().is_some());

        store
            .finish(first.unwrap(), &conclusion(JobState::NeedsHuman), 102)
            .unwrap();
        assert!(store.enqueue(REPO, 1, 103).unwrap().is_some());
        assert_eq!(store.attempts_since(REPO, 1, 0).unwrap(), 2);
        assert_eq!(store.attempts_since(REPO, 1, 103).unwrap(), 1);
    }

    #[test]
    fn claim_is_exclusive() {
        let store = store();
        let id = store.enqueue(REPO, 1, 100).unwrap().unwrap();
        assert!(store.claim(id, "a", 200, 100).unwrap());
        assert!(!store.claim(id, "b", 200, 100).unwrap());
        assert_eq!(store.active_jobs().unwrap()[0].state, JobState::Working);
    }

    #[test]
    fn expired_leases_are_reported_until_renewed() {
        let store = store();
        let id = store.enqueue(REPO, 1, 100).unwrap().unwrap();
        store.claim(id, "a", 150, 100).unwrap();
        assert_eq!(store.expired_jobs(160).unwrap().len(), 1);

        store.renew_lease(id, "a", 300).unwrap();
        assert!(store.expired_jobs(160).unwrap().is_empty());

        store
            .finish(id, &conclusion(JobState::PrOpen), 170)
            .unwrap();
        assert!(store.expired_jobs(400).unwrap().is_empty());
        assert!(store.active_jobs().unwrap().is_empty());
    }
}
