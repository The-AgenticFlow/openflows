//! A tenant's internal backlog: the only source of new agent work (#675/#676).
//!
//! People choose which GitHub issues agents may work on, mark them ready or
//! paused and order them (this module, through the session API). The tenant's
//! controller claims ready items and reports progress ([`runtime`], through the
//! runtime API). An open GitHub issue that is not a ready backlog item is never
//! claimable, which is what keeps agents off work nobody chose.
//!
//! GitHub stays authoritative for issue content and the pull-request lifecycle:
//! the stored title is a display cache, and PR/issue state is whatever the
//! controller last observed on GitHub.
//!
//! Every lookup is scoped to the caller's organization and the tenant inside
//! it; a tenant or item outside that scope is reported as not found.
//! `version` guards the human control fields only (see migration 0025).

pub mod github;
pub mod openapi;
pub mod runtime;

use crate::audit::{self, AuditEvent, AuditResult};
use crate::error::ManagerError;
use crate::id::{OrganizationId, TenantId, UserId};
use crate::idempotency::{IdempotencyOutcome, IdempotencyRequest, IdempotencyService};
use crate::organizations::policy::Policy;
use crate::organizations::repository::OrganizationRepository;
use chrono::{DateTime, Utc};
use github::{IssueSource, RepoAccess};
use serde::{Deserialize, Serialize};
use serde_json::json;
use sqlx::{PgConnection, PgPool};
use std::sync::Arc;
use uuid::Uuid;

pub const BACKLOG_ROUTE: &str = "/api/v1/organizations/{org}/tenants/{tenant}/backlog";
pub const BACKLOG_ITEM_ROUTE: &str = "/api/v1/organizations/{org}/tenants/{tenant}/backlog/{item}";

/// Spacing between ranks, so most inserts never renumber.
const RANK_GAP: i64 = 1024;
/// GitHub candidates per page.
const CANDIDATES_PER_PAGE: u32 = 50;

/// Progress values that end an item's run. A terminal item is never claimable
/// until a person requeues it.
pub const TERMINAL_PROGRESS: &[&str] = &["done", "failed", "closed_upstream"];
/// Every progress value the controller may report.
pub const PROGRESS_VALUES: &[&str] = &[
    "queued",
    "claimed",
    "in_progress",
    "in_review",
    "needs_input",
    "failed",
    "done",
    "closed_upstream",
];

/// Columns selected for [`BacklogItem`]. The claim token is never returned to
/// people; `stale` means a controller held the item and stopped renewing.
const ITEM_COLUMNS: &str = "id, tenant_id, issue_number, issue_url, title_snapshot AS title, \
     readiness, rank, archived_at, progress, phase, blocked_reason, ticket_id, active_role, \
     pr_number, pr_state, issue_state, claim_expires_at, \
     COALESCE(claim_expires_at < now(), false) AS stale, \
     version, last_runtime_report_at, created_at, updated_at";

/// One backlog item as people see it.
#[derive(Debug, Clone, Serialize, sqlx::FromRow)]
pub struct BacklogItem {
    pub id: Uuid,
    pub tenant_id: Uuid,
    pub issue_number: i32,
    pub issue_url: String,
    /// Display cache of the GitHub title; GitHub is authoritative.
    pub title: String,
    /// `ready` or `paused`.
    pub readiness: String,
    pub rank: i64,
    pub archived_at: Option<DateTime<Utc>>,
    pub progress: String,
    pub phase: Option<String>,
    /// Stable code, never upstream text.
    pub blocked_reason: Option<String>,
    pub ticket_id: Option<String>,
    pub active_role: Option<String>,
    pub pr_number: Option<i32>,
    pub pr_state: Option<String>,
    pub issue_state: Option<String>,
    /// Set while a controller holds the item.
    pub claim_expires_at: Option<DateTime<Utc>>,
    /// The holding controller stopped renewing its claim.
    pub stale: bool,
    pub version: i64,
    pub last_runtime_report_at: Option<DateTime<Utc>>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// `GET …/backlog` response.
#[derive(Debug, Serialize)]
pub struct BacklogList {
    pub items: Vec<BacklogItem>,
    /// False until the tenant's runtime enforces the backlog (older runtimes
    /// still pick up any open issue).
    pub enforced: bool,
    pub tenant_state: String,
}

/// One open GitHub issue a person can add.
#[derive(Debug, Serialize)]
pub struct BacklogCandidate {
    pub number: i32,
    pub title: String,
    pub html_url: String,
    pub labels: Vec<String>,
    /// Already an active (unarchived) backlog item.
    pub in_backlog: bool,
}

#[derive(Debug, Serialize)]
pub struct CandidatePage {
    pub items: Vec<BacklogCandidate>,
    pub next_page: Option<u32>,
}

/// `POST …/backlog` body.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct AddItemRequest {
    pub issue_number: i32,
    /// Adding is not dispatching: items start paused unless asked otherwise.
    #[serde(default)]
    pub ready: bool,
    /// `top` or `bottom` (default).
    #[serde(default)]
    pub position: Option<String>,
}

