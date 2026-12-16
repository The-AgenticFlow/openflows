use crate::error::ManagerError;
use crate::server::AppState;
use axum::extract::{Query, State};
use axum::http::HeaderMap;
use axum::Json;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::runtime::authenticate_runtime;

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
    // A handoff Manager has superseded, because its request went stale before
    // Nexus read it, must not come back as delivered. One marked failed by an
    // outage is still awaiting Nexus and is acknowledged like a pending one.
    sqlx::query(
        "UPDATE human_action_handoffs SET status='delivered',delivered_at=now(),updated_at=now()
         WHERE decision_id = ANY($1) AND organization_id=$2 AND tenant_id=$3 AND ticket_id=$4
           AND role='nexus' AND status IN ('pending','failed')",
    )
    .bind(&body.decision_ids)
    .bind(scope.organization_id.0)
    .bind(scope.tenant_id.0)
    .bind(&body.ticket_id)
    .execute(services.db.pool())
    .await?;
    Ok(Json("acknowledged"))
}
