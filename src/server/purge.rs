//! Resumable purge job, purge approval and job status (F-041).
//!
//! The purge request is one `BEGIN IMMEDIATE` transaction: it re-checks
//! authority, a person's approval, the archived phase, the purge ticket, the restore
//! deadline, legal hold, retention and the second approval, then compare-and-
//! sets `channel_lifecycle` from `archived` to `purging`. Restore uses the same
//! CAS, so exactly one of restore and purge wins. The request advances
//! `channels.generation`, keeps `channels.state = 'archived'` (every data route
//! continues to answer `channel_not_open`), inserts a durable `purge_jobs` row
//! and writes an account-keyed receipt.
//!
//! The job worker advances the job through short writer transactions and does
//! every file operation outside the writer. `checkpoint_json` carries the
//! current table and counts only. Deletion is by channel ID in FK-safe batches;
//! the immutability triggers permit a delete only while the lifecycle phase is
//! `purging`. Verification requires zero live rows, zero staged bytes and zero
//! payload files; the report separately names held backups, open download
//! streams, SQLite free pages, WAL bytes and the unknown snapshot/off-host
//! state. A tombstone, never a stored `purged` phase, is the durable record.

use crate::server::approvals;
use crate::server::config::LifecycleConfig;
use crate::server::context::AuthContext;
use crate::server::coordination::{digest, stored_receipt, write_receipt};
use crate::server::error::AuthError;
use crate::server::events::rfc3339_utc;
use crate::server::is_uuid;
use crate::server::lifecycle::{
    LifecycleInput, consume_ticket, earliest_purge_at, lifecycle_digest, load_phase, load_ticket,
    validate_lifecycle, write_audit,
};
use crate::server::membership::{
    ChannelRole, channel_membership, require_active_member, require_channel_admin,
    require_human_member, resolve_channel_any,
};
use crate::server::retention::{delete_for_messages, messages_of_thread};
use crate::server::stream::StreamHub;
use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::path::Path;
use std::time::{Duration, SystemTime};
use uuid::Uuid;

/// Deletion batches are bounded so a large purge never holds the writer for
/// long enough to stall every other channel (S5-R3).
pub const DELETE_BATCH: usize = 500;

/// Content-free failure codes the worker records. Anything else is stored as
/// `step_failed`, so an error message can never leak into `error_class`.
const FAILURE_CLASSES: &[&str] = &["file_delete_failed", "rescan_failed", "step_failed"];

/// What a job waits on that a legal hold stopped.
const LEGAL_HOLD: &str = "legal_hold";

/// The phases a `failed` job may resume from. The checkpoint keeps the phase
/// that could not finish, so a restart repeats that step rather than skipping
/// it (S7-R2 decision 13).
const RESUME_PHASES: &[&str] = &[
    "requested",
    "revoking",
    "draining",
    "inventory",
    "deleting",
    "rescanning",
    "verifying",
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PurgeApproveInput {
    pub channel_id: String,
    pub operation_id: String,
    pub ticket_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PurgeApproveOutcome {
    pub approved: bool,
    pub channel_id: String,
    pub ticket_id: String,
    pub approver_account_id: String,
    pub replayed: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PurgeRequestOutcome {
    pub state: String,
    pub job_id: String,
    pub generation: i64,
    pub phase: String,
    pub replayed: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PurgeStepAction {
    /// Submit another step immediately.
    Continue,
    /// Wait for download streams and maintenance leases to clear.
    Drain {
        channel_id: String,
    },
    /// Delete the channel's stage and blob directories outside the writer.
    /// A legal hold is set. Nothing of it goes on before a restart without one.
    Held,
    DeleteFiles {
        channel_id: String,
    },
    /// Scan the channel directories for leftovers outside the writer.
    ScanFiles {
        channel_id: String,
    },
    Completed,
    Failed,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PurgeFileReport {
    pub deleted_files: i64,
    pub deleted_bytes: i64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PurgeScanReport {
    pub staged_bytes: i64,
    pub payload_files: i64,
    pub open_file_handles: i64,
    pub held_backups: i64,
    pub held_backup_latest: Option<String>,
    pub wal_bytes: i64,
    pub sweep_checkpoint: Option<String>,
}

struct JobRow {
    job_id: String,
    channel_id: String,
    org_id: String,
    actor_account_id: String,
    generation: i64,
    phase: String,
    checkpoint_json: String,
    created_at: String,
}

type JobRowValues = (String, String, String, String, i64, String, String, String);
type JobStatusValues = (
    String,
    String,
    String,
    String,
    i64,
    String,
    String,
    Option<String>,
    Option<String>,
    Option<String>,
    String,
    String,
    Option<String>,
    Option<String>,
);

fn load_job(transaction: &Transaction<'_>, job_id: &str) -> Result<JobRow, AuthError> {
    let row: Option<JobRowValues> = transaction
        .query_row(
            "SELECT job_id, channel_id, org_id, actor_account_id, generation, phase,
                    checkpoint_json, created_at
             FROM purge_jobs WHERE job_id = ?1",
            params![job_id],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                    row.get(6)?,
                    row.get(7)?,
                ))
            },
        )
        .optional()
        .map_err(|_| AuthError::Internal)?;
    let Some((
        job_id,
        channel_id,
        org_id,
        actor_account_id,
        generation,
        phase,
        checkpoint_json,
        created_at,
    )) = row
    else {
        return Err(AuthError::NotFound);
    };
    Ok(JobRow {
        job_id,
        channel_id,
        org_id,
        actor_account_id,
        generation,
        phase,
        checkpoint_json,
        created_at,
    })
}

fn checkpoint(value: &str) -> Value {
    serde_json::from_str(value).unwrap_or_else(|_| json!({}))
}

fn checkpoint_phase(value: &str) -> Option<String> {
    checkpoint(value)
        .get("phase")
        .and_then(Value::as_str)
        .map(str::to_owned)
}

fn update_job(
    transaction: &Transaction<'_>,
    job_id: &str,
    phase: &str,
    update: &Value,
    now_text: &str,
) -> Result<(), AuthError> {
    let current: Option<String> = transaction
        .query_row(
            "SELECT checkpoint_json FROM purge_jobs WHERE job_id = ?1",
            params![job_id],
            |row| row.get(0),
        )
        .optional()
        .map_err(|_| AuthError::Internal)?;
    let mut merged = current
        .as_deref()
        .map(checkpoint)
        .unwrap_or_else(|| json!({}));
    if let (Some(object), Some(fields)) = (merged.as_object_mut(), update.as_object()) {
        for (key, value) in fields {
            object.insert(key.clone(), value.clone());
        }
        // Drain observations are only meaningful while draining; the held
        // backup evidence is kept for the final report fallback.
        // The same goes for a deletion that waits for a backup.
        if phase != "draining" && !fields.contains_key("waiting_on") {
            object.remove("waiting_on");
            object.remove("open_streams");
        }
    } else {
        merged = update.clone();
    }
    let text = merged.to_string();
    if text.len() > 4096 {
        return Err(AuthError::Internal);
    }
    transaction
        .execute(
            "UPDATE purge_jobs SET phase = ?2, checkpoint_json = ?3, updated_at = ?4
             WHERE job_id = ?1",
            params![job_id, phase, text, now_text],
        )
        .map_err(|_| AuthError::Internal)?;
    Ok(())
}

/// Refuse the approval unless the account is an active human channel or
/// organisation administrator.
fn is_active_human_admin(
    transaction: &Transaction<'_>,
    org_id: &str,
    channel_id: &str,
    account_id: &str,
) -> Result<bool, AuthError> {
    let org: Option<(String, String)> = transaction
        .query_row(
            "SELECT role, kind FROM org_memberships
             WHERE org_id = ?1 AND account_id = ?2 AND state = 'active'",
            params![org_id, account_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .map_err(|_| AuthError::Internal)?;
    let Some((role, kind)) = org else {
        return Ok(false);
    };
    if kind != "human" {
        return Ok(false);
    }
    if role == "admin" {
        return Ok(true);
    }
    let membership: Option<String> = transaction
        .query_row(
            "SELECT role FROM channel_memberships
             WHERE channel_id = ?1 AND account_id = ?2 AND state = 'active'
             ORDER BY role = 'admin' DESC LIMIT 1",
            params![channel_id, account_id],
            |row| row.get(0),
        )
        .optional()
        .map_err(|_| AuthError::Internal)?;
    Ok(membership.as_deref() == Some("admin"))
}

/// True when the account still holds an active membership in the organisation.
pub(crate) fn active_org_member(
    connection: &Connection,
    org_id: &str,
    account_id: &str,
) -> Result<bool, AuthError> {
    connection
        .query_row(
            "SELECT EXISTS(
                 SELECT 1 FROM org_memberships
                 WHERE org_id = ?1 AND account_id = ?2 AND state = 'active'
             )",
            params![org_id, account_id],
            |row| row.get(0),
        )
        .map_err(|_| AuthError::Internal)
}

/// The recorded requester or second approver of a purge job for this channel,
/// while that account is still an active organisation member. The purge job
/// revokes every channel membership, so this is the only control-plane read
/// that survives the `revoking` phase (F-041 fix pass).
pub(crate) fn is_purge_operator_for_channel(
    connection: &Connection,
    org_id: &str,
    channel_id: &str,
    account_id: &str,
) -> Result<bool, AuthError> {
    let recorded: bool = connection
        .query_row(
            "SELECT EXISTS(
                 SELECT 1 FROM purge_jobs
                 WHERE channel_id = ?1 AND org_id = ?2
                   AND (actor_account_id = ?3 OR second_approver_account_id = ?3)
             )",
            params![channel_id, org_id, account_id],
            |row| row.get(0),
        )
        .map_err(|_| AuthError::Internal)?;
    if !recorded {
        return Ok(false);
    }
    active_org_member(connection, org_id, account_id)
}

fn validate_approve(input: &PurgeApproveInput) -> Result<(), AuthError> {
    if !is_uuid(&input.channel_id) || !is_uuid(&input.operation_id) || !is_uuid(&input.ticket_id) {
        return Err(AuthError::InvalidPayload);
    }
    Ok(())
}

/// Record one second approver for the same purge ticket. Idempotent by
/// `(channel, ticket, approver)`.
pub fn approve(
    connection: &mut Connection,
    context: &AuthContext,
    input: &PurgeApproveInput,
    now: SystemTime,
) -> Result<PurgeApproveOutcome, AuthError> {
    validate_approve(input)?;
    let now_text = rfc3339_utc(now);
    let transaction = connection
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|_| AuthError::Internal)?;
    let org: Option<String> = transaction
        .query_row(
            "SELECT org_id FROM channels WHERE channel_id = ?1",
            params![&input.channel_id],
            |row| row.get(0),
        )
        .optional()
        .map_err(|_| AuthError::Internal)?;
    if org.as_deref() != Some(context.org.org_id.as_str()) {
        return Err(AuthError::NotFound);
    }
    require_active_member(&transaction, context)?;
    require_human_member(&transaction, context)?;
    let channel = resolve_channel_any(&transaction, &context.org.org_id, &input.channel_id)?
        .ok_or(AuthError::NotFound)?;
    require_channel_admin(&transaction, context, &channel.channel_id)?;
    let phase = load_phase(&transaction, &channel.channel_id, channel.state)?;
    if phase.phase != "archived" {
        return Err(AuthError::LifecycleConflict { phase: phase.phase });
    }
    let ticket: Option<(String, i64, i64, String, Option<String>)> = transaction
        .query_row(
            "SELECT actor_account_id, generation, preview_revision, expires_at, consumed_at
             FROM lifecycle_tickets WHERE ticket_id = ?1 AND channel_id = ?2 AND action = 'purge'",
            params![input.ticket_id, &channel.channel_id],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                ))
            },
        )
        .optional()
        .map_err(|_| AuthError::Internal)?;
    let Some((actor, ticket_generation, ticket_revision, expires_at, consumed_at)) = ticket else {
        return Err(AuthError::StalePreview { reason: "consumed" });
    };
    if consumed_at.is_some() {
        return Err(AuthError::StalePreview { reason: "consumed" });
    }
    if expires_at.as_str() <= now_text.as_str() {
        return Err(AuthError::StalePreview { reason: "expired" });
    }
    if ticket_generation != channel.generation || ticket_revision != phase.preview_revision {
        return Err(AuthError::StalePreview {
            reason: "revision_changed",
        });
    }
    if actor == context.account_id {
        return Err(AuthError::Forbidden);
    }
    if !is_active_human_admin(
        &transaction,
        &context.org.org_id,
        &channel.channel_id,
        &context.account_id,
    )? {
        return Err(AuthError::Forbidden);
    }
    let already: bool = transaction
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM purge_approvals
             WHERE channel_id = ?1 AND ticket_id = ?2 AND approver_account_id = ?3)",
            params![&channel.channel_id, &input.ticket_id, &context.account_id],
            |row| row.get(0),
        )
        .map_err(|_| AuthError::Internal)?;
    if !already {
        approvals::require(
            &transaction,
            context,
            &channel.channel_id,
            "purge_approve",
            Some(&input.ticket_id),
            &digest(&[&channel.channel_id, &input.ticket_id]),
            json!({ "channel": channel.name }),
            now,
        )?;
    }
    let inserted = transaction
        .execute(
            "INSERT OR IGNORE INTO purge_approvals
             (channel_id, ticket_id, approver_account_id, approved_at)
             VALUES (?1, ?2, ?3, ?4)",
            params![
                &channel.channel_id,
                &input.ticket_id,
                &context.account_id,
                now_text
            ],
        )
        .map_err(|_| AuthError::Internal)?;
    let replayed = inserted == 0;
    if !replayed {
        write_audit(
            &transaction,
            context,
            &channel.channel_id,
            "purge_approve",
            Some(&input.ticket_id),
            phase.preview_revision,
            channel.generation,
            &json!({
                "approver_account_id": context.account_id,
                "ticket_id": input.ticket_id,
            }),
            &now_text,
        )?;
    }
    transaction.commit().map_err(|_| AuthError::Internal)?;
    Ok(PurgeApproveOutcome {
        approved: true,
        channel_id: channel.channel_id,
        ticket_id: input.ticket_id.clone(),
        approver_account_id: context.account_id.clone(),
        replayed,
    })
}

/// Request a purge. The phase CAS is shared with restore, so exactly one wins.
pub fn request(
    connection: &mut Connection,
    context: &AuthContext,
    input: &LifecycleInput,
    now: SystemTime,
    settings: &LifecycleConfig,
    hints: Option<&StreamHub>,
) -> Result<PurgeRequestOutcome, AuthError> {
    validate_lifecycle(input)?;
    let now_text = rfc3339_utc(now);
    let expected_digest = lifecycle_digest(input);
    let transaction = connection
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|_| AuthError::Internal)?;
    let org: Option<String> = transaction
        .query_row(
            "SELECT org_id FROM channels WHERE channel_id = ?1",
            params![&input.channel_id],
            |row| row.get(0),
        )
        .optional()
        .map_err(|_| AuthError::Internal)?;
    if org.as_deref() != Some(context.org.org_id.as_str()) {
        return Err(AuthError::NotFound);
    }
    if let Some(result_json) = stored_receipt(
        &transaction,
        &input.channel_id,
        &context.account_id,
        &input.operation_id,
        &expected_digest,
        &["purge"],
    )? {
        let mut outcome: PurgeRequestOutcome =
            serde_json::from_str(&result_json).map_err(|_| AuthError::Internal)?;
        outcome.replayed = true;
        transaction.commit().map_err(|_| AuthError::Internal)?;
        return Ok(outcome);
    }
    require_active_member(&transaction, context)?;
    require_human_member(&transaction, context)?;
    let channel = resolve_channel_any(&transaction, &context.org.org_id, &input.channel_id)?
        .ok_or(AuthError::NotFound)?;
    require_channel_admin(&transaction, context, &channel.channel_id)?;
    let phase = load_phase(&transaction, &channel.channel_id, channel.state)?;
    if phase.phase != "archived" {
        return Err(AuthError::LifecycleConflict { phase: phase.phase });
    }
    load_ticket(
        &transaction,
        context,
        input,
        crate::server::lifecycle::LifecycleAction::Purge,
        channel.generation,
        phase.preview_revision,
        &now_text,
    )?;
    let phrase = format!("PURGE {} {}", channel.name, &channel.channel_id[..8]);
    if input.confirm != phrase {
        return Err(AuthError::ConfirmationRequired);
    }
    if settings.legal_hold {
        return Err(AuthError::PurgeBlocked {
            reason: "legal_hold",
            earliest_purge_at: None,
        });
    }
    if let Some(earliest) = earliest_purge_at(&phase, settings)
        && now_text.as_str() < earliest.as_str()
    {
        return Err(AuthError::PurgeBlocked {
            reason: "retention",
            earliest_purge_at: Some(earliest),
        });
    }
    let second_approver = if settings.second_approver {
        let approver: Option<String> = transaction
            .query_row(
                "SELECT approver_account_id FROM purge_approvals
                 WHERE channel_id = ?1 AND ticket_id = ?2 AND approver_account_id <> ?3
                 ORDER BY approved_at LIMIT 1",
                params![&channel.channel_id, &input.ticket_id, &context.account_id],
                |row| row.get(0),
            )
            .optional()
            .map_err(|_| AuthError::Internal)?;
        let Some(approver) = approver else {
            return Err(AuthError::PurgeBlocked {
                reason: "second_approver",
                earliest_purge_at: None,
            });
        };
        if !is_active_human_admin(
            &transaction,
            &context.org.org_id,
            &channel.channel_id,
            &approver,
        )? {
            return Err(AuthError::PurgeBlocked {
                reason: "second_approver",
                earliest_purge_at: None,
            });
        }
        Some(approver)
    } else {
        None
    };
    approvals::require(
        &transaction,
        context,
        &channel.channel_id,
        "purge",
        Some(&input.ticket_id),
        &expected_digest,
        json!({ "channel": channel.name }),
        now,
    )?;
    consume_ticket(&transaction, input, &now_text)?;
    let updated = transaction
        .execute(
            "UPDATE channel_lifecycle
             SET phase = 'purging', purge_started_at = ?1, updated_at = ?1,
                 updated_by_account_id = ?2
             WHERE channel_id = ?3 AND phase = 'archived'",
            params![now_text, context.account_id, &channel.channel_id],
        )
        .map_err(|_| AuthError::Internal)?;
    if updated != 1 {
        return Err(AuthError::LifecycleConflict {
            phase: "purging".to_owned(),
        });
    }
    // Quiesce any active or resumable trim jobs immediately when the channel
    // enters `purging` so the trim worker cannot append `history_retired` into
    // `events` after purge starts deleting tables (3SM50-001).
    transaction
        .execute(
            "UPDATE trim_jobs
             SET phase = 'cancelled', outcome = 'cancelled', error_class = NULL,
                 completed_at = COALESCE(completed_at, ?2), updated_at = ?2
             WHERE channel_id = ?1 AND phase NOT IN ('completed', 'cancelled')",
            params![&channel.channel_id, &now_text],
        )
        .map_err(|_| AuthError::Internal)?;
    let generation = channel.generation + 1;
    transaction
        .execute(
            "UPDATE channels SET generation = ?2 WHERE channel_id = ?1",
            params![&channel.channel_id, generation],
        )
        .map_err(|_| AuthError::Internal)?;
    let job_id = Uuid::new_v4().to_string();
    transaction
        .execute(
            "INSERT INTO purge_jobs
             (job_id, channel_id, org_id, actor_account_id, generation, phase,
              checkpoint_json, second_approver_account_id, created_at, updated_at,
              completed_at, outcome, error_class, report_json)
             VALUES (?1, ?2, ?3, ?4, ?5, 'requested', ?6, ?7, ?8, ?8, NULL, NULL, NULL, '{}')",
            params![
                job_id,
                &channel.channel_id,
                &context.org.org_id,
                &context.account_id,
                generation,
                json!({
                    "phase": "requested",
                    "archived_at": phase.archived_at,
                    "purge_requested_at": now_text,
                })
                .to_string(),
                second_approver,
                now_text
            ],
        )
        .map_err(|_| AuthError::Internal)?;
    write_audit(
        &transaction,
        context,
        &channel.channel_id,
        "purge_request",
        Some(&input.ticket_id),
        phase.preview_revision,
        generation,
        &json!({
            "job_id": job_id,
            "generation": generation,
            "archived_at": phase.archived_at,
        }),
        &now_text,
    )?;
    let outcome = PurgeRequestOutcome {
        state: "purging".to_owned(),
        job_id: job_id.clone(),
        generation,
        phase: "requested".to_owned(),
        replayed: false,
    };
    write_receipt(
        &transaction,
        &channel.channel_id,
        &context.account_id,
        None,
        &input.operation_id,
        &expected_digest,
        "purge",
        &json!({
            "state": "purging",
            "job_id": job_id,
            "generation": generation,
            "phase": "requested",
            "replayed": false,
        }),
        &now_text,
    )?;
    transaction.commit().map_err(|_| AuthError::Internal)?;
    if let Some(hints) = hints {
        hints.publish_hint(&context.org.org_id, &channel.channel_id, 0, generation);
    }
    Ok(outcome)
}

/// One bounded control-plane read for a channel or organisation administrator
/// in the job's organisation. Another organisation gets the uniform 404.
pub fn job_status(
    connection: &Connection,
    context: &AuthContext,
    job_id: &str,
) -> Result<Value, AuthError> {
    if !is_uuid(job_id) {
        return Err(AuthError::NotFound);
    }
    let row: Option<JobStatusValues> = connection
        .query_row(
            "SELECT job_id, channel_id, org_id, actor_account_id, generation, phase,
                    checkpoint_json, second_approver_account_id, completed_at, outcome,
                    created_at, updated_at, error_class, report_json
             FROM purge_jobs WHERE job_id = ?1",
            params![job_id],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                    row.get(6)?,
                    row.get(7)?,
                    row.get(8)?,
                    row.get(9)?,
                    row.get(10)?,
                    row.get(11)?,
                    row.get(12)?,
                    row.get(13)?,
                ))
            },
        )
        .optional()
        .map_err(|_| AuthError::Internal)?;
    let Some((
        job_id,
        channel_id,
        org_id,
        actor_account_id,
        generation,
        phase,
        checkpoint_json,
        second_approver,
        completed_at,
        outcome,
        created_at,
        updated_at,
        error_class,
        report_json,
    )) = row
    else {
        return Err(AuthError::NotFound);
    };
    if org_id != context.org.org_id {
        return Err(AuthError::NotFound);
    }
    // The recorded requester and any recorded second approver keep this
    // content-free read while they remain active organisation members, even
    // after `revoking` revoked every channel membership. Everyone else keeps
    // the uniform 404.
    let recorded_operator = (context.account_id == actor_account_id
        || second_approver.as_deref() == Some(context.account_id.as_str()))
        && active_org_member(connection, &org_id, &context.account_id)?;
    let channel_exists: bool = connection
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM channels WHERE channel_id = ?1)",
            params![&channel_id],
            |row| row.get(0),
        )
        .map_err(|_| AuthError::Internal)?;
    let allowed = if channel_exists {
        if crate::server::membership::is_org_admin(connection, context)? || recorded_operator {
            true
        } else {
            let channel = resolve_channel_any(connection, &context.org.org_id, &channel_id)?
                .ok_or(AuthError::NotFound)?;
            let membership =
                channel_membership(connection, &channel.channel_id, &context.account_id)?;
            matches!(
                membership,
                Some(ref membership)
                    if membership.state == "active" && membership.role == ChannelRole::Admin
            )
        }
    } else {
        crate::server::membership::is_org_admin(connection, context)? || recorded_operator
    };
    if !allowed {
        return Err(AuthError::NotFound);
    }
    let counts: Value = inventory_counts(connection, &job_id)?;
    Ok(json!({
        "job_id": job_id,
        "kind": "purge",
        "channel_id": channel_id,
        "generation": generation,
        "phase": phase,
        "checkpoint": checkpoint(&checkpoint_json),
        "counts": counts,
        "second_approver_account_id": second_approver,
        "report": checkpoint(report_json.as_deref().unwrap_or("{}")),
        "created_at": created_at,
        "updated_at": updated_at,
        "completed_at": completed_at,
        "outcome": outcome,
        "error_class": error_class,
    }))
}

fn inventory_counts(connection: &Connection, job_id: &str) -> Result<Value, AuthError> {
    let mut statement = connection
        .prepare(
            "SELECT item_kind, COUNT(*), COALESCE(SUM(size_bytes), 0)
             FROM purge_inventory WHERE job_id = ?1 GROUP BY item_kind ORDER BY item_kind",
        )
        .map_err(|_| AuthError::Internal)?;
    let rows = statement
        .query_map(params![job_id], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, i64>(2)?,
            ))
        })
        .map_err(|_| AuthError::Internal)?;
    let mut object = serde_json::Map::new();
    for row in rows {
        let (kind, count, bytes) = row.map_err(|_| AuthError::Internal)?;
        object.insert(kind, json!({"count": count, "bytes": bytes}));
    }
    Ok(Value::Object(object))
}

/// FK-safe deletion order. Every table carries `channel_id`. `revoke_all`
/// nulls the three nullable cross-references of the F-035 override cycle before
/// this order runs, so `override_audit`, `transition_previews` and
/// `transfer_proposals` no longer reference one another.
/// The proof that single messages were deleted. A purge keeps it until the
/// channel's tombstone takes over, so a deletion export always has one of them.
const RETIREMENTS: &str = "message_retirements";

const DELETE_TABLES: &[&str] = &[
    "notice_receipts",
    "message_receipts",
    "claim_effects",
    "claims",
    "claim_fencing_counters",
    "work_assignments",
    "message_attachments",
    "messages",
    "uploads",
    "blobs",
    // F-046 content-free trim records are removed before `events` so no active
    // or resumable trim job can append `history_retired` after `events` has
    // been cleared (3SM50-001). `trim_items` is scoped through its job.
    "trim_items",
    "trim_jobs",
    "events",
    "override_audit",
    "proposal_items",
    "proposal_approvals",
    "transition_previews",
    "transfer_proposals",
    "named_duties",
    "coordinator_leases",
    "channel_coordinators",
    "invitations",
    "lifecycle_tickets",
    "channel_memberships",
    "agent_sessions",
    "channel_agent_names",
    "mutation_receipts",
    "channel_agents",
    RETIREMENTS,
    // A question to an administrator quotes the channel's name.
    "approvals",
    "shared_task_receipts",
    "shared_task_events",
    "shared_tasks",
    // Peel review dependants in bounded batches before their parents.
    "review_receipts",
    "review_findings",
    "review_events",
    "review_passes",
    "review_threads",
    // `channel_lifecycle` cascades from `channels` (011_lifecycle.sql:29), so
    // deleting `channels` first keeps `phase = 'purging'` intact for delete
    // triggers across any retry until `channels` itself deletes cleanly, while
    // keeping `channel_lifecycle` in `count_live_rows` and legacy checkpoints
    // (3SM50-001).
    "channels",
    "channel_lifecycle",
];

