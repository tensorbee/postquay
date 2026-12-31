-- F-076. Local eviction state and server-confirmed retirement markers.
ALTER TABLE shared_task_cursors ADD COLUMN archived INTEGER NOT NULL DEFAULT 0 CHECK (archived IN (0, 1));

CREATE TABLE shared_task_retirement_local (
    channel_id TEXT NOT NULL REFERENCES channels(channel_id) ON DELETE CASCADE,
    agent_id TEXT NOT NULL,
    task_id TEXT NOT NULL,
    binding_id TEXT NOT NULL,
    generation INTEGER NOT NULL,
    retired_at TEXT NOT NULL,
    confirmed INTEGER NOT NULL DEFAULT 0 CHECK (confirmed IN (0, 1)),
    retry_after INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (channel_id, agent_id, task_id)
) STRICT;
