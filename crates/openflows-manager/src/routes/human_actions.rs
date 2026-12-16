//! Authenticated human responses. A response is durable advice to Nexus;
//! GitHub approval and lifecycle transitions remain separate mandatory gates.

use crate::audit::{self, AuditEvent};
use crate::error::ManagerError;
use crate::id::{OrganizationId, TenantId};
use crate::organizations::policy::Policy;
use crate::routes::organizations::{
    authenticated_user, parse_org, request_id, require_csrf_for_browser,
};
use crate::server::AppState;
use axum::extract::{Path, State};
use axum::http::HeaderMap;
use axum::Json;
use serde::{Deserialize, Serialize};
use sqlx::PgPool;
use uuid::Uuid;

#[derive(Debug, Serialize, sqlx::FromRow)]
pub struct ActionRequest {
    pub id: Uuid,
    pub ticket_id: String,
    pub action_kind: String,
    pub assignment_key: String,
    pub phase: String,
    pub revision: i64,
    pub review_round: i64,
    pub tested_head: Option<String>,
    pub pr_number: Option<i64>,
    pub status: String,
    pub handoff_status: Option<String>,
    pub handoff_attempts: Option<i32>,
    pub handoff_error: Option<String>,
}

#[derive(sqlx::FromRow)]
struct LockedAction {
    ticket_id: String,
    source: String,
    action_kind: String,
    artifact_key: String,
    assignment_key: String,
    phase: String,
    source_version: i64,
    revision: i64,
    review_round: i64,
    tested_head: Option<String>,
    pr_number: Option<i64>,
    status: String,
}

#[derive(Deserialize)]
pub struct SubmitDecision {
    pub action: String,
    #[serde(default)]
    pub rationale: String,
}

#[derive(Serialize)]
pub struct DecisionResult {
    pub decision_id: Uuid,
    pub status: &'static str,
}

fn ids(
    org: &str,
    tenant: &str,
    request: &str,
) -> Result<(OrganizationId, TenantId, Uuid), ManagerError> {
    let org = parse_org(org)?;
    let tenant = tenant
        .parse::<Uuid>()
        .map(TenantId::from_uuid)
        .map_err(|_| ManagerError::InvalidInput("invalid tenant id".into()))?;
    let request = request
        .parse::<Uuid>()
        .map_err(|_| ManagerError::InvalidInput("invalid request id".into()))?;
    Ok((org, tenant, request))
}

fn allowed(kind: &str, action: &str) -> bool {
    matches!(
        (kind, action),
        ("submit_approval", "approve" | "reject")
            | ("testing_approval", "approve" | "reject")
            | ("resolve_blocker" | "resume_chat", "answer" | "cancel")
            | ("recover_worker" | "repair_delivery", "retry" | "cancel")
    )
}

fn assigned(assignment: &str) -> bool {
    matches!(assignment, "tenant_reviewers" | "tenant_operators")
}

fn clean_rationale(raw: &str) -> Result<String, ManagerError> {
    if raw.len() > 16_000 {
        return Err(ManagerError::InvalidInput("rationale is too long".into()));
    }
    let clean: String = raw
        .chars()
        .filter(|c| !c.is_control() || *c == '\n' || *c == '\t')
        .map(|c| match c {
            '<' => '‹',
            '>' => '›',
            _ => c,
        })
        .take(4001)
        .collect();
    if clean.chars().count() > 4000 {
        return Err(ManagerError::InvalidInput("rationale is too long".into()));
    }
    Ok(clean.trim().to_owned())
}

async fn visible(
    pool: &PgPool,
    org: OrganizationId,
    tenant: TenantId,
    request: Uuid,
) -> Result<ActionRequest, ManagerError> {
    sqlx::query_as::<_, ActionRequest>(
        "SELECT r.id,r.ticket_id,r.action_kind,r.assignment_key,r.phase,r.revision,r.review_round,
                r.tested_head,r.pr_number,r.status,h.status AS handoff_status,
                h.attempts AS handoff_attempts,h.last_error AS handoff_error
         FROM human_action_requests r JOIN tenants t ON t.id=r.tenant_id
         LEFT JOIN human_action_handoffs h ON h.request_id=r.id
         WHERE r.id=$1 AND r.tenant_id=$2 AND r.organization_id=$3
           AND t.organization_id=$3 AND t.desired_state NOT IN ('deleting','deleted')",
    )
    .bind(request)
    .bind(tenant.0)
    .bind(org.0)
    .fetch_optional(pool)
    .await?
    .ok_or_else(|| ManagerError::not_found("action request"))
}

