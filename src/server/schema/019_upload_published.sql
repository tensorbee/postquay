-- Record publication on uploads so in-flight channel quota checks scan only
-- active and unpublished completed uploads rather than all historical rows.

ALTER TABLE uploads ADD COLUMN published_at TEXT;

UPDATE uploads
SET published_at = COALESCE(
    (SELECT ma.created_at FROM message_attachments ma
     WHERE ma.channel_id = uploads.channel_id
       AND ma.blob_id = uploads.blob_id
     LIMIT 1),
    (SELECT r.retired_at FROM message_retirements r
     WHERE r.channel_id = uploads.channel_id
       AND r.message_id = uploads.message_id
     LIMIT 1)
)
WHERE state = 'complete'
  AND published_at IS NULL
  AND (
      EXISTS (
          SELECT 1 FROM message_attachments ma
          WHERE ma.channel_id = uploads.channel_id
            AND ma.blob_id = uploads.blob_id
      )
      OR EXISTS (
          SELECT 1 FROM message_retirements r
          WHERE r.channel_id = uploads.channel_id
            AND r.message_id = uploads.message_id
      )
  );

CREATE INDEX uploads_in_flight
    ON uploads(channel_id, upload_id)
    WHERE state IN ('reserved', 'uploading')
       OR (state = 'complete' AND published_at IS NULL);
