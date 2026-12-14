//! Runtime credential routes.
//!
//! These endpoints are authenticated by a workspace runtime bearer credential
//! — a principal distinct from human browser/CLI sessions and human API
//! credentials. They deliberately do not consult the human session manager, so
//! a browser cookie or human access token can never authorize a runtime
//! endpoint. Newly issued secrets are returned only to the authenticated
//! runtime, with `Cache-Control: no-store`.

use crate::error::ManagerError;
use crate::routes::auth::bearer_token;
use crate::runtime::permissions::RuntimePurpose;
use crate::server::AppState;
use axum::extract::{Path, Query, State};
use axum::http::{header, HeaderMap};
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

#[derive(Deserialize)]
pub struct HumanDecisionQuery {
    pub ticket_id: String,
}

#[derive(Serialize, sqlx::FromRow)]
pub struct HumanDecisionAdvice {
    pub id: Uuid,
    pub request_id: Uuid,
    pub source: String,
    pub action_kind: String,
    pub action: String,
    pub rationale: String,
    pub artifact_key: String,
    pub source_version: i64,
    pub phase: String,
    pub revision: i64,
    pub review_round: i64,
    pub tested_head: Option<String>,
    pub pr_number: Option<i64>,
    pub managed_handoff: bool,
    pub legacy_answer_handoff: bool,
}

/// Tenant-scoped advice for Nexus. Consumers must revalidate the lifecycle
/// and use its reducer; this endpoint does not claim to be a GitHub review.
pub async fn human_decisions(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<HumanDecisionQuery>,
) -> Result<Json<Vec<HumanDecisionAdvice>>, ManagerError> {
    let services = state
        .services()
        .ok_or_else(|| ManagerError::api("SERVICE_UNAVAILABLE", "service unavailable"))?;
    let scope = authenticate_runtime(services, &headers).await?;
    if scope.workspace_role != "nexus" {
        return Err(ManagerError::api("FORBIDDEN", "Nexus runtime required"));
    }
    if query.ticket_id.is_empty() || query.ticket_id.len() > 256 {
        return Err(ManagerError::InvalidInput("invalid ticket id".into()));
    }
    let rows = sqlx::query_as::<_, HumanDecisionAdvice>(
        "SELECT d.id,d.request_id,r.source,r.action_kind,d.action,d.rationale,d.artifact_key,
                r.source_version,r.phase,r.revision,r.review_round,r.tested_head,r.pr_number,
                (h.decision_id IS NOT NULL) AS managed_handoff,
                COALESCE(h.role='nexus' AND d.action='answer',false) AS legacy_answer_handoff
         FROM human_action_decisions d JOIN human_action_requests r ON r.id=d.request_id
         LEFT JOIN human_action_handoffs h ON h.decision_id=d.id
         WHERE d.organization_id=$1 AND d.tenant_id=$2 AND r.ticket_id=$3
         ORDER BY COALESCE(h.role='nexus' AND h.status IN ('pending','failed'),false) DESC,
                  d.created_at DESC,d.id DESC LIMIT 100",
    )
    .bind(scope.organization_id.0)
    .bind(scope.tenant_id.0)
    .bind(&query.ticket_id)
    .fetch_all(services.db.pool())
    .await?;
    Ok(Json(rows))
}

#[derive(Deserialize)]
pub struct AcknowledgeHumanDecisions {
    pub ticket_id: String,
    pub decision_ids: Vec<Uuid>,
}

pub async fn acknowledge_human_decisions(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<AcknowledgeHumanDecisions>,
) -> Result<Json<&'static str>, ManagerError> {
    let services = state
        .services()
        .ok_or_else(|| ManagerError::api("SERVICE_UNAVAILABLE", "service unavailable"))?;
    let scope = authenticate_runtime(services, &headers).await?;
    if scope.workspace_role != "nexus"
        || body.ticket_id.is_empty()
        || body.ticket_id.len() > 256
        || body.decision_ids.len() > 100
    {
        return Err(ManagerError::InvalidInput(
            "invalid human decision acknowledgment".into(),
        ));
    }
    sqlx::query(
        "UPDATE human_action_handoffs SET status='delivered',delivered_at=now(),updated_at=now()
         WHERE decision_id = ANY($1) AND organization_id=$2 AND tenant_id=$3 AND ticket_id=$4
           AND role='nexus' AND status <> 'delivered'",
    )
    .bind(&body.decision_ids)
    .bind(scope.organization_id.0)
    .bind(scope.tenant_id.0)
    .bind(&body.ticket_id)
    .execute(services.db.pool())
    .await?;
    Ok(Json("acknowledged"))
}

