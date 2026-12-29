-- Track published uploads whose owning message was retired by a trim so the
-- hourly upload sweep can reclaim their disk blobs and redact metadata without
-- scanning all historical uploads or blobs (3SM39-01).

ALTER TABLE uploads ADD COLUMN retired_at TEXT;

UPDATE uploads
SET retired_at = (
        SELECT r.retired_at FROM message_retirements r
        WHERE r.channel_id = uploads.channel_id
          AND r.message_id = uploads.message_id
        LIMIT 1
    ),
    name = 'deleted',
    sha256 = printf('%064d', 0)
WHERE state = 'complete'
  AND retired_at IS NULL
  AND EXISTS (
      SELECT 1 FROM message_retirements r
      WHERE r.channel_id = uploads.channel_id
        AND r.message_id = uploads.message_id
  );

CREATE INDEX uploads_retired_pending
    ON uploads(channel_id, upload_id)
    WHERE state = 'complete' AND retired_at IS NOT NULL;
