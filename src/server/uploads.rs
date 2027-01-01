//! Resumable attachment transport for the server (F-029).
//!
//! A reservation, an offset-checked chunk commit, a completion and a
//! cancellation each run in one short writer transaction. File work (stage
//! append, hashing, rename and fsync) runs on the request's blocking task, never
//! inside a transaction, so the single writer is never held while bytes move.
//!
//! Every chunk rechecks the caller's account, channel membership, agent
//! assignment, channel generation and channel state (S5-R8). An upload ID alone
//! grants nothing. A published attachment is immutable, and a download rechecks
//! the token, device grant and membership at least every 16 MiB or 30 s.

use crate::attachments;
use crate::server::context::AuthContext;
use crate::server::error::AuthError;
use crate::server::events::rfc3339_utc;
use crate::server::is_uuid;
use crate::server::membership::{ChannelState, require_active_member, resolve_channel};
use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};
use uuid::Uuid;

/// S5-R1: one upload chunk is at most 1 MiB. The route enforces the same limit
/// as its own body cap before any stage write.
pub const MAX_CHUNK_BYTES: usize = 1024 * 1024;
/// The per-file pilot bound (resolved decision 7).
pub const MAX_FILE_BYTES: u64 = crate::contract::ATTACHMENT_BYTES;
/// The per-message pilot bound (resolved decision 7).
pub const MAX_MESSAGE_BYTES: u64 = crate::contract::MESSAGE_BYTES;
pub const MAX_MESSAGE_FILES: usize = crate::contract::ATTACHMENTS_MAX;
/// The channel in-flight bound over `reserved` and `uploading` bytes, plus any
/// completed upload whose blob is not yet published.
pub const MAX_CHANNEL_IN_FLIGHT: u64 = 1024 * 1024 * 1024;
/// The sliding reservation lifetime (S5-R2 keeps F-026's 24 hours).
pub const EXPIRY_SECONDS: u64 = 24 * 60 * 60;
/// S5-R8: a download rechecks authorisation at least this often.
pub const RECHECK_BYTES: u64 = 16 * 1024 * 1024;
pub const RECHECK_INTERVAL: Duration = Duration::from_secs(30);
/// Bytes per streamed download chunk.
pub const DOWNLOAD_CHUNK_BYTES: usize = 64 * 1024;
/// Pilot disk thresholds: alert at 70% used, refuse a bulk reservation at 85%.
pub const DISK_ALERT_PERCENT: u64 = 70;
pub const DISK_REFUSE_PERCENT: u64 = 85;

pub const FILES_DIR: &str = "files";
pub const STAGE_DIR: &str = "stage";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReservationInput {
    pub operation_id: String,
    pub message_id: String,
    pub generation: i64,
    pub session_id: String,
    pub manifest_index: i64,
    pub name: String,
    pub size_bytes: u64,
    pub sha256: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReservationResult {
    pub upload_id: String,
    pub offset: u64,
    pub size_bytes: u64,
    pub sha256: String,
    pub state: String,
    pub expires_at: String,
    pub blob_id: Option<String>,
    /// A replay of an expired, cancelled or failed reservation restarts at
    /// zero; the route removes the stale stage after the transaction commits.
    pub reset_stage: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UploadStatus {
    pub upload_id: String,
    pub name: String,
    pub manifest_index: u32,
    pub channel_id: String,
    pub offset: u64,
    pub size_bytes: u64,
    pub sha256: String,
    pub state: String,
    pub expires_at: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompleteResult {
    pub upload_id: String,
    pub blob_id: String,
    pub size_bytes: u64,
    pub sha256: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttachmentInput {
    pub upload_id: String,
    pub manifest_index: i64,
    pub name: String,
    pub size_bytes: u64,
    pub sha256: String,
}

/// One committed attachment joined from server schema 007 for a page.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttachmentRecord {
    pub index: i64,
    pub blob_id: String,
    pub name: String,
    pub size_bytes: u64,
    pub sha256: String,
}

/// The authorised target of one download request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DownloadRecord {
    pub blob_id: String,
    pub name: String,
    pub size_bytes: u64,
    pub sha256: String,
    pub channel_id: String,
    pub agent_id: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Headroom {
    pub available: u64,
    pub total: u64,
}

struct UploadRow {
    upload_id: String,
    channel_id: String,
    generation: i64,
    message_id: String,
    name: String,
    manifest_index: u32,
    size_bytes: u64,
    sha256: String,
    state: String,
    durable_offset: u64,
    blob_id: Option<String>,
    expires_at: String,
}

/// Validate one reservation body before any lookup. A UUID, manifest index,
/// portable name and 64-character hex digest are required.
pub fn validate_reservation(input: &ReservationInput) -> Result<(), AuthError> {
    if !is_uuid(&input.operation_id) || !is_uuid(&input.message_id) || !is_uuid(&input.session_id) {
        return Err(AuthError::InvalidPayload);
    }
    if input.generation < 1
        || input.manifest_index < 1
        || input.manifest_index > MAX_MESSAGE_FILES as i64
    {
        return Err(AuthError::InvalidPayload);
    }
    if input.size_bytes > MAX_FILE_BYTES {
        return Err(AuthError::AttachmentQuotaExceeded);
    }
    validate_attachment_manifest(&input.name, &input.sha256)
}

/// Validate one published manifest entry.
pub fn validate_attachment(input: &AttachmentInput) -> Result<(), AuthError> {
    if !is_uuid(&input.upload_id)
        || input.manifest_index < 1
        || input.manifest_index > MAX_MESSAGE_FILES as i64
        || input.size_bytes > MAX_FILE_BYTES
    {
        return Err(AuthError::InvalidPayload);
    }
    validate_attachment_manifest(&input.name, &input.sha256)
}

fn validate_attachment_manifest(name: &str, sha256: &str) -> Result<(), AuthError> {
    // The portable-name rules are shared with the client manifest so two hosts
    // cannot disagree about which file an entry means.
    if attachments::portable_name(name).map_err(|_| AuthError::InvalidAttachmentName)? != name
        || name.len() > attachments::MAX_NAME_BYTES
    {
        return Err(AuthError::InvalidAttachmentName);
    }
    if sha256.len() != 64 || !sha256.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(AuthError::InvalidPayload);
    }
    Ok(())
}

/// Refuse a duplicate portable name inside one manifest after NFC and case
/// folding.
pub fn refuse_duplicate_attachment_names(names: &[String]) -> Result<(), AuthError> {
    let mut seen = std::collections::HashSet::new();
    for name in names {
        if !seen.insert(attachments::folded(name)) {
            return Err(AuthError::InvalidAttachmentName);
        }
    }
    Ok(())
}

/// Reserve one manifest entry. The caller passes the data directory's disk
/// headroom so no filesystem call runs inside the transaction.
#[cfg_attr(not(test), allow(dead_code))]
pub fn reserve(
    connection: &mut Connection,
    context: &AuthContext,
    channel_id: &str,
    input: &ReservationInput,
    now: SystemTime,
    headroom: Option<Headroom>,
) -> Result<ReservationResult, AuthError> {
    reserve_with_limit(
        connection,
        context,
        channel_id,
        input,
        now,
        headroom,
        DISK_REFUSE_PERCENT,
    )
}

/// Reserve one manifest entry against an explicit disk refusal percentage.
pub fn reserve_with_limit(
    connection: &mut Connection,
    context: &AuthContext,
    channel_id: &str,
    input: &ReservationInput,
    now: SystemTime,
    headroom: Option<Headroom>,
    refuse_percent: u64,
) -> Result<ReservationResult, AuthError> {
    validate_reservation(input)?;
    if !is_uuid(channel_id) {
        return Err(AuthError::NotFound);
    }
    if headroom.is_some_and(|disk| headroom_refuses_at(disk, refuse_percent)) {
        return Err(AuthError::InsufficientStorage);
    }
    let now_text = rfc3339_utc(now);
    let expires_at = rfc3339_utc(now + Duration::from_secs(EXPIRY_SECONDS));

    let transaction = connection
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|_| AuthError::Internal)?;
    require_active_member(&transaction, context)?;
    let channel = resolve_channel(&transaction, &context.org.org_id, channel_id)?
        .ok_or(AuthError::NotFound)?;
    let agent_id = require_session_agent(
        &transaction,
        context,
        &channel.channel_id,
        &input.session_id,
        now,
    )?;
    if channel.state != ChannelState::Open {
        return Err(AuthError::ChannelNotOpen);
    }
    if channel.generation != input.generation {
        return Err(AuthError::StaleGeneration);
    }

    crate::server::content_policy::channel_policy(
        &transaction,
        &context.org.org_id,
        &channel.channel_id,
    )?
    .scan(
        crate::content_guard::Field::AttachmentName,
        &input.name,
        Some(input.manifest_index as u32),
    )?;

    // Idempotency on (channel, sender agent, operation, manifest index).
    let existing: Option<UploadRow> = transaction
        .query_row(
            "SELECT upload_id, channel_id, generation, message_id, name,
                    size_bytes, sha256, state, durable_offset, blob_id, expires_at, manifest_index
             FROM uploads
             WHERE channel_id = ?1 AND sender_agent_id = ?2 AND operation_id = ?3
               AND manifest_index = ?4",
            params![
                channel.channel_id,
                agent_id,
                input.operation_id,
                input.manifest_index
            ],
            |row| {
                Ok(UploadRow {
                    upload_id: row.get(0)?,
                    channel_id: row.get(1)?,
                    generation: row.get(2)?,
                    message_id: row.get(3)?,
                    name: row.get(4)?,
                    manifest_index: row.get(11)?,
                    size_bytes: row.get::<_, i64>(5)? as u64,
                    sha256: row.get(6)?,
                    state: row.get(7)?,
                    durable_offset: row.get::<_, i64>(8)? as u64,
                    blob_id: row.get(9)?,
                    expires_at: row.get(10)?,
                })
            },
        )
        .optional()
        .map_err(|_| AuthError::Internal)?;

    if let Some(existing) = existing {
        if existing.message_id != input.message_id
            || existing.generation != input.generation
            || existing.name != input.name
            || existing.size_bytes != input.size_bytes
            || existing.sha256 != input.sha256
        {
            return Err(AuthError::OperationConflict);
        }
        let active = matches!(existing.state.as_str(), "reserved" | "uploading")
            && existing.expires_at > now_text;
        let result = if existing.state == "complete" {
            ReservationResult {
                upload_id: existing.upload_id,
                offset: existing.size_bytes,
                size_bytes: existing.size_bytes,
                sha256: existing.sha256,
                state: existing.state,
                expires_at: existing.expires_at,
                blob_id: existing.blob_id,
                reset_stage: false,
            }
        } else if active {
            ReservationResult {
                upload_id: existing.upload_id,
                offset: existing.durable_offset,
                size_bytes: existing.size_bytes,
                sha256: existing.sha256,
                state: existing.state,
                expires_at: existing.expires_at,
                blob_id: None,
                reset_stage: false,
            }
        } else {
            // An expired, cancelled or failed reservation is reset in place: the
            // stage is discarded and the caller starts at offset 0 again. A
            // `reserved` or `uploading` row whose sliding expiry has elapsed is
            // treated exactly like `expired`, because no sweep marks it and the
            // chunk and completion routes would refuse it with 410 forever.
            // It takes up room again, so it has to fit again.
            check_quota(
                &transaction,
                &channel.channel_id,
                &agent_id,
                input,
                Some(&existing.upload_id),
            )?;
            transaction
                .execute(
                    "UPDATE uploads
                     SET state = 'reserved', durable_offset = 0, blob_id = NULL,
                         completed_at = NULL, published_at = NULL, retired_at = NULL, expires_at = ?2
                     WHERE upload_id = ?1",
                    params![existing.upload_id, expires_at],
                )
                .map_err(|_| AuthError::Internal)?;
            ReservationResult {
                upload_id: existing.upload_id,
                offset: 0,
                size_bytes: existing.size_bytes,
                sha256: existing.sha256,
                state: "reserved".to_owned(),
                expires_at: expires_at.clone(),
                blob_id: None,
                reset_stage: true,
            }
        };
        transaction.commit().map_err(|_| AuthError::Internal)?;
        return Ok(result);
    }

    check_quota(&transaction, &channel.channel_id, &agent_id, input, None)?;

    let upload_id = Uuid::new_v4().to_string();
    transaction
        .execute(
            "INSERT INTO uploads
             (upload_id, channel_id, sender_agent_id, generation, operation_id,
              message_id, manifest_index, name, size_bytes, sha256, state,
              durable_offset, blob_id, created_at, expires_at, completed_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, 'reserved', 0, NULL,
                     ?11, ?12, NULL)",
            params![
                upload_id,
                channel.channel_id,
                agent_id,
                input.generation,
                input.operation_id,
                input.message_id,
                input.manifest_index,
                input.name,
                input.size_bytes as i64,
                input.sha256,
                now_text,
                expires_at,
            ],
        )
        .map_err(|_| AuthError::Internal)?;
    transaction.commit().map_err(|_| AuthError::Internal)?;
    Ok(ReservationResult {
        upload_id,
        offset: 0,
        size_bytes: input.size_bytes,
        sha256: input.sha256.clone(),
        state: "reserved".to_owned(),
        expires_at,
        blob_id: None,
        reset_stage: false,
    })
}

/// The per-message and per-channel limits for one more file. `restarting` is the
/// upload the file replaces, which must not count against itself.
fn check_quota(
    transaction: &Transaction<'_>,
    channel_id: &str,
    agent_id: &str,
    input: &ReservationInput,
    restarting: Option<&str>,
) -> Result<(), AuthError> {
    // Per-message bound across one operation: at most 16 entries and 512 MiB.
    let (operation_files, operation_bytes): (i64, i64) = transaction
        .query_row(
            "SELECT count(*), COALESCE(SUM(size_bytes), 0) FROM uploads
             WHERE channel_id = ?1 AND sender_agent_id = ?2 AND operation_id = ?3
               AND state IN ('reserved','uploading','complete')
               AND upload_id IS NOT ?4",
            params![channel_id, agent_id, input.operation_id, restarting],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .map_err(|_| AuthError::Internal)?;
    if operation_files as usize >= MAX_MESSAGE_FILES
        || (operation_bytes.max(0) as u64).saturating_add(input.size_bytes) > MAX_MESSAGE_BYTES
    {
        return Err(AuthError::AttachmentQuotaExceeded);
    }
    // Channel in-flight bound over reserved and uploading bytes, plus a
    // completed upload whose blob is not yet published. Without the second
    // term a member could reserve, upload and complete 1 GiB repeatedly with
    // fresh operation IDs and leave unreferenced blobs until F-030's sweep.
    let in_flight: i64 = transaction
        .query_row(
            "SELECT COALESCE(SUM(u.size_bytes), 0) FROM uploads u
             WHERE u.channel_id = ?1
               AND u.upload_id IS NOT ?2
               AND (u.state IN ('reserved','uploading')
                    OR (u.state = 'complete' AND u.published_at IS NULL))",
            params![channel_id, restarting],
            |row| row.get(0),
        )
        .map_err(|_| AuthError::Internal)?;
    if (in_flight.max(0) as u64).saturating_add(input.size_bytes) > MAX_CHANNEL_IN_FLIGHT {
        return Err(AuthError::AttachmentQuotaExceeded);
    }
    Ok(())
}

/// The agent the caller's open session binds for this channel. The session
/// must belong to the caller's account, device and organisation; the agent and
/// membership must still be active.
fn require_session_agent(
    connection: &Connection,
    context: &AuthContext,
    channel_id: &str,
    session_id: &str,
    now: SystemTime,
) -> Result<String, AuthError> {
    let session: Option<(String, String, String, String, String)> = connection
        .query_row(
            "SELECT agent_id, account_id, device_id, org_id, last_seen FROM agent_sessions
             WHERE session_id = ?1 AND channel_id = ?2
               AND ended_at IS NULL AND revoked_at IS NULL",
            params![session_id, channel_id],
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
    let Some((agent_id, session_account, session_device, session_org, last_seen)) = session else {
        return Err(AuthError::SessionClosed);
    };
    if session_account != context.account_id
        || session_device != context.device_id
        || session_org != context.org.org_id
    {
        return Err(AuthError::SessionClosed);
    }
    crate::server::sessions::require_heard(now, &last_seen)?;
    require_active_agent(connection, channel_id, &agent_id, &context.account_id)?;
    Ok(agent_id)
}

fn require_active_agent(
    connection: &Connection,
    channel_id: &str,
    agent_id: &str,
    account_id: &str,
) -> Result<(), AuthError> {
    let agent_active: bool = connection
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM channel_agents
             WHERE agent_id = ?1 AND channel_id = ?2 AND account_id = ?3 AND state = 'active')",
            params![agent_id, channel_id, account_id],
            |row| row.get(0),
        )
        .map_err(|_| AuthError::Internal)?;
    let membership_active: bool = connection
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM channel_memberships
             WHERE channel_id = ?1 AND agent_id = ?2 AND account_id = ?3 AND state = 'active')",
            params![channel_id, agent_id, account_id],
            |row| row.get(0),
        )
        .map_err(|_| AuthError::Internal)?;
    if !agent_active || !membership_active {
        return Err(AuthError::NotFound);
    }
    Ok(())
}

/// Load one upload owned by the caller. Another account, agent or organisation
/// is the uniform 404; an ID alone grants nothing.
fn load_owned(
    connection: &Connection,
    context: &AuthContext,
    upload_id: &str,
) -> Result<UploadRow, AuthError> {
    if !is_uuid(upload_id) {
        return Err(AuthError::NotFound);
    }
    let row: Option<UploadRow> = connection
        .query_row(
            "SELECT u.upload_id, u.channel_id, u.generation, u.message_id, u.name,
                    u.size_bytes, u.sha256, u.state, u.durable_offset, u.blob_id,
                    u.expires_at, u.manifest_index
             FROM uploads u
             JOIN channels c ON c.channel_id = u.channel_id
             JOIN channel_agents a ON a.agent_id = u.sender_agent_id
             JOIN channel_memberships m
                 ON m.channel_id = u.channel_id AND m.agent_id = u.sender_agent_id
             WHERE u.upload_id = ?1 AND c.org_id = ?2 AND a.account_id = ?3
               AND m.account_id = ?3 AND m.state = 'active' AND a.state = 'active'",
            params![upload_id, context.org.org_id, context.account_id],
            |row| {
                Ok(UploadRow {
                    upload_id: row.get(0)?,
                    channel_id: row.get(1)?,
                    generation: row.get(2)?,
                    message_id: row.get(3)?,
                    name: row.get(4)?,
                    manifest_index: row.get(11)?,
                    size_bytes: row.get::<_, i64>(5)? as u64,
                    sha256: row.get(6)?,
                    state: row.get(7)?,
                    durable_offset: row.get::<_, i64>(8)? as u64,
                    blob_id: row.get(9)?,
                    expires_at: row.get(10)?,
                })
            },
        )
        .optional()
        .map_err(|_| AuthError::Internal)?;
    row.ok_or(AuthError::NotFound)
}

