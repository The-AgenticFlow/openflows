-- A response is advice to the responsible agent. It never manufactures a
-- GitHub review or directly changes the authoritative lifecycle.
CREATE TABLE human_action_decisions (
    id UUID PRIMARY KEY,
    request_id UUID NOT NULL UNIQUE REFERENCES human_action_requests(id),
    organization_id UUID NOT NULL REFERENCES organizations(id),
    tenant_id UUID NOT NULL REFERENCES tenants(id),
    actor_user_id UUID NOT NULL REFERENCES users(id),
    action TEXT NOT NULL CHECK (action IN ('answer','approve','reject','retry','cancel')),
    rationale TEXT NOT NULL CHECK (char_length(rationale) <= 4000),
    artifact_key TEXT NOT NULL,
    previous_state JSONB NOT NULL,
    new_state JSONB NOT NULL,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE INDEX human_action_decisions_agent ON human_action_decisions
    (tenant_id, created_at, id);
