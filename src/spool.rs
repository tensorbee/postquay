//! The private attachment spool, quota reservation and interrupted-staging
//! sweep (F-028, S5-R3, S5-R4).
//!
//! Disk names are opaque client-generated UUIDs; the portable source name is
//! only recorded in the journal manifest. The service thread performs the short
//! reservation and staged transactions here; copies and deletions run on the
//! file pool (`src/file_io.rs`), which never opens the journal.

use crate::attachments::{self, ManifestEntry};
use crate::domain::ErrorBody;
use crate::file_io::{CopyResult, FileOps, FilePool, SourceInfo};
use rusqlite::{Connection, Transaction, TransactionBehavior, params};
use serde_json::Value;
use std::io;
use std::path::{Path, PathBuf};
use uuid::Uuid;

pub const SPOOL_DIR: &str = "spool";
pub const TMP_DIR: &str = "tmp";
pub const MAX_FILE_BYTES: u64 = crate::contract::ATTACHMENT_BYTES;
pub const MAX_MESSAGE_BYTES: u64 = crate::contract::MESSAGE_BYTES;
pub const MAX_MESSAGE_FILES: usize = crate::contract::ATTACHMENTS_MAX;
pub const MAX_SCOPE_BYTES: u64 = 4 * 1024 * 1024 * 1024;

/// One inspected source ready for quota reservation. Inspection is stat-only,
/// so the digest is only known after the copy; a reservation carries the size.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Candidate {
    pub name: String,
    pub size_bytes: u64,
}

impl Candidate {
    pub fn from_source(name: String, source: &SourceInfo) -> Self {
        Self {
            name,
            size_bytes: source.size,
        }
    }
}

pub struct Spool {
    root: PathBuf,
    temp: PathBuf,
}

impl Spool {
    /// Create `<state>/spool/` and `<state>/spool/tmp/` with owner-only modes.
    pub fn open(state: &Path) -> io::Result<Self> {
        let root = state.join(SPOOL_DIR);
        let temp = root.join(TMP_DIR);
        std::fs::create_dir_all(&temp)?;
        private_dir(&root)?;
        private_dir(&temp)?;
        Ok(Self { root, temp })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// The owner-only state directory that contains `spool/` and `cache/`.
    pub fn state_dir(&self) -> &Path {
        self.root.parent().unwrap_or(&self.root)
    }

    pub fn temp(&self) -> &Path {
        &self.temp
    }

    pub fn file_path(&self, spool_id: &str) -> PathBuf {
        self.root.join(spool_id)
    }

    pub fn temp_path(&self, spool_id: &str) -> PathBuf {
        self.temp.join(format!("{spool_id}.tmp"))
    }

    pub fn new_id() -> String {
        Uuid::new_v4().to_string()
    }
}

#[cfg(unix)]
fn private_dir(path: &Path) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))?;
    let mode = std::fs::metadata(path)?.permissions().mode();
    if mode & 0o077 != 0 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "spool directory is not owner-only",
        ));
    }
    Ok(())
}

#[cfg(not(unix))]
fn private_dir(_path: &Path) -> io::Result<()> {
    // The owner-only state directory carries an inheritable ACL on Windows.
    Ok(())
}

/// Reserve bytes for one message in one short `BEGIN IMMEDIATE` transaction
/// before any source is opened. Returns the opaque spool IDs in order.
pub fn reserve(
    connection: &mut Connection,
    channel_id: &str,
    profile_id: Option<&str>,
    candidates: &[Candidate],
) -> Result<Vec<String>, ErrorBody> {
    if candidates.is_empty() {
        return Ok(Vec::new());
    }
    if candidates.len() > MAX_MESSAGE_FILES {
        return Err(attachments::quota_exceeded());
    }
    let mut total = 0u64;
    for candidate in candidates {
        if candidate.size_bytes > MAX_FILE_BYTES {
            return Err(attachments::attachment_too_large());
        }
        total = total.saturating_add(candidate.size_bytes);
    }
    if total > MAX_MESSAGE_BYTES {
        return Err(attachments::quota_exceeded());
    }

    let transaction = connection
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|_| journal_error())?;
    let used: i64 = transaction
        .query_row(
            "SELECT COALESCE(SUM(size_bytes), 0) FROM spool_files
             WHERE state IN ('pending','staged')
               AND ((?1 IS NULL AND profile_id IS NULL) OR profile_id = ?1)",
            params![profile_id],
            |row| row.get(0),
        )
        .map_err(|_| journal_error())?;
    if (used.max(0) as u64).saturating_add(total) > MAX_SCOPE_BYTES {
        return Err(attachments::quota_exceeded());
    }

    let mut ids = Vec::with_capacity(candidates.len());
    // The bytes have not been read yet, so a pending row carries a provisional
    // digest of the right width. Staging replaces it with the copied digest.
    let placeholder = "0".repeat(64);
    for candidate in candidates {
        let spool_id = Spool::new_id();
        transaction
            .execute(
                "INSERT INTO spool_files
                 (spool_id, channel_id, profile_id, name, size_bytes, sha256,
                  state, created_at, staged_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'pending',
                         strftime('%Y-%m-%dT%H:%M:%SZ', 'now'), NULL)",
                params![
                    &spool_id,
                    channel_id,
                    profile_id,
                    &candidate.name,
                    candidate.size_bytes as i64,
                    &placeholder,
                ],
            )
            .map_err(|_| journal_error())?;
        ids.push(spool_id);
    }
    transaction.commit().map_err(|_| journal_error())?;
    Ok(ids)
}

