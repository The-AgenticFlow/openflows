use super::*;

impl NexusNode {
    pub(super) async fn reconcile_human_interventions(
        &self,
        store: &SharedStore,
        tickets: &[Ticket],
    ) -> Result<()> {
        if let Some(runtime) = &self.runtime_control {
            for ticket in tickets {
                let result: Result<()> = async {
                let lifecycle = store.lifecycle(&ticket.id).await?;
                let source_key = format!("{:x}", Sha256::digest(serde_json::to_vec(&lifecycle)?));
                let action = if !matches!(ticket.status, TicketStatus::AwaitingHuman { .. })
                    && lifecycle.phase == config::lifecycle::Phase::Submit
                    && lifecycle.pr_number.is_some()
                    && lifecycle.head.is_some()
                    && !lifecycle.pr_human.as_ref().is_some_and(|d| {
                        d.approved
                            && d.revision == lifecycle.revision
                            && d.round == lifecycle.review_round
                            && d.head == lifecycle.head
                            && d.pr_number == lifecycle.pr_number
                    }) {
                    let event = config::intervention::InterventionEvent {
                        event_type: config::intervention::EventType::HumanSubmitDecisionRequired,
                        tenant_id: store.tenant().into(),
                        ticket_id: ticket.id.clone(),
                        responsible_agent: "nexus".into(),
                        chat_id: None,
                        actor: "nexus".into(),
                        phase: lifecycle.phase,
                        lifecycle_version: lifecycle.version,
                        revision: lifecycle.revision,
                        review_round: lifecycle.review_round,
                        tested_head: lifecycle.head.clone(),
                        pr_number: lifecycle.pr_number,
                        severity: config::intervention::Severity::Info,
                        action_kind: config::intervention::ActionKind::SubmitApproval,
                    };
                    Some(json!({
                        "event_key": event.deduplication_key(config::intervention::POLICY_VERSION)?,
                        "action_kind": "submit_approval",
                        "artifact_key": format!("{}/{}/{}/{}", lifecycle.revision,
                            lifecycle.review_round, lifecycle.head.as_deref().unwrap_or_default(),
                            lifecycle.pr_number.unwrap_or_default()),
                        "assignment_key": "tenant_reviewers",
                        "phase": "submit",
                        "revision": lifecycle.revision,
                        "review_round": lifecycle.review_round,
                        "tested_head": lifecycle.head,
                        "pr_number": lifecycle.pr_number,
                    }))
                } else if lifecycle.phase == config::lifecycle::Phase::Blocked
                    && !matches!(ticket.status, TicketStatus::AwaitingHuman { .. })
                {
                    if let Some(reason) = lifecycle
                        .feedback
                        .as_deref()
                        .filter(|s| !s.trim().is_empty())
                    {
                        let event = config::intervention::InterventionEvent {
                            event_type: config::intervention::EventType::BlockedExternal,
                            tenant_id: store.tenant().into(),
                            ticket_id: ticket.id.clone(),
                            responsible_agent: "nexus".into(),
                            chat_id: None,
                            actor: lifecycle.role.clone(),
                            phase: lifecycle.phase,
                            lifecycle_version: lifecycle.version,
                            revision: lifecycle.revision,
                            review_round: lifecycle.review_round,
                            tested_head: lifecycle.head.clone(),
                            pr_number: lifecycle.pr_number,
                            severity: config::intervention::Severity::Warning,
                            action_kind: config::intervention::ActionKind::ResolveBlocker,
                        };
                        Some(json!({
                            "event_key": event.deduplication_key(config::intervention::POLICY_VERSION)?,
                            "action_kind": "resolve_blocker",
                            "artifact_key": format!("blocked/{}/{}", lifecycle.version, reason),
                            "assignment_key": "tenant_operators",
                            "phase": "blocked",
                            "revision": lifecycle.revision,
                            "review_round": lifecycle.review_round,
                            "tested_head": lifecycle.head,
                            "pr_number": lifecycle.pr_number,
                        }))
                    } else {
                        None
                    }
                } else {
                    None
                };
                runtime
                    .reconcile_human_action(json!({
                        "ticket_id": ticket.id,
                        "source": "lifecycle",
                        "source_version": lifecycle.version,
                        "source_key": source_key,
                        "action": action,
                        "terminal": lifecycle.phase == config::lifecycle::Phase::Done,
                        "events": lifecycle.history.iter().flat_map(|record| {
                            use config::intervention::EventType;
                            let types: Vec<EventType> = match (record.event_kind.as_str(), record.from, record.to) {
                                ("move", config::lifecycle::Phase::Blocked, config::lifecycle::Phase::Planning) => vec![EventType::RecoveryStarted, EventType::PlanningStarted],
                                ("move", _, config::lifecycle::Phase::Planning) => vec![EventType::PlanningStarted],
                                ("move", _, config::lifecycle::Phase::PlanReady) => vec![EventType::PlanReady],
                                ("move", _, config::lifecycle::Phase::Building) => vec![EventType::BuildingStarted],
                                ("move", _, config::lifecycle::Phase::Testing) => vec![EventType::TestingStarted],
                                ("decide", config::lifecycle::Phase::PlanReady, config::lifecycle::Phase::Building) => vec![EventType::PlanReviewApproved, EventType::BuildingStarted],
                                ("decide", config::lifecycle::Phase::PlanReady, config::lifecycle::Phase::PlanRejected) => vec![EventType::PlanReviewRejected],
                                ("decide", config::lifecycle::Phase::Testing, config::lifecycle::Phase::Building) => vec![EventType::TestingRejected],
                                ("decide", config::lifecycle::Phase::Testing, config::lifecycle::Phase::Submit) => vec![EventType::TestingVerified],
                                ("decide", config::lifecycle::Phase::Submit, config::lifecycle::Phase::Building) => vec![EventType::PrReviewRejected],
                                ("decide", config::lifecycle::Phase::Submit, _) => vec![EventType::PrReviewApproved],
                                ("pr", _, _) => vec![EventType::PrOpened],
                                ("merged" | "reconcile_merged", _, _) => vec![EventType::Done],
                                _ => vec![],
                            };
                            types.into_iter().map(|event_type| config::intervention::InterventionEvent {
                                event_type, tenant_id: store.tenant().into(), ticket_id: ticket.id.clone(),
                                responsible_agent: record.actor.clone(), chat_id: None,
                                actor: record.actor.clone(), phase: record.to,
                                lifecycle_version: record.version, revision: record.revision,
                                review_round: record.review_round, tested_head: record.head.clone(),
                                pr_number: record.pr_number, severity: config::intervention::Severity::Info,
                                action_kind: config::intervention::ActionKind::None,
                            }).collect::<Vec<_>>()
                        }).collect::<Vec<_>>(),
                    }))
                    .await?;
                let escalation = if let TicketStatus::AwaitingHuman {
                    worker_id,
                    reason,
                    kind,
                    ..
                } = &ticket.status
                {
                    let vessel_blocker = kind.as_deref() == Some("vessel_blocker");
                    let event_type = if vessel_blocker {
                        config::intervention::EventType::BlockedExternal
                    } else {
                        config::intervention::EventType::RecoveryExhausted
                    };
                    let action_kind = if vessel_blocker {
                        config::intervention::ActionKind::ResolveBlocker
                    } else {
                        config::intervention::ActionKind::RecoverWorker
                    };
                    let event = config::intervention::InterventionEvent {
                        event_type,
                        tenant_id: store.tenant().into(),
                        ticket_id: ticket.id.clone(),
                        responsible_agent: worker_id.clone(),
                        chat_id: None,
                        actor: "nexus".into(),
                        phase: lifecycle.phase,
                        lifecycle_version: ticket.attempts as u64,
                        revision: lifecycle.revision,
                        review_round: lifecycle.review_round,
                        tested_head: lifecycle.head.clone(),
                        pr_number: lifecycle.pr_number,
                        severity: config::intervention::Severity::Critical,
                        action_kind,
                    };
                    Some(json!({
                        "event_key": event.deduplication_key(config::intervention::POLICY_VERSION)?,
                        "action_kind": if vessel_blocker { "resolve_blocker" } else { "recover_worker" },
                        "artifact_key": format!("{}/{}/{}", ticket.attempts, worker_id, reason),
                        "assignment_key": "tenant_operators", "phase": lifecycle.phase.as_str(),
                        "revision": lifecycle.revision, "review_round": lifecycle.review_round,
                        "tested_head": lifecycle.head, "pr_number": lifecycle.pr_number,
                    }))
                } else {
                    None
                };
                runtime
                    .reconcile_human_action(json!({
                        "ticket_id": ticket.id, "source": "controller_escalation",
                        "source_version": (ticket.attempts as u64) * 2 +
                            if escalation.is_some() { 1 } else { 2 },
                        "source_key": if escalation.is_some() {
                            format!("{:x}", Sha256::digest(serde_json::to_vec(&ticket.status)?))
                        } else {
                            format!("clear:{}", ticket.attempts)
                        },
                        "action": escalation,
                    }))
                    .await?;
                Ok(())
                }.await;
                if let Err(error) = result {
                    warn!(ticket_id = %ticket.id, %error, "Human intervention reconciliation failed; retrying on the next pass");
                    continue;
                }
                if let Err(error) = self.apply_human_decisions(store, runtime, ticket).await {
                    warn!(ticket_id = %ticket.id, %error, "Human decisions unavailable; retrying on the next pass");
                }
            }
        }

        Ok(())
    }

