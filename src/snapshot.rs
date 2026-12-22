//! Operator-only bounded snapshot of local channels, bindings and threads.
//!
//! The snapshot is read-only and carries immutable IDs so a terminal view can
//! keep its selection across refreshes. It never accepts a session capability:
//! agent identity is not mutable through this path. Large journals are not
//! rejected wholesale: the channel list stays available and each channel keeps
//! a bounded recent history with explicit truncation flags. The journal itself
//! is never modified.

use crate::domain::ErrorBody;
use crate::profiles::{self, ProfileRuntime};
use rusqlite::{Connection, params, params_from_iter};
use serde_json::{Value, json};
use std::collections::{BTreeSet, HashMap};

const MAX_CHANNELS: usize = 100;
const MAX_BINDINGS_PER_CHANNEL: usize = 10;
const MAX_ROOT_CHARS: usize = 256;
const MAX_MESSAGES_PER_CHANNEL: usize = 100;
const MAX_MESSAGE_BYTES: usize = 192 * 1024;
const MIN_CHANNEL_BUDGET: usize = 1024;
const MAX_CHANNEL_BUDGET: usize = 128 * 1024;
/// Leave room for the response envelope and request metadata.
const WIRE_RESERVE: usize = 16 * 1024;

pub fn snapshot(connection: &Connection, runtime: &ProfileRuntime) -> Result<Value, ErrorBody> {
    let channel_count: i64 = count(connection, "channels", None)?;
    let mut statement = connection
        .prepare(
            "SELECT c.channel_id, c.name, c.generation, c.desired_state,
                    c.observed_state, c.profile_id, p.name, c.remote_channel_id,
                    p.observed_state,
                    COALESCE((SELECT MIN(m.visible_from_seq) FROM memberships m
                              WHERE m.channel_id = c.channel_id), 1)
             FROM channels c
             LEFT JOIN profiles p ON p.profile_id = c.profile_id
             ORDER BY (c.profile_id IS NOT NULL), COALESCE(p.name, ''),
                      c.name, c.channel_id
             LIMIT ?1",
        )
        .map_err(|_| journal_error())?;
    let rows = statement
        .query_map(params![MAX_CHANNELS as i64], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, i64>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, String>(4)?,
                row.get::<_, Option<String>>(5)?,
                row.get::<_, Option<String>>(6)?,
                row.get::<_, Option<String>>(7)?,
                row.get::<_, Option<String>>(8)?,
                row.get::<_, i64>(9)?,
            ))
        })
        .map_err(|_| journal_error())?;
    let mut channel_rows = Vec::new();
    for row in rows {
        channel_rows.push(row.map_err(|_| journal_error())?);
    }
    drop(statement);

    let included = channel_rows.len();
    let budget =
        (MAX_MESSAGE_BYTES / included.max(1)).clamp(MIN_CHANNEL_BUDGET, MAX_CHANNEL_BUDGET);

    let mut channels = Vec::with_capacity(included);
    for (
        channel_id,
        name,
        generation,
        desired,
        observed,
        profile_id,
        profile,
        remote_channel_id,
        profile_observed,
        visible_from_seq,
    ) in channel_rows
    {
        let connection_label = match &profile_id {
            None => "local",
            Some(profile_id) => match runtime.by_id(profile_id) {
                Some(entry) => entry.connection(),
                None => {
                    profiles::connection_label(profile_observed.as_deref().unwrap_or("offline"))
                }
            },
        };
        let (bindings, binding_count, bindings_truncated) = bindings(connection, &channel_id)?;
        let threads = threads(connection, &channel_id, budget)?;
        channels.push(json!({
            "channel_id": channel_id,
            "name": name,
            "profile": profile,
            "profile_id": profile_id,
            "remote_channel_id": remote_channel_id,
            "connection": connection_label,
            "visible_from_seq": visible_from_seq,
            "generation": generation,
            "desired": desired,
            "observed": observed,
            "binding_count": binding_count,
            "bindings_truncated": bindings_truncated,
            "bindings": bindings,
            "thread_count": threads.thread_count,
            "message_count": threads.message_count,
            "truncated": threads.truncated,
            "threads": threads.threads,
        }));
    }

    let profiles =
        profiles::profile_values(connection, runtime, false).map_err(|_| journal_error())?;
    let mut value = json!({
        "channel_count": channel_count,
        "channels_truncated": channel_count as usize > included,
        "profiles": profiles,
        "channels": channels,
    });
    enforce_wire_budget(&mut value);
    Ok(value)
}