/// The manifest for a reserved and copied set, in order. The size and digest
/// come from the copy result, never from the pre-copy stat.
pub fn manifest(
    ids: &[String],
    candidates: &[Candidate],
    copies: &[CopyResult],
) -> Vec<ManifestEntry> {
    ids.iter()
        .zip(candidates)
        .zip(copies)
        .enumerate()
        .map(|(index, ((spool_id, candidate), copy))| {
            ManifestEntry::new(
                spool_id.clone(),
                index as u32 + 1,
                candidate.name.clone(),
                copy.size,
                copy.sha256.clone(),
            )
        })
        .collect()
}

/// Move every reserved row to `staged` inside the caller's commit transaction,
/// recording the copied digest. The size guard refuses a row whose reserved
/// size no longer matches the copy, and a missing or mismatched row fails the
/// whole transaction, so a partial manifest can never be published.
pub fn stage_rows(
    transaction: &Transaction<'_>,
    entries: &[ManifestEntry],
    channel_id: &str,
    profile_id: Option<&str>,
) -> rusqlite::Result<()> {
    for entry in entries {
        let changed = transaction.execute(
            "UPDATE spool_files
             SET state = 'staged', staged_at = strftime('%Y-%m-%dT%H:%M:%SZ', 'now'),
                 sha256 = ?4
             WHERE spool_id = ?1 AND channel_id = ?2 AND state = 'pending'
               AND ((?3 IS NULL AND profile_id IS NULL) OR profile_id = ?3)
               AND size_bytes = ?5",
            params![
                &entry.spool_id,
                channel_id,
                profile_id,
                &entry.sha256,
                entry.size_bytes as i64,
            ],
        )?;
        if changed != 1 {
            return Err(rusqlite::Error::QueryReturnedNoRows);
        }
    }
    Ok(())
}

pub fn delete_rows(connection: &Connection, ids: &[String]) -> rusqlite::Result<()> {
    for spool_id in ids {
        connection.execute(
            "DELETE FROM spool_files WHERE spool_id = ?1",
            params![spool_id],
        )?;
    }
    Ok(())
}

/// The reserved rows of one message that never reached `staged` (a failed copy,
/// a refused commit or a replayed operation).
pub fn pending_ids(connection: &Connection, ids: &[String]) -> Vec<String> {
    let mut pending = Vec::new();
    for spool_id in ids {
        let state: Option<String> = connection
            .query_row(
                "SELECT state FROM spool_files WHERE spool_id = ?1",
                params![spool_id],
                |row| row.get(0),
            )
            .ok();
        if state.as_deref() == Some("pending") {
            pending.push(spool_id.clone());
        }
    }
    pending
}

/// Staged rows that no live outbox row, held draft, quarantined send or local
/// message attachment references. They are the only reclaimable spool files (S5-R4).
/// A message that ended while it was on its way may be held without its text.
pub fn unreferenced_staged(connection: &Connection) -> Result<Vec<String>, ErrorBody> {
    let mut statement = connection
        .prepare(
            "SELECT s.spool_id FROM spool_files s
             WHERE s.state = 'staged'
               AND NOT EXISTS (
                   SELECT 1 FROM message_attachments ma
                   WHERE ma.spool_id = s.spool_id)
               AND NOT EXISTS (
                   SELECT 1 FROM outbox o
                   WHERE o.state IN ('queued','uploading','uncertain')
                     AND EXISTS (
                         SELECT 1 FROM json_each(o.staged_files) e
                         WHERE json_extract(e.value, '$.spool_id') = s.spool_id))
               AND NOT EXISTS (
                   SELECT 1 FROM held_drafts h
                   WHERE EXISTS (
                       SELECT 1 FROM json_each(
                           CASE WHEN json_valid(h.payload) THEN h.payload ELSE '{}' END,
                           '$.staged_files') e
                       WHERE json_extract(e.value, '$.spool_id') = s.spool_id))
               AND NOT EXISTS (
                   SELECT 1 FROM upload_progress up
                   WHERE up.spool_id = s.spool_id)
               AND NOT EXISTS (
                   SELECT 1 FROM sync_quarantine q
                   WHERE EXISTS (
                       SELECT 1 FROM json_each(q.staged_files) e
                       WHERE json_extract(e.value, '$.spool_id') = s.spool_id))
             ORDER BY s.spool_id",
        )
        .map_err(|_| journal_error())?;
    let rows = statement
        .query_map([], |row| row.get::<_, String>(0))
        .map_err(|_| journal_error())?;
    rows.collect::<Result<Vec<_>, _>>()
        .map_err(|_| journal_error())
}

/// Copies that were not finished. Only at the start does no copy of this service
/// own one.
fn interrupted(connection: &Connection) -> Result<Vec<String>, ErrorBody> {
    connection
        .prepare("SELECT spool_id FROM spool_files WHERE state = 'pending' ORDER BY spool_id")
        .and_then(|mut statement| {
            statement
                .query_map([], |row| row.get::<_, String>(0))?
                .collect::<Result<Vec<_>, _>>()
        })
        .map_err(|_| journal_error())
}

