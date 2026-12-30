//! Optional channel coordinator, role revision, session-bound execution lease
//! and per-recipient notice receipts (F-034).
//!
//! One row per channel in `channel_coordinators` holds the nullable holder and
//! a revision that advances by exactly one on every committed role change and
//! is independent of `channels.generation`. `coordinator_leases` is the single
//! live execution lease; its expiry is `agent_sessions.last_seen + 300 s`
//! (S6-R3) and the heartbeat extends it in the same transaction. A lease already
//! past its expiry is ended rather than revived, and `channel_coordinators`
//! keeps the durable last fencing number so a lease number is never reused even
//! after old lease rows are removed. Every committed role change appends one
//! `coordinator_changed` event and one notice receipt per active member in the
//! same `BEGIN IMMEDIATE` transaction, so no member can see a change without a
//! durable receipt. Delivery and acknowledgement are recorded separately and
//! never grant authority.
//!
//! The vacant-role policy is per channel (S6-R6): `self_request = 1` delegates
//! the role to the channel's members, `self_request = 0` refuses a request with
//! 403 `grant_required` before any write and only an admin grant fills it. A
//! policy change is audited in `mutation_receipts` and never touches the
//! revision. Coordination grants no administrative access.

use crate::server::context::AuthContext;
use crate::server::error::AuthError;
use crate::server::events::{
    AppendedEvent, AttributionSnapshot, append_in_transaction, rfc3339_utc,
};
use crate::server::is_uuid;
use crate::server::membership::{
    self, ChannelRole, ChannelState, append_error, caller_channel_agent, require_active_member,
    resolve_channel,
};
use crate::server::sessions::{self, SessionStatus};
use crate::server::stream::StreamHub;
use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use uuid::Uuid;

/// The active agents account `?2` runs in channel `?1`.
const OWN_AGENTS: &str = "SELECT agent_id FROM channel_agents
     WHERE channel_id = ?1 AND account_id = ?2 AND state = 'active'";

/// The role lease lifetime from the session heartbeat (S6-R3).
pub const ROLE_LEASE_SECONDS: u64 = 300;

/// One committed role change. Its payload carries IDs, integers and state
/// words only.
pub const EVENT_COORDINATOR_CHANGED: &str = crate::server::events::COORDINATOR_CHANGED;

pub const NOTICE_CHANGE: &str = "change";
pub const NOTICE_STAND_DOWN: &str = "stand_down";
pub const NOTICE_ACTIVATION: &str = "activation";

/// Receipt kinds for `GET /v1/operations/{operation_id}`.
pub const KIND_REQUEST: &str = "coordinator_request";
pub const KIND_RELEASE: &str = "coordinator_release";
pub const KIND_GRANT: &str = "coordinator_grant";
pub const KIND_POLICY: &str = "policy";
pub const KIND_LEASE: &str = "coordinator_lease";
pub const KIND_ACKNOWLEDGE: &str = "coordinator_acknowledge";

/// The shared serialized budget for the bounded read route. The client caps a
/// JSON response at 64 KiB; the view stays well inside that with its envelope.
pub const MAX_VIEW_BYTES: usize = 60 * 1024;

/// More than one receipt takes in it.
const MAX_RECEIPT_BYTES: usize = 320;

/// Conservative lower bounds on serialized JSON sizes used to cap SQL `LIMIT`
/// clauses in `coordination_view_with` (ARCH54-001). Actual entries are larger,
/// so `bounded_push` always remains the authoritative byte cap while SQLite
/// never sorts unbounded channel history.
const MIN_RECEIPT_BYTES: usize = 100;
const MIN_ASSIGNMENT_BYTES: usize = 80;

const HAS_UNACKNOWLEDGED_RECEIPT_SQL: &str = "SELECT EXISTS(SELECT 1 FROM notice_receipts
 WHERE channel_id = ?1 AND recipient_agent_id = ?2 AND acknowledged_at IS NULL)";

const PINNED_RECEIPT_SQL: &str = "SELECT event_id, revision, notice, delivered_at,
        acknowledged_at, recipient_agent_id, created_at
 FROM notice_receipts
 WHERE channel_id = ?1 AND event_id = ?2 AND recipient_agent_id = ?3";

const UNACKNOWLEDGED_RECEIPTS_SQL: &str = "SELECT event_id, revision, notice, delivered_at,
        acknowledged_at, recipient_agent_id, created_at
 FROM notice_receipts
 WHERE channel_id = ?1 AND recipient_agent_id = ?2 AND acknowledged_at IS NULL
 ORDER BY created_at DESC, event_id
 LIMIT ?3";

const ACKNOWLEDGED_RECEIPTS_SQL: &str = "SELECT event_id, revision, notice, delivered_at,
        acknowledged_at, recipient_agent_id, created_at
 FROM notice_receipts
 WHERE channel_id = ?1 AND recipient_agent_id = ?2 AND acknowledged_at IS NOT NULL
 ORDER BY created_at DESC, event_id
 LIMIT ?3";

const OWNED_ASSIGNMENTS_SQL: &str = "SELECT work_id, holder_agent_id, revision,
        reconcile_required, updated_at
 FROM work_assignments
 WHERE channel_id = ?1 AND holder_agent_id = ?2
 ORDER BY updated_at DESC, work_id
 LIMIT ?3";

const UNASSIGNED_ASSIGNMENTS_SQL: &str = "SELECT work_id, holder_agent_id, revision,
        reconcile_required, updated_at
 FROM work_assignments
 WHERE channel_id = ?1 AND holder_agent_id IS NULL
 ORDER BY updated_at DESC, work_id
 LIMIT ?2";

const HELD_ASSIGNMENTS_SQL: &str = "SELECT work_id, holder_agent_id, revision,
        reconcile_required, updated_at
 FROM work_assignments
 WHERE channel_id = ?1 AND holder_agent_id IS NOT NULL
 ORDER BY updated_at DESC, work_id
 LIMIT ?2";

