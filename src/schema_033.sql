-- Fleet snapshots are tied to the local sign-in that validated their scope.
CREATE TABLE fleet_snapshots (
    profile_id TEXT NOT NULL REFERENCES profiles(profile_id) ON DELETE CASCADE,
    sign_in TEXT NOT NULL,
    project_name TEXT NOT NULL,
    checked_at TEXT NOT NULL,
    snapshot TEXT NOT NULL CHECK(json_valid(snapshot)),
    PRIMARY KEY (profile_id, project_name)
) STRICT;

CREATE TRIGGER fleet_snapshot_sign_in_changed
AFTER UPDATE OF credential_ref, desired_state, observed_state ON profiles
WHEN OLD.credential_ref IS NOT NEW.credential_ref
    OR NEW.desired_state <> 'signed_in' OR NEW.observed_state IN ('logged_out', 'reauth_required')
BEGIN
    DELETE FROM fleet_snapshots WHERE profile_id = NEW.profile_id;
END;
