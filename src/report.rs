use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::checks::TestCounts;
use crate::claude::AgentStatus;
use crate::guardrails::Violation;
use crate::settings::Settings;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    Success,
    BaselineFailed,
    Blocked,
    NoProgress,
    IterationCap,
    CostCap,
    Cancelled,
    Error,
}

impl Outcome {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Success => "success",
            Self::BaselineFailed => "baseline_failed",
            Self::Blocked => "blocked",
            Self::NoProgress => "no_progress",
            Self::IterationCap => "iteration_cap",
            Self::CostCap => "cost_cap",
            Self::Cancelled => "cancelled",
            Self::Error => "error",
        }
    }
}

#[derive(Debug, Serialize)]
pub struct IterationRecord {
    pub number: u32,
    pub cost_usd: f64,
    pub agent_status: Option<AgentStatus>,
    pub agent_summary: String,
    pub checks_passed: Option<bool>,
    pub tests: Option<TestCounts>,
    pub violations: Vec<Violation>,
}

#[derive(Debug, Serialize)]
pub struct Report {
    pub outcome: Outcome,
    pub detail: String,
    pub branch: Option<String>,
    pub worktree: Option<PathBuf>,
    pub commit: Option<String>,
    pub settings: Option<Settings>,
    pub baseline_tests: Option<TestCounts>,
    pub total_cost_usd: f64,
    pub iterations: Vec<IterationRecord>,
}

impl Default for Report {
    fn default() -> Self {
        Self {
            outcome: Outcome::Error,
            detail: String::new(),
            branch: None,
            worktree: None,
            commit: None,
            settings: None,
            baseline_tests: None,
            total_cost_usd: 0.0,
            iterations: Vec::new(),
        }
    }
}

impl Report {
    pub fn failed_to_start(error: &anyhow::Error) -> Self {
        Self {
            detail: format!("{error:#}"),
            ..Self::default()
        }
    }

    pub fn succeeded(&self) -> bool {
        self.outcome == Outcome::Success
    }
}
