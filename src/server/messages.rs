//! Durable message publication and replay receipts (F-023).
//!
//! One `BEGIN IMMEDIATE` transaction re-reads the caller's organisation
//! membership, the channel scoped by organisation, the caller's active channel
//! membership and agent assignment, the caller's open agent session, and (for a
//! reply) the parent message. It then inserts the message, appends
//! `message_published` through the shared append helper, and inserts the receipt
//! carrying the appended sequence. A failed append rolls back the message and
//! the receipt.
//!
//! Identity is never taken from the request: the sender comes from the session
//! and membership rows, the recipient from the addressed name or the parent, and
//! the thread is derived server-side. Bodies and subjects are plaintext columns
//! (S4-R7); the length checks bound plaintext only.

use crate::server::context::AuthContext;
use crate::server::error::AuthError;
use crate::server::events::{append_in_transaction, rfc3339_utc};
use crate::server::is_uuid;
use crate::server::membership::{
    ChannelState, append_error, require_active_member, resolve_channel,
};
use crate::server::sessions;
use crate::server::stream::StreamHub;
use crate::server::work;
use crate::threads::{self, ThreadMessage};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use sha2::{Digest, Sha256};
use std::time::SystemTime;

/// The event kind appended for a committed message.
pub const MESSAGE_PUBLISHED: &str = "message_published";
/// Plaintext bounds. The server schema repeats them as CHECKs.
pub const MAX_SUBJECT: usize = 512;
pub const MAX_BODY: usize = 65_536;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PublishInput {
    pub channel_id: String,
    pub message_id: String,
    pub operation_id: String,
    pub generation: i64,
    pub session_id: String,
    pub kind: String,
    /// The addressed agent's current short name. The server resolves it to the
    /// agent ID inside the transaction.
    pub recipient: Option<String>,
    pub reply_to: Option<String>,
    pub subject: String,
    pub body: String,
    /// Accepted for a uniform request shape and validated against the kind, but
    /// never trusted: the server derives the stored value from `kind`.
    pub requires_response: Option<bool>,
    /// Committed uploads referenced by this message, in manifest order (F-029).
    /// An empty list keeps the S04 digest and publish path.
    pub attachments: Vec<crate::server::uploads::AttachmentInput>,
    /// Explicit evidence references on a resolution (F-030, S5-R5). Empty for
    /// every other kind and for a resolution without evidence.
    pub evidence: Vec<crate::attachments::EvidenceRef>,
    /// The named execution lease on the reply target (F-033). Both fields are
    /// present or absent together. An S04 reply carries neither and keeps its
    /// exact digest.
    pub lease_id: Option<String>,
    pub fencing: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PublishResult {
    pub message_id: String,
    pub seq: i64,
    pub generation: i64,
    pub replayed: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReceiptRecord {
    pub operation_id: String,
    pub channel_id: String,
    pub message_id: String,
    pub seq: i64,
    pub created_at: String,
}

/// Validate the documented request shape before any lookup. Caller identity
/// fields are rejected by the route parser, not here.
pub fn validate_input(input: &PublishInput) -> Result<(), AuthError> {
    if !is_uuid(&input.channel_id)
        || !is_uuid(&input.message_id)
        || !is_uuid(&input.operation_id)
        || !is_uuid(&input.session_id)
    {
        return Err(AuthError::InvalidPayload);
    }
    if let Some(reply_to) = &input.reply_to
        && !is_uuid(reply_to)
    {
        return Err(AuthError::InvalidPayload);
    }
    match (&input.lease_id, input.fencing) {
        (None, None) => {}
        (Some(lease_id), Some(fencing)) => {
            if !is_uuid(lease_id) || fencing < 1 {
                return Err(AuthError::InvalidPayload);
            }
            if input.kind == threads::QUESTION || input.reply_to.is_none() {
                return Err(AuthError::InvalidPayload);
            }
        }
        _ => return Err(AuthError::InvalidPayload),
    }
    if input.generation < 1 {
        return Err(AuthError::InvalidPayload);
    }
    if !threads::is_kind(&input.kind) {
        return Err(AuthError::InvalidKind);
    }
    match input.kind.as_str() {
        threads::QUESTION => {
            if input.reply_to.is_some() || input.requires_response == Some(false) {
                return Err(AuthError::InvalidPayload);
            }
            if let Some(recipient) = &input.recipient
                && !crate::names::is_valid_short_name(recipient)
            {
                return Err(AuthError::InvalidRecipient);
            }
        }
        threads::STATUS => {
            if input.recipient.is_some()
                || input.requires_response == Some(true)
                || input.subject.chars().count() > threads::MAX_STATUS_MARKER
            {
                return Err(AuthError::InvalidPayload);
            }
        }
        threads::CLARIFICATION | threads::ACK | threads::ANSWER | threads::RESOLUTION => {
            if input.reply_to.is_none()
                || input.recipient.is_some()
                || input.requires_response == Some(true)
                || !input.subject.is_empty()
            {
                return Err(AuthError::InvalidPayload);
            }
        }
        _ => return Err(AuthError::InvalidKind),
    }
    if input.subject.chars().count() > MAX_SUBJECT {
        return Err(AuthError::MessageTooLarge);
    }
    if input.body.len() > MAX_BODY || input.body.chars().count() > MAX_BODY {
        return Err(AuthError::MessageTooLarge);
    }
    for attachment in &input.attachments {
        crate::server::uploads::validate_attachment(attachment)?;
    }
    crate::server::uploads::refuse_duplicate_attachment_names(
        &input
            .attachments
            .iter()
            .map(|attachment| attachment.name.clone())
            .collect::<Vec<_>>(),
    )?;
    if !input.evidence.is_empty() {
        if input.kind != threads::RESOLUTION {
            return Err(AuthError::InvalidPayload);
        }
        if input.evidence.len() > crate::attachments::MAX_ATTACHMENTS {
            return Err(AuthError::InvalidEvidence);
        }
    }
    Ok(())
}

/// Map the shared reply-rule refusal onto the server error envelope.
fn reply_error(error: threads::ReplyRuleError) -> AuthError {
    match error {
        threads::ReplyRuleError::InvalidParent => AuthError::InvalidParent,
        threads::ReplyRuleError::NotRequester => AuthError::NotRequester,
        threads::ReplyRuleError::ThreadResolved => AuthError::ThreadResolved,
        threads::ReplyRuleError::ThreadNotAnswered => AuthError::ThreadNotAnswered,
    }
}

/// Load every message in one thread, in committed event order, with the
/// immutable attribution account and the caller's visibility boundary. The
/// sequence comes from the receipt's unique `(channel_id, message_id)` index
/// and the attribution from the event primary key, so no `json_extract` scan of
/// `events` is needed. The caller's `visible_from_seq` hides older messages
/// from the parent lookup; the rest are still loaded so the requester and
/// derived state are complete.
const LOAD_THREAD_SQL: &str = "SELECT m.message_id, m.parent_id, m.thread_id, m.sender_agent_id,
            m.recipient_agent_id, m.kind, m.subject,
            COALESCE(e.actor_account_id, 'unknown'), r.seq
     FROM messages m
     JOIN message_receipts r
       ON r.channel_id = m.channel_id AND r.message_id = m.message_id
     LEFT JOIN events e
       ON e.channel_id = r.channel_id AND e.seq = r.seq
      AND e.kind = 'message_published'
     WHERE m.channel_id = ?1 AND m.thread_id = ?2
     ORDER BY r.seq";

fn load_thread(
    connection: &Connection,
    channel_id: &str,
    thread_id: &str,
    visible_from_seq: i64,
) -> Result<Vec<ThreadMessage>, AuthError> {
    let mut statement = connection
        .prepare(LOAD_THREAD_SQL)
        .map_err(|_| AuthError::Internal)?;
    let rows = statement
        .query_map(params![channel_id, thread_id], |row| {
            let sequence: i64 = row.get(8)?;
            Ok(ThreadMessage {
                message_id: row.get(0)?,
                parent_id: row.get(1)?,
                thread_id: row.get(2)?,
                sender_agent_id: row.get(3)?,
                recipient_agent_id: row.get(4)?,
                kind: row.get(5)?,
                subject: row.get(6)?,
                account_id: row.get(7)?,
                visible: sequence >= visible_from_seq,
            })
        })
        .map_err(|_| AuthError::Internal)?;
    rows.collect::<Result<Vec<_>, _>>()
        .map_err(|_| AuthError::Internal)
}

/// Commit one message, its event and its receipt in one writer transaction.
/// This wrapper carries no hint sink; the writer uses `publish_with_hints`.
#[allow(dead_code)] // Unit tests call it directly; the writer uses the hint-aware form.
pub fn publish(
    connection: &mut Connection,
    context: &AuthContext,
    input: &PublishInput,
    now: SystemTime,
) -> Result<PublishResult, AuthError> {
    publish_with_hints(connection, context, input, now, None)
}

/// Commit one message and, only after the transaction commits, publish one
/// content-free hint. A rolled-back transaction or a replay publishes nothing:
/// the hint is a wake-up signal for a new head, never a durable record.
pub fn publish_with_hints(
    connection: &mut Connection,
    context: &AuthContext,
    input: &PublishInput,
    now: SystemTime,
    hints: Option<&StreamHub>,
) -> Result<PublishResult, AuthError> {
    let transaction = connection
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|_| AuthError::Internal)?;
    let result = publish_in_transaction(&transaction, context, input, now);
    // Lease expiration deliberately persists its terminal state even though
    // the requested message was refused.
    if result.is_ok() || matches!(&result, Err(AuthError::LeaseExpired)) {
        transaction.commit().map_err(|_| AuthError::Internal)?;
    }
    if let Ok(published) = &result {
        hint_after_commit(context, &input.channel_id, published, hints);
    }
    result
}

pub(crate) fn hint_after_commit(
    context: &AuthContext,
    channel: &str,
    result: &PublishResult,
    hints: Option<&StreamHub>,
) {
    if let Some(hub) = hints
        && !result.replayed
    {
        hub.publish_hint(&context.org.org_id, channel, result.seq, result.generation);
    }
}

pub(crate) fn publish_in_transaction(
    transaction: &rusqlite::Transaction<'_>,
    context: &AuthContext,
    input: &PublishInput,
    now: SystemTime,
) -> Result<PublishResult, AuthError> {
    validate_input(input)?;
    let now_text = rfc3339_utc(now);

    require_active_member(transaction, context)?;
    let channel = resolve_channel(transaction, &context.org.org_id, &input.channel_id)?
        .ok_or(AuthError::NotFound)?;

    // The session must belong to this caller's account, device and agent. The
    // agent must still be active in the channel with an active membership.
    // An ended session sends nothing new, yet it still gets the receipt of what
    // it sent, and hears first that the channel closed or moved on.
    let session: Option<(String, String, String, String, bool, String)> = transaction
        .query_row(
            "SELECT agent_id, account_id, device_id, org_id, ended_at IS NOT NULL, last_seen
             FROM agent_sessions
             WHERE session_id = ?1 AND channel_id = ?2 AND revoked_at IS NULL",
            params![input.session_id, channel.channel_id],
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
    let Some((agent_id, session_account, session_device, session_org, ended, last_seen)) = session
    else {
        return Err(AuthError::SessionClosed);
    };
    if session_account != context.account_id
        || session_device != context.device_id
        || session_org != context.org.org_id
    {
        return Err(AuthError::SessionClosed);
    }
    let agent_active: bool = transaction
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM channel_agents
             WHERE agent_id = ?1 AND channel_id = ?2 AND account_id = ?3 AND state = 'active')",
            params![agent_id, channel.channel_id, context.account_id],
            |row| row.get(0),
        )
        .map_err(|_| AuthError::Internal)?;
    let membership_active: Option<i64> = transaction
        .query_row(
            "SELECT visible_from_seq FROM channel_memberships
             WHERE channel_id = ?1 AND agent_id = ?2 AND account_id = ?3 AND state = 'active'",
            params![channel.channel_id, agent_id, context.account_id],
            |row| row.get(0),
        )
        .optional()
        .map_err(|_| AuthError::Internal)?;
    let Some(visible_from_seq) = membership_active else {
        return Err(AuthError::NotFound);
    };
    if !agent_active {
        return Err(AuthError::NotFound);
    }

    // The digest covers exactly the submitted fields, so a replay still matches
    // after a recipient rename or reassignment, or after a parent or generation
    // change. The receipt is read before the recipient and parent are resolved
    // and before the lifecycle checks: it answers the in-command S4-R1 retry
    // with the original IDs even when the current names or state differ.
    let digest = request_digest(input);
    let existing: Option<(String, String, i64)> = transaction
        .query_row(
            "SELECT digest, message_id, seq FROM message_receipts
             WHERE channel_id = ?1 AND sender_agent_id = ?2 AND operation_id = ?3",
            params![channel.channel_id, agent_id, input.operation_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()
        .map_err(|_| AuthError::Internal)?;
    if let Some((stored_digest, message_id, seq)) = existing {
        if stored_digest != digest {
            return Err(AuthError::OperationConflict);
        }
        return Ok(PublishResult {
            message_id,
            seq,
            generation: channel.generation,
            replayed: true,
        });
    }

    // A client that reuses a committed message ID under a different operation
    // ID is not replaying: its receipt lookup above found nothing, yet the
    // messages primary key `(channel_id, message_id)` already holds the row.
    // Answer the documented, non-retryable 409 `operation_conflict` instead of
    // letting the insert constraint surface as `internal_error`. The writer is
    // sequential, so this scoped lookup inside the IMMEDIATE transaction is
    // authoritative.
    let duplicate_message: bool = transaction
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM messages WHERE channel_id = ?1 AND message_id = ?2)
                 OR EXISTS(SELECT 1 FROM message_retirements
                           WHERE channel_id = ?1 AND message_id = ?2)",
            params![channel.channel_id, input.message_id],
            |row| row.get(0),
        )
        .map_err(|_| AuthError::Internal)?;
    if duplicate_message {
        return Err(AuthError::OperationConflict);
    }

    // A new message needs an open channel at the caller's generation. The
    // lifecycle state is checked before the generation (plan order).
    if channel.state != ChannelState::Open {
        return Err(AuthError::ChannelNotOpen);
    }
    if channel.generation != input.generation {
        return Err(AuthError::StaleGeneration);
    }
    if ended {
        return Err(AuthError::SessionClosed);
    }
    crate::server::sessions::require_heard(now, &last_seen)?;

    let policy = crate::server::content_policy::channel_policy(
        transaction,
        &context.org.org_id,
        &channel.channel_id,
    )?;
    policy.scan(crate::content_guard::Field::Subject, &input.subject, None)?;
    policy.scan(crate::content_guard::Field::Body, &input.body, None)?;

    let (parent_id, thread_id, recipient_id) = if let Some(parent_id) = &input.reply_to {
        // The parent must be readable and its thread complete. A parent in
        // another channel is simply absent from this scoped lookup.
        let parent_thread: Option<String> = transaction
            .query_row(
                "SELECT thread_id FROM messages WHERE channel_id = ?1 AND message_id = ?2",
                params![channel.channel_id, parent_id],
                |row| row.get(0),
            )
            .optional()
            .map_err(|_| AuthError::Internal)?;
        let Some(parent_thread) = parent_thread else {
            // A parent that has no message row but a retirement record was
            // retired by a trim: the reply is a content-free refusal and
            // writes nothing (F-046).
            let retired: bool = transaction
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM message_retirements
                                   WHERE channel_id = ?1 AND message_id = ?2)",
                    params![channel.channel_id, parent_id],
                    |row| row.get(0),
                )
                .map_err(|_| AuthError::Internal)?;
            return Err(if retired {
                AuthError::ThreadRetired
            } else {
                AuthError::InvalidParent
            });
        };
        let thread = load_thread(
            transaction,
            &channel.channel_id,
            &parent_thread,
            visible_from_seq,
        )?;
        // F-036: the current work holder of the thread root may acknowledge and
        // answer in place of the original recipient. A thread without a work row
        // (a standalone status or a pre-008 thread) keeps the F-027 rule.
        let assigned = work::holder(transaction, &channel.channel_id, &parent_thread)?;
        let returned = assigned == Some(None);
        let work_holder = assigned.flatten();
        let root = threads::root_of(&thread).map(|root| {
            (
                root.sender_agent_id.clone(),
                root.recipient_agent_id.is_some(),
            )
        });
        let mut rules = std::borrow::Cow::Borrowed(&thread);
        // A question to one agent that went back to the queue is answered like
        // one that was asked of everybody.
        if returned && let Some((requester, to_one)) = &root {
            for message in rules.to_mut() {
                if let Some(recipient) = &message.recipient_agent_id
                    && work::is_open_to_others(
                        transaction,
                        &channel.channel_id,
                        recipient,
                        requester,
                        *to_one,
                    )?
                {
                    message.recipient_agent_id = None;
                }
            }
        }
        threads::validate_reply(
            &input.kind,
            parent_id,
            &agent_id,
            &context.account_id,
            &rules,
            work_holder.as_deref(),
            &input.subject,
        )
        .map_err(|error| match reply_error(error) {
            AuthError::InvalidParent
                if thread
                    .iter()
                    .any(|message| message.message_id == *parent_id && message.visible) =>
            {
                AuthError::NotAnswerable
            }
            error => error,
        })?;
        let parent = thread
            .iter()
            .find(|message| message.message_id == *parent_id)
            .ok_or(AuthError::InvalidParent)?;
        (
            Some(parent_id.clone()),
            parent.thread_id.clone(),
            threads::reply_recipient(
                &input.kind,
                &rules,
                parent,
                &agent_id,
                work_holder.as_deref(),
                returned,
                returned
                    && !crate::server::membership::can_take_work(
                        transaction,
                        &channel.channel_id,
                        &parent.sender_agent_id,
                    )?,
            ),
        )
    } else {
        match input.kind.as_str() {
            threads::QUESTION => {
                let recipient = match &input.recipient {
                    Some(name) => {
                        let resolved: Option<String> = transaction
                            .query_row(
                                "SELECT a.agent_id FROM channel_agents a
                                 JOIN channel_agent_names n
                                     ON n.agent_id = a.agent_id AND n.channel_id = a.channel_id
                                 WHERE a.channel_id = ?1 AND n.name = ?2
                                   AND a.state = 'active' AND n.retired_at IS NULL",
                                params![channel.channel_id, name],
                                |row| row.get(0),
                            )
                            .optional()
                            .map_err(|_| AuthError::Internal)?;
                        let Some(recipient) = resolved else {
                            return Err(AuthError::InvalidRecipient);
                        };
                        if recipient == agent_id {
                            return Err(AuthError::InvalidRecipient);
                        }
                        if !crate::server::membership::can_take_work(
                            transaction,
                            &channel.channel_id,
                            &recipient,
                        )? {
                            return Err(AuthError::InvalidRecipient);
                        }
                        Some(recipient)
                    }
                    None => None,
                };
                (None, input.message_id.clone(), recipient)
            }
            // A standalone status is its own informational thread and has no
            // recipient. Every other kind is a reply (checked above).
            threads::STATUS => (None, input.message_id.clone(), None),
            _ => return Err(AuthError::InvalidPayload),
        }
    };

    super::project_broker::direct(
        transaction,
        context,
        &channel.channel_id,
        &agent_id,
        recipient_id.as_deref(),
        now,
    )?;
    let requires_response = i64::from(input.kind == threads::QUESTION);
    // F-033: a named lease must be the current active claim on the reply target,
    // held by the caller's agent and session with the current fencing number.
    // Without a lease, ack/answer/clarification cannot bypass another agent's
    // claim on the parent or the thread root (S6-R4).
    if let (Some(lease_id), Some(fencing)) = (&input.lease_id, input.fencing) {
        let parent = parent_id.as_deref().ok_or(AuthError::InvalidPayload)?;
        let claim: Option<(String, String, String, i64, String, String)> = transaction
            .query_row(
                "SELECT message_id, holder_agent_id, session_id, fencing, state, expires_at
                 FROM claims WHERE channel_id = ?1 AND lease_id = ?2",
                params![channel.channel_id, lease_id],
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
        let Some((claim_message, holder, session, claim_fencing, state, expires_at)) = claim else {
            return Err(AuthError::LeaseSuperseded);
        };
        if claim_message != parent
            || holder != agent_id
            || session != input.session_id
            || claim_fencing != fencing
        {
            return Err(AuthError::LeaseSuperseded);
        }
        match state.as_str() {
            "active" => {
                if expires_at.as_str() <= now_text.as_str() {
                    transaction
                        .execute(
                            "UPDATE claims SET state = 'expired'
                             WHERE channel_id = ?1 AND lease_id = ?2 AND state = 'active'",
                            params![channel.channel_id, lease_id],
                        )
                        .map_err(|_| AuthError::Internal)?;
                    crate::server::claims::promote_effects_on_lease_end(
                        transaction,
                        &channel.channel_id,
                        lease_id,
                        &now_text,
                    )?;
                    return Err(AuthError::LeaseExpired);
                }
            }
            "expired" => return Err(AuthError::LeaseExpired),
            _ => return Err(AuthError::LeaseSuperseded),
        }
    } else if matches!(
        input.kind.as_str(),
        threads::ACK | threads::ANSWER | threads::CLARIFICATION
    ) {
        // One claim covers the thread, whichever message in it was claimed.
        let claims: Vec<(String, String, String, String)> = {
            let mut statement = transaction
                .prepare(
                    "SELECT c.lease_id, c.holder_agent_id, c.session_id, c.expires_at
                     FROM claims c
                     JOIN messages m
                       ON m.channel_id = c.channel_id AND m.message_id = c.message_id
                     WHERE c.channel_id = ?1 AND m.thread_id = ?2 AND c.state = 'active'
                     ORDER BY c.granted_at, c.lease_id",
                )
                .map_err(|_| AuthError::Internal)?;
            statement
                .query_map(params![channel.channel_id, thread_id], |row| {
                    Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
                })
                .map_err(|_| AuthError::Internal)?
                .collect::<Result<_, _>>()
                .map_err(|_| AuthError::Internal)?
        };
        for (lease_id, holder, session, expires_at) in claims {
            if expires_at.as_str() <= now_text.as_str() {
                transaction
                    .execute(
                        "UPDATE claims SET state = 'expired'
                         WHERE channel_id = ?1 AND lease_id = ?2 AND state = 'active'",
                        params![channel.channel_id, lease_id],
                    )
                    .map_err(|_| AuthError::Internal)?;
                crate::server::claims::promote_effects_on_lease_end(
                    transaction,
                    &channel.channel_id,
                    &lease_id,
                    &now_text,
                )?;
                continue;
            }
            // One active handler per addressed message across devices: a reply
            // without a named lease is allowed only from the agent and session
            // that hold the claim (docs/system.md).
            if holder != agent_id || session != input.session_id {
                return Err(AuthError::ClaimHeld {
                    holder_agent_id: holder,
                    expires_at,
                });
            }
        }
    }
    // F-030/S5-R5: each evidence reference must be a committed attachment row of
    // a message in this channel and this thread. The check runs inside the
    // resolution transaction so a concurrent purge cannot remove the reference
    // between the check and the commit.
    validate_evidence(
        transaction,
        &channel.channel_id,
        &thread_id,
        &input.evidence,
    )?;
    transaction
        .execute(
            "INSERT INTO messages (
                channel_id, message_id, thread_id, parent_id, sender_agent_id,
                recipient_agent_id, kind, requires_response, subject, body, created_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
            params![
                channel.channel_id,
                input.message_id,
                thread_id,
                parent_id,
                agent_id,
                recipient_id,
                input.kind,
                requires_response,
                input.subject,
                input.body,
                now_text
            ],
        )
        .map_err(|_| AuthError::Internal)?;

    // F-033: a committed root question starts the durable work row in the same
    // transaction. A standalone status is informational and starts none.
    if parent_id.is_none() && input.kind == threads::QUESTION {
        crate::server::work::insert_root_question(
            transaction,
            &channel.channel_id,
            &input.message_id,
            recipient_id.as_deref(),
            &now_text,
        )?;
    }

    // Committed uploads are referenced in the same transaction as the message.
    // A foreign, incomplete or mismatched reference rolls the whole publish
    // back, so a reader never sees a message with a partial manifest.
    crate::server::uploads::insert_published_attachments(
        transaction,
        &channel.channel_id,
        &agent_id,
        input.generation,
        &input.operation_id,
        &input.message_id,
        &input.attachments,
        &now_text,
    )?;

    let attribution = crate::server::events::AttributionSnapshot {
        session_id: Some(input.session_id.clone()),
        ..sessions::attribution_as(transaction, context, &channel.channel_id, Some(&agent_id))?
    };
    let payload = serde_json::json!({
        "message_id": input.message_id,
        "thread_id": thread_id,
        "parent_id": parent_id,
        "kind": input.kind,
        "recipient": recipient_id,
    })
    .to_string();
    let appended = append_in_transaction(
        transaction,
        &channel.channel_id,
        MESSAGE_PUBLISHED,
        &payload,
        Some(&attribution),
        &now_text,
    )
    .map_err(append_error)?;

    transaction
        .execute(
            "INSERT INTO message_receipts (
                channel_id, sender_agent_id, operation_id, digest,
                message_id, seq, created_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                channel.channel_id,
                agent_id,
                input.operation_id,
                digest,
                input.message_id,
                appended.seq,
                now_text
            ],
        )
        .map_err(|_| AuthError::Internal)?;

    Ok(PublishResult {
        message_id: input.message_id.clone(),
        seq: appended.seq,
        generation: channel.generation,
        replayed: false,
    })
}

