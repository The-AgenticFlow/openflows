-- A tenant's internal backlog: the only source of new agent work (#675/#676).
--
-- People choose which GitHub issues agents may work on, mark them ready or
-- paused, and order them. The tenant's controller (NEXUS) claims ready items
-- and reports progress. GitHub stays authoritative for issue content and the
-- pull-request lifecycle; `title_snapshot` is a display cache only.
--
-- Two column groups never write each other: control (readiness, rank,
-- archived_at) is written by people through the session API; progress and
-- claim columns are written only by the tenant controller through the runtime
-- API. `version` guards the control columns only: a stale human edit gets a
-- conflict, while the controller's frequent progress reports and lease
-- renewals never invalidate what a person is looking at.
CREATE TABLE backlog_items (
    id                      UUID PRIMARY KEY,
    organization_id         UUID NOT NULL REFERENCES organizations(id) ON DELETE CASCADE,
    tenant_id               UUID NOT NULL REFERENCES tenants(id) ON DELETE CASCADE,
    issue_number            INTEGER NOT NULL CHECK (issue_number > 0),
    issue_url               TEXT NOT NULL,
    title_snapshot          TEXT NOT NULL,
    title_fetched_at        TIMESTAMPTZ NOT NULL DEFAULT now(),

    readiness               TEXT NOT NULL CHECK (readiness IN ('ready', 'paused')),
    rank                    BIGINT NOT NULL,
    archived_at             TIMESTAMPTZ,
    added_by                UUID REFERENCES users(id) ON DELETE SET NULL,

    progress                TEXT NOT NULL DEFAULT 'queued' CHECK (progress IN (
                                'queued', 'claimed', 'in_progress', 'in_review',
                                'needs_input', 'failed', 'done', 'closed_upstream')),
    phase                   TEXT,
    blocked_reason          TEXT,
    ticket_id               TEXT,
    active_role             TEXT,
    pr_number               INTEGER,
    pr_state                TEXT CHECK (pr_state IN ('open', 'merged', 'closed')),
    issue_state             TEXT CHECK (issue_state IN ('open', 'closed')),

    claim_token             UUID,
    claimed_by              UUID REFERENCES workspaces(id) ON DELETE SET NULL,
    claim_expires_at        TIMESTAMPTZ,

    version                 BIGINT NOT NULL DEFAULT 1,
    last_runtime_report_at  TIMESTAMPTZ,
    created_at              TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at              TIMESTAMPTZ NOT NULL DEFAULT now(),

    UNIQUE (tenant_id, issue_number),
    CHECK ((claim_token IS NULL) = (claim_expires_at IS NULL))
);

CREATE INDEX backlog_items_tenant_rank ON backlog_items (tenant_id, rank);
CREATE INDEX backlog_items_claimable ON backlog_items (tenant_id, rank)
    WHERE archived_at IS NULL AND readiness = 'ready' AND progress = 'queued';

-- Per-tenant rollout switch. Existing tenants stay NULL until their controller
-- first syncs with the backlog API and adopts its in-flight tickets; tenants
-- created after this migration enforce the backlog from the start.
ALTER TABLE tenants ADD COLUMN backlog_enforced_at TIMESTAMPTZ;
ALTER TABLE tenants ALTER COLUMN backlog_enforced_at SET DEFAULT now();
