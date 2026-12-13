-- Provider-verified email belongs to the immutable signed-in user. A login
-- refreshes this snapshot; an address is never inferred from a GitHub profile.
ALTER TABLE identities
    ADD CONSTRAINT identities_user_provider_subject UNIQUE (user_id, provider, subject);

CREATE TABLE user_email_contacts (
    user_id UUID PRIMARY KEY REFERENCES users(id) ON DELETE CASCADE,
    email TEXT NOT NULL,
    provider TEXT NOT NULL CHECK (provider = 'github'),
    provider_subject TEXT NOT NULL,
    verified_at TIMESTAMPTZ NOT NULL,
    updated_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    UNIQUE (provider, provider_subject),
    FOREIGN KEY (user_id, provider, provider_subject)
        REFERENCES identities (user_id, provider, subject)
);

-- A user can remove their contact without the next login restoring it.
-- Re-enabling requires an explicit owner action and a fresh GitHub login.
CREATE TABLE user_email_opt_outs (
    user_id UUID PRIMARY KEY REFERENCES users(id) ON DELETE CASCADE,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now()
);

-- A missing row means Autopilot with the active organization owner as the
-- convenient default recipient. The current membership is checked at use.
CREATE TABLE tenant_notification_settings (
    tenant_id UUID PRIMARY KEY REFERENCES tenants(id) ON DELETE CASCADE,
    mode TEXT NOT NULL DEFAULT 'autopilot' CHECK (mode IN ('autopilot', 'hands_on')),
    primary_user_id UUID REFERENCES users(id),
    updated_by UUID NOT NULL REFERENCES users(id),
    updated_at TIMESTAMPTZ NOT NULL DEFAULT now()
);

-- Keep old and new values without storing email addresses in audit records.
CREATE TABLE tenant_notification_settings_history (
    id UUID PRIMARY KEY,
    tenant_id UUID NOT NULL REFERENCES tenants(id) ON DELETE CASCADE,
    old_mode TEXT NOT NULL CHECK (old_mode IN ('autopilot', 'hands_on')),
    new_mode TEXT NOT NULL CHECK (new_mode IN ('autopilot', 'hands_on')),
    old_primary_user_id UUID REFERENCES users(id),
    new_primary_user_id UUID REFERENCES users(id),
    actor_user_id UUID NOT NULL REFERENCES users(id),
    changed_at TIMESTAMPTZ NOT NULL DEFAULT now()
);

CREATE INDEX idx_tenant_notification_settings_history
    ON tenant_notification_settings_history (tenant_id, changed_at DESC);
