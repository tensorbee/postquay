//! Agent sessions and identity snapshots (F-064).
//!
//! A session binds one channel agent to the authenticated account and one
//! enrolled device. `POST /v1/sessions` derives every identity field from the
//! token, the membership and the device rows; caller-supplied identity is
//! rejected before any write. Status is derived server-side from an injected
//! clock, never from client presence. Every authenticated event append re-reads
//! the active membership, agent assignment and session in the same transaction
//! that writes the immutable attribution snapshot.

use crate::names::is_valid_short_name;
use crate::server::context::AuthContext;
use crate::server::coordination;
use crate::server::error::AuthError;
use crate::server::events::{AttributionSnapshot, append_in_transaction, rfc3339_utc};
use crate::server::is_uuid;
use crate::server::membership::{
    ChannelState, append_error, caller_channel_agent, constraint_contains, require_active_member,
    resolve_channel,
};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use std::time::{SystemTime, UNIX_EPOCH};
use uuid::Uuid;

/// Server-derived session status thresholds.
pub const ACTIVE_SECONDS: i64 = 60;
pub const STALE_SECONDS: i64 = 300;
/// Bounded display labels: hostname and tool are hints, never grants.
pub const MAX_HOSTNAME_LABEL: usize = 64;
pub const MAX_TOOL_LABEL: usize = 32;
/// Client operation IDs are opaque and bounded.
pub const MAX_OPERATION_ID: usize = 128;

pub const SESSION_STARTED: &str = "session_started";
pub const SESSION_ENDED: &str = "session_ended";
pub const AGENT_RENAMED: &str = "agent_renamed";
pub const AGENT_ASSIGNED: &str = "agent_assigned";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionStatus {
    Active,
    Stale,
    Offline,
}

impl SessionStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::Stale => "stale",
            Self::Offline => "offline",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionRecord {
    pub session_id: String,
    pub org_id: String,
    pub channel_id: String,
    pub agent_id: String,
    pub account_id: String,
    pub device_id: String,
    pub hostname_label: String,
    pub tool_label: Option<String>,
    pub started_at: String,
    pub last_seen: String,
    pub ended_at: Option<String>,
    pub revoked_at: Option<String>,
    pub status: SessionStatus,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CreateSessionInput {
    pub channel_id: String,
    pub agent_id: String,
    pub tool_label: Option<String>,
}

/// True when a display label is empty after trimming, has leading or trailing
/// whitespace, contains C0/C1 or bidi controls, or exceeds `limit` characters.
pub fn label_is_invalid(label: &str, limit: usize) -> bool {
    let trimmed = label.trim();
    trimmed.is_empty()
        || trimmed != label
        || trimmed.chars().count() > limit
        || trimmed.chars().any(char::is_control)
        || trimmed.chars().any(is_bidi_control)
}

pub fn validate_hostname_label(label: &str) -> Result<(), AuthError> {
    if label_is_invalid(label, MAX_HOSTNAME_LABEL) {
        return Err(AuthError::InvalidPayload);
    }
    Ok(())
}

pub fn validate_tool_label(label: &str) -> Result<(), AuthError> {
    if label_is_invalid(label, MAX_TOOL_LABEL) {
        return Err(AuthError::InvalidPayload);
    }
    Ok(())
}

pub fn validate_operation_id(operation_id: &str) -> Result<(), AuthError> {
    if operation_id.is_empty()
        || operation_id.len() > MAX_OPERATION_ID
        || operation_id.chars().any(char::is_control)
    {
        return Err(AuthError::InvalidPayload);
    }
    Ok(())
}

pub fn is_bidi_control(character: char) -> bool {
    matches!(
        character,
        '\u{200e}'
            | '\u{200f}'
            | '\u{202a}'..='\u{202e}'
            | '\u{2066}'..='\u{2069}'
    )
}

/// Derive the server status. Ended, revoked and device-revoked rows are always
/// offline; otherwise the thresholds are measured from `last_seen`.
pub fn status(
    now: SystemTime,
    last_seen: &str,
    ended: bool,
    revoked: bool,
    device_revoked: bool,
) -> SessionStatus {
    if ended || revoked || device_revoked {
        return SessionStatus::Offline;
    }
    let Some(last_seen_seconds) = parse_rfc3339_seconds(last_seen) else {
        return SessionStatus::Offline;
    };
    let elapsed = epoch_seconds(now).saturating_sub(last_seen_seconds);
    if elapsed <= ACTIVE_SECONDS {
        SessionStatus::Active
    } else if elapsed <= STALE_SECONDS {
        SessionStatus::Stale
    } else {
        SessionStatus::Offline
    }
}

/// Parse a UTC RFC 3339 second-precision timestamp produced by the server.
/// Rejects signed numeric fields and impossible calendar dates (e.g. Feb 31).
pub fn parse_rfc3339_seconds(text: &str) -> Option<i64> {
    let bytes = text.as_bytes();
    if bytes.len() != 20
        || bytes[4] != b'-'
        || bytes[7] != b'-'
        || bytes[10] != b'T'
        || bytes[13] != b':'
        || bytes[16] != b':'
        || bytes[19] != b'Z'
    {
        return None;
    }
    let digits = |range: std::ops::Range<usize>| -> Option<u32> {
        let slice = &bytes[range];
        if !slice.iter().all(u8::is_ascii_digit) {
            return None;
        }
        std::str::from_utf8(slice).ok()?.parse::<u32>().ok()
    };
    let year = i64::from(digits(0..4)?);
    let month = digits(5..7)?;
    let day = digits(8..10)?;
    let hour = i64::from(digits(11..13)?);
    let minute = i64::from(digits(14..16)?);
    let second = i64::from(digits(17..19)?);
    let max_day = days_in_month(year, month)?;
    if day < 1 || day > max_day || hour > 23 || minute > 59 || second > 59 {
        return None;
    }
    let days = days_from_civil(year, month, day);
    Some(days * 86_400 + hour * 3_600 + minute * 60 + second)
}

fn days_in_month(year: i64, month: u32) -> Option<u32> {
    let leap = (year % 4 == 0 && year % 100 != 0) || year % 400 == 0;
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => Some(31),
        4 | 6 | 9 | 11 => Some(30),
        2 => Some(if leap { 29 } else { 28 }),
        _ => None,
    }
}

fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = if year >= 0 { year } else { year - 399 } / 400;
    let year_of_era = year - era * 400;
    let month_pivot = if month > 2 { month - 3 } else { month + 9 } as i64;
    let day_of_year = (153 * month_pivot + 2) / 5 + day as i64 - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

