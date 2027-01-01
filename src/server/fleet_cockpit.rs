//! Signed-in operator views and durable delivery to fleet mailboxes.

use super::{context::AuthContext, error::AuthError, events, fleet, membership, sessions};
use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{collections::BTreeMap, time::SystemTime};
use uuid::Uuid;

fn db<T>(result: rusqlite::Result<T>) -> Result<T, AuthError> {
    result.map_err(|_| AuthError::Internal)
}

pub(crate) fn projects(connection: &Connection, context: &AuthContext) -> Result<Value, AuthError> {
    let tx = db(connection.unchecked_transaction())?;
    membership::require_active_member(&tx, context)?;
    let mut query = db(tx.prepare(
        "SELECT p.name FROM projects p JOIN project_memberships m ON m.project_id = p.project_id
         WHERE p.kind = 'fleet' AND p.org_id = ?1 AND m.account_id = ?2
         ORDER BY p.name",
    ))?;
    let rows = db(
        query.query_map(params![context.org.org_id, context.account_id], |row| {
            row.get::<_, String>(0)
        }),
    )?;
    Ok(json!({"projects": db(rows.collect::<rusqlite::Result<Vec<_>>>())?}))
}

#[derive(Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum Destination {
    Role { name: String },
    Topic { name: String },
    Broadcast,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Send {
    pub operation_id: String,
    pub destination: Destination,
    pub subject: String,
    pub body: String,
}

impl Send {
    fn valid(&self) -> bool {
        super::is_uuid(&self.operation_id)
            && self.subject.len() <= crate::contract::SUBJECT_BYTES
            && self.body.len() <= crate::contract::BODY_BYTES
            && !self.body.trim().is_empty()
            && match &self.destination {
                Destination::Role { name } | Destination::Topic { name } => {
                    crate::names::is_valid_short_name(name)
                }
                Destination::Broadcast => true,
            }
    }
}

pub(super) fn targets(
    tx: &Transaction<'_>,
    project: &str,
    channel: &str,
    destination: &Destination,
) -> Result<BTreeMap<String, Vec<String>>, AuthError> {
    let (role, topic) = match destination {
        Destination::Role { name } => (Some(name.as_str()), None),
        Destination::Topic { name } => (None, Some(name.as_str())),
        Destination::Broadcast => (None, None),
    };
    let mut query = db(tx.prepare(
        "SELECT l.mailbox_agent_id, l.role_name
         FROM role_leases l
         JOIN channel_memberships m ON m.channel_id = ?2 AND m.agent_id = l.mailbox_agent_id
             AND m.account_id = l.account_id AND m.state = 'active'
         JOIN channel_agents a ON a.agent_id = m.agent_id AND a.channel_id = m.channel_id
             AND a.state = 'active'
         WHERE l.project_id = ?1 AND l.status IN ('active', 'offline')
           AND (?3 IS NULL OR l.role_name = ?3)
           AND (?4 IS NULL OR EXISTS (
                SELECT 1 FROM fleet_topic_subscriptions s
                WHERE s.project_id = l.project_id AND s.topic = ?4 AND s.role_name = l.role_name
           ))
         ORDER BY l.mailbox_agent_id, l.role_name",
    ))?;
    let rows = db(
        query.query_map(params![project, channel, role, topic], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        }),
    )?;
    let mut recipients = BTreeMap::<String, Vec<String>>::new();
    for row in rows {
        let (agent, role) = db(row)?;
        recipients.entry(agent).or_default().push(role);
    }
    if recipients.is_empty() {
        return Err(AuthError::InvalidRecipient);
    }
    Ok(recipients)
}

