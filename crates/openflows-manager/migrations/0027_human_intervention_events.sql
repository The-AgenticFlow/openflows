ALTER TABLE human_action_cursors ADD COLUMN terminal BOOLEAN NOT NULL DEFAULT false;

CREATE TABLE human_intervention_events (
    id UUID PRIMARY KEY,
    organization_id UUID NOT NULL REFERENCES organizations(id),
    tenant_id UUID NOT NULL REFERENCES tenants(id),
    ticket_id TEXT NOT NULL,
    event_key TEXT NOT NULL,
    event_type TEXT NOT NULL,
    source_version BIGINT NOT NULL CHECK (source_version >= 0),
    phase TEXT NOT NULL,
    revision BIGINT NOT NULL CHECK (revision >= 0),
    review_round BIGINT NOT NULL CHECK (review_round >= 0),
    tested_head TEXT,
    pr_number BIGINT,
    status TEXT NOT NULL CHECK (status IN ('pending','delivered','superseded')),
    created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    UNIQUE (tenant_id,event_key)
);
CREATE INDEX human_intervention_current ON human_intervention_events
    (tenant_id,ticket_id,status,source_version);

ALTER TABLE human_notification_deliveries ALTER COLUMN request_id DROP NOT NULL;
ALTER TABLE human_notification_deliveries ADD COLUMN event_id UUID REFERENCES human_intervention_events(id);
ALTER TABLE human_notification_deliveries ADD CONSTRAINT human_delivery_one_source
    CHECK ((request_id IS NULL) <> (event_id IS NULL));
