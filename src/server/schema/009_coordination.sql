-- Server schema 009 (F-034). Optional channel coordination, a role revision,
-- one session-bound execution lease and per-recipient notice receipts.
--
-- `channel_coordinators` holds exactly one row per channel: a nullable holder
-- is the "zero or one coordinator" rule. `revision` starts at 0, advances by
-- exactly one on every committed role change and is independent of
-- `channels.generation`. `self_request` is the per-channel vacant-role policy
-- (S6-R6): 1 delegates the role to the channel's members, 0 requires an admin
-- grant. A policy change never touches the revision. `lease_fencing` is the
-- durable last fencing number of the channel's role leases; it is incremented
-- in the same transaction as each lease insert, so a fencing number is never
-- reused even after S08 retention removes old `coordinator_leases` rows.
-- Migration 009 backfills every channel, including archived ones, with a
-- vacant row at revision 0, `self_request = 1` and `lease_fencing = 0`.
--
-- `coordinator_leases` is the single live execution lease for the role. Its
-- expiry is `agent_sessions.last_seen + 300 s` (S6-R3), extended by the
-- heartbeat. The partial unique index is the database backstop for one active
-- lease per channel; fencing numbers only increase and are never reused.
--
-- `notice_receipts` records delivery and acknowledgement separately from the
-- durable `coordinator_changed` event. One receipt per active member per
-- committed change; `notice` is a state word, never free text.

CREATE TABLE channel_coordinators (
    channel_id TEXT PRIMARY KEY REFERENCES channels(channel_id) ON DELETE CASCADE,
    holder_agent_id TEXT REFERENCES channel_agents(agent_id),
    revision INTEGER NOT NULL CHECK(revision >= 0),
    self_request INTEGER NOT NULL DEFAULT 1 CHECK(self_request IN (0, 1)),
    lease_fencing INTEGER NOT NULL DEFAULT 0 CHECK(lease_fencing >= 0),
    updated_at TEXT NOT NULL,
    updated_by_agent_id TEXT REFERENCES channel_agents(agent_id),
    updated_by_account_id TEXT REFERENCES accounts(account_id)
) STRICT;

INSERT INTO channel_coordinators
    (channel_id, holder_agent_id, revision, self_request, lease_fencing, updated_at,
     updated_by_agent_id, updated_by_account_id)
SELECT channel_id, NULL, 0, 1, 0, created_at, NULL, NULL
FROM channels;

CREATE TABLE coordinator_leases (
    channel_id TEXT NOT NULL REFERENCES channels(channel_id) ON DELETE CASCADE,
    lease_id TEXT NOT NULL CHECK(length(lease_id) = 36),
    holder_agent_id TEXT NOT NULL REFERENCES channel_agents(agent_id),
    session_id TEXT NOT NULL REFERENCES agent_sessions(session_id),
    device_id TEXT NOT NULL REFERENCES devices(device_id),
    fencing INTEGER NOT NULL CHECK(fencing >= 1),
    granted_at TEXT NOT NULL,
    expires_at TEXT NOT NULL,
    renewed_at TEXT,
    state TEXT NOT NULL CHECK(state IN ('active', 'ended', 'superseded')),
    PRIMARY KEY (channel_id, lease_id)
) STRICT;

CREATE UNIQUE INDEX coordinator_leases_one_active
    ON coordinator_leases(channel_id) WHERE state = 'active';
CREATE INDEX coordinator_leases_by_channel
    ON coordinator_leases(channel_id, state);
CREATE INDEX coordinator_leases_by_session
    ON coordinator_leases(session_id, state);

CREATE TABLE notice_receipts (
    channel_id TEXT NOT NULL,
    event_id TEXT NOT NULL,
    recipient_agent_id TEXT NOT NULL REFERENCES channel_agents(agent_id),
    revision INTEGER NOT NULL CHECK(revision >= 0),
    notice TEXT NOT NULL CHECK(notice IN
        ('change', 'stand_down', 'activation', 'work_changed')),
    delivered_at TEXT,
    acknowledged_at TEXT,
    created_at TEXT NOT NULL,
    PRIMARY KEY (channel_id, event_id, recipient_agent_id),
    FOREIGN KEY (channel_id, event_id) REFERENCES events(channel_id, event_id)
) STRICT;

CREATE INDEX notice_receipts_by_recipient
    ON notice_receipts(channel_id, recipient_agent_id, revision);
CREATE INDEX notice_receipts_undelivered
    ON notice_receipts(channel_id, recipient_agent_id) WHERE delivered_at IS NULL;