fn bindings(connection: &Connection, channel_id: &str) -> Result<(Value, usize, bool), ErrorBody> {
    let total: i64 = count(connection, "bindings", Some(channel_id))?;
    let mut statement = connection
        .prepare(
            "SELECT b.binding_id, m.display_name,
                    substr(b.canonical_root, 1, ?2),
                    length(b.canonical_root), b.enabled
             FROM bindings b
             JOIN memberships m ON m.channel_id = b.channel_id
                               AND m.agent_id = b.agent_id
             WHERE b.channel_id = ?1
             ORDER BY m.display_name, b.canonical_root, b.binding_id
             LIMIT ?3",
        )
        .map_err(|_| journal_error())?;
    let rows = statement
        .query_map(
            params![
                channel_id,
                MAX_ROOT_CHARS as i64,
                MAX_BINDINGS_PER_CHANNEL as i64
            ],
            |row| {
                let root_length: i64 = row.get(3)?;
                Ok(json!({
                    "binding_id": row.get::<_, String>(0)?,
                    "agent": row.get::<_, String>(1)?,
                    "root": row.get::<_, String>(2)?,
                    "root_truncated": root_length > MAX_ROOT_CHARS as i64,
                    "enabled": row.get::<_, i64>(4)? != 0,
                }))
            },
        )
        .map_err(|_| journal_error())?;
    let mut bindings = Vec::new();
    for row in rows {
        bindings.push(row.map_err(|_| journal_error())?);
    }
    let truncated = total as usize > bindings.len();
    Ok((Value::Array(bindings), total as usize, truncated))
}

struct MessageMeta {
    message_id: String,
    thread_id: String,
    parent_id: Option<String>,
    sender: String,
    recipient: Option<String>,
    kind: String,
    subject: String,
    created_at: String,
    requires_response: bool,
    body_bytes: usize,
}

struct Threads {
    threads: Value,
    thread_count: usize,
    message_count: usize,
    truncated: bool,
}

