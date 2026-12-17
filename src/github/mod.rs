mod api;
mod app;

use std::fmt;
use std::str::FromStr;

use anyhow::{anyhow, bail, Result};
use serde::de::{DeserializeOwned, IgnoredAny};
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

const PAGE_SIZE: usize = 100;

#[derive(Debug, Deserialize)]
pub struct PullRequest {
    pub number: u64,
    pub html_url: String,
    #[serde(default)]
    pub state: String,
    #[serde(default)]
    pub merged_at: Option<String>,
    #[serde(default)]
    body: Option<String>,
    pub head: Branch,
    pub base: Branch,
}

#[derive(Debug, Deserialize)]
pub struct Branch {
    #[serde(rename = "ref")]
    pub name: String,
    pub sha: String,
    repo: Option<BranchRepo>,
}

#[derive(Debug, Deserialize)]
struct BranchRepo {
    full_name: String,
}

impl PullRequest {
    pub fn closes_issue(&self, issue: u64, branch_prefix: &str) -> bool {
        let first_line = self.body.as_deref().and_then(|body| body.lines().next());
        self.is_from_agent(branch_prefix) && first_line == Some(format!("Closes #{issue}").as_str())
    }

    pub fn is_from_agent(&self, branch_prefix: &str) -> bool {
        let same_repo = match (&self.head.repo, &self.base.repo) {
            (Some(head), Some(base)) => head.full_name == base.full_name,
            _ => false,
        };
        same_repo && self.head.name.starts_with(branch_prefix)
    }
}

#[derive(Debug, Deserialize)]
pub struct Author {
    pub login: String,
}

#[derive(Debug, Deserialize)]
pub struct Comment {
    pub body: Option<String>,
    pub user: Option<Author>,
}

impl Comment {
    pub fn is_by(&self, login: &str) -> bool {
        is_by(self.user.as_ref(), login)
    }
}

#[derive(Debug, Deserialize)]
pub struct Review {
    pub id: u64,
    pub body: Option<String>,
    pub user: Option<Author>,
    pub state: String,
    pub commit_id: Option<String>,
}

impl Review {
    pub fn is_by(&self, login: &str) -> bool {
        is_by(self.user.as_ref(), login)
    }
}

#[derive(Debug, Deserialize)]
pub struct ReviewComment {
    pub pull_request_review_id: Option<u64>,
    pub path: String,
    pub line: Option<u64>,
    pub body: String,
}

#[derive(Deserialize)]
struct Permission {
    permission: String,
}

fn is_by(user: Option<&Author>, login: &str) -> bool {
    user.is_some_and(|user| user.login == login)
}

pub fn quote(text: &str) -> String {
    defuse_mentions(text)
        .lines()
        .map(|line| format!("> {line}"))
        .collect::<Vec<_>>()
        .join("\n")
}

pub fn defuse_mentions(text: &str) -> String {
    text.replace('@', "@\u{200B}")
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

    pub fn bot_login(&self, credentials: &AppCredentials) -> Result<String> {
        credentials.bot_login(&self.api)
    }

    pub fn repo(&self) -> &RepoName {
        &self.repo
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

    pub fn pull_request(&self, number: u64) -> Result<PullRequest> {
        self.api.get(
            &format!("/repos/{}/pulls/{number}", self.repo),
            self.token.secret(),
        )
    }

    pub fn issue_comments(&self, issue: u64) -> Result<Vec<Comment>> {
        self.all_pages(&format!("/repos/{}/issues/{issue}/comments", self.repo))
    }

    pub fn reviews(&self, pull: u64) -> Result<Vec<Review>> {
        self.all_pages(&format!("/repos/{}/pulls/{pull}/reviews", self.repo))
    }

    pub fn review_comments(&self, pull: u64) -> Result<Vec<ReviewComment>> {
        self.all_pages(&format!("/repos/{}/pulls/{pull}/comments", self.repo))
    }

    pub fn can_write(&self, login: &str) -> Result<bool> {
        let permission: Permission = self.api.get(
            &format!("/repos/{}/collaborators/{login}/permission", self.repo),
            self.token.secret(),
        )?;
        Ok(matches!(
            permission.permission.as_str(),
            "admin" | "maintain" | "write"
        ))
    }

    pub fn post_review(&self, pull: u64, commit: &str, body: &str) -> Result<()> {
        self.api
            .post::<IgnoredAny>(
                &format!("/repos/{}/pulls/{pull}/reviews", self.repo),
                self.token.secret(),
                &serde_json::json!({ "commit_id": commit, "body": body, "event": "COMMENT" }),
            )
            .map(drop)
    }

    fn all_pages<T: DeserializeOwned>(&self, path: &str) -> Result<Vec<T>> {
        let mut items = Vec::new();
        for page in 1.. {
            let batch: Vec<T> = self.api.get(
                &format!("{path}?per_page={PAGE_SIZE}&page={page}"),
                self.token.secret(),
            )?;
            let last = batch.len() < PAGE_SIZE;
            items.extend(batch);
            if last {
                break;
            }
        }
        Ok(items)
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

    fn pull_request(head_repo: &str) -> PullRequest {
        serde_json::from_value(serde_json::json!({
            "number": 5, "html_url": "u", "state": "open", "body": "Closes #1\n\nSummary",
            "head": {"ref": "agent-loop/123-4", "sha": "abc", "repo": {"full_name": head_repo}},
            "base": {"ref": "main", "sha": "def", "repo": {"full_name": "o/r"}}
        }))
        .unwrap()
    }

    #[test]
    fn recognises_agent_pull_request_for_issue() {
        let pull = pull_request("o/r");
        assert!(pull.closes_issue(1, "agent-loop/"));
        assert!(!pull.closes_issue(11, "agent-loop/"));
        assert!(!pull.closes_issue(1, "other/"));
    }

    #[test]
    fn pull_request_from_fork_is_not_the_agents() {
        assert!(!pull_request("fork/r").is_from_agent("agent-loop/"));
    }

    #[test]
    fn quote_prefixes_lines_and_defuses_mentions() {
        assert_eq!(
            quote("ping @ludblom\nbye"),
            "> ping @\u{200B}ludblom\n> bye"
        );
    }

    #[test]
    fn rejects_malformed_repo_names() {
        for text in ["sandbox", "/sandbox", "ludblom/", "a/b/c"] {
            assert!(text.parse::<RepoName>().is_err(), "{text}");
        }
    }
}
