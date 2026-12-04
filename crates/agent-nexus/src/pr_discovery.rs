//! Logging for open PRs discovered on GitHub.

use pocketflow_core::PrInfo;
use tracing::{info, warn};

/// Log a newly tracked PR. A PR with no ticket cannot be dispatched, because the
/// `/address_review` target is `ticket:{id}:chat:forge`, so say that loudly.
pub(crate) fn log_tracked_pr(pr: &PrInfo) {
    match pr.ticket_id.as_deref() {
        Some(id) if !id.is_empty() => info!(
            pr_number = pr.number,
            ticket_id = id,
            title = %pr.title,
            "Discovered untracked open PR on GitHub — adding to pending_prs"
        ),
        _ => warn!(
            pr_number = pr.number,
            head_branch = %pr.head_branch,
            title = %pr.title,
            "Tracked an open PR with no resolvable ticket; VESSEL cannot dispatch a review fix to FORGE until a ticket is bound"
        ),
    }
}
