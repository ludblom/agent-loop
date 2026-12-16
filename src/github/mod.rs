mod api;
mod app;

use std::fmt;
use std::str::FromStr;

use anyhow::{anyhow, bail, Result};
use serde::de::IgnoredAny;
use serde::Deserialize;
use ureq::http::StatusCode;

use api::Api;
pub use app::{AppCredentials, InstallationToken};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepoName {
    pub owner: String,
    pub name: String,
}

impl FromStr for RepoName {
    type Err = anyhow::Error;

    fn from_str(text: &str) -> Result<Self> {
        let (owner, name) = text
            .split_once('/')
            .filter(|(owner, name)| !owner.is_empty() && !name.is_empty() && !name.contains('/'))
            .ok_or_else(|| anyhow!("expected owner/name, got `{text}`"))?;
        Ok(Self {
            owner: owner.to_owned(),
            name: name.to_owned(),
        })
    }
}

impl fmt::Display for RepoName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{}", self.owner, self.name)
    }
}

#[derive(Debug, Deserialize)]
pub struct Issue {
    pub number: u64,
    pub title: String,
    pub body: Option<String>,
    pub state: String,
    #[serde(default)]
    labels: Vec<Label>,
    pull_request: Option<IgnoredAny>,
}

#[derive(Debug, Deserialize)]
struct Label {
    name: String,
}

impl Issue {
    pub fn is_pull_request(&self) -> bool {
        self.pull_request.is_some()
    }

    pub fn has_label(&self, name: &str) -> bool {
        self.labels.iter().any(|label| label.name == name)
    }
}

#[derive(Debug, Deserialize)]
pub struct PullRequest {
    pub number: u64,
    pub html_url: String,
    #[serde(default)]
    body: Option<String>,
    head: Option<Head>,
}

#[derive(Debug, Deserialize)]
struct Head {
    #[serde(rename = "ref")]
    name: String,
}

impl PullRequest {
    pub fn closes_issue(&self, issue: u64, branch_prefix: &str) -> bool {
        let from_agent = self
            .head
            .as_ref()
            .is_some_and(|head| head.name.starts_with(branch_prefix));
        let first_line = self.body.as_deref().and_then(|body| body.lines().next());
        from_agent && first_line == Some(format!("Closes #{issue}").as_str())
    }
}

pub struct NewPullRequest<'a> {
    pub title: &'a str,
    pub head: &'a str,
    pub base: &'a str,
    pub body: &'a str,
}

pub struct GitHub {
    api: Api,
    token: InstallationToken,
    repo: RepoName,
}

impl GitHub {
    pub fn connect(credentials: &AppCredentials, repo: RepoName) -> Result<Self> {
        let api = Api::new();
        let token = credentials.installation_token(&api, &repo)?;
        Ok(Self { api, token, repo })
    }

    pub fn token(&self) -> &InstallationToken {
        &self.token
    }

    pub fn clone_url(&self) -> String {
        format!("https://github.com/{}.git", self.repo)
    }

    pub fn issue(&self, number: u64) -> Result<Issue> {
        self.api.get(
            &format!("/repos/{}/issues/{number}", self.repo),
            self.token.secret(),
        )
    }

    pub fn open_issues_labelled(&self, label: &str) -> Result<Vec<Issue>> {
        let issues: Vec<Issue> = self.api.get(
            &format!(
                "/repos/{}/issues?state=open&per_page=100&labels={label}",
                self.repo
            ),
            self.token.secret(),
        )?;
        Ok(issues
            .into_iter()
            .filter(|issue| !issue.is_pull_request())
            .collect())
    }

    pub fn open_pull_requests(&self) -> Result<Vec<PullRequest>> {
        self.api.get(
            &format!("/repos/{}/pulls?state=open&per_page=100", self.repo),
            self.token.secret(),
        )
    }

    pub fn add_label(&self, issue: u64, label: &str) -> Result<()> {
        self.api
            .post::<IgnoredAny>(
                &format!("/repos/{}/issues/{issue}/labels", self.repo),
                self.token.secret(),
                &serde_json::json!({ "labels": [label] }),
            )
            .map(drop)
    }

    pub fn remove_label(&self, issue: u64, label: &str) -> Result<()> {
        let path = format!("/repos/{}/issues/{issue}/labels/{label}", self.repo);
        match self.api.delete(&path, self.token.secret())? {
            status if status.is_success() || status == StatusCode::NOT_FOUND => Ok(()),
            status => bail!("DELETE {path} returned {status}"),
        }
    }

    pub fn comment(&self, issue: u64, body: &str) -> Result<()> {
        self.api
            .post::<IgnoredAny>(
                &format!("/repos/{}/issues/{issue}/comments", self.repo),
                self.token.secret(),
                &serde_json::json!({ "body": body }),
            )
            .map(drop)
    }

    pub fn open_draft_pull_request(&self, pull: &NewPullRequest) -> Result<PullRequest> {
        self.api.post(
            &format!("/repos/{}/pulls", self.repo),
            self.token.secret(),
            &serde_json::json!({
                "title": pull.title,
                "head": pull.head,
                "base": pull.base,
                "body": pull.body,
                "draft": true,
            }),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_repo_name() {
        let repo: RepoName = "ludblom/agent-loop-sandbox".parse().unwrap();
        assert_eq!(repo.owner, "ludblom");
        assert_eq!(repo.name, "agent-loop-sandbox");
        assert_eq!(repo.to_string(), "ludblom/agent-loop-sandbox");
    }

    #[test]
    fn recognises_agent_pull_request_for_issue() {
        let pull: PullRequest = serde_json::from_str(
            r#"{"number": 5, "html_url": "u", "body": "Closes #1\n\nSummary",
                "head": {"ref": "agent-loop/123-4"}}"#,
        )
        .unwrap();
        assert!(pull.closes_issue(1, "agent-loop/"));
        assert!(!pull.closes_issue(11, "agent-loop/"));
        assert!(!pull.closes_issue(1, "other/"));
    }

    #[test]
    fn rejects_malformed_repo_names() {
        for text in ["sandbox", "/sandbox", "ludblom/", "a/b/c"] {
            assert!(text.parse::<RepoName>().is_err(), "{text}");
        }
    }
}
