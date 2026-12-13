//! The controller's side of the backlog: claim ready items, report progress.
//!
//! Only the tenant's NEXUS controller may call these; worker workspaces hold
//! the same tenant scope but can never claim work or rewrite progress. The
//! tenant, organization and workspace always come from the authenticated
//! [`RuntimeScope`], never from the request.
//!
//! Claims are leases. [`claim`](BacklogService::claim) takes ready items with
//! `FOR UPDATE SKIP LOCKED`, so concurrent claimers (Manager replicas, a
//! restarted controller racing its predecessor) never share an item. Each
//! [`sync`](BacklogService::sync) renews the leases the controller still holds
//! and records progress. A controller that disappears stops renewing; its
//! items show as stale and its successor re-asserts or requeues them on its
//! first sync, so backlog membership is never lost.
//!
//! The first sync for a tenant created before the backlog existed adopts its
//! in-flight tickets as ready items held by the controller, then switches the
//! tenant to enforcement. Tickets that were merely open are not adopted: from
//! then on they need a person to add them.

use super::{edge_rank, lock_tenant, BacklogService, PROGRESS_VALUES, TERMINAL_PROGRESS};
use crate::error::ManagerError;
use crate::runtime::RuntimeScope;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// How long a claim lives without renewal. The controller syncs every pass,
/// far more often than this.
pub const CLAIM_TTL_SECS: f64 = 600.0;
/// Upper bound on items claimed in one call.
pub const MAX_CLAIM: i64 = 10;
/// Upper bound on tickets in one sync.
pub const MAX_SYNC_TICKETS: usize = 500;
const MAX_EARLIER_NUMBERS: usize = 20_000;

/// `POST /runtime/backlog/claim` body.
#[derive(Debug, Deserialize)]
pub struct ClaimRequest {
    #[serde(default = "one")]
    pub max: i64,
}

fn one() -> i64 {
    1
}

/// One item handed to the controller.
#[derive(Debug, Serialize, sqlx::FromRow)]
pub struct ClaimedItem {
    pub item_id: Uuid,
    pub issue_number: i32,
    pub issue_url: String,
    pub title: String,
    pub rank: i64,
    pub claim_token: Uuid,
    pub claim_expires_at: DateTime<Utc>,
}

#[derive(Debug, Serialize)]
pub struct ClaimResponse {
    pub items: Vec<ClaimedItem>,
}

/// What the controller observed for one ticket.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct ProgressReport {
    pub progress: String,
    #[serde(default)]
    pub phase: Option<String>,
    #[serde(default)]
    pub blocked_reason: Option<String>,
    #[serde(default)]
    pub active_role: Option<String>,
    #[serde(default)]
    pub pr_number: Option<i32>,
    #[serde(default)]
    pub pr_state: Option<String>,
    #[serde(default)]
    pub issue_state: Option<String>,
    /// Current GitHub title, refreshing the display cache.
    #[serde(default)]
    pub title: Option<String>,
}

/// One ticket the controller holds or knows about.
#[derive(Debug, Clone, Deserialize)]
pub struct SyncTicket {
    pub issue_number: i32,
    pub ticket_id: String,
    pub issue_url: String,
    /// The token from the claim, when the controller has one.
    #[serde(default)]
    pub claim_token: Option<Uuid>,
    /// The controller is actively working this ticket (assigned, in progress,
    /// awaiting review/merge or a human). Only in-flight tickets can be
    /// re-asserted after a restart or adopted during rollout.
    #[serde(default)]
    pub in_flight: bool,
    /// Give the item back (paused or removed before work started).
    #[serde(default)]
    pub release: bool,
    #[serde(default)]
    pub report: Option<ProgressReport>,
}

/// `POST /runtime/backlog/sync` body.
#[derive(Debug, Deserialize)]
pub struct SyncRequest {
    pub tickets: Vec<SyncTicket>,
    /// `tickets` is everything the controller holds. Items this controller
    /// held that are missing (for example after a full tenant reset), or whose
    /// holder's lease lapsed, go back to the queue.
    #[serde(default)]
    pub complete: bool,
    /// Issue numbers the controller already sent in earlier batches of the
    /// same snapshot. A snapshot over [`MAX_SYNC_TICKETS`] arrives in several
    /// requests; only the last has `complete`, and it names the rest here so
    /// they are not mistaken for missing.
    #[serde(default)]
    pub earlier: Vec<i32>,
}

