//! Forward-only migrations for the server database.
//!
//! The database is identified by `PRAGMA application_id = 0x50515356` ("PQSV")
//! and versioned by `PRAGMA user_version`. A newer schema, a nonempty database
//! without a schema version, a foreign application ID and an incomplete schema
//! are refused without being modified. Each migration runs in one transaction
//! and sets its version inside that transaction, so a failure leaves the
//! previous version and no partial objects.

use rusqlite::{Connection, OptionalExtension};
use std::fmt;

pub const SCHEMA_VERSION: i64 = 52;
pub const APPLICATION_ID: i64 = 0x5051_5356;

const MIGRATIONS: &[(i64, &str)] = &[
    (1, include_str!("schema/001_init.sql")),
    (2, include_str!("schema/002_auth.sql")),
    (3, include_str!("schema/003_tenancy.sql")),
    (4, include_str!("schema/004_membership.sql")),
    (5, include_str!("schema/005_attribution.sql")),
    (6, include_str!("schema/006_messages.sql")),
    (7, include_str!("schema/007_uploads.sql")),
    (8, include_str!("schema/008_claims.sql")),
    (9, include_str!("schema/009_coordination.sql")),
    (10, include_str!("schema/010_transitions.sql")),
    (11, include_str!("schema/011_lifecycle.sql")),
    (12, include_str!("schema/012_purge.sql")),
    (13, include_str!("schema/013_retention.sql")),
    (14, include_str!("schema/014_retention_jobs.sql")),
    (15, include_str!("schema/015_retention_policy.sql")),
    (16, include_str!("schema/016_keys.sql")),
    (17, include_str!("schema/017_passwords.sql")),
    (18, include_str!("schema/018_transfer_index.sql")),
    (19, include_str!("schema/019_upload_published.sql")),
    (20, include_str!("schema/020_upload_retired.sql")),
    (
        21,
        include_str!("schema/021_message_retirements_job_index.sql"),
    ),
    (
        22,
        include_str!("schema/022_uploads_channel_message_index.sql"),
    ),
    (23, include_str!("schema/023_purge_channel_indexes.sql")),
    (
        24,
        include_str!("schema/024_agent_ops_and_previews_index.sql"),
    ),
    (25, include_str!("schema/025_auth_and_web_indexes.sql")),
    (26, include_str!("schema/026_query_plan_indexes.sql")),
    (27, include_str!("schema/027_purge_jobs_by_channel.sql")),
    (
        28,
        include_str!("schema/028_agent_names_and_work_holder_indexes.sql"),
    ),
    (29, include_str!("schema/029_work_reconcile_required.sql")),
    (30, include_str!("schema/030_coordination_view_indexes.sql")),
    (
        31,
        include_str!("schema/031_claims_and_effects_indexes.sql"),
    ),
    (32, include_str!("schema/032_task_memory.sql")),
    (33, include_str!("schema/033_task_updates.sql")),
    (34, include_str!("schema/034_shared_task_retention.sql")),
    (35, include_str!("schema/035_revision_reviews.sql")),
    (36, include_str!("schema/036_review_purge_inventory.sql")),
    (37, include_str!("../schema_031.sql")),
    (38, include_str!("schema/038_fleets.sql")),
    (39, include_str!("schema/039_fleet_mobility.sql")),
    (40, include_str!("schema/040_fleet_activity.sql")),
    (41, include_str!("schema/041_content_policy.sql")),
    (42, include_str!("schema/042_pinned_decisions.sql")),
    (43, include_str!("schema/043_fleet_checklist.sql")),
    (44, include_str!("schema/044_fleet_handoffs.sql")),
    (45, include_str!("schema/045_fleet_allocations.sql")),
    (46, include_str!("schema/046_fleet_touched_paths.sql")),
    (47, include_str!("schema/047_fleet_audit.sql")),
    (48, include_str!("schema/048_action_approvals.sql")),
    (49, include_str!("schema/049_fleet_operator_sends.sql")),
    (50, include_str!("schema/050_github_bridge.sql")),
    (51, include_str!("schema/051_coordinator_conversations.sql")),
    (52, include_str!("schema/052_project_broker.sql")),
];

const V1_TABLES: &[&str] = &["organisations", "channels", "events"];
const V1_INDEXES: &[&str] = &["events_by_kind"];
const V1_TRIGGERS: &[&str] = &[
    "events_contiguous",
    "events_immutable_update",
    "events_immutable_delete",
    "channels_head_matches_max",
];

const V2_TABLES: &[&str] = &[
    "accounts",
    "devices",
    "refresh_credentials",
    "access_tokens",
];
/// Dropped by migration 016 with OpenID sign-in.
const V2_ONLY_TABLES: &[&str] = &["exchanged_id_tokens"];
const V2_INDEXES: &[&str] = &[
    "accounts_by_subject",
    "devices_by_account",
    "refresh_by_device",
    "access_by_device",
];

const V3_TABLES: &[&str] = &["org_memberships", "device_org_grants", "org_audit"];
const V3_INDEXES: &[&str] = &[
    "active_human_admins",
    "device_org_grant_active",
    "device_org_grants_by_org",
    "org_audit_by_org",
];

const V4_TABLES: &[&str] = &[
    "channel_agents",
    "channel_agent_names",
    "channel_memberships",
    "invitations",
];
const V4_INDEXES: &[&str] = &[
    "channels_by_org_name",
    "channels_by_operation",
    "channel_memberships_by_account",
    "channel_memberships_by_visible",
    "pending_invitation_name",
    "invitations_by_expiry",
    "invitations_by_channel",
];
const V4_CHANNEL_COLUMNS: &[&str] = &[
    "name",
    "display_name",
    "visibility",
    "history_policy",
    "created_by",
    "state",
    "operation_id",
    "operation_digest",
];

const V5_TABLES: &[&str] = &["agent_sessions"];
const V5_INDEXES: &[&str] = &["agent_sessions_active", "agent_sessions_by_channel"];

const V6_TABLES: &[&str] = &["messages", "message_receipts"];
const V6_TRIGGERS: &[&str] = &["messages_immutable_update", "messages_immutable_delete"];

const V7_TABLES: &[&str] = &["uploads", "blobs", "message_attachments"];
const V7_INDEXES: &[&str] = &["uploads_by_channel", "uploads_expiry"];
const V7_TRIGGERS: &[&str] = &[
    "blobs_immutable_update",
    "blobs_immutable_delete",
    "message_attachments_immutable_update",
    "message_attachments_immutable_delete",
];

const V8_TABLES: &[&str] = &[
    "work_assignments",
    "claims",
    "claim_fencing_counters",
    "claim_effects",
    "mutation_receipts",
];
const V8_INDEXES: &[&str] = &[
    "claims_one_active",
    "claims_by_message",
    "claim_effects_by_message",
    "mutation_receipts_by_account",
];

const V9_TABLES: &[&str] = &[
    "channel_coordinators",
    "coordinator_leases",
    "notice_receipts",
];
const V9_INDEXES: &[&str] = &[
    "coordinator_leases_one_active",
    "coordinator_leases_by_channel",
    "coordinator_leases_by_session",
    "notice_receipts_by_recipient",
    "notice_receipts_undelivered",
];

const V10_TABLES: &[&str] = &[
    "transition_previews",
    "transfer_proposals",
    "proposal_items",
    "proposal_approvals",
    "named_duties",
    "override_audit",
];
const V10_INDEXES: &[&str] = &[
    "transition_previews_by_actor",
    "transition_previews_by_expiry",
    "transfer_proposals_by_channel",
    "transfer_proposals_by_target",
    "named_duties_unique_active",
    "named_duties_by_channel",
    "override_audit_by_channel",
];

const V11_TABLES: &[&str] = &["channel_lifecycle", "lifecycle_tickets", "lifecycle_audit"];
const V11_INDEXES: &[&str] = &[
    "lifecycle_tickets_by_actor",
    "lifecycle_tickets_by_expiry",
    "lifecycle_audit_by_channel",
];

const V12_TABLES: &[&str] = &[
    "purge_jobs",
    "purge_inventory",
    "purge_approvals",
    "channel_tombstones",
];
const V12_INDEXES: &[&str] = &["purge_jobs_one_active", "purge_jobs_by_phase"];
const V12_PURGE_DELETE_TRIGGERS: &[&str] = &[
    "events_immutable_delete",
    "messages_immutable_delete",
    "blobs_immutable_delete",
    "message_attachments_immutable_delete",
];

const V13_TABLES: &[&str] = &["channel_retention", "retention_previews", "retention_audit"];
const V13_INDEXES: &[&str] = &[
    "retention_previews_by_actor",
    "retention_previews_by_expiry",
    "retention_audit_by_channel",
    "messages_by_thread",
];
const V13_TRIGGERS: &[&str] = &["channels_retention_row"];

const V14_TABLES: &[&str] = &["trim_jobs", "trim_items", "message_retirements"];
const V14_INDEXES: &[&str] = &[
    "trim_jobs_one_active",
    "trim_jobs_by_phase",
    "trim_items_by_state",
    "message_retirements_by_thread",
    "message_retirements_by_revision",
];
const V14_DELETE_TRIGGERS: &[&str] = &[
    "messages_immutable_delete",
    "message_attachments_immutable_delete",
    "blobs_immutable_delete",
];
const V14_REBUILT_TABLES: &[&str] = &["message_receipts", "claim_fencing_counters"];

const V15_TABLES: &[&str] = &["retention_policies"];
const V15_INDEXES: &[&str] = &["retention_policies_by_due", "retention_policies_by_org"];

