use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};

use crate::git::run as git;

pub const BRANCH_PREFIX: &str = "agent-loop/";

const COMMITTER: [&str; 4] = [
    "-c",
    "user.name=agent-loop",
    "-c",
    "user.email=agent-loop@localhost",
];

pub struct Worktree {
    repo: PathBuf,
    pub path: PathBuf,
    pub branch: String,
    base_commit: String,
}

impl Worktree {
    pub fn create(repo: &Path, base: &str) -> Result<Self> {
        let base_commit = git(
            repo,
            &["rev-parse", "--verify", &format!("{base}^{{commit}}")],
        )?;
        let run_id = unique_run_id();
        let branch = format!("{BRANCH_PREFIX}{run_id}");
        let path = std::env::temp_dir().join("agent-loop").join(&run_id);

        git(
            repo,
            &[
                "worktree",
                "add",
                "-b",
                &branch,
                path.to_str().context("worktree path is not UTF-8")?,
                &base_commit,
            ],
        )?;

        Ok(Self {
            repo: repo.to_path_buf(),
            path,
            branch,
            base_commit,
        })
    }

    pub fn file_at_base(&self, path: &str) -> Result<Option<String>> {
        let object = format!("{}:{path}", self.base_commit);
        if git(&self.repo, &["cat-file", "-e", &object]).is_err() {
            return Ok(None);
        }
        git(&self.repo, &["show", &object]).map(Some)
    }

    pub fn stage_all(&self) -> Result<()> {
        git(&self.path, &["add", "--all"]).map(drop)
    }

    pub fn staged_diff(&self) -> Result<String> {
        git(&self.path, &["diff", "--cached", &self.base_commit])
    }

    pub fn changed_files(&self) -> Result<Vec<String>> {
        let names = git(
            &self.path,
            &["diff", "--cached", "--name-only", &self.base_commit],
        )?;
        Ok(names.lines().map(str::to_owned).collect())
    }

    pub fn head_moved(&self) -> Result<bool> {
        Ok(git(&self.path, &["rev-parse", "HEAD"])? != self.base_commit)
    }

    pub fn commit(&self, message: &str) -> Result<String> {
        let mut args = COMMITTER.to_vec();
        args.extend(["commit", "--quiet", "--no-verify", "-m", message]);
        git(&self.path, &args)?;
        git(&self.path, &["rev-parse", "HEAD"])
    }

    pub fn remove(self) -> Result<()> {
        let path = self.path.to_str().context("worktree path is not UTF-8")?;
        git(&self.repo, &["worktree", "remove", "--force", path]).map(drop)
    }
}

pub fn unique_run_id() -> String {
    let seconds = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .unwrap_or_default();
    format!("{seconds}-{}", std::process::id())
}