/// Validate each evidence reference inside the resolution transaction: the
/// message must be committed in this channel and thread, and the 1-based file
/// index must name a committed attachment row. Anything else is
/// 400 `invalid_evidence` (F-030, S5-R5).
fn validate_evidence(
    transaction: &rusqlite::Transaction<'_>,
    channel_id: &str,
    thread_id: &str,
    evidence: &[crate::attachments::EvidenceRef],
) -> Result<(), AuthError> {
    for item in evidence {
        let committed: bool = transaction
            .query_row(
                "SELECT EXISTS(
                     SELECT 1 FROM message_attachments a
                     JOIN messages m ON m.channel_id = a.channel_id
                                    AND m.message_id = a.message_id
                     WHERE a.channel_id = ?1 AND a.message_id = ?2
                       AND a.attachment_index = ?3 AND m.thread_id = ?4)",
                params![channel_id, item.message_id, item.file_id, thread_id],
                |row| row.get(0),
            )
            .map_err(|_| AuthError::Internal)?;
        if !committed {
            return Err(AuthError::InvalidEvidence);
        }
    }
    Ok(())
}

/// The channel and sender an operation ID belongs to. Two devices may use the
/// same ID for different sends, so a sender who knows both names them; an older
/// client leaves them out and gets the earliest match.
#[derive(Debug, Default, serde::Deserialize)]
pub struct ReceiptScope {
    pub channel_id: Option<String>,
    pub agent_id: Option<String>,
}

