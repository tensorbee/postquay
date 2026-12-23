-- Postquay journal schema 10 (F-033). Execution leases and effect intents.
--
-- `claim_leases` records the server lease a profile worker acquired, so a
-- restart can renew or release it instead of losing track. `state` is the
-- client's projection of the server claim state; `expires_at` is the server
-- expiry. A lease is never revived locally after a failed renew.
--
-- `claim_effect_intents` records the intent before any external action. An
-- `intent` or `started` row with no `completed` becomes `uncertain` on start and
-- blocks a new local claim on that message until it is resolved. `effect_ref`
-- is an opaque external reference and is never logged.

CREATE TABLE claim_leases (
    lease_id TEXT PRIMARY KEY NOT NULL CHECK(length(lease_id) = 36),
    channel_id TEXT NOT NULL REFERENCES channels(channel_id) ON DELETE CASCADE,
    message_id TEXT NOT NULL CHECK(length(message_id) = 36),
    fencing INTEGER NOT NULL CHECK(fencing >= 1),
    agent_id TEXT NOT NULL CHECK(length(agent_id) = 36),
    session_id TEXT NOT NULL CHECK(length(session_id) = 36),
    device_id TEXT NOT NULL CHECK(length(device_id) = 36),
    state TEXT NOT NULL CHECK(state IN ('active','released','expired','superseded')),
    expires_at TEXT NOT NULL,
    renewed_at TEXT,
    created_at TEXT NOT NULL
) STRICT;

CREATE INDEX claim_leases_by_channel ON claim_leases(channel_id, state);
CREATE INDEX claim_leases_by_message ON claim_leases(channel_id, message_id, state);

CREATE TABLE claim_effect_intents (
    effect_id TEXT PRIMARY KEY NOT NULL CHECK(length(effect_id) = 36),
    lease_id TEXT NOT NULL REFERENCES claim_leases(lease_id) ON DELETE CASCADE,
    channel_id TEXT NOT NULL REFERENCES channels(channel_id) ON DELETE CASCADE,
    message_id TEXT NOT NULL CHECK(length(message_id) = 36),
    phase TEXT NOT NULL CHECK(phase IN ('intent','started','completed','uncertain')),
    effect_ref TEXT NOT NULL CHECK(length(effect_ref) BETWEEN 1 AND 256),
    resolution TEXT CHECK(resolution IS NULL OR resolution IN
        ('completed','not_started','unknown_accepted')),
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL
) STRICT;

CREATE INDEX claim_effect_intents_by_message
    ON claim_effect_intents(channel_id, message_id, phase);
