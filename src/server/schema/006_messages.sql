-- Server schema 006 (F-023). Durable messages and replay receipts.
--
-- A message is committed in the same writer transaction as its
-- `message_published` event and its receipt. Bodies and subjects are stored as
-- plaintext columns (S4-R7): the length checks bound plaintext only, no key
-- file, `channel_keys` table or crypto code is added, and nothing here blocks
-- optional encryption later. Content lives in `messages`, never in
-- `events.payload`, so a later retention story can retire content without
-- rewriting an immutable event.
--
-- The parent and thread foreign keys mirror local schema 1: a reply can never
-- reference another channel's parent and a thread root is always its own
-- message. Messages are immutable; the triggers mirror the `events` triggers
-- and must be dropped or recreated by a future purge or retention migration.
--
-- A receipt is keyed by (channel, sender agent, operation ID) and carries a
-- SHA-256 digest of the validated request fields. A repeated key with the same
-- digest returns the existing message and sequence; different content is a
-- conflict. Receipts live for the channel lifetime and die with the channel.

CREATE TABLE messages (
    channel_id TEXT NOT NULL REFERENCES channels(channel_id) ON DELETE CASCADE,
    message_id TEXT NOT NULL CHECK(length(message_id) = 36),
    thread_id TEXT NOT NULL CHECK(length(thread_id) = 36),
    parent_id TEXT CHECK(parent_id IS NULL OR length(parent_id) = 36),
    sender_agent_id TEXT NOT NULL REFERENCES channel_agents(agent_id),
    recipient_agent_id TEXT REFERENCES channel_agents(agent_id),
    kind TEXT NOT NULL CHECK(kind IN ('question','clarification','ack','answer','resolution','status')),
    requires_response INTEGER NOT NULL CHECK(requires_response IN (0,1)),
    subject TEXT NOT NULL CHECK(length(subject) <= 512),
    body TEXT NOT NULL CHECK(length(body) <= 65536),
    created_at TEXT NOT NULL,
    PRIMARY KEY (channel_id, message_id),
    UNIQUE (channel_id, message_id, thread_id),
    CHECK ((parent_id IS NULL AND thread_id = message_id)
        OR (parent_id IS NOT NULL AND thread_id <> message_id)),
    FOREIGN KEY (channel_id, parent_id, thread_id)
        REFERENCES messages(channel_id, message_id, thread_id),
    FOREIGN KEY (channel_id, thread_id) REFERENCES messages(channel_id, message_id)
) STRICT;

CREATE TRIGGER messages_immutable_update
BEFORE UPDATE ON messages
BEGIN
    SELECT RAISE(ABORT, 'messages are immutable');
END;

CREATE TRIGGER messages_immutable_delete
BEFORE DELETE ON messages
BEGIN
    SELECT RAISE(ABORT, 'messages are immutable');
END;

CREATE TABLE message_receipts (
    channel_id TEXT NOT NULL REFERENCES channels(channel_id) ON DELETE CASCADE,
    sender_agent_id TEXT NOT NULL REFERENCES channel_agents(agent_id),
    operation_id TEXT NOT NULL CHECK(length(operation_id) = 36),
    digest TEXT NOT NULL CHECK(length(digest) = 64),
    message_id TEXT NOT NULL,
    seq INTEGER NOT NULL CHECK(seq >= 1),
    created_at TEXT NOT NULL,
    PRIMARY KEY (channel_id, sender_agent_id, operation_id),
    UNIQUE (channel_id, message_id),
    FOREIGN KEY (channel_id, message_id) REFERENCES messages(channel_id, message_id)
) STRICT;
