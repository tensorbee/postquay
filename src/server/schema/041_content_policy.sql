-- Editable pre-send policy rules owned by the tenant that enforces them.
CREATE TABLE organisation_content_policies (
    org_id TEXT PRIMARY KEY NOT NULL REFERENCES organisations(org_id) ON DELETE CASCADE,
    rules_json TEXT NOT NULL CHECK(json_valid(rules_json)),
    updated_at TEXT NOT NULL
) STRICT;

CREATE TABLE project_content_policies (
    project_id TEXT PRIMARY KEY NOT NULL REFERENCES projects(project_id) ON DELETE CASCADE,
    rules_json TEXT NOT NULL CHECK(json_valid(rules_json)),
    updated_at TEXT NOT NULL
) STRICT;
