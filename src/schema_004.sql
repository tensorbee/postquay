-- Local journal schema 4 (F-064): immutable send-time attribution snapshots.
--
-- Every message keeps the seven identity fields that were true when it was
-- written. `sender_agent_id` remains the agent ID; the display snapshot is
-- copied from the validated session grant inside the same messages/events/outbox
-- transaction. Pre-migration rows default to `unknown`, which is honest rather
-- than guessed from today's membership name. A later rename, reassignment or
-- logout never rewrites a committed row.

ALTER TABLE messages ADD COLUMN actor_agent_name TEXT NOT NULL DEFAULT 'unknown';
ALTER TABLE messages ADD COLUMN actor_account_id TEXT NOT NULL DEFAULT 'unknown';
ALTER TABLE messages ADD COLUMN actor_username TEXT NOT NULL DEFAULT 'unknown';
ALTER TABLE messages ADD COLUMN actor_device_id TEXT NOT NULL DEFAULT 'unknown';
ALTER TABLE messages ADD COLUMN actor_hostname TEXT NOT NULL DEFAULT 'unknown';
ALTER TABLE messages ADD COLUMN actor_session_id TEXT NOT NULL DEFAULT 'unknown';
