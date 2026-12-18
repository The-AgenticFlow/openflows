//! Failure and isolation behavior of the human-intervention journey. Every
//! case must fail closed: no merge, no lifecycle advance, no duplicate
//! delivery, and no secret in email, logs, or records.

mod common;

use axum::http::{Method, StatusCode};
use common::intervention::{
    at_external_blocker, at_submit_gate, observation, rework_to_new_gate, step, Journey,
};
use common::TestDb;
use config::lifecycle::{Event, Phase};
use openflows_manager::mail::SendFailure;
use uuid::Uuid;

const TICKET: &str = "T-663-f";
const BLOCKER: &str = "T-663-fb";
const OWNER: i64 = 66320;

async fn pending(journey: &Journey, ticket: &str, kind: &str) -> Uuid {
    journey
        .requests(ticket)
        .await
        .into_iter()
        .find(|r| r.status == "pending" && r.action_kind == kind)
        .expect("one pending request")
        .id
}

/// (status, attempts, error code) of the deliveries of a ticket.
async fn delivery_states(journey: &Journey, ticket: &str) -> Vec<(String, i32, Option<String>)> {
    journey
        .deliveries(ticket)
        .await
        .into_iter()
        .map(|d| (d.status, d.attempts, d.error_code))
        .collect()
}

async fn attempt_statuses(journey: &Journey, delivery: Uuid) -> Vec<String> {
    let mut statuses: Vec<String> =
        sqlx::query_scalar("SELECT status FROM human_notification_attempts WHERE delivery_id=$1")
            .bind(delivery)
            .fetch_all(&journey.pool)
            .await
            .unwrap();
    statuses.sort();
    statuses
}

