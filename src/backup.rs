//! Off-host backup and restore (F-032).
//!
//! `postquay backup create` runs as a separate process against a live server.
//! It holds a maintenance lease under `maintenance/`, takes a consistent SQLite
//! online backup through a read-only connection (never the writer, never a
//! live-file copy), enumerates the referenced blobs from that snapshot, copies
//! and verifies each blob, exports the revocation, audit and deletion records
//! and writes the manifest last. A backup set is plaintext by default; the
//! optional `--encrypt-to RECIPIENT` step wraps every file through an injected
//! external tool (S5-O2), and no key material is stored here.
//!
//! `postquay backup restore` verifies the manifest, every digest and the SQLite
//! integrity, applies the revocations, ends sessions and expires interrupted
//! uploads in one transaction, and renames the verified tree into place. It
//! never binds or serves, and it refuses a set whose revocation history cannot
//! be verified. No migration is added (S5-R7): server schema stays 7.

use crate::domain::ErrorBody;
use crate::server::Clock;
use crate::server::config::{self, ValidatedConfig};
use crate::server::db;
use crate::server::events::rfc3339_utc;
use crate::server::fs as server_fs;
use crate::server::migrate;
use crate::server::sessions::{epoch_seconds, parse_rfc3339_seconds};
use crate::server::uploads;
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::hash_map::Entry;
use std::collections::{BTreeSet, HashMap};
use std::fs::{File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant, SystemTime};

/// The backup set format this build writes and reads.
pub const FORMAT_VERSION: i64 = 1;
/// The version header carried by every JSONL export.
pub const LOG_VERSION: i64 = 1;
/// The maintenance lease expires at most six hours after creation (S5-R6).
pub const LEASE_SECONDS: i64 = 6 * 60 * 60;
pub const SET_PREFIX: &str = "backup-";
pub const MANIFEST_FILE: &str = "manifest.json";
pub const SET_DATABASE_FILE: &str = "server.sqlite3";
pub const SET_FILES_DIR: &str = "files";
pub const SET_STAGE_DIR: &str = "stage";
pub const SET_MAINTENANCE_DIR: &str = "maintenance";
pub const REVOCATIONS_FILE: &str = "revocations.jsonl";
pub const AUDIT_FILE: &str = "audit.jsonl";
pub const DELETIONS_FILE: &str = "deletions.jsonl";
/// The restored deletion records the server applies at startup before serving.
pub const PENDING_DELETIONS_FILE: &str = "pending-deletions.jsonl";
/// Persists the operator's explicit restore override across startup and restart.
pub const DELETIONS_OVERRIDE_FILE: &str = "deletions-independent-unavailable";
pub(crate) const RESTORE_EPOCH_FILE: &str = "restore-epoch";

/// The applied deletion records, kept beside the journal as proof of what the
/// server reconciled before readiness.
pub const APPLIED_DELETIONS_FILE: &str = "deletions-applied.jsonl";
pub const CHECKSUMS_FILE: &str = "checksums.sha256";
/// The suffix the external encryption tool writes next to every stored file.
pub const CIPHERTEXT_SUFFIX: &str = ".age";

/// How often a running backup writes its lease again.
const LEASE_RENEW_SECONDS: i64 = 60;
/// How long the live database may stay locked before the backup gives up.
const BUSY_LIMIT: Duration = Duration::from_secs(30);
/// Where a restore takes its deletion records from (F-042). A set's own
/// `deletions.jsonl` is complete only up to the moment of the backup, so a
/// restore of a pre-purge set must merge the separately replicated log; the
/// operator may instead acknowledge the unverified history explicitly.
#[derive(Debug, Clone, Copy)]
pub enum DeletionSource<'a> {
    /// `--deletions PATH`: the independently replicated log is merged over the
    /// set's log and reported as `deletions_independent:true`.
    Independent(&'a Path),
    /// `--no-independent-deletions`: the operator explicitly accepts a history
    /// that is only as complete as the backup set. Reported and warned about.
    AcceptedUnverified,
}
pub const ENCRYPTION_NONE: &str = "none";
pub const MAX_RECIPIENT: usize = 512;
pub const MAX_IDENTITY: usize = 1024;
/// An abandoned restore sibling older than this is removed by the next attempt.
pub const RESTORE_LEFTOVER_SECONDS: u64 = 60 * 60;
const HASH_BUFFER: usize = 64 * 1024;
const BACKUP_PAGES_PER_STEP: i32 = 128;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Counts {
    pub channels: i64,
    pub messages: i64,
    pub attachments: i64,
    pub blobs: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BlobEntry {
    pub channel_id: String,
    pub blob_id: String,
    pub size_bytes: i64,
    pub sha256: String,
}

/// One restored channel's sequence head. IDs only: the operator compares these
/// with the devices' cursors after a restore with a data gap (finding 5).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChannelHead {
    pub channel_id: String,
    pub head_seq: i64,
}

/// One exported revocation. The records are idempotent on restore.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Revocation {
    Membership {
        org_id: String,
        account_id: String,
        state: String,
    },
    DeviceGrant {
        org_id: String,
        device_id: String,
    },
}

/// One content-free audit row. It is exported and digest-verified; S07 owns
/// deletion records, so restore never applies audit rows.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuditEntry {
    pub audit_id: String,
    pub org_id: String,
    /// Absent when the operator acted on the server itself.
    #[serde(default)]
    pub actor_account_id: Option<String>,
    pub action: String,
    #[serde(default)]
    pub target_account_id: Option<String>,
    #[serde(default)]
    pub target_device_id: Option<String>,
    pub created_at: String,
}

/// One content-free deletion record (F-042, S7-R2; F-047). A `channel_purge`
/// proves the channel's content was removed; a `message_retired` proves one
/// message was retired by a server trim. Both carry IDs, integers and
/// timestamps only: no body, subject, name, path, token or member identity.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum DeletionRecord {
    ChannelPurge {
        channel_id: String,
        org_id: String,
        generation: i64,
        #[serde(default)]
        archived_at: Option<String>,
        purge_requested_at: String,
        purged_at: String,
        outcome: String,
        audit_ref: String,
    },
    /// One retired message (F-047). `retention_revision` is the revision the
    /// job published, so a device at revision N applies exactly the rows above
    /// N.
    MessageRetired {
        channel_id: String,
        org_id: String,
        message_id: String,
        thread_id: String,
        retention_revision: i64,
        retired_at: String,
        job_id: String,
    },
    TaskRetired {
        channel_id: String,
        org_id: String,
        task_id: String,
        visibility_seq: i64,
        retired_at: String,
    },
}

impl DeletionRecord {
    #[cfg(test)]
    fn channel_id(&self) -> &str {
        match self {
            Self::ChannelPurge { channel_id, .. }
            | Self::MessageRetired { channel_id, .. }
            | Self::TaskRetired { channel_id, .. } => channel_id,
        }
    }

    /// Structural validation. A record that fails is `deletions_invalid`; the
    /// restore never guesses at a missing field.
    fn validate(&self) -> Result<(), BackupError> {
        match self {
            Self::ChannelPurge {
                channel_id,
                org_id,
                generation,
                purge_requested_at,
                purged_at,
                outcome,
                audit_ref,
                ..
            } => {
                if uuid::Uuid::parse_str(channel_id).is_err()
                    || uuid::Uuid::parse_str(org_id).is_err()
                    || *generation < 1
                    || purge_requested_at.is_empty()
                    || purged_at.is_empty()
                    || outcome != "removed"
                    || uuid::Uuid::parse_str(audit_ref).is_err()
                {
                    return Err(BackupError::new(
                        "deletions_invalid",
                        false,
                        "A deletion record is malformed.",
                    ));
                }
                Ok(())
            }
            Self::TaskRetired {
                channel_id,
                org_id,
                task_id,
                visibility_seq,
                retired_at,
            } => {
                if [channel_id, org_id, task_id]
                    .into_iter()
                    .any(|id| uuid::Uuid::parse_str(id).is_err())
                    || *visibility_seq < 1
                    || retired_at.is_empty()
                {
                    return Err(BackupError::deletions_invalid());
                }
                Ok(())
            }
            Self::MessageRetired {
                channel_id,
                org_id,
                message_id,
                thread_id,
                retention_revision,
                retired_at,
                job_id,
            } => {
                if uuid::Uuid::parse_str(channel_id).is_err()
                    || uuid::Uuid::parse_str(org_id).is_err()
                    || uuid::Uuid::parse_str(message_id).is_err()
                    || uuid::Uuid::parse_str(thread_id).is_err()
                    || uuid::Uuid::parse_str(job_id).is_err()
                    || *retention_revision < 1
                    || retired_at.is_empty()
                {
                    return Err(BackupError::new(
                        "deletions_invalid",
                        false,
                        "A deletion record is malformed.",
                    ));
                }
                Ok(())
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Manifest {
    format_version: i64,
    complete: bool,
    schema_version: i64,
    application_version: String,
    created_at: String,
    counts: Counts,
    sqlite_sha256: String,
    revocations_sha256: String,
    audit_sha256: String,
    deletions_sha256: String,
    encryption: String,
    /// False until S07 populates deletion records; the empty, versioned log is
    /// accepted and reported as "not available".
    #[serde(default)]
    deletions_available: bool,
    /// The number of durable tombstone records exported with the set. Defaults
    /// to zero for a pre-S07 manifest that predates the field.
    #[serde(default)]
    deletions_count: usize,
    blobs: Vec<BlobEntry>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct LeaseBody {
    backup_id: String,
    owner_process: u32,
    kind: String,
    created_at: String,
    expires_at: String,
}

/// A backup/restore refusal. Descriptions stay generic: no path, blob name,
/// body, subject, token or key material.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackupError {
    pub code: &'static str,
    pub retryable: bool,
    pub description: &'static str,
}

impl BackupError {
    pub fn new(code: &'static str, retryable: bool, description: &'static str) -> Self {
        Self {
            code,
            retryable,
            description,
        }
    }

    pub fn to_error_body(&self) -> ErrorBody {
        ErrorBody::new(self.code, self.retryable, self.description)
    }

    pub fn in_progress() -> Self {
        Self::new(
            "backup_in_progress",
            true,
            "Another backup holds the maintenance lease for this data directory; retry after it finishes or its lease expires.",
        )
    }

    pub fn source_unavailable() -> Self {
        Self::new(
            "backup_source_unavailable",
            true,
            "The live server database could not be opened read-only; start the server and retry.",
        )
    }

    pub fn source_corrupt() -> Self {
        Self::new(
            "backup_source_corrupt",
            false,
            "The live server data is missing or failed a consistency check; the backup set has no manifest.",
        )
    }

    pub fn insufficient_storage() -> Self {
        Self::new(
            "insufficient_storage",
            true,
            "The backup destination does not have enough free space.",
        )
    }

    pub fn encryptor_unavailable() -> Self {
        Self::new(
            "encryptor_unavailable",
            true,
            "The configured external encryption tool could not run; nothing was encrypted.",
        )
    }

    pub fn set_incomplete() -> Self {
        Self::new(
            "backup_set_incomplete",
            false,
            "The backup set is incomplete: it has no complete manifest.",
        )
    }

    pub fn set_corrupt(description: &'static str) -> Self {
        Self::new("backup_set_corrupt", false, description)
    }

    pub fn schema_newer() -> Self {
        Self::new(
            "backup_schema_newer",
            false,
            "The backup set carries a newer schema than this build supports.",
        )
    }

    pub fn application_newer() -> Self {
        Self::new(
            "backup_application_newer",
            false,
            "The backup set was written by a newer build than this binary.",
        )
    }

    pub fn target_not_empty() -> Self {
        Self::new(
            "backup_target_not_empty",
            false,
            "The restore target must be absent or an empty directory.",
        )
    }

    /// The tool was there and gave the set no plain text back.
    pub fn decryption_failed() -> Self {
        Self::new(
            "decryption_failed",
            false,
            "The backup set could not be decrypted; the target was left untouched. Check the file given with --decrypt-with: it must be the identity for the recipient the set was encrypted to, and it must need no passphrase.",
        )
    }

    pub fn decryption_required() -> Self {
        Self::new(
            "decryption_required",
            false,
            "The backup set is encrypted; restore requires --decrypt-with IDENTITY.",
        )
    }

    pub fn invalid_arguments() -> Self {
        Self::new(
            "invalid_backup_arguments",
            false,
            "backup requires --config, and create requires --output or restore requires --set.",
        )
    }

    pub fn deletions_unavailable() -> Self {
        Self::new(
            "deletions_unavailable",
            false,
            "The backup set's deletion history is not verified; supply the separately replicated log with --deletions, or acknowledge the unverified history explicitly with --no-independent-deletions.",
        )
    }

    pub fn conflicting_deletion_arguments() -> Self {
        Self::new(
            "invalid_backup_arguments",
            false,
            "Restore accepts either --deletions PATH or --no-independent-deletions, not both.",
        )
    }

    pub fn deletions_invalid() -> Self {
        Self::new(
            "deletions_invalid",
            false,
            "A deletion record is malformed or the restored tree cannot be reconciled before serving.",
        )
    }

    pub fn failed(description: &'static str) -> Self {
        Self::new("backup_failed", false, description)
    }

    fn write_failed() -> Self {
        Self::failed("The backup could not be written; the set has no manifest.")
    }

    fn restore_failed() -> Self {
        Self::failed("The restore could not be completed; the target was left untouched.")
    }
}

impl std::fmt::Display for BackupError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.description)
    }
}

impl std::error::Error for BackupError {}

/// Wraps a completed plaintext set through an operator-provided external tool.
/// The trait exists so tests inject a fake; production runs `age` from PATH.
pub trait Encryptor {
    /// Fail closed before any set is written when the tool is not usable.
    fn available(&self) -> Result<(), BackupError> {
        Ok(())
    }

    fn encrypt(
        &self,
        plaintext: &Path,
        ciphertext: &Path,
        recipient: &str,
    ) -> Result<(), BackupError>;
}

/// Decrypts one stored file of an encrypted set.
pub trait Decryptor {
    fn available(&self) -> Result<(), BackupError> {
        Ok(())
    }

    fn decrypt(
        &self,
        ciphertext: &Path,
        plaintext: &Path,
        identity: &str,
    ) -> Result<(), BackupError>;
}

/// Runs the operator-installed `age` binary from PATH. No tool path, recipient
/// secret or identity file is stored in the repository, the manifest or logs.
#[derive(Debug, Clone, Copy, Default)]
pub struct AgeTool;

impl AgeTool {
    pub fn new() -> Self {
        Self
    }

    fn run(arguments: &[&str]) -> Result<(), BackupError> {
        let status = Command::new("age")
            .args(arguments)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        match status {
            Ok(status) if status.success() => Ok(()),
            _ => Err(BackupError::encryptor_unavailable()),
        }
    }
}

impl Encryptor for AgeTool {
    fn available(&self) -> Result<(), BackupError> {
        Self::run(&["--version"])
    }

    fn encrypt(
        &self,
        plaintext: &Path,
        ciphertext: &Path,
        recipient: &str,
    ) -> Result<(), BackupError> {
        let plaintext = path_argument(plaintext)?;
        let ciphertext = path_argument(ciphertext)?;
        Self::run(&[
            "--encrypt",
            "--recipient",
            recipient,
            "--output",
            &ciphertext,
            &plaintext,
        ])
    }
}

impl Decryptor for AgeTool {
    fn available(&self) -> Result<(), BackupError> {
        Self::run(&["--version"])
    }

    fn decrypt(
        &self,
        ciphertext: &Path,
        plaintext: &Path,
        identity: &str,
    ) -> Result<(), BackupError> {
        let ciphertext = path_argument(ciphertext)?;
        let plaintext = path_argument(plaintext)?;
        Self::run(&[
            "--decrypt",
            "--identity",
            identity,
            "--output",
            &plaintext,
            &ciphertext,
        ])
        .map_err(|_| BackupError::decryption_failed())
    }
}

/// A path as a UTF-8 command argument. A non-UTF-8 operator path fails closed
/// rather than being guessed.
fn path_argument(path: &Path) -> Result<String, BackupError> {
    path.to_str()
        .map(str::to_owned)
        .ok_or_else(BackupError::encryptor_unavailable)
}

/// Next to the leases; it stays when no backup runs.
const BACKUP_LOCK: &str = "backup.lock";

/// One held maintenance lease: `maintenance/lease-<backup_id>.json`, 0600, with
/// an owner process, a creation time and an expiry of at most six hours
/// (S5-R6). It is renewed while the backup runs and removed on success or a
/// recorded failure.
#[derive(Debug)]
pub struct Lease {
    path: PathBuf,
    backup_id: String,
    created_at: i64,
    renewed_at: std::cell::Cell<i64>,
    /// Held as long as the backup runs, and freed by the system if it dies.
    _lock: std::fs::File,
}

impl Lease {
    pub fn acquire(
        data_dir: &Path,
        backup_id: &str,
        clock: &dyn Clock,
    ) -> Result<Self, BackupError> {
        let directory = data_dir.join(uploads::MAINTENANCE_DIR);
        server_fs::prepare_state_dir(&directory).map_err(|_| BackupError::write_failed())?;
        // The lease files tell the clean-up jobs that a backup runs. Only a lock
        // keeps two that start at the same moment apart.
        let lock = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(directory.join(BACKUP_LOCK))
            .map_err(|_| BackupError::write_failed())?;
        match lock.try_lock() {
            Ok(()) => {}
            Err(std::fs::TryLockError::WouldBlock) => return Err(BackupError::in_progress()),
            Err(std::fs::TryLockError::Error(_)) => return Err(BackupError::write_failed()),
        }
        let now = epoch_seconds(clock.now());
        remove_expired_leases(&directory, now)?;
        if first_active_lease(&directory, now, Some(backup_id))?.is_some() {
            return Err(BackupError::in_progress());
        }

        let path = directory.join(format!("{}{backup_id}.json", uploads::LEASE_PREFIX));
        write_lease_file(&path, backup_id, now, now + LEASE_SECONDS)?;

        Ok(Self {
            path,
            backup_id: backup_id.to_owned(),
            created_at: now,
            renewed_at: std::cell::Cell::new(now),
            _lock: lock,
        })
    }

    /// Rewrite the expiry as `now + 6 h` so a long copy never lets it lapse.
    /// Writing waits for the disk, so calls within a minute do nothing.
    pub fn renew(&self, clock: &dyn Clock) -> Result<(), BackupError> {
        let now = epoch_seconds(clock.now());
        if (0..LEASE_RENEW_SECONDS).contains(&(now - self.renewed_at.get())) {
            return Ok(());
        }
        write_lease_file(
            &self.path,
            &self.backup_id,
            self.created_at,
            now + LEASE_SECONDS,
        )?;
        self.renewed_at.set(now);
        Ok(())
    }

    /// Remove the lease. Removal is best effort: a lease that cannot be removed
    /// stops blocking once it expires.
    pub fn release(self) -> Result<(), BackupError> {
        match std::fs::remove_file(&self.path) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(_) => Err(BackupError::write_failed()),
        }
    }

    #[cfg(test)]
    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn backup_id(&self) -> &str {
        &self.backup_id
    }
}

fn write_lease_file(
    path: &Path,
    backup_id: &str,
    created_at: i64,
    expires_at: i64,
) -> Result<(), BackupError> {
    let body = LeaseBody {
        backup_id: backup_id.to_owned(),
        owner_process: std::process::id(),
        kind: "backup".to_owned(),
        created_at: rfc3339_utc(
            SystemTime::UNIX_EPOCH + Duration::from_secs(created_at.max(0) as u64),
        ),
        expires_at: rfc3339_utc(
            SystemTime::UNIX_EPOCH + Duration::from_secs(expires_at.max(0) as u64),
        ),
    };
    let text = serde_json::to_string(&body).map_err(|_| BackupError::write_failed())?;

    let directory = path.parent().ok_or_else(BackupError::write_failed)?;
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(BackupError::write_failed)?;
    let temporary = directory.join(format!("{name}.tmp"));
    write_file(&temporary, text.as_bytes(), true)?;
    sync_dir(directory).map_err(|_| BackupError::write_failed())?;
    std::fs::rename(&temporary, path).map_err(|_| BackupError::write_failed())?;
    sync_dir(directory).map_err(|_| BackupError::write_failed())?;
    Ok(())
}

