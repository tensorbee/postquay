-- Postquay journal schema 2 (F-019). Installed inside one transaction with
-- PRAGMA user_version = 2 by src/journal.rs.
--
-- A profile is non-secret metadata for one remote sign-in. The refresh secret
-- lives only in the OS credential store under `credential_ref`; the access
-- token lives only in service memory. There is no profiles.json and no sidecar
-- file. Profile runtime state is in memory; the service thread persists the
-- observed state and last error here.

CREATE TABLE profiles (
    profile_id TEXT PRIMARY KEY NOT NULL CHECK (length(profile_id) = 36),
    name TEXT NOT NULL UNIQUE,
    origin TEXT NOT NULL,
    organisation_id TEXT,
    organisation_name TEXT,
    subject TEXT,
    account_id TEXT,
    device_id TEXT,
    credential_ref TEXT,
    desired_state TEXT NOT NULL DEFAULT 'signed_out'
        CHECK (desired_state IN ('signed_in', 'signed_out')),
    observed_state TEXT NOT NULL DEFAULT 'signed_out'
        CHECK (observed_state IN (
            'signed_out', 'connected', 'offline', 'reauth_required', 'logged_out', 'locked'
        )),
    last_error TEXT,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL
) STRICT;
