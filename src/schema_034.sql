-- Last server policy verified for an authenticated channel. Used while offline.
CREATE TABLE channel_content_policy_snapshots (
    profile_id TEXT NOT NULL REFERENCES profiles(profile_id) ON DELETE CASCADE,
    remote_channel_id TEXT NOT NULL,
    sign_in TEXT NOT NULL,
    rules_json TEXT NOT NULL CHECK(json_valid(rules_json)),
    verified_at TEXT NOT NULL,
    PRIMARY KEY (profile_id, remote_channel_id)
) STRICT;

CREATE TRIGGER content_policy_sign_in_changed
AFTER UPDATE OF credential_ref, desired_state, observed_state ON profiles
WHEN OLD.credential_ref IS NOT NEW.credential_ref
    OR NEW.desired_state <> 'signed_in' OR NEW.observed_state IN ('logged_out', 'reauth_required')
BEGIN
    DELETE FROM channel_content_policy_snapshots WHERE profile_id = NEW.profile_id;
END;
