-- Postquay journal schema 3 (F-022). Installed inside one transaction with
-- PRAGMA user_version = 3 by src/journal.rs.
--
-- Channels gain the profile that owns them and the remote channel identity
-- assigned by the server. Existing channels stay local (NULL/NULL). The
-- remote operation ID is persisted before the create request so a retry after
-- a lost response replays the same server operation instead of creating a
-- second channel. Memberships record the first event the member may read;
-- existing local memberships default to full history.
--
-- No profiles.json and no sidecar file: profile state stays in memory and only
-- the service thread writes this journal.

ALTER TABLE channels ADD COLUMN profile_id TEXT
    REFERENCES profiles(profile_id) ON DELETE RESTRICT;
ALTER TABLE channels ADD COLUMN remote_channel_id TEXT;
ALTER TABLE channels ADD COLUMN remote_operation_id TEXT;
ALTER TABLE channels ADD COLUMN remote_agent_name TEXT;
ALTER TABLE channels ADD COLUMN remote_visibility TEXT;
CREATE UNIQUE INDEX channels_scoped_name
    ON channels(COALESCE(profile_id, 'local'), name);
CREATE UNIQUE INDEX channels_remote_id
    ON channels(profile_id, remote_channel_id) WHERE remote_channel_id IS NOT NULL;
CREATE INDEX channels_by_profile ON channels(profile_id, name);
ALTER TABLE memberships ADD COLUMN visible_from_seq INTEGER NOT NULL DEFAULT 1
    CHECK (visible_from_seq >= 1);