/// Remove every lease whose `expires_at` has passed. A malformed or unreadable
/// lease is left for the sweep, which ignores it too.
fn remove_expired_leases(directory: &Path, now: i64) -> Result<(), BackupError> {
    let Ok(entries) = std::fs::read_dir(directory) else {
        return Ok(());
    };
    for entry in entries.flatten() {
        let Some(id) = lease_id(&entry.file_name()) else {
            continue;
        };
        let Ok(text) = std::fs::read_to_string(entry.path()) else {
            tracing::info!(lease_id = %id, "ignoring an unreadable maintenance lease");
            continue;
        };
        let Ok(value) = serde_json::from_str::<Value>(&text) else {
            continue;
        };
        let Some(expires) = value
            .get("expires_at")
            .and_then(Value::as_str)
            .and_then(parse_rfc3339_seconds)
        else {
            continue;
        };
        if expires <= now {
            let _ = std::fs::remove_file(entry.path());
        }
    }
    Ok(())
}

/// The unexpired lease that sorts first by `(created_at, id)`, excluding one
/// backup ID. Only the ID and creation time are read.
fn first_active_lease(
    directory: &Path,
    now: i64,
    excluding: Option<&str>,
) -> Result<Option<(String, i64)>, BackupError> {
    let Ok(entries) = std::fs::read_dir(directory) else {
        return Ok(None);
    };
    let mut active: Vec<(String, i64)> = Vec::new();
    for entry in entries.flatten() {
        let Some(id) = lease_id(&entry.file_name()) else {
            continue;
        };
        if excluding == Some(id.as_str()) {
            continue;
        }
        let Ok(text) = std::fs::read_to_string(entry.path()) else {
            continue;
        };
        let Ok(value) = serde_json::from_str::<Value>(&text) else {
            continue;
        };
        let Some(expires) = value
            .get("expires_at")
            .and_then(Value::as_str)
            .and_then(parse_rfc3339_seconds)
        else {
            continue;
        };
        if expires <= now {
            continue;
        }
        let created = value
            .get("created_at")
            .and_then(Value::as_str)
            .and_then(parse_rfc3339_seconds)
            .unwrap_or(i64::MAX);
        active.push((id, created));
    }
    active.sort();
    Ok(active.into_iter().next())
}