fn threads(connection: &Connection, channel_id: &str, budget: usize) -> Result<Threads, ErrorBody> {
    let message_count: i64 = count(connection, "messages", Some(channel_id))?;
    let thread_count: i64 = connection
        .query_row(
            "SELECT count(DISTINCT thread_id) FROM messages WHERE channel_id = ?1",
            params![channel_id],
            |row| row.get(0),
        )
        .map_err(|_| journal_error())?;

    let mut statement = connection
        .prepare(
            "SELECT m.message_id, m.thread_id, m.parent_id,
                    s.display_name, r.display_name, m.kind, m.subject, m.created_at,
                    m.requires_response, length(CAST(m.body AS BLOB))
             FROM messages m
             JOIN events e ON e.channel_id = m.channel_id
                         AND e.kind = 'message_published'
                         AND json_extract(e.payload, '$.message_id') = m.message_id
             JOIN memberships s ON s.channel_id = m.channel_id
                              AND s.agent_id = m.sender_agent_id
             LEFT JOIN memberships r ON r.channel_id = m.channel_id
                                    AND r.agent_id = m.recipient_agent_id
             WHERE m.channel_id = ?1
             ORDER BY e.sequence DESC
             LIMIT ?2",
        )
        .map_err(|_| journal_error())?;
    let rows = statement
        .query_map(
            params![channel_id, MAX_MESSAGES_PER_CHANNEL as i64],
            |row| {
                Ok(MessageMeta {
                    message_id: row.get(0)?,
                    thread_id: row.get(1)?,
                    parent_id: row.get(2)?,
                    sender: row.get(3)?,
                    recipient: row.get(4)?,
                    kind: row.get(5)?,
                    subject: row.get(6)?,
                    created_at: row.get(7)?,
                    requires_response: row.get::<_, i64>(8)? != 0,
                    body_bytes: row.get::<_, i64>(9)? as usize,
                })
            },
        )
        .map_err(|_| journal_error())?;
    let mut metadata = Vec::new();
    for row in rows {
        metadata.push(row.map_err(|_| journal_error())?);
    }
    drop(statement);

    let mut truncated = (message_count as usize) > metadata.len();
    let mut remaining = budget;
    let mut selected: Vec<(MessageMeta, usize)> = Vec::new();
    for meta in metadata {
        let overhead = meta.subject.len().saturating_add(512);
        if remaining <= overhead {
            truncated = true;
            break;
        }
        let available = remaining - overhead;
        let body_limit = meta.body_bytes.min(available);
        if meta.body_bytes > 0 && body_limit == 0 {
            truncated = true;
            break;
        }
        if body_limit < meta.body_bytes {
            truncated = true;
        }
        selected.push((meta, body_limit));
        remaining -= overhead + body_limit;
    }

    let bodies = bodies(connection, channel_id, &selected)?;
    let mut order: Vec<String> = Vec::new();
    let mut grouped: HashMap<String, Vec<Value>> = HashMap::new();
    let mut participants: HashMap<String, BTreeSet<String>> = HashMap::new();
    for (meta, body_limit) in &selected {
        let raw = bodies.get(&meta.message_id).cloned().unwrap_or_default();
        let (body, cut) = truncate_bytes(&raw, *body_limit);
        let body_truncated = cut || *body_limit < meta.body_bytes;
        if body_truncated {
            truncated = true;
        }
        if !grouped.contains_key(&meta.thread_id) {
            order.push(meta.thread_id.clone());
            participants.insert(meta.thread_id.clone(), BTreeSet::new());
        }
        let set = participants.get_mut(&meta.thread_id).expect("thread entry");
        set.insert(meta.sender.clone());
        if let Some(recipient) = &meta.recipient {
            set.insert(recipient.clone());
        }
        grouped
            .entry(meta.thread_id.clone())
            .or_default()
            .push(json!({
                "message_id": meta.message_id,
                "thread_id": meta.thread_id,
                "parent_id": meta.parent_id,
                "sender": meta.sender,
                "recipient": meta.recipient,
                "kind": meta.kind,
                "subject": meta.subject,
                "body": body,
                "body_truncated": body_truncated,
                "requires_response": meta.requires_response,
                "created_at": meta.created_at,
            }));
    }

    let totals = thread_totals(connection, channel_id, &order)?;
    let subjects = thread_subjects(connection, channel_id, &order)?;
    let mut threads = Vec::with_capacity(order.len());
    for thread_id in order {
        let mut messages = grouped.remove(&thread_id).unwrap_or_default();
        messages.reverse();
        let subject = subjects
            .get(&thread_id)
            .cloned()
            .or_else(|| {
                messages
                    .iter()
                    .find(|message| message.get("parent_id").is_some_and(Value::is_null))
                    .and_then(|message| message.get("subject"))
                    .and_then(Value::as_str)
                    .map(str::to_owned)
            })
            .unwrap_or_default();
        let participants = participants
            .remove(&thread_id)
            .unwrap_or_default()
            .into_iter()
            .collect::<Vec<_>>();
        threads.push(json!({
            "thread_id": thread_id,
            "subject": subject,
            "participants": participants,
            "message_count": totals.get(&thread_id).copied().unwrap_or(messages.len()),
            "messages": messages,
        }));
    }

    Ok(Threads {
        threads: Value::Array(threads),
        thread_count: thread_count as usize,
        message_count: message_count as usize,
        truncated,
    })
}

