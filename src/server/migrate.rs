//! Forward-only migrations for the server database.
//!
//! The database is identified by `PRAGMA application_id = 0x50515356` ("PQSV")
//! and versioned by `PRAGMA user_version`. A newer schema, a nonempty database
//! without a schema version, a foreign application ID and an incomplete schema
//! are refused without being modified. Each migration runs in one transaction
//! and sets its version inside that transaction, so a failure leaves the
//! previous version and no partial objects.

use rusqlite::Connection;
use std::fmt;

pub const SCHEMA_VERSION: i64 = 1;
pub const APPLICATION_ID: i64 = 0x5051_5356;

const MIGRATIONS: &[(i64, &str)] = &[(1, include_str!("schema/001_init.sql"))];

const REQUIRED_TABLES: &[&str] = &["organisations", "channels", "events"];
const REQUIRED_INDEXES: &[&str] = &["events_by_kind"];
const REQUIRED_TRIGGERS: &[&str] = &[
    "events_contiguous",
    "events_immutable_update",
    "events_immutable_delete",
    "channels_head_matches_max",
];

#[derive(Debug)]
#[allow(dead_code)] // Fields are diagnostics for tests and logs; public descriptions stay generic.
pub enum MigrationError {
    Sqlite(String),
    UnversionedNonEmpty,
    UnsupportedSchema { found: i64 },
    InvalidSchema { missing: Vec<String> },
    ForeignDatabase { found: i64 },
    MigrationFailed { version: i64, message: String },
}

impl MigrationError {
    pub fn code(&self) -> &'static str {
        match self {
            Self::Sqlite(_) => "invalid_schema",
            Self::UnversionedNonEmpty => "unversioned_nonempty",
            Self::UnsupportedSchema { .. } => "unsupported_schema",
            Self::InvalidSchema { .. } => "invalid_schema",
            Self::ForeignDatabase { .. } => "foreign_database",
            Self::MigrationFailed { .. } => "migration_failed",
        }
    }

    pub fn description(&self) -> &'static str {
        match self {
            Self::Sqlite(_) => "The server database could not be opened or read.",
            Self::UnversionedNonEmpty => {
                "Refusing to initialise a nonempty database without a Postquay server schema."
            }
            Self::UnsupportedSchema { .. } => {
                "The server database schema is newer than this build supports."
            }
            Self::InvalidSchema { .. } => "The server database schema is incomplete or invalid.",
            Self::ForeignDatabase { .. } => {
                "The database does not carry the Postquay server application identifier."
            }
            Self::MigrationFailed { .. } => {
                "A server schema migration failed; the database was left unchanged."
            }
        }
    }
}

impl fmt::Display for MigrationError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.description())
    }
}

impl std::error::Error for MigrationError {}

impl From<rusqlite::Error> for MigrationError {
    fn from(error: rusqlite::Error) -> Self {
        Self::Sqlite(error.to_string())
    }
}

/// Apply every pending migration and validate the resulting schema. Returns
/// the schema version the server now runs with.
pub fn run(connection: &mut Connection) -> Result<i64, MigrationError> {
    let version = read_user_version(connection)?;
    let application_id = read_application_id(connection)?;

    if version < 0 {
        return Err(MigrationError::InvalidSchema {
            missing: vec!["non-negative user_version".to_owned()],
        });
    }
    if version > SCHEMA_VERSION {
        return Err(MigrationError::UnsupportedSchema { found: version });
    }
    if version == 0 {
        let objects: i64 = connection.query_row(
            "SELECT count(*) FROM sqlite_master WHERE type IN ('table', 'index', 'trigger', 'view')",
            [],
            |row| row.get(0),
        )?;
        if objects > 0 {
            return Err(MigrationError::UnversionedNonEmpty);
        }
        if application_id != 0 {
            return Err(MigrationError::ForeignDatabase {
                found: application_id,
            });
        }
    } else if application_id != APPLICATION_ID {
        return Err(MigrationError::ForeignDatabase {
            found: application_id,
        });
    }

    for (target, sql) in MIGRATIONS {
        if *target > version {
            apply_one(connection, *target, sql)?;
        }
    }

    validate(connection)
}

