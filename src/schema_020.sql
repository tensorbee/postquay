-- Postquay journal schema 20 (PQ-021, PQ-076, PQ-083). Keep the committed order
-- on the message, and find the send that used an operation ID.
--
-- A thread and an inbox are shown in the order their messages were committed,
-- and that order is on the event. Finding it from there made each of them read
-- the whole channel. Every way in writes the message and its event separately
-- and in either order, so triggers keep the two together. A message without an
-- event has no place in the order yet.
--
-- SQLite uses `events_by_message` only when the other side of the comparison
-- has no column type, so queries write `+message_id`.
--
-- Every send first checks that its operation ID is new on this computer. Without
-- `outbox_by_operation` that check read every earlier send.
--
-- A message can be left out of a rollback export because of the name of one of
-- its files. `legacy_quarantine` is made again to accept that reason.
--
-- The names and checksums of sent files stayed on the send after its message was
-- trimmed, and after it failed. They go like the rest of the content.
--
-- `rowid` is the place of a message among all that were not sent yet. It keeps
-- that place while it is set aside in `held_drafts`, so the two tables must not
-- use a number twice. What was set aside before is older than what still waits.
--
-- `held_drafts` is made again for that, for the same mark as on the send, and to
-- accept an answer whose question the server never got.
--
-- Only messages of the own role go to the old share. One of the other role that
-- was queued for it would make the share invalid.
--
-- A failed migration leaves schema 19 intact.

CREATE INDEX events_by_message
    ON events(channel_id, json_extract(payload, '$.message_id'), sequence)
    WHERE kind = 'message_published';

ALTER TABLE messages ADD COLUMN event_sequence INTEGER;

UPDATE messages SET event_sequence = (
    SELECT MAX(e.sequence) FROM events e
    WHERE e.channel_id = messages.channel_id AND e.kind = 'message_published'
      AND json_extract(e.payload, '$.message_id') = +messages.message_id);

DROP INDEX messages_by_recipient;
CREATE INDEX messages_by_recipient
    ON messages(channel_id, recipient_agent_id, event_sequence);
CREATE INDEX messages_by_sender
    ON messages(channel_id, sender_agent_id, event_sequence);

CREATE TRIGGER message_after_its_event AFTER INSERT ON messages
BEGIN
    UPDATE messages SET event_sequence = (
        SELECT MAX(e.sequence) FROM events e
        WHERE e.channel_id = NEW.channel_id AND e.kind = 'message_published'
          AND json_extract(e.payload, '$.message_id') = +NEW.message_id)
    WHERE channel_id = NEW.channel_id AND message_id = NEW.message_id;
END;

CREATE TRIGGER event_after_its_message AFTER INSERT ON events
WHEN NEW.kind = 'message_published'
BEGIN
    UPDATE messages SET event_sequence = MAX(COALESCE(event_sequence, 0), NEW.sequence)
    WHERE channel_id = NEW.channel_id
      AND message_id = json_extract(NEW.payload, '$.message_id');
END;

CREATE TRIGGER event_leaves_its_message AFTER DELETE ON events
WHEN OLD.kind = 'message_published'
BEGIN
    UPDATE messages SET event_sequence = (
        SELECT MAX(e.sequence) FROM events e
        WHERE e.channel_id = OLD.channel_id AND e.kind = 'message_published'
          AND json_extract(e.payload, '$.message_id') = +messages.message_id)
    WHERE channel_id = OLD.channel_id
      AND message_id = json_extract(OLD.payload, '$.message_id');
END;

CREATE INDEX outbox_by_operation ON outbox(operation_id);

-- After a crash nobody knows whether a message that waits to be sent was already
-- on its way. Such a one is not given up before the server was asked.
ALTER TABLE outbox ADD COLUMN may_have_arrived INTEGER NOT NULL DEFAULT 0
    CHECK(may_have_arrived IN (0, 1));

-- The same for a message set aside for good.
ALTER TABLE sync_quarantine ADD COLUMN may_have_arrived INTEGER NOT NULL DEFAULT 0
    CHECK(may_have_arrived IN (0, 1));

UPDATE sync_quarantine SET may_have_arrived = 1 WHERE source_state = 'uncertain';