fn lease_id(name: &std::ffi::OsStr) -> Option<String> {
    let name = name.to_str()?;
    let id = name
        .strip_prefix(uploads::LEASE_PREFIX)?
        .strip_suffix(".json")?;
    if id.is_empty() {
        return None;
    }
    Some(id.to_owned())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CreateReport {
    pub set: PathBuf,
    pub counts: Counts,
    pub duration_ms: u64,
}

impl CreateReport {
    pub fn to_json(&self) -> Value {
        json!({
            "set": self.set.display().to_string(),
            "counts": self.counts,
            "duration_ms": self.duration_ms,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RestoreReport {
    pub restored_to: PathBuf,
    pub schema_version: i64,
    pub application_version: String,
    pub counts: Counts,
    pub revocations: usize,
    pub deletions: usize,
    pub deletions_available: bool,
    /// True when an independent deletion log was merged. False when the operator
    /// typed `--no-independent-deletions`, so the restored history is only as
    /// complete as the backup set (F-042).
    pub deletions_independent: bool,
    /// The merged deletion records written to `pending-deletions.jsonl` for the
    /// server to apply before readiness (F-042).
    pub deletions_pending: usize,
    /// The restored per-channel sequence heads, IDs only. A device whose cursor
    /// is above a head is ahead of the restored server.
    pub channel_heads: Vec<ChannelHead>,
    pub recovery_ms: u64,
}

impl RestoreReport {
    pub fn to_json(&self) -> Value {
        json!({
            "restored_to": self.restored_to.display().to_string(),
            "schema_version": self.schema_version,
            "application_version": self.application_version,
            "counts": self.counts,
            "revocations": self.revocations,
            "deletions": self.deletions,
            "deletions_available": self.deletions_available,
            "deletions_independent": self.deletions_independent,
            "deletions_pending": self.deletions_pending,
            "channel_heads": self.channel_heads,
            "recovery_ms": self.recovery_ms,
        })
    }
}

/// Create one backup set from the live server described by `config_path`.
pub fn create(
    config_path: &Path,
    output_dir: &Path,
    encrypt_to: Option<&str>,
    encryptor: &dyn Encryptor,
    clock: &dyn Clock,
) -> Result<CreateReport, BackupError> {
    let started = Instant::now();
    restrict_umask();
    let config = config::load(config_path).map_err(config_error)?;
    let recipient = match encrypt_to {
        None => None,
        Some(recipient) => Some(validate_recipient(recipient)?),
    };
    if recipient.is_some() {
        encryptor.available()?;
    }
    prepare_output_dir(output_dir)?;

    let live_database = config.data_dir.join(server_fs::DATABASE_FILE);
    match server_fs::inspect_database(&live_database) {
        Ok(server_fs::DatabaseInspection::Present { .. }) => {}
        Ok(_) => return Err(BackupError::source_unavailable()),
        Err(_) => return Err(BackupError::source_unavailable()),
    }

    let backup_id = uuid::Uuid::new_v4().to_string();
    let lease = Lease::acquire(&config.data_dir, &backup_id, clock)?;
    let now = clock.now();
    let set_dir = output_dir.join(format!(
        "{SET_PREFIX}{}-{}",
        utc_compact(epoch_seconds(now)),
        lease.backup_id()
    ));
    let outcome = create_set(
        &config,
        &live_database,
        &set_dir,
        now,
        recipient.as_deref(),
        encryptor,
        &lease,
        clock,
    );
    let outcome = match outcome {
        Ok(counts) => Ok((set_dir, counts)),
        Err(error) => {
            // Every failure returned by `create_set` is a recorded failure, so
            // the partial set is removed: without a manifest it is incomplete,
            // and a requested encryption may still have plaintext staged. Only
            // a crash (no returned error) leaves the directory behind, and
            // restore refuses a set without a complete manifest.
            remove_partial_set(&set_dir);
            Err(error)
        }
    };
    if lease.release().is_err() {
        tracing::warn!("the maintenance lease could not be removed; it expires on its own");
    }
    outcome.map(|(set, counts)| CreateReport {
        set,
        counts,
        duration_ms: started.elapsed().as_millis() as u64,
    })
}

/// Remove one partial set directory. Best effort: a set that cannot be removed
/// has no manifest, so restore refuses it and the operator may delete it.
fn remove_partial_set(set_dir: &Path) {
    if let Err(error) = std::fs::remove_dir_all(set_dir)
        && error.kind() != std::io::ErrorKind::NotFound
    {
        tracing::warn!(
            "a partial backup set could not be removed; it has no manifest and restore refuses it"
        );
    }
}

#[allow(clippy::too_many_arguments)]
fn create_set(
    config: &ValidatedConfig,
    live_database: &Path,
    set_dir: &Path,
    now: SystemTime,
    recipient: Option<&str>,
    encryptor: &dyn Encryptor,
    lease: &Lease,
    clock: &dyn Clock,
) -> Result<Counts, BackupError> {
    server_fs::prepare_state_dir(set_dir).map_err(|_| BackupError::write_failed())?;
    let files_dir = set_dir.join(SET_FILES_DIR);
    server_fs::prepare_state_dir(&files_dir).map_err(|_| BackupError::write_failed())?;
    let output_dir = set_dir.parent().ok_or_else(BackupError::write_failed)?;

    // Disk headroom for the SQLite copy and the blob copy before writing.
    let database_bytes = std::fs::metadata(live_database)
        .map(|metadata| metadata.len())
        .map_err(|_| BackupError::source_unavailable())?;
    if let Some(headroom) = uploads::headroom(output_dir)
        && headroom.available < database_bytes
    {
        return Err(BackupError::insufficient_storage());
    }

    // The online backup runs on a separate read-only connection. The source
    // connection is never used to write, and a live-file copy is forbidden.
    let source = db::open_reader(live_database).map_err(|_| BackupError::source_unavailable())?;
    crate::self_update::hold_snapshot(&source).map_err(|_| BackupError::source_unavailable())?;
    let backup_database = set_dir.join(SET_DATABASE_FILE);
    let mut destination =
        Connection::open(&backup_database).map_err(|_| BackupError::write_failed())?;
    destination
        .busy_timeout(db::BUSY_TIMEOUT)
        .map_err(|_| BackupError::write_failed())?;
    {
        let backup = rusqlite::backup::Backup::new(&source, &mut destination)
            .map_err(|_| BackupError::source_unavailable())?;
        let mut busy_since = None;
        loop {
            lease.renew(clock)?;
            match backup.step(BACKUP_PAGES_PER_STEP) {
                Ok(rusqlite::backup::StepResult::Done) => break,
                Ok(rusqlite::backup::StepResult::More) => busy_since = None,
                Ok(rusqlite::backup::StepResult::Busy | rusqlite::backup::StepResult::Locked) => {
                    let since = *busy_since.get_or_insert_with(std::time::Instant::now);
                    if since.elapsed() >= BUSY_LIMIT {
                        return Err(BackupError::source_unavailable());
                    }
                    std::thread::sleep(Duration::from_millis(10));
                }
                Ok(_) => return Err(BackupError::source_corrupt()),
                Err(error) => return Err(copy_error(&error)),
            }
        }
    }
    // Leave the copy in rollback-journal mode so the set carries no WAL sidecar
    // and stays portable.
    let _ = destination.execute_batch("PRAGMA journal_mode = DELETE");
    drop(destination);
    drop(source);
    secure_file(&backup_database).map_err(|_| BackupError::write_failed())?;
    remove_sidecars(&backup_database);

    let sqlite_sha256 = sha256_file(&backup_database).map_err(|_| BackupError::write_failed())?;
    let snapshot = read_snapshot(&backup_database)?;

    let total_blobs: u64 = snapshot
        .blobs
        .iter()
        .map(|blob| blob.size_bytes.max(0) as u64)
        .sum();
    if let Some(headroom) = uploads::headroom(output_dir)
        && headroom.available < total_blobs.saturating_add(database_bytes)
    {
        return Err(BackupError::insufficient_storage());
    }

    let mut stored: Vec<(String, String)> =
        vec![(SET_DATABASE_FILE.to_owned(), sqlite_sha256.clone())];
    for blob in &snapshot.blobs {
        let source_path = uploads::blob_path(&config.data_dir, &blob.channel_id, &blob.blob_id);
        let relative = blob_relative_path(&blob.channel_id, &blob.blob_id);
        let destination_path = set_dir.join(&relative);
        if let Some(parent) = destination_path.parent() {
            server_fs::prepare_state_dir(parent).map_err(|_| BackupError::write_failed())?;
        }
        let (size, digest) = copy_file(&source_path, &destination_path)?;
        if size != blob.size_bytes.max(0) as u64 || digest != blob.sha256 {
            return Err(BackupError::source_corrupt());
        }
        stored.push((relative, digest));
        lease.renew(clock)?;
    }

    let revocations_text = versioned_log(&snapshot.revocations)?;
    let audit_text = versioned_log(&snapshot.audit)?;
    // A schema-12 set always writes the versioned tombstone log. An empty log
    // is authoritative only when the schema has `channel_tombstones`; an older
    // set marks the history unavailable and restore requires an independent
    // log (S7-R2 decision 20).
    let deletions_text = versioned_log(&snapshot.deletions)?;
    let revocations_sha256 = write_log(set_dir, REVOCATIONS_FILE, &revocations_text)?;
    let audit_sha256 = write_log(set_dir, AUDIT_FILE, &audit_text)?;
    let deletions_sha256 = write_log(set_dir, DELETIONS_FILE, &deletions_text)?;
    stored.push((REVOCATIONS_FILE.to_owned(), revocations_sha256.clone()));
    stored.push((AUDIT_FILE.to_owned(), audit_sha256.clone()));
    stored.push((DELETIONS_FILE.to_owned(), deletions_sha256.clone()));

    // Optional encryption wraps every stored file; the plaintext digests stay
    // in the manifest, so restore verifies both the stored and plaintext bytes.
    // A failure here is returned to `create`, which removes the whole set: a
    // requested encryption must never leave a plaintext set behind (S5-O2).
    let encryption = match recipient {
        None => ENCRYPTION_NONE.to_owned(),
        Some(recipient) => {
            let mut encrypted: Vec<(String, String)> = Vec::with_capacity(stored.len());
            for (relative, _) in &stored {
                let plaintext = set_dir.join(relative);
                let ciphertext = set_dir.join(format!("{relative}{CIPHERTEXT_SUFFIX}"));
                encryptor.encrypt(&plaintext, &ciphertext, recipient)?;
                secure_file(&ciphertext).map_err(|_| BackupError::write_failed())?;
                // The tool does not flush what it wrote, and the only other copy
                // goes next.
                File::open(&ciphertext)
                    .and_then(|file| file.sync_all())
                    .map_err(|_| BackupError::write_failed())?;
                let digest = sha256_file(&ciphertext).map_err(|_| BackupError::write_failed())?;
                std::fs::remove_file(&plaintext).map_err(|_| BackupError::write_failed())?;
                if let Some(parent) = ciphertext.parent() {
                    sync_dir(parent).map_err(|_| BackupError::write_failed())?;
                }
                encrypted.push((format!("{relative}{CIPHERTEXT_SUFFIX}"), digest));
                lease.renew(clock)?;
            }
            stored = encrypted;
            recipient.to_owned()
        }
    };

    let checksums = checksums_text(&stored);
    write_atomic(&set_dir.join(CHECKSUMS_FILE), checksums.as_bytes())?;

    // The blob files are flushed, but their directory entries and the channel
    // directories need to survive a crash before the manifest says complete.
    let channels: BTreeSet<_> = snapshot
        .blobs
        .iter()
        .map(|blob| blob.channel_id.as_str())
        .collect();
    for channel in channels {
        sync_dir(&files_dir.join(channel)).map_err(|_| BackupError::write_failed())?;
        lease.renew(clock)?;
    }
    sync_dir(&files_dir).map_err(|_| BackupError::write_failed())?;

    let manifest = Manifest {
        format_version: FORMAT_VERSION,
        complete: true,
        schema_version: snapshot.schema_version,
        application_version: env!("CARGO_PKG_VERSION").to_owned(),
        created_at: rfc3339_utc(now),
        counts: snapshot.counts,
        sqlite_sha256,
        revocations_sha256,
        audit_sha256,
        deletions_sha256,
        encryption,
        deletions_available: snapshot.deletions_available,
        deletions_count: snapshot.deletions.len(),
        blobs: snapshot.blobs,
    };
    let manifest_text =
        serde_json::to_vec_pretty(&manifest).map_err(|_| BackupError::write_failed())?;
    write_atomic(&set_dir.join(MANIFEST_FILE), &manifest_text)?;
    sync_dir(set_dir).map_err(|_| BackupError::write_failed())?;
    sync_dir(output_dir).map_err(|_| BackupError::write_failed())?;

    Ok(manifest.counts)
}

/// Restore one backup set into the data directory named by `config_path`.
pub fn restore(
    config_path: &Path,
    set_dir: &Path,
    decrypt_with: Option<&str>,
    deletions: Option<DeletionSource<'_>>,
    decryptor: &dyn Decryptor,
    clock: &dyn Clock,
) -> Result<RestoreReport, BackupError> {
    let started = Instant::now();
    restrict_umask();
    let config = config::load(config_path).map_err(config_error)?;
    let identity = match decrypt_with {
        None => None,
        Some(identity) => Some(validate_identity(identity)?),
    };

    let manifest = read_manifest(set_dir)?;
    let encrypted = manifest.encryption != ENCRYPTION_NONE;
    if encrypted {
        if identity.is_none() {
            return Err(BackupError::decryption_required());
        }
        decryptor.available()?;
    }

    let stored = stored_files(&manifest)?;
    verify_checksums(set_dir, &stored)?;

    let target = config.data_dir.clone();
    prepare_restore_target(&target)?;
    let parent = target.parent().ok_or_else(BackupError::target_not_empty)?;
    std::fs::create_dir_all(parent).map_err(|_| BackupError::restore_failed())?;
    let name = target
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(BackupError::target_not_empty)?;
    // Keep the lock file beside the target across attempts. Every restore of
    // this target uses the same inode while cleaning up and publishing.
    let _restore_lock =
        server_fs::DataDirLock::acquire_file(&parent.join(format!(".{name}.restore.lock")))
            .map_err(|error| match error {
                server_fs::FsError::Locked(_) => {
                    BackupError::failed("A restore is already running for this data directory.")
                }
                _ => BackupError::restore_failed(),
            })?;
    prepare_restore_target(&target)?;
    remove_leftover_restores(parent, &target)?;

    let temporary = parent.join(format!(".{name}.restore-{}", uuid::Uuid::new_v4()));
    server_fs::prepare_state_dir(&temporary).map_err(|_| {
        BackupError::failed(
            "The restore needs to create a folder beside data_dir and may not. Run it as root, then give data_dir to the service account with chown -R.",
        )
    })?;
    let outcome = restore_into(
        &temporary,
        set_dir,
        &manifest,
        &stored,
        deletions,
        identity.as_deref(),
        decryptor,
        clock,
    );
    let report = match outcome {
        Ok(report) => report,
        Err(error) => {
            let _ = std::fs::remove_dir_all(&temporary);
            return Err(error);
        }
    };

    // The target is only replaced after every verification and SQL update
    // passed. An existing empty target directory is removed first.
    if target.exists() {
        std::fs::remove_dir(&target).map_err(|_| {
            // It holds every message in the clear.
            let _ = std::fs::remove_dir_all(&temporary);
            BackupError::failed(
                "The folder data_dir could not be replaced, so nothing was restored. It may be a mount point, or something was put into it meanwhile. Name an empty folder that is not a mount point.",
            )
        })?;
    }
    std::fs::rename(&temporary, &target).map_err(|_| {
        let _ = std::fs::remove_dir_all(&temporary);
        BackupError::restore_failed()
    })?;
    sync_dir(parent).map_err(|_| BackupError::restore_failed())?;

    Ok(RestoreReport {
        restored_to: target,
        recovery_ms: started.elapsed().as_millis() as u64,
        ..report
    })
}

#[allow(clippy::too_many_arguments)]
fn restore_into(
    temporary: &Path,
    set_dir: &Path,
    manifest: &Manifest,
    stored: &[String],
    deletions_source: Option<DeletionSource<'_>>,
    identity: Option<&str>,
    decryptor: &dyn Decryptor,
    clock: &dyn Clock,
) -> Result<RestoreReport, BackupError> {
    let encrypted = manifest.encryption != ENCRYPTION_NONE;
    server_fs::prepare_state_dir(&temporary.join(SET_FILES_DIR))
        .map_err(|_| BackupError::restore_failed())?;
    let mut plaintext: Vec<(String, String)> = Vec::with_capacity(stored.len());
    for relative in stored {
        let plain_relative = if encrypted {
            relative.strip_suffix(CIPHERTEXT_SUFFIX).ok_or_else(|| {
                BackupError::set_corrupt("The encrypted set has an unexpected file.")
            })?
        } else {
            relative.as_str()
        };
        let destination = temporary.join(plain_relative);
        if let Some(parent) = destination.parent() {
            server_fs::prepare_state_dir(parent).map_err(|_| BackupError::restore_failed())?;
        }
        if encrypted {
            let identity = identity.ok_or_else(BackupError::decryption_required)?;
            decryptor.decrypt(&set_dir.join(relative), &destination, identity)?;
        } else {
            copy_file(&set_dir.join(relative), &destination)
                .map_err(|_| BackupError::restore_failed())?;
        }
        secure_file(&destination).map_err(|_| BackupError::restore_failed())?;
        let digest = sha256_file(&destination).map_err(|_| BackupError::restore_failed())?;
        plaintext.push((plain_relative.to_owned(), digest));
    }

    // Verify every plaintext digest against the manifest before the database is
    // opened or the tree is renamed into place.
    let mut digests: std::collections::HashMap<&str, &str> = std::collections::HashMap::new();
    for (relative, digest) in &plaintext {
        digests.insert(relative.as_str(), digest.as_str());
    }
    expect_digest(&digests, SET_DATABASE_FILE, &manifest.sqlite_sha256)?;
    expect_digest(&digests, REVOCATIONS_FILE, &manifest.revocations_sha256)?;
    expect_digest(&digests, AUDIT_FILE, &manifest.audit_sha256)?;
    expect_digest(&digests, DELETIONS_FILE, &manifest.deletions_sha256)?;
    for blob in &manifest.blobs {
        let relative = blob_relative_path(&blob.channel_id, &blob.blob_id);
        expect_digest(&digests, &relative, &blob.sha256)?;
        let size = std::fs::metadata(temporary.join(&relative))
            .map_err(|_| BackupError::set_corrupt("A blob in the backup set is missing."))?
            .len();
        if size != blob.size_bytes.max(0) as u64 {
            return Err(BackupError::set_corrupt(
                "A blob in the backup set does not match its recorded size.",
            ));
        }
    }

    let revocations = read_revocations(&temporary.join(REVOCATIONS_FILE))?;
    read_audit(&temporary.join(AUDIT_FILE))?;
    // The set's own log is complete only up to the moment of the backup, so it
    // is never proof of the live deletion history: a restore of a pre-purge set
    // would otherwise resurrect purged content (S7-R2 decision 19). The operator
    // supplies the separately replicated log, or types the explicit override.
    let mut deletions = read_deletions(&temporary.join(DELETIONS_FILE))?;
    let deletions_independent = match deletions_source {
        Some(DeletionSource::Independent(path)) => {
            let independent = read_independent_deletions(path)?;
            merge_deletions(&mut deletions, independent)?;
            true
        }
        Some(DeletionSource::AcceptedUnverified) => {
            // The override only covers a set whose own log is authoritative for
            // the snapshot. A set that predates the tombstone export has no log
            // at all, so an explicit acknowledgement cannot verify it.
            if !manifest.deletions_available {
                return Err(BackupError::deletions_unavailable());
            }
            false
        }
        None => return Err(BackupError::deletions_unavailable()),
    };
    for record in &deletions {
        record.validate()?;
    }

    let database = temporary.join(SET_DATABASE_FILE);
    let mut connection = Connection::open(&database)
        .map_err(|_| BackupError::set_corrupt("The backed-up database could not be opened."))?;
    connection
        .busy_timeout(db::BUSY_TIMEOUT)
        .map_err(|_| BackupError::set_corrupt("The backed-up database could not be read."))?;
    connection
        .pragma_update(None, "foreign_keys", "ON")
        .map_err(|_| BackupError::set_corrupt("The backed-up database could not be read."))?;

    let integrity: String = connection
        .query_row("PRAGMA integrity_check", [], |row| row.get(0))
        .map_err(|_| {
            BackupError::set_corrupt("The backed-up database failed an integrity check.")
        })?;
    if integrity != "ok" {
        return Err(BackupError::set_corrupt(
            "The backed-up database failed an integrity check.",
        ));
    }
    let application_id: i64 = connection
        .query_row("PRAGMA application_id", [], |row| row.get(0))
        .map_err(|_| BackupError::set_corrupt("The backed-up database could not be read."))?;
    if application_id != migrate::APPLICATION_ID {
        return Err(BackupError::set_corrupt(
            "The backed-up database does not carry the Postquay server application identifier.",
        ));
    }
    let user_version: i64 = connection
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .map_err(|_| BackupError::set_corrupt("The backed-up database could not be read."))?;
    if user_version != manifest.schema_version {
        return Err(BackupError::set_corrupt(
            "The backed-up database schema does not match the manifest.",
        ));
    }
    if user_version > migrate::SCHEMA_VERSION {
        return Err(BackupError::schema_newer());
    }

    verify_snapshot(&connection, manifest)?;

    let now_text = rfc3339_utc(clock.now());
    let transaction = connection
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|_| BackupError::restore_failed())?;
    let mut applied = 0usize;
    for revocation in &revocations {
        match revocation {
            Revocation::Membership {
                org_id,
                account_id,
                state,
            } => {
                if table_exists(&transaction, "org_memberships") {
                    transaction
                        .execute(
                            "UPDATE org_memberships SET state = ?3, updated_at = ?4
                             WHERE org_id = ?1 AND account_id = ?2",
                            params![org_id, account_id, state, now_text],
                        )
                        .map_err(|_| BackupError::restore_failed())?;
                    applied += 1;
                }
            }
            Revocation::DeviceGrant { org_id, device_id } => {
                if table_exists(&transaction, "device_org_grants") {
                    transaction
                        .execute(
                            "UPDATE device_org_grants SET state = 'revoked', revoked_at = ?3
                             WHERE org_id = ?1 AND device_id = ?2 AND state = 'active'",
                            params![org_id, device_id, now_text],
                        )
                        .map_err(|_| BackupError::restore_failed())?;
                    applied += 1;
                }
            }
        }
    }
    // Browsers, links and approvals may have ended or been spent after the
    // backup was taken, so none of them comes back. People sign in again.
    if table_exists(&transaction, "web_sessions") {
        transaction
            .execute_batch(
                "DELETE FROM web_sessions;
                 DELETE FROM web_links;
                 DELETE FROM passkey_challenges;
                 DELETE FROM approvals;",
            )
            .map_err(|_| BackupError::restore_failed())?;
        transaction
            .execute(
                "UPDATE invites SET revoked_at = ?1 WHERE revoked_at IS NULL",
                params![now_text],
            )
            .map_err(|_| BackupError::restore_failed())?;
    }
    // The same goes for channel invitations and the tickets that archive, purge,
    // trim or hand over: any of them may have been used since the backup. A
    // second approval counts only with its ticket, so the record of it can stay.
    if table_exists(&transaction, "invitations") {
        transaction
            .execute(
                "UPDATE invitations SET state = 'revoked' WHERE state = 'pending'",
                [],
            )
            .map_err(|_| BackupError::restore_failed())?;
    }
    for (table, change) in [
        (
            "lifecycle_tickets",
            "consumed_at = ?1 WHERE consumed_at IS NULL",
        ),
        (
            "retention_previews",
            "consumed_at = ?1 WHERE consumed_at IS NULL",
        ),
        (
            "transition_previews",
            "consumed_at = ?1 WHERE consumed_at IS NULL",
        ),
    ] {
        if table_exists(&transaction, table) {
            transaction
                .execute(&format!("UPDATE {table} SET {change}"), params![now_text])
                .map_err(|_| BackupError::restore_failed())?;
        }
    }
    // The server that this copy replaces may have announced deletions the copy
    // does not know. A computer that saw them would skip new ones under the same
    // numbers, so numbering goes on from the time: a channel never announces one
    // deletion each second. A trim under way continues from there.
    if table_exists(&transaction, "channel_retention") {
        let now_seconds = clock
            .now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .map_or(0, |since| since.as_secs() as i64);
        transaction
            .execute(
                "UPDATE channel_retention SET revision = MAX(revision + 1, ?1), updated_at = ?2",
                params![now_seconds, now_text],
            )
            .map_err(|_| BackupError::restore_failed())?;
        // Since the backup a policy may have been ended and a trim cancelled.
        // Nothing is deleted before an administrator says so again.
        if table_exists(&transaction, "retention_policies") {
            transaction
                .execute(
                    "UPDATE retention_policies
                     SET pause_reason = 'restored', last_outcome = 'paused', updated_at = ?1
                     WHERE enabled = 1 AND revoked_at IS NULL",
                    params![now_text],
                )
                .map_err(|_| BackupError::restore_failed())?;
        }
        if table_exists(&transaction, "trim_items") {
            transaction
                .execute(
                    "UPDATE trim_items SET state = 'skipped', reason = 'restored'
                     WHERE state = 'pending'",
                    [],
                )
                .map_err(|_| BackupError::restore_failed())?;
        }
        if table_exists(&transaction, "trim_jobs") {
            transaction
                .execute(
                    "UPDATE trim_jobs SET retention_revision =
                         (SELECT r.revision FROM channel_retention r
                          WHERE r.channel_id = trim_jobs.channel_id)
                     WHERE phase NOT IN ('completed', 'failed', 'cancelled')
                       AND channel_id IN (SELECT channel_id FROM channel_retention)",
                    [],
                )
                .map_err(|_| BackupError::restore_failed())?;
        }
    }
    if table_exists(&transaction, "agent_sessions") {
        transaction
            .execute(
                "UPDATE agent_sessions SET ended_at = ?1 WHERE ended_at IS NULL",
                params![now_text],
            )
            .map_err(|_| BackupError::restore_failed())?;
        // What those sessions held ends with them. An action that was under way
        // is kept as uncertain, as when a session ends on a running server.
        if table_exists(&transaction, "claim_effects") {
            crate::server::claims::end_claims_of_closed_sessions(
                &transaction,
                "1 = 1",
                &[],
                &now_text,
            )
            .map_err(|_| BackupError::restore_failed())?;
        }
        if table_exists(&transaction, "coordinator_leases") {
            transaction
                .execute(
                    "UPDATE coordinator_leases SET state = 'ended' WHERE state = 'active'",
                    [],
                )
                .map_err(|_| BackupError::restore_failed())?;
        }
    }
    if table_exists(&transaction, "uploads") {
        transaction
            .execute(
                "UPDATE uploads SET state = 'expired' WHERE state IN ('reserved','uploading')",
                [],
            )
            .map_err(|_| BackupError::restore_failed())?;
    }
    transaction
        .commit()
        .map_err(|_| BackupError::restore_failed())?;

    // Record the restored heads before the tree is served. The operator needs
    // them to compare every existing device's cursor after a data gap (F-042).
    let channel_heads = read_channel_heads(&connection)?;

    let integrity: String = connection
        .query_row("PRAGMA integrity_check", [], |row| row.get(0))
        .map_err(|_| BackupError::restore_failed())?;
    if integrity != "ok" {
        return Err(BackupError::restore_failed());
    }
    drop(connection);
    remove_sidecars(&database);

    // Deletion records are applied by the server at startup, before it serves
    // any read or accepts a write. The pending log is written into the restored
    // tree so the server finds it after the rename (S7-R2 decision 19).
    let pending = versioned_log(&deletions).map_err(|_| BackupError::restore_failed())?;
    write_file(
        &temporary.join(PENDING_DELETIONS_FILE),
        pending.as_bytes(),
        false,
    )
    .map_err(|_| BackupError::restore_failed())?;

    if !deletions_independent {
        write_file(&temporary.join(DELETIONS_OVERRIDE_FILE), b"1\n", false)
            .map_err(|_| BackupError::restore_failed())?;
    }

    // An interrupted upload's stage is never restored, and stale leases never
    // survive into the served tree.
    server_fs::prepare_state_dir(&temporary.join(SET_STAGE_DIR))
        .map_err(|_| BackupError::restore_failed())?;
    server_fs::prepare_state_dir(&temporary.join(SET_MAINTENANCE_DIR))
        .map_err(|_| BackupError::restore_failed())?;
    server_fs::prepare_state_dir(&temporary.join(SET_FILES_DIR))
        .map_err(|_| BackupError::restore_failed())?;
    remove_leases(&temporary.join(SET_MAINTENANCE_DIR));

    // The replacement has a distinct identity even when its channel heads
    // are unchanged. Queue retries use it to keep unresolved shares private.
    write_file(
        &temporary.join(RESTORE_EPOCH_FILE),
        uuid::Uuid::new_v4().to_string().as_bytes(),
        false,
    )
    .map_err(|_| BackupError::restore_failed())?;

    sync_tree(temporary).map_err(|_| BackupError::restore_failed())?;

    Ok(RestoreReport {
        restored_to: temporary.to_path_buf(),
        schema_version: manifest.schema_version,
        application_version: manifest.application_version.clone(),
        counts: manifest.counts,
        revocations: applied,
        deletions: deletions.len(),
        deletions_available: manifest.deletions_available || deletions_independent,
        deletions_independent,
        deletions_pending: deletions.len(),
        channel_heads,
        recovery_ms: 0,
    })
}

/// The restored per-channel sequence heads, IDs only and in channel-ID order.
fn read_channel_heads(connection: &Connection) -> Result<Vec<ChannelHead>, BackupError> {
    if !table_exists(connection, "channels") {
        return Ok(Vec::new());
    }
    let mut statement = connection
        .prepare("SELECT channel_id, head_seq FROM channels ORDER BY channel_id")
        .map_err(|_| BackupError::restore_failed())?;
    let rows = statement
        .query_map([], |row| {
            Ok(ChannelHead {
                channel_id: row.get(0)?,
                head_seq: row.get(1)?,
            })
        })
        .map_err(|_| BackupError::restore_failed())?;
    rows.collect::<Result<Vec<_>, _>>()
        .map_err(|_| BackupError::restore_failed())
}

/// Verify the snapshot's counts and blob list against the manifest, so a
/// manifest cannot describe a different database than the one copied.
fn verify_snapshot(connection: &Connection, manifest: &Manifest) -> Result<(), BackupError> {
    let blobs = referenced_blobs(connection)
        .map_err(|_| BackupError::set_corrupt("The backed-up database could not be read."))?;
    let counts = Counts {
        channels: count_table(connection, "channels")?,
        messages: count_table(connection, "messages")?,
        attachments: count_table(connection, "message_attachments")?,
        blobs: blobs.len() as i64,
    };
    if counts != manifest.counts {
        return Err(BackupError::set_corrupt(
            "The backed-up database counts do not match the manifest.",
        ));
    }
    if blobs != manifest.blobs {
        return Err(BackupError::set_corrupt(
            "The backed-up blobs do not match the manifest.",
        ));
    }
    Ok(())
}

fn count_table(connection: &Connection, table: &str) -> Result<i64, BackupError> {
    if !table_exists(connection, table) {
        return Ok(0);
    }
    connection
        .query_row(&format!("SELECT count(*) FROM {table}"), [], |row| {
            row.get(0)
        })
        .map_err(|_| BackupError::set_corrupt("The backed-up database could not be read."))
}

/// Every blob that the database still references, either from a committed
/// message attachment or from a completed upload that has not been published
/// yet. An unreferenced `blobs` row may legitimately have no file once F-030's
/// sweep has reclaimed it; the row is immutable and stays, so a backup must not
/// fail on it (F-030, F-032).
fn referenced_blobs(connection: &Connection) -> rusqlite::Result<Vec<BlobEntry>> {
    if !table_exists(connection, "blobs") {
        return Ok(Vec::new());
    }
    let mut references = Vec::new();
    if table_exists(connection, "message_attachments") {
        references.push(
            "EXISTS (SELECT 1 FROM message_attachments a
                     WHERE a.channel_id = b.channel_id AND a.blob_id = b.blob_id)",
        );
    }
    if table_exists(connection, "uploads") {
        if column_exists(connection, "uploads", "retired_at") {
            references.push(
                "EXISTS (SELECT 1 FROM uploads u
                         WHERE u.channel_id = b.channel_id AND u.blob_id = b.blob_id
                           AND u.retired_at IS NULL)",
            );
        } else {
            references.push(
                "EXISTS (SELECT 1 FROM uploads u
                         WHERE u.channel_id = b.channel_id AND u.blob_id = b.blob_id)",
            );
        }
    }
    if references.is_empty() {
        return Ok(Vec::new());
    }
    let sql = format!(
        "SELECT b.channel_id, b.blob_id, b.size_bytes, b.sha256 FROM blobs b
         WHERE {} ORDER BY b.channel_id, b.blob_id",
        references.join(" OR ")
    );
    let mut statement = connection.prepare(&sql)?;
    let rows = statement.query_map([], |row| {
        Ok(BlobEntry {
            channel_id: row.get(0)?,
            blob_id: row.get(1)?,
            size_bytes: row.get(2)?,
            sha256: row.get(3)?,
        })
    })?;
    rows.collect()
}

fn table_exists(connection: &Connection, table: &str) -> bool {
    connection
        .query_row(
            "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1",
            params![table],
            |_| Ok(()),
        )
        .optional()
        .map(|found| found.is_some())
        .unwrap_or(false)
}

fn column_exists(connection: &Connection, table: &str, column: &str) -> bool {
    connection
        .query_row(
            "SELECT 1 FROM pragma_table_info(?1) WHERE name = ?2",
            params![table, column],
            |_| Ok(()),
        )
        .optional()
        .map(|found| found.is_some())
        .unwrap_or(false)
}

struct Snapshot {
    schema_version: i64,
    counts: Counts,
    blobs: Vec<BlobEntry>,
    revocations: Vec<Revocation>,
    audit: Vec<AuditEntry>,
    deletions: Vec<DeletionRecord>,
    /// True only when the backed-up schema carries `channel_tombstones`, so an
    /// empty log is authoritative (no purge) rather than unknown history.
    deletions_available: bool,
}

/// Read the backed-up copy read-only: integrity, application ID, schema,
/// counts, referenced blobs and the revocation/audit exports.
fn read_snapshot(path: &Path) -> Result<Snapshot, BackupError> {
    let connection = db::open_reader(path).map_err(|_| BackupError::source_corrupt())?;
    let integrity: String = connection
        .query_row("PRAGMA integrity_check", [], |row| row.get(0))
        .map_err(|_| BackupError::source_corrupt())?;
    if integrity != "ok" {
        return Err(BackupError::source_corrupt());
    }
    let application_id: i64 = connection
        .query_row("PRAGMA application_id", [], |row| row.get(0))
        .map_err(|_| BackupError::source_corrupt())?;
    if application_id != migrate::APPLICATION_ID {
        return Err(BackupError::source_corrupt());
    }
    let schema_version: i64 = connection
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .map_err(|_| BackupError::source_corrupt())?;
    if schema_version > migrate::SCHEMA_VERSION {
        return Err(BackupError::schema_newer());
    }
    if schema_version < 1 {
        return Err(BackupError::source_corrupt());
    }

    let blobs = referenced_blobs(&connection).map_err(|_| BackupError::source_corrupt())?;
    let counts = Counts {
        channels: count_table(&connection, "channels")?,
        messages: count_table(&connection, "messages")?,
        attachments: count_table(&connection, "message_attachments")?,
        blobs: blobs.len() as i64,
    };
    for blob in &blobs {
        if uuid::Uuid::parse_str(&blob.channel_id).is_err()
            || uuid::Uuid::parse_str(&blob.blob_id).is_err()
            || !is_sha256(&blob.sha256)
        {
            return Err(BackupError::source_corrupt());
        }
    }

    let mut revocations = Vec::new();
    if table_exists(&connection, "org_memberships") {
        let mut statement = connection
            .prepare(
                "SELECT org_id, account_id, state FROM org_memberships
                 WHERE state IN ('disabled','removed') ORDER BY org_id, account_id",
            )
            .map_err(|_| BackupError::source_corrupt())?;
        let rows = statement
            .query_map([], |row| {
                Ok(Revocation::Membership {
                    org_id: row.get(0)?,
                    account_id: row.get(1)?,
                    state: row.get(2)?,
                })
            })
            .map_err(|_| BackupError::source_corrupt())?;
        revocations.extend(
            rows.collect::<Result<Vec<_>, _>>()
                .map_err(|_| BackupError::source_corrupt())?,
        );
    }
    if table_exists(&connection, "device_org_grants") {
        let mut statement = connection
            .prepare(
                "SELECT org_id, device_id FROM device_org_grants
                 WHERE state = 'revoked' ORDER BY org_id, device_id",
            )
            .map_err(|_| BackupError::source_corrupt())?;
        let rows = statement
            .query_map([], |row| {
                Ok(Revocation::DeviceGrant {
                    org_id: row.get(0)?,
                    device_id: row.get(1)?,
                })
            })
            .map_err(|_| BackupError::source_corrupt())?;
        revocations.extend(
            rows.collect::<Result<Vec<_>, _>>()
                .map_err(|_| BackupError::source_corrupt())?,
        );
    }
    for revocation in &revocations {
        match revocation {
            Revocation::Membership {
                org_id,
                account_id,
                state,
            } => {
                if uuid::Uuid::parse_str(org_id).is_err()
                    || uuid::Uuid::parse_str(account_id).is_err()
                    || !matches!(state.as_str(), "disabled" | "removed")
                {
                    return Err(BackupError::source_corrupt());
                }
            }
            Revocation::DeviceGrant { org_id, device_id } => {
                if uuid::Uuid::parse_str(org_id).is_err()
                    || uuid::Uuid::parse_str(device_id).is_err()
                {
                    return Err(BackupError::source_corrupt());
                }
            }
        }
    }

    let mut audit = Vec::new();
    if table_exists(&connection, "org_audit") {
        let mut statement = connection
            .prepare(
                "SELECT audit_id, org_id, actor_account_id, action, target_account_id,
                        target_device_id, created_at FROM org_audit ORDER BY created_at, audit_id",
            )
            .map_err(|_| BackupError::source_corrupt())?;
        let rows = statement
            .query_map([], |row| {
                Ok(AuditEntry {
                    audit_id: row.get(0)?,
                    org_id: row.get(1)?,
                    actor_account_id: row.get(2)?,
                    action: row.get(3)?,
                    target_account_id: row.get(4)?,
                    target_device_id: row.get(5)?,
                    created_at: row.get(6)?,
                })
            })
            .map_err(|_| BackupError::source_corrupt())?;
        audit = rows
            .collect::<Result<Vec<_>, _>>()
            .map_err(|_| BackupError::source_corrupt())?;
    }

    let deletions_available = table_exists(&connection, "channel_tombstones");
    let deletions = if deletions_available {
        read_tombstones(&connection)?
    } else {
        Vec::new()
    };

    Ok(Snapshot {
        schema_version,
        counts,
        blobs,
        revocations,
        audit,
        deletions,
        deletions_available,
    })
}

fn versioned_log<T: Serialize>(records: &[T]) -> Result<String, BackupError> {
    let mut body = format!("{}\n", json!({"version": LOG_VERSION}));
    for record in records {
        let line = serde_json::to_string(record).map_err(|_| BackupError::write_failed())?;
        body.push_str(&line);
        body.push('\n');
    }
    Ok(body)
}

fn write_log(set_dir: &Path, name: &str, body: &str) -> Result<String, BackupError> {
    let path = set_dir.join(name);
    write_file(&path, body.as_bytes(), false)?;
    sync_dir(set_dir).map_err(|_| BackupError::write_failed())?;
    sha256_file(&path).map_err(|_| BackupError::write_failed())
}

/// Parse one versioned JSONL export. The first line is the version header.
fn read_versioned_lines<T: for<'de> Deserialize<'de>>(
    path: &Path,
) -> Result<(i64, Vec<T>), BackupError> {
    let text = std::fs::read_to_string(path)
        .map_err(|_| BackupError::set_corrupt("A backup record log is missing."))?;
    let mut lines = text.lines().filter(|line| !line.trim().is_empty());
    let header = lines
        .next()
        .ok_or_else(|| BackupError::set_corrupt("A backup record log has no version header."))?;
    let version: i64 = serde_json::from_str::<Value>(header)
        .ok()
        .and_then(|value| value.get("version").and_then(Value::as_i64))
        .ok_or_else(|| BackupError::set_corrupt("A backup record log has no version header."))?;
    if version != LOG_VERSION {
        return Err(BackupError::set_corrupt(
            "A backup record log has an unsupported version.",
        ));
    }
    let mut records = Vec::new();
    for line in lines {
        records.push(
            serde_json::from_str::<T>(line)
                .map_err(|_| BackupError::set_corrupt("A backup record log is malformed."))?,
        );
    }
    Ok((version, records))
}

fn read_revocations(path: &Path) -> Result<Vec<Revocation>, BackupError> {
    let (_, records) = read_versioned_lines::<Revocation>(path)?;
    for revocation in &records {
        match revocation {
            Revocation::Membership {
                org_id,
                account_id,
                state,
            } => {
                if uuid::Uuid::parse_str(org_id).is_err()
                    || uuid::Uuid::parse_str(account_id).is_err()
                    || !matches!(state.as_str(), "disabled" | "removed")
                {
                    return Err(BackupError::set_corrupt(
                        "The revocation log contains an invalid record.",
                    ));
                }
            }
            Revocation::DeviceGrant { org_id, device_id } => {
                if uuid::Uuid::parse_str(org_id).is_err()
                    || uuid::Uuid::parse_str(device_id).is_err()
                {
                    return Err(BackupError::set_corrupt(
                        "The revocation log contains an invalid record.",
                    ));
                }
            }
        }
    }
    Ok(records)
}

fn read_audit(path: &Path) -> Result<Vec<AuditEntry>, BackupError> {
    let (_, records) = read_versioned_lines::<AuditEntry>(path)?;
    Ok(records)
}

/// Merge an independent deletion log over the set's log. A record for the same
/// kind and IDs replaces the set's copy; records only in the independent log
/// are appended. The independent log is the fresher proof after a purge or
/// retirement that landed after the backup snapshot was taken. Two records that
/// disagree about the organisation or thread are refused.
fn merge_deletions(
    records: &mut Vec<DeletionRecord>,
    independent: Vec<DeletionRecord>,
) -> Result<(), BackupError> {
    let owned = |record: &DeletionRecord| {
        let (kind, channel, message) = deletion_identity(record);
        (kind, channel.to_owned(), message.map(str::to_owned))
    };
    let mut places: HashMap<_, _> = records
        .iter()
        .enumerate()
        .map(|(place, record)| (owned(record), place))
        .collect();
    for record in independent {
        match places.entry(owned(&record)) {
            Entry::Occupied(place) => {
                let existing = &mut records[*place.get()];
                if deletion_owner(existing) != deletion_owner(&record) {
                    return Err(BackupError::deletions_invalid());
                }
                *existing = record;
            }
            Entry::Vacant(place) => {
                place.insert(records.len());
                records.push(record);
            }
        }
    }
    Ok(())
}

/// What a deletion record says its channel or message belongs to.
fn deletion_owner(record: &DeletionRecord) -> (&str, Option<&str>) {
    match record {
        DeletionRecord::ChannelPurge { org_id, .. }
        | DeletionRecord::TaskRetired { org_id, .. } => (org_id, None),
        DeletionRecord::MessageRetired {
            org_id, thread_id, ..
        } => (org_id, Some(thread_id)),
    }
}

/// The identity of one deletion record: its kind plus the IDs it names. A
/// purge is keyed by channel; a retirement by channel and message.
fn deletion_identity(record: &DeletionRecord) -> (&'static str, &str, Option<&str>) {
    match record {
        DeletionRecord::ChannelPurge { channel_id, .. } => ("channel_purge", channel_id, None),
        DeletionRecord::TaskRetired {
            channel_id,
            task_id,
            ..
        } => ("task_retired", channel_id, Some(task_id)),
        DeletionRecord::MessageRetired {
            channel_id,
            message_id,
            ..
        } => ("message_retired", channel_id, Some(message_id)),
    }
}

/// Read and validate one versioned deletion log for the startup reconciler.
pub fn load_deletion_records(path: &Path) -> Result<Vec<DeletionRecord>, BackupError> {
    read_deletions(path)
}

fn read_deletions(path: &Path) -> Result<Vec<DeletionRecord>, BackupError> {
    let (_, records) = read_versioned_lines::<DeletionRecord>(path)?;
    for record in &records {
        record.validate()?;
    }
    Ok(records)
}

/// Parse an operator-supplied independent deletion log. Unlike the set's own
/// digest-verified log, a malformed independent log is `deletions_invalid`, not
/// a corrupt backup set.
fn read_independent_deletions(path: &Path) -> Result<Vec<DeletionRecord>, BackupError> {
    let text = std::fs::read_to_string(path).map_err(|_| BackupError::deletions_invalid())?;
    let mut lines = text.lines().filter(|line| !line.trim().is_empty());
    let header = lines.next().ok_or_else(BackupError::deletions_invalid)?;
    let version: i64 = serde_json::from_str::<Value>(header)
        .ok()
        .and_then(|value| value.get("version").and_then(Value::as_i64))
        .ok_or_else(BackupError::deletions_invalid)?;
    if version != LOG_VERSION {
        return Err(BackupError::deletions_invalid());
    }
    let mut records = Vec::new();
    for line in lines {
        let record: DeletionRecord =
            serde_json::from_str(line).map_err(|_| BackupError::deletions_invalid())?;
        record.validate()?;
        records.push(record);
    }
    Ok(records)
}

/// Read every tombstone from a server database read-only, oldest first. Purge
/// tombstones come first, then retirement records when schema 014 carries
/// `message_retirements` (F-047). Both are content-free.
fn read_tombstones(connection: &Connection) -> Result<Vec<DeletionRecord>, BackupError> {
    let mut statement = connection
        .prepare(
            "SELECT channel_id, org_id, generation, archived_at,
                    purge_requested_at, purged_at, outcome, audit_ref
             FROM channel_tombstones ORDER BY purged_at, channel_id",
        )
        .map_err(|_| BackupError::source_corrupt())?;
    let rows = statement
        .query_map([], |row| {
            Ok(DeletionRecord::ChannelPurge {
                channel_id: row.get(0)?,
                org_id: row.get(1)?,
                generation: row.get(2)?,
                archived_at: row.get(3)?,
                purge_requested_at: row.get(4)?,
                purged_at: row.get(5)?,
                outcome: row.get(6)?,
                audit_ref: row.get(7)?,
            })
        })
        .map_err(|_| BackupError::source_corrupt())?;
    let mut records = rows
        .collect::<Result<Vec<_>, _>>()
        .map_err(|_| BackupError::source_corrupt())?;
    if table_exists(connection, "message_retirements") {
        let mut statement = connection
            .prepare(
                "SELECT channel_id, org_id, message_id, thread_id, job_id,
                        retention_revision, retired_at
                 FROM message_retirements
                 ORDER BY retired_at, channel_id, message_id",
            )
            .map_err(|_| BackupError::source_corrupt())?;
        let rows = statement
            .query_map([], |row| {
                Ok(DeletionRecord::MessageRetired {
                    channel_id: row.get(0)?,
                    org_id: row.get(1)?,
                    message_id: row.get(2)?,
                    thread_id: row.get(3)?,
                    job_id: row.get(4)?,
                    retention_revision: row.get(5)?,
                    retired_at: row.get(6)?,
                })
            })
            .map_err(|_| BackupError::source_corrupt())?;
        records.extend(
            rows.collect::<Result<Vec<_>, _>>()
                .map_err(|_| BackupError::source_corrupt())?,
        );
    }
    if table_exists(connection, "shared_task_retirements") {
        let mut statement = connection
            .prepare(
                "SELECT channel_id, org_id, task_id, visibility_seq, retired_at
             FROM shared_task_retirements ORDER BY retired_at, channel_id, task_id",
            )
            .map_err(|_| BackupError::source_corrupt())?;
        let rows = statement
            .query_map([], |row| {
                Ok(DeletionRecord::TaskRetired {
                    channel_id: row.get(0)?,
                    org_id: row.get(1)?,
                    task_id: row.get(2)?,
                    visibility_seq: row.get(3)?,
                    retired_at: row.get(4)?,
                })
            })
            .map_err(|_| BackupError::source_corrupt())?;
        records.extend(
            rows.collect::<Result<Vec<_>, _>>()
                .map_err(|_| BackupError::source_corrupt())?,
        );
    }
    for record in &records {
        record
            .validate()
            .map_err(|_| BackupError::source_corrupt())?;
    }
    Ok(records)
}

/// One exported tombstone log for `postquay backup deletions` (S7-R10).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeletionsReport {
    pub out: PathBuf,
    pub deletions: usize,
}

