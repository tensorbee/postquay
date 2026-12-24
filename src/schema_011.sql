-- Postquay journal schema 11 (F-039). Local detach and cache removal state.
--
-- `detached_at` marks a remote channel that was detached on this computer: its
-- local bindings are gone and it no longer syncs, while the server membership,
-- channel row, generation, messages and history stay untouched. The marker
-- survives a restart so the channel stays listable as detached but hidden from
-- the sync queue. `cache_cleared_at` records the last explicit cache removal.
--
-- `held_drafts` is rebuilt to accept one more durable reason, `channel_detached`
-- (F-039). It is not a server-observed barrier: a detach moves every queued and
-- uncertain row here so nothing is lost and nothing is replayed while the
-- channel is detached. The rebuild copies every row and recreates the index, so
-- a failed migration leaves schema 10 intact.

ALTER TABLE channels ADD COLUMN detached_at TEXT;
ALTER TABLE channels ADD COLUMN cache_cleared_at TEXT;

CREATE TABLE held_drafts_new (
    channel_id TEXT NOT NULL REFERENCES channels(channel_id) ON DELETE CASCADE,
    sender_agent_id TEXT NOT NULL,
    operation_id TEXT NOT NULL CHECK(length(operation_id) = 36),
    message_id TEXT NOT NULL CHECK(length(message_id) = 36),
    generation INTEGER NOT NULL CHECK(generation >= 1),
    digest TEXT NOT NULL, payload TEXT NOT NULL,
    reason TEXT NOT NULL CHECK(reason IN
        ('stale_generation','grant_revoked','membership_revoked','profile_logged_out',
         'channel_detached')),
    held_at TEXT NOT NULL,
    PRIMARY KEY (channel_id, sender_agent_id, operation_id)
) STRICT;

INSERT INTO held_drafts_new
    (channel_id, sender_agent_id, operation_id, message_id, generation,
     digest, payload, reason, held_at)
SELECT channel_id, sender_agent_id, operation_id, message_id, generation,
       digest, payload, reason, held_at
FROM held_drafts;

DROP TABLE held_drafts;

ALTER TABLE held_drafts_new RENAME TO held_drafts;

CREATE INDEX held_drafts_by_channel ON held_drafts(channel_id, held_at);
