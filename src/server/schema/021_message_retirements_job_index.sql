-- Index message_retirements by job_id so trim committed/live-row queries
-- stay bounded to the job rather than scanning all historical retirements
-- across channels (ARCH40-001).

CREATE INDEX IF NOT EXISTS message_retirements_by_job
    ON message_retirements (job_id, channel_id, message_id);
