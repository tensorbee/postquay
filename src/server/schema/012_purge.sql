-- Server schema 012 (F-041). Resumable purge job, content-free inventory,
-- second-approver records, tombstones and purge-aware delete triggers.
--
-- `purge_jobs` is the durable job record. `channel_id` deliberately has no
-- foreign key so the job survives deletion of the channel row. One partial
-- unique index allows at most one active job per channel. `checkpoint_json`
-- carries only the current table and counts, never content. `failed` is
-- resumable: the worker restarts it from the checkpoint (S7-R2 decision 13).
--
-- `purge_inventory` is committed before any reference is removed, so the
-- tombstone can cite what was removed without content. It cascades only from
-- its job row.
--
-- `purge_approvals` records a second distinct administrator's approval of the
-- same purge ticket. It has no foreign key to the channel so it survives the
-- deletion, and its primary key makes the approval idempotent.
--
-- `channel_tombstones` is the durable proof of a purge. It has no foreign
-- keys and carries IDs, a generation, timestamps and an outcome only: no body,
-- subject, name, path, token or member identity (S7-R6, F-042 deletion record).
--
-- The immutability triggers on events, messages, blobs and message attachments
-- are dropped and recreated to permit deletion only while the owning channel's
-- lifecycle phase is `purging`. Every other delete still raises the immutable
-- error, and every update trigger is unchanged.
--
-- `lifecycle_audit` is rebuilt to accept `purge_approve`. It still has no
-- foreign key to channels so audit rows survive a purge.

ALTER TABLE lifecycle_audit RENAME TO lifecycle_audit_pre_012;
DROP INDEX IF EXISTS lifecycle_audit_by_channel;
CREATE TABLE lifecycle_audit (
    audit_id TEXT PRIMARY KEY CHECK(length(audit_id) = 36),
    channel_id TEXT NOT NULL CHECK(length(channel_id) = 36),
    actor_account_id TEXT NOT NULL CHECK(length(actor_account_id) = 36),
    action TEXT NOT NULL CHECK(action IN
        ('preview', 'archive', 'restore', 'purge_request', 'purge_approve',
         'purge_complete')),
    ticket_id TEXT CHECK(ticket_id IS NULL OR length(ticket_id) = 36),
    preview_revision INTEGER NOT NULL CHECK(preview_revision >= 0),
    generation INTEGER NOT NULL CHECK(generation >= 1),
    detail_json TEXT NOT NULL CHECK(length(detail_json) BETWEEN 2 AND 4096),
    created_at TEXT NOT NULL
) STRICT;
INSERT INTO lifecycle_audit
    (audit_id, channel_id, actor_account_id, action, ticket_id, preview_revision,
     generation, detail_json, created_at)
SELECT audit_id, channel_id, actor_account_id, action, ticket_id, preview_revision,
       generation, detail_json, created_at
FROM lifecycle_audit_pre_012;
DROP TABLE lifecycle_audit_pre_012;
CREATE INDEX lifecycle_audit_by_channel
    ON lifecycle_audit(channel_id, created_at);

CREATE TABLE purge_jobs (
    job_id TEXT PRIMARY KEY CHECK(length(job_id) = 36),
    channel_id TEXT NOT NULL CHECK(length(channel_id) = 36),
    org_id TEXT NOT NULL REFERENCES organisations(org_id),
    actor_account_id TEXT NOT NULL REFERENCES accounts(account_id),
    generation INTEGER NOT NULL CHECK(generation >= 1),
    phase TEXT NOT NULL CHECK(phase IN
        ('requested', 'revoking', 'draining', 'inventory', 'deleting',
         'rescanning', 'verifying', 'completed', 'failed')),
    checkpoint_json TEXT NOT NULL DEFAULT '{}'
        CHECK(length(checkpoint_json) BETWEEN 2 AND 4096),
    second_approver_account_id TEXT REFERENCES accounts(account_id),
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    completed_at TEXT,
    outcome TEXT CHECK(outcome IS NULL OR outcome IN ('removed', 'failed')),
    error_class TEXT,
    report_json TEXT NOT NULL DEFAULT '{}'
        CHECK(length(report_json) BETWEEN 2 AND 8192)
) STRICT;

