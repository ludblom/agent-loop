use std::path::Path;
use std::process::Command;
use std::time::Duration;

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};

use crate::process;

const ALLOWED_TOOLS: &[&str] = &[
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

const REPLY_SCHEMA: &str = r#"{
  "type": "object",
  "properties": {
    "status": { "type": "string", "enum": ["done", "blocked"] },
    "summary": { "type": "string" }
  },
  "required": ["status", "summary"],
  "additionalProperties": false
}"#;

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

#[derive(Debug)]
pub struct Invocation {
    pub session_id: String,
    pub cost_usd: f64,
    pub reply: Result<AgentReply, String>,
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
}

impl ClaudeCode {
    pub fn new(model: Option<String>, timeout: Duration) -> Self {
        Self { model, timeout }
    }

    pub fn run(
        &self,
        dir: &Path,
        prompt: &str,
        resume_session: Option<&str>,
        budget_usd: f64,
    ) -> Result<Invocation> {
        let mut command = Command::new("claude");
        command
            .current_dir(dir)
            .args(["--print", "--output-format", "json"])
            .args(["--json-schema", REPLY_SCHEMA])
            .args(["--max-budget-usd", &format!("{budget_usd:.2}")])
            .arg("--allowedTools")
            .args(ALLOWED_TOOLS);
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

fn parse_invocation(stdout: &str) -> Result<Invocation> {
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
        let invocation = parse_invocation(stdout).unwrap();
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
        let invocation = parse_invocation(stdout).unwrap();
        assert_eq!(invocation.cost_usd, 1.5);
        assert!(invocation
            .reply
            .unwrap_err()
            .contains("error_max_budget_usd"));
    }
}
