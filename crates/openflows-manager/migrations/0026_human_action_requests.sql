-- A projection of committed tenant lifecycle and escalation facts. The cursor
-- survives requests being resolved or pruned, so old observations stay stale.
CREATE TABLE human_action_cursors (
    organization_id UUID NOT NULL REFERENCES organizations(id),
    tenant_id UUID NOT NULL REFERENCES tenants(id),
    ticket_id TEXT NOT NULL,
    source TEXT NOT NULL,
    source_version BIGINT NOT NULL CHECK (source_version >= 0),
    source_key TEXT NOT NULL,
    updated_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (tenant_id, ticket_id, source)
);

CREATE TABLE human_action_requests (
    id UUID PRIMARY KEY,
    organization_id UUID NOT NULL REFERENCES organizations(id),
    tenant_id UUID NOT NULL REFERENCES tenants(id),
    ticket_id TEXT NOT NULL,
    source TEXT NOT NULL,
    event_key TEXT NOT NULL,
    action_kind TEXT NOT NULL,
    artifact_key TEXT NOT NULL,
    assignment_key TEXT NOT NULL,
    source_version BIGINT NOT NULL CHECK (source_version >= 0),
    phase TEXT NOT NULL,
    revision BIGINT NOT NULL CHECK (revision >= 0),
    review_round BIGINT NOT NULL CHECK (review_round >= 0),
    tested_head TEXT,
    pr_number BIGINT,
    status TEXT NOT NULL CHECK (status IN ('pending','resolved','superseded','expired')),
    decision_id UUID UNIQUE,
    audit_event_id UUID REFERENCES audit_events(id),
    created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    closed_at TIMESTAMPTZ,
    UNIQUE (tenant_id, event_key)
);

CREATE UNIQUE INDEX human_action_one_pending
    ON human_action_requests (tenant_id, ticket_id, action_kind)
    WHERE status = 'pending';
CREATE INDEX human_action_history
    ON human_action_requests (organization_id, tenant_id, created_at DESC);

CREATE TABLE human_notification_deliveries (
    id UUID PRIMARY KEY,
    request_id UUID NOT NULL REFERENCES human_action_requests(id),
    organization_id UUID NOT NULL REFERENCES organizations(id),
    tenant_id UUID NOT NULL REFERENCES tenants(id),
    event_key TEXT NOT NULL,
    recipient_user_id UUID NOT NULL REFERENCES users(id),
    kind TEXT NOT NULL,
    status TEXT NOT NULL CHECK (status IN ('pending','delivered','failed','cancelled')),
    attempts INTEGER NOT NULL DEFAULT 0,
    retry_at TIMESTAMPTZ,
    lease_owner TEXT,
    lease_token UUID,
    lease_expires_at TIMESTAMPTZ,
    provider_message_id TEXT,
    error_code TEXT,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    delivered_at TIMESTAMPTZ,
    UNIQUE (tenant_id, event_key, recipient_user_id, kind)
);

CREATE TABLE human_notification_attempts (
    id UUID PRIMARY KEY,
    delivery_id UUID NOT NULL REFERENCES human_notification_deliveries(id),
    attempted_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    status TEXT NOT NULL CHECK (status IN ('delivered','retry','failed')),
    provider_message_id TEXT,
    error_code TEXT
);
