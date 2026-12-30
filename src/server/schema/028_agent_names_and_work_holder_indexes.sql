-- Server schema 28 (ARCH50-001, ARCH50-002).
-- 1. Covering composite index on `channel_agent_names(channel_id, agent_id, retired_at, name)`
--    so sync/snapshot message name subqueries, roster joins, and single-writer attribution and
--    agent-mutation lookups stay bounded to one agent rather than scanning every historical
--    name in the channel.
-- 2. Partial composite index on `work_assignments(channel_id, holder_agent_id, work_id)` where
--    `holder_agent_id IS NOT NULL` so `leave_scope` and `account_leave` avoid full-channel
--    scans and temp B-tree sorts on the single writer.

CREATE INDEX channel_agent_names_by_agent
    ON channel_agent_names(channel_id, agent_id, retired_at, name);

CREATE INDEX work_assignments_by_holder
    ON work_assignments(channel_id, holder_agent_id, work_id)
    WHERE holder_agent_id IS NOT NULL;