fn bodies(
    connection: &Connection,
    channel_id: &str,
    selected: &[(MessageMeta, usize)],
) -> Result<HashMap<String, String>, ErrorBody> {
    if selected.is_empty() {
        return Ok(HashMap::new());
    }
    let placeholders = vec!["?"; selected.len()].join(",");
    let sql = format!(
        "SELECT message_id, body FROM messages
         WHERE channel_id = ? AND message_id IN ({placeholders})"
    );
    let mut statement = connection.prepare(&sql).map_err(|_| journal_error())?;
    let mut values: Vec<&dyn rusqlite::ToSql> = vec![&channel_id];
    for (meta, _) in selected {
        values.push(&meta.message_id);
    }
    let rows = statement
        .query_map(params_from_iter(values), |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })
        .map_err(|_| journal_error())?;
    let mut bodies = HashMap::new();
    for row in rows {
        let (id, body) = row.map_err(|_| journal_error())?;
        bodies.insert(id, body);
    }
    Ok(bodies)
}

fn thread_totals(
    connection: &Connection,
    channel_id: &str,
    thread_ids: &[String],
) -> Result<HashMap<String, usize>, ErrorBody> {
    if thread_ids.is_empty() {
        return Ok(HashMap::new());
    }
    let placeholders = vec!["?"; thread_ids.len()].join(",");
    let sql = format!(
        "SELECT thread_id, count(*) FROM messages
         WHERE channel_id = ? AND thread_id IN ({placeholders})
         GROUP BY thread_id"
    );
    let mut statement = connection.prepare(&sql).map_err(|_| journal_error())?;
    let mut values: Vec<&dyn rusqlite::ToSql> = vec![&channel_id];
    for id in thread_ids {
        values.push(id);
    }
    let rows = statement
        .query_map(params_from_iter(values), |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)? as usize))
        })
        .map_err(|_| journal_error())?;
    let mut totals = HashMap::new();
    for row in rows {
        let (id, total) = row.map_err(|_| journal_error())?;
        totals.insert(id, total);
    }
    Ok(totals)
}

fn thread_subjects(
    connection: &Connection,
    channel_id: &str,
    thread_ids: &[String],
) -> Result<HashMap<String, String>, ErrorBody> {
    if thread_ids.is_empty() {
        return Ok(HashMap::new());
    }
    let placeholders = vec!["?"; thread_ids.len()].join(",");
    let sql = format!(
        "SELECT thread_id, subject FROM messages
         WHERE channel_id = ? AND message_id = thread_id AND thread_id IN ({placeholders})"
    );
    let mut statement = connection.prepare(&sql).map_err(|_| journal_error())?;
    let mut values: Vec<&dyn rusqlite::ToSql> = vec![&channel_id];
    for id in thread_ids {
        values.push(id);
    }
    let rows = statement
        .query_map(params_from_iter(values), |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })
        .map_err(|_| journal_error())?;
    let mut subjects = HashMap::new();
    for row in rows {
        let (id, subject) = row.map_err(|_| journal_error())?;
        subjects.insert(id, subject);
    }
    Ok(subjects)
}

fn truncate_bytes(text: &str, limit: usize) -> (String, bool) {
    let mut out = String::new();
    let mut used = 0;
    for character in text.chars() {
        let size = character.len_utf8();
        if used + size > limit {
            return (out, true);
        }
        out.push(character);
        used += size;
    }
    (out, false)
}

