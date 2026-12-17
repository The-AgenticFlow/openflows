//! Unit tests for the backlog gate (`backlog.rs`).

use super::*;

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

fn worker() -> String {
    "forge-1".into()
}

fn item(n: i32, status: SyncStatus, readiness: &str, archived: bool) -> SyncItem {
    SyncItem {
        issue_number: n,
        item_id: Some(format!("item-{n}")),
        status,
        claim_token: (status == SyncStatus::Held).then(|| format!("tok-{n}")),
        readiness: Some(readiness.into()),
        archived,
        rank: Some(n as i64),
    }
}

#[test]
fn issue_numbers_come_from_urls_or_ids_and_skip_synthetic_tickets() {
    assert_eq!(issue_number(&ticket(42, TicketStatus::Open)), Some(42));
    let mut t = ticket(7, TicketStatus::Open);
    t.issue_url = None;
    assert_eq!(issue_number(&t), Some(7));
    t.id = "T-CI-001".into();
    assert_eq!(issue_number(&t), None);
}

#[test]
fn progress_follows_the_ticket_and_github_lifecycle() {
    let p = |s: TicketStatus, pr: Option<u64>, closed: bool| {
        progress_report(&ticket(1, s), None, pr, closed, None)
    };
    assert_eq!(p(TicketStatus::Open, None, false).progress, "claimed");
    assert_eq!(
        p(
            TicketStatus::InProgress {
                worker_id: worker()
            },
            None,
            false
        )
        .progress,
        "in_progress"
    );
    let review = p(
        TicketStatus::InProgress {
            worker_id: worker(),
        },
        Some(9),
        false,
    );
    assert_eq!(
        (review.progress.as_str(), review.pr_number),
        ("in_review", Some(9))
    );
    let completed = TicketStatus::Completed {
        worker_id: worker(),
        outcome: "pr_opened".into(),
    };
    assert_eq!(p(completed.clone(), Some(9), true).progress, "in_review");
    assert_eq!(p(completed, None, true).progress, "closed_upstream");
    let merged = p(
        TicketStatus::Merged {
            worker_id: worker(),
            pr_number: 9,
        },
        None,
        true,
    );
    assert_eq!(
        (merged.progress.as_str(), merged.pr_state.as_deref()),
        ("done", Some("merged"))
    );
    assert_eq!(
        p(
            TicketStatus::AwaitingHuman {
                worker_id: worker(),
                reason: "x".into(),
                attempts: 1,
                kind: None
            },
            None,
            false
        )
        .progress,
        "needs_input"
    );
    assert_eq!(
        p(
            TicketStatus::Exhausted {
                worker_id: worker(),
                attempts: 3
            },
            None,
            false
        )
        .progress,
        "failed"
    );
    // A closed issue with an open PR stays in review until GitHub merges it.
    assert_eq!(p(TicketStatus::Open, Some(3), true).progress, "in_review");
    assert_eq!(
        p(TicketStatus::Open, None, true).progress,
        "closed_upstream"
    );
}

#[test]
fn long_titles_fit_the_byte_limit_and_bad_tokens_are_not_sent() {
    let mut t = ticket(1, TicketStatus::Open);
    t.title = "é".repeat(800); // 1600 bytes
    let title = progress_report(&t, None, None, false, None).title.unwrap();
    assert!(title.len() <= 1024 && title.chars().all(|c| c == 'é'));

    let mut claims = Claims::new();
    claims.insert(
        t.id.clone(),
        HeldClaim {
            item_id: "i".into(),
            issue_number: 1,
            claim_token: "forged".into(),
            rank: 0,
        },
    );
    let req = build_sync(
        &[t],
        &claims,
        &HashMap::new(),
        &HashMap::new(),
        &HashSet::new(),
        &HashMap::new(),
    );
    assert_eq!(req.tickets[0].claim_token, None);
}

#[test]
fn phase_and_role_are_reduced_to_safe_codes() {
    let phase = PhaseInfo {
        phase: Some("Review-Ready".into()),
        role: Some("forge; rm -rf".into()),
    };
    let r = progress_report(
        &ticket(
            1,
            TicketStatus::InProgress {
                worker_id: worker(),
            },
        ),
        Some(&phase),
        None,
        false,
        None,
    );
    assert_eq!(r.phase.as_deref(), Some("review_ready"));
    assert_eq!(r.active_role, None);
}

