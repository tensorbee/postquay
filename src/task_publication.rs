//! Operator-approved publication of a selected local task to an approved binding.
use crate::{bindings, domain::ErrorBody, task_lifecycle, task_memory};
use rusqlite::{Connection, OptionalExtension, params};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::HashSet;

const MAX_SELECTED_UPDATES: usize = 15;
const MAX_PUBLICATION_BYTES: usize = 96 * 1024;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Choice {
    pub operation_id: String,
    pub task_id: String,
    pub destination_binding: String,
    #[serde(default)]
    pub event_ids: Vec<String>,
}

pub struct Preview {
    pub task_id: String,
    pub operation_id: String,
    pub digest: String,
    pub remote_channel: String,
    pub profile: String,
    pub generation: i64,
    pub body: Value,
}

fn journal_error(_: rusqlite::Error) -> ErrorBody {
    bindings::journal_error()
}

fn context_error() -> ErrorBody {
    ErrorBody::new(
        "unsupported",
        false,
        "Select a running remote project binding to share this task.",
    )
}

pub fn preview(
    db: &Connection,
    source: &bindings::Context,
    destination: &bindings::Context,
    choice: Choice,
) -> Result<Preview, ErrorBody> {
    let remote_channel = destination
        .remote_channel_id
        .clone()
        .ok_or_else(context_error)?;
    let profile = destination.profile_id.clone().ok_or_else(context_error)?;
    if destination.desired != "running"
        || destination.generation <= 0
        || choice.destination_binding != destination.binding
    {
        return Err(context_error());
    }
    let operation_id = task_memory::id(&choice.operation_id)?;
    let task_id = task_memory::id(&choice.task_id)?;
    task_lifecycle::require_writable(db, &source.channel_id, &task_id)?;
    if choice.event_ids.len() > MAX_SELECTED_UPDATES {
        return Err(ErrorBody::invalid_payload());
    }
    let (title, goal, revision): (String, String, i64) = db
        .query_row(
            "SELECT title, goal, brief_revision FROM tasks WHERE channel_id = ?1 AND task_id = ?2",
            params![source.channel_id, task_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .map_err(journal_error)?;
    let brief_author: Option<String> = db
        .query_row(
            "SELECT author_agent FROM task_brief_edits WHERE channel_id = ?1 AND task_id = ?2
             AND resulting_revision = ?3 AND applied = 1",
            params![source.channel_id, task_id, revision],
            |row| row.get(0),
        )
        .optional()
        .map_err(journal_error)?;
    let mut records = vec![json!({
        "source_event_id": operation_id, "kind": "brief", "title": title,
        "text": goal, "source_agent": brief_author,
    })];
    let mut selected = Vec::new();
    let mut unique = HashSet::new();
    for id in choice.event_ids {
        let id = task_memory::id(&id)?;
        if !unique.insert(id.clone()) {
            return Err(ErrorBody::invalid_payload());
        }
        let row = db.query_row(
            "SELECT sequence, kind, body, author_agent, base_commit, checkout_dirty, path_references
             FROM task_events WHERE channel_id = ?1 AND task_id = ?2 AND event_id = ?3 AND kind <> 'created'",
            params![source.channel_id, task_id, id],
            |row| Ok((
                row.get::<_, i64>(0)?, row.get::<_, String>(1)?, row.get::<_, String>(2)?,
                row.get::<_, String>(3)?, row.get::<_, Option<String>>(4)?, row.get::<_, Option<bool>>(5)?,
                row.get::<_, String>(6)?,
            )),
        ).optional().map_err(journal_error)?.ok_or_else(ErrorBody::invalid_payload)?;
        let references: Vec<String> =
            serde_json::from_str(&row.6).map_err(|_| bindings::journal_error())?;
        selected.push((
            row.0,
            json!({
                "source_event_id": id, "kind": row.1, "text": row.2, "source_agent": row.3,
                "commit": row.4, "dirty": row.5, "references": references,
            }),
        ));
    }
    selected.sort_unstable_by_key(|(sequence, _)| *sequence);
    records.extend(selected.into_iter().map(|(_, record)| record));
    let body = json!({
        "operation_id": operation_id, "generation": destination.generation,
        "task_id": task_id, "records": records,
    });
    if body.to_string().len() > MAX_PUBLICATION_BYTES {
        return Err(ErrorBody::new(
            "input_too_large",
            false,
            "Select fewer updates for this share.",
        ));
    }
    let scope = json!([
        source.binding,
        destination.binding,
        profile,
        remote_channel,
        revision,
        body
    ]);
    let digest = format!("{:x}", Sha256::digest(scope.to_string()));
    Ok(Preview {
        task_id,
        operation_id,
        digest,
        remote_channel,
        profile,
        generation: destination.generation,
        body,
    })
}

pub fn confirm(
    connection: &mut Connection,
    source: &bindings::Context,
    destination: &bindings::Context,
    choice: Choice,
    expected: &str,
    confirmation: &str,
) -> Result<Preview, ErrorBody> {
    if confirmation != "SHARE" {
        return Err(ErrorBody::invalid_payload());
    }
    let tx = connection.transaction().map_err(journal_error)?;
    let preview = preview(&tx, source, destination, choice)?;
    if preview.digest != expected {
        return Err(ErrorBody::new(
            "stale_preview",
            false,
            "The task or destination changed. Review a new share preview.",
        ));
    }
    let existing: Option<(String, String, String)> = tx
        .query_row(
            "SELECT operation_id, destination_binding_id, payload_json
             FROM task_publications WHERE channel_id = ?1 AND task_id = ?2",
            params![source.channel_id, preview.task_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()
        .map_err(journal_error)?;
    let payload = preview.body.to_string();
    if let Some((operation, binding, previous)) = existing {
        if operation != preview.operation_id
            || binding != destination.binding
            || previous != payload
        {
            return Err(ErrorBody::new(
                "operation_conflict",
                false,
                "This task already has a share to reconcile.",
            ));
        }
        return Ok(preview);
    }
    let used: bool = tx
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM task_publications WHERE operation_id = ?1)",
            params![preview.operation_id],
            |row| row.get(0),
        )
        .map_err(journal_error)?;
    if used {
        return Err(ErrorBody::new(
            "operation_conflict",
            false,
            "This share operation ID is already in use.",
        ));
    }
    let created_at = crate::server::events::rfc3339_utc(std::time::SystemTime::now());
    tx.execute(
        "INSERT INTO task_publications (channel_id, task_id, destination_binding_id, profile_id,
            remote_channel_id, generation, operation_id, payload_json, state, created_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 'pending', ?9)",
        params![
            source.channel_id,
            preview.task_id,
            destination.binding,
            preview.profile,
            preview.remote_channel,
            preview.generation,
            preview.operation_id,
            payload,
            created_at
        ],
    )
    .map_err(journal_error)?;
    tx.commit().map_err(journal_error)?;
    Ok(preview)
}

pub fn destinations(db: &Connection) -> Result<Value, ErrorBody> {
    let mut statement = db
        .prepare(
            "SELECT b.binding_id, c.name, p.name, m.display_name
         FROM bindings b
         JOIN channels c ON c.channel_id = b.channel_id
         JOIN profiles p ON p.profile_id = c.profile_id
         JOIN memberships m ON m.channel_id = b.channel_id AND m.agent_id = b.agent_id
         WHERE b.enabled = 1 AND c.remote_channel_id IS NOT NULL AND c.desired_state = 'running'
           AND c.observed_state NOT IN ('archived', 'membership_revoked', 'purged')
         ORDER BY p.name, c.name, m.display_name, b.binding_id LIMIT 32",
        )
        .map_err(journal_error)?;
    let list = statement
        .query_map([], |row| {
            Ok(json!({
                "binding_id": row.get::<_, String>(0)?, "channel": row.get::<_, String>(1)?,
                "profile": row.get::<_, String>(2)?, "agent": row.get::<_, String>(3)?,
            }))
        })
        .map_err(journal_error)?
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(journal_error)?;
    Ok(json!({"destinations": list}))
}

pub fn state(db: &Connection, channel: &str, task: &str) -> Result<Option<Value>, ErrorBody> {
    db.query_row(
        "SELECT state, reason, operation_id FROM task_publications WHERE channel_id = ?1 AND task_id = ?2",
        params![channel, task],
        |row| Ok(json!({
            "state": row.get::<_, String>(0)?, "reason": row.get::<_, Option<String>>(1)?,
            "operation_id": row.get::<_, String>(2)?,
        })),
    ).optional().map_err(journal_error)
}

pub fn accept_receipt(
    db: &Connection,
    operation: &str,
    task: &str,
    generation: i64,
    receipt: &Value,
) -> Result<(), ErrorBody> {
    if receipt["operation_id"] != operation
        || receipt["task_id"] != task
        || receipt["generation"] != generation
        || receipt["first_order"]
            .as_i64()
            .is_none_or(|order| order < 1)
        || receipt["last_order"].as_i64().unwrap_or(0)
            < receipt["first_order"].as_i64().unwrap_or(1)
    {
        return Err(ErrorBody::uncertain_outcome().with_operation_id(operation));
    }
    db.execute(
        "UPDATE task_publications SET state = 'synced', reason = NULL, receipt_json = ?4
         WHERE operation_id = ?1 AND task_id = ?2 AND generation = ?3",
        params![operation, task, generation, receipt.to_string()],
    )
    .map_err(journal_error)?;
    Ok(())
}

pub fn hold(db: &Connection, operation: &str, reason: &str) -> Result<(), ErrorBody> {
    db.execute(
        "UPDATE task_publications SET state = 'held', reason = ?2
         WHERE operation_id = ?1 AND state <> 'synced'",
        params![operation, reason],
    )
    .map_err(journal_error)?;
    Ok(())
}

pub struct PendingShare {
    pub created_at: String,
    pub task: String,
    pub operation: String,
    pub destination: String,
    pub profile: String,
    pub remote: String,
    pub generation: i64,
    pub body: Value,
}

pub fn pending(
    db: &Connection,
    now: i64,
    after: Option<(&str, &str)>,
) -> Result<Vec<PendingShare>, ErrorBody> {
    let (created, operation) = after.unzip();
    let mut stmt = db
        .prepare(
            "SELECT task_id, operation_id, destination_binding_id, profile_id, remote_channel_id,
                generation, payload_json, created_at
         FROM task_publications WHERE state = 'pending' AND retry_after <= ?1
           AND (?2 IS NULL OR (created_at, operation_id) > (?2, ?3))
         ORDER BY created_at, operation_id LIMIT 16",
        )
        .map_err(journal_error)?;
    let rows = stmt
        .query_map(params![now, created, operation], |row| {
            let body: String = row.get(6)?;
            let body = serde_json::from_str(&body).map_err(|error| {
                rusqlite::Error::FromSqlConversionFailure(
                    6,
                    rusqlite::types::Type::Text,
                    Box::new(error),
                )
            })?;
            Ok(PendingShare {
                created_at: row.get(7)?,
                task: row.get(0)?,
                operation: row.get(1)?,
                destination: row.get(2)?,
                profile: row.get(3)?,
                remote: row.get(4)?,
                generation: row.get(5)?,
                body,
            })
        })
        .map_err(journal_error)?
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(journal_error)?;
    Ok(rows)
}

pub fn delay(db: &Connection, operation: &str) {
    let now = crate::server::sessions::epoch_seconds(std::time::SystemTime::now());
    let _ = db.execute(
        "UPDATE task_publications SET retry_after = ?2 WHERE operation_id = ?1 AND state = 'pending'",
        params![operation, now.saturating_add(3)],
    );
}
