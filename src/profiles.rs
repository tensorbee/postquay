//! Local profile metadata and runtime state (journal schema 2).
//!
//! The journal stores non-secret metadata only: the credential reference is a
//! keyring key, never a secret. Refresh secrets live in the OS credential store;
//! access tokens live in service memory and are lost on restart. There is no
//! `profiles.json` and no sidecar file. Only the service thread writes the
//! journal, and it persists the observed state and last error.

use crate::client::credential::{CredentialStore, StoreStatus};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use serde_json::Value;
use std::collections::HashMap;
use std::time::SystemTime;

pub const SIGNED_IN: &str = "signed_in";
pub const SIGNED_OUT: &str = "signed_out";
pub const CONNECTED: &str = "connected";
pub const OFFLINE: &str = "offline";
pub const REAUTH_REQUIRED: &str = "reauth_required";
pub const LOGGED_OUT: &str = "logged_out";
pub const LOCKED: &str = "locked";

#[derive(Debug)]
pub enum ProfileError {
    Storage,
    Conflict,
    NotFound,
}

impl ProfileError {
    pub fn code(&self) -> &'static str {
        match self {
            Self::Storage => "journal_error",
            Self::Conflict => "profile_exists",
            Self::NotFound => "invalid_profile",
        }
    }

    pub fn description(&self) -> &'static str {
        match self {
            Self::Storage => "The local profile record could not be read or written.",
            Self::Conflict => "A signed-in profile with this name already exists.",
            Self::NotFound => "The profile does not exist.",
        }
    }
}

