//! Connected harness for the human-intervention journey (issue #663).
//!
//! One journey joins the pieces that production runs as separate processes:
//!
//! * the real Nexus controller pass (`NexusNode::reconcile_human_interventions`),
//! * the real Manager router, served on loopback and reached over HTTP with a
//!   real workspace credential and real human sessions,
//! * a PostgreSQL database, migrated like production,
//! * one lifecycle store shared by Manager and Nexus, built through the real
//!   reducer rather than by writing state by hand,
//! * a recording mail transport instead of an SMTP or API provider, and
//! * a fake Coder that records the messages sent to an agent chat.
//!
//! Nothing here needs a mail account, a Coder installation or a network.
//! Process-wide environment variables are used only because the production
//! code reads them; [`env_lock`] serializes journeys for that reason.
#![allow(dead_code)]

/// Re-export the IO helpers (transport, Coder, credentials, log capture).
pub use super::intervention_io::*;

use super::{
    insert_connection, insert_organization_with_owner, insert_repository, insert_running_tenant,
    insert_running_workspace, services_with_auth, FixtureGithubAuth, FixtureUser, TestDb,
};
use agent_nexus::{runtime_control::RuntimeControlClient, NexusNode};
use axum::http::StatusCode;
use axum::routing::get;
use axum::Router;
use config::lifecycle::{Event, Lifecycle, Phase};
use config::state::Ticket;
use openflows_manager::human_handoffs::deliver_one;
use openflows_manager::id::{OrganizationId, TenantId};
use openflows_manager::mail::MailWorker;
use openflows_manager::server::{AppState, ManagerServices};
use pocketflow_core::SharedStore;
use serde_json::{json, Value};
use std::sync::Arc;
use tokio::task::JoinHandle;
use uuid::Uuid;

pub const TICKET: &str = "T-663";
const OPERATOR_EMAIL: &str = "operator@example.test";
/// A secret that is really used during delivery; it must never be recorded.
pub const OPERATOR_TOKEN: &str = "CANARY-operator-credential-7f3a91";
/// Stands in for text a provider might put in an error response.
pub const PROVIDER_ERROR: &str = "CANARY-provider-error password=hunter2 api_key=sk-live-123";
/// Prefix shared by every secret this harness issues.
pub const SECRET_CANARY: &str = "CANARY-secret-";
/// Where Manager tells a reader the request can be opened.
const CONSOLE_ACTION_PATH: &str = "/actions/";

static ENV_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Serializes journeys: the code under test reads `CODER_URL` and the runtime
/// registration from the process environment.
pub async fn env_lock() -> tokio::sync::MutexGuard<'static, ()> {
    ENV_LOCK.lock().await
}

pub struct Journey {
    pub db: TestDb,
    pub pool: sqlx::PgPool,
    pub org: OrganizationId,
    pub org_slug: String,
    pub tenant: TenantId,
    pub owner: Uuid,
    pub store: SharedStore,
    pub services: ManagerServices,
    pub state: AppState,
    /// The owner's CLI bearer credential, which is exempt from CSRF.
    pub owner_token: String,
    pub mail: MailWorker,
    pub transport: Arc<RecordingTransport>,
    pub coder: Arc<FakeCoder>,
    pub chat_id: String,
    /// Secrets issued to this journey; tests check that none of them leak.
    pub secrets: Vec<String>,
    /// Path prefix of every authenticated human action endpoint.
    pub human_api: String,
    /// Loopback URL of this journey's Manager, cached so a second journey in
    /// the same process cannot re-point this one's HTTP calls.
    pub manager_url: String,
    nexus: NexusNode,
    http: reqwest::Client,
    servers: Vec<JoinHandle<()>>,
    saved_env: Vec<(String, Option<std::ffi::OsString>)>,
}

