//! Ordered PostgreSQL projection of committed human-action facts.
//!
//! The caller obtains the fact from the authoritative tenant store. Replaying
//! a fact is safe, including after a newer fact has already been projected.

use crate::error::ManagerError;
use crate::id::{OrganizationId, TenantId};
use serde::{Deserialize, Serialize};
use sqlx::PgPool;
use uuid::Uuid;

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct CurrentAction {
    pub event_key: String,
    pub action_kind: String,
    pub artifact_key: String,
    pub assignment_key: String,
    pub phase: String,
    pub revision: i64,
    pub review_round: i64,
    pub tested_head: Option<String>,
    pub pr_number: Option<i64>,
}

#[derive(Debug, Clone)]
pub struct ObservedFact {
    pub organization_id: OrganizationId,
    pub tenant_id: TenantId,
    pub ticket_id: String,
    /// `lifecycle` or the name of a durable escalation source.
    pub source: String,
    pub source_version: i64,
    /// Stable identity of the source fact, including facts with no action.
    pub source_key: String,
    pub action: Option<CurrentAction>,
    pub terminal: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReconcileResult {
    Stale,
    Unchanged,
    Advanced,
}

pub async fn reconcile(
    pool: &PgPool,
    fact: &ObservedFact,
) -> Result<ReconcileResult, ManagerError> {
    if fact.ticket_id.is_empty()
        || fact.source.is_empty()
        || fact.source_key.is_empty()
        || fact.source_version < 0
        || fact.action.as_ref().is_some_and(|action| {
            action.event_key.is_empty()
                || action.action_kind.is_empty()
                || action.artifact_key.is_empty()
                || action.assignment_key.is_empty()
                || action.phase.is_empty()
                || action.revision < 0
                || action.review_round < 0
        })
    {
        return Err(ManagerError::InvalidInput(
            "invalid human action fact".into(),
        ));
    }

    let mut tx = pool.begin().await?;
    // Serialize lifecycle and escalation observations for this tenant so a
    // late escalation cannot race a terminal lifecycle observation.
    let tenant_exists: Option<Uuid> =
        sqlx::query_scalar("SELECT id FROM tenants WHERE id=$1 AND organization_id=$2 FOR UPDATE")
            .bind(fact.tenant_id.0)
            .bind(fact.organization_id.0)
            .fetch_optional(&mut *tx)
            .await?;
    if tenant_exists.is_none() {
        return Err(ManagerError::not_found("tenant"));
    }
    if fact.terminal && (fact.source != "lifecycle" || fact.action.is_some()) {
        return Err(ManagerError::InvalidInput(
            "invalid terminal lifecycle fact".into(),
        ));
    }

    // The primary key serializes first-time and subsequent producers alike.
    sqlx::query(
        "INSERT INTO human_action_cursors
         (organization_id,tenant_id,ticket_id,source,source_version,source_key)
         VALUES ($1,$2,$3,$4,0,'') ON CONFLICT DO NOTHING",
    )
    .bind(fact.organization_id.0)
    .bind(fact.tenant_id.0)
    .bind(&fact.ticket_id)
    .bind(&fact.source)
    .execute(&mut *tx)
    .await?;
    let (version, key): (i64, String) = sqlx::query_as(
        "SELECT source_version,source_key FROM human_action_cursors
         WHERE tenant_id=$1 AND ticket_id=$2 AND source=$3 FOR UPDATE",
    )
    .bind(fact.tenant_id.0)
    .bind(&fact.ticket_id)
    .bind(&fact.source)
    .fetch_one(&mut *tx)
    .await?;
    if fact.source != "lifecycle" {
        let terminal: bool = sqlx::query_scalar(
            "SELECT COALESCE((SELECT terminal FROM human_action_cursors
              WHERE tenant_id=$1 AND ticket_id=$2 AND source='lifecycle'),false)",
        )
        .bind(fact.tenant_id.0)
        .bind(&fact.ticket_id)
        .fetch_one(&mut *tx)
        .await?;
        if terminal {
            return Ok(ReconcileResult::Stale);
        }
    }
    if !key.is_empty() && fact.source_version < version {
        return Ok(ReconcileResult::Stale);
    }
    if fact.terminal {
        sqlx::query(
            "UPDATE human_action_requests SET status='superseded',closed_at=now(),updated_at=now()
             WHERE tenant_id=$1 AND ticket_id=$2 AND status='pending'",
        )
        .bind(fact.tenant_id.0)
        .bind(&fact.ticket_id)
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "UPDATE human_notification_deliveries SET status='cancelled'
             WHERE tenant_id=$1 AND status='pending' AND request_id IN
              (SELECT id FROM human_action_requests WHERE tenant_id=$1 AND ticket_id=$2)",
        )
        .bind(fact.tenant_id.0)
        .bind(&fact.ticket_id)
        .execute(&mut *tx)
        .await?;
    }
    let unchanged = !key.is_empty() && fact.source_version == version && key == fact.source_key;
    if !key.is_empty() && fact.source_version == version && !unchanged {
        return Err(ManagerError::InvalidInput(
            "conflicting fact at the same source version".into(),
        ));
    }

    // A decision already accepted for this artifact cannot be reopened by a
    // repeated observation while its lifecycle update is still in flight.
    let resolved = if let Some(action) = &fact.action {
        sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS(SELECT 1 FROM human_action_requests
              WHERE tenant_id=$1 AND ticket_id=$2 AND source=$3
                AND action_kind=$4 AND artifact_key=$5 AND assignment_key=$6
                AND status='resolved')",
        )
        .bind(fact.tenant_id.0)
        .bind(&fact.ticket_id)
        .bind(&fact.source)
        .bind(&action.action_kind)
        .bind(&action.artifact_key)
        .bind(&action.assignment_key)
        .fetch_one(&mut *tx)
        .await?
    } else {
        false
    };
    let current_action = fact.action.as_ref().filter(|_| !resolved);
    let pending: Vec<(Uuid, String, String, String, i64)> = sqlx::query_as(
        "SELECT id,action_kind,artifact_key,assignment_key,source_version
         FROM human_action_requests
         WHERE tenant_id=$1 AND ticket_id=$2 AND source=$3 AND status='pending' FOR UPDATE",
    )
    .bind(fact.tenant_id.0)
    .bind(&fact.ticket_id)
    .bind(&fact.source)
    .fetch_all(&mut *tx)
    .await?;
    let keep = current_action.and_then(|action| {
        pending
            .iter()
            .find(|(_, kind, artifact, assignment, version)| {
                kind == &action.action_kind
                    && artifact == &action.artifact_key
                    && assignment == &action.assignment_key
                    && *version == fact.source_version
            })
            .map(|row| row.0)
    });
    for (id, _, _, _, _) in pending {
        if Some(id) != keep {
            sqlx::query(
                "UPDATE human_action_requests SET status='superseded',closed_at=now(),updated_at=now()
                 WHERE id=$1",
            )
            .bind(id)
            .execute(&mut *tx)
            .await?;
            sqlx::query(
                "UPDATE human_notification_deliveries SET status='cancelled'
                 WHERE request_id=$1 AND status='pending'",
            )
            .bind(id)
            .execute(&mut *tx)
            .await?;
        }
    }
    if let Some(action) = current_action {
        let request_id = if let Some(id) = keep {
            id
        } else {
            let id = Uuid::new_v4();
            let audit_id = Uuid::new_v4();
            sqlx::query(
                "INSERT INTO audit_events
                 (id,organization_id,actor_type,action,resource_type,resource_id,result)
                 VALUES ($1,$2,'system','human_action.created','human_action_request',$3,'success')",
            )
            .bind(audit_id)
            .bind(fact.organization_id.0)
            .bind(id)
            .execute(&mut *tx)
            .await?;
            sqlx::query(
                "INSERT INTO human_action_requests
                 (id,organization_id,tenant_id,ticket_id,source,event_key,action_kind,
                  artifact_key,assignment_key,source_version,phase,revision,review_round,
                  tested_head,pr_number,status,audit_event_id)
                 VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13,$14,$15,'pending',$16)",
            )
            .bind(id)
            .bind(fact.organization_id.0)
            .bind(fact.tenant_id.0)
            .bind(&fact.ticket_id)
            .bind(&fact.source)
            .bind(&action.event_key)
            .bind(&action.action_kind)
            .bind(&action.artifact_key)
            .bind(&action.assignment_key)
            .bind(fact.source_version)
            .bind(&action.phase)
            .bind(action.revision)
            .bind(action.review_round)
            .bind(&action.tested_head)
            .bind(action.pr_number)
            .bind(audit_id)
            .execute(&mut *tx)
            .await?;
            id
        };
        // Repeated observations can enqueue mail after a recipient is added.
        // The request keeps its original event key across lifecycle bumps.
        let (event_key, already_queued): (String, bool) = sqlx::query_as(
            "SELECT r.event_key, EXISTS(SELECT 1 FROM human_notification_deliveries d
              WHERE d.request_id=r.id) FROM human_action_requests r WHERE r.id=$1",
        )
        .bind(request_id)
        .fetch_one(&mut *tx)
        .await?;
        if !already_queued {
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
                   AND u.status='active' AND m.status='active'
                   AND (m.role='admin' OR u.id=o.owner_user_id)
                   AND NOT EXISTS (SELECT 1 FROM user_email_opt_outs x WHERE x.user_id=u.id)",
            )
            .bind(fact.tenant_id.0)
            .bind(fact.organization_id.0)
            .fetch_optional(&mut *tx)
            .await?;
            if let Some(recipient) = recipient {
                sqlx::query(
                    "INSERT INTO human_notification_deliveries
                     (id,request_id,organization_id,tenant_id,event_key,recipient_user_id,kind,status)
                     VALUES ($1,$2,$3,$4,$5,$6,'required_action','pending') ON CONFLICT DO NOTHING",
                )
                .bind(Uuid::new_v4())
                .bind(request_id)
                .bind(fact.organization_id.0)
                .bind(fact.tenant_id.0)
                .bind(&event_key)
                .bind(recipient)
                .execute(&mut *tx)
                .await?;
            }
        }
    }
    sqlx::query(
        "UPDATE human_action_cursors SET source_version=$4,source_key=$5,terminal=$6,updated_at=now()
         WHERE tenant_id=$1 AND ticket_id=$2 AND source=$3",
    )
    .bind(fact.tenant_id.0)
    .bind(&fact.ticket_id)
    .bind(&fact.source)
    .bind(fact.source_version)
    .bind(&fact.source_key)
    .bind(fact.terminal)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(if unchanged {
        ReconcileResult::Unchanged
    } else {
        ReconcileResult::Advanced
    })
}