#[derive(Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum SyncStatus {
    /// The controller holds the item; keep working.
    Held,
    /// The item went back to the queue or reached a terminal state.
    Released,
    /// Another controller holds the item, or this controller's claim lapsed
    /// and the ticket was not in flight. Stop working on it.
    ClaimLost,
    /// No backlog item for this issue. Do not start work on it.
    NotInBacklog,
}

/// The backlog's view of one synced ticket.
#[derive(Debug, Serialize)]
pub struct SyncItem {
    pub issue_number: i32,
    pub item_id: Option<Uuid>,
    pub status: SyncStatus,
    pub claim_token: Option<Uuid>,
    /// `ready` or `paused`; a paused or archived item must not be retried.
    pub readiness: Option<String>,
    pub archived: bool,
    pub rank: Option<i64>,
}

#[derive(Debug, Serialize)]
pub struct SyncResponse {
    pub enforced: bool,
    pub items: Vec<SyncItem>,
    /// Items returned to the queue because no controller holds them any more.
    pub requeued: i64,
}

/// The claim state of one item, read under its row lock during a sync.
#[derive(sqlx::FromRow)]
struct ItemClaimRow {
    id: Uuid,
    claim_token: Option<Uuid>,
    claimed_by: Option<Uuid>,
    /// Unclaimed, or the holder stopped renewing.
    lapsed: bool,
    readiness: String,
    archived: bool,
    progress: String,
    rank: i64,
}

fn require_controller(scope: &RuntimeScope) -> Result<(), ManagerError> {
    if scope.workspace_role != "nexus" {
        return Err(ManagerError::api(
            "WORKSPACE_UNAVAILABLE",
            "only the tenant's Nexus controller can use the backlog runtime API",
        ));
    }
    Ok(())
}

fn valid_code(value: &str, max: usize, allowed: impl Fn(char) -> bool) -> bool {
    !value.is_empty() && value.len() <= max && value.chars().all(allowed)
}

fn validate_ticket(ticket: &SyncTicket) -> Result<(), ManagerError> {
    let bad = |what: &str| ManagerError::InvalidInput(format!("invalid {what}"));
    if ticket.issue_number <= 0 {
        return Err(bad("issue_number"));
    }
    if !valid_code(&ticket.ticket_id, 64, |c| {
        c.is_ascii_alphanumeric() || c == '-' || c == '_'
    }) {
        return Err(bad("ticket_id"));
    }
    if !ticket.issue_url.starts_with("https://") || ticket.issue_url.len() > 512 {
        return Err(bad("issue_url"));
    }
    if let Some(r) = &ticket.report {
        if !PROGRESS_VALUES.contains(&r.progress.as_str()) {
            return Err(bad("progress"));
        }
        let lower = |c: char| c.is_ascii_lowercase() || c == '_';
        if r.phase
            .as_deref()
            .is_some_and(|p| !valid_code(p, 32, lower))
        {
            return Err(bad("phase"));
        }
        if r.active_role
            .as_deref()
            .is_some_and(|p| !valid_code(p, 32, lower))
        {
            return Err(bad("active_role"));
        }
        if r.blocked_reason.as_deref().is_some_and(|p| {
            !valid_code(p, 64, |c| {
                c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_'
            })
        }) {
            return Err(bad("blocked_reason"));
        }
        if r.pr_number.is_some_and(|n| n <= 0) {
            return Err(bad("pr_number"));
        }
        if r.pr_state
            .as_deref()
            .is_some_and(|s| !matches!(s, "open" | "merged" | "closed"))
        {
            return Err(bad("pr_state"));
        }
        if r.issue_state
            .as_deref()
            .is_some_and(|s| !matches!(s, "open" | "closed"))
        {
            return Err(bad("issue_state"));
        }
        if r.title
            .as_deref()
            .is_some_and(|t| t.is_empty() || t.len() > 1024)
        {
            return Err(bad("title"));
        }
    }
    Ok(())
}