async fn at_gate(journey: &Journey) -> Uuid {
    journey.set_lifecycle_for(TICKET, &at_submit_gate()).await;
    assert_eq!(journey.observe(TICKET).await.1, "ok");
    pending(journey, TICKET, "submit_approval").await
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL"]
async fn mail_outage_retries_the_same_delivery_and_keeps_the_request() {
    let db = TestDb::new().await.unwrap();
    db.migrate().await.unwrap();
    let journey = Journey::new(&db, "outage", OWNER).await;

    // The agent committed the transition, and the producer restarted before
    // it observed it. Nothing exists yet; the next pass creates it once, even
    // when overlapping passes arrive together.
    journey.set_lifecycle_for(TICKET, &at_submit_gate()).await;
    assert!(journey.requests(TICKET).await.is_empty());
    let passes = (0..3).map(|_| journey.observe(TICKET));
    for (status, body) in futures::future::join_all(passes).await {
        assert_eq!((status, body.as_str()), (StatusCode::OK, Some("ok")));
    }
    let requests = journey.requests(TICKET).await;
    assert_eq!(requests.len(), 1);
    let request = requests[0].id;
    let delivery = journey.deliveries(TICKET).await[0].id;

    // Mail provider outage: two transient failures, then recovery.
    {
        let mut failures = journey.capture.failures.lock().unwrap();
        failures.extend([SendFailure::Transient, SendFailure::Transient]);
    }
    journey.mail.run_once().await.unwrap();
    assert_eq!(
        delivery_states(&journey, TICKET).await,
        [("pending".into(), 1, Some("MAIL_TEMPORARY_FAILURE".into()))]
    );
    assert!(journey.capture.captured().is_empty());
    // The retry waits for its backoff; nothing is sent before then.
    journey.mail.run_once().await.unwrap();
    assert_eq!(journey.capture.attempts(), 1);
    assert_eq!(attempt_statuses(&journey, delivery).await, ["retry"]);
    assert!(journey.capture.captured().is_empty());
    sqlx::query("UPDATE human_notification_deliveries SET retry_at=NULL WHERE id=$1")
        .bind(delivery)
        .execute(&journey.pool)
        .await
        .unwrap();
    journey.mail.run_once().await.unwrap();
    assert_eq!(journey.capture.attempts(), 2);
    sqlx::query("UPDATE human_notification_deliveries SET retry_at=NULL WHERE id=$1")
        .bind(delivery)
        .execute(&journey.pool)
        .await
        .unwrap();
    journey.deliver_all_mail().await;
    assert_eq!(
        delivery_states(&journey, TICKET).await,
        [("delivered".into(), 3, None)]
    );
    assert_eq!(
        attempt_statuses(&journey, delivery).await,
        ["delivered", "retry", "retry"]
    );
    assert_eq!(journey.capture.captured().len(), 1);
    // The request outlives the outage and is still decidable.
    assert_eq!(journey.requests(TICKET).await[0].status, "pending");
    let accepted = journey
        .decide(
            &format!("Bearer {}", journey.owner_token),
            request,
            "approve",
            "",
        )
        .await;
    assert_eq!(accepted.0, StatusCode::OK);

    // A permanent provider failure is terminal for the mail, not for the gate.
    journey
        .set_lifecycle_for(BLOCKER, &at_external_blocker())
        .await;
    assert_eq!(journey.observe(BLOCKER).await.1, "ok");
    journey
        .capture
        .failures
        .lock()
        .unwrap()
        .push_back(SendFailure::Permanent);
    journey.deliver_all_mail().await;
    assert_eq!(
        delivery_states(&journey, BLOCKER).await,
        [("failed".into(), 1, Some("MAIL_PERMANENT_FAILURE".into()))]
    );
    assert_eq!(journey.capture.attempts(), 4);
    assert_eq!(journey.requests(BLOCKER).await[0].status, "pending");

    // An approved artifact is not reopened by a later observation; a new
    // gate at a new head is. The worker then crashes after claiming the new
    // delivery. Another worker does not send while the lease is live, and
    // sends exactly once after it expires.
    let mut lifecycle = journey.lifecycle_for(TICKET).await;
    step(
        &mut lifecycle,
        "forge",
        Event::Move {
            phase: Phase::Building,
            head: None,
        },
    );
    journey.set_lifecycle_for(TICKET, &lifecycle).await;
    rework_to_new_gate(&journey, TICKET).await;
    assert_eq!(journey.observe(TICKET).await.1, "ok");
    assert!(pending(&journey, TICKET, "submit_approval").await != request);
    let claimed = journey.deliveries(TICKET).await;
    let claimed = claimed.iter().find(|d| d.status == "pending").unwrap().id;
    sqlx::query(
        "UPDATE human_notification_deliveries
         SET lease_owner='crashed-worker',lease_token=$2,lease_expires_at=now()+interval '3 minutes',attempts=1
         WHERE id=$1",
    )
    .bind(claimed)
    .bind(Uuid::new_v4())
    .execute(&journey.pool)
    .await
    .unwrap();
    journey.mail.run_once().await.unwrap();
    assert_eq!(
        journey.capture.attempts(),
        4,
        "a live lease blocks a second send"
    );
    assert!(attempt_statuses(&journey, claimed).await.is_empty());
    assert_eq!(journey.capture.captured().len(), 1);
    sqlx::query("UPDATE human_notification_deliveries SET lease_expires_at=now()-interval '1 second' WHERE id=$1")
        .bind(claimed)
        .execute(&journey.pool)
        .await
        .unwrap();
    journey.deliver_all_mail().await;
    assert_eq!(journey.capture.attempts(), 5);
    assert_eq!(journey.capture.captured().len(), 2);

    // Eight claims without a receipt exhaust the delivery without a ninth send.
    let mut lifecycle = journey.lifecycle_for(TICKET).await;
    step(&mut lifecycle, "forge", Event::Pr { number: 43 });
    journey.set_lifecycle_for(TICKET, &lifecycle).await;
    assert_eq!(journey.observe(TICKET).await.1, "ok");
    let exhausted = journey.deliveries(TICKET).await;
    let exhausted = exhausted.iter().find(|d| d.status == "pending").unwrap().id;
    sqlx::query(
        "UPDATE human_notification_deliveries SET attempts=8,lease_expires_at=now()-interval '1 second'
         WHERE id=$1",
    )
    .bind(exhausted)
    .execute(&journey.pool)
    .await
    .unwrap();
    journey.deliver_all_mail().await;
    assert_eq!(
        journey.capture.attempts(),
        5,
        "an exhausted delivery is not sent again"
    );
    let exhausted_row = journey.deliveries(TICKET).await;
    let exhausted_row = exhausted_row.iter().find(|d| d.id == exhausted).unwrap();
    assert_eq!(
        (
            exhausted_row.status.as_str(),
            exhausted_row.attempts,
            exhausted_row.error_code.as_deref()
        ),
        ("failed", 8, Some("MAIL_ATTEMPTS_EXHAUSTED"))
    );
    // No outage advanced the lifecycle or answered either gate.
    assert!(!journey.lifecycle_for(TICKET).await.merge_ready("abc"));
    assert_eq!(journey.requests(BLOCKER).await[0].status, "pending");
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL"]
async fn stale_requests_and_replayed_responses_never_advance_or_merge() {
    let db = TestDb::new().await.unwrap();
    db.migrate().await.unwrap();
    let journey = Journey::new(&db, "stale", OWNER + 1).await;
    let owner = format!("Bearer {}", journey.owner_token);
    let gate = at_submit_gate();
    let request = at_gate(&journey).await;

    // The agent moved on (new plan revision) before the human answered.
    let mut moved = gate.clone();
    step(
        &mut moved,
        "forge",
        Event::Move {
            phase: Phase::Building,
            head: None,
        },
    );
    journey.set_lifecycle_for(TICKET, &moved).await;
    let stale = journey.decide(&owner, request, "approve", "").await;
    assert_eq!(
        (stale.0, stale.1["error"]["code"].as_str()),
        (StatusCode::CONFLICT, Some("ACTION_STALE"))
    );
    assert!(journey.handoff(request).await.is_none());
    let decisions: i64 = sqlx::query_scalar("SELECT count(*) FROM human_action_decisions")
        .fetch_one(&journey.pool)
        .await
        .unwrap();
    assert_eq!(decisions, 0);

    // The unsent email for the stale request is never dispatched.
    assert_eq!(journey.observe(TICKET).await.1, "ok");
    assert_eq!(journey.requests(TICKET).await[0].status, "superseded");
    journey.deliver_all_mail().await;
    assert_eq!(
        delivery_states(&journey, TICKET).await,
        [("cancelled".into(), 0, None)]
    );
    assert!(journey.capture.captured().is_empty());

    // A changed PR head opens a new request. The old email cannot answer it.
    let new_gate = rework_to_new_gate(&journey, TICKET).await;
    assert_eq!(journey.observe(TICKET).await.1, "ok");
    let current = pending(&journey, TICKET, "submit_approval").await;
    assert_ne!(current, request);
    let old = journey.decide(&owner, request, "approve", "").await;
    assert_eq!(old.0, StatusCode::CONFLICT);
    assert_eq!(old.1["error"]["code"], "ACTION_EXPIRED");
    assert_eq!(journey.requests(TICKET).await[0].status, "superseded");
    journey.deliver_all_mail().await;
    assert_eq!(journey.capture.captured().len(), 1);

    // A rejection is accepted, but the lifecycle changes before Nexus reads
    // it. The handoff is superseded and the answer is never applied.
    let accepted = journey
        .decide(&owner, current, "reject", "Rework before merge")
        .await;
    assert_eq!(accepted.0, StatusCode::OK);
    let mut advanced = new_gate.clone();
    step(&mut advanced, "forge", Event::Pr { number: 43 });
    journey.set_lifecycle_for(TICKET, &advanced).await;
    assert!(
        openflows_manager::human_handoffs::deliver_one(&journey.state)
            .await
            .unwrap()
    );
    let handoff = journey.handoff(current).await.unwrap();
    assert_eq!(
        (handoff.status.as_str(), handoff.delivered_chat_id.as_ref()),
        ("superseded", None)
    );
    let (_, advice) = journey.nexus_decisions(TICKET).await;
    assert!(
        advice
            .iter()
            .any(|a| a["request_id"] == current.to_string()),
        "the decision record is durable"
    );
    assert!(journey
        .nexus_apply_rejection(TICKET, current)
        .await
        .is_none());
    let after = journey.lifecycle_for(TICKET).await;
    assert_eq!(after.version, advanced.version);
    assert_eq!(
        after.phase,
        Phase::Submit,
        "a stale answer does not move the lifecycle"
    );
    assert!(after.pr_human.is_none() && !after.merge_ready("def"));
    // Acknowledging a superseded handoff does not resurrect it.
    let decision = journey.requests(TICKET).await;
    let decision = decision
        .iter()
        .find(|r| r.id == current)
        .unwrap()
        .decision_id
        .unwrap();
    journey.nexus_acknowledge(TICKET, &[decision]).await;
    assert_eq!(journey.handoff(current).await.unwrap().status, "superseded");
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL"]
async fn concurrent_decisions_accept_exactly_one() {
    let db = TestDb::new().await.unwrap();
    db.migrate().await.unwrap();
    let journey = Journey::new(&db, "concurrent", OWNER + 2).await;
    let (admin, admin_token) = journey.add_admin(OWNER + 3).await;
    assert_ne!(admin, journey.owner.0);
    let request = at_gate(&journey).await;
    let owner = format!("Bearer {}", journey.owner_token);
    let admin = format!("Bearer {admin_token}");
    let (a, b) = tokio::join!(
        journey.decide(&owner, request, "approve", ""),
        journey.decide(&admin, request, "reject", "Not ready"),
    );
    let statuses: std::collections::BTreeSet<u16> =
        [a.0.as_u16(), b.0.as_u16()].into_iter().collect();
    assert_eq!(statuses, [200, 409].into_iter().collect());
    let loser = if a.0 == StatusCode::CONFLICT { &a } else { &b };
    assert_eq!(loser.1["error"]["code"], "ACTION_STALE");
    let decisions: i64 =
        sqlx::query_scalar("SELECT count(*) FROM human_action_decisions WHERE request_id=$1")
            .bind(request)
            .fetch_one(&journey.pool)
            .await
            .unwrap();
    assert_eq!(decisions, 1);
    let handoffs: i64 =
        sqlx::query_scalar("SELECT count(*) FROM human_action_handoffs WHERE request_id=$1")
            .bind(request)
            .fetch_one(&journey.pool)
            .await
            .unwrap();
    assert_eq!(handoffs, 1);
    let row = journey.requests(TICKET).await;
    assert_eq!(row[0].status, "resolved");
    assert!(!journey.lifecycle_for(TICKET).await.merge_ready("abc"));
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL"]
async fn revoked_membership_stops_mail_and_decisions_but_keeps_the_gate() {
    let db = TestDb::new().await.unwrap();
    db.migrate().await.unwrap();
    let journey = Journey::new(&db, "revoked", OWNER + 4).await;
    let (admin, admin_token) = journey.add_admin(OWNER + 5).await;
    let owner = format!("Bearer {}", journey.owner_token);
    // The removed member is the explicit primary recipient.
    let settings = journey
        .call(
            Method::PATCH,
            &format!(
                "/api/v1/organizations/{}/tenants/{}/notifications",
                journey.org, journey.tenant
            ),
            Some(&owner),
            Some(serde_json::json!({"mode": "autopilot", "primary_user_id": admin})),
        )
        .await;
    assert_eq!(settings.0, StatusCode::OK);
    assert_eq!(settings.1["primary_user_id"], admin.to_string());
    let request = at_gate(&journey).await;
    assert_eq!(journey.deliveries(TICKET).await[0].recipient_user_id, admin);

    // Membership is revoked through the real endpoint.
    let removed = journey
        .call(
            Method::DELETE,
            &format!("/api/v1/organizations/{}/members/{admin}", journey.org),
            Some(&owner),
            None,
        )
        .await
        .0;
    assert_eq!(removed, StatusCode::NO_CONTENT);
    journey.deliver_all_mail().await;
    assert_eq!(
        delivery_states(&journey, TICKET).await,
        [("cancelled".into(), 1, Some("RECIPIENT_INELIGIBLE".into()))]
    );
    assert!(journey.capture.captured().is_empty());
    assert_eq!(
        journey.requests(TICKET).await[0].status,
        "pending",
        "no email is no approval"
    );

    // The removed member can neither see nor answer the request.
    let removed = format!("Bearer {admin_token}");
    let path = journey.action_path(request);
    // Membership, not the signed-in identity, decides: both are refused.
    let seen = journey
        .call(Method::GET, &path, Some(&removed), None)
        .await
        .0;
    let answered = journey.decide(&removed, request, "approve", "").await.0;
    assert!(
        seen == StatusCode::NOT_FOUND || seen == StatusCode::FORBIDDEN,
        "{seen}"
    );
    assert!(
        answered == StatusCode::NOT_FOUND || answered == StatusCode::FORBIDDEN,
        "{answered}"
    );
    assert_eq!(journey.requests(TICKET).await[0].status, "pending");
    // An remaining admin still can.
    let (status, page) = journey.call(Method::GET, &path, Some(&owner), None).await;
    assert_eq!(
        (status, page["status"].as_str()),
        (StatusCode::OK, Some("pending"))
    );
    let decided = journey.decide(&owner, request, "approve", "").await;
    assert_eq!(decided.0, StatusCode::OK);
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL"]
async fn cross_tenant_and_cross_principal_access_is_denied() {
    let db = TestDb::new().await.unwrap();
    db.migrate().await.unwrap();
    let a = Journey::new(&db, "tenant-a", OWNER + 6).await;
    let b = Journey::new(&db, "tenant-b", OWNER + 7).await;
    let request = at_gate(&a).await;
    a.deliver_all_mail().await;
    let email = a.capture.captured();
    assert!(email[0].contains(&format!("/o/tenant-a/actions/{request}")));
    let outsider = format!("Bearer {}", b.owner_token);

    // Tenant B's admin follows the link or calls the API of tenant A.
    for (method, suffix, body) in [
        (Method::GET, "", None),
        (
            Method::POST,
            "/decisions",
            Some(serde_json::json!({"action":"approve"})),
        ),
    ] {
        let response = a
            .call(
                method.clone(),
                &format!("{}{suffix}", a.action_path(request)),
                Some(&outsider),
                body,
            )
            .await;
        assert_eq!(response.0, StatusCode::NOT_FOUND, "{suffix}");
    }
    assert_eq!(
        journey_decisions(&a, request).await,
        0,
        "nothing was accepted for A"
    );
    // The same organization, but a tenant the request does not belong to.
    let wrong_tenant = format!(
        "/api/v1/organizations/{}/tenants/{}/human-actions/{request}",
        a.org, b.tenant
    );
    let owner = format!("Bearer {}", a.owner_token);
    assert_eq!(
        a.call(Method::GET, &wrong_tenant, Some(&owner), None)
            .await
            .0,
        StatusCode::NOT_FOUND
    );
    // A runtime credential is not a human session, and the reverse.
    let nexus = format!("Bearer {}", a.nexus_bearer);
    let forge = format!("Bearer {}", a.forge_bearer);
    let human = format!("Bearer {}", a.owner_token);
    let reconcile = "/api/v1/runtime/human-actions/reconcile";
    let decisions = "/api/v1/runtime/human-actions/decisions?ticket_id=T-663-f";
    assert_eq!(
        a.call(Method::GET, &a.action_path(request), Some(&nexus), None)
            .await
            .0,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        a.decide(&nexus, request, "approve", "").await.0,
        StatusCode::UNAUTHORIZED
    );
    let (status, body) = a.call(Method::GET, decisions, Some(&human), None).await;
    assert_eq!(
        status,
        StatusCode::UNAUTHORIZED,
        "a human session is not a runtime: {body}"
    );
    // With a well-formed fact, so only the credential can be the reason.
    let fact = observation(&at_submit_gate(), TICKET, &a.tenant.to_string());
    let (status, body) = a
        .call(Method::POST, reconcile, Some(&human), Some(fact.clone()))
        .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
    // Only Nexus may observe or read advice; another workspace role may not.
    let (status, _) = a
        .call(Method::POST, reconcile, Some(&forge), Some(fact))
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(
        a.call(Method::GET, decisions, Some(&forge), None).await.0,
        StatusCode::FORBIDDEN
    );
    assert!(a
        .call(Method::GET, decisions, None, None)
        .await
        .0
        .is_client_error());
    // A tenant's runtime cannot carry another tenant's identity in a fact.
    let other = observation(&at_submit_gate(), "T-1", &b.tenant.to_string());
    // The request is refused as invalid, and no tenant is changed by it.
    assert_eq!(
        a.nexus_post(reconcile, other).await.0,
        StatusCode::UNPROCESSABLE_ENTITY
    );
    assert!(b.requests("T-1").await.is_empty() && a.requests("T-1").await.is_empty());
    // Observing a ticket id creates state only in the runtime's own tenant.
    let foreign_ticket = observation(&at_submit_gate(), "T-663-f", &a.tenant.to_string());
    assert_eq!(
        a.nexus_post(reconcile, foreign_ticket).await.0,
        StatusCode::OK
    );
    assert!(b.requests("T-663-f").await.is_empty());
    assert_eq!(
        a.requests(TICKET).await.len(),
        1,
        "the same gate is not duplicated"
    );
}

async fn journey_decisions(journey: &Journey, request: Uuid) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM human_action_decisions WHERE request_id=$1")
        .bind(request)
        .fetch_one(&journey.pool)
        .await
        .unwrap()
}

/// A local Coder stand-in. On failure it echoes the caller's bearer token in
/// the error body, as a chatty provider might, so a leak into logs would show.
#[derive(Default)]
struct MockCoder {
    fail: std::sync::atomic::AtomicBool,
    posts: std::sync::Mutex<Vec<serde_json::Value>>,
    seen_credentials: std::sync::Mutex<Vec<String>>,
}

async fn coder_me() -> axum::Json<serde_json::Value> {
    axum::Json(serde_json::json!({"id": "owner-coder"}))
}

async fn coder_history(
    axum::extract::State(mock): axum::extract::State<std::sync::Arc<MockCoder>>,
) -> axum::Json<serde_json::Value> {
    let _ = mock;
    axum::Json(serde_json::json!({"messages": []}))
}

async fn coder_send(
    axum::extract::State(mock): axum::extract::State<std::sync::Arc<MockCoder>>,
    headers: axum::http::HeaderMap,
    axum::Json(body): axum::Json<serde_json::Value>,
) -> (StatusCode, axum::Json<serde_json::Value>) {
    let credential = headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .to_owned();
    mock.seen_credentials
        .lock()
        .unwrap()
        .push(credential.clone());
    mock.posts.lock().unwrap().push(body);
    if mock.fail.load(std::sync::atomic::Ordering::SeqCst) {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            axum::Json(
                serde_json::json!({"error": format!("provider rejected credential {credential}") }),
            ),
        );
    }
    (
        StatusCode::OK,
        axum::Json(serde_json::json!({"message": {"id": 1}})),
    )
}

#[derive(Clone)]
struct LogBuffer(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);

impl std::io::Write for LogBuffer {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Restores the process environment when the test ends, even on failure.
struct RestoreEnv(Vec<(String, Option<std::ffi::OsString>)>);

impl Drop for RestoreEnv {
    fn drop(&mut self) {
        for (key, value) in &self.0 {
            match value {
                Some(value) => std::env::set_var(key, value),
                None => std::env::remove_var(key),
            }
        }
    }
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL"]
async fn secrets_and_provider_errors_stay_out_of_email_logs_and_records() {
    // The deterministic suite never configures a mail provider.
    for key in [
        "OPENFLOWS_MAIL_HOST",
        "OPENFLOWS_MAIL_CREDENTIALS_REF",
        "OPENFLOWS_MAIL_USERNAME",
    ] {
        assert!(std::env::var_os(key).is_none(), "{key} must not be set");
    }
    assert_ne!(
        std::env::var("OPENFLOWS_MAIL_TRANSPORT").as_deref(),
        Ok("smtp")
    );

    let db = TestDb::new().await.unwrap();
    db.migrate().await.unwrap();
    let journey = Journey::new(&db, "secrets", OWNER + 8).await;
    let owner = format!("Bearer {}", journey.owner_token);

    // Capture every log line written while the journey runs.
    let logs = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let logs_for_writer = logs.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_ansi(false)
        .with_max_level(tracing::Level::TRACE)
        .with_writer(move || LogBuffer(logs_for_writer.clone()))
        .finish();
    let log_guard = tracing::subscriber::set_default(subscriber);

    // A mail provider failure is logged by code, never by provider text.
    let request = at_gate(&journey).await;
    let _ = request;
    journey
        .capture
        .failures
        .lock()
        .unwrap()
        .push_back(SendFailure::Transient);
    journey.mail.run_once().await.unwrap();

    // A blocker answer is handed to FORGE. Coder fails with a body that
    // echoes the credential it was given.
    journey
        .set_lifecycle_for(BLOCKER, &at_external_blocker())
        .await;
    assert_eq!(journey.observe(BLOCKER).await.1, "ok");
    journey.deliver_all_mail().await;
    let blocker = pending(&journey, BLOCKER, "resolve_blocker").await;
    let answered = journey
        .decide(
            &owner,
            blocker,
            "answer",
            "Rotate the <staging> credentials first",
        )
        .await;
    assert_eq!(answered.0, StatusCode::OK);
    let stored = journey.handoff(blocker).await.unwrap();
    assert_eq!(
        stored.guidance, "Rotate the ‹staging› credentials first",
        "markup is neutralised"
    );
    assert_eq!(stored.role, "forge");

    let mock = std::sync::Arc::new(MockCoder::default());
    mock.fail.store(true, std::sync::atomic::Ordering::SeqCst);
    let coder = axum::Router::new()
        .route("/api/v2/users/me", axum::routing::get(coder_me))
        .route(
            "/api/v2/chats/{chat}/messages",
            axum::routing::get(coder_history).post(coder_send),
        )
        .with_state(mock.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let coder_url = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, coder).await.unwrap() });
    let operator = "secrets-test-operator-token";
    let env = RestoreEnv(
        [
            "CODER_URL",
            "OPENFLOWS_CONNECTED_LOCAL_ENABLED",
            "OPENFLOWS_CODER_OPERATOR_TOKEN_REF",
        ]
        .into_iter()
        .map(|key| (key.to_owned(), std::env::var_os(key)))
        .collect(),
    );
    std::env::set_var("CODER_URL", &coder_url);
    std::env::set_var("OPENFLOWS_CONNECTED_LOCAL_ENABLED", "true");
    std::env::set_var("OPENFLOWS_CODER_OPERATOR_TOKEN_REF", operator);
    journey
        .services
        .secret_provider
        .put(operator, b"operator-canary")
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO coder_user_links(user_id,coder_url,coder_user_id) VALUES($1,$2,'owner-coder')",
    )
    .bind(journey.owner.0)
    .bind(&coder_url)
    .execute(&journey.pool)
    .await
    .unwrap();
    sqlx::query("UPDATE tenants SET owner_user_id=$2 WHERE id=$1")
        .bind(journey.tenant)
        .bind(journey.owner.0)
        .execute(&journey.pool)
        .await
        .unwrap();
    let workspace = Uuid::new_v4();
    let chat = Uuid::new_v4().to_string();
    sqlx::query(
        "INSERT INTO workspaces
         (id,organization_id,tenant_id,role,slot,ticket_id,coder_workspace_id,desired_state,observed_state)
         VALUES ($1,$2,$3,'forge',2,$4,'secrets-forge','running','running')",
    )
    .bind(workspace)
    .bind(journey.org)
    .bind(journey.tenant)
    .bind(BLOCKER)
    .execute(&journey.pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO runtime_chats(workspace_id,ticket_id,coder_workspace_id,coder_chat_id)
         VALUES ($1,$2,'secrets-forge',$3)",
    )
    .bind(workspace)
    .bind(BLOCKER)
    .bind(&chat)
    .execute(&journey.pool)
    .await
    .unwrap();

    // Provider outage: the handoff is retried, and only a code is recorded.
    assert!(
        openflows_manager::human_handoffs::deliver_one(&journey.state)
            .await
            .unwrap()
    );
    let failed = journey.handoff(blocker).await.unwrap();
    assert_eq!(
        (
            failed.status.as_str(),
            failed.attempts,
            failed.last_error.as_deref()
        ),
        ("pending", 1, Some("coder_chat_unavailable"))
    );
    let credential = mock.seen_credentials.lock().unwrap()[0].clone();
    assert!(
        credential.starts_with("Bearer "),
        "the stand-in saw a real credential"
    );

    // The provider recovers and the sanitized answer reaches the agent once.
    mock.fail.store(false, std::sync::atomic::Ordering::SeqCst);
    sqlx::query("UPDATE human_action_handoffs SET retry_at=now() WHERE request_id=$1")
        .bind(blocker)
        .execute(&journey.pool)
        .await
        .unwrap();
    assert!(
        openflows_manager::human_handoffs::deliver_one(&journey.state)
            .await
            .unwrap()
    );
    assert_eq!(journey.handoff(blocker).await.unwrap().status, "delivered");
    // One failing send during the outage, one after recovery.
    let message;
    let recovered;
    {
        let posts = mock.posts.lock().unwrap();
        assert_eq!(posts.len(), 2);
        message = posts[0].to_string();
        recovered = posts[1].to_string();
    }
    server.abort();
    drop(log_guard);

    // Header injection through a ticket id is neutralised in email.
    let injected = "T-663-f\r\nBcc: attacker@example.test";
    journey.set_lifecycle_for(injected, &at_submit_gate()).await;
    assert_eq!(journey.observe(injected).await.1, "ok");
    journey.deliver_all_mail().await;
    let emails = journey.capture.captured().join("\n");
    // CRLF in a ticket id is stripped, so it cannot forge a header line.
    assert!(
        !emails.lines().any(|line| line.starts_with("Bcc:")),
        "{emails}"
    );
    assert!(!emails.contains("\r\nBcc:"), "{emails}");
    assert!(!emails.contains("\r\n\r\nT-663-f\r\n"));

    let canaries = [
        journey.owner_token.clone(),
        journey.nexus_bearer.clone(),
        journey.forge_bearer.clone(),
        credential.trim_start_matches("Bearer ").to_owned(),
        "operator-canary".to_owned(),
    ];
    let logs = String::from_utf8(logs.lock().unwrap().clone()).unwrap();
    assert!(
        logs.contains("coder_chat_unavailable"),
        "outcome codes are logged"
    );
    assert!(logs.contains("MAIL_TEMPORARY_FAILURE"));
    let mut records = String::new();
    for (table, column) in [
        ("human_action_requests", "organization_id"),
        ("human_action_decisions", "organization_id"),
        ("human_action_handoffs", "organization_id"),
        ("human_notification_deliveries", "organization_id"),
        ("audit_events", "organization_id"),
    ] {
        let text: Option<String> = sqlx::query_scalar(&format!(
            "SELECT string_agg(row_to_json(t)::text,' ') FROM {table} t WHERE {column}=$1"
        ))
        .bind(journey.org)
        .fetch_one(&journey.pool)
        .await
        .unwrap();
        records.push_str(&text.unwrap_or_default());
    }
    // Attempts key off deliveries and live only in this test database.
    records.push_str(&sqlx::query_scalar::<_, String>(
        "SELECT COALESCE(string_agg(row_to_json(t)::text,' '),'') FROM human_notification_attempts t",
    )
    .fetch_one(&journey.pool)
    .await
    .unwrap());
    assert!(records.contains("‹staging›"), "records were read");
    for canary in &canaries {
        assert!(!canary.is_empty(), "canary must not be empty");
        assert!(!logs.contains(canary), "credential leaked into logs");
        assert!(!emails.contains(canary), "credential in email");
        assert!(!records.contains(canary), "credential in records");
        assert!(!message.contains(canary), "credential in agent message");
    }
    assert!(!message.contains("<staging>"));
    assert!(recovered.contains("‹staging›") && !recovered.contains("<staging>"));
    drop(env);
}
