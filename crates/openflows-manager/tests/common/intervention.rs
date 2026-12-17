#![allow(dead_code)] // fields/methods are shared across test binaries

//! Connected harness for the human-intervention journey.
//!
//! Real Manager services and router over an isolated PostgreSQL database, the
//! tenant lifecycle store, a Nexus runtime credential, and a mail transport
//! that records every attempt and writes the same RFC 822 file as local
//! capture. Nothing here contacts a mail provider or a Coder deployment.

use super::{
    insert_connection, insert_organization_with_owner, insert_repository, insert_running_tenant,
    insert_running_workspace, FixtureGithubAuth, FixtureUser, TestDb,
};
use axum::body::{to_bytes, Body};
use axum::http::{header, Method, Request, StatusCode};
use axum::Router;
use config::intervention::{ActionKind, EventType, InterventionEvent, Severity};
use config::lifecycle::{Event, Lifecycle, Phase, TransitionRecord};
use openflows_manager::auth::csrf;
use openflows_manager::id::WorkspaceId;
use openflows_manager::mail::{
    CaptureTransport, MailTransport, MailWorker, RenderedEmail, SendFailure,
};
use openflows_manager::server::{AppState, ManagerServices};
use pocketflow_core::SharedStore;
use sha2::Digest;
use sqlx::PgPool;
use std::collections::VecDeque;
use std::path::Path;
use std::sync::{Arc, Mutex};
use tower::ServiceExt;
use uuid::Uuid;

pub const PUBLIC_URL: &str = "http://127.0.0.1:3002";
const HEAD: &str = "abc";
const PR: u64 = 42;

/// Applies one reducer event, panicking on an invalid one.
pub async fn runtime_credential(
    services: &ManagerServices,
    pool: &PgPool,
    org: Uuid,
    tenant: Uuid,
    role: &str,
    slot: i32,
) -> String {
    let workspace = insert_running_workspace(pool, org, tenant, role, slot)
        .await
        .unwrap();
    services
        .runtime_credentials
        .issue_for_workspace(WorkspaceId::from_uuid(workspace))
        .await
        .unwrap()
        .raw_secret
}

pub fn step(lifecycle: &mut Lifecycle, actor: &str, event: Event) {
    *lifecycle = lifecycle
        .apply(actor, event, 1)
        .expect("valid lifecycle event");
}

pub fn approve(lifecycle: &mut Lifecycle, actor: &str, phase: Phase) {
    step(
        lifecycle,
        actor,
        Event::Decide {
            round: lifecycle.review_round,
            phase,
            approved: true,
            report: "review evidence".into(),
            revision: lifecycle.revision,
            head: lifecycle.head.clone(),
        },
    );
}

/// A ticket waiting at the human submit gate, reached only through the
/// authoritative reducer: approved plan, verified testing at the exact head,
/// SENTINEL submit review, and no human decision yet.
pub fn at_submit_gate() -> Lifecycle {
    let mut lifecycle = Lifecycle::default();
    step(
        &mut lifecycle,
        "forge",
        Event::Plan {
            content: "# Plan".into(),
        },
    );
    step(
        &mut lifecycle,
        "forge",
        Event::Move {
            phase: Phase::PlanReady,
            head: None,
        },
    );
    approve(&mut lifecycle, "sentinel", Phase::PlanReady);
    step(
        &mut lifecycle,
        "forge",
        Event::Move {
            phase: Phase::Testing,
            head: Some(HEAD.into()),
        },
    );
    step(
        &mut lifecycle,
        "sentinel",
        Event::Verified {
            head: HEAD.into(),
            task: "task-1".into(),
        },
    );
    approve(&mut lifecycle, "sentinel", Phase::Testing);
    step(&mut lifecycle, "forge", Event::Pr { number: PR });
    approve(&mut lifecycle, "sentinel", Phase::Submit);
    lifecycle
}

/// The same ticket blocked by a specific external reason after plan approval.
pub fn at_external_blocker() -> Lifecycle {
    let mut lifecycle = Lifecycle::default();
    step(
        &mut lifecycle,
        "forge",
        Event::Plan {
            content: "# Plan".into(),
        },
    );
    step(
        &mut lifecycle,
        "forge",
        Event::Move {
            phase: Phase::PlanReady,
            head: None,
        },
    );
    approve(&mut lifecycle, "sentinel", Phase::PlanReady);
    step(
        &mut lifecycle,
        "forge",
        Event::Block {
            reason: "staging credentials expired".into(),
        },
    );
    assert_eq!(lifecycle.phase, Phase::Blocked);
    lifecycle
}