#[derive(Deserialize)]
pub struct HumanActionFact {
    pub ticket_id: String,
    pub source: String,
    pub source_version: i64,
    pub source_key: String,
    pub action: Option<crate::human_actions::CurrentAction>,
    #[serde(default)]
    pub terminal: bool,
    #[serde(default)]
    pub events: Vec<config::intervention::InterventionEvent>,
}

pub async fn reconcile_human_action(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<HumanActionFact>,
) -> Result<Json<&'static str>, ManagerError> {
    let services = state
        .services()
        .ok_or_else(|| ManagerError::api("SERVICE_UNAVAILABLE", "service unavailable"))?;
    let scope = authenticate_runtime(services, &headers).await?;
    if scope.workspace_role != "nexus" {
        return Err(ManagerError::api("FORBIDDEN", "Nexus runtime required"));
    }
    if !matches!(body.source.as_str(), "lifecycle" | "controller_escalation") {
        return Err(ManagerError::InvalidInput(
            "invalid human action source".into(),
        ));
    }
    if !body.events.is_empty() && body.source != "lifecycle" {
        return Err(ManagerError::InvalidInput(
            "events require lifecycle source".into(),
        ));
    }
    if body.source_version < 0
        || body.events.iter().any(|event| {
            event.ticket_id != body.ticket_id
                || event.tenant_id != scope.tenant_id.0.to_string()
                || event.lifecycle_version > body.source_version as u64
        })
    {
        return Err(ManagerError::InvalidInput(
            "event does not match lifecycle".into(),
        ));
    }
    let fact = crate::human_actions::ObservedFact {
        organization_id: scope.organization_id,
        tenant_id: scope.tenant_id,
        ticket_id: body.ticket_id,
        source: body.source,
        source_version: body.source_version,
        source_key: body.source_key,
        action: body.action,
        terminal: body.terminal,
    };
    if crate::human_actions::reconcile(services.db.pool(), &fact).await?
        == crate::human_actions::ReconcileResult::Stale
    {
        return Ok(Json("stale"));
    }
    for event in &body.events {
        crate::intervention_events::reconcile(
            services.db.pool(),
            fact.organization_id,
            fact.tenant_id,
            event,
            fact.source_version as u64,
        )
        .await?;
    }
    Ok(Json("ok"))
}

#[derive(Deserialize)]
pub struct RegisterRequest {
    pub bootstrap: String,
}

#[derive(Serialize)]
pub struct RegisterResponse {
    pub workspace_id: String,
    pub access_token: String,
    pub access_expires_at: chrono::DateTime<chrono::Utc>,
    pub refresh_token: String,
    pub refresh_expires_at: chrono::DateTime<chrono::Utc>,
    pub generation: i64,
}

/// Exchange the single-use secret mounted into a workspace for its first
/// short-lived access/refresh session. Bootstrap replay is rejected.
pub async fn register(
    State(state): State<AppState>,
    Json(body): Json<RegisterRequest>,
) -> Result<Response, ManagerError> {
    let services = state
        .services()
        .ok_or_else(|| ManagerError::api("SERVICE_UNAVAILABLE", "service unavailable"))?;
    let issued = services
        .runtime_credentials
        .register(&body.bootstrap)
        .await?;
    let mut response = Json(RegisterResponse {
        workspace_id: issued.workspace_id.to_string(),
        access_token: issued.access_secret,
        access_expires_at: issued.access_expires_at,
        refresh_token: issued.refresh_secret,
        refresh_expires_at: issued.refresh_expires_at,
        generation: issued.generation,
    })
    .into_response();
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, "no-store".parse().unwrap());
    Ok(response)
}

/// The body of `POST /runtime/github-credentials`. Only the coarse `purpose` is
/// caller-supplied; all authorization scope (organization, installation,
/// repository, permission profile) is derived server-side.
#[derive(Deserialize)]
pub struct BrokerRequest {
    pub purpose: String,
}

/// The response returned to the authorized runtime. The token must never be
/// logged or persisted by the client beyond its short-lived use.
#[derive(Serialize)]
pub struct BrokerResponse {
    pub token: String,
    pub expires_at: chrono::DateTime<chrono::Utc>,
    pub repository_id: i64,
    pub username: String,
    pub permissions: std::collections::BTreeMap<String, String>,
}

