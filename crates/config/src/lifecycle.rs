//! Authoritative ticket lifecycle. Scheduling/worker states are projections.
use anyhow::{ensure, Result};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum Phase {
    #[default]
    Planning,
    PlanReady,
    PlanRejected,
    Building,
    Testing,
    Submit,
    Done,
    Blocked,
}
impl Phase {
    pub fn parse(s: &str) -> Result<Self> {
        Ok(serde_json::from_value(serde_json::Value::String(
            s.to_owned(),
        ))?)
    }
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Planning => "planning",
            Self::PlanReady => "plan_ready",
            Self::PlanRejected => "plan_rejected",
            Self::Building => "building",
            Self::Testing => "testing",
            Self::Submit => "submit",
            Self::Done => "done",
            Self::Blocked => "blocked",
        }
    }
}
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Decision {
    #[serde(default)]
    pub pr_number: Option<u64>,
    pub round: u64,
    pub actor: String,
    pub approved: bool,
    pub report: String,
    pub revision: u64,
    pub head: Option<String>,
}
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(default)]
pub struct Lifecycle {
    pub history: Vec<TransitionRecord>,
    pub merge_pending: bool,
    pub pr_delivery: Option<Decision>,
    pub review_round: u64,
    pub version: u64,
    pub phase: Phase,
    pub role: String,
    pub ts: u64,
    pub plan: String,
    pub revision: u64,
    pub head: Option<String>,
    pub plan_decision: Option<Decision>,
    pub test_decision: Option<Decision>,
    pub test_human: Option<Decision>,
    /// When set, `submit` also needs an approved human testing decision.
    /// Off by default; nothing sets it yet, so current behaviour is unchanged.
    pub require_human_testing: bool,
    pub pr_decision: Option<Decision>,
    pub pr_human: Option<Decision>,
    pub verified_head: Option<String>,
    pub verification_task: Option<String>,
    pub pr_number: Option<u64>,
    pub merge_sha: Option<String>,
    pub feedback: Option<String>,
}
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TransitionRecord {
    pub version: u64,
    pub actor: String,
    pub from: Phase,
    pub to: Phase,
    pub ts: u64,
    pub detail: String,
    #[serde(default)]
    pub event_kind: String,
    #[serde(default)]
    pub revision: u64,
    #[serde(default)]
    pub review_round: u64,
    #[serde(default)]
    pub head: Option<String>,
    #[serde(default)]
    pub pr_number: Option<u64>,
    #[serde(default)]
    pub reason: Option<String>,
}
#[derive(Debug, Clone)]
pub enum Event {
    Move {
        phase: Phase,
        head: Option<String>,
    },
    Block {
        reason: String,
    },
    Plan {
        content: String,
    },
    Decide {
        round: u64,
        phase: Phase,
        approved: bool,
        report: String,
        revision: u64,
        head: Option<String>,
    },
    Verified {
        head: String,
        task: String,
    },
    Pr {
        number: u64,
    },
    BeginMerge {
        head: String,
    },
    CancelMerge,
    ReviewDelivered {
        round: u64,
    },
    ReconcileMerged {
        number: u64,
        sha: String,
    },
    Merged {
        number: u64,
        head: String,
        sha: String,
    },
}
/// The lifecycle context an accepted human decision was recorded against.
pub struct DecisionContext<'a> {
    pub phase: &'a str,
    pub revision: i64,
    pub review_round: i64,
    pub tested_head: Option<&'a str>,
    pub pr_number: Option<i64>,
    pub source: &'a str,
    /// Lifecycle version for `lifecycle` decisions; ignored otherwise.
    pub source_version: i64,
}

