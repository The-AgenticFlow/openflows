use super::*;
fn run(s: &mut Lifecycle, actor: &str, event: Event) {
    *s = s.apply(actor, event, 1).unwrap();
}
fn decide(s: &mut Lifecycle, actor: &str, phase: Phase, approved: bool) {
    run(
        s,
        actor,
        Event::Decide {
            round: s.review_round,
            phase,
            approved,
            report: "review evidence".into(),
            revision: s.revision,
            head: s.head.clone(),
        },
    );
}
#[test]
fn failed_verification_setup_returns_to_building_with_plan_and_feedback() {
    let mut state = building();
    let plan = state.plan.clone();
    let revision = state.revision;
    run(
        &mut state,
        "forge",
        Event::Move {
            phase: Phase::Testing,
            head: Some("candidate".into()),
        },
    );
    let report = "argv: [project-tool, test]; task: fixture; HEAD: candidate; exit: 127; EXECUTOR_SETUP: tool missing. Fix the workspace tool setup and retry.";
    let next = state
        .apply(
            "sentinel",
            Event::Decide {
                round: state.review_round,
                phase: Phase::Testing,
                approved: false,
                report: report.into(),
                revision,
                head: state.head.clone(),
            },
            1,
        )
        .unwrap();
    assert_eq!(next.phase, Phase::Building);
    assert_eq!(next.plan, plan);
    assert_eq!(next.revision, revision);
    assert!(next.plan_decision.as_ref().unwrap().approved);
    assert_eq!(next.feedback.as_deref(), Some(report));
    assert!(next.verified_head.is_none());
    let transition = next.history.last().unwrap();
    assert_eq!(transition.event_kind, "decide");
    assert_eq!(transition.head.as_deref(), Some("candidate"));
    assert_eq!(transition.reason.as_deref(), Some(report));
}

#[test]
fn external_blocker_keeps_the_question_in_state_and_history() {
    let state = building();
    let blocked = state
        .apply(
            "forge",
            Event::Block {
                reason: "Which credential can access the registry?".into(),
            },
            1,
        )
        .unwrap();
    assert_eq!(blocked.phase, Phase::Blocked);
    assert_eq!(
        blocked.feedback.as_deref(),
        Some("Which credential can access the registry?")
    );
    assert_eq!(blocked.history.last().unwrap().reason, blocked.feedback);
}

#[test]
fn blocker_rejects_unauthorized_actor_and_out_of_phase_sentinel() {
    let state = building();
    for actor in ["vessel", "human", "sentinel"] {
        assert!(state
            .apply(
                actor,
                Event::Block {
                    reason: "Need access".into()
                },
                1
            )
            .is_err());
    }
    assert_eq!(state.phase, Phase::Building);
    assert!(state.feedback.is_none());
}

#[test]
fn testing_verification_event_keeps_the_reviewed_round() {
    let mut state = building();
    run(
        &mut state,
        "forge",
        Event::Move {
            phase: Phase::Testing,
            head: Some("candidate".into()),
        },
    );
    run(
        &mut state,
        "sentinel",
        Event::Verified {
            head: "candidate".into(),
            task: "test-task".into(),
        },
    );
    let reviewed_round = state.review_round;
    decide(&mut state, "sentinel", Phase::Testing, true);
    assert_eq!(state.phase, Phase::Submit);
    assert_eq!(state.history.last().unwrap().review_round, reviewed_round);
    assert_eq!(state.test_decision.as_ref().unwrap().round, reviewed_round);
}

#[test]
fn sentinel_can_block_testing_but_cannot_move_to_building() {
    let state = Lifecycle {
        phase: Phase::Testing,
        head: Some("candidate".into()),
        review_round: 3,
        ..Lifecycle::default()
    };
    let blocked = state
        .apply(
            "sentinel",
            Event::Move {
                phase: Phase::Blocked,
                head: None,
            },
            1,
        )
        .unwrap();
    assert_eq!(blocked.phase, Phase::Blocked);
    assert_eq!(blocked.review_round, 3);
    assert!(state
        .apply(
            "sentinel",
            Event::Move {
                phase: Phase::Building,
                head: None
            },
            1
        )
        .is_err());
    assert!(blocked
        .apply(
            "sentinel",
            Event::Move {
                phase: Phase::Planning,
                head: None
            },
            1
        )
        .is_err());
}