/// From Building, FORGE reworks and reaches a new submit gate at a new head
/// (`def`) and PR number (43).
pub async fn rework_to_new_gate(journey: &Journey, ticket: &str) -> Lifecycle {
    let mut lifecycle = journey.lifecycle_for(ticket).await;
    assert_eq!(lifecycle.phase, Phase::Building);
    step(
        &mut lifecycle,
        "forge",
        Event::Move {
            phase: Phase::Testing,
            head: Some("def".into()),
        },
    );
    step(
        &mut lifecycle,
        "sentinel",
        Event::Verified {
            head: "def".into(),
            task: "task-2".into(),
        },
    );
    approve(&mut lifecycle, "sentinel", Phase::Testing);
    step(&mut lifecycle, "forge", Event::Pr { number: 43 });
    approve(&mut lifecycle, "sentinel", Phase::Submit);
    journey.set_lifecycle_for(ticket, &lifecycle).await;
    lifecycle
}

/// Event types Nexus derives from one committed transition record, copied
/// from `agent-nexus` `reconcile_human_interventions` so the connected suite
/// posts what the real producer posts.
pub fn event_types(record: &TransitionRecord) -> Vec<EventType> {
    use EventType::*;
    match (record.event_kind.as_str(), record.from, record.to) {
        ("move", Phase::Blocked, Phase::Planning) => vec![RecoveryStarted, PlanningStarted],
        ("move", _, Phase::Planning) => vec![PlanningStarted],
        ("move", _, Phase::PlanReady) => vec![PlanReady],
        ("move", _, Phase::Building) => vec![BuildingStarted],
        ("move", _, Phase::Testing) => vec![TestingStarted],
        ("decide", Phase::PlanReady, Phase::Building) => vec![PlanReviewApproved, BuildingStarted],
        ("decide", Phase::PlanReady, Phase::PlanRejected) => vec![PlanReviewRejected],
        ("decide", Phase::Testing, Phase::Building) => vec![TestingRejected],
        ("decide", Phase::Testing, Phase::Submit) => vec![TestingVerified],
        ("decide", Phase::Submit, Phase::Building) => vec![PrReviewRejected],
        ("decide", Phase::Submit, _) => vec![PrReviewApproved],
        ("pr", _, _) => vec![PrOpened],
        ("merged" | "reconcile_merged", _, _) => vec![Done],
        _ => vec![],
    }
}

