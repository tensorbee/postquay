-- Postquay journal schema 14 (F-047). Offline and backup convergence.
--
-- `held_drafts` is rebuilt to accept one more durable reason, `thread_retired`
-- (F-047). A queued, uncertain or held reply whose parent or thread the server
-- retired is moved here and never sent; the payload, staged manifest,
-- `upload_progress` rows and spool copies stay. The rebuild copies every row
-- and recreates `held_drafts_by_channel`, so a failed migration leaves schema
-- 13 intact.
--
-- `channels.retirement_applied_revision` records the highest server retention
-- revision whose retirements this device has applied. It only advances after a
-- complete retirement feed page, so a partial page is applied but the cursor
-- stays and the remainder is refetched. Re-applying a record is idempotent.
--
-- No server migration belongs to this story (S8-R1); server 014 is F-046.

CREATE TABLE held_drafts_new (
    channel_id TEXT NOT NULL REFERENCES channels(channel_id) ON DELETE CASCADE,
    sender_agent_id TEXT NOT NULL,
    operation_id TEXT NOT NULL CHECK(length(operation_id) = 36),
    message_id TEXT NOT NULL CHECK(length(message_id) = 36),
    generation INTEGER NOT NULL CHECK(generation >= 1),
    digest TEXT NOT NULL, payload TEXT NOT NULL,
    reason TEXT NOT NULL CHECK(reason IN
        ('stale_generation','grant_revoked','membership_revoked','profile_logged_out',
         'channel_detached','thread_retired')),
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

ALTER TABLE channels ADD COLUMN retirement_applied_revision INTEGER NOT NULL DEFAULT 0
    CHECK(retirement_applied_revision >= 0);
