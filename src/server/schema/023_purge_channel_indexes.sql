-- Keep channel-scoped purge lookups bounded on channel_agents, trim_jobs,
-- and approvals (ARCH42-002).
CREATE INDEX channel_agents_by_channel
    ON channel_agents (channel_id);
CREATE INDEX trim_jobs_by_channel
    ON trim_jobs (channel_id);
CREATE INDEX approvals_by_channel
    ON approvals (channel_id);
