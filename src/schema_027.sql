-- F-075. Shared task cache and durable scoped send intents.
ALTER TABLE task_publications ADD COLUMN retry_after INTEGER NOT NULL DEFAULT 0;
CREATE TABLE shared_task_cursors (
    channel_id TEXT NOT NULL REFERENCES channels(channel_id) ON DELETE CASCADE,
    agent_id TEXT NOT NULL,
    task_id TEXT NOT NULL,
    visibility_floor INTEGER NOT NULL,
    observed_generation INTEGER NOT NULL,
    last_order INTEGER NOT NULL,
    last_event_id TEXT NOT NULL,
    last_confirmed_at TEXT NOT NULL,
    brief_json TEXT,
    PRIMARY KEY (channel_id, agent_id, task_id)
);

CREATE TABLE shared_task_received (
    channel_id TEXT NOT NULL,
    agent_id TEXT NOT NULL,
    task_id TEXT NOT NULL,
    event_order INTEGER NOT NULL,
    source_event_id TEXT NOT NULL,
    event_json TEXT NOT NULL,
    PRIMARY KEY (channel_id, agent_id, task_id, event_order),
    FOREIGN KEY (channel_id, agent_id, task_id)
        REFERENCES shared_task_cursors(channel_id, agent_id, task_id) ON DELETE CASCADE
);

CREATE TABLE shared_task_outbox (
    sequence INTEGER PRIMARY KEY AUTOINCREMENT,
    channel_id TEXT NOT NULL REFERENCES channels(channel_id) ON DELETE CASCADE,
    agent_id TEXT NOT NULL,
    binding_id TEXT NOT NULL,
    task_id TEXT NOT NULL,
    operation_id TEXT NOT NULL UNIQUE,
    payload_digest TEXT NOT NULL,
    generation INTEGER NOT NULL,
    request_json TEXT NOT NULL,
    state TEXT NOT NULL CHECK (state IN ('pending', 'uncertain', 'synced', 'held')),
    reason TEXT,
    retry_after INTEGER NOT NULL DEFAULT 0,
    receipt_json TEXT,
    saved_at TEXT NOT NULL
);

CREATE INDEX shared_task_outbox_pending ON shared_task_outbox(channel_id, agent_id, sequence)
    WHERE state IN ('pending', 'uncertain');
