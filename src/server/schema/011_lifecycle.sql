-- Server schema 011 (F-040). Archive, restore and generation fencing.
--
-- `channel_lifecycle` is the durable phase of one channel. Every channel has a
-- row: open channels are `open`; channels that were archived before this
-- migration are backfilled as `archived` with their creation time and a
-- seven-day restore deadline. `archived_generation` records the generation at
-- the moment of archive so an operator can reason about frozen history.
-- `preview_revision` advances by one for every preview, so a ticket binds the
-- exact preview it was issued from. `purging` is reserved for F-041. `purged`
-- is deliberately absent from the CHECK: S7-R9 makes the tombstone the durable
-- record and the F-041 job deletes the lifecycle row with the channel row.
--
-- `lifecycle_tickets` is a short-lived, actor-bound, one-use action ticket. It
-- binds the channel, actor account, action, generation and preview revision, so
-- a stale or reused preview can never archive a channel after it changed. The
-- ticket expires after five minutes and `consumed_at` makes it one-use.
--
-- `lifecycle_audit` records every lifecycle decision with IDs, integers and
-- state words only. It intentionally has no foreign key to `channels` so a
-- purge can keep the content-free audit row after the channel row is deleted.
--
-- `refresh_credentials.authenticated_at` is the OIDC exchange time. Refresh
-- rotation copies it, so token rotation never counts as a fresh sign-in. Rows
-- that predate this migration read '' and must sign in again (S7-R3).

CREATE TABLE channel_lifecycle (
    channel_id TEXT PRIMARY KEY REFERENCES channels(channel_id) ON DELETE CASCADE,
    phase TEXT NOT NULL CHECK(phase IN ('open', 'archived', 'purging')),
    archived_at TEXT,
    restore_deadline TEXT,
    purge_started_at TEXT,
    purged_at TEXT,
    archived_generation INTEGER CHECK(archived_generation IS NULL OR archived_generation >= 1),
    preview_revision INTEGER NOT NULL DEFAULT 0 CHECK(preview_revision >= 0),
    updated_at TEXT NOT NULL,
    updated_by_account_id TEXT REFERENCES accounts(account_id)
) STRICT;

INSERT INTO channel_lifecycle
    (channel_id, phase, archived_at, restore_deadline, archived_generation,
     preview_revision, updated_at, updated_by_account_id)
SELECT channel_id,
       CASE WHEN state = 'archived' THEN 'archived' ELSE 'open' END,
       CASE WHEN state = 'archived' THEN created_at ELSE NULL END,
       CASE WHEN state = 'archived'
            THEN strftime('%Y-%m-%dT%H:%M:%fZ', created_at, '+7 days')
            ELSE NULL END,
       CASE WHEN state = 'archived' THEN generation ELSE NULL END,
       0,
       created_at,
       NULL
FROM channels;

CREATE TABLE lifecycle_tickets (
    ticket_id TEXT PRIMARY KEY CHECK(length(ticket_id) = 36),
    channel_id TEXT NOT NULL REFERENCES channels(channel_id) ON DELETE CASCADE,
    actor_account_id TEXT NOT NULL REFERENCES accounts(account_id),
    action TEXT NOT NULL CHECK(action IN ('archive', 'restore', 'purge')),
    generation INTEGER NOT NULL CHECK(generation >= 1),
    preview_revision INTEGER NOT NULL CHECK(preview_revision >= 0),
    created_at TEXT NOT NULL,
    expires_at TEXT NOT NULL,
    consumed_at TEXT
) STRICT;

CREATE INDEX lifecycle_tickets_by_actor
    ON lifecycle_tickets(channel_id, actor_account_id, created_at);
CREATE INDEX lifecycle_tickets_by_expiry
    ON lifecycle_tickets(expires_at);

CREATE TABLE lifecycle_audit (
    audit_id TEXT PRIMARY KEY CHECK(length(audit_id) = 36),
    channel_id TEXT NOT NULL CHECK(length(channel_id) = 36),
    actor_account_id TEXT NOT NULL CHECK(length(actor_account_id) = 36),
    action TEXT NOT NULL CHECK(action IN
        ('preview', 'archive', 'restore', 'purge_request', 'purge_complete')),
    ticket_id TEXT CHECK(ticket_id IS NULL OR length(ticket_id) = 36),
    preview_revision INTEGER NOT NULL CHECK(preview_revision >= 0),
    generation INTEGER NOT NULL CHECK(generation >= 1),
    detail_json TEXT NOT NULL CHECK(length(detail_json) BETWEEN 2 AND 4096),
    created_at TEXT NOT NULL
) STRICT;

CREATE INDEX lifecycle_audit_by_channel
    ON lifecycle_audit(channel_id, created_at);

ALTER TABLE refresh_credentials
    ADD COLUMN authenticated_at TEXT NOT NULL DEFAULT '';
