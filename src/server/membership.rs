//! Channels, agent names, memberships and invitation redemption (F-021).
//!
//! Every mutation runs in one `BEGIN IMMEDIATE` transaction through the single
//! writer thread. The organisation always comes from `AuthContext`; a channel
//! from another organisation is the uniform `not_found`. Name uniqueness is
//! enforced by database constraints (`channel_agent_names` primary key, the
//! partial unique channel name index and the partial pending-reservation
//! index), so a race has exactly one winner and losers get a stable 409.
//!
//! `visible_from_seq` is recorded per membership: `full` starts at 1 and
//! `from_join` starts at the `member_joined` event's own sequence. It is a
//! visibility rule, never a retention or deletion rule.

use crate::names::is_valid_short_name;
use crate::server::context::AuthContext;
use crate::server::error::AuthError;
use crate::server::events::{
    self, AttributionSnapshot, CHANNEL_CREATED, INVITATION_CREATED, MEMBER_JOINED,
    append_in_transaction, rfc3339_utc,
};
use crate::server::invitations::{self, INVITE_TTL_SECONDS};
use crate::server::is_uuid;
use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};
use sha2::{Digest, Sha256};
use std::time::{Duration, SystemTime};
use uuid::Uuid;

/// Simple operator bounds: channels per organisation and agents per channel.
pub const MAX_CHANNELS_PER_ORG: i64 = 200;
pub const MAX_AGENTS_PER_CHANNEL: i64 = 100;
/// So many agents may have been in one channel, those that left included.
const MAX_AGENTS_EVER: i64 = 10_000;
/// Display names are bounded Unicode and are never a path.
pub const MAX_DISPLAY_NAME_CHARS: usize = 128;
/// One bounded events page. Cursors and streaming are F-024.
pub const MAX_EVENT_PAGE: usize = 100;
/// Client operation IDs are opaque and bounded.
pub const MAX_OPERATION_ID: usize = 128;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChannelVisibility {
    Private,
    TeamOpen,
}

impl ChannelVisibility {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Private => "private",
            Self::TeamOpen => "team_open",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "private" => Some(Self::Private),
            "team_open" => Some(Self::TeamOpen),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HistoryPolicy {
    Full,
    FromJoin,
}

impl HistoryPolicy {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Full => "full",
            Self::FromJoin => "from_join",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "full" => Some(Self::Full),
            "from_join" => Some(Self::FromJoin),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChannelRole {
    Admin,
    Member,
}

impl ChannelRole {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Admin => "admin",
            Self::Member => "member",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "admin" => Some(Self::Admin),
            "member" => Some(Self::Member),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChannelState {
    Open,
    Archived,
}

impl ChannelState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::Archived => "archived",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "open" => Some(Self::Open),
            "archived" => Some(Self::Archived),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AgentState {
    Active,
    Retired,
}

impl AgentState {
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "active" => Some(Self::Active),
            "retired" => Some(Self::Retired),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InvitationState {
    Pending,
    Consumed,
    Expired,
    Revoked,
}

impl InvitationState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Consumed => "consumed",
            Self::Expired => "expired",
            Self::Revoked => "revoked",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "pending" => Some(Self::Pending),
            "consumed" => Some(Self::Consumed),
            "expired" => Some(Self::Expired),
            "revoked" => Some(Self::Revoked),
            _ => None,
        }
    }
}

/// One channel as the caller sees it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChannelAccess {
    pub channel_id: String,
    pub name: String,
    pub display_name: String,
    pub generation: i64,
    pub role: ChannelRole,
    pub visibility: ChannelVisibility,
    pub history_policy: HistoryPolicy,
    pub visible_from_seq: i64,
    pub state: ChannelState,
    /// F-040 lifecycle phase: open, archived or purging.
    pub phase: String,
    pub archived_at: Option<String>,
    pub restore_deadline: Option<String>,
}

/// The result of creating a channel, joining or redeeming an invitation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChannelMembershipResult {
    pub channel: ChannelAccess,
    pub agent_id: String,
    pub agent_name: String,
    /// True for an idempotent replay of an earlier successful mutation.
    pub replayed: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RosterEntry {
    pub agent_id: String,
    pub name: String,
    pub account_id: String,
    pub state: AgentState,
}

/// Invitation metadata. The secret and hash are never part of this record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InvitationMetadata {
    pub invite_id: String,
    pub intended_account_id: String,
    pub reserved_agent_name: String,
    pub state: InvitationState,
    pub expires_at: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChannelEvent {
    pub seq: i64,
    pub event_id: String,
    pub kind: String,
    pub payload: String,
    pub created_at: String,
    pub actor_account_id: Option<String>,
    pub actor_device_id: Option<String>,
    pub actor_agent_id: Option<String>,
    pub actor_session_id: Option<String>,
    pub actor_username: Option<String>,
    pub actor_hostname: Option<String>,
    pub actor_agent_name: Option<String>,
    /// The joined message for a `message_published` event (F-024).
    pub message: Option<MessageRecord>,
}

/// One message joined from server schema 006 for an events or snapshot page.
/// The attribution columns come from the immutable event snapshot so a client
/// can rebuild a repaired channel without losing the sender identity.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MessageRecord {
    /// The channel sequence of the `message_published` event.
    pub seq: i64,
    pub message_id: String,
    pub thread_id: String,
    pub parent_id: Option<String>,
    pub sender_agent_id: String,
    pub recipient_agent_id: Option<String>,
    pub sender: String,
    pub recipient: Option<String>,
    pub kind: String,
    pub requires_response: bool,
    pub subject: String,
    pub body: String,
    pub created_at: String,
    pub actor_account_id: Option<String>,
    pub actor_device_id: Option<String>,
    pub actor_agent_id: Option<String>,
    pub actor_session_id: Option<String>,
    pub actor_username: Option<String>,
    pub actor_hostname: Option<String>,
    pub actor_agent_name: Option<String>,
    /// The committed attachment manifest (F-029), in index order. Empty for a
    /// message without attachments.
    pub attachments: Vec<crate::server::uploads::AttachmentRecord>,
    /// True when the message was retired by a server trim (F-046). The record
    /// carries IDs, kind, timestamps and attribution only: no body, subject or
    /// attachment. A page never drops the sequence (S8-R8).
    pub retired: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CreateChannelInput {
    pub name: String,
    pub display_name: Option<String>,
    pub visibility: ChannelVisibility,
    pub history_policy: HistoryPolicy,
    pub agent_name: String,
    pub operation_id: Option<String>,
    /// Join the channel of this name when it exists and is open to the team.
    pub join_existing: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CreateInvitationInput {
    pub intended_account_id: String,
    pub agent_name: String,
}

#[derive(Clone, PartialEq, Eq)]
pub struct CreatedInvitation {
    pub invite_id: String,
    /// Returned exactly once; never stored, logged or returned again.
    pub invite: String,
    pub expires_at: String,
}

/// Debug output redacts the one-time invite string so an accidental log line
/// cannot carry the secret.
impl std::fmt::Debug for CreatedInvitation {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("CreatedInvitation")
            .field("invite_id", &self.invite_id)
            .field("invite", &"<redacted>")
            .field("expires_at", &self.expires_at)
            .finish()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JoinPreview {
    pub origin: String,
    pub org_id: String,
    pub org_name: String,
    pub channel_id: String,
    pub channel_name: String,
    pub display_name: String,
    pub inviter_account_id: String,
    pub offered_agent: String,
    pub history_policy: HistoryPolicy,
    pub visible_from_seq: i64,
    pub expires_at: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JoinChannelInput {
    pub agent_name: String,
}

pub(crate) struct ChannelRow {
    pub(crate) channel_id: String,
    pub(crate) name: String,
    pub(crate) display_name: String,
    pub(crate) visibility: ChannelVisibility,
    pub(crate) history_policy: HistoryPolicy,
    pub(crate) head_seq: i64,
    pub(crate) generation: i64,
    pub(crate) state: ChannelState,
    /// The lifecycle phase (`open` or `archived`), read through
    /// `channel_lifecycle` with the channel state as fallback (F-040).
    pub(crate) phase: String,
}

/// Column tuple selected by `resolve_channel`.
type ChannelRowValues = (
    String,
    String,
    String,
    String,
    String,
    i64,
    i64,
    String,
    String,
);
/// Column tuple selected by `load_channel_access`.
type AccessRowValues = (
    String,
    String,
    String,
    i64,
    String,
    String,
    String,
    i64,
    String,
    String,
    Option<String>,
    Option<String>,
);

pub(crate) struct MembershipRow {
    pub(crate) agent_id: String,
    pub(crate) role: ChannelRole,
    pub(crate) visible_from_seq: i64,
    pub(crate) state: String,
}

/// Validate the shared short-name rule and the optional display name and
/// operation ID. Called by the route parser and again inside the writer.
pub fn validate_create_input(input: &CreateChannelInput) -> Result<(), AuthError> {
    if !is_valid_short_name(&input.name) || !is_valid_short_name(&input.agent_name) {
        return Err(AuthError::InvalidName);
    }
    if let Some(display_name) = &input.display_name {
        validate_display_name(display_name)?;
    }
    if let Some(operation_id) = &input.operation_id
        && !valid_operation_id(operation_id)
    {
        return Err(AuthError::InvalidPayload);
    }
    Ok(())
}

/// Display names allow Unicode, reject controls and are bounded.
pub fn validate_display_name(display_name: &str) -> Result<(), AuthError> {
    let trimmed = display_name.trim();
    if trimmed.is_empty()
        || trimmed.chars().count() > MAX_DISPLAY_NAME_CHARS
        || trimmed.chars().any(char::is_control)
    {
        return Err(AuthError::InvalidPayload);
    }
    Ok(())
}

fn valid_operation_id(operation_id: &str) -> bool {
    !operation_id.is_empty()
        && operation_id.len() <= MAX_OPERATION_ID
        && !operation_id.chars().any(char::is_control)
}

/// Create a channel, its first agent and the creator's admin membership, and
/// append `channel_created` at sequence 1 in one transaction.
pub fn create_channel(
    connection: &mut Connection,
    context: &AuthContext,
    input: &CreateChannelInput,
    now: SystemTime,
) -> Result<ChannelMembershipResult, AuthError> {
    match insert_channel(connection, context, input, now) {
        Err(AuthError::ChannelExists) if input.join_existing => {
            let channel_id: String = connection
                .query_row(
                    "SELECT channel_id FROM channels WHERE org_id = ?1 AND name = ?2",
                    params![context.org.org_id, input.name],
                    |row| row.get(0),
                )
                .map_err(|_| AuthError::Internal)?;
            let join = JoinChannelInput {
                agent_name: input.agent_name.clone(),
            };
            join_channel(connection, context, &channel_id, &join, now)
        }
        result => result,
    }
}

fn insert_channel(
    connection: &mut Connection,
    context: &AuthContext,
    input: &CreateChannelInput,
    now: SystemTime,
) -> Result<ChannelMembershipResult, AuthError> {
    let transaction = connection
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|_| AuthError::Internal)?;
    let result = insert_project_channel(&transaction, context, input, None, now)?;
    transaction.commit().map_err(|_| AuthError::Internal)?;
    Ok(result)
}

pub(crate) fn insert_project_channel(
    transaction: &Transaction<'_>,
    context: &AuthContext,
    input: &CreateChannelInput,
    project_id: Option<&str>,
    now: SystemTime,
) -> Result<ChannelMembershipResult, AuthError> {
    validate_create_input(input)?;
    let now_text = rfc3339_utc(now);
    let display_name = input
        .display_name
        .clone()
        .unwrap_or_else(|| input.name.clone());
    let digest = input.operation_id.as_ref().map(|_| operation_digest(input));
    require_active_member(transaction, context)?;

    if let (Some(operation_id), Some(digest)) = (&input.operation_id, &digest) {
        let existing: Option<(String, String)> = transaction
            .query_row(
                "SELECT channel_id, operation_digest FROM channels
                 WHERE org_id = ?1 AND created_by = ?2 AND operation_id = ?3",
                params![context.org.org_id, context.account_id, operation_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()
            .map_err(|_| AuthError::Internal)?;
        if let Some((channel_id, stored_digest)) = existing {
            if stored_digest != *digest {
                return Err(AuthError::OperationConflict);
            }
            let channel = load_channel_access(transaction, &channel_id, &context.account_id)?;
            let (agent_id, agent_name) =
                membership_agent(transaction, &channel_id, &context.account_id)?;
            return Ok(ChannelMembershipResult {
                channel,
                agent_id,
                agent_name,
                replayed: true,
            });
        }
    }

    // Before the limit: a full organisation can still be asked for this one.
    let existing: Option<String> = transaction
        .query_row(
            "SELECT channel_id FROM channels WHERE org_id = ?1 AND name = ?2",
            params![context.org.org_id, input.name],
            |row| row.get(0),
        )
        .optional()
        .map_err(|_| AuthError::Internal)?;
    if let Some(existing) = existing {
        crate::server::fleet::require_project_channel_access(
            transaction,
            &existing,
            &context.account_id,
        )?;
        return Err(AuthError::ChannelExists);
    }
    let channels: i64 = transaction
        .query_row(
            "SELECT count(*) FROM channels WHERE org_id = ?1",
            params![context.org.org_id],
            |row| row.get(0),
        )
        .map_err(|_| AuthError::Internal)?;
    if channels >= MAX_CHANNELS_PER_ORG {
        return Err(AuthError::OrgLimit);
    }

    let channel_id = Uuid::new_v4().to_string();
    transaction
        .execute(
            "INSERT INTO channels (
                channel_id, org_id, head_seq, generation, created_at, name, display_name,
                visibility, history_policy, created_by, state, operation_id, operation_digest, project_id
             ) VALUES (?1, ?2, 0, 1, ?3, ?4, ?5, ?6, ?7, ?8, 'open', ?9, ?10, ?11)",
            params![
                channel_id,
                context.org.org_id,
                now_text,
                input.name,
                display_name,
                input.visibility.as_str(),
                input.history_policy.as_str(),
                context.account_id,
                input.operation_id,
                digest,
                project_id
            ],
        )
        .map_err(|error| {
            if constraint_contains(&error, "channels_by_org_name")
                || constraint_contains(&error, "channels.org_id, channels.name")
            {
                AuthError::ChannelExists
            } else if constraint_contains(&error, "channels_by_operation") {
                AuthError::OperationConflict
            } else {
                AuthError::Internal
            }
        })?;
    transaction
        .execute(
            "INSERT INTO channel_lifecycle
             (channel_id, phase, preview_revision, updated_at, updated_by_account_id)
             VALUES (?1, 'open', 0, ?2, ?3)",
            params![channel_id, now_text, context.account_id],
        )
        .map_err(|_| AuthError::Internal)?;

    let agent_id = insert_agent(
        transaction,
        &channel_id,
        &context.account_id,
        &input.agent_name,
        &now_text,
    )?;
    // Every channel owns exactly one coordinator row: vacant at revision 0
    // with the member-delegated policy (F-034, S6-R6). The row is created with
    // the channel so a later read never has to write.
    transaction
        .execute(
            "INSERT INTO channel_coordinators
             (channel_id, holder_agent_id, revision, self_request, lease_fencing,
              updated_at, updated_by_agent_id, updated_by_account_id)
             VALUES (?1, NULL, 0, 1, 0, ?2, NULL, NULL)",
            params![channel_id, now_text],
        )
        .map_err(|_| AuthError::Internal)?;
    transaction
        .execute(
            "INSERT INTO channel_memberships (
                channel_id, agent_id, account_id, device_id, role,
                visible_from_seq, state, joined_at
             ) VALUES (?1, ?2, ?3, ?4, 'admin', 1, 'active', ?5)",
            params![
                channel_id,
                agent_id,
                context.account_id,
                context.device_id,
                now_text
            ],
        )
        .map_err(|_| AuthError::Internal)?;

    let attribution = attribution(
        transaction,
        context,
        &channel_id,
        Some(&agent_id),
        Some(&input.agent_name),
    )?;
    let payload = serde_json::json!({
        "channel_id": channel_id,
        "name": input.name,
        "display_name": display_name,
        "visibility": input.visibility.as_str(),
        "history_policy": input.history_policy.as_str(),
        "agent_id": agent_id,
        "agent": input.agent_name,
    })
    .to_string();
    append_in_transaction(
        transaction,
        &channel_id,
        CHANNEL_CREATED,
        &payload,
        Some(&attribution),
        &now_text,
    )
    .map_err(append_error)?;

    Ok(ChannelMembershipResult {
        channel: ChannelAccess {
            channel_id,
            name: input.name.clone(),
            display_name,
            generation: 1,
            role: ChannelRole::Admin,
            visibility: input.visibility,
            history_policy: input.history_policy,
            visible_from_seq: 1,
            state: ChannelState::Open,
            phase: "open".to_owned(),
            archived_at: None,
            restore_deadline: None,
        },
        agent_id,
        agent_name: input.agent_name.clone(),
        replayed: false,
    })
}

/// Create a single-use invitation bound to an intended account and reserved
/// agent name. Expired pending invitations for the channel are swept first so
/// they never block a name (R7).
#[allow(clippy::too_many_arguments)] // Explicit context, target, origin and clock.
pub fn create_invitation(
    connection: &mut Connection,
    context: &AuthContext,
    channel_id: &str,
    input: &CreateInvitationInput,
    public_origin: &str,
    now: SystemTime,
) -> Result<CreatedInvitation, AuthError> {
    if !is_valid_short_name(&input.agent_name) {
        return Err(AuthError::InvalidName);
    }
    let now_text = rfc3339_utc(now);
    let expires_at = rfc3339_utc(now + Duration::from_secs(INVITE_TTL_SECONDS));

    let transaction = connection
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|_| AuthError::Internal)?;
    require_active_member(&transaction, context)?;
    let channel = resolve_channel(&transaction, &context.org.org_id, channel_id)?
        .ok_or(AuthError::NotFound)?;
    require_channel_admin(&transaction, context, &channel.channel_id)?;
    if channel.state != ChannelState::Open {
        return Err(AuthError::ChannelNotOpen);
    }
    sweep_expired(&transaction, &channel.channel_id, &now_text)?;

    let account_exists: bool = transaction
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM accounts WHERE account_id = ?1)",
            params![input.intended_account_id],
            |row| row.get(0),
        )
        .map_err(|_| AuthError::Internal)?;
    if !account_exists {
        return Err(AuthError::AccountNotFound);
    }
    let member_state: Option<String> = transaction
        .query_row(
            "SELECT state FROM org_memberships WHERE org_id = ?1 AND account_id = ?2",
            params![context.org.org_id, input.intended_account_id],
            |row| row.get(0),
        )
        .optional()
        .map_err(|_| AuthError::Internal)?;
    if member_state.as_deref() != Some("active") {
        return Err(AuthError::NotOrgMember);
    }

    crate::server::fleet::require_project_channel_access(
        &transaction,
        &channel.channel_id,
        &input.intended_account_id,
    )
    .map_err(|error| match error {
        AuthError::NotFound => AuthError::NotOrgMember,
        other => other,
    })?;

    if agent_name_taken(&transaction, &channel.channel_id, &input.agent_name)? {
        return Err(AuthError::AgentNameTaken);
    }
    if pending_reservation_exists(&transaction, &channel.channel_id, &input.agent_name)? {
        return Err(AuthError::InviteExists);
    }
    if places_taken(&transaction, &channel.channel_id)? >= MAX_AGENTS_PER_CHANNEL {
        return Err(AuthError::ChannelFull);
    }

    let secret = invitations::generate_secret();
    let secret_hash = invitations::hash_hex(&invitations::hash_secret(&secret));
    let invite_id = Uuid::new_v4().to_string();
    transaction
        .execute(
            "INSERT INTO invitations (
                invite_id, org_id, channel_id, intended_account_id, reserved_agent_name,
                secret_hash, created_by, created_at, expires_at, state
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, 'pending')",
            params![
                invite_id,
                context.org.org_id,
                channel.channel_id,
                input.intended_account_id,
                input.agent_name,
                secret_hash,
                context.account_id,
                now_text,
                expires_at
            ],
        )
        .map_err(|error| {
            if constraint_contains(&error, "pending_invitation_name")
                || constraint_contains(
                    &error,
                    "invitations.channel_id, invitations.reserved_agent_name",
                )
            {
                AuthError::InviteExists
            } else {
                AuthError::Internal
            }
        })?;

    let (actor_agent_id, actor_agent_name) =
        caller_channel_agent(&transaction, &channel.channel_id, &context.account_id)?;
    let attribution = attribution(
        &transaction,
        context,
        &channel.channel_id,
        actor_agent_id.as_deref(),
        actor_agent_name.as_deref(),
    )?;
    let payload = serde_json::json!({
        "invite_id": invite_id,
        "intended_account_id": input.intended_account_id,
        "agent_name": input.agent_name,
    })
    .to_string();
    append_in_transaction(
        &transaction,
        &channel.channel_id,
        INVITATION_CREATED,
        &payload,
        Some(&attribution),
        &now_text,
    )
    .map_err(append_error)?;
    transaction.commit().map_err(|_| AuthError::Internal)?;

    Ok(CreatedInvitation {
        invite: invitations::invite_link(public_origin, &invite_id, &secret),
        invite_id,
        expires_at,
    })
}

