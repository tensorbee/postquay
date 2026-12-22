-- Server schema 005 (F-064). Agent sessions only.
--
-- An agent session binds one channel agent to the authenticated account and
-- one enrolled device. The hostname label is copied from `devices` at session
-- start so a later device alias changes only future sessions. One active row
-- exists per (channel, agent, device); ended and revoked rows stay as history
-- and are omitted by the roster. `events` already carries the seven nullable
-- attribution columns since 001 with an all-row immutability trigger, so this
-- migration adds no events ALTER and no second trigger.

CREATE TABLE agent_sessions (
    session_id TEXT PRIMARY KEY NOT NULL CHECK (length(session_id) = 36),
    org_id TEXT NOT NULL REFERENCES organisations(org_id),
    channel_id TEXT NOT NULL REFERENCES channels(channel_id) ON DELETE CASCADE,
    agent_id TEXT NOT NULL REFERENCES channel_agents(agent_id),
    account_id TEXT NOT NULL REFERENCES accounts(account_id),
    device_id TEXT NOT NULL REFERENCES devices(device_id),
    hostname_label TEXT NOT NULL CHECK (length(hostname_label) BETWEEN 1 AND 64),
    tool_label TEXT CHECK (tool_label IS NULL OR length(tool_label) BETWEEN 1 AND 32),
    started_at TEXT NOT NULL,
    last_seen TEXT NOT NULL,
    ended_at TEXT,
    revoked_at TEXT
) STRICT;

CREATE UNIQUE INDEX agent_sessions_active
    ON agent_sessions(channel_id, agent_id, device_id)
    WHERE ended_at IS NULL AND revoked_at IS NULL;
CREATE INDEX agent_sessions_by_channel ON agent_sessions(channel_id, last_seen);
