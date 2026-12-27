-- Server schema 016 (F-066). Keys, invites, passkeys and browser sessions.
--
-- The server issues its own credentials; OpenID sign-in is gone. New accounts
-- use issuer 'local' and a short unique handle as the subject. Existing
-- accounts, memberships and message authorship do not change, but every
-- credential issued through OpenID ends here: an operator invites those people
-- again with `postquay server invite`.
--
-- Codes and keys are stored only as SHA-256 hashes. A NULL creator or actor
-- means the operator used the command line on the server itself.

CREATE TABLE server_settings (
    name TEXT PRIMARY KEY CHECK(name IN ('public_origin')),
    value TEXT NOT NULL,
    updated_at TEXT NOT NULL
) STRICT;

-- One link sent to one person. Connecting a computer and creating the first
-- passkey each use it once, so opening the link never uses it up. Once it has
-- connected a computer it can create a passkey for only a few minutes more.
CREATE TABLE invites (
    invite_id TEXT PRIMARY KEY CHECK(length(invite_id) = 36),
    org_id TEXT NOT NULL REFERENCES organisations(org_id),
    account_id TEXT NOT NULL REFERENCES accounts(account_id),
    purpose TEXT NOT NULL CHECK(purpose IN ('person', 'computer', 'passkey')),
    code_hash BLOB NOT NULL CHECK(length(code_hash) = 32) UNIQUE,
    created_at TEXT NOT NULL,
    created_by_account_id TEXT REFERENCES accounts(account_id),
    expires_at TEXT NOT NULL,
    connected_at TEXT,
    passkey_at TEXT,
    revoked_at TEXT
) STRICT;
CREATE INDEX invites_by_account ON invites (org_id, account_id, expires_at);

-- Keys for scripts. Each one is tied to a device row, so revoking the device
-- also ends the key. A person's own computer holds a rotating refresh
-- credential instead and never appears here.
CREATE TABLE script_keys (
    key_id TEXT PRIMARY KEY CHECK(length(key_id) = 36),
    org_id TEXT NOT NULL REFERENCES organisations(org_id),
    account_id TEXT NOT NULL REFERENCES accounts(account_id),
    device_id TEXT NOT NULL REFERENCES devices(device_id),
    label TEXT NOT NULL,
    key_hash BLOB NOT NULL CHECK(length(key_hash) = 32) UNIQUE,
    created_at TEXT NOT NULL,
    created_by_account_id TEXT REFERENCES accounts(account_id),
    expires_at TEXT NOT NULL,
    last_used_at TEXT,
    revoked_at TEXT
) STRICT;
CREATE INDEX script_keys_by_org ON script_keys (org_id, created_at);
CREATE INDEX script_keys_by_device ON script_keys (device_id);

-- A passkey belongs to one person in one organisation, so an administrator of
-- another organisation can never add, replace or use it.
CREATE TABLE passkeys (
    passkey_id TEXT PRIMARY KEY CHECK(length(passkey_id) = 36),
    org_id TEXT NOT NULL REFERENCES organisations(org_id),
    account_id TEXT NOT NULL REFERENCES accounts(account_id),
    credential_id BLOB NOT NULL UNIQUE,
    algorithm INTEGER NOT NULL CHECK(algorithm IN (-7, -257)),
    public_key BLOB NOT NULL,
    sign_count INTEGER NOT NULL DEFAULT 0,
    label TEXT NOT NULL,
    created_at TEXT NOT NULL,
    last_used_at TEXT
) STRICT;
CREATE INDEX passkeys_by_account ON passkeys (account_id, org_id);

-- A short-lived random value the browser's passkey signs exactly once.
CREATE TABLE passkey_challenges (
    challenge_hash BLOB PRIMARY KEY CHECK(length(challenge_hash) = 32),
    purpose TEXT NOT NULL CHECK(purpose IN ('register', 'sign_in', 'approve')),
    account_id TEXT REFERENCES accounts(account_id),
    subject TEXT,
    expires_at TEXT NOT NULL
) STRICT;

