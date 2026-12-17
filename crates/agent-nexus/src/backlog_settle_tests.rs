//! Unit tests for settling PRs that left the open list (`backlog_settle.rs`).

use super::*;
use crate::backlog::{progress_report, ticket_id_for};

const SHA: &str = "0123456789abcdef0123456789abcdef01234567";

fn ticket(n: u64, status: TicketStatus) -> Ticket {
    Ticket {
        id: ticket_id_for(n),
        title: format!("Issue {n}"),
        body: String::new(),
        priority: 0,
        branch: None,
        status,
        issue_url: Some(format!("https://github.com/acme/app/issues/{n}")),
        attempts: 0,
    }
}

fn in_review() -> TicketStatus {
    TicketStatus::Completed {
        worker_id: "forge-1".into(),
        outcome: "pr_opened".into(),
    }
}

fn pr_body(number: u64, state: &str, merged: bool) -> String {
    json!({
        "number": number, "title": "change", "body": null, "state": state,
        "merged": merged, "merge_commit_sha": merged.then_some(SHA),
        "mergeable": null,
        "head": {"sha": "head", "ref": "forge-1/T-001"},
        "base": {"ref": "main", "sha": "base"},
    })
    .to_string()
}

/// A tenant with one ticket in `status`, a lifecycle record for it, and a mock
/// GitHub that answers for each `(number, state, merged)`.
struct Harness {
    server: mockito::ServerGuard,
    store: SharedStore,
    node: NexusNode,
    tickets: Vec<Ticket>,
}

impl Harness {
    async fn new(status: TicketStatus, prs: &[(u64, &str, bool)]) -> Self {
        let mut server = mockito::Server::new_async().await;
        for (number, state, merged) in prs {
            server
                .mock("GET", format!("/repos/acme/app/pulls/{number}").as_str())
                .with_header("content-type", "application/json")
                .with_body(pr_body(*number, state, *merged))
                .create_async()
                .await;
        }
        let store = SharedStore::new_in_memory();
        let tickets = vec![ticket(1, status)];
        store.set(KEY_TICKETS, json!(tickets)).await;
        Self {
            server,
            store,
            node: NexusNode::new("unused", "unused"),
            tickets,
        }
    }

    async fn open(&self, numbers: &[u64]) {
        let prs: Vec<_> = numbers
            .iter()
            .map(|n| json!({"number": n, "ticket_id": ticket_id_for(1)}))
            .collect();
        self.store.set(KEY_PENDING_PRS, json!(prs)).await;
    }

    /// One controller pass; returns the PRs still unsettled.
    async fn pass(&mut self) -> HashMap<String, u64> {
        let client = github::GithubRestClient::with_api_base("token", self.server.url());
        self.node
            .settle_tracked_prs(&self.store, &client, ("acme", "app"), &mut self.tickets)
            .await
    }

    fn status(&self) -> TicketStatus {
        self.tickets[0].status.clone()
    }
}

/// Track the PRs while open, then let `still_open` stay open and the rest go.
async fn settle(status: TicketStatus, prs: &[(u64, &str, bool)], still_open: &[u64]) -> Harness {
    let mut h = Harness::new(status, prs).await;
    let all: Vec<u64> = prs.iter().map(|p| p.0).collect();
    h.open(&all).await;
    h.pass().await;
    h.open(still_open).await;
    h.pass().await;
    h
}

#[tokio::test]
async fn a_pr_merged_on_github_moves_its_ticket_to_done() {
    let h = settle(in_review(), &[(9, "closed", true)], &[]).await;
    assert!(matches!(
        h.status(),
        TicketStatus::Merged { pr_number: 9, .. }
    ));
    let report = progress_report(&h.tickets[0], None, None, true, None);
    assert_eq!(report.progress, "done");
}

