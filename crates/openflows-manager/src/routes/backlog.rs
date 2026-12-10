//! Tenant backlog routes (#676).
//!
//! People (session or CLI credential): read the backlog, browse open GitHub
//! issues, and add, change or remove items. Writes need CSRF for browser
//! sessions and an `Idempotency-Key`; they only touch the database, so they
//! answer directly instead of returning an operation.
//!
//! The tenant controller (runtime credential, `nexus` role only): claim ready
//! items and sync progress. The service derives tenant and organization from
//! the authenticated runtime scope.

use crate::backlog::runtime::{ClaimRequest, ClaimResponse, SyncRequest, SyncResponse};
use crate::backlog::{AddItemRequest, BacklogItem, BacklogList, CandidatePage, UpdateItemRequest};
use crate::error::ManagerError;
use crate::id::TenantId;
use crate::routes::organizations::{
    authenticated_user, idempotency_key, parse_org, request_id, require_csrf_for_browser,
};
use crate::server::AppState;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::Json;
use serde::Deserialize;
use uuid::Uuid;

#[derive(Deserialize, Default)]
pub struct ListQuery {
    #[serde(default)]
    pub include_archived: bool,
}

#[derive(Deserialize, Default)]
pub struct CandidatesQuery {
    #[serde(default)]
    pub page: Option<u32>,
}

fn services(state: &AppState) -> Result<&crate::server::ManagerServices, ManagerError> {
    state
        .services()
        .map(|s| s.as_ref())
        .ok_or_else(|| ManagerError::api("SERVICE_UNAVAILABLE", "service unavailable"))
}

fn parse_tenant(s: &str) -> Result<TenantId, ManagerError> {
    s.parse().map_err(|_| ManagerError::not_found("tenant"))
}

fn parse_item(s: &str) -> Result<Uuid, ManagerError> {
    s.parse()
        .map_err(|_| ManagerError::not_found("backlog item"))
}

/// Connected-local mode reads GitHub with the signed-in local user's token;
/// hosted mode uses a short-lived installation token instead (`None`).
async fn local_github_token(state: &AppState) -> Result<Option<String>, ManagerError> {
    if !state.connected_local_enabled() {
        return Ok(None);
    }
    let credentials = state.local_github().ok_or_else(|| {
        ManagerError::api(
            "CONNECTED_LOCAL_UNAVAILABLE",
            "local GitHub is not connected",
        )
    })?;
    Ok(Some(credentials.access_token().await?))
}

/// `GET /organizations/{org}/tenants/{tenant}/backlog` — any member.
pub async fn list_backlog(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((org, tenant)): Path<(String, String)>,
    Query(q): Query<ListQuery>,
) -> Result<Json<BacklogList>, ManagerError> {
    let services = services(&state)?;
    let principal = authenticated_user(&headers, &services.session_manager).await?;
    let list = services
        .backlog
        .list(
            principal.user_id,
            parse_org(&org)?,
            parse_tenant(&tenant)?,
            q.include_archived,
        )
        .await?;
    Ok(Json(list))
}

/// `GET /organizations/{org}/tenants/{tenant}/backlog/candidates` — developer+.
pub async fn backlog_candidates(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((org, tenant)): Path<(String, String)>,
    Query(q): Query<CandidatesQuery>,
) -> Result<Json<CandidatePage>, ManagerError> {
    let services = services(&state)?;
    let principal = authenticated_user(&headers, &services.session_manager).await?;
    let org_id = parse_org(&org)?;
    let tenant_id = parse_tenant(&tenant)?;
    let token = local_github_token(&state).await?;
    let page = services
        .backlog
        .candidates(
            principal.user_id,
            org_id,
            tenant_id,
            q.page.unwrap_or(1),
            token,
        )
        .await?;
    Ok(Json(page))
}

/// `POST /organizations/{org}/tenants/{tenant}/backlog` — developer+, 201.
pub async fn add_backlog_item(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((org, tenant)): Path<(String, String)>,
    Json(body): Json<AddItemRequest>,
) -> Result<(StatusCode, Json<BacklogItem>), ManagerError> {
    let services = services(&state)?;
    let principal = authenticated_user(&headers, &services.session_manager).await?;
    require_csrf_for_browser(&principal, &headers).await?;
    let org_id = parse_org(&org)?;
    let tenant_id = parse_tenant(&tenant)?;
    let key = idempotency_key(&headers)?;
    let token = local_github_token(&state).await?;
    let item = services
        .backlog
        .add(
            principal.user_id,
            org_id,
            tenant_id,
            body,
            &key,
            &request_id(&headers),
            token,
        )
        .await?;
    Ok((StatusCode::CREATED, Json(item)))
}

/// `PATCH /organizations/{org}/tenants/{tenant}/backlog/{item}` — developer+.
pub async fn update_backlog_item(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((org, tenant, item)): Path<(String, String, String)>,
    Json(body): Json<UpdateItemRequest>,
) -> Result<Json<BacklogItem>, ManagerError> {
    let services = services(&state)?;
    let principal = authenticated_user(&headers, &services.session_manager).await?;
    require_csrf_for_browser(&principal, &headers).await?;
    let key = idempotency_key(&headers)?;
    let item = services
        .backlog
        .update(
            principal.user_id,
            parse_org(&org)?,
            parse_tenant(&tenant)?,
            parse_item(&item)?,
            body,
            &key,
            &request_id(&headers),
        )
        .await?;
    Ok(Json(item))
}

/// `DELETE /organizations/{org}/tenants/{tenant}/backlog/{item}` — developer+.
/// Archives the item and returns it.
pub async fn archive_backlog_item(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((org, tenant, item)): Path<(String, String, String)>,
) -> Result<Json<BacklogItem>, ManagerError> {
    let services = services(&state)?;
    let principal = authenticated_user(&headers, &services.session_manager).await?;
    require_csrf_for_browser(&principal, &headers).await?;
    let key = idempotency_key(&headers)?;
    let item = services
        .backlog
        .archive(
            principal.user_id,
            parse_org(&org)?,
            parse_tenant(&tenant)?,
            parse_item(&item)?,
            &key,
            &request_id(&headers),
        )
        .await?;
    Ok(Json(item))
}

/// `POST /runtime/backlog/claim` — the tenant controller claims ready items.
pub async fn runtime_claim(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<ClaimRequest>,
) -> Result<Json<ClaimResponse>, ManagerError> {
    let services = services(&state)?;
    let scope = crate::routes::runtime::authenticate_runtime(services, &headers).await?;
    Ok(Json(services.backlog.claim(&scope, body.max).await?))
}

/// `POST /runtime/backlog/sync` — the tenant controller renews claims and
/// reports progress.
pub async fn runtime_sync(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<SyncRequest>,
) -> Result<Json<SyncResponse>, ManagerError> {
    let services = services(&state)?;
    let scope = crate::routes::runtime::authenticate_runtime(services, &headers).await?;
    Ok(Json(services.backlog.sync(&scope, body).await?))
}