#[test]
fn plan_approval_enters_building_in_the_same_transition() {
    let mut state = Lifecycle {
        phase: Phase::PlanReady,
        plan: "# Plan".into(),
        revision: 1,
        review_round: 1,
        ..Lifecycle::default()
    };
    decide(&mut state, "sentinel", Phase::PlanReady, true);
    assert_eq!(state.phase, Phase::Building);
    assert!(state.plan_decision.as_ref().unwrap().approved);
    assert_eq!(state.version, 1);
    let transition = state.history.last().unwrap();
    assert_eq!(transition.actor, "sentinel");
    assert_eq!(transition.from, Phase::PlanReady);
    assert_eq!(transition.to, Phase::Building);
    assert!(state
        .apply(
            "sentinel",
            Event::Decide {
                phase: Phase::PlanReady,
                round: 1,
                revision: 1,
                approved: true,
                report: "duplicate".into(),
                head: None,
            },
            2
        )
        .is_err());
}

#[test]
fn testing_approval_enters_submit_in_the_same_transition() {
    let mut state = building();
    run(
        &mut state,
        "forge",
        Event::Move {
            phase: Phase::Testing,
            head: Some("candidate".into()),
        },
    );
    run(
        &mut state,
        "sentinel",
        Event::Verified {
            head: "candidate".into(),
            task: "task-1".into(),
        },
    );

    decide(&mut state, "sentinel", Phase::Testing, true);

    assert_eq!(state.phase, Phase::Submit);
    assert!(state.test_decision.as_ref().unwrap().approved);
    assert_eq!(state.review_round, 3);
    assert_eq!(state.version, 6);
    let transition = state.history.last().unwrap();
    assert_eq!(transition.actor, "sentinel");
    assert_eq!(transition.from, Phase::Testing);
    assert_eq!(transition.to, Phase::Submit);
    assert!(state
        .apply(
            "sentinel",
            Event::Decide {
                phase: Phase::Testing,
                round: 2,
                revision: 1,
                approved: true,
                report: "duplicate".into(),
                head: Some("candidate".into()),
            },
            2
        )
        .is_err());
}

#[test]
fn human_testing_approval_cannot_replace_sentinel_testing_approval() {
    let mut state = building();
    run(
        &mut state,
        "forge",
        Event::Move {
            phase: Phase::Testing,
            head: Some("candidate".into()),
        },
    );
    run(
        &mut state,
        "sentinel",
        Event::Verified {
            head: "candidate".into(),
            task: "task-1".into(),
        },
    );

    decide(&mut state, "human", Phase::Testing, true);

    assert_eq!(state.phase, Phase::Testing);
    assert!(state.test_decision.is_none());
    assert!(state.test_human.as_ref().unwrap().approved);
}

#[test]
fn plan_approval_cannot_override_a_later_blocker() {
    let state = Lifecycle {
        phase: Phase::PlanReady,
        revision: 1,
        review_round: 1,
        plan: "# Plan".into(),
        ..Default::default()
    };
    let blocked = state
        .apply(
            "forge",
            Event::Move {
                phase: Phase::Blocked,
                head: None,
            },
            1,
        )
        .unwrap();
    assert!(blocked
        .apply(
            "sentinel",
            Event::Decide {
                phase: Phase::PlanReady,
                revision: 1,
                round: 1,
                approved: true,
                report: "late review".into(),
                head: None,
            },
            2
        )
        .is_err());
    assert_eq!(blocked.phase, Phase::Blocked);
    assert!(blocked.plan_decision.is_none());
}