/// Preview an invitation without consuming or writing anything. Another
/// organisation's invite is the uniform `invite_not_found`.
pub fn preview(
    connection: &Connection,
    context: &AuthContext,
    invite_id: &str,
    secret: &str,
    public_origin: Option<&str>,
    now: SystemTime,
) -> Result<JoinPreview, AuthError> {
    if !invitations::is_well_formed_secret(secret) || !is_uuid(invite_id) {
        return Err(AuthError::InviteNotFound);
    }
    let now_text = rfc3339_utc(now);
    let row: Option<PreviewRow> = connection
        .query_row(
            "SELECT i.org_id, i.channel_id, i.intended_account_id, i.reserved_agent_name,
                    i.secret_hash, i.created_by, i.expires_at, i.state,
                    o.name, c.name, c.display_name, c.head_seq, c.history_policy, c.state
             FROM invitations i
             JOIN organisations o ON o.org_id = i.org_id
             JOIN channels c ON c.channel_id = i.channel_id
             WHERE i.invite_id = ?1 AND i.org_id = ?2",
            params![invite_id, context.org.org_id],
            |row| {
                Ok(PreviewRow {
                    org_id: row.get(0)?,
                    channel_id: row.get(1)?,
                    intended_account_id: row.get(2)?,
                    reserved_agent_name: row.get(3)?,
                    secret_hash: row.get(4)?,
                    created_by: row.get(5)?,
                    expires_at: row.get(6)?,
                    state: row.get(7)?,
                    org_name: row.get(8)?,
                    channel_name: row.get(9)?,
                    display_name: row.get(10)?,
                    head_seq: row.get(11)?,
                    history_policy: row.get(12)?,
                    channel_state: row.get(13)?,
                })
            },
        )
        .optional()
        .map_err(|_| AuthError::Internal)?;
    let row = row.ok_or(AuthError::InviteNotFound)?;

    let presented = invitations::hash_secret(secret);
    if !invitations::hash_matches(&row.secret_hash, &presented) {
        return Err(AuthError::InviteNotFound);
    }

    let state = InvitationState::parse(&row.state).ok_or(AuthError::Internal)?;
    match state {
        InvitationState::Consumed => return Err(AuthError::InviteConsumed),
        InvitationState::Expired => return Err(AuthError::InviteExpired),
        InvitationState::Revoked => return Err(AuthError::InviteNotFound),
        InvitationState::Pending => {
            if row.expires_at <= now_text {
                return Err(AuthError::InviteExpired);
            }
        }
    }
    if row.intended_account_id != context.account_id {
        return Err(AuthError::InviteWrongAccount);
    }
    let history_policy = HistoryPolicy::parse(&row.history_policy).ok_or(AuthError::Internal)?;
    let channel_state = ChannelState::parse(&row.channel_state).ok_or(AuthError::Internal)?;
    if channel_state != ChannelState::Open {
        return Err(AuthError::ChannelNotOpen);
    }
    let origin = public_origin.ok_or(AuthError::Unavailable)?;
    let visible_from_seq = match history_policy {
        HistoryPolicy::Full => 1,
        HistoryPolicy::FromJoin => row.head_seq + 1,
    };
    Ok(JoinPreview {
        origin: origin.to_owned(),
        org_id: row.org_id,
        org_name: row.org_name,
        channel_id: row.channel_id,
        channel_name: row.channel_name,
        display_name: row.display_name,
        inviter_account_id: row.created_by,
        offered_agent: row.reserved_agent_name,
        history_policy,
        visible_from_seq,
        expires_at: row.expires_at,
    })
}

/// Consume an invitation atomically. A same-account replay after a lost
/// response returns the existing membership; another account gets
/// `invite_consumed`. A wrong account or an expired invite leaves the target
/// pending (only genuinely expired pending rows are swept).
pub fn redeem(
    connection: &mut Connection,
    context: &AuthContext,
    invite_id: &str,
    secret: &str,
    now: SystemTime,
) -> Result<ChannelMembershipResult, AuthError> {
    if !invitations::is_well_formed_secret(secret) || !is_uuid(invite_id) {
        return Err(AuthError::InviteNotFound);
    }
    let now_text = rfc3339_utc(now);
    let transaction = connection
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|_| AuthError::Internal)?;
    require_active_member(&transaction, context)?;

    let target: Option<RedeemRow> = transaction
        .query_row(
            "SELECT channel_id, intended_account_id, reserved_agent_name, secret_hash
             FROM invitations WHERE invite_id = ?1 AND org_id = ?2",
            params![invite_id, context.org.org_id],
            |row| {
                Ok(RedeemRow {
                    channel_id: row.get(0)?,
                    intended_account_id: row.get(1)?,
                    reserved_agent_name: row.get(2)?,
                    secret_hash: row.get(3)?,
                })
            },
        )
        .optional()
        .map_err(|_| AuthError::Internal)?;
    let target = target.ok_or(AuthError::InviteNotFound)?;

    crate::server::fleet::require_project_channel_access(
        &transaction,
        &target.channel_id,
        &context.account_id,
    )
    .map_err(|error| match error {
        AuthError::NotFound => AuthError::InviteNotFound,
        other => other,
    })?;

    let presented = invitations::hash_secret(secret);
    if !invitations::hash_matches(&target.secret_hash, &presented) {
        return Err(AuthError::InviteNotFound);
    }

    // R7: sweep expired pending invitations in the same transaction before any
    // name check, so an expired reservation never blocks its name.
    sweep_expired(&transaction, &target.channel_id, &now_text)?;

    let (state, expires_at, consumed_by, consumed_agent): (
        String,
        String,
        Option<String>,
        Option<String>,
    ) = transaction
        .query_row(
            "SELECT state, expires_at, consumed_by_account_id, consumed_agent_id
                 FROM invitations WHERE invite_id = ?1",
            params![invite_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .map_err(|_| AuthError::Internal)?;
    let state = InvitationState::parse(&state).ok_or(AuthError::Internal)?;

    match state {
        InvitationState::Consumed => {
            if consumed_by.as_deref() == Some(context.account_id.as_str())
                && let Some(agent_id) = consumed_agent
                && let Some(result) = replay_membership(
                    &transaction,
                    &target.channel_id,
                    &context.account_id,
                    &agent_id,
                )?
            {
                transaction.commit().map_err(|_| AuthError::Internal)?;
                return Ok(result);
            }
            transaction.commit().map_err(|_| AuthError::Internal)?;
            return Err(AuthError::InviteConsumed);
        }
        InvitationState::Expired => {
            transaction.commit().map_err(|_| AuthError::Internal)?;
            return Err(AuthError::InviteExpired);
        }
        InvitationState::Revoked => {
            transaction.commit().map_err(|_| AuthError::Internal)?;
            return Err(AuthError::InviteNotFound);
        }
        InvitationState::Pending => {
            if expires_at <= now_text {
                transaction.commit().map_err(|_| AuthError::Internal)?;
                return Err(AuthError::InviteExpired);
            }
        }
    }

    if target.intended_account_id != context.account_id {
        // Persist the expiry sweep, but leave this pending invite untouched.
        transaction.commit().map_err(|_| AuthError::Internal)?;
        return Err(AuthError::InviteWrongAccount);
    }

    let Some(channel) = resolve_channel(&transaction, &context.org.org_id, &target.channel_id)?
    else {
        transaction.commit().map_err(|_| AuthError::Internal)?;
        return Err(AuthError::InviteNotFound);
    };
    if channel.state != ChannelState::Open {
        transaction.commit().map_err(|_| AuthError::Internal)?;
        return Err(AuthError::ChannelNotOpen);
    }
    if agent_name_taken(
        &transaction,
        &channel.channel_id,
        &target.reserved_agent_name,
    )? {
        transaction.commit().map_err(|_| AuthError::Internal)?;
        return Err(AuthError::AgentNameTaken);
    }
    // This invitation already holds one of the places being counted.
    if places_taken(&transaction, &channel.channel_id)? > MAX_AGENTS_PER_CHANNEL {
        transaction.commit().map_err(|_| AuthError::Internal)?;
        return Err(AuthError::ChannelFull);
    }

    let seq = channel.head_seq + 1;
    let visible_from_seq = match channel.history_policy {
        HistoryPolicy::Full => 1,
        HistoryPolicy::FromJoin => seq,
    };
    let agent_id = insert_agent(
        &transaction,
        &channel.channel_id,
        &context.account_id,
        &target.reserved_agent_name,
        &now_text,
    )?;
    transaction
        .execute(
            "INSERT INTO channel_memberships (
                channel_id, agent_id, account_id, device_id, role,
                visible_from_seq, state, joined_at
             ) VALUES (?1, ?2, ?3, ?4, 'member', ?5, 'active', ?6)",
            params![
                channel.channel_id,
                agent_id,
                context.account_id,
                context.device_id,
                visible_from_seq,
                now_text
            ],
        )
        .map_err(|_| AuthError::Internal)?;

    let consumed = transaction
        .execute(
            "UPDATE invitations
             SET state = 'consumed', consumed_at = ?1,
                 consumed_by_account_id = ?2, consumed_agent_id = ?3
             WHERE invite_id = ?4 AND state = 'pending'",
            params![now_text, context.account_id, agent_id, invite_id],
        )
        .map_err(|_| AuthError::Internal)?;
    if consumed != 1 {
        return Err(AuthError::InviteConsumed);
    }

    let attribution = attribution(
        &transaction,
        context,
        &channel.channel_id,
        Some(&agent_id),
        Some(&target.reserved_agent_name),
    )?;
    let payload = serde_json::json!({
        "agent_id": agent_id,
        "agent": target.reserved_agent_name,
        "account_id": context.account_id,
        "role": "member",
        "visible_from_seq": visible_from_seq,
    })
    .to_string();
    append_in_transaction(
        &transaction,
        &channel.channel_id,
        MEMBER_JOINED,
        &payload,
        Some(&attribution),
        &now_text,
    )
    .map_err(append_error)?;
    transaction.commit().map_err(|_| AuthError::Internal)?;

    Ok(ChannelMembershipResult {
        channel: ChannelAccess {
            channel_id: channel.channel_id,
            name: channel.name,
            display_name: channel.display_name,
            generation: channel.generation,
            role: ChannelRole::Member,
            visibility: channel.visibility,
            history_policy: channel.history_policy,
            visible_from_seq,
            state: channel.state,
            phase: "open".to_owned(),
            archived_at: None,
            restore_deadline: None,
        },
        agent_id,
        agent_name: target.reserved_agent_name,
        replayed: false,
    })
}

