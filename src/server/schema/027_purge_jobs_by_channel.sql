-- Index purge_jobs by channel_id (including terminal jobs) in newest-first
-- order so lifecycle::status, lifecycle::purged_status, and
-- purge::is_purge_operator_for_channel stay O(log N) without scanning
-- historical purges across organisations or using a temp B-tree sort
-- (ARCH49-002).
CREATE INDEX purge_jobs_by_channel
    ON purge_jobs(channel_id, created_at DESC, job_id DESC);
