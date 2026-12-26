-- Postquay journal schema 17 (F-054). Legacy share adapter state.
--
-- `legacy_attachments` is one local channel bound to one role of an assumed v1
-- legacy share. The share root is canonical and never a symlink or reparse
-- point. `role_map_json` holds the two distinct local agent names mapped to
-- OWNER and INFRA; it is validated before any write. `state` is `idle` while
-- the adapter is stopped, `running` while it polls and publishes, `frozen`
-- when a missing mount, a channel mismatch or a held writer lock stops writes,
-- and `retired` after F-056 activates the replacement channel (a retired row
-- is a plain local channel: no adapter, no role lock and no share write).
-- `freeze_reason` is NULL unless the state is frozen.
--
-- `legacy_ingest` is the dedup map for live peer messages. The primary key is
-- (channel_id, legacy_message_id); `message_id` is the preserved original ID
-- and `sender_role` keeps the original role as provenance. `manifest_digest`
-- is the full share manifest digest, used by F-055/F-056 parity.
--
-- `legacy_publish` is the durable publish queue for locally committed
-- messages. F-054 writes `pending`, `published` and `failed`; F-056 writes
-- `held` at freeze and returns it to `pending` at rollback. A pending row is
-- never lost: `messages::publish` inserts it inside the message transaction.
--
-- A failed migration leaves schema 16 intact; this file runs inside the one
-- migration transaction in src/journal.rs. Server 001-015 stay byte-identical
-- (S10-R1).

CREATE TABLE legacy_attachments (
    channel_id TEXT PRIMARY KEY REFERENCES channels(channel_id) ON DELETE CASCADE,
    share_root TEXT NOT NULL,
    role TEXT NOT NULL CHECK(role IN ('OWNER','INFRA')),
    role_map_json TEXT NOT NULL CHECK(length(role_map_json) BETWEEN 2 AND 4096),
    legacy_channel_id TEXT NOT NULL CHECK(length(legacy_channel_id) = 36),
    protocol_version INTEGER NOT NULL CHECK(protocol_version = 1),
    poll_interval_ms INTEGER NOT NULL DEFAULT 1000
        CHECK(poll_interval_ms BETWEEN 250 AND 60000),
    state TEXT NOT NULL CHECK(state IN ('idle','running','frozen','retired')),
    freeze_reason TEXT CHECK(freeze_reason IS NULL OR freeze_reason IN
        ('missing_mount','channel_mismatch','writer_conflict','cutover')),
    attached_at TEXT NOT NULL,
    last_scan_at TEXT,
    last_publish_at TEXT,
    last_error TEXT,
    updated_at TEXT NOT NULL
) STRICT;

CREATE TABLE legacy_ingest (
    channel_id TEXT NOT NULL REFERENCES channels(channel_id) ON DELETE CASCADE,
    legacy_message_id TEXT NOT NULL CHECK(length(legacy_message_id) = 36),
    message_id TEXT NOT NULL CHECK(length(message_id) = 36),
    sender_role TEXT NOT NULL CHECK(sender_role IN ('OWNER','INFRA')),
    manifest_digest TEXT CHECK(manifest_digest IS NULL OR length(manifest_digest) = 64),
    ingested_at TEXT NOT NULL,
    PRIMARY KEY (channel_id, legacy_message_id),
    FOREIGN KEY (channel_id, message_id)
        REFERENCES messages(channel_id, message_id) ON DELETE CASCADE
) STRICT;

CREATE TABLE legacy_publish (
    channel_id TEXT NOT NULL,
    message_id TEXT NOT NULL,
    state TEXT NOT NULL CHECK(state IN ('pending','published','failed','held')),
    attempts INTEGER NOT NULL DEFAULT 0 CHECK(attempts >= 0),
    last_error TEXT,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    published_at TEXT,
    PRIMARY KEY (channel_id, message_id),
    FOREIGN KEY (channel_id, message_id)
        REFERENCES messages(channel_id, message_id) ON DELETE CASCADE
) STRICT;

CREATE INDEX legacy_publish_by_state ON legacy_publish(channel_id, state);
