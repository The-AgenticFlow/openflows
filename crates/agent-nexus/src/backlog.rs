//! The tenant backlog gate: NEXUS starts new work only on issues a person chose.
//!
//! Hosted controllers (a Manager is configured) ask the Manager every pass:
//! [`NexusNode::hosted_backlog_sync`] reports progress for every ticket the
//! controller holds and learns which of them it still owns, and
//! [`NexusNode::hosted_backlog_claim`] leases new ready items when FORGE
//! workers are idle. A ticket is dispatchable only when this pass's sync says
//! the controller holds it and the item is ready and not removed. The claim
//! tokens kept in the tenant store are only a hint: a worker that rewrites
//! them gains nothing, because the Manager re-checks ownership every pass.
//!
//! Without a Manager (plain local runs) the equivalent explicit opt-in is a
//! GitHub label (`openflows:ready` by default, `OPENFLOWS_BACKLOG_LABEL` to
//! change it): only open issues carrying it become tickets and are dispatched.
//!
//! Either way the synthetic CI setup ticket is system work and stays exempt,
//! and the gate fails closed: when the Manager cannot be asked, in-flight
//! tickets keep moving but nothing new starts.

use crate::NexusNode;
use anyhow::Result;
use config::{Ticket, TicketStatus, KEY_TICKETS};
use pocketflow_core::SharedStore;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::{BTreeMap, HashMap, HashSet};
use tracing::{debug, info, warn};

/// Claims this controller holds: ticket id -> claim.
pub const KEY_BACKLOG_CLAIMS: &str = "backlog_claims";
/// Ticket ids the gate allows to be dispatched this pass.
pub const KEY_BACKLOG_ELIGIBLE: &str = "backlog_eligible";
/// The last PR seen open per ticket: ticket id -> PR number.
pub const KEY_BACKLOG_PRS: &str = "backlog_prs";
pub const READY_LABEL_ENV: &str = "OPENFLOWS_BACKLOG_LABEL";
pub const DEFAULT_READY_LABEL: &str = "openflows:ready";
/// Must not exceed the Manager's per-sync limit.
const MAX_SYNC_TICKETS: usize = 500;

// ── Wire types (Manager runtime backlog API) ────────────────────────────────

#[derive(Debug, Clone, Deserialize)]
pub struct ClaimedItem {
    pub item_id: String,
    pub issue_number: i32,
    pub issue_url: String,
    pub title: String,
    pub rank: i64,
    pub claim_token: String,
}

#[derive(Debug, Deserialize)]
pub struct ClaimResponse {
    pub items: Vec<ClaimedItem>,
}

#[derive(Debug, Clone, Default, Serialize, PartialEq, Eq)]
pub struct ProgressReport {
    pub progress: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub phase: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub blocked_reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub active_role: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pr_number: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pr_state: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub issue_state: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct SyncTicket {
    pub issue_number: i32,
    pub ticket_id: String,
    pub issue_url: String,
    pub claim_token: Option<String>,
    pub in_flight: bool,
    pub release: bool,
    pub report: Option<ProgressReport>,
}

#[derive(Debug, Clone, Serialize)]
pub struct SyncRequest {
    pub tickets: Vec<SyncTicket>,
    pub complete: bool,
    /// Issue numbers sent in earlier batches of the same snapshot.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub earlier: Vec<i32>,
}

impl SyncRequest {
    /// Split a full snapshot into Manager-sized batches. Only the last batch
    /// is `complete`, and it names the numbers of the earlier ones.
    pub fn into_batches(self) -> Vec<SyncRequest> {
        if self.tickets.len() <= MAX_SYNC_TICKETS {
            return vec![self];
        }
        let complete = self.complete;
        let numbers: Vec<i32> = self.tickets.iter().map(|t| t.issue_number).collect();
        let chunks: Vec<Vec<SyncTicket>> = self
            .tickets
            .chunks(MAX_SYNC_TICKETS)
            .map(<[SyncTicket]>::to_vec)
            .collect();
        let last = chunks.len() - 1;
        chunks
            .into_iter()
            .enumerate()
            .map(|(i, tickets)| SyncRequest {
                earlier: if i == last {
                    numbers[..numbers.len() - tickets.len()].to_vec()
                } else {
                    Vec::new()
                },
                complete: complete && i == last,
                tickets,
            })
            .collect()
    }
}

#[derive(Debug, Clone, Copy, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum SyncStatus {
    Held,
    Released,
    ClaimLost,
    NotInBacklog,
}

