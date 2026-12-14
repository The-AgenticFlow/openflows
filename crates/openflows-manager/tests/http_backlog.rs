//! HTTP-level integration tests for tenant backlogs (#676): the people-facing
//! API (membership, readiness, order, removal) and the controller-facing
//! runtime API (claims, progress, recovery, rollout adoption).
//!
//! Real handlers + PostgreSQL + a fixture GitHub issue source. People call with
//! CLI Bearer credentials (CSRF-exempt); controllers with workspace runtime
//! credentials. `#[ignore]`d and run by `scripts/run-integration-tests.sh`.

mod common;

use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use common::*;
use openflows_manager::backlog::github::{FixtureIssueSource, GithubIssue};
use openflows_manager::id::WorkspaceId;
use serde_json::{json, Value};
use std::sync::atomic::Ordering;
use std::sync::Arc;
use tower::ServiceExt;
use uuid::Uuid;

struct Ctx {
    _db: TestDb,
    pool: sqlx::PgPool,
    router: axum::Router<()>,
    services: openflows_manager::server::ManagerServices,
    issues: Arc<FixtureIssueSource>,
    org: Uuid,
    tenant: Uuid,
    admin: String,
    viewer: String,
    outsider: String,
    nexus: String,
}

fn issue(number: i32, title: &str, state: &str, pr: bool) -> GithubIssue {
    GithubIssue {
        number,
        title: title.into(),
        html_url: format!("https://github.com/acme/app/issues/{number}"),
        state: state.into(),
        is_pull_request: pr,
        labels: vec![],
    }
}

async fn user_token(
    services: &openflows_manager::server::ManagerServices,
    github_id: i64,
    login: &str,
) -> (Uuid, String) {
    let (user_id, _) = services
        .users
        .find_or_create_user(
            services.db.pool(),
            "github",
            &github_id.to_string(),
            login,
            login,
        )
        .await
        .unwrap();
    let creds = services.sessions.create_cli_session(user_id).await.unwrap();
    (user_id.0, creds.access_token)
}

async fn add_member(pool: &sqlx::PgPool, org: Uuid, user: Uuid, role: &str) {
    sqlx::query(
        "INSERT INTO memberships (organization_id, user_id, role, status) VALUES ($1, $2, $3, 'active')",
    )
    .bind(org)
    .bind(user)
    .bind(role)
    .execute(pool)
    .await
    .unwrap();
}

async fn runtime_token(
    services: &openflows_manager::server::ManagerServices,
    workspace: Uuid,
) -> String {
    services
        .runtime_credentials
        .issue_for_workspace(WorkspaceId::from_uuid(workspace))
        .await
        .unwrap()
        .raw_secret
}

async fn setup() -> Ctx {
    let db = TestDb::new().await.unwrap();
    db.migrate().await.unwrap();
    let pool = db.pool().clone();
    let issues = Arc::new(FixtureIssueSource::with_issues(vec![
        issue(1, "Fix login", "open", false),
        issue(2, "Bump deps", "open", true),
        issue(3, "Old bug", "closed", false),
        issue(4, "Add search", "open", false),
        issue(5, "Dark mode", "open", false),
    ]));
    let mut services = services_with_auth(
        openflows_manager::db::Db::from_pool(pool.clone()),
        Arc::new(FixtureGithubAuth::new(FixtureUser {
            id: 1,
            login: "alice".into(),
            display_name: "Alice".into(),
        })),
        "http://localhost:3000",
    );
    services.backlog.issues = issues.clone();
    let router = openflows_manager::server::create_router(
        openflows_manager::server::AppState::with_services(
            pocketflow_core::SharedStore::new_in_memory_with_tenant("test"),
            Arc::new(OkProbe),
            services.clone(),
            openflows_manager::config::local_test_config(),
        ),
    );

    let (admin_id, admin) = user_token(&services, 1, "alice").await;
    let (viewer_id, viewer) = user_token(&services, 2, "victor").await;
    let (outsider_id, outsider) = user_token(&services, 3, "mallory").await;
    let org = insert_organization_with_owner(&pool, "acme", admin_id)
        .await
        .unwrap();
    add_member(&pool, org, viewer_id, "viewer").await;
    insert_organization_with_owner(&pool, "other", outsider_id)
        .await
        .unwrap();
    let conn = insert_connection(&pool, org, 77).await.unwrap();
    insert_repository(&pool, org, conn, 555, "acme/app")
        .await
        .unwrap();
    let tenant = insert_running_tenant(&pool, org, conn, 555, "app")
        .await
        .unwrap();
    let nexus_ws = insert_running_workspace(&pool, org, tenant, "nexus", 0)
        .await
        .unwrap();
    let nexus = runtime_token(&services, nexus_ws).await;
    Ctx {
        _db: db,
        pool,
        router,
        services,
        issues,
        org,
        tenant,
        admin,
        viewer,
        outsider,
        nexus,
    }
}