/// How many unsettled effects one view shows, so they leave room for the rest.
const MAX_VIEW_EFFECTS: usize = 100;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RequestInput {
    pub channel_id: String,
    pub operation_id: String,
    pub session_id: String,
    pub revision: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LeaseView {
    pub lease_id: String,
    pub fencing: i64,
    pub expires_at: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RequestOutcome {
    pub revision: i64,
    pub holder_agent_id: String,
    pub lease: LeaseView,
    pub event_id: String,
    #[serde(default)]
    pub replayed: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReleaseInput {
    pub channel_id: String,
    pub operation_id: String,
    pub session_id: String,
    pub holder_agent_id: String,
    pub revision: i64,
    pub lease_id: String,
    pub fencing: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReleaseOutcome {
    pub revision: i64,
    pub holder_agent_id: Option<String>,
    pub event_id: String,
    #[serde(default)]
    pub replayed: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GrantInput {
    pub channel_id: String,
    pub operation_id: String,
    pub session_id: String,
    pub target_agent_id: String,
    pub revision: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GrantOutcome {
    pub revision: i64,
    pub holder_agent_id: String,
    pub event_id: String,
    #[serde(default)]
    pub replayed: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PolicyInput {
    pub channel_id: String,
    pub operation_id: String,
    pub self_request: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PolicyOutcome {
    pub self_request: i64,
    #[serde(default)]
    pub replayed: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LeaseInput {
    pub channel_id: String,
    pub operation_id: String,
    pub session_id: String,
    pub holder_agent_id: String,
    pub revision: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LeaseOutcome {
    pub lease_id: String,
    pub fencing: i64,
    pub expires_at: String,
    #[serde(default)]
    pub replayed: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AcknowledgeInput {
    pub channel_id: String,
    pub operation_id: String,
    pub event_id: String,
    pub revision: i64,
    pub session_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AcknowledgeOutcome {
    pub event_id: String,
    pub revision: i64,
    pub acknowledged_at: String,
    #[serde(default)]
    pub replayed: bool,
}

struct CoordinatorRow {
    holder_agent_id: Option<String>,
    revision: i64,
    self_request: i64,
}

pub(crate) struct SessionRow {
    pub(crate) agent_id: String,
    pub(crate) device_id: String,
    pub(crate) last_seen: String,
}

struct LeaseRow {
    lease_id: String,
    session_id: String,
    device_id: String,
    fencing: i64,
    expires_at: String,
}

fn valid_self_request(value: i64) -> bool {
    matches!(value, 0 | 1)
}

pub fn validate_request_input(input: &RequestInput) -> Result<(), AuthError> {
    if !is_uuid(&input.channel_id)
        || !is_uuid(&input.operation_id)
        || !is_uuid(&input.session_id)
        || input.revision < 0
    {
        return Err(AuthError::InvalidPayload);
    }
    Ok(())
}

pub fn validate_release_input(input: &ReleaseInput) -> Result<(), AuthError> {
    if !is_uuid(&input.channel_id)
        || !is_uuid(&input.operation_id)
        || !is_uuid(&input.session_id)
        || !is_uuid(&input.holder_agent_id)
        || !is_uuid(&input.lease_id)
        || input.revision < 0
        || input.fencing < 1
    {
        return Err(AuthError::InvalidPayload);
    }
    Ok(())
}

pub fn validate_grant_input(input: &GrantInput) -> Result<(), AuthError> {
    if !is_uuid(&input.channel_id)
        || !is_uuid(&input.operation_id)
        || !is_uuid(&input.session_id)
        || !is_uuid(&input.target_agent_id)
        || input.revision < 0
    {
        return Err(AuthError::InvalidPayload);
    }
    Ok(())
}

pub fn validate_policy_input(input: &PolicyInput) -> Result<(), AuthError> {
    if !is_uuid(&input.channel_id)
        || !is_uuid(&input.operation_id)
        || !valid_self_request(input.self_request)
    {
        return Err(AuthError::InvalidPayload);
    }
    Ok(())
}

pub fn validate_lease_input(input: &LeaseInput) -> Result<(), AuthError> {
    if !is_uuid(&input.channel_id)
        || !is_uuid(&input.operation_id)
        || !is_uuid(&input.session_id)
        || !is_uuid(&input.holder_agent_id)
        || input.revision < 0
    {
        return Err(AuthError::InvalidPayload);
    }
    Ok(())
}

pub fn validate_acknowledge_input(input: &AcknowledgeInput) -> Result<(), AuthError> {
    if !is_uuid(&input.channel_id)
        || !is_uuid(&input.operation_id)
        || !is_uuid(&input.event_id)
        || !is_uuid(&input.session_id)
        || input.revision < 0
    {
        return Err(AuthError::InvalidPayload);
    }
    Ok(())
}

/// SHA-256 over NUL-separated submitted fields. It never covers the operation
/// ID (that is the receipt key) and never covers caller identity.
pub(crate) fn digest(parts: &[&str]) -> String {
    let mut hasher = Sha256::new();
    for (index, part) in parts.iter().enumerate() {
        if index > 0 {
            hasher.update([0]);
        }
        hasher.update(part.as_bytes());
    }
    let digest: [u8; 32] = hasher.finalize().into();
    crate::server::invitations::hash_hex(&digest)
}

fn request_digest(input: &RequestInput) -> String {
    digest(&[
        &input.channel_id,
        &input.session_id,
        &input.revision.to_string(),
    ])
}

fn release_digest(input: &ReleaseInput) -> String {
    digest(&[
        &input.channel_id,
        &input.session_id,
        &input.holder_agent_id,
        &input.revision.to_string(),
        &input.lease_id,
        &input.fencing.to_string(),
    ])
}

fn grant_digest(input: &GrantInput) -> String {
    digest(&[
        &input.channel_id,
        &input.session_id,
        &input.target_agent_id,
        &input.revision.to_string(),
    ])
}

fn policy_digest(input: &PolicyInput) -> String {
    digest(&[&input.channel_id, &input.self_request.to_string()])
}

fn lease_digest(input: &LeaseInput) -> String {
    digest(&[
        &input.channel_id,
        &input.session_id,
        &input.holder_agent_id,
        &input.revision.to_string(),
    ])
}

fn acknowledge_digest(input: &AcknowledgeInput) -> String {
    digest(&[
        &input.channel_id,
        &input.event_id,
        &input.revision.to_string(),
        &input.session_id,
    ])
}

/// The account-keyed receipt lookup. A stored receipt with a different digest,
/// or of another action that takes the same values, is `operation_conflict` and
/// writes nothing.
pub(crate) fn stored_receipt(
    transaction: &Transaction<'_>,
    channel_id: &str,
    account_id: &str,
    operation_id: &str,
    expected_digest: &str,
    kinds: &[&str],
) -> Result<Option<String>, AuthError> {
    let row: Option<(String, String, String)> = transaction
        .query_row(
            "SELECT digest, kind, result_json FROM mutation_receipts
             WHERE channel_id = ?1 AND actor_account_id = ?2 AND operation_id = ?3",
            params![channel_id, account_id, operation_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()
        .map_err(|_| AuthError::Internal)?;
    match row {
        Some((stored, kind, result))
            if stored == expected_digest && kinds.contains(&kind.as_str()) =>
        {
            Ok(Some(result))
        }
        Some(_) => Err(AuthError::OperationConflict),
        None => Ok(None),
    }
}

#[allow(clippy::too_many_arguments)] // The receipt columns are explicit.
pub(crate) fn write_receipt(
    transaction: &Transaction<'_>,
    channel_id: &str,
    account_id: &str,
    actor_agent_id: Option<&str>,
    operation_id: &str,
    digest: &str,
    kind: &str,
    result: &Value,
    now_text: &str,
) -> Result<(), AuthError> {
    let result_json = result.to_string();
    if result_json.len() > 4096 {
        return Err(AuthError::Internal);
    }
    transaction
        .execute(
            "INSERT INTO mutation_receipts
             (channel_id, actor_account_id, operation_id, actor_agent_id, digest,
              kind, result_json, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                channel_id,
                account_id,
                operation_id,
                actor_agent_id,
                digest,
                kind,
                result_json,
                now_text
            ],
        )
        .map_err(|_| AuthError::Internal)?;
    Ok(())
}

/// Write a courtesy receipt into another party's account namespace without
/// overwriting or colliding with an earlier receipt that party already holds
/// under the same `operation_id` (3SM48-001).
#[allow(clippy::too_many_arguments)] // The receipt columns are explicit.
pub(crate) fn write_receipt_if_absent(
    transaction: &Transaction<'_>,
    channel_id: &str,
    account_id: &str,
    actor_agent_id: Option<&str>,
    operation_id: &str,
    digest: &str,
    kind: &str,
    result: &Value,
    now_text: &str,
) -> Result<(), AuthError> {
    let result_json = result.to_string();
    if result_json.len() > 4096 {
        return Err(AuthError::Internal);
    }
    transaction
        .execute(
            "INSERT INTO mutation_receipts
             (channel_id, actor_account_id, operation_id, actor_agent_id, digest,
              kind, result_json, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
             ON CONFLICT(channel_id, actor_account_id, operation_id) DO NOTHING",
            params![
                channel_id,
                account_id,
                operation_id,
                actor_agent_id,
                digest,
                kind,
                result_json,
                now_text
            ],
        )
        .map_err(|_| AuthError::Internal)?;
    Ok(())
}

fn parse_result<T: serde::de::DeserializeOwned>(json_text: &str) -> Result<T, AuthError> {
    serde_json::from_str(json_text).map_err(|_| AuthError::Internal)
}

fn load_coordinator(
    transaction: &Transaction<'_>,
    channel_id: &str,
) -> Result<CoordinatorRow, AuthError> {
    transaction
        .query_row(
            "SELECT holder_agent_id, revision, self_request
             FROM channel_coordinators WHERE channel_id = ?1",
            params![channel_id],
            |row| {
                Ok(CoordinatorRow {
                    holder_agent_id: row.get(0)?,
                    revision: row.get(1)?,
                    self_request: row.get(2)?,
                })
            },
        )
        .optional()
        .map_err(|_| AuthError::Internal)?
        .ok_or(AuthError::Internal)
}

/// Validate one open session and return its agent, device and last heartbeat.
/// The session must belong to this caller's account, device and channel; the
/// agent must still be active with an active channel membership.
pub(crate) fn open_session(
    transaction: &Transaction<'_>,
    context: &AuthContext,
    channel_id: &str,
    session_id: &str,
    now: SystemTime,
) -> Result<SessionRow, AuthError> {
    let row: Option<(String, String, String, String, String)> = transaction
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
    let Some((agent_id, account_id, device_id, org_id, last_seen)) = row else {
        return Err(AuthError::NotFound);
    };
    if account_id != context.account_id
        || device_id != context.device_id
        || org_id != context.org.org_id
    {
        return Err(AuthError::NotFound);
    }
    sessions::require_heard(now, &last_seen)?;
    let agent_active: bool = transaction
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM channel_agents
             WHERE agent_id = ?1 AND channel_id = ?2 AND account_id = ?3 AND state = 'active')",
            params![agent_id, channel_id, context.account_id],
            |row| row.get(0),
        )
        .map_err(|_| AuthError::Internal)?;
    if !agent_active {
        return Err(AuthError::NotFound);
    }
    let membership_active: bool = transaction
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM channel_memberships
             WHERE channel_id = ?1 AND agent_id = ?2 AND account_id = ?3 AND state = 'active')",
            params![channel_id, agent_id, context.account_id],
            |row| row.get(0),
        )
        .map_err(|_| AuthError::Internal)?;
    if !membership_active {
        return Err(AuthError::NotFound);
    }
    Ok(SessionRow {
        agent_id,
        device_id,
        last_seen,
    })
}

/// Validate one open session for the departure and role-lease routes (F-037).
/// A session that exists but is ended, revoked or backed by a revoked device is
/// `session_closed`, not the uniform 404, so a detached client learns that it
/// must enrol again. A revoked or retired agent or membership is also
/// `session_closed`; a missing session or membership row stays `not_found`.
#[allow(clippy::type_complexity)]
pub(crate) fn open_session_strict(
    transaction: &Transaction<'_>,
    context: &AuthContext,
    channel_id: &str,
    session_id: &str,
    now: SystemTime,
) -> Result<SessionRow, AuthError> {
    let row: Option<(
        String,
        String,
        String,
        String,
        String,
        Option<String>,
        Option<String>,
    )> = transaction
        .query_row(
            "SELECT agent_id, account_id, device_id, org_id, last_seen, ended_at, revoked_at
                 FROM agent_sessions
                 WHERE session_id = ?1 AND channel_id = ?2
                 ORDER BY started_at DESC, session_id LIMIT 1",
            params![session_id, channel_id],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                    row.get(6)?,
                ))
            },
        )
        .optional()
        .map_err(|_| AuthError::Internal)?;
    let Some((agent_id, account_id, device_id, org_id, last_seen, ended_at, revoked_at)) = row
    else {
        return Err(AuthError::NotFound);
    };
    if account_id != context.account_id
        || device_id != context.device_id
        || org_id != context.org.org_id
    {
        return Err(AuthError::NotFound);
    }
    if ended_at.is_some() || revoked_at.is_some() {
        return Err(AuthError::SessionClosed);
    }
    sessions::require_heard(now, &last_seen)?;
    let device_revoked: bool = transaction
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM devices WHERE device_id = ?1 AND revoked_at IS NOT NULL)",
            params![device_id],
            |row| row.get(0),
        )
        .map_err(|_| AuthError::Internal)?;
    if device_revoked {
        return Err(AuthError::SessionClosed);
    }
    let agent: Option<(String, String)> = transaction
        .query_row(
            "SELECT state, account_id FROM channel_agents
             WHERE agent_id = ?1 AND channel_id = ?2",
            params![agent_id, channel_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .map_err(|_| AuthError::Internal)?;
    let Some((agent_state, agent_account)) = agent else {
        return Err(AuthError::NotFound);
    };
    if agent_account != context.account_id || agent_state != "active" {
        return Err(AuthError::SessionClosed);
    }
    let membership_state: Option<String> = transaction
        .query_row(
            "SELECT state FROM channel_memberships
             WHERE channel_id = ?1 AND agent_id = ?2 AND account_id = ?3",
            params![channel_id, agent_id, context.account_id],
            |row| row.get(0),
        )
        .optional()
        .map_err(|_| AuthError::Internal)?;
    match membership_state.as_deref() {
        Some("active") => {}
        Some(_) => return Err(AuthError::SessionClosed),
        None => return Err(AuthError::NotFound),
    }
    Ok(SessionRow {
        agent_id,
        device_id,
        last_seen,
    })
}

pub(crate) fn caller_is_admin(
    transaction: &Transaction<'_>,
    context: &AuthContext,
    channel_id: &str,
) -> Result<bool, AuthError> {
    if crate::server::membership::is_org_admin(transaction, context)? {
        return Ok(true);
    }
    let role: Option<String> = transaction
        .query_row(
            "SELECT role FROM channel_memberships
             WHERE channel_id = ?1 AND account_id = ?2 AND state = 'active'
             ORDER BY role = 'admin' DESC, joined_at, agent_id LIMIT 1",
            params![channel_id, context.account_id],
            |row| row.get(0),
        )
        .optional()
        .map_err(|_| AuthError::Internal)?;
    Ok(matches!(role.as_deref(), Some("admin")))
}

/// The role lease expiry for one session: `last_seen + 300 s` (S6-R3).
fn lease_expiry(last_seen: &str) -> Result<String, AuthError> {
    let seconds = sessions::parse_rfc3339_seconds(last_seen).ok_or(AuthError::Internal)?;
    Ok(rfc3339_utc(
        UNIX_EPOCH + Duration::from_secs((seconds + ROLE_LEASE_SECONDS as i64) as u64),
    ))
}

/// A session that has been silent for longer than a role lease lasts could only
/// get one that already ran out. Its computer starts a new session first.
fn require_recent(session: &SessionRow, now_text: &str) -> Result<(), AuthError> {
    if lease_expiry(&session.last_seen)?.as_str() <= now_text {
        return Err(AuthError::SessionClosed);
    }
    Ok(())
}

/// The next fencing number for a role lease. It increments the durable counter
/// on `channel_coordinators` in the caller's transaction, so the number never
/// depends on how many `coordinator_leases` rows still exist: S08 retention or
/// any later cleanup may remove old rows without ever reusing a fencing number.
fn next_fencing(transaction: &Transaction<'_>, channel_id: &str) -> Result<i64, AuthError> {
    let updated = transaction
        .execute(
            "UPDATE channel_coordinators SET lease_fencing = lease_fencing + 1
             WHERE channel_id = ?1",
            params![channel_id],
        )
        .map_err(|_| AuthError::Internal)?;
    if updated != 1 {
        return Err(AuthError::Internal);
    }
    transaction
        .query_row(
            "SELECT lease_fencing FROM channel_coordinators WHERE channel_id = ?1",
            params![channel_id],
            |row| row.get(0),
        )
        .map_err(|_| AuthError::Internal)
}

fn end_lease(
    transaction: &Transaction<'_>,
    channel_id: &str,
    lease_id: &str,
    state: &str,
) -> Result<(), AuthError> {
    transaction
        .execute(
            "UPDATE coordinator_leases SET state = ?1
             WHERE channel_id = ?2 AND lease_id = ?3 AND state = 'active'",
            params![state, channel_id, lease_id],
        )
        .map_err(|_| AuthError::Internal)?;
    Ok(())
}

/// End every active lease of one channel. A role change supersedes any lingering
/// lease, so two devices can never both hold an active role lease.
fn end_all_active(
    transaction: &Transaction<'_>,
    channel_id: &str,
    state: &str,
) -> Result<(), AuthError> {
    transaction
        .execute(
            "UPDATE coordinator_leases SET state = ?1
             WHERE channel_id = ?2 AND state = 'active'",
            params![state, channel_id],
        )
        .map_err(|_| AuthError::Internal)?;
    Ok(())
}

/// F-040: archive and restore end every active role lease without touching the
/// holder or revision.
pub(crate) fn end_all_active_for_archive(
    transaction: &Transaction<'_>,
    channel_id: &str,
) -> Result<(), AuthError> {
    end_all_active(transaction, channel_id, "ended")
}

/// F-040: restore clears the coordinator holder to vacant with revision + 1,
/// creates no lease and appends the F-034 change event and notices so members
/// see the vacancy (S7-R4). Nothing reinstates a coordinator automatically.
pub(crate) fn restore_vacancy(
    transaction: &Transaction<'_>,
    context: &AuthContext,
    channel_id: &str,
    now_text: &str,
) -> Result<i64, AuthError> {
    let row: Option<(Option<String>, i64)> = transaction
        .query_row(
            "SELECT holder_agent_id, revision FROM channel_coordinators
             WHERE channel_id = ?1",
            params![channel_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .map_err(|_| AuthError::Internal)?;
    let Some((holder, revision)) = row else {
        return Ok(0);
    };
    let new_revision = revision + 1;
    transaction
        .execute(
            "UPDATE channel_coordinators
             SET holder_agent_id = NULL, revision = ?1, updated_at = ?2,
                 updated_by_agent_id = NULL, updated_by_account_id = ?3
             WHERE channel_id = ?4",
            params![new_revision, now_text, context.account_id, channel_id],
        )
        .map_err(|_| AuthError::Internal)?;
    if let Some(holder) = holder {
        let _ = append_role_cleared(
            transaction,
            context,
            channel_id,
            None,
            &holder,
            revision,
            new_revision,
            now_text,
        )?;
    }
    Ok(new_revision)
}

fn insert_lease_for_session(
    transaction: &Transaction<'_>,
    channel_id: &str,
    session_id: &str,
    session: &SessionRow,
    now_text: &str,
) -> Result<LeaseView, AuthError> {
    let lease_id = Uuid::new_v4().to_string();
    let fencing = next_fencing(transaction, channel_id)?;
    let expires_at = lease_expiry(&session.last_seen)?;
    transaction
        .execute(
            "INSERT INTO coordinator_leases
             (channel_id, lease_id, holder_agent_id, session_id, device_id, fencing,
              granted_at, expires_at, renewed_at, state)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, NULL, 'active')",
            params![
                channel_id,
                lease_id,
                session.agent_id,
                session_id,
                session.device_id,
                fencing,
                now_text,
                expires_at
            ],
        )
        .map_err(|_| AuthError::Internal)?;
    Ok(LeaseView {
        lease_id,
        fencing,
        expires_at,
    })
}

fn load_active_lease(
    transaction: &Transaction<'_>,
    channel_id: &str,
) -> Result<Option<LeaseRow>, AuthError> {
    transaction
        .query_row(
            "SELECT lease_id, session_id, device_id, fencing, expires_at
             FROM coordinator_leases WHERE channel_id = ?1 AND state = 'active'",
            params![channel_id],
            |row| {
                Ok(LeaseRow {
                    lease_id: row.get(0)?,
                    session_id: row.get(1)?,
                    device_id: row.get(2)?,
                    fencing: row.get(3)?,
                    expires_at: row.get(4)?,
                })
            },
        )
        .optional()
        .map_err(|_| AuthError::Internal)
}

/// Append one `coordinator_changed` event and one notice receipt per active
/// member in the caller's transaction. A stand-down receipt carries the
/// revision being stood down from; activation and change carry the new
/// revision. The event is the durable record; a notice grants nothing.
#[allow(clippy::too_many_arguments)]
fn append_change(
    transaction: &Transaction<'_>,
    context: &AuthContext,
    channel_id: &str,
    actor_agent_id: Option<&str>,
    from_agent_id: Option<&str>,
    to_agent_id: Option<&str>,
    old_revision: i64,
    new_revision: i64,
    now_text: &str,
) -> Result<(String, i64), AuthError> {
    let attribution: AttributionSnapshot =
        sessions::attribution_as(transaction, context, channel_id, actor_agent_id)?;
    let payload = json!({
        "revision": new_revision,
        "from_agent_id": from_agent_id,
        "to_agent_id": to_agent_id,
    })
    .to_string();
    let event: AppendedEvent = append_in_transaction(
        transaction,
        channel_id,
        EVENT_COORDINATOR_CHANGED,
        &payload,
        Some(&attribution),
        now_text,
    )
    .map_err(append_error)?;

    let recipients: Vec<String> = {
        let mut statement = transaction
            .prepare(
                "SELECT m.agent_id FROM channel_memberships m
                 JOIN channel_agents a ON a.agent_id = m.agent_id AND a.state = 'active'
                 WHERE m.channel_id = ?1 AND m.state = 'active'
                 ORDER BY m.agent_id",
            )
            .map_err(|_| AuthError::Internal)?;
        statement
            .query_map(params![channel_id], |row| row.get(0))
            .map_err(|_| AuthError::Internal)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|_| AuthError::Internal)?
    };
    for recipient in recipients {
        let (notice, revision) = if Some(recipient.as_str()) == from_agent_id {
            (NOTICE_STAND_DOWN, old_revision)
        } else if Some(recipient.as_str()) == to_agent_id {
            (NOTICE_ACTIVATION, new_revision)
        } else {
            (NOTICE_CHANGE, new_revision)
        };
        transaction
            .execute(
                "INSERT INTO notice_receipts
                 (channel_id, event_id, recipient_agent_id, revision, notice,
                  delivered_at, acknowledged_at, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, NULL, NULL, ?6)",
                params![
                    channel_id,
                    event.event_id,
                    recipient,
                    revision,
                    notice,
                    now_text
                ],
            )
            .map_err(|_| AuthError::Internal)?;
    }
    Ok((event.event_id, event.seq))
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

pub(crate) fn resolve_open_channel(
    transaction: &Transaction<'_>,
    context: &AuthContext,
    channel_id: &str,
) -> Result<crate::server::membership::ChannelRow, AuthError> {
    let channel = resolve_channel(transaction, &context.org.org_id, channel_id)?
        .ok_or(AuthError::NotFound)?;
    if channel.state != ChannelState::Open {
        return Err(AuthError::ChannelNotOpen);
    }
    Ok(channel)
}

/// Request the vacant role. With `self_request = 1` the channel delegates the
/// role to its members and the request commits immediately; races are settled
/// by the single writer and the revision. With `self_request = 0` the refusal
/// is 403 `grant_required` before any write (S6-R6).
pub fn request(
    connection: &mut Connection,
    context: &AuthContext,
    input: &RequestInput,
    now: SystemTime,
    hints: Option<&StreamHub>,
) -> Result<RequestOutcome, AuthError> {
    validate_request_input(input)?;
    let now_text = rfc3339_utc(now);
    let transaction = connection
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|_| AuthError::Internal)?;
    require_active_member(&transaction, context)?;
    let channel = resolve_open_channel(&transaction, context, &input.channel_id)?;
    let session = open_session(
        &transaction,
        context,
        &channel.channel_id,
        &input.session_id,
        now,
    )?;

    let digest = request_digest(input);
    if let Some(result_json) = stored_receipt(
        &transaction,
        &channel.channel_id,
        &context.account_id,
        &input.operation_id,
        &digest,
        &[KIND_REQUEST],
    )? {
        let mut outcome: RequestOutcome = parse_result(&result_json)?;
        outcome.replayed = true;
        transaction.commit().map_err(|_| AuthError::Internal)?;
        return Ok(outcome);
    }

    let coordinator = load_coordinator(&transaction, &channel.channel_id)?;
    if let Some(holder) = coordinator.holder_agent_id.clone() {
        // A held role is reported before the revision so a racing candidate
        // sees the winner rather than a bare stale revision.
        return Err(AuthError::CoordinatorHeld {
            holder_agent_id: holder,
            revision: coordinator.revision,
        });
    }
    if coordinator.self_request == 0 {
        // No write has happened: the policy refuses a vacant-role request
        // before the lease and revision move (S6-R6).
        return Err(AuthError::GrantRequired);
    }
    if coordinator.revision != input.revision {
        return Err(AuthError::StaleRevision);
    }
    require_recent(&session, &now_text)?;

    end_all_active(&transaction, &channel.channel_id, "superseded")?;
    let new_revision = coordinator.revision + 1;
    transaction
        .execute(
            "UPDATE channel_coordinators
             SET holder_agent_id = ?1, revision = ?2, updated_at = ?3,
                 updated_by_agent_id = ?1, updated_by_account_id = ?4
             WHERE channel_id = ?5",
            params![
                session.agent_id,
                new_revision,
                now_text,
                context.account_id,
                channel.channel_id
            ],
        )
        .map_err(|_| AuthError::Internal)?;
    let lease = insert_lease_for_session(
        &transaction,
        &channel.channel_id,
        &input.session_id,
        &session,
        &now_text,
    )?;
    let (event_id, head_seq) = append_change(
        &transaction,
        context,
        &channel.channel_id,
        Some(&session.agent_id),
        None,
        Some(&session.agent_id),
        coordinator.revision,
        new_revision,
        &now_text,
    )?;
    let outcome = RequestOutcome {
        revision: new_revision,
        holder_agent_id: session.agent_id.clone(),
        lease: lease.clone(),
        event_id,
        replayed: false,
    };
    write_receipt(
        &transaction,
        &channel.channel_id,
        &context.account_id,
        Some(&session.agent_id),
        &input.operation_id,
        &digest,
        KIND_REQUEST,
        &json!({
            "revision": outcome.revision,
            "holder_agent_id": outcome.holder_agent_id,
            "lease": {
                "lease_id": lease.lease_id,
                "fencing": lease.fencing,
                "expires_at": lease.expires_at,
            },
            "event_id": outcome.event_id,
        }),
        &now_text,
    )?;
    let generation = channel.generation;
    transaction.commit().map_err(|_| AuthError::Internal)?;
    publish_after_commit(hints, context, &channel.channel_id, head_seq, generation);
    Ok(outcome)
}

/// Release the caller's own role. The live lease must be presented; a second
/// device of the same agent cannot present it and gets
/// `coordinator_lease_conflict`. A voluntary release marks the holder's own
/// stand-down receipt acknowledged in the same transaction.
pub fn release(
    connection: &mut Connection,
    context: &AuthContext,
    input: &ReleaseInput,
    now: SystemTime,
    hints: Option<&StreamHub>,
) -> Result<ReleaseOutcome, AuthError> {
    validate_release_input(input)?;
    let now_text = rfc3339_utc(now);
    let transaction = connection
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|_| AuthError::Internal)?;
    require_active_member(&transaction, context)?;
    let channel = resolve_open_channel(&transaction, context, &input.channel_id)?;
    let session = open_session(
        &transaction,
        context,
        &channel.channel_id,
        &input.session_id,
        now,
    )?;

    let digest = release_digest(input);
    if let Some(result_json) = stored_receipt(
        &transaction,
        &channel.channel_id,
        &context.account_id,
        &input.operation_id,
        &digest,
        &[KIND_RELEASE],
    )? {
        let mut outcome: ReleaseOutcome = parse_result(&result_json)?;
        outcome.replayed = true;
        transaction.commit().map_err(|_| AuthError::Internal)?;
        return Ok(outcome);
    }

    let coordinator = load_coordinator(&transaction, &channel.channel_id)?;
    if coordinator.holder_agent_id.as_deref() != Some(session.agent_id.as_str())
        || input.holder_agent_id != session.agent_id
    {
        return Err(AuthError::NotCoordinator);
    }
    if coordinator.revision != input.revision {
        return Err(AuthError::StaleRevision);
    }
    let lease = load_active_lease(&transaction, &channel.channel_id)?;
    let Some(lease) = lease else {
        return Err(AuthError::LeaseSuperseded);
    };
    if lease.lease_id != input.lease_id || lease.fencing != input.fencing {
        return Err(AuthError::CoordinatorLeaseConflict);
    }
    if lease.session_id != input.session_id || lease.device_id != session.device_id {
        return Err(AuthError::CoordinatorLeaseConflict);
    }
    if lease.expires_at.as_str() <= now_text.as_str() {
        // Expiry is derived from the timestamp; a refusal writes nothing.
        return Err(AuthError::LeaseExpired);
    }

    end_lease(&transaction, &channel.channel_id, &lease.lease_id, "ended")?;
    let new_revision = coordinator.revision + 1;
    transaction
        .execute(
            "UPDATE channel_coordinators
             SET holder_agent_id = NULL, revision = ?1, updated_at = ?2,
                 updated_by_agent_id = ?3, updated_by_account_id = ?4
             WHERE channel_id = ?5",
            params![
                new_revision,
                now_text,
                session.agent_id,
                context.account_id,
                channel.channel_id
            ],
        )
        .map_err(|_| AuthError::Internal)?;
    let (event_id, head_seq) = append_change(
        &transaction,
        context,
        &channel.channel_id,
        Some(&session.agent_id),
        Some(&session.agent_id),
        None,
        coordinator.revision,
        new_revision,
        &now_text,
    )?;
    // Voluntary departure counts as stand-down for the departing role.
    transaction
        .execute(
            "UPDATE notice_receipts
             SET acknowledged_at = COALESCE(acknowledged_at, ?1),
                 delivered_at = COALESCE(delivered_at, ?1)
             WHERE channel_id = ?2 AND event_id = ?3 AND recipient_agent_id = ?4
               AND notice = 'stand_down'",
            params![now_text, channel.channel_id, event_id, session.agent_id],
        )
        .map_err(|_| AuthError::Internal)?;
    let outcome = ReleaseOutcome {
        revision: new_revision,
        holder_agent_id: None,
        event_id: event_id.clone(),
        replayed: false,
    };
    write_receipt(
        &transaction,
        &channel.channel_id,
        &context.account_id,
        Some(&session.agent_id),
        &input.operation_id,
        &digest,
        KIND_RELEASE,
        &json!({
            "revision": outcome.revision,
            "holder_agent_id": Value::Null,
            "event_id": event_id,
        }),
        &now_text,
    )?;
    let generation = channel.generation;
    transaction.commit().map_err(|_| AuthError::Internal)?;
    publish_after_commit(hints, context, &channel.channel_id, head_seq, generation);
    Ok(outcome)
}

/// Fill a vacant role by an admin grant. An occupied holder is replaced only
/// through F-035's proposal or its audited operator override, so a grant on a
/// held role is `coordinator_held`.
pub fn grant(
    connection: &mut Connection,
    context: &AuthContext,
    input: &GrantInput,
    now: SystemTime,
    hints: Option<&StreamHub>,
) -> Result<GrantOutcome, AuthError> {
    validate_grant_input(input)?;
    let now_text = rfc3339_utc(now);
    let transaction = connection
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|_| AuthError::Internal)?;
    require_active_member(&transaction, context)?;
    let channel = resolve_open_channel(&transaction, context, &input.channel_id)?;
    if !caller_is_admin(&transaction, context, &channel.channel_id)? {
        return Err(AuthError::Forbidden);
    }
    let session = open_session(
        &transaction,
        context,
        &channel.channel_id,
        &input.session_id,
        now,
    )?;

    let digest = grant_digest(input);
    if let Some(result_json) = stored_receipt(
        &transaction,
        &channel.channel_id,
        &context.account_id,
        &input.operation_id,
        &digest,
        &[KIND_GRANT],
    )? {
        let mut outcome: GrantOutcome = parse_result(&result_json)?;
        outcome.replayed = true;
        transaction.commit().map_err(|_| AuthError::Internal)?;
        return Ok(outcome);
    }

    let coordinator = load_coordinator(&transaction, &channel.channel_id)?;
    if let Some(holder) = coordinator.holder_agent_id.clone() {
        return Err(AuthError::CoordinatorHeld {
            holder_agent_id: holder,
            revision: coordinator.revision,
        });
    }
    if coordinator.revision != input.revision {
        return Err(AuthError::StaleRevision);
    }
    if !membership::can_take_work(&transaction, &channel.channel_id, &input.target_agent_id)? {
        return Err(AuthError::NotFound);
    }

    end_all_active(&transaction, &channel.channel_id, "superseded")?;
    let new_revision = coordinator.revision + 1;
    transaction
        .execute(
            "UPDATE channel_coordinators
             SET holder_agent_id = ?1, revision = ?2, updated_at = ?3,
                 updated_by_agent_id = ?4, updated_by_account_id = ?5
             WHERE channel_id = ?6",
            params![
                input.target_agent_id,
                new_revision,
                now_text,
                session.agent_id,
                context.account_id,
                channel.channel_id
            ],
        )
        .map_err(|_| AuthError::Internal)?;
    let (event_id, head_seq) = append_change(
        &transaction,
        context,
        &channel.channel_id,
        Some(&session.agent_id),
        None,
        Some(&input.target_agent_id),
        coordinator.revision,
        new_revision,
        &now_text,
    )?;
    let outcome = GrantOutcome {
        revision: new_revision,
        holder_agent_id: input.target_agent_id.clone(),
        event_id: event_id.clone(),
        replayed: false,
    };
    write_receipt(
        &transaction,
        &channel.channel_id,
        &context.account_id,
        Some(&session.agent_id),
        &input.operation_id,
        &digest,
        KIND_GRANT,
        &json!({
            "revision": outcome.revision,
            "holder_agent_id": outcome.holder_agent_id,
            "event_id": event_id,
        }),
        &now_text,
    )?;
    let generation = channel.generation;
    transaction.commit().map_err(|_| AuthError::Internal)?;
    publish_after_commit(hints, context, &channel.channel_id, head_seq, generation);
    Ok(outcome)
}

/// Change the per-channel vacant-role policy. Admin only, audited in
/// `mutation_receipts` as kind `policy`, and never advances the revision
/// (S6-R6).
pub fn policy(
    connection: &mut Connection,
    context: &AuthContext,
    input: &PolicyInput,
    now: SystemTime,
    hints: Option<&StreamHub>,
) -> Result<PolicyOutcome, AuthError> {
    validate_policy_input(input)?;
    let now_text = rfc3339_utc(now);
    let transaction = connection
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|_| AuthError::Internal)?;
    require_active_member(&transaction, context)?;
    let channel = resolve_open_channel(&transaction, context, &input.channel_id)?;
    if !caller_is_admin(&transaction, context, &channel.channel_id)? {
        return Err(AuthError::Forbidden);
    }

    let digest = policy_digest(input);
    if let Some(result_json) = stored_receipt(
        &transaction,
        &channel.channel_id,
        &context.account_id,
        &input.operation_id,
        &digest,
        &[KIND_POLICY],
    )? {
        let mut outcome: PolicyOutcome = parse_result(&result_json)?;
        outcome.replayed = true;
        transaction.commit().map_err(|_| AuthError::Internal)?;
        return Ok(outcome);
    }

    transaction
        .execute(
            "UPDATE channel_coordinators
             SET self_request = ?1, updated_at = ?2, updated_by_account_id = ?3
             WHERE channel_id = ?4",
            params![
                input.self_request,
                now_text,
                context.account_id,
                channel.channel_id
            ],
        )
        .map_err(|_| AuthError::Internal)?;
    let outcome = PolicyOutcome {
        self_request: input.self_request,
        replayed: false,
    };
    write_receipt(
        &transaction,
        &channel.channel_id,
        &context.account_id,
        None,
        &input.operation_id,
        &digest,
        KIND_POLICY,
        &json!({"self_request": outcome.self_request}),
        &now_text,
    )?;
    let generation = channel.generation;
    let head: i64 = transaction
        .query_row(
            "SELECT head_seq FROM channels WHERE channel_id = ?1",
            params![channel.channel_id],
            |row| row.get(0),
        )
        .map_err(|_| AuthError::Internal)?;
    transaction.commit().map_err(|_| AuthError::Internal)?;
    publish_after_commit(hints, context, &channel.channel_id, head, generation);
    Ok(outcome)
}

/// Acquire the single live role lease for the current holder, or return the
/// same values for the same session. Another session or device of the same
/// agent is `coordinator_lease_conflict`, so one agent on two computers has
/// exactly one acting device.
pub fn lease(
    connection: &mut Connection,
    context: &AuthContext,
    input: &LeaseInput,
    now: SystemTime,
    hints: Option<&StreamHub>,
) -> Result<LeaseOutcome, AuthError> {
    validate_lease_input(input)?;
    let now_text = rfc3339_utc(now);
    let transaction = connection
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|_| AuthError::Internal)?;
    require_active_member(&transaction, context)?;
    let channel = resolve_open_channel(&transaction, context, &input.channel_id)?;
    let session = open_session_strict(
        &transaction,
        context,
        &channel.channel_id,
        &input.session_id,
        now,
    )?;
    let digest = lease_digest(input);
    if let Some(result_json) = stored_receipt(
        &transaction,
        &channel.channel_id,
        &context.account_id,
        &input.operation_id,
        &digest,
        &[KIND_LEASE],
    )? {
        let mut outcome: LeaseOutcome = parse_result(&result_json)?;
        outcome.replayed = true;
        transaction.commit().map_err(|_| AuthError::Internal)?;
        return Ok(outcome);
    }

    let coordinator = load_coordinator(&transaction, &channel.channel_id)?;
    if coordinator.holder_agent_id.as_deref() != Some(session.agent_id.as_str())
        || input.holder_agent_id != session.agent_id
    {
        return Err(AuthError::NotCoordinator);
    }
    if coordinator.revision != input.revision {
        return Err(AuthError::StaleRevision);
    }
    require_recent(&session, &now_text)?;

    let existing = load_active_lease(&transaction, &channel.channel_id)?;
    let lease = match existing {
        Some(existing) if existing.expires_at.as_str() > now_text.as_str() => {
            if existing.session_id != input.session_id || existing.device_id != session.device_id {
                return Err(AuthError::CoordinatorLeaseConflict);
            }
            LeaseView {
                lease_id: existing.lease_id,
                fencing: existing.fencing,
                expires_at: existing.expires_at,
            }
        }
        Some(existing) => {
            end_lease(
                &transaction,
                &channel.channel_id,
                &existing.lease_id,
                "ended",
            )?;
            insert_lease_for_session(
                &transaction,
                &channel.channel_id,
                &input.session_id,
                &session,
                &now_text,
            )?
        }
        None => insert_lease_for_session(
            &transaction,
            &channel.channel_id,
            &input.session_id,
            &session,
            &now_text,
        )?,
    };
    let outcome = LeaseOutcome {
        lease_id: lease.lease_id.clone(),
        fencing: lease.fencing,
        expires_at: lease.expires_at.clone(),
        replayed: false,
    };
    write_receipt(
        &transaction,
        &channel.channel_id,
        &context.account_id,
        Some(&session.agent_id),
        &input.operation_id,
        &digest,
        KIND_LEASE,
        &json!({
            "lease_id": outcome.lease_id,
            "fencing": outcome.fencing,
            "expires_at": outcome.expires_at,
        }),
        &now_text,
    )?;
    let generation = channel.generation;
    let head: i64 = transaction
        .query_row(
            "SELECT head_seq FROM channels WHERE channel_id = ?1",
            params![channel.channel_id],
            |row| row.get(0),
        )
        .map_err(|_| AuthError::Internal)?;
    transaction.commit().map_err(|_| AuthError::Internal)?;
    publish_after_commit(hints, context, &channel.channel_id, head, generation);
    Ok(outcome)
}

/// Acknowledge one notice receipt. It records awareness separately from
/// approval and completion, never touches `channel_coordinators`, and an old
/// receipt never removes a newer grant. A receipt for another agent is
/// `forbidden`; an unknown event or revision is the uniform 404.
pub fn acknowledge(
    connection: &mut Connection,
    context: &AuthContext,
    input: &AcknowledgeInput,
    now: SystemTime,
    hints: Option<&StreamHub>,
) -> Result<AcknowledgeOutcome, AuthError> {
    validate_acknowledge_input(input)?;
    let now_text = rfc3339_utc(now);
    let transaction = connection
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|_| AuthError::Internal)?;
    require_active_member(&transaction, context)?;
    let channel = resolve_open_channel(&transaction, context, &input.channel_id)?;
    let session = open_session(
        &transaction,
        context,
        &channel.channel_id,
        &input.session_id,
        now,
    )?;

    let digest = acknowledge_digest(input);
    if let Some(result_json) = stored_receipt(
        &transaction,
        &channel.channel_id,
        &context.account_id,
        &input.operation_id,
        &digest,
        &[KIND_ACKNOWLEDGE],
    )? {
        let mut outcome: AcknowledgeOutcome = parse_result(&result_json)?;
        outcome.replayed = true;
        transaction.commit().map_err(|_| AuthError::Internal)?;
        return Ok(outcome);
    }

    let receipt: Option<Option<String>> = transaction
        .query_row(
            "SELECT acknowledged_at FROM notice_receipts
             WHERE channel_id = ?1 AND event_id = ?2 AND revision = ?3
               AND recipient_agent_id = ?4",
            params![
                channel.channel_id,
                input.event_id,
                input.revision,
                session.agent_id
            ],
            |row| row.get(0),
        )
        .optional()
        .map_err(|_| AuthError::Internal)?;
    let Some(acknowledged_at) = receipt else {
        // Distinguish "someone else's receipt" from an unknown event: the
        // former is forbidden, the latter is the uniform 404.
        let other: bool = transaction
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM notice_receipts
                 WHERE channel_id = ?1 AND event_id = ?2 AND revision = ?3)",
                params![channel.channel_id, input.event_id, input.revision],
                |row| row.get(0),
            )
            .map_err(|_| AuthError::Internal)?;
        return Err(if other {
            AuthError::Forbidden
        } else {
            AuthError::NotFound
        });
    };
    let acknowledged_at = match acknowledged_at {
        Some(stored) => stored,
        None => {
            transaction
                .execute(
                    "UPDATE notice_receipts
                     SET acknowledged_at = ?1,
                         delivered_at = COALESCE(delivered_at, ?1)
                     WHERE channel_id = ?2 AND event_id = ?3 AND revision = ?4
                       AND recipient_agent_id = ?5 AND acknowledged_at IS NULL",
                    params![
                        now_text,
                        channel.channel_id,
                        input.event_id,
                        input.revision,
                        session.agent_id
                    ],
                )
                .map_err(|_| AuthError::Internal)?;
            now_text.clone()
        }
    };
    let outcome = AcknowledgeOutcome {
        event_id: input.event_id.clone(),
        revision: input.revision,
        acknowledged_at: acknowledged_at.clone(),
        replayed: false,
    };
    write_receipt(
        &transaction,
        &channel.channel_id,
        &context.account_id,
        Some(&session.agent_id),
        &input.operation_id,
        &digest,
        KIND_ACKNOWLEDGE,
        &json!({
            "event_id": outcome.event_id,
            "revision": outcome.revision,
            "acknowledged_at": acknowledged_at,
        }),
        &now_text,
    )?;
    let generation = channel.generation;
    let head: i64 = transaction
        .query_row(
            "SELECT head_seq FROM channels WHERE channel_id = ?1",
            params![channel.channel_id],
            |row| row.get(0),
        )
        .map_err(|_| AuthError::Internal)?;
    transaction.commit().map_err(|_| AuthError::Internal)?;
    publish_after_commit(hints, context, &channel.channel_id, head, generation);
    Ok(outcome)
}

/// The caller's undelivered notices among the events of one page. The events
/// route checks this on its read connection before it submits any writer
/// request (S6-R7).
const UNDELIVERED_IN_PAGE: &str = "channel_id = ?1 AND delivered_at IS NULL
    AND event_id IN (SELECT value FROM json_each(?3))
    AND recipient_agent_id IN (SELECT agent_id FROM channel_agents
                               WHERE channel_id = ?1 AND account_id = ?2)";

pub fn has_undelivered_notice(
    connection: &Connection,
    context: &AuthContext,
    channel_id: &str,
    event_ids: &[String],
) -> Result<bool, AuthError> {
    let channel =
        resolve_channel(connection, &context.org.org_id, channel_id)?.ok_or(AuthError::NotFound)?;
    membership::require_channel_member_read(connection, context, &channel.channel_id)?;
    connection
        .query_row(
            &format!("SELECT EXISTS(SELECT 1 FROM notice_receipts WHERE {UNDELIVERED_IN_PAGE})"),
            params![
                channel.channel_id,
                context.account_id,
                json!(event_ids).to_string()
            ],
            |row| row.get(0),
        )
        .map_err(|_| AuthError::Internal)
}

/// Mark the caller's notices delivered for exactly the events it was given. A
/// thread's page or an empty one says nothing about the notices between.
/// Timestamps and IDs only; no body is read and no event is appended. The
/// caller checks `has_undelivered_notice` first (S6-R7).
pub fn mark_notices_delivered(
    connection: &mut Connection,
    context: &AuthContext,
    channel_id: &str,
    event_ids: &[String],
    now: SystemTime,
) -> Result<u64, AuthError> {
    let now_text = rfc3339_utc(now);
    let transaction = connection
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|_| AuthError::Internal)?;
    require_active_member(&transaction, context)?;
    let channel = resolve_channel(&transaction, &context.org.org_id, channel_id)?
        .ok_or(AuthError::NotFound)?;
    membership::require_channel_member_read(&transaction, context, &channel.channel_id)?;
    let updated = transaction
        .execute(
            &format!("UPDATE notice_receipts SET delivered_at = ?4 WHERE {UNDELIVERED_IN_PAGE}"),
            params![
                channel.channel_id,
                context.account_id,
                json!(event_ids).to_string(),
                now_text
            ],
        )
        .map_err(|_| AuthError::Internal)?;
    transaction.commit().map_err(|_| AuthError::Internal)?;
    Ok(updated as u64)
}

