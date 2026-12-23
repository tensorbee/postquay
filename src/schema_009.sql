-- Postquay journal schema 9 (F-029). Resumable upload and download progress.
--
-- `upload_progress` is the durable client-side offset of every manifest entry
-- of a remote send. The reservation lives on the server; this table records the
-- `upload_id`, the staged spool copy, the manifest content and the last
-- acknowledged offset so a restart, a broken link or a resubmit of a held draft
-- resumes from the durable offset instead of re-sending the file.
--
-- The row is keyed by the operation and manifest index, mirroring the server's
-- idempotency key. `state` follows the server's upload states plus the client's
-- `failed`/`cancelled`/`expired` settlements; the spool file is kept while the
-- outbox row is queued, uploading or uncertain or the draft is held, and is
-- deleted on accept, discard, failure or expiry (S5-R4).
--
-- `message_attachments.download_offset` records the bytes already written to the
-- cache temp file so an interrupted download resumes with Range. The temp file
-- length is the physical truth; the column is informational and is reset when a
-- download restarts.

CREATE TABLE upload_progress (
    channel_id TEXT NOT NULL REFERENCES channels(channel_id) ON DELETE CASCADE,
    sender_agent_id TEXT NOT NULL,
    operation_id TEXT NOT NULL CHECK(length(operation_id) = 36),
    manifest_index INTEGER NOT NULL CHECK(manifest_index >= 1),
    upload_id TEXT CHECK(upload_id IS NULL OR length(upload_id) = 36),
    spool_id TEXT NOT NULL REFERENCES spool_files(spool_id) ON DELETE CASCADE,
    name TEXT NOT NULL CHECK(length(name) BETWEEN 1 AND 255),
    size_bytes INTEGER NOT NULL CHECK(size_bytes >= 0),
    sha256 TEXT NOT NULL CHECK(length(sha256) = 64),
    offset INTEGER NOT NULL DEFAULT 0
        CHECK(offset >= 0 AND offset <= size_bytes),
    state TEXT NOT NULL CHECK(state IN
        ('reserved','uploading','complete','failed','cancelled','expired')),
    expires_at TEXT,
    updated_at TEXT NOT NULL,
    PRIMARY KEY (channel_id, sender_agent_id, operation_id, manifest_index),
    UNIQUE (upload_id)
) STRICT;

CREATE INDEX upload_progress_by_operation
    ON upload_progress(channel_id, sender_agent_id, operation_id);

ALTER TABLE message_attachments ADD COLUMN download_offset INTEGER NOT NULL DEFAULT 0
    CHECK(download_offset >= 0);
