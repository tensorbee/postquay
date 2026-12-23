-- Postquay journal schema 8 (F-028). Installed inside one transaction with
-- PRAGMA user_version = 8 by src/journal.rs.
--
-- `spool_files` records every reserved attachment copy. The disk name is the
-- opaque `spool_id`; the portable `name` is only ever the source basename. A
-- `pending` row reserves quota before any copy and carries a provisional
-- `sha256` of the right width because the bytes have not been read yet; it
-- becomes `staged` only after the copy, fsync and rename succeed, at which
-- point the copied digest replaces the placeholder. Local channels use the
-- NULL profile scope.
--
-- The `orphaned` state is reserved for F-029 and F-030 (an upload or download
-- that lost its reference); F-028 never writes it. The CHECK is fixed by
-- S5-R7 and must not change.
--
-- `message_attachments` is created here so F-029 can ingest remote rows and
-- F-030 can use the verification-state columns without altering it. F-028
-- writes only origin 'local', a spool_id and verification_state 'verified'.
-- A local attachment is the only copy of its bytes; S08 retention and channel
-- removal own its deletion. `messages.manifest_digest` (schema 1) carries the
-- manifest digest of a local message.

CREATE TABLE spool_files (
    spool_id TEXT NOT NULL CHECK(length(spool_id) = 36),
    channel_id TEXT NOT NULL REFERENCES channels(channel_id) ON DELETE CASCADE,
    profile_id TEXT REFERENCES profiles(profile_id) ON DELETE CASCADE,
    name TEXT NOT NULL CHECK(length(name) BETWEEN 1 AND 255),
    size_bytes INTEGER NOT NULL CHECK(size_bytes >= 0),
    sha256 TEXT NOT NULL CHECK(length(sha256) = 64),
    state TEXT NOT NULL CHECK(state IN ('pending','staged','orphaned')),
    created_at TEXT NOT NULL,
    staged_at TEXT,
    PRIMARY KEY (spool_id)
) STRICT;

CREATE INDEX spool_by_scope ON spool_files(profile_id, state);

CREATE TABLE message_attachments (
    channel_id TEXT NOT NULL,
    message_id TEXT NOT NULL,
    attachment_index INTEGER NOT NULL CHECK(attachment_index >= 1),
    origin TEXT NOT NULL CHECK(origin IN ('local','remote')),
    name TEXT NOT NULL CHECK(length(name) BETWEEN 1 AND 255),
    size_bytes INTEGER NOT NULL CHECK(size_bytes >= 0),
    sha256 TEXT NOT NULL CHECK(length(sha256) = 64),
    spool_id TEXT REFERENCES spool_files(spool_id) ON DELETE RESTRICT,
    blob_id TEXT,
    cache_path TEXT,
    verification_state TEXT NOT NULL CHECK(verification_state IN
        ('remote','hydrating','verified','corrupt')),
    error TEXT,
    verified_at TEXT,
    created_at TEXT NOT NULL,
    PRIMARY KEY (channel_id, message_id, attachment_index),
    CHECK ((origin = 'local' AND spool_id IS NOT NULL AND blob_id IS NULL)
        OR (origin = 'remote' AND spool_id IS NULL AND blob_id IS NOT NULL)),
    CHECK ((verification_state = 'corrupt') = (error IS NOT NULL)),
    FOREIGN KEY (channel_id, message_id)
        REFERENCES messages(channel_id, message_id) ON DELETE CASCADE
) STRICT;
