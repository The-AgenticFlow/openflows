//! Connected verification of the human-intervention journey (issue #663).
//!
//! Each test drives the real controller, the real Manager and a migrated
//! database through one path, and records evidence without secrets. See
//! `docs/implementation/human-intervention-journey-verification.md` for what
//! runs here and what needs a staging mail provider.

mod common;

use common::intervention::{env_lock, Credential, Journey, TICKET};
use config::lifecycle::{Event, Phase};
use serde_json::json;
use uuid::Uuid;

const RATIONALE: &str = "The tests do not cover the retry path";

#[tokio::test]
#[ignore = "requires isolated PostgreSQL"]
async fn submit_rejection_is_emailed_decided_and_applied_once() {
    let _guard = env_lock().await;
    let j = Journey::new("journey-submit").await;
    let before = j.to_submit(TICKET).await;
    assert_eq!(before.phase, Phase::Submit);
    assert_eq!(before.pr_number, Some(42));

    // The controller observes the pending human submit gate.
    j.controller_pass(&[TICKET]).await;
    let request = j.pending_request(TICKET).await;
    let request_kind: (String, String) =
        sqlx::query_as("SELECT action_kind,assignment_key FROM human_action_requests WHERE id=$1")
            .bind(request)
            .fetch_one(&j.pool)
            .await
            .unwrap();
    assert_eq!(
        request_kind,
        ("submit_approval".into(), "tenant_reviewers".into())
    );
    // Observing the ticket neither advances nor pauses it.
    assert_eq!(j.lifecycle(TICKET).await.version, before.version);

    // The mail worker delivers the request to the verified contact.
    j.drain_mail().await;
    let delivery = j.delivery(request).await;
    assert_eq!(delivery.status, "delivered");
    assert_eq!(delivery.attempts, 1);
    assert_eq!(j.transport.sent.lock().unwrap().len(), 1);
    let email = j.transport.sent.lock().unwrap()[0].clone();
    assert_eq!(email.to, "operator@example.test");
    // One stable Message-ID per delivery, recorded when it was sent.
    assert_eq!(Some(email.message_id.clone()), delivery.provider_message_id);
    assert!(email.message_id.ends_with("@openflows>"));
    assert!(email.subject.contains(TICKET));
    // The link identifies the request; the message says it grants nothing.
    assert_eq!(j.emailed_request(0), request);
    assert!(email.text.contains(&j.link(request)));
    assert!(email.text.contains("does not approve the request"));

    // A signed-in admin opens the request by the emailed identifier.
    let owner = Credential::bearer(&j.owner_token);
    let (status, shown) = j.open_request(request, &owner).await;
    assert_eq!(status, reqwest::StatusCode::OK);
    assert_eq!(shown["status"], "pending");
    assert_eq!(shown["pr_number"], 42);

    // The human rejects the work at this head.
    let (status, body) = j.decide(request, "reject", RATIONALE, &owner).await;
    assert_eq!(status, reqwest::StatusCode::OK, "{body}");
    assert_eq!(body["status"], "accepted");
    let decision = Uuid::parse_str(body["decision_id"].as_str().unwrap()).unwrap();
    assert_eq!(j.decisions(request).await.len(), 1);
    assert_eq!(j.request_status(request).await, "resolved");
    // The decision is durable advice. Only the controller's reducer may move
    // the lifecycle, so nothing has advanced yet.
    let handoff = j.handoff(request).await.unwrap();
    assert_eq!(
        (handoff.role.as_str(), handoff.status.as_str()),
        ("nexus", "pending")
    );
    assert_eq!(j.lifecycle(TICKET).await.version, before.version);

    // Replaying the same response is the same decision; a different answer
    // to an answered request is refused.
    let (replay, replayed) = j.decide(request, "reject", RATIONALE, &owner).await;
    assert_eq!(replay, reqwest::StatusCode::OK);
    assert_eq!(replayed["decision_id"], body["decision_id"]);
    let (conflict, _) = j.decide(request, "approve", "", &owner).await;
    assert_eq!(conflict, reqwest::StatusCode::CONFLICT);
    assert_eq!(j.decisions(request).await.len(), 1);

    // On its next pass the controller reads the decision and applies it.
    j.controller_pass(&[TICKET]).await;
    let after = j.lifecycle(TICKET).await;
    assert_eq!(after.phase, Phase::Building);
    assert_eq!(after.version, before.version + 1);
    assert_eq!(after.feedback.as_deref(), Some(RATIONALE));
    let applied = after.history.last().unwrap();
    assert_eq!(
        (applied.actor.as_str(), applied.event_kind.as_str()),
        ("human", "decide")
    );
    let handoff = j.handoff(request).await.unwrap();
    assert_eq!(handoff.status, "delivered");

    // A later pass applies nothing further.
    j.controller_pass(&[TICKET]).await;
    assert_eq!(j.lifecycle(TICKET).await.version, after.version);
    assert_eq!(j.decisions(request).await.len(), 1);

    j.record_evidence(
        "submit_rejection",
        &json!({
            "ticket": TICKET,
            "request_id": request,
            "action_kind": "submit_approval",
            "lifecycle_version_when_requested": before.version,
            "delivery_attempts": delivery.attempts,
            "delivery_status": delivery.status,
            "decision_id": decision,
            "handoff_status": handoff.status,
            "lifecycle_version_after": after.version,
            "phase_after": after.phase.as_str(),
        }),
    );
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL"]
async fn blocker_answer_is_delivered_once_to_the_responsible_agent() {
    let _guard = env_lock().await;
    let mut j = Journey::new("journey-blocker").await;
    let blocked = j.block(TICKET, "The staging credentials are missing").await;
    assert_eq!(blocked.role, "forge");
    j.start_forge_worker(TICKET).await;

    j.controller_pass(&[TICKET]).await;
    let request = j.pending_request(TICKET).await;
    let kind: String =
        sqlx::query_scalar("SELECT action_kind FROM human_action_requests WHERE id=$1")
            .bind(request)
            .fetch_one(&j.pool)
            .await
            .unwrap();
    assert_eq!(kind, "resolve_blocker");
    j.drain_mail().await;
    assert_eq!(j.transport.sent.lock().unwrap().len(), 1);
    assert_eq!(j.emailed_request(0), request);

    let owner = Credential::bearer(&j.owner_token);
    // An answer without guidance is not an answer.
    let (empty, _) = j.decide(request, "answer", "", &owner).await;
    assert!(empty.is_client_error(), "{empty}");
    assert_eq!(j.decisions(request).await.len(), 0);

    let (status, body) = j
        .decide(
            request,
            "answer",
            "Use the staging profile, not production",
            &owner,
        )
        .await;
    assert_eq!(status, reqwest::StatusCode::OK, "{body}");
    let decision = Uuid::parse_str(body["decision_id"].as_str().unwrap()).unwrap();
    let handoff = j.handoff(request).await.unwrap();
    assert_eq!(
        (handoff.role.as_str(), handoff.status.as_str()),
        ("forge", "pending")
    );

    // The handoff worker wakes the running Forge worker for this ticket.
    j.drain_handoffs().await;
    let posts = j.coder.posts.lock().unwrap().clone();
    assert_eq!(posts.len(), 1, "the agent is woken exactly once");
    let prompt = serde_json::to_string(&posts[0]).unwrap();
    assert!(prompt.contains(&format!("Human response for request {request}")));
    assert!(prompt.contains("Use the staging profile, not production"));
    assert!(prompt.contains("is not approval proof"));
    let handoff = j.handoff(request).await.unwrap();
    assert_eq!(handoff.status, "delivered");
    assert_eq!(
        handoff.delivered_chat_id.as_deref(),
        Some(j.chat_id.as_str())
    );
    let receipt: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM runtime_chat_messages WHERE coder_chat_id=$1 AND message_key=$2)",
    )
    .bind(&j.chat_id)
    .bind(format!("human-decision:{decision}"))
    .fetch_one(&j.pool)
    .await
    .unwrap();
    assert!(receipt, "the chat records that the response was delivered");

    // Neither a replayed response nor another worker pass wakes the agent again.
    let (replay, replayed) = j
        .decide(
            request,
            "answer",
            "Use the staging profile, not production",
            &owner,
        )
        .await;
    assert_eq!(replay, reqwest::StatusCode::OK);
    assert_eq!(replayed["decision_id"], body["decision_id"]);
    j.make_due("human_action_handoffs").await;
    j.drain_handoffs().await;
    assert_eq!(j.coder.posts.lock().unwrap().len(), 1);
    assert_eq!(j.decisions(request).await.len(), 1);

    // An answer is advice. It does not move the lifecycle itself; the agent
    // resumes from the state it re-reads.
    let after = j.lifecycle(TICKET).await;
    assert_eq!(
        (after.phase, after.version),
        (blocked.phase, blocked.version)
    );

    // FORGE clears the blocker through the reducer (Blocked can only return
    // to Planning). Nothing further is asked or sent for the resolved request.
    j.advance(
        TICKET,
        "forge",
        Event::Move {
            phase: Phase::Planning,
            head: None,
        },
    )
    .await;
    j.controller_pass(&[TICKET]).await;
    j.drain_mail().await;
    j.drain_handoffs().await;
    let pending: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM human_action_requests WHERE tenant_id=$1 AND status='pending'",
    )
    .bind(j.tenant.0)
    .fetch_one(&j.pool)
    .await
    .unwrap();
    assert_eq!(pending, 0);
    assert_eq!(j.transport.sent.lock().unwrap().len(), 1);
    assert_eq!(j.coder.posts.lock().unwrap().len(), 1);

    j.record_evidence(
        "blocker_answer",
        &json!({
            "ticket": TICKET,
            "request_id": request,
            "action_kind": kind,
            "lifecycle_version_when_requested": blocked.version,
            "decision_id": decision,
            "handoff_role": handoff.role,
            "handoff_status": handoff.status,
            "agent_messages": 1,
            "lifecycle_version_after": after.version,
        }),
    );
}

