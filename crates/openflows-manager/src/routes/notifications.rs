//! Human notification settings. Email is a provider-verified user contact;
//! tenant settings only select an eligible member and a notification mode.
//! Recipient lookup must be repeated at dispatch, never copied to a workspace.

use crate::audit::{self, AuditEvent};
use crate::error::ManagerError;
use crate::id::{OrganizationId, TenantId, UserId};
use crate::organizations::policy::Policy;
use crate::routes::organizations::{
    authenticated_user, parse_org, request_id, require_csrf_for_browser,
};
use crate::server::AppState;
use axum::extract::{Path, State};
use axum::http::HeaderMap;
use axum::Json;
use config::intervention::Mode;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

#[derive(Deserialize)]
pub struct UpdateSettings {
    pub mode: Mode,
    /// Null restores the default. Omission preserves the current selection.
    #[serde(default, deserialize_with = "present_uuid")]
    pub primary_user_id: Option<Option<Uuid>>,
}

fn present_uuid<'de, D>(deserializer: D) -> Result<Option<Option<Uuid>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Option::<Uuid>::deserialize(deserializer).map(Some)
}

#[derive(Serialize)]
pub struct Settings {
    pub mode: Mode,
    pub primary_user_id: Option<Uuid>,
    pub default_user_id: Option<Uuid>,
    pub recipient_ready: bool,
}

fn parse_ids(org: &str, tenant: &str) -> Result<(OrganizationId, TenantId), ManagerError> {
    let org_id = parse_org(org)?;
    let tenant_id = tenant
        .parse::<Uuid>()
        .map(TenantId::from_uuid)
        .map_err(|_| ManagerError::InvalidInput("invalid tenant id".into()))?;
    Ok((org_id, tenant_id))
}

fn mode_from_db(value: Option<&str>) -> Result<Mode, ManagerError> {
    match value {
        None | Some("autopilot") => Ok(Mode::Autopilot),
        Some("hands_on") => Ok(Mode::HandsOn),
        _ => Err(ManagerError::Service(anyhow::anyhow!(
            "invalid notification mode in database"
        ))),
    }
}

/// Resolve the current active admin's provider-verified email at send time.
/// An explicit primary member takes precedence; otherwise the owner is used.
/// There is deliberately no fallback to an unverified or removed member.
pub async fn eligible_recipient(
    pool: &sqlx::PgPool,
    org: OrganizationId,
    tenant: TenantId,
) -> Result<Option<(UserId, String)>, ManagerError> {
    let row: Option<(Uuid, String)> = sqlx::query_as(
        "SELECT u.id, c.email FROM tenants t
         JOIN organizations o ON o.id=t.organization_id
         LEFT JOIN tenant_notification_settings s ON s.tenant_id=t.id
         JOIN users u ON u.id=COALESCE(s.primary_user_id,
           (SELECT m2.user_id FROM memberships m2 JOIN users u2 ON u2.id=m2.user_id
            JOIN user_email_contacts c2 ON c2.user_id=m2.user_id
            WHERE m2.organization_id=o.id AND m2.status='active'
              AND m2.role='admin' AND u2.status='active'
            ORDER BY (m2.user_id=o.owner_user_id) DESC, m2.user_id LIMIT 1))
         JOIN memberships m ON m.organization_id=o.id AND m.user_id=u.id
         JOIN user_email_contacts c ON c.user_id=u.id
         WHERE t.id=$1 AND t.organization_id=$2
           AND t.desired_state NOT IN ('deleting','deleted')
           AND o.status='ready' AND u.status='active'
           AND m.status='active' AND (m.role='admin' OR u.id=o.owner_user_id)",
    )
    .bind(tenant.0)
    .bind(org.0)
    .fetch_optional(pool)
    .await
    .map_err(ManagerError::from)?;
    Ok(row.map(|(id, email)| (UserId::from_uuid(id), email)))
}

pub async fn get(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((org, tenant)): Path<(String, String)>,
) -> Result<Json<Settings>, ManagerError> {
    let services = state
        .services()
        .ok_or_else(|| ManagerError::api("SERVICE_UNAVAILABLE", "service unavailable"))?;
    let principal = authenticated_user(&headers, &services.session_manager).await?;
    let (org_id, tenant_id) = parse_ids(&org, &tenant)?;
    let (member, org_state) = services
        .org_repo
        .membership_and_org(org_id, principal.user_id)
        .await?;
    Policy::require_admin_view(member.as_ref(), org_state.as_ref())?;
    let row: Option<(Option<String>, Option<Uuid>, Option<Uuid>)> = sqlx::query_as(
        "SELECT s.mode,s.primary_user_id,
           (SELECT m2.user_id FROM memberships m2 JOIN users u2 ON u2.id=m2.user_id
            JOIN user_email_contacts c2 ON c2.user_id=m2.user_id
            WHERE m2.organization_id=o.id AND m2.status='active'
              AND m2.role='admin' AND u2.status='active'
            ORDER BY (m2.user_id=o.owner_user_id) DESC, m2.user_id LIMIT 1)
         FROM tenants t
         JOIN organizations o ON o.id=t.organization_id
         LEFT JOIN tenant_notification_settings s ON s.tenant_id=t.id
         WHERE t.id=$1 AND t.organization_id=$2 AND t.desired_state<>'deleted'",
    )
    .bind(tenant_id.0)
    .bind(org_id.0)
    .fetch_optional(services.db.pool())
    .await
    .map_err(ManagerError::from)?;
    let Some((mode, primary_user_id, default_user_id)) = row else {
        return Err(ManagerError::not_found("tenant"));
    };
    let mode = mode_from_db(mode.as_deref())?;
    let recipient_ready = eligible_recipient(services.db.pool(), org_id, tenant_id)
        .await?
        .is_some();
    Ok(Json(Settings {
        mode,
        primary_user_id,
        default_user_id,
        recipient_ready,
    }))
}

