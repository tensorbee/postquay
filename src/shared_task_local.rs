//! Confirmed task-feed state and durable intent for scoped shared updates.
use crate::{bindings, domain::ErrorBody, task_memory};
use rusqlite::{Connection, OptionalExtension, params};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::HashMap;

const EVENTS_PER_PAGE: usize = 16;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Draft {
    operation_id: String,
    task_id: String,
    kind: String,
    title: Option<String>,
    text: String,
    expected_brief_revision: Option<i64>,
    commit: Option<String>,
    dirty: Option<bool>,
    #[serde(default)]
    references: Vec<String>,
}

fn journal_error(_: rusqlite::Error) -> ErrorBody {
    bindings::journal_error()
}

fn defer() -> ErrorBody {
    ErrorBody::new(
        "task_needs_sync",
        true,
        "Read the shared task once before saving a shared update.",
    )
}

fn stale() -> ErrorBody {
    ErrorBody::new(
        "stale_generation",
        false,
        "The shared task's generation changed. Read its current history.",
    )
}

fn regression() -> ErrorBody {
    ErrorBody::new(
        "server_regression",
        false,
        "The shared task no longer matches the last confirmed server record.",
    )
}

fn bad_remote() -> ErrorBody {
    ErrorBody::new(
        "invalid_remote_response",
        false,
        "The server returned an invalid task memory page.",
    )
}

pub fn enqueue(
    db: &mut Connection,
    context: &bindings::Context,
    draft: Draft,
) -> Result<Value, ErrorBody> {
    if context.profile_id.is_none() || context.remote_channel_id.is_none() {
        return Err(ErrorBody::unsupported_remote());
    }
    let operation = task_memory::id(&draft.operation_id)?;
    let task = task_memory::id(&draft.task_id)?;
    let is_brief = draft.kind == "brief";
    if draft.text.trim().is_empty()
        || draft.text.len()
            + draft.title.as_ref().map_or(0, String::len)
            + draft.references.iter().map(String::len).sum::<usize>()
            > task_memory::MAX_BYTES
        || draft.references.len() > 16
        || draft
            .references
            .iter()
            .any(|value| !task_memory::valid_reference(value))
        || draft
            .commit
            .as_ref()
            .is_some_and(|value| !task_memory::valid_commit(value))
        || (is_brief
            && draft.title.as_ref().is_none_or(|title| {
                title.trim().is_empty() || title.len() > 256 || title.chars().any(char::is_control)
            }))
        || (is_brief != draft.expected_brief_revision.is_some())
        || draft
            .expected_brief_revision
            .is_some_and(|value| value <= 0)
        || (!is_brief
            && (draft.title.is_some()
                || !matches!(
                    draft.kind.as_str(),
                    "decision" | "progress" | "blocker" | "check"
                )))
    {
        return Err(ErrorBody::invalid_payload());
    }
    let record = json!({
        "source_event_id": operation, "kind": draft.kind, "title": draft.title, "text": draft.text,
        "source_agent": context.agent, "commit": draft.commit, "dirty": draft.dirty,
        "references": draft.references,
    });
    let digest_data = json!([
        task,
        context.channel_id,
        context.agent_id,
        record,
        draft.expected_brief_revision
    ]);
    let digest = format!("{:x}", Sha256::digest(digest_data.to_string()));
    let tx = db.transaction().map_err(journal_error)?;
    if let Some((previous, channel, agent, task, sequence, at)) = tx
        .query_row(
            "SELECT payload_digest, channel_id, agent_id, task_id, sequence, saved_at
         FROM shared_task_outbox WHERE operation_id = ?1",
            [&operation],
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
        .map_err(journal_error)?
    {
        if previous != digest || channel != context.channel_id || agent != context.agent_id {
            return Err(ErrorBody::new(
                "operation_conflict",
                false,
                "This task update operation is already in use.",
            ));
        }
        return Ok(
            json!({"task_id": task, "operation_id": operation, "sequence": sequence, "saved_at": at}),
        );
    }
    let cursor = tx
        .query_row(
            "SELECT observed_generation, last_order, last_event_id FROM shared_task_cursors
         WHERE channel_id = ?1 AND agent_id = ?2 AND task_id = ?3",
            params![context.channel_id, context.agent_id, task],
            |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, String>(2)?,
                ))
            },
        )
        .optional()
        .map_err(journal_error)?;
    let (generation, order, source_event) = cursor.ok_or_else(defer)?;
    if generation != context.generation {
        return Err(stale());
    }
    let request = json!({
        "operation_id": operation, "generation": generation, "record": record,
        "expected_brief_revision": draft.expected_brief_revision,
        "anchor": {"order": order, "event_id": source_event},
    })
    .to_string();
    let at = crate::server::events::rfc3339_utc(std::time::SystemTime::now());
    // The exact event and its unsent status occupy the same durable row.
    tx.execute(
        "INSERT INTO shared_task_outbox (channel_id, agent_id, binding_id, task_id, operation_id,
             payload_digest, generation, request_json, state, saved_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 'pending', ?9)",
        params![
            context.channel_id,
            context.agent_id,
            context.binding,
            task,
            operation,
            digest,
            generation,
            request,
            at
        ],
    )
    .map_err(journal_error)?;
    let sequence = tx.last_insert_rowid();
    tx.commit().map_err(journal_error)?;
    Ok(json!({"task_id": task, "operation_id": operation, "sequence": sequence, "saved_at": at}))
}

