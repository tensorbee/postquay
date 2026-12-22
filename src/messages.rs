//! Local question and answer delivery with sender-scoped receipts.
//!
//! Messages, events and outbox rows commit in one SQLite transaction. The
//! service derives author and channel from the binding context. Payloads are
//! plaintext and local only; there is no lease, attachment or encryption yet.

use crate::bindings::Context;
use crate::domain::ErrorBody;
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use uuid::Uuid;

const MAX_BODY: usize = 65_536;
const MAX_SUBJECT: usize = 512;
const MAX_INBOX: usize = 100;
const MAX_THREAD: usize = 200;

const SEND_FIELDS: &[&str] = &[
    "operation_id",
    "to",
    "kind",
    "subject",
    "body",
    "requires_response",
];

const REPLY_FIELDS: &[&str] = &[
    "operation_id",
    "parent_id",
    "kind",
    "body",
    "requires_response",
];

/// The verified send-time snapshot copied from an approved session grant. It is
/// written in the same transaction as the message, event and outbox rows and is
/// never refreshed from a later membership or rename.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MessageAttribution {
    pub agent_name: String,
    pub account_id: String,
    pub username: String,
    pub hostname: String,
    pub device_id: String,
    pub session_id: String,
}

pub fn send(
    connection: &mut Connection,
    context: &Context,
    attribution: &MessageAttribution,
    fields: &Map<String, Value>,
) -> Result<Value, ErrorBody> {
    reject_unknown(fields, SEND_FIELDS)?;
    let operation_id = operation_id(fields)?;
    let recipient = string(fields, "to")?;
    let kind = string(fields, "kind")?;
    if kind != "question" {
        return Err(invalid_payload());
    }
    let subject = optional_string(fields, "subject")?.unwrap_or_default();
    let body = string(fields, "body")?;
    bound_text(subject, MAX_SUBJECT)?;
    bound_text(body, MAX_BODY)?;
    let requires_response = optional_bool(fields, "requires_response")?.unwrap_or(true);

    let recipient_id = recipient_id(connection, context, recipient)?;
    let digest = sha256(
        json!({
            "to": recipient,
            "kind": kind,
            "subject": subject,
            "body": body,
            "requires_response": requires_response,
        })
        .to_string(),
    );

    publish(
        connection,
        context,
        attribution,
        NewMessage {
            operation_id: &operation_id,
            digest: &digest,
            kind,
            subject,
            body,
            requires_response,
            parent_id: None,
            thread_id: None,
            recipient_id: &recipient_id,
        },
    )
}