#[derive(Debug, Clone, Deserialize)]
pub struct SyncItem {
    pub issue_number: i32,
    #[serde(default)]
    pub item_id: Option<String>,
    pub status: SyncStatus,
    #[serde(default)]
    pub claim_token: Option<String>,
    #[serde(default)]
    pub readiness: Option<String>,
    #[serde(default)]
    pub archived: bool,
    #[serde(default)]
    pub rank: Option<i64>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct SyncResponse {
    pub items: Vec<SyncItem>,
}

// ── Local state ─────────────────────────────────────────────────────────────

/// A backlog item this controller holds.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct HeldClaim {
    pub item_id: String,
    pub issue_number: i32,
    pub claim_token: String,
    #[serde(default)]
    pub rank: i64,
}

pub type Claims = BTreeMap<String, HeldClaim>;

/// What the latest phase record says about a ticket (`ticket:{id}:status`).
#[derive(Debug, Clone, Default)]
pub struct PhaseInfo {
    pub phase: Option<String>,
    pub role: Option<String>,
}

/// The label that opts an issue in when no Manager is configured.
pub fn ready_label() -> String {
    std::env::var(READY_LABEL_ENV)
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| DEFAULT_READY_LABEL.to_string())
}

/// The ticket id NEXUS uses for a GitHub issue (matches issue sync).
pub fn ticket_id_for(issue_number: u64) -> String {
    format!("T-{issue_number:03}")
}

/// The GitHub issue number behind a ticket; `None` for synthetic tickets.
pub fn issue_number(ticket: &Ticket) -> Option<i32> {
    if let Some(url) = &ticket.issue_url {
        if let Some((_, tail)) = url.rsplit_once("/issues/") {
            if let Ok(n) = tail.trim_end_matches('/').parse::<i32>() {
                return (n > 0).then_some(n);
            }
        }
    }
    ticket
        .id
        .strip_prefix("T-")
        .and_then(|n| n.parse::<i32>().ok())
        .filter(|n| *n > 0)
}

/// The controller is actively working the ticket, or it waits between
/// attempts. Such tickets can be re-asserted after a restart and are adopted
/// during rollout.
pub fn is_in_flight(status: &TicketStatus) -> bool {
    match status {
        TicketStatus::Assigned { .. }
        | TicketStatus::InProgress { .. }
        | TicketStatus::AwaitingHuman { .. } => true,
        TicketStatus::Completed { outcome, .. } => outcome == "pr_opened",
        TicketStatus::Failed { .. } => !status.is_terminal(),
        _ => false,
    }
}

/// A safe point to stop: nothing is running for the ticket right now.
fn at_rest(status: &TicketStatus) -> bool {
    matches!(status, TicketStatus::Open)
        || matches!(status, TicketStatus::Failed { .. }) && !status.is_terminal()
}

fn lower_code(value: Option<&str>) -> Option<String> {
    value
        .map(|v| v.trim().to_ascii_lowercase().replace('-', "_"))
        .filter(|v| {
            !v.is_empty() && v.len() <= 32 && v.chars().all(|c| c.is_ascii_lowercase() || c == '_')
        })
}

/// The longest prefix of `value` within `max` bytes, on a char boundary
/// (the Manager limits titles by bytes).
fn truncate_bytes(value: &str, max: usize) -> &str {
    if value.len() <= max {
        return value;
    }
    let mut end = max;
    while !value.is_char_boundary(end) {
        end -= 1;
    }
    &value[..end]
}

