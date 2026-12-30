//! Human account departure from one channel (F-039).
//!
//! The caller's account and device come from `AuthContext`, never from the
//! request body. One `BEGIN IMMEDIATE` transaction revokes every active channel
//! membership of the account, ends its channel sessions, revokes its claims,
//! retires its agents and names, returns its work and duties to unassigned and
//! clears a held coordinator role. The last channel admin is guarded before any
//! write: another active membership must be named for promotion. Messages,
//! events and receipts stay. The account may rejoin through the current
//! admission policy with a new agent name.

use crate::server::claims;
use crate::server::context::AuthContext;
use crate::server::coordination::{
    self, digest, resolve_open_channel, stored_receipt, write_receipt,
};
use crate::server::error::AuthError;
use crate::server::events::{self, append_in_transaction, rfc3339_utc};
use crate::server::is_uuid;
use crate::server::membership::require_active_member;
use crate::server::sessions;
use crate::server::stream::StreamHub;
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::time::SystemTime;

pub const KIND_ACCOUNT_LEAVE: &str = "account_leave";
/// How many agent IDs fit in a receipt of 4 KiB with room to spare.
const MAX_RECEIPT_AGENTS: usize = 50;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccountLeaveInput {
    pub channel_id: String,
    pub operation_id: String,
    pub transfer_admin_to_agent_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccountLeaveOutcome {
    pub state: String,
    pub account_id: String,
    pub revoked_agents: Vec<String>,
    pub sessions_ended: i64,
    pub admin_transferred_to_agent_id: Option<String>,
    pub event_id: String,
    pub replayed: bool,
}

fn validate(input: &AccountLeaveInput) -> Result<(), AuthError> {
    if !is_uuid(&input.operation_id) {
        return Err(AuthError::InvalidPayload);
    }
    if let Some(target) = &input.transfer_admin_to_agent_id
        && !is_uuid(target)
    {
        return Err(AuthError::InvalidPayload);
    }
    Ok(())
}

fn digest_for(input: &AccountLeaveInput) -> String {
    digest(&[
        &input.channel_id,
        input
            .transfer_admin_to_agent_id
            .as_deref()
            .unwrap_or_default(),
    ])
}

/// Leave one channel as a human account. A byte-identical replay returns the
/// stored account-keyed receipt with `replayed: true`.
pub fn account_leave(
    connection: &mut Connection,
    context: &AuthContext,
    input: &AccountLeaveInput,
    now: SystemTime,
    hints: Option<&StreamHub>,
) -> Result<AccountLeaveOutcome, AuthError> {
    validate(input)?;
    let now_text = rfc3339_utc(now);
    let transaction = connection
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|_| AuthError::Internal)?;
    // Another organisation or a missing channel is the uniform 404, before the
    // receipt lookup, exactly like F-037's departure.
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
    let expected_digest = digest_for(input);
    if let Some(result_json) = stored_receipt(
        &transaction,
        &input.channel_id,
        &context.account_id,
        &input.operation_id,
        &expected_digest,
        &[KIND_ACCOUNT_LEAVE],
    )? {
        let result = crate::server::transitions::whole_result(
            &transaction,
            &input.channel_id,
            &result_json,
        )?;
        let mut outcome: AccountLeaveOutcome =
            serde_json::from_value(result).map_err(|_| AuthError::Internal)?;
        outcome.replayed = true;
        transaction.commit().map_err(|_| AuthError::Internal)?;
        return Ok(outcome);
    }
    require_active_member(&transaction, context)?;
    let channel = resolve_open_channel(&transaction, context, &input.channel_id)?;

    let members: Vec<(String, String)> = {
        let mut statement = transaction
            .prepare(
                "SELECT agent_id, role FROM channel_memberships
                 WHERE channel_id = ?1 AND account_id = ?2 AND state = 'active'
                 ORDER BY joined_at, agent_id",
            )
            .map_err(|_| AuthError::Internal)?;
        let rows = statement
            .query_map(params![&channel.channel_id, &context.account_id], |row| {
                Ok((row.get(0)?, row.get(1)?))
            })
            .map_err(|_| AuthError::Internal)?;
        rows.collect::<Result<Vec<_>, _>>()
            .map_err(|_| AuthError::Internal)?
    };
    if members.is_empty() {
        return Err(AuthError::NotFound);
    }
    let agent_ids: Vec<String> = members.iter().map(|(agent, _)| agent.clone()).collect();
    let account_is_admin = members.iter().any(|(_, role)| role == "admin");

    let mut admin_transferred = None;
    if let Some(target) = &input.transfer_admin_to_agent_id {
        // The transfer target must be another active channel membership whose
        // account is an active human member of the channel's organisation. A
        // disabled organisation member keeps an active channel membership but
        // cannot receive the admin role (F-039 fix pass).
        let eligible: bool = transaction
            .query_row(
                "SELECT EXISTS(
                     SELECT 1 FROM channel_memberships m
                     JOIN channel_agents a ON a.agent_id = m.agent_id
                        AND a.state = 'active'
                     JOIN org_memberships o ON o.account_id = m.account_id
                        AND o.org_id = ?4 AND o.state = 'active'
                        AND o.kind = 'human'
                     WHERE m.channel_id = ?1 AND m.agent_id = ?2
                       AND m.state = 'active' AND m.account_id <> ?3
                 )",
                params![
                    &channel.channel_id,
                    target,
                    &context.account_id,
                    &context.org.org_id
                ],
                |row| row.get(0),
            )
            .map_err(|_| AuthError::Internal)?;
        if !eligible {
            return Err(AuthError::SuccessorRevoked);
        }
    }
    if account_is_admin {
        // Another channel admin counts only while that account is an active
        // human organisation member. A disabled membership leaves the channel
        // with no usable human administrator, so the guard must not be
        // satisfied by it.
        let other_admin: bool = transaction
            .query_row(
                "SELECT EXISTS(
                     SELECT 1 FROM channel_memberships m
                     JOIN org_memberships o ON o.account_id = m.account_id
                        AND o.org_id = ?3 AND o.state = 'active'
                        AND o.kind = 'human'
                     WHERE m.channel_id = ?1 AND m.state = 'active'
                       AND m.role = 'admin' AND m.account_id <> ?2
                 )",
                params![
                    &channel.channel_id,
                    &context.account_id,
                    &context.org.org_id
                ],
                |row| row.get(0),
            )
            .map_err(|_| AuthError::Internal)?;
        if !other_admin {
            let Some(target) = &input.transfer_admin_to_agent_id else {
                return Err(AuthError::LastChannelAdmin);
            };
            transaction
                .execute(
                    "UPDATE channel_memberships SET role = 'admin'
                     WHERE channel_id = ?1 AND agent_id = ?2 AND state = 'active'",
                    params![&channel.channel_id, target],
                )
                .map_err(|_| AuthError::Internal)?;
            admin_transferred = Some(target.clone());
        } else if let Some(target) = &input.transfer_admin_to_agent_id {
            transaction
                .execute(
                    "UPDATE channel_memberships SET role = 'admin'
                     WHERE channel_id = ?1 AND agent_id = ?2 AND state = 'active'",
                    params![&channel.channel_id, target],
                )
                .map_err(|_| AuthError::Internal)?;
            admin_transferred = Some(target.clone());
        }
    }

    // Every work item held by one of the account's agents is checked before
    // anything moves. An abandoned effect is promoted first; an unresolved
    // uncertain or in-flight effect refuses the whole departure (S7-R5).
    // Query per active agent_id so SQLite probes `work_assignments_by_holder`
    // directly without scanning all historical channel work items (ARCH50-002).
    let mut work_ids: Vec<String> = Vec::new();
    {
        let mut statement = transaction
            .prepare(
                "SELECT work_id FROM work_assignments
                 WHERE channel_id = ?1
                   AND holder_agent_id = ?2
                   AND holder_agent_id IS NOT NULL
                 ORDER BY work_id",
            )
            .map_err(|_| AuthError::Internal)?;
        for agent_id in &agent_ids {
            let rows = statement
                .query_map(params![&channel.channel_id, agent_id], |row| {
                    row.get::<_, String>(0)
                })
                .map_err(|_| AuthError::Internal)?;
            for row in rows {
                work_ids.push(row.map_err(|_| AuthError::Internal)?);
            }
        }
    }
    work_ids.sort();
    work_ids.dedup();
    for work_id in &work_ids {
        claims::promote_abandoned_effects_for_work(
            &transaction,
            &channel.channel_id,
            work_id,
            &now_text,
        )?;
        if let Some((effect_id, effect_ref)) =
            claims::unreconciled_effect_for_work(&transaction, &channel.channel_id, work_id)?
        {
            return Err(AuthError::EffectUncertain {
                effect_id,
                effect_ref,
            });
        }
    }

    for agent_id in &agent_ids {
        if let Some((effect_id, effect_ref)) =
            claims::unreconciled_effect_of_agent(&transaction, &channel.channel_id, agent_id)?
        {
            return Err(AuthError::EffectUncertain {
                effect_id,
                effect_ref,
            });
        }
    }

    // Return held work and duties to unassigned with revision + 1 while the
    // memberships are still active, so a human departure never leaves work on a
    // retired agent.
    {
        let mut statement = transaction
            .prepare(
                "UPDATE work_assignments
                 SET holder_agent_id = NULL, revision = revision + 1, updated_at = ?1
                 WHERE channel_id = ?2
                   AND holder_agent_id = ?3
                   AND holder_agent_id IS NOT NULL",
            )
            .map_err(|_| AuthError::Internal)?;
        for agent_id in &agent_ids {
            statement
                .execute(params![&now_text, &channel.channel_id, agent_id])
                .map_err(|_| AuthError::Internal)?;
        }
    }
    transaction
        .execute(
            "UPDATE named_duties
             SET holder_agent_id = NULL, revision = revision + 1, updated_at = ?1
             WHERE channel_id = ?2 AND state = 'active'
               AND holder_agent_id IN (
                   SELECT agent_id FROM channel_memberships
                   WHERE channel_id = ?2 AND account_id = ?3 AND state = 'active')",
            params![&now_text, &channel.channel_id, &context.account_id],
        )
        .map_err(|_| AuthError::Internal)?;

    let coordinator: Option<(String, i64)> = transaction
        .query_row(
            "SELECT holder_agent_id, revision FROM channel_coordinators
             WHERE channel_id = ?1 AND holder_agent_id IS NOT NULL",
            params![&channel.channel_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .map_err(|_| AuthError::Internal)?;
    if let Some((holder, revision)) = coordinator
        && agent_ids.iter().any(|agent| agent == &holder)
    {
        let new_revision = coordination::clear_role(
            &transaction,
            context,
            &channel.channel_id,
            &holder,
            revision,
            &now_text,
        )?;
        let (event_id, _) = coordination::append_role_cleared(
            &transaction,
            context,
            &channel.channel_id,
            Some(&holder),
            &holder,
            revision,
            new_revision,
            &now_text,
        )?;
        coordination::acknowledge_stand_down(
            &transaction,
            &channel.channel_id,
            &event_id,
            &holder,
            &now_text,
        )?;
    }

    for agent_id in &agent_ids {
        claims::revoke_claims_for_agent(&transaction, &channel.channel_id, agent_id, &now_text)?;
    }

    let mut sessions_ended = 0i64;
    for agent_id in &agent_ids {
        sessions_ended += transaction
            .execute(
                "UPDATE agent_sessions SET ended_at = ?1
                 WHERE channel_id = ?2 AND agent_id = ?3
                   AND ended_at IS NULL AND revoked_at IS NULL",
                params![&now_text, &channel.channel_id, agent_id],
            )
            .map_err(|_| AuthError::Internal)? as i64;
        transaction
            .execute(
                "UPDATE channel_agents SET state = 'retired'
                 WHERE channel_id = ?1 AND agent_id = ?2",
                params![&channel.channel_id, agent_id],
            )
            .map_err(|_| AuthError::Internal)?;
        transaction
            .execute(
                "UPDATE channel_memberships SET state = 'revoked'
                 WHERE channel_id = ?1 AND agent_id = ?2",
                params![&channel.channel_id, agent_id],
            )
            .map_err(|_| AuthError::Internal)?;
        transaction
            .execute(
                "UPDATE channel_agent_names SET retired_at = ?1
                 WHERE channel_id = ?2 AND agent_id = ?3 AND retired_at IS NULL",
                params![&now_text, &channel.channel_id, agent_id],
            )
            .map_err(|_| AuthError::Internal)?;
    }

    let attribution = sessions::attribution_for(&transaction, context, &channel.channel_id)?;
    let payload = json!({
        "account_id": context.account_id,
        "agent_ids": agent_ids,
        "sessions_ended": sessions_ended,
        "admin_transferred_to_agent_id": admin_transferred,
    })
    .to_string();
    let event = append_in_transaction(
        &transaction,
        &channel.channel_id,
        events::ACCOUNT_LEFT,
        &payload,
        Some(&attribution),
        &now_text,
    )
    .map_err(crate::server::membership::append_error)?;
    let remaining: Vec<String> = {
        let mut statement = transaction
            .prepare(
                "SELECT m.agent_id FROM channel_memberships m
                 JOIN channel_agents a ON a.agent_id = m.agent_id AND a.state = 'active'
                 WHERE m.channel_id = ?1 AND m.state = 'active'
                 ORDER BY m.agent_id",
            )
            .map_err(|_| AuthError::Internal)?;
        let rows = statement
            .query_map(params![&channel.channel_id], |row| row.get(0))
            .map_err(|_| AuthError::Internal)?;
        rows.collect::<Result<Vec<_>, _>>()
            .map_err(|_| AuthError::Internal)?
    };
    for recipient in &remaining {
        transaction
            .execute(
                "INSERT INTO notice_receipts
                 (channel_id, event_id, recipient_agent_id, revision, notice,
                  delivered_at, acknowledged_at, created_at)
                 VALUES (?1, ?2, ?3, 0, ?4, NULL, NULL, ?5)",
                params![
                    &channel.channel_id,
                    &event.event_id,
                    recipient,
                    coordination::NOTICE_CHANGE,
                    &now_text
                ],
            )
            .map_err(|_| AuthError::Internal)?;
    }

    let outcome = AccountLeaveOutcome {
        state: "left".to_owned(),
        account_id: context.account_id.clone(),
        revoked_agents: agent_ids.clone(),
        sessions_ended,
        admin_transferred_to_agent_id: admin_transferred.clone(),
        event_id: event.event_id.clone(),
        replayed: false,
    };
    let mut result = json!({
        "state": outcome.state,
        "account_id": outcome.account_id,
        "revoked_agents": outcome.revoked_agents,
        "sessions_ended": outcome.sessions_ended,
        "admin_transferred_to_agent_id": outcome.admin_transferred_to_agent_id,
        "event_id": outcome.event_id,
        "replayed": false,
    });
    if outcome.revoked_agents.len() > MAX_RECEIPT_AGENTS {
        // The event of this departure lists them all, so the receipt names it.
        result["revoked_agents"] = json!([]);
        result["agents_event"] = json!(event.seq);
    }
    write_receipt(
        &transaction,
        &channel.channel_id,
        &context.account_id,
        None,
        &input.operation_id,
        &expected_digest,
        KIND_ACCOUNT_LEAVE,
        &result,
        &now_text,
    )?;
    transaction.commit().map_err(|_| AuthError::Internal)?;
    if let Some(hints) = hints {
        hints.publish_hint(
            &context.org.org_id,
            &channel.channel_id,
            event.seq,
            channel.generation,
        );
    }
    Ok(outcome)
}