/// POST /api/v1/runtime/github-credentials
///
/// Authenticated exclusively by a workspace runtime credential. Returns a
/// short-lived GitHub installation token scoped to the workspace's authorized
/// repository and permission profile. Human credentials are rejected.
pub async fn github_credentials(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<BrokerRequest>,
) -> Result<Response, ManagerError> {
    let services = state
        .services()
        .ok_or_else(|| ManagerError::api("SERVICE_UNAVAILABLE", "service unavailable"))?;

    let bearer = bearer_token(&headers)
        .ok_or_else(|| ManagerError::api("UNAUTHORIZED", "runtime authentication required"))?;

    // Authenticate as a workspace runtime principal only. This never touches
    // the human session manager, so browser cookies / human tokens are rejected.
    let scope = services.runtime_credentials.authenticate(&bearer).await?;
    if !crate::rate_limit::RateLimiter::new(services.db.pool().clone())
        .allow(
            &scope.workspace_id.to_string(),
            crate::rate_limit::LimitScope::RuntimeBroker,
            30,
        )
        .await?
    {
        return Err(ManagerError::api(
            "RATE_LIMITED",
            "runtime credential request limit exceeded",
        ));
    }

    let purpose = RuntimePurpose::parse(&body.purpose)?;
    let request_id = crate::routes::organizations::request_id(&headers);

    let credential = if state.connected_local_enabled() {
        let local = state.local_github().ok_or_else(|| {
            ManagerError::api(
                "SERVICE_UNAVAILABLE",
                "connected-local GitHub credentials are unavailable",
            )
        })?;
        let token = local.access_token().await?;
        let repository: String = sqlx::query_scalar(
            "SELECT full_name FROM github_repositories
             WHERE organization_id = $1 AND github_repository_id = $2 AND accessible = true",
        )
        .bind(scope.organization_id.0)
        .bind(scope.repository_id)
        .fetch_optional(services.db.pool())
        .await?
        .ok_or_else(|| ManagerError::not_found("GitHub repository"))?;
        let github = crate::auth::local_github::LocalGithubAuth::new(
            state
                .local_github_client_id()
                .ok_or_else(|| {
                    ManagerError::api("SERVICE_UNAVAILABLE", "local GitHub broker is unavailable")
                })?
                .to_owned(),
        )?
        .with_api_base(state.github_api_base().to_owned());
        if !github
            .accessible_repository(&token, &repository)
            .await?
            .is_some_and(|repo| {
                repo.id == scope.repository_id && repo.full_name.eq_ignore_ascii_case(&repository)
            })
        {
            return Err(ManagerError::not_found("GitHub repository"));
        }
        crate::runtime::broker::BrokerCredential {
            token,
            expires_at: chrono::Utc::now() + chrono::Duration::hours(1),
            repository_id: scope.repository_id,
            username: "x-access-token".into(),
            permissions: std::collections::BTreeMap::new(),
        }
    } else {
        services
            .broker
            .exchange(&scope, purpose, &request_id)
            .await?
    };

    let body = BrokerResponse {
        token: credential.token,
        expires_at: credential.expires_at,
        repository_id: credential.repository_id,
        username: credential.username,
        permissions: credential.permissions,
    };
    let mut response = Json(body).into_response();
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        "no-store"
            .parse()
            .map_err(|_| ManagerError::Service(anyhow::anyhow!("invalid cache-control header")))?,
    );
    Ok(response)
}

/// Authenticate a request as a workspace runtime principal and resolve its full
/// scope. Rejects human credentials (browser cookies / CLI tokens).
pub(crate) async fn authenticate_runtime(
    services: &crate::server::ManagerServices,
    headers: &HeaderMap,
) -> Result<crate::runtime::RuntimeScope, ManagerError> {
    let bearer = bearer_token(headers)
        .ok_or_else(|| ManagerError::api("UNAUTHORIZED", "runtime authentication required"))?;
    services.runtime_credentials.authenticate(&bearer).await
}

/// `POST /runtime/workspaces` — a tenant's Nexus controller requests a worker
/// workspace. All privileged parameters are resolved server-side from the
/// authenticated Nexus runtime scope; a runtime caller cannot select another
/// organization, tenant, repository, or an unauthorized role. Returns 202.
#[derive(Deserialize)]
pub struct WorkerRequest {
    pub role: String,
    #[serde(default)]
    pub slot: Option<i32>,
    #[serde(default)]
    pub ticket_id: Option<String>,
    #[serde(default)]
    pub branch: Option<String>,
    #[serde(default)]
    pub a2a_pair_token: Option<String>,
}