/// Map a ticket's runtime state to the backlog's progress vocabulary.
/// `github_title` overrides the cached ticket title when the issue was
/// fetched this pass; `None` omits the title so the Manager keeps its
/// existing snapshot.
pub fn progress_report(
    ticket: &Ticket,
    phase: Option<&PhaseInfo>,
    open_pr: Option<u64>,
    issue_closed: bool,
    github_title: Option<&str>,
) -> ProgressReport {
    let mut report = ProgressReport {
        phase: lower_code(phase.and_then(|p| p.phase.as_deref())),
        active_role: lower_code(phase.and_then(|p| p.role.as_deref())),
        title: github_title
            .or(Some(&ticket.title))
            .map(|t| truncate_bytes(t, 1024).to_string())
            .filter(|t| !t.trim().is_empty()),
        issue_state: Some(if issue_closed { "closed" } else { "open" }.to_string()),
        ..Default::default()
    };
    let with_pr = |report: &mut ProgressReport, number: Option<u64>, state: &str| {
        // VESSEL records 0 when it has no number; the Manager rejects a whole
        // sync that carries it.
        if let Some(n) = number.filter(|n| *n > 0) {
            report.pr_number = Some(n);
            report.pr_state = Some(state.to_string());
        }
    };
    let (progress, reason) = match &ticket.status {
        TicketStatus::Merged { pr_number, .. } => {
            with_pr(&mut report, Some(*pr_number), "merged");
            ("done", None)
        }
        TicketStatus::Exhausted { .. } => ("failed", Some("ATTEMPTS_EXHAUSTED")),
        TicketStatus::Failed { .. } if ticket.status.is_terminal() => {
            ("failed", Some("ATTEMPTS_EXHAUSTED"))
        }
        TicketStatus::Completed { outcome, .. } if outcome != "pr_opened" => {
            if issue_closed {
                ("closed_upstream", None)
            } else {
                ("failed", Some("NO_PULL_REQUEST"))
            }
        }
        TicketStatus::AwaitingHuman { .. } => ("needs_input", Some("HUMAN_INPUT_REQUIRED")),
        TicketStatus::Completed { .. } if issue_closed && open_pr.is_none() => {
            ("closed_upstream", None)
        }
        TicketStatus::Completed { .. } => {
            with_pr(&mut report, open_pr, "open");
            ("in_review", None)
        }
        _ if open_pr.is_some() => {
            with_pr(&mut report, open_pr, "open");
            ("in_review", None)
        }
        _ if issue_closed => ("closed_upstream", None),
        TicketStatus::Failed { .. } => ("in_progress", Some("RETRYING")),
        TicketStatus::Open => ("claimed", None),
        TicketStatus::Assigned { .. } | TicketStatus::InProgress { .. } => {
            let blocked = report.phase.as_deref() == Some("blocked");
            ("in_progress", blocked.then_some("BLOCKED"))
        }
    };
    report.progress = progress.to_string();
    report.blocked_reason = reason.map(str::to_string);
    report
}

/// Build the sync for every GitHub-backed ticket this controller knows (split
/// it with [`SyncRequest::into_batches`] before sending).
/// Never-started tickets without a claim are included so the Manager can say
/// they are not in the backlog (rollout cleanup of auto-imported tickets).
/// `issue_titles` carries the current GitHub title for issues fetched this
/// pass; absent entries fall back to the ticket's cached title.
pub fn build_sync(
    tickets: &[Ticket],
    claims: &Claims,
    phases: &HashMap<String, PhaseInfo>,
    open_prs: &HashMap<String, u64>,
    closed_issues: &HashSet<i32>,
    issue_titles: &HashMap<i32, String>,
) -> SyncRequest {
    let mut out = Vec::new();
    for ticket in tickets {
        let Some(number) = issue_number(ticket) else {
            continue;
        };
        let claim = claims.get(&ticket.id);
        if claim.is_none() && ticket.status.is_terminal() {
            continue;
        }
        let Some(url) = ticket
            .issue_url
            .clone()
            .filter(|u| u.starts_with("https://"))
        else {
            continue;
        };
        let github_title = issue_titles.get(&number).map(|s| s.as_str());
        out.push(SyncTicket {
            issue_number: number,
            ticket_id: ticket.id.clone(),
            issue_url: url,
            // The store is writable by workers; a malformed token would make
            // the Manager reject the whole sync, so send only real UUIDs.
            claim_token: claim
                .map(|c| c.claim_token.clone())
                .filter(|t| uuid::Uuid::parse_str(t).is_ok()),
            in_flight: is_in_flight(&ticket.status),
            release: false,
            report: Some(progress_report(
                ticket,
                phases.get(&ticket.id),
                open_prs.get(&ticket.id).copied(),
                closed_issues.contains(&number),
                github_title,
            )),
        });
    }
    SyncRequest {
        tickets: out,
        complete: true,
        earlier: Vec::new(),
    }
}

/// The result of applying a sync to local state.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Applied {
    /// Ticket ids that may be dispatched this pass.
    pub eligible: HashSet<String>,
    /// Held tickets at rest whose item was paused or removed: give them back.
    pub release: Vec<String>,
    /// Never-started tickets removed because no backlog item backs them.
    pub dropped: Vec<String>,
}

