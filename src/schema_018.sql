-- Postquay journal schema 18 (F-055). Idempotent legacy history import.
--
-- `legacy_import_batches` records one bounded import run. `state` is `running`
-- while a batch commits chunks, `complete` when every eligible message was
-- imported, `partial` when a message is unresolved or `has_more` is true, and
-- `abandoned` after a crash or a failed chunk. The batch carries content-free
-- counts and the cumulative ordered digest; it never carries a body, subject
-- or absolute path. `share_root` is the canonical read-only source root.
--
-- `legacy_import_messages` is the durable provenance and idempotency record:
-- the original message ID is preserved, `manifest_digest` is the legacy share
-- digest over every file except `manifest.json`, and `manifest_json` keeps the
-- exact legacy manifest bytes (bounded 64 KiB). A repeated import inserts
-- nothing; a changed message under the same ID is a conflict, never an
-- overwrite. `batch_id` RESTRICT keeps a committed provenance row from losing
-- its batch.
--
-- A failed migration leaves schema 17 intact; this file runs inside the one
-- migration transaction in src/journal.rs. Server 001-015 and local 001-017
-- stay byte-identical (S10-R1).

CREATE TABLE legacy_import_batches (
    batch_id TEXT PRIMARY KEY CHECK(length(batch_id) = 36),
    channel_id TEXT NOT NULL REFERENCES channels(channel_id) ON DELETE CASCADE,
    legacy_channel_id TEXT NOT NULL CHECK(length(legacy_channel_id) = 36),
    share_root TEXT NOT NULL,
    role_map_json TEXT NOT NULL CHECK(length(role_map_json) BETWEEN 2 AND 4096),
    state TEXT NOT NULL CHECK(state IN ('running','complete','partial','abandoned')),
    started_at TEXT NOT NULL,
    finished_at TEXT,
    message_count INTEGER NOT NULL DEFAULT 0 CHECK(message_count >= 0),
    attachment_count INTEGER NOT NULL DEFAULT 0 CHECK(attachment_count >= 0),
    bytes INTEGER NOT NULL DEFAULT 0 CHECK(bytes >= 0),
    unresolved_count INTEGER NOT NULL DEFAULT 0 CHECK(unresolved_count >= 0),
    honoured_retirements INTEGER NOT NULL DEFAULT 0 CHECK(honoured_retirements >= 0),
    ordered_digest TEXT CHECK(ordered_digest IS NULL OR length(ordered_digest) = 64),
    has_more INTEGER NOT NULL DEFAULT 0 CHECK(has_more IN (0,1)),
    last_error TEXT
) STRICT;

CREATE TABLE legacy_import_messages (
    channel_id TEXT NOT NULL REFERENCES channels(channel_id) ON DELETE CASCADE,
    legacy_message_id TEXT NOT NULL CHECK(length(legacy_message_id) = 36),
    message_id TEXT NOT NULL CHECK(length(message_id) = 36),
    thread_id TEXT NOT NULL CHECK(length(thread_id) = 36),
    parent_id TEXT CHECK(parent_id IS NULL OR length(parent_id) = 36),
    sender_role TEXT NOT NULL CHECK(sender_role IN ('OWNER','INFRA')),
    recipient_role TEXT CHECK(recipient_role IS NULL OR recipient_role IN ('OWNER','INFRA')),
    legacy_created_at TEXT NOT NULL,
    manifest_digest TEXT CHECK(manifest_digest IS NULL OR length(manifest_digest) = 64),
    manifest_json TEXT CHECK(manifest_json IS NULL OR length(manifest_json) BETWEEN 2 AND 65536),
    batch_id TEXT NOT NULL REFERENCES legacy_import_batches(batch_id) ON DELETE RESTRICT,
    imported_at TEXT NOT NULL,
    PRIMARY KEY (channel_id, legacy_message_id),
    FOREIGN KEY (channel_id, message_id) REFERENCES messages(channel_id, message_id) ON DELETE CASCADE
) STRICT;

CREATE INDEX legacy_import_messages_by_batch ON legacy_import_messages(batch_id);