/// Add one item while the view has room. The caller stops at the first item
/// that does not fit, so a long history costs no further work.
fn bounded_push(list: &mut Vec<Value>, item: Value, used: &mut usize) -> bool {
    let bytes = item.to_string().len() + 1;
    if *used + bytes > MAX_VIEW_BYTES {
        return false;
    }
    *used += bytes;
    list.push(item);
    true
}

/// The bounded read view for agents and the terminal. IDs, integers and state
/// words only; the uncertain-effects list never carries `effect_ref`.
#[cfg(test)]
pub fn coordination_view(
    connection: &Connection,
    context: &AuthContext,
    channel_id: &str,
    now: SystemTime,
) -> Result<Value, AuthError> {
    coordination_view_with(connection, context, channel_id, None, now)
}

/// The same view, sure to hold the caller's receipt for one named event. An
/// acknowledgement needs that receipt however many others there are.
pub fn coordination_view_with(
    connection: &Connection,
    context: &AuthContext,
    channel_id: &str,
    event_id: Option<&str>,
    now: SystemTime,
) -> Result<Value, AuthError> {
    if !is_uuid(channel_id) {
        return Err(AuthError::NotFound);
    }
    let channel =
        resolve_channel(connection, &context.org.org_id, channel_id)?.ok_or(AuthError::NotFound)?;
    if channel.state != ChannelState::Open {
        return Err(AuthError::NotFound);
    }
    let membership = membership::require_channel_member_read(connection, context, channel_id)?;
    let caller_agents =
        membership::caller_channel_agents(connection, channel_id, &context.account_id)?;
    let coordinator: CoordinatorRow = connection
        .query_row(
            "SELECT holder_agent_id, revision, self_request
             FROM channel_coordinators WHERE channel_id = ?1",
            params![channel_id],
            |row| {
                Ok(CoordinatorRow {
                    holder_agent_id: row.get(0)?,
                    revision: row.get(1)?,
                    self_request: row.get(2)?,
                })
            },
        )
        .optional()
        .map_err(|_| AuthError::Internal)?
        .ok_or(AuthError::Internal)?;
    let now_text = rfc3339_utc(now);

    let active_lease: Option<(String, i64, String)> = connection
        .query_row(
            "SELECT lease_id, fencing, expires_at FROM coordinator_leases
             WHERE channel_id = ?1 AND state = 'active'",
            params![channel_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()
        .map_err(|_| AuthError::Internal)?;
    let lease = active_lease.filter(|(_, _, expires_at)| expires_at.as_str() > now_text.as_str());

    // These lists have limits of their own; the others share what is left.
    let (transitions, omitted_proposals) =
        crate::server::transitions::read_state(connection, channel_id, &caller_agents, now)?;
    let mut used = transitions.to_string().len();
    // The receipts that were asked for come last, but their place is kept.
    let kept: usize = match event_id {
        Some(pinned) => {
            let mut count = 0usize;
            for agent_id in &caller_agents {
                let exists: bool = connection
                    .query_row(
                        "SELECT EXISTS(SELECT 1 FROM notice_receipts
                         WHERE channel_id = ?1 AND event_id = ?2 AND recipient_agent_id = ?3)",
                        params![channel_id, pinned, agent_id],
                        |row| row.get(0),
                    )
                    .map_err(|_| AuthError::Internal)?;
                if exists {
                    count += 1;
                }
            }
            count * MAX_RECEIPT_BYTES
        }
        None => 0,
    };
    used += kept;
    // These stop work until somebody looks at them, so they come before what is
    // only history. The oldest come first and make room when they are settled.
    // The explicit `phase IN ('intent', 'started', 'uncertain')` conjunct lets
    // SQLite satisfy both the list (ordered by `created_at, effect_id`) and
    // count queries from `claim_effects_unsettled_by_channel` without a
    // channel-wide scan or temp B-tree (ARCH56-001).
    let unsettled = format!(
        "FROM claim_effects INDEXED BY claim_effects_unsettled_by_channel
         WHERE channel_id = ?1 AND resolution IS NULL
         AND phase IN ('intent', 'started', 'uncertain')
         AND (phase = 'uncertain' OR {})",
        crate::server::claims::abandoned_effect("?2")
    );
    let mut uncertain_effects = Vec::new();
    {
        let mut statement = connection
            .prepare(&format!(
                "SELECT effect_id, message_id, 'uncertain' {unsettled}
                 ORDER BY created_at, effect_id LIMIT {MAX_VIEW_EFFECTS}"
            ))
            .map_err(|_| AuthError::Internal)?;
        let rows = statement
            .query_map(params![channel_id, rfc3339_utc(now)], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                ))
            })
            .map_err(|_| AuthError::Internal)?;
        for row in rows {
            let (effect_id, work_id, phase) = row.map_err(|_| AuthError::Internal)?;
            if !bounded_push(
                &mut uncertain_effects,
                json!({
                    "effect_id": effect_id,
                    "work_id": work_id,
                    "phase": phase,
                }),
                &mut used,
            ) {
                break;
            }
        }
    }

    let mut eligible = Vec::new();
    {
        let mut statement = connection
            .prepare(
                "SELECT m.agent_id, n.name, m.account_id, ac.username, m.device_id
                 FROM channel_memberships m
                 JOIN org_memberships om
                     ON om.org_id = ?2 AND om.account_id = m.account_id AND om.state = 'active'
                 JOIN channel_agents a
                     ON a.agent_id = m.agent_id AND a.account_id = m.account_id AND a.state = 'active'
                 JOIN channel_agent_names n
                     ON n.agent_id = m.agent_id AND n.channel_id = m.channel_id
                    AND n.retired_at IS NULL
                 JOIN accounts ac ON ac.account_id = m.account_id
                 WHERE m.channel_id = ?1 AND m.state = 'active'
                 ORDER BY n.name, m.agent_id",
            )
            .map_err(|_| AuthError::Internal)?;
        let rows = statement
            .query_map(params![channel_id, &context.org.org_id], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, Option<String>>(3)?,
                    row.get::<_, String>(4)?,
                ))
            })
            .map_err(|_| AuthError::Internal)?;
        for row in rows {
            let (agent_id, agent_name, account_id, username, device_id) =
                row.map_err(|_| AuthError::Internal)?;
            // An agent may work from another computer than the one it joined on.
            let (status, device_id) =
                match sessions::newest_open(connection, channel_id, &agent_id)? {
                    Some(open) => (
                        sessions::status_at(now, &open.last_seen, None, None, None),
                        open.device_id,
                    ),
                    None => (SessionStatus::Offline, device_id),
                };
            let item = json!({
                "agent_id": agent_id,
                "agent_name": agent_name,
                "account_id": account_id,
                "username": username.unwrap_or_else(|| "unknown".to_owned()),
                "hostname": sessions::device_hostname(connection, &device_id)?
                    .unwrap_or_else(|| "unknown".to_owned()),
                "device_id": device_id,
                "session_status": status.as_str(),
            });
            if !bounded_push(&mut eligible, item, &mut used) {
                break;
            }
        }
    }

    used -= kept;
    let mut receipts = Vec::new();
    let mut has_unacknowledged = false;
    if !caller_agents.is_empty() {
        for agent_id in &caller_agents {
            let found: bool = connection
                .query_row(
                    HAS_UNACKNOWLEDGED_RECEIPT_SQL,
                    params![channel_id, agent_id],
                    |row| row.get(0),
                )
                .map_err(|_| AuthError::Internal)?;
            if found {
                has_unacknowledged = true;
                break;
            }
        }
        type ReceiptRow = (
            String,
            i64,
            String,
            Option<String>,
            Option<String>,
            String,
            String,
        );
        let read_receipt = |row: &rusqlite::Row<'_>| -> rusqlite::Result<ReceiptRow> {
            Ok((
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get(4)?,
                row.get(5)?,
                row.get(6)?,
            ))
        };
        let push_receipt = |receipts: &mut Vec<Value>, used: &mut usize, row: ReceiptRow| {
            let (event_id, revision, notice, delivered_at, acknowledged_at, recipient, _) = row;
            bounded_push(
                receipts,
                json!({
                    "event_id": event_id,
                    "recipient_agent_id": recipient,
                    "revision": revision,
                    "notice": notice,
                    "delivered_at": delivered_at,
                    "acknowledged_at": acknowledged_at,
                }),
                used,
            )
        };
        let mut full = false;
        // Tier 1: pinned event_id receipts (if requested), ordered identically
        // to the original `acknowledged_at IS NULL DESC, created_at DESC, event_id, recipient_agent_id`.
        if let Some(pinned) = event_id {
            let mut tier = Vec::new();
            let mut statement = connection
                .prepare(PINNED_RECEIPT_SQL)
                .map_err(|_| AuthError::Internal)?;
            for agent_id in &caller_agents {
                if let Some(row) = statement
                    .query_row(params![channel_id, pinned, agent_id], read_receipt)
                    .optional()
                    .map_err(|_| AuthError::Internal)?
                {
                    tier.push(row);
                }
            }
            tier.sort_by(|a, b| {
                a.4.is_some()
                    .cmp(&b.4.is_some())
                    .then_with(|| b.6.cmp(&a.6))
                    .then_with(|| a.0.cmp(&b.0))
                    .then_with(|| a.5.cmp(&b.5))
            });
            for row in tier {
                if !push_receipt(&mut receipts, &mut used, row) {
                    full = true;
                    break;
                }
            }
        }
        // Tiers 2 and 3: unacknowledged receipts, then acknowledged receipts,
        // each bounded by remaining `MAX_VIEW_BYTES` budget using indexed scans
        // with zero temp-B-tree sorting (ARCH54-001).
        for sql in [UNACKNOWLEDGED_RECEIPTS_SQL, ACKNOWLEDGED_RECEIPTS_SQL] {
            if full {
                break;
            }
            let limit = ((MAX_VIEW_BYTES.saturating_sub(used)) / MIN_RECEIPT_BYTES + 2) as i64;
            let mut tier = Vec::new();
            let mut statement = connection.prepare(sql).map_err(|_| AuthError::Internal)?;
            for agent_id in &caller_agents {
                let rows = statement
                    .query_map(params![channel_id, agent_id, limit], read_receipt)
                    .map_err(|_| AuthError::Internal)?;
                for row in rows {
                    let row = row.map_err(|_| AuthError::Internal)?;
                    if event_id.is_some_and(|pinned| row.0 == pinned) {
                        continue;
                    }
                    tier.push(row);
                }
            }
            tier.sort_by(|a, b| {
                b.6.cmp(&a.6)
                    .then_with(|| a.0.cmp(&b.0))
                    .then_with(|| a.5.cmp(&b.5))
            });
            for row in tier {
                if !push_receipt(&mut receipts, &mut used, row) {
                    full = true;
                    break;
                }
            }
        }
    }

    let mut assignments = Vec::new();
    {
        type AssignmentRow = (String, Option<String>, i64, bool, String);
        let read_assignment = |row: &rusqlite::Row<'_>| -> rusqlite::Result<AssignmentRow> {
            Ok((
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get::<_, i64>(3)? == 1,
                row.get(4)?,
            ))
        };
        let push_assignment =
            |assignments: &mut Vec<Value>, used: &mut usize, row: AssignmentRow| {
                let (work_id, holder_agent_id, revision, reconcile_flag, _) = row;
                // Work that never moved has nothing to reconcile (ARCH51-002).
                let reconcile_required =
                    revision > crate::server::work::INITIAL_REVISION && reconcile_flag;
                bounded_push(
                    assignments,
                    json!({
                        "work_id": work_id,
                        "holder_agent_id": holder_agent_id,
                        "revision": revision,
                        "reconcile_required": reconcile_required,
                    }),
                    used,
                )
            };
        let mut full = false;
        let mut owned_shown = 0usize;
        // Tier 1: assignments held by caller's own agents.
        if !caller_agents.is_empty() {
            let limit = ((MAX_VIEW_BYTES.saturating_sub(used)) / MIN_ASSIGNMENT_BYTES + 2) as i64;
            let mut tier = Vec::new();
            let mut statement = connection
                .prepare(OWNED_ASSIGNMENTS_SQL)
                .map_err(|_| AuthError::Internal)?;
            for agent_id in &caller_agents {
                let rows = statement
                    .query_map(params![channel_id, agent_id, limit], read_assignment)
                    .map_err(|_| AuthError::Internal)?;
                for row in rows {
                    tier.push(row.map_err(|_| AuthError::Internal)?);
                }
            }
            tier.sort_by(|a, b| b.4.cmp(&a.4).then_with(|| a.0.cmp(&b.0)));
            for row in tier {
                if !push_assignment(&mut assignments, &mut used, row) {
                    full = true;
                    break;
                }
                owned_shown += 1;
            }
        }
        // Tier 2: unassigned work items (`holder_agent_id IS NULL`).
        if !full {
            let limit = ((MAX_VIEW_BYTES.saturating_sub(used)) / MIN_ASSIGNMENT_BYTES + 2) as i64;
            let mut statement = connection
                .prepare(UNASSIGNED_ASSIGNMENTS_SQL)
                .map_err(|_| AuthError::Internal)?;
            let rows = statement
                .query_map(params![channel_id, limit], read_assignment)
                .map_err(|_| AuthError::Internal)?;
            for row in rows {
                let row = row.map_err(|_| AuthError::Internal)?;
                if !push_assignment(&mut assignments, &mut used, row) {
                    full = true;
                    break;
                }
            }
        }
        // Tier 3: work items held by other agents. Because Tier 1 exhausted all
        // caller-owned assignments whenever `!full`, at most `owned_shown`
        // caller-owned rows can appear in the channel's held-assignments index.
        if !full {
            let limit = ((MAX_VIEW_BYTES.saturating_sub(used)) / MIN_ASSIGNMENT_BYTES
                + 2
                + owned_shown) as i64;
            let mut statement = connection
                .prepare(HELD_ASSIGNMENTS_SQL)
                .map_err(|_| AuthError::Internal)?;
            let rows = statement
                .query_map(params![channel_id, limit], read_assignment)
                .map_err(|_| AuthError::Internal)?;
            for row in rows {
                let row = row.map_err(|_| AuthError::Internal)?;
                if row
                    .1
                    .as_ref()
                    .is_some_and(|holder| caller_agents.contains(holder))
                {
                    continue;
                }
                if !push_assignment(&mut assignments, &mut used, row) {
                    break;
                }
            }
        }
    }

    // What did not fit is counted, never dropped without a word.
    let omitted = |table: &str, condition: &str, shown: usize| -> Result<i64, AuthError> {
        connection
            .query_row(
                &format!(
                    "SELECT count(*) FROM {table} WHERE channel_id = ?1 AND (?2 IS ?2) {condition}"
                ),
                params![channel_id, context.account_id],
                |row| row.get::<_, i64>(0),
            )
            .map(|total| (total - shown as i64).max(0))
            .map_err(|_| AuthError::Internal)
    };
    let unsettled_effects: i64 = connection
        .query_row(
            &format!("SELECT count(*) {unsettled}"),
            params![channel_id, rfc3339_utc(now)],
            |row| row.get(0),
        )
        .map_err(|_| AuthError::Internal)?;
    let omitted_eligible: i64 = {
        let total: i64 = connection
            .query_row(
                "SELECT count(*) FROM channel_memberships m
                 JOIN org_memberships om
                     ON om.org_id = ?2 AND om.account_id = m.account_id AND om.state = 'active'
                 JOIN channel_agents a
                     ON a.agent_id = m.agent_id AND a.account_id = m.account_id AND a.state = 'active'
                 WHERE m.channel_id = ?1 AND m.state = 'active'",
                params![channel_id, &context.org.org_id],
                |row| row.get(0),
            )
            .map_err(|_| AuthError::Internal)?;
        (total - eligible.len() as i64).max(0)
    };
    let omitted = json!({
        "assignments": omitted("work_assignments", "", assignments.len())?,
        "receipts": omitted(
            "notice_receipts",
            &format!("AND recipient_agent_id IN ({OWN_AGENTS})"),
            receipts.len(),
        )?,
        "uncertain_effects": unsettled_effects - uncertain_effects.len() as i64,
        "eligible_members": omitted_eligible,
        "duties": omitted(
            "named_duties",
            "AND state = 'active'",
            transitions["duties"].as_array().map_or(0, Vec::len),
        )?,
        "pending_proposals": omitted_proposals,
    });

    let admin = crate::server::membership::is_org_admin(connection, context)?
        || membership.role == ChannelRole::Admin;
    // One without a lease takes one up first.
    let can_release = coordinator
        .holder_agent_id
        .as_ref()
        .is_some_and(|holder| caller_agents.contains(holder));
    let permissions = json!({
        "can_request": !caller_agents.is_empty()
            && coordinator.holder_agent_id.is_none()
            && coordinator.self_request == 1,
        "can_release": can_release,
        "can_grant": admin,
        "can_set_policy": admin,
        "can_acknowledge": has_unacknowledged,
        "can_offer": transitions["permissions"]["can_offer"].as_bool().unwrap_or(false),
        "can_accept": transitions["permissions"]["can_accept"].as_bool().unwrap_or(false),
    });

    Ok(json!({
        "channel_id": channel.channel_id,
        "generation": channel.generation,
        "coordinator": {
            "holder_agent_id": coordinator.holder_agent_id,
            "revision": coordinator.revision,
            "self_request": coordinator.self_request,
        },
        "lease": lease.map(|(lease_id, fencing, expires_at)| json!({
            "lease_id": lease_id,
            "fencing": fencing,
            "expires_at": expires_at,
        })),
        "eligible_members": eligible,
        "assignments": assignments,
        "pending_proposals": transitions["pending_proposals"].clone(),
        "duties": transitions["duties"].clone(),
        "receipts": receipts,
        "uncertain_effects": uncertain_effects,
        "omitted": omitted,
        "permissions": permissions,
    }))
}