fn revoke_all(
    transaction: &Transaction<'_>,
    channel_id: &str,
    now_text: &str,
) -> Result<Value, AuthError> {
    let update = |sql: &str, with_time: bool| -> Result<usize, AuthError> {
        if with_time {
            transaction
                .execute(sql, params![channel_id, now_text])
                .map_err(|_| AuthError::Internal)
        } else {
            transaction
                .execute(sql, params![channel_id])
                .map_err(|_| AuthError::Internal)
        }
    };
    let memberships = update(
        "UPDATE channel_memberships SET state = 'revoked'
         WHERE channel_id = ?1 AND state = 'active'",
        false,
    )?;
    let sessions = update(
        "UPDATE agent_sessions SET ended_at = ?2
         WHERE channel_id = ?1 AND ended_at IS NULL AND revoked_at IS NULL",
        true,
    )?;
    let agents = update(
        "UPDATE channel_agents SET state = 'retired'
         WHERE channel_id = ?1 AND state = 'active'",
        false,
    )?;
    let names = update(
        "UPDATE channel_agent_names SET retired_at = ?2
         WHERE channel_id = ?1 AND retired_at IS NULL",
        true,
    )?;
    let claims = update(
        "UPDATE claims SET state = 'revoked', released_at = ?2
         WHERE channel_id = ?1 AND state = 'active'",
        true,
    )?;
    // Nobody may be asked about this channel any more.
    update("DELETE FROM approvals WHERE channel_id = ?1", false)?;
    let previews = update(
        "UPDATE transition_previews SET consumed_at = ?2
         WHERE channel_id = ?1 AND consumed_at IS NULL",
        true,
    )?;
    // F-035 creates a three-table FK cycle for an applied override:
    // `transfer_proposals.override_id -> override_audit`,
    // `override_audit.proposal_id -> transfer_proposals` and
    // `transition_previews.proposal_id -> transfer_proposals`. Nulling the
    // three nullable cross-references before the delete loop breaks the cycle
    // so every table can be deleted in FK-safe batches. Schema 010 and 012 add
    // no update trigger on these tables (only events, messages, blobs and
    // attachments are immutable), so the UPDATE is permitted while the
    // channel is `purging` and in the F-042 reconcile path.
    let override_links = update(
        "UPDATE transfer_proposals SET override_id = NULL
         WHERE channel_id = ?1 AND override_id IS NOT NULL",
        false,
    )?;
    let audit_links = update(
        "UPDATE override_audit SET proposal_id = NULL
         WHERE channel_id = ?1 AND proposal_id IS NOT NULL",
        false,
    )?;
    let preview_links = update(
        "UPDATE transition_previews SET proposal_id = NULL
         WHERE channel_id = ?1 AND proposal_id IS NOT NULL",
        false,
    )?;
    let proposals = update(
        "UPDATE transfer_proposals SET state = 'cancelled', resolved_at = ?2
         WHERE channel_id = ?1 AND state IN ('pending', 'approved')",
        true,
    )?;
    let duties = update(
        "UPDATE named_duties SET state = 'retired', updated_at = ?2
         WHERE channel_id = ?1 AND state = 'active'",
        true,
    )?;
    let leases = update(
        "UPDATE coordinator_leases SET state = 'ended'
         WHERE channel_id = ?1 AND state = 'active'",
        false,
    )?;
    let coordinator = update(
        "UPDATE channel_coordinators SET holder_agent_id = NULL, updated_at = ?2
         WHERE channel_id = ?1",
        true,
    )?;
    let invitations = update(
        "UPDATE invitations SET state = 'revoked'
         WHERE channel_id = ?1 AND state = 'pending'",
        false,
    )?;
    let uploads = update(
        "UPDATE uploads SET state = 'cancelled', blob_id = NULL
         WHERE channel_id = ?1 AND state IN ('reserved', 'uploading')",
        false,
    )?;
    let tickets = update(
        "UPDATE lifecycle_tickets SET consumed_at = ?2
         WHERE channel_id = ?1 AND consumed_at IS NULL",
        true,
    )?;
    let trim_jobs = update(
        "UPDATE trim_jobs
         SET phase = 'cancelled', outcome = 'cancelled', error_class = NULL,
             completed_at = COALESCE(completed_at, ?2), updated_at = ?2
         WHERE channel_id = ?1 AND phase NOT IN ('completed', 'cancelled')",
        true,
    )?;
    Ok(json!({
        "memberships": memberships,
        "sessions": sessions,
        "agents": agents,
        "names": names,
        "claims": claims,
        "previews": previews,
        "override_links": override_links,
        "audit_links": audit_links,
        "preview_links": preview_links,
        "proposals": proposals,
        "duties": duties,
        "leases": leases,
        "coordinator": coordinator,
        "invitations": invitations,
        "uploads": uploads,
        "tickets": tickets,
        "trim_jobs": trim_jobs,
    }))
}

#[derive(Clone, Copy)]
enum InventoryPage {
    /// Only for tables with a single-column `(channel_id)` index whose B-tree
    /// keys are ordered by `(channel_id, rowid)` (ARCH43-001 / 3SM43-001).
    Rowid {
        kind: &'static str,
        table: &'static str,
        item_expr: &'static str,
        size_expr: &'static str,
    },
    IntKey {
        kind: &'static str,
        table: &'static str,
        key_col: &'static str,
        item_expr: &'static str,
    },
    TextKey {
        kind: &'static str,
        table: &'static str,
        key_col: &'static str,
        size_expr: &'static str,
    },
    /// Keyset cursor on a `(channel_id, col)` index (implicitly ordered by
    /// `(channel_id, col, rowid)` in SQLite).
    TextRowid {
        kind: &'static str,
        table: &'static str,
        col: &'static str,
        item_expr: &'static str,
        size_expr: &'static str,
    },
    /// Keyset cursor on a `(channel_id, col_a, col_b)` index (implicitly
    /// ordered by `(channel_id, col_a, col_b, rowid)` in SQLite).
    PairTextRowid {
        kind: &'static str,
        table: &'static str,
        col_a: &'static str,
        col_b: &'static str,
        item_expr: &'static str,
    },
    PairTextInt {
        kind: &'static str,
        table: &'static str,
        col_a: &'static str,
        col_b: &'static str,
        size_expr: &'static str,
    },
    PairTextText {
        kind: &'static str,
        table: &'static str,
        col_a: &'static str,
        col_b: &'static str,
    },
}

const INVENTORY_TABLES: &[InventoryPage] = &[
    InventoryPage::TextKey {
        kind: "channel",
        table: "channels",
        key_col: "channel_id",
        size_expr: "0",
    },
    InventoryPage::Rowid {
        kind: "agent",
        table: "channel_agents",
        item_expr: "agent_id",
        size_expr: "0",
    },
    InventoryPage::TextKey {
        kind: "membership",
        table: "channel_memberships",
        key_col: "agent_id",
        size_expr: "0",
    },
    InventoryPage::TextRowid {
        kind: "invitation",
        table: "invitations",
        col: "state",
        item_expr: "invite_id",
        size_expr: "0",
    },
    InventoryPage::IntKey {
        kind: "event",
        table: "events",
        key_col: "seq",
        item_expr: "event_id",
    },
    InventoryPage::TextKey {
        kind: "message",
        table: "messages",
        key_col: "message_id",
        size_expr: "0",
    },
    InventoryPage::TextKey {
        kind: "receipt",
        table: "message_receipts",
        key_col: "message_id",
        size_expr: "0",
    },
    InventoryPage::PairTextInt {
        kind: "attachment",
        table: "message_attachments",
        col_a: "message_id",
        col_b: "attachment_index",
        size_expr: "size_bytes",
    },
    InventoryPage::TextKey {
        kind: "blob",
        table: "blobs",
        key_col: "blob_id",
        size_expr: "size_bytes",
    },
    InventoryPage::TextRowid {
        kind: "upload",
        table: "uploads",
        col: "state",
        item_expr: "upload_id",
        size_expr: "size_bytes",
    },
    InventoryPage::TextKey {
        kind: "lease",
        table: "coordinator_leases",
        key_col: "lease_id",
        size_expr: "0",
    },
    InventoryPage::PairTextText {
        kind: "notice",
        table: "notice_receipts",
        col_a: "event_id",
        col_b: "recipient_agent_id",
    },
    InventoryPage::TextKey {
        kind: "coordinator",
        table: "channel_coordinators",
        key_col: "channel_id",
        size_expr: "0",
    },
    InventoryPage::TextKey {
        kind: "duty",
        table: "named_duties",
        key_col: "duty_id",
        size_expr: "0",
    },
    InventoryPage::TextKey {
        kind: "proposal",
        table: "transfer_proposals",
        key_col: "proposal_id",
        size_expr: "0",
    },
    InventoryPage::TextKey {
        kind: "preview",
        table: "transition_previews",
        key_col: "preview_id",
        size_expr: "0",
    },
    InventoryPage::TextKey {
        kind: "override",
        table: "override_audit",
        key_col: "override_id",
        size_expr: "0",
    },
    InventoryPage::PairTextRowid {
        kind: "ticket",
        table: "lifecycle_tickets",
        col_a: "actor_account_id",
        col_b: "created_at",
        item_expr: "ticket_id",
    },
    InventoryPage::TextKey {
        kind: "review_thread",
        table: "review_threads",
        key_col: "review_id",
        size_expr: "0",
    },
    InventoryPage::PairTextInt {
        kind: "review_pass",
        table: "review_passes",
        col_a: "review_id",
        col_b: "pass",
        size_expr: "0",
    },
    InventoryPage::PairTextText {
        kind: "review_finding",
        table: "review_findings",
        col_a: "review_id",
        col_b: "finding_id",
    },
    InventoryPage::IntKey {
        kind: "review_event",
        table: "review_events",
        key_col: "event_order",
        item_expr: "CAST(event_order AS TEXT)",
    },
    InventoryPage::TextKey {
        kind: "review_receipt",
        table: "review_receipts",
        key_col: "operation_id",
        size_expr: "0",
    },
];

fn inventory_page_sql(page: InventoryPage) -> String {
    match page {
        InventoryPage::Rowid {
            table,
            item_expr,
            size_expr,
            ..
        } => format!(
            "SELECT rowid, {item_expr} AS item_id, {size_expr} AS size_bytes
             FROM {table}
             WHERE channel_id = ?1 AND rowid > ?2
             ORDER BY rowid
             LIMIT ?3"
        ),
        InventoryPage::IntKey {
            table,
            key_col,
            item_expr,
            ..
        } => format!(
            "SELECT {key_col}, {item_expr} AS item_id
             FROM {table}
             WHERE channel_id = ?1 AND {key_col} > ?2
             ORDER BY {key_col}
             LIMIT ?3"
        ),
        InventoryPage::TextKey {
            table,
            key_col,
            size_expr,
            ..
        } => format!(
            "SELECT {key_col}, {size_expr} AS size_bytes
             FROM {table}
             WHERE channel_id = ?1 AND {key_col} > ?2
             ORDER BY {key_col}
             LIMIT ?3"
        ),
        InventoryPage::TextRowid {
            table,
            col,
            item_expr,
            size_expr,
            ..
        } => format!(
            "SELECT {col}, rowid, {item_expr} AS item_id, {size_expr} AS size_bytes
             FROM {table}
             WHERE channel_id = ?1 AND ({col}, rowid) > (?2, ?3)
             ORDER BY {col}, rowid
             LIMIT ?4"
        ),
        InventoryPage::PairTextRowid {
            table,
            col_a,
            col_b,
            item_expr,
            ..
        } => format!(
            "SELECT {col_a}, {col_b}, rowid, {item_expr} AS item_id
             FROM {table}
             WHERE channel_id = ?1 AND ({col_a}, {col_b}, rowid) > (?2, ?3, ?4)
             ORDER BY {col_a}, {col_b}, rowid
             LIMIT ?5"
        ),
        InventoryPage::PairTextInt {
            table,
            col_a,
            col_b,
            size_expr,
            ..
        } => format!(
            "SELECT {col_a}, {col_b}, {size_expr} AS size_bytes
             FROM {table}
             WHERE channel_id = ?1 AND ({col_a}, {col_b}) > (?2, ?3)
             ORDER BY {col_a}, {col_b}
             LIMIT ?4"
        ),
        InventoryPage::PairTextText {
            table,
            col_a,
            col_b,
            ..
        } => format!(
            "SELECT {col_a}, {col_b}
             FROM {table}
             WHERE channel_id = ?1 AND ({col_a}, {col_b}) > (?2, ?3)
             ORDER BY {col_a}, {col_b}
             LIMIT ?4"
        ),
    }
}

/// Populate `purge_inventory` in bounded `DELETE_BATCH` steps per writer
/// transaction so purging a large channel never stalls the single writer
/// (ARCH42-002 / ARCH43-001 / 3SM43-001). Returns `true` once every table is
/// inventoried.
fn insert_inventory_batch(
    transaction: &Transaction<'_>,
    job: &JobRow,
    now_text: &str,
) -> Result<bool, AuthError> {
    let cp = checkpoint(&job.checkpoint_json);
    let mut table_index = cp
        .get("inventory_table")
        .and_then(Value::as_u64)
        .unwrap_or(0) as usize;
    let mut cursor_int = cp.get("inventory_int").and_then(Value::as_i64).unwrap_or(0);
    let mut cursor_text = cp
        .get("inventory_text")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let mut cursor_text2 = cp
        .get("inventory_text2")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let mut budget = DELETE_BATCH;

    let mut insert = transaction
        .prepare_cached(
            "INSERT OR IGNORE INTO purge_inventory
             (job_id, channel_id, item_kind, item_id, size_bytes, recorded_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        )
        .map_err(|_| AuthError::Internal)?;

    while table_index < INVENTORY_TABLES.len() && budget > 0 {
        let page = INVENTORY_TABLES[table_index];
        let sql = inventory_page_sql(page);
        let fetched = match page {
            InventoryPage::Rowid { kind, .. } => {
                let mut stmt = transaction.prepare(&sql).map_err(|_| AuthError::Internal)?;
                let rows: Vec<(i64, String, i64)> = stmt
                    .query_map(params![&job.channel_id, cursor_int, budget as i64], |row| {
                        Ok((row.get(0)?, row.get(1)?, row.get(2)?))
                    })
                    .map_err(|_| AuthError::Internal)?
                    .collect::<Result<Vec<_>, _>>()
                    .map_err(|_| AuthError::Internal)?;
                let count = rows.len();
                for (rowid, item_id, size_bytes) in rows {
                    insert
                        .execute(params![
                            &job.job_id,
                            &job.channel_id,
                            kind,
                            item_id,
                            size_bytes,
                            now_text,
                        ])
                        .map_err(|_| AuthError::Internal)?;
                    cursor_int = rowid;
                }
                count
            }
            InventoryPage::IntKey { kind, .. } => {
                let mut stmt = transaction.prepare(&sql).map_err(|_| AuthError::Internal)?;
                let rows: Vec<(i64, String)> = stmt
                    .query_map(params![&job.channel_id, cursor_int, budget as i64], |row| {
                        Ok((row.get(0)?, row.get(1)?))
                    })
                    .map_err(|_| AuthError::Internal)?
                    .collect::<Result<Vec<_>, _>>()
                    .map_err(|_| AuthError::Internal)?;
                let count = rows.len();
                for (key, item_id) in rows {
                    insert
                        .execute(params![
                            &job.job_id,
                            &job.channel_id,
                            kind,
                            item_id,
                            0i64,
                            now_text,
                        ])
                        .map_err(|_| AuthError::Internal)?;
                    cursor_int = key;
                }
                count
            }
            InventoryPage::TextKey { kind, .. } => {
                let mut stmt = transaction.prepare(&sql).map_err(|_| AuthError::Internal)?;
                let rows: Vec<(String, i64)> = stmt
                    .query_map(
                        params![&job.channel_id, &cursor_text, budget as i64],
                        |row| Ok((row.get(0)?, row.get(1)?)),
                    )
                    .map_err(|_| AuthError::Internal)?
                    .collect::<Result<Vec<_>, _>>()
                    .map_err(|_| AuthError::Internal)?;
                let count = rows.len();
                for (item_id, size_bytes) in rows {
                    insert
                        .execute(params![
                            &job.job_id,
                            &job.channel_id,
                            kind,
                            &item_id,
                            size_bytes,
                            now_text,
                        ])
                        .map_err(|_| AuthError::Internal)?;
                    cursor_text = item_id;
                }
                count
            }
            InventoryPage::TextRowid { kind, .. } => {
                let mut stmt = transaction.prepare(&sql).map_err(|_| AuthError::Internal)?;
                let rows: Vec<(String, i64, String, i64)> = stmt
                    .query_map(
                        params![&job.channel_id, &cursor_text, cursor_int, budget as i64],
                        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
                    )
                    .map_err(|_| AuthError::Internal)?
                    .collect::<Result<Vec<_>, _>>()
                    .map_err(|_| AuthError::Internal)?;
                let count = rows.len();
                for (col_val, rowid, item_id, size_bytes) in rows {
                    insert
                        .execute(params![
                            &job.job_id,
                            &job.channel_id,
                            kind,
                            item_id,
                            size_bytes,
                            now_text,
                        ])
                        .map_err(|_| AuthError::Internal)?;
                    cursor_text = col_val;
                    cursor_int = rowid;
                }
                count
            }
            InventoryPage::PairTextRowid { kind, .. } => {
                let mut stmt = transaction.prepare(&sql).map_err(|_| AuthError::Internal)?;
                let rows: Vec<(String, String, i64, String)> = stmt
                    .query_map(
                        params![
                            &job.channel_id,
                            &cursor_text,
                            &cursor_text2,
                            cursor_int,
                            budget as i64
                        ],
                        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
                    )
                    .map_err(|_| AuthError::Internal)?
                    .collect::<Result<Vec<_>, _>>()
                    .map_err(|_| AuthError::Internal)?;
                let count = rows.len();
                for (a, b, rowid, item_id) in rows {
                    insert
                        .execute(params![
                            &job.job_id,
                            &job.channel_id,
                            kind,
                            item_id,
                            0i64,
                            now_text,
                        ])
                        .map_err(|_| AuthError::Internal)?;
                    cursor_text = a;
                    cursor_text2 = b;
                    cursor_int = rowid;
                }
                count
            }
            InventoryPage::PairTextInt { kind, .. } => {
                let mut stmt = transaction.prepare(&sql).map_err(|_| AuthError::Internal)?;
                let rows: Vec<(String, i64, i64)> = stmt
                    .query_map(
                        params![&job.channel_id, &cursor_text, cursor_int, budget as i64],
                        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                    )
                    .map_err(|_| AuthError::Internal)?
                    .collect::<Result<Vec<_>, _>>()
                    .map_err(|_| AuthError::Internal)?;
                let count = rows.len();
                for (a, b, size_bytes) in rows {
                    let item_id = format!("{a}:{b}");
                    insert
                        .execute(params![
                            &job.job_id,
                            &job.channel_id,
                            kind,
                            item_id,
                            size_bytes,
                            now_text,
                        ])
                        .map_err(|_| AuthError::Internal)?;
                    cursor_text = a;
                    cursor_int = b;
                }
                count
            }
            InventoryPage::PairTextText { kind, .. } => {
                let mut stmt = transaction.prepare(&sql).map_err(|_| AuthError::Internal)?;
                let rows: Vec<(String, String)> = stmt
                    .query_map(
                        params![&job.channel_id, &cursor_text, &cursor_text2, budget as i64],
                        |row| Ok((row.get(0)?, row.get(1)?)),
                    )
                    .map_err(|_| AuthError::Internal)?
                    .collect::<Result<Vec<_>, _>>()
                    .map_err(|_| AuthError::Internal)?;
                let count = rows.len();
                for (a, b) in rows {
                    let item_id = format!("{a}:{b}");
                    insert
                        .execute(params![
                            &job.job_id,
                            &job.channel_id,
                            kind,
                            item_id,
                            0i64,
                            now_text,
                        ])
                        .map_err(|_| AuthError::Internal)?;
                    cursor_text = a;
                    cursor_text2 = b;
                }
                count
            }
        };
        if fetched < budget {
            budget -= fetched;
            table_index += 1;
            cursor_int = 0;
            cursor_text.clear();
            cursor_text2.clear();
        } else {
            budget = 0;
        }
    }

    if table_index < INVENTORY_TABLES.len() {
        update_job(
            transaction,
            &job.job_id,
            "inventory",
            &json!({
                "phase": "inventory",
                "inventory_table": table_index,
                "inventory_int": cursor_int,
                "inventory_text": cursor_text,
                "inventory_text2": cursor_text2,
            }),
            now_text,
        )?;
        Ok(false)
    } else {
        Ok(true)
    }
}

const DELETE_MESSAGES_THREAD_BATCH_SQL: &str = "DELETE FROM messages WHERE rowid IN
     (SELECT rowid FROM messages
      WHERE channel_id = ?1 AND thread_id = ?2
      ORDER BY rowid DESC LIMIT ?3)";

fn delete_batch(
    transaction: &Transaction<'_>,
    table: &str,
    channel_id: &str,
) -> Result<usize, AuthError> {
    // `messages` reference their parent message strictly within the same
    // `(channel_id, thread_id)` (006_messages.sql). Peeling one thread at a
    // time via `messages_by_thread(channel_id, thread_id)` (implicitly ordered
    // by `(channel_id, thread_id, rowid)`) deletes leaves before parents in
    // O(log N + k) with zero TEMP B-TREE sort (ARCH43-002 / 3SM43-002).
    if table == "messages" {
        let mut total = 0usize;
        while total < DELETE_BATCH {
            let Some(thread_id): Option<String> = transaction
                .query_row(
                    "SELECT thread_id FROM messages WHERE channel_id = ?1 LIMIT 1",
                    params![channel_id],
                    |row| row.get(0),
                )
                .optional()
                .map_err(|_| AuthError::Internal)?
            else {
                break;
            };
            let left = (DELETE_BATCH - total) as i64;
            let deleted = transaction
                .execute(
                    DELETE_MESSAGES_THREAD_BATCH_SQL,
                    params![channel_id, thread_id, left],
                )
                .map_err(|_| AuthError::Internal)?;
            if deleted == 0 {
                break;
            }
            total += deleted;
        }
        return Ok(total);
    }
    let sql = if table == "trim_items" {
        // `trim_items` carries no channel ID; its job does.
        format!(
            "DELETE FROM trim_items WHERE rowid IN
             (SELECT i.rowid FROM trim_items i
              JOIN trim_jobs j ON j.job_id = i.job_id
              WHERE j.channel_id = ?1 LIMIT {DELETE_BATCH})"
        )
    } else {
        format!(
            "DELETE FROM {table} WHERE rowid IN
             (SELECT rowid FROM {table} WHERE channel_id = ?1 LIMIT {DELETE_BATCH})"
        )
    };
    transaction
        .execute(&sql, params![channel_id])
        .map_err(|_| AuthError::Internal)
}

fn has_remaining(
    transaction: &Transaction<'_>,
    table: &str,
    channel_id: &str,
) -> Result<bool, AuthError> {
    let sql = if table == "trim_items" {
        "SELECT EXISTS(
             SELECT 1 FROM trim_items i
             JOIN trim_jobs j ON j.job_id = i.job_id
             WHERE j.channel_id = ?1
         )"
        .to_owned()
    } else {
        format!("SELECT EXISTS(SELECT 1 FROM {table} WHERE channel_id = ?1)")
    };
    transaction
        .query_row(&sql, params![channel_id], |row| row.get(0))
        .map_err(|_| AuthError::Internal)
}

fn remaining(
    transaction: &Transaction<'_>,
    table: &str,
    channel_id: &str,
) -> Result<i64, AuthError> {
    let sql = if table == "trim_items" {
        "SELECT COUNT(*) FROM trim_items i
         JOIN trim_jobs j ON j.job_id = i.job_id
         WHERE j.channel_id = ?1"
            .to_owned()
    } else {
        format!("SELECT COUNT(*) FROM {table} WHERE channel_id = ?1")
    };
    transaction
        .query_row(&sql, params![channel_id], |row| row.get(0))
        .map_err(|_| AuthError::Internal)
}

fn next_table(table: &str) -> Option<&'static str> {
    let index = DELETE_TABLES
        .iter()
        .position(|candidate| *candidate == table)?;
    DELETE_TABLES.get(index + 1).copied()
}

fn advance_deleting(
    transaction: &Transaction<'_>,
    job: &JobRow,
    now_text: &str,
) -> Result<PurgeStepAction, AuthError> {
    let value = checkpoint(&job.checkpoint_json);
    let table = value
        .get("table")
        .and_then(Value::as_str)
        .unwrap_or(DELETE_TABLES[0]);
    if table == "files" {
        return Ok(PurgeStepAction::DeleteFiles {
            channel_id: job.channel_id.clone(),
        });
    }
    // These records go in the transaction that writes the tombstone.
    let kept = table == RETIREMENTS;
    let deleted = if kept {
        0
    } else {
        delete_batch(transaction, table, &job.channel_id)?
    };
    let total = value.get("deleted").and_then(Value::as_i64).unwrap_or(0) + deleted as i64;
    let has_more =
        !kept && deleted == DELETE_BATCH && has_remaining(transaction, table, &job.channel_id)?;
    let (next, phase) = if has_more {
        (table.to_owned(), "deleting")
    } else {
        match next_table(table) {
            Some(next) => (next.to_owned(), "deleting"),
            None => ("files".to_owned(), "deleting"),
        }
    };
    update_job(
        transaction,
        &job.job_id,
        phase,
        &json!({"phase": phase, "table": next, "deleted": total}),
        now_text,
    )?;
    if next == "files" {
        Ok(PurgeStepAction::DeleteFiles {
            channel_id: job.channel_id.clone(),
        })
    } else {
        Ok(PurgeStepAction::Continue)
    }
}

fn count_live_rows(transaction: &Transaction<'_>, channel_id: &str) -> Result<i64, AuthError> {
    let mut total = 0;
    for table in DELETE_TABLES {
        if *table == RETIREMENTS {
            continue;
        }
        total += remaining(transaction, table, channel_id)?;
    }
    Ok(total)
}

