-- Server schema 013 (F-044). Retention revision, preview tickets, audit and
-- the missing messages(channel_id, thread_id) index.
--
-- `channel_retention` carries the published retention revision of one channel.
-- Every channel starts at revision 0. A trim job (F-046) advances it once per
-- job; a preview only reads it, so a preview ticket binds the revision it was
-- issued from. `last_job_id` and `last_trim_at` are content-free pointers to
-- the latest job (F-046 fills them). The trigger keeps a row for every channel
-- created after this migration.
--
-- `retention_previews` is a one-use, actor-bound, fifteen-minute preview
-- ticket. It stores the cutoff, high-water sequence, generation, retention
-- revision, a 64-character digest of the eligible thread IDs and a bounded
-- counts JSON. It never stores a message ID, body, subject, name, label, path
-- or token. F-046 recomputes the candidate set and compares the digest
-- (`stale_preview` with `reason:"candidate_changed"` on a mismatch).
--
-- `retention_audit` records every retention decision with IDs, integers and
-- state words only. It deliberately has no foreign key to `channels` so audit
-- rows survive a purge, like `lifecycle_audit`. The policy actions stay
-- reserved for F-048.
--
-- `messages_by_thread` is the S07 residual gap: eligibility and retirement scan
-- whole threads, so the composite index is added here.

CREATE TABLE channel_retention (
    channel_id TEXT PRIMARY KEY REFERENCES channels(channel_id) ON DELETE CASCADE,
    revision INTEGER NOT NULL DEFAULT 0 CHECK(revision >= 0),
    last_job_id TEXT,
    last_trim_at TEXT,
    updated_at TEXT NOT NULL
) STRICT;

INSERT INTO channel_retention
    (channel_id, revision, last_job_id, last_trim_at, updated_at)
SELECT channel_id, 0, NULL, NULL, created_at FROM channels;

CREATE TRIGGER channels_retention_row
AFTER INSERT ON channels
BEGIN
    INSERT INTO channel_retention
        (channel_id, revision, last_job_id, last_trim_at, updated_at)
    VALUES (NEW.channel_id, 0, NULL, NULL, NEW.created_at);
END;

CREATE TABLE retention_previews (
    preview_id TEXT PRIMARY KEY CHECK(length(preview_id) = 36),
    channel_id TEXT NOT NULL REFERENCES channels(channel_id) ON DELETE CASCADE,
    actor_account_id TEXT NOT NULL REFERENCES accounts(account_id),
    scope TEXT NOT NULL CHECK(scope = 'server'),
    cutoff TEXT NOT NULL,
    high_water_seq INTEGER NOT NULL CHECK(high_water_seq >= 0),
    generation INTEGER NOT NULL CHECK(generation >= 1),
    retention_revision INTEGER NOT NULL CHECK(retention_revision >= 0),
    eligible_digest TEXT NOT NULL CHECK(length(eligible_digest) = 64),
    counts_json TEXT NOT NULL CHECK(length(counts_json) BETWEEN 2 AND 4096),
    reclaimable_bytes INTEGER NOT NULL CHECK(reclaimable_bytes >= 0),
    created_at TEXT NOT NULL,
    expires_at TEXT NOT NULL,
    consumed_at TEXT
) STRICT;

CREATE INDEX retention_previews_by_actor
    ON retention_previews(channel_id, actor_account_id, created_at);
CREATE INDEX retention_previews_by_expiry
    ON retention_previews(expires_at);

CREATE TABLE retention_audit (
    audit_id TEXT PRIMARY KEY CHECK(length(audit_id) = 36),
    channel_id TEXT NOT NULL CHECK(length(channel_id) = 36),
    actor_account_id TEXT NOT NULL REFERENCES accounts(account_id),
    action TEXT NOT NULL CHECK(action IN
        ('preview', 'trim_request', 'trim_cancel', 'trim_complete', 'policy_grant',
         'policy_update', 'policy_revoke', 'policy_run', 'policy_pause')),
    detail_json TEXT NOT NULL CHECK(length(detail_json) BETWEEN 2 AND 4096),
    created_at TEXT NOT NULL
) STRICT;

CREATE INDEX retention_audit_by_channel
    ON retention_audit(channel_id, created_at);

CREATE INDEX messages_by_thread ON messages(channel_id, thread_id);