-- A channel can be moved to another old share. Which share holds a message tells
-- whether it has a second copy. What was copied before the share of now was
-- attached is of a share nobody knows any more, and stays without one.
ALTER TABLE legacy_ingest ADD COLUMN share_channel_id TEXT;
ALTER TABLE legacy_publish ADD COLUMN share_channel_id TEXT;

UPDATE legacy_ingest SET share_channel_id = (
    SELECT a.legacy_channel_id FROM legacy_attachments a
    WHERE a.channel_id = legacy_ingest.channel_id
      AND a.attached_at <= legacy_ingest.ingested_at);

UPDATE legacy_publish SET share_channel_id = (
    SELECT a.legacy_channel_id FROM legacy_attachments a
    WHERE a.channel_id = legacy_publish.channel_id
      AND a.attached_at <= legacy_publish.published_at)
WHERE state = 'published';

CREATE TABLE legacy_quarantine_new (
    cutover_id TEXT NOT NULL REFERENCES legacy_cutovers(cutover_id) ON DELETE CASCADE,
    item_id TEXT NOT NULL CHECK(length(item_id) = 36),
    item_kind TEXT NOT NULL,
    reason TEXT NOT NULL CHECK(reason IN ('unmapped_sender','unrepresentable_kind','unrepresentable_event','id_collision','missing_parent','outside_thread','reserved_file_name')),
    detail_json TEXT CHECK(detail_json IS NULL OR length(detail_json) BETWEEN 2 AND 4096),
    recorded_at TEXT NOT NULL,
    PRIMARY KEY (cutover_id, item_id, reason)
) STRICT;

INSERT INTO legacy_quarantine_new
    SELECT cutover_id, item_id, item_kind, reason, detail_json, recorded_at
    FROM legacy_quarantine;

DROP TABLE legacy_quarantine;

ALTER TABLE legacy_quarantine_new RENAME TO legacy_quarantine;

UPDATE outbox SET staged_files = '[]'
WHERE staged_files <> '[]'
  AND (state = 'failed'
       OR (state = 'accepted' AND EXISTS (
               SELECT 1 FROM messages m
               WHERE m.channel_id = outbox.channel_id
                 AND m.message_id = outbox.message_id
                 AND m.evicted_at IS NOT NULL)));

CREATE TABLE held_drafts_new (
    channel_id TEXT NOT NULL REFERENCES channels(channel_id) ON DELETE CASCADE,
    sender_agent_id TEXT NOT NULL,
    operation_id TEXT NOT NULL CHECK(length(operation_id) = 36),
    message_id TEXT NOT NULL CHECK(length(message_id) = 36),
    generation INTEGER NOT NULL CHECK(generation >= 1),
    digest TEXT NOT NULL, payload TEXT NOT NULL,
    reason TEXT NOT NULL CHECK(reason IN
        ('stale_generation','grant_revoked','membership_revoked','profile_logged_out',
         'channel_detached','thread_retired','invalid_parent')),
    held_at TEXT NOT NULL,
    may_have_arrived INTEGER NOT NULL DEFAULT 0 CHECK(may_have_arrived IN (0, 1)),
    PRIMARY KEY (channel_id, sender_agent_id, operation_id)
) STRICT;

INSERT INTO held_drafts_new
    (rowid, channel_id, sender_agent_id, operation_id, message_id, generation,
     digest, payload, reason, held_at)
SELECT rowid - 1 - (SELECT MAX(rowid) FROM held_drafts),
       channel_id, sender_agent_id, operation_id, message_id, generation,
       digest, payload, reason, held_at
FROM held_drafts;

DROP TABLE held_drafts;

ALTER TABLE held_drafts_new RENAME TO held_drafts;

CREATE INDEX held_drafts_by_channel ON held_drafts(channel_id, held_at);

DELETE FROM legacy_publish
WHERE state IN ('pending', 'held')
  AND EXISTS (
      SELECT 1 FROM legacy_attachments a
      JOIN messages m ON m.channel_id = a.channel_id
      JOIN memberships s ON s.channel_id = a.channel_id AND s.agent_id = m.sender_agent_id
      WHERE a.channel_id = legacy_publish.channel_id
        AND m.message_id = legacy_publish.message_id
        AND json_valid(a.role_map_json)
        AND s.display_name <> json_extract(a.role_map_json, '$.' || a.role));
