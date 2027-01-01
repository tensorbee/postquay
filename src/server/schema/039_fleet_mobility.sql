ALTER TABLE role_leases ADD COLUMN acknowledged_seq INTEGER NOT NULL DEFAULT 0
    CHECK(acknowledged_seq >= 0);
ALTER TABLE role_leases ADD COLUMN mailbox_agent_id TEXT;
ALTER TABLE role_leases ADD COLUMN visible_from_seq INTEGER NOT NULL DEFAULT 1
    CHECK(visible_from_seq >= 1);
ALTER TABLE role_leases ADD COLUMN observed_alert INTEGER NOT NULL DEFAULT 0
    CHECK(observed_alert >= 0);

UPDATE role_leases SET (mailbox_agent_id, visible_from_seq) = (
    SELECT m.agent_id, m.visible_from_seq
    FROM channel_memberships m
    JOIN channels c ON c.channel_id = m.channel_id
    JOIN projects p ON p.project_id = c.project_id AND p.name = c.name
    WHERE c.project_id = role_leases.project_id AND m.account_id = role_leases.account_id
      AND m.state = 'active'
    ORDER BY m.joined_at, m.agent_id LIMIT 1
) WHERE EXISTS (
    SELECT 1 FROM channel_memberships m JOIN channels c ON c.channel_id = m.channel_id
    JOIN projects p ON p.project_id = c.project_id AND p.name = c.name
    WHERE c.project_id = role_leases.project_id AND m.account_id = role_leases.account_id
      AND m.state = 'active'
);

CREATE TABLE fleet_handovers (
    project_id TEXT NOT NULL REFERENCES projects(project_id),
    role_name TEXT NOT NULL,
    operation_id TEXT NOT NULL,
    account_id TEXT NOT NULL REFERENCES accounts(account_id),
    device_id TEXT NOT NULL REFERENCES devices(device_id),
    previous_device_id TEXT NOT NULL REFERENCES devices(device_id),
    lease_epoch INTEGER NOT NULL,
    acknowledged_seq INTEGER NOT NULL,
    request_digest TEXT NOT NULL,
    occurred_at TEXT NOT NULL,
    PRIMARY KEY (project_id, role_name, operation_id)
) STRICT;

CREATE TABLE fleet_coordinators (
    project_id TEXT PRIMARY KEY REFERENCES projects(project_id),
    role_name TEXT NOT NULL,
    revision INTEGER NOT NULL CHECK(revision > 0),
    status TEXT NOT NULL CHECK(status IN ('active', 'offline')),
    heartbeat_seconds INTEGER NOT NULL CHECK(heartbeat_seconds BETWEEN 1 AND 3600),
    standby_grace_seconds INTEGER NOT NULL CHECK(standby_grace_seconds BETWEEN 0 AND 3600),
    standby_enabled INTEGER NOT NULL CHECK(standby_enabled IN (0, 1)),
    offline_since TEXT,
    FOREIGN KEY (project_id, role_name) REFERENCES project_roles(project_id, name)
) STRICT;

CREATE TABLE fleet_deputies (
    project_id TEXT NOT NULL REFERENCES projects(project_id),
    role_name TEXT NOT NULL,
    rank INTEGER NOT NULL CHECK(rank >= 0),
    PRIMARY KEY (project_id, role_name),
    UNIQUE (project_id, rank),
    FOREIGN KEY (project_id, role_name) REFERENCES project_roles(project_id, name)
) STRICT;

CREATE TABLE fleet_coordinator_alerts (
    alert_id INTEGER PRIMARY KEY,
    project_id TEXT NOT NULL REFERENCES projects(project_id),
    revision INTEGER NOT NULL,
    role_name TEXT NOT NULL,
    occurred_at TEXT NOT NULL,
    UNIQUE (project_id, revision)
) STRICT;

CREATE TABLE fleet_locks (
    project_id TEXT NOT NULL REFERENCES projects(project_id),
    lock_key TEXT NOT NULL,
    holder_role TEXT NOT NULL,
    holder_epoch INTEGER NOT NULL,
    held_since TEXT NOT NULL,
    PRIMARY KEY (project_id, lock_key),
    FOREIGN KEY (project_id, holder_role) REFERENCES project_roles(project_id, name)
) STRICT;

CREATE TABLE fleet_lock_reclaims (
    audit_id TEXT PRIMARY KEY CHECK(length(audit_id) = 36),
    project_id TEXT NOT NULL REFERENCES projects(project_id),
    lock_key TEXT NOT NULL,
    holder_role TEXT NOT NULL,
    holder_epoch INTEGER NOT NULL,
    actor_account_id TEXT NOT NULL REFERENCES accounts(account_id),
    actor_device_id TEXT NOT NULL REFERENCES devices(device_id),
    reason TEXT NOT NULL,
    occurred_at TEXT NOT NULL
) STRICT;
