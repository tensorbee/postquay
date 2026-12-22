-- Server schema 001 (F-018). Separate from the local journal schema.
--
-- The server owns organisations, channels and an append-only ordered event
-- log. Events are immutable, sequence numbers are contiguous per channel and
-- channels.head_seq always equals the maximum committed sequence. Attribution
-- columns are nullable; a NULL attribution column marks a system event.

CREATE TABLE organisations (
    org_id TEXT PRIMARY KEY CHECK(length(org_id) = 36),
    name TEXT NOT NULL,
    created_at TEXT NOT NULL
) STRICT;

CREATE TABLE channels (
    channel_id TEXT PRIMARY KEY CHECK(length(channel_id) = 36),
    org_id TEXT NOT NULL REFERENCES organisations(org_id),
    head_seq INTEGER NOT NULL DEFAULT 0 CHECK(head_seq >= 0),
    generation INTEGER NOT NULL DEFAULT 1,
    created_at TEXT NOT NULL
) STRICT;

CREATE TABLE events (
    channel_id TEXT NOT NULL REFERENCES channels(channel_id),
    seq INTEGER NOT NULL CHECK(seq >= 1),
    event_id TEXT NOT NULL CHECK(length(event_id) = 36),
    kind TEXT NOT NULL,
    payload TEXT NOT NULL DEFAULT '{}',
    created_at TEXT NOT NULL,
    actor_account_id TEXT,
    actor_device_id TEXT,
    actor_agent_id TEXT,
    actor_session_id TEXT,
    actor_username TEXT,
    actor_hostname TEXT,
    actor_agent_name TEXT,
    PRIMARY KEY (channel_id, seq),
    UNIQUE (channel_id, event_id)
) STRICT;

CREATE INDEX events_by_kind ON events (channel_id, kind);

-- The next sequence for a channel must be exactly one past its current head.
CREATE TRIGGER events_contiguous
BEFORE INSERT ON events
BEGIN
    SELECT CASE
        WHEN NEW.seq <> (SELECT head_seq FROM channels WHERE channel_id = NEW.channel_id) + 1
        THEN RAISE(ABORT, 'event sequence must be contiguous')
    END;
END;

-- Committed events are immutable.
CREATE TRIGGER events_immutable_update
BEFORE UPDATE ON events
BEGIN
    SELECT RAISE(ABORT, 'events are immutable');
END;

CREATE TRIGGER events_immutable_delete
BEFORE DELETE ON events
BEGIN
    SELECT RAISE(ABORT, 'events are immutable');
END;

-- The channel head advances by one and must match the maximum committed
-- sequence. A gap or an out-of-order head update is refused.
CREATE TRIGGER channels_head_matches_max
BEFORE UPDATE OF head_seq ON channels
BEGIN
    SELECT CASE
        WHEN NEW.head_seq <> OLD.head_seq + 1
            OR NEW.head_seq <> (
                SELECT COALESCE(MAX(seq), 0) FROM events WHERE channel_id = NEW.channel_id
            )
        THEN RAISE(ABORT, 'channel head must advance by one to max(seq)')
    END;
END;