/// Read the current offset and state for the owner. A lost chunk response is
/// repaired with this, never with a silent append.
#[allow(clippy::type_complexity)] // The upload row is read in one query.
pub fn status(
    connection: &Connection,
    context: &AuthContext,
    upload_id: &str,
) -> Result<UploadStatus, AuthError> {
    let row = load_owned(connection, context, upload_id)?;
    Ok(UploadStatus {
        upload_id: row.upload_id,
        name: row.name,
        manifest_index: row.manifest_index,
        channel_id: row.channel_id,
        offset: row.durable_offset,
        size_bytes: row.size_bytes,
        sha256: row.sha256,
        state: row.state,
        expires_at: row.expires_at,
    })
}

/// The state of an upload that is about to grow or complete. One that may not
/// do so any more is refused here, before its file is touched.
pub fn growing(
    connection: &Connection,
    context: &AuthContext,
    upload_id: &str,
    now: SystemTime,
) -> Result<UploadStatus, AuthError> {
    let row = load_owned(connection, context, upload_id)?;
    if row.state == "reserved" || row.state == "uploading" {
        require_open_channel(connection, context, &row)?;
        if row.expires_at <= rfc3339_utc(now) {
            return Err(AuthError::UploadExpired);
        }
    }
    status(connection, context, upload_id)
}

/// The channel must still be open, and in the generation the upload began in.
fn require_open_channel(
    connection: &Connection,
    context: &AuthContext,
    row: &UploadRow,
) -> Result<(), AuthError> {
    let channel: Option<(String, i64)> = connection
        .query_row(
            "SELECT state, generation FROM channels
             WHERE channel_id = ?1 AND org_id = ?2",
            params![row.channel_id, context.org.org_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .map_err(|_| AuthError::Internal)?;
    let Some((state, generation)) = channel else {
        return Err(AuthError::NotFound);
    };
    if state != ChannelState::Open.as_str() {
        return Err(AuthError::ChannelNotOpen);
    }
    if generation != row.generation {
        return Err(AuthError::StaleGeneration);
    }
    Ok(())
}

/// Commit one appended chunk. The stage bytes are already written and fsynced
/// by the caller; this transaction rechecks authorisation, the offset and the
/// bound, then records the durable offset and slides the expiry.
pub fn commit_chunk(
    connection: &mut Connection,
    context: &AuthContext,
    upload_id: &str,
    offset: u64,
    length: u64,
    now: SystemTime,
) -> Result<u64, AuthError> {
    if length == 0 || length > MAX_CHUNK_BYTES as u64 {
        return Err(AuthError::InvalidPayload);
    }
    let now_text = rfc3339_utc(now);
    let expires_at = rfc3339_utc(now + Duration::from_secs(EXPIRY_SECONDS));
    let transaction = connection
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|_| AuthError::Internal)?;
    let row = load_owned(&transaction, context, upload_id)?;
    require_active_member(&transaction, context)?;
    if row.state == "complete" {
        return Err(AuthError::UploadNotComplete);
    }
    if row.state == "expired" || row.expires_at <= now_text {
        return Err(AuthError::UploadExpired);
    }
    if row.state != "reserved" && row.state != "uploading" {
        return Err(AuthError::NotFound);
    }
    if offset != row.durable_offset {
        return Err(AuthError::UploadOffsetMismatch {
            offset: row.durable_offset,
        });
    }
    // S5-R8: recheck the channel state and generation on every chunk, not only
    // at reservation time. A stale generation or a closed channel refuses the
    // chunk before the durable offset moves.
    require_open_channel(&transaction, context, &row)?;
    let end = offset.saturating_add(length);
    if end > row.size_bytes {
        return Err(AuthError::UploadSizeMismatch);
    }
    transaction
        .execute(
            "UPDATE uploads
             SET durable_offset = ?2, state = 'uploading', expires_at = ?3
             WHERE upload_id = ?1 AND durable_offset = ?4",
            params![upload_id, end as i64, expires_at, offset as i64],
        )
        .map_err(|_| AuthError::Internal)?;
    transaction.commit().map_err(|_| AuthError::Internal)?;
    Ok(end)
}

/// Why an unfinished upload cannot be completed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Discard {
    /// The size or digest is wrong; sending the same bytes again cannot help.
    Failed,
    /// The server lost the bytes; the client starts the file again.
    Expired,
}

/// End one unfinished upload. The caller removes the stage file.
pub fn discard(
    connection: &mut Connection,
    context: &AuthContext,
    upload_id: &str,
    reason: Discard,
) -> Result<(), AuthError> {
    let transaction = connection
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|_| AuthError::Internal)?;
    let row = load_owned(&transaction, context, upload_id)?;
    require_active_member(&transaction, context)?;
    if row.state == "complete" {
        return Err(AuthError::UploadNotComplete);
    }
    require_open_channel(&transaction, context, &row)?;
    transaction
        .execute(
            "UPDATE uploads SET state = ?2, blob_id = NULL WHERE upload_id = ?1",
            params![
                upload_id,
                match reason {
                    Discard::Failed => "failed",
                    Discard::Expired => "expired",
                }
            ],
        )
        .map_err(|_| AuthError::Internal)?;
    transaction.commit().map_err(|_| AuthError::Internal)?;
    Ok(())
}

/// Commit a verified, renamed blob and mark the upload complete. The rename and
/// parent fsync happened before this transaction, so a committed reference
/// always names a durable file.
pub fn complete(
    connection: &mut Connection,
    context: &AuthContext,
    upload_id: &str,
    blob_id: &str,
    now: SystemTime,
) -> Result<CompleteResult, AuthError> {
    if !is_uuid(blob_id) {
        return Err(AuthError::InvalidPayload);
    }
    let now_text = rfc3339_utc(now);
    let transaction = connection
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|_| AuthError::Internal)?;
    let row = load_owned(&transaction, context, upload_id)?;
    require_active_member(&transaction, context)?;
    if row.state == "complete" {
        let Some(existing) = row.blob_id else {
            return Err(AuthError::Internal);
        };
        transaction.commit().map_err(|_| AuthError::Internal)?;
        return Ok(CompleteResult {
            upload_id: row.upload_id,
            blob_id: existing,
            size_bytes: row.size_bytes,
            sha256: row.sha256,
        });
    }
    if row.state == "expired" || row.expires_at <= now_text {
        return Err(AuthError::UploadExpired);
    }
    if row.state != "reserved" && row.state != "uploading" {
        return Err(AuthError::NotFound);
    }
    if row.durable_offset != row.size_bytes {
        return Err(AuthError::UploadSizeMismatch);
    }
    require_open_channel(&transaction, context, &row)?;
    transaction
        .execute(
            "INSERT INTO blobs (blob_id, channel_id, size_bytes, sha256, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                blob_id,
                row.channel_id,
                row.size_bytes as i64,
                row.sha256,
                now_text
            ],
        )
        .map_err(|_| AuthError::Internal)?;
    transaction
        .execute(
            "UPDATE uploads
             SET state = 'complete', blob_id = ?2, completed_at = ?3
             WHERE upload_id = ?1",
            params![upload_id, blob_id, now_text],
        )
        .map_err(|_| AuthError::Internal)?;
    transaction.commit().map_err(|_| AuthError::Internal)?;
    Ok(CompleteResult {
        upload_id: row.upload_id,
        blob_id: blob_id.to_owned(),
        size_bytes: row.size_bytes,
        sha256: row.sha256,
    })
}

/// The result of a cancellation. `remove_stage` tells the caller whether the
/// stage file must be deleted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Cancelled {
    pub remove_stage: bool,
}

/// Cancel one upload. A complete upload cannot be withdrawn here (S07 owns
/// purge); an expired reservation is 410; a repeated cancel is idempotent.
pub fn cancel(
    connection: &mut Connection,
    context: &AuthContext,
    upload_id: &str,
    now: SystemTime,
) -> Result<Cancelled, AuthError> {
    let now_text = rfc3339_utc(now);
    let transaction = connection
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|_| AuthError::Internal)?;
    let row = load_owned(&transaction, context, upload_id)?;
    require_active_member(&transaction, context)?;
    match row.state.as_str() {
        "complete" => return Err(AuthError::UploadNotCancellable),
        "cancelled" => {
            transaction.commit().map_err(|_| AuthError::Internal)?;
            return Ok(Cancelled { remove_stage: true });
        }
        "expired" => return Err(AuthError::UploadExpired),
        _ if row.expires_at <= now_text => return Err(AuthError::UploadExpired),
        _ => {}
    }
    // Nothing changes in an archived channel. An upload from before a restore
    // can never finish, so cancelling that one is fine.
    match require_open_channel(&transaction, context, &row) {
        Ok(()) | Err(AuthError::StaleGeneration) => {}
        Err(error) => return Err(error),
    }
    transaction
        .execute(
            "UPDATE uploads SET state = 'cancelled', blob_id = NULL WHERE upload_id = ?1",
            params![upload_id],
        )
        .map_err(|_| AuthError::Internal)?;
    transaction.commit().map_err(|_| AuthError::Internal)?;
    Ok(Cancelled { remove_stage: true })
}

