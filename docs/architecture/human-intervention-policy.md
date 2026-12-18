# Human-intervention event and notification policy (v1)

This contract defines the **decision** to request human action, send an
informational message, or send nothing. The pure classifier and key function are
in `config::intervention`. The Manager persists requests, sends email, records
authenticated responses, and hands accepted advice to the responsible agent.
Follow the concrete path in the [maintainer trace](human-intervention-trace.md).
Autopilot and Hands-on are notification modes, not autonomy policies.
Neither mode changes a lifecycle transition, approval, verification, CI, or
merge rule.

## Source and event envelope

NEXUS owns the durable outbox projection. It reads a committed lifecycle
record or a durable controller escalation and emits one event per fact. FORGE,
SENTINEL, VESSEL, and Coder are **fact producers**, never notification-policy
authorities. A producer must re-read the authoritative state after a write;
poll results and chat messages alone cannot create a gate request. For controller
facts outside `Lifecycle`, persist an escalation record with a monotonic version
before emitting. A missing durable version is a contract error.

`InterventionEvent` contains `event_type`, tenant and ticket IDs, responsible
agent and optional chat ID, actor, phase, lifecycle version, plan revision,
review round, tested head, PR number, severity, and action kind. The policy
version is pinned separately on the run. An envelope also carries the observed
time, a reason/report reference, links, and expiry in the eventual outbox; none
of those presentation fields grants authority. `tested_head` is the exact SHA
from the lifecycle, not a branch name. The event key is
`intervention:v1:` plus SHA-256 of the JSON tuple
`[policy_version,tenant_id,ticket_id,event_type,phase,lifecycle_version,revision,review_round,tested_head,pr_number,action_kind]`.
JSON encoding removes delimiter ambiguity. Actor, chat, severity, prose, and
recipient do not affect identity. Every producer uses this function; no local
key formats or wall-clock keys. A changed committed fact gets a new version and
key. Replays of the same fact get the same key.

| Producer and committed fact | Event types | Action owner |
| --- | --- | --- |
| FORGE lifecycle plan upload and plan-ready transition | `planning_started`, `plan_ready` | none |
| SENTINEL plan decision | `plan_review_approved`, `plan_review_rejected` | none; rejection returns to FORGE |
| FORGE build/testing transition | `building_started`, `testing_started` | none |
| SENTINEL verification and testing decision | `testing_verified`, `testing_rejected` | none; rejection returns to FORGE |
| Lifecycle human testing gate, when enforced | `human_testing_decision_required` | verified human reviewer |
| FORGE PR publication | `pr_opened` | none |
| SENTINEL submit review | `pr_review_approved`, `pr_review_rejected` | none; rejection returns to FORGE |
| Lifecycle human submit gate | `human_submit_decision_required` | verified human reviewer |
| VESSEL CI and merge checks | `ci_pending`, `ci_failed`, `merge_conflict` | operator only after failure becomes critical |
| FORGE/SENTINEL/VESSEL blocked reason, NEXUS escalation | `blocked_external` | operator who can remove the external blocker |
| NEXUS worker recovery | `recovery_started`, `recovery_exhausted` | operator after attempts are exhausted |
| Coder chat status observed by FORGE/SENTINEL/NEXUS | `chat_requires_action`, `chat_error` | operator for `requires_action`; retry owner for error |
| NEXUS notification outbox delivery | `delivery_failed` | tenant operator; delivery failure never satisfies the original request |
| VESSEL confirmed merge/reconciliation | `done` | none |

`blocked_external` requires a durable, specific reason. A retryable toolchain
or verification setup failure returns to building; it is not an external
blocker. `ci_failed` and `merge_conflict` become critical only after VESSEL has
exhausted automatic repair or determined that delivery cannot proceed.
`chat_error` is retryable until recovery is exhausted. `ci_pending` does not
produce email. A `done` event requires confirmed merge evidence, not a PR-open
or merge-request attempt.

Action kinds are fixed by event type: human testing and submit requests use
`testing_approval` and `submit_approval`; external blockers and critical
CI/merge failures use `resolve_blocker`; exhausted recovery uses
`recover_worker`; Coder `requires_action` uses `resume_chat`; delivery failure
uses `repair_delivery`. Every other event uses `none`. Producers reject an
event with a mismatched action kind.

## Decision matrix

`A` means action request, `I` informational, `—` no email. An action request
is backed by a durable gate or escalation and remains pending regardless of
delivery. Informational messages never pause the state machine.

| Event group | Autopilot | Hands-on | Pause |
| --- | :---: | :---: | :---: |
| Human testing/submit decision required | A | A | existing gate only |
| External blocker, exhausted recovery, Coder `requires_action` | A | A | durable escalation |
| Delivery failure | A | A | no new pause; original gate remains |
| Critical CI failure or merge conflict | A | A | VESSEL's existing hold |
| Confirmed done | I, once | I, once | no |
| Planning, plan review, building, testing, PR and recovery milestones | — | I, coalesced | no |
| Noncritical CI failure, merge conflict, Coder error | — | I, coalesced | no new pause |
| CI pending | — | — | no |

The classifier returns a delivery decision and whether the notification fact
requires attention; that flag is **not** a gate transition. In particular,
email send, read, reply, bounce, or delivery failure cannot create a human
`Decision`, mark a review delivered, or advance testing/submit/merge. Only the
authenticated operator decision path and existing reducer/evidence checks can
do that. A human rejection invalidates the candidate according to the lifecycle.

