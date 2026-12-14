-- An attempt is committed before contacting Coder so a crash after an
-- accepted send forces marker reconciliation on the next try.
CREATE TABLE runtime_chat_send_attempts (
    coder_chat_id TEXT NOT NULL REFERENCES runtime_chats(coder_chat_id) ON DELETE CASCADE,
    message_key TEXT NOT NULL,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (coder_chat_id, message_key)
);

-- Preserve the boundary for messages the previous Manager could have sent
-- without leaving a receipt or an attempt record.
CREATE TABLE runtime_chat_send_cutover (
    singleton BOOLEAN PRIMARY KEY DEFAULT TRUE CHECK (singleton),
    activated_at TIMESTAMPTZ NOT NULL DEFAULT now()
);
INSERT INTO runtime_chat_send_cutover(singleton) VALUES (TRUE);