/// The lifecycle observation Nexus posts for a ticket: the pending gate or
/// blocker, and one informational event per committed transition.
pub fn observation(lifecycle: &Lifecycle, ticket: &str, tenant: &str) -> serde_json::Value {
    let base = InterventionEvent {
        event_type: EventType::Done,
        tenant_id: tenant.into(),
        ticket_id: ticket.into(),
        responsible_agent: "nexus".into(),
        chat_id: None,
        actor: "nexus".into(),
        phase: lifecycle.phase,
        lifecycle_version: lifecycle.version,
        revision: lifecycle.revision,
        review_round: lifecycle.review_round,
        tested_head: lifecycle.head.clone(),
        pr_number: lifecycle.pr_number,
        severity: Severity::Info,
        action_kind: ActionKind::None,
    };
    let action = if lifecycle.phase == Phase::Submit
        && lifecycle.pr_number.is_some()
        && lifecycle.head.is_some()
        && !lifecycle.pr_human.as_ref().is_some_and(|d| d.approved)
    {
        let event = InterventionEvent {
            event_type: EventType::HumanSubmitDecisionRequired,
            action_kind: ActionKind::SubmitApproval,
            ..base.clone()
        };
        Some(serde_json::json!({
            "event_key": event.deduplication_key(config::intervention::POLICY_VERSION).unwrap(),
            "action_kind": "submit_approval",
            "artifact_key": format!("{}/{}/{}/{}", lifecycle.revision, lifecycle.review_round,
                lifecycle.head.as_deref().unwrap_or_default(), lifecycle.pr_number.unwrap_or_default()),
            "assignment_key": "tenant_reviewers",
            "phase": "submit",
            "revision": lifecycle.revision,
            "review_round": lifecycle.review_round,
            "tested_head": lifecycle.head,
            "pr_number": lifecycle.pr_number,
        }))
    } else if lifecycle.phase == Phase::Blocked {
        let reason = lifecycle.feedback.as_deref().unwrap_or_default();
        let event = InterventionEvent {
            event_type: EventType::BlockedExternal,
            action_kind: ActionKind::ResolveBlocker,
            severity: Severity::Warning,
            ..base.clone()
        };
        Some(serde_json::json!({
            "event_key": event.deduplication_key(config::intervention::POLICY_VERSION).unwrap(),
            "action_kind": "resolve_blocker",
            "artifact_key": format!("blocked/{}/{}", lifecycle.version, reason),
            "assignment_key": "tenant_operators",
            "phase": "blocked",
            "revision": lifecycle.revision,
            "review_round": lifecycle.review_round,
            "tested_head": lifecycle.head,
            "pr_number": lifecycle.pr_number,
        }))
    } else {
        None
    };
    let events: Vec<InterventionEvent> = lifecycle
        .history
        .iter()
        .flat_map(|record| {
            event_types(record)
                .into_iter()
                .map(|event_type| InterventionEvent {
                    event_type,
                    responsible_agent: record.actor.clone(),
                    actor: record.actor.clone(),
                    phase: record.to,
                    lifecycle_version: record.version,
                    revision: record.revision,
                    review_round: record.review_round,
                    tested_head: record.head.clone(),
                    pr_number: record.pr_number,
                    ..base.clone()
                })
        })
        .collect();
    serde_json::json!({
        "ticket_id": ticket,
        "source": "lifecycle",
        "source_version": lifecycle.version,
        "source_key": format!("{:x}", sha2::Sha256::digest(serde_json::to_vec(lifecycle).unwrap())),
        "action": action,
        "terminal": lifecycle.phase == Phase::Done,
        "events": events,
    })
}

/// Records every send attempt, answers with scripted failures first, and
/// otherwise writes the local capture file.
pub struct Capture {
    inner: CaptureTransport,
    directory: std::path::PathBuf,
    pub attempted: Arc<Mutex<Vec<RenderedEmail>>>,
    pub failures: Mutex<VecDeque<SendFailure>>,
    delivered: Mutex<Vec<String>>,
}

impl Capture {
    fn new(directory: &Path) -> Self {
        Self {
            inner: CaptureTransport::new(directory).unwrap(),
            directory: directory.to_path_buf(),
            attempted: Arc::default(),
            failures: Mutex::default(),
            delivered: Mutex::default(),
        }
    }

    pub fn attempts(&self) -> usize {
        self.attempted.lock().unwrap().len()
    }

    /// Captured files in delivery order.
    pub fn captured(&self) -> Vec<String> {
        self.delivered.lock().unwrap().clone()
    }
}

#[async_trait::async_trait]
impl MailTransport for Capture {
    async fn send(&self, email: &RenderedEmail) -> Result<(), SendFailure> {
        self.attempted.lock().unwrap().push(email.clone());
        if let Some(failure) = self.failures.lock().unwrap().pop_front() {
            return Err(failure);
        }
        let listing = || -> Vec<std::path::PathBuf> {
            std::fs::read_dir(&self.directory)
                .map(|entries| entries.map(|entry| entry.unwrap().path()).collect())
                .unwrap_or_default()
        };
        let before = listing();
        self.inner.send(email).await?;
        let written = listing()
            .into_iter()
            .find(|path| !before.contains(path))
            .expect("capture writes one file per delivery");
        self.delivered
            .lock()
            .unwrap()
            .push(std::fs::read_to_string(written).unwrap());
        Ok(())
    }
}

#[derive(sqlx::FromRow)]
pub struct RequestRow {
    pub id: Uuid,
    pub ticket_id: String,
    pub action_kind: String,
    pub artifact_key: String,
    pub status: String,
    pub decision_id: Option<Uuid>,
}