impl Journey {
    pub async fn new(slug: &str) -> Self {
        let db = TestDb::new().await.unwrap();
        db.migrate().await.unwrap();
        let pool = db.pool().clone();
        let github_id = 9000 + (slug.len() as i64);
        let github = Arc::new(FixtureGithubAuth::new(FixtureUser {
            id: github_id,
            login: format!("{slug}-owner"),
            display_name: "Owner".into(),
        }));
        let mut services = services_with_auth(
            openflows_manager::db::Db::from_pool(pool.clone()),
            github,
            "http://localhost:3000",
        );
        // The default test services give runtime credentials a private secret
        // store. Production resolves them from the service's own provider.
        services.runtime_credentials =
            openflows_manager::runtime::RuntimeCredentialService::with_secret_provider(
                services.runtime_repo.clone(),
                services.secret_provider.clone(),
            );
        let owner_token =
            super::login_as_user(&services, github_id, &format!("{slug}-owner")).await;
        let owner = services
            .users
            .find_by_provider_subject("github", &github_id.to_string())
            .await
            .unwrap()
            .unwrap()
            .0
             .0;
        let org = insert_organization_with_owner(&pool, slug, owner)
            .await
            .unwrap();
        let connection = insert_connection(&pool, org, 8101).await.unwrap();
        insert_repository(&pool, org, connection, 8102, "example/journey")
            .await
            .unwrap();
        let tenant = insert_running_tenant(&pool, org, connection, 8102, slug)
            .await
            .unwrap();
        // The decision and delivery paths address the tenant's Coder identity.
        sqlx::query("UPDATE tenants SET owner_user_id=$2 WHERE id=$1")
            .bind(tenant)
            .bind(owner)
            .execute(&pool)
            .await
            .unwrap();
        let subject = format!("journey-{slug}-{owner}");
        sqlx::query(
            "INSERT INTO identities (id,user_id,provider,subject) VALUES ($1,$2,'github',$3)",
        )
        .bind(Uuid::new_v4())
        .bind(owner)
        .bind(&subject)
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO user_email_contacts (user_id,email,provider,provider_subject,verified_at)
             VALUES ($1,$2,'github',$3,now())",
        )
        .bind(owner)
        .bind(OPERATOR_EMAIL)
        .bind(&subject)
        .execute(&pool)
        .await
        .unwrap();

        // One store, two readers: Manager and the controller must agree on state.
        let store = SharedStore::new_in_memory_with_tenant(tenant.to_string());
        let state = AppState::with_services(
            store.clone(),
            Arc::new(super::OkProbe),
            services.clone(),
            openflows_manager::config::local_test_config(),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let manager_url = format!("http://{}", listener.local_addr().unwrap());
        let router = openflows_manager::server::create_router(state.clone());
        let mut servers = vec![tokio::spawn(async move {
            axum::serve(listener, router).await.unwrap();
        })];

        let coder = Arc::new(FakeCoder::default());
        let coder_router = Router::new()
            .route("/api/v2/users/me", get(coder_me))
            .route(
                "/api/v2/chats/{chat}/messages",
                get(coder_history).post(coder_send),
            )
            .with_state(coder.clone());
        let coder_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let coder_url = format!("http://{}", coder_listener.local_addr().unwrap());
        servers.push(tokio::spawn(async move {
            axum::serve(coder_listener, coder_router).await.unwrap();
        }));

        let nexus = insert_running_workspace(&pool, org, tenant, "nexus", 0)
            .await
            .unwrap();
        let bootstrap = services
            .runtime_credentials
            .ensure_bootstrap_ref(openflows_manager::id::WorkspaceId::from_uuid(nexus))
            .await
            .unwrap();
        let bootstrap =
            String::from_utf8(services.secret_provider.get(&bootstrap).await.unwrap()).unwrap();
        let session = services
            .runtime_credentials
            .register(&bootstrap)
            .await
            .unwrap();
        let operator_ref = format!("{SECRET_CANARY}coder-operator-{slug}");
        services
            .secret_provider
            .put(&operator_ref, OPERATOR_TOKEN.as_bytes())
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO coder_user_links(user_id,coder_url,coder_user_id) VALUES($1,$2,'owner-coder')",
        )
        .bind(owner)
        .bind(&coder_url)
        .execute(&pool)
        .await
        .unwrap();