pub fn reply(
    connection: &mut Connection,
    context: &Context,
    attribution: &MessageAttribution,
    fields: &Map<String, Value>,
) -> Result<Value, ErrorBody> {
    reject_unknown(fields, REPLY_FIELDS)?;
    let operation_id = operation_id(fields)?;
    let parent_id = operation_id_from(fields, "parent_id")?;
    let kind = string(fields, "kind")?;
    if kind != "answer" {
        return Err(invalid_payload());
    }
    let body = string(fields, "body")?;
    bound_text(body, MAX_BODY)?;
    let requires_response = optional_bool(fields, "requires_response")?.unwrap_or(false);

    let parent: (String, String, String) = connection
        .query_row(
            "SELECT thread_id, sender_agent_id, recipient_agent_id
             FROM messages WHERE channel_id = ?1 AND message_id = ?2 AND kind = 'question'",
            params![&context.channel_id, &parent_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()
        .map_err(|_| journal_error())?
        .ok_or_else(invalid_parent)?;
    if parent.2 != context.agent_id || parent.1 == context.agent_id {
        return Err(invalid_parent());
    }

    let digest = sha256(
        json!({
            "parent_id": parent_id,
            "kind": kind,
            "body": body,
            "requires_response": requires_response,
        })
        .to_string(),
    );

    publish(
        connection,
        context,
        attribution,
        NewMessage {
            operation_id: &operation_id,
            digest: &digest,
            kind,
            subject: "",
            body,
            requires_response,
            parent_id: Some(&parent_id),
            thread_id: Some(&parent.0),
            recipient_id: &parent.1,
        },
    )
}

pub fn inbox(connection: &Connection, context: &Context) -> Result<Value, ErrorBody> {
    let mut statement = connection
        .prepare(
            "SELECT m.message_id, m.thread_id, m.parent_id,
                    s.display_name, m.kind, m.subject, m.requires_response, m.created_at,
                    m.actor_agent_name, m.actor_account_id, m.actor_username,
                    m.actor_device_id, m.actor_hostname, m.actor_session_id
             FROM messages m
             JOIN events e ON e.channel_id = m.channel_id
                         AND e.kind = 'message_published'
                         AND json_extract(e.payload, '$.message_id') = m.message_id
             JOIN memberships s ON s.channel_id = m.channel_id
                              AND s.agent_id = m.sender_agent_id
             WHERE m.channel_id = ?1 AND m.recipient_agent_id = ?2
             ORDER BY e.sequence
             LIMIT ?3",
        )
        .map_err(|_| journal_error())?;
    let rows = statement
        .query_map(
            params![&context.channel_id, &context.agent_id, MAX_INBOX as i64 + 1],
            |row| {
                Ok(json!({
                    "message_id": row.get::<_, String>(0)?,
                    "thread_id": row.get::<_, String>(1)?,
                    "parent_id": row.get::<_, Option<String>>(2)?,
                    "sender": row.get::<_, String>(3)?,
                    "kind": row.get::<_, String>(4)?,
                    "subject": row.get::<_, String>(5)?,
                    "requires_response": row.get::<_, i64>(6)? != 0,
                    "created_at": row.get::<_, String>(7)?,
                    "attribution": {
                        "agent": row.get::<_, String>(8)?,
                        "account_id": row.get::<_, String>(9)?,
                        "username": row.get::<_, String>(10)?,
                        "device_id": row.get::<_, String>(11)?,
                        "hostname": row.get::<_, String>(12)?,
                        "session_id": row.get::<_, String>(13)?,
                    },
                }))
            },
        )
        .map_err(|_| journal_error())?;

    let mut messages = Vec::new();
    for row in rows {
        messages.push(row.map_err(|_| journal_error())?);
    }
    if messages.len() > MAX_INBOX {
        return Err(result_too_large());
    }
    Ok(json!({"messages": messages, "count": messages.len()}))
}

pub fn thread(
    connection: &Connection,
    context: &Context,
    thread_id: &str,
) -> Result<Value, ErrorBody> {
    let thread_id = Uuid::parse_str(thread_id)
        .map(|uuid| uuid.to_string())
        .map_err(|_| invalid_payload())?;
    let participant: bool = connection
        .query_row(
            "SELECT EXISTS(
                 SELECT 1 FROM messages
                 WHERE channel_id = ?1 AND thread_id = ?2
                   AND (sender_agent_id = ?3 OR recipient_agent_id = ?3)
             )",
            params![&context.channel_id, &thread_id, &context.agent_id],
            |row| row.get(0),
        )
        .map_err(|_| journal_error())?;
    if !participant {
        return Err(unknown_thread());
    }
    let count: i64 = connection
        .query_row(
            "SELECT count(*) FROM messages WHERE channel_id = ?1 AND thread_id = ?2",
            params![&context.channel_id, &thread_id],
            |row| row.get(0),
        )
        .map_err(|_| journal_error())?;
    if count > MAX_THREAD as i64 {
        return Err(result_too_large());
    }

    let mut statement = connection
        .prepare(
            "SELECT m.message_id, m.thread_id, m.parent_id,
                    s.display_name, r.display_name, m.kind, m.subject, m.body,
                    m.requires_response, m.created_at,
                    m.actor_agent_name, m.actor_account_id, m.actor_username,
                    m.actor_device_id, m.actor_hostname, m.actor_session_id
             FROM messages m
             JOIN events e ON e.channel_id = m.channel_id
                         AND e.kind = 'message_published'
                         AND json_extract(e.payload, '$.message_id') = m.message_id
             JOIN memberships s ON s.channel_id = m.channel_id
                              AND s.agent_id = m.sender_agent_id
             LEFT JOIN memberships r ON r.channel_id = m.channel_id
                                    AND r.agent_id = m.recipient_agent_id
             WHERE m.channel_id = ?1 AND m.thread_id = ?2
             ORDER BY e.sequence",
        )
        .map_err(|_| journal_error())?;
    let rows = statement
        .query_map(params![&context.channel_id, &thread_id], |row| {
            Ok(json!({
                "message_id": row.get::<_, String>(0)?,
                "thread_id": row.get::<_, String>(1)?,
                "parent_id": row.get::<_, Option<String>>(2)?,
                "sender": row.get::<_, String>(3)?,
                "recipient": row.get::<_, Option<String>>(4)?,
                "kind": row.get::<_, String>(5)?,
                "subject": row.get::<_, String>(6)?,
                "body": row.get::<_, String>(7)?,
                "requires_response": row.get::<_, i64>(8)? != 0,
                "created_at": row.get::<_, String>(9)?,
                "attribution": {
                    "agent": row.get::<_, String>(10)?,
                    "account_id": row.get::<_, String>(11)?,
                    "username": row.get::<_, String>(12)?,
                    "device_id": row.get::<_, String>(13)?,
                    "hostname": row.get::<_, String>(14)?,
                    "session_id": row.get::<_, String>(15)?,
                },
            }))
        })
        .map_err(|_| journal_error())?;

    let mut messages = Vec::new();
    for row in rows {
        messages.push(row.map_err(|_| journal_error())?);
    }
    Ok(json!({"thread_id": thread_id, "messages": messages, "count": messages.len()}))
}

pub fn receipt(
    connection: &Connection,
    context: &Context,
    operation_id: &str,
) -> Result<Value, ErrorBody> {
    let operation_id = Uuid::parse_str(operation_id)
        .map(|uuid| uuid.to_string())
        .map_err(|_| invalid_payload())?;
    receipt_for_operation(connection, context, &operation_id)
}

struct NewMessage<'a> {
    operation_id: &'a str,
    digest: &'a str,
    kind: &'a str,
    subject: &'a str,
    body: &'a str,
    requires_response: bool,
    parent_id: Option<&'a str>,
    thread_id: Option<&'a str>,
    recipient_id: &'a str,
}

