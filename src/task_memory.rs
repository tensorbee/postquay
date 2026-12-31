//! F-070 local task journal. The service supplies a validated session grant.
use crate::domain::ErrorBody;
use crate::session::Grant;
use crate::task_lifecycle;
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

#[derive(Clone, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Append {
    pub(crate) operation_id: String,
    pub(crate) task_id: String,
    pub(crate) kind: String,
    pub(crate) text: String,
    base_commit: Option<String>,
    checkout_dirty: Option<bool>,
    #[serde(default)]
    references: Vec<String>,
}

pub struct Actor<'a> {
    pub channel_id: &'a str,
    pub agent_id: &'a str,
    pub name: &'a str,
    pub session_id: &'a str,
    pub binding_id: &'a str,
}

impl<'a> From<&'a Grant> for Actor<'a> {
    fn from(grant: &'a Grant) -> Self {
        Self {
            channel_id: &grant.channel_id,
            agent_id: &grant.agent_id,
            name: &grant.agent,
            session_id: &grant.session_id,
            binding_id: &grant.binding_id,
        }
    }
}

struct Write<'a> {
    operation_id: &'a str,
    task_id: Option<String>,
    kind: &'a str,
    body: &'a str,
    title: Option<&'a str>,
    base_commit: Option<&'a str>,
    checkout_dirty: Option<bool>,
    references: &'a [String],
}