impl From<rusqlite::Error> for ProfileError {
    fn from(_error: rusqlite::Error) -> Self {
        Self::Storage
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProfileRow {
    pub profile_id: String,
    pub name: String,
    pub origin: String,
    pub organisation_id: Option<String>,
    pub organisation_name: Option<String>,
    pub subject: Option<String>,
    pub account_id: Option<String>,
    pub device_id: Option<String>,
    pub credential_ref: Option<String>,
    pub desired_state: String,
    pub observed_state: String,
    pub last_error: Option<String>,
}

impl ProfileRow {
    /// Signed in, and the server has not ended it. A profile whose credential
    /// ended still wants to be signed in, but only a new link can do that.
    pub fn is_connected(&self) -> bool {
        self.desired_state == SIGNED_IN && self.observed_state != REAUTH_REQUIRED
    }
}

/// The metadata written by `login_complete`.
pub struct NewProfile<'a> {
    pub profile_id: &'a str,
    pub name: &'a str,
    pub origin: &'a str,
    pub organisation_id: Option<&'a str>,
    pub organisation_name: Option<&'a str>,
    pub subject: Option<&'a str>,
    pub account_id: &'a str,
    pub device_id: &'a str,
    pub credential_ref: &'a str,
    pub now: SystemTime,
}

pub fn find_by_name(
    connection: &Connection,
    name: &str,
) -> Result<Option<ProfileRow>, ProfileError> {
    connection
        .query_row(
            "SELECT profile_id, name, origin, organisation_id, organisation_name,
                    subject, account_id, device_id, credential_ref, desired_state,
                    observed_state, last_error
             FROM profiles WHERE name = ?1",
            params![name],
            row_to_profile,
        )
        .optional()
        .map_err(ProfileError::from)
}

/// Whether an administrator ended this sign-in, rather than it running out. An
/// open connection hears `membership_lapsed` for the same reasons.
pub fn is_revoked(last_error: Option<&str>) -> bool {
    matches!(
        last_error,
        Some("device_revoked" | "grant_revoked" | "membership_lapsed")
    )
}

/// Whether the server ended this sign-in, so that only a new one helps. A stored
/// secret says nothing about that. A lost secret or a crash is looked at again.
fn ended_by_server(row: &ProfileRow) -> bool {
    row.observed_state == REAUTH_REQUIRED
        && !matches!(
            row.last_error.as_deref(),
            None | Some(
                "credential_not_found"
                    | "credential_store_unavailable"
                    | "worker_panic"
                    | "worker_unavailable"
            )
        )
}

pub fn find_by_id(
    connection: &Connection,
    profile_id: &str,
) -> Result<Option<ProfileRow>, ProfileError> {
    connection
        .query_row(
            "SELECT profile_id, name, origin, organisation_id, organisation_name,
                    subject, account_id, device_id, credential_ref, desired_state,
                    observed_state, last_error
             FROM profiles WHERE profile_id = ?1",
            params![profile_id],
            row_to_profile,
        )
        .optional()
        .map_err(ProfileError::from)
}

pub fn list(connection: &Connection) -> Result<Vec<ProfileRow>, ProfileError> {
    let mut statement = connection.prepare(
        "SELECT profile_id, name, origin, organisation_id, organisation_name,
                subject, account_id, device_id, credential_ref, desired_state,
                observed_state, last_error
         FROM profiles ORDER BY name",
    )?;
    let rows = statement
        .query_map([], row_to_profile)?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(rows)
}

/// Insert a new signed-in profile, or replace the metadata of an existing
/// disconnected row with the same name. A connected row with that name is a
/// conflict. One transaction.
pub fn upsert_signed_in(
    connection: &mut Connection,
    profile: &NewProfile<'_>,
) -> Result<ProfileRow, ProfileError> {
    upsert_signed_in_inner(connection, profile, false)
}

/// Like `upsert_signed_in`, but permits replacing a row SQLite still shows as
/// connected when the daemon holds an unpersisted `pending_logout` or non-lock
/// `pending_stream_auth` for that exact `profile_id` (LC46-001).
pub fn upsert_signed_in_replacing(
    connection: &mut Connection,
    profile: &NewProfile<'_>,
) -> Result<ProfileRow, ProfileError> {
    upsert_signed_in_inner(connection, profile, true)
}

fn upsert_signed_in_inner(
    connection: &mut Connection,
    profile: &NewProfile<'_>,
    replace_connected: bool,
) -> Result<ProfileRow, ProfileError> {
    let now = crate::server::events::rfc3339_utc(profile.now);
    let transaction = connection
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(ProfileError::from)?;

    let existing: Option<(String, bool)> = transaction
        .query_row(
            "SELECT profile_id, desired_state = ?2 AND observed_state <> ?3
             FROM profiles WHERE name = ?1",
            params![profile.name, SIGNED_IN, REAUTH_REQUIRED],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .map_err(ProfileError::from)?;

    let profile_id = match existing {
        Some((existing_id, true)) if !replace_connected || existing_id != profile.profile_id => {
            return Err(ProfileError::Conflict);
        }
        Some((profile_id, _)) => {
            transaction
                .execute(
                    "UPDATE profiles
                 SET origin = ?1, organisation_id = ?2, organisation_name = ?3,
                     subject = ?4, account_id = ?5, device_id = ?6,
                     credential_ref = ?7, desired_state = ?8, observed_state = ?9,
                     last_error = NULL, updated_at = ?10
                 WHERE profile_id = ?11",
                    params![
                        profile.origin,
                        profile.organisation_id,
                        profile.organisation_name,
                        profile.subject,
                        profile.account_id,
                        profile.device_id,
                        profile.credential_ref,
                        SIGNED_IN,
                        CONNECTED,
                        now,
                        profile_id
                    ],
                )
                .map_err(ProfileError::from)?;
            profile_id
        }
        None => {
            transaction
                .execute(
                    "INSERT INTO profiles
                     (profile_id, name, origin, organisation_id, organisation_name,
                      subject, account_id, device_id, credential_ref, desired_state,
                      observed_state, last_error, created_at, updated_at)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, NULL, ?12, ?12)",
                    params![
                        profile.profile_id,
                        profile.name,
                        profile.origin,
                        profile.organisation_id,
                        profile.organisation_name,
                        profile.subject,
                        profile.account_id,
                        profile.device_id,
                        profile.credential_ref,
                        SIGNED_IN,
                        CONNECTED,
                        now
                    ],
                )
                .map_err(ProfileError::from)?;
            profile.profile_id.to_owned()
        }
    };

    // Re-login reactivates the same profile id and unpauses its channels in the
    // same transaction so a DB error can never leave ProfileRuntime or channels
    // out of sync with the signed-in profile row (LC37C-001).
    resume_profile_channels(&transaction, &profile_id, profile.now)?;
    transaction.commit().map_err(ProfileError::from)?;
    find_by_id(connection, &profile_id)?.ok_or(ProfileError::NotFound)
}

/// Record the observed state and last error for one profile.
pub fn set_observed(
    connection: &Connection,
    profile_id: &str,
    desired_state: &str,
    observed_state: &str,
    last_error: Option<&str>,
    now: SystemTime,
) -> Result<(), ProfileError> {
    let now = crate::server::events::rfc3339_utc(now);
    connection
        .execute(
            "UPDATE profiles
             SET desired_state = ?1, observed_state = ?2, last_error = ?3, updated_at = ?4
             WHERE profile_id = ?5",
            params![desired_state, observed_state, last_error, now, profile_id],
        )
        .map_err(ProfileError::from)?;
    Ok(())
}

/// Atomically record a profile's observed state and pause its channels inside
/// one IMMEDIATE transaction so a partial SQLite fault never leaves split
/// profile/channel state (LC38D-02).
pub fn set_observed_and_pause_channels(
    connection: &mut Connection,
    profile_id: &str,
    desired_state: &str,
    observed_state: &str,
    last_error: Option<&str>,
    channel_observed: &str,
    now: SystemTime,
) -> Result<(), ProfileError> {
    let transaction = connection
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(ProfileError::from)?;
    set_observed(
        &transaction,
        profile_id,
        desired_state,
        observed_state,
        last_error,
        now,
    )?;
    pause_profile_channels(&transaction, profile_id, channel_observed, now)?;
    transaction.commit().map_err(ProfileError::from)
}

/// Atomically record a profile's observed state and reopen its locked channels
/// inside one IMMEDIATE transaction (LC38D-02).
pub fn set_observed_and_reopen_channels(
    connection: &mut Connection,
    profile_id: &str,
    desired_state: &str,
    observed_state: &str,
    last_error: Option<&str>,
    now: SystemTime,
) -> Result<(), ProfileError> {
    let transaction = connection
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(ProfileError::from)?;
    set_observed(
        &transaction,
        profile_id,
        desired_state,
        observed_state,
        last_error,
        now,
    )?;
    reopen_profile_channels(&transaction, profile_id, now)?;
    transaction.commit().map_err(ProfileError::from)
}

/// In-memory runtime state for one signed-in profile. The refresh secret stays
/// in the credential store and access tokens stay in the profile's worker
/// thread; only status is mirrored here so the service thread can render it and
/// persist it. Workers publish status through channels and never open the
/// journal.
pub struct RuntimeProfile {
    pub profile_id: String,
    pub name: String,
    pub origin: String,
    pub organisation_id: Option<String>,
    pub organisation_name: Option<String>,
    pub subject: Option<String>,
    pub account_id: Option<String>,
    pub device_id: Option<String>,
    pub credential_ref: Option<String>,
    /// One of `connected`, `offline`, `reauth_required` or `locked`.
    pub status: String,
    pub last_sync: Option<String>,
    pub last_error: Option<String>,
}

impl RuntimeProfile {
    /// The profile bar label: online, offline or reauth_required.
    pub fn connection(&self) -> &'static str {
        connection_label(&self.status)
    }
}

