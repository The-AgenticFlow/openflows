# Human-intervention journey: verification (issue #663)

This document records what the connected verification covers, what runs in CI
and what is left for an optional staging mail-provider smoke test. It is a
companion to the contracts in
[`architecture/human-intervention-policy.md`](../../architecture/human-intervention-policy.md)
and [`implementation/notification-contacts.md`](notification-contacts.md).

## What is verified here (no live account)

The connected suite in `crates/openflows-manager/tests/` joins the pieces that
production runs as separate processes, entirely locally:

| Piece | How it is exercised |
| --- | --- |
| Controller | `agent-nexus` `NexusNode::reconcile_human_interventions` runs in-process against the real Manager. |
| Manager API | The real axum router is served on loopback and reached over HTTP with a real workspace credential and real human sessions. |
| Database | A migrated `postgres` instance (the same `TestDb` fixture as the other integration tests). |
| Lifecycle | Built through the real reducer with `SharedStore::transition`, never by writing state by hand. |
| Email | A recording `MailTransport` in place of SMTP/API. No mailbox or provider credentials. |
| Agent wake-up | A fake Coder records the chat message a handoff delivers to the running worker. |

Because Manager and the controller share one in-memory lifecycle store in the
harness, a test can assert that neither half silently advances state the other
hasn't seen. The suite is serialized with a process-wide lock because the code
under test reads `CODER_URL` and the runtime registration from the environment.

### Happy path

* A blocker is emailed to the verified contact, the human answers it, and the
  Forge worker receives the response exactly once (`blocker_answer_...`).
* A submit request is emailed, rejected by the human, and the controller applies
  the rejection once, returning the lifecycle to `Building`
  (`submit_rejection_...`).
* An approval is recorded as durable advice but, by design, neither moves the
  lifecycle nor wakes an agent; the merge gate does not accept it as review
  evidence (`approval_...`).
* Notification mode changes which informational events become email, but not
  the pending gates or the lifecycle evidence (`mode_changes_...`).

### Failure, retry and isolation

| Case | Test |
| --- | --- |
| Mail outage, then retry of the same delivery | `mail_outage_...` |
| Permanent provider failure fails closed | `mail_outage_...` |
| Duplicate producer event / duplicate email send | `restart_after_...`, `duplicate_email_send_...` |
| Replayed response is one decision, a different answer is refused | `submit_rejection_...`, `blocker_answer_...` |
| Stale plan revision / changed PR head / superseded link | `stale_revision_...` |
| Concurrent decisions leave exactly one | `concurrent_decisions_...` |
| Revoked membership cancels mail and denies decisions | `revoked_membership_...` |
| Cross-tenant and cross-org access is isolated | `cross_tenant_...` |
| No secrets or provider error text in email, stored codes or logs | `no_secrets_or_provider_error_text_leak` |

Every delivery/handoff `error_code` is asserted to be one of a fixed set of
labels; the email is asserted to identify the request without approving it; and
the test writes an evidence record (request id, lifecycle versions, delivery
attempts and final outcomes) without secrets.

## What runs in CI

`crates/openflows-manager/scripts/run-integration-tests.sh` runs the ignored
Postgres targets. The journey suites are included there:
`human_actions`, `human_responses`, `intervention_events`, `mail_delivery`,
`notification_contacts`, `human_intervention_journey` and
`human_intervention_failures`. They require only PostgreSQL; no mail account or
Coder is needed. `cargo test` without the database skips them.

## Optional staging mail-provider smoke test

`staging_mail_provider_smoke` in `human_intervention_failures.rs` is a separate,
opt-in check that a real SMTP provider can receive a delivery through the real
SMTP transport. It is `#[ignore]`d and returns immediately unless
`OPENFLOWS_STAGING_MAIL_SMOKE=1`. It is never enabled in CI, so provider
credentials and external delivery stay out of the deterministic suite. To run
it locally, provide:

```sh
export OPENFLOWS_STAGING_MAIL_SMOKE=1
export OPENFLOWS_STAGING_MAIL_HOST=...            # SMTP host
export OPENFLOWS_STAGING_MAIL_PORT=587
export OPENFLOWS_STAGING_MAIL_USERNAME=...
export OPENFLOWS_STAGING_MAIL_FROM=...            # verified sender
export OPENFLOWS_STAGING_MAIL_RECIPIENT=...       # a real inbox
# the SMTP password lives only in the environment, never in the repo:
export OPENFLOWS_STAGING_MAIL_PASSWORD=...
cargo test -p openflows-manager --test human_intervention_failures \
  staging_mail_provider_smoke -- --ignored --nocapture
```

## Findings surfaced by the verification

* `coder-client` echoed a provider's response body into error messages that the
  handoff worker logs. The four affected methods now return the existing
  body-free `CoderHttpError`, matching the behaviour already asserted by
  `delete_workspace_reports_coder_denial_without_response_body`.
* A notification mode changes informational email volume but not the mandatory
  gates: the connected tests pin that both modes keep the same pending requests
  and lifecycle evidence.
* An emailed request that has already been answered can be replayed idempotently
  (same decision id), while a different answer or a stale/superseded request is
  refused.