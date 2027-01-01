//! SQLite journal baseline for the durable local inbox.
//!
//! The foreground service opens the journal with WAL and foreign keys enabled.
//! Schema 1 holds channels, agents, memberships, bindings, events, messages and
//! outbox receipts; schema 2 adds the non-secret `profiles` table (F-019);
//! schema 3 adds the channel profile and remote identity columns, the scoped
//! name indexes and `memberships.visible_from_seq` (F-022); schema 4 adds the
//! immutable message attribution snapshot (F-064); schema 5 adds the remote
//! sequence learned after an accepted remote send (F-023); schema 6 adds the
//! per-(channel, device) catch-up cursor and `memberships.origin` (F-024);
//! schema 7 adds explicit queue consent, expiry, uncertain tracking, the replay
//! payload and the `held_drafts` table (F-026); schema 8 adds the private
//! `spool_files` table and the `message_attachments` table (F-028); schema 9
//! adds `upload_progress` and `message_attachments.download_offset` (F-029);
//! schema 10 adds `claim_leases` and `claim_effect_intents` (F-033); schema 11
//! adds `channels.detached_at` and `channels.cache_cleared_at` and rebuilds
//! `held_drafts` to accept the `channel_detached` reason (F-039); schema 12 adds
//! `sync_quarantine` and lets a regression transaction lower a channel's
//! generation (F-042); schema 13 adds local cache-trim markers, `remote_seq`
//! and `local_trims` (F-045); schema 14 rebuilds `held_drafts` to accept the
//! `thread_retired` reason and adds `channels.retirement_applied_revision`
//! (F-047); schema 15 adds the owner-approved local retention policy and its
//! content-free audit (F-048); schema 16 adds the opt-in per-binding wake
//! settings and the content-free wake stage records (F-051); schema 17 adds
//! the legacy share attachment, ingest dedup map and publish queue (F-054);
//! schema 18 adds the idempotent legacy history import batches and provenance
//! records (F-055); schema 19 adds the cutover state machine and its
//! content-free quarantine (F-056); schema 20 indexes the event that published
//! each message (PQ-021); schema 21 tracks the draining of a stopped channel;
//! schema 22 indexes open leases and effects; schema 23 records local task memory;
//! schema 24 adds task checkout references and brief proposals.
//! Schema 25 adds local task archive and removal state and personal preferences.
//! Unknown future versions, nonempty unversioned databases and incomplete
//! journals are refused before any migration runs. Each migration is one
//! transaction, so a failure leaves the previous version intact.

use rusqlite::{Connection, OpenFlags};
use std::fmt;
use std::path::{Path, PathBuf};

pub const SCHEMA_VERSION: i64 = 34;

const MIGRATIONS: &[(i64, &str)] = &[
    (1, include_str!("schema.sql")),
    (2, include_str!("schema_002.sql")),
    (3, include_str!("schema_003.sql")),
    (4, include_str!("schema_004.sql")),
    (5, include_str!("schema_005.sql")),
    (6, include_str!("schema_006.sql")),
    (7, include_str!("schema_007.sql")),
    (8, include_str!("schema_008.sql")),
    (9, include_str!("schema_009.sql")),
    (10, include_str!("schema_010.sql")),
    (11, include_str!("schema_011.sql")),
    (12, include_str!("schema_012.sql")),
    (13, include_str!("schema_013.sql")),
    (14, include_str!("schema_014.sql")),
    (15, include_str!("schema_015.sql")),
    (16, include_str!("schema_016.sql")),
    (17, include_str!("schema_017.sql")),
    (18, include_str!("schema_018.sql")),
    (19, include_str!("schema_019.sql")),
    (20, include_str!("schema_020.sql")),
    (21, include_str!("schema_021.sql")),
    (22, include_str!("schema_022.sql")),
    (23, include_str!("schema_023.sql")),
    (24, include_str!("schema_024.sql")),
    (25, include_str!("schema_025.sql")),
    (26, include_str!("schema_026.sql")),
    (27, include_str!("schema_027.sql")),
    (28, include_str!("schema_028.sql")),
    (29, include_str!("schema_029.sql")),
    (30, include_str!("schema_030.sql")),
    (31, include_str!("schema_031.sql")),
    (32, include_str!("schema_032.sql")),
    (33, include_str!("schema_033.sql")),
    (34, include_str!("schema_034.sql")),
];

#[derive(Debug)]
pub enum JournalError {
    Sqlite(rusqlite::Error),
    UnsupportedSchema { found: i64, supported: i64 },
    InvalidSchema { found: i64 },
    UnversionedNonEmpty,
    IncompleteSchema { missing: Vec<&'static str> },
}

impl fmt::Display for JournalError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Sqlite(error) => write!(formatter, "journal database error: {error}"),
            Self::UnsupportedSchema { found, supported } => write!(
                formatter,
                "unsupported journal schema {found}; this build supports schema {supported}"
            ),
            Self::InvalidSchema { found } => {
                write!(formatter, "invalid journal schema version {found}")
            }
            Self::UnversionedNonEmpty => write!(
                formatter,
                "refusing to initialise a nonempty database without a Postquay schema"
            ),
            Self::IncompleteSchema { missing } => write!(
                formatter,
                "incomplete journal schema; missing: {}",
                missing.join(", ")
            ),
        }
    }
}

impl std::error::Error for JournalError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Sqlite(error) => Some(error),
            Self::UnsupportedSchema { .. }
            | Self::InvalidSchema { .. }
            | Self::UnversionedNonEmpty
            | Self::IncompleteSchema { .. } => None,
        }
    }
}

impl From<rusqlite::Error> for JournalError {
    fn from(error: rusqlite::Error) -> Self {
        Self::Sqlite(error)
    }
}

pub struct Journal {
    connection: Connection,
}

impl Journal {
    /// Open a journal, install every pending migration on a blank or older
    /// database and refuse any schema version newer than this build.
    pub fn open(path: impl AsRef<Path>) -> Result<Self, JournalError> {
        let path = path.as_ref();
        let mut connection = Connection::open(path)?;
        secure_journal_file(path);
        let version = read_schema_version(&connection)?;
        validate(&connection, version)?;
        configure(&connection)?;
        migrate(&mut connection, version)?;
        validate(&connection, SCHEMA_VERSION)?;
        Ok(Self { connection })
    }

    /// Open a disposable in-memory journal for tests and diagnostics.
    #[allow(dead_code)]
    pub fn open_in_memory() -> Result<Self, JournalError> {
        let mut connection = Connection::open_in_memory()?;
        configure(&connection)?;
        migrate(&mut connection, 0)?;
        validate(&connection, SCHEMA_VERSION)?;
        Ok(Self { connection })
    }

    #[allow(dead_code)]
    pub fn connection(&self) -> &Connection {
        &self.connection
    }

    #[allow(dead_code)]
    pub fn connection_mut(&mut self) -> &mut Connection {
        &mut self.connection
    }

    pub fn schema_version(&self) -> rusqlite::Result<i64> {
        read_schema_version(&self.connection)
    }
}

/// A bounded, content-free diagnosis of one journal file (F-059).
///
/// The file is opened `SQLITE_OPEN_READ_ONLY` and marked `query_only`: the
/// diagnosis never migrates, repairs or writes a row. The schema object list
/// for the reported version is validated without applying a migration, and a
/// transient `-shm` created by a WAL read is accepted and reported through
/// `wal_present`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JournalDiagnosis {
    pub version: i64,
    pub supported: bool,
    pub objects: usize,
    pub complete: bool,
    pub missing: Vec<&'static str>,
    pub quick_check: String,
    pub wal_present: bool,
}

/// Read-only diagnosis of a journal. A newer schema, an unversioned nonempty
/// database or an invalid version is refused; every other outcome is reported.
pub fn diagnose(path: impl AsRef<Path>) -> Result<JournalDiagnosis, JournalError> {
    let path = path.as_ref();
    let connection = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    // A running service may hold the writer lock for a short transaction; a
    // diagnosis waits briefly instead of reporting a false journal failure.
    let _ = connection.busy_timeout(std::time::Duration::from_secs(5));
    let _ = connection.pragma_update(None, "query_only", true);
    let version = read_schema_version(&connection)?;
    if version > SCHEMA_VERSION {
        return Err(JournalError::UnsupportedSchema {
            found: version,
            supported: SCHEMA_VERSION,
        });
    }
    if version == 0 {
        return Err(if is_nonempty(&connection)? {
            JournalError::UnversionedNonEmpty
        } else {
            JournalError::InvalidSchema { found: version }
        });
    }
    let supported = version == SCHEMA_VERSION;
    let (complete, missing) = match validate(&connection, version) {
        Ok(()) => (true, Vec::new()),
        Err(JournalError::IncompleteSchema { missing }) => (false, missing),
        Err(error) => return Err(error),
    };
    let objects: i64 = connection.query_row(
        "SELECT count(*) FROM sqlite_master WHERE name NOT LIKE 'sqlite_%'",
        [],
        |row| row.get(0),
    )?;
    let quick_check: String = connection.query_row("PRAGMA quick_check", [], |row| row.get(0))?;
    Ok(JournalDiagnosis {
        version,
        supported,
        objects: objects.max(0) as usize,
        complete,
        missing,
        quick_check,
        wal_present: sidecar_present(path, "-wal"),
    })
}

fn sidecar_present(path: &Path, suffix: &str) -> bool {
    let mut name = path.as_os_str().to_owned();
    name.push(suffix);
    PathBuf::from(name).exists()
}

/// The local journal carries message bodies, so the file is owner-only (0600).
/// The service creates it inside an owner-only state directory; this closes the
/// gap left by SQLite's default mode (F-059).
#[cfg(unix)]
fn secure_journal_file(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    if let Ok(metadata) = std::fs::symlink_metadata(path)
        && metadata.file_type().is_file()
        && metadata.permissions().mode() & 0o777 != 0o600
    {
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
    }
}

#[cfg(not(unix))]
fn secure_journal_file(_path: &Path) {}

const V1_TABLES: &[&str] = &[
    "channels",
    "agents",
    "memberships",
    "bindings",
    "events",
    "messages",
    "outbox",
];

const V1_TRIGGERS: &[&str] = &["channels_immutable_id", "channels_generation_monotonic"];

const V2_TABLES: &[&str] = &["profiles"];

const V3_CHANNEL_COLUMNS: &[&str] = &[
    "profile_id",
    "remote_channel_id",
    "remote_operation_id",
    "remote_agent_name",
    "remote_visibility",
];
const V3_MEMBERSHIP_COLUMNS: &[&str] = &["visible_from_seq"];
const V3_INDEXES: &[&str] = &[
    "channels_scoped_name",
    "channels_remote_id",
    "channels_by_profile",
];

const V4_MESSAGE_COLUMNS: &[&str] = &[
    "actor_agent_name",
    "actor_account_id",
    "actor_username",
    "actor_device_id",
    "actor_hostname",
    "actor_session_id",
];

const V5_OUTBOX_COLUMNS: &[&str] = &["remote_seq"];

const V6_MEMBERSHIP_COLUMNS: &[&str] = &["origin"];
const V6_CURSOR_COLUMNS: &[&str] = &["snapshot_generation"];
const V6_TABLES: &[&str] = &["sync_cursors"];

const V7_OUTBOX_COLUMNS: &[&str] = &["allow_queue", "queued_at", "uncertain_since", "payload"];
const V7_TABLES: &[&str] = &["held_drafts"];
const V7_INDEXES: &[&str] = &["held_drafts_by_channel"];

const V8_TABLES: &[&str] = &["spool_files", "message_attachments"];
const V8_SPOOL_COLUMNS: &[&str] = &[
    "spool_id",
    "channel_id",
    "profile_id",
    "name",
    "size_bytes",
    "sha256",
    "state",
    "created_at",
    "staged_at",
];
const V8_ATTACHMENT_COLUMNS: &[&str] = &[
    "attachment_index",
    "origin",
    "name",
    "size_bytes",
    "sha256",
    "spool_id",
    "blob_id",
    "cache_path",
    "verification_state",
    "error",
    "verified_at",
    "created_at",
];
const V8_INDEXES: &[&str] = &["spool_by_scope"];

const V9_TABLES: &[&str] = &["upload_progress"];
const V9_UPLOAD_COLUMNS: &[&str] = &[
    "upload_id",
    "spool_id",
    "name",
    "size_bytes",
    "sha256",
    "offset",
    "state",
    "expires_at",
    "updated_at",
];
const V9_ATTACHMENT_COLUMNS: &[&str] = &["download_offset"];
const V9_INDEXES: &[&str] = &["upload_progress_by_operation"];

const V10_TABLES: &[&str] = &["claim_leases", "claim_effect_intents"];
const V10_LEASE_COLUMNS: &[&str] = &[
    "lease_id",
    "channel_id",
    "message_id",
    "fencing",
    "agent_id",
    "session_id",
    "device_id",
    "state",
    "expires_at",
    "renewed_at",
    "created_at",
];
const V10_EFFECT_COLUMNS: &[&str] = &[
    "effect_id",
    "lease_id",
    "channel_id",
    "message_id",
    "phase",
    "effect_ref",
    "resolution",
    "created_at",
    "updated_at",
];
const V10_INDEXES: &[&str] = &[
    "claim_leases_by_channel",
    "claim_leases_by_message",
    "claim_effect_intents_by_message",
];

const V11_CHANNEL_COLUMNS: &[&str] = &["detached_at", "cache_cleared_at"];
const V11_INDEXES: &[&str] = &["held_drafts_by_channel"];
const V12_TABLES: &[&str] = &["sync_quarantine"];
const V12_INDEXES: &[&str] = &["sync_quarantine_by_channel"];
const V13_MESSAGE_COLUMNS: &[&str] = &["remote_seq", "evicted_at", "eviction_reason"];
const V13_CHANNEL_COLUMNS: &[&str] = &["retention_revision"];
const V13_TABLES: &[&str] = &["local_trims"];
const V13_INDEXES: &[&str] = &["local_trims_by_channel"];
const V14_CHANNEL_COLUMNS: &[&str] = &["retirement_applied_revision"];
const V14_INDEXES: &[&str] = &["held_drafts_by_channel"];
const V15_TABLES: &[&str] = &["retention_policies", "retention_policy_audit"];
const V15_INDEXES: &[&str] = &["retention_policy_audit_by_channel"];
const V16_TABLES: &[&str] = &["wake_settings", "wake_records"];
const V16_SETTINGS_COLUMNS: &[&str] = &[
    "binding_id",
    "channel_id",
    "agent_id",
    "enabled",
    "host",
    "launcher_program",
    "launcher_args_json",
    "coalesce_seconds",
    "rate_limit_per_hour",
    "max_runtime_seconds",
    "verified_at",
    "last_wake_at",
    "updated_at",
];
const V16_RECORD_COLUMNS: &[&str] = &[
    "channel_id",
    "message_id",
    "agent_id",
    "binding_id",
    "received_at",
    "notified_at",
    "wake_requested_at",
    "session_started_at",
    "claimed_at",
    "handled_at",
    "wake_outcome",
    "failure_class",
    "coalesced",
    "updated_at",
];
const V16_INDEXES: &[&str] = &["wake_records_by_binding", "wake_records_by_channel"];
const V17_TABLES: &[&str] = &["legacy_attachments", "legacy_ingest", "legacy_publish"];
const V17_ATTACHMENT_COLUMNS: &[&str] = &[
    "channel_id",
    "share_root",
    "role",
    "role_map_json",
    "legacy_channel_id",
    "protocol_version",
    "poll_interval_ms",
    "state",
    "freeze_reason",
    "attached_at",
    "last_scan_at",
    "last_publish_at",
    "last_error",
    "updated_at",
];
const V17_INGEST_COLUMNS: &[&str] = &[
    "channel_id",
    "legacy_message_id",
    "message_id",
    "sender_role",
    "manifest_digest",
    "ingested_at",
];
const V17_PUBLISH_COLUMNS: &[&str] = &[
    "channel_id",
    "message_id",
    "state",
    "attempts",
    "last_error",
    "created_at",
    "updated_at",
    "published_at",
];
const V17_INDEXES: &[&str] = &["legacy_publish_by_state"];
const V18_TABLES: &[&str] = &["legacy_import_batches", "legacy_import_messages"];
const V18_BATCH_COLUMNS: &[&str] = &[
    "batch_id",
    "channel_id",
    "legacy_channel_id",
    "share_root",
    "role_map_json",
    "state",
    "started_at",
    "finished_at",
    "message_count",
    "attachment_count",
    "bytes",
    "unresolved_count",
    "honoured_retirements",
    "ordered_digest",
    "has_more",
    "last_error",
];
const V18_MESSAGE_COLUMNS: &[&str] = &[
    "channel_id",
    "legacy_message_id",
    "message_id",
    "thread_id",
    "parent_id",
    "sender_role",
    "recipient_role",
    "legacy_created_at",
    "manifest_digest",
    "manifest_json",
    "batch_id",
    "imported_at",
];
const V18_INDEXES: &[&str] = &["legacy_import_messages_by_batch"];
const V19_TABLES: &[&str] = &["legacy_cutovers", "legacy_quarantine"];
const V19_CUTOVER_COLUMNS: &[&str] = &[
    "cutover_id",
    "channel_id",
    "legacy_channel_id",
    "share_root",
    "role",
    "role_map_json",
    "state",
    "plan_at",
    "plan_message_count",
    "plan_ordered_digest",
    "freeze_at",
    "freeze_message_count",
    "freeze_ordered_digest",
    "delta_batch_id",
    "parity_at",
    "parity_report_json",
    "activated_at",
    "rolled_back_at",
    "rollback_export_dir",
    "rollback_report_json",
    "rollback_reason",
    "updated_at",
];
const V19_QUARANTINE_COLUMNS: &[&str] = &[
    "cutover_id",
    "item_id",
    "item_kind",
    "reason",
    "detail_json",
    "recorded_at",
];
const V19_INDEXES: &[&str] = &["legacy_cutover_one_open"];

