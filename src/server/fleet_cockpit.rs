//! Signed-in operator views and durable delivery to fleet mailboxes.

use super::{context::AuthContext, error::AuthError, events, fleet, membership, sessions};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use ring::hmac;
use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    time::{SystemTime, UNIX_EPOCH},
};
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
    Roles { names: Vec<String> },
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
                Destination::Roles { names } => {
                    !names.is_empty()
                        && names.len() <= 100
                        && names
                            .iter()
                            .all(|name| crate::names::is_valid_short_name(name))
                        && names.iter().collect::<BTreeSet<_>>().len() == names.len()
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
        Destination::Broadcast | Destination::Roles { .. } => (None, None),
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
        if !matches!(destination, Destination::Roles { names } if !names.contains(&role)) {
            recipients.entry(agent).or_default().push(role);
        }
    }
    if recipients.is_empty()
        || matches!(destination, Destination::Roles { names }
            if recipients.values().map(Vec::len).sum::<usize>() != names.len())
    {
        return Err(AuthError::InvalidRecipient);
    }
    Ok(recipients)
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct InstructionProof {
    expires_at: u64,
    proof: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ConfirmInstruction {
    request: Send,
    confirmation: InstructionProof,
}

enum OperatorAction<'a> {
    Status,
    Confirm(&'a hmac::Key, InstructionProof),
}

struct SendScope {
    project: String,
    channel: membership::ChannelRow,
    sender: membership::MembershipRow,
}

fn scope(
    tx: &Transaction<'_>,
    context: &AuthContext,
    project: &str,
    request: &Send,
) -> Result<SendScope, AuthError> {
    membership::require_active_member(tx, context)?;
    membership::require_human_member(tx, context)?;
    let (id, admin) = fleet::project_access(tx, context, project)?;
    if !admin {
        return Err(AuthError::Forbidden);
    }
    let channel_id: String = db(tx
        .query_row(
            "SELECT channel_id FROM channels WHERE project_id = ?1 AND name = ?2",
            params![id, project],
            |row| row.get(0),
        )
        .optional())?
    .ok_or(AuthError::NotFound)?;
    let sender = membership::require_channel_member_read(tx, context, &channel_id)?;
    let channel = membership::resolve_channel(tx, &context.org.org_id, &channel_id)?
        .ok_or(AuthError::NotFound)?;
    let policy = super::content_policy::channel_policy(tx, &context.org.org_id, &channel_id)?;
    policy.scan(crate::content_guard::Field::Subject, &request.subject, None)?;
    policy.scan(crate::content_guard::Field::Body, &request.body, None)?;
    Ok(SendScope {
        project: id,
        channel,
        sender,
    })
}

fn instruction(request: &Send) -> bool {
    matches!(
        request.destination,
        Destination::Roles { .. } | Destination::Broadcast
    )
}

fn digest(request: &Send, instruction: bool) -> Result<String, AuthError> {
    let bytes = if instruction {
        serde_json::to_vec(&("project-instruction", request))
    } else {
        serde_json::to_vec(request)
    }
    .map_err(|_| AuthError::Internal)?;
    Ok(format!("{:x}", Sha256::digest(bytes)))
}

fn clock_seconds(now: SystemTime) -> u64 {
    now.duration_since(UNIX_EPOCH).unwrap_or_default().as_secs()
}

fn audience(recipients: &BTreeMap<String, Vec<String>>) -> BTreeSet<&str> {
    recipients.values().flatten().map(String::as_str).collect()
}

struct ProofSource<'a> {
    scope: &'a SendScope,
    digest: &'a str,
    recipients: &'a BTreeMap<String, Vec<String>>,
    expires: u64,
}

fn proof_bytes(
    tx: &Transaction<'_>,
    context: &AuthContext,
    source: ProofSource<'_>,
) -> Result<Vec<u8>, AuthError> {
    let mut query = db(tx.prepare_cached(
        "SELECT m.account_id, m.can_admin, o.state
         FROM project_memberships m JOIN org_memberships o ON o.account_id = m.account_id
         WHERE m.project_id = ?1 AND o.org_id = ?2 ORDER BY m.account_id",
    ))?;
    let members = db(
        query.query_map(params![source.scope.project, context.org.org_id], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, String>(2)?,
            ))
        }),
    )?;
    let members = db(members.collect::<rusqlite::Result<Vec<_>>>())?;
    let mut query = db(tx.prepare_cached(
        "SELECT role_name, account_id, device_id, lease_epoch
         FROM role_leases WHERE project_id = ?1 ORDER BY role_name",
    ))?;
    let roles = db(query.query_map([&source.scope.project], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, String>(2)?,
            row.get::<_, i64>(3)?,
        ))
    }))?;
    let roles = db(roles.collect::<rusqlite::Result<Vec<_>>>())?;
    serde_json::to_vec(&json!({
        "schema":"fleet-operator-instruction-v1",
        "organisation":context.org.org_id, "project":source.scope.project,
        "operator":context.account_id,"device":context.device_id,
        "channel":source.scope.channel.channel_id,"generation":source.scope.channel.generation,
        "digest":source.digest,"recipients":source.recipients,"members":members,"roles":roles,
        "expires":source.expires,
    }))
    .map_err(|_| AuthError::Internal)
}

