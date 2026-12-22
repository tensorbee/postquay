-- Server schema 002 (F-019). Sign-in, devices and opaque credentials.
--
-- Accounts are keyed by the verified (issuer, subject) pair. A device belongs
-- to one account and carries the suggested hostname label. Refresh credentials
-- and access tokens are stored only as SHA-256 hashes. Exchanged ID tokens are
-- recorded so a compact ID token can never be redeemed twice. F-019 has no
-- organisation column; F-020 migration 003 recreates the credential tables
-- with a mandatory org_id and drops these org-less credentials.

CREATE TABLE accounts (
    account_id TEXT PRIMARY KEY CHECK(length(account_id) = 36),
    issuer TEXT NOT NULL,
    subject TEXT NOT NULL,
    username TEXT,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    UNIQUE (issuer, subject)
) STRICT;

CREATE TABLE devices (
    device_id TEXT PRIMARY KEY CHECK(length(device_id) = 36),
    account_id TEXT NOT NULL REFERENCES accounts(account_id),
    hostname_label TEXT NOT NULL,
    platform TEXT,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    last_seen_at TEXT NOT NULL,
    revoked_at TEXT
) STRICT;

CREATE TABLE refresh_credentials (
    grant_id TEXT PRIMARY KEY CHECK(length(grant_id) = 36),
    device_id TEXT NOT NULL REFERENCES devices(device_id),
    account_id TEXT NOT NULL REFERENCES accounts(account_id),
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
    issued_at TEXT NOT NULL,
    expires_at TEXT NOT NULL,
    revoked_at TEXT
) STRICT;

CREATE TABLE exchanged_id_tokens (
    token_hash BLOB PRIMARY KEY CHECK(length(token_hash) = 32),
    expires_at TEXT NOT NULL
) STRICT;

CREATE INDEX accounts_by_subject ON accounts (issuer, subject);
CREATE INDEX devices_by_account ON devices (account_id);
CREATE INDEX refresh_by_device ON refresh_credentials (device_id, revoked_at);
CREATE INDEX access_by_device ON access_tokens (device_id, expires_at);
