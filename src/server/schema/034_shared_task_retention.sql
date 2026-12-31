-- F-076. Task lifecycle, restore fences and device cleanup confirmations.
ALTER TABLE shared_tasks ADD COLUMN archived INTEGER NOT NULL DEFAULT 0 CHECK (archived IN (0, 1));
ALTER TABLE shared_tasks ADD COLUMN lifecycle_revision INTEGER NOT NULL DEFAULT 0 CHECK (lifecycle_revision >= 0);

CREATE TABLE shared_task_retirements (
    channel_id TEXT NOT NULL,
    org_id TEXT NOT NULL,
    task_id TEXT NOT NULL,
    visibility_seq INTEGER NOT NULL CHECK (visibility_seq > 0),
    retired_at TEXT NOT NULL,
    PRIMARY KEY (channel_id, task_id)
) STRICT;

CREATE TABLE shared_task_cleanup_receipts (
    channel_id TEXT NOT NULL,
    task_id TEXT NOT NULL,
    device_id TEXT NOT NULL REFERENCES devices(device_id) ON DELETE CASCADE,
    confirmed_at TEXT NOT NULL,
    PRIMARY KEY (channel_id, task_id, device_id),
    FOREIGN KEY (channel_id, task_id) REFERENCES shared_task_retirements(channel_id, task_id) ON DELETE CASCADE
) STRICT;