pub fn epoch_seconds(now: SystemTime) -> i64 {
    match now.duration_since(UNIX_EPOCH) {
        Ok(duration) => duration.as_secs() as i64,
        Err(error) => -(error.duration().as_secs() as i64),
    }
}

/// Create one active session for the caller's own membership and device, or
/// refresh the existing active row. Appends `session_started` in the same
/// transaction.
pub fn create_session(
    connection: &mut Connection,
    context: &AuthContext,
    input: &CreateSessionInput,
    now: SystemTime,
) -> Result<SessionRecord, AuthError> {
    if !is_uuid(&input.channel_id) || !is_uuid(&input.agent_id) {
        return Err(AuthError::NotFound);
    }
    if let Some(tool_label) = &input.tool_label {
        validate_tool_label(tool_label)?;
    }
    let now_text = rfc3339_utc(now);

    let transaction = connection
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|_| AuthError::Internal)?;
    require_active_member(&transaction, context)?;
    let channel = resolve_channel(&transaction, &context.org.org_id, &input.channel_id)?
        .ok_or(AuthError::NotFound)?;
    if channel.state != ChannelState::Open {
        return Err(AuthError::ChannelNotOpen);
    }

    // The agent must belong to the channel and to the caller. The membership
    // row must be active for the same account.
    let agent: Option<(String, String)> = transaction
        .query_row(
            "SELECT account_id, state FROM channel_agents
             WHERE agent_id = ?1 AND channel_id = ?2",
            params![input.agent_id, channel.channel_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .map_err(|_| AuthError::Internal)?;
    let Some((agent_account_id, agent_state)) = agent else {
        return Err(AuthError::NotFound);
    };
    if agent_state != "active" || agent_account_id != context.account_id {
        return Err(AuthError::NotFound);
    }
    let membership_active: bool = transaction
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM channel_memberships
             WHERE channel_id = ?1 AND agent_id = ?2 AND account_id = ?3 AND state = 'active')",
            params![channel.channel_id, input.agent_id, context.account_id],
            |row| row.get(0),
        )
        .map_err(|_| AuthError::Internal)?;
    if !membership_active {
        return Err(AuthError::NotFound);
    }

    let device: Option<(String, String, Option<String>)> = transaction
        .query_row(
            "SELECT account_id, hostname_label, revoked_at FROM devices WHERE device_id = ?1",
            params![context.device_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()
        .map_err(|_| AuthError::Internal)?;
    let Some((device_account_id, hostname_label, device_revoked_at)) = device else {
        return Err(AuthError::DeviceRevoked);
    };
    if device_account_id != context.account_id {
        return Err(AuthError::DeviceRevoked);
    }
    let grant_active: bool = transaction
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM device_org_grants
             WHERE device_id = ?1 AND org_id = ?2 AND account_id = ?3 AND state = 'active')",
            params![context.device_id, context.org.org_id, context.account_id],
            |row| row.get(0),
        )
        .map_err(|_| AuthError::Internal)?;
    if device_revoked_at.is_some() || !grant_active {
        return Err(AuthError::DeviceRevoked);
    }
    validate_hostname_label(&hostname_label)?;

    let existing: Option<String> = transaction
        .query_row(
            "SELECT session_id FROM agent_sessions
             WHERE channel_id = ?1 AND agent_id = ?2 AND device_id = ?3
               AND ended_at IS NULL AND revoked_at IS NULL",
            params![channel.channel_id, input.agent_id, context.device_id],
            |row| row.get(0),
        )
        .optional()
        .map_err(|_| AuthError::Internal)?;
    let existing = match existing {
        Some(session_id) => load_session(&transaction, context, &session_id, now)?,
        None => None,
    };
    if let Some(record) = existing {
        if record.status != SessionStatus::Offline {
            let tool_label = input.tool_label.clone().or(record.tool_label.clone());
            transaction
                .execute(
                    "UPDATE agent_sessions SET last_seen = ?1, tool_label = ?2
                     WHERE session_id = ?3",
                    params![now_text, tool_label, record.session_id],
                )
                .map_err(|_| AuthError::Internal)?;
            // The role lease lasts as long as the session, as after a heartbeat.
            coordination::extend_lease_for_session(
                &transaction,
                &record.channel_id,
                &record.session_id,
                &now_text,
            )?;
            transaction
                .execute(
                    "UPDATE devices SET last_seen_at = ?1 WHERE device_id = ?2",
                    params![now_text, context.device_id],
                )
                .map_err(|_| AuthError::Internal)?;
            transaction.commit().map_err(|_| AuthError::Internal)?;
            return Ok(SessionRecord {
                hostname_label,
                tool_label,
                last_seen: now_text,
                status: SessionStatus::Active,
                ..record
            });
        }
        // Everybody has been told that this one is gone, and its leases ran
        // out. It ends here, and the agent starts a new one.
        close_session(&transaction, &record, &now_text)?;
    }

    let session_id = Uuid::new_v4().to_string();
    transaction
        .execute(
            "INSERT INTO agent_sessions (
                session_id, org_id, channel_id, agent_id, account_id, device_id,
                hostname_label, tool_label, started_at, last_seen
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?9)",
            params![
                session_id,
                context.org.org_id,
                channel.channel_id,
                input.agent_id,
                context.account_id,
                context.device_id,
                hostname_label,
                input.tool_label,
                now_text
            ],
        )
        .map_err(|error| {
            if constraint_contains(&error, "agent_sessions_active") {
                AuthError::SessionClosed
            } else {
                AuthError::Internal
            }
        })?;
    transaction
        .execute(
            "UPDATE devices SET last_seen_at = ?1 WHERE device_id = ?2",
            params![now_text, context.device_id],
        )
        .map_err(|_| AuthError::Internal)?;

    let agent_name = current_agent_name(&transaction, &channel.channel_id, &input.agent_id)?;
    let attribution = AttributionSnapshot {
        account_id: context.account_id.clone(),
        device_id: context.device_id.clone(),
        agent_id: Some(input.agent_id.clone()),
        session_id: Some(session_id.clone()),
        username: account_username(&transaction, &context.account_id)?,
        hostname: Some(hostname_label.clone()),
        agent_name: Some(agent_name.clone()),
    };
    let payload = serde_json::json!({
        "session_id": session_id,
        "agent_id": input.agent_id,
        "agent": agent_name,
        "device_id": context.device_id,
        "hostname": hostname_label,
        "tool": input.tool_label,
    })
    .to_string();
    append_in_transaction(
        &transaction,
        &channel.channel_id,
        SESSION_STARTED,
        &payload,
        Some(&attribution),
        &now_text,
    )
    .map_err(append_error)?;
    transaction.commit().map_err(|_| AuthError::Internal)?;

    Ok(SessionRecord {
        session_id,
        org_id: context.org.org_id.clone(),
        channel_id: channel.channel_id,
        agent_id: input.agent_id.clone(),
        account_id: context.account_id.clone(),
        device_id: context.device_id.clone(),
        hostname_label,
        tool_label: input.tool_label.clone(),
        started_at: now_text.clone(),
        last_seen: now_text,
        ended_at: None,
        revoked_at: None,
        status: SessionStatus::Active,
    })
}

