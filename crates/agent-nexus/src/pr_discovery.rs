//! Tracking and logging for open PRs discovered on GitHub.

use pocketflow_core::PrInfo;
use serde_json::{json, Value};
use tracing::{info, warn};

/// Record a discovered PR in `pending_prs` when it resolves to a ticket.
///
/// A PR with no ticket is never recorded: `/address_review` is dispatched to
/// `ticket:{id}:chat:forge`, so a null-ticket entry can never be actioned, it only
/// hides the unresolved binding. Returns whether the PR was recorded.
pub(crate) fn track_pr(pending_prs: &mut Vec<Value>, pr: &PrInfo) -> bool {
    let Some(ticket_id) = pr.ticket_id.as_deref().filter(|id| !id.is_empty()) else {
        warn!(
            pr_number = pr.number,
            head_branch = %pr.head_branch,
            title = %pr.title,
            "Open PR has no resolvable ticket; leaving it untracked until one is bound"
        );
        return false;
    };

    info!(
        pr_number = pr.number,
        ticket_id,
        title = %pr.title,
        "Discovered untracked open PR on GitHub — adding to pending_prs"
    );

    pending_prs.push(json!({
        "number": pr.number,
        "ticket_id": ticket_id,
        "head_sha": pr.head_sha,
        "head_branch": pr.head_branch,
        "base_branch": pr.base_branch,
        "title": pr.title,
        "mergeable": pr.mergeable,
        "has_conflicts": pr.has_conflicts(),
    }));
    true
}

#[cfg(test)]
mod tests {
    use super::track_pr;
    use pocketflow_core::{PrInfo, PrState};

    fn pr(ticket_id: Option<&str>) -> PrInfo {
        PrInfo {
            number: 6,
            head_sha: "9d748df".to_string(),
            head_branch: "forge/T-CI-001".to_string(),
            base_branch: "master".to_string(),
            ticket_id: ticket_id.map(str::to_string),
            title: "ci: add workflow".to_string(),
            body: None,
            state: PrState::Open,
            mergeable: Some(true),
        }
    }

    #[test]
    fn an_unresolved_pr_is_never_recorded() {
        let mut pending = Vec::new();
        assert!(!track_pr(&mut pending, &pr(None)));
        assert!(!track_pr(&mut pending, &pr(Some(""))));
        assert!(pending.is_empty());
    }

    #[test]
    fn a_resolved_pr_is_recorded_with_its_ticket() {
        let mut pending = Vec::new();
        assert!(track_pr(&mut pending, &pr(Some("T-CI-001"))));
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0]["ticket_id"], "T-CI-001");
        assert_eq!(pending[0]["number"], 6);
    }
}
