-- Server schema 25: add unpredicated device_org_grants lookup index (ARCH47-001),
-- active script_keys org index (ARCH47-002), browser-auth expiry/lookup indexes
-- on web_sessions, passkey_challenges, and web_links (ARCH47-003), and partial
-- open agent_sessions indexes for device/account revocation (4SS47-001).

CREATE INDEX device_org_grants_by_device
    ON device_org_grants (device_id, org_id);

CREATE INDEX script_keys_active_by_org
    ON script_keys (org_id, created_at DESC, key_id)
    WHERE revoked_at IS NULL;

CREATE INDEX web_sessions_by_expiry
    ON web_sessions (expires_at);

CREATE INDEX passkey_challenges_by_expiry
    ON passkey_challenges (expires_at);

CREATE INDEX passkey_challenges_by_account
    ON passkey_challenges (account_id);

CREATE INDEX web_links_by_expiry
    ON web_links (expires_at);

CREATE INDEX web_links_by_device
    ON web_links (device_id, org_id);

CREATE INDEX web_links_by_account
    ON web_links (org_id, account_id);

CREATE INDEX agent_sessions_open_by_device
    ON agent_sessions (org_id, device_id)
    WHERE ended_at IS NULL AND revoked_at IS NULL;

CREATE INDEX agent_sessions_open_by_account
    ON agent_sessions (org_id, account_id)
    WHERE ended_at IS NULL AND revoked_at IS NULL;
