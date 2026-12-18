//! Connected request → email → response → decision → agent journey over the
//! real Manager router, the lifecycle reducer, and the mail worker.

mod common;

use axum::body::Body;
use axum::http::{Method, Request, StatusCode};
use common::intervention::{
    approve, at_external_blocker, at_submit_gate, rework_to_new_gate, step, Journey,
};
use common::TestDb;
use config::lifecycle::{Event, Lifecycle, Phase};
use tower::ServiceExt;
use uuid::Uuid;

const TICKET: &str = "T-663";
const BLOCKER: &str = "T-663-b";

fn gate_artifact(lifecycle: &Lifecycle) -> String {
    format!(
        "{}/{}/{}/{}",
        lifecycle.revision,
        lifecycle.review_round,
        lifecycle.head.as_deref().unwrap(),
        lifecycle.pr_number.unwrap()
    )
}

async fn pending_request(journey: &Journey, ticket: &str, kind: &str) -> Uuid {
    journey
        .requests(ticket)
        .await
        .into_iter()
        .find(|request| request.status == "pending" && request.action_kind == kind)
        .expect("one pending request")
        .id
}

/// What an operator can see about a ticket: request IDs, lifecycle version,
/// delivery attempts, and outcomes. It is safe to attach to a test report.
async fn evidence(journey: &Journey, ticket: &str) -> serde_json::Value {
    let requests = journey.requests(ticket).await;
    let deliveries = journey.deliveries(ticket).await;
    let lifecycle = journey.lifecycle_for(ticket).await;
    let mut handoffs = Vec::new();
    for request in &requests {
        handoffs.push(
            journey
                .handoff(request.id)
                .await
                .map(|row| (row.status, row.attempts)),
        );
    }
    serde_json::json!({
        "ticket": ticket,
        "lifecycle": {"version": lifecycle.version, "phase": lifecycle.phase.as_str()},
        "requests": requests
            .iter()
            .map(|r| (r.id.to_string(), &r.action_kind, &r.status))
            .collect::<Vec<_>>(),
        "deliveries": deliveries
            .iter()
            .map(|d| (d.id.to_string(), &d.kind, &d.status, d.attempts, &d.error_code))
            .collect::<Vec<_>>(),
        "handoffs": handoffs,
    })
}