impl Lifecycle {
    /// Upgrade legacy records conservatively: unverifiable approvals never survive.
    pub fn decode(value: Option<serde_json::Value>) -> Result<Self> {
        let Some(value) = value else {
            return Ok(Self::default());
        };
        if value.get("version").is_some() {
            let mut state: Self = serde_json::from_value(value)?;
            // Older outbox entries did not identify their PR. They cannot be
            // safely delivered or used as proof of native review delivery.
            if state
                .pr_delivery
                .as_ref()
                .is_some_and(|d| d.pr_number.is_none())
            {
                state.pr_delivery = None;
                state.pr_decision = None;
                state.pr_human = None;
            }
            return Ok(state);
        }
        let legacy = value
            .as_str()
            .or_else(|| value.get("phase").and_then(|p| p.as_str()));
        ensure!(
            legacy.is_some(),
            "Malformed lifecycle record; refusing to reset it"
        );
        Ok(Self {
            phase: if matches!(legacy, Some("Merged" | "merged" | "done")) {
                Phase::Done
            } else {
                Phase::Planning
            },
            feedback: Some("Legacy state requires a new plan review".into()),
            ..Self::default()
        })
    }
    fn human_testing_satisfied(&self) -> bool {
        !self.require_human_testing || self.test_human.as_ref().is_some_and(|d| d.approved)
    }
    fn clear_work(&mut self) {
        self.head = None;
        self.verified_head = None;
        self.verification_task = None;
        self.test_decision = None;
        self.test_human = None;
        self.pr_decision = None;
        self.pr_human = None;
    }
    pub fn apply(&self, actor: &str, event: Event, ts: u64) -> Result<Self> {
        ensure!(self.phase != Phase::Done, "Done is terminal");
        let actor = actor.to_ascii_lowercase();
        ensure!(
            !self.merge_pending
                || matches!(
                    &event,
                    Event::Merged { .. } | Event::CancelMerge | Event::ReconcileMerged { .. }
                ),
            "Merge is in progress; reconcile before changing the candidate"
        );
        let detail = match &event {
            Event::Decide {
                approved,
                report,
                round,
                ..
            } => format!(
                "review round {round}: {}: {report}",
                if *approved { "approve" } else { "reject" }
            ),
            Event::Block { reason } => format!("blocked: {reason}"),
            Event::Plan { .. } => format!("plan revision {} uploaded", self.revision + 1),
            _ => format!("{event:?}"),
        };
        let event_kind = match &event {
            Event::Move { .. } => "move",
            Event::Block { .. } => "block",
            Event::Plan { .. } => "plan",
            Event::Decide { .. } => "decide",
            Event::Verified { .. } => "verified",
            Event::Pr { .. } => "pr",
            Event::BeginMerge { .. } => "begin_merge",
            Event::CancelMerge => "cancel_merge",
            Event::ReviewDelivered { .. } => "review_delivered",
            Event::ReconcileMerged { .. } => "reconcile_merged",
            Event::Merged { .. } => "merged",
        };
        let artifact_head = match &event {
            Event::Move { head, .. } | Event::Decide { head, .. } => head.clone(),
            Event::Verified { head, .. }
            | Event::BeginMerge { head }
            | Event::Merged { head, .. } => Some(head.clone()),
            _ => self.head.clone(),
        };
        let reason = match &event {
            Event::Block { reason } => Some(reason.clone()),
            Event::Decide {
                approved: false,
                report,
                ..
            } => Some(report.clone()),
            _ => None,
        };
        let event_review_round = match &event {
            Event::Decide { round, .. } => *round,
            _ => self.review_round,
        };
        let mut next = self.clone();
        match event {
            Event::Plan { content } => {
                ensure!(
                    actor == "forge" && self.phase == Phase::Planning,
                    "Plans may only be edited by FORGE in planning"
                );
                ensure!(!content.trim().is_empty(), "Plan must not be empty");
                next.plan = content;
                next.revision += 1;
                next.plan_decision = None;
                next.clear_work();
            }
            Event::Move { phase, head } => {
                ensure!(
                    actor == "forge"
                        || (actor == "vessel" && phase == Phase::Building)
                        || (actor == "sentinel"
                            && self.phase == Phase::Testing
                            && phase == Phase::Blocked),
                    "Actor cannot move lifecycle"
                );
                if self.phase == phase {
                    return Ok(self.clone());
                }
                let permitted = match (self.phase, phase) {
                    (_, Phase::Blocked) => true,
                    (
                        Phase::Blocked
                        | Phase::PlanRejected
                        | Phase::PlanReady
                        | Phase::Building
                        | Phase::Testing
                        | Phase::Submit,
                        Phase::Planning,
                    ) => true,
                    (Phase::Planning, Phase::PlanReady) => {
                        !self.plan.trim().is_empty() && self.revision > 0
                    }
                    (Phase::PlanReady, Phase::Building) => self
                        .plan_decision
                        .as_ref()
                        .is_some_and(|d| d.approved && d.revision == self.revision),
                    (Phase::Building, Phase::Testing) => {
                        head.as_ref().is_some_and(|s| !s.trim().is_empty())
                    }
                    (Phase::Testing, Phase::Submit) => {
                        self.human_testing_satisfied()
                            && self.test_decision.as_ref().is_some_and(|d| {
                                d.approved
                                    && d.revision == self.revision
                                    && d.round == self.review_round
                                    && d.head == self.head
                            })
                            && self.verified_head == self.head
                            && self.verification_task.is_some()
                            && self.head.is_some()
                    }
                    (Phase::Testing | Phase::Submit, Phase::Building) => true,
                    _ => false,
                };
                ensure!(
                    permitted,
                    "Invalid or ungated transition {} -> {}",
                    self.phase.as_str(),
                    phase.as_str()
                );
                if matches!(phase, Phase::Planning | Phase::Blocked) {
                    next.clear_work();
                    next.plan_decision = None;
                    if phase == Phase::Planning {
                        next.plan.clear();
                    }
                }
                if phase == Phase::Building {
                    next.clear_work();
                }
                if phase == Phase::Testing {
                    next.head = head;
                }
                if matches!(phase, Phase::PlanReady | Phase::Testing | Phase::Submit) {
                    next.review_round += 1;
                }
                // Moving on supersedes queued notification of an older review.
                // Its report remains in history; GitHub availability cannot
                // prevent rework from reaching a new testing round.
                next.pr_delivery = None;
                next.feedback = None;
                next.phase = phase;
            }
            Event::Block { reason } => {
                ensure!(
                    actor == "forge" || (actor == "sentinel" && self.phase == Phase::Testing),
                    "Actor cannot block lifecycle"
                );
                ensure!(
                    !reason.trim().is_empty(),
                    "Blocked lifecycle requires a reason"
                );
                next.clear_work();
                next.plan_decision = None;
                next.pr_delivery = None;
                next.feedback = Some(reason);
                next.phase = Phase::Blocked;
            }
            Event::Decide {
                round,
                phase,
                approved,
                report,
                revision,
                head,
            } => {
                ensure!(
                    phase == self.phase && round == self.review_round,
                    "Review phase or round changed"
                );
                ensure!(revision == self.revision, "Stale plan revision");
                ensure!(!report.trim().is_empty(), "Review requires a report");
                ensure!(
                    matches!(actor.as_str(), "sentinel" | "human"),
                    "Only SENTINEL or a human may review"
                );
                ensure!(
                    phase != Phase::PlanReady || actor == "sentinel",
                    "SENTINEL reviews the plan"
                );
                ensure!(
                    matches!(phase, Phase::PlanReady | Phase::Testing | Phase::Submit),
                    "Not a review phase"
                );
                if phase != Phase::PlanReady {
                    ensure!(
                        head.is_some() && head == self.head,
                        "Review must identify the tested head"
                    );
                    if approved && phase == Phase::Testing {
                        ensure!(
                            self.verified_head == self.head && self.verification_task.is_some(),
                            "Successful A2A verification required"
                        );
                    }
                    if phase == Phase::Submit {
                        ensure!(
                            self.pr_number.is_some(),
                            "Record the PR before reviewing it"
                        );
                    }
                }
                let d = Decision {
                    pr_number: (phase == Phase::Submit).then_some(self.pr_number).flatten(),
                    round,
                    actor: actor.clone(),
                    approved,
                    report: report.clone(),
                    revision,
                    head,
                };
                if phase == Phase::Submit && actor == "sentinel" {
                    next.pr_delivery = Some(d.clone());
                }
                match (phase, actor.as_str()) {
                    (Phase::PlanReady, _) => next.plan_decision = Some(d),
                    (Phase::Testing, "sentinel") => next.test_decision = Some(d),
                    (Phase::Testing, _) => next.test_human = Some(d),
                    (Phase::Submit, "sentinel") => next.pr_decision = Some(d),
                    (Phase::Submit, _) => next.pr_human = Some(d),
                    _ => unreachable!(),
                }
                if approved && phase == Phase::PlanReady {
                    // The verdict and permission to build commit atomically.
                    next.phase = Phase::Building;
                    next.clear_work();
                    next.feedback = None;
                }
                if approved
                    && phase == Phase::Testing
                    && next.test_decision.as_ref().is_some_and(|d| d.approved)
                    && next.human_testing_satisfied()
                {
                    // The verified testing verdict (and the human one when
                    // required) and permission to publish commit atomically,
                    // matching plan approval.
                    next.phase = Phase::Submit;
                    next.review_round += 1;
                    next.pr_delivery = None;
                    next.feedback = None;
                }
                if !approved {
                    // A human veto supersedes a queued SENTINEL approval.
                    if actor == "human" {
                        next.pr_delivery = None;
                    }
                    next.feedback = Some(report);
                    next.phase = if phase == Phase::PlanReady {
                        Phase::PlanRejected
                    } else {
                        Phase::Building
                    };
                    next.clear_work();
                }
            }
            Event::Verified { head, task } => {
                ensure!(
                    actor == "sentinel" && self.phase == Phase::Testing,
                    "Verification belongs to testing"
                );
                ensure!(
                    self.head.as_deref() == Some(&head) && !task.is_empty(),
                    "Verification must identify the tested head and task"
                );
                next.verified_head = Some(head);
                next.verification_task = Some(task);
            }
            Event::Pr { number } => {
                ensure!(
                    actor == "forge" && self.phase == Phase::Submit && number > 0,
                    "PR publication requires submit"
                );
                if self.pr_number != Some(number) {
                    next.pr_delivery = None;
                    next.pr_decision = None;
                    next.pr_human = None;
                    next.review_round += 1;
                }
                next.pr_number = Some(number);
            }
            Event::ReviewDelivered { round } => {
                ensure!(
                    actor == "sentinel"
                        && self.pr_delivery.as_ref().is_some_and(|d| d.round == round),
                    "No matching pending delivery"
                );
                next.pr_delivery = None;
            }
            Event::BeginMerge { head } => {
                ensure!(
                    actor == "vessel" && self.merge_ready(&head),
                    "Candidate is not ready to merge"
                );
                next.merge_pending = true;
            }
            Event::CancelMerge => {
                ensure!(actor == "vessel", "Only VESSEL reconciles a merge");
                next.merge_pending = false;
            }
            Event::ReconcileMerged { number, sha } => {
                // VESSEL records merges it sees; NEXUS records the ones a
                // person made on GitHub before VESSEL looked.
                ensure!(
                    matches!(actor.as_str(), "vessel" | "nexus") && number > 0 && !sha.is_empty(),
                    "External merge requires GitHub evidence"
                );
                next.phase = Phase::Done;
                next.pr_number = Some(number);
                next.merge_sha = Some(sha);
                next.merge_pending = false;
            }
            Event::Merged { number, head, sha } => {
                ensure!(
                    actor == "vessel"
                        && self.merge_ready(&head)
                        && self.pr_number == Some(number)
                        && !sha.is_empty(),
                    "Merge requires reviewed current head and merge evidence"
                );
                next.phase = Phase::Done;
                next.merge_sha = Some(sha);
                next.merge_pending = false;
            }
        }
        next.version += 1;
        next.history.push(TransitionRecord {
            version: next.version,
            actor: actor.clone(),
            from: self.phase,
            to: next.phase,
            ts,
            detail,
            event_kind: event_kind.into(),
            revision: next.revision,
            review_round: if event_kind == "decide" {
                event_review_round
            } else {
                next.review_round
            },
            head: artifact_head,
            pr_number: next.pr_number,
            reason,
        });
        next.role = actor;
        next.ts = ts;
        Ok(next)
    }
    pub fn deliverable_review(&self) -> Option<&Decision> {
        self.pr_delivery.as_ref().filter(|d| {
            d.pr_number.is_some()
                && d.pr_number == self.pr_number
                && d.round == self.review_round
                && d.revision == self.revision
                && if d.approved {
                    self.phase == Phase::Submit
                        && d.head == self.head
                        && self.pr_decision.as_ref() == Some(*d)
                        && self.pr_human.as_ref().is_some_and(|h| h.approved)
                } else {
                    self.phase == Phase::Building
                }
        })
    }
    pub fn merge_ready(&self, head: &str) -> bool {
        self.pr_delivery.is_none()
            && self.phase == Phase::Submit
            && self.head.as_deref() == Some(head)
            && self.pr_decision.as_ref().is_some_and(|d| d.approved)
            && self.pr_human.as_ref().is_some_and(|d| d.approved)
    }

