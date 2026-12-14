mod common;

use axum::body::{to_bytes, Body};
use axum::http::{header, Request, StatusCode};
use common::{
    insert_connection, insert_organization_with_owner, insert_repository, insert_running_tenant,
    TestDb,
};
use openflows_manager::human_actions::{reconcile, CurrentAction, ObservedFact};
use openflows_manager::id::{OrganizationId, TenantId};
use pocketflow_core::SharedStore;
use std::sync::Arc;
use tower::ServiceExt;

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
        role: "forge".into(),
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
    assert!(openflows_manager::human_handoffs::deliver_one(&state)
        .await
        .unwrap());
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
    sqlx::query(
        "INSERT INTO runtime_chats(workspace_id,ticket_id,coder_workspace_id,coder_chat_id)
         VALUES ($1,'ticket-1','superseded',$2)",
    )
    .bind(workspace)
    .bind(uuid::Uuid::new_v4().to_string())
    .execute(db.pool())
    .await
    .unwrap();
    sqlx::query("UPDATE human_action_handoffs SET retry_at=now() WHERE request_id=$1")
        .bind(blocker_request)
        .execute(db.pool())
        .await
        .unwrap();
    assert!(openflows_manager::human_handoffs::deliver_one(&state)
        .await
        .unwrap());
    let attempts: i32 =
        sqlx::query_scalar("SELECT attempts FROM human_action_handoffs WHERE request_id=$1")
            .bind(blocker_request)
            .fetch_one(db.pool())
            .await
            .unwrap();
    assert_eq!(attempts, 2);
    let advanced = config::lifecycle::Lifecycle {
        version: 13,
        ..blocked
    };
    store
        .set_typed("ticket:ticket-1:status", &advanced)
        .await
        .unwrap();
    sqlx::query("UPDATE human_action_handoffs SET retry_at=now() WHERE request_id=$1")
        .bind(blocker_request)
        .execute(db.pool())
        .await
        .unwrap();
    assert!(openflows_manager::human_handoffs::deliver_one(&state)
        .await
        .unwrap());
    let status: String =
        sqlx::query_scalar("SELECT status FROM human_action_handoffs WHERE request_id=$1")
            .bind(blocker_request)
            .fetch_one(db.pool())
            .await
            .unwrap();
    assert_eq!(status, "superseded");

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
}