/// The decision endpoint as the Console action page calls it: a browser
/// session cookie, with or without the session-bound CSRF token.
async fn console_submit(
    journey: &Journey,
    path: &str,
    cookie: &str,
    csrf: Option<&str>,
) -> StatusCode {
    let mut request = Request::builder()
        .method(Method::POST)
        .uri(format!("{path}/decisions"))
        .header("cookie", cookie)
        .header("content-type", "application/json");
    if let Some(csrf) = csrf {
        request = request.header("x-csrf-token", csrf);
    }
    journey
        .router
        .clone()
        .oneshot(
            request
                .body(Body::from(
                    r#"{"action":"reject","rationale":"Tests fail on empty input"}"#,
                ))
                .unwrap(),
        )
        .await
        .unwrap()
        .status()
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL"]
async fn happy_path_accepts_one_decision_and_resumes_the_agent_from_current_state() {
    let db = TestDb::new().await.unwrap();
    db.migrate().await.unwrap();
    let journey = Journey::new(&db, "journey-happy", 66301).await;
    let owner = format!("Bearer {}", journey.owner_token);
    let lifecycle = at_submit_gate();
    assert!(
        !lifecycle.merge_ready("abc"),
        "the human submit gate is closed"
    );
    journey.set_lifecycle_for(TICKET, &lifecycle).await;

    // Nexus observes the committed state. Concurrent duplicate observations
    // (retries, overlapping passes) produce one request and one delivery.
    let observations = (0..5).map(|_| journey.observe(TICKET));
    for (status, body) in futures::future::join_all(observations).await {
        assert_eq!((status, body.as_str()), (StatusCode::OK, Some("ok")));
    }
    let request = pending_request(&journey, TICKET, "submit_approval").await;
    let requests = journey.requests(TICKET).await;
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].artifact_key, gate_artifact(&lifecycle));
    let deliveries = journey.deliveries(TICKET).await;
    assert_eq!(deliveries.len(), 1);
    assert_eq!(deliveries[0].status, "pending");
    let created: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM audit_events WHERE resource_id=$1 AND action='human_action.created'",
    )
    .bind(request)
    .fetch_one(&journey.pool)
    .await
    .unwrap();
    assert_eq!(created, 1);
    assert_eq!(
        journey.lifecycle_for(TICKET).await.version,
        lifecycle.version
    );

    // The mail worker delivers once, to the provider-verified address.
    journey.deliver_all_mail().await;
    let deliveries = journey.deliveries(TICKET).await;
    assert_eq!(
        (deliveries[0].status.as_str(), deliveries[0].attempts),
        ("delivered", 1)
    );
    assert_eq!(
        deliveries[0].provider_message_id.as_deref(),
        Some(format!("<{}@openflows>", deliveries[0].id).as_str())
    );
    assert_eq!(journey.capture.attempts(), 1);
    let link = format!(
        "{}/o/journey-happy/actions/{}",
        common::intervention::PUBLIC_URL,
        request
    );
    let [email] = <[String; 1]>::try_from(journey.capture.captured()).unwrap();
    assert!(email.contains("To: journey-happy@example.test\r\n"));
    assert!(email.contains("Subject: OpenFlows: Your action is needed — T-663\r\n"));
    assert!(email.contains(&format!("Message-ID: <{}@openflows>", deliveries[0].id)));
    assert!(email.contains(&link));
    assert!(email.contains("The email link does not approve the request"));
    // The link is a plain address: no credential travels in email.
    let url = url::Url::parse(&link).unwrap();
    assert!(url.query().is_none() && url.fragment().is_none() && url.username().is_empty());

    // Console authentication. The action page's data endpoint rejects
    // anonymous callers and shows the pending request to an admin.
    let path = journey.action_path(request);
    assert_eq!(
        journey.call(Method::GET, &path, None, None).await.0,
        StatusCode::UNAUTHORIZED
    );
    let (status, page) = journey.call(Method::GET, &path, Some(&owner), None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        (page["status"].as_str(), page["handoff_status"].as_str()),
        (Some("pending"), None)
    );
    // A browser session is a signed-in human, but a mutation without its
    // CSRF token is refused and leaves the request pending.
    let (cookie, csrf) = journey.browser(journey.owner).await;
    assert_eq!(
        console_submit(&journey, &path, &cookie, None).await,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(journey.requests(TICKET).await[0].status, "pending");

    // The human rejects with a rationale through the browser session. The
    // response is durable advice; it is not a GitHub review or a transition.
    assert_eq!(
        console_submit(&journey, &path, &cookie, Some(&csrf)).await,
        StatusCode::OK
    );
    let requests = journey.requests(TICKET).await;
    assert_eq!(requests[0].status, "resolved");
    let decision = requests[0].decision_id.unwrap();
    let decisions: i64 =
        sqlx::query_scalar("SELECT count(*) FROM human_action_decisions WHERE request_id=$1")
            .bind(request)
            .fetch_one(&journey.pool)
            .await
            .unwrap();
    assert_eq!(decisions, 1, "exactly one accepted decision");
    assert_eq!(
        journey.lifecycle_for(TICKET).await.version,
        lifecycle.version
    );
    let handoff = journey.handoff(request).await.unwrap();
    assert_eq!(
        (
            handoff.role.as_str(),
            handoff.action.as_str(),
            handoff.status.as_str()
        ),
        ("nexus", "reject", "pending")
    );
    assert_eq!(handoff.guidance, "Tests fail on empty input");

    // A replayed response is the same decision; a different one is stale.
    let replay = journey
        .decide(&owner, request, "reject", "Tests fail on empty input")
        .await;
    assert_eq!(replay.1["decision_id"], decision.to_string());
    let conflicting = journey.decide(&owner, request, "approve", "").await;
    assert_eq!(
        (conflicting.0, conflicting.1["error"]["code"].as_str()),
        (StatusCode::CONFLICT, Some("ACTION_STALE"))
    );
    let decisions: i64 =
        sqlx::query_scalar("SELECT count(*) FROM human_action_decisions WHERE request_id=$1")
            .bind(request)
            .fetch_one(&journey.pool)
            .await
            .unwrap();
    assert_eq!(decisions, 1);

    // Manager's handoff worker does not deliver a Nexus-owned decision; it
    // leaves it for Nexus to read.
    assert!(
        openflows_manager::human_handoffs::deliver_one(&journey.state)
            .await
            .unwrap()
    );
    assert_eq!(journey.handoff(request).await.unwrap().status, "pending");

    // Nexus wakes, reads the advice, and applies the rejection through the
    // authoritative reducer from the current state.
    let (status, advice) = journey.nexus_decisions(TICKET).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(advice.len(), 1);
    assert_eq!(advice[0]["id"], decision.to_string());
    assert_eq!(advice[0]["action"], "reject");
    assert_eq!(advice[0]["managed_handoff"], true);
    assert_eq!(advice[0]["artifact_key"], gate_artifact(&lifecycle));
    let resumed = journey
        .nexus_apply_rejection(TICKET, request)
        .await
        .unwrap();
    assert_eq!(
        resumed.phase,
        Phase::Building,
        "a rejection returns the work to FORGE"
    );
    assert_eq!(
        resumed.feedback.as_deref(),
        Some("Tests fail on empty input")
    );
    assert!(resumed.pr_human.is_none() && resumed.pr_decision.is_none());
    assert!(!resumed.merge_ready("abc"));
    assert_eq!(resumed.history.last().unwrap().actor, "human");
    assert_eq!(
        journey.nexus_acknowledge(TICKET, &[decision]).await,
        StatusCode::OK
    );
    assert_eq!(journey.handoff(request).await.unwrap().status, "delivered");

    // The request is resolved. A stale email link cannot answer it again.
    let stale = journey.decide(&owner, request, "approve", "").await;
    assert_eq!(stale.1["error"]["code"], "ACTION_STALE");

    // FORGE reworks and reaches a new gate at a new head and PR. Nexus's next
    // pass opens a new request with a new identity and a new email.
    let gate = rework_to_new_gate(&journey, TICKET).await;
    assert_eq!(journey.observe(TICKET).await.1, "ok");
    let second = pending_request(&journey, TICKET, "submit_approval").await;
    assert_ne!(second, request);
    journey.deliver_all_mail().await;
    let requests = journey.requests(TICKET).await;
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[1].artifact_key, gate_artifact(&gate));
    assert_eq!(requests[0].status, "resolved");
    let emails = journey.capture.captured();
    assert_eq!(
        journey.capture.attempts(),
        2,
        "{}",
        journey.capture.captured().len()
    );
    assert!(emails[1].contains(&format!("/o/journey-happy/actions/{}", second)));
    assert!(!emails[1].contains(&request.to_string()));
    let old_page = journey.call(Method::GET, &path, Some(&owner), None).await.1;
    assert_eq!(
        (
            old_page["status"].as_str(),
            old_page["handoff_status"].as_str()
        ),
        (Some("resolved"), Some("delivered"))
    );

    // Approval is consumed by Nexus without manufacturing a review or a merge.
    let approved = journey.decide(&owner, second, "approve", "").await;
    assert_eq!(approved.0, StatusCode::OK);
    let approval = Uuid::parse_str(approved.1["decision_id"].as_str().unwrap()).unwrap();
    assert_eq!(journey.handoff(second).await.unwrap().role, "nexus");
    let (_, advice) = journey.nexus_decisions(TICKET).await;
    assert_eq!(advice[0]["action"], "approve");
    assert_eq!(
        journey.nexus_acknowledge(TICKET, &[approval]).await,
        StatusCode::OK
    );
    let unchanged = journey.lifecycle_for(TICKET).await;
    assert_eq!(unchanged.version, gate.version);
    assert!(unchanged.pr_human.is_none());
    assert!(!unchanged.merge_ready("def"));
    assert!(
        unchanged
            .apply(
                "vessel",
                Event::Merged {
                    number: 43,
                    head: "def".into(),
                    sha: "sha".into()
                },
                1
            )
            .is_err(),
        "merge still requires its own evidence"
    );

    // Evidence identifies requests, versions, attempts, and outcomes only.
    let report = evidence(&journey, TICKET).await;
    assert_eq!(report["lifecycle"]["version"], gate.version);
    assert_eq!(report["requests"][0][2], "resolved");
    assert_eq!(report["requests"][1][2], "resolved");
    assert_eq!(
        report["handoffs"],
        serde_json::json!([["delivered", 0], ["delivered", 0]])
    );
    assert_eq!(report["deliveries"][0][3], 1);
    let text = report.to_string();
    for secret in [
        &journey.owner_token,
        &journey.nexus_bearer,
        &journey.forge_bearer,
    ] {
        assert!(!secret.is_empty() && !text.contains(secret));
    }
}

