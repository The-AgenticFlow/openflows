//! Self-service provider-verified email status and removal. GitHub attests the
//! address at login; OpenFlows never accepts an unverified typed-in address.

use crate::audit::{self, AuditEvent};
use crate::error::ManagerError;
use crate::routes::organizations::{authenticated_user, request_id, require_csrf_for_browser};
use crate::server::AppState;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::Json;
use serde::Serialize;

#[derive(Serialize)]
pub struct EmailContact {
    pub email: Option<String>,
    pub source: Option<&'static str>,
    pub opted_out: bool,
}

pub async fn get(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<EmailContact>, ManagerError> {
    let services = state
        .services()
        .ok_or_else(|| ManagerError::api("SERVICE_UNAVAILABLE", "service unavailable"))?;
    let principal = authenticated_user(&headers, &services.session_manager).await?;
    let email: Option<String> =
        sqlx::query_scalar("SELECT email FROM user_email_contacts WHERE user_id=$1")
            .bind(principal.user_id.0)
            .fetch_optional(services.db.pool())
            .await
            .map_err(ManagerError::from)?;
    let opted_out: bool =
        sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM user_email_opt_outs WHERE user_id=$1)")
            .bind(principal.user_id.0)
            .fetch_one(services.db.pool())
            .await
            .map_err(ManagerError::from)?;
    Ok(Json(EmailContact {
        source: email.as_ref().map(|_| "github"),
        email,
        opted_out,
    }))
}

pub async fn remove(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<StatusCode, ManagerError> {
    let services = state
        .services()
        .ok_or_else(|| ManagerError::api("SERVICE_UNAVAILABLE", "service unavailable"))?;
    let principal = authenticated_user(&headers, &services.session_manager).await?;
    require_csrf_for_browser(&principal, &headers).await?;
    let mut tx = services
        .db
        .pool()
        .begin()
        .await
        .map_err(ManagerError::from)?;
    sqlx::query("SELECT id FROM users WHERE id=$1 FOR UPDATE")
        .bind(principal.user_id.0)
        .fetch_one(&mut *tx)
        .await
        .map_err(ManagerError::from)?;
    sqlx::query("INSERT INTO user_email_opt_outs (user_id) VALUES ($1) ON CONFLICT DO NOTHING")
        .bind(principal.user_id.0)
        .execute(&mut *tx)
        .await
        .map_err(ManagerError::from)?;
    sqlx::query("DELETE FROM user_email_contacts WHERE user_id=$1")
        .bind(principal.user_id.0)
        .execute(&mut *tx)
        .await
        .map_err(ManagerError::from)?;
    audit::insert_in_tx(
        &mut tx,
        &AuditEvent::new("user.email_removed")
            .actor(principal.user_id)
            .resource("user", principal.user_id.0)
            .request_id(request_id(&headers)),
    )
    .await?;
    tx.commit().await.map_err(ManagerError::from)?;
    Ok(StatusCode::NO_CONTENT)
}

pub async fn enable(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<StatusCode, ManagerError> {
    let services = state
        .services()
        .ok_or_else(|| ManagerError::api("SERVICE_UNAVAILABLE", "service unavailable"))?;
    let principal = authenticated_user(&headers, &services.session_manager).await?;
    require_csrf_for_browser(&principal, &headers).await?;
    let mut tx = services
        .db
        .pool()
        .begin()
        .await
        .map_err(ManagerError::from)?;
    sqlx::query("DELETE FROM user_email_opt_outs WHERE user_id=$1")
        .bind(principal.user_id.0)
        .execute(&mut *tx)
        .await
        .map_err(ManagerError::from)?;
    audit::insert_in_tx(
        &mut tx,
        &AuditEvent::new("user.email_enabled")
            .actor(principal.user_id)
            .resource("user", principal.user_id.0)
            .request_id(request_id(&headers)),
    )
    .await?;
    tx.commit().await.map_err(ManagerError::from)?;
    // Reauthentication is required before a provider-confirmed address exists.
    Ok(StatusCode::NO_CONTENT)
}