/// Map a stored or runtime status to the profile bar connection label.
pub fn connection_label(status: &str) -> &'static str {
    match status {
        CONNECTED => "online",
        OFFLINE => "offline",
        REAUTH_REQUIRED | LOCKED => "reauth_required",
        _ => "offline",
    }
}

/// Profile runtime state held by the service. No sidecar file is used.
#[derive(Default)]
pub struct ProfileRuntime {
    entries: HashMap<String, RuntimeProfile>,
    /// A command needed the secret of a locked profile.
    look_for_open_store: std::cell::Cell<bool>,
}

impl ProfileRuntime {
    pub fn empty() -> Self {
        Self::default()
    }

    /// Reload profile rows at service start. Access tokens are gone; refresh
    /// secrets are read from the injected store. When no profile row exists the
    /// store is never probed. A locked or missing store marks rows `locked`
    /// instead of failing the daemon, and a profile that cannot authenticate
    /// pauses only its own channels.
    pub fn restore(
        connection: &mut Connection,
        store: &dyn CredentialStore,
        now: SystemTime,
    ) -> Result<Self, ProfileError> {
        let rows = list(connection)?;
        let signed_in: Vec<ProfileRow> = rows
            .into_iter()
            .filter(|row| row.desired_state == SIGNED_IN)
            .collect();
        if signed_in.is_empty() {
            return Ok(Self::empty());
        }

        let mut runtime = Self::empty();
        let status = store.status();
        for row in signed_in {
            let (observed, last_error): (&str, Option<&str>) = match status {
                _ if ended_by_server(&row) => (REAUTH_REQUIRED, row.last_error.as_deref()),
                StoreStatus::Available => match row.credential_ref.as_deref() {
                    Some(reference) => match store.load(reference) {
                        Ok(_) => (OFFLINE, None),
                        Err(crate::client::credential::CredentialError::NotFound) => {
                            (REAUTH_REQUIRED, Some("credential_not_found"))
                        }
                        Err(_) => (LOCKED, Some("credential_store_unavailable")),
                    },
                    None => (REAUTH_REQUIRED, Some("credential_not_found")),
                },
                StoreStatus::Locked | StoreStatus::Missing => {
                    (LOCKED, Some("credential_store_unavailable"))
                }
            };
            if observed == LOCKED || observed == REAUTH_REQUIRED {
                set_observed_and_pause_channels(
                    connection,
                    &row.profile_id,
                    SIGNED_IN,
                    observed,
                    last_error,
                    observed,
                    now,
                )?;
            } else {
                set_observed_and_reopen_channels(
                    connection,
                    &row.profile_id,
                    SIGNED_IN,
                    observed,
                    last_error,
                    now,
                )?;
            }
            let last_error = last_error.map(str::to_owned);
            runtime.entries.insert(
                row.profile_id.clone(),
                RuntimeProfile {
                    profile_id: row.profile_id,
                    name: row.name,
                    origin: row.origin,
                    organisation_id: row.organisation_id,
                    organisation_name: row.organisation_name,
                    subject: row.subject,
                    account_id: row.account_id,
                    device_id: row.device_id,
                    credential_ref: row.credential_ref,
                    status: observed.to_owned(),
                    last_sync: None,
                    last_error,
                },
            );
        }
        Ok(runtime)
    }

    pub fn status(&self, profile_id: &str) -> Option<&str> {
        self.by_id(profile_id).map(|entry| entry.status.as_str())
    }

    /// Somebody may have opened the credential store, so do not wait to ask it.
    pub fn look_for_open_store(&self) {
        self.look_for_open_store.set(true);
    }

    pub fn take_look_for_open_store(&self) -> bool {
        self.look_for_open_store.take()
    }

    /// Iterate over the signed-in profiles restored at service start. Used to
    /// start one worker per profile after readiness.
    pub fn profiles(&self) -> impl Iterator<Item = &RuntimeProfile> {
        self.entries.values()
    }

    pub fn by_id(&self, profile_id: &str) -> Option<&RuntimeProfile> {
        self.entries.get(profile_id)
    }

