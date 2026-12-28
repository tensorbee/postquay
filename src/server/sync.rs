//! Ordered catch-up reads: the exclusive events page and the fixed-head
//! snapshot (F-024).
//!
//! The events route returns events with `seq > after_seq`, clamped to the
//! caller's `visible_from_seq`, bounded by both `MAX_EVENT_PAGE` rows and
//! `MAX_PAGE_SERIALIZED_BYTES` of serialized event records (the escaped subject
//! and body included; the response envelope adds only a few hundred bytes). A `message_published` event carries the message joined from
//! server schema 006, including the immutable attribution snapshot. The
//! snapshot route pins one `snapshot_head` and returns messages up to that head
//! so a page boundary can never skip a message appended between pages; the
//! caller replays the tail through the events route from the same head.
//!
//! Both routes read the channel, the membership and the rows in one read
//! transaction so `head_seq`, `visible_from_seq` and the rows describe one
//! consistent snapshot.
//!
//! The retained floor is a server-state value that defaults to 1 and is
//! injected by unit tests. No retention exists before S08, so a real server
//! never returns `cursor_expired` yet.

use crate::server::context::AuthContext;
use crate::server::error::AuthError;
use crate::server::is_uuid;
use crate::server::membership::{self, ChannelEvent, MAX_EVENT_PAGE, MessageRecord};
use rusqlite::{Connection, params};
use serde_json::{Value, json};

/// The retained floor used by the running server until S08 implements
/// retention. Unit tests inject a higher value to exercise `cursor_expired`.
pub const DEFAULT_RETAINED_FROM_SEQ: i64 = 1;

/// The serialized budget for the event or message records in one page. It is
/// below the client's `MAX_PAGE_RESPONSE_BYTES` (1 MiB) even after escaping and
/// with the response envelope, and one maximal message (a 64 KiB body of control
/// characters escapes to about 384 KiB) is always included so a single message
/// can never wedge a channel.
pub const MAX_PAGE_SERIALIZED_BYTES: usize = 512 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EventsPage {
    pub events: Vec<ChannelEvent>,
    pub next_after_seq: i64,
    pub head_seq: i64,
    pub generation: i64,
    pub visible_from_seq: i64,
    pub has_more: bool,
    /// The channel's published retention revision (F-044). Defaults to 0 when
    /// no retention row exists.
    pub retention_revision: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SnapshotPage {
    pub channel_id: String,
    /// The channel's lifecycle phase (`open` or `archived`) at the pinned head.
    /// A device that rebuilds from a snapshot learns the archive without having
    /// seen the event (F-040).
    pub phase: String,
    pub generation: i64,
    pub snapshot_head: i64,
    pub visible_from_seq: i64,
    pub messages: Vec<MessageRecord>,
    pub next_after_seq: i64,
    pub has_more: bool,
    /// The channel's published retention revision (F-044).
    pub retention_revision: i64,
    /// The caller's agents here as ID, name and first event they may read. A
    /// rebuilding device skips the events that would tell it.
    pub own_agents: Vec<(String, String, i64)>,
}

/// The agents of one account that work in a channel.
fn own_agents(
    connection: &Connection,
    channel_id: &str,
    account_id: &str,
) -> Result<Vec<(String, String, i64)>, AuthError> {
    connection
        .prepare(
            "SELECT a.agent_id, n.name, m.visible_from_seq
             FROM channel_memberships m
             JOIN channel_agents a ON a.channel_id = m.channel_id AND a.agent_id = m.agent_id
             JOIN channel_agent_names n
                 ON n.channel_id = a.channel_id AND n.agent_id = a.agent_id
             WHERE m.channel_id = ?1 AND m.account_id = ?2 AND m.state = 'active'
               AND a.state = 'active' AND n.retired_at IS NULL
             ORDER BY n.name",
        )
        .and_then(|mut statement| {
            statement
                .query_map(params![channel_id, account_id], |row| {
                    Ok((row.get(0)?, row.get(1)?, row.get(2)?))
                })?
                .collect()
        })
        .map_err(|_| AuthError::Internal)
}

/// The published retention revision, or 0 when the channel predates schema 013
/// or has no retention row yet (F-044).
fn retention_revision(connection: &Connection, channel_id: &str) -> Result<i64, AuthError> {
    connection
        .query_row(
            "SELECT COALESCE(
                 (SELECT revision FROM channel_retention WHERE channel_id = ?1), 0)",
            params![channel_id],
            |row| row.get(0),
        )
        .map_err(|_| AuthError::Internal)
}

/// The JSON shape of one joined message. It is shared by the route and the
/// serialized-size bound so the two can never drift.
pub fn message_json(message: &MessageRecord, seq: Option<i64>) -> Value {
    let mut value = json!({
        "message_id": message.message_id,
        "thread_id": message.thread_id,
        "parent_id": message.parent_id,
        "sender_agent_id": message.sender_agent_id,
        "recipient_agent_id": message.recipient_agent_id,
        "sender": message.sender,
        "recipient": message.recipient,
        "kind": message.kind,
        "requires_response": message.requires_response,
        "subject": message.subject,
        "body": message.body,
        "created_at": message.created_at,
        "attribution": {
            "account_id": message.actor_account_id.as_deref().unwrap_or("unknown"),
            "device_id": message.actor_device_id.as_deref().unwrap_or("unknown"),
            "agent_id": message.actor_agent_id.as_deref().unwrap_or("unknown"),
            "session_id": message.actor_session_id.as_deref().unwrap_or("unknown"),
            "username": message.actor_username.as_deref().unwrap_or("unknown"),
            "hostname": message.actor_hostname.as_deref().unwrap_or("unknown"),
            "agent": message.actor_agent_name.as_deref().unwrap_or("unknown"),
        },
        "attachments": message
            .attachments
            .iter()
            .map(|attachment| {
                json!({
                    "file_id": attachment.index,
                    "blob_id": attachment.blob_id,
                    "name": attachment.name,
                    "size_bytes": attachment.size_bytes,
                    "sha256": attachment.sha256,
                    "verified": true,
                })
            })
            .collect::<Vec<_>>(),
    });
    if message.retired {
        // Content-free marker: IDs, kind, timestamps and attribution only.
        value["retired"] = json!(true);
    }
    if let Some(seq) = seq {
        value["seq"] = json!(seq);
    }
    value
}

