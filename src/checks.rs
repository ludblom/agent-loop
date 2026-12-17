use std::path::Path;
use std::process::Command;
use std::time::Duration;

use anyhow::{Context, Result};
use serde::Serialize;

use crate::process;

const OUTPUT_TAIL_LINES: usize = 80;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct TestCounts {
    pub passed: u32,
    pub failed: u32,
    pub ignored: u32,
}

impl TestCounts {
    pub fn executed(&self) -> u32 {
        self.passed + self.failed
    }

    fn add(&mut self, other: TestCounts) {
        self.passed += other.passed;
        self.failed += other.failed;
        self.ignored += other.ignored;
    }
}

#[derive(Debug)]
pub struct CheckResult {
    pub command: String,
    pub passed: bool,
    pub output_tail: String,
}

#[derive(Debug)]
pub struct CheckRun {
    pub results: Vec<CheckResult>,
    pub tests: TestCounts,
}

impl CheckRun {
    pub fn passed(&self) -> bool {
        self.results.iter().all(|result| result.passed)
    }

    pub fn failures(&self) -> impl Iterator<Item = &CheckResult> {
        self.results.iter().filter(|result| !result.passed)
    }
}

pub fn run_all(
    dir: &Path,
    commands: &[String],
    timeout: Duration,
    target_dir: Option<&Path>,
) -> Result<CheckRun> {
    let mut results = Vec::with_capacity(commands.len());
    let mut tests = TestCounts::default();

    for command in commands {
        let mut shell = Command::new("sh");
        shell.arg("-c").arg(command).current_dir(dir);
        if let Some(target_dir) = target_dir {
            shell.env("CARGO_TARGET_DIR", target_dir);
        }
        let finished = process::run(&mut shell, None, timeout)
            .with_context(|| format!("running check `{command}`"))?;

        let mut combined = format!("{}{}", finished.stdout, finished.stderr);
        if finished.timed_out() {
            combined.push_str(&format!("\nkilled after {}s timeout", timeout.as_secs()));
        }
        tests.add(parse_test_counts(&combined));
        results.push(CheckResult {
            command: command.clone(),
            passed: finished.succeeded(),
            output_tail: tail(&combined, OUTPUT_TAIL_LINES),
        });
    }

    Ok(CheckRun { results, tests })
}

pub fn tail(text: &str, max_lines: usize) -> String {
    let lines: Vec<&str> = text.lines().collect();
    let start = lines.len().saturating_sub(max_lines);
    lines[start..].join("\n")
}

pub fn parse_test_counts(output: &str) -> TestCounts {
    let mut total = TestCounts::default();

    for line in output.lines() {
        let Some(summary) = line.trim().strip_prefix("test result:") else {
            continue;
        };
        let Some((_, counts)) = summary.split_once(". ") else {
            continue;
        };
        for part in counts.split(';') {
            let mut words = part.split_whitespace();
            let (Some(number), Some(label)) = (words.next(), words.next()) else {
                continue;
            };
            let Ok(number) = number.parse::<u32>() else {
                continue;
            };
            match label {
                "passed" => total.passed += number,
                "failed" => total.failed += number,
                "ignored" => total.ignored += number,
                _ => {}
            }
        }
    }

    total
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tail_keeps_last_lines() {
        assert_eq!(tail("a\nb\nc\nd", 2), "c\nd");
    }

    #[test]
    fn tail_returns_everything_when_short() {
        assert_eq!(tail("a\nb", 10), "a\nb");
        assert_eq!(tail("", 3), "");
    }

    #[test]
    fn parses_and_sums_cargo_test_summaries() {
        let output = "\
running 3 tests
test result: ok. 3 passed; 0 failed; 1 ignored; 0 measured; 0 filtered out; finished in 0.01s

running 2 tests
test result: FAILED. 1 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s
";
        assert_eq!(
            parse_test_counts(output),
            TestCounts {
                passed: 4,
                failed: 1,
                ignored: 1
            }
        );
    }

    #[test]
    fn no_summary_means_zero_tests() {
        assert_eq!(
            parse_test_counts("error[E0425]: cannot find value"),
            TestCounts::default()
        );
    }
}
