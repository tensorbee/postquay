-- Keep restore-time per-message upload retirement lookups bounded to
-- unretired completed uploads for that message instead of scanning every
-- completed upload in the channel (ARCH41-002).
CREATE INDEX IF NOT EXISTS uploads_by_channel_message
    ON uploads (channel_id, message_id)
    WHERE state = 'complete' AND retired_at IS NULL AND message_id IS NOT NULL;