/// The JSON shape of one event. It is shared by the route and the
/// serialized-size bound so the two can never drift.
pub fn event_json(event: &ChannelEvent) -> Value {
    let mut value = json!({
        "seq": event.seq,
        "event_id": event.event_id,
        "kind": event.kind,
        "payload": event.payload,
        "created_at": event.created_at,
        "attribution": {
            "account_id": event.actor_account_id.as_deref().unwrap_or("unknown"),
            "username": event.actor_username.as_deref().unwrap_or("unknown"),
            "hostname": event.actor_hostname.as_deref().unwrap_or("unknown"),
            "device_id": event.actor_device_id.as_deref().unwrap_or("unknown"),
            "agent_id": event.actor_agent_id.as_deref().unwrap_or("unknown"),
            "agent": event.actor_agent_name.as_deref().unwrap_or("unknown"),
            "session_id": event.actor_session_id.as_deref().unwrap_or("unknown"),
        },
    });
    if let Some(message) = &event.message {
        value["message"] = message_json(message, Some(event.seq));
    }
    value
}

fn serialized_len(value: &Value) -> usize {
    // A `serde_json::Value` built from JSON literals always serializes.
    serde_json::to_string(value)
        .map(|text| text.len())
        .unwrap_or(usize::MAX)
}

/// One ordered events page. `after_seq` is exclusive. A caller below the
/// retained floor gets `cursor_expired` with the floor and current head; no
/// row is returned and nothing is advanced.
pub fn events_page(
    connection: &Connection,
    context: &AuthContext,
    channel_id: &str,
    after_seq: i64,
    retained_from_seq: i64,
    thread_id: Option<&str>,
) -> Result<EventsPage, AuthError> {
    if !is_uuid(channel_id) || after_seq < 0 {
        return Err(if !is_uuid(channel_id) {
            AuthError::NotFound
        } else {
            AuthError::InvalidRequest
        });
    }
    let transaction = connection
        .unchecked_transaction()
        .map_err(|_| AuthError::Internal)?;
    let channel = membership::resolve_channel(&transaction, &context.org.org_id, channel_id)?
        .ok_or(AuthError::NotFound)?;
    let membership = membership::require_channel_member_read(&transaction, context, channel_id)?;
    if after_seq.saturating_add(1) < retained_from_seq {
        return Err(AuthError::CursorExpired {
            retained_from_seq,
            head_seq: channel.head_seq,
        });
    }
    let first = after_seq.saturating_add(1).max(membership.visible_from_seq);
    let floor = retained_from_seq.max(membership.visible_from_seq);
    if let Some(thread_id) = thread_id {
        if !is_uuid(thread_id) {
            return Err(AuthError::InvalidRequest);
        }
        // The thread filter must not bypass visibility or the retained floor: a
        // thread with no event at or above the floor has no accessible content.
        let exists: bool = transaction
            .query_row(
                "SELECT EXISTS(
                     SELECT 1 FROM events e
                     WHERE e.channel_id = ?1 AND e.seq >= ?2
                       AND json_extract(e.payload, '$.thread_id') = ?3
                 )",
                params![channel_id, floor, thread_id],
                |row| row.get(0),
            )
            .map_err(|_| AuthError::Internal)?;
        if !exists {
            return Err(AuthError::ContentUnavailable);
        }
        // A thread whose messages were all retired has no retrievable content;
        // an explicit retrieval answers 410 rather than a marker-only page
        // (F-045/F-046).
        let live: bool = transaction
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM messages
                               WHERE channel_id = ?1 AND thread_id = ?2)",
                params![channel_id, thread_id],
                |row| row.get(0),
            )
            .map_err(|_| AuthError::Internal)?;
        if !live {
            let retired: bool = transaction
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM message_retirements
                                   WHERE channel_id = ?1 AND thread_id = ?2)",
                    params![channel_id, thread_id],
                    |row| row.get(0),
                )
                .map_err(|_| AuthError::Internal)?;
            if retired {
                return Err(AuthError::ContentUnavailable);
            }
        }
    }
    let retention_revision = retention_revision(&transaction, channel_id)?;
    // SQLite finds a thread through `events_by_thread` only when the condition
    // is this one alone.
    let in_thread = match thread_id {
        Some(_) => "json_extract(e.payload, '$.thread_id') = ?3",
        None => "?3 IS NULL",
    };
    let mut events: Vec<ChannelEvent> = Vec::new();
    let mut serialized = 0usize;
    {
        let mut statement = transaction
            .prepare(&format!(
                "SELECT e.seq, e.event_id, e.kind, e.payload, e.created_at,
                        e.actor_account_id, e.actor_device_id, e.actor_agent_id,
                        e.actor_session_id, e.actor_username, e.actor_hostname,
                        e.actor_agent_name,
                        m.message_id, m.thread_id, m.parent_id, m.sender_agent_id,
                        m.recipient_agent_id, m.kind, m.requires_response, m.subject,
                        m.body, m.created_at,
                        (SELECT n.name FROM channel_agent_names n
                         WHERE n.channel_id = m.channel_id
                           AND n.agent_id = m.sender_agent_id AND n.retired_at IS NULL
                         LIMIT 1),
                        (SELECT n.name FROM channel_agent_names n
                         WHERE n.channel_id = m.channel_id
                           AND n.agent_id = m.recipient_agent_id
                         ORDER BY n.retired_at IS NOT NULL, n.retired_at DESC LIMIT 1),
                        r.message_id
                 FROM events e
                 LEFT JOIN messages m ON m.channel_id = e.channel_id
                                    AND e.kind = 'message_published'
                                    AND m.message_id = json_extract(e.payload, '$.message_id')
                 LEFT JOIN message_retirements r ON r.channel_id = e.channel_id
                                    AND e.kind = 'message_published'
                                    AND r.message_id = json_extract(e.payload, '$.message_id')
                 WHERE e.channel_id = ?1 AND e.seq >= ?2 AND {in_thread}
                 ORDER BY e.seq
                 LIMIT ?4"
            ))
            .map_err(|_| AuthError::Internal)?;
        let rows = statement
            .query_map(
                params![channel_id, first, thread_id, MAX_EVENT_PAGE as i64],
                event_row,
            )
            .map_err(|_| AuthError::Internal)?;
        for row in rows {
            let mut event = row.map_err(|_| AuthError::Internal)?;
            if let Some(message) = &mut event.message {
                message.attachments = crate::server::uploads::attachments_for_message(
                    &transaction,
                    channel_id,
                    &message.message_id,
                )?;
            }
            let bytes = serialized_len(&event_json(&event));
            // Always include at least one event, so one maximal message can
            // never produce a page the client refuses.
            if !events.is_empty() && serialized + bytes > MAX_PAGE_SERIALIZED_BYTES {
                break;
            }
            serialized += bytes;
            events.push(event);
        }
    }
    let last_seq = events.last().map(|event| event.seq).unwrap_or(after_seq);
    let has_more = if events.is_empty() {
        false
    } else {
        transaction
            .query_row(
                &format!(
                    "SELECT EXISTS(
                         SELECT 1 FROM events e
                         WHERE e.channel_id = ?1 AND e.seq > ?2 AND {in_thread}
                     )"
                ),
                params![channel_id, last_seq, thread_id],
                |row| row.get::<_, bool>(0),
            )
            .map_err(|_| AuthError::Internal)?
    };
    let page = EventsPage {
        next_after_seq: last_seq,
        head_seq: channel.head_seq,
        generation: channel.generation,
        visible_from_seq: membership.visible_from_seq,
        has_more,
        events,
        retention_revision,
    };
    transaction.commit().map_err(|_| AuthError::Internal)?;
    Ok(page)
}

