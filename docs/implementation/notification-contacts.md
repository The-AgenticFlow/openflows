# Manager notification contacts and mode

Manager binds a contact to the immutable signed-in user ID, which is derived
from GitHub's numeric user ID. On login, it asks GitHub for the primary address
with `verified: true` using the `Email addresses: read-only` account
permission. A GitHub profile email or login name is never a contact proof.
GitHub documents the primary and verified fields in its
[authenticated email API](https://docs.github.com/en/rest/users/emails).
The provider token is discarded after the lookup. A transient lookup failure
leaves the last confirmed snapshot intact; a denied lookup or a successful
lookup with no verified primary address removes it. Operators must grant the GitHub App that account
permission for automatic email setup to work.

`GET /api/v1/me/email` shows only the caller's contact. `DELETE` removes it and
opts the caller out of automatic sync; `POST /api/v1/me/email/enable` clears
that opt-out. A new GitHub sign-in then fetches the current verified address.
No separate OpenFlows email challenge is sent. Email fields are not copied to
agent workspaces or normal logs. A verified inbox does not authorize a human
decision: Manager will check the signed-in user and current membership at the
decision endpoint.

`GET/PATCH /api/v1/organizations/{org}/tenants/{tenant}/notifications` expose
the tenant's notification mode and primary user selection to active organization
admins. Missing settings mean Autopilot and an active organization admin as the
convenient default. The owner is preferred when they are an admin with a verified contact; otherwise
the first active admin with a verified contact by user ID is selected. An admin can explicitly select
another active admin or owner. Changes are audited. A mode change affects new runs; the run creator
must snapshot the mode and policy version when the run begins. Existing runs
keep their snapshot until explicitly migrated under the intervention contract.

At dispatch, `eligible_recipient` rechecks tenant organization scope, current
organization and user status, active membership, and the provider-confirmed
contact. A removed or suspended member is ineligible. If no eligible contact
exists, the subsequent durable action/outbox implementation must retain the
pending request, mark it as needing setup, and surface it in the operator
queue. It must never treat absence of email as approval.
