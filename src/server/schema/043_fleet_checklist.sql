CREATE TABLE fleet_checklist_items (
    seq INTEGER PRIMARY KEY AUTOINCREMENT,
    item_id TEXT NOT NULL UNIQUE CHECK(length(item_id) = 36),
    project_id TEXT NOT NULL REFERENCES projects(project_id) ON DELETE CASCADE,
    title TEXT NOT NULL CHECK(length(title) BETWEEN 1 AND 1024),
    merge_ref TEXT,
    created_role TEXT NOT NULL,
    created_account_id TEXT NOT NULL REFERENCES accounts(account_id),
    created_at TEXT NOT NULL,
    executed_role TEXT,
    executed_account_id TEXT REFERENCES accounts(account_id),
    executed_at TEXT,
    evidence TEXT,
    CHECK((executed_at IS NULL AND executed_role IS NULL AND executed_account_id IS NULL AND evidence IS NULL)
       OR (executed_at IS NOT NULL AND executed_role IS NOT NULL AND executed_account_id IS NOT NULL AND evidence IS NOT NULL))
) STRICT;

CREATE INDEX fleet_checklist_by_project ON fleet_checklist_items(project_id, seq);
CREATE INDEX fleet_checklist_pending ON fleet_checklist_items(project_id, seq) WHERE executed_at IS NULL;

CREATE TABLE fleet_checklist_receipts (
    project_id TEXT NOT NULL REFERENCES projects(project_id) ON DELETE CASCADE,
    actor_id TEXT NOT NULL REFERENCES accounts(account_id),
    operation_id TEXT NOT NULL CHECK(length(operation_id) = 36),
    digest TEXT NOT NULL CHECK(length(digest) = 64),
    item_id TEXT NOT NULL REFERENCES fleet_checklist_items(item_id) ON DELETE CASCADE,
    action TEXT NOT NULL CHECK(action IN ('add', 'done')),
    PRIMARY KEY(project_id, actor_id, operation_id)
) STRICT;

CREATE TRIGGER fleet_checklist_completion_immutable
BEFORE UPDATE ON fleet_checklist_items WHEN OLD.executed_at IS NOT NULL
BEGIN
    SELECT RAISE(ABORT, 'executed checklist items are immutable');
END;