#[derive(Debug)]
struct ModeReport {
    mode: String,
    /// (ticket, action kind, artifact key, status)
    requests: Vec<(String, String, String, String)>,
    /// (kind, status, error code)
    deliveries: Vec<(String, String, String)>,
    gate_lifecycle: serde_json::Value,
    final_lifecycle: serde_json::Value,
}

/// Commit a state, let Nexus observe it, and let the mail worker deliver.
async fn commit(journey: &Journey, ticket: &str, lifecycle: &Lifecycle) {
    journey.set_lifecycle_for(ticket, lifecycle).await;
    assert_eq!(journey.observe(ticket).await.1, "ok");
    journey.deliver_all_mail().await;
}

async fn set_mode(journey: &Journey, mode: &str) -> StatusCode {
    journey
        .call(
            Method::PATCH,
            &format!(
                "/api/v1/organizations/{}/tenants/{}/notifications",
                journey.org, journey.tenant
            ),
            Some(&format!("Bearer {}", journey.owner_token)),
            Some(serde_json::json!({"mode": mode})),
        )
        .await
        .0
}

/// Runs both tickets to completion in `mode`, with Nexus observing every
/// committed state and the mail worker delivering after each observation.
async fn walk(mode: &str, github_id: i64) -> ModeReport {
    let db = TestDb::new().await.unwrap();
    db.migrate().await.unwrap();
    let journey = Journey::new(&db, &format!("journey-{mode}"), github_id).await;
    assert_eq!(set_mode(&journey, mode).await, StatusCode::OK);
    // A workspace runtime credential is not a human session and cannot
    // change the mode.
    let runtime = format!("Bearer {}", journey.forge_bearer);
    let path = format!(
        "/api/v1/organizations/{}/tenants/{}/notifications",
        journey.org, journey.tenant
    );
    assert_eq!(
        journey
            .call(
                Method::PATCH,
                &path,
                Some(&runtime),
                Some(serde_json::json!({"mode":"autopilot"}))
            )
            .await
            .0,
        StatusCode::UNAUTHORIZED
    );

    // Every prefix of the real flow to the submit gate: plan, plan review,
    // build, testing, PR publication, and the submit review.
    let mut lifecycle = Lifecycle::default();
    // (actor, phase to approve, event)
    let steps = [
        (
            "forge",
            None,
            Some(Event::Plan {
                content: "# Plan".into(),
            }),
        ),
        (
            "forge",
            None,
            Some(Event::Move {
                phase: Phase::PlanReady,
                head: None,
            }),
        ),
        ("sentinel", Some(Phase::PlanReady), None),
        (
            "forge",
            None,
            Some(Event::Move {
                phase: Phase::Testing,
                head: Some("abc".into()),
            }),
        ),
        (
            "sentinel",
            None,
            Some(Event::Verified {
                head: "abc".into(),
                task: "task-1".into(),
            }),
        ),
        ("sentinel", Some(Phase::Testing), None),
        ("forge", None, Some(Event::Pr { number: 42 })),
        ("sentinel", Some(Phase::Submit), None),
    ];
    for (actor, approve_at, event) in steps {
        match (approve_at, event) {
            (Some(phase), _) => approve(&mut lifecycle, actor, phase),
            (_, Some(event)) => step(&mut lifecycle, actor, event),
            _ => unreachable!(),
        }
        commit(&journey, TICKET, &lifecycle).await;
    }
    let gate = lifecycle.clone();
    // The blocked ticket is also observed at each committed state.
    let mut blocked = Lifecycle::default();
    for (actor, event) in [
        (
            "forge",
            Event::Plan {
                content: "# Plan".into(),
            },
        ),
        (
            "forge",
            Event::Move {
                phase: Phase::PlanReady,
                head: None,
            },
        ),
    ] {
        step(&mut blocked, actor, event);
        commit(&journey, BLOCKER, &blocked).await;
    }
    approve(&mut blocked, "sentinel", Phase::PlanReady);
    commit(&journey, BLOCKER, &blocked).await;
    step(
        &mut blocked,
        "forge",
        Event::Block {
            reason: "staging credentials expired".into(),
        },
    );
    commit(&journey, BLOCKER, &blocked).await;
    assert_eq!(
        serde_json::to_value(&blocked).unwrap(),
        serde_json::to_value(at_external_blocker()).unwrap()
    );
    let before_flip = journey.requests(TICKET).await;

    // The mode changes mid-run. Pending action requests are unaffected.
    let flipped = if mode == "hands_on" {
        "autopilot"
    } else {
        "hands_on"
    };
    assert_eq!(set_mode(&journey, flipped).await, StatusCode::OK);
    let after_flip = journey.requests(TICKET).await;
    assert_eq!(after_flip.len(), before_flip.len());
    // A request opened when the PR was published, and its successor after
    // SENTINEL's review, are both untouched by the mode change.
    assert_eq!(after_flip[0].status, "superseded");
    assert_eq!(after_flip[1].status, "pending");
    step(
        &mut lifecycle,
        "vessel",
        Event::ReconcileMerged {
            number: 42,
            sha: "sha-1".into(),
        },
    );
    journey.set_lifecycle_for(TICKET, &lifecycle).await;
    assert_eq!(journey.observe(TICKET).await.1, "ok");
    journey.deliver_all_mail().await;
    // Only a real change is audited; selecting the default mode is not.
    let last_change: Option<String> = sqlx::query_scalar(
        "SELECT new_mode FROM tenant_notification_settings_history
         WHERE tenant_id=$1 ORDER BY changed_at DESC,id LIMIT 1",
    )
    .bind(journey.tenant)
    .fetch_optional(&journey.pool)
    .await
    .unwrap();
    assert_eq!(last_change.as_deref(), Some(flipped));

    let gate_lifecycle = serde_json::to_value(&gate).unwrap();
    ModeReport {
        mode: mode.into(),
        requests: journey
            .requests(TICKET)
            .await
            .into_iter()
            .chain(journey.requests(BLOCKER).await)
            .map(|r| (r.ticket_id, r.action_kind, r.artifact_key, r.status))
            .collect(),
        deliveries: journey
            .deliveries(TICKET)
            .await
            .into_iter()
            .chain(journey.deliveries(BLOCKER).await)
            .map(|d| (d.kind, d.status, d.error_code.unwrap_or_default()))
            .collect(),
        final_lifecycle: serde_json::to_value(&journey.lifecycle_for(TICKET).await).unwrap(),
        gate_lifecycle,
    }
}

