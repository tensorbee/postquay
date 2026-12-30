//! Admin-only agent rename and reassignment (F-064).
//!
//! Both actions require an organisation administrator (`AuthContext.role`); a
//! channel admin who is only an organisation member is `forbidden`. Rename keeps
//! the immutable `agent_id`, retires the old name row and inserts the new one in
//! one transaction; a name still reserved by a pending, unexpired invitation is
//! `agent_name_conflict`. Reassignment transfers the agent to another active
//! organisation member, ends its open sessions and appends an event. It selects
//! only an unrevoked device with an active organisation grant for the target
//! account, so the membership never references another account's device; when no
//! such device exists the whole operation fails with `no_eligible_device`, and a
//! membership that is not active is refused with `membership_revoked`. Both are
//! idempotent by an opaque `operation_id` recorded in the appended event; a
//! replay with the same body returns the committed result and changed content is
//! `operation_conflict`. Old events keep their attribution snapshot.

use crate::server::context::AuthContext;
use crate::server::coordination;
use crate::server::error::AuthError;
use crate::server::events::{append_in_transaction, rfc3339_utc};
use crate::server::is_uuid;
use crate::server::membership::{self, append_error, constraint_contains, require_active_member};
use crate::server::sessions::{self, AGENT_ASSIGNED, AGENT_RENAMED, validate_operation_id};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use sha2::{Digest, Sha256};
use std::time::SystemTime;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RenameAgentInput {
    pub name: String,
    pub operation_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AssignAgentInput {
    pub account_id: String,
    pub operation_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RenameResult {
    pub agent_id: String,
    pub agent: String,
    pub replayed: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AssignResult {
    pub agent_id: String,
    pub account_id: String,
    pub replayed: bool,
}

/// The key of a receipt in the shared table, which only holds UUIDs. These two
/// requests have always accepted other operation IDs as well.
fn receipt_id(operation_id: &str) -> String {
    if is_uuid(operation_id) {
        return operation_id.to_owned();
    }
    let digest = Sha256::digest(operation_id.as_bytes());
    let bytes = <[u8; 16]>::try_from(&digest[..16]).expect("a digest has 32 bytes");
    uuid::Uuid::from_bytes(bytes).to_string()
}

/// Rename an agent in place. A retired name stays reserved; an active name is
/// `agent_name_conflict`. The database primary key makes concurrent renames to
/// the same name have exactly one winner.
pub fn rename(
    connection: &mut Connection,
    context: &AuthContext,
    channel_id: &str,
    agent_id: &str,
    input: &RenameAgentInput,
    now: SystemTime,
) -> Result<RenameResult, AuthError> {
    if !is_uuid(channel_id) || !is_uuid(agent_id) {
        return Err(AuthError::NotFound);
    }
    if !sessions::valid_agent_name(&input.name) {
        return Err(AuthError::InvalidName);
    }
    validate_operation_id(&input.operation_id)?;
    let now_text = rfc3339_utc(now);
    let digest = digest(&[agent_id, &input.name]);

    let transaction = connection
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|_| AuthError::Internal)?;
    require_active_member(&transaction, context)?;
    let channel = membership::resolve_channel(&transaction, &context.org.org_id, channel_id)?
        .ok_or(AuthError::NotFound)?;
    if channel.state != crate::server::membership::ChannelState::Open {
        return Err(AuthError::ChannelNotOpen);
    }
    // Rename is an organisation-administrator action (plan F-064). A channel
    // admin who is only an organisation member cannot rewrite another
    // account's agent name.
    if !crate::server::membership::is_org_admin(&transaction, context)? {
        return Err(AuthError::Forbidden);
    }

    let agent: Option<(String, String)> = transaction
        .query_row(
            "SELECT account_id, state FROM channel_agents
             WHERE agent_id = ?1 AND channel_id = ?2",
            params![agent_id, channel.channel_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .map_err(|_| AuthError::Internal)?;
    let Some((_, agent_state)) = agent else {
        return Err(AuthError::NotFound);
    };

    if let Some(stored) = coordination::stored_receipt(
        &transaction,
        &channel.channel_id,
        &context.account_id,
        &receipt_id(&input.operation_id),
        &digest,
        &[AGENT_RENAMED],
    )? {
        let stored: serde_json::Value =
            serde_json::from_str(&stored).map_err(|_| AuthError::Internal)?;
        let agent = stored["agent"].as_str().ok_or(AuthError::Internal)?;
        transaction.commit().map_err(|_| AuthError::Internal)?;
        return Ok(RenameResult {
            agent_id: agent_id.to_owned(),
            agent: agent.to_owned(),
            replayed: true,
        });
    }
    if let Some((stored_digest, stored_name)) =
        replay_rename(&transaction, &channel.channel_id, &input.operation_id)?
    {
        if stored_digest != digest {
            return Err(AuthError::OperationConflict);
        }
        transaction.commit().map_err(|_| AuthError::Internal)?;
        return Ok(RenameResult {
            agent_id: agent_id.to_owned(),
            agent: stored_name,
            replayed: true,
        });
    }

    // The name of an agent that left stays reserved for its history.
    if agent_state != "active" {
        return Err(AuthError::MembershipRevoked);
    }
    let current = sessions::current_agent_name(&transaction, &channel.channel_id, agent_id)?;
    if current == input.name {
        // Remember the answer although nothing changed. A late retry must get it
        // again, not undo what somebody else has changed since.
        coordination::write_receipt(
            &transaction,
            &channel.channel_id,
            &context.account_id,
            None,
            &receipt_id(&input.operation_id),
            &digest,
            AGENT_RENAMED,
            &serde_json::json!({ "agent_id": agent_id, "agent": current }),
            &now_text,
        )?;
        transaction.commit().map_err(|_| AuthError::Internal)?;
        return Ok(RenameResult {
            agent_id: agent_id.to_owned(),
            agent: current,
            replayed: true,
        });
    }

    let existing: Option<Option<String>> = transaction
        .query_row(
            "SELECT retired_at FROM channel_agent_names
             WHERE channel_id = ?1 AND name = ?2",
            params![channel.channel_id, input.name],
            |row| row.get(0),
        )
        .optional()
        .map_err(|_| AuthError::Internal)?;
    match existing {
        Some(None) => return Err(AuthError::AgentNameConflict),
        Some(Some(_)) => return Err(AuthError::NameRetired),
        None => {}
    }

    // A pending, unexpired invitation reserves its name even before the
    // membership exists, so an admin rename cannot strand a live invite.
    let reserved: bool = transaction
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM invitations
             WHERE channel_id = ?1 AND reserved_agent_name = ?2
               AND state = 'pending' AND expires_at > ?3)",
            params![channel.channel_id, input.name, now_text],
            |row| row.get(0),
        )
        .map_err(|_| AuthError::Internal)?;
    if reserved {
        return Err(AuthError::AgentNameConflict);
    }

    transaction
        .execute(
            "UPDATE channel_agent_names SET retired_at = ?1
             WHERE channel_id = ?2 AND agent_id = ?3 AND retired_at IS NULL",
            params![now_text, channel.channel_id, agent_id],
        )
        .map_err(|_| AuthError::Internal)?;
    transaction
        .execute(
            "INSERT INTO channel_agent_names (channel_id, name, agent_id, retired_at)
             VALUES (?1, ?2, ?3, NULL)",
            params![channel.channel_id, input.name, agent_id],
        )
        .map_err(|error| {
            if constraint_contains(&error, "channel_agent_names") {
                AuthError::AgentNameConflict
            } else {
                AuthError::Internal
            }
        })?;

    let attribution = sessions::attribution_for(&transaction, context, &channel.channel_id)?;
    let payload = serde_json::json!({
        "agent_id": agent_id,
        "previous": current,
        "agent": input.name,
        "operation_id": input.operation_id,
        "digest": digest,
    })
    .to_string();
    append_in_transaction(
        &transaction,
        &channel.channel_id,
        AGENT_RENAMED,
        &payload,
        Some(&attribution),
        &now_text,
    )
    .map_err(append_error)?;
    coordination::write_receipt(
        &transaction,
        &channel.channel_id,
        &context.account_id,
        None,
        &receipt_id(&input.operation_id),
        &digest,
        AGENT_RENAMED,
        &serde_json::json!({ "agent_id": agent_id, "agent": input.name }),
        &now_text,
    )?;
    transaction.commit().map_err(|_| AuthError::Internal)?;

    Ok(RenameResult {
        agent_id: agent_id.to_owned(),
        agent: input.name.clone(),
        replayed: false,
    })
}

/// Assign an agent to another active organisation member. The previous account
/// loses channel access, its open sessions end and the agent ID stays the same.
/// The membership must be active (`membership_revoked` otherwise) and moves to
/// an unrevoked device of the target account that has an active grant in this
/// organisation; no such device is `no_eligible_device` and nothing is written.
/// Reassignment keeps the agent's channel role and resets the membership's
/// `visible_from_seq` to the channel policy: `1` for `full`, the current head
/// plus one for `from_join`.
pub fn assign(
    connection: &mut Connection,
    context: &AuthContext,
    channel_id: &str,
    agent_id: &str,
    input: &AssignAgentInput,
    now: SystemTime,
) -> Result<AssignResult, AuthError> {
    if !is_uuid(channel_id) || !is_uuid(agent_id) || !is_uuid(&input.account_id) {
        return Err(AuthError::NotFound);
    }
    validate_operation_id(&input.operation_id)?;
    let now_text = rfc3339_utc(now);
    let digest = digest(&[agent_id, &input.account_id]);

    let transaction = connection
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|_| AuthError::Internal)?;
    require_active_member(&transaction, context)?;
    let channel = membership::resolve_channel(&transaction, &context.org.org_id, channel_id)?
        .ok_or(AuthError::NotFound)?;
    if channel.state != crate::server::membership::ChannelState::Open {
        return Err(AuthError::ChannelNotOpen);
    }
    // Assign is an organisation-administrator action (plan F-064); a channel
    // admin who is only an organisation member cannot take over another
    // account's agent.
    if !crate::server::membership::is_org_admin(&transaction, context)? {
        return Err(AuthError::Forbidden);
    }

    let agent: Option<(String, String)> = transaction
        .query_row(
            "SELECT a.account_id, COALESCE((SELECT n.name FROM channel_agent_names n
                 WHERE n.channel_id = a.channel_id AND n.agent_id = a.agent_id
                   AND n.retired_at IS NULL), '')
             FROM channel_agents a WHERE a.agent_id = ?1 AND a.channel_id = ?2",
            params![agent_id, channel.channel_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .map_err(|_| AuthError::Internal)?;
    let Some((previous_account_id, agent_name)) = agent else {
        return Err(AuthError::NotFound);
    };

    if let Some(stored) = coordination::stored_receipt(
        &transaction,
        &channel.channel_id,
        &context.account_id,
        &receipt_id(&input.operation_id),
        &digest,
        &[AGENT_ASSIGNED],
    )? {
        let stored: serde_json::Value =
            serde_json::from_str(&stored).map_err(|_| AuthError::Internal)?;
        let account_id = stored["account_id"].as_str().ok_or(AuthError::Internal)?;
        transaction.commit().map_err(|_| AuthError::Internal)?;
        return Ok(AssignResult {
            agent_id: agent_id.to_owned(),
            account_id: account_id.to_owned(),
            replayed: true,
        });
    }
    if let Some((stored_digest, stored_account)) =
        replay_assign(&transaction, &channel.channel_id, &input.operation_id)?
    {
        if stored_digest != digest {
            return Err(AuthError::OperationConflict);
        }
        transaction.commit().map_err(|_| AuthError::Internal)?;
        return Ok(AssignResult {
            agent_id: agent_id.to_owned(),
            account_id: stored_account,
            replayed: true,
        });
    }

    let membership_state: Option<String> = transaction
        .query_row(
            "SELECT state FROM channel_memberships WHERE channel_id = ?1 AND agent_id = ?2",
            params![channel.channel_id, agent_id],
            |row| row.get(0),
        )
        .optional()
        .map_err(|_| AuthError::Internal)?;
    let Some(membership_state) = membership_state else {
        // The agent and membership rows are created together; a missing row
        // means the transfer cannot be completed safely.
        return Err(AuthError::Internal);
    };
    if membership_state != "active" {
        return Err(AuthError::MembershipRevoked);
    }

    let account_exists: bool = transaction
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM accounts WHERE account_id = ?1)",
            params![input.account_id],
            |row| row.get(0),
        )
        .map_err(|_| AuthError::Internal)?;
    if !account_exists {
        return Err(AuthError::AccountNotFound);
    }
    let member_state: Option<String> = transaction
        .query_row(
            "SELECT state FROM org_memberships WHERE org_id = ?1 AND account_id = ?2",
            params![context.org.org_id, input.account_id],
            |row| row.get(0),
        )
        .optional()
        .map_err(|_| AuthError::Internal)?;
    if member_state.as_deref() != Some("active") {
        return Err(AuthError::NotOrgMember);
    }

    if previous_account_id == input.account_id {
        // Remember the answer although nothing changed. A late retry must get it
        // again, not undo what somebody else has changed since.
        coordination::write_receipt(
            &transaction,
            &channel.channel_id,
            &context.account_id,
            None,
            &receipt_id(&input.operation_id),
            &digest,
            AGENT_ASSIGNED,
            &serde_json::json!({ "agent_id": agent_id, "account_id": input.account_id }),
            &now_text,
        )?;
        transaction.commit().map_err(|_| AuthError::Internal)?;
        return Ok(AssignResult {
            agent_id: agent_id.to_owned(),
            account_id: input.account_id.clone(),
            replayed: true,
        });
    }

    let target_device: Option<String> = transaction
        .query_row(
            "SELECT d.device_id FROM devices d
             WHERE d.account_id = ?1 AND d.revoked_at IS NULL
               AND COALESCE(d.platform, '') <> 'web'
               AND EXISTS (SELECT 1 FROM device_org_grants g
                           WHERE g.device_id = d.device_id
                             AND g.org_id = ?2 AND g.account_id = ?1
                             AND g.state = 'active' AND g.revoked_at IS NULL)
             ORDER BY d.last_seen_at DESC, d.device_id LIMIT 1",
            params![input.account_id, context.org.org_id],
            |row| row.get(0),
        )
        .optional()
        .map_err(|_| AuthError::Internal)?;
    let Some(target_device) = target_device else {
        return Err(AuthError::NoEligibleDevice);
    };

    // The new account's visible history follows the channel policy: the whole
    // history under `full`, or only events after the current head under
    // `from_join`. The previous holder's attribution snapshots are never
    // exposed to the new account under `from_join`.
    let visible_from_seq = match channel.history_policy {
        membership::HistoryPolicy::Full => 1,
        membership::HistoryPolicy::FromJoin => channel.head_seq + 1,
    };

    transaction
        .execute(
            "UPDATE channel_agents SET account_id = ?1 WHERE agent_id = ?2 AND channel_id = ?3",
            params![input.account_id, agent_id, channel.channel_id],
        )
        .map_err(|_| AuthError::Internal)?;
    let membership_rows = transaction
        .execute(
            "UPDATE channel_memberships
             SET account_id = ?1, device_id = ?2, visible_from_seq = ?3
             WHERE channel_id = ?4 AND agent_id = ?5",
            params![
                input.account_id,
                target_device,
                visible_from_seq,
                channel.channel_id,
                agent_id
            ],
        )
        .map_err(|_| AuthError::Internal)?;
    if membership_rows != 1 {
        // The agent and membership rows are created together. A missing or
        // duplicated membership means the transfer cannot be completed safely,
        // so fail whole rather than leave the agent and membership disagreeing.
        return Err(AuthError::Internal);
    }
    transaction
        .execute(
            "UPDATE agent_sessions SET ended_at = ?1
             WHERE channel_id = ?2 AND agent_id = ?3
               AND ended_at IS NULL AND revoked_at IS NULL",
            params![now_text, channel.channel_id, agent_id],
        )
        .map_err(|_| AuthError::Internal)?;
    coordination::end_leases_for_agent(&transaction, &channel.channel_id, agent_id)?;
    crate::server::claims::end_claims_of_closed_sessions(
        &transaction,
        "s.channel_id = ?1 AND s.agent_id = ?2 AND c.channel_id = ?1 AND c.holder_agent_id = ?2",
        &[&channel.channel_id, agent_id],
        &now_text,
    )?;

    let attribution = sessions::attribution_for(&transaction, context, &channel.channel_id)?;
    let payload = serde_json::json!({
        "agent_id": agent_id,
        "previous_account_id": previous_account_id,
        "account_id": input.account_id,
        // The computers of its new person may never have heard of this agent.
        "agent": agent_name,
        "visible_from_seq": visible_from_seq,
        "operation_id": input.operation_id,
        "digest": digest,
    })
    .to_string();
    append_in_transaction(
        &transaction,
        &channel.channel_id,
        AGENT_ASSIGNED,
        &payload,
        Some(&attribution),
        &now_text,
    )
    .map_err(append_error)?;
    coordination::write_receipt(
        &transaction,
        &channel.channel_id,
        &context.account_id,
        None,
        &receipt_id(&input.operation_id),
        &digest,
        AGENT_ASSIGNED,
        &serde_json::json!({ "agent_id": agent_id, "account_id": input.account_id }),
        &now_text,
    )?;
    transaction.commit().map_err(|_| AuthError::Internal)?;

    Ok(AssignResult {
        agent_id: agent_id.to_owned(),
        account_id: input.account_id.clone(),
        replayed: false,
    })
}

