CREATE TABLE fleet_action_requests (
    request_id TEXT PRIMARY KEY CHECK(length(request_id) = 36),
    project_id TEXT NOT NULL REFERENCES projects(project_id) ON DELETE CASCADE,
    channel_id TEXT NOT NULL REFERENCES channels(channel_id) ON DELETE CASCADE,
    role_name TEXT NOT NULL,
    requester_account_id TEXT NOT NULL REFERENCES accounts(account_id),
    requester_device_id TEXT NOT NULL REFERENCES devices(device_id),
    lease_epoch INTEGER NOT NULL CHECK(lease_epoch > 0),
    operation_id TEXT NOT NULL CHECK(length(operation_id) = 36),
    request_digest TEXT NOT NULL CHECK(length(request_digest) = 64),
    action_class TEXT NOT NULL,
    target TEXT NOT NULL,
    scope TEXT NOT NULL,
    artifact_digest TEXT NOT NULL CHECK(length(artifact_digest) = 64),
    reason TEXT,
    requested_at TEXT NOT NULL,
    expires_at TEXT NOT NULL,
    UNIQUE(project_id, role_name, operation_id),
    FOREIGN KEY (project_id, role_name)
        REFERENCES project_roles(project_id, name) ON DELETE CASCADE
) STRICT;

CREATE INDEX fleet_action_requests_by_channel ON fleet_action_requests(channel_id);
CREATE INDEX fleet_action_requests_by_role ON fleet_action_requests(project_id, role_name, expires_at);

CREATE TABLE fleet_action_decisions (
    request_id TEXT PRIMARY KEY REFERENCES fleet_action_requests(request_id) ON DELETE CASCADE,
    result TEXT NOT NULL CHECK(result IN ('approved', 'rejected')),
    operator_account_id TEXT NOT NULL REFERENCES accounts(account_id),
    proof TEXT NOT NULL CHECK(proof IN ('password', 'passkey')),
    decided_at TEXT NOT NULL,
    signed_payload TEXT NOT NULL CHECK(json_valid(signed_payload)),
    signature TEXT NOT NULL,
    public_key TEXT NOT NULL
) STRICT;

CREATE TABLE fleet_action_deliveries (
    request_id TEXT PRIMARY KEY REFERENCES fleet_action_decisions(request_id) ON DELETE CASCADE,
    project_id TEXT NOT NULL,
    role_name TEXT NOT NULL,
    decided_at TEXT NOT NULL,
    observed_at TEXT,
    FOREIGN KEY (project_id, role_name)
        REFERENCES project_roles(project_id, name) ON DELETE CASCADE
) STRICT;

CREATE INDEX fleet_action_deliveries_pending
    ON fleet_action_deliveries(project_id, role_name, decided_at, request_id)
    WHERE observed_at IS NULL;

CREATE TRIGGER fleet_action_request_immutable
BEFORE UPDATE ON fleet_action_requests
BEGIN
    SELECT RAISE(ABORT, 'fleet action requests are immutable');
END;

CREATE TRIGGER fleet_action_decision_immutable
BEFORE UPDATE ON fleet_action_decisions
BEGIN
    SELECT RAISE(ABORT, 'fleet action decisions are immutable');
END;