fn verify(
    transaction: &Transaction<'_>,
    job: &JobRow,
    now_text: &str,
) -> Result<PurgeStepAction, AuthError> {
    let value = checkpoint(&job.checkpoint_json);
    let existing_audit_id = value
        .get("tombstone_audit_id")
        .and_then(Value::as_str)
        .map(str::to_owned);
    // Once the first verifying step passed all live-row/file checks and wrote
    // `channel_tombstones` + cached inventory totals, intermediate retirement-
    // draining chunks skip re-running `count_live_rows` and full
    // `purge_inventory` aggregation (ARCH43-002 / 3SM43-002).
    if let Some(audit_id) = existing_audit_id.as_deref() {
        let deleted = delete_batch(transaction, RETIREMENTS, &job.channel_id)?;
        if deleted == DELETE_BATCH && has_remaining(transaction, RETIREMENTS, &job.channel_id)? {
            update_job(
                transaction,
                &job.job_id,
                "verifying",
                &json!({
                    "phase": "verifying",
                    "tombstone_audit_id": audit_id,
                }),
                now_text,
            )?;
            return Ok(PurgeStepAction::Continue);
        }
    }
    let observed = value.get("observed").cloned().unwrap_or_else(|| json!({}));
    let live_rows = if existing_audit_id.is_some() {
        0
    } else {
        count_live_rows(transaction, &job.channel_id)?
    };
    let staged_bytes = observed
        .get("staged_bytes")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let payload_files = observed
        .get("payload_files")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let open_file_handles = observed
        .get("open_file_handles")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let observed_backups = observed.get("held_backups").and_then(Value::as_i64);
    let held_backups = observed_backups.unwrap_or_else(|| {
        value
            .get("held_backups")
            .and_then(Value::as_i64)
            .unwrap_or(0)
    });
    let held_backup_latest = if observed_backups.is_some() {
        observed
            .get("held_backup_latest")
            .and_then(Value::as_str)
            .map(str::to_owned)
    } else {
        value
            .get("held_backup_latest")
            .and_then(Value::as_str)
            .map(str::to_owned)
    };
    let wal_bytes = observed
        .get("wal_bytes")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let sweep_checkpoint = observed
        .get("sweep_checkpoint")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let sqlite_free_pages: i64 = transaction
        .pragma_query_value(None, "freelist_count", |row| row.get(0))
        .map_err(|_| AuthError::Internal)?;
    let cached_inventory = value
        .get("inventory_count")
        .and_then(Value::as_i64)
        .zip(value.get("inventory_bytes").and_then(Value::as_i64));
    let inventory: (i64, i64) = match cached_inventory {
        Some(cached) if existing_audit_id.is_some() => cached,
        _ => transaction
            .query_row(
                "SELECT COUNT(*), COALESCE(SUM(size_bytes), 0)
                 FROM purge_inventory WHERE job_id = ?1",
                params![&job.job_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .map_err(|_| AuthError::Internal)?,
    };
    let report = json!({
        "live_rows": live_rows,
        "staged_bytes": staged_bytes,
        "payload_files": payload_files,
        "open_file_handles": open_file_handles,
        "held_backups": {
            "count": held_backups,
            "latest_expiry": held_backup_latest,
        },
        "sqlite_free_pages": sqlite_free_pages,
        "wal_bytes": wal_bytes,
        "sweep_checkpoint": sweep_checkpoint,
        "snapshots": "unknown",
        "off_host_backups": "unknown",
        "inventory": {
            "count": inventory.0,
            "bytes": inventory.1,
        },
    });
    let report_text = report.to_string();
    if report_text.len() > 8192 {
        return Err(AuthError::Internal);
    }
    if existing_audit_id.is_none() && (live_rows != 0 || staged_bytes != 0 || payload_files != 0) {
        // Keep the original checkpoint fields (archived_at, purge_requested_at,
        // observations) so a retry can still write an accurate tombstone. The
        // resume must fix what failed: leftover rows restart at the first
        // deletion table (the checkpoint may already sit on the file step),
        // while a file-only failure repeats the rescan.
        let resume_phase = if live_rows != 0 {
            "deleting"
        } else {
            "rescanning"
        };
        let mut update = json!({"phase": resume_phase});
        if resume_phase == "deleting" {
            update["table"] = json!(DELETE_TABLES[0]);
        }
        update_job(transaction, &job.job_id, "failed", &update, now_text)?;
        transaction
            .execute(
                "UPDATE purge_jobs
                 SET outcome = 'failed', error_class = 'verification_failed',
                     report_json = ?2, completed_at = ?3
                 WHERE job_id = ?1",
                params![&job.job_id, report_text, now_text],
            )
            .map_err(|_| AuthError::Internal)?;
        return Ok(PurgeStepAction::Failed);
    }
    let archived_at = value
        .get("archived_at")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let purge_requested_at = value
        .get("purge_requested_at")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .unwrap_or_else(|| job.created_at.clone());
    // Write the tombstone and purge_complete audit row once before chunked
    // `message_retirements` cleanup so deletion-export continuity holds across
    // every bounded `DELETE_BATCH` step (ARCH42-002). If an authoritative
    // tombstone already exists (e.g. from deletion-log reconciliation), do not
    // overwrite it or append a duplicate `purge_complete` audit row (3SM51-001).
    let existing_tombstone: bool = transaction
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM channel_tombstones WHERE channel_id = ?1)",
            params![&job.channel_id],
            |row| row.get(0),
        )
        .map_err(|_| AuthError::Internal)?;
    if existing_audit_id.is_none() && !existing_tombstone {
        let audit_id = Uuid::new_v4().to_string();
        transaction
            .execute(
                "INSERT INTO lifecycle_audit
                 (audit_id, channel_id, actor_account_id, action, ticket_id,
                  preview_revision, generation, detail_json, created_at)
                 VALUES (?1, ?2, ?3, 'purge_complete', NULL, 0, ?4, ?5, ?6)",
                params![
                    audit_id,
                    &job.channel_id,
                    &job.actor_account_id,
                    job.generation,
                    json!({"job_id": job.job_id, "inventory_count": inventory.0}).to_string(),
                    now_text
                ],
            )
            .map_err(|_| AuthError::Internal)?;
        transaction
            .execute(
                "INSERT OR REPLACE INTO channel_tombstones
                 (channel_id, org_id, generation, archived_at, purge_requested_at,
                  purged_at, outcome, audit_ref)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'removed', ?7)",
                params![
                    &job.channel_id,
                    &job.org_id,
                    job.generation,
                    archived_at,
                    purge_requested_at,
                    now_text,
                    audit_id
                ],
            )
            .map_err(|_| AuthError::Internal)?;
        let deleted = delete_batch(transaction, RETIREMENTS, &job.channel_id)?;
        if deleted == DELETE_BATCH && has_remaining(transaction, RETIREMENTS, &job.channel_id)? {
            update_job(
                transaction,
                &job.job_id,
                "verifying",
                &json!({
                    "phase": "verifying",
                    "tombstone_audit_id": audit_id,
                    "inventory_count": inventory.0,
                    "inventory_bytes": inventory.1,
                }),
                now_text,
            )?;
            return Ok(PurgeStepAction::Continue);
        }
    }
    transaction
        .execute(
            "UPDATE purge_jobs
             SET phase = 'completed', outcome = 'removed', error_class = NULL,
                 report_json = ?2, completed_at = ?3, updated_at = ?3,
                 checkpoint_json = ?4
             WHERE job_id = ?1",
            params![
                &job.job_id,
                report_text,
                now_text,
                json!({"phase": "completed"}).to_string()
            ],
        )
        .map_err(|_| AuthError::Internal)?;
    Ok(PurgeStepAction::Completed)
}

/// Advance one job by one short writer transaction. File work is never done
/// here; the worker performs it when this returns a file action.
pub fn step(
    connection: &mut Connection,
    job_id: &str,
    now: SystemTime,
    legal_hold: bool,
) -> Result<PurgeStepAction, AuthError> {
    let now_text = rfc3339_utc(now);
    let transaction = connection
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|_| AuthError::Internal)?;
    let job = load_job(&transaction, job_id)?;
    // Defense-in-depth (3SM51-001): if an authoritative tombstone already
    // exists for this channel (e.g. reconciled from a deletion log after
    // restoring a backup captured mid-purge) and this job did not create it in
    // chunked `verifying`, settle the stale job immediately without overwriting
    // `channel_tombstones`, inserting a duplicate audit row, or stalling on
    // `legal_hold`.
    if job.phase != "completed"
        && checkpoint(&job.checkpoint_json)
            .get("tombstone_audit_id")
            .is_none()
        && let Some(purged_at) = transaction
            .query_row(
                "SELECT purged_at FROM channel_tombstones WHERE channel_id = ?1",
                params![&job.channel_id],
                |row| row.get::<_, String>(0),
            )
            .optional()
            .map_err(|_| AuthError::Internal)?
    {
        let reconciled_report = json!({
            "live_rows": 0,
            "staged_bytes": 0,
            "payload_files": 0,
            "open_file_handles": 0,
            "snapshots": "unknown",
            "off_host_backups": "unknown",
            "reconciled": true,
        })
        .to_string();
        transaction
            .execute(
                "UPDATE purge_jobs
                 SET phase = 'completed', outcome = 'removed', error_class = NULL,
                     report_json = ?2, completed_at = ?3, updated_at = ?3,
                     checkpoint_json = ?4
                 WHERE job_id = ?1",
                params![
                    job_id,
                    reconciled_report,
                    purged_at,
                    json!({"phase": "completed", "reconciled": true}).to_string()
                ],
            )
            .map_err(|_| AuthError::Internal)?;
        transaction.commit().map_err(|_| AuthError::Internal)?;
        return Ok(PurgeStepAction::Completed);
    }
    // From `rescanning` on nothing is left that a hold could keep.
    let doing = match job.phase.as_str() {
        "failed" => checkpoint_phase(&job.checkpoint_json).unwrap_or_default(),
        phase => phase.to_owned(),
    };
    let waits = checkpoint(&job.checkpoint_json).get("waiting_on") == Some(&json!(LEGAL_HOLD));
    let holds = legal_hold
        && matches!(
            doing.as_str(),
            "requested" | "revoking" | "draining" | "inventory" | "deleting"
        );
    if holds != waits {
        let waiting_on = holds.then_some(LEGAL_HOLD);
        let update = json!({"waiting_on": waiting_on});
        update_job(&transaction, job_id, &job.phase, &update, &now_text)?;
    }
    if holds {
        transaction.commit().map_err(|_| AuthError::Internal)?;
        return Ok(PurgeStepAction::Held);
    }
    let action = match job.phase.as_str() {
        "completed" => PurgeStepAction::Completed,
        "failed" => {
            let next = checkpoint_phase(&job.checkpoint_json)
                .filter(|phase| RESUME_PHASES.contains(&phase.as_str()))
                .unwrap_or_else(|| "rescanning".to_owned());
            transaction
                .execute(
                    "UPDATE purge_jobs
                     SET phase = ?2, outcome = NULL, error_class = NULL,
                         completed_at = NULL, report_json = '{}', updated_at = ?3
                     WHERE job_id = ?1",
                    params![job_id, next, now_text],
                )
                .map_err(|_| AuthError::Internal)?;
            match next.as_str() {
                "draining" => PurgeStepAction::Drain {
                    channel_id: job.channel_id.clone(),
                },
                "rescanning" => PurgeStepAction::ScanFiles {
                    channel_id: job.channel_id.clone(),
                },
                _ => PurgeStepAction::Continue,
            }
        }
        "requested" => {
            update_job(
                &transaction,
                job_id,
                "revoking",
                &json!({"phase": "revoking"}),
                &now_text,
            )?;
            PurgeStepAction::Continue
        }
        "revoking" => {
            let counts = revoke_all(&transaction, &job.channel_id, &now_text)?;
            update_job(
                &transaction,
                job_id,
                "draining",
                &json!({"phase": "draining", "revoked": counts}),
                &now_text,
            )?;
            PurgeStepAction::Drain {
                channel_id: job.channel_id.clone(),
            }
        }
        "draining" => PurgeStepAction::Drain {
            channel_id: job.channel_id.clone(),
        },
        "inventory" => {
            if insert_inventory_batch(&transaction, &job, &now_text)? {
                update_job(
                    &transaction,
                    job_id,
                    "deleting",
                    &json!({
                        "phase": "deleting",
                        "table": DELETE_TABLES[0],
                        "deleted": 0,
                    }),
                    &now_text,
                )?;
            }
            PurgeStepAction::Continue
        }
        "deleting" => advance_deleting(&transaction, &job, &now_text)?,
        "rescanning" => PurgeStepAction::ScanFiles {
            channel_id: job.channel_id.clone(),
        },
        "verifying" => verify(&transaction, &job, &now_text)?,
        _ => return Err(AuthError::Internal),
    };
    transaction.commit().map_err(|_| AuthError::Internal)?;
    Ok(action)
}

/// Mark the drain complete after the worker has observed no active download
/// stream and no unexpired maintenance lease.
pub fn drain_clear(
    connection: &mut Connection,
    job_id: &str,
    now: SystemTime,
) -> Result<(), AuthError> {
    let now_text = rfc3339_utc(now);
    let transaction = connection
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|_| AuthError::Internal)?;
    let job = load_job(&transaction, job_id)?;
    if job.phase == "draining" {
        update_job(
            &transaction,
            job_id,
            "inventory",
            &json!({"phase": "inventory"}),
            &now_text,
        )?;
    }
    transaction.commit().map_err(|_| AuthError::Internal)?;
    Ok(())
}

/// Record what the drain, or the deletion of the files, is waiting on, so job
/// status reports it honestly.
pub fn drain_wait(
    connection: &mut Connection,
    job_id: &str,
    waiting_on: &str,
    held_backups: i64,
    held_backup_latest: Option<&str>,
    open_streams: i64,
    now: SystemTime,
) -> Result<(), AuthError> {
    let now_text = rfc3339_utc(now);
    let transaction = connection
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|_| AuthError::Internal)?;
    let job = load_job(&transaction, job_id)?;
    let update = json!({
        "phase": job.phase,
        "waiting_on": waiting_on,
        "held_backups": held_backups,
        "held_backup_latest": held_backup_latest,
        "open_streams": open_streams,
    });
    let known = checkpoint(&job.checkpoint_json);
    let news = update.as_object().is_some_and(|fields| {
        fields
            .iter()
            .any(|(key, value)| known.get(key) != Some(value))
    });
    if news && matches!(job.phase.as_str(), "draining" | "deleting") {
        update_job(&transaction, job_id, &job.phase, &update, &now_text)?;
    }
    transaction.commit().map_err(|_| AuthError::Internal)?;
    Ok(())
}

/// Record file deletion counts and move the job to the rescan phase.
pub fn files_done(
    connection: &mut Connection,
    job_id: &str,
    report: &PurgeFileReport,
    now: SystemTime,
) -> Result<(), AuthError> {
    let now_text = rfc3339_utc(now);
    let transaction = connection
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|_| AuthError::Internal)?;
    let job = load_job(&transaction, job_id)?;
    if job.phase == "deleting" {
        update_job(
            &transaction,
            job_id,
            "rescanning",
            &json!({
                "phase": "rescanning",
                "files_deleted": report.deleted_files,
                "bytes_deleted": report.deleted_bytes,
            }),
            &now_text,
        )?;
    }
    transaction.commit().map_err(|_| AuthError::Internal)?;
    Ok(())
}

/// Record the post-cleanup scan and move the job to verification.
pub fn scan_done(
    connection: &mut Connection,
    job_id: &str,
    report: &PurgeScanReport,
    now: SystemTime,
) -> Result<(), AuthError> {
    let now_text = rfc3339_utc(now);
    let transaction = connection
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|_| AuthError::Internal)?;
    let job = load_job(&transaction, job_id)?;
    if job.phase == "rescanning" {
        update_job(
            &transaction,
            job_id,
            "verifying",
            &json!({"phase": "verifying", "observed": report}),
            &now_text,
        )?;
    }
    transaction.commit().map_err(|_| AuthError::Internal)?;
    Ok(())
}

/// Record a job as `failed` with a content-free class and the observed residual
/// counts. The checkpoint keeps the phase that could not finish, so a restart
/// repeats that step (S7-R2 decision 13). A terminal job is left untouched, so
/// a late failure cannot rewrite a completed or already failed record.
pub fn fail(
    connection: &mut Connection,
    job_id: &str,
    error_class: &str,
    report: &Value,
    now: SystemTime,
) -> Result<(), AuthError> {
    let error_class = if FAILURE_CLASSES.contains(&error_class) {
        error_class
    } else {
        "step_failed"
    };
    let report_text = report.to_string();
    if report_text.len() > 8192 {
        return Err(AuthError::Internal);
    }
    let now_text = rfc3339_utc(now);
    let transaction = connection
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|_| AuthError::Internal)?;
    let job = load_job(&transaction, job_id)?;
    if matches!(job.phase.as_str(), "completed" | "failed") {
        transaction.commit().map_err(|_| AuthError::Internal)?;
        return Ok(());
    }
    let resume_phase = checkpoint_phase(&job.checkpoint_json)
        .filter(|phase| RESUME_PHASES.contains(&phase.as_str()))
        .unwrap_or_else(|| job.phase.clone());
    update_job(
        &transaction,
        job_id,
        "failed",
        &json!({"phase": resume_phase}),
        &now_text,
    )?;
    transaction
        .execute(
            "UPDATE purge_jobs
             SET outcome = 'failed', error_class = ?2, report_json = ?3,
                 completed_at = ?4, updated_at = ?4
             WHERE job_id = ?1",
            params![job_id, error_class, report_text, now_text],
        )
        .map_err(|_| AuthError::Internal)?;
    transaction.commit().map_err(|_| AuthError::Internal)?;
    Ok(())
}

/// Compare one restored deletion record with what this copy knows, before any
/// record deletes something. A record that names another organisation's channel,
/// or puts a message in a thread it does not belong to, is contradictory: acting
/// on it would delete history nobody asked to remove. A message this copy never
/// held is fine, because it may have been sent after the backup.
pub fn check_deletion(
    connection: &Connection,
    record: &crate::backup::DeletionRecord,
) -> Result<(), AuthError> {
    use crate::backup::DeletionRecord::{ChannelPurge, MessageRetired, TaskRetired};
    let (ChannelPurge {
        channel_id, org_id, ..
    }
    | MessageRetired {
        channel_id, org_id, ..
    }
    | TaskRetired {
        channel_id, org_id, ..
    }) = record;
    let one = |sql: &str, values: &[&str]| -> Result<Option<String>, AuthError> {
        connection
            .query_row(sql, rusqlite::params_from_iter(values), |row| row.get(0))
            .optional()
            .map_err(|_| AuthError::Internal)
    };
    let mut known = vec![
        (
            one(
                "SELECT org_id FROM channels WHERE channel_id = ?1",
                &[channel_id],
            )?,
            org_id,
        ),
        (
            one(
                "SELECT org_id FROM channel_tombstones WHERE channel_id = ?1",
                &[channel_id],
            )?,
            org_id,
        ),
    ];
    if let MessageRetired {
        message_id,
        thread_id,
        ..
    } = record
    {
        for table in ["messages", "message_retirements"] {
            let sql =
                format!("SELECT thread_id FROM {table} WHERE channel_id = ?1 AND message_id = ?2");
            known.push((one(&sql, &[channel_id, message_id])?, thread_id));
        }
    }
    if let TaskRetired { task_id, .. } = record {
        known.push((
            one(
                "SELECT org_id FROM shared_task_retirements WHERE channel_id = ?1 AND task_id = ?2",
                &[channel_id, task_id],
            )?,
            org_id,
        ));
    }
    if known
        .iter()
        .any(|(found, named)| found.as_ref().is_some_and(|found| found != *named))
    {
        return Err(AuthError::Internal);
    }
    Ok(())
}

/// Apply one restored deletion record before the server serves anything
/// (F-042, S7-R9; F-047). A `ChannelPurge` reuses the F-041 delete routine
/// without a purge job or inventory; a `MessageRetired` deletes the retired
/// thread through a synthetic `source='restore'` trim job so the 014 scoped
/// delete triggers permit it (S8-R7). A leftover row or file is an error,
/// never a served tree.
pub fn reconcile_deletion(
    connection: &mut Connection,
    data_dir: &Path,
    record: &crate::backup::DeletionRecord,
) -> Result<(), AuthError> {
    check_deletion(connection, record)?;
    match record {
        crate::backup::DeletionRecord::ChannelPurge {
            channel_id,
            org_id,
            generation,
            archived_at,
            purge_requested_at,
            purged_at,
            outcome,
            audit_ref,
        } => {
            if outcome != "removed" {
                return Err(AuthError::Internal);
            }
            reconcile_channel_purge(
                connection,
                data_dir,
                channel_id,
                org_id,
                *generation,
                archived_at.as_deref(),
                purge_requested_at,
                purged_at,
                audit_ref,
            )
        }
        crate::backup::DeletionRecord::TaskRetired {
            channel_id,
            org_id,
            task_id,
            visibility_seq,
            retired_at,
        } => {
            let tx = connection
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(|_| AuthError::Internal)?;
            super::shared_task_retention::apply(
                &tx,
                channel_id,
                org_id,
                task_id,
                *visibility_seq,
                retired_at,
            )?;
            tx.commit().map_err(|_| AuthError::Internal)
        }
        crate::backup::DeletionRecord::MessageRetired {
            channel_id,
            org_id,
            message_id,
            thread_id,
            retention_revision,
            retired_at,
            job_id,
        } => reconcile_message_retired(
            connection,
            data_dir,
            channel_id,
            org_id,
            message_id,
            thread_id,
            *retention_revision,
            retired_at,
            job_id,
        ),
    }
}

/// Revoke, record the content-free inventory and delete every channel row in
/// FK-safe batches, remove the channel's files, verify nothing remains, then
/// insert the tombstone from the record.
#[allow(clippy::too_many_arguments)]
fn reconcile_channel_purge(
    connection: &mut Connection,
    data_dir: &Path,
    channel_id: &str,
    org_id: &str,
    generation: i64,
    archived_at: Option<&str>,
    purge_requested_at: &str,
    purged_at: &str,
    audit_ref: &str,
) -> Result<(), AuthError> {
    let exists: bool = connection
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM channels WHERE channel_id = ?1)",
            params![channel_id],
            |row| row.get(0),
        )
        .map_err(|_| AuthError::Internal)?;
    if exists {
        let transaction = connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|_| AuthError::Internal)?;
        // The immutability triggers permit deletion only while the channel is
        // `purging`; the lifecycle row is deleted with the channel, and
        // `purged` is never stored (S7-R9). A set that predates server 011 is
        // migrated before reconciliation, but insert defensively so an old
        // channel without a lifecycle row still reaches `purging`.
        transaction
            .execute(
                "INSERT INTO channel_lifecycle (channel_id, phase, updated_at)
                 VALUES (?1, 'purging', ?2)
                 ON CONFLICT(channel_id) DO UPDATE SET phase = 'purging', updated_at = ?2",
                params![channel_id, purged_at],
            )
            .map_err(|_| AuthError::Internal)?;
        revoke_all(&transaction, channel_id, purged_at)?;
        transaction.commit().map_err(|_| AuthError::Internal)?;
        for table in DELETE_TABLES {
            loop {
                let transaction = connection
                    .transaction_with_behavior(TransactionBehavior::Immediate)
                    .map_err(|_| AuthError::Internal)?;
                let deleted = delete_batch(&transaction, table, channel_id)?;
                transaction.commit().map_err(|_| AuthError::Internal)?;
                if deleted == 0 {
                    break;
                }
            }
        }
    }
    // `message_retirements` has no foreign key to `channels` and is kept across
    // `advance_deleting` until `verify` finishes chunked retirement cleanup
    // (ARCH42-002 / 4SS43-001). Always drain remaining `message_retirements`
    // rows even when `channels` is already gone so backup restoration never
    // fails startup with `deletions_invalid`.
    loop {
        let transaction = connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|_| AuthError::Internal)?;
        let deleted = delete_batch(&transaction, RETIREMENTS, channel_id)?;
        transaction.commit().map_err(|_| AuthError::Internal)?;
        if deleted == 0 {
            break;
        }
    }
    delete_channel_files(data_dir, channel_id)?;
    let (staged, files) = scan_channel_files(data_dir, channel_id)?;
    if staged != 0 || files != 0 {
        return Err(AuthError::Internal);
    }
    let transaction = connection
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|_| AuthError::Internal)?;
    for table in DELETE_TABLES {
        if has_remaining(&transaction, table, channel_id)? {
            return Err(AuthError::Internal);
        }
    }
    transaction
        .execute(
            "INSERT OR REPLACE INTO channel_tombstones
             (channel_id, org_id, generation, archived_at, purge_requested_at,
              purged_at, outcome, audit_ref)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'removed', ?7)",
            params![
                channel_id,
                org_id,
                generation,
                archived_at,
                purge_requested_at,
                purged_at,
                audit_ref
            ],
        )
        .map_err(|_| AuthError::Internal)?;
    // Settle any pre-backup non-completed `purge_jobs` rows for this channel so
    // `purge::worker` does not resume them after restore and overwrite the
    // authoritative tombstone or stall under `legal_hold` (3SM51-001).
    let reconciled_report = json!({
        "live_rows": 0,
        "staged_bytes": 0,
        "payload_files": 0,
        "open_file_handles": 0,
        "snapshots": "unknown",
        "off_host_backups": "unknown",
        "reconciled": true,
    })
    .to_string();
    transaction
        .execute(
            "UPDATE purge_jobs
             SET phase = 'completed',
                 outcome = 'removed',
                 error_class = NULL,
                 report_json = ?2,
                 completed_at = ?3,
                 updated_at = ?3,
                 checkpoint_json = ?4
             WHERE channel_id = ?1 AND phase <> 'completed'",
            params![
                channel_id,
                reconciled_report,
                purged_at,
                json!({"phase": "completed", "reconciled": true}).to_string()
            ],
        )
        .map_err(|_| AuthError::Internal)?;
    transaction.commit().map_err(|_| AuthError::Internal)?;
    Ok(())
}

/// Apply one restored retirement record through a synthetic `source='restore'`
/// trim job (F-047, S8-R7). One short transaction retires the thread and records
/// the proof; the synthetic job and its `trim_items` row stay in place across
/// the file work so the 014 scoped delete triggers permit deleting the retired
/// thread and its blobs, and are removed only after every file is gone. The
/// retirement rows, the bumped channel revision and the deleted rows persist. A
/// message this restored copy never held still gains a retirement row so a
/// connected device that cached it learns it is gone. A channel that does not
/// exist is a no-op: a purged channel's tombstone is applied first and its
/// retirements add nothing.
/// The blobs a restored retirement may reclaim: one row per unique blob that
/// belongs to a retired message through its completed upload and has no
/// committed attachment reference. The `reclaiming` delete trigger permits
/// exactly this set.
const RESTORED_RECLAIMABLE_BLOBS_SQL: &str = "SELECT b.blob_id
             FROM uploads u INDEXED BY uploads_retired_pending
             JOIN blobs b ON b.channel_id = u.channel_id AND b.blob_id = u.blob_id
             JOIN message_retirements r ON r.channel_id = u.channel_id
                                       AND r.message_id = u.message_id
             WHERE u.channel_id = ?1
               AND u.state = 'complete'
               AND u.retired_at IS NOT NULL
               AND u.blob_id IS NOT NULL
               AND NOT EXISTS (
                   SELECT 1 FROM message_attachments a
                   WHERE a.channel_id = b.channel_id AND a.blob_id = b.blob_id
               )
             ORDER BY u.upload_id LIMIT ?2";

fn restored_reclaimable_blobs(
    transaction: &Transaction<'_>,
    channel_id: &str,
    limit: usize,
) -> Result<Vec<String>, AuthError> {
    let mut statement = transaction
        .prepare(RESTORED_RECLAIMABLE_BLOBS_SQL)
        .map_err(|_| AuthError::Internal)?;
    let rows = statement
        .query_map(params![channel_id, limit as i64], |row| {
            row.get::<_, String>(0)
        })
        .map_err(|_| AuthError::Internal)?;
    let mut seen = std::collections::BTreeSet::new();
    let mut blobs = Vec::new();
    for row in rows {
        let blob_id = row.map_err(|_| AuthError::Internal)?;
        if seen.insert(blob_id.clone()) {
            blobs.push(blob_id);
        }
    }
    Ok(blobs)
}

