// crates/agent-vessel/src/merger.rs
//
// PR Merge Execution — separated for modularity and reusability.
// Handles the "merge" phase of VESSEL's workflow.

use anyhow::Result;
use pocketflow_core::{MergeMethod, MergeResult, PrInfo};
use tracing::{info, warn};

/// PR Merger — executes PR merges via GitHub API.
pub struct PrMerger {
    client: github::GithubRestClient,
    default_method: MergeMethod,
}

impl PrMerger {
    pub fn new(client: github::GithubRestClient, default_method: MergeMethod) -> Self {
        Self {
            client,
            default_method,
        }
    }

    /// Merge a PR with the configured method.
    /// Commit message includes ticket reference for GitHub issue linking.
    pub async fn merge(&self, owner: &str, repo: &str, pr_info: &PrInfo) -> Result<MergeResult> {
        let commit_title = build_merge_commit_title(pr_info);

        info!(
            pr = pr_info.number,
            ticket_id = ?pr_info.ticket_id,
            method = ?self.default_method,
            "Attempting to merge PR"
        );

        let result = self
            .client
            .merge_pull_request(
                owner,
                repo,
                pr_info.number,
                &commit_title,
                self.default_method,
                &pr_info.head_sha,
            )
            .await?;

        if result.merged {
            info!(
                pr = pr_info.number,
                sha = ?result.sha,
                "PR merged successfully"
            );
        } else {
            warn!(
                pr = pr_info.number,
                message = %result.message,
                "Merge failed"
            );
        }

        Ok(result)
    }
}

/// A merge refusal caused by conflicts with the base branch. GitHub reports
/// those as `405 ... Pull Request is not mergeable`.
pub(crate) fn is_merge_conflict_message(msg: &str) -> bool {
    let lower = msg.to_lowercase();
    lower.contains("merge conflict")
        || lower.contains("merge_conflict")
        || (lower.contains("405") && lower.contains("not mergeable"))
}

/// GitHub refused the merge with 405 for a reason other than conflicts, such
/// as branch protection still counting a change request that rework has
/// addressed. Only a reviewer can clear that, so the PR waits for review.
pub(crate) fn is_merge_refused_pending_review(msg: &str) -> bool {
    msg.to_lowercase().contains("405") && !is_merge_conflict_message(msg)
}

/// Build the commit title for a merge.
/// Format: "Merge PR #123: Ticket title (Closes #456)"
///
/// Uses `Closes #N` with the GitHub issue number so GitHub auto-closes
/// the corresponding issue when the PR is merged. The issue number is
/// parsed out of the ticket_id format `T-{issue_number:03}`, so the decoded
/// padding is dropped: `T-009` closes issue `9`, not `009`.
fn build_merge_commit_title(pr_info: &PrInfo) -> String {
    let mut title = format!("Merge PR #{}: {}", pr_info.number, pr_info.title);

    if let Some(ticket_id) = &pr_info.ticket_id {
        match issue_number_from_ticket_id(ticket_id) {
            Some(issue_number) => title.push_str(&format!(" (Closes #{issue_number})")),
            None => title.push_str(&format!(" (Resolves {ticket_id})")),
        }
    }

    title
}