/// Where to move an item: directly before or after another item.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct MoveTo {
    #[serde(default)]
    pub before: Option<Uuid>,
    #[serde(default)]
    pub after: Option<Uuid>,
}

/// `PATCH …/backlog/{item}` body.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct UpdateItemRequest {
    /// The version the caller last saw.
    pub version: i64,
    #[serde(default)]
    pub readiness: Option<String>,
    #[serde(default, rename = "move")]
    pub move_to: Option<MoveTo>,
    /// Put a failed or closed-upstream item back in the queue.
    #[serde(default)]
    pub requeue: bool,
}

/// The tenant and repository a backlog belongs to, resolved server-side.
#[derive(Debug, Clone)]
pub struct TenantRepo {
    pub tenant_id: TenantId,
    pub observed_state: String,
    pub desired_state: String,
    pub enforced: bool,
    pub full_name: Option<String>,
    pub installation_id: i64,
    pub repository_id: i64,
}

impl TenantRepo {
    fn access(&self, user_token: Option<String>) -> Result<RepoAccess, ManagerError> {
        Ok(RepoAccess {
            full_name: self.full_name.clone().ok_or_else(|| {
                ManagerError::api(
                    "REPOSITORY_UNAVAILABLE",
                    "the tenant repository is not accessible to this organization",
                )
            })?,
            installation_id: self.installation_id,
            repository_id: self.repository_id,
            user_token,
        })
    }

    fn writable(&self) -> Result<(), ManagerError> {
        if matches!(self.desired_state.as_str(), "deleting" | "deleted") {
            return Err(ManagerError::api(
                "TENANT_UNAVAILABLE",
                "the tenant is being deleted",
            ));
        }
        Ok(())
    }
}

/// The backlog service.
#[derive(Clone)]
pub struct BacklogService {
    pool: PgPool,
    org_repo: OrganizationRepository,
    idempotency: IdempotencyService,
    pub issues: Arc<dyn IssueSource>,
}

impl BacklogService {
    pub fn new(
        pool: PgPool,
        org_repo: OrganizationRepository,
        idempotency: IdempotencyService,
        issues: Arc<dyn IssueSource>,
    ) -> Self {
        BacklogService {
            pool,
            org_repo,
            idempotency,
            issues,
        }
    }

    pub fn pool(&self) -> &PgPool {
        &self.pool
    }

    /// Resolve the tenant inside the caller's organization after checking the
    /// caller's role. Viewers may read; writers must be developer or admin.
    async fn tenant_for(
        &self,
        actor: UserId,
        org_id: OrganizationId,
        tenant_id: TenantId,
        write: bool,
    ) -> Result<TenantRepo, ManagerError> {
        let (membership, org_state) = self.org_repo.membership_and_org(org_id, actor).await?;
        if write {
            Policy::require_developer(membership.as_ref(), org_state.as_ref())?;
        } else {
            Policy::require_member(membership.as_ref(), org_state.as_ref())?;
        }
        let row: Option<(String, String, bool, Option<String>, i64, i64)> = sqlx::query_as(
            "SELECT t.observed_state, t.desired_state, t.backlog_enforced_at IS NOT NULL,
                    r.full_name, c.installation_id, t.github_repository_id
               FROM tenants t
               JOIN github_connections c ON c.id = t.connection_id
               LEFT JOIN github_repositories r
                 ON r.connection_id = t.connection_id
                AND r.github_repository_id = t.github_repository_id
                AND r.accessible = true
              WHERE t.id = $1 AND t.organization_id = $2 AND t.desired_state <> 'deleted'
                AND c.status = 'active'",
        )
        .bind(tenant_id.0)
        .bind(org_id.0)
        .fetch_optional(&self.pool)
        .await?;
        let (observed_state, desired_state, enforced, full_name, installation_id, repository_id) =
            row.ok_or_else(|| ManagerError::not_found("tenant"))?;
        Ok(TenantRepo {
            tenant_id,
            observed_state,
            desired_state,
            enforced,
            full_name,
            installation_id,
            repository_id,
        })
    }