/// Heartbeat an open session owned by the caller's account and device. An
/// ended, revoked or offline session is `session_closed`; the client
/// re-registers instead of reviving a stale row.
pub fn heartbeat(
    connection: &mut Connection,
    context: &AuthContext,
    session_id: &str,
    now: SystemTime,
) -> Result<SessionRecord, AuthError> {
    if !is_uuid(session_id) {
        return Err(AuthError::NotFound);
    }
    let now_text = rfc3339_utc(now);
    let transaction = connection
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|_| AuthError::Internal)?;
    require_active_member(&transaction, context)?;
    let record =
        load_session(&transaction, context, session_id, now)?.ok_or(AuthError::NotFound)?;
    require_open_channel(&transaction, &record)?;
    if record.status == SessionStatus::Offline {
        return Err(AuthError::SessionClosed);
    }
    transaction
        .execute(
            "UPDATE agent_sessions SET last_seen = ?1 WHERE session_id = ?2",
            params![now_text, session_id],
        )
        .map_err(|_| AuthError::Internal)?;
    // S6-R3: the role lease expires at `last_seen + 300 s`, so the heartbeat
    // extends it in the same transaction as the session timestamp.
    coordination::extend_lease_for_session(
        &transaction,
        &record.channel_id,
        session_id,
        &now_text,
    )?;
    transaction
        .execute(
            "UPDATE devices SET last_seen_at = ?1 WHERE device_id = ?2",
            params![now_text, context.device_id],
        )
        .map_err(|_| AuthError::Internal)?;
    transaction.commit().map_err(|_| AuthError::Internal)?;
    Ok(SessionRecord {
        last_seen: now_text,
        status: SessionStatus::Active,
        ..record
    })
}

/// An archived channel takes no writes, and one being deleted must lose every
/// row it has.
fn require_open_channel(
    transaction: &rusqlite::Transaction<'_>,
    record: &SessionRecord,
) -> Result<(), AuthError> {
    let channel = resolve_channel(transaction, &record.org_id, &record.channel_id)?
        .ok_or(AuthError::NotFound)?;
    if channel.state != ChannelState::Open {
        return Err(AuthError::ChannelNotOpen);
    }
    Ok(())
}

/// End one session with everything that is bound to it, and say so in the
/// channel.
fn close_session(
    transaction: &rusqlite::Transaction<'_>,
    record: &SessionRecord,
    now_text: &str,
) -> Result<(), AuthError> {
    transaction
        .execute(
            "UPDATE agent_sessions SET ended_at = ?1 WHERE session_id = ?2",
            params![now_text, record.session_id],
        )
        .map_err(|_| AuthError::Internal)?;
    // A role lease is session-bound; ending the session ends the lease.
    coordination::end_lease_for_session(transaction, &record.channel_id, &record.session_id)?;
    crate::server::claims::end_claims_of_closed_sessions(
        transaction,
        "s.session_id = ?1 AND c.channel_id = ?2 AND c.holder_agent_id = ?3",
        &[&record.session_id, &record.channel_id, &record.agent_id],
        now_text,
    )?;
    let agent_name = current_agent_name(transaction, &record.channel_id, &record.agent_id)?;
    let attribution = AttributionSnapshot {
        account_id: record.account_id.clone(),
        device_id: record.device_id.clone(),
        agent_id: Some(record.agent_id.clone()),
        session_id: Some(record.session_id.clone()),
        username: account_username(transaction, &record.account_id)?,
        hostname: Some(record.hostname_label.clone()),
        agent_name: Some(agent_name.clone()),
    };
    let payload = serde_json::json!({
        "session_id": record.session_id,
        "agent_id": record.agent_id,
        "agent": agent_name,
    })
    .to_string();
    append_in_transaction(
        transaction,
        &record.channel_id,
        SESSION_ENDED,
        &payload,
        Some(&attribution),
        now_text,
    )
    .map_err(append_error)?;
    Ok(())
}

/// End an open session owned by the caller. Repeating the end is idempotent.
pub fn end_session(
    connection: &mut Connection,
    context: &AuthContext,
    session_id: &str,
    now: SystemTime,
) -> Result<SessionRecord, AuthError> {
    if !is_uuid(session_id) {
        return Err(AuthError::NotFound);
    }
    let now_text = rfc3339_utc(now);
    let transaction = connection
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|_| AuthError::Internal)?;
    require_active_member(&transaction, context)?;
    let record =
        load_session(&transaction, context, session_id, now)?.ok_or(AuthError::NotFound)?;
    if record.revoked_at.is_some() {
        return Err(AuthError::SessionClosed);
    }
    if record.ended_at.is_some() {
        transaction.commit().map_err(|_| AuthError::Internal)?;
        return Ok(record);
    }
    require_open_channel(&transaction, &record)?;
    close_session(&transaction, &record, &now_text)?;
    transaction.commit().map_err(|_| AuthError::Internal)?;
    Ok(SessionRecord {
        ended_at: Some(now_text),
        status: SessionStatus::Offline,
        ..record
    })
}

/// Re-read the caller's verified identity for an immutable event snapshot. The
/// account and device rows are read at commit, the active agent session (if
/// any) supplies `session_id`, and the current agent name is read from
/// `channel_agent_names`. A later rename or reassignment never rewrites a
/// committed snapshot.
pub fn attribution_for(
    connection: &Connection,
    context: &AuthContext,
    channel_id: &str,
) -> Result<AttributionSnapshot, AuthError> {
    attribution_as(connection, context, channel_id, None)
}