/// One fixed-head snapshot page. Without `snapshot_head` the current head is
/// pinned in this read and returned; every later page must pass it back.
/// `after_seq` is exclusive and clamped to the retained floor and visibility.
#[allow(clippy::too_many_arguments)]
pub fn snapshot_page(
    connection: &Connection,
    context: &AuthContext,
    channel_id: &str,
    snapshot_head: Option<i64>,
    after_seq: i64,
    generation: Option<i64>,
    retained_from_seq: i64,
) -> Result<SnapshotPage, AuthError> {
    if !is_uuid(channel_id) || after_seq < 0 || snapshot_head.is_some_and(|head| head < 0) {
        return Err(if !is_uuid(channel_id) {
            AuthError::NotFound
        } else {
            AuthError::InvalidRequest
        });
    }
    let transaction = connection
        .unchecked_transaction()
        .map_err(|_| AuthError::Internal)?;
    let channel = membership::resolve_channel(&transaction, &context.org.org_id, channel_id)?
        .ok_or(AuthError::NotFound)?;
    let membership = membership::require_channel_member_read(&transaction, context, channel_id)?;
    if generation.is_some_and(|value| value != channel.generation) {
        return Err(AuthError::StaleGeneration);
    }
    let head = snapshot_head.unwrap_or(channel.head_seq);
    if head > channel.head_seq {
        return Err(AuthError::StaleGeneration);
    }
    let first = after_seq
        .saturating_add(1)
        .max(membership.visible_from_seq)
        .max(retained_from_seq);
    let retention_revision = retention_revision(&transaction, channel_id)?;
    let mut messages: Vec<MessageRecord> = Vec::new();
    let mut serialized = 0usize;
    {
        let mut statement = transaction
            .prepare(
                "SELECT e.seq, m.message_id, m.thread_id, m.parent_id,
                        m.sender_agent_id, m.recipient_agent_id, m.kind,
                        m.requires_response, m.subject, m.body, m.created_at,
                        (SELECT n.name FROM channel_agent_names n
                         WHERE n.channel_id = m.channel_id
                           AND n.agent_id = m.sender_agent_id AND n.retired_at IS NULL
                         LIMIT 1),
                        (SELECT n.name FROM channel_agent_names n
                         WHERE n.channel_id = m.channel_id
                           AND n.agent_id = m.recipient_agent_id
                         ORDER BY n.retired_at IS NOT NULL, n.retired_at DESC LIMIT 1),
                        e.payload, r.message_id,
                        e.actor_account_id, e.actor_device_id, e.actor_agent_id,
                        e.actor_session_id, e.actor_username, e.actor_hostname,
                        e.actor_agent_name, e.created_at
                 FROM events e
                 LEFT JOIN messages m ON m.channel_id = e.channel_id
                                    AND m.message_id = json_extract(e.payload, '$.message_id')
                 LEFT JOIN message_retirements r ON r.channel_id = e.channel_id
                                    AND r.message_id = json_extract(e.payload, '$.message_id')
                 WHERE e.channel_id = ?1 AND e.kind = 'message_published'
                   AND e.seq >= ?2 AND e.seq <= ?3
                 ORDER BY e.seq
                 LIMIT ?4",
            )
            .map_err(|_| AuthError::Internal)?;
        let rows = statement
            .query_map(
                params![channel_id, first, head, MAX_EVENT_PAGE as i64],
                |row| {
                    let present: Option<String> = row.get(1)?;
                    let retired: Option<String> = row.get(14)?;
                    let message = match present {
                        Some(message_id) => Some(MessageRecord {
                            seq: row.get(0)?,
                            message_id,
                            thread_id: row.get(2)?,
                            parent_id: row.get(3)?,
                            sender_agent_id: row.get(4)?,
                            recipient_agent_id: row.get(5)?,
                            kind: row.get(6)?,
                            requires_response: row.get::<_, Option<i64>>(7)?.unwrap_or(0) != 0,
                            subject: row.get(8)?,
                            body: row.get(9)?,
                            created_at: row.get(10)?,
                            sender: row
                                .get::<_, Option<String>>(11)?
                                .or(row.get(21)?)
                                .unwrap_or_else(|| "unknown".into()),
                            recipient: row.get(12)?,
                            actor_account_id: row.get(15)?,
                            actor_device_id: row.get(16)?,
                            actor_agent_id: row.get(17)?,
                            actor_session_id: row.get(18)?,
                            actor_username: row.get(19)?,
                            actor_hostname: row.get(20)?,
                            actor_agent_name: row.get(21)?,
                            attachments: Vec::new(),
                            retired: false,
                        }),
                        None => retired.map(|message_id| {
                            let payload: String = row.get(13).unwrap_or_default();
                            let value: Value =
                                serde_json::from_str(&payload).unwrap_or_else(|_| json!({}));
                            let text = |key: &str| {
                                value.get(key).and_then(Value::as_str).map(str::to_owned)
                            };
                            let kind = text("kind").unwrap_or_else(|| "status".to_owned());
                            MessageRecord {
                                seq: row.get(0).unwrap_or(0),
                                thread_id: text("thread_id").unwrap_or_else(|| message_id.clone()),
                                parent_id: text("parent_id"),
                                sender_agent_id: row
                                    .get::<_, Option<String>>(17)
                                    .ok()
                                    .flatten()
                                    .unwrap_or_else(|| "unknown".to_owned()),
                                recipient_agent_id: text("recipient"),
                                sender: row
                                    .get::<_, Option<String>>(21)
                                    .ok()
                                    .flatten()
                                    .unwrap_or_else(|| "unknown".into()),
                                recipient: None,
                                requires_response: kind == crate::threads::QUESTION,
                                kind,
                                subject: String::new(),
                                body: String::new(),
                                created_at: row.get(22).unwrap_or_default(),
                                message_id,
                                actor_account_id: row.get(15).ok(),
                                actor_device_id: row.get(16).ok(),
                                actor_agent_id: row.get(17).ok(),
                                actor_session_id: row.get(18).ok(),
                                actor_username: row.get(19).ok(),
                                actor_hostname: row.get(20).ok(),
                                actor_agent_name: row.get(21).ok(),
                                attachments: Vec::new(),
                                retired: true,
                            }
                        }),
                    };
                    Ok(message)
                },
            )
            .map_err(|_| AuthError::Internal)?;
        for row in rows {
            let Some(mut message) = row.map_err(|_| AuthError::Internal)? else {
                continue;
            };
            if !message.retired {
                message.attachments = crate::server::uploads::attachments_for_message(
                    &transaction,
                    channel_id,
                    &message.message_id,
                )?;
            }
            let bytes = serialized_len(&message_json(&message, Some(message.seq)));
            if !messages.is_empty() && serialized + bytes > MAX_PAGE_SERIALIZED_BYTES {
                break;
            }
            serialized += bytes;
            messages.push(message);
        }
    }
    let next_after_seq = messages
        .last()
        .map(|message| message.seq)
        .unwrap_or(after_seq);
    let has_more = if messages.is_empty() {
        false
    } else {
        transaction
            .query_row(
                "SELECT EXISTS(
                     SELECT 1 FROM events e
                     LEFT JOIN messages m ON m.channel_id = e.channel_id
                                        AND m.message_id = json_extract(e.payload, '$.message_id')
                     LEFT JOIN message_retirements r ON r.channel_id = e.channel_id
                                        AND r.message_id = json_extract(e.payload, '$.message_id')
                     WHERE e.channel_id = ?1 AND e.kind = 'message_published'
                       AND e.seq > ?2 AND e.seq <= ?3
                       AND (m.message_id IS NOT NULL OR r.message_id IS NOT NULL)
                 )",
                params![channel_id, next_after_seq, head],
                |row| row.get::<_, bool>(0),
            )
            .map_err(|_| AuthError::Internal)?
    };
    let page = SnapshotPage {
        channel_id: channel_id.to_owned(),
        phase: channel.phase,
        generation: channel.generation,
        snapshot_head: head,
        visible_from_seq: membership.visible_from_seq,
        messages,
        next_after_seq,
        has_more,
        retention_revision,
        own_agents: own_agents(&transaction, channel_id, &context.account_id)?,
    };
    transaction.commit().map_err(|_| AuthError::Internal)?;
    Ok(page)
}