    /// List a tenant's backlog in rank order (any member).
    pub async fn list(
        &self,
        actor: UserId,
        org_id: OrganizationId,
        tenant_id: TenantId,
        include_archived: bool,
    ) -> Result<BacklogList, ManagerError> {
        let tenant = self.tenant_for(actor, org_id, tenant_id, false).await?;
        let items: Vec<BacklogItem> = sqlx::query_as(&format!(
            "SELECT {ITEM_COLUMNS} FROM backlog_items
              WHERE tenant_id = $1 AND organization_id = $2 AND ($3 OR archived_at IS NULL)
              ORDER BY rank, created_at"
        ))
        .bind(tenant_id.0)
        .bind(org_id.0)
        .bind(include_archived)
        .fetch_all(&self.pool)
        .await?;
        Ok(BacklogList {
            items,
            enforced: tenant.enforced,
            tenant_state: tenant.observed_state,
        })
    }

    /// One page of open GitHub issues for the tenant repository, pull requests
    /// excluded, each marked when it is already in the backlog (developer+).
    pub async fn candidates(
        &self,
        actor: UserId,
        org_id: OrganizationId,
        tenant_id: TenantId,
        page: u32,
        user_token: Option<String>,
    ) -> Result<CandidatePage, ManagerError> {
        let tenant = self.tenant_for(actor, org_id, tenant_id, true).await?;
        let access = tenant.access(user_token)?;
        let page = page.max(1);
        let issues = self
            .issues
            .open_issues(&access, page, CANDIDATES_PER_PAGE)
            .await?;
        let full_page = issues.len() as u32 >= CANDIDATES_PER_PAGE;
        let active: Vec<i32> = sqlx::query_scalar(
            "SELECT issue_number FROM backlog_items WHERE tenant_id = $1 AND archived_at IS NULL",
        )
        .bind(tenant_id.0)
        .fetch_all(&self.pool)
        .await?;
        Ok(CandidatePage {
            items: issues
                .into_iter()
                .filter(|i| !i.is_pull_request)
                .map(|i| BacklogCandidate {
                    in_backlog: active.contains(&i.number),
                    number: i.number,
                    title: i.title,
                    html_url: i.html_url,
                    labels: i.labels,
                })
                .collect(),
            next_page: full_page.then_some(page + 1),
        })
    }