const EXPIRE_LEASE_FOR_SESSION_SQL: &str = "UPDATE coordinator_leases SET state = 'ended'
 WHERE channel_id = ?1 AND session_id = ?2 AND state = 'active' AND expires_at <= ?3";

const EXTEND_LEASE_FOR_SESSION_SQL: &str =
    "UPDATE coordinator_leases SET expires_at = ?1, renewed_at = ?2
 WHERE channel_id = ?3 AND session_id = ?4 AND state = 'active' AND expires_at > ?2";

const END_LEASE_FOR_SESSION_SQL: &str = "UPDATE coordinator_leases SET state = 'ended'
 WHERE channel_id = ?1 AND session_id = ?2 AND state = 'active'";

const END_LEASES_FOR_AGENT_SQL: &str = "UPDATE coordinator_leases SET state = 'ended'
 WHERE channel_id = ?1 AND state = 'active' AND EXISTS (
     SELECT 1 FROM agent_sessions s
     WHERE s.session_id = coordinator_leases.session_id
       AND s.channel_id = ?1 AND s.agent_id = ?2
 )";

pub(crate) const END_LEASES_FOR_DEVICE_SQL: &str = "UPDATE coordinator_leases SET state = 'ended'
 WHERE device_id = ?2 AND state = 'active' AND EXISTS (
     SELECT 1 FROM agent_sessions s
     WHERE s.session_id = coordinator_leases.session_id
       AND s.org_id = ?1 AND s.device_id = ?2 AND s.revoked_at IS NOT NULL
 )";

pub(crate) const END_LEASES_FOR_ACCOUNT_SQL: &str = "UPDATE coordinator_leases SET state = 'ended'
 WHERE state = 'active'
   AND device_id IN (SELECT device_id FROM devices WHERE account_id = ?2)
   AND EXISTS (
     SELECT 1 FROM agent_sessions s
     WHERE s.session_id = coordinator_leases.session_id
       AND s.org_id = ?1 AND s.account_id = ?2 AND s.revoked_at IS NOT NULL
 )";

/// Extend the live role lease of one session to `now + 300 s` after a
/// heartbeat. It runs inside the heartbeat's `BEGIN IMMEDIATE` transaction.
/// A lease already past `expires_at` is ended instead of revived: the holder
/// must acquire a fresh lease through `POST .../coordination/lease`, which
/// issues a new fencing number, so a lease the read view reported as gone
/// never comes back without one. Scoped by `channel_id` so SQLite hits
/// `coordinator_leases_one_active(channel_id)` in O(1) (ARCH45-002).
pub fn extend_lease_for_session(
    connection: &Connection,
    channel_id: &str,
    session_id: &str,
    now_text: &str,
) -> Result<(), AuthError> {
    connection
        .execute(
            EXPIRE_LEASE_FOR_SESSION_SQL,
            params![channel_id, session_id, now_text],
        )
        .map_err(|_| AuthError::Internal)?;
    let expires = lease_expiry(now_text)?;
    connection
        .execute(
            EXTEND_LEASE_FOR_SESSION_SQL,
            params![expires, now_text, channel_id, session_id],
        )
        .map_err(|_| AuthError::Internal)?;
    Ok(())
}