impl DeletionsReport {
    pub fn to_json(&self) -> Value {
        json!({
            "out": self.out.display().to_string(),
            "deletions": self.deletions,
        })
    }
}

/// Export the live server's tombstone log to one operator-chosen file, mode
/// 0600. The runbook says to copy it off-host after every purge (S7-R10). It
/// reads through a read-only connection and never touches the writer.
pub fn run_deletions(config_path: &Path, out: &Path) -> Result<DeletionsReport, BackupError> {
    restrict_umask();
    let config = config::load(config_path).map_err(config_error)?;
    let database = config.data_dir.join(server_fs::DATABASE_FILE);
    match server_fs::inspect_database(&database) {
        Ok(server_fs::DatabaseInspection::Present { .. }) => {}
        Ok(_) => return Err(BackupError::source_unavailable()),
        Err(_) => return Err(BackupError::source_unavailable()),
    }
    let parent = out
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let name = out.file_name().ok_or_else(BackupError::write_failed)?;
    std::fs::create_dir_all(parent).map_err(|_| BackupError::write_failed())?;
    let mut lock_name = name.to_owned();
    lock_name.push(".postquay-lock");
    let lock = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(parent.join(lock_name))
        .map_err(|_| BackupError::write_failed())?;
    match lock.try_lock() {
        Ok(()) => {}
        Err(std::fs::TryLockError::WouldBlock) => return Err(BackupError::in_progress()),
        Err(std::fs::TryLockError::Error(_)) => return Err(BackupError::write_failed()),
    }
    let connection = db::open_reader(&database).map_err(|_| BackupError::source_unavailable())?;
    if !table_exists(&connection, "channel_tombstones") {
        return Err(BackupError::deletions_unavailable());
    }
    // One snapshot for both kinds of record: a purge finishing between two
    // reads would otherwise leave the channel out of both.
    let snapshot = connection
        .unchecked_transaction()
        .map_err(|_| BackupError::source_unavailable())?;
    let deletions = read_tombstones(&snapshot)?;
    drop(snapshot);
    let text = versioned_log(&deletions)?;
    let temporary = parent.join(format!(".deletions-{}.tmp", uuid::Uuid::new_v4()));
    let mut file = open_owner_only(&temporary).map_err(|_| BackupError::write_failed())?;
    let publish = (|| {
        file.write_all(text.as_bytes())
            .map_err(|_| BackupError::write_failed())?;
        file.sync_all().map_err(|_| BackupError::write_failed())?;
        drop(file);
        std::fs::rename(&temporary, out).map_err(|_| BackupError::write_failed())?;
        sync_dir(parent).map_err(|_| BackupError::write_failed())
    })();
    if publish.is_err() {
        let _ = std::fs::remove_file(&temporary);
    }
    publish?;
    Ok(DeletionsReport {
        out: out.to_path_buf(),
        deletions: deletions.len(),
    })
}

fn read_manifest(set_dir: &Path) -> Result<Manifest, BackupError> {
    match std::fs::symlink_metadata(set_dir) {
        Ok(metadata) => {
            if server_fs::is_symlink_or_reparse(&metadata) || !metadata.is_dir() {
                return Err(BackupError::set_incomplete());
            }
        }
        Err(_) => return Err(BackupError::set_incomplete()),
    }
    let text = std::fs::read_to_string(set_dir.join(MANIFEST_FILE))
        .map_err(|_| BackupError::set_incomplete())?;
    let manifest: Manifest = serde_json::from_str(&text)
        .map_err(|_| BackupError::set_corrupt("The backup manifest is not valid JSON."))?;
    if manifest.format_version != FORMAT_VERSION {
        return Err(BackupError::set_corrupt(
            "The backup set has an unsupported format version.",
        ));
    }
    if !manifest.complete {
        return Err(BackupError::set_incomplete());
    }
    if manifest.schema_version < 1 {
        return Err(BackupError::set_corrupt(
            "The backup manifest has an invalid schema version.",
        ));
    }
    if manifest.schema_version > migrate::SCHEMA_VERSION {
        return Err(BackupError::schema_newer());
    }
    let Some(application) = version_parts(&manifest.application_version) else {
        return Err(BackupError::set_corrupt(
            "The backup manifest has an invalid application version.",
        ));
    };
    if let Some(current) = version_parts(env!("CARGO_PKG_VERSION"))
        && application > current
    {
        return Err(BackupError::application_newer());
    }
    for digest in [
        &manifest.sqlite_sha256,
        &manifest.revocations_sha256,
        &manifest.audit_sha256,
        &manifest.deletions_sha256,
    ] {
        if !is_sha256(digest) {
            return Err(BackupError::set_corrupt(
                "The backup manifest has an invalid digest.",
            ));
        }
    }
    if manifest.encryption != ENCRYPTION_NONE
        && (manifest.encryption.is_empty() || manifest.encryption.chars().any(char::is_control))
    {
        return Err(BackupError::set_corrupt(
            "The backup manifest has an invalid encryption label.",
        ));
    }
    Ok(manifest)
}

/// The files a set must carry, with the `.age` suffix when encrypted.
fn stored_files(manifest: &Manifest) -> Result<Vec<String>, BackupError> {
    let mut files = vec![
        SET_DATABASE_FILE.to_owned(),
        REVOCATIONS_FILE.to_owned(),
        AUDIT_FILE.to_owned(),
        DELETIONS_FILE.to_owned(),
    ];
    for blob in &manifest.blobs {
        if uuid::Uuid::parse_str(&blob.channel_id).is_err()
            || uuid::Uuid::parse_str(&blob.blob_id).is_err()
            || blob.size_bytes < 0
            || !is_sha256(&blob.sha256)
        {
            return Err(BackupError::set_corrupt(
                "The backup manifest lists an invalid blob.",
            ));
        }
        files.push(blob_relative_path(&blob.channel_id, &blob.blob_id));
    }
    if manifest.encryption != ENCRYPTION_NONE {
        files = files
            .into_iter()
            .map(|file| format!("{file}{CIPHERTEXT_SUFFIX}"))
            .collect();
    }
    Ok(files)
}

/// Verify `checksums.sha256` covers exactly the stored files, with matching
/// digests, before anything is copied or decrypted.
fn verify_checksums(set_dir: &Path, stored: &[String]) -> Result<(), BackupError> {
    let text = std::fs::read_to_string(set_dir.join(CHECKSUMS_FILE))
        .map_err(|_| BackupError::set_incomplete())?;
    let mut listed: std::collections::HashMap<String, String> = std::collections::HashMap::new();
    for line in text.lines().filter(|line| !line.trim().is_empty()) {
        let Some((digest, path)) = line.split_once("  ") else {
            return Err(BackupError::set_corrupt(
                "The backup checksum list is malformed.",
            ));
        };
        if !is_sha256(digest) || path.is_empty() || path.starts_with('/') || path.contains("..") {
            return Err(BackupError::set_corrupt(
                "The backup checksum list is malformed.",
            ));
        }
        if listed.insert(path.to_owned(), digest.to_owned()).is_some() {
            return Err(BackupError::set_corrupt(
                "The backup checksum list repeats a file.",
            ));
        }
    }
    if listed.len() != stored.len() {
        return Err(BackupError::set_corrupt(
            "The backup checksum list does not cover the manifest files.",
        ));
    }
    for relative in stored {
        let Some(expected) = listed.get(relative) else {
            return Err(BackupError::set_corrupt(
                "The backup checksum list does not cover the manifest files.",
            ));
        };
        let actual = sha256_file(&set_dir.join(relative)).map_err(|_| {
            BackupError::set_corrupt("A file in the backup set is missing or unreadable.")
        })?;
        if &actual != expected {
            return Err(BackupError::set_corrupt(
                "A file in the backup set does not match its checksum.",
            ));
        }
    }
    Ok(())
}

fn expect_digest(
    digests: &std::collections::HashMap<&str, &str>,
    relative: &str,
    expected: &str,
) -> Result<(), BackupError> {
    match digests.get(relative) {
        Some(actual) if *actual == expected => Ok(()),
        Some(_) => Err(BackupError::set_corrupt(
            "A restored file does not match its manifest digest.",
        )),
        None => Err(BackupError::set_corrupt(
            "A file listed by the manifest is missing from the set.",
        )),
    }
}

