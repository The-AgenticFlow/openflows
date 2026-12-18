//! Settling pull requests that left the open list without VESSEL seeing them.
//!
//! A person can merge or close a PR on GitHub between two controller passes.
//! `sync_open_prs` then drops it from `pending_prs` before VESSEL ever looks, so
//! the ticket would stay `Completed(pr_opened)` and the board card would show
//! In review (or Closed upstream) forever instead of Done.
//!
//! Each pass records every PR seen open per ticket in [`KEY_BACKLOG_OPEN_PRS`]
//! (all of them, so a second open PR cannot hide the first one's outcome). A
//! recorded PR that is no longer open is looked up on GitHub:
//!
//! - merged: the lifecycle is moved to Done with GitHub's merge commit as
//!   evidence (as VESSEL does), then the ticket becomes `Merged`;
//! - closed without merging while the ticket waits on review and no other PR of
//!   it is open: the ticket becomes `Failed`, which the board shows as closed and
//!   a person can requeue. A ticket an agent is reworking is left alone, since
//!   it may open a replacement PR;
//! - still open, or the lookup or the lifecycle write failed: nothing changes.
//!   The PR is returned as *unsettled* so the backlog report keeps the card In
//!   review. Otherwise a closed issue would report `closed_upstream`, release
//!   the claim, and the later merge could never be delivered.

use crate::NexusNode;
use config::{Ticket, TicketStatus, KEY_PENDING_PRS, KEY_TICKETS};
use pocketflow_core::{PrState, SharedStore};
use serde_json::json;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use tracing::{info, warn};

/// Every PR seen open per ticket: ticket id -> PR numbers not yet settled.
pub const KEY_BACKLOG_OPEN_PRS: &str = "backlog_open_prs";

type Tracked = BTreeMap<String, BTreeSet<u64>>;

impl NexusNode {
    /// Build a GitHub client and settle. When GitHub cannot be reached every
    /// tracked PR is reported unsettled, so no terminal state is reported early.
    pub(crate) async fn settle_for_gate(
        &self,
        store: &SharedStore,
        (owner, repo): (&str, &str),
        tickets: &mut [Ticket],
    ) -> HashMap<String, u64> {
        match self.github_api_token().await {
            Ok(token) => {
                let client = github::GithubRestClient::new(&token);
                self.settle_tracked_prs(store, &client, (owner, repo), tickets)
                    .await
            }
            Err(error) => {
                warn!(%error, "No GitHub token; PR outcomes are settled next pass");
                let tracked: Tracked = store
                    .get_typed(KEY_BACKLOG_OPEN_PRS)
                    .await
                    .unwrap_or_default();
                first_numbers(&tracked)
            }
        }
    }

    /// Settle tracked PRs against `tickets` (persisted when changed) and return
    /// the ticket id -> PR number pairs whose outcome is still unknown.
    pub(crate) async fn settle_tracked_prs(
        &self,
        store: &SharedStore,
        client: &github::GithubRestClient,
        (owner, repo): (&str, &str),
        tickets: &mut [Ticket],
    ) -> HashMap<String, u64> {
        let open = pending_prs(store).await;
        let mut tracked: Tracked = store
            .get_typed(KEY_BACKLOG_OPEN_PRS)
            .await
            .unwrap_or_default();
        let before = tracked.clone();
        add_open(&mut tracked, &open);

        let mut changed = false;
        for (ticket_id, numbers) in tracked.clone() {
            let Some(ticket) = tickets
                .iter_mut()
                .find(|t| t.id == ticket_id && !t.status.is_terminal())
            else {
                tracked.remove(&ticket_id);
                continue;
            };
            let still_open = |n: &u64| open.iter().any(|(t, o)| *t == ticket_id && o == n);
            let other_open = numbers.iter().any(still_open);
            let mut closed_unmerged = false;
            for number in numbers.iter().filter(|n| !still_open(n)) {
                match self
                    .pr_outcome(store, client, (owner, repo), &ticket_id, *number)
                    .await
                {
                    Outcome::Merged => {
                        info!(%ticket_id, pr_number = number, "PR was merged on GitHub");
                        ticket.status = TicketStatus::Merged {
                            worker_id: "nexus-reconciliation".into(),
                            pr_number: *number,
                        };
                        tracked.remove(&ticket_id);
                        changed = true;
                        break;
                    }
                    Outcome::Closed => {
                        closed_unmerged = true;
                        if let Some(set) = tracked.get_mut(&ticket_id) {
                            set.remove(number);
                        }
                    }
                    Outcome::Unknown => {}
                }
            }
            if ticket.status.is_terminal() {
                continue;
            }
            // Only while the ticket waits on review: an agent reworking it
            // may still open a replacement PR.
            let unresolved = tracked.get(&ticket_id).is_some_and(|s| !s.is_empty());
            if closed_unmerged
                && !other_open
                && !unresolved
                && matches!(&ticket.status, TicketStatus::Completed { .. })
            {
                info!(%ticket_id, "PR was closed without merging");
                ticket.status = TicketStatus::Failed {
                    worker_id: "nexus-reconciliation".into(),
                    reason: "its pull request was closed without merging".into(),
                    attempts: Ticket::MAX_ATTEMPTS,
                };
                changed = true;
            }
            if !unresolved {
                tracked.remove(&ticket_id);
            }
        }
        // Tickets first: if the pass dies in between, the PR is checked again.
        if changed {
            store.set(KEY_TICKETS, json!(tickets)).await;
        }
        if tracked != before {
            store.set(KEY_BACKLOG_OPEN_PRS, json!(tracked)).await;
        }
        // Unsettled = recorded, not open now, and not resolved above.
        let pending: Tracked = tracked
            .into_iter()
            .map(|(t, ns)| {
                let gone = ns
                    .into_iter()
                    .filter(|n| {
                        !open.iter().any(|(other_ticket, other_number)| {
                            *other_ticket == t && other_number == n
                        })
                    })
                    .collect();
                (t, gone)
            })
            .filter(|(_, ns): &(String, BTreeSet<u64>)| !ns.is_empty())
            .collect();
        first_numbers(&pending)
    }