const V20_OUTBOX_COLUMNS: &[&str] = &["may_have_arrived"];
const V20_SHARE_COLUMNS: &[&str] = &["share_channel_id"];
const V22_INDEXES: &[&str] = &[
    "claim_leases_active",
    "claim_effects_open_by_lease",
    "claim_effects_uncertain",
];
const V20_INDEXES: &[&str] = &[
    "events_by_message",
    "messages_by_sender",
    "outbox_by_operation",
];
const V20_TRIGGERS: &[&str] = &[
    "message_after_its_event",
    "event_after_its_message",
    "event_leaves_its_message",
];

fn validate(connection: &Connection, version: i64) -> Result<(), JournalError> {
    if version < 0 {
        return Err(JournalError::InvalidSchema { found: version });
    }
    if version > SCHEMA_VERSION {
        return Err(JournalError::UnsupportedSchema {
            found: version,
            supported: SCHEMA_VERSION,
        });
    }
    if version == 0 {
        if is_nonempty(connection)? {
            return Err(JournalError::UnversionedNonEmpty);
        }
        return Ok(());
    }

    let mut required: Vec<&'static str> = V1_TABLES.to_vec();
    if version >= 2 {
        required.extend_from_slice(V2_TABLES);
    }
    if version >= 6 {
        required.extend_from_slice(V6_TABLES);
    }
    if version >= 7 {
        required.extend_from_slice(V7_TABLES);
    }
    if version >= 8 {
        required.extend_from_slice(V8_TABLES);
    }
    if version >= 9 {
        required.extend_from_slice(V9_TABLES);
    }
    if version >= 10 {
        required.extend_from_slice(V10_TABLES);
    }
    if version >= 12 {
        required.extend_from_slice(V12_TABLES);
    }
    if version >= 13 {
        required.extend_from_slice(V13_TABLES);
    }
    if version >= 15 {
        required.extend_from_slice(V15_TABLES);
    }
    if version >= 16 {
        required.extend_from_slice(V16_TABLES);
    }
    if version >= 17 {
        required.extend_from_slice(V17_TABLES);
    }
    if version >= 18 {
        required.extend_from_slice(V18_TABLES);
    }
    if version >= 19 {
        required.extend_from_slice(V19_TABLES);
    }
    let mut missing = missing_schema_objects(connection, &required)?;
    if version >= 3 {
        missing.extend(missing_columns(connection, "channels", V3_CHANNEL_COLUMNS)?);
        missing.extend(missing_columns(
            connection,
            "memberships",
            V3_MEMBERSHIP_COLUMNS,
        )?);
        for index in V3_INDEXES {
            if !object_exists(connection, "index", index)? {
                missing.push(*index);
            }
        }
    }
    if version >= 4 {
        missing.extend(missing_columns(connection, "messages", V4_MESSAGE_COLUMNS)?);
    }
    if version >= 5 {
        missing.extend(missing_columns(connection, "outbox", V5_OUTBOX_COLUMNS)?);
    }
    if version >= 6 {
        missing.extend(missing_columns(
            connection,
            "memberships",
            V6_MEMBERSHIP_COLUMNS,
        )?);
        missing.extend(missing_columns(
            connection,
            "sync_cursors",
            V6_CURSOR_COLUMNS,
        )?);
    }
    if version >= 7 {
        missing.extend(missing_columns(connection, "outbox", V7_OUTBOX_COLUMNS)?);
        for index in V7_INDEXES {
            if !object_exists(connection, "index", index)? {
                missing.push(*index);
            }
        }
    }
    if version >= 8 {
        missing.extend(missing_columns(
            connection,
            "spool_files",
            V8_SPOOL_COLUMNS,
        )?);
        missing.extend(missing_columns(
            connection,
            "message_attachments",
            V8_ATTACHMENT_COLUMNS,
        )?);
        for index in V8_INDEXES {
            if !object_exists(connection, "index", index)? {
                missing.push(*index);
            }
        }
    }
    if version >= 9 {
        missing.extend(missing_columns(
            connection,
            "upload_progress",
            V9_UPLOAD_COLUMNS,
        )?);
        missing.extend(missing_columns(
            connection,
            "message_attachments",
            V9_ATTACHMENT_COLUMNS,
        )?);
        for index in V9_INDEXES {
            if !object_exists(connection, "index", index)? {
                missing.push(*index);
            }
        }
    }
    if version >= 10 {
        missing.extend(missing_columns(
            connection,
            "claim_leases",
            V10_LEASE_COLUMNS,
        )?);
        missing.extend(missing_columns(
            connection,
            "claim_effect_intents",
            V10_EFFECT_COLUMNS,
        )?);
        for index in V10_INDEXES {
            if !object_exists(connection, "index", index)? {
                missing.push(*index);
            }
        }
    }
    if version >= 11 {
        missing.extend(missing_columns(
            connection,
            "channels",
            V11_CHANNEL_COLUMNS,
        )?);
        for index in V11_INDEXES {
            if !object_exists(connection, "index", index)? {
                missing.push(*index);
            }
        }
    }
    if version >= 12 {
        for index in V12_INDEXES {
            if !object_exists(connection, "index", index)? {
                missing.push(*index);
            }
        }
    }
    if version >= 13 {
        missing.extend(missing_columns(
            connection,
            "messages",
            V13_MESSAGE_COLUMNS,
        )?);
        missing.extend(missing_columns(
            connection,
            "channels",
            V13_CHANNEL_COLUMNS,
        )?);
        for index in V13_INDEXES {
            if !object_exists(connection, "index", index)? {
                missing.push(*index);
            }
        }
    }
    if version >= 14 {
        missing.extend(missing_columns(
            connection,
            "channels",
            V14_CHANNEL_COLUMNS,
        )?);
        for index in V14_INDEXES {
            if !object_exists(connection, "index", index)? {
                missing.push(*index);
            }
        }
    }
    if version >= 15 {
        for index in V15_INDEXES {
            if !object_exists(connection, "index", index)? {
                missing.push(*index);
            }
        }
    }
    if version >= 16 {
        missing.extend(missing_columns(
            connection,
            "wake_settings",
            V16_SETTINGS_COLUMNS,
        )?);
        missing.extend(missing_columns(
            connection,
            "wake_records",
            V16_RECORD_COLUMNS,
        )?);
        for index in V16_INDEXES {
            if !object_exists(connection, "index", index)? {
                missing.push(*index);
            }
        }
    }
    if version >= 17 {
        missing.extend(missing_columns(
            connection,
            "legacy_attachments",
            V17_ATTACHMENT_COLUMNS,
        )?);
        missing.extend(missing_columns(
            connection,
            "legacy_ingest",
            V17_INGEST_COLUMNS,
        )?);
        missing.extend(missing_columns(
            connection,
            "legacy_publish",
            V17_PUBLISH_COLUMNS,
        )?);
        for index in V17_INDEXES {
            if !object_exists(connection, "index", index)? {
                missing.push(*index);
            }
        }
    }
    if version >= 18 {
        missing.extend(missing_columns(
            connection,
            "legacy_import_batches",
            V18_BATCH_COLUMNS,
        )?);
        missing.extend(missing_columns(
            connection,
            "legacy_import_messages",
            V18_MESSAGE_COLUMNS,
        )?);
        for index in V18_INDEXES {
            if !object_exists(connection, "index", index)? {
                missing.push(*index);
            }
        }
    }
    if version >= 19 {
        missing.extend(missing_columns(
            connection,
            "legacy_cutovers",
            V19_CUTOVER_COLUMNS,
        )?);
        missing.extend(missing_columns(
            connection,
            "legacy_quarantine",
            V19_QUARANTINE_COLUMNS,
        )?);
        for index in V19_INDEXES {
            if !object_exists(connection, "index", index)? {
                missing.push(*index);
            }
        }
    }
    if version >= 20 {
        missing.extend(missing_columns(
            connection,
            "messages",
            &["event_sequence"],
        )?);
        missing.extend(missing_columns(connection, "outbox", V20_OUTBOX_COLUMNS)?);
        for table in ["held_drafts", "sync_quarantine"] {
            missing.extend(missing_columns(connection, table, V20_OUTBOX_COLUMNS)?);
        }
        for table in ["legacy_ingest", "legacy_publish"] {
            missing.extend(missing_columns(connection, table, V20_SHARE_COLUMNS)?);
        }
        for index in V20_INDEXES {
            if !object_exists(connection, "index", index)? {
                missing.push(*index);
            }
        }
        for trigger in V20_TRIGGERS {
            if !object_exists(connection, "trigger", trigger)? {
                missing.push(*trigger);
            }
        }
    }
    if version >= 21 {
        missing.extend(missing_columns(
            connection,
            "sync_cursors",
            &["drain_pending"],
        )?);
    }
    if version >= 22 {
        for index in V22_INDEXES {
            if !object_exists(connection, "index", index)? {
                missing.push(*index);
            }
        }
    }
    if version >= 23 {
        for table in ["tasks", "task_events"] {
            if !object_exists(connection, "table", table)? {
                missing.push(table);
            }
        }
        if !object_exists(connection, "index", "task_events_by_task")? {
            missing.push("task_events_by_task");
        }
    }
    if version >= 24 {
        missing.extend(missing_columns(
            connection,
            "task_events",
            &["base_commit", "checkout_dirty", "path_references"],
        )?);
        if !object_exists(connection, "table", "task_brief_edits")? {
            missing.push("task_brief_edits");
        }
        if !object_exists(connection, "index", "task_brief_edits_by_task")? {
            missing.push("task_brief_edits_by_task");
        }
    }
    if version >= 25 {
        missing.extend(missing_columns(
            connection,
            "tasks",
            &["archive_revision", "archived"],
        )?);
        for table in [
            "task_removals",
            "removed_task_operations",
            "personal_preferences",
        ] {
            if !object_exists(connection, "table", table)? {
                missing.push(table);
            }
        }
    }
    if version >= 26 && !object_exists(connection, "table", "task_publications")? {
        missing.push("task_publications");
    }
    if version >= 27 {
        missing.extend(missing_columns(
            connection,
            "task_publications",
            &["retry_after"],
        )?);
        for table in [
            "shared_task_cursors",
            "shared_task_received",
            "shared_task_outbox",
        ] {
            if !object_exists(connection, "table", table)? {
                missing.push(table);
            }
        }
        if !object_exists(connection, "index", "shared_task_outbox_pending")? {
            missing.push("shared_task_outbox_pending");
        }
    }
    if version >= 29 {
        for &(table, columns) in crate::review::SCHEMA_COLUMNS {
            if !object_exists(connection, "table", table)? {
                missing.push(table);
            } else {
                missing.extend(missing_columns(connection, table, columns)?);
            }
        }
        for index in [
            "review_threads_requester",
            "review_threads_reviewer",
            "review_events_by_pass",
        ] {
            if !object_exists(connection, "index", index)? {
                missing.push(index);
            }
        }
    }
    if version >= 28 {
        missing.extend(missing_columns(
            connection,
            "shared_task_cursors",
            &["archived"],
        )?);
        if !object_exists(connection, "table", "shared_task_retirement_local")? {
            missing.push("shared_task_retirement_local");
        }
    }
    if version >= 31 {
        missing.extend(missing_columns(
            connection,
            "review_passes",
            &["carried_findings_json"],
        )?);
        for &index in crate::review::PASS_WINDOW_INDEXES {
            if !object_exists(connection, "index", index)? {
                missing.push(index);
            }
        }
    }
    if version >= 34 {
        if !object_exists(connection, "table", "channel_content_policy_snapshots")? {
            missing.push("channel_content_policy_snapshots");
        }
        if !object_exists(connection, "trigger", "content_policy_sign_in_changed")? {
            missing.push("content_policy_sign_in_changed");
        }
    }
    if version >= 33 {
        if !object_exists(connection, "table", "fleet_snapshots")? {
            missing.push("fleet_snapshots");
        }
        if !object_exists(connection, "trigger", "fleet_snapshot_sign_in_changed")? {
            missing.push("fleet_snapshot_sign_in_changed");
        }
    }
    if version >= 32 {
        missing.extend(missing_columns(
            connection,
            "task_publications",
            &["preview_digest", "source_binding_id"],
        )?);
    }
    if version >= 30 {
        missing.extend(missing_columns(
            connection,
            "shared_task_cursors",
            &["coverage_through", "coverage_complete"],
        )?);
        for table in ["claim_leases", "claim_effect_intents"] {
            missing.extend(missing_columns(
                connection,
                table,
                &["recovery_seen_epoch"],
            )?);
        }
        if !object_exists(connection, "table", "claim_recovery_epoch")? {
            missing.push("claim_recovery_epoch");
        }
        for trigger in [
            "claim_leases_recovery_insert",
            "claim_leases_recovery_update",
            "claim_effects_recovery_insert",
            "claim_effects_recovery_update",
        ] {
            if !object_exists(connection, "trigger", trigger)? {
                missing.push(trigger);
            }
        }
        for index in [
            "claim_leases_recovery_order",
            "claim_effects_recovery_order",
        ] {
            if !object_exists(connection, "index", index)? {
                missing.push(index);
            }
        }
    }
    if !missing.is_empty() {
        return Err(JournalError::IncompleteSchema { missing });
    }
    Ok(())
}

fn is_nonempty(connection: &Connection) -> rusqlite::Result<bool> {
    let objects: i64 =
        connection.query_row("SELECT count(*) FROM sqlite_master", [], |row| row.get(0))?;
    if objects > 0 {
        return Ok(true);
    }
    let application_id: i64 =
        connection.query_row("PRAGMA application_id", [], |row| row.get(0))?;
    Ok(application_id != 0)
}

fn missing_schema_objects(
    connection: &Connection,
    tables: &[&'static str],
) -> rusqlite::Result<Vec<&'static str>> {
    let mut missing = Vec::new();
    for table in tables {
        if !object_exists(connection, "table", table)? {
            missing.push(*table);
        }
    }
    for trigger in V1_TRIGGERS {
        if !object_exists(connection, "trigger", trigger)? {
            missing.push(*trigger);
        }
    }
    Ok(missing)
}

fn missing_columns(
    connection: &Connection,
    table: &'static str,
    expected: &[&'static str],
) -> rusqlite::Result<Vec<&'static str>> {
    let mut statement = connection.prepare(&format!("PRAGMA table_info({table})"))?;
    let names = statement
        .query_map([], |row| row.get::<_, String>(1))?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(expected
        .iter()
        .filter(|column| !names.iter().any(|name| name == *column))
        .copied()
        .collect())
}

fn object_exists(connection: &Connection, kind: &str, name: &str) -> rusqlite::Result<bool> {
    connection.query_row(
        "SELECT EXISTS(
             SELECT 1 FROM sqlite_master WHERE type = ?1 AND name = ?2
         )",
        rusqlite::params![kind, name],
        |row| row.get(0),
    )
}

fn configure(connection: &Connection) -> rusqlite::Result<()> {
    connection.execute_batch(
        "PRAGMA journal_mode = WAL;
         PRAGMA foreign_keys = ON;
         PRAGMA busy_timeout = 5000;
         CREATE TEMP TABLE claim_recovery_runtime (
             singleton INTEGER PRIMARY KEY CHECK (singleton = 1),
             epoch INTEGER NOT NULL CHECK (epoch >= 0)
         ) STRICT;
         INSERT INTO temp.claim_recovery_runtime VALUES (1, 0);",
    )
}

fn read_schema_version(connection: &Connection) -> rusqlite::Result<i64> {
    connection.query_row("PRAGMA user_version", [], |row| row.get(0))
}

/// Apply every migration newer than `from`, each inside its own transaction.
fn migrate(connection: &mut Connection, from: i64) -> rusqlite::Result<()> {
    for (target, sql) in MIGRATIONS {
        if *target > from {
            apply_migration(connection, *target, sql)?;
        }
    }
    Ok(())
}

