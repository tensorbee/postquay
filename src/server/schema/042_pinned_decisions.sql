-- Immutable, scoped project and channel rulings.
CREATE TABLE pinned_decisions (
    seq INTEGER PRIMARY KEY AUTOINCREMENT,
    decision_id TEXT NOT NULL UNIQUE CHECK(length(decision_id) = 36),
    project_id TEXT NOT NULL REFERENCES projects(project_id) ON DELETE CASCADE,
    channel_id TEXT REFERENCES channels(channel_id) ON DELETE CASCADE,
    source_channel_id TEXT REFERENCES channels(channel_id) ON DELETE CASCADE,
    source_thread_id TEXT CHECK(source_thread_id IS NULL OR length(source_thread_id) = 36),
    predecessor_id TEXT UNIQUE REFERENCES pinned_decisions(decision_id) ON DELETE CASCADE,
    author_account_id TEXT NOT NULL REFERENCES accounts(account_id),
    author_label TEXT NOT NULL,
    created_at TEXT NOT NULL,
    decision TEXT NOT NULL CHECK(length(decision) BETWEEN 1 AND 4096),
    operation_id TEXT NOT NULL CHECK(length(operation_id) = 36),
    request_digest TEXT NOT NULL CHECK(length(request_digest) = 64),
    UNIQUE (project_id, author_account_id, operation_id),
    CHECK((source_channel_id IS NULL) = (source_thread_id IS NULL))
) STRICT;

CREATE INDEX pinned_decisions_by_scope ON pinned_decisions(project_id, channel_id, seq);
CREATE INDEX pinned_decisions_by_source ON pinned_decisions(source_channel_id, source_thread_id);

CREATE TRIGGER pinned_decisions_immutable
BEFORE UPDATE ON pinned_decisions
BEGIN
    SELECT RAISE(ABORT, 'pinned decisions are immutable');
END;