#[derive(sqlx::FromRow)]
pub struct DeliveryRow {
    pub id: Uuid,
    pub request_id: Option<Uuid>,
    pub kind: String,
    pub status: String,
    pub attempts: i32,
    pub error_code: Option<String>,
    pub provider_message_id: Option<String>,
    pub recipient_user_id: Uuid,
}

#[derive(sqlx::FromRow)]
pub struct HandoffRow {
    pub role: String,
    pub action: String,
    pub guidance: String,
    pub status: String,
    pub attempts: i32,
    pub last_error: Option<String>,
    pub delivered_chat_id: Option<String>,
}

pub struct Journey {
    pub pool: PgPool,
    pub services: ManagerServices,
    pub router: Router,
    pub store: SharedStore,
    pub state: AppState,
    pub org: Uuid,
    pub tenant: Uuid,
    pub owner: openflows_manager::id::UserId,
    pub owner_token: String,
    pub owner_email: String,
    pub nexus_bearer: String,
    pub forge_bearer: String,
    pub capture: Arc<Capture>,
    pub mail: MailWorker,
    _directory: tempfile::TempDir,
}

impl Journey {
    /// `slug` and `github_id` must be unique within one test database.
    pub async fn new(db: &TestDb, slug: &str, github_id: i64) -> Self {
        let pool = db.pool().clone();
        let github = Arc::new(FixtureGithubAuth::new(FixtureUser {
            id: github_id,
            login: format!("{slug}-owner"),
            display_name: "Owner".into(),
        }));
        let owner_email = format!("{slug}@example.test");
        *github.verified_email.lock().unwrap() = Some(owner_email.clone());
        let services = super::services_with_auth(
            openflows_manager::db::Db::from_pool(pool.clone()),
            github,
            PUBLIC_URL,
        );
        // A real GitHub sign-in is the only way a verified contact appears.
        let (_, state) = services.login.start().await.unwrap();
        services
            .login
            .callback(&state, &state, "code", "")
            .await
            .unwrap();
        let owner = services
            .users
            .find_by_provider_subject("github", &github_id.to_string())
            .await
            .unwrap()
            .unwrap()
            .0;
        let org = insert_organization_with_owner(&pool, slug, owner.0)
            .await
            .unwrap();
        let connection = insert_connection(&pool, org, github_id).await.unwrap();
        insert_repository(
            &pool,
            org,
            connection,
            github_id,
            &format!("example/{slug}"),
        )
        .await
        .unwrap();
        let tenant = insert_running_tenant(&pool, org, connection, github_id, slug)
            .await
            .unwrap();
        let nexus_bearer = runtime_credential(&services, &pool, org, tenant, "nexus", 0).await;
        let forge_bearer = runtime_credential(&services, &pool, org, tenant, "forge", 1).await;
        let owner_token =
            super::login_as_user(&services, github_id, &format!("{slug}-owner")).await;
        let store = SharedStore::new_in_memory_with_tenant(tenant.to_string());
        let state = AppState::with_services(
            store.clone(),
            Arc::new(super::OkProbe),
            services.clone(),
            openflows_manager::config::local_test_config(),
        );
        let router = openflows_manager::server::create_router(state.clone());
        let directory = tempfile::tempdir().unwrap();
        let capture = Arc::new(Capture::new(directory.path()));
        let mail = MailWorker::with_transport(pool.clone(), capture.clone(), PUBLIC_URL, 60);
        Self {
            pool,
            services,
            router,
            store,
            state,
            org,
            tenant,
            owner,
            owner_token,
            owner_email,
            nexus_bearer,
            forge_bearer,
            capture,
            mail,
            _directory: directory,
        }
    }

    /// A second active admin with a verified contact and a CLI credential.
    pub async fn add_admin(&self, github_id: i64) -> (Uuid, String) {
        let token =
            super::login_as_user(&self.services, github_id, &format!("admin-{github_id}")).await;
        let user = self
            .services
            .users
            .find_by_provider_subject("github", &github_id.to_string())
            .await
            .unwrap()
            .unwrap()
            .0;
        sqlx::query("INSERT INTO memberships (organization_id,user_id,role,status) VALUES ($1,$2,'admin','active')")
            .bind(self.org)
            .bind(user.0)
            .execute(&self.pool)
            .await
            .unwrap();
        let subject = github_id.to_string();
        sqlx::query("INSERT INTO user_email_contacts (user_id,email,provider,provider_subject,verified_at) VALUES ($1,$2,'github',$3,now())")
            .bind(user.0)
            .bind(format!("admin-{github_id}@example.test"))
            .bind(subject)
            .execute(&self.pool)
            .await
            .unwrap();
        (user.0, token)
    }

