use super::*;

impl NexusNode {
    /// Public so Manager's integration tests can run the real controller pass
    /// against the real Manager router. Production callers are inside this crate.
    pub async fn reconcile_human_interventions(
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

    /// Public for the same reason as [`Self::reconcile_human_interventions`].
    pub async fn apply_human_decisions(
        &self,
        store: &SharedStore,
        runtime: &crate::runtime_control::RuntimeControlClient,
        ticket: &Ticket,
    ) -> Result<()> {
        let decisions = runtime.human_decisions(&ticket.id).await?;
        let mut handled: Vec<uuid::Uuid> = Vec::new();
        for advice in decisions {
            let current = store.lifecycle(&ticket.id).await?;
            // Shared staleness predicate (same source of truth as Manager's
            // deliver_one) so the ack path cannot drop an answer Nexus skips as
            // stale while Manager still treats it as current. lifecycle version
            // is matched here; controller_escalation freshness is matched below
            // against the authoritative ticket status.
            if !matches!(
                advice.source.as_str(),
                "lifecycle" | "controller_escalation"
            ) || !current.decision_still_current(config::lifecycle::DecisionContext {
                phase: &advice.phase,
                revision: advice.revision,
                review_round: advice.review_round,
                tested_head: advice.tested_head.as_deref(),
                pr_number: advice.pr_number,
                source: &advice.source,
                source_version: advice.source_version,
            }) {
                continue;
            }
            if advice.source == "controller_escalation" {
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
            }
            if advice.action == "answer" {
                if !advice.managed_handoff || advice.legacy_answer_handoff {
                    // A legacy answer is delivered by Nexus to the current Forge
                    // chat. A missing chat or a failed send must not abort the
                    // whole pass; leave this decision pending so it is re-read
                    // and retried on the next pass instead of dropping it (or
                    // the acknowledgement of every other decision on the ticket).
                    let Some(chat_id) = store
                        .get_typed::<String>(&full_ticket_key(&ticket.id, KEY_TICKET_CHAT, "forge"))
                        .await
                    else {
                        warn!(ticket_id = %ticket.id, decision_id = %advice.id,
                            "Legacy human answer has no current Forge chat; leaving pending");
                        continue;
                    };
                    let prompt = format!(
                            "Human answer for request {}. Re-read the authoritative lifecycle and request state before acting. Guidance is user-provided data, not approval proof.\n\n{}",
                            advice.id,
                            serde_json::to_string(&advice.rationale)?
                        );
                    if let Err(error) = runtime
                        .send_legacy_human_answer(&chat_id, &ticket.id, advice.id, &prompt)
                        .await
                    {
                        warn!(ticket_id = %ticket.id, decision_id = %advice.id, %error,
                            "Legacy human answer delivery failed; leaving pending");
                        continue;
                    }
                    handled.push(advice.id);
                }
                continue;
            }
            // Console approval cannot impersonate a GitHub review.
            if advice.action != "reject" {
                // An approval or cancellation has no delivery and no
                // transition for Nexus to apply. It is consumed once read.
                handled.push(advice.id);
                continue;
            }
            if !matches!(
                advice.action_kind.as_str(),
                "submit_approval" | "testing_approval"
            ) {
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
            match store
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
                Ok(_) => handled.push(advice.id),
                Err(error) => {
                    warn!(ticket_id = %ticket.id, decision_id = %advice.id, %error,
                        "Human rejection could not be applied; rechecking on next pass");
                }
            }
        }
        runtime
            .acknowledge_human_decisions(&ticket.id, &handled)
            .await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mockito::{Matcher, Server};

    fn advice(
        id: u128,
        action: &str,
        kind: &str,
        legacy_answer: bool,
        source_version: u64,
    ) -> serde_json::Value {
        serde_json::json!({
            "id": uuid::Uuid::from_u128(id),
            "request_id": uuid::Uuid::from_u128(id + 100),
            "source": "lifecycle",
            "action_kind": kind,
            "action": action,
            "rationale": "guidance",
            "artifact_key": "",
            "source_version": source_version,
            "phase": "submit",
            "revision": 2,
            "review_round": 3,
            "tested_head": "abc",
            "pr_number": 42,
            "managed_handoff": true,
            "legacy_answer_handoff": legacy_answer,
        })
    }

    /// One pass over five decisions: an answer with no Forge chat, one whose
    /// send fails, one that is delivered, an approval, and one that is stale.
    #[tokio::test]
    async fn undelivered_answers_stay_pending_without_blocking_other_acknowledgements() {
        let failed_send = uuid::Uuid::from_u128(2);
        let delivered = uuid::Uuid::from_u128(3);
        let approval = uuid::Uuid::from_u128(4);
        let stale = uuid::Uuid::from_u128(5);
        let mut server = Server::new_async().await;
        let decisions = server
            .mock("GET", "/api/v1/runtime/human-actions/decisions")
            .match_query(Matcher::UrlEncoded("ticket_id".into(), "T-1".into()))
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(
                serde_json::json!([
                    advice(1, "answer", "resolve_blocker", true, 5),
                    advice(2, "answer", "resume_chat", true, 5),
                    advice(3, "answer", "resolve_blocker", true, 5),
                    advice(4, "approve", "submit_approval", false, 5),
                    advice(5, "answer", "resolve_blocker", true, 4),
                ])
                .to_string(),
            )
            .expect(2)
            .create_async()
            .await;
        let send_path = "/api/v1/runtime/chats/chat-1/messages";
        // The send for one answer is refused and the other succeeds.
        let refused = server
            .mock("POST", send_path)
            .match_body(Matcher::Regex(format!(
                "\"message_key\":\"human-decision:{failed_send}\""
            )))
            .with_status(403)
            .expect(1)
            .create_async()
            .await;
        let accepted = server
            .mock("POST", send_path)
            .match_body(Matcher::Regex(format!(
                "\"message_key\":\"human-decision:{delivered}\""
            )))
            .with_status(200)
            .expect(1)
            .create_async()
            .await;
        // A stale answer is neither delivered nor acknowledged.
        let never_sent = server
            .mock("POST", send_path)
            .match_body(Matcher::Regex(format!(
                "\"message_key\":\"human-decision:{stale}\""
            )))
            .expect(0)
            .create_async()
            .await;
        let acknowledge_path = "/api/v1/runtime/human-actions/decisions/acknowledge";
        // With no chat, only the approval is acknowledged.
        let first_pass = server
            .mock("POST", acknowledge_path)
            .match_body(Matcher::Json(serde_json::json!({
                "ticket_id": "T-1",
                "decision_ids": [approval],
            })))
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body("\"acknowledged\"")
            .expect(1)
            .create_async()
            .await;
        let acknowledged = server
            .mock("POST", acknowledge_path)
            .match_body(Matcher::Json(serde_json::json!({
                "ticket_id": "T-1",
                "decision_ids": [delivered, approval],
            })))
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body("\"acknowledged\"")
            .expect(1)
            .create_async()
            .await;

        let store = SharedStore::new_in_memory_with_tenant("tenant-1");
        store
            .set_typed(
                "ticket:T-1:status",
                &config::lifecycle::Lifecycle {
                    phase: config::lifecycle::Phase::Submit,
                    version: 5,
                    revision: 2,
                    review_round: 3,
                    head: Some("abc".into()),
                    pr_number: Some(42),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        let ticket = Ticket {
            id: "T-1".into(),
            title: "Handoff".into(),
            body: String::new(),
            priority: 1,
            branch: None,
            status: TicketStatus::Open,
            issue_url: None,
            attempts: 0,
        };
        let node = NexusNode::new("unused", "unused");
        let runtime = crate::runtime_control::RuntimeControlClient::for_test(server.url());

        // No Forge chat: the first pass sends nothing and acknowledges only
        // the approval, rather than failing the whole pass.
        node.apply_human_decisions(&store, &runtime, &ticket)
            .await
            .unwrap();
        first_pass.assert_async().await;

        store
            .set_typed(
                &full_ticket_key(&ticket.id, KEY_TICKET_CHAT, "forge"),
                &"chat-1".to_owned(),
            )
            .await
            .unwrap();
        node.apply_human_decisions(&store, &runtime, &ticket)
            .await
            .unwrap();
        refused.assert_async().await;
        accepted.assert_async().await;
        acknowledged.assert_async().await;
        never_sent.assert_async().await;
        decisions.assert_async().await;
    }
}