fn building() -> Lifecycle {
    let mut s = Lifecycle::default();
    run(
        &mut s,
        "forge",
        Event::Plan {
            content: "# Plan".into(),
        },
    );
    run(
        &mut s,
        "forge",
        Event::Move {
            phase: Phase::PlanReady,
            head: None,
        },
    );
    decide(&mut s, "sentinel", Phase::PlanReady, true);
    run(
        &mut s,
        "forge",
        Event::Move {
            phase: Phase::Building,
            head: None,
        },
    );
    s
}
#[test]
fn full_flow_requires_a2a_sentinel_testing_and_human_pr_review() {
    let mut s = building();
    assert!(s
        .apply(
            "forge",
            Event::Move {
                phase: Phase::Submit,
                head: None
            },
            1
        )
        .is_err());
    run(
        &mut s,
        "forge",
        Event::Move {
            phase: Phase::Testing,
            head: Some("abc".into()),
        },
    );
    assert!(s
        .apply(
            "sentinel",
            Event::Decide {
                round: s.review_round,
                phase: Phase::Testing,
                approved: true,
                report: "ok".into(),
                revision: s.revision,
                head: s.head.clone()
            },
            1
        )
        .is_err());
    run(
        &mut s,
        "sentinel",
        Event::Verified {
            head: "abc".into(),
            task: "task-1".into(),
        },
    );
    assert!(
        s.apply(
            "forge",
            Event::Move {
                phase: Phase::Submit,
                head: None,
            },
            1
        )
        .is_err(),
        "A2A success without SENTINEL approval is insufficient"
    );
    for mismatch in ["revision", "round", "head", "task"] {
        let mut stale = s.clone();
        let mut event = Event::Decide {
            round: stale.review_round,
            phase: Phase::Testing,
            approved: true,
            report: "ok".into(),
            revision: stale.revision,
            head: stale.head.clone(),
        };
        match mismatch {
            "revision" => {
                if let Event::Decide { revision, .. } = &mut event {
                    *revision += 1;
                }
            }
            "round" => {
                if let Event::Decide { round, .. } = &mut event {
                    *round += 1;
                }
            }
            "head" => stale.verified_head = Some("different-head".into()),
            "task" => stale.verification_task = None,
            _ => unreachable!(),
        }
        assert!(
            stale.apply("sentinel", event, 1).is_err(),
            "must reject missing or stale {mismatch} evidence"
        );
    }
    decide(&mut s, "sentinel", Phase::Testing, true);
    assert_eq!(s.phase, Phase::Submit);
    assert!(
        s.test_human.is_none(),
        "human testing review is off by default"
    );
    run(&mut s, "forge", Event::Pr { number: 42 });
    decide(&mut s, "sentinel", Phase::Submit, true);
    assert!(!s.merge_ready("abc"));
    decide(&mut s, "human", Phase::Submit, true);
    let round = s.review_round;
    run(&mut s, "sentinel", Event::ReviewDelivered { round });
    assert!(s.merge_ready("abc"));
    assert!(!s.merge_ready("changed"));
    run(
        &mut s,
        "vessel",
        Event::Merged {
            number: 42,
            head: "abc".into(),
            sha: "merge".into(),
        },
    );
    assert_eq!(s.phase, Phase::Done);
    assert!(s
        .apply(
            "forge",
            Event::Move {
                phase: Phase::Planning,
                head: None
            },
            1
        )
        .is_err());
}
#[test]
fn rejected_plan_requires_revision_and_new_review() {
    let mut s = Lifecycle::default();
    run(
        &mut s,
        "forge",
        Event::Plan {
            content: "plan".into(),
        },
    );
    run(
        &mut s,
        "forge",
        Event::Move {
            phase: Phase::PlanReady,
            head: None,
        },
    );
    decide(&mut s, "sentinel", Phase::PlanReady, false);
    assert_eq!(s.phase, Phase::PlanRejected);
    assert_eq!(s.feedback.as_deref(), Some("review evidence"));
    assert!(s
        .apply(
            "forge",
            Event::Move {
                phase: Phase::Building,
                head: None
            },
            1
        )
        .is_err());
    run(
        &mut s,
        "forge",
        Event::Move {
            phase: Phase::Planning,
            head: None,
        },
    );
    run(
        &mut s,
        "forge",
        Event::Plan {
            content: "revised".into(),
        },
    );
    run(
        &mut s,
        "forge",
        Event::Move {
            phase: Phase::PlanReady,
            head: None,
        },
    );
    assert!(s
        .apply(
            "sentinel",
            Event::Decide {
                round: s.review_round,
                phase: Phase::PlanReady,
                approved: true,
                report: "old".into(),
                revision: 1,
                head: None
            },
            1
        )
        .is_err());
}
#[test]
fn blocked_cannot_bypass_planning_and_plan_is_frozen_during_review() {
    let mut s = Lifecycle::default();
    run(
        &mut s,
        "forge",
        Event::Move {
            phase: Phase::Blocked,
            head: None,
        },
    );
    assert!(s
        .apply(
            "forge",
            Event::Move {
                phase: Phase::Building,
                head: None
            },
            1
        )
        .is_err());
    run(
        &mut s,
        "forge",
        Event::Move {
            phase: Phase::Planning,
            head: None,
        },
    );
    run(
        &mut s,
        "forge",
        Event::Plan {
            content: "plan".into(),
        },
    );
    run(
        &mut s,
        "forge",
        Event::Move {
            phase: Phase::PlanReady,
            head: None,
        },
    );
    assert!(s
        .apply(
            "forge",
            Event::Plan {
                content: "changed".into()
            },
            1
        )
        .is_err());
    assert!(s
        .apply(
            "forge",
            Event::Decide {
                round: s.review_round,
                phase: Phase::PlanReady,
                approved: true,
                report: "self".into(),
                revision: s.revision,
                head: None
            },
            1
        )
        .is_err());
}
#[test]
fn testing_rejection_invalidates_head_evidence() {
    let mut s = building();
    run(
        &mut s,
        "forge",
        Event::Move {
            phase: Phase::Testing,
            head: Some("abc".into()),
        },
    );
    run(
        &mut s,
        "sentinel",
        Event::Verified {
            head: "abc".into(),
            task: "task".into(),
        },
    );
    decide(&mut s, "sentinel", Phase::Testing, false);
    assert_eq!(s.phase, Phase::Building);
    assert!(s.verified_head.is_none());
}
#[test]
fn previous_round_cannot_approve_retested_same_head() {
    let mut s = building();
    run(
        &mut s,
        "forge",
        Event::Move {
            phase: Phase::Testing,
            head: Some("abc".into()),
        },
    );
    let stale = s.review_round;
    decide(&mut s, "human", Phase::Testing, false);
    run(
        &mut s,
        "forge",
        Event::Move {
            phase: Phase::Testing,
            head: Some("abc".into()),
        },
    );
    run(
        &mut s,
        "sentinel",
        Event::Verified {
            head: "abc".into(),
            task: "new-task".into(),
        },
    );
    assert!(s
        .apply(
            "human",
            Event::Decide {
                round: stale,
                phase: Phase::Testing,
                approved: true,
                report: "late".into(),
                revision: s.revision,
                head: s.head.clone()
            },
            1
        )
        .is_err());
    assert!(s.history.iter().any(|e| e.detail.contains("reject")));
}
#[test]
fn merge_reservation_blocks_rejection_until_confirmed() {
    let mut s = building();
    run(
        &mut s,
        "forge",
        Event::Move {
            phase: Phase::Testing,
            head: Some("abc".into()),
        },
    );
    run(
        &mut s,
        "sentinel",
        Event::Verified {
            head: "abc".into(),
            task: "task".into(),
        },
    );
    decide(&mut s, "sentinel", Phase::Testing, true);
    run(&mut s, "forge", Event::Pr { number: 1 });
    decide(&mut s, "sentinel", Phase::Submit, true);
    decide(&mut s, "human", Phase::Submit, true);
    assert!(!s.merge_ready("abc"), "GitHub delivery is still pending");
    let round = s.review_round;
    run(&mut s, "sentinel", Event::ReviewDelivered { round });
    run(&mut s, "vessel", Event::BeginMerge { head: "abc".into() });
    assert!(s
        .apply(
            "human",
            Event::Decide {
                round,
                phase: Phase::Submit,
                approved: false,
                report: "late rejection".into(),
                revision: s.revision,
                head: s.head.clone()
            },
            1
        )
        .is_err());
    assert!(s
        .apply(
            "forge",
            Event::Move {
                phase: Phase::Building,
                head: None
            },
            1
        )
        .is_err());
}
fn submitted() -> Lifecycle {
    let mut s = building();
    run(
        &mut s,
        "forge",
        Event::Move {
            phase: Phase::Testing,
            head: Some("abc".into()),
        },
    );
    run(
        &mut s,
        "sentinel",
        Event::Verified {
            head: "abc".into(),
            task: "test-1".into(),
        },
    );
    decide(&mut s, "sentinel", Phase::Testing, true);
    run(&mut s, "forge", Event::Pr { number: 42 });
    s
}

