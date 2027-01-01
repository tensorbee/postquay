CREATE TABLE fleet_handoffs (
    project_id TEXT NOT NULL,
    role_name TEXT NOT NULL,
    version INTEGER NOT NULL CHECK(version > 0),
    operation_id TEXT NOT NULL CHECK(length(operation_id) = 36),
    author_account_id TEXT NOT NULL REFERENCES accounts(account_id),
    author_device_id TEXT NOT NULL REFERENCES devices(device_id),
    note TEXT NOT NULL CHECK(length(note) BETWEEN 1 AND 4096),
    created_at TEXT NOT NULL,
    PRIMARY KEY(project_id, role_name, version),
    UNIQUE(project_id, role_name, author_account_id, operation_id),
    FOREIGN KEY(project_id, role_name) REFERENCES project_roles(project_id, name) ON DELETE CASCADE
) STRICT;

CREATE TRIGGER fleet_handoffs_immutable
BEFORE UPDATE ON fleet_handoffs
BEGIN
    SELECT RAISE(ABORT, 'fleet handoffs are immutable');
END;