fn event_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<ChannelEvent> {
    let actor_account_id: Option<String> = row.get(5)?;
    let actor_device_id: Option<String> = row.get(6)?;
    let actor_agent_id: Option<String> = row.get(7)?;
    let actor_session_id: Option<String> = row.get(8)?;
    let actor_username: Option<String> = row.get(9)?;
    let actor_hostname: Option<String> = row.get(10)?;
    let actor_agent_name: Option<String> = row.get(11)?;
    let message_id: Option<String> = row.get(12)?;
    let retired_message_id: Option<String> = row.get(24)?;
    let payload: String = row.get(3)?;
    let message = match message_id {
        Some(message_id) => Some(MessageRecord {
            seq: row.get(0)?,
            message_id,
            thread_id: row.get(13)?,
            parent_id: row.get(14)?,
            sender_agent_id: row.get(15)?,
            recipient_agent_id: row.get(16)?,
            kind: row.get(17)?,
            requires_response: row.get::<_, i64>(18)? != 0,
            subject: row.get(19)?,
            body: row.get(20)?,
            created_at: row.get(21)?,
            // An agent that left has no current name. The one it wrote under stays.
            sender: row
                .get::<_, Option<String>>(22)?
                .or_else(|| actor_agent_name.clone())
                .unwrap_or_else(|| "unknown".into()),
            recipient: row.get(23)?,
            actor_account_id: actor_account_id.clone(),
            actor_device_id: actor_device_id.clone(),
            actor_agent_id: actor_agent_id.clone(),
            actor_session_id: actor_session_id.clone(),
            actor_username: actor_username.clone(),
            actor_hostname: actor_hostname.clone(),
            actor_agent_name: actor_agent_name.clone(),
            attachments: Vec::new(),
            retired: false,
        }),
        None => retired_message_id
            .map(|message_id| retired_message(&payload, message_id, row, actor_agent_id.clone())),
    };
    Ok(ChannelEvent {
        seq: row.get(0)?,
        event_id: row.get(1)?,
        kind: row.get(2)?,
        payload,
        created_at: row.get(4)?,
        actor_account_id,
        actor_device_id,
        actor_agent_id,
        actor_session_id,
        actor_username,
        actor_hostname,
        actor_agent_name,
        message,
    })
}

