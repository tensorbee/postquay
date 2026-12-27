-- Postquay journal schema 20 (PQ-021, PQ-076). Find the event that published a
-- message, and the send that used an operation ID.
--
-- A thread is shown in the order its messages were committed, and that order is
-- on the event. Without this index every thread read the whole channel history.
-- SQLite uses it only when the other side of the comparison has no column type,
-- so queries write `= +m.message_id`.
--
-- Every send first checks that its operation ID is new on this computer. Without
-- the second index that check read every earlier send.
--
-- A failed migration leaves schema 19 intact.

CREATE INDEX events_by_message
    ON events(channel_id, json_extract(payload, '$.message_id'), sequence)
    WHERE kind = 'message_published';

CREATE INDEX outbox_by_operation ON outbox(operation_id);
