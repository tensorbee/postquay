//! Sign-in, identity-token validation and opaque device credentials (F-019).
//!
//! `SessionContext` is the authenticated tenant context. It has no
//! organisation field: F-019 issues org-less credentials and F-020 replaces
//! this type with an `AuthContext` carrying a mandatory organisation. There is
//! no `Option<OrgContext>` at any stage.

pub mod config;
pub mod extractor;
pub mod jwks;
pub mod oidc;
pub mod tokens;

use crate::server::error::AuthError;
use std::path::PathBuf;
use std::time::SystemTime;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionContext {
    pub account_id: String,
    pub device_id: String,
    pub grant_id: String,
    pub expires_at: String,
    pub issuer: String,
    pub subject: String,
    pub username: Option<String>,
    pub hostname_label: String,
}

/// Read boundary for access-token validation. Production opens a read-only
/// WAL connection per lookup; tests inject an in-process reader.
pub trait AccessTokenReader: Send + Sync {
    fn lookup(
        &self,
        token_hash: &[u8; 32],
        now: SystemTime,
    ) -> Result<Option<SessionContext>, AuthError>;
}

pub struct DbAccessTokenReader {
    path: PathBuf,
}

impl DbAccessTokenReader {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }
}

impl AccessTokenReader for DbAccessTokenReader {
    fn lookup(
        &self,
        token_hash: &[u8; 32],
        now: SystemTime,
    ) -> Result<Option<SessionContext>, AuthError> {
        let connection =
            crate::server::db::open_reader(&self.path).map_err(|_| AuthError::Internal)?;
        tokens::lookup_session(&connection, token_hash, now)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::test_support::temp_database;

    #[test]
    fn the_database_reader_reads_a_committed_access_token() {
        let (directory, path, connection) = temp_database();
        let issued = {
            let mut connection = connection;
            tokens::exchange(
                &mut connection,
                &tokens::ExchangeInput {
                    issuer: "https://id.example.test".to_owned(),
                    subject: "subject-1".to_owned(),
                    username: Some("synthetic-user".to_owned()),
                    id_token_hash: [3u8; 32],
                    id_token_expires_at: 1_600,
                    requested_device_id: None,
                    hostname_label: "synthetic-host".to_owned(),
                    platform: Some("linux".to_owned()),
                    organisation_id: None,
                    now: SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_000),
                    access_ttl: std::time::Duration::from_secs(900),
                    refresh_ttl: std::time::Duration::from_secs(2_592_000),
                },
            )
            .expect("exchange")
        };
        let reader = DbAccessTokenReader::new(&path);
        let now = SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_100);
        let session = reader
            .lookup(&tokens::hash_secret(&issued.access_token), now)
            .expect("lookup")
            .expect("session");
        assert_eq!(session.account_id, issued.account_id);
        assert_eq!(session.subject, "subject-1");
        drop(directory);
    }
}