-- One browser. `strong` is 1 only after a passkey; a session opened from the
-- command line cannot approve a deletion or add a passkey. Removing a passkey
-- ends every session it opened.
CREATE TABLE web_sessions (
    session_hash BLOB PRIMARY KEY CHECK(length(session_hash) = 32),
    csrf_hash BLOB NOT NULL CHECK(length(csrf_hash) = 32),
    org_id TEXT NOT NULL REFERENCES organisations(org_id),
    account_id TEXT NOT NULL REFERENCES accounts(account_id),
    device_id TEXT NOT NULL REFERENCES devices(device_id),
    strong INTEGER NOT NULL CHECK(strong IN (0, 1)),
    passkey_id TEXT,
    created_at TEXT NOT NULL,
    last_seen_at TEXT NOT NULL,
    expires_at TEXT NOT NULL,
    revoked_at TEXT
) STRICT;
CREATE INDEX web_sessions_by_account ON web_sessions (account_id, org_id);
CREATE INDEX web_sessions_by_device ON web_sessions (device_id);

-- The one-time link `postquay web` opens. It lasts 60 seconds.
CREATE TABLE web_links (
    code_hash BLOB PRIMARY KEY CHECK(length(code_hash) = 32),
    org_id TEXT NOT NULL REFERENCES organisations(org_id),
    account_id TEXT NOT NULL REFERENCES accounts(account_id),
    device_id TEXT NOT NULL REFERENCES devices(device_id),
    expires_at TEXT NOT NULL
) STRICT;

-- One deletion waiting for a person, or approved with a passkey or on the
-- server. The digest ties it to exactly what was asked; it is spent once.
CREATE TABLE approvals (
    approval_id TEXT PRIMARY KEY CHECK(length(approval_id) = 36),
    org_id TEXT NOT NULL REFERENCES organisations(org_id),
    account_id TEXT NOT NULL REFERENCES accounts(account_id),
    channel_id TEXT NOT NULL CHECK(length(channel_id) = 36),
    action TEXT NOT NULL CHECK(action IN (
        'archive', 'purge', 'purge_approve', 'trim', 'retention_policy'
    )),
    ticket_id TEXT,
    digest TEXT NOT NULL,
    summary_json TEXT NOT NULL,
    created_at TEXT NOT NULL,
    expires_at TEXT NOT NULL,
    method TEXT CHECK(method IS NULL OR method IN ('passkey', 'server')),
    approved_at TEXT,
    used_at TEXT
) STRICT;
CREATE INDEX approvals_by_digest ON approvals (account_id, digest, expires_at);

-- A credential issued from a script key never outlives that key.
ALTER TABLE refresh_credentials ADD COLUMN key_id TEXT REFERENCES script_keys(key_id);

UPDATE refresh_credentials
   SET revoked_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now') WHERE revoked_at IS NULL;
UPDATE access_tokens
   SET revoked_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now') WHERE revoked_at IS NULL;

-- The activity log gains the new actions and an operator without an account.
ALTER TABLE org_audit RENAME TO org_audit_v3;
DROP INDEX org_audit_by_org;
CREATE TABLE org_audit (
    audit_id TEXT PRIMARY KEY CHECK(length(audit_id) = 36),
    org_id TEXT NOT NULL REFERENCES organisations(org_id),
    actor_account_id TEXT REFERENCES accounts(account_id),
    action TEXT NOT NULL CHECK(action IN (
        'bootstrap_admin',
        'member_add',
        'role_change',
        'member_disable',
        'member_enable',
        'member_remove',
        'device_grant',
        'device_revoke',
        'invite_create',
        'key_create',
        'passkey_add',
        'passkey_remove',
        'passkey_reset',
        'action_approve',
        'organisation_rename'
    )),
    target_account_id TEXT,
    target_device_id TEXT,
    created_at TEXT NOT NULL
) STRICT;
INSERT INTO org_audit SELECT * FROM org_audit_v3;
DROP TABLE org_audit_v3;
CREATE INDEX org_audit_by_org ON org_audit (org_id, created_at);

DROP TABLE exchanged_id_tokens;
