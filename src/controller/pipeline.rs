use crate::claude::Verdict;
use crate::report::Outcome;
use crate::stages::{PullRequestRef, Stage, StageReport};

use super::store::Job;

#[derive(Debug, PartialEq)]
pub enum Next {
    Queue {
        stage: Stage,
        pull_request: Option<PullRequestRef>,
        review_rounds: u32,
    },
    Done,
    NeedsHuman(String),
    Cancelled,
    Failed(String),
}

pub fn next(job: &Job, report: Option<&StageReport>) -> Next {
    let Some(report) = report else {
        return Next::Failed(format!("the {} stage ended without a report", job.stage));
    };
    if report.stage != job.stage {
        return Next::Failed(format!(
            "expected a {} report, got a {} report",
            job.stage, report.stage
        ));
    }
    match report.outcome {
        Outcome::Success => {}
        Outcome::Cancelled => return Next::Cancelled,
        outcome => {
            return Next::NeedsHuman(format!(
                "The {} stage stopped with `{}`: {}",
                job.stage,
                outcome.as_str(),
                report.detail
            ))
        }
    }

    let queue = |stage, review_rounds| Next::Queue {
        stage,
        pull_request: report.pull_request.clone(),
        review_rounds,
    };
    match job.stage {
        Stage::Plan => queue(Stage::Implement, job.review_rounds),
        Stage::Implement if report.pull_request.is_none() && job.pr_number.is_none() => {
            Next::Failed("the implement stage succeeded without a pull request".to_owned())
        }
        Stage::Implement => queue(Stage::Review, job.review_rounds),
        Stage::Review => {
            let rounds = job.review_rounds + 1;
            match (report.verdict, report.max_review_rounds) {
                (Some(Verdict::Approve), _) => Next::Done,
                (Some(Verdict::RequestChanges), Some(max)) if rounds > max => {
                    Next::NeedsHuman(format!(
                        "The reviewer still requested changes after {max} fix round(s): {}",
                        report.detail
                    ))
                }
                (Some(Verdict::RequestChanges), Some(_)) => queue(Stage::Implement, rounds),
                _ => Next::Failed("the review report has no verdict or round limit".to_owned()),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::controller::store::JobState;

    fn job(stage: Stage, review_rounds: u32) -> Job {
        Job {
            id: 1,
            repo: "o/r".to_owned(),
            issue: 3,
            state: JobState::Working,
            stage,
            pr_number: (stage != Stage::Plan).then_some(7),
            review_rounds,
        }
    }

    fn report(stage: Stage, outcome: Outcome) -> StageReport {
        StageReport {
            stage,
            repository: "o/r".to_owned(),
            issue: 3,
            outcome,
            detail: "why".to_owned(),
            cost_usd: 0.1,
            pull_request: None,
            verdict: None,
            max_review_rounds: None,
            run: None,
        }
    }

    fn review(verdict: Verdict, max: u32) -> StageReport {
        StageReport {
            verdict: Some(verdict),
            max_review_rounds: Some(max),
            ..report(Stage::Review, Outcome::Success)
        }
    }

    fn pull() -> PullRequestRef {
        PullRequestRef {
            number: 7,
            url: "https://github.com/o/r/pull/7".to_owned(),
        }
    }

    #[test]
    fn plan_then_implement_then_review() {
        let planned = next(
            &job(Stage::Plan, 0),
            Some(&report(Stage::Plan, Outcome::Success)),
        );
        assert_eq!(
            planned,
            Next::Queue {
                stage: Stage::Implement,
                pull_request: None,
                review_rounds: 0
            }
        );

        let mut implemented = report(Stage::Implement, Outcome::Success);
        implemented.pull_request = Some(pull());
        let mut first_implement = job(Stage::Implement, 0);
        first_implement.pr_number = None;
        assert_eq!(
            next(&first_implement, Some(&implemented)),
            Next::Queue {
                stage: Stage::Review,
                pull_request: Some(pull()),
                review_rounds: 0
            }
        );
    }

    #[test]
    fn implement_without_a_pull_request_fails() {
        let mut first_implement = job(Stage::Implement, 0);
        first_implement.pr_number = None;
        let outcome = next(
            &first_implement,
            Some(&report(Stage::Implement, Outcome::Success)),
        );
        assert!(matches!(outcome, Next::Failed(_)));
    }

    #[test]
    fn approval_finishes_the_job() {
        assert_eq!(
            next(&job(Stage::Review, 1), Some(&review(Verdict::Approve, 2))),
            Next::Done
        );
    }

    #[test]
    fn requested_changes_loop_until_the_round_limit() {
        assert_eq!(
            next(
                &job(Stage::Review, 0),
                Some(&review(Verdict::RequestChanges, 2))
            ),
            Next::Queue {
                stage: Stage::Implement,
                pull_request: None,
                review_rounds: 1
            }
        );
        assert!(matches!(
            next(
                &job(Stage::Review, 1),
                Some(&review(Verdict::RequestChanges, 2))
            ),
            Next::Queue {
                review_rounds: 2,
                ..
            }
        ));
        let Next::NeedsHuman(reason) = next(
            &job(Stage::Review, 2),
            Some(&review(Verdict::RequestChanges, 2)),
        ) else {
            panic!("expected needs-human");
        };
        assert!(reason.contains("after 2 fix round(s)"));
    }

    #[test]
    fn zero_rounds_hands_the_first_change_request_to_a_person() {
        assert!(matches!(
            next(
                &job(Stage::Review, 0),
                Some(&review(Verdict::RequestChanges, 0))
            ),
            Next::NeedsHuman(_)
        ));
    }

    #[test]
    fn unsuccessful_stages_stop_the_job() {
        let Next::NeedsHuman(reason) = next(
            &job(Stage::Plan, 0),
            Some(&report(Stage::Plan, Outcome::Blocked)),
        ) else {
            panic!("expected needs-human");
        };
        assert_eq!(reason, "The plan stage stopped with `blocked`: why");

        assert_eq!(
            next(
                &job(Stage::Implement, 1),
                Some(&report(Stage::Implement, Outcome::Cancelled))
            ),
            Next::Cancelled
        );
        assert!(matches!(
            next(&job(Stage::Review, 0), None),
            Next::Failed(_)
        ));
        assert!(matches!(
            next(
                &job(Stage::Review, 0),
                Some(&report(Stage::Plan, Outcome::Success))
            ),
            Next::Failed(_)
        ));
    }
}