/// Apply one migration inside a single transaction. The version and (for the
/// first migration) the application ID are set inside the same transaction so
/// a failure rolls back both the schema objects and the version.
pub(crate) fn apply_one(
    connection: &mut Connection,
    version: i64,
    sql: &str,
) -> Result<(), MigrationError> {
    let transaction = connection.transaction()?;
    transaction
        .execute_batch(sql)
        .map_err(|error| MigrationError::MigrationFailed {
            version,
            message: error.to_string(),
        })?;
    transaction
        .pragma_update(None, "user_version", version)
        .map_err(|error| MigrationError::MigrationFailed {
            version,
            message: error.to_string(),
        })?;
    if version == 1 {
        transaction
            .pragma_update(None, "application_id", APPLICATION_ID)
            .map_err(|error| MigrationError::MigrationFailed {
                version,
                message: error.to_string(),
            })?;
    }
    transaction
        .commit()
        .map_err(|error| MigrationError::MigrationFailed {
            version,
            message: error.to_string(),
        })?;
    Ok(())
}

fn validate(connection: &Connection) -> Result<i64, MigrationError> {
    let version = read_user_version(connection)?;
    if version != SCHEMA_VERSION {
        return Err(MigrationError::InvalidSchema {
            missing: vec![format!("schema version {SCHEMA_VERSION}")],
        });
    }
    let application_id = read_application_id(connection)?;
    if application_id != APPLICATION_ID {
        return Err(MigrationError::ForeignDatabase {
            found: application_id,
        });
    }

    let mut missing = Vec::new();
    for table in REQUIRED_TABLES {
        if !object_exists(connection, "table", table)? {
            missing.push(format!("table {table}"));
        }
    }
    for index in REQUIRED_INDEXES {
        if !object_exists(connection, "index", index)? {
            missing.push(format!("index {index}"));
        }
    }
    for trigger in REQUIRED_TRIGGERS {
        if !object_exists(connection, "trigger", trigger)? {
            missing.push(format!("trigger {trigger}"));
        }
    }
    if !missing.is_empty() {
        return Err(MigrationError::InvalidSchema { missing });
    }

    Ok(version)
}

fn object_exists(connection: &Connection, kind: &str, name: &str) -> Result<bool, MigrationError> {
    let count: i64 = connection.query_row(
        "SELECT count(*) FROM sqlite_master WHERE type = ?1 AND name = ?2",
        rusqlite::params![kind, name],
        |row| row.get(0),
    )?;
    Ok(count == 1)
}

fn read_user_version(connection: &Connection) -> Result<i64, MigrationError> {
    Ok(connection.pragma_query_value(None, "user_version", |row| row.get(0))?)
}

