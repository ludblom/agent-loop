use std::fs;
use std::path::Path;

use anyhow::{bail, Context, Result};
use rusqlite::{params, Connection};

use crate::stages::{PullRequestRef, Stage};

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

const MIGRATIONS: &[&str] = &["
ALTER TABLE jobs ADD COLUMN stage TEXT NOT NULL DEFAULT 'plan';
ALTER TABLE jobs ADD COLUMN pr_number INTEGER;
ALTER TABLE jobs ADD COLUMN review_rounds INTEGER NOT NULL DEFAULT 0;
UPDATE jobs
   SET state = 'done', stage = 'implement',
       pr_number = CAST(replace(pull_request, rtrim(pull_request, '0123456789'), '') AS INTEGER)
 WHERE state = 'pr_open';
"];

const JOB_COLUMNS: &str = "id, repo, issue, state, stage, pr_number, review_rounds";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JobState {
    Queued,
    Working,
    Done,
    Merged,
    Closed,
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
            Self::Done => "done",
            Self::Merged => "merged",
            Self::Closed => "closed",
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
            "done" => Self::Done,
            "merged" => Self::Merged,
            "closed" => Self::Closed,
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
    pub stage: Stage,
    pub pr_number: Option<u64>,
    pub review_rounds: u32,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Conclusion {
    pub state: JobState,
    pub detail: String,
    pub cost_usd: f64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Advance {
    pub stage: Stage,
    pub pull_request: Option<PullRequestRef>,
    pub review_rounds: u32,
    pub detail: String,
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

    fn with_connection(mut conn: Connection) -> Result<Self> {
        conn.execute_batch(SCHEMA)
            .context("creating database schema")?;
        migrate(&mut conn)?;
        Ok(Self { conn })
    }

    pub fn enqueue(
        &self,
        repo: &str,
        issue: u64,
        stage: Stage,
        pull_request: Option<&PullRequestRef>,
        now: i64,
    ) -> Result<Option<i64>> {
        let issue = i64::try_from(issue)?;
        let inserted = self.conn.execute(
            "INSERT OR IGNORE INTO jobs
                 (repo, issue, state, stage, pr_number, pull_request, created_at, updated_at)
             VALUES (?1, ?2, 'queued', ?3, ?4, ?5, ?6, ?6)",
            params![
                repo,
                issue,
                stage.as_str(),
                pull_request
                    .map(|pull| pull.number)
                    .map(i64::try_from)
                    .transpose()?,
                pull_request.map(|pull| &pull.url),
                now
            ],
        )?;
        if inserted == 0 {
            return Ok(None);
        }
        let id = self.conn.last_insert_rowid();
        self.record_event(id, "queued", stage.as_str(), now)?;
        Ok(Some(id))
    }

    pub fn job(&self, id: i64) -> Result<Job> {
        self.jobs_where("id = ?1", params![id])?
            .pop()
            .with_context(|| format!("job {id} not found"))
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

    pub fn awaiting_merge(&self, repo: &str) -> Result<Vec<Job>> {
        self.jobs_where(
            "repo = ?1 AND state = 'done' AND pr_number IS NOT NULL ORDER BY id",
            params![repo],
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

    pub fn advance(&self, id: i64, advance: &Advance, now: i64) -> Result<()> {
        let pull = advance.pull_request.as_ref();
        self.conn.execute(
            "UPDATE jobs SET state = 'queued', stage = ?2,
                             pr_number = COALESCE(?3, pr_number),
                             pull_request = COALESCE(?4, pull_request),
                             review_rounds = ?5, detail = ?6, cost_usd = cost_usd + ?7,
                             lease_owner = NULL, lease_expires_at = NULL, updated_at = ?8
             WHERE id = ?1",
            params![
                id,
                advance.stage.as_str(),
                pull.map(|pull| pull.number)
                    .map(i64::try_from)
                    .transpose()?,
                pull.map(|pull| &pull.url),
                advance.review_rounds,
                advance.detail,
                advance.cost_usd,
                now
            ],
        )?;
        let event = format!("{}: {}", advance.stage, advance.detail);
        self.record_event(id, "advanced", &event, now)
    }

    pub fn finish(&self, id: i64, conclusion: &Conclusion, now: i64) -> Result<()> {
        self.conn.execute(
            "UPDATE jobs SET state = ?2, detail = ?3, cost_usd = cost_usd + ?4,
                             lease_owner = NULL, lease_expires_at = NULL, updated_at = ?5
             WHERE id = ?1",
            params![
                id,
                conclusion.state.as_str(),
                conclusion.detail,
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
        let mut statement = self
            .conn
            .prepare(&format!("SELECT {JOB_COLUMNS} FROM jobs WHERE {condition}"))?;
        let rows = statement.query_map(params, |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, i64>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, String>(4)?,
                row.get::<_, Option<i64>>(5)?,
                row.get::<_, u32>(6)?,
            ))
        })?;
        rows.map(|row| {
            let (id, repo, issue, state, stage, pr_number, review_rounds) = row?;
            Ok(Job {
                id,
                repo,
                issue: u64::try_from(issue)?,
                state: JobState::parse(&state)?,
                stage: Stage::parse(&stage)?,
                pr_number: pr_number.map(u64::try_from).transpose()?,
                review_rounds,
            })
        })
        .collect()
    }
}

fn migrate(conn: &mut Connection) -> Result<()> {
    let version: i64 = conn.query_row("PRAGMA user_version", [], |row| row.get(0))?;
    for (index, migration) in MIGRATIONS
        .iter()
        .enumerate()
        .skip(usize::try_from(version)?)
    {
        let transaction = conn.transaction()?;
        transaction
            .execute_batch(migration)
            .with_context(|| format!("migrating the database to version {}", index + 1))?;
        transaction.pragma_update(None, "user_version", i64::try_from(index + 1)?)?;
        transaction.commit()?;
    }
    Ok(())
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
            cost_usd: 0.25,
        }
    }

    fn enqueue(store: &Store, issue: u64, now: i64) -> Option<i64> {
        store.enqueue(REPO, issue, Stage::Plan, None, now).unwrap()
    }

    fn pull(number: u64) -> PullRequestRef {
        PullRequestRef {
            number,
            url: format!("https://github.com/{REPO}/pull/{number}"),
        }
    }

    #[test]
    fn only_one_active_job_per_issue() {
        let store = store();
        let first = enqueue(&store, 1, 100);
        assert!(first.is_some());
        assert_eq!(enqueue(&store, 1, 101), None);
        assert!(enqueue(&store, 2, 101).is_some());

        store
            .finish(first.unwrap(), &conclusion(JobState::NeedsHuman), 102)
            .unwrap();
        assert!(enqueue(&store, 1, 103).is_some());
        assert_eq!(store.attempts_since(REPO, 1, 0).unwrap(), 2);
        assert_eq!(store.attempts_since(REPO, 1, 103).unwrap(), 1);
    }

    #[test]
    fn claim_is_exclusive() {
        let store = store();
        let id = enqueue(&store, 1, 100).unwrap();
        assert!(store.claim(id, "a", 200, 100).unwrap());
        assert!(!store.claim(id, "b", 200, 100).unwrap());
        assert_eq!(store.active_jobs().unwrap()[0].state, JobState::Working);
    }

    #[test]
    fn expired_leases_are_reported_until_renewed() {
        let store = store();
        let id = enqueue(&store, 1, 100).unwrap();
        store.claim(id, "a", 150, 100).unwrap();
        assert_eq!(store.expired_jobs(160).unwrap().len(), 1);

        store.renew_lease(id, "a", 300).unwrap();
        assert!(store.expired_jobs(160).unwrap().is_empty());

        store.finish(id, &conclusion(JobState::Done), 170).unwrap();
        assert!(store.expired_jobs(400).unwrap().is_empty());
        assert!(store.active_jobs().unwrap().is_empty());
    }

    #[test]
    fn advancing_requeues_with_the_next_stage_and_keeps_the_pull_request() {
        let store = store();
        let id = enqueue(&store, 1, 100).unwrap();
        store.claim(id, "a", 150, 100).unwrap();
        store
            .advance(
                id,
                &Advance {
                    stage: Stage::Review,
                    pull_request: Some(pull(7)),
                    review_rounds: 0,
                    detail: String::new(),
                    cost_usd: 0.5,
                },
                110,
            )
            .unwrap();
        store.claim(id, "a", 150, 120).unwrap();
        store
            .advance(
                id,
                &Advance {
                    stage: Stage::Implement,
                    pull_request: None,
                    review_rounds: 1,
                    detail: String::new(),
                    cost_usd: 0.25,
                },
                130,
            )
            .unwrap();

        let job = store.job(id).unwrap();
        assert_eq!(job.state, JobState::Queued);
        assert_eq!(job.stage, Stage::Implement);
        assert_eq!(job.pr_number, Some(7));
        assert_eq!(job.review_rounds, 1);
        assert!(store.expired_jobs(1000).unwrap().is_empty());

        store.claim(id, "a", 150, 140).unwrap();
        store.finish(id, &conclusion(JobState::Done), 150).unwrap();
        assert_eq!(
            store.awaiting_merge(REPO).unwrap(),
            vec![store.job(id).unwrap()]
        );
        assert!(store.awaiting_merge("other/repo").unwrap().is_empty());
    }

    #[test]
    fn migrates_a_version_zero_database() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(SCHEMA).unwrap();
        conn.execute_batch(
            "INSERT INTO jobs (repo, issue, state, pull_request, created_at, updated_at)
             VALUES ('o/r', 3, 'pr_open', 'https://github.com/o/r/pull/12', 1, 1),
                    ('o/r', 4, 'needs_human', NULL, 1, 1);",
        )
        .unwrap();

        let store = Store::with_connection(conn).unwrap();

        let migrated = store.awaiting_merge("o/r").unwrap();
        assert_eq!(migrated.len(), 1);
        assert_eq!(migrated[0].issue, 3);
        assert_eq!(migrated[0].pr_number, Some(12));
        assert_eq!(store.job(2).unwrap().state, JobState::NeedsHuman);

        let reopened = Store::with_connection(store.conn).unwrap();
        assert_eq!(reopened.job(1).unwrap().state, JobState::Done);
    }
}