        let saved_env = [
            "OPENFLOWS_MANAGER_URL",
            "OF_RUNTIME_ACCESS_TOKEN",
            "OF_RUNTIME_REFRESH_TOKEN",
            "CODER_URL",
            "OPENFLOWS_CONNECTED_LOCAL_ENABLED",
            "OPENFLOWS_CODER_OPERATOR_TOKEN_REF",
        ]
        .into_iter()
        .map(|key| (key.to_owned(), std::env::var_os(key)))
        .collect::<Vec<_>>();
        for (key, value) in [
            ("OPENFLOWS_MANAGER_URL", manager_url.as_str()),
            ("OF_RUNTIME_ACCESS_TOKEN", session.access_secret.as_str()),
            ("OF_RUNTIME_REFRESH_TOKEN", session.refresh_secret.as_str()),
            ("CODER_URL", coder_url.as_str()),
            ("OPENFLOWS_CONNECTED_LOCAL_ENABLED", "true"),
            ("OPENFLOWS_CODER_OPERATOR_TOKEN_REF", operator_ref.as_str()),
        ] {
            std::env::set_var(key, value);
        }
        let nexus = NexusNode::new("unused", "unused").with_runtime_control(
            RuntimeControlClient::from_env()
                .unwrap()
                .expect("the Manager URL is set"),
        );
        let transport = Arc::new(RecordingTransport::default());
        let mail = MailWorker::with_transport(
            pool.clone(),
            transport.clone(),
            "https://console.example.test",
            60,
        );
        let browser = services
            .sessions
            .create_browser_session(owner.into())
            .await
            .unwrap();
        let secrets = vec![
            OPERATOR_TOKEN.to_owned(),
            session.access_secret,
            session.refresh_secret,
            bootstrap,
            owner_token.clone(),
            browser.access_token,
            browser.refresh_token,
        ];
        Self {
            db,
            pool,
            org: OrganizationId::from_uuid(org),
            org_slug: slug.to_owned(),
            tenant: TenantId::from_uuid(tenant),
            owner,
            store,
            services,
            state,
            owner_token,
            mail,
            transport,
            coder,
            chat_id: String::new(),
            secrets,
            human_api: format!("/api/v1/organizations/{org}/tenants/{tenant}/human-actions"),
            manager_url: manager_url.clone(),
            nexus,
            http: reqwest::Client::new(),
            servers,
            saved_env,
        }
    }

    /// Give the ticket a running Forge worker with a current chat, so a
    /// handoff addressed to Forge has somewhere to arrive.
    pub async fn start_forge_worker(&mut self, ticket: &str) {
        let workspace = Uuid::new_v4();
        let chat_id = Uuid::new_v4().to_string();
        sqlx::query(
            "INSERT INTO workspaces
             (id,organization_id,tenant_id,role,slot,ticket_id,coder_workspace_id,desired_state,observed_state)
             VALUES ($1,$2,$3,'forge',1,$4,'current','running','running')",
        )
        .bind(workspace)
        .bind(self.org.0)
        .bind(self.tenant.0)
        .bind(ticket)
        .execute(&self.pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO runtime_chats(workspace_id,ticket_id,coder_workspace_id,coder_chat_id)
             VALUES ($1,$2,'current',$3)",
        )
        .bind(workspace)
        .bind(ticket)
        .bind(&chat_id)
        .execute(&self.pool)
        .await
        .unwrap();
        self.chat_id = chat_id;
    }

    pub fn ticket(&self, id: &str) -> Ticket {
        serde_json::from_value(json!({
            "id": id, "title": "Journey ticket", "body": "Verify the journey",
            "priority": 0, "branch": "main",
            "status": {"type":"assigned","worker_id":"forge-1"},
        }))
        .unwrap()
    }

    pub async fn lifecycle(&self, ticket: &str) -> Lifecycle {
        self.store.lifecycle(ticket).await.unwrap()
    }

    /// Apply one event through the real reducer and its compare-and-set.
    pub async fn advance(&self, ticket: &str, actor: &str, event: Event) -> Lifecycle {
        let version = self.lifecycle(ticket).await.version;
        self.store
            .transition(ticket, version, actor, event.clone())
            .await
            .unwrap_or_else(|error| panic!("{actor} {event:?}: {error}"))
    }

    /// Plan, approved plan review, tested and verified head, published PR:
    /// the state in which the human submit gate is pending.
    pub async fn to_submit(&self, ticket: &str) -> Lifecycle {
        self.to_building(ticket).await;
        self.advance(
            ticket,
            "forge",
            Event::Move {
                phase: Phase::Testing,
                head: Some("abc".into()),
            },
        )
        .await;
        self.advance(
            ticket,
            "sentinel",
            Event::Verified {
                head: "abc".into(),
                task: "ci".into(),
            },
        )
        .await;
        let round = self.lifecycle(ticket).await.review_round;
        let revision = self.lifecycle(ticket).await.revision;
        self.advance(
            ticket,
            "sentinel",
            Event::Decide {
                round,
                phase: Phase::Testing,
                approved: true,
                report: "tests pass".into(),
                revision,
                head: Some("abc".into()),
            },
        )
        .await;
        self.advance(ticket, "forge", Event::Pr { number: 42 })
            .await;
        self.lifecycle(ticket).await
    }

    pub async fn to_building(&self, ticket: &str) -> Lifecycle {
        self.advance(
            ticket,
            "forge",
            Event::Plan {
                content: "1. Do the work".into(),
            },
        )
        .await;
        self.advance(
            ticket,
            "forge",
            Event::Move {
                phase: Phase::PlanReady,
                head: None,
            },
        )
        .await;
        let round = self.lifecycle(ticket).await.review_round;
        let revision = self.lifecycle(ticket).await.revision;
        self.advance(
            ticket,
            "sentinel",
            Event::Decide {
                round,
                phase: Phase::PlanReady,
                approved: true,
                report: "plan is sound".into(),
                revision,
                head: None,
            },
        )
        .await;
        self.lifecycle(ticket).await
    }

    /// FORGE stops on an external blocker that only a human can remove.
    pub async fn block(&self, ticket: &str, reason: &str) -> Lifecycle {
        self.to_building(ticket).await;
        self.advance(
            ticket,
            "forge",
            Event::Block {
                reason: reason.into(),
            },
        )
        .await
    }

    /// The controller observes the ticket and applies any waiting decisions.
    pub async fn controller_pass(&self, tickets: &[&str]) {
        let tickets: Vec<Ticket> = tickets.iter().map(|id| self.ticket(id)).collect();
        self.nexus
            .reconcile_human_interventions(&self.store, &tickets)
            .await
            .unwrap();
    }

    /// Run several controller passes at once, as overlapping workers would.
    pub async fn concurrent_controller_passes(&self, tickets: &[&str], passes: usize) {
        let ids: Vec<&str> = tickets.to_vec();
        let runs = (0..passes).map(|_| {
            let ids = ids.clone();
            async move {
                let tickets: Vec<Ticket> = ids.iter().map(|id| self.ticket(id)).collect();
                self.nexus
                    .reconcile_human_interventions(&self.store, &tickets)
                    .await
                    .unwrap();
            }
        });
        futures::future::join_all(runs).await;
    }

    /// Run the mail worker until nothing is due. A delivery waiting out a
    /// retry delay is not due.
    pub async fn drain_mail(&self) {
        for _ in 0..40 {
            if self.due_deliveries().await == 0 {
                return;
            }
            self.mail.run_once().await.unwrap();
        }
        panic!("the mail worker did not drain");
    }

    pub async fn due_deliveries(&self) -> i64 {
        sqlx::query_scalar(
            "SELECT count(*) FROM human_notification_deliveries
             WHERE status='pending' AND (retry_at IS NULL OR retry_at<=clock_timestamp())
               AND (lease_expires_at IS NULL OR lease_expires_at<clock_timestamp())",
        )
        .fetch_one(&self.pool)
        .await
        .unwrap()
    }

    pub async fn event_types(&self, ticket: &str) -> Vec<String> {
        sqlx::query_scalar(
            "SELECT event_type FROM human_intervention_events
             WHERE tenant_id=$1 AND ticket_id=$2 ORDER BY event_type",
        )
        .bind(self.tenant.0)
        .bind(ticket)
        .fetch_all(&self.pool)
        .await
        .unwrap()
    }

    /// Headlines of the captured emails that mention a ticket, in send order.
    pub fn email_subjects(&self, ticket: &str) -> Vec<String> {
        self.transport
            .sent
            .lock()
            .unwrap()
            .iter()
            .filter(|email| {
                email.text.contains(&format!(
                    "Ticket: {ticket}
"
                ))
            })
            .map(|email| email.subject.split(" — ").next().unwrap().to_owned())
            .collect()
    }

    /// Run the handoff worker until nothing is due.
    pub async fn drain_handoffs(&self) {
        for pass in 0..12 {
            if !deliver_one(&self.state).await.unwrap() {
                return;
            }
            assert!(pass < 11, "the handoff worker did not drain");
        }
    }

    pub async fn make_due(&self, table: &str) {
        sqlx::query(&format!("UPDATE {table} SET retry_at=now()"))
            .execute(&self.pool)
            .await
            .unwrap();
    }

    pub async fn pending_request(&self, ticket: &str) -> Uuid {
        sqlx::query_scalar(
            "SELECT id FROM human_action_requests WHERE tenant_id=$1 AND ticket_id=$2 AND status='pending'",
        )
        .bind(self.tenant.0)
        .bind(ticket)
        .fetch_one(&self.pool)
        .await
        .unwrap()
    }

    pub async fn request_status(&self, request: Uuid) -> String {
        sqlx::query_scalar("SELECT status FROM human_action_requests WHERE id=$1")
            .bind(request)
            .fetch_one(&self.pool)
            .await
            .unwrap()
    }

    pub async fn decisions(&self, request: Uuid) -> Vec<(Uuid, String, String)> {
        sqlx::query_as("SELECT id,action,rationale FROM human_action_decisions WHERE request_id=$1 ORDER BY created_at")
            .bind(request)
            .fetch_all(&self.pool)
            .await
            .unwrap()
    }

    pub async fn delivery(&self, request: Uuid) -> DeliveryRow {
        sqlx::query_as(
            "SELECT status,attempts,error_code,provider_message_id
             FROM human_notification_deliveries WHERE request_id=$1",
        )
        .bind(request)
        .fetch_one(&self.pool)
        .await
        .unwrap()
    }

    pub async fn handoff(&self, request: Uuid) -> Option<HandoffRow> {
        sqlx::query_as(
            "SELECT role,status,attempts,last_error,delivered_chat_id
             FROM human_action_handoffs WHERE request_id=$1",
        )
        .bind(request)
        .fetch_optional(&self.pool)
        .await
        .unwrap()
    }

    pub async fn count(&self, table: &str) -> i64 {
        sqlx::query_scalar(&format!("SELECT count(*) FROM {table} WHERE tenant_id=$1"))
            .bind(self.tenant.0)
            .fetch_one(&self.pool)
            .await
            .unwrap()
    }

    /// The request identifier carried by the emailed link. Reading it from the
    /// message proves the email points at the request the human must answer.
    pub fn emailed_request(&self, index: usize) -> Uuid {
        let text = &self.transport.sent.lock().unwrap()[index].text;
        let link = text
            .split(CONSOLE_ACTION_PATH)
            .nth(1)
            .expect("the email carries an action link");
        link.split_whitespace()
            .next()
            .unwrap()
            .parse()
            .expect("the link ends with the request identifier")
    }

    /// The request identifiers carried by every captured email, in order.
    pub fn emailed_requests(&self) -> Vec<Uuid> {
        let mut out = Vec::new();
        for email in self.transport.sent.lock().unwrap().iter() {
            if let Some(tail) = email.text.split(CONSOLE_ACTION_PATH).nth(1) {
                if let Ok(id) = tail.split_whitespace().next().unwrap().parse() {
                    out.push(id);
                }
            }
        }
        out
    }

    pub fn link(&self, request: Uuid) -> String {
        format!(
            "https://console.example.test/o/{}/actions/{request}",
            self.org_slug
        )
    }

    pub async fn get(&self, path: &str, credential: &Credential) -> (StatusCode, Value) {
        let response = self
            .http
            .get(format!("{}{path}", self.base_url()))
            .headers(credential.headers())
            .send()
            .await
            .unwrap();
        let status = response.status();
        (status, response.json().await.unwrap_or(Value::Null))
    }

    pub async fn post(
        &self,
        path: &str,
        credential: &Credential,
        body: &str,
    ) -> (StatusCode, Value) {
        let response = self
            .http
            .post(format!("{}{path}", self.base_url()))
            .headers(credential.headers())
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .body(body.to_owned())
            .send()
            .await
            .unwrap();
        let status = response.status();
        (status, response.json().await.unwrap_or(Value::Null))
    }

    fn base_url(&self) -> String {
        self.manager_url.clone()
    }

    /// What a signed-in admin sees at the request, by the identifier in the link.
    pub async fn open_request(
        &self,
        request: Uuid,
        credential: &Credential,
    ) -> (StatusCode, Value) {
        self.get(&format!("{}/{}", self.human_api, request), credential)
            .await
    }

    pub async fn decide(
        &self,
        request: Uuid,
        action: &str,
        rationale: &str,
        credential: &Credential,
    ) -> (StatusCode, Value) {
        self.post(
            &format!("{}/{request}/decisions", self.human_api),
            credential,
            &json!({"action": action, "rationale": rationale}).to_string(),
        )
        .await
    }

    /// A second active admin of the same organization with a verified contact.
    pub async fn add_admin(&self, login: &str) -> (Credential, Uuid) {
        let github_id = 7000 + login.len() as i64;
        let token = super::login_as_user(&self.services, github_id, login).await;
        let user = self
            .services
            .users
            .find_by_provider_subject("github", &github_id.to_string())
            .await
            .unwrap()
            .unwrap()
            .0
             .0;
        sqlx::query(
            "INSERT INTO memberships (organization_id,user_id,role,status) VALUES ($1,$2,'admin','active')",
        )
        .bind(self.org.0)
        .bind(user)
        .execute(&self.pool)
        .await
        .unwrap();
        let subject = format!("journey-{login}-{user}");
        sqlx::query(
            "INSERT INTO identities (id,user_id,provider,subject) VALUES ($1,$2,'github',$3)",
        )
        .bind(Uuid::new_v4())
        .bind(user)
        .bind(&subject)
        .execute(&self.pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO user_email_contacts (user_id,email,provider,provider_subject,verified_at)
             VALUES ($1,$2,'github',$3,now())",
        )
        .bind(user)
        .bind(format!("{login}@example.test"))
        .bind(&subject)
        .execute(&self.pool)
        .await
        .unwrap();
        (
            Credential {
                token,
                cookie: None,
                csrf: None,
            },
            user,
        )
    }

    pub async fn set_membership(&self, login: &str, status: &str) {
        sqlx::query(
            "UPDATE memberships SET status=$3
             WHERE organization_id=$1 AND user_id=(SELECT user_id FROM users WHERE id IN
               (SELECT user_id FROM identities WHERE provider='github' AND subject LIKE $2))",
        )
        .bind(self.org.0)
        .bind(format!("journey-{login}-%"))
        .bind(status)
        .execute(&self.pool)
        .await
        .unwrap();
    }

    /// Switch the tenant's notification mode through its API.
    /// Set the tenant's primary notification recipient.
    pub async fn set_primary(&self, user: Uuid) -> StatusCode {
        let owner = Credential::bearer(&self.owner_token);
        let path = format!(
            "/api/v1/organizations/{}/tenants/{}/notifications",
            self.org, self.tenant
        );
        let response = self
            .http
            .patch(format!("{}{path}", self.base_url()))
            .headers(owner.headers())
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .body(json!({"mode": "autopilot", "primary_user_id": user}).to_string())
            .send()
            .await
            .unwrap();
        response.status()
    }

    pub async fn set_mode(&self, mode: &str) -> StatusCode {
        let owner = Credential::bearer(&self.owner_token);
        let path = format!(
            "/api/v1/organizations/{}/tenants/{}/notifications",
            self.org, self.tenant
        );
        let response = self
            .http
            .patch(format!("{}{path}", self.base_url()))
            .headers(owner.headers())
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .body(json!({"mode": mode}).to_string())
            .send()
            .await
            .unwrap();
        response.status()
    }

    /// A browser session for the owner: the session cookie a Console user has,
    /// with the CSRF value it must echo.
    pub async fn browser_session(&self) -> Credential {
        let session = self
            .services
            .sessions
            .create_browser_session(self.owner.into())
            .await
            .unwrap();
        let csrf = openflows_manager::auth::csrf::for_session(&session.access_token);
        Credential {
            token: String::new(),
            cookie: Some(session.access_token),
            csrf: Some(csrf),
        }
    }

    /// A workspace credential for a role other than Nexus.
    pub async fn runtime_credential(&self, role: &str) -> Credential {
        let workspace = insert_running_workspace(&self.pool, self.org.0, self.tenant.0, role, 0)
            .await
            .unwrap();
        let bootstrap = self
            .services
            .runtime_credentials
            .ensure_bootstrap_ref(openflows_manager::id::WorkspaceId::from_uuid(workspace))
            .await
            .unwrap();
        let session = self
            .services
            .runtime_credentials
            .register(&bootstrap)
            .await
            .unwrap();
        Credential::bearer(&session.access_secret)
    }

    /// Reconcile a fact as a runtime caller, bypassing the controller.
    pub async fn runtime_reconcile(
        &self,
        credential: &Credential,
        fact: &Value,
    ) -> (StatusCode, Value) {
        self.post(
            "/api/v1/runtime/human-actions/reconcile",
            credential,
            &fact.to_string(),
        )
        .await
    }

    /// Read a ticket's decisions as a runtime caller, as Nexus does.
    pub async fn runtime_decisions(&self, credential: &Credential, ticket: &str) -> Value {
        let path = format!("/api/v1/runtime/human-actions/decisions?ticket_id={ticket}");
        self.get(&path, credential).await.1
    }

    /// Write the evidence of one test where CI can collect it, and print it.
    pub fn record_evidence(&self, test: &str, evidence: &Value) {
        let mut document = evidence.clone();
        document["test"] = json!(test);
        document["tenant_id"] = json!(self.tenant.to_string());
        document["organization_id"] = json!(self.org.to_string());
        let rendered = serde_json::to_string_pretty(&document).unwrap();
        println!("--- journey evidence {test} ---\n{rendered}");
        if let Ok(dir) = std::env::var("CARGO_TARGET_TMPDIR") {
            let path = std::path::Path::new(&dir).join(format!("intervention-journey-{test}.json"));
            if let Err(error) = std::fs::write(path, &rendered) {
                eprintln!("could not write journey evidence: {error}");
            }
        }
    }

    pub fn secrets(&self) -> &[String] {
        &self.secrets
    }
}

impl Drop for Journey {
    fn drop(&mut self) {
        for (key, value) in &self.saved_env {
            match value {
                Some(value) => std::env::set_var(key, value),
                None => std::env::remove_var(key),
            }
        }
        for server in &self.servers {
            server.abort();
        }
    }
}
