//! Channel archive, restore and generation fencing (F-040).
//!
//! Preview writes one short transaction that advances `preview_revision`, mints
//! a five-minute actor-bound ticket and records an audit row. Archive and
//! restore each run in one `BEGIN IMMEDIATE` transaction: the ticket binds the
//! actor, action, channel, generation and preview revision; the typed phrase is
//! validated server-side; the lifecycle phase is CAS'd; `channels.generation`
//! advances by one; one event, one audit row and one account-keyed receipt are
//! written. Archive freezes writes by setting `state = 'archived'` and ends
//! active coordinator leases while keeping the holder and revision. Restore
//! reopens the channel, revokes pending invitations, ends leases and clears the
//! coordinator to vacant with revision + 1 and no new lease. Nothing deletes
//! data; purge is F-041.

use crate::server::approvals;
use crate::server::config::LifecycleConfig;
use crate::server::context::AuthContext;
use crate::server::coordination::{self, digest, stored_receipt, write_receipt};
use crate::server::error::AuthError;
use crate::server::events::{self, append_in_transaction, rfc3339_utc};
use crate::server::is_uuid;
use crate::server::membership::{
    ChannelState, append_error, require_active_member, require_channel_admin, require_human_member,
    resolve_channel_any,
};
use crate::server::sessions;
use crate::server::stream::StreamHub;
use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::time::{Duration, SystemTime};
use uuid::Uuid;

/// A lifecycle ticket is valid for five minutes.
pub const PREVIEW_TTL_SECONDS: u64 = 300;
/// The minimum restore window is seven days (S7-R4). Kept for callers that
/// document the F-040 default; the `[lifecycle]` setting carries the value.
#[allow(dead_code)]
pub const RESTORE_WINDOW_SECONDS: u64 = 604_800;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LifecycleAction {
    Archive,
    Restore,
    Purge,
}