/// Delete a spool row and its file on the file pool. The row deletes are
/// wrapped in a `SAVEPOINT` so a transient SQLite failure rolls back atomically
/// and returns `Err`, preventing callers from clearing `upload_progress` or
/// unlinking files ahead of committed DB cleanup (SC44-002).
pub fn release(
    connection: &Connection,
    pool: &FilePool,
    spool: &Spool,
    ids: &[String],
) -> Result<(), ErrorBody> {
    if ids.is_empty() {
        return Ok(());
    }
    connection
        .execute_batch("SAVEPOINT spool_release")
        .map_err(|_| journal_error())?;
    if delete_rows(connection, ids).is_err()
        || connection
            .execute_batch("RELEASE SAVEPOINT spool_release")
            .is_err()
    {
        let _ = connection
            .execute_batch("ROLLBACK TO SAVEPOINT spool_release; RELEASE SAVEPOINT spool_release");
        return Err(journal_error());
    }
    for spool_id in ids {
        pool.remove(&spool.file_path(spool_id));
        pool.remove(&spool.temp_path(spool_id));
    }
    Ok(())
}

/// Complete an explicitly requested cache removal. Keep the durable orphan
/// row for any file whose removal fails so a later detach or startup can retry.
pub fn remove_orphaned(
    connection: &Connection,
    spool: &Spool,
    ids: &[String],
) -> Result<bool, ErrorBody> {
    let mut complete = true;
    for id in ids {
        let mut removed = true;
        for path in [spool.file_path(id), spool.temp_path(id)] {
            if let Err(error) = std::fs::remove_file(path) {
                removed &= error.kind() == std::io::ErrorKind::NotFound;
            }
        }
        if removed {
            connection
                .execute(
                    "DELETE FROM spool_files WHERE spool_id = ?1 AND state = 'orphaned'",
                    params![id],
                )
                .map_err(|_| journal_error())?;
        }
        complete &= removed;
    }
    Ok(complete)
}

/// Delete every unreferenced staged row and its file, on the file pool.
pub fn reclaim(connection: &Connection, pool: &FilePool, spool: &Spool) -> Vec<String> {
    let Ok(ids) = unreferenced_staged(connection) else {
        return Vec::new();
    };
    if release(connection, pool, spool, &ids).is_err() {
        return Vec::new();
    }
    ids
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct SweepReport {
    pub temp_files: usize,
    pub interrupted: usize,
    pub unreferenced_staged: usize,
    pub orphan_files: usize,
}

/// Remove interrupted staging on service start. Temp files are always
/// discarded, pending rows are removed with their files, and
/// staged rows with no live reference are removed with their files. Explicit
/// cache removal retries orphaned rows and keeps any whose files remain.
pub fn sweep(
    connection: &Connection,
    pool: &FilePool,
    ops: &dyn FileOps,
    spool: &Spool,
) -> Result<SweepReport, ErrorBody> {
    let mut report = SweepReport::default();

    if let Ok(paths) = ops.list(spool.temp()) {
        for path in paths {
            ops.remove(&path);
            report.temp_files += 1;
        }
    }

    let expired = interrupted(connection)?;
    if !expired.is_empty() && release(connection, pool, spool, &expired).is_ok() {
        report.interrupted = expired.len();
    }

    let unreferenced = unreferenced_staged(connection)?;
    if !unreferenced.is_empty() && release(connection, pool, spool, &unreferenced).is_ok() {
        report.unreferenced_staged = unreferenced.len();
    }

    let orphaned = {
        let mut statement = connection
            .prepare("SELECT spool_id FROM spool_files WHERE state = 'orphaned'")
            .map_err(|_| journal_error())?;
        let rows = statement
            .query_map([], |row| row.get::<_, String>(0))
            .map_err(|_| journal_error())?;
        rows.collect::<Result<Vec<_>, _>>()
            .map_err(|_| journal_error())?
    };
    remove_orphaned(connection, spool, &orphaned)?;

    let known: std::collections::HashSet<String> = {
        let mut statement = connection
            .prepare("SELECT spool_id FROM spool_files")
            .map_err(|_| journal_error())?;
        let rows = statement
            .query_map([], |row| row.get::<_, String>(0))
            .map_err(|_| journal_error())?;
        rows.collect::<Result<std::collections::HashSet<_>, _>>()
            .map_err(|_| journal_error())?
    };
    if let Ok(paths) = ops.list(spool.root()) {
        for path in paths {
            let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
                continue;
            };
            if name == TMP_DIR {
                continue;
            }
            if !known.contains(name) {
                ops.remove(&path);
                report.orphan_files += 1;
            }
        }
    }
    Ok(report)
}