    /// Add an open GitHub issue to the backlog (developer+). Re-adding an
    /// archived item restores it; adding an active one is a conflict.
    #[allow(clippy::too_many_arguments)]
    pub async fn add(
        &self,
        actor: UserId,
        org_id: OrganizationId,
        tenant_id: TenantId,
        body: AddItemRequest,
        key: &str,
        request_id: &str,
        user_token: Option<String>,
    ) -> Result<BacklogItem, ManagerError> {
        let tenant = self.tenant_for(actor, org_id, tenant_id, true).await?;
        tenant.writable()?;
        if body.issue_number <= 0 {
            return Err(ManagerError::InvalidInput(
                "issue_number must be a positive GitHub issue number".into(),
            ));
        }
        let top = match body.position.as_deref() {
            None | Some("bottom") => false,
            Some("top") => true,
            Some(_) => {
                return Err(ManagerError::InvalidInput(
                    "position must be top or bottom".into(),
                ))
            }
        };
        let req = IdempotencyRequest {
            actor_id: actor,
            organization_id: org_id,
            route: BACKLOG_ROUTE.to_string(),
            key: key.to_string(),
            request_hash: hash(&json!({"tenant": tenant_id, "body": body}))?,
        };
        // Replay before asking GitHub again.
        if let Some(reference) = self.idempotency.replay(&req).await? {
            return self.get(tenant_id, parse_ref(&reference)?).await;
        }

        let access = tenant.access(user_token)?;
        let issue = self
            .issues
            .issue(&access, body.issue_number)
            .await?
            .ok_or_else(|| ManagerError::api("ISSUE_NOT_FOUND", "GitHub has no such issue"))?;
        if issue.is_pull_request {
            return Err(ManagerError::api(
                "ISSUE_IS_PULL_REQUEST",
                "that number is a pull request, not an issue",
            ));
        }
        if issue.state != "open" {
            return Err(ManagerError::api(
                "ISSUE_CLOSED",
                "only open issues can be added to the backlog",
            ));
        }

        let readiness = if body.ready { "ready" } else { "paused" };
        let request_id = request_id.to_string();
        let outcome = self
            .idempotency
            .execute(&req, move |conn| {
                Box::pin(async move {
                    lock_tenant(conn, tenant_id).await?;
                    let rank = edge_rank(conn, tenant_id, top).await?;
                    let existing: Option<(Uuid, Option<DateTime<Utc>>)> = sqlx::query_as(
                        "SELECT id, archived_at FROM backlog_items
                          WHERE tenant_id = $1 AND issue_number = $2 FOR UPDATE",
                    )
                    .bind(tenant_id.0)
                    .bind(issue.number)
                    .fetch_optional(&mut *conn)
                    .await?;
                    let id = match existing {
                        Some((_, None)) => {
                            return Err(ManagerError::api(
                                "BACKLOG_DUPLICATE",
                                "that issue is already in the backlog",
                            ))
                        }
                        Some((id, Some(_))) => {
                            sqlx::query(
                                "UPDATE backlog_items
                                    SET archived_at = NULL, readiness = $2, rank = $3,
                                        title_snapshot = $4, title_fetched_at = now(),
                                        issue_url = $5, issue_state = 'open',
                                        progress = CASE WHEN progress = ANY($6) THEN 'queued'
                                                        ELSE progress END,
                                        blocked_reason = CASE WHEN progress = ANY($6) THEN NULL
                                                              ELSE blocked_reason END,
                                        version = version + 1, updated_at = now()
                                  WHERE id = $1",
                            )
                            .bind(id)
                            .bind(readiness)
                            .bind(rank)
                            .bind(&issue.title)
                            .bind(&issue.html_url)
                            .bind(TERMINAL_PROGRESS)
                            .execute(&mut *conn)
                            .await?;
                            id
                        }
                        None => {
                            let id = Uuid::new_v4();
                            let inserted = sqlx::query(
                                "INSERT INTO backlog_items
                                    (id, organization_id, tenant_id, issue_number, issue_url,
                                     title_snapshot, readiness, rank, added_by, issue_state)
                                 VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, 'open')
                                 ON CONFLICT (tenant_id, issue_number) DO NOTHING",
                            )
                            .bind(id)
                            .bind(org_id.0)
                            .bind(tenant_id.0)
                            .bind(issue.number)
                            .bind(&issue.html_url)
                            .bind(&issue.title)
                            .bind(readiness)
                            .bind(rank)
                            .bind(actor.0)
                            .execute(&mut *conn)
                            .await?;
                            if inserted.rows_affected() == 0 {
                                return Err(ManagerError::api(
                                    "BACKLOG_DUPLICATE",
                                    "that issue is already in the backlog",
                                ));
                            }
                            id
                        }
                    };
                    audit::insert(
                        &mut *conn,
                        &AuditEvent::new("backlog.add")
                            .organization(org_id)
                            .actor(actor)
                            .resource("backlog_item", id)
                            .result(AuditResult::Success)
                            .request_id(request_id),
                    )
                    .await?;
                    Ok(id.to_string())
                })
            })
            .await?;
        self.get(tenant_id, parse_ref(outcome_ref(&outcome))?).await
    }

    /// Change readiness, move, or requeue an item (developer+), guarded by the
    /// version the caller last saw.
    #[allow(clippy::too_many_arguments)]
    pub async fn update(
        &self,
        actor: UserId,
        org_id: OrganizationId,
        tenant_id: TenantId,
        item_id: Uuid,
        body: UpdateItemRequest,
        key: &str,
        request_id: &str,
    ) -> Result<BacklogItem, ManagerError> {
        let tenant = self.tenant_for(actor, org_id, tenant_id, true).await?;
        tenant.writable()?;
        if let Some(r) = body.readiness.as_deref() {
            if r != "ready" && r != "paused" {
                return Err(ManagerError::InvalidInput(
                    "readiness must be ready or paused".into(),
                ));
            }
        }
        if let Some(m) = &body.move_to {
            if m.before.is_some() == m.after.is_some() {
                return Err(ManagerError::InvalidInput(
                    "move needs exactly one of before or after".into(),
                ));
            }
        }
        if body.readiness.is_none() && body.move_to.is_none() && !body.requeue {
            return Err(ManagerError::InvalidInput("nothing to change".into()));
        }
        let req = IdempotencyRequest {
            actor_id: actor,
            organization_id: org_id,
            route: BACKLOG_ITEM_ROUTE.to_string(),
            key: key.to_string(),
            request_hash: hash(&json!({"tenant": tenant_id, "item": item_id, "body": body}))?,
        };
        let request_id = request_id.to_string();
        let outcome = self
            .idempotency
            .execute(&req, move |conn| {
                Box::pin(async move {
                    lock_tenant(conn, tenant_id).await?;
                    let row: Option<(i64, Option<DateTime<Utc>>, String, bool)> = sqlx::query_as(
                        "SELECT version, archived_at, progress,
                                claim_token IS NOT NULL AND claim_expires_at >= now()
                           FROM backlog_items WHERE id = $1 AND tenant_id = $2 FOR UPDATE",
                    )
                    .bind(item_id)
                    .bind(tenant_id.0)
                    .fetch_optional(&mut *conn)
                    .await?;
                    let (version, archived_at, progress, held) =
                        row.ok_or_else(|| ManagerError::not_found("backlog item"))?;
                    if archived_at.is_some() {
                        return Err(ManagerError::api(
                            "BACKLOG_ITEM_ARCHIVED",
                            "the item was removed from the backlog; add it again first",
                        ));
                    }
                    if version != body.version {
                        return Err(ManagerError::api(
                            "VERSION_CONFLICT",
                            "the item changed since you loaded it; refresh and try again",
                        ));
                    }
                    if body.requeue {
                        if !matches!(progress.as_str(), "failed" | "closed_upstream") || held {
                            return Err(ManagerError::api(
                                "BACKLOG_ITEM_ACTIVE",
                                "only failed or closed items that no agent holds can be requeued",
                            ));
                        }
                        sqlx::query(
                            "UPDATE backlog_items
                                SET progress = 'queued', blocked_reason = NULL, phase = NULL,
                                    active_role = NULL, claim_token = NULL, claimed_by = NULL,
                                    claim_expires_at = NULL
                              WHERE id = $1",
                        )
                        .bind(item_id)
                        .execute(&mut *conn)
                        .await?;
                    }
                    if let Some(readiness) = &body.readiness {
                        sqlx::query("UPDATE backlog_items SET readiness = $2 WHERE id = $1")
                            .bind(item_id)
                            .bind(readiness)
                            .execute(&mut *conn)
                            .await?;
                    }
                    if let Some(m) = &body.move_to {
                        let (anchor, after) = match (m.before, m.after) {
                            (Some(b), None) => (b, false),
                            (None, Some(a)) => (a, true),
                            _ => unreachable!("validated above"),
                        };
                        move_item(conn, tenant_id, item_id, anchor, after).await?;
                    }
                    sqlx::query(
                        "UPDATE backlog_items SET version = version + 1, updated_at = now()
                          WHERE id = $1",
                    )
                    .bind(item_id)
                    .execute(&mut *conn)
                    .await?;
                    audit::insert(
                        &mut *conn,
                        &AuditEvent::new("backlog.update")
                            .organization(org_id)
                            .actor(actor)
                            .resource("backlog_item", item_id)
                            .result(AuditResult::Success)
                            .request_id(request_id),
                    )
                    .await?;
                    Ok(item_id.to_string())
                })
            })
            .await?;
        self.get(tenant_id, parse_ref(outcome_ref(&outcome))?).await
    }

    /// Remove an item from the backlog (developer+). The row is archived, not
    /// deleted: a controller still working on it sees the removal at its next
    /// sync, finishes the current attempt and releases it.
    pub async fn archive(
        &self,
        actor: UserId,
        org_id: OrganizationId,
        tenant_id: TenantId,
        item_id: Uuid,
        key: &str,
        request_id: &str,
    ) -> Result<BacklogItem, ManagerError> {
        let tenant = self.tenant_for(actor, org_id, tenant_id, true).await?;
        tenant.writable()?;
        let req = IdempotencyRequest {
            actor_id: actor,
            organization_id: org_id,
            route: format!("{BACKLOG_ITEM_ROUTE}#archive"),
            key: key.to_string(),
            request_hash: hash(&json!({"tenant": tenant_id, "item": item_id}))?,
        };
        let request_id = request_id.to_string();
        let outcome = self
            .idempotency
            .execute(&req, move |conn| {
                Box::pin(async move {
                    let updated = sqlx::query(
                        "UPDATE backlog_items
                            SET archived_at = COALESCE(archived_at, now()),
                                version = version + 1, updated_at = now()
                          WHERE id = $1 AND tenant_id = $2",
                    )
                    .bind(item_id)
                    .bind(tenant_id.0)
                    .execute(&mut *conn)
                    .await?;
                    if updated.rows_affected() == 0 {
                        return Err(ManagerError::not_found("backlog item"));
                    }
                    audit::insert(
                        &mut *conn,
                        &AuditEvent::new("backlog.archive")
                            .organization(org_id)
                            .actor(actor)
                            .resource("backlog_item", item_id)
                            .result(AuditResult::Success)
                            .request_id(request_id),
                    )
                    .await?;
                    Ok(item_id.to_string())
                })
            })
            .await?;
        self.get(tenant_id, parse_ref(outcome_ref(&outcome))?).await
    }

    async fn get(&self, tenant_id: TenantId, item_id: Uuid) -> Result<BacklogItem, ManagerError> {
        sqlx::query_as(&format!(
            "SELECT {ITEM_COLUMNS} FROM backlog_items WHERE id = $1 AND tenant_id = $2"
        ))
        .bind(item_id)
        .bind(tenant_id.0)
        .fetch_optional(&self.pool)
        .await?
        .ok_or_else(|| ManagerError::not_found("backlog item"))
    }
}

