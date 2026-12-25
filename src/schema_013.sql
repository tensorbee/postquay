-- Postquay journal schema 13 (F-045). Local cache trimming.
--
-- One remote channel on this device can evict eligible cached history into
-- compact content-free placeholder rows. `messages.remote_seq` records the
-- server sequence of the message's `message_published` event, backfilled
-- best-effort from the local events payload join; NULL is allowed for a row
-- ingested before this migration whose event is absent. `messages.evicted_at`
-- and `messages.eviction_reason` mark a placeholder. `attachment_trim` and
-- `server_retirement` are reserved for F-046/F-048 and are never written by
-- F-045. `channels.retention_revision` mirrors the server's published revision
-- so a preview can detect a server-side change.
--
-- `local_trims` records the durable progress of one local trim. `rows_done`
-- commits before the file pool deletes unreferenced cache files; a restart
-- mid-trim leaves rows evicted and files unreferenced, and the startup cache
-- sweep removes them. `trigger = 'schedule'` is unused until F-048.
--
-- A failed migration leaves schema 12 intact; this file runs inside the one
-- migration transaction in src/journal.rs.

ALTER TABLE messages ADD COLUMN remote_seq INTEGER
    CHECK(remote_seq IS NULL OR remote_seq >= 1);
ALTER TABLE messages ADD COLUMN evicted_at TEXT;
ALTER TABLE messages ADD COLUMN eviction_reason TEXT
    CHECK(eviction_reason IS NULL OR eviction_reason IN
        ('local_trim','attachment_trim','server_retirement'));

ALTER TABLE channels ADD COLUMN retention_revision INTEGER NOT NULL DEFAULT 0
    CHECK(retention_revision >= 0);

-- Best-effort backfill from the local `message_published` events. A message
-- with no matching event keeps NULL and is never eligible.
UPDATE messages
SET remote_seq = (
    SELECT MIN(e.sequence)
    FROM events e
    WHERE e.channel_id = messages.channel_id
      AND e.kind = 'message_published'
      AND json_extract(e.payload, '$.message_id') = messages.message_id
)
WHERE remote_seq IS NULL;

CREATE TABLE local_trims (
    trim_id TEXT PRIMARY KEY NOT NULL CHECK(length(trim_id) = 36),
    channel_id TEXT NOT NULL REFERENCES channels(channel_id) ON DELETE CASCADE,
    scope TEXT NOT NULL CHECK(scope = 'local'),
    trigger TEXT NOT NULL CHECK(trigger IN ('manual','schedule')),
    cutoff TEXT NOT NULL,
    high_water_seq INTEGER NOT NULL CHECK(high_water_seq >= 0),
    generation INTEGER NOT NULL CHECK(generation >= 1),
    state TEXT NOT NULL CHECK(state IN
        ('pending','rows_done','files_done','completed','failed','cancelled')),
    counts_json TEXT NOT NULL CHECK(length(counts_json) BETWEEN 2 AND 4096),
    error_class TEXT,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    completed_at TEXT
) STRICT;

CREATE INDEX local_trims_by_channel
    ON local_trims(channel_id, created_at);