## Supersession and delivery

Persist the event key and delivery state in a tenant-scoped outbox. Retry a
failed send with the **same** key. Process action requests before milestones.
For Hands-on, coalesce pending informational events for a ticket and phase
into one digest of the latest committed state; do not coalesce action requests.
Keep at most one pending completion summary per ticket and confirmed merge SHA.
If the state moves to a new revision, round, head, or PR, expire earlier
plan/review/approval requests and unsent milestones before dispatch; retain
their audit records. A new external blocker reason/version supersedes the old
blocker message. Recovery clears the active blocker only after a durable state
change. `done` expires all nonterminal pending messages. Never deliver an
expired approval request. A sent email cannot be recalled; its links and action
endpoint must re-read current state and reject stale revision/round/head/PR.
Action requests have no time-based expiry while their fact remains current;
informational pending messages expire on phase change or after 24 hours,
whichever occurs first. Delivery failure escalation must not recursively
generate another `delivery_failed` event.

## Recipient and escalation rule

Recipient lookup occurs at dispatch from the tenant's membership and verified
contact records. For a gate request, select active members explicitly allowed
to decide that gate; for an external blocker select active tenant operators.
Exclude agents, suspended users, unverified email addresses, and identities
inferred from Coder chat, GitHub author, or issue assignee. Resolve recipients
in deterministic member-ID order, with one primary owner and configured
escalation contacts. On no eligible verified recipient, persist an
`undeliverable_no_recipient` outbox state, expose the pending action in the
operator queue, and escalate to platform operations through an independently
configured channel. Do not fall back to an agent or an unverified address and
do not unblock the ticket. Informational messages may be dropped with an audit
record when no recipient exists. A failed primary delivery advances to the
next eligible contact, then the platform escalation channel. If no channel
works, keep the action visible and retry with bounded backoff.

Current `crates/notifier` sends Slack, Discord, or WhatsApp to configured
channels without recipient verification, and is fire-and-forget with an
in-memory five-minute per-ticket cooldown. NEXUS/VESSEL call it on some
`awaiting_human` escalations. That mechanism is not the email or durable
recipient/outbox implementation described above.

## Policy versions and present gates

Pin `policy_version = 1` and mode to a run at start. An unknown version fails
closed. A mid-run version or mode change does not reclassify an existing run;
an operator must explicitly migrate it after re-reading the state, checking
every pending action, and revalidating gates. A migration may add messages but
cannot retroactively authorize a transition or cancel a mandatory request.
Tests in `config::intervention` cover stable keys, mode outcomes, critical
failure threshold, unknown versions, and a mid-run version mismatch.

The reducer currently requires SENTINEL plan approval, verified testing at the
exact head, SENTINEL submit approval, human submit approval, current PR/round,
CI success, and confirmed merge. It stores `test_human`, but SENTINEL testing
approval currently advances directly to submit; issue [#368](https://github.com/The-AgenticFlow/openflows/issues/368)
must fix that path before a testing human request is emitted as an enforced
gate. Issue [#351](https://github.com/The-AgenticFlow/openflows/issues/351)
proposes a separate operator-selected autonomy policy that could change which
human gates apply; notification modes here do not implement it. Issue
[#376](https://github.com/The-AgenticFlow/openflows/issues/376) tracks the
`status set blocked` path that loses a reason by using `Event::Move`; until
that is fixed, an event must not invent a specific blocker question. The
architecture guide's statement that both human gates are always enforced is
the intended design, not the behavior of the current testing reducer.

## End-to-end verification

The `openflows-manager` integration suite proves the request → email → Console
decision → durable handoff → agent wake-up journey against a real PostgreSQL
database and the authoritative lifecycle reducer. CI runs it via
`crates/openflows-manager/scripts/run-integration-tests.sh` (the `manager-postgres`
job); no live email account, Coder deployment, or GitHub credentials are needed.

- `tests/common/intervention.rs` builds an isolated Journey: real Manager
  services and router, the tenant lifecycle store, working runtime
  credentials, and a mail transport that writes the exact local-capture file
  while recording attempts and answering scripted failures.
- `tests/human_intervention_journey.rs` covers the happy path (single accepted
  decision that resumes the correct agent from current state) and the
  Autopilot-versus-Hands-on event volume, asserting that mandatory gates and
  reducer evidence are unchanged by mode and that a mid-run mode change does
  not alter pending action requests.
- `tests/human_intervention_failures.rs` covers mail outage/retry, restarts
  between a transition and delivery, duplicate producers and duplicate sends,
  replayed and conflicting responses, stale plan revisions and changed PR
  heads, concurrent decisions, revoked membership, cross-tenant and
  cross-principal access, and secret/provider-error non-leak into email, logs,
  and records.
- `tests/human_intervention_smoke.rs` is the only provider-touching test. It is
  never run by CI; an operator enables it with `OPENFLOWS_SMOKE_SMTP_*` to
  verify the real `SmtpTransport` against a staging or self-hosted mail
  provider and confirm a stable `Message-ID`. Credentials are resolved through
  the Manager secret provider and are not included in CI fixtures.

A request is bound to the exact lifecycle version it was observed against; any
commit after that version supersedes the request — and its unsent email — and
opens a new one with a new identity, so a stale email link always re-reads
current state and is refused. Decisions cannot manufacture a GitHub review or a
merge; the reducer still requires SENTINEL approval, verified testing, the
human submit approval, current PR/round, and confirmed merge evidence.