pub async fn update(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((org, tenant)): Path<(String, String)>,
    Json(body): Json<UpdateSettings>,
) -> Result<Json<Settings>, ManagerError> {
    let services = state
        .services()
        .ok_or_else(|| ManagerError::api("SERVICE_UNAVAILABLE", "service unavailable"))?;
    let principal = authenticated_user(&headers, &services.session_manager).await?;
    require_csrf_for_browser(&principal, &headers).await?;
    let (org_id, tenant_id) = parse_ids(&org, &tenant)?;
    let mut tx = services
        .db
        .pool()
        .begin()
        .await
        .map_err(ManagerError::from)?;
    let (member, org_state) = services
        .org_repo
        .lock_policy(&mut tx, org_id, principal.user_id)
        .await?;
    Policy::require_admin(member.as_ref(), org_state.as_ref())?;
    let owner = org_state
        .expect("admin policy requires organization")
        .owner_user_id;
    let exists: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM tenants WHERE id=$1 AND organization_id=$2
         AND desired_state NOT IN ('deleting','deleted'))",
    )
    .bind(tenant_id.0)
    .bind(org_id.0)
    .fetch_one(&mut *tx)
    .await
    .map_err(ManagerError::from)?;
    if !exists {
        return Err(ManagerError::not_found("tenant"));
    }
    let prior: Option<(String, Option<Uuid>)> = sqlx::query_as(
        "SELECT mode,primary_user_id FROM tenant_notification_settings WHERE tenant_id=$1 FOR UPDATE",
    )
    .bind(tenant_id.0)
    .fetch_optional(&mut *tx)
    .await
    .map_err(ManagerError::from)?;
    let old_mode = prior
        .as_ref()
        .map(|(m, _)| m.clone())
        .unwrap_or_else(|| "autopilot".to_string());
    let old_primary = prior.and_then(|(_, p)| p);
    let primary_user_id = body.primary_user_id.unwrap_or(old_primary);
    if let Some(target) = primary_user_id {
        let eligible: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM memberships m JOIN users u ON u.id=m.user_id
             WHERE m.organization_id=$1 AND m.user_id=$2 AND m.status='active'
             AND u.status='active' AND (m.role='admin' OR m.user_id=$3))",
        )
        .bind(org_id.0)
        .bind(target)
        .bind(owner.0)
        .fetch_one(&mut *tx)
        .await
        .map_err(ManagerError::from)?;
        if !eligible {
            return Err(ManagerError::api(
                "RECIPIENT_INELIGIBLE",
                "recipient must be an active organization admin or owner",
            ));
        }
    }
    let mode = match body.mode {
        Mode::Autopilot => "autopilot",
        Mode::HandsOn => "hands_on",
    };
    sqlx::query(
        "INSERT INTO tenant_notification_settings (tenant_id,mode,primary_user_id,updated_by)
         VALUES ($1,$2,$3,$4) ON CONFLICT (tenant_id) DO UPDATE SET
         mode=EXCLUDED.mode,primary_user_id=EXCLUDED.primary_user_id,
         updated_by=EXCLUDED.updated_by,updated_at=now()",
    )
    .bind(tenant_id.0)
    .bind(mode)
    .bind(primary_user_id)
    .bind(principal.user_id.0)
    .execute(&mut *tx)
    .await
    .map_err(ManagerError::from)?;
    if old_mode != mode || old_primary != primary_user_id {
        sqlx::query(
            "INSERT INTO tenant_notification_settings_history
             (id,tenant_id,old_mode,new_mode,old_primary_user_id,new_primary_user_id,actor_user_id)
             VALUES ($1,$2,$3,$4,$5,$6,$7)",
        )
        .bind(Uuid::new_v4())
        .bind(tenant_id.0)
        .bind(&old_mode)
        .bind(mode)
        .bind(old_primary)
        .bind(primary_user_id)
        .bind(principal.user_id.0)
        .execute(&mut *tx)
        .await
        .map_err(ManagerError::from)?;
    }
    audit::insert_in_tx(
        &mut tx,
        &AuditEvent::new("tenant.notification_settings_updated")
            .organization(org_id)
            .actor(principal.user_id)
            .resource("tenant", tenant_id.0)
            .request_id(request_id(&headers)),
    )
    .await?;
    tx.commit().await.map_err(ManagerError::from)?;
    get(State(state), headers, Path((org, tenant))).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn absent_setting_defaults_to_autopilot() {
        assert_eq!(mode_from_db(None).unwrap(), Mode::Autopilot);
        assert_eq!(mode_from_db(Some("hands_on")).unwrap(), Mode::HandsOn);
        assert!(mode_from_db(Some("unknown")).is_err());
    }
}