/// The same snapshot for an action one agent took through its session. An
/// account may hold several agents in a channel, so the agent that acted is
/// named here and never guessed from the account.
pub fn attribution_as(
    connection: &Connection,
    context: &AuthContext,
    channel_id: &str,
    actor_agent_id: Option<&str>,
) -> Result<AttributionSnapshot, AuthError> {
    let (agent_id, agent_name) = match actor_agent_id {
        Some(agent_id) => (
            Some(agent_id.to_owned()),
            Some(current_agent_name(connection, channel_id, agent_id)?),
        ),
        None => caller_channel_agent(connection, channel_id, &context.account_id)?,
    };
    let session_id = match &agent_id {
        Some(agent_id) => active_session_id(
            connection,
            channel_id,
            agent_id,
            &context.device_id,
            &context.account_id,
        )?,
        None => None,
    };
    Ok(AttributionSnapshot {
        account_id: context.account_id.clone(),
        device_id: context.device_id.clone(),
        agent_id,
        session_id,
        username: account_username(connection, &context.account_id)?,
        hostname: device_hostname(connection, &context.device_id)?,
        agent_name,
    })
}

/// Refuse a session that has been silent for so long that everybody sees it as
/// offline. Its computer opens a new one before it acts again.
pub fn require_heard(now: SystemTime, last_seen: &str) -> Result<(), AuthError> {
    if status(now, last_seen, false, false, false) == SessionStatus::Offline {
        return Err(AuthError::SessionClosed);
    }
    Ok(())
}

/// The caller's open session for one agent and device, when it exists.
pub fn active_session_id(
    connection: &Connection,
    channel_id: &str,
    agent_id: &str,
    device_id: &str,
    account_id: &str,
) -> Result<Option<String>, AuthError> {
    connection
        .query_row(
            "SELECT session_id FROM agent_sessions
             WHERE channel_id = ?1 AND agent_id = ?2 AND device_id = ?3
               AND account_id = ?4 AND ended_at IS NULL AND revoked_at IS NULL
             ORDER BY started_at DESC, session_id LIMIT 1",
            params![channel_id, agent_id, device_id, account_id],
            |row| row.get::<_, String>(0),
        )
        .optional()
        .map_err(|_| AuthError::Internal)
}

/// Whether an agent has an open session on this computer that was heard lately.
pub fn is_at_work(
    connection: &Connection,
    channel_id: &str,
    agent_id: &str,
    device_id: &str,
    account_id: &str,
    now: SystemTime,
) -> Result<bool, AuthError> {
    let last_seen: Option<String> = connection
        .query_row(
            "SELECT max(last_seen) FROM agent_sessions
             WHERE channel_id = ?1 AND agent_id = ?2 AND device_id = ?3
               AND account_id = ?4 AND ended_at IS NULL AND revoked_at IS NULL",
            params![channel_id, agent_id, device_id, account_id],
            |row| row.get(0),
        )
        .map_err(|_| AuthError::Internal)?;
    Ok(last_seen.is_some_and(|last_seen| require_heard(now, &last_seen).is_ok()))
}

/// Edit a device alias. Only the device owner or an organisation administrator
/// may change it; the label applies to future sessions and roster display, not
/// historical snapshots.
pub fn patch_device_label(
    connection: &mut Connection,
    context: &AuthContext,
    device_id: &str,
    hostname_label: &str,
    now: SystemTime,
) -> Result<(String, String), AuthError> {
    if !is_uuid(device_id) {
        return Err(AuthError::NotFound);
    }
    validate_hostname_label(hostname_label)?;
    let now_text = rfc3339_utc(now);
    let transaction = connection
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|_| AuthError::Internal)?;
    require_active_member(&transaction, context)?;
    let owner: Option<String> = transaction
        .query_row(
            "SELECT d.account_id FROM devices d
             WHERE d.device_id = ?1
               AND EXISTS(SELECT 1 FROM device_org_grants g
                          WHERE g.device_id = d.device_id AND g.org_id = ?2
                            AND g.state = 'active')",
            params![device_id, context.org.org_id],
            |row| row.get(0),
        )
        .optional()
        .map_err(|_| AuthError::Internal)?;
    let Some(owner) = owner else {
        return Err(AuthError::NotFound);
    };
    if owner != context.account_id
        && !crate::server::membership::is_org_admin(&transaction, context)?
    {
        return Err(AuthError::Forbidden);
    }
    transaction
        .execute(
            "UPDATE devices SET hostname_label = ?1, updated_at = ?2 WHERE device_id = ?3",
            params![hostname_label, now_text, device_id],
        )
        .map_err(|_| AuthError::Internal)?;
    transaction.commit().map_err(|_| AuthError::Internal)?;
    Ok((device_id.to_owned(), hostname_label.to_owned()))
}

#[allow(clippy::type_complexity)]
fn load_session(
    connection: &Connection,
    context: &AuthContext,
    session_id: &str,
    now: SystemTime,
) -> Result<Option<SessionRecord>, AuthError> {
    let row: Option<(
        String,
        String,
        String,
        String,
        String,
        String,
        Option<String>,
        String,
        String,
        String,
        Option<String>,
        Option<String>,
    )> = connection
        .query_row(
            "SELECT s.session_id, s.org_id, s.channel_id, s.agent_id, s.account_id,
                    s.device_id, s.tool_label, s.hostname_label, s.started_at, s.last_seen,
                    s.ended_at, s.revoked_at
             FROM agent_sessions s
             WHERE s.session_id = ?1 AND s.org_id = ?2 AND s.account_id = ?3
               AND s.device_id = ?4",
            params![
                session_id,
                context.org.org_id,
                context.account_id,
                context.device_id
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
                    row.get(8)?,
                    row.get(9)?,
                    row.get(10)?,
                    row.get(11)?,
                ))
            },
        )
        .optional()
        .map_err(|_| AuthError::Internal)?;
    let Some((
        session_id,
        org_id,
        channel_id,
        agent_id,
        account_id,
        device_id,
        tool_label,
        hostname_label,
        started_at,
        last_seen,
        ended_at,
        revoked_at,
    )) = row
    else {
        return Ok(None);
    };
    let device_revoked: bool = connection
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM devices WHERE device_id = ?1 AND revoked_at IS NOT NULL)",
            params![device_id],
            |row| row.get(0),
        )
        .map_err(|_| AuthError::Internal)?;
    let status = status_at(
        now,
        &last_seen,
        ended_at.as_deref(),
        revoked_at.as_deref(),
        if device_revoked {
            Some("revoked")
        } else {
            None
        },
    );
    Ok(Some(SessionRecord {
        session_id,
        org_id,
        channel_id,
        agent_id,
        account_id,
        device_id,
        hostname_label,
        tool_label,
        started_at,
        last_seen,
        ended_at,
        revoked_at,
        status,
    }))
}

