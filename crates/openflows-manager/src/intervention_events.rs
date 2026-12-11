//! Durable projection of informational lifecycle events.
use crate::{
    error::ManagerError,
    id::{OrganizationId, TenantId},
};
use config::intervention::{DecisionType, InterventionEvent, Mode, POLICY_VERSION};
use sqlx::PgPool;
use uuid::Uuid;

pub async fn reconcile(
    pool: &PgPool,
    organization_id: OrganizationId,
    tenant_id: TenantId,
    event: &InterventionEvent,
    current_version: u64,
) -> Result<(), ManagerError> {
    let mode: Option<String> =
        sqlx::query_scalar("SELECT mode FROM tenant_notification_settings WHERE tenant_id=$1")
            .bind(tenant_id.0)
            .fetch_optional(pool)
            .await?;
    let mode = if mode.as_deref() == Some("hands_on") {
        Mode::HandsOn
    } else {
        Mode::Autopilot
    };
    let outcome = event
        .outcome(mode, POLICY_VERSION)
        .map_err(|e| ManagerError::InvalidInput(e.to_string()))?;
    if outcome.decision != DecisionType::Informational {
        return Ok(());
    }
    let key = event
        .deduplication_key(POLICY_VERSION)
        .map_err(|e| ManagerError::InvalidInput(e.to_string()))?;
    let id = Uuid::new_v4();
    let event_type = serde_json::to_value(event.event_type)
        .map_err(|e| ManagerError::InvalidInput(e.to_string()))?
        .as_str()
        .unwrap()
        .to_owned();
    let mut tx = pool.begin().await?;
    // Match the action projector lock so a delayed pass cannot reopen an
    // informational event after a newer lifecycle observation has committed.
    let tenant: Option<Uuid> =
        sqlx::query_scalar("SELECT id FROM tenants WHERE id=$1 AND organization_id=$2 FOR UPDATE")
            .bind(tenant_id.0)
            .bind(organization_id.0)
            .fetch_optional(&mut *tx)
            .await?;
    if tenant.is_none() {
        return Err(ManagerError::not_found("tenant"));
    }
    let latest: Option<i64> = sqlx::query_scalar(
        "SELECT source_version FROM human_action_cursors
         WHERE tenant_id=$1 AND ticket_id=$2 AND source='lifecycle'",
    )
    .bind(tenant_id.0)
    .bind(&event.ticket_id)
    .fetch_optional(&mut *tx)
    .await?;
    let current =
        latest == Some(current_version as i64) && event.lifecycle_version == current_version;
    let status = if current { "pending" } else { "superseded" };
    let inserted: Option<Uuid> = sqlx::query_scalar(
        "INSERT INTO human_intervention_events
         (id,organization_id,tenant_id,ticket_id,event_key,event_type,source_version,
          phase,revision,review_round,tested_head,pr_number,status)
         VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13)
         ON CONFLICT (tenant_id,event_key) DO NOTHING RETURNING id",
    )
    .bind(id)
    .bind(organization_id.0)
    .bind(tenant_id.0)
    .bind(&event.ticket_id)
    .bind(&key)
    .bind(&event_type)
    .bind(event.lifecycle_version as i64)
    .bind(event.phase.as_str())
    .bind(event.revision as i64)
    .bind(event.review_round as i64)
    .bind(&event.tested_head)
    .bind(event.pr_number.map(|n| n as i64))
    .bind(status)
    .fetch_optional(&mut *tx)
    .await?;
    if current {
        sqlx::query(
            "UPDATE human_intervention_events SET status='superseded'
          WHERE tenant_id=$1 AND ticket_id=$2 AND status='pending' AND event_key<>$3
            AND (source_version<$4 OR $5='done')",
        )
        .bind(tenant_id.0)
        .bind(&event.ticket_id)
        .bind(&key)
        .bind(event.lifecycle_version as i64)
        .bind(&event_type)
        .execute(&mut *tx)
        .await?;
        let event_id = if let Some(id) = inserted {
            Some(id)
        } else {
            sqlx::query_scalar(
                "SELECT id FROM human_intervention_events
                WHERE tenant_id=$1 AND event_key=$2 AND status='pending'",
            )
            .bind(tenant_id.0)
            .bind(&key)
            .fetch_optional(&mut *tx)
            .await?
        };
        if let Some(id) = event_id {
            let recipient: Option<Uuid> = sqlx::query_scalar(
                "SELECT u.id FROM tenants t JOIN organizations o ON o.id=t.organization_id
                 LEFT JOIN tenant_notification_settings s ON s.tenant_id=t.id
                 JOIN users u ON u.id=COALESCE(s.primary_user_id,
                   (SELECT m2.user_id FROM memberships m2 JOIN users u2 ON u2.id=m2.user_id
                    JOIN user_email_contacts c2 ON c2.user_id=m2.user_id
                    WHERE m2.organization_id=o.id AND m2.status='active' AND m2.role='admin'
                      AND u2.status='active' ORDER BY (m2.user_id=o.owner_user_id) DESC,m2.user_id LIMIT 1))
                 JOIN memberships m ON m.organization_id=o.id AND m.user_id=u.id
                 JOIN user_email_contacts c ON c.user_id=u.id
                 WHERE t.id=$1 AND t.organization_id=$2 AND o.status='ready'
                   AND t.desired_state NOT IN ('deleting','deleted')
                   AND u.status='active' AND m.status='active'
                   AND (m.role='admin' OR u.id=o.owner_user_id)
                   AND NOT EXISTS (SELECT 1 FROM user_email_opt_outs x WHERE x.user_id=u.id)",
            ).bind(tenant_id.0).bind(organization_id.0).fetch_optional(&mut *tx).await?;
            if let Some(recipient) = recipient {
                sqlx::query(
                    "INSERT INTO human_notification_deliveries
                 (id,event_id,organization_id,tenant_id,event_key,recipient_user_id,kind,status)
                 SELECT $1,$2,$3,$4,$5,$6,$7,'pending'
                 WHERE NOT EXISTS (
                    SELECT 1 FROM human_notification_deliveries d
                    JOIN human_intervention_events e ON e.id=d.event_id
                    WHERE e.tenant_id=$4 AND e.ticket_id=$8 AND e.phase=$9
                      AND e.source_version=$10 AND d.recipient_user_id=$6
                      AND d.status IN ('pending','delivered'))
                 ON CONFLICT DO NOTHING",
                )
                .bind(Uuid::new_v4())
                .bind(id)
                .bind(organization_id.0)
                .bind(tenant_id.0)
                .bind(&key)
                .bind(recipient)
                .bind(if event.phase == config::lifecycle::Phase::Done {
                    "completion_summary"
                } else {
                    "phase_milestone"
                })
                .bind(&event.ticket_id)
                .bind(event.phase.as_str())
                .bind(event.lifecycle_version as i64)
                .execute(&mut *tx)
                .await?;
            }
        }
    }
    tx.commit().await?;
    Ok(())
}
