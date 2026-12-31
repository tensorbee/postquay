-- F-075. Independent progress, compare-and-set brief changes and recorded conflicts.
ALTER TABLE shared_tasks ADD COLUMN brief_revision INTEGER NOT NULL DEFAULT 1
    CHECK (brief_revision > 0);
ALTER TABLE shared_task_events ADD COLUMN brief_applied INTEGER CHECK (brief_applied IN (0, 1));
ALTER TABLE shared_task_events ADD COLUMN brief_revision INTEGER CHECK (brief_revision > 0);
ALTER TABLE shared_task_receipts ADD COLUMN outcome TEXT NOT NULL DEFAULT 'committed'
    CHECK (outcome IN ('committed', 'stale_revision'));
ALTER TABLE shared_task_receipts ADD COLUMN brief_revision INTEGER CHECK (brief_revision > 0);
