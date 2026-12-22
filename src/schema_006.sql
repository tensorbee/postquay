-- Postquay journal schema 6 (F-024). Installed inside one transaction with
-- PRAGMA user_version = 6 by src/journal.rs.
--
-- One contiguous catch-up cursor per (channel, device). `last_seq` is the last
-- server sequence stored locally; `snapshot_head` pins a rebuild in progress and
-- `snapshot_generation` pins the generation observed on its first page so later
-- pages cannot be served against a moved generation; `state` is the honest sync
-- state. Local channels get no row. The cursor is never advanced past a missing
-- sequence.
--
-- `memberships.origin` records where a membership came from. `local` is a
-- locally created agent, `remote_self` is this profile's own membership on the
-- server and `remote_peer` is an ingested remote actor. The marker is the
-- safety boundary (S4-R2): a peer row is never bindable and never carries the
-- local account identity. The migration backfills every membership of a
-- profile-owned channel to `remote_self`; later rows are written explicitly.

ALTER TABLE memberships ADD COLUMN origin TEXT NOT NULL DEFAULT 'local'
    CHECK(origin IN ('local','remote_self','remote_peer'));
UPDATE memberships SET origin = 'remote_self'
    WHERE channel_id IN (SELECT channel_id FROM channels WHERE profile_id IS NOT NULL);

CREATE TABLE sync_cursors (
    channel_id TEXT NOT NULL REFERENCES channels(channel_id) ON DELETE CASCADE,
    device_id TEXT NOT NULL CHECK(length(device_id) = 36),
    last_seq INTEGER NOT NULL DEFAULT 0 CHECK(last_seq >= 0),
    snapshot_head INTEGER,
    snapshot_generation INTEGER,
    state TEXT NOT NULL DEFAULT 'idle'
        CHECK(state IN ('idle','catching_up','snapshot','blocked')),
    last_error TEXT, updated_at TEXT NOT NULL,
    PRIMARY KEY (channel_id, device_id)
) STRICT;