fn count(report: &ModeReport, kind: &str) -> usize {
    report
        .deliveries
        .iter()
        .filter(|(k, _, _)| k == kind)
        .count()
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL"]
async fn modes_change_message_volume_but_neither_gates_nor_evidence() {
    let autopilot = walk("autopilot", 66311).await;
    let hands_on = walk("hands_on", 66312).await;
    for report in [&autopilot, &hands_on] {
        // Both modes request the same human decisions for the same artifacts:
        // one when the PR is published, its successor after SENTINEL's submit
        // review, and the external blocker.
        assert_eq!(report.requests.len(), 3, "{:?}", report.requests);
        let submits: Vec<_> = report
            .requests
            .iter()
            .filter(|r| r.1 == "submit_approval")
            .collect();
        // A request is bound to one lifecycle version: SENTINEL's review
        // supersedes the request opened at PR publication and opens a new one
        // for the same artifact. Completion then supersedes that one too.
        assert_eq!(submits.len(), 2, "{:?}", report.requests);
        assert_eq!(submits[0].2, submits[1].2);
        assert_eq!(submits[0].3, "superseded");
        assert_eq!(
            report
                .requests
                .iter()
                .find(|r| r.1 == "resolve_blocker")
                .unwrap()
                .3,
            "pending"
        );
        for (ticket, kind) in [(TICKET, "submit_approval"), (BLOCKER, "resolve_blocker")] {
            assert!(
                report.requests.iter().any(|r| r.0 == ticket && r.1 == kind),
                "{:?}",
                report.requests
            );
        }
        // ...and send the same action mail and one completion summary.
        assert_eq!(count(report, "required_action"), 3, "{}", report.mode);
        assert_eq!(count(report, "completion_summary"), 1, "{}", report.mode);
        assert!(report
            .deliveries
            .iter()
            .all(|(_, status, error)| status == "delivered" && error.is_empty()));
        // Mandatory gates and evidence: the same state is reached in both modes.
        assert_eq!(report.gate_lifecycle["version"], 8);
        assert_eq!(report.gate_lifecycle["plan_decision"]["approved"], true);
        assert_eq!(report.gate_lifecycle["test_decision"]["approved"], true);
        assert_eq!(report.gate_lifecycle["verified_head"], "abc");
        assert_eq!(report.gate_lifecycle["pr_human"], serde_json::Value::Null);
        assert_eq!(report.final_lifecycle["phase"], "done");
        assert_eq!(report.final_lifecycle["merge_sha"], "sha-1");
    }
    assert_eq!(autopilot.gate_lifecycle, hands_on.gate_lifecycle);
    assert_eq!(autopilot.final_lifecycle, hands_on.final_lifecycle);
    assert_eq!(autopilot.requests, hands_on.requests);
    // Autopilot sends no phase mail. Hands-on sends one coalesced milestone
    // per committed state in planning, building, testing, and submit.
    assert_eq!(count(&autopilot, "phase_milestone"), 0);
    assert_eq!(count(&hands_on, "phase_milestone"), 8);
}
