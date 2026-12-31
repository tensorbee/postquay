-- F-073. Local task controls and personal preferences.
ALTER TABLE tasks ADD COLUMN archived INTEGER NOT NULL DEFAULT 0 CHECK (archived IN (0, 1));
ALTER TABLE tasks ADD COLUMN archive_revision INTEGER NOT NULL DEFAULT 0
    CHECK (archive_revision >= 0);

CREATE TABLE task_removals (
    channel_id TEXT NOT NULL REFERENCES channels(channel_id) ON DELETE CASCADE,
    task_id TEXT NOT NULL,
    removed_at TEXT NOT NULL,
    PRIMARY KEY (channel_id, task_id)
);

CREATE TABLE removed_task_operations (
    channel_id TEXT NOT NULL,
    task_id TEXT NOT NULL,
    operation_id TEXT NOT NULL,
    PRIMARY KEY (channel_id, operation_id),
    FOREIGN KEY (channel_id, task_id)
        REFERENCES task_removals(channel_id, task_id) ON DELETE CASCADE
);

CREATE TABLE personal_preferences (
    preference_id TEXT PRIMARY KEY,
    name TEXT NOT NULL UNIQUE,
    value TEXT NOT NULL,
    pinned INTEGER NOT NULL DEFAULT 0 CHECK (pinned IN (0, 1)),
    revision INTEGER NOT NULL DEFAULT 1 CHECK (revision > 0)
);