#[tokio::test]
async fn a_merge_is_recorded_in_the_lifecycle() {
    // The submit-approval reconciler reads the lifecycle, so it must not keep
    // asking a person to approve work that is already merged.
    let mut h = Harness::new(in_review(), &[(9, "closed", true)]).await;
    h.open(&[9]).await;
    h.pass().await;
    h.open(&[]).await;
    h.pass().await;
    let state = h.store.lifecycle(&ticket_id_for(1)).await.unwrap();
    assert_eq!(state.phase, config::lifecycle::Phase::Done);
    assert_eq!(state.pr_number, Some(9));
    assert_eq!(state.merge_sha.as_deref(), Some(SHA));
}

#[tokio::test]
async fn a_pr_closed_without_merge_leaves_review() {
    let h = settle(in_review(), &[(9, "closed", false)], &[]).await;
    assert!(h.status().is_terminal());
    let report = progress_report(&h.tickets[0], None, None, false, None);
    assert_eq!(report.progress, "failed");
}

#[tokio::test]
async fn a_closed_pr_does_not_stop_an_agent_reworking_it() {
    let working = TicketStatus::InProgress {
        worker_id: "forge-1".into(),
    };
    let h = settle(working.clone(), &[(9, "closed", false)], &[]).await;
    assert_eq!(h.status(), working);
}

#[tokio::test]
async fn a_pr_that_is_still_open_changes_nothing() {
    let h = settle(in_review(), &[(9, "open", false)], &[9]).await;
    assert_eq!(h.status(), in_review());
}

#[tokio::test]
async fn a_second_open_pr_does_not_hide_the_first_ones_merge() {
    let h = settle(
        in_review(),
        &[(9, "closed", true), (10, "open", false)],
        &[10],
    )
    .await;
    assert!(matches!(
        h.status(),
        TicketStatus::Merged { pr_number: 9, .. }
    ));
}

#[tokio::test]
async fn closing_one_pr_does_not_fail_a_ticket_with_another_open() {
    let h = settle(
        in_review(),
        &[(9, "closed", false), (10, "open", false)],
        &[10],
    )
    .await;
    assert_eq!(h.status(), in_review());
}

#[tokio::test]
async fn a_failed_lookup_keeps_the_card_in_review_until_it_succeeds() {
    // GitHub fails first (no mock for PR 9), so the outcome is unknown.
    let mut h = Harness::new(in_review(), &[]).await;
    h.open(&[9]).await;
    h.pass().await;
    h.open(&[]).await;
    let unsettled = h.pass().await;
    assert_eq!(unsettled.get(&ticket_id_for(1)), Some(&9));
    assert_eq!(h.status(), in_review());
    // The issue is closed and the PR is unsettled: the report must stay In
    // review rather than release the claim as closed upstream.
    let report = progress_report(&h.tickets[0], None, Some(9), true, None);
    assert_eq!(report.progress, "in_review");

    // GitHub recovers: the merge is settled and delivered as done.
    h.server
        .mock("GET", "/repos/acme/app/pulls/9")
        .with_header("content-type", "application/json")
        .with_body(pr_body(9, "closed", true))
        .create_async()
        .await;
    let unsettled = h.pass().await;
    assert!(unsettled.is_empty());
    assert!(matches!(
        h.status(),
        TicketStatus::Merged { pr_number: 9, .. }
    ));
}

#[tokio::test]
async fn a_pr_merged_before_the_gate_first_sees_it_still_reaches_done() {
    // FORGE publishes PR 9; the next pass records it at its start, then
    // `sync_open_prs` prunes the already merged PR before the gate runs.
    let mut h = Harness::new(in_review(), &[(9, "closed", true)]).await;
    h.open(&[9]).await;
    h.node.track_open_prs(&h.store).await;
    h.open(&[]).await;
    let unsettled = h.pass().await;
    assert!(unsettled.is_empty());
    assert!(matches!(
        h.status(),
        TicketStatus::Merged { pr_number: 9, .. }
    ));
}
