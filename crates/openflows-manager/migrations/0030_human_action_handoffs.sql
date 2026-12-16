CREATE TABLE human_action_handoffs (
    decision_id UUID PRIMARY KEY,
    request_id UUID NOT NULL UNIQUE REFERENCES human_action_requests(id),
    organization_id UUID NOT NULL REFERENCES organizations(id),
    tenant_id UUID NOT NULL REFERENCES tenants(id),
    ticket_id TEXT NOT NULL,
    role TEXT NOT NULL,
    action TEXT NOT NULL,
    guidance TEXT NOT NULL,
    status TEXT NOT NULL DEFAULT 'pending' CHECK (status IN ('pending','delivered','failed','superseded')),
    attempts INTEGER NOT NULL DEFAULT 0,
    retry_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    last_error TEXT,
    delivered_chat_id TEXT,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    delivered_at TIMESTAMPTZ
);

CREATE INDEX human_action_handoffs_due
    ON human_action_handoffs (retry_at, created_at)
    WHERE status IN ('pending','failed');

INSERT INTO human_action_handoffs
    (decision_id,request_id,organization_id,tenant_id,ticket_id,role,action,guidance)
SELECT d.id,d.request_id,d.organization_id,d.tenant_id,r.ticket_id,
       'nexus',d.action,d.rationale
  FROM human_action_decisions d JOIN human_action_requests r ON r.id=d.request_id
 WHERE d.action='answer';
