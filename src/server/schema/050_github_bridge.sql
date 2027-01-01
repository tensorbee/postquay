CREATE TABLE github_bridge_poll (
    channel_id TEXT NOT NULL REFERENCES channels(channel_id) ON DELETE CASCADE,
    source_key TEXT NOT NULL CHECK(length(source_key) = 64),
    checkpoint TEXT NOT NULL CHECK(json_valid(checkpoint)),
    due_unix INTEGER NOT NULL CHECK(due_unix >= 0),
    failures INTEGER NOT NULL CHECK(failures >= 0),
    PRIMARY KEY (channel_id, source_key)
) STRICT;

CREATE TABLE github_bridge_deliveries (
    channel_id TEXT NOT NULL REFERENCES channels(channel_id) ON DELETE CASCADE,
    source_key TEXT NOT NULL CHECK(length(source_key) = 64),
    event_key TEXT NOT NULL CHECK(length(event_key) = 64),
    delivered_at TEXT NOT NULL,
    PRIMARY KEY (channel_id, source_key, event_key)
) STRICT;