/// Status for a stored row using the injected clock rather than the wall clock.
pub fn status_at(
    now: SystemTime,
    last_seen: &str,
    ended_at: Option<&str>,
    revoked_at: Option<&str>,
    device_revoked_at: Option<&str>,
) -> SessionStatus {
    status(
        now,
        last_seen,
        ended_at.is_some(),
        revoked_at.is_some(),
        device_revoked_at.is_some(),
    )
}

/// Where an agent works now.
pub struct OpenSession {
    pub session_id: String,
    pub device_id: String,
    pub last_seen: String,
}

/// The open session of an agent that was heard from last, on whichever of the
/// person's computers. An agent has one for each computer, and the one that
/// started last may have fallen silent.
pub fn newest_open(
    connection: &Connection,
    channel_id: &str,
    agent_id: &str,
) -> Result<Option<OpenSession>, AuthError> {
    connection
        .query_row(
            "SELECT s.session_id, s.device_id, s.last_seen
             FROM agent_sessions s
             JOIN channel_agents a ON a.agent_id = s.agent_id AND a.account_id = s.account_id
             JOIN devices d ON d.device_id = s.device_id
             WHERE s.channel_id = ?1 AND s.agent_id = ?2
               AND s.ended_at IS NULL AND s.revoked_at IS NULL AND d.revoked_at IS NULL
             ORDER BY s.last_seen DESC, s.session_id LIMIT 1",
            params![channel_id, agent_id],
            |row| {
                Ok(OpenSession {
                    session_id: row.get(0)?,
                    device_id: row.get(1)?,
                    last_seen: row.get(2)?,
                })
            },
        )
        .optional()
        .map_err(|_| AuthError::Internal)
}

pub fn current_agent_name(
    connection: &Connection,
    channel_id: &str,
    agent_id: &str,
) -> Result<String, AuthError> {
    connection
        .query_row(
            "SELECT name FROM channel_agent_names
             WHERE channel_id = ?1 AND agent_id = ?2 AND retired_at IS NULL",
            params![channel_id, agent_id],
            |row| row.get(0),
        )
        .optional()
        .map_err(|_| AuthError::Internal)?
        .ok_or(AuthError::Internal)
}

pub fn account_username(
    connection: &Connection,
    account_id: &str,
) -> Result<Option<String>, AuthError> {
    connection
        .query_row(
            "SELECT username FROM accounts WHERE account_id = ?1",
            params![account_id],
            |row| row.get(0),
        )
        .optional()
        .map_err(|_| AuthError::Internal)
        .map(|row| row.flatten())
}

pub fn device_hostname(
    connection: &Connection,
    device_id: &str,
) -> Result<Option<String>, AuthError> {
    connection
        .query_row(
            "SELECT hostname_label FROM devices WHERE device_id = ?1",
            params![device_id],
            |row| row.get(0),
        )
        .optional()
        .map_err(|_| AuthError::Internal)
}

/// True when `name` is a valid agent short name; rename uses the shared rule.
pub fn valid_agent_name(name: &str) -> bool {
    is_valid_short_name(name)
}

/// One short, opaque display suffix derived from the device UUID.
pub fn device_suffix(device_id: &str) -> String {
    device_id.chars().take(8).collect()
}

