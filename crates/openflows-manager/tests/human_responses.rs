mod common;

use axum::body::{to_bytes, Body};
use axum::extract::{Query, State};
use axum::http::{header, Request, StatusCode};
use axum::routing::get;
use axum::{Json, Router};
use common::{
    insert_connection, insert_organization_with_owner, insert_repository, insert_running_tenant,
    TestDb,
};
use openflows_manager::human_actions::{reconcile, CurrentAction, ObservedFact};
use openflows_manager::id::{OrganizationId, TenantId};
use pocketflow_core::SharedStore;
use std::sync::{Arc, Mutex};
use tower::ServiceExt;

#[derive(Default)]
struct MockCoder {
    messages: Mutex<Vec<serde_json::Value>>,
    posts: Mutex<usize>,
    /// One `limit=… after_id=…` entry per history read.
    gets: Mutex<Vec<String>>,
}

async fn mock_coder_messages(
    State(mock): State<Arc<MockCoder>>,
    Query(query): Query<std::collections::HashMap<String, String>>,
) -> Json<serde_json::Value> {
    mock.gets.lock().unwrap().push(format!(
        "limit={:?} after_id={:?}",
        query.get("limit"),
        query.get("after_id")
    ));
    let messages = mock.messages.lock().unwrap();
    let page: Vec<_> = if let Some(after) = query.get("after_id") {
        let after = after.parse::<u64>().unwrap_or(0);
        messages
            .iter()
            .filter(|message| message["id"].as_u64().unwrap_or(0) > after)
            .take(200)
            .cloned()
            .collect()
    } else {
        messages.iter().rev().take(200).cloned().collect()
    };
    Json(serde_json::json!({"messages":page}))
}

async fn mock_coder_send(
    State(mock): State<Arc<MockCoder>>,
    Json(body): Json<serde_json::Value>,
) -> Json<serde_json::Value> {
    let mut messages = mock.messages.lock().unwrap();
    let message = serde_json::json!({
        "id": messages.len() + 1,
        "role": "user",
        "content": body["content"],
    });
    messages.push(message.clone());
    *mock.posts.lock().unwrap() += 1;
    Json(serde_json::json!({"message":message}))
}

/// Run the handoff worker until no row is due. Each pass reconciles one row,
/// including rows owned by Nexus that only need closing.
async fn drain_due_handoffs(state: &openflows_manager::server::AppState) {
    let mut passes = 0;
    while openflows_manager::human_handoffs::deliver_one(state)
        .await
        .unwrap()
    {
        passes += 1;
        assert!(passes < 10, "handoff worker did not drain");
    }
}