/// Apply the Manager's answer: keep or forget claims, decide which tickets
/// may run, and drop never-started tickets nobody chose.
pub fn apply_sync(resp: &SyncResponse, tickets: &mut Vec<Ticket>, claims: &mut Claims) -> Applied {
    let by_issue: HashMap<i32, &SyncItem> =
        resp.items.iter().map(|i| (i.issue_number, i)).collect();
    let mut applied = Applied::default();
    for ticket in tickets.iter() {
        let Some(item) = issue_number(ticket).and_then(|n| by_issue.get(&n)) else {
            continue;
        };
        match item.status {
            SyncStatus::Held => {
                let rank = item
                    .rank
                    .unwrap_or_else(|| claims.get(&ticket.id).map_or(0, |c| c.rank));
                if let (Some(item_id), Some(token)) = (&item.item_id, &item.claim_token) {
                    claims.insert(
                        ticket.id.clone(),
                        HeldClaim {
                            item_id: item_id.clone(),
                            issue_number: item.issue_number,
                            claim_token: token.clone(),
                            rank,
                        },
                    );
                }
                let ready = item.readiness.as_deref() == Some("ready") && !item.archived;
                if ready {
                    applied.eligible.insert(ticket.id.clone());
                } else if at_rest(&ticket.status) {
                    applied.release.push(ticket.id.clone());
                }
            }
            SyncStatus::Released | SyncStatus::ClaimLost | SyncStatus::NotInBacklog => {
                claims.remove(&ticket.id);
                if at_rest(&ticket.status) {
                    applied.dropped.push(ticket.id.clone());
                } else if item.status == SyncStatus::ClaimLost {
                    warn!(
                        ticket_id = %ticket.id,
                        "Another controller holds this backlog item; it will not be retried here"
                    );
                }
            }
        }
    }
    tickets.retain(|t| !applied.dropped.contains(&t.id));
    let live: HashSet<&String> = tickets.iter().map(|t| &t.id).collect();
    claims.retain(|id, _| live.contains(id));
    applied
}

/// Create (or reset a finished) ticket for a freshly claimed item.
pub fn materialize(
    item: &ClaimedItem,
    title: &str,
    body: &str,
    tickets: &mut Vec<Ticket>,
    claims: &mut Claims,
) -> String {
    let id = ticket_id_for(item.issue_number as u64);
    match tickets.iter_mut().find(|t| t.id == id) {
        Some(existing) if at_rest(&existing.status) || existing.status.is_terminal() => {
            existing.status = TicketStatus::Open;
            existing.attempts = 0;
            existing.title = title.to_string();
            existing.body = body.to_string();
            existing.issue_url = Some(item.issue_url.clone());
        }
        Some(_) => {}
        None => tickets.push(Ticket {
            id: id.clone(),
            title: title.to_string(),
            body: body.to_string(),
            priority: 0,
            branch: None,
            status: TicketStatus::Open,
            issue_url: Some(item.issue_url.clone()),
            attempts: 0,
        }),
    }
    claims.insert(
        id.clone(),
        HeldClaim {
            item_id: item.item_id.clone(),
            issue_number: item.issue_number,
            claim_token: item.claim_token.clone(),
            rank: item.rank,
        },
    );
    id
}

/// Whether the gate lets this ticket be dispatched now.
pub fn dispatchable(ticket: &Ticket, eligible: &HashSet<String>) -> bool {
    ticket.is_assignable()
        && (crate::is_synthetic_ci_setup_ticket(ticket) || eligible.contains(&ticket.id))
}

/// Whether NEXUS releases this slot back to Idle when work is assignable: its
/// worker is Done, or its ticket is terminal. LORE slots are bound to merged
/// tickets by design and are released by the docs driver instead.
pub fn recyclable(slot: &config::WorkerSlot, tickets: &[Ticket]) -> bool {
    use config::WorkerStatus::{Assigned, Done, Working};
    let terminal = !crate::RoleTraits::of(&slot.id).serves_terminal_tickets
        && match &slot.status {
            Assigned { ticket_id, .. } | Working { ticket_id, .. } => tickets
                .iter()
                .any(|t| t.id == *ticket_id && t.status.is_terminal()),
            _ => false,
        };
    matches!(slot.status, Done { .. }) || terminal
}

/// Backlog order for dispatch: synthetic CI first, then by backlog rank.
pub fn rank_of(ticket: &Ticket, claims: &Claims) -> i64 {
    if crate::is_synthetic_ci_setup_ticket(ticket) {
        i64::MIN
    } else {
        claims.get(&ticket.id).map_or(i64::MAX, |c| c.rank)
    }
}

/// Read the eligible set the last gate pass stored.
pub async fn stored_eligible(store: &SharedStore) -> HashSet<String> {
    store
        .get_typed::<Vec<String>>(KEY_BACKLOG_ELIGIBLE)
        .await
        .unwrap_or_default()
        .into_iter()
        .collect()
}