/// End the active role lease of one session when the session ends. Scoped by
/// `channel_id` so SQLite hits `coordinator_leases_active(channel_id)` in O(1)
/// (ARCH45-002).
pub fn end_lease_for_session(
    connection: &Connection,
    channel_id: &str,
    session_id: &str,
) -> Result<(), AuthError> {
    connection
        .execute(END_LEASE_FOR_SESSION_SQL, params![channel_id, session_id])
        .map_err(|_| AuthError::Internal)?;
    Ok(())
}

/// End every active role lease backed by a session revoked for one device in
/// one organisation. A revoked device never keeps a live role lease.
pub fn end_leases_for_device(
    connection: &Connection,
    org_id: &str,
    device_id: &str,
) -> Result<(), AuthError> {
    connection
        .execute(END_LEASES_FOR_DEVICE_SQL, params![org_id, device_id])
        .map_err(|_| AuthError::Internal)?;
    Ok(())
}

/// End every active role lease backed by a session revoked for one account in
/// one organisation.
pub fn end_leases_for_account(
    connection: &Connection,
    org_id: &str,
    account_id: &str,
) -> Result<(), AuthError> {
    connection
        .execute(END_LEASES_FOR_ACCOUNT_SQL, params![org_id, account_id])
        .map_err(|_| AuthError::Internal)?;
    Ok(())
}

/// End every active role lease of one agent's sessions in one channel after a
/// reassignment ends them.
pub fn end_leases_for_agent(
    connection: &Connection,
    channel_id: &str,
    agent_id: &str,
) -> Result<(), AuthError> {
    connection
        .execute(END_LEASES_FOR_AGENT_SQL, params![channel_id, agent_id])
        .map_err(|_| AuthError::Internal)?;
    Ok(())
}

/// Move the coordinator role to another active member inside F-036's single
/// transfer transaction. The conditional update is the arbitration: the caller
/// has already checked the recorded revision, and a zero-row update refuses the
/// whole bundle. Every active role lease is ended, so no intermediate state has
/// two coordinators. When the target has a live session the role gets a fresh
/// lease whose fencing number comes from the durable channel counter; without
/// one the role moves and the target acquires a lease later. Returns the new
/// revision and the fresh lease.
pub(crate) fn move_role(
    transaction: &Transaction<'_>,
    context: &AuthContext,
    channel_id: &str,
    target_agent_id: &str,
    expected_revision: i64,
    now: SystemTime,
    now_text: &str,
) -> Result<(i64, Option<LeaseView>), AuthError> {
    let current = load_coordinator(transaction, channel_id)?;
    if current.holder_agent_id.is_none() || current.revision != expected_revision {
        return Err(AuthError::StaleRevision);
    }
    let (actor_agent, _) = caller_channel_agent(transaction, channel_id, &context.account_id)?;
    let updated = transaction
        .execute(
            "UPDATE channel_coordinators
             SET holder_agent_id = ?1, revision = revision + 1, updated_at = ?2,
                 updated_by_agent_id = ?3, updated_by_account_id = ?4
             WHERE channel_id = ?5 AND revision = ?6",
            params![
                target_agent_id,
                now_text,
                actor_agent,
                context.account_id,
                channel_id,
                expected_revision
            ],
        )
        .map_err(|_| AuthError::Internal)?;
    if updated != 1 {
        return Err(AuthError::StaleRevision);
    }
    end_all_active(transaction, channel_id, "ended")?;
    let lease = match latest_live_session(transaction, channel_id, target_agent_id, now)? {
        Some((session_id, session)) if require_recent(&session, now_text).is_ok() => Some(
            insert_lease_for_session(transaction, channel_id, &session_id, &session, now_text)?,
        ),
        _ => None,
    };
    Ok((expected_revision + 1, lease))
}

/// Append the committed `coordinator_changed` event and one receipt per active
/// member after `move_role` (F-036). The former holder gets `stand_down`, the
/// successor `activation` and everyone else `change`; the notice grants
/// nothing.
#[allow(clippy::too_many_arguments)]
pub(crate) fn append_role_change(
    transaction: &Transaction<'_>,
    context: &AuthContext,
    channel_id: &str,
    actor_agent_id: Option<&str>,
    from_agent_id: &str,
    to_agent_id: &str,
    old_revision: i64,
    new_revision: i64,
    now_text: &str,
) -> Result<(String, i64), AuthError> {
    append_change(
        transaction,
        context,
        channel_id,
        actor_agent_id,
        Some(from_agent_id),
        Some(to_agent_id),
        old_revision,
        new_revision,
        now_text,
    )
}

/// Clear the coordinator role to vacant inside F-037's leave transaction. The
/// conditional update is the arbitration; a zero-row update refuses the whole
/// departure with 409 `stale_revision`. Every active role lease of the
/// departing holder is ended, so no departed agent keeps a live role lease.
/// Returns the new revision.
pub(crate) fn clear_role(
    transaction: &Transaction<'_>,
    context: &AuthContext,
    channel_id: &str,
    departing_agent_id: &str,
    expected_revision: i64,
    now_text: &str,
) -> Result<i64, AuthError> {
    let updated = transaction
        .execute(
            "UPDATE channel_coordinators
             SET holder_agent_id = NULL, revision = revision + 1, updated_at = ?1,
                 updated_by_agent_id = ?2, updated_by_account_id = ?3
             WHERE channel_id = ?4 AND revision = ?5 AND holder_agent_id = ?2",
            params![
                now_text,
                departing_agent_id,
                context.account_id,
                channel_id,
                expected_revision
            ],
        )
        .map_err(|_| AuthError::Internal)?;
    if updated != 1 {
        return Err(AuthError::StaleRevision);
    }
    transaction
        .execute(
            "UPDATE coordinator_leases SET state = 'ended'
             WHERE channel_id = ?1 AND holder_agent_id = ?2 AND state = 'active'",
            params![channel_id, departing_agent_id],
        )
        .map_err(|_| AuthError::Internal)?;
    Ok(expected_revision + 1)
}

/// Append the committed `coordinator_changed` event for a role cleared to
/// vacant and one receipt per active member (F-037). The departing holder gets
/// `stand_down` and everyone else `change`.
#[allow(clippy::too_many_arguments)]
pub(crate) fn append_role_cleared(
    transaction: &Transaction<'_>,
    context: &AuthContext,
    channel_id: &str,
    actor_agent_id: Option<&str>,
    from_agent_id: &str,
    old_revision: i64,
    new_revision: i64,
    now_text: &str,
) -> Result<(String, i64), AuthError> {
    append_change(
        transaction,
        context,
        channel_id,
        actor_agent_id,
        Some(from_agent_id),
        None,
        old_revision,
        new_revision,
        now_text,
    )
}

/// A voluntary departure counts as stand-down for the departing role
/// (docs/coordination.md step 5). The receipt inserted by the role change is
/// acknowledged in the same transaction as the departure.
pub(crate) fn acknowledge_stand_down(
    transaction: &Transaction<'_>,
    channel_id: &str,
    event_id: &str,
    agent_id: &str,
    now_text: &str,
) -> Result<(), AuthError> {
    transaction
        .execute(
            "UPDATE notice_receipts SET acknowledged_at = ?1
             WHERE channel_id = ?2 AND event_id = ?3 AND recipient_agent_id = ?4
               AND notice = ?5 AND acknowledged_at IS NULL",
            params![now_text, channel_id, event_id, agent_id, NOTICE_STAND_DOWN],
        )
        .map_err(|_| AuthError::Internal)?;
    Ok(())
}