const V16_TABLES: &[&str] = &[
    "server_settings",
    "invites",
    "script_keys",
    "passkeys",
    "passkey_challenges",
    "web_sessions",
    "web_links",
    "approvals",
];
const V16_INDEXES: &[&str] = &[
    "invites_by_account",
    "script_keys_by_org",
    "script_keys_by_device",
    "passkeys_by_account",
    "web_sessions_by_account",
    "web_sessions_by_device",
    "approvals_by_digest",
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

/// Whether another process already brought this database to this version.
pub fn is_current(connection: &Connection) -> bool {
    read_application_id(connection).is_ok_and(|id| id == APPLICATION_ID)
        && read_user_version(connection).is_ok_and(|version| version == SCHEMA_VERSION)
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

    // Refuse an incomplete current schema before applying anything. Otherwise
    // a damaged version-1 database could gain version-2 tables and a bumped
    // version before the post-migration validation rejects it.
    validate_objects(connection, version)?;

    for (target, sql) in MIGRATIONS {
        if *target > version {
            apply_one(connection, *target, sql)?;
        }
    }

    validate(connection, SCHEMA_VERSION)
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

fn validate(connection: &Connection, version: i64) -> Result<i64, MigrationError> {
    let found = read_user_version(connection)?;
    if found != version {
        return Err(MigrationError::InvalidSchema {
            missing: vec![format!("schema version {version}")],
        });
    }
    let application_id = read_application_id(connection)?;
    if application_id != APPLICATION_ID {
        return Err(MigrationError::ForeignDatabase {
            found: application_id,
        });
    }

    validate_objects(connection, version)?;
    Ok(version)
}

/// Validate the schema objects expected at `version` without touching the
/// database. Version 0 is an empty database; version 1 requires the F-018
/// objects; version 2 additionally requires the F-019 objects; version 3
/// requires the F-020 tenancy objects and the org-scoped credential columns;
/// version 4 requires the F-021 channel, membership and invitation objects;
/// version 5 requires F-064's agent session table and its indexes; version 6
/// requires F-023's messages, receipts and immutability triggers; version 7
/// requires F-029's uploads, blobs and committed attachment objects; version 8
/// requires F-033's work ownership, claims, fencing, effects and shared
/// mutation receipts; version 9 requires F-034's channel coordinator row, role
/// lease and notice receipts; version 10 requires F-035's transition previews,
/// transfer proposals, side-specific approvals, named duties and override
/// audit; version 11 requires F-040's channel lifecycle, one-use action tickets,
/// lifecycle audit and the credential sign-in time; version 12 requires F-041's
/// purge job, inventory, approvals, tombstones and purge-aware delete triggers;
/// version 13 requires F-044's retention revision, preview tickets, audit and
/// message index; version 14 requires F-046's trim job, items, retirement
/// records, scoped delete triggers and the receipts/fencing rebuild.
fn validate_objects(connection: &Connection, version: i64) -> Result<(), MigrationError> {
    if version == 0 {
        return Ok(());
    }

    let mut missing = Vec::new();
    for table in V1_TABLES {
        if !object_exists(connection, "table", table)? {
            missing.push(format!("table {table}"));
        }
    }
    for index in V1_INDEXES {
        if !object_exists(connection, "index", index)? {
            missing.push(format!("index {index}"));
        }
    }
    for trigger in V1_TRIGGERS {
        if !object_exists(connection, "trigger", trigger)? {
            missing.push(format!("trigger {trigger}"));
        }
    }
    if (2..16).contains(&version) {
        for table in V2_ONLY_TABLES {
            if !object_exists(connection, "table", table)? {
                missing.push(format!("table {table}"));
            }
        }
    }
    if version >= 2 {
        for table in V2_TABLES {
            if !object_exists(connection, "table", table)? {
                missing.push(format!("table {table}"));
            }
        }
        for index in V2_INDEXES {
            if !object_exists(connection, "index", index)? {
                missing.push(format!("index {index}"));
            }
        }
    }
    if version >= 3 {
        for table in V3_TABLES {
            if !object_exists(connection, "table", table)? {
                missing.push(format!("table {table}"));
            }
        }
        for index in V3_INDEXES {
            if !object_exists(connection, "index", index)? {
                missing.push(format!("index {index}"));
            }
        }
        for table in ["refresh_credentials", "access_tokens"] {
            if !column_exists(connection, table, "org_id")? {
                missing.push(format!("column {table}.org_id"));
            }
        }
    }
    if version >= 4 {
        for table in V4_TABLES {
            if !object_exists(connection, "table", table)? {
                missing.push(format!("table {table}"));
            }
        }
        for index in V4_INDEXES {
            if !object_exists(connection, "index", index)? {
                missing.push(format!("index {index}"));
            }
        }
        for column in V4_CHANNEL_COLUMNS {
            if !column_exists(connection, "channels", column)? {
                missing.push(format!("column channels.{column}"));
            }
        }
    }
    if version >= 5 {
        for table in V5_TABLES {
            if !object_exists(connection, "table", table)? {
                missing.push(format!("table {table}"));
            }
        }
        for index in V5_INDEXES {
            if !object_exists(connection, "index", index)? {
                missing.push(format!("index {index}"));
            }
        }
    }
    if version >= 6 {
        for table in V6_TABLES {
            if !object_exists(connection, "table", table)? {
                missing.push(format!("table {table}"));
            }
        }
        for trigger in V6_TRIGGERS {
            if !object_exists(connection, "trigger", trigger)? {
                missing.push(format!("trigger {trigger}"));
            }
        }
    }
    if version >= 7 {
        for table in V7_TABLES {
            if !object_exists(connection, "table", table)? {
                missing.push(format!("table {table}"));
            }
        }
        for index in V7_INDEXES {
            if !object_exists(connection, "index", index)? {
                missing.push(format!("index {index}"));
            }
        }
        for trigger in V7_TRIGGERS {
            if !object_exists(connection, "trigger", trigger)? {
                missing.push(format!("trigger {trigger}"));
            }
        }
    }
    if version >= 8 {
        for table in V8_TABLES {
            if !object_exists(connection, "table", table)? {
                missing.push(format!("table {table}"));
            }
        }
        for index in V8_INDEXES {
            if !object_exists(connection, "index", index)? {
                missing.push(format!("index {index}"));
            }
        }
    }
    if version >= 9 {
        for table in V9_TABLES {
            if !object_exists(connection, "table", table)? {
                missing.push(format!("table {table}"));
            }
        }
        for index in V9_INDEXES {
            if !object_exists(connection, "index", index)? {
                missing.push(format!("index {index}"));
            }
        }
    }
    if version >= 10 {
        for table in V10_TABLES {
            if !object_exists(connection, "table", table)? {
                missing.push(format!("table {table}"));
            }
        }
        for index in V10_INDEXES {
            if !object_exists(connection, "index", index)? {
                missing.push(format!("index {index}"));
            }
        }
    }
    if version >= 11 {
        for table in V11_TABLES {
            if !object_exists(connection, "table", table)? {
                missing.push(format!("table {table}"));
            }
        }
        for index in V11_INDEXES {
            if !object_exists(connection, "index", index)? {
                missing.push(format!("index {index}"));
            }
        }
        if !column_exists(connection, "refresh_credentials", "authenticated_at")? {
            missing.push("column refresh_credentials.authenticated_at".to_owned());
        }
    }
    if version >= 12 {
        for table in V12_TABLES {
            if !object_exists(connection, "table", table)? {
                missing.push(format!("table {table}"));
            }
        }
        for index in V12_INDEXES {
            if !object_exists(connection, "index", index)? {
                missing.push(format!("index {index}"));
            }
        }
        for trigger in V12_PURGE_DELETE_TRIGGERS {
            match trigger_sql(connection, trigger)? {
                Some(sql) if sql.contains("phase = 'purging'") => {}
                _ => missing.push(format!("purge-aware trigger {trigger}")),
            }
        }
    }
    if version >= 13 {
        for table in V13_TABLES {
            if !object_exists(connection, "table", table)? {
                missing.push(format!("table {table}"));
            }
        }
        for index in V13_INDEXES {
            if !object_exists(connection, "index", index)? {
                missing.push(format!("index {index}"));
            }
        }
        for trigger in V13_TRIGGERS {
            if !object_exists(connection, "trigger", trigger)? {
                missing.push(format!("trigger {trigger}"));
            }
        }
        if !column_exists(connection, "channel_retention", "revision")? {
            missing.push("column channel_retention.revision".to_owned());
        }
        if !column_exists(connection, "retention_previews", "eligible_digest")? {
            missing.push("column retention_previews.eligible_digest".to_owned());
        }
    }
    if version >= 14 {
        for table in V14_TABLES {
            if !object_exists(connection, "table", table)? {
                missing.push(format!("table {table}"));
            }
        }
        for index in V14_INDEXES {
            if !object_exists(connection, "index", index)? {
                missing.push(format!("index {index}"));
            }
        }
        for trigger in V14_DELETE_TRIGGERS {
            let valid = match trigger_sql(connection, trigger)? {
                Some(sql) if sql.contains("phase = 'purging'") => {
                    if *trigger == "blobs_immutable_delete" {
                        sql.contains("'reclaiming'") && sql.contains("message_attachments")
                    } else {
                        sql.contains("trim_items")
                    }
                }
                _ => false,
            };
            if !valid {
                missing.push(format!("trim-aware trigger {trigger}"));
            }
        }
        // The rebuilt content-free tables must no longer reference `messages`,
        // so a receipt or fencing number survives retirement.
        for table in V14_REBUILT_TABLES {
            for (referenced, _from) in foreign_keys(connection, table)? {
                if referenced == "messages" {
                    missing.push(format!("rebuilt table {table} still references messages"));
                }
            }
        }
        if !column_exists(connection, "message_receipts", "seq")? {
            missing.push("column message_receipts.seq".to_owned());
        }
        if !column_exists(connection, "claim_fencing_counters", "last_fencing")? {
            missing.push("column claim_fencing_counters.last_fencing".to_owned());
        }
    }
    if version >= 15 {
        for table in V15_TABLES {
            if !object_exists(connection, "table", table)? {
                missing.push(format!("table {table}"));
            }
        }
        for index in V15_INDEXES {
            if !object_exists(connection, "index", index)? {
                missing.push(format!("index {index}"));
            }
        }
        for column in [
            "channel_id",
            "enabled",
            "min_age_seconds",
            "max_batch_threads",
            "max_batch_bytes",
            "interval_seconds",
            "granted_by_account_id",
            "expires_at",
            "next_due_at",
            "pause_reason",
            "last_report_json",
        ] {
            if !column_exists(connection, "retention_policies", column)? {
                missing.push(format!("column retention_policies.{column}"));
            }
        }
    }
    if version >= 16 {
        for table in V16_TABLES {
            if !object_exists(connection, "table", table)? {
                missing.push(format!("table {table}"));
            }
        }
        for index in V16_INDEXES {
            if !object_exists(connection, "index", index)? {
                missing.push(format!("index {index}"));
            }
        }
        if !column_exists(connection, "refresh_credentials", "key_id")? {
            missing.push("column refresh_credentials.key_id".to_owned());
        }
    }
    if version >= 17 {
        if !object_exists(connection, "table", "passwords")? {
            missing.push("table passwords".to_owned());
        }
        if !object_exists(connection, "index", "passwords_by_account")? {
            missing.push("index passwords_by_account".to_owned());
        }
    }
    if version >= 18 {
        for index in [
            "events_work_transferred",
            "events_by_thread",
            "uploads_by_blob",
            "claim_effects_by_lease",
            "claim_effects_by_phase",
            "message_receipts_by_operation",
            "access_tokens_by_expiry",
            "refresh_used_by_expiry",
        ] {
            if !object_exists(connection, "index", index)? {
                missing.push(format!("index {index}"));
            }
        }
    }
    if version >= 19 {
        if !column_exists(connection, "uploads", "published_at")? {
            missing.push("column uploads.published_at".to_owned());
        }
        if !object_exists(connection, "index", "uploads_in_flight")? {
            missing.push("index uploads_in_flight".to_owned());
        }
    }
    if version >= 20 {
        if !column_exists(connection, "uploads", "retired_at")? {
            missing.push("column uploads.retired_at".to_owned());
        }
        if !object_exists(connection, "index", "uploads_retired_pending")? {
            missing.push("index uploads_retired_pending".to_owned());
        }
    }
    if version >= 21 && !object_exists(connection, "index", "message_retirements_by_job")? {
        missing.push("index message_retirements_by_job".to_owned());
    }
    if version >= 22 && !object_exists(connection, "index", "uploads_by_channel_message")? {
        missing.push("index uploads_by_channel_message".to_owned());
    }
    if version >= 23 {
        for index in [
            "channel_agents_by_channel",
            "trim_jobs_by_channel",
            "approvals_by_channel",
        ] {
            if !object_exists(connection, "index", index)? {
                missing.push(format!("index {index}"));
            }
        }
    }
    if version >= 24 {
        for index in [
            "events_agent_ops",
            "transition_previews_open",
            "claim_effects_uncertain_open",
        ] {
            if !object_exists(connection, "index", index)? {
                missing.push(format!("index {index}"));
            }
        }
    }
    if version >= 25 {
        for index in [
            "device_org_grants_by_device",
            "script_keys_active_by_org",
            "web_sessions_by_expiry",
            "passkey_challenges_by_expiry",
            "passkey_challenges_by_account",
            "web_links_by_expiry",
            "web_links_by_device",
            "web_links_by_account",
            "agent_sessions_open_by_device",
            "agent_sessions_open_by_account",
        ] {
            if !object_exists(connection, "index", index)? {
                missing.push(format!("index {index}"));
            }
        }
    }
    if version >= 26 {
        for index in [
            "channel_memberships_active_by_account",
            "claims_active_by_device",
            "coordinator_leases_active_by_device",
            "approvals_by_expiry",
        ] {
            if !object_exists(connection, "index", index)? {
                missing.push(format!("index {index}"));
            }
        }
    }
    if version >= 27 && !object_exists(connection, "index", "purge_jobs_by_channel")? {
        missing.push("index purge_jobs_by_channel".to_owned());
    }
    if version >= 28 {
        for index in ["channel_agent_names_by_agent", "work_assignments_by_holder"] {
            if !object_exists(connection, "index", index)? {
                missing.push(format!("index {index}"));
            }
        }
    }
    if version >= 29 && !column_exists(connection, "work_assignments", "reconcile_required")? {
        missing.push("column work_assignments.reconcile_required".to_owned());
    }
    if version >= 30 {
        for index in [
            "notice_receipts_unacknowledged",
            "notice_receipts_acknowledged",
            "work_assignments_by_holder_updated",
            "work_assignments_unassigned_updated",
            "work_assignments_held_updated",
        ] {
            if !object_exists(connection, "index", index)? {
                missing.push(format!("index {index}"));
            }
        }
    }
    if version >= 31 {
        for index in [
            "claim_effects_open_by_lease",
            "claim_effects_open_by_holder",
            "claim_effects_unsettled_by_channel",
            "claim_effects_unsettled_by_holder",
            "claims_active_by_holder",
            "claims_active_by_session",
        ] {
            if !object_exists(connection, "index", index)? {
                missing.push(format!("index {index}"));
            }
        }
    }
    if version >= 32 {
        for table in ["shared_tasks", "shared_task_events", "shared_task_receipts"] {
            if !object_exists(connection, "table", table)? {
                missing.push(format!("table {table}"));
            }
        }
        for index in ["shared_task_feed", "shared_task_visible_history"] {
            if !object_exists(connection, "index", index)? {
                missing.push(format!("index {index}"));
            }
        }
    }
    if version >= 33 {
        for (table, column) in [
            ("shared_tasks", "brief_revision"),
            ("shared_task_events", "brief_revision"),
            ("shared_task_events", "brief_applied"),
            ("shared_task_receipts", "outcome"),
            ("shared_task_receipts", "brief_revision"),
        ] {
            if !column_exists(connection, table, column)? {
                missing.push(format!("column {table}.{column}"));
            }
        }
    }
    if version >= 52 {
        for (kind, name) in [
            ("table", "fleet_broker_requests"),
            ("table", "fleet_broker_steps"),
            ("index", "fleet_broker_by_project"),
            ("index", "fleet_broker_by_channel"),
            ("trigger", "remove_retired_task_broker_notices"),
        ] {
            if !object_exists(connection, kind, name)? {
                missing.push(format!("{kind} {name}"));
            }
        }
    }
    if version >= 51 {
        for (kind, name) in [
            ("table", "fleet_coordinator_requests"),
            ("table", "fleet_coordinator_actions"),
            ("index", "coordinator_requests_in_project"),
            ("index", "coordinator_requests_in_channel"),
        ] {
            if !object_exists(connection, kind, name)? {
                missing.push(format!("{kind} {name}"));
            }
        }
    }
    if version >= 50 {
        for name in ["github_bridge_poll", "github_bridge_deliveries"] {
            if !object_exists(connection, "table", name)? {
                missing.push(format!("table {name}"));
            }
        }
    }
    if version >= 49 {
        for (kind, name) in [
            ("table", "fleet_operator_send_receipts"),
            ("index", "fleet_operator_sends_by_channel"),
        ] {
            if !object_exists(connection, kind, name)? {
                missing.push(format!("{kind} {name}"));
            }
        }
    }
    if version >= 48 {
        for (kind, name) in [
            ("table", "fleet_action_requests"),
            ("table", "fleet_action_decisions"),
            ("table", "fleet_action_deliveries"),
            ("index", "fleet_action_requests_by_channel"),
            ("index", "fleet_action_requests_by_role"),
            ("index", "fleet_action_deliveries_pending"),
            ("trigger", "fleet_action_request_immutable"),
            ("trigger", "fleet_action_decision_immutable"),
        ] {
            if !object_exists(connection, kind, name)? {
                missing.push(format!("{kind} {name}"));
            }
        }
    }
    if version >= 47 {
        for (kind, name) in [
            ("table", "fleet_audit_catalog"),
            ("table", "fleet_audit_text"),
            ("index", "fleet_audit_by_provenance"),
            ("index", "fleet_audit_by_project"),
            ("index", "fleet_audit_by_channel"),
            ("trigger", "fleet_audit_catalog_delete"),
            ("trigger", "fleet_audit_message_index"),
            ("trigger", "fleet_audit_message_delete"),
            ("trigger", "fleet_audit_decision_index"),
            ("trigger", "fleet_audit_decision_delete"),
            ("trigger", "fleet_audit_handoff_index"),
            ("trigger", "fleet_audit_handoff_delete"),
            ("trigger", "fleet_audit_lease_index"),
            ("trigger", "fleet_audit_lease_delete"),
            ("trigger", "fleet_audit_topic_index"),
            ("trigger", "fleet_audit_topic_delete"),
            ("trigger", "fleet_audit_retirement_delete"),
        ] {
            if !object_exists(connection, kind, name)? {
                missing.push(format!("{kind} {name}"));
            }
        }
    }
    if version >= 46 {
        for (kind, name) in [
            ("table", "fleet_touched_paths"),
            ("index", "fleet_touched_paths_by_repo"),
            ("trigger", "fleet_touched_paths_clear"),
        ] {
            if !object_exists(connection, kind, name)? {
                missing.push(format!("{kind} {name}"));
            }
        }
    }
    if version >= 45 {
        for (kind, name) in [
            ("table", "fleet_lock_releases"),
            ("table", "fleet_sequence_pools"),
            ("table", "fleet_sequence_receipts"),
            ("trigger", "fleet_lock_release_immutable"),
            ("trigger", "fleet_sequence_receipt_immutable"),
        ] {
            if !object_exists(connection, kind, name)? {
                missing.push(format!("{kind} {name}"));
            }
        }
    }
    if version >= 44 {
        for (kind, name) in [
            ("table", "fleet_handoffs"),
            ("trigger", "fleet_handoffs_immutable"),
        ] {
            if !object_exists(connection, kind, name)? {
                missing.push(format!("{kind} {name}"));
            }
        }
    }
    if version >= 43 {
        for (kind, name) in [
            ("table", "fleet_checklist_items"),
            ("table", "fleet_checklist_receipts"),
            ("index", "fleet_checklist_by_project"),
            ("index", "fleet_checklist_pending"),
            ("trigger", "fleet_checklist_completion_immutable"),
        ] {
            if !object_exists(connection, kind, name)? {
                missing.push(format!("{kind} {name}"));
            }
        }
    }
    if version >= 42 {
        for (kind, name) in [
            ("table", "pinned_decisions"),
            ("index", "pinned_decisions_by_scope"),
            ("index", "pinned_decisions_by_source"),
            ("trigger", "pinned_decisions_immutable"),
        ] {
            if !object_exists(connection, kind, name)? {
                missing.push(format!("{kind} {name}"));
            }
        }
    }
    if version >= 41 {
        for (table, key) in [
            ("organisation_content_policies", "org_id"),
            ("project_content_policies", "project_id"),
        ] {
            if !object_exists(connection, "table", table)? {
                missing.push(format!("table {table}"));
            }
            for column in [key, "rules_json", "updated_at"] {
                if !column_exists(connection, table, column)? {
                    missing.push(format!("column {table}.{column}"));
                }
            }
        }
    }
    if version >= 40 {
        for table in [
            "fleet_topics",
            "fleet_topic_subscriptions",
            "fleet_topic_messages",
            "fleet_topic_deliveries",
            "fleet_approval_observations",
        ] {
            if !object_exists(connection, "table", table)? {
                missing.push(format!("table {table}"));
            }
        }
        for column in [
            "topic_acknowledged_seq",
            "job_label",
            "job_stage",
            "job_progress",
            "job_updated_at",
        ] {
            if !column_exists(connection, "role_leases", column)? {
                missing.push(format!("column role_leases.{column}"));
            }
        }
    }
    if version >= 39 {
        for table in [
            "fleet_handovers",
            "fleet_coordinators",
            "fleet_deputies",
            "fleet_coordinator_alerts",
            "fleet_locks",
            "fleet_lock_reclaims",
        ] {
            if !object_exists(connection, "table", table)? {
                missing.push(format!("table {table}"));
            }
        }
        for column in [
            "acknowledged_seq",
            "mailbox_agent_id",
            "visible_from_seq",
            "observed_alert",
        ] {
            if !column_exists(connection, "role_leases", column)? {
                missing.push(format!("column role_leases.{column}"));
            }
        }
    }
    if version >= 38 {
        for (kind, name) in [
            ("table", "projects"),
            ("table", "project_memberships"),
            ("table", "project_repositories"),
            ("table", "project_roles"),
            ("table", "role_leases"),
            ("index", "fleet_projects_by_name"),
            ("index", "channels_by_project"),
            ("trigger", "project_from_legacy_channel"),
            ("trigger", "channel_project_same_org"),
            ("trigger", "delete_implicit_project_with_channel"),
        ] {
            if !object_exists(connection, kind, name)? {
                missing.push(format!("{kind} {name}"));
            }
        }
        if !column_exists(connection, "channels", "project_id")? {
            missing.push("column channels.project_id".to_owned());
        }
    }
    if version >= 37 {
        if !column_exists(connection, "review_passes", "carried_findings_json")? {
            missing.push("column review_passes.carried_findings_json".to_owned());
        }
        for &index in crate::review::PASS_WINDOW_INDEXES {
            if !object_exists(connection, "index", index)? {
                missing.push(format!("index {index}"));
            }
        }
    }
    if version >= 36 && !object_exists(connection, "index", "review_events_by_channel_order")? {
        missing.push("index review_events_by_channel_order".to_owned());
    }
    if version >= 35 {
        for &(table, columns) in crate::review::SCHEMA_COLUMNS {
            if !object_exists(connection, "table", table)? {
                missing.push(format!("table {table}"));
                continue;
            }
            for column in columns {
                if !column_exists(connection, table, column)? {
                    missing.push(format!("column {table}.{column}"));
                }
            }
        }
        for index in [
            "review_threads_requester",
            "review_threads_reviewer",
            "review_events_by_pass",
        ] {
            if !object_exists(connection, "index", index)? {
                missing.push(format!("index {index}"));
            }
        }
    }
    if version >= 34 {
        for column in ["archived", "lifecycle_revision"] {
            if !column_exists(connection, "shared_tasks", column)? {
                missing.push(format!("column shared_tasks.{column}"));
            }
        }
        for table in ["shared_task_retirements", "shared_task_cleanup_receipts"] {
            if !object_exists(connection, "table", table)? {
                missing.push(format!("table {table}"));
            }
        }
    }
    if !missing.is_empty() {
        return Err(MigrationError::InvalidSchema { missing });
    }
    Ok(())
}

fn object_exists(connection: &Connection, kind: &str, name: &str) -> Result<bool, MigrationError> {
    let count: i64 = connection.query_row(
        "SELECT count(*) FROM sqlite_master WHERE type = ?1 AND name = ?2",
        rusqlite::params![kind, name],
        |row| row.get(0),
    )?;
    Ok(count == 1)
}

fn trigger_sql(connection: &Connection, name: &str) -> Result<Option<String>, MigrationError> {
    let sql: Option<String> = connection
        .query_row(
            "SELECT sql FROM sqlite_master WHERE type = 'trigger' AND name = ?1",
            rusqlite::params![name],
            |row| row.get(0),
        )
        .optional()?;
    Ok(sql)
}

/// Every foreign key of one table as `(referenced table, from column)`.
fn foreign_keys(
    connection: &Connection,
    table: &str,
) -> Result<Vec<(String, String)>, MigrationError> {
    let mut statement = connection.prepare(&format!("PRAGMA foreign_key_list({table})"))?;
    let rows = statement.query_map([], |row| {
        Ok((row.get::<_, String>(2)?, row.get::<_, String>(3)?))
    })?;
    rows.collect::<Result<Vec<_>, _>>().map_err(Into::into)
}

fn column_exists(
    connection: &Connection,
    table: &str,
    column: &str,
) -> Result<bool, MigrationError> {
    let mut statement = connection.prepare(&format!("PRAGMA table_info({table})"))?;
    let mut rows = statement.query([])?;
    while let Some(row) = rows.next()? {
        let name: String = row.get(1)?;
        if name == column {
            return Ok(true);
        }
    }
    Ok(false)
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
    use uuid::Uuid;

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
    fn review_inventory_migration_preserves_previous_purge_records() {
        let mut connection = Connection::open_in_memory().expect("open");
        for &(version, sql) in MIGRATIONS.iter().take_while(|(version, _)| *version < 36) {
            apply_one(&mut connection, version, sql).unwrap();
        }
        let account = Uuid::new_v4().to_string();
        let org = Uuid::new_v4().to_string();
        let channel = Uuid::new_v4().to_string();
        let job = Uuid::new_v4().to_string();
        connection
            .execute(
                "INSERT INTO accounts (account_id, issuer, subject, created_at, updated_at)
            VALUES (?1, 'synthetic', 'synthetic', 'time', 'time')",
                [&account],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO organisations (org_id, name, created_at)
            VALUES (?1, 'synthetic', 'time')",
                [&org],
            )
            .unwrap();
        connection.execute("INSERT INTO purge_jobs
            (job_id, channel_id, org_id, actor_account_id, generation, phase, created_at, updated_at)
            VALUES (?1, ?2, ?3, ?4, 1, 'inventory', 'time', 'time')",
            rusqlite::params![job, channel, org, account]).unwrap();
        connection.execute("INSERT INTO purge_inventory (job_id, channel_id, item_kind, item_id, size_bytes, recorded_at)
            VALUES (?1, ?2, 'file', 'original', 12, 'time')", rusqlite::params![job, channel]).unwrap();
        assert_eq!(run(&mut connection).unwrap(), SCHEMA_VERSION);
        let original: i64 = connection
            .query_row(
                "SELECT size_bytes FROM purge_inventory WHERE job_id = ?1 AND item_id = 'original'",
                [&job],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(original, 12);
        connection
            .execute(
                "INSERT INTO purge_inventory (job_id, channel_id, item_kind, item_id, recorded_at)
            VALUES (?1, ?2, 'review_event', 'opaque', 'time')",
                rusqlite::params![job, channel],
            )
            .unwrap();
    }

    #[test]
    fn refuses_a_missing_review_projection_column_without_migrating() {
        let mut connection = Connection::open_in_memory().expect("open");
        run(&mut connection).expect("build the current schema");
        connection
            .execute_batch("ALTER TABLE review_passes DROP COLUMN target_json")
            .unwrap();
        let error = run(&mut connection).unwrap_err();
        assert!(matches!(error, MigrationError::InvalidSchema { missing }
            if missing.contains(&"column review_passes.target_json".to_owned())));
        assert_eq!(read_user_version(&connection).unwrap(), SCHEMA_VERSION);
    }

    #[test]
    fn migrates_a_version_one_database_to_the_current_version() {
        let mut connection = Connection::open_in_memory().expect("open");
        apply_one(&mut connection, 1, MIGRATIONS[0].1).expect("schema 1");
        assert_eq!(read_user_version(&connection).unwrap(), 1);
        let version = run(&mut connection).expect("upgrade");
        assert_eq!(version, SCHEMA_VERSION);
        assert_eq!(read_user_version(&connection).unwrap(), SCHEMA_VERSION);
        for table in V2_TABLES.iter().chain(V3_TABLES.iter()) {
            assert!(
                object_exists(&connection, "table", table).expect("lookup"),
                "missing {table}"
            );
        }
    }

    #[test]
    fn migrates_a_version_two_database_and_drops_org_less_credentials() {
        let mut connection = Connection::open_in_memory().expect("open");
        connection
            .pragma_update(None, "foreign_keys", "ON")
            .expect("foreign keys");
        apply_one(&mut connection, 1, MIGRATIONS[0].1).expect("schema 1");
        apply_one(&mut connection, 2, MIGRATIONS[1].1).expect("schema 2");
        assert_eq!(read_user_version(&connection).unwrap(), 2);
        connection
            .execute_batch(
                "INSERT INTO accounts (account_id, issuer, subject, created_at, updated_at)
                 VALUES ('00000000-0000-4000-8000-000000000001', 'https://id.example.test', 'subject-1', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
                 INSERT INTO devices (device_id, account_id, hostname_label, created_at, updated_at, last_seen_at)
                 VALUES ('00000000-0000-4000-8000-000000000002', '00000000-0000-4000-8000-000000000001', 'synthetic-host', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
                 INSERT INTO refresh_credentials (grant_id, device_id, account_id, refresh_hash, issued_at, expires_at)
                 VALUES ('00000000-0000-4000-8000-000000000003', '00000000-0000-4000-8000-000000000002', '00000000-0000-4000-8000-000000000001', zeroblob(32), '2026-01-01T00:00:00Z', '2026-01-31T00:00:00Z');
                 INSERT INTO access_tokens (token_hash, account_id, device_id, grant_id, issued_at, expires_at)
                 VALUES (zeroblob(32), '00000000-0000-4000-8000-000000000001', '00000000-0000-4000-8000-000000000002', '00000000-0000-4000-8000-000000000003', '2026-01-01T00:00:00Z', '2026-01-01T00:15:00Z');",
            )
            .expect("org-less credentials");
        let version = run(&mut connection).expect("upgrade");
        assert_eq!(version, SCHEMA_VERSION);
        for table in ["refresh_credentials", "access_tokens"] {
            let count: i64 = connection
                .query_row(&format!("SELECT count(*) FROM {table}"), [], |row| {
                    row.get(0)
                })
                .expect("count");
            assert_eq!(count, 0, "pre-003 credentials are dropped");
            assert!(
                column_exists(&connection, table, "org_id").expect("column"),
                "{table} gains org_id"
            );
        }
        let missing_org = connection.execute(
            "INSERT INTO refresh_credentials (grant_id, device_id, account_id, refresh_hash, issued_at, expires_at)
             VALUES ('00000000-0000-4000-8000-000000000004', '00000000-0000-4000-8000-000000000002', '00000000-0000-4000-8000-000000000001', zeroblob(32), '2026-01-01T00:00:00Z', '2026-01-31T00:00:00Z')",
            [],
        );
        assert!(missing_org.is_err(), "org_id is mandatory");
    }

    #[test]
    fn migrates_a_version_three_database_and_keeps_existing_channels() {
        let mut connection = Connection::open_in_memory().expect("open");
        connection
            .pragma_update(None, "foreign_keys", "ON")
            .expect("foreign keys");
        for (version, sql) in &MIGRATIONS[..3] {
            apply_one(&mut connection, *version, sql).expect("schema");
        }
        assert_eq!(read_user_version(&connection).unwrap(), 3);
        connection
            .execute_batch(
                "INSERT INTO organisations (org_id, name, created_at)
                 VALUES ('00000000-0000-4000-8000-000000000010', 'Synthetic', '2026-01-01T00:00:00Z');
                 INSERT INTO channels (channel_id, org_id, created_at)
                 VALUES ('00000000-0000-4000-8000-000000000020', '00000000-0000-4000-8000-000000000010', '2026-01-01T00:00:00Z');",
            )
            .expect("pre-004 channel");

        let version = run(&mut connection).expect("upgrade");
        assert_eq!(version, SCHEMA_VERSION);
        for table in V4_TABLES {
            assert!(
                object_exists(&connection, "table", table).expect("lookup"),
                "missing {table}"
            );
        }
        let (name, visibility, history, state): (String, String, String, String) = connection
            .query_row(
                "SELECT name, visibility, history_policy, state
                 FROM channels WHERE channel_id = '00000000-0000-4000-8000-000000000020'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .expect("upgraded channel");
        assert_eq!(name, "", "the pre-004 channel keeps an empty name");
        assert_eq!(visibility, "private");
        assert_eq!(history, "from_join");
        assert_eq!(state, "open");
    }

    #[test]
    fn version_38_backfills_and_removes_implicit_projects_with_their_channels() {
        let mut connection = Connection::open_in_memory().expect("open");
        connection
            .pragma_update(None, "foreign_keys", "ON")
            .unwrap();
        for (version, sql) in &MIGRATIONS[..37] {
            apply_one(&mut connection, *version, sql).expect("schema 37");
        }
        connection.execute_batch(
            "INSERT INTO organisations VALUES ('00000000-0000-4000-8000-000000000010', 'Synthetic', 'stamp');
             INSERT INTO channels (channel_id, org_id, name, created_at)
             VALUES ('00000000-0000-4000-8000-000000000020', '00000000-0000-4000-8000-000000000010', 'legacy-fleet', 'stamp');"
        ).unwrap();
        assert_eq!(run(&mut connection).unwrap(), SCHEMA_VERSION);
        let backfill: (bool, String, String) = connection.query_row(
            "SELECT c.channel_id = p.project_id, p.kind, p.name FROM channels c JOIN projects p USING (project_id)",
            [], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        ).unwrap();
        assert_eq!(backfill, (true, "implicit".into(), "legacy-fleet".into()));
        connection.execute_batch("DELETE FROM channels").unwrap();
        let remaining: i64 = connection
            .query_row("SELECT count(*) FROM projects", [], |row| row.get(0))
            .unwrap();
        assert_eq!(remaining, 0);
    }

    #[test]
    fn migrates_a_version_four_database_and_keeps_membership_rows() {
        let mut connection = Connection::open_in_memory().expect("open");
        connection
            .pragma_update(None, "foreign_keys", "ON")
            .expect("foreign keys");
        for (version, sql) in &MIGRATIONS[..4] {
            apply_one(&mut connection, *version, sql).expect("schema");
        }
        assert_eq!(read_user_version(&connection).unwrap(), 4);
        connection
            .execute_batch(
                "INSERT INTO organisations (org_id, name, created_at)
                 VALUES ('00000000-0000-4000-8000-000000000010', 'Synthetic', '2026-01-01T00:00:00Z');
                 INSERT INTO channels (channel_id, org_id, name, display_name, created_at)
                 VALUES ('00000000-0000-4000-8000-000000000020', '00000000-0000-4000-8000-000000000010', 'infra', 'Infra', '2026-01-01T00:00:00Z');",
            )
            .expect("pre-005 channel");

        let version = run(&mut connection).expect("upgrade");
        assert_eq!(version, SCHEMA_VERSION);
        for table in V5_TABLES {
            assert!(
                object_exists(&connection, "table", table).expect("lookup"),
                "missing {table}"
            );
        }
        for index in V5_INDEXES {
            assert!(
                object_exists(&connection, "index", index).expect("lookup"),
                "missing {index}"
            );
        }
        let name: String = connection
            .query_row(
                "SELECT name FROM channels WHERE channel_id = '00000000-0000-4000-8000-000000000020'",
                [],
                |row| row.get(0),
            )
            .expect("upgraded channel");
        assert_eq!(name, "infra", "the pre-005 channel is kept");
    }

    #[test]
    fn a_failed_version_five_migration_leaves_version_four_intact() {
        let mut connection = Connection::open_in_memory().expect("open");
        for (version, sql) in &MIGRATIONS[..4] {
            apply_one(&mut connection, *version, sql).expect("schema");
        }
        let error = apply_one(
            &mut connection,
            5,
            "CREATE TABLE partial_sessions (x INTEGER); CREATE TABLE broken (",
        )
        .expect_err("failed");
        assert_eq!(error.code(), "migration_failed");
        assert_eq!(read_user_version(&connection).unwrap(), 4);
        assert!(!object_exists(&connection, "table", "partial_sessions").expect("lookup"));
        assert!(!object_exists(&connection, "table", "agent_sessions").expect("lookup"));
    }

    #[test]
    fn every_index_belongs_to_the_schema_check() {
        let mut connection = Connection::open_in_memory().expect("open");
        run(&mut connection).expect("migrated");
        let version = read_user_version(&connection).expect("version");
        let names: Vec<String> = connection
            .prepare("SELECT name FROM sqlite_master WHERE type = 'index' AND sql IS NOT NULL")
            .expect("query")
            .query_map([], |row| row.get(0))
            .expect("indexes")
            .collect::<Result<_, _>>()
            .expect("names");
        assert!(names.len() > 40);
        let unchecked: Vec<&String> = names
            .iter()
            .filter(|name| {
                connection
                    .execute_batch(&format!("SAVEPOINT one; DROP INDEX \"{name}\""))
                    .expect("drop");
                let accepted = validate_objects(&connection, version).is_ok();
                connection
                    .execute_batch("ROLLBACK TO one; RELEASE one")
                    .expect("restore");
                accepted
            })
            .collect();
        assert!(unchecked.is_empty(), "{unchecked:?}");
    }

    #[test]
    fn refuses_an_incomplete_version_five_schema() {
        let mut connection = Connection::open_in_memory().expect("open");
        run(&mut connection).expect("migrated");
        connection
            .execute_batch("DROP INDEX agent_sessions_active")
            .expect("drop");
        let error = run(&mut connection).expect_err("refused");
        assert_eq!(error.code(), "invalid_schema");
        match error {
            MigrationError::InvalidSchema { missing } => {
                assert!(
                    missing
                        .iter()
                        .any(|item| item.contains("agent_sessions_active"))
                );
            }
            other => panic!("unexpected error: {other:?}"),
        }
    }

    #[test]
    fn migrates_a_version_five_database_and_keeps_sessions() {
        let mut connection = Connection::open_in_memory().expect("open");
        connection
            .pragma_update(None, "foreign_keys", "ON")
            .expect("foreign keys");
        for (version, sql) in &MIGRATIONS[..5] {
            apply_one(&mut connection, *version, sql).expect("schema");
        }
        assert_eq!(read_user_version(&connection).unwrap(), 5);
        connection
            .execute_batch(
                "INSERT INTO organisations (org_id, name, created_at)
                 VALUES ('00000000-0000-4000-8000-000000000010', 'Synthetic', '2026-01-01T00:00:00Z');
                 INSERT INTO accounts (account_id, issuer, subject, username, created_at, updated_at)
                 VALUES ('00000000-0000-4000-8000-000000000040', 'https://id.example.test', 'subject-1', 'alex', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
                 INSERT INTO channels (channel_id, org_id, name, display_name, created_at)
                 VALUES ('00000000-0000-4000-8000-000000000020', '00000000-0000-4000-8000-000000000010', 'infra', 'Infra', '2026-01-01T00:00:00Z');
                 INSERT INTO channel_agents (agent_id, channel_id, account_id, state, created_at)
                 VALUES ('00000000-0000-4000-8000-000000000030', '00000000-0000-4000-8000-000000000020', '00000000-0000-4000-8000-000000000040', 'active', '2026-01-01T00:00:00Z');",
            )
            .expect("pre-006 rows");

        let version = run(&mut connection).expect("upgrade");
        assert_eq!(version, SCHEMA_VERSION);
        for table in V6_TABLES {
            assert!(
                object_exists(&connection, "table", table).expect("lookup"),
                "missing {table}"
            );
        }
        for trigger in V6_TRIGGERS {
            assert!(
                object_exists(&connection, "trigger", trigger).expect("lookup"),
                "missing {trigger}"
            );
        }
        let agent: String = connection
            .query_row(
                "SELECT agent_id FROM channel_agents WHERE agent_id = '00000000-0000-4000-8000-000000000030'",
                [],
                |row| row.get(0),
            )
            .expect("pre-006 agent is kept");
        assert_eq!(agent, "00000000-0000-4000-8000-000000000030");
    }

    #[test]
    fn a_failed_version_six_migration_leaves_version_five_intact() {
        let mut connection = Connection::open_in_memory().expect("open");
        for (version, sql) in &MIGRATIONS[..5] {
            apply_one(&mut connection, *version, sql).expect("schema");
        }
        let error = apply_one(
            &mut connection,
            6,
            "CREATE TABLE partial_messages (x INTEGER); CREATE TABLE broken (",
        )
        .expect_err("failed");
        assert_eq!(error.code(), "migration_failed");
        assert_eq!(read_user_version(&connection).unwrap(), 5);
        assert!(!object_exists(&connection, "table", "partial_messages").expect("lookup"));
        assert!(!object_exists(&connection, "table", "messages").expect("lookup"));
        assert!(!object_exists(&connection, "table", "message_receipts").expect("lookup"));
    }

    #[test]
    fn refuses_an_incomplete_version_six_schema() {
        let mut connection = Connection::open_in_memory().expect("open");
        run(&mut connection).expect("migrated");
        connection
            .execute_batch("DROP TRIGGER messages_immutable_update")
            .expect("drop");
        let error = run(&mut connection).expect_err("refused");
        assert_eq!(error.code(), "invalid_schema");
        match error {
            MigrationError::InvalidSchema { missing } => {
                assert!(
                    missing
                        .iter()
                        .any(|item| item.contains("messages_immutable_update"))
                );
            }
            other => panic!("unexpected error: {other:?}"),
        }
    }

    #[test]
    fn schema_six_stores_a_maximal_plaintext_message_and_refuses_rewrites() {
        let mut connection = Connection::open_in_memory().expect("open");
        run(&mut connection).expect("migrated");
        let channel = test_support::fixture_channel(&connection);
        let agent = Uuid::new_v4().to_string();
        let account = Uuid::new_v4().to_string();
        connection
            .execute(
                "INSERT INTO accounts (account_id, issuer, subject, username, created_at, updated_at)
                 VALUES (?1, 'https://id.example.test', 'subject-1', 'alex', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
                rusqlite::params![account],
            )
            .expect("account");
        connection
            .execute(
                "INSERT INTO channel_agents (agent_id, channel_id, account_id, state, created_at)
                 VALUES (?1, ?2, ?3, 'active', '2026-01-01T00:00:00Z')",
                rusqlite::params![agent, channel, account],
            )
            .expect("agent");
        let message = Uuid::new_v4().to_string();
        let subject = "s".repeat(512);
        let body = "b".repeat(65_536);
        connection
            .execute(
                "INSERT INTO messages
                 (channel_id, message_id, thread_id, parent_id, sender_agent_id,
                  recipient_agent_id, kind, requires_response, subject, body, created_at)
                 VALUES (?1, ?2, ?2, NULL, ?3, NULL, 'question', 1, ?4, ?5, '2026-01-01T00:00:00Z')",
                rusqlite::params![channel, message, agent, subject, body],
            )
            .expect("maximal plaintext message");
        let stored: (i64, i64) = connection
            .query_row(
                "SELECT length(subject), length(body) FROM messages WHERE message_id = ?1",
                rusqlite::params![message],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .expect("stored lengths");
        assert_eq!(stored, (512, 65_536));
        assert!(
            connection
                .execute(
                    "UPDATE messages SET body = 'rewritten' WHERE message_id = ?1",
                    rusqlite::params![message]
                )
                .is_err(),
            "messages are immutable"
        );
        assert!(
            connection
                .execute(
                    "DELETE FROM messages WHERE message_id = ?1",
                    rusqlite::params![message]
                )
                .is_err(),
            "messages are immutable"
        );
    }

    #[test]
    fn migrates_a_version_six_database_and_keeps_messages() {
        let mut connection = Connection::open_in_memory().expect("open");
        connection
            .pragma_update(None, "foreign_keys", "ON")
            .expect("foreign keys");
        for (version, sql) in &MIGRATIONS[..6] {
            apply_one(&mut connection, *version, sql).expect("schema");
        }
        assert_eq!(read_user_version(&connection).unwrap(), 6);
        connection
            .execute_batch(
                "INSERT INTO organisations (org_id, name, created_at)
                 VALUES ('00000000-0000-4000-8000-000000000010', 'Synthetic', '2026-01-01T00:00:00Z');
                 INSERT INTO accounts (account_id, issuer, subject, username, created_at, updated_at)
                 VALUES ('00000000-0000-4000-8000-000000000040', 'https://id.example.test', 'subject-1', 'alex', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
                 INSERT INTO channels (channel_id, org_id, name, display_name, created_at)
                 VALUES ('00000000-0000-4000-8000-000000000020', '00000000-0000-4000-8000-000000000010', 'infra', 'Infra', '2026-01-01T00:00:00Z');
                 INSERT INTO channel_agents (agent_id, channel_id, account_id, state, created_at)
                 VALUES ('00000000-0000-4000-8000-000000000030', '00000000-0000-4000-8000-000000000020', '00000000-0000-4000-8000-000000000040', 'active', '2026-01-01T00:00:00Z');
                 INSERT INTO messages
                 (channel_id, message_id, thread_id, parent_id, sender_agent_id,
                  recipient_agent_id, kind, requires_response, subject, body, created_at)
                 VALUES ('00000000-0000-4000-8000-000000000020',
                         '00000000-0000-4000-8000-000000000050',
                         '00000000-0000-4000-8000-000000000050', NULL,
                         '00000000-0000-4000-8000-000000000030', NULL, 'status', 0,
                         '', 'kept', '2026-01-01T00:00:00Z');",
            )
            .expect("pre-007 rows");

        let version = run(&mut connection).expect("upgrade");
        assert_eq!(version, SCHEMA_VERSION);
        assert_eq!(read_user_version(&connection).unwrap(), SCHEMA_VERSION);
        for table in V7_TABLES {
            assert!(
                object_exists(&connection, "table", table).expect("lookup"),
                "missing {table}"
            );
        }
        for index in V7_INDEXES {
            assert!(
                object_exists(&connection, "index", index).expect("lookup"),
                "missing {index}"
            );
        }
        for trigger in V7_TRIGGERS {
            assert!(
                object_exists(&connection, "trigger", trigger).expect("lookup"),
                "missing {trigger}"
            );
        }
        let body: String = connection
            .query_row(
                "SELECT body FROM messages WHERE message_id = '00000000-0000-4000-8000-000000000050'",
                [],
                |row| row.get(0),
            )
            .expect("pre-007 message is kept");
        assert_eq!(body, "kept");
    }

    #[test]
    fn a_failed_version_seven_migration_leaves_version_six_intact() {
        let mut connection = Connection::open_in_memory().expect("open");
        for (version, sql) in &MIGRATIONS[..6] {
            apply_one(&mut connection, *version, sql).expect("schema");
        }
        let error = apply_one(
            &mut connection,
            7,
            "CREATE TABLE partial_uploads (x INTEGER); CREATE TABLE broken (",
        )
        .expect_err("failed");
        assert_eq!(error.code(), "migration_failed");
        assert_eq!(read_user_version(&connection).unwrap(), 6);
        assert!(!object_exists(&connection, "table", "partial_uploads").expect("lookup"));
        assert!(!object_exists(&connection, "table", "uploads").expect("lookup"));
        assert!(!object_exists(&connection, "table", "blobs").expect("lookup"));
        assert!(!object_exists(&connection, "table", "message_attachments").expect("lookup"));
    }

    #[test]
    fn migrates_a_version_seven_database_and_backfills_work_ownership() {
        let mut connection = Connection::open_in_memory().expect("open");
        connection
            .pragma_update(None, "foreign_keys", "ON")
            .expect("foreign keys");
        for (version, sql) in &MIGRATIONS[..7] {
            apply_one(&mut connection, *version, sql).expect("schema");
        }
        assert_eq!(read_user_version(&connection).unwrap(), 7);
        connection
            .execute_batch(
                "INSERT INTO organisations (org_id, name, created_at)
                 VALUES ('00000000-0000-4000-8000-000000000010', 'Synthetic', '2026-01-01T00:00:00Z');
                 INSERT INTO accounts (account_id, issuer, subject, created_at, updated_at)
                 VALUES ('00000000-0000-4000-8000-000000000040', 'https://id.example.test', 'subject-1', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
                 INSERT INTO channels (channel_id, org_id, name, display_name, created_at)
                 VALUES ('00000000-0000-4000-8000-000000000020', '00000000-0000-4000-8000-000000000010', 'infra', 'Infra', '2026-01-01T00:00:00Z');
                 INSERT INTO channel_agents (agent_id, channel_id, account_id, state, created_at)
                 VALUES ('00000000-0000-4000-8000-000000000030', '00000000-0000-4000-8000-000000000020', '00000000-0000-4000-8000-000000000040', 'active', '2026-01-01T00:00:00Z');
                 INSERT INTO channel_agents (agent_id, channel_id, account_id, state, created_at)
                 VALUES ('00000000-0000-4000-8000-000000000031', '00000000-0000-4000-8000-000000000020', '00000000-0000-4000-8000-000000000040', 'active', '2026-01-01T00:00:00Z');
                 INSERT INTO messages
                 (channel_id, message_id, thread_id, parent_id, sender_agent_id,
                  recipient_agent_id, kind, requires_response, subject, body, created_at)
                 VALUES ('00000000-0000-4000-8000-000000000020',
                         '00000000-0000-4000-8000-000000000050',
                         '00000000-0000-4000-8000-000000000050', NULL,
                         '00000000-0000-4000-8000-000000000030',
                         '00000000-0000-4000-8000-000000000031', 'question', 1,
                         'deploy', 'Can you deploy?', '2026-01-01T00:00:00Z');
                 INSERT INTO messages
                 (channel_id, message_id, thread_id, parent_id, sender_agent_id,
                  recipient_agent_id, kind, requires_response, subject, body, created_at)
                 VALUES ('00000000-0000-4000-8000-000000000020',
                         '00000000-0000-4000-8000-000000000051',
                         '00000000-0000-4000-8000-000000000051', NULL,
                         '00000000-0000-4000-8000-000000000030',
                         NULL, 'question', 1,
                         'broadcast', 'Anyone?', '2026-01-01T00:00:00Z');
                 INSERT INTO messages
                 (channel_id, message_id, thread_id, parent_id, sender_agent_id,
                  recipient_agent_id, kind, requires_response, subject, body, created_at)
                 VALUES ('00000000-0000-4000-8000-000000000020',
                         '00000000-0000-4000-8000-000000000052',
                         '00000000-0000-4000-8000-000000000052', NULL,
                         '00000000-0000-4000-8000-000000000030',
                         NULL, 'status', 0,
                         'blocked', 'Waiting.', '2026-01-01T00:00:00Z');",
            )
            .expect("pre-008 rows");

        let version = run(&mut connection).expect("upgrade");
        assert_eq!(version, SCHEMA_VERSION);
        assert_eq!(read_user_version(&connection).unwrap(), SCHEMA_VERSION);
        for table in V8_TABLES {
            assert!(
                object_exists(&connection, "table", table).expect("lookup"),
                "missing {table}"
            );
        }
        for index in V8_INDEXES {
            assert!(
                object_exists(&connection, "index", index).expect("lookup"),
                "missing {index}"
            );
        }
        let rows: Vec<(String, Option<String>, i64)> = {
            let mut statement = connection
                .prepare(
                    "SELECT work_id, holder_agent_id, revision FROM work_assignments
                     ORDER BY work_id",
                )
                .expect("prepare");
            statement
                .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
                .expect("query")
                .collect::<Result<_, _>>()
                .expect("rows")
        };
        assert_eq!(
            rows,
            vec![
                (
                    "00000000-0000-4000-8000-000000000050".to_owned(),
                    Some("00000000-0000-4000-8000-000000000031".to_owned()),
                    1
                ),
                ("00000000-0000-4000-8000-000000000051".to_owned(), None, 1),
            ],
            "root questions are backfilled with their recipient or NULL; a standalone status has no row"
        );
        for table in ["claims", "claim_effects", "mutation_receipts"] {
            let count: i64 = connection
                .query_row(&format!("SELECT count(*) FROM {table}"), [], |row| {
                    row.get(0)
                })
                .expect("count");
            assert_eq!(count, 0, "{table} starts empty");
        }
        assert!(
            object_exists(&connection, "table", "channel_coordinators").expect("lookup"),
            "server 009 belongs to F-034 and is applied by the upgrade"
        );
        assert!(
            object_exists(&connection, "table", "transition_previews").expect("lookup"),
            "server 010 belongs to F-035 and is applied by the same upgrade"
        );
    }

    #[test]
    fn migrates_a_version_eight_database_and_backfills_coordinator_rows() {
        let mut connection = Connection::open_in_memory().expect("open");
        connection
            .pragma_update(None, "foreign_keys", "ON")
            .expect("foreign keys");
        for (version, sql) in &MIGRATIONS[..8] {
            apply_one(&mut connection, *version, sql).expect("schema");
        }
        assert_eq!(read_user_version(&connection).unwrap(), 8);
        connection
            .execute_batch(
                "INSERT INTO organisations (org_id, name, created_at)
                 VALUES ('00000000-0000-4000-8000-000000000010', 'Synthetic', '2026-01-01T00:00:00Z');
                 INSERT INTO channels (channel_id, org_id, name, display_name, state, created_at)
                 VALUES ('00000000-0000-4000-8000-000000000020', '00000000-0000-4000-8000-000000000010',
                         'infra', 'Infra', 'open', '2026-01-01T00:00:00Z');
                 INSERT INTO channels (channel_id, org_id, name, display_name, state, created_at)
                 VALUES ('00000000-0000-4000-8000-000000000021', '00000000-0000-4000-8000-000000000010',
                         'old', 'Old', 'archived', '2026-01-01T00:00:00Z');",
            )
            .expect("pre-009 channels");

        let version = run(&mut connection).expect("upgrade");
        assert_eq!(version, SCHEMA_VERSION);
        assert_eq!(read_user_version(&connection).unwrap(), SCHEMA_VERSION);
        for table in V9_TABLES {
            assert!(
                object_exists(&connection, "table", table).expect("lookup"),
                "missing {table}"
            );
        }
        for index in V9_INDEXES {
            assert!(
                object_exists(&connection, "index", index).expect("lookup"),
                "missing {index}"
            );
        }
        let rows: Vec<(String, Option<String>, i64, i64, i64)> = {
            let mut statement = connection
                .prepare(
                    "SELECT channel_id, holder_agent_id, revision, self_request, lease_fencing
                     FROM channel_coordinators ORDER BY channel_id",
                )
                .expect("prepare");
            statement
                .query_map([], |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                    ))
                })
                .expect("query")
                .collect::<Result<_, _>>()
                .expect("rows")
        };
        assert_eq!(
            rows,
            vec![
                (
                    "00000000-0000-4000-8000-000000000020".to_owned(),
                    None,
                    0,
                    1,
                    0
                ),
                (
                    "00000000-0000-4000-8000-000000000021".to_owned(),
                    None,
                    0,
                    1,
                    0
                ),
            ],
            "every channel, including an archived one, starts vacant at revision 0 with self_request 1 and no lease fencing"
        );
        for table in ["coordinator_leases", "notice_receipts"] {
            let count: i64 = connection
                .query_row(&format!("SELECT count(*) FROM {table}"), [], |row| {
                    row.get(0)
                })
                .expect("count");
            assert_eq!(count, 0, "{table} starts empty");
        }
        for table in V10_TABLES {
            assert!(
                object_exists(&connection, "table", table).expect("lookup"),
                "missing {table}"
            );
            let count: i64 = connection
                .query_row(&format!("SELECT count(*) FROM {table}"), [], |row| {
                    row.get(0)
                })
                .expect("count");
            assert_eq!(count, 0, "{table} starts empty after the upgrade");
        }
    }

    #[test]
    fn migrates_a_version_nine_database_and_adds_transition_tables() {
        let mut connection = Connection::open_in_memory().expect("open");
        connection
            .pragma_update(None, "foreign_keys", "ON")
            .expect("foreign keys");
        for (version, sql) in &MIGRATIONS[..9] {
            apply_one(&mut connection, *version, sql).expect("schema");
        }
        assert_eq!(read_user_version(&connection).unwrap(), 9);
        connection
            .execute_batch(
                "INSERT INTO organisations (org_id, name, created_at)
                 VALUES ('00000000-0000-4000-8000-000000000010', 'Synthetic', '2026-01-01T00:00:00Z');
                 INSERT INTO channels (channel_id, org_id, name, display_name, state, created_at)
                 VALUES ('00000000-0000-4000-8000-000000000020', '00000000-0000-4000-8000-000000000010',
                         'infra', 'Infra', 'open', '2026-01-01T00:00:00Z');
                 INSERT INTO channel_coordinators
                     (channel_id, holder_agent_id, revision, self_request, lease_fencing, updated_at)
                 VALUES ('00000000-0000-4000-8000-000000000020', NULL, 4, 0, 7,
                         '2026-01-02T00:00:00Z');",
            )
            .expect("pre-010 channel");

        let version = run(&mut connection).expect("upgrade");
        assert_eq!(version, SCHEMA_VERSION);
        assert_eq!(read_user_version(&connection).unwrap(), SCHEMA_VERSION);
        for table in V10_TABLES {
            assert!(
                object_exists(&connection, "table", table).expect("lookup"),
                "missing {table}"
            );
        }
        for index in V10_INDEXES {
            assert!(
                object_exists(&connection, "index", index).expect("lookup"),
                "missing {index}"
            );
        }
        for table in [
            "transition_previews",
            "transfer_proposals",
            "proposal_items",
            "proposal_approvals",
            "named_duties",
            "override_audit",
        ] {
            let count: i64 = connection
                .query_row(&format!("SELECT count(*) FROM {table}"), [], |row| {
                    row.get(0)
                })
                .expect("count");
            assert_eq!(count, 0, "{table} starts empty");
        }
        let coordinator: i64 = connection
            .query_row("SELECT count(*) FROM channel_coordinators", [], |row| {
                row.get(0)
            })
            .expect("coordinator count");
        assert_eq!(coordinator, 1, "F-034 data is preserved by the upgrade");
        let preserved: (i64, i64, i64) = connection
            .query_row(
                "SELECT revision, self_request, lease_fencing FROM channel_coordinators
                 WHERE channel_id = '00000000-0000-4000-8000-000000000020'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .expect("coordinator row");
        assert_eq!(
            preserved,
            (4, 0, 7),
            "the upgrade never resets an F-034 role revision, policy or lease fencing"
        );
    }

    #[test]
    fn migrates_a_version_ten_database_and_backfills_lifecycle() {
        let mut connection = Connection::open_in_memory().expect("open");
        connection
            .pragma_update(None, "foreign_keys", "ON")
            .expect("foreign keys");
        for (version, sql) in &MIGRATIONS[..10] {
            apply_one(&mut connection, *version, sql).expect("schema");
        }
        assert_eq!(read_user_version(&connection).unwrap(), 10);
        connection
            .execute_batch(
                "INSERT INTO organisations (org_id, name, created_at)
                 VALUES ('00000000-0000-4000-8000-000000000010', 'Synthetic', '2026-01-01T00:00:00Z');
                 INSERT INTO accounts (account_id, issuer, subject, created_at, updated_at)
                 VALUES ('00000000-0000-4000-8000-000000000040', 'https://id.example.test', 'subject-1',
                         '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
                 INSERT INTO channels (channel_id, org_id, name, display_name, state, generation, created_at)
                 VALUES ('00000000-0000-4000-8000-000000000020', '00000000-0000-4000-8000-000000000010',
                         'infra', 'Infra', 'open', 3, '2026-01-01T00:00:00Z');
                 INSERT INTO channels (channel_id, org_id, name, display_name, state, generation, created_at)
                 VALUES ('00000000-0000-4000-8000-000000000021', '00000000-0000-4000-8000-000000000010',
                         'old', 'Old', 'archived', 5, '2026-01-01T00:00:00Z');
                 INSERT INTO devices (device_id, account_id, hostname_label, created_at, updated_at, last_seen_at)
                 VALUES ('00000000-0000-4000-8000-000000000002', '00000000-0000-4000-8000-000000000040',
                         'synthetic-host', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
                 INSERT INTO refresh_credentials
                     (grant_id, device_id, account_id, org_id, refresh_hash, issued_at, expires_at)
                 VALUES ('00000000-0000-4000-8000-000000000003',
                         '00000000-0000-4000-8000-000000000002',
                         '00000000-0000-4000-8000-000000000040',
                         '00000000-0000-4000-8000-000000000010',
                         zeroblob(32), '2026-01-01T00:00:00Z', '2026-01-31T00:00:00Z');",
            )
            .expect("pre-011 rows");

        let version = run(&mut connection).expect("upgrade");
        assert_eq!(version, SCHEMA_VERSION);
        assert_eq!(read_user_version(&connection).unwrap(), SCHEMA_VERSION);
        for table in V11_TABLES {
            assert!(
                object_exists(&connection, "table", table).expect("lookup"),
                "missing {table}"
            );
        }
        for index in V11_INDEXES {
            assert!(
                object_exists(&connection, "index", index).expect("lookup"),
                "missing {index}"
            );
        }
        type LifecycleRow = (
            String,
            String,
            Option<String>,
            Option<String>,
            Option<i64>,
            i64,
        );
        let rows: Vec<LifecycleRow> = {
            let mut statement = connection
                .prepare(
                    "SELECT channel_id, phase, archived_at, restore_deadline,
                            archived_generation, preview_revision
                     FROM channel_lifecycle ORDER BY channel_id",
                )
                .expect("prepare");
            statement
                .query_map([], |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                        row.get(5)?,
                    ))
                })
                .expect("query")
                .collect::<Result<_, _>>()
                .expect("rows")
        };
        assert_eq!(
            rows,
            vec![
                (
                    "00000000-0000-4000-8000-000000000020".to_owned(),
                    "open".to_owned(),
                    None,
                    None,
                    None,
                    0
                ),
                (
                    "00000000-0000-4000-8000-000000000021".to_owned(),
                    "archived".to_owned(),
                    Some("2026-01-01T00:00:00Z".to_owned()),
                    Some("2026-01-08T00:00:00.000Z".to_owned()),
                    Some(5),
                    0
                ),
            ],
            "open channels stay open; archived channels gain their creation time and a seven-day deadline"
        );
        let authenticated_at: String = connection
            .query_row(
                "SELECT authenticated_at FROM refresh_credentials
                 WHERE grant_id = '00000000-0000-4000-8000-000000000003'",
                [],
                |row| row.get(0),
            )
            .expect("authenticated_at");
        assert_eq!(authenticated_at, "", "old credentials must sign in again");
        for table in ["lifecycle_tickets", "lifecycle_audit"] {
            let count: i64 = connection
                .query_row(&format!("SELECT count(*) FROM {table}"), [], |row| {
                    row.get(0)
                })
                .expect("count");
            assert_eq!(count, 0, "{table} starts empty");
        }
    }

    #[test]
    fn a_failed_version_eleven_migration_leaves_version_ten_intact() {
        let mut connection = Connection::open_in_memory().expect("open");
        for (version, sql) in &MIGRATIONS[..10] {
            apply_one(&mut connection, *version, sql).expect("schema");
        }
        let error = apply_one(
            &mut connection,
            11,
            "CREATE TABLE partial_lifecycle (x INTEGER); CREATE TABLE broken (",
        )
        .expect_err("failed");
        assert_eq!(error.code(), "migration_failed");
        assert_eq!(read_user_version(&connection).unwrap(), 10);
        assert!(!object_exists(&connection, "table", "partial_lifecycle").expect("lookup"));
        assert!(!object_exists(&connection, "table", "channel_lifecycle").expect("lookup"));
        assert!(
            !column_exists(&connection, "refresh_credentials", "authenticated_at").expect("column")
        );
    }

    #[test]
    fn refuses_an_incomplete_version_eleven_schema() {
        let mut connection = Connection::open_in_memory().expect("open");
        run(&mut connection).expect("migrated");
        connection
            .execute_batch("DROP INDEX lifecycle_tickets_by_expiry")
            .expect("drop");
        let error = run(&mut connection).expect_err("refused");
        assert_eq!(error.code(), "invalid_schema");
        match error {
            MigrationError::InvalidSchema { missing } => {
                assert!(
                    missing
                        .iter()
                        .any(|item| item.contains("lifecycle_tickets_by_expiry"))
                );
            }
            other => panic!("unexpected error: {other:?}"),
        }
    }

    #[test]
    fn a_failed_version_ten_migration_leaves_version_nine_intact() {
        let mut connection = Connection::open_in_memory().expect("open");
        for (version, sql) in &MIGRATIONS[..9] {
            apply_one(&mut connection, *version, sql).expect("schema");
        }
        let error = apply_one(
            &mut connection,
            10,
            "CREATE TABLE partial_transitions (x INTEGER); CREATE TABLE broken (",
        )
        .expect_err("failed");
        assert_eq!(error.code(), "migration_failed");
        assert_eq!(read_user_version(&connection).unwrap(), 9);
        assert!(!object_exists(&connection, "table", "partial_transitions").expect("lookup"));
        assert!(!object_exists(&connection, "table", "transition_previews").expect("lookup"));
    }

    #[test]
    fn a_failed_version_nine_migration_leaves_version_eight_intact() {
        let mut connection = Connection::open_in_memory().expect("open");
        for (version, sql) in &MIGRATIONS[..8] {
            apply_one(&mut connection, *version, sql).expect("schema");
        }
        let error = apply_one(
            &mut connection,
            9,
            "CREATE TABLE partial_coordinators (x INTEGER); CREATE TABLE broken (",
        )
        .expect_err("failed");
        assert_eq!(error.code(), "migration_failed");
        assert_eq!(read_user_version(&connection).unwrap(), 8);
        assert!(!object_exists(&connection, "table", "partial_coordinators").expect("lookup"));
        assert!(!object_exists(&connection, "table", "channel_coordinators").expect("lookup"));
    }

    #[test]
    fn refuses_an_incomplete_version_nine_schema() {
        let mut connection = Connection::open_in_memory().expect("open");
        run(&mut connection).expect("migrated");
        connection
            .execute_batch("DROP INDEX coordinator_leases_one_active")
            .expect("drop");
        let error = run(&mut connection).expect_err("refused");
        assert_eq!(error.code(), "invalid_schema");
        match error {
            MigrationError::InvalidSchema { missing } => {
                assert!(
                    missing
                        .iter()
                        .any(|item| item.contains("coordinator_leases_one_active"))
                );
            }
            other => panic!("unexpected error: {other:?}"),
        }
    }

    #[test]
    fn schema_nine_backstops_one_active_coordinator_lease() {
        let mut connection = Connection::open_in_memory().expect("open");
        run(&mut connection).expect("migrated");
        let channel = test_support::fixture_channel(&connection);
        let account = Uuid::new_v4().to_string();
        connection
            .execute(
                "INSERT INTO accounts (account_id, issuer, subject, username, created_at, updated_at)
                 VALUES (?1, 'https://id.example.test', 'subject-1', 'alex', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
                rusqlite::params![account],
            )
            .expect("account");
        let agent = Uuid::new_v4().to_string();
        connection
            .execute(
                "INSERT INTO channel_agents (agent_id, channel_id, account_id, state, created_at)
                 VALUES (?1, ?2, ?3, 'active', '2026-01-01T00:00:00Z')",
                rusqlite::params![agent, channel, account],
            )
            .expect("agent");
        let device = Uuid::new_v4().to_string();
        connection
            .execute(
                "INSERT INTO devices (device_id, account_id, hostname_label, created_at, updated_at, last_seen_at)
                 VALUES (?1, ?2, 'synthetic-host', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
                rusqlite::params![device, account],
            )
            .expect("device");
        let org: String = connection
            .query_row(
                "SELECT org_id FROM channels WHERE channel_id = ?1",
                rusqlite::params![channel],
                |row| row.get(0),
            )
            .expect("org");
        let session = Uuid::new_v4().to_string();
        connection
            .execute(
                "INSERT INTO agent_sessions
                 (session_id, org_id, channel_id, agent_id, account_id, device_id,
                  hostname_label, tool_label, started_at, last_seen)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'synthetic-host', NULL,
                         '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
                rusqlite::params![session, org, channel, agent, account, device],
            )
            .expect("session");
        let lease = |id: &str| {
            connection.execute(
                "INSERT INTO coordinator_leases
                 (channel_id, lease_id, holder_agent_id, session_id, device_id, fencing,
                  granted_at, expires_at, renewed_at, state)
                 VALUES (?1, ?2, ?3, ?4, ?5, 1, '2026-01-01T00:00:00Z',
                         '2026-01-01T00:05:00Z', NULL, 'active')",
                rusqlite::params![channel, id, agent, session, device],
            )
        };
        lease(&Uuid::new_v4().to_string()).expect("first active lease");
        assert!(
            lease(&Uuid::new_v4().to_string()).is_err(),
            "one active role lease per channel"
        );
    }

    #[test]
    fn a_failed_version_eight_migration_leaves_version_seven_intact() {
        let mut connection = Connection::open_in_memory().expect("open");
        for (version, sql) in &MIGRATIONS[..7] {
            apply_one(&mut connection, *version, sql).expect("schema");
        }
        let error = apply_one(
            &mut connection,
            8,
            "CREATE TABLE partial_claims (x INTEGER); CREATE TABLE broken (",
        )
        .expect_err("failed");
        assert_eq!(error.code(), "migration_failed");
        assert_eq!(read_user_version(&connection).unwrap(), 7);
        assert!(!object_exists(&connection, "table", "partial_claims").expect("lookup"));
        assert!(!object_exists(&connection, "table", "claims").expect("lookup"));
        assert!(!object_exists(&connection, "table", "work_assignments").expect("lookup"));
        assert!(!object_exists(&connection, "table", "mutation_receipts").expect("lookup"));
    }

    #[test]
    fn refuses_an_incomplete_version_eight_schema() {
        let mut connection = Connection::open_in_memory().expect("open");
        run(&mut connection).expect("migrated");
        connection
            .execute_batch("DROP INDEX claims_one_active")
            .expect("drop");
        let error = run(&mut connection).expect_err("refused");
        assert_eq!(error.code(), "invalid_schema");
        match error {
            MigrationError::InvalidSchema { missing } => {
                assert!(
                    missing
                        .iter()
                        .any(|item| item.contains("claims_one_active"))
                );
            }
            other => panic!("unexpected error: {other:?}"),
        }
    }

    #[test]
    fn refuses_an_incomplete_version_seven_schema() {
        let mut connection = Connection::open_in_memory().expect("open");
        run(&mut connection).expect("migrated");
        connection
            .execute_batch("DROP TRIGGER message_attachments_immutable_update")
            .expect("drop");
        let error = run(&mut connection).expect_err("refused");
        assert_eq!(error.code(), "invalid_schema");
        match error {
            MigrationError::InvalidSchema { missing } => {
                assert!(
                    missing
                        .iter()
                        .any(|item| item.contains("message_attachments_immutable_update"))
                );
            }
            other => panic!("unexpected error: {other:?}"),
        }
    }

    #[test]
    fn schema_seven_requires_a_blob_only_when_complete_and_refuses_rewrites() {
        let mut connection = Connection::open_in_memory().expect("open");
        run(&mut connection).expect("migrated");
        let channel = test_support::fixture_channel(&connection);
        let agent = Uuid::new_v4().to_string();
        let account = Uuid::new_v4().to_string();
        connection
            .execute(
                "INSERT INTO accounts (account_id, issuer, subject, username, created_at, updated_at)
                 VALUES (?1, 'https://id.example.test', 'subject-1', 'alex', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
                rusqlite::params![account],
            )
            .expect("account");
        connection
            .execute(
                "INSERT INTO channel_agents (agent_id, channel_id, account_id, state, created_at)
                 VALUES (?1, ?2, ?3, 'active', '2026-01-01T00:00:00Z')",
                rusqlite::params![agent, channel, account],
            )
            .expect("agent");
        let upload = Uuid::new_v4().to_string();
        let sha = "a".repeat(64);
        connection
            .execute(
                "INSERT INTO uploads
                 (upload_id, channel_id, sender_agent_id, generation, operation_id,
                  message_id, manifest_index, name, size_bytes, sha256, state,
                  durable_offset, created_at, expires_at)
                 VALUES (?1, ?2, ?3, 1, ?4, ?5, 1, 'notes.txt', 4, ?6, 'reserved', 0,
                         '2026-01-01T00:00:00Z', '2026-01-02T00:00:00Z')",
                rusqlite::params![
                    upload,
                    channel,
                    agent,
                    Uuid::new_v4().to_string(),
                    Uuid::new_v4().to_string(),
                    sha
                ],
            )
            .expect("reserved upload");
        // A complete upload without a blob is refused by the table CHECK.
        assert!(
            connection
                .execute(
                    "UPDATE uploads SET state = 'complete' WHERE upload_id = ?1",
                    rusqlite::params![upload]
                )
                .is_err(),
            "state='complete' requires a blob"
        );
        let blob = Uuid::new_v4().to_string();
        connection
            .execute(
                "INSERT INTO blobs (blob_id, channel_id, size_bytes, sha256, created_at)
                 VALUES (?1, ?2, 4, ?3, '2026-01-01T00:00:00Z')",
                rusqlite::params![blob, channel, sha],
            )
            .expect("blob");
        assert!(
            connection
                .execute(
                    "UPDATE blobs SET size_bytes = 5 WHERE blob_id = ?1",
                    rusqlite::params![blob]
                )
                .is_err(),
            "blobs are immutable"
        );
        assert!(
            connection
                .execute(
                    "DELETE FROM blobs WHERE blob_id = ?1",
                    rusqlite::params![blob]
                )
                .is_err(),
            "blobs are immutable"
        );
    }

    #[test]
    fn a_failed_version_four_migration_leaves_version_three_intact() {
        let mut connection = Connection::open_in_memory().expect("open");
        for (version, sql) in &MIGRATIONS[..3] {
            apply_one(&mut connection, *version, sql).expect("schema");
        }
        let error = apply_one(
            &mut connection,
            4,
            "CREATE TABLE partial_membership (x INTEGER); CREATE TABLE broken (",
        )
        .expect_err("failed");
        assert_eq!(error.code(), "migration_failed");
        assert_eq!(read_user_version(&connection).unwrap(), 3);
        assert!(!object_exists(&connection, "table", "partial_membership").expect("lookup"));
        assert!(!object_exists(&connection, "table", "invitations").expect("lookup"));
    }

    #[test]
    fn a_failed_version_two_migration_leaves_version_one_intact() {
        let mut connection = Connection::open_in_memory().expect("open");
        apply_one(&mut connection, 1, MIGRATIONS[0].1).expect("schema 1");
        let error = apply_one(
            &mut connection,
            2,
            "CREATE TABLE partial_auth (x INTEGER); CREATE TABLE broken (",
        )
        .expect_err("failed");
        assert_eq!(error.code(), "migration_failed");
        assert_eq!(read_user_version(&connection).unwrap(), 1);
        assert!(!object_exists(&connection, "table", "partial_auth").expect("lookup"));
        assert!(!object_exists(&connection, "table", "accounts").expect("lookup"));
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
    fn refuses_an_incomplete_version_one_before_migrating() {
        let mut connection = Connection::open_in_memory().expect("open");
        apply_one(&mut connection, 1, MIGRATIONS[0].1).expect("schema 1");
        connection
            .execute_batch("DROP TRIGGER events_contiguous")
            .expect("drop");
        let error = run(&mut connection).expect_err("refused");
        assert_eq!(error.code(), "invalid_schema");
        assert_eq!(read_user_version(&connection).unwrap(), 1);
        for table in V2_TABLES {
            assert!(
                !object_exists(&connection, "table", table).expect("lookup"),
                "a refused version-1 database must not gain {table}"
            );
        }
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

    #[test]
    fn migrates_a_version_eleven_database_and_recreates_purge_triggers() {
        let mut connection = Connection::open_in_memory().expect("open");
        connection
            .pragma_update(None, "foreign_keys", "ON")
            .expect("foreign keys");
        for (version, sql) in &MIGRATIONS[..11] {
            apply_one(&mut connection, *version, sql).expect("schema");
        }
        assert_eq!(read_user_version(&connection).unwrap(), 11);
        let version = run(&mut connection).expect("upgrade");
        assert_eq!(version, SCHEMA_VERSION);
        for table in V12_TABLES {
            assert!(
                object_exists(&connection, "table", table).expect("lookup"),
                "missing {table}"
            );
        }
        for index in V12_INDEXES {
            assert!(
                object_exists(&connection, "index", index).expect("lookup"),
                "missing {index}"
            );
        }
        for trigger in V12_PURGE_DELETE_TRIGGERS {
            let sql = trigger_sql(&connection, trigger)
                .expect("lookup")
                .expect("trigger");
            assert!(
                sql.contains("phase = 'purging'"),
                "{trigger} must permit deletion only while purging"
            );
        }
        for table in V13_TABLES {
            assert!(
                object_exists(&connection, "table", table).expect("lookup"),
                "missing {table}"
            );
        }
        // The audit CHECK accepts the approval action added by 012.
        connection
            .execute_batch(
                "INSERT INTO organisations (org_id, name, created_at)
                 VALUES ('00000000-0000-4000-8000-000000000010', 'Synthetic', '2026-01-01T00:00:00Z');
                 INSERT INTO accounts (account_id, issuer, subject, created_at, updated_at)
                 VALUES ('00000000-0000-4000-8000-000000000040', 'https://id.example.test', 'subject-1',
                         '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
                 INSERT INTO lifecycle_audit
                     (audit_id, channel_id, actor_account_id, action, preview_revision,
                      generation, detail_json, created_at)
                 VALUES ('00000000-0000-4000-8000-000000000050',
                         '00000000-0000-4000-8000-000000000020',
                         '00000000-0000-4000-8000-000000000040', 'purge_approve', 0, 1, '{}',
                         '2026-01-01T00:00:00Z');",
            )
            .expect("purge_approve audit row");
        // Deletion outside purging still raises the immutable error.
        connection
            .execute(
                "INSERT INTO channels (channel_id, org_id, created_at)
                 VALUES ('00000000-0000-4000-8000-000000000020',
                         '00000000-0000-4000-8000-000000000010', '2026-01-01T00:00:00Z')",
                [],
            )
            .expect("channel");
        connection
            .execute(
                "INSERT INTO channel_lifecycle (channel_id, phase, updated_at)
                 VALUES ('00000000-0000-4000-8000-000000000020', 'open', '2026-01-01T00:00:00Z')",
                [],
            )
            .expect("lifecycle");
        connection
            .execute(
                "INSERT INTO events (channel_id, seq, event_id, kind, payload, created_at)
                 VALUES ('00000000-0000-4000-8000-000000000020', 1,
                         '00000000-0000-4000-8000-000000000060', 'direct', '{}',
                         '2026-01-01T00:00:00Z')",
                [],
            )
            .expect("event");
        assert!(
            connection
                .execute(
                    "DELETE FROM events WHERE channel_id = '00000000-0000-4000-8000-000000000020'",
                    [],
                )
                .is_err(),
            "an open channel's events stay immutable"
        );
        connection
            .execute(
                "UPDATE channel_lifecycle SET phase = 'purging'
                 WHERE channel_id = '00000000-0000-4000-8000-000000000020'",
                [],
            )
            .expect("purging");
        connection
            .execute(
                "DELETE FROM events WHERE channel_id = '00000000-0000-4000-8000-000000000020'",
                [],
            )
            .expect("a purging channel's events are deletable");
    }

    #[test]
    fn a_failed_version_twelve_migration_leaves_version_eleven_intact() {
        let mut connection = Connection::open_in_memory().expect("open");
        for (version, sql) in &MIGRATIONS[..11] {
            apply_one(&mut connection, *version, sql).expect("schema");
        }
        let error = apply_one(
            &mut connection,
            12,
            "CREATE TABLE partial_purge (x INTEGER); CREATE TABLE broken (",
        )
        .expect_err("failed");
        assert_eq!(error.code(), "migration_failed");
        assert_eq!(read_user_version(&connection).unwrap(), 11);
        assert!(!object_exists(&connection, "table", "partial_purge").expect("lookup"));
        assert!(!object_exists(&connection, "table", "purge_jobs").expect("lookup"));
        let sql = trigger_sql(&connection, "events_immutable_delete")
            .expect("lookup")
            .expect("trigger");
        assert!(
            !sql.contains("phase = 'purging'"),
            "a failed 012 must not recreate the trigger"
        );
    }

    #[test]
    fn refuses_an_incomplete_version_twelve_schema() {
        let mut connection = Connection::open_in_memory().expect("open");
        run(&mut connection).expect("migrated");
        connection
            .execute_batch("DROP INDEX purge_jobs_one_active")
            .expect("drop");
        let error = run(&mut connection).expect_err("refused");
        assert_eq!(error.code(), "invalid_schema");
        match error {
            MigrationError::InvalidSchema { missing } => {
                assert!(
                    missing
                        .iter()
                        .any(|item| item.contains("purge_jobs_one_active"))
                );
            }
            other => panic!("unexpected error: {other:?}"),
        }
    }

    #[test]
    fn migrates_a_version_twelve_database_and_backfills_retention() {
        let mut connection = Connection::open_in_memory().expect("open");
        connection
            .pragma_update(None, "foreign_keys", "ON")
            .expect("foreign keys");
        for (version, sql) in &MIGRATIONS[..12] {
            apply_one(&mut connection, *version, sql).expect("schema");
        }
        assert_eq!(read_user_version(&connection).unwrap(), 12);
        connection
            .execute_batch(
                "INSERT INTO organisations (org_id, name, created_at)
                 VALUES ('00000000-0000-4000-8000-000000000010', 'Synthetic', '2026-01-01T00:00:00Z');
                 INSERT INTO channels (channel_id, org_id, created_at)
                 VALUES ('00000000-0000-4000-8000-000000000020',
                         '00000000-0000-4000-8000-000000000010', '2026-01-01T00:00:00Z');",
            )
            .expect("existing channel");

        let version = run(&mut connection).expect("upgrade");
        assert_eq!(version, SCHEMA_VERSION);
        for table in V13_TABLES {
            assert!(
                object_exists(&connection, "table", table).expect("lookup"),
                "missing {table}"
            );
        }
        for index in V13_INDEXES {
            assert!(
                object_exists(&connection, "index", index).expect("lookup"),
                "missing {index}"
            );
        }
        for trigger in V13_TRIGGERS {
            assert!(
                object_exists(&connection, "trigger", trigger).expect("lookup"),
                "missing {trigger}"
            );
        }

        // Every existing channel is backfilled at revision 0.
        let (revision, last_job, last_trim): (i64, Option<String>, Option<String>) = connection
            .query_row(
                "SELECT revision, last_job_id, last_trim_at FROM channel_retention
                 WHERE channel_id = '00000000-0000-4000-8000-000000000020'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .expect("backfilled row");
        assert_eq!(revision, 0);
        assert!(last_job.is_none());
        assert!(last_trim.is_none());

        // The trigger keeps a row for a channel created after the migration.
        connection
            .execute(
                "INSERT INTO channels (channel_id, org_id, created_at)
                 VALUES ('00000000-0000-4000-8000-000000000030',
                         '00000000-0000-4000-8000-000000000010', '2026-02-01T00:00:00Z')",
                [],
            )
            .expect("new channel");
        let revision: i64 = connection
            .query_row(
                "SELECT revision FROM channel_retention
                 WHERE channel_id = '00000000-0000-4000-8000-000000000030'",
                [],
                |row| row.get(0),
            )
            .expect("trigger row");
        assert_eq!(revision, 0);
    }

    #[test]
    fn a_failed_version_thirteen_migration_leaves_version_twelve_intact() {
        let mut connection = Connection::open_in_memory().expect("open");
        for (version, sql) in &MIGRATIONS[..12] {
            apply_one(&mut connection, *version, sql).expect("schema");
        }
        let error = apply_one(
            &mut connection,
            13,
            "CREATE TABLE partial_retention (x INTEGER); CREATE TABLE broken (",
        )
        .expect_err("failed");
        assert_eq!(error.code(), "migration_failed");
        assert_eq!(read_user_version(&connection).unwrap(), 12);
        assert!(!object_exists(&connection, "table", "partial_retention").expect("lookup"));
        assert!(!object_exists(&connection, "table", "channel_retention").expect("lookup"));
        assert!(!object_exists(&connection, "index", "messages_by_thread").expect("lookup"));
    }

    #[test]
    fn a_failed_version_fifteen_migration_leaves_version_fourteen_intact() {
        let mut connection = Connection::open_in_memory().expect("open");
        for (version, sql) in &MIGRATIONS[..14] {
            apply_one(&mut connection, *version, sql).expect("schema");
        }
        let error = apply_one(
            &mut connection,
            15,
            "CREATE TABLE partial_policy (x INTEGER); CREATE TABLE broken (",
        )
        .expect_err("failed");
        assert_eq!(error.code(), "migration_failed");
        assert_eq!(read_user_version(&connection).unwrap(), 14);
        assert!(!object_exists(&connection, "table", "partial_policy").expect("lookup"));
        assert!(!object_exists(&connection, "table", "retention_policies").expect("lookup"));
        assert!(!object_exists(&connection, "index", "retention_policies_by_due").expect("lookup"));
    }

    #[test]
    fn adding_passwords_keeps_every_approval_and_activity_entry() {
        let mut connection = Connection::open_in_memory().expect("open");
        connection
            .pragma_update(None, "foreign_keys", "ON")
            .expect("foreign keys");
        for (version, sql) in &MIGRATIONS[..16] {
            apply_one(&mut connection, *version, sql).expect("schema");
        }
        connection
            .execute_batch(
                "INSERT INTO organisations (org_id, name, created_at)
                 VALUES ('00000000-0000-4000-8000-000000000010', 'Synthetic', '2026-01-01');
                 INSERT INTO accounts (account_id, issuer, subject, username, created_at, updated_at)
                 VALUES ('00000000-0000-4000-8000-000000000040', 'local', 'sam', 'Sam',
                         '2026-01-01', '2026-01-01');
                 INSERT INTO approvals (approval_id, org_id, account_id, channel_id, action,
                                        ticket_id, digest, summary_json, created_at, expires_at,
                                        method, approved_at, used_at)
                 VALUES ('00000000-0000-4000-8000-0000000000c1',
                         '00000000-0000-4000-8000-000000000010',
                         '00000000-0000-4000-8000-000000000040',
                         '00000000-0000-4000-8000-000000000020', 'purge', 'ticket', 'digest',
                         '{}', 'c', 'e', 'passkey', 'a', 'u');
                 INSERT INTO org_audit (audit_id, org_id, actor_account_id, action,
                                        target_account_id, target_device_id, created_at)
                 VALUES ('00000000-0000-4000-8000-0000000000d1',
                         '00000000-0000-4000-8000-000000000010',
                         '00000000-0000-4000-8000-000000000040', 'passkey_add', 'person',
                         'device', 'when');",
            )
            .expect("version 16 rows");
        let read = |connection: &Connection| -> (String, String) {
            connection
                .query_row(
                    "SELECT (SELECT concat_ws('|', approval_id, org_id, account_id, channel_id,
                                action, ticket_id, digest, summary_json, created_at, expires_at,
                                method, approved_at, used_at) FROM approvals),
                            (SELECT concat_ws('|', audit_id, org_id, actor_account_id, action,
                                target_account_id, target_device_id, created_at) FROM org_audit)",
                    [],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .expect("one row in each")
        };
        let before = read(&connection);
        assert_eq!(run(&mut connection).expect("upgrade"), SCHEMA_VERSION);
        assert_eq!(read(&connection), before);
        connection
            .execute("UPDATE approvals SET method = 'password'", [])
            .expect("a password may approve");
        assert!(
            connection
                .execute("UPDATE approvals SET method = 'other'", [])
                .is_err()
        );
    }

    #[test]
    fn refuses_an_incomplete_version_thirteen_schema() {
        let mut connection = Connection::open_in_memory().expect("open");
        run(&mut connection).expect("migrated");
        connection
            .execute_batch("DROP INDEX messages_by_thread")
            .expect("drop");
        let error = run(&mut connection).expect_err("refused");
        assert_eq!(error.code(), "invalid_schema");
        match error {
            MigrationError::InvalidSchema { missing } => {
                assert!(
                    missing
                        .iter()
                        .any(|item| item.contains("messages_by_thread"))
                );
            }
            other => panic!("unexpected error: {other:?}"),
        }
    }

    #[test]
    fn migrates_a_version_thirteen_database_and_rebuilds_content_free_tables() {
        let mut connection = Connection::open_in_memory().expect("open");
        connection
            .pragma_update(None, "foreign_keys", "ON")
            .expect("foreign keys");
        for (version, sql) in &MIGRATIONS[..13] {
            apply_one(&mut connection, *version, sql).expect("schema");
        }
        assert_eq!(read_user_version(&connection).unwrap(), 13);
        let digest = "a".repeat(64);
        connection
            .execute_batch(&format!(
                "INSERT INTO organisations (org_id, name, created_at)
                 VALUES ('00000000-0000-4000-8000-000000000010', 'Synthetic', '2026-01-01T00:00:00Z');
                 INSERT INTO accounts (account_id, issuer, subject, username, created_at, updated_at)
                 VALUES ('00000000-0000-4000-8000-000000000040',
                         'https://id.example.test', 'subject-1', 'alex',
                         '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
                 INSERT INTO channels (channel_id, org_id, name, display_name, created_at)
                 VALUES ('00000000-0000-4000-8000-000000000020',
                         '00000000-0000-4000-8000-000000000010',
                         'infra', 'Infra', '2026-01-01T00:00:00Z');
                 INSERT INTO channel_agents (agent_id, channel_id, account_id, state, created_at)
                 VALUES ('00000000-0000-4000-8000-000000000030',
                         '00000000-0000-4000-8000-000000000020',
                         '00000000-0000-4000-8000-000000000040',
                         'active', '2026-01-01T00:00:00Z');
                 INSERT INTO messages
                 (channel_id, message_id, thread_id, parent_id, sender_agent_id,
                  recipient_agent_id, kind, requires_response, subject, body, created_at)
                 VALUES ('00000000-0000-4000-8000-000000000020',
                         '00000000-0000-4000-8000-000000000050',
                         '00000000-0000-4000-8000-000000000050', NULL,
                         '00000000-0000-4000-8000-000000000030', NULL, 'status', 0,
                         '', 'kept', '2026-01-01T00:00:00Z');
                 INSERT INTO message_receipts
                 (channel_id, sender_agent_id, operation_id, digest, message_id, seq, created_at)
                 VALUES ('00000000-0000-4000-8000-000000000020',
                         '00000000-0000-4000-8000-000000000030',
                         '00000000-0000-4000-8000-000000000060', '{digest}',
                         '00000000-0000-4000-8000-000000000050', 1,
                         '2026-01-01T00:00:00Z');
                 INSERT INTO claim_fencing_counters (channel_id, message_id, last_fencing)
                 VALUES ('00000000-0000-4000-8000-000000000020',
                         '00000000-0000-4000-8000-000000000050', 7);"
            ))
            .expect("pre-014 rows");
        let receipts_before: i64 = connection
            .query_row("SELECT count(*) FROM message_receipts", [], |row| {
                row.get(0)
            })
            .expect("receipt count");
        let fencing_before: i64 = connection
            .query_row("SELECT count(*) FROM claim_fencing_counters", [], |row| {
                row.get(0)
            })
            .expect("fencing count");
        assert_eq!(receipts_before, 1);
        assert_eq!(fencing_before, 1);

        let version = run(&mut connection).expect("upgrade");
        assert_eq!(version, SCHEMA_VERSION);
        let receipts_after: i64 = connection
            .query_row("SELECT count(*) FROM message_receipts", [], |row| {
                row.get(0)
            })
            .expect("receipt count");
        let fencing_after: i64 = connection
            .query_row("SELECT count(*) FROM claim_fencing_counters", [], |row| {
                row.get(0)
            })
            .expect("fencing count");
        assert_eq!(receipts_after, receipts_before, "receipt rows preserved");
        assert_eq!(fencing_after, fencing_before, "fencing rows preserved");
        for table in V14_TABLES {
            assert!(
                object_exists(&connection, "table", table).expect("lookup"),
                "missing {table}"
            );
        }
        for index in V14_INDEXES {
            assert!(
                object_exists(&connection, "index", index).expect("lookup"),
                "missing {index}"
            );
        }
        for trigger in V14_DELETE_TRIGGERS {
            assert!(
                object_exists(&connection, "trigger", trigger).expect("lookup"),
                "missing {trigger}"
            );
        }
        // The rebuilt tables keep their rows and no longer reference `messages`.
        let receipt: (String, i64) = connection
            .query_row(
                "SELECT message_id, seq FROM message_receipts
                 WHERE channel_id = '00000000-0000-4000-8000-000000000020'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .expect("receipt kept");
        assert_eq!(
            receipt,
            ("00000000-0000-4000-8000-000000000050".to_owned(), 1)
        );
        let fencing: i64 = connection
            .query_row(
                "SELECT last_fencing FROM claim_fencing_counters
                 WHERE channel_id = '00000000-0000-4000-8000-000000000020'",
                [],
                |row| row.get(0),
            )
            .expect("fencing kept");
        assert_eq!(fencing, 7);
        for table in V14_REBUILT_TABLES {
            for (referenced, _from) in foreign_keys(&connection, table).expect("fk list") {
                assert_ne!(
                    referenced, "messages",
                    "{table} must not reference messages after 014"
                );
            }
        }
        // Outside a trim or purge, the recreated trigger still refuses deletion.
        let error = connection
            .execute(
                "DELETE FROM messages
                 WHERE channel_id = '00000000-0000-4000-8000-000000000020'",
                [],
            )
            .expect_err("immutable");
        assert!(error.to_string().contains("immutable"));
        // A `retiring` trim item scoped to this thread permits the delete, so a
        // receipt and fencing row survive while the message row is removed.
        connection
            .execute_batch(
                "INSERT INTO trim_jobs
                 (job_id, channel_id, org_id, source, actor_account_id, generation,
                  retention_revision, cutoff, high_water_seq, eligible_digest, phase,
                  checkpoint_json, counts_json, report_json, created_at, updated_at)
                 VALUES ('00000000-0000-4000-8000-000000000070',
                         '00000000-0000-4000-8000-000000000020',
                         '00000000-0000-4000-8000-000000000010', 'operator',
                         '00000000-0000-4000-8000-000000000040', 1, 0,
                         '2026-01-01T00:00:00Z', 1, 'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa',
                         'retiring', '{}', '{}', '{}',
                         '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
                 INSERT INTO trim_items (job_id, thread_id, size_bytes, state, reason)
                 VALUES ('00000000-0000-4000-8000-000000000070',
                         '00000000-0000-4000-8000-000000000050', 0, 'pending', NULL);",
            )
            .expect("trim job");
        connection
            .execute(
                "DELETE FROM messages
                 WHERE channel_id = '00000000-0000-4000-8000-000000000020'",
                [],
            )
            .expect("trim-scoped delete");
        let messages: i64 = connection
            .query_row("SELECT count(*) FROM messages", [], |row| row.get(0))
            .expect("count");
        assert_eq!(messages, 0, "the message row is retired");
        let receipts: i64 = connection
            .query_row("SELECT count(*) FROM message_receipts", [], |row| {
                row.get(0)
            })
            .expect("count");
        assert_eq!(receipts, 1, "the receipt survives retirement");
        let fencing: i64 = connection
            .query_row("SELECT count(*) FROM claim_fencing_counters", [], |row| {
                row.get(0)
            })
            .expect("count");
        assert_eq!(fencing, 1, "the fencing counter survives retirement");
    }

    #[test]
    fn a_failed_version_fourteen_migration_leaves_version_thirteen_intact() {
        let mut connection = Connection::open_in_memory().expect("open");
        for (version, sql) in &MIGRATIONS[..13] {
            apply_one(&mut connection, *version, sql).expect("schema");
        }
        let error = apply_one(
            &mut connection,
            14,
            "CREATE TABLE partial_trim (x INTEGER); CREATE TABLE broken (",
        )
        .expect_err("failed");
        assert_eq!(error.code(), "migration_failed");
        assert_eq!(read_user_version(&connection).unwrap(), 13);
        assert!(!object_exists(&connection, "table", "partial_trim").expect("lookup"));
        assert!(!object_exists(&connection, "table", "trim_jobs").expect("lookup"));
        assert!(!object_exists(&connection, "table", "message_retirements").expect("lookup"));
    }

    #[test]
    fn refuses_an_incomplete_version_fourteen_schema() {
        let mut connection = Connection::open_in_memory().expect("open");
        run(&mut connection).expect("migrated");
        connection
            .execute_batch("DROP INDEX trim_jobs_one_active")
            .expect("drop");
        let error = run(&mut connection).expect_err("refused");
        assert_eq!(error.code(), "invalid_schema");
        match error {
            MigrationError::InvalidSchema { missing } => {
                assert!(
                    missing
                        .iter()
                        .any(|item| item.contains("trim_jobs_one_active"))
                );
            }
            other => panic!("unexpected error: {other:?}"),
        }
    }
}