/// This pass's open GitHub issues. Seeing an issue never makes it work: see
/// this module for what may be dispatched.
#[derive(Default)]
pub(crate) struct IssueSnapshot {
    pub(crate) issues: Vec<github::GitHubIssueResponse>,
    /// The list was fetched this pass.
    pub(crate) fetched: bool,
    /// The list holds every open issue, so an absent issue is closed or gone.
    pub(crate) complete: bool,
}

impl IssueSnapshot {
    /// Issue numbers of tickets whose issue is known to be closed or gone.
    fn closed_among(&self, tickets: &[Ticket]) -> HashSet<i32> {
        if !(self.fetched && self.complete) {
            return Default::default();
        }
        let open: HashSet<u64> = self.issues.iter().map(|i| i.number).collect();
        tickets
            .iter()
            .filter_map(issue_number)
            .filter(|n| !open.contains(&(*n as u64)))
            .collect()
    }

    /// Current GitHub titles for issues fetched this pass, keyed by number.
    fn title_map(&self) -> HashMap<i32, String> {
        if !self.fetched {
            return HashMap::new();
        }
        self.issues
            .iter()
            .filter(|i| i.pull_request.is_none())
            .filter_map(|i| {
                let n = i32::try_from(i.number).ok()?;
                Some((n, i.title.clone()))
            })
            .collect()
    }

    /// Local runs: tickets whose issue is open and carries the ready label
    /// (the list was already fetched filtered by it).
    fn labeled_eligible(&self, tickets: &[Ticket]) -> HashSet<String> {
        let labeled: HashSet<u64> = self
            .issues
            .iter()
            .filter(|i| i.pull_request.is_none())
            .map(|i| i.number)
            .collect();
        tickets
            .iter()
            .filter(|t| issue_number(t).is_some_and(|n| labeled.contains(&(n as u64))))
            .map(|t| t.id.clone())
            .collect()
    }
}

impl NexusNode {
    /// Fetch this pass's open issues. Hosted controllers create tickets only
    /// from backlog claims (this module), so they just return the list. Local
    /// runs (no Manager) list only issues carrying the ready label and track
    /// those as tickets.
    pub(crate) async fn sync_issues(
        &self,
        store: &SharedStore,
        owner: &str,
        repo_name: &str,
    ) -> Result<IssueSnapshot> {
        if owner.is_empty() || repo_name.is_empty() {
            return Ok(IssueSnapshot::default());
        }

        let token = self.github_api_token().await?;

        let client = github::GithubRestClient::new(&token);
        let hosted = self.runtime_control.is_some();
        let listed = if hosted {
            client.list_open_issues(owner, repo_name).await
        } else {
            client
                .list_open_issues_labeled(owner, repo_name, &ready_label())
                .await
        };
        let gh_issues = match listed {
            Ok(issues) => issues,
            Err(e) => {
                if hosted {
                    return Err(e.context("GitHub issue API request failed"));
                }
                warn!(error = %e, "GitHub API request failed during issue sync");
                return Ok(IssueSnapshot::default());
            }
        };
        let snapshot = IssueSnapshot {
            complete: if hosted {
                gh_issues.len() < 100
            } else {
                true // labeled list is fully paginated
            },
            fetched: true,
            issues: gh_issues,
        };
        if hosted {
            return Ok(snapshot);
        }

        let mut tickets: Vec<Ticket> = store.get_typed(KEY_TICKETS).await.unwrap_or_default();

        for issue in &snapshot.issues {
            if issue.pull_request.is_some() {
                continue;
            }

            let ticket_id = format!("T-{:03}", issue.number);
            if let Some(existing) = tickets.iter().find(|t| t.id == ticket_id) {
                // Preserve the current status, including AwaitingHuman. Escalation
                // is a deliberate terminal-for-humans state — a human must drive
                // recovery via `openflows tenant clean --name <tenant>` (which
                // resets AwaitingHuman/Failed tickets to Open). Re-fetching the
                // same ticket from the GitHub issue list on every sync pass must
                // NOT silently reopen it, otherwise the controller will retry
                // escalated work on every poll and repeat failed provisioning
                // and notifications indefinitely.
                debug!(
                    ticket_id = %existing.id,
                    status = ?existing.status,
                    "Ticket already tracked; preserving status during issue sync"
                );
                continue;
            }

            info!(ticket_id, title = %issue.title, "Synced new ticket from labeled GitHub issue");

            tickets.push(Ticket {
                id: ticket_id,
                title: issue.title.clone(),
                body: issue.body.clone().unwrap_or_default(),
                priority: 0,
                branch: None,
                status: TicketStatus::Open,
                issue_url: Some(issue.html_url.clone()),
                attempts: 0,
            });
        }

        store.set(KEY_TICKETS, json!(tickets)).await;
        Ok(snapshot)
    }