pub(crate) fn valid_commit(value: &str) -> bool {
    (value.len() == 40 || value.len() == 64) && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

pub(crate) fn valid_reference(value: &str) -> bool {
    value.len() <= 1024
        && !value.contains(['\\', ':'])
        && !value.chars().any(char::is_control)
        && value
            .split('/')
            .all(|part| !matches!(part, "" | "." | ".."))
}

pub(crate) fn id(value: &str) -> Result<String, ErrorBody> {
    Uuid::parse_str(value)
        .map(|id| id.to_string())
        .map_err(|_| ErrorBody::invalid_payload())
}

fn journal_error(_: rusqlite::Error) -> ErrorBody {
    crate::bindings::journal_error()
}

fn valid_brief(title: &str, goal: &str) -> bool {
    !title.trim().is_empty()
        && title.len() <= 256
        && !title.chars().any(char::is_control)
        && !goal.trim().is_empty()
        && title.len() + goal.len() <= MAX_BYTES
}

pub fn create(db: &mut Connection, actor: Actor<'_>, input: Create) -> Result<Value, ErrorBody> {
    if !valid_brief(&input.title, &input.goal) {
        return Err(ErrorBody::invalid_payload());
    }
    write(
        db,
        actor,
        Write {
            operation_id: &input.operation_id,
            task_id: None,
            kind: "created",
            body: &input.goal,
            title: Some(&input.title),
            base_commit: None,
            checkout_dirty: None,
            references: &[],
        },
    )
}

impl Append {
    pub(crate) fn validate(&self) -> Result<(), ErrorBody> {
        if !matches!(
            self.kind.as_str(),
            "decision" | "progress" | "blocker" | "check"
        ) || self.text.trim().is_empty()
            || self.references.len() > 16
            || self.text.len() + self.references.iter().map(String::len).sum::<usize>() > MAX_BYTES
            || self
                .base_commit
                .as_ref()
                .is_some_and(|head| !valid_commit(head))
            || self.references.iter().any(|path| !valid_reference(path))
        {
            return Err(ErrorBody::invalid_payload());
        }
        Ok(())
    }
}

pub fn append(db: &mut Connection, grant: &Grant, input: Append) -> Result<Value, ErrorBody> {
    input.validate()?;
    write(
        db,
        grant.into(),
        Write {
            operation_id: &input.operation_id,
            task_id: Some(id(&input.task_id)?),
            kind: &input.kind,
            body: &input.text,
            title: None,
            base_commit: input.base_commit.as_deref(),
            checkout_dirty: input.checkout_dirty,
            references: &input.references,
        },
    )
}

fn write(db: &mut Connection, actor: Actor<'_>, input: Write<'_>) -> Result<Value, ErrorBody> {
    let operation_id = id(input.operation_id)?;
    let mut hash_input = json!([input.task_id, input.kind, input.title, input.body]);
    if input.base_commit.is_some() || input.checkout_dirty.is_some() || !input.references.is_empty()
    {
        hash_input.as_array_mut().expect("operation shape").extend([
            json!(input.base_commit),
            json!(input.checkout_dirty),
            json!(input.references),
        ]);
    }
    let digest = format!("{:x}", Sha256::digest(hash_input.to_string()));
    let tx = db.transaction().map_err(journal_error)?;
    task_lifecycle::operation_removed(&tx, actor.channel_id, &operation_id)?;
    let existing = tx
        .query_row(
            "SELECT payload_digest, author_agent_id, task_id, event_id, sequence, saved_at
         FROM task_events WHERE channel_id = ?1 AND operation_id = ?2",
            params![actor.channel_id, operation_id],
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
        if previous != digest || author != actor.agent_id {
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
    let used: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM task_brief_edits WHERE channel_id = ?1 AND operation_id = ?2)",
        params![actor.channel_id, operation_id], |row| row.get(0),
    ).map_err(journal_error)?;
    if used {
        return Err(conflict());
    }
    let task_id = match (input.task_id, input.title) {
        (Some(task), _) => {
            task_lifecycle::require_writable(&tx, actor.channel_id, &task)?;
            task
        }
        (None, Some(title)) => {
            let task = Uuid::new_v4().to_string();
            tx.execute(
                "INSERT INTO tasks (channel_id, task_id, title, goal) VALUES (?1, ?2, ?3, ?4)",
                params![actor.channel_id, task, title, input.body],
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
            author_agent_id, author_agent, author_session_id, binding_id, saved_at,
            base_commit, checkout_dirty, path_references
        ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15)",
        params![
            actor.channel_id,
            task_id,
            event_id,
            operation_id,
            digest,
            input.kind,
            input.body,
            actor.agent_id,
            actor.name,
            actor.session_id,
            actor.binding_id,
            saved_at,
            input.base_commit,
            input.checkout_dirty,
            json!(input.references).to_string(),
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

pub(crate) fn require_task(
    db: &Connection,
    channel_id: &str,
    task_id: &str,
) -> Result<String, ErrorBody> {
    let task_id = id(task_id)?;
    task_lifecycle::require_writable(db, channel_id, &task_id)?;
    Ok(task_id)
}

pub fn resume(
    db: &Connection,
    channel_id: &str,
    task_id: &str,
    before: Option<i64>,
) -> Result<Value, ErrorBody> {
    let task_id = id(task_id)?;
    let header = db
        .query_row(
            "SELECT title, goal, brief_revision, archived, archive_revision
             FROM tasks WHERE channel_id = ?1 AND task_id = ?2",
            params![channel_id, task_id],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, i64>(2)?,
                    row.get::<_, bool>(3)?,
                    row.get::<_, i64>(4)?,
                ))
            },
        )
        .optional()
        .map_err(journal_error)?;
    let Some((title, goal, revision, archived, archive_revision)) = header else {
        return Err(task_lifecycle::unavailable(db, channel_id, &task_id)?);
    };
    let mut statement = db
        .prepare(
            "SELECT sequence, event_id, kind, body, saved_at, author_agent_id, author_agent,
                author_session_id, binding_id, base_commit, checkout_dirty, path_references
         FROM task_events
         WHERE channel_id = ?1 AND task_id = ?2 AND sequence < ?3
         ORDER BY sequence DESC LIMIT ?4",
        )
        .map_err(journal_error)?;
    let mut events = statement
        .query_map(
            params![
                channel_id,
                task_id,
                before.unwrap_or(i64::MAX),
                PAGE_SIZE as i64 + 1
            ],
            |row| {
                let references: String = row.get(11)?;
                let references: Vec<String> =
                    serde_json::from_str(&references).map_err(|cause| {
                        rusqlite::Error::FromSqlConversionFailure(
                            11,
                            rusqlite::types::Type::Text,
                            Box::new(cause),
                        )
                    })?;
                Ok(json!({
                    "base_commit": row.get::<_, Option<String>>(9)?,
                    "checkout_dirty": row.get::<_, Option<bool>>(10)?,
                    "references": references,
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
    let proposals = recent_proposals(db, channel_id, &task_id)?;
    let publication = crate::task_publication::state(db, channel_id, &task_id)?;
    let sync_state = publication
        .as_ref()
        .and_then(|value| value["state"].as_str())
        .unwrap_or("local_only");
    Ok(json!({
        "task_id": task_id, "brief": {"title": title, "goal": goal, "revision": revision},
        "archived": archived, "archive_revision": archive_revision,
        "events": events, "next_before": next_before, "brief_proposals": proposals, "sync_state": sync_state, "publication": publication,
    }))
}

pub fn list(db: &Connection, channel_id: &str, after: Option<&str>) -> Result<Value, ErrorBody> {
    let after = after.map(id).transpose()?.unwrap_or_default();
    let mut statement = db
        .prepare(
            "SELECT task_id, title, brief_revision, archived,
                (SELECT saved_at FROM task_events e
                 WHERE e.channel_id = t.channel_id AND e.task_id = t.task_id
                 ORDER BY sequence DESC LIMIT 1)
         FROM tasks t WHERE channel_id = ?1 AND task_id > ?2
         ORDER BY task_id LIMIT ?3",
        )
        .map_err(journal_error)?;
    let mut tasks = statement
        .query_map(params![channel_id, after, PAGE_SIZE as i64 + 1], |row| {
            Ok(json!({
                "task_id": row.get::<_, String>(0)?,
                "title": row.get::<_, String>(1)?,
                "brief_revision": row.get::<_, i64>(2)?,
                "archived": row.get::<_, bool>(3)?,
                "saved_at": row.get::<_, Option<String>>(4)?,
            }))
        })
        .map_err(journal_error)?
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(journal_error)?;
    let next_after = (tasks.len() > PAGE_SIZE).then(|| tasks[PAGE_SIZE - 1]["task_id"].clone());
    tasks.truncate(PAGE_SIZE);
    Ok(json!({"tasks": tasks, "next_after": next_after}))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BriefEdit {
    operation_id: String,
    task_id: String,
    expected_revision: i64,
    title: String,
    goal: String,
}

fn edit_result(
    task_id: &str,
    operation_id: &str,
    proposal_id: String,
    resulting_revision: i64,
    applied: bool,
    saved_at: String,
) -> Result<Value, ErrorBody> {
    if applied {
        Ok(json!({
            "task_id": task_id, "operation_id": operation_id, "proposal_id": proposal_id,
            "revision": resulting_revision, "saved_at": saved_at,
        }))
    } else {
        Err(ErrorBody::new(
            "stale_revision",
            false,
            "The brief changed. Your proposal was saved for review alongside the current brief.",
        )
        .with_details(json!({"proposal_id": proposal_id, "current_revision": resulting_revision})))
    }
}

fn conflict() -> ErrorBody {
    ErrorBody::new(
        "operation_conflict",
        false,
        "This task operation ID is already in use.",
    )
}

pub fn edit_brief(
    db: &mut Connection,
    grant: &Grant,
    input: BriefEdit,
) -> Result<Value, ErrorBody> {
    if !valid_brief(&input.title, &input.goal) || input.expected_revision <= 0 {
        return Err(ErrorBody::invalid_payload());
    }
    let task = id(&input.task_id)?;
    let operation = id(&input.operation_id)?;
    let payload = json!([task, input.expected_revision, input.title, input.goal]);
    let digest = format!("{:x}", Sha256::digest(payload.to_string()));
    let tx = db.transaction().map_err(journal_error)?;
    task_lifecycle::operation_removed(&tx, &grant.channel_id, &operation)?;
    let prior = tx.query_row(
        "SELECT payload_digest, author_agent_id, proposal_id, resulting_revision, applied, saved_at
         FROM task_brief_edits WHERE channel_id = ?1 AND operation_id = ?2",
        params![grant.channel_id, operation],
        |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?, row.get::<_, String>(2)?,
            row.get::<_, i64>(3)?, row.get::<_, bool>(4)?, row.get::<_, String>(5)?)),
    ).optional().map_err(journal_error)?;
    if let Some((previous, author, proposal, revision, applied, saved_at)) = prior {
        if previous != digest || author != grant.agent_id {
            return Err(conflict());
        }
        return edit_result(&task, &operation, proposal, revision, applied, saved_at);
    }

    let used: bool = tx
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM task_events WHERE channel_id = ?1 AND operation_id = ?2)",
            params![grant.channel_id, operation],
            |row| row.get(0),
        )
        .map_err(journal_error)?;
    if used {
        return Err(conflict());
    }

    task_lifecycle::require_writable(&tx, &grant.channel_id, &task)?;
    let current: i64 = tx
        .query_row(
            "SELECT brief_revision FROM tasks WHERE channel_id = ?1 AND task_id = ?2",
            params![grant.channel_id, task],
            |row| row.get(0),
        )
        .map_err(journal_error)?;
    let applied = current == input.expected_revision;
    let resulting_revision = if applied {
        let next = current
            .checked_add(1)
            .ok_or_else(ErrorBody::invalid_payload)?;
        tx.execute(
            "UPDATE tasks SET title = ?3, goal = ?4, brief_revision = ?5
             WHERE channel_id = ?1 AND task_id = ?2",
            params![grant.channel_id, task, input.title, input.goal, next],
        )
        .map_err(journal_error)?;
        next
    } else {
        current
    };
    let proposal = Uuid::new_v4().to_string();
    let saved_at = crate::server::events::rfc3339_utc(std::time::SystemTime::now());
    tx.execute(
        "INSERT INTO task_brief_edits (
            channel_id, task_id, operation_id, proposal_id, payload_digest,
            expected_revision, resulting_revision, applied, title, goal,
            author_agent_id, author_agent, author_session_id, binding_id, saved_at
        ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15)",
        params![
            grant.channel_id,
            task,
            operation,
            proposal,
            digest,
            input.expected_revision,
            resulting_revision,
            applied,
            input.title,
            input.goal,
            grant.agent_id,
            grant.agent,
            grant.session_id,
            grant.binding_id,
            saved_at
        ],
    )
    .map_err(journal_error)?;
    tx.commit().map_err(journal_error)?;
    edit_result(
        &task,
        &operation,
        proposal,
        resulting_revision,
        applied,
        saved_at,
    )
}

fn recent_proposals(
    db: &Connection,
    channel_id: &str,
    task_id: &str,
) -> Result<Vec<Value>, ErrorBody> {
    let mut statement = db
        .prepare(
            "SELECT proposal_id, expected_revision, title, goal, author_agent, binding_id, saved_at
         FROM task_brief_edits WHERE channel_id = ?1 AND task_id = ?2 AND applied = 0
         ORDER BY sequence DESC LIMIT 2",
        )
        .map_err(journal_error)?;
    statement
        .query_map(params![channel_id, task_id], |row| {
            Ok(json!({
                "proposal_id": row.get::<_, String>(0)?,
                "expected_revision": row.get::<_, i64>(1)?,
                "title": row.get::<_, String>(2)?,
                "goal": row.get::<_, String>(3)?,
                "agent": row.get::<_, String>(4)?,
                "binding_id": row.get::<_, String>(5)?,
                "saved_at": row.get::<_, String>(6)?,
            }))
        })
        .map_err(journal_error)?
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(journal_error)
}