/// One migration in one transaction: schema objects and `user_version` commit
/// together or not at all.
fn apply_migration(connection: &mut Connection, version: i64, sql: &str) -> rusqlite::Result<()> {
    let transaction = connection.transaction()?;
    transaction.execute_batch(sql)?;
    transaction.pragma_update(None, "user_version", version)?;
    transaction.commit()
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::params;
    use std::path::PathBuf;
    use uuid::Uuid;

    const TIMESTAMP: &str = "2026-12-20T00:00:00Z";

    fn uuid() -> String {
        Uuid::new_v4().to_string()
    }

    fn temp_path() -> PathBuf {
        std::env::temp_dir().join(format!("postquay-journal-{}.sqlite", uuid()))
    }

    fn cleanup(path: &Path) {
        let _ = std::fs::remove_file(path);
        for suffix in ["-wal", "-shm"] {
            let mut name = path.as_os_str().to_owned();
            name.push(suffix);
            let _ = std::fs::remove_file(PathBuf::from(name));
        }
    }

    fn count(connection: &Connection, table: &str) -> i64 {
        connection
            .query_row(&format!("SELECT count(*) FROM {table}"), [], |row| {
                row.get(0)
            })
            .expect("count rows")
    }

    fn table_count(connection: &Connection) -> i64 {
        connection
            .query_row(
                "SELECT count(*) FROM sqlite_master
                 WHERE type = 'table' AND name NOT LIKE 'sqlite_%'",
                [],
                |row| row.get(0),
            )
            .expect("count tables")
    }

    fn journal_mode(connection: &Connection) -> String {
        connection
            .query_row("PRAGMA journal_mode", [], |row| row.get(0))
            .expect("journal mode")
    }

    fn insert_channel(
        connection: &Connection,
        channel_id: &str,
        name: &str,
    ) -> rusqlite::Result<()> {
        connection.execute(
            "INSERT INTO channels
             (channel_id, generation, name, desired_state, observed_state,
              policy_revision, created_at, updated_at)
             VALUES (?1, 1, ?2, 'running', 'running', 0, ?3, ?3)",
            params![channel_id, name, TIMESTAMP],
        )?;
        Ok(())
    }

    fn insert_agent(connection: &Connection, agent_id: &str, name: &str) -> rusqlite::Result<()> {
        connection.execute(
            "INSERT INTO agents (agent_id, display_name, created_at)
             VALUES (?1, ?2, ?3)",
            params![agent_id, name, TIMESTAMP],
        )?;
        Ok(())
    }

    fn insert_membership(
        connection: &Connection,
        channel_id: &str,
        agent_id: &str,
        name: &str,
    ) -> rusqlite::Result<()> {
        connection.execute(
            "INSERT INTO memberships (channel_id, agent_id, display_name, joined_at)
             VALUES (?1, ?2, ?3, ?4)",
            params![channel_id, agent_id, name, TIMESTAMP],
        )?;
        Ok(())
    }

    fn insert_binding(
        connection: &Connection,
        binding_id: &str,
        channel_id: &str,
        agent_id: &str,
        root: &str,
    ) -> rusqlite::Result<()> {
        connection.execute(
            "INSERT INTO bindings
             (binding_id, channel_id, agent_id, canonical_root, enabled, created_at)
             VALUES (?1, ?2, ?3, ?4, 1, ?5)",
            params![binding_id, channel_id, agent_id, root, TIMESTAMP],
        )?;
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn insert_message(
        connection: &Connection,
        channel_id: &str,
        message_id: &str,
        thread_id: &str,
        parent_id: Option<&str>,
        sender: &str,
        recipient: Option<&str>,
        kind: &str,
    ) -> rusqlite::Result<()> {
        connection.execute(
            "INSERT INTO messages
             (channel_id, message_id, thread_id, parent_id, sender_agent_id,
              recipient_agent_id, kind, requires_response, subject, body, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 0, 'Subject', 'Body', ?8)",
            params![
                channel_id, message_id, thread_id, parent_id, sender, recipient, kind, TIMESTAMP
            ],
        )?;
        Ok(())
    }

    fn insert_outbox(
        connection: &Connection,
        channel_id: &str,
        sender: &str,
        operation_id: &str,
        message_id: &str,
    ) -> rusqlite::Result<()> {
        connection.execute(
            "INSERT INTO outbox
             (channel_id, sender_agent_id, operation_id, message_id, generation,
              digest, staged_files, state, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, 1, 'sha256', '[]', 'queued', ?5, ?5)",
            params![channel_id, sender, operation_id, message_id, TIMESTAMP],
        )?;
        Ok(())
    }

    fn seed_channel(connection: &Connection, channel_id: &str, sender: &str, recipient: &str) {
        insert_channel(connection, channel_id, "cleanroom").unwrap();
        insert_agent(connection, sender, "infra").unwrap();
        insert_agent(connection, recipient, "owner").unwrap();
        insert_membership(connection, channel_id, sender, "infra").unwrap();
        insert_membership(connection, channel_id, recipient, "owner").unwrap();
    }

    #[test]
    fn migrates_blank_database_and_reopens_twice() {
        let path = temp_path();
        {
            let journal = Journal::open(&path).expect("migrate blank database");
            assert_eq!(journal.schema_version().unwrap(), SCHEMA_VERSION);
            assert_eq!(
                journal
                    .connection()
                    .query_row("PRAGMA journal_mode", [], |row| row.get::<_, String>(0))
                    .unwrap(),
                "wal"
            );
            assert_eq!(
                journal
                    .connection()
                    .query_row("PRAGMA foreign_keys", [], |row| row.get::<_, i64>(0))
                    .unwrap(),
                1
            );
            assert_eq!(table_count(journal.connection()), 47);
        }
        for _ in 0..2 {
            let journal = Journal::open(&path).expect("reopen migrated database");
            assert_eq!(journal.schema_version().unwrap(), SCHEMA_VERSION);
            assert_eq!(table_count(journal.connection()), 47);
        }
        cleanup(&path);
    }

    #[test]
    fn refuses_unknown_future_schema() {
        let path = temp_path();
        {
            let connection = Connection::open(&path).unwrap();
            connection
                .pragma_update(None, "user_version", SCHEMA_VERSION + 1)
                .unwrap();
        }
        let error = match Journal::open(&path) {
            Ok(_) => panic!("future schema must be refused"),
            Err(error) => error,
        };
        match error {
            JournalError::UnsupportedSchema { found, supported } => {
                assert_eq!(found, SCHEMA_VERSION + 1);
                assert_eq!(supported, SCHEMA_VERSION);
            }
            other => panic!("unexpected error: {other}"),
        }
        {
            let connection = Connection::open(&path).unwrap();
            assert_eq!(
                read_schema_version(&connection).unwrap(),
                SCHEMA_VERSION + 1
            );
            assert_eq!(table_count(&connection), 0);
        }
        cleanup(&path);
    }

    #[test]
    fn refuses_unversioned_nonempty_database_without_touching_it() {
        let path = temp_path();
        {
            let connection = Connection::open(&path).unwrap();
            connection
                .execute_batch("PRAGMA journal_mode = DELETE;")
                .unwrap();
            connection
                .pragma_update(None, "application_id", 4242)
                .unwrap();
            connection
                .execute("CREATE TABLE unrelated (value TEXT NOT NULL)", [])
                .unwrap();
            connection
                .execute("INSERT INTO unrelated (value) VALUES ('keep')", [])
                .unwrap();
        }

        let error = match Journal::open(&path) {
            Ok(_) => panic!("nonempty unversioned database must be refused"),
            Err(error) => error,
        };
        match error {
            JournalError::UnversionedNonEmpty => {}
            other => panic!("unexpected error: {other}"),
        }

        {
            let connection = Connection::open(&path).unwrap();
            assert_eq!(read_schema_version(&connection).unwrap(), 0);
            assert_eq!(
                connection
                    .query_row("PRAGMA application_id", [], |row| row.get::<_, i64>(0))
                    .unwrap(),
                4242
            );
            assert_eq!(journal_mode(&connection), "delete");
            assert_eq!(
                connection
                    .query_row("SELECT value FROM unrelated", [], |row| row
                        .get::<_, String>(0))
                    .unwrap(),
                "keep"
            );
            assert_eq!(
                connection
                    .query_row(
                        "SELECT count(*) FROM sqlite_master WHERE name = 'channels'",
                        [],
                        |row| row.get::<_, i64>(0),
                    )
                    .unwrap(),
                0
            );
        }
        cleanup(&path);
    }

    #[test]
    fn refuses_unversioned_database_with_sqlite_prefixed_table() {
        let path = temp_path();
        {
            let connection = Connection::open(&path).unwrap();
            connection
                .execute_batch("PRAGMA journal_mode = DELETE;")
                .unwrap();
            connection
                .execute("CREATE TABLE sqliteData (value TEXT NOT NULL)", [])
                .unwrap();
            connection
                .execute("INSERT INTO sqliteData (value) VALUES ('keep')", [])
                .unwrap();
            assert_eq!(
                connection
                    .query_row("PRAGMA application_id", [], |row| row.get::<_, i64>(0))
                    .unwrap(),
                0
            );
        }

        let error = match Journal::open(&path) {
            Ok(_) => panic!("sqlite-prefixed table must be refused"),
            Err(error) => error,
        };
        match error {
            JournalError::UnversionedNonEmpty => {}
            other => panic!("unexpected error: {other}"),
        }

        {
            let connection = Connection::open(&path).unwrap();
            assert_eq!(read_schema_version(&connection).unwrap(), 0);
            assert_eq!(
                connection
                    .query_row("PRAGMA application_id", [], |row| row.get::<_, i64>(0))
                    .unwrap(),
                0
            );
            assert_eq!(journal_mode(&connection), "delete");
            assert_eq!(
                connection
                    .query_row("SELECT value FROM sqliteData", [], |row| row
                        .get::<_, String>(0))
                    .unwrap(),
                "keep"
            );
            assert_eq!(
                connection
                    .query_row(
                        "SELECT count(*) FROM sqlite_master WHERE name = 'channels'",
                        [],
                        |row| row.get::<_, i64>(0),
                    )
                    .unwrap(),
                0
            );
        }
        cleanup(&path);
    }

    #[test]
    fn refuses_negative_schema_version_without_changing_the_database() {
        let path = temp_path();
        {
            let connection = Connection::open(&path).unwrap();
            connection
                .execute_batch("PRAGMA journal_mode = DELETE;")
                .unwrap();
            connection.pragma_update(None, "user_version", -1).unwrap();
        }

        let error = match Journal::open(&path) {
            Ok(_) => panic!("negative schema version must be refused"),
            Err(error) => error,
        };
        match error {
            JournalError::InvalidSchema { found } => assert_eq!(found, -1),
            other => panic!("unexpected error: {other}"),
        }

        {
            let connection = Connection::open(&path).unwrap();
            assert_eq!(read_schema_version(&connection).unwrap(), -1);
            assert_eq!(journal_mode(&connection), "delete");
            assert_eq!(table_count(&connection), 0);
        }
        cleanup(&path);
    }

    #[test]
    fn refuses_incomplete_version_one_schema_without_changing_the_database() {
        let path = temp_path();
        {
            let connection = Connection::open(&path).unwrap();
            connection
                .execute_batch("PRAGMA journal_mode = DELETE;")
                .unwrap();
            connection
                .execute("CREATE TABLE channels (channel_id TEXT PRIMARY KEY)", [])
                .unwrap();
            connection.pragma_update(None, "user_version", 1).unwrap();
        }

        let error = match Journal::open(&path) {
            Ok(_) => panic!("incomplete schema 1 must be refused"),
            Err(error) => error,
        };
        match error {
            JournalError::IncompleteSchema { missing } => {
                assert!(missing.contains(&"agents"));
                assert!(missing.contains(&"outbox"));
                assert!(!missing.contains(&"channels"));
            }
            other => panic!("unexpected error: {other}"),
        }

        {
            let connection = Connection::open(&path).unwrap();
            assert_eq!(read_schema_version(&connection).unwrap(), 1);
            assert_eq!(journal_mode(&connection), "delete");
            assert_eq!(table_count(&connection), 1);
        }
        cleanup(&path);
    }

    #[test]
    fn failed_transaction_leaves_no_partial_message() {
        let mut journal = Journal::open_in_memory().unwrap();
        let channel = uuid();
        let sender = uuid();
        let recipient = uuid();
        seed_channel(journal.connection(), &channel, &sender, &recipient);

        let message = uuid();
        {
            let connection = journal.connection_mut();
            let transaction = connection.transaction().unwrap();
            insert_message(
                &transaction,
                &channel,
                &message,
                &message,
                None,
                &sender,
                Some(&recipient),
                "question",
            )
            .unwrap();
            assert_eq!(count(&transaction, "messages"), 1);

            let failure = transaction.execute(
                "INSERT INTO events
                 (channel_id, sequence, event_id, kind, actor_agent_id, generation,
                  created_at, payload)
                 VALUES (?1, 0, ?2, 'message', ?3, 1, ?4, '{}')",
                params![channel, uuid(), sender, TIMESTAMP],
            );
            assert!(failure.is_err());
        }

        assert_eq!(count(journal.connection(), "messages"), 0);
        assert_eq!(count(journal.connection(), "events"), 0);
    }

    #[test]
    fn scopes_operations_and_threads_by_channel_and_sender() {
        let mut journal = Journal::open_in_memory().unwrap();
        let connection = journal.connection_mut();
        let alpha = uuid();
        let beta = uuid();
        let sender = uuid();
        let other = uuid();
        insert_channel(connection, &alpha, "alpha").unwrap();
        insert_channel(connection, &beta, "beta").unwrap();
        insert_agent(connection, &sender, "infra").unwrap();
        insert_agent(connection, &other, "owner").unwrap();
        insert_membership(connection, &alpha, &sender, "infra").unwrap();
        insert_membership(connection, &alpha, &other, "owner").unwrap();
        insert_membership(connection, &beta, &sender, "infra").unwrap();

        let operation = uuid();
        insert_outbox(connection, &alpha, &sender, &operation, &uuid()).unwrap();
        insert_outbox(connection, &alpha, &other, &operation, &uuid()).unwrap();
        insert_outbox(connection, &beta, &sender, &operation, &uuid()).unwrap();
        assert!(insert_outbox(connection, &alpha, &sender, &operation, &uuid()).is_err());

        let root = uuid();
        let second_root = uuid();
        insert_message(
            connection,
            &alpha,
            &root,
            &root,
            None,
            &sender,
            Some(&other),
            "question",
        )
        .unwrap();
        insert_message(
            connection,
            &alpha,
            &second_root,
            &second_root,
            None,
            &sender,
            Some(&other),
            "question",
        )
        .unwrap();

        let reply = uuid();
        insert_message(
            connection,
            &alpha,
            &reply,
            &root,
            Some(&root),
            &other,
            Some(&sender),
            "answer",
        )
        .unwrap();

        let crossed = uuid();
        assert!(
            insert_message(
                connection,
                &alpha,
                &crossed,
                &second_root,
                Some(&root),
                &other,
                None,
                "answer",
            )
            .is_err()
        );

        let foreign = uuid();
        assert!(
            insert_message(
                connection,
                &beta,
                &foreign,
                &root,
                Some(&root),
                &sender,
                None,
                "answer",
            )
            .is_err()
        );
    }

    #[test]
    fn allows_multiple_agents_and_shared_roots() {
        let mut journal = Journal::open_in_memory().unwrap();
        let connection = journal.connection_mut();
        let channel = uuid();
        let first = uuid();
        let second = uuid();
        insert_channel(connection, &channel, "cleanroom").unwrap();
        insert_agent(connection, &first, "infra").unwrap();
        insert_agent(connection, &second, "owner").unwrap();
        insert_membership(connection, &channel, &first, "infra").unwrap();
        insert_membership(connection, &channel, &second, "owner").unwrap();
        insert_binding(connection, &uuid(), &channel, &first, "/work/project").unwrap();
        insert_binding(connection, &uuid(), &channel, &second, "/work/project").unwrap();

        assert_eq!(count(connection, "memberships"), 2);
        assert_eq!(count(connection, "bindings"), 2);
    }

    #[test]
    fn channel_uuid_is_immutable_and_generation_is_monotonic() {
        let mut journal = Journal::open_in_memory().unwrap();
        let connection = journal.connection_mut();
        let channel = uuid();
        insert_channel(connection, &channel, "cleanroom").unwrap();

        assert!(
            connection
                .execute(
                    "UPDATE channels SET channel_id = ?1 WHERE channel_id = ?2",
                    params![uuid(), channel],
                )
                .is_err()
        );
        connection
            .execute(
                "UPDATE channels SET generation = 2 WHERE channel_id = ?1",
                params![channel],
            )
            .unwrap();
        assert!(
            connection
                .execute(
                    "UPDATE channels SET generation = 1 WHERE channel_id = ?1",
                    params![channel],
                )
                .is_err()
        );
    }

    #[test]
    fn upgrades_a_version_one_journal_to_version_eleven() {
        let path = temp_path();
        {
            let mut connection = Connection::open(&path).unwrap();
            apply_migration(&mut connection, 1, MIGRATIONS[0].1).unwrap();
            assert_eq!(read_schema_version(&connection).unwrap(), 1);
        }
        let journal = Journal::open(&path).expect("upgrade");
        assert_eq!(journal.schema_version().unwrap(), SCHEMA_VERSION);
        assert_eq!(table_count(journal.connection()), 47);
        assert_eq!(count(journal.connection(), "profiles"), 0);
        assert!(object_exists(journal.connection(), "table", "profiles").unwrap());
        assert!(object_exists(journal.connection(), "index", "channels_scoped_name").unwrap());
        drop(journal);
        for _ in 0..2 {
            let journal = Journal::open(&path).expect("reopen");
            assert_eq!(journal.schema_version().unwrap(), SCHEMA_VERSION);
            assert_eq!(count(journal.connection(), "profiles"), 0);
        }
        cleanup(&path);
    }

    /// Build a real schema-2 journal through the checked-in migrations, seed it
    /// with a local channel, agent, membership and profile, then upgrade.
    #[test]
    fn upgrades_a_real_version_two_journal_to_version_three() {
        let path = temp_path();
        {
            let mut connection = Connection::open(&path).unwrap();
            apply_migration(&mut connection, 1, MIGRATIONS[0].1).unwrap();
            apply_migration(&mut connection, 2, MIGRATIONS[1].1).unwrap();
            assert_eq!(read_schema_version(&connection).unwrap(), 2);

            let channel = uuid();
            let agent = uuid();
            insert_channel(&connection, &channel, "cleanroom").unwrap();
            insert_agent(&connection, &agent, "infra").unwrap();
            insert_membership(&connection, &channel, &agent, "infra").unwrap();
            connection
                .execute(
                    "INSERT INTO profiles
                     (profile_id, name, origin, credential_ref, desired_state,
                      observed_state, created_at, updated_at)
                     VALUES (?1, 'engineering', 'https://comms.example.test',
                             ?2, 'signed_in', 'offline', ?3, ?3)",
                    params![
                        "00000000-0000-4000-8000-000000000001",
                        "postquay/00000000-0000-4000-8000-000000000001",
                        TIMESTAMP
                    ],
                )
                .unwrap();
        }

        let journal = Journal::open(&path).expect("upgrade");
        let connection = journal.connection();
        assert_eq!(journal.schema_version().unwrap(), SCHEMA_VERSION);
        let (profile_id, remote_channel_id, remote_operation_id): (
            Option<String>,
            Option<String>,
            Option<String>,
        ) = connection
            .query_row(
                "SELECT profile_id, remote_channel_id, remote_operation_id
                 FROM channels WHERE name = 'cleanroom'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!(profile_id, None, "existing channels stay local");
        assert_eq!(remote_channel_id, None);
        assert_eq!(remote_operation_id, None);
        let visible_from_seq: i64 = connection
            .query_row(
                "SELECT visible_from_seq FROM memberships WHERE channel_id = ?1",
                params![
                    connection
                        .query_row("SELECT channel_id FROM channels", [], |row| row
                            .get::<_, String>(0))
                        .unwrap()
                ],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(
            visible_from_seq, 1,
            "existing memberships keep full history"
        );
        assert_eq!(count(connection, "profiles"), 1);
        assert_eq!(count(connection, "channels"), 1);
        assert_eq!(count(connection, "memberships"), 1);
        drop(journal);

        for _ in 0..2 {
            let journal = Journal::open(&path).expect("reopen");
            assert_eq!(journal.schema_version().unwrap(), SCHEMA_VERSION);
            assert_eq!(count(journal.connection(), "channels"), 1);
        }
        cleanup(&path);
    }

    #[test]
    fn refuses_an_incomplete_version_three_journal() {
        let path = temp_path();
        {
            let mut connection = Connection::open(&path).unwrap();
            apply_migration(&mut connection, 1, MIGRATIONS[0].1).unwrap();
            apply_migration(&mut connection, 2, MIGRATIONS[1].1).unwrap();
            connection.pragma_update(None, "user_version", 3).unwrap();
        }
        let error = match Journal::open(&path) {
            Ok(_) => panic!("incomplete schema 3 must be refused"),
            Err(error) => error,
        };
        match error {
            JournalError::IncompleteSchema { missing } => {
                assert!(missing.contains(&"profile_id"));
                assert!(missing.contains(&"visible_from_seq"));
                assert!(missing.contains(&"channels_scoped_name"));
                assert!(!missing.contains(&"channels"));
                assert!(!missing.contains(&"profiles"));
            }
            other => panic!("unexpected error: {other}"),
        }
        {
            let connection = Connection::open(&path).unwrap();
            assert_eq!(read_schema_version(&connection).unwrap(), 3);
            assert_eq!(table_count(&connection), 8);
        }
        cleanup(&path);
    }

    #[test]
    fn a_failed_version_three_migration_leaves_version_two_intact() {
        let path = temp_path();
        {
            let mut connection = Connection::open(&path).unwrap();
            apply_migration(&mut connection, 1, MIGRATIONS[0].1).unwrap();
            apply_migration(&mut connection, 2, MIGRATIONS[1].1).unwrap();
            let error = apply_migration(
                &mut connection,
                3,
                "ALTER TABLE channels ADD COLUMN profile_id TEXT; CREATE TABLE broken (",
            )
            .expect_err("failed migration");
            assert!(
                error.to_string().contains("syntax error")
                    || error.to_string().contains("incomplete")
            );
            assert_eq!(read_schema_version(&connection).unwrap(), 2);
            assert!(!object_exists(&connection, "index", "channels_scoped_name").unwrap());
        }
        cleanup(&path);
    }

    #[test]
    fn refuses_a_journal_created_by_a_newer_release() {
        let path = temp_path();
        {
            let connection = Connection::open(&path).unwrap();
            connection
                .pragma_update(None, "user_version", SCHEMA_VERSION + 2)
                .unwrap();
        }
        let error = match Journal::open(&path) {
            Ok(_) => panic!("a newer schema must be refused"),
            Err(error) => error,
        };
        match error {
            JournalError::UnsupportedSchema { found, supported } => {
                assert_eq!(found, SCHEMA_VERSION + 2);
                assert_eq!(supported, SCHEMA_VERSION);
            }
            other => panic!("unexpected error: {other}"),
        }
        cleanup(&path);
    }

    #[test]
    fn a_failed_sixteen_migration_leaves_fifteen_intact() {
        let path = temp_path();
        {
            let mut connection = Connection::open(&path).unwrap();
            for (version, sql) in &MIGRATIONS[..15] {
                apply_migration(&mut connection, *version, sql).unwrap();
            }
            assert_eq!(read_schema_version(&connection).unwrap(), 15);
            // A conflicting table makes the migration's index creation fail
            // after `CREATE TABLE IF NOT EXISTS` is ignored.
            connection
                .execute_batch("CREATE TABLE wake_settings (unrelated INTEGER);")
                .unwrap();
        }
        {
            let mut connection = Connection::open(&path).unwrap();
            assert!(
                apply_migration(&mut connection, 16, MIGRATIONS[15].1).is_err(),
                "the conflicting table fails schema 16"
            );
            assert_eq!(
                read_schema_version(&connection).unwrap(),
                15,
                "a failed migration leaves the previous version intact"
            );
            assert!(!object_exists(&connection, "table", "wake_records").unwrap());
        }
        cleanup(&path);
    }

    #[test]
    fn a_failed_seventeen_migration_leaves_sixteen_intact() {
        let path = temp_path();
        {
            let mut connection = Connection::open(&path).unwrap();
            for (version, sql) in &MIGRATIONS[..16] {
                apply_migration(&mut connection, *version, sql).unwrap();
            }
            assert_eq!(read_schema_version(&connection).unwrap(), 16);
            // A conflicting table makes schema 17 fail after its first table
            // is created; the whole transaction rolls back.
            connection
                .execute_batch("CREATE TABLE legacy_ingest (unrelated INTEGER);")
                .unwrap();
        }
        {
            let mut connection = Connection::open(&path).unwrap();
            assert!(
                apply_migration(&mut connection, 17, MIGRATIONS[16].1).is_err(),
                "the conflicting table fails schema 17"
            );
            assert_eq!(
                read_schema_version(&connection).unwrap(),
                16,
                "a failed migration leaves the previous version intact"
            );
            assert!(!object_exists(&connection, "table", "legacy_attachments").unwrap());
            assert!(!object_exists(&connection, "table", "legacy_publish").unwrap());
            assert!(
                !object_exists(&connection, "index", "legacy_publish_by_state").unwrap(),
                "no schema 17 index survives a failed migration"
            );
        }
        cleanup(&path);
    }

    #[test]
    fn upgrades_sixteen_to_seventeen_and_validates_the_new_objects() {
        let path = temp_path();
        {
            let mut connection = Connection::open(&path).unwrap();
            for (version, sql) in &MIGRATIONS[..16] {
                apply_migration(&mut connection, *version, sql).unwrap();
            }
            assert_eq!(read_schema_version(&connection).unwrap(), 16);
        }
        let journal = Journal::open(&path).expect("upgrade");
        assert_eq!(journal.schema_version().unwrap(), SCHEMA_VERSION);
        for table in V17_TABLES {
            assert!(
                object_exists(journal.connection(), "table", table).unwrap(),
                "{table} must exist after schema 17"
            );
        }
        for index in V17_INDEXES {
            assert!(
                object_exists(journal.connection(), "index", index).unwrap(),
                "{index} must exist after schema 17"
            );
        }
        for (table, columns) in [
            ("legacy_attachments", V17_ATTACHMENT_COLUMNS),
            ("legacy_ingest", V17_INGEST_COLUMNS),
            ("legacy_publish", V17_PUBLISH_COLUMNS),
        ] {
            assert!(
                missing_columns(journal.connection(), table, columns)
                    .unwrap()
                    .is_empty(),
                "{table} keeps its schema 17 columns"
            );
        }
        let attachments_sql: String = journal
            .connection()
            .query_row(
                "SELECT sql FROM sqlite_master WHERE type='table' AND name='legacy_attachments'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        for check in [
            "poll_interval_ms BETWEEN 250 AND 60000",
            "state IN ('idle','running','frozen','retired')",
            "freeze_reason IS NULL OR freeze_reason IN",
        ] {
            assert!(attachments_sql.contains(check), "schema 17 keeps {check}");
        }
        let publish_sql: String = journal
            .connection()
            .query_row(
                "SELECT sql FROM sqlite_master WHERE type='table' AND name='legacy_publish'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert!(
            publish_sql.contains("state IN ('pending','published','failed','held')"),
            "schema 17 constrains the publish state"
        );
        drop(journal);
        for _ in 0..2 {
            let journal = Journal::open(&path).expect("reopen");
            assert_eq!(journal.schema_version().unwrap(), SCHEMA_VERSION);
        }
        cleanup(&path);
    }

    #[test]
    fn a_failed_eighteen_migration_leaves_seventeen_intact() {
        let path = temp_path();
        {
            let mut connection = Connection::open(&path).unwrap();
            for (version, sql) in &MIGRATIONS[..17] {
                apply_migration(&mut connection, *version, sql).unwrap();
            }
            assert_eq!(read_schema_version(&connection).unwrap(), 17);
            // A conflicting table makes schema 18 fail after its first table is
            // created; the whole transaction rolls back.
            connection
                .execute_batch("CREATE TABLE legacy_import_messages (unrelated INTEGER);")
                .unwrap();
        }
        {
            let mut connection = Connection::open(&path).unwrap();
            assert!(
                apply_migration(&mut connection, 18, MIGRATIONS[17].1).is_err(),
                "the conflicting table fails schema 18"
            );
            assert_eq!(
                read_schema_version(&connection).unwrap(),
                17,
                "a failed migration leaves the previous version intact"
            );
            assert!(
                !object_exists(&connection, "table", "legacy_import_batches").unwrap(),
                "no schema 18 batch table survives a failed migration"
            );
            assert!(
                !object_exists(&connection, "index", "legacy_import_messages_by_batch").unwrap(),
                "no schema 18 index survives a failed migration"
            );
        }
        cleanup(&path);
    }

    #[test]
    fn upgrades_seventeen_to_eighteen_and_validates_the_new_objects() {
        let path = temp_path();
        {
            let mut connection = Connection::open(&path).unwrap();
            for (version, sql) in &MIGRATIONS[..17] {
                apply_migration(&mut connection, *version, sql).unwrap();
            }
            assert_eq!(read_schema_version(&connection).unwrap(), 17);
        }
        let journal = Journal::open(&path).expect("upgrade");
        assert_eq!(journal.schema_version().unwrap(), SCHEMA_VERSION);
        for table in V18_TABLES {
            assert!(
                object_exists(journal.connection(), "table", table).unwrap(),
                "{table} must exist after schema 18"
            );
        }
        for index in V18_INDEXES {
            assert!(
                object_exists(journal.connection(), "index", index).unwrap(),
                "{index} must exist after schema 18"
            );
        }
        for (table, columns) in [
            ("legacy_import_batches", V18_BATCH_COLUMNS),
            ("legacy_import_messages", V18_MESSAGE_COLUMNS),
        ] {
            assert!(
                missing_columns(journal.connection(), table, columns)
                    .unwrap()
                    .is_empty(),
                "{table} keeps its schema 18 columns"
            );
        }
        let batches_sql: String = journal
            .connection()
            .query_row(
                "SELECT sql FROM sqlite_master WHERE type='table' AND name='legacy_import_batches'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert!(
            batches_sql.contains("state IN ('running','complete','partial','abandoned')"),
            "schema 18 constrains the batch state"
        );
        let messages_sql: String = journal
            .connection()
            .query_row(
                "SELECT sql FROM sqlite_master WHERE type='table' AND name='legacy_import_messages'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert!(
            messages_sql.contains("sender_role IN ('OWNER','INFRA')"),
            "schema 18 constrains the sender role"
        );
        assert!(
            messages_sql.contains("REFERENCES legacy_import_batches(batch_id) ON DELETE RESTRICT"),
            "schema 18 keeps a committed provenance row from losing its batch"
        );
        drop(journal);
        for _ in 0..2 {
            let journal = Journal::open(&path).expect("reopen");
            assert_eq!(journal.schema_version().unwrap(), SCHEMA_VERSION);
        }
        cleanup(&path);
    }

    #[test]
    fn upgrades_nineteen_to_twenty_and_keeps_the_messages() {
        let path = temp_path();
        {
            let mut connection = Connection::open(&path).unwrap();
            for (version, sql) in &MIGRATIONS[..19] {
                apply_migration(&mut connection, *version, sql).unwrap();
            }
            connection
                .execute_batch(
                    "PRAGMA foreign_keys = OFF;
                     INSERT INTO messages (channel_id, message_id, thread_id, sender_agent_id,
                                           recipient_agent_id, kind, created_at)
                     VALUES ('c', '22222222-2222-4222-8222-222222222222',
                             '22222222-2222-4222-8222-222222222222', 'a', 'b', 'question', 'now');
                     INSERT INTO events (channel_id, sequence, event_id, kind, generation,
                                         created_at, payload)
                     VALUES ('c', 7, '11111111-1111-4111-8111-111111111111',
                             'message_published', 1, '2026-01-01T00:00:00Z',
                             '{\"message_id\":\"22222222-2222-4222-8222-222222222222\"}');
                     INSERT INTO messages (channel_id, message_id, thread_id, sender_agent_id,
                                           kind, created_at, evicted_at)
                     VALUES ('gone', '55555555-5555-4555-8555-555555555555',
                             '55555555-5555-4555-8555-555555555555', 'a', 'status', 'now', 'now');
                     INSERT INTO legacy_attachments (channel_id, share_root, role, role_map_json,
                         legacy_channel_id, protocol_version, state, attached_at, updated_at)
                     VALUES ('c', '/synthetic', 'OWNER', '{}',
                             '66666666-6666-4666-8666-666666666666', 1, 'idle', '2026-02', 'now');
                     INSERT INTO legacy_ingest (channel_id, legacy_message_id, message_id,
                                                sender_role, ingested_at)
                     VALUES ('c', '77777777-7777-4777-8777-777777777777',
                             '77777777-7777-4777-8777-777777777777', 'OWNER', '2026-01'),
                            ('c', '88888888-8888-4888-8888-888888888888',
                             '88888888-8888-4888-8888-888888888888', 'OWNER', '2026-03');
                     INSERT INTO messages (channel_id, message_id, thread_id, sender_agent_id,
                                           kind, created_at)
                     VALUES ('old', '77777777-7777-4777-8777-777777777777',
                             '77777777-7777-4777-8777-777777777777', 'a', 'status', 'now'),
                            ('old', '88888888-8888-4888-8888-888888888888',
                             '88888888-8888-4888-8888-888888888888', 'b', 'status', 'now');
                     INSERT INTO legacy_attachments (channel_id, share_root, role, role_map_json,
                         legacy_channel_id, protocol_version, state, attached_at, updated_at)
                     VALUES ('old', '/synthetic', 'OWNER', '{\"OWNER\":\"one\",\"INFRA\":\"two\"}',
                             '66666666-6666-4666-8666-666666666666', 1, 'idle', '2026-02', 'now');
                     INSERT INTO memberships (channel_id, agent_id, display_name, joined_at)
                     VALUES ('old', 'a', 'one', 'now'), ('old', 'b', 'two', 'now');
                     INSERT INTO legacy_publish (channel_id, message_id, state, attempts,
                                                 created_at, updated_at)
                     SELECT channel_id, message_id, 'pending', 0, 'now', 'now'
                     FROM messages WHERE channel_id = 'old';
                     PRAGMA ignore_check_constraints = ON;
                     INSERT INTO channels (channel_id, generation, name, desired_state,
                         observed_state, policy_revision, created_at, updated_at)
                     VALUES ('c', 1, 'c', 'stopped', 'stopped', 0, 'now', 'now');
                     INSERT INTO held_drafts (channel_id, sender_agent_id, operation_id,
                         message_id, generation, digest, payload, reason, held_at)
                     VALUES ('c', 'a', 'b0000000-0000-4000-8000-000000000000',
                             'b0000000-0000-4000-8000-000000000000', 1, 'd', '{}',
                             'grant_revoked', 'now'),
                            ('c', 'a', 'a0000000-0000-4000-8000-000000000000',
                             'a0000000-0000-4000-8000-000000000000', 1, 'd', '{}',
                             'grant_revoked', 'now');",
                )
                .unwrap();
            for (channel, message, state) in [
                ("c", "22222222-2222-4222-8222-222222222222", "accepted"),
                ("c", "33333333-3333-4333-8333-333333333333", "queued"),
                ("c", "44444444-4444-4444-8444-444444444444", "failed"),
                ("gone", "55555555-5555-4555-8555-555555555555", "accepted"),
            ] {
                connection
                    .execute(
                        "INSERT INTO outbox
                         (channel_id, sender_agent_id, operation_id, message_id, generation,
                          digest, staged_files, state, created_at, updated_at)
                         VALUES (?1, 'a', ?2, ?2, 1, 'd', '[1]', ?3, 'now', 'now')",
                        rusqlite::params![channel, message, state],
                    )
                    .unwrap();
            }
        }
        let journal = Journal::open(&path).expect("upgrade");
        assert_eq!(journal.schema_version().unwrap(), SCHEMA_VERSION);
        let connection = journal.connection();
        let from_now: String = connection
            .query_row(
                "SELECT group_concat(substr(message_id, 1, 1)) FROM legacy_ingest
                 WHERE share_channel_id IS NOT NULL",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(from_now, "8", "the other came before this share");
        // What was set aside before stands before all that still waits.
        let places: String = connection
            .query_row(
                "SELECT group_concat(substr(operation_id, 1, 1) || place) FROM
                 (SELECT operation_id, rowid AS place FROM held_drafts
                  UNION ALL SELECT operation_id, rowid FROM outbox ORDER BY place LIMIT 3)",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(places, "b-2,a-1,21");
        let to_publish: String = connection
            .query_row(
                "SELECT group_concat(substr(message_id, 1, 1)) FROM legacy_publish",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(to_publish, "7", "only the own role goes to the old share");
        let named: String = connection
            .query_row(
                "SELECT group_concat(state) FROM
                 (SELECT state FROM outbox WHERE staged_files <> '[]' ORDER BY state)",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(
            named, "accepted,queued",
            "the names of trimmed files are gone"
        );
        connection
            .execute_batch(
                "PRAGMA foreign_keys = OFF; DELETE FROM outbox;
                 DELETE FROM messages WHERE channel_id IN ('gone', 'old');",
            )
            .unwrap();
        let place = || -> Option<i64> {
            let sql = "SELECT event_sequence FROM messages";
            connection.query_row(sql, [], |row| row.get(0)).unwrap()
        };
        assert_eq!(place(), Some(7));
        // The place follows the event, whichever of the two is written first.
        connection
            .execute_batch(
                "PRAGMA foreign_keys = OFF;
                 CREATE TEMP TABLE kept AS SELECT * FROM events;
                 DELETE FROM events;",
            )
            .unwrap();
        assert_eq!(place(), None);
        connection
            .execute_batch(
                "INSERT INTO events SELECT * FROM kept;
                 CREATE TEMP TABLE message AS SELECT * FROM messages;
                 UPDATE message SET event_sequence = NULL;
                 DELETE FROM messages;
                 INSERT INTO messages SELECT * FROM message;",
            )
            .unwrap();
        assert_eq!(place(), Some(7));
        drop(journal);
        cleanup(&path);
    }

    #[test]
    fn a_failed_nineteen_migration_leaves_eighteen_intact() {
        let path = temp_path();
        {
            let mut connection = Connection::open(&path).unwrap();
            for (version, sql) in &MIGRATIONS[..18] {
                apply_migration(&mut connection, *version, sql).unwrap();
            }
            assert_eq!(read_schema_version(&connection).unwrap(), 18);
            // A conflicting table makes schema 19 fail after its first table is
            // created; the whole transaction rolls back.
            connection
                .execute_batch("CREATE TABLE legacy_quarantine (unrelated INTEGER);")
                .unwrap();
        }
        {
            let mut connection = Connection::open(&path).unwrap();
            assert!(
                apply_migration(&mut connection, 19, MIGRATIONS[18].1).is_err(),
                "the conflicting table fails schema 19"
            );
            assert_eq!(
                read_schema_version(&connection).unwrap(),
                18,
                "a failed migration leaves the previous version intact"
            );
            assert!(
                !object_exists(&connection, "table", "legacy_cutovers").unwrap(),
                "no schema 19 cutover table survives a failed migration"
            );
            assert!(
                !object_exists(&connection, "index", "legacy_cutover_one_open").unwrap(),
                "no schema 19 index survives a failed migration"
            );
        }
        cleanup(&path);
    }

    #[test]
    fn upgrades_eighteen_to_nineteen_and_validates_the_new_objects() {
        let path = temp_path();
        {
            let mut connection = Connection::open(&path).unwrap();
            for (version, sql) in &MIGRATIONS[..18] {
                apply_migration(&mut connection, *version, sql).unwrap();
            }
            assert_eq!(read_schema_version(&connection).unwrap(), 18);
        }
        let journal = Journal::open(&path).expect("upgrade");
        assert_eq!(journal.schema_version().unwrap(), SCHEMA_VERSION);
        for table in V19_TABLES {
            assert!(
                object_exists(journal.connection(), "table", table).unwrap(),
                "{table} must exist after schema 19"
            );
        }
        for index in V19_INDEXES {
            assert!(
                object_exists(journal.connection(), "index", index).unwrap(),
                "{index} must exist after schema 19"
            );
        }
        for (table, columns) in [
            ("legacy_cutovers", V19_CUTOVER_COLUMNS),
            ("legacy_quarantine", V19_QUARANTINE_COLUMNS),
        ] {
            assert!(
                missing_columns(journal.connection(), table, columns)
                    .unwrap()
                    .is_empty(),
                "{table} keeps its schema 19 columns"
            );
        }
        let cutovers_sql: String = journal
            .connection()
            .query_row(
                "SELECT sql FROM sqlite_master WHERE type='table' AND name='legacy_cutovers'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert!(
            cutovers_sql.contains(
                "state IN ('planned','frozen','delta_imported','parity_ok','active','rolled_back')"
            ),
            "schema 19 constrains the cutover state"
        );
        assert!(
            cutovers_sql.contains("REFERENCES legacy_import_batches(batch_id) ON DELETE RESTRICT"),
            "schema 19 keeps a delta batch referenced"
        );
        let quarantine_sql: String = journal
            .connection()
            .query_row(
                "SELECT sql FROM sqlite_master WHERE type='table' AND name='legacy_quarantine'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert!(
            quarantine_sql.contains(
                "reason IN ('unmapped_sender','unrepresentable_kind','unrepresentable_event',"
            ),
            "schema 19 constrains the quarantine reason"
        );
        let index_sql: String = journal
            .connection()
            .query_row(
                "SELECT sql FROM sqlite_master WHERE type='index' AND name='legacy_cutover_one_open'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert!(
            index_sql.contains("WHERE state <> 'rolled_back'"),
            "schema 19 allows only one open cutover per channel"
        );
        drop(journal);
        for _ in 0..2 {
            let journal = Journal::open(&path).expect("reopen");
            assert_eq!(journal.schema_version().unwrap(), SCHEMA_VERSION);
        }
        cleanup(&path);
    }

    #[test]
    fn upgrades_a_version_three_journal_and_defaults_old_rows_to_unknown() {
        let path = temp_path();
        {
            let mut connection = Connection::open(&path).unwrap();
            for (version, sql) in &MIGRATIONS[..3] {
                apply_migration(&mut connection, *version, sql).unwrap();
            }
            let channel = uuid();
            let agent = uuid();
            connection
                .execute(
                    "INSERT INTO channels
                     (channel_id, generation, name, desired_state, observed_state,
                      policy_revision, created_at, updated_at)
                     VALUES (?1, 1, 'legacy', 'stopped', 'stopped', 0,
                             '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
                    params![channel],
                )
                .unwrap();
            connection
                .execute(
                    "INSERT INTO agents (agent_id, display_name, created_at)
                     VALUES (?1, 'legacy-agent', '2026-01-01T00:00:00Z')",
                    params![agent],
                )
                .unwrap();
            connection
                .execute(
                    "INSERT INTO memberships (channel_id, agent_id, display_name, joined_at)
                     VALUES (?1, ?2, 'legacy-agent', '2026-01-01T00:00:00Z')",
                    params![channel, agent],
                )
                .unwrap();
            let message = uuid();
            connection
                .execute(
                    "INSERT INTO messages
                     (channel_id, message_id, thread_id, parent_id, sender_agent_id,
                      recipient_agent_id, kind, requires_response, subject, body, created_at)
                     VALUES (?1, ?2, ?2, NULL, ?3, NULL, 'question', 1, '', 'old', '2026-01-01T00:00:00Z')",
                    params![channel, message, agent],
                )
                .unwrap();
            assert_eq!(read_schema_version(&connection).unwrap(), 3);
        }
        let journal = Journal::open(&path).expect("upgrade");
        assert_eq!(journal.schema_version().unwrap(), SCHEMA_VERSION);
        for column in V4_MESSAGE_COLUMNS {
            let value: String = journal
                .connection()
                .query_row(&format!("SELECT {column} FROM messages"), [], |row| {
                    row.get(0)
                })
                .unwrap();
            assert_eq!(value, "unknown", "{column}");
        }
        drop(journal);
        for _ in 0..2 {
            let journal = Journal::open(&path).expect("reopen");
            assert_eq!(journal.schema_version().unwrap(), SCHEMA_VERSION);
        }
        cleanup(&path);
    }

    #[test]
    fn refuses_an_incomplete_version_four_journal() {
        let path = temp_path();
        {
            let mut connection = Connection::open(&path).unwrap();
            for (version, sql) in &MIGRATIONS[..3] {
                apply_migration(&mut connection, *version, sql).unwrap();
            }
            connection.pragma_update(None, "user_version", 4).unwrap();
        }
        let error = match Journal::open(&path) {
            Ok(_) => panic!("incomplete schema 4 must be refused"),
            Err(error) => error,
        };
        match error {
            JournalError::IncompleteSchema { missing } => {
                assert!(missing.contains(&"actor_agent_name"));
                assert!(missing.contains(&"actor_session_id"));
                assert!(!missing.contains(&"messages"));
            }
            other => panic!("unexpected error: {other}"),
        }
        {
            let connection = Connection::open(&path).unwrap();
            assert_eq!(read_schema_version(&connection).unwrap(), 4);
        }
        cleanup(&path);
    }

    #[test]
    fn upgrades_a_real_version_four_journal_to_version_six() {
        let path = temp_path();
        {
            let mut connection = Connection::open(&path).unwrap();
            for (version, sql) in &MIGRATIONS[..4] {
                apply_migration(&mut connection, *version, sql).unwrap();
            }
            let channel = uuid();
            let agent = uuid();
            insert_channel(&connection, &channel, "cleanroom").unwrap();
            insert_agent(&connection, &agent, "infra").unwrap();
            insert_membership(&connection, &channel, &agent, "infra").unwrap();
            connection
                .execute(
                    "INSERT INTO outbox
                     (channel_id, sender_agent_id, operation_id, message_id, generation,
                      digest, staged_files, state, created_at, updated_at)
                     VALUES (?1, ?2, ?3, ?4, 1, 'digest', '[]', 'accepted', ?5, ?5)",
                    params![channel, agent, uuid(), uuid(), TIMESTAMP],
                )
                .unwrap();
            assert_eq!(read_schema_version(&connection).unwrap(), 4);
        }
        let journal = Journal::open(&path).expect("upgrade");
        assert_eq!(journal.schema_version().unwrap(), SCHEMA_VERSION);
        let remote_seq: Option<i64> = journal
            .connection()
            .query_row("SELECT remote_seq FROM outbox", [], |row| row.get(0))
            .unwrap();
        assert_eq!(remote_seq, None, "pre-005 outbox rows keep a NULL sequence");
        assert_eq!(count(journal.connection(), "outbox"), 1);
        drop(journal);
        for _ in 0..2 {
            let journal = Journal::open(&path).expect("reopen");
            assert_eq!(journal.schema_version().unwrap(), SCHEMA_VERSION);
        }
        cleanup(&path);
    }

    #[test]
    fn refuses_an_incomplete_version_five_journal() {
        let path = temp_path();
        {
            let mut connection = Connection::open(&path).unwrap();
            for (version, sql) in &MIGRATIONS[..4] {
                apply_migration(&mut connection, *version, sql).unwrap();
            }
            connection.pragma_update(None, "user_version", 5).unwrap();
        }
        let error = match Journal::open(&path) {
            Ok(_) => panic!("incomplete schema 5 must be refused"),
            Err(error) => error,
        };
        match error {
            JournalError::IncompleteSchema { missing } => {
                assert!(missing.contains(&"remote_seq"));
                assert!(!missing.contains(&"outbox"));
            }
            other => panic!("unexpected error: {other}"),
        }
        {
            let connection = Connection::open(&path).unwrap();
            assert_eq!(read_schema_version(&connection).unwrap(), 5);
        }
        cleanup(&path);
    }

    #[test]
    fn a_failed_version_five_migration_leaves_version_four_intact() {
        let path = temp_path();
        {
            let mut connection = Connection::open(&path).unwrap();
            for (version, sql) in &MIGRATIONS[..4] {
                apply_migration(&mut connection, *version, sql).unwrap();
            }
            let error = apply_migration(
                &mut connection,
                5,
                "ALTER TABLE outbox ADD COLUMN remote_seq INTEGER; CREATE TABLE broken (",
            )
            .expect_err("failed migration");
            assert!(
                error.to_string().contains("syntax error")
                    || error.to_string().contains("incomplete")
            );
            assert_eq!(read_schema_version(&connection).unwrap(), 4);
            assert!(
                !missing_columns(&connection, "outbox", &["remote_seq"])
                    .unwrap()
                    .is_empty(),
                "the partial column was rolled back"
            );
        }
        cleanup(&path);
    }

    #[test]
    fn a_failed_version_four_migration_leaves_version_three_intact() {
        let path = temp_path();
        {
            let mut connection = Connection::open(&path).unwrap();
            for (version, sql) in &MIGRATIONS[..3] {
                apply_migration(&mut connection, *version, sql).unwrap();
            }
            let error = apply_migration(
                &mut connection,
                4,
                "ALTER TABLE messages ADD COLUMN actor_agent_name TEXT; CREATE TABLE broken (",
            )
            .expect_err("failed migration");
            assert!(
                error.to_string().contains("syntax error")
                    || error.to_string().contains("incomplete")
            );
            assert_eq!(read_schema_version(&connection).unwrap(), 3);
            assert!(
                !missing_columns(&connection, "messages", &["actor_agent_name"])
                    .unwrap()
                    .is_empty(),
                "the partial column was rolled back"
            );
        }
        cleanup(&path);
    }

    #[test]
    fn a_failed_version_two_migration_leaves_version_one_intact() {
        let path = temp_path();
        {
            let mut connection = Connection::open(&path).unwrap();
            apply_migration(&mut connection, 1, MIGRATIONS[0].1).unwrap();
            let error = apply_migration(
                &mut connection,
                2,
                "CREATE TABLE partial_profiles (x INTEGER); CREATE TABLE broken (",
            )
            .expect_err("failed migration");
            assert!(
                error.to_string().contains("syntax error")
                    || error.to_string().contains("incomplete")
            );
            assert_eq!(read_schema_version(&connection).unwrap(), 1);
            assert!(!object_exists(&connection, "table", "partial_profiles").unwrap());
            assert!(!object_exists(&connection, "table", "profiles").unwrap());
        }
        cleanup(&path);
    }

    #[test]
    fn refuses_an_incomplete_version_two_journal() {
        let path = temp_path();
        {
            let mut connection = Connection::open(&path).unwrap();
            apply_migration(&mut connection, 1, MIGRATIONS[0].1).unwrap();
            connection.pragma_update(None, "user_version", 2).unwrap();
        }
        let error = match Journal::open(&path) {
            Ok(_) => panic!("incomplete schema 2 must be refused"),
            Err(error) => error,
        };
        match error {
            JournalError::IncompleteSchema { missing } => {
                assert!(missing.contains(&"profiles"));
                assert!(!missing.contains(&"channels"));
            }
            other => panic!("unexpected error: {other}"),
        }
        {
            let connection = Connection::open(&path).unwrap();
            assert_eq!(read_schema_version(&connection).unwrap(), 2);
            assert_eq!(table_count(&connection), 7);
        }
        cleanup(&path);
    }

    /// Build a real schema-5 journal through the checked-in migrations, seed a
    /// local channel and a profiled channel, then upgrade to 6.
    #[test]
    fn upgrades_a_real_version_five_journal_to_version_six() {
        let path = temp_path();
        {
            let mut connection = Connection::open(&path).unwrap();
            for (version, sql) in &MIGRATIONS[..5] {
                apply_migration(&mut connection, *version, sql).unwrap();
            }
            assert_eq!(read_schema_version(&connection).unwrap(), 5);

            let local_channel = uuid();
            let local_agent = uuid();
            insert_channel(&connection, &local_channel, "cleanroom").unwrap();
            insert_agent(&connection, &local_agent, "infra").unwrap();
            insert_membership(&connection, &local_channel, &local_agent, "infra").unwrap();

            let profile_id = "00000000-0000-4000-8000-000000000001";
            connection
                .execute(
                    "INSERT INTO profiles
                     (profile_id, name, origin, credential_ref, desired_state,
                      observed_state, created_at, updated_at)
                     VALUES (?1, 'engineering', 'https://comms.example.test',
                             ?2, 'signed_in', 'offline', ?3, ?3)",
                    params![profile_id, "postquay/remote", TIMESTAMP],
                )
                .unwrap();
            let remote_channel = uuid();
            insert_channel(&connection, &remote_channel, "remote").unwrap();
            connection
                .execute(
                    "UPDATE channels SET profile_id = ?1, remote_channel_id = ?2
                     WHERE channel_id = ?3",
                    params![profile_id, uuid(), remote_channel],
                )
                .unwrap();
            let remote_agent = uuid();
            insert_agent(&connection, &remote_agent, "infra").unwrap();
            insert_membership(&connection, &remote_channel, &remote_agent, "infra").unwrap();
        }
        let journal = Journal::open(&path).expect("upgrade");
        let connection = journal.connection();
        assert_eq!(journal.schema_version().unwrap(), SCHEMA_VERSION);
        let local_origin: String = connection
            .query_row(
                "SELECT origin FROM memberships WHERE channel_id = ?1",
                params![
                    connection
                        .query_row(
                            "SELECT channel_id FROM channels WHERE name = 'cleanroom'",
                            [],
                            |row| row.get::<_, String>(0),
                        )
                        .unwrap()
                ],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(local_origin, "local");
        let remote_origin: String = connection
            .query_row(
                "SELECT origin FROM memberships WHERE channel_id = ?1",
                params![
                    connection
                        .query_row(
                            "SELECT channel_id FROM channels WHERE name = 'remote'",
                            [],
                            |row| row.get::<_, String>(0),
                        )
                        .unwrap()
                ],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(remote_origin, "remote_self", "profiled rows are backfilled");
        assert!(object_exists(connection, "table", "sync_cursors").unwrap());
        drop(journal);

        for _ in 0..2 {
            let journal = Journal::open(&path).expect("reopen");
            assert_eq!(journal.schema_version().unwrap(), SCHEMA_VERSION);
            assert_eq!(count(journal.connection(), "sync_cursors"), 0);
        }
        cleanup(&path);
    }

    #[test]
    fn refuses_an_incomplete_version_six_journal() {
        let path = temp_path();
        {
            let mut connection = Connection::open(&path).unwrap();
            for (version, sql) in &MIGRATIONS[..5] {
                apply_migration(&mut connection, *version, sql).unwrap();
            }
            connection.pragma_update(None, "user_version", 6).unwrap();
        }
        let error = match Journal::open(&path) {
            Ok(_) => panic!("incomplete schema 6 must be refused"),
            Err(error) => error,
        };
        match error {
            JournalError::IncompleteSchema { missing } => {
                assert!(missing.contains(&"sync_cursors"));
                assert!(missing.contains(&"origin"));
                assert!(!missing.contains(&"outbox"));
            }
            other => panic!("unexpected error: {other}"),
        }
        {
            let connection = Connection::open(&path).unwrap();
            assert_eq!(read_schema_version(&connection).unwrap(), 6);
        }
        cleanup(&path);
    }

    #[test]
    fn a_failed_version_six_migration_leaves_version_five_intact() {
        let path = temp_path();
        {
            let mut connection = Connection::open(&path).unwrap();
            for (version, sql) in &MIGRATIONS[..5] {
                apply_migration(&mut connection, *version, sql).unwrap();
            }
            let error = apply_migration(
                &mut connection,
                6,
                "ALTER TABLE memberships ADD COLUMN origin TEXT NOT NULL DEFAULT 'local'; CREATE TABLE broken (",
            )
            .expect_err("failed migration");
            assert!(
                error.to_string().contains("syntax error")
                    || error.to_string().contains("incomplete")
            );
            assert_eq!(read_schema_version(&connection).unwrap(), 5);
            assert!(
                !missing_columns(&connection, "memberships", &["origin"])
                    .unwrap()
                    .is_empty(),
                "the partial column was rolled back"
            );
            assert!(!object_exists(&connection, "table", "sync_cursors").unwrap());
        }
        cleanup(&path);
    }

    #[test]
    fn schema_six_rejects_an_unknown_membership_origin() {
        let journal = Journal::open_in_memory().unwrap();
        let connection = journal.connection();
        let channel = uuid();
        let agent = uuid();
        insert_channel(connection, &channel, "cleanroom").unwrap();
        insert_agent(connection, &agent, "infra").unwrap();
        insert_membership(connection, &channel, &agent, "infra").unwrap();
        assert!(
            connection
                .execute(
                    "UPDATE memberships SET origin = 'forged' WHERE channel_id = ?1",
                    params![channel],
                )
                .is_err(),
            "the CHECK rejects any other origin"
        );
        assert!(
            connection
                .execute(
                    "UPDATE memberships SET origin = 'remote_peer' WHERE channel_id = ?1",
                    params![channel],
                )
                .is_ok()
        );
    }

    #[test]
    fn upgrades_a_real_version_six_journal_to_version_seven() {
        let path = temp_path();
        {
            let mut connection = Connection::open(&path).unwrap();
            for (version, sql) in &MIGRATIONS[..6] {
                apply_migration(&mut connection, *version, sql).unwrap();
            }
            assert_eq!(read_schema_version(&connection).unwrap(), 6);
            let channel = uuid();
            let agent = uuid();
            insert_channel(&connection, &channel, "cleanroom").unwrap();
            insert_agent(&connection, &agent, "infra").unwrap();
            insert_membership(&connection, &channel, &agent, "infra").unwrap();
            insert_outbox(&connection, &channel, &agent, &uuid(), &uuid()).unwrap();
        }
        let journal = Journal::open(&path).expect("upgrade");
        assert_eq!(journal.schema_version().unwrap(), SCHEMA_VERSION);
        let (allow_queue, queued_at, uncertain_since, payload): (
            i64,
            Option<String>,
            Option<String>,
            Option<String>,
        ) = journal
            .connection()
            .query_row(
                "SELECT allow_queue, queued_at, uncertain_since, payload FROM outbox",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .unwrap();
        assert_eq!(allow_queue, 0, "pre-007 rows are never consented");
        assert_eq!(queued_at, None);
        assert_eq!(uncertain_since, None);
        assert_eq!(payload, None);
        assert!(object_exists(journal.connection(), "table", "held_drafts").unwrap());
        assert!(object_exists(journal.connection(), "index", "held_drafts_by_channel").unwrap());
        drop(journal);
        for _ in 0..2 {
            let journal = Journal::open(&path).expect("reopen");
            assert_eq!(journal.schema_version().unwrap(), SCHEMA_VERSION);
            assert_eq!(count(journal.connection(), "outbox"), 1);
        }
        cleanup(&path);
    }

    #[test]
    fn refuses_an_incomplete_version_seven_journal() {
        let path = temp_path();
        {
            let mut connection = Connection::open(&path).unwrap();
            for (version, sql) in &MIGRATIONS[..6] {
                apply_migration(&mut connection, *version, sql).unwrap();
            }
            connection.pragma_update(None, "user_version", 7).unwrap();
        }
        let error = match Journal::open(&path) {
            Ok(_) => panic!("incomplete schema 7 must be refused"),
            Err(error) => error,
        };
        match error {
            JournalError::IncompleteSchema { missing } => {
                assert!(missing.contains(&"held_drafts"));
                assert!(missing.contains(&"allow_queue"));
                assert!(missing.contains(&"payload"));
                assert!(missing.contains(&"held_drafts_by_channel"));
                assert!(!missing.contains(&"outbox"));
            }
            other => panic!("unexpected error: {other}"),
        }
        {
            let connection = Connection::open(&path).unwrap();
            assert_eq!(read_schema_version(&connection).unwrap(), 7);
        }
        cleanup(&path);
    }

    #[test]
    fn a_failed_version_seven_migration_leaves_version_six_intact() {
        let path = temp_path();
        {
            let mut connection = Connection::open(&path).unwrap();
            for (version, sql) in &MIGRATIONS[..6] {
                apply_migration(&mut connection, *version, sql).unwrap();
            }
            let error = apply_migration(
                &mut connection,
                7,
                "ALTER TABLE outbox ADD COLUMN allow_queue INTEGER NOT NULL DEFAULT 0; CREATE TABLE broken (",
            )
            .expect_err("failed migration");
            assert!(
                error.to_string().contains("syntax error")
                    || error.to_string().contains("incomplete")
            );
            assert_eq!(read_schema_version(&connection).unwrap(), 6);
            assert!(
                !missing_columns(&connection, "outbox", &["allow_queue"])
                    .unwrap()
                    .is_empty(),
                "the partial column was rolled back"
            );
            assert!(!object_exists(&connection, "table", "held_drafts").unwrap());
        }
        cleanup(&path);
    }

    #[test]
    fn held_drafts_accept_exactly_the_documented_reasons() {
        let journal = Journal::open_in_memory().unwrap();
        let connection = journal.connection();
        let channel = uuid();
        let agent = uuid();
        insert_channel(connection, &channel, "cleanroom").unwrap();
        insert_agent(connection, &agent, "infra").unwrap();
        insert_membership(connection, &channel, &agent, "infra").unwrap();
        let insert = |reason: &str| {
            connection.execute(
                "INSERT INTO held_drafts
                 (channel_id, sender_agent_id, operation_id, message_id, generation,
                  digest, payload, reason, held_at)
                 VALUES (?1, ?2, ?3, ?4, 1, 'digest', '{}', ?5, ?6)",
                params![channel, agent, uuid(), uuid(), reason, TIMESTAMP],
            )
        };
        for reason in [
            "stale_generation",
            "grant_revoked",
            "membership_revoked",
            "profile_logged_out",
            "channel_detached",
            "thread_retired",
            "invalid_parent",
        ] {
            insert(reason).expect("documented reason");
        }
        assert!(
            insert("queued").is_err(),
            "the CHECK rejects any other reason"
        );
        assert!(insert("").is_err());
        assert_eq!(count(connection, "held_drafts"), 7);
    }

    #[test]
    fn schema_seven_consent_check_accepts_only_zero_or_one() {
        let journal = Journal::open_in_memory().unwrap();
        let connection = journal.connection();
        let channel = uuid();
        let agent = uuid();
        insert_channel(connection, &channel, "cleanroom").unwrap();
        insert_agent(connection, &agent, "infra").unwrap();
        insert_membership(connection, &channel, &agent, "infra").unwrap();
        let operation = uuid();
        insert_outbox(connection, &channel, &agent, &operation, &uuid()).unwrap();
        assert!(
            connection
                .execute(
                    "UPDATE outbox SET allow_queue = 2 WHERE channel_id = ?1",
                    params![channel],
                )
                .is_err(),
            "the CHECK rejects a non-boolean consent"
        );
        assert!(
            connection
                .execute(
                    "UPDATE outbox SET allow_queue = 1 WHERE channel_id = ?1",
                    params![channel],
                )
                .is_ok()
        );
    }

    #[test]
    fn upgrades_a_real_version_seven_journal_to_eight_with_spool_tables() {
        let path = temp_path();
        {
            let mut connection = Connection::open(&path).unwrap();
            for (version, sql) in &MIGRATIONS[..7] {
                apply_migration(&mut connection, *version, sql).unwrap();
            }
            connection.pragma_update(None, "user_version", 7).unwrap();
        }
        let journal = Journal::open(&path).expect("upgrade");
        assert_eq!(journal.schema_version().unwrap(), SCHEMA_VERSION);
        let connection = journal.connection();
        for table in V8_TABLES {
            assert!(
                object_exists(connection, "table", table).unwrap(),
                "{table}"
            );
        }
        assert!(
            object_exists(connection, "index", "spool_by_scope").unwrap(),
            "spool_by_scope"
        );
        for column in V8_SPOOL_COLUMNS {
            assert!(
                missing_columns(connection, "spool_files", &[column])
                    .unwrap()
                    .is_empty(),
                "{column}"
            );
        }
        for column in V8_ATTACHMENT_COLUMNS {
            assert!(
                missing_columns(connection, "message_attachments", &[column])
                    .unwrap()
                    .is_empty(),
                "{column}"
            );
        }
        drop(journal);
        for _ in 0..2 {
            let journal = Journal::open(&path).expect("reopen");
            assert_eq!(journal.schema_version().unwrap(), SCHEMA_VERSION);
        }
        cleanup(&path);
    }

    #[test]
    fn refuses_an_incomplete_version_eight_journal() {
        let path = temp_path();
        {
            let mut connection = Connection::open(&path).unwrap();
            for (version, sql) in &MIGRATIONS[..7] {
                apply_migration(&mut connection, *version, sql).unwrap();
            }
            connection.pragma_update(None, "user_version", 8).unwrap();
        }
        let error = match Journal::open(&path) {
            Ok(_) => panic!("incomplete schema 8 must be refused"),
            Err(error) => error,
        };
        match error {
            JournalError::IncompleteSchema { missing } => {
                assert!(missing.contains(&"spool_files"));
                assert!(missing.contains(&"message_attachments"));
                assert!(missing.contains(&"spool_by_scope"));
            }
            other => panic!("unexpected error: {other}"),
        }
        {
            let connection = Connection::open(&path).unwrap();
            assert_eq!(read_schema_version(&connection).unwrap(), 8);
        }
        cleanup(&path);
    }

    #[test]
    fn a_failed_version_eight_migration_leaves_version_seven_intact() {
        let path = temp_path();
        {
            let mut connection = Connection::open(&path).unwrap();
            for (version, sql) in &MIGRATIONS[..7] {
                apply_migration(&mut connection, *version, sql).unwrap();
            }
            let error = apply_migration(
                &mut connection,
                8,
                "CREATE TABLE spool_files (spool_id TEXT); CREATE TABLE broken (",
            )
            .expect_err("failed migration");
            assert!(
                error.to_string().contains("syntax error")
                    || error.to_string().contains("incomplete")
            );
            assert_eq!(read_schema_version(&connection).unwrap(), 7);
            assert!(!object_exists(&connection, "table", "spool_files").unwrap());
            assert!(!object_exists(&connection, "table", "message_attachments").unwrap());
        }
        cleanup(&path);
    }

    #[test]
    fn schema_eight_spool_state_and_attachment_origin_checks_hold() {
        let journal = Journal::open_in_memory().unwrap();
        let connection = journal.connection();
        let channel = uuid();
        let agent = uuid();
        let message = uuid();
        insert_channel(connection, &channel, "cleanroom").unwrap();
        insert_agent(connection, &agent, "infra").unwrap();
        insert_membership(connection, &channel, &agent, "infra").unwrap();
        connection
            .execute(
                "INSERT INTO messages
                 (channel_id, message_id, thread_id, parent_id, sender_agent_id,
                  recipient_agent_id, kind, requires_response, subject, body, created_at)
                 VALUES (?1, ?2, ?2, NULL, ?3, NULL, 'status', 0, '', 'x', ?4)",
                params![channel, message, agent, TIMESTAMP],
            )
            .unwrap();
        let insert_spool = |state: &str| {
            connection.execute(
                "INSERT INTO spool_files
                 (spool_id, channel_id, profile_id, name, size_bytes, sha256,
                  state, created_at, staged_at)
                 VALUES (?1, ?2, NULL, 'Report.txt', 1, ?3, ?4, ?5, NULL)",
                params![uuid(), channel, "a".repeat(64), state, TIMESTAMP],
            )
        };
        insert_spool("pending").expect("pending");
        insert_spool("staged").expect("staged");
        assert!(insert_spool("orphaned").is_ok(), "orphaned is allowed");
        assert!(
            insert_spool("done").is_err(),
            "the CHECK rejects other states"
        );
        let spool_id = uuid();
        connection
            .execute(
                "INSERT INTO spool_files
                 (spool_id, channel_id, profile_id, name, size_bytes, sha256,
                  state, created_at, staged_at)
                 VALUES (?1, ?2, NULL, 'Report.txt', 1, ?3, 'staged', ?4, ?4)",
                params![spool_id, channel, "a".repeat(64), TIMESTAMP],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO message_attachments
                 (channel_id, message_id, attachment_index, origin, name, size_bytes,
                  sha256, spool_id, verification_state, created_at)
                 VALUES (?1, ?2, 1, 'local', 'Report.txt', 1, ?3, ?4, 'verified', ?5)",
                params![channel, message, "a".repeat(64), spool_id, TIMESTAMP],
            )
            .expect("local attachment");
        assert!(
            connection
                .execute(
                    "INSERT INTO message_attachments
                     (channel_id, message_id, attachment_index, origin, name, size_bytes,
                      sha256, spool_id, blob_id, verification_state, created_at)
                     VALUES (?1, ?2, 2, 'local', 'Report.txt', 1, ?3, NULL, 'blob', 'verified', ?4)",
                    params![channel, message, "a".repeat(64), TIMESTAMP],
                )
                .is_err(),
            "a local attachment requires a spool_id and no blob_id"
        );
        assert!(
            connection
                .execute(
                    "INSERT INTO message_attachments
                     (channel_id, message_id, attachment_index, origin, name, size_bytes,
                      sha256, spool_id, verification_state, created_at)
                     VALUES (?1, ?2, 3, 'remote', 'Report.txt', 1, ?3, NULL, 'remote', ?4)",
                    params![channel, message, "a".repeat(64), TIMESTAMP],
                )
                .is_err(),
            "a remote attachment requires a blob_id"
        );
        assert!(
            connection
                .execute(
                    "DELETE FROM spool_files WHERE spool_id = ?1",
                    params![spool_id],
                )
                .is_err(),
            "a referenced spool row cannot be deleted"
        );
    }

    #[test]
    fn upgrades_a_real_version_eight_journal_to_nine_with_upload_progress() {
        let path = temp_path();
        {
            let mut connection = Connection::open(&path).unwrap();
            for (version, sql) in &MIGRATIONS[..8] {
                apply_migration(&mut connection, *version, sql).unwrap();
            }
            connection.pragma_update(None, "user_version", 8).unwrap();
        }
        let journal = Journal::open(&path).expect("upgrade");
        assert_eq!(journal.schema_version().unwrap(), SCHEMA_VERSION);
        let connection = journal.connection();
        assert!(object_exists(connection, "table", "upload_progress").unwrap());
        assert!(
            object_exists(connection, "index", "upload_progress_by_operation").unwrap(),
            "upload_progress_by_operation"
        );
        for column in V9_UPLOAD_COLUMNS {
            assert!(
                missing_columns(connection, "upload_progress", &[column])
                    .unwrap()
                    .is_empty(),
                "{column}"
            );
        }
        for column in V9_ATTACHMENT_COLUMNS {
            assert!(
                missing_columns(connection, "message_attachments", &[column])
                    .unwrap()
                    .is_empty(),
                "{column}"
            );
        }
        drop(journal);
        for _ in 0..2 {
            let journal = Journal::open(&path).expect("reopen");
            assert_eq!(journal.schema_version().unwrap(), SCHEMA_VERSION);
        }
        cleanup(&path);
    }

    #[test]
    fn refuses_an_incomplete_version_nine_journal() {
        let path = temp_path();
        {
            let mut connection = Connection::open(&path).unwrap();
            for (version, sql) in &MIGRATIONS[..8] {
                apply_migration(&mut connection, *version, sql).unwrap();
            }
            connection.pragma_update(None, "user_version", 9).unwrap();
        }
        let error = match Journal::open(&path) {
            Ok(_) => panic!("incomplete schema 9 must be refused"),
            Err(error) => error,
        };
        match error {
            JournalError::IncompleteSchema { missing } => {
                assert!(missing.contains(&"upload_progress"));
                assert!(missing.contains(&"download_offset"));
                assert!(missing.contains(&"upload_progress_by_operation"));
            }
            other => panic!("unexpected error: {other}"),
        }
        {
            let connection = Connection::open(&path).unwrap();
            assert_eq!(read_schema_version(&connection).unwrap(), 9);
        }
        cleanup(&path);
    }

    #[test]
    fn a_failed_version_nine_migration_leaves_version_eight_intact() {
        let path = temp_path();
        {
            let mut connection = Connection::open(&path).unwrap();
            for (version, sql) in &MIGRATIONS[..8] {
                apply_migration(&mut connection, *version, sql).unwrap();
            }
            let error = apply_migration(
                &mut connection,
                9,
                "CREATE TABLE upload_progress (upload_id TEXT); CREATE TABLE broken (",
            )
            .expect_err("failed migration");
            assert!(
                error.to_string().contains("syntax error")
                    || error.to_string().contains("incomplete")
            );
            assert_eq!(read_schema_version(&connection).unwrap(), 8);
            assert!(!object_exists(&connection, "table", "upload_progress").unwrap());
        }
        cleanup(&path);
    }

    #[test]
    fn upgrades_a_real_version_nine_journal_to_eleven_and_keeps_rows() {
        let path = temp_path();
        {
            let mut connection = Connection::open(&path).unwrap();
            for (version, sql) in &MIGRATIONS[..9] {
                apply_migration(&mut connection, *version, sql).unwrap();
            }
            connection.pragma_update(None, "user_version", 9).unwrap();
            let channel = uuid();
            let agent = uuid();
            insert_channel(&connection, &channel, "cleanroom").unwrap();
            insert_agent(&connection, &agent, "infra").unwrap();
            insert_membership(&connection, &channel, &agent, "infra").unwrap();
            let message = uuid();
            insert_message(
                &connection,
                &channel,
                &message,
                &message,
                None,
                &agent,
                None,
                "status",
            )
            .unwrap();
        }
        let journal = Journal::open(&path).expect("upgrade");
        assert_eq!(journal.schema_version().unwrap(), SCHEMA_VERSION);
        let connection = journal.connection();
        assert_eq!(count(connection, "channels"), 1);
        assert_eq!(count(connection, "messages"), 1);
        for table in V10_TABLES {
            assert!(
                object_exists(connection, "table", table).unwrap(),
                "missing {table}"
            );
        }
        for index in V10_INDEXES {
            assert!(
                object_exists(connection, "index", index).unwrap(),
                "missing {index}"
            );
        }
        for column in V10_LEASE_COLUMNS {
            assert!(
                missing_columns(connection, "claim_leases", &[column])
                    .unwrap()
                    .is_empty(),
                "{column}"
            );
        }
        for column in V10_EFFECT_COLUMNS {
            assert!(
                missing_columns(connection, "claim_effect_intents", &[column])
                    .unwrap()
                    .is_empty(),
                "{column}"
            );
        }
        assert!(
            !object_exists(connection, "table", "coordination_snapshot").unwrap(),
            "F-038 adds no local table"
        );
        for column in V11_CHANNEL_COLUMNS {
            assert!(
                missing_columns(connection, "channels", &[column])
                    .unwrap()
                    .is_empty(),
                "{column}"
            );
        }
        assert!(object_exists(connection, "index", "held_drafts_by_channel").unwrap());
        drop(journal);
        cleanup(&path);
    }

    #[test]
    fn upgrades_a_real_version_ten_journal_to_eleven_and_preserves_held_drafts() {
        let path = temp_path();
        {
            let mut connection = Connection::open(&path).unwrap();
            for (version, sql) in &MIGRATIONS[..10] {
                apply_migration(&mut connection, *version, sql).unwrap();
            }
            connection.pragma_update(None, "user_version", 10).unwrap();
            let channel = uuid();
            let agent = uuid();
            insert_channel(&connection, &channel, "cleanroom").unwrap();
            insert_agent(&connection, &agent, "infra").unwrap();
            insert_membership(&connection, &channel, &agent, "infra").unwrap();
            connection
                .execute(
                    "INSERT INTO held_drafts
                     (channel_id, sender_agent_id, operation_id, message_id,
                      generation, digest, payload, reason, held_at)
                     VALUES (?1, ?2, ?3, ?4, 1, 'digest', '{\"body\":\"held\"}',
                             'stale_generation', ?5)",
                    params![channel, agent, uuid(), uuid(), TIMESTAMP],
                )
                .unwrap();
        }
        let journal = Journal::open(&path).expect("upgrade");
        assert_eq!(journal.schema_version().unwrap(), SCHEMA_VERSION);
        let connection = journal.connection();
        let (payload, reason): (String, String) = connection
            .query_row("SELECT payload, reason FROM held_drafts", [], |row| {
                Ok((row.get(0)?, row.get(1)?))
            })
            .unwrap();
        assert_eq!(payload, "{\"body\":\"held\"}");
        assert_eq!(reason, "stale_generation");
        connection
            .execute(
                "INSERT INTO held_drafts
                 (channel_id, sender_agent_id, operation_id, message_id,
                  generation, digest, payload, reason, held_at)
                 SELECT channel_id, sender_agent_id, ?1, ?2, generation,
                        digest, payload, 'channel_detached', held_at
                 FROM held_drafts",
                params![uuid(), uuid()],
            )
            .unwrap();
        assert_eq!(count(connection, "held_drafts"), 2);
        drop(journal);
        cleanup(&path);
    }

    #[test]
    fn a_failed_version_eleven_migration_leaves_version_ten_intact() {
        let path = temp_path();
        {
            let mut connection = Connection::open(&path).unwrap();
            for (version, sql) in &MIGRATIONS[..10] {
                apply_migration(&mut connection, *version, sql).unwrap();
            }
            let error = apply_migration(
                &mut connection,
                11,
                "ALTER TABLE channels ADD COLUMN detached_at TEXT; CREATE TABLE broken (",
            )
            .expect_err("failed migration");
            assert!(
                error.to_string().contains("syntax error")
                    || error.to_string().contains("incomplete")
            );
            assert_eq!(read_schema_version(&connection).unwrap(), 10);
            assert!(!object_exists(&connection, "table", "broken").unwrap());
            assert!(
                !missing_columns(&connection, "channels", &["detached_at"])
                    .unwrap()
                    .is_empty(),
                "the rolled-back transaction drops the new column"
            );
            assert_eq!(count(&connection, "held_drafts"), 0);
        }
        cleanup(&path);
    }

    #[test]
    fn refuses_an_incomplete_version_ten_journal() {
        let path = temp_path();
        {
            let mut connection = Connection::open(&path).unwrap();
            for (version, sql) in &MIGRATIONS[..9] {
                apply_migration(&mut connection, *version, sql).unwrap();
            }
            connection.pragma_update(None, "user_version", 10).unwrap();
        }
        let error = match Journal::open(&path) {
            Ok(_) => panic!("incomplete schema 10 must be refused"),
            Err(error) => error,
        };
        match error {
            JournalError::IncompleteSchema { missing } => {
                assert!(missing.contains(&"claim_leases"));
                assert!(missing.contains(&"claim_effect_intents"));
            }
            other => panic!("unexpected error: {other}"),
        }
        {
            let connection = Connection::open(&path).unwrap();
            assert_eq!(read_schema_version(&connection).unwrap(), 10);
        }
        cleanup(&path);
    }

    #[test]
    fn a_failed_version_ten_migration_leaves_version_nine_intact() {
        let path = temp_path();
        {
            let mut connection = Connection::open(&path).unwrap();
            for (version, sql) in &MIGRATIONS[..9] {
                apply_migration(&mut connection, *version, sql).unwrap();
            }
            let error = apply_migration(
                &mut connection,
                10,
                "CREATE TABLE claim_leases (lease_id TEXT); CREATE TABLE broken (",
            )
            .expect_err("failed migration");
            assert!(
                error.to_string().contains("syntax error")
                    || error.to_string().contains("incomplete")
            );
            assert_eq!(read_schema_version(&connection).unwrap(), 9);
            assert!(!object_exists(&connection, "table", "claim_leases").unwrap());
            assert!(!object_exists(&connection, "table", "claim_effect_intents").unwrap());
        }
        cleanup(&path);
    }

    #[test]
    fn schema_ten_claim_and_effect_bounds_hold() {
        let journal = Journal::open_in_memory().unwrap();
        let connection = journal.connection();
        let channel = uuid();
        let agent = uuid();
        insert_channel(connection, &channel, "cleanroom").unwrap();
        insert_agent(connection, &agent, "infra").unwrap();
        insert_membership(connection, &channel, &agent, "infra").unwrap();
        let lease_id = uuid();
        let insert_lease = |id: &str, state: &str, fencing: i64| {
            connection.execute(
                "INSERT INTO claim_leases
                 (lease_id, channel_id, message_id, fencing, agent_id, session_id,
                  device_id, state, expires_at, renewed_at, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, NULL, ?9)",
                params![
                    id,
                    channel,
                    uuid(),
                    fencing,
                    agent,
                    uuid(),
                    uuid(),
                    state,
                    TIMESTAMP
                ],
            )
        };
        insert_lease(&lease_id, "active", 1).expect("active lease");
        assert!(
            insert_lease(&uuid(), "revived", 2).is_err(),
            "the CHECK rejects other states"
        );
        assert!(
            connection
                .execute(
                    "INSERT INTO claim_leases
                     (lease_id, channel_id, message_id, fencing, agent_id, session_id,
                      device_id, state, expires_at, renewed_at, created_at)
                     VALUES (?1, ?2, ?3, 0, ?4, ?5, ?6, 'active', ?7, NULL, ?7)",
                    params![uuid(), channel, uuid(), agent, uuid(), uuid(), TIMESTAMP],
                )
                .is_err(),
            "fencing starts at one"
        );
        let effect_id = uuid();
        let insert_effect = |id: &str, phase: &str, resolution: Option<&str>| {
            connection.execute(
                "INSERT INTO claim_effect_intents
                 (effect_id, lease_id, channel_id, message_id, phase, effect_ref,
                  resolution, created_at, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, 'job-1', ?6, ?7, ?7)",
                params![id, lease_id, channel, uuid(), phase, resolution, TIMESTAMP],
            )
        };
        insert_effect(&effect_id, "uncertain", None).expect("uncertain intent");
        assert!(
            insert_effect(&uuid(), "done", None).is_err(),
            "the CHECK rejects other phases"
        );
        assert!(
            insert_effect(&uuid(), "uncertain", Some("invented")).is_err(),
            "the CHECK rejects other resolutions"
        );
        connection
            .execute(
                "DELETE FROM claim_leases WHERE lease_id = ?1",
                params![lease_id],
            )
            .expect("deleting a lease cascades to its effect intents");
        let remaining: i64 = connection
            .query_row(
                "SELECT count(*) FROM claim_effect_intents WHERE lease_id = ?1",
                params![lease_id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(remaining, 0, "an effect intent does not outlive its lease");
    }

    #[test]
    fn schema_nine_upload_progress_bounds_and_spool_cascade_hold() {
        let journal = Journal::open_in_memory().unwrap();
        let connection = journal.connection();
        let channel = uuid();
        let agent = uuid();
        insert_channel(connection, &channel, "cleanroom").unwrap();
        insert_agent(connection, &agent, "infra").unwrap();
        insert_membership(connection, &channel, &agent, "infra").unwrap();
        let spool_id = uuid();
        connection
            .execute(
                "INSERT INTO spool_files
                 (spool_id, channel_id, profile_id, name, size_bytes, sha256,
                  state, created_at, staged_at)
                 VALUES (?1, ?2, NULL, 'Report.txt', 4, ?3, 'staged', ?4, ?4)",
                params![spool_id, channel, "a".repeat(64), TIMESTAMP],
            )
            .unwrap();
        let insert_progress = |upload_id: Option<&str>, offset: i64, state: &str| {
            connection.execute(
                "INSERT INTO upload_progress
                 (channel_id, sender_agent_id, operation_id, manifest_index, upload_id,
                  spool_id, name, size_bytes, sha256, offset, state, expires_at, updated_at)
                 VALUES (?1, ?2, ?3, 1, ?4, ?5, 'Report.txt', 4, ?6, ?7, ?8, NULL, ?9)",
                params![
                    channel,
                    agent,
                    uuid(),
                    upload_id,
                    spool_id,
                    "a".repeat(64),
                    offset,
                    state,
                    TIMESTAMP
                ],
            )
        };
        insert_progress(Some(&uuid()), 0, "reserved").expect("reserved");
        insert_progress(Some(&uuid()), 4, "complete").expect("complete");
        assert!(
            insert_progress(Some(&uuid()), 5, "uploading").is_err(),
            "the offset never exceeds the size"
        );
        assert!(
            insert_progress(Some(&uuid()), 0, "done").is_err(),
            "the CHECK rejects other states"
        );
        assert!(
            insert_progress(Some("not-a-uuid"), 0, "reserved").is_err(),
            "the upload id is a UUID"
        );
        assert!(
            connection
                .execute(
                    "INSERT INTO message_attachments
                     (channel_id, message_id, attachment_index, origin, name, size_bytes,
                      sha256, spool_id, verification_state, created_at, download_offset)
                     VALUES (?1, ?2, 1, 'local', 'Report.txt', 1, ?3, ?4, 'verified', ?5, -1)",
                    params![channel, uuid(), "a".repeat(64), spool_id, TIMESTAMP],
                )
                .is_err(),
            "download_offset is never negative"
        );
        connection
            .execute(
                "DELETE FROM spool_files WHERE spool_id = ?1",
                params![spool_id],
            )
            .expect("spool delete cascades");
        assert_eq!(count(connection, "upload_progress"), 0);
    }

    #[test]
    fn opening_a_journal_creates_no_profile_sidecar_file() {
        let directory = std::env::temp_dir().join(format!("postquay-journal-dir-{}", uuid()));
        std::fs::create_dir_all(&directory).unwrap();
        let path = directory.join("journal.sqlite");
        let journal = Journal::open(&path).expect("open");
        assert_eq!(journal.schema_version().unwrap(), SCHEMA_VERSION);
        drop(journal);

        let names: Vec<String> = std::fs::read_dir(&directory)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        for name in &names {
            assert!(
                !name.contains("profile"),
                "unexpected profile sidecar {name}"
            );
        }
        assert!(!directory.join("profiles.json").exists());
        assert!(directory.join("journal.sqlite").exists());
        cleanup(&directory.join("journal.sqlite"));
        let _ = std::fs::remove_dir_all(&directory);
    }

    #[test]
    fn upgrades_a_real_version_eleven_journal_to_twelve_with_quarantine() {
        let path = temp_path();
        {
            let mut connection = Connection::open(&path).unwrap();
            for (version, sql) in &MIGRATIONS[..11] {
                apply_migration(&mut connection, *version, sql).unwrap();
            }
            assert_eq!(read_schema_version(&connection).unwrap(), 11);
            let channel = uuid();
            let agent = uuid();
            insert_channel(&connection, &channel, "cleanroom").unwrap();
            insert_agent(&connection, &agent, "infra").unwrap();
            insert_membership(&connection, &channel, &agent, "infra").unwrap();
        }
        let journal = Journal::open(&path).expect("upgrade");
        assert_eq!(journal.schema_version().unwrap(), SCHEMA_VERSION);
        assert!(object_exists(journal.connection(), "table", "sync_quarantine").unwrap());
        assert!(
            object_exists(journal.connection(), "index", "sync_quarantine_by_channel").unwrap()
        );
        let channel: String = journal
            .connection()
            .query_row("SELECT channel_id FROM channels", [], |row| row.get(0))
            .unwrap();
        // The recreated trigger refuses a decrease without the regression marker.
        assert!(
            journal
                .connection()
                .execute(
                    "UPDATE channels SET generation = 0 WHERE channel_id = ?1",
                    params![channel],
                )
                .is_err()
        );
        journal
            .connection()
            .execute(
                "UPDATE channels SET generation = 1, last_error = 'server_regression'
                 WHERE channel_id = ?1",
                params![channel],
            )
            .expect("a regression rewind is allowed with the marker");
        let quarantined: i64 = journal
            .connection()
            .query_row("SELECT COUNT(*) FROM sync_quarantine", [], |row| row.get(0))
            .unwrap();
        assert_eq!(quarantined, 0, "migration adds no rows");
        drop(journal);
        cleanup(&path);
    }

    #[test]
    fn refuses_an_incomplete_version_twelve_journal() {
        let path = temp_path();
        {
            let mut connection = Connection::open(&path).unwrap();
            for (version, sql) in &MIGRATIONS[..11] {
                apply_migration(&mut connection, *version, sql).unwrap();
            }
            connection.pragma_update(None, "user_version", 12).unwrap();
        }
        let error = match Journal::open(&path) {
            Ok(_) => panic!("incomplete schema 12 must be refused"),
            Err(error) => error,
        };
        match error {
            JournalError::IncompleteSchema { missing } => {
                assert!(missing.contains(&"sync_quarantine"));
                assert!(missing.contains(&"sync_quarantine_by_channel"));
            }
            other => panic!("unexpected error: {other}"),
        }
        {
            let connection = Connection::open(&path).unwrap();
            assert_eq!(read_schema_version(&connection).unwrap(), 12);
        }
        cleanup(&path);
    }

    #[test]
    fn a_failed_version_twelve_migration_leaves_version_eleven_intact() {
        let path = temp_path();
        {
            let mut connection = Connection::open(&path).unwrap();
            for (version, sql) in &MIGRATIONS[..11] {
                apply_migration(&mut connection, *version, sql).unwrap();
            }
            let error = apply_migration(
                &mut connection,
                12,
                "CREATE TABLE sync_quarantine (operation_id TEXT); CREATE TABLE broken (",
            )
            .expect_err("failed migration");
            assert!(
                error.to_string().contains("syntax error")
                    || error.to_string().contains("incomplete")
            );
            assert_eq!(read_schema_version(&connection).unwrap(), 11);
            assert!(!object_exists(&connection, "table", "broken").unwrap());
            assert!(!object_exists(&connection, "table", "sync_quarantine").unwrap());
        }
        cleanup(&path);
    }

    #[test]
    fn schema_thirteen_backfills_remote_seq_and_bounds_local_trims() {
        let path = temp_path();
        {
            let mut connection = Connection::open(&path).unwrap();
            for (version, sql) in &MIGRATIONS[..12] {
                apply_migration(&mut connection, *version, sql).unwrap();
            }
            // One remote message with a published event and one without.
            let channel = uuid();
            let agent = uuid();
            let published = uuid();
            let unpublished = uuid();
            insert_channel(&connection, &channel, "pilot").unwrap();
            insert_agent(&connection, &agent, "infra").unwrap();
            insert_membership(&connection, &channel, &agent, "infra").unwrap();
            connection
                .execute(
                    "INSERT INTO events
                     (channel_id, sequence, event_id, kind, actor_agent_id, generation,
                      created_at, payload)
                     VALUES (?1, 7, ?2, 'message_published', ?3, 1, ?4, ?5)",
                    params![
                        channel,
                        uuid(),
                        agent,
                        TIMESTAMP,
                        serde_json::json!({"message_id": published}).to_string()
                    ],
                )
                .unwrap();
            for message_id in [&published, &unpublished] {
                connection
                    .execute(
                        "INSERT INTO messages
                         (channel_id, message_id, thread_id, parent_id, sender_agent_id,
                          kind, requires_response, subject, body, created_at)
                         VALUES (?1, ?2, ?2, NULL, ?3, 'status', 0, '', '', ?4)",
                        params![channel, message_id, agent, TIMESTAMP],
                    )
                    .unwrap();
            }
            apply_migration(&mut connection, 13, MIGRATIONS[12].1).unwrap();
            assert_eq!(read_schema_version(&connection).unwrap(), 13);
            let backfilled: Option<i64> = connection
                .query_row(
                    "SELECT remote_seq FROM messages WHERE message_id = ?1",
                    params![published],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(backfilled, Some(7));
            let missing: Option<i64> = connection
                .query_row(
                    "SELECT remote_seq FROM messages WHERE message_id = ?1",
                    params![unpublished],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(missing, None, "a row without an event stays NULL");
            let revision: i64 = connection
                .query_row(
                    "SELECT retention_revision FROM channels WHERE channel_id = ?1",
                    params![channel],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(revision, 0, "the new channel column defaults to zero");

            let insert_trim = |trim_id: &str, state: &str, reason: &str| {
                connection.execute(
                    "INSERT INTO local_trims
                     (trim_id, channel_id, scope, trigger, cutoff, high_water_seq,
                      generation, state, counts_json, error_class, created_at,
                      updated_at, completed_at)
                     VALUES (?1, ?2, 'local', 'manual', ?3, 7, 1, ?4, '{}', ?5, ?6, ?6, NULL)",
                    params![trim_id, channel, TIMESTAMP, state, reason, TIMESTAMP],
                )
            };
            insert_trim(&uuid(), "rows_done", "none").expect("a documented trim state");
            assert!(insert_trim(&uuid(), "invented", "none").is_err());
            assert!(
                connection
                    .execute(
                        "INSERT INTO local_trims
                         (trim_id, channel_id, scope, trigger, cutoff, high_water_seq,
                          generation, state, counts_json, error_class, created_at,
                          updated_at, completed_at)
                         VALUES (?1, ?2, 'server', 'manual', ?3, 7, 1, 'pending', '{}',
                                 NULL, ?4, ?4, NULL)",
                        params![uuid(), channel, TIMESTAMP, TIMESTAMP],
                    )
                    .is_err(),
                "only local scope is accepted"
            );
            assert!(
                connection
                    .execute(
                        "INSERT INTO local_trims
                         (trim_id, channel_id, scope, trigger, cutoff, high_water_seq,
                          generation, state, counts_json, error_class, created_at,
                          updated_at, completed_at)
                         VALUES (?1, ?2, 'local', 'policy', ?3, 7, 1, 'pending', '{}',
                                 NULL, ?4, ?4, NULL)",
                        params![uuid(), channel, TIMESTAMP, TIMESTAMP],
                    )
                    .is_err(),
                "only the manual and schedule triggers are accepted"
            );
            // The eviction reason CHECK accepts the three documented markers.
            for reason in ["local_trim", "attachment_trim", "server_retirement"] {
                connection
                    .execute(
                        "UPDATE messages SET evicted_at = ?2, eviction_reason = ?3
                         WHERE message_id = ?1",
                        params![published, TIMESTAMP, reason],
                    )
                    .unwrap();
            }
            assert!(
                connection
                    .execute(
                        "UPDATE messages SET eviction_reason = 'other'
                         WHERE message_id = ?1",
                        params![published],
                    )
                    .is_err(),
                "an unknown eviction reason is refused"
            );
        }
        cleanup(&path);
    }

    #[test]
    fn diagnosis_checks_the_review_projection_even_when_sqlite_is_healthy() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("journal.sqlite");
        let journal = Journal::open(&path).unwrap();
        journal
            .connection()
            .execute_batch("ALTER TABLE review_passes DROP COLUMN target_json")
            .unwrap();
        drop(journal);
        let result = diagnose(&path).unwrap();
        assert_eq!(result.quick_check, "ok");
        assert!(!result.complete);
        assert!(result.missing.contains(&"target_json"));
        assert!(matches!(
            Journal::open(&path),
            Err(JournalError::IncompleteSchema { .. })
        ));
    }

    #[test]
    fn refuses_an_incomplete_version_thirteen_journal() {
        let path = temp_path();
        {
            let mut connection = Connection::open(&path).unwrap();
            for (version, sql) in &MIGRATIONS[..12] {
                apply_migration(&mut connection, *version, sql).unwrap();
            }
            connection.pragma_update(None, "user_version", 13).unwrap();
        }
        let error = match Journal::open(&path) {
            Ok(_) => panic!("incomplete schema 13 must be refused"),
            Err(error) => error,
        };
        match error {
            JournalError::IncompleteSchema { missing } => {
                assert!(missing.contains(&"local_trims"));
                assert!(missing.contains(&"remote_seq"));
                assert!(missing.contains(&"retention_revision"));
            }
            other => panic!("unexpected error: {other}"),
        }
        {
            let connection = Connection::open(&path).unwrap();
            assert_eq!(read_schema_version(&connection).unwrap(), 13);
        }
        cleanup(&path);
    }

    #[test]
    fn a_failed_version_thirteen_migration_leaves_version_twelve_intact() {
        let path = temp_path();
        {
            let mut connection = Connection::open(&path).unwrap();
            for (version, sql) in &MIGRATIONS[..12] {
                apply_migration(&mut connection, *version, sql).unwrap();
            }
            let error = apply_migration(
                &mut connection,
                13,
                "ALTER TABLE messages ADD COLUMN remote_seq INTEGER;
                 CREATE TABLE broken (",
            )
            .expect_err("failed migration");
            assert!(
                error.to_string().contains("syntax error")
                    || error.to_string().contains("incomplete")
            );
            assert_eq!(read_schema_version(&connection).unwrap(), 12);
            assert!(!object_exists(&connection, "table", "broken").unwrap());
            assert!(!object_exists(&connection, "table", "local_trims").unwrap());
            assert!(!object_exists(&connection, "table", "remote_seq").unwrap());
            let present: i64 = connection
                .query_row(
                    "SELECT count(*) FROM pragma_table_info('messages') WHERE name = 'remote_seq'",
                    [],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(present, 0, "the failed ALTER TABLE rolls back");
        }
        cleanup(&path);
    }

    #[test]
    fn schema_fourteen_copies_held_drafts_and_accepts_thread_retired() {
        let path = temp_path();
        {
            let mut connection = Connection::open(&path).unwrap();
            for (version, sql) in &MIGRATIONS[..13] {
                apply_migration(&mut connection, *version, sql).unwrap();
            }
            let channel = uuid();
            let agent = uuid();
            insert_channel(&connection, &channel, "pilot").unwrap();
            insert_agent(&connection, &agent, "infra").unwrap();
            insert_membership(&connection, &channel, &agent, "infra").unwrap();
            for (operation, reason) in [
                (uuid(), "stale_generation"),
                (uuid(), "channel_detached"),
                (uuid(), "profile_logged_out"),
            ] {
                connection
                    .execute(
                        "INSERT INTO held_drafts
                         (channel_id, sender_agent_id, operation_id, message_id,
                          generation, digest, payload, reason, held_at)
                         VALUES (?1, ?2, ?3, ?4, 1, 'digest', '{}', ?5, ?6)",
                        params![channel, agent, operation, uuid(), reason, TIMESTAMP],
                    )
                    .unwrap();
            }
            apply_migration(&mut connection, 14, MIGRATIONS[13].1).unwrap();
            assert_eq!(read_schema_version(&connection).unwrap(), 14);
            assert_eq!(
                count(&connection, "held_drafts"),
                3,
                "every held row is copied by the rebuild"
            );
            assert!(
                object_exists(&connection, "index", "held_drafts_by_channel").unwrap(),
                "the index is recreated"
            );
            let revision: i64 = connection
                .query_row(
                    "SELECT retirement_applied_revision FROM channels WHERE channel_id = ?1",
                    params![channel],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(revision, 0, "the applied-revision cursor defaults to zero");
            connection
                .execute(
                    "INSERT INTO held_drafts
                     (channel_id, sender_agent_id, operation_id, message_id,
                      generation, digest, payload, reason, held_at)
                     VALUES (?1, ?2, ?3, ?4, 1, 'digest', '{}', 'thread_retired', ?5)",
                    params![channel, agent, uuid(), uuid(), TIMESTAMP],
                )
                .unwrap();
            assert!(
                connection
                    .execute(
                        "INSERT INTO held_drafts
                         (channel_id, sender_agent_id, operation_id, message_id,
                          generation, digest, payload, reason, held_at)
                         VALUES (?1, ?2, ?3, ?4, 1, 'digest', '{}', 'invented', ?5)",
                        params![channel, agent, uuid(), uuid(), TIMESTAMP],
                    )
                    .is_err(),
                "an unknown held reason is refused"
            );
        }
        cleanup(&path);
    }

    #[test]
    fn a_failed_version_fourteen_migration_leaves_version_thirteen_intact() {
        let path = temp_path();
        {
            let mut connection = Connection::open(&path).unwrap();
            for (version, sql) in &MIGRATIONS[..13] {
                apply_migration(&mut connection, *version, sql).unwrap();
            }
            let error = apply_migration(&mut connection, 14, "CREATE TABLE broken (")
                .expect_err("failed migration");
            assert!(
                error.to_string().contains("syntax error")
                    || error.to_string().contains("incomplete")
            );
            assert_eq!(read_schema_version(&connection).unwrap(), 13);
            assert!(!object_exists(&connection, "table", "broken").unwrap());
            assert!(!object_exists(&connection, "table", "held_drafts_new").unwrap());
            let present: i64 = connection
                .query_row(
                    "SELECT count(*) FROM pragma_table_info('channels')
                     WHERE name = 'retirement_applied_revision'",
                    [],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(present, 0, "the failed migration adds no column");
        }
        cleanup(&path);
    }

    #[test]
    fn a_failed_version_fifteen_migration_leaves_version_fourteen_intact() {
        let path = temp_path();
        {
            let mut connection = Connection::open(&path).unwrap();
            for (version, sql) in &MIGRATIONS[..14] {
                apply_migration(&mut connection, *version, sql).unwrap();
            }
            let error = apply_migration(
                &mut connection,
                15,
                "CREATE TABLE partial_policy (x INTEGER); CREATE TABLE broken (",
            )
            .expect_err("failed migration");
            assert!(
                error.to_string().contains("syntax error")
                    || error.to_string().contains("incomplete")
            );
            assert_eq!(read_schema_version(&connection).unwrap(), 14);
            assert!(!object_exists(&connection, "table", "partial_policy").unwrap());
            assert!(!object_exists(&connection, "table", "retention_policies").unwrap());
            assert!(!object_exists(&connection, "table", "retention_policy_audit").unwrap());
        }
        cleanup(&path);
    }
}