    /// Settle tickets whose PR left the open list without VESSEL: a person
    /// merged or closed it on GitHub. Without this the board would show the
    /// item in review forever, or closed without a merge, never Done.
    pub(crate) async fn settle_tracked_prs(
        &self,
        store: &SharedStore,
        client: &github::GithubRestClient,
        (owner, repo): (&str, &str),
        open: &[(Option<String>, u64)],
    ) {
        let mut tracked: BTreeMap<String, u64> =
            store.get_typed(KEY_BACKLOG_PRS).await.unwrap_or_default();
        let before = tracked.clone();
        for (ticket_id, number) in open {
            if let Some(ticket_id) = ticket_id {
                tracked.insert(ticket_id.clone(), *number);
            }
        }
        let mut tickets: Vec<Ticket> = store.get_typed(KEY_TICKETS).await.unwrap_or_default();
        let mut changed = false;
        for (ticket_id, number) in tracked.clone() {
            if open.iter().any(|(_, n)| *n == number) {
                continue;
            }
            let Some(ticket) = tickets
                .iter_mut()
                .find(|t| t.id == ticket_id && !t.status.is_terminal())
            else {
                tracked.remove(&ticket_id);
                continue;
            };
            match client.get_pull_request(owner, repo, number).await {
                Ok(pr) if pr.state == pocketflow_core::PrState::Merged => {
                    info!(%ticket_id, pr_number = number, "PR was merged on GitHub");
                    ticket.status = TicketStatus::Merged {
                        worker_id: "nexus-reconciliation".into(),
                        pr_number: number,
                    };
                }
                // Only while the ticket waits on review: an agent reworking it
                // may still open a replacement PR.
                Ok(pr)
                    if pr.state == pocketflow_core::PrState::Closed
                        && matches!(&ticket.status, TicketStatus::Completed { .. }) =>
                {
                    info!(%ticket_id, pr_number = number, "PR was closed without merging");
                    ticket.status = TicketStatus::Failed {
                        worker_id: "nexus-reconciliation".into(),
                        reason: format!("PR #{number} was closed without merging"),
                        attempts: Ticket::MAX_ATTEMPTS,
                    };
                }
                Ok(_) => continue,
                Err(error) => {
                    warn!(%error, pr_number = number, "Could not check PR outcome");
                    continue;
                }
            }
            tracked.remove(&ticket_id);
            changed = true;
        }
        // Tickets first: if the pass dies in between, the PR is checked again.
        if changed {
            store.set(KEY_TICKETS, json!(tickets)).await;
        }
        if tracked != before {
            store.set(KEY_BACKLOG_PRS, json!(tracked)).await;
        }
    }

