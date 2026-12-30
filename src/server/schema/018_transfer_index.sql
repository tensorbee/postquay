-- Server schema 018: find the transfers in a channel without reading the rest
-- of its history. The coordination view asks which moved work must still be
-- reconciled, and transfers are a small part of a channel's events.
CREATE INDEX events_work_transferred
    ON events(channel_id, seq) WHERE kind = 'work_transferred';

-- Read one thread of a channel without reading the others. The web application
-- does so for every conversation that began before the messages it shows.
CREATE INDEX events_by_thread
    ON events(channel_id, json_extract(payload, '$.thread_id'), seq)
    WHERE json_extract(payload, '$.thread_id') IS NOT NULL;

-- A trim asks for the uploads of each file it removes, and for the actions
-- nobody has finished yet. For each file and claim it deletes, SQLite looks for
-- rows that refer to it, by its ID alone.
CREATE INDEX uploads_by_blob ON uploads(blob_id, channel_id);
CREATE INDEX claim_effects_by_lease ON claim_effects(channel_id, lease_id);
CREATE INDEX claim_effects_by_phase ON claim_effects(channel_id, phase, message_id);

-- A removed file leaves neither its name nor its checksum. Earlier trims kept both.
UPDATE uploads SET name = 'deleted', sha256 = printf('%064d', 0)
WHERE state = 'expired' AND EXISTS(
    SELECT 1 FROM message_retirements r
    WHERE r.channel_id = uploads.channel_id AND r.message_id = uploads.message_id);

-- A computer that returns asks for the receipt of every message it still holds.
CREATE INDEX message_receipts_by_operation ON message_receipts(operation_id);

-- Every renewal of a sign-in leaves a used secret and an access token behind,
-- and every use of a script key a new secret. They are removed some time after
-- they ran out.
CREATE INDEX access_tokens_by_expiry ON access_tokens(expires_at);
CREATE INDEX refresh_used_by_expiry
    ON refresh_credentials(expires_at) WHERE consumed_at IS NOT NULL OR key_id IS NOT NULL;

-- A browser that proves again who uses it gets a new session. A download that
-- the one before began goes on under the new one.
ALTER TABLE web_sessions ADD COLUMN replaced_by BLOB;
