CREATE TABLE projects (
    project_id TEXT PRIMARY KEY CHECK(length(project_id) = 36),
    org_id TEXT NOT NULL REFERENCES organisations(org_id),
    name TEXT NOT NULL,
    kind TEXT NOT NULL CHECK(kind IN ('implicit', 'fleet')),
    created_at TEXT NOT NULL
) STRICT;

CREATE UNIQUE INDEX fleet_projects_by_name ON projects (org_id, name) WHERE kind = 'fleet';

CREATE TABLE project_memberships (
    project_id TEXT NOT NULL REFERENCES projects(project_id) ON DELETE CASCADE,
    account_id TEXT NOT NULL REFERENCES accounts(account_id),
    can_admin INTEGER NOT NULL CHECK(can_admin IN (0, 1)),
    PRIMARY KEY (project_id, account_id)
) STRICT;

CREATE TABLE project_repositories (
    project_id TEXT NOT NULL REFERENCES projects(project_id) ON DELETE CASCADE,
    name TEXT NOT NULL,
    PRIMARY KEY (project_id, name)
) STRICT;

CREATE TABLE project_roles (
    project_id TEXT NOT NULL REFERENCES projects(project_id) ON DELETE CASCADE,
    name TEXT NOT NULL,
    PRIMARY KEY (project_id, name)
) STRICT;

CREATE TABLE role_leases (
    project_id TEXT NOT NULL,
    role_name TEXT NOT NULL,
    account_id TEXT NOT NULL REFERENCES accounts(account_id),
    device_id TEXT NOT NULL REFERENCES devices(device_id),
    lease_epoch INTEGER NOT NULL CHECK(lease_epoch > 0),
    status TEXT NOT NULL CHECK(status IN ('active', 'offline', 'released')),
    machine_name TEXT NOT NULL,
    harness TEXT NOT NULL,
    repo TEXT NOT NULL,
    worktree_path TEXT NOT NULL,
    branch TEXT,
    head_sha TEXT,
    resume_command TEXT NOT NULL,
    last_heartbeat_utc TEXT NOT NULL,
    active_job_summary TEXT,
    PRIMARY KEY (project_id, role_name),
    FOREIGN KEY (project_id, role_name) REFERENCES project_roles(project_id, name),
    FOREIGN KEY (project_id, repo) REFERENCES project_repositories(project_id, name)
) STRICT;

ALTER TABLE channels ADD COLUMN project_id TEXT REFERENCES projects(project_id);
CREATE INDEX channels_by_project ON channels (project_id);

INSERT INTO projects (project_id, org_id, name, kind, created_at)
SELECT channel_id, org_id, name, 'implicit', created_at FROM channels;
UPDATE channels SET project_id = channel_id;

CREATE TRIGGER project_from_legacy_channel
AFTER INSERT ON channels WHEN NEW.project_id IS NULL
BEGIN
    INSERT INTO projects (project_id, org_id, name, kind, created_at)
    VALUES (NEW.channel_id, NEW.org_id, NEW.name, 'implicit', NEW.created_at);
    UPDATE channels SET project_id = NEW.channel_id WHERE channel_id = NEW.channel_id;
END;

CREATE TRIGGER channel_project_same_org
BEFORE INSERT ON channels WHEN NEW.project_id IS NOT NULL
    AND NOT EXISTS(SELECT 1 FROM projects WHERE project_id = NEW.project_id AND org_id = NEW.org_id)
BEGIN
    SELECT RAISE(ABORT, 'channel project must belong to organisation');
END;

CREATE TRIGGER delete_implicit_project_with_channel
AFTER DELETE ON channels
BEGIN
    DELETE FROM projects WHERE project_id = OLD.project_id AND kind = 'implicit';
END;