fn digest(parts: &[&str]) -> String {
    let mut hasher = Sha256::new();
    for part in parts {
        hasher.update(part.as_bytes());
        hasher.update([0]);
    }
    let digest: [u8; 32] = hasher.finalize().into();
    format!("{:x}", Sha256::digest(digest))
}

const REPLAY_RENAME_SQL: &str =
    "SELECT json_extract(payload, '$.digest'), json_extract(payload, '$.agent')
             FROM events
             WHERE channel_id = ?1 AND kind = 'agent_renamed'
               AND kind IN ('agent_renamed', 'agent_assigned')
               AND json_extract(payload, '$.operation_id') = ?2
             ORDER BY seq DESC LIMIT 1";

const REPLAY_ASSIGN_SQL: &str =
    "SELECT json_extract(payload, '$.digest'), json_extract(payload, '$.account_id')
             FROM events
             WHERE channel_id = ?1 AND kind = 'agent_assigned'
               AND kind IN ('agent_renamed', 'agent_assigned')
               AND json_extract(payload, '$.operation_id') = ?2
             ORDER BY seq DESC LIMIT 1";

/// Find a prior rename event for an operation ID. Returns the stored digest and
/// the committed new name. Uses a literal `kind = 'agent_renamed'` predicate so
/// SQLite matches the schema-24 `events_agent_ops` partial index (3SM44-002).
fn replay_rename(
    connection: &Connection,
    channel_id: &str,
    operation_id: &str,
) -> Result<Option<(String, String)>, AuthError> {
    connection
        .query_row(
            REPLAY_RENAME_SQL,
            params![channel_id, operation_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .map_err(|_| AuthError::Internal)
}

fn replay_assign(
    connection: &Connection,
    channel_id: &str,
    operation_id: &str,
) -> Result<Option<(String, String)>, AuthError> {
    connection
        .query_row(
            REPLAY_ASSIGN_SQL,
            params![channel_id, operation_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .map_err(|_| AuthError::Internal)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::Clock;
    use crate::server::context::{OrgContext, OrgKind, OrgRole};
    use crate::server::membership::{
        ChannelVisibility, CreateChannelInput, CreateInvitationInput, HistoryPolicy, create_channel,
    };
    use crate::server::sessions::MAX_OPERATION_ID;
    use crate::server::test_support::{FixedClock, migrated_connection};
    use uuid::Uuid;

    const ISSUER: &str = "https://id.example.test";
    const T0: u64 = 1_000_000;

    struct Fixture {
        channel_id: String,
        admin: AuthContext,
        admin_agent: String,
        member: AuthContext,
        member_agent: String,
        member_account: String,
        second_account: String,
        second: AuthContext,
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
            .expect("grant");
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

    fn add_agent(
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
        let org_id = Uuid::new_v4().to_string();
        connection
            .execute(
                "INSERT INTO organisations (org_id, name, created_at) VALUES (?1, 'Synthetic A', '2026-01-01T00:00:00Z')",
                params![org_id],
            )
            .expect("organisation");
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
        let second_account = account(connection, "subject-second", "jules");
        let second_device = device(connection, &second_account, "dev-second");
        grant(connection, &second_device, &org_id, &second_account);
        org_membership(
            connection,
            &org_id,
            &second_account,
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
        let second = context(
            &org_id,
            &second_account,
            &second_device,
            OrgRole::Member,
            OrgKind::Human,
        );
        let created = create_channel(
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
        let member_agent = add_agent(
            connection,
            &channel_id,
            &member_account,
            &member_device,
            "sam",
        );
        Fixture {
            channel_id,
            admin,
            admin_agent: created.agent_id,
            member,
            member_agent,
            member_account,
            second_account,
            second,
        }
    }

    fn rename_input(name: &str, operation_id: &str) -> RenameAgentInput {
        RenameAgentInput {
            name: name.to_owned(),
            operation_id: operation_id.to_owned(),
        }
    }

    #[test]
    fn rename_keeps_the_agent_id_and_reserves_the_old_name() {
        let mut connection = migrated_connection();
        let fixture = fixture(&mut connection);
        let operation = Uuid::new_v4().to_string();
        let result = rename(
            &mut connection,
            &fixture.admin,
            &fixture.channel_id,
            &fixture.member_agent,
            &rename_input("ops", &operation),
            FixedClock::at(T0 + 10).now(),
        )
        .expect("rename");
        assert!(!result.replayed);
        assert_eq!(result.agent_id, fixture.member_agent);
        assert_eq!(result.agent, "ops");

        let agent_account: String = connection
            .query_row(
                "SELECT account_id FROM channel_agents WHERE agent_id = ?1",
                params![fixture.member_agent],
                |row| row.get(0),
            )
            .expect("agent");
        assert_eq!(
            agent_account, fixture.member_account,
            "the ID keeps its account"
        );

        let names: Vec<(String, Option<String>)> = {
            let mut statement = connection
                .prepare(
                    "SELECT name, retired_at FROM channel_agent_names
                     WHERE channel_id = ?1 AND agent_id = ?2 ORDER BY name",
                )
                .expect("prepare");
            statement
                .query_map(params![fixture.channel_id, fixture.member_agent], |row| {
                    Ok((row.get(0)?, row.get(1)?))
                })
                .expect("query")
                .collect::<Result<_, _>>()
                .expect("collect")
        };
        assert_eq!(names.len(), 2);
        assert_eq!(names[0].0, "ops");
        assert!(names[0].1.is_none());
        assert_eq!(names[1].0, "sam");
        assert!(names[1].1.is_some());

        // The old name stays reserved.
        let error = rename(
            &mut connection,
            &fixture.admin,
            &fixture.channel_id,
            &fixture.admin_agent,
            &rename_input("sam", &Uuid::new_v4().to_string()),
            FixedClock::at(T0 + 20).now(),
        )
        .expect_err("retired name");
        assert_eq!(error, AuthError::NameRetired);

        // An active name conflicts.
        let error = rename(
            &mut connection,
            &fixture.admin,
            &fixture.channel_id,
            &fixture.member_agent,
            &rename_input("infra", &Uuid::new_v4().to_string()),
            FixedClock::at(T0 + 20).now(),
        )
        .expect_err("active name");
        assert_eq!(error, AuthError::AgentNameConflict);
    }

    #[test]
    fn rename_replays_the_same_operation_and_rejects_changed_content() {
        let mut connection = migrated_connection();
        let fixture = fixture(&mut connection);
        let operation = Uuid::new_v4().to_string();
        let first = rename(
            &mut connection,
            &fixture.admin,
            &fixture.channel_id,
            &fixture.member_agent,
            &rename_input("ops", &operation),
            FixedClock::at(T0 + 10).now(),
        )
        .expect("rename");
        let replay = rename(
            &mut connection,
            &fixture.admin,
            &fixture.channel_id,
            &fixture.member_agent,
            &rename_input("ops", &operation),
            FixedClock::at(T0 + 20).now(),
        )
        .expect("replay");
        assert!(replay.replayed);
        assert_eq!(replay.agent, first.agent);

        let error = rename(
            &mut connection,
            &fixture.admin,
            &fixture.channel_id,
            &fixture.member_agent,
            &rename_input("ops-two", &operation),
            FixedClock::at(T0 + 20).now(),
        )
        .expect_err("changed body");
        assert_eq!(error, AuthError::OperationConflict);
    }

    #[test]
    fn rename_is_admin_only_and_cross_tenant_not_found() {
        let mut connection = migrated_connection();
        let fixture = fixture(&mut connection);
        let error = rename(
            &mut connection,
            &fixture.member,
            &fixture.channel_id,
            &fixture.member_agent,
            &rename_input("ops", &Uuid::new_v4().to_string()),
            FixedClock::at(T0).now(),
        )
        .expect_err("non-admin");
        assert_eq!(error, AuthError::Forbidden);

        let other_org = Uuid::new_v4().to_string();
        connection
            .execute(
                "INSERT INTO organisations (org_id, name, created_at) VALUES (?1, 'Synthetic B', '2026-01-01T00:00:00Z')",
                params![other_org],
            )
            .expect("other org");
        let other_account = account(&connection, "subject-other", "other");
        let other_device = device(&connection, &other_account, "other-host");
        grant(&connection, &other_device, &other_org, &other_account);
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
        let error = rename(
            &mut connection,
            &other,
            &fixture.channel_id,
            &fixture.member_agent,
            &rename_input("ops", &Uuid::new_v4().to_string()),
            FixedClock::at(T0).now(),
        )
        .expect_err("cross tenant");
        assert_eq!(error, AuthError::NotFound);
    }

    #[test]
    fn assign_transfers_access_and_ends_sessions() {
        let mut connection = migrated_connection();
        let fixture = fixture(&mut connection);
        // A browser runs no agent.
        connection
            .execute(
                "UPDATE devices SET platform = 'web' WHERE account_id = ?1",
                [&fixture.second_account],
            )
            .expect("browser");
        let input = AssignAgentInput {
            account_id: fixture.second_account.clone(),
            operation_id: Uuid::new_v4().to_string(),
        };
        let (channel, agent) = (&fixture.channel_id, &fixture.member_agent);
        let now = FixedClock::at(T0).now();
        let refused = assign(&mut connection, &fixture.admin, channel, agent, &input, now);
        assert_eq!(refused.unwrap_err(), AuthError::NoEligibleDevice);
        connection
            .execute("UPDATE devices SET platform = NULL", [])
            .expect("computer");
        // Open a session for the member's agent.
        let session = crate::server::sessions::create_session(
            &mut connection,
            &fixture.member,
            &crate::server::sessions::CreateSessionInput {
                channel_id: fixture.channel_id.clone(),
                agent_id: fixture.member_agent.clone(),
                tool_label: None,
            },
            FixedClock::at(T0).now(),
        )
        .expect("session");
        let operation = Uuid::new_v4().to_string();
        let result = assign(
            &mut connection,
            &fixture.admin,
            &fixture.channel_id,
            &fixture.member_agent,
            &AssignAgentInput {
                account_id: fixture.second_account.clone(),
                operation_id: operation.clone(),
            },
            FixedClock::at(T0 + 10).now(),
        )
        .expect("assign");
        assert!(!result.replayed);
        assert_eq!(result.account_id, fixture.second_account);

        let agent_account: String = connection
            .query_row(
                "SELECT account_id FROM channel_agents WHERE agent_id = ?1",
                params![fixture.member_agent],
                |row| row.get(0),
            )
            .expect("agent");
        assert_eq!(agent_account, fixture.second_account);
        let membership_account: String = connection
            .query_row(
                "SELECT account_id FROM channel_memberships WHERE channel_id = ?1 AND agent_id = ?2",
                params![fixture.channel_id, fixture.member_agent],
                |row| row.get(0),
            )
            .expect("membership");
        assert_eq!(membership_account, fixture.second_account);
        let ended: Option<String> = connection
            .query_row(
                "SELECT ended_at FROM agent_sessions WHERE session_id = ?1",
                params![session.session_id],
                |row| row.get(0),
            )
            .expect("session");
        assert!(ended.is_some(), "the previous account's session ends");

        // The old account can no longer read the channel.
        let membership = membership::channel_membership(
            &connection,
            &fixture.channel_id,
            &fixture.member.account_id,
        )
        .expect("lookup");
        assert!(membership.is_none(), "old account loses access");

        // Replay returns the committed result; changed content conflicts.
        let replay = assign(
            &mut connection,
            &fixture.admin,
            &fixture.channel_id,
            &fixture.member_agent,
            &AssignAgentInput {
                account_id: fixture.second_account.clone(),
                operation_id: operation.clone(),
            },
            FixedClock::at(T0 + 20).now(),
        )
        .expect("replay");
        assert!(replay.replayed);
        let error = assign(
            &mut connection,
            &fixture.admin,
            &fixture.channel_id,
            &fixture.member_agent,
            &AssignAgentInput {
                account_id: fixture.member_account.clone(),
                operation_id: operation,
            },
            FixedClock::at(T0 + 20).now(),
        )
        .expect_err("changed body");
        assert_eq!(error, AuthError::OperationConflict);
    }

    #[test]
    fn a_channel_admin_who_is_not_an_organisation_admin_is_forbidden() {
        let mut connection = migrated_connection();
        let fixture = fixture(&mut connection);
        connection
            .execute(
                "UPDATE channel_memberships SET role = 'admin'
                 WHERE channel_id = ?1 AND agent_id = ?2",
                params![fixture.channel_id, fixture.member_agent],
            )
            .expect("channel admin");
        let error = rename(
            &mut connection,
            &fixture.member,
            &fixture.channel_id,
            &fixture.member_agent,
            &rename_input("ops", &Uuid::new_v4().to_string()),
            FixedClock::at(T0).now(),
        )
        .expect_err("a channel admin is not an organisation admin");
        assert_eq!(error, AuthError::Forbidden);
        let error = assign(
            &mut connection,
            &fixture.member,
            &fixture.channel_id,
            &fixture.member_agent,
            &AssignAgentInput {
                account_id: fixture.second_account.clone(),
                operation_id: Uuid::new_v4().to_string(),
            },
            FixedClock::at(T0).now(),
        )
        .expect_err("a channel admin cannot reassign an agent");
        assert_eq!(error, AuthError::Forbidden);
        assert_eq!(
            sessions::current_agent_name(&connection, &fixture.channel_id, &fixture.member_agent)
                .expect("current name"),
            "sam",
            "nothing was renamed"
        );
    }

    #[test]
    fn rename_refuses_a_name_reserved_by_a_pending_unexpired_invitation() {
        let mut connection = migrated_connection();
        let fixture = fixture(&mut connection);
        let invitation = membership::create_invitation(
            &mut connection,
            &fixture.admin,
            &fixture.channel_id,
            &CreateInvitationInput {
                intended_account_id: fixture.second_account.clone(),
                agent_name: "builder".to_owned(),
            },
            "https://comms.example.test",
            FixedClock::at(T0 + 10).now(),
        )
        .expect("invitation");

        let error = rename(
            &mut connection,
            &fixture.admin,
            &fixture.channel_id,
            &fixture.member_agent,
            &rename_input("builder", &Uuid::new_v4().to_string()),
            FixedClock::at(T0 + 20).now(),
        )
        .expect_err("the pending invitation reserves the name");
        assert_eq!(error, AuthError::AgentNameConflict);
        assert_eq!(
            sessions::current_agent_name(&connection, &fixture.channel_id, &fixture.member_agent)
                .expect("current name"),
            "sam",
            "the refused rename wrote nothing"
        );

        // An expired pending invitation no longer reserves its name.
        connection
            .execute(
                "UPDATE invitations SET expires_at = '1970-01-01T00:00:00Z' WHERE invite_id = ?1",
                params![invitation.invite_id],
            )
            .expect("expire invitation");
        let result = rename(
            &mut connection,
            &fixture.admin,
            &fixture.channel_id,
            &fixture.member_agent,
            &rename_input("builder", &Uuid::new_v4().to_string()),
            FixedClock::at(T0 + 20).now(),
        )
        .expect("expired reservation is free");
        assert_eq!(result.agent, "builder");
    }

    #[test]
    fn assign_resets_visible_from_seq_and_refuses_an_inactive_membership() {
        let mut connection = migrated_connection();
        let fixture = fixture(&mut connection);
        let session = crate::server::sessions::create_session(
            &mut connection,
            &fixture.member,
            &crate::server::sessions::CreateSessionInput {
                channel_id: fixture.channel_id.clone(),
                agent_id: fixture.member_agent.clone(),
                tool_label: None,
            },
            FixedClock::at(T0).now(),
        )
        .expect("session");
        assert!(!session.session_id.is_empty());
        let head: i64 = connection
            .query_row(
                "SELECT head_seq FROM channels WHERE channel_id = ?1",
                params![fixture.channel_id],
                |row| row.get(0),
            )
            .expect("head");
        assert_eq!(head, 2, "channel_created and session_started");

        // A revoked channel membership is refused with a conflict and nothing
        // changes.
        connection
            .execute(
                "UPDATE channel_memberships SET state = 'revoked'
                 WHERE channel_id = ?1 AND agent_id = ?2",
                params![fixture.channel_id, fixture.member_agent],
            )
            .expect("revoke membership");
        let error = assign(
            &mut connection,
            &fixture.admin,
            &fixture.channel_id,
            &fixture.member_agent,
            &AssignAgentInput {
                account_id: fixture.second_account.clone(),
                operation_id: Uuid::new_v4().to_string(),
            },
            FixedClock::at(T0 + 10).now(),
        )
        .expect_err("inactive membership");
        assert_eq!(error, AuthError::MembershipRevoked);
        let unchanged: (String, i64) = connection
            .query_row(
                "SELECT account_id, visible_from_seq FROM channel_memberships
                 WHERE channel_id = ?1 AND agent_id = ?2",
                params![fixture.channel_id, fixture.member_agent],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .expect("membership");
        assert_eq!(unchanged.0, fixture.member_account);
        assert_eq!(unchanged.1, 1);

        // With an active membership the reassignment starts the new account at
        // the next sequence under `from_join`.
        connection
            .execute(
                "UPDATE channel_memberships SET state = 'active'
                 WHERE channel_id = ?1 AND agent_id = ?2",
                params![fixture.channel_id, fixture.member_agent],
            )
            .expect("reactivate membership");
        assign(
            &mut connection,
            &fixture.admin,
            &fixture.channel_id,
            &fixture.member_agent,
            &AssignAgentInput {
                account_id: fixture.second_account.clone(),
                operation_id: Uuid::new_v4().to_string(),
            },
            FixedClock::at(T0 + 20).now(),
        )
        .expect("assign");
        let visible_from_seq: i64 = connection
            .query_row(
                "SELECT visible_from_seq FROM channel_memberships
                 WHERE channel_id = ?1 AND agent_id = ?2",
                params![fixture.channel_id, fixture.member_agent],
                |row| row.get(0),
            )
            .expect("visible_from_seq");
        assert_eq!(
            visible_from_seq,
            head + 1,
            "from_join hides earlier history from the new account"
        );

        // A `full` history channel keeps the whole history.
        let full = create_channel(
            &mut connection,
            &fixture.admin,
            &CreateChannelInput {
                join_existing: false,
                name: "ops".to_owned(),
                display_name: None,
                visibility: ChannelVisibility::Private,
                history_policy: HistoryPolicy::Full,
                agent_name: "ops".to_owned(),
                operation_id: None,
            },
            FixedClock::at(T0 + 30).now(),
        )
        .expect("full channel");
        let runner = add_agent(
            &connection,
            &full.channel.channel_id,
            &fixture.member_account,
            &fixture.member.device_id,
            "runner",
        );
        assign(
            &mut connection,
            &fixture.admin,
            &full.channel.channel_id,
            &runner,
            &AssignAgentInput {
                account_id: fixture.second_account.clone(),
                operation_id: Uuid::new_v4().to_string(),
            },
            FixedClock::at(T0 + 40).now(),
        )
        .expect("assign under full history");
        let full_visible: i64 = connection
            .query_row(
                "SELECT visible_from_seq FROM channel_memberships
                 WHERE channel_id = ?1 AND agent_id = ?2",
                params![full.channel.channel_id, runner],
                |row| row.get(0),
            )
            .expect("full visible_from_seq");
        assert_eq!(full_visible, 1);
    }

    #[test]
    fn assign_requires_an_active_member_and_an_existing_account() {
        let mut connection = migrated_connection();
        let fixture = fixture(&mut connection);
        let error = assign(
            &mut connection,
            &fixture.admin,
            &fixture.channel_id,
            &fixture.member_agent,
            &AssignAgentInput {
                account_id: Uuid::new_v4().to_string(),
                operation_id: Uuid::new_v4().to_string(),
            },
            FixedClock::at(T0).now(),
        )
        .expect_err("unknown account");
        assert_eq!(error, AuthError::AccountNotFound);

        let outsider = account(&connection, "subject-outsider", "outsider");
        let error = assign(
            &mut connection,
            &fixture.admin,
            &fixture.channel_id,
            &fixture.member_agent,
            &AssignAgentInput {
                account_id: outsider,
                operation_id: Uuid::new_v4().to_string(),
            },
            FixedClock::at(T0).now(),
        )
        .expect_err("not a member");
        assert_eq!(error, AuthError::NotOrgMember);

        // A member of another organisation is not found in this one.
        let other_org = Uuid::new_v4().to_string();
        connection
            .execute(
                "INSERT INTO organisations (org_id, name, created_at) VALUES (?1, 'Synthetic B', '2026-01-01T00:00:00Z')",
                params![other_org],
            )
            .expect("other org");
        let other_account = account(&connection, "subject-other", "other");
        let error = assign(
            &mut connection,
            &fixture.admin,
            &fixture.channel_id,
            &fixture.member_agent,
            &AssignAgentInput {
                account_id: other_account,
                operation_id: Uuid::new_v4().to_string(),
            },
            FixedClock::at(T0).now(),
        )
        .expect_err("cross organisation member");
        assert_eq!(error, AuthError::NotOrgMember);
    }

    #[test]
    fn assign_requires_a_device_with_an_active_grant_in_this_org() {
        let mut connection = migrated_connection();
        let fixture = fixture(&mut connection);

        let membership = |connection: &Connection| -> (String, String) {
            connection
                .query_row(
                    "SELECT account_id, device_id FROM channel_memberships
                     WHERE channel_id = ?1 AND agent_id = ?2",
                    params![fixture.channel_id, fixture.member_agent],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .expect("membership")
        };
        let before = membership(&connection);
        assert_eq!(before.0, fixture.member_account);
        assert_eq!(before.1, fixture.member.device_id);

        // An active member whose device has no grant for this organisation is
        // refused and nothing changes.
        let no_grant_account = account(&connection, "subject-nogrant", "nora");
        device(&connection, &no_grant_account, "dev-nogrant");
        org_membership(
            &connection,
            &fixture.admin.org.org_id,
            &no_grant_account,
            OrgRole::Member,
            OrgKind::Human,
        );
        let error = assign(
            &mut connection,
            &fixture.admin,
            &fixture.channel_id,
            &fixture.member_agent,
            &AssignAgentInput {
                account_id: no_grant_account.clone(),
                operation_id: Uuid::new_v4().to_string(),
            },
            FixedClock::at(T0 + 10).now(),
        )
        .expect_err("no device grant in this organisation");
        assert_eq!(error, AuthError::NoEligibleDevice);
        assert_eq!(membership(&connection), before, "nothing was written");

        // A grant for another organisation does not count.
        let other_org = Uuid::new_v4().to_string();
        connection
            .execute(
                "INSERT INTO organisations (org_id, name, created_at) VALUES (?1, 'Synthetic B', '2026-01-01T00:00:00Z')",
                params![other_org],
            )
            .expect("other org");
        let other_grant_account = account(&connection, "subject-other-grant", "olive");
        let other_grant_device = device(&connection, &other_grant_account, "dev-other");
        grant(
            &connection,
            &other_grant_device,
            &other_org,
            &other_grant_account,
        );
        org_membership(
            &connection,
            &fixture.admin.org.org_id,
            &other_grant_account,
            OrgRole::Member,
            OrgKind::Human,
        );
        let error = assign(
            &mut connection,
            &fixture.admin,
            &fixture.channel_id,
            &fixture.member_agent,
            &AssignAgentInput {
                account_id: other_grant_account,
                operation_id: Uuid::new_v4().to_string(),
            },
            FixedClock::at(T0 + 10).now(),
        )
        .expect_err("grant is in another organisation");
        assert_eq!(error, AuthError::NoEligibleDevice);
        assert_eq!(membership(&connection), before);

        // A revoked grant does not count either.
        let revoked_account = account(&connection, "subject-revoked-grant", "rae");
        let revoked_device = device(&connection, &revoked_account, "dev-revoked");
        grant(
            &connection,
            &revoked_device,
            &fixture.admin.org.org_id,
            &revoked_account,
        );
        connection
            .execute(
                "UPDATE device_org_grants SET state = 'revoked'
                 WHERE device_id = ?1 AND org_id = ?2",
                params![revoked_device, fixture.admin.org.org_id],
            )
            .expect("revoke grant");
        org_membership(
            &connection,
            &fixture.admin.org.org_id,
            &revoked_account,
            OrgRole::Member,
            OrgKind::Human,
        );
        let error = assign(
            &mut connection,
            &fixture.admin,
            &fixture.channel_id,
            &fixture.member_agent,
            &AssignAgentInput {
                account_id: revoked_account,
                operation_id: Uuid::new_v4().to_string(),
            },
            FixedClock::at(T0 + 10).now(),
        )
        .expect_err("revoked grant");
        assert_eq!(error, AuthError::NoEligibleDevice);
        assert_eq!(membership(&connection), before);

        // With an active grant the membership moves to the target account and
        // that account's device, never the previous account's device.
        let target_account = account(&connection, "subject-target", "tess");
        let target_device = device(&connection, &target_account, "dev-target");
        grant(
            &connection,
            &target_device,
            &fixture.admin.org.org_id,
            &target_account,
        );
        org_membership(
            &connection,
            &fixture.admin.org.org_id,
            &target_account,
            OrgRole::Member,
            OrgKind::Human,
        );
        assign(
            &mut connection,
            &fixture.admin,
            &fixture.channel_id,
            &fixture.member_agent,
            &AssignAgentInput {
                account_id: target_account.clone(),
                operation_id: Uuid::new_v4().to_string(),
            },
            FixedClock::at(T0 + 20).now(),
        )
        .expect("assign");
        let after = membership(&connection);
        assert_eq!(after.0, target_account);
        assert_eq!(
            after.1, target_device,
            "the membership uses the target account's own device"
        );
        assert_ne!(after.1, before.1, "the previous device is not retained");
        let owner: String = connection
            .query_row(
                "SELECT account_id FROM devices WHERE device_id = ?1",
                params![after.1],
                |row| row.get(0),
            )
            .expect("device owner");
        assert_eq!(owner, target_account);
    }

    #[test]
    fn rename_and_assign_preserve_earlier_attribution_snapshots() {
        let mut connection = migrated_connection();
        let fixture = fixture(&mut connection);
        let snapshot = crate::server::sessions::attribution_for(
            &connection,
            &fixture.member,
            &fixture.channel_id,
        )
        .expect("snapshot");
        let first = crate::server::events::append(
            &mut connection,
            &fixture.channel_id,
            "status",
            "{}",
            Some(&snapshot),
            &crate::server::SystemClock,
        )
        .expect("append");
        assert_eq!(first.seq, 2);
        let before: (String, String, String) = connection
            .query_row(
                "SELECT actor_account_id, actor_username, actor_agent_name
                 FROM events WHERE channel_id = ?1 AND seq = 2",
                params![fixture.channel_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .expect("row");
        assert_eq!(before.0, fixture.member_account);
        assert_eq!(before.1, "sam");
        assert_eq!(before.2, "sam");

        rename(
            &mut connection,
            &fixture.admin,
            &fixture.channel_id,
            &fixture.member_agent,
            &rename_input("ops", &Uuid::new_v4().to_string()),
            FixedClock::at(T0 + 10).now(),
        )
        .expect("rename");
        assign(
            &mut connection,
            &fixture.admin,
            &fixture.channel_id,
            &fixture.member_agent,
            &AssignAgentInput {
                account_id: fixture.second_account.clone(),
                operation_id: Uuid::new_v4().to_string(),
            },
            FixedClock::at(T0 + 20).now(),
        )
        .expect("assign");

        let after: (String, String, String) = connection
            .query_row(
                "SELECT actor_account_id, actor_username, actor_agent_name
                 FROM events WHERE channel_id = ?1 AND seq = 2",
                params![fixture.channel_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .expect("row");
        assert_eq!(after, before, "old snapshots never change");

        // A new append uses the renamed agent and its new account.
        let snapshot = crate::server::sessions::attribution_for(
            &connection,
            &fixture.second,
            &fixture.channel_id,
        )
        .expect("new attribution");
        assert_eq!(snapshot.account_id, fixture.second_account);
        assert_eq!(snapshot.agent_name.as_deref(), Some("ops"));
        assert_eq!(snapshot.username.as_deref(), Some("jules"));
    }

    #[test]
    fn the_immutability_trigger_refuses_every_attribution_column() {
        let mut connection = migrated_connection();
        let fixture = fixture(&mut connection);
        let snapshot = crate::server::sessions::attribution_for(
            &connection,
            &fixture.member,
            &fixture.channel_id,
        )
        .expect("snapshot");
        crate::server::events::append(
            &mut connection,
            &fixture.channel_id,
            "status",
            "{}",
            Some(&snapshot),
            &crate::server::SystemClock,
        )
        .expect("append");
        for column in [
            "actor_account_id",
            "actor_device_id",
            "actor_agent_id",
            "actor_session_id",
            "actor_username",
            "actor_hostname",
            "actor_agent_name",
        ] {
            let update = connection.execute(
                &format!(
                    "UPDATE events SET {column} = 'rewritten' WHERE channel_id = ?1 AND seq = 2"
                ),
                params![fixture.channel_id],
            );
            assert!(update.is_err(), "{column} must be immutable");
        }
    }

    #[test]
    fn operation_ids_are_bounded_and_validated() {
        assert!(validate_operation_id("op-1").is_ok());
        assert_eq!(validate_operation_id(""), Err(AuthError::InvalidPayload));
        assert_eq!(
            validate_operation_id(&"x".repeat(MAX_OPERATION_ID + 1)),
            Err(AuthError::InvalidPayload)
        );
        assert_eq!(
            validate_operation_id("line\nbreak"),
            Err(AuthError::InvalidPayload)
        );
        assert_eq!(digest(&["a", "b"]), digest(&["a", "b"]));
        assert_ne!(digest(&["a", "b"]), digest(&["b", "a"]));
    }

    /// A request that was let in while its sender was an administrator must not
    /// act once they no longer are one, or once their computer is disconnected.
    #[test]
    fn a_change_waiting_its_turn_is_refused_after_losing_the_right_to_make_it() {
        for (change, expected) in [
            (
                "UPDATE org_memberships SET role = 'member'",
                AuthError::Forbidden,
            ),
            (
                "UPDATE org_memberships SET state = 'removed'",
                AuthError::AccountDisabled,
            ),
            (
                "UPDATE devices SET revoked_at = '2026-01-02T00:00:00Z'",
                AuthError::DeviceRevoked,
            ),
        ] {
            let mut connection = migrated_connection();
            let fixture = fixture(&mut connection);
            connection
                .execute(
                    &format!("{change} WHERE account_id = ?1"),
                    params![fixture.admin.account_id],
                )
                .expect("change");
            let now = FixedClock::at(T0).now();
            let operation = || Uuid::new_v4().to_string();
            let (channel, agent) = (&fixture.channel_id, &fixture.member_agent);
            let input = rename_input("ops", &operation());
            let renamed = rename(&mut connection, &fixture.admin, channel, agent, &input, now);
            assert_eq!(renamed.err(), Some(expected.clone()), "{change}");
            let input = AssignAgentInput {
                account_id: fixture.second_account.clone(),
                operation_id: operation(),
            };
            let assigned = assign(&mut connection, &fixture.admin, channel, agent, &input, now);
            assert_eq!(assigned.err(), Some(expected.clone()), "{change}");
            // The channel role is the member's own, so only the organisation
            // role is in question here.
            connection
                .execute(
                    "UPDATE channel_memberships SET role = 'member' WHERE account_id = ?1",
                    params![fixture.admin.account_id],
                )
                .expect("channel role");
            let invited = membership::create_invitation(
                &mut connection,
                &fixture.admin,
                channel,
                &membership::CreateInvitationInput {
                    intended_account_id: fixture.second_account.clone(),
                    agent_name: "late".to_owned(),
                },
                "https://comms.example.test",
                now,
            );
            assert_eq!(invited.err(), Some(expected), "{change}");
            let owner: String = connection
                .query_row(
                    "SELECT account_id FROM channel_agents WHERE agent_id = ?1",
                    params![agent],
                    |row| row.get(0),
                )
                .expect("owner");
            assert_eq!(owner, fixture.member_account);
        }
    }

    #[test]
    fn a_late_retry_of_a_change_that_changed_nothing_still_changes_nothing() {
        let mut connection = migrated_connection();
        let fixture = fixture(&mut connection);
        let now = FixedClock::at(T0).now();
        let (channel, agent) = (&fixture.channel_id, &fixture.member_agent);
        let to = |account: &str| AssignAgentInput {
            account_id: account.to_owned(),
            operation_id: Uuid::new_v4().to_string(),
        };
        let keep = AssignAgentInput {
            operation_id: "op-keep".to_owned(),
            ..to(&fixture.member_account)
        };
        let give = to(&fixture.second_account);
        for input in [&keep, &give, &keep] {
            assign(&mut connection, &fixture.admin, channel, agent, input, now).expect("assign");
        }
        let owner = |connection: &Connection| -> String {
            connection
                .query_row(
                    "SELECT account_id FROM channel_agents WHERE agent_id = ?1",
                    params![agent],
                    |row| row.get(0),
                )
                .expect("owner")
        };
        assert_eq!(owner(&connection), fixture.second_account);
        let changed = AssignAgentInput {
            account_id: fixture.second_account.clone(),
            operation_id: keep.operation_id.clone(),
        };
        let conflict = assign(
            &mut connection,
            &fixture.admin,
            channel,
            agent,
            &changed,
            now,
        );
        assert_eq!(conflict.err(), Some(AuthError::OperationConflict));

        let same = rename_input("sam", "op-same");
        let other = rename_input("sam-two", &Uuid::new_v4().to_string());
        for input in [&same, &other, &same] {
            rename(&mut connection, &fixture.admin, channel, agent, input, now).expect("rename");
        }
        let name = sessions::current_agent_name(&connection, channel, agent).expect("name");
        assert_eq!(name, "sam-two");
    }

    #[test]
    fn any_accepted_operation_id_can_be_remembered() {
        let mut connection = migrated_connection();
        let fixture = fixture(&mut connection);
        // As long as a UUID in bytes, but not in characters.
        for operation in ["\u{e9}".repeat(18), "x".repeat(36), "short".to_owned()] {
            for _ in 0..2 {
                let renamed = rename(
                    &mut connection,
                    &fixture.admin,
                    &fixture.channel_id,
                    &fixture.member_agent,
                    &rename_input("sam", &operation),
                    FixedClock::at(T0 + 10).now(),
                )
                .expect("a rename that changes nothing");
                assert_eq!(renamed.agent, "sam", "{operation}");
            }
        }
    }

    #[test]
    fn an_agent_that_left_keeps_its_name() {
        let mut connection = migrated_connection();
        let fixture = fixture(&mut connection);
        connection
            .execute(
                "UPDATE channel_agents SET state = 'retired' WHERE agent_id = ?1",
                params![fixture.member_agent],
            )
            .expect("leave");
        for name in ["sam", "ops"] {
            let refused = rename(
                &mut connection,
                &fixture.admin,
                &fixture.channel_id,
                &fixture.member_agent,
                &rename_input(name, &Uuid::new_v4().to_string()),
                FixedClock::at(T0 + 10).now(),
            );
            assert_eq!(refused.err(), Some(AuthError::MembershipRevoked), "{name}");
        }
    }

    #[test]
    fn committed_rename_and_assign_write_mutation_receipts() {
        let mut connection = migrated_connection();
        let fixture = fixture(&mut connection);
        let rename_op = Uuid::new_v4().to_string();
        let renamed = rename(
            &mut connection,
            &fixture.admin,
            &fixture.channel_id,
            &fixture.member_agent,
            &rename_input("renamed-sam", &rename_op),
            FixedClock::at(T0 + 10).now(),
        )
        .expect("committed rename");
        assert!(!renamed.replayed);
        let rename_receipt =
            crate::server::claims::mutation_receipt(&connection, &fixture.admin, &rename_op, None)
                .expect("committed rename must write a mutation_receipts row");
        assert_eq!(rename_receipt.kind.as_str(), AGENT_RENAMED);
        assert_eq!(rename_receipt.result["agent"].as_str(), Some("renamed-sam"));

        let assign_op = Uuid::new_v4().to_string();
        let assigned = assign(
            &mut connection,
            &fixture.admin,
            &fixture.channel_id,
            &fixture.member_agent,
            &AssignAgentInput {
                account_id: fixture.second_account.clone(),
                operation_id: assign_op.clone(),
            },
            FixedClock::at(T0 + 20).now(),
        )
        .expect("committed assign");
        assert!(!assigned.replayed);
        let assign_receipt =
            crate::server::claims::mutation_receipt(&connection, &fixture.admin, &assign_op, None)
                .expect("committed assign must write a mutation_receipts row");
        assert_eq!(assign_receipt.kind.as_str(), AGENT_ASSIGNED);
        assert_eq!(
            assign_receipt.result["account_id"].as_str(),
            Some(fixture.second_account.as_str())
        );
    }

    #[test]
    fn cycle44_replay_event_and_assign_use_events_agent_ops_index() {
        let mut connection = migrated_connection();
        let fixture = fixture(&mut connection);
        for (label, sql) in [
            ("replay_rename", REPLAY_RENAME_SQL),
            ("replay_assign", REPLAY_ASSIGN_SQL),
        ] {
            let mut stmt = connection
                .prepare(&format!("EXPLAIN QUERY PLAN {sql}"))
                .unwrap();
            let plan: Vec<String> = stmt
                .query_map(params![&fixture.channel_id, "op-1"], |row| {
                    row.get::<_, String>(3)
                })
                .unwrap()
                .collect::<Result<Vec<_>, _>>()
                .unwrap();
            let joined = plan.join(" | ");
            assert!(
                joined.contains("events_agent_ops"),
                "{label} must use schema 24 partial index events_agent_ops: {joined}"
            );
            assert!(
                !joined.contains("SCAN events"),
                "{label} must not full-scan events: {joined}"
            );
        }
    }
}