pub async fn request_worker(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<WorkerRequest>,
) -> Result<Response, ManagerError> {
    let services = state
        .services()
        .ok_or_else(|| ManagerError::api("SERVICE_UNAVAILABLE", "service unavailable"))?;
    let scope = authenticate_runtime(services, &headers).await?;
    let idempotency_key = crate::routes::organizations::idempotency_key(&headers)?;
    if body.branch.is_some() && !safe_branch(body.branch.as_deref().unwrap_or("")) {
        return Err(ManagerError::InvalidInput(
            "branch contains unsafe characters".into(),
        ));
    }
    let result = services
        .runtime_workspaces
        .request_worker(
            &scope,
            &body.role,
            body.slot,
            body.ticket_id.as_deref(),
            body.branch.as_deref(),
            body.a2a_pair_token.as_deref(),
            &idempotency_key,
        )
        .await?;
    let mut response = (
        axum::http::StatusCode::ACCEPTED,
        Json(serde_json::json!({
            "workspace_id": result.workspace_id,
            "operation_id": result.operation_id,
            "status": result.status,
        })),
    )
        .into_response();
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        "no-store"
            .parse()
            .map_err(|_| ManagerError::Service(anyhow::anyhow!("invalid cache-control header")))?,
    );
    Ok(response)
}

#[derive(Deserialize)]
pub struct CreateRuntimeChatRequest {
    pub workspace_id: String,
    pub ticket_id: String,
    pub prompt: String,
}

#[derive(Deserialize)]
pub struct SendRuntimeChatMessageRequest {
    pub message_key: String,
    pub prompt: String,
    pub ticket_id: Option<String>,
    pub role: Option<String>,
}

pub(crate) fn chat_delivery_marker(chat: &str, message_key: &str) -> String {
    use sha2::{Digest, Sha256};

    let digest = Sha256::digest(format!("{chat}\0{message_key}").as_bytes());
    format!("<!-- openflows-delivery:{digest:x} -->")
}

pub(crate) fn chat_message_contains_marker(
    message: &coder_client::types::ChatMessage,
    marker: &str,
) -> bool {
    message.content_raw.as_array().is_some_and(|parts| {
        parts.iter().any(|part| {
            part.get("text")
                .or_else(|| part.get("content"))
                .and_then(serde_json::Value::as_str)
                .is_some_and(|text| text.contains(marker))
        })
    })
}

type RuntimeChatWorkspaceRow = (
    Option<String>,
    Option<String>,
    Option<uuid::Uuid>,
    Option<String>,
    Option<String>,
    String,
);