    pub async fn call(
        &self,
        method: Method,
        path: &str,
        credential: Option<&str>,
        body: Option<serde_json::Value>,
    ) -> (StatusCode, serde_json::Value) {
        let mut request = Request::builder().method(method).uri(path);
        if let Some(credential) = credential {
            request = request.header(header::AUTHORIZATION, credential);
        }
        let body = match body {
            Some(json) => {
                request = request.header(header::CONTENT_TYPE, "application/json");
                Body::from(json.to_string())
            }
            None => Body::empty(),
        };
        let response = self
            .router
            .clone()
            .oneshot(request.body(body).unwrap())
            .await
            .unwrap();
        let status = response.status();
        let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let json = serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null);
        (status, json)
    }

    pub async fn nexus_post(
        &self,
        path: &str,
        body: serde_json::Value,
    ) -> (StatusCode, serde_json::Value) {
        self.call(
            Method::POST,
            path,
            Some(&format!("Bearer {}", self.nexus_bearer)),
            Some(body),
        )
        .await
    }

    /// One Nexus pass over a ticket: the lifecycle observation, then the
    /// controller-escalation observation for a ticket with no escalation.
    pub async fn observe(&self, ticket: &str) -> (StatusCode, serde_json::Value) {
        let lifecycle = self.lifecycle_for(ticket).await;
        let fact = observation(&lifecycle, ticket, &self.tenant.to_string());
        let result = self
            .nexus_post("/api/v1/runtime/human-actions/reconcile", fact)
            .await;
        let escalation = serde_json::json!({
            "ticket_id": ticket, "source": "controller_escalation",
            "source_version": 2, "source_key": "clear:0", "action": null,
        });
        let (status, _) = self
            .nexus_post("/api/v1/runtime/human-actions/reconcile", escalation)
            .await;
        assert_eq!(status, StatusCode::OK, "escalation observation");
        result
    }

    pub async fn lifecycle_for(&self, ticket: &str) -> Lifecycle {
        self.store.lifecycle(ticket).await.unwrap()
    }

    pub async fn set_lifecycle_for(&self, ticket: &str, lifecycle: &Lifecycle) {
        self.store
            .set_typed(&format!("ticket:{ticket}:status"), lifecycle)
            .await
            .unwrap();
    }

    /// Runs the mail worker until nothing is due. A delivery waiting for its
    /// retry time is not due, so an outage cannot spin this loop.
    pub async fn deliver_all_mail(&self) {
        for _ in 0..20 {
            let due: i64 = sqlx::query_scalar(
                "SELECT count(*) FROM human_notification_deliveries d
                 JOIN tenants t ON t.id=d.tenant_id
                 WHERE d.tenant_id=$1 AND d.status='pending'
                   AND (d.retry_at IS NULL OR d.retry_at<=clock_timestamp())
                   AND (d.lease_expires_at IS NULL OR d.lease_expires_at<clock_timestamp())",
            )
            .bind(self.tenant)
            .fetch_one(&self.pool)
            .await
            .unwrap();
            if due == 0 {
                return;
            }
            self.mail.run_once().await.unwrap();
        }
        panic!("mail worker did not drain");
    }

    pub async fn requests(&self, ticket: &str) -> Vec<RequestRow> {
        sqlx::query_as(
            "SELECT id,ticket_id,action_kind,artifact_key,status,decision_id
             FROM human_action_requests
             WHERE tenant_id=$1 AND ticket_id=$2 ORDER BY created_at,id",
        )
        .bind(self.tenant)
        .bind(ticket)
        .fetch_all(&self.pool)
        .await
        .unwrap()
    }

    pub async fn deliveries(&self, ticket: &str) -> Vec<DeliveryRow> {
        sqlx::query_as(
            "SELECT d.id,d.request_id,d.kind,d.status,d.attempts,d.error_code,d.provider_message_id,
                    d.recipient_user_id
             FROM human_notification_deliveries d
             LEFT JOIN human_action_requests r ON r.id=d.request_id
             LEFT JOIN human_intervention_events e ON e.id=d.event_id
             WHERE d.tenant_id=$1 AND COALESCE(r.ticket_id,e.ticket_id)=$2
             ORDER BY d.created_at,d.id",
        )
        .bind(self.tenant)
        .bind(ticket)
        .fetch_all(&self.pool)
        .await
        .unwrap()
    }

    pub async fn handoff(&self, request: Uuid) -> Option<HandoffRow> {
        sqlx::query_as(
            "SELECT role,action,guidance,status,attempts,last_error,delivered_chat_id
             FROM human_action_handoffs WHERE request_id=$1",
        )
        .bind(request)
        .fetch_optional(&self.pool)
        .await
        .unwrap()
    }

    pub fn action_path(&self, request: Uuid) -> String {
        format!(
            "/api/v1/organizations/{}/tenants/{}/human-actions/{request}",
            self.org, self.tenant
        )
    }

    pub async fn decide(
        &self,
        credential: &str,
        request: Uuid,
        action: &str,
        rationale: &str,
    ) -> (StatusCode, serde_json::Value) {
        self.call(
            Method::POST,
            &format!("{}/decisions", self.action_path(request)),
            Some(credential),
            Some(serde_json::json!({"action": action, "rationale": rationale})),
        )
        .await
    }

    /// A browser session cookie value and its bound CSRF token.
    pub async fn browser(&self, user: openflows_manager::id::UserId) -> (String, String) {
        let session = self
            .services
            .sessions
            .create_browser_session(user)
            .await
            .unwrap();
        let csrf = csrf::for_session(&session.access_token);
        (
            format!("of_session={}; of_csrf={csrf}", session.access_token),
            csrf,
        )
    }

    /// What Nexus reads for a ticket, over the runtime endpoint.
    pub async fn nexus_decisions(&self, ticket: &str) -> (StatusCode, Vec<serde_json::Value>) {
        let (status, json) = self
            .call(
                Method::GET,
                &format!("/api/v1/runtime/human-actions/decisions?ticket_id={ticket}"),
                Some(&format!("Bearer {}", self.nexus_bearer)),
                None,
            )
            .await;
        (status, json.as_array().cloned().unwrap_or_default())
    }

    /// Nexus's acknowledgement of the decisions it handled.
    pub async fn nexus_acknowledge(&self, ticket: &str, decisions: &[Uuid]) -> StatusCode {
        self.nexus_post(
            "/api/v1/runtime/human-actions/decisions/acknowledge",
            serde_json::json!({"ticket_id": ticket, "decision_ids": decisions}),
        )
        .await
        .0
    }

    /// The rejection path of Nexus's `apply_human_decisions`: revalidate the
    /// advice against the current lifecycle, then apply it through the
    /// authoritative reducer under the observed version.
    pub async fn nexus_apply_rejection(&self, ticket: &str, request: Uuid) -> Option<Lifecycle> {
        let (_, decisions) = self.nexus_decisions(ticket).await;
        let advice = decisions
            .iter()
            .find(|advice| advice["request_id"] == request.to_string())?
            .clone();
        let current = self.lifecycle_for(ticket).await;
        let text = |name: &str| advice[name].as_str().map(str::to_owned).unwrap_or_default();
        let (phase, source) = (text("phase"), text("source"));
        let context = config::lifecycle::DecisionContext {
            phase: &phase,
            revision: advice["revision"].as_i64()?,
            review_round: advice["review_round"].as_i64()?,
            tested_head: advice["tested_head"].as_str(),
            pr_number: advice["pr_number"].as_i64(),
            source: &source,
            source_version: advice["source_version"].as_i64()?,
        };
        if !current.decision_still_current(context) {
            return None;
        }
        Some(
            self.store
                .transition(
                    ticket,
                    current.version,
                    "human",
                    Event::Decide {
                        round: current.review_round,
                        phase: Phase::parse(&phase).ok()?,
                        approved: false,
                        report: advice["rationale"].as_str()?.to_owned(),
                        revision: current.revision,
                        head: current.head.clone(),
                    },
                )
                .await
                .unwrap(),
        )
    }
}
