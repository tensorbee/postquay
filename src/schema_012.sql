-- Postquay journal schema 12 (F-042). Sync quarantine and regression rewind.
--
-- `sync_quarantine` holds operations that must never be replayed automatically:
-- rows moved out of `outbox`/`held_drafts` after a server regression or a
-- confirmed channel purge. It keeps the sender, operation and message IDs, the
-- generation, digest, replay payload, staged manifest, the original queue state
-- and reason, and the quarantine reason. Spool files and `upload_progress` rows
-- are not touched, so an operator can export or discard a row explicitly.
-- `channel_purged` is accepted because a confirmed purge moves every queued,
-- uncertain and held row here (S7-R7); `server_regression` and
-- `generation_regression` cover a restored server whose head or generation is
-- behind the local cursor.
--
-- The `channels_generation_monotonic` trigger is recreated so a regression
-- transaction may lower the local generation to the restored server's value in
-- the same statement that records `last_error = 'server_regression'`. Every
-- other update still refuses a decrease, and the local accepted messages,
-- receipts and history are kept. The migration does not rebuild `held_drafts`;
-- a quarantined row leaves that table in the same transaction (S7-R2 17).

CREATE TABLE sync_quarantine (
    channel_id TEXT NOT NULL REFERENCES channels(channel_id) ON DELETE CASCADE,
    sender_agent_id TEXT NOT NULL,
    operation_id TEXT NOT NULL CHECK(length(operation_id) = 36),
    message_id TEXT NOT NULL CHECK(length(message_id) = 36),
    generation INTEGER NOT NULL CHECK(generation >= 1),
    digest TEXT NOT NULL,
    payload TEXT,
    staged_files TEXT NOT NULL DEFAULT '[]',
    source_state TEXT NOT NULL CHECK(source_state IN ('queued','uncertain','held')),
    original_reason TEXT NOT NULL,
    reason TEXT NOT NULL CHECK(reason IN
        ('server_regression','generation_regression','channel_purged')),
    quarantined_at TEXT NOT NULL,
    PRIMARY KEY (channel_id, operation_id)
) STRICT;

CREATE INDEX sync_quarantine_by_channel
    ON sync_quarantine(channel_id, quarantined_at);

DROP TRIGGER channels_generation_monotonic;

CREATE TRIGGER channels_generation_monotonic
BEFORE UPDATE OF generation ON channels
WHEN NEW.generation < OLD.generation
 AND COALESCE(NEW.last_error, '') <> 'server_regression'
BEGIN
    SELECT RAISE(ABORT, 'generation must not decrease');
END;
