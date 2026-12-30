-- Postquay journal schema 21 (SC42-001). Track active auto-drain continuation
-- on `sync_cursors` independently of `state` and `snapshot_head` so a running
-- channel auto-stopped mid-drain (generation raise or archive) survives
-- transient `blocked`, 409/410/gap/regression `snapshot_head = NULL`, and
-- post-snapshot tail replay without auto-syncing manually stopped channels.
ALTER TABLE sync_cursors
    ADD COLUMN drain_pending INTEGER NOT NULL DEFAULT 0
    CHECK(drain_pending IN (0, 1));
