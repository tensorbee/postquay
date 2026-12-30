-- Server schema 017. Sign in with a name and password.
--
-- A password is another way to do what a passkey does: open a browser that may
-- change things and approve one deletion. It belongs to one person in one
-- organisation, so an administrator of another organisation can never set it.
-- Only an Argon2id hash with its own random salt is stored.
--
-- A web session with strong = 1 and no passkey_id was opened by the password.

CREATE TABLE passwords (
    org_id TEXT NOT NULL REFERENCES organisations(org_id),
    account_id TEXT NOT NULL REFERENCES accounts(account_id),
    hash TEXT NOT NULL,
    changed_at TEXT NOT NULL,
    PRIMARY KEY (org_id, account_id)
) STRICT;
CREATE INDEX passwords_by_account ON passwords (account_id);

-- An approval can now be given with the password.
DROP INDEX approvals_by_digest;
ALTER TABLE approvals RENAME TO approvals_v16;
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
    method TEXT CHECK(method IS NULL OR method IN ('passkey', 'password', 'server')),
    approved_at TEXT,
    used_at TEXT
) STRICT;INSERT INTO approvals SELECT * FROM approvals_v16;
DROP TABLE approvals_v16;
CREATE INDEX approvals_by_digest ON approvals (account_id, digest, expires_at);

-- The activity log gains the two password actions.
DROP INDEX org_audit_by_org;
ALTER TABLE org_audit RENAME TO org_audit_v16;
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
        'password_set',
        'password_change',
        'action_approve',
        'organisation_rename'
    )),
    target_account_id TEXT,
    target_device_id TEXT,
    created_at TEXT NOT NULL
) STRICT;INSERT INTO org_audit SELECT * FROM org_audit_v16;
DROP TABLE org_audit_v16;
CREATE INDEX org_audit_by_org ON org_audit (org_id, created_at);