#[test]
fn human_rejection_cancels_undelivered_approval() {
    let mut s = submitted();
    decide(&mut s, "sentinel", Phase::Submit, true);
    assert!(s.pr_delivery.is_some());
    decide(&mut s, "human", Phase::Submit, false);
    assert_eq!(s.phase, Phase::Building);
    assert!(
        s.pr_delivery.is_none(),
        "Rejected candidate must not receive pending approval"
    );
}

#[test]
fn replacing_pr_cancels_old_delivery() {
    let mut s = submitted();
    decide(&mut s, "sentinel", Phase::Submit, true);
    let old_round = s.review_round;
    run(&mut s, "forge", Event::Pr { number: 43 });
    assert!(
        s.pr_delivery.is_none(),
        "Never deliver the old review to a replacement PR"
    );
    assert!(s
        .apply("sentinel", Event::ReviewDelivered { round: old_round }, 1)
        .is_err());
}

#[test]
fn failed_rejection_delivery_does_not_block_retesting() {
    let mut s = submitted();
    decide(&mut s, "sentinel", Phase::Submit, false);
    assert!(s.pr_delivery.is_some());
    run(
        &mut s,
        "forge",
        Event::Move {
            phase: Phase::Testing,
            head: Some("fixed".into()),
        },
    );
    assert_eq!(s.phase, Phase::Testing);
    assert!(
        s.pr_delivery.is_none(),
        "New review round supersedes obsolete delivery"
    );
    assert!(s.history.iter().any(|h| h.detail.contains("reject")));
}