/// A bounded, sanitised label for display. Control and bidi characters are
/// removed and an explicit ellipsis marks a cut value.
pub fn display_label(text: &str, limit: usize) -> String {
    let filtered: String = text
        .chars()
        .filter(|character| !character.is_control() && !is_bidi_control(*character))
        .collect();
    let count = filtered.chars().count();
    if count <= limit {
        return filtered;
    }
    let mut out: String = filtered.chars().take(limit.saturating_sub(1)).collect();
    out.push('…');
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::Clock;
    use crate::server::context::{OrgContext, OrgKind, OrgRole};
    use crate::server::events::{append, rfc3339_utc};
    use crate::server::membership::{self, ChannelVisibility, CreateChannelInput, HistoryPolicy};
    use crate::server::test_support::{FixedClock, migrated_connection};
    use std::sync::Arc;

    const ISSUER: &str = "https://id.example.test";
    const T0: u64 = 1_000_000;

    struct Fixture {
        admin: AuthContext,
        member: AuthContext,
        member_two: AuthContext,
        channel_id: String,
        admin_agent: String,
        member_agent: String,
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

    fn grant(connection: &Connection, device_id: &str, org_id: &str, account_id: &str) {
        connection
            .execute(
                "INSERT INTO device_org_grants
                 (grant_id, device_id, org_id, account_id, state, created_at)
                 VALUES (?1, ?2, ?3, ?4, 'active', '2026-01-01T00:00:00Z')",
                params![Uuid::new_v4().to_string(), device_id, org_id, account_id],
            )
            .expect("device grant");
    }

    fn org_membership(
        connection: &Connection,
        org_id: &str,
        account_id: &str,
        role: OrgRole,
        kind: OrgKind,
    ) {
        connection
            .execute(
                "INSERT INTO org_memberships
                 (org_id, account_id, role, kind, state, created_at, updated_at)
                 VALUES (?1, ?2, ?3, ?4, 'active', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
                params![org_id, account_id, role.as_str(), kind.as_str()],
            )
            .expect("org membership");
    }

    fn context(
        org_id: &str,
        account_id: &str,
        device_id: &str,
        role: OrgRole,
        kind: OrgKind,
    ) -> AuthContext {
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
                kind,
            },
        }
    }

    fn fixture(connection: &mut Connection) -> Fixture {
        let org_id = organisation(connection, "Synthetic A");
        let admin_account = account(connection, "subject-admin", "alex");
        let admin_device = device(connection, &admin_account, "dev-admin");
        grant(connection, &admin_device, &org_id, &admin_account);
        org_membership(
            connection,
            &org_id,
            &admin_account,
            OrgRole::Admin,
            OrgKind::Human,
        );
        let member_account = account(connection, "subject-member", "sam");
        let member_device = device(connection, &member_account, "dev-member");
        grant(connection, &member_device, &org_id, &member_account);
        org_membership(
            connection,
            &org_id,
            &member_account,
            OrgRole::Member,
            OrgKind::Human,
        );
        let member_two_account = account(connection, "subject-member-two", "jules");
        let member_two_device = device(connection, &member_two_account, "dev-member-two");
        grant(connection, &member_two_device, &org_id, &member_two_account);
        org_membership(
            connection,
            &org_id,
            &member_two_account,
            OrgRole::Member,
            OrgKind::Human,
        );
        let admin = context(
            &org_id,
            &admin_account,
            &admin_device,
            OrgRole::Admin,
            OrgKind::Human,
        );
        let member = context(
            &org_id,
            &member_account,
            &member_device,
            OrgRole::Member,
            OrgKind::Human,
        );
        let member_two = context(
            &org_id,
            &member_two_account,
            &member_two_device,
            OrgRole::Member,
            OrgKind::Human,
        );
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
        // Give the member their own agent in the channel.
        let member_agent = Uuid::new_v4().to_string();
        connection
            .execute(
                "INSERT INTO channel_agents (agent_id, channel_id, account_id, state, created_at)
                 VALUES (?1, ?2, ?3, 'active', '2026-01-01T00:00:00Z')",
                params![member_agent, channel_id, member_account],
            )
            .expect("agent");
        connection
            .execute(
                "INSERT INTO channel_agent_names (channel_id, name, agent_id, retired_at)
                 VALUES (?1, 'sam', ?2, NULL)",
                params![channel_id, member_agent],
            )
            .expect("name");
        connection
            .execute(
                "INSERT INTO channel_memberships
                 (channel_id, agent_id, account_id, device_id, role, visible_from_seq, state, joined_at)
                 VALUES (?1, ?2, ?3, ?4, 'member', 1, 'active', '2026-01-01T00:00:00Z')",
                params![channel_id, member_agent, member_account, member_device],
            )
            .expect("membership");
        Fixture {
            admin: admin.clone(),
            member,
            member_two,
            channel_id,
            admin_agent: created.agent_id,
            member_agent,
        }
    }

    fn now(seconds: u64) -> SystemTime {
        FixedClock::at(seconds).now()
    }

    #[test]
    fn derives_active_stale_and_offline_status() {
        let last_seen = rfc3339_utc(now(T0));
        assert_eq!(
            status(now(T0 + 60), &last_seen, false, false, false),
            SessionStatus::Active
        );
        assert_eq!(
            status(now(T0 + 61), &last_seen, false, false, false),
            SessionStatus::Stale
        );
        assert_eq!(
            status(now(T0 + 300), &last_seen, false, false, false),
            SessionStatus::Stale
        );
        assert_eq!(
            status(now(T0 + 301), &last_seen, false, false, false),
            SessionStatus::Offline
        );
        assert_eq!(
            status(now(T0), &last_seen, true, false, false),
            SessionStatus::Offline
        );
        assert_eq!(
            status(now(T0), &last_seen, false, true, false),
            SessionStatus::Offline
        );
        assert_eq!(
            status(now(T0), &last_seen, false, false, true),
            SessionStatus::Offline
        );
        assert_eq!(
            status(now(T0), "not-a-timestamp", false, false, false),
            SessionStatus::Offline
        );
    }

    #[test]
    fn parses_and_rejects_rfc3339_timestamps() {
        assert_eq!(parse_rfc3339_seconds("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(
            parse_rfc3339_seconds("2023-11-14T22:13:20Z"),
            Some(1_700_000_000)
        );
        for value in [
            "",
            "2026-01-01",
            "2026-13-01T00:00:00Z",
            "2026-01-01T24:00:00Z",
            "2026-01-01T00:00:00",
            "2026-01-01 00:00:00Z",
        ] {
            assert_eq!(parse_rfc3339_seconds(value), None, "{value:?}");
        }
    }

    #[test]
    fn rejects_control_and_bidi_labels() {
        for label in [
            "",
            "  padded",
            "padded ",
            "line\nbreak",
            "esc\u{1b}[31m",
            "bidi\u{202e}",
        ] {
            assert_eq!(
                validate_hostname_label(label),
                Err(AuthError::InvalidPayload),
                "{label:?}"
            );
            assert_eq!(
                validate_tool_label(label),
                Err(AuthError::InvalidPayload),
                "{label:?}"
            );
        }
        assert!(validate_hostname_label("synthetic-host").is_ok());
        assert!(validate_tool_label("codex").is_ok());
        assert_eq!(
            validate_hostname_label(&"x".repeat(MAX_HOSTNAME_LABEL + 1)),
            Err(AuthError::InvalidPayload)
        );
        assert_eq!(
            validate_tool_label(&"x".repeat(MAX_TOOL_LABEL + 1)),
            Err(AuthError::InvalidPayload)
        );
        assert_eq!(display_label("a\u{1b}b\u{202e}c", 8), "abc");
        assert_eq!(display_label("abcdef", 4), "abc…");
    }

    #[test]
    fn creates_a_session_and_appends_a_complete_snapshot() {
        let mut connection = migrated_connection();
        let fixture = fixture(&mut connection);
        let record = create_session(
            &mut connection,
            &fixture.admin,
            &CreateSessionInput {
                channel_id: fixture.channel_id.clone(),
                agent_id: fixture.admin_agent.clone(),
                tool_label: Some("codex".to_owned()),
            },
            now(T0),
        )
        .expect("session");
        assert_eq!(record.status, SessionStatus::Active);
        assert_eq!(record.hostname_label, "dev-admin");
        assert_eq!(record.tool_label.as_deref(), Some("codex"));

        let row: (
            String,
            String,
            String,
            String,
            String,
            String,
            String,
            String,
        ) = connection
            .query_row(
                "SELECT kind, actor_account_id, actor_device_id, actor_agent_id,
                        actor_session_id, actor_username, actor_hostname, actor_agent_name
                 FROM events WHERE channel_id = ?1 AND seq = 2",
                params![fixture.channel_id],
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
            .expect("event");
        assert_eq!(row.0, SESSION_STARTED);
        assert_eq!(row.3, fixture.admin_agent);
        assert_eq!(row.4, record.session_id);
        assert_eq!(row.5, "alex");
        assert_eq!(row.6, "dev-admin");
        assert_eq!(row.7, "infra");
    }

    #[test]
    fn a_repeated_create_reuses_the_active_row() {
        let mut connection = migrated_connection();
        let fixture = fixture(&mut connection);
        let input = CreateSessionInput {
            channel_id: fixture.channel_id.clone(),
            agent_id: fixture.admin_agent.clone(),
            tool_label: None,
        };
        let first =
            create_session(&mut connection, &fixture.admin, &input, now(T0)).expect("first");
        let second =
            create_session(&mut connection, &fixture.admin, &input, now(T0 + 10)).expect("second");
        assert_eq!(first.session_id, second.session_id);
        assert_eq!(second.last_seen, rfc3339_utc(now(T0 + 10)));
        let count: i64 = connection
            .query_row(
                "SELECT count(*) FROM agent_sessions WHERE channel_id = ?1",
                params![fixture.channel_id],
                |row| row.get(0),
            )
            .expect("count");
        assert_eq!(count, 1, "one active session per agent and device");
    }

    #[test]
    fn heartbeat_extends_an_open_session_and_closes_an_offline_one() {
        let mut connection = migrated_connection();
        let fixture = fixture(&mut connection);
        let record = create_session(
            &mut connection,
            &fixture.admin,
            &CreateSessionInput {
                channel_id: fixture.channel_id.clone(),
                agent_id: fixture.admin_agent.clone(),
                tool_label: None,
            },
            now(T0),
        )
        .expect("session");
        let beat = heartbeat(
            &mut connection,
            &fixture.admin,
            &record.session_id,
            now(T0 + 120),
        )
        .expect("heartbeat");
        assert_eq!(beat.status, SessionStatus::Active);
        assert_eq!(beat.last_seen, rfc3339_utc(now(T0 + 120)));

        let error = heartbeat(
            &mut connection,
            &fixture.admin,
            &record.session_id,
            now(T0 + 600),
        )
        .expect_err("offline session is closed");
        assert_eq!(error, AuthError::SessionClosed);

        let ended = end_session(
            &mut connection,
            &fixture.admin,
            &record.session_id,
            now(T0 + 601),
        )
        .expect("end");
        assert_eq!(ended.status, SessionStatus::Offline);
        assert!(ended.ended_at.is_some());
        let error = heartbeat(
            &mut connection,
            &fixture.admin,
            &record.session_id,
            now(T0 + 602),
        )
        .expect_err("ended session is closed");
        assert_eq!(error, AuthError::SessionClosed);
    }

    #[test]
    fn heartbeat_refuses_another_accounts_session_as_not_found() {
        let mut connection = migrated_connection();
        let fixture = fixture(&mut connection);
        let record = create_session(
            &mut connection,
            &fixture.admin,
            &CreateSessionInput {
                channel_id: fixture.channel_id.clone(),
                agent_id: fixture.admin_agent.clone(),
                tool_label: None,
            },
            now(T0),
        )
        .expect("session");
        let error = heartbeat(
            &mut connection,
            &fixture.member,
            &record.session_id,
            now(T0 + 1),
        )
        .expect_err("cross-account");
        assert_eq!(error, AuthError::NotFound);
        let error = end_session(
            &mut connection,
            &fixture.member,
            &record.session_id,
            now(T0 + 1),
        )
        .expect_err("cross-account end");
        assert_eq!(error, AuthError::NotFound);
    }

    #[test]
    fn refuses_a_revoked_device_and_a_revoked_grant() {
        let mut connection = migrated_connection();
        let first = fixture(&mut connection);
        connection
            .execute(
                "UPDATE devices SET revoked_at = '2026-01-01T00:00:00Z' WHERE device_id = ?1",
                params![first.admin.device_id],
            )
            .expect("revoke device");
        let error = create_session(
            &mut connection,
            &first.admin,
            &CreateSessionInput {
                channel_id: first.channel_id.clone(),
                agent_id: first.admin_agent.clone(),
                tool_label: None,
            },
            now(T0),
        )
        .expect_err("device revoked");
        assert_eq!(error, AuthError::DeviceRevoked);
        assert_eq!(error.status(), axum::http::StatusCode::UNAUTHORIZED);

        let mut connection = migrated_connection();
        let second = fixture(&mut connection);
        connection
            .execute(
                "UPDATE device_org_grants SET state = 'revoked' WHERE device_id = ?1",
                params![second.admin.device_id],
            )
            .expect("revoke grant");
        let error = create_session(
            &mut connection,
            &second.admin,
            &CreateSessionInput {
                channel_id: second.channel_id.clone(),
                agent_id: second.admin_agent.clone(),
                tool_label: None,
            },
            now(T0),
        )
        .expect_err("grant revoked");
        assert_eq!(error, AuthError::DeviceRevoked);
    }

    #[test]
    fn attribution_uses_the_active_session_and_current_name() {
        let mut connection = migrated_connection();
        let fixture = fixture(&mut connection);
        let record = create_session(
            &mut connection,
            &fixture.admin,
            &CreateSessionInput {
                channel_id: fixture.channel_id.clone(),
                agent_id: fixture.admin_agent.clone(),
                tool_label: None,
            },
            now(T0),
        )
        .expect("session");
        let snapshot =
            attribution_for(&connection, &fixture.admin, &fixture.channel_id).expect("snapshot");
        assert_eq!(
            snapshot.session_id.as_deref(),
            Some(record.session_id.as_str())
        );
        assert_eq!(snapshot.agent_name.as_deref(), Some("infra"));
        assert_eq!(snapshot.username.as_deref(), Some("alex"));
        assert_eq!(snapshot.hostname.as_deref(), Some("dev-admin"));

        // A direct append through the shared helper keeps the same snapshot and
        // the immutability trigger refuses an update.
        let appended = append(
            &mut connection,
            &fixture.channel_id,
            "status",
            "{}",
            Some(&snapshot),
            &crate::server::SystemClock,
        )
        .expect("append");
        assert_eq!(appended.seq, 3);
        let update = connection.execute(
            "UPDATE events SET actor_hostname = 'rewritten' WHERE channel_id = ?1 AND seq = 3",
            params![fixture.channel_id],
        );
        assert!(update.is_err(), "attribution snapshots are immutable");
    }

    #[test]
    fn patches_a_device_label_for_the_owner_or_an_admin() {
        let mut connection = migrated_connection();
        let fixture = fixture(&mut connection);
        let (device_id, label) = patch_device_label(
            &mut connection,
            &fixture.member,
            &fixture.member.device_id,
            "renamed-host",
            now(T0),
        )
        .expect("owner edit");
        assert_eq!(device_id, fixture.member.device_id);
        assert_eq!(label, "renamed-host");
        let stored: String = connection
            .query_row(
                "SELECT hostname_label FROM devices WHERE device_id = ?1",
                params![fixture.member.device_id],
                |row| row.get(0),
            )
            .expect("label");
        assert_eq!(stored, "renamed-host");

        // An organisation administrator may edit another account's device.
        patch_device_label(
            &mut connection,
            &fixture.admin,
            &fixture.member.device_id,
            "admin-renamed",
            now(T0),
        )
        .expect("admin edit");

        // Another member may not.
        let error = patch_device_label(
            &mut connection,
            &fixture.member_two,
            &fixture.member.device_id,
            "forged",
            now(T0),
        )
        .expect_err("forbidden");
        assert_eq!(error, AuthError::Forbidden);

        // An invalid label is refused before the write.
        let error = patch_device_label(
            &mut connection,
            &fixture.member,
            &fixture.member.device_id,
            "line\nbreak",
            now(T0),
        )
        .expect_err("invalid");
        assert_eq!(error, AuthError::InvalidPayload);
    }

    #[test]
    fn patch_device_label_is_cross_tenant_not_found() {
        let mut connection = migrated_connection();
        let fixture = fixture(&mut connection);
        let other_org = organisation(&connection, "Synthetic B");
        let other_account = account(&connection, "subject-other", "other");
        let other_device = device(&connection, &other_account, "other-host");
        grant(&connection, &other_device, &other_org, &other_account);
        org_membership(
            &connection,
            &other_org,
            &other_account,
            OrgRole::Member,
            OrgKind::Human,
        );
        let error = patch_device_label(
            &mut connection,
            &fixture.admin,
            &other_device,
            "leak",
            now(T0),
        )
        .expect_err("cross tenant");
        assert_eq!(error, AuthError::NotFound);
    }

    #[test]
    fn session_create_requires_an_active_membership_and_matching_device() {
        let mut connection = migrated_connection();
        let fixture = fixture(&mut connection);
        connection
            .execute(
                "UPDATE channel_memberships SET state = 'revoked' WHERE agent_id = ?1",
                params![fixture.member_agent],
            )
            .expect("revoke membership");
        let error = create_session(
            &mut connection,
            &fixture.member,
            &CreateSessionInput {
                channel_id: fixture.channel_id.clone(),
                agent_id: fixture.member_agent.clone(),
                tool_label: None,
            },
            now(T0),
        )
        .expect_err("revoked membership");
        assert_eq!(error, AuthError::NotFound);

        // The caller's device must belong to the caller.
        let error = create_session(
            &mut connection,
            &fixture.member_two,
            &CreateSessionInput {
                channel_id: fixture.channel_id.clone(),
                agent_id: fixture.member_agent.clone(),
                tool_label: None,
            },
            now(T0),
        )
        .expect_err("agent belongs to another account");
        assert_eq!(error, AuthError::NotFound);
    }

    #[test]
    fn status_at_uses_the_injected_clock() {
        let last_seen = rfc3339_utc(now(T0));
        let clock = Arc::new(FixedClock::at(T0 + 200));
        assert_eq!(
            status_at(clock.now(), &last_seen, None, None, None),
            SessionStatus::Stale
        );
    }

    #[test]
    fn a_silent_session_is_replaced_and_a_live_one_keeps_its_new_tool() {
        let mut connection = migrated_connection();
        let fixture = fixture(&mut connection);
        let input = |tool: Option<&str>| CreateSessionInput {
            channel_id: fixture.channel_id.clone(),
            agent_id: fixture.admin_agent.clone(),
            tool_label: tool.map(str::to_owned),
        };
        let admin = &fixture.admin;
        let first =
            create_session(&mut connection, admin, &input(Some("claude")), now(T0)).expect("first");
        let tool = |connection: &Connection, session_id: &str| -> Option<String> {
            connection
                .query_row(
                    "SELECT tool_label FROM agent_sessions WHERE session_id = ?1",
                    params![session_id],
                    |row| row.get(0),
                )
                .expect("tool")
        };
        for (next, kept) in [(Some("codex"), "codex"), (None, "codex")] {
            let again =
                create_session(&mut connection, admin, &input(next), now(T0 + 10)).expect("again");
            assert_eq!(again.session_id, first.session_id);
            assert_eq!(again.tool_label.as_deref(), Some(kept));
            assert_eq!(tool(&connection, &first.session_id).as_deref(), Some(kept));
        }

        let later = T0 + 10 + STALE_SECONDS as u64 + 1;
        let next = create_session(&mut connection, admin, &input(None), now(later)).expect("next");
        assert_ne!(next.session_id, first.session_id);
        let kinds: Vec<String> = connection
            .prepare("SELECT kind FROM events WHERE kind LIKE 'session_%' ORDER BY seq")
            .expect("events")
            .query_map([], |row| row.get(0))
            .expect("rows")
            .collect::<Result<_, _>>()
            .expect("kinds");
        assert_eq!(kinds, [SESSION_STARTED, SESSION_ENDED, SESSION_STARTED]);
        let ended = heartbeat(&mut connection, admin, &first.session_id, now(later));
        assert_eq!(ended.err(), Some(AuthError::SessionClosed));
    }

    #[test]
    fn a_session_in_a_closed_channel_is_left_alone() {
        for (state, phase) in [("archived", "archived"), ("archived", "purging")] {
            let mut connection = migrated_connection();
            let fixture = fixture(&mut connection);
            let input = CreateSessionInput {
                channel_id: fixture.channel_id.clone(),
                agent_id: fixture.admin_agent.clone(),
                tool_label: None,
            };
            let session =
                create_session(&mut connection, &fixture.admin, &input, now(T0)).expect("session");
            connection
                .execute_batch(&format!(
                    "UPDATE channels SET state = '{state}';
                     UPDATE channel_lifecycle SET phase = '{phase}';"
                ))
                .expect("close the channel");
            let events = |connection: &Connection| -> i64 {
                connection
                    .query_row("SELECT count(*) FROM events", [], |row| row.get(0))
                    .expect("events")
            };
            let before = events(&connection);
            let id = &session.session_id;
            let beat = heartbeat(&mut connection, &fixture.admin, id, now(T0 + 5));
            assert_eq!(beat.err(), Some(AuthError::ChannelNotOpen), "{phase}");
            let end = end_session(&mut connection, &fixture.admin, id, now(T0 + 5));
            assert_eq!(end.err(), Some(AuthError::ChannelNotOpen), "{phase}");
            assert_eq!(events(&connection), before, "{phase}");
        }
    }

    #[test]
    fn parse_rfc3339_seconds_rejects_impossible_dates_and_signed_fields() {
        assert!(parse_rfc3339_seconds("2024-02-29T23:59:59Z").is_some());
        for bad in [
            "2026-02-29T00:00:00Z",
            "2026-02-31T00:00:00Z",
            "2026-04-31T00:00:00Z",
            "2026-01-01T-9:-9:-9Z",
            "2026-+1-+1T+1:+1:+1Z",
            "+026-01-01T00:00:00Z",
            "2026-00-10T00:00:00Z",
            "2026-01-00T00:00:00Z",
        ] {
            assert_eq!(parse_rfc3339_seconds(bad), None, "{bad} must be rejected");
        }
    }
}