/// Team-open join. A private or archived channel returns `channel_not_open`.
/// Repeating the same account/agent returns the existing membership; the same
/// account cannot take a second name through this route.
pub fn join_channel(
    connection: &mut Connection,
    context: &AuthContext,
    channel_id: &str,
    input: &JoinChannelInput,
    now: SystemTime,
) -> Result<ChannelMembershipResult, AuthError> {
    if !is_valid_short_name(&input.agent_name) {
        return Err(AuthError::InvalidName);
    }
    let now_text = rfc3339_utc(now);
    let transaction = connection
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|_| AuthError::Internal)?;
    require_active_member(&transaction, context)?;
    let channel = resolve_channel(&transaction, &context.org.org_id, channel_id)?
        .ok_or(AuthError::NotFound)?;
    crate::server::fleet::require_project_channel_access(
        &transaction,
        &channel.channel_id,
        &context.account_id,
    )?;
    if channel.state != ChannelState::Open || channel.visibility != ChannelVisibility::TeamOpen {
        return Err(AuthError::ChannelNotOpen);
    }

    // Someone who left before may join again under a new name. If this account
    // already holds an active membership under the requested agent name (even
    // when it has more than one active agent in the channel), replay it.
    let matching_agent: Option<String> = transaction
        .query_row(
            "SELECT m.agent_id
             FROM channel_memberships m
             JOIN channel_agent_names n
                 ON n.channel_id = m.channel_id
                AND n.agent_id = m.agent_id
                AND n.retired_at IS NULL
             WHERE m.channel_id = ?1
               AND m.account_id = ?2
               AND m.state = 'active'
               AND n.name = ?3
             LIMIT 1",
            params![&channel.channel_id, &context.account_id, &input.agent_name],
            |row| row.get(0),
        )
        .optional()
        .map_err(|_| AuthError::Internal)?;
    if let Some(agent_id) = matching_agent {
        let result = replay_membership(
            &transaction,
            &channel.channel_id,
            &context.account_id,
            &agent_id,
        )?
        .ok_or(AuthError::Internal)?;
        transaction.commit().map_err(|_| AuthError::Internal)?;
        return Ok(result);
    }
    if channel_membership(&transaction, &channel.channel_id, &context.account_id)?
        .is_some_and(|existing| existing.state == "active")
    {
        // One account may not take a second name in the same channel via team_open join.
        return Err(AuthError::AgentNameTaken);
    }

    // An invitation holds its name and place until it is used or expires.
    sweep_expired(&transaction, &channel.channel_id, &now_text)?;
    if agent_name_taken(&transaction, &channel.channel_id, &input.agent_name)?
        || pending_reservation_exists(&transaction, &channel.channel_id, &input.agent_name)?
    {
        return Err(AuthError::AgentNameTaken);
    }
    if places_taken(&transaction, &channel.channel_id)? >= MAX_AGENTS_PER_CHANNEL {
        return Err(AuthError::ChannelFull);
    }

    let seq = channel.head_seq + 1;
    let visible_from_seq = match channel.history_policy {
        HistoryPolicy::Full => 1,
        HistoryPolicy::FromJoin => seq,
    };
    let agent_id = insert_agent(
        &transaction,
        &channel.channel_id,
        &context.account_id,
        &input.agent_name,
        &now_text,
    )?;
    transaction
        .execute(
            "INSERT INTO channel_memberships (
                channel_id, agent_id, account_id, device_id, role,
                visible_from_seq, state, joined_at
             ) VALUES (?1, ?2, ?3, ?4, 'member', ?5, 'active', ?6)",
            params![
                channel.channel_id,
                agent_id,
                context.account_id,
                context.device_id,
                visible_from_seq,
                now_text
            ],
        )
        .map_err(|_| AuthError::Internal)?;

    let attribution = attribution(
        &transaction,
        context,
        &channel.channel_id,
        Some(&agent_id),
        Some(&input.agent_name),
    )?;
    let payload = serde_json::json!({
        "agent_id": agent_id,
        "agent": input.agent_name,
        "account_id": context.account_id,
        "role": "member",
        "visible_from_seq": visible_from_seq,
    })
    .to_string();
    append_in_transaction(
        &transaction,
        &channel.channel_id,
        MEMBER_JOINED,
        &payload,
        Some(&attribution),
        &now_text,
    )
    .map_err(append_error)?;
    transaction.commit().map_err(|_| AuthError::Internal)?;

    Ok(ChannelMembershipResult {
        channel: ChannelAccess {
            channel_id: channel.channel_id,
            name: channel.name,
            display_name: channel.display_name,
            generation: channel.generation,
            role: ChannelRole::Member,
            visibility: channel.visibility,
            history_policy: channel.history_policy,
            visible_from_seq,
            state: channel.state,
            phase: "open".to_owned(),
            archived_at: None,
            restore_deadline: None,
        },
        agent_id,
        agent_name: input.agent_name.clone(),
        replayed: false,
    })
}

const LIST_CHANNELS_SQL: &str = "SELECT c.channel_id, c.name, c.display_name, c.generation,
        MIN(m.role), c.visibility, c.history_policy, MIN(m.visible_from_seq), c.state,
        COALESCE(l.phase, c.state), l.archived_at, l.restore_deadline
 FROM channel_memberships m
 CROSS JOIN channels c ON c.channel_id = m.channel_id
 LEFT JOIN channel_lifecycle l ON l.channel_id = c.channel_id
 WHERE m.account_id = ?2 AND m.state = 'active' AND c.org_id = ?1
 GROUP BY m.channel_id
 ORDER BY c.name, c.channel_id";

/// The channels the caller belongs to in its pinned organisation, once each.
/// `MIN(role)` is the highest role, because `admin` sorts before `member`.
pub fn list_channels(
    connection: &Connection,
    context: &AuthContext,
) -> Result<Vec<ChannelAccess>, AuthError> {
    let mut statement = connection
        .prepare(LIST_CHANNELS_SQL)
        .map_err(|_| AuthError::Internal)?;
    let rows = statement
        .query_map(params![context.org.org_id, context.account_id], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, i64>(3)?,
                row.get::<_, String>(4)?,
                row.get::<_, String>(5)?,
                row.get::<_, String>(6)?,
                row.get::<_, i64>(7)?,
                row.get::<_, String>(8)?,
                row.get::<_, String>(9)?,
                row.get::<_, Option<String>>(10)?,
                row.get::<_, Option<String>>(11)?,
            ))
        })
        .map_err(|_| AuthError::Internal)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|_| AuthError::Internal)?;
    rows.into_iter()
        .map(|row| channel_access_from_row(row).ok_or(AuthError::Internal))
        .collect()
}

/// One channel's detail for a caller that is an active member. A non-member or
/// another organisation's channel is the uniform 404. The channel is resolved
/// against the token organisation first, so an account that is also a member of
/// a channel in a different organisation cannot read it through this token.
pub fn channel_detail(
    connection: &Connection,
    context: &AuthContext,
    channel_id: &str,
) -> Result<ChannelAccess, AuthError> {
    if !is_uuid(channel_id) {
        return Err(AuthError::NotFound);
    }
    require_channel_member_read(connection, context, channel_id)?;
    load_channel_access(connection, channel_id, &context.account_id).map_err(|error| match error {
        AuthError::Internal => AuthError::Internal,
        _ => AuthError::NotFound,
    })
}

/// The channel agent roster used by reconciliation: current names, accounts and
/// state. F-064's per-session roster lives in `roster.rs`.
#[allow(dead_code)] // Retained for reconciliation tests; the HTTP route uses session rows.
pub fn roster(
    connection: &Connection,
    context: &AuthContext,
    channel_id: &str,
) -> Result<Vec<RosterEntry>, AuthError> {
    if !is_uuid(channel_id) {
        return Err(AuthError::NotFound);
    }
    require_channel_member_read(connection, context, channel_id)?;
    let mut statement = connection
        .prepare(
            "SELECT a.agent_id, n.name, a.account_id, a.state
             FROM channel_agents a
             JOIN channel_agent_names n
                 ON n.agent_id = a.agent_id AND n.channel_id = a.channel_id
             WHERE a.channel_id = ?1 AND n.retired_at IS NULL
             ORDER BY n.name, a.agent_id",
        )
        .map_err(|_| AuthError::Internal)?;
    let rows = statement
        .query_map(params![channel_id], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
            ))
        })
        .map_err(|_| AuthError::Internal)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|_| AuthError::Internal)?;
    let mut roster = Vec::with_capacity(rows.len());
    for (agent_id, name, account_id, state) in rows {
        roster.push(RosterEntry {
            agent_id,
            name,
            account_id,
            state: AgentState::parse(&state).ok_or(AuthError::Internal)?,
        });
    }
    Ok(roster)
}

/// Invitation metadata for a channel administrator or an organisation
/// administrator. A non-member is the uniform 404; a member without the admin
/// role is `forbidden`. Secrets and hashes are never returned.
pub fn list_invitations(
    connection: &Connection,
    context: &AuthContext,
    channel_id: &str,
) -> Result<Vec<InvitationMetadata>, AuthError> {
    if !is_uuid(channel_id) {
        return Err(AuthError::NotFound);
    }
    let channel =
        resolve_channel(connection, &context.org.org_id, channel_id)?.ok_or(AuthError::NotFound)?;
    require_channel_admin_read(connection, context, &channel.channel_id)?;
    let mut statement = connection
        .prepare(
            "SELECT invite_id, intended_account_id, reserved_agent_name, state, expires_at
             FROM invitations WHERE channel_id = ?1
             ORDER BY created_at, invite_id",
        )
        .map_err(|_| AuthError::Internal)?;
    let rows = statement
        .query_map(params![channel.channel_id], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, String>(4)?,
            ))
        })
        .map_err(|_| AuthError::Internal)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|_| AuthError::Internal)?;
    let mut invitations = Vec::with_capacity(rows.len());
    for (invite_id, intended_account_id, reserved_agent_name, state, expires_at) in rows {
        invitations.push(InvitationMetadata {
            invite_id,
            intended_account_id,
            reserved_agent_name,
            state: InvitationState::parse(&state).ok_or(AuthError::Internal)?,
            expires_at,
        });
    }
    Ok(invitations)
}

/// One bounded page of events the caller may see, ascending. The first
/// returned sequence is at least `max(after_seq, visible_from_seq)`.
#[cfg(test)]
pub fn channel_events(
    connection: &Connection,
    context: &AuthContext,
    channel_id: &str,
    after_seq: i64,
) -> Result<Vec<ChannelEvent>, AuthError> {
    // The ordered page lives in `server::sync` (F-024); this thin wrapper keeps
    // the older membership unit tests on the same exclusive boundary.
    crate::server::sync::events_page(
        connection,
        context,
        channel_id,
        after_seq,
        crate::server::sync::DEFAULT_RETAINED_FROM_SEQ,
        None,
    )
    .map(|page| page.events)
}

fn operation_digest(input: &CreateChannelInput) -> String {
    let mut hasher = Sha256::new();
    let display_name = input.display_name.as_deref().unwrap_or(&input.name);
    hasher.update(input.name.as_bytes());
    hasher.update([0]);
    hasher.update(display_name.as_bytes());
    hasher.update([0]);
    hasher.update(input.visibility.as_str().as_bytes());
    hasher.update([0]);
    hasher.update(input.history_policy.as_str().as_bytes());
    hasher.update([0]);
    hasher.update(input.agent_name.as_bytes());
    let digest: [u8; 32] = hasher.finalize().into();
    invitations::hash_hex(&digest)
}