/// Every spool ID referenced by one operation's outbox manifest or held draft.
#[cfg(test)]
pub fn operation_spool_ids(
    connection: &Connection,
    operation_id: &str,
) -> Result<Vec<String>, ErrorBody> {
    let mut ids = Vec::new();
    let staged: Option<String> = connection
        .query_row(
            "SELECT staged_files FROM outbox WHERE operation_id = ?1",
            params![operation_id],
            |row| row.get(0),
        )
        .ok();
    if let Some(staged) = staged {
        ids.extend(ids_from_json(&staged));
    }
    let payload: Option<String> = connection
        .query_row(
            "SELECT payload FROM held_drafts WHERE operation_id = ?1",
            params![operation_id],
            |row| row.get(0),
        )
        .ok();
    if let Some(payload) = payload
        && let Ok(value) = serde_json::from_str::<Value>(&payload)
        && let Some(staged) = value.get("staged_files")
    {
        ids.extend(ids_from_value(staged));
    }
    Ok(ids)
}

#[cfg(test)]
fn ids_from_json(text: &str) -> Vec<String> {
    serde_json::from_str::<Value>(text)
        .ok()
        .map(|value| ids_from_value(&value))
        .unwrap_or_default()
}

#[cfg(test)]
fn ids_from_value(value: &Value) -> Vec<String> {
    value
        .as_array()
        .map(|entries| {
            entries
                .iter()
                .filter_map(|entry| entry.get("spool_id").and_then(Value::as_str))
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

/// Copy a `staged_files` manifest out of a stored held-draft payload. A draft
/// without a manifest resubmits with an empty one.
pub fn manifest_from_payload(payload: &str) -> String {
    serde_json::from_str::<Value>(payload)
        .ok()
        .and_then(|value| value.get("staged_files").cloned())
        .filter(Value::is_array)
        .map(|value| value.to_string())
        .unwrap_or_else(|| "[]".to_owned())
}

/// Copy a `staged_files` manifest into a held draft payload so a barred send
/// never loses its bytes across a restart (S5-R4).
pub fn merge_manifest_into_payload(payload: &str, staged_files: &str) -> String {
    let Ok(mut value) = serde_json::from_str::<Value>(payload) else {
        return payload.to_owned();
    };
    let Ok(manifest) = serde_json::from_str::<Value>(staged_files) else {
        return payload.to_owned();
    };
    if manifest.as_array().is_none_or(|entries| entries.is_empty()) {
        return payload.to_owned();
    }
    if let Some(object) = value.as_object_mut() {
        object.insert("staged_files".into(), manifest);
    }
    value.to_string()
}

fn journal_error() -> ErrorBody {
    ErrorBody::new("journal_error", false, "The journal operation failed.")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::file_io::{FileFailure, RealFs};
    use rusqlite::params;
    use std::sync::Arc;
    use std::time::Duration;
    use tempfile::tempdir;

    const TIMESTAMP: &str = "2026-12-20T00:00:00Z";

    fn fixture() -> (tempfile::TempDir, Connection, String, String) {
        let directory = tempdir().expect("state");
        let path = directory.path().join("journal.sqlite");
        {
            let _journal = crate::journal::Journal::open(&path).expect("journal");
        }
        let connection = Connection::open(&path).expect("reopen");
        connection
            .execute_batch("PRAGMA foreign_keys = ON;")
            .expect("foreign keys");
        let channel = Uuid::new_v4().to_string();
        let agent = Uuid::new_v4().to_string();
        connection
            .execute(
                "INSERT INTO channels
                 (channel_id, generation, name, desired_state, observed_state,
                  policy_revision, created_at, updated_at)
                 VALUES (?1, 1, 'local', 'running', 'running', 0, ?2, ?2)",
                params![channel, TIMESTAMP],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO agents (agent_id, display_name, created_at)
                 VALUES (?1, 'alpha', ?2)",
                params![agent, TIMESTAMP],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO memberships (channel_id, agent_id, display_name, joined_at)
                 VALUES (?1, ?2, 'alpha', ?3)",
                params![channel, agent, TIMESTAMP],
            )
            .unwrap();
        (directory, connection, channel, agent)
    }

    fn candidate(name: &str, size: u64) -> Candidate {
        Candidate {
            name: name.to_owned(),
            size_bytes: size,
        }
    }

    /// Build staged manifest entries with a synthetic digest for tests that do
    /// not run a real copy.
    fn entries(ids: &[String], candidates: &[Candidate]) -> Vec<ManifestEntry> {
        ids.iter()
            .zip(candidates)
            .enumerate()
            .map(|(index, (spool_id, candidate))| {
                ManifestEntry::new(
                    spool_id.clone(),
                    index as u32 + 1,
                    candidate.name.clone(),
                    candidate.size_bytes,
                    "a".repeat(64),
                )
            })
            .collect()
    }

    #[test]
    fn reserve_inserts_pending_rows_before_any_copy() {
        let (directory, mut connection, channel, _) = fixture();
        let spool = Spool::open(directory.path()).expect("spool");
        let candidates = vec![candidate("Report.txt", 10), candidate("notes.txt", 20)];
        let ids = reserve(&mut connection, &channel, None, &candidates).unwrap();
        assert_eq!(ids.len(), 2);
        for id in &ids {
            assert_eq!(id.len(), 36);
            let state: String = connection
                .query_row(
                    "SELECT state FROM spool_files WHERE spool_id = ?1",
                    params![id],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(state, "pending");
        }
        let sum: i64 = connection
            .query_row(
                "SELECT COALESCE(SUM(size_bytes), 0) FROM spool_files",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(sum, 30);
        assert!(spool.root().is_dir());
        assert!(spool.temp().is_dir());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(spool.root())
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777,
                0o700
            );
            assert_eq!(
                std::fs::metadata(spool.temp())
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777,
                0o700
            );
        }
    }

    #[test]
    fn per_file_and_per_message_bounds_are_refused_before_insert() {
        let (directory, mut connection, channel, _) = fixture();
        let _spool = Spool::open(directory.path()).expect("spool");
        assert_eq!(
            reserve(
                &mut connection,
                &channel,
                None,
                &[candidate("huge.bin", MAX_FILE_BYTES + 1)]
            )
            .unwrap_err()
            .code,
            "attachment_too_large"
        );
        assert_eq!(
            reserve(
                &mut connection,
                &channel,
                None,
                &[
                    candidate("a.bin", MAX_FILE_BYTES),
                    candidate("b.bin", MAX_FILE_BYTES),
                    candidate("c.bin", 1)
                ]
            )
            .unwrap_err()
            .code,
            "attachment_quota_exceeded"
        );
        let count: i64 = connection
            .query_row("SELECT count(*) FROM spool_files", [], |row| row.get(0))
            .unwrap();
        assert_eq!(count, 0);
    }

    #[test]
    fn the_scope_bound_counts_pending_and_staged_rows() {
        let (directory, mut connection, channel, _) = fixture();
        let _spool = Spool::open(directory.path()).expect("spool");
        connection
            .execute(
                "INSERT INTO spool_files
                 (spool_id, channel_id, profile_id, name, size_bytes, sha256,
                  state, created_at, staged_at)
                 VALUES (?1, ?2, NULL, 'old.bin', ?3, ?4, 'staged', ?5, ?5)",
                params![
                    Uuid::new_v4().to_string(),
                    channel,
                    (MAX_SCOPE_BYTES - 1) as i64,
                    "a".repeat(64),
                    TIMESTAMP
                ],
            )
            .unwrap();
        assert_eq!(
            reserve(&mut connection, &channel, None, &[candidate("more.bin", 2)])
                .unwrap_err()
                .code,
            "attachment_quota_exceeded"
        );
        assert!(
            reserve(&mut connection, &channel, None, &[candidate("one.bin", 1)]).is_ok(),
            "the last free byte is still usable"
        );
    }

    #[test]
    fn stage_rows_moves_pending_rows_only_for_the_owning_channel() {
        let (directory, mut connection, channel, _) = fixture();
        let _spool = Spool::open(directory.path()).expect("spool");
        let candidates = vec![candidate("notes.txt", 5)];
        let ids = reserve(&mut connection, &channel, None, &candidates).unwrap();
        let staged = entries(&ids, &candidates);
        let transaction = connection.transaction().unwrap();
        stage_rows(&transaction, &staged, &channel, None).unwrap();
        transaction.commit().unwrap();
        let (state, sha256): (String, String) = connection
            .query_row(
                "SELECT state, sha256 FROM spool_files WHERE spool_id = ?1",
                params![&ids[0]],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(state, "staged");
        assert_eq!(
            sha256, staged[0].sha256,
            "staging replaces the provisional pending digest"
        );
        assert_eq!(
            stage_rows(
                &connection.transaction().unwrap(),
                &staged,
                "00000000-0000-4000-8000-000000000000",
                None
            ),
            Err(rusqlite::Error::QueryReturnedNoRows)
        );
    }

    #[test]
    fn the_manifest_uses_the_copied_size_and_digest_in_order() {
        let candidates = vec![candidate("Report.txt", 10), candidate("notes.txt", 20)];
        let ids = vec![
            "11111111-1111-4111-8111-111111111111".to_owned(),
            "22222222-2222-4222-8222-222222222222".to_owned(),
        ];
        let copies = vec![
            CopyResult {
                size: 10,
                sha256: "a".repeat(64),
            },
            CopyResult {
                size: 20,
                sha256: "b".repeat(64),
            },
        ];
        let manifest = manifest(&ids, &candidates, &copies);
        assert_eq!(manifest.len(), 2);
        assert_eq!(manifest[0].index, 1);
        assert_eq!(manifest[0].name, "Report.txt");
        assert_eq!(manifest[0].size_bytes, 10);
        assert_eq!(manifest[0].sha256, "a".repeat(64));
        assert_eq!(manifest[1].index, 2);
        assert_eq!(manifest[1].spool_id, ids[1]);
        assert_eq!(manifest[1].sha256, "b".repeat(64));
    }

    #[test]
    fn a_local_message_keeps_its_spool_file_through_the_sweep() {
        let (directory, connection, channel, agent) = fixture();
        let spool = Spool::open(directory.path()).expect("spool");
        let mut connection = connection;
        let candidates = vec![candidate("Report.txt", 3)];
        let ids = reserve(&mut connection, &channel, None, &candidates).unwrap();
        let staged = entries(&ids, &candidates);
        let message = Uuid::new_v4().to_string();
        connection
            .execute(
                "INSERT INTO messages
                 (channel_id, message_id, thread_id, parent_id, sender_agent_id,
                  recipient_agent_id, kind, requires_response, subject, body, created_at)
                 VALUES (?1, ?2, ?2, NULL, ?3, NULL, 'status', 0, '', 'x', ?4)",
                params![channel, message, agent, TIMESTAMP],
            )
            .unwrap();
        {
            let transaction = connection.transaction().unwrap();
            stage_rows(&transaction, &staged, &channel, None).unwrap();
            transaction.commit().unwrap();
        }
        connection
            .execute(
                "INSERT INTO message_attachments
                 (channel_id, message_id, attachment_index, origin, name, size_bytes,
                  sha256, spool_id, verification_state, created_at)
                 VALUES (?1, ?2, 1, 'local', 'Report.txt', 3, ?3, ?4, 'verified', ?5)",
                params![channel, message, &staged[0].sha256, &ids[0], TIMESTAMP],
            )
            .unwrap();
        std::fs::write(spool.file_path(&ids[0]), b"abc").unwrap();
        let pool = FilePool::start(2, 4, Arc::new(RealFs)).expect("pool");
        let report = sweep(&connection, &pool, &RealFs, &spool).unwrap();
        assert_eq!(report.unreferenced_staged, 0);
        assert!(spool.file_path(&ids[0]).exists());
        let count: i64 = connection
            .query_row("SELECT count(*) FROM spool_files", [], |row| row.get(0))
            .unwrap();
        assert_eq!(count, 1);
    }

    #[test]
    fn a_queued_outbox_manifest_and_a_held_draft_keep_their_rows() {
        let (directory, mut connection, channel, agent) = fixture();
        let spool = Spool::open(directory.path()).expect("spool");
        let queued_ids = reserve(
            &mut connection,
            &channel,
            None,
            &[candidate("queued.txt", 1)],
        )
        .unwrap();
        let held_ids =
            reserve(&mut connection, &channel, None, &[candidate("held.txt", 1)]).unwrap();
        let queued_manifest = entries(&queued_ids, &[candidate("queued.txt", 1)]);
        let held_manifest_entries = entries(&held_ids, &[candidate("held.txt", 1)]);
        {
            let transaction = connection.transaction().unwrap();
            stage_rows(&transaction, &queued_manifest, &channel, None).unwrap();
            stage_rows(&transaction, &held_manifest_entries, &channel, None).unwrap();
            transaction.commit().unwrap();
        }
        connection
            .execute(
                "INSERT INTO outbox
                 (channel_id, sender_agent_id, operation_id, message_id, generation,
                  digest, staged_files, state, created_at, updated_at)
                 VALUES (?1, ?2, ?3, ?4, 1, 'digest', ?5, 'queued', ?6, ?6)",
                params![
                    channel,
                    agent,
                    Uuid::new_v4().to_string(),
                    Uuid::new_v4().to_string(),
                    attachments::staged_files(&queued_manifest),
                    TIMESTAMP
                ],
            )
            .unwrap();
        let held_manifest = attachments::staged_files(&held_manifest_entries);
        let payload = merge_manifest_into_payload("{}", &held_manifest);
        connection
            .execute(
                "INSERT INTO held_drafts
                 (channel_id, sender_agent_id, operation_id, message_id, generation,
                  digest, payload, reason, held_at)
                 VALUES (?1, ?2, ?3, ?4, 1, 'digest', ?5, 'stale_generation', ?6)",
                params![
                    channel,
                    agent,
                    Uuid::new_v4().to_string(),
                    Uuid::new_v4().to_string(),
                    payload,
                    TIMESTAMP
                ],
            )
            .unwrap();
        for id in queued_ids.iter().chain(held_ids.iter()) {
            std::fs::write(spool.file_path(id), b"x").unwrap();
        }
        let pool = FilePool::start(2, 4, Arc::new(RealFs)).expect("pool");
        let report = sweep(&connection, &pool, &RealFs, &spool).unwrap();
        assert_eq!(report.unreferenced_staged, 0);
        for id in queued_ids.iter().chain(held_ids.iter()) {
            assert!(spool.file_path(id).exists(), "{id} must survive");
        }
    }

    /// A message that ended while it was on its way is held without its text.
    #[test]
    fn a_held_message_without_text_does_not_stop_the_clean_up() {
        let (_directory, mut connection, channel, agent) = fixture();
        let ids = reserve(&mut connection, &channel, None, &[candidate("old.txt", 1)]).unwrap();
        let manifest = entries(&ids, &[candidate("old.txt", 1)]);
        {
            let transaction = connection.transaction().unwrap();
            stage_rows(&transaction, &manifest, &channel, None).unwrap();
            transaction.commit().unwrap();
        }
        connection
            .execute(
                "INSERT INTO held_drafts
                 (channel_id, sender_agent_id, operation_id, message_id, generation,
                  digest, payload, reason, held_at)
                 VALUES (?1, ?2, ?3, ?4, 1, 'digest', '', 'grant_revoked', ?5)",
                params![
                    channel,
                    agent,
                    Uuid::new_v4().to_string(),
                    Uuid::new_v4().to_string(),
                    TIMESTAMP
                ],
            )
            .unwrap();
        assert_eq!(unreferenced_staged(&connection).expect("rows"), ids);
    }

    #[test]
    fn an_upload_progress_reference_keeps_its_staged_row() {
        let (directory, mut connection, channel, agent) = fixture();
        let spool = Spool::open(directory.path()).expect("spool");
        let ids = reserve(
            &mut connection,
            &channel,
            None,
            &[candidate("resumable.bin", 1)],
        )
        .unwrap();
        let manifest = entries(&ids, &[candidate("resumable.bin", 1)]);
        {
            let transaction = connection.transaction().unwrap();
            stage_rows(&transaction, &manifest, &channel, None).unwrap();
            transaction.commit().unwrap();
        }
        let operation_id = Uuid::new_v4().to_string();
        connection
            .execute(
                "INSERT INTO upload_progress
                 (channel_id, sender_agent_id, operation_id, manifest_index, upload_id,
                  spool_id, name, size_bytes, sha256, offset, state, expires_at, updated_at)
                 VALUES (?1, ?2, ?3, 1, NULL, ?4, 'resumable.bin', 1, ?5, 0, 'uploading',
                         NULL, ?6)",
                params![
                    channel,
                    agent,
                    operation_id,
                    ids[0],
                    "a".repeat(64),
                    TIMESTAMP
                ],
            )
            .unwrap();
        std::fs::write(spool.file_path(&ids[0]), b"x").unwrap();
        let pool = FilePool::start(2, 4, Arc::new(RealFs)).expect("pool");
        let report = sweep(&connection, &pool, &RealFs, &spool).unwrap();
        assert_eq!(
            report.unreferenced_staged, 0,
            "a durable upload_progress reference keeps the spool copy"
        );
        assert!(spool.file_path(&ids[0]).exists());

        connection
            .execute(
                "DELETE FROM upload_progress WHERE operation_id = ?1",
                params![operation_id],
            )
            .unwrap();
        let report = sweep(&connection, &pool, &RealFs, &spool).unwrap();
        assert_eq!(report.unreferenced_staged, 1);
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while spool.file_path(&ids[0]).exists() && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(!spool.file_path(&ids[0]).exists());
    }

    #[test]
    fn an_unreferenced_staged_row_and_a_stale_pending_row_are_swept() {
        let (directory, mut connection, channel, _) = fixture();
        let spool = Spool::open(directory.path()).expect("spool");
        let staged = reserve(&mut connection, &channel, None, &[candidate("lost.txt", 1)]).unwrap();
        let pending =
            reserve(&mut connection, &channel, None, &[candidate("gone.txt", 1)]).unwrap();
        let staged_entries = entries(&staged, &[candidate("lost.txt", 1)]);
        {
            let transaction = connection.transaction().unwrap();
            stage_rows(&transaction, &staged_entries, &channel, None).unwrap();
            transaction.commit().unwrap();
        }
        for id in staged.iter().chain(pending.iter()) {
            std::fs::write(spool.file_path(id), b"x").unwrap();
            std::fs::write(spool.temp_path(id), b"x").unwrap();
        }
        let pool = FilePool::start(2, 4, Arc::new(RealFs)).expect("pool");
        let report = sweep(&connection, &pool, &RealFs, &spool).unwrap();
        assert_eq!(report.temp_files, 2);
        assert_eq!(report.interrupted, 1);
        assert_eq!(report.unreferenced_staged, 1);
        let count: i64 = connection
            .query_row("SELECT count(*) FROM spool_files", [], |row| row.get(0))
            .unwrap();
        assert_eq!(count, 0);
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while (spool.file_path(&staged[0]).exists() || spool.file_path(&pending[0]).exists())
            && std::time::Instant::now() < deadline
        {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(!spool.file_path(&staged[0]).exists());
        assert!(!spool.file_path(&pending[0]).exists());
        assert!(!spool.temp_path(&pending[0]).exists());
    }

    #[test]
    fn release_removes_the_row_and_file_even_when_the_pool_queue_is_full() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::{Condvar, Mutex};

        struct BlockedFs {
            started: Arc<AtomicBool>,
            release: Arc<(Mutex<bool>, Condvar)>,
        }
        impl FileOps for BlockedFs {
            fn inspect(&self, _root: &Path, _relative: &str) -> Result<SourceInfo, FileFailure> {
                self.started.store(true, Ordering::SeqCst);
                let (lock, condvar) = &*self.release;
                let mut released = lock.lock().unwrap();
                while !*released {
                    released = condvar.wait(released).unwrap();
                }
                Err(FileFailure::Io)
            }
            fn copy(
                &self,
                _source: &Path,
                _temp: &Path,
                _final_path: &Path,
                _expected: &SourceInfo,
            ) -> Result<CopyResult, FileFailure> {
                Err(FileFailure::Io)
            }
            fn remove(&self, path: &Path) {
                RealFs.remove(path)
            }
            fn list(&self, dir: &Path) -> Result<Vec<PathBuf>, FileFailure> {
                RealFs.list(dir)
            }
        }

        let (directory, mut connection, channel, _) = fixture();
        let spool = Spool::open(directory.path()).expect("spool");
        let ids = reserve(&mut connection, &channel, None, &[candidate("lost.txt", 1)]).unwrap();
        std::fs::write(spool.file_path(&ids[0]), b"x").unwrap();
        std::fs::write(spool.temp_path(&ids[0]), b"x").unwrap();

        let started = Arc::new(AtomicBool::new(false));
        let gate = Arc::new((Mutex::new(false), Condvar::new()));
        let pool = FilePool::start(
            1,
            1,
            Arc::new(BlockedFs {
                started: started.clone(),
                release: gate.clone(),
            }),
        )
        .expect("pool");
        let _running = pool.inspect(Path::new("/synthetic"), "a").expect("running");
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while !started.load(Ordering::SeqCst) && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(1));
        }
        assert!(started.load(Ordering::SeqCst), "the blocking job started");
        let _queued = pool.inspect(Path::new("/synthetic"), "b").expect("queued");

        // The queue is saturated: the row must still lose its file.
        release(&connection, &pool, &spool, &ids).expect("release");
        assert_eq!(
            connection
                .query_row(
                    "SELECT count(*) FROM spool_files WHERE spool_id = ?1",
                    params![&ids[0]],
                    |row| row.get::<_, i64>(0),
                )
                .unwrap(),
            0
        );
        assert!(
            !spool.file_path(&ids[0]).exists(),
            "a full queue must not leave an untracked spool file"
        );

        let (lock, condvar) = &*gate;
        *lock.lock().unwrap() = true;
        condvar.notify_all();
    }

    #[test]
    fn an_expired_queued_copy_is_kept_until_it_fails_then_reclaimed() {
        let (directory, mut connection, channel, agent) = fixture();
        let spool = Spool::open(directory.path()).expect("spool");
        let candidates = vec![candidate("expiring.txt", 1)];
        let ids = reserve(&mut connection, &channel, None, &candidates).unwrap();
        let staged = entries(&ids, &candidates);
        {
            let transaction = connection.transaction().unwrap();
            stage_rows(&transaction, &staged, &channel, None).unwrap();
            transaction.commit().unwrap();
        }
        connection
            .execute(
                "INSERT INTO outbox
                 (channel_id, sender_agent_id, operation_id, message_id, generation,
                  digest, staged_files, state, expires_at, created_at, updated_at)
                 VALUES (?1, ?2, ?3, ?4, 1, 'digest', ?5, 'queued',
                         strftime('%Y-%m-%dT%H:%M:%SZ', 'now', '-1 hour'), ?6, ?6)",
                params![
                    channel,
                    agent,
                    Uuid::new_v4().to_string(),
                    Uuid::new_v4().to_string(),
                    attachments::staged_files(&staged),
                    TIMESTAMP
                ],
            )
            .unwrap();
        std::fs::write(spool.file_path(&ids[0]), b"x").unwrap();
        let pool = FilePool::start(2, 4, Arc::new(RealFs)).expect("pool");

        // A queued row still owns its copy, even when its expiry has passed but
        // expiry has not run yet.
        assert!(reclaim(&connection, &pool, &spool).is_empty());
        assert!(spool.file_path(&ids[0]).exists());

        assert_eq!(crate::messages::expire_queued(&connection).unwrap(), 1);
        assert_eq!(reclaim(&connection, &pool, &spool), ids);
        assert_eq!(
            connection
                .query_row(
                    "SELECT count(*) FROM spool_files WHERE spool_id = ?1",
                    params![&ids[0]],
                    |row| row.get::<_, i64>(0),
                )
                .unwrap(),
            0
        );
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while spool.file_path(&ids[0]).exists() && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(
            !spool.file_path(&ids[0]).exists(),
            "an expired send loses its spool copy"
        );
    }

    #[test]
    fn operation_ids_recover_the_manifest_from_outbox_and_held_payload() {
        let (directory, mut connection, channel, agent) = fixture();
        let _spool = Spool::open(directory.path()).expect("spool");
        let ids = reserve(&mut connection, &channel, None, &[candidate("a.txt", 1)]).unwrap();
        let manifest_text = attachments::staged_files(&entries(&ids, &[candidate("a.txt", 1)]));
        let operation = Uuid::new_v4().to_string();
        connection
            .execute(
                "INSERT INTO outbox
                 (channel_id, sender_agent_id, operation_id, message_id, generation,
                  digest, staged_files, state, created_at, updated_at)
                 VALUES (?1, ?2, ?3, ?4, 1, 'digest', ?5, 'queued', ?6, ?6)",
                params![
                    channel,
                    agent,
                    operation,
                    Uuid::new_v4().to_string(),
                    manifest_text,
                    TIMESTAMP
                ],
            )
            .unwrap();
        assert_eq!(operation_spool_ids(&connection, &operation).unwrap(), ids);

        let held_operation = Uuid::new_v4().to_string();
        let payload = merge_manifest_into_payload("{}", &manifest_text);
        connection
            .execute(
                "INSERT INTO held_drafts
                 (channel_id, sender_agent_id, operation_id, message_id, generation,
                  digest, payload, reason, held_at)
                 VALUES (?1, ?2, ?3, ?4, 1, 'digest', ?5, 'grant_revoked', ?6)",
                params![
                    channel,
                    agent,
                    held_operation,
                    Uuid::new_v4().to_string(),
                    payload,
                    TIMESTAMP
                ],
            )
            .unwrap();
        assert_eq!(
            operation_spool_ids(&connection, &held_operation).unwrap(),
            ids
        );
    }
}
