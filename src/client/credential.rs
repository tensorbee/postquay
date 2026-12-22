//! OS credential storage behind an injected trait.
//!
//! Production uses the native store: macOS Keychain, Windows Credential
//! Manager and Linux Secret Service through the `keyring` crate. A locked or
//! missing store fails closed with `credential_store_unavailable`; there is no
//! plaintext fallback and no `profiles.json`. Tests inject the in-memory
//! backend, which can be locked or marked missing.

#[cfg(test)]
use std::collections::HashMap;
#[cfg(test)]
use std::sync::Mutex;
use zeroize::Zeroizing;

pub const KEYRING_SERVICE: &str = "postquay";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StoreStatus {
    Available,
    Locked,
    #[allow(dead_code)] // Constructed by the test backend; production reports Locked.
    Missing,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CredentialError {
    Unavailable,
    NotFound,
}

pub trait CredentialStore: Send + Sync {
    fn store(&self, key: &str, secret: &str) -> Result<(), CredentialError>;
    fn load(&self, key: &str) -> Result<Zeroizing<String>, CredentialError>;
    fn delete(&self, key: &str) -> Result<(), CredentialError>;
    fn status(&self) -> StoreStatus;
}

/// Native OS credential store.
pub struct KeyringStore;

impl KeyringStore {
    fn entry(key: &str) -> Result<keyring::Entry, CredentialError> {
        keyring::Entry::new(KEYRING_SERVICE, key).map_err(|_| CredentialError::Unavailable)
    }
}

impl CredentialStore for KeyringStore {
    fn store(&self, key: &str, secret: &str) -> Result<(), CredentialError> {
        Self::entry(key)?
            .set_password(secret)
            .map_err(|_| CredentialError::Unavailable)
    }

    fn load(&self, key: &str) -> Result<Zeroizing<String>, CredentialError> {
        let secret = Self::entry(key)?
            .get_password()
            .map_err(|error| match error {
                keyring::Error::NoEntry => CredentialError::NotFound,
                _ => CredentialError::Unavailable,
            })?;
        Ok(Zeroizing::new(secret))
    }

    fn delete(&self, key: &str) -> Result<(), CredentialError> {
        match Self::entry(key)?.delete_credential() {
            Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
            Err(_) => Err(CredentialError::Unavailable),
        }
    }

    fn status(&self) -> StoreStatus {
        let probe = "__postquay_status_probe";
        match Self::entry(probe).and_then(|entry| {
            entry.get_password().map_err(|error| match error {
                keyring::Error::NoEntry => CredentialError::NotFound,
                keyring::Error::NoStorageAccess(_) => CredentialError::Unavailable,
                keyring::Error::PlatformFailure(_) => CredentialError::Unavailable,
                _ => CredentialError::Unavailable,
            })
        }) {
            Ok(_) => StoreStatus::Available,
            Err(CredentialError::NotFound) => StoreStatus::Available,
            Err(CredentialError::Unavailable) => StoreStatus::Locked,
        }
    }
}

#[cfg(test)]
#[derive(Default)]
struct MemoryState {
    entries: HashMap<String, Zeroizing<String>>,
    locked: bool,
    missing: bool,
}

/// In-memory test backend. It can be locked or marked missing to exercise the
/// fail-closed paths without touching a real keyring. Test builds only: it must
/// never be reachable in a production binary.
#[cfg(test)]
#[derive(Default)]
pub struct MemoryStore {
    state: Mutex<MemoryState>,
}

#[cfg(test)]
impl MemoryStore {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn lock(&self) {
        if let Ok(mut state) = self.state.lock() {
            state.locked = true;
        }
    }

    pub fn unlock(&self) {
        if let Ok(mut state) = self.state.lock() {
            state.locked = false;
        }
    }

    pub fn set_missing(&self, missing: bool) {
        if let Ok(mut state) = self.state.lock() {
            state.missing = missing;
        }
    }

    /// Number of stored entries. Test-only introspection; never exposes values.
    pub fn len(&self) -> usize {
        self.state
            .lock()
            .map(|state| state.entries.len())
            .unwrap_or(0)
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

#[cfg(test)]
impl CredentialStore for MemoryStore {
    fn store(&self, key: &str, secret: &str) -> Result<(), CredentialError> {
        let mut state = self
            .state
            .lock()
            .map_err(|_| CredentialError::Unavailable)?;
        if state.locked || state.missing {
            return Err(CredentialError::Unavailable);
        }
        state
            .entries
            .insert(key.to_owned(), Zeroizing::new(secret.to_owned()));
        Ok(())
    }

    fn load(&self, key: &str) -> Result<Zeroizing<String>, CredentialError> {
        let state = self
            .state
            .lock()
            .map_err(|_| CredentialError::Unavailable)?;
        if state.locked || state.missing {
            return Err(CredentialError::Unavailable);
        }
        state
            .entries
            .get(key)
            .cloned()
            .ok_or(CredentialError::NotFound)
    }

    fn delete(&self, key: &str) -> Result<(), CredentialError> {
        let mut state = self
            .state
            .lock()
            .map_err(|_| CredentialError::Unavailable)?;
        if state.locked || state.missing {
            return Err(CredentialError::Unavailable);
        }
        state.entries.remove(key);
        Ok(())
    }

    fn status(&self) -> StoreStatus {
        match self.state.lock() {
            Ok(state) if state.missing => StoreStatus::Missing,
            Ok(state) if state.locked => StoreStatus::Locked,
            Ok(_) => StoreStatus::Available,
            Err(_) => StoreStatus::Locked,
        }
    }
}

/// The credential reference stored in the journal: never a secret.
pub fn credential_ref(profile_id: &str) -> String {
    format!("{KEYRING_SERVICE}/{profile_id}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn memory_store_round_trips_without_plaintext_files() {
        let store = MemoryStore::new();
        assert_eq!(store.status(), StoreStatus::Available);
        store
            .store("postquay/profile", "pqr_synthetic")
            .expect("store");
        assert_eq!(
            &*store.load("postquay/profile").expect("load"),
            "pqr_synthetic"
        );
        assert_eq!(store.len(), 1);
        store.delete("postquay/profile").expect("delete");
        assert_eq!(
            store.load("postquay/profile").unwrap_err(),
            CredentialError::NotFound
        );
    }

    #[test]
    fn a_locked_store_fails_closed_with_no_plaintext_fallback() {
        let store = MemoryStore::new();
        store
            .store("postquay/profile", "pqr_synthetic")
            .expect("store");
        store.lock();
        assert_eq!(store.status(), StoreStatus::Locked);
        assert_eq!(
            store.store("postquay/other", "pqr_other").unwrap_err(),
            CredentialError::Unavailable
        );
        assert_eq!(
            store.load("postquay/profile").unwrap_err(),
            CredentialError::Unavailable
        );
        assert_eq!(
            store.delete("postquay/profile").unwrap_err(),
            CredentialError::Unavailable
        );
        store.unlock();
        assert_eq!(
            &*store.load("postquay/profile").expect("load"),
            "pqr_synthetic"
        );
    }

    #[test]
    fn a_missing_store_fails_closed() {
        let store = MemoryStore::new();
        store.set_missing(true);
        assert_eq!(store.status(), StoreStatus::Missing);
        assert_eq!(
            store
                .store("postquay/profile", "pqr_synthetic")
                .unwrap_err(),
            CredentialError::Unavailable
        );
        assert_eq!(
            store.load("postquay/profile").unwrap_err(),
            CredentialError::Unavailable
        );
        assert!(store.is_empty());
    }

    #[test]
    fn credential_refs_are_metadata_not_secrets() {
        let reference = credential_ref("00000000-0000-4000-8000-000000000000");
        assert_eq!(reference, "postquay/00000000-0000-4000-8000-000000000000");
        assert!(!reference.contains("pqr_"));
    }
}