fn publish(
    connection: &mut Connection,
    context: &Context,
    attribution: &MessageAttribution,
    message: NewMessage<'_>,
) -> Result<Value, ErrorBody> {
    let transaction = connection.transaction().map_err(|_| journal_error())?;
    let existing: Option<(String, String, i64)> = transaction
        .query_row(
            "SELECT message_id, digest, generation FROM outbox
             WHERE channel_id = ?1 AND sender_agent_id = ?2 AND operation_id = ?3",
            params![&context.channel_id, &context.agent_id, message.operation_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()
        .map_err(|_| journal_error())?;
    if let Some((_, digest, generation)) = existing {
        if digest != message.digest {
            return Err(operation_conflict());
        }
        if generation != context.generation {
            return Err(stale_generation());
        }
        transaction.commit().map_err(|_| journal_error())?;
        return receipt_for_operation(connection, context, message.operation_id);
    }

    let message_id = Uuid::new_v4().to_string();
    let thread_id = message.thread_id.unwrap_or(&message_id).to_owned();
    let event_id = Uuid::new_v4().to_string();
    let sequence: i64 = transaction
        .query_row(
            "SELECT COALESCE(MAX(sequence), 0) + 1 FROM events WHERE channel_id = ?1",
            params![&context.channel_id],
            |row| row.get(0),
        )
        .map_err(|_| journal_error())?;
    let event_payload = json!({
        "message_id": message_id,
        "thread_id": thread_id,
        "parent_id": message.parent_id,
        "kind": message.kind,
        "recipient": message.recipient_id,
    })
    .to_string();

    transaction
        .execute(
            "INSERT INTO messages
             (channel_id, message_id, thread_id, parent_id, sender_agent_id,
              recipient_agent_id, kind, requires_response, subject, body,
              actor_agent_name, actor_account_id, actor_username, actor_device_id,
              actor_hostname, actor_session_id, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10,
                     ?11, ?12, ?13, ?14, ?15, ?16,
                     strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))",
            params![
                &context.channel_id,
                &message_id,
                &thread_id,
                message.parent_id,
                &context.agent_id,
                message.recipient_id,
                message.kind,
                message.requires_response as i64,
                message.subject,
                message.body,
                &attribution.agent_name,
                &attribution.account_id,
                &attribution.username,
                &attribution.device_id,
                &attribution.hostname,
                &attribution.session_id,
            ],
        )
        .map_err(|_| journal_error())?;
    transaction
        .execute(
            "INSERT INTO events
             (channel_id, sequence, event_id, kind, actor_agent_id, generation,
              created_at, payload)
             VALUES (?1, ?2, ?3, 'message_published', ?4, ?5,
                     strftime('%Y-%m-%dT%H:%M:%fZ', 'now'), ?6)",
            params![
                &context.channel_id,
                sequence,
                &event_id,
                &context.agent_id,
                context.generation,
                &event_payload,
            ],
        )
        .map_err(|_| journal_error())?;
    transaction
        .execute(
            "INSERT INTO outbox
             (channel_id, sender_agent_id, operation_id, message_id, generation,
              digest, staged_files, state, result, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, '[]', 'accepted', ?7,
                     strftime('%Y-%m-%dT%H:%M:%fZ', 'now'),
                     strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))",
            params![
                &context.channel_id,
                &context.agent_id,
                message.operation_id,
                &message_id,
                context.generation,
                message.digest,
                &event_payload,
            ],
        )
        .map_err(|_| journal_error())?;
    transaction.commit().map_err(|_| journal_error())?;

    receipt_for_operation(connection, context, message.operation_id)
}