pub async fn get(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((org, tenant, request)): Path<(String, String, String)>,
) -> Result<Json<ActionRequest>, ManagerError> {
    let services = state
        .services()
        .ok_or_else(|| ManagerError::api("SERVICE_UNAVAILABLE", "service unavailable"))?;
    let principal = authenticated_user(&headers, &services.session_manager).await?;
    let (org, tenant, request) = ids(&org, &tenant, &request)?;
    let (membership, org_state) = services
        .org_repo
        .membership_and_org(org, principal.user_id)
        .await?;
    Policy::require_admin_view(membership.as_ref(), org_state.as_ref())?;
    let row = visible(services.db.pool(), org, tenant, request).await?;
    if !assigned(&row.assignment_key) {
        return Err(ManagerError::api(
            "FORBIDDEN",
            "request is not assigned to your role",
        ));
    }
    Ok(Json(row))
}

pub async fn submit(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((org, tenant, request)): Path<(String, String, String)>,
    Json(body): Json<SubmitDecision>,
) -> Result<Json<DecisionResult>, ManagerError> {
    let services = state
        .services()
        .ok_or_else(|| ManagerError::api("SERVICE_UNAVAILABLE", "service unavailable"))?;
    let principal = authenticated_user(&headers, &services.session_manager).await?;
    require_csrf_for_browser(&principal, &headers).await?;
    let (org, tenant, request) = ids(&org, &tenant, &request)?;
    let rationale = clean_rationale(&body.rationale)?;
    if matches!(body.action.as_str(), "answer" | "reject") && rationale.is_empty() {
        return Err(ManagerError::InvalidInput("a rationale is required".into()));
    }
    let mut tx = services.db.pool().begin().await?;
    let (membership, org_state) = services
        .org_repo
        .lock_policy(&mut tx, org, principal.user_id)
        .await?;
    Policy::require_admin(membership.as_ref(), org_state.as_ref())?;
    // Lock the tenant before the request, matching reconcile's lock order.
    let exists: Option<Uuid> = sqlx::query_scalar(
        "SELECT id FROM tenants WHERE id=$1 AND organization_id=$2
         AND desired_state NOT IN ('deleting','deleted') FOR UPDATE",
    )
    .bind(tenant.0)
    .bind(org.0)
    .fetch_optional(&mut *tx)
    .await?;
    if exists.is_none() {
        return Err(ManagerError::not_found("action request"));
    }
    let row: Option<LockedAction> = sqlx::query_as(
        "SELECT ticket_id,source,action_kind,artifact_key,assignment_key,phase,source_version,
                revision,review_round,tested_head,pr_number,status
         FROM human_action_requests WHERE id=$1 AND tenant_id=$2 AND organization_id=$3 FOR UPDATE",
    )
    .bind(request)
    .bind(tenant.0)
    .bind(org.0)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(LockedAction {
        ticket_id: ticket,
        source,
        action_kind: kind,
        artifact_key: artifact,
        assignment_key: assignment,
        phase,
        source_version: version,
        revision,
        review_round: round,
        tested_head: head,
        pr_number: pr,
        status,
    }) = row
    else {
        return Err(ManagerError::not_found("action request"));
    };
    if !assigned(&assignment) {
        return Err(ManagerError::api(
            "FORBIDDEN",
            "request is not assigned to your role",
        ));
    }
    if !allowed(&kind, &body.action) {
        return Err(ManagerError::InvalidInput(
            "action is not allowed for this request".into(),
        ));
    }
    if status == "resolved" {
        let prior: Option<(Uuid, Uuid, String, String)> = sqlx::query_as(
            "SELECT id,actor_user_id,action,rationale FROM human_action_decisions WHERE request_id=$1")
            .bind(request).fetch_optional(&mut *tx).await?;
        if let Some((id, actor, action, text)) = prior {
            if actor == principal.user_id.0 && action == body.action && text == rationale {
                return Ok(Json(DecisionResult {
                    decision_id: id,
                    status: "accepted",
                }));
            }
        }
        return Err(ManagerError::api(
            "ACTION_STALE",
            "request was already answered",
        ));
    }
    if status != "pending" {
        return Err(ManagerError::api(
            "ACTION_EXPIRED",
            "request is no longer current",
        ));
    }
    let namespace = tenant.to_string();
    let store = if let Some(url) = state.config.runtime_redis_url.as_deref() {
        pocketflow_core::SharedStore::new_redis_with_tenant(url, Some(namespace))
            .await
            .map_err(ManagerError::Service)?
    } else if state.store().tenant() == namespace {
        state.store().clone()
    } else {
        return Err(ManagerError::api(
            "SERVICE_UNAVAILABLE",
            "tenant lifecycle store unavailable",
        ));
    };
    let current = store
        .lifecycle(&ticket)
        .await
        .map_err(|_| ManagerError::api("SERVICE_UNAVAILABLE", "current lifecycle unavailable"))?;
    let current_pr = current.pr_number.and_then(|n| i64::try_from(n).ok());
    let mut responsible_role = current.role.clone();
    if current.phase.as_str() != phase
        || current.revision != u64::try_from(revision).unwrap_or_default()
        || current.review_round != u64::try_from(round).unwrap_or_default()
        || current.head != head
        || current_pr != pr
        || current.phase == config::lifecycle::Phase::Done
    {
        return Err(ManagerError::api(
            "ACTION_STALE",
            "request no longer matches the current lifecycle",
        ));
    }
    if source == "lifecycle" {
        if current.version != u64::try_from(version).unwrap_or_default() {
            return Err(ManagerError::api(
                "ACTION_STALE",
                "lifecycle version changed",
            ));
        }
    } else if source == "controller_escalation" {
        use config::state::{Ticket, TicketStatus};
        let tickets: Vec<Ticket> = store.get_typed("tickets").await.ok_or_else(|| {
            ManagerError::api("SERVICE_UNAVAILABLE", "current ticket state unavailable")
        })?;
        let Some(ticket_state) = tickets.iter().find(|t| t.id == ticket) else {
            return Err(ManagerError::api(
                "ACTION_STALE",
                "ticket is no longer current",
            ));
        };
        let TicketStatus::AwaitingHuman {
            worker_id,
            reason,
            kind: escalation_kind,
            ..
        } = &ticket_state.status
        else {
            return Err(ManagerError::api(
                "ACTION_STALE",
                "escalation is no longer current",
            ));
        };
        let expected_kind = if escalation_kind.as_deref() == Some("vessel_blocker") {
            "resolve_blocker"
        } else {
            "recover_worker"
        };
        if kind != expected_kind
            || version != i64::from(ticket_state.attempts) * 2 + 1
            || artifact != format!("{}/{}/{}", ticket_state.attempts, worker_id, reason)
        {
            return Err(ManagerError::api("ACTION_STALE", "escalation changed"));
        }
        responsible_role = worker_id.split('-').next().unwrap_or("nexus").to_owned();
    } else {
        return Err(ManagerError::api("ACTION_STALE", "unknown action source"));
    }
    if kind == "submit_approval" && (phase != "submit" || pr.is_none() || head.is_none()) {
        return Err(ManagerError::api(
            "ACTION_STALE",
            "PR identity is no longer current",
        ));
    }
    if kind == "resolve_blocker" && source == "lifecycle" && phase != "blocked" {
        return Err(ManagerError::api(
            "ACTION_STALE",
            "blocker is no longer current",
        ));
    }
    let id = Uuid::new_v4();
    let before =
        serde_json::json!({"request":"pending","lifecycle_version":current.version,"phase":phase});
    let after = serde_json::json!({"request":"resolved","effect":"agent_advice","lifecycle_version":current.version});
    sqlx::query(
        "INSERT INTO human_action_decisions
         (id,request_id,organization_id,tenant_id,actor_user_id,action,rationale,artifact_key,previous_state,new_state)
         VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10)")
        .bind(id).bind(request).bind(org.0).bind(tenant.0).bind(principal.user_id.0)
        .bind(&body.action).bind(&rationale).bind(&artifact).bind(&before).bind(&after)
        .execute(&mut *tx).await?;
    sqlx::query("UPDATE human_action_requests SET status='resolved',decision_id=$2,closed_at=now(),updated_at=now() WHERE id=$1")
        .bind(request).bind(id).execute(&mut *tx).await?;
    let handoff_role = if body.action == "answer" {
        if source == "lifecycle" && phase == "blocked" {
            "forge"
        } else {
            responsible_role.as_str()
        }
    } else {
        "nexus"
    };
    crate::human_handoffs::enqueue(&mut tx, request, id, handoff_role, &body.action, &rationale)
        .await?;
    audit::insert_in_tx(
        &mut tx,
        &AuditEvent::new(format!("human_action.{}", body.action))
            .organization(org)
            .actor(principal.user_id)
            .resource("human_action_request", request)
            .request_id(request_id(&headers)),
    )
    .await?;
    tx.commit().await?;
    Ok(Json(DecisionResult {
        decision_id: id,
        status: "accepted",
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn actions_are_explicit_and_text_is_bounded() {
        assert!(allowed("submit_approval", "reject"));
        assert!(!allowed("submit_approval", "answer"));
        assert!(!allowed("unknown", "approve"));
        assert!(assigned("tenant_reviewers"));
        assert!(!assigned("other"));
        assert_eq!(clean_rationale("<fix>\u{0} now").unwrap(), "‹fix› now");
        assert!(clean_rationale(&"x".repeat(4001)).is_err());
    }
}