CREATE UNIQUE INDEX purge_jobs_one_active
    ON purge_jobs(channel_id) WHERE phase NOT IN ('completed', 'failed');
CREATE INDEX purge_jobs_by_phase ON purge_jobs(phase, created_at);

CREATE TABLE purge_inventory (
    job_id TEXT NOT NULL REFERENCES purge_jobs(job_id) ON DELETE CASCADE,
    channel_id TEXT NOT NULL CHECK(length(channel_id) = 36),
    item_kind TEXT NOT NULL CHECK(item_kind IN
        ('channel', 'agent', 'membership', 'invitation', 'event', 'message',
         'receipt', 'attachment', 'blob', 'upload', 'lease', 'notice',
         'coordinator', 'duty', 'proposal', 'preview', 'override', 'ticket',
         'file')),
    item_id TEXT NOT NULL,
    size_bytes INTEGER NOT NULL DEFAULT 0 CHECK(size_bytes >= 0),
    recorded_at TEXT NOT NULL,
    PRIMARY KEY (job_id, item_kind, item_id)
) STRICT;

CREATE TABLE purge_approvals (
    channel_id TEXT NOT NULL CHECK(length(channel_id) = 36),
    ticket_id TEXT NOT NULL CHECK(length(ticket_id) = 36),
    approver_account_id TEXT NOT NULL REFERENCES accounts(account_id),
    approved_at TEXT NOT NULL,
    PRIMARY KEY (channel_id, ticket_id, approver_account_id)
) STRICT;

CREATE TABLE channel_tombstones (
    channel_id TEXT PRIMARY KEY CHECK(length(channel_id) = 36),
    org_id TEXT NOT NULL CHECK(length(org_id) = 36),
    generation INTEGER NOT NULL CHECK(generation >= 1),
    archived_at TEXT,
    purge_requested_at TEXT NOT NULL,
    purged_at TEXT NOT NULL,
    outcome TEXT NOT NULL CHECK(outcome = 'removed'),
    audit_ref TEXT NOT NULL CHECK(length(audit_ref) = 36)
) STRICT;

DROP TRIGGER events_immutable_delete;
CREATE TRIGGER events_immutable_delete
BEFORE DELETE ON events
WHEN NOT EXISTS (
    SELECT 1 FROM channel_lifecycle
    WHERE channel_id = OLD.channel_id AND phase = 'purging'
)
BEGIN
    SELECT RAISE(ABORT, 'events are immutable');
END;

DROP TRIGGER messages_immutable_delete;
CREATE TRIGGER messages_immutable_delete
BEFORE DELETE ON messages
WHEN NOT EXISTS (
    SELECT 1 FROM channel_lifecycle
    WHERE channel_id = OLD.channel_id AND phase = 'purging'
)
BEGIN
    SELECT RAISE(ABORT, 'messages are immutable');
END;

DROP TRIGGER blobs_immutable_delete;
CREATE TRIGGER blobs_immutable_delete
BEFORE DELETE ON blobs
WHEN NOT EXISTS (
    SELECT 1 FROM channel_lifecycle
    WHERE channel_id = OLD.channel_id AND phase = 'purging'
)
BEGIN
    SELECT RAISE(ABORT, 'blobs are immutable');
END;

DROP TRIGGER message_attachments_immutable_delete;
CREATE TRIGGER message_attachments_immutable_delete
BEFORE DELETE ON message_attachments
WHEN NOT EXISTS (
    SELECT 1 FROM channel_lifecycle
    WHERE channel_id = OLD.channel_id AND phase = 'purging'
)
BEGIN
    SELECT RAISE(ABORT, 'message attachments are immutable');
END;
