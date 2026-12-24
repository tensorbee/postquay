-- Server schema 008 (F-033). Exclusive work claims, leases, fencing,
-- effect checkpoints, durable work ownership and shared mutation receipts.
--
-- Work ownership is durable and separate from execution leases and immutable
-- authorship. `work_id` is the thread root's message ID. A committed root
-- question starts one row at revision 1 with the recipient as holder, or NULL
-- for a broadcast. A standalone status starts no work row. Migration 008
-- backfills every committed root question; later stories move or clear the row.
--
-- `claims` is one expiring execution lease per addressed message. The partial
-- unique index `claims_one_active` is the database backstop for one active
-- claim per message; the single writer and the counter transaction are the
-- arbitration. `claim_fencing_counters` keeps the last fencing number even if
-- a later retention story removes old claim rows, so a number is never reused.
--
-- `claim_effects` records the intent, start and terminal state of one external
-- effect. Phases move forward only; `completed` is terminal and an unresolved
-- `uncertain` row blocks a new claim and a later transfer. `effect_ref` is an
-- opaque reference (job, ticket or deployment ID), never a body, subject, name
-- or token.
--
-- `mutation_receipts` is the shared account-keyed receipt table for every
-- mutation from F-033 onward. The account is the key because operator actions
-- have an account and no agent; `actor_agent_id` is nullable and informational
-- only. `result_json` carries IDs, integers and state words only and is bounded
-- to 4096 bytes; free text is rejected before insert.

CREATE TABLE work_assignments (
    channel_id TEXT NOT NULL REFERENCES channels(channel_id) ON DELETE CASCADE,
    work_id TEXT NOT NULL CHECK(length(work_id) = 36),
    holder_agent_id TEXT REFERENCES channel_agents(agent_id),
    revision INTEGER NOT NULL CHECK(revision >= 1),
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    PRIMARY KEY (channel_id, work_id),
    FOREIGN KEY (channel_id, work_id) REFERENCES messages(channel_id, message_id)
) STRICT;

INSERT INTO work_assignments
    (channel_id, work_id, holder_agent_id, revision, created_at, updated_at)
SELECT channel_id, message_id, recipient_agent_id, 1, created_at, created_at
FROM messages
WHERE parent_id IS NULL AND kind = 'question';

CREATE TABLE claims (
    channel_id TEXT NOT NULL REFERENCES channels(channel_id) ON DELETE CASCADE,
    message_id TEXT NOT NULL CHECK(length(message_id) = 36),
    lease_id TEXT NOT NULL CHECK(length(lease_id) = 36),
    holder_agent_id TEXT NOT NULL REFERENCES channel_agents(agent_id),
    session_id TEXT NOT NULL REFERENCES agent_sessions(session_id),
    device_id TEXT NOT NULL REFERENCES devices(device_id),
    fencing INTEGER NOT NULL CHECK(fencing >= 1),
    state TEXT NOT NULL CHECK(state IN
        ('active','released','expired','superseded','revoked')),
    granted_at TEXT NOT NULL,
    expires_at TEXT NOT NULL,
    renewed_at TEXT,
    released_at TEXT,
    PRIMARY KEY (channel_id, lease_id),
    FOREIGN KEY (channel_id, message_id) REFERENCES messages(channel_id, message_id)
) STRICT;

CREATE UNIQUE INDEX claims_one_active
    ON claims(channel_id, message_id) WHERE state = 'active';
CREATE INDEX claims_by_message ON claims(channel_id, message_id, state);

CREATE TABLE claim_fencing_counters (
    channel_id TEXT NOT NULL REFERENCES channels(channel_id) ON DELETE CASCADE,
    message_id TEXT NOT NULL CHECK(length(message_id) = 36),
    last_fencing INTEGER NOT NULL CHECK(last_fencing >= 1),
    PRIMARY KEY (channel_id, message_id),
    FOREIGN KEY (channel_id, message_id) REFERENCES messages(channel_id, message_id)
) STRICT;

CREATE TABLE claim_effects (
    channel_id TEXT NOT NULL REFERENCES channels(channel_id) ON DELETE CASCADE,
    effect_id TEXT NOT NULL CHECK(length(effect_id) = 36),
    message_id TEXT NOT NULL CHECK(length(message_id) = 36),
    lease_id TEXT NOT NULL,
    fencing INTEGER NOT NULL CHECK(fencing >= 1),
    holder_agent_id TEXT NOT NULL REFERENCES channel_agents(agent_id),
    effect_ref TEXT NOT NULL CHECK(length(effect_ref) BETWEEN 1 AND 256),
    phase TEXT NOT NULL CHECK(phase IN
        ('intent','started','completed','uncertain')),
    resolution TEXT CHECK(resolution IS NULL OR resolution IN
        ('completed','not_started','unknown_accepted')),
    resolved_by_agent_id TEXT REFERENCES channel_agents(agent_id),
    resolved_by_account_id TEXT REFERENCES accounts(account_id),
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    resolved_at TEXT,
    PRIMARY KEY (channel_id, effect_id),
    FOREIGN KEY (channel_id, message_id) REFERENCES messages(channel_id, message_id),
    FOREIGN KEY (channel_id, lease_id) REFERENCES claims(channel_id, lease_id),
    CHECK ((resolution IS NULL
            AND resolved_by_agent_id IS NULL
            AND resolved_by_account_id IS NULL
            AND resolved_at IS NULL)
        OR (resolution IS NOT NULL
            AND resolved_by_agent_id IS NOT NULL
            AND resolved_by_account_id IS NOT NULL
            AND resolved_at IS NOT NULL))
) STRICT;

CREATE INDEX claim_effects_by_message
    ON claim_effects(channel_id, message_id, phase);

CREATE TABLE mutation_receipts (
    channel_id TEXT NOT NULL REFERENCES channels(channel_id) ON DELETE CASCADE,
    actor_account_id TEXT NOT NULL REFERENCES accounts(account_id),
    operation_id TEXT NOT NULL CHECK(length(operation_id) = 36),
    actor_agent_id TEXT REFERENCES channel_agents(agent_id),
    digest TEXT NOT NULL CHECK(length(digest) = 64),
    kind TEXT NOT NULL CHECK(length(kind) BETWEEN 1 AND 32),
    result_json TEXT NOT NULL CHECK(length(result_json) <= 4096),
    created_at TEXT NOT NULL,
    PRIMARY KEY (channel_id, actor_account_id, operation_id)
) STRICT;

CREATE INDEX mutation_receipts_by_account
    ON mutation_receipts(actor_account_id, operation_id);