pub(crate) fn send(
    connection: &mut Connection,
    context: &AuthContext,
    project: &str,
    request: Send,
    now: SystemTime,
) -> Result<Value, AuthError> {
    if !request.valid() {
        return Err(AuthError::InvalidPayload);
    }
    let tx = db(connection.transaction_with_behavior(TransactionBehavior::Immediate))?;
    membership::require_active_member(&tx, context)?;
    membership::require_human_member(&tx, context)?;
    let (project_id, admin) = fleet::project_access(&tx, context, project)?;
    if !admin {
        return Err(AuthError::Forbidden);
    }
    let channel_id: String = db(tx
        .query_row(
            "SELECT channel_id FROM channels WHERE project_id = ?1 AND name = ?2",
            params![project_id, project],
            |row| row.get(0),
        )
        .optional())?
    .ok_or(AuthError::NotFound)?;
    let sender = membership::require_channel_member_read(&tx, context, &channel_id)?;
    let policy = super::content_policy::channel_policy(&tx, &context.org.org_id, &channel_id)?;
    policy.scan(crate::content_guard::Field::Subject, &request.subject, None)?;
    policy.scan(crate::content_guard::Field::Body, &request.body, None)?;
    let digest = format!(
        "{:x}",
        Sha256::digest(serde_json::to_vec(&request).map_err(|_| AuthError::Internal)?)
    );
    let existing: Option<(String, String)> = db(tx
        .query_row(
            "SELECT request_digest, result_json FROM fleet_operator_send_receipts
         WHERE project_id = ?1 AND operator_account_id = ?2 AND operation_id = ?3",
            params![project_id, context.account_id, request.operation_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional())?;
    if let Some((saved_digest, result)) = existing {
        if saved_digest != digest {
            return Err(AuthError::OperationConflict);
        }
        let mut result: Value = serde_json::from_str(&result).map_err(|_| AuthError::Internal)?;
        result["replayed"] = json!(true);
        return Ok(result);
    }
    let channel = membership::resolve_channel(&tx, &context.org.org_id, &channel_id)?
        .ok_or(AuthError::NotFound)?;
    if channel.state != membership::ChannelState::Open || channel.phase != "open" {
        return Err(AuthError::ChannelNotOpen);
    }
    let recipients = targets(&tx, &project_id, &channel_id, &request.destination)?;
    let mut attribution =
        sessions::attribution_as(&tx, context, &channel_id, Some(&sender.agent_id))?;
    attribution.session_id = None;
    let stamp = events::rfc3339_utc(now);
    let mut message_ids = Vec::with_capacity(recipients.len());
    let mut seq = channel.head_seq;
    for (receiver, roles) in &recipients {
        let note = Status {
            channel: &channel_id,
            sender: &sender.agent_id,
            recipient: receiver,
            roles,
            subject: &request.subject,
            body: &request.body,
            stamp: &stamp,
        };
        let (id, committed) = publish_status(&tx, &note, &attribution, "operator")?;
        message_ids.push(id);
        seq = committed;
    }
    let result = json!({
        "channel_id":channel_id, "message_ids":message_ids, "sent":recipients.len(),
        "seq":seq, "generation":channel.generation, "replayed":false,
    });
    db(tx.execute(
        "INSERT INTO fleet_operator_send_receipts VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        params![
            project_id,
            channel_id,
            context.account_id,
            request.operation_id,
            digest,
            result.to_string()
        ],
    ))?;
    db(tx.commit())?;
    Ok(result)
}

pub(super) struct Status<'a> {
    pub channel: &'a str,
    pub sender: &'a str,
    pub recipient: &'a str,
    pub roles: &'a [String],
    pub subject: &'a str,
    pub body: &'a str,
    pub stamp: &'a str,
}

/// Store a policy-checked server-originated status in the ordinary channel log.
pub(super) fn publish_status(
    tx: &Transaction<'_>,
    note: &Status<'_>,
    attribution: &events::AttributionSnapshot,
    source: &str,
) -> Result<(String, i64), AuthError> {
    let id = Uuid::new_v4().to_string();
    db(tx.execute(
        "INSERT INTO messages (channel_id, message_id, thread_id, sender_agent_id,
            recipient_agent_id, kind, requires_response, subject, body, created_at)
         VALUES (?1, ?2, ?2, ?3, ?4, 'status', 0, ?5, ?6, ?7)",
        params![
            note.channel,
            id,
            note.sender,
            note.recipient,
            note.subject,
            note.body,
            note.stamp
        ],
    ))?;
    let appended = events::append_in_transaction(
        tx,
        note.channel,
        "message_published",
        &json!({
            "message_id":id,"thread_id":id,"parent_id":Value::Null,
            "recipient":note.recipient,"kind":"status","server_delivery":source,"server_roles":note.roles,
        })
        .to_string(),
        Some(attribution),
        note.stamp,
    )
    .map_err(|_| AuthError::Internal)?;
    let digest =
        super::messages::digest_fields(&id, "status", note.recipient, "", note.subject, note.body);
    db(tx.execute(
        "INSERT INTO message_receipts
            (channel_id, sender_agent_id, operation_id, digest, message_id, seq, created_at)
         VALUES (?1, ?2, ?3, ?4, ?3, ?5, ?6)",
        params![
            note.channel,
            note.sender,
            id,
            digest,
            appended.seq,
            note.stamp
        ],
    ))?;
    Ok((id, appended.seq))
}
