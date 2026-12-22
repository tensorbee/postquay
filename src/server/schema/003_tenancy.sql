-- Server schema 003 (F-020). Organisation membership, device grants and audit.
--
-- Every authenticated session pins exactly one organisation. A membership
-- records the role (admin or member) and kind (human or workload) of one
-- account in one organisation. A device organisation grant approves one
-- enrolled device for one organisation; re-granting reactivates the row and
-- revocation history is kept in org_audit. Audit rows are content-free: they
-- carry IDs and an action, never tokens or secrets.
--
-- The credential tables are recreated with a mandatory org_id. All pre-003
-- credentials are dropped, so every client signs in once again.

CREATE TABLE org_memberships (
    org_id TEXT NOT NULL REFERENCES organisations(org_id),
    account_id TEXT NOT NULL REFERENCES accounts(account_id),
    role TEXT NOT NULL CHECK(role IN ('admin', 'member')),
    kind TEXT NOT NULL CHECK(kind IN ('human', 'workload')),
    state TEXT NOT NULL CHECK(state IN ('active', 'disabled', 'removed')),
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    PRIMARY KEY (org_id, account_id)
) STRICT;

-- Fast count of the organisation's active human administrators.
CREATE INDEX active_human_admins ON org_memberships (org_id)
    WHERE state = 'active' AND role = 'admin' AND kind = 'human';

CREATE TABLE device_org_grants (
    grant_id TEXT PRIMARY KEY CHECK(length(grant_id) = 36),
    device_id TEXT NOT NULL REFERENCES devices(device_id),
    org_id TEXT NOT NULL REFERENCES organisations(org_id),
    account_id TEXT NOT NULL REFERENCES accounts(account_id),
    state TEXT NOT NULL CHECK(state IN ('active', 'revoked')),
    created_at TEXT NOT NULL,
    revoked_at TEXT,
    revoked_by_account_id TEXT REFERENCES accounts(account_id)
) STRICT;

-- At most one active grant per device and organisation. Re-granting updates
-- the existing row instead of inserting a second one.
CREATE UNIQUE INDEX device_org_grant_active ON device_org_grants (device_id, org_id)
    WHERE state = 'active';
CREATE INDEX device_org_grants_by_org ON device_org_grants (org_id, state);

CREATE TABLE org_audit (
    audit_id TEXT PRIMARY KEY CHECK(length(audit_id) = 36),
    org_id TEXT NOT NULL REFERENCES organisations(org_id),
    actor_account_id TEXT NOT NULL REFERENCES accounts(account_id),
    action TEXT NOT NULL CHECK(action IN (
        'bootstrap_admin',
        'member_add',
        'role_change',
        'member_disable',
        'member_remove',
        'device_grant',
        'device_revoke'
    )),
    target_account_id TEXT,
    target_device_id TEXT,
    created_at TEXT NOT NULL
) STRICT;

CREATE INDEX org_audit_by_org ON org_audit (org_id, created_at);

-- F-020 pins an organisation on every credential. The org-less F-019 rows are
-- dropped on upgrade and every client signs in again.
DROP TABLE access_tokens;
DROP TABLE refresh_credentials;

CREATE TABLE refresh_credentials (
    grant_id TEXT PRIMARY KEY CHECK(length(grant_id) = 36),
    device_id TEXT NOT NULL REFERENCES devices(device_id),
    account_id TEXT NOT NULL REFERENCES accounts(account_id),
    org_id TEXT NOT NULL REFERENCES organisations(org_id),
    refresh_hash BLOB NOT NULL CHECK(length(refresh_hash) = 32) UNIQUE,
    issued_at TEXT NOT NULL,
    expires_at TEXT NOT NULL,
    consumed_at TEXT,
    revoked_at TEXT,
    replaced_by TEXT
) STRICT;

CREATE TABLE access_tokens (
    token_hash BLOB PRIMARY KEY CHECK(length(token_hash) = 32),
    account_id TEXT NOT NULL,
    device_id TEXT NOT NULL,
    grant_id TEXT NOT NULL,
    org_id TEXT NOT NULL REFERENCES organisations(org_id),
    issued_at TEXT NOT NULL,
    expires_at TEXT NOT NULL,
    revoked_at TEXT
) STRICT;

CREATE INDEX refresh_by_device ON refresh_credentials (device_id, org_id, revoked_at);
CREATE INDEX access_by_device ON access_tokens (device_id, org_id, expires_at);
