//! Local profile metadata and runtime state (journal schema 2).
//!
//! The journal stores non-secret metadata only: the credential reference is a
//! keyring key, never a secret. Refresh secrets live in the OS credential store;
//! access tokens live in service memory and are lost on restart. There is no
//! `profiles.json` and no sidecar file. Only the service thread writes the
//! journal, and it persists the observed state and last error.

use crate::client::credential::{CredentialStore, StoreStatus};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use std::collections::HashMap;
use std::time::SystemTime;
use zeroize::Zeroizing;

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
/// signed-out row with the same name. A signed-in row with that name is a
/// conflict. One transaction.
pub fn upsert_signed_in(
    connection: &mut Connection,
    profile: &NewProfile<'_>,
) -> Result<ProfileRow, ProfileError> {
    let now = crate::server::events::rfc3339_utc(profile.now);
    let transaction = connection
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(ProfileError::from)?;

    let existing: Option<(String, String)> = transaction
        .query_row(
            "SELECT profile_id, desired_state FROM profiles WHERE name = ?1",
            params![profile.name],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .map_err(ProfileError::from)?;

    let profile_id = match existing {
        Some((_, state)) if state == SIGNED_IN => return Err(ProfileError::Conflict),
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

/// In-memory runtime state for one signed-in profile. The refresh secret stays
/// in the credential store; only the short-lived access token is cached here.
/// Fields are read by unit tests and by F-022/F-023 once remote work starts.
#[allow(dead_code)]
pub struct RuntimeProfile {
    pub profile_id: String,
    pub name: String,
    pub origin: String,
    pub organisation_id: Option<String>,
    pub organisation_name: Option<String>,
    pub access_token: Option<Zeroizing<String>>,
    pub access_expires_at: Option<String>,
    pub refresh_present: bool,
}

/// Profile runtime state held by the service. No sidecar file is used.
#[derive(Default)]
pub struct ProfileRuntime {
    entries: HashMap<String, RuntimeProfile>,
}

impl ProfileRuntime {
    pub fn empty() -> Self {
        Self::default()
    }

    /// Reload profile rows at service start. Access tokens are gone; refresh
    /// secrets are read from the injected store. When no profile row exists the
    /// store is never probed. A locked or missing store marks rows `locked`
    /// instead of failing the daemon.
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
            let mut refresh_present = false;
            let (observed, last_error): (&str, Option<&str>) = match status {
                StoreStatus::Available => match row.credential_ref.as_deref() {
                    Some(reference) => match store.load(reference) {
                        Ok(_) => {
                            refresh_present = true;
                            (OFFLINE, None)
                        }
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
            set_observed(
                connection,
                &row.profile_id,
                SIGNED_IN,
                observed,
                last_error,
                now,
            )?;
            runtime.entries.insert(
                row.profile_id.clone(),
                RuntimeProfile {
                    profile_id: row.profile_id,
                    name: row.name,
                    origin: row.origin,
                    organisation_id: row.organisation_id,
                    organisation_name: row.organisation_name,
                    access_token: None,
                    access_expires_at: None,
                    refresh_present,
                },
            );
        }
        Ok(runtime)
    }

    #[allow(dead_code)] // Read by unit tests and F-022 profile workers.
    pub fn by_name(&self, name: &str) -> Option<&RuntimeProfile> {
        self.entries.values().find(|profile| profile.name == name)
    }

    #[allow(dead_code)] // Read by unit tests and F-022 profile workers.
    pub fn by_name_mut(&mut self, name: &str) -> Option<&mut RuntimeProfile> {
        self.entries
            .values_mut()
            .find(|profile| profile.name == name)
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

    #[allow(dead_code)] // Read by unit tests and F-022 profile workers.
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    #[allow(dead_code)] // Read by unit tests and F-022 profile workers.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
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
    fn restore_reads_the_refresh_secret_and_loses_access_tokens() {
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
        let entry = runtime.by_name("engineering").expect("profile");
        assert!(entry.refresh_present);
        assert!(entry.access_token.is_none());
        assert_eq!(entry.origin, "https://comms.example.test");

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
        assert_eq!(again.len(), 1);
        assert!(again.by_name("engineering").unwrap().refresh_present);
    }

    #[test]
    fn restore_fails_closed_when_the_store_is_locked_or_the_secret_is_missing() {
        let mut journal = journal();
        let row =
            upsert_signed_in(journal.connection_mut(), &profile("engineering")).expect("insert");
        let store = MemoryStore::new();
        store.lock();
        let runtime = ProfileRuntime::restore(
            journal.connection_mut(),
            &store,
            SystemTime::UNIX_EPOCH + Duration::from_secs(3_000),
        )
        .expect("restore");
        let entry = runtime.by_name("engineering").expect("profile");
        assert!(!entry.refresh_present);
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
        assert!(!runtime.by_name("engineering").unwrap().refresh_present);
        let reauth = find_by_name(journal.connection(), "engineering")
            .unwrap()
            .unwrap();
        assert_eq!(reauth.observed_state, REAUTH_REQUIRED);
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
        assert!(runtime.is_empty());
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
            access_token: Some(Zeroizing::new("pqa_synthetic".to_owned())),
            access_expires_at: Some("2026-01-01T00:15:00Z".to_owned()),
            refresh_present: true,
        });
        assert!(runtime.by_name("engineering").is_some());
        assert!(runtime.remove_by_name("engineering"));
        assert!(runtime.by_name("engineering").is_none());
        assert!(runtime.is_empty());
    }
}
