use std::collections::HashMap;

use anyhow::Result;

use crate::github::{GitHub, PullRequest, Review, ReviewComment};

const FEEDBACK_STATES: [&str; 2] = ["CHANGES_REQUESTED", "COMMENTED"];

#[derive(Debug, PartialEq)]
pub struct HumanReview {
    pub reviewer: String,
    pub changes_requested: bool,
    pub body: String,
    pub comments: Vec<String>,
}

pub fn human_reviews(
    github: &GitHub,
    pull: &PullRequest,
    bot: &str,
    latest_commit_only: bool,
) -> Result<Vec<HumanReview>> {
    let commit = latest_commit_only.then_some(pull.head.sha.as_str());
    let reviews = github.reviews(pull.number)?;
    let candidates: Vec<&Review> = reviews
        .iter()
        .filter(|review| is_candidate(review, bot, commit))
        .collect();
    if candidates.is_empty() {
        return Ok(Vec::new());
    }

    let mut can_write = HashMap::new();
    let comments = github.review_comments(pull.number)?;
    let mut trusted = Vec::new();
    for review in candidates {
        let Some(login) = review.user.as_ref().map(|user| user.login.clone()) else {
            continue;
        };
        let allowed = match can_write.get(&login) {
            Some(&allowed) => allowed,
            None => {
                let allowed = github.can_write(&login)?;
                can_write.insert(login.clone(), allowed);
                allowed
            }
        };
        if !allowed {
            continue;
        }
        if let Some(human) = human_review(review, login, &comments) {
            trusted.push(human);
        }
    }
    Ok(trusted)
}

fn is_candidate(review: &Review, bot: &str, commit: Option<&str>) -> bool {
    let human = review
        .user
        .as_ref()
        .is_some_and(|user| !user.login.ends_with("[bot]"));
    human
        && !review.is_by(bot)
        && FEEDBACK_STATES.contains(&review.state.as_str())
        && commit.is_none_or(|commit| review.commit_id.as_deref() == Some(commit))
}

fn human_review(
    review: &Review,
    reviewer: String,
    comments: &[ReviewComment],
) -> Option<HumanReview> {
    let comments: Vec<String> = comments
        .iter()
        .filter(|comment| comment.pull_request_review_id == Some(review.id))
        .map(|comment| match comment.line {
            Some(line) => format!("{} line {line}: {}", comment.path, comment.body.trim()),
            None => format!("{}: {}", comment.path, comment.body.trim()),
        })
        .collect();
    let body = review.body.as_deref().unwrap_or_default().trim().to_owned();
    (!body.is_empty() || !comments.is_empty()).then(|| HumanReview {
        reviewer,
        changes_requested: review.state == "CHANGES_REQUESTED",
        body,
        comments,
    })
}

pub fn combine(agent: Option<&str>, humans: &[HumanReview]) -> Option<String> {
    let mut parts = Vec::new();
    if let Some(agent) = agent {
        parts.push(format!("From the agent-loop reviewer:\n{}", agent.trim()));
    }
    parts.extend(humans.iter().map(describe));
    (!parts.is_empty()).then(|| parts.join("\n\n"))
}

pub fn describe_all(humans: &[HumanReview]) -> Option<String> {
    combine(None, humans)
}

fn describe(human: &HumanReview) -> String {
    let kind = if human.changes_requested {
        "requested changes"
    } else {
        "commented"
    };
    let mut text = format!(
        "From {} (a person with write access), who {kind}:",
        human.reviewer
    );
    if !human.body.is_empty() {
        text.push('\n');
        text.push_str(&human.body);
    }
    if !human.comments.is_empty() {
        text.push_str("\nInline comments:");
        for comment in &human.comments {
            text.push_str("\n- ");
            text.push_str(comment);
        }
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    fn review(id: u64, login: &str, state: &str, commit: &str, body: &str) -> Review {
        serde_json::from_value(serde_json::json!({
            "id": id, "body": body, "state": state, "commit_id": commit,
            "user": {"login": login}
        }))
        .unwrap()
    }

    fn comment(review: u64, path: &str, line: Option<u64>, body: &str) -> ReviewComment {
        serde_json::from_value(serde_json::json!({
            "pull_request_review_id": review, "path": path, "line": line, "body": body
        }))
        .unwrap()
    }

    const BOT: &str = "agent-loop-personal[bot]";

    #[test]
    fn only_human_feedback_reviews_on_the_commit_are_candidates() {
        let on_head = |login, state| review(1, login, state, "head", "x");
        assert!(is_candidate(
            &on_head("ludblom", "CHANGES_REQUESTED"),
            BOT,
            Some("head")
        ));
        assert!(is_candidate(
            &on_head("ludblom", "COMMENTED"),
            BOT,
            Some("head")
        ));
        assert!(!is_candidate(
            &on_head("ludblom", "APPROVED"),
            BOT,
            Some("head")
        ));
        assert!(!is_candidate(&on_head(BOT, "COMMENTED"), BOT, Some("head")));
        assert!(!is_candidate(
            &on_head("dependabot[bot]", "COMMENTED"),
            BOT,
            Some("head")
        ));

        let old = review(2, "ludblom", "CHANGES_REQUESTED", "old", "x");
        assert!(!is_candidate(&old, BOT, Some("head")));
        assert!(is_candidate(&old, BOT, None));
    }

    #[test]
    fn human_review_collects_its_inline_comments() {
        let comments = [
            comment(7, "src/deck.rs", Some(12), " Use rand here. "),
            comment(7, "src/main.rs", None, "Drop the allow"),
            comment(8, "src/other.rs", Some(1), "Not this review"),
        ];
        let human = human_review(
            &review(7, "ludblom", "CHANGES_REQUESTED", "head", ""),
            "ludblom".to_owned(),
            &comments,
        )
        .unwrap();
        assert_eq!(
            human.comments,
            vec![
                "src/deck.rs line 12: Use rand here.",
                "src/main.rs: Drop the allow"
            ]
        );
        assert!(human_review(
            &review(9, "ludblom", "COMMENTED", "head", "  "),
            "ludblom".to_owned(),
            &comments
        )
        .is_none());
    }

    #[test]
    fn combine_labels_each_source() {
        let human = HumanReview {
            reviewer: "ludblom".to_owned(),
            changes_requested: true,
            body: "Please use rand.".to_owned(),
            comments: vec!["src/deck.rs line 3: here".to_owned()],
        };
        let text = combine(Some("Add a test."), std::slice::from_ref(&human)).unwrap();
        assert_eq!(
            text,
            "From the agent-loop reviewer:\nAdd a test.\n\n\
             From ludblom (a person with write access), who requested changes:\n\
             Please use rand.\nInline comments:\n- src/deck.rs line 3: here"
        );
        assert_eq!(combine(None, &[]), None);
    }
}
