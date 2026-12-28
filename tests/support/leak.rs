//! Look for secrets in what a program stored.

#![allow(dead_code)] // Shared test support; each integration target uses a subset.

use std::path::Path;

/// Everything a SQLite database holds, also what was written last and is still
/// in its log.
pub fn stored(database: &Path) -> String {
    let mut bytes = std::fs::read(database).expect("read the database");
    let log = format!("{}-wal", database.display());
    bytes.extend(std::fs::read(log).unwrap_or_default());
    String::from_utf8_lossy(&bytes).into_owned()
}