/// Verify every publish reference inside the message transaction. A foreign or
/// unknown upload is the uniform 404; an incomplete one is 409
/// `upload_not_complete`; a manifest mismatch is a conflict. The rows are
/// inserted only after the message itself exists, in the same transaction.
#[allow(clippy::too_many_arguments)]
#[allow(clippy::type_complexity)] // The upload row is read in one query.
pub fn insert_published_attachments(
    transaction: &Transaction<'_>,
    channel_id: &str,
    agent_id: &str,
    generation: i64,
    operation_id: &str,
    message_id: &str,
    attachments: &[AttachmentInput],
    now_text: &str,
) -> Result<(), AuthError> {
    refuse_duplicate_attachment_names(
        &attachments
            .iter()
            .map(|attachment| attachment.name.clone())
            .collect::<Vec<_>>(),
    )?;
    for attachment in attachments {
        validate_attachment(attachment)?;
        let row: Option<(
            String,
            String,
            String,
            i64,
            String,
            String,
            i64,
            Option<String>,
        )> = transaction
            .query_row(
                "SELECT state, name, sha256, size_bytes, channel_id, operation_id,
                            generation, blob_id
                     FROM uploads
                     WHERE upload_id = ?1 AND channel_id = ?2 AND sender_agent_id = ?3
                       AND operation_id = ?4 AND message_id = ?5 AND manifest_index = ?6",
                params![
                    attachment.upload_id,
                    channel_id,
                    agent_id,
                    operation_id,
                    message_id,
                    attachment.manifest_index
                ],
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
        let Some((state, name, sha256, size_bytes, _, _, stored_generation, blob_id)) = row else {
            return Err(AuthError::NotFound);
        };
        if stored_generation != generation {
            return Err(AuthError::StaleGeneration);
        }
        if state == "expired" {
            // The maintenance sweep reclaimed this completed upload's blob
            // before the publish committed. The reference is refused rather
            // than committing an attachment whose bytes are gone (F-030).
            return Err(AuthError::UploadExpired);
        }
        if state != "complete" {
            return Err(AuthError::UploadNotComplete);
        }
        if name != attachment.name
            || sha256 != attachment.sha256
            || size_bytes.max(0) as u64 != attachment.size_bytes
        {
            return Err(AuthError::OperationConflict);
        }
        let Some(blob_id) = blob_id else {
            return Err(AuthError::Internal);
        };
        transaction
            .execute(
                "INSERT INTO message_attachments
                 (channel_id, message_id, attachment_index, blob_id, name,
                  size_bytes, sha256, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                params![
                    channel_id,
                    message_id,
                    attachment.manifest_index,
                    blob_id,
                    attachment.name,
                    attachment.size_bytes as i64,
                    attachment.sha256,
                    now_text
                ],
            )
            .map_err(|_| AuthError::Internal)?;
        transaction
            .execute(
                "UPDATE uploads SET published_at = ?1 WHERE upload_id = ?2",
                params![now_text, attachment.upload_id],
            )
            .map_err(|_| AuthError::Internal)?;
    }
    Ok(())
}

/// Every committed attachment of one message, in manifest order.
pub fn attachments_for_message(
    connection: &Connection,
    channel_id: &str,
    message_id: &str,
) -> Result<Vec<AttachmentRecord>, AuthError> {
    let mut statement = connection
        .prepare(
            "SELECT attachment_index, blob_id, name, size_bytes, sha256
             FROM message_attachments
             WHERE channel_id = ?1 AND message_id = ?2
             ORDER BY attachment_index",
        )
        .map_err(|_| AuthError::Internal)?;
    let rows = statement
        .query_map(params![channel_id, message_id], |row| {
            Ok(AttachmentRecord {
                index: row.get(0)?,
                blob_id: row.get(1)?,
                name: row.get(2)?,
                size_bytes: row.get::<_, i64>(3)? as u64,
                sha256: row.get(4)?,
            })
        })
        .map_err(|_| AuthError::Internal)?;
    rows.collect::<Result<Vec<_>, _>>()
        .map_err(|_| AuthError::Internal)
}

/// Authorise one download. The caller must be an active channel member whose
/// `visible_from_seq` is at or below the message sequence, and the attachment
/// must be a committed row of a message in that channel. Anything else is the
/// uniform 404.
pub fn download_record(
    connection: &Connection,
    context: &AuthContext,
    channel_id: &str,
    message_id: &str,
    attachment_index: i64,
) -> Result<DownloadRecord, AuthError> {
    if !is_uuid(channel_id) || !is_uuid(message_id) || attachment_index < 1 {
        return Err(AuthError::NotFound);
    }
    let transaction = connection
        .unchecked_transaction()
        .map_err(|_| AuthError::Internal)?;
    let channel = resolve_channel(&transaction, &context.org.org_id, channel_id)?
        .ok_or(AuthError::NotFound)?;
    let membership = crate::server::membership::require_channel_member_read(
        &transaction,
        context,
        &channel.channel_id,
    )?;
    let record: Option<(String, String, i64, String, i64)> = transaction
        .query_row(
            "SELECT ma.blob_id, ma.name, ma.size_bytes, ma.sha256, r.seq
             FROM message_attachments ma
             JOIN messages m
                 ON m.channel_id = ma.channel_id AND m.message_id = ma.message_id
             JOIN message_receipts r
                 ON r.channel_id = ma.channel_id AND r.message_id = ma.message_id
             WHERE ma.channel_id = ?1 AND ma.message_id = ?2
               AND ma.attachment_index = ?3",
            params![channel.channel_id, message_id, attachment_index],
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
    let Some((blob_id, name, size_bytes, sha256, seq)) = record else {
        return Err(AuthError::NotFound);
    };
    if seq < membership.visible_from_seq {
        return Err(AuthError::NotFound);
    }
    transaction.commit().map_err(|_| AuthError::Internal)?;
    Ok(DownloadRecord {
        blob_id,
        name,
        size_bytes: size_bytes.max(0) as u64,
        sha256,
        channel_id: channel.channel_id,
        agent_id: membership.agent_id,
    })
}

/// S5-R8: recheck the token, device grant, organisation membership, channel
/// membership and agent assignment during an open download. A failed recheck
/// ends the stream.
#[allow(clippy::type_complexity)] // The membership row is read in one query.
pub fn recheck_stream(
    connection: &Connection,
    context: &AuthContext,
    web_session: Option<&[u8; 32]>,
    channel_id: &str,
    agent_id: &str,
    now: SystemTime,
) -> Result<(), AuthError> {
    let now_text = rfc3339_utc(now);
    if context.expires_at <= now_text {
        return Err(AuthError::TokenExpired);
    }
    // A browser has a session instead of a token; signing out ends it.
    if let Some(session_hash) = web_session {
        crate::server::web::sessions::goes_on(connection, session_hash, now)?;
    }
    // The bearer token's own row is rechecked, not just its expiry: a token
    // revoked while the stream is open ends it at the next cadence (S5-R8).
    if let Some(token_hash) = context.token_hash {
        let token: Option<(Option<String>, String, String)> = connection
            .query_row(
                "SELECT revoked_at, account_id, device_id
                 FROM access_tokens WHERE token_hash = ?1",
                params![token_hash.as_slice()],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()
            .map_err(|_| AuthError::Internal)?;
        let Some((revoked_at, account_id, device_id)) = token else {
            return Err(AuthError::InvalidToken);
        };
        if revoked_at.is_some()
            || account_id != context.account_id
            || device_id != context.device_id
        {
            return Err(AuthError::InvalidToken);
        }
    }
    let row: Option<(
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
    )> = connection
        .query_row(
            "SELECT d.revoked_at, g.state, m.state, om.state
             FROM devices d
             LEFT JOIN device_org_grants g
                 ON g.device_id = d.device_id AND g.org_id = ?2
             LEFT JOIN org_memberships om
                 ON om.org_id = ?2 AND om.account_id = d.account_id
             LEFT JOIN channel_memberships m
                 ON m.channel_id = ?3 AND m.account_id = d.account_id AND m.agent_id = ?4
             WHERE d.device_id = ?1 AND d.account_id = ?5",
            params![
                context.device_id,
                context.org.org_id,
                channel_id,
                agent_id,
                context.account_id
            ],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .optional()
        .map_err(|_| AuthError::Internal)?;
    let Some((device_revoked, grant_state, membership_state, org_state)) = row else {
        return Err(AuthError::NotFound);
    };
    if device_revoked.is_some() {
        return Err(AuthError::DeviceRevoked);
    }
    if grant_state.as_deref() != Some("active") {
        return Err(AuthError::DeviceRevoked);
    }
    if org_state.as_deref() != Some("active") {
        return Err(AuthError::AccountDisabled);
    }
    if membership_state.as_deref() != Some("active") {
        return Err(AuthError::NotFound);
    }
    Ok(())
}

/// A single `Range: bytes=start-end` header, inclusive. A multi-range, a
/// malformed value or a start beyond the file is `None`.
pub fn parse_range(header: &str, size: u64) -> Option<Option<(u64, u64)>> {
    let value = header.strip_prefix("bytes=")?;
    if value.contains(',') {
        return None;
    }
    let (start, end) = value.split_once('-')?;
    if start.is_empty() {
        // A suffix range `bytes=-N` is not part of the documented contract.
        return None;
    }
    let start: u64 = start.parse().ok()?;
    let end = if end.is_empty() {
        size.saturating_sub(1)
    } else {
        end.parse::<u64>().ok()?
    };
    if start > end || start >= size {
        return None;
    }
    Some(Some((start, end.min(size.saturating_sub(1)))))
}

/// SHA-256 of a byte stream, streamed rather than buffered.
pub fn hash_reader(reader: &mut impl Read) -> std::io::Result<(u64, String)> {
    let mut hasher = Sha256::new();
    let mut buffer = vec![0u8; DOWNLOAD_CHUNK_BYTES];
    let mut total = 0u64;
    loop {
        let read = reader.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        total = total.saturating_add(read as u64);
        hasher.update(&buffer[..read]);
    }
    Ok((total, format!("{:x}", hasher.finalize())))
}

/// One mutex per upload serialises the stage file work. The map is process
/// state and is never persisted; an entry is dropped once no holder or waiter
/// remains, so a long-lived server does not accumulate one lock per upload ID.
pub struct UploadLocks {
    inner: Arc<std::sync::Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>>,
}

/// Tracks one active waiter or holder of a per-upload mutex so dropping a
/// cancelled waiter future still cleans up the map entry once no other holder
/// or waiter remains.
struct LockReservation {
    locks: Arc<std::sync::Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>>,
    upload_id: String,
    mutex: Option<Arc<tokio::sync::Mutex<()>>>,
}

impl Drop for LockReservation {
    fn drop(&mut self) {
        self.mutex.take();
        let mut map = self
            .locks
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        if map
            .get(&self.upload_id)
            .is_some_and(|entry| Arc::strong_count(entry) == 1)
        {
            map.remove(&self.upload_id);
        }
    }
}

/// The held per-upload lock. Dropping `_guard` first releases the mutex and its
/// `Arc` clone before `_reservation` checks whether the map entry is unused.
pub struct UploadLockGuard {
    _guard: tokio::sync::OwnedMutexGuard<()>,
    _reservation: LockReservation,
}

impl Default for UploadLocks {
    fn default() -> Self {
        Self::new()
    }
}

impl UploadLocks {
    pub fn new() -> Self {
        Self {
            inner: Arc::new(std::sync::Mutex::new(HashMap::new())),
        }
    }

    /// The lock for one upload. The returned guard serialises the truncate,
    /// append and fsync for that upload only.
    pub async fn lock(&self, upload_id: &str) -> UploadLockGuard {
        let reservation = self.reserve(upload_id);
        let mutex = Arc::clone(reservation.mutex.as_ref().expect("reserved"));
        let guard = mutex.lock_owned().await;
        UploadLockGuard {
            _guard: guard,
            _reservation: reservation,
        }
    }

    /// The same lock for a thread that may wait, such as the sweep's.
    fn lock_blocking(&self, upload_id: &str) -> UploadLockGuard {
        let reservation = self.reserve(upload_id);
        let mutex = Arc::clone(reservation.mutex.as_ref().expect("reserved"));
        let guard = mutex.blocking_lock_owned();
        UploadLockGuard {
            _guard: guard,
            _reservation: reservation,
        }
    }

    fn reserve(&self, upload_id: &str) -> LockReservation {
        let mut map = self
            .inner
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let mutex = Arc::clone(
            map.entry(upload_id.to_owned())
                .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(()))),
        );
        LockReservation {
            locks: Arc::clone(&self.inner),
            upload_id: upload_id.to_owned(),
            mutex: Some(mutex),
        }
    }

    #[cfg(test)]
    fn tracked(&self) -> usize {
        self.inner
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .len()
    }
}

/// The staged file of one upload.
pub fn stage_path(data_dir: &Path, channel_id: &str, upload_id: &str) -> PathBuf {
    data_dir.join(STAGE_DIR).join(channel_id).join(upload_id)
}

/// The committed file of one blob.
pub fn blob_path(data_dir: &Path, channel_id: &str, blob_id: &str) -> PathBuf {
    data_dir.join(FILES_DIR).join(channel_id).join(blob_id)
}

/// The unreferenced-blob grace and the hourly cadence (S5-R6).
pub const BLOB_GRACE_SECONDS: u64 = 24 * 60 * 60;
pub const SWEEP_INTERVAL_SECONDS: u64 = 60 * 60;
pub const MAINTENANCE_DIR: &str = "maintenance";
pub const LEASE_PREFIX: &str = "lease-";
pub const SWEEP_CHECKPOINT: &str = "sweep.json";

/// The writer's selection for one maintenance sweep. It carries only IDs and
/// counts, so file deletion can run outside the writer (S5-R6).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SweepPlan {
    pub expired_uploads: usize,
    pub blob_candidates: Vec<(String, String)>,
    pub ran_at: String,
}

/// The content-free outcome of one maintenance sweep.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SweepReport {
    pub expired_uploads: usize,
    pub removed_stage_files: usize,
    pub reclaimed_blobs: usize,
    /// Blobs that were reclaimable but preserved because an unexpired
    /// maintenance lease exists (S5-R6).
    pub skipped_blobs: usize,
    pub ran_at: String,
}

pub(crate) fn lease_ids_of(leases: Vec<(String, String)>) -> Vec<String> {
    leases.into_iter().map(|(id, _)| id).collect()
}

/// The unexpired maintenance leases under `maintenance/lease-<id>.json`: ID and
/// expiry, never the owner or any content. An unparseable or expired lease is
/// ignored. An error means that nobody knows whether a backup is reading, so no
/// file may be deleted.
pub(crate) fn active_leases(
    data_dir: &Path,
    now_seconds: i64,
) -> std::io::Result<Vec<(String, String)>> {
    let is_gone = |error: &std::io::Error| error.kind() == std::io::ErrorKind::NotFound;
    let entries = match std::fs::read_dir(data_dir.join(MAINTENANCE_DIR)) {
        Ok(entries) => entries,
        Err(error) if is_gone(&error) => return Ok(Vec::new()),
        Err(error) => return Err(error),
    };
    let mut active = Vec::new();
    for entry in entries {
        let entry = entry?;
        let name = entry.file_name();
        let Some(id) = name
            .to_str()
            .and_then(|name| name.strip_prefix(LEASE_PREFIX))
            .and_then(|name| name.strip_suffix(".json"))
        else {
            continue;
        };
        let bytes = match std::fs::read(entry.path()) {
            Ok(bytes) => bytes,
            // The backup ended meanwhile.
            Err(error) if is_gone(&error) => continue,
            Err(error) => return Err(error),
        };
        let expiry = serde_json::from_slice::<serde_json::Value>(&bytes)
            .ok()
            .and_then(|value| value["expires_at"].as_str().map(str::to_owned))
            .and_then(|at| Some((crate::server::sessions::parse_rfc3339_seconds(&at)?, at)));
        match expiry {
            Some((seconds, at)) if seconds > now_seconds => active.push((id.to_owned(), at)),
            Some(_) => {}
            // Only the lease ID is logged; its path, owner and content never are.
            None => tracing::info!(lease_id = %id, "ignoring a malformed maintenance lease"),
        }
    }
    Ok(active)
}

/// Run one maintenance sweep: expire due reservations, remove unreferenced
/// stage files, and reclaim unreferenced blob files after the 24 h grace when no
/// unexpired maintenance lease exists (S5-R6).
///
/// Rows are updated in one IMMEDIATE transaction; file deletion and the
/// checkpoint happen after the commit. `blobs` and `message_attachments` rows are
/// immutable and are never deleted, so the sweep only removes files.
///
/// `block_blobs` is the lease decision read before this call. When reclamation is
/// allowed, every `complete` upload whose blob is selected is moved to `expired`
/// with its `blob_id` cleared in the same transaction. A publish after the plan
/// therefore sees a non-complete upload and is refused 410 `upload_expired`
/// instead of committing a reference whose bytes were just removed (F-030).
pub fn sweep_plan(
    connection: &mut Connection,
    now: SystemTime,
    block_blobs: bool,
) -> Result<SweepPlan, AuthError> {
    let now_text = rfc3339_utc(now);
    let grace_cutoff = rfc3339_utc(now - Duration::from_secs(BLOB_GRACE_SECONDS));

    let transaction = connection
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|_| AuthError::Internal)?;
    let expired_uploads = transaction
        .execute(
            "UPDATE uploads SET state = 'expired'
             WHERE state IN ('reserved','uploading') AND expires_at <= ?1",
            params![now_text],
        )
        .map_err(|_| AuthError::Internal)?;

    // Scan only (1) unpublished completed uploads via `uploads_in_flight` and
    // (2) published-then-retired completed uploads via `uploads_retired_pending`
    // inside the writer transaction, avoiding scans of historical expired
    // uploads or historical blobs (ARCH38-003, 3SM39-01).
    let mut abandoned: Vec<(String, String, String)> = {
        let mut statement = transaction
            .prepare(
                "SELECT u.channel_id, u.blob_id, u.upload_id
                 FROM uploads u INDEXED BY uploads_in_flight
                 JOIN blobs b ON b.channel_id = u.channel_id AND b.blob_id = u.blob_id
                 JOIN channels c ON c.channel_id = u.channel_id
                 WHERE (u.state IN ('reserved', 'uploading')
                        OR (u.state = 'complete' AND u.published_at IS NULL))
                   AND +u.state = 'complete'
                   AND u.blob_id IS NOT NULL
                   AND b.created_at <= ?1
                   AND COALESCE(u.completed_at, b.created_at) <= ?1
                   -- In an archive only what a trim left behind goes.
                   AND (c.state = 'open' OR (c.state = 'archived' AND EXISTS (
                       SELECT 1 FROM message_retirements r
                       WHERE r.channel_id = u.channel_id
                         AND r.message_id = u.message_id)))
                   -- A purge counts and removes its files itself.
                   AND NOT EXISTS (
                       SELECT 1 FROM channel_lifecycle l
                       WHERE l.channel_id = u.channel_id AND l.phase = 'purging')
                   AND NOT EXISTS (
                       SELECT 1 FROM message_attachments a
                       WHERE a.channel_id = u.channel_id AND a.blob_id = u.blob_id)",
            )
            .map_err(|_| AuthError::Internal)?;
        let rows = statement
            .query_map(params![grace_cutoff], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?))
            })
            .map_err(|_| AuthError::Internal)?;
        rows.collect::<Result<Vec<_>, _>>()
            .map_err(|_| AuthError::Internal)?
    };
    {
        let mut statement = transaction
            .prepare(
                "SELECT u.channel_id, u.blob_id, u.upload_id
                 FROM uploads u INDEXED BY uploads_retired_pending
                 JOIN blobs b ON b.channel_id = u.channel_id AND b.blob_id = u.blob_id
                 JOIN channels c ON c.channel_id = u.channel_id
                 WHERE u.state = 'complete'
                   AND u.retired_at IS NOT NULL
                   AND u.blob_id IS NOT NULL
                   AND b.created_at <= ?1
                   AND COALESCE(u.completed_at, b.created_at) <= ?1
                   AND c.state IN ('open', 'archived')
                   AND NOT EXISTS (
                       SELECT 1 FROM channel_lifecycle l
                       WHERE l.channel_id = u.channel_id AND l.phase = 'purging')
                   AND NOT EXISTS (
                       SELECT 1 FROM trim_jobs tj
                       WHERE tj.channel_id = u.channel_id
                         AND tj.phase IN ('retiring', 'reclaiming'))
                   AND NOT EXISTS (
                       SELECT 1 FROM message_attachments a
                       WHERE a.channel_id = u.channel_id AND a.blob_id = u.blob_id)",
            )
            .map_err(|_| AuthError::Internal)?;
        let rows = statement
            .query_map(params![grace_cutoff], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?))
            })
            .map_err(|_| AuthError::Internal)?;
        for row in rows {
            abandoned.push(row.map_err(|_| AuthError::Internal)?);
        }
    }

    // A reclaimed blob must not stay referenceable. Move its completed uploads
    // to `expired` in the same writer transaction, so a publish either commits a
    // reference before this plan (and the blob is not selected) or is refused
    // 410 afterwards. Redact the filename and digest in the same row update
    // when its message was already retired by a trim.
    let mut blob_candidates = Vec::with_capacity(abandoned.len());
    let mut seen_blobs = std::collections::HashSet::with_capacity(abandoned.len());
    for (channel_id, blob_id, upload_id) in &abandoned {
        if !block_blobs {
            transaction
                .execute(
                    "UPDATE uploads
                     SET state = 'expired',
                         blob_id = NULL,
                         name = CASE WHEN EXISTS (
                             SELECT 1 FROM message_retirements r
                             WHERE r.channel_id = uploads.channel_id
                               AND r.message_id = uploads.message_id
                         ) THEN 'deleted' ELSE name END,
                         sha256 = CASE WHEN EXISTS (
                             SELECT 1 FROM message_retirements r
                             WHERE r.channel_id = uploads.channel_id
                               AND r.message_id = uploads.message_id
                         ) THEN printf('%064d', 0) ELSE sha256 END
                     WHERE upload_id = ?1 AND state = 'complete'",
                    params![upload_id],
                )
                .map_err(|_| AuthError::Internal)?;
        }
        if seen_blobs.insert((channel_id.clone(), blob_id.clone())) {
            blob_candidates.push((channel_id.clone(), blob_id.clone()));
        }
    }
    transaction.commit().map_err(|_| AuthError::Internal)?;

    Ok(SweepPlan {
        expired_uploads,
        blob_candidates,
        ran_at: now_text,
    })
}

/// Apply a writer selection outside the writer: delete orphaned stage files
/// discovered on disk and, unless an unexpired maintenance lease exists,
/// reclaim unreferenced blob files. A failed deletion is left for the next
/// sweep. Only lease IDs are logged (S5-R6).
///
/// `block_blobs` is the lease decision taken before the plan, so the reclaim
/// state change and the deletion agree. The leases are re-read immediately
/// before any blob is unlinked: a backup can acquire its lease after this sweep
/// selected the plan, and its online snapshot may still reference a blob the
/// plan chose to reclaim. Skipping the deletion is safe because the file
/// remains on disk under `files/` and is reclaimed by a later sweep once the
/// lease expires.
pub fn apply_sweep(
    plan: SweepPlan,
    data_dir: &Path,
    block_blobs: bool,
    lease_ids: &[String],
    locks: &UploadLocks,
    readers: Option<&crate::server::db::Readers>,
) -> Result<SweepReport, AuthError> {
    let database = data_dir.join(crate::server::fs::DATABASE_FILE);
    // Borrow one pooled reader connection (or open one once for direct test
    // callers) across both stage cleanup and disk-blob reclamation instead of
    // opening a fresh SQLite connection per stage file under UploadLocks
    // (ARCH39-002).
    let pooled_reader = readers.and_then(|pool| pool.get().ok());
    let fallback_reader = if pooled_reader.is_none() {
        crate::server::db::open_reader(&database).ok()
    } else {
        None
    };
    let reader_conn: Option<&Connection> = pooled_reader.as_deref().or(fallback_reader.as_ref());

    let removed_stage_files = match reader_conn {
        Some(connection) => remove_expired_stage_files(data_dir, connection, locks),
        None => 0,
    };

    // Re-read the leases at the plan's own timestamp, so a lease acquired after
    // the plan is still unexpired here. An unparseable plan timestamp fails
    // closed: the bytes are never deleted on an unknown lease decision.
    let rechecked = crate::server::sessions::parse_rfc3339_seconds(&plan.ran_at)
        .and_then(|seconds| active_leases(data_dir, seconds).ok())
        .map(lease_ids_of);
    let blocked = block_blobs || !matches!(&rechecked, Some(ids) if ids.is_empty());

    let planned: std::collections::HashSet<(String, String)> =
        plan.blob_candidates.iter().cloned().collect();
    let mut reclaimed_blobs = 0;
    let mut skipped_blobs = if blocked {
        plan.blob_candidates.len()
    } else {
        0
    };
    if !blocked {
        for (channel_id, blob_id) in &plan.blob_candidates {
            let path = blob_path(data_dir, channel_id, blob_id);
            match std::fs::remove_file(&path) {
                Ok(()) => reclaimed_blobs += 1,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(_) => {}
            }
        }
    }
    let (disk_reclaimed, disk_skipped) = match reader_conn {
        Some(connection) => {
            reclaim_disk_blobs(data_dir, connection, &plan.ran_at, blocked, &planned)
        }
        None => (0, 0),
    };
    reclaimed_blobs += disk_reclaimed;
    skipped_blobs += disk_skipped;
    if blocked {
        let mut logged = lease_ids.to_vec();
        if let Some(ids) = &rechecked {
            logged.extend(ids.iter().cloned());
        }
        logged.sort_unstable();
        logged.dedup();
        for id in &logged {
            // Only the lease ID is logged; its owner and content never are.
            tracing::info!(
                lease_id = %id,
                "an unexpired maintenance lease blocks blob reclamation"
            );
        }
    }

    let report = SweepReport {
        expired_uploads: plan.expired_uploads,
        removed_stage_files,
        reclaimed_blobs,
        skipped_blobs,
        ran_at: plan.ran_at,
    };
    write_sweep_checkpoint(data_dir, &report)?;
    Ok(report)
}

/// Walk `data_dir/stage/<channel_id>/<upload_id>` off the writer and remove
/// stage files whose upload has ended and whose channel is not purging
/// (ARCH38-003, ARCH39-002).
fn remove_expired_stage_files(
    data_dir: &Path,
    connection: &Connection,
    locks: &UploadLocks,
) -> usize {
    let is_id = |name: &std::ffi::OsStr| {
        name.to_str()
            .filter(|name| Uuid::parse_str(name).is_ok())
            .map(str::to_owned)
    };
    let mut removed = 0;
    let channels = std::fs::read_dir(data_dir.join(STAGE_DIR));
    for channel in channels.into_iter().flatten().flatten() {
        let Some(channel_id) = is_id(&channel.file_name()) else {
            continue;
        };
        if !channel.file_type().is_ok_and(|kind| kind.is_dir()) {
            continue;
        }
        for file in std::fs::read_dir(channel.path())
            .into_iter()
            .flatten()
            .flatten()
        {
            let Some(upload_id) = is_id(&file.file_name()) else {
                continue;
            };
            if !file.file_type().is_ok_and(|kind| kind.is_file()) {
                continue;
            }
            // The same upload may have been started again since the plan was
            // made. Its routes hold this lock while they write, so look again
            // under it.
            let _guard = locks.lock_blocking(&upload_id);
            if !stage_is_over(connection, &channel_id, &upload_id) {
                continue;
            }
            match std::fs::remove_file(file.path()) {
                Ok(()) => removed += 1,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(_) => {} // Leave it for the next sweep.
            }
        }
    }
    removed
}

/// Whether an upload has ended for good and is not owned by an active purge.
/// Unknown counts as still going.
fn stage_is_over(connection: &Connection, channel_id: &str, upload_id: &str) -> bool {
    connection
        .prepare_cached(
            "SELECT state IN ('expired','cancelled','failed')
                AND NOT EXISTS (
                    SELECT 1 FROM purge_jobs j
                    WHERE j.channel_id = uploads.channel_id AND j.phase <> 'completed')
             FROM uploads WHERE upload_id = ?1 AND channel_id = ?2",
        )
        .and_then(|mut statement| {
            statement.query_row(params![upload_id, channel_id], |row| row.get(0))
        })
        .unwrap_or(false)
}