    /// Hosted mode, start of a pass: sync with the Manager and return the
    /// tickets this controller may dispatch. Fails closed (empty set).
    pub(crate) async fn hosted_backlog_sync(
        &self,
        store: &SharedStore,
        runtime: &crate::runtime_control::RuntimeControlClient,
        tickets: &mut Vec<Ticket>,
        closed_issues: &HashSet<i32>,
        issue_titles: &HashMap<i32, String>,
    ) -> Option<HashSet<String>> {
        let mut claims: Claims = store
            .get_typed(KEY_BACKLOG_CLAIMS)
            .await
            .unwrap_or_default();
        let mut phases = HashMap::new();
        for ticket in tickets.iter().filter(|t| issue_number(t).is_some()) {
            let key =
                config::state::full_ticket_key_flat(&ticket.id, config::state::KEY_TICKET_STATUS);
            if let Some(v) = store.get(&key).await {
                phases.insert(
                    ticket.id.clone(),
                    PhaseInfo {
                        phase: v.get("phase").and_then(|p| p.as_str()).map(str::to_string),
                        role: v.get("role").and_then(|p| p.as_str()).map(str::to_string),
                    },
                );
            }
        }
        let open_prs: HashMap<String, u64> = store
            .get_typed::<Vec<serde_json::Value>>(config::KEY_PENDING_PRS)
            .await
            .unwrap_or_default()
            .iter()
            .filter_map(|p| {
                Some((
                    p.get("ticket_id")?.as_str()?.to_string(),
                    p.get("number")?.as_u64()?,
                ))
            })
            .collect();

        let request = build_sync(
            tickets,
            &claims,
            &phases,
            &open_prs,
            closed_issues,
            issue_titles,
        );
        let mut response = SyncResponse { items: Vec::new() };
        for batch in request.clone().into_batches() {
            match runtime.backlog_sync(&batch).await {
                Ok(r) => response.items.extend(r.items),
                Err(error) => {
                    warn!(%error, "Backlog sync failed; no new work starts this pass");
                    return None;
                }
            }
        }
        let applied = apply_sync(&response, tickets, &mut claims);
        if !applied.dropped.is_empty() {
            info!(
                tickets = ?applied.dropped,
                "Dropped tickets that are not in the tenant backlog"
            );
        }
        if !applied.release.is_empty() {
            let release: Vec<SyncTicket> = request
                .tickets
                .iter()
                .filter(|t| applied.release.contains(&t.ticket_id))
                .map(|t| SyncTicket {
                    claim_token: claims.get(&t.ticket_id).map(|c| c.claim_token.clone()),
                    release: true,
                    report: None,
                    ..t.clone()
                })
                .collect();
            // The Manager rejects more than MAX_SYNC_TICKETS per request, so
            // release in batches and forget each batch only once it succeeded.
            for batch in release.chunks(MAX_SYNC_TICKETS) {
                let ids: Vec<String> = batch.iter().map(|t| t.ticket_id.clone()).collect();
                let request = SyncRequest {
                    tickets: batch.to_vec(),
                    complete: false,
                    earlier: Vec::new(),
                };
                match runtime.backlog_sync(&request).await {
                    Ok(_) => {
                        info!(tickets = ?ids, "Released paused or removed backlog items");
                        tickets.retain(|t| !ids.contains(&t.id));
                        claims.retain(|id, _| !ids.contains(id));
                    }
                    Err(error) => warn!(%error, "Could not release paused backlog items"),
                }
            }
        }
        store.set(KEY_BACKLOG_CLAIMS, json!(claims)).await;
        Some(applied.eligible)
    }

    /// Pick this pass's dispatchable tickets: hosted controllers ask the
    /// Manager, local runs use the ready label.
    pub(crate) async fn backlog_gate(
        &self,
        store: &SharedStore,
        tickets: &mut Vec<Ticket>,
        issues: &IssueSnapshot,
        repository: (&str, &str),
    ) -> Option<HashSet<String>> {
        match &self.runtime_control {
            Some(runtime) => {
                let mut closed = issues.closed_among(tickets);
                let mut titles = issues.title_map();
                if issues.fetched && !issues.complete {
                    let listed: HashSet<u64> =
                        issues.issues.iter().map(|issue| issue.number).collect();
                    for number in tickets
                        .iter()
                        .filter(|ticket| !ticket.status.is_terminal())
                        .filter_map(issue_number)
                    {
                        if !listed.contains(&(number as u64)) {
                            match self.fetch_open_issue(repository, number as u64).await {
                                Ok(None) => {
                                    closed.insert(number);
                                }
                                Ok(Some((title, _))) => {
                                    titles.insert(number, title);
                                }
                                Err(error) => {
                                    warn!(%error, issue = number, "Could not verify issue state");
                                    return None;
                                }
                            }
                        }
                    }
                }
                self.hosted_backlog_sync(store, runtime, tickets, &closed, &titles)
                    .await
            }
            None => Some(issues.labeled_eligible(tickets)),
        }
    }

