CREATE TABLE fleet_operator_send_receipts (
    project_id TEXT NOT NULL REFERENCES projects(project_id) ON DELETE CASCADE,
    channel_id TEXT NOT NULL REFERENCES channels(channel_id) ON DELETE CASCADE,
    operator_account_id TEXT NOT NULL REFERENCES accounts(account_id),
    operation_id TEXT NOT NULL CHECK(length(operation_id) = 36),
    request_digest TEXT NOT NULL CHECK(length(request_digest) = 64),
    result_json TEXT NOT NULL CHECK(json_valid(result_json)),
    PRIMARY KEY (project_id, operator_account_id, operation_id)
) STRICT;

CREATE INDEX fleet_operator_sends_by_channel ON fleet_operator_send_receipts(channel_id);
