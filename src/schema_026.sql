-- F-074. An operator-confirmed local task publication and exact retry input.
CREATE TABLE task_publications (
    channel_id TEXT NOT NULL,
    task_id TEXT NOT NULL,
    destination_binding_id TEXT NOT NULL,
    profile_id TEXT NOT NULL,
    remote_channel_id TEXT NOT NULL,
    generation INTEGER NOT NULL,
    operation_id TEXT NOT NULL UNIQUE,
    payload_json TEXT NOT NULL,
    state TEXT NOT NULL CHECK (state IN ('pending', 'synced', 'held')),
    reason TEXT,
    receipt_json TEXT,
    created_at TEXT NOT NULL,
    PRIMARY KEY (channel_id, task_id),
    FOREIGN KEY (channel_id, task_id) REFERENCES tasks(channel_id, task_id) ON DELETE CASCADE
);
