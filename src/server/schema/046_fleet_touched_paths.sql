CREATE TABLE fleet_touched_paths (
    project_id TEXT NOT NULL,
    role_name TEXT NOT NULL,
    lease_epoch INTEGER NOT NULL CHECK(lease_epoch > 0),
    repo TEXT NOT NULL,
    branch TEXT NOT NULL,
    path TEXT NOT NULL,
    PRIMARY KEY (project_id, role_name, path),
    FOREIGN KEY (project_id, role_name)
        REFERENCES role_leases(project_id, role_name) ON DELETE CASCADE
) STRICT;

CREATE INDEX fleet_touched_paths_by_repo
    ON fleet_touched_paths(project_id, repo, path, role_name);

CREATE TRIGGER fleet_touched_paths_clear
AFTER UPDATE OF lease_epoch, repo, branch, status, job_label ON role_leases
WHEN NEW.lease_epoch <> OLD.lease_epoch
    OR NEW.repo <> OLD.repo
    OR NEW.branch IS NOT OLD.branch
    OR NEW.status <> 'active'
    OR (OLD.job_label IS NOT NULL AND NEW.job_label IS NULL)
BEGIN
    DELETE FROM fleet_touched_paths WHERE project_id = OLD.project_id AND role_name = OLD.role_name;
END;
