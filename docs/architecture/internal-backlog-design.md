# Internal backlog for agent work — design and implementation plan

**Status:** Manager and NEXUS parts implemented on `feat/676-internal-backlog`
(#676). Console board (#677) pending. Sections 5.2, 6 and 9 describe what was
built; section 11 records the adopted decisions.
**Epic:** #675 · **Children:** #676 (runtime / Manager), #677 (Console)
**Repos touched:** `openflows` (Manager, NEXUS, config), `openflows-console`

## 1. Problem

Today NEXUS treats every open GitHub issue as work:

- `sync_issues` (`crates/agent-nexus/src/lib.rs`) lists all open issues and
  appends each unseen one to `KEY_TICKETS` with `TicketStatus::Open`.
- `prep` keeps every ticket where `Ticket::is_assignable()` is true, and
  `post` assigns one to an idle FORGE worker.

So connecting a repository hands the agents its entire open-issue list, in
whatever order it comes back. Humans cannot choose, order, pause or withdraw
work. Ticket state is one JSON array in tenant Redis that NEXUS reads, changes
and writes back as a whole. Nothing lets the Console or Manager safely
participate in that array, and the Console must not touch Redis at all
(Console ADR-0001/0002, epic scope).

## 2. Goals and non-goals

Goals (from #675):

1. The tenant backlog is the **only** source of *new* work. An open issue that is
   not in the backlog and marked ready is never newly dispatched.
2. Humans manage membership, readiness (ready/paused) and order in the Console,
   through Manager APIs only.
3. Claims are atomic: at most one active owner per item, recoverable after
   controller or worker loss.
4. GitHub stays authoritative for issue content, branches, PRs, review and
   merge. The board *reflects* that state.
5. In-flight tickets survive the rollout.

Non-goals: replacing GitHub review/merge, storing issue title/body as truth,
custom columns, cross-repo boards, auto-importing all open issues.

## 3. Key decision: where backlog state lives

**Decision: Manager Postgres is the source of truth for backlog membership,
readiness, order and claims.** Tenant Redis keeps the runtime ticket working
copy (`KEY_TICKETS`, phase keys) exactly as today.

| Option | Verdict |
|---|---|
| **Manager Postgres** (`backlog_items` table) | ✅ Chosen |
| Tenant Redis `ns:{tenant}:*` | ❌ Worker workspaces hold the tenant Redis credential and could add items or mark them ready themselves. The Console also can't reach it. |
| Tenant Redis `ctl:{tenant}:*` (controller-only prefix, like docs approvals) | ⚠️ Safe from workers, but the Manager would need to write into tenant Redis, which is new coupling. It wouldn't survive `clean-all`, and there are no row locks or audit trail. |

Why Postgres fits:

- The Manager already owns tenant-scoped rows and has idempotency
  (`idempotency.rs`), the audit/outbox (migration 0004) and leases (0005,
  `operations::claim*`).
- The Console already talks only to the Manager.
- NEXUS already talks to the Manager through runtime-authenticated endpoints
  (`runtime_control.rs`: `/runtime/heartbeat`, `/runtime/chats`,
  `/runtime/workspaces`). The backlog becomes a few more of those calls.
- `SELECT … FOR UPDATE SKIP LOCKED` gives atomic claiming across Manager
  replicas and any number of controllers.
- Membership survives `tenant clean` / `clean-all`, which wipe Redis.

## 4. Data model

New migration `0029_tenant_backlog.sql`:

```sql
CREATE TABLE backlog_items (
    id                  UUID PRIMARY KEY,
    organization_id     UUID NOT NULL REFERENCES organizations(id) ON DELETE CASCADE,
    tenant_id           UUID NOT NULL REFERENCES tenants(id) ON DELETE CASCADE,
    issue_number        INTEGER NOT NULL,
    issue_url           TEXT NOT NULL,
    -- Display cache only; GitHub stays authoritative. Refreshed on reads/syncs.
    title_snapshot      TEXT NOT NULL,
    title_fetched_at    TIMESTAMPTZ NOT NULL,

    -- Human control
    readiness           TEXT NOT NULL CHECK (readiness IN ('ready','paused')),
    rank                BIGINT NOT NULL,          -- lower = earlier; gaps for cheap moves
    archived_at         TIMESTAMPTZ,              -- "removed from backlog" (soft)
    added_by            UUID NOT NULL REFERENCES users(id),

    -- Runtime progress (written only by the controller principal)
    progress            TEXT NOT NULL DEFAULT 'queued' CHECK (progress IN
                         ('queued','claimed','in_progress','in_review',
                          'needs_input','failed','done','closed_upstream')),
    phase               TEXT,                     -- planning/building/testing/review_ready/blocked
    blocked_reason      TEXT,                     -- stable code, never raw upstream text
    ticket_id           TEXT,                     -- e.g. T-042
    active_role         TEXT,                     -- forge / sentinel / vessel
    pr_number           INTEGER,
    pr_state            TEXT,                     -- open / merged / closed (as GitHub reported)
    issue_state         TEXT,                     -- open / closed (as GitHub reported)

    -- Claim (lease)
    claim_token         UUID,
    claimed_by          UUID REFERENCES workspaces(id) ON DELETE SET NULL,
    claim_expires_at    TIMESTAMPTZ,

    version             BIGINT NOT NULL DEFAULT 1, -- optimistic concurrency (If-Match)
    last_runtime_report_at TIMESTAMPTZ,
    created_at          TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at          TIMESTAMPTZ NOT NULL DEFAULT now(),

    UNIQUE (tenant_id, issue_number)              -- no duplicates; re-add un-archives
);
CREATE INDEX backlog_claimable ON backlog_items (tenant_id, rank)
    WHERE archived_at IS NULL AND readiness = 'ready';

ALTER TABLE tenants ADD COLUMN backlog_enforced_at TIMESTAMPTZ; -- rollout switch, §9
```

The data splits into two layers that never write each other's columns:

- **Control** (`readiness`, `rank`, `archived_at`) is written by humans through
  the session API.
- **Progress** (`progress`, `phase`, `pr_*`, `claim_*`) is written by the tenant
  controller through the runtime API.

`version` is bumped by both, so a stale Console edit gets a `409` instead of
overwriting.

## 5. Manager API

### 5.1 Human (session-authenticated, org- and tenant-scoped)

Every route resolves membership through the existing policy layer. A tenant
outside the caller's organization gets `404`. Writes need the CSRF token
(browser) and an `Idempotency-Key`. Backlog writes touch only the database, so
they return `200`/`201` directly rather than `202` + operation the way tenant
lifecycle does.

| Method & path | Role | Purpose |
|---|---|---|
| `GET  /organizations/{org}/tenants/{tenant}/backlog` | viewer+ | Items ordered by rank, with control and progress fields, plus `tenant_running` and `last_runtime_report_at` |
| `GET  /organizations/{org}/tenants/{tenant}/backlog/candidates?cursor=` | developer+ | Open GitHub issues for the tenant repo that are not in the backlog (PRs excluded), via the org's installation token |
| `POST /organizations/{org}/tenants/{tenant}/backlog` | developer+ | Add `{issue_number, ready: bool, position?: "top"\|"bottom"}`. Verifies upstream that the issue exists, is open and is not a PR. Re-adding an archived item un-archives it. |
| `PATCH /organizations/{org}/tenants/{tenant}/backlog/{item}` | developer+ | `{readiness?, move?: {before\|after: item_id}}` with `If-Match: version` |
| `DELETE /organizations/{org}/tenants/{tenant}/backlog/{item}` | developer+ | Archive (soft remove). See §7 for active items. |

Error codes (stable, added to `ManagerError` and the Console's `describeError`):

- `BACKLOG_DUPLICATE`
- `ISSUE_NOT_FOUND`
- `ISSUE_CLOSED`
- `ISSUE_IS_PULL_REQUEST`
- `VERSION_CONFLICT`
- `GITHUB_UNAVAILABLE`
- `TENANT_NOT_RUNNING`: informational only; edits are still allowed on a stopped tenant.

Every write records an audit entry (`backlog.add`, `backlog.update`,
`backlog.archive`).

### 5.2 Runtime (controller-only, runtime bearer) — as built

The implementation folds progress, release and adoption into one `sync` call
the controller makes every pass:

| Method & path | Purpose |
|---|---|
| `POST /runtime/backlog/claim` `{max}` | Lease up to `max` (1–10) ready items in rank order (`FOR UPDATE SKIP LOCKED`). Returns `item_id`, `issue_number`, `issue_url`, `title`, `rank`, `claim_token`. |
| `POST /runtime/backlog/sync` `{tickets, complete}` | For each ticket: renew the lease when the token matches, re-assert after a restart (`in_flight`, lease lapsed or same workspace), apply a `report`, or `release`. Answers `held`, `released`, `claim_lost` or `not_in_backlog`, plus the item's `readiness` and `archived`. With `complete: true`, items this controller held but did not list return to the queue (`blocked_reason = RECOVERED`). The first sync of a tenant with `backlog_enforced_at IS NULL` adopts its in-flight tickets and switches the tenant to enforcement. |

Both reject any runtime principal whose role is not `nexus`
(`403 WORKSPACE_UNAVAILABLE`). Progress reports never bump `version`, so a
person's open board does not go stale because the controller is working.

The original proposal below is kept for reference.

#### Proposed (superseded)

These calls are authenticated like the existing `/runtime/*` routes. The scope
is derived server-side from `RuntimeScope`. They are **rejected unless
`workspace_role` is the tenant controller (NEXUS)**, so a worker workspace can
never claim or report progress.

| Method & path | Purpose |
|---|---|
| `POST /runtime/backlog/claim` `{max}` | Atomically claim up to `max` ready, unarchived, unclaimed-or-expired items in rank order. Returns items with `claim_token`. |
| `GET  /runtime/backlog` | Snapshot of membership, readiness and archive state for items this controller holds, so NEXUS notices pauses and removals. |
| `POST /runtime/backlog/{item}/progress` `{claim_token, progress, phase, ticket_id, active_role, pr_number, pr_state, issue_state, blocked_reason}` | Report progress and renew the lease. `409 CLAIM_LOST` on token mismatch. |
| `POST /runtime/backlog/{item}/release` `{claim_token, outcome}` | Give an item back (paused/removed before start, terminal outcome). |
| `POST /runtime/backlog/adopt` `{tickets:[…]}` | One-time rollout adoption of in-flight tickets (§9). |

Claim query (one transaction):

```sql
SELECT id FROM backlog_items
 WHERE tenant_id = $1 AND archived_at IS NULL AND readiness = 'ready'
   AND progress IN ('queued')                      -- never started, or returned
   AND (claim_token IS NULL OR claim_expires_at < now())
 ORDER BY rank
 LIMIT $2
 FOR UPDATE SKIP LOCKED;
-- then UPDATE … SET claim_token = gen_random_uuid(), claimed_by = $ws,
--      claim_expires_at = now() + interval '10 minutes', progress = 'claimed'
```

Lease: 10 min, renewed by each `progress` call. NEXUS sends one heartbeat-style
progress update per controller pass for every item it holds.

## 6. NEXUS changes (#676)

As built (`crates/agent-nexus/src/backlog.rs`): every pass `prep` runs
`hosted_backlog_sync` right after loading tickets, then (when CI does not have
to go first) `hosted_backlog_claim` for idle FORGE capacity, and stores the
eligible ticket ids under `backlog_eligible`. `backlog::dispatchable` is the
single gate used for the assignable list, the CI-first check, and `post`'s
fallthrough. Claim tokens live under `backlog_claims`; they are only a hint,
because the Manager re-checks ownership each pass, so a worker that rewrites
them gains nothing. Without a Manager, issue sync lists only issues labeled
`openflows:ready` (`OPENFLOWS_BACKLOG_LABEL`).

Proposed design:

1. **`Ticket` gains optional fields** (`#[serde(default)]`, so existing Redis
   payloads still deserialize):
   `backlog: Option<BacklogClaim { item_id, claim_token }>`.
2. **`BacklogSource` abstraction** in `agent-nexus`:
   - `ManagerBacklog` is used when `runtime_control` is `Some`, for hosted and
     connected-local mode.
   - `LocalBacklog` is used when there is no Manager (plain local). It opts in
     with a GitHub label (default `openflows:ready`, configurable). This is the
     "explicitly supported equivalent" #676 allows. Decided in §11.2.
3. **`sync_issues` no longer creates assignable tickets.** It keeps refreshing
   content (title/body) for tickets that already exist and still detects
   closed or deleted upstream issues. New tickets are created only from claims.
4. **Claiming in `prep`.** If there are idle FORGE slots, call
   `claim(max = idle_forge)`. For each claimed item, fetch the issue from GitHub
   as today and upsert `Ticket { id: T-NNN, status: Open, priority: rank,
   backlog: Some(…) }`. If GitHub fails, keep the claim and retry next pass;
   after N failures, report `blocked_reason = GITHUB_UNAVAILABLE`.
5. **Assignability gate.** In `prep`, a ticket is assignable when
   `is_assignable() && (ticket.backlog.is_some() || is_synthetic_ci_setup_ticket(t))`.
   - The synthetic `T-CI-*` ticket is system work and stays exempt.
   - A *GitHub issue* whose title merely looks like CI setup (the title rule in
     `is_ci_setup_ticket`) still needs backlog membership.
6. **Progress reporting at one choke point.** At the end of each pass, map
   every backlog-held ticket to a progress value (table below), diff it against
   the last reported value (kept in `ctl:{tenant}:backlog_reported`), and send
   only the changes plus lease renewals. This avoids touching the dozens of
   places that mutate `TicketStatus`.

   | Redis state | `progress` |
   |---|---|
   | `Assigned` / `InProgress`, phase planning/building/testing | `in_progress` |
   | `Completed{pr_opened}` or open PR in `pending_prs` | `in_review` |
   | `AwaitingHuman` | `needs_input` |
   | `Failed` (attempts < max) | `in_progress` + `blocked_reason` |
   | `Failed` (exhausted) / `Exhausted` | `failed` |
   | `Merged` | `done` |
   | issue closed upstream without merge | `closed_upstream` |

7. **Pause/remove handling.** Each pass, NEXUS reads `GET /runtime/backlog`:
   - Item paused or archived and the ticket **not yet assigned**: drop the
     Redis ticket and call `release`.
   - Item paused or archived **while active**: let the current attempt finish
     (no kill), but do not retry. On the next `Failed`, release instead of
     re-dispatching. Decided in §11.3.
8. **Fail closed.** If the Manager returns `404` on `/runtime/backlog/*` (old
   Manager) or is unreachable, dispatch **no new** work. In-flight tickets keep
   moving and a warning is logged. This is what makes "never newly dispatched"
   hold.

The planning/building/testing/review/gate flow, VESSEL merges and SENTINEL
reviews do not change.

## 7. Lifecycle and edge cases

| Situation | Behavior |
|---|---|
| Open issue not in backlog | Never claimed, never becomes a ticket. Shown in `candidates`. |
| Item paused | Not claimable. Active work finishes its attempt, with no retry. |
| Item archived during active work | As paused. Membership is gone, so it is released at the next safe point. The PR, if any, stays on GitHub. |
| Two claim attempts at once | `SKIP LOCKED` + token, so at most one owner. |
| Worker (FORGE/SENTINEL) lost | Existing `recover_orphans` handles it inside NEXUS. The claim stays with the controller and the board shows `in_progress` + `blocked_reason=RECOVERING`. |
| Controller lost | Renewals stop and the lease expires. The board shows "stalled" (`claim_expires_at < now`). The new controller runs adoption (§9) or reclaims, so membership is never lost. |
| `AwaitingHuman` | `needs_input`, claim held. Human recovery happens via the existing email/CLI paths. |
| Issue closed upstream | `closed_upstream`, claim released, item stays visible until archived. Reopening the issue lets a human mark it ready again. |
| Issue deleted / transferred | Same as closed, with `blocked_reason=ISSUE_GONE`. |
| PR merged | `done` (§11.1), including a merge a person does on GitHub: NEXUS checks every tracked PR that left the open list, records the merge in the ticket's lifecycle, and reports `done`. While a PR's outcome is unknown the card stays `in_review`, so a failed GitHub lookup cannot release the claim early. |
| PR closed without merge while in review | `failed`; a person can requeue the item. A ticket with another PR still open is left alone. |
| `tenant clean` | Redis tickets reset as today. Backlog rows keep membership. Claims are released and non-terminal items return to `queued`. |
| `tenant clean-all` | Same. Redis is wiped, Postgres is untouched. |
| Tenant stopped | Board readable and editable. Progress is frozen with a "last report" timestamp. |
| Tenant deleted | `ON DELETE CASCADE`. |

## 8. Console (#677)

The Console has no Kanban component yet. ADR-0004 sets the reconciliation
approach: a pure `item → column` function in the data layer. This feature
reuses it on top of the Manager `progress` field instead of raw Redis.

- **`lib/manager/contract.ts`:** `BacklogItem`, `BacklogCandidate`,
  `backlogColumn(item)`, plus the new error codes in `describeError`.
- **`lib/client/api.ts` + `queries.ts`:** `useBacklog` (10 s poll while the
  tenant is running), `useBacklogCandidates`, and `useBacklogMutation`
  (idempotency key per attempt, the way `tenant-create-wizard` does it,
  invalidates the backlog key).
- **Columns:** Backlog (`queued`/`claimed`, ready or paused badge) →
  In progress → In review (PR link) → Needs input/Blocked → Done. `failed` and
  `closed_upstream` go to a collapsed "Closed" lane. Done is shown **only** for
  `progress = done`.
- **`components/tenants/backlog-board.tsx`** on the tenant detail page:
  - cards with `#n` + title + GitHub link, priority position, ready toggle,
    active role, phase, blocked reason and PR link
  - reorder with Move up/down buttons and menu items, so it works from the
    keyboard and isn't drag-only
  - mutations hidden or disabled when `!canOperate(role)`
- **`add-issue-dialog.tsx`:** searchable candidates list, multi-add, and a
  "mark ready" checkbox defaulting off, so adding is not the same as
  dispatching.
- **Onboarding:**
  - a 4th step in the tenant-create wizard's "What happens" aside: "Agents only
    work on issues you add to this tenant's backlog and mark ready"
  - an empty-board state that explains "no eligible work" with an
    **Add issues** call to action
  - an `onboarding-checklist` item
- **States:** loading skeleton, empty, `GITHUB_UNAVAILABLE`, tenant stopped
  (banner, board still editable), stale runtime (last report > 2 min while
  running), permission denied.
- **i18n:** all strings in `i18n/en.ts` and `fr.ts` (`messages.test.mts`
  enforces parity).
- **Tests:** `contract.test.mts` (column mapping, error mapping), API client
  tests, Playwright e2e for add → ready → card appears, and an empty-state
  test.

## 9. Rollout and migration

The switch is per tenant: `tenants.backlog_enforced_at`.

1. **New tenants** get `backlog_enforced_at = now()` at creation.
2. **Existing tenants.** The first pass of a new controller calls
   `POST /runtime/backlog/adopt` with its tickets. The Manager inserts a
   `ready` item **claimed by this controller** for each ticket that is
   genuinely in flight:
   - `Assigned`, `InProgress`, `AwaitingHuman`
   - `Completed{pr_opened}`
   - `Failed` with attempts < max
   - or any ticket with an open PR

   Then it sets `backlog_enforced_at`. Tickets that are merely `Open` (they
   were auto-imported and never started) are **not** adopted. They show up as
   candidates, which is exactly the epic's intent. NEXUS removes those `Open`,
   unclaimed tickets from Redis after a successful adopt.
3. Adoption is idempotent (`UNIQUE(tenant_id, issue_number)`), so a crashed or
   repeated adopt is safe.
4. **Version skew.**
   - New controller + old Manager: fail closed (§6.8).
   - Old controller + new Manager: legacy behavior continues until the runtime
     is upgraded. The board shows "runtime upgrade required to enforce backlog"
     when `backlog_enforced_at IS NULL`.
5. Release notes and the operator guide must say that existing tenants keep
   their in-flight work but stop picking up new issues until those issues are
   added to the backlog.

## 10. Implementation plan

Each step is one PR, merged into `develop` in order.

**PR 1: Manager backlog domain + human API** (`openflows`, #676)

- migration `0029_tenant_backlog.sql`, new `src/backlog/{mod,service,repository}.rs`
- routes in `src/routes/backlog.rs`, registered in `routes/mod.rs` with OpenAPI
  metadata
- GitHub issue lookup and candidate listing via the existing connection
  installation token
- audit entries, error codes
- tests (`tests/http_backlog.rs`, real Postgres like `tests/postgres.rs`):
  - cross-org/tenant isolation `404`s
  - viewer cannot mutate
  - idempotent add
  - duplicate add
  - `If-Match` conflict
  - PR rejected as issue

**PR 2: Runtime claim/progress API** (`openflows`, #676)

- `/runtime/backlog/*` routes, controller-role check, lease expiry, adopt
- tests:
  - concurrent claims (N tasks racing, exactly one winner per item)
  - token mismatch → `409`
  - lease expiry → reclaimable
  - worker-role principal rejected
  - adopt idempotency

**PR 3: NEXUS enforcement** (`openflows`, #676)

- `Ticket.backlog` field, `BacklogSource` (`ManagerBacklog`, `LocalBacklog`),
  `RuntimeControlClient` methods
- claim-on-idle in `prep`, assignability gate, `sync_issues` change
- progress reporter, pause/remove handling, adoption, fail-closed
- tests:
  - an open issue not in the backlog is never assigned
  - paused is not assigned
  - the CI synthetic ticket is still assigned
  - adoption keeps in-flight tickets
  - Manager 404 means no new dispatch
  - the progress mapping table
- update the `tests/e2e/system` workspace E2E

**PR 4: Docs** (`openflows`, can fold into PR 1–3)

- `docs/architecture/openapi-reference.md`, `state-machine.md`,
  `openflows-controller.md`, `OPERATOR_GUIDE.md` (recovery, rollout),
  `CHANGELOG`

**PR 5: Console board + onboarding** (`openflows-console`, #677)

- contract, client and queries; board and dialog components; wizard and
  empty-state copy; en/fr; ADR-0006 "Backlog board" (supersedes the column
  source in ADR-0004); unit + e2e tests

PR 5 can start in parallel with PR 3 once PR 1's API shape is merged: mock the
API first, then run against a real Manager.

## 11. Decisions

Adopted for the first release (2026-12-10). Each is listed in the #676 PR for
maintainer confirmation; none blocks changing course later.

1. **"Done" means the ticket's PR is merged** (VESSEL records `Merged`). An
   issue closed without a merge is `closed_upstream`, never Done, so a
   "won't fix" closure is not shown as success. The post-merge docs step is a
   phase on the card and does not hold back Done.
2. **Without a Manager, the GitHub label `openflows:ready` opts an issue in**
   (`OPENFLOWS_BACKLOG_LABEL` overrides it). Only legacy CLI runs and the
   connected system E2E run without a Manager; a label needs no new storage,
   is visible on GitHub, and adding one already requires repository write
   access.
3. **Pausing or removing an item lets the current attempt finish, with no
   retry.** Stopping an agent mid-attempt risks half-pushed branches, orphaned
   workspaces and dangling chats. If the item already has an open PR, the PR
   stays on GitHub for normal review; people close it there. A "Stop agent"
   action can follow if needed.
4. **The issue title is cached for display only**, refreshed by every
   controller pass and every candidate read. GitHub stays authoritative for
   issue content and PR state.
5. **Developers and Admins edit the backlog; Viewers read it**, matching who
   can create, start and stop tenants (`canOperate`).
6. **Issue and pull-request webhooks are a follow-up.** While a tenant runs,
   the controller reports GitHub state every pass. While it is stopped the
   board shows its last report time and a stopped banner, and catches up when
   the tenant restarts.

Two further behaviors were settled during implementation:

- **Adding an issue does not make it ready.** Items start paused unless the
  person asks for ready, so adding can never start an agent by accident.
- **Rollout adopts in-flight work as ready.** Running work continues; issues
  the controller had only discovered must be added by a person.