fn read_application_id(connection: &Connection) -> Result<i64, MigrationError> {
    Ok(connection.pragma_query_value(None, "application_id", |row| row.get(0))?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::test_support;

    #[test]
    fn migrates_a_blank_database() {
        let mut connection = Connection::open_in_memory().expect("open");
        let version = run(&mut connection).expect("migrated");
        assert_eq!(version, SCHEMA_VERSION);
        assert_eq!(read_user_version(&connection).unwrap(), SCHEMA_VERSION);
        assert_eq!(read_application_id(&connection).unwrap(), APPLICATION_ID);
    }

    #[test]
    fn reopening_a_migrated_database_is_idempotent() {
        let mut connection = Connection::open_in_memory().expect("open");
        run(&mut connection).expect("first");
        run(&mut connection).expect("second");
        assert_eq!(read_user_version(&connection).unwrap(), SCHEMA_VERSION);
    }

    #[test]
    fn refuses_a_newer_schema_without_touching_it() {
        let mut connection = Connection::open_in_memory().expect("open");
        run(&mut connection).expect("migrated");
        connection
            .pragma_update(None, "user_version", 99)
            .expect("bump");
        let error = run(&mut connection).expect_err("refused");
        assert_eq!(error.code(), "unsupported_schema");
        assert_eq!(read_user_version(&connection).unwrap(), 99);
    }

    #[test]
    fn refuses_an_unversioned_nonempty_database() {
        let mut connection = Connection::open_in_memory().expect("open");
        connection
            .execute_batch("CREATE TABLE unrelated (x INTEGER)")
            .expect("table");
        let error = run(&mut connection).expect_err("refused");
        assert_eq!(error.code(), "unversioned_nonempty");
        assert_eq!(read_user_version(&connection).unwrap(), 0);
    }

    #[test]
    fn refuses_a_foreign_application_id() {
        let mut connection = Connection::open_in_memory().expect("open");
        run(&mut connection).expect("migrated");
        connection
            .pragma_update(None, "application_id", 1234)
            .expect("foreign");
        let error = run(&mut connection).expect_err("refused");
        assert_eq!(error.code(), "foreign_database");
        assert_eq!(read_application_id(&connection).unwrap(), 1234);
    }

    #[test]
    fn refuses_an_empty_database_with_a_foreign_application_id() {
        let mut connection = Connection::open_in_memory().expect("open");
        connection
            .pragma_update(None, "application_id", 1234)
            .expect("foreign");
        let error = run(&mut connection).expect_err("refused");
        assert_eq!(error.code(), "foreign_database");
        assert_eq!(read_user_version(&connection).unwrap(), 0);
    }

    #[test]
    fn refuses_an_incomplete_schema() {
        let mut connection = Connection::open_in_memory().expect("open");
        run(&mut connection).expect("migrated");
        connection
            .execute_batch("DROP TRIGGER events_contiguous")
            .expect("drop");
        let error = run(&mut connection).expect_err("refused");
        assert_eq!(error.code(), "invalid_schema");
        match error {
            MigrationError::InvalidSchema { missing } => {
                assert!(
                    missing
                        .iter()
                        .any(|item| item.contains("events_contiguous"))
                );
            }
            other => panic!("unexpected error: {other:?}"),
        }
    }

    #[test]
    fn a_failed_migration_rolls_back_objects_and_version() {
        let mut connection = Connection::open_in_memory().expect("open");
        let error = apply_one(
            &mut connection,
            2,
            "CREATE TABLE partial (x INTEGER); CREATE TABLE broken (",
        )
        .expect_err("failed");
        assert_eq!(error.code(), "migration_failed");
        assert_eq!(read_user_version(&connection).unwrap(), 0);
        assert_eq!(read_application_id(&connection).unwrap(), 0);
        let objects: i64 = connection
            .query_row(
                "SELECT count(*) FROM sqlite_master WHERE name = 'partial'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(objects, 0);
    }

    #[test]
    fn schema_enforces_contiguity_and_immutability() {
        let mut connection = Connection::open_in_memory().expect("open");
        run(&mut connection).expect("migrated");
        let channel = test_support::fixture_channel(&connection);

        test_support::insert_event(&connection, &channel, 1).expect("first event");

        // A gap is refused by the contiguity trigger.
        let gap = test_support::insert_event(&connection, &channel, 3);
        assert!(gap.is_err(), "gap must be refused");

        // The head may advance only by one and only to max(seq).
        let bad_head: rusqlite::Result<usize> = connection.execute(
            "UPDATE channels SET head_seq = 2 WHERE channel_id = ?1",
            [&channel],
        );
        assert!(bad_head.is_err(), "head must match max(seq)");

        let good_head = connection
            .execute(
                "UPDATE channels SET head_seq = 1 WHERE channel_id = ?1",
                [&channel],
            )
            .expect("head advances");
        assert_eq!(good_head, 1);

        // Events are immutable.
        let update = connection.execute(
            "UPDATE events SET payload = '{}' WHERE channel_id = ?1",
            [&channel],
        );
        assert!(update.is_err(), "events must not be updated");
        let delete = connection.execute("DELETE FROM events WHERE channel_id = ?1", [&channel]);
        assert!(delete.is_err(), "events must not be deleted");
    }

    #[test]
    fn foreign_keys_are_enforced() {
        let connection = test_support::migrated_connection();
        let error = connection.execute(
            "INSERT INTO channels (channel_id, org_id, created_at) VALUES (?1, ?2, ?3)",
            rusqlite::params![
                uuid::Uuid::new_v4().to_string(),
                uuid::Uuid::new_v4().to_string(),
                "2026-01-01T00:00:00Z"
            ],
        );
        assert!(error.is_err(), "missing organisation must be refused");
    }

    #[test]
    fn refuses_a_database_that_is_not_sqlite() {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("server.sqlite3");
        std::fs::write(&path, b"this is not a sqlite database").expect("write");
        let mut connection = Connection::open(&path).expect("open");
        let error = run(&mut connection).expect_err("refused");
        assert_eq!(error.code(), "invalid_schema");
    }
}