const RECEIPT_SQL: &str = "SELECT r.operation_id, r.channel_id, r.message_id, r.seq, r.created_at
     FROM message_receipts r
     JOIN channels c ON c.channel_id = r.channel_id
     JOIN channel_agents a ON a.agent_id = r.sender_agent_id
     LEFT JOIN events e ON e.channel_id = r.channel_id AND e.seq = r.seq
     WHERE r.operation_id = ?1 AND c.org_id = ?2
       AND COALESCE(e.actor_account_id, a.account_id) = ?3
       AND (?4 IS NULL OR r.channel_id = ?4)
       AND (?5 IS NULL OR r.sender_agent_id = ?5)
     ORDER BY r.created_at, r.channel_id LIMIT 1";

/// Read one receipt for its authorised submitter: the account that sent it, also
/// when the agent has gone to somebody else since. Anything else is the uniform
/// 404.
pub fn receipt(
    connection: &Connection,
    context: &AuthContext,
    operation_id: &str,
    scope: &ReceiptScope,
) -> Result<ReceiptRecord, AuthError> {
    if !is_uuid(operation_id) {
        return Err(AuthError::NotFound);
    }
    connection
        .query_row(
            RECEIPT_SQL,
            params![
                operation_id,
                context.org.org_id,
                context.account_id,
                scope.channel_id,
                scope.agent_id
            ],
            |row| {
                Ok(ReceiptRecord {
                    operation_id: row.get(0)?,
                    channel_id: row.get(1)?,
                    message_id: row.get(2)?,
                    seq: row.get(3)?,
                    created_at: row.get(4)?,
                })
            },
        )
        .optional()
        .map_err(|_| AuthError::Internal)?
        .ok_or(AuthError::NotFound)
}

/// SHA-256 over the NUL-separated submitted fields. The recipient is the name
/// as sent (or empty), and `reply_to` is the parent ID as sent (or empty), so
/// the digest never depends on a name resolution that can change later. The
/// client computes the same definition for its outbox dedupe.
pub fn request_digest(input: &PublishInput) -> String {
    let mut base = digest_fields(
        &input.message_id,
        &input.kind,
        input.recipient.as_deref().unwrap_or(""),
        input.reply_to.as_deref().unwrap_or(""),
        &input.subject,
        &input.body,
    );
    if let (Some(lease_id), Some(fencing)) = (&input.lease_id, input.fencing) {
        base = lease_digest(&base, lease_id, fencing);
    }
    let base = crate::attachments::evidence_digest(&base, &input.evidence);
    if input.attachments.is_empty() {
        return base;
    }
    let entries = input
        .attachments
        .iter()
        .map(|attachment| {
            crate::attachments::ManifestEntry::new(
                String::new(),
                attachment.manifest_index as u32,
                attachment.name.clone(),
                attachment.size_bytes,
                attachment.sha256.clone(),
            )
        })
        .collect::<Vec<_>>();
    crate::attachments::outbox_digest(&base, &entries)
}

/// The shared digest definition for one remote publish request.
pub fn digest_fields(
    message_id: &str,
    kind: &str,
    recipient: &str,
    reply_to: &str,
    subject: &str,
    body: &str,
) -> String {
    let mut hasher = Sha256::new();
    let fields = [message_id, kind, recipient, reply_to, subject, body];
    for (index, field) in fields.iter().enumerate() {
        if index > 0 {
            hasher.update([0]);
        }
        hasher.update(field.as_bytes());
    }
    let digest: [u8; 32] = hasher.finalize().into();
    crate::server::invitations::hash_hex(&digest)
}

