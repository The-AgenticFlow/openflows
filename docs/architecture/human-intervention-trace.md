# Trace a human intervention from phase event to agent

This guide follows a **submit approval rejection** for one ticket. It connects
the email's request ID to the committed lifecycle fact, authenticated response,
subsequent lifecycle transition, and NEXUS handoff. The example matches the
[connected journey test](../../crates/openflows-manager/tests/human_intervention_journey.rs);
IDs and artifact values below are illustrative. For notification mode and event
rules, see the [human-intervention policy](human-intervention-policy.md).

The response endpoint records **advice**, not a lifecycle approval or GitHub
review. For this example, NEXUS later applies a rejection through the lifecycle
reducer. A Console `approve` response cannot create the GitHub review required
for merge; see [human gates](state-machine.md#human-gates).

```mermaid
sequenceDiagram
    participant L as Lifecycle (Redis)
    participant N as NEXUS
    participant M as Manager (PostgreSQL)
    participant E as Mail worker
    participant H as Human
    N->>L: Read committed submit phase, version, PR and head
    N->>M: Reconcile current submit_approval fact
    M->>M: Store request, audit event and delivery
    E->>M: Claim delivery and recheck recipient/request
    E-->>H: Email with request ID and action-page link
    H->>M: Sign in, inspect request, submit rejection
    M->>L: Recheck current lifecycle and artifact
    M->>M: Commit decision, resolved request and NEXUS handoff
    N->>M: Read accepted advice on next reconciliation pass
    N->>L: Apply human rejection with versioned reducer
    N->>M: Acknowledge handoff
    N-->>N: Route rework from building phase
```

## Follow the IDs

Suppose `T-663` reaches `submit` with revision `1`, review round `1`, tested
head `abc`, and PR `42`. The lifecycle version is read from the actual record;
it is not a value supplied by the email or browser.

| Step | What to match | Code and record |
| --- | --- | --- |
| 1. Committed phase | `phase=submit`, lifecycle `version`, revision, round, head, and PR. | [Lifecycle fields and reducer](../../crates/config/src/lifecycle.rs) and [NEXUS lifecycle projection](../../crates/agent-nexus/src/human_projection.rs). |
| 2. Event identity | NEXUS emits `human_submit_decision_required` when the current PR/head lacks matching human submit approval. `InterventionEvent::deduplication_key` makes `intervention:v1:…` from the committed fact. The request's `artifact_key` is `revision/round/head/pr`, for example `1/1/abc/42`. | [Event contract](../../crates/config/src/intervention.rs) and [NEXUS event construction](../../crates/agent-nexus/src/human_projection.rs). |
| 3. Durable request | The NEXUS runtime calls `POST /api/v1/runtime/human-actions/reconcile`. Manager serializes the source cursor and writes `human_action_requests`, an audit event, and one `human_notification_deliveries` row in a transaction. `request_id`, `event_key`, `source_version`, and `artifact_key` connect the records. | [Runtime route](../../crates/openflows-manager/src/routes/runtime.rs), [request projection](../../crates/openflows-manager/src/human_actions.rs), and [request/outbox schema](../../crates/openflows-manager/migrations/0026_human_action_requests.sql). |
| 4. Email | The worker claims a pending delivery, rechecks the request and verified recipient, records an attempt, and sends the ticket, phase, revision, round, head, PR, and `/o/{org}/actions/{request_id}` link. `Message-ID` uses the delivery ID. The link contains no approval credential. | [Mail worker and renderer](../../crates/openflows-manager/src/mail.rs), [contact and recipient rules](../implementation/notification-contacts.md), and [delivery attempt schema](../../crates/openflows-manager/migrations/0026_human_action_requests.sql). |
| 5. Authenticated response | The signed-in admin reads `GET /api/v1/organizations/{org}/tenants/{tenant}/human-actions/{request}` and posts `reject` plus a rationale to its `/decisions` endpoint. Manager checks membership, browser CSRF, allowed action, pending status, and the current lifecycle version, phase, revision, round, head, and PR. | [Human action routes](../../crates/openflows-manager/src/routes/human_actions.rs) and [route registry](../../crates/openflows-manager/src/routes/mod.rs). |
| 6. Durable decision | Manager writes one `human_action_decisions` row, marks the request `resolved`, writes an audit event, and enqueues a NEXUS handoff in the same transaction. The response supplies `decision_id`. The lifecycle has **not yet changed**. | [Decision transaction](../../crates/openflows-manager/src/routes/human_actions.rs), [decision schema](../../crates/openflows-manager/migrations/0028_human_action_decisions.sql), [handoff enqueue](../../crates/openflows-manager/src/human_handoffs.rs), and [handoff schema](../../crates/openflows-manager/migrations/0030_human_action_handoffs.sql). |
| 7. NEXUS wake-up and transition | On its next pass, NEXUS reads tenant-scoped decisions, rechecks the recorded artifact with `decision_still_current`, and applies `Event::Decide { approved: false }` against the current version. The reducer returns the ticket to `building`, records `human` in history, and carries the rationale as feedback. NEXUS acknowledges the handoff only after handling the decision. | [NEXUS decision consumer](../../crates/agent-nexus/src/human_projection.rs), [runtime decision client](../../crates/agent-nexus/src/runtime_control.rs), [decision API and acknowledgment](../../crates/openflows-manager/src/routes/human_decisions.rs), and [lifecycle reducer](../../crates/config/src/lifecycle.rs). |

The [journey test](../../crates/openflows-manager/tests/human_intervention_journey.rs)
asserts that five concurrent observations produce one request and email, the
browser response produces one decision, the lifecycle version stays unchanged
until NEXUS processes it, and the rejection returns the phase to `building`.
It also asserts that a replay returns the same decision ID and a conflicting
response is stale. Its [fixture](../../crates/openflows-manager/tests/common/intervention.rs)
builds the lifecycle, Manager router, captured mail transport, and runtime
credentials used by the trace.

## Other response destinations

The destination depends on the accepted action. For a current `answer`, Manager
enqueues a handoff to the responsible agent. The [handoff worker](../../crates/openflows-manager/src/human_handoffs.rs)
rechecks the authoritative request and lifecycle, resolves the **current**
tenant/ticket/role to one running workspace and Coder chat, and sends a message
keyed by `human-decision:{decision_id}`. The prompt tells the agent to reread
the lifecycle and request; its text is delivery, not approval proof. The worker
records the delivered chat or retries a classified failure. It supersedes a
handoff if its source fact is stale. NEXUS-owned rejections and approvals use
the decision polling and acknowledgment route described above, rather than a
Coder chat send.

## Diagnose a missing or stale step

These tables are for privileged operational inspection. Keep recipient email
addresses, free-text guidance, and provider errors out of agent workspaces and
shared reports.

| Symptom | Follow these records | Expected outcome |
| --- | --- | --- |
| No request after a phase transition | `human_action_cursors` by tenant/ticket/source; compare `source_version` and `source_key` with the lifecycle, then inspect `human_action_requests`. | A later NEXUS pass reconciles a committed fact. Duplicate observations keep one current request. |
| Request exists but no email arrived | `human_notification_deliveries` by `request_id`, then `human_notification_attempts`, recipient contact and membership. Check `status`, `attempts`, `retry_at`, and `error_code`. | Mail retry retains the request identity. Failed delivery never satisfies the gate. |
| Email points to an old artifact | Request `status`, `artifact_key`, revision, round, head, PR, and source version versus the lifecycle. | Rework supersedes the old request; the decision endpoint rejects a stale submission. A sent email cannot be recalled. |
| Decision accepted but phase did not change | `human_action_decisions` by `request_id`, `human_action_handoffs` by `decision_id`, then NEXUS decision polling and lifecycle history. | A rejection remains durable until NEXUS applies or finds it stale; acceptance itself is not the phase transition. An `approve` response is advice and cannot forge GitHub approval. |
| Agent did not receive an answer | Handoff `status`, `attempts`, `retry_at`, `last_error`, and `delivered_chat_id`; compare the current running workspace/chat binding. | The handoff worker retries a recoverable send and avoids a replaced worker. A stale handoff is superseded. |

The [failure suite](../../crates/openflows-manager/tests/human_intervention_failures.rs)
covers mail outage and retry, crash recovery, duplicate send/response, changed
heads, revoked membership, tenant isolation, and provider-error redaction. The
[integration runner](../../crates/openflows-manager/scripts/run-integration-tests.sh)
uses local capture and isolated PostgreSQL; it does not need a live email
account or Coder deployment. The [Manager mail runbook](../../crates/openflows-manager/README.md#human-action-email-delivery)
covers delivery setup and operational recovery.
