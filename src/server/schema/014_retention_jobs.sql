-- Server schema 014 (F-046). Authorised server history trim.
--
-- `trim_jobs` is the durable, checkpointed trim job, distinct from a purge.
-- `channel_id` deliberately has no foreign key so a job survives a later purge;
-- one partial unique index allows at most one active job per channel.
-- `actor_account_id` is nullable for a `source='restore'` job. `checkpoint_json`
-- and `report_json` carry counts, IDs and state words only, never content.
--
-- `trim_items` records the whole-thread candidates copied from the preview.
-- `message_retirements` is the durable, content-free proof that one message was
-- retired: IDs, integers and a timestamp only. It has no foreign keys so a
-- record survives the deletion and a later purge tombstone supersedes it.
-- `message_retirements.retention_revision` is the revision the job publishes at
-- completion (`trim_jobs.retention_revision + 1`), never the pre-trim revision:
-- a device at revision N that asks the F-047 retirement feed for rows after N
-- must see exactly the retirements the job that moved the channel from N to
-- N+1 produced. `trim_jobs.retention_revision` keeps the pre-trim revision the
-- preview was issued from.
--
-- Every table whose foreign keys reference `messages`, `message_attachments` or
-- `blobs` was enumerated with `PRAGMA foreign_key_list` across schemas 006 to
-- 013. The treatments are:
--   (a) rebuilt here without the foreign key, because the row is content-free
--       and must survive: `message_receipts` (replay), and
--       `claim_fencing_counters` (a fencing number is never reused);
--   (b) deleted for the retired thread in this FK-safe order inside the
--       `retiring` batch: `claim_effects`, `claims`, the thread root's
--       `work_assignments`, `message_attachments`, replies then the root of
--       `messages`; and, in `reclaiming`, an owning `uploads` row is expired
--       (`state='expired'`, `blob_id=NULL`) before its `blobs` row is deleted;
--   (c) a reference that can never point at an eligible thread, or that carries
--       no foreign key at all: `messages`' self references (handled by the (b)
--       reply-before-root order), `proposal_items.item_id`,
--       `transfer_proposals.handover_ref` and `override_audit.scope_json` name
--       work IDs without a foreign key, and eligibility excludes every thread
--       named by a pending/approved proposal, a current handover reference or a
--       current override scope. The F-035 override cycle
--       (`transfer_proposals.override_id`, `override_audit.proposal_id`,
--       `transition_previews.proposal_id`) is not touched by a trim: those
--       tables are content-free and kept.
--
-- The `messages`, `message_attachments` and `blobs` delete triggers are dropped
-- and recreated. Deletion is permitted while the channel is `purging` (as in
-- 012) or, narrowly, for a message or attachment whose `thread_id` is a
-- `pending` or `retired` item of a trim job for that channel in `retiring`, and
-- for a blob while a trim job for that channel is in `reclaiming` and no
-- `message_attachments` row references it. Every update trigger and the 012
-- `events` trigger are unchanged.
--
-- Rebuilt tables keep their columns, keys, indexes, triggers and rows exactly;
-- only the foreign key to `messages` is removed. `message_receipts` keeps its
-- channel/agent foreign keys, primary key and `(channel_id, message_id)`
-- uniqueness. `claim_fencing_counters` keeps its channel foreign key and
-- primary key. Both tables have no triggers of their own.
--
-- A failed 014 leaves schema 13 intact; this file runs inside the one migration
-- transaction in src/server/migrate.rs.

CREATE TABLE trim_jobs (
    job_id TEXT PRIMARY KEY CHECK(length(job_id) = 36),
    channel_id TEXT NOT NULL CHECK(length(channel_id) = 36),
    org_id TEXT NOT NULL REFERENCES organisations(org_id),
    source TEXT NOT NULL CHECK(source IN ('operator', 'policy', 'restore')),
    actor_account_id TEXT REFERENCES accounts(account_id),
    generation INTEGER NOT NULL CHECK(generation >= 1),
    retention_revision INTEGER NOT NULL CHECK(retention_revision >= 0),
    cutoff TEXT NOT NULL,
    high_water_seq INTEGER NOT NULL CHECK(high_water_seq >= 0),
    eligible_digest TEXT NOT NULL CHECK(length(eligible_digest) = 64),
    phase TEXT NOT NULL CHECK(phase IN
        ('requested', 'retiring', 'reclaiming', 'verifying',
         'completed', 'failed', 'cancelled')),
    checkpoint_json TEXT NOT NULL DEFAULT '{}'
        CHECK(length(checkpoint_json) BETWEEN 2 AND 4096),
    counts_json TEXT NOT NULL CHECK(length(counts_json) BETWEEN 2 AND 4096),
    report_json TEXT NOT NULL DEFAULT '{}'
        CHECK(length(report_json) BETWEEN 2 AND 8192),
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    completed_at TEXT,
    outcome TEXT CHECK(outcome IS NULL OR outcome IN ('completed', 'failed', 'cancelled')),
    error_class TEXT
) STRICT;

CREATE UNIQUE INDEX trim_jobs_one_active
    ON trim_jobs(channel_id) WHERE phase NOT IN ('completed', 'failed', 'cancelled');
CREATE INDEX trim_jobs_by_phase ON trim_jobs(phase, created_at);

CREATE TABLE trim_items (
    job_id TEXT NOT NULL REFERENCES trim_jobs(job_id) ON DELETE CASCADE,
    thread_id TEXT NOT NULL CHECK(length(thread_id) = 36),
    size_bytes INTEGER NOT NULL DEFAULT 0 CHECK(size_bytes >= 0),
    state TEXT NOT NULL CHECK(state IN ('pending', 'retired', 'skipped', 'failed')),
    reason TEXT,
    PRIMARY KEY (job_id, thread_id)
) STRICT;

