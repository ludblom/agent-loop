use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use anyhow::{bail, Context, Result};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use crate::process;

const EDIT_TOOLS: &[&str] = &[
    "Read",
    "Edit",
    "Write",
    "Glob",
    "Grep",
    "Bash(cargo build *)",
    "Bash(cargo check *)",
    "Bash(cargo test *)",
    "Bash(cargo clippy *)",
    "Bash(cargo fmt *)",
];

const READ_TOOLS: &[&str] = &["Read", "Glob", "Grep"];
const WRITE_TOOLS: &[&str] = &["Edit", "Write", "NotebookEdit", "Bash"];

pub struct Role {
    allowed_tools: &'static [&'static str],
    disallowed_tools: &'static [&'static str],
    schema: &'static str,
}

pub const IMPLEMENTER: Role = Role {
    allowed_tools: EDIT_TOOLS,
    disallowed_tools: &[],
    schema: r#"{
  "type": "object",
  "properties": {
    "status": { "type": "string", "enum": ["done", "blocked"] },
    "summary": { "type": "string" }
  },
  "required": ["status", "summary"],
  "additionalProperties": false
}"#,
};

pub const PLANNER: Role = Role {
    allowed_tools: READ_TOOLS,
    disallowed_tools: WRITE_TOOLS,
    schema: r#"{
  "type": "object",
  "properties": {
    "status": { "type": "string", "enum": ["ready", "blocked"] },
    "plan": { "type": "string" }
  },
  "required": ["status", "plan"],
  "additionalProperties": false
}"#,
};

pub const REVIEWER: Role = Role {
    allowed_tools: READ_TOOLS,
    disallowed_tools: WRITE_TOOLS,
    schema: r#"{
  "type": "object",
  "properties": {
    "verdict": { "type": "string", "enum": ["approve", "request_changes"] },
    "summary": { "type": "string" }
  },
  "required": ["verdict", "summary"],
  "additionalProperties": false
}"#,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum AgentStatus {
    Done,
    Blocked,
}

#[derive(Debug, Clone, Deserialize)]
pub struct AgentReply {
    pub status: AgentStatus,
    pub summary: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PlanStatus {
    Ready,
    Blocked,
}

#[derive(Debug, Clone, Deserialize)]
pub struct PlanReply {
    pub status: PlanStatus,
    pub plan: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Verdict {
    Approve,
    RequestChanges,
}

impl Verdict {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Approve => "approve",
            Self::RequestChanges => "request_changes",
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "approve" => Some(Self::Approve),
            "request_changes" => Some(Self::RequestChanges),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct ReviewReply {
    pub verdict: Verdict,
    pub summary: String,
}

#[derive(Debug)]
pub struct Invocation<T> {
    pub session_id: String,
    pub cost_usd: f64,
    pub reply: Result<T, String>,
}

#[derive(Deserialize)]
struct RawResult {
    session_id: String,
    #[serde(default)]
    total_cost_usd: f64,
    #[serde(default)]
    is_error: bool,
    #[serde(default)]
    subtype: String,
    structured_output: Option<serde_json::Value>,
}

pub struct ClaudeCode {
    model: Option<String>,
    timeout: Duration,
    target_dir: Option<PathBuf>,
}

impl ClaudeCode {
    pub fn new(model: Option<String>, timeout: Duration) -> Self {
        Self {
            model,
            timeout,
            target_dir: None,
        }
    }

    pub fn with_target_dir(mut self, target_dir: Option<PathBuf>) -> Self {
        self.target_dir = target_dir;
        self
    }

    pub fn run<T: DeserializeOwned>(
        &self,
        dir: &Path,
        role: &Role,
        prompt: &str,
        resume_session: Option<&str>,
        budget_usd: f64,
    ) -> Result<Invocation<T>> {
        let mut command = Command::new("claude");
        command
            .current_dir(dir)
            .args(["--print", "--output-format", "json"])
            .args(["--json-schema", role.schema])
            .args(["--max-budget-usd", &format!("{budget_usd:.2}")])
            .arg("--allowedTools")
            .args(role.allowed_tools);
        if !role.disallowed_tools.is_empty() {
            command.arg("--disallowedTools").args(role.disallowed_tools);
        }
        if let Some(target_dir) = &self.target_dir {
            command.env("CARGO_TARGET_DIR", target_dir);
        }
        if let Some(model) = &self.model {
            command.args(["--model", model]);
        }
        if let Some(session) = resume_session {
            command.args(["--resume", session]);
        }

        let finished = process::run(&mut command, Some(prompt), self.timeout)?;
        if finished.timed_out() {
            bail!("claude did not finish within {}s", self.timeout.as_secs());
        }

        let stdout = finished.stdout;
        if stdout.trim().is_empty() {
            bail!(
                "claude exited with {:?} and no output: {}",
                finished.status,
                finished.stderr.trim()
            );
        }
        parse_invocation(&stdout)
    }
}

fn parse_invocation<T: DeserializeOwned>(stdout: &str) -> Result<Invocation<T>> {
    let raw: RawResult =
        serde_json::from_str(stdout.trim()).context("parsing claude JSON output")?;

    let reply = match (raw.is_error, raw.structured_output) {
        (false, Some(value)) => serde_json::from_value(value)
            .map_err(|error| format!("structured output did not match schema: {error}")),
        (_, _) => Err(format!(
            "claude run ended without a reply ({})",
            raw.subtype
        )),
    };

    Ok(Invocation {
        session_id: raw.session_id,
        cost_usd: raw.total_cost_usd,
        reply,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_successful_run() {
        let stdout = r#"{"type":"result","subtype":"success","is_error":false,
            "session_id":"abc","total_cost_usd":0.25,
            "structured_output":{"status":"blocked","summary":"needs a credential"}}"#;
        let invocation = parse_invocation::<AgentReply>(stdout).unwrap();
        let reply = invocation.reply.unwrap();
        assert_eq!(invocation.session_id, "abc");
        assert_eq!(invocation.cost_usd, 0.25);
        assert_eq!(reply.status, AgentStatus::Blocked);
        assert_eq!(reply.summary, "needs a credential");
    }

    #[test]
    fn failed_run_keeps_cost_and_reports_subtype() {
        let stdout = r#"{"subtype":"error_max_budget_usd","is_error":true,
            "session_id":"abc","total_cost_usd":1.5}"#;
        let invocation = parse_invocation::<AgentReply>(stdout).unwrap();
        assert_eq!(invocation.cost_usd, 1.5);
        assert!(invocation
            .reply
            .unwrap_err()
            .contains("error_max_budget_usd"));
    }

    #[test]
    fn parses_review_reply() {
        let stdout = r#"{"is_error":false,"session_id":"abc","total_cost_usd":0.1,
            "structured_output":{"verdict":"request_changes","summary":"add a test"}}"#;
        let reply = parse_invocation::<ReviewReply>(stdout)
            .unwrap()
            .reply
            .unwrap();
        assert_eq!(reply.verdict, Verdict::RequestChanges);
        assert_eq!(Verdict::parse(reply.verdict.as_str()), Some(reply.verdict));
    }
}