/// JSON escaping can multiply control characters sixfold. If the serialized
/// snapshot would exceed the IPC response limit, remove previews in stages and
/// mark them as truncated so the channel list remains available and truthful.
fn enforce_wire_budget(value: &mut Value) {
    let limit = crate::ipc::RESPONSE_LIMIT.saturating_sub(WIRE_RESERVE);
    if value.to_string().len() <= limit {
        return;
    }

    {
        let Some(channels) = value.get_mut("channels").and_then(Value::as_array_mut) else {
            return;
        };
        for channel in channels.iter_mut() {
            let mut changed = false;
            if let Some(threads) = channel.get_mut("threads").and_then(Value::as_array_mut) {
                for thread in threads.iter_mut() {
                    let Some(messages) = thread.get_mut("messages").and_then(Value::as_array_mut)
                    else {
                        continue;
                    };
                    for message in messages.iter_mut() {
                        let Some(object) = message.as_object_mut() else {
                            continue;
                        };
                        let has_body = object
                            .get("body")
                            .and_then(Value::as_str)
                            .is_some_and(|body| !body.is_empty());
                        if has_body {
                            object.insert("body".into(), Value::String(String::new()));
                            object.insert("body_truncated".into(), Value::Bool(true));
                            changed = true;
                        }
                    }
                }
            }
            if changed && let Some(object) = channel.as_object_mut() {
                object.insert("truncated".into(), Value::Bool(true));
            }
        }
    }
    if value.to_string().len() <= limit {
        return;
    }

    let Some(channels) = value.get_mut("channels").and_then(Value::as_array_mut) else {
        return;
    };
    for channel in channels.iter_mut() {
        let Some(bindings) = channel.get_mut("bindings").and_then(Value::as_array_mut) else {
            continue;
        };
        for binding in bindings.iter_mut() {
            let Some(object) = binding.as_object_mut() else {
                continue;
            };
            let has_root = object
                .get("root")
                .and_then(Value::as_str)
                .is_some_and(|root| !root.is_empty());
            if has_root {
                object.insert("root".into(), Value::String(String::new()));
                object.insert("root_truncated".into(), Value::Bool(true));
            }
        }
    }
    if value.to_string().len() <= limit {
        return;
    }

    // Drop thread previews but retain channel counts and the channel list.
    let Some(channels) = value.get_mut("channels").and_then(Value::as_array_mut) else {
        return;
    };
    for channel in channels.iter_mut() {
        let Some(object) = channel.as_object_mut() else {
            continue;
        };
        let had_threads = object
            .get("threads")
            .and_then(Value::as_array)
            .is_some_and(|threads| !threads.is_empty());
        if had_threads {
            object.insert("threads".into(), Value::Array(Vec::new()));
            object.insert("truncated".into(), Value::Bool(true));
        }
    }
}

fn count(connection: &Connection, table: &str, channel_id: Option<&str>) -> Result<i64, ErrorBody> {
    let sql = if channel_id.is_some() {
        format!("SELECT count(*) FROM {table} WHERE channel_id = ?1")
    } else {
        format!("SELECT count(*) FROM {table}")
    };
    match channel_id {
        Some(channel_id) => connection
            .query_row(&sql, params![channel_id], |row| row.get(0))
            .map_err(|_| journal_error()),
        None => connection
            .query_row(&sql, [], |row| row.get(0))
            .map_err(|_| journal_error()),
    }
}