/// Nexus asks Manager to create a Chat owned by the tenant creator. Manager
/// uses its operator credential; Coder verifies impersonation authority and
/// executes the Chat with the creator's permissions. No Coder token reaches
/// the workspace.
pub async fn create_chat(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<CreateRuntimeChatRequest>,
) -> Result<Response, ManagerError> {
    let services = state
        .services()
        .ok_or_else(|| ManagerError::api("SERVICE_UNAVAILABLE", "service unavailable"))?;
    let scope = authenticate_runtime(services, &headers).await?;
    if scope.workspace_role != "nexus" {
        return Err(ManagerError::api(
            "FORBIDDEN",
            "only Nexus can start worker chats",
        ));
    }
    let workspace_id = crate::runtime::workspaces::parse_workspace_id(&body.workspace_id)?;
    if body.ticket_id.is_empty()
        || body.ticket_id.len() > 128
        || body.prompt.trim().is_empty()
        || body.prompt.len() > 32_768
    {
        return Err(ManagerError::InvalidInput("invalid chat assignment".into()));
    }
    let mut tx = services.db.pool().begin().await?;
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1::text, 0))")
        .bind(workspace_id.0)
        .execute(&mut *tx)
        .await?;
    let row: Option<RuntimeChatWorkspaceRow> = sqlx::query_as(
        "SELECT w.coder_workspace_id, w.ticket_id, t.owner_user_id,
                o.coder_organization_id, l.coder_user_id, w.role
           FROM workspaces w
           JOIN tenants t ON t.id=w.tenant_id AND t.organization_id=w.organization_id
           JOIN organizations o ON o.id=w.organization_id
           LEFT JOIN coder_user_links l ON l.user_id=t.owner_user_id
          WHERE w.id=$1 AND w.tenant_id=$2 AND w.organization_id=$3
            AND w.desired_state='running' AND w.observed_state='running'",
    )
    .bind(workspace_id.0)
    .bind(scope.tenant_id.0)
    .bind(scope.organization_id.0)
    .fetch_optional(&mut *tx)
    .await?;
    let (coder_workspace, assigned_ticket, user_id, coder_org, coder_owner, role) =
        row.ok_or_else(|| ManagerError::not_found("running worker workspace"))?;
    if role == "nexus" || assigned_ticket.as_deref() != Some(&body.ticket_id) {
        return Err(ManagerError::api(
            "FORBIDDEN",
            "workspace assignment does not match",
        ));
    }
    let coder_workspace =
        coder_workspace.ok_or_else(|| ManagerError::not_found("Coder workspace"))?;
    let coder_org = coder_org.ok_or_else(|| ManagerError::not_found("Coder organization"))?;
    let coder_owner = coder_owner.ok_or_else(|| {
        ManagerError::api(
            "CODER_REAUTH_REQUIRED",
            "tenant creator must link a Coder account",
        )
    })?;
    let owner_user_id = user_id.ok_or_else(|| {
        ManagerError::api(
            "CODER_REAUTH_REQUIRED",
            "tenant creator must link a Coder account",
        )
    })?;
    let token_ref = std::env::var("OPENFLOWS_CODER_OPERATOR_TOKEN_REF")
        .map_err(|_| ManagerError::Config("Coder operator token reference is required".into()))?;
    let token_bytes = services
        .secret_provider
        .get(&token_ref)
        .await
        .map_err(|_| {
            ManagerError::api(
                "CODER_CHAT_UNAVAILABLE",
                "Coder operator credential is unavailable",
            )
            .retryable(true)
        })?;
    let token = zeroize::Zeroizing::new(
        String::from_utf8(token_bytes)
            .map_err(|_| ManagerError::Config("Coder operator token is invalid".into()))?,
    );
    if token.trim().is_empty() {
        return Err(ManagerError::Config("Coder operator token is empty".into()));
    }
    let coder_url = std::env::var("CODER_URL")
        .map_err(|_| ManagerError::Config("CODER_URL is required".into()))?;
    let client = coder_client::CoderClient::new(&coder_url, token.trim());
    let labels = coder_client::types::build_chat_labels(
        &body.ticket_id,
        &role,
        "openflows",
        &scope.tenant_id.to_string(),
    );
    let existing: Option<(String, String)> = sqlx::query_as(
        "SELECT coder_chat_id, coder_workspace_id FROM runtime_chats WHERE workspace_id=$1 AND ticket_id=$2",
    )
    .bind(workspace_id.0)
    .bind(&body.ticket_id)
    .fetch_optional(&mut *tx)
    .await?;
    if let Some((chat_id, bound_workspace)) = existing {
        if bound_workspace == coder_workspace {
            let live_chat = client.get_chat_opt(&chat_id).await.map_err(|error| {
                tracing::warn!(%error, workspace_id = %body.workspace_id, "Coder Chat lookup failed");
                ManagerError::api("CODER_CHAT_UNAVAILABLE", "could not verify the worker Chat")
                    .retryable(true)
            })?;
            if let Some(chat) = live_chat {
                if chat.owner_id != coder_owner
                    || chat.workspace_id != coder_workspace
                    || chat.labels != labels
                {
                    return Err(ManagerError::api(
                        "CODER_SCOPE_MISMATCH",
                        "stored Coder Chat does not match the tenant workspace",
                    ));
                }
                // Preserve same-Chat recovery: a Chat that failed or is waiting
                // on a temporary model/tool error must not be returned unchanged
                // on every retry, or the ticket stays stuck forever. Nudge it
                // with the same harness-aware resume prompt Nexus uses.
                if matches!(
                    chat.status(),
                    coder_client::types::ChatStatus::Error
                        | coder_client::types::ChatStatus::RequiresAction
                ) {
                    let owner_token = super::coder_identity::user_access_token(
                        services,
                        crate::id::UserId::from_uuid(owner_user_id),
                    )
                    .await?;
                    let owner_client =
                        coder_client::CoderClient::new(&coder_url, owner_token.trim());
                    owner_client
                        .send_chat_message(
                            &chat_id,
                            vec![coder_client::types::ChatInputPart::text(
                                "Resume work on this ticket. Check your phase with `openflows-harness status get` and dispatch with `openflows-harness dispatch read`. Continue from there.",
                            )],
                        )
                        .await
                        .map_err(|error| {
                            tracing::warn!(%error, chat_id=%chat_id, "Coder Chat recovery failed");
                            ManagerError::api("CODER_CHAT_UNAVAILABLE", "could not resume the worker Chat")
                                .retryable(true)
                        })?;
                }
                tx.commit().await?;
                return Ok(Json(
                    serde_json::json!({"chat_id":chat_id,"workspace_id":body.workspace_id,"created":false}),
                )
                .into_response());
            }
        }
        sqlx::query("DELETE FROM runtime_chats WHERE workspace_id=$1 AND ticket_id=$2")
            .bind(workspace_id.0)
            .bind(&body.ticket_id)
            .execute(&mut *tx)
            .await?;
    }
    // Reconcile a Coder Chat created just before a Manager crash, then persist
    // the ID before returning it to Nexus.
    let chats = client.list_chats().await.map_err(|error| {
        tracing::warn!(%error, workspace_id = %body.workspace_id, "Coder Chat reconciliation failed");
        ManagerError::api("CODER_CHAT_UNAVAILABLE", "could not inspect the tenant creator's Coder chats").retryable(true)
    })?;
    let (chat, created) = if let Some(chat) = chats.into_iter().find(|chat| {
        chat.workspace_id == coder_workspace
            && chat.owner_id == coder_owner
            && chat.labels == labels
    }) {
        (chat, false)
    } else {
        (
            client
            .create_chat(&coder_client::types::CreateChatRequest {
                organization_id: Some(coder_org),
                owner_id: Some(coder_owner.clone()),
                workspace_id: coder_workspace.clone(),
                model_config_id: None,
                content: vec![coder_client::types::ChatInputPart::text(&body.prompt)],
                labels: Some(labels),
            })
            .await
            .map_err(|error| {
                tracing::warn!(%error, workspace_id = %body.workspace_id, "Coder Chat creation failed");
                if error.to_string().contains("403 Forbidden") {
                    ManagerError::api("CODER_CHAT_FORBIDDEN", "Coder refused to create a Chat owned by the tenant creator")
                } else {
                    ManagerError::api("CODER_CHAT_UNAVAILABLE", "Coder could not create the worker Chat").retryable(true)
                }
            })?,
            true,
        )
    };
    if chat.owner_id != coder_owner {
        return Err(ManagerError::api(
            "CODER_SCOPE_MISMATCH",
            "Coder Chat owner differs from tenant creator",
        ));
    }
    sqlx::query("INSERT INTO runtime_chats(workspace_id,ticket_id,coder_workspace_id,coder_chat_id) VALUES($1,$2,$3,$4)")
        .bind(workspace_id.0)
        .bind(&body.ticket_id)
        .bind(&coder_workspace)
        .bind(&chat.id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(Json(
        serde_json::json!({"chat_id":chat.id,"workspace_id":body.workspace_id,"created":created}),
    )
    .into_response())
}