/// Walk `data_dir/files/<channel_id>/<blob_id>` off the writer to reclaim:
/// 1. Recorded blobs past the grace period whose owning upload was already
///    expired/trimmed or skipped under an earlier maintenance lease (ARCH38-003).
/// 2. Unrecorded files left behind by a crash after rename before DB commit.
///
/// Returns `(reclaimed, skipped)`.
fn reclaim_disk_blobs(
    data_dir: &Path,
    connection: &Connection,
    ran_at: &str,
    blocked: bool,
    planned: &std::collections::HashSet<(String, String)>,
) -> (usize, usize) {
    let cutoff_seconds = crate::server::sessions::parse_rfc3339_seconds(ran_at)
        .and_then(|seconds| u64::try_from(seconds).ok())
        .and_then(|seconds| seconds.checked_sub(BLOB_GRACE_SECONDS));
    let Some(cutoff_seconds) = cutoff_seconds else {
        return (0, 0);
    };
    let cutoff_time = std::time::UNIX_EPOCH + Duration::from_secs(cutoff_seconds);
    let grace_cutoff = rfc3339_utc(cutoff_time);
    let is_id = |name: &std::ffi::OsStr| {
        name.to_str()
            .filter(|name| Uuid::parse_str(name).is_ok())
            .map(str::to_owned)
    };
    let mut reclaimed = 0;
    let mut skipped = 0;
    let channels = std::fs::read_dir(data_dir.join(FILES_DIR));
    for channel in channels.into_iter().flatten().flatten() {
        let Some(channel_id) = is_id(&channel.file_name()) else {
            continue;
        };
        if !channel.file_type().is_ok_and(|kind| kind.is_dir()) {
            continue;
        }
        let purging = connection.query_row(
            "SELECT EXISTS(SELECT 1 FROM purge_jobs
                           WHERE channel_id = ?1 AND phase <> 'completed')
                 OR EXISTS(SELECT 1 FROM channel_lifecycle
                           WHERE channel_id = ?1 AND phase = 'purging')",
            params![channel_id],
            |row| row.get::<_, bool>(0),
        );
        if !matches!(purging, Ok(false)) {
            continue;
        }
        for file in std::fs::read_dir(channel.path())
            .into_iter()
            .flatten()
            .flatten()
        {
            let Some(blob_id) = is_id(&file.file_name()) else {
                continue;
            };
            if planned.contains(&(channel_id.clone(), blob_id.clone())) {
                continue;
            }
            let recorded: Result<Option<(String, String)>, _> = connection
                .query_row(
                    "SELECT b.created_at, c.state
                     FROM blobs b
                     JOIN channels c ON c.channel_id = b.channel_id
                     WHERE b.channel_id = ?1 AND b.blob_id = ?2",
                    params![&channel_id, &blob_id],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional();
            match recorded {
                Ok(None) => {
                    if blocked {
                        continue;
                    }
                    let old = file.metadata().is_ok_and(|meta| {
                        meta.is_file()
                            && meta.modified().is_ok_and(|changed| changed <= cutoff_time)
                    });
                    if old && std::fs::remove_file(file.path()).is_ok() {
                        reclaimed += 1;
                    }
                }
                Ok(Some((created_at, channel_state))) => {
                    if created_at > grace_cutoff {
                        continue;
                    }
                    let reclaimable: Result<bool, _> = connection.query_row(
                        "SELECT
                             NOT EXISTS (
                                 SELECT 1 FROM message_attachments a
                                 WHERE a.channel_id = ?1 AND a.blob_id = ?2)
                             AND (?3 = 'open' OR (?3 = 'archived' AND NOT EXISTS (
                                 SELECT 1 FROM uploads u
                                 WHERE u.blob_id = ?2 AND u.channel_id = ?1
                                   AND NOT EXISTS (
                                       SELECT 1 FROM message_retirements r
                                       WHERE r.channel_id = u.channel_id
                                         AND r.message_id = u.message_id))))
                             AND NOT EXISTS (
                                 SELECT 1 FROM uploads u
                                 WHERE u.channel_id = ?1 AND u.blob_id = ?2
                                   AND u.state = 'complete')",
                        params![&channel_id, &blob_id, &channel_state],
                        |row| row.get(0),
                    );
                    if !matches!(reclaimable, Ok(true)) {
                        continue;
                    }
                    if blocked {
                        skipped += 1;
                    } else if std::fs::remove_file(file.path()).is_ok() {
                        reclaimed += 1;
                    }
                }
                Err(_) => continue,
            }
        }
    }
    (reclaimed, skipped)
}

/// One synchronous sweep for unit tests and direct callers: read the leases,
/// select in the writer, then apply outside it.
#[cfg(test)]
pub fn sweep(
    connection: &mut Connection,
    data_dir: &Path,
    now: SystemTime,
) -> Result<SweepReport, AuthError> {
    let now_seconds = crate::server::sessions::epoch_seconds(now);
    let lease_ids = lease_ids_of(active_leases(data_dir, now_seconds).expect("the leases"));
    let block_blobs = !lease_ids.is_empty();
    let plan = sweep_plan(connection, now, block_blobs)?;
    save_for_readers(connection, data_dir);
    apply_sweep(
        plan,
        data_dir,
        block_blobs,
        &lease_ids,
        &UploadLocks::new(),
        None,
    )
}

/// The sweep reads the database file, and unit tests keep theirs in memory.
#[cfg(test)]
fn save_for_readers(connection: &Connection, data_dir: &Path) {
    let database = data_dir.join(crate::server::fs::DATABASE_FILE);
    let _ = std::fs::remove_file(&database);
    connection
        .execute("VACUUM INTO ?1", params![database.to_str().expect("path")])
        .expect("save the database");
}

/// Write a content-free checkpoint under `maintenance/sweep.json`.
fn write_sweep_checkpoint(data_dir: &Path, report: &SweepReport) -> Result<(), AuthError> {
    let directory = data_dir.join(MAINTENANCE_DIR);
    std::fs::create_dir_all(&directory).map_err(|_| AuthError::Internal)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&directory, std::fs::Permissions::from_mode(0o700));
    }
    let body = serde_json::json!({
        "ran_at": report.ran_at,
        "expired_uploads": report.expired_uploads,
        "removed_stage_files": report.removed_stage_files,
        "reclaimed_blobs": report.reclaimed_blobs,
        "skipped_blobs": report.skipped_blobs,
    })
    .to_string();
    let temp = directory.join(format!("{SWEEP_CHECKPOINT}.tmp"));
    std::fs::write(&temp, body).map_err(|_| AuthError::Internal)?;
    std::fs::rename(&temp, directory.join(SWEEP_CHECKPOINT)).map_err(|_| AuthError::Internal)?;
    Ok(())
}

pub fn stage_dir(data_dir: &Path, channel_id: &str) -> PathBuf {
    data_dir.join(STAGE_DIR).join(channel_id)
}

pub fn blob_dir(data_dir: &Path, channel_id: &str) -> PathBuf {
    data_dir.join(FILES_DIR).join(channel_id)
}

/// Create `stage/` and `files/` owner-only, and one channel directory.
pub fn prepare_channel_dirs(data_dir: &Path, channel_id: &str) -> std::io::Result<()> {
    let stage = stage_dir(data_dir, channel_id);
    let files = blob_dir(data_dir, channel_id);
    std::fs::create_dir_all(&stage)?;
    std::fs::create_dir_all(&files)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        for path in [
            data_dir.join(STAGE_DIR),
            data_dir.join(FILES_DIR),
            stage,
            files,
        ] {
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700))?;
        }
    }
    Ok(())
}

/// The free and total bytes of the data directory's filesystem. A non-Unix
/// target reports `None`, so the pilot threshold is a Linux-server rule.
#[cfg(unix)]
pub fn headroom(data_dir: &Path) -> Option<Headroom> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    let path = CString::new(data_dir.as_os_str().as_bytes()).ok()?;
    let mut stats: libc::statvfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statvfs(path.as_ptr(), &mut stats) } != 0 {
        return None;
    }
    let block = stats.f_frsize.max(1) as u64;
    Some(Headroom {
        available: (stats.f_bavail as u64).saturating_mul(block),
        total: (stats.f_blocks as u64).saturating_mul(block),
    })
}

#[cfg(not(unix))]
pub fn headroom(_data_dir: &Path) -> Option<Headroom> {
    None
}

#[cfg_attr(not(test), allow(dead_code))]
pub fn headroom_refuses(headroom: Headroom) -> bool {
    headroom_refuses_at(headroom, DISK_REFUSE_PERCENT)
}

pub fn headroom_refuses_at(headroom: Headroom, refuse_percent: u64) -> bool {
    headroom.total == 0
        || (headroom.total.saturating_sub(headroom.available)).saturating_mul(100)
            >= headroom.total.saturating_mul(refuse_percent)
}

pub fn headroom_alerts(headroom: Headroom) -> bool {
    headroom.total > 0
        && (headroom.total.saturating_sub(headroom.available)).saturating_mul(100)
            >= headroom.total.saturating_mul(DISK_ALERT_PERCENT)
}