fn checksums_text(stored: &[(String, String)]) -> String {
    let mut body = String::new();
    for (relative, digest) in stored {
        body.push_str(digest);
        body.push_str("  ");
        body.push_str(relative);
        body.push('\n');
    }
    body
}

fn blob_relative_path(channel_id: &str, blob_id: &str) -> String {
    format!("{SET_FILES_DIR}/{channel_id}/{blob_id}")
}

fn validate_recipient(recipient: &str) -> Result<String, BackupError> {
    let trimmed = recipient.trim();
    if trimmed.is_empty() || trimmed.len() > MAX_RECIPIENT || trimmed.chars().any(char::is_control)
    {
        return Err(BackupError::invalid_arguments());
    }
    Ok(trimmed.to_owned())
}

fn validate_identity(identity: &str) -> Result<String, BackupError> {
    if identity.trim().is_empty()
        || identity.len() > MAX_IDENTITY
        || identity.chars().any(char::is_control)
    {
        return Err(BackupError::invalid_arguments());
    }
    Ok(identity.to_owned())
}

fn config_error(error: config::ConfigError) -> BackupError {
    let code: &'static str = match error.code() {
        "config_unreadable" => "config_unreadable",
        _ => "invalid_config",
    };
    let description: &'static str = match error.code() {
        "config_unreadable" => "The server configuration file could not be read.",
        _ => "The server configuration is invalid.",
    };
    BackupError::new(code, false, description)
}

fn prepare_output_dir(output_dir: &Path) -> Result<(), BackupError> {
    std::fs::create_dir_all(output_dir).map_err(|_| BackupError::write_failed())?;
    let metadata =
        std::fs::symlink_metadata(output_dir).map_err(|_| BackupError::write_failed())?;
    if server_fs::is_symlink_or_reparse(&metadata) || !metadata.is_dir() {
        return Err(BackupError::failed(
            "The backup output path must be a directory that is not a symlink.",
        ));
    }
    Ok(())
}