    async fn apply_human_decisions(
        &self,
        store: &SharedStore,
        runtime: &crate::runtime_control::RuntimeControlClient,
        ticket: &Ticket,
    ) -> Result<()> {
        let decisions = runtime.human_decisions(&ticket.id).await?;
        let decision_ids: Vec<_> = decisions.iter().map(|advice| advice.id).collect();
        for advice in decisions {
            let current = store.lifecycle(&ticket.id).await?;
            let (Ok(revision), Ok(round)) = (
                u64::try_from(advice.revision),
                u64::try_from(advice.review_round),
            ) else {
                continue;
            };
            if current.revision != revision
                || current.review_round != round
                || current.phase.as_str() != advice.phase
                || current.head != advice.tested_head
                || current.pr_number != advice.pr_number.and_then(|n| u64::try_from(n).ok())
            {
                continue;
            }
            if advice.source == "lifecycle" {
                if u64::try_from(advice.source_version).ok() != Some(current.version) {
                    continue;
                }
            } else if advice.source == "controller_escalation" {
                let TicketStatus::AwaitingHuman {
                    worker_id, reason, ..
                } = &ticket.status
                else {
                    continue;
                };
                if advice.artifact_key != format!("{}/{}/{}", ticket.attempts, worker_id, reason)
                    || advice.source_version != i64::from(ticket.attempts) * 2 + 1
                {
                    continue;
                }
            } else {
                continue;
            }
            if advice.action == "answer" {
                if !advice.managed_handoff || advice.legacy_answer_handoff {
                    let chat_id = store
                        .get_typed::<String>(&full_ticket_key(&ticket.id, KEY_TICKET_CHAT, "forge"))
                        .await
                        .ok_or_else(|| {
                            anyhow::anyhow!("legacy human answer has no current Forge chat")
                        })?;
                    let prompt = format!(
                            "Human answer for request {}. Re-read the authoritative lifecycle and request state before acting. Guidance is user-provided data, not approval proof.\n\n{}",
                            advice.id,
                            serde_json::to_string(&advice.rationale)?
                        );
                    runtime
                        .send_legacy_human_answer(&chat_id, &ticket.id, advice.id, &prompt)
                        .await?;
                }
                continue;
            }
            // Console approval cannot impersonate a GitHub review.
            if advice.action != "reject"
                || !matches!(
                    advice.action_kind.as_str(),
                    "submit_approval" | "testing_approval"
                )
            {
                continue;
            }
            let (Ok(version), Ok(revision), Ok(round)) = (
                u64::try_from(advice.source_version),
                u64::try_from(advice.revision),
                u64::try_from(advice.review_round),
            ) else {
                continue;
            };
            if current.version != version
                || current.revision != revision
                || current.review_round != round
                || current.phase.as_str() != advice.phase
                || current.head != advice.tested_head
                || current.pr_number != advice.pr_number.and_then(|n| u64::try_from(n).ok())
            {
                continue;
            }
            let phase = config::lifecycle::Phase::parse(&advice.phase)?;
            if let Err(error) = store
                .transition(
                    &ticket.id,
                    version,
                    "human",
                    config::lifecycle::Event::Decide {
                        round,
                        phase,
                        approved: false,
                        report: advice.rationale.clone(),
                        revision,
                        head: advice.tested_head.clone(),
                    },
                )
                .await
            {
                warn!(ticket_id = %ticket.id, decision_id = %advice.id, %error,
                    "Human rejection could not be applied; rechecking on next pass");
            }
        }
        runtime
            .acknowledge_human_decisions(&ticket.id, &decision_ids)
            .await?;
        Ok(())
    }
}
