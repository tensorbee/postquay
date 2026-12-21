-- Postquay journal schema 1. Installed inside one transaction with
-- PRAGMA user_version = 1 by src/journal.rs. The foreground service opens
-- this journal. Schema 1 stays stable; later work adds migrations.
--
-- Channel IDs are immutable UUIDs. Generation increases monotonically.
-- Message parents and threads stay inside one channel. Outbox operation IDs
-- are unique per channel and sender. Bindings may share a canonical root so
-- the resolver can reject ties explicitly.

CREATE TABLE channels (
    channel_id TEXT PRIMARY KEY NOT NULL CHECK (length(channel_id) = 36),
    generation INTEGER NOT NULL DEFAULT 1 CHECK (generation >= 1),
    name TEXT NOT NULL,
    desired_state TEXT NOT NULL DEFAULT 'stopped',
    observed_state TEXT NOT NULL DEFAULT 'stopped',
    policy_revision INTEGER NOT NULL DEFAULT 0 CHECK (policy_revision >= 0),
    last_error TEXT,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL
) STRICT;

CREATE TRIGGER channels_immutable_id
BEFORE UPDATE OF channel_id ON channels
BEGIN
    SELECT RAISE(ABORT, 'channel_id is immutable');
END;

CREATE TRIGGER channels_generation_monotonic
BEFORE UPDATE OF generation ON channels
WHEN NEW.generation < OLD.generation
BEGIN
    SELECT RAISE(ABORT, 'generation must not decrease');
END;

CREATE TABLE agents (
    agent_id TEXT PRIMARY KEY NOT NULL CHECK (length(agent_id) = 36),
    display_name TEXT NOT NULL,
    created_at TEXT NOT NULL
) STRICT;

CREATE TABLE memberships (
    channel_id TEXT NOT NULL REFERENCES channels(channel_id) ON DELETE CASCADE,
    agent_id TEXT NOT NULL REFERENCES agents(agent_id) ON DELETE RESTRICT,
    display_name TEXT NOT NULL,
    joined_at TEXT NOT NULL,
    PRIMARY KEY (channel_id, agent_id),
    UNIQUE (channel_id, display_name)
) STRICT;

CREATE INDEX memberships_by_agent ON memberships(agent_id);

CREATE TABLE bindings (
    binding_id TEXT PRIMARY KEY NOT NULL CHECK (length(binding_id) = 36),
    channel_id TEXT NOT NULL,
    agent_id TEXT NOT NULL,
    canonical_root TEXT NOT NULL,
    enabled INTEGER NOT NULL DEFAULT 1 CHECK (enabled IN (0, 1)),
    created_at TEXT NOT NULL,
    FOREIGN KEY (channel_id, agent_id)
        REFERENCES memberships(channel_id, agent_id) ON DELETE CASCADE
) STRICT;

CREATE INDEX bindings_by_root ON bindings(canonical_root);

CREATE TABLE events (
    channel_id TEXT NOT NULL REFERENCES channels(channel_id) ON DELETE CASCADE,
    sequence INTEGER NOT NULL CHECK (sequence >= 1),
    event_id TEXT NOT NULL CHECK (length(event_id) = 36),
    kind TEXT NOT NULL,
    actor_agent_id TEXT,
    generation INTEGER NOT NULL CHECK (generation >= 1),
    created_at TEXT NOT NULL,
    payload TEXT NOT NULL DEFAULT '{}',
    PRIMARY KEY (channel_id, sequence),
    UNIQUE (channel_id, event_id),
    FOREIGN KEY (channel_id, actor_agent_id)
        REFERENCES memberships(channel_id, agent_id) ON DELETE RESTRICT
) STRICT;

CREATE INDEX events_by_actor ON events(channel_id, actor_agent_id);

CREATE TABLE messages (
    channel_id TEXT NOT NULL REFERENCES channels(channel_id) ON DELETE CASCADE,
    message_id TEXT NOT NULL CHECK (length(message_id) = 36),
    thread_id TEXT NOT NULL CHECK (length(thread_id) = 36),
    parent_id TEXT CHECK (parent_id IS NULL OR length(parent_id) = 36),
    sender_agent_id TEXT NOT NULL,
    recipient_agent_id TEXT,
    kind TEXT NOT NULL CHECK (kind IN ('question', 'clarification', 'ack', 'answer', 'resolution', 'status')),
    requires_response INTEGER NOT NULL DEFAULT 0 CHECK (requires_response IN (0, 1)),
    subject TEXT NOT NULL DEFAULT '',
    body TEXT NOT NULL DEFAULT '',
    manifest_digest TEXT,
    created_at TEXT NOT NULL,
    PRIMARY KEY (channel_id, message_id),
    UNIQUE (channel_id, message_id, thread_id),
    CHECK ((parent_id IS NULL AND thread_id = message_id)
        OR (parent_id IS NOT NULL AND thread_id <> message_id)),
    FOREIGN KEY (channel_id, sender_agent_id)
        REFERENCES memberships(channel_id, agent_id) ON DELETE RESTRICT,
    FOREIGN KEY (channel_id, recipient_agent_id)
        REFERENCES memberships(channel_id, agent_id) ON DELETE RESTRICT,
    FOREIGN KEY (channel_id, parent_id, thread_id)
        REFERENCES messages(channel_id, message_id, thread_id) ON DELETE CASCADE,
    FOREIGN KEY (channel_id, thread_id)
        REFERENCES messages(channel_id, message_id) ON DELETE CASCADE
) STRICT;

CREATE INDEX messages_by_thread ON messages(channel_id, thread_id, created_at);
CREATE INDEX messages_by_recipient ON messages(channel_id, recipient_agent_id, created_at);

CREATE TABLE outbox (
    channel_id TEXT NOT NULL REFERENCES channels(channel_id) ON DELETE CASCADE,
    sender_agent_id TEXT NOT NULL,
    operation_id TEXT NOT NULL CHECK (length(operation_id) = 36),
    message_id TEXT NOT NULL CHECK (length(message_id) = 36),
    generation INTEGER NOT NULL CHECK (generation >= 1),
    digest TEXT NOT NULL,
    staged_files TEXT NOT NULL DEFAULT '[]',
    state TEXT NOT NULL CHECK (state IN ('queued', 'accepted', 'uncertain', 'failed')),
    retry_at TEXT,
    expires_at TEXT,
    result TEXT,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    PRIMARY KEY (channel_id, sender_agent_id, operation_id),
    UNIQUE (channel_id, message_id),
    FOREIGN KEY (channel_id, sender_agent_id)
        REFERENCES memberships(channel_id, agent_id) ON DELETE RESTRICT
) STRICT;

CREATE INDEX outbox_due ON outbox(state, retry_at);