fn journal_error() -> ErrorBody {
    ErrorBody::new("journal_error", false, "The journal could not be read.")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bindings;
    use crate::journal::Journal;
    use uuid::Uuid;

    #[test]
    fn reports_channels_without_inventing_threads() {
        let mut journal = Journal::open_in_memory().unwrap();
        bindings::create_channel(journal.connection_mut(), "cleanroom", "infra").unwrap();
        let value = snapshot(journal.connection(), &ProfileRuntime::empty()).unwrap();
        let channel = &value["channels"][0];
        assert_eq!(channel["name"].as_str(), Some("cleanroom"));
        assert_eq!(channel["generation"].as_i64(), Some(1));
        assert_eq!(value["channel_count"].as_u64(), Some(1));
        assert_eq!(value["channels_truncated"].as_bool(), Some(false));
        assert_eq!(channel["binding_count"].as_u64(), Some(0));
        assert_eq!(channel["thread_count"].as_u64(), Some(0));
        assert_eq!(channel["message_count"].as_u64(), Some(0));
        assert_eq!(channel["truncated"].as_bool(), Some(false));
        assert_eq!(channel["bindings"].as_array().unwrap().len(), 0);
        assert_eq!(channel["threads"].as_array().unwrap().len(), 0);
    }

    #[test]
    fn caps_channels_with_an_explicit_truncation_flag() {
        let journal = Journal::open_in_memory().unwrap();
        for index in 0..MAX_CHANNELS + 5 {
            journal
                .connection()
                .execute(
                    "INSERT INTO channels
                     (channel_id, generation, name, desired_state, observed_state,
                      policy_revision, created_at, updated_at)
                     VALUES (?1, 1, ?2, 'stopped', 'stopped', 0,
                             '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
                    params![Uuid::new_v4().to_string(), format!("channel-{index:03}")],
                )
                .unwrap();
        }
        let value = snapshot(journal.connection(), &ProfileRuntime::empty()).unwrap();
        assert_eq!(
            value["channel_count"].as_u64(),
            Some((MAX_CHANNELS + 5) as u64)
        );
        assert_eq!(value["channels_truncated"].as_bool(), Some(true));
        assert_eq!(value["channels"].as_array().unwrap().len(), MAX_CHANNELS);
    }

    fn insert_channel(connection: &Connection, name: &str) -> (String, String) {
        let channel_id = Uuid::new_v4().to_string();
        let agent_id = Uuid::new_v4().to_string();
        let timestamp = "2026-01-01T00:00:00Z";
        connection
            .execute(
                "INSERT INTO channels
                 (channel_id, generation, name, desired_state, observed_state,
                  policy_revision, created_at, updated_at)
                 VALUES (?1, 1, ?2, 'running', 'running', 0, ?3, ?3)",
                params![&channel_id, name, timestamp],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO agents (agent_id, display_name, created_at)
                 VALUES (?1, ?2, ?3)",
                params![&agent_id, format!("{name}-agent"), timestamp],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO memberships (channel_id, agent_id, display_name, joined_at)
                 VALUES (?1, ?2, ?3, ?4)",
                params![&channel_id, &agent_id, format!("{name}-agent"), timestamp],
            )
            .unwrap();
        (channel_id, agent_id)
    }

    fn insert_binding(connection: &Connection, channel_id: &str, agent_id: &str, root: &str) {
        connection
            .execute(
                "INSERT INTO bindings
                 (binding_id, channel_id, agent_id, canonical_root, enabled, created_at)
                 VALUES (?1, ?2, ?3, ?4, 1, '2026-01-01T00:00:00Z')",
                params![Uuid::new_v4().to_string(), channel_id, agent_id, root],
            )
            .unwrap();
    }

    fn insert_message(
        connection: &Connection,
        channel_id: &str,
        agent_id: &str,
        sequence: i64,
        subject: &str,
        body: &str,
    ) {
        let message_id = Uuid::new_v4().to_string();
        connection
            .execute(
                "INSERT INTO messages
                 (channel_id, message_id, thread_id, parent_id, sender_agent_id,
                  recipient_agent_id, kind, requires_response, subject, body, created_at)
                 VALUES (?1, ?2, ?2, NULL, ?3, NULL, 'question', 0, ?4, ?5,
                         '2026-01-01T00:00:00Z')",
                params![channel_id, &message_id, agent_id, subject, body],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO events
                 (channel_id, sequence, event_id, kind, actor_agent_id, generation,
                  created_at, payload)
                 VALUES (?1, ?2, ?3, 'message_published', ?4, 1,
                         '2026-01-01T00:00:00Z', ?5)",
                params![
                    channel_id,
                    sequence,
                    Uuid::new_v4().to_string(),
                    agent_id,
                    serde_json::json!({"message_id": message_id}).to_string()
                ],
            )
            .unwrap();
    }

    #[test]
    fn exactly_one_hundred_short_messages_are_not_truncated() {
        let journal = Journal::open_in_memory().unwrap();
        let (channel_id, agent_id) = insert_channel(journal.connection(), "short");
        for index in 0..MAX_MESSAGES_PER_CHANNEL {
            insert_message(
                journal.connection(),
                &channel_id,
                &agent_id,
                (index + 1) as i64,
                &format!("subject-{index:03}"),
                "short body",
            );
        }
        let value = snapshot(journal.connection(), &ProfileRuntime::empty()).unwrap();
        let channel = &value["channels"][0];
        assert_eq!(
            channel["message_count"].as_u64(),
            Some(MAX_MESSAGES_PER_CHANNEL as u64)
        );
        assert_eq!(channel["truncated"].as_bool(), Some(false));
        let included: usize = channel["threads"]
            .as_array()
            .unwrap()
            .iter()
            .map(|thread| thread["messages"].as_array().unwrap().len())
            .sum();
        assert_eq!(included, MAX_MESSAGES_PER_CHANNEL);
    }

    #[test]
    fn escaped_bodies_fall_back_below_the_response_limit() {
        let journal = Journal::open_in_memory().unwrap();
        let control = "\u{0001}".repeat(65_536);
        for index in 0..3 {
            let (channel_id, agent_id) =
                insert_channel(journal.connection(), &format!("escaped-{index}"));
            insert_message(
                journal.connection(),
                &channel_id,
                &agent_id,
                1,
                "control",
                &control,
            );
        }
        let value = snapshot(journal.connection(), &ProfileRuntime::empty()).unwrap();
        assert!(value.to_string().len() < crate::ipc::RESPONSE_LIMIT);
        let channels = value["channels"].as_array().unwrap();
        assert_eq!(channels.len(), 3);
        for channel in channels {
            let messages = channel["threads"].as_array().unwrap()[0]["messages"]
                .as_array()
                .unwrap();
            assert_eq!(messages[0]["body"].as_str(), Some(""));
            assert_eq!(messages[0]["body_truncated"].as_bool(), Some(true));
            assert_eq!(channel["truncated"].as_bool(), Some(true));
        }
    }

    #[test]
    fn escaped_subjects_fall_back_to_channel_counts() {
        let journal = Journal::open_in_memory().unwrap();
        let subject = "\u{0001}".repeat(512);
        for index in 0..2 {
            let (channel_id, agent_id) =
                insert_channel(journal.connection(), &format!("subjects-{index}"));
            for message in 0..95 {
                insert_message(
                    journal.connection(),
                    &channel_id,
                    &agent_id,
                    (message + 1) as i64,
                    &subject,
                    "x",
                );
            }
        }
        let value = snapshot(journal.connection(), &ProfileRuntime::empty()).unwrap();
        assert!(value.to_string().len() < crate::ipc::RESPONSE_LIMIT);
        let channels = value["channels"].as_array().unwrap();
        assert_eq!(channels.len(), 2);
        for channel in channels {
            assert_eq!(channel["message_count"].as_u64(), Some(95));
            assert_eq!(channel["thread_count"].as_u64(), Some(95));
            assert_eq!(channel["truncated"].as_bool(), Some(true));
            assert_eq!(channel["threads"].as_array().unwrap().len(), 0);
        }
    }

    #[test]
    fn long_binding_roots_fall_back_without_dropping_channels() {
        let journal = Journal::open_in_memory().unwrap();
        let root = "\u{0001}".repeat(512);
        for index in 0..MAX_CHANNELS {
            let (channel_id, agent_id) =
                insert_channel(journal.connection(), &format!("roots-{index:03}"));
            for _ in 0..MAX_BINDINGS_PER_CHANNEL {
                insert_binding(journal.connection(), &channel_id, &agent_id, &root);
            }
        }
        let value = snapshot(journal.connection(), &ProfileRuntime::empty()).unwrap();
        assert!(value.to_string().len() < crate::ipc::RESPONSE_LIMIT);
        let channels = value["channels"].as_array().unwrap();
        assert_eq!(channels.len(), MAX_CHANNELS);
        for channel in channels {
            let bindings = channel["bindings"].as_array().unwrap();
            assert_eq!(bindings.len(), MAX_BINDINGS_PER_CHANNEL);
            for binding in bindings {
                assert_eq!(binding["root"].as_str(), Some(""));
                assert_eq!(binding["root_truncated"].as_bool(), Some(true));
            }
        }
    }
}
