// crates/config/src/state.rs
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Ticket {
    pub id: String,
    pub title: String,
    pub body: String,
    pub priority: u32,
    pub branch: Option<String>,
    #[serde(default)]
    pub status: TicketStatus,
    #[serde(default)]
    pub issue_url: Option<String>,
    #[serde(default)]
    pub attempts: u32,
}

impl Ticket {
    pub const MAX_ATTEMPTS: u32 = 3;

    pub fn is_assignable(&self) -> bool {
        match &self.status {
            TicketStatus::Open => true,
            TicketStatus::Failed { attempts, .. } => *attempts < Self::MAX_ATTEMPTS,
            _ => false,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum TicketStatus {
    #[serde(rename = "open")]
    #[default]
    Open,
    #[serde(rename = "assigned")]
    Assigned { worker_id: String },
    #[serde(rename = "in_progress")]
    InProgress { worker_id: String },
    #[serde(rename = "merged")]
    Merged { worker_id: String, pr_number: u64 },
    #[serde(rename = "failed")]
    Failed {
        worker_id: String,
        reason: String,
        attempts: u32,
    },
    #[serde(rename = "completed")]
    Completed { worker_id: String, outcome: String },
    #[serde(rename = "exhausted")]
    Exhausted { worker_id: String, attempts: u32 },
    #[serde(rename = "awaiting_human")]
    AwaitingHuman {
        worker_id: String,
        reason: String,
        attempts: u32,
        #[serde(default)]
        kind: Option<String>,
    },
}

impl TicketStatus {
    /// Return whether this ticket status represents a terminal state
    /// (e.g. Merged, Exhausted, Failed with attempts >= MAX_ATTEMPTS,
    /// or Completed with an outcome other than "pr_opened").
    pub fn is_terminal(&self) -> bool {
        match self {
            Self::Merged { .. } | Self::Exhausted { .. } => true,
            Self::Failed { attempts, .. } => *attempts >= Ticket::MAX_ATTEMPTS,
            Self::Completed { outcome, .. } => outcome != "pr_opened",
            _ => false,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkerSlot {
    pub id: String,
    pub status: WorkerStatus,
    #[serde(default)]
    pub workspace_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum WorkerStatus {
    Idle,
    Assigned {
        ticket_id: String,
        issue_url: Option<String>,
    },
    Working {
        ticket_id: String,
        issue_url: Option<String>,
    },
    Done {
        ticket_id: String,
        outcome: String,
    },
    Suspended {
        ticket_id: String,
        reason: String,
        issue_url: Option<String>,
    },
}

impl WorkerStatus {
    /// Return the ticket ID associated with this worker status, if any.
    pub fn ticket_id(&self) -> Option<&str> {
        match self {
            Self::Assigned { ticket_id, .. }
            | Self::Working { ticket_id, .. }
            | Self::Done { ticket_id, .. }
            | Self::Suspended { ticket_id, .. } => Some(ticket_id.as_str()),
            Self::Idle => None,
        }
    }
}

pub const KEY_TICKETS: &str = "tickets";
pub const KEY_WORKER_SLOTS: &str = "worker_slots";
pub const KEY_PENDING_PRS: &str = "pending_prs";
pub const KEY_MERGE_READY_PRS: &str = "merge_ready_prs";
#[deprecated(note = "Use KEY_PENDING_PRS for clarity")]
pub const KEY_OPEN_PRS: &str = "open_prs";
pub const KEY_COMMAND_GATE: &str = "command_gate";
pub const KEY_DOCUMENTATION_QUEUE: &str = "documentation_queue";

pub const ACTION_WORK_ASSIGNED: &str = "work_assigned";
pub const ACTION_PR_OPENED: &str = "pr_opened";
pub const ACTION_NO_WORK: &str = "no_work";
pub const ACTION_EMPTY: &str = "empty";
pub const ACTION_FAILED: &str = "failed";
pub const ACTION_DEPLOYED: &str = "deployed";
pub const ACTION_DEPLOY_FAILED: &str = "deploy_failed";
pub const ACTION_MERGE_BLOCKED: &str = "merge_blocked";
pub const ACTION_MERGE_PRS: &str = "merge_prs";
pub const ACTION_CONFLICTS_DETECTED: &str = "conflicts_detected";
pub const ACTION_ADDRESS_REVIEW_DISPATCHED: &str = "address_review_dispatched";
/// VESSEL could not dispatch `/address_review` because no live FORGE chat
/// existed — route to NEXUS so it provisions a FORGE worker that delivers the
/// persisted rework directive as its chat initial prompt.
pub const ACTION_REWORK_PROVISION_NEEDED: &str = "rework_provision_needed";
pub const ACTION_CI_FIX_NEEDED: &str = "ci_fix_needed";
pub const ACTION_AWAITING_HUMAN: &str = "awaiting_human";
pub const ACTION_PLANNING_GATE: &str = "planning_gate";

// ── Ticket-scoped SharedStore key prefixes (Phase 5) ────────────────────

/// Build a ticket-scoped key like `ticket:T-42:chat:forge`.
pub fn ticket_key(ticket_id: &str, subkey: &str) -> String {
    format!("ticket:{}:{}", ticket_id, subkey)
}

/// Key suffix for the workspace ID assigned to a ticket + role.
/// Full key: `ticket:{id}:workspace:{role}`
pub const KEY_TICKET_WORKSPACE: &str = "workspace";

/// Key suffix for the task dispatch payload from Nexus to Forge.
/// Full key: `ticket:{id}:dispatch:{role}`
pub const KEY_TICKET_DISPATCH: &str = "dispatch";

/// Key suffix for the Coder Chat ID bound to a ticket + role.
/// Full key: `ticket:{id}:chat:{role}`
pub const KEY_TICKET_CHAT: &str = "chat";

/// Key suffix for Sentinel review results.
/// Full key: `ticket:{id}:review:{role}`
pub const KEY_TICKET_REVIEW: &str = "review";

// ── Sentinel review-type namespaces ─────────────────────────────────────
// SENTINEL retains one ticket conversation in ticket:{id}:sentinel_session.
// Each phase/revision/head/round has separate verdict and action keys. The
// round-specific chat keys are aliases to the same conversation, not separate
// reviewers. A completed round must not suppress dispatch of the next round.

/// SENTINEL reviews the plan before implementation (planning gate).
pub const REVIEW_TYPE_PLANNING_GATE: &str = "planning_gate";
/// SENTINEL reviews the completed pull request (final/PR review). "Segment"
/// evaluations (`segment-N-eval.md`) are part of this same review.
pub const REVIEW_TYPE_PR: &str = "pr_review";

/// Bind PR review state to the exact lifecycle revision, head, and review round.
pub fn pr_review_namespace(revision: u64, head: &str, round: u64) -> String {
    format!("pr_review:{revision}:{head}:{round}")
}

/// Build the review-type-scoped SENTINEL chat binding key.
/// e.g. `ticket:T-42:chat:sentinel:pr_review`
pub fn review_chat_key(ticket_id: &str, review_type: &str) -> String {
    format!("ticket:{}:chat:sentinel:{}", ticket_id, review_type)
}

/// Build the review-type-scoped SENTINEL verdict key.
/// e.g. `ticket:T-42:review:sentinel:pr_review`
pub fn review_verdict_key(ticket_id: &str, review_type: &str) -> String {
    format!("ticket:{}:review:sentinel:{}", ticket_id, review_type)
}

/// Build the review-type-scoped SENTINEL chat-action key.
/// e.g. `ticket:T-42:chat_action:sentinel:pr_review`
pub fn review_action_key(ticket_id: &str, review_type: &str) -> String {
    format!("ticket:{}:chat_action:sentinel:{}", ticket_id, review_type)
}

/// Key suffix for vessel deployment status.
/// Full key: `ticket:{id}:deployment`
pub const KEY_TICKET_DEPLOYMENT: &str = "deployment";

/// Key suffix for the post-merge LORE documentation gate record.
/// Full key: `ticket:{id}:docs` (see [`crate::docs_lifecycle::DocsRecord`]).
pub const KEY_TICKET_DOCS: &str = "docs";
/// Operator docs decision ([`crate::docs_lifecycle::DocsControl`]), stored
/// under the controller-only `ctl:{tenant}:` prefix, never `ns:{tenant}:`.
pub const KEY_TICKET_DOCS_CONTROL: &str = "docs_control";

/// Key suffix for NEXUS's record of the last LORE instruction it delivered.
/// Full key: `ticket:{id}:docs_delivery`. Controller-private; never an authority.
pub const KEY_TICKET_DOCS_DELIVERY: &str = "docs_delivery";

/// Tenant marker: merged tickets that predate the docs gate have been skipped.
pub const KEY_DOCS_CUTOVER: &str = "docs:cutover_v1";

/// Written whenever a closed docs record is reopened, so readers that cache
/// closed records (NEXUS's LORE driver) know to refresh.
pub const KEY_DOCS_REOPENED: &str = "docs:reopened";

/// Key suffix for current ticket status.
/// Full key: `ticket:{id}:status`
pub const KEY_TICKET_STATUS: &str = "status";

/// Key suffix for the last action Nexus took on a chat (for waiting disambiguation).
/// Full key: `ticket:{id}:chat_action:{role}`
pub const KEY_TICKET_CHAT_ACTION: &str = "chat_action";

/// Key suffix for recovery attempt counter.
/// Full key: `ticket:{id}:recovery_attempts`
pub const KEY_TICKET_RECOVERY_ATTEMPTS: &str = "recovery_attempts";

/// Key suffix for the diff_status payload from coder chats.
/// Full key: `ticket:{id}:diff_status:{role}`
pub const KEY_TICKET_DIFF_STATUS: &str = "diff_status";

/// Key suffix for a pending rework directive (e.g. `/ci_fix` or `/address_review`)
/// that VESSEL could not deliver because no live forge chat existed at dispatch time.
/// NEXUS reads this when it creates/reuses the forge chat so the new chat starts with
/// only the targeted rework directive instead of the full ticket-assignment blast, then
/// clears the key.
/// Full key: `ticket:{id}:rework_directive:{role}`
pub const KEY_TICKET_REWORK_DIRECTIVE: &str = "rework_directive";

/// Key suffix for the stable delivery identifier paired with a pending rework
/// directive. VESSEL creates a fresh identifier for each new rework round and
/// NEXUS preserves it across delivery retries, so identical directives from
/// separate rounds are not collapsed by the Manager's idempotency key.
/// Full key: `ticket:{id}:rework_delivery_id:{role}`
pub const KEY_TICKET_REWORK_DELIVERY_ID: &str = "rework_delivery_id";

/// Heartbeat key pattern: `heartbeat:{role}-T-{ticket_id}`
pub fn heartbeat_key(role: &str, ticket_id: &str) -> String {
    format!("heartbeat:{}-T-{}", role, ticket_id)
}

/// Heartbeat payload written by each workspace.
/// Stored as JSON under the `heartbeat:{role}-T-{ticket_id}` key.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HeartbeatRecord {
    pub ts: u64,
    pub ws_id: String,
    pub status: String,
}

/// Build a full ticket-scoped shared store key path.
/// e.g. `ticket:T-42:chat:forge`
pub fn full_ticket_key(ticket_id: &str, subkey: &str, role: &str) -> String {
    format!("ticket:{}:{}:{}", ticket_id, subkey, role)
}

/// Build a full ticket-scoped shared store key path without role suffix.
/// e.g. `ticket:T-42:status`
pub fn full_ticket_key_flat(ticket_id: &str, subkey: &str) -> String {
    format!("ticket:{}:{}", ticket_id, subkey)
}

// ── `/address_review` rework-loop keys (shared VESSEL/FORGE/NEXUS) ───────

/// Flat key for the PR head SHA VESSEL last dispatched `/address_review` for.
/// A live value means FORGE is (or was) addressing the review on that head and
/// the PR must not be re-dispatched for the same SHA. NEXUS treats a live value
/// as a reason to keep re-adding the PR so VESSEL can resume polling.
/// Full key: `_address_review_dispatched_{pr_number}`
pub fn address_review_dispatched_key(pr_number: u64) -> String {
    format!("_address_review_dispatched_{}", pr_number)
}

/// Flat key FORGE writes after it has addressed a VESSEL-dispatched
/// `/address_review` and re-armed the PR with `status set review_ready`. VESSEL
/// watches for these markers so it re-polls the PR without depending on NEXUS
/// re-discovery, then clears the marker once it re-adds the PR.
/// Full key: `_address_review_rearmed_{pr_number}`
pub fn address_review_rearmed_key(pr_number: u64) -> String {
    format!("_address_review_rearmed_{}", pr_number)
}

/// Flat key for the ISO 8601 / RFC 3339 timestamp when VESSEL last dispatched `/address_review`.
/// Full key: `_address_review_dispatched_at_{pr_number}`
pub fn address_review_dispatched_at_key(pr_number: u64) -> String {
    format!("_address_review_dispatched_at_{}", pr_number)
}

/// Flat key for the number of `/address_review` attempts dispatched for a PR.
/// Full key: `_address_review_attempts_{pr_number}`
pub fn address_review_attempts_key(pr_number: u64) -> String {
    format!("_address_review_attempts_{}", pr_number)
}