/// Send a lifecycle or review follow-up to a Chat already bound to this tenant.
/// Nexus never receives the Coder operator credential. The durable message key
/// makes repeated controller polls idempotent.
pub async fn send_chat_message(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(chat): Path<String>,
    Json(body): Json<SendRuntimeChatMessageRequest>,
) -> Result<Response, ManagerError> {
    let services = state
        .services()
        .ok_or_else(|| ManagerError::api("SERVICE_UNAVAILABLE", "service unavailable"))?;
    let scope = authenticate_runtime(services, &headers).await?;
    if scope.workspace_role != "nexus" {
        return Err(ManagerError::api(
            "FORBIDDEN",
            "only Nexus can message worker chats",
        ));
    }
    if uuid::Uuid::parse_str(&chat).is_err()
        || body.message_key.is_empty()
        || body.message_key.len() > 256
        || body.prompt.trim().is_empty()
        || body.prompt.len() > 32_768
    {
        return Err(ManagerError::InvalidInput("invalid chat message".into()));
    }

    let mut tx = services.db.pool().begin().await?;
    let delivery_lock = format!("{chat}:{}", body.message_key);
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
        .bind(&delivery_lock)
        .execute(&mut *tx)
        .await?;
    let scoped: Option<(String, Option<uuid::Uuid>)> = sqlx::query_as(
        "SELECT rc.coder_chat_id, t.owner_user_id FROM runtime_chats rc
           JOIN workspaces w ON w.id=rc.workspace_id
           JOIN tenants t ON t.id=w.tenant_id AND t.organization_id=w.organization_id
          WHERE rc.coder_chat_id=$1 AND w.tenant_id=$2 AND w.organization_id=$3
            AND ($4::text IS NULL OR (w.ticket_id=$4 AND rc.ticket_id=$4
              AND w.role=$5 AND w.desired_state='running' AND w.observed_state='running'
              AND w.coder_workspace_id=rc.coder_workspace_id))",
    )
    .bind(&chat)
    .bind(scope.tenant_id.0)
    .bind(scope.organization_id.0)
    .bind(&body.ticket_id)
    .bind(&body.role)
    .fetch_optional(&mut *tx)
    .await?;
    let (_, owner_user_id) = scoped.ok_or_else(|| ManagerError::not_found("runtime Chat"))?;
    let owner_user_id = owner_user_id.ok_or_else(|| {
        ManagerError::api(
            "CODER_REAUTH_REQUIRED",
            "tenant creator must link a Coder account",
        )
    })?;

    let delivered: bool = sqlx::query_scalar(
        "SELECT EXISTS(
            SELECT 1 FROM runtime_chat_messages
             WHERE coder_chat_id=$1 AND message_key=$2
        )",
    )
    .bind(&chat)
    .bind(&body.message_key)
    .fetch_one(&mut *tx)
    .await?;
    if delivered {
        tx.commit().await?;
        return Ok(Json(serde_json::json!({"queued":false,"duplicate":true})).into_response());
    }

    // Coder permits only the Chat owner to append messages. The operator may
    // provision a Chat on behalf of that owner, but its token cannot resume it.
    // Exchange the tenant creator's retained OAuth refresh credential inside
    // Manager; never expose the resulting token to Nexus or the workspace.
    let token = super::coder_identity::user_access_token(
        services,
        crate::id::UserId::from_uuid(owner_user_id),
    )
    .await?;
    let coder_url = std::env::var("CODER_URL")
        .map_err(|_| ManagerError::Config("CODER_URL is required".into()))?;
    let coder = coder_client::CoderClient::new(&coder_url, token.trim());
    let delivery_marker = chat_delivery_marker(&chat, &body.message_key);
    let already_received = coder
        .get_chat_messages(&chat, 200)
        .await
        .map_err(|error| {
            tracing::warn!(%error, chat_id=%chat, "Coder Chat delivery reconciliation failed");
            ManagerError::api(
                "CODER_CHAT_UNAVAILABLE",
                "Coder could not reconcile the worker Chat",
            )
            .retryable(true)
        })?
        .iter()
        .any(|message| chat_message_contains_marker(message, &delivery_marker));
    let already_received = if already_received {
        true
    } else {
        crate::human_handoffs::find_prior_delivery(&coder, &chat, &delivery_marker)
            .await
            .map_err(|error| {
                tracing::warn!(%error, chat_id=%chat, "Coder Chat history reconciliation failed");
                ManagerError::api(
                    "CODER_CHAT_UNAVAILABLE",
                    "Coder could not reconcile the worker Chat",
                )
                .retryable(true)
            })?
    };
    if already_received {
        sqlx::query(
            "INSERT INTO runtime_chat_messages(coder_chat_id,message_key) VALUES($1,$2)
             ON CONFLICT DO NOTHING",
        )
        .bind(&chat)
        .bind(&body.message_key)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        return Ok(Json(serde_json::json!({"queued":false,"duplicate":true})).into_response());
    }

    let delivery_prompt = format!("{}\n\n{}", body.prompt.trim_end(), delivery_marker);
    coder
        .send_chat_message(
            &chat,
            vec![coder_client::types::ChatInputPart::text(delivery_prompt)],
        )
        .await
        .map_err(|error| {
            tracing::warn!(%error, chat_id=%chat, "Coder Chat follow-up failed");
            ManagerError::api(
                "CODER_CHAT_UNAVAILABLE",
                "Coder could not message the worker Chat",
            )
            .retryable(true)
        })?;
    sqlx::query("INSERT INTO runtime_chat_messages(coder_chat_id,message_key) VALUES($1,$2)")
        .bind(&chat)
        .bind(&body.message_key)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(Json(serde_json::json!({"queued":true,"duplicate":false})).into_response())
}

