-- F-071. Attach bounded checkout references and brief proposals to local tasks.
ALTER TABLE task_events ADD COLUMN base_commit TEXT;
ALTER TABLE task_events ADD COLUMN checkout_dirty INTEGER CHECK (checkout_dirty IN (0, 1));
ALTER TABLE task_events ADD COLUMN path_references TEXT NOT NULL DEFAULT '[]';

CREATE TABLE task_brief_edits (
    sequence INTEGER PRIMARY KEY AUTOINCREMENT,
    proposal_id TEXT NOT NULL UNIQUE,
    channel_id TEXT NOT NULL,
    task_id TEXT NOT NULL,
    operation_id TEXT NOT NULL,
    payload_digest TEXT NOT NULL,
    expected_revision INTEGER NOT NULL,
    resulting_revision INTEGER NOT NULL,
    applied INTEGER NOT NULL CHECK (applied IN (0, 1)),
    title TEXT NOT NULL,
    goal TEXT NOT NULL,
    author_agent_id TEXT NOT NULL,
    author_agent TEXT NOT NULL,
    author_session_id TEXT NOT NULL,
    binding_id TEXT NOT NULL,
    saved_at TEXT NOT NULL,
    FOREIGN KEY (channel_id, task_id) REFERENCES tasks(channel_id, task_id) ON DELETE CASCADE,
    UNIQUE (channel_id, operation_id)
);

CREATE INDEX task_brief_edits_by_task ON task_brief_edits(channel_id, task_id, applied, sequence DESC);