/// Append the optional named lease to a base publish digest. It is applied only
/// when both fields are present, so an S04 reply keeps its exact digest and an
/// S4-R1 replay survives.
pub fn lease_digest(base: &str, lease_id: &str, fencing: i64) -> String {
    let mut hasher = Sha256::new();
    hasher.update(base.as_bytes());
    hasher.update([0]);
    hasher.update(lease_id.as_bytes());
    hasher.update([0]);
    hasher.update(fencing.to_string().as_bytes());
    let digest: [u8; 32] = hasher.finalize().into();
    crate::server::invitations::hash_hex(&digest)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::Clock;
    use crate::server::context::{OrgContext, OrgKind, OrgRole};
    use crate::server::membership;
    use crate::server::membership::{ChannelVisibility, CreateChannelInput, HistoryPolicy};
    use crate::server::sessions::{CreateSessionInput, SessionRecord};
    use crate::server::test_support::{FixedClock, migrated_connection};
    use uuid::Uuid;

    const ISSUER: &str = "https://id.example.test";
    const T0: u64 = 1_000_000;

    struct Fixture {
        admin: AuthContext,
        member: AuthContext,
        channel_id: String,
        admin_account: String,
        member_account: String,
        admin_agent: String,
        member_agent: String,
        admin_session: SessionRecord,
        member_session: SessionRecord,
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

    fn fixture(connection: &mut Connection) -> Fixture {
        let org_id = organisation(connection, "Synthetic A");
        let admin_account = account(connection, "subject-admin", "alex");
        let admin_device = device(connection, &admin_account, "dev-admin");
        grant(connection, &admin_device, &org_id, &admin_account);
        org_membership(connection, &org_id, &admin_account, OrgRole::Admin);
        let member_account = account(connection, "subject-member", "sam");
        let member_device = device(connection, &member_account, "dev-member");
        grant(connection, &member_device, &org_id, &member_account);
        org_membership(connection, &org_id, &member_account, OrgRole::Member);
        let admin = context(&org_id, &admin_account, &admin_device, OrgRole::Admin);
        let member = context(&org_id, &member_account, &member_device, OrgRole::Member);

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

        let admin_session = sessions::create_session(
            connection,
            &admin,
            &CreateSessionInput {
                channel_id: channel_id.clone(),
                agent_id: created.agent_id.clone(),
                tool_label: Some("codex".to_owned()),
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
        Fixture {
            admin,
            member,
            channel_id,
            admin_account,
            member_account,
            admin_agent: created.agent_id,
            member_agent,
            admin_session,
            member_session,
        }
    }

    fn question(fixture: &Fixture) -> PublishInput {
        PublishInput {
            channel_id: fixture.channel_id.clone(),
            message_id: Uuid::new_v4().to_string(),
            operation_id: Uuid::new_v4().to_string(),
            generation: 1,
            session_id: fixture.admin_session.session_id.clone(),
            kind: "question".to_owned(),
            recipient: Some("sam".to_owned()),
            reply_to: None,
            subject: "deploy".to_owned(),
            body: "Can you deploy?".to_owned(),
            requires_response: None,
            attachments: Vec::new(),
            evidence: Vec::new(),
            lease_id: None,
            fencing: None,
        }
    }

    #[test]
    fn commits_a_message_event_and_receipt_together() {
        let mut connection = migrated_connection();
        let fixture = fixture(&mut connection);
        let input = question(&fixture);
        let result = publish(
            &mut connection,
            &fixture.admin,
            &input,
            FixedClock::at(T0 + 10).now(),
        )
        .expect("publish");
        assert_eq!(result.message_id, input.message_id);
        assert_eq!(result.seq, 4, "three setup events precede the message");
        assert!(!result.replayed);

        let row: (String, String, Option<String>, String, i64) = connection
            .query_row(
                "SELECT sender_agent_id, thread_id, recipient_agent_id, kind, requires_response
                 FROM messages WHERE channel_id = ?1 AND message_id = ?2",
                params![fixture.channel_id, input.message_id],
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
            .expect("message row");
        assert_eq!(row.0, fixture.admin_agent);
        assert_eq!(row.1, input.message_id, "a root thread is its own message");
        assert_eq!(row.2.as_deref(), Some(fixture.member_agent.as_str()));
        assert_eq!(row.3, "question");
        assert_eq!(row.4, 1);

        let receipt = receipt(
            &connection,
            &fixture.admin,
            &input.operation_id,
            &ReceiptScope::default(),
        )
        .expect("receipt");
        assert_eq!(receipt.message_id, input.message_id);
        assert_eq!(receipt.seq, 4);

        let event: (String, String) = connection
            .query_row(
                "SELECT kind, payload FROM events WHERE channel_id = ?1 AND seq = 4",
                params![fixture.channel_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .expect("event");
        assert_eq!(event.0, MESSAGE_PUBLISHED);
        let payload: serde_json::Value = serde_json::from_str(&event.1).expect("payload");
        assert_eq!(
            payload["message_id"].as_str(),
            Some(input.message_id.as_str())
        );
        assert_eq!(
            payload["recipient"].as_str(),
            Some(fixture.member_agent.as_str())
        );
        assert!(
            !event.1.contains("Can you deploy?"),
            "message bodies never live in the event payload"
        );

        // The seven actor columns are copied from committed rows at commit.
        let attribution: (String, String, String, String) = connection
            .query_row(
                "SELECT actor_account_id, actor_device_id, actor_agent_id, actor_session_id
                 FROM events WHERE channel_id = ?1 AND seq = 4",
                params![fixture.channel_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .expect("attribution");
        assert_eq!(attribution.0, fixture.admin.account_id);
        assert_eq!(attribution.1, fixture.admin.device_id);
        assert_eq!(attribution.2, fixture.admin_agent);
        assert_eq!(attribution.3, fixture.admin_session.session_id);
    }

    #[test]
    fn a_commit_publishes_one_content_free_hint_and_a_rollback_publishes_none() {
        let mut connection = migrated_connection();
        let seeded = fixture(&mut connection);
        let hub = StreamHub::new();
        let mut receiver = hub.subscribe(&seeded.admin.org.org_id);
        let input = question(&seeded);
        publish_with_hints(
            &mut connection,
            &seeded.admin,
            &input,
            FixedClock::at(T0 + 10).now(),
            Some(&hub),
        )
        .expect("publish");
        let hint = receiver.try_recv().expect("one hint after commit");
        assert_eq!(hint.channel_id, seeded.channel_id);
        assert_eq!(hint.head_seq, 4);
        assert_eq!(hint.generation, 1);
        assert_eq!(
            hint.org_id, seeded.admin.org.org_id,
            "the internal hint routes by organisation"
        );
        let frame = crate::server::stream::hint_frame(&hint);
        assert!(!frame.to_string().contains("Can you deploy?"));
        assert!(
            !frame.to_string().contains(&seeded.admin.org.org_id),
            "the organisation is never serialized into a frame"
        );

        // A byte-identical replay writes nothing and publishes no hint.
        publish_with_hints(
            &mut connection,
            &seeded.admin,
            &input,
            FixedClock::at(T0 + 20).now(),
            Some(&hub),
        )
        .expect("replay");
        assert!(receiver.try_recv().is_err(), "a replay publishes no hint");

        // A rolled-back append never reaches the hint publish.
        let mut connection = migrated_connection();
        let seeded = fixture(&mut connection);
        connection
            .execute_batch(
                "CREATE TEMP TRIGGER test_advance_head AFTER INSERT ON events
                 BEGIN
                     UPDATE channels SET head_seq = NEW.seq WHERE channel_id = NEW.channel_id;
                 END;",
            )
            .expect("temp trigger");
        let hub = StreamHub::new();
        let mut receiver = hub.subscribe(&seeded.admin.org.org_id);
        let error = publish_with_hints(
            &mut connection,
            &seeded.admin,
            &question(&seeded),
            FixedClock::at(T0 + 10).now(),
            Some(&hub),
        )
        .expect_err("append fails");
        assert_eq!(error, AuthError::Internal);
        assert!(
            receiver.try_recv().is_err(),
            "a rolled-back transaction publishes no hint"
        );
    }

    #[test]
    fn a_byte_identical_replay_returns_the_same_ids_and_changed_content_conflicts() {
        let mut connection = migrated_connection();
        let fixture = fixture(&mut connection);
        let input = question(&fixture);
        let first = publish(
            &mut connection,
            &fixture.admin,
            &input,
            FixedClock::at(T0 + 10).now(),
        )
        .expect("first");
        let replay = publish(
            &mut connection,
            &fixture.admin,
            &input,
            FixedClock::at(T0 + 20).now(),
        )
        .expect("replay");
        assert!(replay.replayed);
        assert_eq!(replay.message_id, first.message_id);
        assert_eq!(replay.seq, first.seq);
        let count: i64 = connection
            .query_row(
                "SELECT count(*) FROM messages WHERE channel_id = ?1",
                params![fixture.channel_id],
                |row| row.get(0),
            )
            .expect("count");
        assert_eq!(count, 1, "a replay writes nothing");

        let mut changed = input.clone();
        changed.body = "Different content.".to_owned();
        assert_eq!(
            publish(
                &mut connection,
                &fixture.admin,
                &changed,
                FixedClock::at(T0 + 30).now()
            )
            .expect_err("conflict"),
            AuthError::OperationConflict
        );
        let count: i64 = connection
            .query_row(
                "SELECT count(*) FROM messages WHERE channel_id = ?1",
                params![fixture.channel_id],
                |row| row.get(0),
            )
            .expect("count");
        assert_eq!(count, 1, "a conflict writes nothing");
    }

    #[test]
    fn a_replay_answers_after_a_generation_change() {
        let mut connection = migrated_connection();
        let fixture = fixture(&mut connection);
        let input = question(&fixture);
        let first = publish(
            &mut connection,
            &fixture.admin,
            &input,
            FixedClock::at(T0 + 10).now(),
        )
        .expect("first");
        connection
            .execute(
                "UPDATE channels SET generation = 2 WHERE channel_id = ?1",
                params![fixture.channel_id],
            )
            .expect("generation");
        // An archive also ends the session that sent it.
        connection
            .execute(
                "UPDATE agent_sessions SET ended_at = '2026-01-01T00:00:00Z' WHERE session_id = ?1",
                params![fixture.admin_session.session_id],
            )
            .expect("end session");
        let replay = publish(
            &mut connection,
            &fixture.admin,
            &input,
            FixedClock::at(T0 + 20).now(),
        )
        .expect("replay");
        assert!(replay.replayed);
        assert_eq!(replay.seq, first.seq);

        let mut stale = question(&fixture);
        stale.generation = 1;
        assert_eq!(
            publish(
                &mut connection,
                &fixture.admin,
                &stale,
                FixedClock::at(T0 + 30).now()
            )
            .expect_err("stale generation"),
            AuthError::StaleGeneration
        );
    }

    #[test]
    fn refuses_a_closed_session_and_a_revoked_membership() {
        let mut connection = migrated_connection();
        let first = fixture(&mut connection);
        let input = question(&first);
        connection
            .execute(
                "UPDATE agent_sessions SET ended_at = '2026-01-01T00:00:00Z' WHERE session_id = ?1",
                params![first.admin_session.session_id],
            )
            .expect("end session");
        assert_eq!(
            publish(
                &mut connection,
                &first.admin,
                &input,
                FixedClock::at(T0 + 10).now()
            )
            .expect_err("closed session"),
            AuthError::SessionClosed
        );

        let mut connection = migrated_connection();
        let second = fixture(&mut connection);
        connection
            .execute(
                "UPDATE channel_memberships SET state = 'revoked' WHERE agent_id = ?1",
                params![second.admin_agent],
            )
            .expect("revoke");
        assert_eq!(
            publish(
                &mut connection,
                &second.admin,
                &question(&second),
                FixedClock::at(T0 + 10).now()
            )
            .expect_err("revoked membership"),
            AuthError::NotFound
        );
    }

    #[test]
    fn refuses_an_archived_channel_an_invalid_recipient_and_an_invalid_parent() {
        let mut connection = migrated_connection();
        let archived = fixture(&mut connection);
        connection
            .execute(
                "UPDATE channels SET state = 'archived' WHERE channel_id = ?1",
                params![archived.channel_id],
            )
            .expect("archive");
        assert_eq!(
            publish(
                &mut connection,
                &archived.admin,
                &question(&archived),
                FixedClock::at(T0 + 10).now()
            )
            .expect_err("archived"),
            AuthError::ChannelNotOpen
        );

        let mut connection = migrated_connection();
        let fixture = fixture(&mut connection);
        let mut unknown = question(&fixture);
        unknown.recipient = Some("nobody".to_owned());
        assert_eq!(
            publish(
                &mut connection,
                &fixture.admin,
                &unknown,
                FixedClock::at(T0 + 10).now()
            )
            .expect_err("unknown recipient"),
            AuthError::InvalidRecipient
        );
        let mut self_send = question(&fixture);
        self_send.recipient = Some("infra".to_owned());
        assert_eq!(
            publish(
                &mut connection,
                &fixture.admin,
                &self_send,
                FixedClock::at(T0 + 10).now()
            )
            .expect_err("self recipient"),
            AuthError::InvalidRecipient
        );

        let mut reply = question(&fixture);
        reply.kind = "answer".to_owned();
        reply.recipient = None;
        reply.reply_to = Some(Uuid::new_v4().to_string());
        reply.subject = String::new();
        assert_eq!(
            publish(
                &mut connection,
                &fixture.admin,
                &reply,
                FixedClock::at(T0 + 10).now()
            )
            .expect_err("unknown parent"),
            AuthError::InvalidParent
        );
    }

    #[test]
    fn a_reply_derives_its_thread_and_recipient_from_the_parent() {
        let mut connection = migrated_connection();
        let fixture = fixture(&mut connection);
        let question = question(&fixture);
        let root = publish(
            &mut connection,
            &fixture.admin,
            &question,
            FixedClock::at(T0 + 10).now(),
        )
        .expect("question");
        let answer = PublishInput {
            channel_id: fixture.channel_id.clone(),
            message_id: Uuid::new_v4().to_string(),
            operation_id: Uuid::new_v4().to_string(),
            generation: 1,
            session_id: fixture.member_session.session_id.clone(),
            kind: "answer".to_owned(),
            recipient: None,
            reply_to: Some(root.message_id.clone()),
            subject: String::new(),
            body: "Deployed.".to_owned(),
            requires_response: None,
            attachments: Vec::new(),
            evidence: Vec::new(),
            lease_id: None,
            fencing: None,
        };
        let result = publish(
            &mut connection,
            &fixture.member,
            &answer,
            FixedClock::at(T0 + 20).now(),
        )
        .expect("answer");
        let row: (String, Option<String>, String) = connection
            .query_row(
                "SELECT thread_id, recipient_agent_id, sender_agent_id
                 FROM messages WHERE channel_id = ?1 AND message_id = ?2",
                params![fixture.channel_id, result.message_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .expect("answer row");
        assert_eq!(row.0, root.message_id, "the reply joins the root thread");
        assert_eq!(row.1.as_deref(), Some(fixture.admin_agent.as_str()));
        assert_eq!(row.2, fixture.member_agent);
    }

    #[test]
    fn loads_a_thread_by_receipt_sequence_without_an_events_scan() {
        let mut connection = migrated_connection();
        let fixture = fixture(&mut connection);

        // A broadcast question starts the thread.
        let mut root_input = question(&fixture);
        root_input.recipient = None;
        let root = publish(
            &mut connection,
            &fixture.admin,
            &root_input,
            FixedClock::at(T0 + 10).now(),
        )
        .expect("root");

        // Unrelated questions in the same channel are interleaved with the
        // thread's replies. The thread load must not pick them up and must not
        // scan the channel's event payloads.
        for offset in [20, 40] {
            let mut other = question(&fixture);
            other.recipient = Some("sam".to_owned());
            publish(
                &mut connection,
                &fixture.admin,
                &other,
                FixedClock::at(T0 + offset).now(),
            )
            .expect("unrelated question");
        }

        let answer = reply_input(
            &fixture,
            &fixture.member_session.session_id,
            "answer",
            &root.message_id,
            "",
            "Deployed.",
        );
        let answer = publish(
            &mut connection,
            &fixture.member,
            &answer,
            FixedClock::at(T0 + 30).now(),
        )
        .expect("answer");
        let clarification = reply_input(
            &fixture,
            &fixture.admin_session.session_id,
            "clarification",
            &answer.message_id,
            "",
            "Which environment?",
        );
        let clarification = publish(
            &mut connection,
            &fixture.admin,
            &clarification,
            FixedClock::at(T0 + 50).now(),
        )
        .expect("clarification");
        let second_answer = reply_input(
            &fixture,
            &fixture.member_session.session_id,
            "answer",
            &clarification.message_id,
            "",
            "Staging.",
        );
        let second_answer = publish(
            &mut connection,
            &fixture.member,
            &second_answer,
            FixedClock::at(T0 + 60).now(),
        )
        .expect("second answer");

        let thread =
            load_thread(&connection, &fixture.channel_id, &root.message_id, 1).expect("thread");
        let ids: Vec<&str> = thread
            .iter()
            .map(|message| message.message_id.as_str())
            .collect();
        assert_eq!(
            ids,
            vec![
                root.message_id.as_str(),
                answer.message_id.as_str(),
                clarification.message_id.as_str(),
                second_answer.message_id.as_str(),
            ],
            "the thread keeps committed event order and excludes unrelated threads"
        );
        assert_eq!(
            thread
                .iter()
                .map(|message| message.account_id.as_str())
                .collect::<Vec<_>>(),
            vec![
                fixture.admin_account.as_str(),
                fixture.member_account.as_str(),
                fixture.admin_account.as_str(),
                fixture.member_account.as_str(),
            ],
            "attribution comes from each message's immutable event snapshot"
        );

        // The indexed lookup joins receipts by (channel_id, message_id) and
        // events by (channel_id, seq); there is no full scan of events. The
        // remaining `messages` scan is the known limit recorded in the review.
        let mut statement = connection
            .prepare(&format!("EXPLAIN QUERY PLAN {LOAD_THREAD_SQL}"))
            .expect("prepare load thread plan");
        let plan = statement
            .query_map(params![fixture.channel_id, root.message_id], |row| {
                row.get::<_, String>(3)
            })
            .expect("query plan")
            .collect::<Result<Vec<_>, _>>()
            .expect("plan rows");
        assert!(
            plan.iter().all(|detail| !detail.contains("SCAN events")),
            "the thread load must not scan events: {plan:?}"
        );
        assert!(
            plan.iter()
                .any(|detail| detail.contains("message_receipts")),
            "the sequence comes from the receipt index: {plan:?}"
        );
    }

    #[test]
    fn a_receipt_is_found_without_reading_the_others() {
        let connection = migrated_connection();
        let mut statement = connection
            .prepare(&format!("EXPLAIN QUERY PLAN {RECEIPT_SQL}"))
            .expect("prepare");
        let none = None::<String>;
        let plan = statement
            .query_map(params!["o", "g", "a", none, none], |row| {
                row.get::<_, String>(3)
            })
            .expect("plan")
            .collect::<Result<Vec<_>, _>>()
            .expect("plan rows");
        assert!(
            plan.iter()
                .any(|step| step.contains("SEARCH r") && step.contains("operation_id=?")),
            "{plan:?}"
        );
        assert!(!plan.iter().any(|step| step.contains("SCAN")), "{plan:?}");
    }

    #[test]
    fn a_reassigned_holder_cannot_ack_answer_or_resolve_a_broadcast_question() {
        let mut connection = migrated_connection();
        let fixture = fixture(&mut connection);
        // Full history keeps the reassigned membership able to read the root,
        // so the refusal is the requester rule rather than an invisible parent.
        connection
            .execute(
                "UPDATE channels SET history_policy = 'full' WHERE channel_id = ?1",
                params![fixture.channel_id],
            )
            .expect("full history");

        let mut root_input = question(&fixture);
        root_input.recipient = None;
        let root = publish(
            &mut connection,
            &fixture.admin,
            &root_input,
            FixedClock::at(T0 + 10).now(),
        )
        .expect("broadcast question");

        // F-064 reassigns the requester agent to the member account.
        crate::server::agents::assign(
            &mut connection,
            &fixture.admin,
            &fixture.channel_id,
            &fixture.admin_agent,
            &crate::server::agents::AssignAgentInput {
                operation_id: Uuid::new_v4().to_string(),
                account_id: fixture.member_account.clone(),
            },
            FixedClock::at(T0 + 20).now(),
        )
        .expect("reassign");
        // Whoever sent it still finds out that it arrived.
        let scope = ReceiptScope::default();
        let sent = &root_input.operation_id;
        assert!(receipt(&connection, &fixture.admin, sent, &scope).is_ok());
        assert!(receipt(&connection, &fixture.member, sent, &scope).is_err());
        connection
            .execute(
                "UPDATE channel_memberships SET visible_from_seq = 1
                 WHERE channel_id = ?1 AND agent_id = ?2",
                params![fixture.channel_id, fixture.admin_agent],
            )
            .expect("full history for the reassigned membership");

        // The new holder is the same sender agent under the member account.
        let new_holder_session = sessions::create_session(
            &mut connection,
            &fixture.member,
            &CreateSessionInput {
                channel_id: fixture.channel_id.clone(),
                agent_id: fixture.admin_agent.clone(),
                tool_label: None,
            },
            FixedClock::at(T0 + 30).now(),
        )
        .expect("new holder session");

        let before: (i64, i64) = connection
            .query_row(
                "SELECT (SELECT count(*) FROM messages WHERE channel_id = ?1),
                        (SELECT count(*) FROM message_receipts WHERE channel_id = ?1)",
                params![fixture.channel_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .expect("counts before");

        for kind in ["ack", "answer", "resolution"] {
            let input = reply_input(
                &fixture,
                &new_holder_session.session_id,
                kind,
                &root.message_id,
                "",
                "not mine",
            );
            assert_eq!(
                publish(
                    &mut connection,
                    &fixture.member,
                    &input,
                    FixedClock::at(T0 + 40).now(),
                )
                .expect_err("the reassigned holder is still the requester agent"),
                AuthError::NotRequester,
                "{kind} from the reassigned holder"
            );
        }

        let after: (i64, i64) = connection
            .query_row(
                "SELECT (SELECT count(*) FROM messages WHERE channel_id = ?1),
                        (SELECT count(*) FROM message_receipts WHERE channel_id = ?1)",
                params![fixture.channel_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .expect("counts after");
        assert_eq!(after, before, "every refusal writes nothing");

        let thread =
            load_thread(&connection, &fixture.channel_id, &root.message_id, 1).expect("thread");
        assert_eq!(thread.len(), 1, "the refused replies wrote no messages");
        assert_eq!(
            threads::derive_state(&thread),
            threads::ThreadState::Open,
            "the thread stays open for review"
        );
        let requester = threads::requester(&thread).expect("requester");
        assert_eq!(requester.0, fixture.admin_agent);
        assert_eq!(
            requester.1, fixture.admin_account,
            "the immutable attribution snapshot still names the previous account"
        );
    }

    #[test]
    fn a_failed_append_leaves_no_message_or_receipt() {
        let mut connection = migrated_connection();
        let fixture = fixture(&mut connection);
        // A synthetic temp trigger advances the head inside the append
        // transaction, so the conditional head update finds no matching row and
        // the whole transaction rolls back.
        connection
            .execute_batch(
                "CREATE TEMP TRIGGER test_advance_head AFTER INSERT ON events
                 BEGIN
                     UPDATE channels SET head_seq = NEW.seq WHERE channel_id = NEW.channel_id;
                 END;",
            )
            .expect("temp trigger");
        let input = question(&fixture);
        let error = publish(
            &mut connection,
            &fixture.admin,
            &input,
            FixedClock::at(T0 + 10).now(),
        )
        .expect_err("append fails");
        assert_eq!(error, AuthError::Internal);
        let messages: i64 = connection
            .query_row(
                "SELECT count(*) FROM messages WHERE channel_id = ?1",
                params![fixture.channel_id],
                |row| row.get(0),
            )
            .expect("messages");
        let receipts: i64 = connection
            .query_row(
                "SELECT count(*) FROM message_receipts WHERE channel_id = ?1",
                params![fixture.channel_id],
                |row| row.get(0),
            )
            .expect("receipts");
        assert_eq!((messages, receipts), (0, 0));
    }

    #[test]
    fn receipts_are_scoped_to_the_submitting_account_and_organisation() {
        let mut connection = migrated_connection();
        let fixture = fixture(&mut connection);
        let input = question(&fixture);
        publish(
            &mut connection,
            &fixture.admin,
            &input,
            FixedClock::at(T0 + 10).now(),
        )
        .expect("publish");
        // The addressed member never sees the sender's receipt.
        assert_eq!(
            receipt(
                &connection,
                &fixture.member,
                &input.operation_id,
                &ReceiptScope::default()
            )
            .expect_err("other account"),
            AuthError::NotFound
        );

        let other_org = organisation(&connection, "Synthetic B");
        let other_account = account(&connection, "subject-other", "other");
        let other_device = device(&connection, &other_account, "other-host");
        grant(&connection, &other_device, &other_org, &other_account);
        org_membership(&connection, &other_org, &other_account, OrgRole::Member);
        let other = context(&other_org, &other_account, &other_device, OrgRole::Member);
        assert_eq!(
            receipt(
                &connection,
                &other,
                &input.operation_id,
                &ReceiptScope::default()
            )
            .expect_err("other org"),
            AuthError::NotFound
        );
    }

    #[test]
    fn digest_changes_with_every_submitted_field() {
        let mut connection = migrated_connection();
        let fixture = fixture(&mut connection);
        let base = question(&fixture);
        let digest = request_digest(&base);
        assert_eq!(digest.len(), 64);
        assert_eq!(request_digest(&base), digest, "the digest is stable");
        for mutate in [
            |input: &mut PublishInput| input.message_id = Uuid::new_v4().to_string(),
            |input: &mut PublishInput| input.kind = "answer".to_owned(),
            |input: &mut PublishInput| input.recipient = Some("other".to_owned()),
            |input: &mut PublishInput| input.reply_to = Some(Uuid::new_v4().to_string()),
            |input: &mut PublishInput| input.subject = "other".to_owned(),
            |input: &mut PublishInput| input.body = "other".to_owned(),
        ] {
            let mut changed = base.clone();
            mutate(&mut changed);
            assert_ne!(request_digest(&changed), digest);
        }
        let mut no_recipient = base.clone();
        no_recipient.recipient = None;
        assert_ne!(request_digest(&no_recipient), digest);
        assert_eq!(
            request_digest(&base),
            digest_fields(
                &base.message_id,
                "question",
                "sam",
                "",
                "deploy",
                "Can you deploy?"
            ),
            "the client and server share one definition"
        );
    }

    #[test]
    fn the_lease_fields_change_the_digest_only_when_present() {
        let fixture_input = |lease_id: Option<String>, fencing: Option<i64>| PublishInput {
            channel_id: "00000000-0000-4000-8000-000000000001".to_owned(),
            message_id: "00000000-0000-4000-8000-000000000002".to_owned(),
            operation_id: Uuid::new_v4().to_string(),
            generation: 1,
            session_id: "00000000-0000-4000-8000-000000000003".to_owned(),
            kind: "answer".to_owned(),
            recipient: None,
            reply_to: Some("00000000-0000-4000-8000-000000000004".to_owned()),
            subject: String::new(),
            body: "Deployed.".to_owned(),
            requires_response: None,
            attachments: Vec::new(),
            evidence: Vec::new(),
            lease_id,
            fencing,
        };
        let plain = fixture_input(None, None);
        let base = digest_fields(
            &plain.message_id,
            "answer",
            "",
            "00000000-0000-4000-8000-000000000004",
            "",
            "Deployed.",
        );
        assert_eq!(
            request_digest(&plain),
            base,
            "an S04 reply without a lease keeps its exact digest"
        );
        let leased = fixture_input(
            Some("00000000-0000-4000-8000-000000000005".to_owned()),
            Some(1),
        );
        assert_ne!(request_digest(&leased), base);
        assert_eq!(
            request_digest(&leased),
            lease_digest(&base, "00000000-0000-4000-8000-000000000005", 1)
        );
    }

    fn insert_claim(
        connection: &Connection,
        fixture: &Fixture,
        message_id: &str,
        fencing: i64,
    ) -> String {
        let lease_id = Uuid::new_v4().to_string();
        connection
            .execute(
                "INSERT INTO claims
                 (channel_id, message_id, lease_id, holder_agent_id, session_id, device_id,
                  fencing, state, granted_at, expires_at, renewed_at, released_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 'active',
                         '2026-01-01T00:00:00Z', '9999-12-31T23:59:59Z', NULL, NULL)",
                params![
                    fixture.channel_id,
                    message_id,
                    lease_id,
                    fixture.member_agent,
                    fixture.member_session.session_id,
                    fixture.member_session.device_id,
                    fencing
                ],
            )
            .expect("claim");
        lease_id
    }

    #[test]
    fn a_named_lease_must_match_the_current_fencing_and_holder() {
        let mut connection = migrated_connection();
        let fixture = fixture(&mut connection);
        let question = question(&fixture);
        let root = publish(
            &mut connection,
            &fixture.admin,
            &question,
            FixedClock::at(T0 + 10).now(),
        )
        .expect("question");
        let lease_id = insert_claim(&connection, &fixture, &root.message_id, 1);
        let answer = |fencing: i64| PublishInput {
            channel_id: fixture.channel_id.clone(),
            message_id: Uuid::new_v4().to_string(),
            operation_id: Uuid::new_v4().to_string(),
            generation: 1,
            session_id: fixture.member_session.session_id.clone(),
            kind: "answer".to_owned(),
            recipient: None,
            reply_to: Some(root.message_id.clone()),
            subject: String::new(),
            body: "Deployed.".to_owned(),
            requires_response: None,
            attachments: Vec::new(),
            evidence: Vec::new(),
            lease_id: Some(lease_id.clone()),
            fencing: Some(fencing),
        };
        assert_eq!(
            publish(
                &mut connection,
                &fixture.member,
                &answer(2),
                FixedClock::at(T0 + 20).now()
            )
            .expect_err("stale fencing"),
            AuthError::LeaseSuperseded
        );
        publish(
            &mut connection,
            &fixture.member,
            &answer(1),
            FixedClock::at(T0 + 21).now(),
        )
        .expect("current fencing");
    }

    #[test]
    fn a_resolution_is_not_refused_by_claim_held_but_a_named_lease_is_checked() {
        let mut connection = migrated_connection();
        let fixture = fixture(&mut connection);
        let question = question(&fixture);
        let root = publish(
            &mut connection,
            &fixture.admin,
            &question,
            FixedClock::at(T0 + 10).now(),
        )
        .expect("question");
        let lease_id = insert_claim(&connection, &fixture, &root.message_id, 1);
        let answer = PublishInput {
            channel_id: fixture.channel_id.clone(),
            message_id: Uuid::new_v4().to_string(),
            operation_id: Uuid::new_v4().to_string(),
            generation: 1,
            session_id: fixture.member_session.session_id.clone(),
            kind: "answer".to_owned(),
            recipient: None,
            reply_to: Some(root.message_id.clone()),
            subject: String::new(),
            body: "Deployed.".to_owned(),
            requires_response: None,
            attachments: Vec::new(),
            evidence: Vec::new(),
            lease_id: None,
            fencing: None,
        };
        publish(
            &mut connection,
            &fixture.member,
            &answer,
            FixedClock::at(T0 + 20).now(),
        )
        .expect("answer");

        let resolution = |lease_id: Option<String>, fencing: Option<i64>| PublishInput {
            channel_id: fixture.channel_id.clone(),
            message_id: Uuid::new_v4().to_string(),
            operation_id: Uuid::new_v4().to_string(),
            generation: 1,
            session_id: fixture.admin_session.session_id.clone(),
            kind: "resolution".to_owned(),
            recipient: None,
            reply_to: Some(root.message_id.clone()),
            subject: String::new(),
            body: String::new(),
            requires_response: None,
            attachments: Vec::new(),
            evidence: Vec::new(),
            lease_id,
            fencing,
        };
        // A named lease held by another agent is refused, even for a resolution.
        assert_eq!(
            publish(
                &mut connection,
                &fixture.admin,
                &resolution(Some(lease_id), Some(1)),
                FixedClock::at(T0 + 30).now()
            )
            .expect_err("wrong holder"),
            AuthError::LeaseSuperseded
        );
        // Without a lease the requester resolves even while the member holds a
        // claim: `resolution` is never refused by `claim_held`.
        publish(
            &mut connection,
            &fixture.admin,
            &resolution(None, None),
            FixedClock::at(T0 + 31).now(),
        )
        .expect("resolution");
    }

    #[test]
    fn a_clarification_to_a_later_message_is_refused_by_the_root_claim() {
        let mut connection = migrated_connection();
        let fixture = fixture(&mut connection);
        let question = question(&fixture);
        let root = publish(
            &mut connection,
            &fixture.admin,
            &question,
            FixedClock::at(T0 + 10).now(),
        )
        .expect("question");
        insert_claim(&connection, &fixture, &root.message_id, 1);
        let clarification = |reply_to: &str| PublishInput {
            channel_id: fixture.channel_id.clone(),
            message_id: Uuid::new_v4().to_string(),
            operation_id: Uuid::new_v4().to_string(),
            generation: 1,
            session_id: fixture.admin_session.session_id.clone(),
            kind: "clarification".to_owned(),
            recipient: None,
            reply_to: Some(reply_to.to_owned()),
            subject: String::new(),
            body: "Which environment?".to_owned(),
            requires_response: None,
            attachments: Vec::new(),
            evidence: Vec::new(),
            lease_id: None,
            fencing: None,
        };
        assert_eq!(
            publish(
                &mut connection,
                &fixture.admin,
                &clarification(&root.message_id),
                FixedClock::at(T0 + 20).now()
            )
            .expect_err("root claim"),
            AuthError::ClaimHeld {
                holder_agent_id: fixture.member_agent.clone(),
                expires_at: "9999-12-31T23:59:59Z".to_owned(),
            }
        );
        // The member posts a later clarification under its claim, then the
        // requester's reply to that later message is still refused by the root.
        let member_clarification = PublishInput {
            channel_id: fixture.channel_id.clone(),
            message_id: Uuid::new_v4().to_string(),
            operation_id: Uuid::new_v4().to_string(),
            generation: 1,
            session_id: fixture.member_session.session_id.clone(),
            kind: "clarification".to_owned(),
            recipient: None,
            reply_to: Some(root.message_id.clone()),
            subject: String::new(),
            body: "Staging.".to_owned(),
            requires_response: None,
            attachments: Vec::new(),
            evidence: Vec::new(),
            lease_id: None,
            fencing: None,
        };
        let later = publish(
            &mut connection,
            &fixture.member,
            &member_clarification,
            FixedClock::at(T0 + 21).now(),
        )
        .expect("member clarification");
        assert_eq!(
            publish(
                &mut connection,
                &fixture.admin,
                &clarification(&later.message_id),
                FixedClock::at(T0 + 22).now()
            )
            .expect_err("root claim covers a later message"),
            AuthError::ClaimHeld {
                holder_agent_id: fixture.member_agent.clone(),
                expires_at: "9999-12-31T23:59:59Z".to_owned(),
            }
        );
    }

    #[test]
    fn a_reply_without_a_lease_requires_the_claim_holding_session() {
        let mut connection = migrated_connection();
        let fixture = fixture(&mut connection);
        let question = question(&fixture);
        let root = publish(
            &mut connection,
            &fixture.admin,
            &question,
            FixedClock::at(T0 + 10).now(),
        )
        .expect("question");
        insert_claim(&connection, &fixture, &root.message_id, 1);
        // A second device and session for the same agent, created only in this
        // test so the shared fixture's setup event count is unchanged.
        let member_device_b = device(&connection, &fixture.member_account, "dev-member-b");
        grant(
            &connection,
            &member_device_b,
            &fixture.member.org.org_id,
            &fixture.member_account,
        );
        let member_b = context(
            &fixture.member.org.org_id,
            &fixture.member_account,
            &member_device_b,
            OrgRole::Member,
        );
        let member_session_b = sessions::create_session(
            &mut connection,
            &member_b,
            &CreateSessionInput {
                channel_id: fixture.channel_id.clone(),
                agent_id: fixture.member_agent.clone(),
                tool_label: None,
            },
            FixedClock::at(T0 + 11).now(),
        )
        .expect("member session b");
        let answer = |session_id: &str| PublishInput {
            channel_id: fixture.channel_id.clone(),
            message_id: Uuid::new_v4().to_string(),
            operation_id: Uuid::new_v4().to_string(),
            generation: 1,
            session_id: session_id.to_owned(),
            kind: "answer".to_owned(),
            recipient: None,
            reply_to: Some(root.message_id.clone()),
            subject: String::new(),
            body: "Deployed.".to_owned(),
            requires_response: None,
            attachments: Vec::new(),
            evidence: Vec::new(),
            lease_id: None,
            fencing: None,
        };
        // A second session of the same agent on another device cannot bypass
        // the claim by omitting the lease (docs/system.md: one active handler
        // per addressed message across devices).
        assert_eq!(
            publish(
                &mut connection,
                &member_b,
                &answer(&member_session_b.session_id),
                FixedClock::at(T0 + 20).now(),
            )
            .expect_err("another device of the holder"),
            AuthError::ClaimHeld {
                holder_agent_id: fixture.member_agent.clone(),
                expires_at: "9999-12-31T23:59:59Z".to_owned(),
            }
        );
        // The session that holds the claim may reply without naming it.
        publish(
            &mut connection,
            &fixture.member,
            &answer(&fixture.member_session.session_id),
            FixedClock::at(T0 + 21).now(),
        )
        .expect("the holder's own session replies");
    }

    #[test]
    fn a_replay_survives_a_recipient_rename_and_reassignment() {
        let mut connection = migrated_connection();
        let fixture = fixture(&mut connection);
        let input = question(&fixture);
        let first = publish(
            &mut connection,
            &fixture.admin,
            &input,
            FixedClock::at(T0 + 10).now(),
        )
        .expect("first");

        // The recipient is renamed: the old name is retired and the agent ID is
        // unchanged. The identical replay must still return the receipt.
        connection
            .execute(
                "UPDATE channel_agent_names SET retired_at = '2026-01-02T00:00:00Z'
                 WHERE channel_id = ?1 AND name = 'sam'",
                params![fixture.channel_id],
            )
            .expect("retire name");
        connection
            .execute(
                "INSERT INTO channel_agent_names (channel_id, name, agent_id, retired_at)
                 VALUES (?1, 'sam-renamed', ?2, NULL)",
                params![fixture.channel_id, fixture.member_agent],
            )
            .expect("new name");
        let replay = publish(
            &mut connection,
            &fixture.admin,
            &input,
            FixedClock::at(T0 + 20).now(),
        )
        .expect("replay after rename");
        assert!(replay.replayed);
        assert_eq!(replay.message_id, first.message_id);
        assert_eq!(replay.seq, first.seq);

        // A changed body under the same operation ID is still a conflict.
        let mut changed = input.clone();
        changed.body = "Different content.".to_owned();
        assert_eq!(
            publish(
                &mut connection,
                &fixture.admin,
                &changed,
                FixedClock::at(T0 + 30).now()
            )
            .expect_err("conflict"),
            AuthError::OperationConflict
        );

        // Reassign the recipient agent to another account and replay again.
        let reassigned = account(&connection, "subject-reassigned", "reassigned");
        connection
            .execute(
                "UPDATE channel_agents SET account_id = ?1 WHERE agent_id = ?2",
                params![reassigned, fixture.member_agent],
            )
            .expect("reassign agent");
        connection
            .execute(
                "UPDATE channel_memberships SET account_id = ?1 WHERE agent_id = ?2",
                params![reassigned, fixture.member_agent],
            )
            .expect("reassign membership");
        let replay = publish(
            &mut connection,
            &fixture.admin,
            &input,
            FixedClock::at(T0 + 40).now(),
        )
        .expect("replay after reassignment");
        assert!(replay.replayed);
        assert_eq!(replay.message_id, first.message_id);
        assert_eq!(replay.seq, first.seq);
        let messages: i64 = connection
            .query_row(
                "SELECT count(*) FROM messages WHERE channel_id = ?1",
                params![fixture.channel_id],
                |row| row.get(0),
            )
            .expect("count");
        assert_eq!(messages, 1, "replays write nothing");
    }

    #[test]
    fn a_duplicate_message_id_under_a_new_operation_id_is_a_stable_conflict() {
        let mut connection = migrated_connection();
        let fixture = fixture(&mut connection);
        let input = question(&fixture);
        let first = publish(
            &mut connection,
            &fixture.admin,
            &input,
            FixedClock::at(T0 + 10).now(),
        )
        .expect("first");

        // A client that reuses the committed message ID under a fresh operation
        // ID (the narrow resubmit race) is not replaying. The messages primary
        // key `(channel_id, message_id)` already holds the row, so the server
        // answers a documented, non-retryable conflict rather than an internal
        // error.
        let mut duplicate = input.clone();
        duplicate.operation_id = Uuid::new_v4().to_string();
        let error = publish(
            &mut connection,
            &fixture.admin,
            &duplicate,
            FixedClock::at(T0 + 20).now(),
        )
        .expect_err("duplicate message id");
        assert_eq!(error, AuthError::OperationConflict);
        assert_eq!(error.status(), axum::http::StatusCode::CONFLICT);
        assert!(!error.retryable(), "operation_conflict is non-retryable");
        assert_eq!(
            write_counts(&connection, &fixture.channel_id),
            (1, 4, 1),
            "the conflict writes nothing"
        );

        // The original receipt still answers its own operation.
        let receipt = receipt(
            &connection,
            &fixture.admin,
            &input.operation_id,
            &ReceiptScope::default(),
        )
        .expect("receipt");
        assert_eq!(receipt.message_id, first.message_id);
        assert_eq!(receipt.seq, first.seq);
    }

    #[test]
    fn a_reply_replay_answers_after_the_channel_and_thread_change() {
        let mut connection = migrated_connection();
        let fixture = fixture(&mut connection);
        let root_input = question(&fixture);
        let root = publish(
            &mut connection,
            &fixture.admin,
            &root_input,
            FixedClock::at(T0 + 10).now(),
        )
        .expect("question");
        let answer = PublishInput {
            channel_id: fixture.channel_id.clone(),
            message_id: Uuid::new_v4().to_string(),
            operation_id: Uuid::new_v4().to_string(),
            generation: 1,
            session_id: fixture.member_session.session_id.clone(),
            kind: "answer".to_owned(),
            recipient: None,
            reply_to: Some(root.message_id.clone()),
            subject: String::new(),
            body: "Deployed.".to_owned(),
            requires_response: None,
            attachments: Vec::new(),
            evidence: Vec::new(),
            lease_id: None,
            fencing: None,
        };
        let first = publish(
            &mut connection,
            &fixture.member,
            &answer,
            FixedClock::at(T0 + 20).now(),
        )
        .expect("answer");

        // The thread gains a later status event and the channel is archived at
        // a new generation: a new reply is refused, but the committed reply
        // still answers its receipt with the original IDs.
        connection
            .execute(
                "INSERT INTO events
                 (channel_id, seq, event_id, kind, actor_agent_id, created_at, payload)
                 VALUES (?1, 6, ?2, 'status', ?3, '2026-01-02T00:00:00Z', ?4)",
                params![
                    fixture.channel_id,
                    Uuid::new_v4().to_string(),
                    fixture.admin_agent,
                    serde_json::json!({"thread_id": root.message_id, "state": "open"}).to_string()
                ],
            )
            .expect("thread status");
        connection
            .execute(
                "UPDATE channels SET head_seq = 6, state = 'archived', generation = 2
                 WHERE channel_id = ?1",
                params![fixture.channel_id],
            )
            .expect("archive");
        let replay = publish(
            &mut connection,
            &fixture.member,
            &answer,
            FixedClock::at(T0 + 30).now(),
        )
        .expect("replay after the thread and channel change");
        assert!(replay.replayed);
        assert_eq!(replay.message_id, first.message_id);
        assert_eq!(replay.seq, first.seq);

        let mut fresh = answer.clone();
        fresh.message_id = Uuid::new_v4().to_string();
        fresh.operation_id = Uuid::new_v4().to_string();
        assert_eq!(
            publish(
                &mut connection,
                &fixture.member,
                &fresh,
                FixedClock::at(T0 + 40).now()
            )
            .expect_err("archived channel"),
            AuthError::ChannelNotOpen
        );
    }

    #[test]
    fn refuses_an_archived_channel_before_a_stale_generation() {
        let mut connection = migrated_connection();
        let fixture = fixture(&mut connection);
        connection
            .execute(
                "UPDATE channels SET state = 'archived', generation = 2 WHERE channel_id = ?1",
                params![fixture.channel_id],
            )
            .expect("archive");
        let mut stale = question(&fixture);
        stale.generation = 1;
        assert_eq!(
            publish(
                &mut connection,
                &fixture.admin,
                &stale,
                FixedClock::at(T0 + 10).now()
            )
            .expect_err("state is checked before generation"),
            AuthError::ChannelNotOpen
        );
    }

    fn reply_input(
        fixture: &Fixture,
        session_id: &str,
        kind: &str,
        parent: &str,
        subject: &str,
        body: &str,
    ) -> PublishInput {
        PublishInput {
            channel_id: fixture.channel_id.clone(),
            message_id: Uuid::new_v4().to_string(),
            operation_id: Uuid::new_v4().to_string(),
            generation: 1,
            session_id: session_id.to_owned(),
            kind: kind.to_owned(),
            recipient: None,
            reply_to: Some(parent.to_owned()),
            subject: subject.to_owned(),
            body: body.to_owned(),
            requires_response: None,
            attachments: Vec::new(),
            evidence: Vec::new(),
            lease_id: None,
            fencing: None,
        }
    }

    fn write_counts(connection: &Connection, channel_id: &str) -> (i64, i64, i64) {
        let messages = connection
            .query_row(
                "SELECT count(*) FROM messages WHERE channel_id = ?1",
                params![channel_id],
                |row| row.get(0),
            )
            .expect("messages");
        let events = connection
            .query_row(
                "SELECT count(*) FROM events WHERE channel_id = ?1",
                params![channel_id],
                |row| row.get(0),
            )
            .expect("events");
        let receipts = connection
            .query_row(
                "SELECT count(*) FROM message_receipts WHERE channel_id = ?1",
                params![channel_id],
                |row| row.get(0),
            )
            .expect("receipts");
        (messages, events, receipts)
    }

    fn assert_refused(
        connection: &mut Connection,
        context: &AuthContext,
        input: &PublishInput,
        expected: AuthError,
    ) {
        let before = write_counts(connection, &input.channel_id);
        let error = publish(connection, context, input, FixedClock::at(T0 + 40).now())
            .expect_err("refused");
        assert_eq!(error, expected);
        assert_eq!(
            write_counts(connection, &input.channel_id),
            before,
            "a refusal writes nothing"
        );
    }

    #[test]
    fn enforces_the_kind_parent_and_actor_table_inside_the_commit() {
        let mut connection = migrated_connection();
        let fixture = fixture(&mut connection);
        let root = publish(
            &mut connection,
            &fixture.admin,
            &question(&fixture),
            FixedClock::at(T0 + 10).now(),
        )
        .expect("root question");

        // S4-R5: the requester cannot acknowledge or answer its own question.
        assert_refused(
            &mut connection,
            &fixture.admin,
            &reply_input(
                &fixture,
                &fixture.admin_session.session_id,
                "ack",
                &root.message_id,
                "",
                "",
            ),
            AuthError::NotRequester,
        );
        assert_refused(
            &mut connection,
            &fixture.admin,
            &reply_input(
                &fixture,
                &fixture.admin_session.session_id,
                "answer",
                &root.message_id,
                "",
                "Deployed.",
            ),
            AuthError::NotRequester,
        );

        // The addressed member may acknowledge and answer.
        let ack = reply_input(
            &fixture,
            &fixture.member_session.session_id,
            "ack",
            &root.message_id,
            "",
            "On it.",
        );
        let ack = publish(
            &mut connection,
            &fixture.member,
            &ack,
            FixedClock::at(T0 + 20).now(),
        )
        .expect("ack");
        // Never acknowledge an acknowledgement.
        assert_refused(
            &mut connection,
            &fixture.member,
            &reply_input(
                &fixture,
                &fixture.member_session.session_id,
                "ack",
                &ack.message_id,
                "",
                "",
            ),
            AuthError::NotAnswerable,
        );
        let answer = reply_input(
            &fixture,
            &fixture.member_session.session_id,
            "answer",
            &root.message_id,
            "",
            "Deployed.",
        );
        let answer = publish(
            &mut connection,
            &fixture.member,
            &answer,
            FixedClock::at(T0 + 30).now(),
        )
        .expect("answer");
        // Never answer an answer.
        assert_refused(
            &mut connection,
            &fixture.member,
            &reply_input(
                &fixture,
                &fixture.member_session.session_id,
                "answer",
                &answer.message_id,
                "",
                "",
            ),
            AuthError::NotAnswerable,
        );
        // Only the requester resolves.
        assert_refused(
            &mut connection,
            &fixture.member,
            &reply_input(
                &fixture,
                &fixture.member_session.session_id,
                "resolution",
                &answer.message_id,
                "",
                "",
            ),
            AuthError::NotRequester,
        );
        // A requester's clarification on its own root addresses the answerer.
        let clarification = reply_input(
            &fixture,
            &fixture.admin_session.session_id,
            "clarification",
            &root.message_id,
            "",
            "Which environment?",
        );
        let clarification = publish(
            &mut connection,
            &fixture.admin,
            &clarification,
            FixedClock::at(T0 + 40).now(),
        )
        .expect("clarification");
        let recipient: Option<String> = connection
            .query_row(
                "SELECT recipient_agent_id FROM messages WHERE channel_id = ?1 AND message_id = ?2",
                params![fixture.channel_id, clarification.message_id],
                |row| row.get(0),
            )
            .expect("clarification row");
        assert_eq!(
            recipient.as_deref(),
            Some(fixture.member_agent.as_str()),
            "a clarification on the requester's own root addresses the other side"
        );
        let second_answer = reply_input(
            &fixture,
            &fixture.member_session.session_id,
            "answer",
            &clarification.message_id,
            "",
            "Staging.",
        );
        let second_answer = publish(
            &mut connection,
            &fixture.member,
            &second_answer,
            FixedClock::at(T0 + 50).now(),
        )
        .expect("answer to clarification");
        let resolution = reply_input(
            &fixture,
            &fixture.admin_session.session_id,
            "resolution",
            &second_answer.message_id,
            "",
            "Done.",
        );
        let resolution = publish(
            &mut connection,
            &fixture.admin,
            &resolution,
            FixedClock::at(T0 + 60).now(),
        )
        .expect("resolution");
        assert_eq!(
            resolution.seq,
            second_answer.seq + 1,
            "resolution is the next committed event"
        );
        // Resolved is terminal: no further reply of any kind.
        assert_refused(
            &mut connection,
            &fixture.member,
            &reply_input(
                &fixture,
                &fixture.member_session.session_id,
                "ack",
                &resolution.message_id,
                "",
                "",
            ),
            AuthError::ThreadResolved,
        );
        assert_refused(
            &mut connection,
            &fixture.admin,
            &reply_input(
                &fixture,
                &fixture.admin_session.session_id,
                "status",
                &resolution.message_id,
                "open",
                "",
            ),
            AuthError::ThreadResolved,
        );
    }

    #[test]
    fn refuses_a_resolution_without_an_answer_and_status_misuse() {
        let mut connection = migrated_connection();
        let fixture = fixture(&mut connection);
        let root = publish(
            &mut connection,
            &fixture.admin,
            &question(&fixture),
            FixedClock::at(T0 + 10).now(),
        )
        .expect("root question");
        // Silence never resolves work.
        assert_refused(
            &mut connection,
            &fixture.admin,
            &reply_input(
                &fixture,
                &fixture.admin_session.session_id,
                "resolution",
                &root.message_id,
                "",
                "",
            ),
            AuthError::ThreadNotAnswered,
        );
        // A bounded status marker is accepted and does not need a response.
        let status = reply_input(
            &fixture,
            &fixture.member_session.session_id,
            "status",
            &root.message_id,
            "blocked",
            "Waiting on the vendor.",
        );
        let status = publish(
            &mut connection,
            &fixture.member,
            &status,
            FixedClock::at(T0 + 20).now(),
        )
        .expect("status");
        let row: (i64, String) = connection
            .query_row(
                "SELECT requires_response, subject FROM messages
                 WHERE channel_id = ?1 AND message_id = ?2",
                params![fixture.channel_id, status.message_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .expect("status row");
        assert_eq!(row, (0, "blocked".to_owned()));
        assert_refused(
            &mut connection,
            &fixture.member,
            &reply_input(
                &fixture,
                &fixture.member_session.session_id,
                "status",
                &root.message_id,
                &"x".repeat(threads::MAX_STATUS_MARKER + 1),
                "",
            ),
            AuthError::InvalidPayload,
        );
        let mut status_with_recipient = reply_input(
            &fixture,
            &fixture.member_session.session_id,
            "status",
            &root.message_id,
            "blocked",
            "",
        );
        status_with_recipient.recipient = Some("infra".to_owned());
        assert_refused(
            &mut connection,
            &fixture.member,
            &status_with_recipient,
            AuthError::InvalidPayload,
        );
        // A standalone status is informational and its own thread.
        let mut standalone = question(&fixture);
        standalone.kind = "status".to_owned();
        standalone.recipient = None;
        standalone.subject = "blocked".to_owned();
        let standalone = publish(
            &mut connection,
            &fixture.admin,
            &standalone,
            FixedClock::at(T0 + 30).now(),
        )
        .expect("standalone status");
        let row: (String, Option<String>, i64) = connection
            .query_row(
                "SELECT thread_id, recipient_agent_id, requires_response FROM messages
                 WHERE channel_id = ?1 AND message_id = ?2",
                params![fixture.channel_id, standalone.message_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .expect("standalone row");
        assert_eq!(
            row,
            (standalone.message_id.clone(), None, 0),
            "a standalone status starts its own informational thread"
        );
    }

    #[test]
    fn refuses_a_cross_channel_parent_an_invisible_parent_and_bad_shapes() {
        let mut connection = migrated_connection();
        let fixture = fixture(&mut connection);
        let root = publish(
            &mut connection,
            &fixture.admin,
            &question(&fixture),
            FixedClock::at(T0 + 10).now(),
        )
        .expect("root question");

        // A parent in another channel is absent from this channel's lookup.
        let second = membership::create_channel(
            &mut connection,
            &fixture.admin,
            &CreateChannelInput {
                join_existing: false,
                name: "other".to_owned(),
                display_name: None,
                visibility: ChannelVisibility::Private,
                history_policy: HistoryPolicy::FromJoin,
                agent_name: "infra".to_owned(),
                operation_id: None,
            },
            FixedClock::at(T0 + 20).now(),
        )
        .expect("second channel");
        let second_session = sessions::create_session(
            &mut connection,
            &fixture.admin,
            &CreateSessionInput {
                channel_id: second.channel.channel_id.clone(),
                agent_id: second.agent_id.clone(),
                tool_label: None,
            },
            FixedClock::at(T0 + 20).now(),
        )
        .expect("second session");
        let second_root = publish(
            &mut connection,
            &fixture.admin,
            &PublishInput {
                channel_id: second.channel.channel_id.clone(),
                message_id: Uuid::new_v4().to_string(),
                operation_id: Uuid::new_v4().to_string(),
                generation: 1,
                session_id: second_session.session_id.clone(),
                kind: "question".to_owned(),
                recipient: None,
                reply_to: None,
                subject: "other".to_owned(),
                body: "Elsewhere.".to_owned(),
                requires_response: None,
                attachments: Vec::new(),
                evidence: Vec::new(),
                lease_id: None,
                fencing: None,
            },
            FixedClock::at(T0 + 30).now(),
        )
        .expect("second root");
        assert_refused(
            &mut connection,
            &fixture.member,
            &reply_input(
                &fixture,
                &fixture.member_session.session_id,
                "answer",
                &second_root.message_id,
                "",
                "",
            ),
            AuthError::InvalidParent,
        );

        // A parent below the caller's visibility boundary is refused.
        let visible_after: i64 = connection
            .query_row(
                "SELECT max(seq) + 1 FROM events WHERE channel_id = ?1",
                params![fixture.channel_id],
                |row| row.get(0),
            )
            .expect("visible boundary");
        connection
            .execute(
                "UPDATE channel_memberships SET visible_from_seq = ?1
                 WHERE channel_id = ?2 AND agent_id = ?3",
                params![visible_after, fixture.channel_id, fixture.member_agent],
            )
            .expect("hide history");
        assert_refused(
            &mut connection,
            &fixture.member,
            &reply_input(
                &fixture,
                &fixture.member_session.session_id,
                "ack",
                &root.message_id,
                "",
                "",
            ),
            AuthError::InvalidParent,
        );

        // A question cannot carry a parent: follow-ups are new threads.
        let mut question_reply = question(&fixture);
        question_reply.reply_to = Some(root.message_id.clone());
        assert_refused(
            &mut connection,
            &fixture.admin,
            &question_reply,
            AuthError::InvalidPayload,
        );
        // Replies carry no subject and never require a response.
        assert_refused(
            &mut connection,
            &fixture.member,
            &reply_input(
                &fixture,
                &fixture.member_session.session_id,
                "answer",
                &root.message_id,
                "subject",
                "",
            ),
            AuthError::InvalidPayload,
        );
        let mut answer_requires = reply_input(
            &fixture,
            &fixture.member_session.session_id,
            "answer",
            &root.message_id,
            "",
            "",
        );
        answer_requires.requires_response = Some(true);
        assert_refused(
            &mut connection,
            &fixture.member,
            &answer_requires,
            AuthError::InvalidPayload,
        );
        // A resolution carries no subject and no evidence yet.
        let mut resolution_subject = reply_input(
            &fixture,
            &fixture.admin_session.session_id,
            "resolution",
            &root.message_id,
            "done",
            "",
        );
        resolution_subject.requires_response = None;
        assert_refused(
            &mut connection,
            &fixture.admin,
            &resolution_subject,
            AuthError::InvalidPayload,
        );
    }

    #[test]
    fn validation_bounds_the_request_before_any_write() {
        let fixture_input = |body: String, subject: String| PublishInput {
            channel_id: Uuid::new_v4().to_string(),
            message_id: Uuid::new_v4().to_string(),
            operation_id: Uuid::new_v4().to_string(),
            generation: 1,
            session_id: Uuid::new_v4().to_string(),
            kind: "question".to_owned(),
            recipient: None,
            reply_to: None,
            subject,
            body,
            requires_response: None,
            attachments: Vec::new(),
            evidence: Vec::new(),
            lease_id: None,
            fencing: None,
        };
        assert!(
            validate_input(&fixture_input(
                "b".repeat(MAX_BODY),
                "s".repeat(MAX_SUBJECT)
            ))
            .is_ok()
        );
        assert_eq!(
            validate_input(&fixture_input("b".repeat(MAX_BODY + 1), String::new()))
                .expect_err("body too large"),
            AuthError::MessageTooLarge
        );
        assert_eq!(
            validate_input(&fixture_input(String::new(), "s".repeat(MAX_SUBJECT + 1)))
                .expect_err("subject too large"),
            AuthError::MessageTooLarge
        );
        let mut wrong_kind = fixture_input(String::new(), String::new());
        wrong_kind.kind = "bogus".to_owned();
        assert_eq!(
            validate_input(&wrong_kind).expect_err("kind"),
            AuthError::InvalidKind
        );
        let mut missing_parent = fixture_input(String::new(), String::new());
        missing_parent.kind = "answer".to_owned();
        assert_eq!(
            validate_input(&missing_parent).expect_err("answer needs a parent"),
            AuthError::InvalidPayload
        );
        let mut question_requires_false = fixture_input(String::new(), String::new());
        question_requires_false.requires_response = Some(false);
        assert_eq!(
            validate_input(&question_requires_false).expect_err("question needs a response"),
            AuthError::InvalidPayload
        );
        let mut status = fixture_input(String::new(), "blocked".to_owned());
        status.kind = "status".to_owned();
        assert!(validate_input(&status).is_ok());
        status.requires_response = Some(true);
        assert_eq!(
            validate_input(&status).expect_err("status never needs a response"),
            AuthError::InvalidPayload
        );
        status.requires_response = None;
        status.subject = "x".repeat(threads::MAX_STATUS_MARKER + 1);
        assert_eq!(
            validate_input(&status).expect_err("bounded status marker"),
            AuthError::InvalidPayload
        );
        status.subject = "blocked".to_owned();
        status.recipient = Some("sam".to_owned());
        assert_eq!(
            validate_input(&status).expect_err("status has no recipient"),
            AuthError::InvalidPayload
        );
    }

    #[test]
    fn a_receipt_is_found_by_channel_and_sender_not_by_its_number_alone() {
        let mut connection = migrated_connection();
        let fixture = fixture(&mut connection);
        let now = FixedClock::at(T0 + 10).now();
        let input = question(&fixture);
        publish(&mut connection, &fixture.admin, &input, now).expect("publish");
        let find = |channel_id: &str, agent_id: &str| {
            let scope = ReceiptScope {
                channel_id: Some(channel_id.to_owned()),
                agent_id: Some(agent_id.to_owned()),
            };
            receipt(&connection, &fixture.admin, &input.operation_id, &scope)
        };
        let found = find(&fixture.channel_id, &fixture.admin_agent).expect("its own");
        assert_eq!(found.message_id, input.message_id);
        let elsewhere = Uuid::new_v4().to_string();
        for (channel_id, agent_id) in [
            (&elsewhere, &fixture.admin_agent),
            (&fixture.channel_id, &elsewhere),
        ] {
            assert_eq!(find(channel_id, agent_id).err(), Some(AuthError::NotFound));
        }
    }

    #[test]
    fn a_message_names_the_agent_that_sent_it() {
        let mut connection = migrated_connection();
        let fixture = fixture(&mut connection);
        let now = FixedClock::at(T0 + 10).now();
        // The member's older agent is joined by the administrator's.
        let input = crate::server::agents::AssignAgentInput {
            account_id: fixture.member_account.clone(),
            operation_id: Uuid::new_v4().to_string(),
        };
        let (channel, agent) = (&fixture.channel_id, &fixture.admin_agent);
        crate::server::agents::assign(&mut connection, &fixture.admin, channel, agent, &input, now)
            .expect("assign");
        let mut sent = Vec::new();
        for agent_id in [&fixture.admin_agent, &fixture.member_agent] {
            let session = sessions::create_session(
                &mut connection,
                &fixture.member,
                &sessions::CreateSessionInput {
                    channel_id: channel.clone(),
                    agent_id: agent_id.clone(),
                    tool_label: None,
                },
                now,
            )
            .expect("session");
            let input = PublishInput {
                session_id: session.session_id.clone(),
                recipient: None,
                ..question(&fixture)
            };
            let seq = publish(&mut connection, &fixture.member, &input, now)
                .expect("publish")
                .seq;
            sent.push((seq, agent_id.clone(), session.session_id));
        }
        for (seq, agent_id, session_id) in sent {
            let (agent, session, name): (String, String, String) = connection
                .query_row(
                    "SELECT e.actor_agent_id, e.actor_session_id, e.actor_agent_name = n.name
                     FROM events e JOIN channel_agent_names n
                       ON n.agent_id = ?2 AND n.retired_at IS NULL
                     WHERE e.seq = ?1",
                    params![seq, agent_id],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get::<_, i64>(2)?.to_string())),
                )
                .expect("event");
            assert_eq!((agent, session, name.as_str()), (agent_id, session_id, "1"));
        }
    }

    #[test]
    fn a_question_to_somebody_who_left_the_organisation_is_refused() {
        let mut connection = migrated_connection();
        let fixture = fixture(&mut connection);
        connection
            .execute(
                "UPDATE org_memberships SET state = 'removed' WHERE account_id = ?1",
                params![fixture.member_account],
            )
            .expect("remove");
        let now = FixedClock::at(T0 + 10).now();
        let refused = publish(&mut connection, &fixture.admin, &question(&fixture), now);
        assert_eq!(refused.err(), Some(AuthError::InvalidRecipient));
    }

    #[test]
    fn a_claim_anywhere_in_a_thread_holds_every_reply_to_it() {
        let mut connection = migrated_connection();
        let fixture = fixture(&mut connection);
        let now = FixedClock::at(T0 + 10).now();
        let root = question(&fixture);
        publish(&mut connection, &fixture.admin, &root, now).expect("question");
        let session = &fixture.member_session.session_id;
        let first = reply_input(&fixture, session, "answer", &root.message_id, "", "b");
        publish(&mut connection, &fixture.member, &first, now).expect("answer");
        insert_claim(&connection, &fixture, &first.message_id, 1);
        // The same agent's session on another computer does not hold the claim.
        connection
            .execute_batch(
                "PRAGMA foreign_keys = OFF;
                 UPDATE claims SET session_id = '00000000-0000-4000-8000-000000000001'",
            )
            .expect("another session");
        let second = reply_input(&fixture, session, "answer", &root.message_id, "", "b");
        let refused = publish(&mut connection, &fixture.member, &second, now);
        assert!(
            matches!(refused, Err(AuthError::ClaimHeld { .. })),
            "{refused:?}"
        );
    }
}
