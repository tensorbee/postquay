-- F-070. Local task state and immutable events share the journal transaction.
CREATE TABLE tasks (
    task_id TEXT PRIMARY KEY,
    channel_id TEXT NOT NULL REFERENCES channels(channel_id) ON DELETE CASCADE,
    title TEXT NOT NULL,
    goal TEXT NOT NULL,
    brief_revision INTEGER NOT NULL DEFAULT 1 CHECK (brief_revision > 0),
    UNIQUE (channel_id, task_id)
);

CREATE TABLE task_events (
    sequence INTEGER PRIMARY KEY AUTOINCREMENT,
    event_id TEXT NOT NULL UNIQUE,
    channel_id TEXT NOT NULL,
    task_id TEXT NOT NULL,
    operation_id TEXT NOT NULL,
    payload_digest TEXT NOT NULL,
    kind TEXT NOT NULL CHECK (kind IN ('created', 'decision', 'progress', 'blocker', 'check')),
    body TEXT NOT NULL,
    author_agent_id TEXT NOT NULL,
    author_agent TEXT NOT NULL,
    author_session_id TEXT NOT NULL,
    binding_id TEXT NOT NULL,
    saved_at TEXT NOT NULL,
    FOREIGN KEY (channel_id, task_id) REFERENCES tasks(channel_id, task_id) ON DELETE CASCADE,
    UNIQUE (channel_id, operation_id)
);

CREATE INDEX task_events_by_task ON task_events(channel_id, task_id, sequence DESC);