fn receipt_for_operation(
    connection: &Connection,
    context: &Context,
    operation_id: &str,
) -> Result<Value, ErrorBody> {
    let row = connection
        .query_row(
            "SELECT o.operation_id, o.message_id, o.state, o.generation,
                    m.thread_id, m.parent_id, m.kind, m.recipient_agent_id, m.created_at
             FROM outbox o
             JOIN messages m ON m.channel_id = o.channel_id
                            AND m.message_id = o.message_id
             WHERE o.channel_id = ?1 AND o.sender_agent_id = ?2
               AND o.operation_id = ?3",
            params![&context.channel_id, &context.agent_id, operation_id],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, i64>(3)?,
                    row.get::<_, String>(4)?,
                    row.get::<_, Option<String>>(5)?,
                    row.get::<_, String>(6)?,
                    row.get::<_, Option<String>>(7)?,
                    row.get::<_, String>(8)?,
                ))
            },
        )
        .optional()
        .map_err(|_| journal_error())?
        .ok_or_else(unknown_receipt)?;
    if row.3 != context.generation {
        return Err(stale_generation());
    }
    Ok(json!({
        "operation_id": row.0,
        "message_id": row.1,
        "state": row.2,
        "generation": row.3,
        "thread_id": row.4,
        "parent_id": row.5,
        "kind": row.6,
        "recipient_id": row.7,
        "created_at": row.8,
    }))
}

fn recipient_id(
    connection: &Connection,
    context: &Context,
    recipient: &str,
) -> Result<String, ErrorBody> {
    let agent_id: Option<String> = connection
        .query_row(
            "SELECT agent_id FROM memberships
             WHERE channel_id = ?1 AND display_name = ?2",
            params![&context.channel_id, recipient],
            |row| row.get(0),
        )
        .optional()
        .map_err(|_| journal_error())?;
    match agent_id {
        Some(agent_id) if agent_id != context.agent_id => Ok(agent_id),
        _ => Err(unknown_recipient()),
    }
}