    /// Record the PRs FORGE has published so far. This runs at the start of a
    /// pass, before `sync_open_prs` prunes merged PRs from `pending_prs`: a PR
    /// merged before the gate first sees it must still be checked later.
    pub(crate) async fn track_open_prs(&self, store: &SharedStore) {
        let mut tracked: Tracked = store
            .get_typed(KEY_BACKLOG_OPEN_PRS)
            .await
            .unwrap_or_default();
        let before = tracked.clone();
        add_open(&mut tracked, &pending_prs(store).await);
        if tracked != before {
            store.set(KEY_BACKLOG_OPEN_PRS, json!(tracked)).await;
        }
    }

    /// What became of one PR that left the open list. A merge is recorded in the
    /// ticket's lifecycle first; if that fails the outcome stays unknown.
    async fn pr_outcome(
        &self,
        store: &SharedStore,
        client: &github::GithubRestClient,
        (owner, repo): (&str, &str),
        ticket_id: &str,
        number: u64,
    ) -> Outcome {
        let pr = match client.get_pull_request(owner, repo, number).await {
            Ok(pr) => pr,
            Err(error) => {
                warn!(%error, pr_number = number, "Could not check PR outcome");
                return Outcome::Unknown;
            }
        };
        match pr.state {
            PrState::Closed => Outcome::Closed,
            PrState::Merged => {
                match record_merge(store, client, (owner, repo), ticket_id, number).await {
                    Ok(()) => Outcome::Merged,
                    Err(error) => {
                        warn!(%error, pr_number = number, "Could not record the merge");
                        Outcome::Unknown
                    }
                }
            }
            _ => Outcome::Unknown,
        }
    }
}

enum Outcome {
    Merged,
    Closed,
    Unknown,
}

/// Move the lifecycle to Done with GitHub's merge commit as evidence, as
/// VESSEL does for a merge it did not make itself.
async fn record_merge(
    store: &SharedStore,
    client: &github::GithubRestClient,
    (owner, repo): (&str, &str),
    ticket_id: &str,
    number: u64,
) -> anyhow::Result<()> {
    let Some(sha) = client.confirmed_merge_sha(owner, repo, number).await? else {
        anyhow::bail!("GitHub no longer reports PR #{number} as merged");
    };
    let state = store.lifecycle(ticket_id).await?;
    if state.phase != config::lifecycle::Phase::Done {
        let event = config::lifecycle::Event::ReconcileMerged { number, sha };
        store
            .transition(ticket_id, state.version, "nexus", event)
            .await?;
    }
    Ok(())
}

/// The (ticket id, PR number) pairs currently in `pending_prs`.
async fn pending_prs(store: &SharedStore) -> Vec<(String, u64)> {
    store
        .get_typed::<Vec<serde_json::Value>>(KEY_PENDING_PRS)
        .await
        .unwrap_or_default()
        .iter()
        .filter_map(|p| {
            Some((
                p.get("ticket_id")?.as_str()?.to_string(),
                p.get("number")?.as_u64()?,
            ))
        })
        .collect()
}

fn add_open(tracked: &mut Tracked, open: &[(String, u64)]) {
    for (ticket_id, number) in open {
        tracked
            .entry(ticket_id.clone())
            .or_default()
            .insert(*number);
    }
}

fn first_numbers(tracked: &Tracked) -> HashMap<String, u64> {
    tracked
        .iter()
        .filter_map(|(t, ns)| Some((t.clone(), *ns.iter().next()?)))
        .collect()
}

#[cfg(test)]
#[path = "backlog_settle_tests.rs"]
mod tests;