fn hash(value: &serde_json::Value) -> Result<String, ManagerError> {
    IdempotencyRequest::hash_request(value)
        .map_err(|_| ManagerError::InvalidInput("cannot hash request".into()))
}

fn outcome_ref(outcome: &IdempotencyOutcome) -> &str {
    match outcome {
        IdempotencyOutcome::New { response_reference }
        | IdempotencyOutcome::Replay { response_reference } => response_reference,
    }
}

fn parse_ref(reference: &str) -> Result<Uuid, ManagerError> {
    reference
        .parse()
        .map_err(|_| ManagerError::Service(anyhow::anyhow!("malformed backlog reference")))
}

/// Serialize rank and membership changes for one tenant.
pub(crate) async fn lock_tenant(
    conn: &mut PgConnection,
    tenant_id: TenantId,
) -> Result<(), ManagerError> {
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended('backlog:' || $1::text, 0))")
        .bind(tenant_id.0)
        .execute(&mut *conn)
        .await?;
    Ok(())
}

/// The rank just above the first (top) or below the last (bottom) active item.
pub(crate) async fn edge_rank(
    conn: &mut PgConnection,
    tenant_id: TenantId,
    top: bool,
) -> Result<i64, ManagerError> {
    let (min, max): (Option<i64>, Option<i64>) = sqlx::query_as(
        "SELECT MIN(rank), MAX(rank) FROM backlog_items
          WHERE tenant_id = $1 AND archived_at IS NULL",
    )
    .bind(tenant_id.0)
    .fetch_one(&mut *conn)
    .await?;
    Ok(if top {
        min.map_or(0, |m| m - RANK_GAP)
    } else {
        max.map_or(0, |m| m + RANK_GAP)
    })
}

