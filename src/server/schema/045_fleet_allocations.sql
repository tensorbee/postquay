CREATE TABLE fleet_lock_releases (
    project_id TEXT NOT NULL REFERENCES projects(project_id) ON DELETE CASCADE,
    holder_role TEXT NOT NULL,
    operation_id TEXT NOT NULL CHECK(length(operation_id) = 36),
    audit_id TEXT NOT NULL UNIQUE CHECK(length(audit_id) = 36),
    lock_key TEXT NOT NULL,
    holder_epoch INTEGER NOT NULL CHECK(holder_epoch > 0),
    actor_account_id TEXT NOT NULL REFERENCES accounts(account_id),
    actor_device_id TEXT NOT NULL REFERENCES devices(device_id),
    occurred_at TEXT NOT NULL,
    PRIMARY KEY(project_id, holder_role, operation_id)
) STRICT;

CREATE TABLE fleet_sequence_pools (
    project_id TEXT NOT NULL REFERENCES projects(project_id) ON DELETE CASCADE,
    name TEXT NOT NULL,
    prefix TEXT NOT NULL,
    initial_value INTEGER NOT NULL CHECK(initial_value >= 0),
    last_value INTEGER NOT NULL CHECK(last_value >= initial_value - 1),
    PRIMARY KEY(project_id, name)
) STRICT;

CREATE TABLE fleet_sequence_receipts (
    project_id TEXT NOT NULL,
    pool TEXT NOT NULL,
    role_name TEXT NOT NULL,
    operation_id TEXT NOT NULL CHECK(length(operation_id) = 36),
    lease_epoch INTEGER NOT NULL CHECK(lease_epoch > 0),
    first_value INTEGER NOT NULL CHECK(first_value >= 0),
    last_value INTEGER NOT NULL CHECK(last_value >= first_value),
    PRIMARY KEY(project_id, pool, role_name, operation_id),
    FOREIGN KEY(project_id, pool) REFERENCES fleet_sequence_pools(project_id, name) ON DELETE CASCADE
) STRICT;

CREATE TRIGGER fleet_lock_release_immutable
BEFORE UPDATE ON fleet_lock_releases
BEGIN
    SELECT RAISE(ABORT, 'fleet lock releases are immutable');
END;

CREATE TRIGGER fleet_sequence_receipt_immutable
BEFORE UPDATE ON fleet_sequence_receipts
BEGIN
    SELECT RAISE(ABORT, 'fleet sequence receipts are immutable');
END;