fn reject_unknown(fields: &Map<String, Value>, allowed: &[&str]) -> Result<(), ErrorBody> {
    if fields.keys().any(|key| !allowed.contains(&key.as_str())) {
        return Err(invalid_payload());
    }
    Ok(())
}

fn operation_id(fields: &Map<String, Value>) -> Result<String, ErrorBody> {
    operation_id_from(fields, "operation_id")
}

fn operation_id_from(fields: &Map<String, Value>, name: &str) -> Result<String, ErrorBody> {
    let value = string(fields, name)?;
    Uuid::parse_str(value)
        .map(|uuid| uuid.to_string())
        .map_err(|_| invalid_payload())
}

fn string<'a>(fields: &'a Map<String, Value>, name: &str) -> Result<&'a str, ErrorBody> {
    fields
        .get(name)
        .and_then(Value::as_str)
        .ok_or_else(invalid_payload)
}

fn optional_string<'a>(
    fields: &'a Map<String, Value>,
    name: &str,
) -> Result<Option<&'a str>, ErrorBody> {
    match fields.get(name) {
        None => Ok(None),
        Some(Value::String(value)) => Ok(Some(value)),
        Some(_) => Err(invalid_payload()),
    }
}

fn optional_bool(fields: &Map<String, Value>, name: &str) -> Result<Option<bool>, ErrorBody> {
    match fields.get(name) {
        None => Ok(None),
        Some(Value::Bool(value)) => Ok(Some(*value)),
        Some(_) => Err(invalid_payload()),
    }
}

fn bound_text(value: &str, limit: usize) -> Result<(), ErrorBody> {
    if value.len() > limit {
        return Err(message_too_large());
    }
    Ok(())
}

fn sha256(canonical: String) -> String {
    format!("{:x}", Sha256::digest(canonical.as_bytes()))
}

fn journal_error() -> ErrorBody {
    ErrorBody::new("journal_error", false, "The journal operation failed.")
}

fn invalid_payload() -> ErrorBody {
    ErrorBody::new(
        "invalid_payload",
        false,
        "The message payload is invalid or contains unsupported fields.",
    )
}

fn unknown_recipient() -> ErrorBody {
    ErrorBody::new(
        "unknown_recipient",
        false,
        "The recipient is not a member of this channel.",
    )
}

fn invalid_parent() -> ErrorBody {
    ErrorBody::new(
        "invalid_parent",
        false,
        "The parent must be an addressed question in this channel.",
    )
}

fn unknown_thread() -> ErrorBody {
    ErrorBody::new("unknown_thread", false, "The thread is not available.")
}

fn unknown_receipt() -> ErrorBody {
    ErrorBody::new(
        "unknown_receipt",
        false,
        "No receipt exists for this operation.",
    )
}

fn operation_conflict() -> ErrorBody {
    ErrorBody::new(
        "operation_conflict",
        false,
        "The operation ID was already used with different content.",
    )
}

fn stale_generation() -> ErrorBody {
    ErrorBody::new(
        "stale_generation",
        true,
        "The channel generation changed; refresh the context before retrying.",
    )
}

fn result_too_large() -> ErrorBody {
    ErrorBody::new(
        "result_too_large",
        false,
        "The result exceeds the local response limit.",
    )
}