fn post(path: &str, token: &str, body: &str) -> Request<Body> {
    Request::builder()
        .method("POST")
        .uri(path)
        .header(header::AUTHORIZATION, format!("Bearer {token}"))
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body.to_owned()))
        .unwrap()
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL"]
async fn concurrent_submission_is_single_and_stale_head_is_rejected() {
    let db = TestDb::new().await.unwrap();
    db.migrate().await.unwrap();
    let github = Arc::new(common::FixtureGithubAuth::new(common::FixtureUser {
        id: 661,
        login: "response-owner".into(),
        display_name: "Owner".into(),
    }));
    let services = common::services_with_auth(
        openflows_manager::db::Db::from_pool(db.pool().clone()),
        github,
        "http://localhost:3000",
    );
    let token = common::login_as_user(&services, 661, "response-owner").await;
    let owner = services
        .users
        .find_by_provider_subject("github", "661")
        .await
        .unwrap()
        .unwrap()
        .0;
    let org = insert_organization_with_owner(db.pool(), "human-responses", owner.0)
        .await
        .unwrap();
    let connection = insert_connection(db.pool(), org, 99101).await.unwrap();
    insert_repository(db.pool(), org, connection, 99102, "example/responses")
        .await
        .unwrap();
    let tenant = insert_running_tenant(db.pool(), org, connection, 99102, "responses")
        .await
        .unwrap();
    let store = SharedStore::new_in_memory_with_tenant(tenant.to_string());
    let lifecycle = config::lifecycle::Lifecycle {
        phase: config::lifecycle::Phase::Submit,
        version: 10,
        revision: 2,
        review_round: 3,
        head: Some("abc".into()),
        pr_number: Some(42),
        ..Default::default()
    };
    store
        .set_typed("ticket:ticket-1:status", &lifecycle)
        .await
        .unwrap();
    let state = openflows_manager::server::AppState::with_services(
        store.clone(),
        Arc::new(common::OkProbe),
        services.clone(),
        openflows_manager::config::local_test_config(),
    );
    let router = openflows_manager::server::create_router(state.clone());
    let fact = ObservedFact {
        organization_id: OrganizationId::from_uuid(org),
        tenant_id: TenantId::from_uuid(tenant),
        ticket_id: "ticket-1".into(),
        source: "lifecycle".into(),
        source_version: 10,
        source_key: "state-10".into(),
        terminal: false,
        action: Some(CurrentAction {
            event_key: "intervention:v1:test-response".into(),
            action_kind: "submit_approval".into(),
            artifact_key: "2/3/abc/42".into(),
            assignment_key: "tenant_reviewers".into(),
            phase: "submit".into(),
            revision: 2,
            review_round: 3,
            tested_head: Some("abc".into()),
            pr_number: Some(42),
        }),
    };
    reconcile(db.pool(), &fact).await.unwrap();
    let request: uuid::Uuid =
        sqlx::query_scalar("SELECT id FROM human_action_requests WHERE tenant_id=$1")
            .bind(tenant)
            .fetch_one(db.pool())
            .await
            .unwrap();
    let path =
        format!("/api/v1/organizations/{org}/tenants/{tenant}/human-actions/{request}/decisions");
    let wrong_tenant = format!(
        "/api/v1/organizations/{org}/tenants/{}/human-actions/{request}/decisions",
        uuid::Uuid::new_v4()
    );
    assert_eq!(
        router
            .clone()
            .oneshot(post(
                &wrong_tenant,
                &token,
                r#"{"action":"reject","rationale":"fix"}"#
            ))
            .await
            .unwrap()
            .status(),
        StatusCode::NOT_FOUND
    );
    let unauthenticated = Request::builder()
        .method("GET")
        .uri(path.trim_end_matches("/decisions"))
        .body(Body::empty())
        .unwrap();
    assert_eq!(
        router
            .clone()
            .oneshot(unauthenticated)
            .await
            .unwrap()
            .status(),
        StatusCode::UNAUTHORIZED
    );
    let browser = services
        .sessions
        .create_browser_session(owner)
        .await
        .unwrap();
    let csrf_missing = Request::builder()
        .method("POST")
        .uri(&path)
        .header(
            header::COOKIE,
            format!("of_session={}", browser.access_token),
        )
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(r#"{"action":"reject","rationale":"fix"}"#))
        .unwrap();
    assert_eq!(
        router.clone().oneshot(csrf_missing).await.unwrap().status(),
        StatusCode::UNAUTHORIZED
    );
    let viewer_token = common::login_as_user(&services, 662, "response-viewer").await;
    let viewer = services
        .users
        .find_by_provider_subject("github", "662")
        .await
        .unwrap()
        .unwrap()
        .0;
    sqlx::query("INSERT INTO memberships (organization_id,user_id,role,status) VALUES ($1,$2,'viewer','active')")
        .bind(org).bind(viewer.0).execute(db.pool()).await.unwrap();
    assert_eq!(
        router
            .clone()
            .oneshot(post(
                &path,
                &viewer_token,
                r#"{"action":"reject","rationale":"fix"}"#
            ))
            .await
            .unwrap()
            .status(),
        StatusCode::FORBIDDEN
    );
    let body = r#"{"action":"reject","rationale":"Please fix the tests"}"#;
    let (a, b) = tokio::join!(
        router.clone().oneshot(post(&path, &token, body)),
        router.clone().oneshot(post(&path, &token, body))
    );
    assert_eq!(a.unwrap().status(), StatusCode::OK);
    assert_eq!(b.unwrap().status(), StatusCode::OK);
    let count: i64 =
        sqlx::query_scalar("SELECT count(*) FROM human_action_decisions WHERE request_id=$1")
            .bind(request)
            .fetch_one(db.pool())
            .await
            .unwrap();
    assert_eq!(count, 1);
    let conflict = router
        .clone()
        .oneshot(post(&path, &token, r#"{"action":"approve"}"#))
        .await
        .unwrap();
    assert_eq!(conflict.status(), StatusCode::CONFLICT);
    let body: serde_json::Value =
        serde_json::from_slice(&to_bytes(conflict.into_body(), usize::MAX).await.unwrap()).unwrap();
    assert_eq!(body["error"]["code"], "ACTION_STALE");

    let mut newer = fact.clone();
    newer.source_version = 11;
    newer.source_key = "state-11".into();
    newer.action.as_mut().unwrap().artifact_key = "2/3/def/42".into();
    newer.action.as_mut().unwrap().event_key = "intervention:v1:test-response-new".into();
    newer.action.as_mut().unwrap().tested_head = Some("def".into());
    reconcile(db.pool(), &newer).await.unwrap();
    let newer_request: uuid::Uuid = sqlx::query_scalar(
        "SELECT id FROM human_action_requests WHERE tenant_id=$1 AND source_version=11",
    )
    .bind(tenant)
    .fetch_one(db.pool())
    .await
    .unwrap();
    let stale_path = format!(
        "/api/v1/organizations/{org}/tenants/{tenant}/human-actions/{newer_request}/decisions"
    );
    assert_eq!(
        router
            .clone()
            .oneshot(post(&stale_path, &token, r#"{"action":"approve"}"#))
            .await
            .unwrap()
            .status(),
        StatusCode::CONFLICT
    );

    let blocked = config::lifecycle::Lifecycle {
        phase: config::lifecycle::Phase::Blocked,
        version: 12,
        role: "sentinel".into(),
        revision: 2,
        review_round: 3,
        head: Some("abc".into()),
        pr_number: Some(42),
        ..Default::default()
    };
    store
        .set_typed("ticket:ticket-1:status", &blocked)
        .await
        .unwrap();
    let mut blocker = fact.clone();
    blocker.source_version = 12;
    blocker.source_key = "state-12".into();
    blocker.action.as_mut().unwrap().event_key = "intervention:v1:blocker".into();
    blocker.action.as_mut().unwrap().action_kind = "resolve_blocker".into();
    blocker.action.as_mut().unwrap().artifact_key = "blocked/12/external".into();
    blocker.action.as_mut().unwrap().assignment_key = "tenant_operators".into();
    blocker.action.as_mut().unwrap().phase = "blocked".into();
    reconcile(db.pool(), &blocker).await.unwrap();
    let blocker_request: uuid::Uuid = sqlx::query_scalar(
        "SELECT id FROM human_action_requests WHERE tenant_id=$1 AND source_version=12",
    )
    .bind(tenant)
    .fetch_one(db.pool())
    .await
    .unwrap();
    let blocker_path = format!(
        "/api/v1/organizations/{org}/tenants/{tenant}/human-actions/{blocker_request}/decisions"
    );
    let answer = r#"{"action":"answer","rationale":"Use the approved endpoint"}"#;
    assert_eq!(
        router
            .clone()
            .oneshot(post(&blocker_path, &token, answer))
            .await
            .unwrap()
            .status(),
        StatusCode::OK
    );
    let handoff: (String, String, String) = sqlx::query_as(
        "SELECT role,status,guidance FROM human_action_handoffs WHERE request_id=$1",
    )
    .bind(blocker_request)
    .fetch_one(db.pool())
    .await
    .unwrap();
    assert_eq!(
        handoff,
        (
            "forge".into(),
            "pending".into(),
            "Use the approved endpoint".into()
        )
    );
    let detail = router
        .clone()
        .oneshot(
            Request::builder()
                .uri(blocker_path.trim_end_matches("/decisions"))
                .header(header::AUTHORIZATION, format!("Bearer {token}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let detail: serde_json::Value =
        serde_json::from_slice(&to_bytes(detail.into_body(), usize::MAX).await.unwrap()).unwrap();
    assert_eq!(detail["handoff_status"], "pending");
    drain_due_handoffs(&state).await;
    let retry: (i32, String) =
        sqlx::query_as("SELECT attempts,last_error FROM human_action_handoffs WHERE request_id=$1")
            .bind(blocker_request)
            .fetch_one(db.pool())
            .await
            .unwrap();
    assert_eq!(retry, (1, "current_worker_unavailable".into()));
    let workspace = uuid::Uuid::new_v4();
    sqlx::query(
        "INSERT INTO workspaces
         (id,organization_id,tenant_id,role,slot,ticket_id,coder_workspace_id,desired_state,observed_state)
         VALUES ($1,$2,$3,'forge',1,'ticket-1','replacement','running','running')",
    )
    .bind(workspace)
    .bind(org)
    .bind(tenant)
    .execute(db.pool())
    .await
    .unwrap();
    let chat_id = uuid::Uuid::new_v4().to_string();
    sqlx::query(
        "INSERT INTO runtime_chats(workspace_id,ticket_id,coder_workspace_id,coder_chat_id)
         VALUES ($1,'ticket-1','superseded',$2)",
    )
    .bind(workspace)
    .bind(&chat_id)
    .execute(db.pool())
    .await
    .unwrap();
    sqlx::query("UPDATE human_action_handoffs SET retry_at=now() WHERE request_id=$1")
        .bind(blocker_request)
        .execute(db.pool())
        .await
        .unwrap();
    drain_due_handoffs(&state).await;
    let attempts: i32 =
        sqlx::query_scalar("SELECT attempts FROM human_action_handoffs WHERE request_id=$1")
            .bind(blocker_request)
            .fetch_one(db.pool())
            .await
            .unwrap();
    assert_eq!(attempts, 2);
    // A valid current worker must receive the response exactly once. Simulate
    // an interrupted receipt commit and place the marker past the first page.
    let mock = Arc::new(MockCoder::default());
    let coder = Router::new()
        .route(
            "/api/v2/users/me",
            get(|| async { Json(serde_json::json!({"id":"owner-coder"})) }),
        )
        .route(
            "/api/v2/chats/{chat}/messages",
            get(mock_coder_messages).post(mock_coder_send),
        )
        .with_state(mock.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let coder_url = format!("http://{}", listener.local_addr().unwrap());
    let mock_server = tokio::spawn(async move { axum::serve(listener, coder).await.unwrap() });
    let original_coder_url = std::env::var_os("CODER_URL");
    let original_local = std::env::var_os("OPENFLOWS_CONNECTED_LOCAL_ENABLED");
    let original_token_ref = std::env::var_os("OPENFLOWS_CODER_OPERATOR_TOKEN_REF");
    std::env::set_var("CODER_URL", &coder_url);
    std::env::set_var("OPENFLOWS_CONNECTED_LOCAL_ENABLED", "true");
    std::env::set_var(
        "OPENFLOWS_CODER_OPERATOR_TOKEN_REF",
        "human-response-test-token",
    );
    services
        .secret_provider
        .put("human-response-test-token", b"token")
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO coder_user_links(user_id,coder_url,coder_user_id) VALUES($1,$2,'owner-coder')",
    )
    .bind(owner.0)
    .bind(&coder_url)
    .execute(db.pool())
    .await
    .unwrap();
    sqlx::query("UPDATE runtime_chats SET coder_workspace_id='replacement' WHERE coder_chat_id=$1")
        .bind(&chat_id)
        .execute(db.pool())
        .await
        .unwrap();
    sqlx::query("UPDATE tenants SET owner_user_id=$2 WHERE id=$1")
        .bind(tenant)
        .bind(owner.0)
        .execute(db.pool())
        .await
        .unwrap();
    sqlx::query("UPDATE human_action_handoffs SET retry_at=now() WHERE request_id=$1")
        .bind(blocker_request)
        .execute(db.pool())
        .await
        .unwrap();
    drain_due_handoffs(&state).await;
    let delivered: String =
        sqlx::query_scalar("SELECT status FROM human_action_handoffs WHERE request_id=$1")
            .bind(blocker_request)
            .fetch_one(db.pool())
            .await
            .unwrap();
    assert_eq!(delivered, "delivered");
    assert_eq!(*mock.posts.lock().unwrap(), 1);

    let decision_id: uuid::Uuid =
        sqlx::query_scalar("SELECT decision_id FROM human_action_handoffs WHERE request_id=$1")
            .bind(blocker_request)
            .fetch_one(db.pool())
            .await
            .unwrap();
    for id in 2..=201 {
        mock.messages.lock().unwrap().push(serde_json::json!({
            "id":id,"role":"assistant","content":[{"type":"text","text":"later message"}]
        }));
    }
    assert!(mock.messages.lock().unwrap()[0]["content"]
        .to_string()
        .contains("openflows-delivery"));
    sqlx::query("DELETE FROM runtime_chat_messages WHERE coder_chat_id=$1")
        .bind(&chat_id)
        .execute(db.pool())
        .await
        .unwrap();
    sqlx::query(
        "UPDATE human_action_handoffs SET status='pending',retry_at=now() WHERE request_id=$1",
    )
    .bind(blocker_request)
    .execute(db.pool())
    .await
    .unwrap();
    drain_due_handoffs(&state).await;
    assert_eq!(*mock.posts.lock().unwrap(), 1);
    let receipt: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM runtime_chat_messages WHERE coder_chat_id=$1 AND message_key=$2)")
        .bind(&chat_id).bind(format!("human-decision:{decision_id}"))
        .fetch_one(db.pool()).await.unwrap();
    assert!(receipt);

    // Upgrade from a Manager that sent to Coder before this attempt table
    // existed. The marker is still past the first history page.
    sqlx::query("UPDATE runtime_chat_send_cutover SET activated_at=now()+interval '1 hour'")
        .execute(db.pool())
        .await
        .unwrap();
    sqlx::query("DELETE FROM runtime_chat_send_attempts WHERE coder_chat_id=$1")
        .bind(&chat_id)
        .execute(db.pool())
        .await
        .unwrap();
    sqlx::query("DELETE FROM runtime_chat_messages WHERE coder_chat_id=$1")
        .bind(&chat_id)
        .execute(db.pool())
        .await
        .unwrap();
    sqlx::query(
        "UPDATE human_action_handoffs SET status='pending',retry_at=now() WHERE request_id=$1",
    )
    .bind(blocker_request)
    .execute(db.pool())
    .await
    .unwrap();
    drain_due_handoffs(&state).await;
    assert_eq!(*mock.posts.lock().unwrap(), 1);

    // A message that is genuinely new reads no chat history. Its attempt
    // records the newest message ID, so a retry of an uncertain send reads
    // only what was appended since, even when the marker is past the recent
    // page.
    let send_once = |key: &'static str| {
        let services = services.clone();
        let chat_id = chat_id.clone();
        async move {
            let token = openflows_manager::routes::coder_identity::user_access_token(
                &services,
                openflows_manager::id::UserId::from_uuid(owner.0),
            )
            .await
            .unwrap();
            let coder =
                coder_client::CoderClient::new(&std::env::var("CODER_URL").unwrap(), token.trim());
            let mut tx = services.db.pool().begin().await.unwrap();
            let duplicate = openflows_manager::human_handoffs::send_once(
                &mut tx,
                services.db.pool(),
                &coder,
                &chat_id,
                key,
                "resume",
            )
            .await
            .unwrap();
            tx.commit().await.unwrap();
            duplicate
        }
    };
    let history_reads = |mock: &Arc<MockCoder>| mock.gets.lock().unwrap().clone();
    sqlx::query("UPDATE runtime_chat_send_cutover SET activated_at=now()-interval '1 day'")
        .execute(db.pool())
        .await
        .unwrap();
    mock.messages.lock().unwrap().clear();
    for id in 1..=250 {
        mock.messages.lock().unwrap().push(serde_json::json!({
            "id":id,"role":"assistant","content":[{"type":"text","text":"earlier message"}]
        }));
    }
    mock.gets.lock().unwrap().clear();
    assert!(!send_once("follow-up:cursor").await);
    assert_eq!(history_reads(&mock), ["limit=Some(\"1\") after_id=None"]);
    // Age the marker past the most recent 200 messages and lose the receipt.
    for id in 252..=451 {
        mock.messages.lock().unwrap().push(serde_json::json!({
            "id":id,"role":"assistant","content":[{"type":"text","text":"later message"}]
        }));
    }
    sqlx::query("DELETE FROM runtime_chat_messages WHERE coder_chat_id=$1")
        .bind(&chat_id)
        .execute(db.pool())
        .await
        .unwrap();
    mock.gets.lock().unwrap().clear();
    assert!(send_once("follow-up:cursor").await);
    assert_eq!(*mock.posts.lock().unwrap(), 2);
    assert_eq!(
        history_reads(&mock),
        [
            "limit=Some(\"200\") after_id=None",
            "limit=Some(\"200\") after_id=Some(\"250\")",
        ]
    );

    // A chat from before the cutover may hold a send the previous Manager
    // never recorded. That scan covers history only up to the cutover, so
    // newer messages are not read.
    sqlx::query("UPDATE runtime_chat_send_cutover SET activated_at=now()+interval '1 hour'")
        .execute(db.pool())
        .await
        .unwrap();
    mock.messages.lock().unwrap().clear();
    let after_cutover = (chrono::Utc::now() + chrono::Duration::hours(2)).to_rfc3339();
    for id in 1..=600 {
        mock.messages.lock().unwrap().push(serde_json::json!({
            "id":id,"role":"assistant","created_at":after_cutover,
            "content":[{"type":"text","text":"after the cutover"}]
        }));
    }
    mock.gets.lock().unwrap().clear();
    assert!(!send_once("follow-up:legacy-absent").await);
    assert_eq!(
        history_reads(&mock),
        [
            "limit=Some(\"200\") after_id=None",
            "limit=Some(\"200\") after_id=Some(\"0\")",
        ]
    );
    assert_eq!(*mock.posts.lock().unwrap(), 3);
    // The same chat with the marker in its pre-cutover history, and no
    // attempt or receipt anywhere.
    let delivery = mock.messages.lock().unwrap()[600]["content"].clone();
    sqlx::query("DELETE FROM runtime_chat_send_attempts WHERE coder_chat_id=$1")
        .bind(&chat_id)
        .execute(db.pool())
        .await
        .unwrap();
    sqlx::query("DELETE FROM runtime_chat_messages WHERE coder_chat_id=$1")
        .bind(&chat_id)
        .execute(db.pool())
        .await
        .unwrap();
    {
        let mut messages = mock.messages.lock().unwrap();
        messages.truncate(600);
        messages[0]["created_at"] =
            serde_json::json!((chrono::Utc::now() - chrono::Duration::hours(1)).to_rfc3339());
        messages[0]["content"] = delivery;
    }
    mock.gets.lock().unwrap().clear();
    assert!(send_once("follow-up:legacy-absent").await);
    assert_eq!(*mock.posts.lock().unwrap(), 3);
    assert_eq!(
        history_reads(&mock),
        [
            "limit=Some(\"200\") after_id=None",
            "limit=Some(\"200\") after_id=Some(\"0\")",
        ]
    );
    mock_server.abort();
    for (key, value) in [
        ("CODER_URL", original_coder_url),
        ("OPENFLOWS_CONNECTED_LOCAL_ENABLED", original_local),
        ("OPENFLOWS_CODER_OPERATOR_TOKEN_REF", original_token_ref),
    ] {
        if let Some(value) = value {
            std::env::set_var(key, value);
        } else {
            std::env::remove_var(key);
        }
    }
    let advanced = config::lifecycle::Lifecycle {
        version: 13,
        ..blocked
    };
    store
        .set_typed("ticket:ticket-1:status", &advanced)
        .await
        .unwrap();
    sqlx::query(
        "UPDATE human_action_handoffs SET status='pending',retry_at=now() WHERE request_id=$1",
    )
    .bind(blocker_request)
    .execute(db.pool())
    .await
    .unwrap();
    drain_due_handoffs(&state).await;
    let status: String =
        sqlx::query_scalar("SELECT status FROM human_action_handoffs WHERE request_id=$1")
            .bind(blocker_request)
            .fetch_one(db.pool())
            .await
            .unwrap();
    assert_eq!(status, "superseded");

    store
        .set(
            "ticket:ticket-1:status",
            serde_json::json!({"invalid":"lifecycle"}),
        )
        .await;
    sqlx::query(
        "UPDATE human_action_handoffs SET status='pending',retry_at=now() WHERE request_id=$1",
    )
    .bind(blocker_request)
    .execute(db.pool())
    .await
    .unwrap();
    drain_due_handoffs(&state).await;
    let (status, error, delayed): (String, String, bool) = sqlx::query_as(
        "SELECT status,last_error,retry_at > now() FROM human_action_handoffs WHERE request_id=$1",
    )
    .bind(blocker_request)
    .fetch_one(db.pool())
    .await
    .unwrap();
    assert_eq!(
        (status.as_str(), error.as_str(), delayed),
        ("pending", "state_unavailable", true)
    );
    // The wait before the next attempt doubles each time (120 seconds on the
    // third).
    let wait: f64 = sqlx::query_scalar(
        "SELECT EXTRACT(EPOCH FROM (retry_at - now()))::float8 FROM human_action_handoffs WHERE request_id=$1",
    )
    .bind(blocker_request)
    .fetch_one(db.pool())
    .await
    .unwrap();
    assert!(
        (100.0..=120.0).contains(&wait),
        "unexpected retry wait {wait}"
    );
    sqlx::query("UPDATE human_action_handoffs SET attempts=6,retry_at=now() WHERE request_id=$1")
        .bind(blocker_request)
        .execute(db.pool())
        .await
        .unwrap();
    drain_due_handoffs(&state).await;
    let exhausted: (String, i32) =
        sqlx::query_as("SELECT status,attempts FROM human_action_handoffs WHERE request_id=$1")
            .bind(blocker_request)
            .fetch_one(db.pool())
            .await
            .unwrap();
    assert_eq!(exhausted, ("failed".into(), 7));
    // A failed handoff is still retried when due, at the capped wait, so an
    // outage does not strand the answer for good.
    sqlx::query("UPDATE human_action_handoffs SET retry_at=now() WHERE request_id=$1")
        .bind(blocker_request)
        .execute(db.pool())
        .await
        .unwrap();
    drain_due_handoffs(&state).await;
    let retried: (String, i32, f64) = sqlx::query_as(
        "SELECT status,attempts,EXTRACT(EPOCH FROM (retry_at - now()))::float8
           FROM human_action_handoffs WHERE request_id=$1",
    )
    .bind(blocker_request)
    .fetch_one(db.pool())
    .await
    .unwrap();
    assert_eq!(retried.0, "failed");
    assert_eq!(retried.1, 8);
    assert!(
        (890.0..=900.0).contains(&retried.2),
        "unexpected retry wait"
    );

    sqlx::query("DROP TABLE human_action_handoffs")
        .execute(db.pool())
        .await
        .unwrap();
    sqlx::raw_sql(include_str!("../migrations/0030_human_action_handoffs.sql"))
        .execute(db.pool())
        .await
        .unwrap();
    let upgraded: (String, String) =
        sqlx::query_as("SELECT role,status FROM human_action_handoffs WHERE request_id=$1")
            .bind(blocker_request)
            .fetch_one(db.pool())
            .await
            .unwrap();
    assert_eq!(upgraded, ("nexus".into(), "pending".into()));

    // A Nexus-owned handoff marked failed by an outage goes back to waiting
    // for Nexus once its request can be read again, and yields the queue.
    store
        .set_typed(
            "ticket:ticket-1:status",
            &config::lifecycle::Lifecycle {
                version: 12,
                ..advanced
            },
        )
        .await
        .unwrap();
    sqlx::query(
        "UPDATE human_action_handoffs SET status='failed',attempts=7,retry_at=now()
          WHERE request_id=$1",
    )
    .bind(blocker_request)
    .execute(db.pool())
    .await
    .unwrap();
    drain_due_handoffs(&state).await;
    let restored: (String, Option<String>, bool) = sqlx::query_as(
        "SELECT status,last_error,retry_at > now() FROM human_action_handoffs WHERE request_id=$1",
    )
    .bind(blocker_request)
    .fetch_one(db.pool())
    .await
    .unwrap();
    assert_eq!(
        (restored.0.as_str(), restored.1.as_deref(), restored.2),
        ("pending", None, true)
    );
}
