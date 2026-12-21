-- Server schema 004 (F-021). Channels, agent names, memberships and
-- invitations.
--
-- A channel gains its short name, display name, visibility, history policy,
-- creator and lifecycle state. The partial unique index on (org_id, name)
-- gives the database the winner among concurrent channel creations. An
-- optional client operation_id is deduplicated per (org_id, creator) with a
-- digest of the validated body so a replay returns the same channel and a
-- changed body is a conflict.
--
-- channel_agent_names is the single table of every name ever used in a
-- channel. Its primary key enforces uniqueness including retired names, so a
-- rename in F-064 only sets retired_at and adds the new name. channel_agents
-- holds one row per agent; the short name lives only in channel_agent_names.
--
-- A channel membership records the role and the first sequence the member may
-- read (visible_from_seq). It is a visibility rule, not retention.
--
-- An invitation is bound to an intended account and a reserved agent name. It
-- stores only the SHA-256 hex of the 256-bit secret and expires after 15
-- minutes. A partial unique index prevents two pending reservations of the
-- same name; expired rows are swept inside the writer transaction so they
-- never block a name.

ALTER TABLE channels ADD COLUMN name TEXT NOT NULL DEFAULT '';
ALTER TABLE channels ADD COLUMN display_name TEXT NOT NULL DEFAULT '';
ALTER TABLE channels ADD COLUMN visibility TEXT NOT NULL DEFAULT 'private'
    CHECK(visibility IN ('private', 'team_open'));
ALTER TABLE channels ADD COLUMN history_policy TEXT NOT NULL DEFAULT 'from_join'
    CHECK(history_policy IN ('full', 'from_join'));
ALTER TABLE channels ADD COLUMN created_by TEXT REFERENCES accounts(account_id);
ALTER TABLE channels ADD COLUMN state TEXT NOT NULL DEFAULT 'open'
    CHECK(state IN ('open', 'archived'));
ALTER TABLE channels ADD COLUMN operation_id TEXT;
ALTER TABLE channels ADD COLUMN operation_digest TEXT
    CHECK(operation_digest IS NULL OR length(operation_digest) = 64);

CREATE UNIQUE INDEX channels_by_org_name ON channels (org_id, name)
    WHERE name <> '';
CREATE UNIQUE INDEX channels_by_operation ON channels (org_id, created_by, operation_id)
    WHERE operation_id IS NOT NULL;

CREATE TABLE channel_agents (
    agent_id TEXT PRIMARY KEY CHECK(length(agent_id) = 36),
    channel_id TEXT NOT NULL REFERENCES channels(channel_id) ON DELETE CASCADE,
    account_id TEXT NOT NULL REFERENCES accounts(account_id),
    state TEXT NOT NULL CHECK(state IN ('active', 'retired')),
    created_at TEXT NOT NULL
) STRICT;

CREATE TABLE channel_agent_names (
    channel_id TEXT NOT NULL REFERENCES channels(channel_id) ON DELETE CASCADE,
    name TEXT NOT NULL,
    agent_id TEXT NOT NULL REFERENCES channel_agents(agent_id),
    retired_at TEXT,
    PRIMARY KEY (channel_id, name)
) STRICT;

CREATE TABLE channel_memberships (
    channel_id TEXT NOT NULL REFERENCES channels(channel_id) ON DELETE CASCADE,
    agent_id TEXT NOT NULL REFERENCES channel_agents(agent_id),
    account_id TEXT NOT NULL REFERENCES accounts(account_id),
    device_id TEXT NOT NULL REFERENCES devices(device_id),
    role TEXT NOT NULL CHECK(role IN ('admin', 'member')),
    visible_from_seq INTEGER NOT NULL CHECK(visible_from_seq >= 1),
    state TEXT NOT NULL CHECK(state IN ('active', 'revoked')),
    joined_at TEXT NOT NULL,
    PRIMARY KEY (channel_id, agent_id)
) STRICT;

CREATE INDEX channel_memberships_by_account ON channel_memberships (channel_id, account_id);
CREATE INDEX channel_memberships_by_visible ON channel_memberships (channel_id, visible_from_seq);

CREATE TABLE invitations (
    invite_id TEXT PRIMARY KEY CHECK(length(invite_id) = 36),
    org_id TEXT NOT NULL REFERENCES organisations(org_id),
    channel_id TEXT NOT NULL REFERENCES channels(channel_id),
    intended_account_id TEXT NOT NULL REFERENCES accounts(account_id),
    reserved_agent_name TEXT NOT NULL,
    secret_hash TEXT NOT NULL CHECK(length(secret_hash) = 64),
    created_by TEXT NOT NULL REFERENCES accounts(account_id),
    created_at TEXT NOT NULL,
    expires_at TEXT NOT NULL,
    consumed_at TEXT,
    consumed_by_account_id TEXT REFERENCES accounts(account_id),
    consumed_agent_id TEXT REFERENCES channel_agents(agent_id),
    state TEXT NOT NULL CHECK(state IN ('pending', 'consumed', 'expired', 'revoked'))
) STRICT;

CREATE UNIQUE INDEX pending_invitation_name ON invitations (channel_id, reserved_agent_name)
    WHERE state = 'pending';
CREATE INDEX invitations_by_expiry ON invitations (expires_at);
CREATE INDEX invitations_by_channel ON invitations (channel_id, state);