/// Parse a JSON attachment array from the publish body.
pub fn parse_attachments(value: &serde_json::Value) -> Result<Vec<AttachmentInput>, AuthError> {
    let Some(array) = value.as_array() else {
        return Err(AuthError::InvalidPayload);
    };
    if array.len() > MAX_MESSAGE_FILES {
        return Err(AuthError::AttachmentQuotaExceeded);
    }
    let mut attachments = Vec::with_capacity(array.len());
    for entry in array {
        let object = entry.as_object().ok_or(AuthError::InvalidPayload)?;
        let allowed = [
            "upload_id",
            "manifest_index",
            "name",
            "size_bytes",
            "sha256",
        ];
        if object.keys().any(|key| !allowed.contains(&key.as_str())) {
            return Err(AuthError::InvalidPayload);
        }
        let upload_id = object
            .get("upload_id")
            .and_then(serde_json::Value::as_str)
            .ok_or(AuthError::InvalidPayload)?
            .to_owned();
        let manifest_index = object
            .get("manifest_index")
            .and_then(serde_json::Value::as_i64)
            .ok_or(AuthError::InvalidPayload)?;
        let name = object
            .get("name")
            .and_then(serde_json::Value::as_str)
            .ok_or(AuthError::InvalidPayload)?
            .to_owned();
        let size_bytes = object
            .get("size_bytes")
            .and_then(serde_json::Value::as_u64)
            .ok_or(AuthError::InvalidPayload)?;
        let sha256 = object
            .get("sha256")
            .and_then(serde_json::Value::as_str)
            .ok_or(AuthError::InvalidPayload)?
            .to_owned();
        let attachment = AttachmentInput {
            upload_id,
            manifest_index,
            name,
            size_bytes,
            sha256,
        };
        validate_attachment(&attachment)?;
        attachments.push(attachment);
    }
    // Manifest indices must be 1..=n with no duplicate, matching the client
    // manifest order.
    let mut indices: Vec<i64> = attachments
        .iter()
        .map(|attachment| attachment.manifest_index)
        .collect();
    indices.sort_unstable();
    if indices != (1..=attachments.len() as i64).collect::<Vec<_>>() {
        return Err(AuthError::InvalidPayload);
    }
    Ok(attachments)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::Clock;
    use crate::server::context::{OrgContext, OrgKind, OrgRole};
    use crate::server::test_support::{FixedClock, migrated_connection};
    use rusqlite::Connection;

    const ISSUER: &str = "https://id.example.test";
    const TIMESTAMP: &str = "2026-01-01T00:00:00Z";

    struct Fixture {
        connection: Connection,
        context: AuthContext,
        channel_id: String,
        agent_id: String,
        session_id: String,
    }

    fn fixture() -> Fixture {
        fixture_with(migrated_connection())
    }

    fn fixture_with(connection: Connection) -> Fixture {
        let org_id = Uuid::new_v4().to_string();
        connection
            .execute(
                "INSERT INTO organisations (org_id, name, created_at) VALUES (?1, 'Synthetic', ?2)",
                params![org_id, TIMESTAMP],
            )
            .unwrap();
        let account_id = Uuid::new_v4().to_string();
        connection
            .execute(
                "INSERT INTO accounts
                 (account_id, issuer, subject, username, created_at, updated_at)
                 VALUES (?1, ?2, 'subject-a', 'alex', ?3, ?3)",
                params![account_id, ISSUER, TIMESTAMP],
            )
            .unwrap();
        let device_id = Uuid::new_v4().to_string();
        connection
            .execute(
                "INSERT INTO devices
                 (device_id, account_id, hostname_label, created_at, updated_at, last_seen_at)
                 VALUES (?1, ?2, 'host-a', ?3, ?3, ?3)",
                params![device_id, account_id, TIMESTAMP],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO org_memberships
                 (org_id, account_id, role, kind, state, created_at, updated_at)
                 VALUES (?1, ?2, 'admin', 'human', 'active', ?3, ?3)",
                params![org_id, account_id, TIMESTAMP],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO device_org_grants
                 (grant_id, device_id, org_id, account_id, state, created_at)
                 VALUES (?1, ?2, ?3, ?4, 'active', ?5)",
                params![
                    Uuid::new_v4().to_string(),
                    device_id,
                    org_id,
                    account_id,
                    TIMESTAMP
                ],
            )
            .unwrap();
        let channel_id = Uuid::new_v4().to_string();
        connection
            .execute(
                "INSERT INTO channels
                 (channel_id, org_id, name, display_name, head_seq, generation,
                  created_at)
                 VALUES (?1, ?2, 'infra', 'Infra', 1, 1, ?3)",
                params![channel_id, org_id, TIMESTAMP],
            )
            .unwrap();
        let agent_id = Uuid::new_v4().to_string();
        connection
            .execute(
                "INSERT INTO channel_agents
                 (agent_id, channel_id, account_id, state, created_at)
                 VALUES (?1, ?2, ?3, 'active', ?4)",
                params![agent_id, channel_id, account_id, TIMESTAMP],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO channel_agent_names (channel_id, name, agent_id)
                 VALUES (?1, 'infra', ?2)",
                params![channel_id, agent_id],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO channel_memberships
                 (channel_id, agent_id, account_id, device_id, role,
                  visible_from_seq, state, joined_at)
                 VALUES (?1, ?2, ?3, ?4, 'admin', 1, 'active', ?5)",
                params![channel_id, agent_id, account_id, device_id, TIMESTAMP],
            )
            .unwrap();
        let session_id = Uuid::new_v4().to_string();
        connection
            .execute(
                "INSERT INTO agent_sessions
                 (session_id, org_id, channel_id, agent_id, account_id, device_id,
                  hostname_label, tool_label, started_at, last_seen)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'host-a', 'postquay', ?7, ?7)",
                params![
                    session_id, org_id, channel_id, agent_id, account_id, device_id, TIMESTAMP
                ],
            )
            .unwrap();
        Fixture {
            connection,
            context: AuthContext {
                account_id,
                device_id,
                credential_id: Uuid::new_v4().to_string(),
                token_hash: None,
                expires_at: "2026-01-01T00:15:00Z".to_owned(),
                org: OrgContext {
                    org_id,
                    name: "Synthetic".to_owned(),
                    role: OrgRole::Admin,
                    kind: OrgKind::Human,
                },
            },
            channel_id,
            agent_id,
            session_id,
        }
    }

    fn reservation(index: i64, name: &str, size: u64) -> ReservationInput {
        ReservationInput {
            operation_id: Uuid::new_v4().to_string(),
            message_id: Uuid::new_v4().to_string(),
            generation: 1,
            session_id: String::new(),
            manifest_index: index,
            name: name.to_owned(),
            size_bytes: size,
            sha256: "a".repeat(64),
        }
    }

    fn reserve_for(fixture: &mut Fixture, input: &mut ReservationInput) -> ReservationResult {
        input.session_id = fixture.session_id.clone();
        reserve(
            &mut fixture.connection,
            &fixture.context,
            &fixture.channel_id,
            input,
            FixedClock::at(0).now(),
            None,
        )
        .expect("reservation")
    }

    fn commit(fixture: &mut Fixture, upload_id: &str, offset: u64, length: u64) -> u64 {
        commit_chunk(
            &mut fixture.connection,
            &fixture.context,
            upload_id,
            offset,
            length,
            FixedClock::at(0).now(),
        )
        .expect("chunk commit")
    }

    fn finish(fixture: &mut Fixture, upload_id: &str) -> CompleteResult {
        let blob_id = Uuid::new_v4().to_string();
        complete(
            &mut fixture.connection,
            &fixture.context,
            upload_id,
            &blob_id,
            FixedClock::at(0).now(),
        )
        .expect("complete")
    }

    #[test]
    fn a_reservation_is_idempotent_and_a_changed_manifest_conflicts() {
        let mut fixture = fixture();
        let mut input = reservation(1, "notes.txt", 4);
        let first = reserve_for(&mut fixture, &mut input);
        assert_eq!(first.offset, 0);
        assert_eq!(first.state, "reserved");
        let repeat = reserve_for(&mut fixture, &mut input);
        assert_eq!(repeat.upload_id, first.upload_id);
        let mut changed = input.clone();
        changed.sha256 = "b".repeat(64);
        let error = reserve(
            &mut fixture.connection,
            &fixture.context,
            &fixture.channel_id,
            &changed,
            FixedClock::at(0).now(),
            None,
        )
        .unwrap_err();
        assert_eq!(error, AuthError::OperationConflict);
        let count: i64 = fixture
            .connection
            .query_row("SELECT count(*) FROM uploads", [], |row| row.get(0))
            .unwrap();
        assert_eq!(count, 1);
    }

    #[test]
    fn per_file_message_and_channel_bounds_are_refused() {
        let mut fixture = fixture();
        let mut input = reservation(1, "huge.bin", MAX_FILE_BYTES + 1);
        input.session_id = fixture.session_id.clone();
        let error = reserve(
            &mut fixture.connection,
            &fixture.context,
            &fixture.channel_id,
            &input,
            FixedClock::at(0).now(),
            None,
        )
        .unwrap_err();
        assert_eq!(error, AuthError::AttachmentQuotaExceeded);

        let operation = Uuid::new_v4().to_string();
        let message = Uuid::new_v4().to_string();
        for index in 1..=15 {
            let mut entry =
                reservation(index, &format!("file-{index}.bin"), MAX_MESSAGE_BYTES / 15);
            entry.operation_id = operation.clone();
            entry.message_id = message.clone();
            reserve_for(&mut fixture, &mut entry);
        }
        let mut extra = reservation(16, "extra.bin", 4 * 1024 * 1024);
        extra.operation_id = operation.clone();
        extra.message_id = message.clone();
        extra.session_id = fixture.session_id.clone();
        assert_eq!(
            reserve(
                &mut fixture.connection,
                &fixture.context,
                &fixture.channel_id,
                &extra,
                FixedClock::at(0).now(),
                None
            )
            .unwrap_err(),
            AuthError::AttachmentQuotaExceeded
        );
    }

    /// Cancelled uploads take no room. Starting them again must not be a way
    /// around the limits.
    #[test]
    fn restarting_a_cancelled_upload_is_held_to_the_limits() {
        let mut fixture = fixture();
        let now = FixedClock::at(0).now();
        let count = (MAX_CHANNEL_IN_FLIGHT / MAX_FILE_BYTES) as i64;
        let fill = |fixture: &mut Fixture| -> Vec<(ReservationInput, String)> {
            (0..count)
                .map(|_| {
                    let mut input = reservation(1, "large.bin", MAX_FILE_BYTES);
                    let reserved = reserve_for(fixture, &mut input);
                    (input, reserved.upload_id)
                })
                .collect()
        };
        let first = fill(&mut fixture);
        for (_, upload_id) in &first {
            cancel(&mut fixture.connection, &fixture.context, upload_id, now).unwrap();
        }
        let second = fill(&mut fixture);
        let again = |fixture: &mut Fixture| {
            reserve(
                &mut fixture.connection,
                &fixture.context,
                &fixture.channel_id,
                &first[0].0,
                now,
                None,
            )
        };
        assert_eq!(
            again(&mut fixture).unwrap_err(),
            AuthError::AttachmentQuotaExceeded
        );
        // With room again, the same upload restarts.
        cancel(&mut fixture.connection, &fixture.context, &second[0].1, now).unwrap();
        let restarted = again(&mut fixture).unwrap();
        assert_eq!(restarted.upload_id, first[0].1);
        assert!(restarted.reset_stage);
    }

    #[test]
    fn generation_session_membership_and_state_are_checked() {
        let mut fixture = fixture();
        let mut input = reservation(1, "notes.txt", 4);
        input.session_id = fixture.session_id.clone();
        input.generation = 2;
        assert_eq!(
            reserve(
                &mut fixture.connection,
                &fixture.context,
                &fixture.channel_id,
                &input,
                FixedClock::at(0).now(),
                None
            )
            .unwrap_err(),
            AuthError::StaleGeneration
        );
        let mut closed = input.clone();
        closed.generation = 1;
        closed.session_id = Uuid::new_v4().to_string();
        assert_eq!(
            reserve(
                &mut fixture.connection,
                &fixture.context,
                &fixture.channel_id,
                &closed,
                FixedClock::at(0).now(),
                None
            )
            .unwrap_err(),
            AuthError::SessionClosed
        );
        fixture
            .connection
            .execute(
                "UPDATE channel_memberships SET state = 'revoked' WHERE channel_id = ?1",
                params![fixture.channel_id],
            )
            .unwrap();
        let mut open = reservation(1, "notes.txt", 4);
        open.session_id = fixture.session_id.clone();
        assert_eq!(
            reserve(
                &mut fixture.connection,
                &fixture.context,
                &fixture.channel_id,
                &open,
                FixedClock::at(0).now(),
                None
            )
            .unwrap_err(),
            AuthError::NotFound
        );
    }

    #[test]
    fn a_finished_file_is_only_accepted_while_the_channel_and_the_person_are_active() {
        for (change, refusal) in [
            (
                "UPDATE channels SET generation = 2",
                AuthError::StaleGeneration,
            ),
            (
                "UPDATE channels SET state = 'archived'",
                AuthError::ChannelNotOpen,
            ),
            (
                "UPDATE org_memberships SET state = 'disabled'",
                AuthError::AccountDisabled,
            ),
        ] {
            let mut fixture = fixture();
            let mut input = reservation(1, "notes.txt", 4);
            let first = reserve_for(&mut fixture, &mut input);
            commit(&mut fixture, &first.upload_id, 0, 4);
            fixture.connection.execute(change, []).expect(change);
            let (connection, context, now) = (
                &mut fixture.connection,
                &fixture.context,
                FixedClock::at(0).now(),
            );
            let blob = Uuid::new_v4().to_string();
            let refused = complete(connection, context, &first.upload_id, &blob, now);
            assert_eq!(refused.unwrap_err(), refusal);
            if refusal != AuthError::AccountDisabled {
                continue;
            }
            for refused in [
                commit_chunk(connection, context, &first.upload_id, 4, 1, now).map(|_| ()),
                discard(connection, context, &first.upload_id, Discard::Failed),
                cancel(connection, context, &first.upload_id, now).map(|_| ()),
            ] {
                assert_eq!(refused.unwrap_err(), refusal);
            }
        }
    }

    #[test]
    fn a_chunk_rechecks_the_channel_generation_and_state() {
        let mut fixture = fixture();
        let mut input = reservation(1, "notes.txt", 4);
        let first = reserve_for(&mut fixture, &mut input);
        fixture
            .connection
            .execute(
                "UPDATE channels SET generation = 2 WHERE channel_id = ?1",
                params![fixture.channel_id],
            )
            .unwrap();
        assert_eq!(
            commit_chunk(
                &mut fixture.connection,
                &fixture.context,
                &first.upload_id,
                0,
                4,
                FixedClock::at(0).now()
            )
            .unwrap_err(),
            AuthError::StaleGeneration
        );
        fixture
            .connection
            .execute(
                "UPDATE channels SET generation = 1, state = 'archived'
                 WHERE channel_id = ?1",
                params![fixture.channel_id],
            )
            .unwrap();
        assert_eq!(
            commit_chunk(
                &mut fixture.connection,
                &fixture.context,
                &first.upload_id,
                0,
                4,
                FixedClock::at(0).now()
            )
            .unwrap_err(),
            AuthError::ChannelNotOpen
        );
        let offset: i64 = fixture
            .connection
            .query_row(
                "SELECT durable_offset FROM uploads WHERE upload_id = ?1",
                params![&first.upload_id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(offset, 0, "a refused chunk never moves the durable offset");
    }

    #[test]
    fn the_expiry_slides_on_each_chunk_and_an_expired_reservation_is_reset() {
        let mut fixture = fixture();
        let mut input = reservation(1, "notes.txt", 4);
        let first = reserve_for(&mut fixture, &mut input);
        let before = first.expires_at.clone();
        commit(&mut fixture, &first.upload_id, 0, 4);
        let (expires, offset): (String, i64) = fixture
            .connection
            .query_row(
                "SELECT expires_at, durable_offset FROM uploads WHERE upload_id = ?1",
                params![&first.upload_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(offset, 4);
        assert!(
            expires >= before,
            "the expiry slides on each accepted chunk"
        );
        fixture
            .connection
            .execute(
                "UPDATE uploads SET state = 'expired' WHERE upload_id = ?1",
                params![&first.upload_id],
            )
            .unwrap();
        let replay = reserve_for(&mut fixture, &mut input);
        assert_eq!(replay.upload_id, first.upload_id);
        assert_eq!(replay.offset, 0, "an expired reservation restarts at zero");
        assert_eq!(replay.state, "reserved");
        assert!(replay.reset_stage, "the stale stage is cleared on replay");
    }

    #[test]
    fn a_reservation_expired_by_time_is_reset_on_replay_and_the_next_chunk_succeeds() {
        let mut fixture = fixture();
        let mut input = reservation(1, "notes.txt", 8);
        let first = reserve_for(&mut fixture, &mut input);
        assert_eq!(commit(&mut fixture, &first.upload_id, 0, 4), 4);

        // Nothing wrote `state = 'expired'`: the sliding expiry alone elapsed.
        // A replay must restart at zero and clear the stale stage, not return an
        // unusable offset for a reservation that can never accept a chunk again.
        let replay = reserve(
            &mut fixture.connection,
            &fixture.context,
            &fixture.channel_id,
            &input,
            FixedClock::at(EXPIRY_SECONDS + 1).now(),
            None,
        )
        .expect("a replay after the expiry resets the reservation");
        assert_eq!(replay.upload_id, first.upload_id);
        assert_eq!(replay.offset, 0, "an elapsed expiry restarts at zero");
        assert_eq!(replay.state, "reserved");
        assert!(replay.reset_stage, "the stale stage is discarded on replay");
        let (offset, state, expires): (i64, String, String) = fixture
            .connection
            .query_row(
                "SELECT durable_offset, state, expires_at FROM uploads WHERE upload_id = ?1",
                params![&first.upload_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!(offset, 0);
        assert_eq!(state, "reserved");
        assert_eq!(expires, replay.expires_at);

        // The reset reservation accepts the next chunk at offset zero.
        let end = commit_chunk(
            &mut fixture.connection,
            &fixture.context,
            &first.upload_id,
            0,
            8,
            FixedClock::at(EXPIRY_SECONDS + 2).now(),
        )
        .expect("the reset reservation accepts a chunk");
        assert_eq!(end, 8);
    }

    #[test]
    fn a_completed_but_unpublished_upload_still_counts_against_the_channel_bound() {
        let mut fixture = fixture();
        let mut reserved = Vec::new();
        for index in 1..=4 {
            let mut input = reservation(1, &format!("part-{index}.bin"), MAX_FILE_BYTES);
            input.operation_id = Uuid::new_v4().to_string();
            input.message_id = Uuid::new_v4().to_string();
            let result = reserve_for(&mut fixture, &mut input);
            reserved.push((input, result));
        }
        let mut extra = reservation(1, "extra.bin", 4);
        extra.session_id = fixture.session_id.clone();
        assert_eq!(
            reserve(
                &mut fixture.connection,
                &fixture.context,
                &fixture.channel_id,
                &extra,
                FixedClock::at(0).now(),
                None,
            )
            .unwrap_err(),
            AuthError::AttachmentQuotaExceeded,
            "four 256 MiB reservations fill the 1 GiB channel bound"
        );

        // Complete one without publishing it. The blob is durable but no reader
        // can see it, and nothing reclaims it until F-030, so it must keep
        // occupying the channel bound.
        let (input, finished) = reserved.remove(0);
        fixture
            .connection
            .execute(
                "UPDATE uploads SET durable_offset = size_bytes, state = 'uploading'
                 WHERE upload_id = ?1",
                params![&finished.upload_id],
            )
            .unwrap();
        let blob_id = Uuid::new_v4().to_string();
        complete(
            &mut fixture.connection,
            &fixture.context,
            &finished.upload_id,
            &blob_id,
            FixedClock::at(0).now(),
        )
        .expect("complete");
        let mut extra = reservation(1, "extra.bin", 4);
        extra.session_id = fixture.session_id.clone();
        assert_eq!(
            reserve(
                &mut fixture.connection,
                &fixture.context,
                &fixture.channel_id,
                &extra,
                FixedClock::at(0).now(),
                None,
            )
            .unwrap_err(),
            AuthError::AttachmentQuotaExceeded,
            "a completed but unpublished blob still occupies the channel"
        );

        // Publishing the blob commits the reference, so it leaves the bound.
        fixture
            .connection
            .execute(
                "INSERT INTO messages
                 (channel_id, message_id, thread_id, parent_id, sender_agent_id,
                  recipient_agent_id, kind, requires_response, subject, body, created_at)
                 VALUES (?1, ?2, ?2, NULL, ?3, NULL, 'status', 0, '', 'x', ?4)",
                params![
                    fixture.channel_id,
                    input.message_id,
                    fixture.agent_id,
                    TIMESTAMP
                ],
            )
            .unwrap();
        let tx = fixture.connection.transaction().unwrap();
        insert_published_attachments(
            &tx,
            &fixture.channel_id,
            &fixture.agent_id,
            1,
            &input.operation_id,
            &input.message_id,
            &[AttachmentInput {
                upload_id: finished.upload_id.clone(),
                manifest_index: input.manifest_index,
                name: input.name.clone(),
                size_bytes: input.size_bytes,
                sha256: input.sha256.clone(),
            }],
            TIMESTAMP,
        )
        .expect("publish attachment");
        tx.commit().unwrap();
        let accepted = reserve_for(&mut fixture, &mut extra);
        assert_eq!(accepted.offset, 0, "a published blob frees its bound");
    }

    #[test]
    fn an_offset_mismatch_reports_the_durable_offset_and_never_appends() {
        let mut fixture = fixture();
        let mut input = reservation(1, "notes.txt", 8);
        let reserved = reserve_for(&mut fixture, &mut input);
        commit(&mut fixture, &reserved.upload_id, 0, 4);
        let error = commit_chunk(
            &mut fixture.connection,
            &fixture.context,
            &reserved.upload_id,
            0,
            4,
            FixedClock::at(0).now(),
        )
        .unwrap_err();
        assert_eq!(error, AuthError::UploadOffsetMismatch { offset: 4 });
        assert_eq!(error.status().as_u16(), 409);
        assert_eq!(error.code(), "upload_offset_mismatch");
        let offset: i64 = fixture
            .connection
            .query_row(
                "SELECT durable_offset FROM uploads WHERE upload_id = ?1",
                params![&reserved.upload_id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(offset, 4);
    }

    #[test]
    fn a_chunk_beyond_the_reserved_size_and_a_zero_chunk_are_refused() {
        let mut fixture = fixture();
        let mut input = reservation(1, "notes.txt", 4);
        let reserved = reserve_for(&mut fixture, &mut input);
        assert_eq!(
            commit_chunk(
                &mut fixture.connection,
                &fixture.context,
                &reserved.upload_id,
                0,
                5,
                FixedClock::at(0).now()
            )
            .unwrap_err(),
            AuthError::UploadSizeMismatch
        );
        assert_eq!(
            commit_chunk(
                &mut fixture.connection,
                &fixture.context,
                &reserved.upload_id,
                0,
                0,
                FixedClock::at(0).now()
            )
            .unwrap_err(),
            AuthError::InvalidPayload
        );
    }

    #[test]
    fn completion_requires_the_reserved_length_and_is_idempotent() {
        let mut fixture = fixture();
        let mut input = reservation(1, "notes.txt", 4);
        let reserved = reserve_for(&mut fixture, &mut input);
        commit(&mut fixture, &reserved.upload_id, 0, 4);
        let finished = finish(&mut fixture, &reserved.upload_id);
        assert_eq!(finished.size_bytes, 4);
        assert_eq!(finished.sha256, input.sha256);
        let again = finish(&mut fixture, &reserved.upload_id);
        assert_eq!(again.blob_id, finished.blob_id);
        let blobs: i64 = fixture
            .connection
            .query_row("SELECT count(*) FROM blobs", [], |row| row.get(0))
            .unwrap();
        assert_eq!(blobs, 1);
    }

    /// An archived channel keeps its uploads as they are, and nothing touches
    /// their files.
    #[test]
    fn an_upload_in_an_archived_channel_is_left_alone() {
        let mut fixture = fixture();
        let mut input = reservation(1, "notes.txt", 4);
        let id = reserve_for(&mut fixture, &mut input).upload_id;
        let now = FixedClock::at(0).now();
        let growing = |fixture: &Fixture, now| {
            super::growing(&fixture.connection, &fixture.context, &id, now).map(|found| found.state)
        };
        assert_eq!(growing(&fixture, now).as_deref(), Ok("reserved"));
        let late = FixedClock::at(EXPIRY_SECONDS + 1).now();
        assert_eq!(growing(&fixture, late), Err(AuthError::UploadExpired));

        let set = |fixture: &Fixture, state: &str| {
            let sql = "UPDATE channels SET state = ?1, generation = 2";
            fixture.connection.execute(sql, params![state]).unwrap();
        };
        set(&fixture, "archived");
        let closed = || Err(AuthError::ChannelNotOpen);
        assert_eq!(growing(&fixture, now), closed());
        let context = fixture.context.clone();
        let cancelled = cancel(&mut fixture.connection, &context, &id, now);
        assert_eq!(cancelled.map(|_| String::new()), closed());
        let discarded = discard(&mut fixture.connection, &context, &id, Discard::Failed);
        assert_eq!(discarded.map(|()| String::new()), closed());

        // After a restore it can never finish, but it can be cancelled.
        set(&fixture, "open");
        assert_eq!(growing(&fixture, now), Err(AuthError::StaleGeneration));
        cancel(&mut fixture.connection, &context, &id, now).expect("cancel");
    }

    #[test]
    fn cancel_is_idempotent_and_a_complete_upload_is_not_cancellable() {
        let mut fixture = fixture();
        let mut input = reservation(1, "notes.txt", 4);
        let reserved = reserve_for(&mut fixture, &mut input);
        assert!(
            cancel(
                &mut fixture.connection,
                &fixture.context,
                &reserved.upload_id,
                FixedClock::at(0).now()
            )
            .unwrap()
            .remove_stage
        );
        let state: String = fixture
            .connection
            .query_row(
                "SELECT state FROM uploads WHERE upload_id = ?1",
                params![&reserved.upload_id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(state, "cancelled");
        assert!(
            cancel(
                &mut fixture.connection,
                &fixture.context,
                &reserved.upload_id,
                FixedClock::at(0).now()
            )
            .is_ok()
        );

        let mut second = reservation(1, "notes.txt", 4);
        let reserved = reserve_for(&mut fixture, &mut second);
        commit(&mut fixture, &reserved.upload_id, 0, 4);
        finish(&mut fixture, &reserved.upload_id);
        assert_eq!(
            cancel(
                &mut fixture.connection,
                &fixture.context,
                &reserved.upload_id,
                FixedClock::at(0).now()
            )
            .unwrap_err(),
            AuthError::UploadNotCancellable
        );
    }

    #[test]
    fn another_account_gets_the_uniform_404_for_status_and_cancel() {
        let mut fixture = fixture();
        let mut input = reservation(1, "notes.txt", 4);
        let reserved = reserve_for(&mut fixture, &mut input);
        let mut stranger = fixture.context.clone();
        stranger.account_id = Uuid::new_v4().to_string();
        assert_eq!(
            status(&fixture.connection, &stranger, &reserved.upload_id).unwrap_err(),
            AuthError::NotFound
        );
        assert_eq!(
            cancel(
                &mut fixture.connection,
                &stranger,
                &reserved.upload_id,
                FixedClock::at(0).now()
            )
            .unwrap_err(),
            AuthError::NotFound
        );
        assert_eq!(
            status(&fixture.connection, &stranger, &Uuid::new_v4().to_string()).unwrap_err(),
            AuthError::NotFound
        );
    }

    #[test]
    fn publish_requires_a_complete_matching_upload() {
        let mut fixture = fixture();
        let operation = Uuid::new_v4().to_string();
        let message = Uuid::new_v4().to_string();
        let mut input = reservation(1, "notes.txt", 4);
        input.operation_id = operation.clone();
        input.message_id = message.clone();
        let reserved = reserve_for(&mut fixture, &mut input);
        let attachment = AttachmentInput {
            upload_id: reserved.upload_id.clone(),
            manifest_index: 1,
            name: input.name.clone(),
            size_bytes: input.size_bytes,
            sha256: input.sha256.clone(),
        };
        let transaction = fixture.connection.transaction().unwrap();
        let error = insert_published_attachments(
            &transaction,
            &fixture.channel_id,
            &fixture.agent_id,
            1,
            &operation,
            &message,
            std::slice::from_ref(&attachment),
            TIMESTAMP,
        )
        .unwrap_err();
        assert_eq!(error, AuthError::UploadNotComplete);
        transaction.rollback().unwrap();

        commit(&mut fixture, &reserved.upload_id, 0, 4);
        finish(&mut fixture, &reserved.upload_id);
        fixture
            .connection
            .execute(
                "INSERT INTO messages
                 (channel_id, message_id, thread_id, parent_id, sender_agent_id,
                  recipient_agent_id, kind, requires_response, subject, body, created_at)
                 VALUES (?1, ?2, ?2, NULL, ?3, NULL, 'status', 0, '', 'x', ?4)",
                params![fixture.channel_id, message, fixture.agent_id, TIMESTAMP],
            )
            .unwrap();
        let transaction = fixture.connection.transaction().unwrap();
        insert_published_attachments(
            &transaction,
            &fixture.channel_id,
            &fixture.agent_id,
            1,
            &operation,
            &message,
            std::slice::from_ref(&attachment),
            TIMESTAMP,
        )
        .expect("complete upload publishes");
        transaction.commit().unwrap();

        let mut foreign = attachment.clone();
        foreign.upload_id = Uuid::new_v4().to_string();
        let transaction = fixture.connection.transaction().unwrap();
        assert_eq!(
            insert_published_attachments(
                &transaction,
                &fixture.channel_id,
                &fixture.agent_id,
                1,
                &operation,
                &message,
                &[foreign],
                TIMESTAMP,
            )
            .unwrap_err(),
            AuthError::NotFound
        );
        transaction.rollback().unwrap();
    }

    #[test]
    fn a_committed_attachment_is_visible_in_order_and_immutable() {
        let mut fixture = fixture();
        let operation = Uuid::new_v4().to_string();
        let message = Uuid::new_v4().to_string();
        let mut entries = Vec::new();
        for index in 1..=2 {
            let mut input = reservation(index, &format!("file-{index}.txt"), 4);
            input.operation_id = operation.clone();
            input.message_id = message.clone();
            let reserved = reserve_for(&mut fixture, &mut input);
            commit(&mut fixture, &reserved.upload_id, 0, 4);
            finish(&mut fixture, &reserved.upload_id);
            entries.push(AttachmentInput {
                upload_id: reserved.upload_id,
                manifest_index: index,
                name: input.name.clone(),
                size_bytes: input.size_bytes,
                sha256: input.sha256.clone(),
            });
        }
        fixture
            .connection
            .execute(
                "INSERT INTO messages
                 (channel_id, message_id, thread_id, parent_id, sender_agent_id,
                  recipient_agent_id, kind, requires_response, subject, body, created_at)
                 VALUES (?1, ?2, ?2, NULL, ?3, NULL, 'status', 0, '', 'x', ?4)",
                params![fixture.channel_id, message, fixture.agent_id, TIMESTAMP],
            )
            .unwrap();
        let transaction = fixture.connection.transaction().unwrap();
        insert_published_attachments(
            &transaction,
            &fixture.channel_id,
            &fixture.agent_id,
            1,
            &operation,
            &message,
            &entries,
            TIMESTAMP,
        )
        .expect("publish");
        transaction.commit().unwrap();
        let records = attachments_for_message(&fixture.connection, &fixture.channel_id, &message)
            .expect("attachments");
        assert_eq!(records.len(), 2);
        assert_eq!(records[0].index, 1);
        assert_eq!(records[1].index, 2);
        assert!(
            fixture
                .connection
                .execute(
                    "UPDATE message_attachments SET name = 'rewritten' WHERE channel_id = ?1",
                    params![fixture.channel_id]
                )
                .is_err(),
            "committed attachments are immutable"
        );
    }

    #[test]
    fn duplicate_manifest_names_and_bad_shapes_are_refused() {
        let names = vec!["Report.txt".to_owned(), "report.TXT".to_owned()];
        assert_eq!(
            refuse_duplicate_attachment_names(&names).unwrap_err(),
            AuthError::InvalidAttachmentName
        );
        for name in ["../escape", "a/b", "CON", ""] {
            let input = AttachmentInput {
                upload_id: Uuid::new_v4().to_string(),
                manifest_index: 1,
                name: name.to_owned(),
                size_bytes: 1,
                sha256: "a".repeat(64),
            };
            assert_eq!(
                validate_attachment(&input).unwrap_err(),
                AuthError::InvalidAttachmentName,
                "{name:?}"
            );
        }
        let body = serde_json::json!([{"upload_id": Uuid::new_v4().to_string(),
            "manifest_index": 2, "name": "a.txt", "size_bytes": 1,
            "sha256": "a".repeat(64)}]);
        assert_eq!(
            parse_attachments(&body).unwrap_err(),
            AuthError::InvalidPayload
        );
    }

    #[test]
    fn download_authorisation_is_uniform_404_and_respects_visibility() {
        let mut fixture = fixture();
        let operation = Uuid::new_v4().to_string();
        let message = Uuid::new_v4().to_string();
        let mut input = reservation(1, "notes.txt", 4);
        input.operation_id = operation.clone();
        input.message_id = message.clone();
        let reserved = reserve_for(&mut fixture, &mut input);
        commit(&mut fixture, &reserved.upload_id, 0, 4);
        finish(&mut fixture, &reserved.upload_id);
        let attachment = AttachmentInput {
            upload_id: reserved.upload_id,
            manifest_index: 1,
            name: input.name.clone(),
            size_bytes: 4,
            sha256: input.sha256.clone(),
        };
        fixture
            .connection
            .execute(
                "INSERT INTO messages
                 (channel_id, message_id, thread_id, parent_id, sender_agent_id,
                  recipient_agent_id, kind, requires_response, subject, body, created_at)
                 VALUES (?1, ?2, ?2, NULL, ?3, NULL, 'status', 0, '', 'x', ?4)",
                params![fixture.channel_id, message, fixture.agent_id, TIMESTAMP],
            )
            .unwrap();
        let transaction = fixture.connection.transaction().unwrap();
        insert_published_attachments(
            &transaction,
            &fixture.channel_id,
            &fixture.agent_id,
            1,
            &operation,
            &message,
            &[attachment],
            TIMESTAMP,
        )
        .unwrap();
        transaction
            .execute(
                "INSERT INTO message_receipts
                 (channel_id, sender_agent_id, operation_id, digest, message_id, seq, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, 1, ?6)",
                params![
                    fixture.channel_id,
                    fixture.agent_id,
                    operation,
                    "a".repeat(64),
                    message,
                    TIMESTAMP
                ],
            )
            .unwrap();
        transaction.commit().unwrap();

        let record = download_record(
            &fixture.connection,
            &fixture.context,
            &fixture.channel_id,
            &message,
            1,
        )
        .expect("authorised download");
        assert_eq!(record.size_bytes, 4);
        assert_eq!(record.blob_id.len(), 36);

        let mut stranger = fixture.context.clone();
        stranger.account_id = Uuid::new_v4().to_string();
        assert_eq!(
            download_record(
                &fixture.connection,
                &stranger,
                &fixture.channel_id,
                &message,
                1
            )
            .unwrap_err(),
            AuthError::NotFound
        );
        assert_eq!(
            download_record(
                &fixture.connection,
                &fixture.context,
                &fixture.channel_id,
                &message,
                2
            )
            .unwrap_err(),
            AuthError::NotFound
        );
        fixture
            .connection
            .execute(
                "UPDATE channel_memberships SET visible_from_seq = 2 WHERE channel_id = ?1",
                params![fixture.channel_id],
            )
            .unwrap();
        assert_eq!(
            download_record(
                &fixture.connection,
                &fixture.context,
                &fixture.channel_id,
                &message,
                1
            )
            .unwrap_err(),
            AuthError::NotFound
        );
    }

    #[test]
    fn a_stream_recheck_fails_after_the_access_token_is_revoked() {
        let fixture = fixture();
        let mut context = fixture.context.clone();
        let token_hash = [7u8; 32];
        context.token_hash = Some(token_hash);
        fixture
            .connection
            .execute(
                "INSERT INTO access_tokens
                 (token_hash, account_id, device_id, grant_id, org_id, issued_at, expires_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                params![
                    token_hash.as_slice(),
                    context.account_id,
                    context.device_id,
                    context.credential_id,
                    context.org.org_id,
                    TIMESTAMP,
                    context.expires_at,
                ],
            )
            .unwrap();
        recheck_stream(
            &fixture.connection,
            &context,
            None,
            &fixture.channel_id,
            &fixture.agent_id,
            FixedClock::at(0).now(),
        )
        .expect("a live token keeps the stream open");
        fixture
            .connection
            .execute(
                "UPDATE access_tokens SET revoked_at = ?2 WHERE token_hash = ?1",
                params![token_hash.as_slice(), TIMESTAMP],
            )
            .unwrap();
        assert_eq!(
            recheck_stream(
                &fixture.connection,
                &context,
                None,
                &fixture.channel_id,
                &fixture.agent_id,
                FixedClock::at(0).now()
            )
            .unwrap_err(),
            AuthError::InvalidToken
        );
    }

    #[test]
    fn a_stream_recheck_fails_after_the_browser_signs_out() {
        let fixture = fixture();
        let session = [7u8; 32];
        fixture
            .connection
            .execute(
                "INSERT INTO web_sessions
                 (session_hash, csrf_hash, org_id, account_id, device_id, strong,
                  created_at, last_seen_at, expires_at)
                 VALUES (?1, ?1, ?2, ?3, ?4, 0, ?5, ?5, '2999-01-01T00:00:00Z')",
                params![
                    session.as_slice(),
                    fixture.context.org.org_id,
                    fixture.context.account_id,
                    fixture.context.device_id,
                    TIMESTAMP
                ],
            )
            .unwrap();
        let recheck = || {
            recheck_stream(
                &fixture.connection,
                &fixture.context,
                Some(&session),
                &fixture.channel_id,
                &fixture.agent_id,
                FixedClock::at(0).now(),
            )
        };
        recheck().expect("a signed-in browser continues");
        fixture
            .connection
            .execute("UPDATE web_sessions SET revoked_at = ?1", [TIMESTAMP])
            .unwrap();
        assert_eq!(recheck().unwrap_err(), AuthError::SignInRequired);
    }

    #[test]
    fn a_stream_recheck_fails_after_a_device_or_membership_revocation() {
        let fixture = fixture();
        recheck_stream(
            &fixture.connection,
            &fixture.context,
            None,
            &fixture.channel_id,
            &fixture.agent_id,
            FixedClock::at(0).now(),
        )
        .expect("an active stream continues");
        fixture
            .connection
            .execute(
                "UPDATE devices SET revoked_at = ?2 WHERE device_id = ?1",
                params![fixture.context.device_id, TIMESTAMP],
            )
            .unwrap();
        assert_eq!(
            recheck_stream(
                &fixture.connection,
                &fixture.context,
                None,
                &fixture.channel_id,
                &fixture.agent_id,
                FixedClock::at(0).now()
            )
            .unwrap_err(),
            AuthError::DeviceRevoked
        );

        let second = self::fixture();
        second
            .connection
            .execute(
                "UPDATE channel_memberships SET state = 'revoked' WHERE channel_id = ?1",
                params![second.channel_id],
            )
            .unwrap();
        assert_eq!(
            recheck_stream(
                &second.connection,
                &second.context,
                None,
                &second.channel_id,
                &second.agent_id,
                FixedClock::at(0).now()
            )
            .unwrap_err(),
            AuthError::NotFound
        );

        let mut third = self::fixture();
        third.context.expires_at = "1970-01-01T00:00:00Z".to_owned();
        assert_eq!(
            recheck_stream(
                &third.connection,
                &third.context,
                None,
                &third.channel_id,
                &third.agent_id,
                FixedClock::at(0).now()
            )
            .unwrap_err(),
            AuthError::TokenExpired
        );
    }

    #[test]
    fn range_parsing_accepts_one_bounded_range_only() {
        assert_eq!(parse_range("bytes=0-9", 100), Some(Some((0, 9))));
        assert_eq!(parse_range("bytes=10-", 100), Some(Some((10, 99))));
        assert_eq!(parse_range("bytes=90-200", 100), Some(Some((90, 99))));
        assert_eq!(parse_range("bytes=0-9,20-29", 100), None);
        assert_eq!(parse_range("bytes=100-", 100), None);
        assert_eq!(parse_range("bytes=9-0", 100), None);
        assert_eq!(parse_range("bytes=-5", 100), None);
        assert_eq!(parse_range("items=0-1", 100), None);
    }

    #[test]
    fn a_nearly_full_disk_takes_no_new_upload() {
        let mut fixture = fixture();
        let mut input = reservation(1, "notes.txt", 10);
        input.session_id = fixture.session_id.clone();
        let mut at = |available| {
            let result = reserve(
                &mut fixture.connection,
                &fixture.context,
                &fixture.channel_id,
                &input,
                FixedClock::at(0).now(),
                Some(Headroom {
                    available,
                    total: 100,
                }),
            );
            let rows: i64 = fixture
                .connection
                .query_row("SELECT count(*) FROM uploads", [], |row| row.get(0))
                .expect("count");
            (result.map(|_| ()), rows)
        };
        assert_eq!(at(14), (Err(AuthError::InsufficientStorage), 0));
        assert_eq!(at(30), (Ok(()), 1));
    }

    #[test]
    fn the_headroom_thresholds_refuse_bulk_at_eighty_five_percent() {
        assert!(!headroom_refuses(Headroom {
            available: 30,
            total: 100
        }));
        assert!(headroom_alerts(Headroom {
            available: 30,
            total: 100
        }));
        assert!(headroom_refuses(Headroom {
            available: 14,
            total: 100
        }));
        assert!(headroom_refuses(Headroom {
            available: 0,
            total: 0
        }));
        assert!(headroom_refuses_at(
            Headroom {
                available: 8,
                total: 100
            },
            85
        ));
        assert!(!headroom_refuses_at(
            Headroom {
                available: 8,
                total: 100
            },
            100
        ));
        assert!(headroom_refuses_at(
            Headroom {
                available: 0,
                total: 100
            },
            100
        ));
    }

    /// A completed or cancelled upload must not leave its mutex in the
    /// process-lifetime map; otherwise every upload ID accumulates forever.
    #[tokio::test]
    async fn upload_locks_are_removed_once_no_holder_remains() {
        let locks = UploadLocks::new();
        assert_eq!(locks.tracked(), 0);
        let first = locks.lock("a").await;
        assert_eq!(locks.tracked(), 1);
        drop(first);
        assert_eq!(locks.tracked(), 0, "a released upload leaves no entry");
        let second = locks.lock("b").await;
        let third = locks.lock("c").await;
        assert_eq!(locks.tracked(), 2);
        drop(second);
        assert_eq!(locks.tracked(), 1, "a live holder keeps its own entry");
        drop(third);
        assert_eq!(locks.tracked(), 0);
    }

    /// Cancelling a contending waiter after the previous holder releases must
    /// still remove the per-upload entry from the map.
    #[tokio::test]
    async fn upload_locks_are_removed_when_a_contending_waiter_is_cancelled() {
        let locks = UploadLocks::new();
        let holder = locks.lock("u-cancel").await;
        assert_eq!(locks.tracked(), 1);
        let mut waiter = Box::pin(locks.lock("u-cancel"));
        // Poll the waiter once so it reserves the entry and parks on lock_owned.
        assert!(
            tokio::time::timeout(Duration::from_millis(10), &mut waiter)
                .await
                .is_err()
        );
        // Holder drops while waiter is still alive (strong_count > 1).
        drop(holder);
        // Now cancel the waiter without polling it to completion.
        drop(waiter);
        assert_eq!(
            locks.tracked(),
            0,
            "cancelled waiter must not leak the per-upload mutex entry"
        );
    }

    /// A chunk commit carries no filesystem handle, so the write lock is free
    /// while a slow stage append runs. This mirrors the route, which writes and
    /// fsyncs the stage before the short commit transaction.
    #[test]
    fn a_stage_append_never_holds_the_writer_transaction() {
        let (directory, path, connection) = crate::server::test_support::temp_database();
        let mut fixture = fixture_with(connection);
        let mut input = reservation(1, "notes.txt", 4);
        let reserved = reserve_for(&mut fixture, &mut input);
        let stage = directory.path().join(&reserved.upload_id);
        std::fs::write(&stage, b"abcd").unwrap();

        let slow_stage = stage.clone();
        let appending = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(300));
            std::fs::read(&slow_stage).expect("read the stage")
        });

        let other = rusqlite::Connection::open(&path).expect("second connection");
        other
            .busy_timeout(Duration::from_millis(10))
            .expect("busy timeout");
        let started = std::time::Instant::now();
        let mut acquired = false;
        while started.elapsed() < Duration::from_millis(200) {
            if other.execute_batch("BEGIN IMMEDIATE;").is_ok() {
                acquired = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(
            acquired,
            "the write lock was held while the stage append ran"
        );
        other.execute_batch("ROLLBACK;").expect("rollback");

        let end = commit(&mut fixture, &reserved.upload_id, 0, 4);
        assert_eq!(end, 4);
        assert_eq!(appending.join().expect("file thread"), b"abcd");
    }

    fn set_expiry(fixture: &Fixture, upload_id: &str, expires_at: &str) {
        fixture
            .connection
            .execute(
                "UPDATE uploads SET expires_at = ?2 WHERE upload_id = ?1",
                params![upload_id, expires_at],
            )
            .unwrap();
    }

    fn upload_state(fixture: &Fixture, upload_id: &str) -> String {
        fixture
            .connection
            .query_row(
                "SELECT state FROM uploads WHERE upload_id = ?1",
                params![upload_id],
                |row| row.get(0),
            )
            .unwrap()
    }

    fn insert_blob(fixture: &Fixture, blob_id: &str, created_at: &str) {
        fixture
            .connection
            .execute(
                "INSERT INTO blobs (blob_id, channel_id, size_bytes, sha256, created_at)
                 VALUES (?1, ?2, 4, ?3, ?4)",
                params![blob_id, fixture.channel_id, "a".repeat(64), created_at],
            )
            .unwrap();
    }

    /// The channel was archived while a trim still had files to remove.
    #[test]
    fn an_archive_loses_only_the_files_of_deleted_messages() {
        let directory = tempfile::tempdir().unwrap();
        let mut fixture = fixture();
        prepare_channel_dirs(directory.path(), &fixture.channel_id).unwrap();
        let mut files = Vec::new();
        for (index, named, deleted) in [(1, true, true), (2, true, false), (3, false, true)] {
            let mut input = reservation(index, "file.txt", 4);
            input.operation_id = Uuid::new_v4().to_string();
            input.message_id = Uuid::new_v4().to_string();
            input.manifest_index = 1;
            let row = reserve_for(&mut fixture, &mut input);
            let blob_id = Uuid::new_v4().to_string();
            let connection = &fixture.connection;
            connection
                .execute(
                    "INSERT INTO blobs (blob_id, channel_id, size_bytes, sha256, created_at)
                     VALUES (?1, ?2, 4, printf('%064d', 0), '1970-01-01T00:00:00Z')",
                    params![blob_id, fixture.channel_id],
                )
                .unwrap();
            connection
                .execute(
                    "UPDATE uploads SET state = ?1, blob_id = ?2, durable_offset = 4,
                         completed_at = '1970-01-01T00:00:00Z' WHERE upload_id = ?3",
                    params![
                        if named { "complete" } else { "expired" },
                        named.then_some(&blob_id),
                        row.upload_id
                    ],
                )
                .unwrap();
            if deleted {
                connection
                    .execute(
                        "INSERT INTO message_retirements
                         SELECT channel_id, org_id, ?1, ?1, ?1, 1, '1970-01-01T00:00:00Z'
                         FROM channels WHERE channel_id = ?2",
                        params![input.message_id, fixture.channel_id],
                    )
                    .unwrap();
            }
            let path = blob_path(directory.path(), &fixture.channel_id, &blob_id);
            std::fs::write(&path, b"abcd").unwrap();
            files.push(path);
        }
        let mut left = |state: &str, phase: &str| {
            let connection = &fixture.connection;
            connection
                .execute("UPDATE channels SET state = ?1", [state])
                .unwrap();
            connection
                .execute(
                    "INSERT INTO channel_lifecycle (channel_id, phase, updated_at)
                     SELECT channel_id, ?1, '1970-01-01T00:00:00Z' FROM channels WHERE true
                     ON CONFLICT(channel_id) DO UPDATE SET phase = excluded.phase",
                    [phase],
                )
                .unwrap();
            let now = FixedClock::at(1_800_000_000).now();
            sweep(&mut fixture.connection, directory.path(), now).expect("sweep");
            files.iter().map(|file| file.exists()).collect::<Vec<_>>()
        };
        assert_eq!(left("archived", "purging"), [true, true, true]);
        assert_eq!(left("archived", "archived"), [false, true, false]);
        assert_eq!(left("open", "open"), [false, false, false]);
    }

    #[test]
    fn a_sweep_expires_only_due_reservations_and_removes_their_stages() {
        let directory = tempfile::tempdir().unwrap();
        let data_dir = directory.path();
        let mut fixture = fixture();
        prepare_channel_dirs(data_dir, &fixture.channel_id).unwrap();

        let mut due = reservation(1, "due.txt", 4);
        let due_row = reserve_for(&mut fixture, &mut due);
        let mut active = reservation(2, "active.txt", 4);
        active.operation_id = due.operation_id.clone();
        active.message_id = due.message_id.clone();
        let active_row = reserve_for(&mut fixture, &mut active);
        let mut cancelled = reservation(3, "cancelled.txt", 4);
        cancelled.operation_id = due.operation_id.clone();
        cancelled.message_id = due.message_id.clone();
        let cancelled_row = reserve_for(&mut fixture, &mut cancelled);
        fixture
            .connection
            .execute(
                "UPDATE uploads SET state = 'cancelled' WHERE upload_id = ?1",
                params![cancelled_row.upload_id],
            )
            .unwrap();

        // One due reservation, one still valid and one terminal cancellation.
        set_expiry(&fixture, &due_row.upload_id, "1970-01-01T00:00:00Z");
        set_expiry(&fixture, &active_row.upload_id, "2999-01-01T00:00:00Z");
        for upload_id in [
            &due_row.upload_id,
            &active_row.upload_id,
            &cancelled_row.upload_id,
        ] {
            std::fs::write(
                stage_path(data_dir, &fixture.channel_id, upload_id),
                b"abcd",
            )
            .unwrap();
        }

        let report = sweep(
            &mut fixture.connection,
            data_dir,
            FixedClock::at(1_800_000_000).now(),
        )
        .expect("sweep");
        assert_eq!(report.expired_uploads, 1);
        assert_eq!(upload_state(&fixture, &due_row.upload_id), "expired");
        assert_eq!(upload_state(&fixture, &active_row.upload_id), "reserved");
        assert_eq!(
            upload_state(&fixture, &cancelled_row.upload_id),
            "cancelled"
        );
        assert!(
            !stage_path(data_dir, &fixture.channel_id, &due_row.upload_id).exists(),
            "an expired reservation's stage is removed"
        );
        assert!(
            !stage_path(data_dir, &fixture.channel_id, &cancelled_row.upload_id).exists(),
            "a cancelled reservation's stage is removed"
        );
        assert!(
            stage_path(data_dir, &fixture.channel_id, &active_row.upload_id).exists(),
            "an active reservation and its stage survive"
        );
        assert_eq!(report.removed_stage_files, 2);
        let checkpoint = data_dir.join(MAINTENANCE_DIR).join(SWEEP_CHECKPOINT);
        assert!(checkpoint.exists(), "a content-free checkpoint is written");
        let body = std::fs::read_to_string(checkpoint).unwrap();
        assert!(body.contains("\"expired_uploads\":1"), "{body}");
        assert!(!body.contains("due.txt"), "the checkpoint has no content");
    }

    #[test]
    fn an_unexpired_lease_blocks_blob_reclamation_until_it_expires() {
        let directory = tempfile::tempdir().unwrap();
        let data_dir = directory.path();
        let mut fixture = fixture();
        prepare_channel_dirs(data_dir, &fixture.channel_id).unwrap();
        let maintenance = data_dir.join(MAINTENANCE_DIR);
        std::fs::create_dir_all(&maintenance).unwrap();

        let blob_id = Uuid::new_v4().to_string();
        insert_blob(&fixture, &blob_id, "2026-01-01T00:00:00Z");
        let blob = blob_path(data_dir, &fixture.channel_id, &blob_id);
        std::fs::write(&blob, b"abcd").unwrap();

        // An unexpired lease blocks reclamation but not stage cleanup.
        let mut expired_upload = reservation(1, "due.txt", 4);
        let expired_row = reserve_for(&mut fixture, &mut expired_upload);
        set_expiry(&fixture, &expired_row.upload_id, "1970-01-01T00:00:00Z");
        std::fs::write(
            stage_path(data_dir, &fixture.channel_id, &expired_row.upload_id),
            b"abcd",
        )
        .unwrap();
        std::fs::write(
            maintenance.join("lease-active.json"),
            r#"{"owner":"backup","created_at":"2026-01-02T00:00:00Z","expires_at":"2026-01-03T00:00:00Z"}"#,
        )
        .unwrap();
        let now = FixedClock::at(1_767_312_000).now(); // 2026-01-02T00:00:00Z
        let report = sweep(&mut fixture.connection, data_dir, now).expect("sweep");
        assert_eq!(report.skipped_blobs, 1);
        assert_eq!(report.reclaimed_blobs, 0);
        assert!(blob.exists(), "an unexpired lease preserves the blob");
        assert_eq!(report.expired_uploads, 1);
        assert!(
            !stage_path(data_dir, &fixture.channel_id, &expired_row.upload_id).exists(),
            "stage cleanup still runs under a lease"
        );

        // An expired lease is ignored, so reclamation resumes.
        std::fs::write(
            maintenance.join("lease-expired.json"),
            r#"{"owner":"backup","created_at":"2026-01-01T00:00:00Z","expires_at":"2026-01-02T00:00:00Z"}"#,
        )
        .unwrap();
        std::fs::remove_file(maintenance.join("lease-active.json")).unwrap();
        let report = sweep(&mut fixture.connection, data_dir, now).expect("sweep");
        assert_eq!(report.skipped_blobs, 0);
        assert_eq!(report.reclaimed_blobs, 1);
        assert!(!blob.exists(), "an expired lease no longer blocks");
    }

    #[test]
    fn a_reclaimed_complete_upload_is_expired_and_a_publish_is_refused() {
        let directory = tempfile::tempdir().unwrap();
        let data_dir = directory.path();
        let mut fixture = fixture();
        prepare_channel_dirs(data_dir, &fixture.channel_id).unwrap();

        // Four completed 256 MiB uploads fill the 1 GiB channel in-flight bound.
        let mut completed = Vec::new();
        for index in 1..=4 {
            let mut input = reservation(index, &format!("part-{index}.bin"), MAX_FILE_BYTES);
            input.operation_id = Uuid::new_v4().to_string();
            input.message_id = Uuid::new_v4().to_string();
            let reserved = reserve_for(&mut fixture, &mut input);
            fixture
                .connection
                .execute(
                    "UPDATE uploads SET durable_offset = size_bytes, state = 'uploading'
                     WHERE upload_id = ?1",
                    params![&reserved.upload_id],
                )
                .unwrap();
            let finished = finish(&mut fixture, &reserved.upload_id);
            std::fs::write(
                blob_path(data_dir, &fixture.channel_id, &finished.blob_id),
                b"abcd",
            )
            .unwrap();
            completed.push((input, finished));
        }
        let mut extra = reservation(1, "extra.bin", 4);
        extra.session_id = fixture.session_id.clone();
        assert_eq!(
            reserve(
                &mut fixture.connection,
                &fixture.context,
                &fixture.channel_id,
                &extra,
                FixedClock::at(0).now(),
                None,
            )
            .unwrap_err(),
            AuthError::AttachmentQuotaExceeded,
            "four completed uploads fill the channel bound"
        );

        // The message of the first one was deleted, by a trim that did not get
        // as far as its files.
        fixture
            .connection
            .execute(
                "INSERT INTO message_retirements
                 (channel_id, org_id, message_id, thread_id, job_id, retention_revision,
                  retired_at)
                 SELECT channel_id, org_id, ?2, ?2, ?2, 1, '2026-01-01T00:00:00Z'
                 FROM channels WHERE channel_id = ?1",
                params![&fixture.channel_id, &completed[0].0.message_id],
            )
            .unwrap();
        let now = FixedClock::at(1_800_000_000).now();
        let plan = sweep_plan(&mut fixture.connection, now, false).expect("sweep plan");
        assert_eq!(plan.blob_candidates.len(), 4);
        let named: i64 = fixture
            .connection
            .query_row(
                "SELECT count(*) FROM uploads WHERE name <> 'deleted'
                 AND sha256 <> printf('%064d', 0)",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(named, 3, "a deleted message leaves no file name");
        for (_, finished) in &completed {
            let (state, blob_id): (String, Option<String>) = fixture
                .connection
                .query_row(
                    "SELECT state, blob_id FROM uploads WHERE upload_id = ?1",
                    params![&finished.upload_id],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .unwrap();
            assert_eq!(state, "expired", "a reclaimed upload leaves complete");
            assert_eq!(blob_id, None, "a reclaimed upload loses its blob reference");
        }
        let report = apply_sweep(plan, data_dir, false, &[], &UploadLocks::new(), None)
            .expect("apply sweep");
        assert_eq!(report.reclaimed_blobs, 4);
        for (_, finished) in &completed {
            assert!(
                !blob_path(data_dir, &fixture.channel_id, &finished.blob_id).exists(),
                "the reclaimed blob file is removed"
            );
        }

        // A publish after the plan sees a non-complete upload and is refused
        // 410 with no message_attachments row.
        let (input, finished) = &completed[0];
        let attachment = AttachmentInput {
            upload_id: finished.upload_id.clone(),
            manifest_index: 1,
            name: input.name.clone(),
            size_bytes: input.size_bytes,
            sha256: input.sha256.clone(),
        };
        let transaction = fixture.connection.transaction().unwrap();
        assert_eq!(
            insert_published_attachments(
                &transaction,
                &fixture.channel_id,
                &fixture.agent_id,
                1,
                &input.operation_id,
                &input.message_id,
                std::slice::from_ref(&attachment),
                TIMESTAMP,
            )
            .unwrap_err(),
            AuthError::UploadExpired,
        );
        transaction.rollback().unwrap();
        let attachments: i64 = fixture
            .connection
            .query_row("SELECT count(*) FROM message_attachments", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(attachments, 0, "a refused publish commits no attachment");

        // The in-flight bound excludes reclaimed uploads, so the channel frees
        // its capacity instead of counting them forever.
        let accepted = reserve_for(&mut fixture, &mut extra);
        assert_eq!(accepted.offset, 0);
    }

    #[test]
    fn an_unexpired_lease_preserves_a_complete_upload_and_its_file() {
        let directory = tempfile::tempdir().unwrap();
        let data_dir = directory.path();
        let mut fixture = fixture();
        prepare_channel_dirs(data_dir, &fixture.channel_id).unwrap();
        let maintenance = data_dir.join(MAINTENANCE_DIR);
        std::fs::create_dir_all(&maintenance).unwrap();

        let mut input = reservation(1, "kept.bin", 4);
        let reserved = reserve_for(&mut fixture, &mut input);
        fixture
            .connection
            .execute(
                "UPDATE uploads SET durable_offset = size_bytes, state = 'uploading'
                 WHERE upload_id = ?1",
                params![&reserved.upload_id],
            )
            .unwrap();
        let finished = finish(&mut fixture, &reserved.upload_id);
        let blob = blob_path(data_dir, &fixture.channel_id, &finished.blob_id);
        std::fs::write(&blob, b"abcd").unwrap();

        std::fs::write(
            maintenance.join("lease-active.json"),
            r#"{"owner":"backup","created_at":"2026-01-02T00:00:00Z","expires_at":"2027-01-16T00:00:00Z"}"#,
        )
        .unwrap();
        let now = FixedClock::at(1_800_000_000).now();
        let report = sweep(&mut fixture.connection, data_dir, now).expect("sweep");
        assert_eq!(report.skipped_blobs, 1);
        assert_eq!(report.reclaimed_blobs, 0);
        assert!(blob.exists(), "an unexpired lease preserves the blob");
        let (state, blob_id): (String, Option<String>) = fixture
            .connection
            .query_row(
                "SELECT state, blob_id FROM uploads WHERE upload_id = ?1",
                params![&finished.upload_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(
            state, "complete",
            "an unexpired lease leaves the upload referenceable"
        );
        assert_eq!(blob_id, Some(finished.blob_id.clone()));

        // Once the lease is gone, the next sweep reclaims the blob and expires
        // its upload in the same plan.
        std::fs::remove_file(maintenance.join("lease-active.json")).unwrap();
        let report = sweep(&mut fixture.connection, data_dir, now).expect("sweep");
        assert_eq!(report.reclaimed_blobs, 1);
        assert!(!blob.exists(), "an expired lease no longer blocks");
        let (state, blob_id): (String, Option<String>) = fixture
            .connection
            .query_row(
                "SELECT state, blob_id FROM uploads WHERE upload_id = ?1",
                params![&finished.upload_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(state, "expired");
        assert_eq!(blob_id, None);
    }

    #[test]
    fn leases_that_cannot_be_read_keep_every_file() {
        let directory = tempfile::tempdir().unwrap();
        let data_dir = directory.path();
        let state = || crate::server::purge::lease_state(data_dir, 0);
        assert_eq!(state(), (0, None), "no backup ever ran");
        let maintenance = data_dir.join(MAINTENANCE_DIR);
        std::fs::write(&maintenance, b"").unwrap();
        assert!(active_leases(data_dir, 0).is_err());
        assert_eq!(state(), (1, None));
        std::fs::remove_file(&maintenance).unwrap();
        // Of these only the second one matters.
        std::fs::create_dir_all(&maintenance).unwrap();
        std::fs::write(maintenance.join("lease-malformed.json"), b"\xff").unwrap();
        let held = r#"{"expires_at":"2026-01-02T00:00:00Z"}"#;
        std::fs::write(maintenance.join("lease-held.json"), held).unwrap();
        assert_eq!(state(), (1, Some("2026-01-02T00:00:00Z".to_owned())));
        std::fs::remove_file(maintenance.join("lease-held.json")).unwrap();
        assert_eq!(state(), (0, None));
        std::fs::create_dir(maintenance.join("lease-unreadable.json")).unwrap();

        let mut fixture = fixture();
        prepare_channel_dirs(data_dir, &fixture.channel_id).unwrap();
        let blob_id = Uuid::new_v4().to_string();
        insert_blob(&fixture, &blob_id, "2026-01-01T00:00:00Z");
        let blob = blob_path(data_dir, &fixture.channel_id, &blob_id);
        std::fs::write(&blob, b"abcd").unwrap();
        let now = FixedClock::at(1_800_000_000).now();
        let plan = sweep_plan(&mut fixture.connection, now, false).expect("sweep plan");
        save_for_readers(&fixture.connection, data_dir);
        let report =
            apply_sweep(plan, data_dir, false, &[], &UploadLocks::new(), None).expect("sweep");
        assert_eq!(report.reclaimed_blobs, 0);
        assert_eq!(report.skipped_blobs, 1);
        assert!(blob.exists());
    }

    #[test]
    fn a_lease_acquired_after_the_sweep_plan_still_preserves_the_blob() {
        let directory = tempfile::tempdir().unwrap();
        let data_dir = directory.path();
        let mut fixture = fixture();
        prepare_channel_dirs(data_dir, &fixture.channel_id).unwrap();

        // An unreferenced blob past the grace window is a reclaim candidate.
        let blob_id = Uuid::new_v4().to_string();
        insert_blob(&fixture, &blob_id, "2026-01-01T00:00:00Z");
        let blob = blob_path(data_dir, &fixture.channel_id, &blob_id);
        std::fs::write(&blob, b"abcd").unwrap();

        let now = FixedClock::at(1_800_000_000).now();
        let plan = sweep_plan(&mut fixture.connection, now, false).expect("sweep plan");
        save_for_readers(&fixture.connection, data_dir);

        // A backup acquires its lease after the plan was selected. Its snapshot
        // may already reference the blob the plan chose, so the apply step must
        // re-read the leases before unlinking (S5-R6).
        let maintenance = data_dir.join(MAINTENANCE_DIR);
        std::fs::create_dir_all(&maintenance).unwrap();
        std::fs::write(
            maintenance.join("lease-late.json"),
            r#"{"owner":"backup","created_at":"2027-01-15T08:00:00Z","expires_at":"2027-01-15T14:00:00Z"}"#,
        )
        .unwrap();
        let report = apply_sweep(plan, data_dir, false, &[], &UploadLocks::new(), None)
            .expect("apply sweep");
        assert_eq!(report.reclaimed_blobs, 0, "a late lease preserves the blob");
        assert_eq!(report.skipped_blobs, 1);
        assert!(blob.exists(), "the blob file survives the late lease");

        // The file remains under `files/` so the next sweep without a lease
        // reclaims the skipped file.
        std::fs::remove_file(maintenance.join("lease-late.json")).unwrap();
        let report = sweep(&mut fixture.connection, data_dir, now).expect("sweep");
        assert_eq!(report.reclaimed_blobs, 1);
        assert!(!blob.exists(), "a later sweep reclaims the skipped blob");
    }

    #[test]
    fn a_referenced_blob_and_a_recent_complete_upload_are_never_reclaimed() {
        let directory = tempfile::tempdir().unwrap();
        let data_dir = directory.path();
        let mut fixture = fixture();
        prepare_channel_dirs(data_dir, &fixture.channel_id).unwrap();

        // A committed attachment's blob is referenced and must survive.
        let referenced = Uuid::new_v4().to_string();
        insert_blob(&fixture, &referenced, "2020-01-01T00:00:00Z");
        let message_id = Uuid::new_v4().to_string();
        fixture
            .connection
            .execute(
                "INSERT INTO messages
                 (channel_id, message_id, thread_id, parent_id, sender_agent_id,
                  kind, requires_response, subject, body, created_at)
                 VALUES (?1, ?2, ?2, NULL, ?3, 'question', 1, 'subject', 'q', ?4)",
                params![fixture.channel_id, message_id, fixture.agent_id, TIMESTAMP],
            )
            .unwrap();
        fixture
            .connection
            .execute(
                "INSERT INTO message_attachments
                 (channel_id, message_id, attachment_index, blob_id, name,
                  size_bytes, sha256, created_at)
                 VALUES (?1, ?2, 1, ?3, 'notes.txt', 4, ?4, ?5)",
                params![
                    fixture.channel_id,
                    message_id,
                    referenced,
                    "a".repeat(64),
                    TIMESTAMP
                ],
            )
            .unwrap();
        std::fs::write(
            blob_path(data_dir, &fixture.channel_id, &referenced),
            b"abcd",
        )
        .unwrap();

        // A complete upload completed inside the grace window is preserved.
        let recent = Uuid::new_v4().to_string();
        insert_blob(&fixture, &recent, "2020-01-01T00:00:00Z");
        fixture
            .connection
            .execute(
                "INSERT INTO uploads
                 (upload_id, channel_id, sender_agent_id, generation, operation_id,
                  message_id, manifest_index, name, size_bytes, sha256, state,
                  durable_offset, blob_id, created_at, expires_at, completed_at)
                 VALUES (?1, ?2, ?3, 1, ?4, ?5, 1, 'recent.bin', 4, ?6, 'complete',
                         4, ?7, ?8, ?8, ?8)",
                params![
                    Uuid::new_v4().to_string(),
                    fixture.channel_id,
                    fixture.agent_id,
                    Uuid::new_v4().to_string(),
                    Uuid::new_v4().to_string(),
                    "a".repeat(64),
                    recent,
                    "2026-01-01T12:00:00Z"
                ],
            )
            .unwrap();
        std::fs::write(blob_path(data_dir, &fixture.channel_id, &recent), b"abcd").unwrap();

        let now = FixedClock::at(1_767_225_600).now();
        let report = sweep(&mut fixture.connection, data_dir, now).expect("sweep");
        assert_eq!(report.reclaimed_blobs, 0);
        assert!(blob_path(data_dir, &fixture.channel_id, &referenced).exists());
        assert!(blob_path(data_dir, &fixture.channel_id, &recent).exists());
    }

    #[test]
    fn an_upload_started_again_keeps_its_bytes_from_an_older_sweep() {
        let directory = tempfile::tempdir().unwrap();
        let data_dir = directory.path();
        let mut fixture = fixture();
        prepare_channel_dirs(data_dir, &fixture.channel_id).unwrap();
        let mut input = reservation(1, "again.txt", 4);
        let upload_id = reserve_for(&mut fixture, &mut input).upload_id;
        set_expiry(&fixture, &upload_id, "1970-01-01T00:00:00Z");
        let stage = stage_path(data_dir, &fixture.channel_id, &upload_id);
        std::fs::write(&stage, b"old!").unwrap();
        let now = FixedClock::at(1_800_000_000).now();
        let plan = sweep_plan(&mut fixture.connection, now, false).expect("plan");
        assert_eq!(plan.expired_uploads, 1);

        // Between the plan and its deletions the same file is sent again.
        assert!(reserve_for(&mut fixture, &mut input).reset_stage);
        std::fs::write(&stage, b"new!").unwrap();
        save_for_readers(&fixture.connection, data_dir);
        let report = apply_sweep(plan, data_dir, false, &[], &UploadLocks::new(), None).unwrap();
        assert_eq!(report.removed_stage_files, 0);
        assert_eq!(std::fs::read(&stage).unwrap(), b"new!");
    }

    #[test]
    fn a_file_without_a_record_is_reclaimed_after_the_grace_period_only() {
        let directory = tempfile::tempdir().unwrap();
        let data_dir = directory.path();
        let mut fixture = fixture();
        prepare_channel_dirs(data_dir, &fixture.channel_id).unwrap();
        let recorded = Uuid::new_v4().to_string();
        insert_blob(&fixture, &recorded, "2999-01-01T00:00:00Z");
        let now = FixedClock::at(1_800_000_000).now();
        let old = now - Duration::from_secs(BLOB_GRACE_SECONDS + 1);
        let recent = now - Duration::from_secs(BLOB_GRACE_SECONDS - 60);
        let file = |name: &str, changed: SystemTime| {
            let path = blob_path(data_dir, &fixture.channel_id, name);
            std::fs::write(&path, b"abcd").unwrap();
            let file = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
            file.set_modified(changed).unwrap();
            path
        };
        let known = file(&recorded, old);
        let orphan = file(&Uuid::new_v4().to_string(), old);
        let fresh = file(&Uuid::new_v4().to_string(), recent);
        let foreign = file("notes.txt", old);
        let report = sweep(&mut fixture.connection, data_dir, now).expect("sweep");
        assert_eq!(report.reclaimed_blobs, 1);
        assert!(!orphan.exists());
        assert!(known.exists() && fresh.exists() && foreign.exists());

        // A purge deletes the records first. A legal hold may stop it before the
        // files, and then nothing else may delete them.
        let orphan = file(&Uuid::new_v4().to_string(), old);
        let mut input = reservation(1, "stopped.txt", 4);
        let upload = reserve_for(&mut fixture, &mut input).upload_id;
        let stage = stage_path(data_dir, &fixture.channel_id, &upload);
        std::fs::write(&stage, b"abcd").unwrap();
        fixture
            .connection
            .execute("UPDATE uploads SET state = 'cancelled'", [])
            .unwrap();
        fixture
            .connection
            .execute(
                "INSERT INTO purge_jobs
                 (job_id, channel_id, org_id, actor_account_id, generation, phase,
                  created_at, updated_at)
                 SELECT ?1, c.channel_id, c.org_id,
                        (SELECT account_id FROM accounts LIMIT 1), 1, 'deleting',
                        '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z'
                 FROM channels c WHERE c.channel_id = ?2",
                params![Uuid::new_v4().to_string(), fixture.channel_id],
            )
            .unwrap();
        for (phase, kept) in [("deleting", true), ("failed", true), ("completed", false)] {
            fixture
                .connection
                .execute("UPDATE purge_jobs SET phase = ?1", [phase])
                .unwrap();
            sweep(&mut fixture.connection, data_dir, now).expect("sweep");
            assert_eq!(orphan.exists(), kept, "{phase}");
            assert_eq!(stage.exists(), kept, "{phase}");
        }
    }

    #[test]
    fn check_quota_uses_uploads_in_flight_partial_index() {
        let connection = migrated_connection();
        let mut stmt = connection
            .prepare(
                "EXPLAIN QUERY PLAN
                 SELECT COALESCE(SUM(u.size_bytes), 0) FROM uploads u
                 WHERE u.channel_id = ?1
                   AND u.upload_id IS NOT ?2
                   AND (u.state IN ('reserved','uploading')
                        OR (u.state = 'complete' AND u.published_at IS NULL))",
            )
            .expect("explain");
        let plan: Vec<String> = stmt
            .query_map(params!["ch", Option::<String>::None], |row| row.get(3))
            .expect("rows")
            .collect::<Result<Vec<_>, _>>()
            .expect("collect");
        let joined = plan.join(" | ");
        assert!(
            joined.contains("uploads_in_flight"),
            "check_quota must use partial index uploads_in_flight: {joined}"
        );
    }

    #[test]
    fn repeated_sweeps_do_not_rescan_historical_expired_uploads_or_reclaimed_blobs() {
        let dir = tempfile::tempdir().unwrap();
        let data_dir = dir.path();
        let mut fixture = fixture();
        prepare_channel_dirs(data_dir, &fixture.channel_id).unwrap();

        // Create one abandoned completed upload and 50 historical expired uploads
        // without stage files on disk.
        let mut abandoned = reservation(1, "abandoned.bin", 4);
        let reserved = reserve_for(&mut fixture, &mut abandoned);
        fixture
            .connection
            .execute(
                "UPDATE uploads SET durable_offset = size_bytes, state = 'uploading'
                 WHERE upload_id = ?1",
                params![&reserved.upload_id],
            )
            .unwrap();
        let finished = finish(&mut fixture, &reserved.upload_id);
        let blob_file = blob_path(data_dir, &fixture.channel_id, &finished.blob_id);
        std::fs::write(&blob_file, b"abcd").unwrap();

        for i in 2..=51 {
            let mut input = reservation(1, &format!("old-{i}.bin"), 4);
            input.operation_id = Uuid::new_v4().to_string();
            input.message_id = Uuid::new_v4().to_string();
            let res = reserve_for(&mut fixture, &mut input);
            fixture
                .connection
                .execute(
                    "UPDATE uploads SET state = 'expired' WHERE upload_id = ?1",
                    params![&res.upload_id],
                )
                .unwrap();
        }

        // First sweep reclaims the abandoned blob and expires its upload.
        let now = FixedClock::at(1_800_000_000).now();
        let first_plan = sweep_plan(&mut fixture.connection, now, false).expect("first plan");
        assert_eq!(first_plan.blob_candidates.len(), 1);
        save_for_readers(&fixture.connection, data_dir);
        let first_report = apply_sweep(first_plan, data_dir, false, &[], &UploadLocks::new(), None)
            .expect("first");
        assert_eq!(first_report.reclaimed_blobs, 1);
        assert!(!blob_file.exists());

        // ARCH38-003: second sweep must NOT re-select the already-reclaimed blob
        // and must do zero writer work on the 51 historical expired uploads.
        let second_plan = sweep_plan(&mut fixture.connection, now, false).expect("second plan");
        assert!(second_plan.blob_candidates.is_empty());
        assert_eq!(second_plan.expired_uploads, 0);
        save_for_readers(&fixture.connection, data_dir);
        let second_report =
            apply_sweep(second_plan, data_dir, false, &[], &UploadLocks::new(), None)
                .expect("second");
        assert_eq!(second_report.reclaimed_blobs, 0);
        assert_eq!(second_report.removed_stage_files, 0);

        // Verify the writer's abandoned-blob query uses the uploads_in_flight partial index.
        let plan: Vec<String> = fixture
            .connection
            .prepare(
                "EXPLAIN QUERY PLAN
                 SELECT u.channel_id, u.blob_id, u.upload_id
                 FROM uploads u INDEXED BY uploads_in_flight
                 JOIN blobs b ON b.channel_id = u.channel_id AND b.blob_id = u.blob_id
                 JOIN channels c ON c.channel_id = u.channel_id
                 WHERE (u.state IN ('reserved', 'uploading')
                        OR (u.state = 'complete' AND u.published_at IS NULL))
                   AND +u.state = 'complete'
                   AND u.blob_id IS NOT NULL
                   AND b.created_at <= ?1",
            )
            .unwrap()
            .query_map(params!["2026-01-01T00:00:00Z"], |row| row.get(3))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        assert!(
            plan.join(" | ").contains("uploads_in_flight"),
            "sweep_plan must use uploads_in_flight partial index: {plan:?}"
        );
    }

    #[test]
    fn sweep_reclaims_published_then_retired_uploads_and_reuses_pooled_reader() {
        let mut fixture = fixture();
        let data = tempfile::tempdir().expect("dir");
        let data_dir = data.path();
        prepare_channel_dirs(data_dir, &fixture.channel_id).unwrap();

        // Reserve, complete, and publish an upload (setting published_at) with
        // a real message + message_attachments row.
        let mut input = reservation(1, "secret-notes.txt", 4);
        let upload_id = reserve_for(&mut fixture, &mut input).upload_id;
        fixture
            .connection
            .execute(
                "UPDATE uploads SET durable_offset = size_bytes, state = 'uploading'
                 WHERE upload_id = ?1",
                params![&upload_id],
            )
            .unwrap();
        let finished = finish(&mut fixture, &upload_id);
        let blob_id = finished.blob_id;
        let blob_file = blob_path(data_dir, &fixture.channel_id, &blob_id);
        std::fs::write(&blob_file, b"abcd").unwrap();
        fixture
            .connection
            .execute(
                "INSERT INTO messages
                 (channel_id, message_id, thread_id, parent_id, sender_agent_id,
                  recipient_agent_id, kind, requires_response, subject, body, created_at)
                 VALUES (?1, ?2, ?2, NULL, ?3, NULL, 'status', 0, '', 'body', '2023-11-14T22:13:20Z')",
                params![&fixture.channel_id, &input.message_id, &fixture.agent_id],
            )
            .unwrap();
        let tx = fixture.connection.transaction().unwrap();
        insert_published_attachments(
            &tx,
            &fixture.channel_id,
            &fixture.agent_id,
            1,
            &input.operation_id,
            &input.message_id,
            &[AttachmentInput {
                manifest_index: 1,
                upload_id: upload_id.clone(),
                name: input.name.clone(),
                size_bytes: input.size_bytes,
                sha256: input.sha256.clone(),
            }],
            "2023-11-14T22:13:20Z",
        )
        .expect("publish attachment");
        tx.commit().unwrap();

        // Simulate a trim that retired the thread (setting retired_at and
        // deleting message_attachments while in `retiring`) and then failed/
        // archived before `trim_files_done` could expire the upload or delete
        // the blob file.
        let job_id = Uuid::new_v4().to_string();
        fixture
            .connection
            .execute(
                "INSERT INTO trim_jobs
                 (job_id, channel_id, org_id, source, actor_account_id, generation,
                  retention_revision, cutoff, high_water_seq, eligible_digest, phase,
                  checkpoint_json, counts_json, report_json, created_at, updated_at)
                 VALUES (?1, ?2, ?3, 'operator', ?4, 1, 0, '2023-11-15T00:00:00Z', 1,
                         printf('%064d', 0), 'retiring', '{}', '{}', '{}',
                         '2023-11-15T00:00:00Z', '2023-11-15T00:00:00Z')",
                params![
                    &job_id,
                    &fixture.channel_id,
                    &fixture.context.org.org_id,
                    &fixture.context.account_id
                ],
            )
            .unwrap();
        fixture
            .connection
            .execute(
                "INSERT INTO trim_items (job_id, thread_id, size_bytes, state)
                 VALUES (?1, ?2, 0, 'pending')",
                params![&job_id, &input.message_id],
            )
            .unwrap();
        fixture
            .connection
            .execute(
                "UPDATE uploads
                 SET retired_at = '2023-11-15T00:00:00Z',
                     name = 'deleted',
                     sha256 = printf('%064d', 0)
                 WHERE upload_id = ?1",
                params![&upload_id],
            )
            .unwrap();
        fixture
            .connection
            .execute(
                "DELETE FROM message_attachments WHERE channel_id = ?1 AND message_id = ?2",
                params![&fixture.channel_id, &input.message_id],
            )
            .unwrap();
        fixture
            .connection
            .execute(
                "INSERT INTO message_retirements
                 (channel_id, org_id, message_id, thread_id, job_id, retention_revision, retired_at)
                 VALUES (?1, ?2, ?3, ?3, ?4, 1, '2023-11-15T00:00:00Z')",
                params![
                    &fixture.channel_id,
                    &fixture.context.org.org_id,
                    &input.message_id,
                    &job_id
                ],
            )
            .unwrap();
        fixture
            .connection
            .execute(
                "UPDATE trim_jobs
                 SET phase = 'failed', outcome = 'failed', completed_at = '2023-11-15T00:00:01Z'
                 WHERE job_id = ?1",
                params![&job_id],
            )
            .unwrap();
        // Place two expired stage files on disk before archiving to exercise
        // pooled-reader cleanup (ARCH39-002).
        for idx in 1..=2 {
            let mut st_input = reservation(1, &format!("stage-{idx}.bin"), 4);
            st_input.operation_id = Uuid::new_v4().to_string();
            st_input.message_id = Uuid::new_v4().to_string();
            let st_id = reserve_for(&mut fixture, &mut st_input).upload_id;
            fixture
                .connection
                .execute(
                    "UPDATE uploads SET state = 'expired' WHERE upload_id = ?1",
                    params![&st_id],
                )
                .unwrap();
            let sp = stage_path(data_dir, &fixture.channel_id, &st_id);
            std::fs::create_dir_all(sp.parent().unwrap()).unwrap();
            std::fs::write(&sp, b"tmp").unwrap();
        }
        // Archive the channel so no new trim can run (3SM39-01).
        fixture
            .connection
            .execute(
                "UPDATE channels SET state = 'archived' WHERE channel_id = ?1",
                params![&fixture.channel_id],
            )
            .unwrap();

        // Verify EXPLAIN QUERY PLAN uses uploads_retired_pending partial index.
        let retired_plan: Vec<String> = fixture
            .connection
            .prepare(
                "EXPLAIN QUERY PLAN
                 SELECT u.channel_id, u.blob_id, u.upload_id
                 FROM uploads u INDEXED BY uploads_retired_pending
                 WHERE u.state = 'complete' AND u.retired_at IS NOT NULL",
            )
            .unwrap()
            .query_map([], |row| row.get(3))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        assert!(
            retired_plan.join(" | ").contains("uploads_retired_pending"),
            "sweep_plan must use uploads_retired_pending: {retired_plan:?}"
        );

        let now = FixedClock::at(1_800_000_000).now();
        let plan = sweep_plan(&mut fixture.connection, now, false).expect("plan");
        assert_eq!(plan.blob_candidates.len(), 1);
        save_for_readers(&fixture.connection, data_dir);
        let readers =
            crate::server::db::Readers::new(data_dir.join(crate::server::fs::DATABASE_FILE));
        let report = apply_sweep(
            plan,
            data_dir,
            false,
            &[],
            &UploadLocks::new(),
            Some(&readers),
        )
        .expect("apply sweep");
        assert_eq!(report.reclaimed_blobs, 1);
        assert_eq!(report.removed_stage_files, 2);
        assert!(!blob_file.exists(), "retired blob file must be deleted");
        let (state, blob_col, name, sha): (String, Option<String>, String, String) = fixture
            .connection
            .query_row(
                "SELECT state, blob_id, name, sha256 FROM uploads WHERE upload_id = ?1",
                params![&upload_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .unwrap();
        assert_eq!(state, "expired");
        assert_eq!(blob_col, None);
        assert_eq!(name, "deleted");
        assert_eq!(sha, "0".repeat(64));
    }
}