pub fn apply_page(
    db: &mut Connection,
    channel: &str,
    agent: &str,
    expected_generation: i64,
    page: &Value,
) -> Result<(), ErrorBody> {
    let generation = page["generation"].as_i64().ok_or_else(bad_remote)?;
    let floor = page["visible_from_seq"]
        .as_i64()
        .filter(|floor| *floor > 0)
        .ok_or_else(bad_remote)?;
    let confirmed = page["confirmed_at"]
        .as_str()
        .filter(|at| at.len() <= 40)
        .ok_or_else(bad_remote)?;
    let events = page["events"]
        .as_array()
        .filter(|events| events.len() <= EVENTS_PER_PAGE)
        .ok_or_else(bad_remote)?;
    if generation < expected_generation {
        return Err(regression());
    }
    if generation > expected_generation {
        return Err(stale());
    }
    let tx = db.transaction().map_err(journal_error)?;
    let mut cursors: HashMap<String, (i64, String)> = HashMap::new();
    let mut previous_order = 0;
    for event in events {
        let order = event["order"]
            .as_i64()
            .filter(|order| *order > previous_order)
            .ok_or_else(bad_remote)?;
        previous_order = order;
        let task = event["task_id"]
            .as_str()
            .ok_or_else(bad_remote)
            .and_then(task_memory::id)?;
        let id = event["record"]["source_event_id"]
            .as_str()
            .ok_or_else(bad_remote)
            .and_then(task_memory::id)?;
        let previous: Option<(i64, i64)> = tx
            .query_row(
                "SELECT visibility_floor, observed_generation FROM shared_task_cursors
             WHERE channel_id = ?1 AND agent_id = ?2 AND task_id = ?3",
                params![channel, agent, task],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()
            .map_err(journal_error)?;
        if let Some((old_floor, old_generation)) = previous
            && (old_floor != floor || old_generation != generation)
        {
            if old_generation > generation {
                return Err(regression());
            }
            tx.execute(
                "DELETE FROM shared_task_cursors WHERE channel_id = ?1 AND agent_id = ?2 AND task_id = ?3",
                params![channel, agent, task],
            ).map_err(journal_error)?;
        }
        tx.execute(
            "INSERT INTO shared_task_cursors (channel_id, agent_id, task_id, visibility_floor,
                 observed_generation, last_order, last_event_id, last_confirmed_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
             ON CONFLICT(channel_id, agent_id, task_id) DO NOTHING",
            params![
                channel, agent, task, floor, generation, order, id, confirmed
            ],
        )
        .map_err(journal_error)?;
        let existing: Option<String> = tx
            .query_row(
                "SELECT source_event_id FROM shared_task_received
             WHERE channel_id = ?1 AND agent_id = ?2 AND task_id = ?3 AND event_order = ?4",
                params![channel, agent, task, order],
                |row| row.get(0),
            )
            .optional()
            .map_err(journal_error)?;
        if existing.is_some_and(|previous| previous != id) {
            return Err(regression());
        }
        tx.execute(
            "INSERT INTO shared_task_received (channel_id, agent_id, task_id, event_order, source_event_id, event_json)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT(channel_id, agent_id, task_id, event_order) DO NOTHING",
            params![channel, agent, task, order, id, event.to_string()],
        ).map_err(journal_error)?;
        cursors.insert(task, (order, id));
    }
    for (task, (last, event)) in cursors {
        tx.execute(
            "UPDATE shared_task_cursors SET last_order = ?4, last_event_id = ?5, last_confirmed_at = ?6
             WHERE channel_id = ?1 AND agent_id = ?2 AND task_id = ?3 AND last_order <= ?4",
            params![channel, agent, task, last, event, confirmed],
        ).map_err(journal_error)?;
    }
    if let Some(task) = page["task_id"].as_str() {
        let task = task_memory::id(task)?;
        tx.execute(
            "UPDATE shared_task_cursors SET brief_json = ?4, last_confirmed_at = ?5
             WHERE channel_id = ?1 AND agent_id = ?2 AND task_id = ?3",
            params![channel, agent, task, page["brief"].to_string(), confirmed],
        )
        .map_err(journal_error)?;
    }
    tx.commit().map_err(journal_error)
}

pub struct Pending {
    pub channel: String,
    pub agent: String,
    pub binding: String,
    pub task: String,
    pub operation: String,
    pub generation: i64,
    pub request: Value,
}

pub fn pending(db: &Connection, now: i64) -> Result<Vec<Pending>, ErrorBody> {
    let mut stmt = db.prepare(
        "SELECT q.channel_id, q.agent_id, q.binding_id, q.task_id, q.operation_id, q.generation, q.request_json
         FROM shared_task_outbox q
         WHERE q.state IN ('pending', 'uncertain') AND q.retry_after <= ?1
           AND NOT EXISTS (
              SELECT 1 FROM shared_task_outbox earlier
              WHERE earlier.channel_id = q.channel_id AND earlier.agent_id = q.agent_id
                AND earlier.task_id = q.task_id AND earlier.sequence < q.sequence
                AND earlier.state IN ('pending', 'uncertain')
           )
         ORDER BY q.sequence LIMIT 32",
    ).map_err(journal_error)?;
    let rows = stmt
        .query_map([now], |row| {
            let request: String = row.get(6)?;
            let request = serde_json::from_str(&request).map_err(|error| {
                rusqlite::Error::FromSqlConversionFailure(
                    6,
                    rusqlite::types::Type::Text,
                    Box::new(error),
                )
            })?;
            Ok(Pending {
                channel: row.get(0)?,
                agent: row.get(1)?,
                binding: row.get(2)?,
                task: row.get(3)?,
                operation: row.get(4)?,
                generation: row.get(5)?,
                request,
            })
        })
        .map_err(journal_error)?
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(journal_error)?;
    Ok(rows)
}

pub fn hold(db: &Connection, operation: &str, reason: &str) -> Result<(), ErrorBody> {
    db.execute(
        "UPDATE shared_task_outbox SET state = 'held', reason = ?2
         WHERE operation_id = ?1 AND state IN ('pending', 'uncertain')",
        params![operation, reason],
    )
    .map_err(journal_error)?;
    Ok(())
}

pub fn delay(db: &Connection, operation: &str, now: i64) -> Result<(), ErrorBody> {
    db.execute(
        "UPDATE shared_task_outbox SET state = 'uncertain', retry_after = ?2
         WHERE operation_id = ?1 AND state IN ('pending', 'uncertain')",
        params![operation, now.saturating_add(3)],
    )
    .map_err(journal_error)?;
    Ok(())
}

pub fn acknowledge(
    db: &Connection,
    operation: &str,
    task: &str,
    generation: i64,
    receipt: &Value,
) -> Result<(), ErrorBody> {
    if receipt["operation_id"] != operation
        || receipt["task_id"] != task
        || receipt["generation"] != generation
        || receipt["order"].as_i64().is_none_or(|seq| seq <= 0)
    {
        return Err(bad_remote());
    }
    let (state, reason) = match receipt["outcome"].as_str() {
        Some("committed") => ("synced", None),
        Some("stale_revision") => ("held", Some("stale_revision")),
        _ => return Err(bad_remote()),
    };
    db.execute(
        "UPDATE shared_task_outbox SET state = ?2, reason = ?3, receipt_json = ?4
         WHERE operation_id = ?1 AND state IN ('pending', 'uncertain')",
        params![operation, state, reason, receipt.to_string()],
    )
    .map_err(journal_error)?;
    Ok(())
}

pub fn own_updates(
    db: &Connection,
    channel: &str,
    agent: &str,
    task: &str,
) -> Result<Vec<Value>, ErrorBody> {
    let mut stmt = db.prepare(
        "SELECT operation_id, request_json, state, reason, saved_at, receipt_json FROM shared_task_outbox
         WHERE channel_id = ?1 AND agent_id = ?2 AND task_id = ?3 AND state <> 'synced'
         ORDER BY sequence DESC LIMIT 12",
    ).map_err(journal_error)?;
    let updates = stmt.query_map(params![channel, agent, task], |row| {
        let request: String = row.get(1)?;
        let request: Value = serde_json::from_str(&request).map_err(|error| rusqlite::Error::FromSqlConversionFailure(
            1, rusqlite::types::Type::Text, Box::new(error),
        ))?;
        let reason: Option<String> = row.get(3)?;
        Ok(json!({
            "operation_id": row.get::<_, String>(0)?, "record": request["record"],
            "sync_state": if row.get::<_, String>(2)? == "held" { "held" } else { "pending_sync" },
            "reason": reason, "saved_at": row.get::<_, String>(4)?,
        }))
    }).map_err(journal_error)?.collect::<rusqlite::Result<Vec<_>>>().map_err(journal_error)?;
    Ok(updates)
}

pub fn cached(
    db: &Connection,
    binding: &bindings::Context,
    task: &str,
    after: i64,
) -> Result<Option<Value>, ErrorBody> {
    let cursor = db
        .query_row(
            "SELECT last_confirmed_at, last_order, observed_generation, brief_json
         FROM shared_task_cursors WHERE channel_id = ?1 AND agent_id = ?2 AND task_id = ?3",
            params![binding.channel_id, binding.agent_id, task],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, i64>(2)?,
                    row.get::<_, Option<String>>(3)?,
                ))
            },
        )
        .optional()
        .map_err(journal_error)?;
    let Some((confirmed_at, last_order, observed, brief)) = cursor else {
        return Ok(None);
    };
    if observed != binding.generation {
        return Ok(None);
    }
    let mut stmt = db
        .prepare(
            "SELECT event_json FROM shared_task_received
         WHERE channel_id = ?1 AND agent_id = ?2 AND task_id = ?3 AND event_order > ?4
         ORDER BY event_order LIMIT 17",
        )
        .map_err(journal_error)?;
    let rows = stmt
        .query_map(
            params![binding.channel_id, binding.agent_id, task, after],
            |row| {
                let text: String = row.get(0)?;
                serde_json::from_str::<Value>(&text).map_err(|error| {
                    rusqlite::Error::FromSqlConversionFailure(
                        0,
                        rusqlite::types::Type::Text,
                        Box::new(error),
                    )
                })
            },
        )
        .map_err(journal_error)?;
    let mut events = Vec::new();
    let mut bytes = 0;
    let mut has_more = false;
    for event in rows {
        let event = event.map_err(journal_error)?;
        bytes += event.to_string().len();
        if bytes > 60 * 1024 || events.len() == EVENTS_PER_PAGE {
            has_more = true;
            break;
        }
        events.push(event);
    }
    let next_after = events
        .last()
        .and_then(|event| event["order"].as_i64())
        .unwrap_or(after);
    let brief = brief
        .map(|text| serde_json::from_str::<Value>(&text))
        .transpose()
        .map_err(|_| bindings::journal_error())?;
    let updates = own_updates(db, &binding.channel_id, &binding.agent_id, task)?;
    Ok(Some(json!({
        "version": 1, "events": events, "next_after": next_after, "has_more": has_more,
        "confirmed_at": confirmed_at, "last_confirmed_order": last_order,
        "sync_state": "last_confirmed", "local_updates": updates, "brief": brief,
    })))
}

