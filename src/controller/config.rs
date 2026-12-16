use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{ensure, Context, Result};
use serde::Deserialize;

use crate::github::RepoName;
use crate::paths;

const DEFAULT_POLL_INTERVAL_SECS: u64 = 60;
const DEFAULT_MAX_CONCURRENT_JOBS: usize = 1;

#[derive(Debug)]
pub struct ControllerConfig {
    pub poll_interval: Duration,
    pub max_concurrent_jobs: usize,
    pub database: PathBuf,
    pub app_id: u64,
    pub private_key: PathBuf,
    pub repos: Vec<RepoName>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawConfig {
    poll_interval_secs: Option<u64>,
    max_concurrent_jobs: Option<usize>,
    database: Option<PathBuf>,
    github_app: RawGitHubApp,
    #[serde(default, rename = "repo")]
    repos: Vec<RawRepo>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawGitHubApp {
    app_id: u64,
    private_key: Option<PathBuf>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawRepo {
    name: String,
}

impl ControllerConfig {
    pub fn load(path: &Path) -> Result<Self> {
        let text = fs::read_to_string(path)
            .with_context(|| format!("reading controller config {}", path.display()))?;
        Self::parse(&text).with_context(|| format!("in {}", path.display()))
    }

    fn parse(text: &str) -> Result<Self> {
        let raw: RawConfig = toml::from_str(text)?;
        let repos = raw
            .repos
            .iter()
            .map(|repo| repo.name.parse())
            .collect::<Result<Vec<RepoName>>>()?;
        ensure!(!repos.is_empty(), "add at least one [[repo]]");

        let max_concurrent_jobs = raw
            .max_concurrent_jobs
            .unwrap_or(DEFAULT_MAX_CONCURRENT_JOBS);
        ensure!(
            max_concurrent_jobs > 0,
            "max_concurrent_jobs must be at least 1"
        );

        Ok(Self {
            poll_interval: Duration::from_secs(
                raw.poll_interval_secs.unwrap_or(DEFAULT_POLL_INTERVAL_SECS),
            ),
            max_concurrent_jobs,
            database: raw
                .database
                .map(|path| paths::expand_home(&path))
                .unwrap_or_else(paths::default_database),
            app_id: raw.github_app.app_id,
            private_key: raw
                .github_app
                .private_key
                .map(|path| paths::expand_home(&path))
                .unwrap_or_else(paths::default_private_key),
            repos,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_minimal_config_with_defaults() {
        let config = ControllerConfig::parse(
            r#"
            [github_app]
            app_id = 6250338

            [[repo]]
            name = "ludblom/agent-loop-sandbox"
            "#,
        )
        .unwrap();
        assert_eq!(config.app_id, 6250338);
        assert_eq!(config.poll_interval, Duration::from_secs(60));
        assert_eq!(config.max_concurrent_jobs, 1);
        assert_eq!(config.repos[0].to_string(), "ludblom/agent-loop-sandbox");
        assert_eq!(config.private_key, paths::default_private_key());
    }

    #[test]
    fn requires_a_repo() {
        let error = ControllerConfig::parse("[github_app]\napp_id = 1\n").unwrap_err();
        assert!(error.to_string().contains("[[repo]]"));
    }

    #[test]
    fn rejects_unknown_keys() {
        assert!(ControllerConfig::parse(
            "poll_seconds = 5\n[github_app]\napp_id = 1\n[[repo]]\nname = \"a/b\"\n"
        )
        .is_err());
    }
}
