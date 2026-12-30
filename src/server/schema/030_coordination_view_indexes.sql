-- Migration 030: indexes for bounded coordination_view_with reads (ARCH54-001).
-- `notice_receipts` is never pruned by retention and `work_assignments` grows
-- with root questions; these indexes allow `has_unacknowledged`, receipt tiers,
-- and work-assignment priority tiers to execute with explicit SQL `LIMIT`
-- bounds and without full-channel temp-B-tree sorts or unindexed `EXISTS`
-- scans on the WAL reader pool.

CREATE INDEX IF NOT EXISTS notice_receipts_unacknowledged
    ON notice_receipts(channel_id, recipient_agent_id, created_at DESC, event_id)
    WHERE acknowledged_at IS NULL;

CREATE INDEX IF NOT EXISTS notice_receipts_acknowledged
    ON notice_receipts(channel_id, recipient_agent_id, created_at DESC, event_id)
    WHERE acknowledged_at IS NOT NULL;

CREATE INDEX IF NOT EXISTS work_assignments_by_holder_updated
    ON work_assignments(channel_id, holder_agent_id, updated_at DESC, work_id)
    WHERE holder_agent_id IS NOT NULL;

CREATE INDEX IF NOT EXISTS work_assignments_unassigned_updated
    ON work_assignments(channel_id, updated_at DESC, work_id)
    WHERE holder_agent_id IS NULL;

CREATE INDEX IF NOT EXISTS work_assignments_held_updated
    ON work_assignments(channel_id, updated_at DESC, work_id)
    WHERE holder_agent_id IS NOT NULL;
