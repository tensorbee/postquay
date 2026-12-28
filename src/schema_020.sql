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