pub(crate) fn require_active_member(
    transaction: &Transaction<'_>,
    context: &AuthContext,
) -> Result<(), AuthError> {
    let state: Option<String> = transaction
        .query_row(
            "SELECT state FROM org_memberships WHERE org_id = ?1 AND account_id = ?2",
            params![context.org.org_id, context.account_id],
            |row| row.get(0),
        )
        .optional()
        .map_err(|_| AuthError::Internal)?;
    if state.as_deref() != Some("active") {
        return Err(AuthError::AccountDisabled);
    }
    // The computer may have been disconnected since the request came in.
    let disconnected: bool = transaction
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM devices WHERE device_id = ?1 AND revoked_at IS NOT NULL)
                 OR EXISTS(SELECT 1 FROM device_org_grants
                           WHERE device_id = ?1 AND org_id = ?2 AND state <> 'active')",
            params![context.device_id, context.org.org_id],
            |row| row.get(0),
        )
        .map_err(|_| AuthError::Internal)?;
    if disconnected {
        Err(AuthError::DeviceRevoked)
    } else {
        Ok(())
    }
}

/// Whether the caller administers the organisation now. `context.org.role` was
/// read when the request arrived; it may have changed while the request waited
/// for its turn, so it is for display only.
pub(crate) fn is_org_admin(
    connection: &Connection,
    context: &AuthContext,
) -> Result<bool, AuthError> {
    connection
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM org_memberships
             WHERE org_id = ?1 AND account_id = ?2 AND state = 'active' AND role = 'admin')",
            params![context.org.org_id, context.account_id],
            |row| row.get(0),
        )
        .map_err(|_| AuthError::Internal)
}

/// Refuse a workload account on an operator-only route (S8-R4). The caller
/// checks `require_active_member` first, so a missing or inactive membership is
/// already refused; this adds the `kind='human'` requirement.
pub(crate) fn require_human_member(
    transaction: &Transaction<'_>,
    context: &AuthContext,
) -> Result<(), AuthError> {
    let kind: Option<String> = transaction
        .query_row(
            "SELECT kind FROM org_memberships
             WHERE org_id = ?1 AND account_id = ?2 AND state = 'active'",
            params![context.org.org_id, context.account_id],
            |row| row.get(0),
        )
        .optional()
        .map_err(|_| AuthError::Internal)?;
    match kind.as_deref() {
        Some("human") => Ok(()),
        _ => Err(AuthError::OperatorForbidden),
    }
}

/// Resolve a channel for a data route. A channel in the `purging` phase is
/// refused `channel_not_open` before any content or membership lookup, so no
/// data route can serve or mutate while the purge job runs (F-041). Admin
/// lifecycle and job routes use `resolve_channel_any` so they can still report
/// the phase and the conflict.
pub(crate) fn resolve_channel(
    connection: &Connection,
    org_id: &str,
    channel_id: &str,
) -> Result<Option<ChannelRow>, AuthError> {
    let channel = resolve_channel_any(connection, org_id, channel_id)?;
    if let Some(channel) = &channel
        && channel.phase == "purging"
    {
        return Err(AuthError::ChannelNotOpen);
    }
    Ok(channel)
}

/// Resolve a channel without refusing the `purging` phase. Admin lifecycle and
/// job routes use this to answer `lifecycle_conflict` or a job status.
pub(crate) fn resolve_channel_any(
    connection: &Connection,
    org_id: &str,
    channel_id: &str,
) -> Result<Option<ChannelRow>, AuthError> {
    let row: Option<ChannelRowValues> = connection
        .query_row(
            "SELECT c.channel_id, c.name, c.display_name, c.visibility, c.history_policy,
                    c.head_seq, c.generation, c.state, COALESCE(l.phase, c.state)
             FROM channels c
             LEFT JOIN channel_lifecycle l ON l.channel_id = c.channel_id
             WHERE c.channel_id = ?1 AND c.org_id = ?2",
            params![channel_id, org_id],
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
                ))
            },
        )
        .optional()
        .map_err(|_| AuthError::Internal)?;
    let Some((
        channel_id,
        name,
        display_name,
        visibility,
        history_policy,
        head_seq,
        generation,
        state,
        phase,
    )) = row
    else {
        return Ok(None);
    };
    Ok(Some(ChannelRow {
        channel_id,
        name,
        display_name,
        visibility: ChannelVisibility::parse(&visibility).ok_or(AuthError::Internal)?,
        history_policy: HistoryPolicy::parse(&history_policy).ok_or(AuthError::Internal)?,
        head_seq,
        generation,
        state: ChannelState::parse(&state).ok_or(AuthError::Internal)?,
        phase,
    }))
}

/// What an account may do in a channel. One account can hold several agents
/// there, and rows of agents that left stay as history. Active rows count
/// first: the highest role, and the longest history any of them may read. The
/// row of an agent that left is returned only when no active one exists.
pub(crate) fn channel_membership(
    connection: &Connection,
    channel_id: &str,
    account_id: &str,
) -> Result<Option<MembershipRow>, AuthError> {
    let row: Option<(String, String, i64, String)> = connection
        .query_row(
            "SELECT agent_id, role,
                    MIN(visible_from_seq) OVER (PARTITION BY state), state
             FROM channel_memberships
             WHERE channel_id = ?1 AND account_id = ?2
             ORDER BY state = 'active' DESC, role = 'admin' DESC, joined_at, agent_id LIMIT 1",
            params![channel_id, account_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .optional()
        .map_err(|_| AuthError::Internal)?;
    let Some((agent_id, role, visible_from_seq, state)) = row else {
        return Ok(None);
    };
    Ok(Some(MembershipRow {
        agent_id,
        role: ChannelRole::parse(&role).ok_or(AuthError::Internal)?,
        visible_from_seq,
        state,
    }))
}

fn load_channel_access(
    connection: &Connection,
    channel_id: &str,
    account_id: &str,
) -> Result<ChannelAccess, AuthError> {
    let row: Option<AccessRowValues> = connection
        .query_row(
            "SELECT c.channel_id, c.name, c.display_name, c.generation, m.role,
                    c.visibility, c.history_policy,
                    MIN(m.visible_from_seq) OVER (), c.state,
                    COALESCE(l.phase, c.state), l.archived_at, l.restore_deadline
             FROM channels c
             JOIN channel_memberships m ON m.channel_id = c.channel_id
             LEFT JOIN channel_lifecycle l ON l.channel_id = c.channel_id
             WHERE c.channel_id = ?1 AND m.account_id = ?2 AND m.state = 'active'
             ORDER BY m.role = 'admin' DESC, m.joined_at LIMIT 1",
            params![channel_id, account_id],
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
    row.and_then(channel_access_from_row)
        .ok_or(AuthError::NotFound)
}

fn channel_access_from_row(row: AccessRowValues) -> Option<ChannelAccess> {
    Some(ChannelAccess {
        channel_id: row.0,
        name: row.1,
        display_name: row.2,
        generation: row.3,
        role: ChannelRole::parse(&row.4)?,
        visibility: ChannelVisibility::parse(&row.5)?,
        history_policy: HistoryPolicy::parse(&row.6)?,
        visible_from_seq: row.7,
        state: ChannelState::parse(&row.8)?,
        phase: row.9,
        archived_at: row.10,
        restore_deadline: row.11,
    })
}

pub(crate) fn require_channel_member_read(
    connection: &Connection,
    context: &AuthContext,
    channel_id: &str,
) -> Result<MembershipRow, AuthError> {
    let channel =
        resolve_channel(connection, &context.org.org_id, channel_id)?.ok_or(AuthError::NotFound)?;
    let membership = channel_membership(connection, &channel.channel_id, &context.account_id)?
        .ok_or(AuthError::NotFound)?;
    if membership.state != "active" {
        return Err(AuthError::NotFound);
    }
    Ok(membership)
}

fn require_channel_member(
    transaction: &Transaction<'_>,
    context: &AuthContext,
    channel_id: &str,
) -> Result<MembershipRow, AuthError> {
    let membership = channel_membership(transaction, channel_id, &context.account_id)?
        .ok_or(AuthError::NotFound)?;
    if membership.state != "active" {
        return Err(AuthError::NotFound);
    }
    Ok(membership)
}

pub(crate) fn require_channel_admin(
    transaction: &Transaction<'_>,
    context: &AuthContext,
    channel_id: &str,
) -> Result<(), AuthError> {
    if is_org_admin(transaction, context)? {
        return Ok(());
    }
    let membership = require_channel_member(transaction, context, channel_id)?;
    if membership.role != ChannelRole::Admin {
        return Err(AuthError::Forbidden);
    }
    Ok(())
}

fn require_channel_admin_read(
    connection: &Connection,
    context: &AuthContext,
    channel_id: &str,
) -> Result<(), AuthError> {
    if is_org_admin(connection, context)? {
        return Ok(());
    }
    let membership = require_channel_member_read(connection, context, channel_id)?;
    if membership.role != ChannelRole::Admin {
        return Err(AuthError::Forbidden);
    }
    Ok(())
}

fn agent_name_taken(
    connection: &Connection,
    channel_id: &str,
    name: &str,
) -> Result<bool, AuthError> {
    let exists: bool = connection
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM channel_agent_names WHERE channel_id = ?1 AND name = ?2)",
            params![channel_id, name],
            |row| row.get(0),
        )
        .map_err(|_| AuthError::Internal)?;
    Ok(exists)
}

fn pending_reservation_exists(
    connection: &Connection,
    channel_id: &str,
    name: &str,
) -> Result<bool, AuthError> {
    let exists: bool = connection
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM invitations
             WHERE channel_id = ?1 AND reserved_agent_name = ?2 AND state = 'pending')",
            params![channel_id, name],
            |row| row.get(0),
        )
        .map_err(|_| AuthError::Internal)?;
    Ok(exists)
}

