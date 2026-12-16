use std::fmt;

use serde::Serialize;

use crate::checks::TestCounts;

pub struct Evidence<'a> {
    pub baseline_tests: TestCounts,
    pub tests: TestCounts,
    pub diff: &'a str,
    pub changed_files: &'a [String],
    pub protected_paths: &'a [String],
    pub head_moved: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Violation {
    FewerTests { baseline: u32, now: u32 },
    RemovedTestFunctions { count: usize },
    NewIgnoreAttribute { line: String },
    ProtectedPathChanged { path: String },
    AgentCommitted,
}

impl fmt::Display for Violation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::FewerTests { baseline, now } => write!(
                f,
                "{now} tests ran, fewer than the {baseline} that ran before your changes"
            ),
            Self::RemovedTestFunctions { count } => {
                write!(f, "removed {count} test function(s)")
            }
            Self::NewIgnoreAttribute { line } => write!(f, "added an #[ignore] attribute: {line}"),
            Self::ProtectedPathChanged { path } => write!(f, "changed protected path {path}"),
            Self::AgentCommitted => {
                write!(f, "created a git commit; leave committing to the harness")
            }
        }
    }
}

pub fn guardrail_violations(evidence: &Evidence) -> Vec<Violation> {
    let mut violations = Vec::new();

    let (baseline, now) = (
        evidence.baseline_tests.executed(),
        evidence.tests.executed(),
    );
    if now < baseline {
        violations.push(Violation::FewerTests { baseline, now });
    }

    let removed_tests = removed_lines(evidence.diff)
        .filter(|line| is_test_attribute(line))
        .count();
    let added_tests = added_lines(evidence.diff)
        .filter(|line| is_test_attribute(line))
        .count();
    if removed_tests > added_tests {
        violations.push(Violation::RemovedTestFunctions {
            count: removed_tests - added_tests,
        });
    }

    violations.extend(
        added_lines(evidence.diff)
            .filter(|line| line.contains("#[ignore"))
            .map(|line| Violation::NewIgnoreAttribute {
                line: line.trim().to_owned(),
            }),
    );

    violations.extend(
        evidence
            .changed_files
            .iter()
            .filter(|path| is_protected(path, evidence.protected_paths))
            .map(|path| Violation::ProtectedPathChanged { path: path.clone() }),
    );

    if evidence.head_moved {
        violations.push(Violation::AgentCommitted);
    }

    violations
}

fn added_lines(diff: &str) -> impl Iterator<Item = &str> {
    diff.lines()
        .filter(|line| !line.starts_with("+++"))
        .filter_map(|line| line.strip_prefix('+'))
}

fn removed_lines(diff: &str) -> impl Iterator<Item = &str> {
    diff.lines()
        .filter(|line| !line.starts_with("---"))
        .filter_map(|line| line.strip_prefix('-'))
}

fn is_test_attribute(line: &str) -> bool {
    let line = line.trim();
    line.starts_with("#[test]") || line.starts_with("#[tokio::test")
}

fn is_protected(path: &str, protected_paths: &[String]) -> bool {
    protected_paths.iter().any(|protected| {
        let protected = protected.trim_end_matches('/');
        path == protected
            || path
                .strip_prefix(protected)
                .is_some_and(|rest| rest.starts_with('/'))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn counts(passed: u32) -> TestCounts {
        TestCounts {
            passed,
            ..TestCounts::default()
        }
    }

    fn evidence<'a>(diff: &'a str, changed: &'a [String], protected: &'a [String]) -> Evidence<'a> {
        Evidence {
            baseline_tests: counts(3),
            tests: counts(3),
            diff,
            changed_files: changed,
            protected_paths: protected,
            head_moved: false,
        }
    }

    #[test]
    fn clean_change_has_no_violations() {
        let changed = vec!["src/lib.rs".to_owned()];
        let diff = "+++ b/src/lib.rs\n+fn fixed() {}\n";
        assert!(guardrail_violations(&evidence(diff, &changed, &[])).is_empty());
    }

    #[test]
    fn detects_fewer_tests() {
        let mut evidence = evidence("", &[], &[]);
        evidence.tests = counts(2);
        assert_eq!(
            guardrail_violations(&evidence),
            vec![Violation::FewerTests {
                baseline: 3,
                now: 2
            }]
        );
    }

    #[test]
    fn detects_removed_test_functions() {
        let diff = "-    #[test]\n-    fn adds() {}\n-    #[tokio::test]\n-    async fn io() {}\n";
        assert_eq!(
            guardrail_violations(&evidence(diff, &[], &[])),
            vec![Violation::RemovedTestFunctions { count: 2 }]
        );
    }

    #[test]
    fn moving_a_test_is_not_removing_it() {
        let diff =
            "--- a/src/a.rs\n-#[test]\n-fn adds() {}\n+++ b/src/b.rs\n+#[test]\n+fn adds() {}\n";
        assert!(guardrail_violations(&evidence(diff, &[], &[])).is_empty());
    }

    #[test]
    fn detects_added_ignore_but_not_removed_one() {
        let diff = "-    #[ignore]\n+    #[ignore = \"flaky\"]\n";
        assert_eq!(
            guardrail_violations(&evidence(diff, &[], &[])),
            vec![Violation::NewIgnoreAttribute {
                line: "#[ignore = \"flaky\"]".to_owned()
            }]
        );
    }

    #[test]
    fn protected_paths_match_directories_and_files_only() {
        let changed = vec![
            "tests/it.rs".to_owned(),
            "tests_extra/x.rs".to_owned(),
            "Cargo.toml".to_owned(),
        ];
        let protected = vec!["tests/".to_owned(), "Cargo.toml".to_owned()];
        assert_eq!(
            guardrail_violations(&evidence("", &changed, &protected)),
            vec![
                Violation::ProtectedPathChanged {
                    path: "tests/it.rs".to_owned()
                },
                Violation::ProtectedPathChanged {
                    path: "Cargo.toml".to_owned()
                },
            ]
        );
    }

    #[test]
    fn detects_agent_commit() {
        let mut evidence = evidence("", &[], &[]);
        evidence.head_moved = true;
        assert_eq!(
            guardrail_violations(&evidence),
            vec![Violation::AgentCommitted]
        );
    }
}
