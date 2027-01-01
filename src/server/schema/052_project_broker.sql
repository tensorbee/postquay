CREATE TABLE fleet_broker_requests (
    request_id TEXT PRIMARY KEY,
    project_id TEXT NOT NULL REFERENCES projects(project_id) ON DELETE CASCADE,
    channel_id TEXT NOT NULL REFERENCES channels(channel_id) ON DELETE CASCADE,
    requester_role TEXT,
    requester_account TEXT NOT NULL REFERENCES accounts(account_id),
    requester_name TEXT NOT NULL,
    operation_id TEXT NOT NULL,
    requested_role TEXT,
    body TEXT NOT NULL,
    source_json TEXT NOT NULL,
    created_at TEXT NOT NULL,
    visibility_seq INTEGER,
    UNIQUE (project_id, requester_account, operation_id)
) STRICT;

CREATE INDEX fleet_broker_by_project ON fleet_broker_requests(project_id, created_at, request_id);
CREATE INDEX fleet_broker_by_channel ON fleet_broker_requests(channel_id);

CREATE TABLE fleet_broker_steps (
    request_id TEXT NOT NULL REFERENCES fleet_broker_requests(request_id) ON DELETE CASCADE,
    action TEXT NOT NULL CHECK(action IN ('forward', 'answer', 'relay')),
    operation_id TEXT NOT NULL,
    actor_role TEXT NOT NULL,
    actor_account TEXT NOT NULL REFERENCES accounts(account_id),
    actor_name TEXT NOT NULL,
    coordinator_revision INTEGER,
    target_role TEXT,
    body TEXT NOT NULL,
    created_at TEXT NOT NULL,
    PRIMARY KEY (request_id, action)
) STRICT;

CREATE TRIGGER remove_retired_task_broker_notices
AFTER INSERT ON shared_task_retirements
BEGIN
    DELETE FROM fleet_broker_requests
    WHERE channel_id = NEW.channel_id AND json_extract(source_json, '$.task_id') = NEW.task_id;
END;