    pub fn by_id_mut(&mut self, profile_id: &str) -> Option<&mut RuntimeProfile> {
        self.entries.get_mut(profile_id)
    }

    pub fn insert(&mut self, profile: RuntimeProfile) {
        self.entries.insert(profile.profile_id.clone(), profile);
    }

    pub fn remove_by_name(&mut self, name: &str) -> bool {
        let id = self
            .entries
            .values()
            .find(|profile| profile.name == name)
            .map(|profile| profile.profile_id.clone());
        match id {
            Some(id) => self.entries.remove(&id).is_some(),
            None => false,
        }
    }

    #[cfg(test)]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

/// Pause only the channels owned by one profile: desired state is unchanged and
/// observed state becomes `reauth_required` (or `locked`). Local channels and
/// every other profile are untouched. So is a channel whose state records
/// something signing in cannot undo, such as a purge or an archive. The end of
/// a membership stays in `last_error` too: it protects the local history.
pub fn pause_profile_channels(
    connection: &Connection,
    profile_id: &str,
    observed: &str,
    now: SystemTime,
) -> Result<(), ProfileError> {
    let now = crate::server::events::rfc3339_utc(now);
    connection
        .execute(
            "UPDATE channels
             SET observed_state = ?1,
                 last_error = CASE WHEN last_error IN ('membership_revoked', 'channel_purged')
                                   THEN last_error ELSE ?2 END,
                 updated_at = ?3
             WHERE profile_id = ?4
               AND observed_state NOT IN ('purged', 'membership_revoked', 'archived',
                                          'detached', 'provisioning')",
            params![observed, observed, now, profile_id],
        )
        .map_err(ProfileError::from)?;
    Ok(())
}

/// Clear a reauthentication pause after a successful re-login. Observed state
/// follows the operator's desired state again; no remote write happens here.
pub fn resume_profile_channels(
    connection: &Connection,
    profile_id: &str,
    now: SystemTime,
) -> Result<(), ProfileError> {
    let now = crate::server::events::rfc3339_utc(now);
    connection
        .execute(
            "UPDATE channels
             SET observed_state = desired_state,
                 last_error = CASE WHEN last_error IN ('membership_revoked', 'channel_purged')
                                   THEN last_error END,
                 updated_at = ?1
             WHERE profile_id = ?2
               AND observed_state NOT IN ('purged', 'membership_revoked', 'archived',
                                          'detached', 'provisioning')",
            params![now, profile_id],
        )
        .map_err(ProfileError::from)?;
    Ok(())
}

/// The same where only the credential store was closed. A channel that rested
/// for another reason is not touched.
pub fn reopen_profile_channels(
    connection: &Connection,
    profile_id: &str,
    now: SystemTime,
) -> Result<(), ProfileError> {
    connection
        .execute(
            "UPDATE channels
             SET observed_state = desired_state,
                 last_error = CASE WHEN last_error IN ('membership_revoked', 'channel_purged')
                                   THEN last_error END,
                 updated_at = ?1
             WHERE profile_id = ?2 AND observed_state IN (?3, ?4)",
            params![
                crate::server::events::rfc3339_utc(now),
                profile_id,
                LOCKED,
                REAUTH_REQUIRED
            ],
        )
        .map_err(ProfileError::from)?;
    Ok(())
}

/// Journal rows merged with in-memory runtime state for `profile list` and the
/// channel list. `all` includes signed-out (logged-out) rows.
pub fn profile_values(
    connection: &Connection,
    runtime: &ProfileRuntime,
    all: bool,
) -> Result<Vec<Value>, ProfileError> {
    let rows = list(connection)?;
    let mut values = Vec::new();
    for row in rows {
        let entry = runtime.by_id(&row.profile_id);
        let (desired_state, observed_state) = match entry {
            Some(entry) if entry.status == LOGGED_OUT => (SIGNED_OUT, LOGGED_OUT),
            Some(entry) if row.desired_state == SIGNED_IN => {
                (row.desired_state.as_str(), entry.status.as_str())
            }
            _ => (row.desired_state.as_str(), row.observed_state.as_str()),
        };
        if !all && desired_state != SIGNED_IN {
            continue;
        }
        let connection_label = match entry {
            Some(entry) if desired_state == SIGNED_IN => entry.connection(),
            _ => connection_label(observed_state),
        };
        let last_sync = entry.and_then(|entry| entry.last_sync.clone());
        let last_error = entry
            .and_then(|entry| entry.last_error.clone())
            .or_else(|| row.last_error.clone());
        let origin = entry
            .map(|entry| entry.origin.clone())
            .unwrap_or(row.origin);
        let organisation_id = entry
            .map(|entry| entry.organisation_id.clone())
            .unwrap_or(row.organisation_id);
        let organisation_name = entry
            .map(|entry| entry.organisation_name.clone())
            .unwrap_or(row.organisation_name);
        let subject = entry
            .map(|entry| entry.subject.clone())
            .unwrap_or(row.subject);
        let account_id = entry
            .map(|entry| entry.account_id.clone())
            .unwrap_or(row.account_id);
        let device_id = entry
            .map(|entry| entry.device_id.clone())
            .unwrap_or(row.device_id);
        values.push(serde_json::json!({
            "profile_id": row.profile_id,
            "name": row.name,
            "origin": origin,
            "organisation_id": organisation_id,
            "organisation_name": organisation_name,
            "subject": subject,
            "account_id": account_id,
            "device_id": device_id,
            "desired_state": desired_state,
            "observed_state": observed_state,
            "connection": connection_label,
            "last_sync": last_sync,
            "last_error": last_error,
        }));
    }
    Ok(values)
}

fn row_to_profile(row: &rusqlite::Row<'_>) -> rusqlite::Result<ProfileRow> {
    Ok(ProfileRow {
        profile_id: row.get(0)?,
        name: row.get(1)?,
        origin: row.get(2)?,
        organisation_id: row.get(3)?,
        organisation_name: row.get(4)?,
        subject: row.get(5)?,
        account_id: row.get(6)?,
        device_id: row.get(7)?,
        credential_ref: row.get(8)?,
        desired_state: row.get(9)?,
        observed_state: row.get(10)?,
        last_error: row.get(11)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client::credential::MemoryStore;
    use crate::journal::Journal;
    use std::time::Duration;
    use zeroize::Zeroizing;

    fn journal() -> Journal {
        Journal::open_in_memory().expect("journal")
    }

    fn profile(name: &str) -> NewProfile<'_> {
        NewProfile {
            profile_id: "00000000-0000-4000-8000-000000000001",
            name,
            origin: "https://comms.example.test",
            organisation_id: None,
            organisation_name: None,
            subject: Some("subject-1"),
            account_id: "account-1",
            device_id: "device-1",
            credential_ref: "postquay/00000000-0000-4000-8000-000000000001",
            now: SystemTime::UNIX_EPOCH + Duration::from_secs(1_000),
        }
    }

    #[test]
    fn inserts_a_signed_in_profile_and_refuses_a_second_signed_in_name() {
        let mut journal = journal();
        let row =
            upsert_signed_in(journal.connection_mut(), &profile("engineering")).expect("insert");
        assert_eq!(row.desired_state, SIGNED_IN);
        assert_eq!(row.observed_state, CONNECTED);
        assert_eq!(
            row.credential_ref.as_deref(),
            Some("postquay/00000000-0000-4000-8000-000000000001")
        );

        let error = upsert_signed_in(journal.connection_mut(), &profile("engineering"))
            .expect_err("conflict");
        assert_eq!(error.code(), "profile_exists");
        assert_eq!(list(journal.connection()).unwrap().len(), 1);
    }

    #[test]
    fn replaces_a_signed_out_row_without_changing_its_profile_id() {
        let mut journal = journal();
        let row =
            upsert_signed_in(journal.connection_mut(), &profile("engineering")).expect("insert");
        set_observed(
            journal.connection(),
            &row.profile_id,
            SIGNED_OUT,
            LOGGED_OUT,
            None,
            SystemTime::UNIX_EPOCH + Duration::from_secs(2_000),
        )
        .expect("sign out");

        let updated = upsert_signed_in(
            journal.connection_mut(),
            &NewProfile {
                profile_id: "00000000-0000-4000-8000-000000000099",
                ..profile("engineering")
            },
        )
        .expect("re-sign-in");
        assert_eq!(updated.profile_id, row.profile_id);
        assert_eq!(updated.desired_state, SIGNED_IN);
        assert_eq!(updated.observed_state, CONNECTED);
    }

    #[test]
    fn restore_marks_the_profile_offline_without_holding_a_token() {
        let mut journal = journal();
        let row =
            upsert_signed_in(journal.connection_mut(), &profile("engineering")).expect("insert");
        let store = MemoryStore::new();
        store
            .store(&row.credential_ref.clone().unwrap(), "pqr_synthetic")
            .expect("store secret");

        let runtime = ProfileRuntime::restore(
            journal.connection_mut(),
            &store,
            SystemTime::UNIX_EPOCH + Duration::from_secs(3_000),
        )
        .expect("restore");
        let entry = runtime.by_id(&row.profile_id).expect("profile");
        assert_eq!(entry.status, OFFLINE);
        assert_eq!(entry.origin, "https://comms.example.test");
        assert_eq!(entry.credential_ref, row.credential_ref);

        let restored = find_by_name(journal.connection(), "engineering")
            .unwrap()
            .unwrap();
        assert_eq!(restored.observed_state, OFFLINE);
        assert_eq!(restored.last_error, None);

        // A restart sees the same row and secret again.
        let again = ProfileRuntime::restore(
            journal.connection_mut(),
            &store,
            SystemTime::UNIX_EPOCH + Duration::from_secs(4_000),
        )
        .expect("restore again");
        assert_eq!(again.entries.len(), 1);
        assert_eq!(again.by_id(&row.profile_id).unwrap().status, OFFLINE);
    }

    /// The secret is still stored, but the server no longer accepts it.
    #[test]
    fn restore_remembers_that_the_server_ended_a_sign_in() {
        for (error, kept) in [
            ("device_revoked", true),
            ("invalid_token", true),
            ("worker_panic", false),
            ("credential_store_unavailable", false),
        ] {
            let mut journal = journal();
            let row = upsert_signed_in(journal.connection_mut(), &profile("engineering"))
                .expect("insert");
            let store = MemoryStore::new();
            store
                .store(&row.credential_ref.clone().unwrap(), "pqr_synthetic")
                .expect("store secret");
            let now = SystemTime::UNIX_EPOCH + Duration::from_secs(3_000);
            set_observed(
                journal.connection(),
                &row.profile_id,
                SIGNED_IN,
                REAUTH_REQUIRED,
                Some(error),
                now,
            )
            .unwrap();
            let runtime = ProfileRuntime::restore(journal.connection_mut(), &store, now).unwrap();
            let expected = if kept {
                (REAUTH_REQUIRED, Some(error))
            } else {
                (OFFLINE, None)
            };
            let entry = runtime.by_id(&row.profile_id).unwrap();
            assert_eq!((&*entry.status, entry.last_error.as_deref()), expected);
            let stored = find_by_id(journal.connection(), &row.profile_id)
                .unwrap()
                .unwrap();
            assert_eq!(
                (&*stored.observed_state, stored.last_error.as_deref()),
                expected
            );
            assert_eq!(
                stored.is_connected(),
                !kept,
                "whether a new link is refused"
            );
        }
    }

    #[test]
    fn restore_fails_closed_when_the_store_is_locked_or_the_secret_is_missing() {
        let mut journal = journal();
        let row =
            upsert_signed_in(journal.connection_mut(), &profile("engineering")).expect("insert");
        let store = MemoryStore::new();
        store.lock();
        journal
            .connection()
            .execute(
                "INSERT INTO channels
                 (channel_id, generation, name, desired_state, observed_state,
                  policy_revision, profile_id, remote_channel_id, created_at, updated_at)
                 VALUES ('00000000-0000-4000-8000-0000000000c1', 1, 'pilot', 'running',
                         'running', 0, ?1, 'r1', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
                params![row.profile_id],
            )
            .expect("channel");
        let channel = |journal: &crate::journal::Journal| -> String {
            journal
                .connection()
                .query_row("SELECT observed_state FROM channels", [], |row| row.get(0))
                .expect("channel state")
        };
        let runtime = ProfileRuntime::restore(
            journal.connection_mut(),
            &store,
            SystemTime::UNIX_EPOCH + Duration::from_secs(3_000),
        )
        .expect("restore");
        let entry = runtime.by_id(&row.profile_id).expect("profile");
        assert_eq!(entry.status, LOCKED);
        assert_eq!(channel(&journal), LOCKED);
        let locked = find_by_name(journal.connection(), "engineering")
            .unwrap()
            .unwrap();
        assert_eq!(locked.observed_state, LOCKED);
        assert_eq!(
            locked.last_error.as_deref(),
            Some("credential_store_unavailable")
        );

        store.unlock();
        let runtime = ProfileRuntime::restore(
            journal.connection_mut(),
            &store,
            SystemTime::UNIX_EPOCH + Duration::from_secs(3_100),
        )
        .expect("restore");
        assert_eq!(
            runtime.by_id(&row.profile_id).unwrap().status,
            REAUTH_REQUIRED
        );
        let reauth = find_by_name(journal.connection(), "engineering")
            .unwrap()
            .unwrap();
        assert_eq!(reauth.observed_state, REAUTH_REQUIRED);

        // With the secret back, the channels go on too.
        let reference = row.credential_ref.as_deref().expect("reference");
        store.store(reference, "pqr_SYNTHETIC").expect("secret");
        journal
            .connection()
            .execute(
                "UPDATE profiles SET observed_state = 'locked', last_error = NULL",
                [],
            )
            .expect("locked before the restart");
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(3_200);
        let runtime = ProfileRuntime::restore(journal.connection_mut(), &store, now);
        let runtime = runtime.expect("restore");
        assert_eq!(runtime.by_id(&row.profile_id).unwrap().status, OFFLINE);
        assert_eq!(channel(&journal), "running");
        assert_eq!(reauth.last_error.as_deref(), Some("credential_not_found"));
        assert_eq!(row.profile_id, reauth.profile_id);
    }

    #[test]
    fn restore_does_not_probe_the_store_without_a_profile_row() {
        let mut journal = journal();
        struct PanicStore;
        impl CredentialStore for PanicStore {
            fn store(
                &self,
                _key: &str,
                _secret: &str,
            ) -> Result<(), crate::client::credential::CredentialError> {
                panic!("store must not be touched")
            }
            fn load(
                &self,
                _key: &str,
            ) -> Result<Zeroizing<String>, crate::client::credential::CredentialError> {
                panic!("store must not be touched")
            }
            fn delete(&self, _key: &str) -> Result<(), crate::client::credential::CredentialError> {
                panic!("store must not be touched")
            }
            fn status(&self) -> StoreStatus {
                panic!("store must not be touched")
            }
        }
        let runtime = ProfileRuntime::restore(
            journal.connection_mut(),
            &PanicStore,
            SystemTime::UNIX_EPOCH,
        )
        .expect("restore");
        assert!(runtime.entries.is_empty());
    }

    #[test]
    fn runtime_removal_stops_in_memory_state() {
        let mut runtime = ProfileRuntime::empty();
        runtime.insert(RuntimeProfile {
            profile_id: "id".to_owned(),
            name: "engineering".to_owned(),
            origin: "https://comms.example.test".to_owned(),
            organisation_id: None,
            organisation_name: None,
            subject: Some("subject-1".to_owned()),
            account_id: Some("account-1".to_owned()),
            device_id: Some("device-1".to_owned()),
            credential_ref: Some("postquay/id".to_owned()),
            status: CONNECTED.to_owned(),
            last_sync: None,
            last_error: None,
        });
        assert!(runtime.by_id("id").is_some());
        assert_eq!(
            runtime.by_id("id").map(RuntimeProfile::connection),
            Some("online")
        );
        assert!(runtime.remove_by_name("engineering"));
        assert!(runtime.by_id("id").is_none());
        assert!(runtime.entries.is_empty());
    }

    fn insert_profile_channels(connection: &Connection, profile_id: &str, suffix: u8) {
        for (index, name) in ["remote-a", "remote-b"].iter().enumerate() {
            let channel_id = format!(
                "00000000-0000-4000-8000-0000000000{:02x}",
                suffix * 10 + index as u8
            );
            connection
                .execute(
                    "INSERT INTO channels
                     (channel_id, generation, name, desired_state, observed_state,
                      policy_revision, profile_id, created_at, updated_at)
                     VALUES (?1, 1, ?2, 'running', 'running', 0, ?3, ?4, ?4)",
                    params![channel_id, name, profile_id, "2026-01-01T00:00:00Z"],
                )
                .expect("insert profile channel");
        }
    }

    #[test]
    fn pausing_one_profile_leaves_local_and_other_profiles_running() {
        let mut journal = journal();
        let connection = journal.connection_mut();
        let engineering = upsert_signed_in(connection, &profile("engineering")).expect("eng");
        let operations = upsert_signed_in(
            connection,
            &NewProfile {
                profile_id: "00000000-0000-4000-8000-000000000002",
                name: "ops",
                ..profile("ops")
            },
        )
        .expect("ops");
        insert_profile_channels(connection, &engineering.profile_id, 1);
        insert_profile_channels(connection, &operations.profile_id, 2);
        connection
            .execute(
                "INSERT INTO channels
                 (channel_id, generation, name, desired_state, observed_state,
                  policy_revision, created_at, updated_at)
                 VALUES ('00000000-0000-4000-8000-000000000012', 1, 'local',
                         'running', 'running', 0, '2026-01-01T00:00:00Z',
                         '2026-01-01T00:00:00Z')",
                [],
            )
            .expect("local channel");

        pause_profile_channels(
            connection,
            &engineering.profile_id,
            REAUTH_REQUIRED,
            SystemTime::UNIX_EPOCH + Duration::from_secs(5_000),
        )
        .expect("pause");
        let observed = |name: &str, profile_id: &str| -> String {
            connection
                .query_row(
                    "SELECT observed_state FROM channels
                     WHERE name = ?1 AND profile_id = ?2",
                    params![name, profile_id],
                    |row| row.get(0),
                )
                .unwrap()
        };
        let local_observed: String = connection
            .query_row(
                "SELECT observed_state FROM channels WHERE name = 'local'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(local_observed, "running");
        for name in ["remote-a", "remote-b"] {
            assert_eq!(
                observed(name, &engineering.profile_id),
                "reauth_required",
                "{name}"
            );
            assert_eq!(observed(name, &operations.profile_id), "running", "{name}");
        }

        resume_profile_channels(
            connection,
            &engineering.profile_id,
            SystemTime::UNIX_EPOCH + Duration::from_secs(6_000),
        )
        .expect("resume");
        for name in ["remote-a", "remote-b"] {
            assert_eq!(observed(name, &engineering.profile_id), "running", "{name}");
        }
    }

    #[test]
    fn signing_in_again_never_revives_a_channel_that_is_gone() {
        let mut journal = journal();
        let connection = journal.connection_mut();
        let row = upsert_signed_in(connection, &profile("engineering")).expect("profile");
        insert_profile_channels(connection, &row.profile_id, 1);
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(5_000);
        for state in [
            "purged",
            "membership_revoked",
            "archived",
            "detached",
            "provisioning",
        ] {
            connection
                .execute(
                    "UPDATE channels SET observed_state = ?1 WHERE name = 'remote-a'",
                    params![state],
                )
                .expect("state");
            pause_profile_channels(connection, &row.profile_id, REAUTH_REQUIRED, now)
                .expect("pause");
            resume_profile_channels(connection, &row.profile_id, now).expect("resume");
            let observed: String = connection
                .query_row(
                    "SELECT observed_state FROM channels WHERE name = 'remote-a'",
                    [],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(observed, state);
        }
    }

    /// Somebody restored or stopped the channel this person had left. Its text
    /// may be the only copy they can still read.
    #[test]
    fn signing_in_again_keeps_the_end_of_a_membership_on_record() {
        let mut journal = journal();
        let connection = journal.connection_mut();
        let row = upsert_signed_in(connection, &profile("engineering")).expect("profile");
        insert_profile_channels(connection, &row.profile_id, 1);
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(5_000);
        for (mark, kept) in [
            ("membership_revoked", Some("membership_revoked")),
            ("channel_purged", Some("channel_purged")),
            ("unavailable", None),
        ] {
            type Step = fn(&Connection, &str, SystemTime) -> Result<(), ProfileError>;
            let pause: Step =
                |connection, id, now| pause_profile_channels(connection, id, REAUTH_REQUIRED, now);
            for (first, then) in [
                (None, resume_profile_channels as Step),
                (Some(pause), resume_profile_channels as Step),
                (Some(pause), reopen_profile_channels as Step),
            ] {
                connection
                    .execute(
                        "UPDATE channels SET observed_state = 'stopped', last_error = ?1
                         WHERE name = 'remote-a'",
                        params![mark],
                    )
                    .expect("state");
                if let Some(pause) = first {
                    pause(connection, &row.profile_id, now).expect("pause");
                }
                then(connection, &row.profile_id, now).expect("again");
                let error: Option<String> = connection
                    .query_row(
                        "SELECT last_error FROM channels WHERE name = 'remote-a'",
                        [],
                        |row| row.get(0),
                    )
                    .unwrap();
                assert_eq!(error.as_deref(), kept, "{mark}");
            }
        }
    }

    #[test]
    fn restore_pauses_channels_when_the_store_is_locked() {
        let mut journal = journal();
        let connection = journal.connection_mut();
        let row = upsert_signed_in(connection, &profile("engineering")).expect("profile");
        insert_profile_channels(connection, &row.profile_id, 1);
        let store = MemoryStore::new();
        store.lock();
        ProfileRuntime::restore(
            connection,
            &store,
            SystemTime::UNIX_EPOCH + Duration::from_secs(7_000),
        )
        .expect("restore");
        let paused: i64 = connection
            .query_row(
                "SELECT count(*) FROM channels WHERE observed_state = 'locked'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(paused, 2);
    }

    #[test]
    fn connection_labels_cover_every_runtime_status() {
        assert_eq!(connection_label(CONNECTED), "online");
        assert_eq!(connection_label(OFFLINE), "offline");
        assert_eq!(connection_label(REAUTH_REQUIRED), "reauth_required");
        assert_eq!(connection_label(LOCKED), "reauth_required");
        assert_eq!(connection_label("signed_out"), "offline");
    }

    #[test]
    fn cycle47_profile_values_overlays_runtime_logout_and_auth_loss() {
        let mut journal = journal();
        let connection = journal.connection_mut();
        let row = upsert_signed_in(connection, &profile("acme")).expect("profile");
        // SQLite still says signed_in/connected (transient SQLite write failure).
        set_observed(
            connection,
            &row.profile_id,
            SIGNED_IN,
            CONNECTED,
            None,
            SystemTime::UNIX_EPOCH + Duration::from_secs(100),
        )
        .expect("connected");

        // 1. Runtime LOGGED_OUT (pending_logout) must omit from default list
        //    and emit signed_out/logged_out in `--all`.
        let mut runtime = ProfileRuntime::empty();
        runtime.insert(RuntimeProfile {
            profile_id: row.profile_id.clone(),
            name: row.name.clone(),
            origin: row.origin.clone(),
            organisation_id: row.organisation_id.clone(),
            organisation_name: row.organisation_name.clone(),
            subject: row.subject.clone(),
            account_id: row.account_id.clone(),
            device_id: row.device_id.clone(),
            credential_ref: row.credential_ref.clone(),
            status: LOGGED_OUT.to_owned(),
            last_sync: None,
            last_error: Some("profile_logged_out".to_owned()),
        });
        assert!(
            profile_values(connection, &runtime, false)
                .unwrap()
                .is_empty(),
            "pending_logout profile must be omitted when all=false"
        );
        let all_vals = profile_values(connection, &runtime, true).unwrap();
        assert_eq!(all_vals.len(), 1);
        assert_eq!(all_vals[0]["desired_state"], SIGNED_OUT);
        assert_eq!(all_vals[0]["observed_state"], LOGGED_OUT);
        assert_eq!(all_vals[0]["connection"], "offline");

        // 2. Runtime REAUTH_REQUIRED (pending_stream_auth) must emit
        //    observed_state='reauth_required' matching connection='reauth_required'.
        runtime.by_id_mut(&row.profile_id).unwrap().status = REAUTH_REQUIRED.to_owned();
        runtime.by_id_mut(&row.profile_id).unwrap().last_error = Some("device_revoked".to_owned());
        let reauth_vals = profile_values(connection, &runtime, false).unwrap();
        assert_eq!(reauth_vals.len(), 1);
        assert_eq!(reauth_vals[0]["desired_state"], SIGNED_IN);
        assert_eq!(reauth_vals[0]["observed_state"], REAUTH_REQUIRED);
        assert_eq!(reauth_vals[0]["connection"], "reauth_required");

        // 3. Runtime LOCKED must emit observed_state='locked'.
        runtime.by_id_mut(&row.profile_id).unwrap().status = LOCKED.to_owned();
        let locked_vals = profile_values(connection, &runtime, false).unwrap();
        assert_eq!(locked_vals[0]["observed_state"], LOCKED);
        assert_eq!(locked_vals[0]["connection"], "reauth_required");
    }
}