fn message_too_large() -> ErrorBody {
    ErrorBody::new(
        "message_too_large",
        false,
        "The message body or subject exceeds the local limit.",
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fields(value: Value) -> Map<String, Value> {
        value.as_object().unwrap().clone()
    }

    #[test]
    fn rejects_unknown_and_override_fields() {
        let unknown = fields(json!({
            "operation_id": Uuid::new_v4().to_string(),
            "to": "owner",
            "kind": "question",
            "body": "hello",
            "agent": "owner",
        }));
        assert_eq!(
            reject_unknown(&unknown, SEND_FIELDS).unwrap_err().code,
            "invalid_payload"
        );

        let missing = fields(json!({"operation_id": "not-a-uuid", "body": "hello"}));
        assert_eq!(operation_id(&missing).unwrap_err().code, "invalid_payload");
    }

    #[test]
    fn bounds_message_text() {
        assert!(bound_text(&"x".repeat(MAX_BODY), MAX_BODY).is_ok());
        assert_eq!(
            bound_text(&"x".repeat(MAX_BODY + 1), MAX_BODY)
                .unwrap_err()
                .code,
            "message_too_large"
        );
    }

    #[test]
    fn orders_inbox_and_thread_by_event_sequence() {
        let mut journal = crate::journal::Journal::open_in_memory().unwrap();
        let channel =
            crate::bindings::create_channel(journal.connection_mut(), "cleanroom", "infra")
                .unwrap();
        let channel_id = channel["channel_id"].as_str().unwrap().to_owned();
        let infra_id = channel["agent_id"].as_str().unwrap().to_owned();
        let owner_id = "00000000-0000-4000-8000-0000000000aa".to_owned();
        let created_at = "2026-01-01T00:00:00.000Z";

        journal
            .connection()
            .execute(
                "INSERT INTO agents (agent_id, display_name, created_at)
                 VALUES (?1, 'owner', ?2)",
                params![&owner_id, created_at],
            )
            .unwrap();
        journal
            .connection()
            .execute(
                "INSERT INTO memberships (channel_id, agent_id, display_name, joined_at)
                 VALUES (?1, ?2, 'owner', ?3)",
                params![&channel_id, &owner_id, created_at],
            )
            .unwrap();

        let question = "00000000-0000-4000-8000-000000000fff";
        let answer = "00000000-0000-4000-8000-000000000000";
        let second = "00000000-0000-4000-8000-000000000001";
        let messages = [
            (question, question, None, &infra_id, &owner_id, "question"),
            (
                answer,
                question,
                Some(question),
                &owner_id,
                &infra_id,
                "answer",
            ),
            (second, second, None, &infra_id, &owner_id, "question"),
        ];
        for (message_id, thread_id, parent_id, sender, recipient, kind) in messages {
            journal
                .connection()
                .execute(
                    "INSERT INTO messages
                     (channel_id, message_id, thread_id, parent_id, sender_agent_id,
                      recipient_agent_id, kind, requires_response, subject, body, created_at)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 0, '', '', ?8)",
                    params![
                        &channel_id,
                        message_id,
                        thread_id,
                        parent_id,
                        sender,
                        recipient,
                        kind,
                        created_at,
                    ],
                )
                .unwrap();
        }
        for (sequence, message_id) in [(1, question), (2, answer), (3, second)] {
            journal
                .connection()
                .execute(
                    "INSERT INTO events
                     (channel_id, sequence, event_id, kind, actor_agent_id, generation,
                      created_at, payload)
                     VALUES (?1, ?2, ?3, 'message_published', ?4, 1, ?5, ?6)",
                    params![
                        &channel_id,
                        sequence,
                        format!("00000000-0000-4000-8000-00000000010{sequence}"),
                        &infra_id,
                        created_at,
                        json!({"message_id": message_id}).to_string(),
                    ],
                )
                .unwrap();
        }

        let context = Context {
            channel_id: channel_id.clone(),
            channel: "cleanroom".into(),
            generation: 1,
            agent_id: owner_id.clone(),
            agent: "owner".into(),
            binding: "cleanroom-owner".into(),
            desired: "running".into(),
            root: "/workspace".into(),
            profile: None,
            profile_id: None,
            remote_channel_id: None,
            organisation_id: None,
            connection: None,
        };

        let inbox = inbox(journal.connection(), &context).unwrap();
        assert_eq!(inbox["messages"][0]["message_id"].as_str(), Some(question));
        assert_eq!(inbox["messages"][1]["message_id"].as_str(), Some(second));

        let thread = thread(journal.connection(), &context, question).unwrap();
        assert_eq!(thread["messages"][0]["message_id"].as_str(), Some(question));
        assert_eq!(thread["messages"][1]["message_id"].as_str(), Some(answer));
    }
}
