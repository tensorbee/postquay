//! Opaque device credentials and the authenticated tenant context (F-019).
//!
//! `AuthContext` is the authenticated tenant context (F-020). It carries a
//! mandatory organisation: F-019 issued org-less credentials and F-020 replaces
//! them. There is no `Option<OrgContext>` at any stage.

pub mod config;
pub mod extractor;
pub mod tokens;

use crate::server::context::AuthContext;
use crate::server::error::AuthError;
use std::path::PathBuf;
use std::time::SystemTime;

/// Read boundary for access-token validation. Production opens a read-only
/// WAL connection per lookup; tests inject an in-process reader.
pub trait AccessTokenReader: Send + Sync {
    fn lookup(
        &self,
        token_hash: &[u8; 32],
        now: SystemTime,
    ) -> Result<Option<AuthContext>, AuthError>;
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
    ) -> Result<Option<AuthContext>, AuthError> {
        let connection =
            crate::server::db::open_reader(&self.path).map_err(|_| AuthError::Internal)?;
        tokens::lookup_context(&connection, token_hash, now)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::test_support::temp_database;
    use rusqlite::params;
    use uuid::Uuid;

    #[test]
    fn the_database_reader_reads_a_committed_access_token() {
        let (directory, path, connection) = temp_database();
        let org_id = Uuid::new_v4().to_string();
        let account_id = Uuid::new_v4().to_string();
        {
            let connection = &connection;
            connection
                .execute(
                    "INSERT INTO organisations (org_id, name, created_at)
                     VALUES (?1, 'Synthetic A', '2026-01-01T00:00:00Z')",
                    params![org_id],
                )
                .expect("organisation");
            connection
                .execute(
                    "INSERT INTO accounts (account_id, issuer, subject, created_at, updated_at)
                     VALUES (?1, 'https://id.example.test', 'subject-1', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
                    params![account_id],
                )
                .expect("account");
            connection
                .execute(
                    "INSERT INTO org_memberships
                     (org_id, account_id, role, kind, state, created_at, updated_at)
                     VALUES (?1, ?2, 'admin', 'human', 'active', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
                    params![org_id, account_id],
                )
                .expect("membership");
        }
        let issued = {
            let mut connection = connection;
            crate::server::test_support::connect(
                &mut connection,
                &org_id,
                &account_id,
                None,
                std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_000),
            )
            .expect("exchange")
        };
        let reader = DbAccessTokenReader::new(&path);
        let now = SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_100);
        let context = reader
            .lookup(&tokens::hash_secret(&issued.access_token), now)
            .expect("lookup")
            .expect("context");
        assert_eq!(context.account_id, issued.account_id);
        assert_eq!(context.org.org_id, org_id);
        assert_eq!(context.org.name, "Synthetic A");
        drop(directory);
    }
}