#[test]
fn sync_lists_claimed_and_unclaimed_tickets_but_not_finished_strangers() {
    let tickets = vec![
        ticket(1, TicketStatus::Open),
        ticket(
            2,
            TicketStatus::InProgress {
                worker_id: worker(),
            },
        ),
        ticket(
            3,
            TicketStatus::Merged {
                worker_id: worker(),
                pr_number: 5,
            },
        ),
        Ticket {
            id: "T-CI-001".into(),
            issue_url: None,
            ..ticket(9, TicketStatus::Open)
        },
    ];
    let mut claims = Claims::new();
    claims.insert(
        "T-002".into(),
        HeldClaim {
            item_id: "i2".into(),
            issue_number: 2,
            claim_token: "8f14e45f-ceea-467a-9575-6d3a8d1e0b0a".into(),
            rank: 0,
        },
    );
    let req = build_sync(
        &tickets,
        &claims,
        &HashMap::new(),
        &HashMap::new(),
        &HashSet::new(),
        &HashMap::new(),
    );
    let ids: Vec<_> = req.tickets.iter().map(|t| t.ticket_id.as_str()).collect();
    assert_eq!(ids, vec!["T-001", "T-002"]);
    assert!(req.complete);
    assert_eq!(
        req.tickets[1].claim_token.as_deref(),
        Some("8f14e45f-ceea-467a-9575-6d3a8d1e0b0a")
    );
    assert!(req.tickets[1].in_flight);
    assert!(!req.tickets[0].in_flight);
}

#[test]
fn only_held_ready_items_become_eligible() {
    let mut tickets = vec![
        ticket(1, TicketStatus::Open),
        ticket(2, TicketStatus::Open),
        ticket(3, TicketStatus::Open),
        ticket(
            4,
            TicketStatus::InProgress {
                worker_id: worker(),
            },
        ),
        ticket(5, TicketStatus::Open),
    ];
    let resp = SyncResponse {
        items: vec![
            item(1, SyncStatus::Held, "ready", false),
            item(2, SyncStatus::Held, "paused", false),
            item(3, SyncStatus::NotInBacklog, "ready", false),
            item(4, SyncStatus::Held, "ready", true),
            item(5, SyncStatus::ClaimLost, "ready", false),
        ],
    };
    let mut claims = Claims::new();
    let applied = apply_sync(&resp, &mut tickets, &mut claims);
    assert_eq!(applied.eligible, HashSet::from(["T-001".to_string()]));
    assert_eq!(
        applied.release,
        vec!["T-002".to_string()],
        "paused at rest is given back"
    );
    assert_eq!(
        applied.dropped,
        vec!["T-003".to_string(), "T-005".to_string()]
    );
    let left: Vec<_> = tickets.iter().map(|t| t.id.as_str()).collect();
    assert_eq!(
        left,
        vec!["T-001", "T-002", "T-004"],
        "removed in-flight work keeps running"
    );
    assert_eq!(
        claims.keys().collect::<Vec<_>>(),
        vec!["T-001", "T-002", "T-004"]
    );
}

#[test]
fn claimed_items_become_open_tickets_and_finished_ones_restart() {
    let mut tickets = vec![ticket(
        4,
        TicketStatus::Merged {
            worker_id: worker(),
            pr_number: 2,
        },
    )];
    tickets[0].attempts = 3;
    let mut claims = Claims::new();
    let claimed = |n: i32| ClaimedItem {
        item_id: format!("i{n}"),
        issue_number: n,
        issue_url: format!("https://github.com/acme/app/issues/{n}"),
        title: "t".into(),
        rank: n as i64 * 10,
        claim_token: format!("tok{n}"),
    };
    materialize(&claimed(4), "Again", "body", &mut tickets, &mut claims);
    materialize(&claimed(6), "New", "body", &mut tickets, &mut claims);
    assert_eq!(tickets[0].status, TicketStatus::Open);
    assert_eq!(tickets[0].attempts, 0);
    assert_eq!(tickets[1].id, "T-006");
    assert_eq!(claims["T-006"].rank, 60);
}

#[test]
fn the_gate_admits_backlog_and_synthetic_ci_tickets_only() {
    let eligible = HashSet::from(["T-001".to_string()]);
    assert!(dispatchable(&ticket(1, TicketStatus::Open), &eligible));
    assert!(!dispatchable(&ticket(2, TicketStatus::Open), &eligible));
    let ci = Ticket {
        id: "T-CI-001".into(),
        issue_url: None,
        ..ticket(9, TicketStatus::Open)
    };
    assert!(dispatchable(&ci, &HashSet::new()));
    // A GitHub issue titled like CI setup still needs the backlog.
    let mut ci_titled = ticket(3, TicketStatus::Open);
    ci_titled.title = "CI setup pipeline".into();
    assert!(!dispatchable(&ci_titled, &eligible));
}