pub async fn get_workspace(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(workspace): Path<String>,
) -> Result<Json<crate::runtime::workspaces::RuntimeWorkspaceStatus>, ManagerError> {
    let services = state
        .services()
        .ok_or_else(|| ManagerError::api("SERVICE_UNAVAILABLE", "service unavailable"))?;
    let scope = authenticate_runtime(services, &headers).await?;
    let workspace_id = crate::runtime::workspaces::parse_workspace_id(&workspace)?;
    Ok(Json(
        services
            .runtime_workspaces
            .get_workspace(&scope, workspace_id)
            .await?,
    ))
}

pub async fn stop_workspace(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(workspace): Path<String>,
) -> Result<Response, ManagerError> {
    mutate_workspace(state, headers, workspace, false).await
}

pub async fn delete_workspace(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(workspace): Path<String>,
) -> Result<Response, ManagerError> {
    mutate_workspace(state, headers, workspace, true).await
}

async fn mutate_workspace(
    state: AppState,
    headers: HeaderMap,
    workspace: String,
    delete: bool,
) -> Result<Response, ManagerError> {
    let services = state
        .services()
        .ok_or_else(|| ManagerError::api("SERVICE_UNAVAILABLE", "service unavailable"))?;
    let scope = authenticate_runtime(services, &headers).await?;
    let idempotency_key = crate::routes::organizations::idempotency_key(&headers)?;
    let workspace_id = crate::runtime::workspaces::parse_workspace_id(&workspace)?;
    let result = services
        .runtime_workspaces
        .mutate_worker(&scope, workspace_id, delete, &idempotency_key)
        .await?;
    Ok((axum::http::StatusCode::ACCEPTED, Json(result)).into_response())
}

