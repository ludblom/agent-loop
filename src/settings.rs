use std::path::Path;

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};

use crate::git;

pub const REPO_CONFIG_PATH: &str = ".agent-loop/config.toml";

const ALWAYS_PROTECTED: &str = ".agent-loop/";
const DEFAULT_CHECKS: [&str; 2] = ["cargo build --all-targets", "cargo test"];
const DEFAULT_MAX_COST_USD: f64 = 5.0;
const DEFAULT_MAX_ITERATIONS: u32 = 5;
const DEFAULT_MAX_REVIEW_ROUNDS: u32 = 2;
const DEFAULT_CHECK_TIMEOUT_SECS: u64 = 900;
const DEFAULT_AGENT_TIMEOUT_SECS: u64 = 1800;

#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct RepoConfig {
    model: Option<String>,
    allow_failing_baseline: bool,
    checks: Option<Vec<String>>,
    protect: Vec<String>,
    budget: BudgetConfig,
    timeouts: TimeoutConfig,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct BudgetConfig {
    max_cost_usd: Option<f64>,
    max_iterations: Option<u32>,
    max_review_rounds: Option<u32>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct TimeoutConfig {
    check_secs: Option<u64>,
    agent_secs: Option<u64>,
}

impl RepoConfig {
    pub fn parse(text: &str) -> Result<Self> {
        toml::from_str(text).with_context(|| format!("parsing {REPO_CONFIG_PATH}"))
    }
}

#[derive(Debug, Clone, Default)]
pub struct Overrides {
    pub model: Option<String>,
    pub allow_failing_baseline: bool,
    pub checks: Vec<String>,
    pub protect: Vec<String>,
    pub max_cost_usd: Option<f64>,
    pub max_iterations: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Settings {
    pub model: Option<String>,
    pub allow_failing_baseline: bool,
    pub checks: Vec<String>,
    pub protected_paths: Vec<String>,
    pub max_cost_usd: f64,
    pub max_iterations: u32,
    pub max_review_rounds: u32,
    pub check_timeout_secs: u64,
    pub agent_timeout_secs: u64,
}

pub fn load(repo: &Path, rev: &str, overrides: Overrides) -> Result<Settings> {
    let repo_config = match git::file_at(repo, rev, REPO_CONFIG_PATH)? {
        Some(text) => RepoConfig::parse(&text)?,
        None => RepoConfig::default(),
    };
    resolve(overrides, repo_config)
}

pub fn resolve(overrides: Overrides, repo: RepoConfig) -> Result<Settings> {
    let checks = Some(overrides.checks)
        .filter(|checks| !checks.is_empty())
        .or(repo.checks)
        .unwrap_or_else(|| DEFAULT_CHECKS.map(String::from).to_vec());
    if checks.iter().all(|check| check.trim().is_empty()) {
        bail!("at least one check is required");
    }

    let mut protected_paths = vec![ALWAYS_PROTECTED.to_owned()];
    for path in repo.protect.into_iter().chain(overrides.protect) {
        if !protected_paths.contains(&path) {
            protected_paths.push(path);
        }
    }

    let max_cost_usd = overrides
        .max_cost_usd
        .or(repo.budget.max_cost_usd)
        .unwrap_or(DEFAULT_MAX_COST_USD);
    if max_cost_usd <= 0.0 {
        bail!("max_cost_usd must be positive");
    }

    Ok(Settings {
        model: overrides.model.or(repo.model),
        allow_failing_baseline: overrides.allow_failing_baseline || repo.allow_failing_baseline,
        checks,
        protected_paths,
        max_cost_usd,
        max_iterations: overrides
            .max_iterations
            .or(repo.budget.max_iterations)
            .unwrap_or(DEFAULT_MAX_ITERATIONS),
        max_review_rounds: repo
            .budget
            .max_review_rounds
            .unwrap_or(DEFAULT_MAX_REVIEW_ROUNDS),
        check_timeout_secs: repo
            .timeouts
            .check_secs
            .unwrap_or(DEFAULT_CHECK_TIMEOUT_SECS),
        agent_timeout_secs: repo
            .timeouts
            .agent_secs
            .unwrap_or(DEFAULT_AGENT_TIMEOUT_SECS),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_without_config_or_overrides() {
        let settings = resolve(Overrides::default(), RepoConfig::default()).unwrap();
        assert_eq!(settings.checks, DEFAULT_CHECKS.map(String::from));
        assert_eq!(settings.protected_paths, vec![ALWAYS_PROTECTED]);
        assert_eq!(settings.max_iterations, DEFAULT_MAX_ITERATIONS);
        assert_eq!(settings.max_review_rounds, DEFAULT_MAX_REVIEW_ROUNDS);
        assert_eq!(settings.model, None);
        assert!(!settings.allow_failing_baseline);
    }

    #[test]
    fn repo_config_applies_and_overrides_win() {
        let repo = RepoConfig::parse(
            r#"
            model = "sonnet"
            checks = ["cargo test"]
            protect = ["tests/"]

            [budget]
            max_cost_usd = 2.0
            max_iterations = 3
            max_review_rounds = 4

            [timeouts]
            check_secs = 60
            "#,
        )
        .unwrap();
        let overrides = Overrides {
            model: Some("opus".to_owned()),
            protect: vec!["Cargo.toml".to_owned(), "tests/".to_owned()],
            max_iterations: Some(7),
            ..Overrides::default()
        };

        let settings = resolve(overrides, repo).unwrap();

        assert_eq!(settings.model.as_deref(), Some("opus"));
        assert_eq!(settings.checks, vec!["cargo test"]);
        assert_eq!(
            settings.protected_paths,
            vec![ALWAYS_PROTECTED, "tests/", "Cargo.toml"]
        );
        assert_eq!(settings.max_cost_usd, 2.0);
        assert_eq!(settings.max_iterations, 7);
        assert_eq!(settings.max_review_rounds, 4);
        assert_eq!(settings.check_timeout_secs, 60);
        assert_eq!(settings.agent_timeout_secs, DEFAULT_AGENT_TIMEOUT_SECS);
    }

    #[test]
    fn override_checks_replace_repo_checks() {
        let repo = RepoConfig::parse(r#"checks = ["cargo test"]"#).unwrap();
        let overrides = Overrides {
            checks: vec!["make test".to_owned()],
            ..Overrides::default()
        };
        assert_eq!(resolve(overrides, repo).unwrap().checks, vec!["make test"]);
    }

    #[test]
    fn failing_baseline_can_be_allowed_by_repo_or_override() {
        let repo = RepoConfig::parse("allow_failing_baseline = true").unwrap();
        assert!(
            resolve(Overrides::default(), repo)
                .unwrap()
                .allow_failing_baseline
        );

        let overrides = Overrides {
            allow_failing_baseline: true,
            ..Overrides::default()
        };
        assert!(
            resolve(overrides, RepoConfig::default())
                .unwrap()
                .allow_failing_baseline
        );
    }

    #[test]
    fn rejects_empty_checks() {
        let repo = RepoConfig::parse("checks = []").unwrap();
        assert!(resolve(Overrides::default(), repo).is_err());
    }

    #[test]
    fn rejects_unknown_keys() {
        assert!(RepoConfig::parse(r#"protected = ["tests/"]"#).is_err());
    }
}
