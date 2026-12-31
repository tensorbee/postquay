-- Review history must be inventoried and removed in checkpointed purge batches.
CREATE INDEX review_events_by_channel_order ON review_events(channel_id, event_order);

ALTER TABLE purge_inventory RENAME TO purge_inventory_before_reviews;

CREATE TABLE purge_inventory (
    job_id TEXT NOT NULL REFERENCES purge_jobs(job_id) ON DELETE CASCADE,
    channel_id TEXT NOT NULL CHECK(length(channel_id) = 36),
    item_kind TEXT NOT NULL CHECK(item_kind IN
        ('channel', 'agent', 'membership', 'invitation', 'event', 'message',
         'receipt', 'attachment', 'blob', 'upload', 'lease', 'notice',
         'coordinator', 'duty', 'proposal', 'preview', 'override', 'ticket',
         'file', 'review_thread', 'review_pass', 'review_finding', 'review_event',
         'review_receipt')),
    item_id TEXT NOT NULL,
    size_bytes INTEGER NOT NULL DEFAULT 0 CHECK(size_bytes >= 0),
    recorded_at TEXT NOT NULL,
    PRIMARY KEY (job_id, item_kind, item_id)
) STRICT;

INSERT INTO purge_inventory (job_id, channel_id, item_kind, item_id, size_bytes, recorded_at)
SELECT job_id, channel_id, item_kind, item_id, size_bytes, recorded_at FROM purge_inventory_before_reviews;
DROP TABLE purge_inventory_before_reviews;