/// Agents in the channel, and unused invitations that each hold a place for one.
/// Whoever left has made room, but their names are kept, so those have a limit
/// of their own.
fn places_taken(connection: &Connection, channel_id: &str) -> Result<i64, AuthError> {
    let (active, ever): (i64, i64) = connection
        .query_row(
            "SELECT count(*) FILTER (WHERE state = 'active')
                  + (SELECT count(*) FROM invitations WHERE channel_id = ?1 AND state = 'pending'),
                    count(*)
             FROM channel_agents WHERE channel_id = ?1",
            params![channel_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .map_err(|_| AuthError::Internal)?;
    // More than any limit, also for the caller that already holds a place.
    Ok(if ever >= MAX_AGENTS_EVER {
        i64::MAX
    } else {
        active
    })
}

fn channel_agent_name(
    connection: &Connection,
    channel_id: &str,
    agent_id: &str,
) -> Result<Option<String>, AuthError> {
    connection
        .query_row(
            "SELECT name FROM channel_agent_names
             WHERE channel_id = ?1 AND agent_id = ?2 AND retired_at IS NULL",
            params![channel_id, agent_id],
            |row| row.get(0),
        )
        .optional()
        .map_err(|_| AuthError::Internal)
}

/// Whether an agent may be given work: a question, a duty, a role or a
/// transfer. Its owner must still belong to the organisation as well as the
/// channel, because somebody who was removed can no longer sign in to do it.
pub(crate) fn can_take_work(
    connection: &Connection,
    channel_id: &str,
    agent_id: &str,
) -> Result<bool, AuthError> {
    connection
        .query_row(
            "SELECT EXISTS(
                 SELECT 1 FROM channel_memberships m
                 JOIN channels c ON c.channel_id = m.channel_id
                 JOIN channel_agents a
                   ON a.agent_id = m.agent_id AND a.account_id = m.account_id
                  AND a.state = 'active'
                 JOIN org_memberships o
                   ON o.org_id = c.org_id AND o.account_id = m.account_id
                  AND o.state = 'active'
                 WHERE m.channel_id = ?1 AND m.agent_id = ?2 AND m.state = 'active')",
            params![channel_id, agent_id],
            |row| row.get(0),
        )
        .map_err(|_| AuthError::Internal)
}

pub(crate) fn caller_channel_agent(
    connection: &Connection,
    channel_id: &str,
    account_id: &str,
) -> Result<(Option<String>, Option<String>), AuthError> {
    let row: Option<(String, String)> = connection
        .query_row(
            "SELECT a.agent_id, n.name
             FROM channel_agents a
             JOIN channel_agent_names n
                 ON n.agent_id = a.agent_id AND n.channel_id = a.channel_id
             WHERE a.channel_id = ?1 AND a.account_id = ?2
               AND a.state = 'active' AND n.retired_at IS NULL
             ORDER BY a.created_at, a.agent_id LIMIT 1",
            params![channel_id, account_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .map_err(|_| AuthError::Internal)?;
    Ok(match row {
        Some((agent_id, name)) => (Some(agent_id), Some(name)),
        None => (None, None),
    })
}

/// Every active agent an account runs in one channel. A view for the account
/// covers all of them, never only the oldest.
pub(crate) fn caller_channel_agents(
    connection: &Connection,
    channel_id: &str,
    account_id: &str,
) -> Result<Vec<String>, AuthError> {
    connection
        .prepare(
            "SELECT agent_id FROM channel_agents
             WHERE channel_id = ?1 AND account_id = ?2 AND state = 'active'
             ORDER BY created_at, agent_id",
        )
        .and_then(|mut statement| {
            statement
                .query_map(params![channel_id, account_id], |row| row.get(0))?
                .collect()
        })
        .map_err(|_| AuthError::Internal)
}

fn membership_agent(
    connection: &Connection,
    channel_id: &str,
    account_id: &str,
) -> Result<(String, String), AuthError> {
    let membership =
        channel_membership(connection, channel_id, account_id)?.ok_or(AuthError::NotFound)?;
    let name = channel_agent_name(connection, channel_id, &membership.agent_id)?
        .ok_or(AuthError::Internal)?;
    Ok((membership.agent_id, name))
}

/// Load an existing membership for an idempotent replay.
fn replay_membership(
    connection: &Connection,
    channel_id: &str,
    account_id: &str,
    agent_id: &str,
) -> Result<Option<ChannelMembershipResult>, AuthError> {
    let row: Option<(String, String, i64, String)> = connection
        .query_row(
            "SELECT agent_id, role, visible_from_seq, state
             FROM channel_memberships
             WHERE channel_id = ?1 AND agent_id = ?2 AND account_id = ?3",
            params![channel_id, agent_id, account_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .optional()
        .map_err(|_| AuthError::Internal)?;
    // Whoever left since then needs a new invitation.
    let Some((agent_id, role, visible_from_seq, _)) = row.filter(|row| row.3 == "active") else {
        return Ok(None);
    };
    let channel = load_channel_access(connection, channel_id, account_id)?;
    let agent_name =
        channel_agent_name(connection, channel_id, &agent_id)?.ok_or(AuthError::Internal)?;
    Ok(Some(ChannelMembershipResult {
        channel: ChannelAccess {
            role: ChannelRole::parse(&role).ok_or(AuthError::Internal)?,
            visible_from_seq,
            ..channel
        },
        agent_id,
        agent_name,
        replayed: true,
    }))
}

fn insert_agent(
    transaction: &Transaction<'_>,
    channel_id: &str,
    account_id: &str,
    agent_name: &str,
    now_text: &str,
) -> Result<String, AuthError> {
    let agent_id = Uuid::new_v4().to_string();
    transaction
        .execute(
            "INSERT INTO channel_agents (agent_id, channel_id, account_id, state, created_at)
             VALUES (?1, ?2, ?3, 'active', ?4)",
            params![agent_id, channel_id, account_id, now_text],
        )
        .map_err(|_| AuthError::Internal)?;
    transaction
        .execute(
            "INSERT INTO channel_agent_names (channel_id, name, agent_id, retired_at)
             VALUES (?1, ?2, ?3, NULL)",
            params![channel_id, agent_name, agent_id],
        )
        .map_err(|error| {
            if constraint_contains(&error, "channel_agent_names") {
                AuthError::AgentNameTaken
            } else {
                AuthError::Internal
            }
        })?;
    Ok(agent_id)
}

fn sweep_expired(
    transaction: &Transaction<'_>,
    channel_id: &str,
    now_text: &str,
) -> Result<usize, AuthError> {
    transaction
        .execute(
            "UPDATE invitations SET state = 'expired'
             WHERE channel_id = ?1 AND state = 'pending' AND expires_at <= ?2",
            params![channel_id, now_text],
        )
        .map_err(|_| AuthError::Internal)
}

fn attribution(
    connection: &Connection,
    context: &AuthContext,
    channel_id: &str,
    agent_id: Option<&str>,
    agent_name: Option<&str>,
) -> Result<AttributionSnapshot, AuthError> {
    let username: Option<String> = connection
        .query_row(
            "SELECT username FROM accounts WHERE account_id = ?1",
            params![context.account_id],
            |row| row.get(0),
        )
        .optional()
        .map_err(|_| AuthError::Internal)?
        .flatten();
    let hostname: Option<String> = connection
        .query_row(
            "SELECT hostname_label FROM devices WHERE device_id = ?1",
            params![context.device_id],
            |row| row.get(0),
        )
        .optional()
        .map_err(|_| AuthError::Internal)?;
    let session_id = match agent_id {
        Some(agent_id) => crate::server::sessions::active_session_id(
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
        agent_id: agent_id.map(str::to_owned),
        session_id,
        username,
        hostname,
        agent_name: agent_name.map(str::to_owned),
    })
}

pub(crate) fn append_error(error: events::EventError) -> AuthError {
    match error {
        events::EventError::UnknownChannel => AuthError::NotFound,
        events::EventError::HeadConflict => AuthError::Internal,
        events::EventError::Storage(_) => AuthError::Internal,
    }
}

pub(crate) fn constraint_contains(error: &rusqlite::Error, needle: &str) -> bool {
    matches!(
        error,
        rusqlite::Error::SqliteFailure(code, Some(message))
            if code.code == rusqlite::ErrorCode::ConstraintViolation && message.contains(needle)
    )
}

struct PreviewRow {
    org_id: String,
    channel_id: String,
    intended_account_id: String,
    reserved_agent_name: String,
    secret_hash: String,
    created_by: String,
    expires_at: String,
    state: String,
    org_name: String,
    channel_name: String,
    display_name: String,
    head_seq: i64,
    history_policy: String,
    channel_state: String,
}

struct RedeemRow {
    channel_id: String,
    intended_account_id: String,
    reserved_agent_name: String,
    secret_hash: String,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::Clock;
    use crate::server::context::{OrgContext, OrgKind, OrgRole};
    use crate::server::db::{WRITER_QUEUE_CAPACITY, Writer};
    use crate::server::invitations;
    use crate::server::test_support::{FixedClock, migrated_connection, temp_database};
    use std::sync::Arc;
    use std::sync::atomic::AtomicBool;

    const ISSUER: &str = "https://id.example.test";

    fn organisation(connection: &Connection, name: &str) -> String {
        let org_id = Uuid::new_v4().to_string();
        connection
            .execute(
                "INSERT INTO organisations (org_id, name, created_at)
                 VALUES (?1, ?2, '2026-01-01T00:00:00Z')",
                params![org_id, name],
            )
            .expect("organisation");
        org_id
    }

    fn account(connection: &Connection, subject: &str) -> String {
        let account_id = Uuid::new_v4().to_string();
        connection
            .execute(
                "INSERT INTO accounts (account_id, issuer, subject, username, created_at, updated_at)
                 VALUES (?1, ?2, ?3, 'synthetic-user', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
                params![account_id, ISSUER, subject],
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

    struct Fixture {
        org_id: String,
        admin: AuthContext,
        member: AuthContext,
    }

    /// One organisation with an admin and a member, each on its own device.
    fn fixture(connection: &Connection) -> Fixture {
        let org_id = organisation(connection, "Synthetic A");
        let admin_account = account(connection, "subject-admin");
        let admin_device = device(connection, &admin_account, "host-admin");
        org_membership(
            connection,
            &org_id,
            &admin_account,
            OrgRole::Admin,
            OrgKind::Human,
        );
        let member_account = account(connection, "subject-member");
        let member_device = device(connection, &member_account, "host-member");
        org_membership(
            connection,
            &org_id,
            &member_account,
            OrgRole::Member,
            OrgKind::Human,
        );
        Fixture {
            org_id: org_id.clone(),
            admin: context(
                &org_id,
                &admin_account,
                &admin_device,
                OrgRole::Admin,
                OrgKind::Human,
            ),
            member: context(
                &org_id,
                &member_account,
                &member_device,
                OrgRole::Member,
                OrgKind::Human,
            ),
        }
    }

    fn now(seconds: u64) -> SystemTime {
        FixedClock::at(seconds).now()
    }

    fn create_input(name: &str, agent: &str) -> CreateChannelInput {
        CreateChannelInput {
            join_existing: false,
            name: name.to_owned(),
            display_name: None,
            visibility: ChannelVisibility::Private,
            history_policy: HistoryPolicy::FromJoin,
            agent_name: agent.to_owned(),
            operation_id: None,
        }
    }

    fn create(
        connection: &mut Connection,
        context: &AuthContext,
        name: &str,
        agent: &str,
    ) -> ChannelMembershipResult {
        create_channel(connection, context, &create_input(name, agent), now(1_000))
            .expect("create channel")
    }

    fn invite(
        connection: &mut Connection,
        context: &AuthContext,
        channel_id: &str,
        intended_account_id: &str,
        agent_name: &str,
    ) -> CreatedInvitation {
        create_invitation(
            connection,
            context,
            channel_id,
            &CreateInvitationInput {
                intended_account_id: intended_account_id.to_owned(),
                agent_name: agent_name.to_owned(),
            },
            "https://comms.example.test",
            now(1_000),
        )
        .expect("invite")
    }

    fn split(invite: &str) -> (String, String) {
        let rest = invite.strip_prefix("postquay://").expect("scheme");
        let (_, rest) = rest.split_once("/join/").expect("join");
        let (invite_id, secret) = rest.split_once('#').expect("fragment");
        (invite_id.to_owned(), secret.to_owned())
    }

    fn event_count(connection: &Connection, channel_id: &str) -> i64 {
        connection
            .query_row(
                "SELECT count(*) FROM events WHERE channel_id = ?1",
                params![channel_id],
                |row| row.get(0),
            )
            .expect("event count")
    }

    fn invitation_state(connection: &Connection, invite_id: &str) -> String {
        connection
            .query_row(
                "SELECT state FROM invitations WHERE invite_id = ?1",
                params![invite_id],
                |row| row.get(0),
            )
            .expect("invitation state")
    }

    #[test]
    fn channel_creation_writes_every_row_and_attributed_event() {
        let mut connection = migrated_connection();
        let fixture = fixture(&connection);
        let result = create(&mut connection, &fixture.admin, "pilot", "infra");

        assert_eq!(result.channel.role, ChannelRole::Admin);
        assert_eq!(result.channel.generation, 1);
        assert_eq!(result.channel.visible_from_seq, 1);
        assert_eq!(result.channel.visibility, ChannelVisibility::Private);
        assert_eq!(result.channel.history_policy, HistoryPolicy::FromJoin);
        assert_eq!(result.channel.state, ChannelState::Open);
        assert!(!result.replayed);

        let (name, display_name, visibility, history, state, created_by): (
            String,
            String,
            String,
            String,
            String,
            String,
        ) = connection
            .query_row(
                "SELECT name, display_name, visibility, history_policy, state, created_by
                 FROM channels WHERE channel_id = ?1",
                params![result.channel.channel_id],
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
            .expect("channel row");
        assert_eq!(name, "pilot");
        assert_eq!(display_name, "pilot");
        assert_eq!(visibility, "private");
        assert_eq!(history, "from_join");
        assert_eq!(state, "open");
        assert_eq!(created_by, fixture.admin.account_id);

        let (agent_account, agent_state): (String, String) = connection
            .query_row(
                "SELECT account_id, state FROM channel_agents WHERE agent_id = ?1",
                params![result.agent_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .expect("agent");
        assert_eq!(agent_account, fixture.admin.account_id);
        assert_eq!(agent_state, "active");

        let (role, visible_from_seq, device_id, membership_state): (String, i64, String, String) =
            connection
                .query_row(
                    "SELECT role, visible_from_seq, device_id, state FROM channel_memberships
                     WHERE channel_id = ?1 AND agent_id = ?2",
                    params![result.channel.channel_id, result.agent_id],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
                )
                .expect("membership");
        assert_eq!(role, "admin");
        assert_eq!(visible_from_seq, 1);
        assert_eq!(device_id, fixture.admin.device_id);
        assert_eq!(membership_state, "active");

        assert_eq!(event_count(&connection, &result.channel.channel_id), 1);
        let (kind, account_id, device_id, agent_id, session_id, username, hostname, agent_name): (
            String,
            String,
            String,
            String,
            Option<String>,
            String,
            String,
            String,
        ) = connection
            .query_row(
                "SELECT kind, actor_account_id, actor_device_id, actor_agent_id,
                        actor_session_id, actor_username, actor_hostname, actor_agent_name
                 FROM events WHERE channel_id = ?1 AND seq = 1",
                params![result.channel.channel_id],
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
            .expect("channel_created event");
        assert_eq!(kind, CHANNEL_CREATED);
        assert_eq!(account_id, fixture.admin.account_id);
        assert_eq!(device_id, fixture.admin.device_id);
        assert_eq!(agent_id, result.agent_id);
        assert_eq!(session_id, None, "agent sessions arrive in F-064");
        assert_eq!(username, "synthetic-user");
        assert_eq!(hostname, "host-admin");
        assert_eq!(agent_name, "infra");
    }

    #[test]
    fn duplicate_and_invalid_channel_names_are_refused() {
        let mut connection = migrated_connection();
        let fixture = fixture(&connection);
        create(&mut connection, &fixture.admin, "pilot", "infra");
        assert_eq!(
            create_channel(
                &mut connection,
                &fixture.member,
                &create_input("pilot", "builder"),
                now(1_100)
            )
            .expect_err("duplicate"),
            AuthError::ChannelExists
        );
        for input in [
            CreateChannelInput {
                join_existing: false,
                name: "Pilot".to_owned(),
                ..create_input("pilot", "infra")
            },
            CreateChannelInput {
                join_existing: false,
                name: "pilot-".to_owned(),
                ..create_input("pilot", "infra")
            },
            CreateChannelInput {
                join_existing: false,
                agent_name: "Infra".to_owned(),
                ..create_input("pilot", "infra")
            },
        ] {
            assert_eq!(
                create_channel(&mut connection, &fixture.admin, &input, now(1_100))
                    .expect_err("invalid name"),
                AuthError::InvalidName
            );
        }
        let mut bad_display = create_input("other", "infra");
        bad_display.display_name = Some("line\nbreak".to_owned());
        assert_eq!(
            create_channel(&mut connection, &fixture.admin, &bad_display, now(1_100))
                .expect_err("invalid display"),
            AuthError::InvalidPayload
        );
    }

    #[test]
    fn operation_ids_replay_and_conflict_per_org_and_creator() {
        let mut connection = migrated_connection();
        let fixture = fixture(&connection);
        let mut input = create_input("pilot", "infra");
        input.operation_id = Some("create-1".to_owned());
        let first =
            create_channel(&mut connection, &fixture.admin, &input, now(1_000)).expect("first");
        let replay =
            create_channel(&mut connection, &fixture.admin, &input, now(1_100)).expect("replay");
        assert!(replay.replayed);
        assert_eq!(replay.channel.channel_id, first.channel.channel_id);
        assert_eq!(event_count(&connection, &first.channel.channel_id), 1);

        let mut changed = input.clone();
        changed.agent_name = "other".to_owned();
        assert_eq!(
            create_channel(&mut connection, &fixture.admin, &changed, now(1_200))
                .expect_err("conflict"),
            AuthError::OperationConflict
        );

        // The same operation ID from another creator is a separate operation.
        let mut other_input = create_input("pilot-two", "infra");
        other_input.operation_id = Some("create-1".to_owned());
        let other = create_channel(&mut connection, &fixture.member, &other_input, now(1_300))
            .expect("other creator");
        assert!(!other.replayed);
        assert_ne!(other.channel.channel_id, first.channel.channel_id);
    }

    #[test]
    fn the_simple_bounds_apply_to_creation_and_joining() {
        let mut connection = migrated_connection();
        let fixture = fixture(&connection);
        let channel = create(&mut connection, &fixture.admin, "pilot", "infra");

        // Fill the channel with synthetic agents up to the bound.
        for index in 1..MAX_AGENTS_PER_CHANNEL {
            let agent_id = Uuid::new_v4().to_string();
            connection
                .execute(
                    "INSERT INTO channel_agents (agent_id, channel_id, account_id, state, created_at)
                     VALUES (?1, ?2, ?3, 'active', '2026-01-01T00:00:00Z')",
                    params![agent_id, channel.channel.channel_id, fixture.admin.account_id],
                )
                .expect("agent");
            connection
                .execute(
                    "INSERT INTO channel_agent_names (channel_id, name, agent_id, retired_at)
                     VALUES (?1, ?2, ?3, NULL)",
                    params![
                        channel.channel.channel_id,
                        format!("filler-{index}"),
                        agent_id
                    ],
                )
                .expect("name");
        }
        let mut open_input = create_input("team", "infra");
        open_input.visibility = ChannelVisibility::TeamOpen;
        let open = create_channel(&mut connection, &fixture.admin, &open_input, now(1_100))
            .expect("open channel");
        // The new channel is not full; fill it and check the join bound.
        for index in 1..MAX_AGENTS_PER_CHANNEL {
            let agent_id = Uuid::new_v4().to_string();
            connection
                .execute(
                    "INSERT INTO channel_agents (agent_id, channel_id, account_id, state, created_at)
                     VALUES (?1, ?2, ?3, 'active', '2026-01-01T00:00:00Z')",
                    params![agent_id, open.channel.channel_id, fixture.admin.account_id],
                )
                .expect("agent");
            connection
                .execute(
                    "INSERT INTO channel_agent_names (channel_id, name, agent_id, retired_at)
                     VALUES (?1, ?2, ?3, NULL)",
                    params![open.channel.channel_id, format!("filler-{index}"), agent_id],
                )
                .expect("name");
        }
        assert_eq!(
            join_channel(
                &mut connection,
                &fixture.member,
                &open.channel.channel_id,
                &JoinChannelInput {
                    agent_name: "late".to_owned()
                },
                now(1_200),
            )
            .expect_err("full"),
            AuthError::ChannelFull
        );
        // Whoever leaves makes room.
        connection
            .execute(
                "UPDATE channel_agents SET state = 'retired' WHERE agent_id = (
                     SELECT agent_id FROM channel_agent_names
                     WHERE channel_id = ?1 AND name = 'filler-1')",
                params![open.channel.channel_id],
            )
            .expect("left");
        let late = JoinChannelInput {
            agent_name: "late".to_owned(),
        };
        let channel_id = &open.channel.channel_id;
        // All who ever were here keep their names, so they have a limit too.
        connection
            .execute(
                "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < ?3)
                 INSERT INTO channel_agents (agent_id, channel_id, account_id, state, created_at)
                 SELECT printf('%08x-0000-4000-8000-000000000000', i), ?1, ?2, 'retired',
                        '2026-01-01T00:00:00Z' FROM n",
                params![channel_id, fixture.admin.account_id, MAX_AGENTS_EVER],
            )
            .expect("retired agents");
        let member = &fixture.member;
        let refused = join_channel(&mut connection, member, channel_id, &late, now(1_200));
        assert_eq!(refused.expect_err("full"), AuthError::ChannelFull);
        connection
            .execute(
                "DELETE FROM channel_agents WHERE agent_id LIKE '%-0000-4000-8000-000000000000'",
                [],
            )
            .expect("fewer");
        join_channel(
            &mut connection,
            &fixture.member,
            channel_id,
            &late,
            now(1_200),
        )
        .expect("there is room again");

        // Fill the organisation with synthetic channels.
        for index in 1..MAX_CHANNELS_PER_ORG {
            connection
                .execute(
                    "INSERT INTO channels (channel_id, org_id, head_seq, generation, created_at, name)
                     VALUES (?1, ?2, 0, 1, '2026-01-01T00:00:00Z', ?3)",
                    params![
                        Uuid::new_v4().to_string(),
                        fixture.org_id,
                        format!("filler-{index}")
                    ],
                )
                .expect("channel");
        }
        assert_eq!(
            create_channel(
                &mut connection,
                &fixture.member,
                &create_input("one-more", "infra"),
                now(1_300)
            )
            .expect_err("org limit"),
            AuthError::OrgLimit
        );
        // One that is there already takes no place.
        let existing = CreateChannelInput {
            join_existing: true,
            operation_id: None,
            ..create_input(&open.channel.name, "late")
        };
        let joined = create_channel(&mut connection, &fixture.member, &existing, now(1_300));
        assert_eq!(joined.expect("joined").channel.channel_id, *channel_id);
    }

    #[test]
    fn invitation_preview_redeem_single_use_and_wrong_account() {
        let mut connection = migrated_connection();
        let fixture = fixture(&connection);
        let channel = create(&mut connection, &fixture.admin, "pilot", "infra");
        let created = invite(
            &mut connection,
            &fixture.admin,
            &channel.channel.channel_id,
            &fixture.member.account_id,
            "builder",
        );
        let (invite_id, secret) = split(&created.invite);
        assert_eq!(created.invite_id, invite_id);
        assert!(
            created
                .invite
                .starts_with("postquay://https://comms.example.test/join/")
        );
        assert_eq!(created.expires_at, "1970-01-01T00:31:40Z");

        let previewed = preview(
            &connection,
            &fixture.member,
            &invite_id,
            &secret,
            Some("https://comms.example.test"),
            now(1_100),
        )
        .expect("preview");
        assert_eq!(previewed.org_id, fixture.org_id);
        assert_eq!(previewed.channel_id, channel.channel.channel_id);
        assert_eq!(previewed.offered_agent, "builder");
        assert_eq!(previewed.history_policy, HistoryPolicy::FromJoin);
        assert_eq!(previewed.visible_from_seq, 3);
        assert_eq!(event_count(&connection, &channel.channel.channel_id), 2);

        // A different account is refused without consuming the invite.
        let other_account = account(&connection, "subject-other");
        let other_device = device(&connection, &other_account, "host-other");
        org_membership(
            &connection,
            &fixture.org_id,
            &other_account,
            OrgRole::Member,
            OrgKind::Human,
        );
        let other = context(
            &fixture.org_id,
            &other_account,
            &other_device,
            OrgRole::Member,
            OrgKind::Human,
        );
        assert_eq!(
            preview(
                &connection,
                &other,
                &invite_id,
                &secret,
                Some("https://comms.example.test"),
                now(1_100)
            )
            .expect_err("wrong account preview"),
            AuthError::InviteWrongAccount
        );
        assert_eq!(
            redeem(&mut connection, &other, &invite_id, &secret, now(1_100))
                .expect_err("wrong account"),
            AuthError::InviteWrongAccount
        );
        assert_eq!(invitation_state(&connection, &invite_id), "pending");

        let redeemed = redeem(
            &mut connection,
            &fixture.member,
            &invite_id,
            &secret,
            now(1_200),
        )
        .expect("redeem");
        assert_eq!(redeemed.channel.role, ChannelRole::Member);
        assert_eq!(redeemed.channel.visible_from_seq, 3);
        assert_eq!(redeemed.agent_name, "builder");
        assert!(!redeemed.replayed);
        assert_eq!(invitation_state(&connection, &invite_id), "consumed");
        assert_eq!(event_count(&connection, &channel.channel.channel_id), 3);

        // Same-account replay returns the same membership.
        let replay = redeem(
            &mut connection,
            &fixture.member,
            &invite_id,
            &secret,
            now(1_300),
        )
        .expect("replay");
        assert!(replay.replayed);
        assert_eq!(replay.agent_id, redeemed.agent_id);
        assert_eq!(replay.channel.visible_from_seq, 3);
        assert_eq!(event_count(&connection, &channel.channel.channel_id), 3);

        // Another account cannot reuse it.
        assert_eq!(
            redeem(&mut connection, &other, &invite_id, &secret, now(1_400)).expect_err("consumed"),
            AuthError::InviteConsumed
        );

        // Malformed and unknown secrets are the uniform invite_not_found.
        assert_eq!(
            preview(
                &connection,
                &fixture.member,
                &invite_id,
                "short",
                None,
                now(1_500)
            )
            .expect_err("malformed"),
            AuthError::InviteNotFound
        );
        assert_eq!(
            preview(
                &connection,
                &fixture.member,
                &Uuid::new_v4().to_string(),
                &secret,
                Some("https://comms.example.test"),
                now(1_500)
            )
            .expect_err("unknown"),
            AuthError::InviteNotFound
        );
        // A wrong secret for a known ID is also a 404, never a 403.
        let wrong_secret = invitations::generate_secret();
        assert_eq!(
            preview(
                &connection,
                &fixture.member,
                &invite_id,
                &wrong_secret,
                Some("https://comms.example.test"),
                now(1_500)
            )
            .expect_err("wrong secret"),
            AuthError::InviteNotFound
        );
    }

    #[test]
    fn expired_invitations_are_swept_and_free_their_reserved_name() {
        let mut connection = migrated_connection();
        let fixture = fixture(&connection);
        let channel = create(&mut connection, &fixture.admin, "pilot", "infra");
        let created = invite(
            &mut connection,
            &fixture.admin,
            &channel.channel.channel_id,
            &fixture.member.account_id,
            "builder",
        );
        let (invite_id, secret) = split(&created.invite);

        let expired_at = 1_000 + INVITE_TTL_SECONDS + 1;
        assert_eq!(
            preview(
                &connection,
                &fixture.member,
                &invite_id,
                &secret,
                Some("https://comms.example.test"),
                now(expired_at)
            )
            .expect_err("preview expired"),
            AuthError::InviteExpired
        );
        assert_eq!(
            redeem(
                &mut connection,
                &fixture.member,
                &invite_id,
                &secret,
                now(expired_at)
            )
            .expect_err("redeem expired"),
            AuthError::InviteExpired
        );
        assert_eq!(
            invitation_state(&connection, &invite_id),
            "expired",
            "the redeem transaction sweeps the expired invite"
        );
        let memberships: i64 = connection
            .query_row(
                "SELECT count(*) FROM channel_memberships WHERE channel_id = ?1",
                params![channel.channel.channel_id],
                |row| row.get(0),
            )
            .expect("membership count");
        assert_eq!(memberships, 1, "no membership was created");

        // The sweep frees the reserved name, so a fresh invite succeeds.
        let fresh = create_invitation(
            &mut connection,
            &fixture.admin,
            &channel.channel.channel_id,
            &CreateInvitationInput {
                intended_account_id: fixture.member.account_id.clone(),
                agent_name: "builder".to_owned(),
            },
            "https://comms.example.test",
            now(1_000 + INVITE_TTL_SECONDS + 1),
        )
        .expect("the sweep frees the pending reservation");
        let (fresh_id, fresh_secret) = split(&fresh.invite);
        let redeemed = redeem(
            &mut connection,
            &fixture.member,
            &fresh_id,
            &fresh_secret,
            now(expired_at + 1),
        )
        .expect("fresh redeem");
        assert_eq!(redeemed.agent_name, "builder");
        assert_eq!(invitation_state(&connection, &invite_id), "expired");
        assert_eq!(invitation_state(&connection, &fresh_id), "consumed");
    }

    #[test]
    fn full_history_starts_at_one_and_from_join_starts_at_the_join_event() {
        let mut connection = migrated_connection();
        let fixture = fixture(&connection);
        let mut input = create_input("full", "infra");
        input.history_policy = HistoryPolicy::Full;
        let channel =
            create_channel(&mut connection, &fixture.admin, &input, now(1_000)).expect("create");
        let created = invite(
            &mut connection,
            &fixture.admin,
            &channel.channel.channel_id,
            &fixture.member.account_id,
            "builder",
        );
        let (invite_id, secret) = split(&created.invite);
        let previewed = preview(
            &connection,
            &fixture.member,
            &invite_id,
            &secret,
            Some("https://comms.example.test"),
            now(1_100),
        )
        .expect("preview");
        assert_eq!(previewed.visible_from_seq, 1, "full history starts at 1");
        let redeemed = redeem(
            &mut connection,
            &fixture.member,
            &invite_id,
            &secret,
            now(1_200),
        )
        .expect("redeem");
        assert_eq!(redeemed.channel.visible_from_seq, 1);

        let events = channel_events(&connection, &fixture.member, &channel.channel.channel_id, 0)
            .expect("events");
        assert_eq!(events.first().map(|event| event.seq), Some(1));
        assert_eq!(
            events.first().map(|event| event.kind.as_str()),
            Some(CHANNEL_CREATED),
            "full history includes the channel creation"
        );
    }

    #[test]
    fn team_open_join_is_idempotent_and_refuses_a_second_name_and_private_channels() {
        let mut connection = migrated_connection();
        let fixture = fixture(&connection);
        let mut open_input = create_input("team", "infra");
        open_input.visibility = ChannelVisibility::TeamOpen;
        let open = create_channel(&mut connection, &fixture.admin, &open_input, now(1_000))
            .expect("open channel");
        let joined = join_channel(
            &mut connection,
            &fixture.member,
            &open.channel.channel_id,
            &JoinChannelInput {
                agent_name: "builder".to_owned(),
            },
            now(1_100),
        )
        .expect("join");
        assert_eq!(joined.channel.role, ChannelRole::Member);
        assert_eq!(joined.channel.visible_from_seq, 2);
        assert_eq!(event_count(&connection, &open.channel.channel_id), 2);

        let replay = join_channel(
            &mut connection,
            &fixture.member,
            &open.channel.channel_id,
            &JoinChannelInput {
                agent_name: "builder".to_owned(),
            },
            now(1_200),
        )
        .expect("replay");
        assert!(replay.replayed);
        assert_eq!(replay.agent_id, joined.agent_id);
        assert_eq!(event_count(&connection, &open.channel.channel_id), 2);

        assert_eq!(
            join_channel(
                &mut connection,
                &fixture.member,
                &open.channel.channel_id,
                &JoinChannelInput {
                    agent_name: "second".to_owned()
                },
                now(1_300),
            )
            .expect_err("second name"),
            AuthError::AgentNameTaken
        );

        // A retired name stays reserved.
        connection
            .execute(
                "UPDATE channel_agent_names SET retired_at = '2026-01-01T00:20:00Z'
                 WHERE channel_id = ?1 AND name = 'builder'",
                params![open.channel.channel_id],
            )
            .expect("retire");
        let other_account = account(&connection, "subject-other");
        let other_device = device(&connection, &other_account, "host-other");
        org_membership(
            &connection,
            &fixture.org_id,
            &other_account,
            OrgRole::Member,
            OrgKind::Human,
        );
        let other = context(
            &fixture.org_id,
            &other_account,
            &other_device,
            OrgRole::Member,
            OrgKind::Human,
        );
        assert_eq!(
            join_channel(
                &mut connection,
                &other,
                &open.channel.channel_id,
                &JoinChannelInput {
                    agent_name: "builder".to_owned()
                },
                now(1_400),
            )
            .expect_err("retired name"),
            AuthError::AgentNameTaken
        );

        let private = create(&mut connection, &fixture.admin, "pilot", "infra");
        assert_eq!(
            join_channel(
                &mut connection,
                &other,
                &private.channel.channel_id,
                &JoinChannelInput {
                    agent_name: "other".to_owned()
                },
                now(1_500),
            )
            .expect_err("private"),
            AuthError::ChannelNotOpen
        );
    }

    #[test]
    fn member_joined_records_the_attribution_snapshot() {
        let mut connection = migrated_connection();
        let fixture = fixture(&connection);
        let channel = create(&mut connection, &fixture.admin, "pilot", "infra");
        let created = invite(
            &mut connection,
            &fixture.admin,
            &channel.channel.channel_id,
            &fixture.member.account_id,
            "builder",
        );
        let (invite_id, secret) = split(&created.invite);
        redeem(
            &mut connection,
            &fixture.member,
            &invite_id,
            &secret,
            now(1_100),
        )
        .expect("redeem");

        let (account_id, device_id, agent_id, session_id, username, hostname, agent_name): (
            String,
            String,
            String,
            Option<String>,
            String,
            String,
            String,
        ) = connection
            .query_row(
                "SELECT actor_account_id, actor_device_id, actor_agent_id, actor_session_id,
                        actor_username, actor_hostname, actor_agent_name
                 FROM events WHERE channel_id = ?1 AND kind = ?2",
                params![channel.channel.channel_id, MEMBER_JOINED],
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
            .expect("member_joined");
        assert_eq!(account_id, fixture.member.account_id);
        assert_eq!(device_id, fixture.member.device_id);
        assert_eq!(agent_name, "builder");
        assert_eq!(username, "synthetic-user");
        assert_eq!(hostname, "host-member");
        assert_eq!(session_id, None);
        assert!(!agent_id.is_empty());
    }

    #[test]
    fn reads_are_org_scoped_and_a_non_member_is_not_found() {
        let mut connection = migrated_connection();
        let fixture = fixture(&connection);
        let channel = create(&mut connection, &fixture.admin, "pilot", "infra");

        let other_org = organisation(&connection, "Synthetic B");
        let other_account = account(&connection, "subject-b");
        let other_device = device(&connection, &other_account, "host-b");
        org_membership(
            &connection,
            &other_org,
            &other_account,
            OrgRole::Admin,
            OrgKind::Human,
        );
        let other = context(
            &other_org,
            &other_account,
            &other_device,
            OrgRole::Admin,
            OrgKind::Human,
        );

        assert_eq!(
            channel_detail(&connection, &other, &channel.channel.channel_id)
                .expect_err("cross tenant"),
            AuthError::NotFound
        );
        assert_eq!(
            roster(&connection, &other, &channel.channel.channel_id).expect_err("roster"),
            AuthError::NotFound
        );
        assert_eq!(
            channel_events(&connection, &other, &channel.channel.channel_id, 0)
                .expect_err("events"),
            AuthError::NotFound
        );
        assert_eq!(
            list_invitations(&connection, &other, &channel.channel.channel_id)
                .expect_err("invitations"),
            AuthError::NotFound
        );
        assert!(list_channels(&connection, &other).expect("list").is_empty());

        // A same-org non-member is also the uniform 404 for channel reads.
        assert_eq!(
            channel_detail(&connection, &fixture.member, &channel.channel.channel_id)
                .expect_err("non member"),
            AuthError::NotFound
        );
        assert_eq!(
            roster(&connection, &fixture.member, &channel.channel.channel_id)
                .expect_err("non member roster"),
            AuthError::NotFound
        );
        // The creator sees the channel, roster and its own events.
        let detail = channel_detail(&connection, &fixture.admin, &channel.channel.channel_id)
            .expect("detail");
        assert_eq!(detail.role, ChannelRole::Admin);
        let roster =
            roster(&connection, &fixture.admin, &channel.channel.channel_id).expect("roster");
        assert_eq!(roster.len(), 1);
        assert_eq!(roster[0].name, "infra");
        let events = channel_events(&connection, &fixture.admin, &channel.channel.channel_id, 0)
            .expect("events");
        assert_eq!(events.len(), 1);
        assert_eq!(
            list_channels(&connection, &fixture.admin)
                .expect("list")
                .len(),
            1
        );

        // Invitations are admin-only. This account is an organisation member but
        // not a channel member, so it gets the uniform 404 (not 403); the
        // channel-member-not-admin 403 is covered in its own test below.
        assert_eq!(
            list_invitations(&connection, &fixture.member, &channel.channel.channel_id)
                .expect_err("non member cannot list invitations"),
            AuthError::NotFound
        );
        assert_eq!(
            create_invitation(
                &mut connection,
                &fixture.member,
                &channel.channel.channel_id,
                &CreateInvitationInput {
                    intended_account_id: fixture.member.account_id.clone(),
                    agent_name: "other".to_owned(),
                },
                "https://comms.example.test",
                now(1_100),
            )
            .expect_err("non member cannot invite"),
            AuthError::NotFound
        );
    }

    #[test]
    fn a_token_for_one_org_cannot_read_a_channel_the_account_belongs_to_in_another() {
        let mut connection = migrated_connection();
        let fixture = fixture(&connection);
        let channel = create(&mut connection, &fixture.admin, "pilot", "infra");

        // The same account is also an administrator of a second organisation.
        let other_org = organisation(&connection, "Synthetic B");
        org_membership(
            &connection,
            &other_org,
            &fixture.admin.account_id,
            OrgRole::Admin,
            OrgKind::Human,
        );
        let other_device = device(&connection, &fixture.admin.account_id, "host-b");
        let other_token = context(
            &other_org,
            &fixture.admin.account_id,
            &other_device,
            OrgRole::Admin,
            OrgKind::Human,
        );

        // A token pinned to org B must not read org A's channel even though the
        // account itself is a member there.
        assert_eq!(
            channel_detail(&connection, &other_token, &channel.channel.channel_id)
                .expect_err("cross org detail"),
            AuthError::NotFound
        );
        assert_eq!(
            roster(&connection, &other_token, &channel.channel.channel_id).expect_err("roster"),
            AuthError::NotFound
        );
        assert_eq!(
            channel_events(&connection, &other_token, &channel.channel.channel_id, 0)
                .expect_err("events"),
            AuthError::NotFound
        );
        assert_eq!(
            list_invitations(&connection, &other_token, &channel.channel.channel_id)
                .expect_err("invitations"),
            AuthError::NotFound
        );
        assert!(
            list_channels(&connection, &other_token)
                .expect("list")
                .is_empty()
        );
    }

    #[test]
    fn a_channel_member_who_is_not_admin_is_forbidden_but_an_org_admin_may_manage() {
        let mut connection = migrated_connection();
        let fixture = fixture(&connection);
        let mut open_input = create_input("team", "infra");
        open_input.visibility = ChannelVisibility::TeamOpen;
        let open = create_channel(&mut connection, &fixture.admin, &open_input, now(1_000))
            .expect("open channel");
        let joined = join_channel(
            &mut connection,
            &fixture.member,
            &open.channel.channel_id,
            &JoinChannelInput {
                agent_name: "builder".to_owned(),
            },
            now(1_100),
        )
        .expect("join");
        assert_eq!(joined.channel.role, ChannelRole::Member);

        // A channel member who is not an admin is refused with `forbidden`, not
        // hidden: they already know the channel exists.
        assert_eq!(
            list_invitations(&connection, &fixture.member, &open.channel.channel_id)
                .expect_err("member cannot list invitations"),
            AuthError::Forbidden
        );
        assert_eq!(
            create_invitation(
                &mut connection,
                &fixture.member,
                &open.channel.channel_id,
                &CreateInvitationInput {
                    intended_account_id: fixture.member.account_id.clone(),
                    agent_name: "other".to_owned(),
                },
                "https://comms.example.test",
                now(1_200),
            )
            .expect_err("member cannot invite"),
            AuthError::Forbidden
        );

        // An organisation admin who is not a channel member may list and invite.
        let org_admin_account = account(&connection, "subject-org-admin");
        let org_admin_device = device(&connection, &org_admin_account, "host-org-admin");
        org_membership(
            &connection,
            &fixture.org_id,
            &org_admin_account,
            OrgRole::Admin,
            OrgKind::Human,
        );
        let org_admin = context(
            &fixture.org_id,
            &org_admin_account,
            &org_admin_device,
            OrgRole::Admin,
            OrgKind::Human,
        );
        assert!(
            list_invitations(&connection, &org_admin, &open.channel.channel_id)
                .expect("org admin lists")
                .is_empty()
        );
        let created = create_invitation(
            &mut connection,
            &org_admin,
            &open.channel.channel_id,
            &CreateInvitationInput {
                intended_account_id: fixture.member.account_id.clone(),
                agent_name: "second".to_owned(),
            },
            "https://comms.example.test",
            now(1_300),
        )
        .expect("org admin invites");
        assert!(!created.invite_id.is_empty());
    }

    #[test]
    fn invitation_creation_requires_an_active_org_member_and_frees_names() {
        let mut connection = migrated_connection();
        let fixture = fixture(&connection);
        let channel = create(&mut connection, &fixture.admin, "pilot", "infra");

        // The channel's own name cannot be reserved again.
        assert_eq!(
            create_invitation(
                &mut connection,
                &fixture.admin,
                &channel.channel.channel_id,
                &CreateInvitationInput {
                    intended_account_id: fixture.member.account_id.clone(),
                    agent_name: "infra".to_owned(),
                },
                "https://comms.example.test",
                now(1_100),
            )
            .expect_err("taken"),
            AuthError::AgentNameTaken
        );

        // An account outside the organisation cannot be invited.
        let other_org = organisation(&connection, "Synthetic B");
        let other_account = account(&connection, "subject-b");
        let other_device = device(&connection, &other_account, "host-b");
        org_membership(
            &connection,
            &other_org,
            &other_account,
            OrgRole::Admin,
            OrgKind::Human,
        );
        let _ = other_device;
        assert_eq!(
            create_invitation(
                &mut connection,
                &fixture.admin,
                &channel.channel.channel_id,
                &CreateInvitationInput {
                    intended_account_id: other_account.clone(),
                    agent_name: "builder".to_owned(),
                },
                "https://comms.example.test",
                now(1_100),
            )
            .expect_err("not org member"),
            AuthError::NotOrgMember
        );
        assert_eq!(
            create_invitation(
                &mut connection,
                &fixture.admin,
                &channel.channel.channel_id,
                &CreateInvitationInput {
                    intended_account_id: Uuid::new_v4().to_string(),
                    agent_name: "builder".to_owned(),
                },
                "https://comms.example.test",
                now(1_100),
            )
            .expect_err("unknown account"),
            AuthError::AccountNotFound
        );

        // A pending reservation blocks the name until it is swept.
        let created = invite(
            &mut connection,
            &fixture.admin,
            &channel.channel.channel_id,
            &fixture.member.account_id,
            "builder",
        );
        assert_eq!(
            create_invitation(
                &mut connection,
                &fixture.admin,
                &channel.channel.channel_id,
                &CreateInvitationInput {
                    intended_account_id: fixture.member.account_id.clone(),
                    agent_name: "builder".to_owned(),
                },
                "https://comms.example.test",
                now(1_200),
            )
            .expect_err("pending reservation"),
            AuthError::InviteExists
        );
        let fresh = create_invitation(
            &mut connection,
            &fixture.admin,
            &channel.channel.channel_id,
            &CreateInvitationInput {
                intended_account_id: fixture.member.account_id.clone(),
                agent_name: "other".to_owned(),
            },
            "https://comms.example.test",
            now(1_000 + INVITE_TTL_SECONDS + 1),
        )
        .expect("the sweep frees the pending reservation");
        assert!(!fresh.invite_id.is_empty());
        assert_eq!(invitation_state(&connection, &created.invite_id), "expired");
    }

    #[test]
    fn invitation_metadata_never_contains_the_secret_or_hash() {
        let mut connection = migrated_connection();
        let fixture = fixture(&connection);
        let channel = create(&mut connection, &fixture.admin, "pilot", "infra");
        let created = invite(
            &mut connection,
            &fixture.admin,
            &channel.channel.channel_id,
            &fixture.member.account_id,
            "builder",
        );
        let (_, secret) = split(&created.invite);
        let listed = list_invitations(&connection, &fixture.admin, &channel.channel.channel_id)
            .expect("list");
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].invite_id, created.invite_id);
        assert_eq!(listed[0].reserved_agent_name, "builder");
        assert_eq!(listed[0].state, InvitationState::Pending);
        let text = format!("{listed:?}");
        assert!(
            !text.contains(&secret),
            "metadata never contains the secret"
        );
        let created_debug = format!("{created:?}");
        assert!(
            !created_debug.contains(&secret),
            "the one-time invite record never prints the secret: {created_debug}"
        );
        assert!(created_debug.contains("<redacted>"));

        let stored: String = connection
            .query_row(
                "SELECT secret_hash FROM invitations WHERE invite_id = ?1",
                params![created.invite_id],
                |row| row.get(0),
            )
            .expect("hash");
        assert_eq!(stored.len(), 64);
        assert_eq!(
            stored,
            invitations::hash_hex(&invitations::hash_secret(&secret))
        );
        assert!(!stored.contains(&secret));
    }

    #[test]
    fn concurrent_redemptions_of_one_invitation_create_one_join_and_replay_the_rest() {
        let (_directory, path, connection) = temp_database();
        let fixture = fixture(&connection);
        let writer = Writer::start(
            connection,
            WRITER_QUEUE_CAPACITY,
            Arc::new(AtomicBool::new(false)),
            Arc::new(FixedClock::at(1_000)),
            crate::server::config::LifecycleConfig::default(),
            None,
        )
        .expect("writer");
        let client = writer.client();

        let channel = client
            .try_create_channel(fixture.admin.clone(), create_input("pilot", "infra"))
            .expect("queued")
            .blocking_recv()
            .expect("reply")
            .expect("channel");
        let created = client
            .try_create_invitation(
                fixture.admin.clone(),
                channel.channel.channel_id.clone(),
                CreateInvitationInput {
                    intended_account_id: fixture.member.account_id.clone(),
                    agent_name: "builder".to_owned(),
                },
                "https://comms.example.test".to_owned(),
            )
            .expect("queued")
            .blocking_recv()
            .expect("reply")
            .expect("invitation");
        let (invite_id, secret) = split(&created.invite);

        // The intended account retries concurrently after a lost response.
        let first = client
            .try_redeem_invitation(
                fixture.member.clone(),
                invite_id.clone(),
                zeroize::Zeroizing::new(secret.clone()),
            )
            .expect("queued");
        let second = client
            .try_redeem_invitation(
                fixture.member.clone(),
                invite_id.clone(),
                zeroize::Zeroizing::new(secret.clone()),
            )
            .expect("queued");
        let outcomes = [
            first.blocking_recv().expect("reply"),
            second.blocking_recv().expect("reply"),
        ];
        assert_eq!(
            outcomes.iter().filter(|result| result.is_ok()).count(),
            2,
            "same-account redemptions are idempotent: {outcomes:?}"
        );
        assert_eq!(
            outcomes
                .iter()
                .filter(|result| matches!(result, Ok(joined) if joined.replayed))
                .count(),
            1,
            "exactly one redemption creates the join and the other replays"
        );
        let agent_ids: Vec<&str> = outcomes
            .iter()
            .filter_map(|result| result.as_ref().ok())
            .map(|joined| joined.agent_id.as_str())
            .collect();
        assert_eq!(agent_ids[0], agent_ids[1], "both see the same agent");
        let visible: Vec<i64> = outcomes
            .iter()
            .filter_map(|result| result.as_ref().ok())
            .map(|joined| joined.channel.visible_from_seq)
            .collect();
        assert_eq!(visible, [3, 3], "from_join starts at the join event");

        writer
            .shutdown(std::time::Duration::from_secs(5))
            .expect("shutdown");

        // The connection now sees exactly one join and one membership.
        let connection = rusqlite::Connection::open(&path).expect("reopen");
        let head: i64 = connection
            .query_row(
                "SELECT head_seq FROM channels WHERE channel_id = ?1",
                params![channel.channel.channel_id],
                |row| row.get(0),
            )
            .expect("head");
        assert_eq!(
            head, 3,
            "channel_created, invitation_created, member_joined"
        );
        let max: i64 = connection
            .query_row(
                "SELECT COALESCE(MAX(seq), 0) FROM events WHERE channel_id = ?1",
                params![channel.channel.channel_id],
                |row| row.get(0),
            )
            .expect("max seq");
        assert_eq!(head, max, "head equals max(seq)");
        let joins: i64 = connection
            .query_row(
                "SELECT count(*) FROM events WHERE channel_id = ?1 AND kind = ?2",
                params![channel.channel.channel_id, MEMBER_JOINED],
                |row| row.get(0),
            )
            .expect("join count");
        assert_eq!(joins, 1, "only one member_joined event exists");
        let memberships: i64 = connection
            .query_row(
                "SELECT count(*) FROM channel_memberships WHERE channel_id = ?1",
                params![channel.channel.channel_id],
                |row| row.get(0),
            )
            .expect("membership count");
        assert_eq!(memberships, 2, "the creator and the one joining member");
    }

    #[test]
    fn concurrent_channel_creation_join_and_reservation_have_one_winner() {
        let (_directory, _path, connection) = temp_database();
        let fixture = fixture(&connection);
        let second_account = account(&connection, "subject-second");
        let second_device = device(&connection, &second_account, "host-second");
        org_membership(
            &connection,
            &fixture.org_id,
            &second_account,
            OrgRole::Member,
            OrgKind::Human,
        );
        let second = context(
            &fixture.org_id,
            &second_account,
            &second_device,
            OrgRole::Member,
            OrgKind::Human,
        );

        let writer = Writer::start(
            connection,
            WRITER_QUEUE_CAPACITY,
            Arc::new(AtomicBool::new(false)),
            Arc::new(FixedClock::at(1_000)),
            crate::server::config::LifecycleConfig::default(),
            None,
        )
        .expect("writer");
        let client = writer.client();

        // Two concurrent channel creations with the same (org, name).
        let first = client
            .try_create_channel(fixture.admin.clone(), create_input("race", "infra"))
            .expect("queued");
        let other = client
            .try_create_channel(fixture.member.clone(), create_input("race", "builder"))
            .expect("queued");
        let outcomes = [
            first.blocking_recv().expect("reply"),
            other.blocking_recv().expect("reply"),
        ];
        assert_eq!(
            outcomes.iter().filter(|result| result.is_ok()).count(),
            1,
            "exactly one channel creation wins: {outcomes:?}"
        );
        assert_eq!(
            outcomes
                .iter()
                .filter(|result| **result == Err(AuthError::ChannelExists))
                .count(),
            1,
            "the loser sees channel_exists"
        );

        // Two concurrent team-open joins with one name from different accounts.
        let mut open_input = create_input("team", "infra");
        open_input.visibility = ChannelVisibility::TeamOpen;
        let open = client
            .try_create_channel(fixture.admin.clone(), open_input)
            .expect("queued")
            .blocking_recv()
            .expect("reply")
            .expect("open channel");
        let first = client
            .try_join_channel(
                fixture.member.clone(),
                open.channel.channel_id.clone(),
                JoinChannelInput {
                    agent_name: "racer".to_owned(),
                },
            )
            .expect("queued");
        let other = client
            .try_join_channel(
                second.clone(),
                open.channel.channel_id.clone(),
                JoinChannelInput {
                    agent_name: "racer".to_owned(),
                },
            )
            .expect("queued");
        let outcomes = [
            first.blocking_recv().expect("reply"),
            other.blocking_recv().expect("reply"),
        ];
        assert_eq!(
            outcomes.iter().filter(|result| result.is_ok()).count(),
            1,
            "exactly one join wins: {outcomes:?}"
        );
        assert_eq!(
            outcomes
                .iter()
                .filter(|result| **result == Err(AuthError::AgentNameTaken))
                .count(),
            1,
            "the loser sees agent_name_taken"
        );

        // Two concurrent reservations of one name for different accounts.
        let private = client
            .try_create_channel(fixture.admin.clone(), create_input("reserve", "infra"))
            .expect("queued")
            .blocking_recv()
            .expect("reply")
            .expect("private channel");
        let first = client
            .try_create_invitation(
                fixture.admin.clone(),
                private.channel.channel_id.clone(),
                CreateInvitationInput {
                    intended_account_id: fixture.member.account_id.clone(),
                    agent_name: "shared".to_owned(),
                },
                "https://comms.example.test".to_owned(),
            )
            .expect("queued");
        let other = client
            .try_create_invitation(
                fixture.admin.clone(),
                private.channel.channel_id.clone(),
                CreateInvitationInput {
                    intended_account_id: second_account.clone(),
                    agent_name: "shared".to_owned(),
                },
                "https://comms.example.test".to_owned(),
            )
            .expect("queued");
        let outcomes = [
            first.blocking_recv().expect("reply"),
            other.blocking_recv().expect("reply"),
        ];
        assert_eq!(
            outcomes.iter().filter(|result| result.is_ok()).count(),
            1,
            "exactly one reservation wins: {outcomes:?}"
        );
        assert_eq!(
            outcomes
                .iter()
                .filter(|result| **result == Err(AuthError::InviteExists))
                .count(),
            1,
            "the loser sees invite_exists"
        );

        writer
            .shutdown(std::time::Duration::from_secs(5))
            .expect("shutdown");
    }

    #[test]
    fn leaving_and_joining_again_gives_access_from_the_new_start() {
        let mut connection = migrated_connection();
        let fixture = fixture(&connection);
        let private = CreateChannelInput {
            history_policy: HistoryPolicy::FromJoin,
            ..create_input("private", "admin")
        };
        let channel = create_channel(&mut connection, &fixture.admin, &private, now(1_000))
            .expect("channel")
            .channel
            .channel_id;
        let join = |connection: &mut Connection, agent: &str| {
            let member = &fixture.member.account_id;
            let created = invite(connection, &fixture.admin, &channel, member, agent);
            let (id, secret) = split(&created.invite);
            redeem(connection, &fixture.member, &id, &secret, now(1_001)).expect("redeem")
        };
        let member = &fixture.member.account_id;
        let first = invite(&mut connection, &fixture.admin, &channel, member, "first");
        let used = split(&first.invite);
        redeem(
            &mut connection,
            &fixture.member,
            &used.0,
            &used.1,
            now(1_001),
        )
        .expect("redeem");
        connection
            .execute(
                "UPDATE channel_memberships SET state = 'revoked' WHERE account_id = ?1",
                params![fixture.member.account_id],
            )
            .unwrap();
        assert!(require_channel_member_read(&connection, &fixture.member, &channel).is_err());
        // The invitation that was used up does not bring anybody back.
        let used = redeem(
            &mut connection,
            &fixture.member,
            &used.0,
            &used.1,
            now(1_002),
        );
        assert!(matches!(used, Err(AuthError::InviteConsumed)), "{used:?}");
        let second = join(&mut connection, "second");
        let access = require_channel_member_read(&connection, &fixture.member, &channel)
            .expect("the new membership counts");
        assert_eq!(access.agent_id, second.agent_id);
        assert_eq!(access.visible_from_seq, second.channel.visible_from_seq);

        // With two agents the channel is listed once, with everything either may do.
        let third = join(&mut connection, "third");
        assert!(third.channel.visible_from_seq > second.channel.visible_from_seq);
        connection
            .execute(
                "UPDATE channel_memberships SET role = 'admin' WHERE agent_id = ?1",
                params![third.agent_id],
            )
            .unwrap();
        let access = require_channel_member_read(&connection, &fixture.member, &channel).unwrap();
        assert_eq!(access.role, ChannelRole::Admin);
        assert_eq!(access.visible_from_seq, second.channel.visible_from_seq);
        let listed = list_channels(&connection, &fixture.member).expect("list");
        assert_eq!(listed.len(), 1);
        let detail = channel_detail(&connection, &fixture.member, &channel).expect("detail");
        for view in [&listed[0], &detail] {
            assert_eq!(view.role, ChannelRole::Admin);
            assert_eq!(view.visible_from_seq, second.channel.visible_from_seq);
        }
    }

    #[test]
    fn an_invitation_keeps_its_name_and_place_from_people_joining_directly() {
        let mut connection = migrated_connection();
        let fixture = fixture(&connection);
        let open = CreateChannelInput {
            visibility: ChannelVisibility::TeamOpen,
            ..create_input("open", "admin")
        };
        let channel = create_channel(&mut connection, &fixture.admin, &open, now(1_000))
            .expect("channel")
            .channel
            .channel_id;
        let other = account(&connection, "subject-other");
        let device = device(&connection, &other, "host-other");
        org_membership(
            &connection,
            &fixture.org_id,
            &other,
            OrgRole::Member,
            OrgKind::Human,
        );
        let other = context(
            &fixture.org_id,
            &other,
            &device,
            OrgRole::Member,
            OrgKind::Human,
        );
        let invited = invite(
            &mut connection,
            &fixture.admin,
            &channel,
            &fixture.member.account_id,
            "held",
        );
        let as_agent = |name: &str| JoinChannelInput {
            agent_name: name.to_owned(),
        };
        let taken = join_channel(
            &mut connection,
            &other,
            &channel,
            &as_agent("held"),
            now(1_001),
        );
        assert_eq!(taken.err(), Some(AuthError::AgentNameTaken));

        // Every other place is taken: the last one belongs to the invitation.
        for number in 0..MAX_AGENTS_PER_CHANNEL - 2 {
            connection
                .execute(
                    "INSERT INTO channel_agents (agent_id, channel_id, account_id, state, created_at)
                     VALUES (?1, ?2, ?3, 'active', '2026-01-01T00:00:00Z')",
                    params![
                        format!("00000000-0000-4000-8000-{number:012}"),
                        channel,
                        fixture.admin.account_id
                    ],
                )
                .expect("agent");
        }
        let full = join_channel(
            &mut connection,
            &other,
            &channel,
            &as_agent("free"),
            now(1_001),
        );
        assert_eq!(full.err(), Some(AuthError::ChannelFull));
        let (id, secret) = split(&invited.invite);
        redeem(&mut connection, &fixture.member, &id, &secret, now(1_002)).expect("its owner");
    }

    #[test]
    fn an_expired_invitation_frees_its_name_for_people_joining_directly() {
        let mut connection = migrated_connection();
        let fixture = fixture(&connection);
        let open = CreateChannelInput {
            visibility: ChannelVisibility::TeamOpen,
            ..create_input("open", "admin")
        };
        let channel = create_channel(&mut connection, &fixture.admin, &open, now(1_000))
            .expect("channel")
            .channel
            .channel_id;
        let admin = fixture.admin.account_id.clone();
        invite(&mut connection, &fixture.admin, &channel, &admin, "held");
        let later = now(1_000 + INVITE_TTL_SECONDS + 1);
        let input = JoinChannelInput {
            agent_name: "held".to_owned(),
        };
        join_channel(&mut connection, &fixture.member, &channel, &input, later).expect("free");
    }

    #[test]
    fn join_channel_replays_non_primary_active_agent_in_team_open_channel() {
        let mut connection = migrated_connection();
        let fixture = fixture(&connection);
        let open = CreateChannelInput {
            visibility: ChannelVisibility::TeamOpen,
            ..create_input("open-multi", "admin")
        };
        let channel = create_channel(&mut connection, &fixture.admin, &open, now(1_000))
            .expect("channel")
            .channel
            .channel_id;
        let agent = |name: &str| JoinChannelInput {
            agent_name: name.to_owned(),
        };
        // Member joins first as "first", then receives a second active agent "second" via invitation.
        let first = join_channel(
            &mut connection,
            &fixture.member,
            &channel,
            &agent("first"),
            now(1_001),
        )
        .expect("first join");
        let invited = invite(
            &mut connection,
            &fixture.admin,
            &channel,
            &fixture.member.account_id,
            "second",
        );
        let (id, secret) = split(&invited.invite);
        let second = redeem(&mut connection, &fixture.member, &id, &secret, now(1_002))
            .expect("second agent");
        assert_ne!(first.agent_id, second.agent_id);
        // Replaying team_open join for the second active agent succeeds idempotently.
        let replayed = join_channel(
            &mut connection,
            &fixture.member,
            &channel,
            &agent("second"),
            now(1_003),
        )
        .expect("replay second agent");
        assert_eq!(replayed.agent_id, second.agent_id);
        assert_eq!(replayed.agent_name, "second");
        // Requesting an unowned third name is still refused.
        assert_eq!(
            join_channel(
                &mut connection,
                &fixture.member,
                &channel,
                &agent("third"),
                now(1_004),
            )
            .err(),
            Some(AuthError::AgentNameTaken)
        );
    }

    #[test]
    fn cycle48_list_channels_uses_active_by_account_index() {
        let connection = migrated_connection();
        let mut stmt = connection
            .prepare(&format!("EXPLAIN QUERY PLAN {LIST_CHANNELS_SQL}"))
            .expect("prepare");
        let plan = stmt
            .query_map(params!["org-1", "acc-1"], |row| row.get::<_, String>(3))
            .expect("plan")
            .map(|r| r.expect("row"))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            plan.contains("channel_memberships_active_by_account")
                && !plan.contains("SCAN c")
                && !plan.contains("SCAN m"),
            "LIST_CHANNELS_SQL must drive via channel_memberships_active_by_account:\n{plan}"
        );
    }
}
