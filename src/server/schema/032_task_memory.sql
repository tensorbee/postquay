-- F-074. Shared task data uses a separate, version-safe feed.
CREATE TABLE shared_tasks (
    channel_id TEXT NOT NULL REFERENCES channels(channel_id) ON DELETE CASCADE,
    task_id TEXT NOT NULL,
    PRIMARY KEY (channel_id, task_id)
);

CREATE TABLE shared_task_events (
    event_order INTEGER PRIMARY KEY AUTOINCREMENT,
    channel_id TEXT NOT NULL,
    task_id TEXT NOT NULL,
    source_event_id TEXT NOT NULL,
    visibility_seq INTEGER NOT NULL,
    generation INTEGER NOT NULL,
    kind TEXT NOT NULL CHECK (kind IN ('brief', 'decision', 'progress', 'blocker', 'check')),
    record_json TEXT NOT NULL,
    author_json TEXT NOT NULL,
    recorded_at TEXT NOT NULL,
    FOREIGN KEY (channel_id, task_id) REFERENCES shared_tasks(channel_id, task_id) ON DELETE CASCADE,
    UNIQUE (channel_id, task_id, source_event_id)
);

CREATE INDEX shared_task_feed ON shared_task_events(channel_id, event_order);
CREATE INDEX shared_task_visible_history ON shared_task_events(channel_id, task_id, event_order);

CREATE TABLE shared_task_receipts (
    channel_id TEXT NOT NULL,
    task_id TEXT NOT NULL,
    operation_id TEXT NOT NULL,
    account_id TEXT NOT NULL,
    device_id TEXT NOT NULL,
    agent_id TEXT NOT NULL,
    payload_digest TEXT NOT NULL,
    first_order INTEGER NOT NULL,
    last_order INTEGER NOT NULL,
    visibility_seq INTEGER NOT NULL,
    generation INTEGER NOT NULL,
    recorded_at TEXT NOT NULL,
    FOREIGN KEY (channel_id, task_id) REFERENCES shared_tasks(channel_id, task_id) ON DELETE CASCADE,
    PRIMARY KEY (channel_id, operation_id)
);