/// Write a progress report and lease state for an item this controller holds.
/// `claim` is the token to keep (renewing the lease) or `None` to release.
async fn write_progress(
    conn: &mut sqlx::PgConnection,
    item_id: Uuid,
    scope: &RuntimeScope,
    ticket: &SyncTicket,
    claim: Option<Uuid>,
) -> Result<(), ManagerError> {
    let r = ticket.report.clone();
    let progress = match (&r, claim) {
        (Some(r), _) => Some(r.progress.clone()),
        // Released without a report: a run that never finished goes back to
        // the queue; a terminal one keeps its outcome.
        (None, None) => Some("queued".to_string()),
        (None, Some(_)) => None,
    };
    let r = r.unwrap_or_default();
    sqlx::query(
        "UPDATE backlog_items SET
            progress = CASE WHEN $2::text IS NULL THEN progress
                            WHEN $2 = 'queued' AND progress = ANY($14) THEN progress
                            ELSE $2 END,
            phase = CASE WHEN $2::text IS NULL THEN phase ELSE $3 END,
            blocked_reason = CASE WHEN $2::text IS NULL THEN blocked_reason ELSE $4 END,
            active_role = CASE WHEN $2::text IS NULL THEN active_role ELSE $5 END,
            pr_number = COALESCE($6, pr_number),
            pr_state = COALESCE($7, pr_state),
            issue_state = COALESCE($8, issue_state),
            title_snapshot = COALESCE($9, title_snapshot),
            title_fetched_at = CASE WHEN $9::text IS NULL THEN title_fetched_at ELSE now() END,
            ticket_id = $10,
            claim_token = $11,
            claimed_by = CASE WHEN $11::uuid IS NULL THEN NULL ELSE $12 END,
            claim_expires_at = CASE WHEN $11::uuid IS NULL THEN NULL
                                    ELSE now() + make_interval(secs => $13) END,
            last_runtime_report_at = now(),
            updated_at = now()
          WHERE id = $1",
    )
    .bind(item_id)
    .bind(progress)
    .bind(r.phase)
    .bind(r.blocked_reason)
    .bind(r.active_role)
    .bind(r.pr_number)
    .bind(r.pr_state)
    .bind(r.issue_state)
    .bind(r.title)
    .bind(&ticket.ticket_id)
    .bind(claim)
    .bind(scope.workspace_id.0)
    .bind(CLAIM_TTL_SECS)
    .bind(TERMINAL_PROGRESS)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

impl BacklogService {
    /// Claim up to `max` ready items for the controller, in rank order.
    pub async fn claim(
        &self,
        scope: &RuntimeScope,
        max: i64,
    ) -> Result<ClaimResponse, ManagerError> {
        require_controller(scope)?;
        let mut items: Vec<ClaimedItem> = sqlx::query_as(
            "WITH picked AS (
                SELECT id FROM backlog_items
                 WHERE tenant_id = $1 AND archived_at IS NULL AND readiness = 'ready'
                   AND (progress = 'queued'
                        OR (progress = 'claimed' AND claim_expires_at < now()))
                   AND (claim_token IS NULL OR claim_expires_at < now())
                 ORDER BY rank, created_at
                 LIMIT $2
                 FOR UPDATE SKIP LOCKED)
             UPDATE backlog_items b
                SET claim_token = gen_random_uuid(), claimed_by = $3,
                    claim_expires_at = now() + make_interval(secs => $4),
                    progress = 'claimed', blocked_reason = NULL,
                    last_runtime_report_at = now(), updated_at = now()
               FROM picked WHERE b.id = picked.id
             RETURNING b.id AS item_id, b.issue_number, b.issue_url,
                       b.title_snapshot AS title, b.rank, b.claim_token, b.claim_expires_at",
        )
        .bind(scope.tenant_id.0)
        .bind(max.clamp(1, MAX_CLAIM))
        .bind(scope.workspace_id.0)
        .bind(CLAIM_TTL_SECS)
        .fetch_all(&self.pool)
        .await?;
        items.sort_by_key(|i| i.rank);
        Ok(ClaimResponse { items })
    }

    /// Reconcile the controller's tickets with the backlog: renew held claims,
    /// record progress, apply releases, and (first time only) adopt in-flight
    /// tickets of a tenant that predates the backlog.
    pub async fn sync(
        &self,
        scope: &RuntimeScope,
        req: SyncRequest,
    ) -> Result<SyncResponse, ManagerError> {
        require_controller(scope)?;
        if req.earlier.len() > MAX_EARLIER_NUMBERS {
            return Err(ManagerError::InvalidInput(
                "too many earlier issue numbers".into(),
            ));
        }
        if req.tickets.len() > MAX_SYNC_TICKETS {
            return Err(ManagerError::InvalidInput(
                "too many tickets in one sync".into(),
            ));
        }
        for ticket in &req.tickets {
            validate_ticket(ticket)?;
        }
        let tenant_id = scope.tenant_id;
        let mut tx = self.pool.begin().await?;
        lock_tenant(&mut tx, tenant_id).await?;
        let enforced: bool = sqlx::query_scalar(
            "SELECT backlog_enforced_at IS NOT NULL FROM tenants WHERE id = $1 FOR UPDATE",
        )
        .bind(tenant_id.0)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or_else(|| ManagerError::api("TENANT_UNAVAILABLE", "tenant not found"))?;

        let mut items = Vec::with_capacity(req.tickets.len());
        for ticket in &req.tickets {
            let row: Option<ItemClaimRow> = sqlx::query_as(
                "SELECT id, claim_token, claimed_by,
                            claim_token IS NULL OR claim_expires_at < now() AS lapsed,
                            readiness, archived_at IS NOT NULL AS archived, progress, rank
                       FROM backlog_items
                      WHERE tenant_id = $1 AND issue_number = $2 FOR UPDATE",
            )
            .bind(tenant_id.0)
            .bind(ticket.issue_number)
            .fetch_optional(&mut *tx)
            .await?;

            let Some(ItemClaimRow {
                id: item_id,
                claim_token: token,
                claimed_by: holder,
                lapsed,
                readiness,
                archived,
                progress,
                rank,
            }) = row
            else {
                if enforced || !ticket.in_flight {
                    items.push(SyncItem {
                        issue_number: ticket.issue_number,
                        item_id: None,
                        status: SyncStatus::NotInBacklog,
                        claim_token: None,
                        readiness: None,
                        archived: false,
                        rank: None,
                    });
                    continue;
                }
                // Rollout adoption: an in-flight ticket of a pre-backlog
                // tenant becomes a ready item held by this controller.
                let item_id = Uuid::new_v4();
                let rank = edge_rank(&mut tx, tenant_id, false).await?;
                let title = ticket
                    .report
                    .as_ref()
                    .and_then(|r| r.title.clone())
                    .unwrap_or_else(|| ticket.ticket_id.clone());
                sqlx::query(
                    "INSERT INTO backlog_items
                        (id, organization_id, tenant_id, issue_number, issue_url,
                         title_snapshot, readiness, rank, progress)
                     VALUES ($1, $2, $3, $4, $5, $6, 'ready', $7, 'in_progress')",
                )
                .bind(item_id)
                .bind(scope.organization_id.0)
                .bind(tenant_id.0)
                .bind(ticket.issue_number)
                .bind(&ticket.issue_url)
                .bind(&title)
                .bind(rank)
                .execute(&mut *tx)
                .await?;
                let claim = Uuid::new_v4();
                write_progress(&mut tx, item_id, scope, ticket, Some(claim)).await?;
                items.push(SyncItem {
                    issue_number: ticket.issue_number,
                    item_id: Some(item_id),
                    status: SyncStatus::Held,
                    claim_token: Some(claim),
                    readiness: Some("ready".into()),
                    archived: false,
                    rank: Some(rank),
                });
                continue;
            };

            // The shared token alone is not enough: a live lease belongs to the
            // controller that holds it, so another workspace cannot renew it.
            let holder_ok = lapsed || holder.is_none() || holder == Some(scope.workspace_id.0);
            let token_matches =
                ticket.claim_token.is_some() && ticket.claim_token == token && holder_ok;
            // After a restart the controller has no token, but it can re-assert
            // an in-flight ticket nobody else holds.
            let reassert = ticket.in_flight
                && (lapsed || holder == Some(scope.workspace_id.0))
                && !TERMINAL_PROGRESS.contains(&progress.as_str());
            if !token_matches && !reassert {
                items.push(SyncItem {
                    issue_number: ticket.issue_number,
                    item_id: Some(item_id),
                    status: SyncStatus::ClaimLost,
                    claim_token: None,
                    readiness: Some(readiness),
                    archived,
                    rank: Some(rank),
                });
                continue;
            }
            let terminal = ticket
                .report
                .as_ref()
                .is_some_and(|r| TERMINAL_PROGRESS.contains(&r.progress.as_str()));
            let keep = if ticket.release || terminal {
                None
            } else {
                Some(if token_matches {
                    token.unwrap_or_else(Uuid::new_v4)
                } else {
                    Uuid::new_v4()
                })
            };
            write_progress(&mut tx, item_id, scope, ticket, keep).await?;
            items.push(SyncItem {
                issue_number: ticket.issue_number,
                item_id: Some(item_id),
                status: if keep.is_some() {
                    SyncStatus::Held
                } else {
                    SyncStatus::Released
                },
                claim_token: keep,
                readiness: Some(readiness),
                archived,
                rank: Some(rank),
            });
        }

        let mut requeued = 0;
        if req.complete {
            let mut mentioned: Vec<i32> = req.tickets.iter().map(|t| t.issue_number).collect();
            mentioned.extend_from_slice(&req.earlier);
            requeued = sqlx::query(
                "UPDATE backlog_items
                    SET progress = 'queued', blocked_reason = 'RECOVERED', phase = NULL,
                        active_role = NULL, claim_token = NULL, claimed_by = NULL,
                        claim_expires_at = NULL, updated_at = now()
                  WHERE tenant_id = $1
                    AND NOT (issue_number = ANY($2))
                    AND claim_token IS NOT NULL
                    AND claim_expires_at < now()
                    AND NOT (progress = ANY($3))",
            )
            .bind(tenant_id.0)
            .bind(&mentioned)
            .bind(TERMINAL_PROGRESS)
            .execute(&mut *tx)
            .await?
            .rows_affected() as i64;
        }
        if !enforced && req.complete {
            sqlx::query("UPDATE tenants SET backlog_enforced_at = now() WHERE id = $1")
                .bind(tenant_id.0)
                .execute(&mut *tx)
                .await?;
        }
        tx.commit().await?;
        Ok(SyncResponse {
            enforced: true,
            items,
            requeued,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ticket() -> SyncTicket {
        SyncTicket {
            issue_number: 4,
            ticket_id: "T-004".into(),
            issue_url: "https://github.com/acme/app/issues/4".into(),
            claim_token: None,
            in_flight: true,
            release: false,
            report: Some(ProgressReport {
                progress: "in_progress".into(),
                phase: Some("building".into()),
                active_role: Some("forge".into()),
                ..Default::default()
            }),
        }
    }

    #[test]
    fn accepts_a_well_formed_ticket() {
        validate_ticket(&ticket()).unwrap();
    }

    #[test]
    fn rejects_free_text_where_codes_are_expected() {
        let mut t = ticket();
        t.report.as_mut().unwrap().blocked_reason = Some("token sk-abc leaked".into());
        assert!(validate_ticket(&t).is_err());

        let mut t = ticket();
        t.report.as_mut().unwrap().progress = "shipped".into();
        assert!(validate_ticket(&t).is_err());

        let mut t = ticket();
        t.ticket_id = "T 1; DROP".into();
        assert!(validate_ticket(&t).is_err());

        let mut t = ticket();
        t.issue_url = "javascript:alert(1)".into();
        assert!(validate_ticket(&t).is_err());
    }
}
