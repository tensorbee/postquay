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
