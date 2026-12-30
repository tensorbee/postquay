//! F-070 local task journal. The service supplies a validated session grant.
use crate::domain::ErrorBody;
use crate::session::Grant;
use rusqlite::{Connection, OptionalExtension, params};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use uuid::Uuid;

pub const MAX_BYTES: usize = 8 * 1024;
pub const PAGE_SIZE: usize = 16;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Create {
    operation_id: String,
    title: String,
    goal: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Append {
    operation_id: String,
    task_id: String,
    kind: String,
    text: String,
}

struct Write<'a> {
    operation_id: &'a str,
    task_id: Option<String>,
    kind: &'a str,
    body: &'a str,
    title: Option<&'a str>,
}

fn id(value: &str) -> Result<String, ErrorBody> {
    Uuid::parse_str(value)
        .map(|id| id.to_string())
        .map_err(|_| ErrorBody::invalid_payload())
}

fn not_found() -> ErrorBody {
    ErrorBody::new(
        "not_found",
        false,
        "This task is unavailable in the bound project.",
    )
}

fn journal_error(_: rusqlite::Error) -> ErrorBody {
    crate::bindings::journal_error()
}

pub fn create(db: &mut Connection, grant: &Grant, input: Create) -> Result<Value, ErrorBody> {
    if input.title.trim().is_empty()
        || input.title.len() > 256
        || input.title.chars().any(char::is_control)
        || input.goal.trim().is_empty()
        || input.title.len() + input.goal.len() > MAX_BYTES
    {
        return Err(ErrorBody::invalid_payload());
    }
    write(
        db,
        grant,
        Write {
            operation_id: &input.operation_id,
            task_id: None,
            kind: "created",
            body: &input.goal,
            title: Some(&input.title),
        },
    )
}

pub fn append(db: &mut Connection, grant: &Grant, input: Append) -> Result<Value, ErrorBody> {
    if !matches!(
        input.kind.as_str(),
        "decision" | "progress" | "blocker" | "check"
    ) || input.text.trim().is_empty()
        || input.text.len() > MAX_BYTES
    {
        return Err(ErrorBody::invalid_payload());
    }
    write(
        db,
        grant,
        Write {
            operation_id: &input.operation_id,
            task_id: Some(id(&input.task_id)?),
            kind: &input.kind,
            body: &input.text,
            title: None,
        },
    )
}

fn write(db: &mut Connection, grant: &Grant, input: Write<'_>) -> Result<Value, ErrorBody> {
    let operation_id = id(input.operation_id)?;
    let hash_input = json!([input.task_id, input.kind, input.title, input.body]);
    let digest = format!("{:x}", Sha256::digest(hash_input.to_string()));
    let tx = db.transaction().map_err(journal_error)?;
    let existing = tx
        .query_row(
            "SELECT payload_digest, author_agent_id, task_id, event_id, sequence, saved_at
         FROM task_events WHERE channel_id = ?1 AND operation_id = ?2",
            params![grant.channel_id, operation_id],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, i64>(4)?,
                    row.get::<_, String>(5)?,
                ))
            },
        )
        .optional()
        .map_err(journal_error)?;
    if let Some((previous, author, task, event, sequence, saved_at)) = existing {
        if previous != digest || author != grant.agent_id {
            return Err(ErrorBody::new(
                "operation_conflict",
                false,
                "This task operation ID is already in use.",
            ));
        }
        return Ok(json!({
            "task_id": task, "event_id": event, "operation_id": operation_id,
            "sequence": sequence, "saved_at": saved_at,
        }));
    }
    let task_id = match (input.task_id, input.title) {
        (Some(task), _) => {
            let exists: bool = tx
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM tasks WHERE channel_id = ?1 AND task_id = ?2)",
                    params![grant.channel_id, task],
                    |row| row.get(0),
                )
                .map_err(journal_error)?;
            if !exists {
                return Err(not_found());
            }
            task
        }
        (None, Some(title)) => {
            let task = Uuid::new_v4().to_string();
            tx.execute(
                "INSERT INTO tasks (channel_id, task_id, title, goal) VALUES (?1, ?2, ?3, ?4)",
                params![grant.channel_id, task, title, input.body],
            )
            .map_err(journal_error)?;
            task
        }
        (None, None) => return Err(ErrorBody::invalid_payload()),
    };
    let event_id = Uuid::new_v4().to_string();
    let saved_at = crate::server::events::rfc3339_utc(std::time::SystemTime::now());
    tx.execute(
        "INSERT INTO task_events (
            channel_id, task_id, event_id, operation_id, payload_digest, kind, body,
            author_agent_id, author_agent, author_session_id, binding_id, saved_at
        ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
        params![
            grant.channel_id,
            task_id,
            event_id,
            operation_id,
            digest,
            input.kind,
            input.body,
            grant.agent_id,
            grant.agent,
            grant.session_id,
            grant.binding_id,
            saved_at,
        ],
    )
    .map_err(journal_error)?;
    let sequence = tx.last_insert_rowid();
    tx.commit().map_err(journal_error)?;
    Ok(json!({
        "task_id": task_id, "event_id": event_id, "operation_id": operation_id,
        "sequence": sequence, "saved_at": saved_at,
    }))
}

pub fn resume(
    db: &Connection,
    grant: &Grant,
    task_id: &str,
    before: Option<i64>,
) -> Result<Value, ErrorBody> {
    let task_id = id(task_id)?;
    let (title, goal, revision) = db
        .query_row(
            "SELECT title, goal, brief_revision FROM tasks WHERE channel_id = ?1 AND task_id = ?2",
            params![grant.channel_id, task_id],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, i64>(2)?,
                ))
            },
        )
        .optional()
        .map_err(journal_error)?
        .ok_or_else(not_found)?;
    let mut statement = db
        .prepare(
            "SELECT sequence, event_id, kind, body, saved_at, author_agent_id, author_agent,
                author_session_id, binding_id
         FROM task_events
         WHERE channel_id = ?1 AND task_id = ?2 AND sequence < ?3
         ORDER BY sequence DESC LIMIT ?4",
        )
        .map_err(journal_error)?;
    let mut events = statement
        .query_map(
            params![
                grant.channel_id,
                task_id,
                before.unwrap_or(i64::MAX),
                PAGE_SIZE as i64 + 1
            ],
            |row| {
                Ok(json!({
                    "sequence": row.get::<_, i64>(0)?,
                    "event_id": row.get::<_, String>(1)?,
                    "kind": row.get::<_, String>(2)?,
                    "text": row.get::<_, String>(3)?,
                    "saved_at": row.get::<_, String>(4)?,
                    "author": {
                        "agent_id": row.get::<_, String>(5)?,
                        "agent": row.get::<_, String>(6)?,
                        "session_id": row.get::<_, String>(7)?,
                        "binding_id": row.get::<_, String>(8)?,
                    }
                }))
            },
        )
        .map_err(journal_error)?
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(journal_error)?;
    let next_before = (events.len() > PAGE_SIZE).then(|| events[PAGE_SIZE - 1]["sequence"].clone());
    events.truncate(PAGE_SIZE);
    Ok(json!({
        "task_id": task_id, "brief": {"title": title, "goal": goal, "revision": revision},
        "events": events, "next_before": next_before, "sync_state": "local_only",
    }))
}