pub fn dashboard(db: &Connection, context: &bindings::Context) -> Result<Value, ErrorBody> {
    if context.remote_channel_id.is_none() {
        return Err(ErrorBody::unsupported_remote());
    }
    let mut statement = db
        .prepare(
            "SELECT c.task_id,
            CASE WHEN c.observed_generation = ?3
                  AND ch.observed_state NOT IN ('membership_revoked', 'purged')
                 THEN json_extract(c.brief_json, '$.title') END, c.last_confirmed_at,
            (SELECT COUNT(*) FROM shared_task_outbox q
             WHERE q.channel_id = c.channel_id AND q.agent_id = c.agent_id
               AND q.task_id = c.task_id AND q.state IN ('pending', 'uncertain')),
            (SELECT reason FROM shared_task_outbox q
             WHERE q.channel_id = c.channel_id AND q.agent_id = c.agent_id
               AND q.task_id = c.task_id AND q.state = 'held' ORDER BY sequence DESC LIMIT 1)
         FROM shared_task_cursors c JOIN channels ch ON ch.channel_id = c.channel_id
         WHERE c.channel_id = ?1 AND c.agent_id = ?2
         ORDER BY last_confirmed_at DESC, task_id LIMIT 16",
        )
        .map_err(journal_error)?;
    let tasks = statement
        .query_map(
            params![context.channel_id, context.agent_id, context.generation],
            |row| {
                let pending: i64 = row.get(3)?;
                let held: Option<String> = row.get(4)?;
                Ok(json!({
                    "task_id": row.get::<_, String>(0)?, "title": row.get::<_, Option<String>>(1)?,
                    "last_confirmed_at": row.get::<_, String>(2)?, "pending": pending, "held": held,
                }))
            },
        )
        .map_err(journal_error)?
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(journal_error)?;
    Ok(json!({"tasks": tasks}))
}
