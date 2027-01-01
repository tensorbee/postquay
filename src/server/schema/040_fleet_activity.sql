ALTER TABLE role_leases ADD COLUMN topic_acknowledged_seq INTEGER NOT NULL DEFAULT 0
    CHECK(topic_acknowledged_seq >= 0);
ALTER TABLE role_leases ADD COLUMN job_label TEXT;
ALTER TABLE role_leases ADD COLUMN job_stage TEXT;
ALTER TABLE role_leases ADD COLUMN job_progress INTEGER CHECK(job_progress BETWEEN 0 AND 100);
ALTER TABLE role_leases ADD COLUMN job_updated_at TEXT;

CREATE TABLE fleet_topics (
    project_id TEXT NOT NULL REFERENCES projects(project_id),
    name TEXT NOT NULL,
    created_at TEXT NOT NULL,
    PRIMARY KEY (project_id, name)
) STRICT;

CREATE TABLE fleet_topic_subscriptions (
    project_id TEXT NOT NULL,
    topic TEXT NOT NULL,
    role_name TEXT NOT NULL,
    PRIMARY KEY (project_id, topic, role_name),
    FOREIGN KEY (project_id, topic) REFERENCES fleet_topics(project_id, name),
    FOREIGN KEY (project_id, role_name) REFERENCES project_roles(project_id, name)
) STRICT;

CREATE TABLE fleet_topic_messages (
    seq INTEGER PRIMARY KEY,
    project_id TEXT NOT NULL,
    topic TEXT NOT NULL,
    message_id TEXT NOT NULL UNIQUE,
    sender_role TEXT NOT NULL,
    operation_id TEXT NOT NULL,
    kind TEXT NOT NULL CHECK(kind IN ('question', 'status')),
    subject TEXT NOT NULL,
    body TEXT NOT NULL,
    payload_digest TEXT NOT NULL,
    mentions_json TEXT NOT NULL CHECK(json_valid(mentions_json)),
    git_ref_json TEXT CHECK(git_ref_json IS NULL OR json_valid(git_ref_json)),
    blocking INTEGER NOT NULL CHECK(blocking IN (0, 1)),
    priority TEXT NOT NULL CHECK(priority IN ('low', 'normal', 'high', 'urgent')),
    created_at TEXT NOT NULL,
    UNIQUE (project_id, sender_role, operation_id),
    UNIQUE (project_id, seq),
    FOREIGN KEY (project_id, topic) REFERENCES fleet_topics(project_id, name),
    FOREIGN KEY (project_id, sender_role) REFERENCES project_roles(project_id, name)
) STRICT;

CREATE TABLE fleet_topic_deliveries (
    project_id TEXT NOT NULL,
    role_name TEXT NOT NULL,
    seq INTEGER NOT NULL,
    PRIMARY KEY (project_id, role_name, seq),
    FOREIGN KEY (project_id, role_name) REFERENCES project_roles(project_id, name),
    FOREIGN KEY (project_id, seq) REFERENCES fleet_topic_messages(project_id, seq)
) STRICT;

CREATE TABLE fleet_approval_observations (
    project_id TEXT NOT NULL,
    role_name TEXT NOT NULL,
    approval_id TEXT NOT NULL REFERENCES approvals(approval_id) ON DELETE CASCADE,
    PRIMARY KEY (project_id, role_name, approval_id),
    FOREIGN KEY (project_id, role_name) REFERENCES project_roles(project_id, name)
) STRICT;