pub(super) fn instruction_preview(
    connection: &Connection,
    context: &AuthContext,
    project: &str,
    request: Send,
    key: &hmac::Key,
    now: SystemTime,
) -> Result<Value, AuthError> {
    if !request.valid() || !instruction(&request) {
        return Err(AuthError::InvalidPayload);
    }
    let tx = db(connection.unchecked_transaction())?;
    let scope = scope(&tx, context, project, &request)?;
    if scope.channel.state != membership::ChannelState::Open || scope.channel.phase != "open" {
        return Err(AuthError::ChannelNotOpen);
    }
    let recipients = targets(
        &tx,
        &scope.project,
        &scope.channel.channel_id,
        &request.destination,
    )?;
    let digest = digest(&request, true)?;
    let expires_at = clock_seconds(now).saturating_add(300);
    let proof = proof_bytes(
        &tx,
        context,
        ProofSource {
            scope: &scope,
            digest: &digest,
            recipients: &recipients,
            expires: expires_at,
        },
    )?;
    let confirmation = InstructionProof {
        expires_at,
        proof: URL_SAFE_NO_PAD.encode(hmac::sign(key, &proof)),
    };
    Ok(json!({
        "project":project, "audience":audience(&recipients), "mailboxes":recipients.len(),
        "scope":request.destination, "subject":request.subject, "body":request.body,
        "confirmation":confirmation,
    }))
}

pub(super) fn instruction_confirm(
    connection: &mut Connection,
    context: &AuthContext,
    project: &str,
    input: ConfirmInstruction,
    key: &hmac::Key,
    now: SystemTime,
) -> Result<Value, AuthError> {
    if !instruction(&input.request) {
        return Err(AuthError::InvalidPayload);
    }
    send_inner(
        connection,
        context,
        project,
        input.request,
        now,
        OperatorAction::Confirm(key, input.confirmation),
    )
}

pub(crate) fn send(
    connection: &mut Connection,
    context: &AuthContext,
    project: &str,
    request: Send,
    now: SystemTime,
) -> Result<Value, AuthError> {
    if matches!(request.destination, Destination::Roles { .. }) {
        return Err(AuthError::InvalidPayload);
    }
    send_inner(
        connection,
        context,
        project,
        request,
        now,
        OperatorAction::Status,
    )
}

fn send_inner(
    connection: &mut Connection,
    context: &AuthContext,
    project: &str,
    request: Send,
    now: SystemTime,
    action: OperatorAction<'_>,
) -> Result<Value, AuthError> {
    if !request.valid() {
        return Err(AuthError::InvalidPayload);
    }
    let tx = db(connection.transaction_with_behavior(TransactionBehavior::Immediate))?;
    let scope = scope(&tx, context, project, &request)?;
    let project_id = &scope.project;
    let channel_id = &scope.channel.channel_id;
    let digest = digest(&request, matches!(action, OperatorAction::Confirm(..)))?;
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
    let channel = &scope.channel;
    if channel.state != membership::ChannelState::Open || channel.phase != "open" {
        return Err(AuthError::ChannelNotOpen);
    }
    let stale = || AuthError::StalePreview {
        reason: "instruction_changed",
    };
    let recipients =
        targets(&tx, project_id, channel_id, &request.destination).map_err(|error| {
            if matches!(action, OperatorAction::Confirm(..))
                && matches!(error, AuthError::InvalidRecipient)
            {
                stale()
            } else {
                error
            }
        })?;
    let confirmed = matches!(action, OperatorAction::Confirm(..));
    if let OperatorAction::Confirm(key, confirmation) = action {
        if clock_seconds(now) >= confirmation.expires_at || confirmation.proof.len() != 43 {
            return Err(stale());
        }
        let proof = proof_bytes(
            &tx,
            context,
            ProofSource {
                scope: &scope,
                digest: &digest,
                recipients: &recipients,
                expires: confirmation.expires_at,
            },
        )?;
        let supplied = URL_SAFE_NO_PAD
            .decode(confirmation.proof)
            .map_err(|_| stale())?;
        hmac::verify(key, &proof, &supplied).map_err(|_| stale())?;
    }
    let sender = &scope.sender;
    let mut attribution =
        sessions::attribution_as(&tx, context, channel_id, Some(&sender.agent_id))?;
    attribution.session_id = None;
    let stamp = events::rfc3339_utc(now);
    let mut message_ids = Vec::with_capacity(recipients.len());
    let mut seq = channel.head_seq;
    for (receiver, roles) in &recipients {
        let note = Status {
            channel: channel_id,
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
    let mut result = json!({
        "channel_id":channel_id, "message_ids":message_ids, "sent":recipients.len(),
        "seq":seq, "generation":channel.generation, "replayed":false,
    });
    if confirmed {
        result["audience"] = json!(audience(&recipients));
        result["project"] = json!(project);
        result["scope"] = json!(request.destination);
    }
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
