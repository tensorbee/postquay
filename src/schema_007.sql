-- Postquay journal schema 7 (F-026). Installed inside one transaction with
-- PRAGMA user_version = 7 by src/journal.rs.
--
-- Explicit per-send queue consent: `allow_queue` defaults to 0, so a send is
-- never queued unless the caller asked for it. A consented row records when it
-- was queued and when it expires (24 hours, resolved decision 3); an uncertain
-- row records when its outcome became unknown. `payload` keeps the validated
-- send JSON needed to replay the same operation ID after a crash; it is never
-- a secret and never a message body in a log or listing.
--
-- `held_drafts` is separate from the outbox so a refused queued write leaves
-- the sync queue in the same transaction and receipts stay unambiguous. Its
-- CHECK accepts exactly the four S4-R3 reasons: a stale generation, a revoked
-- device grant, a revoked channel membership or a logged-out profile.

ALTER TABLE outbox ADD COLUMN allow_queue INTEGER NOT NULL DEFAULT 0
    CHECK(allow_queue IN (0,1));
ALTER TABLE outbox ADD COLUMN queued_at TEXT;
ALTER TABLE outbox ADD COLUMN uncertain_since TEXT;
ALTER TABLE outbox ADD COLUMN payload TEXT;

CREATE TABLE held_drafts (
    channel_id TEXT NOT NULL REFERENCES channels(channel_id) ON DELETE CASCADE,
    sender_agent_id TEXT NOT NULL,
    operation_id TEXT NOT NULL CHECK(length(operation_id) = 36),
    message_id TEXT NOT NULL CHECK(length(message_id) = 36),
    generation INTEGER NOT NULL CHECK(generation >= 1),
    digest TEXT NOT NULL, payload TEXT NOT NULL,
    reason TEXT NOT NULL CHECK(reason IN
        ('stale_generation','grant_revoked','membership_revoked','profile_logged_out')),
    held_at TEXT NOT NULL,
    PRIMARY KEY (channel_id, sender_agent_id, operation_id)
) STRICT;

CREATE INDEX held_drafts_by_channel ON held_drafts(channel_id, held_at);