/// The restore target must be absent or an empty directory.
fn prepare_restore_target(target: &Path) -> Result<(), BackupError> {
    match std::fs::symlink_metadata(target) {
        Ok(metadata) => {
            if server_fs::is_symlink_or_reparse(&metadata) || !metadata.is_dir() {
                return Err(BackupError::target_not_empty());
            }
            let mut entries =
                std::fs::read_dir(target).map_err(|_| BackupError::target_not_empty())?;
            if entries.next().is_some() {
                return Err(BackupError::target_not_empty());
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(_) => return Err(BackupError::target_not_empty()),
    }
    Ok(())
}

/// Remove old staging directories while the target's restore lock is held.
fn remove_leftover_restores(parent: &Path, target: &Path) -> Result<(), BackupError> {
    let Some(name) = target.file_name().and_then(|name| name.to_str()) else {
        return Ok(());
    };
    let prefix = format!(".{name}.restore-");
    let Ok(entries) = std::fs::read_dir(parent) else {
        return Ok(());
    };
    let now = SystemTime::now();
    for entry in entries.flatten() {
        let Some(candidate) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        if !candidate.starts_with(&prefix) {
            continue;
        }
        let Ok(metadata) = std::fs::symlink_metadata(entry.path()) else {
            continue;
        };
        if !metadata.is_dir() {
            continue;
        }
        let age = metadata
            .modified()
            .ok()
            .and_then(|modified| now.duration_since(modified).ok())
            .unwrap_or_default();
        if age >= Duration::from_secs(RESTORE_LEFTOVER_SECONDS) {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
    Ok(())
}

fn remove_leases(maintenance: &Path) {
    let Ok(entries) = std::fs::read_dir(maintenance) else {
        return;
    };
    for entry in entries.flatten() {
        if lease_id(&entry.file_name()).is_some() {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

fn version_parts(text: &str) -> Option<(u64, u64, u64)> {
    let core = text.split(['-', '+']).next()?;
    let mut parts = core.split('.');
    let major = parts.next()?.parse().ok()?;
    let minor = parts.next().unwrap_or("0").parse().ok()?;
    let patch = parts.next().unwrap_or("0").parse().ok()?;
    Some((major, minor, patch))
}

fn is_sha256(text: &str) -> bool {
    text.len() == 64
        && text
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
}

fn utc_compact(seconds: i64) -> String {
    let days = seconds.div_euclid(86_400);
    let remainder = seconds.rem_euclid(86_400);
    let (year, month, day) = civil_from_days(days);
    format!(
        "{year:04}{month:02}{day:02}T{:02}{:02}{:02}Z",
        remainder / 3_600,
        (remainder % 3_600) / 60,
        remainder % 60
    )
}

fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let day_of_era = z - era * 146_097;
    let year_of_era =
        (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let year = year_of_era + era * 400;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_pivot = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_pivot + 2) / 5 + 1;
    let month = if month_pivot < 10 {
        month_pivot + 3
    } else {
        month_pivot - 9
    };
    (
        if month <= 2 { year + 1 } else { year },
        month as u32,
        day as u32,
    )
}

fn sha256_file(path: &Path) -> std::io::Result<String> {
    let mut file = File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buffer = vec![0u8; HASH_BUFFER];
    loop {
        let read = file.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    Ok(hex(&hasher.finalize()))
}

fn hex(bytes: &[u8]) -> String {
    let mut text = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        text.push_str(&format!("{byte:02x}"));
    }
    text
}

/// Copy one file owner-only and return its size and SHA-256.
/// Tell damaged data from a destination that cannot take the copy.
fn copy_error(error: &rusqlite::Error) -> BackupError {
    use rusqlite::ErrorCode;
    match error.sqlite_error_code() {
        Some(ErrorCode::DiskFull) => BackupError::insufficient_storage(),
        Some(ErrorCode::DatabaseCorrupt | ErrorCode::NotADatabase) => BackupError::source_corrupt(),
        _ => BackupError::write_failed(),
    }
}

fn write_error(error: &std::io::Error) -> BackupError {
    match error.kind() {
        std::io::ErrorKind::StorageFull | std::io::ErrorKind::QuotaExceeded => {
            BackupError::insufficient_storage()
        }
        _ => BackupError::write_failed(),
    }
}

/// Copy one stored file. Not being able to read it means that it is damaged.
fn copy_file(from: &Path, to: &Path) -> Result<(u64, String), BackupError> {
    let mut source = File::open(from).map_err(|_| BackupError::source_corrupt())?;
    let mut destination = open_owner_only(to).map_err(|error| write_error(&error))?;
    let mut hasher = Sha256::new();
    let mut buffer = vec![0u8; HASH_BUFFER];
    let mut size = 0u64;
    loop {
        let read = source
            .read(&mut buffer)
            .map_err(|_| BackupError::source_corrupt())?;
        if read == 0 {
            break;
        }
        destination
            .write_all(&buffer[..read])
            .map_err(|error| write_error(&error))?;
        hasher.update(&buffer[..read]);
        size += read as u64;
    }
    destination
        .sync_all()
        .map_err(|error| write_error(&error))?;
    Ok((size, hex(&hasher.finalize())))
}

/// Write one file owner-only. `replace` truncates an existing file, otherwise
/// the write fails if the file already exists.
fn write_file(path: &Path, body: &[u8], replace: bool) -> Result<(), BackupError> {
    let mut options = OpenOptions::new();
    options.write(true);
    if replace {
        options.create(true).truncate(true);
    } else {
        options.create_new(true);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(server_fs::DATABASE_MODE);
    }
    let mut file = options
        .open(path)
        .map_err(|_| BackupError::write_failed())?;
    file.write_all(body)
        .map_err(|_| BackupError::write_failed())?;
    file.sync_all().map_err(|_| BackupError::write_failed())?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(std::fs::Permissions::from_mode(server_fs::DATABASE_MODE))
            .map_err(|_| BackupError::write_failed())?;
    }
    Ok(())
}

fn open_owner_only(path: &Path) -> std::io::Result<File> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(server_fs::DATABASE_MODE);
    }
    options.open(path)
}

fn secure_file(path: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(
            path,
            std::fs::Permissions::from_mode(server_fs::DATABASE_MODE),
        )?;
    }
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

/// Write a file through a temporary sibling and rename, so a reader never sees
/// a partial manifest or checksum list.
fn write_atomic(path: &Path, body: &[u8]) -> Result<(), BackupError> {
    let directory = path.parent().ok_or_else(BackupError::write_failed)?;
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(BackupError::write_failed)?;
    let temporary = directory.join(format!("{name}.tmp"));
    write_file(&temporary, body, true)?;
    std::fs::rename(&temporary, path).map_err(|_| BackupError::write_failed())?;
    sync_dir(directory).map_err(|_| BackupError::write_failed())?;
    Ok(())
}

fn remove_sidecars(database: &Path) {
    for suffix in ["-wal", "-shm", "-journal"] {
        let mut name = database.as_os_str().to_owned();
        name.push(suffix);
        let _ = std::fs::remove_file(PathBuf::from(name));
    }
}

/// Restrict files created by this process, including the SQLite copy.
#[cfg(unix)]
fn restrict_umask() {
    unsafe {
        libc::umask(0o077);
    }
}

#[cfg(not(unix))]
fn restrict_umask() {}

#[cfg(unix)]
pub(crate) fn sync_dir(path: &Path) -> std::io::Result<()> {
    // The parent of a bare name is empty.
    let path = if path.as_os_str().is_empty() {
        Path::new(".")
    } else {
        path
    };
    File::open(path)?.sync_all()
}

#[cfg(not(unix))]
pub(crate) fn sync_dir(_path: &Path) -> std::io::Result<()> {
    Ok(())
}

fn sync_tree(root: &Path) -> std::io::Result<()> {
    for entry in std::fs::read_dir(root)? {
        let entry = entry?;
        let path = entry.path();
        if entry.file_type()?.is_dir() {
            sync_tree(&path)?;
            sync_dir(&path)?;
        } else {
            File::open(&path)?.sync_all()?;
        }
    }
    sync_dir(root)
}

/// Run `backup create` from the CLI with the production external tool.
pub fn run_create(
    config: &str,
    output: &str,
    encrypt_to: Option<&str>,
) -> Result<CreateReport, BackupError> {
    create(
        Path::new(config),
        Path::new(output),
        encrypt_to,
        &AgeTool::new(),
        &crate::server::SystemClock,
    )
}

/// Run `backup restore` from the CLI with the production external tool. Either
/// `--deletions PATH` or the explicit `--no-independent-deletions` is required;
/// supplying both is contradictory (F-042).
pub fn run_restore(
    config: &str,
    set: &str,
    decrypt_with: Option<&str>,
    deletions: Option<&str>,
    no_independent_deletions: bool,
) -> Result<RestoreReport, BackupError> {
    let source = match (deletions, no_independent_deletions) {
        (Some(_), true) => return Err(BackupError::conflicting_deletion_arguments()),
        (Some(path), false) => Some(DeletionSource::Independent(Path::new(path))),
        (None, true) => Some(DeletionSource::AcceptedUnverified),
        (None, false) => None,
    };
    restore(
        Path::new(config),
        Path::new(set),
        decrypt_with,
        source,
        &AgeTool::new(),
        &crate::server::SystemClock,
    )
}

/// Run `backup deletions` from the CLI. It exports the live server's tombstone
/// log to one operator-chosen file, mode 0600 (S7-R10).
pub fn run_deletions_command(config: &str, out: &str) -> Result<DeletionsReport, BackupError> {
    run_deletions(Path::new(config), Path::new(out))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::test_support::FixedClock;
    use std::sync::atomic::{AtomicI64, AtomicUsize, Ordering};

    const NOW: i64 = 1_767_225_600; // 2026-01-01T00:00:00Z
    const ORG: &str = "11111111-1111-4111-8111-111111111111";

    struct TestClock {
        seconds: AtomicI64,
        calls: AtomicUsize,
    }

    impl TestClock {
        fn at(seconds: i64) -> Self {
            Self {
                seconds: AtomicI64::new(seconds),
                calls: AtomicUsize::new(0),
            }
        }

        fn set(&self, seconds: i64) {
            self.seconds.store(seconds, Ordering::SeqCst);
        }
    }

    impl Clock for TestClock {
        fn now(&self) -> SystemTime {
            self.calls.fetch_add(1, Ordering::SeqCst);
            SystemTime::UNIX_EPOCH
                + Duration::from_secs(self.seconds.load(Ordering::SeqCst).max(0) as u64)
        }
    }

    struct Fixture {
        root: tempfile::TempDir,
        data_dir: PathBuf,
        config: PathBuf,
        org_id: String,
        channel_id: String,
        account_id: String,
        device_id: String,
        upload_id: String,
        blob_id: String,
        orphan_blob_id: String,
        blob_bytes: Vec<u8>,
        blob_sha: String,
    }

    fn fixture() -> Fixture {
        let root = tempfile::tempdir().unwrap();
        let data_dir = root.path().join("server-data");
        server_fs::prepare_state_dir(&data_dir).unwrap();
        let config = root.path().join("server.toml");
        std::fs::write(&config, config_text(&data_dir)).unwrap();

        let database = data_dir.join(server_fs::DATABASE_FILE);
        let mut connection = Connection::open(&database).unwrap();
        migrate::run(&mut connection).unwrap();

        let org_id = ORG.to_owned();
        let channel_id = uuid::Uuid::new_v4().to_string();
        let account_id = uuid::Uuid::new_v4().to_string();
        let device_id = uuid::Uuid::new_v4().to_string();
        let agent_id = uuid::Uuid::new_v4().to_string();
        let session_id = uuid::Uuid::new_v4().to_string();
        let upload_id = uuid::Uuid::new_v4().to_string();
        let blob_id = uuid::Uuid::new_v4().to_string();
        let orphan_blob_id = uuid::Uuid::new_v4().to_string();
        let message_id = uuid::Uuid::new_v4().to_string();
        let blob_bytes: Vec<u8> = (0..4096u32).map(|index| (index % 251) as u8).collect();
        let blob_sha = {
            let mut hasher = Sha256::new();
            hasher.update(&blob_bytes);
            hex(&hasher.finalize())
        };

        let created = rfc3339_utc(SystemTime::UNIX_EPOCH + Duration::from_secs(NOW as u64));
        connection
            .execute(
                "INSERT INTO organisations (org_id, name, created_at) VALUES (?1, 'Synthetic', ?2)",
                params![org_id, created],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO accounts (account_id, issuer, subject, username, created_at, updated_at)
                 VALUES (?1, 'https://id.example.test', 'subject-a', 'alex', ?2, ?2)",
                params![account_id, created],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO devices (device_id, account_id, hostname_label, platform, created_at,
                    updated_at, last_seen_at) VALUES (?1, ?2, 'host-a', 'linux', ?3, ?3, ?3)",
                params![device_id, account_id, created],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO channels (channel_id, org_id, created_at) VALUES (?1, ?2, ?3)",
                params![channel_id, org_id, created],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO channel_agents (agent_id, channel_id, account_id, state, created_at)
                 VALUES (?1, ?2, ?3, 'active', ?4)",
                params![agent_id, channel_id, account_id, created],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO channel_agent_names (channel_id, name, agent_id) VALUES (?1, 'infra', ?2)",
                params![channel_id, agent_id],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO org_memberships (org_id, account_id, role, kind, state, created_at, updated_at)
                 VALUES (?1, ?2, 'member', 'human', 'disabled', ?3, ?3)",
                params![org_id, account_id, created],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO device_org_grants (grant_id, device_id, org_id, account_id, state,
                    created_at, revoked_at) VALUES (?1, ?2, ?3, ?4, 'revoked', ?5, ?5)",
                params![
                    uuid::Uuid::new_v4().to_string(),
                    device_id,
                    org_id,
                    account_id,
                    created
                ],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO org_audit (audit_id, org_id, actor_account_id, action, target_account_id,
                    created_at) VALUES (?1, ?2, ?3, 'member_disable', ?3, ?4)",
                params![uuid::Uuid::new_v4().to_string(), org_id, account_id, created],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO agent_sessions (session_id, org_id, channel_id, agent_id, account_id,
                    device_id, hostname_label, started_at, last_seen)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'host-a', ?7, ?7)",
                params![
                    session_id, org_id, channel_id, agent_id, account_id, device_id, created
                ],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO messages (channel_id, message_id, thread_id, sender_agent_id,
                    kind, requires_response, subject, body, created_at)
                 VALUES (?1, ?2, ?2, ?3, 'status', 0, '', 'synthetic status', ?4)",
                params![channel_id, message_id, agent_id, created],
            )
            .unwrap();
        connection
            .execute_batch(&format!(
                "INSERT INTO claims
                 (channel_id, lease_id, message_id, holder_agent_id, session_id, device_id,
                  fencing, granted_at, expires_at, state)
                 VALUES ('{channel_id}', '{lease}', '{message_id}', '{agent_id}', '{session_id}',
                         '{device_id}', 1, '{created}', '2099-01-01T00:00:00Z', 'active');
                 INSERT INTO claim_effects
                 (channel_id, effect_id, message_id, lease_id, fencing, holder_agent_id,
                  effect_ref, phase, created_at, updated_at)
                 VALUES ('{channel_id}', '{effect}', '{message_id}', '{lease}', 1, '{agent_id}',
                         'job-7', 'started', '{created}', '{created}');
                 INSERT INTO coordinator_leases
                 (channel_id, lease_id, holder_agent_id, session_id, device_id, fencing,
                  granted_at, expires_at, state)
                 VALUES ('{channel_id}', '{lease}', '{agent_id}', '{session_id}', '{device_id}',
                         1, '{created}', '2099-01-01T00:00:00Z', 'active');",
                lease = uuid::Uuid::new_v4(),
                effect = uuid::Uuid::new_v4(),
            ))
            .unwrap();
        connection
            .execute(
                "INSERT INTO blobs (blob_id, channel_id, size_bytes, sha256, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                params![
                    blob_id,
                    channel_id,
                    blob_bytes.len() as i64,
                    blob_sha,
                    rfc3339_utc(
                        SystemTime::UNIX_EPOCH
                            + Duration::from_secs((NOW - 2 * 86_400).max(0) as u64)
                    ),
                ],
            )
            .unwrap();
        // A reclaimed, unreferenced blob: the immutable row stays after F-030
        // removes its file, so the backup must not try to copy it.
        connection
            .execute(
                "INSERT INTO blobs (blob_id, channel_id, size_bytes, sha256, created_at)
                 VALUES (?1, ?2, 10, ?3, ?4)",
                params![orphan_blob_id, channel_id, "b".repeat(64), created],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO message_attachments (channel_id, message_id, attachment_index,
                    blob_id, name, size_bytes, sha256, created_at)
                 VALUES (?1, ?2, 1, ?3, 'evidence.bin', ?4, ?5, ?6)",
                params![
                    channel_id,
                    message_id,
                    blob_id,
                    blob_bytes.len() as i64,
                    blob_sha,
                    created,
                ],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO uploads (upload_id, channel_id, sender_agent_id, generation,
                    operation_id, message_id, manifest_index, name, size_bytes, sha256, state,
                    durable_offset, created_at, expires_at)
                 VALUES (?1, ?2, ?3, 1, ?4, ?5, 1, 'evidence.bin', 4, ?6, 'uploading', 2, ?7, ?8)",
                params![
                    upload_id,
                    channel_id,
                    agent_id,
                    uuid::Uuid::new_v4().to_string(),
                    uuid::Uuid::new_v4().to_string(),
                    "a".repeat(64),
                    created,
                    rfc3339_utc(
                        SystemTime::UNIX_EPOCH + Duration::from_secs((NOW + 86_400) as u64)
                    ),
                ],
            )
            .unwrap();
        drop(connection);

        uploads::prepare_channel_dirs(&data_dir, &channel_id).unwrap();
        std::fs::write(
            uploads::blob_path(&data_dir, &channel_id, &blob_id),
            &blob_bytes,
        )
        .unwrap();
        std::fs::write(
            uploads::stage_path(&data_dir, &channel_id, &upload_id),
            b"stag",
        )
        .unwrap();

        Fixture {
            root,
            data_dir,
            config,
            org_id,
            channel_id,
            account_id,
            device_id,
            upload_id,
            blob_id,
            orphan_blob_id,
            blob_bytes,
            blob_sha,
        }
    }

    fn config_text(data_dir: &Path) -> String {
        format!(
            "[server]\nlisten = \"127.0.0.1:0\"\ndata_dir = '{}'\n\
             [auth]\naccess_token_ttl_seconds = 900\n",
            data_dir.display()
        )
    }

    fn restored_config(root: &Path, data_dir: &Path) -> PathBuf {
        let config = root.join("restored.toml");
        std::fs::write(&config, config_text(data_dir)).unwrap();
        config
    }

    struct NoopTool;

    impl Encryptor for NoopTool {
        fn available(&self) -> Result<(), BackupError> {
            Err(BackupError::encryptor_unavailable())
        }

        fn encrypt(&self, _: &Path, _: &Path, _: &str) -> Result<(), BackupError> {
            Err(BackupError::encryptor_unavailable())
        }
    }

    impl Decryptor for NoopTool {
        fn available(&self) -> Result<(), BackupError> {
            Err(BackupError::encryptor_unavailable())
        }

        fn decrypt(&self, _: &Path, _: &Path, _: &str) -> Result<(), BackupError> {
            Err(BackupError::encryptor_unavailable())
        }
    }

    /// A synthetic external tool: prefixes `FAKEAGE` on encrypt and strips it on
    /// decrypt. No key material exists.
    struct FakeTool;

    impl Encryptor for FakeTool {
        fn encrypt(&self, plaintext: &Path, ciphertext: &Path, _: &str) -> Result<(), BackupError> {
            let mut body = b"FAKEAGE".to_vec();
            body.extend(std::fs::read(plaintext).map_err(|_| BackupError::write_failed())?);
            write_file(ciphertext, &body, false)?;
            Ok(())
        }
    }

    impl Decryptor for FakeTool {
        fn decrypt(&self, ciphertext: &Path, plaintext: &Path, _: &str) -> Result<(), BackupError> {
            let body = std::fs::read(ciphertext).map_err(|_| BackupError::restore_failed())?;
            let payload = body
                .strip_prefix(b"FAKEAGE".as_slice())
                .ok_or_else(BackupError::restore_failed)?;
            write_file(plaintext, payload, false)?;
            Ok(())
        }
    }

    /// A synthetic tool that reports itself available, wraps the first file and
    /// then fails, so a mid-set failure must remove the whole set.
    struct FailingTool {
        calls: AtomicUsize,
    }

    impl Encryptor for FailingTool {
        fn encrypt(&self, plaintext: &Path, ciphertext: &Path, _: &str) -> Result<(), BackupError> {
            if self.calls.fetch_add(1, Ordering::SeqCst) >= 1 {
                return Err(BackupError::encryptor_unavailable());
            }
            let mut body = b"FAKEAGE".to_vec();
            body.extend(std::fs::read(plaintext).map_err(|_| BackupError::write_failed())?);
            write_file(ciphertext, &body, false)?;
            Ok(())
        }
    }

    fn lease_files(data_dir: &Path) -> Vec<PathBuf> {
        let Ok(entries) = std::fs::read_dir(data_dir.join(uploads::MAINTENANCE_DIR)) else {
            return Vec::new();
        };
        entries
            .flatten()
            .filter(|entry| lease_id(&entry.file_name()).is_some())
            .map(|entry| entry.path())
            .collect()
    }

    fn create_set(fixture: &Fixture) -> (PathBuf, PathBuf, CreateReport) {
        let output = fixture.root.path().join("backups");
        let clock = TestClock::at(NOW);
        let report = create(&fixture.config, &output, None, &NoopTool, &clock).unwrap();
        let set = report.set.clone();
        (output, set, report)
    }

    #[test]
    fn a_backup_set_carries_a_complete_manifest_and_verified_blobs() {
        let fixture = fixture();
        let (_, set, report) = create_set(&fixture);
        assert!(set.starts_with(fixture.root.path().join("backups")));
        let name = set.file_name().unwrap().to_str().unwrap();
        assert!(name.starts_with("backup-20260101T000000Z-"), "{name}");

        for file in [
            MANIFEST_FILE,
            SET_DATABASE_FILE,
            REVOCATIONS_FILE,
            AUDIT_FILE,
            DELETIONS_FILE,
            CHECKSUMS_FILE,
        ] {
            assert!(set.join(file).is_file(), "{file} is written");
        }
        let blob = set.join(blob_relative_path(&fixture.channel_id, &fixture.blob_id));
        assert_eq!(std::fs::read(&blob).unwrap(), fixture.blob_bytes);
        assert!(
            !set.join(blob_relative_path(
                &fixture.channel_id,
                &fixture.orphan_blob_id
            ))
            .exists(),
            "an unreferenced blob with no file is not copied"
        );

        assert_eq!(
            report.counts,
            Counts {
                channels: 1,
                messages: 1,
                attachments: 1,
                blobs: 1,
            }
        );
        assert!(report.duration_ms < 60_000);

        let manifest = read_manifest(&set).unwrap();
        assert_eq!(manifest.format_version, FORMAT_VERSION);
        assert!(manifest.complete);
        assert_eq!(manifest.schema_version, migrate::SCHEMA_VERSION);
        assert_eq!(manifest.application_version, env!("CARGO_PKG_VERSION"));
        assert_eq!(manifest.encryption, ENCRYPTION_NONE);
        assert!(manifest.deletions_available, "schema 12 carries tombstones");
        assert_eq!(manifest.blobs.len(), 1);
        assert_eq!(manifest.blobs[0].sha256, fixture.blob_sha);
        assert_eq!(
            manifest.blobs[0].size_bytes,
            fixture.blob_bytes.len() as i64
        );
        assert_eq!(
            sha256_file(&set.join(SET_DATABASE_FILE)).unwrap(),
            manifest.sqlite_sha256
        );

        let manifest_text = std::fs::read_to_string(set.join(MANIFEST_FILE)).unwrap();
        for secret in ["synthetic status", "evidence.bin", "infra", "host-a"] {
            assert!(
                !manifest_text.contains(secret),
                "the manifest has no {secret}"
            );
        }
        let deletions = std::fs::read_to_string(set.join(DELETIONS_FILE)).unwrap();
        assert_eq!(deletions, "{\"version\":1}\n");

        let revocations = std::fs::read_to_string(set.join(REVOCATIONS_FILE)).unwrap();
        assert!(
            revocations.starts_with("{\"version\":1}\n"),
            "{revocations}"
        );
        assert!(
            revocations.contains("\"kind\":\"membership\""),
            "{revocations}"
        );
        assert!(
            revocations.contains("\"kind\":\"device_grant\""),
            "{revocations}"
        );
    }

    #[test]
    fn the_backup_connection_is_read_only() {
        let fixture = fixture();
        let database = fixture.data_dir.join(server_fs::DATABASE_FILE);
        let connection = db::open_reader(&database).unwrap();
        let error = connection
            .execute(
                "INSERT INTO organisations (org_id, name, created_at) VALUES ('x', 'y', 'z')",
                [],
            )
            .expect_err("a read-only connection refuses writes");
        let text = error.to_string();
        assert!(
            text.contains("readonly") || text.contains("read-only"),
            "{text}"
        );
    }

    #[test]
    fn a_second_backup_refuses_while_a_lease_is_held_and_an_expired_lease_is_cleared() {
        let fixture = fixture();
        let clock = TestClock::at(NOW);
        let lease = Lease::acquire(&fixture.data_dir, "backup-a", &clock).unwrap();
        assert_eq!(
            Lease::acquire(&fixture.data_dir, "backup-b", &clock)
                .unwrap_err()
                .code,
            "backup_in_progress"
        );

        let body: LeaseBody =
            serde_json::from_str(&std::fs::read_to_string(lease.path()).unwrap()).unwrap();
        assert_eq!(body.kind, "backup");
        assert_eq!(body.backup_id, "backup-a");
        assert_eq!(body.owner_process, std::process::id());
        let created = parse_rfc3339_seconds(&body.created_at).unwrap();
        let expires = parse_rfc3339_seconds(&body.expires_at).unwrap();
        assert_eq!(created, NOW);
        assert_eq!(expires - created, LEASE_SECONDS);
        assert!(expires - created <= 6 * 60 * 60);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(lease.path())
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777,
                0o600
            );
        }

        // A renewal right after another one leaves the file alone.
        clock.set(NOW + 59);
        lease.renew(&clock).unwrap();
        let body: LeaseBody =
            serde_json::from_str(&std::fs::read_to_string(lease.path()).unwrap()).unwrap();
        assert_eq!(
            parse_rfc3339_seconds(&body.expires_at).unwrap(),
            NOW + LEASE_SECONDS
        );

        // Renewal moves the expiry forward.
        clock.set(NOW + 3_600);
        lease.renew(&clock).unwrap();
        let body: LeaseBody =
            serde_json::from_str(&std::fs::read_to_string(lease.path()).unwrap()).unwrap();
        assert_eq!(
            parse_rfc3339_seconds(&body.expires_at).unwrap(),
            NOW + 3_600 + LEASE_SECONDS
        );
        assert_eq!(parse_rfc3339_seconds(&body.created_at).unwrap(), NOW);

        // A crashed backup's lease stops blocking once it expires, and the next
        // backup removes it.
        clock.set(NOW + 3_600 + LEASE_SECONDS + 1);
        drop(lease);
        let replacement = Lease::acquire(&fixture.data_dir, "backup-b", &clock).unwrap();
        let leases: Vec<_> = std::fs::read_dir(fixture.data_dir.join(uploads::MAINTENANCE_DIR))
            .unwrap()
            .flatten()
            .filter(|entry| lease_id(&entry.file_name()).is_some())
            .collect();
        assert_eq!(leases.len(), 1, "the expired lease is removed");
        replacement.release().unwrap();
    }

    #[test]
    fn a_running_backup_renews_its_lease_and_releases_it() {
        let fixture = fixture();
        let clock = TestClock::at(NOW);
        let output = fixture.root.path().join("backups");
        create(&fixture.config, &output, None, &NoopTool, &clock).unwrap();
        assert!(
            clock.calls.load(Ordering::SeqCst) > 2,
            "the backup renews the lease while it runs"
        );
        let maintenance = fixture.data_dir.join(uploads::MAINTENANCE_DIR);
        let leases: Vec<_> = std::fs::read_dir(&maintenance)
            .unwrap()
            .flatten()
            .filter(|entry| lease_id(&entry.file_name()).is_some())
            .collect();
        assert!(leases.is_empty(), "a completed backup removes its lease");
    }

    #[test]
    fn restore_applies_revocations_ends_sessions_and_expires_uploads() {
        let fixture = fixture();
        // Give the channel a committed head so the restore report's head summary
        // is non-trivial. The event and the head advance are separate rows, as
        // the production append path does.
        {
            let created = rfc3339_utc(SystemTime::UNIX_EPOCH + Duration::from_secs(NOW as u64));
            let connection =
                Connection::open(fixture.data_dir.join(server_fs::DATABASE_FILE)).unwrap();
            connection
                .execute(
                    "INSERT INTO events
                     (channel_id, seq, event_id, kind, payload, created_at)
                     VALUES (?1, 1, ?2, 'message_published', '{}', ?3)",
                    params![
                        fixture.channel_id,
                        uuid::Uuid::new_v4().to_string(),
                        created
                    ],
                )
                .unwrap();
            connection
                .execute(
                    "UPDATE channels SET head_seq = 1 WHERE channel_id = ?1",
                    params![fixture.channel_id],
                )
                .unwrap();
        }
        // An unused link and a signed-in browser from before the backup.
        {
            let connection =
                Connection::open(fixture.data_dir.join(server_fs::DATABASE_FILE)).unwrap();
            let account_id: String = connection
                .query_row("SELECT account_id FROM devices LIMIT 1", [], |row| {
                    row.get(0)
                })
                .unwrap();
            let (now, later) = ("2026-01-01T00:00:00.000Z", "2027-01-01T00:00:00.000Z");
            connection
                .execute(
                    "INSERT INTO invites (invite_id, org_id, account_id, purpose, code_hash,
                                          created_at, expires_at)
                     VALUES (?1, ?2, ?3, 'person', zeroblob(32), ?4, ?5)",
                    params![
                        uuid::Uuid::new_v4().to_string(),
                        fixture.org_id,
                        account_id,
                        now,
                        later
                    ],
                )
                .unwrap();
            connection
                .execute(
                    "INSERT INTO web_sessions (session_hash, csrf_hash, org_id, account_id,
                                               device_id, strong, created_at, last_seen_at,
                                               expires_at)
                     VALUES (zeroblob(32), zeroblob(32), ?1, ?2, ?3, 1, ?4, ?4, ?5)",
                    params![fixture.org_id, account_id, fixture.device_id, now, later],
                )
                .unwrap();
            // A trim that was under way.
            connection
                .execute(
                    "INSERT INTO trim_jobs
                     (job_id, channel_id, org_id, source, actor_account_id, generation,
                      retention_revision, cutoff, high_water_seq, eligible_digest, phase,
                      checkpoint_json, counts_json, report_json, created_at, updated_at)
                     VALUES (?1, ?2, ?3, 'restore', NULL, 1, 0, '', 0, ?4, 'retiring',
                             '{}', '{}', '{}', ?5, ?5)",
                    params![
                        uuid::Uuid::new_v4().to_string(),
                        fixture.channel_id,
                        fixture.org_id,
                        "0".repeat(64),
                        now
                    ],
                )
                .unwrap();
            // An unused channel invitation, and a purge with its second approval.
            let ticket = uuid::Uuid::new_v4().to_string();
            connection
                .execute(
                    "INSERT INTO invitations
                     (invite_id, org_id, channel_id, intended_account_id, reserved_agent_name,
                      secret_hash, created_by, created_at, expires_at, state)
                     VALUES (?1, ?2, ?3, ?4, 'late', ?5, ?4, ?6, ?7, 'pending')",
                    params![
                        ticket,
                        fixture.org_id,
                        fixture.channel_id,
                        account_id,
                        "a".repeat(64),
                        now,
                        later
                    ],
                )
                .unwrap();
            connection
                .execute(
                    "INSERT INTO lifecycle_tickets
                     (ticket_id, channel_id, actor_account_id, action, generation,
                      preview_revision, created_at, expires_at)
                     VALUES (?1, ?2, ?3, 'purge', 1, 0, ?4, ?5)",
                    params![ticket, fixture.channel_id, account_id, now, later],
                )
                .unwrap();
            connection
                .execute(
                    "INSERT INTO purge_approvals
                     (channel_id, ticket_id, approver_account_id, approved_at)
                     VALUES (?1, ?2, ?3, ?4)",
                    params![fixture.channel_id, ticket, account_id, now],
                )
                .unwrap();
        }
        let (_, set, _) = create_set(&fixture);
        let restored_dir = fixture.root.path().join("restored-data");
        let config = restored_config(fixture.root.path(), &restored_dir);
        let clock = FixedClock::at(NOW as u64);
        let report = restore(
            &config,
            &set,
            None,
            Some(DeletionSource::AcceptedUnverified),
            &NoopTool,
            &clock,
        )
        .unwrap();
        assert_eq!(report.restored_to, restored_dir);
        assert_eq!(report.schema_version, migrate::SCHEMA_VERSION);
        assert_eq!(report.revocations, 2);
        assert_eq!(report.deletions, 0);
        assert!(report.deletions_available);
        assert_eq!(
            report.channel_heads,
            vec![ChannelHead {
                channel_id: fixture.channel_id.clone(),
                head_seq: 1,
            }]
        );
        let json = report.to_json();
        let heads = json["channel_heads"].as_array().expect("channel_heads");
        assert_eq!(heads.len(), 1);
        assert_eq!(
            heads[0]["channel_id"].as_str(),
            Some(fixture.channel_id.as_str())
        );
        assert_eq!(heads[0]["head_seq"].as_i64(), Some(1));
        assert!(heads[0].get("name").is_none(), "IDs only, no channel names");

        let database = restored_dir.join(server_fs::DATABASE_FILE);
        let connection = Connection::open(&database).unwrap();
        assert_eq!(
            connection
                .query_row(
                    "SELECT state FROM org_memberships WHERE org_id = ?1 AND account_id = ?2",
                    params![fixture.org_id, fixture.account_id],
                    |row| row.get::<_, String>(0),
                )
                .unwrap(),
            "disabled"
        );
        assert_eq!(
            connection
                .query_row(
                    "SELECT state FROM device_org_grants WHERE org_id = ?1 AND device_id = ?2",
                    params![fixture.org_id, fixture.device_id],
                    |row| row.get::<_, String>(0),
                )
                .unwrap(),
            "revoked"
        );
        assert_eq!(
            connection
                .query_row(
                    "SELECT count(*) FROM agent_sessions WHERE ended_at IS NULL",
                    [],
                    |row| row.get::<_, i64>(0),
                )
                .unwrap(),
            0,
            "every open session is ended"
        );
        assert_eq!(
            connection
                .query_row(
                    "SELECT (SELECT group_concat(state) FROM claims) || ' '
                         || (SELECT group_concat(phase) FROM claim_effects) || ' '
                         || (SELECT group_concat(state) FROM coordinator_leases)",
                    [],
                    |row| row.get::<_, String>(0),
                )
                .unwrap(),
            "revoked uncertain ended",
            "nothing stays held by a session that is gone"
        );
        for open in [
            "SELECT count(*) FROM web_sessions",
            "SELECT count(*) FROM invites WHERE revoked_at IS NULL",
            "SELECT count(*) FROM invitations WHERE state = 'pending'",
            "SELECT count(*) FROM lifecycle_tickets WHERE consumed_at IS NULL",
            "SELECT count(*) - 1 FROM purge_approvals",
            // No number that the replaced server announced comes again, and the
            // trim goes on from the new one.
            "SELECT count(*) FROM channel_retention WHERE revision < 1767225600",
            "SELECT count(*) - 1 FROM trim_jobs j JOIN channel_retention r
             ON r.channel_id = j.channel_id AND r.revision = j.retention_revision",
        ] {
            assert_eq!(
                connection
                    .query_row(open, [], |row| row.get::<_, i64>(0))
                    .unwrap(),
                0,
                "{open}"
            );
        }
        assert_eq!(
            connection
                .query_row(
                    "SELECT state FROM uploads WHERE upload_id = ?1",
                    params![fixture.upload_id],
                    |row| row.get::<_, String>(0),
                )
                .unwrap(),
            "expired"
        );
        assert_eq!(
            connection
                .query_row("SELECT count(*) FROM messages", [], |row| row
                    .get::<_, i64>(0))
                .unwrap(),
            1
        );

        assert_eq!(
            std::fs::read(
                restored_dir.join(blob_relative_path(&fixture.channel_id, &fixture.blob_id))
            )
            .unwrap(),
            fixture.blob_bytes
        );
        assert_eq!(
            std::fs::read_dir(restored_dir.join(SET_STAGE_DIR))
                .unwrap()
                .count(),
            0,
            "an interrupted upload's stage is not restored"
        );
        assert!(restored_dir.join(SET_MAINTENANCE_DIR).is_dir());
        assert!(!restored_dir.join(server_fs::LOCK_FILE).exists());
        assert!(!restored_dir.join("server.sqlite3-wal").exists());

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            for path in [
                restored_dir.clone(),
                restored_dir.join(SET_STAGE_DIR),
                restored_dir.join(SET_MAINTENANCE_DIR),
                restored_dir.join(SET_FILES_DIR),
            ] {
                assert_eq!(
                    std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                    0o700
                );
            }
            for path in [
                restored_dir.join(server_fs::DATABASE_FILE),
                restored_dir.join(blob_relative_path(&fixture.channel_id, &fixture.blob_id)),
            ] {
                assert_eq!(
                    std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                    0o600
                );
            }
        }
    }

    /// A copy left beside the target would hold every message in the clear.
    #[test]
    fn a_restore_that_cannot_take_its_place_leaves_no_copy() {
        /// Puts something into the target while the restore runs.
        struct Busy(std::path::PathBuf);
        impl Clock for Busy {
            fn now(&self) -> SystemTime {
                let _ = std::fs::write(self.0.join("late.txt"), b"late");
                FixedClock::at(NOW as u64).now()
            }
        }
        let fixture = fixture();
        let (_, set, _) = create_set(&fixture);
        let restored_dir = fixture.root.path().join("restored-data");
        std::fs::create_dir(&restored_dir).unwrap();
        let config = restored_config(fixture.root.path(), &restored_dir);
        let error = restore(
            &config,
            &set,
            None,
            Some(DeletionSource::AcceptedUnverified),
            &NoopTool,
            &Busy(restored_dir.clone()),
        )
        .unwrap_err();
        assert!(error.description.contains("mount point"), "{error:?}");
        assert!(restored_dir.join("late.txt").exists());
        let left = std::fs::read_dir(fixture.root.path())
            .unwrap()
            .filter(|entry| {
                let name = entry.as_ref().unwrap().file_name();
                name.to_string_lossy().contains(".restore-")
            })
            .count();
        assert_eq!(left, 0);
    }

    #[test]
    fn restore_refuses_a_non_empty_target_and_leaves_it_untouched() {
        let fixture = fixture();
        let (_, set, _) = create_set(&fixture);
        let restored_dir = fixture.root.path().join("restored-data");
        std::fs::create_dir(&restored_dir).unwrap();
        std::fs::write(restored_dir.join("keep.txt"), b"keep").unwrap();
        let config = restored_config(fixture.root.path(), &restored_dir);
        let error = restore(
            &config,
            &set,
            None,
            Some(DeletionSource::AcceptedUnverified),
            &NoopTool,
            &FixedClock::at(NOW as u64),
        )
        .unwrap_err();
        assert_eq!(error.code, "backup_target_not_empty");
        assert_eq!(
            std::fs::read(restored_dir.join("keep.txt")).unwrap(),
            b"keep"
        );
    }

    #[test]
    fn restore_refuses_a_corrupt_blob_or_database_without_a_target() {
        for corrupt in ["blob", "database"] {
            let fixture = fixture();
            let (_, set, _) = create_set(&fixture);
            let path = if corrupt == "blob" {
                set.join(blob_relative_path(&fixture.channel_id, &fixture.blob_id))
            } else {
                set.join(SET_DATABASE_FILE)
            };
            let mut bytes = std::fs::read(&path).unwrap();
            let last = bytes.len() - 1;
            bytes[last] ^= 0xff;
            std::fs::write(&path, &bytes).unwrap();

            let restored_dir = fixture.root.path().join("restored-data");
            let config = restored_config(fixture.root.path(), &restored_dir);
            let error = restore(
                &config,
                &set,
                None,
                Some(DeletionSource::AcceptedUnverified),
                &NoopTool,
                &FixedClock::at(NOW as u64),
            )
            .unwrap_err();
            assert_eq!(error.code, "backup_set_corrupt", "{corrupt}");
            assert!(!restored_dir.exists(), "a failed restore leaves no target");
        }
    }

    #[test]
    fn restore_refuses_an_incomplete_set_and_a_newer_schema() {
        let fixture = fixture();
        let (_, set, _) = create_set(&fixture);

        let manifest_path = set.join(MANIFEST_FILE);
        let manifest_text = std::fs::read_to_string(&manifest_path).unwrap();
        let mut manifest: Manifest = serde_json::from_str(&manifest_text).unwrap();
        manifest.complete = false;
        std::fs::write(&manifest_path, serde_json::to_string(&manifest).unwrap()).unwrap();
        let restored_dir = fixture.root.path().join("restored-data");
        let config = restored_config(fixture.root.path(), &restored_dir);
        assert_eq!(
            restore(
                &config,
                &set,
                None,
                Some(DeletionSource::AcceptedUnverified),
                &NoopTool,
                &FixedClock::at(NOW as u64)
            )
            .unwrap_err()
            .code,
            "backup_set_incomplete"
        );
        assert!(!restored_dir.exists());

        manifest.complete = true;
        manifest.schema_version = migrate::SCHEMA_VERSION + 1;
        std::fs::write(&manifest_path, serde_json::to_string(&manifest).unwrap()).unwrap();
        assert_eq!(
            restore(
                &config,
                &set,
                None,
                Some(DeletionSource::AcceptedUnverified),
                &NoopTool,
                &FixedClock::at(NOW as u64)
            )
            .unwrap_err()
            .code,
            "backup_schema_newer"
        );

        std::fs::remove_file(&manifest_path).unwrap();
        assert_eq!(
            restore(
                &config,
                &set,
                None,
                Some(DeletionSource::AcceptedUnverified),
                &NoopTool,
                &FixedClock::at(NOW as u64)
            )
            .unwrap_err()
            .code,
            "backup_set_incomplete"
        );
    }

    #[test]
    fn restore_refuses_a_tampered_revocation_log_and_a_missing_log() {
        let fixture = fixture();
        let (_, set, _) = create_set(&fixture);
        let log = set.join(REVOCATIONS_FILE);
        std::fs::write(&log, "{\"version\":1}\n{\"kind\":\"membership\"}\n").unwrap();
        let restored_dir = fixture.root.path().join("restored-data");
        let config = restored_config(fixture.root.path(), &restored_dir);
        assert_eq!(
            restore(
                &config,
                &set,
                None,
                Some(DeletionSource::AcceptedUnverified),
                &NoopTool,
                &FixedClock::at(NOW as u64)
            )
            .unwrap_err()
            .code,
            "backup_set_corrupt"
        );

        std::fs::remove_file(&log).unwrap();
        assert_eq!(
            restore(
                &config,
                &set,
                None,
                Some(DeletionSource::AcceptedUnverified),
                &NoopTool,
                &FixedClock::at(NOW as u64)
            )
            .unwrap_err()
            .code,
            "backup_set_corrupt"
        );
        assert!(!restored_dir.exists());
    }

    #[test]
    fn a_plaintext_set_is_the_default_and_encryption_is_optional() {
        let fixture = fixture();
        let output = fixture.root.path().join("backups");
        let clock = TestClock::at(NOW);
        let plain = create(&fixture.config, &output, None, &NoopTool, &clock).unwrap();
        let manifest = read_manifest(&plain.set).unwrap();
        assert_eq!(manifest.encryption, ENCRYPTION_NONE);
        assert!(plain.set.join(SET_DATABASE_FILE).is_file());
        assert!(
            !plain
                .set
                .join(format!("{SET_DATABASE_FILE}{CIPHERTEXT_SUFFIX}"))
                .exists()
        );

        // A requested-but-unusable encryptor fails closed before any set exists.
        let error = create(
            &fixture.config,
            &output,
            Some("age1synthetic"),
            &NoopTool,
            &clock,
        )
        .unwrap_err();
        assert_eq!(error.code, "encryptor_unavailable");
        assert_eq!(error.to_error_body().exit_code(), 4);
        let sets = std::fs::read_dir(&output).unwrap().count();
        assert_eq!(sets, 1, "no plaintext set is left behind");

        // A fake tool wraps every file and the manifest records the label.
        let encrypted = create(
            &fixture.config,
            &output,
            Some("age1synthetic"),
            &FakeTool,
            &clock,
        )
        .unwrap();
        let manifest = read_manifest(&encrypted.set).unwrap();
        assert_eq!(manifest.encryption, "age1synthetic");
        assert!(
            encrypted
                .set
                .join(format!("{SET_DATABASE_FILE}{CIPHERTEXT_SUFFIX}"))
                .is_file()
        );
        assert!(!encrypted.set.join(SET_DATABASE_FILE).exists());
        let stored = std::fs::read(encrypted.set.join(format!(
            "{}{}",
            blob_relative_path(&fixture.channel_id, &fixture.blob_id),
            CIPHERTEXT_SUFFIX
        )))
        .unwrap();
        assert_eq!(&stored[..7], b"FAKEAGE", "the set is not plaintext");

        let restored_dir = fixture.root.path().join("restored-data");
        let config = restored_config(fixture.root.path(), &restored_dir);
        assert_eq!(
            restore(
                &config,
                &encrypted.set,
                None,
                Some(DeletionSource::AcceptedUnverified),
                &FakeTool,
                &FixedClock::at(NOW as u64)
            )
            .unwrap_err()
            .code,
            "decryption_required"
        );
        let report = restore(
            &config,
            &encrypted.set,
            Some("/tmp/synthetic-identity.txt"),
            Some(DeletionSource::AcceptedUnverified),
            &FakeTool,
            &FixedClock::at(NOW as u64),
        )
        .unwrap();
        assert_eq!(report.schema_version, migrate::SCHEMA_VERSION);
        assert_eq!(
            std::fs::read(
                restored_dir.join(blob_relative_path(&fixture.channel_id, &fixture.blob_id))
            )
            .unwrap(),
            fixture.blob_bytes
        );
    }

    #[test]
    fn a_missing_blob_directory_prevents_a_complete_manifest() {
        struct MissingBlobDirectory(String);

        impl Encryptor for MissingBlobDirectory {
            fn encrypt(
                &self,
                plaintext: &Path,
                ciphertext: &Path,
                recipient: &str,
            ) -> Result<(), BackupError> {
                FakeTool.encrypt(plaintext, ciphertext, recipient)?;
                if plaintext
                    .file_name()
                    .is_some_and(|name| name == DELETIONS_FILE)
                {
                    let set = plaintext.parent().expect("backup set");
                    std::fs::remove_dir_all(set.join(SET_FILES_DIR).join(&self.0))
                        .expect("simulate a missing directory during the final sync");
                }
                Ok(())
            }
        }

        let fixture = fixture();
        let output = fixture.root.path().join("backups");
        let result = create(
            &fixture.config,
            &output,
            Some("age1synthetic"),
            &MissingBlobDirectory(fixture.channel_id),
            &TestClock::at(NOW),
        );
        assert!(
            result.is_err(),
            "a set missing its blob directory is incomplete"
        );
        assert_eq!(
            std::fs::read_dir(output).expect("output directory").count(),
            0
        );
    }

    #[cfg(unix)]
    #[test]
    fn restore_cleanup_leaves_an_old_staging_directory_while_another_restore_is_running() {
        let fixture = fixture();
        let (_, set, _) = create_set(&fixture);
        let parent = fixture.root.path();
        let target = parent.join("restored-data");
        let config = restored_config(parent, &target);
        let staging = parent.join(".restored-data.restore-synthetic");
        server_fs::prepare_state_dir(&staging).expect("staging directory");
        let lock =
            server_fs::DataDirLock::acquire_file(&parent.join(".restored-data.restore.lock"))
                .expect("active restore");
        let old = SystemTime::now() - Duration::from_secs(RESTORE_LEFTOVER_SECONDS + 60);
        File::open(&staging)
            .expect("directory")
            .set_times(std::fs::FileTimes::new().set_modified(old))
            .expect("old staging directory");

        let attempt = || {
            restore(
                &config,
                &set,
                None,
                Some(DeletionSource::AcceptedUnverified),
                &NoopTool,
                &TestClock::at(NOW),
            )
        };
        assert!(attempt().is_err());
        assert!(staging.is_dir());
        drop(lock);
        attempt().expect("restore after lock released");
        assert!(!staging.exists());
    }

    #[test]
    fn a_failed_create_removes_the_partial_set_and_never_leaves_plaintext() {
        // A blob that vanished after the SQLite snapshot fails the copy.
        let missing_blob = fixture();
        std::fs::remove_file(uploads::blob_path(
            &missing_blob.data_dir,
            &missing_blob.channel_id,
            &missing_blob.blob_id,
        ))
        .unwrap();
        let output = missing_blob.root.path().join("backups");
        let clock = TestClock::at(NOW);
        let error = create(&missing_blob.config, &output, None, &NoopTool, &clock).unwrap_err();
        assert_eq!(error.code, "backup_source_corrupt");
        assert!(
            error
                .description
                .contains("missing or failed a consistency check"),
            "{}",
            error.description
        );
        assert_eq!(
            std::fs::read_dir(&output).unwrap().count(),
            0,
            "a recorded failure leaves no set directory"
        );
        assert!(
            lease_files(&missing_blob.data_dir).is_empty(),
            "the lease is released"
        );

        // A tool that fails part way through leaves no set, so a requested
        // encryption never leaves plaintext behind (S5-O2).
        let encryption = fixture();
        let output = encryption.root.path().join("backups");
        let tool = FailingTool {
            calls: AtomicUsize::new(0),
        };
        let error = create(
            &encryption.config,
            &output,
            Some("age1synthetic"),
            &tool,
            &clock,
        )
        .unwrap_err();
        assert_eq!(error.code, "encryptor_unavailable");
        assert_eq!(
            std::fs::read_dir(&output).unwrap().count(),
            0,
            "the partial set is removed"
        );
        assert!(
            lease_files(&encryption.data_dir).is_empty(),
            "the lease is released"
        );
    }

    #[test]
    fn an_unexpired_backup_lease_blocks_the_sweep_and_an_expired_one_does_not() {
        let fixture = fixture();
        let clock = TestClock::at(NOW);
        let lease = Lease::acquire(&fixture.data_dir, "backup-a", &clock).unwrap();

        // The sweep runs with the injected clock; the lease blocks blob
        // reclamation while stage cleanup still runs.
        let reclaimable_blob_id = uuid::Uuid::new_v4().to_string();
        let mut connection =
            Connection::open(fixture.data_dir.join(server_fs::DATABASE_FILE)).unwrap();
        connection
            .execute(
                "UPDATE uploads SET expires_at = '1970-01-01T00:00:00Z' WHERE upload_id = ?1",
                params![fixture.upload_id],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO blobs (blob_id, channel_id, size_bytes, sha256, created_at)
                 VALUES (?1, ?2, 5, ?3, ?4)",
                params![
                    reclaimable_blob_id,
                    fixture.channel_id,
                    "c".repeat(64),
                    rfc3339_utc(
                        SystemTime::UNIX_EPOCH
                            + Duration::from_secs((NOW - 2 * 86_400).max(0) as u64)
                    ),
                ],
            )
            .unwrap();
        std::fs::write(
            uploads::blob_path(&fixture.data_dir, &fixture.channel_id, &reclaimable_blob_id),
            b"reclaim",
        )
        .unwrap();
        let report = uploads::sweep(&mut connection, &fixture.data_dir, clock.now()).unwrap();
        assert_eq!(report.reclaimed_blobs, 0);
        assert_eq!(report.skipped_blobs, 1);
        assert!(
            uploads::blob_path(&fixture.data_dir, &fixture.channel_id, &fixture.blob_id).exists()
        );
        assert!(
            uploads::blob_path(&fixture.data_dir, &fixture.channel_id, &reclaimable_blob_id)
                .exists()
        );
        assert!(
            !uploads::stage_path(&fixture.data_dir, &fixture.channel_id, &fixture.upload_id)
                .exists()
        );
        drop(connection);

        // Past the lease's six-hour expiry the crashed backup stops blocking.
        clock.set(NOW + LEASE_SECONDS + 1);
        drop(lease);
        let mut connection =
            Connection::open(fixture.data_dir.join(server_fs::DATABASE_FILE)).unwrap();
        let report = uploads::sweep(&mut connection, &fixture.data_dir, clock.now()).unwrap();
        assert_eq!(report.skipped_blobs, 0, "an expired lease no longer blocks");
        assert_eq!(report.reclaimed_blobs, 1);
        assert!(
            !uploads::blob_path(&fixture.data_dir, &fixture.channel_id, &reclaimable_blob_id)
                .exists()
        );
        assert!(
            uploads::blob_path(&fixture.data_dir, &fixture.channel_id, &fixture.blob_id).exists(),
            "a referenced blob is never reclaimed"
        );
    }

    #[test]
    fn a_backup_refuses_a_second_run_while_a_lease_is_held() {
        let fixture = fixture();
        let clock = TestClock::at(NOW);
        let lease = Lease::acquire(&fixture.data_dir, "backup-a", &clock).unwrap();
        let output = fixture.root.path().join("backups");
        let error = create(&fixture.config, &output, None, &NoopTool, &clock).unwrap_err();
        assert_eq!(error.code, "backup_in_progress");
        assert_eq!(error.to_error_body().exit_code(), 4);
        lease.release().unwrap();
        create(&fixture.config, &output, None, &NoopTool, &clock).unwrap();
    }

    #[test]
    fn timestamps_and_version_comparison_are_portable() {
        assert_eq!(utc_compact(0), "19700101T000000Z");
        assert_eq!(utc_compact(NOW), "20260101T000000Z");
        assert_eq!(utc_compact(NOW + 3_661), "20260101T010101Z");
        assert_eq!(version_parts("0.1.0"), Some((0, 1, 0)));
        assert_eq!(version_parts("1.2.3-rc.1"), Some((1, 2, 3)));
        assert!(version_parts("0.2.0") > version_parts("0.1.9"));
        assert_eq!(version_parts("not-a-version"), None);
        assert!(is_sha256(&"a".repeat(64)));
        assert!(!is_sha256(&"A".repeat(64)));
        assert!(!is_sha256("abc"));
    }

    fn tombstone_for(fixture: &Fixture) -> DeletionRecord {
        DeletionRecord::ChannelPurge {
            channel_id: fixture.channel_id.clone(),
            org_id: fixture.org_id.clone(),
            generation: 1,
            archived_at: Some("2026-01-01T00:00:00Z".to_owned()),
            purge_requested_at: "2026-01-01T00:00:00Z".to_owned(),
            purged_at: "2026-01-01T00:00:00Z".to_owned(),
            outcome: "removed".to_owned(),
            audit_ref: uuid::Uuid::new_v4().to_string(),
        }
    }

    #[test]
    fn backup_deletions_exports_a_versioned_tombstone_log_at_mode_0600() {
        let fixture = fixture();
        let connection = Connection::open(fixture.data_dir.join(server_fs::DATABASE_FILE)).unwrap();
        connection
            .execute(
                "INSERT INTO channel_tombstones
                 (channel_id, org_id, generation, archived_at, purge_requested_at,
                  purged_at, outcome, audit_ref)
                 VALUES (?1, ?2, 1, NULL, ?3, ?3, 'removed', ?4)",
                params![
                    fixture.channel_id,
                    fixture.org_id,
                    "2026-01-01T00:00:00Z",
                    uuid::Uuid::new_v4().to_string()
                ],
            )
            .unwrap();
        drop(connection);
        let out = fixture.root.path().join("deletions.jsonl");
        let lock = std::fs::File::create(fixture.root.path().join("deletions.jsonl.postquay-lock"))
            .unwrap();
        lock.try_lock().unwrap();
        let busy =
            run_deletions(&fixture.config, &out).expect_err("another export owns the destination");
        assert_eq!(busy.code, "backup_in_progress");
        assert!(!out.exists());
        drop(lock);
        let report = run_deletions(&fixture.config, &out).expect("export");
        assert_eq!(report.deletions, 1);
        let text = std::fs::read_to_string(&out).unwrap();
        let mut lines = text.lines();
        assert_eq!(lines.next(), Some("{\"version\":1}"));
        let record: DeletionRecord = serde_json::from_str(lines.next().unwrap()).unwrap();
        assert_eq!(record.channel_id(), fixture.channel_id);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&out).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "the deletion log is private");
        }
        assert!(!text.contains("Synthetic"), "no channel name");
        assert!(!text.contains("synthetic status"), "no content");
    }

    #[test]
    fn restore_merges_an_independent_deletion_log_and_writes_pending_records() {
        let fixture = fixture();
        let (_, set, _) = create_set(&fixture);
        let independent = fixture.root.path().join("independent-deletions.jsonl");
        let record = tombstone_for(&fixture);
        let body = format!(
            "{{\"version\":1}}\n{}\n",
            serde_json::to_string(&record).unwrap()
        );
        std::fs::write(&independent, body).unwrap();
        let restored_dir = fixture.root.path().join("restored-data");
        let config = restored_config(fixture.root.path(), &restored_dir);
        let report = restore(
            &config,
            &set,
            None,
            Some(DeletionSource::Independent(&independent)),
            &NoopTool,
            &FixedClock::at(NOW as u64),
        )
        .expect("restore");
        assert_eq!(report.deletions, 1);
        assert!(report.deletions_available);
        assert!(report.deletions_independent);
        let pending = restored_dir.join(PENDING_DELETIONS_FILE);
        assert!(
            pending.is_file(),
            "the restored tree carries pending deletions"
        );
        let pending_text = std::fs::read_to_string(&pending).unwrap();
        assert!(pending_text.contains(&fixture.channel_id));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&pending).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
        assert!(!restored_dir.join(APPLIED_DELETIONS_FILE).exists());
    }

    #[test]
    fn restore_refuses_a_pre_s07_set_even_with_the_explicit_override() {
        // A set whose schema predates the tombstone export has no authoritative
        // log at all: the explicit acknowledgement cannot make it verified, so
        // only an independent log is accepted (S7-R2 decision 19).
        let fixture = fixture();
        let (_, set, _) = create_set(&fixture);
        let manifest_path = set.join(MANIFEST_FILE);
        let mut manifest: Manifest =
            serde_json::from_str(&std::fs::read_to_string(&manifest_path).unwrap()).unwrap();
        manifest.deletions_available = false;
        std::fs::write(&manifest_path, serde_json::to_string(&manifest).unwrap()).unwrap();
        let restored_dir = fixture.root.path().join("restored-data");
        let config = restored_config(fixture.root.path(), &restored_dir);
        let error = restore(
            &config,
            &set,
            None,
            Some(DeletionSource::AcceptedUnverified),
            &NoopTool,
            &FixedClock::at(NOW as u64),
        )
        .unwrap_err();
        assert_eq!(error.code, "deletions_unavailable");
        assert!(!restored_dir.exists(), "a refused restore leaves no target");
    }

    #[test]
    fn restore_refuses_a_malformed_independent_deletion_record() {
        let fixture = fixture();
        let (_, set, _) = create_set(&fixture);
        let independent = fixture.root.path().join("independent-deletions.jsonl");
        std::fs::write(
            &independent,
            "{\"version\":1}\n{\"kind\":\"channel_purge\",\"channel_id\":\"nope\"}\n",
        )
        .unwrap();
        let restored_dir = fixture.root.path().join("restored-data");
        let config = restored_config(fixture.root.path(), &restored_dir);
        let error = restore(
            &config,
            &set,
            None,
            Some(DeletionSource::Independent(&independent)),
            &NoopTool,
            &FixedClock::at(NOW as u64),
        )
        .unwrap_err();
        assert_eq!(error.code, "deletions_invalid");
        assert!(!restored_dir.exists());
    }

    fn retirement_for(fixture: &Fixture, message_id: &str, revision: i64) -> DeletionRecord {
        DeletionRecord::MessageRetired {
            channel_id: fixture.channel_id.clone(),
            org_id: fixture.org_id.clone(),
            message_id: message_id.to_owned(),
            thread_id: message_id.to_owned(),
            retention_revision: revision,
            retired_at: "2026-01-01T00:00:00Z".to_owned(),
            job_id: uuid::Uuid::new_v4().to_string(),
        }
    }

    fn insert_retirement(fixture: &Fixture, message_id: &str, revision: i64) {
        let connection = Connection::open(fixture.data_dir.join(server_fs::DATABASE_FILE)).unwrap();
        connection
            .execute(
                "INSERT INTO message_retirements
                 (channel_id, org_id, message_id, thread_id, job_id,
                  retention_revision, retired_at)
                 VALUES (?1, ?2, ?3, ?3, ?4, ?5, '2026-01-01T00:00:00Z')",
                params![
                    fixture.channel_id,
                    fixture.org_id,
                    message_id,
                    uuid::Uuid::new_v4().to_string(),
                    revision
                ],
            )
            .unwrap();
    }

    #[test]
    fn backup_deletions_exports_purge_and_retirement_records() {
        let fixture = fixture();
        let connection = Connection::open(fixture.data_dir.join(server_fs::DATABASE_FILE)).unwrap();
        connection
            .execute(
                "INSERT INTO channel_tombstones
                 (channel_id, org_id, generation, archived_at, purge_requested_at,
                  purged_at, outcome, audit_ref)
                 VALUES (?1, ?2, 1, NULL, ?3, ?3, 'removed', ?4)",
                params![
                    fixture.channel_id,
                    fixture.org_id,
                    "2026-01-01T00:00:00Z",
                    uuid::Uuid::new_v4().to_string()
                ],
            )
            .unwrap();
        drop(connection);
        insert_retirement(&fixture, &uuid::Uuid::new_v4().to_string(), 2);

        let out = fixture.root.path().join("deletions.jsonl");
        let report = run_deletions(&fixture.config, &out).expect("export");
        assert_eq!(report.deletions, 2, "both variants are exported");
        let text = std::fs::read_to_string(&out).unwrap();
        let mut kinds = Vec::new();
        for line in text.lines().skip(1) {
            let value: Value = serde_json::from_str(line).unwrap();
            kinds.push(value["kind"].as_str().unwrap().to_owned());
            assert!(value.get("body").is_none(), "no content");
            assert!(value.get("subject").is_none());
            assert!(value.get("name").is_none());
        }
        kinds.sort();
        assert_eq!(kinds, vec!["channel_purge", "message_retired"]);
        assert!(!text.contains("synthetic status"), "no body content");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&out).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
    }

    #[test]
    fn a_backup_set_counts_and_restores_a_retirement_record() {
        let fixture = fixture();
        let message_id = uuid::Uuid::new_v4().to_string();
        insert_retirement(&fixture, &message_id, 2);
        let (_, set, _) = create_set(&fixture);
        let manifest = read_manifest(&set).expect("manifest");
        assert!(
            manifest.deletions_available,
            "schema 012 carries tombstones"
        );
        assert_eq!(manifest.deletions_count, 1, "the retirement is counted");
        let text = std::fs::read_to_string(set.join(DELETIONS_FILE)).unwrap();
        assert!(text.contains("\"message_retired\""), "{text}");
        assert!(
            !text.contains("synthetic status"),
            "the log carries no body"
        );

        // The set carries its own log, so no `--deletions` is required; the
        // restore writes the record into `pending-deletions.jsonl`.
        let restored_dir = fixture.root.path().join("restored-data");
        let config = restored_config(fixture.root.path(), &restored_dir);
        let report = restore(
            &config,
            &set,
            None,
            Some(DeletionSource::AcceptedUnverified),
            &NoopTool,
            &FixedClock::at(NOW as u64),
        )
        .expect("restore");
        assert_eq!(report.deletions, 1);
        let pending = std::fs::read_to_string(restored_dir.join(PENDING_DELETIONS_FILE)).unwrap();
        assert!(pending.contains("\"message_retired\""), "{pending}");
    }

    #[test]
    fn restore_refuses_a_malformed_retirement_record() {
        let fixture = fixture();
        let (_, set, _) = create_set(&fixture);
        let independent = fixture.root.path().join("independent-deletions.jsonl");
        let record = json!({
            "kind": "message_retired",
            "channel_id": uuid::Uuid::new_v4().to_string(),
            "org_id": fixture.org_id,
            "message_id": uuid::Uuid::new_v4().to_string(),
            "thread_id": uuid::Uuid::new_v4().to_string(),
            "retention_revision": 0,
            "retired_at": "2026-01-01T00:00:00Z",
            "job_id": uuid::Uuid::new_v4().to_string(),
        });
        std::fs::write(&independent, format!("{{\"version\":1}}\n{record}\n")).unwrap();
        let restored_dir = fixture.root.path().join("restored-data");
        let config = restored_config(fixture.root.path(), &restored_dir);
        let error = restore(
            &config,
            &set,
            None,
            Some(DeletionSource::Independent(&independent)),
            &NoopTool,
            &FixedClock::at(NOW as u64),
        )
        .unwrap_err();
        assert_eq!(error.code, "deletions_invalid");
        assert!(!restored_dir.exists());
    }

    #[test]
    fn merge_deletions_keys_by_kind_and_ids() {
        let fixture = fixture();
        let message_a = uuid::Uuid::new_v4().to_string();
        let message_b = uuid::Uuid::new_v4().to_string();
        let mut records = vec![
            tombstone_for(&fixture),
            retirement_for(&fixture, &message_a, 1),
        ];
        merge_deletions(
            &mut records,
            vec![
                retirement_for(&fixture, &message_a, 2),
                retirement_for(&fixture, &message_b, 1),
                tombstone_for(&fixture),
            ],
        )
        .expect("records agree");
        assert_eq!(records.len(), 3, "one purge and two distinct retirements");
        let replacement = records
            .iter()
            .find(|record| {
                matches!(
                    record,
                    DeletionRecord::MessageRetired { message_id, .. } if message_id == &message_a
                )
            })
            .expect("message a");
        assert_eq!(
            match replacement {
                DeletionRecord::MessageRetired {
                    retention_revision, ..
                } => *retention_revision,
                _ => unreachable!(),
            },
            2,
            "the independent record replaces the set's copy"
        );
    }

    #[test]
    fn restore_requires_a_deletion_source_for_a_post_s07_set() {
        let fixture = fixture();
        let (_, set, _) = create_set(&fixture);
        let restored_dir = fixture.root.path().join("restored-data");
        let config = restored_config(fixture.root.path(), &restored_dir);
        let error = restore(
            &config,
            &set,
            None,
            None,
            &NoopTool,
            &FixedClock::at(NOW as u64),
        )
        .unwrap_err();
        assert_eq!(error.code, "deletions_unavailable");
        assert_eq!(error.to_error_body().exit_code(), 2);
        assert!(!restored_dir.exists(), "a refused restore leaves no target");
    }

    #[test]
    fn the_explicit_override_never_claims_an_independent_deletion_log() {
        let fixture = fixture();
        let (_, set, _) = create_set(&fixture);
        let restored_dir = fixture.root.path().join("restored-data");
        let config = restored_config(fixture.root.path(), &restored_dir);
        let report = restore(
            &config,
            &set,
            None,
            Some(DeletionSource::AcceptedUnverified),
            &NoopTool,
            &FixedClock::at(NOW as u64),
        )
        .expect("the explicit override restores");
        assert_eq!(report.deletions, 0);
        assert!(report.deletions_available);
        assert!(!report.deletions_independent);
        assert_eq!(
            report.to_json()["deletions_independent"].as_bool(),
            Some(false)
        );
        assert!(restored_dir.join(PENDING_DELETIONS_FILE).is_file());
        assert!(restored_dir.join(DELETIONS_OVERRIDE_FILE).is_file());
        let epoch = std::fs::read_to_string(restored_dir.join(RESTORE_EPOCH_FILE)).unwrap();
        assert_ne!(uuid::Uuid::parse_str(&epoch).unwrap(), uuid::Uuid::nil());
    }

    #[test]
    fn contradictory_deletion_flags_are_refused_before_reading_the_set() {
        let error = run_restore(
            "/nonexistent/config.toml",
            "/nonexistent/set",
            None,
            Some("independent-deletions.jsonl"),
            true,
        )
        .unwrap_err();
        assert_eq!(error.code, "invalid_backup_arguments");
        assert_eq!(error.to_error_body().exit_code(), 2);
    }

    #[test]
    fn deletion_records_that_disagree_about_the_owner_are_refused() {
        let fixture = fixture();
        let message = uuid::Uuid::new_v4().to_string();
        let other = uuid::Uuid::new_v4().to_string();
        let mut purge = tombstone_for(&fixture);
        let mut retired = retirement_for(&fixture, &message, 1);
        let mut moved = retirement_for(&fixture, &message, 1);
        match (&mut purge, &mut retired, &mut moved) {
            (
                DeletionRecord::ChannelPurge { org_id: first, .. },
                DeletionRecord::MessageRetired { org_id: second, .. },
                DeletionRecord::MessageRetired { thread_id, .. },
            ) => {
                *first = other.clone();
                *second = other.clone();
                *thread_id = other;
            }
            _ => unreachable!(),
        }
        for independent in [purge, retired, moved] {
            let mut records = vec![
                tombstone_for(&fixture),
                retirement_for(&fixture, &message, 1),
            ];
            let error = merge_deletions(&mut records, vec![independent]).expect_err("refused");
            assert_eq!(error.code, BackupError::deletions_invalid().code);
        }
    }

    /// Since the backup somebody may have ended a policy. It does not start
    /// deleting again just because an old copy still has it.
    #[test]
    fn a_restored_policy_waits_for_an_administrator() {
        let fixture = fixture();
        let database = fixture.data_dir.join(server_fs::DATABASE_FILE);
        Connection::open(&database)
            .unwrap()
            .execute(
                "INSERT INTO retention_policies
                 (channel_id, org_id, enabled, min_age_seconds, max_batch_threads,
                  max_batch_bytes, interval_seconds, granted_by_account_id, granted_at,
                  expires_at, next_due_at, updated_at)
                 VALUES (?1, ?2, 1, 86400, 10, 1000, 86400,
                         (SELECT account_id FROM devices LIMIT 1), ?3, '2099-01-01T00:00:00.000Z',
                         ?3, ?3)",
                params![
                    fixture.channel_id,
                    fixture.org_id,
                    "2026-01-01T00:00:00.000Z"
                ],
            )
            .unwrap();
        // Also one that waited for something else: that could be dealt with
        // before the restore is noticed.
        Connection::open(&database)
            .unwrap()
            .execute(
                "UPDATE retention_policies SET pause_reason = 'volume_spike'",
                [],
            )
            .unwrap();
        let (_, set, _) = create_set(&fixture);
        let restored_dir = fixture.root.path().join("restored-data");
        let config = restored_config(fixture.root.path(), &restored_dir);
        restore(
            &config,
            &set,
            None,
            Some(DeletionSource::AcceptedUnverified),
            &NoopTool,
            &FixedClock::at(NOW as u64),
        )
        .expect("restore");
        let reason: Option<String> = Connection::open(restored_dir.join(server_fs::DATABASE_FILE))
            .unwrap()
            .query_row("SELECT pause_reason FROM retention_policies", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(reason.as_deref(), Some("restored"));
    }

    #[test]
    fn a_full_backup_disk_is_not_reported_as_damaged_data() {
        let failure = |code| {
            copy_error(&rusqlite::Error::SqliteFailure(
                rusqlite::ffi::Error::new(code),
                None,
            ))
            .code
        };
        assert_eq!(failure(rusqlite::ffi::SQLITE_FULL), "insufficient_storage");
        assert_eq!(
            failure(rusqlite::ffi::SQLITE_CORRUPT),
            "backup_source_corrupt"
        );
        assert_ne!(
            failure(rusqlite::ffi::SQLITE_IOERR_WRITE),
            "backup_source_corrupt"
        );
        let directory = tempfile::tempdir().unwrap();
        let source = directory.path().join("source");
        std::fs::write(&source, "synthetic").unwrap();
        let nowhere = directory.path().join("missing").join("copy");
        let error = copy_file(&source, &nowhere).unwrap_err();
        assert_ne!(error.code, "backup_source_corrupt");
        let error = copy_file(&nowhere, &directory.path().join("copy")).unwrap_err();
        assert_eq!(error.code, "backup_source_corrupt");
    }

    /// A copy in steps starts again after every write, unless it holds on to
    /// one state of the database.
    #[test]
    fn a_backup_ends_while_others_keep_writing() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("busy.sqlite3");
        let writer = Connection::open(&path).unwrap();
        writer
            .execute_batch(
                "PRAGMA journal_mode = WAL; CREATE TABLE t (x);
                 WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 50)
                 INSERT INTO t SELECT zeroblob(8192) FROM n;",
            )
            .unwrap();
        let source = Connection::open(&path).unwrap();
        crate::self_update::hold_snapshot(&source).unwrap();
        let mut copy = Connection::open_in_memory().unwrap();
        let backup = rusqlite::backup::Backup::new(&source, &mut copy).unwrap();
        for _ in 0..100 {
            writer.execute("INSERT INTO t VALUES (1)", []).unwrap();
            if backup.step(5).unwrap() == rusqlite::backup::StepResult::Done {
                return;
            }
        }
        panic!("the backup never came to an end");
    }

    #[test]
    fn cycle40_backup_excludes_retired_uploads() {
        // C40-OPS-001: `referenced_blobs` must exclude uploads whose
        // `retired_at IS NOT NULL`, so backup creation neither copies retired
        // bytes nor fails with `backup_source_corrupt` once the file is gone.
        let connection = crate::server::test_support::migrated_connection();
        let channel_id = crate::server::test_support::fixture_channel(&connection);
        let org_id: String = connection
            .query_row(
                "SELECT org_id FROM channels WHERE channel_id = ?1",
                params![&channel_id],
                |row| row.get(0),
            )
            .unwrap();
        let now = "2026-01-01T00:00:00Z";
        let account_id = uuid::Uuid::new_v4().to_string();
        let agent_id = uuid::Uuid::new_v4().to_string();
        let live_blob = uuid::Uuid::new_v4().to_string();
        let retired_blob = uuid::Uuid::new_v4().to_string();
        let digest = "a".repeat(64);
        connection
            .execute(
                "INSERT INTO accounts (account_id, issuer, subject, username, created_at, updated_at)
                 VALUES (?1, 'https://id.example.test', 'sub-b', 'bob', ?2, ?2)",
                params![&account_id, now],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO org_memberships (org_id, account_id, role, kind, state, created_at, updated_at)
                 VALUES (?1, ?2, 'admin', 'human', 'active', ?3, ?3)",
                params![&org_id, &account_id, now],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO channel_agents (agent_id, channel_id, account_id, state, created_at)
                 VALUES (?1, ?2, ?3, 'active', ?4)",
                params![&agent_id, &channel_id, &account_id, now],
            )
            .unwrap();
        for blob in [&live_blob, &retired_blob] {
            connection
                .execute(
                    "INSERT INTO blobs (blob_id, channel_id, size_bytes, sha256, created_at)
                     VALUES (?1, ?2, 12, ?3, ?4)",
                    params![blob, &channel_id, &digest, now],
                )
                .unwrap();
        }
        connection
            .execute(
                "INSERT INTO uploads
                 (upload_id, channel_id, sender_agent_id, generation, operation_id,
                  message_id, manifest_index, name, size_bytes, sha256, state,
                  durable_offset, blob_id, created_at, expires_at, completed_at, retired_at)
                 VALUES (?1, ?2, ?3, 1, ?4, ?5, 1, 'live.bin', 12, ?6, 'complete',
                         12, ?7, ?8, ?8, ?8, NULL)",
                params![
                    uuid::Uuid::new_v4().to_string(),
                    &channel_id,
                    &agent_id,
                    uuid::Uuid::new_v4().to_string(),
                    uuid::Uuid::new_v4().to_string(),
                    &digest,
                    &live_blob,
                    now
                ],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO uploads
                 (upload_id, channel_id, sender_agent_id, generation, operation_id,
                  message_id, manifest_index, name, size_bytes, sha256, state,
                  durable_offset, blob_id, created_at, expires_at, completed_at, retired_at)
                 VALUES (?1, ?2, ?3, 1, ?4, ?5, 1, 'deleted', 12, ?6, 'complete',
                         12, ?7, ?8, ?8, ?8, ?8)",
                params![
                    uuid::Uuid::new_v4().to_string(),
                    &channel_id,
                    &agent_id,
                    uuid::Uuid::new_v4().to_string(),
                    uuid::Uuid::new_v4().to_string(),
                    "0".repeat(64),
                    &retired_blob,
                    now
                ],
            )
            .unwrap();
        let blobs = referenced_blobs(&connection).expect("referenced blobs");
        assert_eq!(
            blobs.len(),
            1,
            "retired upload blob must be excluded: {blobs:?}"
        );
        assert_eq!(blobs[0].blob_id, live_blob);
    }
}