/// Current behaviour: an approval is durable advice to the controller. It does
/// not stand in for a GitHub review, so it neither moves the lifecycle nor
/// wakes an agent. See the verification document before relying on it.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL"]
async fn approval_is_recorded_as_advice_and_changes_nothing() {
    let _guard = env_lock().await;
    let j = Journey::new("journey-approve").await;
    let before = j.to_submit(TICKET).await;
    j.controller_pass(&[TICKET]).await;
    let request = j.pending_request(TICKET).await;
    j.drain_mail().await;
    assert_eq!(j.emailed_request(0), request);

    let owner = Credential::bearer(&j.owner_token);
    let (status, body) = j.decide(request, "approve", "", &owner).await;
    assert_eq!(status, reqwest::StatusCode::OK, "{body}");
    assert_eq!(body["status"], "accepted");
    let decision = Uuid::parse_str(body["decision_id"].as_str().unwrap()).unwrap();
    let handoff = j.handoff(request).await.unwrap();
    assert_eq!(
        (handoff.role.as_str(), handoff.status.as_str()),
        ("nexus", "pending")
    );

    j.controller_pass(&[TICKET]).await;
    let after = j.lifecycle(TICKET).await;
    assert_eq!(after.version, before.version);
    assert_eq!(after.phase, Phase::Submit);
    // No human approval was written, so the submit gate is still pending.
    assert!(after.pr_human.is_none());
    let handoff = j.handoff(request).await.unwrap();
    assert_eq!(handoff.status, "delivered");
    assert_eq!(j.coder.posts.lock().unwrap().len(), 0);
    // The merge gate does not accept the advice as review evidence.
    let merge = j
        .store
        .transition(
            TICKET,
            after.version,
            "vessel",
            Event::Merged {
                number: 42,
                head: "abc".into(),
                sha: "def".into(),
            },
        )
        .await;
    assert!(merge.is_err());

    j.record_evidence(
        "approval",
        &json!({
            "ticket": TICKET,
            "request_id": request,
            "decision_id": decision,
            "handoff_status": handoff.status,
            "lifecycle_version_before": before.version,
            "lifecycle_version_after": after.version,
            "outcome": "advice_only_no_transition_no_wake",
        }),
    );
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL"]
async fn mode_changes_email_volume_but_not_gates_or_evidence() {
    let _guard = env_lock().await;
    let j = Journey::new("journey-mode").await;
    let (autopilot, hands_on) = ("T-AUTO", "T-HANDS");
    let a = j.to_submit(autopilot).await;
    let b = j.to_submit(hands_on).await;
    assert_eq!(a.version, b.version);

    assert_eq!(j.set_mode("autopilot").await, reqwest::StatusCode::OK);
    j.controller_pass(&[autopilot]).await;
    assert_eq!(j.set_mode("hands_on").await, reqwest::StatusCode::OK);
    j.controller_pass(&[hands_on]).await;

    // The same pending gate in both modes.
    let requests: Vec<(String, String, String)> = sqlx::query_as(
        "SELECT ticket_id,action_kind,artifact_key FROM human_action_requests
         WHERE tenant_id=$1 AND status='pending' ORDER BY ticket_id",
    )
    .bind(j.tenant.0)
    .fetch_all(&j.pool)
    .await
    .unwrap();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0].1, "submit_approval");
    assert_eq!(
        requests[0].2, requests[1].2,
        "both tickets request review of the same evidence"
    );
    assert_eq!(j.lifecycle(autopilot).await.version, a.version);
    assert_eq!(j.lifecycle(hands_on).await.version, b.version);

    // Autopilot keeps only action requests. Hands-on also keeps the plan,
    // build, testing and PR milestones the controller reported.
    assert!(j.event_types(autopilot).await.is_empty());
    assert_eq!(
        j.event_types(hands_on).await,
        [
            "building_started",
            "plan_ready",
            "plan_review_approved",
            "pr_opened",
            "testing_started",
            "testing_verified",
        ]
    );
    j.drain_mail().await;
    assert_eq!(
        j.email_subjects(autopilot),
        ["OpenFlows: Your action is needed"]
    );
    // The action request precedes the milestone in send order.
    assert_eq!(
        j.email_subjects(hands_on),
        [
            "OpenFlows: Your action is needed",
            "OpenFlows: Work reached a new phase"
        ]
    );

    // The merge gate is the same in both modes: no review, no merge.
    let gates = [
        (autopilot, j.pending_request(autopilot).await),
        (hands_on, j.pending_request(hands_on).await),
    ];
    for ticket in [autopilot, hands_on] {
        let version = j.lifecycle(ticket).await.version;
        let merge = j
            .store
            .transition(
                ticket,
                version,
                "vessel",
                Event::Merged {
                    number: 42,
                    head: "abc".into(),
                    sha: "def".into(),
                },
            )
            .await;
        assert!(merge.is_err(), "{ticket}");
        j.advance(
            ticket,
            "vessel",
            Event::ReconcileMerged {
                number: 42,
                sha: "def".into(),
            },
        )
        .await;
    }
    assert_eq!(j.set_mode("autopilot").await, reqwest::StatusCode::OK);
    j.controller_pass(&[autopilot]).await;
    assert_eq!(j.set_mode("hands_on").await, reqwest::StatusCode::OK);
    j.controller_pass(&[hands_on]).await;
    j.drain_mail().await;
    assert_eq!(
        j.email_subjects(autopilot).len(),
        2,
        "action request, then one completion summary"
    );
    assert_eq!(
        j.email_subjects(hands_on).len(),
        3,
        "milestone and action request, then one summary"
    );
    assert!(j.email_subjects(autopilot)[1].contains("Work is complete"));
    assert!(j.email_subjects(hands_on)[2].contains("Work is complete"));

    // A replayed pass sends nothing more in either mode.
    j.controller_pass(&[autopilot, hands_on]).await;
    j.drain_mail().await;
    assert_eq!(j.transport.sent.lock().unwrap().len(), 5);

    // The lifecycle evidence behind those emails is identical.
    let (a, b) = (j.lifecycle(autopilot).await, j.lifecycle(hands_on).await);
    assert_eq!(
        (a.phase, a.version, a.revision, a.review_round, a.pr_number),
        (b.phase, b.version, b.revision, b.review_round, b.pr_number)
    );
    assert_eq!(a.plan_decision, b.plan_decision);
    assert_eq!(a.test_decision, b.test_decision);
    assert_eq!(a.verified_head, b.verified_head);
    assert_eq!(a.merge_sha, b.merge_sha);
    assert_eq!(a.history.len(), b.history.len());
    // Completion closes the pending gates in both modes.
    for (ticket, request) in gates {
        assert_eq!(j.request_status(request).await, "superseded", "{ticket}");
    }

    j.record_evidence(
        "mode_volume",
        &json!({
            "autopilot": {"ticket": autopilot, "events_kept": 0, "emails": j.email_subjects(autopilot).len()},
            "hands_on": {"ticket": hands_on, "events_kept": j.event_types(hands_on).await.len(), "emails": j.email_subjects(hands_on).len()},
            "pending_gates_in_both_modes": requests.len(),
            "lifecycle_versions": {"autopilot": a.version, "hands_on": b.version},
        }),
    );
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL"]
async fn restart_after_the_transition_replays_one_request() {
    let _guard = env_lock().await;
    let j = Journey::new("journey-restart").await;
    let before = j.to_submit(TICKET).await;
    // The lifecycle moved, and the controller stopped before it could report
    // the fact. Nothing has been requested yet.
    assert_eq!(j.count("human_action_requests").await, 0);

    // Two restarted passes report the same fact at once.
    j.concurrent_controller_passes(&[TICKET], 2).await;
    assert_eq!(j.count("human_action_requests").await, 1);
    let request = j.pending_request(TICKET).await;
    assert_eq!(j.count("human_notification_deliveries").await, 1);

    // A report of the state before the last transition arrives late. Manager
    // compares it with what it already recorded and refuses it.
    let mut older = before.clone();
    older.version -= 1;
    older.pr_number = None;
    j.store
        .set_typed(&format!("ticket:{TICKET}:status"), &older)
        .await
        .unwrap();
    j.controller_pass(&[TICKET]).await;
    j.store
        .set_typed(&format!("ticket:{TICKET}:status"), &before)
        .await
        .unwrap();
    assert_eq!(j.count("human_action_requests").await, 1);
    let cursor: i64 = sqlx::query_scalar(
        "SELECT source_version FROM human_action_cursors WHERE tenant_id=$1 AND source='lifecycle'",
    )
    .bind(j.tenant.0)
    .fetch_one(&j.pool)
    .await
    .unwrap();
    assert_eq!(cursor, before.version as i64);

    // No pass, late or replayed, produces a second email.
    j.controller_pass(&[TICKET]).await;
    j.drain_mail().await;
    j.controller_pass(&[TICKET]).await;
    j.drain_mail().await;
    assert_eq!(j.transport.sent.lock().unwrap().len(), 1);
    assert_eq!(j.delivery(request).await.attempts, 1);
    assert_eq!(j.lifecycle(TICKET).await.version, before.version);

    j.record_evidence(
        "restart_replay",
        &json!({
            "ticket": TICKET,
            "request_id": request,
            "requests": 1,
            "deliveries": 1,
            "emails_sent": 1,
            "lifecycle_version": before.version,
        }),
    );
}