    /// Shared staleness predicate for an accepted human decision/answer.
    ///
    /// Both Manager's handoff delivery worker and Nexus's `apply_human_decisions`
    /// acknowledgement path check whether a decision's recorded lifecycle
    /// context is still current before acting on it. Keeping that comparison in
    /// one place prevents the two sides from drifting, so a decision Nexus
    /// skips as stale is never simultaneously treated as current (and
    /// delivered) by Manager.
    ///
    /// `source_version` applies only to `lifecycle`-scoped decisions; for
    /// `controller_escalation` decisions the caller resolves current ticket
    /// escalation freshness itself and combines it with this predicate.
    pub fn decision_still_current(&self, decision: DecisionContext<'_>) -> bool {
        if self.phase == Phase::Done
            || self.phase.as_str() != decision.phase
            || self.revision != u64::try_from(decision.revision).unwrap_or(u64::MAX)
            || self.review_round != u64::try_from(decision.review_round).unwrap_or(u64::MAX)
            || self.head.as_deref() != decision.tested_head
            || self.pr_number != decision.pr_number.and_then(|n| u64::try_from(n).ok())
        {
            return false;
        }
        if decision.source == "lifecycle" {
            self.version == u64::try_from(decision.source_version).unwrap_or(u64::MAX)
        } else {
            true
        }
    }
}

#[cfg(test)]
#[path = "lifecycle_tests.rs"]
mod tests;