/// Resolve a restored database that already carries an active trim job. A
/// leftover synthetic `restore` job from a stopped restore attempt is discarded
/// and restarted. A real `operator` or `policy` job cannot be reused safely: its
/// items may not cover the restored thread and widening them would change the
/// job the operator approved. It is marked `failed` with the content-free
/// `restore_superseded` class, which frees the one-active-job index; the worker
/// resumes nothing for it. The retirement record is applied by a fresh
/// synthetic job instead.
fn supersede_restored_active_job(
    transaction: &Transaction<'_>,
    channel_id: &str,
    retired_at: &str,
) -> Result<(), AuthError> {
    let active: Option<(String, String)> = transaction
        .query_row(
            "SELECT job_id, source FROM trim_jobs
             WHERE channel_id = ?1 AND phase NOT IN ('completed', 'failed', 'cancelled')
             ORDER BY created_at, job_id LIMIT 1",
            params![channel_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .map_err(|_| AuthError::Internal)?;
    let Some((active_job_id, source)) = active else {
        return Ok(());
    };
    if source == "restore" {
        transaction
            .execute(
                "DELETE FROM trim_jobs WHERE job_id = ?1",
                params![active_job_id],
            )
            .map_err(|_| AuthError::Internal)?;
    } else {
        transaction
            .execute(
                "UPDATE trim_jobs
                 SET phase = 'failed', outcome = 'failed',
                     error_class = 'restore_superseded',
                     completed_at = ?2, updated_at = ?2
                 WHERE job_id = ?1",
                params![active_job_id, retired_at],
            )
            .map_err(|_| AuthError::Internal)?;
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn reconcile_message_retired(
    connection: &mut Connection,
    data_dir: &Path,
    channel_id: &str,
    org_id: &str,
    message_id: &str,
    thread_id: &str,
    retention_revision: i64,
    retired_at: &str,
    record_job_id: &str,
) -> Result<(), AuthError> {
    if retention_revision < 1
        || !is_uuid(message_id)
        || !is_uuid(thread_id)
        || !is_uuid(record_job_id)
    {
        return Err(AuthError::Internal);
    }
    let channel: Option<i64> = connection
        .query_row(
            "SELECT generation FROM channels WHERE channel_id = ?1",
            params![channel_id],
            |row| row.get(0),
        )
        .optional()
        .map_err(|_| AuthError::Internal)?;
    let Some(generation) = channel else {
        return Ok(());
    };
    let synthetic_job_id = Uuid::new_v4().to_string();
    let zero_digest = "0".repeat(64);

    // One short transaction retires the thread and records the proof. The
    // synthetic job carries the record's published revision and the channel's
    // generation; it is `restore`, so no actor is required.
    let transaction = connection
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|_| AuthError::Internal)?;
    supersede_restored_active_job(&transaction, channel_id, retired_at)?;
    transaction
        .execute(
            "INSERT INTO trim_jobs
             (job_id, channel_id, org_id, source, actor_account_id, generation,
              retention_revision, cutoff, high_water_seq, eligible_digest, phase,
              checkpoint_json, counts_json, report_json, created_at, updated_at,
              completed_at, outcome, error_class)
             VALUES (?1, ?2, ?3, 'restore', NULL, ?4, ?5, '', 0, ?6, 'retiring',
                     '{}', '{}', '{}', ?7, ?7, NULL, NULL, NULL)",
            params![
                synthetic_job_id,
                channel_id,
                org_id,
                generation,
                retention_revision,
                zero_digest,
                retired_at
            ],
        )
        .map_err(|_| AuthError::Internal)?;
    // The scoped trigger requires a `retired` or `pending` item for the thread.
    transaction
        .execute(
            "INSERT INTO trim_items (job_id, thread_id, size_bytes, state, reason)
             VALUES (?1, ?2, 0, 'retired', NULL)",
            params![synthetic_job_id, thread_id],
        )
        .map_err(|_| AuthError::Internal)?;
    // FK-safe order: effects, claims, the root's work assignment, mark
    // completed uploads retired (matching `retire_thread` so `uploads_retired_pending`
    // indexes them without full-channel `blobs` scans — ARCH40-001), delete
    // attachments, then replies before the root.
    let message_ids = messages_of_thread(&transaction, channel_id, thread_id)?;
    let mut retired_blobs = Vec::new();
    {
        let mut lookup = transaction
            .prepare_cached(
                "SELECT blob_id FROM message_attachments
                 WHERE channel_id = ?1 AND message_id = ?2",
            )
            .map_err(|_| AuthError::Internal)?;
        for local_message_id in &message_ids {
            let rows = lookup
                .query_map(params![channel_id, local_message_id], |row| {
                    row.get::<_, String>(0)
                })
                .map_err(|_| AuthError::Internal)?;
            for row in rows {
                retired_blobs.push(row.map_err(|_| AuthError::Internal)?);
            }
        }
    }
    if !retired_blobs.is_empty() {
        let mut mark_upload = transaction
            .prepare_cached(
                "UPDATE uploads
                 SET retired_at = COALESCE(retired_at, ?3),
                     name = 'deleted',
                     sha256 = printf('%064d', 0)
                 WHERE blob_id = ?1 AND channel_id = ?2 AND state = 'complete'",
            )
            .map_err(|_| AuthError::Internal)?;
        for blob_id in &retired_blobs {
            mark_upload
                .execute(params![blob_id, channel_id, retired_at])
                .map_err(|_| AuthError::Internal)?;
        }
    }
    // Also stamp any completed upload keyed directly by message_id in case its
    // message_attachments row was already removed before this restore replay.
    // The partial index `uploads_by_channel_message` (schema 22) keeps each
    // lookup bounded to O(log U) instead of scanning all channel uploads
    // (ARCH41-002).
    {
        let mut mark_by_message = transaction
            .prepare_cached(
                "UPDATE uploads
                 SET retired_at = COALESCE(retired_at, ?3),
                     name = 'deleted',
                     sha256 = printf('%064d', 0)
                 WHERE channel_id = ?1 AND message_id = ?2
                   AND state = 'complete' AND retired_at IS NULL
                   AND message_id IS NOT NULL",
            )
            .map_err(|_| AuthError::Internal)?;
        for local_message_id in &message_ids {
            mark_by_message
                .execute(params![channel_id, local_message_id, retired_at])
                .map_err(|_| AuthError::Internal)?;
        }
        mark_by_message
            .execute(params![channel_id, message_id, retired_at])
            .map_err(|_| AuthError::Internal)?;
    }
    for sql in [
        "DELETE FROM claim_effects WHERE channel_id = ?1 AND message_id = ?2",
        "DELETE FROM claims WHERE channel_id = ?1 AND message_id = ?2",
        "DELETE FROM work_assignments WHERE channel_id = ?1 AND work_id = ?2",
        "DELETE FROM message_attachments WHERE channel_id = ?1 AND message_id = ?2",
    ] {
        delete_for_messages(&transaction, sql, channel_id, &message_ids)?;
    }
    for local_message_id in &message_ids {
        transaction
            .execute(
                "DELETE FROM messages WHERE channel_id = ?1 AND message_id = ?2",
                params![channel_id, local_message_id],
            )
            .map_err(|_| AuthError::Internal)?;
        transaction
            .execute(
                "INSERT OR IGNORE INTO message_retirements
                 (channel_id, org_id, message_id, thread_id, job_id,
                  retention_revision, retired_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                params![
                    channel_id,
                    org_id,
                    local_message_id,
                    thread_id,
                    record_job_id,
                    retention_revision,
                    retired_at
                ],
            )
            .map_err(|_| AuthError::Internal)?;
    }
    // The record's own message is recorded even when this copy never held it.
    transaction
        .execute(
            "INSERT OR IGNORE INTO message_retirements
             (channel_id, org_id, message_id, thread_id, job_id,
              retention_revision, retired_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                channel_id,
                org_id,
                message_id,
                thread_id,
                record_job_id,
                retention_revision,
                retired_at
            ],
        )
        .map_err(|_| AuthError::Internal)?;
    // One revision bump per record, never a rollback of a higher revision.
    transaction
        .execute(
            "UPDATE channel_retention
             SET revision = MAX(revision, ?2), updated_at = ?3
             WHERE channel_id = ?1",
            params![channel_id, retention_revision, retired_at],
        )
        .map_err(|_| AuthError::Internal)?;
    transaction.commit().map_err(|_| AuthError::Internal)?;

    // Reclaim the retired blobs in bounded batches. The synthetic job stays
    // `reclaiming` across the file work so the 014 delete trigger permits the
    // row deletion. A crash before the file is removed leaves the rows in
    // place, so the next start re-applies the record and re-selects the same
    // blobs; a `blobs` row is deleted only after its file is gone.
    loop {
        let blobs = {
            let transaction = connection
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(|_| AuthError::Internal)?;
            transaction
                .execute(
                    "UPDATE trim_jobs SET phase = 'reclaiming',
                         checkpoint_json = '{\"phase\":\"reclaiming\"}',
                         updated_at = ?2
                     WHERE job_id = ?1",
                    params![synthetic_job_id, retired_at],
                )
                .map_err(|_| AuthError::Internal)?;
            let blobs = restored_reclaimable_blobs(
                &transaction,
                channel_id,
                crate::server::retention::TRIM_BATCH_BLOBS,
            )?;
            transaction.commit().map_err(|_| AuthError::Internal)?;
            blobs
        };
        if blobs.is_empty() {
            break;
        }
        for blob_id in &blobs {
            let path = crate::server::uploads::blob_path(data_dir, channel_id, blob_id);
            match std::fs::symlink_metadata(&path) {
                Ok(metadata) if metadata.is_file() => {
                    std::fs::remove_file(&path).map_err(|_| AuthError::Internal)?;
                }
                Ok(_) => return Err(AuthError::Internal),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(_) => return Err(AuthError::Internal),
            }
            if std::fs::symlink_metadata(&path).is_ok() {
                return Err(AuthError::Internal);
            }
        }
        let transaction = connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|_| AuthError::Internal)?;
        for blob_id in &blobs {
            transaction
                .execute(
                    "UPDATE uploads SET state = 'expired', blob_id = NULL,
                         name = 'deleted', sha256 = printf('%064d', 0)
                     WHERE channel_id = ?1 AND blob_id = ?2",
                    params![channel_id, blob_id],
                )
                .map_err(|_| AuthError::Internal)?;
            transaction
                .execute(
                    "DELETE FROM blobs WHERE channel_id = ?1 AND blob_id = ?2",
                    params![channel_id, blob_id],
                )
                .map_err(|_| AuthError::Internal)?;
        }
        transaction.commit().map_err(|_| AuthError::Internal)?;
    }

    // The synthetic job leaves no durable trace; its items cascade.
    let transaction = connection
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|_| AuthError::Internal)?;
    transaction
        .execute(
            "DELETE FROM trim_jobs WHERE job_id = ?1",
            params![synthetic_job_id],
        )
        .map_err(|_| AuthError::Internal)?;
    transaction.commit().map_err(|_| AuthError::Internal)?;

    // A leftover retired row or file refuses to serve (S7-R9).
    let leftover: i64 = connection
        .query_row(
            "SELECT COUNT(*) FROM messages WHERE channel_id = ?1 AND thread_id = ?2",
            params![channel_id, thread_id],
            |row| row.get(0),
        )
        .map_err(|_| AuthError::Internal)?;
    if leftover != 0 {
        return Err(AuthError::Internal);
    }
    let retired: i64 = connection
        .query_row(
            "SELECT COUNT(*) FROM message_retirements
             WHERE channel_id = ?1 AND message_id = ?2",
            params![channel_id, message_id],
            |row| row.get(0),
        )
        .map_err(|_| AuthError::Internal)?;
    if retired != 1 {
        return Err(AuthError::Internal);
    }
    Ok(())
}

/// The deletion routine F-041's purge job calls: revoke, record the
/// content-free inventory and delete every channel row in FK-safe batches.
/// The caller must have set the lifecycle phase to `purging` and must delete
/// the channel directories itself after this returns.
#[allow(dead_code)] // Public entry point retained for F-043 operator tooling.
pub fn delete_channel_rows(
    connection: &mut Connection,
    channel_id: &str,
    job_id: &str,
    now: SystemTime,
) -> Result<(), AuthError> {
    let now_text = rfc3339_utc(now);
    let transaction = connection
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|_| AuthError::Internal)?;
    revoke_all(&transaction, channel_id, &now_text)?;
    transaction.commit().map_err(|_| AuthError::Internal)?;
    loop {
        let transaction = connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|_| AuthError::Internal)?;
        let job = load_job(&transaction, job_id)?;
        let done = insert_inventory_batch(&transaction, &job, &now_text)?;
        transaction.commit().map_err(|_| AuthError::Internal)?;
        if done {
            break;
        }
    }
    // Finish one table before starting the next so a child table is always
    // empty before its parent loses rows. One batch per transaction keeps the
    // writer bounded (S5-R3); `messages` deletes leaves first inside a batch.
    for table in DELETE_TABLES {
        loop {
            let transaction = connection
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(|_| AuthError::Internal)?;
            let deleted = delete_batch(&transaction, table, channel_id)?;
            transaction.commit().map_err(|_| AuthError::Internal)?;
            if deleted == 0 {
                break;
            }
        }
    }
    Ok(())
}

/// Delete `stage/<channel>/` and `files/<channel>/` on a blocking task. Only
/// the channel's own directories are touched; every path is derived from the
/// channel ID, never from content.
pub fn delete_channel_files(
    data_dir: &Path,
    channel_id: &str,
) -> Result<PurgeFileReport, AuthError> {
    let mut report = PurgeFileReport::default();
    for directory in [
        crate::server::uploads::stage_dir(data_dir, channel_id),
        crate::server::uploads::blob_dir(data_dir, channel_id),
    ] {
        collect_and_remove(&directory, &mut report)?;
    }
    Ok(report)
}

/// What the filesystem says, or `None` only when nothing is there. Not being
/// able to look is an error: it must never count as proof of removal.
fn unless_absent<T>(result: std::io::Result<T>) -> Result<Option<T>, AuthError> {
    match result {
        Ok(value) => Ok(Some(value)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(_) => Err(AuthError::Internal),
    }
}

fn collect_and_remove(directory: &Path, report: &mut PurgeFileReport) -> Result<(), AuthError> {
    let Some(metadata) = unless_absent(std::fs::symlink_metadata(directory))? else {
        return Ok(());
    };
    if !metadata.is_dir() {
        return Err(AuthError::Internal);
    }
    let Some(entries) = unless_absent(std::fs::read_dir(directory))? else {
        return Ok(());
    };
    for entry in entries {
        let path = entry.map_err(|_| AuthError::Internal)?.path();
        let Some(metadata) = unless_absent(std::fs::symlink_metadata(&path))? else {
            continue;
        };
        if metadata.is_dir() {
            collect_and_remove(&path, report)?;
        } else if metadata.is_file() {
            report.deleted_files += 1;
            report.deleted_bytes += metadata.len() as i64;
        }
    }
    unless_absent(std::fs::remove_dir_all(directory))?;
    Ok(())
}

/// Scan the channel directories after deletion, remove any orphan and return
/// the post-cleanup counts. The worker supplies the process-level observations
/// (open streams, leases, WAL bytes).
pub fn scan_channel_files(data_dir: &Path, channel_id: &str) -> Result<(i64, i64), AuthError> {
    for directory in [
        crate::server::uploads::stage_dir(data_dir, channel_id),
        crate::server::uploads::blob_dir(data_dir, channel_id),
    ] {
        // Whatever this cannot remove is counted, or reported as unknown, below.
        let _ = std::fs::remove_dir_all(&directory);
    }
    // Count what remains after the cleanup attempt, so a file that could not
    // be removed still fails verification instead of being claimed gone.
    let mut staged_bytes = 0;
    let mut payload_files = 0;
    for directory in [
        crate::server::uploads::stage_dir(data_dir, channel_id),
        crate::server::uploads::blob_dir(data_dir, channel_id),
    ] {
        count_files(&directory, &mut staged_bytes, &mut payload_files)?;
    }
    Ok((staged_bytes, payload_files))
}

/// Count everything below `directory` that is not itself a directory.
fn count_files(directory: &Path, bytes: &mut i64, files: &mut i64) -> Result<(), AuthError> {
    let Some(metadata) = unless_absent(std::fs::symlink_metadata(directory))? else {
        return Ok(());
    };
    if !metadata.is_dir() {
        *bytes += metadata.len() as i64;
        *files += 1;
        return Ok(());
    }
    let Some(entries) = unless_absent(std::fs::read_dir(directory))? else {
        return Ok(());
    };
    for entry in entries {
        count_files(
            &entry.map_err(|_| AuthError::Internal)?.path(),
            bytes,
            files,
        )?;
    }
    Ok(())
}

/// Count the channel's staged and payload files that still exist, or `None`
/// when they could not all be seen. Called after a failed file step so the
/// failure report never claims zero removal.
pub fn remaining_channel_files(data_dir: &Path, channel_id: &str) -> Option<(i64, i64)> {
    let mut staged_bytes = 0;
    let mut payload_files = 0;
    for directory in [
        crate::server::uploads::stage_dir(data_dir, channel_id),
        crate::server::uploads::blob_dir(data_dir, channel_id),
    ] {
        count_files(&directory, &mut staged_bytes, &mut payload_files).ok()?;
    }
    Some((staged_bytes, payload_files))
}

/// The content-free report recorded when a step cannot finish. It counts only
/// what was observed; `live_rows` stays null when it was not read, and the
/// snapshot and off-host state stay explicitly unknown.
fn failure_report(
    staged_bytes: Option<i64>,
    payload_files: Option<i64>,
    open_file_handles: i64,
    held_backups: i64,
    held_backup_latest: Option<&str>,
    wal_bytes: i64,
    sweep_checkpoint: Option<&str>,
) -> Value {
    json!({
        "live_rows": null,
        "staged_bytes": staged_bytes,
        "payload_files": payload_files,
        "open_file_handles": open_file_handles,
        "held_backups": {
            "count": held_backups,
            "latest_expiry": held_backup_latest,
        },
        "wal_bytes": wal_bytes,
        "sweep_checkpoint": sweep_checkpoint,
        "snapshots": "unknown",
        "off_host_backups": "unknown",
    })
}

/// The content-free F-030 sweep checkpoint timestamp, if one exists.
pub(crate) fn sweep_checkpoint(data_dir: &Path) -> Option<String> {
    let path = data_dir
        .join(crate::server::uploads::MAINTENANCE_DIR)
        .join(crate::server::uploads::SWEEP_CHECKPOINT);
    let text = std::fs::read_to_string(path).ok()?;
    let value: Value = serde_json::from_str(&text).ok()?;
    value
        .get("ran_at")
        .and_then(Value::as_str)
        .map(str::to_owned)
}

/// The maintenance lease state a drain waits on. Only lease IDs and expiry
/// timestamps are used.
pub fn lease_state(data_dir: &Path, now_seconds: i64) -> (i64, Option<String>) {
    match crate::server::uploads::active_leases(data_dir, now_seconds) {
        Ok(leases) => (
            leases.len() as i64,
            leases.into_iter().map(|(_, expires_at)| expires_at).max(),
        ),
        Err(_) => LEASES_UNKNOWN,
    }
}

/// One backup is assumed while nobody can say, since what it reads must stay.
pub const LEASES_UNKNOWN: (i64, Option<String>) = (1, None);

/// WAL bytes for the honest residual report. A missing sidecar is zero.
pub fn wal_bytes(database: &Path) -> i64 {
    let mut path = database.as_os_str().to_owned();
    path.push("-wal");
    std::fs::metadata(Path::new(&path))
        .map(|metadata| metadata.len() as i64)
        .unwrap_or(0)
}

/// The report field names are fixed so a caller cannot claim physical erasure.
#[allow(dead_code)] // Public report contract for F-042 and the terminal.
pub fn residual_report_fields() -> &'static [&'static str] {
    &[
        "live_rows",
        "staged_bytes",
        "payload_files",
        "open_file_handles",
        "held_backups",
        "sqlite_free_pages",
        "wal_bytes",
        "sweep_checkpoint",
        "snapshots",
        "off_host_backups",
    ]
}

/// The purge phrase is compared exactly (S7-R2 decision 8).
#[allow(dead_code)] // Public phrase helper shared with F-043's terminal.
pub fn purge_phrase(channel_name: &str, channel_id: &str) -> String {
    format!("PURGE {} {}", channel_name, &channel_id[..8])
}

/// Pending job IDs on a read connection. `failed` jobs and those that a legal
/// hold stopped are only looked at again when the worker starts or is asked. Only IDs leave the database.
fn pending_jobs_on(
    connection: &Connection,
    include_failed: bool,
) -> Result<Vec<String>, AuthError> {
    let mut statement = connection
        .prepare(
            "SELECT job_id FROM purge_jobs
             WHERE phase <> 'completed'
               AND (?1 OR (phase <> 'failed'
                   AND checkpoint_json NOT LIKE '%\"waiting_on\":\"legal_hold\"%'))
             ORDER BY created_at, job_id",
        )
        .map_err(|_| AuthError::Internal)?;
    let rows = statement
        .query_map(params![include_failed], |row| row.get::<_, String>(0))
        .map_err(|_| AuthError::Internal)?;
    rows.map(|row| row.map_err(|_| AuthError::Internal))
        .collect()
}

#[cfg(test)]
fn pending_jobs(database: &Path, include_failed: bool) -> Result<Vec<String>, AuthError> {
    let connection = crate::server::db::open_reader(database).map_err(|_| AuthError::Internal)?;
    pending_jobs_on(&connection, include_failed)
}

async fn list_pending(
    state: &crate::server::AppState,
    database: &Path,
    include_failed: bool,
) -> Result<Vec<String>, AuthError> {
    if let Some(runtime) = state.auth() {
        return runtime
            .read(move |connection| pending_jobs_on(connection, include_failed))
            .await;
    }
    let database = database.to_path_buf();
    tokio::task::spawn_blocking(move || {
        let connection =
            crate::server::db::open_reader(&database).map_err(|_| AuthError::Internal)?;
        pending_jobs_on(&connection, include_failed)
    })
    .await
    .map_err(|_| AuthError::Internal)?
}

/// The channel ID of one job, read on a pooled read connection so the worker
/// can count residual files after a step error. Only the ID leaves the database.
fn job_channel_on(connection: &Connection, job_id: &str) -> Result<Option<String>, AuthError> {
    connection
        .query_row(
            "SELECT channel_id FROM purge_jobs WHERE job_id = ?1",
            params![job_id],
            |row| row.get::<_, String>(0),
        )
        .optional()
        .map_err(|_| AuthError::Internal)
}

/// Observe the residual state for a failure report on a blocking task. No file
/// work happens inside a writer transaction (S5-R3).
async fn observe_failure(
    state: &crate::server::AppState,
    database: &Path,
    data_dir: &Path,
    channel_id: &str,
) -> Value {
    let now_seconds = crate::server::sessions::epoch_seconds(state.clock().now());
    let directory = data_dir.to_path_buf();
    let database_path = database.to_path_buf();
    let channel = channel_id.to_owned();
    let observed = tokio::task::spawn_blocking(move || {
        // Null when the files could not be seen: unknown is not zero.
        let (staged_bytes, payload_files) = remaining_channel_files(&directory, &channel).unzip();
        let (held_backups, held_backup_latest) = lease_state(&directory, now_seconds);
        let wal = wal_bytes(&database_path);
        let sweep = sweep_checkpoint(&directory);
        (
            staged_bytes,
            payload_files,
            held_backups,
            held_backup_latest,
            wal,
            sweep,
        )
    })
    .await
    .unwrap_or((None, None, 0, None, 0, None));
    let (staged_bytes, payload_files, held_backups, held_backup_latest, wal, sweep) = observed;
    failure_report(
        staged_bytes,
        payload_files,
        state.downloads().count(channel_id) as i64,
        held_backups,
        held_backup_latest.as_deref(),
        wal,
        sweep.as_deref(),
    )
}

/// Record a failed step so the job stops instead of rerunning every tick, and
/// keep its checkpoint phase so the next start repeats that step.
async fn record_failure(
    state: &crate::server::AppState,
    writer: &crate::server::db::WriterClient,
    database: &Path,
    data_dir: &Path,
    job_id: &str,
    error_class: &str,
) {
    let found = if let Some(runtime) = state.auth() {
        let id = job_id.to_owned();
        runtime
            .read(move |connection| job_channel_on(connection, &id))
            .await
            .ok()
            .flatten()
    } else {
        let (path, id) = (database.to_path_buf(), job_id.to_owned());
        tokio::task::spawn_blocking(move || {
            let connection = crate::server::db::open_reader(&path).ok()?;
            job_channel_on(&connection, &id).ok().flatten()
        })
        .await
        .ok()
        .flatten()
    };
    let Some(channel_id) = found else {
        tracing::warn!(
            job_id = %job_id,
            code = error_class,
            "purge job failure was not recorded"
        );
        return;
    };
    let report = observe_failure(state, database, data_dir, &channel_id).await;
    let recorded = match writer.try_purge_fail(job_id.to_owned(), error_class.to_owned(), report) {
        Ok(receiver) => matches!(receiver.await, Ok(Ok(()))),
        Err(_) => false,
    };
    if !recorded {
        tracing::warn!(
            job_id = %job_id,
            code = error_class,
            "purge job failure was not recorded"
        );
    }
}

#[derive(Clone, PartialEq, Eq)]
struct DrainSnapshot {
    channel_id: String,
    waiting_on: String,
    leases: i64,
    latest: Option<String>,
    streams: i64,
}

type DrainCache = std::sync::Mutex<std::collections::HashMap<String, DrainSnapshot>>;

async fn run_job(
    state: &crate::server::AppState,
    database: &Path,
    data_dir: &Path,
    job_id: &str,
    drain_cache: &DrainCache,
) {
    let Some(runtime) = state.auth() else {
        return;
    };
    let writer = runtime.writer.clone();
    // If this job was already waiting on a drain, check leases and active
    // downloads off the writer first so unchanged waits send zero writer ops.
    let cached = drain_cache
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .get(job_id)
        .cloned();
    if let Some(previous) = cached {
        let now_seconds = crate::server::sessions::epoch_seconds(state.clock().now());
        let directory = data_dir.to_path_buf();
        let leases = tokio::task::spawn_blocking(move || lease_state(&directory, now_seconds))
            .await
            .unwrap_or(LEASES_UNKNOWN);
        let streams = state.downloads().count(&previous.channel_id) as i64;
        if leases.0 > 0 || streams > 0 {
            let waiting_on = if leases.0 > 0 { "backup" } else { "streams" }.to_owned();
            let current = DrainSnapshot {
                channel_id: previous.channel_id.clone(),
                waiting_on: waiting_on.clone(),
                leases: leases.0,
                latest: leases.1.clone(),
                streams,
            };
            if current != previous
                && let Ok(receiver) = writer.try_purge_drain_wait(
                    job_id.to_owned(),
                    waiting_on,
                    leases.0,
                    leases.1,
                    streams,
                )
                && matches!(receiver.await, Ok(Ok(())))
            {
                drain_cache
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .insert(job_id.to_owned(), current);
            }
            return;
        }
        drain_cache
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(job_id);
    }
    loop {
        let receiver = match writer.try_purge_step(job_id.to_owned()) {
            Ok(receiver) => receiver,
            Err(_) => return,
        };
        let action = match receiver.await {
            Ok(Ok(action)) => action,
            Ok(Err(error)) => {
                drain_cache
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .remove(job_id);
                tracing::warn!(job_id = %job_id, code = error.code(), "purge job step failed");
                record_failure(state, &writer, database, data_dir, job_id, "step_failed").await;
                return;
            }
            Err(_) => return,
        };
        match action {
            PurgeStepAction::Continue => {}
            PurgeStepAction::Drain { channel_id } => {
                let now = state.clock().now();
                let now_seconds = crate::server::sessions::epoch_seconds(now);
                let directory = data_dir.to_path_buf();
                let leases =
                    tokio::task::spawn_blocking(move || lease_state(&directory, now_seconds))
                        .await
                        .unwrap_or(LEASES_UNKNOWN);
                let streams = state.downloads().count(&channel_id);
                if leases.0 == 0 && streams == 0 {
                    if let Ok(receiver) = writer.try_purge_drain_clear(job_id.to_owned())
                        && !matches!(receiver.await, Ok(Ok(())))
                    {
                        return;
                    }
                } else {
                    let waiting_on = if leases.0 > 0 { "backup" } else { "streams" }.to_owned();
                    let snapshot = DrainSnapshot {
                        channel_id: channel_id.clone(),
                        waiting_on: waiting_on.clone(),
                        leases: leases.0,
                        latest: leases.1.clone(),
                        streams: streams as i64,
                    };
                    if let Ok(receiver) = writer.try_purge_drain_wait(
                        job_id.to_owned(),
                        waiting_on,
                        leases.0,
                        leases.1,
                        streams as i64,
                    ) && matches!(receiver.await, Ok(Ok(())))
                    {
                        drain_cache
                            .lock()
                            .unwrap_or_else(|p| p.into_inner())
                            .insert(job_id.to_owned(), snapshot);
                    }
                    // Yield so settle_jobs advances independent pending purges
                    // instead of head-of-line blocking behind this drain.
                    return;
                }
            }
            PurgeStepAction::DeleteFiles { channel_id } => {
                // A backup may have started after the drain. What it has read
                // still names these files.
                let now_seconds = crate::server::sessions::epoch_seconds(state.clock().now());
                let directory = data_dir.to_path_buf();
                let (held_backups, latest) =
                    tokio::task::spawn_blocking(move || lease_state(&directory, now_seconds))
                        .await
                        .unwrap_or(LEASES_UNKNOWN);
                if held_backups > 0 {
                    let snapshot = DrainSnapshot {
                        channel_id: channel_id.clone(),
                        waiting_on: "backup".to_owned(),
                        leases: held_backups,
                        latest: latest.clone(),
                        streams: 0,
                    };
                    if let Ok(receiver) = writer.try_purge_drain_wait(
                        job_id.to_owned(),
                        "backup".to_owned(),
                        held_backups,
                        latest,
                        0,
                    ) && matches!(receiver.await, Ok(Ok(())))
                    {
                        drain_cache
                            .lock()
                            .unwrap_or_else(|p| p.into_inner())
                            .insert(job_id.to_owned(), snapshot);
                    }
                    return;
                }
                let directory = data_dir.to_path_buf();
                let outcome = tokio::task::spawn_blocking(move || {
                    delete_channel_files(&directory, &channel_id)
                })
                .await;
                let report = match outcome {
                    Ok(Ok(report)) => report,
                    _ => {
                        tracing::warn!(job_id = %job_id, "purge file deletion failed");
                        record_failure(
                            state,
                            &writer,
                            database,
                            data_dir,
                            job_id,
                            "file_delete_failed",
                        )
                        .await;
                        return;
                    }
                };
                if let Ok(receiver) = writer.try_purge_files_done(job_id.to_owned(), report)
                    && !matches!(receiver.await, Ok(Ok(())))
                {
                    return;
                }
            }
            PurgeStepAction::ScanFiles { channel_id } => {
                let directory = data_dir.to_path_buf();
                let scan_channel = channel_id.clone();
                let scanned = tokio::task::spawn_blocking(move || {
                    scan_channel_files(&directory, &scan_channel)
                })
                .await;
                let (staged_bytes, payload_files) = match scanned {
                    Ok(Ok(counts)) => counts,
                    _ => {
                        tracing::warn!(job_id = %job_id, "purge rescan failed");
                        record_failure(state, &writer, database, data_dir, job_id, "rescan_failed")
                            .await;
                        return;
                    }
                };
                let now = state.clock().now();
                let now_seconds = crate::server::sessions::epoch_seconds(now);
                let directory = data_dir.to_path_buf();
                let path = database.to_path_buf();
                let ((held_backups, held_backup_latest), wal, sweep) =
                    tokio::task::spawn_blocking(move || {
                        (
                            lease_state(&directory, now_seconds),
                            wal_bytes(&path),
                            sweep_checkpoint(&directory),
                        )
                    })
                    .await
                    .unwrap_or_default();
                let report = PurgeScanReport {
                    staged_bytes,
                    payload_files,
                    open_file_handles: state.downloads().count(&channel_id) as i64,
                    held_backups,
                    held_backup_latest,
                    wal_bytes: wal,
                    sweep_checkpoint: sweep,
                };
                if let Ok(receiver) = writer.try_purge_scan_done(job_id.to_owned(), report)
                    && !matches!(receiver.await, Ok(Ok(())))
                {
                    return;
                }
            }
            PurgeStepAction::Completed | PurgeStepAction::Failed | PurgeStepAction::Held => {
                drain_cache
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .remove(job_id);
                return;
            }
        }
    }
}