impl Ctx {
    async fn call(
        &self,
        method: &str,
        path: &str,
        token: &str,
        body: Option<Value>,
    ) -> (StatusCode, Value) {
        let mut req = Request::builder()
            .method(method)
            .uri(path)
            .header(header::AUTHORIZATION, format!("Bearer {token}"))
            .header("idempotency-key", Uuid::new_v4().to_string());
        let payload = match body {
            Some(b) => {
                req = req.header(header::CONTENT_TYPE, "application/json");
                Body::from(b.to_string())
            }
            None => Body::empty(),
        };
        let resp = self
            .router
            .clone()
            .oneshot(req.body(payload).unwrap())
            .await
            .unwrap();
        let status = resp.status();
        let bytes = axum::body::to_bytes(resp.into_body(), 1 << 20)
            .await
            .unwrap();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    fn base(&self) -> String {
        format!(
            "/api/v1/organizations/{}/tenants/{}/backlog",
            self.org, self.tenant
        )
    }

    async fn add(&self, number: i32, ready: bool) -> Value {
        let (status, body) = self
            .call(
                "POST",
                &self.base(),
                &self.admin,
                Some(json!({"issue_number": number, "ready": ready})),
            )
            .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        body
    }

    async fn list(&self) -> Vec<Value> {
        let (status, body) = self.call("GET", &self.base(), &self.admin, None).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        body["items"].as_array().unwrap().clone()
    }

    async fn claim(&self, token: &str, max: i64) -> (StatusCode, Value) {
        self.call(
            "POST",
            "/api/v1/runtime/backlog/claim",
            token,
            Some(json!({"max": max})),
        )
        .await
    }

    async fn sync(&self, token: &str, body: Value) -> (StatusCode, Value) {
        self.call("POST", "/api/v1/runtime/backlog/sync", token, Some(body))
            .await
    }
}

fn numbers(items: &[Value]) -> Vec<i64> {
    items
        .iter()
        .map(|i| i["issue_number"].as_i64().unwrap())
        .collect()
}

fn code(body: &Value) -> &str {
    body["error"]["code"].as_str().unwrap_or("")
}

fn sync_ticket(number: i32, token: Option<&str>, in_flight: bool, report: Value) -> Value {
    json!({
        "issue_number": number,
        "ticket_id": format!("T-{number:03}"),
        "issue_url": format!("https://github.com/acme/app/issues/{number}"),
        "claim_token": token,
        "in_flight": in_flight,
        "report": report,
    })
}

#[tokio::test]
#[ignore = "requires PostgreSQL (scripts/run-integration-tests.sh)"]
async fn people_add_order_and_list_issues() {
    let ctx = setup().await;
    let first = ctx.add(1, false).await;
    assert_eq!(first["readiness"], "paused", "adding is not dispatching");
    assert_eq!(first["progress"], "queued");
    assert_eq!(first["title"], "Fix login");

    let (status, top) = ctx
        .call(
            "POST",
            &ctx.base(),
            &ctx.admin,
            Some(json!({"issue_number": 4, "ready": true, "position": "top"})),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{top}");
    ctx.add(5, true).await;
    assert_eq!(numbers(&ctx.list().await), vec![4, 1, 5]);

    // Move #5 before #4.
    let five = ctx
        .list()
        .await
        .into_iter()
        .find(|i| i["issue_number"] == 5)
        .unwrap();
    let (status, moved) = ctx
        .call(
            "PATCH",
            &format!("{}/{}", ctx.base(), five["id"].as_str().unwrap()),
            &ctx.admin,
            Some(json!({"version": five["version"], "move": {"before": top["id"]}})),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{moved}");
    assert_eq!(numbers(&ctx.list().await), vec![5, 4, 1]);

    // Candidates exclude pull requests and mark what is already added.
    let (status, page) = ctx
        .call(
            "GET",
            &format!("{}/candidates", ctx.base()),
            &ctx.admin,
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{page}");
    let candidates = page["items"].as_array().unwrap();
    assert!(candidates.iter().all(|c| c["number"] != 2));
    assert!(candidates.iter().all(|c| c["number"] != 3));
    let one = candidates.iter().find(|c| c["number"] == 1).unwrap();
    assert_eq!(one["in_backlog"], true);
}

#[tokio::test]
#[ignore = "requires PostgreSQL (scripts/run-integration-tests.sh)"]
async fn adding_rejects_prs_closed_missing_and_duplicate_issues() {
    let ctx = setup().await;
    let base = ctx.base();
    let add = |n: i32| ctx.call("POST", &base, &ctx.admin, Some(json!({"issue_number": n})));
    let (status, body) = add(2).await;
    assert_eq!(
        (status, code(&body)),
        (StatusCode::UNPROCESSABLE_ENTITY, "ISSUE_IS_PULL_REQUEST")
    );
    let (status, body) = add(3).await;
    assert_eq!(
        (status, code(&body)),
        (StatusCode::UNPROCESSABLE_ENTITY, "ISSUE_CLOSED")
    );
    let (status, body) = add(99).await;
    assert_eq!(
        (status, code(&body)),
        (StatusCode::NOT_FOUND, "ISSUE_NOT_FOUND")
    );
    ctx.add(1, false).await;
    let (status, body) = add(1).await;
    assert_eq!(
        (status, code(&body)),
        (StatusCode::CONFLICT, "BACKLOG_DUPLICATE")
    );

    ctx.issues.unavailable.store(true, Ordering::SeqCst);
    let (status, body) = add(4).await;
    assert_eq!(
        (status, code(&body)),
        (StatusCode::SERVICE_UNAVAILABLE, "GITHUB_UNAVAILABLE")
    );
}

#[tokio::test]
#[ignore = "requires PostgreSQL (scripts/run-integration-tests.sh)"]
async fn idempotent_add_replays_without_duplicating() {
    let ctx = setup().await;
    let key = Uuid::new_v4().to_string();
    let send = || async {
        let req = Request::builder()
            .method("POST")
            .uri(ctx.base())
            .header(header::AUTHORIZATION, format!("Bearer {}", ctx.admin))
            .header("idempotency-key", &key)
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(json!({"issue_number": 1}).to_string()))
            .unwrap();
        let resp = ctx.router.clone().oneshot(req).await.unwrap();
        let status = resp.status();
        let bytes = axum::body::to_bytes(resp.into_body(), 1 << 20)
            .await
            .unwrap();
        (status, serde_json::from_slice::<Value>(&bytes).unwrap())
    };
    let (s1, a) = send().await;
    let (s2, b) = send().await;
    assert_eq!((s1, s2), (StatusCode::CREATED, StatusCode::CREATED));
    assert_eq!(a["id"], b["id"]);
    assert_eq!(ctx.list().await.len(), 1);
}

#[tokio::test]
#[ignore = "requires PostgreSQL (scripts/run-integration-tests.sh)"]
async fn viewers_read_and_other_organizations_see_nothing() {
    let ctx = setup().await;
    let item = ctx.add(1, false).await;
    let (status, _) = ctx.call("GET", &ctx.base(), &ctx.viewer, None).await;
    assert_eq!(status, StatusCode::OK);
    let (status, _) = ctx
        .call(
            "POST",
            &ctx.base(),
            &ctx.viewer,
            Some(json!({"issue_number": 4})),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, _) = ctx
        .call(
            "PATCH",
            &format!("{}/{}", ctx.base(), item["id"].as_str().unwrap()),
            &ctx.viewer,
            Some(json!({"version": item["version"], "readiness": "ready"})),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    let (status, _) = ctx.call("GET", &ctx.base(), &ctx.outsider, None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _) = ctx
        .call(
            "POST",
            &ctx.base(),
            &ctx.outsider,
            Some(json!({"issue_number": 4})),
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
#[ignore = "requires PostgreSQL (scripts/run-integration-tests.sh)"]
async fn stale_versions_conflict_and_archived_items_can_be_restored() {
    let ctx = setup().await;
    let item = ctx.add(1, false).await;
    let path = format!("{}/{}", ctx.base(), item["id"].as_str().unwrap());
    let (status, ready) = ctx
        .call(
            "PATCH",
            &path,
            &ctx.admin,
            Some(json!({"version": item["version"], "readiness": "ready"})),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{ready}");
    assert_eq!(ready["readiness"], "ready");
    let (status, body) = ctx
        .call(
            "PATCH",
            &path,
            &ctx.admin,
            Some(json!({"version": item["version"], "readiness": "paused"})),
        )
        .await;
    assert_eq!(
        (status, code(&body)),
        (StatusCode::CONFLICT, "VERSION_CONFLICT")
    );

    let (status, archived) = ctx.call("DELETE", &path, &ctx.admin, None).await;
    assert_eq!(status, StatusCode::OK);
    assert!(!archived["archived_at"].is_null());
    assert!(ctx.list().await.is_empty());
    let restored = ctx.add(1, false).await;
    assert_eq!(
        restored["id"], item["id"],
        "re-adding restores the same item"
    );
    assert!(restored["archived_at"].is_null());
}

#[tokio::test]
#[ignore = "requires PostgreSQL (scripts/run-integration-tests.sh)"]
async fn controller_claims_only_ready_items_in_rank_order() {
    let ctx = setup().await;
    ctx.add(1, false).await; // paused
    ctx.add(4, true).await;
    ctx.add(5, true).await;
    let (status, claimed) = ctx.claim(&ctx.nexus, 10).await;
    assert_eq!(status, StatusCode::OK, "{claimed}");
    let got: Vec<i64> = claimed["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i["issue_number"].as_i64().unwrap())
        .collect();
    assert_eq!(
        got,
        vec![4, 5],
        "paused #1 and never-added issues are not claimable"
    );
    let (_, again) = ctx.claim(&ctx.nexus, 10).await;
    assert!(again["items"].as_array().unwrap().is_empty());
}

#[tokio::test]
#[ignore = "requires PostgreSQL (scripts/run-integration-tests.sh)"]
async fn concurrent_claims_never_share_an_item() {
    let ctx = setup().await;
    ctx.add(1, true).await;
    ctx.add(4, true).await;
    ctx.add(5, true).await;
    let other_ws = insert_running_workspace(&ctx.pool, ctx.org, ctx.tenant, "nexus", 1)
        .await
        .unwrap();
    let other = runtime_token(&ctx.services, other_ws).await;
    let tokens = [&ctx.nexus, &other, &ctx.nexus, &other, &ctx.nexus, &other];
    let results = futures::future::join_all(tokens.iter().map(|t| ctx.claim(t, 1))).await;
    let mut seen: Vec<i64> = results
        .iter()
        .flat_map(|(status, body)| {
            assert_eq!(*status, StatusCode::OK, "{body}");
            body["items"].as_array().unwrap().clone()
        })
        .map(|i| i["issue_number"].as_i64().unwrap())
        .collect();
    seen.sort();
    assert_eq!(seen, vec![1, 4, 5], "each item claimed exactly once");
}

#[tokio::test]
#[ignore = "requires PostgreSQL (scripts/run-integration-tests.sh)"]
async fn workers_and_other_tenants_cannot_use_the_backlog() {
    let ctx = setup().await;
    ctx.add(4, true).await;
    let forge = insert_running_workspace(&ctx.pool, ctx.org, ctx.tenant, "forge", 0)
        .await
        .unwrap();
    let forge = runtime_token(&ctx.services, forge).await;
    let (status, body) = ctx.claim(&forge, 1).await;
    assert_eq!(
        (status, code(&body)),
        (StatusCode::FORBIDDEN, "WORKSPACE_UNAVAILABLE")
    );

    // Another tenant's controller sees nothing of this tenant.
    let conn = insert_connection(&ctx.pool, ctx.org, 78).await.unwrap();
    insert_repository(&ctx.pool, ctx.org, conn, 556, "acme/api")
        .await
        .unwrap();
    let t2 = insert_running_tenant(&ctx.pool, ctx.org, conn, 556, "api")
        .await
        .unwrap();
    let ws2 = insert_running_workspace(&ctx.pool, ctx.org, t2, "nexus", 0)
        .await
        .unwrap();
    let nexus2 = runtime_token(&ctx.services, ws2).await;
    let (_, claimed) = ctx.claim(&nexus2, 10).await;
    assert!(claimed["items"].as_array().unwrap().is_empty());
}

#[tokio::test]
#[ignore = "requires PostgreSQL (scripts/run-integration-tests.sh)"]
async fn sync_reports_progress_and_releases_terminal_items() {
    let ctx = setup().await;
    ctx.add(4, true).await;
    let (_, claimed) = ctx.claim(&ctx.nexus, 1).await;
    let token = claimed["items"][0]["claim_token"]
        .as_str()
        .unwrap()
        .to_string();

    let (status, synced) = ctx
        .sync(
            &ctx.nexus,
            json!({"tickets": [sync_ticket(4, Some(&token), true, json!({
                "progress": "in_review", "phase": "review_ready", "active_role": "sentinel",
                "pr_number": 12, "pr_state": "open", "title": "Add search (v2)"
            }))]}),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{synced}");
    assert_eq!(synced["items"][0]["status"], "held");
    let item = &ctx.list().await[0];
    assert_eq!(item["progress"], "in_review");
    assert_eq!(item["pr_number"], 12);
    assert_eq!(item["title"], "Add search (v2)");
    let version_before = item["version"].clone();

    let held = synced["items"][0]["claim_token"]
        .as_str()
        .unwrap()
        .to_string();
    let (_, done) = ctx
        .sync(
            &ctx.nexus,
            json!({"tickets": [sync_ticket(4, Some(&held), true, json!({
                "progress": "done", "pr_number": 12, "pr_state": "merged"
            }))]}),
        )
        .await;
    assert_eq!(done["items"][0]["status"], "released");
    let item = &ctx.list().await[0];
    assert_eq!(item["progress"], "done");
    assert!(item["claim_expires_at"].is_null());
    assert_eq!(
        item["version"], version_before,
        "runtime reports never bump version"
    );

    // Done items are not claimable again.
    let (_, again) = ctx.claim(&ctx.nexus, 5).await;
    assert!(again["items"].as_array().unwrap().is_empty());
}

#[tokio::test]
#[ignore = "requires PostgreSQL (scripts/run-integration-tests.sh)"]
async fn restarted_controller_reasserts_and_strangers_lose_claims() {
    let ctx = setup().await;
    ctx.add(4, true).await;
    ctx.add(5, true).await;
    ctx.claim(&ctx.nexus, 2).await;

    // A different controller cannot take items the first one still holds.
    let other_ws = insert_running_workspace(&ctx.pool, ctx.org, ctx.tenant, "nexus", 1)
        .await
        .unwrap();
    let other = runtime_token(&ctx.services, other_ws).await;
    let report = json!({"progress": "in_progress"});
    let (_, lost) = ctx
        .sync(
            &other,
            json!({"tickets": [sync_ticket(4, None, true, report.clone())]}),
        )
        .await;
    assert_eq!(lost["items"][0]["status"], "claim_lost");

    // The same controller after a restart (no token) re-asserts its own work.
    let (_, back) = ctx
        .sync(
            &ctx.nexus,
            json!({"tickets": [sync_ticket(4, None, true, report.clone())]}),
        )
        .await;
    assert_eq!(back["items"][0]["status"], "held");

    // An older complete snapshot must preserve a live claim it does not mention.
    let token = back["items"][0]["claim_token"].as_str().unwrap();
    let (_, stale) = ctx
        .sync(
            &ctx.nexus,
            json!({"complete": true, "tickets": [sync_ticket(4, Some(token), true, report.clone())]}),
        )
        .await;
    assert_eq!(stale["requeued"], 0);

    // Once #5's lease expires, a complete sync can recover it.
    sqlx::query("UPDATE backlog_items SET claim_expires_at = now() - interval '1 minute' WHERE issue_number = 5")
        .execute(&ctx.pool)
        .await
        .unwrap();
    let (_, full) = ctx
        .sync(
            &ctx.nexus,
            json!({"complete": true, "tickets": [sync_ticket(4, Some(token), true, report)]}),
        )
        .await;
    assert_eq!(full["requeued"], 1);
    let five = ctx
        .list()
        .await
        .into_iter()
        .find(|i| i["issue_number"] == 5)
        .unwrap();
    assert_eq!(five["progress"], "queued");
    assert_eq!(five["blocked_reason"], "RECOVERED");

    // A lapsed lease lets another controller re-assert in-flight work.
    sqlx::query("UPDATE backlog_items SET claim_expires_at = now() - interval '1 minute' WHERE issue_number = 4")
        .execute(&ctx.pool)
        .await
        .unwrap();
    let (_, taken) = ctx
        .sync(
            &other,
            json!({"tickets": [sync_ticket(4, None, true, json!({"progress": "in_progress"}))]}),
        )
        .await;
    assert_eq!(taken["items"][0]["status"], "held");
}

#[tokio::test]
#[ignore = "requires PostgreSQL (scripts/run-integration-tests.sh)"]
async fn first_sync_adopts_in_flight_tickets_then_enforces() {
    let ctx = setup().await;
    sqlx::query("UPDATE tenants SET backlog_enforced_at = NULL WHERE id = $1")
        .bind(ctx.tenant)
        .execute(&ctx.pool)
        .await
        .unwrap();
    let (_, list) = ctx.call("GET", &ctx.base(), &ctx.admin, None).await;
    assert_eq!(list["enforced"], false);

    let (status, synced) = ctx
        .sync(
            &ctx.nexus,
            json!({"complete": true, "tickets": [
                sync_ticket(4, None, true, json!({"progress": "in_progress", "title": "Add search"})),
                sync_ticket(5, None, false, Value::Null),
            ]}),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{synced}");
    assert_eq!(
        synced["items"][0]["status"], "held",
        "in-flight work is adopted"
    );
    assert_eq!(
        synced["items"][1]["status"], "not_in_backlog",
        "merely open tickets are not"
    );
    let items = ctx.list().await;
    assert_eq!(numbers(&items), vec![4]);
    assert_eq!(items[0]["readiness"], "ready");

    // Enforced from now on: new in-flight tickets are not silently adopted.
    let (_, later) = ctx
        .sync(
            &ctx.nexus,
            json!({"tickets": [sync_ticket(1, None, true, json!({"progress": "in_progress"}))]}),
        )
        .await;
    assert_eq!(later["enforced"], true);
    assert_eq!(later["items"][0]["status"], "not_in_backlog");
}

#[tokio::test]
#[ignore = "requires PostgreSQL (scripts/run-integration-tests.sh)"]
async fn removal_and_pause_are_visible_to_the_controller() {
    let ctx = setup().await;
    let item = ctx.add(4, true).await;
    let (_, claimed) = ctx.claim(&ctx.nexus, 1).await;
    let token = claimed["items"][0]["claim_token"]
        .as_str()
        .unwrap()
        .to_string();
    let path = format!("{}/{}", ctx.base(), item["id"].as_str().unwrap());
    let (status, _) = ctx.call("DELETE", &path, &ctx.admin, None).await;
    assert_eq!(status, StatusCode::OK);

    let (_, synced) = ctx
        .sync(&ctx.nexus, json!({"tickets": [sync_ticket(4, Some(&token), true, json!({"progress": "in_progress"}))]}))
        .await;
    assert_eq!(synced["items"][0]["archived"], true);
    let held = synced["items"][0]["claim_token"]
        .as_str()
        .unwrap()
        .to_string();

    // The controller releases it once the attempt ends; it is not re-claimed.
    let mut release = sync_ticket(4, Some(&held), false, Value::Null);
    release["release"] = json!(true);
    let (_, released) = ctx.sync(&ctx.nexus, json!({"tickets": [release]})).await;
    assert_eq!(released["items"][0]["status"], "released");
    let (_, again) = ctx.claim(&ctx.nexus, 5).await;
    assert!(again["items"].as_array().unwrap().is_empty());
}
