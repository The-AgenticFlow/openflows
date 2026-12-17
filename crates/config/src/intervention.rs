//! Version 1 of the human-intervention notification decision contract.
//! This module classifies durable facts; it never advances a lifecycle gate.
use anyhow::{ensure, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

pub const POLICY_VERSION: u16 = 1;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Mode {
    Autopilot,
    HandsOn,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EventType {
    PlanningStarted,
    PlanReady,
    PlanReviewApproved,
    PlanReviewRejected,
    BuildingStarted,
    TestingStarted,
    TestingVerified,
    TestingRejected,
    HumanTestingDecisionRequired,
    PrOpened,
    PrReviewApproved,
    PrReviewRejected,
    HumanSubmitDecisionRequired,
    CiPending,
    CiFailed,
    MergeConflict,
    BlockedExternal,
    RecoveryStarted,
    RecoveryExhausted,
    ChatRequiresAction,
    ChatError,
    DeliveryFailed,
    Done,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Severity {
    Info,
    Warning,
    Critical,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActionKind {
    None,
    TestingApproval,
    SubmitApproval,
    ResolveBlocker,
    ResumeChat,
    RepairDelivery,
    RecoverWorker,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DecisionType {
    None,
    Informational,
    ActionRequest,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Outcome {
    pub decision: DecisionType,
    /// Whether the underlying durable fact holds progress, independent of email.
    pub pauses: bool,
}

/// Fields are copied from a committed lifecycle or controller fact, not inferred
/// from an email attempt. `lifecycle_version` is `Lifecycle::version`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InterventionEvent {
    pub event_type: EventType,
    pub tenant_id: String,
    pub ticket_id: String,
    pub responsible_agent: String,
    pub chat_id: Option<String>,
    pub actor: String,
    pub phase: crate::lifecycle::Phase,
    pub lifecycle_version: u64,
    pub revision: u64,
    pub review_round: u64,
    pub tested_head: Option<String>,
    pub pr_number: Option<u64>,
    pub severity: Severity,
    pub action_kind: ActionKind,
}

impl InterventionEvent {
    fn expected_action_kind(&self) -> ActionKind {
        match self.event_type {
            EventType::HumanTestingDecisionRequired => ActionKind::TestingApproval,
            EventType::HumanSubmitDecisionRequired => ActionKind::SubmitApproval,
            EventType::BlockedExternal => ActionKind::ResolveBlocker,
            EventType::RecoveryExhausted => ActionKind::RecoverWorker,
            EventType::ChatRequiresAction => ActionKind::ResumeChat,
            EventType::DeliveryFailed => ActionKind::RepairDelivery,
            EventType::CiFailed | EventType::MergeConflict
                if self.severity == Severity::Critical =>
            {
                ActionKind::ResolveBlocker
            }
            _ => ActionKind::None,
        }
    }

    fn validate(&self) -> Result<()> {
        ensure!(
            self.action_kind == self.expected_action_kind(),
            "action kind does not match event and severity"
        );
        Ok(())
    }

    /// Canonical JSON tuple is length-delimited by JSON encoding before hashing.
    /// Chat, actor, severity, and message prose do not affect identity.
    pub fn deduplication_key(&self, policy_version: u16) -> Result<String> {
        self.validate()?;
        ensure!(
            policy_version == POLICY_VERSION,
            "unsupported intervention policy version"
        );
        ensure!(
            !self.tenant_id.is_empty() && !self.ticket_id.is_empty(),
            "event needs tenant and ticket"
        );
        let bytes = serde_json::to_vec(&(
            policy_version,
            &self.tenant_id,
            &self.ticket_id,
            self.event_type,
            self.phase,
            self.lifecycle_version,
            self.revision,
            self.review_round,
            &self.tested_head,
            self.pr_number,
            self.action_kind,
        ))?;
        Ok(format!("intervention:v1:{:x}", Sha256::digest(bytes)))
    }

    pub fn outcome(&self, mode: Mode, policy_version: u16) -> Result<Outcome> {
        self.validate()?;
        ensure!(
            policy_version == POLICY_VERSION,
            "unsupported intervention policy version"
        );
        use EventType::*;
        let required_action = matches!(
            self.event_type,
            HumanTestingDecisionRequired
                | HumanSubmitDecisionRequired
                | BlockedExternal
                | RecoveryExhausted
                | ChatRequiresAction
                | DeliveryFailed
        );
        let meaningful_failure = matches!(self.event_type, CiFailed | MergeConflict)
            && self.severity == Severity::Critical;
        let decision = if required_action || meaningful_failure {
            DecisionType::ActionRequest
        } else if self.event_type == Done
            || (mode == Mode::HandsOn
                && matches!(
                    self.event_type,
                    PlanningStarted
                        | PlanReady
                        | PlanReviewApproved
                        | PlanReviewRejected
                        | BuildingStarted
                        | TestingStarted
                        | TestingVerified
                        | TestingRejected
                        | PrOpened
                        | PrReviewApproved
                        | PrReviewRejected
                        | RecoveryStarted
                        | CiFailed
                        | MergeConflict
                        | ChatError
                ))
        {
            DecisionType::Informational
        } else {
            DecisionType::None
        };
        Ok(Outcome {
            decision,
            pauses: (required_action && self.event_type != DeliveryFailed) || meaningful_failure,
        })
    }
}

/// A run keeps its pinned policy. An operator must explicitly migrate and
/// revalidate pending actions before a different policy version takes effect.
pub fn check_pinned_policy(
    pinned_version: u16,
    pinned_mode: Mode,
    requested_version: u16,
    requested_mode: Mode,
) -> Result<()> {
    ensure!(
        pinned_version == POLICY_VERSION
            && requested_version == pinned_version
            && requested_mode == pinned_mode,
        "policy changed during run; explicit migration and gate revalidation required"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn event(event_type: EventType) -> InterventionEvent {
        let mut event = InterventionEvent {
            event_type,
            tenant_id: "tenant".into(),
            ticket_id: "ticket".into(),
            responsible_agent: "nexus".into(),
            chat_id: None,
            actor: "nexus".into(),
            phase: crate::lifecycle::Phase::Testing,
            lifecycle_version: 12,
            revision: 2,
            review_round: 3,
            tested_head: Some("abc".into()),
            pr_number: Some(42),
            severity: Severity::Info,
            action_kind: ActionKind::None,
        };
        event.action_kind = event.expected_action_kind();
        event
    }

    #[test]
    fn stable_key_uses_authoritative_state_and_policy() {
        let a = event(EventType::TestingStarted);
        let mut b = a.clone();
        b.actor = "sentinel".into();
        b.chat_id = Some("another-chat".into());
        assert_eq!(
            a.deduplication_key(1).unwrap(),
            b.deduplication_key(1).unwrap()
        );
        b.review_round += 1;
        assert_ne!(
            a.deduplication_key(1).unwrap(),
            b.deduplication_key(1).unwrap()
        );
        assert!(a.deduplication_key(2).is_err());
    }

    #[test]
    fn modes_change_messages_but_not_required_pauses() {
        for kind in [
            EventType::HumanTestingDecisionRequired,
            EventType::HumanSubmitDecisionRequired,
            EventType::BlockedExternal,
            EventType::RecoveryExhausted,
            EventType::ChatRequiresAction,
        ] {
            for mode in [Mode::Autopilot, Mode::HandsOn] {
                let result = event(kind).outcome(mode, 1).unwrap();
                assert_eq!(result.decision, DecisionType::ActionRequest);
                assert!(result.pauses);
            }
        }
        for mode in [Mode::Autopilot, Mode::HandsOn] {
            let delivery = event(EventType::DeliveryFailed).outcome(mode, 1).unwrap();
            assert_eq!(delivery.decision, DecisionType::ActionRequest);
            assert!(!delivery.pauses);
        }
        assert_eq!(
            event(EventType::TestingStarted)
                .outcome(Mode::Autopilot, 1)
                .unwrap()
                .decision,
            DecisionType::None
        );
        assert_eq!(
            event(EventType::TestingStarted)
                .outcome(Mode::HandsOn, 1)
                .unwrap()
                .decision,
            DecisionType::Informational
        );
        for mode in [Mode::Autopilot, Mode::HandsOn] {
            assert_eq!(
                event(EventType::Done).outcome(mode, 1).unwrap().decision,
                DecisionType::Informational
            );
        }
    }

    #[test]
    fn failure_threshold_and_mid_run_version_change_are_conservative() {
        let mut failure = event(EventType::CiFailed);
        assert_eq!(
            failure.outcome(Mode::Autopilot, 1).unwrap().decision,
            DecisionType::None
        );
        failure.severity = Severity::Critical;
        assert!(failure.outcome(Mode::Autopilot, 1).is_err());
        failure.action_kind = ActionKind::ResolveBlocker;
        assert_eq!(
            failure.outcome(Mode::Autopilot, 1).unwrap().decision,
            DecisionType::ActionRequest
        );
        assert!(check_pinned_policy(1, Mode::Autopilot, 1, Mode::Autopilot).is_ok());
        assert!(check_pinned_policy(1, Mode::Autopilot, 2, Mode::Autopilot).is_err());
        assert!(check_pinned_policy(1, Mode::Autopilot, 1, Mode::HandsOn).is_err());
        assert!(check_pinned_policy(0, Mode::Autopilot, 1, Mode::Autopilot).is_err());
    }
}
