//! Negative, failure and isolation cases for the human-intervention journey
//! (issue #663). Together with `human_intervention_journey.rs` these prove the
//! journey fails closed: a failed delivery, a stale link, a changed head, a
//! concurrent answer, a revoked member or a cross-tenant caller must not
//! merge, advance the lifecycle, or emit a second message.

mod common;

use common::intervention::{
    capture_logs, env_lock, Credential, Journey, DELIVERY_ERROR_CODES, PROVIDER_ERROR, TICKET,
};
use config::lifecycle::Phase;
use openflows_manager::secrets::SecretProvider as _;
use reqwest::StatusCode;
use serde_json::json;
use uuid::Uuid;

const RATIONALE: &str = "The tests do not cover the retry path";

#[tokio::test]
#[ignore = "requires isolated PostgreSQL"]
async fn mail_outage_retries_same_delivery_and_permanent_failure_fails_closed() {
    let _guard = env_lock().await;
    let j = Journey::new("journey-outage").await;
    j.to_submit(TICKET).await;
    j.controller_pass(&[TICKET]).await;
    let request = j.pending_request(TICKET).await;

    // Two outages, then success: the same delivery, one stable Message-ID.
    // Each outage is followed by a backoff, so the drain advances one attempt
    // at a time.
    j.transport
        .failures
        .lock()
        .unwrap()
        .push_back(openflows_manager::mail::SendFailure::Transient);
    j.transport
        .failures
        .lock()
        .unwrap()
        .push_back(openflows_manager::mail::SendFailure::Transient);
    j.drain_mail().await;
    let delivery = j.delivery(request).await;
    assert_eq!(
        (delivery.status.as_str(), delivery.attempts),
        ("pending", 1)
    );
    assert_eq!(
        delivery.error_code.as_deref(),
        Some("MAIL_TEMPORARY_FAILURE")
    );
    assert_eq!(j.transport.sent.lock().unwrap().len(), 0);
    assert_eq!(
        j.due_deliveries().await,
        0,
        "the retry waits out its backoff"
    );
    j.make_due("human_notification_deliveries").await;
    j.drain_mail().await;
    let delivery = j.delivery(request).await;
    assert_eq!(
        (delivery.status.as_str(), delivery.attempts),
        ("pending", 2)
    );
    assert_eq!(j.transport.sent.lock().unwrap().len(), 0);
    j.make_due("human_notification_deliveries").await;
    j.drain_mail().await;
    let delivery = j.delivery(request).await;
    assert_eq!(
        (delivery.status.as_str(), delivery.attempts),
        ("delivered", 3)
    );
    let attempts: Vec<(String, Option<String>)> = sqlx::query_as(
        "SELECT a.status,a.error_code FROM human_notification_attempts a
         JOIN human_notification_deliveries d ON d.id=a.delivery_id
         WHERE d.request_id=$1 ORDER BY a.attempted_at",
    )
    .bind(request)
    .fetch_all(&j.pool)
    .await
    .unwrap();
    assert_eq!(attempts.len(), 3);
    assert_eq!(
        (attempts[0].0.as_str(), attempts[1].0.as_str()),
        ("retry", "retry")
    );
    assert_eq!(attempts[2].0, "delivered");
    let email = &j.transport.sent.lock().unwrap()[0];
    assert_eq!(Some(email.message_id.clone()), delivery.provider_message_id);

    // A permanent provider failure on a second ticket fails the delivery but
    // never fails the request: the human can still answer it.
    j.block("T-OUT", "blocked again").await;
    j.controller_pass(&["T-OUT"]).await;
    let blocked = j.pending_request("T-OUT").await;
    j.transport
        .failures
        .lock()
        .unwrap()
        .push_back(openflows_manager::mail::SendFailure::Permanent);
    j.drain_mail().await;
    let delivery = j.delivery(blocked).await;
    assert_eq!(delivery.status, "failed");
    assert_eq!(
        delivery.error_code.as_deref(),
        Some("MAIL_PERMANENT_FAILURE")
    );
    assert_eq!(j.transport.sent.lock().unwrap().len(), 1);
    let owner = Credential::bearer(&j.owner_token);
    let (status, _) = j
        .decide(blocked, "answer", "ignore the stale email", &owner)
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(j.decisions(blocked).await.len(), 1);

    j.record_evidence(
        "mail_outage",
        &json!({
            "ticket": TICKET,
            "request_id": request,
            "outage_attempts_then_delivered": delivery.attempts,
            "second_ticket_permanent_failure": {"request": blocked, "status": delivery.status, "error_code": delivery.error_code},
            "emails_sent": 1,
        }),
    );
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL"]
async fn duplicate_email_send_sends_each_delivery_once() {
    let _guard = env_lock().await;
    let j = Journey::new("journey-dedup").await;
    j.to_submit("T-ONE").await;
    j.block("T-TWO", "dedupe").await;
    j.controller_pass(&["T-ONE", "T-TWO"]).await;
    let requests = [
        j.pending_request("T-ONE").await,
        j.pending_request("T-TWO").await,
    ];

    // Two workers race for the same queue.
    let worker =
        |pool: sqlx::PgPool,
         transport: std::sync::Arc<common::intervention::RecordingTransport>| {
            openflows_manager::mail::MailWorker::with_transport(
                pool,
                transport,
                "https://console.example.test",
                60,
            )
        };
    let a = worker(j.pool.clone(), j.transport.clone());
    let b = worker(j.pool.clone(), j.transport.clone());
    let _ = tokio::join!(a.run_once(), b.run_once());
    for request in requests {
        assert_eq!(j.delivery(request).await.attempts, 1, "{request}");
    }
    j.drain_mail().await;
    assert_eq!(j.transport.sent.lock().unwrap().len(), 2);
    assert_eq!(j.count("human_notification_deliveries").await, 2);

    // A replayed producer pass after delivery enqueues nothing.
    j.controller_pass(&["T-ONE", "T-TWO"]).await;
    j.drain_mail().await;
    assert_eq!(j.transport.sent.lock().unwrap().len(), 2);

    j.record_evidence(
        "duplicate_email_send",
        &json!({"requests": 2, "emails_sent": 2, "replayed_pass_new_emails": 0}),
    );
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL"]
async fn stale_revision_and_changed_head_fail_closed() {
    let _guard = env_lock().await;
    let j = Journey::new("journey-stale").await;
    let owner = Credential::bearer(&j.owner_token);

    // A decision made at one head, then the head changes before Nexus reads it.
    j.to_submit("T-HEAD").await;
    j.controller_pass(&["T-HEAD"]).await;
    let head_request = j.pending_request("T-HEAD").await;
    j.drain_mail().await;
    let (status, body) = j.decide(head_request, "reject", RATIONALE, &owner).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let mut head_changed = j.lifecycle("T-HEAD").await;
    head_changed.version += 1;
    head_changed.head = Some("def".into());
    j.store
        .set_typed("ticket:T-HEAD:status", &head_changed)
        .await
        .unwrap();
    j.controller_pass(&["T-HEAD"]).await;
    j.drain_handoffs().await;
    let handoff = j.handoff(head_request).await.unwrap();
    assert_eq!(
        handoff.status, "superseded",
        "a decision for an old head is not delivered"
    );
    assert!(j
        .lifecycle("T-HEAD")
        .await
        .history
        .iter()
        .all(|r| r.actor != "human"));

    // A stale plan revision refuses the click outright.
    j.to_submit("T-REV").await;
    j.controller_pass(&["T-REV"]).await;
    let rev_request = j.pending_request("T-REV").await;
    j.drain_mail().await;
    assert!(
        j.emailed_requests().contains(&rev_request),
        "the T-REV email identifies its request"
    );
    let mut reworked = j.lifecycle("T-REV").await;
    reworked.version += 1;
    reworked.revision += 1;
    j.store
        .set_typed("ticket:T-REV:status", &reworked)
        .await
        .unwrap();
    let (stale, stale_body) = j.decide(rev_request, "reject", RATIONALE, &owner).await;
    assert_eq!(stale, StatusCode::CONFLICT, "{stale_body}");
    assert_eq!(stale_body["error"]["code"], "ACTION_STALE");
    assert_eq!(
        j.decisions(rev_request).await.len(),
        0,
        "the stale click records nothing"
    );

    // Once a newer request supersedes the emailed one, its link expires.
    j.controller_pass(&["T-REV"]).await;
    let current = j.pending_request("T-REV").await;
    assert_ne!(current, rev_request);
    let (expired, expired_body) = j.decide(rev_request, "reject", RATIONALE, &owner).await;
    assert_eq!(expired, StatusCode::CONFLICT, "{expired_body}");
    assert_eq!(expired_body["error"]["code"], "ACTION_EXPIRED");
    assert_eq!(j.decisions(rev_request).await.len(), 0);

    j.record_evidence(
        "stale_link",
        &json!({
            "changed_head": {"request": head_request, "handoff_status": handoff.status},
            "stale_revision": {"request": rev_request, "status": "ACTION_STALE"},
            "superseded_request_link": expired_body["error"]["code"],
        }),
    );
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL"]
async fn concurrent_decisions_leave_exactly_one() {
    let _guard = env_lock().await;
    let j = Journey::new("journey-race").await;
    j.to_submit(TICKET).await;
    j.controller_pass(&[TICKET]).await;
    let request = j.pending_request(TICKET).await;
    j.drain_mail().await;
    let owner = Credential::bearer(&j.owner_token);

    // Half approve, half reject, racing for the same request.
    let results = futures::future::join_all(vec![
        j.decide(request, "approve", "", &owner),
        j.decide(request, "approve", "", &owner),
        j.decide(request, "approve", "", &owner),
        j.decide(request, "reject", RATIONALE, &owner),
        j.decide(request, "reject", RATIONALE, &owner),
        j.decide(request, "reject", RATIONALE, &owner),
    ])
    .await;
    let accepted = results
        .iter()
        .filter(|(status, body)| *status == StatusCode::OK && body["status"] == "accepted")
        .collect::<Vec<_>>();
    assert!(!accepted.is_empty());
    for (_, body) in &accepted {
        assert_eq!(
            body["decision_id"], accepted[0].1["decision_id"],
            "one accepted decision"
        );
    }
    // The differing answer is refused, so the request records exactly one.
    assert!(results
        .iter()
        .any(|(status, _)| *status == StatusCode::CONFLICT));
    assert_eq!(j.decisions(request).await.len(), 1);
    assert_eq!(j.count("human_action_handoffs").await, 1);
    let accepted_action: String =
        sqlx::query_scalar("SELECT action FROM human_action_decisions WHERE request_id=$1")
            .bind(request)
            .fetch_one(&j.pool)
            .await
            .unwrap();
    let before = j.lifecycle(TICKET).await.version;
    j.controller_pass(&[TICKET]).await;
    let after = j.lifecycle(TICKET).await;
    if accepted_action == "reject" {
        assert_eq!(
            after.version,
            before + 1,
            "the accepted rejection advances once"
        );
        assert_eq!(after.phase, Phase::Building);
    } else {
        assert_eq!(after.version, before, "an approval is advice only");
    }
    j.controller_pass(&[TICKET]).await;
    assert_eq!(
        j.lifecycle(TICKET).await.version,
        after.version,
        "never applied twice"
    );

    j.record_evidence(
        "concurrent_decisions",
        &json!({"accepted_action": accepted_action, "accepted_count": 1, "lifecycle_version": after.version}),
    );
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL"]
async fn revoked_membership_stops_mail_and_decisions() {
    let _guard = env_lock().await;
    let j = Journey::new("journey-revoke").await;
    let (reviewer, reviewer_id) = j.add_admin("reviewer").await;
    assert_eq!(j.set_primary(reviewer_id).await, StatusCode::OK);

    // Revoked before dispatch: the delivery is cancelled, never sent.
    j.to_submit(TICKET).await;
    j.controller_pass(&[TICKET]).await;
    let request = j.pending_request(TICKET).await;
    j.set_membership("reviewer", "removed").await;
    j.drain_mail().await;
    let delivery = j.delivery(request).await;
    assert_eq!(delivery.status, "cancelled");
    assert_eq!(delivery.error_code.as_deref(), Some("RECIPIENT_INELIGIBLE"));
    assert_eq!(j.transport.sent.lock().unwrap().len(), 0);
    // The request is not blocked by the missing recipient: the owner answers.
    let owner = Credential::bearer(&j.owner_token);
    let (revoked, _) = j.decide(request, "reject", RATIONALE, &reviewer).await;
    assert!(
        revoked.is_client_error(),
        "a removed member cannot decide ({revoked})"
    );
    let (owner, owner_body) = j.decide(request, "reject", RATIONALE, &owner).await;
    assert_eq!(owner, StatusCode::OK, "{owner_body}");
    j.controller_pass(&[TICKET]).await;
    assert_eq!(j.lifecycle(TICKET).await.phase, Phase::Building);

    // Revoked after the email is delivered: the member can no longer open it.
    j.set_membership("reviewer", "active").await;
    j.to_submit("T-REV2").await;
    j.controller_pass(&["T-REV2"]).await;
    let second = j.pending_request("T-REV2").await;
    j.drain_mail().await;
    assert_eq!(j.delivery(second).await.status, "delivered");
    j.set_membership("reviewer", "removed").await;
    let (status, _) = j.open_request(second, &reviewer).await;
    assert!(
        status.is_client_error(),
        "a removed member cannot open the request ({status})"
    );
    assert_eq!(j.decisions(second).await.len(), 0);

    j.record_evidence(
        "revoked_membership",
        &json!({
            "cancelled_before_dispatch": {"status": delivery.status, "error_code": delivery.error_code},
            "removed_member_decide_status": revoked.as_u16(),
            "second_delivered_then_revoked_open_status": status.as_u16(),
        }),
    );
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL"]
async fn cross_tenant_and_cross_org_access_is_isolated() {
    let _guard = env_lock().await;
    let j1 = Journey::new("journey-tenant-a").await;
    j1.to_submit(TICKET).await;
    j1.controller_pass(&[TICKET]).await;
    let request = j1.pending_request(TICKET).await;
    j1.drain_mail().await;
    let owner = Credential::bearer(&j1.owner_token);
    let (_, body) = j1.decide(request, "reject", RATIONALE, &owner).await;
    assert_eq!(body["status"], "accepted");
    assert_eq!(j1.handoff(request).await.unwrap().status, "pending");

    // A second tenant, different organization and owner, same ticket name. It
    // has its own Manager, so it cannot see or acknowledge A's decisions.
    let j2 = Journey::new("journey-tenant-b").await;
    let foreign = Credential::bearer(&j2.owner_token);

    // The foreign owner reaches A's Manager with A's emailed identifier. They
    // are not a member of A's organization, so they are denied.
    let (cross_org, _) = j1.open_request(request, &foreign).await;
    assert!(
        cross_org.is_client_error(),
        "a foreign owner cannot open the request ({cross_org})"
    );
    let decisions_before = j1.decisions(request).await.len();
    let (cross, _) = j1.decide(request, "reject", RATIONALE, &foreign).await;
    assert!(
        cross.is_client_error(),
        "a foreign owner cannot decide ({cross})"
    );
    assert_eq!(
        j1.decisions(request).await.len(),
        decisions_before,
        "nothing is recorded"
    );

    // The same identifier against B's Manager is simply not present there.
    let (absent, _) = j2.open_request(request, &foreign).await;
    assert_eq!(absent, StatusCode::NOT_FOUND);

    // B's controller cannot see or acknowledge A's decisions for the same name.
    j2.controller_pass(&[TICKET]).await;
    let advice = j2
        .runtime_decisions(&j2.runtime_credential("nexus").await, TICKET)
        .await;
    assert_eq!(advice.as_array().unwrap().len(), 0);
    assert_eq!(
        j1.handoff(request).await.unwrap().status,
        "pending",
        "not acked cross-tenant"
    );

    // A real tenant-A Forge runtime is the wrong role for the reconcile API,
    // and an unauthenticated caller is refused.
    let forge = j1.runtime_credential("forge").await;
    let (forged, _) = j1
        .runtime_reconcile(
            &forge,
            &json!({"ticket_id": TICKET, "source":"lifecycle", "source_version":1, "source_key":"x"}),
        )
        .await;
    assert_eq!(forged, StatusCode::FORBIDDEN);
    let (anon, _) = j1.runtime_reconcile(
        &Credential::bearer("not-a-token"),
        &json!({"ticket_id": TICKET, "source":"lifecycle", "source_version":1, "source_key":"x"}),
    ).await;
    assert_eq!(anon, StatusCode::UNAUTHORIZED);

    // A's own controller still applies the decision.
    j1.controller_pass(&[TICKET]).await;
    assert_eq!(j1.handoff(request).await.unwrap().status, "delivered");

    j1.record_evidence(
        "cross_tenant_isolation",
        &json!({
            "tenant_a_request": request,
            "foreign_open": cross_org.as_u16(),
            "foreign_decide": cross.as_u16(),
            "absent_in_other_tenant": absent.as_u16(),
            "foreign_nexus_advice": 0,
            "wrong_role_runtime": forged.as_u16(),
            "unauthenticated": anon.as_u16(),
        }),
    );
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL"]
async fn no_secrets_or_provider_error_text_leak() {
    let _guard = env_lock().await;
    let mut j = Journey::new("journey-leak").await;
    j.block(TICKET, "blocked for the leak check").await;
    j.start_forge_worker(TICKET).await;
    let (request, logs) = capture_logs(async {
        j.controller_pass(&[TICKET]).await;
        let request = j.pending_request(TICKET).await;
        j.drain_mail().await;
        let owner = Credential::bearer(&j.owner_token);
        let (status, body) = j
            .decide(request, "answer", "use the fix branch", &owner)
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        // The provider returns a noisy body. It must not reach the stored
        // error code or any log line.
        j.coder
            .fail_with
            .lock()
            .unwrap()
            .replace(PROVIDER_ERROR.to_owned());
        j.make_due("human_action_handoffs").await;
        j.drain_handoffs().await;
        let handoff = j.handoff(request).await.unwrap();
        assert_eq!(
            handoff.last_error.as_deref(),
            Some("coder_chat_unavailable")
        );
        // Recover and deliver.
        j.make_due("human_action_handoffs").await;
        j.drain_handoffs().await;
        assert_eq!(j.handoff(request).await.unwrap().status, "delivered");
        request
    })
    .await;

    // Collect every place a secret or a provider's words could land.
    let mut text = logs.clone();
    for email in j.transport.sent.lock().unwrap().iter() {
        text.push_str(&email.to);
        text.push_str(&email.subject);
        text.push_str(&email.text);
        text.push_str(&email.html);
        text.push_str(&email.message_id);
    }
    for row in sqlx::query_as::<_, (Option<String>, Option<String>)>(
        "SELECT error_code,provider_message_id FROM human_notification_deliveries
         UNION ALL SELECT error_code,provider_message_id FROM human_notification_attempts
         UNION ALL SELECT last_error,NULL FROM human_action_handoffs",
    )
    .fetch_all(&j.pool)
    .await
    .unwrap()
    {
        text.push_str(row.0.unwrap_or_default().as_str());
        text.push_str(row.1.unwrap_or_default().as_str());
    }
    // No canary secret anywhere.
    for secret in j.secrets() {
        assert!(!text.contains(secret), "secret leaked: {secret}");
    }
    // The provider's own error text never reaches a log or a stored column.
    assert!(
        !text.contains(PROVIDER_ERROR),
        "provider error text leaked into {text}"
    );
    // Every recorded code is one of the fixed labels.
    for row in sqlx::query_as::<_, (Option<String>,)>(
        "SELECT error_code FROM human_notification_deliveries
         UNION ALL SELECT error_code FROM human_notification_attempts
         UNION ALL SELECT last_error FROM human_action_handoffs
         UNION ALL SELECT error_code FROM human_notification_deliveries WHERE status='cancelled'",
    )
    .fetch_all(&j.pool)
    .await
    .unwrap()
    {
        if let Some(code) = row.0 {
            assert!(
                DELIVERY_ERROR_CODES.contains(&code.as_str()),
                "unexpected error code {code}"
            );
        }
    }

    j.record_evidence(
        "no_leaks",
        &json!({
            "ticket": TICKET,
            "request_id": request,
            "secrets_checked": j.secrets().len(),
            "provider_error_text_leaked": false,
            "error_codes_are_fixed_labels": true,
            "emails_sent": j.transport.sent.lock().unwrap().len(),
            "log_bytes": logs.len(),
        }),
    );
}

/// Optional staging smoke: proves the real SMTP transport can deliver to a
/// real mailbox. Runs only when `OPENFLOWS_STAGING_MAIL_SMOKE=1` plus the
/// `OPENFLOWS_STAGING_MAIL_*` variables are set; CI never sets them, so the
/// provider credentials and external delivery stay out of the deterministic
/// suite. See docs/implementation/human-intervention-journey-verification.md.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and a staging SMTP mailbox"]
async fn staging_mail_provider_smoke() {
    if std::env::var("OPENFLOWS_STAGING_MAIL_SMOKE").as_deref() != Ok("1") {
        return;
    }
    let recipient = std::env::var("OPENFLOWS_STAGING_MAIL_RECIPIENT")
        .expect("OPENFLOWS_STAGING_MAIL_RECIPIENT is required for the staging smoke");
    let config = openflows_manager::config::MailConfig {
        transport: "smtp".into(),
        host: std::env::var("OPENFLOWS_STAGING_MAIL_HOST").ok(),
        port: std::env::var("OPENFLOWS_STAGING_MAIL_PORT")
            .ok()
            .and_then(|value| value.parse().ok())
            .unwrap_or(587),
        username: std::env::var("OPENFLOWS_STAGING_MAIL_USERNAME").ok(),
        credentials_ref: Some("staging-smtp-password".into()),
        from: std::env::var("OPENFLOWS_STAGING_MAIL_FROM").ok(),
        capture_dir: String::new(),
        timeout_secs: 15,
        rate_per_minute: 30,
    };
    let db = common::TestDb::new().await.unwrap();
    db.migrate().await.unwrap();
    let owner = common::insert_user(db.pool()).await.unwrap();
    let org = common::insert_organization_with_owner(db.pool(), "staging-smoke", owner)
        .await
        .unwrap();
    let connection = common::insert_connection(db.pool(), org, 77001)
        .await
        .unwrap();
    common::insert_repository(db.pool(), org, connection, 77002, "example/smoke")
        .await
        .unwrap();
    let tenant = common::insert_running_tenant(db.pool(), org, connection, 77002, "staging")
        .await
        .unwrap();
    let subject = format!("staging-smoke-{owner}");
    sqlx::query("INSERT INTO identities (id,user_id,provider,subject) VALUES ($1,$2,'github',$3)")
        .bind(Uuid::new_v4())
        .bind(owner)
        .bind(&subject)
        .execute(db.pool())
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO user_email_contacts (user_id,email,provider,provider_subject,verified_at)
         VALUES ($1,$2,'github',$3,now())",
    )
    .bind(owner)
    .bind(&recipient)
    .bind(&subject)
    .execute(db.pool())
    .await
    .unwrap();
    let fact = openflows_manager::human_actions::ObservedFact {
        organization_id: openflows_manager::id::OrganizationId::from_uuid(org),
        tenant_id: openflows_manager::id::TenantId::from_uuid(tenant),
        ticket_id: "T-SMOKE".into(),
        source: "lifecycle".into(),
        source_version: 1,
        source_key: "staging-smoke".into(),
        action: Some(openflows_manager::human_actions::CurrentAction {
            event_key: "intervention:v1:staging-smoke".into(),
            action_kind: "submit_approval".into(),
            artifact_key: "1/1/abc/42".into(),
            assignment_key: "tenant_reviewers".into(),
            phase: "submit".into(),
            revision: 1,
            review_round: 1,
            tested_head: Some("abc".into()),
            pr_number: Some(42),
        }),
        terminal: false,
    };
    openflows_manager::human_actions::reconcile(db.pool(), &fact)
        .await
        .unwrap();
    let provider = openflows_manager::secrets::InMemorySecretProvider::new();
    provider
        .put(
            "staging-smtp-password",
            std::env::var("OPENFLOWS_STAGING_MAIL_PASSWORD")
                .expect("OPENFLOWS_STAGING_MAIL_PASSWORD is required for the staging smoke")
                .as_bytes(),
        )
        .await
        .unwrap();
    let worker = openflows_manager::mail::MailWorker::from_config(
        db.pool().clone(),
        &config,
        "https://console.example.test",
        &provider,
    )
    .await
    .unwrap();
    let delivery: Uuid =
        sqlx::query_scalar("SELECT id FROM human_notification_deliveries WHERE tenant_id=$1")
            .bind(tenant)
            .fetch_one(db.pool())
            .await
            .unwrap();
    for _ in 0..40 {
        worker.run_once().await.unwrap();
        let status: String =
            sqlx::query_scalar("SELECT status FROM human_notification_deliveries WHERE id=$1")
                .bind(delivery)
                .fetch_one(db.pool())
                .await
                .unwrap();
        if status == "delivered" {
            return;
        }
        if status == "failed" {
            panic!("staging SMTP delivery failed");
        }
    }
    panic!("staging SMTP delivery did not complete");
}