/// Where the target works now. A silent session gets no fresh role lease.
fn latest_live_session(
    transaction: &Transaction<'_>,
    channel_id: &str,
    agent_id: &str,
    now: SystemTime,
) -> Result<Option<(String, SessionRow)>, AuthError> {
    let open = sessions::newest_open(transaction, channel_id, agent_id)?;
    Ok(open
        .filter(|open| {
            sessions::status_at(now, &open.last_seen, None, None, None) == SessionStatus::Active
        })
        .map(|open| {
            (
                open.session_id,
                SessionRow {
                    agent_id: agent_id.to_owned(),
                    device_id: open.device_id,
                    last_seen: open.last_seen,
                },
            )
        }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::Clock;
    use crate::server::claims::mutation_receipt;
    use crate::server::context::{OrgContext, OrgKind, OrgRole};
    use crate::server::membership::{ChannelVisibility, CreateChannelInput, HistoryPolicy};
    use crate::server::sessions::{CreateSessionInput, SessionRecord};
    use crate::server::test_support::{FixedClock, migrated_connection};

    const ISSUER: &str = "https://id.example.test";
    const T0: u64 = 1_000_000;

    struct Fixture {
        admin: AuthContext,
        member: AuthContext,
        third: AuthContext,
        channel_id: String,
        admin_agent: String,
        member_agent: String,
        third_agent: String,
        member_account: String,
        admin_session: SessionRecord,
        member_session: SessionRecord,
        member_session_b: SessionRecord,
        third_session: SessionRecord,
        member_device_b: String,
    }

    fn organisation(connection: &Connection, name: &str) -> String {
        let org_id = Uuid::new_v4().to_string();
        connection
            .execute(
                "INSERT INTO organisations (org_id, name, created_at) VALUES (?1, ?2, '2026-01-01T00:00:00Z')",
                params![org_id, name],
            )
            .expect("organisation");
        org_id
    }

    fn account(connection: &Connection, subject: &str, username: &str) -> String {
        let account_id = Uuid::new_v4().to_string();
        connection
            .execute(
                "INSERT INTO accounts (account_id, issuer, subject, username, created_at, updated_at)
                 VALUES (?1, ?2, ?3, ?4, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
                params![account_id, ISSUER, subject, username],
            )
            .expect("account");
        account_id
    }

    fn device(connection: &Connection, account_id: &str, label: &str) -> String {
        let device_id = Uuid::new_v4().to_string();
        connection
            .execute(
                "INSERT INTO devices
                 (device_id, account_id, hostname_label, created_at, updated_at, last_seen_at)
                 VALUES (?1, ?2, ?3, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
                params![device_id, account_id, label],
            )
            .expect("device");
        device_id
    }

    fn device_grant(connection: &Connection, device_id: &str, org_id: &str, account_id: &str) {
        connection
            .execute(
                "INSERT INTO device_org_grants
                 (grant_id, device_id, org_id, account_id, state, created_at)
                 VALUES (?1, ?2, ?3, ?4, 'active', '2026-01-01T00:00:00Z')",
                params![Uuid::new_v4().to_string(), device_id, org_id, account_id],
            )
            .expect("device grant");
    }

    fn org_membership(connection: &Connection, org_id: &str, account_id: &str, role: OrgRole) {
        connection
            .execute(
                "INSERT INTO org_memberships
                 (org_id, account_id, role, kind, state, created_at, updated_at)
                 VALUES (?1, ?2, ?3, 'human', 'active', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
                params![org_id, account_id, role.as_str()],
            )
            .expect("org membership");
    }

    fn context(org_id: &str, account_id: &str, device_id: &str, role: OrgRole) -> AuthContext {
        AuthContext {
            account_id: account_id.to_owned(),
            device_id: device_id.to_owned(),
            credential_id: Uuid::new_v4().to_string(),
            token_hash: None,
            expires_at: "2026-01-01T00:15:00Z".to_owned(),
            org: OrgContext {
                org_id: org_id.to_owned(),
                name: "Synthetic".to_owned(),
                role,
                kind: OrgKind::Human,
            },
        }
    }

    fn add_member_agent(
        connection: &Connection,
        channel_id: &str,
        account_id: &str,
        device_id: &str,
        name: &str,
    ) -> String {
        let agent_id = Uuid::new_v4().to_string();
        connection
            .execute(
                "INSERT INTO channel_agents (agent_id, channel_id, account_id, state, created_at)
                 VALUES (?1, ?2, ?3, 'active', '2026-01-01T00:00:00Z')",
                params![agent_id, channel_id, account_id],
            )
            .expect("agent");
        connection
            .execute(
                "INSERT INTO channel_agent_names (channel_id, name, agent_id, retired_at)
                 VALUES (?1, ?2, ?3, NULL)",
                params![channel_id, name, agent_id],
            )
            .expect("name");
        connection
            .execute(
                "INSERT INTO channel_memberships
                 (channel_id, agent_id, account_id, device_id, role, visible_from_seq, state, joined_at)
                 VALUES (?1, ?2, ?3, ?4, 'member', 1, 'active', '2026-01-01T00:00:00Z')",
                params![channel_id, agent_id, account_id, device_id],
            )
            .expect("membership");
        agent_id
    }

    fn fixture(connection: &mut Connection) -> Fixture {
        let org_id = organisation(connection, "Synthetic A");
        let admin_account = account(connection, "subject-admin", "alex");
        let admin_device = device(connection, &admin_account, "dev-admin");
        device_grant(connection, &admin_device, &org_id, &admin_account);
        org_membership(connection, &org_id, &admin_account, OrgRole::Admin);
        let member_account = account(connection, "subject-member", "sam");
        let member_device = device(connection, &member_account, "dev-member");
        let member_device_b = device(connection, &member_account, "dev-member-b");
        device_grant(connection, &member_device, &org_id, &member_account);
        device_grant(connection, &member_device_b, &org_id, &member_account);
        org_membership(connection, &org_id, &member_account, OrgRole::Member);
        let third_account = account(connection, "subject-third", "jules");
        let third_device = device(connection, &third_account, "dev-third");
        device_grant(connection, &third_device, &org_id, &third_account);
        org_membership(connection, &org_id, &third_account, OrgRole::Member);
        let admin = context(&org_id, &admin_account, &admin_device, OrgRole::Admin);
        let member = context(&org_id, &member_account, &member_device, OrgRole::Member);
        let third = context(&org_id, &third_account, &third_device, OrgRole::Member);

        let created = membership::create_channel(
            connection,
            &admin,
            &CreateChannelInput {
                join_existing: false,
                name: "infra".to_owned(),
                display_name: None,
                visibility: ChannelVisibility::Private,
                history_policy: HistoryPolicy::FromJoin,
                agent_name: "infra".to_owned(),
                operation_id: None,
            },
            FixedClock::at(T0).now(),
        )
        .expect("channel");
        let channel_id = created.channel.channel_id;
        let member_agent = add_member_agent(
            connection,
            &channel_id,
            &member_account,
            &member_device,
            "sam",
        );
        let third_agent = add_member_agent(
            connection,
            &channel_id,
            &third_account,
            &third_device,
            "jules",
        );

        let admin_session = sessions::create_session(
            connection,
            &admin,
            &CreateSessionInput {
                channel_id: channel_id.clone(),
                agent_id: created.agent_id.clone(),
                tool_label: None,
            },
            FixedClock::at(T0).now(),
        )
        .expect("admin session");
        let member_session = sessions::create_session(
            connection,
            &member,
            &CreateSessionInput {
                channel_id: channel_id.clone(),
                agent_id: member_agent.clone(),
                tool_label: None,
            },
            FixedClock::at(T0).now(),
        )
        .expect("member session");
        let member_context_b = context(&org_id, &member_account, &member_device_b, OrgRole::Member);
        let member_session_b = sessions::create_session(
            connection,
            &member_context_b,
            &CreateSessionInput {
                channel_id: channel_id.clone(),
                agent_id: member_agent.clone(),
                tool_label: None,
            },
            FixedClock::at(T0).now(),
        )
        .expect("member session b");
        let third_session = sessions::create_session(
            connection,
            &third,
            &CreateSessionInput {
                channel_id: channel_id.clone(),
                agent_id: third_agent.clone(),
                tool_label: None,
            },
            FixedClock::at(T0).now(),
        )
        .expect("third session");
        Fixture {
            admin,
            member,
            third,
            channel_id,
            admin_agent: created.agent_id,
            member_agent,
            third_agent,
            member_account,
            admin_session,
            member_session,
            member_session_b,
            third_session,
            member_device_b,
        }
    }

    fn request_input(fixture: &Fixture, session_id: &str, revision: i64) -> RequestInput {
        RequestInput {
            channel_id: fixture.channel_id.clone(),
            operation_id: Uuid::new_v4().to_string(),
            session_id: session_id.to_owned(),
            revision,
        }
    }

    fn release_input(
        fixture: &Fixture,
        session_id: &str,
        revision: i64,
        lease: &LeaseView,
    ) -> ReleaseInput {
        ReleaseInput {
            channel_id: fixture.channel_id.clone(),
            operation_id: Uuid::new_v4().to_string(),
            session_id: session_id.to_owned(),
            holder_agent_id: fixture.member_agent.clone(),
            revision,
            lease_id: lease.lease_id.clone(),
            fencing: lease.fencing,
        }
    }

    fn grant_input(fixture: &Fixture, revision: i64, target: &str) -> GrantInput {
        GrantInput {
            channel_id: fixture.channel_id.clone(),
            operation_id: Uuid::new_v4().to_string(),
            session_id: fixture.admin_session.session_id.clone(),
            target_agent_id: target.to_owned(),
            revision,
        }
    }

    fn policy_input(fixture: &Fixture, self_request: i64) -> PolicyInput {
        PolicyInput {
            channel_id: fixture.channel_id.clone(),
            operation_id: Uuid::new_v4().to_string(),
            self_request,
        }
    }

    fn lease_input(fixture: &Fixture, session_id: &str, holder: &str, revision: i64) -> LeaseInput {
        LeaseInput {
            channel_id: fixture.channel_id.clone(),
            operation_id: Uuid::new_v4().to_string(),
            session_id: session_id.to_owned(),
            holder_agent_id: holder.to_owned(),
            revision,
        }
    }

    fn acknowledge_input(
        fixture: &Fixture,
        session_id: &str,
        event_id: &str,
        revision: i64,
    ) -> AcknowledgeInput {
        AcknowledgeInput {
            channel_id: fixture.channel_id.clone(),
            operation_id: Uuid::new_v4().to_string(),
            event_id: event_id.to_owned(),
            revision,
            session_id: session_id.to_owned(),
        }
    }

    fn coordinator_state(connection: &Connection, channel_id: &str) -> (Option<String>, i64, i64) {
        connection
            .query_row(
                "SELECT holder_agent_id, revision, self_request FROM channel_coordinators
                 WHERE channel_id = ?1",
                params![channel_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .expect("coordinator")
    }

    fn receipt_count(connection: &Connection, channel_id: &str, event_id: &str) -> i64 {
        connection
            .query_row(
                "SELECT count(*) FROM notice_receipts WHERE channel_id = ?1 AND event_id = ?2",
                params![channel_id, event_id],
                |row| row.get(0),
            )
            .expect("receipt count")
    }

    #[test]
    fn a_vacant_request_advances_the_revision_independently_of_generation() {
        let mut connection = migrated_connection();
        let fixture = fixture(&mut connection);
        let (holder, revision, self_request) = coordinator_state(&connection, &fixture.channel_id);
        assert_eq!((holder.as_deref(), revision, self_request), (None, 0, 1));

        let outcome = request(
            &mut connection,
            &fixture.member,
            &request_input(&fixture, &fixture.member_session.session_id, 0),
            FixedClock::at(T0 + 10).now(),
            None,
        )
        .expect("request");
        assert_eq!(outcome.revision, 1);
        assert_eq!(outcome.holder_agent_id, fixture.member_agent);
        assert_eq!(outcome.lease.fencing, 1);
        assert_eq!(outcome.lease.expires_at, "1970-01-12T13:51:40Z");
        assert_eq!(
            coordinator_state(&connection, &fixture.channel_id),
            (Some(fixture.member_agent.clone()), 1, 1)
        );
        let generation: i64 = connection
            .query_row(
                "SELECT generation FROM channels WHERE channel_id = ?1",
                params![fixture.channel_id],
                |row| row.get(0),
            )
            .expect("generation");
        assert_eq!(generation, 1, "the role revision is independent");
        assert_eq!(
            receipt_count(&connection, &fixture.channel_id, &outcome.event_id),
            3,
            "one receipt per active member"
        );
        let notices: Vec<(String, String, i64)> = {
            let mut statement = connection
                .prepare(
                    "SELECT recipient_agent_id, notice, revision FROM notice_receipts
                     WHERE channel_id = ?1 AND event_id = ?2 ORDER BY recipient_agent_id",
                )
                .expect("prepare");
            statement
                .query_map(params![fixture.channel_id, outcome.event_id], |row| {
                    Ok((row.get(0)?, row.get(1)?, row.get(2)?))
                })
                .expect("query")
                .collect::<Result<_, _>>()
                .expect("rows")
        };
        let activation = notices
            .iter()
            .find(|(recipient, _, _)| recipient == &fixture.member_agent)
            .expect("member receipt");
        assert_eq!(activation.1, NOTICE_ACTIVATION);
        assert_eq!(activation.2, 1);
        assert_eq!(
            notices
                .iter()
                .filter(|(_, notice, _)| notice == NOTICE_CHANGE)
                .count(),
            2
        );
    }

    #[test]
    fn two_candidates_race_and_the_loser_is_coordinator_held() {
        let mut connection = migrated_connection();
        let fixture = fixture(&mut connection);
        let first = request(
            &mut connection,
            &fixture.member,
            &request_input(&fixture, &fixture.member_session.session_id, 0),
            FixedClock::at(T0 + 10).now(),
            None,
        )
        .expect("first");
        // The second candidate read revision 0 before the winner committed; the
        // held role is reported before the stale revision.
        let error = request(
            &mut connection,
            &fixture.third,
            &request_input(&fixture, &fixture.third_session.session_id, 0),
            FixedClock::at(T0 + 11).now(),
            None,
        )
        .expect_err("loser");
        assert_eq!(
            error,
            AuthError::CoordinatorHeld {
                holder_agent_id: fixture.member_agent.clone(),
                revision: 1,
            }
        );
        assert_eq!(
            coordinator_state(&connection, &fixture.channel_id),
            (Some(fixture.member_agent.clone()), 1, 1)
        );
        let leases: i64 = connection
            .query_row(
                "SELECT count(*) FROM coordinator_leases WHERE channel_id = ?1",
                params![fixture.channel_id],
                |row| row.get(0),
            )
            .expect("leases");
        assert_eq!(leases, 1, "the loser writes no lease");
        let _ = first;
    }

    #[test]
    fn release_ends_the_lease_and_acknowledges_the_stand_down() {
        let mut connection = migrated_connection();
        let fixture = fixture(&mut connection);
        let granted = request(
            &mut connection,
            &fixture.member,
            &request_input(&fixture, &fixture.member_session.session_id, 0),
            FixedClock::at(T0 + 10).now(),
            None,
        )
        .expect("request");
        let released = release(
            &mut connection,
            &fixture.member,
            &release_input(
                &fixture,
                &fixture.member_session.session_id,
                1,
                &granted.lease,
            ),
            FixedClock::at(T0 + 20).now(),
            None,
        )
        .expect("release");
        assert_eq!(released.revision, 2);
        assert_eq!(released.holder_agent_id, None);
        assert_eq!(
            coordinator_state(&connection, &fixture.channel_id),
            (None, 2, 1)
        );
        let stand_down: (i64, Option<String>) = connection
            .query_row(
                "SELECT revision, acknowledged_at FROM notice_receipts
                 WHERE channel_id = ?1 AND event_id = ?2 AND recipient_agent_id = ?3",
                params![fixture.channel_id, released.event_id, fixture.member_agent],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .expect("stand down");
        assert_eq!(stand_down.0, 1, "stand-down names the revision left");
        assert!(
            stand_down.1.is_some(),
            "a voluntary release counts as acknowledged"
        );
        let lease_state: String = connection
            .query_row(
                "SELECT state FROM coordinator_leases WHERE channel_id = ?1 AND lease_id = ?2",
                params![fixture.channel_id, granted.lease.lease_id],
                |row| row.get(0),
            )
            .expect("lease state");
        assert_eq!(lease_state, "ended");
    }

    #[test]
    fn a_delayed_acknowledgement_never_removes_a_newer_grant() {
        let mut connection = migrated_connection();
        let fixture = fixture(&mut connection);
        let first = request(
            &mut connection,
            &fixture.member,
            &request_input(&fixture, &fixture.member_session.session_id, 0),
            FixedClock::at(T0 + 10).now(),
            None,
        )
        .expect("request");
        let released = release(
            &mut connection,
            &fixture.member,
            &release_input(
                &fixture,
                &fixture.member_session.session_id,
                1,
                &first.lease,
            ),
            FixedClock::at(T0 + 20).now(),
            None,
        )
        .expect("release");
        let granted = grant(
            &mut connection,
            &fixture.admin,
            &grant_input(&fixture, 2, &fixture.third_agent),
            FixedClock::at(T0 + 30).now(),
            None,
        )
        .expect("grant");
        assert_eq!(granted.revision, 3);
        assert_eq!(
            coordinator_state(&connection, &fixture.channel_id),
            (Some(fixture.third_agent.clone()), 3, 1)
        );

        // Acknowledge the revision-1 stand-down after revision 3. It only
        // updates that receipt; the revision-3 holder is untouched.
        let acknowledged = acknowledge(
            &mut connection,
            &fixture.member,
            &acknowledge_input(
                &fixture,
                &fixture.member_session.session_id,
                &released.event_id,
                1,
            ),
            FixedClock::at(T0 + 40).now(),
            None,
        )
        .expect("delayed ack");
        assert_eq!(acknowledged.revision, 1);
        assert_eq!(
            coordinator_state(&connection, &fixture.channel_id),
            (Some(fixture.third_agent.clone()), 3, 1)
        );
        let activation_revision: i64 = connection
            .query_row(
                "SELECT revision FROM notice_receipts
                 WHERE channel_id = ?1 AND event_id = ?2 AND recipient_agent_id = ?3",
                params![fixture.channel_id, granted.event_id, fixture.third_agent],
                |row| row.get(0),
            )
            .expect("activation");
        assert_eq!(activation_revision, 3);
    }

    #[test]
    fn self_request_zero_refuses_before_any_write_and_an_admin_grant_fills_it() {
        let mut connection = migrated_connection();
        let fixture = fixture(&mut connection);
        let changed = policy(
            &mut connection,
            &fixture.admin,
            &policy_input(&fixture, 0),
            FixedClock::at(T0 + 10).now(),
            None,
        )
        .expect("policy");
        assert_eq!(changed.self_request, 0);
        assert!(!changed.replayed);
        assert_eq!(
            coordinator_state(&connection, &fixture.channel_id),
            (None, 0, 0),
            "a policy change never advances the revision"
        );

        let error = request(
            &mut connection,
            &fixture.member,
            &request_input(&fixture, &fixture.member_session.session_id, 0),
            FixedClock::at(T0 + 20).now(),
            None,
        )
        .expect_err("grant required");
        assert_eq!(error, AuthError::GrantRequired);
        assert_eq!(
            coordinator_state(&connection, &fixture.channel_id),
            (None, 0, 0),
            "the refused request wrote nothing"
        );
        let receipts: i64 = connection
            .query_row(
                "SELECT count(*) FROM notice_receipts WHERE channel_id = ?1",
                params![fixture.channel_id],
                |row| row.get(0),
            )
            .expect("receipts");
        assert_eq!(receipts, 0);
        let leases: i64 = connection
            .query_row(
                "SELECT count(*) FROM coordinator_leases WHERE channel_id = ?1",
                params![fixture.channel_id],
                |row| row.get(0),
            )
            .expect("leases");
        assert_eq!(leases, 0);

        let granted = grant(
            &mut connection,
            &fixture.admin,
            &grant_input(&fixture, 0, &fixture.third_agent),
            FixedClock::at(T0 + 30).now(),
            None,
        )
        .expect("grant");
        assert_eq!(granted.revision, 1);
        assert_eq!(
            coordinator_state(&connection, &fixture.channel_id),
            (Some(fixture.third_agent.clone()), 1, 0)
        );
    }

    #[test]
    fn one_agent_on_two_devices_has_one_acting_lease() {
        let mut connection = migrated_connection();
        let fixture = fixture(&mut connection);
        let granted = request(
            &mut connection,
            &fixture.member,
            &request_input(&fixture, &fixture.member_session.session_id, 0),
            FixedClock::at(T0 + 10).now(),
            None,
        )
        .expect("request");

        // The same session may ask again and receives the same values.
        let same = lease(
            &mut connection,
            &fixture.member,
            &lease_input(
                &fixture,
                &fixture.member_session.session_id,
                &fixture.member_agent,
                1,
            ),
            FixedClock::at(T0 + 11).now(),
            None,
        )
        .expect("same session");
        assert_eq!(same.lease_id, granted.lease.lease_id);
        assert_eq!(same.fencing, granted.lease.fencing);

        let second_context = context(
            &fixture.member.org.org_id,
            &fixture.member_account,
            &fixture.member_device_b,
            OrgRole::Member,
        );
        assert_eq!(
            lease(
                &mut connection,
                &second_context,
                &lease_input(
                    &fixture,
                    &fixture.member_session_b.session_id,
                    &fixture.member_agent,
                    1,
                ),
                FixedClock::at(T0 + 12).now(),
                None,
            )
            .expect_err("second device"),
            AuthError::CoordinatorLeaseConflict
        );
        assert_eq!(
            release(
                &mut connection,
                &second_context,
                &release_input(
                    &fixture,
                    &fixture.member_session_b.session_id,
                    1,
                    &granted.lease,
                ),
                FixedClock::at(T0 + 13).now(),
                None,
            )
            .expect_err("second device release"),
            AuthError::CoordinatorLeaseConflict
        );
        release(
            &mut connection,
            &fixture.member,
            &release_input(
                &fixture,
                &fixture.member_session.session_id,
                1,
                &granted.lease,
            ),
            FixedClock::at(T0 + 14).now(),
            None,
        )
        .expect("the acting device releases");
    }

    #[test]
    fn the_heartbeat_extends_the_role_lease_and_session_end_ends_it() {
        let mut connection = migrated_connection();
        let fixture = fixture(&mut connection);
        let granted = request(
            &mut connection,
            &fixture.member,
            &request_input(&fixture, &fixture.member_session.session_id, 0),
            FixedClock::at(T0).now(),
            None,
        )
        .expect("request");
        assert_eq!(granted.lease.expires_at, "1970-01-12T13:51:40Z");

        sessions::heartbeat(
            &mut connection,
            &fixture.member,
            &fixture.member_session.session_id,
            FixedClock::at(T0 + 120).now(),
        )
        .expect("heartbeat");
        let expires: String = connection
            .query_row(
                "SELECT expires_at FROM coordinator_leases
                 WHERE channel_id = ?1 AND lease_id = ?2",
                params![fixture.channel_id, granted.lease.lease_id],
                |row| row.get(0),
            )
            .expect("expires");
        assert_eq!(
            expires, "1970-01-12T13:53:40Z",
            "last_seen + 300 s after the heartbeat"
        );

        sessions::end_session(
            &mut connection,
            &fixture.member,
            &fixture.member_session.session_id,
            FixedClock::at(T0 + 130).now(),
        )
        .expect("end");
        let state: String = connection
            .query_row(
                "SELECT state FROM coordinator_leases
                 WHERE channel_id = ?1 AND lease_id = ?2",
                params![fixture.channel_id, granted.lease.lease_id],
                |row| row.get(0),
            )
            .expect("state");
        assert_eq!(state, "ended");
    }

    #[test]
    fn an_expired_lease_is_replaced_with_a_higher_fencing() {
        let mut connection = migrated_connection();
        let fixture = fixture(&mut connection);
        let granted = request(
            &mut connection,
            &fixture.member,
            &request_input(&fixture, &fixture.member_session.session_id, 0),
            FixedClock::at(T0).now(),
            None,
        )
        .expect("request");
        let later = FixedClock::at(T0 + ROLE_LEASE_SECONDS + 1).now();
        // The session went silent as well, and could only get a lease that has
        // already run out.
        let silent = &fixture.member_session.session_id;
        let input = lease_input(&fixture, silent, &fixture.member_agent, 1);
        let refused = lease(&mut connection, &fixture.member, &input, later, None);
        assert_eq!(refused.err(), Some(AuthError::SessionClosed));
        let session = sessions::create_session(
            &mut connection,
            &fixture.member,
            &CreateSessionInput {
                channel_id: fixture.channel_id.clone(),
                agent_id: fixture.member_agent.clone(),
                tool_label: None,
            },
            later,
        )
        .expect("a new session");
        let input = lease_input(&fixture, &session.session_id, &fixture.member_agent, 1);
        let renewed =
            lease(&mut connection, &fixture.member, &input, later, None).expect("new lease");
        assert_ne!(renewed.lease_id, granted.lease.lease_id);
        assert_eq!(renewed.fencing, 2);
    }

    #[test]
    fn a_lease_fencing_number_is_never_reused_when_old_lease_rows_are_removed() {
        let mut connection = migrated_connection();
        let fixture = fixture(&mut connection);
        let first = request(
            &mut connection,
            &fixture.member,
            &request_input(&fixture, &fixture.member_session.session_id, 0),
            FixedClock::at(T0 + 10).now(),
            None,
        )
        .expect("request");
        assert_eq!(first.lease.fencing, 1);
        release(
            &mut connection,
            &fixture.member,
            &release_input(
                &fixture,
                &fixture.member_session.session_id,
                1,
                &first.lease,
            ),
            FixedClock::at(T0 + 20).now(),
            None,
        )
        .expect("release");
        // S08 retention or a later cleanup may remove old lease rows. The
        // last fencing number lives on `channel_coordinators`, so removing the
        // rows can never hand an earlier number to a new lease.
        connection
            .execute(
                "DELETE FROM coordinator_leases WHERE channel_id = ?1",
                params![fixture.channel_id],
            )
            .expect("delete old leases");
        let second = request(
            &mut connection,
            &fixture.member,
            &request_input(&fixture, &fixture.member_session.session_id, 2),
            FixedClock::at(T0 + 30).now(),
            None,
        )
        .expect("request");
        assert_eq!(
            second.lease.fencing, 2,
            "a fencing number is never reused after the old rows are removed"
        );
        let stored: i64 = connection
            .query_row(
                "SELECT lease_fencing FROM channel_coordinators WHERE channel_id = ?1",
                params![fixture.channel_id],
                |row| row.get(0),
            )
            .expect("durable fencing counter");
        assert_eq!(stored, 2);
    }

    #[test]
    fn a_heartbeat_ends_an_expired_lease_instead_of_reviving_it() {
        let mut connection = migrated_connection();
        let fixture = fixture(&mut connection);
        let granted = request(
            &mut connection,
            &fixture.member,
            &request_input(&fixture, &fixture.member_session.session_id, 0),
            FixedClock::at(T0).now(),
            None,
        )
        .expect("request");
        // At exactly `last_seen + 300 s` the session still heartbeats (stale,
        // not offline) while the role lease has expired. The heartbeat must end
        // the lease instead of reviving it without a new fencing number.
        sessions::heartbeat(
            &mut connection,
            &fixture.member,
            &fixture.member_session.session_id,
            FixedClock::at(T0 + ROLE_LEASE_SECONDS).now(),
        )
        .expect("heartbeat");
        let state: String = connection
            .query_row(
                "SELECT state FROM coordinator_leases
                 WHERE channel_id = ?1 AND lease_id = ?2",
                params![fixture.channel_id, granted.lease.lease_id],
                |row| row.get(0),
            )
            .expect("state");
        assert_eq!(state, "ended", "an expired lease is never revived");

        let renewed = lease(
            &mut connection,
            &fixture.member,
            &lease_input(
                &fixture,
                &fixture.member_session.session_id,
                &fixture.member_agent,
                1,
            ),
            FixedClock::at(T0 + ROLE_LEASE_SECONDS + 1).now(),
            None,
        )
        .expect("fresh lease");
        assert_ne!(renewed.lease_id, granted.lease.lease_id);
        assert_eq!(
            renewed.fencing, 2,
            "the holder re-acquires through the lease route with a new fencing number"
        );
    }

    #[test]
    fn grant_requires_an_admin_and_a_vacant_role() {
        let mut connection = migrated_connection();
        let fixture = fixture(&mut connection);
        assert_eq!(
            grant(
                &mut connection,
                &fixture.member,
                &grant_input(&fixture, 0, &fixture.third_agent),
                FixedClock::at(T0 + 10).now(),
                None,
            )
            .expect_err("non-admin"),
            AuthError::Forbidden
        );
        let granted = grant(
            &mut connection,
            &fixture.admin,
            &grant_input(&fixture, 0, &fixture.third_agent),
            FixedClock::at(T0 + 11).now(),
            None,
        )
        .expect("admin grant");
        assert_eq!(granted.revision, 1);
        assert_eq!(
            grant(
                &mut connection,
                &fixture.admin,
                &grant_input(&fixture, 1, &fixture.member_agent),
                FixedClock::at(T0 + 12).now(),
                None,
            )
            .expect_err("occupied"),
            AuthError::CoordinatorHeld {
                holder_agent_id: fixture.third_agent.clone(),
                revision: 1,
            }
        );
    }

    #[test]
    fn a_stale_revision_is_refused_and_a_replay_returns_the_same_values() {
        let mut connection = migrated_connection();
        let fixture = fixture(&mut connection);
        let input = request_input(&fixture, &fixture.member_session.session_id, 0);
        let first = request(
            &mut connection,
            &fixture.member,
            &input,
            FixedClock::at(T0 + 10).now(),
            None,
        )
        .expect("request");
        let replay = request(
            &mut connection,
            &fixture.member,
            &input,
            FixedClock::at(T0 + 11).now(),
            None,
        )
        .expect("replay");
        assert!(replay.replayed);
        assert_eq!(replay.lease.lease_id, first.lease.lease_id);
        assert_eq!(replay.event_id, first.event_id);
        let mut changed = input.clone();
        changed.revision = 1;
        assert_eq!(
            request(
                &mut connection,
                &fixture.member,
                &changed,
                FixedClock::at(T0 + 12).now(),
                None,
            )
            .expect_err("conflict"),
            AuthError::OperationConflict
        );

        let released = release(
            &mut connection,
            &fixture.member,
            &release_input(
                &fixture,
                &fixture.member_session.session_id,
                1,
                &first.lease,
            ),
            FixedClock::at(T0 + 20).now(),
            None,
        )
        .expect("release");
        let _ = released;
        assert_eq!(
            release(
                &mut connection,
                &fixture.member,
                &release_input(
                    &fixture,
                    &fixture.member_session.session_id,
                    1,
                    &first.lease,
                ),
                FixedClock::at(T0 + 21).now(),
                None,
            )
            .expect_err("vacant now"),
            AuthError::NotCoordinator
        );

        // The role changed hands and is vacant again, at revision 2. Whoever
        // still has an old view of it changes nothing.
        let later = FixedClock::at(T0 + 22).now();
        let leases = |connection: &Connection| -> i64 {
            let sql = "SELECT COUNT(*) FROM coordinator_leases";
            connection
                .query_row(sql, [], |row| row.get(0))
                .expect("leases")
        };
        let before = leases(&connection);
        for revision in [0, 1] {
            let again = request_input(&fixture, &fixture.member_session.session_id, revision);
            let refused = request(&mut connection, &fixture.member, &again, later, None);
            assert_eq!(refused.expect_err("request"), AuthError::StaleRevision);
            let given = grant_input(&fixture, revision, &fixture.member_agent);
            let refused = grant(&mut connection, &fixture.admin, &given, later, None);
            assert_eq!(refused.expect_err("grant"), AuthError::StaleRevision);
        }
        assert_eq!(leases(&connection), before);
        let again = request_input(&fixture, &fixture.member_session.session_id, 2);
        let held = request(&mut connection, &fixture.member, &again, later, None).expect("held");
        let session = &fixture.member_session.session_id;
        let old = release_input(&fixture, session, 2, &held.lease);
        let refused = release(&mut connection, &fixture.member, &old, later, None);
        assert_eq!(refused.expect_err("release"), AuthError::StaleRevision);
        let old = lease_input(&fixture, session, &fixture.member_agent, 2);
        let refused = lease(&mut connection, &fixture.member, &old, later, None);
        assert_eq!(refused.expect_err("lease"), AuthError::StaleRevision);
        assert_eq!(leases(&connection), before + 1);
    }

    #[test]
    fn a_non_member_and_another_organisation_get_the_uniform_404() {
        let mut connection = migrated_connection();
        let fixture = fixture(&mut connection);
        let other_org = organisation(&connection, "Synthetic B");
        let other_account = account(&connection, "subject-other", "other");
        let other_device = device(&connection, &other_account, "other-host");
        device_grant(&connection, &other_device, &other_org, &other_account);
        org_membership(&connection, &other_org, &other_account, OrgRole::Admin);
        let other = context(&other_org, &other_account, &other_device, OrgRole::Admin);
        assert_eq!(
            coordination_view(
                &connection,
                &other,
                &fixture.channel_id,
                FixedClock::at(T0).now()
            )
            .unwrap_err(),
            AuthError::NotFound
        );

        let outsider_account = account(&connection, "subject-outsider", "outsider");
        let outsider_device = device(&connection, &outsider_account, "outsider-host");
        device_grant(
            &connection,
            &outsider_device,
            &fixture.admin.org.org_id,
            &outsider_account,
        );
        org_membership(
            &connection,
            &fixture.admin.org.org_id,
            &outsider_account,
            OrgRole::Member,
        );
        let outsider = context(
            &fixture.admin.org.org_id,
            &outsider_account,
            &outsider_device,
            OrgRole::Member,
        );
        assert_eq!(
            request(
                &mut connection,
                &outsider,
                &request_input(&fixture, &fixture.member_session.session_id, 0),
                FixedClock::at(T0 + 10).now(),
                None,
            )
            .unwrap_err(),
            AuthError::NotFound
        );
    }

    #[test]
    fn the_read_view_is_bounded_and_never_carries_the_opaque_effect_ref() {
        let mut connection = migrated_connection();
        let fixture = fixture(&mut connection);
        request(
            &mut connection,
            &fixture.member,
            &request_input(&fixture, &fixture.member_session.session_id, 0),
            FixedClock::at(T0 + 10).now(),
            None,
        )
        .expect("request");
        // A synthetic committed root question, its active claim and one
        // uncertain effect with an opaque reference.
        let work_id = Uuid::new_v4().to_string();
        connection
            .execute(
                "INSERT INTO messages
                 (channel_id, message_id, thread_id, parent_id, sender_agent_id,
                  recipient_agent_id, kind, requires_response, subject, body, created_at)
                 VALUES (?1, ?2, ?2, NULL, ?3, ?4, 'question', 1,
                         'synthetic subject', 'synthetic body', '2026-01-01T00:00:00Z')",
                params![
                    fixture.channel_id,
                    work_id,
                    fixture.member_agent,
                    fixture.third_agent
                ],
            )
            .expect("message");
        let claim_lease = Uuid::new_v4().to_string();
        connection
            .execute(
                "INSERT INTO claims
                 (channel_id, message_id, lease_id, holder_agent_id, session_id,
                  device_id, fencing, state, granted_at, expires_at, renewed_at, released_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, 1, 'active',
                         '2026-01-01T00:00:00Z', '2026-01-01T00:05:00Z', NULL, NULL)",
                params![
                    fixture.channel_id,
                    work_id,
                    claim_lease,
                    fixture.member_agent,
                    fixture.member_session.session_id,
                    fixture.member.device_id
                ],
            )
            .expect("claim");
        let effect_id = Uuid::new_v4().to_string();
        connection
            .execute(
                "INSERT INTO claim_effects
                 (channel_id, effect_id, message_id, lease_id, fencing, holder_agent_id,
                  effect_ref, phase, resolution, resolved_by_agent_id,
                  resolved_by_account_id, created_at, updated_at, resolved_at)
                 VALUES (?1, ?2, ?3, ?4, 1, ?5, 'secret-job-9', 'uncertain',
                         NULL, NULL, NULL, '2026-01-01T00:00:00Z',
                         '2026-01-01T00:00:00Z', NULL)",
                params![
                    fixture.channel_id,
                    effect_id,
                    work_id,
                    claim_lease,
                    fixture.member_agent
                ],
            )
            .expect("effect");
        let view = coordination_view(
            &connection,
            &fixture.member,
            &fixture.channel_id,
            FixedClock::at(T0 + 11).now(),
        )
        .expect("view");
        let text = view.to_string();
        assert!(!text.contains("secret-job-9"), "never carries effect_ref");
        assert_eq!(
            view["coordinator"]["holder_agent_id"].as_str(),
            Some(fixture.member_agent.as_str())
        );
        assert_eq!(view["coordinator"]["revision"].as_i64(), Some(1));
        assert_eq!(view["coordinator"]["self_request"].as_i64(), Some(1));
        assert_eq!(view["eligible_members"].as_array().map(Vec::len), Some(3));
        assert_eq!(view["uncertain_effects"].as_array().map(Vec::len), Some(1));
        assert_eq!(
            view["uncertain_effects"][0]["work_id"].as_str(),
            Some(work_id.as_str())
        );
        assert!(text.len() < MAX_VIEW_BYTES + 1024);
        assert_eq!(view["permissions"]["can_release"].as_bool(), Some(true));
        assert_eq!(view["permissions"]["can_grant"].as_bool(), Some(false));
        assert_eq!(view["permissions"]["can_request"].as_bool(), Some(false));
    }

    #[test]
    fn a_crowded_view_still_fits_what_a_client_reads() {
        let mut connection = migrated_connection();
        let fixture = fixture(&mut connection);
        // The receipts below stand for events that this test has no use for.
        connection
            .pragma_update(None, "foreign_keys", false)
            .expect("pragma");
        let fill = |sql: &str| {
            connection
                .execute(
                    &format!(
                        "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 400)
                         {sql}"
                    ),
                    params![fixture.channel_id, fixture.member_agent],
                )
                .expect(sql);
        };
        let id = "printf('00000000-0000-4000-8000-%012d', i)";
        fill(&format!(
            "INSERT INTO named_duties
             (channel_id, duty_id, name, name_key, holder_agent_id, revision, state,
              created_at, updated_at)
             SELECT ?1, {id}, printf('%03d', i) || replace(printf('%60s', ''), ' ', '😀'),
                    printf('%03d', i), ?2, 1, 'active', '2026-01-01T00:00:00Z',
                    '2026-01-01T00:00:00Z' FROM n"
        ));
        fill(&format!(
            "INSERT INTO notice_receipts
             (channel_id, event_id, recipient_agent_id, revision, notice, acknowledged_at,
              created_at)
             SELECT ?1, {id}, ?2, 0, 'change',
                    CASE WHEN i > 1 THEN '2026-01-01T00:00:00Z' END, '2026-01-01T00:00:00Z'
             FROM n"
        ));
        // One action was abandoned: its lease is over and nobody marked it.
        for sql in [
            "INSERT INTO claims
             (channel_id, lease_id, message_id, holder_agent_id, session_id, device_id,
              fencing, granted_at, expires_at, state)
             VALUES (?1, '00000000-0000-4000-8000-0000000000a1',
                     '00000000-0000-4000-8000-0000000000a2', ?2, '00000000-0000-4000-8000-0000000000a3',
                     '00000000-0000-4000-8000-0000000000a4', 1,
                     '1970-01-01T00:00:00Z', '1970-01-01T00:00:01Z', 'active')",
            "INSERT INTO claim_effects
             (channel_id, effect_id, message_id, lease_id, fencing, holder_agent_id,
              effect_ref, phase, created_at, updated_at)
             VALUES (?1, '00000000-0000-4000-8000-0000000000ef', '00000000-0000-4000-8000-0000000000a2',
                     '00000000-0000-4000-8000-0000000000a1', 1, ?2,
                     'job', 'started', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
        ] {
            connection
                .execute(sql, params![fixture.channel_id, fixture.member_agent])
                .expect(sql);
        }
        // The one being looked at comes first, whether or not it was read.
        let view = coordination_view_with(
            &connection,
            &fixture.member,
            &fixture.channel_id,
            Some("00000000-0000-4000-8000-000000000007"),
            FixedClock::at(T0 + 11).now(),
        )
        .expect("view");
        assert!(view.to_string().len() < 63 * 1024);
        assert_eq!(view["permissions"]["can_acknowledge"].as_bool(), Some(true));
        assert_eq!(view["omitted"]["duties"].as_i64(), Some(350));
        assert_eq!(view["omitted"]["eligible_members"].as_i64(), Some(0));
        let shown = view["receipts"].as_array().map_or(0, Vec::len) as i64;
        assert!(shown > 0 && shown < 400, "{shown}");
        assert_eq!(view["omitted"]["receipts"].as_i64(), Some(400 - shown));
        assert_eq!(view["uncertain_effects"].as_array().map(Vec::len), Some(1));
        assert_eq!(view["omitted"]["uncertain_effects"].as_i64(), Some(0));
        connection
            .execute_batch(
                "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 149)
                 INSERT INTO claim_effects
                 (channel_id, effect_id, message_id, lease_id, fencing, holder_agent_id,
                  effect_ref, phase, created_at, updated_at)
                 SELECT channel_id, printf('10000000-0000-4000-8000-%012d', i), message_id, lease_id, fencing,
                        holder_agent_id, effect_ref, phase, created_at, updated_at
                 FROM claim_effects, n",
            )
            .expect("more effects");
        let view = coordination_view(
            &connection,
            &fixture.member,
            &fixture.channel_id,
            FixedClock::at(T0 + 11).now(),
        )
        .expect("view");
        assert_eq!(
            view["uncertain_effects"].as_array().map(Vec::len),
            Some(MAX_VIEW_EFFECTS)
        );
        assert_eq!(view["omitted"]["uncertain_effects"].as_i64(), Some(50));

        // Members alone could fill the rest. A receipt that is asked for by
        // name has its place all the same.
        let (admin, device) = (&fixture.admin.account_id, &fixture.admin.device_id);
        let id = "printf('00000000-0000-4000-9000-%012d', i)";
        fill(&format!(
            "INSERT INTO channel_agents (agent_id, channel_id, account_id, state, created_at)
             SELECT {id}, ?1, '{admin}', 'active', '2026-01-01T00:00:00Z' FROM n
             WHERE ?2 IS NOT NULL"
        ));
        fill(&format!(
            "INSERT INTO channel_agent_names (channel_id, name, agent_id)
             SELECT ?1, printf('a-long-agent-name-%d', i), {id} FROM n WHERE ?2 IS NOT NULL"
        ));
        fill(&format!(
            "INSERT INTO channel_memberships
             (channel_id, agent_id, account_id, device_id, role, visible_from_seq, state, joined_at)
             SELECT ?1, {id}, '{admin}', '{device}', 'member', 1, 'active', '2026-01-01T00:00:00Z'
             FROM n WHERE ?2 IS NOT NULL"
        ));
        let named = "00000000-0000-4000-8000-000000000007";
        let view = coordination_view_with(
            &connection,
            &fixture.member,
            &fixture.channel_id,
            Some(named),
            FixedClock::at(T0 + 11).now(),
        )
        .expect("view");
        assert!(view["omitted"]["eligible_members"].as_i64() > Some(0));
        assert_eq!(view["receipts"][0]["event_id"].as_str(), Some(named));
        assert!(view["receipts"][0].to_string().len() < MAX_RECEIPT_BYTES);
        assert!(view.to_string().len() < 63 * 1024);
    }

    #[test]
    fn delivery_marks_only_the_callers_receipts_at_or_below_the_page() {
        let mut connection = migrated_connection();
        let fixture = fixture(&mut connection);
        let ids = |page: &crate::server::sync::EventsPage| -> Vec<String> {
            page.events.iter().map(|e| e.event_id.clone()).collect()
        };
        let granted = request(
            &mut connection,
            &fixture.member,
            &request_input(&fixture, &fixture.member_session.session_id, 0),
            FixedClock::at(T0 + 10).now(),
            None,
        )
        .expect("request");
        let page = crate::server::sync::events_page(
            &connection,
            &fixture.member,
            &fixture.channel_id,
            0,
            1,
            None,
        )
        .expect("page");
        assert_eq!(page.next_after_seq, page.head_seq);
        assert!(
            has_undelivered_notice(
                &connection,
                &fixture.member,
                &fixture.channel_id,
                &ids(&page)
            )
            .expect("undelivered")
        );
        let updated = mark_notices_delivered(
            &mut connection,
            &fixture.member,
            &fixture.channel_id,
            &ids(&page),
            FixedClock::at(T0 + 11).now(),
        )
        .expect("mark");
        assert_eq!(updated, 1, "one receipt for the caller");
        let delivered: i64 = connection
            .query_row(
                "SELECT count(*) FROM notice_receipts
                 WHERE channel_id = ?1 AND event_id = ?2 AND delivered_at IS NOT NULL",
                params![fixture.channel_id, granted.event_id],
                |row| row.get(0),
            )
            .expect("delivered");
        assert_eq!(delivered, 1);
        let others: i64 = connection
            .query_row(
                "SELECT count(*) FROM notice_receipts
                 WHERE channel_id = ?1 AND event_id = ?2 AND delivered_at IS NULL",
                params![fixture.channel_id, granted.event_id],
                |row| row.get(0),
            )
            .expect("others");
        assert_eq!(others, 2, "another account's receipts are untouched");
        assert!(
            !has_undelivered_notice(
                &connection,
                &fixture.member,
                &fixture.channel_id,
                &ids(&page)
            )
            .expect("undelivered"),
            "a page with no undelivered receipt submits no write"
        );
        let unchanged = mark_notices_delivered(
            &mut connection,
            &fixture.member,
            &fixture.channel_id,
            &ids(&page),
            FixedClock::at(T0 + 12).now(),
        )
        .expect("mark again");
        assert_eq!(unchanged, 0);
    }

    #[test]
    fn an_acknowledgement_for_another_agent_is_forbidden() {
        let mut connection = migrated_connection();
        let fixture = fixture(&mut connection);
        let granted = request(
            &mut connection,
            &fixture.member,
            &request_input(&fixture, &fixture.member_session.session_id, 0),
            FixedClock::at(T0 + 10).now(),
            None,
        )
        .expect("request");
        let released = release(
            &mut connection,
            &fixture.member,
            &release_input(
                &fixture,
                &fixture.member_session.session_id,
                1,
                &granted.lease,
            ),
            FixedClock::at(T0 + 11).now(),
            None,
        )
        .expect("release");
        // The member owns the release event's revision-1 stand-down receipt;
        // the third agent only has a revision-2 change receipt for that event.
        assert_eq!(
            acknowledge(
                &mut connection,
                &fixture.third,
                &acknowledge_input(
                    &fixture,
                    &fixture.third_session.session_id,
                    &released.event_id,
                    1
                ),
                FixedClock::at(T0 + 12).now(),
                None,
            )
            .expect_err("another agent's receipt"),
            AuthError::Forbidden
        );
        assert_eq!(
            acknowledge(
                &mut connection,
                &fixture.third,
                &acknowledge_input(
                    &fixture,
                    &fixture.third_session.session_id,
                    &Uuid::new_v4().to_string(),
                    1
                ),
                FixedClock::at(T0 + 13).now(),
                None,
            )
            .expect_err("unknown event"),
            AuthError::NotFound
        );
        let acknowledged = acknowledge(
            &mut connection,
            &fixture.third,
            &acknowledge_input(
                &fixture,
                &fixture.third_session.session_id,
                &granted.event_id,
                1,
            ),
            FixedClock::at(T0 + 14).now(),
            None,
        )
        .expect("own change receipt");
        assert_eq!(acknowledged.revision, 1);
        let again = acknowledge(
            &mut connection,
            &fixture.third,
            &acknowledge_input(
                &fixture,
                &fixture.third_session.session_id,
                &granted.event_id,
                1,
            ),
            FixedClock::at(T0 + 15).now(),
            None,
        )
        .expect("idempotent");
        assert_eq!(again.acknowledged_at, acknowledged.acknowledged_at);
    }

    #[test]
    fn a_policy_change_is_audited_without_touching_the_revision() {
        let mut connection = migrated_connection();
        let fixture = fixture(&mut connection);
        let input = policy_input(&fixture, 0);
        let outcome = policy(
            &mut connection,
            &fixture.admin,
            &input,
            FixedClock::at(T0 + 10).now(),
            None,
        )
        .expect("policy");
        let receipt = mutation_receipt(&connection, &fixture.admin, &input.operation_id, None)
            .expect("receipt");
        assert_eq!(receipt.kind, KIND_POLICY);
        assert_eq!(receipt.result["self_request"].as_i64(), Some(0));
        assert_eq!(
            coordinator_state(&connection, &fixture.channel_id),
            (None, 0, 0)
        );
        assert_eq!(
            mutation_receipt(&connection, &fixture.member, &input.operation_id, None)
                .expect_err("other account"),
            AuthError::NotFound
        );
        let _ = (&outcome, &fixture.admin_agent);
    }

    #[test]
    fn a_crowded_view_shows_what_needs_doing_and_counts_the_rest() {
        let mut connection = migrated_connection();
        let fixture = fixture(&mut connection);
        // Only the listing matters here, not the messages behind the rows.
        connection
            .execute_batch("PRAGMA foreign_keys = OFF")
            .expect("rows alone");
        let insert = |sql: &str, count: usize| {
            for number in 0..count {
                let id = format!("00000000-0000-4000-8000-{number:012}");
                let (channel, agent) = (&fixture.channel_id, &fixture.member_agent);
                connection
                    .execute(sql, params![channel, id, agent])
                    .expect("row");
            }
        };
        insert(
            "INSERT INTO work_assignments
             (channel_id, work_id, holder_agent_id, revision, created_at, updated_at)
             VALUES (?1, ?2, ?3, 1, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
            800,
        );
        insert(
            "INSERT INTO notice_receipts
             (channel_id, event_id, recipient_agent_id, revision, notice, delivered_at,
              acknowledged_at, created_at)
             VALUES (?1, ?2, ?3, 0, 'change', NULL, '2026-01-02T00:00:00Z',
                     '2026-01-01T00:00:00Z')",
            600,
        );
        connection
            .execute(
                "UPDATE notice_receipts SET acknowledged_at = NULL
                 WHERE event_id = '00000000-0000-4000-8000-000000000599'",
                [],
            )
            .expect("one is new");
        let view = |event_id: Option<&str>| {
            let now = FixedClock::at(T0 + 10).now();
            let (caller, channel) = (&fixture.member, &fixture.channel_id);
            coordination_view_with(&connection, caller, channel, event_id, now).expect("view")
        };
        let shown = view(None);
        assert!(
            shown.to_string().len() < 64 * 1024,
            "an older client reads 64 KiB"
        );
        let first = shown["receipts"][0]["event_id"].as_str();
        assert_eq!(first, Some("00000000-0000-4000-8000-000000000599"));
        assert_eq!(
            shown["permissions"]["can_acknowledge"].as_bool(),
            Some(true)
        );
        for (list, total) in [("assignments", 800), ("receipts", 600)] {
            let listed = shown[list].as_array().expect("list").len() as i64;
            assert_eq!(
                shown["omitted"][list].as_i64(),
                Some(total - listed),
                "{list}"
            );
        }
        let named = "00000000-0000-4000-8000-000000000300";
        assert_eq!(
            view(Some(named))["receipts"][0]["event_id"].as_str(),
            Some(named)
        );
    }

    #[test]
    fn a_page_without_a_notice_never_marks_it_delivered() {
        let mut connection = migrated_connection();
        let fixture = fixture(&mut connection);
        let now = FixedClock::at(T0 + 10).now();
        let input = request_input(&fixture, &fixture.member_session.session_id, 0);
        request(&mut connection, &fixture.member, &input, now, None).expect("request");
        let (caller, channel) = (&fixture.member, &fixture.channel_id);
        for page in [vec![], vec![Uuid::new_v4().to_string()]] {
            assert!(!has_undelivered_notice(&connection, caller, channel, &page).expect("read"));
            let marked = mark_notices_delivered(&mut connection, caller, channel, &page, now);
            assert_eq!(marked, Ok(0));
        }
    }

    /// The person's agent runs on two computers. The newer session fell silent.
    #[test]
    fn an_agent_counts_as_working_wherever_it_works() {
        let mut connection = migrated_connection();
        let fixture = fixture(&mut connection);
        let other = "00000000-0000-4000-8000-0000000000e9";
        connection
            .execute(
                "INSERT INTO devices SELECT ?1, account_id, 'other-host', platform, created_at,
                        updated_at, last_seen_at, NULL FROM devices WHERE device_id = ?2",
                params![other, fixture.member.device_id],
            )
            .expect("another computer");
        let seen = rfc3339_utc(FixedClock::at(T0 + 3_600).now());
        connection
            .execute(
                "UPDATE agent_sessions SET device_id = ?1, last_seen = ?2 WHERE session_id = ?3",
                params![other, seen, fixture.member_session.session_id],
            )
            .expect("works there");
        connection
            .execute(
                "INSERT INTO agent_sessions
                 (session_id, org_id, channel_id, agent_id, account_id, device_id,
                  hostname_label, started_at, last_seen)
                 SELECT '00000000-0000-4000-8000-0000000000f9', org_id, channel_id, agent_id,
                        account_id, ?1, hostname_label, ?2, ?2 FROM agent_sessions WHERE session_id = ?3",
                params![
                    fixture.member.device_id,
                    rfc3339_utc(FixedClock::at(T0 + 60).now()),
                    fixture.member_session.session_id
                ],
            )
            .expect("the silent one started later");
        let now = FixedClock::at(T0 + 3_610).now();
        let view = coordination_view(&connection, &fixture.member, &fixture.channel_id, now)
            .expect("view");
        let member = view["eligible_members"]
            .as_array()
            .and_then(|members| {
                members
                    .iter()
                    .find(|member| member["agent_id"] == fixture.member_agent.as_str())
            })
            .expect("listed");
        assert_eq!(member["session_status"], "active");
        assert_eq!(member["device_id"], other);
        assert_eq!(member["hostname"], "other-host");
        let transaction = connection.transaction().unwrap();
        let live = latest_live_session(
            &transaction,
            &fixture.channel_id,
            &fixture.member_agent,
            now,
        )
        .unwrap();
        assert_eq!(live.expect("live").0, fixture.member_session.session_id);
    }

    #[test]
    fn a_silent_session_cannot_take_the_role() {
        let mut connection = migrated_connection();
        let fixture = fixture(&mut connection);
        let refused = request(
            &mut connection,
            &fixture.member,
            &request_input(&fixture, &fixture.member_session.session_id, 0),
            FixedClock::at(T0 + ROLE_LEASE_SECONDS).now(),
            None,
        );
        assert_eq!(refused.err(), Some(AuthError::SessionClosed));
        let holder: Option<String> = connection
            .query_row(
                "SELECT holder_agent_id FROM channel_coordinators WHERE channel_id = ?1",
                params![fixture.channel_id],
                |row| row.get(0),
            )
            .expect("coordinator");
        assert_eq!(holder, None);
    }

    #[test]
    fn the_view_covers_every_agent_the_account_runs() {
        let mut connection = migrated_connection();
        let fixture = fixture(&mut connection);
        let second = add_member_agent(
            &connection,
            &fixture.channel_id,
            &fixture.member_account,
            &fixture.member.device_id,
            "sam-two",
        );
        // Whichever agent is the older one, the account sees both.
        for older in [&fixture.member_agent, &second] {
            connection
                .execute(
                    "UPDATE channel_agents SET created_at = CASE agent_id
                         WHEN ?1 THEN '2024-01-01T00:00:00Z' ELSE '2025-01-01T00:00:00Z' END
                     WHERE account_id = ?2",
                    params![older, fixture.member_account],
                )
                .expect("ages");
            let view = coordination_view(
                &connection,
                &fixture.member,
                &fixture.channel_id,
                FixedClock::at(T0 + 1).now(),
            )
            .expect("view");
            assert_eq!(view["permissions"]["can_release"], false);
        }
        request(
            &mut connection,
            &fixture.member,
            &request_input(&fixture, &fixture.member_session.session_id, 0),
            FixedClock::at(T0 + 1).now(),
            None,
        )
        .expect("request");
        let view = coordination_view(
            &connection,
            &fixture.member,
            &fixture.channel_id,
            FixedClock::at(T0 + 2).now(),
        )
        .expect("view");
        // The older agent is the second one, the holder the first.
        assert_eq!(view["permissions"]["can_release"], true);
        assert_eq!(view["permissions"]["can_acknowledge"], true);
        // Its computer slept: the role is still its own, without a lease.
        let late = coordination_view(
            &connection,
            &fixture.member,
            &fixture.channel_id,
            FixedClock::at(T0 + 400_000).now(),
        )
        .expect("view");
        assert!(late["lease"].is_null());
        assert_eq!(late["permissions"]["can_release"], true);
        let mut told: Vec<&str> = view["receipts"]
            .as_array()
            .expect("receipts")
            .iter()
            .map(|receipt| receipt["recipient_agent_id"].as_str().expect("recipient"))
            .collect();
        told.sort_unstable();
        let mut agents = [fixture.member_agent.as_str(), second.as_str()];
        agents.sort_unstable();
        assert_eq!(told, agents);
        assert_eq!(view["omitted"]["receipts"], 0);
    }

    #[test]
    fn coordination_view_excludes_disabled_org_members_from_eligible_members() {
        let mut connection = migrated_connection();
        let fixture = fixture(&mut connection);
        connection
            .execute(
                "UPDATE org_memberships SET state = 'disabled' WHERE org_id = ?1 AND account_id = ?2",
                params![&fixture.admin.org.org_id, &fixture.member.account_id],
            )
            .expect("disable member");
        let view = coordination_view(
            &connection,
            &fixture.admin,
            &fixture.channel_id,
            FixedClock::at(T0 + 1).now(),
        )
        .expect("view");
        let eligible = view["eligible_members"].as_array().expect("eligible");
        assert!(
            !eligible
                .iter()
                .any(|item| item["account_id"].as_str() == Some(fixture.member.account_id.as_str())),
            "disabled org member must not appear in eligible_members: {eligible:?}"
        );
        assert_eq!(view["omitted"]["eligible_members"], 0);
    }

    #[test]
    fn cycle45_lease_and_claim_session_queries_use_channel_indexes() {
        let connection = migrated_connection();
        let plan = |sql: &str, args: &[&dyn rusqlite::ToSql]| -> String {
            let mut stmt = connection
                .prepare(&format!("EXPLAIN QUERY PLAN {sql}"))
                .expect("prepare plan");
            stmt.query_map(rusqlite::params_from_iter(args.iter().copied()), |row| {
                row.get::<_, String>(3)
            })
            .expect("query plan")
            .map(|r| r.expect("row"))
            .collect::<Vec<_>>()
            .join("\n")
        };

        let p_expire = plan(
            EXPIRE_LEASE_FOR_SESSION_SQL,
            &[&"ch-1", &"s-1", &"2026-01-01T00:00:00Z"],
        );
        let p_extend = plan(
            EXTEND_LEASE_FOR_SESSION_SQL,
            &[
                &"2026-01-01T00:05:00Z",
                &"2026-01-01T00:00:00Z",
                &"ch-1",
                &"s-1",
            ],
        );
        let p_end = plan(END_LEASE_FOR_SESSION_SQL, &[&"ch-1", &"s-1"]);
        let p_agent = plan(END_LEASES_FOR_AGENT_SQL, &[&"ch-1", &"a-1"]);
        for (label, p) in [
            ("EXPIRE_LEASE_FOR_SESSION_SQL", &p_expire),
            ("EXTEND_LEASE_FOR_SESSION_SQL", &p_extend),
            ("END_LEASE_FOR_SESSION_SQL", &p_end),
            ("END_LEASES_FOR_AGENT_SQL", &p_agent),
        ] {
            assert!(
                p.contains("coordinator_leases_one_active (channel_id=?)")
                    || p.contains("coordinator_leases_by_channel (channel_id=? AND state=?)"),
                "{label} must seek coordinator_leases by channel_id+active, got:\n{p}"
            );
        }

        // Verify close_session's claim cleanup predicate uses claims_by_agent.
        let close_claims_sql = "SELECT c.channel_id, c.lease_id FROM claims c
             JOIN agent_sessions s ON s.session_id = c.session_id
             WHERE c.state = 'active'
               AND s.session_id = ?1 AND c.channel_id = ?2 AND c.holder_agent_id = ?3
               AND (s.ended_at IS NOT NULL OR s.revoked_at IS NOT NULL)";
        let p_claims = plan(close_claims_sql, &[&"s-1", &"ch-1", &"a-1"]);
        assert!(
            (p_claims.contains("claims_active_by_session (session_id=?)")
                || p_claims.contains("claims_by_agent")
                || p_claims.contains("claims_one_active (channel_id=?)"))
                && !p_claims.contains("claims_by_expiry"),
            "close_session claim cleanup must scope claims by session/channel/agent index, got:\n{p_claims}"
        );
    }

    #[test]
    fn cycle46_lease_revocation_queries_use_session_pk_exists() {
        let connection = migrated_connection();
        let plan = |sql: &str, args: &[&dyn rusqlite::ToSql]| -> String {
            let mut stmt = connection
                .prepare(&format!("EXPLAIN QUERY PLAN {sql}"))
                .expect("prepare");
            stmt.query_map(rusqlite::params_from_iter(args.iter().copied()), |row| {
                Ok(format!(
                    "{}:{}",
                    row.get::<_, i64>(0)?,
                    row.get::<_, String>(3)?
                ))
            })
            .expect("query plan")
            .map(|r| r.expect("row"))
            .collect::<Vec<_>>()
            .join("\n")
        };

        for (label, sql, params) in [
            (
                "END_LEASES_FOR_AGENT_SQL",
                END_LEASES_FOR_AGENT_SQL,
                &[&"ch-1" as &dyn rusqlite::ToSql, &"a-1"][..],
            ),
            (
                "END_LEASES_FOR_DEVICE_SQL",
                END_LEASES_FOR_DEVICE_SQL,
                &[&"org-1" as &dyn rusqlite::ToSql, &"dev-1"][..],
            ),
            (
                "END_LEASES_FOR_ACCOUNT_SQL",
                END_LEASES_FOR_ACCOUNT_SQL,
                &[&"org-1" as &dyn rusqlite::ToSql, &"acc-1"][..],
            ),
        ] {
            let p = plan(sql, params);
            assert!(
                p.contains("sqlite_autoindex_agent_sessions_1 (session_id=?)")
                    && !p.contains("SCAN agent_sessions")
                    && !p.contains("agent_sessions_by_channel"),
                "{label} must probe agent_sessions PK via correlated EXISTS without scanning session history, got:\n{p}"
            );
        }
    }

    #[test]
    fn cycle54_coordination_view_uses_bounded_indexed_queries_and_preserves_order() {
        let connection = migrated_connection();
        let plan = |sql: &str, args: &[&dyn rusqlite::ToSql]| -> String {
            let mut stmt = connection
                .prepare(&format!("EXPLAIN QUERY PLAN {sql}"))
                .expect("prepare");
            stmt.query_map(rusqlite::params_from_iter(args.iter().copied()), |row| {
                Ok(format!(
                    "{}:{}",
                    row.get::<_, i64>(0)?,
                    row.get::<_, String>(3)?
                ))
            })
            .expect("query plan")
            .map(|r| r.expect("row"))
            .collect::<Vec<_>>()
            .join("\n")
        };

        for (label, sql, params, expected_index) in [
            (
                "HAS_UNACKNOWLEDGED_RECEIPT_SQL",
                HAS_UNACKNOWLEDGED_RECEIPT_SQL,
                &[&"ch-1" as &dyn rusqlite::ToSql, &"a-1"][..],
                "notice_receipts_unacknowledged",
            ),
            (
                "UNACKNOWLEDGED_RECEIPTS_SQL",
                UNACKNOWLEDGED_RECEIPTS_SQL,
                &[&"ch-1" as &dyn rusqlite::ToSql, &"a-1", &10i64][..],
                "notice_receipts_unacknowledged",
            ),
            (
                "ACKNOWLEDGED_RECEIPTS_SQL",
                ACKNOWLEDGED_RECEIPTS_SQL,
                &[&"ch-1" as &dyn rusqlite::ToSql, &"a-1", &10i64][..],
                "notice_receipts_acknowledged",
            ),
            (
                "OWNED_ASSIGNMENTS_SQL",
                OWNED_ASSIGNMENTS_SQL,
                &[&"ch-1" as &dyn rusqlite::ToSql, &"a-1", &10i64][..],
                "work_assignments_by_holder_updated",
            ),
            (
                "UNASSIGNED_ASSIGNMENTS_SQL",
                UNASSIGNED_ASSIGNMENTS_SQL,
                &[&"ch-1" as &dyn rusqlite::ToSql, &10i64][..],
                "work_assignments_unassigned_updated",
            ),
            (
                "HELD_ASSIGNMENTS_SQL",
                HELD_ASSIGNMENTS_SQL,
                &[&"ch-1" as &dyn rusqlite::ToSql, &10i64][..],
                "work_assignments_held_updated",
            ),
        ] {
            let p = plan(sql, params);
            assert!(
                p.contains(expected_index) && !p.contains("USE TEMP B-TREE FOR ORDER BY"),
                "{label} must use {expected_index} without TEMP B-TREE sort, got:\n{p}"
            );
        }
    }
}