/// How long to wait after the list of jobs could not be read.
const LIST_AGAIN: Duration = Duration::from_millis(if cfg!(test) { 10 } else { 5_000 });

/// Run every unfinished job until none is left. Nobody else wakes the worker for
/// a job that stands, so a list that cannot be read is read again. A failed job
/// is tried once.
pub(crate) async fn settle_jobs<Listing, Running>(
    kind: &'static str,
    list: impl Fn(bool) -> Listing,
    run: impl Fn(String) -> Running,
) where
    Listing: Future<Output = Result<Vec<String>, AuthError>>,
    Running: Future<Output = ()>,
{
    let mut first = true;
    loop {
        let Ok(jobs) = list(first).await else {
            tracing::warn!(kind, "the worker could not list its jobs and tries again");
            tokio::time::sleep(LIST_AGAIN).await;
            continue;
        };
        if jobs.is_empty() {
            return;
        }
        if !first {
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
        for job_id in jobs {
            run(job_id).await;
        }
        first = false;
    }
}

/// The purge worker. It wakes after a committed request and at startup, lists
/// every non-completed job on a read connection and runs each one to its next
/// terminal state. It never holds the writer during file or lease work.
pub async fn worker(
    state: crate::server::AppState,
    database: std::path::PathBuf,
    data_dir: std::path::PathBuf,
) {
    let drain_cache = DrainCache::default();
    loop {
        state.purge_notify().notified().await;
        // At startup and after a new request, retry a failed job once from its
        // checkpoint. If it fails again, leave it for the next restart instead
        // of spinning on the same verification failure.
        settle_jobs(
            "purge",
            |include_failed| list_pending(&state, &database, include_failed),
            |job_id| {
                let (state, database, data_dir, drain_cache) =
                    (&state, &database, &data_dir, &drain_cache);
                async move { run_job(state, database, data_dir, &job_id, drain_cache).await }
            },
        )
        .await;
        drain_cache
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::config::LifecycleConfig;
    use crate::server::test_support::{fixture_channel, migrated_connection};
    use rusqlite::params;

    #[tokio::test]
    async fn a_list_that_cannot_be_read_is_read_again() {
        // What each reading finds, the last one first.
        let lists = std::cell::RefCell::new(vec![
            Ok(vec![]),
            Err(AuthError::Internal),
            Ok(vec!["second".to_owned()]),
            Err(AuthError::Internal),
        ]);
        let asked = std::cell::RefCell::new(Vec::new());
        let ran = std::cell::RefCell::new(Vec::new());
        settle_jobs(
            "synthetic",
            |include_failed| {
                asked.borrow_mut().push(include_failed);
                std::future::ready(lists.borrow_mut().pop().expect("a list"))
            },
            |job_id| {
                ran.borrow_mut().push(job_id);
                std::future::ready(())
            },
        )
        .await;
        assert_eq!(*ran.borrow(), ["second"]);
        // Failed jobs are still tried once after the first list was lost.
        assert_eq!(*asked.borrow(), [true, true, false, false]);
    }

    fn account(connection: &Connection, org_id: &str) -> String {
        let account = Uuid::new_v4().to_string();
        connection
            .execute(
                "INSERT INTO accounts (account_id, issuer, subject, created_at, updated_at)
                 VALUES (?1, 'https://id.example.test', ?1, '2026-01-01T00:00:00Z',
                         '2026-01-01T00:00:00Z')",
                params![account],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO org_memberships
                 (org_id, account_id, role, kind, state, created_at, updated_at)
                 VALUES (?1, ?2, 'admin', 'human', 'active',
                         '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
                params![org_id, account],
            )
            .unwrap();
        account
    }

    fn archived(connection: &Connection, channel_id: &str, archived_at: &str, deadline: &str) {
        connection
            .execute(
                "INSERT INTO channel_lifecycle
                 (channel_id, phase, archived_at, restore_deadline, archived_generation,
                  preview_revision, updated_at)
                 VALUES (?1, 'archived', ?2, ?3, 1, 0, ?2)
                 ON CONFLICT(channel_id) DO UPDATE SET
                     phase = 'archived', archived_at = ?2, restore_deadline = ?3,
                     archived_generation = 1, updated_at = ?2",
                params![channel_id, archived_at, deadline],
            )
            .unwrap();
    }

    fn lifecycle_row(connection: &Connection, channel_id: &str) {
        connection
            .execute(
                "INSERT INTO channel_lifecycle (channel_id, phase, updated_at)
                 VALUES (?1, 'open', '2026-01-01T00:00:00Z')
                 ON CONFLICT(channel_id) DO NOTHING",
                params![channel_id],
            )
            .unwrap();
    }

    #[test]
    fn a_purge_before_the_deadline_is_blocked_with_the_earliest_time() {
        let connection = migrated_connection();
        let channel = fixture_channel(&connection);
        archived(
            &connection,
            &channel,
            "2026-01-01T00:00:00Z",
            "2026-01-08T00:00:00Z",
        );
        let settings = LifecycleConfig::default();
        let transaction = connection.unchecked_transaction().unwrap();
        let phase = load_phase(
            &transaction,
            &channel,
            crate::server::membership::ChannelState::Archived,
        )
        .unwrap();
        transaction.commit().unwrap();
        let earliest = earliest_purge_at(&phase, &settings).unwrap();
        assert_eq!(earliest, "2026-01-08T00:00:00Z");
        assert!("2026-01-02T00:00:00Z" < earliest.as_str());
    }

    #[test]
    fn retention_moves_the_earliest_purge_time_past_the_restore_deadline() {
        let connection = migrated_connection();
        let channel = fixture_channel(&connection);
        archived(
            &connection,
            &channel,
            "2026-01-01T00:00:00Z",
            "2026-01-08T00:00:00Z",
        );
        let settings = LifecycleConfig {
            retention_seconds: 2_592_000,
            ..LifecycleConfig::default()
        };
        let phase = {
            let transaction = connection.unchecked_transaction().unwrap();
            let phase = load_phase(
                &transaction,
                &channel,
                crate::server::membership::ChannelState::Archived,
            )
            .unwrap();
            transaction.commit().unwrap();
            phase
        };
        assert_eq!(
            earliest_purge_at(&phase, &settings).as_deref(),
            Some("2026-01-31T00:00:00Z")
        );
    }

    #[test]
    fn only_an_active_human_administrator_can_be_the_second_approver() {
        let connection = migrated_connection();
        let org = Uuid::new_v4().to_string();
        connection
            .execute(
                "INSERT INTO organisations (org_id, name, created_at) VALUES (?1, 'Synthetic', '2026-01-01T00:00:00Z')",
                params![org],
            )
            .unwrap();
        let channel = Uuid::new_v4().to_string();
        connection
            .execute(
                "INSERT INTO channels (channel_id, org_id, name, display_name, state, generation, created_at)
                 VALUES (?1, ?2, 'infra', 'Infra', 'archived', 1, '2026-01-01T00:00:00Z')",
                params![channel, org],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO channel_lifecycle (channel_id, phase, archived_at, restore_deadline, updated_at)
                 VALUES (?1, 'archived', '2026-01-01T00:00:00Z', '2026-01-08T00:00:00Z', '2026-01-01T00:00:00Z')",
                params![channel],
            )
            .unwrap();
        let actor = account(&connection, &org);
        let approver = account(&connection, &org);
        let transaction = connection.unchecked_transaction().unwrap();
        assert!(is_active_human_admin(&transaction, &org, &channel, &actor).unwrap());
        assert!(is_active_human_admin(&transaction, &org, &channel, &approver).unwrap());
        transaction.commit().unwrap();
        connection
            .execute(
                "UPDATE org_memberships SET kind = 'workload' WHERE account_id = ?1",
                params![approver],
            )
            .unwrap();
        let transaction = connection.unchecked_transaction().unwrap();
        assert!(!is_active_human_admin(&transaction, &org, &channel, &approver).unwrap());
        transaction.commit().unwrap();
    }

    #[test]
    fn deletion_outside_the_purging_phase_still_refuses_immutable_rows() {
        let connection = migrated_connection();
        let channel = fixture_channel(&connection);
        lifecycle_row(&connection, &channel);
        connection
            .execute(
                "INSERT INTO events (channel_id, seq, event_id, kind, payload, created_at)
                 VALUES (?1, 1, ?2, 'direct', '{}', '2026-01-01T00:00:00Z')",
                params![channel, Uuid::new_v4().to_string()],
            )
            .unwrap();
        let error = connection
            .execute("DELETE FROM events WHERE channel_id = ?1", params![channel])
            .expect_err("immutable");
        assert!(error.to_string().contains("immutable"));
        connection
            .execute(
                "UPDATE channel_lifecycle SET phase = 'purging' WHERE channel_id = ?1",
                params![channel],
            )
            .unwrap();
        connection
            .execute("DELETE FROM events WHERE channel_id = ?1", params![channel])
            .unwrap();
    }

    #[test]
    fn the_residual_report_separates_every_field() {
        let fields = residual_report_fields();
        assert!(fields.contains(&"held_backups"));
        assert!(fields.contains(&"open_file_handles"));
        assert!(fields.contains(&"sqlite_free_pages"));
        assert!(fields.contains(&"wal_bytes"));
        assert!(fields.contains(&"snapshots"));
        assert!(fields.contains(&"off_host_backups"));
    }

    #[test]
    fn the_purge_phrase_is_fixed_and_exact() {
        assert_eq!(
            purge_phrase("infra", "12345678-0000-4000-8000-000000000000"),
            "PURGE infra 12345678"
        );
    }
}

#[cfg(test)]
mod step_tests {
    use super::*;
    use crate::server::test_support::{fixture_channel, migrated_connection};
    use rusqlite::params;

    #[test]
    fn a_requested_job_reaches_draining_on_an_empty_channel() {
        let mut connection = migrated_connection();
        let channel = fixture_channel(&connection);
        connection
            .execute(
                "INSERT INTO channel_lifecycle (channel_id, phase, updated_at)
                 VALUES (?1, 'purging', '2026-01-01T00:00:00Z')",
                params![channel],
            )
            .unwrap();
        let org: String = connection
            .query_row(
                "SELECT org_id FROM channels WHERE channel_id = ?1",
                params![channel],
                |row| row.get(0),
            )
            .unwrap();
        let account = uuid::Uuid::new_v4().to_string();
        connection
            .execute(
                "INSERT INTO accounts (account_id, issuer, subject, created_at, updated_at)
                 VALUES (?1, 'https://id.example.test', ?1, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
                params![account],
            )
            .unwrap();
        let job = uuid::Uuid::new_v4().to_string();
        connection
            .execute(
                "INSERT INTO purge_jobs
                 (job_id, channel_id, org_id, actor_account_id, generation, phase,
                  checkpoint_json, created_at, updated_at, report_json)
                 VALUES (?1, ?2, ?3, ?4, 1, 'requested', '{\"phase\":\"requested\"}',
                         '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z', '{}')",
                params![job, channel, org, account],
            )
            .unwrap();
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000);
        assert!(matches!(
            step(&mut connection, &job, now, false).unwrap(),
            PurgeStepAction::Continue
        ));
        let action = step(&mut connection, &job, now, false).expect("revoking step");
        assert!(
            matches!(action, PurgeStepAction::Drain { .. }),
            "{action:?}"
        );
    }
}

#[cfg(test)]
mod reference_tests {
    use super::*;
    use crate::server::test_support::{fixture_channel, migrated_connection};
    use rusqlite::params;

    fn channel_rows(connection: &Connection, table: &str, channel: &str) -> i64 {
        let sql = if table == "trim_items" {
            "SELECT COUNT(*) FROM trim_items i
             JOIN trim_jobs j ON j.job_id = i.job_id
             WHERE j.channel_id = ?1"
                .to_owned()
        } else {
            format!("SELECT COUNT(*) FROM {table} WHERE channel_id = ?1")
        };
        connection
            .query_row(&sql, params![channel], |row| row.get(0))
            .unwrap()
    }

    #[test]
    fn deletion_removes_agent_rows_with_every_reference() {
        let mut connection = migrated_connection();
        let channel = fixture_channel(&connection);
        let org: String = connection
            .query_row(
                "SELECT org_id FROM channels WHERE channel_id = ?1",
                params![channel],
                |row| row.get(0),
            )
            .unwrap();
        let account = Uuid::new_v4().to_string();
        let device = Uuid::new_v4().to_string();
        let agent = Uuid::new_v4().to_string();
        let session = Uuid::new_v4().to_string();
        let message = Uuid::new_v4().to_string();
        let job = Uuid::new_v4().to_string();
        connection
            .execute(
                "INSERT INTO accounts (account_id, issuer, subject, created_at, updated_at)
                 VALUES (?1, 'https://id.example.test', ?1, '2026-01-01T00:00:00Z',
                         '2026-01-01T00:00:00Z')",
                params![account],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO devices
                 (device_id, account_id, hostname_label, platform, created_at, updated_at,
                  last_seen_at)
                 VALUES (?1, ?2, 'synthetic-host', 'linux', '2026-01-01T00:00:00Z',
                         '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
                params![device, account],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO channel_agents
                 (agent_id, channel_id, account_id, state, created_at)
                 VALUES (?1, ?2, ?3, 'active', '2026-01-01T00:00:00Z')",
                params![agent, channel, account],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO channel_agent_names (channel_id, name, agent_id)
                 VALUES (?1, 'infra', ?2)",
                params![channel, agent],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO channel_memberships
                 (channel_id, agent_id, account_id, device_id, role, visible_from_seq,
                  state, joined_at)
                 VALUES (?1, ?2, ?3, ?4, 'admin', 1, 'active', '2026-01-01T00:00:00Z')",
                params![channel, agent, account, device],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO agent_sessions
                 (session_id, org_id, channel_id, agent_id, account_id, device_id,
                  hostname_label, started_at, last_seen)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'synthetic-host',
                         '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
                params![session, org, channel, agent, account, device],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO events
                 (channel_id, seq, event_id, kind, payload, created_at, actor_agent_id)
                 VALUES (?1, 1, ?2, 'direct', '{}', '2026-01-01T00:00:00Z', ?3)",
                params![channel, Uuid::new_v4().to_string(), agent],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO messages
                 (channel_id, message_id, thread_id, sender_agent_id, kind,
                  requires_response, subject, body, created_at)
                 VALUES (?1, ?2, ?2, ?3, 'status', 0, 's', 'b',
                         '2026-01-01T00:00:00Z')",
                params![channel, message, agent],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO mutation_receipts
                 (channel_id, actor_account_id, operation_id, actor_agent_id, digest,
                  kind, result_json, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, 'publish', '{}',
                         '2026-01-01T00:00:00Z')",
                params![
                    channel,
                    account,
                    Uuid::new_v4().to_string(),
                    agent,
                    "a".repeat(64)
                ],
            )
            .unwrap();
        // F-046 content-free trim records are removed before the channel row so
        // the verified-zero gate stays honest.
        let trim_job = Uuid::new_v4().to_string();
        connection
            .execute(
                "INSERT INTO trim_jobs
                 (job_id, channel_id, org_id, source, actor_account_id, generation,
                  retention_revision, cutoff, high_water_seq, eligible_digest, phase,
                  checkpoint_json, counts_json, report_json, created_at, updated_at,
                  completed_at, outcome, error_class)
                 VALUES (?1, ?2, ?3, 'policy', NULL, 1, 0, '2030-01-01T00:00:00Z', 1,
                         ?4, 'completed', '{}', '{}', '{}', '2026-01-01T00:00:00Z',
                         '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z', 'completed', NULL)",
                params![trim_job, channel, org, "a".repeat(64)],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO trim_items (job_id, thread_id, size_bytes, state, reason)
                 VALUES (?1, ?2, 0, 'retired', NULL)",
                params![trim_job, message],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO message_retirements
                 (channel_id, org_id, message_id, thread_id, job_id,
                  retention_revision, retired_at)
                 VALUES (?1, ?2, ?3, ?3, ?4, 0, '2026-01-01T00:00:00Z')",
                params![channel, org, message, trim_job],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO channel_lifecycle (channel_id, phase, updated_at)
                 VALUES (?1, 'purging', '2026-01-01T00:00:00Z')",
                params![channel],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO purge_jobs
                 (job_id, channel_id, org_id, actor_account_id, generation, phase,
                  checkpoint_json, created_at, updated_at, report_json)
                 VALUES (?1, ?2, ?3, ?4, 1, 'deleting',
                         '{\"phase\":\"deleting\"}', '2026-01-01T00:00:00Z',
                         '2026-01-01T00:00:00Z', '{}')",
                params![job, channel, org, account],
            )
            .unwrap();
        let approval = |connection: &Connection| {
            connection
                .execute(
                    "INSERT INTO approvals
                     (approval_id, org_id, account_id, channel_id, action, digest, summary_json,
                      created_at, expires_at)
                     VALUES (?1, ?2, ?3, ?4, 'purge', ?5, '{\"channel\":\"infra\"}',
                             '2026-01-01T00:00:00Z', '2099-01-01T00:00:00Z')",
                    params![
                        Uuid::new_v4().to_string(),
                        org,
                        account,
                        channel,
                        "a".repeat(64)
                    ],
                )
                .unwrap();
        };
        // Nobody can approve anything for the channel once its deletion began.
        approval(&connection);
        let transaction = connection.transaction().unwrap();
        revoke_all(&transaction, &channel, "2026-01-01T00:00:00Z").expect("revoke");
        transaction.commit().unwrap();
        assert_eq!(channel_rows(&connection, "approvals", &channel), 0);
        approval(&connection);
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000);
        delete_channel_rows(&mut connection, &channel, &job, now).expect("deletion");
        for table in DELETE_TABLES {
            assert_eq!(
                channel_rows(&connection, table, &channel),
                0,
                "{table} must be empty"
            );
        }
        assert!(DELETE_TABLES.contains(&"approvals"));
    }

    #[test]
    fn messages_are_deleted_children_first_across_batches() {
        let mut connection = migrated_connection();
        let channel = fixture_channel(&connection);
        let account = Uuid::new_v4().to_string();
        let agent = Uuid::new_v4().to_string();
        connection
            .execute(
                "INSERT INTO accounts (account_id, issuer, subject, created_at, updated_at)
                 VALUES (?1, 'https://id.example.test', ?1, '2026-01-01T00:00:00Z',
                         '2026-01-01T00:00:00Z')",
                params![account],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO channel_agents
                 (agent_id, channel_id, account_id, state, created_at)
                 VALUES (?1, ?2, ?3, 'active', '2026-01-01T00:00:00Z')",
                params![agent, channel, account],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO channel_lifecycle (channel_id, phase, updated_at)
                 VALUES (?1, 'purging', '2026-01-01T00:00:00Z')",
                params![channel],
            )
            .unwrap();
        let root = Uuid::new_v4().to_string();
        connection
            .execute(
                "INSERT INTO messages
                 (channel_id, message_id, thread_id, sender_agent_id, kind,
                  requires_response, subject, body, created_at)
                 VALUES (?1, ?2, ?2, ?3, 'question', 1, 's', 'b',
                         '2026-01-01T00:00:00Z')",
                params![channel, root, agent],
            )
            .unwrap();
        // More replies than one batch: a rowid-ordered delete would remove the
        // root before some children and fail the self foreign key.
        for _ in 0..DELETE_BATCH + 100 {
            connection
                .execute(
                    "INSERT INTO messages
                     (channel_id, message_id, thread_id, parent_id, sender_agent_id, kind,
                      requires_response, subject, body, created_at)
                     VALUES (?1, ?2, ?3, ?3, ?4, 'answer', 0, 's', 'b',
                             '2026-01-01T00:00:00Z')",
                    params![channel, Uuid::new_v4().to_string(), root, agent],
                )
                .unwrap();
        }
        loop {
            let transaction = connection
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .expect("transaction");
            let deleted = delete_batch(&transaction, "messages", &channel).expect("delete batch");
            transaction.commit().expect("commit");
            if deleted == 0 {
                break;
            }
        }
        let remaining: i64 = connection
            .query_row(
                "SELECT COUNT(*) FROM messages WHERE channel_id = ?1",
                params![channel],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(remaining, 0);
    }

    #[test]
    fn a_receipt_heavy_channel_is_deleted_children_first() {
        let mut connection = migrated_connection();
        let channel = fixture_channel(&connection);
        let org: String = connection
            .query_row(
                "SELECT org_id FROM channels WHERE channel_id = ?1",
                params![channel],
                |row| row.get(0),
            )
            .unwrap();
        let account = Uuid::new_v4().to_string();
        let agent = Uuid::new_v4().to_string();
        let job = Uuid::new_v4().to_string();
        connection
            .execute(
                "INSERT INTO accounts (account_id, issuer, subject, created_at, updated_at)
                 VALUES (?1, 'https://id.example.test', ?1, '2026-01-01T00:00:00Z',
                         '2026-01-01T00:00:00Z')",
                params![account],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO channel_agents
                 (agent_id, channel_id, account_id, state, created_at)
                 VALUES (?1, ?2, ?3, 'active', '2026-01-01T00:00:00Z')",
                params![agent, channel, account],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO channel_lifecycle (channel_id, phase, updated_at)
                 VALUES (?1, 'purging', '2026-01-01T00:00:00Z')",
                params![channel],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO purge_jobs
                 (job_id, channel_id, org_id, actor_account_id, generation, phase,
                  checkpoint_json, created_at, updated_at, report_json)
                 VALUES (?1, ?2, ?3, ?4, 1, 'deleting', '{\"phase\":\"deleting\"}',
                         '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z', '{}')",
                params![job, channel, org, account],
            )
            .unwrap();
        let root = Uuid::new_v4().to_string();
        connection
            .execute(
                "INSERT INTO messages
                 (channel_id, message_id, thread_id, sender_agent_id, kind,
                  requires_response, subject, body, created_at)
                 VALUES (?1, ?2, ?2, ?3, 'question', 1, 's', 'b',
                         '2026-01-01T00:00:00Z')",
                params![channel, root, agent],
            )
            .unwrap();
        let mut messages = vec![root.clone()];
        for _ in 0..DELETE_BATCH + 100 {
            let id = Uuid::new_v4().to_string();
            connection
                .execute(
                    "INSERT INTO messages
                     (channel_id, message_id, thread_id, parent_id, sender_agent_id, kind,
                      requires_response, subject, body, created_at)
                     VALUES (?1, ?2, ?3, ?3, ?4, 'answer', 0, 's', 'b',
                             '2026-01-01T00:00:00Z')",
                    params![channel, id, root, agent],
                )
                .unwrap();
            messages.push(id);
        }
        for (index, message_id) in messages.iter().enumerate() {
            connection
                .execute(
                    "INSERT INTO message_receipts
                     (channel_id, sender_agent_id, operation_id, digest, message_id,
                      seq, created_at)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, '2026-01-01T00:00:00Z')",
                    params![
                        channel,
                        agent,
                        Uuid::new_v4().to_string(),
                        "a".repeat(64),
                        message_id,
                        (index + 1) as i64
                    ],
                )
                .unwrap();
        }
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000);
        delete_channel_rows(&mut connection, &channel, &job, now).expect("deletion");
        for table in DELETE_TABLES {
            assert_eq!(
                channel_rows(&connection, table, &channel),
                0,
                "{table} must be empty"
            );
        }
    }
}

#[cfg(test)]
mod pending_tests {
    use super::*;
    use crate::server::test_support::{fixture_channel, temp_database};
    use rusqlite::params;

    #[test]
    fn a_failed_job_is_retried_only_on_the_first_pass() {
        let (_directory, path, connection) = temp_database();
        let channel = fixture_channel(&connection);
        let org: String = connection
            .query_row(
                "SELECT org_id FROM channels WHERE channel_id = ?1",
                params![channel],
                |row| row.get(0),
            )
            .unwrap();
        let account = Uuid::new_v4().to_string();
        connection
            .execute(
                "INSERT INTO accounts (account_id, issuer, subject, created_at, updated_at)
                 VALUES (?1, 'https://id.example.test', ?1, '2026-01-01T00:00:00Z',
                         '2026-01-01T00:00:00Z')",
                params![account],
            )
            .unwrap();
        for phase in ["requested", "failed"] {
            connection
                .execute(
                    "INSERT INTO purge_jobs
                     (job_id, channel_id, org_id, actor_account_id, generation, phase,
                      checkpoint_json, created_at, updated_at, report_json)
                     VALUES (?1, ?2, ?3, ?4, 1, ?5, '{\"phase\":\"requested\"}',
                             '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z', '{}')",
                    params![Uuid::new_v4().to_string(), channel, org, account, phase],
                )
                .unwrap();
        }
        assert_eq!(pending_jobs(&path, true).expect("all").len(), 2);
        let active = pending_jobs(&path, false).expect("active");
        assert_eq!(active.len(), 1);
        let phase: String = connection
            .query_row(
                "SELECT phase FROM purge_jobs WHERE job_id = ?1",
                params![&active[0]],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(phase, "requested");
    }
}

#[cfg(test)]
mod failure_tests {
    use super::*;
    use crate::server::test_support::{fixture_channel, migrated_connection};
    use rusqlite::params;

    fn channel_rows(connection: &Connection, table: &str, channel: &str) -> i64 {
        let sql = if table == "trim_items" {
            "SELECT COUNT(*) FROM trim_items i
             JOIN trim_jobs j ON j.job_id = i.job_id
             WHERE j.channel_id = ?1"
                .to_owned()
        } else {
            format!("SELECT COUNT(*) FROM {table} WHERE channel_id = ?1")
        };
        connection
            .query_row(&sql, params![channel], |row| row.get(0))
            .unwrap()
    }

    fn now() -> SystemTime {
        SystemTime::UNIX_EPOCH + Duration::from_secs(1_000)
    }

    fn job_for(
        connection: &Connection,
        channel: &str,
        phase: &str,
        checkpoint: &str,
        report: &str,
    ) -> String {
        let org: String = connection
            .query_row(
                "SELECT org_id FROM channels WHERE channel_id = ?1",
                params![channel],
                |row| row.get(0),
            )
            .unwrap();
        let account = Uuid::new_v4().to_string();
        connection
            .execute(
                "INSERT INTO accounts (account_id, issuer, subject, created_at, updated_at)
                 VALUES (?1, 'https://id.example.test', ?1, '2026-01-01T00:00:00Z',
                         '2026-01-01T00:00:00Z')",
                params![account],
            )
            .unwrap();
        let job = Uuid::new_v4().to_string();
        connection
            .execute(
                "INSERT INTO purge_jobs
                 (job_id, channel_id, org_id, actor_account_id, generation, phase,
                  checkpoint_json, created_at, updated_at, report_json)
                 VALUES (?1, ?2, ?3, ?4, 1, ?5, ?6, '2026-01-01T00:00:00Z',
                         '2026-01-01T00:00:00Z', ?7)",
                params![job, channel, org, account, phase, checkpoint, report],
            )
            .unwrap();
        job
    }

    type JobRecord = (
        String,
        String,
        Option<String>,
        String,
        Option<String>,
        String,
    );

    fn job_row(connection: &Connection, job_id: &str) -> JobRecord {
        connection
            .query_row(
                "SELECT phase, checkpoint_json, outcome, COALESCE(error_class, ''),
                        completed_at, report_json
                 FROM purge_jobs WHERE job_id = ?1",
                params![job_id],
                |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                        row.get(5)?,
                    ))
                },
            )
            .unwrap()
    }

    #[test]
    fn a_file_deletion_failure_is_recorded_with_remaining_counts_and_resumes_files() {
        let mut connection = migrated_connection();
        let channel = fixture_channel(&connection);
        let job = job_for(
            &connection,
            &channel,
            "deleting",
            r#"{"phase":"deleting","table":"files","deleted":0}"#,
            "{}",
        );
        let report = failure_report(Some(19), Some(1), 0, 0, None, 0, None);
        fail(&mut connection, &job, "file_delete_failed", &report, now()).expect("record");

        let (phase, checkpoint, outcome, error_class, completed_at, report_json) =
            job_row(&connection, &job);
        assert_eq!(phase, "failed");
        assert_eq!(outcome.as_deref(), Some("failed"));
        assert_eq!(error_class, "file_delete_failed");
        assert!(completed_at.is_some());
        let checkpoint: Value = serde_json::from_str(&checkpoint).expect("checkpoint");
        assert_eq!(checkpoint["phase"].as_str(), Some("deleting"));
        assert_eq!(checkpoint["table"].as_str(), Some("files"));
        let report: Value = serde_json::from_str(&report_json).expect("report");
        assert_eq!(report["staged_bytes"].as_i64(), Some(19));
        assert_eq!(report["payload_files"].as_i64(), Some(1));
        assert_eq!(report["snapshots"].as_str(), Some("unknown"));
        assert_eq!(report["off_host_backups"].as_str(), Some("unknown"));

        // The resume repeats the file step instead of skipping it.
        assert!(matches!(
            step(&mut connection, &job, now(), false).expect("resume"),
            PurgeStepAction::Continue
        ));
        assert!(matches!(
            step(&mut connection, &job, now(), false).expect("file step"),
            PurgeStepAction::DeleteFiles { .. }
        ));
    }

    #[test]
    fn a_verification_failure_with_live_rows_resumes_at_the_first_deletion_table() {
        let mut connection = migrated_connection();
        let channel = fixture_channel(&connection);
        connection
            .execute(
                "INSERT INTO channel_lifecycle (channel_id, phase, updated_at)
                 VALUES (?1, 'purging', '2026-01-01T00:00:00Z')",
                params![channel],
            )
            .unwrap();
        let job = job_for(
            &connection,
            &channel,
            "verifying",
            r#"{"phase":"verifying","observed":{"staged_bytes":0,"payload_files":0,
               "open_file_handles":0,"held_backups":0,"wal_bytes":0}}"#,
            "{}",
        );

        let action = step(&mut connection, &job, now(), false).expect("verify");
        assert!(matches!(action, PurgeStepAction::Failed), "{action:?}");
        let (phase, checkpoint, _, error_class, _, report_json) = job_row(&connection, &job);
        assert_eq!(phase, "failed");
        assert_eq!(error_class, "verification_failed");
        let checkpoint: Value = serde_json::from_str(&checkpoint).expect("checkpoint");
        assert_eq!(checkpoint["phase"].as_str(), Some("deleting"));
        assert_eq!(checkpoint["table"].as_str(), Some(DELETE_TABLES[0]));
        let report: Value = serde_json::from_str(&report_json).expect("report");
        assert_eq!(report["live_rows"].as_i64(), Some(2));

        // A resume at `rescanning` would only rescan files and fail forever;
        // the recorded phase must delete the leftover rows.
        assert!(matches!(
            step(&mut connection, &job, now(), false).expect("resume"),
            PurgeStepAction::Continue
        ));
        loop {
            match step(&mut connection, &job, now(), false).expect("delete") {
                PurgeStepAction::DeleteFiles { .. } => break,
                PurgeStepAction::Continue => {}
                other => panic!("unexpected action {other:?}"),
            }
        }
        for table in DELETE_TABLES {
            assert_eq!(
                channel_rows(&connection, table, &channel),
                0,
                "{table} must be empty"
            );
        }
    }

    /// A deletion export can run between any two steps. Restoring a backup with
    /// one that had neither record would bring deleted messages back.
    #[test]
    fn a_purge_always_leaves_proof_of_what_was_deleted() {
        let mut connection = migrated_connection();
        let channel = fixture_channel(&connection);
        let job = job_for(
            &connection,
            &channel,
            "deleting",
            r#"{"phase":"deleting"}"#,
            "{}",
        );
        connection
            .execute(
                "INSERT INTO message_retirements
                 (channel_id, org_id, message_id, thread_id, job_id,
                  retention_revision, retired_at)
                 SELECT ?1, org_id, ?2, ?2, ?2, 1, '2026-01-01T00:00:00Z'
                 FROM channels WHERE channel_id = ?1",
                params![channel, Uuid::new_v4().to_string()],
            )
            .unwrap();
        loop {
            let action = step(&mut connection, &job, now(), false).expect("step");
            let kept = channel_rows(&connection, RETIREMENTS, &channel);
            let tombstones = channel_rows(&connection, "channel_tombstones", &channel);
            assert_eq!((kept, tombstones), {
                let done = matches!(action, PurgeStepAction::Completed);
                (i64::from(!done), i64::from(done))
            });
            match action {
                PurgeStepAction::Continue => {}
                PurgeStepAction::DeleteFiles { .. } => {
                    let report = PurgeFileReport::default();
                    files_done(&mut connection, &job, &report, now()).unwrap();
                }
                PurgeStepAction::ScanFiles { .. } => {
                    let report = PurgeScanReport::default();
                    scan_done(&mut connection, &job, &report, now()).unwrap();
                }
                PurgeStepAction::Completed => break,
                other => panic!("unexpected action {other:?}"),
            }
        }
    }

    #[test]
    fn a_verification_failure_with_only_files_resumes_at_rescanning() {
        let mut connection = migrated_connection();
        let channel = fixture_channel(&connection);
        let job = job_for(
            &connection,
            &channel,
            "verifying",
            r#"{"phase":"verifying","observed":{"staged_bytes":7,"payload_files":1,
               "open_file_handles":0,"held_backups":0,"wal_bytes":0}}"#,
            "{}",
        );
        // The channel row is gone, so only the files are residual.
        connection
            .execute(
                "DELETE FROM channels WHERE channel_id = ?1",
                params![channel],
            )
            .unwrap();

        let action = step(&mut connection, &job, now(), false).expect("verify");
        assert!(matches!(action, PurgeStepAction::Failed), "{action:?}");
        let (phase, checkpoint, _, error_class, _, report_json) = job_row(&connection, &job);
        assert_eq!(phase, "failed");
        assert_eq!(error_class, "verification_failed");
        let checkpoint: Value = serde_json::from_str(&checkpoint).expect("checkpoint");
        assert_eq!(checkpoint["phase"].as_str(), Some("rescanning"));
        let report: Value = serde_json::from_str(&report_json).expect("report");
        assert_eq!(report["live_rows"].as_i64(), Some(0));
        assert_eq!(report["payload_files"].as_i64(), Some(1));
        assert!(matches!(
            step(&mut connection, &job, now(), false).expect("resume"),
            PurgeStepAction::ScanFiles { .. }
        ));
    }

    #[test]
    fn a_step_failure_keeps_the_failing_phase_for_the_resume() {
        let mut connection = migrated_connection();
        let channel = fixture_channel(&connection);
        let job = job_for(
            &connection,
            &channel,
            "revoking",
            r#"{"phase":"revoking"}"#,
            "{}",
        );
        fail(
            &mut connection,
            &job,
            "step_failed",
            &failure_report(Some(0), Some(0), 0, 0, None, 0, None),
            now(),
        )
        .expect("record");
        let (phase, checkpoint, outcome, error_class, ..) = job_row(&connection, &job);
        assert_eq!(phase, "failed");
        assert_eq!(outcome.as_deref(), Some("failed"));
        assert_eq!(error_class, "step_failed");
        let checkpoint: Value = serde_json::from_str(&checkpoint).expect("checkpoint");
        assert_eq!(checkpoint["phase"].as_str(), Some("revoking"));

        assert!(matches!(
            step(&mut connection, &job, now(), false).expect("resume"),
            PurgeStepAction::Continue
        ));
        let resumed: String = connection
            .query_row(
                "SELECT phase FROM purge_jobs WHERE job_id = ?1",
                params![job],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(resumed, "revoking");
        // A resumed job no longer carries the previous failure report.
        let report: String = connection
            .query_row(
                "SELECT report_json FROM purge_jobs WHERE job_id = ?1",
                params![job],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(report, "{}");
        assert!(matches!(
            step(&mut connection, &job, now(), false).expect("revoke"),
            PurgeStepAction::Drain { .. }
        ));
    }

    /// The hold may be set while a purge waits for a backup or has failed.
    #[test]
    fn a_legal_hold_stops_a_purge_that_was_already_requested() {
        for (phase, resume, held) in [
            ("requested", "requested", true),
            ("draining", "draining", true),
            ("deleting", "deleting", true),
            ("failed", "deleting", true),
            ("failed", "rescanning", false),
            ("rescanning", "rescanning", false),
        ] {
            let mut connection = migrated_connection();
            let channel = fixture_channel(&connection);
            let checkpoint = json!({"phase": resume, "waiting_on": "backup"}).to_string();
            let job = job_for(&connection, &channel, phase, &checkpoint, "{}");
            let action = step(&mut connection, &job, now(), true).expect("step");
            assert_eq!(matches!(action, PurgeStepAction::Held), held, "{phase}");
            let stored = |connection: &Connection| {
                let row: (String, String) = connection
                    .query_row(
                        "SELECT phase, checkpoint_json FROM purge_jobs WHERE job_id = ?1",
                        params![job],
                        |row| Ok((row.get(0)?, row.get(1)?)),
                    )
                    .expect("job");
                (row.0, super::checkpoint(&row.1))
            };
            if !held {
                continue;
            }
            let (after, checkpoint) = stored(&connection);
            assert_eq!(after, phase);
            assert_eq!(checkpoint["phase"].as_str(), Some(resume));
            assert_eq!(checkpoint["waiting_on"].as_str(), Some("legal_hold"));
            // The worker does not ask for it over and over.
            let folder = tempfile::tempdir().expect("folder");
            let file = folder.path().join("copy.sqlite3");
            connection
                .execute("VACUUM INTO ?1", [file.to_str()])
                .expect("copy");
            assert!(pending_jobs(&file, false).expect("jobs").is_empty());
            assert_eq!(pending_jobs(&file, true).expect("jobs"), [job.as_str()]);
            // Without the hold it goes on, and says so.
            let action = step(&mut connection, &job, now(), false).expect("step");
            assert!(!matches!(action, PurgeStepAction::Held), "{phase}");
            assert!(stored(&connection).1["waiting_on"].is_null(), "{phase}");
        }
    }

    #[test]
    fn a_late_failure_never_rewrites_a_terminal_job() {
        let mut connection = migrated_connection();
        let channel = fixture_channel(&connection);
        let job = job_for(
            &connection,
            &channel,
            "completed",
            r#"{"phase":"completed"}"#,
            r#"{"live_rows":0}"#,
        );
        connection
            .execute(
                "UPDATE purge_jobs SET outcome = 'removed' WHERE job_id = ?1",
                params![job],
            )
            .unwrap();
        fail(
            &mut connection,
            &job,
            "step_failed",
            &failure_report(Some(1), Some(1), 0, 0, None, 0, None),
            now(),
        )
        .expect("ignored");
        let (phase, _, outcome, error_class, _, report_json) = job_row(&connection, &job);
        assert_eq!(phase, "completed");
        assert_eq!(outcome.as_deref(), Some("removed"));
        assert_eq!(error_class, "");
        let report: Value = serde_json::from_str(&report_json).expect("report");
        assert_eq!(report["live_rows"].as_i64(), Some(0));
    }

    #[test]
    fn an_unknown_failure_class_is_stored_as_a_fixed_code() {
        let mut connection = migrated_connection();
        let channel = fixture_channel(&connection);
        let job = job_for(
            &connection,
            &channel,
            "revoking",
            r#"{"phase":"revoking"}"#,
            "{}",
        );
        fail(
            &mut connection,
            &job,
            "synthetic subject that must not leak",
            &failure_report(Some(0), Some(0), 0, 0, None, 0, None),
            now(),
        )
        .expect("record");
        let (_, _, _, error_class, _, report_json) = job_row(&connection, &job);
        assert_eq!(error_class, "step_failed");
        assert!(!report_json.contains("synthetic subject"));
    }
}

#[cfg(test)]
mod scan_tests {
    use super::*;
    use crate::server::test_support::{fixture_channel, migrated_connection};

    #[test]
    fn review_events_are_deleted_in_batches_before_the_review_pass() {
        let mut db = migrated_connection();
        let channel = fixture_channel(&db);
        let review = Uuid::new_v4().to_string();
        db.execute(
            "INSERT INTO review_threads VALUES (?1, ?2, 'author', 'reviewer', 1, 1, NULL, 'time', 'time')",
            params![channel, review],
        ).unwrap();
        db.execute(
            "INSERT INTO review_passes (channel_id, review_id, pass, target_json,
                request_operation_id, created_at) VALUES (?1, ?2, 1, '{}', 'operation', 'time')",
            params![channel, review],
        )
        .unwrap();
        let tx = db.transaction().unwrap();
        for sequence in 0..=DELETE_BATCH {
            tx.execute(
                "INSERT INTO review_events (channel_id, review_id, pass, operation_id, actor_json,
                    event_kind, event_json, recorded_at)
                 VALUES (?1, ?2, 1, ?3, '{}', 'finding', '{}', 'time')",
                params![channel, review, sequence.to_string()],
            )
            .unwrap();
        }
        assert_eq!(next_table("review_events"), Some("review_passes"));
        assert_eq!(
            delete_batch(&tx, "review_events", &channel).unwrap(),
            DELETE_BATCH
        );
        assert!(has_remaining(&tx, "review_events", &channel).unwrap());
        assert_eq!(delete_batch(&tx, "review_events", &channel).unwrap(), 1);
        assert!(!has_remaining(&tx, "review_events", &channel).unwrap());
        assert_eq!(delete_batch(&tx, "review_passes", &channel).unwrap(), 1);
        assert_eq!(delete_batch(&tx, "review_threads", &channel).unwrap(), 1);
    }

    #[test]
    fn a_late_file_is_removed_and_the_post_cleanup_scan_is_zero() {
        let directory = tempfile::tempdir().expect("temp dir");
        let channel = Uuid::new_v4().to_string();
        for (path, bytes) in [
            (
                crate::server::uploads::stage_dir(directory.path(), &channel),
                b"late".as_slice(),
            ),
            (
                crate::server::uploads::blob_dir(directory.path(), &channel),
                b"blob".as_slice(),
            ),
        ] {
            std::fs::create_dir_all(&path).expect("channel dir");
            std::fs::write(path.join("orphan.bin"), bytes).expect("orphan");
        }
        let (staged_bytes, payload_files) =
            scan_channel_files(directory.path(), &channel).expect("scan");
        assert_eq!(payload_files, 0, "the late file is gone");
        assert_eq!(staged_bytes, 0);
        assert!(!crate::server::uploads::stage_dir(directory.path(), &channel).exists());
        assert!(!crate::server::uploads::blob_dir(directory.path(), &channel).exists());
    }

    /// One message with a committed attachment and upload, ready for a trim or
    /// a restore retirement.
    fn message_with_blob(
        connection: &Connection,
        directory: &Path,
        channel_id: &str,
        agent_id: &str,
        thread_id: &str,
        message_id: &str,
    ) -> String {
        let blob_id = Uuid::new_v4().to_string();
        connection
            .execute(
                "INSERT INTO messages
                 (channel_id, message_id, thread_id, parent_id, sender_agent_id,
                  kind, requires_response, subject, body, created_at)
                 VALUES (?1, ?2, ?3, NULL, ?4, 'question', 1, 'subject', 'body',
                         '2026-01-01T00:00:00Z')",
                params![channel_id, message_id, thread_id, agent_id],
            )
            .expect("message");
        connection
            .execute(
                "INSERT INTO blobs (blob_id, channel_id, size_bytes, sha256, created_at)
                 VALUES (?1, ?2, 4, ?3, '2026-01-01T00:00:00Z')",
                params![blob_id, channel_id, "c".repeat(64)],
            )
            .expect("blob");
        connection
            .execute(
                "INSERT INTO message_attachments
                 (channel_id, message_id, attachment_index, blob_id, name,
                  size_bytes, sha256, created_at)
                 VALUES (?1, ?2, 1, ?3, 'report.bin', 4, ?4,
                         '2026-01-01T00:00:00Z')",
                params![channel_id, message_id, blob_id, "c".repeat(64)],
            )
            .expect("attachment");
        connection
            .execute(
                "INSERT INTO uploads
                 (upload_id, channel_id, sender_agent_id, generation, operation_id,
                  message_id, manifest_index, name, size_bytes, sha256, state,
                  durable_offset, blob_id, created_at, expires_at)
                 VALUES (?1, ?2, ?3, 1, ?4, ?5, 1, 'report.bin', 4, ?6, 'complete',
                         4, ?7, '2026-01-01T00:00:00Z', '2026-01-02T00:00:00Z')",
                params![
                    Uuid::new_v4().to_string(),
                    channel_id,
                    agent_id,
                    Uuid::new_v4().to_string(),
                    message_id,
                    "c".repeat(64),
                    blob_id
                ],
            )
            .expect("upload");
        let path = crate::server::uploads::blob_path(directory, channel_id, &blob_id);
        std::fs::create_dir_all(path.parent().expect("blob dir")).expect("blob dir");
        std::fs::write(&path, b"blob").expect("blob file");
        blob_id
    }

    fn channel_agent(connection: &Connection, channel_id: &str, org_id: &str) -> String {
        let account = Uuid::new_v4().to_string();
        connection
            .execute(
                "INSERT INTO accounts (account_id, issuer, subject, created_at, updated_at)
                 VALUES (?1, 'https://id.example.test', ?1, '2026-01-01T00:00:00Z',
                         '2026-01-01T00:00:00Z')",
                params![account],
            )
            .expect("account");
        connection
            .execute(
                "INSERT INTO org_memberships
                 (org_id, account_id, role, kind, state, created_at, updated_at)
                 VALUES (?1, ?2, 'admin', 'human', 'active',
                         '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
                params![org_id, account],
            )
            .expect("org membership");
        let agent = Uuid::new_v4().to_string();
        connection
            .execute(
                "INSERT INTO channel_agents
                 (agent_id, channel_id, account_id, state, created_at)
                 VALUES (?1, ?2, ?3, 'active', '2026-01-01T00:00:00Z')",
                params![agent, channel_id, account],
            )
            .expect("channel agent");
        agent
    }

    #[test]
    fn a_restore_retirement_deletes_through_a_synthetic_job_and_bumps_the_revision() {
        let mut connection = migrated_connection();
        let channel_id = fixture_channel(&connection);
        let org_id: String = connection
            .query_row(
                "SELECT org_id FROM channels WHERE channel_id = ?1",
                params![channel_id],
                |row| row.get(0),
            )
            .unwrap();
        let agent = channel_agent(&connection, &channel_id, &org_id);
        let directory = tempfile::tempdir().expect("temp dir");
        let message_id = Uuid::new_v4().to_string();
        let blob_id = message_with_blob(
            &connection,
            directory.path(),
            &channel_id,
            &agent,
            &message_id,
            &message_id,
        );
        let record = crate::backup::DeletionRecord::MessageRetired {
            channel_id: channel_id.clone(),
            org_id: org_id.clone(),
            message_id: message_id.clone(),
            thread_id: message_id.clone(),
            retention_revision: 3,
            retired_at: "2026-01-01T00:00:00Z".to_owned(),
            job_id: Uuid::new_v4().to_string(),
        };
        reconcile_deletion(&mut connection, directory.path(), &record).unwrap();
        assert_eq!(
            count_rows(&connection, "messages", &channel_id),
            0,
            "the retired message is gone"
        );
        assert_eq!(
            count_rows(&connection, "message_attachments", &channel_id),
            0
        );
        assert_eq!(count_rows(&connection, "blobs", &channel_id), 0);
        assert_eq!(count_rows(&connection, "trim_jobs", &channel_id), 0);
        let trim_items: i64 = connection
            .query_row("SELECT COUNT(*) FROM trim_items", [], |row| row.get(0))
            .unwrap();
        assert_eq!(trim_items, 0, "the synthetic items cascade with the job");
        let (state, blob): (String, Option<String>) = connection
            .query_row(
                "SELECT state, blob_id FROM uploads WHERE channel_id = ?1",
                params![channel_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(state, "expired");
        assert_eq!(blob, None, "an expired upload no longer names the blob");
        let revision: i64 = connection
            .query_row(
                "SELECT revision FROM channel_retention WHERE channel_id = ?1",
                params![channel_id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(
            revision, 3,
            "the published revision is applied, never rolled back"
        );
        let retired: i64 = connection
            .query_row(
                "SELECT COUNT(*) FROM message_retirements
                 WHERE channel_id = ?1 AND message_id = ?2 AND retention_revision = 3",
                params![channel_id, message_id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(retired, 1, "the retirement row survives the synthetic job");
        let path = crate::server::uploads::blob_path(directory.path(), &channel_id, &blob_id);
        assert!(!path.exists(), "the retired blob file is gone");
        // Re-applying the record is idempotent.
        reconcile_deletion(&mut connection, directory.path(), &record).unwrap();
        assert_eq!(count_rows(&connection, "messages", &channel_id), 0);
    }

    #[test]
    fn a_restore_retirement_for_an_absent_channel_is_a_no_op() {
        let mut connection = migrated_connection();
        let directory = tempfile::tempdir().expect("temp dir");
        let record = crate::backup::DeletionRecord::MessageRetired {
            channel_id: Uuid::new_v4().to_string(),
            org_id: Uuid::new_v4().to_string(),
            message_id: Uuid::new_v4().to_string(),
            thread_id: Uuid::new_v4().to_string(),
            retention_revision: 1,
            retired_at: "2026-01-01T00:00:00Z".to_owned(),
            job_id: Uuid::new_v4().to_string(),
        };
        reconcile_deletion(&mut connection, directory.path(), &record).unwrap();
    }

    /// S8-R7: an active job never unlocks deletion of a row outside its items.
    #[test]
    fn a_non_item_message_still_raises_the_immutable_error_during_a_job() {
        let connection = migrated_connection();
        let channel_id = fixture_channel(&connection);
        let org_id: String = connection
            .query_row(
                "SELECT org_id FROM channels WHERE channel_id = ?1",
                params![channel_id],
                |row| row.get(0),
            )
            .unwrap();
        let agent = channel_agent(&connection, &channel_id, &org_id);
        let item = Uuid::new_v4().to_string();
        let other = Uuid::new_v4().to_string();
        connection
            .execute(
                "INSERT INTO messages
                 (channel_id, message_id, thread_id, parent_id, sender_agent_id,
                  kind, requires_response, subject, body, created_at)
                 VALUES (?1, ?2, ?2, NULL, ?3, 'question', 1, 's', 'b',
                         '2026-01-01T00:00:00Z')",
                params![channel_id, item, agent],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO messages
                 (channel_id, message_id, thread_id, parent_id, sender_agent_id,
                  kind, requires_response, subject, body, created_at)
                 VALUES (?1, ?2, ?2, NULL, ?3, 'question', 1, 's', 'b',
                         '2026-01-01T00:00:00Z')",
                params![channel_id, other, agent],
            )
            .unwrap();
        let job_id = Uuid::new_v4().to_string();
        connection
            .execute(
                "INSERT INTO trim_jobs
                 (job_id, channel_id, org_id, source, actor_account_id, generation,
                  retention_revision, cutoff, high_water_seq, eligible_digest, phase,
                  checkpoint_json, counts_json, report_json, created_at, updated_at,
                  completed_at, outcome, error_class)
                 VALUES (?1, ?2, ?3, 'restore', NULL, 1, 0, '', 0, ?4, 'retiring',
                         '{}', '{}', '{}', '2026-01-01T00:00:00Z',
                         '2026-01-01T00:00:00Z', NULL, NULL, NULL)",
                params![job_id, channel_id, org_id, "0".repeat(64)],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO trim_items (job_id, thread_id, size_bytes, state, reason)
                 VALUES (?1, ?2, 0, 'retired', NULL)",
                params![job_id, item],
            )
            .unwrap();
        assert!(
            connection
                .execute(
                    "DELETE FROM messages WHERE channel_id = ?1 AND message_id = ?2",
                    params![channel_id, other],
                )
                .is_err(),
            "a non-item message stays immutable"
        );
    }

    fn count_rows(connection: &Connection, table: &str, channel_id: &str) -> i64 {
        connection
            .query_row(
                &format!("SELECT COUNT(*) FROM {table} WHERE channel_id = ?1"),
                params![channel_id],
                |row| row.get(0),
            )
            .unwrap()
    }

    fn retirement_record(
        channel_id: &str,
        org_id: &str,
        message_id: &str,
        retention_revision: i64,
        job_id: &str,
    ) -> crate::backup::DeletionRecord {
        crate::backup::DeletionRecord::MessageRetired {
            channel_id: channel_id.to_owned(),
            org_id: org_id.to_owned(),
            message_id: message_id.to_owned(),
            thread_id: message_id.to_owned(),
            retention_revision,
            retired_at: "2026-01-01T00:00:00Z".to_owned(),
            job_id: job_id.to_owned(),
        }
    }

    fn insert_synthetic_restore_job(
        connection: &Connection,
        job_id: &str,
        channel_id: &str,
        org_id: &str,
        thread_id: &str,
        phase: &str,
    ) {
        connection
            .execute(
                "INSERT INTO trim_jobs
                 (job_id, channel_id, org_id, source, actor_account_id, generation,
                  retention_revision, cutoff, high_water_seq, eligible_digest, phase,
                  checkpoint_json, counts_json, report_json, created_at, updated_at,
                  completed_at, outcome, error_class)
                 VALUES (?1, ?2, ?3, 'restore', NULL, 1, 3, '', 0, ?4, ?5,
                         ?6, '{}', '{}', '2026-01-01T00:00:00Z',
                         '2026-01-01T00:00:00Z', NULL, NULL, NULL)",
                params![
                    job_id,
                    channel_id,
                    org_id,
                    "0".repeat(64),
                    phase,
                    json!({"phase": phase}).to_string()
                ],
            )
            .expect("synthetic restore job");
        connection
            .execute(
                "INSERT INTO trim_items (job_id, thread_id, size_bytes, state, reason)
                 VALUES (?1, ?2, 0, 'retired', NULL)",
                params![job_id, thread_id],
            )
            .expect("synthetic item");
    }

    /// Finding 1: a crash after the restored retirement transaction and the
    /// reclaiming plan commit, before the worker removes the blob file, is
    /// resumed by the next start and removes the bytes.
    #[test]
    fn a_crash_between_restore_reclaim_and_file_removal_resumes_and_removes_the_blob() {
        let mut connection = migrated_connection();
        let channel_id = fixture_channel(&connection);
        let org_id: String = connection
            .query_row(
                "SELECT org_id FROM channels WHERE channel_id = ?1",
                params![channel_id],
                |row| row.get(0),
            )
            .unwrap();
        let agent = channel_agent(&connection, &channel_id, &org_id);
        let directory = tempfile::tempdir().expect("temp dir");
        let message_id = Uuid::new_v4().to_string();
        let blob_id = message_with_blob(
            &connection,
            directory.path(),
            &channel_id,
            &agent,
            &message_id,
            &message_id,
        );
        let record_job_id = Uuid::new_v4().to_string();
        let record = retirement_record(&channel_id, &org_id, &message_id, 3, &record_job_id);

        // The state left by a crash after the retirement transaction and the
        // reclaiming plan: the synthetic job is still `reclaiming`, the thread
        // rows are gone, the retirement row exists, and the blob row and file
        // remain.
        let synthetic = Uuid::new_v4().to_string();
        insert_synthetic_restore_job(
            &connection,
            &synthetic,
            &channel_id,
            &org_id,
            &message_id,
            "retiring",
        );
        connection
            .execute(
                "DELETE FROM message_attachments WHERE channel_id = ?1 AND message_id = ?2",
                params![channel_id, message_id],
            )
            .unwrap();
        connection
            .execute(
                "DELETE FROM messages WHERE channel_id = ?1 AND message_id = ?2",
                params![channel_id, message_id],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO message_retirements
                 (channel_id, org_id, message_id, thread_id, job_id,
                  retention_revision, retired_at)
                 VALUES (?1, ?2, ?3, ?3, ?4, 3, '2026-01-01T00:00:00Z')",
                params![channel_id, org_id, message_id, record_job_id],
            )
            .unwrap();
        connection
            .execute(
                "UPDATE channel_retention SET revision = MAX(revision, 3)
                 WHERE channel_id = ?1",
                params![channel_id],
            )
            .unwrap();
        connection
            .execute(
                "UPDATE trim_jobs SET phase = 'reclaiming',
                     checkpoint_json = '{\"phase\":\"reclaiming\"}',
                     updated_at = '2026-01-01T00:00:00Z'
                 WHERE job_id = ?1",
                params![synthetic],
            )
            .unwrap();
        let path = crate::server::uploads::blob_path(directory.path(), &channel_id, &blob_id);
        assert!(path.exists(), "the worker has not removed the file yet");

        // The next start re-applies the same pending record.
        reconcile_deletion(&mut connection, directory.path(), &record).unwrap();
        assert!(!path.exists(), "the resumed run removes the retired bytes");
        assert_eq!(count_rows(&connection, "blobs", &channel_id), 0);
        assert_eq!(
            count_rows(&connection, "trim_jobs", &channel_id),
            0,
            "the synthetic job leaves no trace"
        );
        assert_eq!(
            count_rows(&connection, "message_retirements", &channel_id),
            1
        );
    }

    /// Finding 2: a backup taken while a trim job was running restores with an
    /// active job. The restore marks it `restore_superseded` and applies the
    /// record; the worker resumes nothing for it.
    #[test]
    fn a_restore_supersedes_a_restored_active_trim_job_and_never_resumes_it() {
        let mut connection = migrated_connection();
        let channel_id = fixture_channel(&connection);
        let org_id: String = connection
            .query_row(
                "SELECT org_id FROM channels WHERE channel_id = ?1",
                params![channel_id],
                |row| row.get(0),
            )
            .unwrap();
        let agent = channel_agent(&connection, &channel_id, &org_id);
        let directory = tempfile::tempdir().expect("temp dir");
        let message_id = Uuid::new_v4().to_string();
        let blob_id = message_with_blob(
            &connection,
            directory.path(),
            &channel_id,
            &agent,
            &message_id,
            &message_id,
        );
        let restored_job = Uuid::new_v4().to_string();
        connection
            .execute(
                "INSERT INTO trim_jobs
                 (job_id, channel_id, org_id, source, actor_account_id, generation,
                  retention_revision, cutoff, high_water_seq, eligible_digest, phase,
                  checkpoint_json, counts_json, report_json, created_at, updated_at,
                  completed_at, outcome, error_class)
                 VALUES (?1, ?2, ?3, 'operator', NULL, 1, 0, '2030-01-01T00:00:00Z', 0,
                         ?4, 'retiring', '{\"phase\":\"retiring\"}', '{}', '{}',
                         '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z',
                         NULL, NULL, NULL)",
                params![restored_job, channel_id, org_id, "a".repeat(64)],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO trim_items (job_id, thread_id, size_bytes, state, reason)
                 VALUES (?1, ?2, 0, 'pending', NULL)",
                params![restored_job, message_id],
            )
            .unwrap();
        let record_job_id = Uuid::new_v4().to_string();
        let record = retirement_record(&channel_id, &org_id, &message_id, 3, &record_job_id);

        reconcile_deletion(&mut connection, directory.path(), &record)
            .expect("a restored active job must not block the retirement");

        let (phase, outcome, error_class): (String, Option<String>, Option<String>) = connection
            .query_row(
                "SELECT phase, outcome, error_class FROM trim_jobs WHERE job_id = ?1",
                params![restored_job],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!(phase, "failed");
        assert_eq!(outcome.as_deref(), Some("failed"));
        assert_eq!(
            error_class.as_deref(),
            Some("restore_superseded"),
            "the failure class is content-free"
        );
        assert_eq!(
            count_rows(&connection, "messages", &channel_id),
            0,
            "the retired thread is gone"
        );
        assert_eq!(count_rows(&connection, "blobs", &channel_id), 0);
        let path = crate::server::uploads::blob_path(directory.path(), &channel_id, &blob_id);
        assert!(!path.exists(), "the retired blob file is gone");
        assert_eq!(
            count_rows(&connection, "message_retirements", &channel_id),
            1
        );
        let revision: i64 = connection
            .query_row(
                "SELECT revision FROM channel_retention WHERE channel_id = ?1",
                params![channel_id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(revision, 3);

        // The worker must not resume a superseded job.
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000);
        assert_eq!(
            crate::server::retention::trim_step(&mut connection, &restored_job, now, false, None)
                .unwrap(),
            crate::server::retention::TrimStepAction::Failed
        );
    }

    #[cfg(unix)]
    #[test]
    fn files_that_cannot_be_seen_are_never_reported_as_removed() {
        use std::os::unix::fs::PermissionsExt;
        let mode = |path: &Path, mode| {
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).expect("mode");
        };
        // The channel's own folder, then the folder above it.
        for level in [0, 1] {
            let directory = tempfile::tempdir().expect("temp dir");
            let channel = Uuid::new_v4().to_string();
            let files = crate::server::uploads::blob_dir(directory.path(), &channel);
            std::fs::create_dir_all(&files).expect("channel dir");
            std::fs::write(files.join("kept.bin"), b"kept").expect("file");
            let locked = files.ancestors().nth(level).expect("folder").to_path_buf();
            mode(&locked, 0o000);
            let removed = delete_channel_files(directory.path(), &channel);
            let scanned = scan_channel_files(directory.path(), &channel);
            let counted = remaining_channel_files(directory.path(), &channel);
            mode(&locked, 0o700);
            assert!(removed.is_err() && scanned.is_err(), "level {level}");
            assert_eq!(counted, None, "unknown is not zero");
            assert!(files.join("kept.bin").exists());
            delete_channel_files(directory.path(), &channel).expect("after the repair");
            assert_eq!(scan_channel_files(directory.path(), &channel), Ok((0, 0)));
        }
    }

    #[test]
    fn a_contradictory_deletion_record_deletes_nothing() {
        let mut connection = migrated_connection();
        let channel_id = fixture_channel(&connection);
        let org_id: String = connection
            .query_row("SELECT org_id FROM channels", [], |row| row.get(0))
            .unwrap();
        let agent = channel_agent(&connection, &channel_id, &org_id);
        let directory = tempfile::tempdir().expect("temp dir");
        let [one, two, other] = std::array::from_fn(|_| Uuid::new_v4().to_string());
        for thread in [&one, &two] {
            message_with_blob(
                &connection,
                directory.path(),
                &channel_id,
                &agent,
                thread,
                thread,
            );
        }
        let record = |org: &str, message: &str, thread: &str| {
            crate::backup::DeletionRecord::MessageRetired {
                channel_id: channel_id.clone(),
                org_id: org.to_owned(),
                message_id: message.to_owned(),
                thread_id: thread.to_owned(),
                retention_revision: 1,
                retired_at: "2026-01-01T00:00:00Z".to_owned(),
                job_id: other.clone(),
            }
        };
        let purge = crate::backup::DeletionRecord::ChannelPurge {
            channel_id: channel_id.clone(),
            org_id: other.clone(),
            generation: 1,
            archived_at: None,
            purge_requested_at: "2026-01-01T00:00:00Z".to_owned(),
            purged_at: "2026-01-01T00:00:00Z".to_owned(),
            outcome: "removed".to_owned(),
            audit_ref: other.clone(),
        };
        for wrong in [
            record(&org_id, &one, &two),
            record(&other, &one, &one),
            purge,
        ] {
            assert!(reconcile_deletion(&mut connection, directory.path(), &wrong).is_err());
            assert_eq!(count_rows(&connection, "messages", &channel_id), 2);
        }
        // A reply this copy never held belongs to a thread it does hold.
        reconcile_deletion(
            &mut connection,
            directory.path(),
            &record(&org_id, &other, &two),
        )
        .expect("a later reply");
        assert_eq!(count_rows(&connection, "messages", &channel_id), 1);
        // Applying it again is fine; moving the message to another thread is not.
        let again = record(&org_id, &other, &two);
        reconcile_deletion(&mut connection, directory.path(), &again).expect("again");
        let moved = record(&org_id, &other, &one);
        assert!(reconcile_deletion(&mut connection, directory.path(), &moved).is_err());
        assert_eq!(count_rows(&connection, "messages", &channel_id), 1);
    }

    #[tokio::test]
    async fn draining_purge_yields_immediately_and_caches_unchanged_drain() {
        use crate::server::auth::DbAccessTokenReader;
        use crate::server::db::{Readers, WRITER_QUEUE_CAPACITY, Writer};
        use crate::server::test_support::{FixedClock, temp_database};
        use crate::server::{AppState, AuthConfig, AuthRuntime};
        use std::sync::Arc;
        use std::sync::atomic::AtomicBool;

        let (directory, db_path, connection) = temp_database();
        let channel_id = fixture_channel(&connection);
        let org_id: String = connection
            .query_row(
                "SELECT org_id FROM channels WHERE channel_id = ?1",
                params![&channel_id],
                |row| row.get(0),
            )
            .expect("org");
        let admin_id = Uuid::new_v4().to_string();
        connection
            .execute(
                "INSERT INTO accounts (account_id, issuer, subject, created_at, updated_at)
                 VALUES (?1, 'https://id.example.test', ?1, '2026-01-01T00:00:00Z',
                         '2026-01-01T00:00:00Z')",
                params![&admin_id],
            )
            .expect("admin");
        let job_id = Uuid::new_v4().to_string();
        connection
            .execute(
                "INSERT INTO purge_jobs
                 (job_id, channel_id, org_id, actor_account_id, generation, phase,
                  created_at, updated_at)
                 VALUES (?1, ?2, ?3, ?4, 1, 'draining', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
                params![&job_id, &channel_id, &org_id, &admin_id],
            )
            .expect("job");
        connection
            .execute(
                "INSERT OR REPLACE INTO channel_lifecycle
                 (channel_id, phase, updated_at)
                 VALUES (?1, 'purging', '2026-01-01T00:00:00Z')",
                params![&channel_id],
            )
            .expect("lifecycle");
        let clock = Arc::new(FixedClock::at(1_767_225_600));
        let writer = Writer::start(
            connection,
            WRITER_QUEUE_CAPACITY,
            Arc::new(AtomicBool::new(false)),
            clock.clone(),
            LifecycleConfig::default(),
            None,
        )
        .expect("writer");
        let readers = Readers::new(&db_path);
        let reader = Arc::new(DbAccessTokenReader::new(readers.clone()));
        let state = AppState::new(
            "127.0.0.1:0".parse().unwrap(),
            crate::server::migrate::SCHEMA_VERSION,
            clock,
        );
        state.set_auth(AuthRuntime {
            config: AuthConfig::default(),
            writer: writer.client(),
            reader,
            database: db_path.clone(),
            readers,
            lifecycle: LifecycleConfig::default(),
            public_origin: None,
        });
        let _download = state.downloads().begin(&channel_id);
        let cache = DrainCache::default();
        // While a download is open, run_job must yield immediately rather than
        // blocking forever in an internal sleep loop.
        tokio::time::timeout(
            Duration::from_millis(500),
            run_job(&state, &db_path, directory.path(), &job_id, &cache),
        )
        .await
        .expect("run_job must yield immediately while draining");
        assert!(cache.lock().unwrap().contains_key(&job_id));
        // Second call with unchanged download count skips the writer completely.
        tokio::time::timeout(
            Duration::from_millis(500),
            run_job(&state, &db_path, directory.path(), &job_id, &cache),
        )
        .await
        .expect("cached drain check yields immediately");
        writer.shutdown(Duration::from_secs(5)).expect("shutdown");
    }

    #[test]
    fn cycle40_reconcile_message_retired_stamps_uploads_retired_at() {
        // ARCH40-001: reconcile_message_retired must stamp uploads.retired_at
        // and redact metadata so restored_reclaimable_blobs (driven from
        // uploads_retired_pending) reclaims retired blobs without scanning blobs.
        let mut connection = crate::server::test_support::migrated_connection();
        let channel_id = crate::server::test_support::fixture_channel(&connection);
        let org_id: String = connection
            .query_row(
                "SELECT org_id FROM channels WHERE channel_id = ?1",
                params![&channel_id],
                |row| row.get(0),
            )
            .unwrap();
        let dir = tempfile::tempdir().unwrap();
        let now = "2026-01-01T00:00:00Z";
        let account_id = Uuid::new_v4().to_string();
        let agent_id = Uuid::new_v4().to_string();
        let message_id = Uuid::new_v4().to_string();
        let blob_id = Uuid::new_v4().to_string();
        let upload_id = Uuid::new_v4().to_string();
        let digest = "b".repeat(64);
        connection
            .execute(
                "INSERT INTO accounts (account_id, issuer, subject, username, created_at, updated_at)
                 VALUES (?1, 'https://id.example.test', 'sub-r', 'rita', ?2, ?2)",
                params![&account_id, now],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO channel_agents (agent_id, channel_id, account_id, state, created_at)
                 VALUES (?1, ?2, ?3, 'active', ?4)",
                params![&agent_id, &channel_id, &account_id, now],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO messages
                 (channel_id, message_id, thread_id, parent_id, sender_agent_id,
                  kind, subject, body, requires_response, created_at)
                 VALUES (?1, ?2, ?2, NULL, ?3, 'status', 's', 'b', 0, ?4)",
                params![&channel_id, &message_id, &agent_id, now],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO blobs (blob_id, channel_id, size_bytes, sha256, created_at)
                 VALUES (?1, ?2, 4, ?3, ?4)",
                params![&blob_id, &channel_id, &digest, now],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO uploads
                 (upload_id, channel_id, sender_agent_id, generation, operation_id,
                  message_id, manifest_index, name, size_bytes, sha256, state,
                  durable_offset, blob_id, created_at, expires_at, completed_at)
                 VALUES (?1, ?2, ?3, 1, ?4, ?5, 1, 'secret.txt', 4, ?6, 'complete',
                         4, ?7, ?8, ?8, ?8)",
                params![
                    &upload_id,
                    &channel_id,
                    &agent_id,
                    Uuid::new_v4().to_string(),
                    &message_id,
                    &digest,
                    &blob_id,
                    now
                ],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO message_attachments
                 (channel_id, message_id, attachment_index, blob_id, name, size_bytes, sha256, created_at)
                 VALUES (?1, ?2, 1, ?3, 'secret.txt', 4, ?4, ?5)",
                params![&channel_id, &message_id, &blob_id, &digest, now],
            )
            .unwrap();
        let path = crate::server::uploads::blob_path(dir.path(), &channel_id, &blob_id);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, b"data").unwrap();

        reconcile_message_retired(
            &mut connection,
            dir.path(),
            &channel_id,
            &org_id,
            &message_id,
            &message_id,
            1,
            now,
            &Uuid::new_v4().to_string(),
        )
        .expect("reconcile_message_retired");

        assert!(
            !path.exists(),
            "retired blob file must be deleted on restore"
        );
        let (state, blob_after, name, retired_at): (
            String,
            Option<String>,
            String,
            Option<String>,
        ) = connection
            .query_row(
                "SELECT state, blob_id, name, retired_at FROM uploads WHERE upload_id = ?1",
                params![&upload_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .unwrap();
        assert_eq!(state, "expired");
        assert_eq!(blob_after, None);
        assert_eq!(name, "deleted");
        assert_eq!(retired_at.as_deref(), Some(now));
        let blobs_left: i64 = connection
            .query_row("SELECT COUNT(*) FROM blobs", [], |row| row.get(0))
            .unwrap();
        assert_eq!(blobs_left, 0);
    }

    #[test]
    fn cycle41_reconcile_message_retired_uses_channel_message_index() {
        // ARCH41-002: mark_by_message in reconcile_message_retired must use
        // partial index `uploads_by_channel_message` instead of scanning all
        // completed uploads in the channel via `uploads_by_channel`.
        let connection = migrated_connection();
        let mut stmt = connection
            .prepare(
                "EXPLAIN QUERY PLAN
                 UPDATE uploads
                 SET retired_at = COALESCE(retired_at, '2026-01-01T00:00:00Z'),
                     name = 'deleted',
                     sha256 = printf('%064d', 0)
                 WHERE channel_id = 'c1' AND message_id = 'm1'
                   AND state = 'complete' AND retired_at IS NULL
                   AND message_id IS NOT NULL",
            )
            .unwrap();
        let plan: String = stmt
            .query_map([], |row| row.get::<_, String>(3))
            .unwrap()
            .map(Result::unwrap)
            .collect::<Vec<_>>()
            .join(" | ");
        assert!(
            plan.contains("uploads_by_channel_message"),
            "expected uploads_by_channel_message partial index, got: {plan}"
        );
        assert!(
            !plan.contains("uploads_by_channel "),
            "must not scan uploads_by_channel: {plan}"
        );
    }

    #[test]
    fn cycle42_purge_inventory_and_retirements_are_chunked() {
        // ARCH42-002: inventory population and message_retirements deletion in
        // verifying must advance in bounded DELETE_BATCH steps per writer
        // transaction, writing channel_tombstones on the first verifying step
        // so deletion-export continuity holds across all intermediate steps.
        let mut connection = migrated_connection();
        let org_id = Uuid::new_v4().to_string();
        let account_id = Uuid::new_v4().to_string();
        let channel_id = Uuid::new_v4().to_string();
        let job_id = Uuid::new_v4().to_string();
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(1_760_000_000);
        let now_text = rfc3339_utc(now);

        connection
            .execute(
                "INSERT INTO organisations (org_id, name, created_at) VALUES (?1, 'org', ?2)",
                params![&org_id, &now_text],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO accounts (account_id, issuer, subject, username, created_at, updated_at)
                 VALUES (?1, 'local', 'sub', 'alice', ?2, ?2)",
                params![&account_id, &now_text],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO channels
                 (channel_id, org_id, name, display_name, visibility, history_policy,
                  created_by, state, head_seq, generation, created_at)
                 VALUES (?1, ?2, 'ops', 'Ops', 'private', 'full', ?3, 'archived', 0, 1, ?4)",
                params![&channel_id, &org_id, &account_id, &now_text],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO channel_lifecycle
                 (channel_id, phase, archived_at, purge_started_at, updated_at)
                 VALUES (?1, 'purging', ?2, ?2, ?2)
                 ON CONFLICT(channel_id) DO UPDATE SET
                   phase = 'purging', archived_at = ?2, purge_started_at = ?2, updated_at = ?2",
                params![&channel_id, &now_text],
            )
            .unwrap();
        // Seed 650 events (> DELETE_BATCH = 500) so inventory requires >1 step.
        {
            let tx = connection.transaction().unwrap();
            let mut stmt = tx
                .prepare(
                    "INSERT INTO events
                     (channel_id, seq, event_id, kind, actor_account_id, actor_device_id,
                      actor_agent_id, actor_session_id, actor_username, actor_hostname,
                      actor_agent_name, payload, created_at)
                     VALUES (?1, ?2, ?3, 'channel_archived', ?4, 'dev', 'ag', 'sess',
                             'alice', 'host', 'a1', '{}', ?5)",
                )
                .unwrap();
            let mut bump = tx
                .prepare("UPDATE channels SET head_seq = ?2 WHERE channel_id = ?1")
                .unwrap();
            for seq in 1..=650i64 {
                stmt.execute(params![
                    &channel_id,
                    seq,
                    Uuid::new_v4().to_string(),
                    &account_id,
                    &now_text
                ])
                .unwrap();
                bump.execute(params![&channel_id, seq]).unwrap();
            }
            drop(bump);
            drop(stmt);
            tx.commit().unwrap();
        }
        connection
            .execute(
                "INSERT INTO purge_jobs
                 (job_id, channel_id, org_id, actor_account_id, generation, phase,
                  checkpoint_json, report_json, created_at, updated_at)
                 VALUES (?1, ?2, ?3, ?4, 1, 'inventory', '{\"phase\":\"inventory\"}', '{}', ?5, ?5)",
                params![&job_id, &channel_id, &org_id, &account_id, &now_text],
            )
            .unwrap();

        let action1 = step(&mut connection, &job_id, now, false).unwrap();
        assert_eq!(action1, PurgeStepAction::Continue);
        let (phase1, inv1): (String, i64) = connection
            .query_row(
                "SELECT pj.phase, (SELECT COUNT(*) FROM purge_inventory WHERE job_id = pj.job_id)
                 FROM purge_jobs pj WHERE pj.job_id = ?1",
                params![&job_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(
            phase1, "inventory",
            "must stay in inventory after 500-row cap"
        );
        assert_eq!(inv1, DELETE_BATCH as i64);

        let action2 = step(&mut connection, &job_id, now, false).unwrap();
        assert_eq!(action2, PurgeStepAction::Continue);
        let (phase2, inv2): (String, i64) = connection
            .query_row(
                "SELECT pj.phase, (SELECT COUNT(*) FROM purge_inventory WHERE job_id = pj.job_id)
                 FROM purge_jobs pj WHERE pj.job_id = ?1",
                params![&job_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(phase2, "deleting");
        assert_eq!(inv2, 651, "1 channel + 650 events");

        // Now test chunked RETIREMENTS deletion during verifying with 650 rows.
        // First clear all live rows for the channel via deleting steps.
        while matches!(
            step(&mut connection, &job_id, now, false).unwrap(),
            PurgeStepAction::Continue
        ) {}
        {
            let tx = connection.transaction().unwrap();
            let mut stmt = tx
                .prepare(
                    "INSERT INTO message_retirements
                     (channel_id, org_id, message_id, thread_id, job_id, retention_revision, retired_at)
                     VALUES (?1, ?2, ?3, ?4, ?5, 1, ?6)",
                )
                .unwrap();
            let trim_job = Uuid::new_v4().to_string();
            for _ in 0..650 {
                let mid = Uuid::new_v4().to_string();
                stmt.execute(params![
                    &channel_id,
                    &org_id,
                    &mid,
                    &mid,
                    &trim_job,
                    &now_text
                ])
                .unwrap();
            }
            drop(stmt);
            tx.commit().unwrap();
        }
        connection
            .execute(
                "UPDATE purge_jobs
                 SET phase = 'verifying',
                     checkpoint_json = ?2
                 WHERE job_id = ?1",
                params![
                    &job_id,
                    json!({
                        "phase": "verifying",
                        "archived_at": now_text,
                        "purge_requested_at": now_text,
                        "observed": {
                            "staged_bytes": 0,
                            "payload_files": 0,
                            "open_file_handles": 0,
                            "held_backups": 0,
                            "wal_bytes": 0
                        }
                    })
                    .to_string()
                ],
            )
            .unwrap();

        let v1 = step(&mut connection, &job_id, now, false).unwrap();
        assert_eq!(
            v1,
            PurgeStepAction::Continue,
            "first verifying step must bound retirements deletion to DELETE_BATCH"
        );
        let rem1: i64 = connection
            .query_row(
                "SELECT COUNT(*) FROM message_retirements WHERE channel_id = ?1",
                params![&channel_id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(rem1, 150);
        let tombstones: i64 = connection
            .query_row(
                "SELECT COUNT(*) FROM channel_tombstones WHERE channel_id = ?1",
                params![&channel_id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(
            tombstones, 1,
            "tombstone must already exist while retirements are being deleted in chunks"
        );

        let v2 = step(&mut connection, &job_id, now, false).unwrap();
        assert_eq!(v2, PurgeStepAction::Completed);
        let rem2: i64 = connection
            .query_row(
                "SELECT COUNT(*) FROM message_retirements WHERE channel_id = ?1",
                params![&channel_id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(rem2, 0);
        let audits: i64 = connection
            .query_row(
                "SELECT COUNT(*) FROM lifecycle_audit WHERE channel_id = ?1 AND action = 'purge_complete'",
                params![&channel_id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(
            audits, 1,
            "purge_complete audit row must be written exactly once across chunked verifying steps"
        );
    }

    #[test]
    fn cycle43_purge_query_plans_chunked_verify_and_reconcile() {
        let mut connection = migrated_connection();

        // 1. ARCH43-001 / 3SM43-001: every INVENTORY_TABLES query must use
        //    SEARCH (no full table SCAN) and zero USE TEMP B-TREE FOR ORDER BY.
        for page in INVENTORY_TABLES {
            let sql = inventory_page_sql(*page);
            let mut stmt = connection
                .prepare(&format!("EXPLAIN QUERY PLAN {sql}"))
                .unwrap();
            let count = stmt.parameter_count();
            let plan: Vec<String> = stmt
                .query_map(
                    rusqlite::params_from_iter(std::iter::repeat_n("x", count)),
                    |row| row.get::<_, String>(3),
                )
                .unwrap()
                .collect::<Result<Vec<_>, _>>()
                .unwrap();
            let joined = plan.join(" | ");
            assert!(
                !joined.contains("TEMP B-TREE"),
                "inventory query must not use TEMP B-TREE: sql={sql}\nplan={joined}"
            );
            assert!(
                !joined.contains("SCAN "),
                "inventory query must not full-scan: sql={sql}\nplan={joined}"
            );
        }

        // 2. ARCH43-002 / 3SM43-002: delete_batch("messages") query must
        //    use messages_by_thread with zero TEMP B-TREE FOR ORDER BY.
        {
            let mut stmt = connection
                .prepare(&format!(
                    "EXPLAIN QUERY PLAN {DELETE_MESSAGES_THREAD_BATCH_SQL}"
                ))
                .unwrap();
            let plan: Vec<String> = stmt
                .query_map(params!["ch", "th", 500i64], |row| row.get::<_, String>(3))
                .unwrap()
                .collect::<Result<Vec<_>, _>>()
                .unwrap();
            let joined = plan.join(" | ");
            assert!(
                !joined.contains("TEMP B-TREE"),
                "delete_batch(messages) must not use TEMP B-TREE: {joined}"
            );
            assert!(
                !joined.contains("SCAN "),
                "delete_batch(messages) must not full-scan: {joined}"
            );
        }

        // 3. ARCH43-001 functional check: > DELETE_BATCH blobs and uploads
        //    across multiple states paginate cleanly with exact inventory count
        //    and byte totals, and revoke_all leaves complete uploads untouched.
        let org_id = Uuid::new_v4().to_string();
        let account_id = Uuid::new_v4().to_string();
        let channel_id = Uuid::new_v4().to_string();
        let agent_id = Uuid::new_v4().to_string();
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(1_780_000_000);
        let now_text = rfc3339_utc(now);
        connection
            .execute(
                "INSERT INTO organisations (org_id, name, created_at) VALUES (?1, 'o43', ?2)",
                params![&org_id, &now_text],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO accounts (account_id, issuer, subject, created_at, updated_at)
                 VALUES (?1, 'https://id.example.test', ?1, ?2, ?2)",
                params![&account_id, &now_text],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO channels
                 (channel_id, org_id, name, display_name, visibility, history_policy,
                  created_by, state, head_seq, generation, created_at)
                 VALUES (?1, ?2, 'c43-purge', 'C43 Purge', 'private', 'full', ?3, 'archived', 0, 1, ?4)",
                params![&channel_id, &org_id, &account_id, &now_text],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO channel_lifecycle (channel_id, phase, updated_at)
                 VALUES (?1, 'purging', ?2)",
                params![&channel_id, &now_text],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO channel_agents
                 (agent_id, channel_id, account_id, state, created_at)
                 VALUES (?1, ?2, ?3, 'active', ?4)",
                params![&agent_id, &channel_id, &account_id, &now_text],
            )
            .unwrap();
        {
            let tx = connection.transaction().unwrap();
            let mut blob_stmt = tx
                .prepare(
                    "INSERT INTO blobs (channel_id, blob_id, sha256, size_bytes, created_at)
                     VALUES (?1, ?2, ?3, 100, ?4)",
                )
                .unwrap();
            let mut up_stmt = tx
                .prepare(
                    "INSERT INTO uploads
                     (upload_id, channel_id, sender_agent_id, generation, operation_id,
                      message_id, manifest_index, name, size_bytes, sha256, state, blob_id,
                      created_at, expires_at)
                     VALUES (?1, ?2, ?3, 1, ?4, ?5, 1, 'f.bin', 100, ?6, ?7, ?8, ?9, ?9)",
                )
                .unwrap();
            for i in 0..550usize {
                let blob_id = Uuid::new_v4().to_string();
                let up_id = Uuid::new_v4().to_string();
                let op_id = Uuid::new_v4().to_string();
                let msg_id = Uuid::new_v4().to_string();
                let sha = format!("{i:064x}");
                blob_stmt
                    .execute(params![&channel_id, &blob_id, &sha, &now_text])
                    .unwrap();
                let state = if i % 2 == 0 { "complete" } else { "reserved" };
                let up_blob = if state == "complete" {
                    Some(blob_id.as_str())
                } else {
                    None
                };
                up_stmt
                    .execute(params![
                        &up_id,
                        &channel_id,
                        &agent_id,
                        &op_id,
                        &msg_id,
                        &sha,
                        state,
                        up_blob,
                        &now_text
                    ])
                    .unwrap();
            }
            drop(blob_stmt);
            drop(up_stmt);
            tx.commit().unwrap();
        }
        // ARCH43-002: revoke_all only cancels reserved/uploading uploads (275, not all 550).
        {
            let tx = connection.transaction().unwrap();
            let counts = revoke_all(&tx, &channel_id, &now_text).unwrap();
            assert_eq!(
                counts["uploads"].as_u64(),
                Some(275),
                "revoke_all must only update reserved/uploading uploads, not complete ones"
            );
            tx.commit().unwrap();
        }
        let job_id = Uuid::new_v4().to_string();
        connection
            .execute(
                "INSERT INTO purge_jobs
                 (job_id, channel_id, org_id, actor_account_id, generation, phase,
                  checkpoint_json, report_json, created_at, updated_at)
                 VALUES (?1, ?2, ?3, ?4, 1, 'inventory', '{\"phase\":\"inventory\"}', '{}', ?5, ?5)",
                params![&job_id, &channel_id, &org_id, &account_id, &now_text],
            )
            .unwrap();
        let mut steps = 0;
        loop {
            steps += 1;
            let action = step(&mut connection, &job_id, now, false).unwrap();
            assert_eq!(action, PurgeStepAction::Continue);
            let phase: String = connection
                .query_row(
                    "SELECT phase FROM purge_jobs WHERE job_id = ?1",
                    params![&job_id],
                    |row| row.get(0),
                )
                .unwrap();
            if phase == "deleting" {
                break;
            }
            assert!(steps < 10, "inventory did not converge");
        }
        assert!(steps >= 3, "550 blobs + 550 uploads must take >= 3 batches");
        let (inv_count, inv_bytes): (i64, i64) = connection
            .query_row(
                "SELECT COUNT(*), COALESCE(SUM(size_bytes), 0)
                 FROM purge_inventory WHERE job_id = ?1",
                params![&job_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(inv_count, 1 + 1 + 550 + 550);
        assert_eq!(inv_bytes, (550 + 550) * 100);

        // Drain all live rows so channels is gone, then seed 650 message_retirements.
        while matches!(
            step(&mut connection, &job_id, now, false).unwrap(),
            PurgeStepAction::Continue
        ) {}
        let seed_retirements = |conn: &mut Connection, count: usize| {
            let tx = conn.transaction().unwrap();
            let mut stmt = tx
                .prepare(
                    "INSERT INTO message_retirements
                     (channel_id, org_id, message_id, thread_id, job_id, retention_revision, retired_at)
                     VALUES (?1, ?2, ?3, ?4, ?5, 1, ?6)",
                )
                .unwrap();
            let tj = Uuid::new_v4().to_string();
            for _ in 0..count {
                let mid = Uuid::new_v4().to_string();
                stmt.execute(params![&channel_id, &org_id, &mid, &mid, &tj, &now_text])
                    .unwrap();
            }
            drop(stmt);
            tx.commit().unwrap();
        };
        seed_retirements(&mut connection, 650);

        // 4. ARCH43-002 verify caching: first verifying step writes tombstone and
        //    caches inventory_count/inventory_bytes in checkpoint_json; wiping
        //    purge_inventory before step 2 proves step 2 uses cached totals.
        connection
            .execute(
                "UPDATE purge_jobs SET phase = 'verifying', checkpoint_json = ?2 WHERE job_id = ?1",
                params![
                    &job_id,
                    json!({
                        "phase": "verifying",
                        "archived_at": now_text,
                        "purge_requested_at": now_text,
                        "observed": {
                            "staged_bytes": 0,
                            "payload_files": 0,
                            "open_file_handles": 0,
                            "held_backups": 0,
                            "wal_bytes": 0
                        }
                    })
                    .to_string()
                ],
            )
            .unwrap();
        assert_eq!(
            step(&mut connection, &job_id, now, false).unwrap(),
            PurgeStepAction::Continue
        );
        // Delete purge_inventory rows; cached totals must survive into report_json!
        connection
            .execute(
                "DELETE FROM purge_inventory WHERE job_id = ?1",
                params![&job_id],
            )
            .unwrap();
        assert_eq!(
            step(&mut connection, &job_id, now, false).unwrap(),
            PurgeStepAction::Completed
        );
        let report_str: String = connection
            .query_row(
                "SELECT report_json FROM purge_jobs WHERE job_id = ?1",
                params![&job_id],
                |row| row.get(0),
            )
            .unwrap();
        let report: Value = serde_json::from_str(&report_str).unwrap();
        assert_eq!(
            report["inventory"]["count"].as_i64(),
            Some(inv_count),
            "second verifying step must reuse cached inventory_count"
        );
        assert_eq!(
            report["inventory"]["bytes"].as_i64(),
            Some(inv_bytes),
            "second verifying step must reuse cached inventory_bytes"
        );

        // 5. 4SS43-001: reconcile_deletion when channels row is already gone
        //    but message_retirements still has 650 leftover rows (mid-verifying
        //    or post-deleting backup window) must succeed and drain all rows.
        let data_dir = tempfile::tempdir().unwrap();
        seed_retirements(&mut connection, 650);
        let record = crate::backup::DeletionRecord::ChannelPurge {
            channel_id: channel_id.clone(),
            org_id: org_id.clone(),
            generation: 1,
            archived_at: Some(now_text.clone()),
            purge_requested_at: now_text.clone(),
            purged_at: now_text.clone(),
            outcome: "removed".to_owned(),
            audit_ref: Uuid::new_v4().to_string(),
        };
        reconcile_deletion(&mut connection, data_dir.path(), &record).expect(
            "reconcile_deletion must drain leftover message_retirements even without channels row",
        );
        let left: i64 = connection
            .query_row(
                "SELECT COUNT(*) FROM message_retirements WHERE channel_id = ?1",
                params![&channel_id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(left, 0);
    }

    #[test]
    fn cycle44_restored_reclaimable_blobs_plan_and_dedup() {
        let mut connection = migrated_connection();
        let org_id = Uuid::new_v4().to_string();
        let admin_id = Uuid::new_v4().to_string();
        let agent_id = Uuid::new_v4().to_string();
        let channel_id = Uuid::new_v4().to_string();
        let now_text = rfc3339_utc(SystemTime::UNIX_EPOCH + Duration::from_secs(1_780_000_500));
        connection
            .execute(
                "INSERT INTO organisations (org_id, name, created_at) VALUES (?1, 'o44', ?2)",
                params![&org_id, &now_text],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO accounts (account_id, issuer, subject, created_at, updated_at)
                 VALUES (?1, 'https://id.example.test', 'sub44', ?2, ?2)",
                params![&admin_id, &now_text],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO channels (channel_id, org_id, name, display_name, visibility,
                                       history_policy, created_by, state, head_seq,
                                       generation, created_at)
                 VALUES (?1, ?2, 'ch44', 'ch44', 'private', 'full', ?3, 'open', 1, 1, ?4)",
                params![&channel_id, &org_id, &admin_id, &now_text],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO channel_agents (channel_id, agent_id, account_id, state, created_at)
                 VALUES (?1, ?2, ?3, 'active', ?4)",
                params![&channel_id, &agent_id, &admin_id, &now_text],
            )
            .unwrap();

        // 1. 3SM44-001 / ARCH44-001: EXPLAIN QUERY PLAN for
        //    RESTORED_RECLAIMABLE_BLOBS_SQL must use uploads_retired_pending
        //    with zero TEMP B-TREE and zero table SCAN.
        let mut stmt = connection
            .prepare(&format!(
                "EXPLAIN QUERY PLAN {RESTORED_RECLAIMABLE_BLOBS_SQL}"
            ))
            .unwrap();
        let plan: Vec<String> = stmt
            .query_map(params![&channel_id, 100i64], |row| row.get::<_, String>(3))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        let joined = plan.join(" | ");
        assert!(
            joined.contains("uploads_retired_pending"),
            "expected uploads_retired_pending in plan: {joined}"
        );
        assert!(
            !joined.contains("TEMP B-TREE"),
            "restored_reclaimable_blobs must not use TEMP B-TREE: {joined}"
        );
        assert!(
            !joined.contains("SCAN "),
            "restored_reclaimable_blobs must not full-scan: {joined}"
        );
        drop(stmt);

        // 2. Verify deduplication across duplicate completed uploads sharing
        //    one blob and deterministic bounded limit.
        let msg_id = Uuid::new_v4().to_string();
        let job_id = Uuid::new_v4().to_string();
        let blob_a = Uuid::new_v4().to_string();
        let blob_b = Uuid::new_v4().to_string();
        let hash_a = "a".repeat(64);
        let hash_b = "b".repeat(64);
        connection
            .execute(
                "INSERT INTO blobs(channel_id, blob_id, sha256, size_bytes, created_at)
                 VALUES (?1, ?2, ?3, 128, ?4), (?1, ?5, ?6, 256, ?4)",
                params![&channel_id, &blob_a, &hash_a, &now_text, &blob_b, &hash_b],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO trim_jobs(
                    job_id, channel_id, org_id, source, actor_account_id,
                    generation, retention_revision, cutoff, high_water_seq,
                    eligible_digest, phase, checkpoint_json, counts_json,
                    report_json, created_at, updated_at
                 ) VALUES (?1, ?2, ?3, 'restore', NULL, 1, 1, ?4, 1, ?5, 'reclaiming', '{}', '{}', '{}', ?4, ?4)",
                params![&job_id, &channel_id, &org_id, &now_text, &"c".repeat(64)],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO message_retirements(
                    channel_id, org_id, message_id, thread_id, job_id,
                    retention_revision, retired_at
                 ) VALUES (?1, ?2, ?3, ?3, ?4, 1, ?5)",
                params![&channel_id, &org_id, &msg_id, &job_id, &now_text],
            )
            .unwrap();
        let u1 = "00000000-0000-4000-8000-000000000001";
        let u2 = "00000000-0000-4000-8000-000000000002";
        let u3 = "00000000-0000-4000-8000-000000000003";
        for (idx, (uid, blob, hash)) in [
            (u1, &blob_a, &hash_a),
            (u2, &blob_a, &hash_a),
            (u3, &blob_b, &hash_b),
        ]
        .into_iter()
        .enumerate()
        {
            connection
                .execute(
                    "INSERT INTO uploads(
                        upload_id, channel_id, sender_agent_id, generation,
                        operation_id, message_id, manifest_index, name,
                        size_bytes, sha256, state, durable_offset, blob_id,
                        created_at, expires_at, completed_at, retired_at
                     ) VALUES (?1, ?2, ?3, 1, ?4, ?5, ?6, 'f.bin', 128, ?7, 'complete', 128, ?8, ?9, ?9, ?9, ?9)",
                    params![
                        uid,
                        &channel_id,
                        &agent_id,
                        Uuid::new_v4().to_string(),
                        &msg_id,
                        idx as i64 + 1,
                        hash,
                        blob,
                        &now_text
                    ],
                )
                .unwrap();
        }
        let tx = connection.transaction().unwrap();
        let blobs = restored_reclaimable_blobs(&tx, &channel_id, 10).unwrap();
        assert_eq!(blobs, vec![blob_a, blob_b]);
    }

    #[test]
    fn cycle50_trim_job_cannot_deadlock_channel_purge() {
        // 3SM50-001: DELETE_TABLES must delete trim_items/trim_jobs before
        // events and channels before channel_lifecycle; purge::request and
        // purge::revoke_all must cancel non-terminal/resumable trim jobs; and
        // retention trim_step/trim_files_done/trim_scan_done/trim_fail/trim_cancel
        // must never append history_retired once channel_lifecycle is purging.
        let trim_items_pos = DELETE_TABLES
            .iter()
            .position(|t| *t == "trim_items")
            .unwrap();
        let trim_jobs_pos = DELETE_TABLES
            .iter()
            .position(|t| *t == "trim_jobs")
            .unwrap();
        let events_pos = DELETE_TABLES.iter().position(|t| *t == "events").unwrap();
        let channels_pos = DELETE_TABLES.iter().position(|t| *t == "channels").unwrap();
        let lifecycle_pos = DELETE_TABLES
            .iter()
            .position(|t| *t == "channel_lifecycle")
            .unwrap();
        assert!(
            trim_items_pos < events_pos && trim_jobs_pos < events_pos,
            "trim_items and trim_jobs must be deleted before events"
        );
        assert!(
            channels_pos < lifecycle_pos,
            "channels must be deleted before channel_lifecycle so phase='purging' survives retries"
        );

        let mut connection = migrated_connection();
        let org_id = Uuid::new_v4().to_string();
        let channel_id = Uuid::new_v4().to_string();
        let agent_id = Uuid::new_v4().to_string();
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(1_770_000_000);
        let now_text = rfc3339_utc(now);

        connection
            .execute(
                "INSERT INTO organisations(org_id, name, created_at) VALUES (?1, 'Acme', ?2)",
                params![&org_id, &now_text],
            )
            .unwrap();
        let admin_id = Uuid::new_v4().to_string();
        connection
            .execute(
                "INSERT INTO accounts (account_id, issuer, subject, created_at, updated_at)
                 VALUES (?1, 'https://id.example.test', ?1, ?2, ?2)",
                params![&admin_id, &now_text],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO org_memberships
                 (org_id, account_id, role, kind, state, created_at, updated_at)
                 VALUES (?1, ?2, 'admin', 'human', 'active', ?3, ?3)",
                params![&org_id, &admin_id, &now_text],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO channels(channel_id, org_id, name, state, head_seq, generation, created_at)
                 VALUES (?1, ?2, 'pilot', 'archived', 1, 1, ?3)",
                params![&channel_id, &org_id, &now_text],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO channel_agents(agent_id, channel_id, account_id, state, created_at)
                 VALUES (?1, ?2, ?3, 'active', ?4)",
                params![&agent_id, &channel_id, &admin_id, &now_text],
            )
            .unwrap();
        let device_id = Uuid::new_v4().to_string();
        connection
            .execute(
                "INSERT INTO devices(device_id, account_id, hostname_label, platform, created_at, updated_at, last_seen_at)
                 VALUES (?1, ?2, 'host-1', 'linux', ?3, ?3, ?3)",
                params![&device_id, &admin_id, &now_text],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO channel_memberships(channel_id, agent_id, account_id, device_id, role, state, visible_from_seq, joined_at)
                 VALUES (?1, ?2, ?3, ?4, 'admin', 'active', 1, ?5)",
                params![&channel_id, &agent_id, &admin_id, &device_id, &now_text],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO channel_lifecycle(channel_id, phase, archived_at, restore_deadline, purge_started_at, updated_at)
                 VALUES (?1, 'purging', ?2, ?2, ?2, ?2)",
                params![&channel_id, &now_text],
            )
            .unwrap();

        let admin_ctx = AuthContext {
            org: crate::server::context::OrgContext {
                org_id: org_id.clone(),
                name: "Acme".to_owned(),
                role: crate::server::context::OrgRole::Admin,
                kind: crate::server::context::OrgKind::Human,
            },
            account_id: admin_id.clone(),
            device_id: Uuid::new_v4().to_string(),
            credential_id: Uuid::new_v4().to_string(),
            token_hash: None,
            expires_at: "2099-01-01T00:00:00Z".to_owned(),
        };

        // Seed a resumable-failed trim job with an unannounced retirement row
        // (matching the exact 3SM50-001 reproducer right after `events` is empty).
        let seed_trim = |conn: &Connection, phase: &str, checkpoint: &str| -> String {
            let job_id = Uuid::new_v4().to_string();
            let msg_id = Uuid::new_v4().to_string();
            conn.execute(
                "INSERT INTO trim_jobs(
                    job_id, channel_id, org_id, source, actor_account_id,
                    generation, retention_revision, cutoff, high_water_seq,
                    eligible_digest, phase, checkpoint_json, counts_json,
                    report_json, created_at, updated_at
                 ) VALUES (?1, ?2, ?3, 'operator', ?4, 1, 0, ?5, 1, ?6, ?7, ?8, '{}', '{}', ?5, ?5)",
                params![
                    &job_id,
                    &channel_id,
                    &org_id,
                    &admin_id,
                    &now_text,
                    &"d".repeat(64),
                    phase,
                    checkpoint
                ],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO message_retirements(
                    channel_id, org_id, message_id, thread_id, job_id,
                    retention_revision, retired_at
                 ) VALUES (?1, ?2, ?3, ?3, ?4, 1, ?5)",
                params![&channel_id, &org_id, &msg_id, &job_id, &now_text],
            )
            .unwrap();
            job_id
        };

        // 1. trim_step on a failed verifying job while channel is purging must
        //    cancel it without appending history_retired into events.
        let verifying_job = seed_trim(
            &connection,
            "failed",
            r#"{"phase":"verifying","observed":{"wal_bytes":0,"held_backups":0,"files_remaining":0,"bytes_remaining":0}}"#,
        );
        let action =
            crate::server::retention::trim_step(&mut connection, &verifying_job, now, false, None)
                .expect("trim_step while purging");
        assert!(matches!(
            action,
            crate::server::retention::TrimStepAction::Completed
        ));
        assert_eq!(count_rows(&connection, "events", &channel_id), 0);
        let phase: String = connection
            .query_row(
                "SELECT phase FROM trim_jobs WHERE job_id = ?1",
                params![&verifying_job],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(phase, "cancelled");

        // 2. trim_fail on an active retiring job while channel is purging must
        //    cancel without calling announce_early_end or appending events.
        let retiring_job = seed_trim(&connection, "retiring", r#"{"phase":"retiring"}"#);
        crate::server::retention::trim_fail(
            &mut connection,
            &retiring_job,
            "step_failed",
            &json!({"live_rows": null}),
            now,
            None,
        )
        .expect("trim_fail while purging");
        assert_eq!(count_rows(&connection, "events", &channel_id), 0);
        let phase: String = connection
            .query_row(
                "SELECT phase FROM trim_jobs WHERE job_id = ?1",
                params![&retiring_job],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(phase, "cancelled");

        // 3. trim_cancel while channel is purging must refuse JobNotCancellable
        //    without appending history_retired into events.
        let reclaiming_job = seed_trim(&connection, "reclaiming", r#"{"phase":"reclaiming"}"#);
        let cancel_err = crate::server::retention::trim_cancel(
            &mut connection,
            &admin_ctx,
            &crate::server::retention::TrimCancelInput {
                job_id: reclaiming_job.clone(),
                operation_id: Uuid::new_v4().to_string(),
            },
            now,
            None,
        )
        .expect_err("trim_cancel while purging must refuse");
        assert!(
            matches!(cancel_err, AuthError::JobNotCancellable),
            "expected JobNotCancellable, got {cancel_err:?}"
        );
        assert_eq!(count_rows(&connection, "events", &channel_id), 0);

        // 4. revoke_all cancels remaining non-terminal trim_jobs, and deleting
        //    every table in DELETE_TABLES order succeeds cleanly with zero
        //    orphan rows in channels or channel_lifecycle.
        {
            let tx = connection.transaction().unwrap();
            let counts = revoke_all(&tx, &channel_id, &now_text).unwrap();
            assert_eq!(counts["trim_jobs"].as_u64(), Some(1));
            for table in DELETE_TABLES {
                if *table == RETIREMENTS {
                    continue;
                }
                delete_batch(&tx, table, &channel_id).unwrap();
            }
            tx.commit().unwrap();
        }
        assert_eq!(count_rows(&connection, "channels", &channel_id), 0);
        assert_eq!(count_rows(&connection, "channel_lifecycle", &channel_id), 0);
        assert_eq!(count_rows(&connection, "trim_jobs", &channel_id), 0);
    }

    #[test]
    fn cycle51_reconcile_channel_purge_settles_pre_backup_purge_jobs() {
        // 3SM51-001: restoring a backup taken while a purge job was draining or
        // in-flight and reconciling the authoritative ChannelPurge deletion
        // record must settle pre-backup non-completed purge_jobs so
        // purge::worker never overwrites the restored tombstone's purged_at or
        // audit_ref, never inserts a duplicate purge_complete audit row, and
        // never stalls under legal_hold = true.
        let mut connection = migrated_connection();
        let data = tempfile::tempdir().expect("tempdir");
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(1_775_000_000);
        let archived_at = "2026-01-01T00:00:00Z";
        let purge_requested_at = "2026-01-02T00:00:00Z";
        let orig_purged_at = "2026-01-03T00:00:00Z";
        let orig_audit_ref = Uuid::new_v4().to_string();
        let org_id = Uuid::new_v4().to_string();
        let admin_id = Uuid::new_v4().to_string();
        let channel_id = Uuid::new_v4().to_string();
        connection
            .execute(
                "INSERT INTO organisations(org_id, name, created_at) VALUES (?1, 'Acme', ?2)",
                params![&org_id, archived_at],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO accounts (account_id, issuer, subject, created_at, updated_at)
                 VALUES (?1, 'https://id.example.test', ?1, ?2, ?2)",
                params![&admin_id, archived_at],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO org_memberships
                 (org_id, account_id, role, kind, state, created_at, updated_at)
                 VALUES (?1, ?2, 'admin', 'human', 'active', ?3, ?3)",
                params![&org_id, &admin_id, archived_at],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO channels(channel_id, org_id, name, state, head_seq, generation, created_at)
                 VALUES (?1, ?2, 'pilot', 'archived', 1, 1, ?3)",
                params![&channel_id, &org_id, archived_at],
            )
            .unwrap();

        // Seed two non-completed pre-backup purge_jobs (draining and failed).
        let draining_job = Uuid::new_v4().to_string();
        let failed_job = Uuid::new_v4().to_string();
        for (job_id, phase, ckpt) in [
            (&draining_job, "draining", r#"{"phase":"draining"}"#),
            (&failed_job, "failed", r#"{"phase":"rescanning"}"#),
        ] {
            connection
                .execute(
                    "INSERT INTO purge_jobs
                     (job_id, channel_id, org_id, actor_account_id, generation,
                      phase, checkpoint_json, report_json, created_at, updated_at)
                     VALUES (?1, ?2, ?3, ?4, 1, ?5, ?6, '{}', ?7, ?7)",
                    params![
                        job_id,
                        &channel_id,
                        &org_id,
                        &admin_id,
                        phase,
                        ckpt,
                        purge_requested_at
                    ],
                )
                .unwrap();
        }

        let record = crate::backup::DeletionRecord::ChannelPurge {
            channel_id: channel_id.clone(),
            org_id: org_id.clone(),
            generation: 1,
            archived_at: Some(archived_at.to_owned()),
            purge_requested_at: purge_requested_at.to_owned(),
            purged_at: orig_purged_at.to_owned(),
            outcome: "removed".to_owned(),
            audit_ref: orig_audit_ref.clone(),
        };
        reconcile_deletion(&mut connection, data.path(), &record).expect("reconcile channel purge");

        // 1. Both pre-backup purge_jobs are settled; pending_jobs_on is empty.
        assert!(
            pending_jobs_on(&connection, true).unwrap().is_empty(),
            "reconcile_channel_purge must leave zero non-completed purge_jobs"
        );
        let (purged_at, audit_ref): (String, String) = connection
            .query_row(
                "SELECT purged_at, audit_ref FROM channel_tombstones WHERE channel_id = ?1",
                params![&channel_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(purged_at, orig_purged_at);
        assert_eq!(audit_ref, orig_audit_ref);
        let admin_ctx = crate::server::context::AuthContext {
            org: crate::server::context::OrgContext {
                org_id: org_id.clone(),
                name: "Acme".to_owned(),
                role: crate::server::context::OrgRole::Admin,
                kind: crate::server::context::OrgKind::Human,
            },
            account_id: admin_id.clone(),
            device_id: Uuid::new_v4().to_string(),
            credential_id: Uuid::new_v4().to_string(),
            token_hash: None,
            expires_at: "2099-01-01T00:00:00Z".to_owned(),
        };
        let status = crate::server::lifecycle::status(&connection, &admin_ctx, &channel_id)
            .expect("purged lifecycle status");
        assert_eq!(status.phase, "purged");
        assert_eq!(
            status
                .purge_job
                .as_ref()
                .and_then(|j| j["outcome"].as_str()),
            Some("removed")
        );

        // 2. Defense-in-depth in purge::step under both legal_hold = true and
        //    legal_hold = false: an unfinished purge_jobs row for an already-
        //    tombstoned channel completes cleanly without overwriting the
        //    tombstone or appending a duplicate purge_complete audit row.
        for legal_hold in [true, false] {
            let stale_job = Uuid::new_v4().to_string();
            connection
                .execute(
                    "INSERT INTO purge_jobs
                     (job_id, channel_id, org_id, actor_account_id, generation,
                      phase, checkpoint_json, report_json, created_at, updated_at)
                     VALUES (?1, ?2, ?3, ?4, 1, 'draining', '{\"phase\":\"draining\"}', '{}', ?5, ?5)",
                    params![&stale_job, &channel_id, &org_id, &admin_id, purge_requested_at],
                )
                .unwrap();
            let action = step(&mut connection, &stale_job, now, legal_hold)
                .expect("step on tombstoned channel");
            assert_eq!(
                action,
                PurgeStepAction::Completed,
                "stale job for tombstoned channel must complete immediately (legal_hold={legal_hold})"
            );
            let (after_purged_at, after_audit_ref): (String, String) = connection
                .query_row(
                    "SELECT purged_at, audit_ref FROM channel_tombstones WHERE channel_id = ?1",
                    params![&channel_id],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .unwrap();
            assert_eq!(after_purged_at, orig_purged_at);
            assert_eq!(after_audit_ref, orig_audit_ref);
            let dup_audits: i64 = connection
                .query_row(
                    "SELECT count(*) FROM lifecycle_audit
                     WHERE channel_id = ?1 AND action = 'purge_complete'",
                    params![&channel_id],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(dup_audits, 0, "must not fabricate purge_complete audit row");
        }
    }
}