/// `POST /runtime/heartbeat` — a workspace principal reports its observed
/// readiness. Cannot change ownership or role.
pub async fn heartbeat(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<crate::runtime::HeartbeatResponse>, ManagerError> {
    let services = state
        .services()
        .ok_or_else(|| ManagerError::api("SERVICE_UNAVAILABLE", "service unavailable"))?;
    let scope = authenticate_runtime(services, &headers).await?;
    let result = services.runtime_workspaces.heartbeat(&scope).await?;
    Ok(Json(result))
}

/// `POST /runtime/refresh` — rotate the workspace's runtime credential. The new
/// secret is returned exactly once; rotation does not rely on a workspace
/// rebuild.
#[derive(Serialize)]
pub struct RefreshResponse {
    pub workspace_id: String,
    pub access_token: String,
    pub access_expires_at: chrono::DateTime<chrono::Utc>,
    pub refresh_token: String,
    pub refresh_expires_at: chrono::DateTime<chrono::Utc>,
    pub generation: i64,
}

pub async fn refresh(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Response, ManagerError> {
    let services = state
        .services()
        .ok_or_else(|| ManagerError::api("SERVICE_UNAVAILABLE", "service unavailable"))?;
    let bearer = bearer_token(&headers)
        .ok_or_else(|| ManagerError::api("UNAUTHORIZED", "refresh credential required"))?;
    let issued = services
        .runtime_credentials
        .refresh_session(&bearer)
        .await?;
    let body = RefreshResponse {
        workspace_id: issued.workspace_id.to_string(),
        access_token: issued.access_secret,
        access_expires_at: issued.access_expires_at,
        refresh_token: issued.refresh_secret,
        refresh_expires_at: issued.refresh_expires_at,
        generation: issued.generation,
    };
    let mut response = Json(body).into_response();
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        "no-store"
            .parse()
            .map_err(|_| ManagerError::Service(anyhow::anyhow!("invalid cache-control header")))?,
    );
    Ok(response)
}

/// `POST /runtime/revoke` — a workspace principal revokes its own runtime
/// issuance (advances the workspace generation so no previously issued
/// credential can authenticate). Used on shutdown and to support rotation
/// without a rebuild.
pub async fn revoke(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<axum::http::StatusCode, ManagerError> {
    let services = state
        .services()
        .ok_or_else(|| ManagerError::api("SERVICE_UNAVAILABLE", "service unavailable"))?;
    let scope = authenticate_runtime(services, &headers).await?;
    services
        .runtime_credentials
        .revoke(scope.workspace_id)
        .await?;
    Ok(axum::http::StatusCode::NO_CONTENT)
}

/// A conservative safe-branch check: letters, digits, underscores, hyphens,
/// slashes, dots; reject whitespace, control chars, `..`, and leading `-`.
fn safe_branch(branch: &str) -> bool {
    !branch.is_empty()
        && !branch.starts_with('-')
        && !branch.contains("..")
        && branch
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-' || b == b'/' || b == b'.')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn delivery_markers_are_stable_and_detected_in_chat_content() {
        let marker = chat_delivery_marker("chat-1", "blocked:7");
        assert_eq!(marker, chat_delivery_marker("chat-1", "blocked:7"));
        assert_ne!(marker, chat_delivery_marker("chat-1", "blocked:8"));
        let message = coder_client::types::ChatMessage {
            id: "42".into(),
            chat_id: "chat-1".into(),
            role: "user".into(),
            content_raw: serde_json::json!([{"type":"text","text":format!("resume\n{marker}")}]),
            created_at_raw: String::new(),
        };
        assert!(chat_message_contains_marker(&message, &marker));
    }
}
