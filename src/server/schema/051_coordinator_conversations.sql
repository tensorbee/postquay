CREATE TABLE fleet_coordinator_requests (
    request_id TEXT PRIMARY KEY CHECK(length(request_id) = 36),
    project_id TEXT NOT NULL REFERENCES projects(project_id) ON DELETE CASCADE,
    channel_id TEXT NOT NULL REFERENCES channels(channel_id) ON DELETE CASCADE,
    operator_account_id TEXT NOT NULL REFERENCES accounts(account_id),
    operator_name TEXT NOT NULL,
    operation_id TEXT NOT NULL CHECK(length(operation_id) = 36),
    request_digest TEXT NOT NULL,
    subject TEXT NOT NULL,
    body TEXT NOT NULL,
    created_at TEXT NOT NULL,
    retired_at TEXT,
    UNIQUE (project_id, operator_account_id, operation_id)
) STRICT;

CREATE INDEX coordinator_requests_in_project
    ON fleet_coordinator_requests(project_id, created_at DESC, request_id DESC);
CREATE INDEX coordinator_requests_in_channel
    ON fleet_coordinator_requests(channel_id, created_at, request_id);

CREATE TABLE fleet_coordinator_actions (
    request_id TEXT NOT NULL REFERENCES fleet_coordinator_requests(request_id) ON DELETE CASCADE,
    kind TEXT NOT NULL CHECK(kind IN ('acknowledged', 'reply')),
    operation_id TEXT NOT NULL CHECK(length(operation_id) = 36),
    account_id TEXT NOT NULL REFERENCES accounts(account_id),
    device_id TEXT NOT NULL REFERENCES devices(device_id),
    account_name TEXT NOT NULL,
    role TEXT NOT NULL,
    revision INTEGER NOT NULL,
    body TEXT NOT NULL,
    body_digest TEXT NOT NULL,
    created_at TEXT NOT NULL,
    PRIMARY KEY (request_id, kind)
) STRICT;