    /// Hosted mode: lease new ready items for idle FORGE capacity (unless CI
    /// setup has to finish first), turn them into tickets, and store the
    /// eligible set for the rest of the pass. Items outside this pass's
    /// open-issue list are fetched individually.
    pub(crate) async fn backlog_claim(
        &self,
        store: &SharedStore,
        tickets: &mut Vec<Ticket>,
        eligible: &mut HashSet<String>,
        ci_readiness: &crate::CiReadiness,
        issues: &IssueSnapshot,
        repository: (&str, &str),
    ) {
        if let Some(runtime) = &self.runtime_control {
            let ci_first = matches!(ci_readiness, crate::CiReadiness::Missing)
                || (matches!(ci_readiness, crate::CiReadiness::SetupInProgress)
                    && crate::ci_setup_ticket_active(tickets, eligible));
            if !ci_first {
                let slots: HashMap<String, config::WorkerSlot> = store
                    .get_typed(config::KEY_WORKER_SLOTS)
                    .await
                    .unwrap_or_default();
                let idle_forge = slots
                    .values()
                    .filter(|s| {
                        // Slots NEXUS recycles once work is assignable count
                        // as capacity now, or no item would ever be claimed.
                        (matches!(s.status, config::WorkerStatus::Idle) || recyclable(s, tickets))
                            && Self::worker_role(&s.id) == "forge"
                    })
                    .count();
                let waiting = tickets.iter().filter(|t| dispatchable(t, eligible)).count();
                let capacity = idle_forge.saturating_sub(waiting);
                self.claim_new_items(
                    store,
                    runtime,
                    tickets,
                    eligible,
                    capacity,
                    &issues.issues,
                    repository,
                )
                .await;
            }
        }
        let mut ids: Vec<&String> = eligible.iter().collect();
        ids.sort();
        store.set(KEY_BACKLOG_ELIGIBLE, json!(ids)).await;
    }

    #[allow(clippy::too_many_arguments)]
    async fn claim_new_items(
        &self,
        store: &SharedStore,
        runtime: &crate::runtime_control::RuntimeControlClient,
        tickets: &mut Vec<Ticket>,
        eligible: &mut HashSet<String>,
        capacity: usize,
        issues: &[github::GitHubIssueResponse],
        repository: (&str, &str),
    ) {
        if capacity == 0 {
            return;
        }
        let claimed = match runtime.backlog_claim(capacity).await {
            Ok(items) => items,
            Err(error) => {
                warn!(%error, "Backlog claim failed; no new work starts this pass");
                return;
            }
        };
        if claimed.is_empty() {
            return;
        }
        let mut claims: Claims = store
            .get_typed(KEY_BACKLOG_CLAIMS)
            .await
            .unwrap_or_default();
        let mut gone = Vec::new();
        for item in &claimed {
            let number = item.issue_number as u64;
            let found = match issues.iter().find(|i| i.number == number) {
                Some(issue) => Some((issue.title.clone(), issue.body.clone().unwrap_or_default())),
                None => match self.fetch_open_issue(repository, number).await {
                    Ok(result) => result,
                    Err(error) => {
                        warn!(%error, issue = number, "Could not read claimed issue; deferring dispatch until next pass");
                        continue;
                    }
                },
            };
            match found {
                Some((title, body)) => {
                    let ticket_id = ticket_id_for(number);
                    if tickets
                        .iter()
                        .any(|ticket| ticket.id == ticket_id && ticket.status.is_terminal())
                    {
                        let key = config::state::full_ticket_key_flat(
                            &ticket_id,
                            config::state::KEY_TICKET_STATUS,
                        );
                        store.del(&key).await;
                    }
                    let id = materialize(item, &title, &body, tickets, &mut claims);
                    info!(ticket_id = %id, issue = number, "Claimed backlog item");
                    eligible.insert(id);
                }
                None => gone.push(SyncTicket {
                    issue_number: item.issue_number,
                    ticket_id: ticket_id_for(number),
                    issue_url: item.issue_url.clone(),
                    claim_token: Some(item.claim_token.clone()),
                    in_flight: false,
                    release: false,
                    report: Some(ProgressReport {
                        progress: "closed_upstream".into(),
                        issue_state: Some("closed".into()),
                        blocked_reason: Some("ISSUE_GONE".into()),
                        ..Default::default()
                    }),
                }),
            }
        }
        if !gone.is_empty() {
            if let Err(error) = runtime
                .backlog_sync(&SyncRequest {
                    tickets: gone,
                    complete: false,
                    earlier: Vec::new(),
                })
                .await
            {
                warn!(%error, "Could not report closed backlog issues");
            }
        }
        store.set(KEY_BACKLOG_CLAIMS, json!(claims)).await;
    }

    /// An open, non-PR issue's title and body; `None` when it is closed, gone
    /// or a pull request.
    async fn fetch_open_issue(
        &self,
        (owner, repo): (&str, &str),
        number: u64,
    ) -> Result<Option<(String, String)>> {
        let token = self.github_api_token().await?;
        let client = github::GithubRestClient::new(&token);
        Ok(client
            .get_issue(owner, repo, number)
            .await?
            .filter(|i| i.pull_request.is_none() && i.state.as_deref() != Some("closed"))
            .map(|i| (i.title, i.body.unwrap_or_default())))
    }
}

#[cfg(test)]
#[path = "backlog_tests.rs"]
mod tests;