#[test]
fn cleared_review_delivery_still_requires_human_approval_to_merge() {
    let mut s = submitted();
    decide(&mut s, "sentinel", Phase::Submit, true);
    let round = s.review_round;
    run(&mut s, "sentinel", Event::ReviewDelivered { round });
    assert!(s.pr_delivery.is_none());
    assert!(s.pr_human.is_none());
    assert!(!s.merge_ready("abc"));
    let begin = Event::BeginMerge { head: "abc".into() };
    let merged = Event::Merged {
        number: 42,
        head: "abc".into(),
        sha: "merge".into(),
    };
    assert!(s.apply("vessel", begin.clone(), 1).is_err());
    assert!(s.apply("vessel", merged.clone(), 1).is_err());

    decide(&mut s, "human", Phase::Submit, true);
    assert!(s.merge_ready("abc"));
    run(&mut s, "vessel", begin);
    run(&mut s, "vessel", merged);
    assert_eq!(s.phase, Phase::Done);
}

#[test]
fn approval_delivery_waits_for_human_and_keeps_original_pr() {
    let mut s = submitted();
    decide(&mut s, "sentinel", Phase::Submit, true);
    assert_eq!(s.pr_delivery.as_ref().unwrap().pr_number, Some(42));
    assert!(s.deliverable_review().is_none());
    decide(&mut s, "human", Phase::Submit, true);
    assert!(s.deliverable_review().is_some());
    // A detached or old serialized delivery is never paired with the
    // current lifecycle PR number, even if a caller missed invalidation.
    s.pr_number = Some(43);
    assert!(s.deliverable_review().is_none());
}

#[test]
fn unbound_legacy_delivery_cannot_authorize_merge() {
    let mut s = submitted();
    decide(&mut s, "sentinel", Phase::Submit, true);
    decide(&mut s, "human", Phase::Submit, true);
    let mut value = serde_json::to_value(&s).unwrap();
    value["pr_delivery"]
        .as_object_mut()
        .unwrap()
        .remove("pr_number");
    let migrated = Lifecycle::decode(Some(value)).unwrap();
    assert!(migrated.pr_delivery.is_none());
    assert!(!migrated.merge_ready("abc"));
    assert!(migrated.pr_decision.is_none());
}

fn testing_with_verification(require_human: bool) -> Lifecycle {
    let mut s = building();
    s.require_human_testing = require_human;
    run(
        &mut s,
        "forge",
        Event::Move {
            phase: Phase::Testing,
            head: Some("candidate".into()),
        },
    );
    run(
        &mut s,
        "sentinel",
        Event::Verified {
            head: "candidate".into(),
            task: "task-1".into(),
        },
    );
    s
}

#[test]
fn required_human_testing_gate_holds_sentinel_approval_until_a_human_approves() {
    let mut s = testing_with_verification(true);
    decide(&mut s, "sentinel", Phase::Testing, true);
    assert_eq!(
        s.phase,
        Phase::Testing,
        "SENTINEL alone must not reach submit"
    );
    assert!(s.test_decision.as_ref().is_some_and(|d| d.approved));
    assert!(s
        .apply(
            "forge",
            Event::Move {
                phase: Phase::Submit,
                head: None
            },
            1
        )
        .is_err());

    decide(&mut s, "human", Phase::Testing, true);
    assert_eq!(s.phase, Phase::Submit);
}

#[test]
fn required_human_testing_gate_accepts_human_before_sentinel() {
    let mut s = testing_with_verification(true);
    decide(&mut s, "human", Phase::Testing, true);
    assert_eq!(s.phase, Phase::Testing);
    decide(&mut s, "sentinel", Phase::Testing, true);
    assert_eq!(s.phase, Phase::Submit);
}

#[test]
fn required_human_testing_gate_rejection_returns_to_building() {
    let mut s = testing_with_verification(true);
    decide(&mut s, "sentinel", Phase::Testing, true);
    decide(&mut s, "human", Phase::Testing, false);
    assert_eq!(s.phase, Phase::Building);
    assert!(s.test_decision.is_none() && s.test_human.is_none());
}

#[test]
fn optional_human_testing_gate_does_not_block_sentinel_approval() {
    let mut s = testing_with_verification(false);
    decide(&mut s, "sentinel", Phase::Testing, true);
    assert_eq!(s.phase, Phase::Submit);
}