/// A content-free record for a message retired by a trim. It is built from the
/// immutable `message_published` payload and the event's attribution snapshot,
/// so a page never carries an error or drops the sequence (S8-R8).
fn retired_message(
    payload: &str,
    message_id: String,
    row: &rusqlite::Row<'_>,
    actor_agent_id: Option<String>,
) -> MessageRecord {
    let value: Value = serde_json::from_str(payload).unwrap_or_else(|_| json!({}));
    let text = |key: &str| value.get(key).and_then(Value::as_str).map(str::to_owned);
    let kind = text("kind").unwrap_or_else(|| "status".to_owned());
    MessageRecord {
        seq: row.get(0).unwrap_or(0),
        thread_id: text("thread_id").unwrap_or_else(|| message_id.clone()),
        parent_id: text("parent_id"),
        sender_agent_id: actor_agent_id.unwrap_or_else(|| "unknown".to_owned()),
        recipient_agent_id: text("recipient"),
        sender: row
            .get::<_, Option<String>>(11)
            .ok()
            .flatten()
            .unwrap_or_else(|| "unknown".into()),
        recipient: None,
        requires_response: kind == crate::threads::QUESTION,
        kind,
        subject: String::new(),
        body: String::new(),
        created_at: row.get(4).unwrap_or_default(),
        message_id,
        actor_account_id: row.get(5).ok(),
        actor_device_id: row.get(6).ok(),
        actor_agent_id: row.get(7).ok(),
        actor_session_id: row.get(8).ok(),
        actor_username: row.get(9).ok(),
        actor_hostname: row.get(10).ok(),
        actor_agent_name: row.get(11).ok(),
        attachments: Vec::new(),
        retired: true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::Clock;
    use crate::server::context::{OrgContext, OrgKind, OrgRole};
    use crate::server::membership::{self, ChannelVisibility, CreateChannelInput, HistoryPolicy};
    use crate::server::test_support::{FixedClock, migrated_connection};
    use rusqlite::Connection;
    use uuid::Uuid;

    const ISSUER: &str = "https://id.example.test";

    fn fixture_context(connection: &Connection) -> AuthContext {
        let org_id = Uuid::new_v4().to_string();
        connection
            .execute(
                "INSERT INTO organisations (org_id, name, created_at)
                 VALUES (?1, 'Synthetic', '2026-01-01T00:00:00Z')",
                params![org_id],
            )
            .unwrap();
        let account_id = Uuid::new_v4().to_string();
        connection
            .execute(
                "INSERT INTO accounts
                 (account_id, issuer, subject, username, created_at, updated_at)
                 VALUES (?1, ?2, 'subject-admin', 'synthetic-user',
                         '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
                params![account_id, ISSUER],
            )
            .unwrap();
        let device_id = Uuid::new_v4().to_string();
        connection
            .execute(
                "INSERT INTO devices
                 (device_id, account_id, hostname_label, created_at, updated_at, last_seen_at)
                 VALUES (?1, ?2, 'host-admin', '2026-01-01T00:00:00Z',
                         '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
                params![device_id, account_id],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO org_memberships
                 (org_id, account_id, role, kind, state, created_at, updated_at)
                 VALUES (?1, ?2, 'admin', 'human', 'active',
                         '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
                params![org_id, account_id],
            )
            .unwrap();
        AuthContext {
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
        }
    }

    fn channel(
        connection: &mut Connection,
        context: &AuthContext,
        history: HistoryPolicy,
    ) -> (String, String) {
        let created = membership::create_channel(
            connection,
            context,
            &CreateChannelInput {
                join_existing: false,
                name: "infra".to_owned(),
                display_name: None,
                visibility: ChannelVisibility::Private,
                history_policy: history,
                agent_name: "infra".to_owned(),
                operation_id: None,
            },
            FixedClock::at(0).now(),
        )
        .expect("channel");
        (created.channel.channel_id, created.agent_id)
    }

    #[test]
    fn exclusive_boundary_and_next_after_seq() {
        let mut connection = migrated_connection();
        let context = fixture_context(&connection);
        let (channel_id, _) = channel(&mut connection, &context, HistoryPolicy::Full);
        let page = events_page(&connection, &context, &channel_id, 0, 1, None).unwrap();
        assert!(!page.events.is_empty());
        let first = page.events[0].seq;
        let page = events_page(&connection, &context, &channel_id, first, 1, None).unwrap();
        assert!(page.events.iter().all(|event| event.seq > first));
        assert_eq!(
            page.next_after_seq,
            page.events.last().map(|event| event.seq).unwrap_or(first)
        );
    }

    #[test]
    fn a_snapshot_names_the_agents_of_the_caller() {
        let mut connection = migrated_connection();
        let context = fixture_context(&connection);
        let (channel_id, agent_id) = channel(&mut connection, &context, HistoryPolicy::Full);
        let own = |connection: &Connection| {
            snapshot_page(connection, &context, &channel_id, None, 0, None, 1)
                .unwrap()
                .own_agents
        };
        let found = own(&connection);
        assert_eq!(found.len(), 1);
        assert_eq!((found[0].0.as_str(), found[0].2), (agent_id.as_str(), 1));
        let others = own_agents(&connection, &channel_id, "somebody else").unwrap();
        assert!(others.is_empty());
    }

    #[test]
    fn the_largest_cursor_is_simply_past_the_end() {
        let mut connection = migrated_connection();
        let context = fixture_context(&connection);
        let (channel_id, _) = channel(&mut connection, &context, HistoryPolicy::Full);
        let page = events_page(&connection, &context, &channel_id, i64::MAX, 1, None).unwrap();
        assert!(page.events.is_empty() && !page.has_more);
        let page =
            snapshot_page(&connection, &context, &channel_id, None, i64::MAX, None, 1).unwrap();
        assert!(page.messages.is_empty() && !page.has_more);
    }

    #[test]
    fn empty_page_keeps_the_caller_sequence() {
        let mut connection = migrated_connection();
        let context = fixture_context(&connection);
        let (channel_id, _) = channel(&mut connection, &context, HistoryPolicy::Full);
        let head = membership::resolve_channel(&connection, &context.org.org_id, &channel_id)
            .unwrap()
            .unwrap()
            .head_seq;
        let page = events_page(&connection, &context, &channel_id, head, 1, None).unwrap();
        assert!(page.events.is_empty());
        assert_eq!(page.next_after_seq, head);
        assert!(!page.has_more);
    }

    #[test]
    fn retained_floor_reports_cursor_expired() {
        let mut connection = migrated_connection();
        let context = fixture_context(&connection);
        let (channel_id, _) = channel(&mut connection, &context, HistoryPolicy::Full);
        let error = events_page(&connection, &context, &channel_id, 0, 2, None).unwrap_err();
        assert!(matches!(error, AuthError::CursorExpired { .. }));
        assert_eq!(error.code(), "cursor_expired");
    }

    #[test]
    fn snapshot_pins_the_head_across_pages() {
        let mut connection = migrated_connection();
        let context = fixture_context(&connection);
        let (channel_id, _) = channel(&mut connection, &context, HistoryPolicy::Full);
        let first = snapshot_page(&connection, &context, &channel_id, None, 0, None, 1).unwrap();
        let head = first.snapshot_head;
        let later = snapshot_page(
            &connection,
            &context,
            &channel_id,
            Some(head),
            first.next_after_seq,
            None,
            1,
        )
        .unwrap();
        assert_eq!(later.snapshot_head, head);
        assert!(later.messages.is_empty() || later.next_after_seq >= first.next_after_seq);
    }

    #[test]
    fn a_snapshot_reports_the_channel_lifecycle_phase() {
        // A device that rebuilds from a snapshot must learn the archived phase
        // without having seen the event (F-040).
        let mut connection = migrated_connection();
        let context = fixture_context(&connection);
        let (channel_id, _) = channel(&mut connection, &context, HistoryPolicy::Full);
        let page = snapshot_page(&connection, &context, &channel_id, None, 0, None, 1).unwrap();
        assert_eq!(page.phase, "open");
        connection
            .execute(
                "UPDATE channel_lifecycle SET phase = 'archived' WHERE channel_id = ?1",
                params![channel_id],
            )
            .unwrap();
        let page = snapshot_page(&connection, &context, &channel_id, None, 0, None, 1).unwrap();
        assert_eq!(page.phase, "archived");
    }

    fn insert_message_event(
        connection: &Connection,
        channel_id: &str,
        agent_id: &str,
        seq: i64,
        body: &str,
    ) -> String {
        let message_id = Uuid::new_v4().to_string();
        connection
            .execute(
                "INSERT INTO messages
                 (channel_id, message_id, thread_id, parent_id, sender_agent_id,
                  recipient_agent_id, kind, requires_response, subject, body, created_at)
                 VALUES (?1, ?2, ?2, NULL, ?3, NULL, 'question', 0, '', ?4,
                         '2026-01-01T00:00:00Z')",
                params![channel_id, message_id, agent_id, body],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO events
                 (channel_id, seq, event_id, kind, actor_account_id, actor_device_id,
                  actor_agent_id, actor_session_id, actor_username, actor_hostname,
                  actor_agent_name, payload, created_at)
                 VALUES (?1, ?2, ?3, 'message_published', 'account-peer', 'device-peer',
                         ?4, 'session-peer', 'peer-user', 'peer-host', 'builder', ?5,
                         '2026-01-01T00:00:00Z')",
                params![
                    channel_id,
                    seq,
                    Uuid::new_v4().to_string(),
                    agent_id,
                    json!({"message_id": message_id, "thread_id": message_id}).to_string()
                ],
            )
            .unwrap();
        connection
            .execute(
                "UPDATE channels SET head_seq = MAX(head_seq, ?2) WHERE channel_id = ?1",
                params![channel_id, seq],
            )
            .unwrap();
        message_id
    }

    fn page_serialized_len(page: &EventsPage) -> usize {
        page.events
            .iter()
            .map(|event| serialized_len(&event_json(event)))
            .sum()
    }

    #[test]
    fn the_optional_thread_filter_respects_visibility_and_the_uniform_refusal() {
        let mut connection = migrated_connection();
        let context = fixture_context(&connection);
        let (channel_id, agent_id) = channel(&mut connection, &context, HistoryPolicy::Full);
        let first = insert_message_event(&connection, &channel_id, &agent_id, 2, "first");
        let second = insert_message_event(&connection, &channel_id, &agent_id, 3, "second");

        let page = events_page(&connection, &context, &channel_id, 0, 1, Some(&first)).unwrap();
        assert_eq!(page.events.len(), 1);
        assert_eq!(page.events[0].seq, 2);
        assert!(!page.has_more, "the second thread is not in this page");
        assert_eq!(
            page.events[0]
                .message
                .as_ref()
                .map(|message| message.message_id.as_str()),
            Some(first.as_str())
        );

        // A thread that is not visible is the uniform content refusal, never an
        // empty page.
        connection
            .execute(
                "UPDATE channel_memberships SET visible_from_seq = 3 WHERE channel_id = ?1",
                params![channel_id],
            )
            .unwrap();
        assert_eq!(
            events_page(&connection, &context, &channel_id, 0, 1, Some(&first)).unwrap_err(),
            AuthError::ContentUnavailable
        );
        let page = events_page(&connection, &context, &channel_id, 0, 1, Some(&second)).unwrap();
        assert_eq!(page.events.len(), 1);

        // An unknown thread is content_unavailable, not not_found.
        assert_eq!(
            events_page(
                &connection,
                &context,
                &channel_id,
                0,
                1,
                Some(&Uuid::new_v4().to_string())
            )
            .unwrap_err(),
            AuthError::ContentUnavailable
        );
        // A malformed thread ID is an invalid request.
        assert_eq!(
            events_page(&connection, &context, &channel_id, 0, 1, Some("not-a-uuid")).unwrap_err(),
            AuthError::InvalidRequest
        );
    }

    /// The web application reads many old conversations of a busy channel at
    /// once, so each must cost the same however long the channel is.
    #[test]
    fn a_thread_is_read_without_the_rest_of_the_channel() {
        use std::sync::atomic::{AtomicI64, Ordering};
        let mut connection = migrated_connection();
        let context = fixture_context(&connection);
        let (channel_id, agent_id) = channel(&mut connection, &context, HistoryPolicy::Full);
        let transaction = connection.transaction().unwrap();
        let first = insert_message_event(&transaction, &channel_id, &agent_id, 2, "first");
        for seq in 3..5_000 {
            insert_message_event(&transaction, &channel_id, &agent_id, seq, "");
        }
        transaction.commit().unwrap();
        let steps = std::sync::Arc::new(AtomicI64::new(0));
        let counter = steps.clone();
        let count = move || {
            counter.fetch_add(100, Ordering::Relaxed);
            false
        };
        connection.progress_handler(100, Some(count)).unwrap();
        let page = events_page(&connection, &context, &channel_id, 0, 1, Some(&first)).unwrap();
        assert_eq!((page.events.len(), page.has_more), (1, false));
        let taken = steps.load(Ordering::Relaxed);
        assert!(taken < 2_000, "one thread took {taken} steps");
    }

    #[test]
    fn the_page_stops_below_the_serialized_byte_budget() {
        let mut connection = migrated_connection();
        let context = fixture_context(&connection);
        let (channel_id, agent_id) = channel(&mut connection, &context, HistoryPolicy::Full);
        let body = "x".repeat(65_536);
        for index in 0..10 {
            insert_message_event(&connection, &channel_id, &agent_id, 2 + index, &body);
        }
        let page = events_page(&connection, &context, &channel_id, 0, 1, None).unwrap();
        assert!(!page.events.is_empty());
        assert!(
            page_serialized_len(&page) <= MAX_PAGE_SERIALIZED_BYTES,
            "the serialized page stays inside the budget"
        );
        assert!(
            page.events.len() < 10,
            "ten 64 KiB bodies do not fit in one page"
        );
        assert!(page.has_more);
    }

    #[test]
    fn a_single_maximal_escaped_message_always_fits() {
        let mut connection = migrated_connection();
        let context = fixture_context(&connection);
        let (channel_id, agent_id) = channel(&mut connection, &context, HistoryPolicy::Full);
        // A control character escapes to six bytes in JSON, the worst case.
        let body = "\u{1}".repeat(65_536);
        insert_message_event(&connection, &channel_id, &agent_id, 2, &body);
        let page = events_page(&connection, &context, &channel_id, 0, 1, None).unwrap();
        let message = page
            .events
            .iter()
            .find(|event| event.message.is_some())
            .and_then(|event| event.message.as_ref())
            .expect("the maximal message is always included");
        assert!(
            page_serialized_len(&page) <= MAX_PAGE_SERIALIZED_BYTES,
            "the escaped maximal body fits the page budget"
        );
        assert_eq!(message.body.chars().count(), 65_536);
        assert!(!page.has_more);
    }

    #[test]
    fn visible_from_seq_clamps_the_first_sequence() {
        let mut connection = migrated_connection();
        let context = fixture_context(&connection);
        let (channel_id, agent_id) = channel(&mut connection, &context, HistoryPolicy::Full);
        for index in 0..4 {
            insert_message_event(&connection, &channel_id, &agent_id, 2 + index, "body");
        }
        connection
            .execute(
                "UPDATE channel_memberships SET visible_from_seq = 3 WHERE channel_id = ?1",
                params![channel_id],
            )
            .unwrap();
        let page = events_page(&connection, &context, &channel_id, 0, 1, None).unwrap();
        assert!(page.events.iter().all(|event| event.seq >= 3));
        assert_eq!(page.visible_from_seq, 3);
    }

    #[test]
    fn a_fixed_head_excludes_a_concurrently_appended_event() {
        let mut connection = migrated_connection();
        let context = fixture_context(&connection);
        let (channel_id, agent_id) = channel(&mut connection, &context, HistoryPolicy::Full);
        insert_message_event(&connection, &channel_id, &agent_id, 2, "first");
        let page = snapshot_page(&connection, &context, &channel_id, None, 0, None, 1).unwrap();
        let head = page.snapshot_head;
        assert_eq!(head, 2);
        insert_message_event(&connection, &channel_id, &agent_id, 3, "appended");
        let later =
            snapshot_page(&connection, &context, &channel_id, Some(head), 0, None, 1).unwrap();
        assert_eq!(later.snapshot_head, head);
        assert_eq!(
            later.messages.len(),
            1,
            "the appended message is above the pinned head"
        );
        assert!(!later.has_more);
    }

    #[test]
    fn snapshot_messages_carry_the_event_attribution() {
        let mut connection = migrated_connection();
        let context = fixture_context(&connection);
        let (channel_id, agent_id) = channel(&mut connection, &context, HistoryPolicy::Full);
        insert_message_event(&connection, &channel_id, &agent_id, 2, "hello");
        let page = snapshot_page(&connection, &context, &channel_id, None, 0, None, 1).unwrap();
        let message = &page.messages[0];
        assert_eq!(message.actor_account_id.as_deref(), Some("account-peer"));
        assert_eq!(message.actor_device_id.as_deref(), Some("device-peer"));
        assert_eq!(message.actor_username.as_deref(), Some("peer-user"));
        assert_eq!(message.actor_hostname.as_deref(), Some("peer-host"));
        assert_eq!(message.actor_session_id.as_deref(), Some("session-peer"));
        assert_ne!(
            message.actor_account_id.as_deref(),
            Some(context.account_id.as_str())
        );
    }

    #[test]
    fn stale_generation_is_a_conflict() {
        let mut connection = migrated_connection();
        let context = fixture_context(&connection);
        let (channel_id, _) = channel(&mut connection, &context, HistoryPolicy::Full);
        let error =
            snapshot_page(&connection, &context, &channel_id, None, 0, Some(9), 1).unwrap_err();
        assert_eq!(error, AuthError::StaleGeneration);
        assert_eq!(error.status().as_u16(), 409);
    }

    #[test]
    fn a_page_fails_when_its_files_cannot_be_read() {
        let mut connection = migrated_connection();
        let context = fixture_context(&connection);
        let (channel_id, agent_id) = channel(&mut connection, &context, HistoryPolicy::Full);
        insert_message_event(&connection, &channel_id, &agent_id, 2, "body");
        assert!(events_page(&connection, &context, &channel_id, 0, 1, None).is_ok());
        connection
            .execute_batch(
                "PRAGMA foreign_keys = OFF; ALTER TABLE message_attachments RENAME TO gone",
            )
            .expect("break the file list");
        let page = events_page(&connection, &context, &channel_id, 0, 1, None);
        assert_eq!(page.err(), Some(AuthError::Internal));
        let page = snapshot_page(&connection, &context, &channel_id, None, 0, None, 1);
        assert_eq!(page.err(), Some(AuthError::Internal));
    }
}