CREATE INDEX trim_items_by_state ON trim_items(job_id, state);

CREATE TABLE message_retirements (
    channel_id TEXT NOT NULL CHECK(length(channel_id) = 36),
    org_id TEXT NOT NULL CHECK(length(org_id) = 36),
    message_id TEXT NOT NULL CHECK(length(message_id) = 36),
    thread_id TEXT NOT NULL CHECK(length(thread_id) = 36),
    job_id TEXT NOT NULL CHECK(length(job_id) = 36),
    retention_revision INTEGER NOT NULL CHECK(retention_revision >= 0),
    retired_at TEXT NOT NULL,
    PRIMARY KEY (channel_id, message_id)
) STRICT;

CREATE INDEX message_retirements_by_thread
    ON message_retirements(channel_id, thread_id);
CREATE INDEX message_retirements_by_revision
    ON message_retirements(channel_id, retention_revision, message_id);

-- (a) Content-free receipts survive retirement. Rebuild without the foreign key
-- to `messages`; every column, key and unique index is preserved.
ALTER TABLE message_receipts RENAME TO message_receipts_pre_014;
CREATE TABLE message_receipts (
    channel_id TEXT NOT NULL REFERENCES channels(channel_id) ON DELETE CASCADE,
    sender_agent_id TEXT NOT NULL REFERENCES channel_agents(agent_id),
    operation_id TEXT NOT NULL CHECK(length(operation_id) = 36),
    digest TEXT NOT NULL CHECK(length(digest) = 64),
    message_id TEXT NOT NULL CHECK(length(message_id) = 36),
    seq INTEGER NOT NULL CHECK(seq >= 1),
    created_at TEXT NOT NULL,
    PRIMARY KEY (channel_id, sender_agent_id, operation_id),
    UNIQUE (channel_id, message_id)
) STRICT;
INSERT INTO message_receipts
    (channel_id, sender_agent_id, operation_id, digest, message_id, seq, created_at)
SELECT channel_id, sender_agent_id, operation_id, digest, message_id, seq, created_at
FROM message_receipts_pre_014;
DROP TABLE message_receipts_pre_014;

-- (a) Fencing numbers are never reused. Rebuild without the foreign key.
ALTER TABLE claim_fencing_counters RENAME TO claim_fencing_counters_pre_014;
CREATE TABLE claim_fencing_counters (
    channel_id TEXT NOT NULL REFERENCES channels(channel_id) ON DELETE CASCADE,
    message_id TEXT NOT NULL CHECK(length(message_id) = 36),
    last_fencing INTEGER NOT NULL CHECK(last_fencing >= 1),
    PRIMARY KEY (channel_id, message_id)
) STRICT;
INSERT INTO claim_fencing_counters (channel_id, message_id, last_fencing)
SELECT channel_id, message_id, last_fencing FROM claim_fencing_counters_pre_014;
DROP TABLE claim_fencing_counters_pre_014;

-- (b)/(c) Scoped delete triggers. A channel-wide active job never unlocks the
-- whole channel (S8-R7).
DROP TRIGGER messages_immutable_delete;
CREATE TRIGGER messages_immutable_delete
BEFORE DELETE ON messages
WHEN NOT EXISTS (
    SELECT 1 FROM channel_lifecycle
    WHERE channel_id = OLD.channel_id AND phase = 'purging'
)
AND NOT EXISTS (
    SELECT 1 FROM trim_items i
    JOIN trim_jobs j ON j.job_id = i.job_id
    WHERE j.channel_id = OLD.channel_id
      AND j.phase = 'retiring'
      AND i.thread_id = OLD.thread_id
      AND i.state IN ('pending', 'retired')
)
BEGIN
    SELECT RAISE(ABORT, 'messages are immutable');
END;

DROP TRIGGER message_attachments_immutable_delete;
CREATE TRIGGER message_attachments_immutable_delete
BEFORE DELETE ON message_attachments
WHEN NOT EXISTS (
    SELECT 1 FROM channel_lifecycle
    WHERE channel_id = OLD.channel_id AND phase = 'purging'
)
AND NOT EXISTS (
    SELECT 1 FROM trim_items i
    JOIN trim_jobs j ON j.job_id = i.job_id
    JOIN messages m ON m.channel_id = OLD.channel_id AND m.message_id = OLD.message_id
    WHERE j.channel_id = OLD.channel_id
      AND j.phase = 'retiring'
      AND i.thread_id = m.thread_id
      AND i.state IN ('pending', 'retired')
)
BEGIN
    SELECT RAISE(ABORT, 'message attachments are immutable');
END;

DROP TRIGGER blobs_immutable_delete;
CREATE TRIGGER blobs_immutable_delete
BEFORE DELETE ON blobs
WHEN NOT EXISTS (
    SELECT 1 FROM channel_lifecycle
    WHERE channel_id = OLD.channel_id AND phase = 'purging'
)
AND NOT (
    EXISTS (
        SELECT 1 FROM trim_jobs j
        WHERE j.channel_id = OLD.channel_id AND j.phase = 'reclaiming'
    )
    AND NOT EXISTS (
        SELECT 1 FROM message_attachments a
        WHERE a.channel_id = OLD.channel_id AND a.blob_id = OLD.blob_id
    )
)
BEGIN
    SELECT RAISE(ABORT, 'blobs are immutable');
END;