/// The GitHub issue number behind a ticket id of the form `T-{issue_number:03}`.
///
/// The id is zero-padded below 100, so the number is parsed rather than copied:
/// `T-009` names issue `9`, not `009`. Ids that are not `T-` followed by digits
/// (`T-CI-001`, `T-`) have no issue number of their own.
pub(crate) fn issue_number_from_ticket_id(ticket_id: &str) -> Option<u64> {
    ticket_id.strip_prefix("T-")?.parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use pocketflow_core::PrState;

    fn pr_with_ticket(ticket_id: Option<&str>) -> PrInfo {
        PrInfo {
            number: 42,
            head_sha: "abc123".to_string(),
            head_branch: "feature".to_string(),
            base_branch: "main".to_string(),
            ticket_id: ticket_id.map(str::to_string),
            title: "Add new feature".to_string(),
            body: None,
            state: PrState::Open,
            mergeable: None,
        }
    }

    #[test]
    fn test_build_merge_commit_title_with_ticket() {
        let pr_info = PrInfo {
            number: 42,
            head_sha: "abc123".to_string(),
            head_branch: "feature".to_string(),
            base_branch: "main".to_string(),
            ticket_id: Some("T-100".to_string()),
            title: "Add new feature".to_string(),
            body: None,
            state: PrState::Open,
            mergeable: Some(true),
        };

        let title = build_merge_commit_title(&pr_info);
        assert_eq!(title, "Merge PR #42: Add new feature (Closes #100)");
    }

    #[test]
    fn test_build_merge_commit_title_without_ticket() {
        let title = build_merge_commit_title(&pr_with_ticket(None));

        assert_eq!(title, "Merge PR #42: Add new feature");
    }

    /// #691: the ticket id is zero-padded below 100, so the issue reference
    /// must carry the parsed number rather than the padded text.
    #[test]
    fn padded_ticket_ids_close_the_unpadded_issue_number() {
        for (ticket_id, expected) in [
            ("T-009", "Merge PR #42: Add new feature (Closes #9)"),
            ("T-001", "Merge PR #42: Add new feature (Closes #1)"),
            ("T-099", "Merge PR #42: Add new feature (Closes #99)"),
        ] {
            assert_eq!(
                build_merge_commit_title(&pr_with_ticket(Some(ticket_id))),
                expected,
                "{ticket_id}"
            );
        }
    }

    #[test]
    fn unpadded_and_wide_ticket_ids_are_unchanged() {
        for (ticket_id, expected) in [
            ("T-9", "Merge PR #42: Add new feature (Closes #9)"),
            ("T-100", "Merge PR #42: Add new feature (Closes #100)"),
            ("T-1234", "Merge PR #42: Add new feature (Closes #1234)"),
        ] {
            assert_eq!(
                build_merge_commit_title(&pr_with_ticket(Some(ticket_id))),
                expected,
                "{ticket_id}"
            );
        }
    }

    #[test]
    fn non_numeric_ticket_ids_still_resolve() {
        for (ticket_id, expected) in [
            (
                "T-CI-001",
                "Merge PR #42: Add new feature (Resolves T-CI-001)",
            ),
            ("T-", "Merge PR #42: Add new feature (Resolves T-)"),
        ] {
            assert_eq!(
                build_merge_commit_title(&pr_with_ticket(Some(ticket_id))),
                expected,
                "{ticket_id}"
            );
        }
    }

    #[test]
    fn issue_number_is_parsed_not_copied() {
        assert_eq!(issue_number_from_ticket_id("T-009"), Some(9));
        assert_eq!(issue_number_from_ticket_id("T-100"), Some(100));
        assert_eq!(issue_number_from_ticket_id("T-CI-001"), None);
        assert_eq!(issue_number_from_ticket_id("T-"), None);
        assert_eq!(issue_number_from_ticket_id("T- 9"), None);
    }

    #[test]
    fn github_not_mergeable_405_is_a_conflict() {
        let msg = "GitHub rejected merge (405 Method Not Allowed): \
                   {\"message\":\"Pull Request is not mergeable\"}";
        assert!(is_merge_conflict_message(msg));
        assert!(!is_merge_refused_pending_review(msg));
        assert!(is_merge_conflict_message("Merge conflict"));
    }

    #[test]
    fn branch_protection_405_waits_for_review_instead_of_conflict_rework() {
        // #396: rework addressed a change request that GitHub still shows, so
        // branch protection refuses the merge. That is not a conflict.
        for msg in [
            "GitHub rejected merge (405 Method Not Allowed): \
             {\"message\":\"At least 1 approving review is required by reviewers with write access.\"}",
            "GitHub rejected merge (405 Method Not Allowed): \
             {\"message\":\"Changes requested\"}",
        ] {
            assert!(!is_merge_conflict_message(msg), "{msg}");
            assert!(is_merge_refused_pending_review(msg), "{msg}");
        }
    }

    #[test]
    fn other_rejections_are_neither_conflicts_nor_review_waits() {
        let msg =
            "GitHub rejected merge (409 Conflict): {\"message\":\"Head branch was modified\"}";
        assert!(!is_merge_conflict_message(msg));
        assert!(!is_merge_refused_pending_review(msg));
    }
}