/// Place `item` directly before or after `anchor`, renumbering the tenant's
/// active items with even gaps. Backlogs are small, and renumbering under the
/// tenant lock keeps ordering exact without fractional ranks.
async fn move_item(
    conn: &mut PgConnection,
    tenant_id: TenantId,
    item: Uuid,
    anchor: Uuid,
    after: bool,
) -> Result<(), ManagerError> {
    if item == anchor {
        return Err(ManagerError::InvalidInput(
            "an item cannot move relative to itself".into(),
        ));
    }
    let mut order: Vec<Uuid> = sqlx::query_scalar(
        "SELECT id FROM backlog_items WHERE tenant_id = $1 AND archived_at IS NULL
          ORDER BY rank, created_at",
    )
    .bind(tenant_id.0)
    .fetch_all(&mut *conn)
    .await?;
    order.retain(|id| *id != item);
    let at = order
        .iter()
        .position(|id| *id == anchor)
        .ok_or_else(|| ManagerError::not_found("anchor backlog item"))?;
    order.insert(if after { at + 1 } else { at }, item);
    let ranks: Vec<i64> = (0..order.len() as i64).map(|i| i * RANK_GAP).collect();
    sqlx::query(
        "UPDATE backlog_items b SET rank = v.rank
           FROM UNNEST($1::uuid[], $2::bigint[]) AS v(id, rank)
          WHERE b.id = v.id",
    )
    .bind(&order)
    .bind(&ranks)
    .execute(&mut *conn)
    .await?;
    Ok(())
}