#[test]
fn large_snapshots_split_into_batches_and_only_the_last_is_complete() {
    let tickets: Vec<Ticket> = (1..=1100).map(|n| ticket(n, TicketStatus::Open)).collect();
    let req = build_sync(
        &tickets,
        &Claims::new(),
        &HashMap::new(),
        &HashMap::new(),
        &HashSet::new(),
        &HashMap::new(),
    );
    assert_eq!(req.tickets.len(), 1100);
    let batches = req.into_batches();
    assert_eq!(batches.len(), 3);
    assert!(batches[..2]
        .iter()
        .all(|b| !b.complete && b.earlier.is_empty()));
    assert!(batches[2].complete);
    assert_eq!(batches[2].earlier.len(), 1000);
    assert_eq!(batches[2].tickets.len(), 100);
}

#[test]
fn slots_nexus_recycles_count_as_capacity() {
    use config::{WorkerSlot, WorkerStatus};
    let slot = |status| WorkerSlot {
        id: "forge-1".into(),
        status,
        workspace_id: None,
    };
    let merged = ticket(
        1,
        TicketStatus::Merged {
            worker_id: worker(),
            pr_number: 5,
        },
    );
    let open = ticket(2, TicketStatus::Open);
    let working = |t: &str| WorkerStatus::Working {
        ticket_id: t.into(),
        issue_url: None,
    };
    let tickets = [merged, open];
    assert!(recyclable(&slot(working("T-001")), &tickets));
    assert!(!recyclable(&slot(working("T-002")), &tickets));
    assert!(!recyclable(&slot(WorkerStatus::Idle), &tickets));
}

#[test]
fn a_missing_pr_number_is_left_out_of_the_report() {
    let merged = TicketStatus::Merged {
        worker_id: worker(),
        pr_number: 0,
    };
    let report = progress_report(&ticket(1, merged), None, None, true, None);
    assert_eq!((report.progress.as_str(), report.pr_number), ("done", None));
}

fn pr_body(number: u64, state: &str, merged: bool) -> String {
    json!({
        "number": number, "title": "change", "body": null, "state": state,
        "merged": merged, "mergeable": null,
        "head": {"sha": "head", "ref": "forge-1/T-001"},
        "base": {"ref": "main", "sha": "base"},
    })
    .to_string()
}

/// Track PR #9 while it is open, let it leave the open list as `state`, and
/// return the ticket's status.
async fn settle(status: TicketStatus, state: &str, merged: bool) -> TicketStatus {
    let mut server = mockito::Server::new_async().await;
    server
        .mock("GET", "/repos/acme/app/pulls/9")
        .with_header("content-type", "application/json")
        .with_body(pr_body(9, state, merged))
        .create_async()
        .await;
    let client = github::GithubRestClient::with_api_base("token", server.url());
    let node = NexusNode::new("unused", "unused");
    let store = SharedStore::new_in_memory();
    store.set(KEY_TICKETS, json!(vec![ticket(1, status)])).await;

    let open = [(Some(ticket_id_for(1)), 9)];
    node.settle_tracked_prs(&store, &client, ("acme", "app"), &open)
        .await;
    node.settle_tracked_prs(&store, &client, ("acme", "app"), &[])
        .await;

    let tickets: Vec<Ticket> = store.get_typed(KEY_TICKETS).await.unwrap();
    tickets[0].status.clone()
}

fn in_review() -> TicketStatus {
    TicketStatus::Completed {
        worker_id: worker(),
        outcome: "pr_opened".into(),
    }
}

#[tokio::test]
async fn a_pr_merged_on_github_moves_its_ticket_to_done() {
    let status = settle(in_review(), "closed", true).await;
    assert!(matches!(status, TicketStatus::Merged { pr_number: 9, .. }));
    let report = progress_report(&ticket(1, status), None, None, true, None);
    assert_eq!(report.progress, "done");
}

#[tokio::test]
async fn a_pr_closed_without_merge_leaves_review() {
    let status = settle(in_review(), "closed", false).await;
    assert!(status.is_terminal());
    let report = progress_report(&ticket(1, status), None, None, false, None);
    assert_eq!(report.progress, "failed");
}

#[tokio::test]
async fn a_closed_pr_does_not_stop_an_agent_reworking_it() {
    let working = TicketStatus::InProgress {
        worker_id: worker(),
    };
    assert_eq!(
        settle(working, "closed", false).await,
        TicketStatus::InProgress {
            worker_id: worker()
        }
    );
}

#[tokio::test]
async fn a_pr_that_is_still_open_changes_nothing() {
    assert_eq!(settle(in_review(), "open", false).await, in_review());
}
