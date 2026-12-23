-- Server schema 007 (F-029). Resumable attachment transport.
--
-- `uploads` is one row per reserved manifest entry. It carries the reservation
-- (channel, sender agent, generation, operation, message, manifest index), the
-- manifest content, the staged length in `durable_offset` and its state.
-- `state='complete'` is the only state that carries a blob reference, so a
-- reader can never see a partially staged upload as a committed attachment.
-- Expiry is sliding: every accepted chunk extends `expires_at`, so only an
-- abandoned upload expires.
--
-- `blobs` records one immutable staged file per channel. The bytes live at
-- `files/<channel_id>/<blob_id>`; the row is committed only after the rename and
-- parent fsync, so a committed reference always names a durable file.
--
-- `message_attachments` is the committed manifest of a message. It is written
-- in the same transaction as the message, its event and its receipt; readers
-- see only committed references. Attachments are stored unencrypted (S4-R7);
-- the size and digest checks bound plaintext only, and nothing here blocks
-- optional encryption later.
--
-- `blobs` and `message_attachments` are immutable, mirroring `messages`; S07
-- purge must drop and recreate the triggers under its own migration. Upload
-- rows are mutable while they are not complete and are never exposed to a
-- reader other than their owner.

CREATE TABLE uploads (
    upload_id TEXT NOT NULL CHECK(length(upload_id) = 36),
    channel_id TEXT NOT NULL REFERENCES channels(channel_id) ON DELETE CASCADE,
    sender_agent_id TEXT NOT NULL REFERENCES channel_agents(agent_id),
    generation INTEGER NOT NULL CHECK(generation >= 1),
    operation_id TEXT NOT NULL CHECK(length(operation_id) = 36),
    message_id TEXT NOT NULL CHECK(length(message_id) = 36),
    manifest_index INTEGER NOT NULL CHECK(manifest_index >= 1),
    name TEXT NOT NULL CHECK(length(name) BETWEEN 1 AND 255),
    size_bytes INTEGER NOT NULL CHECK(size_bytes >= 0),
    sha256 TEXT NOT NULL CHECK(length(sha256) = 64),
    state TEXT NOT NULL CHECK(state IN
        ('reserved','uploading','complete','cancelled','expired','failed')),
    durable_offset INTEGER NOT NULL DEFAULT 0
        CHECK(durable_offset >= 0 AND durable_offset <= size_bytes),
    blob_id TEXT REFERENCES blobs(blob_id),
    created_at TEXT NOT NULL,
    expires_at TEXT NOT NULL,
    completed_at TEXT,
    PRIMARY KEY (upload_id),
    UNIQUE (channel_id, sender_agent_id, operation_id, manifest_index),
    CHECK ((state = 'complete') = (blob_id IS NOT NULL))
) STRICT;

CREATE INDEX uploads_by_channel ON uploads(channel_id, state);
CREATE INDEX uploads_expiry ON uploads(state, expires_at);

CREATE TABLE blobs (
    blob_id TEXT NOT NULL CHECK(length(blob_id) = 36),
    channel_id TEXT NOT NULL REFERENCES channels(channel_id) ON DELETE CASCADE,
    size_bytes INTEGER NOT NULL CHECK(size_bytes >= 0),
    sha256 TEXT NOT NULL CHECK(length(sha256) = 64),
    created_at TEXT NOT NULL,
    PRIMARY KEY (blob_id),
    UNIQUE (channel_id, blob_id)
) STRICT;

CREATE TABLE message_attachments (
    channel_id TEXT NOT NULL,
    message_id TEXT NOT NULL,
    attachment_index INTEGER NOT NULL CHECK(attachment_index >= 1),
    blob_id TEXT NOT NULL,
    name TEXT NOT NULL CHECK(length(name) BETWEEN 1 AND 255),
    size_bytes INTEGER NOT NULL CHECK(size_bytes >= 0),
    sha256 TEXT NOT NULL CHECK(length(sha256) = 64),
    created_at TEXT NOT NULL,
    PRIMARY KEY (channel_id, message_id, attachment_index),
    UNIQUE (channel_id, blob_id),
    FOREIGN KEY (channel_id, message_id)
        REFERENCES messages(channel_id, message_id) ON DELETE CASCADE,
    FOREIGN KEY (channel_id, blob_id) REFERENCES blobs(channel_id, blob_id)
) STRICT;

CREATE TRIGGER blobs_immutable_update
BEFORE UPDATE ON blobs
BEGIN
    SELECT RAISE(ABORT, 'blobs are immutable');
END;

CREATE TRIGGER blobs_immutable_delete
BEFORE DELETE ON blobs
BEGIN
    SELECT RAISE(ABORT, 'blobs are immutable');
END;

CREATE TRIGGER message_attachments_immutable_update
BEFORE UPDATE ON message_attachments
BEGIN
    SELECT RAISE(ABORT, 'message attachments are immutable');
END;

CREATE TRIGGER message_attachments_immutable_delete
BEFORE DELETE ON message_attachments
BEGIN
    SELECT RAISE(ABORT, 'message attachments are immutable');
END;