impl LifecycleAction {
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "archive" => Some(Self::Archive),
            "restore" => Some(Self::Restore),
            "purge" => Some(Self::Purge),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Archive => "archive",
            Self::Restore => "restore",
            Self::Purge => "purge",
        }
    }

    fn phrase(self, channel_name: &str, channel_id: &str) -> String {
        format!(
            "{} {} {}",
            self.as_str().to_ascii_uppercase(),
            channel_name,
            &channel_id[..8]
        )
    }

    fn required_phase(self) -> &'static str {
        match self {
            Self::Archive => "open",
            Self::Restore | Self::Purge => "archived",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreviewInput {
    pub channel_id: String,
    pub action: LifecycleAction,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LifecycleInput {
    pub channel_id: String,
    pub operation_id: String,
    pub ticket_id: String,
    pub confirm: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PreviewOutcome {
    pub channel_id: String,
    pub channel: String,
    pub generation: i64,
    pub phase: String,
    pub action: String,
    pub preview_revision: i64,
    pub ticket_id: String,
    pub expires_at: String,
    pub phrase: String,
    pub impact: Value,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArchiveOutcome {
    pub state: String,
    pub generation: i64,
    pub archived_at: String,
    pub restore_deadline: String,
    pub event_id: String,
    pub replayed: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RestoreOutcome {
    pub state: String,
    pub generation: i64,
    pub restored_at: String,
    pub invalidated_invitations: i64,
    pub coordinator_revision: i64,
    pub event_id: String,
    pub replayed: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CoordinatorStatus {
    pub holder_agent_id: Option<String>,
    pub revision: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LifecycleStatus {
    pub channel_id: String,
    pub channel: String,
    pub generation: i64,
    pub phase: String,
    pub archived_at: Option<String>,
    pub restore_deadline: Option<String>,
    pub preview_revision: i64,
    pub archived_generation: Option<i64>,
    pub coordinator: CoordinatorStatus,
    pub devices: Vec<Value>,
    /// Devices whose last-seen time is before the archive time (F-043).
    pub unconfirmed_devices: i64,
    /// Invitations still pending at read time (F-043).
    pub pending_invitations: i64,
    /// The latest purge job summary, when one exists (F-043).
    pub purge_job: Option<Value>,
    /// The latest purge job's content-free residual report (F-043).
    pub residual: Option<Value>,
    pub last_audit: Option<Value>,
}

pub(crate) fn validate_lifecycle(input: &LifecycleInput) -> Result<(), AuthError> {
    if !is_uuid(&input.operation_id) || !is_uuid(&input.ticket_id) {
        return Err(AuthError::InvalidPayload);
    }
    if input.confirm.is_empty() || input.confirm.len() > 128 {
        return Err(AuthError::ConfirmationRequired);
    }
    Ok(())
}

pub(crate) fn lifecycle_digest(input: &LifecycleInput) -> String {
    digest(&[&input.channel_id, &input.ticket_id, &input.confirm])
}

type PhaseTuple = (String, Option<String>, Option<String>, Option<i64>, i64);

pub(crate) struct PhaseRow {
    pub(crate) phase: String,
    pub(crate) archived_at: Option<String>,
    pub(crate) restore_deadline: Option<String>,
    pub(crate) archived_generation: Option<i64>,
    pub(crate) preview_revision: i64,
}

pub(crate) fn load_phase(
    transaction: &Transaction<'_>,
    channel_id: &str,
    state: ChannelState,
) -> Result<PhaseRow, AuthError> {
    let row: Option<PhaseTuple> = transaction
        .query_row(
            "SELECT phase, archived_at, restore_deadline, archived_generation, preview_revision
             FROM channel_lifecycle WHERE channel_id = ?1",
            params![channel_id],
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
    match row {
        Some((phase, archived_at, restore_deadline, archived_generation, preview_revision)) => {
            Ok(PhaseRow {
                phase,
                archived_at,
                restore_deadline,
                archived_generation,
                preview_revision,
            })
        }
        None => Ok(PhaseRow {
            phase: state.as_str().to_owned(),
            archived_at: None,
            restore_deadline: None,
            archived_generation: None,
            preview_revision: 0,
        }),
    }
}

/// Impact snapshot precomputed on a pooled WAL reader so `lifecycle::preview`
/// does not hold `BEGIN IMMEDIATE` on the single server writer across channel
/// table scans (ARCH49-001).
#[derive(Debug, Clone)]
pub struct PreparedLifecyclePreview {
    channel_id: String,
    generation: i64,
    phase: String,
    impact: Value,
}

fn impact(
    connection: &Connection,
    channel_id: &str,
    phase: &PhaseRow,
    settings: &LifecycleConfig,
) -> Result<Value, AuthError> {
    let earliest_purge_at = earliest_purge_at(phase, settings);
    let retention_until = retention_until(phase, settings);
    let (purge_inventory_estimate, agents, messages, bytes) =
        purge_inventory_estimate(connection, channel_id)?;
    let reviews: (i64, i64) = connection
        .query_row(
            "SELECT (SELECT count(*) FROM review_threads WHERE channel_id = ?1),
                    (SELECT count(*) FROM review_passes WHERE channel_id = ?1)",
            params![channel_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .map_err(|_| AuthError::Internal)?;
    let unconfirmed = |last_seen: &str| -> bool {
        matches!(&phase.archived_at, Some(archived) if last_seen < archived.as_str())
    };
    let participants: i64 = connection
        .query_row(
            "SELECT COUNT(DISTINCT account_id) FROM channel_memberships
             WHERE channel_id = ?1 AND state = 'active'",
            params![channel_id],
            |row| row.get(0),
        )
        .map_err(|_| AuthError::Internal)?;
    let uploads_in_progress: i64 = connection
        .query_row(
            "SELECT COUNT(*) FROM uploads
             WHERE channel_id = ?1 AND state IN ('reserved', 'uploading')",
            params![channel_id],
            |row| row.get(0),
        )
        .map_err(|_| AuthError::Internal)?;
    let active_claims: i64 = connection
        .query_row(
            "SELECT COUNT(*) FROM claims WHERE channel_id = ?1 AND state = 'active'",
            params![channel_id],
            |row| row.get(0),
        )
        .map_err(|_| AuthError::Internal)?;
    let active_leases: i64 = connection
        .query_row(
            "SELECT COUNT(*) FROM coordinator_leases
             WHERE channel_id = ?1 AND state = 'active'",
            params![channel_id],
            |row| row.get(0),
        )
        .map_err(|_| AuthError::Internal)?;
    let pending_invitations: i64 = connection
        .query_row(
            "SELECT COUNT(*) FROM invitations
             WHERE channel_id = ?1 AND state = 'pending'",
            params![channel_id],
            |row| row.get(0),
        )
        .map_err(|_| AuthError::Internal)?;
    let devices: Vec<Value> = computers(connection, channel_id)?
        .into_iter()
        .map(|(device_id, last_seen_at)| {
            let unconfirmed = unconfirmed(&last_seen_at);
            json!({
                "device_id": device_id,
                "last_seen_at": last_seen_at,
                "unconfirmed": unconfirmed,
            })
        })
        .collect();
    Ok(json!({
        "participants": participants,
        "agents": agents,
        "messages": messages,
        "review_threads": reviews.0,
        "review_passes": reviews.1,
        "bytes": bytes,
        "uploads_in_progress": uploads_in_progress,
        "active_claims": active_claims,
        "active_leases": active_leases,
        "pending_invitations": pending_invitations,
        "devices": devices,
        "archived_at": phase.archived_at,
        "restore_deadline": phase.restore_deadline,
        "earliest_purge_at": earliest_purge_at,
        "purge_inventory_estimate": purge_inventory_estimate,
        "legal_hold": settings.legal_hold,
        "retention_until": retention_until,
        "second_approver_required": settings.second_approver,
        "backup_expiry": Value::Null,
        "backup_expiry_known": false,
    }))
}

/// The earliest purge time is `max(restore_deadline, archived_at + retention)`.
pub(crate) fn earliest_purge_at(phase: &PhaseRow, settings: &LifecycleConfig) -> Option<String> {
    let mut earliest = phase.restore_deadline.clone();
    if let Some(retention) = retention_until(phase, settings) {
        earliest = Some(match earliest {
            Some(deadline) if deadline >= retention => deadline,
            _ => retention,
        });
    }
    earliest
}

fn retention_until(phase: &PhaseRow, settings: &LifecycleConfig) -> Option<String> {
    if settings.retention_seconds == 0 {
        return None;
    }
    let archived = phase.archived_at.as_deref()?;
    let seconds = crate::server::sessions::parse_rfc3339_seconds(archived)?;
    let base = SystemTime::UNIX_EPOCH + Duration::from_secs(seconds.max(0) as u64);
    Some(rfc3339_utc(
        base + Duration::from_secs(settings.retention_seconds),
    ))
}

/// Counts per known kind, never content, for the purge preview. Also returns
/// `(agents, messages, bytes)` so `impact` reuses the same single-pass scans
/// instead of counting `channel_agents`, `messages`, and `blobs` twice.
fn purge_inventory_estimate(
    connection: &Connection,
    channel_id: &str,
) -> Result<(Value, i64, i64, i64), AuthError> {
    let count = |table: &str, filter: &str| -> Result<i64, AuthError> {
        let sql = format!("SELECT COUNT(*) FROM {table} WHERE channel_id = ?1 {filter}");
        connection
            .query_row(&sql, params![channel_id], |row| row.get(0))
            .map_err(|_| AuthError::Internal)
    };
    let agents = count("channel_agents", "")?;
    let messages = count("messages", "")?;
    let (blobs, bytes): (i64, i64) = connection
        .query_row(
            "SELECT COUNT(*), COALESCE(SUM(size_bytes), 0) FROM blobs WHERE channel_id = ?1",
            params![channel_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .map_err(|_| AuthError::Internal)?;
    let estimate = json!({
        "channel": count("channels", "")?,
        "agent": agents,
        "membership": count("channel_memberships", "")?,
        "invitation": count("invitations", "")?,
        "event": count("events", "")?,
        "message": messages,
        "receipt": count("message_receipts", "")?,
        "attachment": count("message_attachments", "")?,
        "blob": blobs,
        "upload": count("uploads", "")?,
        "lease": count("coordinator_leases", "")?,
        "notice": count("notice_receipts", "")?,
        "coordinator": count("channel_coordinators", "")?,
        "duty": count("named_duties", "")?,
        "proposal": count("transfer_proposals", "")?,
        "preview": count("transition_previews", "")?,
        "override": count("override_audit", "")?,
        "ticket": count("lifecycle_tickets", "")?,
    });
    Ok((estimate, agents, messages, bytes))
}

/// Evaluate authorisation, lifecycle preconditions, and channel-wide impact
/// counts inside one read-only WAL snapshot so the single server writer only
/// performs bounded metadata writes (ARCH49-001).
pub fn prepare_preview(
    connection: &Connection,
    context: &AuthContext,
    input: &PreviewInput,
    now: SystemTime,
    settings: &LifecycleConfig,
) -> Result<PreparedLifecyclePreview, AuthError> {
    if !is_uuid(&input.channel_id) {
        return Err(AuthError::NotFound);
    }
    let now_text = rfc3339_utc(now);
    let transaction = connection
        .unchecked_transaction()
        .map_err(|_| AuthError::Internal)?;
    require_active_member(&transaction, context)?;
    let channel = resolve_channel_any(&transaction, &context.org.org_id, &input.channel_id)?
        .ok_or(AuthError::NotFound)?;
    require_channel_admin(&transaction, context, &channel.channel_id)?;
    let phase = load_phase(&transaction, &channel.channel_id, channel.state)?;
    if phase.phase != input.action.required_phase() {
        return Err(AuthError::LifecycleConflict { phase: phase.phase });
    }
    if input.action == LifecycleAction::Purge {
        require_human_member(&transaction, context)?;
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
    }
    let impact = impact(&transaction, &channel.channel_id, &phase, settings)?;
    Ok(PreparedLifecyclePreview {
        channel_id: channel.channel_id,
        generation: channel.generation,
        phase: phase.phase,
        impact,
    })
}

/// One short transaction that advances the preview revision, mints one ticket
/// and records one audit row. A phase that does not allow the action refuses
/// before any write.
#[cfg(test)]
pub fn preview(
    connection: &mut Connection,
    context: &AuthContext,
    input: &PreviewInput,
    now: SystemTime,
    settings: &LifecycleConfig,
) -> Result<PreviewOutcome, AuthError> {
    preview_with_prepared(connection, context, input, now, settings, None)
}

/// Commit a lifecycle preview ticket inside a short `BEGIN IMMEDIATE`
/// transaction, reusing `prepared` impact counts computed on a pooled WAL
/// reader when the channel generation and lifecycle phase still match
/// (ARCH49-001).
pub fn preview_with_prepared(
    connection: &mut Connection,
    context: &AuthContext,
    input: &PreviewInput,
    now: SystemTime,
    settings: &LifecycleConfig,
    prepared: Option<PreparedLifecyclePreview>,
) -> Result<PreviewOutcome, AuthError> {
    if !is_uuid(&input.channel_id) {
        return Err(AuthError::NotFound);
    }
    let now_text = rfc3339_utc(now);
    let expires_at = rfc3339_utc(now + Duration::from_secs(PREVIEW_TTL_SECONDS));
    let transaction = connection
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|_| AuthError::Internal)?;
    require_active_member(&transaction, context)?;
    let channel = resolve_channel_any(&transaction, &context.org.org_id, &input.channel_id)?
        .ok_or(AuthError::NotFound)?;
    require_channel_admin(&transaction, context, &channel.channel_id)?;
    let phase = load_phase(&transaction, &channel.channel_id, channel.state)?;
    if phase.phase != input.action.required_phase() {
        return Err(AuthError::LifecycleConflict { phase: phase.phase });
    }
    if input.action == LifecycleAction::Purge {
        require_human_member(&transaction, context)?;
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
    }
    let impact = match prepared {
        Some(prepared)
            if prepared.channel_id == channel.channel_id
                && prepared.generation == channel.generation
                && prepared.phase == phase.phase =>
        {
            prepared.impact
        }
        _ => impact(&transaction, &channel.channel_id, &phase, settings)?,
    };
    let preview_revision = phase.preview_revision + 1;
    transaction
        .execute(
            "INSERT INTO channel_lifecycle
             (channel_id, phase, archived_at, restore_deadline, archived_generation,
              preview_revision, updated_at, updated_by_account_id)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
             ON CONFLICT(channel_id) DO UPDATE SET
                 preview_revision = ?6, updated_at = ?7, updated_by_account_id = ?8",
            params![
                &channel.channel_id,
                phase.phase,
                phase.archived_at,
                phase.restore_deadline,
                phase.archived_generation,
                preview_revision,
                now_text,
                context.account_id
            ],
        )
        .map_err(|_| AuthError::Internal)?;
    let ticket_id = Uuid::new_v4().to_string();
    transaction
        .execute(
            "INSERT INTO lifecycle_tickets
             (ticket_id, channel_id, actor_account_id, action, generation,
              preview_revision, created_at, expires_at, consumed_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, NULL)",
            params![
                ticket_id,
                &channel.channel_id,
                context.account_id,
                input.action.as_str(),
                channel.generation,
                preview_revision,
                now_text,
                expires_at
            ],
        )
        .map_err(|_| AuthError::Internal)?;
    let detail = json!({
        "action": input.action.as_str(),
        "ticket_id": ticket_id,
        "preview_revision": preview_revision,
    })
    .to_string();
    transaction
        .execute(
            "INSERT INTO lifecycle_audit
             (audit_id, channel_id, actor_account_id, action, ticket_id,
              preview_revision, generation, detail_json, created_at)
             VALUES (?1, ?2, ?3, 'preview', ?4, ?5, ?6, ?7, ?8)",
            params![
                Uuid::new_v4().to_string(),
                &channel.channel_id,
                context.account_id,
                ticket_id,
                preview_revision,
                channel.generation,
                detail,
                now_text
            ],
        )
        .map_err(|_| AuthError::Internal)?;
    transaction.commit().map_err(|_| AuthError::Internal)?;
    Ok(PreviewOutcome {
        channel_id: channel.channel_id.clone(),
        channel: channel.name.clone(),
        generation: channel.generation,
        phase: phase.phase,
        action: input.action.as_str().to_owned(),
        preview_revision,
        ticket_id,
        expires_at,
        phrase: input.action.phrase(&channel.name, &channel.channel_id),
        impact,
    })
}

pub(crate) fn load_ticket(
    transaction: &Transaction<'_>,
    context: &AuthContext,
    input: &LifecycleInput,
    action: LifecycleAction,
    generation: i64,
    preview_revision: i64,
    now_text: &str,
) -> Result<(), AuthError> {
    let row: Option<(String, String, i64, i64, String, Option<String>)> = transaction
        .query_row(
            "SELECT actor_account_id, action, generation, preview_revision, expires_at, consumed_at
             FROM lifecycle_tickets WHERE ticket_id = ?1 AND channel_id = ?2",
            params![input.ticket_id, input.channel_id],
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
        .optional()
        .map_err(|_| AuthError::Internal)?;
    let Some((actor, ticket_action, ticket_generation, ticket_revision, expires_at, consumed_at)) =
        row
    else {
        return Err(AuthError::StalePreview { reason: "consumed" });
    };
    if actor != context.account_id || ticket_action != action.as_str() {
        return Err(AuthError::StalePreview {
            reason: "revision_changed",
        });
    }
    if consumed_at.is_some() {
        return Err(AuthError::StalePreview { reason: "consumed" });
    }
    if expires_at.as_str() <= now_text {
        return Err(AuthError::StalePreview { reason: "expired" });
    }
    if ticket_generation != generation || ticket_revision != preview_revision {
        return Err(AuthError::StalePreview {
            reason: "revision_changed",
        });
    }
    Ok(())
}

pub(crate) fn consume_ticket(
    transaction: &Transaction<'_>,
    input: &LifecycleInput,
    now_text: &str,
) -> Result<(), AuthError> {
    let updated = transaction
        .execute(
            "UPDATE lifecycle_tickets SET consumed_at = ?1
             WHERE ticket_id = ?2 AND consumed_at IS NULL",
            params![now_text, input.ticket_id],
        )
        .map_err(|_| AuthError::Internal)?;
    if updated != 1 {
        return Err(AuthError::StalePreview { reason: "consumed" });
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)] // Explicit audit inputs keep one row readable.
pub(crate) fn write_audit(
    transaction: &Transaction<'_>,
    context: &AuthContext,
    channel_id: &str,
    action: &str,
    ticket_id: Option<&str>,
    preview_revision: i64,
    generation: i64,
    detail: &Value,
    now_text: &str,
) -> Result<(), AuthError> {
    let detail_json = detail.to_string();
    if detail_json.len() > 4096 {
        return Err(AuthError::Internal);
    }
    transaction
        .execute(
            "INSERT INTO lifecycle_audit
             (audit_id, channel_id, actor_account_id, action, ticket_id,
              preview_revision, generation, detail_json, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            params![
                Uuid::new_v4().to_string(),
                channel_id,
                context.account_id,
                action,
                ticket_id,
                preview_revision,
                generation,
                detail_json,
                now_text
            ],
        )
        .map_err(|_| AuthError::Internal)?;
    Ok(())
}

fn publish_after_commit(
    hints: Option<&StreamHub>,
    context: &AuthContext,
    channel_id: &str,
    head_seq: i64,
    generation: i64,
) {
    if let Some(hints) = hints {
        hints.publish_hint(&context.org.org_id, channel_id, head_seq, generation);
    }
}

/// Archive one channel. One `BEGIN IMMEDIATE` transaction moves the lifecycle
/// from open to archived, advances the generation, ends every active role
/// lease while keeping the holder and revision, appends one event and writes
/// the receipt. Pending invitations stay pending but cannot be redeemed while
/// the channel is not open.
pub fn archive(
    connection: &mut Connection,
    context: &AuthContext,
    input: &LifecycleInput,
    now: SystemTime,
    settings: &LifecycleConfig,
    hints: Option<&StreamHub>,
) -> Result<ArchiveOutcome, AuthError> {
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
        &["archive"],
    )? {
        let mut outcome: ArchiveOutcome =
            serde_json::from_str(&result_json).map_err(|_| AuthError::Internal)?;
        outcome.replayed = true;
        transaction.commit().map_err(|_| AuthError::Internal)?;
        return Ok(outcome);
    }
    require_active_member(&transaction, context)?;
    let channel = resolve_channel_any(&transaction, &context.org.org_id, &input.channel_id)?
        .ok_or(AuthError::NotFound)?;
    require_channel_admin(&transaction, context, &channel.channel_id)?;
    let phase = load_phase(&transaction, &channel.channel_id, channel.state)?;
    if phase.phase != "open" {
        return Err(AuthError::LifecycleConflict { phase: phase.phase });
    }
    load_ticket(
        &transaction,
        context,
        input,
        LifecycleAction::Archive,
        channel.generation,
        phase.preview_revision,
        &now_text,
    )?;
    let phrase = LifecycleAction::Archive.phrase(&channel.name, &channel.channel_id);
    if input.confirm != phrase {
        return Err(AuthError::ConfirmationRequired);
    }
    approvals::require(
        &transaction,
        context,
        &channel.channel_id,
        "archive",
        Some(&input.ticket_id),
        &expected_digest,
        json!({ "channel": channel.name }),
        now,
    )?;
    consume_ticket(&transaction, input, &now_text)?;
    let restore_deadline = rfc3339_utc(now + Duration::from_secs(settings.restore_window_seconds));
    let updated = transaction
        .execute(
            "UPDATE channel_lifecycle
             SET phase = 'archived', archived_at = ?1, restore_deadline = ?2,
                 archived_generation = ?3, updated_at = ?1,
                 updated_by_account_id = ?4
             WHERE channel_id = ?5 AND phase = 'open'",
            params![
                now_text,
                restore_deadline,
                channel.generation,
                context.account_id,
                &channel.channel_id
            ],
        )
        .map_err(|_| AuthError::Internal)?;
    if updated != 1 {
        return Err(AuthError::LifecycleConflict {
            phase: "archived".to_owned(),
        });
    }
    crate::server::transitions::close_open_proposals(
        &transaction,
        context,
        &channel.channel_id,
        &now_text,
    )?;
    let generation = channel.generation + 1;
    transaction
        .execute(
            "UPDATE channels SET state = 'archived', generation = ?2 WHERE channel_id = ?1",
            params![&channel.channel_id, generation],
        )
        .map_err(|_| AuthError::Internal)?;
    coordination::end_all_active_for_archive(&transaction, &channel.channel_id)?;
    let attribution = sessions::attribution_for(&transaction, context, &channel.channel_id)?;
    // Nobody can renew, release or end anything until a restore, so it ends
    // now. An action that was under way is kept as uncertain.
    transaction
        .execute(
            "UPDATE agent_sessions SET ended_at = ?1
             WHERE channel_id = ?2 AND ended_at IS NULL AND revoked_at IS NULL",
            params![now_text, &channel.channel_id],
        )
        .map_err(|_| AuthError::Internal)?;
    crate::server::claims::end_claims_of_closed_sessions(
        &transaction,
        "s.channel_id = ?1 AND c.channel_id = ?1",
        &[&channel.channel_id],
        &now_text,
    )?;
    let payload = json!({
        "archived_at": now_text,
        "restore_deadline": restore_deadline,
        "generation": generation,
        "actor_account_id": context.account_id,
    })
    .to_string();
    let event = append_in_transaction(
        &transaction,
        &channel.channel_id,
        events::CHANNEL_ARCHIVED,
        &payload,
        Some(&attribution),
        &now_text,
    )
    .map_err(append_error)?;
    write_audit(
        &transaction,
        context,
        &channel.channel_id,
        "archive",
        Some(&input.ticket_id),
        phase.preview_revision,
        generation,
        &json!({
            "archived_at": now_text,
            "restore_deadline": restore_deadline,
            "generation": generation,
        }),
        &now_text,
    )?;
    let outcome = ArchiveOutcome {
        state: "archived".to_owned(),
        generation,
        archived_at: now_text.clone(),
        restore_deadline: restore_deadline.clone(),
        event_id: event.event_id.clone(),
        replayed: false,
    };
    write_receipt(
        &transaction,
        &channel.channel_id,
        &context.account_id,
        None,
        &input.operation_id,
        &expected_digest,
        "archive",
        &json!({
            "state": "archived",
            "generation": generation,
            "archived_at": now_text,
            "restore_deadline": restore_deadline,
            "event_id": event.event_id,
            "replayed": false,
        }),
        &now_text,
    )?;
    transaction.commit().map_err(|_| AuthError::Internal)?;
    publish_after_commit(hints, context, &channel.channel_id, event.seq, generation);
    Ok(outcome)
}

/// Restore one archived channel. One transaction reopens it, advances the
/// generation, revokes every pending invitation, ends leases and clears the
/// coordinator to vacant with revision + 1 and no new lease. The server never
/// starts a client binding.
pub fn restore(
    connection: &mut Connection,
    context: &AuthContext,
    input: &LifecycleInput,
    now: SystemTime,
    hints: Option<&StreamHub>,
) -> Result<RestoreOutcome, AuthError> {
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
        &["restore"],
    )? {
        let mut outcome: RestoreOutcome =
            serde_json::from_str(&result_json).map_err(|_| AuthError::Internal)?;
        outcome.replayed = true;
        transaction.commit().map_err(|_| AuthError::Internal)?;
        return Ok(outcome);
    }
    require_active_member(&transaction, context)?;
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
        LifecycleAction::Restore,
        channel.generation,
        phase.preview_revision,
        &now_text,
    )?;
    let phrase = LifecycleAction::Restore.phrase(&channel.name, &channel.channel_id);
    if input.confirm != phrase {
        return Err(AuthError::ConfirmationRequired);
    }
    consume_ticket(&transaction, input, &now_text)?;
    let updated = transaction
        .execute(
            "UPDATE channel_lifecycle
             SET phase = 'open', archived_at = NULL, restore_deadline = NULL,
                 updated_at = ?1, updated_by_account_id = ?2
             WHERE channel_id = ?3 AND phase = 'archived'",
            params![now_text, context.account_id, &channel.channel_id],
        )
        .map_err(|_| AuthError::Internal)?;
    if updated != 1 {
        return Err(AuthError::LifecycleConflict {
            phase: "open".to_owned(),
        });
    }
    crate::server::transitions::close_open_proposals(
        &transaction,
        context,
        &channel.channel_id,
        &now_text,
    )?;
    let generation = channel.generation + 1;
    transaction
        .execute(
            "UPDATE channels SET state = 'open', generation = ?2 WHERE channel_id = ?1",
            params![&channel.channel_id, generation],
        )
        .map_err(|_| AuthError::Internal)?;
    let invalidated_invitations = transaction
        .execute(
            "UPDATE invitations SET state = 'revoked'
             WHERE channel_id = ?1 AND state = 'pending'",
            params![&channel.channel_id],
        )
        .map_err(|_| AuthError::Internal)? as i64;
    coordination::end_all_active_for_archive(&transaction, &channel.channel_id)?;
    let coordinator_revision =
        coordination::restore_vacancy(&transaction, context, &channel.channel_id, &now_text)?;
    let attribution = sessions::attribution_for(&transaction, context, &channel.channel_id)?;
    let payload = json!({
        "restored_at": now_text,
        "generation": generation,
        "invalidated_invitations": invalidated_invitations,
        "coordinator_revision": coordinator_revision,
        "actor_account_id": context.account_id,
    })
    .to_string();
    let event = append_in_transaction(
        &transaction,
        &channel.channel_id,
        events::CHANNEL_RESTORED,
        &payload,
        Some(&attribution),
        &now_text,
    )
    .map_err(append_error)?;
    write_audit(
        &transaction,
        context,
        &channel.channel_id,
        "restore",
        Some(&input.ticket_id),
        phase.preview_revision,
        generation,
        &json!({
            "restored_at": now_text,
            "generation": generation,
            "invalidated_invitations": invalidated_invitations,
            "coordinator_revision": coordinator_revision,
        }),
        &now_text,
    )?;
    let outcome = RestoreOutcome {
        state: "open".to_owned(),
        generation,
        restored_at: now_text.clone(),
        invalidated_invitations,
        coordinator_revision,
        event_id: event.event_id.clone(),
        replayed: false,
    };
    write_receipt(
        &transaction,
        &channel.channel_id,
        &context.account_id,
        None,
        &input.operation_id,
        &expected_digest,
        "restore",
        &json!({
            "state": "open",
            "generation": generation,
            "restored_at": now_text,
            "invalidated_invitations": invalidated_invitations,
            "coordinator_revision": coordinator_revision,
            "event_id": event.event_id,
            "replayed": false,
        }),
        &now_text,
    )?;
    transaction.commit().map_err(|_| AuthError::Internal)?;
    publish_after_commit(hints, context, &channel.channel_id, event.seq, generation);
    Ok(outcome)
}

struct LatestPurgeJob {
    job_id: String,
    phase: String,
    outcome: Option<String>,
    error_class: Option<String>,
    completed_at: Option<String>,
    report_json: Option<String>,
}

/// One bounded control-plane read for a channel or organisation administrator.
/// The recorded purge requester and any recorded second approver keep the
/// content-free read while the channel is `purging` (their channel memberships
/// are revoked by the job) and after the channel row is deleted, provided they
/// remain active organisation members. Everyone else keeps the uniform 404.
pub fn status(
    connection: &Connection,
    context: &AuthContext,
    channel_id: &str,
) -> Result<LifecycleStatus, AuthError> {
    if !is_uuid(channel_id) {
        return Err(AuthError::NotFound);
    }
    let Some(channel) = resolve_channel_any(connection, &context.org.org_id, channel_id)? else {
        // The purge job deletes the channel row together with its lifecycle
        // row; the durable job and tombstone remain. Only a recorded purge
        // operator may read the terminal status.
        return purged_status(connection, context, channel_id);
    };
    let phase = load_phase_read(connection, &channel.channel_id, channel.state)?;
    let recorded_operator = phase.phase == "purging"
        && crate::server::purge::is_purge_operator_for_channel(
            connection,
            &context.org.org_id,
            &channel.channel_id,
            &context.account_id,
        )?;
    if !recorded_operator {
        require_channel_admin_read(connection, context, &channel.channel_id)?;
    }
    let (holder, revision): (Option<String>, i64) = connection
        .query_row(
            "SELECT holder_agent_id, revision FROM channel_coordinators
             WHERE channel_id = ?1",
            params![&channel.channel_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .map_err(|_| AuthError::Internal)?
        .unwrap_or((None, 0));
    let devices = devices_read(
        connection,
        &channel.channel_id,
        phase.archived_at.as_deref(),
    )?;
    let unconfirmed_devices = devices
        .iter()
        .filter(|device| device.get("unconfirmed").and_then(Value::as_bool) == Some(true))
        .count() as i64;
    let pending_invitations: i64 = connection
        .query_row(
            "SELECT COUNT(*) FROM invitations
             WHERE channel_id = ?1 AND state = 'pending'",
            params![&channel.channel_id],
            |row| row.get(0),
        )
        .map_err(|_| AuthError::Internal)?;
    let latest_job: Option<LatestPurgeJob> = connection
        .query_row(
            "SELECT job_id, phase, outcome, error_class, completed_at, report_json
                 FROM purge_jobs WHERE channel_id = ?1
                 ORDER BY created_at DESC, job_id DESC LIMIT 1",
            params![&channel.channel_id],
            |row| {
                Ok(LatestPurgeJob {
                    job_id: row.get(0)?,
                    phase: row.get(1)?,
                    outcome: row.get(2)?,
                    error_class: row.get(3)?,
                    completed_at: row.get(4)?,
                    report_json: row.get(5)?,
                })
            },
        )
        .optional()
        .map_err(|_| AuthError::Internal)?;
    let (purge_job, residual) = match latest_job {
        Some(job) => {
            let report: Value = job
                .report_json
                .as_deref()
                .and_then(|text| serde_json::from_str(text).ok())
                .unwrap_or_else(|| json!({}));
            let residual = residual_from_report(&report);
            (
                Some(json!({
                    "job_id": job.job_id,
                    "phase": job.phase,
                    "outcome": job.outcome,
                    "error_class": job.error_class,
                    "completed_at": job.completed_at,
                })),
                residual,
            )
        }
        None => (None, None),
    };
    let last_audit: Option<Value> = connection
        .query_row(
            "SELECT audit_id, action, preview_revision, generation, created_at
             FROM lifecycle_audit WHERE channel_id = ?1
             ORDER BY created_at DESC, audit_id DESC LIMIT 1",
            params![&channel.channel_id],
            |row| {
                Ok(json!({
                    "audit_id": row.get::<_, String>(0)?,
                    "action": row.get::<_, String>(1)?,
                    "preview_revision": row.get::<_, i64>(2)?,
                    "generation": row.get::<_, i64>(3)?,
                    "created_at": row.get::<_, String>(4)?,
                }))
            },
        )
        .optional()
        .map_err(|_| AuthError::Internal)?;
    Ok(LifecycleStatus {
        channel_id: channel.channel_id.clone(),
        channel: channel.name.clone(),
        generation: channel.generation,
        phase: phase.phase,
        archived_at: phase.archived_at,
        restore_deadline: phase.restore_deadline,
        preview_revision: phase.preview_revision,
        archived_generation: phase.archived_generation,
        coordinator: CoordinatorStatus {
            holder_agent_id: holder,
            revision,
        },
        devices,
        unconfirmed_devices,
        pending_invitations,
        purge_job,
        residual,
        last_audit,
    })
}

/// The terminal, content-free status of a channel whose row the purge job
/// deleted. Only the recorded requester or second approver (while an active
/// organisation member) may read it; every other caller is the uniform 404.
fn purged_status(
    connection: &Connection,
    context: &AuthContext,
    channel_id: &str,
) -> Result<LifecycleStatus, AuthError> {
    type PurgedJobRow = (
        String,
        String,
        String,
        Option<String>,
        i64,
        String,
        Option<String>,
        Option<String>,
        Option<String>,
        String,
    );
    let row: Option<PurgedJobRow> = connection
        .query_row(
            "SELECT job_id, org_id, actor_account_id, second_approver_account_id,
                    generation, phase, outcome, error_class, completed_at, report_json
             FROM purge_jobs WHERE channel_id = ?1 AND org_id = ?2
             ORDER BY created_at DESC, job_id DESC LIMIT 1",
            params![channel_id, &context.org.org_id],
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
                ))
            },
        )
        .optional()
        .map_err(|_| AuthError::Internal)?;
    let Some((
        job_id,
        org_id,
        actor_account_id,
        second_approver,
        generation,
        phase,
        outcome,
        error_class,
        completed_at,
        report_json,
    )) = row
    else {
        return Err(AuthError::NotFound);
    };
    let recorded = context.account_id == actor_account_id
        || second_approver.as_deref() == Some(context.account_id.as_str());
    if !recorded
        || !crate::server::purge::active_org_member(connection, &org_id, &context.account_id)?
    {
        return Err(AuthError::NotFound);
    }
    let report: Value = serde_json::from_str(&report_json).unwrap_or_else(|_| json!({}));
    let residual = residual_from_report(&report);
    let archived_at: Option<Option<String>> = connection
        .query_row(
            "SELECT archived_at FROM channel_tombstones WHERE channel_id = ?1",
            params![channel_id],
            |row| row.get(0),
        )
        .optional()
        .map_err(|_| AuthError::Internal)?;
    let last_audit: Option<Value> = connection
        .query_row(
            "SELECT audit_id, action, preview_revision, generation, created_at
             FROM lifecycle_audit WHERE channel_id = ?1
             ORDER BY created_at DESC, audit_id DESC LIMIT 1",
            params![channel_id],
            |row| {
                Ok(json!({
                    "audit_id": row.get::<_, String>(0)?,
                    "action": row.get::<_, String>(1)?,
                    "preview_revision": row.get::<_, i64>(2)?,
                    "generation": row.get::<_, i64>(3)?,
                    "created_at": row.get::<_, String>(4)?,
                }))
            },
        )
        .optional()
        .map_err(|_| AuthError::Internal)?;
    let terminal_phase = if outcome.as_deref() == Some("removed") {
        // `purged` is a display-only terminal phase: S7-R9 keeps it out of the
        // `channel_lifecycle` CHECK and the tombstone is the durable record.
        "purged".to_owned()
    } else {
        phase.clone()
    };
    Ok(LifecycleStatus {
        channel_id: channel_id.to_owned(),
        channel: String::new(),
        generation,
        phase: terminal_phase,
        archived_at: archived_at.flatten(),
        restore_deadline: None,
        preview_revision: 0,
        archived_generation: None,
        coordinator: CoordinatorStatus {
            holder_agent_id: None,
            revision: 0,
        },
        devices: Vec::new(),
        unconfirmed_devices: 0,
        pending_invitations: 0,
        purge_job: Some(json!({
            "job_id": job_id,
            "phase": phase,
            "outcome": outcome,
            "error_class": error_class,
            "completed_at": completed_at,
        })),
        residual,
        last_audit,
    })
}

fn load_phase_read(
    connection: &Connection,
    channel_id: &str,
    state: ChannelState,
) -> Result<PhaseRow, AuthError> {
    let row: Option<PhaseTuple> = connection
        .query_row(
            "SELECT phase, archived_at, restore_deadline, archived_generation, preview_revision
             FROM channel_lifecycle WHERE channel_id = ?1",
            params![channel_id],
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
    match row {
        Some((phase, archived_at, restore_deadline, archived_generation, preview_revision)) => {
            Ok(PhaseRow {
                phase,
                archived_at,
                restore_deadline,
                archived_generation,
                preview_revision,
            })
        }
        None => Ok(PhaseRow {
            phase: state.as_str().to_owned(),
            archived_at: None,
            restore_deadline: None,
            archived_generation: None,
            preview_revision: 0,
        }),
    }
}

/// The computers of the members, which may hold a copy of the messages. A web
/// browser keeps none, so its entry is left out.
pub(crate) fn computers(
    connection: &Connection,
    channel_id: &str,
) -> Result<Vec<(String, String)>, AuthError> {
    let mut statement = connection
        .prepare(
            "SELECT DISTINCT d.device_id, d.last_seen_at
             FROM devices d
             JOIN channel_memberships m ON m.account_id = d.account_id
             JOIN channels c ON c.channel_id = m.channel_id
             WHERE m.channel_id = ?1 AND m.state = 'active' AND d.revoked_at IS NULL
               AND COALESCE(d.platform, '') <> 'web'
               -- One disconnected from the organisation may still hold a copy.
               AND EXISTS(SELECT 1 FROM device_org_grants g
                          WHERE g.device_id = d.device_id AND g.org_id = c.org_id)
             ORDER BY d.last_seen_at, d.device_id LIMIT 100",
        )
        .map_err(|_| AuthError::Internal)?;
    statement
        .query_map(params![channel_id], |row| Ok((row.get(0)?, row.get(1)?)))
        .and_then(Iterator::collect)
        .map_err(|_| AuthError::Internal)
}

fn devices_read(
    connection: &Connection,
    channel_id: &str,
    archived_at: Option<&str>,
) -> Result<Vec<Value>, AuthError> {
    let list = computers(connection, channel_id)?;
    Ok(list
        .into_iter()
        .map(|(device_id, last_seen_at)| {
            let unconfirmed =
                matches!(archived_at, Some(archived) if last_seen_at.as_str() < archived);
            json!({
                "device_id": device_id,
                "last_seen_at": last_seen_at,
                "unconfirmed": unconfirmed,
            })
        })
        .collect())
}

fn require_channel_admin_read(
    connection: &Connection,
    context: &AuthContext,
    channel_id: &str,
) -> Result<(), AuthError> {
    if crate::server::membership::is_org_admin(connection, context)? {
        return Ok(());
    }
    let membership =
        crate::server::membership::channel_membership(connection, channel_id, &context.account_id)?
            .ok_or(AuthError::NotFound)?;
    if membership.state != "active" {
        return Err(AuthError::NotFound);
    }
    if membership.role != crate::server::membership::ChannelRole::Admin {
        return Err(AuthError::Forbidden);
    }
    Ok(())
}

/// Build the public `residual` report from `purge_jobs.report_json` without
/// fabricating zeros for unobserved or failed fields (3SM39-02). Returns
/// `None` before any observation has been recorded (empty `{}`).
fn residual_from_report(report: &Value) -> Option<Value> {
    let object = report.as_object()?;
    if object.is_empty() {
        return None;
    }
    let opt_i64 = |key: &str| {
        object
            .get(key)
            .and_then(Value::as_i64)
            .map(Value::from)
            .unwrap_or(Value::Null)
    };
    Some(json!({
        "live_rows": opt_i64("live_rows"),
        "staged_bytes": opt_i64("staged_bytes"),
        "payload_files": opt_i64("payload_files"),
        "open_file_handles": opt_i64("open_file_handles"),
        "held_backups": object.get("held_backups").cloned().unwrap_or(Value::Null),
        "sqlite_free_pages": opt_i64("sqlite_free_pages"),
        "wal_bytes": opt_i64("wal_bytes"),
        "snapshots": object.get("snapshots").and_then(Value::as_str).unwrap_or("unknown"),
        "off_host_backups": object.get("off_host_backups").and_then(Value::as_str).unwrap_or("unknown"),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn residual_from_report_preserves_none_and_unobserved_nulls() {
        // Empty report before purge verification yields None (not fabricated zeros).
        assert_eq!(residual_from_report(&json!({})), None);

        // Failed purge report with null live_rows/files preserves null instead of 0.
        let failed = json!({
            "live_rows": null,
            "staged_bytes": null,
            "payload_files": null,
            "open_file_handles": 1,
            "held_backups": null,
            "wal_bytes": 4096,
            "snapshots": "unknown",
            "off_host_backups": "unknown",
        });
        let parsed = residual_from_report(&failed).expect("non-empty report");
        assert_eq!(parsed["live_rows"], Value::Null);
        assert_eq!(parsed["staged_bytes"], Value::Null);
        assert_eq!(parsed["payload_files"], Value::Null);
        assert_eq!(parsed["sqlite_free_pages"], Value::Null);
        assert_eq!(parsed["open_file_handles"], json!(1));
        assert_eq!(parsed["wal_bytes"], json!(4096));

        // Verified zero report keeps exact integer zeros.
        let verified = json!({
            "live_rows": 0,
            "staged_bytes": 0,
            "payload_files": 0,
            "open_file_handles": 0,
            "held_backups": 0,
            "sqlite_free_pages": 4,
            "wal_bytes": 0,
            "snapshots": "unknown",
            "off_host_backups": "unknown",
        });
        let parsed = residual_from_report(&verified).expect("verified report");
        assert_eq!(parsed["live_rows"], json!(0));
        assert_eq!(parsed["staged_bytes"], json!(0));
        assert_eq!(parsed["payload_files"], json!(0));
        assert_eq!(parsed["sqlite_free_pages"], json!(4));
    }

    #[test]
    fn cycle49_lifecycle_preview_uses_wal_prepared_impact_and_purge_jobs_index() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("server.sqlite3");
        let mut writer = crate::server::db::open_plain(&db_path).expect("open writer");
        crate::server::migrate::run(&mut writer).expect("migrate");

        // ARCH49-002: all three purge_jobs channel_id queries must use
        // purge_jobs_by_channel without scanning purge_jobs or a temp B-tree.
        let plan_for = |sql: &str, args: &[&dyn rusqlite::ToSql]| -> String {
            writer
                .prepare(&format!("EXPLAIN QUERY PLAN {sql}"))
                .unwrap()
                .query_map(rusqlite::params_from_iter(args.iter().copied()), |r| {
                    r.get::<_, String>(3)
                })
                .unwrap()
                .map(|r| r.unwrap())
                .collect::<Vec<_>>()
                .join("\n")
        };
        let ch_arg = "11111111-1111-4111-8111-111111111111";
        let org_arg = "22222222-2222-4222-8222-222222222222";
        let acc_arg = "33333333-3333-4333-8333-333333333333";
        for (name, sql, args) in [
            (
                "lifecycle::status",
                "SELECT job_id, phase, outcome, error_class, completed_at, report_json
                 FROM purge_jobs WHERE channel_id = ?1
                 ORDER BY created_at DESC, job_id DESC LIMIT 1",
                &[&ch_arg as &dyn rusqlite::ToSql][..],
            ),
            (
                "lifecycle::purged_status",
                "SELECT job_id, org_id, actor_account_id, second_approver_account_id,
                        generation, phase, outcome, error_class, completed_at, report_json
                 FROM purge_jobs WHERE channel_id = ?1 AND org_id = ?2
                 ORDER BY created_at DESC, job_id DESC LIMIT 1",
                &[&ch_arg as &dyn rusqlite::ToSql, &org_arg],
            ),
            (
                "purge::is_purge_operator_for_channel",
                "SELECT EXISTS(
                     SELECT 1 FROM purge_jobs
                     WHERE channel_id = ?1 AND org_id = ?2
                       AND (actor_account_id = ?3 OR second_approver_account_id = ?3)
                 )",
                &[&ch_arg as &dyn rusqlite::ToSql, &org_arg, &acc_arg],
            ),
        ] {
            let plan = plan_for(sql, args);
            assert!(
                plan.contains("purge_jobs_by_channel")
                    && !plan.contains("SCAN purge_jobs")
                    && !plan.contains("TEMP B-TREE"),
                "{name} must use purge_jobs_by_channel without SCAN or TEMP B-TREE:\n{plan}"
            );
        }

        // ARCH49-001: seed one org, admin, channel, agent, message, and blob;
        // prepare_preview on a WAL reader computes deduplicated impact, and
        // preview_with_prepared commits on the writer with zero COUNT/SUM scans.
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(1_800_000_000);
        let now_text = rfc3339_utc(now);
        let setup = crate::server::people::setup(
            &mut writer,
            &crate::server::people::SetupInput {
                organisation: "Acme".to_owned(),
                person: "Alice".to_owned(),
                public_origin: Some("https://chat.example.com".to_owned()),
            },
            now,
        )
        .expect("setup");
        let org_id = setup.org_id;
        let account_id = setup.account_id;
        let device_id = Uuid::new_v4().to_string();
        let message_id = Uuid::new_v4().to_string();
        let blob_id = Uuid::new_v4().to_string();

        writer
            .execute(
                "INSERT INTO devices (device_id, account_id, hostname_label, platform, created_at, updated_at, last_seen_at)
                 VALUES (?1, ?2, 'host', 'linux', ?3, ?3, ?3)",
                params![&device_id, &account_id, &now_text],
            )
            .unwrap();
        let context = AuthContext {
            org: crate::server::context::OrgContext {
                org_id: org_id.clone(),
                name: "Acme".to_owned(),
                role: crate::server::context::OrgRole::Admin,
                kind: crate::server::context::OrgKind::Human,
            },
            account_id: account_id.clone(),
            device_id: device_id.clone(),
            credential_id: "cred".to_owned(),
            token_hash: None,
            expires_at: rfc3339_utc(now + Duration::from_secs(3600)),
        };
        let created = crate::server::membership::create_channel(
            &mut writer,
            &context,
            &crate::server::membership::CreateChannelInput {
                name: "ops".to_owned(),
                display_name: None,
                visibility: crate::server::membership::ChannelVisibility::Private,
                history_policy: crate::server::membership::HistoryPolicy::Full,
                agent_name: "bot".to_owned(),
                operation_id: None,
                join_existing: false,
            },
            now,
        )
        .expect("create channel");
        let channel_id = created.channel.channel_id;
        let agent_id = created.agent_id;
        writer
            .execute(
                "INSERT INTO messages (channel_id, message_id, thread_id, parent_id, sender_agent_id, recipient_agent_id, kind, requires_response, subject, body, created_at)
                 VALUES (?1, ?2, ?2, NULL, ?3, NULL, 'question', 0, 'Hi', 'Body', ?4)",
                params![&channel_id, &message_id, &agent_id, &now_text],
            )
            .unwrap();
        writer
            .execute(
                "INSERT INTO blobs (blob_id, channel_id, size_bytes, sha256, created_at)
                 VALUES (?1, ?2, 123, ?3, ?4)",
                params![&blob_id, &channel_id, "a".repeat(64), &now_text],
            )
            .unwrap();

        let input = PreviewInput {
            channel_id: channel_id.clone(),
            action: LifecycleAction::Archive,
        };
        let settings = LifecycleConfig::default();

        // Prepare impact on a read-only WAL reader connection.
        let reader = Connection::open_with_flags(
            &db_path,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .expect("open wal reader");
        let prepared =
            prepare_preview(&reader, &context, &input, now, &settings).expect("prepare preview");
        assert_eq!(prepared.impact["agents"], json!(1));
        assert_eq!(prepared.impact["messages"], json!(1));
        assert_eq!(prepared.impact["bytes"], json!(123));
        assert_eq!(
            prepared.impact["purge_inventory_estimate"]["blob"],
            json!(1)
        );

        // Insert a second message AFTER prepare_preview and BEFORE
        // preview_with_prepared: if the writer re-ran impact() inside
        // BEGIN IMMEDIATE instead of reusing prepared.impact, messages would
        // read 2 instead of 1.
        let msg2 = Uuid::new_v4().to_string();
        writer
            .execute(
                "INSERT INTO messages (channel_id, message_id, thread_id, parent_id, sender_agent_id, recipient_agent_id, kind, requires_response, subject, body, created_at)
                 VALUES (?1, ?2, ?2, NULL, ?3, NULL, 'question', 0, 'Hi2', 'Body2', ?4)",
                params![&channel_id, &msg2, &agent_id, &now_text],
            )
            .unwrap();

        let outcome = preview_with_prepared(
            &mut writer,
            &context,
            &input,
            now,
            &settings,
            Some(prepared),
        )
        .expect("preview with prepared");
        assert_eq!(outcome.preview_revision, 1);
        assert_eq!(
            outcome.impact["messages"],
            json!(1),
            "writer preview_with_prepared must reuse WAL-prepared impact without re-scanning messages"
        );
        assert_eq!(outcome.impact["agents"], json!(1));
        assert_eq!(outcome.impact["bytes"], json!(123));

        // Direct fallback preview without prepared still reflects latest counts (2 messages).
        let fallback = preview(&mut writer, &context, &input, now, &settings).expect("fallback");
        assert_eq!(fallback.preview_revision, 2);
        assert_eq!(fallback.impact["messages"], json!(2));
    }
}
